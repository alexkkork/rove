//! Current-world joint registration and rigid connectivity. No force solver.
use super::{
    geometry, values,
    world::{self, WorldRef},
};
use mlua::{Lua, MultiValue, Value};
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    rc::{Rc, Weak},
};

#[path = "joint_events.rs"]
mod events;
pub(crate) use events::{refresh, watch_signal};
fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Scope {
    All,
    Rigid,
}
pub(crate) fn rigid_class(class: &str) -> bool {
    matches!(
        class,
        "Weld" | "Snap" | "ManualWeld" | "Motor" | "Motor6D" | "WeldConstraint"
    )
}
pub(crate) fn joint_class(class: &str) -> bool {
    matches!(class, "WeldConstraint" | "NoCollisionConstraint")
        || world::class_chain(class)
            .iter()
            .any(|c| matches!(c.as_str(), "JointInstance" | "Constraint"))
}
fn part_endpoints(class: &str) -> bool {
    matches!(class, "WeldConstraint" | "NoCollisionConstraint")
        || world::class_chain(class)
            .iter()
            .any(|c| c == "JointInstance")
}
fn breakable_joint_class(class: &str) -> bool {
    class == "WeldConstraint"
        || world::class_chain(class)
            .iter()
            .any(|c| c == "JointInstance")
}
pub(crate) fn is_joint(ctx: &WorldRef, id: &str) -> bool {
    ctx.borrow().nodes.class_name(id).is_some_and(joint_class)
}

pub(crate) fn property_in_world(ctx: &world::World, id: &str, key: &str) -> mlua::Result<Json> {
    if ctx.nodes.is_materialized(id) {
        return world::get_property_from_world(ctx, id, key);
    }
    let Some(class) = ctx.nodes.class_name(id) else {
        return Err(err("instance is not in this world"));
    };
    let Some(projected) = ctx.nodes.projected(id) else {
        return world::get_property_from_world(ctx, id, key);
    };
    if let Some(value) = projected.property(key).map_err(mlua::Error::RuntimeError)? {
        return Ok(value);
    }
    // A property replicated under its wire name (WeldConstraint.Part0 as
    // Part0Internal), as the Lua read resolves it.
    if let Some(wire_key) = super::world_aliases::wire_key(class, key) {
        if let Some(value) = projected.property(wire_key).map_err(mlua::Error::RuntimeError)? {
            if let Some(value) = super::world_aliases::from_wire(class, wire_key, &value)
                .map_err(mlua::Error::RuntimeError)?
            {
                return Ok(value);
            }
        }
    }
    if projected.raw().record_field("received_creation_complete") == Some(json!(true)) {
        if let Ok((value, _)) = world::constructor_default(class, key) {
            return Ok(value);
        }
    }
    Err(err(format!(
        "property '{key}' unavailable in snapshot for {class} ({class})"
    )))
}

/// Resolve a container without treating missing ancestry as a detached object.
pub(crate) fn container(
    ctx: &WorldRef,
    start: &str,
    allow_service: bool,
) -> mlua::Result<Option<String>> {
    container_in(&ctx.borrow(), start, allow_service)
}
fn is_a_in(w: &world::World, id: &str, class: &str) -> bool {
    w.nodes
        .class_name(id)
        .is_some_and(|c| c == class || world::class_chain(c).iter().any(|p| p == class))
}
fn container_in(
    ctx: &world::World,
    start: &str,
    allow_service: bool,
) -> mlua::Result<Option<String>> {
    let mut current = Some(start.to_owned());
    let mut seen = HashSet::new();
    while let Some(id) = current {
        if !seen.insert(id.clone()) || seen.len() > 100_000 {
            return Err(err("joint ancestry contains a cycle or exceeds its limit"));
        }
        let Some(class) = ctx.nodes.class_name(&id) else {
            return Err(err("joint ancestry is unresolved"));
        };
        if !ctx.nodes.is_live(&id) {
            return Ok(None);
        }
        if is_a_in(ctx, &id, "WorldRoot") {
            return Ok(Some(id));
        }
        if allow_service && class == "JointsService" {
            return Ok(Some("@JointsService".into()));
        }
        current = ctx.nodes.parent(&id).flatten();
    }
    Ok(None)
}
/// The graph's maps are rebuilt on every topology change and were mostly SipHash time;
/// foldhash (as NodeMap uses) is several times faster on short id strings. Nothing
/// depends on their iteration order.
pub(crate) type FastMap<K, V> = HashMap<K, V, foldhash::fast::RandomState>;

/// `container_in` for every joint and endpoint of one graph build. The world does not change
/// during a build and joints in one model share their ancestors, so each walk records its
/// answer for every instance it passed and later walks stop at the first known one. Only
/// answers are recorded; a walk that fails (unresolved or cyclic ancestry) fails again.
#[derive(Default)]
struct Containers {
    known: [FastMap<String, Option<String>>; 2],
    /// Whether each class met is a WorldRoot.
    world_roots: FastMap<String, bool>,
}
impl Containers {
    fn of(&mut self, ctx: &world::World, start: &str, allow_service: bool) -> mlua::Result<Option<String>> {
        let Self { known, world_roots } = self;
        let known = &mut known[usize::from(allow_service)];
        if let Some(answer) = known.get(start) {
            return Ok(answer.clone());
        }
        let mut path: Vec<String> = Vec::new();
        let mut current = Some(start.to_owned());
        let mut answer = None;
        while let Some(id) = current {
            if let Some(found) = known.get(&id) {
                answer = found.clone();
                break;
            }
            if path.len() >= 100_000 || (path.len() > 1024 && path.contains(&id)) {
                return Err(err("joint ancestry contains a cycle or exceeds its limit"));
            }
            // One record lookup per step: class, liveness and parent together.
            let Some((class, live, parent)) = ctx.nodes.ancestry_header(&id) else {
                return Err(err("joint ancestry is unresolved"));
            };
            let world_root = match world_roots.get(class) {
                Some(&cached) => cached,
                None => {
                    let is_root = class == "WorldRoot"
                        || world::class_chain(class).iter().any(|c| c == "WorldRoot");
                    world_roots.insert(class.to_owned(), is_root);
                    is_root
                }
            };
            let next = if !live {
                None
            } else if world_root {
                answer = Some(id.clone());
                None
            } else if allow_service && class == "JointsService" {
                answer = Some("@JointsService".into());
                None
            } else {
                parent.map(std::borrow::Cow::into_owned)
            };
            let done = next.is_none();
            path.push(id);
            if done {
                break;
            }
            current = next;
        }
        for id in path {
            known.insert(id, answer.clone());
        }
        Ok(answer)
    }
}
fn endpoint(
    ctx: &world::World,
    joint: &str,
    key: &str,
    attachment: bool,
    deps: &mut Vec<String>,
) -> mlua::Result<Option<String>> {
    let value = property_in_world(ctx, joint, key)?;
    if value.is_null() {
        return Ok(None);
    }
    let mut id = value
        .get("$ref")
        .and_then(Json::as_str)
        .ok_or_else(|| err("invalid joint endpoint reference"))?
        .to_owned();
    // The answer depends on this instance (missing or not) and, for an
    // attachment, on every ancestor walked up to its part.
    deps.push(id.clone());
    if !ctx.nodes.contains_key(&id) {
        return Err(err("joint endpoint is unresolved"));
    }
    if !ctx.nodes.is_live(&id) {
        return Ok(None);
    }
    if !is_a_in(ctx, &id, if attachment { "Attachment" } else { "BasePart" }) {
        return Err(err("joint endpoint has incorrect class"));
    }
    if !attachment {
        return Ok(Some(id));
    }
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(id.clone()) || seen.len() > 100_000 {
            return Err(err(
                "attachment endpoint ancestry contains a cycle or exceeds its limit",
            ));
        }
        let Some(parent) = ctx.nodes.parent(&id).flatten() else {
            return Ok(None);
        };
        id = parent;
        deps.push(id.clone());
        if !ctx.nodes.contains_key(&id) {
            return Err(err("attachment endpoint ancestor is unresolved"));
        }
        if !ctx.nodes.is_live(&id) {
            return Ok(None);
        }
        if is_a_in(ctx, &id, "BasePart") {
            return Ok(Some(id));
        }
        if is_a_in(ctx, &id, "WorldRoot") {
            return Ok(None);
        }
    }
}
fn enum_number(ctx: &world::World, id: &str, key: &str, kind: &str, max: i64) -> mlua::Result<i64> {
    let value = property_in_world(ctx, id, key)?;
    let raw = if let Some(e) = value.get("$enum") {
        if e["type"] != kind {
            return Err(err("constraint mode has the wrong enum type"));
        }
        &e["value"]
    } else {
        &value
    };
    raw.as_f64()
        .filter(|n| n.is_finite() && n.fract() == 0. && *n >= 0. && *n <= max as f64)
        .map(|n| n as i64)
        .ok_or_else(|| err("constraint mode is unavailable or invalid"))
}
fn single_endpoint(ctx: &world::World, id: &str, class: &str) -> mlua::Result<bool> {
    match class {
        "VectorForce" | "Torque" | "LinearVelocity" | "AngularVelocity" => {
            Ok(enum_number(ctx, id, "RelativeTo", "ActuatorRelativeTo", 2)? != 1)
        }
        "AlignPosition" => Ok(enum_number(ctx, id, "Mode", "PositionAlignmentMode", 1)? == 0),
        "AlignOrientation" => Ok(enum_number(ctx, id, "Mode", "OrientationAlignmentMode", 1)? == 0),
        _ => Ok(false),
    }
}

/// Defaults explicitly documented by Creator Hub. Only used for local creation;
/// a received instance with missing mode data stays unavailable.
pub(crate) fn local_mode_default(class: &str, key: &str) -> Option<Json> {
    let (kind, name, value) = match (class, key) {
        ("VectorForce" | "Torque", "RelativeTo") => ("ActuatorRelativeTo", "Attachment0", 0),
        ("LinearVelocity", "RelativeTo") => ("ActuatorRelativeTo", "World", 2),
        ("AlignPosition", "Mode") => ("PositionAlignmentMode", "TwoAttachment", 1),
        ("AlignOrientation", "Mode") => ("OrientationAlignmentMode", "TwoAttachment", 1),
        _ => return None,
    };
    Some(json!({"$enum":{"type":kind,"name":name,"value":value}}))
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Edge {
    pub id: String,
    pub class: String,
    pub a: Option<String>,
    pub b: Option<String>,
    pub rigid: bool,
    pub active: bool,
    /// Connected in the world (both ends and the joint itself), even when a
    /// rigid loop makes it redundant and so not Active.
    pub connected: bool,
    pub error: Option<String>,
}
#[derive(Default)]
struct Dsu {
    parent: FastMap<String, String>,
    anchored: FastMap<String, bool>,
}
impl Dsu {
    fn root(&mut self, id: &str) -> String {
        let mut root = id.to_owned();
        while self.parent.get(&root).is_some_and(|p| p != &root) {
            root = self.parent[&root].clone();
        }
        let mut cursor = id.to_owned();
        while self.parent.get(&cursor).is_some_and(|p| p != &cursor) {
            let next = self.parent[&cursor].clone();
            self.parent.insert(cursor, root.clone());
            cursor = next;
        }
        self.parent
            .entry(root.clone())
            .or_insert_with(|| root.clone());
        root
    }
    fn join(&mut self, a: &str, b: &str, aa: bool, ab: bool) -> bool {
        let a = self.root(a);
        let b = self.root(b);
        let aa = aa || self.anchored.get(&a).copied().unwrap_or(false);
        let ab = ab || self.anchored.get(&b).copied().unwrap_or(false);
        self.anchored.insert(a.clone(), aa);
        self.anchored.insert(b.clone(), ab);
        if a == b || aa && ab {
            return false;
        }
        self.parent.insert(b, a.clone());
        self.anchored.insert(a, aa || ab);
        true
    }
}
#[derive(Clone)]
pub(crate) struct Graph {
    /// One entry per joint candidate in world order. A candidate that is destroyed (or
    /// gone) is a blank entry: empty id and class, no endpoints, never active or
    /// connected, and absent from `incident` and `by_id`, so code that walks `edges`
    /// passes over it. Keeping the slots lets the graph be updated in place.
    pub edges: Vec<Edge>,
    pub incident: FastMap<String, Vec<usize>>,
    by_id: FastMap<String, usize>,
}

struct CachedGraph {
    world: Weak<RefCell<world::World>>,
    topology_revision: u64,
    node_count: usize,
    graph: Rc<Graph>,
    state: Box<Incremental>,
}

thread_local! {
    // The cache is VM-thread local and weakly tied to the world it describes.
    // Local pose writes do not change sequence or node count, so repeated
    // Position writes reuse the same connectivity graph.
    static GRAPH_CACHE: RefCell<HashMap<(usize, Scope), CachedGraph>> = RefCell::new(HashMap::new());
    #[cfg(test)]
    static GRAPH_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    static FULL_GRAPH_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
const GRAPH_CACHE_LIMIT: usize = 64;
const EDGE_LIMIT: usize = 100_000;

/// The instances whose joint-relevant state changed since the graph was last built:
/// ids written by `note_topology_ids`, or "everything" (`note_topology_full`). Each
/// cached graph reads it from its own cursor, so the log is shared by both scopes;
/// a graph that falls behind a trimmed log is rebuilt in full.
#[derive(Default, Clone)]
pub(crate) struct JointDirtyLog {
    ids: Vec<Box<str>>,
    /// Log position of `ids[0]`.
    base: u64,
    /// A graph whose cursor is before this position must be rebuilt in full.
    full_before: u64,
    /// `joint_topology_revision` after the last logged change. Anything else that moves
    /// the revision is not described by the log, so a graph then rebuilds in full.
    logged_revision: u64,
}
const DIRTY_LOG_LIMIT: usize = 1 << 16;
impl JointDirtyLog {
    fn end(&self) -> u64 {
        self.base + self.ids.len() as u64
    }
}

/// `world`'s joint log position, for `topology_ids_since`: (world uid, position).
pub(crate) fn topology_cursor(world: &world::World) -> (u64, u64) {
    (world.uid, world.joint_dirty.end())
}

/// The ids `world` logged as joint topology changes since `cursor`, or None when the
/// log cannot say (another world, a trimmed log, or a change it did not log).
pub(crate) fn topology_ids_since(world: &world::World, cursor: Option<(u64, u64)>) -> Option<Vec<Box<str>>> {
    let (uid, position) = cursor?;
    let log = &world.joint_dirty;
    if uid != world.uid
        || log.logged_revision != world.joint_topology_revision
        || position < log.full_before
        || position < log.base
        || position > log.end()
    {
        return None;
    }
    Some(log.ids[(position - log.base) as usize..].to_vec())
}

/// Record a joint topology change confined to `ids` (instances created, removed,
/// reparented, or whose joint fields, Enabled or Anchored changed).
pub(crate) fn note_topology_ids<'a>(world: &mut world::World, ids: impl IntoIterator<Item = &'a str>) {
    world.joint_topology_revision = world.joint_topology_revision.wrapping_add(1);
    let log = &mut world.joint_dirty;
    for id in ids {
        if log.ids.len() >= DIRTY_LOG_LIMIT {
            let end = log.end();
            log.ids = Vec::new();
            log.base = end;
            log.full_before = end;
        }
        // No deduplication against the last entry: a graph may already have read it.
        log.ids.push(id.into());
    }
    log.logged_revision = world.joint_topology_revision;
}

/// Record a joint topology change that may involve anything.
pub(crate) fn note_topology_full(world: &mut world::World) {
    world.joint_topology_revision = world.joint_topology_revision.wrapping_add(1);
    let log = &mut world.joint_dirty;
    // Move the log one position on, so a graph that had read everything (its cursor at
    // the old end) is also before `full_before` and rebuilds in full.
    let end = log.end() + 1;
    log.ids = Vec::new();
    log.base = end;
    log.full_before = end;
    log.logged_revision = world.joint_topology_revision;
}

/// What the graph keeps between builds to update itself: the candidate behind each slot,
/// the anchoring flags of each rigid joint that takes part in assembly resolution, and
/// which slots depend on each instance.
#[derive(Default)]
struct Incremental {
    order_epoch: u64,
    /// World order entries already scanned for candidates.
    scanned: usize,
    /// Joint log position read so far.
    cursor: u64,
    /// Joint id per slot (`Graph::edges` index).
    slots: Vec<Box<str>>,
    /// (Part0/Attachment0 part Anchored, Part1 part Anchored) of a rigid joint that
    /// connects two parts and so joins assemblies; None otherwise.
    flags: Vec<Option<(bool, bool)>>,
    /// Slots whose evaluation read each instance. Entries of a slot's earlier evaluation
    /// stay until the next full build (a needless re-evaluation is harmless).
    deps: FastMap<Box<str>, Vec<u32>>,
    dep_entries: usize,
    live_dep_entries: usize,
    slot_dep_counts: Vec<u32>,
    live_edges: usize,
}

/// One joint, as the full build evaluates it, and its anchoring flags when it joins
/// assemblies (the active state of those comes from resolving each assembly).
fn evaluate(
    ctx: &world::World,
    id: &str,
    containers: &mut Containers,
    deps: &mut Vec<String>,
) -> (Edge, Option<(bool, bool)>) {
    deps.push(id.to_owned());
    let class = ctx.nodes.class_name(id).unwrap_or("").to_owned();
    let parts = part_endpoints(&class);
    let mut edge = Edge {
        id: id.to_owned(),
        rigid: rigid_class(&class),
        class: class.clone(),
        a: None,
        b: None,
        active: false,
        connected: false,
        error: None,
    };
    let mut inactive = false;
    let single = if parts {
        Ok(false)
    } else {
        single_endpoint(ctx, id, &class)
    };
    let mode_known = single.is_ok();
    let single = match single {
        Ok(v) => v,
        Err(e) => {
            edge.error = Some(e.to_string());
            false
        }
    };
    for (key, out) in [
        (if parts { "Part0" } else { "Attachment0" }, &mut edge.a),
        (if parts { "Part1" } else { "Attachment1" }, &mut edge.b),
    ] {
        match endpoint(ctx, id, key, !parts, deps) {
            Ok(Some(v)) => *out = Some(v),
            Ok(None) => inactive = true,
            Err(e) => edge.error = Some(e.to_string()),
        }
        if single || !mode_known {
            break;
        }
    }
    let eligibility = (|| -> mlua::Result<()> {
        match property_in_world(ctx, id, "Enabled")? {
            Json::Bool(false) => inactive = true,
            Json::Bool(true) => {}
            _ => return Err(err("joint Enabled state is unavailable")),
        }
        let root = containers.of(
            ctx,
            id,
            parts && !matches!(class.as_str(), "WeldConstraint" | "NoCollisionConstraint"),
        )?;
        if root.is_none() {
            inactive = true;
        }
        if let Some(a) = &edge.a {
            let first = containers.of(ctx, a, false)?;
            if first.is_none() {
                inactive = true;
            }
            if single && root != first {
                inactive = true;
            }
            if let Some(b) = &edge.b {
                let second = containers.of(ctx, b, false)?;
                let reference_only = matches!(class.as_str(), "VectorForce" | "Torque");
                if first != second || a == b && !reference_only {
                    inactive = true;
                }
                if root.as_deref() == Some("@JointsService") {
                    if !first
                        .as_deref()
                        .is_some_and(|id| ctx.nodes.class_name(id) == Some("Workspace"))
                    {
                        inactive = true;
                    }
                } else if root != first {
                    inactive = true;
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = eligibility {
        edge.error = Some(e.to_string());
    }
    if inactive {
        edge.error = None;
    }
    // Whatever the walks above reached, the joint and its parts stop being live when
    // any ancestor is removed (only the removed root is reported): depend on every
    // ancestor of each.
    for start in std::iter::once(id).chain(edge.a.as_deref()).chain(edge.b.as_deref()) {
        record_ancestors(ctx, start, deps);
    }
    let mut flags = None;
    if !inactive && edge.error.is_none() && edge.a.is_some() && (edge.b.is_some() || single) {
        edge.active = true;
        edge.connected = true;
        if edge.rigid {
            let a = edge.a.as_deref().unwrap();
            let b = edge.b.as_deref().unwrap();
            let read = |id| {
                property_in_world(ctx, id, "Anchored")?
                    .as_bool()
                    .ok_or_else(|| err("joint endpoint Anchored state is unavailable"))
            };
            match read(a).and_then(|aa| Ok((aa, read(b)?))) {
                Ok(pair) => flags = Some(pair),
                Err(e) => edge.error = Some(e.to_string()),
            }
            // Active comes from resolving the assembly (`resolve_assemblies`).
            edge.active = false;
        }
    }
    (edge, flags)
}

/// Push `start` and each of its ancestors (up to a missing one, included) onto `deps`.
fn record_ancestors(ctx: &world::World, start: &str, deps: &mut Vec<String>) {
    let mut current = Some(start.to_owned());
    let mut steps = 0usize;
    while let Some(id) = current {
        steps += 1;
        if steps > 4096 {
            break;
        }
        current = ctx.nodes.parent(&id).flatten();
        deps.push(id);
    }
}

fn blank_edge() -> Edge {
    Edge {
        id: String::new(),
        class: String::new(),
        a: None,
        b: None,
        rigid: false,
        active: false,
        connected: false,
        error: None,
    }
}

fn add_incident(incident: &mut FastMap<String, Vec<usize>>, part: &str, slot: usize) {
    let list = match incident.get_mut(part) {
        Some(list) => list,
        None => incident.entry(part.to_owned()).or_default(),
    };
    if let Err(position) = list.binary_search(&slot) {
        list.insert(position, slot);
    }
}

fn remove_incident(incident: &mut FastMap<String, Vec<usize>>, part: &str, slot: usize) {
    if let Some(list) = incident.get_mut(part) {
        if let Ok(position) = list.binary_search(&slot) {
            list.remove(position);
        }
        if list.is_empty() {
            incident.remove(part);
        }
    }
}

/// Run the rigid joints' assembly resolution (the full build's union-find, in world order)
/// over `slots`, which must be whole assemblies: whether a weld in an assembly is active
/// depends only on that assembly's welds and their order.
fn resolve_assemblies(graph: &mut Graph, flags: &[Option<(bool, bool)>], slots: &[usize]) {
    let mut dsu = Dsu::default();
    for &slot in slots {
        let Some((aa, ab)) = flags[slot] else { continue };
        let edge = &graph.edges[slot];
        let (Some(a), Some(b)) = (edge.a.as_deref(), edge.b.as_deref()) else { continue };
        let active = dsu.join(a, b, aa, ab);
        graph.edges[slot].active = active;
    }
}

impl Incremental {
    fn accepts(scope: Scope, class: &str) -> bool {
        if scope == Scope::Rigid {
            rigid_class(class)
        } else {
            joint_class(class)
        }
    }

    /// Evaluate `slot` again (or for the first time) and update the indexes; the parts
    /// it touched before and after go to `touched`.
    fn refresh_slot(
        &mut self,
        ctx: &world::World,
        scope: Scope,
        graph: &mut Graph,
        slot: usize,
        containers: &mut Containers,
        touched: &mut Vec<String>,
    ) {
        let id = self.slots[slot].clone();
        let mut deps = Vec::new();
        let live = ctx.nodes.is_live(&id)
            && ctx.nodes.class_name(&id).is_some_and(|class| Self::accepts(scope, class));
        let (edge, flags) = if live {
            evaluate(ctx, &id, containers, &mut deps)
        } else {
            // A destroyed or missing joint may come back (a received id created again).
            deps.push(id.to_string());
            (blank_edge(), None)
        };
        let old = std::mem::replace(&mut graph.edges[slot], blank_edge());
        if !old.id.is_empty() {
            self.live_edges -= 1;
            if old.rigid {
                touched.extend(old.a.iter().chain(old.b.iter()).cloned());
            }
            for part in old.a.iter().chain(old.b.iter()) {
                remove_incident(&mut graph.incident, part, slot);
            }
            if graph.by_id.get(&old.id) == Some(&slot) {
                graph.by_id.remove(&old.id);
                // Another live slot of the same id (received again) takes over.
                let other = self.deps.get(old.id.as_str()).and_then(|slots| {
                    slots
                        .iter()
                        .map(|other| *other as usize)
                        .filter(|other| *other != slot && graph.edges[*other].id == old.id)
                        .max()
                });
                if let Some(other) = other {
                    graph.by_id.insert(old.id.clone(), other);
                }
            }
        }
        if !edge.id.is_empty() {
            self.live_edges += 1;
            if let Some(a) = &edge.a {
                add_incident(&mut graph.incident, a, slot);
            }
            if let Some(b) = &edge.b {
                if edge.a.as_ref() != Some(b) {
                    add_incident(&mut graph.incident, b, slot);
                }
            }
            // Like the full build, a later duplicate of the same id wins.
            match graph.by_id.get(&edge.id) {
                Some(&other) if other > slot && !graph.edges[other].id.is_empty() => {}
                _ => {
                    graph.by_id.insert(edge.id.clone(), slot);
                }
            }
            if edge.rigid {
                touched.extend(edge.a.iter().chain(edge.b.iter()).cloned());
            }
        }
        graph.edges[slot] = edge;
        self.flags[slot] = flags;
        deps.sort_unstable();
        deps.dedup();
        self.live_dep_entries -= self.slot_dep_counts[slot] as usize;
        self.slot_dep_counts[slot] = deps.len() as u32;
        self.live_dep_entries += deps.len();
        self.dep_entries += deps.len();
        for dep in deps {
            let list = match self.deps.get_mut(dep.as_str()) {
                Some(list) => list,
                None => self.deps.entry(dep.into_boxed_str()).or_default(),
            };
            if list.last() != Some(&(slot as u32)) {
                list.push(slot as u32);
            }
        }
    }

    /// Append candidates from the world order entries not scanned yet; their ids are
    /// also changed instances (`changed`).
    fn scan(&mut self, ctx: &world::World, scope: Scope, graph: &mut Graph, changed: &mut Vec<usize>, new_ids: &mut Vec<Box<str>>) {
        let start = self.scanned;
        for id in ctx.header_order_from(start) {
            new_ids.push(id.into());
            if ctx.nodes.class_name(id).is_some_and(|class| Self::accepts(scope, class)) {
                changed.push(self.slots.len());
                self.slots.push(id.into());
                self.flags.push(None);
                self.slot_dep_counts.push(0);
                graph.edges.push(blank_edge());
            }
        }
        self.scanned = ctx.order_len();
    }

    fn full(ctx: &world::World, scope: Scope) -> mlua::Result<(Graph, Self)> {
        let mut state = Self {
            order_epoch: ctx.order_epoch,
            cursor: ctx.joint_dirty.end(),
            ..Self::default()
        };
        let mut graph = Graph {
            edges: Vec::new(),
            incident: FastMap::default(),
            by_id: FastMap::default(),
        };
        let mut slots = Vec::new();
        state.scan(ctx, scope, &mut graph, &mut slots, &mut Vec::new());
        let live = slots
            .iter()
            .filter(|slot| ctx.nodes.is_live(&state.slots[**slot]))
            .count();
        if live > EDGE_LIMIT {
            return Err(err("joint graph exceeds its edge limit"));
        }
        let mut containers = Containers::default();
        let mut touched = Vec::new();
        for slot in slots {
            state.refresh_slot(ctx, scope, &mut graph, slot, &mut containers, &mut touched);
        }
        let all = (0..graph.edges.len()).collect::<Vec<_>>();
        resolve_assemblies(&mut graph, &state.flags, &all);
        #[cfg(test)]
        FULL_GRAPH_BUILDS.with(|count| count.set(count.get().saturating_add(1)));
        Ok((graph, state))
    }

    /// Bring `graph` up to date with the world from the changes logged since the last
    /// build. False when the log can't say what changed (the caller rebuilds in full).
    fn update(
        &mut self,
        ctx: &world::World,
        scope: Scope,
        graph: &mut Rc<Graph>,
        node_count_changed: bool,
    ) -> mlua::Result<bool> {
        let log = &ctx.joint_dirty;
        if log.logged_revision != ctx.joint_topology_revision
            || self.cursor < log.full_before
            || self.cursor < log.base
            || self.cursor > log.end()
            || self.order_epoch != ctx.order_epoch
            || self.scanned > ctx.order_len()
            // Stale dependency entries piled up: start afresh.
            || self.dep_entries > self.live_dep_entries.saturating_mul(4) + 65_536
        {
            return Ok(false);
        }
        let logged = &log.ids[(self.cursor - log.base) as usize..];
        if node_count_changed && logged.is_empty() && self.scanned == ctx.order_len() {
            // Records came or went without a logged change or a new order entry.
            return Ok(false);
        }
        let graph = Rc::make_mut(graph);
        let mut slots = Vec::new();
        let mut new_ids = Vec::new();
        self.scan(ctx, scope, graph, &mut slots, &mut new_ids);
        for id in logged.iter().chain(new_ids.iter()) {
            if let Some(dependents) = self.deps.get(id.as_ref()) {
                slots.extend(dependents.iter().map(|slot| *slot as usize));
            }
        }
        slots.sort_unstable();
        slots.dedup();
        let mut containers = Containers::default();
        let mut touched = Vec::new();
        for &slot in &slots {
            self.refresh_slot(ctx, scope, graph, slot, &mut containers, &mut touched);
        }
        if self.live_edges > EDGE_LIMIT {
            return Err(err("joint graph exceeds its edge limit"));
        }
        // Resolve every assembly that holds a part a changed rigid joint touched, before
        // or after the change; the others are exactly as they were.
        if !touched.is_empty() {
            let mut seen_parts: HashSet<String> = HashSet::new();
            let mut seen_slots: HashSet<usize> = HashSet::new();
            let mut queue = touched;
            let mut component = Vec::new();
            while let Some(part) = queue.pop() {
                if !seen_parts.insert(part.clone()) {
                    continue;
                }
                for &slot in graph.incident.get(&part).into_iter().flatten() {
                    if self.flags[slot].is_none() || !seen_slots.insert(slot) {
                        continue;
                    }
                    component.push(slot);
                    let edge = &graph.edges[slot];
                    for other in edge.a.iter().chain(edge.b.iter()) {
                        if !seen_parts.contains(other) {
                            queue.push(other.clone());
                        }
                    }
                }
            }
            component.sort_unstable();
            resolve_assemblies(graph, &self.flags, &component);
        }
        self.cursor = log.end();
        Ok(true)
    }
}

/// Mark a joint topology edit that may involve anything; the graph is rebuilt in full.
/// Callers must use this only for connectivity inputs, never ordinary poses or
/// unrelated replicated properties.
pub(crate) fn invalidate_cache(ctx: &WorldRef) {
    note_topology_full(&mut ctx.borrow_mut());
    let world_key = Rc::as_ptr(ctx) as usize;
    GRAPH_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .retain(|(key, _), _| *key != world_key);
    });
}

/// Mark a joint topology edit of `id`: created, removed or reparented, or a change to its
/// joint fields, Enabled or Anchored. The graph updates the joints that depend on it.
pub(crate) fn invalidate_id(ctx: &WorldRef, id: &str) {
    note_topology_ids(&mut ctx.borrow_mut(), [id]);
}

struct Candidates {
    epoch: u64,
    scanned: usize,
    ids: Vec<Box<str>>,
}
thread_local! {
    /// Joint candidate ids per (world uid, scope), in world order.
    static CANDIDATES: RefCell<HashMap<(u64, Scope), Candidates>> = RefCell::new(HashMap::new());
}

/// Ids of the joint classes `scope` covers, in world order, destroyed ones included:
/// kept per world and scope and extended by the entries appended since the last call.
pub(crate) fn candidate_ids(ctx: &world::World, scope: Scope) -> Vec<Box<str>> {
    let accepts = |class: &str| {
        if scope == Scope::Rigid {
            rigid_class(class)
        } else {
            joint_class(class)
        }
    };
    let key = (ctx.uid, scope);
    CANDIDATES.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.len() > 16 && !cache.contains_key(&key) {
                cache.clear();
            }
            let entry = cache.entry(key).or_insert_with(|| Candidates {
                epoch: ctx.order_epoch,
                scanned: 0,
                ids: Vec::new(),
            });
            if entry.epoch != ctx.order_epoch || entry.scanned > ctx.order_len() {
                *entry = Candidates { epoch: ctx.order_epoch, scanned: 0, ids: Vec::new() };
            }
            for id in ctx.header_order_from(entry.scanned) {
                if ctx.nodes.class_name(id).is_some_and(accepts) {
                    entry.ids.push(id.into());
                }
            }
            entry.scanned = ctx.order_len();
            entry.ids.clone()
    })
}

/// Classes that are never a part or a joint: effects, sounds, lights, decals, value objects,
/// remotes and 2D GUI. One with no children cannot change the joint graph by being created,
/// removed, moved or edited.
pub(crate) const LEAF_CLASSES: &[&str] = &[
    "Sound", "SoundGroup", "ParticleEmitter", "Trail", "Beam", "Fire", "Smoke", "Sparkles",
    "Explosion", "PointLight", "SpotLight", "SurfaceLight", "Highlight", "Decal", "Texture",
    "SelectionBox", "BoxHandleAdornment", "SphereHandleAdornment", "StringValue", "IntValue",
    "NumberValue", "BoolValue", "ObjectValue", "CFrameValue", "Vector3Value", "Color3Value",
    "BrickColorValue", "RayValue", "RemoteEvent", "RemoteFunction", "UnreliableRemoteEvent",
    "BindableEvent", "BindableFunction", "Animation", "AnimationTrack", "Frame", "TextLabel",
    "TextButton", "TextBox", "ImageLabel", "ImageButton", "ScrollingFrame", "UICorner",
    "UIStroke", "UIGradient", "UIPadding", "UIListLayout", "UIGridLayout",
    "UIAspectRatioConstraint", "UIScale", "UISizeConstraint", "UITextSizeConstraint",
    "BillboardGui", "SurfaceGui", "ScreenGui",
    "UIFlexItem", "UITableLayout", "UIPageLayout", "CanvasGroup", "VideoFrame",
    "TextChatMessageProperties", "ChorusSoundEffect", "CompressorSoundEffect",
    "DistortionSoundEffect", "EchoSoundEffect", "EqualizerSoundEffect", "FlangeSoundEffect",
    "PitchShiftSoundEffect", "ReverbSoundEffect", "TremoloSoundEffect", "SpecialMesh",
    "BlockMesh", "CylinderMesh", "FileMesh", "SurfaceAppearance", "Shirt", "Pants",
    "ShirtGraphic", "BodyColors", "HumanoidDescription", "BodyPartDescription",
    "AccessoryDescription", "WrapTarget", "WrapLayer", "ClickDetector", "ProximityPrompt",
    "IntConstrainedValue", "DoubleConstrainedValue", "NumberPose", "Pose", "Keyframe",
    "KeyframeSequence", "KeyframeMarker", "BloomEffect", "BlurEffect", "ColorCorrectionEffect",
    "SunRaysEffect", "DepthOfFieldEffect", "Atmosphere", "Sky", "Clouds",
    "ImageHandleAdornment", "LineHandleAdornment", "CylinderHandleAdornment",
    "ConeHandleAdornment", "SelectionSphere",
];

pub(crate) fn leaf_class(class: &str) -> bool {
    LEAF_CLASSES.contains(&class)
}

/// A leaf-class instance whose descendants are all leaf classes (one holding a part, an
/// attachment or a joint is not a leaf). Large subtrees are not walked and do not count.
pub(crate) fn leaf_instance(world: &world::World, id: &str) -> bool {
    leaf_subtree(world, id, 1024)
}

fn leaf_subtree(world: &world::World, id: &str, limit: usize) -> bool {
    let mut pending = vec![id.to_owned()];
    let mut visited = 0usize;
    while let Some(current) = pending.pop() {
        visited += 1;
        if visited > limit || !world.nodes.class_name(&current).is_some_and(leaf_class) {
            return false;
        }
        pending.extend(world.children_of(&current));
    }
    true
}

/// Records that can matter to the joint graph; leaf records come and go freely.
fn graph_relevant_count(world: &world::World) -> usize {
    world.nodes.len().saturating_sub(world.nodes.class_count(LEAF_CLASSES))
}

impl Graph {
    pub fn build(ctx: &WorldRef, scope: Scope) -> mlua::Result<Rc<Self>> {
        let world_key = Rc::as_ptr(ctx) as usize;
        let (topology_revision, node_count) = {
            let world = ctx.borrow();
            (world.joint_topology_revision, graph_relevant_count(&world))
        };
        let cached = GRAPH_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.retain(|_, entry| entry.world.strong_count() > 0);
            cache.remove(&(world_key, scope))
        });
        if let Some(mut entry) = cached.filter(|entry| {
            entry
                .world
                .upgrade()
                .is_some_and(|cached| Rc::ptr_eq(&cached, ctx))
        }) {
            if entry.topology_revision == topology_revision && entry.node_count == node_count {
                let graph = entry.graph.clone();
                Self::remember(ctx, scope, entry);
                return Ok(graph);
            }
            let updated = entry.state.update(
                &ctx.borrow(),
                scope,
                &mut entry.graph,
                entry.node_count != node_count,
            )?;
            if updated {
                #[cfg(test)]
                GRAPH_BUILDS.with(|count| count.set(count.get().saturating_add(1)));
                entry.topology_revision = topology_revision;
                entry.node_count = node_count;
                let graph = entry.graph.clone();
                Self::remember(ctx, scope, entry);
                return Ok(graph);
            }
        }
        let (graph, state) = Incremental::full(&ctx.borrow(), scope)?;
        #[cfg(test)]
        GRAPH_BUILDS.with(|count| count.set(count.get().saturating_add(1)));
        let graph = Rc::new(graph);
        Self::remember(
            ctx,
            scope,
            CachedGraph {
                world: Rc::downgrade(ctx),
                topology_revision,
                node_count,
                graph: graph.clone(),
                state: Box::new(state),
            },
        );
        Ok(graph)
    }
    fn remember(ctx: &WorldRef, scope: Scope, entry: CachedGraph) {
        let world_key = Rc::as_ptr(ctx) as usize;
        GRAPH_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            // Worlds/VMs can be short lived. Keep this opportunistic cache
            // bounded and let an evicted graph be rebuilt on demand.
            if !cache.contains_key(&(world_key, scope)) && cache.len() >= GRAPH_CACHE_LIMIT {
                if let Some(key) = cache.keys().next().copied() {
                    cache.remove(&key);
                }
            }
            cache.insert((world_key, scope), entry);
        });
    }
    /// The whole graph built from scratch without the cache (one edge per live joint, no
    /// blank slots): for a world that isn't shared (`assembly_history`), and the reference
    /// the incremental graph is tested against.
    pub(crate) fn build_in_world(ctx: &world::World, scope: Scope) -> mlua::Result<Self> {
        let accepts = |class: &str| {
            if scope == Scope::Rigid {
                rigid_class(class)
            } else {
                joint_class(class)
            }
        };
        // The world's order only grows between replacements, so the joint candidates are
        // kept per world and scope, and only entries appended since are scanned (a full
        // scan per received batch dominated streaming games). Liveness and class are
        // checked again here, so the result equals filtering the whole order.
        let candidates = candidate_ids(ctx, scope);
        let ids = candidates
            .iter()
            .map(AsRef::as_ref)
            .filter(|id: &&str| ctx.nodes.is_live(id) && ctx.nodes.class_name(id).is_some_and(accepts))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if ids.len() > 100_000 {
            return Err(err("joint graph exceeds its edge limit"));
        }
        let mut graph = Self {
            edges: Vec::with_capacity(ids.len()),
            incident: FastMap::default(),
            by_id: FastMap::default(),
        };
        let mut dsu = Dsu::default();
        let mut containers = Containers::default();
        for id in ids {
            if !ctx.nodes.is_live(&id) {
                continue;
            }
            let Some(class) = ctx.nodes.class_name(&id).map(str::to_owned) else {
                continue;
            };
            let parts = part_endpoints(&class);
            let mut edge = Edge {
                id: id.clone(),
                rigid: rigid_class(&class),
                class: class.clone(),
                a: None,
                b: None,
                active: false,
                connected: false,
                error: None,
            };
            let mut inactive = false;
            let single = if parts {
                Ok(false)
            } else {
                single_endpoint(ctx, &id, &class)
            };
            let mode_known = single.is_ok();
            let single = match single {
                Ok(v) => v,
                Err(e) => {
                    edge.error = Some(e.to_string());
                    false
                }
            };
            for (key, out) in [
                (if parts { "Part0" } else { "Attachment0" }, &mut edge.a),
                (if parts { "Part1" } else { "Attachment1" }, &mut edge.b),
            ] {
                match endpoint(ctx, &id, key, !parts, &mut Vec::new()) {
                    Ok(Some(v)) => *out = Some(v),
                    Ok(None) => inactive = true,
                    Err(e) => edge.error = Some(e.to_string()),
                }
                if single || !mode_known {
                    break;
                }
            }
            let eligibility = (|| -> mlua::Result<()> {
                match property_in_world(ctx, &id, "Enabled")? {
                    Json::Bool(false) => inactive = true,
                    Json::Bool(true) => {}
                    _ => return Err(err("joint Enabled state is unavailable")),
                }
                let root = containers.of(
                    ctx,
                    &id,
                    parts && !matches!(class.as_str(), "WeldConstraint" | "NoCollisionConstraint"),
                )?;
                if root.is_none() {
                    inactive = true;
                }
                if let Some(a) = &edge.a {
                    let first = containers.of(ctx, a, false)?;
                    if first.is_none() {
                        inactive = true;
                    }
                    if single && root != first {
                        inactive = true;
                    }
                    if let Some(b) = &edge.b {
                        let second = containers.of(ctx, b, false)?;
                        let reference_only = matches!(class.as_str(), "VectorForce" | "Torque");
                        if first != second || a == b && !reference_only {
                            inactive = true;
                        }
                        if root.as_deref() == Some("@JointsService") {
                            if !first
                                .as_deref()
                                .is_some_and(|id| ctx.nodes.class_name(id) == Some("Workspace"))
                            {
                                inactive = true;
                            }
                        } else if root != first {
                            inactive = true;
                        }
                    }
                }
                Ok(())
            })();
            if let Err(e) = eligibility {
                edge.error = Some(e.to_string());
            }
            if inactive {
                edge.error = None;
            }
            if !inactive && edge.error.is_none() && edge.a.is_some() && (edge.b.is_some() || single)
            {
                edge.active = true;
                edge.connected = true;
                if edge.rigid {
                    let a = edge.a.as_deref().unwrap();
                    let b = edge.b.as_deref().unwrap();
                    let flags = (|| -> mlua::Result<(bool, bool)> {
                        let read = |id| {
                            property_in_world(ctx, id, "Anchored")?
                                .as_bool()
                                .ok_or_else(|| err("joint endpoint Anchored state is unavailable"))
                        };
                        Ok((read(a)?, read(b)?))
                    })();
                    match flags {
                        Ok((aa, ab)) => edge.active = dsu.join(a, b, aa, ab),
                        Err(e) => {
                            edge.active = false;
                            edge.error = Some(e.to_string());
                        }
                    }
                }
            }
            let index = graph.edges.len();
            if let Some(a) = &edge.a {
                graph.incident.entry(a.clone()).or_default().push(index);
            }
            if let Some(b) = &edge.b {
                if edge.a.as_ref() != Some(b) {
                    graph.incident.entry(b.clone()).or_default().push(index);
                }
            }
            graph.by_id.insert(id, index);
            graph.edges.push(edge);
        }
        Ok(graph)
    }
    pub fn connected(&self, id: &str, recursive: bool) -> mlua::Result<Vec<String>> {
        let mut result = Vec::new();
        let mut seen = HashSet::from([id.to_owned()]);
        let mut queue = VecDeque::from([id.to_owned()]);
        while let Some(next) = queue.pop_front() {
            for index in self.incident.get(&next).into_iter().flatten() {
                let e = &self.edges[*index];
                if !e.rigid {
                    continue;
                }
                // A joint whose other part hasn't replicated connects nothing,
                // like an inactive joint in Roblox. Unknown joint state (no
                // Enabled received) still fails rather than being guessed.
                if let Some(error) = &e.error {
                    if error.to_string().contains("joint endpoint is unresolved") {
                        continue;
                    }
                    return Err(err(format!("connected parts unavailable: {error}")));
                }
                if !e.active {
                    continue;
                }
                let other = if e.a.as_ref() == Some(&next) {
                    e.b.as_ref()
                } else {
                    e.a.as_ref()
                };
                if let Some(other) = other {
                    if seen.insert(other.clone()) {
                        result.push(other.clone());
                        if recursive {
                            queue.push_back(other.clone());
                        }
                    }
                }
            }
        }
        Ok(result)
    }
    pub fn active(&self, id: &str) -> mlua::Result<bool> {
        let Some(index) = self.by_id.get(id) else {
            return Ok(false);
        };
        let edge = &self.edges[*index];
        if let Some(error) = &edge.error {
            return Err(err(format!("joint state unavailable: {error}")));
        }
        Ok(edge.active)
    }
    fn joints(&self, id: &str) -> mlua::Result<Vec<String>> {
        let mut result = Vec::new();
        for index in self.incident.get(id).into_iter().flatten() {
            let edge = &self.edges[*index];
            if let Some(error) = &edge.error {
                return Err(err(format!("joint state unavailable: {error}")));
            }
            // GetJoints lists every joint attached to the part, redundant
            // welds in a rigid loop included.
            if edge.connected {
                result.push(edge.id.clone());
            }
        }
        Ok(result)
    }
    pub fn root(&self, ctx: &WorldRef, id: &str) -> mlua::Result<Option<String>> {
        if container(ctx, id, false)?.is_none() {
            return Ok(None);
        }
        geometry::mass_assembly_root(ctx, &self.connected(id, true)?, id).map(Some)
    }
    /// `root`, remembering the answer for every part of the assembly: the root depends
    /// only on the assembly's part set, so later parts of it skip the assembly walk.
    pub fn root_memoized(
        &self,
        ctx: &WorldRef,
        id: &str,
        memo: &mut HashMap<String, String>,
    ) -> mlua::Result<Option<String>> {
        if container(ctx, id, false)?.is_none() {
            return Ok(None);
        }
        if let Some(root) = memo.get(id) {
            return Ok(Some(root.clone()));
        }
        let members = self.connected(id, true)?;
        let root = geometry::mass_assembly_root(ctx, &members, id)?;
        for member in members {
            memo.insert(member, root.clone());
        }
        memo.insert(id.to_owned(), root.clone());
        Ok(Some(root))
    }
}

pub(crate) fn derived_property(ctx: &WorldRef, id: &str, key: &str) -> bool {
    key == "Active" && is_joint(ctx, id)
        || key == "AssemblyRootPart" && world::is_a(ctx, id, "BasePart")
}
fn observed_value(ctx: &WorldRef, graph: &Graph, id: &str, key: &str) -> mlua::Result<Json> {
    if key == "Active" {
        return Ok(json!(graph.active(id)?));
    }
    Ok(graph
        .root(ctx, id)?
        .map(|id| json!({"$ref":id}))
        .unwrap_or(Json::Null))
}
pub(crate) fn origin(ctx: &WorldRef, id: &str, key: &str) -> Option<String> {
    if !derived_property(ctx, id, key) {
        return None;
    }
    Some(
        if Graph::build(ctx, Scope::All)
            .and_then(|g| observed_value(ctx, &g, id, key))
            .is_ok()
        {
            "local"
        } else {
            "unavailable"
        }
        .into(),
    )
}
fn query(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    joints: bool,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "BasePart") {
        return Err(err("connection query requires a BasePart"));
    }
    // Arguments were cast by method_params (extra ones dropped, the flag a bool).
    let recursive = !joints && matches!(args.front(), Some(Value::Boolean(true)));
    let list = if !ctx.borrow().nodes.is_live(id) {
        Vec::new()
    } else if joints {
        Graph::build(ctx, Scope::All)?.joints(id)?
    } else if world_root(ctx, id).is_none() {
        // Roblox (checked): GetConnectedParts lists the part itself first;
        // outside a Workspace or WorldModel no joint acts, so it is the part
        // alone, or nothing when recursive (the part has no assembly).
        if recursive { Vec::new() } else { vec![id.to_owned()] }
    } else {
        let mut list = vec![id.to_owned()];
        list.extend(Graph::build(ctx, Scope::Rigid)?.connected(id, recursive)?);
        list
    };
    let table = lua.create_table_with_capacity(list.len(), 0)?;
    for (i, id) in list.iter().enumerate() {
        table.raw_set(i + 1, world::instance(lua, ctx, id)?)?;
    }
    Ok(MultiValue::from_vec(vec![Value::Table(table)]))
}
fn set_endpoint(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Value,
) -> mlua::Result<bool> {
    let parts =
        matches!(key, "Part0" | "Part1") && ctx.borrow().nodes.class_name(id).is_some_and(part_endpoints);
    let attachments =
        matches!(key, "Attachment0" | "Attachment1") && world::is_a(ctx, id, "Constraint");
    if !parts && !attachments {
        return Ok(false);
    }
    if !value.is_nil() {
        let target = world::instance_id(&value)
            .filter(|_| world::instance_belongs_to(&value, ctx))
            .ok_or_else(|| err("joint endpoint must belong to this world"))?;
        if !world::is_a(ctx, &target, if parts { "BasePart" } else { "Attachment" }) {
            return Err(err("joint endpoint has incorrect class"));
        }
    }
    world::set_property(lua, ctx, id, key, values::to_json(lua, &value)?)?;
    Ok(true)
}
pub(crate) fn break_joints(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !args.is_empty() {
        return Err(err("BreakJoints expects no arguments"));
    }
    let is_part = world::is_a(ctx, id, "BasePart");
    let is_model = !is_part && world::is_a(ctx, id, "Model");
    if !is_part && !is_model {
        return Err(err("BreakJoints requires a BasePart or Model"));
    }
    if !ctx.borrow().nodes.is_live(id) {
        return Ok(MultiValue::new());
    }
    let mut target_parts = HashSet::new();
    if is_part {
        target_parts.insert(id.to_owned());
    } else {
        for desc in world::descendants(ctx, id) {
            if ctx.borrow().nodes.is_live(&desc) && world::is_a(ctx, &desc, "BasePart") {
                target_parts.insert(desc);
            }
        }
    }
    if target_parts.is_empty() {
        return Ok(MultiValue::new());
    }
    let to_destroy = {
        let w = ctx.borrow();
        let mut joints = Vec::new();
        for jid in w.nodes.matching_class_ids(breakable_joint_class) {
            if !w.nodes.is_live(jid) || w.nodes.live_parent(jid).is_none() {
                continue;
            }
            let part_ref = |key: &str| {
                property_in_world(&w, jid, key)
                    .ok()
                    .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
            };
            let hit = part_ref("Part0")
                .as_deref()
                .is_some_and(|p| target_parts.contains(p))
                || part_ref("Part1")
                    .as_deref()
                    .is_some_and(|p| target_parts.contains(p));
            if hit {
                joints.push(jid.to_owned());
            }
        }
        joints
    };
    if !to_destroy.is_empty() {
        for jid in &to_destroy {
            world::destroy_instance(lua, ctx, jid)?;
        }
        invalidate_cache(ctx);
        world::refresh_derived_properties(lua)?;
    }
    Ok(MultiValue::new())
}

struct CollisionGroupRow {
    id: u8,
    mask: u32,
    name: String,
}

fn next_group_byte(bytes: &[u8], cursor: &mut usize) -> mlua::Result<u8> {
    let b = *bytes
        .get(*cursor)
        .ok_or_else(|| err("truncated CollisionGroupData"))?;
    *cursor += 1;
    Ok(b)
}

fn parse_collision_groups(world: &world::World, part_id: &str) -> mlua::Result<(Vec<CollisionGroupRow>, bool)> {
    let mut candidate = Some(part_id.to_owned());
    let mut resolved = None;
    let mut hops = 0usize;
    while let Some(cur) = candidate {
        if is_a_in(world, &cur, "WorldRoot") {
            resolved = Some(cur);
            break;
        }
        hops += 1;
        if hops > 100_000 {
            break;
        }
        candidate = world.nodes.parent(&cur).flatten();
    }
    let workspace_id = world.services.get("Workspace").cloned();
    let root = resolved
        .unwrap_or_else(|| workspace_id.clone().unwrap_or_else(|| part_id.to_owned()));
    let read_prop = |target: &str| {
        if let Ok(v) = world::get_property_from_world(world, target, "CollisionGroupData") {
            Some((v, false))
        } else if let Ok(v) = world::get_property_from_world(world, target, "CollisionGroups") {
            Some((v, true))
        } else {
            None
        }
    };
    let Some((raw, legacy)) =
        read_prop(&root).or_else(|| workspace_id.as_deref().and_then(read_prop))
    else {
        return Ok((
            vec![CollisionGroupRow {
                id: 0,
                mask: u32::MAX,
                name: "Default".into(),
            }],
            false,
        ));
    };
    let mut rows = Vec::new();
    if legacy {
        let s = raw
            .as_str()
            .ok_or_else(|| err("malformed legacy CollisionGroups"))?;
        if s.is_empty() {
            rows.push(CollisionGroupRow {
                id: 0,
                mask: u32::MAX,
                name: "Default".into(),
            });
        } else {
            for entry in s.split('\\') {
                let mut parts = entry.split('^');
                let name = parts.next().unwrap_or("");
                let gid = parts
                    .next()
                    .ok_or_else(|| err("malformed legacy CollisionGroups"))?
                    .parse::<u8>()
                    .map_err(|_| err("invalid collision group id"))?;
                let mask = parts
                    .next()
                    .ok_or_else(|| err("malformed legacy CollisionGroups"))?
                    .parse::<i64>()
                    .map_err(|_| err("invalid collision mask"))?;
                if parts.next().is_some()
                    || gid >= 32
                    || mask < i32::MIN as i64
                    || mask > u32::MAX as i64
                {
                    return Err(err("invalid legacy CollisionGroups"));
                }
                rows.push(CollisionGroupRow {
                    id: gid,
                    mask: mask as u32,
                    name: name.into(),
                });
            }
        }
    } else {
        let bytes = if let Some(data) = raw.as_str() {
            if data.len() > 4096 {
                return Err(err("collision group data exceeds limit"));
            }
            data.as_bytes().to_vec()
        } else {
            let hex = raw
                .get("$bytes_hex")
                .and_then(Json::as_str)
                .ok_or_else(|| err("CollisionGroupData requires bytes"))?;
            if hex.len() % 2 != 0 || hex.len() > 8192 {
                return Err(err("invalid CollisionGroupData bytes"));
            }
            hex.as_bytes()
                .chunks_exact(2)
                .map(|c| {
                    u8::from_str_radix(std::str::from_utf8(c).unwrap_or(""), 16)
                        .map_err(|_| err("invalid CollisionGroupData hex"))
                })
                .collect::<mlua::Result<Vec<_>>>()?
        };
        if bytes.is_empty() {
            rows.push(CollisionGroupRow {
                id: 0,
                mask: u32::MAX,
                name: "Default".into(),
            });
        } else {
            let mut p = 0usize;
            if next_group_byte(&bytes, &mut p)? != 1 {
                return Err(err("unsupported CollisionGroupData version"));
            }
            let count = next_group_byte(&bytes, &mut p)? as usize;
            if count == 0 || count > 32 {
                return Err(err("invalid collision group count"));
            }
            for _ in 0..count {
                let gid = next_group_byte(&bytes, &mut p)?;
                if next_group_byte(&bytes, &mut p)? != 4 {
                    return Err(err("unsupported collision mask width"));
                }
                let mut mask = 0u32;
                for shift in (0..32).step_by(8) {
                    mask |= (next_group_byte(&bytes, &mut p)? as u32) << shift;
                }
                let len = next_group_byte(&bytes, &mut p)? as usize;
                let end = p + len;
                if end > bytes.len() {
                    return Err(err("truncated collision group name"));
                }
                let name = std::str::from_utf8(&bytes[p..end])
                    .map_err(|_| err("collision group name must be UTF-8"))?
                    .to_owned();
                p = end;
                rows.push(CollisionGroupRow { id: gid, mask, name });
            }
            if p != bytes.len() {
                return Err(err("trailing CollisionGroupData bytes"));
            }
        }
    }
    let mut ids = 0u32;
    let mut names = HashSet::new();
    for r in &rows {
        if r.id >= 32
            || ids & (1 << r.id) != 0
            || !names.insert(r.name.clone())
            || (r.id == 0) != (r.name == "Default")
        {
            return Err(err("duplicate or out-of-range collision group ID/name"));
        }
        ids |= 1 << r.id;
    }
    if ids & 1 == 0 {
        return Err(err("collision group data lacks Default"));
    }
    Ok((rows, true))
}

/// The Workspace or WorldModel `id` is in, if any: joints only act there.
fn world_root(ctx: &WorldRef, id: &str) -> Option<String> {
    let w = ctx.borrow();
    let mut current = w.nodes.parent(id).flatten();
    let mut remaining = w.nodes.len();
    while let Some(node) = current {
        if w.nodes.class_name(&node).is_some_and(|class| world::class_is_a_pub(class, "WorldRoot")) {
            return Some(node);
        }
        if remaining == 0 {
            return None;
        }
        remaining -= 1;
        current = w.nodes.parent(&node).flatten();
    }
    None
}

pub(crate) fn can_collide_with(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    // The argument was cast before this runs (method_params): nil or an
    // Instance. Roblox's messages (checked on a live server).
    let v = args.into_iter().next().unwrap_or(Value::Nil);
    let Some(other) = world::instance_id(&v).filter(|_| world::instance_belongs_to(&v, ctx)) else {
        return Err(err("CanCollideWith expects a BasePart argument."));
    };
    if !world::is_a(ctx, &other, "BasePart") {
        return Err(err("CanCollideWith expects a BasePart argument."));
    }
    // Both parts must be in the same Workspace or WorldModel.
    match (world_root(ctx, id), world_root(ctx, &other)) {
        (Some(a), Some(b)) if a == b => {}
        _ => {
            return Err(err(
                "CanCollideWith expects both parts to be descendants of the same WorldRoot.",
            ))
        }
    }
    if !world::is_a(ctx, id, "BasePart")
        || !world::is_a(ctx, &other, "BasePart")
        || !ctx.borrow().nodes.is_live(id)
        || !ctx.borrow().nodes.is_live(&other)
    {
        return Err(err("CanCollideWith requires two live BaseParts"));
    }
    let can_collide = |part_id: &str| -> mlua::Result<bool> {
        let w = ctx.borrow();
        match property_in_world(&w, part_id, "CanCollide") {
            Ok(Json::Bool(b)) => Ok(b),
            Ok(_) => Err(err("part CanCollide is unavailable")),
            Err(_) => Ok(true),
        }
    };
    if !can_collide(id)? || !can_collide(&other)? {
        return Ok(MultiValue::from_vec(vec![Value::Boolean(false)]));
    }
    let blocked_by_ncc = {
        let w = ctx.borrow();
        let mut blocked = false;
        for cid in w.nodes.matching_class_ids(|c| {
            c == "NoCollisionConstraint"
                || world::class_chain(c)
                    .iter()
                    .any(|b| b == "NoCollisionConstraint")
        }) {
            if !w.nodes.is_live(cid) || w.nodes.live_parent(cid).is_none() {
                continue;
            }
            let enabled = property_in_world(&w, cid, "Enabled")
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if !enabled {
                continue;
            }
            let p0 = property_in_world(&w, cid, "Part0")
                .ok()
                .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
            let p1 = property_in_world(&w, cid, "Part1")
                .ok()
                .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
            if (p0.as_deref() == Some(id) && p1.as_deref() == Some(other.as_str()))
                || (p0.as_deref() == Some(other.as_str()) && p1.as_deref() == Some(id))
            {
                blocked = true;
                break;
            }
        }
        blocked
    };
    if blocked_by_ncc {
        return Ok(MultiValue::from_vec(vec![Value::Boolean(false)]));
    }
    let group_of = |part_id: &str| {
        let w = ctx.borrow();
        world::get_property_from_world(&w, part_id, "CollisionGroup")
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Default".into())
    };
    let g1 = group_of(id);
    let g2 = group_of(&other);
    let (rows, complete) = {
        let w = ctx.borrow();
        parse_collision_groups(&w, id)?
    };
    if !complete {
        let ps_id = {
            let w = ctx.borrow();
            w.services
                .get("PhysicsService")
                .filter(|pid| w.nodes.is_live(pid))
                .cloned()
        };
        if let Some(ps_id) = ps_id {
            let method = ctx
                .borrow()
                .methods
                .get(&("PhysicsService", "CollisionGroupsAreCollidable"))
                .cloned();
            if let Some(method) = method {
                let mut call_args = MultiValue::new();
                call_args.push_back(Value::String(lua.create_string(&g1)?));
                call_args.push_back(Value::String(lua.create_string(&g2)?));
                if let Ok(res) = method(lua, ctx, &ps_id, call_args) {
                    if let Some(Value::Boolean(collidable)) = res.front() {
                        return Ok(MultiValue::from_vec(vec![Value::Boolean(*collidable)]));
                    }
                }
            }
        }
        // Unknown groups behave like Default without the server's matrix.
        return Ok(MultiValue::from_vec(vec![Value::Boolean(true)]));
    }
    let default_row = rows.iter().find(|r| r.id == 0).unwrap();
    let r1 = rows.iter().find(|r| r.name == g1).unwrap_or(default_row);
    let r2 = rows.iter().find(|r| r.name == g2).unwrap_or(default_row);
    let collidable = (r1.mask & (1u32 << r2.id) != 0) && (r2.mask & (1u32 << r1.id) != 0);
    Ok(MultiValue::from_vec(vec![Value::Boolean(collidable)]))
}

fn make_joints(_: &Lua, _: &WorldRef, _: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    Ok(MultiValue::new())
}

pub(crate) fn install(ctx: &WorldRef) {
    for class in [
        "BasePart",
        "Part",
        "MeshPart",
        "WedgePart",
        "CornerWedgePart",
        "TrussPart",
        "UnionOperation",
        "Seat",
        "VehicleSeat",
        "SpawnLocation",
        "FlagStand",
        "Platform",
        "SkateboardPlatform",
    ] {
        world::register_method(ctx, class, "CanCollideWith", can_collide_with);
    }
    world::register_method(ctx, "BasePart", "BreakJoints", break_joints);
    world::register_method(ctx, "Model", "BreakJoints", break_joints);
    // Deprecated surface welding: Roblox (checked) runs MakeJoints without
    // error. Rove makes no surface joints, so it does nothing here.
    world::register_method(ctx, "BasePart", "MakeJoints", make_joints);
    world::register_method(ctx, "Model", "MakeJoints", make_joints);
    if ctx
        .borrow()
        .methods
        .contains_key(&("BasePart", "GetConnectedParts"))
    {
        return;
    }
    // A leaf subtree (GUI, effects, values... see `leaf_instance`) holds no part,
    // attachment, joint or script, so moving it or toggling its Enabled cannot change
    // the graph: the same rule received batches follow. Game scripts reparent and
    // toggle GUI constantly, and each of these used to force a full graph rebuild.
    world::register_keyed_setter(ctx, "Parent", |_, ctx, id, _, _| {
        invalidate_unless_leaf(ctx, id);
        Ok(false)
    });
    for key in ["Mode", "RelativeTo"] {
        world::register_keyed_setter(ctx, key, |lua, ctx, id, key, value| {
            let kind = {
                let w = ctx.borrow();
                let class = w.nodes.class_name(id).unwrap_or("");
                match (class, key) {
                    (
                        "VectorForce" | "Torque" | "LinearVelocity" | "AngularVelocity",
                        "RelativeTo",
                    ) => "ActuatorRelativeTo",
                    ("AlignPosition", "Mode") => "PositionAlignmentMode",
                    ("AlignOrientation", "Mode") => "OrientationAlignmentMode",
                    _ => return Ok(false),
                }
            };
            let Value::UserData(item) = &value else {
                return Err(err(format!("{key} requires Enum.{kind}")));
            };
            if !crate::rust_host::enums::enum_item_matches(item, kind)? {
                return Err(err(format!("{key} requires Enum.{kind}")));
            }
            invalidate_id(ctx, id);
            world::set_property(lua, ctx, id, key, values::to_json(lua, &value)?)?;
            Ok(true)
        });
    }
    world::register_method(
        ctx,
        "BasePart",
        "GetConnectedParts",
        |lua, ctx, id, args| query(lua, ctx, id, args, false),
    );
    world::register_method(ctx, "BasePart", "GetJoints", |lua, ctx, id, args| {
        query(lua, ctx, id, args, true)
    });
    // Touching parts come from the local solver's contact samples plus any
    // touching can-collide joints; an empty list is the honest fallback.
    world::register_method(ctx, "BasePart", "GetTouchingParts", |lua, ctx, id, _args| {
        if !world::is_a(ctx, id, "BasePart") {
            return Err(err("GetTouchingParts requires a BasePart"));
        }
        // Parts joined by a touching wrist/hinge are what the engine reports;
        // an empty list is the honest fallback without solver contacts.
        let table = lua.create_table()?;
        let mut index = 0;
        let mut seen = std::collections::HashSet::new();
        for (part, joint) in query(lua, ctx, id, MultiValue::new(), true)?
            .into_iter()
            .filter_map(|v| world::instance_id(&v).map(|j| (v, j)))
        {
            let _ = part;
            let other = {
                let w = ctx.borrow();
                if w.nodes.class_name(&joint) == Some("NoCollisionConstraint") {
                    None
                } else if let Some(n) = w.nodes.peek(&joint) {
                    n.properties
                        .get("Part1")
                        .or_else(|| n.properties.get("Part0"))
                        .and_then(|v| v.get("$ref"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                } else {
                    w.nodes
                        .projected(&joint)
                        .and_then(|p| {
                            p.property("Part1")
                                .ok()
                                .flatten()
                                .or_else(|| p.property("Part0").ok().flatten())
                        })
                        .and_then(|v| v.get("$ref").and_then(serde_json::Value::as_str).map(str::to_owned))
                }
            };
            if let Some(other) = other {
                if other != id && seen.insert(other.clone()) {
                    index += 1;
                    table.set(index, world::instance(lua, ctx, &other)?)?;
                }
            }
        }
        Ok(MultiValue::from_vec(vec![Value::Table(table)]))
    });
    world::register_method(ctx, "BasePart", "GetRootPart", |lua, ctx, id, args| {
        if !args.is_empty() || !world::is_a(ctx, id, "BasePart") {
            return Err(err("GetRootPart requires a BasePart and no arguments"));
        }
        let graph = Graph::build(ctx, Scope::Rigid)?;
        let root = graph.root(ctx, id)?;
        Ok(MultiValue::from_vec(vec![match root {
            Some(root) => world::instance(lua, ctx, &root)?,
            None => Value::Nil,
        }]))
    });
    for key in ["Active", "AssemblyRootPart"] {
        world::register_keyed_getter(ctx, key, |lua, ctx, id, key| {
            if !derived_property(ctx, id, key) {
                return Ok(None);
            }
            let graph = Graph::build(
                ctx,
                if key == "Active" {
                    Scope::All
                } else {
                    Scope::Rigid
                },
            )?;
            Ok(Some(world::value_from_json(
                lua,
                ctx,
                &observed_value(ctx, &graph, id, key)?,
            )?))
        });
        world::register_keyed_setter(ctx, key, |_, ctx, id, key, _| {
            if derived_property(ctx, id, key) {
                Err(err("joint derived property is read-only"))
            } else {
                Ok(false)
            }
        });
    }
    world::register_method(ctx, "Motor", "SetDesiredAngle", |lua, ctx, id, args| {
        if args.len() != 1 {
            return Err(err("SetDesiredAngle expects one number"));
        }
        let value = match args.front() {
            Some(Value::Integer(value)) => *value as f64,
            Some(Value::Number(value)) => *value,
            _ => return Err(err("SetDesiredAngle expects one number")),
        };
        if !value.is_finite() {
            return Err(err("SetDesiredAngle requires a finite number"));
        }
        world::set_property(lua, ctx, id, "DesiredAngle", json!(value))?;
        Ok(MultiValue::new())
    });
    for key in ["Part0", "Part1", "Attachment0", "Attachment1"] {
        world::register_keyed_setter(ctx, key, |lua, ctx, id, key, value| {
            if set_endpoint(lua, ctx, id, key, value)? {
                invalidate_id(ctx, id);
                Ok(true)
            } else {
                Ok(false)
            }
        });
    }
    for key in ["Anchored", "Enabled"] {
        world::register_keyed_setter(ctx, key, |_, ctx, id, _, _| {
            invalidate_unless_leaf(ctx, id);
            Ok(false)
        });
    }
}

/// `invalidate_id` unless `id` is a leaf subtree, whose changes cannot alter the graph.
pub(crate) fn invalidate_unless_leaf(ctx: &WorldRef, id: &str) {
    let leaf = leaf_instance(&ctx.borrow(), id);
    if !leaf {
        invalidate_id(ctx, id);
    }
}

#[cfg(test)]
mod graph_cache_tests {
    use super::*;
    use crate::rust_host::world::{self, World};

    fn empty_world() -> WorldRef {
        Rc::new(RefCell::new(
            World::from_snapshot(&json!({"version":1,"sequence":7,"nodes":[]}), None)
                .unwrap(),
        ))
    }

    fn actor_topology_world() -> World {
        World::from_snapshot(&json!({"version":1,"sequence":7,"services":{"Workspace":"workspace"},"nodes":[
            {"id":"game","class_name":"DataModel","name":"game"},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"},
            {"id":"a","class_name":"Part","name":"a","parent":"workspace","properties":{"Anchored":false}},
            {"id":"b","class_name":"Part","name":"b","parent":"workspace","properties":{"Anchored":false}},
            {"id":"c","class_name":"Part","name":"c","parent":"workspace","properties":{"Anchored":false}},
            {"id":"joint","class_name":"Weld","name":"joint","parent":"a","properties":{"Enabled":true,"Part0":{"$ref":"a"},"Part1":{"$ref":"b"}}}
        ]}), None).unwrap()
    }

    /// The per-build container memo answers exactly as walking each start on its own, in any
    /// order: through a Model chain, a JointsService, a destroyed ancestor, a missing parent
    /// (an error, never recorded) and a detached subtree.
    #[test]
    fn container_memo_matches_walking_each_start() {
        let world = World::from_snapshot(&json!({"version":1,"sequence":7,"services":{"Workspace":"workspace"},"nodes":[
            {"id":"game","class_name":"DataModel","name":"game"},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"},
            {"id":"joints","class_name":"JointsService","name":"JointsService","parent":"game"},
            {"id":"m1","class_name":"Model","name":"m1","parent":"workspace"},
            {"id":"m2","class_name":"Model","name":"m2","parent":"m1"},
            {"id":"p1","class_name":"Part","name":"p1","parent":"m2"},
            {"id":"p2","class_name":"Part","name":"p2","parent":"m1"},
            {"id":"w1","class_name":"Weld","name":"w1","parent":"joints"},
            {"id":"vp","class_name":"ViewportFrame","name":"vp","parent":"game"},
            {"id":"wm","class_name":"WorldModel","name":"wm","parent":"vp"},
            {"id":"p3","class_name":"Part","name":"p3","parent":"wm"},
            {"id":"loose","class_name":"Model","name":"loose","parent":null},
            {"id":"p4","class_name":"Part","name":"p4","parent":"loose"},
            {"id":"lost","class_name":"Part","name":"lost","parent":"nowhere"},
            {"id":"dead","class_name":"Model","name":"dead","parent":"workspace"},
            {"id":"p5","class_name":"Part","name":"p5","parent":"dead"}
        ]}), None).unwrap();
        let mut world = world;
        world.nodes.get_mut("dead").unwrap().destroyed = true;
        let ids = ["p1","p2","m2","w1","p3","p4","lost","p5","m1","workspace","game","joints","wm","dead","nowhere"];
        let expected = |start: &str, allow: bool| format!("{:?}", container_in(&world, start, allow).map_err(|e| e.to_string()));
        for order in [ids.to_vec(), ids.iter().rev().copied().collect::<Vec<_>>()] {
            let mut memo = Containers::default();
            for _round in 0..2 {
                for allow in [false, true] {
                    for id in &order {
                        let got = format!("{:?}", memo.of(&world, id, allow).map_err(|e| e.to_string()));
                        assert_eq!(got, expected(id, allow), "{id} allow_service={allow}");
                    }
                }
            }
        }
        assert_eq!(container_in(&world, "p1", false).unwrap().as_deref(), Some("workspace"));
        assert_eq!(container_in(&world, "w1", true).unwrap().as_deref(), Some("@JointsService"));
        assert_eq!(container_in(&world, "p5", false).unwrap(), None);
        assert!(container_in(&world, "lost", false).is_err());
    }

    /// Script writes follow the same leaf rule as received batches: moving or toggling a GUI
    /// or effect subtree keeps the cached graph, while moving a jointed part, toggling a
    /// joint, or moving a leaf that holds a part rebuilds it.
    #[test]
    fn local_leaf_parent_and_enabled_sets_keep_the_graph() {
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({"version":1,"sequence":7,"services":{"Workspace":"workspace"},"nodes":[
            {"id":"game","class_name":"DataModel","name":"game"},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"},
            {"id":"a","class_name":"Part","name":"a","parent":"workspace","properties":{"Anchored":false}},
            {"id":"b","class_name":"Part","name":"b","parent":"workspace","properties":{"Anchored":false}},
            {"id":"joint","class_name":"Weld","name":"joint","parent":"a","properties":{"Enabled":true,"Part0":{"$ref":"a"},"Part1":{"$ref":"b"}}},
            {"id":"gui","class_name":"BillboardGui","name":"gui","parent":"a","properties":{"Enabled":true}},
            {"id":"label","class_name":"TextLabel","name":"label","parent":"gui"},
            {"id":"fx","class_name":"ParticleEmitter","name":"fx","parent":"a","properties":{"Enabled":true}},
            {"id":"holder","class_name":"Sound","name":"holder","parent":"workspace"},
            {"id":"c","class_name":"Part","name":"c","parent":"holder","properties":{"Anchored":false}}
        ]}), None).unwrap()));
        let lua = mlua::Lua::new();
        world::install(&lua, &ctx).unwrap();
        install(&ctx);
        for id in ["workspace", "a", "b", "joint", "gui", "label", "fx", "holder"] {
            lua.globals().set(id, world::instance(&lua, &ctx, id).unwrap()).unwrap();
        }
        let first = Graph::build(&ctx, Scope::Rigid).unwrap();
        let set = |code: &str| {
            lua.load(code).exec().unwrap();
            Graph::build(&ctx, Scope::Rigid).unwrap()
        };
        for code in [
            "gui.Parent = b",
            "label.Parent = workspace",
            "gui.Enabled = false",
            "fx.Enabled = false",
            "fx.Parent = b",
        ] {
            assert!(Rc::ptr_eq(&first, &set(code)), "{code}");
        }
        let moved = set("holder.Parent = a");
        assert!(!Rc::ptr_eq(&first, &moved), "a leaf holding a part rebuilds");
        let toggled = set("joint.Enabled = false");
        assert!(!Rc::ptr_eq(&moved, &toggled));
        assert!(toggled.edges.iter().any(|e| e.id == "joint" && !e.active));
        let reparented = set("b.Parent = a");
        assert!(!Rc::ptr_eq(&toggled, &reparented));
    }

    /// Received batches that only touch childless leaf instances keep the cached graph; a
    /// leaf that holds a jointed part, or that orphans attach to, still rebuilds it.
    #[test]
    fn leaf_only_receipts_keep_the_graph_and_leaves_holding_parts_do_not() {
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({"version":1,"sequence":7,"services":{"Workspace":"workspace"},"nodes":[
            {"id":"game","class_name":"DataModel","name":"game"},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"},
            {"id":"a","class_name":"Part","name":"a","parent":"workspace","properties":{"Anchored":false}},
            {"id":"b","class_name":"Part","name":"b","parent":"workspace","properties":{"Anchored":false}},
            {"id":"joint","class_name":"Weld","name":"joint","parent":"a","properties":{"Enabled":true,"Part0":{"$ref":"a"},"Part1":{"$ref":"b"}}},
            {"id":"snd","class_name":"Sound","name":"snd","parent":"a"},
            {"id":"holder","class_name":"Sound","name":"holder","parent":"workspace"},
            {"id":"c","class_name":"Part","name":"c","parent":"holder","properties":{"Anchored":false}},
            {"id":"joint2","class_name":"Weld","name":"joint2","parent":"c","properties":{"Enabled":true,"Part0":{"$ref":"a"},"Part1":{"$ref":"c"}}}
        ]}), None).unwrap()));
        let mut sequence = 7;
        let mut receive = |actions: Json| {
            let mut actions = actions;
            for action in actions.as_array_mut().unwrap() {
                sequence += 1;
                action["sequence"] = json!(sequence);
            }
            ctx.borrow_mut()
                .apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":actions}), None)
                .unwrap();
            Graph::build(&ctx, Scope::Rigid).unwrap()
        };
        let first = Graph::build(&ctx, Scope::Rigid).unwrap();
        let active = |graph: &Graph, id: &str| graph.edges.iter().any(|e| e.id == id && e.active);
        assert!(active(&first, "joint") && active(&first, "joint2"));
        for actions in [
            json!([{"kind":"create","node":{"id":"fx","class_name":"ParticleEmitter","name":"fx","parent":"a"}}]),
            json!([{"kind":"set","id":"fx","fields":{"Enabled":false}}]),
            json!([{"kind":"set","id":"fx","fields":{"Parent":{"$ref":"b"}}}]),
            json!([{"kind":"remove","id":"snd"}]),
            json!([{"kind":"remove","id":"fx"}]),
        ] {
            let graph = receive(actions.clone());
            assert!(Rc::ptr_eq(&first, &graph), "{actions}");
        }
        // Removing a leaf that holds a jointed part detaches the part.
        let graph = receive(json!([{"kind":"remove","id":"holder"}]));
        assert!(!Rc::ptr_eq(&first, &graph));
        assert!(active(&graph, "joint") && !active(&graph, "joint2"));
        // A part that arrived before its (leaf) parent: the parent's creation attaches it.
        let before = receive(json!([{"kind":"create","node":{"id":"orphan","class_name":"Part","name":"orphan","parent":"later"}}]));
        let after = receive(json!([{"kind":"create","node":{"id":"later","class_name":"Sound","name":"later","parent":"workspace"}}]));
        assert!(!Rc::ptr_eq(&before, &after));
        // A GUI tree arriving in one batch keeps it.
        let gui = receive(json!([
            {"kind":"create","node":{"id":"sg","class_name":"ScreenGui","name":"sg","parent":"workspace"}},
            {"kind":"create","node":{"id":"fr","class_name":"Frame","name":"fr","parent":"sg"}},
            {"kind":"create","node":{"id":"lb","class_name":"TextLabel","name":"lb","parent":"fr"}},
            {"kind":"create","node":{"id":"fl","class_name":"UIFlexItem","name":"fl","parent":"lb"}}
        ]));
        assert!(Rc::ptr_eq(&after, &gui));
        // A leaf holding a part is not a leaf: moving it rebuilds.
        let parted = receive(json!([{"kind":"create","node":{"id":"in_gui","class_name":"Part","name":"in_gui","parent":"fr"}}]));
        let moved = receive(json!([{"kind":"set","id":"sg","fields":{"Parent":{"$ref":"game"}}}]));
        assert!(!Rc::ptr_eq(&parted, &moved));
        let after = moved;
        // Rewriting a joint field with the value it holds keeps the graph; a new value does not.
        let same = receive(json!([{"kind":"set","id":"joint","fields":{"Part1":{"$ref":"b"},"Enabled":true}}]));
        assert!(Rc::ptr_eq(&after, &same));
        let changed = receive(json!([{"kind":"set","id":"joint","fields":{"Enabled":false}}]));
        assert!(!Rc::ptr_eq(&after, &changed));
        // A part created in the same batch as a leaf is not a leaf-only batch.
        let created = receive(json!([
            {"kind":"create","node":{"id":"d","class_name":"Part","name":"d","parent":"workspace"}},
            {"kind":"create","node":{"id":"fx2","class_name":"Sound","name":"fx2","parent":"d"}}
        ]));
        assert!(!Rc::ptr_eq(&after, &created));
    }

    #[test]
    fn received_pose_sequence_changes_reuse_graph_but_topology_edits_rebuild() {
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({
            "version":1,"sequence":7,"nodes":[
                {"id":"part","class_name":"Part","name":"Part","parent":null,
                 "properties":{"CFrame":{"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}}
            ]
        }), None).unwrap()));
        GRAPH_BUILDS.with(|count| count.set(0));
        let first = Graph::build(&ctx, Scope::Rigid).unwrap();
        for _ in 0..1000 {
            let current = Graph::build(&ctx, Scope::Rigid).unwrap();
            assert!(Rc::ptr_eq(&first, &current));
        }
        GRAPH_BUILDS.with(|count| assert_eq!(count.get(), 1));

        // A received pose batch advances the cursor, but not topology.
        ctx.borrow_mut().apply_delta(
            &json!({"version":1,"delta":true,"sequence":8,"actions":[
                {"sequence":8,"kind":"set","id":"part","fields":{"CFrame":{"$cframe":{"position":[1,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}}
            ]}),
            None,
        ).unwrap();
        let after_receipt = Graph::build(&ctx, Scope::Rigid).unwrap();
        assert!(Rc::ptr_eq(&first, &after_receipt));
        invalidate_cache(&ctx);
        let after_local_edit = Graph::build(&ctx, Scope::Rigid).unwrap();
        assert!(!Rc::ptr_eq(&after_receipt, &after_local_edit));
    }

    #[test]
    fn cached_connectivity_tracks_local_topology_changes() {
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({
            "version":1,"sequence":7,"services":{"Workspace":"workspace"},"nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"}
            ]
        }), None).unwrap()));
        let lua = Lua::new();
        crate::rust_host::install_bindings(&lua, &ctx).unwrap();
        lua.load(r#"
            local a=Instance.new('Part',workspace)
            local b=Instance.new('Part',workspace)
            local c=Instance.new('Part',workspace)
            local joint=Instance.new('Weld',a)
            joint.Part0=a; joint.Part1=b
            assert(#a:GetConnectedParts()==2 and a:GetConnectedParts()[2]==b)
            joint.Part1=c
            assert(#b:GetConnectedParts()==1 and a:GetConnectedParts()[2]==c)
            joint.Enabled=false
            assert(#a:GetConnectedParts()==1)
            joint.Enabled=true
            assert(a:GetConnectedParts()[2]==c)
            c.Parent=nil
            assert(#a:GetConnectedParts()==1)
            c.Parent=workspace
            assert(a:GetConnectedParts()[2]==c)
            joint:Destroy()
            assert(#a:GetConnectedParts()==1)
            local replacement=Instance.new('Weld',a)
            replacement.Part0=a; replacement.Part1=b
            assert(a:GetConnectedParts()[2]==b)
            b:Destroy()
            assert(#a:GetConnectedParts()==1)
        "#).exec().unwrap();
    }

    #[test]
    fn actor_local_topology_journal_evicts_cache_at_same_sequence() {
        let root = empty_world();
        let actor = Rc::new(RefCell::new(root.borrow().fork_for_actor("cache-test")));
        let before = Graph::build(&actor, Scope::Rigid).unwrap();
        let lua = Lua::new();
        world::sync_actor_fork_with_lua(
            &lua,
            &actor,
            &root,
            &[json!({"kind":"set","id":"local","property":"Parent","value":null})],
        ).unwrap();
        let after = Graph::build(&actor, Scope::Rigid).unwrap();
        assert_eq!(actor.borrow().sequence, root.borrow().sequence);
        assert!(!Rc::ptr_eq(&before, &after));
    }

    #[test]
    fn empty_actor_journal_observes_root_endpoint_revision() {
        let root = Rc::new(RefCell::new(actor_topology_world()));
        let actor = Rc::new(RefCell::new(root.borrow().fork_for_actor("root-topology")));
        let before = Graph::build(&actor, Scope::Rigid).unwrap();
        assert_eq!(before.edges[0].b.as_deref(), Some("b"));
        root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":8,"actions":[
            {"sequence":8,"kind":"set","id":"joint","fields":{"Part1":{"$ref":"c"}}}
        ]}), None).unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        let after = Graph::build(&actor, Scope::Rigid).unwrap();
        assert!(!Rc::ptr_eq(&before, &after));
        assert_eq!(after.edges[0].b.as_deref(), Some("c"));
    }

    #[test]
    fn unrelated_root_pose_revision_keeps_actor_graph_cache() {
        let root = Rc::new(RefCell::new(actor_topology_world()));
        let actor = Rc::new(RefCell::new(root.borrow().fork_for_actor("root-pose")));
        let before = Graph::build(&actor, Scope::Rigid).unwrap();
        root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":8,"actions":[
            {"sequence":8,"kind":"set","id":"a","fields":{"CFrame":{"$cframe":{"position":[1,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}}
        ]}), None).unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        let after = Graph::build(&actor, Scope::Rigid).unwrap();
        assert!(Rc::ptr_eq(&before, &after));
    }

    #[test]
    fn newer_root_non_topology_write_dropping_actor_endpoint_override_rebuilds() {
        let root = Rc::new(RefCell::new(actor_topology_world()));
        let actor = Rc::new(RefCell::new(root.borrow().fork_for_actor("dropped-topology")));
        {
            let mut actor_world = actor.borrow_mut();
            let joint = actor_world.nodes.get_mut("joint").unwrap();
            joint.local_overrides.insert("Part1".into(), json!({"$ref":"c"}));
            joint.local_revision = 1;
            actor_world.joint_topology_revision += 1;
        }
        let before = Graph::build(&actor, Scope::Rigid).unwrap();
        assert_eq!(before.edges[0].b.as_deref(), Some("c"));

        // A newer ordinary root write causes sync to discard all older Actor
        // overlays on that node, including the connectivity-changing Part1.
        {
            let mut root_world = root.borrow_mut();
            let joint = root_world.nodes.get_mut("joint").unwrap();
            joint.local_revision = 2;
            joint.name = "renamed".into();
            joint.local_overrides.insert("Name".into(), json!("renamed"));
        }
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        let after = Graph::build(&actor, Scope::Rigid).unwrap();
        assert!(!Rc::ptr_eq(&before, &after));
        assert_eq!(after.edges[0].b.as_deref(), Some("b"));
    }

    #[test]
    fn projected_graph_build_and_ancestry_queries_keep_stubs_unmaterialized() {
        use crate::{
            engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView,
        };
        use rove_client_core::{schema::Schema, world::WorldStore};

        let snapshot = json!({
            "version": 1,
            "sequence": 1,
            "services": { "Workspace": "ws", "JointsService": "js" },
            "nodes": [
                { "id": "game", "class_name": "DataModel", "name": "game" },
                { "id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game" },
                { "id": "js", "class_name": "JointsService", "name": "JointsService", "parent": "game" },
                { "id": "model", "class_name": "Model", "name": "Rig", "parent": "ws" },
                { "id": "folder", "class_name": "Folder", "name": "Joints", "parent": "model" },
                { "id": "a", "class_name": "Part", "name": "A", "parent": "model", "properties": { "Anchored": false } },
                { "id": "b", "class_name": "Part", "name": "B", "parent": "model", "properties": { "Anchored": false } },
                { "id": "c", "class_name": "Part", "name": "C", "parent": "model", "properties": { "Anchored": false } },
                { "id": "att_folder", "class_name": "Folder", "name": "Atts", "parent": "a" },
                { "id": "att0", "class_name": "Attachment", "name": "Att0", "parent": "att_folder" },
                { "id": "att1", "class_name": "Attachment", "name": "Att1", "parent": "b" },
                { "id": "weld", "class_name": "WeldConstraint", "name": "Weld", "parent": "folder",
                  "properties": { "Part0": { "$ref": "a" }, "Part1": { "$ref": "b" }, "Enabled": true } },
                { "id": "svc_weld", "class_name": "Weld", "name": "SvcWeld", "parent": "js",
                  "properties": { "Part0": { "$ref": "b" }, "Part1": { "$ref": "c" }, "Enabled": true } },
                { "id": "spring", "class_name": "SpringConstraint", "name": "Spring", "parent": "folder",
                  "properties": { "Attachment0": { "$ref": "att0" }, "Attachment1": { "$ref": "att1" }, "Enabled": true } },
                { "id": "force", "class_name": "VectorForce", "name": "Force", "parent": "folder",
                  "properties": {
                      "Attachment0": { "$ref": "att0" },
                      "Enabled": true,
                      "RelativeTo": { "$enum": { "type": "ActuatorRelativeTo", "value": 2 } }
                  } }
            ]
        });
        let store = WorldStore::from_snapshot(&snapshot).unwrap();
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
        let projection = ProjectionContext::new(&schema, HashMap::new()).unwrap();
        let view = SharedWorldView::projected(store.view(), projection);
        let ctx = Rc::new(RefCell::new(
            World::from_snapshot(
                &json!({ "version": 1, "sequence": 1, "services": { "Workspace": "ws", "JointsService": "js" }, "nodes": [] }),
                Some(&view),
            )
            .unwrap(),
        ));
        let baseline = ctx.borrow().nodes.materialized_count();
        assert!(baseline <= 1);
        assert!(is_joint(&ctx, "weld"));
        assert!(is_joint(&ctx, "spring"));
        assert!(!is_joint(&ctx, "a"));
        assert_eq!(container(&ctx, "weld", false).unwrap(), Some("ws".into()));
        assert_eq!(
            container(&ctx, "svc_weld", true).unwrap(),
            Some("@JointsService".into())
        );

        let graph = Graph::build(&ctx, Scope::All).unwrap();
        assert!(graph.active("weld").unwrap());
        assert!(graph.active("svc_weld").unwrap());
        assert!(graph.active("spring").unwrap());
        assert!(graph.active("force").unwrap());
        assert_eq!(graph.connected("a", true).unwrap(), vec!["b", "c"]);
        assert_eq!(ctx.borrow().nodes.materialized_count(), baseline);
        for id in [
            "ws",
            "js",
            "model",
            "folder",
            "a",
            "b",
            "c",
            "att_folder",
            "att0",
            "att1",
            "weld",
            "svc_weld",
            "spring",
            "force",
        ] {
            assert!(
                ctx.borrow().nodes.peek(id).is_none(),
                "{id} should remain an unmaterialized ProjectedNode stub"
            );
        }

        // Preserve exact error strings for missing/invalid endpoints and ancestry.
        let bad = World::from_snapshot(
            &json!({
                "version": 1,
                "sequence": 1,
                "nodes": [
                    { "id": "ws", "class_name": "Workspace" },
                    { "id": "f", "class_name": "Folder", "parent": "ws" },
                    { "id": "p", "class_name": "Part", "parent": "missing_parent", "properties": { "Anchored": false } },
                    { "id": "att", "class_name": "Attachment", "parent": "missing_att_parent" },
                    { "id": "j_missing", "class_name": "WeldConstraint", "parent": "ws",
                      "properties": { "Part0": { "$ref": "no_such" }, "Part1": { "$ref": "p" }, "Enabled": true } },
                    { "id": "j_class", "class_name": "WeldConstraint", "parent": "ws",
                      "properties": { "Part0": { "$ref": "f" }, "Part1": { "$ref": "p" }, "Enabled": true } },
                    { "id": "j_anc", "class_name": "WeldConstraint", "parent": "missing_joint_parent",
                      "properties": { "Part0": { "$ref": "p" }, "Part1": { "$ref": "p" }, "Enabled": true } },
                    { "id": "c_att", "class_name": "SpringConstraint", "parent": "ws",
                      "properties": { "Attachment0": { "$ref": "att" }, "Attachment1": { "$ref": "att" }, "Enabled": true } }
                ]
            }),
            None,
        )
        .unwrap();
        let bad_graph = Graph::build_in_world(&bad, Scope::All).unwrap();
        assert!(bad_graph
            .active("j_missing")
            .unwrap_err()
            .to_string()
            .contains("joint endpoint is unresolved"));
        assert!(bad_graph
            .active("j_class")
            .unwrap_err()
            .to_string()
            .contains("joint endpoint has incorrect class"));
        assert!(bad_graph
            .active("j_anc")
            .unwrap_err()
            .to_string()
            .contains("joint ancestry is unresolved"));
        assert!(bad_graph
            .active("c_att")
            .unwrap_err()
            .to_string()
            .contains("attachment endpoint ancestor is unresolved"));
    }

    #[test]
    fn get_joints_break_joints_and_can_collide_with_honor_constraints_and_keep_stubs_lazy() {
        use crate::{
            engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView,
        };
        use rove_client_core::{schema::Schema, world::WorldStore};

        let mut nodes = vec![
            json!({ "id": "game", "class_name": "DataModel", "name": "game" }),
            json!({ "id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game",
                    "properties": { "CollisionGroups": "Default^0^1\\Ghost^1^2" } }),
            json!({ "id": "rig", "class_name": "Model", "name": "Rig", "parent": "ws" }),
            json!({ "id": "a", "class_name": "Part", "name": "A", "parent": "rig",
                    "properties": { "Anchored": false, "CanCollide": true } }),
            json!({ "id": "b", "class_name": "Part", "name": "B", "parent": "rig",
                    "properties": { "Anchored": false, "CanCollide": true } }),
            json!({ "id": "c", "class_name": "Part", "name": "C", "parent": "ws",
                    "properties": { "Anchored": false, "CanCollide": true, "CollisionGroup": "Ghost" } }),
            json!({ "id": "ncc", "class_name": "NoCollisionConstraint", "name": "NCC", "parent": "rig",
                    "properties": { "Part0": { "$ref": "a" }, "Part1": { "$ref": "b" }, "Enabled": true } }),
        ];
        for i in 0..200 {
            nodes.push(json!({
                "id": format!("bg_{i}"),
                "class_name": "Part",
                "name": "Background",
                "parent": "ws",
                "properties": { "Anchored": true, "CanCollide": true }
            }));
        }
        let store = WorldStore::from_snapshot(&json!({
            "version": 1,
            "sequence": 1,
            "services": { "Workspace": "ws" },
            "nodes": nodes,
        }))
        .unwrap();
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
        let projection = ProjectionContext::new(&schema, HashMap::new()).unwrap();
        let view = SharedWorldView::projected(store.view(), projection);
        let ctx = Rc::new(RefCell::new(
            World::from_snapshot(
                &json!({ "version": 1, "sequence": 1, "services": { "Workspace": "ws" }, "nodes": [] }),
                Some(&view),
            )
            .unwrap(),
        ));
        let lua = Lua::new();
        crate::rust_host::install_bindings(&lua, &ctx).unwrap();

        lua.load(
            r#"
            local a = workspace.Rig.A
            local b = workspace.Rig.B
            local c = workspace.C
            local ncc = workspace.Rig.NCC

            -- GetJoints includes NoCollisionConstraint without treating it as a rigid edge or touching part
            local aj = a:GetJoints()
            assert(#aj == 1 and aj[1] == ncc)
            assert(#a:GetConnectedParts() == 1)
            assert(#a:GetTouchingParts() == 0)

            -- CanCollideWith honors NoCollisionConstraint and CollisionGroups
            assert(a:CanCollideWith(b) == false)
            assert(b:CanCollideWith(a) == false)
            assert(a:CanCollideWith(c) == false) -- Default vs Ghost
            assert(c:CanCollideWith(c) == true)  -- Ghost vs Ghost (mask bit 1 = 2)

            ncc.Enabled = false
            assert(#a:GetJoints() == 0)
            assert(a:CanCollideWith(b) == true)
            ncc.Enabled = true
            assert(a:CanCollideWith(b) == false)

            -- Add Weld, WeldConstraint, Motor6D, and SpringConstraint, then test BasePart:BreakJoints & Model:BreakJoints
            local d = Instance.new("Part", workspace.Rig)
            local w1 = Instance.new("Weld", a)
            w1.Part0 = a; w1.Part1 = b
            local wc = Instance.new("WeldConstraint", workspace.Rig)
            wc.Part0 = b; wc.Part1 = d
            local att0 = Instance.new("Attachment", a)
            local att1 = Instance.new("Attachment", b)
            local spring = Instance.new("SpringConstraint", workspace.Rig)
            spring.Attachment0 = att0; spring.Attachment1 = att1

            assert(#a:GetJoints() == 3)
            assert(#a:GetConnectedParts(true) == 3)

            a:BreakJoints()
            assert(w1.Parent == nil)
            assert(wc.Parent == workspace.Rig) -- incident to b & d, not a
            assert(ncc.Parent == workspace.Rig and spring.Parent == workspace.Rig)
            assert(#a:GetConnectedParts(true) == 1)
            assert(#b:GetConnectedParts(true) == 2)

            workspace.Rig:BreakJoints()
            assert(wc.Parent == nil)
            assert(#b:GetConnectedParts(true) == 1)
            assert(ncc.Parent == workspace.Rig and spring.Parent == workspace.Rig)

            local dead = Instance.new("Part")
            dead:Destroy()
            assert(not pcall(function() a:CanCollideWith(dead) end))
            assert(not pcall(function() dead:CanCollideWith(a) end))
            "#,
        )
        .exec()
        .unwrap();

        for i in 0..200 {
            assert!(
                ctx.borrow().nodes.peek(&format!("bg_{i}")).is_none(),
                "bg_{i} should remain unmaterialized"
            );
        }
    }
}

#[cfg(test)]
mod incremental_tests {
    use super::*;
    use crate::rust_host::world::World;

    /// xorshift64*: deterministic, no dependency.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
            &items[self.below(items.len())]
        }
        fn chance(&mut self, percent: u64) -> bool {
            self.next() % 100 < percent
        }
    }

    /// The incremental graph must equal a fresh full build: the same live edges in the
    /// same order, the same incident lists (as edge ids) and the same id index.
    fn assert_same(incremental: &Graph, full: &Graph, context: &str) {
        let live = incremental.edges.iter().filter(|e| !e.id.is_empty()).collect::<Vec<_>>();
        assert_eq!(live.len(), full.edges.len(), "{context}: edge count");
        for (left, right) in live.iter().zip(full.edges.iter()) {
            assert_eq!(*left, right, "{context}");
        }
        for blank in incremental.edges.iter().filter(|e| e.id.is_empty()) {
            assert!(!blank.active && !blank.connected && blank.a.is_none() && blank.b.is_none());
        }
        let as_ids = |graph: &Graph| {
            graph
                .incident
                .iter()
                .map(|(part, slots)| {
                    (part.clone(), slots.iter().map(|slot| graph.edges[*slot].id.clone()).collect::<Vec<_>>())
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        assert_eq!(as_ids(incremental), as_ids(full), "{context}: incident");
        let index = |graph: &Graph| {
            graph
                .by_id
                .iter()
                .map(|(id, slot)| (id.clone(), graph.edges[*slot].clone()))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let left = index(incremental);
        let right = index(full);
        assert_eq!(left.keys().collect::<Vec<_>>(), right.keys().collect::<Vec<_>>(), "{context}: by_id");
        for (id, edge) in &left {
            assert_eq!(edge, &right[id], "{context}: by_id {id}");
        }
    }

    fn check(ctx: &WorldRef, context: &str) {
        for scope in [Scope::Rigid, Scope::All] {
            let incremental = Graph::build(ctx, scope).unwrap();
            let full = Graph::build_in_world(&ctx.borrow(), scope).unwrap();
            assert_same(&incremental, &full, context);
            // Connectivity answers follow (GetConnectedParts order included).
            for part in full.incident.keys() {
                assert_eq!(
                    incremental.connected(part, true).ok(),
                    full.connected(part, true).ok(),
                    "{context}: connected {part}"
                );
            }
        }
    }

    const JOINTS: &[&str] = &[
        "Weld", "Motor6D", "WeldConstraint", "Snap", "ManualWeld", "NoCollisionConstraint",
        "BallSocketConstraint", "RopeConstraint", "AlignPosition", "VectorForce",
    ];

    fn joint_node(rng: &mut Rng, id: &str, parents: &[String], parts: &[String], attachments: &[String]) -> Json {
        let class = *rng.pick(JOINTS);
        let mut properties = serde_json::Map::new();
        properties.insert("Enabled".into(), json!(!rng.chance(15)));
        let reference = |rng: &mut Rng, pool: &[String]| -> Json {
            match rng.below(10) {
                0 => Json::Null,
                1 => json!({"$ref": format!("ghost{}", rng.below(4))}),
                _ => json!({"$ref": rng.pick(pool)}),
            }
        };
        if part_endpoints(class) {
            properties.insert("Part0".into(), reference(rng, parts));
            properties.insert("Part1".into(), reference(rng, parts));
        } else {
            properties.insert("Attachment0".into(), reference(rng, attachments));
            properties.insert("Attachment1".into(), reference(rng, attachments));
        }
        if class == "AlignPosition" {
            let value = rng.below(2);
            let name = if value == 0 { "OneAttachment" } else { "TwoAttachment" };
            properties.insert("Mode".into(), json!({"$enum":{"type":"PositionAlignmentMode","name":name,"value":value}}));
        }
        if class == "VectorForce" {
            let value = rng.below(3);
            let name = ["Attachment0", "Attachment1", "World"][value];
            properties.insert("RelativeTo".into(), json!({"$enum":{"type":"ActuatorRelativeTo","name":name,"value":value}}));
        }
        json!({"id":id,"class_name":class,"name":id,"parent":rng.pick(parents),"properties":properties})
    }

    #[test]
    fn incremental_graph_matches_full_rebuild_through_received_batches() {
        for seed in 1..=12u64 {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed.wrapping_mul(0x1000_0000_01B3));
            let mut containers = vec!["workspace".to_owned(), "game".to_owned(), "js".to_owned()];
            let mut parts = Vec::new();
            let mut attachments = Vec::new();
            let mut joints = Vec::new();
            let mut nodes = vec![
                json!({"id":"game","class_name":"DataModel","name":"game"}),
                json!({"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"}),
                json!({"id":"js","class_name":"JointsService","name":"JointsService","parent":"game"}),
            ];
            for index in 0..4 {
                let id = format!("m{index}");
                nodes.push(json!({"id":id,"class_name":"Model","name":id,"parent":rng.pick(&containers)}));
                containers.push(id);
            }
            for index in 0..14 {
                let id = format!("p{index}");
                nodes.push(json!({"id":id,"class_name":"Part","name":id,"parent":rng.pick(&containers),"properties":{"Anchored":rng.chance(25)}}));
                parts.push(id);
            }
            for index in 0..6 {
                let id = format!("at{index}");
                nodes.push(json!({"id":id,"class_name":"Attachment","name":id,"parent":rng.pick(&parts)}));
                attachments.push(id);
            }
            let mut holders = containers.clone();
            holders.extend(parts.iter().cloned());
            for index in 0..18 {
                let id = format!("j{index}");
                nodes.push(joint_node(&mut rng, &id, &holders, &parts, &attachments));
                joints.push(id);
            }
            let ctx = Rc::new(RefCell::new(
                World::from_snapshot(&json!({"version":1,"sequence":1,"services":{"Workspace":"workspace"},"nodes":nodes}), None).unwrap(),
            ));
            check(&ctx, &format!("seed {seed} start"));
            let mut sequence = 1u64;
            let mut next_id = 0usize;
            FULL_GRAPH_BUILDS.with(|count| count.set(0));
            for round in 0..150 {
                let mut actions = Vec::new();
                for _ in 0..1 + rng.below(4) {
                    let mut everything = containers.clone();
                    everything.extend(parts.iter().cloned());
                    everything.extend(attachments.iter().cloned());
                    everything.extend(joints.iter().cloned());
                    let mut holders = containers.clone();
                    holders.extend(parts.iter().cloned());
                    holders.push(format!("ghost{}", rng.below(4)));
                    let action = match rng.below(11) {
                        0 => {
                            next_id += 1;
                            let id = format!("n{next_id}");
                            let node = joint_node(&mut rng, &id, &holders, &parts, &attachments);
                            joints.push(id);
                            json!({"kind":"create","node":node})
                        }
                        1 => {
                            // Sometimes a part arrives under a parent that arrives later.
                            let id = if rng.chance(20) { format!("ghost{}", rng.below(4)) } else { next_id += 1; format!("n{next_id}") };
                            let class = if rng.chance(70) { "Part" } else { "Model" };
                            let node = json!({"id":id,"class_name":class,"name":id,"parent":rng.pick(&holders),"properties":{"Anchored":rng.chance(25)}});
                            if class == "Part" { parts.push(id) } else { containers.push(id) }
                            json!({"kind":"create","node":node})
                        }
                        2 => {
                            next_id += 1;
                            let id = format!("n{next_id}");
                            attachments.push(id.clone());
                            json!({"kind":"create","node":{"id":id,"class_name":"Attachment","name":id,"parent":rng.pick(&parts)}})
                        }
                        3 | 4 => {
                            let target = rng.pick(&everything).clone();
                            if target == "game" { continue; }
                            let parent = if rng.chance(10) { Json::Null } else { json!({"$ref": rng.pick(&holders)}) };
                            json!({"kind":"set","id":target,"fields":{"Parent":parent}})
                        }
                        5 => json!({"kind":"set","id":rng.pick(&parts),"fields":{"Anchored":rng.chance(30)}}),
                        6 => json!({"kind":"set","id":rng.pick(&joints),"fields":{"Enabled":rng.chance(70)}}),
                        7 | 8 => {
                            let joint = rng.pick(&joints).clone();
                            let (key, pool) = match rng.below(4) {
                                0 => ("Part0", &parts),
                                1 => ("Part1", &parts),
                                2 => ("Attachment0", &attachments),
                                _ => ("Attachment1", &attachments),
                            };
                            let value = if rng.chance(10) { Json::Null } else { json!({"$ref": rng.pick(pool)}) };
                            json!({"kind":"set","id":joint,"fields":{key: value}})
                        }
                        9 => {
                            let target = rng.pick(&everything).clone();
                            if matches!(target.as_str(), "game" | "workspace") { continue; }
                            {
                                let kind = if rng.chance(50) { "remove" } else { "destroy" };
                                json!({"kind": kind, "id": target})
                            }
                        }
                        _ => {
                            // A pose write: no topology change.
                            json!({"kind":"set","id":rng.pick(&parts),"fields":{"CFrame":{"$cframe":{"position":[rng.below(9),0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}})
                        }
                    };
                    actions.push(action);
                }
                for action in &mut actions {
                    sequence += 1;
                    action["sequence"] = json!(sequence);
                }
                let applied = ctx
                    .borrow_mut()
                    .apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":actions}), None);
                if applied.is_err() {
                    continue;
                }
                check(&ctx, &format!("seed {seed} round {round} {}", Json::Array(actions)));
            }
            // Updates, not rebuilds: the graph was built in full at most a few times.
            FULL_GRAPH_BUILDS.with(|count| assert!(count.get() <= 8, "seed {seed}: {} full builds", count.get()));
        }
    }

    #[test]
    fn incremental_graph_matches_full_rebuild_through_script_edits() {
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({
            "version":1,"sequence":7,"services":{"Workspace":"workspace"},"nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"}
            ]
        }), None).unwrap()));
        let lua = Lua::new();
        crate::rust_host::install_bindings(&lua, &ctx).unwrap();
        lua.load(r#"
            parts, joints, holders = {}, {}, {workspace}
            for i = 1, 3 do local m = Instance.new('Model', workspace); table.insert(holders, m) end
            for i = 1, 10 do local p = Instance.new('Part', holders[(i % #holders) + 1]); p.Anchored = i % 4 == 0; table.insert(parts, p); table.insert(holders, p) end
        "#).exec().unwrap();
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        for round in 0..400 {
            let a = rng.below(10) + 1;
            let b = rng.below(10) + 1;
            let h = rng.below(14) + 1;
            let source = match rng.below(9) {
                0 => format!("local w = Instance.new(({{'Weld','Motor6D','WeldConstraint','NoCollisionConstraint'}})[{}]); w.Part0 = parts[{a}]; w.Part1 = parts[{b}]; w.Parent = holders[{h}] or workspace; table.insert(joints, w)", rng.below(4) + 1),
                1 => format!("local j = joints[{}]; if j then j.Part1 = parts[{b}] end", rng.below(40) + 1),
                2 => format!("local j = joints[{}]; if j then j.Enabled = not j.Enabled end", rng.below(40) + 1),
                3 => format!("parts[{a}].Anchored = not parts[{a}].Anchored"),
                4 => format!("if parts[{a}] ~= holders[{h}] and not (holders[{h}] and holders[{h}]:IsDescendantOf(parts[{a}])) then parts[{a}].Parent = holders[{h}] end"),
                5 => format!("parts[{a}].Parent = nil"),
                6 => format!("local j = joints[{}]; if j then j:Destroy() end", rng.below(40) + 1),
                7 => format!("local j = joints[{}]; if j then j.Parent = holders[{h}] or workspace end", rng.below(40) + 1),
                _ => format!("parts[{a}].Position = Vector3.new({b}, 0, 0)"),
            };
            if let Err(error) = lua.load(&source).exec() {
                // Setting a property of a destroyed instance and the like: fine to skip.
                let _ = error;
            }
            check(&ctx, &format!("round {round}: {source}"));
        }
    }
}
