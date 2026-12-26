//! Rust-owned world and Luau Instance handles.
//!
//! Server supplied state stays in the canonical projected world. Each `Node`
//! retains at most a projected per-record handle; only client-local writes are
//! copied into `local_overrides`.

use crate::engine_world_projection::ProjectedNode;
use crate::engine_world_view::SharedProjectedWorldView;
use hashbrown::{Equivalent, HashMap as RawHashMap};
use mlua::{
    AnyUserData, Lua, MetaMethod, MultiValue, ObjectLike, Thread, UserData,
    UserDataFields, UserDataMethods, Value,
};
use rove_client_core::property_storage::ColdBytes;
use rove_client_core::world::ReadOnlyField;
use super::arg_cast::{RBool, RObject, RString};
use serde_json::{json, Map as JsonMap, Value as Json};
// The member and hook tables are read on every property access and write:
// foldhash, not SipHash.
use foldhash::fast::RandomState;
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::{Rc, Weak},
};

#[path = "world_pose_batch.rs"]
mod world_pose_batch;
#[path = "world_queries.rs"]
mod world_queries;
#[path = "humanoid_status.rs"]
mod humanoid_status;
#[path = "live_collections.rs"]
pub(crate) mod live_collections;
#[cfg(test)]
#[path = "live_collection_tests.rs"]
mod live_collection_tests;
pub(crate) use world_pose_batch::{
    apply_model_pose, apply_pose_batch, apply_pose_command, pose_events, ModelMove, PoseWrite, EXPLICIT_PIVOT,
};
#[path = "world_frame_poses.rs"]
mod world_frame_poses;
pub(crate) use world_frame_poses::{
    apply_animated_transforms, apply_simulated_parts, expand_frame_poses, internal_frame, FramePose,
};
#[path = "world_model_scale.rs"]
mod world_model_scale;
pub(crate) use world_model_scale::{apply_scale_batch, commit_mesh, commit_mesh_from, MeshSource};
#[path = "world_nodes.rs"]
mod world_nodes;
#[path = "world_snapshot_meta.rs"]
pub mod world_snapshot_meta;
pub use world_snapshot_meta::SnapshotMeta;
pub use world_nodes::NodeMap;
pub(crate) use world_nodes::{child_index_events, HeaderMark, SyncCursor};
#[path = "world_data.rs"]
mod world_data;
pub use world_data::NodeData;
#[path = "world_globals.rs"]
mod world_globals;
pub(super) use world_globals::{preferred_game, SNAPSHOT_ROOT};

pub type WorldRef = Rc<RefCell<World>>;
type InstanceHandleWaiters = Rc<RefCell<InstanceHandleWaitState>>;
#[derive(Default)]
struct InstanceHandleWaitState {
    next_id: u64,
    pending: Vec<InstanceHandleWaiter>,
    /// Per world, where its last waiter scan left it (see `WaiterScanMark`).
    scans: Vec<WaiterScanMark>,
}
struct InstanceHandleWaiter {
    token: u64,
    id: String,
    child_name: Option<String>,
    world: Weak<RefCell<World>>,
    thread: Thread,
    started: Instant,
    timeout_seconds: Option<f64>,
    timer: Option<Thread>,
    /// Whether the five-second infinite-yield warning was already emitted.
    warned: bool,
    /// Looked at by the last scan of its world, which found no target and a
    /// live parent: its answer can only change once a header under its id
    /// changes (see `waiter_scan_changes`).
    checked: bool,
}

/// The state of one world's records when its waiters were last scanned. A
/// pending waiter's answer (its child, or the id it waits for) depends only on
/// the headers (name, parent, class, lifecycle) of the instances under its id
/// and of the id itself, so the next scan looks up only the waiters whose id
/// the header log shows touched since; every Name or Parent write scans, and
/// looking up hundreds of parked `WaitForChild` calls each time was half of
/// Jailbreak's startup run.
struct WaiterScanMark {
    world: Weak<RefCell<World>>,
    headers: HeaderMark,
    order_epoch: u64,
    order_len: usize,
}

/// Roblox warns once when `WaitForChild` without a timeout is still parked
/// after this long.
const INFINITE_YIELD_WARNING: std::time::Duration = std::time::Duration::from_secs(5);
pub type Method = fn(&Lua, &WorldRef, &str, MultiValue) -> mlua::Result<MultiValue>;
type MethodCallback = Rc<dyn Fn(&Lua, &WorldRef, &str, MultiValue) -> mlua::Result<MultiValue>>;
pub type Getter = fn(&Lua, &WorldRef, &str) -> mlua::Result<Option<Value>>;
pub type KeyedGetter = fn(&Lua, &WorldRef, &str, &str) -> mlua::Result<Option<Value>>;
pub type Setter = fn(&Lua, &WorldRef, &str, Value) -> mlua::Result<bool>;
pub type KeyedSetter = fn(&Lua, &WorldRef, &str, &str, Value) -> mlua::Result<bool>;

#[derive(Clone, Copy)]
pub(crate) struct KeyedGetterHook {
    pub(crate) ancestor: Option<&'static str>,
    pub(crate) getter: KeyedGetter,
}

// Registration accepts only static names. Keep them shared across worlds;
// the derived hash is the same pair of str hashes used by borrowed lookups.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct MethodKey(&'static str, &'static str);

impl<'a, 'b> Equivalent<MethodKey> for (&'a str, &'b str) {
    #[inline]
    fn equivalent(&self, key: &MethodKey) -> bool {
        self.0 == key.0 && self.1 == key.1
    }
}

#[derive(Clone)]
pub(crate) enum HookList<T: Copy> {
    One(T),
    Two([T; 2]),
    Many(Rc<[T]>),
}

impl<T: Copy> HookList<T> {
    fn push(&mut self, item: T) {
        *self = match *self {
            Self::One(first) => Self::Two([first, item]),
            Self::Two([first, second]) => Self::Many(Rc::from([first, second, item])),
            Self::Many(ref slice) => {
                let mut next = Vec::with_capacity(slice.len() + 1);
                next.extend_from_slice(slice);
                next.push(item);
                Self::Many(next.into())
            }
        };
    }

    #[inline]
    fn as_slice(&self) -> &[T] {
        match self {
            Self::One(item) => std::slice::from_ref(item),
            Self::Two(pair) => pair,
            Self::Many(slice) => slice,
        }
    }
}

#[derive(Clone)]
pub struct Node {
    pub id: String,
    pub class_name: String,
    pub name: String,
    pub parent: Option<String>,
    pub destroyed: bool,
    /// Destroy() locks Parent, unlike removal by replication. Fits in the
    /// node header's padding; its lifetime is exactly that of the instance.
    pub(super) parent_locked: bool,
    pub server_owned: bool,
    pub received_creation_complete: bool,
    pub attributes_known: bool,
    pub collection_tags_known: bool,
    pub(crate) projected: Option<ProjectedNode>,
    pub data: Option<Box<NodeData>>,
}

/// One shared map of admitted script code; entries are shared too, so a
/// change to one script never copies the others.
pub(crate) type ScriptCatalog = Arc<HashMap<String, Arc<CatalogEntry>>>;

// Keep only a weak reference: Stats must not force a full copy of the map
// on the next delta. Arc::make_mut detaches weak references even for an
// in-place update, so a changed catalog cannot hit the old measurement.
struct ScriptStorage(std::sync::Weak<HashMap<String, Arc<CatalogEntry>>>, usize);

pub(super) fn script_storage_bytes(lua: &mlua::Lua, catalog: &ScriptCatalog) -> usize {
    if let Some(cache) = lua.app_data_ref::<ScriptStorage>() {
        if cache.0.as_ptr() == Arc::as_ptr(catalog) {
            return cache.1;
        }
    }
    // Count the shared catalog once, not once per Actor. VM allocations
    // belong to LuaHeap. Never read cold pages or expand compressed frames.
    let slots = catalog.capacity() * std::mem::size_of::<(String, Arc<CatalogEntry>)>();
    let bytes = catalog.iter().fold(slots, |total, (key, entry)| {
        let payload = if entry.bytecode_is_paged() { 0 } else { entry.stored_bytecode_len() };
        total + key.capacity() + std::mem::size_of::<CatalogEntry>() + entry.meta.len() + payload
    });
    // A nested callback may already hold an app-data borrow. The cache
    // is optional; still return the measurement in that case.
    let _ = lua.try_set_app_data(ScriptStorage(Arc::downgrade(catalog), bytes));
    bytes
}

/// One admitted script: its metadata plus its bytecode, kept as bytes (half
/// the size of the hex text it arrives as) and, when that pays off,
/// zstd-compressed: a big game holds thousands of scripts for the whole
/// session but reads each one's bytecode only when it loads. `to_json`
/// rebuilds the exact admitted JSON entry.
pub(crate) struct CatalogEntry {
    /// The entry's other fields (hashes, provenance, plain source) as compact
    /// JSON text: a parsed object of a dozen short fields took ~1.5 KiB, and
    /// they are read only when the entry is handed out (`to_json`).
    meta: Box<str>,
    /// `meta` has a string `source` (see `has_code`).
    has_source: bool,
    bytecode: Option<StoredBytecode>,
}

/// Script bytecode at rest. The bytes (or the zstd frame) live in the
/// session's private backing file when property paging is on, like cold
/// property bytes: a script's bytecode is read once when it loads (and by
/// getscriptbytecode/decompile), so keeping thousands of them in memory for
/// the whole session bought nothing (~6 MB in Brookhaven).
enum StoredBytecode {
    Raw(ColdBytes),
    /// A zstd frame and the exact decompressed length.
    Zstd(ColdBytes, u32),
}

/// Bytecode smaller than this is kept as is: a zstd frame has fixed overhead.
const COMPRESS_MIN_BYTES: usize = 256;
/// Level 3 is zstd's default: about 2.5x on Luau bytecode at several hundred
/// MB/s, so admitting a big game's scripts costs milliseconds.
const COMPRESS_LEVEL: i32 = 3;

impl StoredBytecode {
    fn new(bytes: Vec<u8>) -> Self {
        if bytes.len() >= COMPRESS_MIN_BYTES && bytes.len() <= u32::MAX as usize {
            if let Ok(frame) = zstd::bulk::compress(&bytes, COMPRESS_LEVEL) {
                // Keep the compressed form only when it saves at least a quarter.
                if frame.len() <= bytes.len() / 4 * 3 {
                    return Self::Zstd(ColdBytes::new(frame), bytes.len() as u32);
                }
            }
        }
        Self::Raw(ColdBytes::new(bytes))
    }
    fn is_empty(&self) -> bool {
        match self {
            Self::Raw(bytes) => bytes.is_empty(),
            Self::Zstd(_, len) => *len == 0,
        }
    }
    fn bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        match self {
            Self::Raw(bytes) => bytes.read(),
            Self::Zstd(frame, len) => std::borrow::Cow::Owned(
                // A frame this process wrote cannot fail to round-trip.
                zstd::bulk::decompress(&frame.read(), *len as usize).expect("stored bytecode decompresses"),
            ),
        }
    }
    /// Bytes held at rest (in memory or in the backing file).
    fn stored_len(&self) -> usize {
        match self {
            Self::Raw(bytes) | Self::Zstd(bytes, _) => bytes.len(),
        }
    }
}

impl CatalogEntry {
    pub(crate) fn from_json(mut value: Json) -> Result<Self, String> {
        let bytecode = match value.as_object_mut().and_then(|o| o.remove("bytecode_hex")) {
            None => None,
            Some(Json::String(hex)) => {
                if hex.len() % 2 != 0 {
                    return Err("invalid script bytecode".into());
                }
                let mut out = Vec::with_capacity(hex.len() / 2);
                for pair in hex.as_bytes().chunks_exact(2) {
                    let digit = |c: u8| (c as char).to_digit(16).ok_or("invalid script bytecode encoding");
                    out.push((digit(pair[0])? * 16 + digit(pair[1])?) as u8);
                }
                Some(StoredBytecode::new(out))
            }
            Some(_) => return Err("invalid script bytecode".into()),
        };
        let has_source = value.get("source").and_then(Json::as_str).is_some();
        // Serializing a parsed Value and parsing it back gives the same Value
        // (keys sorted, numbers exact).
        let meta = serde_json::to_string(&value).map_err(|e| e.to_string())?.into_boxed_str();
        Ok(Self { meta, has_source, bytecode })
    }
    pub(crate) fn to_json(&self) -> Json {
        let mut value: Json = serde_json::from_str(&self.meta).expect("catalog metadata is JSON this entry wrote");
        if let (Some(stored), Some(object)) = (&self.bytecode, value.as_object_mut()) {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let bytes = stored.bytes();
            let mut text = String::with_capacity(bytes.len() * 2);
            for byte in bytes.iter() {
                text.push(HEX[(byte >> 4) as usize] as char);
                text.push(HEX[(byte & 15) as usize] as char);
            }
            object.insert("bytecode_hex".into(), Json::String(text));
        }
        value
    }
    /// Same rule as lifecycle's `has_script_code`, without rebuilding JSON.
    pub(crate) fn has_code(&self) -> bool {
        self.has_source
            || self.bytecode.as_ref().is_some_and(|b| !b.is_empty())
    }
    /// Bytes the bytecode occupies at rest (compressed when that was smaller).
    pub(crate) fn stored_bytecode_len(&self) -> usize {
        self.bytecode.as_ref().map_or(0, StoredBytecode::stored_len)
    }
    /// The bytecode is in the backing file, not in memory.
    pub(crate) fn bytecode_is_paged(&self) -> bool {
        self.bytecode.as_ref().is_some_and(|b| match b {
            StoredBytecode::Raw(bytes) | StoredBytecode::Zstd(bytes, _) => bytes.is_paged(),
        })
    }
}

/// No observer can see intermediate writes before an instance exists.
/// Keep one value per field, ordered by its most recent receipt for eviction.
#[derive(Clone, Default)]
struct PendingSets {
    by_id: HashMap<Arc<str>, HashMap<Arc<str>, PendingValue>>,
    order: std::collections::BTreeSet<(u64, Arc<str>, Arc<str>)>,
    bytes: usize,
}

#[derive(Clone)]
struct PendingValue {
    sequence: u64,
    value: Arc<Json>,
    cost: usize,
}

impl PendingSets {
    const LIMIT: usize = 8 * 1024 * 1024;

    fn remove(&mut self, id: &str) {
        if let Some((id, fields)) = self.by_id.remove_entry(id) {
            for (key, saved) in fields {
                self.order.remove(&(saved.sequence, id.clone(), key));
                self.bytes -= saved.cost;
            }
        }
    }

    fn replace_fields<V: std::borrow::Borrow<Json>>(&mut self, staged: HashMap<&str, HashMap<&str, (u64, V)>>) {
        // Credit every replaced field before charging any new one. Otherwise
        // hash iteration order could evict unrelated fields during a shrink.
        for (&id, fields) in &staged {
            let Some((owned, _)) = self.by_id.get_key_value(id) else { continue };
            let owned = owned.clone();
            let saved = self.by_id.get_mut(id).unwrap();
            for &key in fields.keys() {
                if let Some((key, old)) = saved.remove_entry(key) {
                    self.order.remove(&(old.sequence, owned.clone(), key));
                    self.bytes -= old.cost;
                }
            }
            if saved.is_empty() {
                self.by_id.remove(id);
            }
        }
        for (id, fields) in staged {
            for (key, (seq, value)) in fields {
                self.insert_new(id, key, seq, value.borrow());
            }
        }
    }

    fn insert_new(&mut self, id: &str, key: &str, sequence: u64, value: &Json) {
        // Estimate the retained tree, not its wire encoding: strings aren't
        // escaped in memory, and each array element occupies a whole Value.
        fn retained(value: &Json) -> usize {
            std::mem::size_of::<Json>() + match value {
                Json::String(s) => s.len(),
                Json::Array(items) => items.iter().map(retained).sum(),
                Json::Object(map) => map.iter().map(|(k, v)| k.len() + 64 + retained(v)).sum(),
                _ => 0,
            }
        }
        let cost = retained(value) + id.len() + key.len() + 192;
        if cost > Self::LIMIT { return; }
        let id = self.by_id.get_key_value(id).map(|(id, _)| id.clone()).unwrap_or_else(|| Arc::from(id));
        let key = Arc::<str>::from(key);
        self.order.insert((sequence, id.clone(), key.clone()));
        self.by_id.entry(id).or_default().insert(key, PendingValue {
            sequence, value: Arc::new(value.clone()), cost,
        });
        self.bytes += cost;
        while self.order.len() > 20_000 || self.bytes > Self::LIMIT {
            self.evict_oldest();
        }
    }

    fn evict_oldest(&mut self) {
        let (_, id, key) = self.order.pop_first().unwrap();
        let fields = self.by_id.get_mut(&id).unwrap();
        self.bytes -= fields.remove(&key).unwrap().cost;
        if fields.is_empty() {
            self.by_id.remove(&id);
        }
    }
}

#[derive(Default)]
pub(super) struct EarlyFields {
    pub parents: HashMap<usize, String>,
    pub players: HashMap<usize, JsonMap<String, Json>>,
    pub humanoids: HashMap<usize, JsonMap<String, Json>>,
}

/// Only the latest write to each lifecycle field can affect creation events.
/// Borrow the values until creation, including explicitly supplied nil.
#[derive(Default)]
pub(super) struct EarlyPlanner<'a> {
    pending: HashMap<&'a str, [Option<&'a Json>; 13]>,
    consumed: std::collections::HashSet<String>,
}

impl<'a> EarlyPlanner<'a> {
    pub(super) fn observe(&mut self, world: &World, i: usize, row: &'a Json,
        live: impl Fn(&str) -> bool, result: &mut EarlyFields) {
        const FIELDS: [&str; 13] = ["Parent", "Character", "InternalCharacterAppearanceLoaded", "AppearanceDidLoad",
            "Health", "Health_XML", "MaxHealth", "HumanoidStateType", "EvaluateStateMachine", "BreakJointsOnDeath",
            "UsesAvatarCollider", "BodyPartsCollidableOnDeath", "RigType"];
        let Self { pending, consumed } = self;
        match row["kind"].as_str() {
            Some("set" | "set_property") => {
                let Some(id) = row["id"].as_str() else { return };
                let fields = row["fields"].as_object().into_iter().flatten()
                    .map(|(key, value)| (key.as_str(), value));
                let single = row["property"].as_str().or_else(|| row["key"].as_str())
                    .map(|key| (key, &row["value"]));
                for (key, value) in fields.chain(single) {
                    let Some(slot) = FIELDS.iter().position(|&name| name == key) else { continue };
                    if live(id) { break; }
                    pending.entry(id).or_default()[slot] = Some(value);
                }
            }
            Some("remove" | "destroy") => {
                for id in row["id"].as_str().into_iter()
                    .chain(row["ids"].as_array().into_iter().flatten().filter_map(Json::as_str))
                {
                    pending.remove(id);
                    consumed.insert(id.to_owned());
                }
            }
            Some("create") => {
                let node = &row["node"];
                let Some(id) = node["id"].as_str() else { return };
                if live(id) { return; }
                let current = pending.remove(id);
                let prior = world.pending_sets.by_id.get(id).filter(|_| !consumed.contains(id));
                if prior.is_some() { consumed.insert(id.to_owned()); }
                if prior.is_none() && current.is_none() { return; }
                let lookup = |slot: usize| {
                    current.as_ref().and_then(|values| values[slot])
                        .or_else(|| Some(prior?.get(FIELDS[slot])?.value.as_ref()))
                };
                if node.get("parent").is_none() {
                    if let Some(parent) = lookup(0).and_then(ref_id) {
                        result.parents.insert(i, parent);
                    }
                }
                let (slots, output) = match node["class_name"].as_str() {
                    Some("Player") => (1..4, &mut result.players),
                    Some("Humanoid") => (4..FIELDS.len(), &mut result.humanoids),
                    _ => return,
                };
                for slot in slots {
                    let key = FIELDS[slot];
                    if node["properties"].get(key).is_none() {
                        if let Some(value) = lookup(slot) {
                            output.entry(i).or_default().insert(key.into(), value.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
fn early_fields(ctx: &WorldRef, actions: &[Json], previous: u64) -> EarlyFields {
    let mut result = EarlyFields::default();
    let mut planner = EarlyPlanner::default();
    let world = ctx.borrow();
    let mut created = std::collections::HashSet::new();
    for (i, row) in actions.iter().enumerate() {
        if row["sequence"].as_u64().unwrap_or(0) <= previous { continue; }
        planner.observe(&world, i, row, |id| created.contains(id) || world.nodes.is_live(id), &mut result);
        if let Some(id) = row["node"]["id"].as_str() { created.insert(id); }
    }
    result
}

#[derive(Clone, Default)]
pub(super) struct FrameClock {
    pub number: std::cell::Cell<i64>,
    pub seconds: std::cell::Cell<f64>,
    pub startup_time: std::cell::Cell<f64>,
}

pub struct World {
    pub nodes: NodeMap,
    /// Live reception tolerates updates for nodes skipped on the wire.
    pub tolerate_unknown_sets: bool,
    /// Sets that arrived before their node; replayed once it exists.
    pending_sets: PendingSets,
    // Snapshot-only Actor sync has no journal from which to recover the
    // physics mask. Keep it sparse so projected records can remain stubs.
    pub(super) received_motion_masks: HashMap<Arc<str>, u8>,
    // Tag lists replace one another as a unit, independently of property names.
    pending_tags: PendingSets,
    pending_attributes: PendingSets,
    pending_attribute_maps: PendingSets,
    pub services: HashMap<String, String>,
    /// Snapshot metadata; large catalogs are shared with Actor forks.
    pub snapshot: SnapshotMeta,
    pub(super) loading_screen: super::services::LoadingScreen,
    /// False while the topbar hides its chat icon (the Chat CoreGui is off).
    pub(super) topbar_chat_icon: bool,
    /// `CoreGui.RobloxPromptGui` as made at start-up (see `core_gui_objects`): the layer
    /// the client shows its "Disconnected" dialog in. Its overlay covers the whole screen
    /// and takes no input, and Rove never shows a dialog there, so the display (drawing,
    /// what a tap hits) leaves this layer out.
    pub(super) engine_dialog_layer: Option<String>,
    pub(super) debris: super::services::Debris,
    pub(crate) camera_state: super::camera::CameraState,
    pub(crate) scale_state: super::movement::ScaleState,
    pub(crate) material_history: super::material_history::MaterialHistory,
    pub(crate) assembly_history: super::assembly_history::AssemblyHistory,
    pub(crate) curve_state: super::curves::CurveState,
    pub(super) assets: super::editable::Assets,
    // Per-VM capture history owns the frames. Projection stores only weak
    // registry keys and timestamps, never a second copy of the image.
    pub(super) recorded_frames: HashMap<String, Vec<(f64, String)>>,
    pub(super) visuals: super::visual_effects::Preview,
    pub(super) scrolling: super::gui::momentum::State,
    /// What GUI objects keep from earlier layouts (see `gui_layout_memory`).
    pub(super) gui_memory: super::gui::layout_memory::State,
    pub(super) pointer: super::gui::interaction::Pointer,
    pub(super) fingers: super::playback::finger_controls::State,
    pub(super) animated_frames: HashMap<String, String>,
    pub(super) motion_actions: HashMap<String, i64>,
    pub(super) rocket_arrivals: std::collections::HashSet<String>,
    pub(super) pointer_impulses: HashMap<String, (i64,bool)>,
    pub(super) pressed_triggers: std::collections::HashSet<String>,
    /// Per-world only. An Actor fork can have a different receipt order.
    pub(super) preview_parts: RefCell<Option<Box<super::gui::PartOrder>>>,
    /// StyleRule values, rule lists and the styles applied to GuiObjects.
    pub(crate) styling: super::styling::StyleStore,
    pub sequence: u64,
    /// Root frame admission drives this clock, not receipt order or Actor slices.
    pub(super) frame_clock: Rc<FrameClock>,
    /// Advances only when joint connectivity inputs change. Pose receipts can
    /// advance `sequence` many times without invalidating the rigid graph.
    pub(crate) joint_topology_revision: u64,
    /// What changed since each cached joint graph was built (see `joint_graph`).
    pub(crate) joint_dirty: super::joint_graph::JointDirtyLog,
    /// Set by `apply_delta` before applying: the batch removes something that is not a
    /// childless leaf, so the joint graph changes.
    pub(crate) received_removal_topology: bool,
    /// Set by `apply_delta` before applying: the batch removes something that can change
    /// which scripts run (see `removal_changes_runnable`).
    pub(crate) received_removal_runnable: bool,
    /// Filled by `apply_delta`: every instance a received removal took out,
    /// with the parent it had, as `(action sequence, id, parent, is a root)`.
    /// `apply_delta_with_lua` hands them to `removal_view` for that action's
    /// handlers; any other caller's are dropped by the next receipt.
    pub(crate) received_removal_parents: Vec<(u64, String, String, bool)>,
    /// Changes only when Actor runnable-source admission inputs change.
    pub(crate) actor_runnable_revision: u64,
    /// Root topology revision last merged into this Actor fork.
    actor_last_root_topology_revision: Option<u64>,
    pub(crate) script_catalog_generation: Arc<()>,
    /// Admitted script code by network id. Shared (not copied) with VM and
    /// Actor forks; replaced copy-on-write when scripts change.
    pub(crate) script_catalog: ScriptCatalog,
    /// Script copies made by Instance:Clone(), to the script they copy, so
    /// a copy finds its code wherever it runs: an Actor VM, and the check
    /// that decides whether an Actor has anything to run (PS99 clones its
    /// pet Actors from a template and enables their LocalScript).
    pub(crate) clone_origins: Arc<HashMap<String, String>>,
    /// The admitted code each of those copies was made with. Clone() copies a
    /// script's code on Roblox, so a copy keeps it after the script it copies
    /// is destroyed: Steal An Egg's server sends its late controllers through
    /// PlayerGui, its client copies them into ReplicatedStorage and the server
    /// then destroys the ones it sent. Shared with VM and Actor forks like the
    /// catalog; an entry goes when its copy is forgotten.
    pub(crate) clone_code: ScriptCatalog,
    /// Last `Player.Character` fallback lookup by name. Hierarchy events in one delta read
    /// Character thousands of times; this keeps that from being a world scan
    /// each time.
    character_lookup: std::cell::RefCell<CharacterLookups>,
    /// Broad-phase data for raycasts, refreshed from the node change log.
    pub(crate) ray_cache: std::cell::RefCell<super::geometry::RayCache>,
    /// MaterialVariant receipt positions for material captures.
    pub(crate) variant_order: std::cell::RefCell<super::material_history::VariantOrder>,
    /// Actor forks: (root node epoch, root order length, own node epoch, own
    /// order length) right after the last node merge. When neither side has
    /// changed, the merge would rebuild an identical map, so it is skipped.
    actor_sync_stamp: Option<(u64, usize, u64, usize)>,
    /// Actor forks: where the last refresh from root left both sides.
    actor_sync: Option<Box<ActorSyncState>>,
    /// Bumped by `note_snapshot_write` whenever `snapshot` metadata is written
    /// after construction (see `finish_actor_sync`).
    pub(crate) snapshot_revision: u64,
    /// Actor forks: root's joint log position at the last refresh.
    actor_root_joint_cursor: Option<(u64, u64)>,
    lightweight_assets: bool,
    pub effects: JsonMap<String, Json>,
    pub(super) remote_bytes: super::remotes::QueueBytes,
    /// Present only for a root frame with no observer of its mutation reply.
    frame_poses: Option<world_frame_poses::Journal>,
    pub focused_textbox: Option<String>,
    pub focused_text: String,
    pub focused_text_revision: u64,
    pub focused_editor_revision: u64,
    pub focused_cursor: i32,
    pub focused_anchor: i32,
    pub(crate) methods: RawHashMap<MethodKey, MethodCallback, RandomState>,
    pub(crate) method_names: hashbrown::HashSet<&'static str, RandomState>,
    pub(crate) getters: RawHashMap<Box<str>, HookList<Getter>, RandomState>,
    pub(crate) keyed_getters: RawHashMap<Box<str>, HookList<KeyedGetterHook>, RandomState>,
    /// Counts registrations of methods and getters: what a member name means
    /// for a class is remembered until this changes.
    pub(crate) member_generation: u64,
    pub(crate) setters: RawHashMap<Box<str>, HookList<Setter>, RandomState>,
    pub(crate) keyed_setters: RawHashMap<Box<str>, HookList<KeyedSetter>, RandomState>,
    local_namespace: String,
    next_local_id: u64,
    node_order: Vec<Arc<str>>,
    /// Bumped whenever `node_order` is replaced rather than appended to.
    pub(crate) order_epoch: u64,
    /// First position of each id in `node_order`, built on first use and
    /// extended as the order grows (see `last_ordered_id_in`).
    order_positions: std::cell::RefCell<OrderPositions>,
    /// Unique per World value (forks get their own), for caches keyed by world.
    pub(crate) uid: u64,
    local_revision: u64,
}

/// Return the Roblox-style hierarchy path for an Instance. Descendants omit
/// the DataModel root (for example, `Workspace.Part`); asking for the
/// DataModel itself still returns its own name. Unparented instances use only
/// their own name, matching Instance:GetFullName().
pub(super) fn instance_full_name(world: &World, instance_id: &str) -> mlua::Result<String> {
    let mut names: Vec<std::borrow::Cow<'_, str>> = Vec::with_capacity(8);
    let mut path = ParentPath::new(world, instance_id);
    while let Some(id) = path.current {
        let Some(entry) = world.nodes.entry(id) else {
            break;
        };
        let class_name = entry.class_name();
        // game is the container, not part of a descendant's full name.
        if class_name == "DataModel" && id != instance_id {
            break;
        }
        names.push(entry.header_name());
        if class_name == "DataModel" {
            break;
        }
        path.follow(entry.parent_ref());
        if path.cycle {
            return Err(mlua::Error::RuntimeError(
                "parent cycle detected".into(),
            ));
        }
    }

    if names.is_empty() {
        return Ok(String::new());
    }
    if names.len() == 1 {
        return Ok(names.pop().unwrap().into_owned());
    }
    let total_len: usize = names.iter().map(|s| s.len()).sum::<usize>() + (names.len() - 1);
    let mut out = String::with_capacity(total_len);
    for (idx, part) in names.iter().rev().enumerate() {
        if idx > 0 {
            out.push('.');
        }
        out.push_str(part);
    }
    Ok(out)
}

impl World {
    /// Advances with every local change (property, attribute, tag, parent).
    pub(crate) fn local_revision_stamp(&self) -> u64 {
        self.local_revision
    }

    pub(crate) fn order_len(&self) -> usize {
        self.node_order.len()
    }
    /// Children of `id` in order, through the node map's child index (no world scan).
    /// For a received action that `action_affects_actor_runnable` accepts, whether it can
    /// change which scripts may run (applied, so the world holds its result). Removals
    /// always can. Otherwise the instance must be a script or an Actor, or the action must
    /// place an instance that has children (a subtree, or orphans that arrived before it).
    /// Enabled toggles on effects and reparented leaves no longer count, which in a busy
    /// game was nearly every batch.
    /// Whether a received action can change the joint graph: creating, removing or moving
    /// (or editing joint fields of) anything but a childless leaf instance.
    fn action_changes_joint_topology(&self, action: &Json) -> bool {
        use super::joint_graph::{leaf_class, leaf_instance};
        match action["kind"].as_str() {
            Some("create") => {
                let leaf = action
                    .get("node").and_then(|v| v.get("class_name"))
                    .and_then(Json::as_str)
                    .is_some_and(leaf_class);
                // Orphans received earlier, or children created in this batch, may hang
                // under it: the whole subtree must be leaves.
                !(leaf
                    && action
                        .get("node").and_then(|v| v.get("id"))
                        .and_then(Json::as_str)
                        .is_some_and(|id| leaf_instance(self, id)))
            }
            // Decided before applying (`received_removal_topology`): applying detaches the
            // removed subtree, so a leaf holding a part would look childless afterwards.
            Some("remove" | "destroy") => {
                let mut removed = action["id"]
                    .as_str()
                    .into_iter()
                    .chain(action["ids"].as_array().into_iter().flatten().filter_map(Json::as_str))
                    .peekable();
                removed.peek().is_none() || removed.any(|id| !leaf_instance(self, id))
            }
            Some("set" | "set_property") => {
                // A set on an instance this client doesn't have changes nothing.
                action_topology_fields(action)
                    && !action["id"].as_str().is_some_and(|id| {
                        self.nodes.class_name(id).is_none() || leaf_instance(self, id)
                    })
            }
            _ => false,
        }
    }

    /// Whether a received removal can change which scripts run, judged on the world before
    /// the batch: the instance is a script or an Actor, holds anything, or is unknown.
    fn removal_changes_runnable(&self, action: &Json) -> bool {
        let mut removed = action["id"]
            .as_str()
            .into_iter()
            .chain(action["ids"].as_array().into_iter().flatten().filter_map(Json::as_str))
            .peekable();
        removed.peek().is_none()
            || removed.any(|id| match self.nodes.class_name(id) {
                None => true,
                Some(class) => {
                    matches!(class, "LocalScript" | "Script" | "Actor")
                        || !self.children_of(id).is_empty()
                }
            })
    }

    /// The effective values of the joint fields a received set writes (Parent from the
    /// header), or None when the instance or one of the values is unavailable.
    fn topology_field_values(&self, action: &Json) -> Option<Vec<Json>> {
        let id = action["id"].as_str()?;
        self.nodes.class_name(id)?;
        let mut keys: Vec<&str> = action["fields"]
            .as_object()
            .map(|fields| fields.keys().map(String::as_str).collect())
            .unwrap_or_default();
        keys.extend(action["property"].as_str().or_else(|| action["key"].as_str()));
        keys.into_iter()
            .filter(|key| joint_topology_property(key))
            .map(|key| {
                if key == "Parent" {
                    Some(json!(self.nodes.parent(id).flatten()))
                } else {
                    let key = match key {
                        "Part0Internal" => "Part0",
                        "Part1Internal" => "Part1",
                        _ => key,
                    };
                    super::joint_graph::property_in_world(self, id, key).ok()
                }
            })
            .collect()
    }

    fn received_action_changes_runnable(&self, action: &Json) -> bool {
        let kind = action["kind"].as_str();
        if matches!(kind, Some("remove" | "destroy")) {
            // Decided before applying (`received_removal_runnable`).
            return self.received_removal_runnable;
        }
        let Some(id) = action["id"]
            .as_str()
            .or_else(|| action.get("node").and_then(|v| v.get("id")).and_then(Json::as_str))
        else {
            return true;
        };
        let Some(class) = self
            .nodes
            .class_name(id)
            .or_else(|| action.get("node").and_then(|v| v.get("class_name")).and_then(Json::as_str))
        else {
            return true;
        };
        if matches!(class, "LocalScript" | "Script" | "Actor") {
            return true;
        }
        let places = kind == Some("create")
            || action["fields"].get("Parent").is_some()
            || action["property"].as_str().or_else(|| action["key"].as_str()) == Some("Parent");
        places && !self.children_of(id).is_empty()
    }
    pub(crate) fn children_of(&self, id: &str) -> Vec<String> {
        self.nodes.children(id, &self.node_order)
    }
    /// `children_of` through the child index, building it when the world has
    /// none (see `NodeMap::children_indexed`).
    pub(crate) fn children_indexed(&self, id: &str) -> Vec<String> {
        self.nodes.children_indexed(id, &self.node_order)
    }
    /// How many live children `id` has, through the child index.
    pub(crate) fn child_count(&self, id: &str) -> usize {
        self.nodes.child_count_indexed(id, &self.node_order)
    }
    /// The first child of `parent` named `name`, as FindFirstChild finds it.
    pub(crate) fn first_child_named(&self, parent: &str, name: &str) -> Option<String> {
        self.nodes.child_named(parent, name, &self.node_order)
    }
    pub(crate) fn first_child_of_class(&self, parent: &str, class: &str) -> Option<String> {
        self.nodes.first_matching_child(parent, &self.node_order, |entry| entry.class_name() == class)
    }
    /// The first child of `parent`, in child order, that `matches` accepts.
    pub(crate) fn first_child_where(
        &self,
        parent: &str,
        matches: impl Fn(&world_nodes::NodeEntry) -> bool,
    ) -> Option<String> {
        self.nodes.first_matching_child(parent, &self.node_order, matches)
    }
    pub(crate) fn has_live_children(&self, parent: &str) -> bool {
        self.nodes.first_matching_child(parent, &self.node_order, |_| true).is_some()
    }
    pub(crate) fn has_part_descendant(&self, id: &str) -> bool {
        self.first_descendant(id, world_nodes::DescendantQuery::IsA, "BasePart").is_some()
    }
    /// The BaseParts in the world root `root`: its live descendants, less
    /// what another WorldModel or Workspace below it holds. `None` when the
    /// child index cannot say.
    pub(crate) fn parts_in_world_root(&self, root: &str) -> Option<usize> {
        if !self.nodes.is_live(root) {
            return Some(0);
        }
        // Siblings share a few classes: one table lookup for each class, not
        // for each instance.
        let known = RefCell::new(HashMap::<Box<str>, bool, foldhash::fast::RandomState>::default());
        self.nodes.count_descendants(
            root,
            &self.node_order,
            |entry| matches!(entry.class_name(), "WorldModel" | "Workspace"),
            |entry| {
                let class = entry.class_name();
                if let Some(&part) = known.borrow().get(class) {
                    return part;
                }
                let part = crate::engine_classes::static_class_is_a(class, "BasePart");
                known.borrow_mut().insert(class.into(), part);
                part
            },
        )
    }
    /// Whether `id` holds a BasePart, looking at no more than `limit`
    /// descendants; `None` when that is not known.
    pub(crate) fn holds_part_within(&self, id: &str, limit: &mut usize) -> Option<bool> {
        self.nodes.any_descendant(id, &self.node_order, limit, |entry| {
            crate::engine_classes::static_class_is_a(entry.class_name(), "BasePart")
        })
    }

    fn first_descendant(&self, root: &str, kind: world_nodes::DescendantQuery, query: &str) -> Option<String> {
        self.nodes.cached_descendant(root, kind, query, (self.order_epoch, self.node_order.len()), || {
            let matches = |entry: &world_nodes::NodeEntry| match kind {
                world_nodes::DescendantQuery::Name => entry.name_matches(query),
                world_nodes::DescendantQuery::IsA => class_is_a(entry.class_name(), query),
            };
            self.nodes.first_descendant(root, &self.node_order, &matches).unwrap_or_else(|| {
                world_descendants(self, root).into_iter()
                    .find(|id| self.nodes.entry(id).is_some_and(&matches))
            })
        })
    }
    pub(crate) fn header_order_from(&self, start: usize) -> impl Iterator<Item = &str> {
        self.node_order[start.min(self.node_order.len())..].iter().map(AsRef::as_ref)
    }
    pub(crate) fn header_order_shared_from(&self, start: usize) -> impl Iterator<Item = &Arc<str>> {
        self.node_order[start.min(self.node_order.len())..].iter()
    }
    pub(crate) fn header_order(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.node_order.iter().map(AsRef::as_ref)
    }
    /// Live children of `parent` in receipt order (`NodeMap::children` over
    /// this world's order, so repeated calls use the shared child index).
    pub(crate) fn live_children(&self, parent: &str) -> Vec<String> {
        self.nodes.children(parent, &self.node_order)
    }
    /// Forget destroyed instances nothing can reach any more (the caller
    /// checks that no Luau handle to them is alive), as Roblox frees a
    /// destroyed instance once nothing references it. Records and their
    /// place in the order go; the order is renumbered, so `order_epoch` moves.
    /// Without this every instance a session ever received stayed in the map
    /// and the order, and every full scan of them (child lookups while a map
    /// is removed, the far-part pruner, index rebuilds) grew for the whole
    /// session: an MM2 or Natural Disaster Survival server loads and removes
    /// a map every few minutes.
    pub(crate) fn forget_destroyed(&mut self, ids: &[String]) -> usize {
        let gone = self.nodes.forget_destroyed(ids);
        if gone.is_empty() {
            return 0;
        }
        self.gui_memory.forget(gone.iter().copied());
        super::clone_cache::note_forgotten(gone.len());
        let gone: std::collections::HashSet<&str, foldhash::fast::RandomState> =
            gone.into_iter().collect();
        if gone.iter().any(|id| self.clone_code.contains_key(*id)) {
            let pinned = Arc::make_mut(&mut self.clone_code);
            for id in &gone {
                pinned.remove(*id);
            }
        }
        self.node_order.retain(|id| !gone.contains(id.as_ref()));
        if self.node_order.capacity() >= 1024 && self.node_order.len() * 4 < self.node_order.capacity() {
            self.node_order.shrink_to(self.node_order.len() * 2);
        }
        self.order_epoch = self.order_epoch.wrapping_add(1);
        gone.len()
    }
    pub(super) fn forget_unreferenced_paths(&mut self, ids: &[String]) {
        for id in ids {
            self.nodes.destroy_by_script(id);
        }
        self.forget_destroyed(ids);
    }

    /// How many instances the world has listed, in order, so far.
    pub(crate) fn node_order_len(&self) -> usize {
        self.node_order.len()
    }

    pub(super) fn record_order(&mut self, id: &str) {
        self.node_order
            .push(self.nodes.shared_id(id).unwrap_or_else(|| Arc::from(id)));
    }

    /// Put the DataModel's children in the order a real client lists them
    /// (`REAL_CLIENT_DATAMODEL_ORDER`): Rove receives the server's services
    /// before it makes its own, a real client binds the replicated ones into
    /// services it made at start, so `game:GetChildren()[1]` is Workspace.
    /// Every child listing (GetChildren, FindFirstChild*, GetDescendants,
    /// getinstances) reads positions in `node_order`, so the children swap the
    /// slots they already hold there: nothing else moves, and the order stays
    /// the one source all of those agree on. The common case, already in
    /// order, costs one (cached) child listing and changes nothing. Returns
    /// whether anything moved.
    pub(crate) fn rank_datamodel_children(&mut self) -> bool {
        let Some(game) = world_globals::preferred_game(self) else {
            return false;
        };
        let nodes = &self.nodes;
        let rank = |id: &str| datamodel_child_rank(nodes.class_name(id));
        let children = nodes.children(&game, &self.node_order);
        if children.windows(2).all(|pair| rank(&pair[0]) <= rank(&pair[1])) {
            return false;
        }
        let slots: Vec<usize> = self
            .node_order
            .iter()
            .enumerate()
            .filter(|(_, id)| nodes.entry(id).is_some_and(|entry| entry.is_child(&game)))
            .map(|(slot, _)| slot)
            .collect();
        let mut ranked: Vec<(usize, Arc<str>)> =
            slots.iter().map(|&slot| (rank(&self.node_order[slot]), self.node_order[slot].clone())).collect();
        // Stable: children of one rank (unlisted classes) keep their order.
        ranked.sort_by_key(|(rank, _)| *rank);
        for (&slot, (_, id)) in slots.iter().zip(ranked) {
            self.node_order[slot] = id;
        }
        self.order_epoch = self.order_epoch.wrapping_add(1);
        self.nodes.order_permuted();
        true
    }

    /// Fork the current instance graph for a separate Luau state. Projected
    /// nodes keep only their individual shared record handles; VM registries,
    /// hook tables, effects, and the parent WorldView owner are not shared.
    pub fn fork_for_vm(&self) -> World {
        World {
            nodes: self.nodes.clone(),
            tolerate_unknown_sets: self.tolerate_unknown_sets,
            pending_sets: self.pending_sets.clone(),
            received_motion_masks: HashMap::new(),
            pending_tags: self.pending_tags.clone(),
            pending_attributes: self.pending_attributes.clone(),
            pending_attribute_maps: self.pending_attribute_maps.clone(),
            services: self.services.clone(),
            snapshot: self.snapshot.clone(),
            loading_screen: self.loading_screen.fork(),
            topbar_chat_icon: self.topbar_chat_icon,
            engine_dialog_layer: self.engine_dialog_layer.clone(),
            debris: Default::default(),
            camera_state: self.camera_state.fork_for_vm(),
            scale_state: self.scale_state.clone(),
            material_history: self.material_history.clone(),
            assembly_history: self.assembly_history.clone(),
            curve_state: self.curve_state.clone(),
            assets: self.assets.clone(),
            recorded_frames: Default::default(),
            visuals: self.visuals.clone(),
            scrolling: Default::default(),
            gui_memory: self.gui_memory.clone(),
            pointer: Default::default(),
            fingers: self.fingers.clone(),
            animated_frames: self.animated_frames.clone(),
            motion_actions: self.motion_actions.clone(),
            rocket_arrivals: self.rocket_arrivals.clone(),
            pointer_impulses: self.pointer_impulses.clone(),
            pressed_triggers: self.pressed_triggers.clone(),
            preview_parts: Default::default(),
            styling: self.styling.clone(),
            sequence: self.sequence,
            frame_clock: Rc::new((*self.frame_clock).clone()),
            joint_topology_revision: self.joint_topology_revision,
            joint_dirty: Default::default(),
            actor_runnable_revision: self.actor_runnable_revision,
            actor_last_root_topology_revision: self.actor_last_root_topology_revision,
            script_catalog_generation: self.script_catalog_generation.clone(),
            script_catalog: self.script_catalog.clone(),
            clone_origins: self.clone_origins.clone(),
            clone_code: self.clone_code.clone(),
            character_lookup: std::cell::RefCell::new(CharacterLookups::default()),
            ray_cache: Default::default(),
            received_removal_topology: false,
            received_removal_runnable: false,
            received_removal_parents: Vec::new(),
            variant_order: Default::default(),
            actor_sync_stamp: None,
            actor_sync: None,
            snapshot_revision: 0,
            actor_root_joint_cursor: None,
            lightweight_assets: self.lightweight_assets,
            effects: JsonMap::new(),
            remote_bytes: Default::default(),
            frame_poses: None,
            focused_textbox: self.focused_textbox.clone(),
            focused_text: self.focused_text.clone(),
            focused_text_revision: self.focused_text_revision,
            focused_editor_revision: self.focused_editor_revision,
            focused_cursor: self.focused_cursor,
            focused_anchor: self.focused_anchor,
            methods: RawHashMap::with_hasher(RandomState::default()),
            method_names: hashbrown::HashSet::with_hasher(RandomState::default()),
            getters: RawHashMap::with_hasher(RandomState::default()),
            keyed_getters: RawHashMap::with_hasher(RandomState::default()),
            member_generation: 0,
            setters: RawHashMap::with_hasher(RandomState::default()),
            keyed_setters: RawHashMap::with_hasher(RandomState::default()),
            local_namespace: self.local_namespace.clone(),
            next_local_id: self.next_local_id,
            node_order: self.node_order.clone(),
            order_epoch: self.order_epoch,
            order_positions: Default::default(),
            uid: next_world_uid(),
            local_revision: self.local_revision,
        }
    }

    /// Call before writing `snapshot` metadata (other than at construction).
    pub(crate) fn note_snapshot_write(&mut self) {
        self.snapshot_revision = self.snapshot_revision.wrapping_add(1);
    }

    pub fn fork_for_actor(&self, actor_id: &str) -> World {
        let mut fork = self.fork_for_vm();
        fork.frame_clock = self.frame_clock.clone();
        fork.debris = self.debris.fork_for_actor();
        fork.actor_last_root_topology_revision = Some(self.joint_topology_revision);
        fork.actor_root_joint_cursor = Some(super::joint_graph::topology_cursor(self));
        let mut encoded = String::with_capacity(actor_id.len() * 2);
        for byte in actor_id.as_bytes() {
            use std::fmt::Write as _;
            let _ = write!(&mut encoded, "{byte:02x}");
        }
        fork.local_namespace = format!("local:actor:{encoded}");
        fork
    }

    /// Refresh Actor state from root without flattening projected records or
    /// discarding Actor-local instances, overlays, and VM-owned registries.
    pub fn sync_actor_fork(&mut self, root: &World) {
        let root_topology_changed = self.actor_last_root_topology_revision
            != Some(root.joint_topology_revision);
        let mut topology_merge_changed = false;
        let mut merge_topology_ids: Vec<Box<str>> = Vec::new();
        let material_root = (!self.material_history.shared_with(&root.material_history))
            .then(|| super::material_history::capture(root, None));
        let unchanged = self.actor_sync_stamp
            == Some((root.nodes.epoch(), root.node_order.len(), self.nodes.epoch(), self.node_order.len()));
        if unchanged {
            note_actor_sync(|counts| counts.unchanged += 1);
        } else {
            // Usually only the instances either side changed since the last
            // refresh need merging; otherwise rebuild from root in full.
            let started = Instant::now();
            let incremental = match self.actor_sync.take() {
                Some(state) => self.merge_root_changes(root, state),
                None => Err(ActorRebuildReason::First),
            };
            match incremental {
                Ok(ids) => {
                    merge_topology_ids = ids;
                    let us = started.elapsed().as_micros() as u64;
                    note_actor_sync(|counts| {
                        counts.incremental += 1;
                        counts.incremental_us += us;
                    });
                }
                Err(reason) => {
                    topology_merge_changed = self.merge_root_nodes(root);
                    let us = started.elapsed().as_micros() as u64;
                    note_actor_sync(|counts| {
                        let slot = ActorRebuildReason::ALL.iter().position(|r| *r == reason).unwrap_or(0);
                        counts.rebuilds[slot] += 1;
                        counts.rebuild_us += us;
                    });
                }
            }
            self.actor_sync_stamp =
                Some((root.nodes.epoch(), root.node_order.len(), self.nodes.epoch(), self.node_order.len()));
        }
        // Root's own topology changes reach the fork's joint graphs as the ids root
        // logged, and the incremental merge names the instances whose topology it
        // changed itself (a dropped stale overlay, a detached orphan), so the graphs
        // update instead of rebuilding. A full rebuild, or a change root's log cannot
        // name, rebuilds them.
        let topology = if topology_merge_changed {
            Some(None)
        } else if root_topology_changed || !merge_topology_ids.is_empty() {
            let root_ids = if root_topology_changed {
                super::joint_graph::topology_ids_since(root, self.actor_root_joint_cursor)
            } else {
                Some(Vec::new())
            };
            Some(root_ids.map(|mut ids| {
                ids.extend(merge_topology_ids);
                ids
            }))
        } else {
            None
        };
        self.finish_actor_sync(root, topology, material_root);
    }

    /// `sync_actor_fork` with a full rebuild from root, for comparing results.
    #[cfg(test)]
    pub(crate) fn sync_actor_fork_full(&mut self, root: &World) {
        self.actor_sync = None;
        self.actor_sync_stamp = None;
        self.sync_actor_fork(root);
    }

    /// The expensive half of an Actor sync: rebuild this fork's node map and
    /// order from root plus the fork's own overlays and local instances.
    /// Returns whether the merge changed joint topology inputs.
    fn merge_root_nodes(&mut self, root: &World) -> bool {
        #[cfg(test)]
        FULL_ACTOR_MERGES.with(|count| count.set(count.get() + 1));
        let mut topology_merge_changed = false;
        let mut state = ActorSyncState::default();
        let actor_prefix = format!("{}:", self.local_namespace);
        let mut actor_local_ids = self
            .nodes
            .ids()
            .filter(|id| id.starts_with(&actor_prefix) && !root.nodes.contains_key(*id))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        // Keep the fork's own instances in the order it created them.
        if actor_local_ids.len() > 1 {
            let position = self
                .node_order
                .iter()
                .enumerate()
                .filter(|(_, id)| id.starts_with(&actor_prefix))
                .map(|(index, id)| (id.as_ref(), index))
                .collect::<HashMap<_, _>>();
            actor_local_ids.sort_by_key(|id| position.get(id.as_str()).copied().unwrap_or(usize::MAX));
        }

        // Warm the root's bounded header cache before forking it. Each Actor
        // then revalidates only its own overlay edits and local instances.
        root.nodes.orphan_ids();
        let mut merged = root.nodes.clone();
        for actor_node in self.nodes.unshared_values(&root.nodes) {
            let id = &actor_node.id;
            if actor_node.local_overrides.is_empty()
                || root.nodes.live_class_name(id) != Some(actor_node.class_name.as_str())
            {
                continue;
            }
            // Root's own record (shared, or an older copy of root's overrides)
            // needs no overlay: copying it would give every Actor a private copy
            // of every instance root's scripts made or changed.
            if root.nodes.peek(id).is_some_and(|root_node| actor_overlay_is_noop(root_node, actor_node))
            {
                continue;
            }
            let Some(root_revision) = merged.local_revision(id) else {
                continue;
            };
            if let Some(stale_topology) = stale_actor_overlay(actor_node, root_revision) {
                topology_merge_changed |= stale_topology;
                continue;
            }
            let Some(node) = merged.get_mut(id) else {
                continue;
            };
            apply_actor_overlay(node, actor_node);
            if actor_node.local_overrides.contains_key("Parent") {
                state.note_fork_parent(id, node.parent.as_deref());
            }
        }
        for id in &actor_local_ids {
            if let Some(node) = self.nodes.get(id) {
                state.note_fork_parent(id, node.parent.as_deref());
                merged.insert(id.clone(), node.clone());
            }
        }
        // Only orphaned headers need mutation. Reading every full node here
        // would expand the entire shared world on each Actor synchronization.
        let orphaned = merged.orphan_ids();
        // Clearing an orphan's parent can change endpoint ancestry or its
        // WorldRoot membership even when the root receipt cursor is unchanged.
        topology_merge_changed |= orphaned
            .iter()
            .any(|id| self.nodes.parent(id).flatten().is_some());
        // Flag the orphans instead of expanding each into a full copy.
        for id in orphaned {
            if let Some(Some(parent)) = merged.parent_str(&id) {
                state.note_detached(&parent, &id);
            }
            merged.detach_orphan(&id);
        }
        merged.assume_no_orphans();

        self.nodes = merged;
        let mut order = root.node_order.clone();
        let root_order_locals: std::collections::HashSet<&str> = root
            .node_order
            .iter()
            .filter(|id| id.starts_with(&actor_prefix))
            .map(AsRef::as_ref)
            .collect();
        for id in actor_local_ids {
            if root_order_locals.contains(id.as_str()) {
                continue;
            }
            state.order_locals.insert(id.as_str().into());
            let id = self
                .nodes
                .shared_id(&id)
                .unwrap_or_else(|| Arc::from(id.as_str()));
            order.push(id);
        }
        self.node_order = order;
        self.order_epoch = self.order_epoch.wrapping_add(1);
        self.actor_sync = Some(Box::new(state.positioned(root, self)));
        topology_merge_changed
    }

    /// Bring the fork up to date from the instances root and the fork changed
    /// since the last refresh, to the same result as `merge_root_nodes`. None,
    /// before changing anything, when the logs cannot say what changed. Returns the
    /// instances whose joint topology inputs the merge itself changed.
    fn merge_root_changes(
        &mut self,
        root: &World,
        mut state: Box<ActorSyncState>,
    ) -> Result<Vec<Box<str>>, ActorRebuildReason> {
        if state.root_uid != root.uid {
            return Err(ActorRebuildReason::RootWorld);
        }
        if state.root_order_epoch != root.order_epoch {
            return Err(ActorRebuildReason::RootOrderRenumbered);
        }
        if root.node_order.len() < state.root_order_len {
            return Err(ActorRebuildReason::RootOrderShrank);
        }
        if state.own_order_epoch != self.order_epoch || self.node_order.len() < state.own_order_len {
            return Err(ActorRebuildReason::OwnOrderChanged);
        }
        if state.entries > ActorSyncState::MAX_ENTRIES.max(self.nodes.len()) {
            return Err(ActorRebuildReason::Entries);
        }
        let mut seen: std::collections::HashSet<Box<str>, foldhash::fast::RandomState> =
            Default::default();
        let mut changed: Vec<Box<str>> = Vec::new();
        let mut note = |id: &str| {
            if !seen.contains(id) {
                seen.insert(id.into());
                changed.push(id.into());
            }
        };
        if !root.nodes.changes_since(state.root_cursor, &mut note) {
            return Err(ActorRebuildReason::RootLog);
        }
        if !self.nodes.changes_since(state.own_cursor, &mut note) {
            return Err(ActorRebuildReason::OwnLog);
        }
        // Past this, copying root's map costs less than merging record by record.
        if changed.len() > 4_096usize.max(self.nodes.len() / 4) {
            return Err(ActorRebuildReason::TooManyChanges);
        }

        let actor_prefix = format!("{}:", self.local_namespace);
        let mut topology_ids: Vec<Box<str>> = Vec::new();
        // Whether each merged instance had a parent before this refresh.
        let mut had_parent: HashMap<Box<str>, bool> = HashMap::new();
        let mut gone: Vec<Box<str>> = Vec::new();
        let mut index = 0;
        while index < changed.len() {
            let id = changed[index].clone();
            index += 1;
            had_parent.insert(id.clone(), self.nodes.parent_str(&id).flatten().is_some());
            if self.merge_root_node(root, &id, &actor_prefix, &mut state) {
                topology_ids.push(id.clone());
            }
            if !self.nodes.contains_key(&id) {
                gone.push(id);
                continue;
            }
            // Instances detached while this one was missing get their parent back.
            if let Some(children) = state.detached.remove(&id) {
                state.entries = state.entries.saturating_sub(children.len());
                for child in children {
                    if seen.insert(child.clone()) {
                        changed.push(child);
                    }
                }
            }
        }

        // New orphans: merged instances, and the children of instances that
        // left, whose parent is not here. Every other instance kept its parent.
        let mut candidates: Vec<Box<str>> = changed.clone();
        for id in &gone {
            candidates.extend(
                root.nodes
                    .orphans_naming(id)
                    .into_iter()
                    .map(String::into_boxed_str),
            );
            if let Some(children) = state.fork_parented.get(id) {
                candidates.extend(children.iter().cloned());
            }
        }
        let mut checked: std::collections::HashSet<Box<str>, foldhash::fast::RandomState> =
            Default::default();
        for id in candidates {
            if !checked.insert(id.clone()) {
                continue;
            }
            let Some(Some(parent)) = self.nodes.parent_str(&id).map(|parent| parent.map(|p| p.into_owned())) else {
                continue;
            };
            if self.nodes.contains_key(&parent) {
                continue;
            }
            // Same test as the full merge: did it have a parent before?
            if had_parent.get(&id).copied().unwrap_or(true) {
                topology_ids.push(id.clone());
            }
            state.note_detached(&parent, &id);
            self.nodes.detach_orphan(&id);
        }
        self.nodes.assume_no_orphans();

        // Order: append only, so every cache keyed on the order keeps its
        // positions. The fork's own instances stay where they were created; root's
        // new entries follow (a full rebuild instead puts the fork's own last).
        // An own instance that left must come back as a new order entry (the
        // child index only learns of arrivals from order growth).
        for id in &gone {
            state.order_locals.remove(id);
        }
        for id in &self.node_order[state.own_order_len.min(self.node_order.len())..] {
            if id.starts_with(&actor_prefix) {
                state.order_locals.insert(Box::from(id.as_ref()));
            }
        }
        for id in changed.iter().filter(|id| id.starts_with(&actor_prefix)) {
            if self.nodes.contains_key(id)
                && !root.nodes.contains_key(id)
                && !state.order_locals.contains(id)
            {
                state.order_locals.insert(id.clone());
                let id = self.nodes.shared_id(id).unwrap_or_else(|| Arc::from(&**id));
                self.node_order.push(id);
            }
        }
        let root_tail = &root.node_order[state.root_order_len..];
        self.node_order.extend(
            root_tail
                .iter()
                .filter(|id| !(id.starts_with(&actor_prefix) && state.order_locals.contains(id.as_ref())))
                .cloned(),
        );
        self.actor_sync = Some(Box::new(state.positioned(root, self)));
        Ok(topology_ids)
    }

    /// Merge one instance as `merge_root_nodes` would: root's record plus the
    /// fork's accepted overlays, or the fork's own instance. Returns whether a
    /// stale overlay touched joint topology.
    fn merge_root_node(
        &mut self,
        root: &World,
        id: &str,
        actor_prefix: &str,
        state: &mut ActorSyncState,
    ) -> bool {
        if self.nodes.same_entry(id, &root.nodes) {
            return false;
        }
        if !root.nodes.contains_key(id) {
            if id.starts_with(actor_prefix) {
                if let Some(parent) = self.nodes.parent_str(id) {
                    let parent = parent.map(|parent| parent.into_owned());
                    state.note_fork_parent(id, parent.as_deref());
                }
            } else {
                self.nodes.adopt_entry(id, &root.nodes);
            }
            return false;
        }
        let actor_entry = self.nodes.save_entry(id);
        self.nodes.adopt_entry(id, &root.nodes);
        let Some(actor_node) = actor_entry
            .peek_node()
            .filter(|node| !node.local_overrides.is_empty())
            .filter(|node| root.nodes.live_class_name(id) == Some(node.class_name.as_str()))
        else {
            return false;
        };
        let root_revision = root.nodes.local_revision(id).unwrap_or(0);
        if let Some(stale_topology) = stale_actor_overlay(actor_node, root_revision) {
            return stale_topology;
        }
        if root.nodes.peek(id).is_some_and(|root_node| actor_overlay_is_noop(root_node, actor_node)) {
            return false;
        }
        if let Some(node) = self.nodes.get_mut(id) {
            apply_actor_overlay(node, actor_node);
            if actor_node.local_overrides.contains_key("Parent") {
                state.note_fork_parent(id, node.parent.as_deref());
            }
        }
        false
    }

    fn finish_actor_sync(
        &mut self,
        root: &World,
        topology: Option<Option<Vec<Box<str>>>>,
        material_root: Option<super::material_history::Snapshot>,
    ) {
        if self.services != root.services {
            self.services = root.services.clone();
        }
        // Large metadata (event signature tables) is shared with root, so this
        // compares only the small values and the shared map's pointer.
        self.snapshot.sync_from(&root.snapshot);
        self.script_catalog_generation = root.script_catalog_generation.clone();
        self.script_catalog = root.script_catalog.clone();
        self.clone_origins = root.clone_origins.clone();
        self.clone_code = root.clone_code.clone();
        self.camera_state
            .sync_from_root(&root.camera_state, &self.local_namespace);
        self.scale_state
            .sync_from_root(&root.scale_state, &self.local_namespace);
        self.curve_state
            .sync_from_root(&root.curve_state, &self.local_namespace);
        self.assets.sync(&root.assets, &self.local_namespace);
        self.sequence = root.sequence;
        match topology {
            Some(Some(ids)) => super::joint_graph::note_topology_ids(self, ids.iter().map(AsRef::as_ref)),
            Some(None) => super::joint_graph::note_topology_full(self),
            None => {}
        }
        self.actor_last_root_topology_revision = Some(root.joint_topology_revision);
        self.actor_root_joint_cursor = Some(super::joint_graph::topology_cursor(root));
        self.material_history = root.material_history.clone();
        self.assembly_history = root.assembly_history.clone();
        if let Some(before) = material_root {
            let after = super::material_history::capture(self, None);
            self.material_history
                .record(before, after, false, self.sequence);
        }
        self.local_revision = self.local_revision.max(root.local_revision);
        self.next_local_id = self.next_local_id.max(root.next_local_id);
    }

    pub fn from_snapshot(
        snapshot: &Json,
        shared: Option<&SharedProjectedWorldView>,
    ) -> Result<World, String> {
        let root = snapshot
            .as_object()
            .ok_or("world snapshot must be an object")?;
        if root.get("version").and_then(Json::as_u64) != Some(1) {
            return Err("unsupported or missing world snapshot version".into());
        }
        let sequence = root.get("sequence").and_then(Json::as_u64).unwrap_or(0);
        let tolerate_unknown_sets =
            std::env::var_os("ROVE_TOLERATE_UNKNOWN_SETS").is_some_and(|v| v != "0");
        let display = super::camera::display_update(root)?;
        let records = root.get("nodes").and_then(Json::as_array);
        if records.is_none() && shared.is_none() {
            return Err("world snapshot nodes must be an array without a projected view".into());
        }
        let node_count = records.filter(|nodes| !nodes.is_empty()).map_or_else(
            || shared.map_or(0, SharedProjectedWorldView::node_count),
            Vec::len,
        );
        if node_count > 400_000 {
            return Err("world snapshot exceeds node limit".into());
        }
        let mut world = World {
            nodes: NodeMap::with_capacity(node_count),
            tolerate_unknown_sets,
            pending_sets: PendingSets::default(),
            received_motion_masks: HashMap::new(),
            pending_tags: PendingSets::default(),
            pending_attributes: PendingSets::default(),
            pending_attribute_maps: PendingSets::default(),
            services: HashMap::new(),
            snapshot: SnapshotMeta::default(),
            loading_screen: Default::default(),
            topbar_chat_icon: true,
            engine_dialog_layer: None,
            debris: Default::default(),
            camera_state: super::camera::CameraState::default(),
            scale_state: super::movement::ScaleState::default(),
            material_history: super::material_history::MaterialHistory::default(),
            assembly_history: super::assembly_history::AssemblyHistory::default(),
            curve_state: super::curves::CurveState::default(),
            assets: Default::default(),
            recorded_frames: Default::default(),
            visuals: Default::default(),
            scrolling: Default::default(),
            gui_memory: Default::default(),
            pointer: Default::default(),
            fingers: Default::default(),
            animated_frames: Default::default(),
            motion_actions: Default::default(),
            rocket_arrivals: Default::default(),
            pointer_impulses: Default::default(),
            pressed_triggers: Default::default(),
            preview_parts: Default::default(),
            styling: Default::default(),
            sequence,
            frame_clock: Rc::default(),
            joint_topology_revision: 0,
            joint_dirty: Default::default(),
            actor_runnable_revision: 0,
            actor_last_root_topology_revision: None,
            script_catalog_generation: Arc::new(()),
            script_catalog: Arc::new(HashMap::new()),
            clone_origins: Arc::new(HashMap::new()),
            clone_code: Arc::new(HashMap::new()),
            character_lookup: std::cell::RefCell::new(CharacterLookups::default()),
            ray_cache: Default::default(),
            received_removal_topology: false,
            received_removal_runnable: false,
            received_removal_parents: Vec::new(),
            variant_order: Default::default(),
            actor_sync_stamp: None,
            actor_sync: None,
            snapshot_revision: 0,
            actor_root_joint_cursor: None,
            lightweight_assets: root
                .get("lightweight_assets")
                .and_then(Json::as_bool)
                .unwrap_or(false),
            effects: JsonMap::new(),
            remote_bytes: Default::default(),
            frame_poses: None,
            focused_textbox: None,
            focused_text: String::new(),
            focused_text_revision: 0,
            focused_editor_revision: 0,
            focused_cursor: 0,
            focused_anchor: 0,
            methods: RawHashMap::with_hasher(RandomState::default()),
            method_names: hashbrown::HashSet::with_hasher(RandomState::default()),
            getters: RawHashMap::with_hasher(RandomState::default()),
            keyed_getters: RawHashMap::with_hasher(RandomState::default()),
            member_generation: 0,
            setters: RawHashMap::with_hasher(RandomState::default()),
            keyed_setters: RawHashMap::with_hasher(RandomState::default()),
            local_namespace: "local".into(),
            next_local_id: 1,
            node_order: Vec::with_capacity(node_count),
            order_epoch: 0,
            order_positions: Default::default(),
            uid: next_world_uid(),
            local_revision: 0,
        };
        for record in records.into_iter().flatten() {
            let obj = record.as_object().ok_or("world node must be an object")?;
            let id = required_string(obj.get("id"), "node id")?;
            if world.nodes.contains_key(&id) {
                return Err(format!("duplicate world node id {id:?}"));
            }
            let projected = shared.and_then(|v| v.lookup_node(&id));
            let class_name = obj
                .get("class_name")
                .and_then(Json::as_str)
                .or_else(|| projected.as_ref().map(ProjectedNode::class_name))
                .ok_or("world node class_name must be a string")?
                .to_owned();
            let name = match received_instance_name(record)? {
                Some(name) => name.into_owned(),
                None => projected
                    .as_ref()
                    .and_then(|p| p.name().ok())
                    .unwrap_or_else(|| default_instance_name(&class_name).to_owned()),
            };
            let parent = match obj.get("parent") {
                None | Some(Json::Null) => None,
                Some(Json::String(s)) => Some(s.clone()),
                Some(Json::Object(m)) => {
                    m.get("$ref").and_then(Json::as_str).map(ToOwned::to_owned)
                }
                _ => return Err("world node parent must be a string or null".into()),
            };
            let destroyed = obj
                .get("destroyed")
                .and_then(Json::as_bool)
                .unwrap_or(false);
            let server_owned = obj
                .get("server_owned")
                .and_then(Json::as_bool)
                .unwrap_or(true);
            let attributes_known = create_attributes_known(record, projected.as_ref())
                .unwrap_or(obj.contains_key("attributes"));
            let attributes = create_attributes(record, projected.as_ref());
            let cleared_attributes = clears_shared_attributes(record, projected.as_ref());
            let cleared_tags = clears_shared_tags(record, projected.as_ref());
            let mut revisions = revisions_from_json(obj.get("property_revisions"));
            let mut properties = if projected.is_some() {
                JsonMap::new()
            } else {
                obj.get("properties")
                    .and_then(Json::as_object)
                    .cloned()
                    .unwrap_or_default()
            };
            if projected.is_none() {
                normalize_initial_motion(&mut properties, &mut revisions)?;
                received_complete_create_defaults(obj, &class_name, &mut properties);
            }
            let collection_tags = create_tags(record, projected.as_ref());
            let collection_tags_known = obj.get("collection_tags_known").and_then(Json::as_bool)
                .unwrap_or_else(|| obj.contains_key("collection_tags")
                    || create_tags_known(record, projected.as_ref()));
            let node = Node {
                id: id.clone(),
                class_name: class_name.clone(),
                name,
                parent,
                destroyed,
                parent_locked: false,
                server_owned,
                received_creation_complete: obj.get("received_creation_complete") == Some(&json!(true)),
                attributes_known,
                collection_tags_known,
                projected,
                data: crate::rust_host::world::NodeData {
                    properties: properties.into(),
                    local_overrides: Default::default(),
                    attributes: attributes.into(),
                    revisions,
                    local_revision: 0,
                    collection_tags,
                }
                .pack()
                .or_else(|| (cleared_attributes || cleared_tags).then(Box::default)),
            };
            if let Some(projected) = &node.projected {
                for wire_key in ["Color3uint8", "CollisionGroupReplicate"] {
                    if let Some(value) = projected.property(wire_key)? {
                        validate_wire_alias_value(&node.class_name, wire_key, &value)?;
                    }
                }
            }
            world.nodes.insert(id, node);
            world.record_order(obj.get("id").and_then(Json::as_str).unwrap());
            if class_name.ends_with("Service")
                || matches!(
                    class_name.as_str(),
                    "Workspace" | "Players" | "RunService" | "UserSettings"
                )
            {
                world.services.entry(class_name).or_insert_with(|| {
                    required_string(obj.get("id"), "node id").unwrap_or_default()
                });
            }
        }
        if world.nodes.is_empty() {
            if let Some(shared) = shared {
                let mut wire_error: Option<String> = None;
                shared.for_each_node(|projected| {
                    if wire_error.is_some() {
                        return;
                    }
                    let record = projected.raw();
                    let class_name_str = projected.class_name();
                    if matches!(record.properties_len(), ReadOnlyField::Value(n) if n > 0) {
                        for wire_key in ["Color3uint8", "CollisionGroupReplicate"] {
                            if super::world_aliases::canonical_key(class_name_str, wire_key)
                                .is_none()
                                || !record.has_property(wire_key)
                            {
                                continue;
                            }
                            match projected.property(wire_key) {
                                Ok(Some(value)) => {
                                    if let Err(err) =
                                        validate_wire_alias_value(class_name_str, wire_key, &value)
                                    {
                                        wire_error = Some(err);
                                        return;
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    wire_error = Some(err);
                                    return;
                                }
                            }
                        }
                    }
                    let destroyed = record
                        .record_field("destroyed")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);
                    let server_owned = record
                        .record_field("server_owned")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(true);
                    // Like a received header, a present section is complete
                    // unless the record explicitly says otherwise.
                    let attributes_section = record.metadata_section("attributes");
                    let attributes_present =
                        !matches!(attributes_section, ReadOnlyField::Missing);
                    let attributes = match attributes_section {
                        ReadOnlyField::Value(Json::Object(map)) => map,
                        _ => JsonMap::new(),
                    };
                    let attributes_known = record
                        .record_field("attributes_known")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(attributes_present);
                    let tags_section = record.metadata_section("collection_tags");
                    let collection_tags_present =
                        !matches!(tags_section, ReadOnlyField::Missing);
                    let collection_tags: Vec<String> = match tags_section {
                        ReadOnlyField::Value(Json::Array(values)) => values
                            .iter()
                            .filter_map(Json::as_str)
                            .map(ToOwned::to_owned)
                            .collect(),
                        _ => Vec::new(),
                    };
                    let collection_tags_known = record
                        .record_field("collection_tags_known")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(collection_tags_present);

                    let shared_id = record.shared_id();
                    if class_name_str.ends_with("Service")
                        || matches!(
                            class_name_str,
                            "Workspace" | "Players" | "RunService" | "UserSettings"
                        )
                    {
                        world
                            .services
                            .entry(class_name_str.to_owned())
                            .or_insert_with(|| shared_id.to_string());
                    }
                    world.node_order.push(shared_id);

                    if attributes.is_empty() && collection_tags.is_empty() {
                        let flags = u8::from(destroyed)
                            | (u8::from(server_owned) << 1)
                            | (u8::from(attributes_known) << 2)
                            | (u8::from(collection_tags_known) << 3);
                        world.nodes.bootstrap_projected_stub(projected, flags);
                    } else {
                        let id = projected.id().to_owned();
                        let class_name = class_name_str.to_owned();
                        let name = projected.name().unwrap_or_else(|_| class_name.clone());
                        let parent = match projected.parent() {
                            ReadOnlyField::Value(value) => Some(value),
                            ReadOnlyField::Missing | ReadOnlyField::Null => None,
                        };
                        let received_creation_complete =
                            record.record_field("received_creation_complete") == Some(json!(true));
                        world.nodes.insert(
                            id.clone(),
                            Node {
                                id,
                                class_name,
                                name,
                                parent,
                                destroyed,
                                parent_locked: false,
                                server_owned,
                                received_creation_complete,
                                attributes_known,
                                collection_tags_known,
                                projected: Some(projected),
                                data: crate::rust_host::world::NodeData {
                                    properties: JsonMap::new().into(),
                                    local_overrides: Default::default(),
                                    attributes: attributes.into(),
                                    revisions: Default::default(),
                                    local_revision: 0,
                                    collection_tags,
                                }
                                .pack(),
                            },
                        );
                    }
                });
                if let Some(err) = wire_error {
                    return Err(err);
                }
            }
        }
        if let Some(services) = root.get("services").and_then(Json::as_object) {
            for (name, value) in services {
                let id = value
                    .as_str()
                    .or_else(|| value.get("$ref").and_then(Json::as_str))
                    .ok_or("service values must be node IDs or $ref records")?;
                world.services.insert(name.clone(), id.to_owned());
            }
        }
        let data_models = world
            .nodes
            .of_class("DataModel")
            .filter(|node| node.class_name == "DataModel")
            .count();
        if data_models > 1 {
            return Err("snapshot has multiple DataModel nodes".into());
        }
        if data_models == 0 {
            // A projected snapshot can arrive before its DataModel record.
            // This local root supplies the host's service lookup surface.
            // A live session never receives one (Roblox doesn't replicate the
            // DataModel; services name it only as their parent), so with a
            // projected view this root is the live client's `game`, which a
            // real client names "Ugc" (MacSploit captures, 5 and 9 Dec 2026).
            // Roblox servers and offline snapshots keep "Game".
            let id = world_globals::SNAPSHOT_ROOT.to_owned();
            if world.nodes.contains_key(&id) {
                return Err("reserved local DataModel identity is occupied".into());
            }
            world.record_order(&id);
            world.nodes.insert(
                id.clone(),
                Node {
                    id,
                    class_name: "DataModel".into(),
                    name: if shared.is_some() { "Ugc" } else { "Game" }.into(),
                    parent: None,
                    destroyed: false,
                    parent_locked: false,
                    server_owned: false,
                    received_creation_complete: false,
                    attributes_known: true,
                    collection_tags_known: true,
                    projected: None,
                    data: crate::rust_host::world::NodeData {
                        properties: JsonMap::new().into(),
                        local_overrides: Default::default(),
                        attributes: JsonMap::new().into(),
                        revisions: Default::default(),
                        local_revision: 0,
                        collection_tags: Vec::new(),
                    }
                    .pack(),
                },
            );
        }
        let game_id = world_globals::preferred_game(&world)
            .ok_or("snapshot DataModel could not be initialized")?;
        for id in world.services.values() {
            if id == &game_id || !world.nodes.contains_key(id) {
                return Err("service references an unknown node".into());
            }
            if world.nodes.parent(id) == Some(None) && world.nodes.is_live(id) {
                if let Some(node) = world.nodes.get_mut(id) {
                    node.parent = Some(game_id.clone());
                }
            }
        }
        if let Some(catalog) = root.get("script_sources") {
            world.script_catalog = Arc::new(super::lifecycle::catalog_entries(catalog).map_err(|e| e.to_string())?);
        }
        world.snapshot = SnapshotMeta::from_map(
            root.iter()
                .filter(|(key, _)| !matches!(key.as_str(), "nodes" | "script_sources"))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        if let Some(display) = display {
            world.snapshot["display"] = display;
        }
        if let Some(run) = world.services.get("RunService") {
            let initial = get_property_from_world(&world, run, "FrameNumber").ok()
                .and_then(|v| v.as_i64()).unwrap_or(0);
            world.frame_clock.number.set(initial);
        }
        world.rank_datamodel_children();
        Ok(world)
    }

    pub fn apply_delta(
        &mut self,
        delta: &Json,
        shared: Option<&SharedProjectedWorldView>,
    ) -> Result<(), String> {
        self.apply_delta_collecting_services(delta, shared, &mut Vec::new())
    }

    fn apply_delta_collecting_services(
        &mut self,
        delta: &Json,
        shared: Option<&SharedProjectedWorldView>,
        adopted: &mut Vec<String>,
    ) -> Result<(), String> {
        // Keep one before-image per modified node. Cloning the complete graph
        // for every receipt doubled its storage even for a one-property update.
        // Callbacks run only after this transaction has successfully committed.
        let assembly_causes = super::assembly_history::Causes::received(self, delta);
        let assembly_before = assembly_causes
            .as_ref()
            .map(|causes| super::assembly_history::capture_within_budget(self, causes));
        let material_causes = super::material_history::Causes::received(self, delta);
        let material_before = material_causes
            .as_ref()
            .map(|causes| super::material_history::capture(self, Some(causes)));
        let assembly_history_before = self.assembly_history.clone();
        let mut before_nodes: HashMap<String, world_nodes::SavedEntry> = HashMap::new();
        let mut before_services: Option<HashMap<String, String>> = None;
        let before_sequence = self.sequence;
        let before_order_len = self.node_order.len();
        let adopted_before = adopted.len();
        let removals = |action: &Json| {
            action["sequence"].as_u64().unwrap_or(0) > before_sequence
                && matches!(action["kind"].as_str(), Some("remove" | "destroy"))
        };
        self.received_removal_parents.clear();
        self.received_removal_runnable = delta["actions"].as_array().is_some_and(|actions| {
            actions.iter().any(|action| removals(action) && self.removal_changes_runnable(action))
        });
        // The effective joint field values received sets are about to write. A set that
        // leaves them unchanged (the same value again, or a field a local write overrides)
        // cannot change the joint graph.
        let topology_fields_before: HashMap<usize, Vec<Json>> = delta["actions"]
            .as_array()
            .map(|actions| {
                actions
                    .iter()
                    .enumerate()
                    .filter(|(_, action)| {
                        action["sequence"].as_u64().unwrap_or(0) > before_sequence
                            && matches!(action["kind"].as_str(), Some("set" | "set_property"))
                            && action_topology_fields(action)
                    })
                    .filter_map(|(index, action)| Some((index, self.topology_field_values(action)?)))
                    .collect()
            })
            .unwrap_or_default();
        // Removals are judged on the world before this batch (see action_changes_joint_topology).
        // The joint graph is told which instances changed (`topology_ids`); a change it
        // can't attribute to ids rebuilds it in full.
        let mut topology_ids: Vec<String> = Vec::new();
        let mut topology_unattributed = false;
        self.received_removal_topology = false;
        for action in delta["actions"].as_array().into_iter().flatten() {
            if action["sequence"].as_u64().unwrap_or(0) > before_sequence
                && matches!(action["kind"].as_str(), Some("remove" | "destroy"))
                && self.action_changes_joint_topology(action)
            {
                self.received_removal_topology = true;
                let before = topology_ids.len();
                topology_ids.extend(
                    action["id"]
                        .as_str()
                        .into_iter()
                        .chain(action["ids"].as_array().into_iter().flatten().filter_map(Json::as_str))
                        .map(str::to_owned),
                );
                topology_unattributed |= topology_ids.len() == before;
            }
        }
        let mut before_metadata = Vec::new();
        let load_changed = ["initial_replication_complete", "replicated_first_complete"]
            .iter()
            .any(|&key| delta.get(key).is_some_and(|value| {
                self.snapshot.get(key).is_none_or(|old| old != true && old != value)
            }));
        let before_catalog = self.script_catalog.clone();
        if let Some(root) = delta.as_object() {
            for key in root.keys() {
                if !matches!(key.as_str(), "actions" | "sequence" | "version" | "delta" | "script_sources") {
                    before_metadata.push((key.clone(), self.snapshot.get(key).cloned()));
                }
            }
        }
        if let Err(error) =
            self.apply_delta_in_place(delta, shared, &mut before_nodes, &mut before_services, adopted)
        {
            for (id, saved) in before_nodes {
                self.nodes.restore_entry(&id, saved);
            }
            self.assembly_history = assembly_history_before;
            if let Some(services) = before_services {
                self.services = services;
            }
            self.sequence = before_sequence;
            self.script_catalog = before_catalog;
            self.node_order.truncate(before_order_len);
            self.order_epoch = self.order_epoch.wrapping_add(1);
            self.note_snapshot_write();
            let snapshot = &mut self.snapshot;
            snapshot.insert("sequence".into(), json!(before_sequence));
            for (key, value) in before_metadata {
                match value {
                    Some(value) => {
                        snapshot.insert(key, value);
                    }
                    None => {
                        snapshot.remove(&key);
                    }
                }
            }
            return Err(error);
        }
        if let Some(before) = assembly_before {
            // An overflowed before-image records overflow whatever the after-image
            // is (see `AssemblyHistory::record`): skip building the second graph.
            let after = if before.overflowed() {
                super::assembly_history::Snapshot::overflow()
            } else {
                super::assembly_history::capture_counted(self, assembly_causes.as_ref().unwrap())
            };
            self.assembly_history.record(before, after, self.sequence);
        }
        if let Some(before) = material_before {
            let after = super::material_history::capture(self, material_causes.as_ref());
            self.material_history
                .record(before, after, true, self.sequence);
        }
        let noop_topology_sets: std::collections::HashSet<usize> = delta["actions"]
            .as_array()
            .map(|actions| {
                topology_fields_before
                    .iter()
                    .filter(|(index, before)| {
                        self.topology_field_values(&actions[**index]).is_some_and(|after| {
                            after.len() == before.len()
                                && after.iter().zip(before.iter()).all(|(a, b)| attribute_value_eq(a, b))
                        })
                    })
                    .map(|(index, _)| *index)
                    .collect()
            })
            .unwrap_or_default();
        let mut topology_changed = self.received_removal_topology;
        for (index, action) in delta["actions"].as_array().into_iter().flatten().enumerate() {
            if action["sequence"].as_u64().unwrap_or(0) > before_sequence {
                super::property_events::record_motion_mask(self, action);
            }
            if action["sequence"].as_u64().unwrap_or(0) > before_sequence
                && !matches!(action["kind"].as_str(), Some("remove" | "destroy"))
                && !noop_topology_sets.contains(&index)
                && self.action_changes_joint_topology(action)
            {
                topology_changed = true;
                match action["id"].as_str().or_else(|| action.get("node").and_then(|v| v.get("id")).and_then(Json::as_str)) {
                    Some(id) => topology_ids.push(id.to_owned()),
                    None => topology_unattributed = true,
                }
            }
        }
        if topology_changed {
            if topology_unattributed {
                super::joint_graph::note_topology_full(self);
            } else {
                super::joint_graph::note_topology_ids(self, topology_ids.iter().map(String::as_str));
            }
        }
        let runnable_changed = delta.get("script_sources").is_some()
            || load_changed
            || delta["actions"].as_array().is_some_and(|actions| {
                actions.iter().any(|action| {
                    action["sequence"].as_u64().unwrap_or(0) > before_sequence
                        && action_affects_actor_runnable(action)
                        && self.received_action_changes_runnable(action)
                })
            });
        if runnable_changed {
            self.actor_runnable_revision = self.actor_runnable_revision.wrapping_add(1);
        }
        if delta.get("script_sources").is_some() {
            self.script_catalog_generation = Arc::new(());
        }
        // Only release per-instance storage after the entire receipt
        // commits. Before-images include children removed with a parent.
        let removed = delta["actions"].as_array().is_some_and(|a| a.iter().any(removals));
        let mut gone = std::collections::HashSet::new();
        for id in before_nodes.into_keys() {
            self.nodes.compact_destroyed(&id);
            if removed && !self.nodes.is_live(&id) {
                self.release_instance_storage(&id);
                if !self.scale_state.is_empty() || self.curve_state.contains(&id) { gone.insert(id); }
            } else if self.assets.active() {
                super::editable::Assets::reconcile(self, &id);
            }
        }
        self.scale_state.remove_destroyed(&gone);
        self.curve_state.remove_destroyed(&gone);
        // A service that arrives (or the real root itself, which the services
        // received and made before it now hang under) takes its real-client
        // place among the DataModel's children. Only after the batch
        // committed: a rejected one truncates the order to `before_order_len`.
        if adopted.len() > adopted_before
            || (self.node_order.len() > before_order_len
                && world_globals::preferred_game(self).is_some_and(|game| {
                    self.node_order[before_order_len..].iter().any(|id| {
                        **id == *game || self.nodes.entry(id).is_some_and(|entry| entry.is_child(&game))
                    })
                }))
        {
            self.rank_datamodel_children();
        }
        Ok(())
    }

    fn release_instance_storage(&mut self, id: &str) {
        self.received_motion_masks.remove(id);
        self.assets.remove(id);
        self.visuals.remove(id);
        self.scrolling.remove(id);
        self.styling.remove(id);
        self.fingers.remove(id);
    }

    /// Whether this client simulates the part itself: part of its own
    /// character, or owned by the same network peer as its character's root.
    pub(super) fn simulates_locally(&self, id: &str) -> bool {
        self.local_simulation().simulates(self, id)
    }

    /// The local character and the network peer that owns its root, read
    /// once to answer `simulates_locally` for many parts.
    pub(super) fn local_simulation(&self) -> LocalSimulation {
        let Some(character) = self
            .snapshot
            .get("local_player")
            .and_then(Json::as_str)
            .and_then(|player| self.nodes.get(player))
            .and_then(|player| node_property(player, "Character"))
            .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
        else {
            return LocalSimulation { character: None, own: None };
        };
        // The child index's lookup: listing the character's children by
        // walking every record ran for each received ReplicationPV (a full
        // pass over the world per pose in MM2).
        let own = self
            .first_child_named(&character, "HumanoidRootPart")
            .and_then(|root| network_peer(self, &root));
        LocalSimulation { character: Some(character), own }
    }

    fn apply_delta_in_place(
        &mut self,
        delta: &Json,
        shared: Option<&SharedProjectedWorldView>,
        before_nodes: &mut HashMap<String, world_nodes::SavedEntry>,
        before_services: &mut Option<HashMap<String, String>>,
        adopted: &mut Vec<String>,
    ) -> Result<(), String> {
        let root = delta.as_object().ok_or("world delta must be an object")?;
        let display = super::camera::display_update(root)?;
        // Stage changes until even the service references have been validated.
        let mut staged = HashMap::<&str, QueuedFields<'_>>::new();
        let mut rearm_rockets = Vec::new();
        // None cancels a prior queued tag list without declaring an empty known list.
        let mut staged_tags = HashMap::<&str, Option<(u64, &Json)>>::new();
        let mut staged_attrs = HashMap::<&str, HashMap<&str, (u64, &Json)>>::new();
        let mut staged_maps = HashMap::<&str, (u64, &Json)>::new();
        let mut consumed = std::collections::HashSet::<String>::new();
        if !super::session::json_fits(delta, 32 * 1024 * 1024) {
            return Err("world delta exceeds 8 MiB".into());
        }
        let target = root
            .get("sequence")
            .and_then(Json::as_u64)
            .ok_or("world delta sequence must be an unsigned integer")?;
        if root.get("version").and_then(Json::as_u64) != Some(1)
            || root.get("delta").and_then(Json::as_bool) != Some(true)
        {
            return Err("unsupported world delta envelope".into());
        }
        if target < self.sequence {
            return Err("world delta sequence moved backwards".into());
        }
        let actions = root
            .get("actions")
            .and_then(Json::as_array)
            .ok_or("world delta actions must be an array")?;
        // Updates queue up while a long script holds the engine (a place save in a 20,000-
        // instance game), and refusing a batch ends the session. The queue feeding these
        // batches is bounded by size; this only stops a malformed one.
        if actions.len() > 200_000 {
            return Err("world delta action limit exceeded".into());
        }
        if let Some(player) = root.get("local_player") {
            if !player.is_null() && !player.is_string() {
                return Err("local_player must be a session-owned reference or null".into());
            }
            if let Some(id) = player.as_str() {
                let created = actions.iter().rev().find_map(|action| {
                    if action.get("kind").and_then(Json::as_str) != Some("create") {
                        return None;
                    }
                    let node = action.get("node")?;
                    (node.get("id").and_then(Json::as_str) == Some(id)).then_some(node)
                });
                let class = created
                    .and_then(|node| node.get("class_name").and_then(Json::as_str))
                    .or_else(|| {
                        self.nodes
                            .is_live(id)
                            .then(|| self.nodes.class_name(id))
                            .flatten()
                    });
                if class != Some("Player") {
                    return Err("local_player must reference a live Player".into());
                }
            }
        }
        if let Some(value) = root.get("services") {
            let services = value
                .as_object()
                .ok_or("delta services must be an object")?;
            if services.len() > 128 {
                return Err("delta services exceed the service limit".into());
            }
            for (name, value) in services {
                if name.is_empty()
                    || name.len() > 256
                    || (!value.is_null() && !value.is_string())
                    || value.as_str().is_some_and(str::is_empty)
                {
                    return Err("delta service entries must contain instance ids or null".into());
                }
            }
        }
        let mut services_might_change = root.contains_key("services");
        let mut received_game = false;
        let mut last_action_sequence = self.sequence;
        for action in actions {
            let a = action
                .as_object()
                .ok_or("world delta action must be an object")?;
            let kind = a
                .get("kind")
                .and_then(Json::as_str)
                .ok_or("world delta action kind is missing")?;
            let action_sequence = a
                .get("sequence")
                .and_then(Json::as_u64)
                .ok_or("world delta action sequence is missing")?;
            if action_sequence <= self.sequence {
                continue;
            }
            if action_sequence <= last_action_sequence || action_sequence > target {
                return Err(
                    "world delta action sequence is unordered or beyond its envelope".into(),
                );
            }
            last_action_sequence = action_sequence;
            match kind {
                "create" => {
                    services_might_change = true;
                    let record = a
                        .get("node")
                        .and_then(Json::as_object)
                        .ok_or("create action node is missing")?;
                    let id_str = record
                        .get("id")
                        .and_then(Json::as_str)
                        .ok_or_else(|| "node id must be a string".to_owned())?;
                    self.assembly_history.forget_removed(id_str);
                    let class_str = record
                        .get("class_name")
                        .and_then(Json::as_str)
                        .ok_or_else(|| "node class_name must be a string".to_owned())?;
                    received_game |= class_str == "DataModel";
                    let mut early = staged.remove(id_str).unwrap_or_default();
                    let mut pending_attrs = staged_attrs.remove(id_str).unwrap_or_default();
                    let fresh_map = staged_maps.remove(id_str).map(|(_, map)| map);
                    let attr_map = fresh_map.or_else(|| {
                        if consumed.contains(id_str) { return None; }
                        Some(self.pending_attribute_maps.by_id.get(id_str)?.get("")?.value.as_ref())
                    });
                    if fresh_map.is_none() && !consumed.contains(id_str) {
                        if let Some(saved) = self.pending_attributes.by_id.get(id_str) {
                            for (key, update) in saved {
                                pending_attrs.entry(key.as_ref())
                                    .or_insert((update.sequence, update.value.as_ref()));
                            }
                        }
                    }
                    let saved_tags = self.queued_tags(id_str).filter(|_| !consumed.contains(id_str));
                    let queued_tags = staged_tags.remove(id_str)
                        .map(|update| update.map(|(_, v)| v)).unwrap_or(saved_tags);
                    let default_tags = a["node"]["collection_tags_origin"] == "constructor_default";
                    let inherit_tags = queued_tags.is_some() && (default_tags || !record.contains_key("collection_tags"))
                        && record.get("collection_tags_known").and_then(Json::as_bool) != Some(false);
                    let prior = self.pending_sets.by_id.get(id_str)
                        .filter(|_| !consumed.contains(id_str));
                    if prior.is_some() || saved_tags.is_some() || !pending_attrs.is_empty() || attr_map.is_some() {
                        consumed.insert(id_str.to_owned());
                    }
                    if let Some(fields) = prior {
                        for (key, saved) in fields {
                            early.entry(key.as_ref()).or_insert((saved.sequence, std::borrow::Cow::Borrowed(saved.value.as_ref())));
                        }
                    }
                    let early_name = early.remove("Name");
                    let early_parent = early.remove("Parent");
                    let received_name = received_instance_name(&a["node"])?;
                    let queued_name = early_name.as_ref().and_then(|(_, v)| v.as_str());
                    let name_str = if a["node"]["_default_name"] == true {
                        queued_name.or(received_name.as_deref())
                    } else {
                        received_name.as_deref().or(queued_name)
                    }.unwrap_or_else(|| default_instance_name(class_str));
                    let parent_str = record.get("parent")
                        .or_else(|| early_parent.as_ref().map(|(_, value)| value.as_ref()))
                        .and_then(|v| v.as_str().or_else(|| v["$ref"].as_str()));
                    let projected = shared.and_then(|v| v.lookup_node(id_str));
                    // Resolve alternate spellings before losing queue order.
                    // A create providing any spelling supersedes the whole set.
                    resolve_queued_aliases(&mut early, &a["node"], projected.as_ref());
                    // A projected create can omit fields sent before its record
                    // existed. Keep only those gaps, never shadow explicit nil.
                    early.retain(|key, _| {
                        a["node"]["properties"].get(*key).is_none()
                            && !projected.as_ref().is_some_and(|p| p.has_property(key))
                    });
                    let known_flag = create_attributes_known(&a["node"], projected.as_ref());
                    let default_attrs = a["node"]["attributes_origin"] == "constructor_default";
                    let mut attributes_known = known_flag.unwrap_or(false);
                    // A complete map supersedes all previous values, including
                    // keys absent from it. Partial maps only supersede named keys.
                    let attr_map = attr_map.filter(|_| default_attrs || !attributes_known);
                    if attributes_known && !default_attrs {
                        pending_attrs.clear();
                    }
                    let collection_tags_known = inherit_tags || create_tags_known(&a["node"], projected.as_ref());
                    let inherited = if inherit_tags && (default_tags || !projected.as_ref().is_some_and(|p|
                        p.raw().record_field("collection_tags_known") == Some(Json::Bool(true))
                    )) {
                        Some(validate_tags(queued_tags.and_then(Json::as_array).unwrap(), true)?)
                    } else { None };
                    let attrs_empty = record
                        .get("attributes")
                        .and_then(Json::as_object)
                        .is_none_or(JsonMap::is_empty);
                    let cleared_attributes = clears_shared_attributes(&a["node"], projected.as_ref());
                    let revs_empty = record
                        .get("property_revisions")
                        .and_then(Json::as_object)
                        .is_none_or(JsonMap::is_empty);
                    let tags_empty = record
                        .get("collection_tags")
                        .and_then(Json::as_array)
                        .is_none_or(Vec::is_empty);
                    let cleared_shared_tags = clears_shared_tags(&a["node"], projected.as_ref());

                    let is_new = !self.nodes.contains_key(id_str);
                    remember_node(&self.nodes, before_nodes, id_str);

                    if let Some(projected_node) = projected.as_ref().filter(|p| {
                        attrs_empty
                            && pending_attrs.is_empty()
                            && attr_map.is_none()
                            && early.is_empty()
                            && !cleared_attributes
                            && revs_empty
                            && tags_empty
                            && inherited.is_none()
                            && !cleared_shared_tags
                            && p.id() == id_str
                            && p.class_name() == class_str
                            && world_nodes::projected_name_matches(p, name_str)
                            && world_nodes::projected_parent_matches_opt(p, parent_str)
                    }) {
                        let flags = (1u8 << 1)
                            | (u8::from(attributes_known) << 2)
                            | (u8::from(collection_tags_known) << 3);
                        self.nodes.insert_projected_stub(projected_node.clone(), flags);
                        if is_new {
                            self.record_order(id_str);
                        }
                        continue;
                    }

                    let id = id_str.to_owned();
                    let class_name = class_str.to_owned();
                    let name = name_str.to_owned();
                    let parent = parent_str.map(str::to_owned);
                    let mut properties = if projected.is_some() {
                        JsonMap::new()
                    } else {
                        record
                            .get("properties")
                            .and_then(Json::as_object)
                            .cloned()
                            .unwrap_or_default()
                    };
                    let mut revisions = revisions_from_json(record.get("property_revisions"));
                    // A mass report and the inputs used to derive it can
                    // arrive on opposite sides of create. Date the fields in
                    // the create packet, without overriding explicit revisions
                    // or stamping later changes already in the shared view.
                    if !early.is_empty() && class_is_a(class_str, "BasePart") {
                        let mass_field = |key: &str| {
                            super::geometry::part_mass_properties::is_input(key)
                                || matches!(key, "AssemblyMass" | "AssemblyCenterOfMass" | "CenterOfMass" | "UnscaledCofm")
                        };
                        let assembly_input = |key: &str| matches!(key,
                            "Anchored" | "Massless" | "RootPriority" | "CFrame" | "ReplicationPV"
                            | "Position" | "Orientation" | "Rotation");
                        // Pose alone can expire the world-space center, not
                        // the mass. Only track these inputs for assembly reports.
                        let assembly = ["AssemblyMass", "AssemblyCenterOfMass"].iter().any(|key|
                            early.contains_key(*key) || record.get("properties").is_some_and(|p| p.get(*key).is_some()));
                        let relevant = |key: &str| mass_field(key) || (assembly && assembly_input(key));
                        if early.keys().any(|key| relevant(key)) {
                            if let Some(fields) = record.get("properties").and_then(Json::as_object) {
                                for key in fields.keys().filter(|key| relevant(key)) {
                                    if !revisions.contains_key(key)
                                        && !projected.as_ref().is_some_and(|p| p.revision(key).ok().flatten().is_some())
                                    {
                                        revisions.insert(key.clone(), action_sequence);
                                    }
                                }
                            }
                        }
                    }
                    // Queued fields carry their original sequence. A create
                    // often omits per-field revisions; its own motion values
                    // must still outrank older, differently named aliases.
                    if !early.is_empty()
                        && (early.contains_key("ReplicationPV") || properties.contains_key("ReplicationPV"))
                    {
                        for key in MOTION_FIELDS.into_iter().chain(["ReplicationPV", "Position", "Orientation", "Rotation"]) {
                            if properties.contains_key(key) && !revisions.contains_key(key) {
                                revisions.insert(key.to_owned(), action_sequence);
                            }
                        }
                    }
                    for (key, (seq, value)) in early {
                        revisions.insert(key.to_owned(), seq);
                        properties.insert(key.to_owned(), value.into_owned());
                    }
                    // The shared view may omit a pre-create motion packet.
                    // Keep only its derived fields not supplied by that view.
                    if properties.contains_key("ReplicationPV") {
                        normalize_initial_motion(&mut properties, &mut revisions)?;
                        if let Some(view) = &projected {
                            for key in MOTION_FIELDS {
                                if view.has_property(key) || view.property(key)?.is_some() {
                                    properties.remove(key);
                                    revisions.remove(key);
                                }
                            }
                        }
                    }
                    if projected.is_none() {
                        received_complete_create_defaults(record, &class_name, &mut properties);
                    }
                    let collection_tags = inherited.unwrap_or_else(|| create_tags(&a["node"], projected.as_ref()));
                    let mut attributes = create_attributes(&a["node"], projected.as_ref());
                    if attr_map.is_some() || !pending_attrs.is_empty() {
                        attributes_known = merge_early_attributes(&mut attributes, known_flag, default_attrs, attr_map,
                            pending_attrs.iter().map(|(&k, &(_, v))| (k, v)));
                        if attributes.len() > 1024 { return Err("attribute count limit exceeded".into()); }
                    }
                    let node = Node {
                        id: id.clone(),
                        class_name,
                        name,
                        parent,
                        destroyed: false,
                        parent_locked: false,
                        server_owned: true,
                        received_creation_complete: record.get("received_creation_complete")
                            == Some(&json!(true)),
                        attributes_known,
                        collection_tags_known,
                        projected,
                        data: crate::rust_host::world::NodeData {
                            properties: properties.into(),
                            local_overrides: Default::default(),
                            attributes: attributes.into(),
                            revisions,
                            local_revision: 0,
                            collection_tags,
                        }
                        .pack()
                        .or_else(|| (cleared_shared_tags || cleared_attributes).then(Box::default)),
                    };
                    self.nodes.insert(id, node);
                    if is_new {
                        self.record_order(id_str);
                    }
                }
                "set" | "set_property" => {
                    let id = required_string(a.get("id"), "set id")?;
                    let single_key = a
                        .get("property")
                        .or_else(|| a.get("key"))
                        .and_then(Json::as_str);
                    let single_val = if single_key.is_some() {
                        Some(a.get("value").ok_or("set value is missing")?)
                    } else {
                        None
                    };
                    let set_fields = a.get("fields").and_then(Json::as_object);

                    if !self.received_update_target(&id) {
                        if self.tolerate_unknown_sets {
                            let target_id = a["id"].as_str().unwrap();
                            if let Some(snapshot) = a.get("attribute_snapshot") {
                                validate_attribute_snapshot(snapshot)?;
                                staged_attrs.remove(target_id);
                                staged_maps.insert(target_id, (action_sequence, snapshot));
                            }
                            if let Some(snapshot) = a.get("tag_snapshot") {
                                let (known, _) = validate_tag_snapshot(snapshot)?;
                                staged_tags.insert(target_id, known.then_some((action_sequence, &snapshot["collection_tags"])));
                            }
                            let fields = staged.entry(target_id).or_default();
                            if let Some(map) = set_fields {
                                for (key, value) in map {
                                    fields.insert(key, (action_sequence, std::borrow::Cow::Borrowed(value)));
                                }
                            }
                            if let (Some(key), Some(value)) = (single_key, single_val) {
                                fields.insert(key, (action_sequence, std::borrow::Cow::Borrowed(value)));
                            }
                            queue_motion_samples(fields, action_sequence);
                            continue;
                        }
                        return Err("set references unknown node".to_string());
                    }

                    let projected = shared.and_then(|v| v.lookup_node(&id));
                    // Only skip spatial invalidation when every field is
                    // cosmetic. A set can carry a map and a single property.
                    let visual_only = (single_key.is_some() || set_fields.is_some_and(|m| !m.is_empty()))
                        && single_key.is_none_or(visual_part_property)
                        && set_fields.is_none_or(|m| m.keys().all(|key| visual_part_property(key)))
                        && !a.contains_key("attribute_snapshot") && !a.contains_key("tag_snapshot")
                        && self.nodes.class_name(&id).is_some_and(|c| class_is_a(c, "BasePart"));
                    // Fast path for live updates on untouched projected stubs: keep the
                    // entry as a 24-byte stub instead of expanding a full `Box<Node>`.
                    if a.get("attribute_snapshot").is_none() && a.get("tag_snapshot").is_none() {
                        if let Some(ref proj) = projected {
                            if !projected_has_non_empty_metadata(Some(proj)) {
                                if let Some(entry) = self.nodes.entry(&id) {
                                    if entry.is_stub() && !entry.is_parent_detached() {
                                        let class_name = entry.class_name();
                                        if class_name != "Motor6D"
                                            && !class_is_a(class_name, "Attachment")
                                        {
                                            let mut headers_match = true;
                                            let mut validate_pair = |k: &str,
                                                                     v: &Json|
                                             -> Result<
                                                (),
                                                String,
                                            > {
                                                if super::world_aliases::canonical_key(
                                                    class_name, k,
                                                )
                                                .is_some()
                                                {
                                                    validate_wire_alias_value(class_name, k, v)?;
                                                }
                                                if k == "Parent" {
                                                    let expected = ref_id(v);
                                                    if !world_nodes::projected_parent_matches_opt(
                                                        proj,
                                                        expected.as_deref(),
                                                    ) {
                                                        headers_match = false;
                                                    }
                                                } else if k == "Name" {
                                                    if let Some(s) = v.as_str() {
                                                        if !world_nodes::projected_name_matches(
                                                            proj, s,
                                                        ) {
                                                            headers_match = false;
                                                        }
                                                    }
                                                }
                                                Ok(())
                                            };
                                            if let Some(map) = set_fields {
                                                for (k, v) in map {
                                                    if single_key != Some(k.as_str()) {
                                                        validate_pair(k, v)?;
                                                    }
                                                }
                                            }
                                            if let (Some(k), Some(v)) = (single_key, single_val) {
                                                validate_pair(k, v)?;
                                            }
                                            if headers_match {
                                                remember_node(&self.nodes, before_nodes, &id);
                                                let motion_only = !visual_only
                                                    && (single_key.is_some() || set_fields.is_some_and(|m| !m.is_empty()))
                                                    && single_key.is_none_or(motion_part_property)
                                                    && set_fields.is_none_or(|m| m.keys().all(|key| motion_part_property(key)))
                                                    && class_is_a(class_name, "BasePart");
                                                self.nodes.update_stub_projected(&id, proj.clone(), visual_only, motion_only);
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    let owned_fields;
                    let fields: &JsonMap<String, Json> = match (set_fields, single_key, single_val)
                    {
                        (Some(map), None, _) => map,
                        (None, Some(k), Some(v)) => {
                            let mut m = JsonMap::new();
                            m.insert(k.to_owned(), v.clone());
                            owned_fields = m;
                            &owned_fields
                        }
                        (Some(map), Some(k), Some(v)) => {
                            let mut m = map.clone();
                            m.insert(k.to_owned(), v.clone());
                            owned_fields = m;
                            &owned_fields
                        }
                        (None, None, _) => {
                            static EMPTY_MAP: OnceLock<JsonMap<String, Json>> = OnceLock::new();
                            EMPTY_MAP.get_or_init(JsonMap::new)
                        }
                        _ => unreachable!(),
                    };

                    // This client's own poses (its character, parts it owns)
                    // are never replaced by a stray received ReplicationPV.
                    let keeps_local_pose =
                        fields.contains_key("ReplicationPV") && self.simulates_locally(&id);
                    remember_node(&self.nodes, before_nodes, &id);
                    // As for a stub: a received move of a part the client
                    // holds data for re-poses it in the caches.
                    let motion_only = !visual_only
                        && !fields.is_empty()
                        && fields.keys().all(|key| motion_part_property(key))
                        && self.nodes.class_name(&id).is_some_and(|class| class_is_a(class, "BasePart"));
                    let node = if visual_only {
                        self.nodes.visual_node_mut(&id)
                    } else if motion_only {
                        self.nodes.motion_node_mut(&id)
                    } else {
                        self.nodes.get_mut(&id)
                    }.unwrap();
                    super::movement::clear_received_attachment_overrides(
                        node,
                        fields,
                        action_sequence,
                    )?;
                    super::movement::remember_received_motor(node, fields, action_sequence, keeps_local_pose);
                    if node.class_name == "RocketPropulsion" && self.rocket_arrivals.contains(&id)
                        && fields.iter().any(|(key,value)| rocket_rearm_key(key)
                            && !node_property(node,key).map_or_else(
                                || match key.as_str() {
                                    "Target" => value.is_null(),
                                    "TargetOffset" => attribute_value_eq(value,&json!({"$vector3":[0,0,0]})),
                                    _ => value.as_bool() == Some(false),
                                },
                                |old| attribute_value_eq(&old,value)))
                    {
                        rearm_rockets.push(a["id"].as_str().unwrap());
                    }
                    if let Some(ref projected) = projected {
                        node.projected = Some(projected.clone());
                    }
                    for (key, value) in fields {
                        let alias = super::world_aliases::canonical_key(&node.class_name, key);
                        if alias.is_some() {
                            validate_wire_alias_value(&node.class_name, key, value)?;
                        }
                        if key == "Parent" {
                            node.parent = ref_id(value);
                        } else if key == "Name" {
                            if let Some(s) = value.as_str() {
                                node.name = s.into();
                            }
                        }
                        if !(keeps_local_pose && key == "ReplicationPV") {
                            clear_received_property_override(node, key);
                        }
                        if projected.is_some() {
                            if node.data.is_some() {
                                for &(class, keys) in received_field_aliases(&node.class_name) {
                                    if node.revisions.is_empty() { break; }
                                    if keys.contains(&key.as_str()) && class_is_a(&node.class_name, class) {
                                        for &other in keys {
                                            if other != key && node.revisions.remove(other).is_some() {
                                                node.properties.remove(other);
                                            }
                                        }
                                    }
                                }
                                if node.revisions.contains_key(key) {
                                    node.properties.remove(key);
                                }
                                node.revisions.remove(key);
                            }
                            compact_node_data(node);
                        } else {
                            node.properties.insert(key.clone(), value.clone());
                            node.revisions.insert(key.clone(), action_sequence);
                        }
                    }
                    // A later projected PV replaces queued fallback fields
                    // even though their individual names aren't in this row.
                    // Keep velocities when the new packet carries only a frame.
                    if let Some(view) = projected.as_ref().filter(|_| {
                        fields.contains_key("ReplicationPV") && !node.revisions.is_empty()
                    }) {
                        for key in MOTION_FIELDS {
                            if node.revisions.contains_key(key) && node.properties.local(key).is_some()
                                && (view.has_property(key) || view.property(key)?.is_some())
                            {
                                node.properties.remove(key);
                                node.revisions.remove(key);
                            }
                        }
                        compact_node_data(node);
                    }
                    if projected.is_none() && !keeps_local_pose {
                        if let Some(pv) = fields.get("ReplicationPV") {
                            apply_received_motion(node, pv, action_sequence)?;
                        }
                    }
                    if let Some(snapshot) = a.get("attribute_snapshot") {
                        let (attrs, known) = validate_attribute_snapshot(snapshot)?;
                        if !attrs.is_empty()
                            || node.data.is_some()
                            || projected_has_non_empty_metadata(node.projected.as_ref())
                        {
                            node.attributes = attrs.clone().into();
                        }
                        node.attributes_known = known;
                    }
                    if let Some(snapshot) = a.get("tag_snapshot") {
                        let (known, validated) = validate_tag_snapshot(snapshot)?;
                        if !validated.is_empty()
                            || node.data.is_some()
                            || projected_has_non_empty_metadata(node.projected.as_ref())
                        {
                            node.collection_tags = validated;
                        }
                        node.collection_tags_known = known;
                    }
                    compact_node_data(node);
                }
                "attribute" => {
                    let id = required_string(a.get("id"), "attribute id")?;
                    let update = a
                        .get("attribute_update")
                        .and_then(Json::as_object)
                        .ok_or("attribute update is missing")?;
                    let key = required_string(update.get("name"), "attribute name")?;
                    if !self.received_update_target(&id) {
                        if self.tolerate_unknown_sets {
                            if update.get("known").and_then(Json::as_bool) == Some(true)
                                && !update.contains_key("value")
                            {
                                return Err("known attribute update value is missing".into());
                            }
                            // Retain unknown updates too: they cancel a previously
                            // known value, unlike an explicit, known nil.
                            staged_attrs.entry(a["id"].as_str().unwrap()).or_default()
                                .insert(update["name"].as_str().unwrap(), (action_sequence, &a["attribute_update"]));
                            continue;
                        }
                        return Err("attribute update references unknown node".into());
                    }
                    remember_node(&self.nodes, before_nodes, &id);
                    // An untouched received record reads its attributes from the
                    // shared record. When that record already holds this exact
                    // value, refreshing the stub's handle is the whole update;
                    // expanding it into a full node would keep a private copy
                    // of every attribute forever.
                    let projected = shared.and_then(|v| v.lookup_node(&id));
                    if let (Some(proj), true) =
                        (&projected, update.get("known").and_then(Json::as_bool) == Some(true))
                    {
                        let untouched = self
                            .nodes
                            .entry(&id)
                            .is_some_and(|entry| entry.is_stub() && !entry.is_parent_detached());
                        if untouched
                            && update.get("value").is_some_and(|value| {
                                proj.raw().metadata_field("attributes", &key).as_ref() == Some(value)
                            })
                        {
                            self.nodes.update_stub_projected(&id, proj.clone(), false, false);
                            continue;
                        }
                    }
                    let node = self.nodes.get_mut(&id).unwrap();
                    if let Some(projected) = shared.and_then(|v| v.lookup_node(&id)) {
                        node.projected = Some(projected);
                    }
                    let known = update.get("known").and_then(Json::as_bool).unwrap_or(false);
                    if known {
                        let value = update
                            .get("value")
                            .cloned()
                            .ok_or("known attribute update value is missing")?;
                        if !node.attributes.contains_key(&key)
                            && (!value.is_null() || !node.attributes_known)
                            && node.attributes.len() >= 1024
                        {
                            return Err("attribute count limit exceeded".into());
                        }
                        if value.is_null() && node.attributes_known {
                            // A complete map represents nil by absence. Only
                            // partial maps need an explicit known-nil entry.
                            if node.attributes.contains_key(&key) {
                                node.attributes.remove(&key);
                                compact_node_data(node);
                            }
                        } else {
                            node.attributes.insert(key, value);
                        }
                    } else {
                        if node.data.is_some() {
                            node.attributes.remove(&key);
                        }
                        node.attributes_known = false;
                        compact_node_data(node);
                    }
                    // A known single key does not establish that the entire
                    // attribute map was replicated. Only a full snapshot does.
                }
                "set_tags" => {
                    let id = required_string(a.get("id"), "tag update id")?;
                    let tags = a
                        .get("tags")
                        .and_then(Json::as_array)
                        .ok_or("tag update list is missing")?;
                    let validated = validate_tags(tags, true)?;
                    if !self.received_update_target(&id) {
                        if self.tolerate_unknown_sets {
                            staged_tags.insert(a["id"].as_str().unwrap(), Some((action_sequence, &a["tags"])));
                        }
                        continue;
                    }
                    remember_node(&self.nodes, before_nodes, &id);
                    let Some(node) = self.nodes.get_mut(&id) else {
                        continue;
                    };
                    if let Some(projected) = shared.and_then(|v| v.lookup_node(&id)) {
                        node.projected = Some(projected);
                    }
                    if !validated.is_empty()
                        || node.data.is_some()
                        || projected_has_non_empty_metadata(node.projected.as_ref())
                    {
                        node.collection_tags = validated;
                    }
                    node.collection_tags_known = true;
                    compact_node_data(node);
                }
                "remove" | "destroy" => {
                    services_might_change = true;
                    let roots = if let Some(id) = a.get("id").and_then(Json::as_str) {
                        vec![id.to_owned()]
                    } else if let Some(ids) = a.get("ids").and_then(Json::as_array) {
                        ids.iter()
                            .filter_map(Json::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    } else {
                        return Err("destroy action ids are missing".into());
                    };
                    // The provisional root survives a received root teardown.
                    // Move engine services out before collecting descendants;
                    // explicitly removed services still follow normal destruction.
                    if roots.iter().any(|id| self.nodes.class_name(id) == Some("DataModel"))
                        && self.nodes.is_live(SNAPSHOT_ROOT)
                        && !roots.iter().any(|id| id == SNAPSHOT_ROOT)
                    {
                        for id in self.services.values() {
                            if self.nodes.server_owned(id) != Some(false) || roots.contains(id) {
                                continue;
                            }
                            if self.nodes.live_parent_str(id).is_some_and(|parent|
                                self.nodes.class_name(&parent) == Some("DataModel")
                                && roots.iter().any(|root| root == &*parent))
                            {
                                remember_node(&self.nodes, before_nodes, id);
                                self.nodes.get_mut(id).unwrap().parent = Some(SNAPSHOT_ROOT.into());
                            }
                        }
                    }
                    let removal_roots: std::collections::HashSet<String> =
                        roots.iter().cloned().collect();
                    let mut pending = roots;
                    for id in &pending {
                        staged.remove(id.as_str());
                        staged_tags.remove(id.as_str());
                        staged_attrs.remove(id.as_str());
                        staged_maps.remove(id.as_str());
                        if self.pending_sets.by_id.contains_key(id.as_str()) || self.queued_tags(id).is_some()
                            || self.queued_attribute_map(id).is_some()
                            || self.pending_attributes.by_id.contains_key(id.as_str())
                        {
                            consumed.insert(id.clone());
                        }
                    }
                    let mut selected: Vec<String> = Vec::with_capacity(pending.len());
                    let mut seen: Option<std::collections::HashSet<String>> =
                        (pending.len() > 1).then(std::collections::HashSet::new);
                    while let Some(id) = pending.pop() {
                        if let Some(ref mut seen_set) = seen {
                            if !seen_set.insert(id.clone()) {
                                continue;
                            }
                        }
                        if !self.nodes.contains_key(&id) {
                            continue;
                        }
                        let kids = self.nodes.children(&id, &self.node_order);
                        if !kids.is_empty() && seen.is_none() {
                            let mut set = std::collections::HashSet::with_capacity(kids.len() + 2);
                            for prev in &selected {
                                set.insert(prev.clone());
                            }
                            set.insert(id.clone());
                            seen = Some(set);
                        }
                        selected.push(id);
                        pending.extend(kids);
                        if selected.len() > 400_000 {
                            return Err("destroy subtree limit exceeded".into());
                        }
                    }
                    super::gui::layout_memory::before_removal(
                        self,
                        selected.iter().map(String::as_str),
                    );
                    for id in selected {
                        remember_node(&self.nodes, before_nodes, &id);
                        if let Some(parent) = self.nodes.parent(&id).flatten() {
                            let root = removal_roots.contains(&id);
                            self.received_removal_parents.push((action_sequence, id.clone(), parent, root));
                        }
                        if self
                            .nodes
                            .class_name(&id)
                            .is_some_and(super::assembly_history::history_joint)
                        {
                            let shared = self
                                .nodes
                                .shared_id(&id)
                                .unwrap_or_else(|| Arc::from(id.as_str()));
                            self.assembly_history
                                .confirm_removed(shared, action_sequence);
                        }
                        if !self.nodes.destroy_stub_in_place(&id) {
                            if let Some(node) = self.nodes.get_mut(&id) {
                                node.destroyed = true;
                                node.parent = None;
                                node.local_overrides.insert("Parent".into(), Json::Null);
                            }
                        }
                    }
                }
                "event" => {
                    required_string(a.get("id"), "event id")?;
                    required_string(a.get("name"), "event name")?;
                    if !a.get("arguments").is_some_and(Json::is_array) {
                        return Err("event arguments must be an array".into());
                    }
                }
                other => return Err(format!("unsupported world delta action {other:?}")),
            }
        }
        self.sequence = target;
        self.note_snapshot_write();
        self.snapshot["sequence"] = json!(target);
        for (key, value) in root {
            if matches!(key.as_str(), "actions" | "sequence" | "version" | "delta") {
                continue;
            }
            // Both load milestones are one-way within this world. Teleports
            // start a fresh snapshot; an update cannot unload this one.
            if matches!(key.as_str(), "initial_replication_complete" | "replicated_first_complete")
                && self.snapshot.get(key).is_some_and(|old| old == true)
            {
                continue;
            }
            if key == "services" {
                before_services.get_or_insert_with(|| self.services.clone());
                if let Some(services) = value.as_object() {
                    for (name, value) in services {
                        if value.is_null() {
                            self.services.remove(name);
                            continue;
                        }
                        let id = value
                            .as_str()
                            .ok_or("delta service reference must be a node ID or null")?;
                        let game_id = world_globals::preferred_game(self)
                            .ok_or("delta DataModel is unavailable")?;
                        if !self.nodes.contains_key(id) {
                            return Err("delta service reference is invalid".into());
                        }
                        remember_node(&self.nodes, before_nodes, id);
                        let service = self
                            .nodes
                            .get_mut(id)
                            .ok_or("delta service reference is invalid")?;
                        if service.destroyed
                            || service.class_name != name.as_str()
                            || id == game_id.as_str()
                        {
                            return Err("delta service reference is invalid".into());
                        }
                        if service.parent.is_none() {
                            service.parent = Some(game_id);
                        }
                        self.services.insert(name.clone(), id.to_owned());
                    }
                }
            }
            if key == "script_sources" {
                super::lifecycle::apply_catalog_update(&mut self.script_catalog, value).map_err(|e| e.to_string())?;
                continue;
            }
            if key == "session_stats" && value.get("render_observed").is_none() {
                if let Some(render) = self.snapshot.get(key).and_then(|s| s.get("render_observed")).cloned() {
                    let mut stats = value.as_object().cloned().unwrap_or_default();
                    stats.insert("render_observed".into(), render);
                    self.snapshot.insert(key.clone(), Json::Object(stats));
                    continue;
                }
            }
            self.snapshot.insert(key.clone(), value.clone());
        }
        // Keep early engine services and their listeners when a projected
        // snapshot gains its real root. Do not override explicit server parents.
        if received_game && self.nodes.is_live(world_globals::SNAPSHOT_ROOT) {
            if let Some(game) = world_globals::preferred_game(self)
                .filter(|id| id != world_globals::SNAPSHOT_ROOT)
            {
                for id in self.services.values() {
                    if self.nodes.server_owned(id) == Some(false)
                        && self.nodes.live_parent_str(id).as_deref() == Some(world_globals::SNAPSHOT_ROOT)
                    {
                        if let Some(node) = self.nodes.get_mut(id) {
                            node.parent = Some(game.clone());
                            adopted.push(id.clone());
                        }
                    }
                }
            }
        }
        if services_might_change && !self.services.is_empty() {
            let nodes = &self.nodes;
            self.services.retain(|name, id| {
                nodes.is_live(id) && nodes.class_name(id) == Some(name.as_str())
            });
        }
        if let Some(display) = display {
            self.note_snapshot_write();
            self.snapshot["display"] = display;
        }
        for id in consumed {
            self.pending_sets.remove(&id);
            self.pending_tags.remove(&id);
            self.pending_attributes.remove(&id);
            self.pending_attribute_maps.remove(&id);
        }
        for (id, update) in staged_tags {
            self.pending_tags.remove(id);
            if let Some((seq, tags)) = update {
                self.pending_tags.insert_new(id, "", seq, tags);
            }
        }
        self.pending_sets.replace_fields(staged);
        for (id, (seq, map)) in staged_maps {
            self.pending_attributes.remove(id);
            self.pending_attribute_maps.remove(id);
            self.pending_attribute_maps.insert_new(id, "", seq, map);
        }
        self.pending_attributes.replace_fields(staged_attrs);
        let mut queues = [&mut self.pending_sets, &mut self.pending_tags, &mut self.pending_attributes,
            &mut self.pending_attribute_maps];
        while queues.iter().map(|q| q.bytes).sum::<usize>() > PendingSets::LIMIT
            || queues.iter().map(|q| q.order.len()).sum::<usize>() > 20_000 {
            queues.iter_mut().filter(|q| !q.order.is_empty())
                .min_by_key(|q| q.order.first().unwrap().0).unwrap().evict_oldest();
        }
        // A rejected batch must not rearm an already delivered arrival.
        for id in rearm_rockets { self.rocket_arrivals.remove(id); }
        Ok(())
    }

    // Streaming retains tombstones for outstanding handles. An update for
    // a removed ID must not mutate that record or depend on GC timing.
    fn received_update_target(&self, id: &str) -> bool {
        if self.tolerate_unknown_sets { self.nodes.is_live(id) } else { self.nodes.contains_key(id) }
    }

    pub(super) fn queued_properties(&self, id: &str) -> impl Iterator<Item = (&str, (u64, &Json))> {
        self.pending_sets.by_id.get(id).into_iter().flatten()
            .map(|(name, update)| (name.as_ref(), (update.sequence, update.value.as_ref())))
    }

    pub(super) fn queued_tags(&self, id: &str) -> Option<&Json> {
        Some(self.pending_tags.by_id.get(id)?.get("")?.value.as_ref())
    }

    pub(super) fn queued_attribute_map(&self, id: &str) -> Option<&Json> {
        Some(self.pending_attribute_maps.by_id.get(id)?.get("")?.value.as_ref())
    }

    pub(super) fn queued_attribute(&self, id: &str, key: &str) -> Option<&Json> {
        Some(self.pending_attributes.by_id.get(id)?.get(key)?.value.as_ref())
    }

    pub(super) fn queued_attributes(&self, id: &str) -> impl Iterator<Item = (&str, &Json)> {
        self.pending_attributes.by_id.get(id).into_iter().flatten()
            .map(|(name, update)| (name.as_ref(), update.value.as_ref()))
    }
}

fn remember_node(
    nodes: &NodeMap,
    before: &mut HashMap<String, world_nodes::SavedEntry>,
    id: &str,
) {
    if !before.contains_key(id) {
        before.insert(id.to_owned(), nodes.save_entry(id));
    }
}

fn required_string(value: Option<&Json>, what: &str) -> Result<String, String> {
    value
        .and_then(Json::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("{what} must be a string"))
}

fn validate_wire_alias_value(
    class_name: &str,
    wire_key: &str,
    value: &Json,
) -> Result<(), String> {
    if wire_key == "Color3uint8" {
        if let Some(channels) = value.get("$color3").and_then(Json::as_array) {
            if channels.len() != 3
                || channels.iter().any(|channel| {
                    channel
                        .as_f64()
                        .is_none_or(|n| !n.is_finite() || !(0.0..=1.0).contains(&n))
                })
            {
                return Err("received Color3uint8 component is out of range".into());
            }
        }
    }
    let _ = super::world_aliases::from_wire(class_name, wire_key, value)?;
    Ok(())
}

fn local_instance_id(namespace: &str, counter: u64) -> String {
    format!("{namespace}:{counter}")
}

fn allocate_local_instance_id(world: &mut World) -> mlua::Result<String> {
    loop {
        let id = local_instance_id(&world.local_namespace, world.next_local_id);
        world.next_local_id = world
            .next_local_id
            .checked_add(1)
            .ok_or_else(|| mlua::Error::RuntimeError("local instance ID exhausted".into()))?;
        if !world.nodes.contains_key(&id) {
            return Ok(id);
        }
    }
}

pub(super) fn ref_id(value: &Json) -> Option<String> {
    value.as_str().map(ToOwned::to_owned).or_else(|| {
        value
            .get("$ref")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned)
    })
}

fn validate_attribute_snapshot(snapshot: &Json) -> Result<(&JsonMap<String, Json>, bool), String> {
    let attrs = snapshot.get("attributes").and_then(Json::as_object)
        .ok_or("attribute snapshot values must be an object")?;
    if attrs.len() > 1024 { return Err("attribute count limit exceeded".into()); }
    let known = snapshot.get("attributes_known").and_then(Json::as_bool)
        .ok_or("attribute snapshot known flag is missing")?;
    Ok((attrs, known))
}

// A complete create wins outright. A partial create wins by key, followed
// by individual edits since the last snapshot, then the snapshot itself.
pub(super) fn merge_early_attributes<'a>(
    values: &mut JsonMap<String, Json>, flag: Option<bool>, default_attrs: bool, snapshot: Option<&Json>,
    edits: impl Iterator<Item = (&'a str, &'a Json)>,
) -> bool {
    if flag == Some(true) && !default_attrs { return true; }
    let mut known = early_attributes_known(flag, default_attrs, snapshot);
    let base = snapshot.and_then(|s| s["attributes"].as_object());
    let mut removed = std::collections::HashSet::new();
    for (key, update) in edits {
        if values.contains_key(key) { continue; }
        if update["known"] == true {
            values.insert(key.to_owned(), update["value"].clone());
        } else {
            known = false;
            if base.is_some() { removed.insert(key); }
        }
    }
    if let Some(base) = base {
        for (key, value) in base {
            if !removed.contains(key.as_str()) && !values.contains_key(key) {
                values.insert(key.clone(), value.clone());
            }
        }
    }
    if known { values.retain(|_, value| !value.is_null()); }
    known
}

// An empty constructor map is a complete baseline only when no snapshot arrived.
pub(super) fn early_attributes_known(flag: Option<bool>, default_attrs: bool, snapshot: Option<&Json>) -> bool {
    if default_attrs {
        snapshot.is_none_or(|s| s["attributes_known"] == true)
    } else {
        flag.unwrap_or_else(|| snapshot.is_some_and(|s| s["attributes_known"] == true))
    }
}

fn validate_tag_snapshot(snapshot: &Json) -> Result<(bool, Vec<String>), String> {
    let tags = snapshot.get("collection_tags").and_then(Json::as_array)
        .ok_or("collection tag snapshot values must be an array")?;
    let known = snapshot.get("collection_tags_known").and_then(Json::as_bool).unwrap_or(true);
    Ok((known, validate_tags(tags, known)?))
}

fn validate_tags(values: &[Json], known: bool) -> Result<Vec<String>, String> {
    if values.len() > 256 {
        return Err("instance tag limit exceeded".into());
    }
    let mut tags = values
        .iter()
        .map(|value| {
            let tag = value
                .as_str()
                .ok_or_else(|| "collection tag must be a string".to_owned())?;
            if tag.is_empty() || tag.len() > 65_536 || tag.contains('\0') {
                return Err("invalid collection tag".to_owned());
            }
            Ok(tag.to_owned())
        })
        .collect::<Result<Vec<_>, String>>()?;
    if !known && !tags.is_empty() {
        return Err("unknown tag state cannot contain values".into());
    }
    tags.sort();
    if tags.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err("duplicate collection tag".into());
    }
    Ok(tags)
}

/// `node_property(node, key) == Some(value)`, without copying a script-set value.
pub(crate) fn node_property_is(node: &Node, key: &str, value: &Json) -> bool {
    node.local_overrides.matches(key, value)
        .unwrap_or_else(|| node_property(node, key).as_ref() == Some(value))
}

pub(crate) fn node_property(node: &Node, key: &str) -> Option<Json> {
    if let Some(value) = node.local_overrides.get(key) {
        return Some(value.clone());
    }
    if matches!(key, "Position" | "Orientation" | "Rotation")
        && class_is_a(&node.class_name, "BasePart")
    {
        if let Some(cf) = super::movement::local_alias_frame(node, node.projected.as_ref(), key) {
            return super::movement::part_alias_from_frame(cf, key).ok();
        }
    }
    if let Some(value) = super::movement::received_joint_property(node, key) {
        return Some(value);
    }
    match key {
        "Name" => return Some(json!(node.name)),
        "ClassName" => return Some(json!(node.class_name)),
        "Parent" => {
            return Some(
                node.parent
                    .as_ref()
                    .map(|id| json!({"$ref":id}))
                    .unwrap_or(Json::Null),
            );
        }
        _ => {}
    }
    if let Some(projected) = &node.projected {
        return projected.property(key).ok().flatten().or_else(|| {
            (!projected.has_property(key)).then(|| node.properties.local(key).cloned()).flatten()
        });
    }
    node.properties.get(key).cloned()
}

pub(crate) fn attribute_value_eq(left: &Json, right: &Json) -> bool {
    match (left, right) {
        (Json::Number(a), Json::Number(b)) => a.as_f64() == b.as_f64(),
        (Json::Array(a), Json::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| attribute_value_eq(a, b))
        }
        (Json::Object(a), Json::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, value)| {
                    b.get(key)
                        .is_some_and(|other| attribute_value_eq(value, other))
                })
        }
        _ => left == right,
    }
}

/// Apply a receipt and then publish its local event effects only after the
/// world borrow has been released. The state update itself is transactional.
pub fn apply_delta_with_lua(
    lua: &Lua,
    ctx: &WorldRef,
    delta: &Json,
    shared: Option<&SharedProjectedWorldView>,
) -> mlua::Result<()> {
    let actions = delta
        .get("actions")
        .and_then(Json::as_array)
        .ok_or_else(|| mlua::Error::RuntimeError("world delta actions must be an array".into()))?;
    // What the receipt's events queue is received work (`scheduler::receipt_scope`).
    let _receipt = super::scheduler::receipt_scope(lua);
    super::removal_view::prune(lua);
    let starting_sequence = ctx.borrow().sequence;
    let camera_before = super::camera::observe_delta(ctx, delta);
    let (previous_player, previously_loaded, first_ready) = {
        let world = ctx.borrow();
        (
            super::services::live_local_player(&world).map(str::to_owned),
            world.snapshot["initial_replication_complete"]
                .as_bool()
                .unwrap_or(false),
            super::lifecycle::replicated_first_ready(&world),
        )
    };
    let joint_registration =
        super::movement::before_received_joint_poses(lua, ctx, actions, starting_sequence)?;
    let mut early = EarlyFields::default();
    let mut hierarchy_events =
        super::hierarchy_events::prepare_received(lua, ctx, actions, Some(starting_sequence), &mut early)?;
    let mut health_events = super::humanoid_health::prepare(ctx, actions, Some(starting_sequence), &early, &hierarchy_events);
    let mut state_events = super::humanoid_state::prepare(ctx, actions, Some(starting_sequence), &early, &hierarchy_events, &mut health_events)?;
    let mut property_events =
        super::property_events::prepare_received(lua, ctx, actions, Some(starting_sequence), &hierarchy_events);
    let binding = delta.get("local_player").map_or(previous_player.as_deref(), Json::as_str);
    let defaults = binding_defaults(lua, ctx, binding, property_events.changed_session_ids());
    let mut player_events =
        super::player_lifecycle::prepare(lua, ctx, actions, Some(starting_sequence), shared, &early,
            delta["services"]["Players"].as_str());
    let mut collection_events =
        super::collection_events::prepare_received(ctx, actions, Some(starting_sequence), shared, &early.parents, &hierarchy_events);
    let mut attribute_events =
        super::attribute_events::prepare_received(ctx, actions, Some(starting_sequence), &hierarchy_events);
    drop(early);
    let seats = super::seats::prepare(lua, ctx, actions, starting_sequence, &hierarchy_events);
    let wiring = super::audio_wiring::before_delta(lua, ctx, actions, starting_sequence);
    let mut custom = super::custom_events::Replay::prepare(lua, ctx, actions, starting_sequence);
    let mut destroyed_nodes = Vec::new();
    let collision = super::avatar_collision::prepare(lua,ctx,actions,starting_sequence);
    let mut adopted = Vec::new();
    // ClassName is immutable. A create that changes it replaces the object,
    // unlike a same-class refresh. Don't disturb listeners on rejected deltas.
    let replaced = {
        let world = ctx.borrow();
        actions.iter().filter_map(|a| {
            if a["kind"] != "create" || a["sequence"].as_u64()? <= starting_sequence {
                return None;
            }
            let id = a["node"]["id"].as_str()?;
            let old = world.nodes.live_class_name(id)?;
            (old != a["node"]["class_name"].as_str()?
                && super::signals::has_instance_signals(lua, ctx, id)).then_some(id)
        }).collect::<std::collections::HashSet<_>>()
    };
    let prior_joint_revision = ctx.borrow().joint_topology_revision;
    ctx.borrow_mut()
        .apply_delta_collecting_services(delta, shared, &mut adopted)
        .map_err(mlua::Error::RuntimeError)?;
    let mut removal_parents: HashMap<u64, Vec<(String, String, bool)>> = HashMap::new();
    let removed = std::mem::take(&mut ctx.borrow_mut().received_removal_parents);
    // Only Immediate delivery runs a removal's handlers inside the
    // unparenting; Deferred (and AncestryDeferred, kept fully deferred) runs
    // them after Destroy has taken the subtree apart, as Rove does.
    if !removed.is_empty() && super::immediate_signals::signal_behavior(ctx).immediate() {
        for (sequence, id, parent, root) in removed {
            removal_parents.entry(sequence).or_default().push((id, parent, root));
        }
    }
    for id in replaced {
        super::signals::detach_replaced(lua, ctx, id)?;
    }
    super::signals::reopen_created(lua, ctx, actions.iter().filter_map(|a| {
        if a["kind"] == "create" && a["sequence"].as_u64()? > starting_sequence {
            a["node"]["id"].as_str()
        } else { None }
    }));
    super::services::player_stream::received_settings(
        lua, ctx, delta, actions, starting_sequence, previous_player.as_deref(),
    );
    adopted.retain(|id| !ctx.borrow().nodes.live_parent_str(id)
        .is_some_and(|p| hierarchy_events.finish_service_move(id, &p)));
    super::frame_phases::local_physics::received_bindings(lua, ctx, actions, starting_sequence, &hierarchy_events);
    // Another receipt can split these assemblies before any solver step or
    // getter. Retire internal readings at commit, never on rejected updates.
    if ctx.borrow().joint_topology_revision != prior_joint_revision {
        super::frame_phases::local_physics::rigid_joined(lua, ctx);
    }
    if let Some(receipt) = collision {
        receipt.commit(lua,ctx,&mut property_events)?;
    }
    player_events.commit(ctx, actions);
    live_collections::refresh(lua, ctx)?;
    super::geometry::mass_events::synchronize(lua, ctx, &property_events)?;
    super::curves::cleanup_received(ctx);
    super::camera::refresh_after_delta(lua, ctx, delta, camera_before)?;
    resolve_instance_handle_waiters(lua, ctx)?;
    let game = world_globals::refresh(
        lua,
        ctx,
        Some(starting_sequence),
        actions.iter().any(|action| {
            action["sequence"].as_u64().unwrap_or(0) > starting_sequence
                && matches!(
                    action["kind"].as_str(),
                    Some("create" | "remove" | "destroy")
                )
        }),
    )?;
    let (player_changed, loaded) = {
        let world = ctx.borrow();
        (
            super::services::live_local_player(&world) != previous_player.as_deref(),
            world.snapshot["initial_replication_complete"]
                .as_bool()
                .unwrap_or(false),
        )
    };
    if player_changed {
        fire_local_player_changed(lua, ctx)?;
    }
    publish_binding_defaults(lua, ctx, defaults)?;
    if loaded && (!previously_loaded || player_changed) {
        notify_inferred_presence(lua, ctx, previous_player.as_deref(), previously_loaded)?;
    }
    if !first_ready {
        fire_replicated_first(lua, ctx)?;
    }
    if loaded && !previously_loaded {
        if let Some(id) = game {
            fire_loaded(lua, ctx, &id)?;
        }
    }
    // Sounds a removal or a new SoundId unloads signal before the packet's
    // own events (IsLoaded before SoundId or Parent, as a script's write).
    super::playback::sound_loading::received(lua, ctx, actions, starting_sequence)?;

    for (action_index, action) in actions.iter().enumerate() {
        let sequence = action.get("sequence").and_then(Json::as_u64).unwrap_or(0);
        if sequence <= starting_sequence {
            continue;
        }
        if previously_loaded && action["kind"] == "create" && action["node"]["class_name"] == "Explosion" {
            if let Some(id) = action["node"]["id"].as_str() {
                super::geometry::explosion::received(lua,ctx,id);
            }
        }
        let removal = removal_parents.remove(&sequence).map(|removed| super::removal_view::begin(lua, removed));
        player_events.publish(lua, ctx, action_index)?;
        collection_events.publish(lua, ctx, action_index)?;
        attribute_events.publish(lua, ctx, action_index)?;
        let destroyed = hierarchy_events.publish(lua, ctx, action_index)?;
        if let Some(replay) = &mut custom {
            replay.publish(lua, ctx, action, &destroyed)?;
        }
        property_events.publish(lua, ctx, action_index)?;
        health_events.publish(lua, ctx, action_index)?;
        state_events.publish(lua, ctx, action_index)?;
        if removal.is_some() {
            super::removal_view::finish(lua);
        }
        for id in &destroyed {
            cleanup_received_destruction(lua, ctx, id);
        }
        destroyed_nodes.extend(destroyed);
    }
    publish_service_adoptions(lua, ctx, adopted)?;
    super::movement::received_joint_poses(
        lua,
        ctx,
        actions,
        starting_sequence,
        joint_registration,
    )?;
    super::seats::after_delta(lua, ctx, actions, starting_sequence, seats)?;
    super::audio_wiring::publish(lua, ctx, wiring)?;
    let result = refresh_derived_properties(lua);
    super::gc_pacing::note_removed(lua, destroyed_nodes.len());
    for id in &destroyed_nodes {
        ctx.borrow_mut().nodes.compact_destroyed(id);
    }
    result
}

fn action_topology_fields(action: &Json) -> bool {
    action["fields"].as_object().is_some_and(|fields| {
        fields.keys().any(|key| joint_topology_property(key))
    }) || action["property"]
        .as_str()
        .or_else(|| action["key"].as_str())
        .is_some_and(joint_topology_property)
}

/// Whether a script's local write of `key` on `id` (already applied) can change which
/// scripts run: only writes to a script or an Actor, or moving a subtree that holds
/// one. Games that create, decorate and parent parts every frame (the sUNC place)
/// made every runnable cache and the Actor list rebuild each frame.
fn local_change_affects_runnable(world: &World, id: &str, key: &str) -> bool {
    match world.nodes.class_name(id) {
        None | Some("LocalScript" | "Script" | "Actor") => true,
        Some(_) if key != "Parent" => false,
        // A large subtree is assumed to hold one rather than walked on every move.
        Some(_) => indexed_subtree(world, id, 256).is_none_or(|ids| {
            ids.iter().any(|child| {
                child != id
                    && world
                        .nodes
                        .class_name(child)
                        .is_none_or(|class| matches!(class, "LocalScript" | "Script" | "Actor"))
            })
        }),
    }
}

fn action_affects_actor_runnable(action: &Json) -> bool {
    if matches!(action["kind"].as_str(), Some("create" | "remove" | "destroy")) {
        return true;
    }
    const KEYS: &[&str] = &["Parent", "Disabled", "Enabled", "RunContext", "Source"];
    action["fields"].as_object().is_some_and(|fields| {
        fields.keys().any(|key| KEYS.contains(&key.as_str()))
    }) || action["property"]
        .as_str()
        .or_else(|| action["key"].as_str())
        .is_some_and(|key| KEYS.contains(&key))
}

#[cfg(test)]
thread_local! {
    /// Full Actor fork rebuilds (`merge_root_nodes`) on this thread.
    pub(crate) static FULL_ACTOR_MERGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Why an Actor fork refresh rebuilt the fork from root instead of merging
/// only the instances either side changed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ActorRebuildReason {
    /// The fork's first refresh (or one after its state was dropped).
    First,
    /// The fork was last refreshed from another root world.
    RootWorld,
    /// Root's order was renumbered (destroyed instances forgotten, the
    /// DataModel's children ranked, a rejected receipt rolled back).
    RootOrderRenumbered,
    RootOrderShrank,
    /// The fork's own order was renumbered or shrank.
    OwnOrderChanged,
    /// Too many detached or fork-parented instances remembered.
    Entries,
    /// Root's change log no longer reaches back to the last refresh.
    RootLog,
    /// The fork's own change log no longer reaches back to the last refresh.
    OwnLog,
    /// More instances changed than merging one by one is worth.
    TooManyChanges,
}

impl ActorRebuildReason {
    pub(crate) const ALL: [ActorRebuildReason; 9] = [
        Self::First, Self::RootWorld, Self::RootOrderRenumbered, Self::RootOrderShrank,
        Self::OwnOrderChanged, Self::Entries, Self::RootLog, Self::OwnLog, Self::TooManyChanges,
    ];
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::First => "first",
            Self::RootWorld => "root_world",
            Self::RootOrderRenumbered => "root_order_renumbered",
            Self::RootOrderShrank => "root_order_shrank",
            Self::OwnOrderChanged => "own_order_changed",
            Self::Entries => "entries",
            Self::RootLog => "root_log",
            Self::OwnLog => "own_log",
            Self::TooManyChanges => "too_many_changes",
        }
    }
}

/// How this thread's Actor fork refreshes went (session diagnostics).
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct ActorSyncCounts {
    /// Refreshes with nothing changed on either side.
    pub unchanged: u64,
    pub incremental: u64,
    pub incremental_us: u64,
    /// Full rebuilds by `ActorRebuildReason` (in `ALL` order).
    pub rebuilds: [u64; 9],
    pub rebuild_us: u64,
    /// Whole peer refreshes (`sync_actor_fork_with_lua`: event planning and the merge).
    pub peer_refreshes: u64,
    pub peer_us: u64,
    /// Property values read before a refresh to compare after it.
    pub snapshot_reads: u64,
    /// Listened instances, summed over refreshes.
    pub listened: u64,
    /// Journal rows, summed over refreshes.
    pub journal_rows: u64,
    /// Hierarchy changes published, summed over refreshes.
    pub hierarchy_changes: u64,
    /// Child index overflows, full child scans and index builds during refreshes.
    pub child_index: [u64; 3],
}

thread_local! {
    static ACTOR_SYNC_COUNTS: std::cell::Cell<ActorSyncCounts> = const { std::cell::Cell::new(ActorSyncCounts {
        unchanged: 0, incremental: 0, incremental_us: 0, rebuilds: [0; 9], rebuild_us: 0,
        peer_refreshes: 0, peer_us: 0, snapshot_reads: 0, listened: 0, journal_rows: 0, hierarchy_changes: 0,
        child_index: [0; 3],
    }) };
}

/// Phases of an Actor peer refresh (`sync_actor_fork_with_lua`), timed on this thread:
/// planning each kind of event against the fork before the merge, the merge itself,
/// the snapshot comparisons and publishing.
pub(crate) const ACTOR_REFRESH_PHASES: [&str; 20] = [
    "filter", "listened", "wiring_camera", "plan_attributes", "plan_players", "plan_collection",
    "plan_hierarchy", "snapshots", "plan_properties", "pre_merge", "merge", "supplement_tags",
    "after_merge", "publish", "derived", "snap_attributes", "snap_properties", "snap_tags",
    "snap_hierarchy", "supplement_properties",
];

thread_local! {
    static ACTOR_REFRESH_CLOCK: std::cell::Cell<Instant> = std::cell::Cell::new(Instant::now());
    static ACTOR_REFRESH_PHASE_NS: std::cell::RefCell<[u64; 20]> = const { std::cell::RefCell::new([0; 20]) };
    static IN_ACTOR_REFRESH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Time since the previous phase mark goes to `slot`.
fn actor_refresh_phase(slot: usize) {
    if !IN_ACTOR_REFRESH.with(std::cell::Cell::get) {
        return;
    }
    let now = Instant::now();
    let then = ACTOR_REFRESH_CLOCK.with(|clock| clock.replace(now));
    ACTOR_REFRESH_PHASE_NS.with(|phases| {
        phases.borrow_mut()[slot] += now.saturating_duration_since(then).as_nanos() as u64;
    });
}

/// Nanoseconds this thread spent in each `ACTOR_REFRESH_PHASES` phase.
pub(crate) fn actor_refresh_phase_ns() -> [u64; 20] {
    ACTOR_REFRESH_PHASE_NS.with(|phases| *phases.borrow())
}

/// Hierarchy changes an Actor refresh publishes (root's own are not counted).
pub(crate) fn note_hierarchy_changes(count: usize) {
    if IN_ACTOR_REFRESH.with(std::cell::Cell::get) {
        note_actor_sync(|counts| counts.hierarchy_changes += count as u64);
    }
}

/// This thread's Actor fork refresh counts so far.
pub(crate) fn actor_sync_counts() -> ActorSyncCounts {
    ACTOR_SYNC_COUNTS.with(std::cell::Cell::get)
}

fn note_actor_sync(update: impl FnOnce(&mut ActorSyncCounts)) {
    ACTOR_SYNC_COUNTS.with(|cell| {
        let mut counts = cell.get();
        update(&mut counts);
        cell.set(counts);
    });
}

/// What an Actor fork keeps between refreshes from root so the next one merges
/// only the instances either side changed (`World::merge_root_changes`).
#[derive(Default)]
struct ActorSyncState {
    root_uid: u64,
    root_header_epoch: u64,
    own_header_epoch: u64,
    root_header_mark: Option<world_nodes::HeaderMark>,
    own_header_mark: Option<world_nodes::HeaderMark>,
    root_cursor: world_nodes::SyncCursor,
    own_cursor: world_nodes::SyncCursor,
    root_order_epoch: u64,
    root_order_len: usize,
    own_order_epoch: u64,
    own_order_len: usize,
    /// Missing parent -> instances detached as its orphans (may be stale).
    detached: HashMap<Box<str>, Vec<Box<str>>>,
    /// Parent -> instances whose parent comes from the fork: its own instances
    /// and accepted Parent overlays (may be stale).
    fork_parented: HashMap<Box<str>, Vec<Box<str>>>,
    /// The fork's own instances already in its order (root's later order entries
    /// for them are not added again).
    order_locals: std::collections::HashSet<Box<str>>,
    /// Entries in `detached` and `fork_parented`.
    entries: usize,
}

impl ActorSyncState {
    /// Entries past which (and past the world size) the next refresh is a full one.
    const MAX_ENTRIES: usize = 65_536;

    fn note_detached(&mut self, parent: &str, id: &str) {
        self.detached.entry(parent.into()).or_default().push(id.into());
        self.entries += 1;
    }
    fn note_fork_parent(&mut self, id: &str, parent: Option<&str>) {
        if let Some(parent) = parent {
            self.fork_parented.entry(parent.into()).or_default().push(id.into());
            self.entries += 1;
        }
    }
    /// Record where both sides stand once `fork` matches `root`.
    fn positioned(mut self, root: &World, fork: &World) -> Self {
        self.root_uid = root.uid;
        self.root_header_epoch = root.nodes.header_epoch();
        self.own_header_epoch = fork.nodes.header_epoch();
        self.root_header_mark = Some(root.nodes.header_mark());
        self.own_header_mark = Some(fork.nodes.header_mark());
        self.root_cursor = root.nodes.sync_cursor();
        self.own_cursor = fork.nodes.sync_cursor();
        self.root_order_epoch = root.order_epoch;
        self.root_order_len = root.node_order.len();
        self.own_order_epoch = fork.order_epoch;
        self.own_order_len = fork.node_order.len();
        self
    }
}

/// `Some(touches joint topology)` when root holds a newer local write than the
/// Actor's overlay on this instance: root's version is kept.
fn stale_actor_overlay(actor_node: &Node, root_revision: u64) -> Option<bool> {
    // If another VM has committed a newer local write to this node, keep the
    // root version. Equal revisions are the same already-merged state;
    // greater Actor revisions are applied by its journal.
    (actor_node.local_revision < root_revision).then(|| {
        actor_node
            .local_overrides
            .keys()
            .any(|key| joint_topology_property(key))
    })
}

/// Overlay keys root owns: an Actor's copy never replaces root's.
fn root_owned_overlay_key(node: &Node, key: &str) -> bool {
    // Physics observations are root-owned. In particular, a newer
    // received state can remove the old feedback override entirely.
    matches!(key, "__HumanoidStateFeedback" | "__HumanoidRunningFeedback")
        || node.class_name == "Humanoid"
            && matches!(key, "MoveDirection" | "__HumanoidMoveInput" | "__HumanoidMoveSequence")
}

// Solver observations are not Actor edits. Root may have replaced them
// with received motion, leaving no local frame or velocity at all.
fn inherited_motion(root: &Node, actor: &Node, key: &str) -> bool {
    matches!(key, "CFrame" | "Position" | "Orientation" | "Rotation"
            | "AssemblyLinearVelocity" | "AssemblyAngularVelocity" | "Velocity" | "RotVelocity")
        && (actor.local_overrides.solver_field(key)
            || (root.local_revision == actor.local_revision && root.local_overrides.solver_field(key)))
}

/// Whether `apply_actor_overlay(root_node, actor_node)` would leave root's record
/// as it is: the Actor holds no write of its own, only root's overrides (the
/// record it got from root before root replaced it, or its own write after root
/// committed it). Then the Actor keeps sharing root's record.
fn actor_overlay_is_noop(root_node: &Node, actor_node: &Node) -> bool {
    root_node.local_revision == actor_node.local_revision
        && actor_node.local_overrides.keys().all(|key| {
            root_owned_overlay_key(root_node, key) || inherited_motion(root_node, actor_node, key)
                || root_node.local_overrides.same_value(key, &actor_node.local_overrides)
        })
        && (!actor_node.local_overrides.contains_key("Name") || root_node.name == actor_node.name)
        && (!actor_node.local_overrides.contains_key("Parent") || root_node.parent == actor_node.parent)
}

/// Lay an Actor's overlay onto root's copy of the instance.
fn apply_actor_overlay(node: &mut Node, actor_node: &Node) {
    for key in actor_node.local_overrides.keys() {
        if root_owned_overlay_key(node, key) || inherited_motion(node, actor_node, key) {
            continue;
        }
        node.local_overrides.copy_script_field(key, &actor_node.local_overrides);
    }
    if actor_node.local_overrides.contains_key("Name") {
        node.name = actor_node.name.clone();
    }
    if actor_node.local_overrides.contains_key("Parent") {
        node.parent = actor_node.parent.clone();
    }
    node.local_revision = actor_node.local_revision;
    compact_node_data(node);
}

/// Lua name assignment ends at NUL: a 0.751 client sets a string property
/// from the C string of the Lua value (`sub_1014543F8`: `lua_tolstring`, then
/// `std::string(const char*)`), so an instance's name never holds a NUL. Use
/// that otherwise unavailable character to escape invalid bytes without
/// reserving any valid Unicode name.
pub(crate) fn name_text_from_bytes(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    escape_name_bytes(&bytes[..end])
}

/// A name a lookup is given, NUL bytes included: a 0.751 client passes a
/// method's string argument with its length (`sub_1014025D0`), so
/// `FindFirstChild("a\0b")` looks for that whole name, which no instance can
/// have, rather than for "a". A NUL is kept as two NUL characters, which no
/// stored name contains (see `name_bytes`).
pub(crate) fn name_text_keeping_nul(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() + 2);
    for (index, part) in bytes.split(|&b| b == 0).enumerate() {
        if index > 0 {
            text.push_str("\0\0");
        }
        text.push_str(&escape_name_bytes(part));
    }
    text
}

fn escape_name_bytes(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        for &byte in chunk.invalid() {
            text.push('\0');
            text.push(char::from(byte));
        }
    }
    text
}

/// The bytes a name text stands for (see `name_text_from_bytes` and
/// `name_text_keeping_nul`): a NUL followed by a character in U+0080..=U+00FF
/// is that byte, two NULs are one NUL byte, any other NUL is itself.
pub(crate) fn name_bytes(text: &str) -> std::borrow::Cow<'_, [u8]> {
    if !text.as_bytes().contains(&0) {
        return std::borrow::Cow::Borrowed(text.as_bytes());
    }
    let mut bytes = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\0' {
            if let Some(byte) = chars.next_if(|ch| ('\u{80}'..='\u{ff}').contains(ch)) {
                bytes.push(byte as u8);
                continue;
            }
            if chars.next_if_eq(&'\0').is_some() {
                bytes.push(0);
                continue;
            }
        }
        let mut buffer = [0u8; 4];
        bytes.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
    }
    std::borrow::Cow::Owned(bytes)
}

fn joint_topology_property(key: &str) -> bool {
    matches!(
        key,
        "Parent" | "Anchored" | "Enabled" | "Part0" | "Part1" | "Part0Internal" | "Part1Internal" | "Attachment0"
            | "Attachment1" | "Mode" | "RelativeTo" | "IsKinematic"
    )
}

// Direct snapshots and create actions may not have passed through the worker
// normalizer. Keep their property-based names consistent with projected nodes.
pub(super) fn received_instance_name(record: &Json) -> Result<Option<std::borrow::Cow<'_, str>>, String> {
    use std::borrow::Cow;
    if let Some(name) = record.get("name").and_then(Json::as_str) {
        return Ok(Some(Cow::Borrowed(name)));
    }
    match record["properties"].get("Name") {
        None => Ok(None),
        Some(Json::String(name)) => Ok(Some(Cow::Borrowed(name))),
        Some(Json::Object(encoded)) if encoded.len() == 1 && encoded.contains_key("$bytes_hex") => {
            let hex = encoded["$bytes_hex"].as_str().ok_or("encoded Name bytes must be hexadecimal text")?;
            rove_client_core::runtime_snapshot::decode_name_hex(hex).map(|name| Some(Cow::Owned(name)))
        }
        Some(_) => Err("world Name property must be a string when present".into()),
    }
}

fn create_attributes_known(record: &Json, projected: Option<&ProjectedNode>) -> Option<bool> {
    record["attributes_known"].as_bool().or_else(|| {
        projected?.raw().record_field("attributes_known").and_then(|v| v.as_bool())
    })
}

// An omitted map lives in the shared store. An explicit empty map instead
// shadows that store, even if there are no other local fields to pack.
fn clears_shared_attributes(record: &Json, projected: Option<&ProjectedNode>) -> bool {
    record["attributes"].as_object().is_some_and(JsonMap::is_empty)
        && projected.is_some_and(|p| matches!(
            p.raw().metadata_section("attributes"),
            ReadOnlyField::Value(Json::Object(map)) if !map.is_empty()
        ))
}

fn clears_shared_tags(record: &Json, projected: Option<&ProjectedNode>) -> bool {
    record["collection_tags"].as_array().is_some_and(Vec::is_empty)
        && projected.is_some_and(|p| matches!(
            p.raw().metadata_section("collection_tags"),
            ReadOnlyField::Value(Json::Array(items)) if !items.is_empty()
        ))
}

fn create_attributes(record: &Json, projected: Option<&ProjectedNode>) -> JsonMap<String, Json> {
    if let Some(attrs) = record.get("attributes") {
        return attrs.as_object().cloned().unwrap_or_default();
    }
    match projected.map(|p| p.raw().metadata_section("attributes")) {
        Some(ReadOnlyField::Value(Json::Object(map))) => map,
        _ => JsonMap::new(),
    }
}

pub(super) fn create_tags_known(record: &Json, projected: Option<&ProjectedNode>) -> bool {
    record["collection_tags_known"].as_bool().or_else(|| {
        projected?.raw().record_field("collection_tags_known").and_then(|v| v.as_bool())
    }).unwrap_or(false)
}

pub(super) fn create_tags(record: &Json, projected: Option<&ProjectedNode>) -> Vec<String> {
    if let Some(tags) = record.get("collection_tags") {
        return tags.as_array().into_iter().flatten().filter_map(Json::as_str).map(str::to_owned).collect();
    }
    if !create_tags_known(record, projected) {
        return Vec::new();
    }
    match projected.map(|p| p.raw().metadata_section("collection_tags")) {
        Some(ReadOnlyField::Value(Json::Array(items))) => items.into_iter().filter_map(|v| match v {
            Json::String(tag) => Some(tag),
            _ => None,
        }).collect(),
        _ => Vec::new(),
    }
}

fn projected_has_non_empty_metadata(projected: Option<&ProjectedNode>) -> bool {
    let Some(projected) = projected else {
        return false;
    };
    matches!(
        projected.raw().metadata_section("attributes"),
        ReadOnlyField::Value(Json::Object(ref map)) if !map.is_empty()
    ) || matches!(
        projected.section("attributes"),
        Ok(ReadOnlyField::Value(Json::Object(ref map))) if !map.is_empty()
    ) || matches!(
        projected.raw().metadata_section("collection_tags"),
        ReadOnlyField::Value(Json::Array(ref items)) if !items.is_empty()
    ) || matches!(
        projected.section("collection_tags"),
        Ok(ReadOnlyField::Value(Json::Array(ref items))) if !items.is_empty()
    )
}

fn compact_node_data(node: &mut Node) {
    let keep_shadow = projected_has_non_empty_metadata(node.projected.as_ref());
    if let Some(data) = node.data.as_mut() {
        if data.is_empty() && keep_shadow {
            data.properties = JsonMap::new().into();
            data.local_overrides = Default::default();
            data.attributes = JsonMap::new().into();
            data.revisions = Default::default();
            data.collection_tags = Vec::new();
            return;
        }
    }
    NodeData::compact_slot(&mut node.data);
}

fn data_needs_compaction(data: &NodeData, projected: Option<&ProjectedNode>) -> bool {
    if data.is_empty() && !projected_has_non_empty_metadata(projected) {
        return true;
    }
    (data.revisions.is_empty() && data.revisions.capacity() > 0)
        || (!data.revisions.is_empty()
            && data.revisions.capacity() > data.revisions.len().saturating_mul(2).max(8))
        || (data.collection_tags.is_empty() && data.collection_tags.capacity() > 0)
        || (!data.collection_tags.is_empty()
            && data.collection_tags.capacity()
                > data.collection_tags.len().saturating_mul(2).max(4))
}

fn compact_node_if_needed(ctx: &WorldRef, id: &str) {
    // Checked in place, so a write overlay is not expanded just to look.
    if ctx.borrow().nodes.local_data_matches(id, data_needs_compaction) {
        if let Some(node) = ctx.borrow_mut().nodes.get_mut(id) {
            compact_node_data(node);
        }
    }
}

// Binary and legacy text are two representations of a single matrix.
// A local edit in either format must not mask a later write in the other.
fn other_group_format(key: &str) -> Option<&'static str> {
    match key {
        "CollisionGroups" => Some("CollisionGroupData"),
        "CollisionGroupData" => Some("CollisionGroups"),
        _ => None,
    }
}

// Use the same revision precedence as packed views. Move only the motion
// record into the decoder; a part may carry large unrelated property maps.
fn normalize_initial_motion(
    properties: &mut JsonMap<String, Json>,
    revisions: &mut super::small_map::SmallMap<u64>,
) -> Result<(), String> {
    let Some(pv) = properties.remove("ReplicationPV") else { return Ok(()) };
    let sequence = revisions.get("ReplicationPV").copied().unwrap_or(0);
    let mut row = motion_row(pv, sequence)?;
    properties.insert("ReplicationPV".into(), row.remove("ReplicationPV").unwrap());
    for key in MOTION_FIELDS {
        if properties.contains_key(key) && revisions.get(key).copied().unwrap_or(0) >= sequence {
            continue;
        }
        if let Some(value) = row.remove(key) {
            properties.insert(key.into(), value);
            revisions.insert(key.into(), sequence);
        }
    }
    Ok(())
}

pub(super) const MOTION_FIELDS: [&str; 5] = [
    "CFrame", "AssemblyLinearVelocity", "AssemblyAngularVelocity", "Velocity", "RotVelocity",
];

pub(super) fn motion_row(pv: Json, sequence: u64) -> Result<JsonMap<String, Json>, String> {
    let mut row = json!({"properties":{}, "property_revisions":{"ReplicationPV":sequence}});
    row["properties"]["ReplicationPV"] = pv;
    rove_client_core::runtime_snapshot::normalize_node_values(&mut row, None)?;
    Ok(std::mem::take(row["properties"].as_object_mut().unwrap()))
}

// Packed views normalize ReplicationPV on read. A standalone delta has no
// projected record, so resolve the same aliases while committing the row.
fn apply_received_motion(node: &mut Node, pv: &Json, sequence: u64) -> Result<(), String> {
    let mut values = motion_row(pv.clone(), sequence)?;
    for key in MOTION_FIELDS {
        if node.revisions.get(key).is_some_and(|rev| *rev >= sequence) { continue; }
        if let Some(value) = values.remove(key) {
            node.properties.insert(key.into(), value);
            node.revisions.insert(key.into(), sequence);
        }
    }
    Ok(())
}

/// A committed received property supersedes its script value and linked aliases.
fn clear_received_property_override(node: &mut Node, key: &str) {
    if node.data.is_none() {
        return;
    }
    // Server authority: the own root shows the client's prediction; the
    // server's poses of it reach the prediction, not the scripts directly.
    if matches!(key, "CFrame" | "ReplicationPV" | "AssemblyLinearVelocity" | "Velocity")
        && node.local_overrides.contains_key(super::movement::PREDICTED_POSE)
    {
        return;
    }
    super::movement::clear_received_part_overrides(node, key);
    super::movement::clear_received_attachment_alias(node, key);
    if node.class_name == "Humanoid" && key == "HumanoidStateType" {
        node.local_overrides.remove("__HumanoidStateFeedback");
    }
    node.local_overrides.remove(key);
    if matches!(key, "CollisionGroup" | "CollisionGroupReplicate") {
        node.local_overrides.remove("CollisionGroupId");
    } else if key == "CollisionGroupId" {
        node.local_overrides.remove("CollisionGroup");
    } else if let Some(other) = other_group_format(key) {
        node.local_overrides.remove(other);
    }
    if let Some(canonical) = super::world_aliases::canonical_key(&node.class_name, key) {
        node.local_overrides.remove(canonical);
    }
    compact_node_data(node);
}

// The getter resolves the same live player on every Players handle, even
// when a script kept a handle from before a service remap.
fn fire_local_player_changed(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let ids = ctx.borrow().nodes.class_ids("Players");
    for id in ids {
        if ctx.borrow().nodes.is_live(&id) {
            emit_property_changed_direct(lua, ctx, &id, "LocalPlayer")?;
        }
    }
    Ok(())
}

const SESSION_PLAYER_KEYS: &[&str] = &[
    "AccountAge", "CharacterAppearanceId", "FollowUserId", "HasVerifiedBadge",
    "MembershipType", "HasRobloxSubscription", "AgeChecked",
];

// An identity change can switch session defaults without a set action for
// those properties. Compare once per affected Player or DataModel.
type BindingDefault = (String, &'static str, Option<Json>);

pub(super) fn visible_creator(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> Option<Json> {
    if let Some((owner, kind)) = super::services::product_info::place_creator(lua, ctx, id) {
        return if key == "CreatorId" { Some(owner.into()) }
            else { enum_item_json("CreatorType", i64::from(kind == "Group")) };
    }
    get_property(ctx, id, key).ok()
}

fn player_host_property(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> Option<Json> {
    match key {
        "PartyId" => Some(Json::String(super::client_data::party_id(lua, ctx, id))),
        "LocaleId" => super::services::host_locale(lua, ctx, id, key).map(Json::String)
            .or_else(|| get_property(ctx, id, key).ok()),
        _ => None,
    }
}

fn binding_defaults(lua: &Lua, ctx: &WorldRef, next: Option<&str>, changed: &[&str]) -> Vec<BindingDefault> {
    let world = &*ctx.borrow();
    let mut before = Vec::new();
    let current = super::services::live_local_player(world);
    if current == next && changed.is_empty() { return before; }
    let properties = world.snapshot.get("session_player").and_then(|s| s.get("properties"));
    let mut ids = changed.to_vec();
    if current != next || changed.iter().any(|id| world.nodes.class_name(id) == Some("LocalizationService")) {
        ids.extend([current, next].into_iter().flatten());
    }
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        match world.nodes.live_class_name(id) {
            Some("DataModel") => {
                if let Some(place) = world.snapshot.get("session_place") {
                    for key in ["GameId", "PlaceVersion"] {
                        if place.get(key).is_some() {
                            before.push((id.to_owned(), key, get_property_from_world(world, id, key).ok()));
                        }
                    }
                }
                for key in ["CreatorId", "CreatorType"] {
                    before.push((id.to_owned(), key, visible_creator(lua, ctx, id, key)));
                }
                continue;
            }
            Some("Player") => {}
            _ => continue,
        }
        let session = Some(id) == current || Some(id) == next;
        for key in ["LocaleId", "PartyId"] {
            before.push((id.to_owned(), key, player_host_property(lua, ctx, id, key)));
        }
        for &key in SESSION_PLAYER_KEYS {
            if key == "CharacterAppearanceId" || (session && properties.is_some_and(|p| p.get(key).is_some())) {
                before.push((id.to_owned(), key, get_property_from_world(world, id, key).ok()));
            }
        }
    }
    before
}

fn publish_binding_defaults(lua: &Lua, ctx: &WorldRef, before: Vec<BindingDefault>) -> mlua::Result<()> {
    for (id, key, old) in before {
        {
            let world = ctx.borrow();
            // Received fields (including wire aliases) have their own ordered events.
            let present = |name| !matches!(stored_parts(&world, &id, name), (None, None));
            let Some(class) = world.nodes.live_class_name(&id) else { continue };
            let host_player = class == "Player" && matches!(key, "LocaleId" | "PartyId");
            if !host_player && (present(key) || super::world_aliases::wire_key(class, key).is_some_and(present))
            { continue; }
            let new = if host_player {
                player_host_property(lua, ctx, &id, key)
            } else if matches!(key, "CreatorId" | "CreatorType") {
                visible_creator(lua, ctx, &id, key)
            } else {
                get_property_from_world(&world, &id, key).ok()
            };
            if match (&old, &new) {
                (Some(a), Some(b)) => super::property_events::property_equal(key, a, b),
                _ => old == new,
            } { continue; }
        }
        emit_property_changed_direct(lua, ctx, &id, key)?;
    }
    Ok(())
}

// A received Presence is authoritative and its notifications already come
// from property_events. Only infer readiness for this client's own player.
fn notify_inferred_presence(lua: &Lua, ctx: &WorldRef, previous: Option<&str>, was_loaded: bool) -> mlua::Result<()> {
    let current = super::services::live_local_player(&ctx.borrow()).map(str::to_owned);
    let old = previous.filter(|_| was_loaded);
    if old == current.as_deref() { return Ok(()); }
    for id in [old, current.as_deref()].into_iter().flatten() {
        let inferred = {
            let world = ctx.borrow();
            world.nodes.is_live(id) && world.nodes.class_name(id) == Some("Player")
                && matches!(stored_parts(&world, id, "Presence"), (None, None))
        };
        if inferred { emit_property_changed_direct(lua, ctx, id, "Presence")?; }
    }
    Ok(())
}

fn fire_replicated_first(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    if super::lifecycle::replicated_first_ready(&ctx.borrow()) {
        super::services::fire_loading_event(lua, ctx, "FinishedReplicating")?;
    }
    Ok(())
}

// Implicit moves happen after the explicit action list. Collection membership
// was planned separately; only replay the hierarchy and Parent notifications.
fn publish_service_adoptions(lua: &Lua, ctx: &WorldRef, mut ids: Vec<String>) -> mlua::Result<()> {
    ids.sort_unstable();
    for id in ids {
        let parent = ctx.borrow().nodes.live_parent(&id);
        super::hierarchy_events::local_parent(lua, ctx, &id, Some(SNAPSHOT_ROOT.into()), parent)?;
    }
    Ok(())
}

fn fire_loaded(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    super::signals::fire(lua, ctx, id, "Loaded", MultiValue::new())?;
    // Early scripts can wait on the provisional game before the received
    // DataModel becomes the global root. Both handles share this transition.
    let fallback = world_globals::SNAPSHOT_ROOT;
    if id != fallback && ctx.borrow().nodes.is_live(fallback)
        && ctx.borrow().nodes.class_name(fallback) == Some("DataModel")
    {
        super::signals::fire(lua, ctx, fallback, "Loaded", MultiValue::new())?;
    }
    Ok(())
}

/// Refresh an Actor fork from the root after another VM committed local state,
/// publishing the corresponding instance signals in the receiving VM.
pub fn sync_actor_fork_with_lua(
    lua: &Lua,
    actor_world: &WorldRef,
    root_world: &WorldRef,
    journal: &[Json],
) -> mlua::Result<()> {
    let started = Instant::now();
    ACTOR_REFRESH_CLOCK.with(|clock| clock.set(started));
    let outer = IN_ACTOR_REFRESH.with(|flag| flag.replace(true));
    let child_before = child_index_events();
    let result = refresh_actor_fork_with_lua(lua, actor_world, root_world, journal);
    actor_refresh_phase(14);
    IN_ACTOR_REFRESH.with(|flag| flag.set(outer));
    let child_after = child_index_events();
    let us = started.elapsed().as_micros() as u64;
    note_actor_sync(|counts| {
        counts.peer_refreshes += 1;
        counts.peer_us += us;
        for (slot, (after, before)) in child_after.iter().zip(child_before).enumerate() {
            counts.child_index[slot] += after.saturating_sub(before);
        }
    });
    result
}

fn refresh_actor_fork_with_lua(
    lua: &Lua,
    actor_world: &WorldRef,
    root_world: &WorldRef,
    journal: &[Json],
) -> mlua::Result<()> {
    // Filter once before planning any events so all receipts share row indices.
    // Overlapping network batches normally have a stale prefix. Borrow the
    // suffix unless stale rows are interleaved with fresh or local writes.
    let previous = actor_world.borrow().sequence;
    let committed = root_world.borrow().sequence;
    let accepted = |row: &Json| row["sequence"].as_u64()
        .is_none_or(|seq| seq > previous && seq <= committed);
    let journal = &journal[journal.iter().position(accepted).unwrap_or(journal.len())..];
    let filtered;
    let journal = if journal.iter().all(accepted) {
        journal
    } else {
        filtered = journal.iter().filter(|row| accepted(row)).cloned().collect::<Vec<_>>();
        filtered.as_slice()
    };
    actor_refresh_phase(0);
    // Instances this VM listens to: received changes to any other instance fire
    // nothing here, so the Actor skips planning their property, tag and camera events.
    let listened = super::signals::ids_with_receivers(lua, actor_world);
    note_actor_sync(|counts| {
        counts.listened += listened.len() as u64;
        counts.journal_rows += journal.len() as u64;
    });
    actor_refresh_phase(1);
    let wiring = super::audio_wiring::before_actor_sync(lua, actor_world);
    let lifecycle;
    let camera_before = super::camera::observe_actor(actor_world, root_world, &listened);
    actor_refresh_phase(2);
    // Pure attribute journals have no hierarchy, property, or simulation
    // events. Keep their row order, but avoid scanning them in every planner.
    // Other changes may still arrive through the snapshot in the same sync.
    let attributes_only = !journal.is_empty() && journal.iter().all(|row| row["kind"] == "attribute");
    let row_count = journal.len();
    let mut attribute_events = super::attribute_events::prepare_for_actor(lua, actor_world, journal, &listened);
    actor_refresh_phase(3);
    let attribute_rows = journal;
    let journal = if attributes_only { &[][..] } else { journal };
    let mut player_events = super::player_lifecycle::prepare(lua, actor_world, journal, None, None,
        &EarlyFields::default(), root_world.borrow().services.get("Players").map(String::as_str));
    actor_refresh_phase(4);
    let collection_service = actor_world.borrow().services.get("CollectionService").cloned();
    let watches_tags = collection_service.is_some_and(|id| listened.contains(id.as_str()));
    let mut tag_snapshot = None;
    let mut property_snapshot = None;
    let mut collection_events = if watches_tags {
        super::collection_events::prepare(actor_world, journal, None)
    } else {
        Default::default()
    };
    actor_refresh_phase(5);
    let mut hierarchy_events = super::hierarchy_events::prepare(lua, actor_world, journal, None)?;
    actor_refresh_phase(6);
    if !listened.is_empty() {
        let actor = actor_world.borrow();
        let root = root_world.borrow();
        let previous = actor.actor_sync.as_ref().filter(|state| state.root_uid == root.uid);
        let changed = actor.actor_sync_stamp != Some((root.nodes.epoch(), root.node_order.len(),
            actor.nodes.epoch(), actor.node_order.len()));
        actor_refresh_phase(7);
        if changed {
            super::attribute_events::supplement_snapshot(
                lua, actor_world, &actor, &root, &listened, &mut attribute_events, attribute_rows,
            );
            actor_refresh_phase(15);
            property_snapshot = Some(super::property_events::Snapshot::capture(
                lua, actor_world, &actor, &root, &listened,
            ));
            actor_refresh_phase(16);
            if watches_tags {
                // Instances whose header (parent, name, class, removal) changed on
                // either side since the last refresh: none while both header epochs
                // stand, unknown once either header log has moved past its mark.
                let moved = previous.and_then(|state| {
                    if state.root_header_epoch == root.nodes.header_epoch()
                        && state.own_header_epoch == actor.nodes.header_epoch()
                    {
                        return Some(std::collections::HashSet::new());
                    }
                    let mut moved = std::collections::HashSet::new();
                    let mut note = |id: &str| {
                        if !moved.contains(id) {
                            moved.insert(id.to_owned());
                        }
                        false
                    };
                    state.root_header_mark.and_then(|mark| root.nodes.header_changes_since(mark, &mut note))?;
                    state.own_header_mark.and_then(|mark| actor.nodes.header_changes_since(mark, &mut note))?;
                    Some(moved)
                });
                let cursors = previous.filter(|_| moved.is_some()).map(|state| (state.own_cursor, state.root_cursor));
                tag_snapshot = super::collection_events::Snapshot::capture(
                    &actor, &root, cursors, moved.unwrap_or_default(),
                );
            }
            actor_refresh_phase(17);
        }
        // A round trip can leave the root header epoch unchanged even
        // though the last journaled parent differs from the final one.
        if hierarchy_events.parent_edits().next().is_some()
            || previous.is_none_or(|state| state.root_header_epoch != root.nodes.header_epoch()) {
            super::hierarchy_events::supplement_snapshot(
                lua, actor_world, &actor, &root, previous.and_then(|state| state.root_header_mark),
                &actor.local_namespace, &mut hierarchy_events, journal.len(),
            )?;
        }
        actor_refresh_phase(18);
    }
    actor_refresh_phase(7);
    let mut custom = super::custom_events::Replay::prepare(lua, actor_world, journal, actor_world.borrow().sequence);
    let mut health_events = super::humanoid_health::prepare(actor_world, journal, None, &Default::default(), &Default::default());
    let mut state_events = super::humanoid_state::prepare(actor_world, journal, None, &Default::default(), &Default::default(), &mut health_events)?;
    let mut property_events =
        super::property_events::prepare_for_actor(lua, actor_world, journal, &listened);
    actor_refresh_phase(8);
    let loaded;
    let first_ready;
    let player_changed;
    let previous_presence;
    let defaults;
    let workspace_changed;
    let sequence_changed;
    let mut service_moves = Vec::new();
    {
        let root = root_world.borrow();
        defaults = binding_defaults(lua, actor_world, super::services::live_local_player(&root),
            property_events.changed_session_ids());
        let mut actor = actor_world.borrow_mut();
        workspace_changed = actor.services.get("Workspace") != root.services.get("Workspace");
        sequence_changed = actor.sequence != root.sequence;
        lifecycle = if actor.actor_sync.as_ref().is_some_and(|state|
            state.root_uid == root.uid && state.root_header_epoch == root.nodes.header_epoch())
        {
            Default::default()
        } else {
            super::signals::actor_lifecycle(lua, actor_world, &actor, &root)
        };
        if sequence_changed && actor.nodes.is_live(SNAPSHOT_ROOT)
            && (root.nodes.class_count(&["DataModel"]) > 1 || actor.nodes.class_count(&["DataModel"]) > 1)
            && world_globals::preferred_game(&actor) != world_globals::preferred_game(&root)
        {
            for id in root.services.values() {
                if root.nodes.server_owned(id) != Some(false) { continue; }
                let Some(old) = actor.nodes.live_parent(id) else { continue };
                let Some(new) = root.nodes.live_parent(id) else { continue };
                if old == new || actor.nodes.class_name(&old) != Some("DataModel")
                    || root.nodes.class_name(&new) != Some("DataModel") { continue; }
                if new != SNAPSHOT_ROOT && hierarchy_events.finish_service_move(id, &new) {
                    continue;
                }
                if !hierarchy_events.parent_edits().any(|(_, moved, _)| moved == id) {
                    service_moves.push((id.clone(), old, new));
                }
            }
        }
        loaded = actor.snapshot["initial_replication_complete"] != true
            && root.snapshot["initial_replication_complete"] == true;
        first_ready = super::lifecycle::replicated_first_ready(&actor);
        player_changed = super::services::live_local_player(&actor) != super::services::live_local_player(&root);
        previous_presence = (player_changed && actor.snapshot["initial_replication_complete"] == true)
            .then(|| super::services::live_local_player(&actor).map(str::to_owned)).flatten();
        // Prepare notifications against the old values above, then discard only
        // overlays superseded by accepted receipts. Local journals have no
        // sequence; stale receipts must not undo subsequent script writes.
        for row in journal {
            if row["sequence"].as_u64().is_none() || !super::property_events::relevant(row)
            {
                continue;
            }
            let Some(id) = row["id"].as_str() else {
                continue;
            };
            if !actor
                .nodes
                .peek(id)
                .is_some_and(|node| !node.local_overrides.is_empty())
            {
                continue;
            }
            let Some(node) = actor.nodes.get_mut(id) else {
                continue;
            };
            for key in super::property_events::fields(row).keys() {
                clear_received_property_override(node, key);
            }
        }
        actor_refresh_phase(9);
        actor.sync_actor_fork(&root);
        actor_refresh_phase(10);
        if let Some(snapshot) = property_snapshot {
            note_actor_sync(|counts| counts.snapshot_reads += snapshot.len() as u64);
            snapshot.supplement(&actor, &mut property_events, journal.len());
        }
        actor_refresh_phase(19);
        if let Some(snapshot) = tag_snapshot {
            snapshot.supplement(&actor, &mut collection_events, journal.len());
        }
    }
    actor_refresh_phase(11);
    for id in lifecycle.replaced {
        super::signals::detach_replaced(lua, actor_world, &id)?;
    }
    super::signals::reopen_created(lua, actor_world, lifecycle.reopened.iter().map(AsRef::as_ref));
    let game = if loaded || workspace_changed || (sequence_changed && world_globals::root_changed(lua, actor_world)) {
        world_globals::refresh(lua, actor_world, None, true)?
    } else {
        None
    };
    // Actor sync may merge topology at the same replicated sequence. Mark the
    // instances of the journal's connectivity mutations, so the Actor's joint
    // graphs update just those (rebuilding them for every created part made a
    // busy game's Actors cost hundreds of ms a frame); a row that names no
    // instance still rebuilds them.
    let mut topology_ids: Vec<&str> = Vec::new();
    let mut unnamed = false;
    for row in journal {
        if !(matches!(row["kind"].as_str(), Some("create" | "destroy" | "remove"))
            || action_topology_fields(row))
        {
            continue;
        }
        let before = topology_ids.len();
        topology_ids.extend(
            row["id"]
                .as_str()
                .or_else(|| row["node"]["id"].as_str())
                .into_iter()
                .chain(row["ids"].as_array().into_iter().flatten().filter_map(Json::as_str)),
        );
        unnamed |= topology_ids.len() == before;
    }
    if unnamed {
        super::joint_graph::invalidate_cache(actor_world);
    } else if !topology_ids.is_empty() {
        super::joint_graph::note_topology_ids(&mut actor_world.borrow_mut(), topology_ids);
    }
    player_events.commit(actor_world, journal);
    super::geometry::mass_events::synchronize(lua, actor_world, &property_events)?;
    resolve_instance_handle_waiters(lua, actor_world)?;
    super::camera::refresh_after_actor_sync(lua, actor_world, camera_before, journal)?;
    if player_changed {
        fire_local_player_changed(lua, actor_world)?;
    }
    publish_binding_defaults(lua, actor_world, defaults)?;
    if loaded || (player_changed && actor_world.borrow().snapshot["initial_replication_complete"] == true) {
        notify_inferred_presence(lua, actor_world, previous_presence.as_deref(), !loaded)?;
    }
    if !first_ready {
        fire_replicated_first(lua, actor_world)?;
    }
    if loaded {
        if let Some(id) = game {
            fire_loaded(lua, actor_world, &id)?;
        }
    }
    actor_refresh_phase(12);
    for (row_index, row) in journal.iter().enumerate() {
        player_events.publish(lua, actor_world, row_index)?;
        collection_events.publish(lua, actor_world, row_index)?;
        attribute_events.publish(lua, actor_world, row_index)?;
        let destroyed = hierarchy_events.publish(lua, actor_world, row_index)?;
        if let Some(replay) = &mut custom {
            replay.publish(lua, actor_world, row, &destroyed)?;
        }
        for id in destroyed {
            cleanup_received_destruction(lua, actor_world, &id);
        }
        property_events.publish(lua, actor_world, row_index)?;
        health_events.publish(lua, actor_world, row_index)?;
        state_events.publish(lua, actor_world, row_index)?;
        if row["kind"] == "curve_keys" {
            super::curves::replay_events(lua, actor_world, row)?;
        }
    }
    collection_events.publish(lua, actor_world, journal.len())?;
    if journal.is_empty() {
        attribute_events.publish_all(lua, actor_world)?;
    } else {
        attribute_events.publish(lua, actor_world, row_count)?;
    }
    for id in hierarchy_events.publish(lua, actor_world, journal.len())? {
        cleanup_received_destruction(lua, actor_world, &id);
    }
    property_events.publish(lua, actor_world, journal.len())?;
    // Explicit removals already cleaned their listeners. Check the merged
    // fork, not just root: Actor-local instances are absent from root.
    for id in lifecycle.removed {
        if !actor_world.borrow().nodes.is_live(&id)
            && super::signals::has_instance_signals(lua, actor_world, &id)
        {
            super::signals::fire(lua, actor_world, &id, "Destroying", MultiValue::new())?;
            cleanup_received_destruction(lua, actor_world, &id);
        }
    }
    service_moves.sort_unstable();
    super::audio_wiring::publish(lua, actor_world, wiring)?;
    for (id, old, new) in service_moves {
        super::hierarchy_events::local_parent(lua, actor_world, &id, Some(old), Some(new))?;
    }
    actor_refresh_phase(13);
    refresh_derived_properties(lua)
}

pub(super) fn fire_attribute_changed(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    name: &str,
) -> mlua::Result<()> {
    live_collections::refresh(lua, ctx)?;
    let mut args = MultiValue::new();
    args.push_back(Value::String(lua.create_string(name)?));
    super::signals::fire(lua, ctx, id, "AttributeChanged", args)?;
    super::signals::fire(
        lua,
        ctx,
        id,
        &format!("attribute:{name}"),
        MultiValue::new(),
    )
}

pub fn register_method(ctx: &WorldRef, class: &'static str, name: &'static str, method: Method) {
    register_method_closure(ctx, class, name, method);
}
pub fn register_method_closure<F>(
    ctx: &WorldRef,
    class: &'static str,
    name: &'static str,
    method: F,
) where
    F: Fn(&Lua, &WorldRef, &str, MultiValue) -> mlua::Result<MultiValue> + 'static,
{
    // Web-backed methods (group membership and the like) must yield while
    // Roblox answers, so web_lookup serves them instead of a plain method.
    if web_lookup::handles(class, name) {
        return;
    }
    let mut world = ctx.borrow_mut();
    world.member_generation += 1;
    world.method_names.insert(name);
    // Roblox (checked): its reflection layer casts a method's declared
    // parameters before the method runs, and ignores extra arguments.
    let callback: MethodCallback = match super::method_params::spec(class, name) {
        Some(spec) => Rc::new(move |lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue| {
            method(lua, ctx, id, spec.apply(lua, args)?)
        }),
        None => Rc::new(method),
    };
    world
        .methods
        .insert(MethodKey(class, name), callback);
}

#[derive(Clone)]
pub(crate) enum ClassChain {
    Static(&'static [String]),
    Dynamic([String; 2]),
}

impl std::ops::Deref for ClassChain {
    type Target = [String];
    #[inline]
    fn deref(&self) -> &[String] {
        match self {
            Self::Static(slice) => slice,
            Self::Dynamic(pair) => pair,
        }
    }
}

pub(crate) enum ClassChainIter {
    Static(std::slice::Iter<'static, String>),
    Dynamic(std::array::IntoIter<String, 2>),
}

impl Iterator for ClassChainIter {
    type Item = String;
    #[inline]
    fn next(&mut self) -> Option<String> {
        match self {
            Self::Static(iter) => iter.next().cloned(),
            Self::Dynamic(iter) => iter.next(),
        }
    }
}

impl IntoIterator for ClassChain {
    type Item = String;
    type IntoIter = ClassChainIter;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        match self {
            Self::Static(slice) => ClassChainIter::Static(slice.iter()),
            Self::Dynamic(pair) => ClassChainIter::Dynamic(pair.into_iter()),
        }
    }
}

impl<'a> IntoIterator for &'a ClassChain {
    type Item = &'a String;
    type IntoIter = std::slice::Iter<'a, String>;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

fn compute_class_chain(class: &str, parents: &HashMap<String, Vec<String>>) -> Box<[String]> {
    let mut result = Vec::new();
    let mut pending = vec![class.to_owned()];
    while let Some(current) = pending.pop() {
        if result.contains(&current) {
            continue;
        }
        result.push(current.clone());
        if result.len() >= 256 {
            break;
        }
        if let Some(ancestors) = parents.get(&current) {
            pending.extend(ancestors.iter().rev().cloned());
        }
    }
    if !result.iter().any(|name| name == "Instance") {
        result.push("Instance".into());
    }
    result.into_boxed_slice()
}

fn cached_class_chains() -> &'static RawHashMap<Box<str>, Box<[String]>, foldhash::fast::FixedState> {
    static CHAINS: OnceLock<RawHashMap<Box<str>, Box<[String]>, foldhash::fast::FixedState>> = OnceLock::new();
    CHAINS.get_or_init(|| {
        let parents = class_parents();
        let mut all_classes = std::collections::HashSet::<&str>::with_capacity(parents.len() + 16);
        for builtin in [
            "",
            "Instance",
            "Object",
            "Player",
            "CoreGui",
            "CorePackages",
            "UserSettings",
            "UserGameSettings",
        ] {
            all_classes.insert(builtin);
        }
        for (class, ancestors) in parents {
            all_classes.insert(class.as_str());
            for ancestor in ancestors {
                all_classes.insert(ancestor.as_str());
            }
        }
        let mut chains =
            RawHashMap::with_capacity_and_hasher(all_classes.len(), foldhash::fast::FixedState::default());
        for class in all_classes {
            chains.insert(Box::<str>::from(class), compute_class_chain(class, parents));
        }
        chains
    })
}

#[inline]
pub(crate) fn class_chain(class: &str) -> ClassChain {
    if let Some(chain) = cached_class_chains().get(class) {
        return ClassChain::Static(chain);
    }
    ClassChain::Dynamic([class.to_owned(), "Instance".to_owned()])
}

#[inline]
pub(crate) fn class_is_a(node_class: &str, class: &str) -> bool {
    node_class == class
        || class == "Instance"
        || class == "Object"
        || class_chain(node_class)
            .iter()
            .any(|ancestor| ancestor == class)
}

#[inline]
fn interned_or_owned_class(class: &str) -> std::borrow::Cow<'static, str> {
    if let Some(chain) = cached_class_chains().get(class) {
        if let Some(first) = chain.first() {
            return std::borrow::Cow::Borrowed(first.as_str());
        }
    }
    std::borrow::Cow::Owned(class.to_owned())
}

// Track the properties declared by physics classes, not inherited Instance
// metadata such as names or tags. This includes legacy BodyMover aliases
// after the setter has canonicalized them.
fn actuator_input(class: &str, key: &str) -> bool {
    // Look up the declaring class once, including inherited controller
    // properties such as MoveSpeedFactor and sensor update settings.
    super::reflection::property(class, key).is_some_and(|(owner, _)| {
        class_chain(owner.name).iter().any(|base| matches!(
            base.as_str(),
            "Constraint" | "BodyMover" | "ControllerManager" | "ControllerBase" | "SensorBase"
        ))
    })
}

fn mover_property<'a>(class: &str, key: &'a str) -> &'a str {
    super::world_aliases::mover_public(class, key).unwrap_or(key)
}

fn canonical_member<'a>(class: &str, key: &'a str) -> &'a str {
    match key {
        "workspace" if class == "DataModel" => "Workspace",
        "className" => "ClassName",
        "archivable" => "Archivable",
        "children" | "getChildren" => "GetChildren",
        "clone" => "Clone",
        "destroy" => "Destroy",
        "remove" => "Remove",
        "findFirstChild" => "FindFirstChild",
        "waitForChild" => "WaitForChild",
        "isA" => "IsA",
        "isDescendantOf" => "IsDescendantOf",
        "childAdded" => "ChildAdded",
        "getFullName" => "GetFullName",
        "character" if class == "Player" => "Character",
        "getMass" => "GetMass",
        "breakJoints" => "BreakJoints",
        "makeJoints" => "MakeJoints",
        "resize" => "Resize",
        "brickColor" => "BrickColor",
        "loadAnimation" if matches!(class, "Humanoid" | "AnimationController" | "Animator") => "LoadAnimation",
        "takeDamage" if class == "Humanoid" => "TakeDamage",
        "getService" | "service" if class == "DataModel" => "GetService",
        "localPlayer" if class == "Players" => "LocalPlayer",
        "numPlayers" if class == "Players" => "NumPlayers",
        "GetModelSize" => "GetExtentsSize",
        "TextWrap" if matches!(class, "TextLabel" | "TextButton" | "TextBox") => "TextWrapped",
        _ => match mover_property(class, key) {
            // A deprecated alias reads and writes its current twin, so it
            // follows a received value as well as a script's.
            same if same == key => super::reflection::script_alias_of(class, key).unwrap_or(key),
            mover => mover,
        },
    }
}

fn push_hook<T: Copy>(
    map: &mut RawHashMap<Box<str>, HookList<T>, RandomState>,
    key: &'static str,
    hook: T,
) {
    if let Some(list) = map.get_mut(key) {
        list.push(hook);
    } else {
        map.insert(key.into(), HookList::One(hook));
    }
}

pub fn register_getter(ctx: &WorldRef, key: &'static str, getter: Getter) {
    ctx.borrow_mut().member_generation += 1;
    push_hook(&mut ctx.borrow_mut().getters, key, getter);
}
pub fn register_keyed_getter(ctx: &WorldRef, key: &'static str, getter: KeyedGetter) {
    ctx.borrow_mut().member_generation += 1;
    push_hook(
        &mut ctx.borrow_mut().keyed_getters,
        key,
        KeyedGetterHook {
            ancestor: None,
            getter,
        },
    );
}
pub(super) fn register_class_keyed_getter(
    ctx: &WorldRef,
    ancestor: &'static str,
    key: &'static str,
    getter: KeyedGetter,
) {
    ctx.borrow_mut().member_generation += 1;
    push_hook(
        &mut ctx.borrow_mut().keyed_getters,
        key,
        KeyedGetterHook {
            ancestor: Some(ancestor),
            getter,
        },
    );
}
pub fn register_setter(ctx: &WorldRef, key: &'static str, setter: Setter) {
    push_hook(&mut ctx.borrow_mut().setters, key, setter);
}
pub fn register_keyed_setter(ctx: &WorldRef, key: &'static str, setter: KeyedSetter) {
    push_hook(&mut ctx.borrow_mut().keyed_setters, key, setter);
}

struct InstanceCacheTables(RefCell<HashMap<usize, (Weak<RefCell<World>>, mlua::Table)>>);

pub(crate) fn instance_cache_table(lua: &Lua, ctx: &WorldRef) -> mlua::Result<mlua::Table> {
    let world_key = Rc::as_ptr(ctx) as usize;
    if let Some(caches) = lua.app_data_ref::<InstanceCacheTables>() {
        {
            let guard = caches.0.borrow();
            // Dead-world buckets are pruned below on a miss; a hit for a live
            // world (every instance() call) does not need to sweep them.
            if let Some((world, cache)) = guard.get(&world_key) {
                // A dead world's address can be reused by a new one: only a live
                // entry for this exact world is a hit.
                if world.strong_count() > 0 && std::ptr::eq(world.as_ptr(), Rc::as_ptr(ctx)) {
                    return Ok(cache.clone());
                }
            }
        }
        caches.0.borrow_mut().remove(&world_key);
    }
    let cache = lua.create_table()?;
    let metatable = lua.create_table()?;
    metatable.set("__mode", "v")?;
    cache.set_metatable(Some(metatable))?;
    if lua.app_data_ref::<InstanceCacheTables>().is_none() {
        lua.set_app_data(InstanceCacheTables(RefCell::new(HashMap::new())));
    }
    if let Some(caches) = lua.app_data_ref::<InstanceCacheTables>() {
        let mut caches = caches.0.borrow_mut();
        caches.retain(|_, (world, _)| world.strong_count() > 0);
        caches.insert(world_key, (Rc::downgrade(ctx), cache.clone()));
    }
    expose_instance_cache(lua, world_key, &cache)?;
    Ok(cache)
}

fn expose_instance_cache(lua: &Lua, world_key: usize, cache: &mlua::Table) -> mlua::Result<()> {
    unsafe {
        lua.exec_raw::<()>(cache.clone(), |state| {
            mlua::ffi::lua_pushlightuserdata(state, world_key as *mut std::ffi::c_void);
            mlua::ffi::lua_pushvalue(state, -2);
            mlua::ffi::lua_rawset(state, mlua::ffi::LUA_REGISTRYINDEX);
        })
    }
}

#[inline]
fn instance_from_parts(
    lua: &Lua,
    cache: &mlua::Table,
    world: &World,
    weak_world: &Weak<RefCell<World>>,
    id: &str,
) -> mlua::Result<Value> {
    if let Value::UserData(value) = cache.raw_get_existing_str::<Value>(id.as_bytes())? {
        return Ok(Value::UserData(value));
    }
    let Some(shared_id) = world.nodes.shared_id(id) else {
        return Ok(Value::Nil);
    };
    let userdata = lua.create_userdata(InstanceHandle {
        id: shared_id,
        world: weak_world.clone(),
    })?;
    cache.raw_set(id, userdata.clone())?;
    Ok(Value::UserData(userdata))
}

/// Lock the shared Instance metatable so `getmetatable(game)` returns the
/// string "The metatable is locked" like Roblox. mlua otherwise sets a
/// userdata type's `__metatable` to `false`, and `add_meta_field` refuses to
/// override it, so the field is set here on the live, shared metatable. Every
/// Instance handle shares this metatable, so one patch covers all of them.
/// `getrawmetatable` uses `lua_getmetatable` (see raw_vm_debug) which ignores
/// `__metatable`, so executors still reach the real metatable.
pub(super) fn lock_instance_metatable(lua: &Lua, instance: &Value) -> mlua::Result<()> {
    let Value::UserData(userdata) = instance else {
        return Ok(());
    };
    unsafe {
        lua.exec_raw::<()>((userdata.clone(),), |state| {
            use mlua::ffi;
            // stack: [instance]
            if ffi::lua_getmetatable(state, -1) == 0 {
                ffi::lua_pop(state, 1);
                return;
            }
            // stack: [instance, metatable]
            let readonly = ffi::lua_getreadonly(state, -1) != 0;
            ffi::lua_setreadonly(state, -1, 0);
            ffi::lua_pushstring_(state, c"The metatable is locked".as_ptr());
            // stack: [instance, metatable, "The metatable is locked"]
            ffi::lua_rawsetfield(state, -2, c"__metatable".as_ptr());
            ffi::lua_setreadonly(state, -1, readonly as _);
            ffi::lua_pop(state, 2);
        })
    }
}

/// An array of the instances `ids` (GetChildren, GetDescendants). Handles that
/// already exist are placed by one native call; only the rest go through
/// `instance_from_parts`.
fn instance_array(lua: &Lua, ctx: &WorldRef, ids: &[impl AsRef<str>]) -> mlua::Result<mlua::Table> {
    unsafe extern "C-unwind" {
        fn rove_vm_fill_cached_instances(
            state: *mut mlua::ffi::lua_State,
            cache_idx: std::os::raw::c_int,
            result_idx: std::os::raw::c_int,
            ids: *const *const std::os::raw::c_char,
            lens: *const usize,
            n: usize,
            missing: *mut usize,
        );
    }
    let table = lua.create_table_with_capacity(ids.len(), 0)?;
    if ids.is_empty() {
        return Ok(table);
    }
    let cache = instance_cache_table(lua, ctx)?;
    let pointers: Vec<*const std::os::raw::c_char> = ids.iter().map(|id| id.as_ref().as_ptr().cast()).collect();
    let lens: Vec<usize> = ids.iter().map(|id| id.as_ref().len()).collect();
    let mut missing = vec![0usize; ids.len()];
    let count: usize = unsafe {
        lua.exec_raw::<usize>((cache.clone(), table.clone()), |state| {
            rove_vm_fill_cached_instances(
                state,
                -2,
                -1,
                pointers.as_ptr(),
                lens.as_ptr(),
                ids.len(),
                missing.as_mut_ptr(),
            );
            // Leave only the count: exec_raw returns everything above its start.
            mlua::ffi::lua_replace(state, -3);
            mlua::ffi::lua_pop(state, 1);
        })?
    };
    if count > 0 {
        let world = ctx.borrow();
        let weak = Rc::downgrade(ctx);
        for &i in &missing[..count.min(ids.len())] {
            table.raw_set(i + 1, instance_from_parts(lua, &cache, &world, &weak, ids[i].as_ref())?)?;
        }
    }
    Ok(table)
}

#[inline]
fn instance_with_world(
    lua: &Lua,
    ctx: &WorldRef,
    world: &World,
    id: &str,
) -> mlua::Result<Value> {
    let cache = instance_cache_table(lua, ctx)?;
    if let Value::UserData(value) = cache.raw_get_existing_str::<Value>(id.as_bytes())? {
        return Ok(Value::UserData(value));
    }
    let Some(shared_id) = world.nodes.shared_id(id) else {
        return Ok(Value::Nil);
    };
    let userdata = lua.create_userdata(InstanceHandle {
        id: shared_id,
        world: Rc::downgrade(ctx),
    })?;
    cache.raw_set(id, userdata.clone())?;
    Ok(Value::UserData(userdata))
}

pub fn instance(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Value> {
    let cache = instance_cache_table(lua, ctx)?;
    if let Value::UserData(value) = cache.raw_get_existing_str::<Value>(id.as_bytes())? {
        // The cache is private to this World bucket, and cache.replace only
        // accepts handles from this World. Avoid borrowing the userdata here:
        // property setters can re-enter instance() while that same userdata is
        // mutably borrowed, and evicting it would change canonical identity.
        return Ok(Value::UserData(value));
    }
    // Share the record's ID allocation instead of copying it per wrapper.
    let Some(shared_id) = ctx.borrow().nodes.shared_id(id) else {
        return Ok(Value::Nil);
    };
    let userdata = lua.create_userdata(InstanceHandle {
        id: shared_id,
        world: Rc::downgrade(ctx),
    })?;
    cache.raw_set(id, userdata.clone())?;
    Ok(Value::UserData(userdata))
}

/// The InstanceHandle payload of a userdata, also of one whose metatable a
/// script replaced with `setrawmetatable` (cloneref through a swapped
/// metatable): a userdata is the type it was made as, whatever metatable it
/// has now, and nothing else is ever read as an Instance.
fn instance_handle_payload(_lua: &Lua, userdata: &mlua::AnyUserData) -> mlua::Result<Option<InstanceHandle>> {
    Ok(userdata.borrow::<InstanceHandle>().ok().map(|handle| InstanceHandle {
        id: handle.id.clone(),
        world: handle.world.clone(),
    }))
}

/// Make a second userdata wrapper for the same underlying Instance handle.
pub fn clone_instance_reference(lua: &Lua, value: &Value) -> mlua::Result<Value> {
    let Value::UserData(userdata) = value else {
        return Err(mlua::Error::RuntimeError("expected Instance".into()));
    };
    let Some(handle) = instance_handle_payload(lua, userdata)? else {
        return Err(mlua::Error::RuntimeError("expected Instance".into()));
    };
    Ok(Value::UserData(lua.create_userdata(InstanceHandle {
        id: handle.id.clone(),
        world: handle.world.clone(),
    })?))
}

/// Compare wrapper identity by underlying World and node, matching the native
/// handle comparison even when the world itself has since been released.
pub fn compare_instance_references(a: &Value, b: &Value) -> mlua::Result<bool> {
    let (Value::UserData(a), Value::UserData(b)) = (a, b) else {
        return Err(mlua::Error::RuntimeError("expected two Instances".into()));
    };
    let a = a
        .borrow::<InstanceHandle>()
        .map_err(|_| mlua::Error::RuntimeError("expected two Instances".into()))?;
    let b = b
        .borrow::<InstanceHandle>()
        .map_err(|_| mlua::Error::RuntimeError("expected two Instances".into()))?;
    Ok(a.id == b.id && Weak::ptr_eq(&a.world, &b.world))
}

pub fn cached_instance_ids(lua: &Lua, ctx: &WorldRef) -> mlua::Result<Vec<String>> {
    let cache = instance_cache_table(lua, ctx)?;
    let mut ids = Vec::new();
    for pair in cache.pairs::<String, Value>() {
        let (id, value) = pair?;
        if instance_belongs_to(&value, ctx) {
            ids.push(id);
        }
    }
    Ok(ids)
}

pub fn instance_id(value: &Value) -> Option<String> {
    let Value::UserData(data) = value else {
        return None;
    };
    data.borrow::<InstanceHandle>().ok().map(|h| h.id.to_string())
}

/// Spatial filters need both the owning world and the ID. Check them
/// through the same userdata borrow, before copying the string.
pub(super) fn instance_id_in(value: &Value, ctx: &WorldRef) -> Option<String> {
    let Value::UserData(data) = value else { return None };
    let handle = data.borrow::<InstanceHandle>().ok()?;
    (handle.world.as_ptr() == Rc::as_ptr(ctx)).then(|| handle.id.to_string())
}

/// True only when this userdata is one of the Instance handles owned by `ctx`.
pub fn instance_belongs_to(value: &Value, ctx: &WorldRef) -> bool {
    let Value::UserData(data) = value else {
        return false;
    };
    let Ok(handle) = data.borrow::<InstanceHandle>() else {
        return false;
    };
    handle
        .world
        .upgrade()
        .is_some_and(|world| Rc::ptr_eq(&world, ctx))
}

fn decode_instance_ref(lua: &Lua, value: &Json) -> mlua::Result<Value> {
    let id = value.get("$ref").and_then(Json::as_str).ok_or_else(|| {
        mlua::Error::RuntimeError("instance reference must contain a string $ref".into())
    })?;
    let weak = lua.app_data_ref::<Weak<RefCell<World>>>().ok_or_else(|| {
        mlua::Error::RuntimeError("no world is installed in this Luau state".into())
    })?;
    let ctx = weak
        .upgrade()
        .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
    instance(lua, &ctx, id)
}

/// Decode an Instance property payload using the exact handles from this
/// World. Unlike the generic value codec, this also understands the snapshot
/// reference and TextChatMessage status tags.
pub fn value_from_json(lua: &Lua, ctx: &WorldRef, value: &Json) -> mlua::Result<Value> {
    if let Json::Object(map) = value {
        if map.len() == 1 {
            let (tag, inner) = map.iter().next().unwrap();
            match tag.as_str() {
                "$ref" => {
                    let id = inner.as_str().ok_or_else(|| {
                        mlua::Error::RuntimeError("invalid Instance reference".into())
                    })?;
                    return instance(lua, ctx, id);
                }
                "$instance_handle" => return decode_instance_handle(lua, value),
                "$chat_status" => {
                    if let Some(status) = inner.as_i64() {
                        return decode_chat_status(lua, status);
                    }
                }
                "$enum" => return decode_enum_tag(lua, inner),
                _ => return super::values::from_json(lua, value),
            }
        } else {
            if let Some(raw_ref) = map.get("$ref") {
                let id = raw_ref
                    .as_str()
                    .ok_or_else(|| mlua::Error::RuntimeError("invalid Instance reference".into()))?;
                return instance(lua, ctx, id);
            }
            if map.contains_key("$instance_handle") {
                return decode_instance_handle(lua, value);
            }
            if let Some(status) = map.get("$chat_status").and_then(Json::as_i64) {
                return decode_chat_status(lua, status);
            }
            if let Some(tag) = map.get("$enum") {
                return decode_enum_tag(lua, tag);
            }
        }
    }
    super::values::from_json(lua, value)
}

fn decode_chat_status(lua: &Lua, status: i64) -> mlua::Result<Value> {
    let item = match status {
        1 => "Unknown",
        2 => "Success",
        3 => "Sending",
        4 => "TextFilterFailed",
        5 => "Floodchecked",
        6 => "InvalidPrivacySettings",
        7 => "InvalidTextChannelPermissions",
        8 => "MessageTooLong",
        9 => "ModerationTimeout",
        _ => {
            return Err(mlua::Error::RuntimeError(
                "unsupported TextChatMessageStatus".into(),
            ));
        }
    };
    Ok(Value::UserData(super::enums::enum_item(
        lua,
        "TextChatMessageStatus",
        item,
    )?))
}

fn decode_enum_tag(lua: &Lua, tag: &Json) -> mlua::Result<Value> {
    let enum_name = tag
        .get("type")
        .and_then(Json::as_str)
        .ok_or_else(|| mlua::Error::RuntimeError("$enum.type must be a string".into()))?;
    let expected = tag
        .get("value")
        .and_then(Json::as_i64)
        .ok_or_else(|| mlua::Error::RuntimeError("$enum.value must be an integer".into()))?;
    // The item, when it was made before (every read of an enum property
    // after the first): the same userdata the lookups below would return.
    if let Some(name) = tag.get("name").and_then(Json::as_str) {
        if let Some(item) = super::enums::made_enum_item(lua, enum_name, name, expected)? {
            return Ok(Value::UserData(item));
        }
    }
    let enum_root: mlua::Table = super::enums::enums_table(lua)?;
    let enum_type: AnyUserData = enum_root.get(enum_name)?;
    let item = if let Some(name) = tag.get("name").and_then(Json::as_str) {
        enum_type.get::<Value>(name)?
    } else {
        let from_value: mlua::Function = enum_type.get("FromValue")?;
        from_value.call::<Value>((enum_type.clone(), expected as f64))?
    };
    let Value::UserData(item) = item else {
        return Err(mlua::Error::RuntimeError("unknown $enum value".into()));
    };
    if !super::enums::enum_item_matches(&item, enum_name)?
        || super::enums::enum_item_value(&item)? as i64 != expected
    {
        return Err(mlua::Error::RuntimeError(
            "$enum name/value mismatch".into(),
        ));
    }
    Ok(Value::UserData(item))
}

fn encode_instance_ref(data: &AnyUserData) -> mlua::Result<Option<Json>> {
    let Ok(handle) = data.borrow::<InstanceHandle>() else {
        return Ok(None);
    };
    if handle.world.upgrade().is_none() {
        return Ok(None);
    }
    Ok(Some(json!({"$ref":&*handle.id})))
}

struct InstanceRefValue {
    id: String,
    world: Weak<RefCell<World>>,
}
impl UserData for InstanceRefValue {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "InstanceHandle");
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, _this, key: String| {
            match key.as_str() {
                "Get" => {
                    Ok(Value::Function(lua.create_function(move |lua, receiver: AnyUserData| {
                        let (id, owner) = instance_handle_receiver(&receiver)?;
                        let world = owner.upgrade().ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
                        if id.is_empty() { Ok(Value::Nil) } else { instance(lua, &world, &id) }
                    })?))
                }
                "Wait" => {
                    let register = lua.create_function(move |lua, (receiver, timeout): (AnyUserData, Option<f64>)| {
                        let (id, owner) = instance_handle_receiver(&receiver)?;
                        begin_instance_handle_wait(lua, &owner, &id, timeout)
                    })?;
                    let wrapper: mlua::Function = lua.load(
                        "return function(register) return function(self, timeout)\n\
                         local ok, done, value = pcall(register, self, timeout)\n\
                         if not ok then error(tostring(done), 2) end\n\
                         if done then return value end\n\
                         if not coroutine.isyieldable() then error('waiting for an unresolved InstanceHandle requires a scheduled yieldable thread', 2) end\n\
                         return coroutine.yield()\n\
                         end end",
                    ).set_name("=[C]").eval()?;
                    Ok(Value::Function(wrapper.call::<mlua::Function>(register)?))
                }
                _ => Err(mlua::Error::RuntimeError("unknown InstanceHandle member".into())),
            }
        });
        methods.add_meta_method(MetaMethod::Eq, |_, this, other: Value| {
            let Value::UserData(other) = other else {
                return Ok(false);
            };
            let Ok(other) = other.borrow::<InstanceRefValue>() else {
                return Ok(false);
            };
            let same_world = match (this.world.upgrade(), other.world.upgrade()) {
                (Some(a), Some(b)) => Rc::ptr_eq(&a, &b),
                _ => false,
            };
            Ok(same_world && this.id == other.id)
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            if this.id.is_empty() {
                return Ok("nil".to_owned());
            }
            let Some(world) = this.world.upgrade() else {
                return Ok("nil".to_owned());
            };
            let name = world
                .borrow()
                .nodes
                .header_name(&this.id)
                .map(std::borrow::Cow::into_owned)
                .unwrap_or_else(|| "nil".into());
            Ok(name)
        });
    }
}

fn instance_handle_receiver(
    receiver: &AnyUserData,
) -> mlua::Result<(String, Weak<RefCell<World>>)> {
    let handle = receiver
        .borrow::<InstanceRefValue>()
        .map_err(|_| mlua::Error::RuntimeError("InstanceHandle receiver required".into()))?;
    Ok((handle.id.clone(), handle.world.clone()))
}

fn begin_instance_handle_wait(
    lua: &Lua,
    weak_world: &Weak<RefCell<World>>,
    id: &str,
    timeout: Option<f64>,
) -> mlua::Result<(bool, Value)> {
    begin_instance_wait(lua, weak_world, id, None, timeout)
}

fn wait_target(ctx: &WorldRef, id: &str, child_name: Option<&str>) -> Option<String> {
    let world = ctx.borrow();
    if let Some(name) = child_name {
        // A destroyed instance can still hold children (Instance.new parents
        // to it); Roblox's WaitForChild finds them.
        if !world.nodes.contains_key(id) {
            return None;
        }
        world.nodes.child_named(id, name, &world.node_order)
    } else {
        world.nodes.contains_key(id).then(|| id.to_owned())
    }
}

fn begin_instance_wait(
    lua: &Lua,
    weak_world: &Weak<RefCell<World>>,
    id: &str,
    child_name: Option<String>,
    timeout: Option<f64>,
) -> mlua::Result<(bool, Value)> {
    let operation = if child_name.is_some() {
        "WaitForChild"
    } else {
        "InstanceHandle"
    };
    // Roblox (checked on a server): WaitForChild's timeOut must be above 0 (NaN, 0 and
    // negatives fail even when the child is there); math.huge waits without a limit.
    let timeout = if child_name.is_some() {
        if timeout.is_some_and(|seconds| seconds.is_nan() || seconds <= 0.0) {
            return Err(mlua::Error::RuntimeError(
                "illegal argument #2 (timeOut must be greater than 0)".into(),
            ));
        }
        timeout.filter(|seconds| seconds.is_finite())
    } else {
        if timeout.is_some_and(|seconds| !seconds.is_finite() || seconds <= 0.0) {
            return Err(mlua::Error::RuntimeError("timeOut must be greater than 0".into()));
        }
        timeout
    };
    let world = weak_world
        .upgrade()
        .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
    if id.is_empty() {
        return Ok((true, Value::Nil));
    }
    if let Some(target) = wait_target(&world, id, child_name.as_deref()) {
        return Ok((true, instance(lua, &world, &target)?));
    }
    if timeout == Some(0.0) {
        return Ok((true, Value::Nil));
    }
    // Roblox: WaitForChild on a destroyed instance with no timeOut suspends
    // the caller for good (no child can arrive). With a timeOut it answers
    // nil (checked, parented or not before Destroy).
    if child_name.is_some() && timeout.is_none() && !world.borrow().nodes.is_live(id) {
        if unsafe { mlua::ffi::lua_isyieldable(lua.state()) } == 0 {
            return Err(mlua::Error::RuntimeError("thread is not yieldable".into()));
        }
        return Ok((false, Value::Nil));
    }
    let waiters = lua
        .app_data_ref::<InstanceHandleWaiters>()
        .ok_or_else(|| {
            mlua::Error::RuntimeError(format!("{operation} requires a scheduled yieldable thread"))
        })?
        .clone();
    if unsafe { mlua::ffi::lua_isyieldable(lua.state()) } == 0 {
        return Err(mlua::Error::RuntimeError(if child_name.is_some() {
            "thread is not yieldable".to_owned()
        } else {
            format!("{operation} requires a scheduled yieldable thread")
        }));
    }
    resolve_instance_handle_waiters(lua, &world)?;
    let (token, thread) = {
        let mut state = waiters.borrow_mut();
        if state.pending.len() >= 2048 {
            return Err(mlua::Error::RuntimeError(format!(
                "{operation} waiter limit exceeded"
            )));
        }
        state.next_id = state.next_id.wrapping_add(1).max(1);
        (state.next_id, lua.current_thread())
    };
    let timer = if let Some(seconds) = timeout {
        let callback = lua.create_function(move |lua, ()| {
            timeout_instance_handle_waiter(lua, token)?;
            Ok(())
        })?;
        let runner: mlua::Function = lua.load("return function(seconds, callback) local remaining=seconds; while remaining>86400 do task.wait(86400); remaining=remaining-86400 end; if remaining>0 then task.wait(remaining) end; callback() end").set_name("=[C]").eval()?;
        let args = MultiValue::from_vec(vec![Value::Number(seconds), Value::Function(callback)]);
        Some(super::scheduler::enqueue(lua, runner, args)?)
    } else {
        None
    };
    if let Err(error) = super::scheduler::park(lua, &thread) {
        if let Some(timer) = timer {
            cancel_instance_handle_timer(lua, timer);
        }
        return Err(mlua::Error::RuntimeError(format!(
            "{operation} requires a scheduled yieldable thread: {error}"
        )));
    }
    waiters.borrow_mut().pending.push(InstanceHandleWaiter {
        token,
        id: id.to_owned(),
        child_name,
        world: weak_world.clone(),
        thread,
        started: Instant::now(),
        timeout_seconds: timeout,
        timer,
        warned: false,
        checked: false,
    });
    Ok((false, Value::Nil))
}

fn cancel_instance_handle_timer(lua: &Lua, thread: Thread) {
    let result = (|| -> mlua::Result<()> {
        let task: mlua::Table = lua.globals().get("task")?;
        let cancel: mlua::Function = task.get("cancel")?;
        cancel.call::<()>(thread)
    })();
    let _ = result;
}

fn timeout_instance_handle_waiter(lua: &Lua, token: u64) -> mlua::Result<()> {
    let waiters = lua
        .app_data_ref::<InstanceHandleWaiters>()
        .ok_or_else(|| {
            mlua::Error::RuntimeError("InstanceHandle wait state is unavailable".into())
        })?
        .clone();
    let pending = {
        let mut state = waiters.borrow_mut();
        let Some(index) = state
            .pending
            .iter()
            .position(|waiter| waiter.token == token)
        else {
            return Ok(());
        };
        let expired = state.pending[index]
            .timeout_seconds
            .is_some_and(|seconds| state.pending[index].started.elapsed().as_secs_f64() >= seconds);
        if !expired {
            return Ok(());
        }
        state.pending.remove(index)
    };
    if super::scheduler::is_waiting(lua, &pending.thread) {
        super::scheduler::resume(lua, pending.thread, MultiValue::from_vec(vec![Value::Nil]))?;
    }
    Ok(())
}

/// Test hook: pretend every pending wait started `by` earlier.
#[cfg(test)]
pub(super) fn age_instance_waits(lua: &Lua, by: std::time::Duration) {
    if let Some(waiters) = lua.app_data_ref::<InstanceHandleWaiters>().map(|state| state.clone()) {
        for waiter in &mut waiters.borrow_mut().pending {
            waiter.started -= by;
        }
    }
}

// Test hook: how many pending waiters scans have looked up.
#[cfg(test)]
thread_local! {
    pub(super) static WAITER_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn waiter_in_world(waiter: &InstanceHandleWaiter, ctx: &WorldRef) -> bool {
    waiter.world.upgrade().is_some_and(|world| Rc::ptr_eq(&world, ctx))
}

type TouchedIds = hashbrown::HashSet<Box<str>, foldhash::fast::RandomState>;

/// The ids under which a pending waiter's answer may have changed since the
/// last scan of `ctx`: every id whose header changed, the parent it has now,
/// and every id the order gained. None when that is unknown (no scan yet,
/// the records were replaced, the log moved past the mark, or the order was
/// rebuilt): every waiter is then looked up.
fn waiter_scan_changes(scans: &[WaiterScanMark], ctx: &WorldRef) -> Option<TouchedIds> {
    // A mark keeps its world's allocation, so no other world has its address.
    let scan = scans.iter().find(|scan| std::ptr::eq(scan.world.as_ptr(), Rc::as_ptr(ctx)))?;
    let world = ctx.try_borrow().ok()?;
    if world.order_epoch != scan.order_epoch || world.node_order.len() < scan.order_len {
        return None;
    }
    let mut touched = TouchedIds::default();
    let mut note = |id: &str| {
        if let Some(Some(parent)) = world.nodes.parent_str(id) {
            if !touched.contains(parent.as_ref()) {
                touched.insert(parent.as_ref().into());
            }
        }
        if !touched.contains(id) {
            touched.insert(id.into());
        }
    };
    world.nodes.header_changes_since(scan.headers, |id| {
        note(id);
        false
    })?;
    for id in &world.node_order[scan.order_len..] {
        note(id);
    }
    Some(touched)
}

fn record_waiter_scan(scans: &mut Vec<WaiterScanMark>, ctx: &WorldRef) {
    scans.retain(|scan| scan.world.strong_count() > 0 && !std::ptr::eq(scan.world.as_ptr(), Rc::as_ptr(ctx)));
    let Ok(world) = ctx.try_borrow() else { return };
    scans.push(WaiterScanMark {
        world: Rc::downgrade(ctx),
        headers: world.nodes.header_mark(),
        order_epoch: world.order_epoch,
        order_len: world.node_order.len(),
    });
}

pub(super) fn resolve_instance_handle_waiters(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let Some(waiters) = lua
        .app_data_ref::<InstanceHandleWaiters>()
        .map(|state| state.clone())
    else {
        return Ok(());
    };
    let mut infinite_yields = Vec::new();
    let ready = {
        let mut state = waiters.borrow_mut();
        let state = &mut *state;
        let mut ready = Vec::new();
        if !state.pending.iter().any(|waiter| waiter_in_world(waiter, ctx)) {
            return Ok(());
        }
        let changes = waiter_scan_changes(&state.scans, ctx);
        let now = Instant::now();
        let mut i = 0;
        while i < state.pending.len() {
            let waiter = &state.pending[i];
            if !waiter_in_world(waiter, ctx) {
                i += 1;
                continue;
            }
            // A waiter the last scan found nothing for, under an id no header
            // change touched since, still finds nothing and has a live parent.
            let unchanged = waiter.checked
                && changes.as_ref().is_some_and(|touched| !touched.contains(waiter.id.as_str()));
            let (target, destroyed_parent) = if unchanged {
                (None, false)
            } else {
                #[cfg(test)]
                WAITER_LOOKUPS.with(|count| count.set(count.get() + 1));
                (
                    wait_target(ctx, &waiter.id, waiter.child_name.as_deref()),
                    waiter.child_name.is_some() && !ctx.borrow().nodes.is_live(&waiter.id),
                )
            };
            // Every test that parks a wait checks the skip against a fresh
            // lookup (not counted in WAITER_LOOKUPS).
            #[cfg(test)]
            if unchanged {
                let fresh = wait_target(ctx, &waiter.id, waiter.child_name.as_deref());
                let gone = waiter.child_name.is_some() && !ctx.borrow().nodes.is_live(&waiter.id);
                assert!(
                    fresh.is_none() && !gone,
                    "a skipped wait on {:?} for {:?} would resume ({fresh:?}, parent gone: {gone})",
                    waiter.id,
                    waiter.child_name
                );
            }
            let waited = now.saturating_duration_since(waiter.started);
            let expired = waiter
                .timeout_seconds
                .is_some_and(|seconds| waited.as_secs_f64() >= seconds);
            if target.is_some()
                || waiter.id.is_empty()
                || destroyed_parent
                || expired
                || !super::scheduler::is_waiting(lua, &waiter.thread)
            {
                ready.push((state.pending.remove(i), target));
            } else {
                let waiter = &mut state.pending[i];
                waiter.checked = true;
                if !waiter.warned
                    && waiter.timeout_seconds.is_none()
                    && waited >= INFINITE_YIELD_WARNING
                {
                    if let Some(name) = &waiter.child_name {
                        waiter.warned = true;
                        infinite_yields.push((waiter.id.clone(), name.clone()));
                    }
                }
                i += 1;
            }
        }
        // Nothing ran since the lookups above: every waiter of this world
        // left pending is as of this mark.
        record_waiter_scan(&mut state.scans, ctx);
        ready
    };
    for (id, name) in infinite_yields {
        let parent = instance_full_name(&ctx.borrow(), &id)?;
        let name: String = name.chars().take(256).collect();
        super::source_helpers::engine_warning(
            lua,
            ctx,
            &format!("Infinite yield possible on '{parent}:WaitForChild(\"{name}\")'"),
        )?;
    }
    for (waiter, target) in ready {
        if let Some(timer) = waiter.timer {
            cancel_instance_handle_timer(lua, timer);
        }
        if !super::scheduler::is_waiting(lua, &waiter.thread) {
            continue;
        }
        let value = if let Some(target) = &target {
            instance(lua, ctx, target)?
        } else {
            Value::Nil
        };
        if target.is_some() && waiter.child_name.is_some() {
            // Roblox (checked): WaitForChild resumes after every deferred
            // thread, including defers queued after the child arrived.
            super::scheduler::resume_late(lua, waiter.thread, MultiValue::from_vec(vec![value]))?;
        } else {
            super::scheduler::resume(lua, waiter.thread, MultiValue::from_vec(vec![value]))?;
        }
    }
    Ok(())
}

struct ChildWaitFunction(mlua::Function);
fn child_wait_function(lua: &Lua) -> mlua::Result<mlua::Function> {
    if let Some(function) = lua.app_data_ref::<ChildWaitFunction>() {
        return Ok(function.0.clone());
    }
    let register = lua.create_function(
        |lua, (receiver, name, timeout): (AnyUserData, mlua::LuaString, Value)| {
            let handle = receiver.borrow::<InstanceHandle>().map_err(|_| {
                mlua::Error::RuntimeError("WaitForChild requires an Instance receiver".into())
            })?;
            // Roblox (checked): a timeOut that is no number ("0.1", a table) is ignored.
            let timeout = match timeout {
                Value::Integer(n) => Some(n as f64),
                Value::Number(n) => Some(n),
                _ => None,
            };
            // The whole name, as for FindFirstChild (`name_text_keeping_nul`).
            let name = name_text_keeping_nul(&name.as_bytes());
            begin_instance_wait(lua, &handle.world, &handle.id, Some(name), timeout)
        },
    )?;
    let wrapper: mlua::Function = lua
        .load(
            r#"
        local call, raise, yield = pcall, error, coroutine.yield
        return function(register)
            return function(self, name, timeout)
                local ok, done, value = call(register, self, name, timeout)
                if not ok then raise(done, 2) end
                if done then return value end
                return yield()
            end
        end
    "#,
        ).set_name("=[C]")
        .eval()?;
    let function = wrapper.call::<mlua::Function>(register)?;
    // Native and named, like Roblox's (debug.info is "[C]", setfenv fails),
    // with Roblox's argument errors raised from that native frame.
    let check = lua.create_function(|lua, args: MultiValue| {
        let receiver_ok = matches!(args.front(), Some(Value::UserData(ud)) if ud.borrow::<InstanceHandle>().is_ok());
        if !receiver_ok {
            return Ok(Value::String(lua.create_string(
                "Expected ':' not '.' calling member function WaitForChild",
            )?));
        }
        if matches!(args.get(1), None | Some(Value::Nil)) {
            return Ok(Value::String(lua.create_string("Argument 1 missing or nil")?));
        }
        Ok(Value::Nil)
    })?;
    let function = super::closures::wrap_builtin_checked(lua, function, check, "WaitForChild")?;
    lua.set_app_data(ChildWaitFunction(function.clone()));
    Ok(function)
}
fn decode_instance_handle(lua: &Lua, value: &Json) -> mlua::Result<Value> {
    let id = match value.get("$instance_handle") {
        Some(Json::Null) => String::new(),
        Some(Json::String(id)) => id.clone(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "instance handle must contain a string id or null".into(),
            ));
        }
    };
    let weak = lua.app_data_ref::<Weak<RefCell<World>>>().ok_or_else(|| {
        mlua::Error::RuntimeError("no world is installed in this Luau state".into())
    })?;
    if weak.upgrade().is_none() {
        return Err(mlua::Error::RuntimeError("world has been released".into()));
    }
    Ok(Value::UserData(lua.create_userdata(InstanceRefValue {
        id,
        world: weak.clone(),
    })?))
}
fn encode_instance_handle(data: &AnyUserData) -> mlua::Result<Option<Json>> {
    let Ok(handle) = data.borrow::<InstanceRefValue>() else {
        return Ok(None);
    };
    if handle.world.upgrade().is_none() {
        return Ok(None);
    }
    Ok(Some(if handle.id.is_empty() {
        json!({"$instance_handle":null})
    } else {
        json!({"$instance_handle":handle.id})
    }))
}

pub fn get_property(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Json> {
    let result = get_property_from_world(&ctx.borrow(), id, key);
    // The name first: engine code reads many properties that may be missing,
    // and matching the marker formats the whole error.
    if matches!(key, "AssemblyLinearVelocity" | "AssemblyAngularVelocity") {
        if let Err(error) = &result {
            if unavailable_in_snapshot(error) {
                if let Some(value) = super::geometry::unreported_motion(ctx, id, key) {
                    return Ok(value);
                }
            }
        }
    }
    result
}

/// Rove's marker for "this world holds no value for the name" (as opposed to a
/// refused read or a bad argument). Never what a script should finally see: a
/// declared property answers its default, an unknown name Roblox's own message.
pub(crate) fn unavailable_in_snapshot(error: &mlua::Error) -> bool {
    error.to_string().contains("unavailable in snapshot")
}

pub(super) fn face_channel(key: &str) -> bool {
    super::reflection::property("FaceControls", key)
        .is_some_and(|(class, property)| class.name == "FaceControls" && property.type_name == "float")
}

/// Only playback's own numeric writes are pose changes. Script and
/// receipt writes must keep invalidating the next plan's ownership check.
pub(crate) fn set_animated_face(lua: &Lua, ctx: &WorldRef, id: &str, key: &str, value: f64) -> mlua::Result<()> {
    if is_a(ctx, id, "FaceControls") && face_channel(key) {
        let mut w = ctx.borrow_mut();
        let data = w.nodes.animation_data_mut(id).unwrap();
        data.local_overrides.insert(key.into(), json!(value));
        drop(w);
        // A declared facial float cannot be a joint, socket or ValueBase
        // property. Only Changed and its own property signal can fire.
        if super::signals::none_keyed(lua, ctx, std::iter::once(id)) {
            return Ok(());
        }
        return emit_named_change(lua, ctx, id, key, &format!("property:{key}"));
    }
    set_engine_property(ctx, id, key, json!(value), None)?;
    emit_property_changed_direct(lua, ctx, id, key)
}

/// A numeric facial channel is a plain float, not an enum or a derived
/// property. Read an override or a local constructor value without walking
/// the API hierarchy for every zero-valued channel of every animated head.
/// Keep projected, missing and non-channel reads on the normal path.
pub(crate) fn face_number(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Option<f64>> {
    let w = ctx.borrow();
    if let Some(entry) = w.nodes.entry(id).filter(|e| class_is_a(e.class_name(), "FaceControls")) {
        if face_channel(key) {
            let value = if let Some(node) = entry.full_node() {
                node.local_overrides.get(key).or_else(|| {
                    (node.projected.is_none() && !node.server_owned).then(|| node.properties.get(key)).flatten()
                })
            } else {
                entry.overlay_data().and_then(|data| data.local_overrides.get(key))
            };
            if let Some(number) = value.and_then(Json::as_f64) {
                return Ok(Some(number));
            }
        }
    }
    Ok(get_property_from_world(&w, id, key)?.as_f64())
}

/// What the world itself holds for `key` on this instance, never a class default: the
/// value a script set here, and the value the instance was made or received with.
pub(crate) fn stored_parts(world: &World, id: &str, key: &str) -> (Option<Json>, Option<Json>) {
    world
        .nodes
        .with_node(id, |node| {
            let data = node.data.as_ref();
            let set = data.and_then(|data| data.local_overrides.get(key)).cloned();
            let held = data
                .and_then(|data| data.properties.local(key))
                .cloned()
                .or_else(|| {
                    node.projected
                        .as_ref()
                        .and_then(|projected| projected.property(key).ok().flatten())
                });
            (set, held)
        })
        .unwrap_or((None, None))
}

/// Borrow local values without copying a projected overlay or materializing
/// a received node. Callers must still resolve derived properties normally.
pub(crate) fn local_fields<'a>(
    world: &'a World,
    id: &str,
) -> Option<&'a super::override_map::Overrides> {
    Some(&local_data(world, id)?.local_overrides)
}

pub(crate) fn local_data<'a>(world: &'a World, id: &str) -> Option<&'a NodeData> {
    entry_local_data(world.nodes.entry(id)?)
}

fn entry_local_data(entry: &world_nodes::NodeEntry) -> Option<&NodeData> {
    entry
        .full_node()
        .and_then(|n| n.data.as_deref())
        .or_else(|| entry.overlay_data())
}

/// Animation needs the live class even for a received target without any
/// local edits. Read both from one entry without materializing its overlay.
pub(crate) fn live_class_and_data<'a>(
    world: &'a World,
    id: &str,
) -> Option<(&'a str, Option<&'a NodeData>)> {
    let entry = world.nodes.entry(id)?;
    if entry.destroyed() {
        return None;
    }
    Some((entry.class_name(), entry_local_data(entry)))
}

/// Read the local state and ownership of a candidate physics part together.
/// A received part with a write overlay needs no expanded wrapper here.
pub(crate) fn local_part_data<'a>(
    world: &'a World,
    id: &str,
    require_live: bool,
) -> Option<(&'a NodeData, bool)> {
    let entry = world.nodes.entry(id)?;
    let chain = class_chain(entry.class_name());
    if (require_live && entry.destroyed())
        || !chain.iter().any(|c| c == "BasePart")
        || chain.iter().any(|c| c == "Terrain")
    {
        return None;
    }
    let data = entry.full_node().and_then(|n| n.data.as_deref()).or_else(|| entry.overlay_data())?;
    Some((data, entry.server_owned()))
}

/// The value the world itself holds for `key`, a script-set one first.
pub(crate) fn stored_property(ctx: &WorldRef, id: &str, key: &str) -> Option<Json> {
    let (set, held) = stored_parts(&ctx.borrow(), id, key);
    set.or(held)
}

pub(crate) fn received_creation_complete(ctx: &WorldRef, id: &str) -> bool {
    let world = ctx.borrow();
    if let Some(node) = world.nodes.peek(id) {
        return node.received_creation_complete;
    }
    world.nodes.projected(id).is_some_and(|projected| {
        projected.raw().record_field("received_creation_complete") == Some(Json::Bool(true))
    })
}

/// Find a Workspace child Model whose name matches `player_name`.
type CharacterLookups = HashMap<Box<str>, (HeaderMark, Option<String>)>;
const MAX_CHARACTER_LOOKUPS: usize = 256;

fn character_named_for(world: &World, player_name: &str) -> Option<String> {
    let current = world.nodes.header_mark();
    if let Some((mark, result)) = world.character_lookup.borrow_mut().get_mut(player_name) {
        // A local rename or reparent doesn't advance the server sequence.
        // A newly matching earlier sibling can also displace a valid hit.
        if *mark == current || world.nodes.header_changes_since(*mark, |id| {
            result.as_deref() == Some(id)
                || world.nodes.class_name(id) == Some("Workspace")
                || (world.nodes.class_name(id) == Some("Model") && world.nodes.name_matches(id, player_name))
        }) == Some(false) {
            *mark = current;
            return result.clone();
        }
    }
    let result = character_named_for_uncached(world, player_name);
    let mut lookups = world.character_lookup.borrow_mut();
    if lookups.len() >= MAX_CHARACTER_LOOKUPS && !lookups.contains_key(player_name) {
        lookups.clear();
    }
    lookups.insert(player_name.into(), (current, result.clone()));
    result
}

fn character_named_for_uncached(world: &World, player_name: &str) -> Option<String> {
    // A character is a Model directly under Workspace: look among Workspace's children
    // (child index) instead of every Model in the world.
    if let Some(workspace) = world.services.get("Workspace") {
        if world.nodes.class_name(workspace) == Some("Workspace") {
            return world.nodes.first_matching_child(workspace, &world.node_order, |entry| {
                entry.class_name() == "Model" && entry.name_matches(player_name)
            });
        }
    }
    for id in world.nodes.matching_class_ids(|class| class == "Model") {
        if world.nodes.name_matches(id, player_name)
            && world
                .nodes
                .parent(id)
                .flatten()
                .and_then(|parent| world.nodes.class_name(&parent).map(|c| c == "Workspace"))
                == Some(true)
        {
            return Some(id.to_owned());
        }
    }
    None
}

pub(crate) fn get_property_from_world(world: &World, id: &str, key: &str) -> mlua::Result<Json> {
    let entry = world
        .nodes
        .entry(id)
        .ok_or_else(|| mlua::Error::RuntimeError("instance is not in this world".into()))?;
    let result = get_property_from_entry(world, id, key, entry);
    // An applied mesh can replace a received triangle set with hulls or
    // box physics. Treat its null override as absent in all spatial queries.
    if key == "CollisionGeometry" && matches!(&result, Ok(Json::Null)) {
        return Err(mlua::Error::RuntimeError("no decoded collision geometry".into()));
    }
    // One name of an asset address that holds nothing of its own reads through the other
    // (`SoundId` through `AudioContent`), ahead of any class default. Only text, a Content
    // value or a failed read can be an address, so every other read skips the name check.
    let address_like = match &result {
        Ok(Json::String(_) | Json::Number(_)) | Err(_) => true,
        Ok(value) => value.get("$content").is_some() || super::reflection::bytes_address(value).is_some(),
    };
    if address_like && super::reflection::address_name(key) {
        if let Some(address) = super::reflection::address_through_twin(world, id, entry.class_name(), key) {
            return Ok(address);
        }
    }
    match result {
        Ok(value) if value.is_number() => {
            Ok(super::reflection::coerce_number(entry.class_name(), key, value))
        }
        Ok(value) if key.ends_with("PhysicalProperties") => {
            Ok(super::reflection::coerce_physical(entry.class_name(), key, value))
        }
        Ok(Json::Null) if super::reflection::text_property(entry.class_name(), key) => Ok(json!("")),
        other => other,
    }
}

fn get_property_from_entry(
    world: &World,
    id: &str,
    key: &str,
    entry: &world_nodes::NodeEntry,
) -> mlua::Result<Json> {
    // A NotReplicated view of a replicated field reads that field.
    if let Some(value) = super::derived_reads::read(world, id, entry.class_name(), key) {
        return Ok(value);
    }
    // JointsService and SpawnerService read Archivable false on a real 0.751
    // client (23 Dec 2026) even though the server replicates them with
    // Archivable true. Only a script's own write changes that.
    if key == "Archivable" && !service_default_archivable(entry.class_name())
        && stored_parts(world, id, key).0.is_none()
    {
        return Ok(Json::Bool(false));
    }
    if key == "Presence" && entry.class_name() == "Player"
        && matches!(stored_parts(world, id, key), (None, None))
    {
        let connected = world.snapshot["initial_replication_complete"] == true
            && super::services::live_local_player(world) == Some(id);
        if let Some(value) = enum_item_for("Player", key, i64::from(connected)) {
            return Ok(value);
        }
    }
    if matches!(key, "PlaceId" | "GameId" | "PlaceVersion" | "CreatorType" | "CreatorId")
        && entry.class_name() == "DataModel"
        && matches!(stored_parts(world, id, key), (None, None))
    {
        if let Some(row) = world.snapshot.get("session_place") {
            let number = |field: &str| row[field].as_u64().filter(|id| *id <= 9_007_199_254_740_991);
            if key != "PlaceId" {
                let (local, received) = stored_parts(world, id, "PlaceId");
                if let Some(place) = local.or(received) {
                    if place.as_f64() != number("PlaceId").map(|id| id as f64) {
                        return read_entry_property(world, id, key, entry);
                    }
                }
            }
            let value = match key {
                "PlaceVersion" => number(key).filter(|v| *v <= i32::MAX as u64).map(Json::from),
                "CreatorType" | "CreatorId" => number("CreatorId").filter(|id| *id > 0)
                    .zip(number("CreatorType").filter(|k| *k <= 1))
                    .and_then(|(owner, kind)| {
                        // A partial override may describe a different owner.
                        // Only complete the pair if the supplied half agrees.
                        let other = if key == "CreatorType" { "CreatorId" } else { "CreatorType" };
                        let (local, received) = stored_parts(world, id, other);
                        if let Some(value) = local.or(received) {
                            if other == "CreatorId" {
                                if value.as_f64() != Some(owner as f64) { return None; }
                            } else if value.as_u64() != Some(kind)
                                && value != enum_item_for("DataModel", other, kind as i64)? {
                                return None;
                            }
                        }
                        if key == "CreatorType" {
                            enum_item_for("DataModel", key, kind as i64)
                        } else { Some(owner.into()) }
                    }),
                _ => number(key).map(Json::from),
            };
            if let Some(value) = value { return Ok(value); }
        }
    }
    if entry.class_name() == "Player" && SESSION_PLAYER_KEYS.contains(&key) {
        if let Some(value) = session_player_default(world, id, key) {
            return Ok(value);
        }
        if key == "CharacterAppearanceId" && matches!(stored_parts(world, id, key), (None, None)) {
            return get_property_from_entry(world, id, "UserId", entry);
        }
    }
    if key != "Character" || entry.class_name() != "Player" {
        return read_entry_property(world, id, key, entry);
    }
    let value = read_entry_property(world, id, key, entry)?;
    // The lifecycle registry retains the wire id for a later streamed
    // create. Don't expose a cached, destroyed instance as the current rig.
    if value.get("$ref").and_then(Json::as_str)
        .is_some_and(|target| world.nodes.entry(target).is_some_and(|node| node.destroyed())) {
        return Ok(Json::Null);
    }
    Ok(value)
}

// A join-time value fills gaps only. Server fields (including aliases)
// and later local changes remain authoritative, even when false or zero.
fn session_player_default(world: &World, id: &str, key: &str) -> Option<Json> {
    let session = world.snapshot.get("session_player")?;
    let value = session.get("properties")?.get(key)?;
    if world.snapshot.get("local_player")?.as_str()? != id {
        return None;
    }
    let user = get_property_from_world(world, id, "UserId").ok()?.as_f64()?;
    let present = |name| !matches!(stored_parts(world, id, name), (None, None));
    if session.get("user")?.as_f64()? != user || present(key)
        || super::world_aliases::wire_key("Player", key).is_some_and(present)
    {
        return None;
    }
    if key == "AgeChecked" {
        let code = value.as_i64().filter(|n| matches!(n, 0 | 1))?;
        return enum_item_for("Player", key, code);
    }
    if key == "MembershipType" {
        return enum_item_for("Player", key, value.as_i64()?);
    }
    Some(value.clone())
}

type FieldAliases = (&'static str, &'static [&'static str]);

pub(super) type QueuedFields<'a> = HashMap<&'a str, (u64, std::borrow::Cow<'a, Json>)>;

// A later PV may update only the frame. Retain each sampled velocity at
// its own revision, just as for a live part. Already expanded rows and
// explicit same-packet writes need neither decoding nor replacement.
pub(super) fn queue_motion_samples(fields: &mut QueuedFields<'_>, sequence: u64) {
    let Some((seq, pv)) = fields.get("ReplicationPV") else { return };
    if *seq != sequence { return; }
    let missing = |key: &str| fields.get(key).is_none_or(|(date, _)| *date < sequence);
    if !MOTION_FIELDS[1..].iter().any(|key| missing(key)) { return; }
    let Some(mut row) = motion_row(pv.as_ref().clone(), sequence).ok() else { return };
    for &key in &MOTION_FIELDS[1..] {
        if fields.get(key).is_some_and(|(date, _)| *date >= sequence) { continue; }
        if let Some(value) = row.remove(key) {
            fields.insert(key, (sequence, std::borrow::Cow::Owned(value)));
        }
    }
}

pub(super) fn resolve_queued_aliases(
    early: &mut QueuedFields<'_>, node: &Json, projected: Option<&ProjectedNode>,
) {
    if early.is_empty() { return; }
    let Some(class_name) = node["class_name"].as_str() else { return; };
    for &(class, keys) in received_field_aliases(class_name) {
        let Some((_,winner)) = keys.iter().rev().copied()
            .filter_map(|key| early.get(key).map(|(seq,_)| (*seq,key)))
            .max_by_key(|(seq,_)| *seq) else { continue; };
        if !class_is_a(class_name, class) { continue; }
        let supplied = keys.iter().any(|&key| node["properties"].get(key).is_some()
            || projected.is_some_and(|p| p.has_property(key)));
        for &key in keys {
            if supplied || winner != key {
                early.remove(key);
            }
        }
    }
}

fn received_field_aliases(class: &str) -> impl Iterator<Item = &'static FieldAliases> + use<> {
    let movers = if class.starts_with("Body") { super::world_aliases::MOVER_FIELDS } else { &[] };
    RECEIVED_FIELD_ALIASES.iter().chain(movers).chain(rove_client_core::world::ordered_numeric_aliases(class))
}

// First spelling wins equal revisions, as in ReadOnlyNode::latest_key.
const RECEIVED_FIELD_ALIASES: &[FieldAliases] = &[
    ("Instance", &["Archivable", "archivable"]),
    ("WeldConstraint", &["Part0Internal", "Part0"]),
    ("WeldConstraint", &["Part1Internal", "Part1"]),
    ("Part", &["Shape", "shape"]),
    ("BasePart", &["MaterialVariant", "MaterialVariantSerialized"]),
    ("BasePart", &["Color", "Color3uint8"]),
    ("BasePart", &["CollisionGroup", "CollisionGroupReplicate", "CollisionGroupId"]),
];

// A numeric membership can precede its group table. Resolve it at read
// time, and prefer named rows on snapshots where revisions are tied.
pub(super) fn received_group_id(world: &World, id: &str) -> Option<u8> {
    let entry = world.nodes.entry(id)?;
    let data = entry_local_data(entry);
    if data.is_some_and(|d| d.local_overrides.contains_key("CollisionGroup")) {
        return None;
    }
    let key = "CollisionGroupId";
    let value = if let Some(projected) = entry.projected() {
        let raw = projected.raw();
        if raw.has_property(key) {
            let name = raw.latest_key("CollisionGroup", "CollisionGroupReplicate");
            if raw.latest_key(name, key) != key { return None; }
            raw.property(key)?.as_u64()?
        } else {
            let queued = data?.properties.local(key)?;
            if raw.has_property("CollisionGroup") || raw.has_property("CollisionGroupReplicate") {
                return None;
            }
            queued.as_u64()?
        }
    } else {
        let d = data?;
        let number = d.properties.get(key)?.as_u64()?;
        for name in ["CollisionGroup", "CollisionGroupReplicate"] {
            if d.properties.contains_key(name) && d.revisions.get(name) >= d.revisions.get(key) {
                return None;
            }
        }
        number
    };
    (value < 32).then_some(value as u8)
}

pub(super) fn newer_group_wire(node: &Node) -> bool {
    newer_wire(node, "CollisionGroup", "CollisionGroupReplicate")
}

pub(super) fn wire_wins_tie(wire: &str) -> bool {
    matches!(wire, "Part0Internal" | "Part1Internal")
}

fn projected_wire_wins(p: &ProjectedNode, public: &str, wire: &str) -> bool {
    if wire_wins_tie(wire) {
        p.has_property(wire) && p.raw().latest_key(wire, public) == wire
    } else {
        p.raw().latest_key(public, wire) == wire
    }
}

pub(super) fn newer_wire(node: &Node, public: &str, wire: &str) -> bool {
    if node.local_overrides.contains_key(public) { return false; }
    if let Some(p) = &node.projected {
        return projected_wire_wins(p, public, wire);
    }
    node.properties.contains_key(wire) &&
        (!node.properties.contains_key(public) ||
            node.revisions.get(wire) > node.revisions.get(public) ||
            (wire_wins_tie(wire)
                && node.revisions.get(wire) == node.revisions.get(public)))
}

fn read_entry_property(
    world: &World,
    id: &str,
    key: &str,
    entry: &world_nodes::NodeEntry,
) -> mlua::Result<Json> {
    let class_name = entry.class_name();
    // Legacy motion reports can arrive after a physics frame. Resolve them
    // here so direct script reads and welded members use the same sample.
    // Keep the raw revisions separate for per-field receipt checks.
    if matches!(key, "AssemblyLinearVelocity" | "AssemblyAngularVelocity")
        && entry.server_owned() && class_is_a(class_name, "BasePart")
    {
        let alias = if key == "AssemblyLinearVelocity" { "Velocity" } else { "RotVelocity" };
        let overridden = entry_local_data(entry).is_some_and(|data| {
            data.local_overrides.contains_key(key)
                || super::movement::received_joint_property_ref(data, key).is_some()
        });
        if !overridden && entry.full_node().map_or_else(
            || entry.projected().is_some_and(|p| projected_wire_wins(p, key, alias)),
            |node| newer_wire(node, key, alias),
        ) {
            return read_entry_property(world, id, alias, entry);
        }
    }
    if key == "CollisionGroup" && class_is_a(class_name, "BasePart") {
        if let Some(number) = received_group_id(world, id) {
            return Ok(Json::String(super::geometry::received_group_name(world, id, number)));
        }
    }
    if let Some(wire) = latest_wire_alias(key, class_name) {
        let use_wire = if let Some(node) = entry.full_node() {
            newer_wire(node, key, wire)
        } else {
            !entry_local_data(entry).is_some_and(|d| d.local_overrides.contains_key(key))
                && entry.projected().is_some_and(|p| projected_wire_wins(p,key,wire))
        };
        if use_wire {
            let raw = read_entry_property(world,id,wire,entry)?;
            if let Some(value) = super::world_aliases::from_wire(class_name,wire,&raw)
                .map_err(mlua::Error::RuntimeError)? {
                return Ok(value);
            }
        }
    }
    if key == "IsLoaded" && matches!(class_name, "ImageLabel" | "ImageButton") && world.assets.image_loaded(id) {
        return Ok(Json::Bool(true));
    }
    // BaseScript.Enabled is the modern spelling of the inverse of Disabled;
    // servers may replicate only one of them.
    if key == "Enabled" && matches!(class_name, "Script" | "LocalScript") {
        let has_enabled = entry
            .full_node()
            .is_some_and(|node| node.properties.contains_key("Enabled") || node.local_overrides.contains_key("Enabled"))
            || entry.projected().is_some_and(|p| p.property("Enabled").ok().flatten().is_some());
        if !has_enabled {
            if let Ok(disabled) = get_property_from_entry(world, id, "Disabled", entry) {
                if let Some(disabled) = disabled.as_bool() {
                    return Ok(json!(!disabled));
                }
            }
            return Ok(json!(true));
        }
    }
    // Terrain is always anchored: Roblox reads true and ignores a script
    // that sets it false (checked on a Roblox server, 6 Dec 2026). Servers
    // don't replicate it, so the BasePart default (false) showed instead.
    if key == "Anchored" && class_name == "Terrain" {
        return Ok(json!(true));
    }
    // Camera.NearPlaneZ reports the renderer's near clipping plane for the
    // camera the client renders the world with: workspace.CurrentCamera
    // reads -0.1, 0.1 studs ahead of the lens, while every other camera
    // (a ViewportFrame's camera, a spare Instance.new("Camera")) keeps the
    // engine's -0.5 (read on a real 0.751 client, 23 Dec 2026: CurrentCamera
    // -0.1, a ViewportFrame's ViewportCamera -0.5; Instance.new on a server
    // -0.5). The member is read-only and never replicated; only an imported
    // world state (never a live server) can carry its own value.
    if key == "NearPlaneZ" && class_is_a(class_name, "Camera") {
        let (set, held) = stored_parts(world, id, key);
        if let Some(value) = set.or(held).filter(|v| v.as_f64().is_some_and(f64::is_finite)) {
            return Ok(value);
        }
        let current = is_current_camera(world, id);
        return Ok(json!(if current { CLIENT_NEAR_PLANE_Z } else { CAMERA_NEAR_PLANE_Z }));
    }
    // AnimationConstraint exposes the old Motor6D read API as live views,
    // never cached copies: attachments may move, change frame or disappear.
    if class_name == "AnimationConstraint" && matches!(key, "Part0" | "Part1" | "C0" | "C1") {
        let slot = if matches!(key, "Part0" | "C0") { "Attachment0" } else { "Attachment1" };
        let attachment = get_property_from_entry(world, id, slot, entry).ok()
            .and_then(|value| ref_id(&value))
            .filter(|id| world.nodes.is_live(id) &&
                world.nodes.class_name(id).is_some_and(|c| class_is_a(c, "Attachment")));
        if let Some(att) = attachment {
            if key.starts_with('C') {
                return get_property_from_world(world, &att, "CFrame");
            }
            // Part0/Part1 refer to the physics endpoint, not an intervening bone.
            let part = super::joint_graph::attachment_part(world, att, |_| {}).ok().flatten();
            return Ok(part.map_or(Json::Null, |p| json!({"$ref": p})));
        }
        return constructor_default(class_name, key).map(|(value, _)| value);
    }
    // Humanoid.Torso is the deprecated name of RootPart (the root part, not
    // an R6 "Torso"): legacy camera and control scripts still read it.
    if key == "Torso" && class_name == "Humanoid" {
        return get_property_from_entry(world, id, "RootPart", entry);
    }
    // DataModel.lighting is the deprecated accessor of the Lighting service.
    if key == "lighting" && class_name == "DataModel" {
        if let Some(lighting) = world.services.get("Lighting") {
            return Ok(json!({"$ref": lighting.to_string()}));
        }
    }
    // Humanoid.LeftLeg/RightLeg are deprecated, unreplicated views of the
    // rig's legs: the upper leg on R15 (LeftUpperLeg/RightUpperLeg, read on
    // a real 0.751 client, 23 Dec 2026) and "Left Leg"/"Right Leg" on R6.
    // A value a script wrote takes precedence.
    if matches!(key, "LeftLeg" | "RightLeg") && class_name == "Humanoid" {
        let stored = entry
            .full_node()
            .and_then(|node| node.local_overrides.get(key).cloned());
        if let Some(value) = stored {
            return Ok(value);
        }
        return Ok(humanoid_leg(world, id, key, entry).map_or(Json::Null, |part| json!({"$ref": part})));
    }
    // Humanoid.RootPart is not replicated: Roblox derives it from the
    // humanoid's model (see humanoid_root_part).
    if key == "RootPart" && class_name == "Humanoid" {
        let stored = entry
            .full_node()
            .and_then(|node| node.local_overrides.get(key).cloned().or_else(|| node.properties.get(key).cloned()))
            .or_else(|| entry.projected().and_then(|p| p.property(key).ok().flatten()));
        if stored.as_ref().is_none_or(|v| v.is_null()) {
            let root = humanoid_root_part(world, id, entry);
            return Ok(root.map_or(Json::Null, |part| json!({"$ref": part})));
        }
    }
    // Animation.AnimationId reads the replicated AnimationContent first: a
    // default or empty AnimationId must not hide the real asset (the
    // character's Animate script loads every animation by AnimationId).
    if key == "AnimationId"
        && !entry.full_node().is_some_and(|node| node.local_overrides.contains_key(key))
    {
        if let Ok(value) = get_property_from_entry(world, id, "AnimationContent", entry) {
            if value.as_str().is_some_and(|v| !v.is_empty()) {
                return Ok(value);
            }
        }
    }
    if key == "BrickColor" && class_is_a(class_name, "BasePart") {
        if let Ok(color) = get_property_from_entry(world, id, "Color", entry) {
            return super::sequences::closest_brick_json(&color);
        }
    }
    if let Some(value) = derived_view(world, id, class_name, key, entry) {
        return Ok(value);
    }
    if let Some(node) = entry.full_node() {
        return get_property_from_node(world, id, key, node);
    }

    // Zero-materialization fast path for untouched projected stubs and overlays:
    // avoids allocating a temporary `Box<Node>`, 4 header `String`s, or cloning
    // `NodeData` overlays on every property read across 50k-100k parts.
    let projected = entry.projected().unwrap();
    let overlay = entry.overlay_data();

    if let Some(value) = session_property(world, class_name, key) {
        return Ok(value);
    }
    if class_name == "DataModel" && key == "JobId" {
        if let Some(value) = world.snapshot.get("job_id") {
            return value
                .as_str()
                .map(|job_id| json!(job_id))
                .ok_or_else(|| mlua::Error::RuntimeError("session JobId must be a string".into()));
        }
    }
    if key == "CFrame" && class_is_a(class_name, "Attachment") {
        return entry.with_node(|node| super::movement::attachment_frame(node));
    }
    if key == "Character"
        && class_name == "Player"
        && !projected.has_property(key)
        && overlay.is_none_or(|d| {
            d.properties.get("Character").is_none() && d.local_overrides.get("Character").is_none()
        })
    {
        if let Some(character) = character_named_for(world, entry.header_name().as_ref()) {
            return Ok(json!({"$ref": character}));
        }
    }
    if let Some(data) = overlay {
        if let Some(value) = data.local_overrides.get(key) {
            return Ok(value.clone());
        }
        if matches!(key, "Position" | "Orientation" | "Rotation")
            && class_is_a(class_name, "BasePart")
        {
            if let Some(frame) = super::movement::local_alias_frame(data, Some(projected), key) {
                if let Ok(value) = super::movement::part_alias_from_frame(frame, key) {
                    return Ok(value);
                }
            }
        }
        if !data.properties.is_empty() {
            return entry.with_node(|node| get_property_from_node(world, id, key, node));
        }
    } else if entry.is_parent_detached() && key == "Parent" {
        return Ok(Json::Null);
    }

    if matches!(key, "Position" | "Orientation" | "Rotation") && class_is_a(class_name, "BasePart")
    {
        if overlay
            .is_some_and(|d| d.local_overrides.contains_key("CFrame") || !d.revisions.is_empty())
        {
            return entry.with_node(|node| get_property_from_node(world, id, key, node));
        }
        if key == "Position" {
            match projected.property("Position") {
                Ok(Some(pos)) if !pos.is_null() => {
                    if projected.raw().property("CFrame").is_some_and(|cf| {
                        cf.get("$cframe").and_then(|v| v.get("position")).is_none() && cf.get("position").is_none()
                    }) {
                        return entry.with_node(|node| get_property_from_node(world, id, key, node));
                    }
                    return Ok(pos);
                }
                Err(_) if projected.property("CFrame").ok().flatten().is_some() => {
                    return Ok(json!({"$vector3": [0.0, 0.0, 0.0]}));
                }
                Ok(None) | Ok(Some(_)) if projected.raw().property("CFrame").is_some() => {
                    return entry.with_node(|node| get_property_from_node(world, id, key, node));
                }
                Ok(None) | Ok(Some(_)) => {}
                Err(err) => return Err(mlua::Error::RuntimeError(err)),
            }
        } else if let Some(cf) = projected.property("CFrame").map_err(mlua::Error::RuntimeError)? {
            if projected
                .property(key)
                .ok()
                .flatten()
                .is_some_and(|_| {
                    let rev_key = projected
                        .revision(key)
                        .ok()
                        .flatten()
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let rev_cf = projected
                        .revision("CFrame")
                        .ok()
                        .flatten()
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    rev_key > rev_cf
                })
            {
                // Explicit higher-revision Orientation/Rotation wins below.
            } else {
                return super::movement::part_alias_from_frame(&cf, key);
            }
        }
    }

    match key {
        "Name" => return Ok(Json::String(entry.header_name().into_owned())),
        "ClassName" => return Ok(Json::String(class_name.to_owned())),
        "Parent" => {
            return Ok(entry
                .parent_str()
                .map(|p| json!({"$ref": p.as_ref()}))
                .unwrap_or(Json::Null));
        }
        _ => {}
    }

    get_property_from_projected(
        world,
        class_name,
        entry.server_owned(),
        overlay.map(|d| &d.properties),
        projected,
        key,
    )
}

/// Values the live session supplies rather than replication: the measured
/// network data rates (Stats) and, in a private server, the join's private
/// server id and owner (DataModel). None leaves the ordinary lookup in charge.
fn session_property(world: &World, class_name: &str, key: &str) -> Option<Json> {
    match (class_name, key) {
        ("Stats", key) => {
            let render_field = match key {
                "RenderCPUFrameTime" => Some("cpuFrameMs"),
                "RenderGPUFrameTime" => Some("gpuFrameMs"),
                "SceneDrawcallCount" => Some("drawCalls"),
                "SceneTriangleCount" => Some("triangles"),
                "ShadowsDrawcallCount" => Some("shadowDrawCalls"),
                "ShadowsTriangleCount" => Some("shadowTriangles"),
                _ => None,
            };
            if let Some(field) = render_field {
                let observed = world.snapshot.get("session_stats")?.get("render_observed")?.get(field)?;
                // The renderer reports milliseconds; Stats reads seconds (a real
                // 0.751 client read RenderCPUFrameTime 0.0081, 23 Dec 2026).
                return if matches!(field, "drawCalls" | "triangles" | "shadowDrawCalls" | "shadowTriangles") {
                    observed.as_u64().map(Json::from)
                } else {
                    observed.as_f64().filter(|x| x.is_finite() && *x >= 0.).map(|ms| Json::from(ms / 1000.0))
                };
            }
            let field = match key {
                "DataReceiveKbps" => "data_receive_kbps",
                "DataSendKbps" => "data_send_kbps",
                "PhysicsReceiveKbps" => "physics_receive_kbps",
                "PhysicsSendKbps" => "physics_send_kbps",
                _ => return None,
            };
            world
                .snapshot
                .get("session_stats")?
                .get(field)?
                .as_f64()
                .filter(|value| value.is_finite() && *value >= 0.0)
                .map(|value| json!(value))
        }
        ("DataModel", "PrivateServerId" | "VIPServerId") => world
            .snapshot
            .get("private_server")?
            .get("id")?
            .as_str()
            .filter(|id| !id.is_empty())
            .map(|id| json!(id)),
        ("DataModel", "PrivateServerOwnerId" | "VIPServerOwnerId") => world
            .snapshot
            .get("private_server")?
            .get("owner_id")?
            .as_u64()
            .map(|id| json!(id)),
        _ => None,
    }
}

fn get_property_from_node(world: &World, id: &str, key: &str, node: &Node) -> mlua::Result<Json> {
    // The join response owns this ID; ordinary world replication omits it.
    if let Some(value) = session_property(world, &node.class_name, key) {
        return Ok(value);
    }
    if node.class_name == "DataModel" && key == "JobId" {
        if let Some(value) = world.snapshot.get("job_id") {
            return value
                .as_str()
                .map(|job_id| json!(job_id))
                .ok_or_else(|| mlua::Error::RuntimeError("session JobId must be a string".into()));
        }
    }
    if key == "CFrame" && class_is_a(&node.class_name, "Attachment") {
        return super::movement::attachment_frame(node);
    }
    // Streaming servers often create the character model before setting the
    // Player.Character reference. Resolve it by name so scripts and the
    // prediction pipeline see the character as soon as it exists.
    if key == "Character"
        && node.class_name == "Player"
        && !node.projected.as_ref().is_some_and(|p| p.has_property(key))
        && node.properties.get("Character").is_none()
        && node.local_overrides.get("Character").is_none()
    {
        if let Some(character) = character_named_for(world, &node.name) {
            return Ok(json!({"$ref": character}));
        }
    }
    if let Some(value) = node.local_overrides.get(key) {
        return Ok(value.clone());
    }
    if let Some(value) = super::movement::received_joint_property(node, key) {
        return Ok(value);
    }
    if let Some(value) = super::movement::part_transform_alias(node, key) {
        return value;
    }
    match key {
        "Name" => return Ok(json!(node.name)),
        "ClassName" => return Ok(json!(node.class_name)),
        "Parent" => {
            return Ok(node
                .parent
                .as_ref()
                .map(|p| json!({"$ref":p}))
                .unwrap_or(Json::Null));
        }
        _ => {}
    }
    if let Some(projected) = &node.projected {
        return get_property_from_projected(
            world,
            &node.class_name,
            node.server_owned,
            node.data.as_deref().map(|d| &d.properties),
            projected,
            key,
        );
    }
    if let Some(value) = node.properties.get(key) {
        if let Some(number) = value.as_i64() {
            if enum_property(world, &node.class_name, key) {
                if let Some(item) = enum_item_for(&node.class_name, key, number) {
                    return Ok(item);
                }
            }
        }
        return Ok(value.clone());
    }
    if let Some(wire_key) = super::world_aliases::wire_key(&node.class_name, key) {
        if let Some(value) = node.properties.get(wire_key) {
            validate_wire_alias_value(&node.class_name, wire_key, value)
                .map_err(mlua::Error::RuntimeError)?;
            return super::world_aliases::from_wire(&node.class_name, wire_key, value)
                .map_err(mlua::Error::RuntimeError)?
                .ok_or_else(|| {
                    mlua::Error::RuntimeError(format!(
                        "property '{key}' unavailable in snapshot for {} ({})",
                        node.class_name, node.class_name
                    ))
                });
        }
    }
    if node.class_name == "Workspace" {
        if let Some(value) = workspace_physics_setting(world, key) {
            return Ok(value);
        }
    }
    // AnimationContent is the modern content property; AnimationId is the
    // legacy ContentId accessor, so each resolves through the other.
    if key == "AnimationId" {
        if let Ok(value) = get_property_from_world(world, id, "AnimationContent") {
            if value.as_str().is_some_and(|v| !v.is_empty()) {
                return Ok(value);
            }
        }
    }
    // `TextureId`/`TextureID` are legacy spellings of Decal.Texture and
    // ImageLabel.Image.
    if matches!(key, "TextureId" | "TextureID") {
        for alias in ["Texture", "Image"] {
            if let Ok(value) = get_property_from_world(world, id, alias) {
                return Ok(value);
            }
        }
        if world.lightweight_assets {
            return Ok(json!(""));
        }
    }
    // An asset property lightweight mode dropped (`world_aliases::is_lightweight_asset`) is
    // one the world holds no value for, as if the server had left it out, so it reads its
    // default below. A real client never fails a read of a property its instance has; this
    // used to be an error, and Bee Swarm's BeeTypes (Decal.Texture) and ~25 modules that
    // require it stopped on it.
    if !node.server_owned {
        if let Some(default) = super::joint_graph::local_mode_default(&node.class_name, key) {
            return Ok(default);
        }
        if let Some(default) = local_part_mass_default(&node.class_name, key) {
            return Ok(default);
        }
    }
    // An object made here holds Roblox's constructor default for whatever it was not given
    // (measured on a server, see docs/property-defaults.md).
    if !node.server_owned {
        if let Some(value) = instance_new_default(&node.class_name, canonical_hidden_property_str(&node.class_name, key)) {
            return Ok(value);
        }
    }
    if let Some(default) = client_omitted_default(
        &node.class_name,
        key,
        node.received_creation_complete || world.tolerate_unknown_sets,
        !node.server_owned,
    ) {
        return Ok(default);
    }
    if node.received_creation_complete || world.tolerate_unknown_sets || !node.server_owned {
        let face = || node.properties.get("FontFace").cloned();
        if let Some(value) = not_replicated_default(&node.class_name, key, face) {
            return Ok(value);
        }
    }
    if let Some(value) = super::compat_members::client_default(&node.class_name, key) {
        return Ok(value);
    }
    // A fully received object omits properties that still hold their default.
    if node.server_owned && node.received_creation_complete {
        if let Some(value) = instance_new_default(&node.class_name, canonical_hidden_property_str(&node.class_name, key)) {
            return Ok(value);
        }
    }
    // Every Instance is Archivable unless set otherwise. Servers do not send
    // it for services, players or engine-made children (Lighting, PlayerGui,
    // TouchTransmitter, PackageLink...), which read true on a real client.
    // A record still arriving keeps its unknown answer.
    // JointsService and SpawnerService read false (on a real 0.751 client).
    if key == "Archivable" && !service_default_archivable(&node.class_name) {
        return Ok(Json::Bool(false));
    }
    if key == "Archivable"
        && (node.received_creation_complete || !node.server_owned || node.class_name == "DataModel"
            || world.services.get(node.class_name.as_str()).is_some_and(|sid| **sid == *node.id))
    {
        return Ok(Json::Bool(true));
    }
    Err(mlua::Error::RuntimeError(format!(
        "property '{key}' unavailable in snapshot for {} ({})",
        node.class_name, node.class_name
    )))
}

// Roblox's default property values for Instance.new objects, generated from
// rbx_reflection_database (see docs/property-defaults.md). Static data: it
// costs no memory until a lookup.
include!("instance_new_defaults.rs");
include!("not_replicated.rs");

fn is_not_replicated(class: &str, key: &str) -> bool {
    thread_local! {
        static KNOWN: PairMemo<bool> = RefCell::new(hashbrown::HashTable::new());
    }
    remembered_for_pair(&KNOWN, class, key, || {
        class_chain(class)
            .iter()
            .any(|c| NOT_REPLICATED.binary_search(&(c.as_str(), key)).is_ok())
    })
}

/// `Enum.Font` for a FontFace: the legacy font with the same family, weight
/// and style, else `Unknown` (as Roblox reports for faces with no enum).
fn font_enum_from_face(face: &Json) -> Option<Json> {
    let body = face.get("$font")?;
    let family = body.get("family")?.as_str()?;
    let weight = body.get("weight").and_then(Json::as_i64).unwrap_or(400);
    let style = body.get("style").and_then(Json::as_i64).unwrap_or(0);
    let name = family
        .strip_prefix("rbxasset://fonts/families/")
        .and_then(|f| f.strip_suffix(".json"));
    let value = name
        .and_then(|name| {
            super::misc_values::LEGACY_FONTS
                .iter()
                .position(|(n, w, st)| *n == name && i64::from(*w) == weight && i64::from(*st) == style)
        })
        .unwrap_or(100);
    enum_item_json("Font", value as i64)
}

/// Camera.NearPlaneZ on a client (see get_property_from_entry), as the
/// float32 the engine stores.
pub(super) const CLIENT_NEAR_PLANE_Z: f64 = -0.1_f32 as f64;
/// Camera.NearPlaneZ of a camera the client does not render with.
pub(super) const CAMERA_NEAR_PLANE_Z: f64 = -0.5;

/// Whether `id` is workspace.CurrentCamera, the camera the client renders
/// the world with. The client's camera is normally a local override even
/// on a received Workspace, so the local value is read first.
pub(crate) fn is_current_camera(world: &World, id: &str) -> bool {
    let Some(workspace) = world.services.get("Workspace") else { return false };
    if let Some(value) = local_fields(world, workspace).and_then(|d| d.get("CurrentCamera")) {
        return value.get("$ref").and_then(Json::as_str) == Some(id);
    }
    get_property_from_world(world, workspace, "CurrentCamera")
        .is_ok_and(|v| v.get("$ref").and_then(Json::as_str) == Some(id))
}

fn humanoid_is_r15(world: &World, id: &str, entry: &world_nodes::NodeEntry) -> bool {
    let rig = get_property_from_entry(world, id, "RigType", entry).ok();
    rig.as_ref().is_some_and(|rig| {
        rig.as_i64().or_else(|| rig["$enum"]["value"].as_i64()) == Some(1)
            || rig["$enum"]["name"].as_str() == Some("R15")
            || rig.as_str() == Some("R15")
    })
}

/// The live BasePart child of the humanoid's model with the given name.
fn humanoid_model_part(world: &World, id: &str, name: &str) -> Option<String> {
    let model = world.nodes.parent(id).flatten()?;
    world.nodes.child_named(&model, name, &world.node_order).filter(|part| {
        world.nodes.is_live(part) && world.nodes.class_name(part).is_some_and(|c| class_is_a(c, "BasePart"))
    })
}

/// The leg part Humanoid.LeftLeg/RightLeg names: the upper leg on R15 and
/// "Left Leg"/"Right Leg" on R6, a BasePart child of the humanoid's model.
fn humanoid_leg(world: &World, id: &str, key: &str, entry: &world_nodes::NodeEntry) -> Option<String> {
    let name = match (key, humanoid_is_r15(world, id, entry)) {
        ("LeftLeg", true) => "LeftUpperLeg",
        ("RightLeg", true) => "RightUpperLeg",
        ("LeftLeg", false) => "Left Leg",
        _ => "Right Leg",
    };
    humanoid_model_part(world, id, name)
}

/// Humanoid.RootPart (and its deprecated name Torso): the model's
/// HumanoidRootPart, else the rig's torso, UpperTorso on R15 and Torso on
/// R6. The 0.751 getter (sub_10311AD08) returns the cached root slot
/// (BodyPartR15.RootPart) and falls back to the cached UpperTorso slot on
/// R15, or the R6 root and Torso slots. A real 0.751 client read UpperTorso
/// for an R15 display mannequin without a HumanoidRootPart (Brookhaven,
/// 23 Dec 2026). The slots are taken here to be the model's children of
/// those names, as Roblox's older Humanoid did (HumanoidRootPart, else
/// Torso); the slot writers were not traced.
fn humanoid_root_part(world: &World, id: &str, entry: &world_nodes::NodeEntry) -> Option<String> {
    humanoid_model_part(world, id, "HumanoidRootPart").or_else(|| {
        let torso = if humanoid_is_r15(world, id, entry) { "UpperTorso" } else { "Torso" };
        humanoid_model_part(world, id, torso)
    })
}

/// A property Roblox does not store but computes from another one (checked on a
/// server): a BrickColor twin of a Color3 (`BackgroundColor`, `TextColor`, `HeadColor`)
/// is the closest brick colour, `Font` is the legacy font of `FontFace`, and `FontSize`
/// is the smallest legacy size that holds `TextSize`.
fn derived_view(
    world: &World,
    id: &str,
    class: &str,
    key: &str,
    entry: &world_nodes::NodeEntry,
) -> Option<Json> {
    if let Some(twin) = super::reflection::brick_color_twin(class, key) {
        let color = get_property_from_entry(world, id, twin, entry).ok()?;
        return super::sequences::closest_brick_json(&color).ok();
    }
    match key {
        "Throttle" | "Steer" if class == "VehicleSeat" => {
            let source = if key == "Throttle" { "ThrottleFloat" } else { "SteerFloat" };
            let input = get_property_from_entry(world, id, source, entry).ok()?.as_f64()?;
            Some(Json::from(input.clamp(-1., 1.).round() as i64))
        }
        "PrimaryAxis" | "SecondaryAxis" | "LookAtPosition" if class == "AlignOrientation" => {
            let goal = get_property_from_entry(world, id, "CFrame", entry).ok()?;
            super::movement::goal_axis(&goal, key).ok()
        }
        "Font" if super::reflection::derives_font(class) => {
            let face = get_property_from_entry(world, id, "FontFace", entry).ok()?;
            font_enum_from_face(&face)
        }
        "FontSize" if super::reflection::derives_font(class) => {
            let size = get_property_from_entry(world, id, "TextSize", entry).ok()?.as_f64()?;
            enum_item_json("FontSize", font_size_for(size))
        }
        "GuiState" if class_is_a(class, "GuiObject") =>
            enum_item_json("GuiState", super::gui::interaction::state(world, id) as i64),
        // Sparkles.Color is the tint relative to the texture's own colour (the
        // default SparkleColor, 144/25/255): SparkleColor 9/137/207 reads Color
        // 16/1397/207, components above 1 kept (read on a real 0.751 client,
        // 23 Dec 2026).
        "Color" if class == "Sparkles" => {
            let sparkle = color3_parts(&get_property_from_entry(world, id, "SparkleColor", entry).ok()?)?;
            let tint: Vec<f64> = sparkle.iter().zip(SPARKLE_BASE).map(|(c, base)| c / base).collect();
            Some(json!({"$color3": tint}))
        }
        // ParticleEmitter.VelocitySpread is SpreadAngle.X (read on a real 0.751
        // client, 23 Dec 2026: SpreadAngle 20, 20 reads 20).
        "VelocitySpread" if class_is_a(class, "ParticleEmitter") => {
            let spread = get_property_from_entry(world, id, "SpreadAngle", entry).ok()?;
            let x = spread.get("$vector2")?.get(0)?;
            super::values::json_number(x).ok().map(|_| x.clone())
        }
        // LocalizedText is the text after localization; Rove applies no
        // translation, so it is Text (read on a real 0.751 client, 23 Dec 2026,
        // on received labels in ReplicatedStorage, AutoLocalize on and off: the
        // label's Text). The engine writes it when Text is written, not at
        // construction: a fresh TextLabel reads "" while its Text is the
        // default "Label" (read on a real 0.751 client, 23 Dec 2026). Since it
        // happens with AutoLocalize off too, it is not the localization pass.
        "LocalizedText" if matches!(class, "TextLabel" | "TextButton" | "TextBox") => {
            if let Some(styled) = world.styling.applied_value(world, id, "Text") {
                return Some(styled);
            }
            if matches!(stored_parts(world, id, "Text"), (None, None)) {
                return Some(json!(""));
            }
            get_property_from_entry(world, id, "Text", entry).ok()
        }
        "ContentText" if matches!(class, "TextLabel" | "TextButton" | "TextBox") => {
            let read = |field: &str| world.styling.applied_value(world, id, field)
                .or_else(|| get_property_from_entry(world, id, field, entry).ok());
            Some(super::gui::content_text(read("Text")?, read("RichText") == Some(Json::Bool(true))))
        }
        _ => None,
    }
}

/// Sparkles' texture colour, the default SparkleColor (144, 25, 255) as stored.
const SPARKLE_BASE: [f64; 3] = [0.5647059082984924, 0.09803922474384308, 1.0];

fn color3_parts(value: &Json) -> Option<[f64; 3]> {
    let parts = value.get("$color3")?.as_array()?;
    match parts.as_slice() {
        [r, g, b] => Some([r.as_f64()?, g.as_f64()?, b.as_f64()?]),
        _ => None,
    }
}

/// Whether `derived_view` computes `key` for this class, from another property.
fn derived_from_other(class: &str, key: &str) -> bool {
    super::reflection::brick_color_twin(class, key).is_some()
        || (matches!(key, "Font" | "FontSize") && super::reflection::derives_font(class))
        || (key == "Color" && class == "Sparkles")
        || (key == "VelocitySpread" && class_is_a(class, "ParticleEmitter"))
        || (key == "LocalizedText" && matches!(class, "TextLabel" | "TextButton" | "TextBox"))
}

/// Legacy `Enum.FontSize` values by size, smallest first; Size42 is never chosen.
const FONT_SIZES: [(f64, i64); 14] = [
    (8.0, 0), (9.0, 1), (10.0, 2), (11.0, 3), (12.0, 4), (14.0, 5), (18.0, 6),
    (24.0, 7), (28.0, 10), (32.0, 11), (36.0, 8), (48.0, 9), (60.0, 13), (96.0, 14),
];

/// Roblox (checked): the size truncated, then the smallest legacy size at least that big
/// (13 gives Size14, 40 gives Size48, anything over 60 Size96).
fn font_size_for(size: f64) -> i64 {
    let size = size.trunc();
    FONT_SIZES.iter().find(|(s, _)| *s >= size).map_or(14, |(_, v)| *v)
}

fn font_size_points(value: &Json) -> Option<f64> {
    let item = value.get("$enum")?.get("value")?.as_i64()?;
    FONT_SIZES.iter().find(|(_, v)| *v == item).map(|(s, _)| *s)
        .or((item == 12).then_some(42.0))
}

/// `Font.fromEnum` of a `Font` enum item, as the FontFace it sets.
fn font_face_from_enum(value: &Json) -> Option<Json> {
    let item = value.get("$enum")?.get("value")?.as_u64()?;
    let (name, weight, style) = *super::misc_values::LEGACY_FONTS.get(item as usize)?;
    Some(json!({"$font":{"family":format!("rbxasset://fonts/families/{name}.json"),"weight":weight,"style":style}}))
}

/// The computed property `key` is the source of, and whether its change is signalled
/// before the source's own.
fn derived_of(class: &str, key: &str) -> Option<(String, bool)> {
    if let Some(view) = key.strip_suffix('3') {
        if super::reflection::brick_color_twin(class, view) == Some(key) {
            return Some((view.to_owned(), true));
        }
        return None;
    }
    match key {
        "ThrottleFloat" if class == "VehicleSeat" => Some(("Throttle".into(), false)),
        "SteerFloat" if class == "VehicleSeat" => Some(("Steer".into(), false)),
        "FontFace" if super::reflection::derives_font(class) => Some(("Font".into(), false)),
        "TextSize" if super::reflection::derives_font(class) => Some(("FontSize".into(), false)),
        "Interactable" if class_is_a(class, "GuiObject") => Some(("GuiState".into(), false)),
        "SparkleColor" if class == "Sparkles" => Some(("Color".into(), false)),
        "SpreadAngle" if class_is_a(class, "ParticleEmitter") => Some(("VelocitySpread".into(), false)),
        "Text" | "RichText" if matches!(class, "TextLabel" | "TextButton" | "TextBox") =>
            Some(("ContentText".into(), false)),
        _ => None,
    }
}

/// A write of a computed property goes to the property it is computed from.
fn derived_write(class: &str, key: &str, value: &Json) -> mlua::Result<Option<(&'static str, Json)>> {
    // Local writes have no per-property network revision. Keep one source
    // of truth even when switching input APIs several times in one frame.
    if class == "VehicleSeat" && matches!(key, "Throttle" | "Steer") {
        let source = if key == "Throttle" { "ThrottleFloat" } else { "SteerFloat" };
        let input = value.as_f64().ok_or_else(|| mlua::Error::RuntimeError(
            format!("VehicleSeat.{key} expects a number")
        ))?;
        return Ok(Some((source, Json::from(input.trunc().clamp(-1., 1.)))));
    }
    if let Some(twin) = super::reflection::brick_color_twin(class, key) {
        return Ok(Some((twin, super::sequences::brick_color3_json(value)?)));
    }
    if class == "Sparkles" && key == "Color" {
        if let Some(tint) = color3_parts(value) {
            let sparkle: Vec<f64> = tint.iter().zip(SPARKLE_BASE).map(|(c, base)| c * base).collect();
            return Ok(Some(("SparkleColor", json!({"$color3": sparkle}))));
        }
        return Ok(None);
    }
    // Setting the old single spread sets both axes of SpreadAngle.
    if key == "VelocitySpread" && class_is_a(class, "ParticleEmitter") {
        // Infinite and NaN spreads stay so (real 0.751 client: VelocitySpread = -1e300
        // reads -inf, 0/0 reads nan); they arrive as tagged numbers.
        let spread = super::values::json_number(value).ok().map(|_| value.clone());
        return Ok(spread.map(|spread| ("SpreadAngle", json!({"$vector2": [spread.clone(), spread]}))));
    }
    if !super::reflection::derives_font(class) {
        return Ok(None);
    }
    Ok(match key {
        "Font" => font_face_from_enum(value).map(|face| ("FontFace", face)),
        "FontSize" => font_size_points(value).map(|size| ("TextSize", json!(size))),
        _ => None,
    })
}

fn enum_item_json(enum_type: &str, value: i64) -> Option<Json> {
    let name = super::enums::catalog_name(enum_type, value)?;
    Some(json!({"$enum": {"type": enum_type, "name": name, "value": value}}))
}

/// A property Roblox never replicates, on an object the server sent: the
/// client sees the class default (or, for `Font`, the face's legacy font).
fn not_replicated_default(class: &str, key: &str, face: impl FnOnce() -> Option<Json>) -> Option<Json> {
    if !is_not_replicated(class, key) {
        return super::compat_members::client_default(class, key);
    }
    if key == "Font" {
        if let Some(font) = face().as_ref().and_then(font_enum_from_face) {
            return Some(font);
        }
    }
    instance_new_default(class, key)
}

pub(crate) fn instance_new_default(class: &str, key: &str) -> Option<Json> {
    // Physics state Rove computes (assembly motion and mass, pose): a fixed
    // default here would shadow the live value for parts scripts create.
    if computed_physics_property(key) {
        return None;
    }
    // Decoded once per name pair: every read of a property an object holds
    // no value for (most of a new object's) ends here.
    thread_local! {
        static KNOWN: PairMemo<Option<Json>> = RefCell::new(hashbrown::HashTable::new());
    }
    remembered_for_pair(&KNOWN, class, key, || measured_instance_new_default(class, key))
}

/// Test hook: the remembered default and replication answers are the ones
/// computed fresh, for every name pair of the tables and a few others.
#[cfg(test)]
pub(super) fn check_pair_memos() -> Result<usize, String> {
    let mut pairs: Vec<(String, String)> = INSTANCE_NEW_DEFAULTS
        .iter()
        .map(|(c, k, _)| (c.to_string(), k.to_string()))
        .chain(NOT_REPLICATED.iter().map(|(c, k)| (c.to_string(), k.to_string())))
        .collect();
    for (class, key) in [("Part", "Anchored"), ("Part", "Velocity"), ("MeshPart", "Transparency"),
        ("NotAClass", "Name"), ("Frame", "NotAProperty"), ("TextLabel", "Font"), ("", "")] {
        pairs.push((class.into(), key.into()));
    }
    for round in 0..2 {
        for (class, key) in &pairs {
            let fresh = (!computed_physics_property(key)).then(|| measured_instance_new_default(class, key)).flatten();
            if instance_new_default(class, key) != fresh {
                return Err(format!("default of {class}.{key} (round {round})"));
            }
            let walked = class_chain(class).iter().any(|c| NOT_REPLICATED.binary_search(&(c.as_str(), key.as_str())).is_ok());
            if is_not_replicated(class, key) != walked {
                return Err(format!("replication of {class}.{key} (round {round})"));
            }
        }
    }
    Ok(pairs.len())
}

fn measured_instance_new_default(class: &str, key: &str) -> Option<Json> {
    let index = INSTANCE_NEW_DEFAULTS
        .binary_search_by(|(c, k, _)| (*c, *k).cmp(&(class, key)))
        .ok()?;
    let mut value: Json = serde_json::from_str(INSTANCE_NEW_DEFAULTS[index].2).ok()?;
    // The measured table keeps enums as type + value; engine code reads
    // `/$enum/name` too (camera projection, physics modes, ...), so add it.
    if let Some(item) = value.get_mut("$enum").and_then(Json::as_object_mut) {
        if !item.contains_key("name") {
            let (Some(kind), Some(number)) = (item.get("type").and_then(Json::as_str), item.get("value").and_then(Json::as_i64)) else {
                return Some(value);
            };
            if let Some(name) = super::enums::catalog_name(kind, number) {
                item.insert("name".into(), json!(name));
            }
        }
    }
    Some(value)
}

/// Last resort when a script reads a property Rove has no value for: an
/// object the script created itself answers Roblox's default instead of an
/// error. Rove's own default logic has already run by this point. A server
/// object still arriving is left to `reflection::member_fallback`, which answers
/// the class default for a declared property (a real client never fails it).
fn default_for_unavailable(ctx: &WorldRef, id: &str, key: &str, error: &mlua::Error) -> Option<Json> {
    if !unavailable_in_snapshot(error) {
        return None;
    }
    if let Some(value) = super::geometry::unreported_motion(ctx, id, key) {
        return Some(value);
    }
    // Motion reaches a client through physics replication, not as properties: a
    // received part the server never sent motion for (anchored, or at rest since it
    // streamed in, which is most of a map) is still, and Roblox reads zero. Live
    // places sent ~97% of their parts this way, and every velocity read errored.
    // The legacy names read the assembly motion `unreported_motion` resolves.
    if matches!(key, "Velocity" | "RotVelocity") && is_a(ctx, id, "BasePart") {
        let assembly = if key == "Velocity" { "AssemblyLinearVelocity" } else { "AssemblyAngularVelocity" };
        return Some(get_property(ctx, id, assembly).unwrap_or_else(|_| json!({"$vector3":[0, 0, 0]})));
    }
    // A server leaves a property out when it has the class default, so on an instance
    // received in full a missing property reads as that default, as on one made here.
    if !holds_all_it_received(ctx, id) {
        return None;
    }
    let world = ctx.borrow();
    let class = world.nodes.class_name(id)?;
    instance_new_default(class, canonical_hidden_property_str(class, key))
        .or_else(|| super::compat_members::client_default(class, key))
}

/// The value a script reading `instance[key]` gets, in the world's JSON form: what the
/// world holds, else the default a real client holds for a property the server left out
/// because it still has its default (or has not sent yet). Engine code that acts on a
/// property's current value for a script (a tween's start value, a model's pivot and
/// bounds, a part's mass) reads it here, so a property Rove holds no value for gives what
/// the script would read instead of failing: a real client never fails such a read, and
/// Lighting.FogEnd, which servers leave out while it holds its default, made every
/// TweenService:Create on it fail. Spatial queries keep skipping a part whose place is
/// not known yet rather than putting it at the default pose.
pub(crate) fn effective_property(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Json> {
    match get_property(ctx, id, key) {
        Err(error) if unavailable_in_snapshot(&error) => default_for_unavailable(ctx, id, key, &error)
            .or_else(|| super::reflection::unheld_property_value(ctx, id, key))
            .ok_or(error),
        other => other,
    }
}

/// Whether what this instance does not hold has its default: it was made here, or it was
/// received with all of its properties (or the session treats every instance that way).
pub(crate) fn holds_all_it_received(ctx: &WorldRef, id: &str) -> bool {
    {
        let world = ctx.borrow();
        if world.tolerate_unknown_sets || world.nodes.server_owned(id) == Some(false) {
            return true;
        }
    }
    received_creation_complete(ctx, id)
}

fn computed_physics_property(key: &str) -> bool {
    matches!(
        key,
        "AssemblyLinearVelocity" | "AssemblyAngularVelocity" | "AssemblyCenterOfMass" | "AssemblyMass"
            | "AssemblyRootPart" | "Velocity" | "RotVelocity" | "Mass" | "CenterOfMass"
    )
}

// Physics reads the world without a Lua state. Resolve host snapshot values
// after explicit properties and before constructor defaults in both stores.
fn workspace_physics_setting(world: &World, key: &str) -> Option<Json> {
    let raw = world.snapshot.get("client_api")?.get("workspaceSettings")?.get(key)?;
    let finite = |v: &Json| v.as_f64().map(|v| v as f32).filter(|v| v.is_finite());
    match key {
        "FallHeightEnabled" | "TouchesUseCollisionGroups" => raw.as_bool().map(Json::Bool),
        "FluidForces" => {
            let code = super::client_data::enum_code(key, raw)?;
            enum_item_json(key, i64::from(code))
        }
        "FallenPartsDestroyHeight" => Some(json!(finite(raw)? as f64)),
        "Gravity" | "AirDensity" | "AirTurbulenceIntensity" => {
            let value = finite(raw)?;
            (value >= 0.).then(|| json!(value as f64))
        }
        "GlobalWind" => {
            let [x, y, z] = raw.get("$vector3").unwrap_or(raw).as_array()?.as_slice() else {
                return None;
            };
            Some(json!({"$vector3":[finite(x)? as f64, finite(y)? as f64, finite(z)? as f64]}))
        }
        _ => None,
    }
}

/// Extra motion and size fields received before the shared record existed.
/// Spatial readers must prefer the current projection, including derived
/// aliases and explicit nil, just like get_property_from_projected.
pub(super) fn queued_spatial_field<'a>(node: &'a Node, key: &str) -> Option<&'a Json> {
    let view = node.projected.as_ref()?;
    let value = node.properties.local(key)?;
    if view.has_property(key) || view.property(key).ok()?.is_some() {
        return None;
    }
    Some(value)
}

fn get_property_from_projected(
    world: &World,
    class_name: &str,
    server_owned: bool,
    local_properties: Option<&super::property_map::PropertyMap>,
    projected: &ProjectedNode,
    key: &str,
) -> mlua::Result<Json> {
    let mut received = projected.property(key).map_err(mlua::Error::RuntimeError)?;
    if received.is_none() && !projected.has_property(key) {
        // Queued fields are still received data: normalize enum numbers just
        // as for a value read directly from the shared snapshot.
        received = local_properties.and_then(|props| props.local(key)).cloned();
    }
    let received = received
        .filter(|value| !value.is_null() || value_object_default(class_name, key).is_none());
    if let Some(value) = received {
        if let Some(number) = value.as_i64() {
            if enum_property(world, class_name, key) {
                if let Some(item) = enum_item_for(class_name, key, number) {
                    return Ok(item);
                }
            }
        }
        return Ok(value);
    }
    let projected_complete =
        projected.raw().record_field("received_creation_complete") == Some(Json::Bool(true));
    if key == "PivotOffset" && projected_complete {
        if let Some(value) = constructor_class(class_name)
            .and_then(|class| class.get("properties"))
            .and_then(|properties| properties.get(key))
            .and_then(|property| property.get("value"))
        {
            return Ok(value.clone());
        }
    }
    if class_name == "Player" && key == "Character" && projected_complete {
        return Ok(Json::Null);
    }
    if let Some(wire_key) = super::world_aliases::wire_key(class_name, key) {
        if let Some(value) = projected
            .property(wire_key)
            .map_err(mlua::Error::RuntimeError)?
            .or_else(|| {
                let queued = local_properties?.local(wire_key)?;
                (!projected.has_property(wire_key) && !projected.has_property(key))
                    .then(|| queued.clone())
            })
        {
            validate_wire_alias_value(class_name, wire_key, &value)
                .map_err(mlua::Error::RuntimeError)?;
            return super::world_aliases::from_wire(class_name, wire_key, &value)
                .map_err(mlua::Error::RuntimeError)?
                .ok_or_else(|| {
                    mlua::Error::RuntimeError(format!(
                        "property '{key}' unavailable in snapshot for {class_name} ({class_name})"
                    ))
                });
        }
    }
    if class_name == "Workspace" {
        if let Some(value) = workspace_physics_setting(world, key) {
            return Ok(value);
        }
    }
    if projected_complete {
        if let Some(value) = player_constructor_default(class_name, key) {
            return Ok(value);
        }
        if !computed_physics_property(key) || !class_is_a(class_name, "BasePart") {
            if let Ok((value, _)) = constructor_default(class_name, key) {
                return Ok(value);
            }
        }
        // The server leaves out properties that still hold their default
        // when it creates an object; a Roblox client fills them from the
        // class defaults (ImageLabel.ImageColor3, Shirt.Color3, chat config).
        if let Some(value) = instance_new_default(class_name, canonical_hidden_property_str(class_name, key)) {
            return Ok(value);
        }
    }
    if let Some(value) = client_omitted_default(
        class_name,
        key,
        projected_complete || world.tolerate_unknown_sets,
        !server_owned,
    ) {
        return Ok(value);
    }
    if matches!(key, "TextureId" | "TextureID") {
        if let Some(props) = local_properties {
            for alias in ["Texture", "Image"] {
                if let Some(value) = props.get(alias) {
                    return Ok(value.clone());
                }
            }
        }
        if world.lightweight_assets {
            return Ok(json!(""));
        }
    }
    // A dropped lightweight asset property reads as an omitted one, as for a held node.
    if projected_complete || world.tolerate_unknown_sets {
        let face = || projected.property("FontFace").ok().flatten();
        if let Some(value) = not_replicated_default(class_name, key, face) {
            return Ok(value);
        }
    }
    if let Some(value) = super::compat_members::client_default(class_name, key) {
        return Ok(value);
    }
    // As for a held node: Archivable reads true on whatever the server sent
    // whole (services, players, TouchTransmitter, PackageLink...).
    if key == "Archivable"
        && (projected_complete || !server_owned || class_name == "DataModel"
            || world.services.contains_key(class_name))
    {
        return Ok(Json::Bool(true));
    }
    Err(mlua::Error::RuntimeError(format!(
        "property '{key}' unavailable in snapshot for {class_name} ({class_name})"
    )))
}

/// Engine defaults for client-side properties that replication omits.
fn client_omitted_default(class: &str, key: &str, complete: bool, local: bool) -> Option<Json> {
    // Facial weights are client-only, even on incomplete received heads.
    // CustomFaceControls inherits them but has no constructor defaults of its own.
    if matches!(class, "FaceControls" | "CustomFaceControls") && face_channel(key) {
        return instance_new_default("FaceControls", key);
    }
    // Value objects always answer their typed empty `Value`.
    if let Some(default) = value_object_default(class, key) {
        return Some(default);
    }
    // Never replicated, so every client holds Roblox's default, whatever else of the
    // instance was received.
    if key == "SourceAssetId" {
        return Some(json!(-1));
    }
    // InputBinding is client-built by PlayerModule; replicated copies omit
    // most defaults (scale vectors, thresholds, enum directions).
    if class == "InputBinding" {
        return input_binding_default(key);
    }
    if class == "Player" {
        return match key {
            "Team" | "ReplicationFocus" => Some(Json::Null),
            "TeamColor" => Some(json!({"$brickcolor":194})),
            "HasVerifiedBadge" => Some(json!(false)),
            "AgeChecked" => enum_item_for("Player", key, 0),
            "LocaleId" => Some(json!("en-us")),
            "MembershipType" => Some(json!({"$enum":{"type":"MembershipType","name":"None","value":0}})),
            "AccountAge" => Some(json!(0)),
            "IsUnder13" | "Neutral" => Some(json!(true)),
            _ => None,
        };
    }
    if class == "Humanoid" && (complete || local) {
        return match key {
            "FloorMaterial" => {
                Some(json!({"$enum":{"type":"Material","name":"Plastic","value":256}}))
            }
            "MoveDirection" => Some(json!({"$vector3":[0,0,0]})),
            _ => None,
        };
    }
    if class == "Stats" {
        return match key {
            "DataSendKbps" | "DataReceiveKbps" | "PhysicsSendKbps" | "PhysicsReceiveKbps" => {
                Some(json!(0.0))
            }
            "FrameTime" | "HeartbeatTime" | "PhysicsStepTime" => Some(json!(1.0 / 60.0)),
            // The same 1/60 s frame in milliseconds, as a real client reports
            // HeartbeatTimeMs = HeartbeatTime * 1000 (read on a real 0.751
            // client, 23 Dec 2026).
            "HeartbeatTimeMs" | "PhysicsStepTimeMs" => Some(json!(1000.0 / 60.0)),
            "InstanceCount" | "PrimitivesCount" | "MovingPrimitivesCount" | "ContactsCount"
            | "SceneDrawcallCount" | "SceneTriangleCount" | "ShadowsDrawcallCount"
            | "ShadowsTriangleCount" | "UI2DDrawcallCount" | "UI2DTriangleCount"
            | "UI3DDrawcallCount" | "UI3DTriangleCount" => Some(json!(0)),
            "RenderCPUFrameTime" | "RenderGPUFrameTime" => Some(json!(0.0)),
            // A real client reports false unless memory tracking was turned on
            // (read on a real 0.751 client, 23 Dec 2026).
            "MemoryTrackingEnabled" => Some(json!(false)),
            _ => None,
        };
    }
    if class == "DataModel" {
        return match key {
            "CreatorType" => Some(json!({"$enum":{"type":"CreatorType","name":"User","value":0}})),
            "CreatorId" => Some(json!(0)),
            // The joined server's place and universe (0 offline, as in Studio).
            "PlaceId" | "GameId" => Some(json!(0)),
            "PlaceVersion" => Some(json!(0)),
            "ServerRegion" => Some(json!("")),
            "Genre" => Some(json!({"$enum":{"type":"Genre","name":"All","value":0}})),
            _ => None,
        };
    }
    // BaseParts created locally or with complete/live creation answer Part
    // defaults when omitted; incomplete partial captures keep missing
    // transforms/sizes unknown.
    let ancestry = class_chain(class);
    if (complete || local) && class != "Terrain" && ancestry.iter().any(|c| c == "BasePart") {
        match key {
            "Size" => return Some(json!({"$vector3":[4, 1, 2]})),
            "Position" => return Some(json!({"$vector3":[0, 0, 0]})),
            "CFrame" => {
                return Some(json!({"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}))
            }
            _ => {}
        }
    }
    if class == "Terrain" {
        return match key {
            // Terrain's Size and ExtentsSize are always 2044 x 252 x 2044,
            // whatever voxels it holds (checked empty, filled near and far,
            // cleared; read again on a real 0.751 client, 23 Dec 2026).
            "Size" | "ExtentsSize" => Some(json!({"$vector3":super::geometry::part_mass_properties::TERRAIN_SIZE})),
            "Position" => Some(json!({"$vector3":[0, 0, 0]})),
            "CFrame" => Some(json!({"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}})),
            "PivotOffset" => Some(json!({"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}})),
            "IsSmooth" => Some(json!(true)),
            "WaterColor" => Some(json!({"$color3":[0.05,0.33,0.36]})),
            "WaterWaveSize" => Some(json!(0.15_f32 as f64)),
            "WaterWaveSpeed" => Some(json!(10.0)),
            "WaterTransparency" => Some(json!(0.3_f32 as f64)),
            "WaterReflectance" => Some(json!(1.0)),
            // The server leaves Decoration out while it holds its default,
            // false: Brookhaven sends none and reads false on a real 0.751
            // client (23 Dec 2026); Work at a Pizza Place sends true.
            "Decoration" => Some(json!(false)),
            "MaxExtents" => Some(json!({"$region3int16":[[-32000,-32000,-32000],[32000,32000,32000]]})),
            _ => None,
        };
    }
    if class == "InputAction" {
        return match key {
            "Enabled" | "Editor" => Some(json!(true)),
            "DisplayName" => Some(json!("")),
            "Type" => Some(json!({"$enum":{"type":"InputActionType","name":"Bool","value":0}})),
            "PreferredBinding" => Some(Json::Null),
            "BoolState" => Some(json!(false)),
            "Direction1DState" => Some(json!(0)),
            "Direction2DState" | "ViewportPositionState" => Some(json!({"$vector2":[0,0]})),
            "Direction3DState" => Some(json!({"$vector3":[0,0,0]})),
            _ => None,
        };
    }
    if class == "InputContext" {
        return match key {
            "Enabled" => Some(json!(true)),
            "Priority" => Some(json!(1000)),
            "Sink" | "Editor" => Some(json!(false)),
            _ => None,
        };
    }
    // GUI layout defaults live in the GuiObject/GuiBase2d base classes and are
    // omitted for freshly created UI. Streaming servers therefore hand scripts
    // Frames without Position/AnchorPoint/SizeConstraint, which used to break
    // every responsive layout. Supply the engine defaults.
    if ancestry.iter().any(|c| c == "GuiObject") {
        if let Some(default) = gui_object_default(key) {
            return Some(default);
        }
    }
    if ancestry.iter().any(|c| c == "GuiBase2d") {
        return gui_base_default(key);
    }
    None
}

/// Empty `Value` for each replicable value-holder class.
fn value_object_default(class: &str, key: &str) -> Option<Json> {
    if key != "Value" {
        return None;
    }
    let value = match class {
        "NumberValue" | "IntValue" | "FloatValue" | "DoubleConstrainedValue"
        | "IntConstrainedValue" => json!(0),
        "StringValue" => json!(""),
        "BoolValue" => json!(false),
        "Vector3Value" => json!({"$vector3":[0,0,0]}),
        "Vector2Value" => json!({"$vector2":[0,0]}),
        "Color3Value" => json!({"$color3":[0,0,0]}),
        "CFrameValue" => {
            json!({"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}})
        }
        "BrickColorValue" => json!({"$brickcolor":194}),
        "RayValue" => json!({"$ray":[{"$vector3":[0,0,0]},{"$vector3":[0,0,-1]}]}),
        "ObjectValue" => Json::Null,
        _ => return None,
    };
    Some(value)
}

/// Client-owned `InputBinding` defaults that replication omits.
fn input_binding_default(key: &str) -> Option<Json> {
    let key_enum = |name: &str| json!({"$enum":{"type":"KeyCode","name":name,"value":0}});
    let value = match key {
        "Vector2Scale" => json!({"$vector2":[1,1]}),
        "Vector3Scale" => json!({"$vector3":[1,1,1]}),
        "PressedThreshold" => json!(0.5),
        "ReleasedThreshold" => json!(0.20000000298023224),
        "ResponseCurve" => json!(1),
        "Scale" => json!(1),
        "PointerIndex" => json!(0),
        "ClampMagnitudeToOne" => json!(true),
        "DisplayName" => json!(""),
        "Type" => json!({"$enum":{"type":"InputBindingType","name":"Automatic","value":0}}),
        "UIButton" | "UIModifier" => Json::Null,
        "Forward" | "Backward" | "Left" | "Right" | "Up" | "Down" => key_enum("None"),
        "KeyCode" | "PrimaryModifier" | "SecondaryModifier" => key_enum("None"),
        _ => return None,
    };
    Some(value)
}

fn gui_base_default(key: &str) -> Option<Json> {
    let value = match key {
        "Rotation" => json!(0),
        "Localize" | "AutoLocalize" => json!(true),
        "SelectionOrder" | "SelectionGroup" => json!(0),
        "SelectionImageObject" | "RootLocalizationTable" => Json::Null,
        "Archivable" | "archivable" => json!(true),
        _ => return None,
    };
    Some(value)
}

/// Inherited `GuiObject` defaults that replication omits. Values match the
/// engine constructor; `Position`/`Size` default to zero UDim2 and
/// `AnchorPoint` to zero Vector2, which is what responsive layouts expect.
fn gui_object_default(key: &str) -> Option<Json> {
    let value = match key {
        "Position" => json!({"$udim2":[{"$udim":[0,0]},{"$udim":[0,0]}]}),
        "Size" => json!({"$udim2":[{"$udim":[0,0]},{"$udim":[0,0]}]}),
        "AnchorPoint" => json!({"$vector2":[0,0]}),
        "BackgroundColor3" => json!({"$color3":[1,1,1]}),
        "BackgroundTransparency" | "Transparency" => json!(0),
        "BorderColor3" => json!({"$color3":[0,0,0]}),
        "BorderSizePixel" => json!(1),
        "SizeConstraint" => json!({"$enum":{"type":"SizeConstraint","name":"RelativeXY","value":0}}),
        "AutomaticSize" => json!({"$enum":{"type":"AutomaticSize","name":"None","value":0}}),
        "ClipsDescendants" | "Draggable" | "Selectable" | "Active" | "SelectionGroup" => json!(false),
        "Interactable" => json!(true),
        "ZIndex" => json!(1),
        "LayoutOrder" => json!(0),
        "Visible" => json!(true),
        "NextSelectionUp" | "NextSelectionDown" | "NextSelectionLeft" | "NextSelectionRight" => {
            Json::Null
        }
        _ => return None,
    };
    Some(value)
}

#[allow(dead_code)]
fn archivable_class_default(class: &str) -> Option<Json> {
    constructor_default(class, "Archivable")
        .ok()
        .map(|(value, _)| value)
        .filter(Json::is_boolean)
}

// Match Python's completed-create adapter. An omitted property on a complete
// received creation retains the pinned constructor value; partial captures do
// not. Use the wire spelling so later received writes replace this fallback.
fn received_complete_create_defaults(
    record: &JsonMap<String, Json>,
    class: &str,
    properties: &mut JsonMap<String, Json>,
) {
    if record.get("received_creation_complete") != Some(&json!(true)) {
        return;
    }
    // Roblox Player.Character starts as nil. Keep this tied to complete
    // creations so incomplete captures do not turn missing state into nil.
    if class == "Player" && !properties.contains_key("Character") {
        properties.insert("Character".into(), Json::Null);
    }
    if class == "Player" {
        for (key, value) in player_constructor_defaults() {
            properties.entry(key).or_insert(value);
        }
    }
    // Keep the eager-map fallback small and targeted to properties observed
    // missing on complete received creations. Shared projected nodes use the
    // same catalog lazily in get_property_from_world.
    for (key, wire_key) in [
        ("Archivable", "archivable"),
        ("Transparency", "Transparency"),
        ("HoldDuration", "HoldDuration"),
        ("Active", "Active"),
        ("Value", super::world_aliases::wire_key(class, "Value").unwrap_or("Value")),
    ] {
        if properties.contains_key(key) || properties.contains_key(wire_key) {
            continue;
        }
        if let Ok((value, _)) = constructor_default(class, key) {
            properties.insert(wire_key.into(), value);
        }
    }
}

/// Constructor values from the pinned Player constructor trace in
/// runtime/player_defaults.inc. Player is not in the creatable-class catalog,
/// so completed received Player records need these explicit, evidence-backed
/// defaults while partial captures remain unknown.
fn player_constructor_defaults() -> [(&'static str, Json); 9] {
    [
        ("CameraMinZoomDistance", json!(0.5)),
        ("CameraMaxZoomDistance", json!(400.0)),
        ("DevEnableMouseLock", json!(true)),
        (
            "CameraMode",
            json!({"$enum":{"type":"CameraMode","name":"Classic","value":0}}),
        ),
        (
            "DevCameraOcclusionMode",
            json!({"$enum":{"type":"DevCameraOcclusionMode","name":"Zoom","value":0}}),
        ),
        (
            "DevComputerCameraMode",
            json!({"$enum":{"type":"DevComputerCameraMovementMode","name":"UserChoice","value":0}}),
        ),
        (
            "DevTouchCameraMode",
            json!({"$enum":{"type":"DevTouchCameraMovementMode","name":"UserChoice","value":0}}),
        ),
        (
            "DevComputerMovementMode",
            json!({"$enum":{"type":"DevComputerMovementMode","name":"UserChoice","value":0}}),
        ),
        (
            "DevTouchMovementMode",
            json!({"$enum":{"type":"DevTouchMovementMode","name":"UserChoice","value":0}}),
        ),
    ]
}

fn player_constructor_default(class: &str, key: &str) -> Option<Json> {
    (class == "Player")
        .then(|| {
            player_constructor_defaults()
                .into_iter()
                .find_map(|(name, value)| (name == key).then_some(value))
        })
        .flatten()
}

/// Parse a snapshot `property_revisions` object into typed revisions.
pub(crate) fn revisions_from_json(value: Option<&Json>) -> super::small_map::SmallMap<u64> {
    value
        .and_then(Json::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| Some((key.clone(), value.as_u64()?)))
                .collect()
        })
        .unwrap_or_default()
}

/// Render typed revisions back to the wire/snapshot shape.
pub(crate) fn revisions_to_json(revisions: &super::small_map::SmallMap<u64>) -> Json {
    if revisions.is_empty() {
        return Json::Object(JsonMap::new());
    }
    Json::Object(
        revisions
            .iter()
            .map(|(key, value)| (key.clone(), json!(value)))
            .collect(),
    )
}

pub(super) fn latest_wire_alias(key: &str, class: &str) -> Option<&'static str> {
    match key {
        "Archivable" => Some("archivable"),
        "Color" if class_is_a(class, "BasePart") => Some("Color3uint8"),
        "Part0" | "Part1" if class == "WeldConstraint" => super::world_aliases::wire_key(class, key),
        "CollisionGroup" if class_is_a(class, "BasePart") => Some("CollisionGroupReplicate"),
        "MaterialVariant" if class_is_a(class, "BasePart") => Some("MaterialVariantSerialized"),
        "Shape" if class_is_a(class, "Part") => Some("shape"),
        "Value" | "MaxFrictionTorque" | "Heat" | "Size" | "Opacity" | "RiseVelocity"
        | "RollOffMinDistance" | "RollOffMaxDistance" => super::world_aliases::ordered_numeric_wire(class, key),
        _ => super::world_aliases::mover_wire(class, key),
    }
}

pub fn get_property_revision(ctx: &WorldRef, id: &str, key: &str) -> Option<u64> {
    property_revision_in(&ctx.borrow(), id, key)
}

pub(super) fn property_revision_in(world: &World, id: &str, key: &str) -> Option<u64> {
    let entry = world.nodes.entry(id)?;
    let data = entry_local_data(entry);
    if let Some(wire) = latest_wire_alias(key, entry.class_name()) {
        let revision = |name: &str| data.and_then(|d| d.revisions.get(name).copied())
            .or_else(|| entry.projected()?.revision(name).ok().flatten()?.as_u64());
        return revision(key).max(revision(wire));
    }
    if let Some(revision) = data.and_then(|node| {
        super::movement::received_joint_revision(node, key)
            .or_else(|| node.revisions.get(key).copied())
    }) {
        return Some(revision);
    }
    let wire_key = super::world_aliases::wire_key(entry.class_name(), key);
    entry.projected()
        .and_then(|projected| {
            projected
                .revision(key)
                .ok()
                .flatten()
                .and_then(|value| value.as_u64())
                .or_else(|| {
                    wire_key.and_then(|wire| {
                        projected
                            .revision(wire)
                            .ok()
                            .flatten()
                            .and_then(|value| value.as_u64())
                    })
                })
        })
        .or_else(|| wire_key.and_then(|wire| data?.revisions.get(wire).copied()))
}

fn property_origin(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<String> {
    if let Some(origin) = super::joint_graph::origin(ctx, id, key) {
        return Ok(origin);
    }
    if let Some(origin) = super::movement::attachment_origin(ctx, id, key) {
        return Ok(origin);
    }
    raw_property_origin(ctx, id, key)
}

pub(crate) fn raw_property_origin(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<String> {
    let (class, local, unresolved_parent, projected) = {
        let world = ctx.borrow();
        let node = world
            .nodes
            .get(id)
            .ok_or_else(|| mlua::Error::RuntimeError("instance is not in this world".into()))?;
        if !node.local_overrides.contains_key(key)
            && super::movement::received_joint_property(node, key).is_some()
        {
            return Ok("derived_received".into());
        }
        (
            node.class_name.clone(),
            node.local_overrides.contains_key(key),
            node.parent
                .as_deref()
                .is_some_and(|parent| !world.nodes.contains_key(parent)),
            node.projected.clone(),
        )
    };
    if local {
        return Ok("local".into());
    }
    if key == "Name" || key == "ClassName" {
        return Ok("received".into());
    }
    if key == "Parent" {
        if unresolved_parent {
            return Ok("unresolved_reference".into());
        }
        return Ok("received".into());
    }
    if let Some(projected) = projected {
        if let Some(origin) = projected.origin(key).map_err(mlua::Error::RuntimeError)? {
            if let Some(origin) = origin.as_str() {
                return Ok(origin.to_owned());
            }
        }
        if let Some(wire_key) = super::world_aliases::wire_key(&class, key) {
            if let Some(origin) = projected
                .origin(wire_key)
                .map_err(mlua::Error::RuntimeError)?
            {
                if origin.as_str().is_some() {
                    return Ok("derived_received".into());
                }
            }
        }
    }
    let (has_property, is_local) = {
        let world = ctx.borrow();
        let node = &world.nodes[id];
        (node.properties.contains_key(key), !node.server_owned)
    };
    if is_local {
        if constructor_default(&class, key).is_ok() {
            return Ok("class_default".into());
        }
        if has_property {
            return Ok("local".into());
        }
    }
    if has_property {
        return Ok("received".into());
    }
    Ok("unavailable".into())
}

/// Store an engine feedback value without producing a script-authored mutation.
/// A supplied revision tracks the source receipt used by physics stale fences.
/// Where a part stood when the server's last physics pose was applied to it
/// (written with that pose, removed when a script moves the part).
pub const REMOTE_POSE_META_KEY: &str = "__RemotePhysicsMeta";

/// A script moved this part itself (its CFrame, Position, Orientation or
/// Rotation): the server pose it last received no longer describes it, and
/// live_runtime leaves the part where the script put it.
pub fn forget_remote_pose(ctx: &WorldRef, id: &str) {
    let has = ctx.borrow().nodes.local_data_matches(id, |data, _| {
        data.local_overrides.contains_key(REMOTE_POSE_META_KEY)
    });
    if has {
        if let Some(data) = ctx.borrow_mut().nodes.data_mut(id) {
            data.local_overrides.remove(REMOTE_POSE_META_KEY);
        }
    }
}

pub fn set_engine_property(
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Json,
    revision: Option<u64>,
) -> mlua::Result<()> {
    let mut world = ctx.borrow_mut();
    let unknown = || mlua::Error::RuntimeError("engine update references an unknown instance".into());
    let data = if key == "Name" || key == "Parent" {
        let node = world.nodes.get_mut(id).ok_or_else(unknown)?;
        if key == "Name" {
            node.name = value
                .as_str()
                .ok_or_else(|| mlua::Error::RuntimeError("Name must be a string".into()))?
                .into();
        } else {
            node.parent = ref_id(&value);
        }
        std::ops::DerefMut::deref_mut(node)
    } else if visual_write(world.nodes.class_name(id), key) {
        world.nodes.visual_data_mut(id).ok_or_else(unknown)?
    } else {
        // Header fields are unchanged: keep an untouched record shared.
        world.nodes.data_mut(id).ok_or_else(unknown)?
    };
    if let Some(other) = other_group_format(key) {
        data.local_overrides.remove(other);
    }
    data.local_overrides.insert(key.into(), value);
    if let Some(revision) = revision {
        data.revisions.insert(key.into(), revision);
    }
    Ok(())
}

pub fn emit_property_changed(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<()> {
    emit_property_changed_direct(lua, ctx, id, key)?;
    refresh_derived_properties(lua)
}
// The public name already produces Changed. Notify listeners on the
// legacy numeric alias without duplicating that public change.
pub(super) fn emit_group_id_alias(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    super::signals::fire(lua, ctx, id, "property:CollisionGroupId", MultiValue::new())
}

pub(crate) fn emit_property_changed_direct(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<()> {
    emit_property_changed_value(lua, ctx, id, key, None)
}

pub(crate) fn emit_property_changed_value(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Option<&Json>,
) -> mlua::Result<()> {
    if key == "CanTouch" && is_a(ctx, id, "BasePart")
        && value.and_then(Json::as_bool).or_else(|| get_property(ctx, id, key).ok()?.as_bool()) == Some(false)
    {
        super::frame_phases::local_physics::disable_touches(lua, ctx, id);
        super::frame_phases::character_touch::disable_touches(lua, ctx, id);
        // Script connections and their TouchInterest stay: touches resume
        // once CanTouch is back on.
    }
    if matches!(key, "Playing" | "Video" | "VideoContent")
        && ctx.borrow().nodes.class_name(id) == Some("VideoFrame")
        && ctx.borrow().nodes.is_live(id)
    {
        super::engine_methods::sync_video_frame(lua, ctx, id)?;
    }
    // A BasePart pose is not a joint/socket edit, a ValueBase payload or
    // a derived property. Avoid repeated class walks and formatting the
    // signal key for each alias. The same two signals still fire in order.
    let pose_signal = match key {
        "CFrame" => Some("property:CFrame"),
        "Position" => Some("property:Position"),
        "Orientation" => Some("property:Orientation"),
        "Rotation" => Some("property:Rotation"),
        _ => None,
    };
    if let Some(signal) = pose_signal {
        if is_a(ctx, id, "BasePart") {
            return emit_named_change(lua, ctx, id, key, signal);
        }
    }
    super::movement::joint_pose_changed(lua, ctx, id, key)?;
    if super::movement::attachment_transform_property(ctx, id, key)
        || super::joint_graph::derived_property(ctx, id, key)
    {
        return Ok(());
    }
    if is_a(ctx, id, "ValueBase") {
        if key == "Value" && super::signals::has_receivers(lua, ctx, id, "Changed")? {
            let current;
            let value = match value {
                Some(value) => value,
                None => {
                    current = get_property(ctx, id, key)?;
                    &current
                }
            };
            let mut args = MultiValue::new();
            args.push_back(value_from_json(lua, ctx, value)?);
            super::signals::fire(lua, ctx, id, "Changed", args)?;
        }
        return with_property_signal(key, |signal| super::signals::fire(lua, ctx, id, signal, MultiValue::new()));
    }
    // Most writes go to instances nothing listens to: no signal to name.
    if super::signals::none_keyed(lua, ctx, std::iter::once(id)) {
        return Ok(());
    }
    with_property_signal(key, |signal| emit_named_change(lua, ctx, id, key, signal))
}

/// `f` with the name of `key`'s property signal ("property:Transparency"),
/// built on the stack: every property write that something may observe names
/// it, and a heap string each time was a measurable part of the write.
pub(crate) fn with_property_signal<R>(key: &str, f: impl FnOnce(&str) -> R) -> R {
    const PREFIX: &str = "property:";
    let mut buf = [0u8; 128];
    let len = PREFIX.len() + key.len();
    if len > buf.len() {
        return f(&format!("{PREFIX}{key}"));
    }
    buf[..PREFIX.len()].copy_from_slice(PREFIX.as_bytes());
    buf[PREFIX.len()..len].copy_from_slice(key.as_bytes());
    match std::str::from_utf8(&buf[..len]) {
        Ok(signal) => f(signal),
        Err(_) => f(&format!("{PREFIX}{key}")),
    }
}

pub(crate) fn emit_named_change(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    signal: &str,
) -> mlua::Result<()> {
    if super::signals::has_receivers(lua, ctx, id, "Changed")? {
        // Animated joints change every frame and almost nothing listens: build
        // the argument only for a connection that receives it.
        let mut args = MultiValue::new();
        args.push_back(Value::String(lua.create_string(key)?));
        super::signals::fire(lua, ctx, id, "Changed", args)?;
    }
    super::signals::fire(lua, ctx, id, signal, MultiValue::new())
}

fn hierarchy_changed(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    old: Option<String>,
    new: Option<String>,
) -> mlua::Result<()> {
    live_collections::refresh(lua, ctx)?;
    super::avatar_collision::moved(lua,ctx,id,old.as_deref(),new.as_deref())?;
    super::player_lifecycle::local_parent(lua, ctx, id, old.clone(), new.clone())?;
    super::collection_events::parent_changed(lua, ctx, id, old.clone(), new.clone())?;
    super::styling::parent_changed(lua, ctx, id, old.as_deref(), new.as_deref())?;
    super::seats::local_edit(lua, ctx, id, old.as_deref())?;
    // Sounds entering or leaving the DataModel load or unload before Parent signals.
    super::playback::sound_loading::moved(lua, ctx, id, old.as_deref())?;
    super::hierarchy_events::local_parent(lua, ctx, id, old, new)
}

fn cleanup_received_destruction(lua: &Lua, ctx: &WorldRef, id: &str) {
    // A destroy and recreate may both be present in one committed batch.
    let replaced = ctx.borrow().nodes.is_live(id);
    cleanup_destroyed_bindings(lua, ctx, id, replaced);
}

fn cleanup_destroyed_bindings(lua: &Lua, ctx: &WorldRef, id: &str, replaced: bool) {
    ctx.borrow().debris.forget(id);
    super::engine_methods::forget(lua,id);
    if !replaced && ctx.borrow().nodes.class_name(id) == Some("Sound") {
        super::playback::sound_loading::forget(lua, ctx, id);
    }
    super::player_lifecycle::forget(lua, ctx, id);
    super::gui::forget_selection(lua, ctx, id);
    ctx.borrow_mut().pointer.forget(id);
    if replaced {
        let _ = super::bindables::forget_replaced(lua, ctx, id);
    }
    if ctx.borrow().nodes.class_name(id) == Some("RemoteFunction") {
        let _ = super::remotes::cleanup_instance(lua, ctx, id);
    } else if ctx.borrow().nodes.class_name(id) == Some("Path") {
        super::pathfinding::forget(lua, ctx, id);
    } else if ctx.borrow().nodes.class_name(id) == Some("Path2D") {
        let _ = super::compat_members::forget_path(lua, id);
    } else if ctx.borrow().nodes.class_name(id) == Some("NavigationPathFollower") {
        super::client_0751::forget_follower(lua, id);
    } else if matches!(ctx.borrow().nodes.class_name(id), Some("NavigationGenerator" | "NavigationMeshConfiguration")) {
        super::client_0751::forget_navigation_object(lua, id);
    } else if ctx.borrow().nodes.class_name(id) == Some("AnimationPlayer") {
        super::playback::forget_player(lua, id);
        ctx.borrow_mut().animated_frames.remove(id);
    } else if matches!(ctx.borrow().nodes.class_name(id), Some("HumanoidController" | "SkateboardController" | "VehicleController")) {
        super::input::forget_controller(lua, id);
    } else if ctx.borrow().nodes.class_name(id) == Some("RocketPropulsion") {
        ctx.borrow_mut().rocket_arrivals.remove(id);
    } else if ctx.borrow().nodes.class_name(id) == Some("InputBinding") {
        super::input_actions::motion::forget(lua, id);
        ctx.borrow_mut().pressed_triggers.remove(id);
    } else if ctx.borrow().nodes.class_name(id) == Some("InputAction") {
        ctx.borrow_mut().motion_actions.remove(id);
        ctx.borrow_mut().pointer_impulses.remove(id);
    }
    if replaced {
        let _ = super::signals::detach_replaced(lua, ctx, id);
    } else {
        let _ = super::signals::cleanup_instance(lua, ctx, id);
    }
}

fn rocket_rearm_key(key: &str) -> bool {
    matches!(key, "Target" | "TargetOffset" | "Active")
}

pub fn set_property(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Json,
) -> mlua::Result<()> {
    let previous_load = if matches!(key,"ImageContent" | "Image")
        && matches!(ctx.borrow().nodes.class_name(id),Some("ImageLabel" | "ImageButton"))
    {
        Some(ctx.borrow().assets.image_loaded(id))
    } else {
        None
    };
    let neck = match key {
        "Part0" | "Part1" | "Attachment0" | "Attachment1" | "Enabled" | "Parent" =>
            super::humanoid_health::neck_before(lua, ctx, id, key == "Parent"),
        _ => None,
    };
    let gui_leaving = if key == "Parent" {
        super::gui::layout_memory::before_parent_change(ctx, id, ref_id(&value).as_deref())
    } else {
        super::gui::layout_memory::before_write(ctx, id, key, &value);
        None
    };
    let text_twin = text_wrap_twin(ctx, id, key, &value);
    set_property_value(lua, ctx, id, key, value)?;
    if let Some(leaving) = gui_leaving {
        super::gui::layout_memory::after_parent_change(ctx, id, leaving);
    }
    if let Some((twin, on)) = text_twin {
        if get_property(ctx, id, twin).ok() != Some(Json::Bool(on)) {
            set_property(lua, ctx, id, twin, Json::Bool(on))?;
        }
    }
    if key == "Enabled" && matches!(ctx.borrow().nodes.class_name(id), Some("InputAction" | "InputContext")) {
        super::input_actions::reset_disabled(lua,ctx,id)?;
    }
    if matches!(key, "Texture" | "TextureContent" | "ColorMap" | "ColorMapContent"
        | "NormalMap" | "NormalMapContent" | "RoughnessMap" | "RoughnessMapContent"
        | "MetalnessMap" | "MetalnessMapContent" | "EmissiveMaskContent") {
        ctx.borrow_mut().assets.clear_composition(id);
    }
    super::humanoid_health::check_neck(lua, ctx, neck)?;
    release_address_twin(ctx, id, key);
    if previous_load.is_some_and(|was| ctx.borrow().assets.image_loaded(id) != was) {
        emit_property_changed_direct(lua, ctx, id, "IsLoaded")?;
    }
    Ok(())
}

/// Scaled text always wraps: writing TextScaled true turns TextWrapped on, and
/// writing TextWrapped (or TextWrap) false turns TextScaled off. Nothing else
/// moves the other: TextScaled false leaves TextWrapped as it is. A TextLabel,
/// a TextButton and a TextBox alike, parented or not; a clone takes the
/// values as they stand (real 0.751 client, 24 Dec 2026, probe gui9).
fn text_wrap_twin(ctx: &WorldRef, id: &str, key: &str, value: &Json) -> Option<(&'static str, bool)> {
    let twin = match (key, value) {
        ("TextScaled", Json::Bool(true)) => ("TextWrapped", true),
        ("TextWrapped" | "TextWrap", Json::Bool(false)) => ("TextScaled", false),
        _ => return None,
    };
    matches!(ctx.borrow().nodes.class_name(id), Some("TextLabel" | "TextButton" | "TextBox")).then_some(twin)
}

/// Roblox keeps the two names of an asset address equal: setting `Image` changes
/// `ImageContent` and back. Here the name that was just set becomes the only one holding a
/// value of its own, so a read of the other name goes through it.
fn release_address_twin(ctx: &WorldRef, id: &str, key: &str) {
    if !super::reflection::address_name(key) {
        return;
    }
    let twin = {
        let world = ctx.borrow();
        world
            .nodes
            .class_name(id)
            .and_then(|class| super::reflection::address_twin(class, key))
    };
    let Some(twin) = twin else {
        return;
    };
    if twin.ends_with("Content") {
        ctx.borrow_mut().assets.unbind(id, twin);
    }
    let (set, held) = stored_parts(&ctx.borrow(), id, twin);
    if set.is_none() && held.is_none() {
        return;
    }
    if let Some(data) = ctx.borrow_mut().nodes.data_mut(id) {
        data.local_overrides.remove(twin);
        data.properties.remove(twin);
    }
}



/// Script writes and impulses change one local rigid body. Property signals
/// are queued, so all members are updated before their listeners run.
pub(crate) fn set_assembly_velocity(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Json,
) -> mlua::Result<()> {
    use super::joint_graph::{Graph, Scope};
    debug_assert!(matches!(key, "AssemblyLinearVelocity" | "AssemblyAngularVelocity"));
    if ctx.borrow().nodes.server_owned(id) != Some(false) {
        return set_property(lua, ctx, id, key, value);
    }
    let members = Graph::build(ctx, Scope::Rigid)?.connected(id, true)?;
    if members.iter().all(|p| ctx.borrow().nodes.server_owned(p) == Some(false)) {
        for part in members {
            set_property(lua, ctx, &part, key, value.clone())?;
        }
    }
    set_property(lua, ctx, id, key, value)
}

fn set_property_value(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Json,
) -> mlua::Result<()> {
    set_property_value_watched(lua, ctx, id, key, value, true)
}

// Keep the bound's original representation (including int64) when clamping.
fn constrained_limit(ctx: &WorldRef, id: &str, value: &Json) -> Option<Json> {
    let n = super::values::json_number(value).ok()?;
    let min = get_property(ctx, id, "MinValue").ok()?;
    let max = get_property(ctx, id, "MaxValue").ok()?;
    let lo = super::values::json_number(&min).ok()?;
    let hi = super::values::json_number(&max).ok()?;
    if lo > hi {
        return None;
    }
    if n < lo {
        Some(min)
    } else if n > hi {
        Some(max)
    } else {
        None
    }
}

/// See `World::local_simulation`.
pub(super) struct LocalSimulation {
    character: Option<String>,
    own: Option<u64>,
}

impl LocalSimulation {
    /// This client's network id, as its character's root carries it.
    pub(super) fn own_peer(&self) -> Option<u64> {
        self.own.filter(|own| *own >= 4)
    }

    /// `World::simulates_locally` for `id`, with the character read before.
    pub(super) fn simulates(&self, world: &World, id: &str) -> bool {
        let Some(character) = self.character.as_deref() else {
            return false;
        };
        let mut current = Some(std::borrow::Cow::Borrowed(id));
        for _ in 0..64 {
            match current {
                Some(ref c) if *c == *character => return true,
                Some(c) => current = world.nodes.live_parent_str(&c),
                None => break,
            }
        }
        self.own.is_some_and(|own| own >= 4 && network_peer(world, id) == Some(own))
    }
}

fn network_peer(world: &World, id: &str) -> Option<u64> {
    world
        .nodes
        .get(id)
        .and_then(|n| node_property(n, "NetworkOwnerV3"))
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|n| n.fract() == 0.0 && *n >= 0.0).map(|n| n as u64)))
}

/// Received part properties that only move it: a static collider takes
/// its new bounds and nothing else (see `SyncLog::motion`).
fn motion_part_property(key: &str) -> bool {
    matches!(key, "CFrame" | "ReplicationPV" | "Velocity" | "RotVelocity"
        | "AssemblyLinearVelocity" | "AssemblyAngularVelocity" | "NetworkIsSleeping")
}

fn visual_part_property(key: &str) -> bool {
    matches!(key, "TextureID" | "TextureId" | "TextureContent" | "Transparency"
        | "LocalTransparencyModifier" | "Reflectance" | "CastShadow" | "Color"
        | "Color3uint8" | "RenderFidelity")
}

/// A GuiObject's colours and transparencies. Nothing that lays out, hit
/// tests, measures text, or follows tags, attributes and joints reads them,
/// and a tween writes them at every frame: like a part's recolour, such a
/// write is journalled as visual, so what is kept by tree for layout (see
/// `gui_layout_kept.rs`) outlives a fade.
fn cosmetic_gui_property(key: &str) -> bool {
    matches!(key, "BackgroundColor3" | "BackgroundTransparency" | "BorderColor3"
        | "ImageColor3" | "ImageTransparency" | "TextColor3" | "TextTransparency"
        | "TextStrokeColor3" | "TextStrokeTransparency" | "GroupColor3"
        | "GroupTransparency" | "PlaceholderColor3" | "ScrollBarImageColor3"
        | "ScrollBarImageTransparency")
}

/// A write of `key` changes how an instance of `class` looks and nothing
/// else.
fn visual_write(class: Option<&str>, key: &str) -> bool {
    (visual_part_property(key) && class.is_some_and(|c| class_is_a(c, "BasePart")))
        || (cosmetic_gui_property(key) && class.is_some_and(|c| class_is_a(c, "GuiObject")))
}

fn socket_report_parts(ctx: &WorldRef, sockets: &std::collections::HashSet<String>) -> Vec<Arc<str>> {
    use super::joint_graph::{Graph, Scope};
    let Ok(graph) = Graph::build(ctx, Scope::Rigid) else { return Vec::new() };
    let mut joints = std::collections::HashSet::new();
    graph.add_socket_targets(ctx, sockets, &mut joints);
    let w = ctx.borrow();
    let mut covered = std::collections::HashSet::default();
    let mut members = Vec::new();
    for id in joints {
        if let Some(part) = graph.edge(&id).and_then(|e| e.a.as_deref()) {
            let _ = graph.connected_into(part, &mut covered, &mut members);
        }
    }
    covered.into_iter()
        .filter(|id| w.nodes.server_owned(id) == Some(true))
        .filter_map(|id| w.nodes.shared_id(id))
        .collect()
}

fn set_property_value_watched(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Json,
    watch_derived: bool,
) -> mlua::Result<()> {
    let value = if key == "CollisionGroupId" && is_a(ctx,id,"BasePart") {
        let number = value.as_f64().filter(|v| v.is_finite())
            .ok_or_else(|| mlua::Error::RuntimeError("CollisionGroupId must be numeric".into()))? as i32;
        if let Some(name) = super::geometry::group_name_for_id(ctx,id,number.into())? {
            return set_property(lua,ctx,id,"CollisionGroup",Json::String(name));
        }
        json!(number)
    } else { value };
    if key == "BrickColor" && is_a(ctx, id, "BasePart") {
        return set_property(
            lua,
            ctx,
            id,
            "Color",
            super::sequences::brick_color_json(&value)?,
        );
    }
    let class = ctx.borrow().nodes.class_name(id).map(str::to_owned);
    let constrained = matches!(class.as_deref(), Some("IntConstrainedValue" | "DoubleConstrainedValue"));
    let value = if constrained && key == "Value" {
        constrained_limit(ctx, id, &value).unwrap_or(value)
    } else {
        value
    };
    if class.as_deref() == Some("SurfaceAppearance") && matches!(
        key, "ColorMap" | "ColorMapContent" | "MetalnessMap" | "MetalnessMapContent"
            | "NormalMap" | "NormalMapContent" | "RoughnessMap" | "RoughnessMapContent"
            | "EmissiveMaskContent"
    ) {
        return Err(mlua::Error::RuntimeError(format!(
            "SurfaceAppearance.{key} cannot be reassigned; create a new SurfaceAppearance"
        )));
    }
    if class.as_deref() == Some("AlignOrientation") && matches!(key, "PrimaryAxis" | "SecondaryAxis" | "LookAtPosition") {
        let current = get_property(ctx, id, "CFrame")?;
        let goal = super::movement::with_goal_axis(&current, key, &value)?;
        return set_property(lua, ctx, id, "CFrame", goal);
    }
    if let Some((twin, source)) = class.as_deref().map(|class| derived_write(class, key, &value)).transpose()?.flatten() {
        // Roblox (checked): `BorderColor = Black` signals BorderColor and then
        // BorderColor3; `Font = Arcade` signals FontFace and then Font when it changed.
        if twin.ends_with("Color3") {
            emit_property_changed(lua, ctx, id, key)?;
            return set_property_value_watched(lua, ctx, id, twin, source, false);
        }
        return set_property(lua, ctx, id, twin, source);
    }
    // Roblox (checked) signals a computed view of this property with it: a BrickColor
    // twin just before its colour, Font and FontSize just after FontFace and TextSize.
    let derived = class.as_deref().filter(|_| watch_derived).and_then(|class| derived_of(class, key));
    let derived = match derived {
        Some((name, first))
            if super::signals::has_receivers(lua, ctx, id, "Changed")?
                || with_property_signal(&name, |signal| super::signals::has_receivers(lua, ctx, id, signal))? =>
        {
            let before = get_property(ctx, id, &name).ok();
            Some((name, first, before))
        }
        _ => None,
    };
    let part_color = key == "Color" && is_a(ctx, id, "BasePart");
    if part_color {
        super::sequences::color_json(&value)?;
    }
    let old_group_id = if key == "CollisionGroup" && is_a(ctx, id, "BasePart")
        && super::signals::has_receivers(lua, ctx, id, "property:CollisionGroupId")?
    {
        super::geometry::current_group_id(ctx, id).ok()
    } else { None };
    let watch_brick = part_color
        && (super::signals::has_receivers(lua, ctx, id, "Changed")?
            || super::signals::has_receivers(lua, ctx, id, "property:BrickColor")?);
    let old_brick = if watch_brick {
        get_property(ctx, id, "BrickColor").ok()
    } else {
        None
    };
    let character_property = super::player_lifecycle::is_character(ctx, id, key);
    if character_property && !value.is_null() {
        let valid = value
            .get("$ref")
            .and_then(Json::as_str)
            .is_some_and(|target| is_a(ctx, target, "Model") && ctx.borrow().nodes.is_live(target));
        if !valid {
            return Err(mlua::Error::RuntimeError(
                "Character must be a Model in this world or nil".into(),
            ));
        }
    }
    let material_before = {
        let w = ctx.borrow();
        super::material_history::affects_property(&w, id, key)
            .then(|| super::material_history::capture(&w, None))
    };
    let wiring = super::audio_wiring::before_edit(lua, ctx, class.as_deref(), key);
    // A first script write still installs an override if it matches the host.
    // Compare against what the getter exposed, not the constructor fallback.
    let old_value = if class.as_deref() == Some("UserGameSettings") && super::services::is_game_preference(key) {
        super::services::game_preference(lua, ctx, id, key)
    } else {
        get_property(ctx, id, key).ok()
    };
    let anchor_change = key == "Anchored" && old_value.as_ref() != Some(&value)
        && value.is_boolean() && ctx.borrow().nodes.server_owned(id) == Some(false)
        && class.as_deref().is_some_and(|c| class_is_a_pub(c, "BasePart"));
    let rigid_anchor_change = anchor_change
        && ctx.borrow().nodes.static_class_count(super::joint_graph::RIGID_CLASSES) != 0;
    let anchor_motion = if rigid_anchor_change
        && (value == Json::Bool(false)
            || super::geometry::current_motion_or_zero(ctx, id, "AssemblyAngularVelocity")
                .is_ok_and(|v| v != [0.; 3]))
    {
        super::geometry::SplitMotion::from_part(ctx, id, &[])
    } else { None };
    let socket_move = key == "Parent" && old_value.as_ref() != Some(&value)
        && matches!(class.as_deref(), Some("Attachment" | "Bone"))
        && ctx.borrow().nodes.static_class_count(&["RigidConstraint", "AnimationConstraint"]) != 0;
    let released = (socket_move && ctx.borrow().nodes.server_owned(id) == Some(true))
        .then(|| socket_report_parts(ctx, &[id.to_owned()].into()));
    let parent_motion = if key == "Parent" && old_value.as_ref() != Some(&value)
        && ctx.borrow().nodes.server_owned(id) == Some(false)
        && !class.as_deref().is_some_and(super::joint_graph::rigid_class)
    {
        super::geometry::ParentMotion::capture(ctx, id, &value)
    } else { None };
    let rigid_edit = matches!(key, "Enabled" | "IsKinematic" | "Parent" | "Part0" | "Part1" | "Attachment0" | "Attachment1")
        && class.as_deref().is_some_and(super::joint_graph::rigid_class)
        && old_value.as_ref() != Some(&value);
    let (split, join) = if rigid_edit && ctx.borrow().nodes.server_owned(id) == Some(false)
    {
        let split = if old_value.as_ref().is_some_and(|old| !old.is_null()) {
            super::geometry::SplitMotion::capture(ctx, id, &[])
        } else { None };
        let join = super::geometry::JoinMotion::capture(ctx, id, key, &value, split.as_ref());
        (split, join)
    } else {
        (None, None)
    };
    let mut world = ctx.borrow_mut();
    if !world.nodes.contains_key(id) {
        return Err(mlua::Error::RuntimeError(
            "instance is not in this world".into(),
        ));
    }
    // Destroy() locks Parent for good, as in Roblox (Instance::setParent:
    // the same parent is a no-op, anything else on a locked instance throws).
    if key == "Parent" && world.nodes.parent_locked(id) {
        let Some(target) = ref_id(&value) else {
            return Ok(());
        };
        let name = world.nodes.header_name(id).map(|n| n.into_owned()).unwrap_or_default();
        let target = world.nodes.header_name(&target).map(|n| n.into_owned()).unwrap_or_else(|| "NULL".into());
        return Err(mlua::Error::RuntimeError(format!(
            "The Parent property of {name} is locked, current parent: NULL, new parent {target}"
        )));
    }
    let base_local_revision = world.nodes.local_revision(id).unwrap_or(0);
    let old_parent = world.nodes.parent(id).flatten();
    let new_parent = if key == "Parent" {
        ref_id(&value)
    } else {
        old_parent.clone()
    };
    if key == "Parent" {
        if let Some(parent) = &new_parent {
            if !world.nodes.contains_key(parent) {
                return Err(mlua::Error::RuntimeError(
                    "Parent belongs to a different world snapshot".into(),
                ));
            }
            let mut cursor: Option<std::borrow::Cow<'_, str>> =
                Some(std::borrow::Cow::Borrowed(parent.as_str()));
            let mut inline_seen = [""; 16];
            let mut inline_len = 0usize;
            let mut overflow_seen: Option<std::collections::HashSet<String>> = None;
            while let Some(current) = cursor {
                if current.as_ref() == id {
                    // Roblox's messages (checked).
                    let own = instance_full_name(&world, id).unwrap_or_default();
                    return Err(mlua::Error::RuntimeError(if parent == id {
                        format!("Attempt to set {own} as its own parent")
                    } else {
                        format!(
                            "Attempt to set parent of {own} to {} would result in circular reference",
                            instance_full_name(&world, parent).unwrap_or_default()
                        )
                    }));
                }
                if let Some(ref mut set) = overflow_seen {
                    if !set.insert(current.as_ref().to_owned()) {
                        break;
                    }
                } else if let std::borrow::Cow::Borrowed(borrowed) = current {
                    if inline_seen[..inline_len].contains(&borrowed) {
                        break;
                    }
                    if inline_len < inline_seen.len() {
                        inline_seen[inline_len] = borrowed;
                        inline_len += 1;
                    } else {
                        let mut set = std::collections::HashSet::with_capacity(32);
                        for &item in &inline_seen {
                            set.insert(item.to_owned());
                        }
                        set.insert(borrowed.to_owned());
                        overflow_seen = Some(set);
                    }
                } else {
                    let mut set = std::collections::HashSet::with_capacity(32);
                    for &item in &inline_seen[..inline_len] {
                        set.insert(item.to_owned());
                    }
                    set.insert(current.as_ref().to_owned());
                    overflow_seen = Some(set);
                }
                cursor = world.nodes.parent_str(current.as_ref()).flatten();
            }
        }
    }
    // The engine keeps accepting property writes on a destroyed instance (it
    // just stays detached); PlayerModule's transparency controller relies on
    // that while its character is being respawned.
    if key == "ClassName" {
        return Err(mlua::Error::RuntimeError("ClassName is read-only".into()));
    }
    if key == "JobId" && world.nodes.class_name(id) == Some("DataModel") {
        return Err(mlua::Error::RuntimeError("JobId is read-only".into()));
    }
    let visual = visual_write(class.as_deref(), key);
    if key == "Name" || key == "Parent" {
        let node = world.nodes.get_mut(id).unwrap();
        if key == "Name" {
            let name = value
                .as_str()
                .ok_or_else(|| mlua::Error::RuntimeError("Name must be a string".into()))?;
            node.name = name.into();
        } else {
            node.parent = ref_id(&value);
        }
        node.local_overrides.insert_ref(key, &value);
    } else if visual {
        let revision = world.local_revision.wrapping_add(1).max(1);
        let data = world.nodes.visual_data_mut(id).unwrap();
        data.local_overrides.insert_ref(key, &value);
        data.local_revision = revision;
    } else {
        // Header fields are unchanged: an untouched received record keeps its
        // shared form and gains only this data.
        let data = world.nodes.data_mut(id).unwrap();
        if key == "CollisionGroup" {
            data.local_overrides.remove("CollisionGroupId");
        } else if let Some(other) = other_group_format(key) {
            data.local_overrides.remove(other);
        }
        data.local_overrides.insert_ref(key, &value);
        // Disabled is BaseScript.Enabled's deprecated inverse spelling, one
        // property on Roblox: PS99 clones pet Actors whose received script
        // says Disabled=true and turns the copy on with Enabled=true.
        if matches!(key, "Enabled" | "Disabled")
            && matches!(class.as_deref(), Some("Script" | "LocalScript"))
        {
            if let Some(flag) = value.as_bool() {
                let other = if key == "Enabled" { "Disabled" } else { "Enabled" };
                data.local_overrides.insert_ref(other, &json!(!flag));
            }
        }
    }
    // Capturing split/join motion can cache the pre-write graph again.
    // Observers, including live mass selectors, need the new components.
    if let Some(parts) = released {
        let sequence = world.sequence;
        world.assembly_history.release_socket_parts(parts, sequence);
    }
    if rigid_edit || socket_move || (matches!(key, "Part0" | "Part1" | "Attachment0" | "Attachment1")
        && class.as_deref().is_some_and(super::joint_graph::joint_class))
    {
        super::joint_graph::note_topology_ids(&mut world, [id]);
    }
    if key.ends_with("Content") {
        world.assets.bind(id, key, &value);
    }
    world.local_revision = world.local_revision.wrapping_add(1).max(1);
    if matches!(key, "Parent" | "Disabled" | "Enabled" | "RunContext" | "Source")
        && local_change_affects_runnable(&world, id, key)
    {
        world.actor_runnable_revision = world.actor_runnable_revision.wrapping_add(1);
    }
    let revision = world.local_revision;
    if !visual {
        if let Some(data) = world.nodes.data_mut(id) {
            data.local_revision = revision;
        }
    }
    // The same row as json!({"kind","id","property","value"}), sized once:
    // built key by key, its four exact growth steps were a tenth of a write.
    let mut mutation = {
        let mut row = JsonMap::with_capacity(4);
        row.insert("kind".to_owned(), Json::String("set".to_owned()));
        row.insert("id".to_owned(), Json::String(id.to_owned()));
        row.insert("property".to_owned(), Json::String(key.to_owned()));
        row.insert("value".to_owned(), value.clone());
        Json::Object(row)
    };
    if world.local_namespace.starts_with("local:actor:") {
        if key == "Parent" {
            mutation["_base_parent"] = json!(old_parent);
        } else if matches!(
            key,
            "PivotOffset" | "PrimaryPart" | "Part0" | "Part1" | "Attachment0" | "Attachment1"
            | "Anchored" | "Massless" | "RootPriority" | "CanCollide" | "CanTouch" | "CanQuery"
        ) || (matches!(
            key,
            "Size" | "Shape" | "CollisionGroup" | "CollisionGroupId"
            | "Material" | "MaterialVariant" | "CustomPhysicalProperties"
        ) && class.as_deref().is_some_and(|c| class_is_a(c, "BasePart")))
            || (class.as_deref() == Some("MaterialVariant")
                && matches!(key, "BaseMaterial" | "CustomPhysicalProperties"))
            // Host workspace settings can change without a node revision.
            || (class.as_deref() == Some("Workspace") && matches!(
                key,
                "Gravity" | "GlobalWind" | "AirDensity" | "AirTurbulenceIntensity"
                | "FluidForces" | "TouchesUseCollisionGroups"
                | "FallHeightEnabled" | "FallenPartsDestroyHeight"
            ))
            || class.as_deref().is_some_and(|c| actuator_input(c, key))
        {
            mutation["_base_physics_input"] = json!(old_value);
        }
        mutation["_base_local_revision"] = json!(base_local_revision);
        mutation["_result_local_revision"] = json!(revision);
    }
    world
        .effects
        .entry("mutations")
        .or_insert_with(|| Json::Array(vec![]))
        .as_array_mut()
        .unwrap()
        .push(mutation);
    drop(world);
    if let Some(before) = material_before {
        let mut w = ctx.borrow_mut();
        let after = super::material_history::capture(&w, None);
        let sequence = w.sequence;
        w.material_history.record(before, after, false, sequence);
    }
    let changed = !old_value
        .as_ref()
        .is_some_and(|old| super::property_events::member_equal(class.as_deref().unwrap_or(""), key, old, &value));
    if changed && (rigid_edit || socket_move) && !value.is_null() && value != Json::Bool(false) {
        super::frame_phases::local_physics::rigid_joined(lua, ctx);
    } else if key == "Parent" && new_parent.is_some() && old_parent != new_parent {
        super::frame_phases::local_physics::container_joined(lua, ctx, id);
    }
    if key == "CurrentCamera" {
        super::camera::refresh(lua, ctx)?;
    }
    let derived_changed = |lua: &Lua, first: bool| -> mlua::Result<()> {
        if let Some((name, at_first, before)) = &derived {
            if *at_first == first && get_property(ctx, id, name).ok() != *before {
                emit_property_changed(lua, ctx, id, name)?;
            }
        }
        Ok(())
    };
    if character_property {
        super::player_lifecycle::local_character(lua, ctx, id, old_value.as_ref(), &value)?;
    } else if changed && key != "Parent" {
        if class.as_deref() == Some("ControllerPartSensor")
            && matches!(key, "SensedPart" | "HitFrame" | "HitNormal" | "UpdateType" | "SensorMode")
        {
            super::frame_phases::local_physics::manual_contact_changed(lua, ctx, id);
        }
        if class.as_deref() == Some("RocketPropulsion") && rocket_rearm_key(key) {
            ctx.borrow_mut().rocket_arrivals.remove(id);
        }
        if matches!(key, "Attachment0" | "Attachment1" | "Enabled" | "Mode" | "RelativeTo"
            | "ReactionForceEnabled" | "ReactionTorqueEnabled" | "IsKinematic")
        {
            super::frame_phases::local_physics::binding_changed(lua, ctx, id, key);
        }
        if key == "Name" && (class.as_deref() == Some("Player")
            || (class.as_deref() == Some("Model") && ctx.borrow().nodes.parent(id).flatten()
                .is_some_and(|parent| ctx.borrow().nodes.class_name(&parent) == Some("Workspace"))))
        {
            super::player_lifecycle::local_named(lua, ctx)?;
        }
        if key == "NodeType" && class.as_deref() == Some("AnimationNodeDefinition") {
            super::engine_methods::reset_animation_pins(lua, ctx, id, old_value.as_ref())?;
        }
        if (key == "Value" && class.as_deref() == Some("NumberValue"))
            || (key == "AutomaticScalingEnabled" && class.as_deref() == Some("Humanoid") && value == true)
        {
            super::movement::scale_changed(lua, ctx, id, key)?;
        }
        if constrained && matches!(key, "MinValue" | "MaxValue") {
            if let Ok(current) = get_property(ctx, id, "Value") {
                if let Some(limit) = constrained_limit(ctx, id, &current) {
                    set_property(lua, ctx, id, "Value", limit)?;
                }
            }
        }
        if rigid_anchor_change && (anchor_motion.is_some() || value == Json::Bool(false)) {
            // Resolve the new rigid components before property listeners run.
            super::joint_graph::invalidate_id(ctx, id);
            super::geometry::SplitMotion::anchor_changed(lua, ctx, id, anchor_motion)?;
        } else if anchor_change && value == Json::Bool(false) {
            super::frame_phases::local_physics::wake_released(lua, ctx, id);
        }
        if key == "Position" && class.as_deref() == Some("BodyPosition") {
            super::frame_phases::local_physics::position_goal_changed(lua, ctx, id);
        }
        live_collections::refresh(lua, ctx)?;
        derived_changed(lua, true)?;
        if key == "Source" && class.as_deref() == Some("CustomEventReceiver") {
            super::custom_events::changed(lua, ctx, id, old_value.as_ref(), &value)?;
        }
        if class.as_deref() == Some("Weld") && matches!(key, "Part0" | "Part1" | "Name") {
            super::seats::local_edit(lua, ctx, id, None)?;
        }
        if class.as_deref() == Some("Sound") && matches!(key, "SoundId" | "AudioContent") {
            // The old asset unloads (and a held one loads) before SoundId signals.
            super::playback::sound_loading::asset_written(lua, ctx, id, &value)?;
        }
        emit_property_changed(lua, ctx, id, key)?;
        derived_changed(lua, false)?;
        if class.as_deref() == Some("ControllerPartSensor")
            && matches!(key, "HitFrame" | "HitNormal" | "SensedMaterial" | "SensedPart")
            && ctx.borrow().nodes.is_live(id)
        {
            super::signals::fire(lua, ctx, id, "OnSensorOutputChanged", MultiValue::new())?;
        }
        if key == "CFrame" && class.as_deref() == Some("AlignOrientation") {
            let changed_listener = super::signals::has_receivers(lua, ctx, id, "Changed")?;
            for axis in ["PrimaryAxis", "SecondaryAxis", "LookAtPosition"] {
                if !changed_listener && !super::signals::has_receivers(lua, ctx, id, &format!("property:{axis}"))? {
                    continue;
                }
                let before = old_value.as_ref().and_then(|v| super::movement::goal_axis(v, axis).ok());
                if before != super::movement::goal_axis(&value, axis).ok() {
                    emit_property_changed_direct(lua, ctx, id, axis)?;
                }
            }
        }
        super::audio_wiring::publish(lua, ctx, wiring)?;
    }
    if let Some(old) = old_group_id {
        if super::geometry::current_group_id(ctx, id).is_ok_and(|new| new != old) {
            emit_group_id_alias(lua, ctx, id)?;
        }
    }
    if watch_brick {
        let new_brick = super::sequences::closest_brick_json(&value)?;
        if !old_brick
            .as_ref()
            .is_some_and(|old| attribute_value_eq(old, &new_brick))
        {
            emit_property_changed_direct(lua, ctx, id, "BrickColor")?;
        }
    }
    if key == "Parent" && old_parent != new_parent {
        if let Some(previous) = old_parent.as_deref() {
            super::frame_phases::local_physics::parent_changed(lua, ctx, id, previous);
        }
        hierarchy_changed(lua, ctx, id, old_parent, new_parent)?;
        refresh_derived_properties(lua)?;
    }
    if let Some(motion) = split {
        motion.apply(lua, ctx)?;
    }
    if let Some(motion) = join {
        motion.apply(lua, ctx, id)?;
    }
    if let Some(motion) = parent_motion {
        motion.apply(lua, ctx)?;
    }
    if changed && matches!(key, "Name" | "Parent") {
        resolve_instance_handle_waiters(lua, ctx)?;
    }
    if changed && key == "Generator" && class.as_deref() == Some("ProceduralModel") {
        super::engine_methods::watch_generator(lua, ctx, id)?;
    }
    if changed {
        match (class.as_deref(), key, value.as_bool()) {
            (Some("Humanoid"), "Jump", Some(true)) | (Some("Humanoid"), "Sit", Some(false)) =>
                super::seats::local_release(lua, ctx, id, false, true)?,
            (Some("Seat" | "VehicleSeat"), "Disabled", Some(true)) =>
                super::seats::local_release(lua, ctx, id, true, true)?,
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn commit_curve_state(
    ctx: &WorldRef,
    id: &str,
    update: impl FnOnce(&mut super::curves::CurveState) -> mlua::Result<()>,
) -> mlua::Result<()> {
    let mut world = ctx.borrow_mut();
    if !world.nodes.is_live(id) {
        return Err(mlua::Error::RuntimeError(
            "curve instance is unavailable or destroyed".into(),
        ));
    }
    update(&mut world.curve_state)?;
    world.local_revision = world.local_revision.wrapping_add(1).max(1);
    let revision = world.local_revision;
    world.nodes.data_mut(id).unwrap().local_revision = revision;
    Ok(())
}

pub fn is_a(ctx: &WorldRef, id: &str, class: &str) -> bool {
    let world = ctx.borrow();
    world
        .nodes
        .class_name(id)
        .is_some_and(|node_class| class_is_a(node_class, class))
}
pub fn children(ctx: &WorldRef, id: &str) -> Vec<String> {
    let world = ctx.borrow();
    world.nodes.children(id, &world.node_order)
}

pub fn descendants(ctx: &WorldRef, id: &str) -> Vec<String> {
    world_descendants(&ctx.borrow(), id)
}

/// `children` for a World already borrowed.
pub(crate) fn world_children(world: &World, id: &str) -> Vec<String> {
    world.nodes.children(id, &world.node_order)
}

// Memoize borrowed parents only. A provisional false breaks cycles; once
// the walk ends, propagate its result back through just the new entries.
pub(super) fn ancestor_match<'w, K>(
    world: &'w World,
    mut cursor: Option<&'w str>,
    memo: &mut HashMap<K, bool>,
    classify: impl Fn(&str, &str) -> Option<bool>,
) -> bool
where
    K: From<&'w str> + std::borrow::Borrow<str> + Eq + std::hash::Hash,
{
    let start = cursor;
    let mut added = 0;
    let answer = loop {
        let Some(id) = cursor else { break false };
        if let Some(&known) = memo.get(id) { break known; }
        let Some((class, true, parent)) = world.nodes.ancestry_ref(id) else { break false };
        if let Some(result) = classify(id, class) {
            memo.insert(id.into(), result);
            break result;
        }
        memo.insert(id.into(), false);
        added += 1;
        cursor = parent;
    };
    if answer {
        cursor = start;
        for _ in 0..added {
            let Some(id) = cursor else { break };
            *memo.get_mut(id).unwrap() = true;
            cursor = world.nodes.ancestry_ref(id).and_then(|(_, _, parent)| parent);
        }
    }
    answer
}

/// `IsA` on class names.
pub(crate) fn class_is_a_pub(node_class: &str, class: &str) -> bool {
    class_is_a(node_class, class)
}

/// `descendants` for a World already borrowed.
pub(crate) fn world_descendants(world: &World, id: &str) -> Vec<String> {
    world_descendants_except(world, id, |_| false)
}

/// Skip a subtree at its root, with the same traversal order on both paths.
pub(crate) fn world_descendants_except(world: &World, id: &str, skip: impl Fn(&str) -> bool) -> Vec<String> {
    // The shared child index walks only this subtree; repeated calls on many
    // models (one per character, tool, ...) are no longer O(world) each.
    if let Some(result) = world.nodes.indexed_descendants(id, &world.node_order, &skip, 400_000) {
        return result;
    }
    // Temporary headers only: one world pass, then breadth-first traversal.
    // Repeated child scans make large downloaded animation trees quadratic.
    let mut by_parent = HashMap::<String, Vec<&str>>::new();
    for key in &world.node_order {
        let key: &str = key.as_ref();
        if let Some(parent) = world.nodes.live_parent_str(key) {
            match by_parent.get_mut(parent.as_ref()) {
                Some(children) => children.push(key),
                None => {
                    by_parent.insert(parent.into_owned(), vec![key]);
                }
            }
        }
    }
    let mut pending = by_parent.remove(id).unwrap_or_default();
    let mut result = Vec::new();
    let mut seen = std::collections::HashSet::from([id]);
    let mut cursor = 0;
    while cursor < pending.len() {
        let child = pending[cursor];
        cursor += 1;
        if !seen.insert(child) || skip(child) {
            continue;
        }
        result.push(child.to_owned());
        if result.len() > 400_000 {
            break;
        }
        if let Some(children) = by_parent.remove(child) {
            pending.extend(children);
        }
    }
    result
}

pub fn ordered_ids(ctx: &WorldRef) -> Vec<String> {
    ctx.borrow()
        .node_order
        .iter()
        .map(|id| id.to_string())
        .collect()
}

/// Every live descendant of `root` from the shared child index, or None when the
/// index cannot answer.
pub(crate) fn indexed_subtree(world: &World, root: &str, limit: usize) -> Option<Vec<String>> {
    world.nodes.indexed_descendants(root, &world.node_order, |_| false, limit)
}

/// The first id in world order that is in `ids`, without copying the order.
/// `node_order` positions, valid for one `order_epoch` (the order only grows
/// in between, so a first position never moves).
#[derive(Default)]
pub(crate) struct OrderPositions {
    epoch: Option<u64>,
    len: usize,
    first: std::collections::HashMap<Arc<str>, u32, foldhash::fast::RandomState>,
}

/// The member of `ids` that comes first in world order. Assembly root ties
/// asked this for every posed joint, and each answer walked the whole order
/// (Brookhaven: a fifth of the VM thread).
/// The id that joined the world last (the newest instance).
pub(crate) fn last_ordered_id_in(ctx: &WorldRef, ids: &std::collections::HashSet<&str>) -> Option<String> {
    let world = ctx.borrow();
    let cache = order_positions(&world);
    ids.iter()
        .filter_map(|id| cache.first.get(*id).map(|&position| (position, *id)))
        .max()
        .map(|(_, id)| id.to_owned())
}

/// Where `id` stands in world order (the order instances joined the world).
pub(crate) fn order_position(world: &World, id: &str) -> Option<u32> {
    order_positions(world).first.get(id).copied()
}

fn order_positions(world: &World) -> std::cell::RefMut<'_, OrderPositions> {
    let mut cache = world.order_positions.borrow_mut();
    if cache.epoch != Some(world.order_epoch) || cache.len > world.node_order.len() {
        cache.first.clear();
        cache.len = 0;
        cache.epoch = Some(world.order_epoch);
    }
    let start = cache.len;
    for (offset, id) in world.node_order[start..].iter().enumerate() {
        cache.first.entry(id.clone()).or_insert((start + offset) as u32);
    }
    cache.len = world.node_order.len();
    cache
}

/// Sort ids into world order (the order instances joined the world, which
/// for a cloned or replicated tree is its document order). Unknown ids go
/// last, by id.
pub(crate) fn sort_in_world_order(ctx: &WorldRef, ids: &mut [String]) {
    let world = ctx.borrow();
    let cache = order_positions(&world);
    ids.sort_by(|a, b| {
        let position = |id: &str| cache.first.get(id).copied().unwrap_or(u32::MAX);
        position(a).cmp(&position(b)).then_with(|| a.cmp(b))
    });
}

pub(crate) fn ordered_matching_ids(ctx: &WorldRef, matches: impl Fn(&str) -> bool) -> Vec<String> {
    let world = ctx.borrow();
    world
        .node_order
        .iter()
        .filter(|id| {
            world
                .nodes
                .class_name(id.as_ref())
                .is_some_and(&matches)
        })
        .map(|id| id.to_string())
        .collect()
}

pub(crate) fn watch_property_signal(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<()> {
    if matches!(key, "Touched" | "TouchEnded") && is_a(ctx, id, "BasePart") {
        // Roblox lets a script connect Touched on a CanTouch=false part (Brookhaven
        // and Jailbreak do on every join); the events just don't fire while it is
        // off. Throwing here broke those games' scripts.
        // Both events share one child. Give it its public name before
        // publishing ChildAdded, without exposing an Instance.new constructor.
        if ctx.borrow().nodes.is_live(id)
            && ctx.borrow().first_child_of_class(id, "TouchTransmitter").is_none()
        {
            create_described(lua, ctx, "TouchTransmitter", Some(id),
                Some(("TouchInterest", JsonMap::new())), None, &[], &Json::Null)?;
        }
    }
    super::movement::watch_attachment_signal(lua, ctx, id, key)?;
    super::styling::query::watch(lua, ctx, id, key)?;
    super::styling::events::watch(lua, ctx, id, key)?;
    super::audio_wiring::watch_signal(lua, ctx, id, key);
    super::playback::watch_sound_load(lua, ctx, id, key)?;
    super::custom_events::watch(lua, key);
    super::joint_graph::watch_signal(lua, ctx, id, key)?;
    super::geometry::mass_events::watch_signal(lua, ctx, id, key)
}

pub(crate) fn refresh_derived_properties(lua: &Lua) -> mlua::Result<()> {
    super::styling::query::refresh(lua)?;
    super::styling::events::refresh(lua)?;
    super::movement::refresh_attachments(lua)?;
    super::joint_graph::refresh(lua)?;
    super::geometry::mass_events::refresh(lua)
}

/// Actor-fork mutation journals carry private local revision fences until the
/// host merges them into the root world.
pub fn uses_actor_namespace(ctx: &WorldRef) -> bool {
    ctx.borrow().local_namespace.starts_with("local:actor:")
}

#[inline]
pub(super) fn require_serial(lua: &Lua, ctx: &WorldRef, name: &str) -> mlua::Result<()> {
    if uses_actor_namespace(ctx) && super::scheduler::is_parallel(lua) {
        return Err(mlua::Error::RuntimeError(format!(
            "Function {name} is not safe to call in parallel"
        )));
    }
    Ok(())
}

/// Advance a local instance revision and return the revision this write was
/// based on. Only actor-fork mutation journals expose that base privately.
pub fn bump_local_revision(ctx: &WorldRef, id: &str) -> mlua::Result<u64> {
    let mut world = ctx.borrow_mut();
    if !world.nodes.contains_key(id) {
        return Err(mlua::Error::RuntimeError(
            "instance is not in this world".into(),
        ));
    }
    let base = world.nodes.local_revision(id).unwrap_or(0);
    world.local_revision = world.local_revision.wrapping_add(1).max(1);
    let revision = world.local_revision;
    if let Some(data) = world.nodes.data_mut(id) {
        data.local_revision = revision;
    }
    Ok(base)
}

fn class_parents() -> &'static HashMap<String, Vec<String>> {
    static PARENTS: OnceLock<HashMap<String, Vec<String>>> = OnceLock::new();
    PARENTS.get_or_init(|| {
        let bytes = include_str!("../../../runtime/class-parents-751.json");
        let mut parents = serde_json::from_str::<Json>(bytes)
            .ok()
            .and_then(|v| v.get("parents").cloned())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(class, value)| {
                let parents = match value {
                    Json::String(parent) => vec![parent],
                    Json::Array(values) => values
                        .into_iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect(),
                    _ => return None,
                };
                Some((class, parents))
            })
            .collect::<HashMap<_, _>>();
        // NotBrowsable in the pinned dump, but creatable and inherits sensor events.
        parents.insert("PhysicsActivitySensor".into(), vec!["SensorBase".into()]);
        parents
            .entry("GlobalSettings".into())
            .or_insert_with(|| vec!["GenericSettings".into()]);
        parents
            .entry("GenericSettings".into())
            .or_insert_with(|| vec!["ServiceProvider".into()]);
        parents
            .entry("ServiceProvider".into())
            .or_insert_with(|| vec!["Instance".into()]);
        parents
            .entry("PluginManager".into())
            .or_insert_with(|| vec!["Instance".into()]);
        parents
            .entry("PluginManagerInterface".into())
            .or_insert_with(|| vec!["Instance".into()]);
        parents
    })
}
pub fn emit(ctx: &WorldRef, key: &str, mut value: Json) {
    let mut world = ctx.borrow_mut();
    if key == "mutations" && value.get("_base_local_revision").is_some() {
        if let Some(revision) = value
            .get("id")
            .and_then(Json::as_str)
            .and_then(|id| world.nodes.get(id))
            .map(|node| node.local_revision)
        {
            value["_result_local_revision"] = json!(revision);
        }
    }
    let values = world
        .effects
        .entry(key)
        .or_insert_with(|| Json::Array(vec![]));
    if let Json::Array(items) = values {
        items.push(value);
    }
}

/// Marks a local create row whose `properties` hold only the node's own values.
/// The rest are the class's constructor defaults, which readers re-apply with
/// `create_row_properties` instead of every row carrying a copy of each.
pub(crate) const CONSTRUCTOR_DEFAULTS_MARKER: &str = "_constructor_defaults";
/// With `CONSTRUCTOR_DEFAULTS_MARKER`: default keys the node no longer has.
pub(crate) const HIDDEN_DEFAULTS_MARKER: &str = "_hidden_defaults";

/// The `properties` of a create row for `properties`. A map that shares
/// constructor defaults is written as its own values plus markers, which
/// `create_row_properties` and `expand_create_row` understand; any other map is
/// written in full.
pub(crate) fn write_row_properties(
    node: &mut JsonMap<String, Json>,
    properties: &super::property_map::PropertyMap,
) {
    if properties.defaults().is_some() {
        node.insert("properties".into(), Json::Object(properties.local_map()));
        node.insert(CONSTRUCTOR_DEFAULTS_MARKER.into(), Json::Bool(true));
        if !properties.hidden().is_empty() {
            node.insert(HIDDEN_DEFAULTS_MARKER.into(), json!(properties.hidden()));
        }
    } else {
        node.insert("properties".into(), json!(properties));
    }
}

#[cfg(test)]
pub(crate) fn constructor_defaults_for_test(class: &str) -> Option<&'static JsonMap<String, Json>> {
    constructor_defaults_map(class)
}

fn constructor_defaults_map(class: &str) -> Option<&'static JsonMap<String, Json>> {
    (if class == "Player" { Some(local_player_constructor()) } else { constructor_class(class) })
        .and_then(|description| description.get("properties"))
        .and_then(Json::as_object)
}

/// Properties for a node rebuilt from a create row: shared constructor
/// defaults for a marked row, then the row's own values.
pub(crate) fn create_row_properties(
    record: &JsonMap<String, Json>,
    class: &str,
    own: &JsonMap<String, Json>,
) -> super::property_map::PropertyMap {
    let mut properties = match record.get(CONSTRUCTOR_DEFAULTS_MARKER) {
        Some(Json::Bool(true)) => constructor_defaults_map(class)
            .map(super::property_map::PropertyMap::with_defaults)
            .unwrap_or_default(),
        _ => super::property_map::PropertyMap::new(),
    };
    if let Some(Json::Array(hidden)) = record.get(HIDDEN_DEFAULTS_MARKER) {
        for key in hidden.iter().filter_map(Json::as_str) {
            properties.hide(key);
        }
    }
    for (key, value) in own {
        properties.insert(key.clone(), value.clone());
    }
    properties
}

/// Rewrite a marked create row into the full form external observers saw
/// before rows were compacted: complete `properties`, no marker.
pub(crate) fn expand_create_row(row: &mut Json) {
    let Some(node) = row.get_mut("node").and_then(Json::as_object_mut) else {
        return;
    };
    if !node.contains_key(CONSTRUCTOR_DEFAULTS_MARKER) {
        return;
    }
    let class = node.get("class_name").and_then(Json::as_str).unwrap_or_default().to_owned();
    let own = node.get("properties").and_then(Json::as_object).cloned().unwrap_or_default();
    let full = create_row_properties(node, &class, &own).to_map();
    node.remove(CONSTRUCTOR_DEFAULTS_MARKER);
    node.remove(HIDDEN_DEFAULTS_MARKER);
    node.insert("properties".into(), Json::Object(full));
}

#[path = "constructor_catalog.rs"]
mod constructor_catalog;
fn constructor_class(class: &str) -> Option<&'static Json> {
    constructor_catalog::class(class)
}

fn constructor_creatable(_class: &str, description: &Json) -> bool {
    // The 745 catalog marks the whole ReflectionMetadata family
    // non-creatable, and a real 0.751 client refuses each of them too (read
    // on a real 0.751 client, 23 Dec 2026).
    description.get("creatable").and_then(Json::as_bool) == Some(true)
}

/// The Name a new instance of `class` gets on Roblox ("Blur" for BlurEffect,
/// "Event" for BindableEvent, else the class name). The server leaves Name out
/// of a replicated instance whose Name is that default, so received instances
/// must get it too (Work at a Pizza Place / Grow a Garden read
/// `Lighting.Blur`, which Rove had named "BlurEffect").
pub(crate) fn default_instance_name(class: &str) -> &str {
    // Name lookups alone should not decode a class's full property catalog.
    rove_client_core::default_names::default_name(class)
}

fn local_player_constructor() -> &'static Json {
    static PLAYER: OnceLock<Json> = OnceLock::new();
    PLAYER.get_or_init(|| {
        json!({
            "name":"Player","creatable":true,"properties":{
                "Archivable":{"value":true},"UserId":{"value":0},
                "Character":{"value":null},"GameplayPaused":{"value":false}
            }
        })
    })
}

/// What a fresh Instance.new("Player") reads (read on a real 0.751 client,
/// 23 Dec 2026, at identity 8): no display name or locale of its own,
/// Connected, on the White team colour, with the engine's camera zoom limits.
fn script_player_values() -> [(&'static str, Json); 7] {
    [
        ("CameraMaxZoomDistance", json!(400.0)),
        ("CameraMinZoomDistance", json!(0.5)),
        ("DevEnableMouseLock", json!(true)),
        ("DisplayName", json!("")),
        ("LocaleId", json!("")),
        ("TeamColor", json!({"$brickcolor":1})),
        ("Presence", json!({"$enum":{"type":"PlayerPresence","name":"Connected","value":1}})),
    ]
}

fn local_part_enum_type(class: &str, key: &str) -> Option<&'static str> {
    let ancestry = class_chain(class);
    match key {
        "Material" if ancestry.iter().any(|parent| parent == "BasePart") => Some("Material"),
        "Shape" if ancestry.iter().any(|parent| parent == "Part") => Some("PartType"),
        // The pinned FormFactorPart constructor exposes this legacy enum
        // property on Part, WedgePart, and subclasses through ancestry.
        "formFactorRaw" if ancestry.iter().any(|parent| parent == "FormFactorPart") => {
            Some("FormFactor")
        }
        _ => None,
    }
}

fn local_part_mass_default(class: &str, key: &str) -> Option<Json> {
    let (enum_type, item, value) = match local_part_enum_type(class, key)? {
        "Material" => ("Material", "Plastic", 256),
        "PartType" => ("PartType", "Block", 1),
        "FormFactor" => ("FormFactor", "Brick", 1),
        _ => return None,
    };
    Some(json!({"$enum":{"type":enum_type,"name":item,"value":value}}))
}

pub(crate) fn constructor_default(class: &str, key: &str) -> mlua::Result<(Json, bool)> {
    if let Some(value) = settings_defaults(class).and_then(|map| map.get(key)) {
        return Ok((value.clone(), !matches!(key, "ThreadPoolSize" | "HttpProxyEnabled" | "HttpProxyURL")));
    }
    if key == "BrickColor" && class_chain(class).iter().any(|base| base == "BasePart") {
        let (color, writable) = constructor_default(class, "Color")?;
        return Ok((super::sequences::closest_brick_json(&color)?, writable));
    }
    let description = constructor_class(class);
    if let Some(value) = super::joint_graph::local_mode_default(class, key) {
        return Ok((value, true));
    }
    if key == "FieldOfViewMode" && class_chain(class).iter().any(|c| c == "Camera") {
        return Ok((
            json!({"$enum":{"type":"FieldOfViewMode","name":"Vertical","value":0}}),
            true,
        ));
    }
    if key == "ClassName" {
        return Ok((json!(class), false));
    }
    if key == "Name" {
        let name = description
            .and_then(|desc| desc.get("name"))
            .and_then(Json::as_str)
            .unwrap_or(class);
        return Ok((json!(name), true));
    }
    if key == "Parent" {
        if description.is_some_and(|desc| constructor_creatable(class, desc)) {
            return Ok((Json::Null, true));
        }
        return Err(mlua::Error::RuntimeError(
            "code-instantiated default is unavailable for this property".into(),
        ));
    }
    if let Some(default) = local_part_mass_default(class, key) {
        return Ok((default, true));
    }
    let lower_key = key.to_ascii_lowercase();
    let lookup_key = if key == "Archivable" {
        "archivable"
    } else {
        key
    };
    for candidate in class_chain(class).iter() {
        let desc = constructor_class(candidate);
        if let Some(property) = desc
            .and_then(|desc| desc.get("properties"))
            .and_then(|props| props.get(lookup_key).or_else(|| props.get(&lower_key)))
        {
            let Some(value) = property.get("value") else {
                break;
            };
            return Ok((
                value.clone(),
                property
                    .get("writable")
                    .and_then(Json::as_bool)
                    .unwrap_or(false),
            ));
        }
    }
    Err(mlua::Error::RuntimeError(
        "code-instantiated default is unavailable for this property".into(),
    ))
}

fn json_property_equal(left: &Json, right: &Json) -> bool {
    match (left.as_f64(), right.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => left == right,
    }
}

/// Create one metadata-backed client-local object. This is shared by Instance.new
/// and source playback so default properties and mutation output stay identical.
pub fn create_instance(
    lua: &Lua,
    ctx: &WorldRef,
    class: &str,
    parent: Option<&str>,
) -> mlua::Result<Value> {
    create_initialized_instance(lua, ctx, class, parent, None, None)
}

/// Animation downloads arrive as complete initial state. One create row keeps
/// each node atomic when an Actor replays it into the shared world.
pub(crate) fn create_animation_node(
    lua: &Lua,
    ctx: &WorldRef,
    class: &str,
    name: &str,
    parent: Option<&str>,
    properties: JsonMap<String, Json>,
    attributes: Option<&JsonMap<String, Json>>,
) -> mlua::Result<Value> {
    if !matches!(
        class,
        "KeyframeSequence"
            | "Keyframe"
            | "Pose"
            | "NumberPose"
            | "KeyframeMarker"
            | "AnimationRigData"
            | "Folder"
            | "FloatCurve"
    ) || name.len() > 1024
        || crate::json_bounds::serialized_len(&(&properties, attributes))
            .map_err(mlua::Error::external)?
            > 64 * 1024
    {
        return Err(mlua::Error::RuntimeError(
            "animation node exceeds supported limits".into(),
        ));
    }
    create_initialized_instance(lua, ctx, class, parent, Some((name, properties)), attributes)
}

/// Materialize one bounded local animation graph snapshot. As with a
/// keyframe, its initial state must be visible in the create row itself.
pub(crate) fn create_animation_graph(
    lua: &Lua,
    ctx: &WorldRef,
    name: &str,
    properties: JsonMap<String, Json>,
    attributes: &JsonMap<String, Json>,
) -> mlua::Result<Value> {
    create_initialized_instance(
        lua, ctx, "AnimationGraphDefinition", None,
        Some((name, properties)), Some(attributes),
    )
}

/// The constructor description for `class`, or Instance.new's error for a
/// class this thread cannot create (Roblox's wording; scripts compare it).
fn creatable_description(lua: &Lua, class: &str) -> mlua::Result<&'static Json> {
    // A real 0.751 client refuses these even to an executor thread at
    // identity 8 (read on a real 0.751 client, 23 Dec 2026), so no game script
    // makes them either: the Studio-only reflection metadata, annotation and
    // debugger records. Sorted for binary search.
    const CLIENT_REFUSED: &[&str] = &[
        "Annotation",
        "Breakpoint",
        "ReflectionMetadata",
        "ReflectionMetadataCallbacks",
        "ReflectionMetadataClass",
        "ReflectionMetadataClasses",
        "ReflectionMetadataEnum",
        "ReflectionMetadataEnumItem",
        "ReflectionMetadataEnums",
        "ReflectionMetadataEvents",
        "ReflectionMetadataFunctions",
        "ReflectionMetadataMember",
        "ReflectionMetadataProperties",
        "ReflectionMetadataYieldFunctions",
        "StudioAttachment",
        "StudioCallout",
        "WorkspaceAnnotation",
    ];
    if CLIENT_REFUSED.binary_search(&class).is_ok() {
        return Err(mlua::Error::RuntimeError(format!("Unable to create an Instance of type \"{class}\"")));
    }
    // A real 0.751 client makes these for an executor thread (identity 8; read
    // 23 Dec 2026), while a server refused them to a game script (the 745
    // catalog: "Unable to create" for the services, "lacking capability
    // InternalTest" for CustomLog and RealtimeMedia). Which capability the
    // engine checks is unmeasured, so only the threads that hold every
    // capability (7 and 8, as InternalTest) get them; others keep the
    // server-measured refusal below.
    if constructor_catalog::ENGINE_THREAD_CREATABLE.binary_search(&class).is_ok()
        && super::scheduler::has_capability(lua, "InternalTest")
    {
        if let Some(record) = constructor_catalog::engine_thread_record(class) {
            return Ok(record);
        }
    }
    if class == "Player" && !super::scheduler::has_capability(lua, "WritePlayer") {
        return Err(mlua::Error::RuntimeError(
            "The current thread cannot create 'Player' (lacking capability WritePlayer)".into(),
        ));
    }
    let description = if class == "Player" {
        Some(local_player_constructor())
    } else {
        constructor_class(class)
    };
    // Roblox (checked on a server) names the capability some classes need, and refuses a
    // few outright to all but its own scripts.
    if let Some(desc) = description {
        if let Some(capability) = desc.get("create_capability").and_then(Json::as_str) {
            if !super::scheduler::has_capability(lua, capability) {
                return Err(mlua::Error::RuntimeError(format!(
                    "The current thread cannot create '{class}' (lacking capability {capability})"
                )));
            }
        }
        if let Some(message) = desc.get("create_error").and_then(Json::as_str) {
            return Err(mlua::Error::RuntimeError(message.to_owned()));
        }
    }
    description
        .filter(|desc| constructor_creatable(class, desc))
        .ok_or_else(|| mlua::Error::RuntimeError(format!("Unable to create an Instance of type \"{class}\"")))
}

pub(super) fn create_initialized_instance(
    lua: &Lua,
    ctx: &WorldRef,
    class: &str,
    parent: Option<&str>,
    initial: Option<(&str, JsonMap<String, Json>)>,
    attributes: Option<&JsonMap<String, Json>>,
) -> mlua::Result<Value> {
    create_with_tags(lua, ctx, class, parent, initial, attributes, &[])
}

pub(super) fn create_with_tags(
    lua: &Lua,
    ctx: &WorldRef,
    class: &str,
    parent: Option<&str>,
    initial: Option<(&str, JsonMap<String, Json>)>,
    attributes: Option<&JsonMap<String, Json>>,
    tags: &[String],
) -> mlua::Result<Value> {
    let description = creatable_description(lua, class)?;
    create_described(lua, ctx, class, parent, initial, attributes, tags, description)
}

pub(crate) fn create_internal_instance(lua: &Lua, ctx: &WorldRef, class: &str, parent: Option<&str>) -> mlua::Result<Value> {
    if !super::enums::api_class_exists(class) {
        return Err(mlua::Error::RuntimeError(format!("Unknown internal class {class}")));
    }
    create_described(lua, ctx, class, parent, None, None, &[], constructor_class(class).unwrap_or(&Json::Null))
}

fn create_described(
    lua: &Lua, ctx: &WorldRef, class: &str, parent: Option<&str>,
    initial: Option<(&str, JsonMap<String, Json>)>,
    attributes: Option<&JsonMap<String, Json>>, tags: &[String], description: &'static Json,
) -> mlua::Result<Value> {
    let parent = parent.map(ToOwned::to_owned);
    // Roblox accepts a destroyed parent here (Instance.new("Folder", gone)
    // parents the new instance to it); only an unknown instance is an error.
    if let Some(id) = &parent {
        if !ctx.borrow().nodes.contains_key(id) {
            return Err(mlua::Error::RuntimeError(
                "Parent belongs to a different world snapshot".into(),
            ));
        }
    }
    let (id, name, properties) = {
        let mut world = ctx.borrow_mut();
        if world.nodes.len() >= 501_000 {
            return Err(mlua::Error::RuntimeError(
                "local instance limit exceeded".into(),
            ));
        }
        let id = allocate_local_instance_id(&mut world)?;
        let mut name = description
            .get("name")
            .and_then(Json::as_str)
            .unwrap_or(class)
            .to_owned();
        // Share the class's static constructor records instead of copying
        // ~50 nested JSON defaults into every local instance.
        let mut properties = match description.get("properties").and_then(Json::as_object) {
            Some(defaults) => super::property_map::PropertyMap::with_defaults(defaults),
            None => super::property_map::PropertyMap::new(),
        };
        // Every Instance is Archivable unless set otherwise, including the
        // engine-made ones a script cannot construct (ScreenshotHud,
        // CoreGuiConfiguration's views), which have no constructor record.
        if !properties.contains_key("Archivable") {
            properties.insert("Archivable".into(), json!(true));
        }
        // A script-made Player holds these as its own values, so the
        // session's locale, display name and presence (which the local and
        // received players read) do not reach it.
        if class == "Player" {
            for (key, value) in script_player_values() {
                properties.insert(key.into(), value);
            }
        }
        if let Some((initial_name, initial_properties)) = &initial {
            name = (*initial_name).to_owned();
            for (key, value) in initial_properties {
                properties.insert(key.clone(), value.clone());
            }
        }
        (id, name, properties)
    };
    let initial_parent = initial.as_ref().and(parent.clone());
    let node = Node {
        id: id.clone(),
        class_name: class.into(),
        name: name.clone(),
        parent: initial_parent.clone(),
        destroyed: false,
        parent_locked: false,
        server_owned: false,
        received_creation_complete: false,
        attributes_known: true,
        collection_tags_known: true,
        projected: None,
        data: crate::rust_host::world::NodeData {
            properties: properties.clone(),
            local_overrides: Default::default(),
            attributes: attributes.cloned().unwrap_or_default().into(),
            revisions: Default::default(),
            local_revision: 0,
            collection_tags: tags.to_vec(),
        }
        .pack(),
    };
    {
        let mut world = ctx.borrow_mut();
        world.nodes.insert(id.clone(), node);
        world.record_order(&id);
        if let Some((_, fields)) = &initial {
            for (key, value) in fields {
                world.assets.bind(&id, key, value);
            }
        }
        if initial_parent.is_some() && super::joint_graph::joint_class(class) {
            super::joint_graph::note_topology_ids(&mut world, [id.as_str()]);
        }
    }
    emit(
        ctx,
        "mutations",
        {
            let mut row = json!({"kind":"create","node":{"id":id,"class_name":class,"name":name,"parent":initial_parent,
                "attributes":{},"attributes_known":true,"collection_tags":tags,"collection_tags_known":true,
                "destroyed":false,"server_owned":false,"property_revisions":{}}});
            if let Some(attributes) = attributes {
                row["node"]["attributes"] = Json::Object(attributes.clone());
            }
            write_row_properties(row["node"].as_object_mut().unwrap(), &properties);
            row
        },
    );
    if initial.is_some() {
        hierarchy_changed(lua, ctx, &id, None, parent.clone())?;
    } else if let Some(parent) = parent {
        set_property(lua, ctx, &id, "Parent", json!({"$ref":parent}))?;
    }
    instance(lua, ctx, &id)
}

/// Create a small host-managed local service result without admitting new
/// instance classes to the script-facing `Instance.new` constructor.
pub fn create_internal_node(
    lua: &Lua,
    ctx: &WorldRef,
    class: &str,
    parent: Option<&str>,
    properties: serde_json::Map<String, Json>,
) -> mlua::Result<Value> {
    create_named_internal_node(lua, ctx, class, None, parent, properties)
}

/// `create_internal_node` with the Name the engine gives the instance when it
/// makes it (Stats' items), so no Name change follows its creation.
pub(crate) fn create_named_internal_node(
    lua: &Lua,
    ctx: &WorldRef,
    class: &str,
    name: Option<&str>,
    parent: Option<&str>,
    properties: serde_json::Map<String, Json>,
) -> mlua::Result<Value> {
    if !matches!(
        class,
        "PlayerMouse"
            | "PlayerData"
            | "TextChatMessage"
            | "ChatWindowMessageProperties"
            | "Status"
            | "StatsItem"
            | "RunningAverageItemInt"
            | "RunningAverageItemDouble"
            | "TotalCountTimeIntervalItem"
            | "MemStorageConnection"
            | "PlayerScripts"
            | "UserSettings"
            | "UserGameSettings"
            | "GlobalSettings"
            | "PluginManager"
            | "PluginManagerInterface"
            | "Translator"
            | "ClientReplicator"
    ) {
        return Err(mlua::Error::RuntimeError(
            "class is not available to internal node creation".into(),
        ));
    }
    if !crate::json_bounds::exact_within(&properties, 64 * 1024) {
        return Err(mlua::Error::RuntimeError(
            "internal node properties exceed the 64 KiB limit".into(),
        ));
    }
    let (id, node) = {
        let mut world = ctx.borrow_mut();
        if let Some(parent) = parent {
            if !world.nodes.is_live(parent) {
                return Err(mlua::Error::RuntimeError(
                    "internal node parent is unavailable".into(),
                ));
            }
        }
        let id = allocate_local_instance_id(&mut world)?;
        let node = Node {
            id: id.clone(),
            class_name: class.to_owned(),
            name: name.unwrap_or_else(|| service_default_name(class)).to_owned(),
            parent: parent.map(ToOwned::to_owned),
            destroyed: false,
            parent_locked: false,
            server_owned: false,
            received_creation_complete: false,
            attributes_known: true,
            collection_tags_known: true,
            projected: None,
            data: crate::rust_host::world::NodeData {
                properties: properties.into(),
                local_overrides: Default::default(),
                attributes: JsonMap::new().into(),
                revisions: Default::default(),
                local_revision: 0,
                collection_tags: Vec::new(),
            }
            .pack(),
        };
        world.record_order(&id);
        world.nodes.insert(id.clone(), node.clone());
        (id, node)
    };
    emit(
        ctx,
        "mutations",
        json!({"kind":"create","node":{
            "id":node.id,"class_name":node.class_name,"name":node.name,
            "parent":node.parent.as_ref().map(|id| json!(id)).unwrap_or(Json::Null),
            "properties":node.properties,"attributes":node.attributes,
            "attributes_known":node.attributes_known,"collection_tags":node.collection_tags,
            "collection_tags_known":node.collection_tags_known,"destroyed":false,"server_owned":false,
            "property_revisions":revisions_to_json(&node.revisions)
        }}),
    );
    if let Some(parent) = parent {
        hierarchy_changed(lua, ctx, &id, None, Some(parent.to_owned()))?;
    }
    instance(lua, ctx, &id)
}

pub(super) fn settings_defaults(class: &str) -> Option<&'static JsonMap<String, Json>> {
    static NETWORK: OnceLock<JsonMap<String, Json>> = OnceLock::new();
    static TASKS: OnceLock<JsonMap<String, Json>> = OnceLock::new();
    match class {
        "NetworkSettings" => Some(NETWORK.get_or_init(|| JsonMap::from_iter([
            ("HttpProxyEnabled".into(), json!(false)),
            ("HttpProxyURL".into(), json!("")),
            ("IncomingReplicationLag".into(), json!(0.0)),
            ("PrintJoinSizeBreakdown".into(), json!(false)),
            ("PrintPhysicsErrors".into(), json!(false)),
            ("PrintStreamInstanceQuota".into(), json!(false)),
            ("RandomizeJoinInstanceOrder".into(), json!(false)),
            ("RenderStreamedRegions".into(), json!(false)),
            ("ShowActiveAnimationAsset".into(), json!(false)),
        ]))),
        "TaskScheduler" => Some(TASKS.get_or_init(|| JsonMap::from_iter([
            // Each VM runs on one execution lane.
            ("ThreadPoolSize".into(), json!(1)),
            ("ThreadPoolConfig".into(), json!({"$enum":{"type":"ThreadPoolConfig","name":"Auto","value":0}})),
        ]))),
        _ => None,
    }
}

/// Recreate the two local engine singletons without adding a server service or
/// producing a script-visible create mutation.
pub fn ensure_engine_global_node(lua: &Lua, ctx: &WorldRef, class: &str) -> mlua::Result<Value> {
    let global = engine_singleton(lua, ctx, class, None)?;
    if class == "GlobalSettings" {
        // A real 0.751 client's settings() has LuaSettings "Lua",
        // NetworkSettings "Network" and TaskScheduler "Task Scheduler", in
        // that order (read on a real 0.751 client, 23 Dec 2026).
        for service in ["LuaSettings", "NetworkSettings", "TaskScheduler"] {
            engine_singleton(lua, ctx, service, Some("local:engine:GlobalSettings"))?;
        }
    }
    Ok(global)
}

fn engine_singleton(lua: &Lua, ctx: &WorldRef, class: &str, parent: Option<&str>) -> mlua::Result<Value> {
    let id = match class {
        "GlobalSettings" => "local:engine:GlobalSettings",
        "PluginManager" | "PluginManagerInterface" => "local:engine:PluginManager",
        "LuaSettings" if parent.is_some() => "local:engine:LuaSettings",
        "NetworkSettings" if parent.is_some() => "local:engine:NetworkSettings",
        "TaskScheduler" if parent.is_some() => "local:engine:TaskScheduler",
        _ => {
            return Err(mlua::Error::RuntimeError(
                "class is not an engine global singleton".into(),
            ));
        }
    };
    {
        let mut world = ctx.borrow_mut();
        if world.nodes.is_live(id) {
            // Keep the existing singleton stable.
        } else {
            if world.nodes.len() >= 501_000 {
                return Err(mlua::Error::RuntimeError(
                    "engine global node limit exceeded".into(),
                ));
            }
            if !world.nodes.contains_key(id) {
                world.record_order(id);
            }
            let mut properties = JsonMap::from_iter([("Archivable".into(), json!(true))]);
            if let Some(defaults) = settings_defaults(class) {
                properties.extend(defaults.clone());
            }
            world.nodes.insert(
                id.to_owned(),
                Node {
                    id: id.to_owned(),
                    class_name: class.to_owned(),
                    name: match class {
                        "LuaSettings" => "Lua",
                        "NetworkSettings" => "Network",
                        "TaskScheduler" => "Task Scheduler",
                        _ => service_default_name(class),
                    }
                    .to_owned(),
                    parent: parent.map(str::to_owned),
                    destroyed: false,
                    parent_locked: parent.is_some(),
                    server_owned: false,
                    received_creation_complete: false,
                    attributes_known: true,
                    collection_tags_known: true,
                    projected: None,
                    data: crate::rust_host::world::NodeData {
                        properties: properties.into(),
                        local_overrides: Default::default(),
                        attributes: JsonMap::new().into(),
                        revisions: Default::default(),
                        local_revision: 0,
                        collection_tags: Vec::new(),
                    }
                    .pack(),
                },
            );
        }
    };
    instance(lua, ctx, id)
}

fn local_service_supported(class: &str) -> bool {
    matches!(
        class,
        "VirtualInputManager"
            | "VirtualUser"
            | "ContentProvider"
            | "Teams"
            | "ReplicatedFirst"
            | "VRService"
            | "SoundService"
            | "PhysicsService"
            | "MaterialService"
            | "JointsService"
            | "EncodingService"
            | "ReflectionService"
            | "NavigationService"
            | "RbxAnalyticsService"
            | "EventIngestService"
            | "TelemetryService"
            | "PathfindingService"
            | "CorePackages"
            | "SharedTableRegistry"
            | "TextService"
            | "RunService"
            | "HttpService"
            | "ServerStorage"
            | "ServerScriptService"
            | "GuiService"
            | "UserInputService"
            | "ContextActionService"
            | "Lighting"
            | "CoreGui"
            | "CoreGuiConfiguration"
            | "Debris"
            | "CollectionService"
            | "TweenService"
            | "AnimationClipProvider"
            | "KeyframeSequenceProvider"
            | "TestService"
            | "Stats"
            | "LocalizationService"
            // Client scripts reach for these at the top of LocalScripts.
            // Roblox creates them on the client on first GetService even when
            // the server never replicates them; their server-only methods
            // still fail when called, as in Roblox.
            | "MarketplaceService"
            | "CommerceService"
            | "ConfigService"
            | "FeatureMatchingService"
            | "RecommendationService"
            | "BadgeService"
            | "GroupService"
            | "SocialService"
            | "PolicyService"
            | "AvatarEditorService"
            | "ExperienceNotificationService"
            | "CaptureService"
            | "HapticService"
            | "GamepadService"
            | "ProximityPromptService"
            | "TextChatService"
            | "Chat"
            | "TeleportService"
            | "VoiceChatService"
            | "DataStoreService"
            | "MemoryStoreService"
            | "MessagingService"
            | "AnalyticsService"
            | "InsertService"
            | "AssetService"
            | "GeometryService"
            | "ExperienceService"
            | "ScriptContext"
            | "StarterPlayer"
            | "StarterGui"
            | "StarterPack"
            // More services Roblox hands out on first GetService (checked on a
            // server; ControllerService is the client's gamepad service).
            | "ControllerService"
            | "AdService"
            // A real 0.751 client holds these under the DataModel too and
            // GetService hands each out (listed on a real 0.751 client in Work
            // at a Pizza Place, 23 Dec 2026).
            | "AvatarCreationService"
            | "FeatureRestrictionManager"
            | "GenerationService"
            | "ScriptProfilerService"
            | "HeapProfilerService"
            | "ModerationService"
            | "ChangeHistoryService"
            | "KeyboardService"
            | "MouseService"
            | "TouchInputService"
            | "NotificationService"
            | "PermissionsService"
            | "PointsService"
            | "FriendService"
            | "GamePassService"
            | "VideoService"
            | "StylingService"
            | "UIDragDetectorService"
            | "TimerService"
            | "PlayerViewService"
            // A real client creates a NetworkClient (its own connection peer)
            // locally in a running game, with a ClientReplicator child. The
            // server never replicates it (NotReplicated), so Rove builds it the
            // same way: scripts that GetService it, walk game:GetChildren(), or
            // FindFirstChildOfClass("NetworkClient") must see it as on Roblox.
            | "NetworkClient"
            // The rest of the engine's own services a real 0.751 client holds
            // under the DataModel in every game (listed on the real client,
            // 23 Dec 2026); see REAL_CLIENT_SERVICES.
            | "VideoCaptureService"
            | "MicroProfilerService"
            | "HttpRbxApiService"
            | "CookiesService"
            | "Selection"
            | "ScriptService"
            | "BrowserService"
            | "SlimContentProvider"
            | "Packages"
            | "GuidRegistryService"
            | "GenericChallengeService"
            | "MemStorageService"
            | "TextBoxService"
            | "MeshContentProvider"
            | "SolidModelContentProvider"
            | "HSRDataContentProvider"
            | "VideoScreenCaptureService"
            | "Visit"
            | "TraceRouteService"
            | "UserService"
            | "CreatorStoreService"
            | "SpawnerService"
            // Services a real 0.751 client makes on the first GetService
            // (FindService gives nil before it, the service after; read on a
            // real 0.751 client, 23 Dec 2026). See CLIENT_LAZY_SERVICES.
            | "AnimationFromVideoCreatorService"
            | "AssetDeliveryProxy"
            | "HeightmapImporterService"
            | "IncrementalPatchBuilder"
            | "InstanceExtensionsService"
            | "InstanceRegistryService"
            | "LinkedInstanceService"
            | "PackageService"
            | "PlayerDataService"
            | "PopLatencyService"
            | "Preloaded"
            | "PublishService"
            | "SceneAnalysisService"
            | "SerializationService"
            | "StartupMessageService"
            | "UGCValidationService"
            | "VisibilityCheckDispatcher"
            | "VisualizationModeService"
    )
}

/// Engine services a real 0.751 client already holds under the DataModel when
/// a game's scripts run, though the server never replicates them, in the
/// order its `game:GetChildren()` lists them (read on the real client in Work
/// at a Pizza Place, 23 Dec 2026). Rove makes them at start as the client
/// does, so `game:FindService("Stats")`, `#game:GetChildren()` and walks over
/// the DataModel see them before any script asks for one by name.
pub(crate) const REAL_CLIENT_SERVICES: &[&str] = &[
    "Stats", "TimerService", "VideoCaptureService", "MicroProfilerService",
    "KeyframeSequenceProvider", "AnimationClipProvider", "NotificationService",
    "HttpRbxApiService", "SharedTableRegistry", "GamePassService", "CookiesService",
    "Selection", "KeyboardService", "MouseService", "ScriptService", "TouchInputService",
    "BrowserService", "AnalyticsService", "SlimContentProvider", "Packages",
    "GuidRegistryService", "ScriptContext", "GenericChallengeService", "MemStorageService",
    "ChangeHistoryService", "StylingService", "UIDragDetectorService", "TextBoxService",
    "MeshContentProvider", "SolidModelContentProvider", "HSRDataContentProvider",
    "VideoScreenCaptureService", "ControllerService", "HapticService", "Visit",
    "TraceRouteService", "PermissionsService", "UserService", "GroupService",
    "CreatorStoreService", "ExperienceNotificationService", "SpawnerService",
];

/// The order a real 0.751 client's `game:GetChildren()` lists the DataModel's
/// services in (read on a real 0.751 client in Work at a Pizza Place, 23 Dec
/// 2026). The client makes its services when it starts, Workspace first, and
/// the server's replicated services (Workspace, Lighting, ReplicatedStorage...)
/// are bound into those instances, so they keep the engine's places instead of
/// the order they arrived in. Rove receives them before it makes its own, so
/// `World::rank_datamodel_children` sorts the DataModel's children by this
/// table. Classes it does not name (the real list's FilteredSelections, which
/// Rove does not have, and anything made later) follow in their own order,
/// as a real client appends a child it makes late.
pub(crate) const REAL_CLIENT_DATAMODEL_ORDER: &[&str] = &[
    "Workspace", "RunService", "GuiService", "Stats", "TimerService", "SoundService",
    "VideoCaptureService", "LogService", "MicroProfilerService", "ContentProvider",
    "KeyframeSequenceProvider", "AnimationClipProvider", "Chat", "MarketplaceService",
    "Players", "PointsService", "NotificationService", "ReplicatedFirst", "HttpRbxApiService",
    "TweenService", "MaterialService", "TextChatService", "TextService", "SharedTableRegistry",
    "StarterPlayer", "StarterPack", "StarterGui", "LocalizationService", "PolicyService",
    "TeleportService", "JointsService", "CollectionService", "PhysicsService", "BadgeService",
    "FriendService", "InsertService", "GamePassService", "Debris", "CookiesService",
    "Selection", "UserInputService", "KeyboardService", "MouseService", "VRService",
    "ContextActionService", "ScriptService", "AssetService", "TouchInputService",
    "BrowserService", "CaptureService", "AnalyticsService", "SlimContentProvider", "Packages",
    "GuidRegistryService", "ScriptContext", "HttpService", "Lighting", "VideoService",
    "GenericChallengeService", "MemStorageService", "ChangeHistoryService", "GamepadService",
    "StylingService", "UIDragDetectorService", "TextBoxService", "MeshContentProvider",
    "SolidModelContentProvider", "HSRDataContentProvider", "VideoScreenCaptureService",
    "ControllerService", "HapticService", "NetworkClient", "VoiceChatService", "Visit",
    "TraceRouteService", "PermissionsService", "AdService", "Teams",
    "FeatureRestrictionManager", "CommerceService", "RecommendationService",
    "ReplicatedStorage", "TestService", "SocialService", "ProximityPromptService",
    "AvatarCreationService", "AvatarEditorService", "GenerationService",
    "ScriptProfilerService", "HeapProfilerService", "ModerationService", "UserService",
    "GroupService", "CreatorStoreService", "ExperienceNotificationService", "SpawnerService",
    "PathfindingService",
];

/// Where a DataModel child of `class` goes among its siblings: its place in
/// `REAL_CLIENT_DATAMODEL_ORDER`, or after every class listed there.
fn datamodel_child_rank(class: Option<&str>) -> usize {
    class
        .and_then(|class| REAL_CLIENT_DATAMODEL_ORDER.iter().position(|known| *known == class))
        .unwrap_or(REAL_CLIENT_DATAMODEL_ORDER.len())
}

/// Services the server fills with content (StarterPlayer and friends, and
/// Lighting's sky and post effects, SoundService's sound groups, Chat and
/// LocalizationService tables): a real client only has the server's instance,
/// so GetService, FindService and game.<Name> must give that one, not a copy
/// Rove made before it arrived (Work at a Pizza Place: game.Lighting.Blur
/// failed because GetService returned an empty local Lighting while the
/// server's Lighting held 22 effects).
pub(crate) fn prefers_replicated_service(class: &str) -> bool {
    matches!(
        class,
        "StarterPlayer" | "StarterPack" | "StarterGui" | "Teams" | "ReplicatedFirst" | "JointsService"
            | "MaterialService" | "Lighting" | "SoundService" | "LocalizationService" | "Chat"
            | "TextChatService"
    )
}

/// The server's live instance of service `class` under the DataModel, if any.
pub(crate) fn replicated_service_id(world: &World, class: &str) -> Option<String> {
    let game_id = world_globals::preferred_game(world)?;
    world
        .nodes
        .matching_class_ids(|node_class| node_class == class)
        .filter(|id| world.nodes.is_live(id) && world.nodes.server_owned(id) == Some(true))
        .find(|id| world.nodes.parent(id).flatten().as_deref() == Some(game_id.as_str()))
        .map(str::to_owned)
}

/// The executor's hidden-UI container: a session-local Folder under CoreGui
/// (which itself must exist for GUI parenting), as Myriad's gethui check
/// requires a ScreenGui/BasePlayerGui/Folder that is not the uncloned
/// CoreGui. Scripts parent their ScreenGuis here.
pub fn ensure_hidden_ui_container(lua: &Lua, ctx: &WorldRef) -> mlua::Result<Value> {
    let coregui = ensure_client_service(lua, ctx, "CoreGui")?;
    let Some(coregui_id) = instance_id(&coregui) else {
        return Ok(coregui);
    };
    let existing = {
        let world = ctx.borrow();
        let ids: Vec<String> = world
            .nodes
            .matching_class_ids(|node_class| node_class == "Folder")
            .filter(|id| {
                world.nodes.header_name(id).is_some_and(|name| name == "RoveHui")
                    && world.nodes.parent(id).flatten().as_deref() == Some(coregui_id.as_str())
                    && world.nodes.server_owned(id) == Some(false)
            })
            .map(str::to_owned)
            .collect();
        ids.into_iter().next()
    };
    if let Some(id) = existing {
        return instance(lua, ctx, &id);
    }
    let (id, ) = {
        let mut world = ctx.borrow_mut();
        if world.nodes.len() >= 400_000 {
            return Err(mlua::Error::RuntimeError(
                "world node limit exceeded".into(),
            ));
        }
        let id = allocate_local_instance_id(&mut world)?;
        let node = Node {
            id: id.clone(),
            class_name: "Folder".to_owned(),
            name: "RoveHui".to_owned(),
            parent: Some(coregui_id.clone()),
            destroyed: false,
            parent_locked: false,
            server_owned: false,
            received_creation_complete: false,
            attributes_known: true,
            collection_tags_known: true,
            projected: None,
            data: crate::rust_host::world::NodeData {
                properties: JsonMap::from_iter([("Archivable".into(), json!(true))]).into(),
                local_overrides: Default::default(),
                attributes: JsonMap::new().into(),
                revisions: Default::default(),
                local_revision: 0,
                collection_tags: Vec::new(),
            }
            .pack(),
        };
        world.record_order(&id);
        world.nodes.insert(id.clone(), node);
        (id, )
    };
    emit(
        ctx,
        "mutations",
        json!({"kind":"create","node":{
            "id":id,"class_name":"Folder","name":"RoveHui","parent":coregui_id,
            "properties":{"Archivable":true},"attributes":{},"attributes_known":true,
            "collection_tags":[],"collection_tags_known":true,"destroyed":false,
            "server_owned":false,"property_revisions":{}
        }}),
    );
    hierarchy_changed(lua, ctx, &id, None, Some(coregui_id))?;
    instance(lua, ctx, &id)
}

/// Return the stable client-owned local service Instance, creating it only for
/// the pinned list of services that the legacy runtime supplies locally.
pub fn ensure_client_service(lua: &Lua, ctx: &WorldRef, class: &str) -> mlua::Result<Value> {
    ensure_client_service_ranked(lua, ctx, class, true)
}

/// `ensure_client_service`; with `rank` false a service it makes is left at
/// the end of the DataModel's children, for a caller that makes many and
/// ranks them once (`install`; each ranking is a pass over the world order).
fn ensure_client_service_ranked(lua: &Lua, ctx: &WorldRef, class: &str, rank: bool) -> mlua::Result<Value> {
    if !local_service_supported(class) {
        return Err(mlua::Error::RuntimeError(format!(
            "local service {class} is unsupported"
        )));
    }
    let existing = {
        let mut world = ctx.borrow_mut();
        // Prefer the replicated service (a real client sees the server's
        // StarterPlayer, not a copy); fall back to one made locally.
        let game_id = world_globals::preferred_game(&world);
        // The service this function chose before, while it is still the kind
        // it would choose: indexing `game.RunService` and the like every frame
        // otherwise listed every record of the class by a pass over the world.
        let container = prefers_replicated_service(class);
        let remembered = world.services.get(class).cloned().filter(|id| {
            world.nodes.is_live(id)
                && world.nodes.class_name(id) == Some(class)
                && if container {
                    world.nodes.server_owned(id) == Some(true)
                        && game_id.is_some()
                        && world.nodes.parent(id).flatten() == game_id
                } else {
                    world.nodes.server_owned(id) == Some(false)
                }
        });
        if let Some(id) = remembered {
            drop(world);
            return instance(lua, ctx, &id);
        }
        let candidates: Vec<String> = world
            .nodes
            .matching_class_ids(|node_class| node_class == class)
            .filter(|id| world.nodes.is_live(id))
            .map(str::to_owned)
            .collect();
        // Engine-driven services (RunService, UserInputService, ...) must stay
        // the local node the engine fires events on. Plain containers that
        // the server replicates (StarterPlayer and friends) are the server's
        // instance on a real client, so prefer that over a local copy.
        // Only a local node under the DataModel is the service: Instance.new
        // of a service class (TestService, ProximityPromptService...) makes a
        // plain unparented instance on a real 0.751 client, which GetService
        // does not hand out.
        let local = candidates.iter().find(|id| {
            world.nodes.server_owned(id) == Some(false)
                && game_id.is_some()
                && world.nodes.parent(id).flatten() == game_id
        });
        let replicated = candidates.iter().find(|id| {
            world.nodes.server_owned(id) == Some(true)
                && game_id.is_some()
                && world.nodes.parent(id).flatten() == game_id
        });
        let existing_id = if container { replicated.or(local) } else { local }.cloned();
        if let Some(id) = existing_id {
            world.services.insert(class.to_owned(), id.clone());
            Some(id)
        } else {
            None
        }
    };
    if let Some(id) = existing {
        return instance(lua, ctx, &id);
    }
    let (id, game_id) = {
        let mut world = ctx.borrow_mut();
        // No node cap here: services are a small fixed set, and a huge world
        // (Grow a Garden) still gets its GetService answer like on Roblox.
        let game_id = world_globals::preferred_game(&world)
            .ok_or_else(|| {
                mlua::Error::RuntimeError(
                    "DataModel is unavailable for local service creation".into(),
                )
            })?;
        let id = allocate_local_instance_id(&mut world)?;
        let node = Node {
            id: id.clone(),
            class_name: class.to_owned(),
            name: service_default_name(class).to_owned(),
            parent: Some(game_id.clone()),
            destroyed: false,
            parent_locked: false,
            server_owned: false,
            received_creation_complete: false,
            attributes_known: true,
            collection_tags_known: true,
            projected: None,
            data: crate::rust_host::world::NodeData {
                properties: JsonMap::from_iter([("Archivable".into(), json!(service_default_archivable(class)))]).into(),
                local_overrides: Default::default(),
                attributes: JsonMap::new().into(),
                revisions: Default::default(),
                local_revision: 0,
                collection_tags: Vec::new(),
            }
            .pack(),
        };
        world.record_order(&id);
        world.nodes.insert(id.clone(), node);
        world.services.insert(class.to_owned(), id.clone());
        if rank {
            // A real client made this service at start: it takes that place
            // among the DataModel's children, not the end.
            world.rank_datamodel_children();
        }
        (id, game_id)
    };
    emit(
        ctx,
        "mutations",
        json!({"kind":"create","node":{
            "id":id,"class_name":class,"name":service_default_name(class),"parent":game_id,
            "properties":{"Archivable":service_default_archivable(class)},"attributes":{},"attributes_known":true,
            "collection_tags":[],"collection_tags_known":true,"destroyed":false,
            "server_owned":false,"property_revisions":{}
        }}),
    );
    if class == "TextChatService" {
        super::text_chat::initialize_local_service(lua, ctx, &id)?;
    }
    if class == "GuiService" {
        // A real client's GuiService holds the ScreenshotHud that games
        // configure (Work at a Pizza Place: GuiService:WaitForChild("ScreenshotHud")).
        create_internal_instance(lua, ctx, "ScreenshotHud", Some(&id))?;
    }
    if class == "CoreGuiConfiguration" {
        for kind in ["CapturesViewConfiguration", "PlayerListConfiguration", "SelfViewConfiguration"] {
            let child = create_internal_instance(lua, ctx, kind, Some(&id))?;
            set_property(lua, ctx, &id, kind, json!({"$ref": instance_id(&child)}))?;
        }
    }
    hierarchy_changed(lua, ctx, &id, None, Some(game_id))?;
    if class == "ControllerService" {
        super::input::ensure_humanoid_controller(lua, ctx, &id)?;
    }
    if class == "Stats" {
        super::services::ensure_stats_items(lua, ctx, &id)?;
    }
    if class == "MemStorageService" {
        // A real client's MemStorageService holds one MemStorageConnection
        // named after its class (read on a real 0.751 client, 23 Dec 2026:
        // MemStorageService.MemStorageConnection).
        create_internal_node(lua, ctx, "MemStorageConnection", Some(&id), serde_json::Map::new())?;
    }
    if class == "NetworkClient" {
        // Real clients parent a ClientReplicator (a NetworkReplicator) under the
        // NetworkClient. Detection walks reach it with
        // NetworkClient:FindFirstChildOfClass("ClientReplicator"); its
        // RobloxScript-gated members stay refused, as on Roblox.
        create_internal_node(lua, ctx, "ClientReplicator", Some(&id), serde_json::Map::new())?;
    }
    instance(lua, ctx, &id)
}

/// Adopt one locally-created node from an Actor VM into the shared root world.
/// The ID must use this Actor's reserved namespace, and the serialized create
/// row must match the node the Actor VM actually created.
pub fn apply_actor_create(
    lua: &Lua,
    root: &WorldRef,
    actor_world: &WorldRef,
    actor_id: &str,
    record: &Json,
) -> mlua::Result<()> {
    apply_actor_create_for_replay(lua, root, actor_world, actor_id, record, false)
}

pub(crate) fn apply_actor_create_for_replay(
    lua: &Lua,
    root: &WorldRef,
    actor_world: &WorldRef,
    actor_id: &str,
    record: &Json,
    retiring: bool,
) -> mlua::Result<()> {
    let id = record
        .get("id")
        .and_then(Json::as_str)
        .ok_or_else(|| mlua::Error::RuntimeError("Actor create row needs an ID".into()))?;
    let mut encoded_id = String::with_capacity(actor_id.len() * 2);
    for byte in actor_id.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(&mut encoded_id, "{byte:02x}");
    }
    let namespace = format!("local:actor:{encoded_id}:");
    if !id.starts_with(&namespace) {
        return Err(mlua::Error::RuntimeError(
            "Actor create ID is outside its local namespace".into(),
        ));
    }
    if !crate::json_bounds::encoded_within(record, 1024 * 1024) {
        return Err(mlua::Error::RuntimeError(
            "Actor create record exceeds the 1 MiB limit".into(),
        ));
    }
    let (source, parent) = {
        let actor = actor_world.borrow();
        let source = actor.nodes.get(id).cloned().ok_or_else(|| {
            mlua::Error::RuntimeError("Actor create row references no local node".into())
        })?;
        if source.server_owned || source.projected.is_some() || (source.destroyed && !retiring) {
            return Err(mlua::Error::RuntimeError(
                "Actor create row cannot adopt a received or destroyed node".into(),
            ));
        }
        let data = record
            .as_object()
            .ok_or_else(|| mlua::Error::RuntimeError("invalid Actor create row".into()))?;
        let class = data
            .get("class_name")
            .and_then(Json::as_str)
            .ok_or_else(|| mlua::Error::RuntimeError("Actor create row needs class_name".into()))?;
        if class != source.class_name {
            return Err(mlua::Error::RuntimeError(
                "Actor create row class does not match its local node".into(),
            ));
        }
        let creatable = constructor_class(class).is_some_and(|desc| constructor_creatable(class, desc));
        if !creatable && !local_service_supported(class) {
            return Err(mlua::Error::RuntimeError(
                "Actor create class is not a supported local constructor or service".into(),
            ));
        }
        let parent = data.get("parent").and_then(ref_id);
        (source, parent)
    };
    let data = record
        .as_object()
        .ok_or_else(|| mlua::Error::RuntimeError("invalid Actor create row".into()))?;
    let name = data
        .get("name")
        .and_then(Json::as_str)
        .ok_or_else(|| mlua::Error::RuntimeError("Actor create row needs name".into()))?;
    let properties = create_row_properties(
        data,
        &source.class_name,
        data.get("properties")
            .and_then(Json::as_object)
            .ok_or_else(|| mlua::Error::RuntimeError("Actor create row needs properties".into()))?,
    );
    let attributes = data
        .get("attributes")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    let attributes_known = data
        .get("attributes_known")
        .and_then(Json::as_bool)
        .unwrap_or(true);
    let collection_tags = data
        .get("collection_tags")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let collection_tags_known = data
        .get("collection_tags_known")
        .and_then(Json::as_bool)
        .unwrap_or(true);
    let collection_tags = validate_tags(&collection_tags, collection_tags_known)
        .map_err(mlua::Error::RuntimeError)?;
    let property_revisions = revisions_from_json(data.get("property_revisions"));
    let scale_state = super::movement::import_scale_baseline(root, id, record)?;
    let curve_state = super::curves::import_state(root, id, record)?;
    if data.get("server_owned").and_then(Json::as_bool) == Some(true)
        || data.get("destroyed").and_then(Json::as_bool) == Some(true)
    {
        return Err(mlua::Error::RuntimeError(
            "Actor create row cannot adopt a server-owned or destroyed node".into(),
        ));
    }
    {
        let mut world = root.borrow_mut();
        if world.nodes.contains_key(id) {
            return Err(mlua::Error::RuntimeError(
                "Actor create ID already exists in the root world".into(),
            ));
        }
        if let Some(parent) = &parent {
            if !world.nodes.is_live(parent) {
                return Err(mlua::Error::RuntimeError(
                    "Actor create parent is unavailable in the root world".into(),
                ));
            }
        }
        if local_service_supported(&source.class_name) {
            let expected_parent = world_globals::preferred_game(&world);
            if parent.as_deref() != expected_parent.as_deref()
                || name != service_default_name(&source.class_name)
                || !attributes.is_empty()
                || !attributes_known
                || !collection_tags.is_empty()
                || !collection_tags_known
                || properties.len() != 1
                || properties.get("Archivable") != Some(&json!(service_default_archivable(&source.class_name)))
            {
                return Err(mlua::Error::RuntimeError(
                    "Actor local service create record does not match its engine defaults".into(),
                ));
            }
            if world
                .services
                .get(&source.class_name)
                .is_some_and(|existing| existing != id)
            {
                return Err(mlua::Error::RuntimeError(
                    "Actor local service already exists in the root world".into(),
                ));
            }
        }
        let material_before = super::material_history::capture(&world, None);
        let mut node = source;
        node.name = name.to_owned();
        node.parent = parent.clone();
        node.properties = properties.clone();
        node.local_overrides.clear();
        node.attributes = attributes.into();
        node.attributes_known = attributes_known;
        node.collection_tags = collection_tags;
        node.collection_tags_known = collection_tags_known;
        node.revisions = property_revisions;
        node.local_revision = 0;
        node.server_owned = false;
        node.destroyed = false;
        node.parent_locked = false;
        node.projected = None;
        compact_node_data(&mut node);
        world.record_order(id);
        world.nodes.insert(id.to_owned(), node.clone());
        world.scale_state = scale_state;
        world.curve_state = curve_state;
        for (key, value) in data.get("properties").and_then(Json::as_object).into_iter().flatten() {
            world.assets.bind(id, key, value);
        }
        if local_service_supported(&node.class_name) {
            world
                .services
                .insert(node.class_name.clone(), id.to_owned());
        }
        let mut mutation = json!({"kind":"create","node":{
            "id":node.id,"class_name":node.class_name,"name":node.name,
            "parent":node.parent.as_ref().map(|id| json!(id)).unwrap_or(Json::Null),
            "properties":node.properties,"attributes":node.attributes,
            "attributes_known":node.attributes_known,"collection_tags":node.collection_tags,
            "collection_tags_known":node.collection_tags_known,
            "property_revisions":revisions_to_json(&node.revisions),"destroyed":false,"server_owned":false
        }});
        mutation["actor_origin"] = json!(actor_id);
        let curve = world.curve_state.record(id);
        if !curve.is_null() {
            mutation["node"]["curve_state"] = curve;
        }
        world
            .effects
            .entry("mutations")
            .or_insert_with(|| Json::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| mlua::Error::RuntimeError("mutation effect list is invalid".into()))?
            .push(mutation);
        let after = super::material_history::capture(&world, None);
        let sequence = world.sequence;
        world
            .material_history
            .record(material_before, after, false, sequence);
    }
    hierarchy_changed(lua, root, id, None, parent)?;
    Ok(())
}

fn is_archivable(ctx: &WorldRef, id: &str) -> mlua::Result<bool> {
    match get_property(ctx, id, "Archivable") {
        Ok(value) => value.as_bool().ok_or_else(|| {
            mlua::Error::RuntimeError(
                "Archivable is unavailable; cannot faithfully clone this instance".into(),
            )
        }),
        Err(_) => {
            let class = ctx
                .borrow()
                .nodes
                .class_name(id)
                .map(interned_or_owned_class)
                .unwrap_or_default();
            // Archivable is true unless something set it false: Roblox's
            // default for every class, including ones scripts can't create.
            Ok(constructor_class(&class)
                .and_then(|c| c.get("properties"))
                .and_then(|props| props.get("Archivable"))
                .and_then(|p| p.get("value"))
                .and_then(Json::as_bool)
                .unwrap_or(true))
        }
    }
}

fn clone_has_reference(value: &Json) -> bool {
    match value {
        Json::Object(object) => object.contains_key("$ref") || object.contains_key("$instance_handle")
            || object.values().any(clone_has_reference),
        Json::Array(items) => items.iter().any(clone_has_reference),
        _ => false,
    }
}

// Local Part templates commonly have dozens of constructor defaults
// and just a handful of changes. Defaults with references would have to
// participate in remapping too, so check the actual catalog once.
fn plain_part_defaults(node: &Node) -> Option<&'static JsonMap<String, Json>> {
    if node.class_name != "Part" || node.server_owned || node.projected.is_some()
        || !node.properties.hidden().is_empty() || node.properties.shared().is_some()
    {
        return None;
    }
    static PLAIN: OnceLock<Option<&'static JsonMap<String, Json>>> = OnceLock::new();
    let defaults = (*PLAIN.get_or_init(|| {
        let catalog = constructor_defaults_map("Part")?;
        (!catalog.values().filter_map(|row| row.get("value")).any(clone_has_reference))
            .then_some(catalog)
    }))?;
    std::ptr::eq(node.properties.defaults()?, defaults).then_some(defaults)
}

/// The values a clone of `source` may share with earlier clones of it: those
/// that are not class defaults and hold no instance reference (references are
/// remapped per clone). The previous clones' map is reused when it holds
/// exactly these values; it is kept only while some clone uses it.
fn clone_shared_values(
    source: &str,
    properties: &JsonMap<String, Json>,
    defaults: Option<&'static JsonMap<String, Json>>,
) -> Option<std::rc::Rc<super::property_map::Shared>> {
    use super::property_map::Shared;
    use std::rc::Rc;
    let default = |key: &str| defaults.and_then(|d| d.get(key)).and_then(|record| record.get("value"));
    let candidate: Vec<(&String, &Json)> = properties
        .iter()
        .filter(|(key, value)| default(key) != Some(*value) && !clone_has_reference(value))
        .collect();
    if candidate.is_empty() {
        return None;
    }
    super::clone_cache::LOCAL.with(|cell| {
        let mut shared = cell.borrow_mut();
        if let Some((_,existing)) = shared.get(source) {
            if matches!(&*existing, Shared::Values(values) if values.len() == candidate.len()
                && candidate.iter().all(|(key, value)| values.matches(key, value) == Some(true)))
            {
                return Some(existing);
            }
        }
        let values = Rc::new(Shared::Values(super::override_map::CloneFields::new(&candidate)));
        shared.insert(source, (), &values);
        Some(values)
    })
}

fn remap_clone_refs(
    value: &mut Json,
    id_map: &HashMap<String, String>,
    depth: usize,
) -> mlua::Result<()> {
    if depth > 128 {
        return Err(mlua::Error::RuntimeError(
            "clone reference nesting limit exceeded".into(),
        ));
    }
    if let Some(object) = value.as_object_mut() {
        if object.len() == 1 {
            for key in ["$ref", "$instance_handle"] {
                if let Some(Json::String(id)) = object.get_mut(key) {
                    if let Some(clone_id) = id_map.get(id.as_str()) {
                        id.clone_from(clone_id);
                    }
                    return Ok(());
                }
            }
        }
        for item in object.values_mut() {
            remap_clone_refs(item, id_map, depth + 1)?;
        }
    } else if let Some(array) = value.as_array_mut() {
        for item in array {
            remap_clone_refs(item, id_map, depth + 1)?;
        }
    }
    Ok(())
}

pub fn clone_instance(lua: &Lua, ctx: &WorldRef, root_id: &str) -> mlua::Result<Value> {
    clone_instance_tree(lua, ctx, root_id, true)
}

/// Clone a subtree; `respect_archivable` false also copies non-Archivable
/// instances (the engine's StarterPlayerScripts -> PlayerScripts copy).
pub fn clone_instance_tree(
    lua: &Lua,
    ctx: &WorldRef,
    root_id: &str,
    respect_archivable: bool,
) -> mlua::Result<Value> {
    if !ctx.borrow().nodes.contains_key(root_id) {
        return Err(mlua::Error::RuntimeError(
            "instance is not in this world".into(),
        ));
    }
    if respect_archivable && !is_archivable(ctx, root_id)? {
        return Ok(Value::Nil);
    }
    let mut selected = Vec::new();
    let mut pending = vec![root_id.to_owned()];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if respect_archivable && id != root_id && !is_archivable(ctx, &id)? {
            continue;
        }
        let kids = children(ctx, &id);
        selected.push(id);
        pending.extend(kids.into_iter().rev());
        if selected.len() > 400_000 {
            return Err(mlua::Error::RuntimeError(
                "clone node limit exceeded".into(),
            ));
        }
    }
    // A wide map can leave both the traversal stack and the set of
    // copied source IDs large. Neither is needed during the clone peak.
    drop(pending);
    drop(seen);
    clone_selected(lua, ctx, root_id, selected)
}

// Only selected instances receive new IDs. References to everything else
// stay external, including children of an Instance.fromExisting source.
fn clone_selected(
    lua: &Lua, ctx: &WorldRef, root_id: &str, selected: Vec<String>,
) -> mlua::Result<Value> {
    let mut id_map = HashMap::with_capacity(selected.len());
    {
        let mut world = ctx.borrow_mut();
        if world.nodes.len().saturating_add(selected.len()) > 501_000 {
            return Err(mlua::Error::RuntimeError(
                "local instance limit exceeded".into(),
            ));
        }
        for source in &selected {
            let id = allocate_local_instance_id(&mut world)?;
            id_map.insert(source.clone(), id);
        }
    }
    let mut clones = Vec::with_capacity(selected.len());
    let mut path_copies = Vec::new();
    let mut path2d_copies = Vec::new();
    for source_id in &selected {
        // A copy of the source, without expanding an untouched received
        // template into a cached full node: templates (StarterGui,
        // StarterPlayerScripts …) are cloned once per spawn and otherwise
        // never read, so they stay compact.
        let mut original = {
            let world = ctx.borrow();
            world
                .nodes
                .with_node(source_id, Node::clone)
                .ok_or_else(|| mlua::Error::RuntimeError("clone source disappeared".into()))?
        };
        let plain = plain_part_defaults(&original);
        let mut properties = if let Some(projected) = &original.projected {
            match projected
                .section("properties")
                .map_err(mlua::Error::RuntimeError)?
            {
                ReadOnlyField::Value(Json::Object(map)) => map,
                _ => JsonMap::new(),
            }
        } else if plain.is_some() {
            original.properties.local_map()
        } else {
            // Received, hidden, shared and special-class defaults still
            // participate in the full clone path.
            original.properties.to_map()
        };
        // What the clone reads below its own values: a received source's
        // values packed (shared by the clones of one record), or the layer a
        // cloned source reads itself, so a clone of a clone shares it.
        let defaults = original.properties.defaults();
        let layer = match &original.projected {
            _ if !super::record_base::enabled() => None,
            Some(projected) => super::record_base::base_for(source_id, projected, &properties, defaults),
            None => original.properties.shared().cloned(),
        };
        // Pre-create receipts live outside the projected record. Copy them
        // above the shared layer, before local overrides and reference remaps.
        // A projected value (even nil or a derived field) still wins.
        if let Some(projected) = &original.projected {
            for (key, _) in original.revisions.iter() {
                let Some(value) = original.properties.local(key) else { continue; };
                if properties.contains_key(key) || projected.has_property(key)
                    || projected.property(key).map_err(mlua::Error::RuntimeError)?.is_some()
                {
                    continue;
                }
                properties.insert(key.clone(), value.clone());
                // Constructor defaults on the clone can otherwise hide a
                // queued wire-only value such as shape or MaterialVariant.
                if let Some(public) = super::world_aliases::canonical_key(&original.class_name, key) {
                    if !properties.contains_key(public) {
                        if let Ok(value) = get_property(ctx, source_id, public) {
                            properties.insert(public.into(), value);
                        }
                    }
                }
            }
        }
        properties.extend(original.local_overrides.snapshots());
        // A copy reads its own floor once it is placed (Roblox, real 0.751).
        properties.remove(super::movement::FROZEN_FLOOR);
        if newer_wire(&original, "Archivable", "archivable") {
            properties.insert("Archivable".into(), get_property(ctx, source_id, "Archivable")?);
        }
        let keys: &[&str] = match original.class_name.as_ref() {
            "WeldConstraint" => {
                // Clones lose revision ordering. Store only the effective
                // endpoint, including a queued reference or explicit nil.
                for (key, wire) in [("Part0","Part0Internal"),("Part1","Part1Internal")] {
                    if let Ok(value) = get_property(ctx, source_id, key) {
                        properties.remove(wire);
                        properties.insert(key.into(),value);
                    }
                }
                &[]
            },
            "BodyForce" => &["Force"],
            "BodyThrust" => &["Force", "Location"],
            "BodyGyro" => &["CFrame", "MaxTorque"],
            "BodyAngularVelocity" => &["AngularVelocity", "MaxTorque"],
            "BodyPosition" => &["Position", "MaxForce"],
            "BodyVelocity" => &["Velocity", "MaxForce"],
            _ => &["CollisionGroup", "Shape", "MaterialVariant", "Color"],
        };
        let numeric = rove_client_core::world::ordered_numeric_aliases(&original.class_name);
        for key in keys.iter().copied().chain(numeric.iter().map(|(_,pair)| pair[0])) {
            if latest_wire_alias(key, &original.class_name)
                .is_some_and(|wire| newer_wire(&original, key, wire))
            {
                properties.insert(key.into(), get_property(ctx, source_id, key)?);
            }
        }
        // Clones have no receipt revisions. Flatten competing membership
        // fields before the snapshot tie-break can resurrect an older value.
        // Keep explicit local IDs, including unregistered IDs on local clones.
        if !original.local_overrides.contains_key("CollisionGroupId")
            && properties.contains_key("CollisionGroupId")
        {
            if original.local_overrides.contains_key("CollisionGroup") {
                properties.remove("CollisionGroupId");
            } else if original.server_owned
                && (properties.contains_key("CollisionGroup") || properties.contains_key("CollisionGroupReplicate"))
            {
                if received_group_id(&ctx.borrow(), source_id).is_some() {
                    properties.remove("CollisionGroup");
                    properties.remove("CollisionGroupReplicate");
                } else {
                    properties.remove("CollisionGroupId");
                }
            }
        }
        // Flattening overrides discards the source pose and dimensions
        // needed to interpret world-space triangle vertices.
        if let Some(geometry) = properties.get_mut("CollisionGeometry") {
            // A clone flattens local overrides into its base properties.
            // Don't let the old contact material reappear after flattening.
            if original.local_overrides.contains_key("Material") && geometry["kind"] == "triangle_mesh" {
                geometry.as_object_mut().unwrap().remove("material");
            }
            if original.local_overrides.contains_key("CFrame")
                || original.local_overrides.contains_key("Size")
            {
                super::geometry::preserve_clone_mesh(ctx, source_id, geometry);
            }
        }
        world_pose_batch::preserve_pivot_mode(&original, &mut properties);
        super::movement::preserve_scale(ctx, source_id, &mut properties);
        super::movement::preserve_attachment_pose(&original, &mut properties);
        super::movement::preserve_joint_pose(&original, &mut properties);
        properties.remove("Name");
        properties.remove("Parent");
        for value in properties.values_mut() {
            remap_clone_refs(value, &id_map, 0)?;
        }
        // The source wrapper is already a private copy. Move its compact
        // metadata directly instead of serializing and rebuilding each map.
        let (mut attributes, collection_tags) = original.data.as_mut()
            .map(|data| (std::mem::take(&mut data.attributes), std::mem::take(&mut data.collection_tags)))
            .unwrap_or_default();
        for (_, value) in attributes.iter_mut() {
            remap_clone_refs(value, &id_map, 1)?;
        }
        let parent = if source_id == root_id {
            None
        } else {
            original
                .parent
                .as_ref()
                .and_then(|parent| id_map.get(parent))
                .cloned()
        };
        if original.class_name == "Path" {
            path_copies.push((source_id.as_str(),id_map[source_id].as_str()));
        } else if original.class_name == "Path2D" {
            path2d_copies.push((source_id.as_str(), id_map[source_id].as_str()));
        } else if original.class_name == "NavigationPathFollower" {
            properties.insert("Status".into(), json!({"$enum":{
                "type":"NavigationPathFollowerStatus", "name":"Ready", "value":0
            }}));
        }
        let clone_id = id_map[source_id].clone();
        // A clone shares its class defaults again instead of keeping the full
        // map built above (identical contents), and reads the values it got
        // from its source from `layer`, or else shares them with the other
        // clones of that source; it owns only the values that differ.
        let properties = match layer {
            None if plain.is_some() => {
                let shared = clone_shared_values(source_id, &properties, defaults);
                super::property_map::PropertyMap::from_clone_delta(properties, plain.unwrap(), shared)
            }
            Some(layer) => super::property_map::PropertyMap::from_full_sharing(properties, defaults, layer),
            None => match clone_shared_values(source_id, &properties, defaults) {
                Some(shared) => super::property_map::PropertyMap::from_full_sharing(properties, defaults, shared),
                None => super::property_map::PropertyMap::from_full(properties, defaults),
            },
        };
        let node = Node {
            id: clone_id,
            class_name: original.class_name,
            name: original.name,
            parent,
            destroyed: false,
            parent_locked: false,
            server_owned: false,
            received_creation_complete: false,
            attributes_known: original.attributes_known,
            collection_tags_known: original.collection_tags_known,
            projected: None,
            data: crate::rust_host::world::NodeData {
                properties,
                local_overrides: Default::default(),
                attributes,
                revisions: Default::default(),
                local_revision: 0,
                collection_tags,
            }
            .pack(),
        };
        clones.push(node);
    }
    let root_clone = id_map[root_id].clone();
    let scale_state = super::movement::clone_scale_state(ctx, &id_map)?;
    let curve_state = super::curves::clone_state(ctx, &id_map)?;
    world_model_scale::check_actor_clone_journal(ctx, &clones, &scale_state, &curve_state)?;
    super::pathfinding::clone_paths(lua,ctx,&path_copies)?;
    super::compat_members::clone_paths(lua, &path2d_copies)?;
    // Journal creation must see the pre-style state. Share each inserted
    // entry until export, so only entries changed during registration
    // need a second Node (via the map's existing copy-on-write path).
    let mut snapshots = Vec::with_capacity(clones.len());
    {
        let mut world = ctx.borrow_mut();
        world.scale_state = scale_state;
        world.curve_state = curve_state;
        if world.assets.active() {
            for (source, target) in &id_map {
                world.assets.copy_bindings(source, target);
            }
        }
        for (source, node) in selected.into_iter().zip(clones) {
            let id = &id_map[&source];
            world.record_order(id);
            world.nodes.insert(id.clone(), node);
            snapshots.push(world.nodes.save_entry(id));
        }
    }
    for (source_id, clone_id) in &id_map {
        let key = match ctx.borrow().nodes.class_name(source_id) {
            Some("NavigationPathFollower") => {
                super::client_0751::clone_navigation_follower(lua, source_id, clone_id, &id_map);
                continue;
            }
            Some("NavigationGenerator") => {
                super::client_0751::clone_navigation_generator(lua, source_id, clone_id, &id_map);
                continue;
            }
            Some("Script" | "LocalScript" | "ModuleScript") => None,
            Some("HapticEffect") => Some("waveform"),
            Some("FeatureMatchingTable") => Some("features"),
            Some("AnimationRigData") => Some("rig"),
            Some("AnimationNodeDefinition") => Some("pins"),
            _ => continue,
        };
        if let Some(key) = key {
            super::engine_methods::clone_authored(lua, source_id, clone_id, key)?;
        } else {
            super::lifecycle::record_clone(lua, source_id, clone_id)?;
        }
    }
    super::styling::record_clone(lua, ctx, &id_map)?;
    ctx.borrow_mut().fingers.copy(&id_map);
    drop(id_map);
    for snapshot in snapshots {
        let node = snapshot.peek_node().expect("inserted local clone has a full node");
        let row = world_model_scale::clone_row(
            node,
            super::movement::export_scale_baseline(ctx, &node.id),
            ctx.borrow().curve_state.record(&node.id),
        );
        emit(ctx, "mutations", row);
    }
    instance(lua, ctx, &root_clone)
}

fn world_identity(ctx: &WorldRef) -> usize {
    std::rc::Rc::as_ptr(ctx) as *const () as usize
}

pub fn destroy_instance(lua: &Lua, ctx: &WorldRef, root_id: &str) -> mlua::Result<()> {
    destroy_with_journal(lua, ctx, root_id, true)
}

pub(super) fn destroy_with_journal(lua: &Lua, ctx: &WorldRef, root_id: &str, journal: bool) -> mlua::Result<()> {
    if !ctx.borrow().nodes.is_live(root_id) {
        return Ok(());
    }
    let neck = journal.then(|| super::humanoid_health::neck_before(lua, ctx, root_id, true)).flatten();
    super::gui::note_page_destroying(lua, ctx, root_id);
    let material_before = super::material_history::capture(&ctx.borrow(), None);
    let mut removes_model = false;
    let mut selected = Vec::new();
    let mut pending = vec![root_id.to_owned()];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if !removes_model {
            removes_model = ctx.borrow().nodes.class_name(&id).is_some_and(|c| class_is_a(c, "Model"));
        }
        pending.extend(children(ctx, &id).into_iter().rev());
        selected.push(id);
        if selected.len() > 400_000 {
            return Err(mlua::Error::RuntimeError(
                "destroy subtree limit exceeded".into(),
            ));
        }
    }
    super::custom_events::destroying(lua, ctx, &seen)?;
    super::gui::layout_memory::before_removal(
        &mut ctx.borrow_mut(),
        selected.iter().map(String::as_str),
    );
    let wiring = super::audio_wiring::before_destroy(lua, ctx, &selected);
    let seats = super::seats::before_destroy(lua, ctx, &selected);
    let actor_internal_revision = journal && uses_actor_namespace(ctx);
    let base_parent = actor_internal_revision.then(|| ctx.borrow().nodes.parent(root_id).flatten());
    let base_revisions = if actor_internal_revision {
        let world = ctx.borrow();
        selected
            .iter()
            .filter_map(|id| {
                world.nodes.contains_key(id).then(|| {
                    (
                        id.clone(),
                        json!(world.nodes.peek(id).map_or(0, |node| node.local_revision)),
                    )
                })
            })
            .collect::<JsonMap<String, Json>>()
    } else {
        JsonMap::new()
    };
    let mut hierarchy_events = super::hierarchy_events::prepare(
        lua,
        ctx,
        &[json!({"kind":"destroy","id":root_id})],
        None,
    )?;
    super::avatar_collision::destroying(lua,ctx,&selected)?;
    super::collection_events::destroying(lua, ctx, root_id)?;
    if removes_model {
        super::player_lifecycle::local_destroy(lua, ctx, &seen)?;
    }
    for id in &selected {
        let old_parent = {
            let world = ctx.borrow();
            if world.nodes.class_name(id) != Some("Player") {
                continue;
            }
            world.nodes.parent(id).flatten()
        };
        super::player_lifecycle::local_parent(lua, ctx, id, old_parent, None)?;
    }
    super::playback::sound_loading::destroying(lua, ctx, &selected)?;
    hierarchy_events.publish(lua, ctx, 0)?;
    // Only script containers own threads ("script:<id>"); a subtree without one has
    // nothing to stop, and looking cost a pass over every live thread per Destroy.
    let script_ids: Vec<String> = {
        let world = ctx.borrow();
        selected
            .iter()
            .filter(|id| matches!(world.nodes.class_name(id), Some("Script" | "LocalScript" | "ModuleScript")))
            .cloned()
            .collect()
    };
    super::lifecycle::destroy_script_instances(lua, &script_ids)?;
    let mut splits = Vec::new();
    let mut sockets = std::collections::HashSet::new();
    let mut received_sockets = std::collections::HashSet::new();
    let mut rigid_graph = None;
    let mut removes_mover = false;
    for id in &selected {
        let w = ctx.borrow();
        removes_mover |= matches!(w.nodes.class_name(id), Some("LinearVelocity" | "BodyVelocity"));
        if matches!(w.nodes.class_name(id), Some("Attachment"|"Bone")) {
            if w.nodes.server_owned(id) == Some(true) {
                received_sockets.insert(id.clone());
            } else {
                sockets.insert(id.clone());
            }
            continue;
        }
        if w.nodes.server_owned(id) != Some(false) { continue; }
        let joint = w.nodes.class_name(id).is_some_and(super::joint_graph::rigid_class);
        // Removing even a stationary support can split a chain whose
        // joints live outside this subtree. Resolve the graph once.
        let endpoint = !joint && w.nodes.class_name(id).is_some_and(|c| class_is_a_pub(c, "BasePart"))
            && w.nodes.static_class_count(super::joint_graph::RIGID_CLASSES) != 0;
        drop(w);
        let motion = if joint {
            super::geometry::SplitMotion::capture(ctx, id, &splits)
        } else if endpoint && rigid_graph.get_or_insert_with(|| {
            use super::joint_graph::{Graph, Scope};
            Graph::build(ctx, Scope::Rigid).ok()
        }).as_ref().is_some_and(|g| g.incident.contains_key(id.as_str())) {
            super::geometry::SplitMotion::from_part(ctx, id, &splits)
        } else {
            None
        };
        if let Some(motion) = motion {
            splits.push(motion);
        }
    }
    if !sockets.is_empty() && ctx.borrow().nodes.class_count(&["RigidConstraint","AnimationConstraint"])>0 {
        use super::joint_graph::{Graph, Scope};
        if let Ok(graph)=Graph::build(ctx,Scope::Rigid) {
            let mut joints=std::collections::HashSet::<String>::new();
            graph.add_socket_targets(ctx,&sockets,&mut joints);
            for joint in joints {
                if let Some(motion)=super::geometry::SplitMotion::capture(ctx,&joint,&splits) {
                    splits.push(motion);
                }
            }
        }
    }
    if !received_sockets.is_empty()
        && ctx.borrow().nodes.static_class_count(&["RigidConstraint", "AnimationConstraint"]) != 0
    {
        let released = socket_report_parts(ctx, &received_sockets);
        let mut w = ctx.borrow_mut();
        let sequence = w.sequence;
        w.assembly_history.release_socket_parts(released, sequence);
        super::joint_graph::note_topology_ids(&mut w, received_sockets.iter().map(String::as_str));
    }
    // Preserve the old ancestry until every descendant's removal event has
    // been queued; detaching the root first loses its ancestors for children.
    for id in &selected {
        cleanup_destroyed_bindings(lua, ctx, id, false);
        ctx.borrow_mut().nodes.destroy_by_script(id);
    }
    if removes_model {
        super::player_lifecycle::local_named(lua, ctx)?;
    }
    super::gc_pacing::note_removed(lua, selected.len());
    super::seats::sync_changed(lua, ctx, seats)?;
    {
        // Only a subtree holding a script or an Actor changes which scripts run (games
        // that create and destroy parts every frame made every runnable cache rescan).
        let mut world = ctx.borrow_mut();
        let runnable = selected.iter().any(|id| {
            world.nodes.class_name(id).is_none_or(|class| matches!(class, "LocalScript" | "Script" | "Actor"))
        });
        if runnable {
            world.actor_runnable_revision = world.actor_runnable_revision.wrapping_add(1);
        }
    }
    {
        let mut w = ctx.borrow_mut();
        let after = super::material_history::capture(&w, None);
        let sequence = w.sequence;
        w.material_history
            .record(material_before, after, false, sequence);
    }
    {
        let mut w = ctx.borrow_mut();
        w.scale_state.remove_destroyed(&seen);
        w.curve_state.remove_destroyed(&seen);
        for id in &selected {
            w.release_instance_storage(id);
        }
    }
    drop(seen);
    if journal {
        let mut mutation = json!({"kind":"destroy","ids":selected});
        if let Some(parent) = base_parent {
            mutation["_base_parent"] = json!(parent);
            mutation["_base_local_revisions"] = Json::Object(base_revisions);
        }
        emit(ctx, "mutations", mutation);
    }
    resolve_instance_handle_waiters(lua, ctx)?;
    super::movement::joint_pose_changed(lua, ctx, root_id, "Parent")?;
    // The old parent is no longer reachable by a character ancestry check.
    if removes_mover || !sockets.is_empty() || !received_sockets.is_empty() {
        super::movement::refresh_movers(lua, ctx)?;
    }
    for motion in splits {
        motion.apply(lua, ctx)?;
    }
    super::humanoid_health::check_neck(lua, ctx, neck)?;
    live_collections::refresh(lua, ctx)?;
    super::audio_wiring::publish(lua, ctx, wiring)?;
    Ok(())
}

#[inline]
fn canonical_hidden_property_str<'a>(class: &str, key: &'a str) -> &'a str {
    match (class, key) {
        ("Fire", "size_xml") => "Size",
        ("Humanoid", "Health_XML") => "Health",
        _ => key,
    }
}

#[inline]
fn needs_scriptability_check(world: &World, class: &str, raw_key: &str, lua: &Lua) -> bool {
    schema_hides_property(world, class, raw_key) || scriptability_overridden(lua)
}

/// `needs_scriptability_check` without the executor overrides: what the
/// session's schema alone says about the name.
fn schema_hides_property(world: &World, class: &str, raw_key: &str) -> bool {
    if matches!(
        raw_key,
        "Tags"
            | "NetworkOwnerV3"
            | "DefinesCapabilities"
            | "size_xml"
            | "Health_XML"
            | "formFactorRaw"
            | "isPlayerScript"
    ) {
        return true;
    }
    if let Some(classes) = world
        .snapshot
        .get("class_property_types")
        .and_then(Json::as_object)
    {
        for ancestor in class_chain(class).iter() {
            if matches!(
                classes
                    .get(ancestor)
                    .and_then(|items| items.get(raw_key))
                    .and_then(Json::as_i64),
                Some(8 | 46 | 47)
            ) {
                return true;
            }
        }
    }
    false
}

fn stub_cannot_have_property_entry(
    world: &World,
    entry: &world_nodes::NodeEntry,
    class: &str,
    raw_key: &str,
    property_key: &str,
) -> bool {
    if entry.is_materialized() {
        return false;
    }
    let Some(projected) = entry.projected() else {
        return false;
    };
    if stub_property_always_answers(world, class, raw_key, property_key) {
        return false;
    }
    matches!(projected.property(raw_key), Ok(None))
        && (raw_key == property_key || matches!(projected.property(property_key), Ok(None)))
}

/// The part of `stub_cannot_have_property_entry` that depends only on the
/// class and the name: true when a stub of the class always has an answer
/// for the property, whatever the server sent.
fn stub_property_always_answers(world: &World, class: &str, raw_key: &str, property_key: &str) -> bool {
    // Client-side defaults (RunContext, locale ids ...) answer properties
    // the server never sends.
    if super::compat_members::client_default(class, property_key).is_some()
        || (property_key == "Enabled" && matches!(class, "Script" | "LocalScript"))
        || super::derived_reads::derives(class, property_key)
        // Computed from a property the stub does hold (or defaults).
        || derived_from_other(class, property_key)
    {
        return true;
    }
    if matches!(
        raw_key,
        "Tags"
            | "NetworkOwnerV3"
            | "DefinesCapabilities"
            | "formFactorRaw"
            | "size_xml"
            | "Health_XML"
            | "isPlayerScript"
    ) || matches!(
        property_key,
        "Tags"
            | "NetworkOwnerV3"
            | "DefinesCapabilities"
            | "formFactorRaw"
            | "size_xml"
            | "Health_XML"
            | "isPlayerScript"
            | "BrickColor"
            | "JobId"
            | "CFrame"
            | "Character"
            | "PivotOffset"
            | "TextureId"
            | "TextureID"
            | "Position"
            | "Orientation"
            | "Rotation"
    )
        || super::world_aliases::wire_key(class, property_key).is_some()
        || super::world_aliases::is_lightweight_asset(property_key)
        || constructor_default(class, raw_key).is_ok()
        || (raw_key != property_key && constructor_default(class, property_key).is_ok())
        || player_constructor_default(class, property_key).is_some()
        || client_omitted_default(class, property_key, true, true).is_some()
        // The server never sends a NotReplicated property (AdGui.Status), so its absence
        // says nothing; the full read path answers the client's default.
        || is_not_replicated(class, property_key)
    {
        return true;
    }
    if let Some(classes) = world
        .snapshot
        .get("class_property_types")
        .and_then(Json::as_object)
    {
        if class_chain(class).iter().any(|ancestor| {
            classes.get(ancestor).is_some_and(|items| {
                items.get(raw_key).is_some() || items.get(property_key).is_some()
            })
        }) {
            return true;
        }
    }
    false
}

#[inline]
// Both first-time and cached Luau reads must reconcile received component
// updates before taking a packed CFrame shortcut. Keep raw storage separate:
// the geometry resolver itself reads that original frame.
fn direct_member_value(
    lua: &Lua,
    world: &World,
    id: &str,
    entry: &world_nodes::NodeEntry,
    key: &str,
) -> Option<mlua::Result<Value>> {
    if matches!(key, "CFrame" | "Orientation" | "Rotation")
        && entry.server_owned() && class_is_a(entry.class_name(), "BasePart")
    {
        let data = entry_local_data(entry);
        let projected = entry.projected();
        if data.is_none() && projected.is_some_and(|p| {
            let raw = p.raw();
            !raw.has_property("Position") && !raw.has_property("Orientation") && !raw.has_property("Rotation")
        }) {
            return try_luau_property_from_stub(lua, world, entry, key);
        }
        let independent = |k| super::movement::independent_part_alias(data, projected, k);
        let has = |k| data.is_some_and(|d| d.properties.contains_key(k) || d.local_overrides.contains_key(k))
            || projected.is_some_and(|p| p.raw().has_property(k));
        if key != "CFrame" {
            // The opposite Euler order can supply this angle even without
            // translation. Never round-trip a newer explicit value.
            let other = if key == "Orientation" { "Rotation" } else { "Orientation" };
            let revision = |k| property_revision_in(world, id, k).unwrap_or(0);
            let newer = independent(other) && revision(other) > revision(key);
            if newer || (!has("CFrame") && !has(key) && has(other)) {
                if let Ok(rotation) = get_property_from_world(world, id, other)
                    .and_then(|value| super::geometry::part_angle_rotation(&value, other))
                {
                    let [x,y,z] = super::movement::part_euler_angles(rotation, key == "Orientation");
                    return Some(Ok(Value::Vector(mlua::Vector::new(x as f32, y as f32, z as f32))));
                }
            }
        } else if independent("Position") || independent("Orientation") || independent("Rotation")
            || (!has("CFrame") && has("Position") && (has("Orientation") || has("Rotation")))
        {
            if let Ok(frame) = super::geometry::current_part_frame(world, id, true) {
                return Some(super::cframe::new_userdata(lua, frame.to_f32()).map(Value::UserData));
            }
        }
    }
    try_luau_property_from_stub(lua, world, entry, key)
}

#[inline]
fn try_luau_property_from_stub(
    lua: &Lua,
    world: &World,
    entry: &world_nodes::NodeEntry,
    key: &str,
) -> Option<mlua::Result<Value>> {
    if !entry.is_stub() || entry.is_parent_detached() {
        return None;
    }
    let projected = entry.projected()?;
    let class_name = projected.class_name();
    // Terrain reads Anchored true whatever the server sends (Brookhaven's
    // server sends false; read true on a real 0.751 client, 23 Dec 2026):
    // the full read answers it.
    if key == "Anchored" && class_name == "Terrain" {
        return None;
    }

    if key == "Position" && class_is_a(class_name, "BasePart") {
        if let Some(pos) = projected.projected_position_vec3() {
            return Some(Ok(Value::Vector(mlua::Vector::new(
                pos[0] as f32,
                pos[1] as f32,
                pos[2] as f32,
            ))));
        }
        return None;
    }
    if key == "Size" {
        if let Some(v) = projected.projected_size_vec3() {
            return Some(Ok(Value::Vector(mlua::Vector::new(
                v[0] as f32,
                v[1] as f32,
                v[2] as f32,
            ))));
        }
        return None;
    }
    if key == "CFrame" && !class_is_a(class_name, "Attachment") {
        if let Some((pos, rot)) = projected.projected_cframe() {
            return Some(
                super::cframe::new_userdata(lua, super::cframe::CFrameValue::new(pos, rot).to_f32())
                    .map(Value::UserData),
            );
        }
        return None;
    }
    if matches!(
        key,
        "Position"
            | "Orientation"
            | "Rotation"
            | "CFrame"
            | "BrickColor"
            | "JobId"
            | "Character"
            | "Value"
            | "AssemblyLinearVelocity"
            | "Velocity"
            | "AssemblyAngularVelocity"
            | "RotVelocity"
    ) || matches!(projected.class_property_type(key), Some(18 | 27 | 51 | 57))
        || enum_property(world, class_name, key)
    {
        return None;
    }
    if let Some(b) = projected.property_bool(key) {
        return Some(Ok(Value::Boolean(b)));
    }
    if let Some(i) = projected.property_i64(key) {
        if super::reflection::is_bool_property(class_name, key) {
            return None;
        }
        return Some(Ok(Value::Integer(i)));
    }
    if let Some(f) = projected.property_f64(key) {
        if f.is_finite() {
            return Some(Ok(Value::Number(f)));
        }
        return None;
    }
    if let Some(v) = projected.property_vec3(key) {
        if v.iter().all(|x| x.is_finite() && x.abs() <= f32::MAX as f64) {
            return Some(Ok(Value::Vector(mlua::Vector::new(
                v[0] as f32,
                v[1] as f32,
                v[2] as f32,
            ))));
        }
        return None;
    }
    if let Some(c) = projected.property_color3(key) {
        if c.iter().all(|x| x.is_finite()) {
            return Some(
                lua.create_userdata(super::numeric::Color3 {
                    r: c[0],
                    g: c[1],
                    b: c[2],
                }.to_f32())
                .map(Value::UserData),
            );
        }
        return None;
    }
    if let Some(v) = projected.property_vec2(key) {
        if v[0].is_finite() && v[1].is_finite() {
            return Some(super::numeric::push_vector2(lua, v[0], v[1]).map(Value::UserData));
        }
        return None;
    }
    // Text that may be an asset address takes the path that types it and reads its pair.
    if super::reflection::address_name(key) {
        return None;
    }
    if let Some(s) = projected.property_cow_str(key) {
        if s.len() <= 16 * 1024 * 1024
            && (!world.lightweight_assets || !super::world_aliases::is_lightweight_asset(key))
        {
            return Some(lua.create_string(s.as_bytes()).map(Value::String));
        }
        return None;
    }
    None
}

// Borrow headers directly. Brent's doubling checkpoints detect malformed
// parent cycles in constant space without a second lookup per level.
struct ParentPath<'a> {
    world: &'a World,
    start: &'a str,
    current: Option<&'a str>,
    checkpoint: &'a str,
    steps: usize,
    cycle: bool,
}

impl<'a> ParentPath<'a> {
    fn new(world: &'a World, start: &'a str) -> Self {
        Self { world, start, current: Some(start), checkpoint: start, steps: 0, cycle: false }
    }

    fn advance(&mut self) {
        self.follow(self.current.and_then(|id| self.world.nodes.entry(id)?.parent_ref()));
    }

    fn follow(&mut self, parent: Option<&'a str>) {
        self.current = parent;
        let Some(id) = parent else { return };
        self.steps += 1;
        if id == self.start || id == self.checkpoint || self.steps > 400_000 {
            self.cycle = true;
            self.current = None;
        } else if self.steps.is_power_of_two() {
            self.checkpoint = id;
        }
    }
}

/// Self followed by parents, stopping at a missing or destroyed record.
/// Joint consumers use the same ancestry budget as attachment transforms.
pub(super) fn live_attachment_path<'a>(world: &'a World, start: &'a str) -> impl Iterator<Item = &'a str> {
    let mut path = ParentPath::new(world, start);
    std::iter::from_fn(move || {
        let id = path.current?;
        let entry = world.nodes.entry(id)?;
        if entry.destroyed() { return None; }
        path.follow(entry.parent_ref());
        Some(id)
    }).take(100_000)
}

pub(super) fn input_context(ctx:&WorldRef, id:&str)->Option<String> {
    find_ancestor_matching(&ctx.borrow(), id, false, |_, entry| {
        if entry.destroyed() { Some(false) }
        else { (entry.class_name()=="InputContext").then_some(true) }
    })
}

fn find_ancestor_matching(
    world: &World,
    start_id: &str,
    include_self: bool,
    pred: impl Fn(&str, &world_nodes::NodeEntry) -> Option<bool>,
) -> Option<String> {
    let mut path = ParentPath::new(world, start_id);
    if !include_self { path.advance(); }
    while let Some(id) = path.current {
        let entry = world.nodes.entry(id)?;
        match pred(id, entry) {
            Some(true) => return Some(id.to_owned()),
            Some(false) => break,
            None => path.follow(entry.parent_ref()),
        }
    }
    None
}

/// The ancestors of `id`, nearest first, as the running script sees them
/// when it still sees received removals undone (`removal_view`): None when it
/// sees no old parents, so the committed walk applies.
fn viewed_ancestors(lua: &Lua, world: &World, id: &str) -> Option<Vec<String>> {
    let old_parents = super::removal_view::viewer(lua)?;
    // Almost always the instance is in place: its committed ancestry ends at
    // a node the view keeps no old parent for (the DataModel), and the
    // committed walk is the viewed one. A run that keeps an old view (one VM
    // preemption cut, a handler queued before later receipts) walks often.
    let mut path = ParentPath::new(world, id);
    let mut top = id;
    while let Some(current) = path.current {
        top = current;
        path.advance();
    }
    if !path.cycle && old_parents.parent(top).is_none() {
        return None;
    }
    let mut chain: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    seen.insert(id.to_owned());
    let mut current = id.to_owned();
    while chain.len() < 400_000 {
        let parent = match world.nodes.parent_str(&current).flatten() {
            Some(parent) => parent.into_owned(),
            None => match old_parents.parent(&current) {
                Some(parent) => parent,
                None => break,
            },
        };
        if !seen.insert(parent.clone()) {
            break;
        }
        chain.push(parent.clone());
        current = parent;
    }
    Some(chain)
}

/// `find_ancestor_matching` (without self) as the running thread sees the
/// hierarchy.
fn find_viewed_ancestor(
    lua: &Lua,
    world: &World,
    start_id: &str,
    pred: impl Fn(&str, &world_nodes::NodeEntry) -> Option<bool>,
) -> Option<String> {
    let Some(chain) = viewed_ancestors(lua, world, start_id) else {
        return find_ancestor_matching(world, start_id, false, pred);
    };
    for id in chain {
        let entry = world.nodes.entry(&id)?;
        match pred(&id, entry) {
            Some(true) => return Some(id),
            Some(false) => break,
            None => {}
        }
    }
    None
}

/// `is_inside` as the running thread sees the hierarchy.
fn is_viewed_inside(lua: &Lua, ctx: &WorldRef, id: &str, ancestor: &str) -> bool {
    if id == ancestor {
        return false;
    }
    let chain = viewed_ancestors(lua, &ctx.borrow(), id);
    match chain {
        Some(chain) => chain.iter().any(|parent| parent == ancestor),
        None => is_inside(ctx, id, ancestor),
    }
}

/// `instance_full_name` as the running thread sees the hierarchy.
fn viewed_full_name(lua: &Lua, world: &World, id: &str) -> mlua::Result<String> {
    let Some(chain) = viewed_ancestors(lua, world, id) else {
        return instance_full_name(world, id);
    };
    let mut names: Vec<String> = Vec::with_capacity(chain.len() + 1);
    for (index, node) in std::iter::once(id).chain(chain.iter().map(String::as_str)).enumerate() {
        let Some(entry) = world.nodes.entry(node) else { break };
        let class_name = entry.class_name();
        if class_name == "DataModel" && index > 0 {
            break;
        }
        names.push(entry.header_name().into_owned());
        if class_name == "DataModel" {
            break;
        }
    }
    names.reverse();
    Ok(names.join("."))
}

struct InstanceHandle {
    /// Shares the received record's ID allocation when there is one.
    id: Arc<str>,
    world: Weak<RefCell<World>>,
}
impl InstanceHandle {
    #[inline]
    fn ctx(&self) -> mlua::Result<WorldRef> {
        self.world
            .upgrade()
            .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))
    }

    fn set_name(&self, lua: &Lua, name: Value) -> mlua::Result<()> {
        let ctx = self.ctx()?;
        // Same conversion as any string property: numbers become their text.
        let name = match assign_declared_type(lua, &ctx, &self.id, "", "Name", "Name", "Primitive", "string", name)?
            .unwrap_or(Value::Nil)
        {
            // Roblox (checked): 200000 bytes or more fail, more than 100
            // are cut to 100.
            Value::String(name) if name.as_bytes().len() >= 200_000 => {
                return Err(mlua::Error::RuntimeError(format!(
                    "Unable to assign property Name. Provided string length ({}) is greater than or equal to max length (200000)",
                    name.as_bytes().len()
                )))
            }
            // Roblox (checked on a server; 0.751 `sub_1014543F8` sets string
            // properties from the C string) keeps the bytes up to the first NUL,
            // and takes bytes that are no UTF-8 (`string.char(200, 255)`) and reads
            // them back unchanged (checked: Name == the assigned bytes). Rove's
            // names are text: such bytes are kept as `name_text_from_bytes` marks.
            Value::String(name) => {
                let bytes = name.as_bytes();
                name_text_from_bytes(&bytes[..bytes.len().min(100)])
            }
            other => {
                return Err(mlua::Error::RuntimeError(format!(
                    "Unable to assign property Name. string expected, got {}",
                    luau_typeof(lua, &other)
                )))
            }
        };
        set_property(lua, &ctx, &self.id, "Name", json!(name))
    }

    fn set_parent(&self, lua: &Lua, parent: Value) -> mlua::Result<()> {
        let ctx = self.ctx()?;
        let parent_id = instance_id(&parent);
        if !parent.is_nil() && luau_typeof(lua, &parent) != "Instance" {
            return Err(mlua::Error::RuntimeError(format!(
                "invalid argument #3 (Instance expected, got {})",
                luau_typeof(lua, &parent)
            )));
        }
        if !parent.is_nil() && !instance_belongs_to(&parent, &ctx) {
            return Err(mlua::Error::RuntimeError(
                "Parent belongs to a different world snapshot".into(),
            ));
        }
        if let Some(ref id) = parent_id {
            if !ctx.borrow().nodes.contains_key(id) {
                return Err(mlua::Error::RuntimeError(
                    "Parent belongs to a different world snapshot".into(),
                ));
            }
        }
        if let Some(message) =
            locked_instance_error(&ctx, &self.id, LockedAction::Parent(parent_id.as_deref()))
        {
            return Err(mlua::Error::RuntimeError(message));
        }
        set_property(
            lua,
            &ctx,
            &self.id,
            "Parent",
            parent_id.map(|id| json!({"$ref":id})).unwrap_or(Json::Null),
        )
    }
}
impl UserData for InstanceHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "Instance");
        for name in ["GetService", "service", "FindService"] {
            fields.add_field_method_get(name, move |lua, this| service_provider_member(lua, this, name));
        }
        fields.add_field_method_get("Name", |lua, this| {
            let ctx = this.ctx()?;
            let world = ctx.borrow();
            match world.nodes.header_name(&this.id) {
                Some(name) => lua.create_string(name_bytes(&name)),
                None => lua.create_string(""),
            }
        });
        fields.add_field_method_get("ClassName", |lua, this| {
            let ctx = this.ctx()?;
            let world = ctx.borrow();
            lua.create_string(world.nodes.class_name(&this.id).unwrap_or_default())
        });
        fields.add_field_method_get("Parent", |lua, this| {
            let ctx = this.ctx()?;
            let world = ctx.borrow();
            match world.nodes.parent_str(&this.id).flatten() {
                Some(parent_id) => instance_with_world(lua, &ctx, &world, parent_id.as_ref()),
                // A run that started before a received removal (its handlers
                // included) still sees the removed subtree whole.
                None => match super::removal_view::parent_of(lua, &this.id) {
                    Some(parent_id) => instance_with_world(lua, &ctx, &world, &parent_id),
                    None => Ok(Value::Nil),
                },
            }
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, this, raw_key: mlua::LuaString| {
            // Which function a method name gives depends only on the class:
            // answer repeat lookups (every `obj:Method()` call) straight away.
            if let Some(found) = fast_member(lua, this, &raw_key) {
                return found;
            }
            // Only error paths need the key as text.
            let key_text_of = || raw_key.to_string_lossy().to_string();
            let result = (|| -> mlua::Result<Value> {
            let raw_key = match raw_key.to_str() {
                Ok(text) => text,
                Err(error) => {
                    let ctx = this.ctx()?;
                    let name = name_text_from_bytes(&raw_key.as_bytes());
                    let child = child_for_index(&ctx.borrow(), &this.id, &name);
                    return match child {
                        Some(id) => instance(lua, &ctx, &id),
                        None => Err(error),
                    };
                }
            };
            let raw_key: &str = raw_key.split_once('\0').map_or(&raw_key, |(prefix, _)| prefix);
            let ctx = this.ctx()?;
            // Deprecated spellings (`:clone()`, `:destroy()`, `:getService()`)
            // resolve exactly like the canonical member, including built-in
            // methods that are found before this metamethod runs.
            // Roblox (checked): `waitForChild` and `getFullName` are fallbacks a
            // child of that name beats (Jailbreak requires its `waitForChild`
            // module as script.Parent.waitForChild); the other legacy spellings
            // win over children.
            if matches!(raw_key, "waitForChild" | "getFullName") {
                let child = child_for_index(&ctx.borrow(), &this.id, raw_key);
                if let Some(id) = child {
                    return instance(lua, &ctx, &id);
                }
            }
            let alias = {
                let world = ctx.borrow();
                let class = world.nodes.class_name(&this.id).unwrap_or("");
                let canonical = canonical_member(class, raw_key);
                (canonical != raw_key && !matches!(canonical, "Workspace" | "Character")).then_some(canonical)
            };
            if let Some(canonical) = alias {
                if let Value::UserData(handle) = instance(lua, &ctx, &this.id)? {
                    // Roblox (checked): `part.clone ~= part.Clone`.
                    return distinct_alias(lua, handle.get::<Value>(canonical)?, raw_key);
                }
            }
            enum IndexStep<'k> {
                Method(MethodCallback, &'static str),
                Workspace(String),
                ClientService(&'k str),
                Signal(&'k str),
                Child(String),
                PropertyJson(Json),
                PropertyErr(mlua::Error),
                DeferredHooks {
                    class: std::borrow::Cow<'static, str>,
                    key: &'k str,
                    getters: Option<HookList<Getter>>,
                    keyed_getters: Option<HookList<KeyedGetterHook>>,
                },
                CheckScriptable {
                    key: &'k str,
                    property_key: &'k str,
                },
            }
            let step = {
                let world = ctx.borrow();
                let entry_opt = world.nodes.entry(&this.id);
                let node_class = entry_opt.map_or("", world_nodes::NodeEntry::class_name);
                let key = canonical_member(node_class, raw_key);
                super::reflection::check_property_read(lua, node_class, key)?;
                if key == "WaitForChild" {
                    drop(world);
                    return Ok(Value::Function(child_wait_function(lua)?));
                }
                if matches!(key, "Name" | "ClassName" | "Parent") {
                    return Ok(Value::Nil);
                }
                let method = if world.method_names.contains(key) {
                    class_chain(node_class)
                        .iter()
                        .find_map(|ancestor| {
                            world
                                .methods
                                .get_key_value(&(ancestor.as_str(), key))
                                .map(|(registered, callback)| (callback.clone(), registered.0))
                        })
                } else {
                    None
                };
                if let Some((method, owner)) = method {
                    IndexStep::Method(method, owner)
                } else if let Some(id) = (node_class == "DataModel" && key == "Workspace")
                    .then(|| {
                        world
                            .services
                            .get("Workspace")
                            .filter(|id| world.nodes.contains_key(id))
                            .cloned()
                    })
                    .flatten()
                {
                    IndexStep::Workspace(id)
                } else if node_class == "DataModel"
                    && ((local_service_supported(key) && !client_lazy_service(key))
                        || (locked_service_hidden(lua, key) && child_for_index(&world, &this.id, key).is_some()))
                {
                    // A service a game script may not see reads as nil with
                    // the engine's warning (see the ClientService arm below);
                    // one the client makes only on GetService is no child
                    // until then, so the read looks for a child.
                    IndexStep::ClientService(key)
                } else if super::reflection::not_scriptable(node_class, key)
                    && !super::instance_helpers::made_scriptable(lua, &ctx, &this.id, key)
                {
                    // Roblox (checked): a property its API marks not scriptable is no
                    // member for a script; the read finds a child of that name or fails.
                    match child_for_index(&world, &this.id, key) {
                        Some(id) => IndexStep::Child(id),
                        None => {
                            let name = instance_full_name(&world, &this.id).unwrap_or_else(|_| node_class.to_owned());
                            IndexStep::PropertyErr(mlua::Error::RuntimeError(format!(
                                "{raw_key} is not a valid member of {node_class} \"{name}\""
                            )))
                        }
                    }
                } else {
                    let getters = world.getters.get(key).cloned();
                    let keyed_getters = world
                        .keyed_getters
                        .get(key)
                        .filter(|list| {
                            list.as_slice().iter().any(|hook| match hook.ancestor {
                                None => true,
                                Some(ancestor) => {
                                    !node_class.is_empty() && class_is_a(node_class, ancestor)
                                }
                            })
                        })
                        .cloned();
                    if getters.is_some() || keyed_getters.is_some() {
                        IndexStep::DeferredHooks {
                            class: interned_or_owned_class(node_class),
                            key,
                            getters,
                            keyed_getters,
                        }
                    } else if (is_signal_name(key)
                        && super::reflection::property(node_class, key).is_none()
                        && !heuristic_signal_shadows_child(&world, node_class, &this.id, key))
                        || received_event_signature_in_world(&world, node_class, key)
                        || api_event(node_class, key)
                    {
                        IndexStep::Signal(key)
                    } else {
                        let property_key = canonical_hidden_property_str(node_class, key);
                        remember_child_member(lua, &world, node_class, raw_key, key, property_key);
                        if let Some(entry) = entry_opt {
                            if stub_cannot_have_property_entry(
                                &world,
                                entry,
                                node_class,
                                raw_key,
                                property_key,
                            ) {
                                match child_for_index(&world, &this.id, key) {
                                    Some(id) => IndexStep::Child(id),
                                    None => IndexStep::PropertyErr(mlua::Error::RuntimeError(
                                        format!(
                                            "property '{property_key}' unavailable in snapshot for {node_class} ({node_class})"
                                        ),
                                    )),
                                }
                            } else if needs_scriptability_check(&world, node_class, raw_key, lua) {
                                IndexStep::CheckScriptable { key, property_key }
                            } else if {
                                // From here the read depends only on the class and the
                                // name: repeat reads take `fast_member`'s short path.
                                remember_plain_member(lua, &world, node_class, raw_key, key, property_key);
                                false
                            } {
                                unreachable!()
                            } else if let Some(direct) =
                                direct_member_value(lua, &world, &this.id, entry, property_key)
                            {
                                return direct;
                            } else {
                                match get_property_from_entry(&world, &this.id, property_key, entry)
                                {
                                    Ok(json) => IndexStep::PropertyJson(super::reflection::declared(
                                        &world,
                                        &this.id,
                                        node_class,
                                        property_key,
                                        json,
                                    )),
                                    Err(error) => {
                                        match child_for_index(&world, &this.id, key)
                                        {
                                            Some(id) => IndexStep::Child(id),
                                            None => IndexStep::PropertyErr(error),
                                        }
                                    }
                                }
                            }
                        } else if needs_scriptability_check(&world, node_class, raw_key, lua) {
                            IndexStep::CheckScriptable { key, property_key }
                        } else {
                            match child_for_index(&world, &this.id, key) {
                                Some(id) => IndexStep::Child(id),
                                None => IndexStep::PropertyErr(mlua::Error::RuntimeError(
                                    "instance is not in this world".into(),
                                )),
                            }
                        }
                    }
                }
            };

            match step {
                IndexStep::Method(method, owner) => {
                    // Roblox hands out one function per member: `a.IsA ==
                    // b.IsA` holds (rawequal) across instances.
                    let cache: mlua::Table = match lua.named_registry_value::<Option<mlua::Table>>("Rove.InstanceMethods")? {
                        Some(t) => t,
                        None => {
                            let t = lua.create_table()?;
                            lua.set_named_registry_value("Rove.InstanceMethods", &t)?;
                            t
                        }
                    };
                    let cache_key = format!("{owner}\0{raw_key}");
                    if let Some(f) = cache.raw_get::<Option<mlua::Function>>(cache_key.as_str())? {
                        remember_instance_method(lua, this, raw_key, &f);
                        return Ok(Value::Function(f));
                    }
                    let ctx2 = ctx.clone();
                    let method_name: String = raw_key.to_owned();
                    // Compute this once when the method is cached. The active
                    // coroutine (and therefore its phase) may change each call.
                    let serial = uses_actor_namespace(&ctx) && class_chain(owner).iter()
                        .find_map(|class| super::enums::parallel_unsafe(class, &method_name))
                        .unwrap_or(false);
                    let f = lua.create_function(move |lua, mut args: MultiValue| {
                        super::reflection::check_method_capability(lua, owner, &method_name)?;
                        if serial {
                            require_serial(lua, &ctx2, &method_name)?;
                        }
                        // Like Roblox, the method runs on whatever instance
                        // is passed as self; anything else is a '.' call.
                        let receiver = args.pop_front().unwrap_or(Value::Nil);
                        // One borrow of the handle: its shared id (no copy) when it
                        // belongs to this world.
                        let handle_id = match &receiver {
                            Value::UserData(data) => data.borrow::<InstanceHandle>().ok().and_then(|handle| {
                                std::ptr::eq(handle.world.as_ptr(), Rc::as_ptr(&ctx2)).then(|| handle.id.clone())
                            }),
                            _ => None,
                        };
                        let id = match handle_id {
                            Some(id)
                                if ctx2
                                    .borrow()
                                    .nodes
                                    .class_name(&id)
                                    .is_some_and(|class| class_is_a(class, owner)) =>
                            {
                                id
                            }
                            _ => {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "Expected ':' not '.' calling member function {method_name}"
                                )))
                            }
                        };
                        #[cfg(test)]
                        note_dispatch(&ctx2, &id, &method_name);
                        // A safe point: Immediate handlers this call fired
                        // run once it has returned, before Lua continues.
                        super::immediate_signals::api_call(lua, || {
                            let result = method(lua, &ctx2, &id, args);
                            compact_node_if_needed(&ctx2, &id);
                            result
                        })
                    })?;
                    // Named like Roblox's own member functions.
                    super::closures::set_cname(lua, &f, raw_key)?;
                    cache.raw_set(cache_key.as_str(), &f)?;
                    remember_instance_method(lua, this, raw_key, &f);
                    Ok(Value::Function(f))
                }
                IndexStep::Workspace(id) | IndexStep::Child(id) => instance(lua, &ctx, &id),
                IndexStep::ClientService(key) if locked_service_hidden(lua, key) => {
                    super::source_helpers::engine_warning_with_stack(
                        lua,
                        &format!("Current thread doesn't have permissions to access child {key} of class DataModel"),
                    )?;
                    Ok(Value::Nil)
                }
                IndexStep::ClientService(key) => ensure_client_service(lua, &ctx, key),
                IndexStep::Signal(key) => super::signals::signal(lua, &ctx, &this.id, key),
                IndexStep::PropertyJson(json) => value_from_json(lua, &ctx, &json),
                IndexStep::PropertyErr(error) => match default_for_unavailable(&ctx, &this.id, raw_key, &error) {
                    Some(json) => {
                        // A default for one name of an asset address yields to its twin.
                        let json = {
                            let world = ctx.borrow();
                            match world.nodes.class_name(&this.id) {
                                Some(class) => super::reflection::declared(&world, &this.id, class, raw_key, json),
                                None => json,
                            }
                        };
                        value_from_json(lua, &ctx, &json)
                    }
                    None => super::reflection::member_fallback(lua, &ctx, &this.id, raw_key, error),
                },
                IndexStep::CheckScriptable { key, property_key } => {
                    super::instance_helpers::ensure_property_scriptable(
                        lua, &ctx, &this.id, raw_key,
                    )?;
                    match get_property(&ctx, &this.id, property_key) {
                        Ok(json) => value_from_json(lua, &ctx, &json),
                        Err(error) => {
                            let child = {
                                let world = ctx.borrow();
                                child_for_index(&world, &this.id, key)
                            };
                            match child {
                                Some(id) => instance(lua, &ctx, &id),
                                None => super::reflection::member_fallback(
                                    lua, &ctx, &this.id, raw_key, error,
                                ),
                            }
                        }
                    }
                }
                IndexStep::DeferredHooks {
                    class,
                    key,
                    getters,
                    keyed_getters,
                } => {
                    // A getter that works a value out from properties the world does
                    // not hold yet answers what a missing property would.
                    let held = |result: mlua::Result<Option<Value>>| match result {
                        Err(error) if unavailable_in_snapshot(&error) => {
                            match super::reflection::unheld_property_value(&ctx, &this.id, key) {
                                Some(json) => value_from_json(lua, &ctx, &json).map(Some),
                                None => Err(error),
                            }
                        }
                        other => other,
                    };
                    if let Some(getters) = getters {
                        for &getter in getters.as_slice() {
                            if let Some(v) = held(getter(lua, &ctx, &this.id))? {
                                return Ok(v);
                            }
                        }
                    }
                    if let Some(keyed_getters) = keyed_getters {
                        for &hook in keyed_getters.as_slice() {
                            if hook.ancestor.is_some_and(|ancestor| {
                                class.is_empty() || !class_is_a(&class, ancestor)
                            }) {
                                continue;
                            }
                            if let Some(v) = held((hook.getter)(lua, &ctx, &this.id, key))? {
                                return Ok(v);
                            }
                        }
                    }
                    if is_signal_name(key)
                        && super::reflection::property(&class, key).is_none()
                        && !heuristic_signal_shadows_child(&ctx.borrow(), &class, &this.id, key)
                    {
                        return super::signals::signal(lua, &ctx, &this.id, key);
                    }
                    let property_key = canonical_hidden_property_str(&class, key);
                    enum PostHook<'a> {
                        Signal(&'a str),
                        Child(String),
                        PropertyJson(Json),
                        PropertyErr(mlua::Error),
                        CheckScriptable,
                    }
                    let post = {
                        let world = ctx.borrow();
                        if received_event_signature_in_world(&world, &class, key) || api_event(&class, key) {
                            PostHook::Signal(key)
                        } else if let Some(entry) = world.nodes.entry(&this.id) {
                            if stub_cannot_have_property_entry(
                                &world,
                                entry,
                                &class,
                                raw_key,
                                property_key,
                            ) {
                                match child_for_index(&world, &this.id, key) {
                                    Some(id) => PostHook::Child(id),
                                    None => PostHook::PropertyErr(mlua::Error::RuntimeError(
                                        format!(
                                            "property '{property_key}' unavailable in snapshot for {class} ({class})"
                                        ),
                                    )),
                                }
                            } else if needs_scriptability_check(&world, &class, raw_key, lua) {
                                PostHook::CheckScriptable
                            } else if let Some(direct) =
                                direct_member_value(lua, &world, &this.id, entry, property_key)
                            {
                                return direct;
                            } else {
                                match get_property_from_entry(&world, &this.id, property_key, entry)
                                {
                                    Ok(json) => PostHook::PropertyJson(super::reflection::declared(
                                        &world,
                                        &this.id,
                                        &class,
                                        property_key,
                                        json,
                                    )),
                                    Err(error) => {
                                        match child_for_index(&world, &this.id, key)
                                        {
                                            Some(id) => PostHook::Child(id),
                                            None => PostHook::PropertyErr(error),
                                        }
                                    }
                                }
                            }
                        } else if needs_scriptability_check(&world, &class, raw_key, lua) {
                            PostHook::CheckScriptable
                        } else {
                            match child_for_index(&world, &this.id, key) {
                                Some(id) => PostHook::Child(id),
                                None => PostHook::PropertyErr(mlua::Error::RuntimeError(
                                    "instance is not in this world".into(),
                                )),
                            }
                        }
                    };
                    match post {
                        PostHook::Signal(key) => super::signals::signal(lua, &ctx, &this.id, key),
                        PostHook::Child(id) => instance(lua, &ctx, &id),
                        PostHook::PropertyJson(json) => value_from_json(lua, &ctx, &json),
                        // Same last resort as the unhooked read path above.
                        PostHook::PropertyErr(error) => match default_for_unavailable(&ctx, &this.id, raw_key, &error) {
                            Some(json) => value_from_json(lua, &ctx, &json),
                            None => super::reflection::member_fallback(lua, &ctx, &this.id, raw_key, error),
                        },
                        PostHook::CheckScriptable => {
                            super::instance_helpers::ensure_property_scriptable(
                                lua, &ctx, &this.id, raw_key,
                            )?;
                            match get_property(&ctx, &this.id, property_key) {
                                Ok(json) => value_from_json(lua, &ctx, &json),
                                Err(error) => {
                                    let child = {
                                        let world = ctx.borrow();
                                        child_for_index(&world, &this.id, key)
                                    };
                                    match child {
                                        Some(id) => instance(lua, &ctx, &id),
                                        None => super::reflection::member_fallback(
                                            lua, &ctx, &this.id, raw_key, error,
                                        ),
                                    }
                                }
                            }
                        }
                    }
                }
            }
                    })();
            let result = result.or_else(|error| lower_case_member_read(lua, this, &key_text_of(), error));
            // obj:Key() on a member that cannot be read (OnInvoke) is still
            // "not a valid member" on Roblox.
            if result.is_err() && indexed_by_namecall_bytes(lua, &raw_key.as_bytes()) {
                let key_text = key_text_of();
                let ctx = this.ctx()?;
                let world = ctx.borrow();
                let class = world.nodes.class_name(&this.id).unwrap_or_default().to_owned();
                let name = instance_full_name(&world, &this.id).unwrap_or_else(|_| class.clone());
                return Err(mlua::Error::RuntimeError(format!(
                    "{key_text} is not a valid member of {class} \"{name}\""
                )));
            }
            let result = match result {
                Err(error) if global_settings_absent_member(this, &error) => Ok(Value::Nil),
                other => other,
            };
            let value = result.map_err(|error| roblox_member_error(this, &key_text_of(), error))?;
            // Roblox (checked): obj:Key() only finds methods. A property,
            // child or event called that way is "Name is not a valid member
            // of DataModel \"Game\"", not "attempt to call a string value".
            if !matches!(value, Value::Function(_)) && indexed_by_namecall_bytes(lua, &raw_key.as_bytes()) {
                let key_text = key_text_of();
                let ctx = this.ctx()?;
                let world = ctx.borrow();
                let class = world.nodes.class_name(&this.id).unwrap_or_default().to_owned();
                let name = instance_full_name(&world, &this.id).unwrap_or_else(|_| class.clone());
                return Err(mlua::Error::RuntimeError(format!(
                    "{key_text} is not a valid member of {class} \"{name}\""
                )));
            }
            Ok(value)
        });
        // Writes mutate the world, not the handle. Keep the borrow shared:
        // Collection callbacks can inspect or update this very instance.
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |lua, this, (raw_key, value): (mlua::LuaString, Value)| super::immediate_signals::api_call(lua, || {
                let raw_key = raw_key.to_str()?;
                let raw_key: &str = &raw_key;
                // As __index: the name ends at its first NUL, with a warning.
                let raw_key: &str = match raw_key.split_once('\0') {
                    Some((head, tail)) => {
                        let class = this.ctx()?.borrow().nodes.class_name(&this.id).unwrap_or_default().to_owned();
                        invalid_string_atom_warning(lua, &class, head, tail.len() + 1)?;
                        head
                    }
                    None => raw_key,
                };
                // A desynchronized Actor may read instances, but must resume
                // in serial context before writing their properties.
                if uses_actor_namespace(&this.ctx()?) && super::scheduler::is_parallel(lua) {
                    return Err(mlua::Error::RuntimeError(format!(
                        "The property {raw_key} is not safe to write in parallel"
                    )));
                }
                match raw_key {
                    "Parent" => return this.set_parent(lua, value),
                    "Name" => return this.set_name(lua, value),
                    _ => {}
                }
                let ctx = this.ctx()?;
                let (class, need_scriptable, setters, keyed_setters, key) = {
                    let world = ctx.borrow();
                    let node_class = world.nodes.class_name(&this.id).unwrap_or_default();
                    let key = canonical_hidden_property_str(
                        node_class,
                        canonical_member(node_class, raw_key),
                    );
                    if key == "ClassName" {
                        return Err(mlua::Error::RuntimeError(format!(
                            "Unable to assign property {raw_key}. Property is read only"
                        )));
                    }
                    if node_class == "Player" {
                        if key == "GameplayPaused"
                            && !super::scheduler::has_capability(lua, "RobloxScript")
                        {
                            return Err(mlua::Error::RuntimeError(
                                "GameplayPaused: lacking capability RobloxScript".into(),
                            ));
                        }
                        if matches!(key, "Name" | "UserId")
                            && !super::scheduler::has_capability(lua, "WritePlayer")
                        {
                            return Err(mlua::Error::RuntimeError(
                                "Player identity: lacking capability WritePlayer".into(),
                            ));
                        }
                    }
                    let need_scriptable =
                        needs_scriptability_check(&world, node_class, raw_key, lua);
                    let setters = world.setters.get(key).cloned();
                    let keyed_setters = world.keyed_setters.get(key).cloned();
                    (
                        interned_or_owned_class(node_class),
                        need_scriptable,
                        setters,
                        keyed_setters,
                        key,
                    )
                };
                // None: the write is ignored, as the real client ignores it.
                let Some(value) =
                    check_roblox_assignment(lua, &ctx, &this.id, &class, raw_key, key, value)?
                else {
                    return Ok(());
                };
                if need_scriptable {
                    super::instance_helpers::ensure_property_scriptable(
                        lua, &ctx, &this.id, raw_key,
                    )?;
                }
                if let Some(enum_type) = local_part_enum_type(&class, key) {
                    let Value::UserData(item) = &value else {
                        return Err(mlua::Error::RuntimeError(format!(
                            "{key} requires Enum.{enum_type} item"
                        )));
                    };
                    if !super::enums::enum_item_matches(item, enum_type)? {
                        return Err(mlua::Error::RuntimeError(format!(
                            "{key} requires Enum.{enum_type} item"
                        )));
                    }
                }
                if let Some(setters) = setters {
                    for &setter in setters.as_slice() {
                        if setter(lua, &ctx, &this.id, value.clone())? {
                            compact_node_if_needed(&ctx, &this.id);
                            return Ok(());
                        }
                    }
                }
                if let Some(keyed_setters) = keyed_setters {
                    for &setter in keyed_setters.as_slice() {
                        if setter(lua, &ctx, &this.id, key, value.clone())? {
                            compact_node_if_needed(&ctx, &this.id);
                            return Ok(());
                        }
                    }
                }
                let json = super::values::to_json(lua, &value)?;
                set_property(lua, &ctx, &this.id, key, json)
            }),
        );
        methods.add_meta_method(MetaMethod::ToString, |lua, this, ()| {
            let ctx = this.ctx()?;
            let world = ctx.borrow();
            match world.nodes.header_name(&this.id) {
                Some(name) => lua.create_string(name_bytes(&name)),
                None => lua.create_string("<destroyed Instance>"),
            }
        });
        methods.add_method("GetChildren", |lua, this, ()| {
            let ctx = this.ctx()?;
            let shared = {
                let w = ctx.borrow();
                w.nodes.shared_children(&this.id, &w.node_order)
            };
            if let Some(ids) = shared {
                return instance_array(lua, &ctx, &ids);
            }
            let ids = children(&ctx, &this.id);
            instance_array(lua, &ctx, &ids)
        });
        methods.add_method("GetDescendants", |lua, this, ()| {
            let ctx = this.ctx()?;
            // Hold shared IDs across Lua allocations without keeping the
            // world borrowed or copying every descendant's string.
            let out = {
                let w = ctx.borrow();
                w.nodes.map_descendants(&this.id, &w.node_order, |_| false, 400_000, Arc::clone)
                    .unwrap_or_else(|| world_descendants(&w, &this.id).into_iter().map(Arc::from).collect())
            };
            if out.len() > 400_000 {
                return Err(mlua::Error::RuntimeError(
                    "descendant limit exceeded".into(),
                ));
            }
            instance_array(lua, &ctx, &out)
        });
        methods.add_method("QueryDescendants", |lua, this, selector: String| {
            let ctx = this.ctx()?;
            world_queries::query(lua, &ctx, &this.id, &selector)
        });
        methods.add_method("GetActor", |lua, this, ()| {
            let ctx = this.ctx()?;
            let found = {
                let world = ctx.borrow();
                find_ancestor_matching(&world, &this.id, true, |_, entry| {
                    if entry.destroyed() {
                        Some(false)
                    } else if class_is_a(entry.class_name(), "Actor") {
                        Some(true)
                    } else {
                        None
                    }
                })
            };
            match found {
                Some(id) => instance(lua, &ctx, &id),
                None => Ok(Value::Nil),
            }
        });
        methods.add_method("IsPropertyModified", |lua, this, raw_key: RString| {
            let raw_key = raw_key.text(lua, 1)?;
            let ctx = this.ctx()?;
            let class = ctx
                .borrow()
                .nodes
                .class_name(&this.id)
                .map(interned_or_owned_class)
                .ok_or_else(|| mlua::Error::RuntimeError("instance is not in this world".into()))?;
            // Roblox (checked): "Invalid argument to IsPropertyModified(): Class Model has
            // no property named `x`".
            if super::reflection::class(&class).is_some()
                && super::reflection::property(&class, &raw_key).is_none()
                && super::reflection::property(&class, canonical_member(&class, &raw_key)).is_none()
            {
                return Err(mlua::Error::RuntimeError(format!(
                    "Invalid argument to IsPropertyModified(): Class {class} has no property named `{raw_key}`"
                )));
            }
            let key = canonical_member(&class, &raw_key);
            let (default, _) = constructor_default(&class, key).map_err(|error| {
                mlua::Error::RuntimeError(format!("IsPropertyModified failed: {error}"))
            })?;
            let Value::UserData(object) = instance(lua, &ctx, &this.id)? else {
                return Err(mlua::Error::RuntimeError(
                    "IsPropertyModified failed: instance is unavailable".into(),
                ));
            };
            let current: Value = object.get(key).map_err(|error| {
                mlua::Error::RuntimeError(format!("IsPropertyModified failed: {error}"))
            })?;
            let expected = value_from_json(lua, &ctx, &default).map_err(|error| {
                mlua::Error::RuntimeError(format!("IsPropertyModified failed: {error}"))
            })?;
            let current = super::values::to_json(lua, &current).map_err(|error| {
                mlua::Error::RuntimeError(format!("IsPropertyModified failed: {error}"))
            })?;
            let expected = super::values::to_json(lua, &expected).map_err(|error| {
                mlua::Error::RuntimeError(format!("IsPropertyModified failed: {error}"))
            })?;
            Ok(!json_property_equal(&current, &expected))
        });
        methods.add_method("ResetPropertyToDefault", |lua, this, raw_key: RString| {
            let raw_key = raw_key.text(lua, 1)?;
            let ctx = this.ctx()?;
            let class = ctx
                .borrow()
                .nodes
                .class_name(&this.id)
                .map(interned_or_owned_class)
                .ok_or_else(|| mlua::Error::RuntimeError("instance is not in this world".into()))?;
            // Roblox (checked): "Invalid argument to ResetPropertyToDefault(): Class Model has
            // no property named `x`".
            if super::reflection::class(&class).is_some()
                && super::reflection::property(&class, &raw_key).is_none()
                && super::reflection::property(&class, canonical_member(&class, &raw_key)).is_none()
            {
                return Err(mlua::Error::RuntimeError(format!(
                    "Invalid argument to ResetPropertyToDefault(): Class {class} has no property named `{raw_key}`"
                )));
            }
            let key = canonical_member(&class, &raw_key);
            // A reset is a write, including when a custom setter handles it
            // before the normal property assignment path.
            super::reflection::check_property_write(lua, &class, key)?;
            let (default, writable) = constructor_default(&class, key).map_err(|error| {
                mlua::Error::RuntimeError(format!("ResetPropertyToDefault failed: {error}"))
            })?;
            if !writable {
                return Err(mlua::Error::RuntimeError(
                    "ResetPropertyToDefault failed: property is read-only".into(),
                ));
            }
            let value = value_from_json(lua, &ctx, &default).map_err(|error| {
                mlua::Error::RuntimeError(format!("ResetPropertyToDefault failed: {error}"))
            })?;
            let setters = ctx.borrow().setters.get(key).cloned();
            if let Some(setters) = setters {
                for &setter in setters.as_slice() {
                    if setter(lua, &ctx, &this.id, value.clone())? {
                        compact_node_if_needed(&ctx, &this.id);
                        return Ok(());
                    }
                }
            }
            let keyed_setters = ctx.borrow().keyed_setters.get(key).cloned();
            if let Some(keyed_setters) = keyed_setters {
                for &setter in keyed_setters.as_slice() {
                    if setter(lua, &ctx, &this.id, key, value.clone())? {
                        compact_node_if_needed(&ctx, &this.id);
                        return Ok(());
                    }
                }
            }
            let value = super::values::to_json(lua, &value).map_err(|error| {
                mlua::Error::RuntimeError(format!("ResetPropertyToDefault failed: {error}"))
            })?;
            set_property(lua, &ctx, &this.id, key, value).map_err(|error| {
                mlua::Error::RuntimeError(format!("ResetPropertyToDefault failed: {error}"))
            })
        });
        methods.add_method(
            "FindFirstChild",
            |lua, this, (name, recursive): (RString, RBool)| {
                let name = name.instance_name(lua, 1)?;
                let recursive = recursive.get(lua)?;
                let ctx = this.ctx()?;
                // Roblox (checked): attributes are no children, so
                // `FindFirstChild("$AttributeX")` finds only a real child of
                // that name, like any other name.
                // The first child of that name, without listing the children
                // (the lookup is remembered until the hierarchy changes).
                if !recursive {
                    let found = {
                        let world = ctx.borrow();
                        world.nodes.child_named(&this.id, &name, &world.node_order)
                    };
                    return match found {
                        Some(found) => instance(lua, &ctx, &found),
                        None => Ok(Value::Nil),
                    };
                }
                let id = ctx.borrow().first_descendant(&this.id, world_nodes::DescendantQuery::Name, &name);
                match id {
                    Some(id) => instance(lua, &ctx, &id),
                    None => Ok(Value::Nil),
                }
            },
        );
        methods.add_method(
            "FindFirstChildOfClass",
            |lua, this, class: RString| {
                // Roblox's FindFirstChildOfClass has one parameter: a second
                // argument is ignored and only children are searched.
                let class = class.text(lua, 1)?;
                let ctx = this.ctx()?;
                let id = ctx.borrow().first_child_of_class(&this.id, &class);
                match id {
                    Some(id) => instance(lua, &ctx, &id),
                    None => Ok(Value::Nil),
                }
            },
        );
        methods.add_method(
            "FindFirstChildWhichIsA",
            |lua, this, (class, recursive): (RString, RBool)| {
                let class = class.text(lua, 1)?;
                let recursive = recursive.get(lua)?;
                let ctx = this.ctx()?;
                let id = {
                    let world = ctx.borrow();
                    if recursive {
                        world.first_descendant(&this.id, world_nodes::DescendantQuery::IsA, &class)
                    } else {
                        world.nodes.first_matching_child(&this.id, &world.node_order,
                            |entry| class_is_a(entry.class_name(), &class))
                    }
                };
                match id {
                    Some(id) => instance(lua, &ctx, &id),
                    None => Ok(Value::Nil),
                }
            },
        );
        // Roblox (checked on a live server): the method exists but is turned
        // off; its argument is still read first ("Argument 1 missing or nil").
        methods.add_method("FindFirstDescendant", |lua, _, name: RString| -> mlua::Result<()> {
            name.text(lua, 1)?;
            Err(mlua::Error::RuntimeError("FindFirstDescendant is not enabled".into()))
        });
        methods.add_method("GetFullName", |lua, this, ()| {
            let ctx = this.ctx()?;
            let world = ctx.borrow();
            let path = viewed_full_name(lua, &world, &this.id)?;
            lua.create_string(name_bytes(&path))
        });
        methods.add_method("IsDescendantOf", |lua, this, args: MultiValue| {
            // Roblox (checked): no argument is "Argument 1 missing or nil",
            // but nil (or a value it reads as null) is no Instance: every
            // instance descends from nil, none is its ancestor.
            let Some(other) = args.into_iter().next() else {
                return Err(mlua::Error::RuntimeError("Argument 1 missing or nil".into()));
            };
            let Some(other) = RObject::from_value(other).get(lua)? else {
                return Ok(true);
            };
            let ctx = this.ctx()?;
            let other_value = Value::UserData(other.clone());
            if !instance_belongs_to(&other_value, &ctx) {
                return Err(mlua::Error::RuntimeError(
                    "argument belongs to a different world snapshot".into(),
                ));
            }
            let parent = other
                .borrow::<InstanceHandle>()
                .map_err(|_| mlua::Error::RuntimeError("expected Instance".into()))?
                .id
                .clone();
            Ok(is_viewed_inside(lua, &ctx, &this.id, &parent))
        });
        methods.add_method("IsAncestorOf", |lua, this, args: MultiValue| {
            // Roblox (checked): no argument is "Argument 1 missing or nil",
            // but nil (or a value it reads as null) is no Instance: every
            // instance descends from nil, none is its ancestor.
            let Some(other) = args.into_iter().next() else {
                return Err(mlua::Error::RuntimeError("Argument 1 missing or nil".into()));
            };
            let Some(other) = RObject::from_value(other).get(lua)? else {
                return Ok(false);
            };
            let ctx = this.ctx()?;
            let other_value = Value::UserData(other.clone());
            if !instance_belongs_to(&other_value, &ctx) {
                return Err(mlua::Error::RuntimeError(
                    "argument belongs to a different world snapshot".into(),
                ));
            }
            let descendant = other
                .borrow::<InstanceHandle>()
                .map_err(|_| mlua::Error::RuntimeError("expected Instance".into()))?
                .id
                .clone();
            Ok(is_viewed_inside(lua, &ctx, &descendant, &this.id))
        });
        methods.add_method("Destroy", |lua, this, ()| super::immediate_signals::api_call(lua, || {
            let ctx = this.ctx()?;
            require_serial(lua, &ctx, "Destroy")?;
            if let Some(message) = locked_instance_error(&ctx, &this.id, LockedAction::Destroy) {
                return Err(mlua::Error::RuntimeError(message));
            }
            destroy_instance(lua, &ctx, &this.id)
        }));
        methods.add_method("ClearAllChildren", |lua, this, ()| super::immediate_signals::api_call(lua, || {
            let ctx = this.ctx()?;
            require_serial(lua, &ctx, "ClearAllChildren")?;
            // Roblox (checked): last child first, stopping at the first one
            // that cannot be destroyed (workspace: "Cannot Destroy() Terrain"
            // after the parts after Terrain are gone; game: a service).
            for child in children(&ctx, &this.id).into_iter().rev() {
                if let Some(message) = locked_instance_error(&ctx, &child, LockedAction::Destroy) {
                    return Err(mlua::Error::RuntimeError(message));
                }
                destroy_instance(lua, &ctx, &child)?;
            }
            Ok(())
        }));
        methods.add_method("Clone", |lua, this, ()| {
            let ctx = this.ctx()?;
            require_serial(lua, &ctx, "Clone")?;
            // Roblox (checked): these two services clone to nil.
            if matches!(ctx.borrow().nodes.class_name(&this.id), Some("RunService" | "LogService")) {
                return Ok(Value::Nil);
            }
            if let Some(message) = locked_instance_error(&ctx, &this.id, LockedAction::Clone) {
                return Err(mlua::Error::RuntimeError(message));
            }
            clone_instance(lua, &ctx, &this.id)
        });
        methods.add_method("Remove", |lua, this, args: MultiValue| super::immediate_signals::api_call(lua, || {
            let ctx = this.ctx()?;
            require_serial(lua, &ctx, "Remove")?;
            // A class's own Remove (Selection:Remove(list)) is that method.
            let own = {
                let world = ctx.borrow();
                let class = world.nodes.class_name(&this.id).unwrap_or_default();
                class_chain(class).iter().filter(|ancestor| ancestor.as_str() != "Instance").find_map(|ancestor| {
                    world.methods.get(&(ancestor.as_str(), "Remove")).cloned()
                })
            };
            if let Some(method) = own {
                return method(lua, &ctx, &this.id, args);
            }
            if let Some(message) = locked_instance_error(&ctx, &this.id, LockedAction::Remove) {
                return Err(mlua::Error::RuntimeError(message));
            }
            set_property(lua, &ctx, &this.id, "Parent", Json::Null)?;
            Ok(MultiValue::new())
        }));
        methods.add_method("IsA", |lua, this, class: RString| {
            class.with_text(lua, 1, |class| -> mlua::Result<bool> { Ok(is_a(&this.ctx()?, &this.id, class)) })?
        });
        methods.add_method("FindFirstAncestor", |lua, this, name: RString| {
            let name = name.instance_name(lua, 1)?;
            let ctx = this.ctx()?;
            let found = {
                let world = ctx.borrow();
                find_viewed_ancestor(lua, &world, &this.id, |_, entry| {
                    entry.name_matches(&name).then_some(true)
                })
            };
            match found {
                Some(id) => instance(lua, &ctx, &id),
                None => Ok(Value::Nil),
            }
        });
        methods.add_method("FindFirstAncestorOfClass", |lua, this, class: RString| {
            let class = class.text(lua, 1)?;
            let ctx = this.ctx()?;
            let found = {
                let world = ctx.borrow();
                find_viewed_ancestor(lua, &world, &this.id, |_, entry| {
                    (entry.class_name() == class).then_some(true)
                })
            };
            match found {
                Some(id) => instance(lua, &ctx, &id),
                None => Ok(Value::Nil),
            }
        });
        methods.add_method("FindFirstAncestorWhichIsA", |lua, this, class: RString| {
            let class = class.text(lua, 1)?;
            let ctx = this.ctx()?;
            let found = {
                let world = ctx.borrow();
                find_viewed_ancestor(lua, &world, &this.id, |_, entry| {
                    class_is_a(entry.class_name(), &class).then_some(true)
                })
            };
            match found {
                Some(id) => instance(lua, &ctx, &id),
                None => Ok(Value::Nil),
            }
        });
        methods.add_method("GetAttribute", |lua, this, name: RString| {
            let name = name.text(lua, 1)?;
            let ctx = this.ctx()?;
            let value = {
                let world = ctx.borrow();
                let entry = world.nodes.entry(&this.id).ok_or_else(|| {
                    mlua::Error::RuntimeError("instance is not in this world".into())
                })?;
                entry.attribute(&name)
            };
            if let Some(value) = value {
                return value_from_json(lua, &ctx, &value);
            }
            // Roblox (checked): a `$Attribute<name>` value object a game made
            // is just a child; GetAttribute never reads it. An instance whose
            // attributes have not arrived has none yet: a real client never
            // fails the read, it answers nil.
            Ok(Value::Nil)
        });
        methods.add_method("GetPropertyChangedSignal", |lua, this, property: RString| {
            let property = property.text(lua, 1)?;
            // Roblox (checked): an unknown property name errors.
            let ctx = this.ctx()?;
            let class = ctx.borrow().nodes.class_name(&this.id).map(str::to_owned);
            if let Some(class) = class.as_deref() {
                if super::reflection::class(class).is_some()
                    && super::reflection::property(class, &property).is_none()
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{property} is not a valid property name."
                    )));
                }
            }
            let property = mover_property(class.as_deref().unwrap_or_default(), &property);
            super::signals::signal(lua, &ctx, &this.id, &format!("property:{property}"))
        });
        methods.add_method(
            "GetAttributeChangedSignal",
            |lua, this, attribute: RString| {
                let attribute = attribute.text(lua, 1)?;
                super::signals::signal(
                    lua,
                    &this.ctx()?,
                    &this.id,
                    &format!("attribute:{attribute}"),
                )
            },
        );
        methods.add_method("GetAttributes", |lua, this, ()| {
            let ctx = this.ctx()?;
            let attributes = {
                let world = ctx.borrow();
                let entry = world.nodes.entry(&this.id).ok_or_else(|| {
                    mlua::Error::RuntimeError("instance is not in this world".into())
                })?;
                // A map still arriving answers what has arrived, as GetAttribute does:
                // a real client never fails the call.
                if let Some(node) = entry.full_node() {
                    node.attributes.clone()
                } else if let Some(data) = entry.overlay_data() {
                    data.attributes.clone()
                } else {
                    entry.projected_attributes()
                }
            };
            let table = lua.create_table_with_capacity(0, attributes.len())?;
            for (key, value) in &attributes {
                table.set(key.as_str(), value_from_json(lua, &ctx, value)?)?;
            }
            Ok(table)
        });
        methods.add_method(
            "SetAttribute",
            |lua, this, (name, value): (RString, Value)| super::immediate_signals::api_call(lua, || {
                require_serial(lua, &this.ctx()?, "SetAttribute")?;
                let name = name.text(lua, 1)?;
                let Some((value, json)) = checked_attribute(lua, &name, value)? else {
                    return Ok(());
                };
                let ctx = this.ctx()?;
                let mut world = ctx.borrow_mut();
                let actor_internal_revision = world.local_namespace.starts_with("local:actor:");
                let node = world.nodes.get_mut(&this.id).ok_or_else(|| {
                    mlua::Error::RuntimeError("instance is not in this world".into())
                })?;
                let base_local_revision = node.local_revision;
                // Update only this key. Unknown snapshots keep an explicit
                // nil tombstone to distinguish a clear from missing data.
                let next = (!matches!(value, Value::Nil)).then_some(&json);
                let old = node.attributes.get(&name);
                crate::engine_attributes::validate_local_write(
                    &name, next, old.is_some(), node.attributes_known, node.attributes.len(),
                ).map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
                let changed = match (old, next) {
                    (Some(old), Some(next)) => !super::property_events::property_equal("Value", old, next),
                    (None, Some(_)) => true,
                    (Some(old), None) => !old.is_null(),
                    (None, None) => !node.attributes_known,
                };
                if next.is_none() && node.attributes_known {
                    if old.is_some() {
                        node.attributes.remove(&name);
                    }
                } else if changed {
                    node.attributes.insert(name.clone(), json.clone());
                }
                if changed {
                    world.local_revision = world.local_revision.wrapping_add(1).max(1);
                    let revision = world.local_revision;
                    if let Some(node) = world.nodes.get_mut(&this.id) {
                        node.local_revision = revision;
                        compact_node_data(node);
                    }
                } else if let Some(node) = world.nodes.get_mut(&this.id) {
                    compact_node_data(node);
                }
                drop(world);
                let mut mutation =
                    json!({"kind":"attribute","id":&*this.id,"name":name,"value":json});
                if actor_internal_revision {
                    mutation["_base_local_revision"] = json!(base_local_revision);
                }
                emit(&ctx, "mutations", mutation);
                if changed {
                    fire_attribute_changed(lua, &ctx, &this.id, &name)?;
                }
                Ok(())
            }),
        );
    }
}

/// Shared by world instances and engine-owned playback objects. None means
/// a no-op clear; a nil value in the returned pair means remove the key.
pub(super) fn checked_attribute(lua: &Lua, name: &str, value: Value) -> mlua::Result<Option<(Value, Json)>> {
    // Roblox (checked): clearing an attribute (nil, or a value
    // read as nil) under a name no attribute can have is a no-op;
    // only the RBX prefix still errors.
    let clears = match &value {
        Value::Nil | Value::Thread(_) => true,
        Value::UserData(_) | Value::LightUserData(_) => {
            matches!(luau_typeof(lua, &value).as_str(), "Enum" | "Enums" | "userdata")
        }
        _ => false,
    };
    if clears
        && !name.starts_with("RBX")
        && (name.is_empty()
            || name.len() > 100
            || name.chars().any(|c| !(c.is_ascii_alphanumeric() || "_./-".contains(c))))
    {
        return Ok(None);
    }
    // Roblox's own messages (checked on a live server).
    if name.is_empty() {
        return Err(mlua::Error::RuntimeError("Attribute name cannot be empty (\"\")".into()));
    }
    if name.len() > 100 {
        return Err(mlua::Error::RuntimeError(format!(
            "Attribute name exceeds 100 character limit (\"{name}\")"
        )));
    }
    if let Some(bad) = name.chars().find(|c| !(c.is_ascii_alphanumeric() || "_./-".contains(*c))) {
        return Err(mlua::Error::RuntimeError(format!(
            "Attribute name contains illegal character '{bad}' (\"{name}\")"
        )));
    }
    if name.starts_with("RBX") {
        return Err(mlua::Error::RuntimeError(format!(
            "Attempt to assign attribute {name}. CoreScript permission required"
        )));
    }
    // Roblox (checked on a server, every datatype): these types
    // are stored; a thread, the Enum/Enums objects and a newproxy
    // clear the attribute like nil; anything else is "<T> is not a
    // supported attribute type".
    let mut value = value;
    let unsupported = match &value {
        Value::Table(_) => Some(super::arg_cast::cast_source_name(lua, &value)),
        Value::Function(_) => Some("Function".to_owned()),
        Value::Buffer(_) => Some("buffer".to_owned()),
        Value::Thread(_) => {
            value = Value::Nil;
            None
        }
        Value::UserData(_) | Value::LightUserData(_) => match luau_typeof(lua, &value).as_str() {
            "Instance" | "Vector3" | "Vector2" | "CFrame" | "Color3" | "BrickColor" | "UDim"
            | "UDim2" | "Rect" | "NumberRange" | "NumberSequence" | "ColorSequence" | "Font"
            | "EnumItem" | "TweenInfo" => None,
            "Enum" | "Enums" | "userdata" => {
                value = Value::Nil;
                None
            }
            "RBXScriptSignal" => Some("EventInstance".to_owned()),
            "RBXScriptConnection" => Some("Connection".to_owned()),
            other => Some(other.to_owned()),
        },
        _ => None,
    };
    if let Some(kind) = unsupported {
        return Err(mlua::Error::RuntimeError(format!(
            "{kind} is not a supported attribute type"
        )));
    }
    let mut json = super::values::to_json(lua, &value)?;
    if let Some(id) = instance_id(&value) {
        json = json!({"$instance_handle":id});
    }
    Ok(Some((value, json)))
}

/// A per-thread memo of an answer that depends on nothing but a (class,
/// member) name pair: the API dump and Rove's static tables.
type PairMemo<T> = RefCell<hashbrown::HashTable<(Box<str>, Box<str>, T)>>;

/// `compute()` for `class.key`, remembered in `memo` (see `PairMemo`).
/// Property reads ask several such questions per read, each a search of a
/// sorted table (once per ancestor for some).
fn remembered_for_pair<T: Clone>(
    memo: &'static std::thread::LocalKey<PairMemo<T>>,
    class: &str,
    key: &str,
    compute: impl FnOnce() -> T,
) -> T {
    const MAX_KNOWN: usize = 1 << 14;
    const MAX_NAME_BYTES: usize = 128;
    if class.len() > MAX_NAME_BYTES || key.len() > MAX_NAME_BYTES {
        return compute();
    }
    let hashes = foldhash::fast::FixedState::default();
    let hash = std::hash::BuildHasher::hash_one(&hashes, (class, key));
    let known = memo.with(|known| {
        known.borrow().find(hash, |(c, k, _)| &**c == class && &**k == key).map(|(_, _, found)| found.clone())
    });
    if let Some(found) = known {
        return found;
    }
    let found = compute();
    memo.with(|known| {
        let mut known = known.borrow_mut();
        if known.len() >= MAX_KNOWN {
            known.clear();
        }
        known.insert_unique(hash, (class.into(), key.into(), found.clone()), |(c, k, _)| {
            std::hash::BuildHasher::hash_one(&hashes, (&**c, &**k))
        });
    });
    found
}

/// The enum the API dump gives `class.key` on the class or an ancestor
/// (`property_enum_ref` down `class_chain`). Every read of a whole-number
/// property asks.
pub(super) fn chain_property_enum_ref(class: &str, key: &str) -> Option<&'static str> {
    thread_local! {
        static KNOWN: PairMemo<Option<&'static str>> = RefCell::new(hashbrown::HashTable::new());
    }
    remembered_for_pair(&KNOWN, class, key, || {
        class_chain(class).iter().find_map(|current| super::enums::property_enum_ref(current, key))
    })
}

/// True when the class declares this property as an Enum in the schema.
#[inline]
fn enum_property(world: &World, class: &str, key: &str) -> bool {
    // The server's schema can omit properties (Humanoid.RigType,
    // UIListLayout.SortOrder ...); the API dump still knows their enum type.
    if chain_property_enum_ref(class, key).is_some() {
        return true;
    }
    let Some(types) = world
        .snapshot
        .get("class_property_types")
        .and_then(Json::as_object)
    else {
        return super::reflection::is_enum_property(class, key);
    };
    super::reflection::is_enum_property(class, key) || class_chain(class).iter().any(|current| {
        types
            .get(current)
            .and_then(|fields| fields.get(key))
            .and_then(Json::as_u64)
            == Some(18)
    })
}

/// Resolve an enum item by the schema's enum name for `class.key`.
pub(super) fn enum_item_for(class: &str, key: &str, value: i64) -> Option<Json> {
    let enum_name = chain_property_enum_ref(class, key);
    let Some(enum_name) = enum_name else {
        let coerced = super::reflection::coerce_number(class, key, json!(value));
        return coerced.get("$enum").is_some().then_some(coerced);
    };
    let name = super::enums::catalog_name(enum_name, value)?;
    Some(json!({"$enum":{"type":enum_name,"name":name,"value":value}}))
}

// Every event a game script may use, from Roblox's API dump.
include!("api_events.rs");

/// The child `instance[key]` names, unless Roblox's API gives the instance a property of
/// that name: members are found before children.
fn child_for_index(world: &World, id: &str, key: &str) -> Option<String> {
    let child = world.nodes.child_named(id, key, &world.node_order)?;
    let shadowed = world
        .nodes
        .class_name(id)
        .is_some_and(|class| super::reflection::shadows_child(class, key));
    (!shadowed).then_some(child)
}

/// True when `key` is an event of `class` or one of its ancestors. Rove may
/// not raise all of these yet, but `instance.Event:Connect(...)` must not
/// fail the way it does for a name that isn't an event at all.
fn api_event(class: &str, key: &str) -> bool {
    let start = API_EVENTS.partition_point(|(event, _)| *event < key);
    API_EVENTS[start..]
        .iter()
        .take_while(|(event, _)| *event == key)
        .any(|(_, declaring)| class == *declaring || class_is_a(class, declaring))
}

/// Whether a signal name the class does not declare (a Folder's "RenderStepped") would
/// hide a child of that name: Roblox finds the child (Pet Simulator 99 keeps a ModuleScript
/// named RenderStepped and requires it).
fn heuristic_signal_shadows_child(world: &World, class: &str, id: &str, key: &str) -> bool {
    key != "Changed"
        && !api_event(class, key)
        && !received_event_signature_in_world(world, class, key)
        && child_for_index(world, id, key).is_some()
}

fn is_signal_name(key: &str) -> bool {
    matches!(
        key,
        "Changed"
            | "AttributeChanged"
            | "Loaded"
            | "ChildAdded"
            | "ChildRemoved"
            | "DescendantAdded"
            | "DescendantRemoving"
            | "AncestryChanged"
            | "Destroying"
            | "Touched"
            | "TouchStarted"
            | "TouchMoved"
            | "TouchEnded"
            | "TouchLongPress"
            | "TouchTap"
            | "TouchPan"
            | "ComputerCameraMovementModeRegistered"
            | "ComputerMovementModeRegistered"
            | "TouchCameraMovementModeRegistered"
            | "TouchMovementModeRegistered"
            | "RecordingCompleted"
            | "PlaybackCompleted"
            | "Heartbeat"
            | "Stepped"
            | "RenderStepped"
            | "PreRender"
            | "PreAnimation"
            | "PreSimulation"
            | "PostSimulation"
            | "CharacterAdded"
            | "CharacterRemoving"
            | "CharacterAppearanceLoaded"
            | "PlayerAdded"
            | "PlayerRemoving"
            | "InputBegan"
            | "InputChanged"
            | "InputEnded"
            | "MouseButton1Click"
            | "MouseButton1Down"
            | "MouseButton1Up"
            | "MouseEnter"
            | "MouseLeave"
            | "Activated"
            | "Focused"
            | "FocusLost"
            | "TextChanged"
            | "OnClientEvent"
            | "OnServerEvent"
            | "LastInputTypeChanged"
            | "WindowFocused"
            | "WindowFocusReleased"
            | "TextBoxFocused"
            | "TextBoxFocusReleased"
            | "Button1Down"
            | "Button1Up"
            | "Button2Down"
            | "Button2Up"
            | "Move"
            | "WheelForward"
            | "WheelBackward"
    )
}

#[inline]
fn received_event_signature_in_world(world: &World, class: &str, event: &str) -> bool {
    if !world.snapshot.contains_key("class_event_signatures") {
        return false;
    }
    class_chain(class)
        .iter()
        .any(|ancestor| world.snapshot.has_event_signature(ancestor, event))
}

fn refresh_globals(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    world_globals::refresh(lua, ctx, None, true).map(|_| ())
}

// FastForward is not a public gameplay API. Keep its existing argument
// handling separate from the supported preview commands.
fn emitter_fast_forward(_: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    super::visual_effects::number(&args, "FastForward", 0.)?;
    Ok(MultiValue::new())
}

// ---------- Humanoid: accessories and body parts ----------

/// The instance GetLimb or GetBodyPartR15 reads, by name: any Instance with
/// the Humanoid's own parent, a Folder named Head too. Anything else, a part
/// nested deeper in the character included, is refused with `refusal`; two
/// instances without a parent (destroyed ones included) share one (real
/// 0.751 client, 24 Dec 2026).
fn body_part_arg(ctx: &WorldRef, humanoid: &str, method: &str, refusal: &str, args: MultiValue) -> mlua::Result<String> {
    let value = args.into_iter().next().unwrap_or(Value::Nil);
    // Roblox (checked): "GetLimb must be passed a non-nil part."
    let id = instance_id(&value).ok_or_else(|| {
        mlua::Error::RuntimeError(format!("{method} must be passed a non-nil part."))
    })?;
    let siblings = {
        let world = ctx.borrow();
        world.nodes.live_parent(&id) == world.nodes.live_parent(humanoid)
    };
    if !siblings {
        return Err(mlua::Error::RuntimeError(refusal.into()));
    }
    Ok(id)
}

pub(super) fn is_inside(ctx: &WorldRef, id: &str, ancestor: &str) -> bool {
    if id == ancestor { return false; }
    let world = ctx.borrow();
    let mut path = ParentPath::new(&world, id);
    path.advance();
    while let Some(parent) = path.current {
        if parent == ancestor { return true; }
        path.advance();
    }
    false
}

fn enum_value(lua: &Lua, ctx: &WorldRef, kind: &str, value: u32) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![value_from_json(lua, ctx, &json!({"$enum": {"type": kind, "value": value}}))?]))
}



/// Enum.Limb for an R6 or R15 body part of this character; Unknown otherwise.
fn humanoid_get_limb(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let part = body_part_arg(ctx, id, "GetLimb", "Part is not a child of Humanoid", args)?;
    let name = ctx.borrow().nodes.header_name(&part).map(|n| n.into_owned()).unwrap_or_default();
    let limb = match name.as_str() {
        "Head" => 0,
        "Torso" | "UpperTorso" | "LowerTorso" => 1,
        "Left Arm" | "LeftUpperArm" | "LeftLowerArm" | "LeftHand" => 2,
        "Right Arm" | "RightUpperArm" | "RightLowerArm" | "RightHand" => 3,
        "Left Leg" | "LeftUpperLeg" | "LeftLowerLeg" | "LeftFoot" => 4,
        "Right Leg" | "RightUpperLeg" | "RightLowerLeg" | "RightFoot" => 5,
        _ => 6,
    };
    enum_value(lua, ctx, "Limb", limb)
}

/// In Enum.BodyPartR15 order. RootPart has a different Instance name.
pub(super) const R15_PARTS: [&str; 16] = [
    "Head", "UpperTorso", "LowerTorso", "LeftFoot", "LeftLowerLeg", "LeftUpperLeg",
    "RightFoot", "RightLowerLeg", "RightUpperLeg", "LeftHand", "LeftLowerArm", "LeftUpperArm",
    "RightHand", "RightLowerArm", "RightUpperArm", "HumanoidRootPart",
];

/// Enum.BodyPartR15 for an R15 body part of this character; Unknown otherwise.
fn humanoid_get_body_part_r15(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let part = body_part_arg(ctx, id, "GetBodyPartR15", "Part does not have the same parent as Humanoid", args)?;
    let name = ctx.borrow().nodes.header_name(&part).map(|n| n.into_owned()).unwrap_or_default();
    let value = R15_PARTS.iter().position(|&n| n == name).map_or(17, |i| i as u32);
    enum_value(lua, ctx, "BodyPartR15", value)
}

// ---------- headless answers for UI-only and device-only methods ----------

fn arg_instance(args: &[Value], index: usize, method: &str) -> mlua::Result<String> {
    args.get(index).and_then(instance_id).ok_or_else(|| {
        let _ = method;
        mlua::Error::RuntimeError(format!("Argument {} missing or nil", index + 1))
    })
}

fn arg_number(args: &[Value], index: usize, method: &str) -> mlua::Result<f64> {
    match args.get(index) {
        Some(Value::Integer(n)) => Ok(*n as f64),
        Some(Value::Number(n)) => Ok(*n),
        Some(other) => Err(mlua::Error::RuntimeError(format!(
            "invalid argument #{} to '{method}' (number expected, got {})",
            index + 1,
            other.type_name()
        ))),
        None => Err(mlua::Error::RuntimeError(format!("Argument {} missing or nil", index + 1))),
    }
}


fn mps_prompt_subscription(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    // Subscription ids are strings ("EXP-..."); the Finished event passes it back.
    let list: Vec<Value> = args.into_iter().collect();
    let player = arg_instance(&list, 0, "PromptSubscriptionPurchase")?;
    let subscription = list.get(1).cloned().unwrap_or(Value::Nil);
    super::signals::fire(
        lua,
        ctx,
        id,
        "PromptSubscriptionPurchaseFinished",
        MultiValue::from_vec(vec![instance(lua, ctx, &player)?, subscription, Value::Boolean(false)]),
    )?;
    Ok(MultiValue::new())
}


#[derive(Default)]
struct CameraRolls(HashMap<(usize, String), f64>);

fn camera_get_roll(lua: &Lua, ctx: &WorldRef, id: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    let roll = lua
        .app_data_ref::<CameraRolls>()
        .and_then(|r| r.0.get(&(world_identity(ctx), id.to_owned())).copied())
        .unwrap_or(0.0);
    Ok(MultiValue::from_vec(vec![Value::Number(roll)]))
}
fn camera_set_roll(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let args: Vec<Value> = args.into_iter().collect();
    let roll = arg_number(&args, 0, "SetRoll")?;
    if lua.app_data_ref::<CameraRolls>().is_none() {
        lua.set_app_data(CameraRolls::default());
    }
    if let Some(mut rolls) = lua.app_data_mut::<CameraRolls>() {
        rolls.0.insert((world_identity(ctx), id.to_owned()), roll);
    }
    Ok(MultiValue::new())
}

fn empty_list(lua: &Lua, _: &WorldRef, _: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![Value::Table(lua.create_table()?)]))
}
fn always_false(_: &Lua, _: &WorldRef, _: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![Value::Boolean(false)]))
}
fn empty_string(lua: &Lua, _: &WorldRef, _: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![Value::String(lua.create_string("")?)]))
}

/// The character a key types on a US keyboard: letters and digits.
fn uis_string_for_keycode(lua: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let key = args.into_iter().next().unwrap_or(Value::Nil);
    let name: String = lua
        .load("local k = ... return typeof(k) == 'EnumItem' and k.EnumType == Enum.KeyCode and k.Name or ''").set_name("=[C]")
        .call(key)?;
    const DIGITS: [&str; 10] = ["Zero", "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine"];
    let text = if name.len() == 1 && name.chars().all(|c| c.is_ascii_uppercase()) {
        name
    } else if let Some(digit) = DIGITS.iter().position(|d| *d == name) {
        digit.to_string()
    } else {
        String::new()
    };
    Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(&text)?)]))
}

/// `UserInputService:GetImageForKeyCode`: with no gamepad connected a real
/// 0.751 client answers with the default controller's art, e.g.
/// "rbxasset://textures/ui/Controls/DefaultController/ButtonA@2x.png" for
/// ButtonA (read on a real 0.751 client, 23 Dec 2026). Only ButtonA was read
/// live; the 0.751 client's content/textures/ui/Controls/DefaultController
/// ships <KeyCode name>@2x.png for every button below (L3/R3, Select/Start
/// and both thumbsticks included), so those follow the same naming. Keys
/// with no controller art (keyboard keys) read "".
fn uis_image_for_keycode(lua: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let key = args.into_iter().next().unwrap_or(Value::Nil);
    let name: String = lua
        .load("local k = ... return typeof(k) == 'EnumItem' and k.EnumType == Enum.KeyCode and k.Name or ''").set_name("=[C]")
        .call(key)?;
    const ART: &[&str] = &[
        "ButtonA", "ButtonB", "ButtonX", "ButtonY", "ButtonL1", "ButtonL2", "ButtonL3", "ButtonR1",
        "ButtonR2", "ButtonR3", "ButtonSelect", "ButtonStart", "DPadUp", "DPadDown", "DPadLeft",
        "DPadRight", "Thumbstick1", "Thumbstick2",
    ];
    let text = if ART.contains(&name.as_str()) {
        format!("rbxasset://textures/ui/Controls/DefaultController/{name}@2x.png")
    } else {
        String::new()
    };
    Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(&text)?)]))
}

/// Server-only methods, with the exact error the Roblox client raises when a
/// LocalScript calls them (strings from RobloxPlayer 0.747). Scripts that
/// pcall these and read the message see what they would on Roblox.
const SERVER_ONLY_METHODS: &[(&str, &[&str], &str)] = &[
    ("DataStoreService", &["SetRateLimitForRequestType"], "DataStore can't be accessed from client"),
    ("MemoryStoreService", &["GetDistributedCounter"], "MemoryStoreService must be called from a Server."),
    ("HttpService", &["GetSecret", "CreateWebStreamClient"], "Http requests can only be executed by game server"),
    ("BadgeService", &["AwardBadge", "AwardBadgeAsync"], "Badges can only be awarded by the server."),
    ("Player", &["IsVerified", "LoadCharacterWithAvatarRulesAsync", "LoadCharacterWithHumanoidDescriptionAsync"], "This player operation requires the backend server."),
    ("TextChannel", &["AddUserAsync", "SetDirectChatRequester"], "TextChannel: This method can only be called from the server."),
    ("TextService", &["FilterAndTranslateStringAsync", "FilterStringAsync"], "TextService: This method can only be called from the server."),
    ("TextChatService", &["GetChatGroupsAsync"], "TextChatService: This method can only be called from the server."),
    ("VoiceChatService", &["GetChatGroupsAsync"], "VoiceChatService: This method can only be called from the server."),
    ("PolicyService", &["CanViewBrandProjectAsync"], "PolicyService: This method can only be called from the server."),
    ("UserService", &["GetUserFromGlobalUserIdAsync"], "UserService: This method can only be called from the server."),
    ("MarketplaceService", &["PromptRobuxTransferAsync"], "MarketplaceService: This method can only be called from the server."),
    ("AssetService", &["PromptCreatePlatformContentAsync", "PromptImportAnimationClipFromVideoAsync", "CreatePlaceAsync", "CreatePlaceInPlayerInventoryAsync", "SavePlaceAsync"], "AssetService: This method can only be called from the server."),
    ("AdService", &["ShowRewardedVideoAdAsync"], "AdService: This method can only be called from the server."),
    ("BasePart", &["IntersectAsync", "SubtractAsync", "UnionAsync"], "CSG API can only be called from the Server."),
    ("Model", &["AddPersistentPlayer", "GetPersistentPlayers", "RemovePersistentPlayer"],
        "PersistentPerPlayer API can only be called from the Server."),
    ("Players", &["BanAsync"], "BanAsync() can only be called on the server"),
    ("Players", &["UnbanAsync"], "UnbanAsync() can only be called on the server"),
    ("Players", &["GetBanHistoryAsync"], "GetBanHistoryAsync() can only be called on the server"),
    ("Player", &["LoadCharacter", "LoadCharacterAsync"], "LoadCharacter can only be called by the backend server"),
    ("HttpService", &["GetAsync", "PostAsync", "RequestAsync"], "Http requests can only be executed by game server"),
    ("MarketplaceService", &["BindReceiptHandler"], "BindReceiptHandler can only be called from the server"),
    ("MarketplaceService", &["GetUsersPriceLevelsAsync"], "MarketplaceService:GetUsersPriceLevelsAsync() can only be called on the server"),
    ("MarketplaceService", &["GetUserSubscriptionDetailsAsync"], "MarketplaceService:GetUserSubscriptionDetailsAsync() can only be called on the server"),
    ("MarketplaceService", &["GetUserSubscriptionPaymentHistoryAsync"], "MarketplaceService:GetUserSubscriptionPaymentHistoryAsync() can only be called on the server"),
    ("RemoteEvent", &["FireAllClients"], "FireAllClients can only be called from the server"),
    ("UnreliableRemoteEvent", &["FireAllClients"], "FireAllClients can only be called from the server"),
    ("UnreliableRemoteEvent", &["FireClient"], "FireClient can only be called from the server"),
    ("RemoteFunction", &["InvokeClient"], "InvokeClient can only be called from the server"),
    ("DataStoreService", &["GetDataStore", "GetGlobalDataStore", "GetOrderedDataStore", "GetRequestBudgetForRequestType", "ListDataStoresAsync"],
        "DataStore can't be accessed from client"),
    ("MessagingService", &["PublishAsync", "SubscribeAsync"], "MessagingService can only be executed by game server"),
    ("MemoryStoreService", &["GetHashMap", "GetQueue", "GetSortedMap", "GetSortedMapAsync"], "MemoryStoreService must be called from a Server."),
    ("TeleportService", &["ReserveServer", "ReserveServerAsync"], "TeleportService:ReserveServer can only be called by the server."),
    ("TeleportService", &["GetPlayerPlaceInstanceAsync"], "TeleportService::GetPlayerPlaceInstanceAsync can only be called from the server."),
    ("TeleportService", &["TeleportToPrivateServer"], "TeleportToPrivateServer can only be called from the server"),
    ("AnalyticsService", &["GetPlayerSegmentsAsync"], "AnalyticsService:GetPlayerSegmentsAsync can only be called on the server"),
    ("DataModel", &["BindToClose"], "BindToClose can only be called on the server."),
];

/// Register `method` unless Rove already has a real implementation.
fn register_method_if_missing(ctx: &WorldRef, class: &'static str, name: &'static str, method: impl Fn(&Lua, &WorldRef, &str, MultiValue) -> mlua::Result<MultiValue> + 'static) {
    if ctx.borrow().methods.get(&(class, name)).is_some() {
        return;
    }
    register_method_closure(ctx, class, name, method);
}

fn register_server_only_methods(ctx: &WorldRef) {
    for name in ["GetRecommendationItemAsync", "RegisterItemAsync", "UpdateItemAsync"] {
        register_method_if_missing(ctx, "RecommendationService", name, |_, _, _, _| {
            Err(mlua::Error::runtime("This recommendation operation requires the game server"))
        });
    }
    for name in ["GetConfigAsync", "GetConfigForPlayerAsync", "SetTestingValue", "ClearTestingValue"] {
        register_method_if_missing(ctx, "ConfigService", name, |_, _, _, _| {
            Err(mlua::Error::runtime("ConfigService can only be accessed by the game server"))
        });
    }
    // A real 0.751 client's FireClient on a RemoteEvent outside the DataModel
    // returns nothing and raises nothing (read on a real 0.751 client, 23 Dec
    // 2026: Instance.new("RemoteEvent"):FireClient(LocalPlayer)). Nothing is
    // sent either way; one in the DataModel keeps the server-only error.
    register_method_if_missing(ctx, "RemoteEvent", "FireClient", |_, ctx, id, _| {
        if in_data_model(&ctx.borrow(), id) {
            return Err(mlua::Error::RuntimeError("FireClient can only be called from the server".into()));
        }
        Ok(MultiValue::new())
    });
    // The network ownership API checks Workspace first: a part away from it,
    // destroyed ones included, gets that message. CanSetNetworkOwnership
    // answers false and the reason instead of raising (real 0.751 client,
    // 24 Dec 2026).
    fn ownership_refusal(ctx: &WorldRef, id: &str) -> &'static str {
        use super::instance_place::{self, Place};
        if instance_place::of(ctx, id) == Place::Workspace {
            "Network Ownership API can only be called from the Server."
        } else {
            "Can only call Network Ownership API on a part that is descendent of Workspace"
        }
    }
    for name in ["GetNetworkOwner", "GetNetworkOwnershipAuto", "SetNetworkOwner", "SetNetworkOwnershipAuto"] {
        register_method_if_missing(ctx, "BasePart", name, |_, ctx, id, _| {
            Err(mlua::Error::RuntimeError(ownership_refusal(ctx, id).into()))
        });
    }
    register_method_if_missing(ctx, "BasePart", "CanSetNetworkOwnership", |lua, ctx, id, _| {
        let reason = Value::String(lua.create_string(ownership_refusal(ctx, id))?);
        Ok(MultiValue::from_vec(vec![Value::Boolean(false), reason]))
    });
    for (class, methods, message) in SERVER_ONLY_METHODS {
        for name in *methods {
            let message: &'static str = message;
            register_method_if_missing(ctx, class, name, move |_, _, _, _| Err(mlua::Error::RuntimeError(message.into())));
        }
    }
}

fn register_effect_methods(ctx: &WorldRef) {
    register_server_only_methods(ctx);
    register_method_if_missing(ctx, "MarketplaceService", "PromptSubscriptionPurchase", mps_prompt_subscription);
    register_method_if_missing(ctx, "Camera", "GetRoll", camera_get_roll);
    register_method_if_missing(ctx, "Camera", "SetRoll", camera_set_roll);
    // Roblox (checked on a server): without a gamepad the cursor stays off;
    // EnableGamepadCursor takes nil or an Instance, else "Unable to cast value to Object".
    register_method_if_missing(ctx, "GamepadService", "DisableGamepadCursor", |_, _, _, _| Ok(MultiValue::new()));
    register_method_if_missing(ctx, "GamepadService", "EnableGamepadCursor", |_, _, _, args| {
        match args.front() {
            None | Some(Value::Nil) => Ok(MultiValue::new()),
            Some(value) if instance_id(value).is_some() => Ok(MultiValue::new()),
            Some(_) => Err(mlua::Error::RuntimeError("Unable to cast value to Object".into())),
        }
    });
    // A headless client has no gamepads, sensors or on-screen keyboard.
    register_method_if_missing(ctx, "UserInputService", "GetConnectedGamepads", empty_list);
    register_method_if_missing(ctx, "UserInputService", "GetNavigationGamepads", empty_list);
    register_method_if_missing(ctx, "UserInputService", "GetGamepadState", empty_list);
    register_method_if_missing(ctx, "UserInputService", "GetGamepadConnected", always_false);
    register_method_if_missing(ctx, "UserInputService", "GamepadSupports", always_false);
    // Roblox (checked on a server): no gamepad button is down; the emotes menu is closed.
    register_method_if_missing(ctx, "UserInputService", "IsGamepadButtonDown", always_false);
    // A PC with no gamepad or vibrating device: HapticService takes the calls and does nothing,
    // reports no support, and every motor reads 0 (game HUD scripts call SetMotor freely).
    register_method_if_missing(ctx, "HapticService", "SetMotor", |_, _, _, _| Ok(MultiValue::new()));
    register_method_if_missing(ctx, "HapticService", "GetMotor", |_, _, _, _| Ok(MultiValue::from_vec(vec![Value::Number(0.0)])));
    register_method_if_missing(ctx, "HapticService", "IsMotorSupported", always_false);
    register_method_if_missing(ctx, "HapticService", "IsVibrationSupported", always_false);
    register_method_if_missing(ctx, "GuiService", "GetEmotesMenuOpen", always_false);
    register_method_if_missing(ctx, "UserInputService", "GetImageForKeyCode", uis_image_for_keycode);
    register_method_if_missing(ctx, "UserInputService", "GetStringForKeyCode", uis_string_for_keycode);
    register_method_if_missing(ctx, "Humanoid", "GetLimb", humanoid_get_limb);
    register_method_if_missing(ctx, "Humanoid", "GetBodyPartR15", humanoid_get_body_part_r15);
    for class in ["ParticleEmitter","ParticleEmitter2D"] {
        register_method_if_missing(ctx, class, "Emit", super::visual_effects::emit);
        register_method_if_missing(ctx, class, "Clear", super::visual_effects::clear);
    }
    register_method_if_missing(ctx, "ParticleEmitter", "FastForward", emitter_fast_forward);
    register_method_if_missing(ctx, "Beam", "SetTextureOffset", super::visual_effects::offset);
    register_method_if_missing(ctx, "Trail", "Clear", super::visual_effects::clear);
}

use super::web_lookup;

pub fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    install_invalid_string_atom_hook(lua)?;
    lua.set_app_data(Rc::downgrade(ctx));
    register_effect_methods(ctx);
    live_collections::install(ctx);
    humanoid_status::install(ctx);
    web_lookup::install(ctx);
    super::player_lifecycle::install(lua, ctx);
    if lua.app_data_ref::<InstanceHandleWaiters>().is_none() {
        lua.set_app_data(Rc::new(RefCell::new(InstanceHandleWaitState::default())));
    }
    if lua.app_data_ref::<super::signals::SignalHubRef>().is_none() {
        super::signals::install(lua, ctx)?;
    }
    super::values::register_codec(
        lua,
        super::values::Codec {
            key: "$ref",
            type_name: "Instance",
            decode: decode_instance_ref,
            encode: encode_instance_ref,
        },
    )?;
    super::values::register_codec(
        lua,
        super::values::Codec {
            key: "$instance_handle",
            type_name: "InstanceHandle",
            decode: decode_instance_handle,
            encode: encode_instance_handle,
        },
    )?;
    let globals = lua.globals();
    refresh_globals(lua, ctx)?;
    for service in ["UserInputService", "RunService", "CoreGui", "CorePackages", "NetworkClient"] {
        if !ctx.borrow().services.contains_key(service) {
            ensure_client_service_ranked(lua, ctx, service, false)?;
        }
    }
    for service in REAL_CLIENT_SERVICES {
        if !ctx.borrow().services.contains_key(*service) {
            ensure_client_service_ranked(lua, ctx, service, false)?;
        }
    }
    // The services made just now sit after the received ones; a real client
    // made them at start, in its own order (see REAL_CLIENT_DATAMODEL_ORDER).
    ctx.borrow_mut().rank_datamodel_children();
    let instance_table = lua.create_table()?;
    let weak = Rc::downgrade(ctx);
    instance_table.set(
        "new",
        lua.create_function(move |lua, args: MultiValue| {
            let args = args.into_vec();
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            // Roblox (checked on a server): the class name is luaL_checkstring
            // (numbers convert) read up to a NUL; an unknown class is reported
            // before a bad parent, and the parent must be nil or an Instance.
            let class = super::ctor_args::check_string(lua, &args, 0, "new")?;
            let class = String::from_utf8_lossy(super::ctor_args::c_str(&class.as_bytes())).into_owned();
            let parent = match args.get(1) {
                None | Some(Value::Nil) => None,
                Some(Value::UserData(ud)) if ud.borrow::<InstanceHandle>().is_ok() => Some(ud.clone()),
                Some(_) => {
                    creatable_description(lua, &class)?;
                    return Err(super::ctor_args::arg_error(lua, &args, 1, "new", "Instance"));
                }
            };
            let parent_id = if let Some(parent) = parent {
                let parent = parent.borrow::<InstanceHandle>()?;
                let other = parent
                    .world
                    .upgrade()
                    .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
                if !Rc::ptr_eq(&other, &ctx) {
                    return Err(mlua::Error::RuntimeError(
                        "Parent belongs to a different world snapshot".into(),
                    ));
                }
                Some(parent.id.clone())
            } else {
                None
            };
            require_serial(lua, &ctx, "Instance.new")?;
            super::immediate_signals::api_call(lua, || create_instance(lua, &ctx, &class, parent_id.as_deref()))
        })?,
    )?;
    // Instance.fromExisting(instance): a copy of the instance's properties,
    // without its children and with no parent.
    instance_table.set(
        "fromExisting",
        lua.create_function(|lua, args: MultiValue| {
            let Some(first) = args.front() else {
                return Err(mlua::Error::RuntimeError(
                    "missing argument #1 to 'fromExisting' (Instance expected)".into(),
                ));
            };
            let Value::UserData(ud) = first else {
                return Err(mlua::Error::RuntimeError(format!(
                    "invalid argument #1 to 'fromExisting' (Instance expected, got {})",
                    luau_typeof(lua, first)
                )));
            };
            let Ok(handle) = ud.borrow::<InstanceHandle>() else {
                return Err(mlua::Error::RuntimeError(format!(
                    "invalid argument #1 to 'fromExisting' (Instance expected, got {})",
                    luau_typeof(lua, first)
                )));
            };
            let ctx = handle.ctx()?;
            let id = handle.id.clone();
            drop(handle);
            require_serial(lua, &ctx, "Instance.fromExisting")?;
            if matches!(ctx.borrow().nodes.class_name(&id), Some("RunService" | "LogService")) {
                return Ok(Value::Nil);
            }
            if let Some(message) = locked_instance_error(&ctx, &id, LockedAction::Clone) {
                return Err(mlua::Error::RuntimeError(message));
            }
            clone_selected(lua, &ctx, &id, vec![id.to_string()])
        })?,
    )?;
    globals.set("Instance", instance_table)?;
    let handle_table = lua.create_table()?;
    let weak = Rc::downgrade(ctx);
    handle_table.set(
        "new",
        lua.create_function(move |lua, value: Option<Value>| {
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            let id = match value.unwrap_or(Value::Nil) {
                Value::Nil => String::new(),
                Value::UserData(data) => {
                    let handle = data.borrow::<InstanceHandle>().map_err(|_| {
                        mlua::Error::RuntimeError("expected an Instance or nil".into())
                    })?;
                    let other = handle.world.upgrade().ok_or_else(|| {
                        mlua::Error::RuntimeError("world has been released".into())
                    })?;
                    if !Rc::ptr_eq(&other, &ctx) {
                        return Err(mlua::Error::RuntimeError(
                            "Instance belongs to a different snapshot".into(),
                        ));
                    }
                    handle.id.to_string()
                }
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "expected an Instance or nil".into(),
                    ));
                }
            };
            Ok(Value::UserData(lua.create_userdata(InstanceRefValue {
                id,
                world: Rc::downgrade(&ctx),
            })?))
        })?,
    )?;
    handle_table.set_readonly(true);
    globals.set("InstanceHandle", handle_table)?;
    let client: mlua::Table = globals.get("client").unwrap_or(lua.create_table()?);
    {
        let world = ctx.borrow();
        let persistent = world
            .snapshot
            .get("persistent")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        client.set("snapshot", !persistent)?;
        client.set("persistent", persistent)?;
        if world.sequence > 0 {
            client.set("sequence", world.sequence)?;
        }
    }
    let weak = Rc::downgrade(ctx);
    client.set(
        "propertyOrigin",
        lua.create_function(move |_, (object, property): (Value, String)| {
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            let id = instance_id(&object)
                .filter(|_| instance_belongs_to(&object, &ctx))
                .ok_or_else(|| {
                    mlua::Error::RuntimeError(
                        "propertyOrigin expects an Instance from this world".into(),
                    )
                })?;
            let class = ctx
                .borrow()
                .nodes
                .class_name(&id)
                .map(interned_or_owned_class)
                .ok_or_else(|| mlua::Error::RuntimeError("instance is not in this world".into()))?;
            let key = canonical_member(&class, &property);
            property_origin(&ctx, &id, key)
        })?,
    )?;
    globals.set("client", client)?;
    Ok(())
}

#[cfg(test)]
#[path = "actor_sync_tests.rs"]
mod actor_sync_tests;

#[cfg(test)]
mod nodemap_fast_path_tests {
    use super::*;
    use crate::{engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView};
    use rove_client_core::{schema::Schema, world::WorldStore};

    #[test]
    fn early_fields_obey_nil_remove_and_duplicate_create_boundaries() {
        let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}), None).unwrap();
        w.tolerate_unknown_sets = true;
        w.apply_delta(&json!({"version":1,"delta":true,"sequence":2,"actions":[
            {"kind":"set","id":"p","sequence":1,"fields":{"Character":"old","Parent":"old"}},
            {"kind":"set","id":"q","sequence":2,"fields":{"Character":"old","Parent":"old"}}
        ]}), None).unwrap();
        let ctx = Rc::new(RefCell::new(w));
        let rows = json!([
            {"kind":"set","id":"p","sequence":3,"fields":{"Character":"stale","Parent":"new"},"key":"Character","value":null},
            {"kind":"remove","ids":["q"],"sequence":4},
            {"kind":"set_property","id":"q","sequence":5,"property":"Character","value":"new"},
            {"kind":"create","sequence":6,"node":{"id":"p","class_name":"Player"}},
            {"kind":"create","sequence":7,"node":{"id":"q","class_name":"Player"}},
            {"kind":"create","sequence":8,"node":{"id":"p","class_name":"Player"}}
        ]);
        let fields = early_fields(&ctx, rows.as_array().unwrap(), 2);
        assert_eq!(fields.parents, HashMap::from([(3, "new".to_owned())]));
        assert_eq!(fields.players[&3].get("Character"), Some(&Json::Null));
        assert_eq!(fields.players[&4]["Character"], "new");
        assert_eq!(fields.players.len(), 2);
    }

    #[test]
    #[ignore = "manual event planning benchmark"]
    fn bench_early_fields() {
        let mut w = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}), None).unwrap();
        w.tolerate_unknown_sets = true;
        let ctx = Rc::new(RefCell::new(w));
        let mut rows = (1..=10000).map(|seq| json!({
            "kind":"set","sequence":seq,"id":"p","fields":{"Transparency":0.5}
        })).collect::<Vec<_>>();
        rows.push(json!({"kind":"create","sequence":10001,"node":{"id":"p","class_name":"Player"}}));
        let start = Instant::now();
        for _ in 0..25 {
            std::hint::black_box(early_fields(&ctx, &rows, 0));
        }
        eprintln!("25 batches of 10000 updates: {:?}", start.elapsed());
    }

    #[test]
    fn pending_sets_budget_evicts_oldest_and_releases_on_remove() {
        let mut queue = PendingSets::default();
        let payload = json!("x".repeat(PendingSets::LIMIT / 2));
        queue.insert_new("older", "Value", 1, &payload);
        assert!(queue.by_id.contains_key("older"));
        queue.insert_new("newer", "Value", 2, &payload);
        assert!(!queue.by_id.contains_key("older"));
        assert!(queue.by_id.contains_key("newer"));
        assert!(queue.bytes <= PendingSets::LIMIT);
        let fork = queue.clone();
        assert!(Arc::ptr_eq(&queue.by_id["newer"]["Value"].value, &fork.by_id["newer"]["Value"].value));
        queue.remove("newer");
        assert_eq!(queue.bytes, 0);
        assert!(queue.order.is_empty());
        assert_eq!(fork.by_id["newer"]["Value"].sequence, 2);
    }

    #[test]
    fn pending_sets_coalesce_repeated_updates_before_creation() {
        let mut world = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}), None).unwrap();
        world.tolerate_unknown_sets = true;
        for batch in 0..4 {
            let actions = (1..=500).map(|i| {
                let seq = batch * 500 + i;
                json!({"kind":"set","id":"late","sequence":seq,"fields":{"Value":seq},
                    "property":"Value","value":seq + 1})
            }).collect::<Vec<_>>();
            world.apply_delta(&json!({"version":1,"delta":true,"sequence":(batch+1)*500,"actions":actions}), None).unwrap();
            assert_eq!(world.pending_sets.by_id["late"].len(), 1);
            assert_eq!(world.pending_sets.order.len(), 1);
        }
        world.apply_delta(&json!({"version":1,"delta":true,"sequence":2001,"actions":[
            {"kind":"create","sequence":2001,"node":{"id":"late","class_name":"IntValue"}}
        ]}), None).unwrap();
        assert_eq!(world.nodes["late"].properties.get("Value"), Some(&json!(2001)));
        assert_eq!(world.nodes["late"].revisions.get("Value"), Some(&2000));
        assert!(world.pending_sets.order.is_empty());
    }

    #[test]
    fn plain_part_templates_match_the_full_clone_path() -> mlua::Result<()> {
        use crate::rust_host::property_map::PropertyMap;
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&json!({"version":1,"nodes":[
            {"id":"game","class_name":"DataModel","name":"game","parent":null},
            {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game"}
        ],"services":{"Workspace":"ws"}}), None).unwrap()));
        let lua = Lua::new();
        crate::rust_host::install_bindings(&lua, &ctx)?;
        let part: Value = lua.load(r#"
            local p = Instance.new("Part", workspace)
            p.Name = "Template"
            p.Anchored = true
            p.CFrame = CFrame.new(2,3,4) * CFrame.Angles(0,0.4,0)
            p.Material = Enum.Material.Slate
            p:SetAttribute("Count",123)
            return p
        "#).eval()?;
        let id = instance_id(&part).unwrap();
        for i in 0..3 {
            match i {
                1 => set_property(&lua, &ctx, &id, "Anchored", json!(false))?,
                2 => { ctx.borrow_mut().nodes.get_mut(&id).unwrap().properties.remove("CanTouch"); }
                _ => {}
            }
            let copy = instance_id(&clone_instance(&lua, &ctx, &id)?).unwrap();
            let w = ctx.borrow();
            let source = &w.nodes[&id];
            assert_eq!(plain_part_defaults(source).is_some(), i < 2);
            let mut all = source.properties.to_map();
            all.extend(source.local_overrides.to_map());
            all.remove("Name");
            all.remove("Parent");
            let expected = PropertyMap::from_full(all, source.properties.defaults());
            let cloned = &w.nodes[&copy];
            assert_eq!(cloned.properties.to_map(), expected.to_map());
            assert_eq!(cloned.properties.local_map(), expected.local_map());
            assert_eq!(cloned.attributes, source.attributes);
            assert_eq!(cloned.name, source.name);
            assert!(cloned.parent.is_none());
        }
        Ok(())
    }

    #[test]
    fn shared_startup_shares_node_order_arcs_and_keeps_live_set_and_attribute_reads_lazy() {
        let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":[
            {"id":"game","class_name":"DataModel","name":"game","parent":null},
            {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{"Gravity":196.2}},
            {"id":"folder","class_name":"Folder","name":"Group","parent":"ws","attributes":{},"collection_tags":[]},
            {"id":"otherWeld","class_name":"WeldConstraint","name":"Unrelated","parent":"ws",
             "properties":{"Enabled":false,"Part0":null,"Part1":null}},
            {"id":"p1","class_name":"Part","name":"Wall1","parent":"folder","properties":{
                "AssemblyLinearVelocity":{"$vector3":[1,2,3]},
                "AssemblyAngularVelocity":{"$vector3":[0,0,2]},
                "AssemblyCenterOfMass":{"$vector3":[10,20,30]},
                "Anchored":true,"Transparency":0.25,"Material":"SmoothPlastic","ZIndex":7,
                "Size":{"$vector3":[4,1,2]},
                "Position":{"$vector3":[10,20,30]},
                "Color":{"$color3":[0.25,0.5,0.75]},
                "CFrame":{"$cframe":{"position":[10,20,30],"rotation":[1,0,0,0,1,0,0,0,1]}}
            },"attributes":{}}
        ]}))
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
        let context = ProjectionContext::new(&schema, HashMap::new()).unwrap();
        let view = SharedWorldView::projected(store.view(), context.clone());
        let world = Rc::new(RefCell::new(
            World::from_snapshot(
                &json!({"version":1,"sequence":1,"services":{"Workspace":"ws"},"nodes":[]}),
                Some(&view),
            )
            .unwrap(),
        ));

        // Verify `node_order` shares the exact `Arc<str>` allocation owned by `WorldStore`.
        {
            let guard = world.borrow();
            let p1_store_arc = view.lookup_node("p1").unwrap().raw().shared_id();
            let p1_order_arc = guard
                .node_order
                .iter()
                .find(|id| id.as_ref() == "p1")
                .unwrap();
            assert!(Arc::ptr_eq(&p1_store_arc, p1_order_arc));
        }

        let lua = Lua::new();
        super::super::enums::install(&lua).unwrap();
        super::super::numeric::install(&lua).unwrap();
        super::super::cframe::install(&lua).unwrap();
        super::super::signals::install(&lua, &world).unwrap();
        install(&lua, &world).unwrap();

        let baseline_materialized = world.borrow().nodes.materialized_count();

        // Reading Name, ClassName, Parent, Position, Orientation, GetFullName,
        // FindFirstAncestor*, GetAttribute, and GetAttributes must keep stubs unmaterialized.
        let ok: bool = lua
            .load(
                r#"
                local p = workspace.Group.Wall1
                assert(p.Name == "Wall1")
                assert(p.ClassName == "Part")
                assert(p.Parent == workspace.Group)
                assert(p.Position == Vector3.new(10, 20, 30))
                assert(p.Size == Vector3.new(4, 1, 2))
                assert(p.CFrame.Position == Vector3.new(10, 20, 30))
                assert(p.Color == Color3.new(0.25, 0.5, 0.75))
                assert(p.Anchored == true)
                assert(p.Material == "SmoothPlastic")
                assert(p.ZIndex == 7)
                assert(p.Orientation == Vector3.new(0, 0, 0))
                assert(p.Transparency == 0.25)
                assert(p:GetFullName() == "Workspace.Group.Wall1")
                assert(p:IsDescendantOf(workspace))
                assert(workspace:IsAncestorOf(p))
                assert(p:FindFirstAncestor("Group") == workspace.Group)
                assert(p:FindFirstAncestorOfClass("Workspace") == workspace)
                assert(p:FindFirstAncestorWhichIsA("Model") == workspace)
                assert(p:GetAttribute("missing") == nil)
                local attrs = p:GetAttributes()
                assert(next(attrs) == nil)
                return true
            "#,
            )
            .eval()
            .unwrap();
        assert!(ok);
        assert_eq!(
            world.borrow().nodes.materialized_count(),
            baseline_materialized,
            "Luau property/ancestry/attribute reads must not materialize projected stubs"
        );

        let velocity = super::super::geometry::velocity_at_point(&world, "p1", [12.,20.,30.]).unwrap();
        assert_eq!(velocity, [1.,6.,3.]);
        assert_eq!(world.borrow().nodes.materialized_count(), baseline_materialized,
            "point velocity should not expand the received part or its ancestors");
        super::super::joint_graph::watch_signal(&lua, &world, "p1", "property:AssemblyRootPart").unwrap();
        super::super::joint_graph::refresh(&lua).unwrap();
        assert_eq!(world.borrow().nodes.materialized_count(), baseline_materialized,
            "pruning a joint observer should not expand a received part");

        // Live `create`, `set`, and `remove` deltas on untouched projected nodes keep stubs compact!
        let create_and_set = json!({"version":1,"delta":true,"sequence":3,"actions":[
            {"kind":"create","sequence":2,"node":{
                "id":"p2","class_name":"Part","name":"Wall2","parent":"folder",
                "properties":{"Anchored":true,"Position":{"$vector3":[1,2,3]},"CFrame":{"$cframe":{"position":[1,2,3],"rotation":[1,0,0,0,1,0,0,0,1]}}}
            }},
            {"kind":"set","sequence":3,"id":"p1","fields":{"Transparency":0.75}}
        ]});
        store.apply_delta(&create_and_set).unwrap();
        let view2 = SharedWorldView::projected(store.view(), context.clone());
        world
            .borrow_mut()
            .apply_delta(&create_and_set, Some(&view2))
            .unwrap();
        assert!(!world.borrow().nodes.is_materialized("folder"));
        assert!(!world.borrow().nodes.is_materialized("p1"));
        assert!(!world.borrow().nodes.is_materialized("p2"));

        let attr_delta = json!({"version":1,"delta":true,"sequence":4,"actions":[
            {"kind":"attribute","sequence":4,"id":"p1","attribute_update":{"name":"Score","known":true,"value":42}}
        ]});
        store.apply_delta(&attr_delta).unwrap();
        let attr_view = SharedWorldView::projected(store.view(), context.clone());
        apply_delta_with_lua(&lua, &world, &attr_delta, Some(&attr_view)).unwrap();
        lua.load(r#"
            local p = workspace.Group.Wall1
            assert(p:GetAttribute("Score") == 42, "single")
            assert(p:GetAttributes().Score == 42, "all")
        "#).exec().unwrap();
        assert!(!world.borrow().nodes.is_materialized("p1"));

        let remove_delta = json!({"version":1,"delta":true,"sequence":5,"actions":[
            {"kind":"remove","sequence":5,"id":"p2"}
        ]});
        store.apply_delta(&remove_delta).unwrap();
        let view3 = SharedWorldView::projected(store.view(), context);
        apply_delta_with_lua(&lua, &world, &remove_delta, Some(&view3)).unwrap();
        assert!(!world.borrow().nodes.is_materialized("p1"));
        assert!(!world.borrow().nodes.is_materialized("p2"));
        assert!(!world.borrow().nodes.is_live("p2"));
        lua.load(r#"
            local p = workspace.Group.Wall1
            p:SetAttribute("Extra", true)
            assert(p:GetAttribute("Score") == 42 and p:GetAttributes().Extra, "local edit")
        "#).exec().unwrap();

        let updated: f64 = lua
            .load("return workspace.Group.Wall1.Transparency")
            .eval()
            .unwrap();
        assert_eq!(updated, 0.75);
    }
}

/// Whether `GetService` / `FindService` know `name`. Roblox looks the text up among
/// the names its reflection knows (classes, members, enums and their items, value
/// types, a few legacy lowercase names): a known name that is no service gives nil,
/// an unknown one fails with `'X' is not a valid Service name` (checked on a Roblox
/// server: `Part`, `Position`, `Plastic`, `int`, `part`, `nil`, `function` give nil;
/// `Nope`, `PLAYERS`, `debris`, `game`, `print`, `true` fail).
fn service_lookup_names_class(name: &str) -> bool {
    // Enum items Roblox's name table lacks (checked: "Enum", "Test" fail).
    (super::enums::api_name_known(name) && !matches!(name, "Enum" | "Test"))
        || matches!(
            name,
            "part" | "players" | "lighting" | "workspace" | "model" | "tool" | "sound" | "script"
                | "new" | "number" | "table" | "value" | "name" | "parent" | "x" | "function" | "nil"
        )
}

/// Roblox (checked): a read of a name that is neither a member nor a child,
/// starting with a lower-case letter, finds the member spelled with an
/// upper-case first letter (`textBox.text`, `part.position`,
/// `part:getMass()`, `part.touched`). Only reads: `part.position = v` still
/// fails, and children are not matched (`part.thing` misses a child "Thing").
/// A method found this way is a different function from the canonical one
/// (`part.getMass ~= part.GetMass`), the same one on every read.
fn lower_case_member_read(lua: &Lua, this: &InstanceHandle, key: &str, error: mlua::Error) -> mlua::Result<Value> {
    let text = error.to_string();
    if !(text.contains("is not a valid member") || text.contains("unavailable in snapshot")) {
        return Err(error);
    }
    let mut chars = key.chars();
    let Some(first) = chars.next().filter(char::is_ascii_lowercase) else { return Err(error) };
    let upper = format!("{}{}", first.to_ascii_uppercase(), chars.as_str());
    let Ok(ctx) = this.ctx() else { return Err(error) };
    let declared = {
        let world = ctx.borrow();
        let class = world.nodes.class_name(&this.id).unwrap_or_default().to_owned();
        // Not for a property scripts cannot use: its read would find a child by that name.
        !class.is_empty()
            && class_chain(&class).iter().any(|c| super::enums::api_declares(c, &upper))
            && !super::reflection::not_scriptable(&class, &upper)
    };
    if !declared {
        return Err(error);
    }
    let Ok(Value::UserData(handle)) = instance(lua, &ctx, &this.id) else { return Err(error) };
    let value = match handle.get::<Value>(upper.as_str()) {
        Ok(value) => value,
        // Reading a callback member fails the same way under either spelling.
        Err(e) if e.to_string().contains("is a callback member of") => return Err(e),
        Err(_) => return Err(error),
    };
    distinct_alias(lua, value, key)
}

/// A method read under another spelling is its own function on Roblox, the
/// same one on every read; other values pass through.
fn distinct_alias(lua: &Lua, value: Value, key: &str) -> mlua::Result<Value> {
    let Value::Function(function) = value else { return Ok(value) };
    let cache: mlua::Table = match lua.named_registry_value::<Option<mlua::Table>>("Rove.LowerCaseMethods")? {
        Some(t) => t,
        None => {
            let t = lua.create_table()?;
            lua.set_named_registry_value("Rove.LowerCaseMethods", &t)?;
            t
        }
    };
    let cache_key = format!("{:p}\0{key}", function.to_pointer());
    if let Some(alias) = cache.raw_get::<Option<mlua::Function>>(cache_key.as_str())? {
        return Ok(Value::Function(alias));
    }
    // A named C closure like Roblox's own; yielding methods still yield.
    let alias = super::closures::wrap_builtin(lua, function, key)?;
    cache.raw_set(cache_key, alias.clone())?;
    Ok(Value::Function(alias))
}

/// A real 0.751 client reads settings().Rendering and settings().Physics as
/// nil ("attempt to index nil with 'QualityLevel'"): GlobalSettings looks a
/// missing name up as a settings group the client did not create, not as an
/// unknown member (read on a real 0.751 client, 23 Dec 2026).
fn global_settings_absent_member(this: &InstanceHandle, error: &mlua::Error) -> bool {
    let Ok(ctx) = this.ctx() else { return false };
    if ctx.borrow().nodes.class_name(&this.id) != Some("GlobalSettings") {
        return false;
    }
    let text = error.to_string();
    text.contains("is not a valid member of") || text.contains("unavailable in snapshot")
}

/// Roblox's message for a name that is no member of the class:
/// `Nope is not a valid member of DataModel "Ugc"` (a live client names its
/// DataModel "Ugc"; a Roblox server says "Game"). Detection scripts compare
/// it; a property Rove merely lacks a value for keeps Rove's own message.
fn roblox_member_error(this: &InstanceHandle, key: &str, error: mlua::Error) -> mlua::Error {
    let text = error.to_string();
    if !text.contains("unavailable in snapshot") {
        return error;
    }
    let Ok(ctx) = this.ctx() else { return error };
    let world = ctx.borrow();
    let class = world.nodes.class_name(&this.id).unwrap_or_default().to_owned();
    // A declared property scripts can't read (MaterialService.PlasticName)
    // is "not a valid member" to scripts on Roblox (checked), like an unknown name.
    let unscriptable = super::reflection::property(&class, key).is_some_and(|(_, p)| !p.scriptable());
    if class.is_empty()
        || (!unscriptable && class_chain(&class).iter().any(|c| super::enums::api_declares(c, key)))
    {
        return error;
    }
    let name = instance_full_name(&world, &this.id).unwrap_or_else(|_| class.clone());
    mlua::Error::RuntimeError(format!("{key} is not a valid member of {class} \"{name}\""))
}

/// `key is not a valid member of DataModel "Ugc"`, for a member Studio's API
/// declares that the client's class does not have.
pub(super) fn not_a_member_error(ctx: &WorldRef, id: &str, key: &str) -> mlua::Error {
    let world = ctx.borrow();
    let class = world.nodes.class_name(id).unwrap_or_default().to_owned();
    let name = instance_full_name(&world, id).unwrap_or_else(|_| class.clone());
    mlua::Error::RuntimeError(format!("{key} is not a valid member of {class} \"{name}\""))
}

fn next_world_uid() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Roblox's checks on `instance.key = value`: an unknown member fails with
/// `Nope is not a valid member of Part "Part"`, and a declared property converts the
/// value by its declared type (`assign_declared_type`). Detection scripts probe both.
/// The Name Roblox gives a service whose Name is not its class (checked:
/// game:GetService("RunService").Name is "Run Service"). Several services a
/// real 0.751 client makes are named "Instance" (read on a real 0.751 client,
/// 23 Dec 2026).
pub(crate) fn service_default_name(class: &str) -> &str {
    match class {
        "RunService" => "Run Service",
        "ScriptContext" => "Script Context",
        "TeleportService" => "Teleport Service",
        "PathfindingService"
        | "AnimationFromVideoCreatorService"
        | "AssetDeliveryProxy"
        | "IncrementalPatchBuilder"
        | "InstanceRegistryService"
        | "LinkedInstanceService"
        | "PackageService"
        | "PublishService"
        | "StartupMessageService"
        | "VirtualUser"
        | "VisibilityCheckDispatcher" => "Instance",
        other => other,
    }
}

/// Archivable on a service the engine makes: true, except JointsService and
/// SpawnerService, which a real client reports as not Archivable (read on a
/// real 0.751 client, 23 Dec 2026).
pub(crate) fn service_default_archivable(class: &str) -> bool {
    !matches!(class, "JointsService" | "SpawnerService")
}

/// What a script is doing to an instance whose Parent Roblox locks.
#[derive(Clone, Copy)]
enum LockedAction<'a> {
    Parent(Option<&'a str>),
    Destroy,
    Remove,
    Clone,
}

/// Services whose Parent assignment reads "Cannot change Parent of type X"
/// (the others report the locked Parent with both parents).
const FIXED_PARENT_SERVICES: &[&str] = &[
    "Lighting", "ReplicatedStorage", "ReplicatedFirst", "SoundService", "Chat", "Teams",
    "HttpService", "LogService",
];

/// Roblox's error when a script reparents, destroys, removes or clones the
/// DataModel, a service or Terrain (all checked on a Roblox server):
/// "The Parent property of Workspace is locked", "Workspace cannot be
/// cloned", "Cannot Destroy() Terrain", "Cannot change Parent of type
/// Lighting", "The Parent property of Players is locked, current parent:
/// Game, new parent NULL". Setting the same parent again is no change.
fn locked_instance_error(ctx: &WorldRef, id: &str, action: LockedAction<'_>) -> Option<String> {
    let world = ctx.borrow();
    let class = world.nodes.class_name(id)?;
    let parent = world.nodes.parent(id).flatten();
    if let LockedAction::Parent(target) = action {
        if target == parent.as_deref() {
            return None;
        }
    }
    let name_of = |node: Option<&str>| {
        node.and_then(|node| world.nodes.header_name(node).map(|name| name.into_owned()))
            .unwrap_or_else(|| "NULL".to_owned())
    };
    if class == "Terrain" {
        return Some(match action {
            LockedAction::Clone => "Cannot Clone() Terrain".to_owned(),
            LockedAction::Destroy => "Cannot Destroy() Terrain".to_owned(),
            LockedAction::Parent(_) | LockedAction::Remove => "Cannot change Parent of type Terrain".to_owned(),
        });
    }
    let root = class == "DataModel";
    let service = !root
        && parent.as_deref().is_some_and(|p| world.nodes.class_name(p) == Some("DataModel"))
        && super::enums::api_class_is_service(class);
    if !root && !service {
        return None;
    }
    let name = name_of(Some(id));
    match action {
        LockedAction::Clone => Some(format!("{name} cannot be cloned")),
        LockedAction::Destroy if root => {
            // Destroying the DataModel stops at its first locked child.
            let first = world.children_of(id).into_iter().find(|child| {
                world.nodes.class_name(child).is_some_and(super::enums::api_class_is_service)
            })?;
            Some(format!("The Parent property of {} is locked", name_of(Some(&first))))
        }
        LockedAction::Destroy => Some(format!("The Parent property of {name} is locked")),
        LockedAction::Parent(_) if FIXED_PARENT_SERVICES.contains(&class) => {
            Some(format!("Cannot change Parent of type {class}"))
        }
        LockedAction::Parent(target) => Some(format!(
            "The Parent property of {name} is locked, current parent: {}, new parent {}",
            name_of(parent.as_deref()),
            name_of(target)
        )),
        LockedAction::Remove => Some(format!(
            "The Parent property of {name} is locked, current parent: {}, new parent NULL",
            name_of(parent.as_deref())
        )),
    }
}

/// A ServiceProvider method called on another instance (checked on Roblox):
/// `workspace:GetService(...)` is "GetService is not a valid member of
/// Workspace \"Workspace\"", `game.GetService(part, ...)` is "Expected ':'
/// not '.' calling member function GetService".
/// `GetService` / `service` on a service provider.
fn get_service_member(lua: &Lua, this: &InstanceHandle, name: String) -> mlua::Result<Value> {
    let ctx = this.ctx()?;
    let (receiver_class, receiver_is_game, receiver_is_settings, mapped) = {
        let world = ctx.borrow();
        let receiver_class = world
            .nodes
            .class_name(&this.id)
            .map(str::to_owned)
            .ok_or_else(|| {
                mlua::Error::RuntimeError("instance is not in this world".into())
            })?;
        let game_id = world_globals::preferred_game(&world);
        let is_settings = receiver_class == "UserSettings";
        (
            receiver_class,
            game_id.as_deref() == Some(&*this.id),
            is_settings,
            if prefers_replicated_service(&name) {
                replicated_service_id(&world, &name).or_else(|| world.services.get(&name).cloned())
            } else {
                world.services.get(&name).cloned()
            },
        )
    };
    if receiver_class == "GlobalSettings" {
        return match name.as_str() {
            "LuaSettings" | "NetworkSettings" | "TaskScheduler" => engine_singleton(lua, &ctx, &name, Some(&this.id)),
            _ => Err(mlua::Error::runtime("unknown global settings service")),
        };
    }
    if receiver_is_settings {
        if name != "UserGameSettings" {
            return Err(mlua::Error::RuntimeError(
                "unknown user settings service".into(),
            ));
        }
        let id = mapped.ok_or_else(|| {
            mlua::Error::RuntimeError("UserGameSettings model unavailable".into())
        })?;
        return instance(lua, &ctx, &id);
    }
    if !receiver_is_game {
        return Err(not_service_provider(lua, &ctx, &this.id, "GetService"));
    }
    let lookup = client_service_lookup(&name);
    match lookup {
        ClientServiceLookup::Unknown => {
            return Err(mlua::Error::RuntimeError(format!("'{name}' is not a valid Service name")));
        }
        ClientServiceLookup::Refused => {
            let datamodel = ctx.borrow().nodes.header_name(&this.id).map(|name| name.into_owned()).unwrap_or_default();
            return Err(mlua::Error::RuntimeError(format!(
                "Invalid parent for Service. {name} cannot be parented to {datamodel} ."
            )));
        }
        _ => {}
    }
    if locked_service_hidden(lua, &name) {
        return Ok(Value::Nil);
    }
    if let Some(id) = mapped {
        if !ctx.borrow().nodes.contains_key(&id) {
            return Err(mlua::Error::RuntimeError(
                "snapshot service reference is invalid".into(),
            ));
        }
        return instance(lua, &ctx, &id);
    }
    if local_service_supported(&name) {
        return ensure_client_service(lua, &ctx, &name);
    }
    let _ = receiver_class;
    // Roblox's wording for a name that is no class; a class that is no
    // service gives nil (checked on a Roblox server).
    if lookup == ClientServiceLookup::Other
        && !super::enums::api_class_is_service(&name)
        && !service_lookup_names_class(&name)
    {
        return Err(mlua::Error::RuntimeError(format!("'{name}' is not a valid Service name")));
    }
    // A service the client does not make (CLIENT_ABSENT_SERVICES: LoginService,
    // which Pet Simulator 99 asks for, NetworkServer, NetworkSettings...), or a
    // class that is no service: nil, as on a real 0.751 client.
    Ok(Value::Nil)
}

#[path = "service_lookup_outcomes.rs"]
mod service_lookup_outcomes;

/// What a real 0.751 client's GetService/FindService does with a name
/// (service_lookup_outcomes.rs, read on the real client, 23 Dec 2026).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClientServiceLookup {
    /// Not a service name the client build knows: both fail.
    Unknown,
    /// Not given to a game script: nil.
    Absent,
    /// A settings class GetService refuses under the DataModel.
    Refused,
    /// Everything else: the service Rove holds or makes, or the API lookup.
    Other,
}

fn client_service_lookup(name: &str) -> ClientServiceLookup {
    // One hash lookup: GetService asks this twice per call, and modules call
    // it for every service they use as they load.
    type Outcomes = hashbrown::HashMap<&'static str, ClientServiceLookup, foldhash::fast::FixedState>;
    static OUTCOMES: OnceLock<Outcomes> = OnceLock::new();
    let outcomes = OUTCOMES.get_or_init(|| {
        let mut outcomes = Outcomes::default();
        // A name in several lists takes the first list's outcome, as when
        // the lists were searched in this order.
        for (table, outcome) in client_service_lists().into_iter().rev() {
            for &listed in table {
                outcomes.insert(listed, outcome);
            }
        }
        outcomes
    });
    outcomes.get(name).copied().unwrap_or(ClientServiceLookup::Other)
}

fn client_service_lists() -> [(&'static [&'static str], ClientServiceLookup); 3] {
    [
        (service_lookup_outcomes::CLIENT_UNKNOWN_SERVICES, ClientServiceLookup::Unknown),
        (service_lookup_outcomes::CLIENT_ABSENT_SERVICES, ClientServiceLookup::Absent),
        (service_lookup_outcomes::CLIENT_REFUSED_SERVICES, ClientServiceLookup::Refused),
    ]
}

/// Test hook: the outcome map answers every listed name (and others) as a
/// search of the lists in order did.
#[cfg(test)]
pub(super) fn check_client_service_lookup() -> Result<usize, String> {
    let searched = |name: &str| {
        client_service_lists()
            .into_iter()
            .find(|(table, _)| table.binary_search(&name).is_ok())
            .map_or(ClientServiceLookup::Other, |(_, outcome)| outcome)
    };
    let mut names: Vec<&str> = client_service_lists().iter().flat_map(|(table, _)| table.iter().copied()).collect();
    for (table, _) in client_service_lists() {
        if !table.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err("a service list is not sorted".into());
        }
    }
    names.extend(["Players", "Workspace", "RunService", "", "players", "NotAService", "CoreGui"]);
    for name in &names {
        if client_service_lookup(name) != searched(name) {
            return Err(format!("{name:?} is answered differently"));
        }
    }
    Ok(names.len())
}

/// Whether the real client makes `class` only on the first GetService, so it
/// is no child of the DataModel before that (read on a real 0.751 client,
/// 23 Dec 2026).
fn client_lazy_service(class: &str) -> bool {
    service_lookup_outcomes::CLIENT_LAZY_SERVICES.binary_search(&class).is_ok()
}

/// Roblox: the engine's locked services are out of reach of a thread without
/// the Plugin capability (game scripts, identity 0 and 2). `GetService`/
/// `FindService` give nil, and `game.CoreGui` gives nil with the warning
/// "Current thread doesn't have permissions to access child CoreGui of class
/// DataModel" (checked on a server). A real 0.751 client answers nil the same
/// way for every service in CLIENT_ABSENT_SERVICES, the ones it holds
/// (CoreGui, CorePackages, RobloxReplicatedStorage, CSGDictionaryService...)
/// and the ones it never makes (LoginService, NetworkServer...); Rove, which
/// holds some of those (the server replicates them, or Rove's own code needs
/// them), hides them the same way. Rust code and executor functions (gethui,
/// getinstances) still reach them. ServerStorage, ServerScriptService and
/// DataStoreService are no such service: a game script's first GetService
/// makes them (CLIENT_LAZY_SERVICES).
fn locked_service_hidden(lua: &Lua, name: &str) -> bool {
    client_service_lookup(name) == ClientServiceLookup::Absent
        && !super::scheduler::has_capability(lua, "Plugin")
}

/// `FindService` on a service provider.
fn find_service_member(lua: &Lua, this: &InstanceHandle, name: String) -> mlua::Result<Value> {
    let ctx = this.ctx()?;
    if ctx.borrow().nodes.class_name(&this.id) == Some("GlobalSettings") {
        let id = ctx.borrow().first_child_of_class(&this.id, &name);
        return match id {
            Some(id) => instance(lua, &ctx, &id),
            None => Ok(Value::Nil),
        };
    }
    let (receiver_is_game, receiver_is_settings, mapped, local_id) = {
        let world = ctx.borrow();
        let receiver_class = world.nodes.class_name(&this.id).ok_or_else(|| {
            mlua::Error::RuntimeError("instance is not in this world".into())
        })?;
        let is_settings = receiver_class == "UserSettings";
        let game_id = world_globals::preferred_game(&world);
        let mapped = if prefers_replicated_service(&name) {
            replicated_service_id(&world, &name).or_else(|| world.services.get(&name).cloned())
        } else {
            world.services.get(&name).cloned()
        };
        let local_id = if mapped.is_none() && local_service_supported(&name) {
            world.node_order.iter().find_map(|id| {
                let id_str: &str = id.as_ref();
                (world.nodes.class_name(id_str) == Some(name.as_str())
                    && world.nodes.server_owned(id_str) == Some(false)
                    && world.nodes.is_live(id_str)
                    // An Instance.new'd service class is no service.
                    && game_id.is_some()
                    && world.nodes.parent(id_str).flatten() == game_id)
                .then(|| id_str.to_owned())
            })
        } else {
            None
        };
        (
            game_id.as_deref() == Some(&*this.id),
            is_settings,
            mapped,
            local_id,
        )
    };
    if receiver_is_settings {
        if name != "UserGameSettings" {
            return Ok(Value::Nil);
        }
        return match mapped {
            Some(id) => instance(lua, &ctx, &id),
            None => Ok(Value::Nil),
        };
    }
    if !receiver_is_game {
        return Err(not_service_provider(lua, &ctx, &this.id, "FindService"));
    }
    let lookup = client_service_lookup(&name);
    match lookup {
        ClientServiceLookup::Unknown => {
            return Err(mlua::Error::RuntimeError(format!("'{name}' is not a valid Service name")));
        }
        // UserGameSettings lives under UserSettings, not the DataModel.
        ClientServiceLookup::Refused => return Ok(Value::Nil),
        _ => {}
    }
    if locked_service_hidden(lua, &name) {
        return Ok(Value::Nil);
    }
    let id = mapped.or(local_id);
    match id {
        Some(id) => instance(lua, &ctx, &id),
        // A service class the real client knows (service_lookup_outcomes.rs).
        None if lookup != ClientServiceLookup::Other || crate::engine_classes::is_service_class(&name) => {
            Ok(Value::Nil)
        }
        // Roblox looks the name up as a class first: an unknown one fails with
        // `'Bogus' is not a valid Service name`, while a class that is no service
        // (`Part`) or one of the legacy lowercase class names gives nil (checked on a
        // Roblox server).
        None if super::enums::api_known() && !service_lookup_names_class(&name) => {
            Err(mlua::Error::RuntimeError(format!("'{name}' is not a valid Service name")))
        }
        None => Ok(Value::Nil),
    }
}

/// Roblox (checked): GetService, service and FindService are members of
/// service providers only (`workspace.GetService` is "GetService is not a
/// valid member of Workspace \"Workspace\""). They are field getters, so no
/// other member lookup pays for the check; each provider hands out one
/// function per name.
fn service_provider_member(lua: &Lua, this: &InstanceHandle, name: &'static str) -> mlua::Result<Value> {
    let ctx = this.ctx()?;
    {
        let world = ctx.borrow();
        let class = world.nodes.class_name(&this.id).unwrap_or("");
        if !matches!(class, "DataModel" | "UserSettings" | "GlobalSettings") {
            let full = instance_full_name(&world, &this.id).unwrap_or_else(|_| class.to_owned());
            return Err(mlua::Error::RuntimeError(format!("{name} is not a valid member of {class} \"{full}\"")));
        }
    }
    let key = format!("Rove.ServiceProvider.{name}");
    if let Some(function) = lua.named_registry_value::<Option<mlua::Function>>(&key)? {
        return Ok(Value::Function(function));
    }
    let function = lua.create_function(move |lua, args: MultiValue| {
        let receiver_ud = match args.front() {
            Some(Value::UserData(ud)) if ud.borrow::<InstanceHandle>().is_ok() => Some(ud.clone()),
            _ => None,
        };
        let Some(receiver_ud) = receiver_ud else {
            return Err(mlua::Error::RuntimeError(format!(
                "Expected ':' not '.' calling member function {}",
                if name == "FindService" { "FindService" } else { "GetService" }
            )));
        };
        let service_name = match args.get(1) {
            None | Some(Value::Nil) => {
                return Err(mlua::Error::RuntimeError("Argument 1 missing or nil".into()))
            }
            // Roblox reads the name as a reflection string (checked on a server):
            // text up to a NUL, numbers as "%.20g" text, any other value as its
            // reflection text with a warning (`{}` is "'{}' is not a valid Service name").
            Some(value) => super::services::reflected_string_arg(lua, value, 1)?,
        };
        let receiver = receiver_ud.borrow::<InstanceHandle>()?;
        if name == "FindService" {
            find_service_member(lua, &receiver, service_name)
        } else {
            get_service_member(lua, &receiver, service_name)
        }
    })?;
    super::closures::set_cname(lua, &function, name)?;
    lua.set_named_registry_value(&key, function.clone())?;
    Ok(Value::Function(function))
}

fn not_service_provider(lua: &Lua, ctx: &WorldRef, id: &str, method: &str) -> mlua::Error {
    unsafe extern "C" {
        fn rove_vm_called_by_namecall(state: *mut mlua::ffi::lua_State) -> std::os::raw::c_int;
    }
    if unsafe { rove_vm_called_by_namecall(lua.current_state_ptr()) } == 0 {
        return mlua::Error::RuntimeError(format!("Expected ':' not '.' calling member function {method}"));
    }
    let world = ctx.borrow();
    let class = world.nodes.class_name(id).unwrap_or_default().to_owned();
    let name = instance_full_name(&world, id).unwrap_or_else(|_| class.clone());
    mlua::Error::RuntimeError(format!("{method} is not a valid member of {class} \"{name}\""))
}

/// Whether the running `__index` lookup was made by `obj:key(...)`.
/// What a member name means for a class, when that does not depend on the
/// instance: `__index` answers repeat lookups without redoing the member
/// resolution (a dozen rule checks per read; scripts read the same few
/// properties and call the same few methods all the time).
#[derive(Clone)]
enum MemberPlan {
    /// The class's method function.
    Method(mlua::Function),
    /// An ordinary declared property: the stored value is the answer.
    /// `stub_safe` is `stub_property_always_answers`.
    Plain { stub_safe: bool },
    /// No member of the class: the name can only be a child (or a value the
    /// instance happens to store). `schema_hidden` is `schema_hides_property`.
    Child { schema_hidden: bool },
}

type FastMap<K, V> = hashbrown::HashMap<K, V, foldhash::fast::RandomState>;

#[derive(Default)]
struct MemberPlans {
    generation: std::cell::Cell<u64>,
    by_class: RefCell<FastMap<Box<str>, FastMap<Box<[u8]>, MemberPlan>>>,
}

/// 0.751's warning for a member name with bytes after a NUL (the first
/// InvalidStringAtomWarningLimit, 100, per VM; then silent).
pub(super) fn invalid_string_atom_warning(lua: &Lua, class: &str, name: &str, extra: usize) -> mlua::Result<()> {
    const KEY: &str = "Rove.InvalidStringAtomWarnings";
    let count: i64 = lua.named_registry_value(KEY).unwrap_or(0);
    if count >= 100 {
        return Ok(());
    }
    lua.set_named_registry_value(KEY, count + 1)?;
    super::source_helpers::engine_warning_with_stack(
        lua,
        &format!(
            "Field of {class} is accessed with a string that contains {extra} extra byte(s) after the property name {name}, this will error in the future"
        ),
    )
}

pub(super) fn install_invalid_string_atom_hook(lua: &Lua) -> mlua::Result<()> {
    lua.set_named_registry_value(
        "Rove.InvalidStringAtom",
        lua.create_function(|lua, (instance, name, extra): (Value, String, f64)| {
            let class = match &instance {
                Value::UserData(ud) => ud
                    .borrow::<InstanceHandle>()
                    .ok()
                    .and_then(|handle| {
                        let ctx = handle.ctx().ok()?;
                        let class = ctx.borrow().nodes.class_name(&handle.id).map(str::to_owned);
                        class
                    })
                    .unwrap_or_default(),
                _ => String::new(),
            };
            invalid_string_atom_warning(lua, &class, &name, extra as usize)
        })?,
    )
}

fn fast_member(lua: &Lua, this: &InstanceHandle, raw_key: &mlua::LuaString) -> Option<mlua::Result<Value>> {
    let plans = lua.app_data_ref::<MemberPlans>()?;
    let ctx = this.ctx().ok()?;
    let bytes = raw_key.as_bytes();
    let json = {
        let world = ctx.try_borrow().ok()?;
        if plans.generation.get() != world.member_generation {
            plans.by_class.borrow_mut().clear();
            plans.generation.set(world.member_generation);
            return None;
        }
        let entry = world.nodes.entry(&this.id)?;
        let class = entry.class_name();
        let plan = plans.by_class.borrow().get(class)?.get(&*bytes)?.clone();
        let stub_safe = match plan {
            MemberPlan::Method(method) => return Some(Ok(Value::Function(method))),
            MemberPlan::Plain { stub_safe } => stub_safe,
            MemberPlan::Child { schema_hidden } => {
                let key = std::str::from_utf8(&bytes).ok()?;
                // No child of that name: the full lookup reports it.
                let child = child_for_index(&world, &this.id, key)?;
                if indexed_by_namecall_bytes(lua, &bytes) || scriptability_overridden(lua) {
                    return None;
                }
                // A value this instance stores under the name comes first.
                if !stub_cannot_have_property_entry(&world, entry, class, key, key)
                    && (schema_hidden
                        || try_luau_property_from_stub(lua, &world, entry, key).is_some()
                        || get_property_from_entry(&world, &this.id, key, entry).is_ok())
                {
                    return None;
                }
                drop(world);
                return Some(instance(lua, &ctx, &child));
            }
        };
        // `obj:Property()` and setscriptable overrides keep their own rules.
        if indexed_by_namecall_bytes(lua, &bytes) || scriptability_overridden(lua) {
            return None;
        }
        let key = std::str::from_utf8(&bytes).ok()?;
        if !stub_safe && stub_cannot_have_property_entry(&world, entry, class, key, key) {
            return None;
        }
        if let Some(direct) = direct_member_value(lua, &world, &this.id, entry, key) {
            return Some(direct);
        }
        // A canonical local pose is already decoded. Keep the same alias
        // precedence, userdata constructor and f32 rounding as the JSON path.
        if matches!(key, "CFrame" | "Position" | "Orientation" | "Rotation" | "Size"
            | "AssemblyLinearVelocity" | "AssemblyAngularVelocity") && class_is_a(class, "BasePart")
        {
            if let Some(data) = entry.overlay_data().or_else(|| entry.full_node()?.data.as_deref()) {
                let fields = &data.local_overrides;
                // Clones have the same compact numbers below their writable
                // layer. Never bypass a local write, joint or received field.
                let clone_field = |name: &str| {
                    data.properties.shared().is_some()
                        && entry.projected().is_none()
                        && !fields.contains_key(name)
                        && super::movement::received_joint_property_ref(data, name).is_none()
                };
                let packed_frame = || fields.packed_frame().or_else(|| {
                    clone_field("CFrame").then(|| data.properties.packed_frame()).flatten()
                });
                if key == "CFrame" {
                    if let Some((pos, rot)) = packed_frame() {
                        let cf = super::cframe::CFrameValue::new(pos, rot).to_f32();
                        return Some(super::cframe::new_userdata(lua, cf).map(Value::UserData));
                    }
                } else {
                    let packed = fields.packed_vector(key).or_else(|| {
                        if matches!(key, "Size" | "AssemblyLinearVelocity" | "AssemblyAngularVelocity")
                            && clone_field(key)
                        {
                            return data.properties.packed_vector(key);
                        }
                        if key != "Position" || fields.contains_key(key) {
                            return None;
                        }
                        let (pos, _) = packed_frame()?;
                        (!super::movement::independent_part_alias(Some(data), entry.projected(), key))
                            .then_some(pos)
                    });
                    if let Some([x, y, z]) = packed {
                        return Some(Ok(Value::Vector(mlua::Vector::new(x as f32, y as f32, z as f32))));
                    }
                }
            }
        }
        // A part's Position from its CFrame, as get_property_from_node's
        // alias step gives it when no Position value of its own comes first,
        // without building the JSON in between.
        if key == "Position" && class_is_a(class, "BasePart") {
            if let Some(data) = entry.overlay_data() {
                if let Some(cf) = super::movement::local_alias_frame(data, entry.projected(), key) {
                    let [x, y, z] = super::movement::part_position_from_frame(cf);
                    return Some(Ok(Value::Vector(mlua::Vector::new(x as f32, y as f32, z as f32))));
                }
            }
            if let Some(node) = entry.full_node() {
                if !node.local_overrides.contains_key("Position")
                    && super::movement::received_joint_property(node, "Position").is_none()
                {
                    if let Some(Ok(p)) = super::movement::part_alias_position(node) {
                        return Some(Ok(Value::Vector(mlua::Vector::new(p[0] as f32, p[1] as f32, p[2] as f32))));
                    }
                }
            }
        }
        // A part's CFrame set here is the first value get_property_from_node
        // answers for it (no session, Attachment or Character rule applies):
        // decode it in place instead of copying the JSON first.
        if key == "CFrame" && !class_is_a(class, "Attachment") {
            if let Some(value) = entry.full_node().and_then(|node| node.local_overrides.get("CFrame")) {
                if value.get("$cframe").is_some() {
                    return Some(value_from_json(lua, &ctx, value));
                }
            }
        }
        let json = get_property_from_entry(&world, &this.id, key, entry).ok()?;
        super::reflection::declared(&world, &this.id, class, key, json)
    };
    Some(value_from_json(lua, &ctx, &json))
}

fn member_plans(lua: &Lua) -> Option<mlua::AppDataRef<'_, MemberPlans>> {
    if lua.app_data_ref::<MemberPlans>().is_none() {
        lua.set_app_data(MemberPlans::default());
    }
    lua.app_data_ref::<MemberPlans>()
}

fn remember_instance_method(lua: &Lua, this: &InstanceHandle, key: &str, function: &mlua::Function) {
    // The two fallback spellings a child can shadow are never remembered.
    if matches!(key, "waitForChild" | "getFullName") {
        return;
    }
    let Some(plans) = member_plans(lua) else { return };
    let Ok(ctx) = this.ctx() else { return };
    let Ok(world) = ctx.try_borrow() else { return };
    let Some(class) = world.nodes.class_name(&this.id) else { return };
    if plans.generation.get() != world.member_generation {
        plans.by_class.borrow_mut().clear();
        plans.generation.set(world.member_generation);
    }
    plans
        .by_class
        .borrow_mut()
        .entry(class.into())
        .or_default()
        .insert(key.as_bytes().into(), MemberPlan::Method(function.clone()));
}

/// Called where `__index` is about to read a property the ordinary way.
fn remember_plain_member(lua: &Lua, world: &World, class: &str, raw_key: &str, key: &str, property_key: &str) {
    if raw_key != key
        || key != property_key
        || class == "DataModel"
        || !super::reflection::plain_property(class, key)
    {
        return;
    }
    let Some(plans) = member_plans(lua) else { return };
    if plans.generation.get() != world.member_generation {
        plans.by_class.borrow_mut().clear();
        plans.generation.set(world.member_generation);
    }
    let stub_safe = stub_property_always_answers(world, class, key, key);
    plans
        .by_class
        .borrow_mut()
        .entry(class.into())
        .or_default()
        .insert(key.as_bytes().into(), MemberPlan::Plain { stub_safe });
}

/// Called where `__index` has ruled out every kind of member but a property.
fn remember_child_member(lua: &Lua, world: &World, class: &str, raw_key: &str, key: &str, property_key: &str) {
    if raw_key != key
        || key != property_key
        || class == "DataModel"
        || !super::reflection::no_member(class, key)
    {
        return;
    }
    let Some(plans) = member_plans(lua) else { return };
    if plans.generation.get() != world.member_generation {
        plans.by_class.borrow_mut().clear();
        plans.generation.set(world.member_generation);
    }
    let mut by_class = plans.by_class.borrow_mut();
    let members = by_class.entry(class.into()).or_default();
    // Scripts index children by any name: keep the table bounded.
    if members.len() >= 4096 {
        return;
    }
    let schema_hidden = schema_hides_property(world, class, key);
    members.insert(key.as_bytes().into(), MemberPlan::Child { schema_hidden });
}

/// Whether an executor changed any property's scriptability (setscriptable).
fn scriptability_overridden(lua: &Lua) -> bool {
    type ScriptabilityMap = Rc<RefCell<HashMap<(usize, String, String), bool>>>;
    lua.app_data_ref::<ScriptabilityMap>()
        .is_some_and(|store| !store.borrow().is_empty())
}

fn indexed_by_namecall_bytes(lua: &Lua, key: &[u8]) -> bool {
    unsafe extern "C" {
        fn rove_vm_index_by_namecall(
            state: *mut mlua::ffi::lua_State,
            key: *const std::os::raw::c_char,
            key_len: usize,
        ) -> std::os::raw::c_int;
    }
    // Only reads the call stack of the thread running this callback.
    unsafe { rove_vm_index_by_namecall(lua.current_state_ptr(), key.as_ptr().cast(), key.len()) != 0 }
}

#[allow(dead_code)]
fn indexed_by_namecall(lua: &Lua, key: &str) -> bool {
    unsafe extern "C" {
        fn rove_vm_index_by_namecall(
            state: *mut mlua::ffi::lua_State,
            key: *const std::os::raw::c_char,
            key_len: usize,
        ) -> std::os::raw::c_int;
    }
    // Only reads the call stack of the thread running this callback.
    unsafe { rove_vm_index_by_namecall(lua.current_state_ptr(), key.as_ptr().cast(), key.len()) != 0 }
}

/// What the pinned API dump says about a script writing `raw_key` (or its canonical
/// `key`) on `class`, across the class chain. It depends only on the static API
/// tables, so it is remembered per (class, raw_key, key): every script property write
/// used to walk the chain four times with two binary searches per class (~8% of the
/// script thread in a game writing properties every frame).
#[derive(Clone, Copy)]
struct AssignmentApiInfo {
    declared: bool,
    assignable: bool,
    read_only: bool,
    property_type: Option<(&'static str, &'static str)>,
}

fn assignment_api_info_uncached(class: &str, raw_key: &str, key: &str) -> AssignmentApiInfo {
    use super::enums::{api_declares, api_member_kind, api_property_type};
    let chain = class_chain(class);
    let keys = [raw_key, key];
    AssignmentApiInfo {
        declared: chain.iter().any(|c| keys.iter().any(|k| api_declares(c, k))),
        assignable: chain.iter().any(|c| {
            keys.iter()
                .any(|k| matches!(api_member_kind(c, k), Some("Property" | "ReadOnly" | "Callback")))
        }),
        read_only: chain
            .iter()
            .any(|c| keys.iter().any(|k| api_member_kind(c, k) == Some("ReadOnly"))),
        property_type: chain.iter().find_map(|c| api_property_type(c, key)),
    }
}

fn assignment_api_info(class: &str, raw_key: &str, key: &str) -> AssignmentApiInfo {
    // Asked on every script write: hashed with foldhash, not SipHash.
    type Names<V> = HashMap<Box<str>, V, foldhash::fast::FixedState>;
    type ByKey = Names<AssignmentApiInfo>;
    thread_local! {
        static CACHE: RefCell<(usize, Names<Names<ByKey>>)> = RefCell::default();
    }
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(info) = cache.1.get(class).and_then(|m| m.get(raw_key)).and_then(|m| m.get(key)) {
            return *info;
        }
        let info = assignment_api_info_uncached(class, raw_key, key);
        // Names come from scripts; keep the table bounded.
        if cache.0 >= 8192 {
            *cache = Default::default();
        }
        cache.0 += 1;
        cache
            .1
            .entry(class.into())
            .or_default()
            .entry(raw_key.into())
            .or_default()
            .insert(key.into(), info);
        info
    })
}

fn check_roblox_assignment(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    class: &str,
    raw_key: &str,
    key: &str,
    value: Value,
) -> mlua::Result<Option<Value>> {
    // Script writes only: a name starting with "__" is no more a member than any
    // other undeclared name (Roblox, checked: `frame.__window = 1` fails with
    // "__window is not a valid member of Frame"). Rove's own "__" properties are
    // set from Rust, not through here.
    if !super::enums::api_known() {
        return Ok(Some(value));
    }
    let info = assignment_api_info(class, raw_key, key);
    // Roblox (checked): a property its API marks not scriptable is no member for a
    // script's write either, and a secured one needs its capability.
    if info.declared
        && super::reflection::not_scriptable(class, key)
        && !super::instance_helpers::made_scriptable(lua, ctx, id, key)
    {
        let world = ctx.borrow();
        let name = instance_full_name(&world, id).unwrap_or_else(|_| class.to_owned());
        return Err(mlua::Error::RuntimeError(format!(
            "{raw_key} is not a valid member of {class} \"{name}\""
        )));
    }
    // Roblox (checked): a method or event is no member a script can assign
    // (`part.Destroy = f` is "Destroy is not a valid member of Part \"Part\"").
    if info.declared && !info.assignable {
        let world = ctx.borrow();
        let name = instance_full_name(&world, id).unwrap_or_else(|_| class.to_owned());
        return Err(mlua::Error::RuntimeError(format!(
            "{raw_key} is not a valid member of {class} \"{name}\""
        )));
    }
    super::reflection::check_property_write(lua, class, key)?;
    // Roblox (checked): `part.Mass = 1` is "Unable to assign property Mass.
    // Property is read only", named as the script wrote it.
    if info.read_only {
        return Err(mlua::Error::RuntimeError(format!(
            "Unable to assign property {raw_key}. Property is read only"
        )));
    }
    if !info.declared {
        // Rove-registered members (compat setters) count as known.
        let world = ctx.borrow();
        if world.setters.contains_key(key) || world.keyed_setters.contains_key(key) {
            return Ok(Some(value));
        }
        let name = instance_full_name(&world, id).unwrap_or_else(|_| class.to_owned());
        return Err(mlua::Error::RuntimeError(format!(
            "{raw_key} is not a valid member of {class} \"{name}\""
        )));
    }
    let Some((category, expected)) = info.property_type else {
        return Ok(Some(value));
    };
    let Some(stored) = assign_declared_type(lua, ctx, id, class, raw_key, key, category, expected, value)?
    else {
        return Ok(None);
    };
    // Roblox (real 0.751 client): some properties check and convert a write, then
    // drop or rewrite it (Terrain's CFrame and Size, a part's FormFactor, a part's
    // CollisionGroup = "", a Decal's asset URL).
    super::write_rules::finish(lua, class, raw_key, key, stored)
}

/// Another member of an instance, as a script reads it (for write rules bounded by one).
fn current_member(lua: &Lua, ctx: &WorldRef, id: &str, name: &str) -> Option<Value> {
    let Value::UserData(object) = instance(lua, ctx, id).ok()? else {
        return None;
    };
    object.get::<Value>(name).ok()
}

/// Converts an assigned value to a property's declared type the way Roblox does, so every
/// class gets the same rules (all checked on a Roblox server):
/// - bool: truthiness (`nil` and `false` give false, anything else true).
/// - float, double, int, int64: numbers and numeric strings (`"0x10"`, `" 3 "`) convert;
///   anything else becomes 0 with the warning `value of type nil cannot be converted to
///   a number`. Each property then stores the number as `write_rules` measured on a
///   real 0.751 client: float32 rounding, saturating int conversions, per-property
///   bounds, and writes the real client ignores (`None`).
/// - string: a number becomes its text; anything else fails with
///   `Unable to assign property Name. string expected, got nil`.
/// - ContentId takes strings and numbers only, Content only a Content value.
/// - enums: see `enums::assign_enum_property`.
/// - Instance references: nil or an instance of the declared class; another class fails
///   with `Expected BasePart got Folder for Weld.Part0.`, a non-instance with
///   `Unable to assign property Part0. BasePart expected, got number` (`Parent` instead
///   reports `invalid argument #3 (Instance expected, got number)`).
/// - other data types: that exact type (`CFrame` is named `CoordinateFrame` and `Rect`
///   `Rect2D` in the message); PhysicalProperties also takes nil. `write_rules::data_type`
///   then applies the real client's per-property limits (a part's Color is stored as
///   8-bit channels, its Size within 0.001..2048).
/// Messages name the property as the script wrote it (`raw_key`).
fn assign_declared_type(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    class: &str,
    raw_key: &str,
    key: &str,
    category: &str,
    expected: &str,
    value: Value,
) -> mlua::Result<Option<Value>> {
    // Roblox (checked on a real 0.751 client): messages name the property as the
    // script wrote it (`part.brickColor = nil` fails with "Unable to assign property
    // brickColor. BrickColor expected, got nil").
    let mismatch = |expected: &str, value: &Value| {
        mlua::Error::RuntimeError(format!(
            "Unable to assign property {raw_key}. {expected} expected, got {}",
            luau_typeof(lua, value)
        ))
    };
    match (category, expected) {
        ("Primitive", "bool") => Ok(Some(Value::Boolean(!matches!(value, Value::Nil | Value::Boolean(false))))),
        ("Primitive", "float" | "double" | "int" | "int64") => {
            let number = match &value {
                Value::Integer(i) => Some(*i as f64),
                Value::Number(n) => Some(*n),
                Value::String(_) => lua.coerce_number(value.clone())?,
                _ => None,
            };
            let number = match number {
                Some(number) => number,
                None => {
                    let text = format!(
                        "value of type {} cannot be converted to a number",
                        luau_typeof(lua, &value)
                    );
                    super::source_helpers::engine_warning(lua, ctx, &text)?;
                    0.0
                }
            };
            let mut read = |name: &str| -> Option<Json> {
                super::values::to_json(lua, &current_member(lua, ctx, id, name)?).ok()
            };
            match super::write_rules::apply(class, key, expected, number, &mut read) {
                super::write_rules::Outcome::Store(number) => Ok(Some(Value::Number(number))),
                super::write_rules::Outcome::Keep => Ok(None),
                super::write_rules::Outcome::Fail(message) => Err(mlua::Error::RuntimeError(message)),
            }
        }
        // A 0.751 client sets a string or ContentId property from the Lua
        // value's C string (`sub_1014543F8`): `sub_101441634` refuses a string
        // of 200000 bytes or more, then `std::string(const char*)` ends the
        // text at its first NUL, as Name does.
        ("Primitive", "string") | ("DataType", "ContentId") => match &value {
            Value::String(text) => {
                let bytes = text.as_bytes();
                if bytes.len() >= 200_000 {
                    return Err(mlua::Error::RuntimeError(format!(
                        "Unable to assign property {raw_key}. Provided string length ({}) is greater than or equal to max length (200000)",
                        bytes.len()
                    )));
                }
                match bytes.iter().position(|&b| b == 0) {
                    Some(end) => Ok(Some(Value::String(lua.create_string(&bytes[..end])?))),
                    None => Ok(Some(value)),
                }
            }
            Value::Integer(_) | Value::Number(_) => Ok(Some(
                lua.coerce_string(value.clone())?
                    .map(Value::String)
                    .unwrap_or(value),
            )),
            _ => Err(mismatch(expected, &value)),
        },
        ("DataType", "ProtectedString") => match &value {
            Value::String(_) => Ok(Some(value)),
            Value::Integer(_) | Value::Number(_) => Ok(Some(
                lua.coerce_string(value.clone())?
                    .map(Value::String)
                    .unwrap_or(value),
            )),
            _ => Err(mismatch(expected, &value)),
        },
        ("Enum", enum_name) => Ok(Some(
            super::enums::assign_enum_property(lua, enum_name, raw_key, &value)?
                .map(Value::UserData)
                .unwrap_or(value),
        )),
        ("Class", expected_class) => {
            if value.is_nil() {
                return Ok(Some(value));
            }
            if !is_value_of_type(lua, &value, "Instance") {
                if key == "Parent" {
                    return Err(mlua::Error::RuntimeError(format!(
                        "invalid argument #3 (Instance expected, got {})",
                        luau_typeof(lua, &value)
                    )));
                }
                return Err(mismatch(expected_class, &value));
            }
            let given = instance_id(&value).and_then(|other| {
                let world = ctx.borrow();
                world.nodes.class_name(&other).map(ToOwned::to_owned)
            });
            match given {
                Some(given) if !class_is_a(&given, expected_class) => Err(mlua::Error::RuntimeError(format!(
                    "Expected {expected_class} got {given} for {class}.{raw_key}."
                ))),
                _ => Ok(Some(value)),
            }
        }
        ("DataType", "PhysicalProperties") if value.is_nil() => Ok(Some(value)),
        (
            "DataType",
            "Vector3" | "Vector2" | "CFrame" | "UDim" | "UDim2" | "Color3" | "BrickColor" | "Rect"
            | "NumberRange" | "NumberSequence" | "ColorSequence" | "Ray" | "Faces" | "Axes" | "Font"
            | "PhysicalProperties" | "Content" | "SecurityCapabilities",
        ) => {
            if is_value_of_type(lua, &value, expected) {
                let mut read = |name: &str| current_member(lua, ctx, id, name);
                return super::write_rules::data_type(lua, class, key, value, &mut read);
            }
            let named = match expected {
                "CFrame" => "CoordinateFrame",
                "Rect" => "Rect2D",
                other => other,
            };
            Err(mismatch(named, &value))
        }
        _ => Ok(Some(value)),
    }
}

/// Text and asset properties (string, ContentId, Content) take values as Roblox does: a
/// number becomes its text, a Content value is taken as is, and anything else fails with
/// `Unable to assign property Image. ContentId expected, got nil`, leaving the old value.
/// Storing them instead made later reads return nil, which Roblox never does (MM2 sets a
/// vote icon's Image to nil, which broke saving the place).
pub(crate) fn coerce_text_assignment(lua: &Lua, class: &str, key: &str, value: Value) -> mlua::Result<Value> {
    if !super::enums::api_known() || key.starts_with("__") {
        return Ok(value);
    }
    let chain = class_chain(class);
    let Some((category, expected)) = chain.iter().find_map(|c| super::enums::api_property_type(c, key)) else {
        return Ok(value);
    };
    let text = matches!((category, expected), ("Primitive", "string") | ("DataType", "ContentId"));
    if !text && (category, expected) != ("DataType", "Content") {
        return Ok(value);
    }
    let actual = luau_typeof(lua, &value);
    match &value {
        Value::String(_) => Ok(value),
        Value::Integer(_) | Value::Number(_) if text => {
            let tostring: mlua::Function = lua.globals().get("tostring")?;
            Ok(Value::String(tostring.call::<mlua::LuaString>(value)?))
        }
        Value::UserData(_) if is_value_of_type(lua, &value, "Content") => Ok(value),
        _ => Err(mlua::Error::RuntimeError(format!(
            "Unable to assign property {key}. {expected} expected, got {actual}"
        ))),
    }
}

/// Luau's typeof: the __type of userdata, else the basic type name.
pub(crate) fn luau_typeof(lua: &Lua, value: &Value) -> String {
    match value {
        Value::Vector(_) => "Vector3".into(),
        Value::Integer(_) => "number".into(),
        Value::UserData(ud) => ud
            .metatable()
            .ok()
            .and_then(|mt| mt.get::<String>("__type").ok())
            .unwrap_or_else(|| "userdata".into()),
        other => {
            let _ = lua;
            other.type_name().to_owned()
        }
    }
}

/// Whether `value` is a `type_name` for a property that takes exactly that type:
/// its typeof, and for a userdata also what it was made as. A script can give
/// any value another type's metatable (setrawmetatable): a Color3 wearing
/// UDim2's reads as a UDim2 but still holds a Color3, which the property would
/// store as one. Roblox reads a userdata by what it is and refuses it.
fn is_value_of_type(lua: &Lua, value: &Value, type_name: &str) -> bool {
    luau_typeof(lua, value) == type_name
        && match value {
            Value::UserData(ud) => ud.rove_typeof_is_own(),
            _ => true,
        }
}


/// Whether `id` is the DataModel or one of its descendants (an instance parented
/// to nil, or inside a tree that is, is not).
pub(crate) fn in_data_model(world: &World, id: &str) -> bool {
    let mut cursor = std::borrow::Cow::Borrowed(id);
    for _ in 0..4096 {
        match world.nodes.live_parent_str(&cursor) {
            Some(parent) => cursor = parent,
            None => return world.nodes.class_name(&cursor) == Some("DataModel"),
        }
    }
    false
}

/// Optional call coverage in unit tests, independent of the surface probe.
/// Count the receiving class, not just the base class declaring a method.
/// Never log values. Successful returns and expected refusals both count.
#[cfg(test)]
pub(super) fn note_dispatch(ctx: &WorldRef, id: &str, name: &str) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("ROVE_TEST_METHOD_CALLS").is_some()) {
        return;
    }
    thread_local! {
        static CALLED: RefCell<std::collections::HashSet<(String,String)>> = RefCell::new(Default::default());
    }
    let world = ctx.borrow();
    let Some(class) = world.nodes.class_name(id) else { return };
    if CALLED.with(|s| s.borrow_mut().insert((class.into(),name.into()))) {
        let current = std::thread::current();
        eprintln!("ROVE_METHOD_CALL {}.{} {}", class, name, current.name().unwrap_or("test"));
    }
}

#[cfg(test)]
mod assignment_api_info_tests {
    use super::*;

    #[test]
    fn remembered_assignment_checks_match_the_api_walk() {
        let cases = [
            ("Part", "Anchored", "Anchored"),
            ("Part", "Mass", "Mass"),
            ("Part", "Destroy", "Destroy"),
            ("Part", "Touched", "Touched"),
            ("Part", "NotAMember", "NotAMember"),
            ("Part", "position", "Position"),
            ("MeshPart", "Size", "Size"),
            ("Frame", "__window", "__window"),
            ("BindableFunction", "OnInvoke", "OnInvoke"),
            ("NoSuchClass", "Name", "Name"),
        ];
        for _ in 0..2 {
            for (class, raw_key, key) in cases {
                let cached = assignment_api_info(class, raw_key, key);
                let direct = assignment_api_info_uncached(class, raw_key, key);
                assert_eq!(
                    (cached.declared, cached.assignable, cached.read_only, cached.property_type),
                    (direct.declared, direct.assignable, direct.read_only, direct.property_type),
                    "{class}.{raw_key}"
                );
            }
        }
        let mass = assignment_api_info("Part", "Mass", "Mass");
        assert!(mass.declared && mass.read_only);
        let destroy = assignment_api_info("Part", "Destroy", "Destroy");
        assert!(destroy.declared && !destroy.assignable);
        assert!(!assignment_api_info("Part", "NotAMember", "NotAMember").declared);
        assert!(assignment_api_info("Part", "Anchored", "Anchored").property_type.is_some());
    }
}

