//! Keep hash-table growth small and cache bounded repeated hierarchy reads.

use super::Node;
#[path = "world_node_entry.rs"]
mod world_node_entry;
use hashbrown::{hash_table, HashTable};
use std::{
    borrow::Cow, cell::RefCell, hash::BuildHasher, ops::Index,
    rc::Rc,
};
pub(super) use world_node_entry::{
    projected_name_matches, projected_parent_matches_opt, NodeEntry,
};

pub(super) struct SavedEntry(Option<Rc<NodeEntry>>);

impl SavedEntry {
    /// The saved node when it had local state (see `NodeEntry::peek_node`).
    pub(super) fn peek_node(&self) -> Option<&Node> {
        self.0.as_ref().and_then(|entry| entry.peek_node())
    }
}

pub type NodeIter<'a> = std::iter::Map<
    hash_table::Iter<'a, Rc<NodeEntry>>,
    fn(&'a Rc<NodeEntry>) -> (&'a String, &'a Node),
>;
pub type NodeValues<'a> =
    std::iter::Map<hash_table::Iter<'a, Rc<NodeEntry>>, fn(&'a Rc<NodeEntry>) -> &'a Node>;
pub type NodeValuesMut<'a> = std::iter::Map<
    hash_table::IterMut<'a, Rc<NodeEntry>>,
    fn(&'a mut Rc<NodeEntry>) -> &'a mut Node,
>;

/// Source of `NodeMap::epoch` values: every mutation takes a fresh number,
/// so two maps share an epoch only when one is an unmodified copy of the other.
static NEXT_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A position in a map's header log: `header_changes_since` lists the ids
/// whose header changed after it, so a cache that depends on a few subtrees can
/// tell whether a change in the rest of the world concerns it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct HeaderMark {
    instance: u64,
    position: u64,
}

/// The last header changes of one map. A copy starts a new log (a new
/// `instance`), and a change that names no id clears it, so a mark from
/// before either answers "unknown".
struct HeaderLog {
    instance: u64,
    start: u64,
    ids: std::collections::VecDeque<Box<str>>,
}

impl Default for HeaderLog {
    fn default() -> Self {
        Self {
            instance: NEXT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            start: 0,
            ids: std::collections::VecDeque::new(),
        }
    }
}

const MAX_HEADER_LOG: usize = 8192;

#[derive(Default)]
pub struct NodeMap {
    /// Changes on every mutation (see `NEXT_EPOCH`); copied by `clone`.
    epoch: u64,
    /// Changes whenever a header (name, parent, class, lifecycle) or the set of
    /// records changes; property-only writes (`data_mut`, pruning) keep it. Drawn
    /// from `NEXT_EPOCH` too, so it is never shared by two maps.
    header_epoch: std::cell::Cell<u64>,
    /// Records handed out for a write that may or may not touch the header
    /// (`get_mut` and friends), with a hash of the header they had before. Most
    /// such writes change only properties, so `header_epoch` compares them when
    /// read instead of moving on every received property set.
    header_pending: RefCell<std::collections::HashMap<Box<str>, u64, foldhash::fast::RandomState>>,
    /// The ids whose header changed, in order (see `header_mark`).
    header_log: RefCell<HeaderLog>,
    // Node IDs never change while inserted. Hash by that existing ID instead
    // of allocating a second copy in every hash-table entry.
    // Actor snapshots share immutable wrappers; the first mutation detaches
    // only that entry. Each VM still owns its index and hierarchy caches.
    records: HashTable<Rc<NodeEntry>>,
    // Seeded per process like std's SipHash, but several times faster on
    // the short id strings every lookup hashes (it was ~10% of client CPU).
    hashes: foldhash::fast::RandomState,
    children_cache: RefCell<std::collections::VecDeque<ChildrenCache>>,
    // First live ID per recently queried class (callers alternate between a
    // few singleton classes, e.g. MaterialService and MaterialVariant). A
    // mutation forgets only the entries for the touched node's class.
    class_cache: RefCell<Vec<(Box<str>, Option<Box<str>>)>>,
    // All live IDs per recently queried class, with the same invalidation.
    class_members_cache: RefCell<Vec<(Box<str>, Box<[Box<str>]>)>>,
    orphan_cache: RefCell<Option<OrphanCache>>,
    /// Ids per class, for the classes `class_ids_unordered` was asked about, kept up to
    /// date on insert and remove (per-frame physics checks list body movers, constraints
    /// and Humanoids; rebuilding those lists by scanning every entry after each received
    /// batch cost three full scans a frame).
    tracked_classes: RefCell<std::collections::HashMap<Box<str>, std::collections::HashSet<Box<str>>>>,
    /// Changes whenever any tracked set does, so `class_count` can remember
    /// its answer: the joint graph checks a hundred leaf classes on every
    /// CFrame write to see whether its cache still holds.
    tracked_version: std::cell::Cell<u64>,
    /// (classes pointer, length, `tracked_version`, count).
    class_count_memo: std::cell::Cell<(usize, usize, u64, usize)>,
    // Parent -> child positions in the caller's order slice. Built only after
    // repeated full child scans with no mutation in between (scripts that call
    // FindFirstChild/GetChildren on every instance would otherwise be
    // quadratic) and dropped by any mutation. About 4 bytes per live child.
    child_index: RefCell<Option<ChildIndex>>,
    scans_since_mutation: std::cell::Cell<u32>,
    /// Answers `child_named` gave since the last header change (see
    /// `NamedChildren`).
    named_children: RefCell<NamedChildren>,
    /// Which nodes changed since the raycast cache last looked.
    changes: RefCell<ChangeLog>,
    /// Records that carry any CollectionService tag, kept once `live_ids_with_tag` is
    /// first asked (see `TagIndex`).
    tag_index: RefCell<Option<TagIndex>>,
    /// Ids mutated since a position, for Actor forks that refresh from this map
    /// (see `SyncLog`). Off until first asked; a copied map starts without one.
    sync_log: RefCell<Option<SyncLog>>,
    #[cfg(test)]
    child_scans: std::cell::Cell<usize>,
}

/// A position in a map's `SyncLog`: (log id, entries before it).
pub(crate) type SyncCursor = (u64, u64);

/// Ids of mutated records in mutation order, so an Actor fork can bring itself up
/// to date with the records its root (and the fork itself) changed since the last
/// refresh instead of copying the whole map. Once full, the older half is dropped;
/// a reader whose position was dropped (or a bulk change cleared) rebuilds in full.
struct SyncLog {
    id: u64,
    /// Position of `ids[0]`.
    start: u64,
    ids: Vec<Box<str>>,
    /// Last position handed out: an id logged before it is not repeated after it.
    handed_out: u64,
}

const SYNC_LOG_LIMIT: usize = 32_768;

impl SyncLog {
    fn end(&self) -> u64 {
        self.start + self.ids.len() as u64
    }
    fn record(&mut self, id: &str) {
        if self.end() > self.handed_out && self.ids.last().map(|last| last.as_ref()) == Some(id) {
            return;
        }
        if self.ids.len() >= SYNC_LOG_LIMIT {
            let dropped = SYNC_LOG_LIMIT / 2;
            self.ids.drain(..dropped);
            self.start += dropped as u64;
        }
        self.ids.push(id.into());
    }
    /// A change the log cannot name: every earlier position becomes unreadable.
    fn reset(&mut self) {
        self.start = self.end() + 1;
        self.ids = Vec::new();
    }
}

const CHANGE_LOG_LIMIT: usize = 4096;

/// Every non-destroyed record with at least one tag (a superset: an entry is checked
/// again when asked), plus the records mutated since. CollectionService:GetTagged
/// scanned every record (and decoded each projected record's metadata) on every call,
/// and games call it in loops; a mutation only marks its id here.
#[derive(Default)]
struct TagIndex {
    tagged: std::collections::HashSet<Box<str>, foldhash::fast::RandomState>,
    dirty: std::collections::HashSet<Box<str>, foldhash::fast::RandomState>,
}
/// Mutated ids an index holds before it is dropped (and rebuilt by the next query).
const TAG_INDEX_MAX_DIRTY: usize = 65_536;

struct ChangeLog {
    ids: Vec<Box<str>>,
    overflow: bool,
}

impl Default for ChangeLog {
    // A new or copied map has no history: the first reader rebuilds.
    fn default() -> Self {
        Self { ids: Vec::new(), overflow: true }
    }
}

/// `child_named` answers, valid for one `header_epoch`: a name lookup walks
/// the parent's children in order (a record lookup each), and scripts look
/// the same few children up again and again (`workspace.Map`, a character's
/// `Humanoid`). Nothing but a header or membership change can alter an answer.
#[derive(Default)]
struct NamedChildren {
    epoch: u64,
    /// (parent, name, first child of that name).
    found: HashTable<(Box<str>, Box<str>, Option<Box<str>>)>,
}

/// Remembered `child_named` answers; all are dropped when one more would not fit.
const MAX_NAMED_CHILDREN: usize = 8192;

/// Full child scans after which `children` builds a `ChildIndex`.
const CHILD_INDEX_AFTER_SCANS: u32 = 4;

struct ChildIndex {
    order_ptr: usize,
    order_len: usize,
    parents: std::collections::HashMap<Box<str>, Vec<u32>, foldhash::fast::RandomState>,
    /// IDs mutated since the build, each with the parent it had when first
    /// marked (before the change). Their indexed edges may be stale and they
    /// may have gained a parent; child queries re-check them individually, and
    /// `reconcile_child_index` drops the ones whose parent did not change.
    dirty: Vec<(Box<str>, Option<Box<str>>)>,
}

/// Mutated IDs a `ChildIndex` tolerates before it is rebuilt.
const CHILD_INDEX_MAX_DIRTY: usize = 256;

const MAX_CHILDREN_CACHE_ENTRIES: usize = 6;
/// Class lookups cached at once, least recently used dropped first. About thirty
/// callers ask for different classes; with eight entries dropped oldest-first, a
/// busy game cycled through them and most lookups (an Actor check every frame, the
/// LogService on every print) scanned every record.
const MAX_CLASS_CACHE_ENTRIES: usize = 32;
const MAX_CHILDREN_CACHE_BYTES: usize = 16_384;
const MAX_CACHED_CHILDREN: usize = 256;
const MAX_DIRTY_IDS: usize = 64;
const MAX_CACHED_ID_BYTES: usize = 256;
const MAX_ORPHAN_CACHE_IDS: usize = 262_144;
const MAX_ORPHAN_DIRTY_IDS: usize = 4_096;

struct ChildrenCache {
    parent: Box<str>,
    ids: Box<[Box<str>]>,
    dirty: Vec<Box<str>>,
}
/// Instances whose parent is not in the map, kept up to date as entries change: a
/// streaming game always has thousands, and a full scan of the world for them after
/// every received batch dominated the engine thread.
#[derive(Clone, Default)]
struct OrphanCache {
    /// Orphan -> the parent it names.
    ids: std::collections::HashMap<Box<str>, Box<str>>,
    /// Missing parent -> the orphans naming it.
    by_parent: std::collections::HashMap<Box<str>, Vec<Box<str>>>,
    /// Ids to check again before the next read.
    dirty: std::collections::HashSet<Box<str>>,
}

impl OrphanCache {
    fn mark(&mut self, id: &str) {
        if !self.dirty.contains(id) {
            self.dirty.insert(id.into());
        }
    }
    /// `id` now exists: the orphans naming it as parent are orphans no longer.
    fn arrived(&mut self, id: &str) {
        self.mark(id);
        if let Some(children) = self.by_parent.get(id) {
            for child in children.clone() {
                self.dirty.insert(child);
            }
        }
    }
    fn forget(&mut self, id: &str) {
        if let Some(parent) = self.ids.remove(id) {
            if let Some(children) = self.by_parent.get_mut(&parent) {
                children.retain(|child| child.as_ref() != id);
                if children.is_empty() {
                    self.by_parent.remove(&parent);
                }
            }
        }
    }
    fn record(&mut self, id: &str, parent: &str) {
        self.ids.insert(id.into(), parent.into());
        self.by_parent.entry(parent.into()).or_default().push(id.into());
    }
}

impl ChildrenCache {
    fn bytes(&self) -> usize {
        self.parent.len()
            + std::mem::size_of_val(&*self.ids)
            + self.ids.iter().map(|id| id.len()).sum::<usize>()
            + self.dirty.capacity() * std::mem::size_of::<Box<str>>()
            + self.dirty.iter().map(|id| id.len()).sum::<usize>()
    }
}

impl Clone for NodeMap {
    fn clone(&self) -> Self {
        Self {
            epoch: self.epoch,
            header_epoch: std::cell::Cell::new(NEXT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed)),
            records: self.records.clone(),
            hashes: self.hashes.clone(),
            orphan_cache: self.orphan_cache.clone(),
            ..Self::default()
        }
    }
}

impl NodeMap {
    /// Identifies this map's content: unchanged since the last call when the
    /// value is the same (copies share it until either side mutates).
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    /// See `header_epoch`: equal values mean no header or membership change between.
    pub(crate) fn header_epoch(&self) -> u64 {
        let pending = std::mem::take(&mut *self.header_pending.borrow_mut());
        let mut changed = false;
        for (id, before) in &pending {
            if self.header_hash(id) != *before {
                self.log_header(id);
                changed = true;
            }
        }
        if changed {
            self.header_epoch
                .set(NEXT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        }
        self.header_epoch.get()
    }
    /// The current end of the header log.
    pub(crate) fn header_mark(&self) -> HeaderMark {
        self.header_epoch();
        let log = self.header_log.borrow();
        HeaderMark { instance: log.instance, position: log.start + log.ids.len() as u64 }
    }
    /// Whether an id whose header changed since `mark` is `relevant`; `None`
    /// when that is unknown (another map, or the log moved past the mark).
    pub(crate) fn header_changes_since(
        &self,
        mark: HeaderMark,
        mut relevant: impl FnMut(&str) -> bool,
    ) -> Option<bool> {
        self.header_epoch();
        let log = self.header_log.borrow();
        if mark.instance != log.instance || mark.position < log.start {
            return None;
        }
        let skip = usize::try_from(mark.position - log.start).ok()?;
        if skip > log.ids.len() {
            return None;
        }
        Some(log.ids.range(skip..).any(|id| relevant(id)))
    }
    fn log_header(&self, id: &str) {
        let mut log = self.header_log.borrow_mut();
        if log.ids.len() >= MAX_HEADER_LOG {
            let half = log.ids.len() / 2;
            log.ids.drain(..half);
            log.start += half as u64;
        }
        log.ids.push_back(id.into());
    }
    /// A header change that names no single id: every mark becomes unknown.
    fn bump_header(&mut self) {
        let log = self.header_log.get_mut();
        log.start += log.ids.len() as u64 + 1;
        log.ids.clear();
        self.header_pending.get_mut().clear();
        self.header_epoch
            .set(NEXT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    }
    /// A change to `id`'s header (or whether it exists).
    fn bump_header_for(&mut self, id: &str) {
        let pending = std::mem::take(self.header_pending.get_mut());
        for (pending_id, before) in &pending {
            if self.header_hash(pending_id) != *before {
                self.log_header(pending_id);
            }
        }
        self.log_header(id);
        self.header_epoch
            .set(NEXT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    }
    /// A write to `id` that may change its header: checked when the epoch is read.
    fn note_header_write(&mut self, id: &str) {
        const MAX_PENDING: usize = 4096;
        if self.header_pending.get_mut().contains_key(id) {
            return;
        }
        if self.header_pending.get_mut().len() >= MAX_PENDING {
            self.bump_header();
            return;
        }
        let before = self.header_hash(id);
        self.header_pending.get_mut().insert(id.into(), before);
    }
    fn header_hash(&self, id: &str) -> u64 {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map_or(0, |entry| {
                self.hashes.hash_one((
                    entry.class_name(),
                    entry.header_name(),
                    entry.parent_str(),
                    entry.destroyed(),
                    entry.is_parent_detached(),
                )) | 1
            })
    }
    fn bump_epoch(&mut self) {
        self.epoch = NEXT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    /// A mutation of one node: also noted in the change log.
    fn bump_epoch_for(&mut self, id: &str) {
        self.bump_epoch();
        if let Some(log) = self.sync_log.get_mut() {
            log.record(id);
        }
        let tag_index = self.tag_index.get_mut();
        if let Some(index) = tag_index {
            if !index.dirty.contains(id) {
                if index.dirty.len() >= TAG_INDEX_MAX_DIRTY {
                    *tag_index = None;
                } else {
                    index.dirty.insert(id.into());
                }
            }
        }
        let log = self.changes.get_mut();
        if log.overflow {
            return;
        }
        if log.ids.len() >= CHANGE_LOG_LIMIT {
            log.overflow = true;
            log.ids = Vec::new();
        } else if log.ids.last().map(|last| last.as_ref()) != Some(id) {
            log.ids.push(id.into());
        }
    }
    /// A mutation that may touch any node.
    fn bump_epoch_all(&mut self) {
        self.bump_epoch();
        if let Some(log) = self.sync_log.get_mut() {
            log.reset();
        }
        *self.tag_index.get_mut() = None;
        let log = self.changes.get_mut();
        log.overflow = true;
        log.ids = Vec::new();
    }
    /// Nodes changed since the last call, or `None` when the log cannot say
    /// (bulk changes, a copied map, or too many changes): rebuild everything.
    /// One consumer (the raycast cache) drains it.
    pub(crate) fn take_changes(&self) -> Option<Vec<Box<str>>> {
        let mut log = self.changes.borrow_mut();
        let ids = std::mem::take(&mut log.ids);
        if std::mem::replace(&mut log.overflow, false) {
            return None;
        }
        Some(ids)
    }
    /// The current end of this map's sync log, starting the log if it is off.
    pub(crate) fn sync_cursor(&self) -> SyncCursor {
        let mut slot = self.sync_log.borrow_mut();
        let log = slot.get_or_insert_with(|| SyncLog {
            id: NEXT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            start: 0,
            ids: Vec::new(),
            handed_out: 0,
        });
        log.handed_out = log.end();
        (log.id, log.end())
    }
    /// Calls `visit` with every id mutated since `cursor` (repeats possible).
    /// False, without calling it, when the log cannot say: another map or log,
    /// a position already dropped, or a bulk change since.
    pub(crate) fn changes_since(&self, cursor: SyncCursor, mut visit: impl FnMut(&str)) -> bool {
        let slot = self.sync_log.borrow();
        let Some(log) = slot.as_ref() else { return false };
        if log.id != cursor.0 || cursor.1 < log.start || cursor.1 > log.end() {
            return false;
        }
        for id in &log.ids[(cursor.1 - log.start) as usize..] {
            visit(id);
        }
        true
    }
    fn forget_class(&mut self, class: &str) {
        let class_cache = self.class_cache.get_mut();
        if !class_cache.is_empty() {
            class_cache.retain(|(cached, _)| cached.as_ref() != class);
            if class_cache.is_empty() {
                *class_cache = Vec::new();
            }
        }
        // Member keys are one or more class names joined by NUL.
        let members_cache = self.class_members_cache.get_mut();
        if !members_cache.is_empty() {
            members_cache.retain(|(cached, _)| !cached.split('\0').any(|cached| cached == class));
            if members_cache.is_empty() {
                *members_cache = Vec::new();
            }
        }
    }
    fn forget_class_of(&mut self, id: &str) {
        let class_cache = self.class_cache.get_mut();
        let members_cache = self.class_members_cache.get_mut();
        if class_cache.is_empty() && members_cache.is_empty() {
            return;
        }
        let Some(entry) = self
            .records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
        else {
            return;
        };
        let class = entry.class_name();
        if !class_cache.is_empty() {
            class_cache.retain(|(cached, _)| cached.as_ref() != class);
            if class_cache.is_empty() {
                *class_cache = Vec::new();
            }
        }
        if !members_cache.is_empty() {
            members_cache.retain(|(cached, _)| !cached.split('\0').any(|cached| cached == class));
            if members_cache.is_empty() {
                *members_cache = Vec::new();
            }
        }
    }
    /// Cached class member lists follow table iteration order, which only a resize
    /// changes (inserting or removing one entry leaves every other entry in place).
    fn forget_members_if_resized(&mut self, capacity_before: usize) {
        if self.records.capacity() != capacity_before && !self.class_members_cache.get_mut().is_empty() {
            *self.class_members_cache.get_mut() = Vec::new();
        }
    }
    fn maybe_shrink_records(&mut self) {
        let before = self.records.capacity();
        self.maybe_shrink_records_inner();
        self.forget_members_if_resized(before);
    }
    fn maybe_shrink_records_inner(&mut self) {
        let cap = self.records.capacity();
        let len = self.records.len();
        if len == 0 {
            if cap > 0 {
                self.records = HashTable::new();
            }
        } else if cap >= 64 && len.saturating_mul(4) <= cap {
            let target = len.saturating_mul(2).max(16);
            let hashes = &self.hashes;
            self.records
                .shrink_to(target, |entry| hashes.hash_one(entry.id()));
        }
    }
    fn invalidate_child_index(&mut self) {
        *self.child_index.get_mut() = None;
        self.scans_since_mutation.set(0);
    }
    /// A single record may change (or disappear) without moving in the order:
    /// journal it instead of discarding the whole index.
    fn mark_child_index_dirty(&mut self, id: &str) {
        if self.child_index.get_mut().is_none() {
            return;
        }
        let before = self.index_parent(id);
        let Some(index) = self.child_index.get_mut() else {
            return;
        };
        if index.dirty.iter().any(|(dirty, _)| dirty.as_ref() == id) {
            return;
        }
        if index.dirty.len() >= CHILD_INDEX_MAX_DIRTY && !self.reconcile_child_index() {
            self.invalidate_child_index();
            return;
        }
        if let Some(index) = self.child_index.get_mut() {
            index.dirty.push((id.into(), before));
        }
    }
    /// The parent `id` is indexed under: none for a destroyed or unknown record.
    /// Same membership rule as `NodeEntry::is_child` and `ensure_child_index`.
    fn index_parent(&self, id: &str) -> Option<Box<str>> {
        let entry = self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id)?;
        if entry.destroyed() {
            return None;
        }
        entry.parent_str().map(|parent| parent.into_owned().into_boxed_str())
    }
    /// `reconcile_child_index`, and records that really moved are moved within the
    /// index: the old position comes from the old parent's list, so no scan is needed.
    /// False only when a moved record cannot be placed (it was not indexed before).
    fn reconcile_child_index_in<S: AsRef<str>>(&self, order: &[S]) -> bool {
        let mut slot = self.child_index.borrow_mut();
        let Some(index) = slot.as_mut() else {
            return true;
        };
        if index.dirty.is_empty() {
            return true;
        }
        for (id, before) in std::mem::take(&mut index.dirty) {
            let now = self.index_parent(&id);
            if now.as_deref() == before.as_deref() {
                continue;
            }
            let mut position = None;
            if let Some(before) = before {
                if let Some(list) = index.parents.get_mut(&before) {
                    if let Some(at) = list.iter().position(|&position| {
                        order.get(position as usize).is_some_and(|other| other.as_ref() == &*id)
                    }) {
                        position = Some(list.remove(at));
                        if list.is_empty() {
                            index.parents.remove(&before);
                        }
                    }
                }
            }
            let Some(now) = now else {
                continue;
            };
            // Not indexed under its old parent (it had none, or it arrived after the
            // build): find it in the order, newest first, where new instances are.
            let position = match position {
                Some(position) => position,
                None => match order.iter().rposition(|other| other.as_ref() == &*id) {
                    Some(position) if position <= u32::MAX as usize => position as u32,
                    _ => return false,
                },
            };
            let list = index.parents.entry(now).or_default();
            if let Err(at) = list.binary_search(&position) {
                list.insert(at, position);
            }
        }
        true
    }
    /// Forget journaled records whose parent is what it was when they were
    /// marked (most mutations change a property, not the hierarchy). False when
    /// one really moved: the index must then be rebuilt.
    fn reconcile_child_index(&self) -> bool {
        let mut slot = self.child_index.borrow_mut();
        let Some(index) = slot.as_mut() else {
            return true;
        };
        if index
            .dirty
            .iter()
            .any(|(id, before)| self.index_parent(id).as_deref() != before.as_deref())
        {
            return false;
        }
        index.dirty = Vec::new();
        true
    }
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            records: HashTable::with_capacity(capacity),
            ..Self::default()
        }
    }
    pub fn len(&self) -> usize {
        self.records.len()
    }
    pub fn capacity(&self) -> usize {
        self.records.capacity()
    }
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
    #[inline]
    /// Class, name, parent and destroyed flag, read from the record without
    /// building a temporary node.
    pub fn header_fields(
        &self,
        id: &str,
    ) -> Option<(&str, std::borrow::Cow<'_, str>, Option<std::borrow::Cow<'_, str>>, bool)> {
        let entry = self.entry(id)?;
        Some((entry.class_name(), entry.header_name(), entry.parent_str(), entry.destroyed()))
    }
    /// Whether the instance may have attributes or tags (a save reads them only for these).
    pub(crate) fn may_have_attributes_or_tags(&self, id: &str) -> bool {
        self.entry(id).is_some_and(|entry| entry.has_any_attribute() || entry.has_any_tag())
    }
    pub(super) fn entry(&self, id: &str) -> Option<&NodeEntry> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(Rc::as_ref)
    }
    pub(super) fn save_entry(&self, id: &str) -> SavedEntry {
        SavedEntry(
            self.records
                .find(self.hashes.hash_one(id), |entry| entry.id() == id)
                .cloned(),
        )
    }
    pub(super) fn restore_entry(&mut self, id: &str, saved: SavedEntry) {
        self.bump_header_for(id);
        self.bump_epoch_for(id);
        self.tracked_classes.get_mut().clear();
        self.tracked_version.set(self.tracked_version.get() + 1);
        self.invalidate_child_index();
        self.orphan_cache.get_mut().take();
        *self.children_cache.get_mut() = std::collections::VecDeque::new();
        self.forget_class_of(id);
        *self.class_members_cache.get_mut() = Vec::new();
        let hash = self.hashes.hash_one(id);
        match saved.0 {
            Some(entry) => {
                self.forget_class(entry.class_name());
                if let Some(slot) = self.records.find_mut(hash, |e| e.id() == id) {
                    *slot = entry;
                } else {
                    let hashes = &self.hashes;
                    self.records
                        .insert_unique(hash, entry, |e| hashes.hash_one(e.id()));
                }
            }
            None => {
                if let Ok(found) = self.records.find_entry(hash, |e| e.id() == id) {
                    found.remove();
                    self.maybe_shrink_records();
                }
            }
        }
    }
    /// True when both maps hold the very same record for `id` (one is an
    /// untouched copy of the other's), or neither has it.
    pub(super) fn same_entry(&self, id: &str, other: &NodeMap) -> bool {
        let mine = self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
        let theirs = other.records.find(other.hashes.hash_one(id), |entry| entry.id() == id);
        match (mine, theirs) {
            (Some(mine), Some(theirs)) => Rc::ptr_eq(mine, theirs),
            (None, None) => true,
            _ => false,
        }
    }
    /// Make `id` what `source` holds for it (sharing its record), or remove it
    /// when `source` has none. Keeps this map's caches, invalidating only what
    /// one changed record can affect, like `insert`/`get_mut` and `remove`.
    pub(super) fn adopt_entry(&mut self, id: &str, source: &NodeMap) {
        let entry = source
            .records
            .find(source.hashes.hash_one(id), |entry| entry.id() == id)
            .cloned();
        let hash = self.hashes.hash_one(id);
        let existed = self.records.find(hash, |e| e.id() == id).is_some();
        let Some(entry) = entry else {
            if existed {
                self.remove_entry(id);
            }
            return;
        };
        self.bump_header_for(id);
        if !self.tracked_classes.get_mut().is_empty() {
            let old = self.class_name(id).map(str::to_owned);
            self.track_class_change(id, old.as_deref(), Some(entry.class_name()));
        }
        if existed {
            // Same bookkeeping as `get_mut`, which may change any field too.
            self.note_mutation(id);
        } else {
            self.bump_epoch_for(id);
            if let Some(cache) = self.orphan_cache.get_mut() {
                cache.arrived(id);
            }
            if !self.children_cache.get_mut().is_empty() {
                *self.children_cache.get_mut() = std::collections::VecDeque::new();
            }
        }
        self.forget_class(entry.class_name());
        if let Some(slot) = self.records.find_mut(hash, |e| e.id() == id) {
            *slot = entry;
            return;
        }
        let capacity = self.records.capacity();
        let hashes = &self.hashes;
        self.records
            .insert_unique(hash, entry, |e| hashes.hash_one(e.id()));
        self.forget_members_if_resized(capacity);
    }
    /// Ids whose parent is `parent` while `parent` is not in this map.
    pub(super) fn orphans_naming(&self, parent: &str) -> Vec<String> {
        self.with_orphans(|cache| {
            cache
                .by_parent
                .get(parent)
                .map(|children| children.iter().map(|id| (**id).to_owned()).collect())
                .unwrap_or_default()
        })
    }
    /// The caller has just detached every orphan: start the orphan cache empty
    /// instead of rebuilding it from a scan.
    pub(super) fn assume_no_orphans(&mut self) {
        *self.orphan_cache.get_mut() = Some(OrphanCache::default());
    }
    pub(super) fn bootstrap_projected_stub(
        &mut self,
        projected: crate::engine_world_projection::ProjectedNode,
        flags: u8,
    ) {
        self.bump_header_for(projected.id());
        self.bump_epoch_for(projected.id());
        if !self.tracked_classes.get_mut().is_empty() {
            let old = self.class_name(projected.id()).map(str::to_owned);
            self.track_class_change(projected.id(), old.as_deref(), Some(projected.class_name()));
        }
        let entry = Rc::new(NodeEntry::from_projected_stub(projected, flags));
        let hash = self.hashes.hash_one(entry.id());
        if let Some(slot) = self.records.find_mut(hash, |e| e.id() == entry.id()) {
            *slot = entry;
            return;
        }
        let hashes = &self.hashes;
        self.records
            .insert_unique(hash, entry, |e| hashes.hash_one(e.id()));
    }
    pub(super) fn insert_projected_stub(
        &mut self,
        projected: crate::engine_world_projection::ProjectedNode,
        flags: u8,
    ) {
        self.bump_header_for(projected.id());
        self.bump_epoch_for(projected.id());
        if self.contains_key(projected.id()) {
            self.mark_child_index_dirty(projected.id());
        }
        if let Some(cache) = self.orphan_cache.get_mut() {
            cache.arrived(projected.id());
        }
        if !self.tracked_classes.get_mut().is_empty() {
            let old = self.class_name(projected.id()).map(str::to_owned);
            self.track_class_change(projected.id(), old.as_deref(), Some(projected.class_name()));
        }
        if !self.children_cache.get_mut().is_empty() {
            *self.children_cache.get_mut() = std::collections::VecDeque::new();
        }
        self.forget_class_of(projected.id());
        self.forget_class(projected.class_name());
        let entry = Rc::new(NodeEntry::from_projected_stub(projected, flags));
        let hash = self.hashes.hash_one(entry.id());
        if let Some(slot) = self.records.find_mut(hash, |e| e.id() == entry.id()) {
            *slot = entry;
            return;
        }
        let capacity = self.records.capacity();
        let hashes = &self.hashes;
        self.records
            .insert_unique(hash, entry, |e| hashes.hash_one(e.id()));
        self.forget_members_if_resized(capacity);
    }
    pub(super) fn update_stub_projected(
        &mut self,
        id: &str,
        projected: crate::engine_world_projection::ProjectedNode,
    ) {
        self.note_header_write(id);
        self.bump_epoch_for(id);
        self.note_mutation(id);
        if let Some(entry) = self
            .records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
        {
            Rc::make_mut(entry).update_stub_projected(projected);
        }
    }
    pub(super) fn destroy_stub_in_place(&mut self, id: &str) -> bool {
        self.note_header_write(id);
        self.bump_epoch_for(id);
        let is_stub = self
            .records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.is_stub());
        if !is_stub {
            return false;
        }
        self.note_mutation(id);
        if let Some(entry) = self
            .records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
        {
            Rc::make_mut(entry).mark_stub_destroyed();
            return true;
        }
        false
    }
    pub fn contains_key(&self, id: &str) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some()
    }
    pub fn get(&self, id: &str) -> Option<&Node> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.node())
    }
    /// Read a node without expanding an untouched received record into a
    /// cached wrapper. Use for read-only paths that run over many instances.
    pub fn with_node<R>(&self, id: &str, read: impl FnOnce(&Node) -> R) -> Option<R> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.with_node(read))
    }
    /// Inspect an existing wrapper without expanding a shared received record.
    pub fn peek(&self, id: &str) -> Option<&Node> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .and_then(|entry| entry.peek_node())
    }
    pub(crate) fn projected(
        &self,
        id: &str,
    ) -> Option<&crate::engine_world_projection::ProjectedNode> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .and_then(|entry| entry.projected())
    }
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Node> {
        self.note_header_write(id);
        self.bump_epoch_for(id);
        self.note_mutation(id);
        self.records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| Rc::make_mut(entry).node_mut())
    }
    /// Clear an orphan's parent without expanding its shared record (same
    /// cache bookkeeping as `get_mut`). False when `id` is unknown.
    pub fn detach_orphan(&mut self, id: &str) -> bool {
        self.note_header_write(id);
        self.bump_epoch_for(id);
        self.note_mutation(id);
        match self.records.find_mut(self.hashes.hash_one(id), |entry| entry.id() == id) {
            Some(entry) => {
                Rc::make_mut(entry).detach_orphan();
                true
            }
            None => false,
        }
    }
    /// Local data for a write that changes no header field (not `Name`,
    /// `Parent` or lifecycle flags). An untouched received record keeps its
    /// shared form plus this data, instead of a full wrapper. Same cache
    /// bookkeeping as `get_mut`.
    pub fn data_mut(&mut self, id: &str) -> Option<&mut super::NodeData> {
        self.bump_epoch_for(id);
        self.note_mutation(id);
        self.records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| Rc::make_mut(entry).data_mut())
    }
    /// `data_mut` for a pose write (CFrame, C0/C1, Transform and the like),
    /// which changes neither the hierarchy, the class nor the lifecycle: only
    /// the change logs move. The child index, children and class caches stay
    /// valid; marking them for every animated joint every frame was a tenth of
    /// an animated game's frame.
    pub fn pose_data_mut(&mut self, id: &str) -> Option<&mut super::NodeData> {
        self.bump_epoch_for(id);
        self.records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| Rc::make_mut(entry).data_mut())
    }
    /// True when the node has local state (a full wrapper or a write
    /// overlay). Unlike `peek`, this never expands an overlay.
    pub fn is_materialized(&self, id: &str) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.is_materialized())
    }
    /// Run `check` on a node's local data (a full wrapper's `data` or a write
    /// overlay) without expanding the overlay. False when there is none. A
    /// plain `fn` cannot reach this map, so it cannot expand the overlay while
    /// it reads it.
    pub fn local_data_matches(
        &self,
        id: &str,
        check: fn(&super::NodeData, Option<&crate::engine_world_projection::ProjectedNode>) -> bool,
    ) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.local_data_matches(check))
    }
    /// A node's local revision without expanding a write overlay.
    pub fn local_revision(&self, id: &str) -> Option<u64> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.local_revision())
    }
    fn track_class_change(&mut self, id: &str, old: Option<&str>, new: Option<&str>) {
        let tracked = self.tracked_classes.get_mut();
        if tracked.is_empty() || old == new {
            return;
        }
        self.tracked_version.set(self.tracked_version.get() + 1);
        if let Some(set) = old.and_then(|class| tracked.get_mut(class)) {
            set.remove(id);
        }
        if let Some(set) = new.and_then(|class| tracked.get_mut(class)) {
            set.insert(id.into());
        }
    }
    /// How many entries are of any of `classes` (the size of `class_ids_unordered`).
    pub fn class_count(&self, classes: &[&str]) -> usize {
        let (at, len, version, count) = self.class_count_memo.get();
        if at == classes.as_ptr() as usize && len == classes.len() && version == self.tracked_version.get() {
            return count;
        }
        let mut tracked = self.tracked_classes.borrow_mut();
        self.track_classes(&mut tracked, classes);
        let count = classes
            .iter()
            .map(|class| tracked.get(*class).map_or(0, |set| set.len()))
            .sum();
        self.class_count_memo
            .set((classes.as_ptr() as usize, classes.len(), self.tracked_version.get(), count));
        count
    }
    /// The ids of entries of any of `classes`, in no particular order (same membership as
    /// `class_ids_any`: class only, destroyed entries included).
    pub fn class_ids_unordered(&self, classes: &[&str]) -> Vec<String> {
        let mut tracked = self.tracked_classes.borrow_mut();
        self.track_classes(&mut tracked, classes);
        let mut out = Vec::new();
        for class in classes {
            if let Some(set) = tracked.get(*class) {
                out.extend(set.iter().map(|id| id.to_string()));
            }
        }
        out
    }
    /// Start tracking the classes among `classes` not tracked yet, with one scan
    /// for all of them (a joint graph asks about a hundred leaf classes at once).
    fn track_classes(
        &self,
        tracked: &mut std::collections::HashMap<Box<str>, std::collections::HashSet<Box<str>>>,
        classes: &[&str],
    ) {
        let missing: std::collections::HashSet<&str> = classes
            .iter()
            .copied()
            .filter(|class| !tracked.contains_key(*class))
            .collect();
        if missing.is_empty() {
            return;
        }
        self.tracked_version.set(self.tracked_version.get() + 1);
        for class in &missing {
            tracked.insert((*class).into(), Default::default());
        }
        for entry in self.records.iter() {
            let class = entry.class_name();
            if missing.contains(class) {
                if let Some(set) = tracked.get_mut(class) {
                    set.insert(entry.id().into());
                }
            }
        }
    }
    fn note_mutation(&mut self, id: &str) {
        self.bump_epoch_for(id);
        self.mark_child_index_dirty(id);
        let limit = MAX_ORPHAN_DIRTY_IDS.max(self.records.len() / 4);
        if let Some(cache) = self.orphan_cache.get_mut() {
            if cache.dirty.len() < limit && id.len() <= MAX_CACHED_ID_BYTES {
                cache.mark(id);
            } else {
                self.orphan_cache.get_mut().take();
            }
        }
        self.forget_class_of(id);
        // Most mutable accesses change a property, not the hierarchy. Recheck
        // just those IDs on the next read instead of scanning the whole world.
        self.children_cache.get_mut().retain_mut(|cache| {
            if !cache.dirty.iter().any(|dirty| dirty.as_ref() == id) {
                if cache.dirty.len() < MAX_DIRTY_IDS && id.len() <= MAX_CACHED_ID_BYTES {
                    cache.dirty.push(id.into());
                } else {
                    return false;
                }
            }
            true
        });
        if self.children_cache.get_mut().is_empty() {
            *self.children_cache.get_mut() = std::collections::VecDeque::new();
        }
    }
    pub fn insert(&mut self, id: String, node: Node) -> Option<Node> {
        self.bump_header_for(&id);
        self.bump_epoch_for(&id);
        // A brand-new id joins the child index when the order slice grows
        // (`ensure_child_index` extends it); a replacement may move parents.
        if self.contains_key(&id) {
            self.mark_child_index_dirty(&id);
        }
        if let Some(cache) = self.orphan_cache.get_mut() {
            cache.arrived(&id);
        }
        if !self.tracked_classes.get_mut().is_empty() {
            let old = self.class_name(&id).map(str::to_owned);
            self.track_class_change(&id, old.as_deref(), Some(&node.class_name.clone()));
        }
        assert_eq!(id, node.id, "node index key must match its immutable ID");
        if !self.children_cache.get_mut().is_empty() {
            *self.children_cache.get_mut() = std::collections::VecDeque::new();
        }
        self.forget_class_of(&id);
        self.forget_class(&node.class_name);
        // Member lists keep table iteration order; only growth reorders it (below).
        let hash = self.hashes.hash_one(&id);
        if let Some(slot) = self.records.find_mut(hash, |entry| entry.id() == id) {
            return Some(
                Rc::unwrap_or_clone(std::mem::replace(slot, Rc::new(NodeEntry::new(node))))
                    .into_node(),
            );
        }
        let capacity = self.records.capacity();
        self.records
            .insert_unique(hash, Rc::new(NodeEntry::new(node)), |entry| {
                self.hashes.hash_one(entry.id())
            });
        self.forget_members_if_resized(capacity);
        None
    }
    /// Drop pristine wrappers for received parts and far decorative/constraint
    /// leaf children further than `keep_radius` (in XZ) from `origin` back to
    /// their shared record. Local overrides, attributes, revisions and nearby
    /// geometry stay fully materialized.
    pub fn prune_far(&mut self, origin: Option<[f64; 3]>, keep_radius: f64, budget: usize) -> usize {
        // Pruning keeps values (a pristine wrapper becomes the identical shared record), so
        // the epoch moves, with just the pruned ids logged, only when something was pruned.
        // Pruning only compacts pristine entries, whose parent is the received one, so the
        // child index stays valid (dropping it here rebuilt it four times a second).
        let Some(origin) = origin else { return 0 };
        let radius2 = keep_radius * keep_radius;
        let candidates: Vec<String> = self
            .records
            .iter()
            .filter(|entry| {
                // An overlay holds local writes, so it is never pristine; do
                // not expand it just to look.
                if entry.has_overlay() {
                    return false;
                }
                let Some(node) = entry.peek_node() else {
                    return false;
                };
                if is_prunable_part(node) {
                    return is_far_part(node, origin, radius2);
                }
                if is_prunable_leaf(node) {
                    return node.parent.as_deref().is_some_and(|parent_id| {
                        self.records
                            .find(self.hashes.hash_one(parent_id), |parent| {
                                parent.id() == parent_id
                            })
                            .is_some_and(|parent_entry| {
                                if parent_entry.has_overlay() {
                                    return parent_entry
                                        .with_node(|parent_node| is_far_part(parent_node, origin, radius2));
                                }
                                match parent_entry.peek_node() {
                                    None => parent_entry.is_stub() && !parent_entry.destroyed(),
                                    Some(parent_node) => is_far_part(parent_node, origin, radius2),
                                }
                            })
                    });
                }
                false
            })
            .filter(|entry| entry.can_prune_pristine())
            .take(budget)
            .map(|entry| entry.id().to_owned())
            .collect();
        let mut pruned = 0;
        for id in candidates {
            let hash = self.hashes.hash_one(id.as_str());
            let Some(entry) = self
                .records
                .find_mut(hash, |candidate| candidate.id() == id.as_str())
            else {
                continue;
            };
            if entry.is_stub() || !entry.can_prune_pristine() {
                continue;
            }
            if Rc::make_mut(entry).prune_if_pristine() {
                pruned += 1;
                self.bump_epoch_for(&id);
            }
        }
        pruned
    }

    /// Turn up to `budget` expanded received wrappers whose header still is
    /// their record's back into the record (plus a write overlay when they
    /// hold local data); see `NodeEntry::compact_wrapper`. A wrapper read
    /// again is rebuilt on that read. Returns how many were compacted.
    ///
    /// Only entries this map alone holds: an entry shared with a fork (an
    /// Actor's world) or a saved copy would be copied, not freed.
    pub fn compact_wrappers(&mut self, budget: usize) -> usize {
        let candidates: Vec<String> = self
            .records
            .iter()
            .filter(|entry| Rc::strong_count(entry) == 1 && Rc::weak_count(entry) == 0)
            .filter(|entry| entry.can_compact_wrapper())
            .take(budget)
            .map(|entry| entry.id().to_owned())
            .collect();
        let mut compacted = 0;
        for id in candidates {
            let hash = self.hashes.hash_one(id.as_str());
            let Some(entry) = self
                .records
                .find_mut(hash, |candidate| candidate.id() == id.as_str())
            else {
                continue;
            };
            let Some(entry) = Rc::get_mut(entry) else {
                continue;
            };
            if entry.compact_wrapper() {
                compacted += 1;
                self.bump_epoch_for(&id);
            }
        }
        compacted
    }

    pub fn compact_destroyed(&mut self, id: &str) {
        self.note_header_write(id);
        self.bump_epoch_for(id);
        if let Some(entry) = self
            .records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
        {
            if entry.can_compact_destroyed() {
                Rc::make_mut(entry).compact_destroyed();
            }
        }
    }
    pub fn remove(&mut self, id: &str) -> Option<Node> {
        self.remove_entry(id)
            .map(|entry| Rc::unwrap_or_clone(entry).into_node())
    }
    fn remove_entry(&mut self, id: &str) -> Option<Rc<NodeEntry>> {
        self.bump_header_for(id);
        self.bump_epoch_for(id);
        if !self.tracked_classes.get_mut().is_empty() {
            let old = self.class_name(id).map(str::to_owned);
            self.track_class_change(id, old.as_deref(), None);
        }
        self.mark_child_index_dirty(id);
        self.orphan_cache.get_mut().take();
        if !self.children_cache.get_mut().is_empty() {
            *self.children_cache.get_mut() = std::collections::VecDeque::new();
        }
        self.forget_class_of(id);
        let removed = self
            .records
            .find_entry(self.hashes.hash_one(id), |entry| entry.id() == id)
            .ok()
            .map(|entry| entry.remove().0);
        if removed.is_some() {
            self.maybe_shrink_records();
        }
        removed
    }
    pub fn iter(&self) -> NodeIter<'_> {
        self.records.iter().map(|entry| {
            let node = entry.node();
            (&node.id, node)
        })
    }
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.records.iter().map(|entry| &entry.node().id)
    }
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.records.iter().map(|entry| entry.id())
    }
    /// Live records holding `tag`, in the same order as `ids`, without a lookup per record.
    /// Non-destroyed records carrying `tag`, from the tag index (built by one pass over
    /// every record, then kept up to date from the mutated ids).
    pub fn live_ids_with_tag<'a>(&'a self, tag: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        let find = |id: &str| self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
        let mut slot = self.tag_index.borrow_mut();
        let index = slot.get_or_insert_with(|| TagIndex {
            tagged: self
                .records
                .iter()
                .filter(|entry| !entry.destroyed() && entry.has_any_tag())
                .map(|entry| entry.id().into())
                .collect(),
            dirty: Default::default(),
        });
        for id in std::mem::take(&mut index.dirty) {
            if find(&id).is_some_and(|entry| !entry.destroyed() && entry.has_any_tag()) {
                index.tagged.insert(id);
            } else {
                index.tagged.remove(&id);
            }
        }
        let ids = index
            .tagged
            .iter()
            .filter_map(|id| find(id))
            .filter(|entry| !entry.destroyed() && entry.has_tag(tag))
            .map(|entry| entry.id())
            .collect::<Vec<_>>();
        ids.into_iter()
    }
    pub fn shared_id(&self, id: &str) -> Option<std::sync::Arc<str>> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.shared_id())
    }
    pub fn class_name(&self, id: &str) -> Option<&str> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.class_name())
    }
    pub fn header_name(&self, id: &str) -> Option<std::borrow::Cow<'_, str>> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.header_name())
    }
    pub fn name_matches(&self, id: &str, expected: &str) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.name_matches(expected))
    }
    pub fn server_owned(&self, id: &str) -> Option<bool> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.server_owned())
    }
    pub fn attributes_known(&self, id: &str) -> Option<bool> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.attributes_known())
    }
    pub fn has_tag(&self, id: &str, tag: &str) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.has_tag(tag))
    }
    pub fn attribute(&self, id: &str, key: &str) -> Option<serde_json::Value> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .and_then(|entry| entry.attribute(key))
    }
    /// Class, liveness and parent of `id` from one lookup, for ancestry walks.
    pub(crate) fn ancestry_header(&self, id: &str) -> Option<(&str, bool, Option<Cow<'_, str>>)> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| (entry.class_name(), !entry.destroyed(), entry.parent_str()))
    }
    pub(crate) fn is_live(&self, id: &str) -> bool {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| !entry.destroyed())
    }
    /// Distinguish a missing instance from an instance with no parent, without
    /// allocating a mutable wrapper for a received hierarchy notification.
    pub fn parent(&self, id: &str) -> Option<Option<String>> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.parent())
    }
    #[inline]
    pub fn parent_str(&self, id: &str) -> Option<Option<Cow<'_, str>>> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .map(|entry| entry.parent_str())
    }
    /// A hierarchy traversal needs headers, not materialized property maps.
    pub fn live_parent(&self, id: &str) -> Option<String> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .filter(|entry| !entry.destroyed())
            .and_then(|entry| entry.parent())
    }
    #[inline]
    pub fn live_parent_str(&self, id: &str) -> Option<Cow<'_, str>> {
        self.records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .filter(|entry| !entry.destroyed())
            .and_then(|entry| entry.parent_str())
    }
    /// Member fallback keeps received order and compares only the headers.
    pub fn child_named<S: AsRef<str>>(
        &self,
        parent: &str,
        name: &str,
        order: &[S],
    ) -> Option<String> {
        let epoch = self.header_epoch();
        let hash = self.hashes.hash_one((parent, name));
        {
            let mut known = self.named_children.borrow_mut();
            if known.epoch != epoch {
                known.found.clear();
                known.epoch = epoch;
            } else if let Some((_, _, found)) =
                known.found.find(hash, |(p, n, _)| &**p == parent && &**n == name)
            {
                return found.as_deref().map(str::to_owned);
            }
        }
        let found = self.child_named_uncached(parent, name, order);
        let mut known = self.named_children.borrow_mut();
        if known.found.len() >= MAX_NAMED_CHILDREN {
            known.found.clear();
        }
        let hashes = &self.hashes;
        known.found.insert_unique(
            hash,
            (parent.into(), name.into(), found.as_deref().map(Into::into)),
            |(p, n, _)| hashes.hash_one((&**p, &**n)),
        );
        found
    }
    fn child_named_uncached<S: AsRef<str>>(
        &self,
        parent: &str,
        name: &str,
        order: &[S],
    ) -> Option<String> {
        if let Some(found) = self.indexed_child_named(parent, name, order) {
            return found;
        }
        self.children(parent, order).into_iter().find(|id| {
            self.records
                .find(self.hashes.hash_one(id), |entry| entry.id() == id)
                .is_some_and(|entry| entry.matches_child_name(parent, name))
        })
    }
    /// `child_named` from the child index without listing the children: the same
    /// checks as `indexed_children`, keeping only the first match in order. None when
    /// the index cannot answer (the caller lists the children instead).
    fn indexed_child_named<S: AsRef<str>>(
        &self,
        parent: &str,
        name: &str,
        order: &[S],
    ) -> Option<Option<String>> {
        if !self.ensure_child_index(order, false) {
            return None;
        }
        if !self.reconcile_child_index_in(order) {
            self.drop_child_index();
            return None;
        }
        let index = self.child_index.borrow();
        let index_ref = index.as_ref()?;
        let positions = index_ref.parents.get(parent).map_or(&[][..], |positions| &positions[..]);
        let is_dirty = |id: &str| index_ref.dirty.iter().any(|(dirty, _)| dirty.as_ref() == id);
        let mut best: Option<(usize, &str)> = None;
        for &position in positions {
            let id = order.get(position as usize)?.as_ref();
            let entry = self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
            match entry.filter(|entry| entry.is_child(parent)) {
                Some(entry) => {
                    if best.is_none() && entry.matches_child_name(parent, name) {
                        best = Some((position as usize, entry.id()));
                    }
                }
                None if is_dirty(id) => {}
                None => {
                    drop(index);
                    self.drop_child_index();
                    return None;
                }
            }
        }
        for (dirty, _) in &index_ref.dirty {
            let dirty = dirty.as_ref();
            let Some(entry) = self.records.find(self.hashes.hash_one(dirty), |entry| entry.id() == dirty) else {
                continue;
            };
            if !entry.is_child(parent) || !entry.matches_child_name(parent, name) {
                continue;
            }
            if positions.iter().any(|&position| order.get(position as usize).is_some_and(|id| id.as_ref() == dirty)) {
                continue;
            }
            let Some(position) = order.iter().position(|id| id.as_ref() == dirty) else {
                drop(index);
                self.drop_child_index();
                return None;
            };
            if best.is_none_or(|(at, _)| position < at) {
                best = Some((position, entry.id()));
            }
        }
        Some(best.map(|(_, id)| id.to_owned()))
    }
    pub fn first_live_id_of_class(&self, class: &str) -> Option<String> {
        {
            let mut cache = self.class_cache.borrow_mut();
            if let Some(position) = cache.iter().position(|(cached, _)| cached.as_ref() == class) {
                let entry = cache.remove(position);
                let id = entry.1.as_deref().map(str::to_owned);
                cache.push(entry);
                return id;
            }
        }
        let id = self
            .records
            .iter()
            .find(|entry| entry.class_name() == class && !entry.destroyed())
            .map(|entry| entry.id().to_owned());
        if class.len() <= MAX_CACHED_ID_BYTES
            && id.as_ref().is_none_or(|found| found.len() <= MAX_CACHED_ID_BYTES)
        {
            let mut cache = self.class_cache.borrow_mut();
            if cache.len() >= MAX_CLASS_CACHE_ENTRIES {
                cache.remove(0);
            }
            cache.push((class.into(), id.as_deref().map(Into::into)));
        }
        id
    }
    /// IDs of every node of exactly `class` (destroyed ones included, like
    /// `of_class`), in table order. Cached per class until a node of that
    /// class is mutated, inserted or removed, so per-call lookups (LogService
    /// on every `print`, Players during ancestry walks) do not scan the world.
    pub fn class_ids(&self, class: &str) -> Vec<String> {
        self.class_ids_any(&[class])
    }
    /// `class_ids` for several exact classes at once, interleaved in the same
    /// table order a single `matching_class` scan would produce.
    pub fn class_ids_any(&self, classes: &[&str]) -> Vec<String> {
        let cached = |key: &str| {
            let mut cache = self.class_members_cache.borrow_mut();
            let position = cache.iter().position(|(cached, _)| cached.as_ref() == key)?;
            let entry = cache.remove(position);
            let ids = entry.1.iter().map(|id| (**id).to_owned()).collect::<Vec<_>>();
            cache.push(entry);
            Some(ids)
        };
        if let [single] = classes {
            if let Some(ids) = cached(single) {
                return ids;
            }
        }
        let key = classes.join("\0");
        if classes.len() != 1 {
            if let Some(ids) = cached(&key) {
                return ids;
            }
        }
        let ids: Vec<String> = self
            .records
            .iter()
            .filter(|entry| classes.contains(&entry.class_name()))
            .map(|entry| entry.id().to_owned())
            .collect();
        if key.len() <= MAX_CACHED_ID_BYTES && ids.len() <= MAX_CACHED_CHILDREN {
            let mut cache = self.class_members_cache.borrow_mut();
            if cache.len() >= MAX_CLASS_CACHE_ENTRIES {
                cache.remove(0);
            }
            let compact: Box<[Box<str>]> = ids.iter().map(|id| id.as_str().into()).collect();
            cache.push((key.into(), compact));
        }
        ids
    }
    pub fn first_live_of_class(&self, class: &str) -> Option<&Node> {
        self.first_live_id_of_class(class)
            .and_then(|id| self.get(&id))
    }
    pub fn of_class<'a>(&'a self, class: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.records
            .iter()
            .filter(move |entry| entry.class_name() == class)
            .map(|entry| entry.node())
    }
    pub fn matching_class_ids<'a>(
        &'a self,
        predicate: impl Fn(&str) -> bool + 'a,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.records
            .iter()
            .filter(move |entry| predicate(entry.class_name()))
            .map(|entry| entry.id())
    }
    pub fn matching_class<'a>(
        &'a self,
        predicate: impl Fn(&str) -> bool + 'a,
    ) -> impl Iterator<Item = &'a Node> + 'a {
        self.records
            .iter()
            .filter(move |entry| predicate(entry.class_name()))
            .map(|entry| entry.node())
    }
    pub fn materialized_count(&self) -> usize {
        self.records
            .iter()
            .filter(|entry| entry.is_materialized())
            .count()
    }
    /// Entries holding only a write overlay over their shared record.
    pub fn overlay_count(&self) -> usize {
        self.records.iter().filter(|entry| entry.has_overlay()).count()
    }
    /// Live instances with collection tags in their local data (full or
    /// overlay), as `materialized_values` would list them, without expanding
    /// overlays into full wrappers.
    pub fn live_local_tags(&self) -> Vec<(String, Vec<String>)> {
        self.records
            .iter()
            .filter_map(|entry| {
                let tags = if let Some(node) = entry.full_node() {
                    &node.collection_tags
                } else {
                    &entry.overlay_data()?.collection_tags
                };
                (!entry.destroyed() && entry.collection_tags_known() && !tags.is_empty())
                    .then(|| (entry.id().to_owned(), tags.clone()))
            })
            .collect()
    }
    pub fn materialized_values(&self) -> impl Iterator<Item = &Node> {
        self.records.iter().filter_map(|entry| entry.peek_node())
    }
    pub fn child_ids(&self, parent: &str) -> Vec<String> {
        self.records
            .iter()
            .filter(|entry| entry.is_child(parent))
            .map(|entry| entry.id().to_owned())
            .collect()
    }
    pub fn values(&self) -> NodeValues<'_> {
        self.records.iter().map(|entry| entry.node())
    }
    pub fn values_mut(&mut self) -> NodeValuesMut<'_> {
        self.bump_header();
        self.bump_epoch_all();
        self.tracked_classes.get_mut().clear();
        self.tracked_version.set(self.tracked_version.get() + 1);
        self.invalidate_child_index();
        self.orphan_cache.get_mut().take();
        *self.children_cache.get_mut() = std::collections::VecDeque::new();
        *self.class_cache.get_mut() = Vec::new();
        *self.class_members_cache.get_mut() = Vec::new();
        self.records
            .iter_mut()
            .map(|entry| Rc::make_mut(entry).node_mut())
    }

    /// Missing-parent membership changes only with headers/index membership.
    fn with_orphans<R>(&self, read: impl FnOnce(&OrphanCache) -> R) -> R {
        let parent_of = |id: &str| -> Option<Box<str>> {
            let parent = self.parent_str(id).flatten()?;
            (!self.contains_key(parent.as_ref())).then(|| Box::from(parent.as_ref()))
        };
        let mut slot = self.orphan_cache.borrow_mut();
        if let Some(cache) = slot.as_mut() {
            for id in std::mem::take(&mut cache.dirty) {
                cache.forget(&id);
                if let Some(parent) = parent_of(&id) {
                    cache.record(&id, &parent);
                }
            }
            if cache.dirty.capacity() > 64 {
                cache.dirty = Default::default();
            }
        } else {
            let mut cache = OrphanCache::default();
            for id in self.ids() {
                if let Some(parent) = parent_of(id) {
                    cache.record(id, &parent);
                }
            }
            *slot = Some(cache);
        }
        let result = read(slot.as_ref().unwrap());
        if slot.as_ref().unwrap().ids.len() > MAX_ORPHAN_CACHE_IDS {
            slot.take();
        }
        result
    }
    pub fn orphan_ids(&self) -> Vec<String> {
        self.with_orphans(|cache| cache.ids.keys().map(|s| (**s).to_owned()).collect())
    }
    /// The parent ids that orphans name but that are not in the map.
    pub fn orphan_parents(&self) -> std::collections::HashSet<String> {
        self.with_orphans(|cache| cache.by_parent.keys().map(|s| (**s).to_owned()).collect())
    }

    /// Validate mutable accesses, including rollback and Actor writes, before
    /// reusing the cache. Returned vectors are independent of cached results.
    pub fn children<S: AsRef<str>>(&self, parent: &str, order: &[S]) -> Vec<String> {
        {
            let mut caches = self.children_cache.borrow_mut();
            if let Some(index) = caches
                .iter()
                .position(|cache| cache.parent.as_ref() == parent)
            {
                let mut cache = caches.remove(index).unwrap();
                if cache.dirty.iter().all(|id| {
                    let id = id.as_ref();
                    let was_child = cache.ids.iter().any(|child| child.as_ref() == id);
                    let is_child = self
                        .records
                        .find(self.hashes.hash_one(id), |entry| entry.id() == id)
                        .is_some_and(|entry| entry.is_child(parent));
                    was_child == is_child
                }) {
                    // Release the dirty journal buffer completely so validated
                    // cache entries never retain transient Vec capacity.
                    cache.dirty = Vec::new();
                    let result = cache.ids.iter().map(|id| (**id).to_owned()).collect();
                    caches.push_back(cache);
                    return result;
                }
            }
        }
        if let Some(result) = self.indexed_children(parent, order) {
            return result;
        }
        #[cfg(test)]
        self.child_scans.set(self.child_scans.get() + 1);
        let mut result = order
            .iter()
            .filter_map(|id| {
                let id = id.as_ref();
                self.records
                    .find(self.hashes.hash_one(id), |entry| entry.id() == id)
                    .filter(|entry| entry.is_child(parent))
                    .map(|entry| entry.id().to_owned())
            })
            .collect::<Vec<_>>();
        result.shrink_to_fit();
        // Keep short repeated paths warm in exact-sized boxed slices without
        // retaining excess Vec capacity or an all-world index.
        let bytes = parent.len()
            + result
                .iter()
                .map(|id| id.len() + std::mem::size_of::<Box<str>>())
                .sum::<usize>();
        if parent.len() <= MAX_CACHED_ID_BYTES
            && result.len() <= MAX_CACHED_CHILDREN
            && bytes <= MAX_CHILDREN_CACHE_BYTES
        {
            let entry = ChildrenCache {
                parent: parent.into(),
                ids: result.iter().map(|id| id.as_str().into()).collect(),
                dirty: Vec::new(),
            };
            let entry_bytes = entry.bytes();
            let mut caches = self.children_cache.borrow_mut();
            while caches.len() >= MAX_CHILDREN_CACHE_ENTRIES
                || entry_bytes + caches.iter().map(ChildrenCache::bytes).sum::<usize>()
                    > MAX_CHILDREN_CACHE_BYTES
            {
                if caches.pop_front().is_none() {
                    break;
                }
            }
            caches.push_back(entry);
            if caches.capacity() > MAX_CHILDREN_CACHE_ENTRIES * 2 {
                caches.shrink_to(MAX_CHILDREN_CACHE_ENTRIES);
            }
        }

        result
    }

    /// Make the child index usable for `order`. Without `force`, it is built
    /// only after repeated full scans with no mutation in between.
    fn ensure_child_index<S: AsRef<str>>(&self, order: &[S], force: bool) -> bool {
        let order_ptr = order.as_ptr() as usize;
        if self
            .child_index
            .borrow()
            .as_ref()
            .is_some_and(|index| index.order_ptr == order_ptr && index.order_len == order.len())
        {
            return true;
        }
        // The order slice only grows by appending (receipt order); a moved or
        // longer slice keeps every indexed position. Index just the new tail.
        // A shorter slice (a rolled-back delta) falls through to a rebuild.
        if let Some(index) = self.child_index.borrow_mut().as_mut() {
            if order.len() > index.order_len && order.len() <= u32::MAX as usize {
                for position in index.order_len..order.len() {
                    let id = order[position].as_ref();
                    let Some(entry) = self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id) else {
                        continue;
                    };
                    if entry.destroyed() {
                        continue;
                    }
                    let Some(owner) = entry.parent_str() else {
                        continue;
                    };
                    match index.parents.get_mut(owner.as_ref()) {
                        Some(children) => children.push(position as u32),
                        None => {
                            index.parents.insert(owner.into_owned().into_boxed_str(), vec![position as u32]);
                        }
                    }
                }
                index.order_ptr = order_ptr;
                index.order_len = order.len();
                return true;
            }
        }
        if !force {
            let scans = self.scans_since_mutation.get().saturating_add(1);
            self.scans_since_mutation.set(scans);
            if scans < CHILD_INDEX_AFTER_SCANS {
                return false;
            }
        }
        if order.len() > u32::MAX as usize {
            return false;
        }
        let mut parents: std::collections::HashMap<Box<str>, Vec<u32>, foldhash::fast::RandomState> = Default::default();
        for (position, id) in order.iter().enumerate() {
            let id = id.as_ref();
            let Some(entry) = self
                .records
                .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            else {
                continue;
            };
            // Same membership rule as `NodeEntry::is_child` and `live_parent`.
            if entry.destroyed() {
                continue;
            }
            let Some(owner) = entry.parent_str() else {
                continue;
            };
            match parents.get_mut(owner.as_ref()) {
                Some(children) => children.push(position as u32),
                None => {
                    parents.insert(owner.into_owned().into_boxed_str(), vec![position as u32]);
                }
            }
        }
        let mut compact_parents: std::collections::HashMap<Box<str>, Vec<u32>, foldhash::fast::RandomState> = parents
            .into_iter()
            .map(|(owner, mut children)| {
                children.shrink_to_fit();
                (owner, children)
            })
            .collect();
        compact_parents.shrink_to_fit();
        *self.child_index.borrow_mut() = Some(ChildIndex {
            order_ptr,
            order_len: order.len(),
            parents: compact_parents,
            dirty: Vec::new(),
        });
        true
    }

    fn drop_child_index(&self) {
        *self.child_index.borrow_mut() = None;
    }

    /// Children from the lazily built index, in `order` order. Returns None
    /// (scan instead) while the index is not warranted or cannot be trusted.
    fn indexed_children<S: AsRef<str>>(&self, parent: &str, order: &[S]) -> Option<Vec<String>> {
        if !self.ensure_child_index(order, false) {
            return None;
        }
        if !self.reconcile_child_index_in(order) {
            self.drop_child_index();
            return None;
        }
        let index = self.child_index.borrow();
        let index_ref = index.as_ref()?;
        let positions = index_ref.parents.get(parent).map_or(&[][..], |positions| &positions[..]);
        let is_dirty = |id: &str| index_ref.dirty.iter().any(|(dirty, _)| dirty.as_ref() == id);
        let mut result: Vec<(usize, String)> = Vec::with_capacity(positions.len());
        for &position in positions {
            let id = order.get(position as usize)?.as_ref();
            let entry = self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
            match entry.filter(|entry| entry.is_child(parent)) {
                Some(entry) => result.push((position as usize, entry.id().to_owned())),
                // A mutated record that left this parent (or was destroyed).
                None if is_dirty(id) => {}
                None => {
                    // The order slice changed without a map mutation.
                    drop(index);
                    self.drop_child_index();
                    return None;
                }
            }
        }
        // Mutated records that became children of `parent` since the build.
        for (dirty, _) in &index_ref.dirty {
            let dirty = dirty.as_ref();
            if result.iter().any(|(_, id)| id == dirty) {
                continue;
            }
            let Some(entry) = self.records.find(self.hashes.hash_one(dirty), |entry| entry.id() == dirty) else {
                continue;
            };
            if !entry.is_child(parent) {
                continue;
            }
            // Rare (a reparent into `parent`): place it by its order position.
            let Some(position) = order.iter().position(|id| id.as_ref() == dirty) else {
                drop(index);
                self.drop_child_index();
                return None;
            };
            let at = result.partition_point(|(existing, _)| *existing < position);
            result.insert(at, (position, entry.id().to_owned()));
        }
        Some(result.into_iter().map(|(_, id)| id).collect())
    }

    /// Breadth-first descendants of `root`: each level in `order` order, no ID
    /// twice, IDs for which `skip` is true neither listed nor descended into,
    /// stopping once more than `limit` are listed. This walks only the subtree
    /// instead of grouping the whole world by parent on every call. Returns
    /// None if the index cannot be trusted; the caller then uses its scan.
    pub fn indexed_descendants<S: AsRef<str>>(
        &self,
        root: &str,
        order: &[S],
        skip: impl Fn(&str) -> bool,
        limit: usize,
    ) -> Option<Vec<String>> {
        if !self.ensure_child_index(order, true) {
            return None;
        }
        // Settle journaled records first (property changes leave the journal and moves
        // are applied in place), so the subtree walk needs no per-record re-checks.
        // Rebuilding the whole index here on every call was a world-sized cost.
        if !self.reconcile_child_index_in(order) {
            self.drop_child_index();
        }
        if !self.ensure_child_index(order, true) {
            return None;
        }
        let index = self.child_index.borrow();
        let parents = &index.as_ref()?.parents;
        // Queue entries: (child position, parent position), ROOT for `root`.
        const ROOT: u32 = u32::MAX;
        let mut queue: Vec<(u32, u32)> = parents
            .get(root)
            .map_or_else(Vec::new, |positions| positions.iter().map(|&position| (position, ROOT)).collect());
        // A cycle guard only (the index is a tree); the fast hasher and a
        // presized set were a third of GetDescendants with SipHash growth.
        let mut seen = std::collections::HashSet::<&str, foldhash::fast::RandomState>::with_capacity_and_hasher(
            queue.len() * 4 + 16,
            Default::default(),
        );
        seen.insert(root);
        let mut result = Vec::new();
        let mut cursor = 0;
        while cursor < queue.len() {
            let (position, parent_position) = queue[cursor];
            cursor += 1;
            let id = order.get(position as usize)?.as_ref();
            let parent = if parent_position == ROOT {
                root
            } else {
                order.get(parent_position as usize)?.as_ref()
            };
            let entry = self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
            if !entry.is_some_and(|entry| entry.is_child(parent)) {
                drop(index);
                self.drop_child_index();
                return None;
            }
            if skip(id) || !seen.insert(id) {
                continue;
            }
            result.push(id.to_owned());
            if result.len() > limit {
                break;
            }
            if let Some(positions) = parents.get(id) {
                queue.extend(positions.iter().map(|&child| (child, position)));
            }
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, parent: &str) -> Node {
        Node {
            id: id.into(),
            class_name: "Folder".into(),
            name: id.into(),
            parent: Some(parent.into()),
            destroyed: false,
            server_owned: false,
            received_creation_complete: false,
            attributes_known: true,
            collection_tags_known: true,
            projected: None,
            data: None,
        }
    }

    #[test]
    fn actor_forks_share_untouched_entries_but_detach_all_mutation_paths() {
        use serde_json::json;
        let mut root = NodeMap::default();
        for id in ["a", "b", "c"] {
            let mut n = node(id, "root");
            n.attributes.insert("score".into(), json!(1));
            root.insert(id.into(), n);
        }
        let mut actor = root.clone();
        assert!(std::ptr::eq(
            root.get("a").unwrap(),
            actor.get("a").unwrap()
        ));
        actor
            .get_mut("a")
            .unwrap()
            .attributes
            .insert("score".into(), json!(2));
        assert_eq!(root.get("a").unwrap().attributes["score"], 1);
        assert_eq!(actor.get("a").unwrap().attributes["score"], 2);
        assert!(std::ptr::eq(
            root.get("b").unwrap(),
            actor.get("b").unwrap()
        ));
        let mut removed = actor.remove("b").unwrap();
        removed.attributes.insert("score".into(), json!(3));
        assert_eq!(root.get("b").unwrap().attributes["score"], 1);
        let mut previous = actor.insert("c".into(), node("c", "changed")).unwrap();
        previous.name = "detached".into();
        assert_eq!(root.get("c").unwrap().name, "c");
        assert_eq!(actor.get("c").unwrap().parent.as_deref(), Some("changed"));
        let mut second = root.clone();
        for n in second.values_mut() {
            n.destroyed = true;
        }
        assert!(root.values().all(|n| !n.destroyed));
        assert!(second.values().all(|n| n.destroyed));
        root.get_mut("b").unwrap().name = "root edited".into();
        assert_eq!(second.get("b").unwrap().name, "b");
    }

    #[test]
    fn cached_orphans_follow_parent_arrival_removal_reparent_and_actor_edits() {
        let mut root = NodeMap::default();
        root.insert("a".into(), node("a", "parent"));
        assert_eq!(root.orphan_ids(), vec!["a"]);
        root.insert("parent".into(), node("parent", "parent"));
        assert!(root.orphan_ids().is_empty());
        let mut actor = root.clone();
        actor.get_mut("a").unwrap().parent = Some("missing".into());
        assert_eq!(actor.orphan_ids(), vec!["a"]);
        assert!(root.orphan_ids().is_empty());
        root.remove("parent");
        assert_eq!(root.orphan_ids(), vec!["a"]);
        for n in root.values_mut() {
            n.parent = None;
        }
        assert!(root.orphan_ids().is_empty());
        for i in 0..140 {
            root.get_mut(&format!("absent-{i}"));
        }
        assert!(root.orphan_ids().is_empty());
    }

    #[test]
    fn named_paths_share_a_bounded_cache_and_follow_renames_and_reparents() {
        let mut nodes = NodeMap::default();
        let order = vec!["a", "b", "c", "later"];
        for (id, parent) in [("a", "root"), ("b", "a"), ("c", "b"), ("later", "b")] {
            nodes.insert(id.into(), node(id, parent));
        }
        for _ in 0..100 {
            assert_eq!(nodes.child_named("root", "a", &order).as_deref(), Some("a"));
            assert_eq!(nodes.child_named("a", "b", &order).as_deref(), Some("b"));
            assert_eq!(nodes.child_named("b", "c", &order).as_deref(), Some("c"));
            nodes.get_mut("c").unwrap().name = "c".into();
        }
        // Lookups by name are answered from the child index once it is built.
        assert!(nodes.child_scans.get() <= 3);
        nodes.get_mut("later").unwrap().name = "c".into();
        assert_eq!(nodes.child_named("b", "c", &order).as_deref(), Some("c"));
        nodes.get_mut("c").unwrap().name = "renamed".into();
        assert_eq!(
            nodes.child_named("b", "c", &order).as_deref(),
            Some("later")
        );
        nodes.get_mut("c").unwrap().parent = Some("root".into());
        assert!(nodes.child_named("b", "renamed", &order).is_none());
        assert_eq!(
            nodes.child_named("root", "renamed", &order).as_deref(),
            Some("c")
        );
        nodes.get_mut("c").unwrap().destroyed = true;
        assert!(nodes.child_named("root", "renamed", &order).is_none());
        for i in 0..100 {
            nodes.children(&format!("missing-{i}"), &order);
        }
        let caches = nodes.children_cache.borrow();
        assert!(caches.len() <= 8);
        assert!(caches.iter().map(ChildrenCache::bytes).sum::<usize>() <= 65_536);
    }

    #[test]
    fn cached_class_query_tracks_live_membership_and_missing_classes() {
        let mut nodes = NodeMap::default();
        assert!(nodes.first_live_of_class("Folder").is_none());
        nodes.insert("a".into(), node("a", "root"));
        assert_eq!(nodes.first_live_of_class("Folder").unwrap().id, "a");
        nodes.get_mut("a").unwrap().destroyed = true;
        assert!(nodes.first_live_of_class("Folder").is_none());
        nodes.get_mut("a").unwrap().destroyed = false;
        assert_eq!(nodes.first_live_of_class("Folder").unwrap().id, "a");
        nodes.get_mut("a").unwrap().class_name = "Part".into();
        assert!(nodes.first_live_of_class("Folder").is_none());
        assert_eq!(nodes.first_live_of_class("Part").unwrap().id, "a");
        nodes.remove("a");
        assert!(nodes.first_live_of_class("Part").is_none());
    }

    #[test]
    fn property_mutations_keep_cache_but_topology_changes_rebuild_it() {
        let mut nodes = NodeMap::default();
        let mut order = vec!["a".to_owned(), "b".to_owned()];
        nodes.insert("a".into(), node("a", "root"));
        nodes.insert("b".into(), node("b", "elsewhere"));
        assert_eq!(nodes.children("root", &order), vec!["a"]);
        for i in 0..200 {
            nodes.get_mut("a").unwrap().name = format!("name-{i}");
            nodes.get_mut("b").unwrap().name = format!("other-{i}");
            assert_eq!(nodes.children("root", &order), vec!["a"]);
        }
        assert_eq!(
            nodes.child_scans.get(),
            1,
            "property changes do not rescan nodes"
        );
        nodes.get_mut("b").unwrap().parent = Some("root".into());
        assert_eq!(nodes.children("root", &order), vec!["a", "b"]);
        nodes.get_mut("a").unwrap().destroyed = true;
        assert_eq!(nodes.children("root", &order), vec!["b"]);
        nodes.remove("b");
        assert!(nodes.children("root", &order).is_empty());
        nodes.insert("c".into(), node("c", "root"));
        order.push("c".into());
        assert_eq!(nodes.children("root", &order), vec!["c"]);
        // Topology queries are answered by the (dirty-journaled) child index,
        // which also absorbs the appended "c" instead of rescanning.
        assert_eq!(nodes.child_scans.get(), 3);
    }

    #[test]
    fn dirty_cache_is_bounded_and_reparent_then_restore_is_safe() {
        let mut nodes = NodeMap::default();
        let order = (0..130).map(|i| i.to_string()).collect::<Vec<_>>();
        for id in &order {
            nodes.insert(id.clone(), node(id, "root"));
        }
        assert_eq!(nodes.children("root", &order), order);
        nodes.get_mut("0").unwrap().parent = None;
        nodes.get_mut("0").unwrap().parent = Some("root".into());
        assert_eq!(nodes.children("root", &order), order);
        assert_eq!(nodes.child_scans.get(), 1);
        for id in &order {
            nodes.get_mut(id).unwrap().destroyed = true;
        }
        assert!(nodes.children_cache.borrow().is_empty());
        assert_eq!(nodes.children_cache.borrow().capacity(), 0);
        assert!(nodes.children("root", &order).is_empty());
        assert_eq!(nodes.child_scans.get(), 2);
    }

    #[test]
    fn children_cache_releases_dirty_buffer_and_respects_tight_bounds() {
        let mut nodes = NodeMap::default();
        let order = (0..20).map(|i| format!("child-{i}")).collect::<Vec<_>>();
        for id in &order {
            nodes.insert(id.clone(), node(id, "root"));
        }
        assert_eq!(nodes.children("root", &order), order);
        for id in &order {
            nodes.get_mut(id).unwrap().name = "renamed".into();
        }
        assert_eq!(nodes.children_cache.borrow()[0].dirty.len(), 20);
        assert!(nodes.children_cache.borrow()[0].dirty.capacity() >= 20);
        assert_eq!(nodes.children("root", &order), order);
        assert_eq!(nodes.children_cache.borrow()[0].dirty.capacity(), 0);

        for i in 0..20 {
            let _ = nodes.children(&format!("parent-{i}"), &order);
        }
        let caches = nodes.children_cache.borrow();
        assert!(caches.len() <= MAX_CHILDREN_CACHE_ENTRIES);
        assert!(caches.iter().map(ChildrenCache::bytes).sum::<usize>() <= MAX_CHILDREN_CACHE_BYTES);
    }

    /// The lazy child index must answer exactly like a full scan, before and
    /// after every kind of mutation and when the order slice changes.
    #[test]
    fn child_index_matches_full_scans_across_mutations() {
        fn scan(nodes: &NodeMap, parent: &str, order: &[String]) -> Vec<String> {
            order
                .iter()
                .filter(|id| nodes.records.find(nodes.hashes.hash_one(id.as_str()), |e| e.id() == id.as_str())
                    .is_some_and(|e| e.is_child(parent)))
                .cloned()
                .collect()
        }
        let mut nodes = NodeMap::default();
        let mut order = Vec::new();
        for (id, parent) in [("a", "root"), ("b", "root"), ("a1", "a"), ("a2", "a"), ("b1", "b"), ("c", "root")] {
            nodes.insert(id.into(), node(id, parent));
            order.push(id.to_owned());
        }
        let parents = ["root", "a", "b", "a1", "missing"];
        let check = |nodes: &NodeMap, order: &[String]| {
            // Enough rounds to cross the build threshold and then use the index.
            for _ in 0..(CHILD_INDEX_AFTER_SCANS + 2) {
                for parent in parents {
                    assert_eq!(nodes.children(parent, order), scan(nodes, parent, order), "parent {parent}");
                }
            }
        };
        check(&nodes, &order);
        assert!(nodes.child_index.borrow().is_some(), "repeated scans should build the index");

        // Reparent: the index survives and journals the record as dirty.
        nodes.get_mut("a2").unwrap().parent = Some("b".into());
        assert!(nodes.child_index.borrow().as_ref().unwrap().dirty.iter().any(|(id, _)| id.as_ref() == "a2"));
        check(&nodes, &order);
        // Destroy.
        nodes.get_mut("b1").unwrap().destroyed = true;
        check(&nodes, &order);
        // Insert and remove.
        nodes.insert("a3".into(), node("a3", "a"));
        order.push("a3".into());
        check(&nodes, &order);
        nodes.remove("a1");
        check(&nodes, &order);
        // A different order allocation (same content) rebuilds rather than
        // trusting positions recorded for another slice.
        let copy = order.clone();
        check(&nodes, &copy);
        assert_eq!(nodes.child_index.borrow().as_ref().unwrap().order_ptr, copy.as_ptr() as usize);
        check(&nodes, &order);
        // Reparent back and into a parent that had no children yet.
        nodes.get_mut("a2").unwrap().parent = Some("a".into());
        nodes.get_mut("c").unwrap().parent = Some("a1".into());
        check(&nodes, &order);
        // More dirty records than the journal holds drop the index; results stay exact.
        for round in 0..(CHILD_INDEX_MAX_DIRTY + 5) {
            let id = format!("extra{round}");
            nodes.insert(id.clone(), node(&id, "root"));
            order.push(id);
        }
        check(&nodes, &order);
        for round in 0..(CHILD_INDEX_MAX_DIRTY + 5) {
            nodes.get_mut(&format!("extra{round}")).unwrap().parent = Some("b".into());
        }
        check(&nodes, &order);
        // Clones (Actor forks) start without an index.
        assert!(nodes.clone().child_index.borrow().is_none());
    }

    #[test]
    fn new_instances_parented_later_keep_the_child_index() {
        let mut nodes = NodeMap::default();
        let mut order = vec!["root".to_owned()];
        nodes.insert("root".into(), node("root", "game"));
        for index in 0..200 {
            let id = format!("p{index}");
            nodes.insert(id.clone(), node(&id, "root"));
            order.push(id);
        }
        let expect = |nodes: &NodeMap, order: &[String], parent: &str| {
            let scanned: Vec<String> = order
                .iter()
                .filter(|id| nodes.get(id).is_some_and(|n| !n.destroyed && n.parent.as_deref() == Some(parent)))
                .cloned()
                .collect();
            assert_eq!(nodes.children(parent, order), scanned, "children of {parent}");
        };
        assert!(nodes.ensure_child_index(&order, true), "index built");
        expect(&nodes, &order, "root");
        for round in 0..40 {
            // Instance.new("Part") then .Parent = ...: created detached, parented next.
            let id = format!("new{round}");
            let mut detached = node(&id, "root");
            detached.parent = None;
            nodes.insert(id.clone(), detached);
            order.push(id.clone());
            expect(&nodes, &order, "root");
            nodes.get_mut(&id).unwrap().parent = Some(if round % 2 == 0 { "root".into() } else { "p3".into() });
            expect(&nodes, &order, "root");
            expect(&nodes, &order, "p3");
            assert!(nodes.child_index.borrow().is_some(), "parenting a new instance keeps the index (round {round})");
        }
        // Detached at build time, parented much later.
        nodes.get_mut("p7").unwrap().parent = None;
        expect(&nodes, &order, "root");
        nodes.get_mut("p7").unwrap().parent = Some("p3".into());
        expect(&nodes, &order, "p3");
        expect(&nodes, &order, "root");
    }

    #[test]
    fn reparents_move_within_the_child_index() {
        let mut nodes = NodeMap::default();
        let mut order = vec!["root".to_owned()];
        nodes.insert("root".into(), node("root", "game"));
        for index in 0..400 {
            let id = format!("p{index}");
            nodes.insert(id.clone(), node(&id, if index < 10 { "root" } else { "p0" }));
            order.push(id);
        }
        let expect = |nodes: &NodeMap, order: &[String], parent: &str| {
            let scanned: Vec<String> = order
                .iter()
                .filter(|id| nodes.get(id).is_some_and(|n| !n.destroyed && n.parent.as_deref() == Some(parent)))
                .cloned()
                .collect();
            assert_eq!(nodes.children(parent, order), scanned, "children of {parent}");
        };
        for _ in 0..(CHILD_INDEX_AFTER_SCANS + 1) {
            expect(&nodes, &order, "p0");
        }
        assert!(nodes.child_index.borrow().is_some());
        for round in 0..50usize {
            let id = format!("p{}", 10 + (round * 37) % 390);
            let to = format!("p{}", 1 + round % 9);
            nodes.get_mut(&id).unwrap().parent = Some(to.clone());
            expect(&nodes, &order, "p0");
            expect(&nodes, &order, &to);
            assert!(nodes.child_index.borrow().is_some(), "a reparent keeps the index (round {round})");
        }
        nodes.get_mut("p20").unwrap().parent = None;
        expect(&nodes, &order, "p0");
        nodes.get_mut("p20").unwrap().parent = Some("root".into());
        expect(&nodes, &order, "root");
    }

    #[test]
    fn property_changes_keep_the_child_index_and_a_real_move_still_counts() {
        let mut nodes = NodeMap::default();
        let mut order = vec!["root".to_owned()];
        nodes.insert("root".into(), node("root", "game"));
        for index in 0..2000 {
            let id = format!("p{index}");
            nodes.insert(id.clone(), node(&id, if index % 2 == 0 { "root" } else { "p0" }));
            order.push(id);
        }
        let expect = |nodes: &NodeMap, order: &[String], parent: &str| {
            let scanned: Vec<String> = order
                .iter()
                .filter(|id| nodes.get(id).is_some_and(|n| !n.destroyed && n.parent.as_deref() == Some(parent)))
                .cloned()
                .collect();
            assert_eq!(nodes.children(parent, order), scanned, "children of {parent}");
        };
        for _ in 0..(CHILD_INDEX_AFTER_SCANS + 1) {
            expect(&nodes, &order, "root");
        }
        assert!(nodes.child_index.borrow().is_some(), "index built");
        // Far more property-only mutations than the journal holds.
        for round in 0..3 {
            for index in 0..2000 {
                nodes.get_mut(&format!("p{index}")).unwrap().name = format!("renamed{round}");
            }
            expect(&nodes, &order, "root");
            expect(&nodes, &order, "p0");
            assert!(nodes.child_index.borrow().is_some(), "property changes keep the index");
        }
        // A real move among many property changes is still seen.
        for index in 0..300 {
            nodes.get_mut(&format!("p{index}")).unwrap().name = "again".into();
        }
        nodes.get_mut("p4").unwrap().parent = Some("p0".into());
        expect(&nodes, &order, "root");
        expect(&nodes, &order, "p0");
        nodes.get_mut("p6").unwrap().destroyed = true;
        expect(&nodes, &order, "root");
    }

    #[test]
    fn class_member_lists_survive_unrelated_inserts_and_stay_exact() {
        let mut nodes = NodeMap::default();
        let scan = |nodes: &NodeMap, class: &str| -> Vec<String> {
            nodes.ids().filter(|id| nodes.class_name(id) == Some(class)).map(str::to_owned).collect()
        };
        for index in 0..40 {
            let mut script = node(&format!("s{index}"), "root");
            script.class_name = "Script".into();
            nodes.insert(format!("s{index}"), script);
        }
        assert_eq!(nodes.class_ids_any(&["Script"]), scan(&nodes, "Script"));
        let mut kept = 0;
        for index in 0..3000 {
            let capacity = nodes.records.capacity();
            nodes.insert(format!("p{index}"), node(&format!("p{index}"), "root"));
            if nodes.records.capacity() == capacity && !nodes.class_members_cache.borrow().is_empty() {
                kept += 1;
            }
            if index % 7 == 0 {
                nodes.remove(&format!("p{}", index / 2));
            }
            if index % 97 == 0 {
                let mut script = node(&format!("t{index}"), "root");
                script.class_name = "Script".into();
                nodes.insert(format!("t{index}"), script);
            }
            assert_eq!(nodes.class_ids_any(&["Script"]), scan(&nodes, "Script"), "round {index}");
        }
        assert!(kept > 2000, "unrelated inserts keep the list ({kept})");
    }

    #[test]
    fn class_cache_holds_several_classes_and_forgets_only_the_touched_class() {
        let mut nodes = NodeMap::default();
        let mut service = node("service", "root");
        service.class_name = "MaterialService".into();
        nodes.insert("service".into(), service);
        for index in 0..20 {
            nodes.insert(format!("p{index}"), node(&format!("p{index}"), "root"));
        }
        for _ in 0..3 {
            assert_eq!(nodes.first_live_id_of_class("MaterialService").as_deref(), Some("service"));
            assert_eq!(nodes.first_live_id_of_class("MaterialVariant"), None);
        }
        assert_eq!(nodes.class_cache.borrow().len(), 2);
        // Mutating unrelated Folders keeps both entries.
        nodes.get_mut("p3").unwrap().destroyed = true;
        nodes.remove("p4");
        assert_eq!(nodes.class_cache.borrow().len(), 2);
        // Destroying the cached service forgets its class and the answer changes.
        nodes.get_mut("service").unwrap().destroyed = true;
        assert_eq!(nodes.first_live_id_of_class("MaterialService"), None);
        // Inserting a node of a cached-missing class forgets that entry too.
        let mut variant = node("variant", "root");
        variant.class_name = "MaterialVariant".into();
        nodes.insert("variant".into(), variant);
        assert_eq!(nodes.first_live_id_of_class("MaterialVariant").as_deref(), Some("variant"));
        // class_ids lists every node of the class, destroyed included, and
        // follows inserts and removals of that class.
        assert_eq!(nodes.class_ids("MaterialService"), ["service"]);
        assert_eq!(nodes.class_ids("MaterialService"), ["service"]);
        let mut second = node("second", "root");
        second.class_name = "MaterialService".into();
        nodes.insert("second".into(), second);
        let mut ids = nodes.class_ids("MaterialService");
        ids.sort();
        assert_eq!(ids, ["second", "service"]);
        nodes.remove("service");
        assert_eq!(nodes.class_ids("MaterialService"), ["second"]);
        assert!(nodes.class_ids("Missing").is_empty());
        // The cache stays bounded.
        for index in 0..(MAX_CLASS_CACHE_ENTRIES + 4) {
            let _ = nodes.first_live_id_of_class(&format!("Class{index}"));
            let _ = nodes.class_ids(&format!("Class{index}"));
        }
        assert!(nodes.class_cache.borrow().len() <= MAX_CLASS_CACHE_ENTRIES);
        assert!(nodes.class_members_cache.borrow().len() <= MAX_CLASS_CACHE_ENTRIES);
    }

    /// `indexed_descendants` must equal the whole-world grouping it replaces.
    #[test]
    fn indexed_descendants_match_the_grouping_traversal() {
        fn reference(nodes: &NodeMap, root: &str, order: &[String], skip: &dyn Fn(&str) -> bool, limit: usize) -> Vec<String> {
            let mut by_parent = std::collections::HashMap::<String, Vec<&str>>::new();
            for key in order {
                if skip(key) {
                    continue;
                }
                if let Some(parent) = nodes.live_parent(key) {
                    by_parent.entry(parent).or_default().push(key);
                }
            }
            let mut pending = by_parent.remove(root).unwrap_or_default();
            let mut result = Vec::new();
            let mut seen = std::collections::HashSet::from([root]);
            let mut cursor = 0;
            while cursor < pending.len() {
                let child = pending[cursor];
                cursor += 1;
                if !seen.insert(child) {
                    continue;
                }
                result.push(child.to_owned());
                if result.len() > limit {
                    break;
                }
                if let Some(children) = by_parent.remove(child) {
                    pending.extend(children);
                }
            }
            result
        }
        let mut nodes = NodeMap::default();
        let mut order = Vec::new();
        for (id, parent) in [
            ("m", "root"), ("a", "m"), ("b", "m"), ("a1", "a"), ("skip", "a"), ("under-skip", "skip"),
            ("b1", "b"), ("dead", "m"), ("under-dead", "dead"), ("x", "y"), ("y", "x"), ("c", "root"),
        ] {
            nodes.insert(id.into(), node(id, parent));
            order.push(id.to_owned());
        }
        nodes.get_mut("dead").unwrap().destroyed = true;
        let skip = |id: &str| id == "skip";
        for limit in [400_000, 3, 0] {
            for root in ["root", "m", "a", "x", "dead", "missing"] {
                assert_eq!(
                    nodes.indexed_descendants(root, &order, skip, limit).unwrap(),
                    reference(&nodes, root, &order, &skip, limit),
                    "root {root} limit {limit}"
                );
            }
        }
        // After a reparent the index is rebuilt and still agrees.
        nodes.get_mut("b").unwrap().parent = Some("a1".into());
        for root in ["root", "m", "a"] {
            assert_eq!(nodes.indexed_descendants(root, &order, skip, 400_000).unwrap(), reference(&nodes, root, &order, &skip, 400_000));
        }
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn node_entry_fits_in_24_bytes() {
        assert_eq!(std::mem::size_of::<NodeEntry>(), 24);
    }

    #[test]
    fn bulk_removals_reclaim_hash_table_and_cache_capacity() {
        let mut nodes = NodeMap::default();
        for i in 0..1_024 {
            let id = format!("part-{i}");
            let mut n = node(&id, "workspace");
            n.class_name = if i == 0 {
                "MaterialService".into()
            } else {
                "Part".into()
            };
            nodes.insert(id, n);
        }
        let peak_cap = nodes.capacity();
        assert!(peak_cap >= 1_024);
        assert_eq!(
            nodes.first_live_id_of_class("MaterialService").as_deref(),
            Some("part-0")
        );
        let _ = nodes.class_ids("MaterialService");
        assert_eq!(nodes.orphan_ids().len(), 1_024);

        for i in 16..1_024 {
            nodes.remove(&format!("part-{i}"));
        }
        assert_eq!(nodes.len(), 16);
        assert!(
            nodes.capacity() <= 64,
            "expected shrunk capacity <= 64, got {} (peak {peak_cap})",
            nodes.capacity()
        );

        for i in 0..16 {
            nodes.remove(&format!("part-{i}"));
        }
        assert!(nodes.is_empty());
        assert_eq!(nodes.capacity(), 0);
        assert_eq!(nodes.class_cache.borrow().capacity(), 0);
        assert_eq!(nodes.class_members_cache.borrow().capacity(), 0);
    }

}

impl<Q: ?Sized + AsRef<str>> Index<&Q> for NodeMap {
    type Output = Node;
    fn index(&self, key: &Q) -> &Node {
        self.get(key.as_ref()).expect("no entry found for key")
    }
}

fn is_prunable_part_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Part" | "MeshPart" | "WedgePart" | "CornerWedgePart" | "TrussPart" | "UnionOperation"
    )
}

/// Received geometric primitives with a complete shared record are prunable.
/// The projected record has to answer `Size`/`CFrame` because the wrapper that
/// carries them goes away.
fn is_prunable_part(node: &super::Node) -> bool {
    if !node.server_owned
        || !is_prunable_part_class(node.class_name.as_str())
        || node.projected.is_none()
    {
        return false;
    }
    // Attribute holders are separate child nodes; a part whose attributes may
    // be read through those children must keep its wrapper.
    if !node.attributes.is_empty() || !node.local_overrides.is_empty() {
        return false;
    }
    let has = |key: &str| {
        node.properties.contains_key(key)
            || node
                .projected
                .as_ref()
                .is_some_and(|p| p.property(key).ok().flatten().is_some())
    };
    has("Size") && has("CFrame")
}

/// Pristine server-owned decorative/constraint leaf instances whose parent part
/// is already pruned or beyond `keep_radius` can drop back to `ProjectedNode`.
fn is_prunable_leaf(node: &super::Node) -> bool {
    node.server_owned
        && node.projected.is_some()
        && node.attributes.is_empty()
        && node.local_overrides.is_empty()
        && matches!(
            node.class_name.as_str(),
            "Decal"
                | "Texture"
                | "SurfaceAppearance"
                | "SpecialMesh"
                | "BlockMesh"
                | "CylinderMesh"
                | "PointLight"
                | "SpotLight"
                | "SurfaceLight"
                | "ParticleEmitter"
                | "Beam"
                | "Trail"
                | "WeldConstraint"
                | "RigidConstraint"
        )
}

fn is_far_part(node: &super::Node, origin: [f64; 3], radius2: f64) -> bool {
    is_prunable_part_class(node.class_name.as_str())
        && node_position(node).is_some_and(|p| {
            let dx = p[0] - origin[0];
            let dz = p[2] - origin[2];
            dx * dx + dz * dz > radius2
        })
}

/// World-space position of a part, from its received/override CFrame.
fn node_position(node: &super::Node) -> Option<[f64; 3]> {
    if let Some(cframe) = node
        .local_overrides
        .get("CFrame")
        .or_else(|| node.properties.get("CFrame"))
    {
        let p = cframe.get("$cframe")?.get("position")?.as_array()?;
        return Some([
            p.first()?.as_f64()?,
            p.get(1)?.as_f64()?,
            p.get(2)?.as_f64()?,
        ]);
    }
    let projected = node.projected.as_ref()?;
    if let Some((pos, _)) = projected.raw().property_cframe("CFrame") {
        return Some(pos);
    }
    let cframe = projected.property("CFrame").ok().flatten()?;
    let p = cframe.get("$cframe")?.get("position")?.as_array()?;
    Some([
        p.first()?.as_f64()?,
        p.get(1)?.as_f64()?,
        p.get(2)?.as_f64()?,
    ])
}
