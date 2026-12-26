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

type TrackedClasses = std::collections::HashMap<
    Box<str>, std::collections::HashSet<Box<str>>, foldhash::fast::RandomState,
>;

#[derive(Default)]
pub struct NodeMap {
    /// Changes on every mutation (see `NEXT_EPOCH`); copied by `clone`.
    epoch: u64,
    /// Last write not certified as purely visual. Unlike a journal cursor
    /// this stays constant through arbitrarily long recolor batches.
    nonvisual_epoch: u64,
    /// Both received terrain and sparse edits can wake loose bodies.
    terrain_epoch: u64,
    /// Player records used by pending identity lookups, independent of pose writes.
    pub(crate) roster_epoch: u64,
    /// Changes whenever a header (name, parent, class, lifecycle) or the set of
    /// records changes; property-only writes (`data_mut`, pruning) keep it. Drawn
    /// from `NEXT_EPOCH` too, so it is never shared by two maps.
    header_epoch: std::cell::Cell<u64>,
    // Stats counts live records including unparented instances, not only
    // descendants of the DataModel. No instance references are retained.
    live_count_cache: std::cell::Cell<Option<(u64, usize)>>,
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
    tracked_classes: RefCell<TrackedClasses>,
    /// Changes whenever any tracked set does, so `class_count` can remember
    /// its answer: the joint graph checks a hundred leaf classes on every
    /// CFrame write to see whether its cache still holds.
    tracked_version: std::cell::Cell<u64>,
    /// Playback discovery only needs new Sounds, not unrelated scene edits
    /// or writes to already running clocks.
    pub(crate) sound_arrivals: u64,
    /// Only static groups may be keyed by slice address.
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

/// Both journals record hundreds of ids per animated frame. Store the
/// text back-to-back instead of allocating a box for every entry. Each
/// offset is a UTF-8 boundary; native-sized offsets need no new id limit.
#[derive(Default)]
struct LoggedIds {
    text: String,
    ends: Vec<usize>,
}

impl LoggedIds {
    fn len(&self) -> usize {
        self.ends.len()
    }

    fn push(&mut self, id: &str) {
        self.text.push_str(id);
        self.ends.push(self.text.len());
    }

    fn get(&self, i: usize) -> &str {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.text[start..self.ends[i]]
    }

    fn last(&self) -> Option<&str> {
        Some(self.get(self.len().checked_sub(1)?))
    }

    fn discard_prefix(&mut self, count: usize) {
        let bytes = self.ends[count - 1];
        self.ends.drain(..count);
        self.text.drain(..bytes);
        for end in &mut self.ends {
            *end -= bytes;
        }
        // A burst of unusually long ids must not pin its peak capacity.
        if self.text.capacity() / 8 > self.text.len().max(4096) {
            self.text.shrink_to_fit();
        }
    }
}

/// Ids of mutated records in mutation order, so an Actor fork can bring itself up
/// to date with the records its root (and the fork itself) changed since the last
/// refresh instead of copying the whole map. Once full, the older half is dropped;
/// a reader whose position was dropped (or a bulk change cleared) rebuilds in full.
struct SyncLog {
    id: u64,
    /// Position of `ids[0]`.
    start: u64,
    // Earliest cursor still valid for physics. May precede start when
    // only cosmetic entries have been discarded since that cursor.
    physics_start: u64,
    ids: LoggedIds,
    // Only a pose setter can promise that shape and assembly rank did not
    // change. One bit per entry, not a new field on every world instance.
    poses: Vec<u64>,
    // Lazily allocated: visual-only part writes still synchronize to actors
    // but cannot change a sleeping body's contacts.
    visual: Vec<u64>,
    // Lazily allocated: received writes of only motion (CFrame and
    // velocities). Unlike a pose they may change velocity, so only readers
    // that keep no velocity (static colliders) may treat them as moves.
    motion: Vec<u64>,
    /// Last position handed out: an id logged before it is not repeated after it.
    handed_out: u64,
    // Sparse writes only. Missing or evicted bounds mean a general edit.
    terrain: std::collections::VecDeque<(u64, [[i32; 3]; 2])>,
}

const SYNC_LOG_LIMIT: usize = 32_768;
// Trimming half the log must drop whole words of pose flags.
const _: () = assert!(SYNC_LOG_LIMIT % 128 == 0);

impl SyncLog {
    // Physics consumers don't need visual-only records. Skip full words of
    // recolors without decoding their ids; mixed writes stay in source order.
    fn visit_physics(&self, start: usize, mut visit: impl FnMut(usize)) {
        let end = self.ids.len();
        let tagged_end = end.min(self.visual.len() * 64);
        if start < tagged_end {
            for word in start / 64..self.visual.len() {
                let mut mask = !self.visual[word];
                if word == start / 64 {
                    mask &= u64::MAX << (start % 64);
                }
                while mask != 0 {
                    let i = word * 64 + mask.trailing_zeros() as usize;
                    if i >= end { return; }
                    visit(i);
                    mask &= mask - 1;
                }
            }
        }
        for i in start.max(tagged_end)..end {
            visit(i);
        }
    }

    fn end(&self) -> u64 {
        self.start + self.ids.len() as u64
    }
    fn record(&mut self, id: &str, pose: bool) {
        if self.end() > self.handed_out && self.ids.last() == Some(id) {
            let i = self.ids.len() - 1;
            if let Some(word) = self.visual.get_mut(i / 64) {
                *word &= !(1 << (i % 64));
            }
            if let Some(word) = self.motion.get_mut(i / 64) {
                *word &= !(1 << (i % 64));
            }
            if !pose {
                self.poses[i / 64] &= !(1 << (i % 64));
            }
            return;
        }
        if self.ids.len() >= SYNC_LOG_LIMIT {
            let dropped = SYNC_LOG_LIMIT / 2;
            // Find the newest discarded nonvisual edit, one word at a time.
            // Missing visual words consist entirely of ordinary writes.
            for word in (0..dropped / 64).rev() {
                let physical = !self.visual.get(word).copied().unwrap_or(0);
                if physical != 0 {
                    let end = (word + 1) * 64 - physical.leading_zeros() as usize;
                    self.physics_start = self.start + end as u64;
                    break;
                }
            }
            self.ids.discard_prefix(dropped);
            self.poses.drain(..dropped / 64);
            self.visual.drain(..self.visual.len().min(dropped / 64));
            self.motion.drain(..self.motion.len().min(dropped / 64));
            self.start += dropped as u64;
        }
        let i = self.ids.len();
        if i % 64 == 0 {
            self.poses.push(0);
        }
        self.poses[i / 64] |= u64::from(pose) << (i % 64);
        self.ids.push(id);
    }
    /// A change the log cannot name: every earlier position becomes unreadable.
    fn reset(&mut self) {
        self.start = self.end() + 1;
        self.physics_start = self.start;
        self.terrain.clear();
        self.visual.clear();
        self.motion.clear();
        self.ids = LoggedIds::default();
        self.poses = Vec::new();
    }
}

/// Entries the raycast cache's change log holds before it gives up and the
/// cache rebuilds from every record: at least this many, more in a bigger
/// world (up to its record count, at most `CHANGE_LOG_MAX`). Between two
/// raycasts Brookhaven re-poses some 13,000 parts a second, so 4096 entries
/// rebuilt its cache of the whole map a few times every four seconds.
const CHANGE_LOG_LIMIT: usize = 4096;
const CHANGE_LOG_MAX: usize = 65_536;

/// Every non-destroyed record with at least one tag (a superset: an entry is checked
/// again when asked), plus the records mutated since. CollectionService:GetTagged
/// scanned every record (and decoded each projected record's metadata) on every call,
/// and games call it in loops; a mutation only marks its id here.
#[derive(Default)]
struct TagIndex {
    tagged: std::collections::HashSet<Box<str>, foldhash::fast::RandomState>,
    /// Tag to the ids that carried it when last indexed, so GetTagged reads one
    /// tag's members instead of every tagged record (Brookhaven calls it in
    /// loops over tens of thousands of tagged parts).
    by_tag: std::collections::HashMap<Box<str>, std::collections::HashSet<Box<str>, foldhash::fast::RandomState>, foldhash::fast::RandomState>,
    /// The tags each id was indexed under, to retract them when it changes.
    indexed: std::collections::HashMap<Box<str>, Box<[Box<str>]>, foldhash::fast::RandomState>,
    dirty: std::collections::HashSet<Box<str>, foldhash::fast::RandomState>,
}

impl TagIndex {
    fn retract(&mut self, id: &str) {
        if let Some(tags) = self.indexed.remove(id) {
            for tag in tags.iter() {
                if let Some(members) = self.by_tag.get_mut(tag) {
                    members.remove(id);
                    if members.is_empty() { self.by_tag.remove(tag); }
                }
            }
        }
    }
    fn index(&mut self, id: &str, tags: &[String]) {
        let tags: Box<[Box<str>]> = tags.iter().map(|tag| Box::<str>::from(tag.as_str())).collect();
        for tag in tags.iter() {
            self.by_tag.entry(tag.clone()).or_default().insert(id.into());
        }
        self.indexed.insert(id.into(), tags);
    }
}
/// Mutated ids an index holds before it is dropped (and rebuilt by the next query).
const TAG_INDEX_MAX_DIRTY: usize = 65_536;

pub(crate) struct ChangeLog {
    ids: LoggedIds,
    poses: Vec<bool>,
    overflow: bool,
}

impl Default for ChangeLog {
    // A new or copied map has no history: the first reader rebuilds.
    fn default() -> Self {
        Self { ids: LoggedIds::default(), poses: Vec::new(), overflow: true }
    }
}

impl ChangeLog {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, bool)> {
        self.poses.iter().enumerate().map(|(i, &pose)| (self.ids.get(i), pose))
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
    string_bytes: usize,
    // Keep expensive recursive hits and misses separate from direct names.
    recursive: std::collections::VecDeque<(Box<str>, DescendantQuery, Box<str>, Option<Box<str>>)>,
    order: (u64, usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DescendantQuery { Name, IsA }

impl NamedChildren {
    fn refresh(&mut self, epoch: u64) {
        if self.epoch != epoch {
            // Don't keep a large table from a previous hierarchy alive
            // for the rest of the session. Reuse small, common tables.
            if self.found.capacity() > MAX_CACHED_CHILDREN {
                self.found = HashTable::new();
            } else {
                self.found.clear();
            }
            self.string_bytes = 0;
            self.recursive.clear();
            self.epoch = epoch;
        }
    }
}

/// Remembered `child_named` answers; all are dropped when one more would not fit.
const MAX_NAMED_CHILDREN: usize = 8192;
const MAX_NAMED_STRING_BYTES: usize = 256 * 1024;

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
    /// `hashes.hash_one` of each `dirty` id, in the same order: membership checks
    /// compare these before the ids (every property write asks, and up to 256 ids of
    /// similar length made each ask a run of memcmps).
    dirty_hashes: Vec<u64>,
    /// How many leading `dirty` records `compact_child_index_dirty` already found
    /// moved: it checks only the records after them.
    settled: usize,
}

impl ChildIndex {
    fn is_dirty(&self, hash: u64, id: &str) -> bool {
        self.dirty_hashes
            .iter()
            .zip(&self.dirty)
            .any(|(&dirty_hash, (dirty, _))| dirty_hash == hash && dirty.as_ref() == id)
    }
}

/// Mutated IDs a `ChildIndex` tolerates before it is rebuilt.
const CHILD_INDEX_MAX_DIRTY: usize = 256;

#[derive(Clone, Copy)]
pub(crate) enum ChildIndexEvent {
    /// Records that moved filled the journal: the index was dropped.
    Overflow,
    /// A child query scanned every record (no index yet).
    Scan,
    /// The index was built from every record.
    Build,
}

thread_local! {
    static CHILD_INDEX_EVENTS: std::cell::Cell<[u64; 3]> = const { std::cell::Cell::new([0; 3]) };
}

#[cfg(test)]
thread_local! {
    /// Journal records `compact_child_index_dirty` checked.
    static COMPACTION_CHECKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn note_child_index(event: ChildIndexEvent) {
    CHILD_INDEX_EVENTS.with(|cell| {
        let mut events = cell.get();
        events[event as usize] += 1;
        cell.set(events);
    });
}

/// This thread's child index overflows, full child scans and index builds so far.
pub(crate) fn child_index_events() -> [u64; 3] {
    CHILD_INDEX_EVENTS.with(std::cell::Cell::get)
}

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
            nonvisual_epoch: self.nonvisual_epoch,
            terrain_epoch: self.terrain_epoch,
            roster_epoch: self.roster_epoch,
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
    pub(crate) fn nonvisual_epoch(&self) -> u64 {
        self.nonvisual_epoch
    }
    /// See `header_epoch`: equal values mean no header or membership change between.
    pub(crate) fn header_epoch(&self) -> u64 {
        // Most frame queries have no structural work. Avoid constructing a
        // new hash state and walking an empty table on every read.
        let pending = {
            let mut pending = self.header_pending.borrow_mut();
            if pending.is_empty() {
                return self.header_epoch.get();
            }
            std::mem::take(&mut *pending)
        };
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
        self.nonvisual_epoch = self.epoch;
    }
    /// A mutation of one node: also noted in the change log.
    fn bump_epoch_for(&mut self, id: &str) {
        self.record_write(id, false);
    }
    fn record_sync(&mut self, id: &str, pose: bool) {
        self.bump_epoch();
        if let Some(log) = self.sync_log.get_mut() {
            log.record(id, pose);
        }
    }
    fn record_write(&mut self, id: &str, pose: bool) {
        self.record_sync(id, pose);
        let tag_index = self.tag_index.get_mut();
        // A pose cannot add or remove tags. Earlier general edits remain dirty.
        if let Some(index) = tag_index.as_mut().filter(|_| !pose) {
            if !index.dirty.contains(id) {
                if index.dirty.len() >= TAG_INDEX_MAX_DIRTY {
                    *tag_index = None;
                } else {
                    index.dirty.insert(id.into());
                }
            }
        }
        let limit = self.records.len().clamp(CHANGE_LOG_LIMIT, CHANGE_LOG_MAX);
        let log = self.changes.get_mut();
        if log.overflow {
            return;
        }
        if log.ids.len() >= limit {
            *log = ChangeLog::default();
        } else if log.ids.last() != Some(id) {
            log.ids.push(id);
            log.poses.push(pose);
        } else if !pose {
            *log.poses.last_mut().unwrap() = false;
        }
    }
    /// Sparse voxels live outside the node payload. Notify readers of their
    /// new geometry without materializing an overlay or dirtying hierarchy.
    pub(crate) fn note_terrain_edit(&mut self, id: &str) {
        self.bump_epoch_for(id);
        self.terrain_epoch = self.epoch;
    }

    pub(crate) fn note_terrain_region(&mut self, id: &str, bounds: [[i32; 3]; 2]) {
        // Keep ordinary property writes on the same terrain node separate:
        // e.g. changing CanCollide still invalidates every support.
        if let Some(log) = self.sync_log.get_mut() {
            log.handed_out = log.end();
        }
        self.note_terrain_edit(id);
        if let Some(log) = self.sync_log.get_mut() {
            log.handed_out = log.end();
            if log.terrain.len() == 32 { log.terrain.pop_front(); }
            log.terrain.push_back((log.end() - 1, bounds));
        }
    }

    /// Snapshot overrides change collision data only, never hierarchy or tags.
    pub(crate) fn terrain_region_mut(&mut self, id: &str, bounds: [[i32; 3]; 2]) -> Option<&mut super::NodeData> {
        self.note_terrain_region(id, bounds);
        let entry = self.records.find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)?;
        Some(Rc::make_mut(entry).data_mut())
    }

    pub(crate) fn terrain_epoch(&self) -> u64 {
        self.terrain_epoch
    }
    /// A mutation that may touch any node.
    fn bump_epoch_all(&mut self) {
        self.bump_epoch();
        self.roster_epoch = self.epoch;
        self.terrain_epoch = self.epoch;
        if let Some(log) = self.sync_log.get_mut() {
            log.reset();
        }
        *self.tag_index.get_mut() = None;
        *self.changes.get_mut() = ChangeLog::default();
    }
    /// Nodes changed since the last call, or `None` when the log cannot say
    /// (bulk changes, a copied map, or too many changes): rebuild everything.
    /// One consumer (the raycast cache) drains it.
    pub(crate) fn take_changes(&self) -> Option<ChangeLog> {
        let mut log = self.changes.borrow_mut();
        let changes = std::mem::take(&mut *log);
        log.overflow = false;
        (!changes.overflow).then_some(changes)
    }
    /// The current end of this map's sync log, starting the log if it is off.
    pub(crate) fn sync_cursor(&self) -> SyncCursor {
        let mut slot = self.sync_log.borrow_mut();
        let log = slot.get_or_insert_with(|| SyncLog {
            id: NEXT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            start: 0,
            physics_start: 0,
            ids: LoggedIds::default(),
            poses: Vec::new(),
            visual: Vec::new(),
            motion: Vec::new(),
            handed_out: 0,
            terrain: Default::default(),
        });
        log.handed_out = log.end();
        (log.id, log.end())
    }
    /// Calls `visit` with every id mutated since `cursor` (repeats possible).
    /// False, without calling it, when the log cannot say: another map or log,
    /// a position already dropped, or a bulk change since.
    pub(crate) fn changes_since(&self, cursor: SyncCursor, mut visit: impl FnMut(&str)) -> bool {
        self.changes_with_pose_since(cursor, |id, _| visit(id))
    }
    pub(crate) fn physics_changes_since(
        &self, cursor: SyncCursor, mut visit: impl FnMut(&str, Option<[[i32; 3]; 2]>),
    ) -> bool {
        self.visit_physics_changes(cursor, |log, start| {
            let mut regions = log.terrain.iter().skip_while(|(pos, _)| *pos < cursor.1).peekable();
            log.visit_physics(start, |i| {
                let bounds = regions.next_if(|(pos, _)| *pos == log.start + i as u64);
                visit(log.ids.get(i), bounds.map(|(_, region)| *region));
            });
        })
    }
    /// Like physics_changes_with_pose_since, also telling received
    /// motion-only writes (see `SyncLog::motion`).
    pub(crate) fn physics_changes_with_motion_since(
        &self, cursor: SyncCursor, mut visit: impl FnMut(&str, bool, bool),
    ) -> bool {
        self.visit_physics_changes(cursor, |log, start| {
            log.visit_physics(start, |i| {
                let bit = |words: &Vec<u64>| words.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0);
                visit(log.ids.get(i), bit(&log.poses), bit(&log.motion));
            });
        })
    }
    pub(crate) fn physics_changes_with_pose_since(
        &self, cursor: SyncCursor, mut visit: impl FnMut(&str, bool),
    ) -> bool {
        self.physics_changes_with_position_since(cursor, |id, pose, _| visit(id, pose))
    }
    // Absolute journal positions let one traversal serve consumers with
    // different starting cursors, even when cosmetic entries are skipped.
    pub(crate) fn physics_changes_with_position_since(
        &self, cursor: SyncCursor, mut visit: impl FnMut(&str, bool, u64),
    ) -> bool {
        self.visit_physics_changes(cursor, |log, start| {
            log.visit_physics(start, |i| {
                visit(log.ids.get(i), log.poses[i / 64] & (1 << (i % 64)) != 0, log.start + i as u64);
            });
        })
    }
    /// Like changes_since, with true only for exclusively pose-related writes.
    pub(crate) fn changes_with_pose_since(&self, cursor: SyncCursor, mut visit: impl FnMut(&str, bool)) -> bool {
        self.visit_changes(cursor, |log, start| {
            for i in start..log.ids.len() {
                visit(log.ids.get(i), log.poses[i / 64] & (1 << (i % 64)) != 0);
            }
        })
    }
    /// Rig references, root scores and touch ownership cannot change from
    /// part recolors or pose-only writes. Actor sync still uses changes_since.
    pub(crate) fn general_changes_since(&self, cursor: SyncCursor, mut visit: impl FnMut(&str)) -> bool {
        self.visit_physics_changes(cursor, |log, start| {
            for word in start / 64..log.poses.len() {
                let mut general = !(log.poses[word] | log.visual.get(word).copied().unwrap_or(0));
                if word == start / 64 {
                    general &= u64::MAX << (start % 64);
                }
                while general != 0 {
                    let i = word * 64 + general.trailing_zeros() as usize;
                    if i >= log.ids.len() {
                        return;
                    }
                    visit(log.ids.get(i));
                    general &= general - 1;
                }
            }
        })
    }
    fn visit_physics_changes(&self, cursor: SyncCursor, visit: impl FnOnce(&SyncLog, usize)) -> bool {
        let slot = self.sync_log.borrow();
        let Some(log) = slot.as_ref() else { return false };
        if log.id != cursor.0 || cursor.1 < log.physics_start || cursor.1 > log.end() {
            return false;
        }
        visit(log, cursor.1.saturating_sub(log.start) as usize);
        true
    }

    fn visit_changes(&self, cursor: SyncCursor, visit: impl FnOnce(&SyncLog, usize)) -> bool {
        let slot = self.sync_log.borrow();
        let Some(log) = slot.as_ref() else { return false };
        if log.id != cursor.0 || cursor.1 < log.start || cursor.1 > log.end() {
            return false;
        }
        visit(log, (cursor.1 - log.start) as usize);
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
    /// The caller's order slice kept its length and ids but some of them
    /// swapped slots (`World::rank_datamodel_children`): every answer read
    /// from positions in it (child index, child lists, first-child-named and
    /// descendant answers) is stale, and whoever stamped this map's epoch
    /// (Actor forks) must look again.
    pub(crate) fn order_permuted(&mut self) {
        self.invalidate_child_index();
        *self.children_cache.get_mut() = std::collections::VecDeque::new();
        self.bump_header();
        self.bump_epoch();
    }
    /// A single record may change (or disappear) without moving in the order:
    /// journal it instead of discarding the whole index.
    fn mark_child_index_dirty(&mut self, id: &str) {
        if self.child_index.get_mut().is_none() {
            return;
        }
        let hash = self.hashes.hash_one(id);
        if self.child_index.get_mut().as_ref().is_none_or(|index| index.is_dirty(hash, id)) {
            return;
        }
        let before = self.index_parent(id);
        let full = self.child_index.get_mut().as_ref().is_some_and(|index| index.dirty.len() >= CHILD_INDEX_MAX_DIRTY);
        if full && !self.compact_child_index_dirty() {
            // The records that really moved fill the journal by themselves. The index
            // was in use, so build it again at the next child query instead of first
            // scanning every record for that query and the two after it.
            note_child_index(ChildIndexEvent::Overflow);
            *self.child_index.get_mut() = None;
            self.scans_since_mutation.set(CHILD_INDEX_AFTER_SCANS - 1);
            return;
        }
        if let Some(index) = self.child_index.get_mut() {
            index.dirty.push((id.into(), before));
            index.dirty_hashes.push(hash);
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
        index.dirty_hashes = Vec::new();
        index.settled = 0;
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
    /// marked (most mutations change a property, not the hierarchy). The ones
    /// that really moved stay journaled: the next child query places them again
    /// with the order (`reconcile_child_index_in`). False when those alone fill
    /// the journal. Giving up on the whole index as soon as one had moved made
    /// every Actor refresh in a busy game (hundreds of merged records, some of
    /// them removed or reparented) drop its fork's index, and the child queries
    /// after it scanned the whole world before building it again.
    ///
    /// Records an earlier compaction found moved are kept without checking them
    /// again (one that has moved back since is skipped harmlessly when placed).
    /// Checking every record each time made a journal held just under full by
    /// moved records (a refresh that removes a few hundred coins, then merges
    /// thousands of writes) check all of them again for every later write.
    fn compact_child_index_dirty(&self) -> bool {
        let mut slot = self.child_index.borrow_mut();
        let Some(index) = slot.as_mut() else {
            return true;
        };
        let mut kept = index.settled.min(index.dirty.len());
        for at in kept..index.dirty.len() {
            #[cfg(test)]
            COMPACTION_CHECKS.with(|checks| checks.set(checks.get() + 1));
            if !self.index_parent_is(&index.dirty[at].0, index.dirty[at].1.as_deref()) {
                index.dirty.swap(kept, at);
                index.dirty_hashes.swap(kept, at);
                kept += 1;
            }
        }
        index.dirty.truncate(kept);
        index.dirty_hashes.truncate(kept);
        index.settled = kept;
        kept < CHILD_INDEX_MAX_DIRTY
    }
    /// Whether `index_parent(id)` is `parent`, without copying the parent id.
    fn index_parent_is(&self, id: &str, parent: Option<&str>) -> bool {
        let now = self
            .records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .filter(|entry| !entry.destroyed())
            .and_then(|entry| entry.parent_str());
        now.as_deref() == parent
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
    /// Index slots and live entry payloads, excluding shared property pages.
    pub(crate) fn record_bytes(&self) -> usize {
        self.records.capacity() * std::mem::size_of::<Rc<NodeEntry>>()
            + self.records.len() * std::mem::size_of::<NodeEntry>()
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
        if saved.0.as_ref().is_some_and(|e| e.class_name() == "Player")
            || self.class_name(id) == Some("Player") {
            self.roster_epoch = self.epoch;
        }
        if saved.0.as_ref().is_some_and(|e| e.class_name() == "Terrain")
            || self.class_name(id) == Some("Terrain") {
            self.terrain_epoch = self.epoch;
        }
        self.tracked_classes.get_mut().clear();
        self.sound_arrivals = self.sound_arrivals.wrapping_add(1);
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
    pub(in crate::rust_host) fn same_entry(&self, id: &str, other: &NodeMap) -> bool {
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
    pub(in crate::rust_host) fn adopt_entry(&mut self, id: &str, source: &NodeMap) {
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
        if entry.class_name() == "Terrain" { self.terrain_epoch = self.epoch; }
        if entry.class_name() == "Player" { self.roster_epoch = self.epoch; }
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
        if projected.class_name() == "Terrain" { self.terrain_epoch = self.epoch; }
        if projected.class_name() == "Player" { self.roster_epoch = self.epoch; }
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
        if projected.class_name() == "Terrain" { self.terrain_epoch = self.epoch; }
        if projected.class_name() == "Player" { self.roster_epoch = self.epoch; }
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
        visual_only: bool,
        motion_only: bool,
    ) {
        if visual_only {
            self.note_visual_write(id);
        } else if motion_only {
            self.note_motion_write(id);
        } else {
            self.note_header_write(id);
            self.note_mutation(id);
        }
        if let Some(entry) = self
            .records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
        {
            if projected.class_name() == "Terrain" { self.terrain_epoch = self.epoch; }
            if projected.class_name() == "Player" { self.roster_epoch = self.epoch; }
            Rc::make_mut(entry).update_stub_projected(projected);
        }
    }
    pub(crate) fn parent_locked(&self, id: &str) -> bool {
        self.entry(id).is_some_and(NodeEntry::parent_locked)
    }
    pub(super) fn destroy_by_script(&mut self, id: &str) {
        self.note_header_write(id);
        self.note_mutation(id);
        if let Some(entry) = self.records.find_mut(self.hashes.hash_one(id), |entry| entry.id() == id) {
            if entry.class_name() == "Player" { self.roster_epoch = self.epoch; }
            Rc::make_mut(entry).destroy_by_script();
        }
    }
    pub(super) fn destroy_stub_in_place(&mut self, id: &str) -> bool {
        self.note_header_write(id);
        let is_stub = self
            .records
            .find(self.hashes.hash_one(id), |entry| entry.id() == id)
            .is_some_and(|entry| entry.is_stub());
        if !is_stub {
            self.bump_epoch_for(id);
            return false;
        }
        self.note_mutation(id);
        if let Some(entry) = self
            .records
            .find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)
        {
            if entry.class_name() == "Terrain" { self.terrain_epoch = self.epoch; }
            if entry.class_name() == "Player" { self.roster_epoch = self.epoch; }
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
    /// Borrow only standalone local storage. Unlike peek, never expands
    /// an overlay or treats a projected record as a complete local node.
    pub(crate) fn standalone_local(&self, id: &str) -> Option<&Node> {
        let entry = self.entry(id)?;
        let node = entry.full_node()?;
        (!node.server_owned && entry.projected().is_none()).then_some(node)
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
        self.note_mutation(id);
        let entry = self.records.find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)?;
        if entry.class_name() == "Terrain" { self.terrain_epoch = self.epoch; }
        if entry.class_name() == "Player" { self.roster_epoch = self.epoch; }
        Some(Rc::make_mut(entry).node_mut())
    }
    /// Clear an orphan's parent without expanding its shared record (same
    /// cache bookkeeping as `get_mut`). False when `id` is unknown.
    pub fn detach_orphan(&mut self, id: &str) -> bool {
        self.note_header_write(id);
        self.note_mutation(id);
        match self.records.find_mut(self.hashes.hash_one(id), |entry| entry.id() == id) {
            Some(entry) => {
                if entry.class_name() == "Terrain" { self.terrain_epoch = self.epoch; }
                if entry.class_name() == "Player" { self.roster_epoch = self.epoch; }
                Rc::make_mut(entry).detach_orphan();
                true
            }
            None => false,
        }
    }
    /// A received write of only motion: a general mutation whose journal
    /// entry is marked motion-only, unless it merged into a general edit.
    fn note_motion_write(&mut self, id: &str) {
        let before = self.sync_log.get_mut().as_ref().map(|log| {
            let i = log.ids.len().wrapping_sub(1);
            let merged_motion = log.end() > log.handed_out && log.ids.last() == Some(id)
                && log.motion.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0);
            (log.end(), merged_motion)
        });
        // For the change log (the ray cache), a received motion-only write
        // moves the part like a pose does: re-pose it instead of rebuilding
        // its row, unless a general edit to it is still pending there.
        let pending_general = {
            let log = self.changes.get_mut();
            !log.overflow && log.ids.last() == Some(id) && log.poses.last() == Some(&false)
        };
        self.note_header_write(id);
        self.note_mutation(id);
        if !pending_general {
            let log = self.changes.get_mut();
            if !log.overflow && log.ids.last() == Some(id) {
                if let Some(pose) = log.poses.last_mut() {
                    *pose = true;
                }
            }
        }
        if let (Some((end, merged_motion)), Some(log)) = (before, self.sync_log.get_mut()) {
            if (log.end() == end + 1 || merged_motion) && log.ids.last() == Some(id) {
                let i = log.ids.len() - 1;
                log.motion.resize(log.motion.len().max(i / 64 + 1), 0);
                log.motion[i / 64] |= 1 << (i % 64);
            }
        }
    }
    /// Visual part edits synchronize normally but leave spatial caches intact.
    fn note_visual_write(&mut self, id: &str) {
        self.epoch = NEXT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(log) = self.sync_log.get_mut() {
            // A pending pose or general edit must stay visible to physics.
            if log.end() <= log.handed_out || log.ids.last() != Some(id) {
                log.record(id, false);
                let i = log.ids.len() - 1;
                log.visual.resize(i / 64 + 1, 0);
                log.visual[i / 64] |= 1 << (i % 64);
            } else {
                let i = log.ids.len() - 1;
                log.poses[i / 64] &= !(1 << (i % 64));
            }
        }
    }

    /// A received write of only a part's motion (CFrame, PV, velocities).
    pub(super) fn motion_node_mut(&mut self, id: &str) -> Option<&mut Node> {
        self.note_motion_write(id);
        let entry = self.records.find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)?;
        Some(Rc::make_mut(entry).node_mut())
    }

    pub(super) fn visual_node_mut(&mut self, id: &str) -> Option<&mut Node> {
        self.note_visual_write(id);
        let entry = self.records.find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)?;
        Some(Rc::make_mut(entry).node_mut())
    }

    pub(crate) fn visual_data_mut(&mut self, id: &str) -> Option<&mut super::NodeData> {
        self.note_visual_write(id);
        self.edit_data(id)
    }

    /// Local data for a write that changes no header field (not `Name`,
    /// `Parent` or lifecycle flags). An untouched received record keeps its
    /// shared form plus this data, instead of a full wrapper. Same cache
    /// bookkeeping as `get_mut`.
    pub fn data_mut(&mut self, id: &str) -> Option<&mut super::NodeData> {
        self.note_mutation(id);
        let entry = self.records.find_mut(self.hashes.hash_one(id), |entry| entry.id() == id)?;
        if entry.class_name() == "Terrain" { self.terrain_epoch = self.epoch; }
        if entry.class_name() == "Player" { self.roster_epoch = self.epoch; }
        Some(Rc::make_mut(entry).data_mut())
    }
    /// Only for motion that leaves shape, rank, joint references and
    /// attachment offsets alone. Use data_mut for Attachment.CFrame.
    /// They change neither the hierarchy, the class nor the lifecycle: only
    /// the change logs move. The child index, children and class caches stay
    /// valid; marking them for every animated joint every frame was a tenth of
    /// an animated game's frame.
    pub fn pose_data_mut(&mut self, id: &str) -> Option<&mut super::NodeData> {
        self.record_write(id, true);
        self.edit_data(id)
    }
    /// A Transform, private motor marker or facial channel is still a
    /// mutation for actors, but cannot directly move a raycast shape or
    /// edit tags. The solver records the resulting part poses separately.
    pub(crate) fn animation_data_mut(&mut self, id: &str) -> Option<&mut super::NodeData> {
        self.record_sync(id, true);
        self.edit_data(id)
    }
    /// Finishing a motor only changes a local marker if it is present.
    /// Probe and detach the same slot, without copying borrowed actor
    /// state or dirtying the sync journal for a miss.
    pub(crate) fn edit_animation_if(
        &mut self,
        id: &str,
        test: impl FnOnce(&super::NodeData) -> bool,
        edit: impl FnOnce(&mut super::NodeData),
    ) {
        let Some(entry) = self.records.find_mut(self.hashes.hash_one(id), |e| e.id() == id) else {
            return;
        };
        if super::entry_local_data(entry).is_some_and(test) {
            edit(Rc::make_mut(entry).data_mut());
            self.record_sync(id, true);
        }
    }
    fn edit_data(&mut self, id: &str) -> Option<&mut super::NodeData> {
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
            if new == Some("Sound") {
                self.sound_arrivals = self.sound_arrivals.wrapping_add(1);
            }
        }
    }
    /// Changes whenever a tracked class gains or loses an entry (or tracking restarts):
    /// while it holds, `class_ids_unordered` of a tracked class is unchanged.
    pub fn tracked_version(&self) -> u64 {
        self.tracked_version.get()
    }
    /// How many entries are of any of `classes` (the size of `class_ids_unordered`).
    pub fn class_count(&self, classes: &[&str]) -> usize {
        // Most checks ask about one or two classes that are already
        // tracked. Count while testing for membership, with no second walk.
        let mut tracked = self.tracked_classes.borrow_mut();
        if let Some(count) = classes.iter().try_fold(0, |n, class| {
            tracked.get(*class).map(|set| n + set.len())
        }) {
            return count;
        }
        self.track_classes(&mut tracked, classes);
        classes.iter().map(|class| tracked[*class].len()).sum()
    }

    /// Keep the large constant graph query warm across smaller class
    /// queries. A non-static slice may reuse an address for new contents.
    pub(crate) fn static_class_count(&self, classes: &'static [&'static str]) -> usize {
        let (at, len, version, count) = self.class_count_memo.get();
        if at == classes.as_ptr() as usize && len == classes.len() && version == self.tracked_version.get() {
            return count;
        }
        let count = self.class_count(classes);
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
    /// Borrow live IDs from records, releasing the class index before
    /// callers resolve properties or perform nested class queries.
    pub(in crate::rust_host) fn live_class_ids(&self, class: &str) -> Vec<&str> {
        let mut tracked = self.tracked_classes.borrow_mut();
        self.track_classes(&mut tracked, &[class]);
        tracked[class].iter().filter_map(|key| {
            let id: &str = key.as_ref();
            let entry = self.records.find(self.hashes.hash_one(id), |e| e.id() == id)?;
            (!entry.destroyed()).then(|| entry.id())
        }).collect()
    }

    /// Inspect retained data, including destroyed nodes still held by scripts.
    /// A plain function cannot reenter the map and expand the borrowed overlay.
    pub(in crate::rust_host) fn visit_resident_data<T: 'static>(
        &self,
        classes: &[&str],
        state: &mut T,
        visit: fn(&mut T, &str, &super::NodeData),
    ) {
        let mut tracked = self.tracked_classes.borrow_mut();
        self.track_classes(&mut tracked, classes);
        for &class in classes {
            let Some(ids) = tracked.get(class) else { continue };
            for id in ids {
                let Some(entry) = self.entry(id) else { continue };
                if let Some(data) = entry.full_node().and_then(|n| n.data.as_deref())
                    .or_else(|| entry.overlay_data())
                {
                    visit(state, class, data);
                }
            }
        }
    }

    /// Keep only the best matching live ids in scratch storage. The ids in
    /// the returned vector borrow the records, not the RefCell class index.
    /// This lets a bounded preview avoid cloning/sorting an entire class.
    pub(in crate::rust_host) fn live_class_subset<'a>(
        &'a self,
        classes: &[&str],
        limit: usize,
        priority: impl Fn(&str) -> bool,
    ) -> (Vec<&'a str>, usize) {
        let mut tracked = self.tracked_classes.borrow_mut();
        self.track_classes(&mut tracked, classes);
        let mut best = std::collections::BinaryHeap::new();
        let mut seen = 0usize;
        for class in classes {
            let Some(set) = tracked.get(*class) else {
                continue;
            };
            for key in set {
                let id = key.as_ref();
                let Some(entry) = self
                    .records
                    .find(self.hashes.hash_one(id), |e| e.id() == id)
                else {
                    continue;
                };
                if entry.destroyed() {
                    continue;
                }
                seen += 1;
                let rank = (!priority(id), entry.id());
                if best.len() < limit {
                    best.push(rank);
                } else if let Some(mut worst) = best.peek_mut() {
                    if rank < *worst {
                        *worst = rank;
                    }
                }
            }
        }
        let omitted = seen.saturating_sub(limit);
        (
            best.into_sorted_vec()
                .into_iter()
                .map(|(_, id)| id)
                .collect(),
            omitted,
        )
    }

    /// Start tracking the classes among `classes` not tracked yet, with one scan
    /// for all of them (a joint graph asks about a hundred leaf classes at once).
    fn track_classes(
        &self,
        tracked: &mut TrackedClasses,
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
        // General writes advance the epoch and feed both logs exactly once.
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
        if node.class_name == "Terrain" { self.terrain_epoch = self.epoch; }
        if node.class_name == "Player" { self.roster_epoch = self.epoch; }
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
    ///
    /// Every read answers the same afterwards, so this is not a change: it
    /// leaves the epoch and the change logs alone. Logging it as a write made
    /// each pass (up to 4096 records a second) look like edits to every
    /// reader of those logs: the raycast cache re-read those parts, and
    /// physics rebuilt its whole scene each time a compacted record was a
    /// MaterialVariant (Jailbreak: ~0.2-0.7 s per rebuild, every few frames).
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
            }
        }
        compacted
    }

    pub fn compact_destroyed(&mut self, id: &str) {
        // Delta cleanup probes every edited node, including live parts.
        // A no-op must not turn a visual edit into a second, general write.
        if !self.entry(id).is_some_and(NodeEntry::can_compact_destroyed) {
            return;
        }
        self.note_header_write(id);
        self.bump_epoch_for(id);
        if let Some(entry) = self.records.find_mut(self.hashes.hash_one(id), |entry| entry.id() == id) {
            Rc::make_mut(entry).compact_destroyed();
        }
    }
    pub fn remove(&mut self, id: &str) -> Option<Node> {
        self.remove_entry(id)
            .map(|entry| Rc::unwrap_or_clone(entry).into_node())
    }
    /// Ids of every destroyed record, in table order.
    pub(crate) fn destroyed_ids(&self) -> Vec<String> {
        self.records
            .iter()
            .filter(|entry| entry.destroyed())
            .map(|entry| entry.id().to_owned())
            .collect()
    }
    /// Drop the destroyed records among `ids` (live ones are left alone).
    /// Returns the ids removed. The caller's order slice no longer matches
    /// the child index, so it is dropped.
    pub(crate) fn forget_destroyed<'a>(&mut self, ids: &'a [String]) -> Vec<&'a str> {
        let mut gone = Vec::new();
        for id in ids {
            if self.entry(id).is_some_and(NodeEntry::destroyed) && self.remove_entry(id).is_some() {
                gone.push(id.as_str());
            }
        }
        if !gone.is_empty() {
            self.invalidate_child_index();
        }
        gone
    }
    fn remove_entry(&mut self, id: &str) -> Option<Rc<NodeEntry>> {
        self.bump_header_for(id);
        self.bump_epoch_for(id);
        match self.class_name(id) {
            Some("Terrain") => self.terrain_epoch = self.epoch,
            Some("Player") => self.roster_epoch = self.epoch,
            _ => {}
        }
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
        let index = self.refreshed_tag_index(&mut slot);
        let ids = index
            .by_tag
            .get(tag)
            .into_iter()
            .flatten()
            .filter_map(|id| find(id))
            .filter(|entry| !entry.destroyed() && entry.collection_tags_known() && entry.has_tag(tag))
            .map(|entry| entry.id())
            .collect::<Vec<_>>();
        ids.into_iter()
    }
    /// The tag index, built by one pass over every record if missing, with the
    /// records mutated since its last use checked again.
    fn refreshed_tag_index<'s>(&self, slot: &'s mut Option<TagIndex>) -> &'s mut TagIndex {
        let find = |id: &str| self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
        let index = slot.get_or_insert_with(|| {
            let mut index = TagIndex {
                tagged: Default::default(),
                by_tag: Default::default(),
                indexed: Default::default(),
                dirty: Default::default(),
            };
            for entry in self.records.iter().filter(|entry| !entry.destroyed() && entry.has_any_tag()) {
                index.tagged.insert(entry.id().into());
                index.index(entry.id(), &entry.tags());
            }
            index
        });
        for id in std::mem::take(&mut index.dirty) {
            index.retract(&id);
            match find(&id).filter(|entry| !entry.destroyed() && entry.has_any_tag()) {
                Some(entry) => {
                    index.index(&id, &entry.tags());
                    index.tagged.insert(id);
                }
                None => { index.tagged.remove(&id); }
            }
        }
        index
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
        self.ancestry_ref(id).map(|(class, live, parent)| (class, live, parent.map(Cow::Borrowed)))
    }
    #[inline]
    pub(crate) fn ancestry_ref(&self, id: &str) -> Option<(&str, bool, Option<&str>)> {
        let entry = self.entry(id)?;
        Some((entry.class_name(), !entry.destroyed(), entry.parent_ref()))
    }
    #[inline]
    pub(crate) fn live_class_name(&self, id: &str) -> Option<&str> {
        self.entry(id).filter(|e| !e.destroyed()).map(NodeEntry::class_name)
    }
    pub(crate) fn live_count(&self) -> usize {
        let epoch = self.header_epoch();
        if let Some((stamp, count)) = self.live_count_cache.get() {
            if stamp == epoch {
                return count;
            }
        }
        let count = self.records.iter().filter(|entry| !entry.destroyed()).count();
        self.live_count_cache.set(Some((epoch, count)));
        count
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
        let lookup = || self.first_matching_child(parent, order, |entry| entry.matches_child_name(parent, name));
        if parent.len() > MAX_CACHED_ID_BYTES || name.len() > MAX_CACHED_ID_BYTES {
            return lookup();
        }
        let hash = self.hashes.hash_one((parent, name));
        {
            let mut known = self.named_children.borrow_mut();
            known.refresh(epoch);
            if let Some((_, _, found)) =
                known.found.find(hash, |(p, n, _)| &**p == parent && &**n == name)
            {
                return found.as_deref().map(str::to_owned);
            }
        }
        let found = lookup();
        let id_bytes = found.as_ref().map_or(0, String::len);
        if id_bytes > MAX_CACHED_ID_BYTES { return found; }
        let bytes = parent.len() + name.len() + id_bytes;
        let mut known = self.named_children.borrow_mut();
        if known.found.len() >= MAX_NAMED_CHILDREN || known.string_bytes + bytes > MAX_NAMED_STRING_BYTES {
            known.found.clear();
            known.string_bytes = 0;
        }
        known.string_bytes += bytes;
        let hashes = &self.hashes;
        known.found.insert_unique(
            hash,
            (parent.into(), name.into(), found.as_deref().map(Into::into)),
            |(p, n, _)| hashes.hash_one((&**p, &**n)),
        );
        found
    }
    pub(super) fn first_matching_child<S: AsRef<str>>(
        &self,
        parent: &str,
        order: &[S],
        matches: impl Fn(&NodeEntry) -> bool,
    ) -> Option<String> {
        if let Some(found) = self.indexed_matching_child(parent, order, &matches) {
            return found;
        }
        order.iter().find_map(|id| {
            let entry = self.entry(id.as_ref())?;
            (entry.is_child(parent) && matches(entry)).then(|| entry.id().to_owned())
        })
    }
    /// `child_named` from the child index without listing the children: the same
    /// checks as `indexed_children`, keeping only the first match in order. None when
    /// the index cannot answer (the caller lists the children instead).
    fn indexed_matching_child<S: AsRef<str>>(
        &self,
        parent: &str,
        order: &[S],
        matches: &impl Fn(&NodeEntry) -> bool,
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
        // Reconciliation has already inserted moved children in order.
        for &position in positions {
            let id = order.get(position as usize)?.as_ref();
            let Some(entry) = self.entry(id).filter(|e| e.is_child(parent)) else {
                drop(index);
                self.drop_child_index();
                return None;
            };
            if matches(entry) { return Some(Some(id.to_owned())); }
        }
        Some(None)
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
        // A class with no record at all is answered by the class index: a
        // miss walked every record each time a mutation dropped the cache
        // (Brookhaven has no BodyGyro, asked about on every delta).
        let id = if self.class_count(&[class]) == 0 {
            None
        } else {
            self.records
                .iter()
                .find(|entry| entry.class_name() == class && !entry.destroyed())
                .map(|entry| entry.id().to_owned())
        };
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
        let ids = self.class_ids_in_table_order(classes);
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
    /// Every entry of any of `classes`, in table iteration order, read from the
    /// class index: each member's table slot is looked up and the members are
    /// sorted by it, which is the order a walk over the whole table meets them.
    /// The member lists above are dropped whenever the table resizes or such
    /// a node changes, and Arsenal and Jailbreak dropped them every frame (they
    /// create and forget instances all the time); every rebuild then walked a
    /// hundred thousand records to find a few Players or none of the Actors.
    fn class_ids_in_table_order(&self, classes: &[&str]) -> Vec<String> {
        let mut tracked = self.tracked_classes.borrow_mut();
        self.track_classes(&mut tracked, classes);
        let mut slots: Vec<(usize, &str)> = Vec::new();
        for (index, class) in classes.iter().enumerate() {
            // A class named twice is listed once, as the walk lists it.
            if classes[..index].contains(class) {
                continue;
            }
            let Some(ids) = tracked.get(*class) else { continue };
            slots.reserve(ids.len());
            for id in ids {
                let id: &str = id;
                let hash = self.hashes.hash_one(id);
                let Some(slot) = self.records.find_bucket_index(hash, |entry| entry.id() == id) else {
                    continue;
                };
                if self.records.get_bucket(slot).is_some_and(|entry| entry.class_name() == *class) {
                    slots.push((slot, id));
                }
            }
        }
        slots.sort_unstable_by_key(|&(slot, _)| slot);
        slots.into_iter().map(|(_, id)| id.to_owned()).collect()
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
    /// Scan without expanding projected records or looking a local node
    /// back up by ID. The optional node has standalone_local semantics.
    pub(crate) fn matching_live_locals<'a>(
        &'a self,
        predicate: impl Fn(&str) -> bool + 'a,
    ) -> impl Iterator<Item = (&'a str, Option<&'a str>, Option<&'a Node>)> + 'a {
        self.records.iter().filter_map(move |entry| {
            if !predicate(entry.class_name()) || entry.destroyed() { return None; }
            let local = entry.full_node().filter(|n| !n.server_owned && entry.projected().is_none());
            Some((entry.id(), entry.parent_ref(), local))
        })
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
    pub(crate) fn has_overlay(&self, id: &str) -> bool {
        self.entry(id).is_some_and(NodeEntry::has_overlay)
    }
    pub fn overlay_count(&self) -> usize {
        self.records.iter().filter(|entry| entry.has_overlay()).count()
    }
    /// Live instances with collection tags in their local data (full or
    /// overlay), as `materialized_values` would list them, without expanding
    /// overlays into full wrappers.
    /// Every live record with known, nonempty tags (in no particular order), read
    /// through the tag index instead of every record.
    pub fn live_local_tags(&self) -> Vec<(String, Vec<String>)> {
        let mut tags = Vec::new();
        self.visit_live_tags(|id, items| tags.push((id.to_owned(), items.to_vec())));
        tags
    }
    pub fn tags_of(&self, id: &str) -> Option<Vec<String>> {
        let entry = self.entry(id)?;
        Some(if entry.collection_tags_known() { entry.tags().into_owned() } else { Vec::new() })
    }
    pub fn known_has_tag(&self, id: &str, tag: &str) -> Option<bool> {
        let entry = self.entry(id)?;
        Some(entry.collection_tags_known() && entry.has_tag(tag))
    }
    /// Every id `visit_live_tags` visits, and maybe a few more (the tag index's
    /// superset), without reading tags: a projected record's tags are decoded
    /// into new strings on every read.
    pub(crate) fn visit_live_tagged_ids(&self, mut visit: impl FnMut(&str)) {
        let mut slot = self.tag_index.borrow_mut();
        let index = self.refreshed_tag_index(&mut slot);
        let find = |id: &str| self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
        for entry in index.tagged.iter().filter_map(|id| find(id)) {
            if !entry.destroyed() && entry.collection_tags_known() {
                visit(entry.id());
            }
        }
    }
    pub fn visit_live_tags(&self, mut visit: impl FnMut(&str, &[String])) {
        let mut slot = self.tag_index.borrow_mut();
        let index = self.refreshed_tag_index(&mut slot);
        let find = |id: &str| self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
        for entry in index.tagged.iter().filter_map(|id| find(id)) {
            if !entry.destroyed() && entry.collection_tags_known() {
                let tags = entry.tags();
                if !tags.is_empty() {
                    visit(entry.id(), &tags);
                }
            }
        }
    }
    pub fn materialized_values(&self) -> impl Iterator<Item = &Node> {
        self.records.iter().filter_map(|entry| entry.peek_node())
    }
    pub(super) fn unshared_values<'a>(&'a self, root: &'a NodeMap) -> impl Iterator<Item = &'a Node> {
        self.records.iter().filter_map(move |entry| {
            if !entry.is_materialized() { return None; }
            let shared = root.records.find(root.hashes.hash_one(entry.id()), |e| e.id() == entry.id())
                .is_some_and(|other| Rc::ptr_eq(entry, other));
            if shared { None } else { entry.peek_node() }
        })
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
        self.sound_arrivals = self.sound_arrivals.wrapping_add(1);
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

    /// `children`, building the child index first when there is none: one
    /// pass over the world, then each listing costs its own children. For a
    /// caller that lists many folders of a big, busy world in a row (the game
    /// explorer), where `children` alone scans the whole world on every call
    /// until four scans in a row see no change.
    pub fn children_indexed<S: AsRef<str>>(&self, parent: &str, order: &[S]) -> Vec<String> {
        if self.ensure_child_index(order, true) {
            if let Some(result) = self.indexed_children(parent, order) {
                return result;
            }
        }
        self.children(parent, order)
    }

    /// How many live children `parent` has, counted like `children_indexed`
    /// without making a list of them.
    pub fn child_count_indexed<S: AsRef<str>>(&self, parent: &str, order: &[S]) -> usize {
        if self.ensure_child_index(order, true) {
            if let Some(children) = self.map_indexed_children(parent, order, |_| ()) {
                return children.len();
            }
        }
        self.children(parent, order).len()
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
                note_child_index(ChildIndexEvent::Scan);
                return false;
            }
        }
        if order.len() > u32::MAX as usize {
            return false;
        }
        note_child_index(ChildIndexEvent::Build);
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
            dirty_hashes: Vec::new(),
            settled: 0,
        });
        true
    }

    fn drop_child_index(&self) {
        *self.child_index.borrow_mut() = None;
    }

    /// Children from the lazily built index, in `order` order. Returns None
    /// (scan instead) while the index is not warranted or cannot be trusted.
    fn indexed_children<S: AsRef<str>>(&self, parent: &str, order: &[S]) -> Option<Vec<String>> {
        self.map_indexed_children(parent, order, |id| id.as_ref().to_owned())
    }

    // Do not advance the scan counter here: on a cold index the ordinary
    // children path handles small cached lists and decides when to build.
    pub(super) fn shared_children<S: AsRef<str> + Clone>(
        &self, parent: &str, order: &[S],
    ) -> Option<Vec<S>> {
        if self.child_index.borrow().is_none() { return None; }
        self.map_indexed_children(parent, order, Clone::clone)
    }

    fn map_indexed_children<S: AsRef<str>, T>(
        &self, parent: &str, order: &[S], map: impl Fn(&S) -> T,
    ) -> Option<Vec<T>> {
        if !self.ensure_child_index(order, false) {
            return None;
        }
        // Reconciliation consumes the entire journal and inserts moved
        // children in order. No second pass or position buffer is needed.
        if !self.reconcile_child_index_in(order) {
            self.drop_child_index();
            return None;
        }
        let index = self.child_index.borrow();
        let positions = index.as_ref()?.parents.get(parent).map_or(&[][..], Vec::as_slice);
        let mut result = Vec::with_capacity(positions.len());
        for &position in positions {
            let key = order.get(position as usize)?;
            let id = key.as_ref();
            let entry = self.records.find(self.hashes.hash_one(id), |entry| entry.id() == id);
            if !entry.is_some_and(|entry| entry.is_child(parent)) {
                drop(index);
                self.drop_child_index();
                return None;
            }
            result.push(map(key));
        }
        Some(result)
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
        self.map_descendants(root, order, skip, limit, |s| s.as_ref().to_owned())
    }

    pub(super) fn map_descendants<S: AsRef<str>, T>(
        &self,
        root: &str,
        order: &[S],
        skip: impl Fn(&str) -> bool,
        limit: usize,
        map: impl Fn(&S) -> T,
    ) -> Option<Vec<T>> {
        let mut result = Vec::new();
        self.visit_descendants(root, order, |id, _| skip(id), limit, |key, _| {
            result.push(map(key));
            result.len() > limit
        })?;
        Some(result)
    }

    pub(super) fn cached_descendant(
        &self, root: &str, kind: DescendantQuery, query: &str, order: (u64, usize),
        search: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        if root.len() > MAX_CACHED_ID_BYTES || query.len() > MAX_CACHED_ID_BYTES {
            return search();
        }
        let epoch = self.header_epoch();
        {
            let mut cache = self.named_children.borrow_mut();
            cache.refresh(epoch);
            if cache.order != order {
                cache.recursive.clear();
                cache.order = order;
            }
            if let Some((_, _, _, result)) = cache.recursive.iter().rev().find(|(r, k, q, _)|
                *k == kind && r.as_ref() == root && q.as_ref() == query)
            {
                return result.as_deref().map(str::to_owned);
            }
        }
        let result = search();
        if result.as_ref().is_none_or(|id| id.len() <= MAX_CACHED_ID_BYTES) {
            let mut cache = self.named_children.borrow_mut();
            if cache.recursive.len() == 16 { cache.recursive.pop_front(); }
            cache.recursive.push_back((root.into(), kind, query.into(), result.as_deref().map(Into::into)));
        }
        result
    }

    pub(super) fn first_descendant<S: AsRef<str>>(
        &self, root: &str, order: &[S], matches: &impl Fn(&NodeEntry) -> bool,
    ) -> Option<Option<String>> {
        let mut result = None;
        let mut count = 0;
        self.visit_descendants(root, order, |_, _| false, 16, |key, entry| {
            if matches(entry) {
                result = Some(key.as_ref().to_owned());
                return true;
            }
            count += 1;
            count > 400_000
        })?;
        Some(result)
    }

    /// How many descendants of `root` `counts` accepts, without looking into
    /// those `skip` accepts. This walks the subtree alone; `None` when the
    /// child index cannot be trusted (the caller then scans).
    pub(crate) fn count_descendants<S: AsRef<str>>(
        &self, root: &str, order: &[S], skip: impl Fn(&NodeEntry) -> bool,
        counts: impl Fn(&NodeEntry) -> bool,
    ) -> Option<usize> {
        let mut count = 0;
        self.visit_descendants(root, order, |_, entry| skip(entry), order.len(), |_, entry| {
            count += usize::from(counts(entry));
            false
        })?;
        Some(count)
    }

    /// Whether `root` has a descendant `matches` accepts, looking at no more
    /// than `limit` of them (what it looks at is taken off `limit`). `None`
    /// when the limit ran out first or the child index cannot be trusted.
    pub(crate) fn any_descendant<S: AsRef<str>>(
        &self, root: &str, order: &[S], limit: &mut usize,
        matches: impl Fn(&NodeEntry) -> bool,
    ) -> Option<bool> {
        let mut found = false;
        let mut ran_out = false;
        self.visit_descendants(root, order, |_, _| false, 16, |_, entry| {
            if matches(entry) {
                found = true;
                return true;
            }
            if *limit == 0 {
                ran_out = true;
                return true;
            }
            *limit -= 1;
            false
        })?;
        (!ran_out).then_some(found)
    }

    // A visitor may stop early without allocating a full list of IDs.
    fn visit_descendants<S: AsRef<str>>(
        &self, root: &str, order: &[S], skip: impl Fn(&str, &NodeEntry) -> bool,
        reserve: usize, mut stop: impl FnMut(&S, &NodeEntry) -> bool,
    ) -> Option<()> {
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
        let Some(positions) = parents.get(root) else {
            return Some(());
        };
        // Borrow sibling lists from the index instead of copying one queue
        // entry per child. A bounded walk may stop midway through a list;
        // skipped children don't consume its budget.
        let mut queue = std::collections::VecDeque::new();
        let mut siblings = (root, positions.iter());
        // A cycle guard only (the index is a tree); the fast hasher and a
        // presized set were a third of GetDescendants with SipHash growth.
        let mut seen = std::collections::HashSet::<&str, foldhash::fast::RandomState>::with_capacity_and_hasher(
            (positions.len() * 4 + 16).min(reserve.saturating_add(2)).min(order.len().saturating_add(1)),
            Default::default(),
        );
        seen.insert(root);
        loop {
            let Some(&position) = siblings.1.next() else {
                let Some(next) = queue.pop_front() else { break };
                siblings = next;
                continue;
            };
            let key = order.get(position as usize)?;
            let id = key.as_ref();
            let parent = siblings.0;
            let Some(entry) = self.entry(id).filter(|e| e.is_child(parent)) else {
                drop(index);
                self.drop_child_index();
                return None;
            };
            if skip(id, entry) || !seen.insert(id) {
                continue;
            }
            if stop(key, entry) {
                break;
            }
            if let Some(positions) = parents.get(id) {
                queue.push_back((id, positions.iter()));
            }
        }
        Some(())
    }
}

#[cfg(test)]
#[path = "world_nodes_class_order_tests.rs"]
mod class_order_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_count_tracks_destruction_replacement_and_actor_sync() {
        let mut map = NodeMap::default();
        assert_eq!(map.live_count(), 0);
        map.insert("a".into(), node("a", "ws"));
        map.insert("b".into(), node("b", "ws"));
        assert_eq!(map.live_count(), 2);
        map.get_mut("a").unwrap().parent = None;
        assert_eq!(map.live_count(), 2);
        let mut fork = map.clone();
        let saved = map.save_entry("a");
        map.get_mut("a").unwrap().destroyed = true;
        assert_eq!(map.live_count(), 1);
        assert_eq!(fork.live_count(), 2);
        fork.adopt_entry("a", &map);
        assert_eq!(fork.live_count(), 1);
        map.restore_entry("a", saved);
        assert_eq!(map.live_count(), 2);
        fork.insert("a".into(), node("a", "ws"));
        assert_eq!(fork.live_count(), 2);
        fork.remove("b");
        assert_eq!(fork.live_count(), 1);
        assert_eq!(map.live_count(), 2);
    }

    #[test]
    fn roster_epoch_tracks_player_edits_and_actor_sync_but_not_parts() {
        let mut map = NodeMap::default();
        let mut player = node("p", "players");
        player.class_name = "Player".into();
        map.insert("p".into(), player);
        let initial = map.roster_epoch;
        assert_ne!(initial, 0);
        let saved = map.save_entry("p");
        let mut fork = map.clone();
        map.insert("part".into(), node("part", "ws"));
        map.data_mut("part").unwrap();
        map.pose_data_mut("part").unwrap();
        assert_eq!(map.roster_epoch, initial);
        map.data_mut("p").unwrap();
        let changed = map.roster_epoch;
        assert_ne!(changed, initial);
        fork.adopt_entry("p", &map);
        assert_ne!(fork.roster_epoch, initial);
        map.restore_entry("p", saved);
        let restored = map.roster_epoch;
        assert_ne!(restored, changed);
        map.remove("p");
        assert_ne!(map.roster_epoch, restored);
    }

    #[test]
    fn snapshot_regions_keep_adjacent_property_writes_global() {
        let mut map = NodeMap::default();
        let mut terrain = node("lake", "ws");
        terrain.class_name = "Terrain".into();
        map.insert("lake".into(), terrain);
        let cursor = map.sync_cursor();
        let bounds = [[2; 3], [5; 3]];
        map.data_mut("lake").unwrap();
        map.terrain_region_mut("lake", bounds).unwrap();
        map.data_mut("lake").unwrap();
        let mut changes = Vec::new();
        assert!(map.physics_changes_since(cursor, |_, region| changes.push(region)));
        assert_eq!(changes, [None, Some(bounds), None]);
    }

    #[test]
    fn terrain_epoch_follows_host_updates_and_forks_but_not_other_parts() {
        let mut map = NodeMap::default();
        let mut terrain = node("lake", "ws");
        terrain.class_name = "Terrain".into();
        map.insert("lake".into(), terrain);
        let initial = map.terrain_epoch();
        assert_ne!(initial, 0);
        let saved = map.save_entry("lake");
        let mut fork = map.clone();
        map.insert("other".into(), node("other", "ws"));
        map.data_mut("other").unwrap();
        assert_eq!(initial, map.terrain_epoch());
        map.data_mut("lake").unwrap();
        let updated = map.terrain_epoch();
        assert_ne!(initial, updated);
        fork.adopt_entry("lake", &map);
        assert_ne!(fork.terrain_epoch(), initial);
        map.restore_entry("lake", saved);
        let restored = map.terrain_epoch();
        assert_ne!(restored, updated);
        map.remove("lake");
        assert_ne!(map.terrain_epoch(), restored);
    }

    #[test]
    fn received_motion_marks_its_own_entries_only() {
        let mut map = NodeMap::default();
        map.take_changes();
        let start = map.sync_cursor();
        map.note_motion_write("moving");
        map.note_motion_write("moving");
        map.record_write("edited", false);
        map.note_motion_write("edited");
        map.note_motion_write("other");
        map.record_write("other", false);
        let mut seen = Vec::new();
        assert!(map.physics_changes_with_motion_since(start, |id, pose, motion| seen.push((id.to_owned(), pose, motion))));
        assert_eq!(seen, [
            ("moving".to_owned(), false, true),
            ("edited".to_owned(), false, false),
            ("other".to_owned(), false, false),
        ]);
        // The ray cache re-poses a received motion write; a pending general
        // edit to the same part stays a full rebuild.
        assert_eq!(map.take_changes().unwrap().iter().collect::<Vec<_>>(),
            [("moving", true), ("edited", false), ("other", false)]);
    }

    #[test]
    fn rig_changes_ignore_cosmetic_edits_but_preserve_endpoint_edits() {
        let mut map = NodeMap::default();
        let start = map.sync_cursor();
        for i in 0..256 {
            map.note_visual_write(if i % 2 == 0 { "red" } else { "blue" });
        }
        map.record_write("joint", false);
        map.record_write("moving", true);
        let mut changed = Vec::new();
        assert!(map.general_changes_since(start, |id| changed.push(id.to_owned())));
        assert_eq!(changed, ["joint"]);
    }

    #[test]
    fn physics_history_survives_visual_overflow_without_hiding_lost_edits() {
        let mut map = NodeMap::default();
        let stale = map.sync_cursor();
        map.note_terrain_region("old", [[2; 3]; 2]);
        let current = map.sync_cursor();
        let physical = map.nonvisual_epoch();
        for i in 0..SYNC_LOG_LIMIT * 2 {
            map.note_visual_write(if i % 2 == 0 { "red" } else { "blue" });
        }
        assert_ne!(map.epoch(),physical);
        assert_eq!(map.nonvisual_epoch(),physical);
        assert_eq!(map.clone().nonvisual_epoch(),physical);
        assert!(!map.changes_since(current, |_| panic!("actor history was lost")));
        assert!(!map.physics_changes_since(stale, |_, _| panic!("lost terrain edit")));
        assert!(map.physics_changes_since(current, |_, _| panic!("visual wake")));
        map.note_terrain_region("new", [[3; 3]; 2]);
        let terrain = map.nonvisual_epoch();
        assert_ne!(terrain,physical);
        map.record_write("box", true);
        let moved = map.nonvisual_epoch();
        assert_ne!(moved,terrain);
        let mut edits = Vec::new();
        assert!(map.physics_changes_since(current, |id, bounds| edits.push((id.to_owned(), bounds))));
        assert_eq!(edits, [("new".into(), Some([[3; 3]; 2])), ("box".into(), None)]);
        let mut poses = Vec::new();
        assert!(map.physics_changes_with_pose_since(current, |_, pose| poses.push(pose)));
        assert_eq!(poses, [false, true]);
        map.bump_epoch_all();
        assert_ne!(map.nonvisual_epoch(),moved);
        assert!(!map.physics_changes_since(current, |_, _| panic!("bulk reset")));
    }

    #[test]
    fn physics_visits_skip_visual_words_and_preserve_pose_and_terrain_order() {
        let mut map = NodeMap::default();
        let initial = map.sync_cursor();
        for _ in 0..17 {
            map.note_visual_write("paint");
            map.sync_cursor();
        }
        let start = map.sync_cursor();
        map.record_write("moving", true);
        for i in 0..150 {
            map.note_visual_write(if i % 2 == 0 { "red" } else { "blue" });
        }
        map.note_terrain_region("lake", [[4; 3]; 2]);
        for _ in 0..80 {
            map.record_write("moving", true);
            map.sync_cursor();
        }
        for cursor in [initial, start] {
            let mut poses = Vec::new();
            assert!(map.physics_changes_with_pose_since(cursor, |id, pose| {
                assert_eq!(pose, id == "moving");
                poses.push(pose);
            }));
            assert_eq!(poses.len(), 82);
            assert!(!poses[1]);
            let mut count = 0;
            assert!(map.physics_changes_since(cursor, |id, bounds| {
                assert_eq!(bounds, (id == "lake").then_some([[4; 3]; 2]));
                count += 1;
            }));
            assert_eq!(count, 82);
        }
    }

    #[test]
    fn visual_edits_sync_without_masking_physics_writes_in_either_order() {
        let mut map = NodeMap::default();
        map.insert("p".into(), node("p", "ws"));
        let start = map.sync_cursor();
        map.visual_data_mut("p").unwrap();
        let mut ids = Vec::new();
        assert!(map.changes_with_pose_since(start, |id, pose| ids.push((id.to_owned(), pose))));
        assert_eq!(ids, [("p".to_string(), false)]);
        assert!(map.physics_changes_since(start, |_, _| panic!("visual-only wake")));
        for reverse in [false, true] {
            let start = map.sync_cursor();
            if reverse { map.visual_data_mut("p").unwrap(); }
            map.pose_data_mut("p").unwrap();
            if !reverse { map.visual_data_mut("p").unwrap(); }
            let mut count = 0;
            assert!(map.physics_changes_since(start, |_, _| count += 1));
            assert_eq!(count, 1);
            assert!(map.changes_with_pose_since(start, |_, pose| assert!(!pose)));
        }
    }

    #[test]
    fn terrain_regions_do_not_hide_general_writes_or_evicted_edits() {
        let mut map = NodeMap::default();
        let start = map.sync_cursor();
        map.bump_epoch_for("grid");
        map.note_terrain_region("grid", [[1; 3]; 2]);
        map.bump_epoch_for("grid");
        let mut edits = Vec::new();
        assert!(map.physics_changes_since(start, |id, region| {
            assert_eq!(id, "grid");
            edits.push(region);
        }));
        assert_eq!(edits, [None, Some([[1; 3]; 2]), None]);
        let start = map.sync_cursor();
        for x in 0..40 {
            map.note_terrain_region("grid", [[x; 3]; 2]);
        }
        edits.clear();
        assert!(map.physics_changes_since(start, |_, region| edits.push(region)));
        assert_eq!(edits.len(), 40);
        assert_eq!(edits[0], None);
        assert_eq!(edits[39], Some([[39; 3]; 2]));
        map.bump_epoch_all();
        assert!(!map.physics_changes_since(start, |_, _| panic!("stale history")));
    }

    #[test]
    fn conditional_marker_writes_detach_only_a_matching_actor_record() {
        let mut map = NodeMap::default();
        map.insert("joint".into(), node("joint", "root"));
        map.data_mut("joint").unwrap().properties.insert("marker".into(), true.into());
        let fork = map.clone();
        let start = map.sync_cursor();
        let epoch = map.epoch();
        map.edit_animation_if("missing", |_| true, |_| panic!("no such joint"));
        map.edit_animation_if("joint", |_| false, |_| panic!("failed test"));
        assert!(map.same_entry("joint", &fork));
        assert_eq!(map.epoch(), epoch);
        map.edit_animation_if("joint", |node| node.properties.contains_key("marker"), |node| {
            node.properties.remove("marker");
        });
        assert!(!map.same_entry("joint", &fork));
        assert!(fork.peek("joint").unwrap().properties.contains_key("marker"));
        assert!(!map.peek("joint").unwrap().properties.contains_key("marker"));
        let mut changed = Vec::new();
        assert!(map.changes_with_pose_since(start, |id, pose| changed.push((id.to_owned(), pose))));
        assert_eq!(changed, [("joint".to_owned(), true)]);
    }

    #[test]
    fn animation_markers_still_reach_forks_without_queuing_geometry() {
        let mut map = NodeMap::default();
        map.insert("joint".into(), node("joint", "root"));
        let start = map.sync_cursor();
        assert!(map.take_changes().is_none());
        map.animation_data_mut("joint").unwrap();
        assert_eq!(map.take_changes().unwrap().iter().count(), 0);
        let mut count = 0;
        assert!(map.changes_with_pose_since(start, |id, pose| {
            assert_eq!((id, pose), ("joint", true));
            count += 1;
        }));
        assert_eq!(count, 1);
        map.data_mut("joint").unwrap();
        map.animation_data_mut("joint").unwrap();
        assert_eq!(map.take_changes().unwrap().iter().collect::<Vec<_>>(), [("joint", false)]);
    }

    #[test]
    fn packed_logs_preserve_utf8_and_word_boundaries() {
        let mut map = NodeMap::default();
        let start = map.sync_cursor();
        assert!(map.take_changes().is_none());
        let ids = ["", "é", "😺:root", "offset", "xx"];
        let general = [0, 7, 63, 64, 65, 126, 192, 232];
        for i in 0..233 {
            map.record_write(ids[i % ids.len()], !general.contains(&i));
        }
        let changes = map.take_changes().unwrap();
        assert_eq!(changes.iter().count(), 233);
        for (i, (id, pose)) in changes.iter().enumerate() {
            assert_eq!((id, pose), (ids[i % ids.len()], !general.contains(&i)));
        }
        for i in 0..=233 {
            let mut actual = Vec::new();
            assert!(map.general_changes_since((start.0, start.1 + i), |id| actual.push(id.to_owned())));
            let expected = general.iter().filter(|&&j| j >= i as usize)
                .map(|&j| ids[j % ids.len()]).collect::<Vec<_>>();
            assert_eq!(actual, expected);
        }
        for i in 233..SYNC_LOG_LIMIT * 2 + 77 {
            map.record_write(ids[i % ids.len()], i % 5 != 0);
        }
        assert!(!map.general_changes_since(start, |_| panic!("stale")));
        let end = map.sync_cursor();
        let mut count = 0;
        assert!(map.changes_since((end.0, end.1 - 200), |id| {
            assert_eq!(id, ids[(end.1 as usize - 200 + count) % ids.len()]);
            count += 1;
        }));
        assert_eq!(count, 200);
    }

    #[test]
    fn pose_log_keeps_full_edits_across_merging_trimming_and_resets() {
        let mut map = NodeMap::default();
        map.insert("p".into(), node("p", "root"));
        let start = map.sync_cursor();
        assert!(map.take_changes().is_none());
        map.pose_data_mut("p").unwrap();
        map.data_mut("p").unwrap();
        map.pose_data_mut("p").unwrap();
        let second = map.sync_cursor();
        map.pose_data_mut("p").unwrap();
        let mut poses = Vec::new();
        assert!(map.changes_with_pose_since(start, |_, pose| poses.push(pose)));
        assert_eq!(poses, [false, true]);
        assert_eq!(map.take_changes().unwrap().iter().collect::<Vec<_>>(), [("p", false)]);
        assert!(map.changes_with_pose_since(second, |_, pose| assert!(pose)));
        for i in 0..SYNC_LOG_LIMIT {
            map.record_write(if i % 2 == 0 { "q" } else { "p" }, i % 3 == 0);
        }
        assert!(!map.changes_with_pose_since(start, |_, _| panic!("stale cursor")));
        assert!(map.take_changes().is_none());
        let end = map.sync_cursor();
        let mut i = SYNC_LOG_LIMIT - 129;
        assert!(map.changes_with_pose_since((end.0, end.1 - 129), |_, pose| {
            assert_eq!(pose, i % 3 == 0);
            i += 1;
        }));
        assert_eq!(i, SYNC_LOG_LIMIT);
        map.bump_epoch_all();
        assert!(!map.changes_with_pose_since(end, |_, _| panic!("reset cursor")));
        assert!(map.take_changes().is_none());
    }

    fn node(id: &str, parent: &str) -> Node {
        Node {
            id: id.into(),
            class_name: "Folder".into(),
            name: id.into(),
            parent: Some(parent.into()),
            destroyed: false,
            parent_locked: false,
            server_owned: false,
            received_creation_complete: false,
            attributes_known: true,
            collection_tags_known: true,
            projected: None,
            data: None,
        }
    }

    #[test]
    fn visual_effects_subset_prioritizes_running_sources_without_destroyed_records() {
        let mut map = NodeMap::default();
        for i in 0..2_000 {
            let key = format!("id:{i:04}");
            let mut entry = node(&key, "holder");
            entry.destroyed = i % 2 == 0;
            map.insert(key, entry);
        }
        let subset = map.live_class_subset(&["Folder"], 3, |id| id == "id:1999");
        assert_eq!(subset, (vec!["id:1999", "id:0001", "id:0003"], 997));
        map.get_mut("id:1999").unwrap().destroyed = true;
        map.insert("a".into(), node("a", "holder"));
        assert_eq!(map.live_class_subset(&["Folder"], 2, |_| false), (vec!["a","id:0001"], 998));
        assert_eq!(map.live_class_subset(&["Folder"], 0, |_| true), (vec![], 1000));
    }

    #[test]
    fn live_local_tags_from_the_index_match_a_full_scan_through_changes() {
        let scan = |map: &NodeMap| {
            let mut all: Vec<(String, Vec<String>)> = map
                .records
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
                .collect();
            all.sort();
            all
        };
        let indexed = |map: &NodeMap| {
            let mut all = map.live_local_tags();
            all.sort();
            all
        };
        let mut map = NodeMap::default();
        for i in 0..20 {
            let mut n = node(&format!("n{i}"), "root");
            if i % 3 == 0 {
                n.collection_tags.push(format!("t{}", i % 2));
            }
            map.insert(format!("n{i}"), n);
        }
        assert_eq!(indexed(&map), scan(&map));
        assert!(!scan(&map).is_empty());
        map.get_mut("n1").unwrap().collection_tags.push("late".into());
        map.get_mut("n0").unwrap().collection_tags.clear();
        map.get_mut("n3").unwrap().destroyed = true;
        map.remove("n6");
        let mut fresh = node("fresh", "root");
        fresh.collection_tags.push("t9".into());
        map.insert("fresh".into(), fresh);
        let mut unknown = node("unknown", "root");
        unknown.collection_tags.push("t9".into());
        unknown.collection_tags_known = false;
        map.insert("unknown".into(), unknown);
        assert_eq!(indexed(&map), scan(&map));
        assert!(indexed(&map).iter().any(|(id, _)| id == "n1"));
        assert!(!indexed(&map).iter().any(|(id, _)| id == "n0" || id == "n3" || id == "n6"));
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
    fn named_lookup_storage_stays_bounded_and_releases_burst_capacity() {
        let mut nodes = NodeMap::default();
        nodes.insert("a".into(), node("a", "root"));
        let order = ["a"];
        for i in 0..8192 {
            let name = format!("{i:0200}");
            assert!(nodes.child_named("root", &name, &order).is_none());
        }
        let bytes = |nodes: &NodeMap| {
            let cache = nodes.named_children.borrow();
            let strings = cache.found.iter().map(|(p,n,id)|
                p.len() + n.len() + id.as_ref().map_or(0, |s| s.len())).sum::<usize>();
            (strings, cache.found.capacity())
        };
        let (strings, capacity) = bytes(&nodes);
        eprintln!("name cache: {strings} string bytes, {capacity} slots");
        assert!(strings <= 256 * 1024);
        nodes.get_mut("a").unwrap().name = "new".into();
        assert_eq!(nodes.child_named("root", "new", &order).as_deref(), Some("a"));
        assert_eq!(bytes(&nodes).0, 8);
        assert!(bytes(&nodes).1 <= 256);
    }

    #[test]
    fn oversized_names_and_ids_are_searchable_without_retaining_them() {
        let mut nodes = NodeMap::default();
        let long = "x".repeat(8192);
        let order = ["a", "b", long.as_str()];
        nodes.insert("a".into(), node("a", "root"));
        nodes.get_mut("a").unwrap().name = long.as_str().into();
        nodes.insert("b".into(), node("b", &long));
        nodes.insert(long.clone(), node(&long, "root"));
        nodes.get_mut(&long).unwrap().name = "large".into();
        assert_eq!(nodes.child_named("root", &long, &order).as_deref(), Some("a"));
        assert_eq!(nodes.child_named(&long, "b", &order).as_deref(), Some("b"));
        assert_eq!(nodes.child_named("root", "large", &order).as_deref(), Some(long.as_str()));
        assert!(nodes.child_named("missing", &long, &order).is_none());
        assert!(nodes.named_children.borrow().found.is_empty());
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
    fn class_counts_recheck_reused_slices_and_keep_static_groups_current() {
        const GROUP: &[&str] = &["Folder", "Part"];
        let mut map = NodeMap::default();
        map.insert("f".into(), node("f", "ws"));
        let mut classes = ["Folder"];
        assert_eq!(map.class_count(&classes), 1);
        classes[0] = "Part";
        assert_eq!(map.class_count(&classes), 0);
        assert_eq!(map.static_class_count(GROUP), 1);
        assert_eq!(map.class_count(&["Part"]), 0);
        let mut p = node("p", "ws");
        p.class_name = "Part".into();
        map.insert("p".into(), p);
        assert_eq!(map.static_class_count(GROUP), 2);
        assert_eq!(map.class_count(&["Part", "Part"]), 2);
        map.remove("p");
        assert_eq!(map.static_class_count(GROUP), 1);
        assert_eq!(map.class_count(&classes), 0);
        assert_eq!(map.class_count(&[]), 0);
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
        // Marking it again journals nothing new; the hash list follows the id list.
        nodes.get_mut("a2").unwrap().parent = Some("b".into());
        {
            let index = nodes.child_index.borrow();
            let index = index.as_ref().unwrap();
            assert_eq!(index.dirty.iter().filter(|(id, _)| id.as_ref() == "a2").count(), 1);
            assert_eq!(index.dirty.len(), index.dirty_hashes.len());
            for ((id, _), &hash) in index.dirty.iter().zip(&index.dirty_hashes) {
                assert_eq!(hash, nodes.hashes.hash_one(id.as_ref()));
            }
        }
        check(&nodes, &order);
        {
            let index = nodes.child_index.borrow();
            let index = index.as_ref().unwrap();
            assert_eq!(index.dirty.len(), index.dirty_hashes.len());
        }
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

    /// A burst of writes that fills the dirty journal (an Actor refresh merging
    /// hundreds of records) keeps the child index when only a few of the records
    /// moved: those are placed again at the next query, and no query scans.
    #[test]
    fn many_writes_with_a_few_moves_keep_the_child_index() {
        let mut nodes = NodeMap::default();
        let mut order = vec!["root".to_owned(), "a".to_owned(), "b".to_owned()];
        nodes.insert("root".into(), node("root", "game"));
        nodes.insert("a".into(), node("a", "root"));
        nodes.insert("b".into(), node("b", "root"));
        for i in 0..600 {
            let id = format!("p{i}");
            nodes.insert(id.clone(), node(&id, "a"));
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
            let _ = nodes.children("a", &order);
        }
        assert!(nodes.child_index.borrow().is_some());
        // Moves and a removal first, then enough plain writes to fill the journal
        // several times over.
        for i in (0..600).step_by(50) {
            nodes.get_mut(&format!("p{i}")).unwrap().parent = Some("b".into());
        }
        nodes.remove("p7");
        nodes.get_mut("p333").unwrap().destroyed = true;
        for i in 0..600 {
            if let Some(node) = nodes.get_mut(&format!("p{i}")) {
                node.name = format!("renamed{i}");
            }
        }
        assert!(nodes.child_index.borrow().is_some(), "the index was dropped");
        let before = child_index_events();
        expect(&nodes, &order, "a");
        expect(&nodes, &order, "b");
        expect(&nodes, &order, "p1");
        assert_eq!(child_index_events(), before, "a child query scanned or rebuilt the index");
        // Moved records alone filling the journal still drop it, and the next
        // query builds it again at once instead of scanning first.
        for i in 0..600 {
            if let Some(node) = nodes.get_mut(&format!("p{i}")) {
                node.parent = Some(if i % 2 == 0 { "a" } else { "b" }.into());
            }
        }
        assert!(nodes.child_index.borrow().is_none());
        let before = child_index_events();
        expect(&nodes, &order, "a");
        let after = child_index_events();
        assert_eq!((after[1] - before[1], after[2] - before[2]), (0, 1), "scans, builds");
        expect(&nodes, &order, "b");
    }

    /// Bursts of writes that fill the child index journal (mostly property writes,
    /// some reparents into nested folders, removals as World makes them, records
    /// created again or replaced, destroyed records forgotten), with child, name and
    /// descendant queries between bursts: every answer must match a scan of the order.
    #[test]
    fn child_index_matches_a_scan_through_random_bursts() {
        let scan = |nodes: &NodeMap, order: &[String], parent: &str| -> Vec<String> {
            order
                .iter()
                .filter(|id| nodes.get(id).is_some_and(|n| !n.destroyed && n.parent.as_deref() == Some(parent)))
                .cloned()
                .collect()
        };
        let bfs = |nodes: &NodeMap, order: &[String], root: &str| -> Vec<String> {
            let mut seen = std::collections::HashSet::new();
            seen.insert(root.to_owned());
            let mut level = vec![root.to_owned()];
            let mut out = Vec::new();
            while !level.is_empty() {
                let mut next = Vec::new();
                for parent in &level {
                    for child in scan(nodes, order, parent) {
                        if seen.insert(child.clone()) {
                            next.push(child);
                        }
                    }
                }
                out.extend(next.iter().cloned());
                level = next;
            }
            out
        };
        for seed in 1..=3u64 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let tops = ["root", "a", "b", "c", "d"];
            let mut nodes = NodeMap::default();
            let mut order: Vec<String> = vec!["root".into()];
            nodes.insert("root".into(), node("root", "game"));
            for top in &tops[1..] {
                nodes.insert((*top).into(), node(top, "root"));
                order.push((*top).into());
            }
            // Folders sit only under the top parents, so nesting cannot make a cycle.
            let folders: Vec<String> = (0..12).map(|i| format!("f{i}")).collect();
            for (i, folder) in folders.iter().enumerate() {
                nodes.insert(folder.clone(), node(folder, tops[1 + i % 4]));
                order.push(folder.clone());
            }
            let mut ids: Vec<String> = Vec::new();
            for i in 0..900 {
                let id = format!("n{i}");
                let parent = if i % 3 == 0 { folders[i % 12].clone() } else { tops[i % 5].to_owned() };
                nodes.insert(id.clone(), node(&id, &parent));
                order.push(id.clone());
                ids.push(id);
            }
            for _ in 0..(CHILD_INDEX_AFTER_SCANS + 1) {
                let _ = nodes.children("a", &order);
            }
            for round in 0..60 {
                let burst = match next() % 4 {
                    0 => 1 + next() % 40,
                    1 => 200 + next() % 200,
                    _ => 300 + next() % 1500,
                };
                let move_rate = [0u64, 1, 3, 10, 40][(next() % 5) as usize];
                for step in 0..burst {
                    let id = ids[(next() % ids.len() as u64) as usize].clone();
                    let r = next() % 1000;
                    if r < move_rate * 10 {
                        let to = match next() % 3 {
                            0 => folders[(next() % 12) as usize].clone(),
                            _ => tops[(next() % 5) as usize].to_owned(),
                        };
                        if let Some(n) = nodes.get_mut(&id) {
                            n.parent = Some(to);
                        }
                        continue;
                    }
                    match next() % 100 {
                        0 => {
                            if let Some(n) = nodes.get_mut(&id) {
                                n.parent = None;
                            }
                        }
                        1 | 2 if ids.len() > 300 => {
                            // A received removal: World marks the record destroyed in place.
                            if let Some(n) = nodes.get_mut(&id) {
                                n.destroyed = true;
                                n.parent = None;
                            }
                        }
                        3 => {
                            // The same id created again (streamed back in): a replacement record.
                            if nodes.get(&id).is_some_and(|n| n.destroyed) {
                                let to = tops[(next() % 5) as usize];
                                nodes.insert(id.clone(), node(&id, to));
                            }
                        }
                        4 => {
                            let new = format!("m{seed}_{round}_{step}");
                            let to = folders[(next() % 12) as usize].clone();
                            nodes.insert(new.clone(), node(&new, &to));
                            order.push(new.clone());
                            ids.push(new);
                        }
                        5 => {
                            // A replacement record (same id, maybe another parent).
                            if nodes.contains_key(&id) {
                                let to = tops[(next() % 5) as usize];
                                nodes.insert(id.clone(), node(&id, to));
                            }
                        }
                        _ => {
                            if let Some(n) = nodes.get_mut(&id) {
                                n.name = format!("w{round}_{step}");
                            }
                        }
                    }
                }
                if next() % 8 == 0 {
                    let dead: Vec<String> = order
                        .iter()
                        .filter(|id| nodes.get(id).is_some_and(|n| n.destroyed))
                        .cloned()
                        .collect();
                    let gone: std::collections::HashSet<String> =
                        nodes.forget_destroyed(&dead).into_iter().map(str::to_owned).collect();
                    order.retain(|id| !gone.contains(id));
                    ids.retain(|id| !gone.contains(id));
                }
                for _ in 0..(1 + next() % 4) {
                    let parent = match next() % 3 {
                        0 => folders[(next() % 12) as usize].clone(),
                        _ => tops[(next() % 5) as usize].to_owned(),
                    };
                    match next() % 4 {
                        0 => {
                            let want = scan(&nodes, &order, &parent);
                            let probe = want.get((next() % (want.len() as u64 + 1)) as usize).cloned();
                            let name = probe
                                .as_ref()
                                .and_then(|id| nodes.get(id).map(|n| n.name.clone()))
                                .unwrap_or_else(|| "missing".into());
                            let expect = want
                                .iter()
                                .find(|id| nodes.get(id).is_some_and(|n| n.name == name))
                                .cloned();
                            assert_eq!(
                                nodes.first_matching_child(&parent, &order, |entry| entry.name_matches(&name)),
                                expect,
                                "seed {seed} round {round}: first child of {parent} named {name}"
                            );
                        }
                        1 => {
                            let got = nodes.indexed_descendants(&parent, &order, |_| false, usize::MAX - 1);
                            if let Some(got) = got {
                                assert_eq!(got, bfs(&nodes, &order, &parent), "seed {seed} round {round}: descendants of {parent}");
                            }
                        }
                        _ => {
                            assert_eq!(
                                nodes.children(&parent, &order),
                                scan(&nodes, &order, &parent),
                                "seed {seed} round {round}: children of {parent}"
                            );
                        }
                    }
                }
            }
            for top in tops {
                assert_eq!(nodes.children(top, &order), scan(&nodes, &order, top), "seed {seed}: final children of {top}");
            }
        }
    }

    /// A journal held just under full by moved records (an Actor refresh that
    /// removes a couple of hundred coins, then merges thousands of writes) checks
    /// each later write once instead of every journaled record for every write,
    /// and keeps the index and its answers.
    #[test]
    fn a_journal_held_full_by_moved_records_checks_each_write_once() {
        let mut nodes = NodeMap::default();
        let mut order = vec!["root".to_owned(), "a".to_owned(), "b".to_owned()];
        nodes.insert("root".into(), node("root", "game"));
        nodes.insert("a".into(), node("a", "root"));
        nodes.insert("b".into(), node("b", "root"));
        let ids: Vec<String> = (0..20_000).map(|i| format!("p{i}")).collect();
        for id in &ids {
            nodes.insert(id.clone(), node(id, "a"));
            order.push(id.clone());
        }
        for _ in 0..(CHILD_INDEX_AFTER_SCANS + 1) {
            let _ = nodes.children("a", &order);
        }
        assert!(nodes.child_index.borrow().is_some());
        for id in &ids[..CHILD_INDEX_MAX_DIRTY - 1] {
            nodes.get_mut(id).unwrap().parent = Some("b".into());
        }
        let before = COMPACTION_CHECKS.with(std::cell::Cell::get);
        let writes = &ids[10_000..];
        for id in writes {
            nodes.get_mut(id).unwrap().name = "renamed".into();
        }
        let checks = COMPACTION_CHECKS.with(std::cell::Cell::get) - before;
        assert!(checks <= 2 * writes.len() as u64, "{checks} journal checks for {} writes", writes.len());
        assert!(nodes.child_index.borrow().is_some(), "the index was dropped");
        let scanned: Vec<String> = order
            .iter()
            .filter(|id| nodes.get(id).is_some_and(|n| n.parent.as_deref() == Some("b")))
            .cloned()
            .collect();
        assert_eq!(nodes.children("b", &order), scanned);
        assert_eq!(nodes.children("b", &order).len(), CHILD_INDEX_MAX_DIRTY - 1);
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
    fn wide_subtrees_keep_breadth_first_order_after_skipping_a_prefix() {
        let mut nodes = NodeMap::default();
        let mut order = vec!["nested".to_owned()];
        nodes.insert("nested".into(), node("nested", "root"));
        for i in 0..2048 {
            let id = format!("child{i}");
            nodes.insert(id.clone(), node(&id, "nested"));
            order.push(id);
        }
        for (id, parent) in [("tail", "root"), ("leaf", "tail")] {
            nodes.insert(id.into(), node(id, parent));
            order.push(id.into());
        }
        let skip = |id: &str| id.starts_with("child") && id != "child2047";
        assert_eq!(nodes.indexed_descendants("root", &order, skip, 2).unwrap(),
            ["nested", "tail", "child2047"]);
        assert_eq!(nodes.indexed_descendants("root", &order, skip, usize::MAX).unwrap(),
            ["nested", "tail", "child2047", "leaf"]);
        assert_eq!(nodes.indexed_descendants("nested", &order, |_| false, 0).unwrap(), ["child0"]);
    }

    #[test]
    #[ignore = "manual bounded hierarchy traversal benchmark"]
    fn measure_wide_subtree_limit() {
        let mut nodes = NodeMap::default();
        let mut order = Vec::new();
        for i in 0..16384 {
            let id = format!("child{i}");
            nodes.insert(id.clone(), node(&id, "root"));
            order.push(id);
        }
        let query = || nodes.indexed_descendants("root", &order, |_| false, 256).unwrap();
        assert_eq!(query().len(), 257);
        for _ in 0..3 {
            let start = std::time::Instant::now();
            for _ in 0..200 { assert_eq!(query().len(), 257); }
            eprintln!("wide query: {:?}", start.elapsed()/200);
        }
    }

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
    let projected = node.projected.as_ref().unwrap();
    // Presence checks must not rebuild every candidate's vectors and matrices.
    // A PV-only record still needs normalization to establish a usable frame.
    (node.properties.contains_key("Size") || projected.size_key().ok().flatten().is_some())
        && (node.properties.contains_key("CFrame")
            || projected.raw().has_property("CFrame")
            || projected.property("CFrame").ok().flatten().is_some())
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
    if let Some(pos) = projected.projected_position_vec3() {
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
