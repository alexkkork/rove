//! The game explorer's reads of the client's own world (features wave C,
//! C1; ~/relcheck/features/wave-c-arch.md section 4.1): the DataModel's
//! roots, paged children, one instance's properties, attributes and tags,
//! a bounded search, path lookups and a change stamp.
//!
//! live_ops/explore.rs asks these on the VM owner thread between frames,
//! through `Runtime::with_host_world`; `request` answers the same reads for
//! the scaffold's `Runtime::call({"op":"live_explore_<verb>"})` route.
//!
//! Every read borrows the `World` immutably: no Luau runs, no registered
//! getter, Changed or ChildAdded handler is called and nothing is written,
//! so a game script can't tell the explorer is open. Properties are the
//! ones the world holds for the instance (its own values, what the server
//! sent, its class defaults) and those Roblox's API gives its class that the
//! world answers a read of, as it would a script's; their values are the
//! world's, never ones reflection makes up, and computed properties
//! (AbsolutePosition and the like) aren't listed.
use super::world::{self, World, WorldRef};
use crate::net_inspector::{self, Tree};
use mlua::Lua;
use rove_client_core::world::ReadOnlyField;
use serde_json::{json, Value as Json};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

/// The virtual folder of instances with no parent.
pub const NIL_ID: &str = "nil";
pub const GONE: &str = "That instance no longer exists";
pub const PAGE_MAX: usize = 500;
const PAGE_DEFAULT: usize = 200;
pub const SEARCH_MAX: usize = 200;
const SEARCH_DEFAULT: usize = 100;
/// Instances one search call looks at before it stops with a cursor.
pub const SEARCH_SCAN: usize = 20_000;
const TEXT_MAX: usize = 100;
const VALUE_DEFAULT: usize = 2000;
const VALUE_MIN: usize = 100;
const VALUE_MAX: usize = 4000;
const ID_MAX: usize = 128;
/// The services Roblox Studio's explorer shows first, in its order; every
/// other child of the DataModel follows by name.
const STUDIO_ORDER: [&str; 14] = [
    "Workspace", "Players", "Lighting", "MaterialService", "ReplicatedFirst", "ReplicatedStorage",
    "StarterGui", "StarterPack", "StarterPlayer", "Teams", "SoundService", "Chat", "TextChatService",
    "LocalizationService",
];

/// The scaffold's `Runtime::call` route: the same answer inside the result
/// envelope (`ok`, `values`) a VM reply must have.
pub fn request(lua: &Lua, world: &WorldRef, verb: &str, command: &Json) -> Result<Json, String> {
    let _ = lua;
    let data = read(world, verb, command)?;
    Ok(json!({"ok": true, "values": [], "data": data}))
}

/// One read: `roots`, `children`, `node`, `search`, `resolve` or `changes`
/// (decompile is live_ops/explore.rs's, off this thread).
pub fn read(world: &WorldRef, verb: &str, args: &Json) -> Result<Json, String> {
    let w = world.try_borrow().map_err(|_| "The client is busy; try again".to_owned())?;
    match verb {
        "roots" => Ok(roots(&w)),
        "children" => children(&w, args),
        "node" => node(&w, args),
        "search" => search(&w, args),
        "resolve" => resolve(&w, args),
        "changes" => Ok(changes(&w, args)),
        _ => Err(format!("Unknown explorer request explore.{verb}")),
    }
}

// ---------- rows ----------

fn live(w: &World, id: &str) -> bool {
    id != NIL_ID && w.nodes.is_live(id)
}

/// One tree row: `{id, name, class, children, attrs, tags, local}`.
fn row(w: &World, id: &str, children: usize) -> Option<Json> {
    let (class, name, _, destroyed) = w.nodes.header_fields(id)?;
    if destroyed {
        return None;
    }
    let (attrs, tags) = marks(w, id);
    Some(json!({
        "id": id,
        "name": name,
        "class": class,
        "children": children,
        "attrs": attrs,
        "tags": tags,
        // Made by this client (a PlayerGui copy, a script's Instance.new), not sent by the server.
        "local": w.nodes.server_owned(id) == Some(false),
    }))
}

/// Whether an instance has attributes and tags (both cheap "no" for most).
fn marks(w: &World, id: &str) -> (bool, bool) {
    if !w.nodes.may_have_attributes_or_tags(id) {
        return (false, false);
    }
    let tags = w.nodes.tags_of(id).is_some_and(|tags| !tags.is_empty());
    let attrs = w.nodes.with_node(id, |node| !node.attributes.is_empty()).unwrap_or(false);
    (attrs, tags)
}

fn nil_row(w: &World) -> Json {
    json!({"id": NIL_ID, "name": "Nil instances", "class": "Folder", "children": nil_ids(w).len(),
        "attrs": false, "tags": false, "local": false, "virtual": true})
}

/// The last nil list, and where the world's header log was when it was made.
struct NilCache {
    world: u64,
    mark: super::world::HeaderMark,
    ids: Rc<Vec<String>>,
}

thread_local! {
    static NIL_CACHE: RefCell<Option<NilCache>> = const { RefCell::new(None) };
}

/// An instance with no parent (but the DataModel): the root of a nil subtree.
fn nil_root(w: &World, id: &str) -> bool {
    matches!(w.nodes.ancestry_ref(id), Some((class, true, None)) if class != "DataModel")
}

/// Live instances with no parent (but the DataModel), in the world's order.
/// Finding them all is a whole-world scan, done once; after that only the
/// instances whose header the world's header log shows changed (made,
/// removed, renamed, moved) are looked at again. A full scan happens again
/// only when the log can't say (it was cut short or reset).
fn nil_ids(w: &World) -> Rc<Vec<String>> {
    let updated = NIL_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let cache = cache.as_mut().filter(|c| c.world == w.uid)?;
        let mut changed: Vec<String> = Vec::new();
        // Visit every logged id (never "relevant", so the walk doesn't stop early).
        w.nodes.header_changes_since(cache.mark, |id| {
            changed.push(id.to_owned());
            false
        })?;
        cache.mark = w.nodes.header_mark();
        if changed.is_empty() {
            return Some(cache.ids.clone());
        }
        let mut ids: Vec<String> = cache.ids.as_ref().clone();
        let mut set: HashSet<String> = ids.iter().cloned().collect();
        let mut gone: HashSet<String> = HashSet::new();
        for id in changed {
            let now = nil_root(w, &id);
            if now && set.insert(id.clone()) {
                ids.push(id);
            } else if !now && set.remove(&id) {
                gone.insert(id);
            }
        }
        if !gone.is_empty() {
            ids.retain(|id| !gone.contains(id));
        }
        cache.ids = Rc::new(ids);
        Some(cache.ids.clone())
    });
    if let Some(ids) = updated {
        return ids;
    }
    scan_nil(w, &[]).0
}

/// The whole-world scan for the nil list (kept as the cache), counting the
/// live children of `parents` on the way: the explorer's first `roots` needs
/// both, and one pass costs half of two.
fn scan_nil(w: &World, parents: &[&str]) -> (Rc<Vec<String>>, HashMap<String, usize>) {
    let mark = w.nodes.header_mark();
    let wanted: HashSet<&str> = parents.iter().copied().collect();
    let mut counts: HashMap<String, usize> = parents.iter().map(|id| ((*id).to_owned(), 0)).collect();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut ids: Vec<String> = Vec::new();
    // An id listed twice in the order (never, in practice) counts once.
    for id in w.header_order() {
        let Some((class, true, parent)) = w.nodes.ancestry_ref(id) else { continue };
        match parent {
            None if class != "DataModel" && seen.insert(id) => ids.push(id.to_owned()),
            Some(parent) if wanted.contains(parent) && seen.insert(id) => {
                if let Some(n) = counts.get_mut(parent) {
                    *n += 1;
                }
            }
            _ => {}
        }
    }
    let ids = Rc::new(ids);
    NIL_CACHE.with(|cache| *cache.borrow_mut() = Some(NilCache { world: w.uid, mark, ids: ids.clone() }));
    (ids, counts)
}

/// Whether the nil list is cached for this world (a `roots` then needs no scan for it).
fn nil_cached(w: &World) -> bool {
    NIL_CACHE.with(|cache| cache.borrow().as_ref().is_some_and(|c| c.world == w.uid))
}

/// How many live children each of `ids` has: from the world's child index,
/// one row at a time (fast while the index holds); once that has taken 2 ms
/// (the index is being rebuilt under a busy game), the rest are counted in one
/// pass over the world, so a page costs a bounded scan at worst.
fn child_counts(w: &World, ids: &[&str]) -> HashMap<String, usize> {
    let started = std::time::Instant::now();
    let mut counts = HashMap::with_capacity(ids.len());
    for (i, id) in ids.iter().enumerate() {
        if ids.len() - i > 8 && started.elapsed() > std::time::Duration::from_millis(2) {
            counts.extend(counted_in_one_pass(w, &ids[i..]));
            break;
        }
        counts.insert((*id).to_owned(), w.children_of(id).len());
    }
    counts
}

fn counted_in_one_pass(w: &World, ids: &[&str]) -> HashMap<String, usize> {
    let wanted: HashSet<&str> = ids.iter().copied().collect();
    let mut counts: HashMap<String, usize> = ids.iter().map(|id| ((*id).to_owned(), 0)).collect();
    let mut seen: HashSet<&str> = HashSet::new();
    for id in w.header_order() {
        let Some((_, true, Some(parent))) = w.nodes.ancestry_ref(id) else { continue };
        if wanted.contains(parent) && seen.insert(id) {
            if let Some(n) = counts.get_mut(parent) {
                *n += 1;
            }
        }
    }
    counts
}

/// Rows for `ids` (instances that are gone are left out).
fn rows(w: &World, ids: &[String]) -> Vec<Json> {
    let live: Vec<&str> = ids.iter().map(String::as_str).filter(|id| live(w, id)).collect();
    let counts = child_counts(w, &live);
    live.iter().filter_map(|id| row(w, id, counts.get(*id).copied().unwrap_or(0))).collect()
}

// ---------- roots and children ----------

fn studio_rank(w: &World, id: &str) -> (usize, String) {
    let class = w.nodes.class_name(id).unwrap_or("");
    let rank = STUDIO_ORDER.iter().position(|known| *known == class).unwrap_or(STUDIO_ORDER.len());
    let name = if rank < STUDIO_ORDER.len() {
        String::new()
    } else {
        w.nodes.header_name(id).map(|n| n.to_lowercase()).unwrap_or_default()
    };
    (rank, name)
}

fn roots(w: &World) -> Json {
    let game = world::preferred_game(w);
    let mut ids = game.as_deref().map(|game| w.children_of(game)).unwrap_or_default();
    ids.sort_by_cached_key(|id| studio_rank(w, id));
    let mut nodes = if nil_cached(w) {
        rows(w, &ids)
    } else {
        // The first look: the nil list and the services' child counts in one scan.
        let live: Vec<&str> = ids.iter().map(String::as_str).filter(|id| live(w, id)).collect();
        let (_, counts) = scan_nil(w, &live);
        live.iter().filter_map(|id| row(w, id, counts.get(*id).copied().unwrap_or(0))).collect()
    };
    nodes.push(nil_row(w));
    json!({"game": game, "nodes": nodes})
}

fn id_arg(args: &Json) -> Result<&str, String> {
    match args.get("id").and_then(Json::as_str) {
        Some(id) if !id.is_empty() && id.len() <= ID_MAX => Ok(id),
        _ => Err("Name the instance by its id".into()),
    }
}

fn count_arg(args: &Json, key: &str, default: usize, min: usize, max: usize) -> Result<usize, String> {
    match args.get(key) {
        None | Some(Json::Null) => Ok(default),
        Some(value) => match value.as_u64() {
            Some(n) => Ok((n as usize).clamp(min, max)),
            None => Err(format!("{key} must be a whole number")),
        },
    }
}

fn children(w: &World, args: &Json) -> Result<Json, String> {
    let id = id_arg(args)?;
    let offset = match args.get("offset") {
        None | Some(Json::Null) => 0,
        Some(value) => value.as_u64().ok_or("offset must be a whole number")? as usize,
    };
    let limit = count_arg(args, "limit", PAGE_DEFAULT, 1, PAGE_MAX)?;
    let sort = args.get("sort").and_then(Json::as_str).unwrap_or("tree");
    let mut ids: Vec<String> = if id == NIL_ID {
        nil_ids(w).as_ref().clone()
    } else {
        if !live(w, id) {
            return Err(GONE.into());
        }
        w.children_of(id)
    };
    match sort {
        "tree" => {}
        "name" => ids.sort_by_cached_key(|id| w.nodes.header_name(id).map(|n| n.to_lowercase()).unwrap_or_default()),
        "class" => ids.sort_by_cached_key(|id| {
            (
                w.nodes.class_name(id).unwrap_or("").to_owned(),
                w.nodes.header_name(id).map(|n| n.to_lowercase()).unwrap_or_default(),
            )
        }),
        other => return Err(format!("Sort by tree, name or class, not {other}")),
    }
    let page: Vec<String> = ids.iter().skip(offset).take(limit).cloned().collect();
    Ok(json!({"id": id, "total": ids.len(), "offset": offset, "nodes": rows(w, &page)}))
}

// ---------- one instance ----------

/// The explorer's path of an instance: `Workspace.Map["Spawn Point"]`, as
/// the remote spy names remotes (the DataModel is `game`).
pub(crate) fn path_of(w: &World, id: &str) -> String {
    let mut names: Vec<String> = Vec::new();
    let mut current = id.to_owned();
    for _ in 0..512 {
        let Some((class, name, parent, _)) = w.nodes.header_fields(&current) else {
            if names.is_empty() {
                return format!("<{current}>");
            }
            break;
        };
        if class == "DataModel" {
            if names.is_empty() {
                return "game".into();
            }
            break;
        }
        names.push(name.into_owned());
        let Some(parent) = parent.map(Cow::into_owned) else { break };
        current = parent;
    }
    names.reverse();
    net_inspector::join_path(&names)
}

/// Luau that finds the instance (for "Copy Luau"); instances outside the
/// game through getnilinstances.
pub(crate) fn luau_of(w: &World, id: &str) -> String {
    net_inspector::luau_of(&WorldTree(w), id, true).unwrap_or_else(|_| "nil".into())
}

/// The client's own world as the Luau writers see it.
struct WorldTree<'a>(&'a World);

impl Tree for WorldTree<'_> {
    fn header(&self, id: &str) -> Option<(String, String, Option<String>)> {
        let (class, name, parent, destroyed) = self.0.nodes.header_fields(id)?;
        (!destroyed).then(|| (class.to_owned(), name.into_owned(), parent.map(Cow::into_owned)))
    }
    fn parent_missing_is_game(&self) -> bool {
        // This world holds its DataModel: a parent it doesn't have is a detached one.
        false
    }
    fn rank(&self, parent: &str, name: &str, id: &str) -> usize {
        if self.0.first_child_named(parent, name).as_deref() == Some(id) {
            return 1;
        }
        let mut rank = 0;
        for child in self.0.children_of(parent) {
            if self.0.nodes.name_matches(&child, name) {
                rank += 1;
                if child == id {
                    return rank;
                }
            }
        }
        1
    }
    fn service(&self, id: &str, class: &str) -> bool {
        self.0.services.get(class).is_some_and(|service| service == id)
    }
    fn shadows(&self, class: &str, name: &str) -> bool {
        net_inspector::member_shadows(class, name)
    }
}

/// Whether Roblox's API gives `class` a property or method called `name`
/// (for net_inspector's `member_shadows`).
pub(crate) fn class_member(class: &str, name: &str) -> bool {
    if super::reflection::property(class, name).is_some() || super::reflection::has_method(class, name) {
        return true;
    }
    // Events and callbacks, from the API dump, on the class and its ancestors.
    let mut current = super::reflection::class(class);
    for _ in 0..64 {
        let Some(c) = current else { break };
        if super::enums::api_declares(c.name, name) {
            return true;
        }
        current = (!c.parent.is_empty()).then(|| super::reflection::class(c.parent)).flatten();
    }
    false
}

/// The Luau type of a value as the world stores it (`Vector3`, `number`...).
fn type_of(value: &Json) -> String {
    match value {
        Json::Null => "nil".into(),
        Json::Bool(_) => "boolean".into(),
        Json::Number(_) => "number".into(),
        Json::String(_) => "string".into(),
        Json::Array(_) => "table".into(),
        Json::Object(map) => {
            if map.len() == 1 {
                let (tag, inner) = map.iter().next().expect("one entry");
                if let Some(tag) = tag.strip_prefix('$') {
                    return match tag {
                        "ref" => "Instance".into(),
                        "enum" => inner
                            .get("type")
                            .and_then(Json::as_str)
                            .map_or_else(|| "EnumItem".into(), |family| format!("Enum.{family}")),
                        "number" => "number".into(),
                        "bytes_hex" => "string".into(),
                        "buffer_hex" => "buffer".into(),
                        "vector3" => "Vector3".into(),
                        "vector2" => "Vector2".into(),
                        "vector3int16" => "Vector3int16".into(),
                        "vector2int16" => "Vector2int16".into(),
                        "region3int16" => "Region3int16".into(),
                        "color3" => "Color3".into(),
                        "cframe" => "CFrame".into(),
                        "udim" => "UDim".into(),
                        "udim2" => "UDim2".into(),
                        "brickcolor" => "BrickColor".into(),
                        "number_range" => "NumberRange".into(),
                        "number_sequence" => "NumberSequence".into(),
                        "color_sequence" => "ColorSequence".into(),
                        "rect" => "Rect".into(),
                        "region3" => "Region3".into(),
                        "ray" => "Ray".into(),
                        "font" => "Font".into(),
                        "faces" => "Faces".into(),
                        "axes" => "Axes".into(),
                        "content" => "Content".into(),
                        "physical_properties" => "PhysicalProperties".into(),
                        "datetime" | "datetime_us" => "DateTime".into(),
                        "tween_info" => "TweenInfo".into(),
                        "path_waypoint" => "PathWaypoint".into(),
                        "shared_string" => "SharedString".into(),
                        "unique_id" => "UniqueId".into(),
                        other => other.into(),
                    };
                }
            }
            if map.contains_key("position") && (map.contains_key("rotation") || map.contains_key("rotation_id")) {
                return "CFrame".into();
            }
            "table".into()
        }
    }
}

/// `{name, type, value, raw?}`: `value` is display text, `raw` the typed
/// JSON when it fits in `max_value` bytes.
fn value_row(name: &str, value: Json, max_value: usize, resolve: &dyn Fn(&str) -> Option<String>) -> Json {
    let mut row = json!({
        "name": name,
        "type": type_of(&value),
        "value": net_inspector::format_value(&value, resolve, false),
    });
    if crate::json_bounds::encoded_within(&value, max_value) {
        row["raw"] = value;
    }
    row
}

/// Binary properties that can be megabytes (terrain voxels, collision and
/// mesh data): named, never read (a read would copy them all).
const BULKY: [&str; 9] = [
    "SmoothGrid", "PhysicsGrid", "PhysicalConfigData", "MeshData", "PhysicsData", "ChildData", "ModelMeshData",
    "LODData", "AcousticsData",
];

fn is_script(class: &str) -> bool {
    matches!(class, "LocalScript" | "ModuleScript" | "Script")
}

/// Every property name the world holds for the instance: its own and the
/// client's writes, what the server sent and its class's defaults, and the
/// scriptable properties Roblox's API gives its class (listed only when the
/// world answers a read of them, as it does for a script).
fn property_keys(w: &World, id: &str, class: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut lineage = super::reflection::class(class);
    for _ in 0..64 {
        let Some(current) = lineage else { break };
        for property in current.properties() {
            // Deprecated camelCase spellings (className, brickColor) repeat a property.
            if property.scriptable() && property.name.starts_with(|c: char| c.is_ascii_uppercase()) {
                keys.insert(property.name.to_owned());
            }
        }
        lineage = (!current.parent.is_empty()).then(|| super::reflection::class(current.parent)).flatten();
    }
    w.nodes.with_node(id, |node| {
        keys.extend(node.local_overrides.keys().map(str::to_owned));
        keys.extend(node.properties.keys().cloned());
        if let Some(projected) = node.projected.as_ref() {
            match projected.section("properties") {
                Ok(ReadOnlyField::Value(Json::Object(map))) => keys.extend(map.keys().cloned()),
                // The record as received, when its normalized form can't be made.
                _ => {
                    if let ReadOnlyField::Value(map) = projected.raw().properties() {
                        keys.extend(map.keys().cloned());
                    }
                }
            }
        }
    });
    keys.retain(|key| !key.starts_with("__") && !matches!(key.as_str(), "Name" | "ClassName" | "Parent"));
    keys
}

fn node(w: &World, args: &Json) -> Result<Json, String> {
    let id = id_arg(args)?;
    let max_value = count_arg(args, "max_value", VALUE_DEFAULT, VALUE_MIN, VALUE_MAX)?;
    if id == NIL_ID {
        return Ok(json!({"node": {
            "id": NIL_ID, "name": "Nil instances", "class": "Folder", "path": "nil", "luau": "getnilinstances()",
            "parent": null, "children": nil_ids(w).len(), "properties": [], "attributes": [], "tags": [],
            "virtual": true,
        }}));
    }
    let Some((class, name, parent, destroyed)) = w.nodes.header_fields(id) else {
        return Err(GONE.into());
    };
    if destroyed {
        return Err(GONE.into());
    }
    let (class, name, parent) = (class.to_owned(), name.into_owned(), parent.map(Cow::into_owned));
    let resolve = |other: &str| live(w, other).then(|| path_of(w, other));
    let mut properties = vec![
        value_row("Name", Json::String(name.clone()), max_value, &resolve),
        value_row("ClassName", Json::String(class.clone()), max_value, &resolve),
        value_row("Parent", parent.as_ref().map_or(Json::Null, |p| json!({"$ref": p})), max_value, &resolve),
    ];
    for key in property_keys(w, id, &class) {
        if BULKY.contains(&key.as_str()) {
            properties.push(json!({"name": key, "type": "BinaryString", "value": "(binary data; not shown)"}));
            continue;
        }
        let value = match world::get_property_from_world(w, id, &key) {
            Ok(value) => value,
            Err(_) => match world::stored_parts(w, id, &key) {
                (Some(value), _) | (None, Some(value)) => value,
                (None, None) => continue,
            },
        };
        if is_script(&class) && key == "Source" {
            // Roblox never sends a script's source; what the world holds is its
            // compiled form. Text a script on this client set is shown.
            let text = value.as_str().filter(|text| !text.is_empty() && !super::lifecycle::looks_like_bytecode(text.as_bytes()));
            match text {
                Some(_) => properties.push(value_row(&key, value, max_value, &resolve)),
                None => properties.push(json!({"name": "Source", "type": "string", "value": "(compiled script; use decompile)"})),
            }
            continue;
        }
        properties.push(value_row(&key, value, max_value, &resolve));
    }
    let mut attributes: Vec<(String, Json)> = w
        .nodes
        .with_node(id, |node| node.attributes.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    attributes.sort_by(|a, b| a.0.cmp(&b.0));
    let attributes: Vec<Json> = attributes
        .into_iter()
        .map(|(key, value)| value_row(&key, value, max_value, &resolve))
        .collect();
    let tags = w.nodes.tags_of(id).unwrap_or_default();
    let mut node = json!({
        "id": id,
        "name": name,
        "class": class,
        "path": path_of(w, id),
        "luau": luau_of(w, id),
        "parent": parent,
        "children": w.children_of(id).len(),
        "local": w.nodes.server_owned(id) == Some(false),
        "properties": properties,
        "attributes": attributes,
        "tags": tags,
    });
    if is_script(&class) {
        node["script"] = script_info(w, id, &class);
    }
    Ok(json!({"node": node}))
}

/// `{kind, enabled, has_code}` (+ `run_context` for a Script).
fn script_info(w: &World, id: &str, class: &str) -> Json {
    let read = |key: &str| world::get_property_from_world(w, id, key).ok();
    let enabled = if class == "ModuleScript" { Json::Null } else { json!(read("Enabled").and_then(|v| v.as_bool()).unwrap_or(true)) };
    let network = w.nodes.with_node(id, |node| node.projected.as_ref().map(|p| p.id().to_owned())).flatten();
    let catalog = network
        .as_deref()
        .and_then(|key| w.script_catalog.get(key))
        .or_else(|| w.script_catalog.get(id))
        .is_some_and(|entry| entry.has_code());
    let authored = w
        .nodes
        .with_node(id, |node| node.local_overrides.get("Source").and_then(Json::as_str).is_some_and(|s| !s.is_empty()))
        .unwrap_or(false);
    let mut info = json!({"kind": class, "enabled": enabled, "has_code": catalog || authored});
    if class == "Script" {
        info["run_context"] = read("RunContext").map_or(Json::Null, |v| match v.get("$enum") {
            Some(item) => item.get("name").cloned().unwrap_or(Json::Null),
            None => v,
        });
    }
    info
}

// ---------- search ----------

fn contains_ci(haystack: &str, lower_needle: &str) -> bool {
    if haystack.is_ascii() && lower_needle.is_ascii() {
        return haystack.as_bytes().windows(lower_needle.len().max(1)).any(|w| w.eq_ignore_ascii_case(lower_needle.as_bytes()))
            || lower_needle.is_empty();
    }
    haystack.to_lowercase().contains(lower_needle)
}

enum Root {
    /// Descendants of this instance (the DataModel by default).
    Under(String),
    /// Instances with no parent and their descendants.
    Nil,
}

/// Whether `id` is below `root`. `memo` remembers the answer for every
/// ancestor walked, so a search costs about one lookup per instance.
fn below(w: &World, id: &str, root: &Root, memo: &mut HashMap<String, bool>) -> bool {
    let mut walked: Vec<&str> = Vec::new();
    let mut current = id;
    let result = loop {
        let Some((class, live, parent)) = w.nodes.ancestry_ref(current) else { break false };
        if !live {
            break false;
        }
        match parent {
            None => break matches!(root, Root::Nil) && class != "DataModel",
            Some(parent) => {
                if matches!(root, Root::Under(r) if r == parent) {
                    break true;
                }
                if let Some(&known) = memo.get(parent) {
                    break known;
                }
                if walked.len() > 512 {
                    break false;
                }
                walked.push(parent);
                current = parent;
            }
        }
    };
    for ancestor in walked {
        memo.insert(ancestor.to_owned(), result);
    }
    result
}

fn search(w: &World, args: &Json) -> Result<Json, String> {
    let text = |key: &str| -> Result<Option<String>, String> {
        match args.get(key) {
            None | Some(Json::Null) => Ok(None),
            Some(Json::String(s)) if s.trim().is_empty() => Ok(None),
            Some(Json::String(s)) if s.trim().chars().count() <= TEXT_MAX => Ok(Some(s.trim().to_owned())),
            Some(Json::String(_)) => Err(format!("A search {key} is at most {TEXT_MAX} characters")),
            Some(_) => Err(format!("A search {key} is text")),
        }
    };
    let query = text("query")?.map(|q| q.to_lowercase());
    let class = text("class")?;
    let tag = text("tag")?;
    let attribute = text("attribute")?;
    if query.is_none() && class.is_none() && tag.is_none() && attribute.is_none() {
        return Err("Search by a name, a class, a tag or an attribute".into());
    }
    let limit = count_arg(args, "limit", SEARCH_DEFAULT, 1, SEARCH_MAX)?;
    let game = world::preferred_game(w);
    let root = match args.get("root").and_then(Json::as_str) {
        None | Some("" | "game") => Root::Under(game.clone().ok_or("The game isn't loaded yet")?),
        Some(NIL_ID) => Root::Nil,
        Some(id) if live(w, id) => Root::Under(id.to_owned()),
        Some(_) => return Err(GONE.into()),
    };
    // A cursor is a place in the world's instance order ("<order epoch>:<position>").
    let start = match args.get("cursor").and_then(Json::as_str) {
        None | Some("") => 0,
        Some(cursor) => cursor
            .rsplit(':')
            .next()
            .and_then(|position| position.parse::<usize>().ok())
            .ok_or("That search cursor isn't one Rove made")?,
    };
    let mut memo: HashMap<String, bool> = HashMap::new();
    // IsA answers per class: a world has a few hundred classes and many thousands of instances.
    let mut is_a: HashMap<&str, bool> = HashMap::new();
    let mut found: Vec<String> = Vec::new();
    let mut returned: HashSet<&str> = HashSet::new();
    let mut scanned = 0usize;
    let mut next: Option<usize> = None;
    for (offset, id) in w.header_order_from(start).enumerate() {
        if scanned >= SEARCH_SCAN {
            next = Some(start + offset);
            break;
        }
        scanned += 1;
        let Some((node_class, name, _, destroyed)) = w.nodes.header_fields(id) else { continue };
        if destroyed {
            continue;
        }
        if query.as_deref().is_some_and(|q| !contains_ci(&name, q))
            || class.as_deref().is_some_and(|c| !*is_a.entry(node_class).or_insert_with(|| world::class_is_a(node_class, c)))
            || tag.as_deref().is_some_and(|t| !w.nodes.has_tag(id, t))
            || attribute.as_deref().is_some_and(|a| w.nodes.attribute(id, a).is_none())
        {
            continue;
        }
        if !below(w, id, &root, &mut memo) || !returned.insert(id) {
            continue;
        }
        found.push(id.to_owned());
        if found.len() >= limit {
            let position = start + offset + 1;
            if position < w.order_len() {
                next = Some(position);
            }
            break;
        }
    }
    let mut nodes = rows(w, &found);
    for row in &mut nodes {
        let path = path_of(w, row["id"].as_str().unwrap_or(""));
        row["path"] = json!(path);
    }
    Ok(json!({
        "nodes": nodes,
        "cursor": next.map(|position| format!("{}:{position}", w.order_epoch)),
        "scanned": scanned,
    }))
}

// ---------- paths and changes ----------

fn resolve(w: &World, args: &Json) -> Result<Json, String> {
    let path = args.get("path").and_then(Json::as_str).map(str::trim).unwrap_or("");
    if path.is_empty() || path.len() > 500 {
        return Err("A path is 1 to 500 characters".into());
    }
    let game = world::preferred_game(w).ok_or("The game isn't loaded yet")?;
    if matches!(path, "game" | "Game") {
        return Ok(json!({"id": game, "path": "game"}));
    }
    let normalized = net_inspector::normalize_path(path).map_err(|_| format!("Rove can't read the path {path}"))?;
    let names = net_inspector::split_path(&normalized)?;
    let mut current = game.clone();
    for (i, name) in names.iter().enumerate() {
        let next = if i == 0 {
            w.services
                .get(name)
                .filter(|id| w.nodes.is_live(id))
                .cloned()
                .or_else(|| w.first_child_named(&game, name))
        } else {
            w.first_child_named(&current, name)
        };
        current = next.ok_or_else(|| {
            let inside = if i == 0 { "game".to_owned() } else { path_of(w, &current) };
            format!("There's nothing called {name} in {inside}")
        })?;
    }
    Ok(json!({"id": current, "path": path_of(w, &current)}))
}

/// A stamp of the tree's shape (names, parents, which instances exist, their
/// order): equal stamps mean no row on screen changed place or name.
fn revision(w: &World) -> u64 {
    let mut h = w.nodes.header_epoch().wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= w.order_epoch.rotate_left(21).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    h ^= (w.order_len() as u64).rotate_left(42);
    h ^= h >> 29;
    // Exact in a JavaScript number.
    h & ((1u64 << 53) - 1)
}

fn changes(w: &World, args: &Json) -> Json {
    let revision = revision(w);
    let since = args.get("since").and_then(Json::as_u64);
    json!({"revision": revision, "changed": since != Some(revision)})
}

// ---------- scripts, for decompile ----------

/// A script's code as the client holds it.
pub enum ScriptCode {
    /// Text a script on this client gave it.
    Source(String),
    /// Compiled code (normalized), for the decompiler.
    Bytecode(Vec<u8>),
}

/// The code of a LocalScript, ModuleScript or (client) Script, read the way
/// `decompile` and `getscriptbytecode` read it. Runs no Luau.
pub fn script_code(lua: &Lua, world: &WorldRef, id: &str) -> Result<ScriptCode, String> {
    let class = {
        let w = world.try_borrow().map_err(|_| "The client is busy; try again".to_owned())?;
        if !live(&w, id) {
            return Err(GONE.into());
        }
        w.nodes.class_name(id).unwrap_or("").to_owned()
    };
    if !is_script(&class) {
        return Err(format!("A {class} has no code to decompile; pick a LocalScript or ModuleScript"));
    }
    let unavailable = |error: mlua::Error| match error.to_string().as_str() {
        message if message.contains("code_unavailable") || message.contains("unavailable") => {
            "Rove doesn't have this script's code (the server didn't send it to this client)".to_owned()
        }
        message => message.to_owned(),
    };
    let value = world::instance(lua, world, id).map_err(unavailable)?;
    let item = super::lifecycle::script_code(lua, world, value.clone()).map_err(unavailable)?;
    if let Some(text) = item.get("source").and_then(Json::as_str) {
        if !super::lifecycle::looks_like_bytecode(text.as_bytes()) {
            return Ok(ScriptCode::Source(text.to_owned()));
        }
    }
    let bytes = super::script_bytes::bytes(lua, world, value, true).map_err(unavailable)?;
    Ok(ScriptCode::Bytecode(bytes))
}

#[cfg(test)]
#[path = "live_explore_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "live_explore_fuzz_tests.rs"]
mod fuzz_tests;
