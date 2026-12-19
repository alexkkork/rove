//! Rust-owned world and Luau Instance handles.
//!
//! Server supplied state stays in the canonical projected world. Each `Node`
//! retains at most a projected per-record handle; only client-local writes are
//! copied into `local_overrides`.

use crate::engine_world_projection::ProjectedNode;
use crate::engine_world_view::SharedProjectedWorldView;
use hashbrown::{Equivalent, HashMap as RawHashMap};
use mlua::{
    AnyUserData, IntoLua, Lua, MetaMethod, MultiValue, ObjectLike, Thread, UserData,
    UserDataFields, UserDataMethods, Value,
};
use rove_client_core::property_storage::ColdBytes;
use rove_client_core::world::ReadOnlyField;
use super::arg_cast::{RBool, RObject, RString};
use serde_json::{json, Map as JsonMap, Value as Json};
use std::collections::hash_map::RandomState;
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
    apply_pose_batch, apply_pose_command, pose_events, PoseWrite, EXPLICIT_PIVOT,
};
#[path = "world_frame_poses.rs"]
mod world_frame_poses;
pub(crate) use world_frame_poses::{
    apply_animated_transforms, apply_simulated_parts, expand_frame_poses, internal_frame, FramePose,
};
#[path = "world_model_scale.rs"]
mod world_model_scale;
pub(crate) use world_model_scale::{apply_scale_batch, commit_mesh};
#[path = "world_nodes.rs"]
mod world_nodes;
#[path = "world_snapshot_meta.rs"]
pub mod world_snapshot_meta;
pub use world_snapshot_meta::SnapshotMeta;
pub use world_nodes::NodeMap;
pub(crate) use world_nodes::{HeaderMark, SyncCursor};
#[path = "world_data.rs"]
mod world_data;
pub use world_data::NodeData;
#[path = "world_globals.rs"]
mod world_globals;

pub type WorldRef = Rc<RefCell<World>>;
type InstanceHandleWaiters = Rc<RefCell<InstanceHandleWaitState>>;
#[derive(Default)]
struct InstanceHandleWaitState {
    next_id: u64,
    pending: Vec<InstanceHandleWaiter>,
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

pub struct World {
    pub nodes: NodeMap,
    /// Live reception tolerates updates for nodes skipped on the wire.
    pub tolerate_unknown_sets: bool,
    /// Sets that arrived before their node; replayed once it exists.
    pending_sets: Vec<Json>,
    pub services: HashMap<String, String>,
    /// Snapshot metadata; large catalogs are shared with Actor forks.
    pub snapshot: SnapshotMeta,
    pub(crate) camera_state: super::camera::CameraState,
    pub(crate) scale_state: super::movement::ScaleState,
    pub(crate) material_history: super::material_history::MaterialHistory,
    pub(crate) assembly_history: super::assembly_history::AssemblyHistory,
    pub(crate) curve_state: super::curves::CurveState,
    pub(super) assets: super::editable::Assets,
    pub(super) visuals: super::visual_effects::Preview,
    pub(super) scrolling: super::gui::momentum::State,
    pub(super) pointer: super::gui::interaction::Pointer,
    pub(super) fingers: super::playback::finger_controls::State,
    /// Per-world only. An Actor fork can have a different receipt order.
    pub(super) preview_parts: RefCell<Option<Box<super::gui::PartOrder>>>,
    /// StyleRule values, rule lists and the styles applied to GuiObjects.
    pub(crate) styling: super::styling::StyleStore,
    pub sequence: u64,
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
    /// Changes only when Actor runnable-source admission inputs change.
    pub(crate) actor_runnable_revision: u64,
    /// Root topology revision last merged into this Actor fork.
    actor_last_root_topology_revision: Option<u64>,
    pub(crate) script_catalog_generation: Arc<()>,
    /// Admitted script code by network id. Shared (not copied) with VM and
    /// Actor forks; replaced copy-on-write when scripts change.
    pub(crate) script_catalog: ScriptCatalog,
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
    let mut current: Option<std::borrow::Cow<'_, str>> = Some(std::borrow::Cow::Borrowed(instance_id));
    let mut seen = 0usize;

    while let Some(id) = current {
        let Some(entry) = world.nodes.entry(id.as_ref()) else {
            break;
        };
        let class_name = entry.class_name();
        // game is the container, not part of a descendant's full name.
        if class_name == "DataModel" && id.as_ref() != instance_id {
            break;
        }
        names.push(entry.header_name());
        if class_name == "DataModel" {
            break;
        }
        current = entry.parent_str();
        seen += 1;
        if seen > 400_000 {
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
    /// The first child of `parent` named `name`, as FindFirstChild finds it.
    pub(crate) fn first_child_named(&self, parent: &str, name: &str) -> Option<String> {
        self.nodes.child_named(parent, name, &self.node_order)
    }
    pub(crate) fn first_child_of_class(&self, parent: &str, class: &str) -> Option<String> {
        self.nodes.first_matching_child(parent, &self.node_order, |entry| entry.class_name() == class)
    }
    pub(crate) fn header_order_from(&self, start: usize) -> impl Iterator<Item = &str> {
        self.node_order[start.min(self.node_order.len())..].iter().map(AsRef::as_ref)
    }
    pub(crate) fn header_order_shared_from(&self, start: usize) -> impl Iterator<Item = &Arc<str>> {
        self.node_order[start.min(self.node_order.len())..].iter()
    }
    pub(crate) fn header_order(&self) -> impl Iterator<Item = &str> {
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
        super::clone_cache::note_forgotten(gone.len());
        let gone: std::collections::HashSet<&str, foldhash::fast::RandomState> =
            gone.into_iter().collect();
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

    pub(super) fn record_order(&mut self, id: &str) {
        self.node_order
            .push(self.nodes.shared_id(id).unwrap_or_else(|| Arc::from(id)));
    }

    /// Fork the current instance graph for a separate Luau state. Projected
    /// nodes keep only their individual shared record handles; VM registries,
    /// hook tables, effects, and the parent WorldView owner are not shared.
    pub fn fork_for_vm(&self) -> World {
        World {
            nodes: self.nodes.clone(),
            tolerate_unknown_sets: self.tolerate_unknown_sets,
            pending_sets: self.pending_sets.clone(),
            services: self.services.clone(),
            snapshot: self.snapshot.clone(),
            camera_state: self.camera_state.fork_for_vm(),
            scale_state: self.scale_state.clone(),
            material_history: self.material_history.clone(),
            assembly_history: self.assembly_history.clone(),
            curve_state: self.curve_state.clone(),
            assets: self.assets.clone(),
            visuals: self.visuals.clone(),
            scrolling: Default::default(),
            pointer: Default::default(),
            fingers: self.fingers.clone(),
            preview_parts: Default::default(),
            styling: self.styling.clone(),
            sequence: self.sequence,
            joint_topology_revision: self.joint_topology_revision,
            joint_dirty: Default::default(),
            actor_runnable_revision: self.actor_runnable_revision,
            actor_last_root_topology_revision: self.actor_last_root_topology_revision,
            script_catalog_generation: self.script_catalog_generation.clone(),
            script_catalog: self.script_catalog.clone(),
            character_lookup: std::cell::RefCell::new(CharacterLookups::default()),
            ray_cache: Default::default(),
            received_removal_topology: false,
            received_removal_runnable: false,
            variant_order: Default::default(),
            actor_sync_stamp: None,
            actor_sync: None,
            snapshot_revision: 0,
            actor_root_joint_cursor: None,
            lightweight_assets: self.lightweight_assets,
            effects: JsonMap::new(),
            frame_poses: None,
            focused_textbox: self.focused_textbox.clone(),
            focused_text: self.focused_text.clone(),
            focused_text_revision: self.focused_text_revision,
            focused_editor_revision: self.focused_editor_revision,
            focused_cursor: self.focused_cursor,
            focused_anchor: self.focused_anchor,
            methods: RawHashMap::with_hasher(RandomState::new()),
            method_names: hashbrown::HashSet::with_hasher(RandomState::new()),
            getters: RawHashMap::with_hasher(RandomState::new()),
            keyed_getters: RawHashMap::with_hasher(RandomState::new()),
            member_generation: 0,
            setters: RawHashMap::with_hasher(RandomState::new()),
            keyed_setters: RawHashMap::with_hasher(RandomState::new()),
            local_namespace: self.local_namespace.clone(),
            next_local_id: self.next_local_id,
            node_order: self.node_order.clone(),
            order_epoch: self.order_epoch,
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
        if !unchanged {
            // Usually only the instances either side changed since the last
            // refresh need merging; otherwise rebuild from root in full.
            let incremental = self
                .actor_sync
                .take()
                .and_then(|state| self.merge_root_changes(root, state));
            match incremental {
                Some(ids) => merge_topology_ids = ids,
                None => topology_merge_changed = self.merge_root_nodes(root),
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
        for actor_node in self.nodes.materialized_values() {
            let id = &actor_node.id;
            if !root.nodes.contains_key(id) || actor_node.local_overrides.is_empty() {
                continue;
            }
            // Root's own record (shared, or an older copy of root's overrides)
            // needs no overlay: copying it would give every Actor a private copy
            // of every instance root's scripts made or changed.
            if self.nodes.same_entry(id, &root.nodes)
                || root.nodes.peek(id).is_some_and(|root_node| actor_overlay_is_noop(root_node, actor_node))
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
    fn merge_root_changes(&mut self, root: &World, mut state: Box<ActorSyncState>) -> Option<Vec<Box<str>>> {
        if state.root_uid != root.uid
            || state.root_order_epoch != root.order_epoch
            || root.node_order.len() < state.root_order_len
            || state.own_order_epoch != self.order_epoch
            || self.node_order.len() < state.own_order_len
            || state.entries > ActorSyncState::MAX_ENTRIES.max(self.nodes.len())
        {
            return None;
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
        if !root.nodes.changes_since(state.root_cursor, &mut note)
            || !self.nodes.changes_since(state.own_cursor, &mut note)
        {
            return None;
        }
        // Past this, copying root's map costs less than merging record by record.
        if changed.len() > 4_096usize.max(self.nodes.len() / 4) {
            return None;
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
        Some(topology_ids)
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
            pending_sets: Vec::new(),
            services: HashMap::new(),
            snapshot: SnapshotMeta::default(),
            camera_state: super::camera::CameraState::default(),
            scale_state: super::movement::ScaleState::default(),
            material_history: super::material_history::MaterialHistory::default(),
            assembly_history: super::assembly_history::AssemblyHistory::default(),
            curve_state: super::curves::CurveState::default(),
            assets: Default::default(),
            visuals: Default::default(),
            scrolling: Default::default(),
            pointer: Default::default(),
            fingers: Default::default(),
            preview_parts: Default::default(),
            styling: Default::default(),
            sequence,
            joint_topology_revision: 0,
            joint_dirty: Default::default(),
            actor_runnable_revision: 0,
            actor_last_root_topology_revision: None,
            script_catalog_generation: Arc::new(()),
            script_catalog: Arc::new(HashMap::new()),
            character_lookup: std::cell::RefCell::new(CharacterLookups::default()),
            ray_cache: Default::default(),
            received_removal_topology: false,
            received_removal_runnable: false,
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
            frame_poses: None,
            focused_textbox: None,
            focused_text: String::new(),
            focused_text_revision: 0,
            focused_editor_revision: 0,
            focused_cursor: 0,
            focused_anchor: 0,
            methods: RawHashMap::with_hasher(RandomState::new()),
            method_names: hashbrown::HashSet::with_hasher(RandomState::new()),
            getters: RawHashMap::with_hasher(RandomState::new()),
            keyed_getters: RawHashMap::with_hasher(RandomState::new()),
            member_generation: 0,
            setters: RawHashMap::with_hasher(RandomState::new()),
            keyed_setters: RawHashMap::with_hasher(RandomState::new()),
            local_namespace: "local".into(),
            next_local_id: 1,
            node_order: Vec::with_capacity(node_count),
            order_epoch: 0,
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
            let name = match obj.get("name").and_then(Json::as_str) {
                Some(name) => name.to_owned(),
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
            let attributes_known = obj
                .get("attributes_known")
                .and_then(Json::as_bool)
                .unwrap_or(obj.contains_key("attributes"));
            let attributes = obj
                .get("attributes")
                .and_then(Json::as_object)
                .cloned()
                .unwrap_or_default();
            let revisions = revisions_from_json(obj.get("property_revisions"));
            let mut properties = if projected.is_some() {
                JsonMap::new()
            } else {
                obj.get("properties")
                    .and_then(Json::as_object)
                    .cloned()
                    .unwrap_or_default()
            };
            if projected.is_none() {
                received_complete_create_defaults(obj, &class_name, &mut properties);
            }
            let collection_tags = obj
                .get("collection_tags")
                .and_then(Json::as_array)
                .map(|v| {
                    v.iter()
                        .filter_map(Json::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let collection_tags_known = obj
                .get("collection_tags_known")
                .and_then(Json::as_bool)
                .unwrap_or(obj.contains_key("collection_tags"));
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
                .pack(),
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
            let id = "__world_snapshot_datamodel__".to_owned();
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
        let game_id = world
            .nodes
            .matching_class_ids(|class| class == "DataModel")
            .next()
            .map(str::to_owned)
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
        Ok(world)
    }

    pub fn apply_delta(
        &mut self,
        delta: &Json,
        shared: Option<&SharedProjectedWorldView>,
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
        let removals = |action: &Json| {
            action["sequence"].as_u64().unwrap_or(0) > before_sequence
                && matches!(action["kind"].as_str(), Some("remove" | "destroy"))
        };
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
        let before_catalog = self.script_catalog.clone();
        if let Some(root) = delta.as_object() {
            for key in root.keys() {
                if !matches!(key.as_str(), "actions" | "sequence" | "version" | "delta" | "script_sources") {
                    before_metadata.push((key.clone(), self.snapshot.get(key).cloned()));
                }
            }
        }
        if let Err(error) =
            self.apply_delta_in_place(delta, shared, &mut before_nodes, &mut before_services)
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
            || delta.get("initial_replication_complete").is_some()
            || delta.get("replicated_first_complete").is_some()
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
        for id in before_nodes.keys() {
            if self.assets.active() {
                super::editable::Assets::reconcile(self, id);
            }
            self.nodes.compact_destroyed(id);
        }
        Ok(())
    }

    /// Whether this client simulates the part itself: part of its own
    /// character, or owned by the same network peer as its character's root.
    fn simulates_locally(&self, id: &str) -> bool {
        let Some(char_id) = self
            .snapshot
            .get("local_player")
            .and_then(Json::as_str)
            .and_then(|player| self.nodes.get(player))
            .and_then(|player| node_property(player, "Character"))
            .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
        else {
            return false;
        };
        let mut current = Some(id.to_owned());
        for _ in 0..64 {
            match current {
                Some(ref c) if *c == char_id => return true,
                Some(c) => current = self.nodes.live_parent(&c),
                None => break,
            }
        }
        let peer = |id: &str| {
            self.nodes
                .get(id)
                .and_then(|n| node_property(n, "NetworkOwnerV3"))
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|n| n.fract() == 0.0 && *n >= 0.0).map(|n| n as u64)))
        };
        // The child index's lookup: listing the character's children by
        // walking every record ran for each received ReplicationPV (a full
        // pass over the world per pose in MM2).
        let own = self
            .first_child_named(&char_id, "HumanoidRootPart")
            .and_then(|root| peer(&root));
        own.is_some_and(|own| own >= 4 && peer(id) == Some(own))
    }

    fn apply_delta_in_place(
        &mut self,
        delta: &Json,
        shared: Option<&SharedProjectedWorldView>,
        before_nodes: &mut HashMap<String, world_nodes::SavedEntry>,
        before_services: &mut Option<HashMap<String, String>>,
    ) -> Result<(), String> {
        let root = delta.as_object().ok_or("world delta must be an object")?;
        let display = super::camera::display_update(root)?;
        // Replay sets whose node has since arrived.
        if self.tolerate_unknown_sets && !self.pending_sets.is_empty() {
            let pending = std::mem::take(&mut self.pending_sets);
            let mut still_missing = Vec::new();
            for action in pending {
                let Some(id) = action.get("id").and_then(Json::as_str) else { continue };
                if self.nodes.contains_key(id) {
                    let fields = action.get("fields").and_then(Json::as_object).cloned()
                        .unwrap_or_default();
                    if let Some(node) = self.nodes.get_mut(id) {
                        for (key, value) in fields {
                            if key == "Parent" {
                                node.parent = ref_id(&value);
                            } else if key == "Name" {
                                if let Some(name) = value.as_str() {
                                    node.name = name.to_owned();
                                }
                            } else {
                                node.properties.insert(key, value);
                            }
                        }
                    }
                } else {
                    still_missing.push(action);
                }
            }
            self.pending_sets = still_missing;
        }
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
                    let name_str = record
                        .get("name")
                        .and_then(Json::as_str)
                        .unwrap_or(class_str);
                    let parent_str = record.get("parent").and_then(Json::as_str);
                    let projected = shared.and_then(|v| v.lookup_node(id_str));
                    let attributes_known = record
                        .get("attributes_known")
                        .and_then(Json::as_bool)
                        .unwrap_or(false);
                    let collection_tags_known = record
                        .get("collection_tags_known")
                        .and_then(Json::as_bool)
                        .unwrap_or(false);
                    let attrs_empty = record
                        .get("attributes")
                        .and_then(Json::as_object)
                        .is_none_or(JsonMap::is_empty);
                    let revs_empty = record
                        .get("property_revisions")
                        .and_then(Json::as_object)
                        .is_none_or(JsonMap::is_empty);
                    let tags_empty = record
                        .get("collection_tags")
                        .and_then(Json::as_array)
                        .is_none_or(Vec::is_empty);

                    let is_new = !self.nodes.contains_key(id_str);
                    remember_node(&self.nodes, before_nodes, id_str);

                    if let Some(projected_node) = projected.as_ref().filter(|p| {
                        attrs_empty
                            && revs_empty
                            && tags_empty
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
                    let parent = parent_str.map(ToOwned::to_owned);
                    let mut properties = if projected.is_some() {
                        JsonMap::new()
                    } else {
                        record
                            .get("properties")
                            .and_then(Json::as_object)
                            .cloned()
                            .unwrap_or_default()
                    };
                    if projected.is_none() {
                        received_complete_create_defaults(record, &class_name, &mut properties);
                    }
                    let revisions = revisions_from_json(record.get("property_revisions"));
                    let collection_tags = record
                        .get("collection_tags")
                        .and_then(Json::as_array)
                        .map(|v| {
                            v.iter()
                                .filter_map(Json::as_str)
                                .map(ToOwned::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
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
                            attributes: record
                                .get("attributes")
                                .and_then(Json::as_object)
                                .cloned()
                                .unwrap_or_default()
                                .into(),
                            revisions,
                            local_revision: 0,
                            collection_tags,
                        }
                        .pack(),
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

                    if !self.nodes.contains_key(&id) {
                        if self.tolerate_unknown_sets {
                            if self.pending_sets.len() >= 20_000 {
                                self.pending_sets.remove(0);
                            }
                            self.pending_sets.push(Json::Object(a.clone()));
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
                                                self.nodes.update_stub_projected(&id, proj.clone(), visual_only);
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
                    let node = if visual_only {
                        self.nodes.visual_node_mut(&id)
                    } else {
                        self.nodes.get_mut(&id)
                    }.unwrap();
                    super::movement::clear_received_attachment_overrides(
                        node,
                        fields,
                        action_sequence,
                    )?;
                    super::movement::remember_received_motor(node, fields, action_sequence);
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
                                node.revisions.remove(key);
                            }
                            compact_node_data(node);
                        } else {
                            node.properties.insert(key.clone(), value.clone());
                            node.revisions.insert(key.clone(), action_sequence);
                        }
                    }
                    if let Some(snapshot) = a.get("attribute_snapshot") {
                        let attrs = snapshot
                            .get("attributes")
                            .and_then(Json::as_object)
                            .ok_or("attribute snapshot values must be an object")?;
                        if attrs.len() > 1024 {
                            return Err("attribute count limit exceeded".into());
                        }
                        let known = snapshot
                            .get("attributes_known")
                            .and_then(Json::as_bool)
                            .ok_or("attribute snapshot known flag is missing")?;
                        if !attrs.is_empty()
                            || node.data.is_some()
                            || projected_has_non_empty_metadata(node.projected.as_ref())
                        {
                            node.attributes = attrs.clone().into();
                        }
                        node.attributes_known = known;
                    }
                    if let Some(snapshot) = a.get("tag_snapshot") {
                        let tags = snapshot
                            .get("collection_tags")
                            .and_then(Json::as_array)
                            .ok_or("collection tag snapshot values must be an array")?;
                        let known = snapshot
                            .get("collection_tags_known")
                            .and_then(Json::as_bool)
                            .unwrap_or(true);
                        let validated = validate_tags(tags, known)?;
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
                    if !self.nodes.contains_key(&id) {
                        // Like a property set: live reception skips updates for instances
                        // it was never sent, instead of ending the whole session.
                        if self.tolerate_unknown_sets {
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
                            self.nodes.update_stub_projected(&id, proj.clone(), false);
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
                        node.attributes.insert(key, value);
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
                    if !self.nodes.contains_key(&id) {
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
                    let mut pending = roots;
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
                    for id in selected {
                        remember_node(&self.nodes, before_nodes, &id);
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
                        let game_id = self
                            .nodes
                            .matching_class_ids(|class| class == "DataModel")
                            .next()
                            .map(str::to_owned)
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
        Ok(())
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
        return projected.property(key).ok().flatten();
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
    let starting_sequence = ctx.borrow().sequence;
    let camera_before = super::camera::observe_delta(ctx, delta);
    let (previous_player, previously_loaded) = {
        let world = ctx.borrow();
        (
            world
                .snapshot
                .get("local_player")
                .cloned()
                .unwrap_or(Json::Null),
            world.snapshot["initial_replication_complete"]
                .as_bool()
                .unwrap_or(false),
        )
    };
    let mut state_events = super::humanoid_state::prepare(ctx, actions, Some(starting_sequence))?;
    let mut health_events = super::humanoid_health::prepare(ctx, actions, Some(starting_sequence));
    let mut property_events =
        super::property_events::prepare(lua, ctx, actions, Some(starting_sequence));
    let joint_registration =
        super::movement::before_received_joint_poses(lua, ctx, actions, starting_sequence)?;
    let mut player_events =
        super::player_lifecycle::prepare(lua, ctx, actions, Some(starting_sequence), shared);
    let mut collection_events =
        super::collection_events::prepare(ctx, actions, Some(starting_sequence));
    let mut attribute_events =
        super::attribute_events::prepare(ctx, actions, Some(starting_sequence));
    let mut hierarchy_events =
        super::hierarchy_events::prepare(lua, ctx, actions, Some(starting_sequence))?;
    let seats = super::seats::prepare(ctx, actions, starting_sequence);
    let wiring = super::audio_wiring::before_delta(lua, ctx, actions, starting_sequence);
    let mut custom = super::custom_events::Replay::prepare(lua, ctx, actions, starting_sequence);
    let mut destroyed_nodes = Vec::new();
    let collision = super::avatar_collision::prepare(lua,ctx,actions,starting_sequence);
    ctx.borrow_mut()
        .apply_delta(delta, shared)
        .map_err(mlua::Error::RuntimeError)?;
    if let Some(receipt) = collision {
        receipt.commit(lua,ctx,&mut property_events)?;
    }
    player_events.commit();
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
    let (player, loaded, players_service) = {
        let world = ctx.borrow();
        (
            world
                .snapshot
                .get("local_player")
                .cloned()
                .unwrap_or(Json::Null),
            world.snapshot["initial_replication_complete"]
                .as_bool()
                .unwrap_or(false),
            world.services.get("Players").cloned(),
        )
    };
    if player != previous_player {
        if let Some(id) = players_service {
            emit_property_changed_direct(lua, ctx, &id, "LocalPlayer")?;
        }
    }
    if loaded && !previously_loaded {
        if let Some(id) = game {
            super::signals::fire(lua, ctx, &id, "Loaded", MultiValue::new())?;
        }
    }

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
        for id in &destroyed {
            cleanup_destroyed_bindings(lua, ctx, id);
        }
        destroyed_nodes.extend(destroyed);
    }
    super::movement::received_joint_poses(
        lua,
        ctx,
        actions,
        starting_sequence,
        &joint_registration,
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

/// What an Actor fork keeps between refreshes from root so the next one merges
/// only the instances either side changed (`World::merge_root_changes`).
#[derive(Default)]
struct ActorSyncState {
    root_uid: u64,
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

/// Whether `apply_actor_overlay(root_node, actor_node)` would leave root's record
/// as it is: the Actor holds no write of its own, only root's overrides (the
/// record it got from root before root replaced it, or its own write after root
/// committed it). Then the Actor keeps sharing root's record.
fn actor_overlay_is_noop(root_node: &Node, actor_node: &Node) -> bool {
    root_node.local_revision == actor_node.local_revision
        && actor_node.local_overrides.iter().all(|(key, value)| {
            root_owned_overlay_key(root_node, key) || root_node.local_overrides.get(key) == Some(value)
        })
        && (!actor_node.local_overrides.contains_key("Name") || root_node.name == actor_node.name)
        && (!actor_node.local_overrides.contains_key("Parent") || root_node.parent == actor_node.parent)
}

/// Lay an Actor's overlay onto root's copy of the instance.
fn apply_actor_overlay(node: &mut Node, actor_node: &Node) {
    for (key, value) in actor_node.local_overrides.iter() {
        if root_owned_overlay_key(node, key) {
            continue;
        }
        node.local_overrides.insert_ref(key, value);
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

/// Name text for name bytes: valid UTF-8 stays as is; each other byte `b` (always
/// 0x80..=0xFF) becomes the private-use character U+10FF00 + b, which
/// `name_bytes` turns back into that byte, so a name reads back as assigned.
pub(crate) fn name_text_from_bytes(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        for &byte in chunk.invalid() {
            text.push(char::from_u32(NAME_BYTE_BASE + u32::from(byte)).unwrap_or('\u{FFFD}'));
        }
    }
    text
}

/// The bytes a name text stands for (see `name_text_from_bytes`).
pub(crate) fn name_bytes(text: &str) -> std::borrow::Cow<'_, [u8]> {
    if !text.chars().any(|c| (NAME_BYTE_BASE + 0x80..=NAME_BYTE_BASE + 0xFF).contains(&(c as u32))) {
        return std::borrow::Cow::Borrowed(text.as_bytes());
    }
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        let code = c as u32;
        if (NAME_BYTE_BASE + 0x80..=NAME_BYTE_BASE + 0xFF).contains(&code) {
            bytes.push((code - NAME_BYTE_BASE) as u8);
        } else {
            let mut buffer = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
        }
    }
    std::borrow::Cow::Owned(bytes)
}

const NAME_BYTE_BASE: u32 = 0x10_FF00;

fn joint_topology_property(key: &str) -> bool {
    matches!(
        key,
        "Parent" | "Anchored" | "Enabled" | "Part0" | "Part1" | "Attachment0"
            | "Attachment1" | "Mode" | "RelativeTo" | "IsKinematic"
    )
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
    if let Some(canonical) = super::world_aliases::canonical_key(&node.class_name, key) {
        node.local_overrides.remove(canonical);
    }
    compact_node_data(node);
}

/// Refresh an Actor fork from the root after another VM committed local state,
/// publishing the corresponding instance signals in the receiving VM.
pub fn sync_actor_fork_with_lua(
    lua: &Lua,
    actor_world: &WorldRef,
    root_world: &WorldRef,
    journal: &[Json],
) -> mlua::Result<()> {
    // Instances this VM listens to: received changes to any other instance fire
    // nothing here, so the Actor skips planning their property, tag and camera events.
    let listened = super::signals::ids_with_receivers(lua, actor_world);
    let camera_before = super::camera::observe_actor(actor_world, root_world, &listened);
    let mut player_events = super::player_lifecycle::prepare(lua, actor_world, journal, None, None);
    let collection_service = actor_world.borrow().services.get("CollectionService").cloned();
    let mut collection_events = if collection_service.is_some_and(|id| listened.contains(id.as_str())) {
        super::collection_events::prepare(actor_world, journal, None)
    } else {
        Default::default()
    };
    let mut attribute_events = super::attribute_events::prepare(actor_world, journal, None);
    let mut hierarchy_events = super::hierarchy_events::prepare(lua, actor_world, journal, None)?;
    let mut custom = super::custom_events::Replay::prepare(lua, actor_world, journal, actor_world.borrow().sequence);
    let mut state_events = super::humanoid_state::prepare(actor_world, journal, None)?;
    let mut health_events = super::humanoid_health::prepare(actor_world, journal, None);
    let mut property_events =
        super::property_events::prepare_for_actor(lua, actor_world, journal, &listened);
    {
        let root = root_world.borrow();
        let mut actor = actor_world.borrow_mut();
        // Prepare notifications against the old values above, then discard only
        // overlays superseded by accepted receipts. Local journals have no
        // sequence; stale receipts must not undo subsequent script writes.
        for row in journal {
            if !row["sequence"]
                .as_u64()
                .is_some_and(|s| s > actor.sequence && s <= root.sequence)
                || !super::property_events::relevant(row)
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
        actor.sync_actor_fork(&root);
    }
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
    player_events.commit();
    super::geometry::mass_events::synchronize(lua, actor_world, &property_events)?;
    resolve_instance_handle_waiters(lua, actor_world)?;
    super::camera::refresh_after_actor_sync(lua, actor_world, camera_before, journal)?;
    for (row_index, row) in journal.iter().enumerate() {
        player_events.publish(lua, actor_world, row_index)?;
        collection_events.publish(lua, actor_world, row_index)?;
        attribute_events.publish(lua, actor_world, row_index)?;
        let destroyed = hierarchy_events.publish(lua, actor_world, row_index)?;
        if let Some(replay) = &mut custom {
            replay.publish(lua, actor_world, row, &destroyed)?;
        }
        for id in destroyed {
            cleanup_destroyed_bindings(lua, actor_world, &id);
        }
        property_events.publish(lua, actor_world, row_index)?;
        health_events.publish(lua, actor_world, row_index)?;
        state_events.publish(lua, actor_world, row_index)?;
        if row["kind"] == "curve_keys" {
            super::curves::replay_events(lua, actor_world, row)?;
        }
    }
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
fn class_is_a(node_class: &str, class: &str) -> bool {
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
        "GetModelCFrame" => "GetBoundingBox",
        "TextWrap" if matches!(class, "TextLabel" | "TextButton" | "TextBox") => "TextWrapped",
        _ => key,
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

/// An array of the instances `ids` (GetChildren, GetDescendants). Handles that
/// already exist are placed by one native call; only the rest go through
/// `instance_from_parts`.
fn instance_array(lua: &Lua, ctx: &WorldRef, ids: &[String]) -> mlua::Result<mlua::Table> {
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
    let pointers: Vec<*const std::os::raw::c_char> = ids.iter().map(|id| id.as_ptr().cast()).collect();
    let lens: Vec<usize> = ids.iter().map(String::len).collect();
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
            table.raw_set(i + 1, instance_from_parts(lua, &cache, &world, &weak, &ids[i])?)?;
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

/// Read an InstanceHandle payload out of userdata whose metatable a script
/// replaced with `setrawmetatable`. mlua's borrow dispatches on the
/// userdata's current metatable pointer, so this swaps the genuine one in
/// (taken from a fresh wrapper of the same type, whose metatable lives in
/// the registry), re-registers that pointer in mlua's type map, reads the
/// payload, and puts the script's metatable object back. Nothing observable
/// changes: the spoofed metatable object identity survives, and the payload
/// is untouched.
fn instance_handle_payload(lua: &Lua, userdata: &mlua::AnyUserData) -> mlua::Result<Option<InstanceHandle>> {
    if let Ok(handle) = userdata.borrow::<InstanceHandle>() {
        return Ok(Some(InstanceHandle {
            id: handle.id.clone(),
            world: handle.world.clone(),
        }));
    }
    let genuine = lua.create_userdata(InstanceHandle {
        id: "0".into(),
        world: Weak::new(),
    })?;
    let value = userdata.clone();
    let payload: Option<InstanceHandle> = unsafe {
        lua.exec_raw_lua(|raw| {
            let state = raw.state();
            // Push: [spoofed_ud, genuine_ud]
            if mlua::Value::UserData(value.clone()).push_into_stack(raw).is_err()
                || mlua::Value::UserData(genuine.clone()).push_into_stack(raw).is_err()
            {
                RESULT.with(|cell| *cell.borrow_mut() = None);
                return;
            }
            let top = mlua::ffi::lua_gettop(state);
            let spoofed_slot = top - 1; // userdata with spoofed mt
            let genuine_slot = top;     // userdata with genuine mt
            let mut result: Option<InstanceHandle> = None;

            // Fetch both metatables: [.., spoofed_mt, genuine_mt]
            let have_spoofed = mlua::ffi::lua_getmetatable(state, spoofed_slot) != 0;
            if !have_spoofed {
                RESULT.with(|cell| *cell.borrow_mut() = None);
                mlua::ffi::lua_pop(state, 2);
                return;
            }
            let spoofed_mt = mlua::ffi::lua_gettop(state);
            let have_genuine = mlua::ffi::lua_getmetatable(state, genuine_slot) != 0;
            if !have_genuine {
                RESULT.with(|cell| *cell.borrow_mut() = None);
                mlua::ffi::lua_pop(state, 3);
                return;
            }
            let genuine_mt = mlua::ffi::lua_gettop(state);
            let same = mlua::ffi::lua_rawequal(state, spoofed_mt, genuine_mt) != 0;
            if !same {
                // Apply genuine mt: lua_setmetatable pops the top value.
                mlua::ffi::lua_pushvalue(state, genuine_mt);
                mlua::ffi::lua_setmetatable(state, spoofed_slot);
                // Stack: [spoofed_ud, genuine_ud, spoofed_mt] (genuine_mt copy popped by setmetatable)

                // Register the genuine table pointer in mlua's type map.
                let genuine_mt_ptr = mlua::ffi::lua_topointer(state, genuine_mt);
                raw.register_userdata_metatable(
                    genuine_mt_ptr,
                    Some(std::any::TypeId::of::<InstanceHandle>()),
                );
                raw.clear_cached_userdata_mt();

                // Read the payload.
                if let Ok(inner) = mlua::UserDataRef::<InstanceHandle>::borrow_from_stack(raw, state, spoofed_slot) {
                    result = Some(InstanceHandle {
                        id: inner.id.clone(),
                        world: inner.world.clone(),
                    });
                }

                // Restore the spoofed mt: push a copy, then setmetatable pops it.
                mlua::ffi::lua_pushvalue(state, spoofed_mt);
                mlua::ffi::lua_setmetatable(state, spoofed_slot);
            }
            // Stack cleanup: pop genuine_mt, spoofed_mt, genuine_ud, spoofed_ud.
            mlua::ffi::lua_pop(state, 4);
            RESULT.with(|cell| *cell.borrow_mut() = result);
        });
        RESULT.with(|cell| cell.borrow_mut().take())
    };
    Ok(payload)
}

thread_local! {
    static RESULT: std::cell::RefCell<Option<InstanceHandle>> = const { std::cell::RefCell::new(None) };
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
                    ).eval()?;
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
        let runner: mlua::Function = lua.load("return function(seconds, callback) local remaining=seconds; while remaining>86400 do task.wait(86400); remaining=remaining-86400 end; if remaining>0 then task.wait(remaining) end; callback() end").eval()?;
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
        let mut ready = Vec::new();
        let mut i = 0;
        while i < state.pending.len() {
            let waiter = &state.pending[i];
            let same_world = waiter
                .world
                .upgrade()
                .is_some_and(|world| Rc::ptr_eq(&world, ctx));
            if !same_world {
                i += 1;
                continue;
            }
            let target = wait_target(ctx, &waiter.id, waiter.child_name.as_deref());
            let destroyed_parent =
                waiter.child_name.is_some() && !ctx.borrow().nodes.is_live(&waiter.id);
            let expired = waiter
                .timeout_seconds
                .is_some_and(|seconds| waiter.started.elapsed().as_secs_f64() >= seconds);
            if target.is_some()
                || waiter.id.is_empty()
                || destroyed_parent
                || expired
                || !super::scheduler::is_waiting(lua, &waiter.thread)
            {
                ready.push((state.pending.remove(i), target));
            } else {
                let waiter = &mut state.pending[i];
                if !waiter.warned
                    && waiter.timeout_seconds.is_none()
                    && waiter.started.elapsed() >= INFINITE_YIELD_WARNING
                {
                    if let Some(name) = &waiter.child_name {
                        waiter.warned = true;
                        infinite_yields.push((waiter.id.clone(), name.clone()));
                    }
                }
                i += 1;
            }
        }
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
        |lua, (receiver, name, timeout): (AnyUserData, String, Value)| {
            let handle = receiver.borrow::<InstanceHandle>().map_err(|_| {
                mlua::Error::RuntimeError("WaitForChild requires an Instance receiver".into())
            })?;
            // Roblox (checked): a timeOut that is no number ("0.1", a table) is ignored.
            let timeout = match timeout {
                Value::Integer(n) => Some(n as f64),
                Value::Number(n) => Some(n),
                _ => None,
            };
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
        )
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
    get_property_from_world(&ctx.borrow(), id, key)
}

fn face_channel(key: &str) -> bool {
    super::reflection::property("FaceControls", key)
        .is_some_and(|(class, property)| class.name == "FaceControls" && property.type_name == "float")
}

/// Only playback's own numeric writes are pose changes. Script and
/// receipt writes must keep invalidating the next plan's ownership check.
pub(crate) fn set_animated_face(lua: &Lua, ctx: &WorldRef, id: &str, key: &str, value: f64) -> mlua::Result<()> {
    if ctx.borrow().nodes.class_name(id) == Some("FaceControls") && face_channel(key) {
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
    if let Some(entry) = w.nodes.entry(id).filter(|e| e.class_name() == "FaceControls") {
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
                    .and_then(|(id, kind)| if key == "CreatorType" {
                        enum_item_for("DataModel", key, kind as i64)
                    } else { Some(id.into()) }),
                _ => number(key).map(Json::from),
            };
            if let Some(value) = value { return Ok(value); }
        }
    }
    if matches!(key,
        "AccountAge" | "CharacterAppearanceId" | "FollowUserId" | "HasVerifiedBadge"
            | "MembershipType" | "HasRobloxSubscription" | "AgeChecked"
    ) && entry.class_name() == "Player" {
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

fn read_entry_property(
    world: &World,
    id: &str,
    key: &str,
    entry: &world_nodes::NodeEntry,
) -> mlua::Result<Json> {
    let class_name = entry.class_name();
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
    // Humanoid.RootPart is not replicated: Roblox derives it from the
    // character's HumanoidRootPart.
    if key == "RootPart" && class_name == "Humanoid" {
        let stored = entry
            .full_node()
            .and_then(|node| node.local_overrides.get(key).cloned().or_else(|| node.properties.get(key).cloned()))
            .or_else(|| entry.projected().and_then(|p| p.property(key).ok().flatten()));
        if stored.as_ref().is_none_or(|v| v.is_null()) {
            let root = world
                .nodes
                .parent(id)
                .flatten()
                .and_then(|model| world.nodes.child_named(&model, "HumanoidRootPart", &world.node_order))
                .filter(|part| {
                    world.nodes.is_live(part)
                        && world.nodes.class_name(part).is_some_and(|c| class_is_a(c, "BasePart"))
                });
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
                _ => None,
            };
            if let Some(field) = render_field {
                let observed = world.snapshot.get("session_stats")?.get("render_observed")?.get(field)?;
                return if matches!(field, "drawCalls" | "triangles") {
                    observed.as_u64().map(Json::from)
                } else {
                    observed.as_f64().filter(|x| x.is_finite() && *x >= 0.).map(Json::from)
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
    if world.lightweight_assets && super::world_aliases::is_lightweight_asset(key) {
        return Err(mlua::Error::RuntimeError(format!(
            "property '{key}' unavailable in lightweight asset mode"
        )));
    }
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
    class_chain(class)
        .iter()
        .any(|c| NOT_REPLICATED.binary_search(&(c.as_str(), key)).is_ok())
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
        "PrimaryAxis" | "SecondaryAxis" if class == "AlignOrientation" => {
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
        "ContentText" if matches!(class, "TextLabel" | "TextButton" | "TextBox") => {
            let read = |field: &str| world.styling.applied_value(world, id, field)
                .or_else(|| get_property_from_entry(world, id, field, entry).ok());
            Some(super::gui::content_text(read("Text")?, read("RichText") == Some(Json::Bool(true))))
        }
        _ => None,
    }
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
/// error. Rove's own default logic has already run by this point; a missing
/// value on a server object still errors, since the server didn't send it.
fn default_for_unavailable(ctx: &WorldRef, id: &str, key: &str, error: &mlua::Error) -> Option<Json> {
    if !error.to_string().contains("unavailable in snapshot") {
        return None;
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

fn get_property_from_projected(
    world: &World,
    class_name: &str,
    server_owned: bool,
    local_properties: Option<&super::property_map::PropertyMap>,
    projected: &ProjectedNode,
    key: &str,
) -> mlua::Result<Json> {
    let received = projected.property(key).map_err(mlua::Error::RuntimeError)?;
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
    if world.lightweight_assets && super::world_aliases::is_lightweight_asset(key) {
        return Err(mlua::Error::RuntimeError(format!(
            "property '{key}' unavailable in lightweight asset mode"
        )));
    }
    if projected_complete || world.tolerate_unknown_sets {
        let face = || projected.property("FontFace").ok().flatten();
        if let Some(value) = not_replicated_default(class_name, key, face) {
            return Ok(value);
        }
    }
    if let Some(value) = super::compat_members::client_default(class_name, key) {
        return Ok(value);
    }
    Err(mlua::Error::RuntimeError(format!(
        "property '{key}' unavailable in snapshot for {class_name} ({class_name})"
    )))
}

/// Engine defaults for client-side properties that replication omits.
fn client_omitted_default(class: &str, key: &str, complete: bool, local: bool) -> Option<Json> {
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
            "HeartbeatTimeMs" | "PhysicsStepTimeMs" => Some(json!(16.6)),
            "InstanceCount" | "PrimitivesCount" | "MovingPrimitivesCount" | "ContactsCount"
            | "SceneDrawcallCount" | "SceneTriangleCount" | "ShadowsDrawcallCount"
            | "ShadowsTriangleCount" | "UI2DDrawcallCount" | "UI2DTriangleCount"
            | "UI3DDrawcallCount" | "UI3DTriangleCount" => Some(json!(0)),
            "RenderCPUFrameTime" | "RenderGPUFrameTime" => Some(json!(0.0)),
            "MemoryTrackingEnabled" => Some(json!(true)),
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
            "Genre" => Some(json!({"$enum":{"type":"Genre","name":"All","value":1}})),
            _ => None,
        };
    }
    // BaseParts created locally or with complete/live creation answer Part
    // defaults when omitted; incomplete partial captures keep missing
    // transforms/sizes unknown.
    let ancestry = class_chain(class);
    if (complete || local) && ancestry.iter().any(|c| c == "BasePart") {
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
            "Size" => Some(json!({"$vector3":[2048, 512, 2048]})),
            "Position" => Some(json!({"$vector3":[0, 0, 0]})),
            "CFrame" => Some(json!({"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}})),
            "PivotOffset" => Some(json!({"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}})),
            "IsSmooth" => Some(json!(true)),
            "WaterColor" => Some(json!({"$color3":[0.05,0.33,0.36]})),
            "WaterWaveSize" => Some(json!(0.15_f32 as f64)),
            "WaterWaveSpeed" => Some(json!(10.0)),
            "WaterTransparency" => Some(json!(0.3_f32 as f64)),
            "WaterReflectance" => Some(json!(1.0)),
            "Decoration" => Some(json!(true)),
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
        "ReleasedThreshold" => json!(0.1),
        "ResponseCurve" => json!(1),
        "Scale" => json!(1),
        "PointerIndex" => json!(1),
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

pub fn get_property_revision(ctx: &WorldRef, id: &str, key: &str) -> Option<u64> {
    let world = ctx.borrow();
    let entry = world.nodes.entry(id)?;
    let data = entry_local_data(entry);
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
    } else if visual_part_property(key)
        && world.nodes.class_name(id).is_some_and(|c| class_is_a(c, "BasePart"))
    {
        world.nodes.visual_data_mut(id).ok_or_else(unknown)?
    } else {
        // Header fields are unchanged: keep an untouched record shared.
        world.nodes.data_mut(id).ok_or_else(unknown)?
    };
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
        return super::signals::fire(lua, ctx, id, &format!("property:{key}"), MultiValue::new());
    }
    emit_named_change(lua, ctx, id, key, &format!("property:{key}"))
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
    super::hierarchy_events::local_parent(lua, ctx, id, old, new)
}

fn cleanup_destroyed_bindings(lua: &Lua, ctx: &WorldRef, id: &str) {
    super::engine_methods::forget(lua,id);
    super::player_lifecycle::forget(lua, ctx, id);
    super::gui::forget_selection(lua, ctx, id);
    ctx.borrow_mut().pointer.forget(id);
    let _ = super::bindables::cleanup_instance(lua, ctx, id);
    if ctx.borrow().nodes.class_name(id) == Some("RemoteFunction") {
        let _ = super::remotes::cleanup_instance(lua, ctx, id);
    } else if ctx.borrow().nodes.class_name(id) == Some("Path") {
        super::pathfinding::forget(lua, ctx, id);
    }
    let _ = super::signals::cleanup_instance(lua, ctx, id);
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
    set_property_value(lua, ctx, id, key, value)?;
    super::humanoid_health::check_neck(lua, ctx, neck)?;
    release_address_twin(ctx, id, key);
    if previous_load.is_some_and(|was| ctx.borrow().assets.image_loaded(id) != was) {
        emit_property_changed_direct(lua, ctx, id, "IsLoaded")?;
    }
    Ok(())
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

fn visual_part_property(key: &str) -> bool {
    matches!(key, "TextureID" | "TextureId" | "TextureContent" | "Transparency"
        | "LocalTransparencyModifier" | "Reflectance" | "CastShadow" | "Color"
        | "Color3uint8" | "RenderFidelity")
}

fn socket_report_parts(ctx: &WorldRef, sockets: &std::collections::HashSet<String>) -> Vec<Arc<str>> {
    use super::joint_graph::{Graph, Scope};
    let Ok(graph) = Graph::build(ctx, Scope::Rigid) else { return Vec::new() };
    let mut joints = std::collections::HashSet::new();
    graph.add_socket_targets(ctx, sockets, &mut joints);
    let w = ctx.borrow();
    let mut covered = std::collections::HashSet::default();
    for id in joints {
        if let Some(part) = graph.edge(&id).and_then(|e| e.a.as_deref()) {
            let _ = graph.connected_ids(part, &mut covered);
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
    if class.as_deref() == Some("AlignOrientation") && matches!(key, "PrimaryAxis" | "SecondaryAxis") {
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
                || super::signals::has_receivers(lua, ctx, id, &format!("property:{name}"))? =>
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
    let old_value = get_property(ctx, id, key).ok();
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
    let visual = visual_part_property(key)
        && class.as_deref().is_some_and(|c| class_is_a_pub(c, "BasePart"));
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
        world.nodes.data_mut(id).unwrap().local_overrides.insert_ref(key, &value);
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
    let mut mutation = json!({"kind":"set","id":id,"property":key,"value":value});
    if world.local_namespace.starts_with("local:actor:") {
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
        .is_some_and(|old| attribute_value_eq(old, &value));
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
            for axis in ["PrimaryAxis", "SecondaryAxis"] {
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
pub(crate) fn first_ordered_id_in(ctx: &WorldRef, ids: &std::collections::HashSet<&str>) -> Option<String> {
    ctx.borrow()
        .node_order
        .iter()
        .find(|id| ids.contains(id.as_ref()))
        .map(|id| id.to_string())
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
    super::movement::watch_attachment_signal(lua, ctx, id, key)?;
    super::styling::query::watch(lua, ctx, id, key)?;
    super::styling::events::watch(lua, ctx, id, key)?;
    super::audio_wiring::watch_signal(lua, ctx, id, key);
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

/// The Name a new instance of `class` gets on Roblox ("Blur" for BlurEffect,
/// "Event" for BindableEvent, else the class name). The server leaves Name out
/// of a replicated instance whose Name is that default, so received instances
/// must get it too (Work at a Pizza Place / Grow a Garden read
/// `Lighting.Blur`, which Rove had named "BlurEffect").
pub(crate) fn default_instance_name(class: &str) -> &str {
    constructor_catalog::class(class)
        .and_then(|description| description.get("name"))
        .and_then(Json::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(class)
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
        let creatable = description
            .and_then(|desc| desc.get("creatable"))
            .and_then(Json::as_bool)
            .unwrap_or(false);
        if creatable {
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
        || serde_json::to_vec(&properties)
            .map_err(mlua::Error::external)?
            .len()
            > 64 * 1024
    {
        return Err(mlua::Error::RuntimeError(
            "animation node exceeds supported limits".into(),
        ));
    }
    create_initialized_instance(lua, ctx, class, parent, Some((name, properties)), None)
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
        .filter(|v| v.get("creatable").and_then(Json::as_bool) == Some(true))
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
    if !matches!(
        class,
        "PlayerMouse"
            | "PlayerData"
            | "TextChatMessage"
            | "Status"
            | "StatsItem"
            | "PlayerScripts"
            | "UserSettings"
            | "UserGameSettings"
            | "GlobalSettings"
            | "PluginManager"
            | "Translator"
    ) {
        return Err(mlua::Error::RuntimeError(
            "class is not available to internal node creation".into(),
        ));
    }
    if serde_json::to_vec(&properties)
        .map_err(mlua::Error::external)?
        .len()
        > 64 * 1024
    {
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
            name: service_default_name(class).to_owned(),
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

/// Recreate the two local engine singletons without adding a server service or
/// producing a script-visible create mutation.
pub fn ensure_engine_global_node(lua: &Lua, ctx: &WorldRef, class: &str) -> mlua::Result<Value> {
    let id = match class {
        "GlobalSettings" => "local:engine:GlobalSettings",
        "PluginManager" => "local:engine:PluginManager",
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
            world.nodes.insert(
                id.to_owned(),
                Node {
                    id: id.to_owned(),
                    class_name: class.to_owned(),
                    name: service_default_name(class).to_owned(),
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
    )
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
    let game_id = world.nodes.first_live_id_of_class("DataModel")?;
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
    if !local_service_supported(class) {
        return Err(mlua::Error::RuntimeError(format!(
            "local service {class} is unsupported"
        )));
    }
    let existing = {
        let mut world = ctx.borrow_mut();
        // Prefer the replicated service (a real client sees the server's
        // StarterPlayer, not a copy); fall back to one made locally.
        let game_id = world.nodes.first_live_id_of_class("DataModel");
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
        let local = candidates.iter().find(|id| world.nodes.server_owned(id) == Some(false));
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
        let game_id = world
            .nodes
            .first_live_id_of_class("DataModel")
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
        world.services.insert(class.to_owned(), id.clone());
        (id, game_id)
    };
    emit(
        ctx,
        "mutations",
        json!({"kind":"create","node":{
            "id":id,"class_name":class,"name":service_default_name(class),"parent":game_id,
            "properties":{"Archivable":true},"attributes":{},"attributes_known":true,
            "collection_tags":[],"collection_tags_known":true,"destroyed":false,
            "server_owned":false,"property_revisions":{}
        }}),
    );
    hierarchy_changed(lua, ctx, &id, None, Some(game_id))?;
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
    let serialized_size = serde_json::to_vec(record)
        .map_err(mlua::Error::external)?
        .len();
    if serialized_size > 1024 * 1024 {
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
        let creatable = constructor_class(class)
            .and_then(|description| description.get("creatable"))
            .and_then(Json::as_bool)
            .unwrap_or(false);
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
            let expected_parent = world.nodes.first_live_id_of_class("DataModel");
            if parent.as_deref() != expected_parent.as_deref()
                || name != source.class_name
                || !attributes.is_empty()
                || !attributes_known
                || !collection_tags.is_empty()
                || !collection_tags_known
                || properties.len() != 1
                || properties.get("Archivable") != Some(&json!(true))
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
                if let Some(id) = object
                    .get(key)
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned)
                {
                    if let Some(clone_id) = id_map.get(&id) {
                        object.insert(key.into(), json!(clone_id));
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
        if respect_archivable && !is_archivable(ctx, &id)? {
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
        properties.extend(original.local_overrides.snapshots());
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
        let attrs = serde_json::to_value(&original.attributes).map_err(mlua::Error::external)?;
        let mut attributes = attrs;
        remap_clone_refs(&mut attributes, &id_map, 0)?;
        let parent = if source_id == root_id {
            None
        } else {
            original
                .parent
                .as_ref()
                .and_then(|parent| id_map.get(parent))
                .cloned()
        };
        let clone_id = id_map[source_id].clone();
        let collection_tags = original
            .data
            .as_mut()
            .map(|data| std::mem::take(&mut data.collection_tags))
            .unwrap_or_default();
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
                attributes: attributes.as_object().cloned().unwrap_or_default().into(),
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
            Some("Script" | "LocalScript" | "ModuleScript") => None,
            Some("HapticEffect") => Some("waveform"),
            Some("FeatureMatchingTable") => Some("features"),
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
    let character_candidates = removes_model.then_some(seen);
    let wiring = super::audio_wiring::before_destroy(lua, ctx, &selected);
    let actor_internal_revision = journal && uses_actor_namespace(ctx);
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
    if let Some(ids) = character_candidates {
        super::player_lifecycle::local_destroy(lua, ctx, &ids)?;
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
    for id in &selected {
        let w = ctx.borrow();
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
        cleanup_destroyed_bindings(lua, ctx, id);
        ctx.borrow_mut().nodes.destroy_by_script(id);
    }
    super::gc_pacing::note_removed(lua, selected.len());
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
    for id in &selected {
        ctx.borrow_mut().scale_state.remove(id);
    }
    for id in &selected {
        let mut w = ctx.borrow_mut();
        w.curve_state.remove(id);
        w.assets.remove(id);
        w.visuals.remove(id);
        w.scrolling.remove(id);
        w.styling.remove(id);
        w.fingers.remove(id);
    }
    if journal {
        let mut mutation = json!({"kind":"destroy","ids":selected});
        if actor_internal_revision {
            mutation["_base_local_revisions"] = Json::Object(base_revisions);
        }
        emit(ctx, "mutations", mutation);
    }
    resolve_instance_handle_waiters(lua, ctx)?;
    super::movement::joint_pose_changed(lua, ctx, root_id, "Parent")?;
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

fn find_ancestor_matching(
    world: &World,
    start_id: &str,
    include_self: bool,
    pred: impl Fn(&str, &world_nodes::NodeEntry) -> Option<bool>,
) -> Option<String> {
    let mut current: Option<std::borrow::Cow<'_, str>> = if include_self {
        Some(std::borrow::Cow::Borrowed(start_id))
    } else {
        world.nodes.parent_str(start_id).flatten()
    };
    let mut inline_seen = [""; 16];
    let mut inline_len = 0usize;
    let mut overflow_seen: Option<std::collections::HashSet<String>> = None;
    while let Some(id) = current {
        if let Some(ref mut set) = overflow_seen {
            if !set.insert(id.as_ref().to_owned()) {
                break;
            }
        } else if let std::borrow::Cow::Borrowed(borrowed) = id {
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
            set.insert(id.as_ref().to_owned());
            overflow_seen = Some(set);
        }
        let Some(entry) = world.nodes.entry(id.as_ref()) else {
            break;
        };
        match pred(id.as_ref(), entry) {
            Some(true) => return Some(id.into_owned()),
            Some(false) => break,
            None => {}
        }
        current = entry.parent_str();
    }
    None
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
        let name = match assign_declared_type(lua, &ctx, "", "Name", "Primitive", "string", name)? {
            // Roblox (checked): 200000 bytes or more fail, more than 100
            // are cut to 100.
            Value::String(name) if name.as_bytes().len() >= 200_000 => {
                return Err(mlua::Error::RuntimeError(format!(
                    "Unable to assign property Name. Provided string length ({}) is greater than or equal to max length (200000)",
                    name.as_bytes().len()
                )))
            }
            // Roblox (checked on a server) keeps the bytes up to the first NUL, and
            // takes bytes that are no UTF-8 (`string.char(200, 255)`) and reads
            // them back unchanged (checked: Name == the assigned bytes). Rove's
            // names are text: such bytes are kept as `name_text_from_bytes` marks.
            Value::String(name) => {
                let bytes = name.as_bytes();
                let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
                name_text_from_bytes(&bytes[..end.min(100)])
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
                None => Ok(Value::Nil),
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
            let raw_key = raw_key.to_str()?;
            let raw_key: &str = &raw_key;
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
                } else if node_class == "DataModel" && local_service_supported(key) {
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
                                try_luau_property_from_stub(lua, &world, entry, property_key)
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
                        let result = method(lua, &ctx2, &id, args);
                        compact_node_if_needed(&ctx2, &id);
                        result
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
                    if let Some(getters) = getters {
                        for &getter in getters.as_slice() {
                            if let Some(v) = getter(lua, &ctx, &this.id)? {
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
                            if let Some(v) = (hook.getter)(lua, &ctx, &this.id, key)? {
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
                                try_luau_property_from_stub(lua, &world, entry, property_key)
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
                        PostHook::PropertyErr(error) => {
                            super::reflection::member_fallback(lua, &ctx, &this.id, raw_key, error)
                        }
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
            |lua, this, (raw_key, value): (mlua::LuaString, Value)| {
                let raw_key = raw_key.to_str()?;
                let raw_key: &str = &raw_key;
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
                let value =
                    check_roblox_assignment(lua, &ctx, &this.id, &class, raw_key, key, value)?;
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
            },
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
            let ids = children(&ctx, &this.id);
            instance_array(lua, &ctx, &ids)
        });
        methods.add_method("GetDescendants", |lua, this, ()| {
            let ctx = this.ctx()?;
            let out = descendants(&ctx, &this.id);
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
                let name = name.text(lua, 1)?;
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
                let id = {
                    let candidates = descendants(&ctx, &this.id);
                    let world = ctx.borrow();
                    candidates
                        .into_iter()
                        .find(|id| world.nodes.name_matches(id, &name))
                };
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
                let recursive = false;
                let ctx = this.ctx()?;
                let candidates = if recursive {
                    descendants(&ctx, &this.id)
                } else {
                    children(&ctx, &this.id)
                };
                let id = {
                    let world = ctx.borrow();
                    candidates
                        .into_iter()
                        .find(|id| world.nodes.class_name(id) == Some(class.as_str()))
                };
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
                let candidates = if recursive {
                    descendants(&ctx, &this.id)
                } else {
                    children(&ctx, &this.id)
                };
                let id = {
                    let world = ctx.borrow();
                    candidates.into_iter().find(|id| {
                        world
                            .nodes
                            .class_name(id)
                            .is_some_and(|node_class| class_is_a(node_class, &class))
                    })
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
        methods.add_method("GetFullName", |_, this, ()| {
            let ctx = this.ctx()?;
            let world = ctx.borrow();
            instance_full_name(&world, &this.id)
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
            let world = ctx.borrow();
            let mut current = world.nodes.parent_str(&this.id).flatten();
            let mut seen = 0;
            while let Some(id) = current {
                if id.as_ref() == &*parent {
                    return Ok(true);
                }
                current = world.nodes.parent_str(id.as_ref()).flatten();
                seen += 1;
                if seen > 400_000 {
                    break;
                }
            }
            Ok(false)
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
            let world = ctx.borrow();
            let mut current = world.nodes.parent_str(&descendant).flatten();
            let mut seen = 0;
            while let Some(id) = current {
                if id.as_ref() == &*this.id {
                    return Ok(true);
                }
                current = world.nodes.parent_str(id.as_ref()).flatten();
                seen += 1;
                if seen > 400_000 {
                    break;
                }
            }
            Ok(false)
        });
        methods.add_method("Destroy", |lua, this, ()| {
            let ctx = this.ctx()?;
            require_serial(lua, &ctx, "Destroy")?;
            if let Some(message) = locked_instance_error(&ctx, &this.id, LockedAction::Destroy) {
                return Err(mlua::Error::RuntimeError(message));
            }
            destroy_instance(lua, &ctx, &this.id)
        });
        methods.add_method("ClearAllChildren", |lua, this, ()| {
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
        });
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
        methods.add_method("Remove", |lua, this, args: MultiValue| {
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
        });
        methods.add_method("IsA", |lua, this, class: RString| {
            let class = class.text(lua, 1)?;
            Ok(is_a(&this.ctx()?, &this.id, &class))
        });
        methods.add_method("FindFirstAncestor", |lua, this, name: RString| {
            let name = name.text(lua, 1)?;
            let ctx = this.ctx()?;
            let found = {
                let world = ctx.borrow();
                find_ancestor_matching(&world, &this.id, false, |_, entry| {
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
                find_ancestor_matching(&world, &this.id, false, |_, entry| {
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
                find_ancestor_matching(&world, &this.id, false, |_, entry| {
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
            let (value, known, class_name, tolerate_unknown_sets) = {
                let world = ctx.borrow();
                let entry = world.nodes.entry(&this.id).ok_or_else(|| {
                    mlua::Error::RuntimeError("instance is not in this world".into())
                })?;
                (
                    entry.attribute(&name),
                    entry.attributes_known(),
                    interned_or_owned_class(entry.class_name()),
                    world.tolerate_unknown_sets,
                )
            };
            if let Some(value) = value {
                return value_from_json(lua, &ctx, &value);
            }
            // Roblox (checked): a `$Attribute<name>` value object a game made
            // is just a child; GetAttribute never reads it.
            if !known && !tolerate_unknown_sets {
                return Err(mlua::Error::RuntimeError(format!(
                    "attributes unavailable in snapshot for {}",
                    class_name
                )));
            }
            Ok(Value::Nil)
        });
        methods.add_method("GetPropertyChangedSignal", |lua, this, property: RString| {
            let property = property.text(lua, 1)?;
            // Roblox (checked): an unknown property name errors.
            let ctx = this.ctx()?;
            let class = ctx.borrow().nodes.class_name(&this.id).map(str::to_owned);
            if let Some(class) = class {
                if super::reflection::class(&class).is_some()
                    && super::reflection::property(&class, &property).is_none()
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{property} is not a valid property name."
                    )));
                }
            }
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
                if !entry.attributes_known() {
                    let class_name = interned_or_owned_class(entry.class_name());
                    return Err(mlua::Error::RuntimeError(format!(
                        "attributes unavailable in snapshot for {class_name}"
                    )));
                }
                if let Some(node) = entry.full_node() {
                    Some(node.attributes.clone())
                } else if let Some(data) = entry.overlay_data() {
                    Some(data.attributes.clone())
                } else {
                    None
                }
            };
            let Some(attributes) = attributes else {
                return lua.create_table();
            };
            let table = lua.create_table_with_capacity(attributes.len(), 0)?;
            for (key, value) in &attributes {
                table.set(key.as_str(), value_from_json(lua, &ctx, value)?)?;
            }
            Ok(table)
        });
        methods.add_method(
            "SetAttribute",
            |lua, this, (name, value): (RString, Value)| {
                require_serial(lua, &this.ctx()?, "SetAttribute")?;
                let name = name.text(lua, 1)?;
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
                    return Ok(());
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
                let ctx = this.ctx()?;
                let mut json = super::values::to_json(lua, &value)?;
                if let Some(id) = instance_id(&value) {
                    json = json!({"$instance_handle":id});
                }
                let mut world = ctx.borrow_mut();
                let actor_internal_revision = world.local_namespace.starts_with("local:actor:");
                let node = world.nodes.get_mut(&this.id).ok_or_else(|| {
                    mlua::Error::RuntimeError("instance is not in this world".into())
                })?;
                let base_local_revision = node.local_revision;
                let mut attributes = crate::engine_attributes::AttributeStore::from_snapshot(
                    Json::Object(node.attributes.to_map()),
                    node.attributes_known,
                )
                .map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
                let changed = attributes
                    .set(
                        &name,
                        if matches!(value, Value::Nil) {
                            None
                        } else {
                            Some(json.clone())
                        },
                    )
                    .map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
                if changed || node.attributes_known != attributes.is_known() {
                    let next_attrs = attributes
                        .snapshot()
                        .as_object()
                        .cloned()
                        .unwrap_or_default();
                    if !next_attrs.is_empty()
                        || node.data.is_some()
                        || projected_has_non_empty_metadata(node.projected.as_ref())
                    {
                        node.attributes = next_attrs.into();
                    }
                    node.attributes_known = attributes.is_known();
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
            },
        );
    }
}

/// True when the class declares this property as an Enum in the schema.
#[inline]
fn enum_property(world: &World, class: &str, key: &str) -> bool {
    // The server's schema can omit properties (Humanoid.RigType,
    // UIListLayout.SortOrder ...); the API dump still knows their enum type.
    if class_chain(class).iter().any(|current| super::enums::property_is_enum(current, key)) {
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
fn enum_item_for(class: &str, key: &str, value: i64) -> Option<Json> {
    let enum_name = class_chain(class)
        .iter()
        .find_map(|current| super::enums::property_enum_ref(current, key));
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

fn humanoid_character(ctx: &WorldRef, humanoid: &str) -> Option<String> {
    ctx.borrow().nodes.parent(humanoid).flatten()
}

fn body_part_arg(ctx: &WorldRef, method: &str, args: MultiValue) -> mlua::Result<String> {
    let value = args.into_iter().next().unwrap_or(Value::Nil);
    // Roblox (checked): "GetLimb must be passed a non-nil part."
    let id = instance_id(&value).ok_or_else(|| {
        mlua::Error::RuntimeError(format!("{method} must be passed a non-nil part."))
    })?;
    if !is_a(ctx, &id, "BasePart") {
        return Err(mlua::Error::RuntimeError(format!("{method} expects a BasePart")));
    }
    Ok(id)
}

pub(super) fn is_inside(ctx: &WorldRef, id: &str, ancestor: &str) -> bool {
    let world = ctx.borrow();
    let mut current = world.nodes.parent(id).flatten();
    let mut hops = 0;
    while let Some(parent) = current {
        if parent == ancestor {
            return true;
        }
        hops += 1;
        if hops > 256 {
            return false;
        }
        current = world.nodes.parent(&parent).flatten();
    }
    false
}

fn enum_value(lua: &Lua, ctx: &WorldRef, kind: &str, value: u32) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![value_from_json(lua, ctx, &json!({"$enum": {"type": kind, "value": value}}))?]))
}



/// Enum.Limb for an R6 or R15 body part of this character; Unknown otherwise.
fn humanoid_get_limb(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let part = body_part_arg(ctx, "GetLimb", args)?;
    let inside = humanoid_character(ctx, id).is_some_and(|c| is_inside(ctx, &part, &c));
    let name = ctx.borrow().nodes.header_name(&part).map(|n| n.into_owned()).unwrap_or_default();
    let limb = if !inside {
        6
    } else {
        match name.as_str() {
            "Head" => 0,
            "Torso" | "UpperTorso" | "LowerTorso" => 1,
            "Left Arm" | "LeftUpperArm" | "LeftLowerArm" | "LeftHand" => 2,
            "Right Arm" | "RightUpperArm" | "RightLowerArm" | "RightHand" => 3,
            "Left Leg" | "LeftUpperLeg" | "LeftLowerLeg" | "LeftFoot" => 4,
            "Right Leg" | "RightUpperLeg" | "RightLowerLeg" | "RightFoot" => 5,
            _ => 6,
        }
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
    let part = body_part_arg(ctx, "GetBodyPartR15", args)?;
    let inside = humanoid_character(ctx, id).is_some_and(|c| is_inside(ctx, &part, &c));
    let name = ctx.borrow().nodes.header_name(&part).map(|n| n.into_owned()).unwrap_or_default();
    let value = if !inside {
        17
    } else {
        R15_PARTS.iter().position(|&n| n == name).map_or(17, |i| i as u32)
    };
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
        .load("local k = ... return typeof(k) == 'EnumItem' and k.EnumType == Enum.KeyCode and k.Name or ''")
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
    ("BasePart", &["GetNetworkOwner", "GetNetworkOwnershipAuto", "SetNetworkOwner", "SetNetworkOwnershipAuto", "CanSetNetworkOwnership"],
        "Network Ownership API can only be called from the Server."),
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
    ("RemoteEvent", &["FireClient"], "FireClient can only be called from the server"),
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
    register_method_if_missing(ctx, "UserInputService", "GetImageForKeyCode", empty_string);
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
    for service in ["UserInputService", "RunService", "CoreGui", "CorePackages"] {
        if !ctx.borrow().services.contains_key(service) {
            ensure_client_service(lua, ctx, service)?;
        }
    }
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
            create_instance(lua, &ctx, &class, parent_id.as_deref())
        })?,
    )?;
    // Instance.fromExisting(instance): a copy of the instance's properties,
    // without its children and with no parent.
    instance_table.set(
        "fromExisting",
        lua.create_function(|lua, args: MultiValue| {
            use mlua::ObjectLike as _;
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
            if ud.borrow::<InstanceHandle>().is_err() {
                return Err(mlua::Error::RuntimeError(format!(
                    "invalid argument #1 to 'fromExisting' (Instance expected, got {})",
                    luau_typeof(lua, first)
                )));
            }
            let archivable: bool = ud.get("Archivable").unwrap_or(true);
            if !archivable {
                ud.set("Archivable", true)?;
            }
            let copy: Value = ud.call_method("Clone", ())?;
            let copy = copy;
            if !archivable {
                ud.set("Archivable", false)?;
            }
            if let Value::UserData(c) = &copy {
                c.call_method::<()>("ClearAllChildren", ())?;
                if !archivable {
                    c.set("Archivable", false)?;
                }
            }
            Ok(copy)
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

        let remove_delta = json!({"version":1,"delta":true,"sequence":4,"actions":[
            {"kind":"remove","sequence":4,"id":"p2"}
        ]});
        store.apply_delta(&remove_delta).unwrap();
        let view3 = SharedWorldView::projected(store.view(), context);
        apply_delta_with_lua(&lua, &world, &remove_delta, Some(&view3)).unwrap();
        assert!(!world.borrow().nodes.is_materialized("p1"));
        assert!(!world.borrow().nodes.is_materialized("p2"));
        assert!(!world.borrow().nodes.is_live("p2"));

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

fn next_world_uid() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Roblox's checks on `instance.key = value`: an unknown member fails with
/// `Nope is not a valid member of Part "Part"`, and a declared property converts the
/// value by its declared type (`assign_declared_type`). Detection scripts probe both.
/// The Name Roblox gives a service whose Name is not its class (checked:
/// game:GetService("RunService").Name is "Run Service").
pub(crate) fn service_default_name(class: &str) -> &str {
    match class {
        "RunService" => "Run Service",
        "ScriptContext" => "Script Context",
        "TeleportService" => "Teleport Service",
        "PathfindingService" => "Instance",
        other => other,
    }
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
        let game_id = world.nodes.first_live_id_of_class("DataModel");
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
    if !super::enums::api_class_is_service(&name) {
        if service_lookup_names_class(&name) {
            return Ok(Value::Nil);
        }
        return Err(mlua::Error::RuntimeError(format!("'{name}' is not a valid Service name")));
    }
    // Services a Roblox game does not hold: GetService gives nil for most (LoginService,
    // which Pet Simulator 99 asks for) and refuses the rest, as a real server does.
    if service_lookup_outcomes::SERVICES_GIVING_NIL.binary_search(&name.as_str()).is_ok() {
        return Ok(Value::Nil);
    }
    if service_lookup_outcomes::SERVICES_NOT_VALID.binary_search(&name.as_str()).is_ok() {
        return Err(mlua::Error::RuntimeError(format!("'{name}' is not a valid Service name")));
    }
    if let Some((_, message)) = service_lookup_outcomes::SERVICES_REFUSED
        .iter()
        .find(|(service, _)| *service == name)
    {
        return Err(mlua::Error::RuntimeError((*message).into()));
    }
    Err(mlua::Error::RuntimeError(format!(
        "service unavailable in snapshot: {name}"
    )))
}

#[path = "service_lookup_outcomes.rs"]
mod service_lookup_outcomes;

/// Roblox (checked on a server): the engine's locked services are out of reach of a
/// thread without the Plugin capability (game scripts, identity 0 and 2).
/// `GetService`/`FindService` give nil, and `game.CoreGui` gives nil with the warning
/// "Current thread doesn't have permissions to access child CoreGui of class DataModel".
fn locked_service_hidden(lua: &Lua, name: &str) -> bool {
    matches!(name, "CoreGui" | "CorePackages") && !super::scheduler::has_capability(lua, "Plugin")
}

/// `FindService` on a service provider.
fn find_service_member(lua: &Lua, this: &InstanceHandle, name: String) -> mlua::Result<Value> {
    let ctx = this.ctx()?;
    let (receiver_is_game, receiver_is_settings, mapped, local_id) = {
        let world = ctx.borrow();
        let receiver_class = world.nodes.class_name(&this.id).ok_or_else(|| {
            mlua::Error::RuntimeError("instance is not in this world".into())
        })?;
        let is_settings = receiver_class == "UserSettings";
        let game_id = world.nodes.first_live_id_of_class("DataModel");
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
                    && world.nodes.is_live(id_str))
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
    if locked_service_hidden(lua, &name) {
        return Ok(Value::Nil);
    }
    let id = mapped.or(local_id);
    match id {
        Some(id) => instance(lua, &ctx, &id),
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
        if let Some(direct) = try_luau_property_from_stub(lua, &world, entry, key) {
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
    type ByKey = HashMap<Box<str>, AssignmentApiInfo>;
    thread_local! {
        static CACHE: RefCell<(usize, HashMap<Box<str>, HashMap<Box<str>, ByKey>>)> = RefCell::default();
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
) -> mlua::Result<Value> {
    // Script writes only: a name starting with "__" is no more a member than any
    // other undeclared name (Roblox, checked: `frame.__window = 1` fails with
    // "__window is not a valid member of Frame"). Rove's own "__" properties are
    // set from Rust, not through here.
    if !super::enums::api_known() {
        return Ok(value);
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
            return Ok(value);
        }
        let name = instance_full_name(&world, id).unwrap_or_else(|_| class.to_owned());
        return Err(mlua::Error::RuntimeError(format!(
            "{raw_key} is not a valid member of {class} \"{name}\""
        )));
    }
    let Some((category, expected)) = info.property_type else {
        return Ok(value);
    };
    assign_declared_type(lua, ctx, class, key, category, expected, value)
}

/// Converts an assigned value to a property's declared type the way Roblox does, so every
/// class gets the same rules (all checked on a Roblox server):
/// - bool: truthiness (`nil` and `false` give false, anything else true).
/// - float, double, int, int64: numbers and numeric strings (`"0x10"`, `" 3 "`) convert;
///   anything else becomes 0 with the warning `value of type nil cannot be converted to
///   a number`. float stores as float32 (2.7 reads 2.700000047683716), int truncates and
///   int64 rounds half away from zero; NaN and out-of-range values become the type's
///   minimum. GUI `TextSize` stores as an int clamped to 1..100.
/// - string: a number becomes its text; anything else fails with
///   `Unable to assign property Name. string expected, got nil`.
/// - ContentId takes strings and numbers only, Content only a Content value.
/// - enums: see `enums::assign_enum_property`.
/// - Instance references: nil or an instance of the declared class; another class fails
///   with `Expected BasePart got Folder for Weld.Part0.`, a non-instance with
///   `Unable to assign property Part0. BasePart expected, got number` (`Parent` instead
///   reports `invalid argument #3 (Instance expected, got number)`).
/// - other data types: that exact type (`CFrame` is named `CoordinateFrame` and `Rect`
///   `Rect2D` in the message); PhysicalProperties also takes nil.
fn assign_declared_type(
    lua: &Lua,
    ctx: &WorldRef,
    class: &str,
    key: &str,
    category: &str,
    expected: &str,
    value: Value,
) -> mlua::Result<Value> {
    let mismatch = |expected: &str, value: &Value| {
        mlua::Error::RuntimeError(format!(
            "Unable to assign property {key}. {expected} expected, got {}",
            luau_typeof(lua, value)
        ))
    };
    match (category, expected) {
        ("Primitive", "bool") => Ok(Value::Boolean(!matches!(value, Value::Nil | Value::Boolean(false)))),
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
            let gui_text_size = key == "TextSize" && class_is_a(class, "GuiObject");
            // Roblox (checked): text LineHeight stores clamped to 0..3
            // (4 reads back 3, -1 reads back 0).
            let gui_line_height = key == "LineHeight" && class_is_a(class, "GuiObject");
            Ok(Value::Number(match expected {
                _ if key == "WinchSpeed" && class == "RopeConstraint" && number < 0.0 => 0.0,
                _ if gui_text_size => super::enums::roblox_int32(number).clamp(1, 100) as f64,
                _ if gui_line_height => (number as f32 as f64).clamp(0.0, 3.0),
                "float" => number as f32 as f64,
                "int" => super::enums::roblox_int32(number) as f64,
                "int64" => {
                    let rounded = number.round();
                    if rounded >= -9_223_372_036_854_775_808.0 && rounded < 9_223_372_036_854_775_808.0 {
                        rounded
                    } else {
                        i64::MIN as f64
                    }
                }
                _ => number,
            }))
        }
        ("Primitive", "string") | ("DataType", "ContentId" | "ProtectedString") => match &value {
            Value::String(_) => Ok(value),
            Value::Integer(_) | Value::Number(_) => Ok(lua
                .coerce_string(value.clone())?
                .map(Value::String)
                .unwrap_or(value)),
            _ => Err(mismatch(expected, &value)),
        },
        ("Enum", enum_name) => Ok(super::enums::assign_enum_property(lua, enum_name, key, &value)?
            .map(Value::UserData)
            .unwrap_or(value)),
        ("Class", expected_class) => {
            if value.is_nil() {
                return Ok(value);
            }
            if luau_typeof(lua, &value) != "Instance" {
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
                    "Expected {expected_class} got {given} for {class}.{key}."
                ))),
                _ => Ok(value),
            }
        }
        ("DataType", "PhysicalProperties") if value.is_nil() => Ok(value),
        (
            "DataType",
            "Vector3" | "Vector2" | "CFrame" | "UDim" | "UDim2" | "Color3" | "BrickColor" | "Rect"
            | "NumberRange" | "NumberSequence" | "ColorSequence" | "Ray" | "Faces" | "Axes" | "Font"
            | "PhysicalProperties" | "Content",
        ) => {
            if luau_typeof(lua, &value) == expected {
                return Ok(value);
            }
            let named = match expected {
                "CFrame" => "CoordinateFrame",
                "Rect" => "Rect2D",
                other => other,
            };
            Err(mismatch(named, &value))
        }
        _ => Ok(value),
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
        Value::UserData(_) if actual == "Content" => Ok(value),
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
