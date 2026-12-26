//! Ordered property receipts, including aliases derived from received part frames.
use super::{
    world::{self, WorldRef},
    geometry, world_aliases,
};
use mlua::Lua;
use serde_json::Value as Json;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
};

/// Planned changes by row, the session ids whose rows changed, and each
/// planned instance's comparison values after its last row (see `supplement`).
#[derive(Default)]
pub(super) struct Receipt<'a>(HashMap<usize, Vec<Change<'a>>>, Vec<&'a str>, JournalValues<'a>);
/// Per instance and key, the value the journal leaves for comparisons,
/// silent physics observations included; `None` when it is not known.
type JournalValues<'a> = HashMap<String, HashMap<String, Option<Cow<'a, Json>>>>;
struct Change<'a> {
    id: String,
    key: String,
    value: Option<Cow<'a, Json>>,
}
impl Receipt<'_> {
    pub(super) fn changed_session_ids(&self) -> &[&str] {
        &self.1
    }
    // A single collider replaces raw property receipts with the effective
    // flags visible after the entire hierarchy update.
    pub(super) fn suppress_collision_flags(&mut self, parts: &HashSet<String>) {
        for changes in self.0.values_mut() {
            changes.retain(|c| !matches!(c.key.as_str(),"CanCollide"|"CanTouch"|"CanQuery")
                || !parts.contains(&c.id));
        }
    }
    /// Rows with at least one planned change.
    #[cfg(test)]
    pub(super) fn rows(&self) -> usize {
        self.0.len()
    }
    pub(super) fn mass_ids(&self) -> std::collections::HashSet<&str> {
        self.0.values().flatten().filter(|c|c.key == "Mass").map(|c|c.id.as_str()).collect()
    }
    pub(super) fn publish(&mut self, lua: &Lua, ctx: &WorldRef, index: usize) -> mlua::Result<()> {
        for change in self.0.remove(&index).unwrap_or_default() {
            if change.key == "CollisionGroupId" && change.value.is_none() {
                world::emit_group_id_alias(lua, ctx, &change.id)?;
                continue;
            }
            world::emit_property_changed_value(lua, ctx, &change.id, &change.key, change.value.as_deref())?;
        }
        Ok(())
    }
}

/// Match the transaction: explicit property/key overrides the same fields key.
pub(super) fn fields(action: &Json) -> BTreeMap<&str, &Json> {
    let mut fields = action["fields"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.as_str(), value))
        .collect::<BTreeMap<_, _>>();
    if let (Some(key), Some(value)) = (
        action
            .get("property")
            .or_else(|| action.get("key"))
            .and_then(Json::as_str),
        action.get("value"),
    ) {
        fields.insert(key, value);
    }
    fields
}
/// Whether any key `fields(action)` would hold matches, without building the map.
fn any_field_key(action: &Json, mut matches: impl FnMut(&str) -> bool) -> bool {
    action["fields"]
        .as_object()
        .is_some_and(|fields| fields.keys().any(|key| matches(key)))
        || action.get("value").is_some()
            && action
                .get("property")
                .or_else(|| action.get("key"))
                .and_then(Json::as_str)
                .is_some_and(matches)
}
pub(super) fn relevant(action: &Json) -> bool {
    matches!(action["kind"].as_str(), Some("set" | "set_property"))
        && (action["fields"].as_object().is_some_and(|f| !f.is_empty())
            || action
                .get("property")
                .or_else(|| action.get("key"))
                .is_some())
}
fn action_has_mass_input(action: &Json) -> bool {
    action["fields"]
        .as_object()
        .is_some_and(|fields| fields.keys().any(|key| super::geometry::part_mass_properties::is_input(key)))
        || action
            .get("property")
            .or_else(|| action.get("key"))
            .and_then(Json::as_str)
            .is_some_and(super::geometry::part_mass_properties::is_input)
}

fn observed_union(observed: &HashMap<String, HashSet<String>>) -> HashSet<&str> {
    observed
        .values()
        .flat_map(|ids| ids.iter().map(String::as_str))
        .collect()
}

fn is_basepart_class(class: &str, cache: &mut HashMap<String, bool>) -> bool {
    *cache.entry(class.to_owned()).or_insert_with(|| {
        class == "BasePart"
            || world::class_chain(class)
                .iter()
                .any(|ancestor| ancestor == "BasePart")
    })
}

fn initial(ctx: &WorldRef, id: &str, key: &str, created: Option<&Json>) -> Option<Json> {
    if let Some(node) = created {
        return match key {
            "Name" => world::received_instance_name(node).ok()?.map(|name| Json::String(name.into_owned())).or_else(|| {
                node["class_name"].as_str().map(|class| Json::from(world::default_instance_name(class)))
            }),
            _ => node["properties"].get(key).cloned(),
        };
    }
    world::get_property(ctx, id, key).ok()
}

fn public_alias(class: &str, key: &str) -> Option<&'static str> {
    if key == "CollisionGroupId" && world_aliases::wire_key(class, "CollisionGroup").is_some() {
        return Some("CollisionGroup");
    }
    world_aliases::canonical_key(class, key).or_else(|| {
        world_aliases::wire_key(class, key)
            .and_then(|wire| world_aliases::canonical_key(class, wire))
    })
}
fn stored(ctx: &WorldRef, id: &str, key: &str, created: Option<&Json>) -> Option<Json> {
    if let Some(node) = created {
        return node["properties"].get(key).cloned();
    }
    let world = ctx.borrow();
    let node = world.nodes.get(id)?;
    if let Some(projected) = &node.projected {
        projected.property(key).ok().flatten()
    } else {
        node.properties.get(key).cloned()
    }
}
#[derive(Default)]
struct GroupEdit<'a> {
    matrix: Option<(&'a Json, bool)>,
    inherit: Option<bool>,
}

fn matrix_field(key: &str) -> bool {
    matches!(key, "CollisionGroupData" | "CollisionGroups" | "UseWorkspaceCollisionGroups")
}

// Resolve ancestry at this action, before the batch commits. A moved folder
// can switch the table for existing parts several levels below it.
fn creation_groups(
    world: &world::World, id: &str, nodes: &HashMap<&str, &Json>,
    parents: &HashMap<&str, Option<String>>,
    edits: &HashMap<&str, GroupEdit<'_>>,
) -> mlua::Result<geometry::GroupTable> {
    if parents.is_empty() && nodes.is_empty() && edits.is_empty() {
        return geometry::group_table_in_world(world, id);
    }
    let mut workspace = world.services.get("Workspace").map_or("", String::as_str);
    let mut at = Cow::Borrowed(id);
    for _ in 0..=nodes.len() + world.nodes.len() {
        let node = nodes.get(at.as_ref());
        let class = node.and_then(|n| n["class_name"].as_str())
            .or_else(|| world.nodes.class_name(&at));
        if class == Some("Workspace") {
            return workspace_groups(world, &at, nodes, edits);
        }
        if class == Some("WorldModel") {
            let edit = edits.get(at.as_ref());
            let inherit = edit.and_then(|e| e.inherit).unwrap_or_else(|| match node {
                Some(n) => n["properties"]["UseWorkspaceCollisionGroups"] == true,
                None => matches!(world::get_property_from_world(world, &at, "UseWorkspaceCollisionGroups"), Ok(Json::Bool(true))),
            });
            if inherit { break; }
            if let Some((data, text)) = edit.and_then(|e| e.matrix) {
                return geometry::decode_group_table(data, text);
            }
            return match node {
                Some(n) => created_matrix(n).unwrap_or_else(|| geometry::decode_group_table(&Json::String(String::new()), true)),
                None => geometry::stored_model_groups(world, &at),
            };
        }
        let Some(node) = node else {
            let parent = match parents.get(at.as_ref()) {
                Some(value) => value.as_deref().map(Cow::Borrowed),
                None => world.nodes.live_parent_str(&at),
            };
            let Some(parent) = parent else { break };
            at = parent;
            continue;
        };
        let parent = match parents.get(at.as_ref()) {
            Some(value) => value.as_deref(),
            None => node["parent"].as_str().or_else(|| node["parent"]["$ref"].as_str()),
        };
        let Some(parent) = parent else { break };
        at = Cow::Borrowed(parent);
    }
    if workspace.is_empty() {
        workspace = nodes.iter().find_map(|(&id, n)| (n["class_name"] == "Workspace").then_some(id)).unwrap_or("");
    }
    workspace_groups(world, workspace, nodes, edits)
}

fn created_matrix(node: &Json) -> Option<mlua::Result<geometry::GroupTable>> {
    let props = &node["properties"];
    props.get("CollisionGroupData").map(|v| geometry::decode_group_table(v, false))
        .or_else(|| props.get("CollisionGroups").map(|v| geometry::decode_group_table(v, true)))
}

fn workspace_groups(
    world: &world::World, id: &str, nodes: &HashMap<&str, &Json>, edits: &HashMap<&str, GroupEdit<'_>>,
) -> mlua::Result<geometry::GroupTable> {
    if let Some((data, text)) = edits.get(id).and_then(|e| e.matrix) {
        return geometry::decode_group_table(data, text);
    }
    if let Some(table) = nodes.get(id).and_then(|node| created_matrix(node)) {
        return table;
    }
    geometry::group_table_in_world(world, id)
}

struct Alias<'a> {
    // Keep the explicit public value for aliases that prefer it across receipts.
    base: Option<Cow<'a, Json>>,
    current: Option<Cow<'a, Json>>,
    brick: Option<Json>,
    watch_brick: bool,
    numeric_group: Option<u8>,
}
impl<'a> Alias<'a> {
    fn new(
        ctx: &WorldRef,
        id: &str,
        class: &str,
        public: &str,
        wire: &str,
        created: Option<&Json>,
        watch_brick: bool,
        group_name: impl Fn(u8) -> String,
    ) -> Self {
        let mut base = stored(ctx, id, public, created);
        let mut numeric_group = None;
        let current = if let Some(node) = created {
            let props = &node["properties"];
            // Create fields share a revision. An explicit null endpoint
            // disconnects the weld, so test key presence rather than value.
            if world::wire_wins_tie(wire) && props.get(wire).is_some() {
                base = None;
            }
            base.clone().or_else(|| {
                if let Some(value) = props.get(wire) {
                    return world_aliases::from_wire(class, wire, value).ok().flatten();
                }
                if public != "CollisionGroup" { return None; }
                let number = props.get("CollisionGroupId")?.as_u64().filter(|n| *n < 32)?;
                numeric_group = Some(number as u8);
                Some(Json::String(group_name(number as u8)))
            })
        } else if public == "CollisionGroup" {
            numeric_group = world::received_group_id(&ctx.borrow(), id);
            numeric_group.map(|n| Json::String(group_name(n)))
                .or_else(|| world::get_property(ctx, id, public).ok())
        } else {
            world::get_property(ctx, id, public).ok()
        };
        let brick = if watch_brick {
            current
                .as_ref()
                .and_then(|color| super::sequences::closest_brick_json(color).ok())
                .or_else(|| {
                    if created.is_some() {
                        stored(ctx, id, "BrickColor", created)
                    } else {
                        world::get_property(ctx, id, "BrickColor").ok()
                    }
                })
        } else {
            None
        };
        Self {
            base: base.map(Cow::Owned),
            current: current.map(Cow::Owned),
            brick,
            watch_brick,
            numeric_group,
        }
    }
    fn update(
        &mut self,
        group_name: impl Fn(u8) -> String,
        class: &str,
        public: &str,
        wire: &str,
        fields: &BTreeMap<&str, &'a Json>,
        received: bool,
    ) -> bool {
        let explicit = fields.get(public).copied();
        let incoming = fields.get(wire).copied();
        if explicit.is_some() || (received && incoming.is_some()) {
            self.numeric_group = None;
        }
        if received {
            if incoming.is_some() && world::wire_wins_tie(wire) {
                // Weld endpoints prefer the internal value on revision ties.
                self.base = None;
            } else if let Some(value) = explicit {
                self.base = Some(Cow::Borrowed(value));
            } else if incoming.is_some() && world::latest_wire_alias(public, class) == Some(wire) {
                // These aliases prefer the latest receipt. An explicit
                // public key only wins a tie within the same update.
                self.base = None;
            }
        }
        let next = if received && incoming.is_some() {
            self.base.clone().or_else(|| {
                world_aliases::from_wire(class, wire, incoming.unwrap())
                    .ok()
                    .flatten()
                    .map(Cow::Owned)
            })
        } else if let Some(value) = explicit {
            Some(Cow::Borrowed(value))
        } else if public == "CollisionGroup" && received {
            let Some(number) = fields.get("CollisionGroupId").and_then(|v| v.as_u64()).filter(|n| *n < 32)
                else { return false };
            self.base = None;
            self.numeric_group = Some(number as u8);
            Some(Cow::Owned(Json::String(group_name(number as u8))))
        } else {
            // Local writes to hidden wire fields are not public overrides.
            return false;
        };
        let changed = match (&self.current, &next) {
            (Some(a), Some(b)) if wire == "shape" => {
                match (world_aliases::received_part_type(a), world_aliases::received_part_type(b)) {
                    (Some(old), Some(new)) => old != new,
                    _ => !world::attribute_value_eq(a, b),
                }
            }
            (Some(a), Some(b)) => !world::attribute_value_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        if self.watch_brick && changed {
            self.brick = next
                .as_ref()
                .and_then(|color| super::sequences::closest_brick_json(color).ok());
        }
        self.current = next;
        changed
    }
}
// Compare the components visible to Luau, not encoding metadata or
// intermediate double precision. Leave ordinary numeric properties alone.
pub(super) fn property_equal(key: &str, left: &Json, right: &Json) -> bool {
    if matches!(key, "CFrame" | "Transform" | "C0" | "C1" | "WorldPivot" | "CoordinateFrame" | "PivotOffset" | "Value")
        && left.get("$cframe").is_some() && right.get("$cframe").is_some()
    {
        if let (Ok(a), Ok(b)) = (
            super::movement::cframe_from_json(left),
            super::movement::cframe_from_json(right),
        ) {
            return a.to_f32() == b.to_f32();
        }
    }
    if matches!(key, "Position" | "Orientation" | "Rotation" | "Value") {
        if let (Some(a), Some(b)) = (
            left.get("$vector3").and_then(Json::as_array),
            right.get("$vector3").and_then(Json::as_array),
        ) {
            if a.len() == 3 && b.len() == 3 && a.iter().zip(b).all(|(x, y)| {
                matches!((x.as_f64(), y.as_f64()), (Some(x), Some(y)) if x as f32 == y as f32)
            }) {
                return true;
            }
        }
    }
    world::attribute_value_eq(left, right)
}

// Receipts, snapshot merges and local assignments can each supply a
// different encoding of the same enum. Only coerce declared enum fields.
pub(super) fn member_equal(class: &str, key: &str, left: &Json, right: &Json) -> bool {
    if property_equal(key, left, right) { return true; }
    if left.get("$enum").is_none() && right.get("$enum").is_none() { return false; }
    let Some(kind) = world::chain_property_enum_ref(class, key) else { return false; };
    let code = |v: &Json| {
        if v.as_i64().is_none() && v.get("$enum").is_none() { return None; }
        super::client_data::enum_code(kind, v)
    };
    code(left).is_some_and(|n| code(right) == Some(n))
}

fn motion_bit(key: &str) -> u8 {
    world::MOTION_FIELDS.iter().position(|&field| field == key).map_or(0, |i| 1 << i)
}

// The live adapter already expands PV and marks the derived fields. Direct
// deltas can instead carry only PV; use the commit path's decoder for these.
fn packed_motion(action: &Json) -> Option<serde_json::Map<String, Json>> {
    let pv = if action.get("property").or_else(|| action.get("key")).and_then(Json::as_str) == Some("ReplicationPV") {
        action.get("value")?
    } else {
        action.get("fields")?.get("ReplicationPV")?
    };
    if physics_silent(action, "ReplicationPV") && action["fields"].get("CFrame").is_some() {
        return None;
    }
    world::motion_row(pv.clone(), action["sequence"].as_u64().unwrap_or_default()).ok()
}

// Run only after successful commit. Independent bits let an explicit pose
// notify listeners even when velocities in that same packet are silent.
pub(super) fn record_motion_mask(world: &mut world::World, action: &Json) {
    if action["kind"] == "create" {
        if let Some(id) = action["node"]["id"].as_str() { world.received_motion_masks.remove(id); }
        return;
    }
    let Some(id) = action["id"].as_str() else { return };
    let masked = action.get("_physics_fields").is_some();
    if !matches!(action["kind"].as_str(), Some("set" | "set_property")) { return; }
    let packed = packed_motion(action);
    if !masked && packed.is_none() && world.received_motion_masks.is_empty() { return; }
    let old = world.received_motion_masks.get(id).copied().unwrap_or_default();
    if !masked && packed.is_none() && old == 0 { return; }
    let mut next = old;
    if let Some(row) = packed {
        for key in row.keys() { next |= motion_bit(key); }
    }
    let mut update = |key: &str| {
        let bit = motion_bit(key);
        if bit == 0 { return; }
        if masked && physics_silent(action, key) { next |= bit; } else { next &= !bit; }
    };
    if let Some(fields) = action["fields"].as_object() {
        for key in fields.keys() { update(key); }
    }
    if let Some(key) = action.get("property").or_else(|| action.get("key")).and_then(Json::as_str) {
        update(key);
    }
    if next == old { return; }
    if next == 0 {
        world.received_motion_masks.remove(id);
    } else if let Some(slot) = world.received_motion_masks.get_mut(id) {
        *slot = next;
    } else if world.nodes.live_class_name(id).is_some_and(|c| world::class_is_a_pub(c, "BasePart")) {
        if let Some(shared) = world.nodes.shared_id(id) {
            world.received_motion_masks.insert(shared, next);
        }
    }
}

fn physics_silent(action: &Json, key: &str) -> bool {
    let mask_key = match key {
        "Position" | "Orientation" | "Rotation" => "CFrame",
        "ReplicationPV"
        | "CFrame"
        | "AssemblyLinearVelocity"
        | "Velocity"
        | "AssemblyAngularVelocity"
        | "RotVelocity" => key,
        _ => return false,
    };
    let explicit = action
        .get("property")
        .or_else(|| action.get("key"))
        .and_then(Json::as_str);
    explicit != Some(mask_key)
        && action["_physics_fields"]
            .as_array()
            .is_some_and(|fields| fields.iter().any(|value| value.as_str() == Some(mask_key)))
}

#[cfg(test)]
pub(super) fn prepare<'a>(
    lua: &Lua,
    ctx: &WorldRef,
    actions: &'a [Json],
    previous: Option<u64>,
) -> Receipt<'a> {
    prepare_received(lua, ctx, actions, previous, &Default::default())
}

pub(super) fn prepare_received<'a>(
    lua: &Lua, ctx: &WorldRef, actions: &'a [Json], previous: Option<u64>,
    hierarchy: &super::hierarchy_events::Receipt,
) -> Receipt<'a> {
    prepare_where(lua, ctx, actions, previous, hierarchy, |_| true)
}

/// Snapshot changes have no intermediate values. Capture the Actor's
/// public reads and compare again after local overrides have been applied.
#[derive(Default)]
pub(super) struct Snapshot(Vec<(std::sync::Arc<str>, String, Option<Json>)>);

impl Snapshot {
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
    pub(super) fn capture(
        lua: &Lua, ctx: &WorldRef, actor: &world::World, root: &world::World,
        listened: &HashSet<std::sync::Arc<str>>,
    ) -> Self {
        let mut before = Vec::new();
        for id in listened {
            if actor.nodes.same_entry(id, &root.nodes) { continue; }
            let Some(class) = actor.nodes.live_class_name(id) else { continue };
            if root.nodes.live_class_name(id) != Some(class) { continue; }
            let fields = world::local_data(root, id).map(|data| &data.local_overrides);
            let mut keys = std::collections::BTreeSet::new();
            let all = super::signals::property_interest(lua, ctx, id, |key| {
                keys.insert(key.to_owned());
            });
            if all && world::class_is_a_pub(class, "ValueBase") {
                keys.insert("Value".into());
            } else if all {
                keys.insert("Name".into());
                let mut add = |key: &str| {
                    let public = public_alias(class, key).unwrap_or(key);
                    if !public.starts_with('_') { keys.insert(public.to_owned()); }
                };
                for w in [actor, root] {
                    w.nodes.with_node(id, |node| {
                        for key in node.local_overrides.keys() { add(key); }
                        for key in node.properties.keys() { add(key); }
                        if let Some(projected) = &node.projected {
                            if let rove_client_core::world::ReadOnlyField::Value(map) = projected.raw().properties() {
                                for key in map.keys() { add(key); }
                            }
                        }
                    });
                }
                if keys.contains("CFrame") && world::class_is_a_pub(class, "BasePart") {
                    keys.extend(["Position","Orientation","Rotation"].map(String::from));
                }
            }
            let mask = root.received_motion_masks.get(id).copied().unwrap_or_default();
            for key in keys {
                if fields.is_some_and(|fields| fields.solver_field(&key)) {
                    continue;
                }
                if mask != 0 {
                    let source = match key.as_str() {
                        "Position" | "Orientation" | "Rotation" => "CFrame",
                        k => k,
                    };
                    if mask & motion_bit(source) != 0
                        && !fields.is_some_and(|f| f.contains_key(source) || f.contains_key(&key))
                    { continue; }
                }
                // Dedicated hierarchy, lifecycle, wiring and mass observers own these.
                if matches!(key.as_str(), "Parent" | "ClassName" | "Mass" | "ReplicationPV")
                    || matches!((class,key.as_str()), ("Wire","Connected") | ("Player","Character")
                        | ("Camera", "ViewportSize" | "FieldOfView" | "DiagonalFieldOfView" | "MaxAxisFieldOfView")
                        | ("Players","LocalPlayer") | ("Workspace","CurrentCamera"))
                { continue; }
                let old = world::get_property_from_world(actor, id, &key).ok();
                before.push((id.clone(),key,old));
            }
        }
        Self(before)
    }

    pub(super) fn supplement(self, actor: &world::World, receipt: &mut Receipt<'_>, after_rows: usize) {
        if self.0.is_empty() { return; }
        // The last explicit write may differ from the committed value even
        // when the property returned to its original value. Rows are unordered.
        let mut last = HashMap::<(&str, &str), (usize, Option<&Json>)>::new();
        for (&index, changes) in &receipt.0 {
            for change in changes {
                let entry = last.entry((&change.id, &change.key)).or_insert((index, None));
                if index >= entry.0 { *entry = (index, change.value.as_deref()); }
            }
        }
        let mut changes = Vec::new();
        for (id,key,old) in self.0 {
            let direct = last.get(&(id.as_ref(), key.as_str()));
            // A journaled frame covers its own aliases (including silent
            // bulk moves), but not a later move present only in the snapshot.
            let frame = if matches!(key.as_str(), "Position" | "Orientation" | "Rotation") {
                last.get(&(id.as_ref(), "CFrame"))
                    .filter(|(index, _)| direct.is_none_or(|(i, _)| i <= index))
            } else { None };
            let derived;
            let baseline = if let Some((_, value)) = frame {
                let Some(value) = value else { continue };
                let Ok(alias) = super::movement::part_alias_from_frame(value, &key) else { continue };
                derived = alias;
                Some(&derived)
            } else {
                match direct {
                    // Derived events without a payload already use the final read.
                    Some((_, None)) => continue,
                    Some((_, value)) => *value,
                    // A key the journal moved without an event (a silent
                    // physics observation, then an equal explicit write)
                    // compares with the journal's own value, as the root does:
                    // the read from before the sync would replay the silent move.
                    None => receipt.2.get(id.as_ref()).and_then(|values| values.get(&key))
                        .and_then(Option::as_deref)
                        .or(old.as_ref()),
                }
            };
            let Ok(new) = world::get_property_from_world(actor, &id, &key) else { continue };
            let Some(class) = actor.nodes.live_class_name(&id) else { continue };
            if baseline.is_some_and(|v| member_equal(class, &key, v, &new)) { continue; }
            changes.push(Change { id: id.to_string(), key, value: Some(Cow::Owned(new)) });
        }
        if !changes.is_empty() {
            changes.sort_unstable_by(|a,b| (&a.id,&a.key).cmp(&(&b.id,&b.key)));
            receipt.0.insert(after_rows, changes);
        }
    }
}

/// Property keys whose change reaches engine state (joint graphs, joint poses)
/// through `world::emit_property_changed_value` even when no script listens.
const ENGINE_OBSERVED_KEYS: &[&str] = &[
    "Parent", "Anchored", "Enabled", "Part0", "Part1", "Attachment0", "Attachment1", "Mode",
    "RelativeTo", "Transform", "RobloxLocaleId",
];

/// `prepare` for an Actor VM refreshing from root: a property row is planned only
/// when its instance has a signal connection or waiter in this VM, or it changes a
/// key the engine itself watches. Publishing a change nobody listens to does
/// nothing else, and planning one (reading the old value) for every received row in
/// every Actor was most of the Actor refresh in a busy game.
pub(super) fn prepare_for_actor<'a>(
    lua: &Lua,
    ctx: &WorldRef,
    actions: &'a [Json],
    listened: &HashSet<std::sync::Arc<str>>,
) -> Receipt<'a> {
    if !actions.iter().any(relevant) {
        return Receipt::default();
    }
    prepare_where(lua, ctx, actions, None, &Default::default(), |action| {
        !relevant(action)
            || action["id"].as_str().is_some_and(|id| listened.contains(id))
            || any_field_key(action, |key| ENGINE_OBSERVED_KEYS.contains(&key) || matrix_field(key))
    })
}

fn prepare_where<'a>(
    lua: &Lua,
    ctx: &WorldRef,
    actions: &'a [Json],
    previous: Option<u64>,
    hierarchy: &super::hierarchy_events::Receipt,
    keep: impl Fn(&Json) -> bool,
) -> Receipt<'a> {
    // Each action is classified once: `keep` can build field maps and every lookup
    // below searched the action's JSON object again (four passes per received row).
    let fresh: Vec<bool> = actions
        .iter()
        .map(|a| previous.is_none_or(|seq| a["sequence"].as_u64().unwrap_or(0) > seq) && keep(a))
        .collect();
    let rows: Vec<bool> = actions.iter().zip(&fresh).map(|(a, &f)| f && relevant(a)).collect();
    let mut receipt = Receipt::default();
    if !rows.contains(&true) {
        return receipt;
    }
    let fresh_rows = || actions.iter().zip(&rows).filter(|(_, &row)| row).map(|(a, _)| a);
    let has_colors = fresh_rows().any(|action| {
        action["fields"].get("Color").is_some()
                || action["fields"].get("Color3uint8").is_some()
                || matches!(
                    action
                        .get("property")
                        .or_else(|| action.get("key"))
                        .and_then(Json::as_str),
                    Some("Color" | "Color3uint8")
                )
    });
    let observed = if has_colors {
        super::signals::observed_ids(lua, ctx, &["Changed", "property:BrickColor"])
    } else {
        HashMap::new()
    };
    let observed_color_ids = observed_union(&observed);
    let mass_observed = if fresh_rows().any(action_has_mass_input) {
        super::signals::observed_ids(lua, ctx, &["Changed", "property:Mass"])
    } else {
        HashMap::new()
    };
    let observed_mass_ids = observed_union(&mass_observed);
    let mut masses = HashMap::<String, super::geometry::part_mass_properties::Observation>::new();
    // Retain only touched values, not a second copy of each node's property map.
    let mut state = HashMap::<String, HashMap<String, Option<Cow<'_, Json>>>>::new();
    let mut angle_sources = HashMap::<&str, &'static str>::new();
    let mut created = HashMap::<&str, Cow<'_, Json>>::new();
    let mut group_nodes = HashMap::new();
    let mut group_parents = HashMap::new();
    let mut group_edits = HashMap::<&str, GroupEdit<'_>>::new();
    let track_groups = fresh_rows().any(|a| any_field_key(a, |k|
        matches!(k, "CollisionGroupId" | "CollisionGroup" | "CollisionGroupReplicate")));
    let streaming = previous.is_some() && ctx.borrow().tolerate_unknown_sets;
    // No baseline is needed for a create with no subsequent write. In
    // particular, do not build a second pending queue in set-only batches.
    let mut last_write = HashMap::new();
    if streaming && actions.iter().enumerate().any(|(i, a)| fresh[i] && a["kind"] == "create") {
        for (i, action) in actions.iter().enumerate().filter(|(i, _)| rows[*i]) {
            if let Some(id) = action["id"].as_str() { last_write.insert(id, i); }
        }
    }
    let mut retired = HashSet::new();
    let mut pending = HashMap::<&str, world::QueuedFields<'_>>::new();
    let mut consumed = HashSet::new();
    let mut aliases = HashMap::<String, HashMap<&'static str, Alias<'_>>>::new();
    let mut basepart_classes = HashMap::<String, bool>::new();
    for (index, action) in actions.iter().enumerate().filter(|&(i, _)| fresh[i]) {
        if streaming && matches!(action["kind"].as_str(), Some("remove" | "destroy")) {
            for id in action["id"].as_str().into_iter()
                .chain(action["ids"].as_array().into_iter().flatten().filter_map(Json::as_str))
                .chain(hierarchy.removed(index))
            {
                created.remove(id);
                if track_groups {
                    group_nodes.remove(id);
                    group_parents.remove(id);
                    group_edits.remove(id);
                }
                pending.remove(id);
                retired.insert(id);
                consumed.insert(id);
            }
            continue;
        }
        if action["kind"] == "create" {
            if let Some(id) = action["node"]["id"].as_str() {
                if track_groups {
                    group_nodes.insert(id, &action["node"]);
                    group_edits.remove(id);
                    if action["node"].get("parent").is_some() {
                        group_parents.remove(id);
                    }
                }
                if streaming && last_write.get(id).is_none_or(|&last| last <= index) {
                    pending.remove(id);
                    continue;
                }
                let mut node = Cow::Borrowed(&action["node"]);
                let mut motion_dates = None;
                if streaming {
                    retired.remove(id);
                    let world = ctx.borrow();
                    let mut early = pending.remove(id).unwrap_or_default();
                    if consumed.insert(id) {
                        for (key, update) in world.queued_properties(id) {
                            early.entry(key).or_insert((update.0, Cow::Borrowed(update.1)));
                        }
                    }
                    world::resolve_queued_aliases(&mut early, &action["node"], None);
                    if !early.is_empty() && (early.contains_key("ReplicationPV")
                        || node["properties"].get("ReplicationPV").is_some())
                    {
                        let mut dates = world::revisions_from_json(node.get("property_revisions"));
                        for key in world::MOTION_FIELDS.into_iter().chain(["ReplicationPV"]) {
                            if node["properties"].get(key).is_some() {
                                if !dates.contains_key(key) {
                                    dates.insert(key.into(), action["sequence"].as_u64().unwrap_or_default());
                                }
                            } else if let Some(&(sequence, _)) = early.get(key) {
                                dates.insert(key.into(), sequence);
                            }
                        }
                        motion_dates = Some(dates);
                    }
                    // As in apply_delta, queued mass reports and their inputs
                    // keep their original dates. Only fill missing dates on
                    // the create packet itself, never on a later projection.
                    let date_mass = observed_mass_ids.contains(id)
                        && early.keys().any(|key| geometry::part_mass_properties::is_input(key)
                            && node["properties"].get(*key).is_none())
                        && (node["property_revisions"].is_null() || node["property_revisions"].is_object());
                    if date_mass {
                        if let Some(props) = action["node"]["properties"].as_object() {
                            for key in props.keys().filter(|k| geometry::part_mass_properties::is_input(k)) {
                                if node["property_revisions"].get(key).is_none() {
                                    node.to_mut()["property_revisions"][key] = action["sequence"].clone();
                                }
                            }
                        }
                    }
                    for (key, (sequence, value)) in early {
                        match key {
                            "Parent" => (),
                            "Name" => {
                                if (node["_default_name"] == true || (node.get("name").is_none()
                                    && node["properties"].get("Name").is_none())) && value.is_string() {
                                    node.to_mut()["name"] = value.into_owned();
                                }
                            }
                            _ if node["properties"].get(key).is_none()
                                && (node["properties"].is_null() || node["properties"].is_object()) => {
                                node.to_mut()["properties"][key] = value.into_owned();
                                if date_mass && geometry::part_mass_properties::is_input(key) {
                                    node.to_mut()["property_revisions"][key] = Json::from(sequence);
                                }
                            }
                            _ => (),
                        }
                    }
                }
                state.remove(id);
                // Resolve only the motion columns. The create record may also
                // contain a large mesh or attribute map that can stay borrowed.
                if let Some(pv) = node["properties"].get("ReplicationPV") {
                    let dates = motion_dates.unwrap_or_else(|| world::revisions_from_json(node.get("property_revisions")));
                    let seq = dates.get("ReplicationPV").copied().unwrap_or_default();
                    if let Ok(mut row) = world::motion_row(pv.clone(), seq) {
                        let values = state.entry(id.to_owned()).or_default();
                        for key in world::MOTION_FIELDS {
                            if node["properties"].get(key).is_some()
                                && dates.get(key).copied().unwrap_or_default() >= seq { continue; }
                            let Some(value) = row.remove(key) else { continue };
                            remember_motion(values, key, value);
                        }
                    }
                }
                created.insert(id, node);
                aliases.remove(id);
                masses.remove(id);
            }
            continue;
        }
        if !rows[index] {
            continue;
        }
        let Some(id) = action["id"].as_str() else {
            continue;
        };
        if track_groups {
            if let Some(value) = super::hierarchy_events::parent_field(action) {
                group_parents.insert(id, world::ref_id(value));
            }
        }
        let class = created
            .get(id)
            .and_then(|n| n["class_name"].as_str())
            .map(str::to_owned)
            .or_else(|| {
                let w = ctx.borrow();
                if !streaming { w.nodes.class_name(id) }
                else if retired.contains(id) { None }
                else { w.nodes.live_class_name(id) }.map(str::to_owned)
            });
        let Some(class) = class else {
            if last_write.get(id).is_some_and(|&last| last > index) {
                let sequence = action["sequence"].as_u64().unwrap_or_default();
                let queued = pending.entry(id).or_default();
                queued.extend(fields(action).into_iter()
                    .map(|(key,value)| (key, (sequence,Cow::Borrowed(value)))));
                world::queue_motion_samples(queued, sequence);
            }
            continue;
        };
        let is_basepart = is_basepart_class(&class, &mut basepart_classes);
        let values = state.entry(id.to_owned()).or_default();
        let mut changes = Vec::new();
        let fields = fields(action);
        if track_groups && matches!(class.as_str(), "WorldModel" | "Workspace")
            && fields.keys().any(|key| matrix_field(key))
        {
            let edit = group_edits.entry(id).or_default();
            if let Some(&data) = fields.get("CollisionGroupData") {
                edit.matrix = Some((data, false));
            } else if let Some(&text) = fields.get("CollisionGroups") {
                edit.matrix = Some((text, true));
            }
            if let Some(inherit) = fields.get("UseWorkspaceCollisionGroups") {
                edit.inherit = inherit.as_bool();
            }
        }
        let received = previous.is_some() || action["sequence"].as_u64().is_some();
        if received && is_basepart && fields.contains_key("ReplicationPV") {
            if let Some(mut row) = packed_motion(action) {
                // Explicit fields win ties. Do not install the derived value
                // first or it would replace the baseline for the explicit edit.
                for key in world::MOTION_FIELDS {
                    if fields.contains_key(key) { continue; }
                    let Some(value) = row.remove(key) else { continue };
                    remember_motion(values, key, value);
                }
            }
        }
        let received_frame = fields
            .get("CFrame")
            .copied()
            .filter(|_| received && is_basepart);
        let mut derived_frame = None;
        if received && is_basepart && (received_frame.is_some()
            || fields.keys().any(|k| matches!(*k, "Position" | "Orientation" | "Rotation")))
            && !physics_silent(action, "CFrame")
        {
            // A prior receipt may have changed only part of the frame. Seed
            // from the public pose once, then compare each intermediate edit.
            if !values.contains_key("CFrame") {
                let (baseline, explicit_angles) = if let Some(node) = created.get(id) {
                    (node["properties"].get("CFrame").cloned(), false)
                } else {
                    let w = ctx.borrow();
                    let (position, angles) = geometry::pose_components(&w, id, true);
                    let raw = if !position && !angles {
                        world::get_property_from_world(&w, id, "CFrame").ok()
                    } else {
                        None
                    };
                    if raw.is_some() {
                        (raw, false)
                    } else {
                        let frame = geometry::current_part_frame(&w, id, true).ok()
                            .map(|cf| super::movement::encode_frame(&cf));
                        let explicit = angles || !position
                            || world::get_property_from_world(&w, id, "CFrame").is_err();
                        (frame, explicit)
                    }
                };
                if let Some(cf) = baseline {
                    remember_motion(values, "CFrame", cf);
                    // An explicit Euler field retains its float precision.
                    // Only the opposite order is rounded to millidegrees.
                    if explicit_angles {
                        let w = ctx.borrow();
                        let revision = |key| world::property_revision_in(&w,id,key).unwrap_or(0);
                        for (key, other) in [("Orientation","Rotation"), ("Rotation","Orientation")] {
                            if revision(key) >= revision(other) {
                                if let Ok(value) = world::get_property_from_world(&w,id,key) {
                                    values.insert(key.into(), Some(Cow::Owned(value)));
                                }
                            }
                        }
                    }
                } else if !values.contains_key("Position") {
                    // No complete pose yet. Keep the components that are
                    // already readable, including the opposite Euler order.
                    // Preserve the source order for later reconstruction:
                    // rounding the other alias to millidegrees loses precision.
                    for key in ["Position", "Orientation", "Rotation"] {
                        let value = initial(ctx, id, key, created.get(id).map(Cow::as_ref));
                        values.insert(key.into(), value.map(Cow::Owned));
                    }
                    if let Some(key) = ["Orientation","Rotation"].into_iter()
                        .filter(|key| values[*key].is_some())
                        .max_by_key(|key| (world::get_property_revision(ctx,id,key), *key == "Orientation"))
                    {
                        angle_sources.insert(id, key);
                    }
                    for (key, other) in [("Orientation","Rotation"), ("Rotation","Orientation")] {
                        if values[other].is_none() {
                            if let Some(rotation) = values[key].as_deref()
                                .and_then(|v| geometry::part_angle_rotation(v,key).ok())
                            {
                                values.insert(other.into(), Some(Cow::Owned(angle_value(rotation, other))));
                            }
                        }
                    }
                }
            }
            if received_frame.is_none() {
                if let Some(old) = values.get("CFrame").and_then(Option::as_deref) {
                    if let Some(next) = edit_frame(old, &fields) {
                        if !property_equal("CFrame", old, &next) {
                            changes.push(Change { id: id.to_owned(), key: "CFrame".into(), value: None });
                        }
                        derived_frame = Some(next);
                    }
                } else {
                    // Compare each visible component independently. In
                    // particular, rotation is readable without a position.
                    let position = fields.get("Position").copied()
                        .or_else(|| values.get("Position")?.as_deref())
                        .and_then(frame_position);
                    let source = ["Orientation","Rotation"].into_iter()
                        .find_map(|key| fields.get(key).map(|v| (key,*v)));
                    let rotation = source.or_else(|| {
                            let key = *angle_sources.get(id)?;
                            Some((key, values.get(key)?.as_deref()?))
                        })
                        .and_then(|(key,value)| geometry::part_angle_rotation(value,key).ok());
                    if let Some(rotation) = rotation {
                        if let Some(position) = position {
                            let frame = super::cframe::CFrameValue::new(position, rotation);
                            derived_frame = Some(super::movement::encode_frame(&frame));
                            changes.push(Change { id: id.to_owned(), key: "CFrame".into(), value: None });
                        } else {
                            if let Some((key,_)) = source {
                                angle_sources.insert(id, key);
                            }
                            for key in ["Orientation","Rotation"] {
                                if fields.contains_key(key) { continue; }
                                let next = angle_value(rotation,key);
                                if !values.get(key).and_then(Option::as_deref)
                                    .is_some_and(|old| property_equal(key,old,&next))
                                {
                                    changes.push(Change { id: id.to_owned(), key: key.into(), value: None });
                                }
                                values.insert(key.into(), Some(Cow::Owned(next)));
                            }
                        }
                    }
                }
            }
        }
        let received_frame = received_frame.or(derived_frame.as_ref());
        let mut public_aliases = BTreeMap::new();
        for key in fields.keys() {
            if !received && *key == "CollisionGroupId" { continue; }
            if let Some(public) = public_alias(&class, key) {
                public_aliases.insert(public, world_aliases::wire_key(&class, public).unwrap());
            }
        }
        for (&key, &value) in &fields {
            if received && is_basepart && key == "ReplicationPV" { continue; }
            if key == "Mass" && is_basepart {
                continue; // Compare the resolved mass once below, including derived changes.
            }
            if (received || key != "CollisionGroupId") && public_alias(&class, key).is_some() {
                continue;
            }
            // A received canonical frame clears local aliases. Equal-revision
            // explicit aliases are also subordinate to CFrame in public reads.
            if received_frame.is_some() && matches!(key, "Position" | "Orientation" | "Rotation") {
                continue;
            }
            if matches!(key, "Parent" | "ClassName")
                || (class == "Player" && key == "Character")
                || key == world::EXPLICIT_PIVOT
                || (action["_pivot_cframe_only"].as_bool() == Some(true)
                    && matches!(key, "Position" | "Orientation" | "Rotation"))
                || (key == "Name" && !value.is_string())
            {
                continue;
            }
            // A physics-only field is silent to property listeners. Avoid
            // decoding its previous projected value, but keep the comparison
            // state current for a later explicit change in this same batch.
            if received && is_basepart && physics_silent(action, key) {
                values.insert(key.to_owned(), Some(Cow::Borrowed(value)));
                continue;
            }
            // A host record can mask a received party or locale, and a
            // simultaneous identity change may select a different record.
            // Compare the resolved values once the transaction is applied.
            if class == "Player" && matches!(key, "PartyId" | "LocaleId") && !created.contains_key(id) {
                receipt.1.push(id);
                continue;
            }
            if class == "LocalizationService" && key == "RobloxLocaleId" {
                receipt.1.push(id);
            }
            let creator = class == "DataModel" && matches!(key, "CreatorId" | "CreatorType");
            // Even a matching explicit owner field disables the product
            // fallback for its counterpart.
            if creator { receipt.1.push(id); }
            let old = values.entry(key.to_owned()).or_insert_with(|| {
                if creator && !created.contains_key(id) {
                    world::visible_creator(lua, ctx, id, key).map(Cow::Owned)
                } else {
                    initial(ctx, id, key, created.get(id).map(Cow::as_ref)).map(Cow::Owned)
                }
            });
            if !old.as_ref().is_some_and(|old| member_equal(&class, key, old, value)) {
                if matches!((class.as_str(), key), ("Player", "UserId")
                    | ("DataModel", "PlaceId" | "GameId")) {
                    receipt.1.push(id);
                }
                changes.push(Change {
                    id: id.to_owned(),
                    key: key.to_owned(),
                    value: Some(Cow::Borrowed(value)),
                });
            }
            *old = Some(Cow::Borrowed(value));
        }
        if let Some(frame) = received_frame {
            for key in ["Position", "Orientation", "Rotation"] {
                // A translation never changes the existing Euler reports.
                if derived_frame.is_some() && key != "Position"
                    && !fields.contains_key("Orientation") && !fields.contains_key("Rotation")
                {
                    continue;
                }
                let silent_physics = physics_silent(action, "CFrame");
                let old = values.entry(key.to_owned()).or_insert_with(|| {
                    if silent_physics {
                        None
                    } else {
                        created
                            .get(id)
                            .and_then(|node| node["properties"].get("CFrame"))
                            .map(|frame| super::movement::part_alias_from_frame(frame, key).ok())
                            .unwrap_or_else(|| initial(ctx, id, key, created.get(id).map(Cow::as_ref)))
                            .map(Cow::Owned)
                    }
                });
                let next = if derived_frame.is_some() && fields.contains_key(key) {
                    Some(Cow::Borrowed(fields[key]))
                } else {
                    super::movement::part_alias_from_frame(frame, key).ok().map(Cow::Owned)
                };
                let changed = !silent_physics && match (old.as_deref(), next.as_deref()) {
                    (Some(a), Some(b)) => !property_equal(key, a, b),
                    (None, None) => false,
                    _ => true,
                };
                if changed && action["_pivot_cframe_only"].as_bool() != Some(true) {
                    changes.push(Change {
                        id: id.to_owned(),
                        key: key.to_owned(),
                        value: None,
                    });
                }
                *old = next;
            }
        }
        if let Some(frame) = derived_frame {
            values.insert("CFrame".into(), Some(Cow::Owned(frame)));
        }
        for (public, wire) in public_aliases {
            let table = std::cell::OnceCell::new();
            let groups = || table.get_or_init(|| creation_groups(&ctx.borrow(), id, &group_nodes, &group_parents, &group_edits).ok()).as_ref();
            let group_name = |number| {
                if number == 0 { return "Default".to_owned(); }
                groups().map_or("Default", |t| geometry::numeric_group_name(t, number)).to_owned()
            };
            let group_id = |name: &str| {
                if name == "Default" { return 0; }
                groups().map_or(-1, |t| geometry::group_id_in_table(t, name))
            };
            let watch_brick = public == "Color" && observed_color_ids.contains(id);
            let alias = aliases
                .entry(id.to_owned())
                .or_default()
                .entry(public)
                .or_insert_with(|| {
                    Alias::new(
                        ctx,
                        id,
                        &class,
                        public,
                        wire,
                        created.get(id).map(Cow::as_ref),
                        watch_brick,
                        group_name,
                    )
                });
            let group_context_changed = !group_parents.is_empty() || !group_edits.is_empty();
            if group_context_changed {
                if let Some(number) = alias.numeric_group {
                    alias.current = Some(Cow::Owned(Json::String(group_name(number))));
                }
            }
            let old_brick = alias.brick.clone();
            // Only resolve numeric IDs for listeners. Keep the intermediate
            // ID across actions, even when a batch ends where it started.
            let watch_id = public == "CollisionGroup"
                && super::signals::has_receivers(lua, ctx, id, "property:CollisionGroupId").unwrap_or(false);
            let old_id = watch_id.then(|| {
                if group_context_changed {
                    return group_id(alias.current.as_deref().and_then(Json::as_str).unwrap_or("Default"));
                }
                values.get("CollisionGroupId").and_then(Option::as_deref).and_then(Json::as_i64)
                    .or_else(|| (!created.contains_key(id)).then(|| super::geometry::current_group_id(ctx, id).ok()).flatten())
                    .unwrap_or_else(|| {
                        let name = alias.current.as_deref().and_then(Json::as_str).unwrap_or("Default");
                        group_id(name)
                    })
            });
            if alias.update(group_name, &class, public, wire, &fields, received) {
                changes.push(Change {
                    id: id.to_owned(),
                    key: public.to_owned(),
                    // ValueBase.Changed delivers the number at this receipt,
                    // not the final value after the entire batch is applied.
                    value: if public == "Value" { alias.current.clone() } else { None },
                });
            }
            if let Some(old) = old_id {
                let name = alias.current.as_deref().and_then(Json::as_str).unwrap_or("Default");
                let new = group_id(name);
                if new != old {
                    values.insert("CollisionGroupId".into(), Some(Cow::Owned(Json::from(new))));
                    changes.push(Change { id: id.to_owned(), key: "CollisionGroupId".into(), value: None });
                }
            }
            if watch_brick && old_brick != alias.brick {
                changes.push(Change {
                    id: id.to_owned(),
                    key: "BrickColor".into(),
                    value: None,
                });
            }
        }
        if is_basepart
            && observed_mass_ids.contains(id)
            && fields
                .keys()
                .any(|k| super::geometry::part_mass_properties::is_input(k))
        {
            if !masses.contains_key(id) {
                let observation = created
                    .get(id)
                    .map(|n| super::geometry::part_mass_properties::Observation::created(ctx, n))
                    .or_else(|| {
                        super::geometry::part_mass_properties::Observation::capture(ctx, id).ok()
                    });
                if let Some(observation) = observation {
                    masses.insert(id.to_owned(), observation);
                }
            }
            if let Some(mass) = masses.get_mut(id) {
                let old = mass.read().ok();
                mass.update(&fields, action["sequence"].as_u64());
                let next = mass.read().ok();
                if next.is_some() && old != next {
                    changes.push(Change {
                        id: id.to_owned(),
                        key: "Mass".into(),
                        value: None,
                    });
                }
            }
        }
        // A physics observation advances the comparison state above, including
        // derived pose aliases, but does not emit BasePart property signals.
        // Keeping state is important for a later explicit edit in this batch.
        if received && is_basepart {
            if let Some(physics) = action["_physics_fields"].as_array() {
                let explicit = action
                    .get("property")
                    .or_else(|| action.get("key"))
                    .and_then(Json::as_str);
                let silent = |key: &str| {
                    explicit != Some(key) && physics.iter().any(|v| v.as_str() == Some(key))
                };
                changes.retain(|change| {
                    // Only the fixed motion set is eligible. A malformed mask
                    // cannot suppress unrelated properties such as Color.
                    !match change.key.as_str() {
                        "Position" | "Orientation" | "Rotation" => silent("CFrame"),
                        key @ ("ReplicationPV"
                        | "CFrame"
                        | "AssemblyLinearVelocity"
                        | "Velocity"
                        | "AssemblyAngularVelocity"
                        | "RotVelocity") => silent(key),
                        _ => false,
                    }
                });
            }
        }
        // The public color changed above; its palette projection changes only
        // when the nearest named color changes. Do not scan the palette without receivers.
        if !changes.is_empty() {
            changes.sort_by(|a, b| a.key.cmp(&b.key));
            receipt.0.insert(index, changes);
        }
    }
    receipt.2 = state;
    receipt
}

fn angle_value(rotation: [f64; 9], key: &str) -> Json {
    serde_json::json!({"$vector3":super::movement::part_euler_angles(rotation, key == "Orientation")})
}

fn frame_position(value: &Json) -> Option<[f64; 3]> {
    let xyz = value.get("$vector3")?.as_array()?;
    if xyz.len() != 3 { return None; }
    let mut position = [0.; 3];
    for (component, value) in position.iter_mut().zip(xyz) {
        *component = value.as_f64().filter(|v| v.is_finite() && v.abs() <= f32::MAX as f64)?;
    }
    Some(position)
}

fn edit_frame(previous: &Json, fields: &BTreeMap<&str, &Json>) -> Option<Json> {
    let mut frame = super::movement::cframe_from_json(previous).ok()?;
    if let Some(value) = fields.get("Position") {
        frame.position = frame_position(value)?;
    }
    for key in ["Orientation", "Rotation"] {
        if let Some(value) = fields.get(key) {
            frame.rotation = geometry::part_angle_rotation(value, key).ok()?;
            break;
        }
    }
    Some(super::movement::encode_frame(&frame))
}

fn remember_motion(values: &mut HashMap<String, Option<Cow<'_, Json>>>, key: &str, value: Json) {
    if key == "CFrame" {
        for alias in ["Position", "Orientation", "Rotation"] {
            let derived = super::movement::part_alias_from_frame(&value, alias).ok();
            values.insert(alias.into(), derived.map(Cow::Owned));
        }
    }
    values.insert(key.into(), Some(Cow::Owned(value)));
}

#[cfg(test)]
mod tests {
    use super::world::World;
    use super::*;
    use crate::{engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView};
    use rove_client_core::{schema::Schema, world::WorldStore};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};
    #[test]
    fn any_field_key_matches_the_keys_fields_collects() {
        let actions = [
            json!({"kind":"set","id":"a","fields":{"Anchored":true,"Size":[1,1,1]}}),
            json!({"kind":"set","id":"a","property":"Parent","value":"b"}),
            json!({"kind":"set_property","id":"a","key":"Transform","value":null}),
            json!({"kind":"set","id":"a","property":"Parent"}),
            json!({"kind":"set","id":"a","fields":{},"key":"Name","value":"x"}),
            json!({"kind":"set","id":"a","fields":{"Color":1},"property":"Mode","key":"Parent","value":2}),
            json!({"kind":"create","node":{"id":"c"}}),
        ];
        for action in &actions {
            let keys: Vec<&str> = fields(action).keys().copied().collect();
            for probe in ["Anchored", "Size", "Parent", "Transform", "Name", "Color", "Mode", "Missing"] {
                assert_eq!(any_field_key(action, |key| key == probe), keys.contains(&probe), "{action} {probe}");
            }
            assert_eq!(
                any_field_key(action, |key| ENGINE_OBSERVED_KEYS.contains(&key)),
                keys.iter().any(|key| ENGINE_OBSERVED_KEYS.contains(key)),
                "{action}"
            );
        }
    }

    #[test]
    fn property_planning_only_materializes_the_touched_record() {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game"}),
            json!({"id":"folder","class_name":"Folder","name":"folder"}),
        ];
        for i in 0..1000 {
            nodes.push(
                json!({"id":format!("p{i}"),"class_name":"Part","name":"part","parent":"folder"}),
            );
        }
        let store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":nodes})).unwrap();
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![],
            properties: vec![],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 0,
            decoded_bytes: 0,
        };
        let view = SharedWorldView::projected(
            store.view(),
            ProjectionContext::new(&schema, HashMap::new()).unwrap(),
        );
        let ctx = Rc::new(RefCell::new(
            World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}), Some(&view))
                .unwrap(),
        ));
        let lua = Lua::new();
        let before = ctx.borrow().nodes.materialized_count();
        let unrelated_actions = [
            json!({"kind":"attribute","sequence":1,"id":"p0","attribute_update":{"name":"Score","known":true,"value":1}}),
        ];
        let unrelated = prepare(&lua, &ctx, &unrelated_actions, Some(0));
        assert!(unrelated.0.is_empty());
        assert_eq!(ctx.borrow().nodes.materialized_count(), before);
        let actions = [
            json!({"kind":"set","sequence":1,"id":"p0","fields":{"Transparency":0.5}}),
            json!({"kind":"set","sequence":2,"id":"p0","property":"Transparency","value":0.5}),
        ];
        let properties = prepare(&lua, &ctx, &actions, Some(0));
        assert_eq!(properties.0.len(), 1);
        assert_eq!(properties.0[&0][0].key, "Transparency");
        assert_eq!(properties.0[&0][0].value.as_deref(), Some(&json!(0.5)));
        assert!(std::ptr::eq(
            properties.0[&0][0].value.as_deref().unwrap(),
            &actions[0]["fields"]["Transparency"]
        ));
        // Planning reads the old value through a temporary Node.
        assert_eq!(ctx.borrow().nodes.materialized_count(), before);
        let alias_actions = [
            json!({"kind":"set","sequence":1,"id":"p1","fields":{"Color3uint8":{"$color3":[1,0,0]}}}),
            json!({"kind":"set","sequence":2,"id":"p1","fields":{"Color3uint8":{"$color3":[1.0,0.0,0.0]}}}),
        ];
        let aliases = prepare(&lua, &ctx, &alias_actions, Some(0));
        assert_eq!(aliases.0.len(), 1);
        assert_eq!(aliases.0[&0][0].key, "Color");
        assert!(aliases.0[&0][0].value.is_none());
        // Only the wire-alias planning path expands its record.
        assert_eq!(ctx.borrow().nodes.materialized_count(), before + 1);
    }

    #[test]
    fn queued_aliases_select_the_same_event_baseline_across_receipt_splits() {
        for (public, wire, class) in [
            ("Value","value","IntConstrainedValue"),
            ("Heat","heat_xml","Fire"),
            ("MaxFrictionTorque","MaxFrictionTorqueXml","BallSocketConstraint"),
        ] {
            for supplied in [false,true] {
                let node_props = if supplied { json!({(wire):7}) } else { json!({}) };
                let baseline = if supplied {7} else {5};
                let actions = [
                    json!({"kind":"set","sequence":1,"id":"late","fields":{(public):3}}),
                    json!({"kind":"set","sequence":2,"id":"late","fields":{(wire):5}}),
                    json!({"kind":"create","sequence":3,"node":{"id":"late","class_name":class,"properties":node_props}}),
                    json!({"kind":"set","sequence":4,"id":"late","fields":{(public):baseline}}),
                    json!({"kind":"set","sequence":5,"id":"late","fields":{(wire):3}}),
                ];
                for split in 0..=3 {
                    let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}),None).unwrap();
                    w.tolerate_unknown_sets = true;
                    if split > 0 {
                        w.apply_delta(&json!({"version":1,"delta":true,"sequence":split,"actions":&actions[..split]}),None).unwrap();
                    }
                    let ctx = Rc::new(RefCell::new(w));
                    let receipt = prepare(&Lua::new(),&ctx,&actions,Some(split as u64));
                    assert_eq!(receipt.rows(),1,"{class} split={split} supplied={supplied}: {:?}",receipt.0.keys());
                    let changes = &receipt.0[&4];
                    assert_eq!(changes.len(),1);
                    assert_eq!(changes[0].key,public);
                    if public == "Value" { assert_eq!(changes[0].value.as_deref(),Some(&json!(3))); }
                }
            }
        }
    }

    #[test]
    fn numeric_material_receipts_preserve_mass_and_enum_equivalence() -> mlua::Result<()> {
        use crate::rust_host::signals;
        let actions = [
            json!({"kind":"create","sequence":1,"node":{"id":"p","class_name":"Part","properties":{
                "Size":{"$vector3":[2,2,2]},"Shape":1,"Material":256,"MaterialVariant":"",
                "CustomPhysicalProperties":null}}}),
            json!({"kind":"set","sequence":2,"id":"p","fields":{"Size":{"$vector3":[4,2,2]}}}),
            json!({"kind":"set","sequence":3,"id":"p","fields":{"Material":{"$enum":{"type":"Material","value":256}}}}),
            json!({"kind":"set","sequence":4,"id":"p","fields":{"Material":512}}),
            json!({"kind":"set","sequence":5,"id":"p","fields":{"Material":512}}),
        ];
        for split in 0..actions.len() {
            let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,"initial_replication_complete":true,
                "services":{"MaterialService":"ms"},"nodes":[
                    {"id":"game","class_name":"DataModel","name":"game"},
                    {"id":"ms","class_name":"MaterialService","parent":"game","received_creation_complete":true}
                ]}),None).unwrap();
            if split > 0 {
                w.apply_delta(&json!({"version":1,"delta":true,"sequence":split,"actions":&actions[..split]}),None).unwrap();
            }
            let ctx = Rc::new(RefCell::new(w));
            let lua = Lua::new();
            signals::install(&lua, &ctx)?;
            signals::connect_owned(&lua,&ctx,"p","property:Mass",lua.create_function(|_, (): ()| Ok(()))?,"test",false)?;
            let receipt = prepare(&lua,&ctx,&actions,Some(split as u64));
            for (key, expected) in [("Mass",vec![1,3]), ("Material",vec![3])] {
                let mut events: Vec<_> = receipt.0.iter().filter(|(_, changes)| changes.iter().any(|c| c.key == key))
                    .map(|(&i,_)| i).collect();
                events.sort_unstable();
                assert_eq!(events, expected.into_iter().filter(|i| *i >= split).collect::<Vec<_>>(), "{key} split={split}");
            }
        }
        Ok(())
    }

    #[test]
    fn created_mass_events_use_received_material_catalog() -> mlua::Result<()> {
        use crate::rust_host::signals;
        let actions = [
            json!({"kind":"create","sequence":1,"node":{"id":"p","class_name":"Part","parent":"ws",
                "properties":{"shape":1,"Size":{"$vector3":[2,2,2]},"MaterialVariantSerialized":"Dense",
                    "CustomPhysicalProperties":null,"Material":{"$enum":{"type":"Material","value":256}}}}}),
            json!({"kind":"set","sequence":2,"id":"p","fields":{"Size":{"$vector3":[2,2,2]}}}),
            json!({"kind":"set","sequence":3,"id":"p","fields":{"Size":{"$vector3":[4,2,2]}}}),
            json!({"kind":"set","sequence":4,"id":"p","fields":{"Mass":32}}),
            json!({"kind":"set","sequence":5,"id":"p","fields":{"MaterialVariant":"Light"}}),
        ];
        for split in (0..actions.len()).rev() {
            let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,
                "services":{"Workspace":"ws","MaterialService":"ms"},"nodes":[
                    {"id":"game","class_name":"DataModel","name":"game"},
                    {"id":"ws","class_name":"Workspace","parent":"game"},
                    {"id":"ms","class_name":"MaterialService","parent":"game"},
                    {"id":"dense","class_name":"MaterialVariant","name":"Dense","parent":"ms","properties":{
                        "BaseMaterial":{"$enum":{"type":"Material","value":256}},
                        "CustomPhysicalProperties":{"$physical_properties":[2,0.5,0.25,1,1,0]}}},
                    {"id":"light","class_name":"MaterialVariant","name":"Light","parent":"ms","properties":{
                        "BaseMaterial":{"$enum":{"type":"Material","value":256}},
                        "CustomPhysicalProperties":{"$physical_properties":[1,0.5,0.25,1,1,0]}}}
                ]}),None).unwrap();
            if split > 0 {
                w.apply_delta(&json!({"version":1,"delta":true,"sequence":split,"actions":&actions[..split]}),None).unwrap();
            }
            let ctx = Rc::new(RefCell::new(w));
            let lua = Lua::new();
            signals::install(&lua, &ctx)?;
            signals::connect_owned(&lua,&ctx,"p","property:Mass",lua.create_function(|_, (): ()| Ok(()))?,"test",false)?;
            let receipt = prepare(&lua,&ctx,&actions,Some(split as u64));
            let mut events: Vec<_> = receipt.0.iter().filter(|(_, changes)| changes.iter().any(|c| c.key == "Mass"))
                .map(|(&i,_)| i).collect();
            events.sort_unstable();
            assert_eq!(events, [2,4].into_iter().filter(|i| *i >= split).collect::<Vec<_>>(), "split={split}");
        }
        Ok(())
    }

    #[test]
    fn queued_mass_events_match_creation_revisions() -> mlua::Result<()> {
        use crate::rust_host::signals;
        for (report_first, stale) in [(true,false), (false,false), (false,true)] {
            let mut early = json!({"Mass":17});
            let mut props = json!({"Size":{"$vector3":[2,2,2]},"Shape":1,
                "CustomPhysicalProperties":{"$physical_properties":[1,0.3,0.5,1,1]}});
            if !report_first { std::mem::swap(&mut early, &mut props); }
            let revisions = if stale { json!({"Mass":1}) } else { json!({}) };
            let expected = if report_first || stale { 8 } else { 17 };
            let actions = [
                json!({"kind":"set","sequence":2,"id":"p","fields":early}),
                json!({"kind":"create","sequence":3,"node":{"id":"p","class_name":"Part",
                    "properties":props,"property_revisions":revisions}}),
                json!({"kind":"set","sequence":4,"id":"p","fields":{"Mass":expected}}),
                json!({"kind":"set","sequence":5,"id":"p","fields":{"Mass":12}}),
            ];
            for split in (0..=2).rev() {
                let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}),None).unwrap();
                w.tolerate_unknown_sets = true;
                let seq = if split == 0 { 0 } else { split + 1 };
                if split != 0 {
                    w.apply_delta(&json!({"version":1,"delta":true,"sequence":seq,"actions":&actions[..split]}),None).unwrap();
                }
                let ctx = Rc::new(RefCell::new(w));
                let lua = Lua::new();
                signals::install(&lua, &ctx)?;
                signals::connect_owned(&lua,&ctx,"p","property:Mass",lua.create_function(|_, (): ()| Ok(()))?,"test",false)?;
                let receipt = prepare(&lua,&ctx,&actions,Some(seq as u64));
                assert_eq!(receipt.rows(),1,"split={split} first={report_first} stale={stale}: {:?}",receipt.0.keys());
                assert_eq!(receipt.0[&3][0].key,"Mass");
            }
        }
        Ok(())
    }

    #[test]
    fn collision_group_events_follow_table_and_inheritance_edits() {
        let actions = [
            json!({"kind":"set","sequence":1,"id":"p","fields":{"CollisionGroupId":3}}),
            json!({"kind":"set","sequence":2,"id":"model","fields":{"CollisionGroups":"Default^0^-1\\Inside^3^-1"}}),
            json!({"kind":"set","sequence":3,"id":"p","fields":{"CollisionGroup":"Inside"}}),
            json!({"kind":"set","sequence":4,"id":"model","fields":{"UseWorkspaceCollisionGroups":true}}),
            json!({"kind":"set","sequence":5,"id":"p","fields":{"CollisionGroupId":3}}),
            json!({"kind":"set","sequence":6,"id":"ws","property":"CollisionGroups","value":"Default^0^-1\\Renamed^3^-1"}),
            json!({"kind":"set","sequence":7,"id":"p","fields":{"CollisionGroup":"Renamed"}}),
            json!({"kind":"set","sequence":8,"id":"model","fields":{"UseWorkspaceCollisionGroups":false}}),
            json!({"kind":"set","sequence":9,"id":"p","fields":{"CollisionGroupId":3}}),
            json!({"kind":"set","sequence":10,"id":"model","fields":{"CollisionGroupData":""}}),
            json!({"kind":"set","sequence":11,"id":"p","fields":{"CollisionGroup":"Default"}}),
        ];
        for split in (0..actions.len()).rev() {
            let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[
                {"id":"ws","class_name":"Workspace","properties":{"CollisionGroups":"Default^0^-1\\Outside^3^-1"}},
                {"id":"model","class_name":"WorldModel","parent":"ws","properties":{"CollisionGroupData":""}},
                {"id":"p","class_name":"Part","parent":"model","properties":{"CollisionGroupId":3}}
            ],"services":{"Workspace":"ws"}}),None).unwrap();
            if split > 0 {
                w.apply_delta(&json!({"version":1,"delta":true,"sequence":split,"actions":&actions[..split]}),None).unwrap();
            }
            let ctx = Rc::new(RefCell::new(w));
            let receipt = prepare(&Lua::new(), &ctx, &actions, Some(split as u64));
            let mut events: Vec<_> = receipt.0.iter().filter(|(_, changes)| changes.iter().any(|c| c.key == "CollisionGroup"))
                .map(|(&i,_)| i).collect();
            events.sort_unstable();
            assert_eq!(events, [4,8].into_iter().filter(|i| *i >= split).collect::<Vec<_>>(), "split={split}");
        }
    }

    #[test]
    fn collision_group_events_follow_reparented_ancestors() {
        let actions = [
            json!({"kind":"set","sequence":1,"id":"p","fields":{"CollisionGroupId":3}}),
            json!({"kind":"set","sequence":2,"id":"folder","fields":{"Parent":{"$ref":"model"}}}),
            json!({"kind":"set","sequence":3,"id":"p","fields":{"CollisionGroup":"Inside"}}),
            json!({"kind":"set","sequence":4,"id":"p","fields":{"CollisionGroupId":3}}),
            json!({"kind":"set","sequence":5,"id":"folder","property":"Parent","value":{"$ref":"ws"}}),
            json!({"kind":"set","sequence":6,"id":"p","fields":{"CollisionGroup":"Outside"}}),
            json!({"kind":"set","sequence":7,"id":"p","fields":{"CollisionGroupId":0}}),
        ];
        for split in (0..=6).rev() {
            let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[
                {"id":"ws","class_name":"Workspace","properties":{"CollisionGroups":"Default^0^-1\\Outside^3^-1"}},
                {"id":"model","class_name":"WorldModel","parent":"ws","properties":{"CollisionGroups":"Default^0^-1\\Inside^3^-1"}},
                {"id":"folder","class_name":"Folder","parent":"ws","properties":{}},
                {"id":"p","class_name":"Part","parent":"folder","properties":{"CollisionGroupId":3}}
            ],"services":{"Workspace":"ws"}}),None).unwrap();
            if split > 0 {
                w.apply_delta(&json!({"version":1,"delta":true,"sequence":split,"actions":&actions[..split]}),None).unwrap();
            }
            let ctx = Rc::new(RefCell::new(w));
            let receipt = prepare(&Lua::new(), &ctx, &actions, Some(split as u64));
            let events: Vec<_> = receipt.0.iter().filter(|(_, changes)| changes.iter().any(|c| c.key == "CollisionGroup"))
                .map(|(&i,_)| i).collect();
            assert_eq!(events, [6], "split={split}");
        }
    }

    #[test]
    fn collision_group_events_follow_new_world_model_ancestry() {
        for inherit in [false, true] {
            let expected = if inherit { "Outside" } else { "Inside" };
            let actions = [
                json!({"kind":"create","sequence":1,"node":{"id":"model","class_name":"WorldModel","parent":"ws",
                    "properties":{"UseWorkspaceCollisionGroups":inherit,"CollisionGroups":"Default^0^-1\\Inside^3^-1"}}}),
                json!({"kind":"create","sequence":2,"node":{"id":"folder","class_name":"Folder","parent":"model"}}),
                json!({"kind":"create","sequence":3,"node":{"id":"p","class_name":"Part","parent":"folder","properties":{"CollisionGroupId":3}}}),
                json!({"kind":"set","sequence":4,"id":"p","fields":{"CollisionGroup":expected}}),
                json!({"kind":"set","sequence":5,"id":"p","fields":{"CollisionGroupId":3}}),
                json!({"kind":"set","sequence":6,"id":"p","fields":{"CollisionGroupId":0}}),
            ];
            for split in (0..=5).rev() {
                let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[
                    {"id":"ws","class_name":"Workspace","properties":{"CollisionGroups":"Default^0^-1\\Outside^3^-1"}}
                ],"services":{"Workspace":"ws"}}),None).unwrap();
                w.tolerate_unknown_sets = true;
                if split > 0 {
                    w.apply_delta(&json!({"version":1,"delta":true,"sequence":split,"actions":&actions[..split]}),None).unwrap();
                }
                let ctx = Rc::new(RefCell::new(w));
                let receipt = prepare(&Lua::new(), &ctx, &actions, Some(split as u64));
                assert_eq!(receipt.rows(), 1, "inherit={inherit} split={split}: {:?}", receipt.0.keys());
                assert_eq!(receipt.0[&5][0].key, "CollisionGroup");
            }
        }
    }

    #[test]
    fn creation_alias_events_agree_with_split_world_reads() {
        for (class, public, props, same, changed) in [
            ("WeldConstraint", "Part0", json!({"Part0":{"$ref":"a"},"Part0Internal":{"$ref":"b"}}), json!({"$ref":"b"}), json!({"$ref":"a"})),
            ("WeldConstraint", "Part1", json!({"Part1":{"$ref":"a"},"Part1Internal":null}), Json::Null, json!({"$ref":"a"})),
            ("Part", "CollisionGroup", json!({"CollisionGroupId":0}), json!("Default"), json!("Players")),
            ("Part", "CollisionGroup", json!({"CollisionGroupId":0,"CollisionGroupReplicate":"\u{3}Players"}), json!("Players"), json!("Default")),
        ] {
            let actions = [
                json!({"kind":"create","sequence":1,"node":{"id":"late","class_name":class,"properties":props}}),
                json!({"kind":"set","sequence":2,"id":"late","fields":{(public):same}}),
                json!({"kind":"set","sequence":3,"id":"late","fields":{(public):changed}}),
            ];
            for split in [1, 0] {
                let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}),None).unwrap();
                if split == 1 {
                    w.apply_delta(&json!({"version":1,"delta":true,"sequence":1,"actions":&actions[..1]}),None).unwrap();
                }
                let ctx = Rc::new(RefCell::new(w));
                let receipt = prepare(&Lua::new(), &ctx, &actions, Some(split));
                assert_eq!(receipt.rows(), 1, "{props} split={split}: {:?}", receipt.0.keys());
                assert_eq!(receipt.0[&2][0].key, public);
            }
        }
    }

    #[test]
    fn queued_properties_are_the_creation_baseline() {
        let frame = json!({"$cframe":{"position":[8,0,0],"rotation_id":2}});
        let actions = [
            json!({"kind":"set","sequence":1,"id":"late","fields":{"Name":"Deck","Anchored":false,"CFrame":frame}}),
            json!({"kind":"set_property","sequence":2,"id":"late","key":"Anchored","value":true}),
            json!({"kind":"create","sequence":3,"node":{"id":"late","class_name":"Part","properties":{"Anchored":false}}}),
            json!({"kind":"set","sequence":4,"id":"late","fields":{"Name":"Deck","Anchored":false,"CFrame":frame}}),
            json!({"kind":"set","sequence":5,"id":"late","fields":{"Name":"Dock","Anchored":true}})
        ];
        for split in 0..=2 {
            let mut world = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}), None).unwrap();
            world.tolerate_unknown_sets = true;
            if split > 0 {
                world.apply_delta(&json!({"version":1,"delta":true,"sequence":split,"actions":&actions[..split]}), None).unwrap();
            }
            let ctx = Rc::new(RefCell::new(world));
            let receipt = prepare(&Lua::new(), &ctx, &actions, Some(split as u64));
            assert_eq!(receipt.0[&4].iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["Anchored","Name"]);
            assert_eq!(receipt.rows(), 1, "split {split}: {:?}", receipt.0.keys());
        }
    }

    #[test]
    fn value_receipts_suppress_equivalent_poses_but_preserve_numeric_precision() {
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({
            "version":1,"sequence":0,"nodes":[
                {"id":"v","class_name":"Vector3Value","name":"V","properties":{}},
                {"id":"c","class_name":"CFrameValue","name":"C","properties":{}},
                {"id":"n","class_name":"NumberValue","name":"N","properties":{}}
            ]
        }), None).unwrap()));
        let update = |sequence: u64, id: &str, value: Json| json!({
            "kind":"set","sequence":sequence,"id":id,"property":"Value","value":value
        });
        let actions = [
            update(1, "v", json!({"$vector3":[8.00000001,0,0]})),
            update(2, "c", json!({"$cframe":{"position":[8,0,0],"rotation_id":2}})),
            update(3, "n", json!(8.00000001)),
            update(4, "v", json!({"$vector3":[8,0,0]})),
            update(5, "c", json!({"$cframe":{"position":[8,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}})),
            update(6, "n", json!(8)),
            update(7, "v", json!({"$vector3":[8.000001,0,0]})),
            update(8, "c", json!({"$cframe":{"position":[8,0,0],"rotation_id":3}})),
        ];
        let receipt = prepare(&Lua::new(), &ctx, &actions, Some(0));
        for i in 0..actions.len() {
            assert_eq!(receipt.0.contains_key(&i), !matches!(i, 3 | 4), "{}", actions[i]);
        }
    }

    #[test]
    fn pose_signals_use_visible_precision_and_ignore_encoding_changes() {
        let compact = json!({"$cframe":{"position":[8,0,0],"rotation_id":3}});
        let explicit = |x| json!({"$cframe":{"position":[x,0,0],"rotation":[1,0,0,0,0,-1,0,1,0]}});
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({
            "version":1,"sequence":0,"nodes":[
                {"id":"part","class_name":"Part","name":"Part","properties":{}},
                {"id":"joint","class_name":"Motor6D","name":"Joint","properties":{}}
            ]
        }), None).unwrap()));
        let actions = [
            json!({"kind":"set","sequence":1,"id":"part","fields":{"CFrame":compact},"_physics_fields":["CFrame"]}),
            json!({"kind":"set","sequence":2,"id":"part","fields":{"CFrame":explicit(8.00000001)}}),
            json!({"kind":"set","sequence":3,"id":"joint","fields":{"C0":compact,"C1":compact,"Transform":compact}}),
            json!({"kind":"set","sequence":4,"id":"joint","fields":{"C0":explicit(8.),"C1":explicit(8.),"Transform":explicit(8.)}}),
            json!({"kind":"set","sequence":5,"id":"part","fields":{"CFrame":explicit(8.000001)}}),
            json!({"kind":"set","sequence":6,"id":"joint","fields":{"C0":explicit(9.)}}),
        ];
        let receipt = prepare(&Lua::new(), &ctx, &actions, Some(0));
        assert!(!receipt.0.contains_key(&1), "sub-f32 movement");
        assert!(!receipt.0.contains_key(&3), "equivalent joint matrix");
        let keys = |i| receipt.0[&i].iter().map(|c| c.key.as_str()).collect::<Vec<_>>();
        assert_eq!(keys(4), ["CFrame","Position"]);
        assert_eq!(keys(5), ["C0"]);
    }

    #[test]
    fn creation_motion_matches_world_across_receipt_splits() {
        let frame = |x| json!({"$cframe":{"position":[x,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}});
        let mut pv = frame(8);
        pv["$cframe"]["decoded_velocities"] = json!([[7,0,0],[0,2,0]]);
        let explicit = json!({"CFrame":frame(4),"AssemblyLinearVelocity":{"$vector3":[5,0,0]}});
        let packed = json!({"ReplicationPV":pv});
        for (early, props, x, speed) in [
            (packed.clone(), json!({}), 8, 7),
            (packed.clone(), explicit.clone(), 4, 5),
            (explicit.clone(), packed.clone(), 8, 7),
            (json!({}), packed.clone(), 8, 7),
        ] {
            let actions = [
                json!({"kind":"set","sequence":1,"id":"p","fields":early}),
                json!({"kind":"create","sequence":2,"node":{"id":"p","class_name":"Part","properties":props}}),
                json!({"kind":"set","sequence":3,"id":"p","fields":{"CFrame":frame(x),
                    "AssemblyLinearVelocity":{"$vector3":[speed,0,0]},"RotVelocity":{"$vector3":[0,2,0]}}}),
                json!({"kind":"set","sequence":4,"id":"p","fields":{"CFrame":frame(12),"RotVelocity":{"$vector3":[0,3,0]}}}),
            ];
            for split in (0..=2).rev() {
                let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}),None).unwrap();
                w.tolerate_unknown_sets = true;
                if split > 0 {
                    w.apply_delta(&json!({"version":1,"delta":true,"sequence":split,"actions":&actions[..split]}),None).unwrap();
                }
                let ctx = Rc::new(RefCell::new(w));
                let receipt = prepare(&Lua::new(), &ctx, &actions, Some(split as u64));
                assert_eq!(receipt.rows(),1,"{early} {props} split={split}: {:?}",receipt.0.keys());
                assert_eq!(receipt.0[&3].iter().map(|c| c.key.as_str()).collect::<Vec<_>>(),["CFrame","Position","RotVelocity"]);
            }
        }
    }

    #[test]
    fn packed_motion_advances_silent_pose_and_velocity_baselines() {
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({
            "version":1,"sequence":0,"nodes":[{"id":"p","class_name":"Part","properties":{}}]
        }),None).unwrap()));
        let frame = |x| json!({"$cframe":{"position":[x,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}});
        let mut pv = frame(8);
        pv["$cframe"]["decoded_velocities"] = json!([[7,0,0],[0,2,0]]);
        let actions = [
            json!({"kind":"set","sequence":1,"id":"p","fields":{"ReplicationPV":pv}}),
            json!({"kind":"set","sequence":2,"id":"p","fields":{"CFrame":frame(8),
                "Velocity":{"$vector3":[7,0,0]},"AssemblyAngularVelocity":{"$vector3":[0,2,0]}}}),
            json!({"kind":"set","sequence":3,"id":"p","fields":{"ReplicationPV":pv,"CFrame":frame(12),
                "Velocity":{"$vector3":[9,0,0]}}}),
        ];
        let receipt = prepare(&Lua::new(),&ctx,&actions,Some(0));
        assert_eq!(receipt.rows(),1,"{:?}",receipt.0.keys());
        assert_eq!(receipt.0[&2].iter().map(|c| c.key.as_str()).collect::<Vec<_>>(),["CFrame","Position","Velocity"]);
    }

    #[test]
    fn silent_physics_advances_comparison_state_without_materializing_old_pose() {
        let frame = |x| json!({"$cframe":{"position":[x,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}});
        let store = WorldStore::from_snapshot(&json!({
            "version":1,"sequence":0,"nodes":[
                {"id":"part","class_name":"Part","name":"Part","parent":null,
                 "properties":{"CFrame":frame(0.0)}}]
        })).unwrap();
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![],
            properties: vec![],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 0,
            decoded_bytes: 0,
        };
        let view = SharedWorldView::projected(
            store.view(),
            ProjectionContext::new(&schema, HashMap::new()).unwrap(),
        );
        let ctx = Rc::new(RefCell::new(
            World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}), Some(&view))
                .unwrap(),
        ));
        let lua = Lua::new();
        let before = ctx.borrow().nodes.materialized_count();
        let physics_frame = frame(8.0);
        let physics = json!({
            "kind":"set","sequence":1,"id":"part","fields":{"CFrame":physics_frame},
            "_physics_fields":["CFrame"]
        });
        let receipt = prepare(&lua, &ctx, std::slice::from_ref(&physics), Some(0));
        assert!(receipt.0.is_empty());
        assert_eq!(ctx.borrow().nodes.materialized_count(), before);

        let same_frame_actions = [
            physics.clone(),
            json!({"kind":"set","sequence":2,"id":"part","property":"CFrame","value":frame(8.0)}),
        ];
        let same_frame_receipt = prepare(&lua, &ctx, &same_frame_actions, Some(0));
        assert!(!same_frame_receipt.0.contains_key(&1));
        assert_eq!(ctx.borrow().nodes.materialized_count(), before);

        let explicit_frame = frame(10.0);
        let actions = [
            physics,
            json!({"kind":"set","sequence":2,"id":"part","property":"CFrame","value":explicit_frame}),
        ];
        let receipt = prepare(&lua, &ctx, &actions, Some(0));
        let explicit_changes = &receipt.0[&1];
        assert!(explicit_changes.iter().any(|change| change.key == "CFrame"));
        assert!(explicit_changes.iter().any(|change| change.key == "Position"));
        assert_eq!(ctx.borrow().nodes.materialized_count(), before);
    }
}
