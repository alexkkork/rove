//! the official vm lives on a rust thread and gets live deltas in order.
//! receiving packets must never wait for a vm call on the transport executor.
use crate::engine_world_projection::ProjectionContext;
use crate::engine_world_view::{SharedProjectedWorldView, SharedWorldView};
use crate::runtime_owner::{successful, Runtime};
use crate::session_integrity::SessionIntegrityObserver;
use rove_client_core::{
    runtime_delta::RuntimeDeltaNormalizer,
    runtime_snapshot::{build_runtime_snapshot_from_view_selecting, RuntimeSnapshotMetadata},
    session::{SessionCore, SessionRecord},
    world::WorldView,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::Read,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_SOURCE: usize = 100 * 1024 * 1024;
// Ordinary batches retain at most 2 MiB of accounted JSON. One larger valid
// record is allowed only in an empty queue; all following records wait.
const QUEUE_BYTES: usize = 2 * 1024 * 1024;
/// A record charged more than this is noted on stderr (once per process)
/// when it is queued; it still reaches the VM (see `Mailbox::push`).
const MAX_RECORD_BYTES: usize = 32 * 1024 * 1024;
const QUEUE_RECORDS: usize = 256;
// Shared frames pin immutable COW index versions in addition to their compact
// JSON. Bound that version backlog independently of the JSON byte allowance.
const SHARED_QUEUE_RECORDS: usize = 4;
/// A received message older than this when the world owner turns it into an
/// update means the client is behind the server (`Mailbox::producer_behind`).
const PRODUCER_BEHIND: Duration = Duration::from_millis(100);
const BATCH_BYTES: usize = 4 * 1024 * 1024;
const LARGE_SHARED_BYTES: usize = 256 * 1024;
const MAILBOX_SHRINK_MIN_CAPACITY: usize = 16;
const MAILBOX_IDLE_CAPACITY: usize = 8;

#[cfg(feature = "rust-host")]
struct SessionAwards {
    user: u64,
    assets: Arc<crate::animation_assets::AnimationAssetBackend>,
}

#[cfg(feature = "rust-host")]
impl crate::rust_host::client_data::BadgeAwardReader for SessionAwards {
    fn read(&self, local_user: i64, ids: &[i64]) -> Result<Value, ()> {
        if u64::try_from(local_user) != Ok(self.user) { return Err(()); }
        self.assets.badge_awards(self.user, ids)
    }
    fn session_get(&self, path: &str) -> Result<Value, ()> {
        self.assets.session_get(path)
    }
    fn player_policy(&self, local_user: i64) -> Result<Value, ()> {
        if u64::try_from(local_user) != Ok(self.user) { return Err(()); }
        self.assets.player_policy()
    }
}

/// Owned by one launch, never by the process or a public session report.
#[derive(Clone, Default)]
pub struct TeleportSettings(Arc<Mutex<Option<(u64, i64, TeleportPayload)>>>);

pub(crate) struct TeleportPayload {
    pub settings: serde_json::Map<String, Value>,
    pub screen: Option<Box<[u8]>>,
}

#[derive(Clone)]
pub struct RuntimeConfig {
    teleport_settings: Option<TeleportSettings>,
    teleport_scope: Option<(u64, i64)>,
    source: String,
    memory: u32,
    pub(crate) pinned_session_code: bool,
    animation_backend: Option<Arc<dyn crate::animation_assets::AnimationBackend>>,
    #[cfg(feature = "rust-host")]
    awards: Option<Arc<SessionAwards>>,
    pub(crate) dashboard: Option<crate::dashboard::DashboardControl>,
}
impl RuntimeConfig {
    pub fn with_teleport_settings(mut self, settings: TeleportSettings) -> Self {
        self.teleport_settings = Some(settings);
        self
    }

    pub(crate) fn bind_teleport_scope(&mut self, user: u64, universe: i64) {
        self.teleport_scope = (user > 0 && universe > 0).then_some((user, universe));
    }

    #[cfg(feature = "rust-host")]
    fn save_teleport_settings(&self, vm: &mut Runtime) {
        let (Some(store), Some((user, universe))) = (&self.teleport_settings, self.teleport_scope) else {
            return;
        };
        let settings = vm.export_teleport_settings().ok().flatten();
        if let Ok(mut slot) = store.0.lock() {
            *slot = settings.map(|data| (user, universe, data));
        }
    }

    fn create_vm(&self, snapshot: Value, view: Option<&SharedProjectedWorldView>) -> Result<Runtime, String> {
        let mut vm = Runtime::with_animation_backend(snapshot, self.memory,
            self.animation_backend.clone().unwrap_or_else(crate::animation_assets::default_backend), view)?;
        #[cfg(feature = "rust-host")]
        if let Some(store) = &self.teleport_settings {
            let saved = store.0.lock().ok().and_then(|mut slot| slot.take());
            if let Some((user, universe, settings)) = saved {
                if self.teleport_scope == Some((user, universe)) {
                    vm.import_teleport_settings(settings)?;
                }
            }
        }
        #[cfg(feature = "rust-host")]
        if let Some(reader) = &self.awards {
            vm.set_badge_award_reader(Some(reader.clone()))?;
            vm.with_host_world(|lua, _| {
                lua.set_app_data(crate::rust_host::web_lookup::SessionFriends {
                    user: reader.user,
                    assets: reader.assets.clone(),
                    recent: Default::default(),
                });
                Ok(())
            })?.ok_or_else(|| "Client closed".to_owned())?;
        }
        Ok(vm)
    }

    #[cfg(test)]
    pub(crate) fn owned_fixture(source: &str) -> Self {
        Self {
            source: source.into(),
            teleport_settings: None, teleport_scope: None,
            pinned_session_code: false,
            memory: 32,
            animation_backend: None,
            #[cfg(feature = "rust-host")]
            awards: None,
            dashboard: None,
        }
    }
    pub fn from_file(path: &Path, memory: u32) -> Result<Self, String> {
        if !(8..=1536).contains(&memory) {
            return Err("Lua memory limit must be 8..512 MiB".into());
        }
        let file = File::open(path).map_err(|_| "script file unavailable")?;
        let metadata = file.metadata().map_err(|_| "script metadata unavailable")?;
        if !metadata.is_file() || metadata.len() > MAX_SOURCE as u64 {
            return Err("script must be a regular file of at most 100 MiB".into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_SOURCE as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "script read failed")?;
        if bytes.len() > MAX_SOURCE {
            return Err("script exceeds 100 MiB".into());
        }
        let source = String::from_utf8(bytes).map_err(|_| "script must be UTF-8")?;
        Ok(Self { source, memory, pinned_session_code: false, animation_backend: None, dashboard: None,
            teleport_settings: None, teleport_scope: None,
            #[cfg(feature = "rust-host")]
            awards: None })
    }
    pub fn interactive(memory: u32, dashboard: crate::dashboard::DashboardControl) -> Result<Self, String> {
        if !(8..=1536).contains(&memory) { return Err("Lua memory limit must be 8..512 MiB".into()); }
        Ok(Self { source: String::new(), memory, pinned_session_code: false, animation_backend: None, dashboard: Some(dashboard),
            teleport_settings: None, teleport_scope: None,
            #[cfg(feature = "rust-host")]
            awards: None })
    }
    pub fn with_animation_backend(mut self, backend: Arc<dyn crate::animation_assets::AnimationBackend>) -> Self {
        #[cfg(feature = "rust-host")]
        { self.awards = None; }
        self.animation_backend = Some(backend);
        self
    }

    pub fn with_session_assets(mut self, user: u64, assets: Arc<crate::animation_assets::AnimationAssetBackend>) -> Self {
        #[cfg(feature = "rust-host")]
        { self.awards = Some(Arc::new(SessionAwards { user, assets: assets.clone() })); }
        self.animation_backend = Some(assets);
        self
    }
}

#[allow(dead_code)]
enum Frame {
    Init(Value),
    Delta(Value),
    SharedInit(Value, SharedProjectedWorldView),
    SharedDelta(Value, SharedProjectedWorldView),
    PackedShared {
        initialization: bool,
        bytes: Box<[u8]>,
        view: SharedProjectedWorldView,
        charge: usize,
    },
}
impl Frame {
    fn charge(&self) -> usize {
        match self {
            Self::Init(v) | Self::Delta(v) | Self::SharedInit(v, _) | Self::SharedDelta(v, _) => {
                estimated_bytes(v)
            }
            Self::PackedShared { charge, .. } => *charge,
        }
    }
    fn shared(&self) -> bool {
        matches!(
            self,
            Self::SharedInit(..) | Self::SharedDelta(..) | Self::PackedShared { .. }
        )
    }
    // Large queued headers that actually sit behind in-flight VM work collapse
    // their JSON maps into a tight byte slice until the VM owner applies them.
    fn pack(self, charge: usize) -> Result<Self, String> {
        if charge < LARGE_SHARED_BYTES {
            return Ok(self);
        }
        let (initialization, value, view) = match self {
            Self::SharedInit(value, view) => (true, value, view),
            Self::SharedDelta(value, view) => (false, value, view),
            other => return Ok(other),
        };
        let mut bytes = serde_json::to_vec(&value).map_err(|_| "VM header encoding failed")?;
        drop(value);
        bytes.shrink_to_fit();
        Ok(Self::PackedShared {
            initialization,
            bytes: bytes.into_boxed_slice(),
            view,
            charge,
        })
    }
    fn into_parts(self) -> Result<(bool, Value, Option<SharedProjectedWorldView>), String> {
        Ok(match self {
            Self::Init(value) => (true, value, None),
            Self::Delta(value) => (false, value, None),
            Self::SharedInit(value, view) => (true, value, Some(view)),
            Self::SharedDelta(value, view) => (false, value, Some(view)),
            Self::PackedShared {
                initialization,
                bytes,
                view,
                ..
            } => {
                let value =
                    serde_json::from_slice(&bytes).map_err(|_| "VM header decoding failed")?;
                drop(bytes);
                (initialization, value, Some(view))
            }
        })
    }
}
struct Queued {
    frame: Frame,
    charge: usize,
    queued_at: Instant,
}
#[derive(Default)]
struct QueueState {
    records: VecDeque<Queued>,
    bytes: usize,
    peak_bytes: usize,
    large_shared_inflight: bool,
    closed: bool,
    failed: bool,
    /// Set by `poke`: the owner's next wait returns at once (AFK wake-up).
    poked: bool,
}
#[derive(Default)]
struct Mailbox {
    streams: Arc<crate::stream_prefetch::Prefetch>,
    state: Mutex<QueueState>,
    changed: Condvar,
    /// Set by the world owner while it holds a received message it has not
    /// pushed yet: more data is on its way, so a drain may wait a moment for
    /// it instead of running a frame first.
    producer_backlog: std::sync::atomic::AtomicBool,
    /// How long the message the world owner holds has waited since it was
    /// received (ms); see `producer_behind`.
    producer_age_ms: std::sync::atomic::AtomicU64,
}
impl Mailbox {
    /// The world owner is behind the server: the message it holds was received
    /// long enough ago that a drain should wait for its update rather than run
    /// a frame first (`SharedDrainBudget::backlog_wait`).
    fn producer_behind(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.producer_backlog.load(Ordering::Acquire)
            && self.producer_age_ms.load(Ordering::Relaxed) >= PRODUCER_BEHIND.as_millis() as u64
    }
    fn note_producer_age(&self, age_ms: u64) {
        self.producer_age_ms.store(age_ms, std::sync::atomic::Ordering::Relaxed);
    }
    fn note_producer_backlog(&self, backlog: bool) {
        use std::sync::atomic::Ordering;
        if self.producer_backlog.swap(backlog, Ordering::AcqRel) != backlog && !backlog {
            // A drain waiting for more ends now; `lock` orders this with its wait.
            drop(self.state.lock());
            self.changed.notify_all();
        }
    }
    fn push(&self, mut frame: Frame) -> Result<(), String> {
        let charge = frame.charge();
        let record_limit = if frame.shared() {
            SHARED_QUEUE_RECORDS
        } else {
            QUEUE_RECORDS
        };
        // A record of any size goes in: one larger than the queue's byte
        // allowance waits below for an empty queue and is then the only one
        // queued, so the queue still holds at most one large record. It is
        // already built, so refusing it saved no memory, and it left the VM's
        // world without that update for the rest of the session and the
        // session reported "VM update exceeds bounded queue capacity" (every
        // Adopt Me session, whose world of over 70,000 instances gets updates
        // estimated at more than MAX_RECORD_BYTES).
        if charge > MAX_RECORD_BYTES {
            use std::sync::atomic::{AtomicBool, Ordering};
            static NOTED: AtomicBool = AtomicBool::new(false);
            if !NOTED.swap(true, Ordering::Relaxed) {
                eprintln!("VM update of {charge} estimated bytes queued alone (larger than {MAX_RECORD_BYTES})");
            }
        }
        let mut state = self.state.lock().map_err(|_| "VM queue poisoned")?;
        if state.closed || state.failed {
            return Err("VM owner stopped".into());
        }
        // Fast path: when the queue is empty and no large shared frame is
        // currently in flight on the VM thread, hand the `Value` directly to
        // the consumer without `serde_json::to_vec` -> `from_slice` round-trips
        // or temporary double-RAM buffers.
        if !state.records.is_empty() || state.large_shared_inflight {
            if charge >= LARGE_SHARED_BYTES
                && matches!(frame, Frame::SharedInit(..) | Frame::SharedDelta(..))
            {
                drop(state);
                frame = frame.pack(charge)?;
                state = self.state.lock().map_err(|_| "VM queue poisoned")?;
            }
            while !state.closed
                && !state.failed
                && !state.records.is_empty()
                && (state.records.len() >= record_limit
                    || charge > QUEUE_BYTES.saturating_sub(state.bytes))
            {
                state = self.changed.wait(state).map_err(|_| "VM queue poisoned")?;
            }
            if state.closed || state.failed {
                return Err("VM owner stopped".into());
            }
        }
        state.bytes += charge;
        state.peak_bytes = state.peak_bytes.max(state.bytes);
        state.records.push_back(Queued { frame, charge, queued_at: Instant::now() });
        self.changed.notify_all();
        Ok(())
    }
    #[cfg(test)]
    fn next(&self) -> Result<Option<Vec<Frame>>, String> {
        Ok(self
            .next_queued_with_wait(Duration::from_millis(20))?
            .map(|batch| batch.into_iter().map(|queued| queued.frame).collect()))
    }
    fn next_queued_with_wait(&self, wait: Duration) -> Result<Option<Vec<Queued>>, String> {
        let mut state = self.state.lock().map_err(|_| "VM queue poisoned")?;
        if std::mem::take(&mut state.poked) {
            // Woken for user input: run a step now.
        } else if state.records.is_empty() && !state.closed && !state.failed {
            let pair = self
                .changed
                .wait_timeout(state, wait)
                .map_err(|_| "VM queue poisoned")?;
            state = pair.0;
            state.poked = false;
        }
        if state.failed {
            return Err("VM queue stopped after failure".into());
        }
        if state.records.is_empty() {
            if state.records.capacity() > MAILBOX_SHRINK_MIN_CAPACITY {
                state.records.shrink_to(MAILBOX_IDLE_CAPACITY);
            }
            return Ok(if state.closed { None } else { Some(vec![]) });
        }
        let first = state.records.pop_front().unwrap();
        crate::receive_lag::note_vm_wait(first.queued_at.elapsed());
        state.large_shared_inflight = first.frame.shared() && first.charge >= LARGE_SHARED_BYTES;
        state.bytes -= first.charge;
        let mut bytes = first.charge;
        let mut batch = vec![first];
        while let Some(next) = state.records.front() {
            if batch.len() >= 64
                || next.charge > BATCH_BYTES.saturating_sub(bytes)
                || !batchable_queued(batch.last().unwrap(), next)
            {
                break;
            }
            let next = state.records.pop_front().unwrap();
            state.bytes -= next.charge;
            bytes += next.charge;
            batch.push(next);
        }
        if state.records.capacity() > MAILBOX_SHRINK_MIN_CAPACITY
            && state.records.len() <= SHARED_QUEUE_RECORDS
        {
            state.records.shrink_to(MAILBOX_IDLE_CAPACITY);
        }
        self.changed.notify_all();
        Ok(Some(batch))
    }
    #[cfg(test)]
    fn next_shared_compatible(&self, delta: &Value) -> Result<bool, String> {
        self.next_shared_compatible_within(delta, Duration::ZERO)
    }
    /// Whether the next queued record is a shared delta that may be applied
    /// before the frame runs. With the queue empty while the world owner is
    /// still turning received messages into deltas, waits up to `wait` for
    /// the next one: during a slow frame only four shared records fit in the
    /// queue, and a drain that ended whenever the world owner was a moment
    /// behind applied only those four per frame (Brookhaven at 8 FPS fell
    /// seconds behind the server).
    fn next_shared_compatible_within(&self, delta: &Value, wait: Duration) -> Result<bool, String> {
        if delta.get("local_player").is_some() {
            return Ok(false);
        }
        let deadline = Instant::now() + wait;
        let mut state = self.state.lock().map_err(|_| "VM queue poisoned")?;
        loop {
            if state.failed {
                return Ok(false);
            }
            if let Some(next) = state.records.front() {
                return Ok(next.charge < LARGE_SHARED_BYTES
                    && matches!(&next.frame, Frame::SharedDelta(value, _)
                        if value.get("local_player").is_none()
                            && same_load_barriers(value, delta)));
            }
            let now = Instant::now();
            if state.closed
                || now >= deadline
                || !self.producer_backlog.load(std::sync::atomic::Ordering::Acquire)
            {
                return Ok(false);
            }
            state = self
                .changed
                .wait_timeout(state, deadline - now)
                .map_err(|_| "VM queue poisoned")?
                .0;
        }
    }

    fn wait_for_large_update(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|_| "VM queue poisoned")?;
        while !state.closed
            && !state.failed
            && (state.large_shared_inflight
                || state
                    .records
                    .iter()
                    .any(|record| record.frame.shared() && record.charge >= LARGE_SHARED_BYTES))
        {
            state = self.changed.wait(state).map_err(|_| "VM queue poisoned")?;
        }
        if state.closed || state.failed {
            return Err("VM owner stopped".into());
        }
        Ok(())
    }
    /// True while the next update would wait for the VM: a large shared frame is
    /// still being applied, or the queue is at its record or byte bound. The world
    /// owner polls this so a busy VM does not also stall the character's physics.
    fn update_would_wait(&self) -> bool {
        let Ok(state) = self.state.lock() else {
            return false;
        };
        if state.closed || state.failed {
            return false;
        }
        if state.large_shared_inflight
            || state
                .records
                .iter()
                .any(|record| record.frame.shared() && record.charge >= LARGE_SHARED_BYTES)
        {
            return true;
        }
        let record_limit = if state.records.iter().any(|record| record.frame.shared()) {
            SHARED_QUEUE_RECORDS
        } else {
            QUEUE_RECORDS
        };
        !state.records.is_empty()
            && (state.records.len() >= record_limit || state.bytes >= QUEUE_BYTES - QUEUE_BYTES / 8)
    }
    /// Ends the owner's current wait (user input reached an AFK session).
    fn poke(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.poked = true;
            self.changed.notify_all();
        }
    }
    fn release_batch(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.large_shared_inflight = false;
            self.changed.notify_all();
        }
    }
    fn close(&self) {
        self.streams.close();
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            self.changed.notify_all();
        }
    }
    fn finish(&self, failed: bool) -> (usize, usize) {
        self.streams.close();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.failed = failed;
        let result = (state.peak_bytes, state.records.len());
        state.records = VecDeque::new();
        state.bytes = 0;
        self.changed.notify_all();
        result
    }
}
// Drain already queued receipts before another expensive Actor/frame step.
// Only four immutable views remain queued; this does not enlarge that backlog.
// The host separately bounds deferred notifications to 2048 rows / 4 MiB.
//
// A drain may take as long as the last frame did (at least 32 ms, at most
// 250 ms): when frames are slow (a heavy game, a busy machine) received data
// gets at least as much of the VM's time as the frames do, so the client keeps
// up with the server and its frame rate drops instead, as a real client's does.
// With a fixed 32 ms a frame of 150 ms or more let the received data fall
// behind for good: the receive thread waited on the VM, the server queued what
// it sent, and remote round trips grew by tens of seconds while the transport's
// own RTT stayed low (MM2 coin farms, 6 Dec 2026).
#[derive(Default)]
struct SharedDrainBudget {
    started: Option<Instant>,
    deferred: usize,
    /// How long the last frame took.
    frame_cost: Duration,
}
impl SharedDrainBudget {
    const MIN_DRAIN: Duration = Duration::from_millis(32);
    const MAX_DRAIN: Duration = Duration::from_millis(250);
    fn drain_time(&self) -> Duration {
        self.frame_cost.clamp(Self::MIN_DRAIN, Self::MAX_DRAIN)
    }
    /// How long a drain may wait for the world owner's next delta: a moment
    /// normally, the rest of the drain when the world owner is behind the
    /// server (`behind`). On a starved machine (an oversubscribed host, a
    /// heavy game) the world owner can take longer than 5 ms between deltas
    /// (its physics tick alone does), so every drain ended after the few
    /// records the mailbox holds, a frame of hundreds of ms ran after each, and
    /// received data fell further behind every frame: MM2 on a quarter of a
    /// core had remote calls answered 20-90 s late while the transport RTT
    /// read 10 ms. The drain still ends at its time budget, so frames keep
    /// their share.
    fn backlog_wait(&self, now: Instant, behind: bool) -> Duration {
        let spent = self.started.map_or(Duration::ZERO, |start| now.duration_since(start));
        let left = self.drain_time().saturating_sub(spent);
        if behind { left } else { left.min(Duration::from_millis(5)) }
    }
    fn permits(&self, now: Instant) -> bool {
        // 31 receipts per 32 ms, scaled with the time allowed.
        let records = 31 * (self.drain_time().as_millis() as usize / 32).max(1);
        self.deferred < records && self.started.is_none_or(|start| now.duration_since(start) < self.drain_time())
    }
    fn observe(&mut self, deferred: bool, now: Instant) {
        if deferred {
            self.started.get_or_insert(now);
            self.deferred += 1;
        } else {
            *self = Self { frame_cost: self.frame_cost, ..Self::default() };
        }
    }
    /// A frame ran from `started` until now.
    fn frame_ran(&mut self, started: Instant) {
        self.frame_cost = started.elapsed();
    }
}

/// When the next frame is due. Frames run once per frame interval (60 Hz, or the
/// FPS cap) whether or not received data arrives in between, and an idle wait ends
/// at the next frame instead of a full interval after the last request finished.
struct FramePacing {
    next: Instant,
    /// When the last frame ran.
    last: Instant,
}
impl FramePacing {
    /// A request this close to the deadline runs the frame instead of deferring it.
    const EARLY: Duration = Duration::from_millis(1);
    fn new() -> Self {
        let now = Instant::now();
        Self { next: now, last: now }
    }
    /// The next frame comes no later than one `interval` after the last one
    /// (an AFK session waking up returns to the normal frame cadence).
    fn pull_in(&mut self, interval: Duration) {
        self.next = self.next.min(self.last + interval);
    }
    fn due(&self, now: Instant, interval: Duration) -> bool {
        now + Self::EARLY.min(interval / 2) >= self.next
    }
    fn wait(&self, now: Instant, interval: Duration) -> Duration {
        self.next.saturating_duration_since(now).min(interval)
    }
    /// A frame ran at `now`.
    fn stepped(&mut self, now: Instant, interval: Duration) {
        self.last = now;
        if !self.due(now, interval) {
            // Ran early (data that could not wait): count the interval from here.
            self.next = now + interval;
        } else {
            self.next += interval;
            if self.next <= now {
                // More than a frame behind: restart rather than burst.
                self.next = now + interval;
            }
        }
    }
}

/// AFK (low-power) mode, a launch option: the worker's `--afk` (`--afk-fps N`), or
/// `ROVE_AFK=1`, 10 frames a second while idle unless `ROVE_AFK_FPS` gives 2 to 30
/// (`ROVE_AFK_FPS=0` keeps the rest of the AFK profile at the normal frame rate).
///
/// While nothing happens, the root VM runs frames at the AFK rate instead of 60 a
/// second, as a client on a slow device would; each frame still runs in full and
/// Heartbeat's step grows to match. Only the VM's frames change: the character's
/// physics frames, input frames, pings, property acknowledgements and received
/// data keep their own threads and cadence. It returns to the normal frame rate
/// at once, for at least `AfkPacing::HOLD`, when something happens: an
/// InvokeServer reply or an InvokeClient request arrives, or an event of a remote
/// this client answers (one whose events were followed by remote traffic in at
/// least a quarter of the frames that handled them), the character moves or its
/// movement intents change, the local player changes, a submitted script runs, or
/// the user acts (console, GUI or display input). Other server events and the
/// client's own remotes wait for the next frame, as on a slow device. A sleeping task (task.wait, task.delay) due
/// later than `TIMER_MIN` after the last frame gets a frame at its own time, so
/// timed loops (a remote every second) keep the timing they have at 60 FPS.
pub(crate) fn afk_frame_interval() -> Option<Duration> {
    static INTERVAL: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *INTERVAL.get_or_init(|| {
        if !matches!(std::env::var("ROVE_AFK").as_deref().map(str::trim), Ok("1" | "on" | "true")) {
            return None;
        }
        let fps = match std::env::var("ROVE_AFK_FPS").as_deref().map(str::trim) {
            Err(_) | Ok("") => 10.0,
            Ok("0" | "off" | "false") => return None,
            Ok(other) => other.parse::<f64>().ok().filter(|fps| (2.0..=30.0).contains(fps))?,
        };
        Some(Duration::from_secs_f64(1.0 / fps))
    })
}

struct AfkPacing {
    /// The idle frame interval; None when AFK mode is off.
    idle_interval: Option<Duration>,
    awake_until: Option<Instant>,
    /// The dashboard's activity count last seen.
    activity: u64,
    frames_idle: u64,
    frames_awake: u64,
    timer_frames: u64,
    /// Idle frames a received delta ran before the idle frame was due, by cause.
    early_frames: std::collections::BTreeMap<&'static str, u64>,
    /// Wake-ups from idle, by cause.
    wakes: std::collections::BTreeMap<&'static str, u64>,
    /// Every activity seen (also while already awake), by cause.
    activity_seen: std::collections::BTreeMap<&'static str, u64>,
    /// The last Humanoid:Move direction per Humanoid.
    last_moves: HashMap<String, Value>,
    /// Per remote: frames that handled its events, and how many of those sent
    /// remote traffic. A remote answered in at least a quarter of them is one
    /// this client answers: its events get a frame at the normal cadence.
    answers: HashMap<String, (u32, u32)>,
    /// Remotes whose events arrived since the last frame.
    pending_events: HashSet<String>,
}
impl AfkPacing {
    /// How long the normal frame rate holds after the last activity.
    const HOLD: Duration = Duration::from_secs(3);
    /// Timers due sooner than this after the last frame wait for the next idle
    /// frame (task.wait() and short waits), as on a slow client.
    const TIMER_MIN: Duration = Duration::from_millis(40);
    fn new(idle_interval: Option<Duration>) -> Self {
        Self {
            idle_interval,
            awake_until: None,
            activity: 0,
            frames_idle: 0,
            frames_awake: 0,
            timer_frames: 0,
            early_frames: Default::default(),
            wakes: Default::default(),
            activity_seen: Default::default(),
            last_moves: HashMap::new(),
            answers: HashMap::new(),
            pending_events: HashSet::new(),
        }
    }
    fn enabled(&self) -> bool {
        self.idle_interval.is_some()
    }
    fn idle(&self, now: Instant) -> bool {
        self.enabled() && self.awake_until.is_none_or(|until| now >= until)
    }
    /// The frame interval now: the idle one, or the normal one while awake.
    fn interval(&self, now: Instant, normal: Duration) -> Duration {
        match self.idle_interval {
            Some(idle) if self.idle(now) => idle.max(normal),
            _ => normal,
        }
    }
    /// Something happened: back to the normal frame rate from the last frame on.
    fn wake(&mut self, why: &'static str, now: Instant, pacing: &mut FramePacing, normal: Duration) {
        if !self.enabled() {
            return;
        }
        *self.activity_seen.entry(why).or_default() += 1;
        if self.idle(now) {
            *self.wakes.entry(why).or_default() += 1;
        }
        self.awake_until = Some(now + Self::HOLD);
        pacing.pull_in(normal);
    }
    /// A received delta: InvokeClient requests, and events of remotes this client
    /// answers, wake it; other server events wait for the next frame, as on a
    /// slow client.
    fn received(&mut self, delta: &Value, now: Instant, pacing: &mut FramePacing, normal: Duration) {
        if !self.enabled() {
            return;
        }
        let Some(actions) = delta["actions"].as_array() else { return };
        for action in actions.iter().filter(|a| a.get("kind").and_then(Value::as_str) == Some("event")) {
            let id = action["id"].as_str().unwrap_or("");
            if action["name"] == "RemoteOnInvokeClient" {
                self.wake("invoke_client", now, pacing, normal);
                continue;
            }
            // Every handled event keeps counting, so a remote stops waking
            // frames once its events mostly go unanswered.
            if self.pending_events.len() < 256 {
                self.pending_events.insert(id.to_owned());
            }
            if self.answered(id) {
                self.wake("answered_remote_event", now, pacing, normal);
            } else {
                *self.activity_seen.entry("remote_event_deferred").or_default() += 1;
            }
        }
    }
    fn answered(&self, id: &str) -> bool {
        self.answers.get(id).is_some_and(|&(handled, answered)| answered >= 2 && answered * 4 >= handled)
    }
    /// What a frame sent on. Remotes count as answers to the events that frame
    /// handled but do not wake it: games fire remotes every few seconds on their
    /// own (Brookhaven), and a reply the client waits for wakes it when it comes.
    /// A movement intent that differs from the last one of its kind for its
    /// instance wakes it (a Move direction, a Facing, a Jump ...).
    fn forwarded(&mut self, forwarded: &Forwarded, now: Instant, pacing: &mut FramePacing, normal: Duration) {
        if !self.enabled() {
            return;
        }
        for id in std::mem::take(&mut self.pending_events) {
            if self.answers.len() < 1024 || self.answers.contains_key(&id) {
                let entry = self.answers.entry(id).or_default();
                entry.0 = entry.0.saturating_add(1);
                entry.1 = entry.1.saturating_add(u32::from(forwarded.remotes > 0));
            }
        }
        if forwarded.remotes > 0 {
            *self.activity_seen.entry("remote_sent").or_default() += 1;
        }
        if forwarded.other_intents > 0 {
            self.wake("movement_intent", now, pacing, normal);
        }
        for (id, vector) in &forwarded.moves {
            if self.last_moves.get(id) != Some(vector) {
                if self.last_moves.len() < 64 || self.last_moves.contains_key(id) {
                    self.last_moves.insert(id.clone(), vector.clone());
                }
                self.wake("intent_changed", now, pacing, normal);
            }
        }
    }
    /// How long the owner may wait for data before the next frame.
    fn wait(&self, now: Instant, pacing: &FramePacing, normal: Duration, timer: Option<Instant>) -> Duration {
        let wait = pacing.wait(now, self.interval(now, normal));
        match timer.filter(|due| self.idle(now) && *due >= pacing.last + Self::TIMER_MIN) {
            // A millisecond past the due time, so the timer is due when the frame runs.
            Some(due) => wait.min(due.saturating_duration_since(now) + Duration::from_millis(1)),
            None => wait,
        }
    }
    fn timer(&self, now: Instant, pacing: &FramePacing, vm: &Runtime) -> Option<Instant> {
        if !self.idle(now) { return None; }
        vm.next_timer_wake(pacing.last + Self::TIMER_MIN)
    }
    /// Counts a frame that ran at `now`.
    fn stepped(&mut self, now: Instant, pacing: &FramePacing, timer: Option<Instant>) {
        if !self.enabled() {
            return;
        }
        if !self.idle(now) {
            self.frames_awake += 1;
        } else if timer.is_some_and(|due| due <= now && due >= pacing.last + Self::TIMER_MIN) {
            self.timer_frames += 1;
        } else {
            self.frames_idle += 1;
        }
    }
    fn report(&self) -> Value {
        json!({"enabled":self.enabled(),
            "idle_frame_interval_ms":self.idle_interval.map(|i| i.as_secs_f64() * 1000.0),
            "frames_idle":self.frames_idle,"frames_awake":self.frames_awake,
            "timer_frames":self.timer_frames,"early_frames":self.early_frames,
            "wakes":self.wakes,"activity_seen":self.activity_seen})
    }
}

/// Whether a received delta carries a server event for scripts (OnClientEvent,
/// OnClientInvoke and the like).
#[cfg_attr(not(test), allow(dead_code))]
fn delta_has_server_event(delta: &Value) -> bool {
    delta["actions"].as_array().is_some_and(|actions| {
        actions.iter().any(|action| action.get("kind").and_then(Value::as_str) == Some("event"))
    })
}

struct BatchCompletion<'a>(&'a Mailbox);
impl Drop for BatchCompletion<'_> {
    fn drop(&mut self) {
        self.0.release_batch();
    }
}

fn estimated_bytes(value: &Value) -> usize {
    // Conservative queue accounting, not process RSS. Iterative with an inline
    // cursor array so ordinary nested deltas neither recurse nor heap-allocate.
    #[derive(Clone)]
    enum Iter<'a> {
        Array(std::slice::Iter<'a, Value>),
        Object(serde_json::map::Iter<'a>),
    }
    const INLINE_DEPTH: usize = 16;

    let mut total = 128usize;
    let first = match value {
        Value::String(v) => return total.saturating_add(v.len()),
        Value::Array(v) if !v.is_empty() => Iter::Array(v.iter()),
        Value::Object(v) if !v.is_empty() => Iter::Object(v.iter()),
        _ => return total,
    };

    let mut inline: [Option<Iter<'_>>; INLINE_DEPTH] = [const { None }; INLINE_DEPTH];
    let mut overflow: Vec<Iter<'_>> = Vec::new();
    inline[0] = Some(first);
    let mut depth = 1usize;

    while depth > 0 {
        let child = if depth <= INLINE_DEPTH {
            let iter = inline[depth - 1].as_mut().unwrap();
            match iter {
                Iter::Array(values) => match values.next() {
                    Some(v) => {
                        total = total.saturating_add(128);
                        v
                    }
                    None => {
                        inline[depth - 1] = None;
                        depth -= 1;
                        continue;
                    }
                },
                Iter::Object(entries) => match entries.next() {
                    Some((k, v)) => {
                        total = total.saturating_add(k.len() + 192);
                        v
                    }
                    None => {
                        inline[depth - 1] = None;
                        depth -= 1;
                        continue;
                    }
                },
            }
        } else {
            let iter = overflow.last_mut().unwrap();
            match iter {
                Iter::Array(values) => match values.next() {
                    Some(v) => {
                        total = total.saturating_add(128);
                        v
                    }
                    None => {
                        overflow.pop();
                        depth -= 1;
                        continue;
                    }
                },
                Iter::Object(entries) => match entries.next() {
                    Some((k, v)) => {
                        total = total.saturating_add(k.len() + 192);
                        v
                    }
                    None => {
                        overflow.pop();
                        depth -= 1;
                        continue;
                    }
                },
            }
        };

        match child {
            Value::String(s) => {
                total = total.saturating_add(s.len());
            }
            Value::Array(arr) if !arr.is_empty() => {
                if depth < INLINE_DEPTH {
                    inline[depth] = Some(Iter::Array(arr.iter()));
                } else {
                    overflow.push(Iter::Array(arr.iter()));
                }
                depth += 1;
            }
            Value::Object(map) if !map.is_empty() => {
                if depth < INLINE_DEPTH {
                    inline[depth] = Some(Iter::Object(map.iter()));
                } else {
                    overflow.push(Iter::Object(map.iter()));
                }
                depth += 1;
            }
            _ => {}
        }
    }
    total
}
fn mergeable(left: &Frame, right: &Frame) -> bool {
    // A shared frame must retain its own final world revision; using the latest
    // view for an earlier create could expose values from future events.
    let (Frame::Delta(a), Frame::Delta(b)) = (left, right) else {
        return false;
    };
    // Keep session-binding and initial-world barriers at their own boundaries.
    !a.as_object()
        .is_some_and(|v| v.contains_key("local_player"))
        && !b
            .as_object()
            .is_some_and(|v| v.contains_key("local_player"))
        && same_load_barriers(a, b)
}
/// The initial-world and ReplicatedFirst load points each stay at their own
/// frame boundary (a merged frame keeps only the first frame's metadata).
fn same_load_barriers(a: &Value, b: &Value) -> bool {
    a.get("initial_replication_complete") == b.get("initial_replication_complete")
        && a.get("replicated_first_complete") == b.get("replicated_first_complete")
}
fn batchable(left: &Frame, right: &Frame) -> bool {
    if cfg!(feature = "rust-host") {
        if let (Frame::SharedDelta(a, _), Frame::SharedDelta(b, _)) = (left, right) {
            // Never combine identity/load barriers or a large packed receipt.
            return a.get("local_player").is_none()
                && b.get("local_player").is_none()
                && same_load_barriers(a, b);
        }
    }
    mergeable(left, right)
}
fn batchable_queued(left: &Queued, right: &Queued) -> bool {
    if (left.frame.shared() && left.charge >= LARGE_SHARED_BYTES)
        || (right.frame.shared() && right.charge >= LARGE_SHARED_BYTES)
    {
        return false;
    }
    batchable(&left.frame, &right.frame)
}
fn merge(frames: Vec<Frame>) -> Result<(Frame, usize), String> {
    let count = frames.len();
    let mut frames = frames.into_iter();
    let mut combined = frames.next().ok_or("empty VM batch")?;
    for frame in frames {
        if !mergeable(&combined, &frame) {
            return Err("VM batch crossed a metadata barrier".into());
        }
        let (Frame::Delta(ref mut a), Frame::Delta(mut b)) = (&mut combined, frame) else {
            return Err("VM batch contains initialization".into());
        };
        let previous = a["sequence"].as_u64().ok_or("missing VM sequence")?;
        let sequence = b["sequence"].as_u64().ok_or("missing VM sequence")?;
        if sequence < previous {
            return Err("VM update sequence moved backwards".into());
        }
        let incoming = b["actions"].as_array_mut().ok_or("missing VM actions")?;
        if incoming
            .first()
            .and_then(|v| v["sequence"].as_u64())
            .is_some_and(|v| v <= previous)
        {
            return Err("VM action sequence overlaps prior batch".into());
        }
        a["actions"]
            .as_array_mut()
            .ok_or("missing VM actions")?
            .append(incoming);
        a["sequence"] = json!(sequence);
    }
    Ok((combined, count))
}

fn compact_node_object(
    object: &mut serde_json::Map<String, Value>,
    shared: &crate::engine_world_projection::ProjectedNode,
) -> Result<(), String> {
    if object.get("class_name").and_then(Value::as_str) != Some(shared.class_name()) {
        return Err("shared VM node class differs from normalized record".into());
    }
    for key in ["properties", "origins", "property_revisions"] {
        object.remove(key);
    }
    // All other metadata, including attributes/tags/script state, stays in the
    // ordered header until those consumers also use their shared sections.
    object.insert("_rust_shared_node".into(), Value::Bool(true));
    Ok(())
}

fn compact_node(node: &mut Value, view: &SharedProjectedWorldView) -> Result<bool, String> {
    let object = node.as_object_mut().ok_or("VM node must be an object")?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .ok_or("VM node id missing")?;
    let Some(shared) = view.lookup_node(id) else {
        if object.contains_key("_rust_shared_node") {
            return Err("shared VM node is absent from the projected world".into());
        }
        // Synthetic DataModel/services retain their normal native storage.
        return Ok(false);
    };
    compact_node_object(object, &shared)?;
    Ok(true)
}

/// Marks a startup snapshot whose VM builds every received node from the
/// projected view; `compact_snapshot` empties `nodes` once it has verified
/// the service headers kept for runtime-delta binding.
const VIEW_NODES_MARKER: &str = "_rust_view_nodes";

/// Build the VM startup snapshot for a received world that the VM will also
/// read through a projected view of this same revision. Nodes are produced
/// one at a time instead of materializing the whole world as JSON, and the
/// 20000-node document cap does not apply.
///
/// With the Rust host, only the DataModel and service-root headers are kept
/// (`RuntimeDeltaNormalizer::bind_snapshot_services` reads them); the host
/// builds every node from the projected view, so startup holds no per-node
/// JSON and the 8 MiB startup-document limit no longer bounds world size.
/// Other hosts keep a compact header per node. Either way
/// `compact_snapshot` must still run against the projected view.
pub fn shared_startup_snapshot(
    schema: &rove_client_core::schema::Schema,
    world: &rove_client_core::world::WorldView,
    metadata: &RuntimeSnapshotMetadata<'_>,
) -> Result<Value, String> {
    let view_nodes = cfg!(feature = "rust-host");
    let mut snapshot = build_runtime_snapshot_from_view_selecting(
        schema,
        world,
        metadata,
        !cfg!(feature = "rust-host"),
        |node, service_root| {
            let object = node.as_object_mut().ok_or("VM node must be an object")?;
            let id = object
                .get("id")
                .and_then(Value::as_str)
                .ok_or("VM node id missing")?;
            if world.read_only_node(id).is_none() {
                return Ok(true);
            }
            if view_nodes
                && !service_root
                && object.get("class_name").and_then(Value::as_str) != Some("DataModel")
            {
                return Ok(false);
            }
            for key in ["properties", "origins", "property_revisions"] {
                object.remove(key);
            }
            object.insert("_rust_shared_node".into(), Value::Bool(true));
            Ok(true)
        },
    )?;
    if view_nodes {
        snapshot
            .as_object_mut()
            .ok_or("VM snapshot must be an object")?
            .insert(VIEW_NODES_MARKER.into(), Value::Bool(true));
    }
    Ok(snapshot)
}

/// Replace received property sections in an already normalized snapshot with
/// trusted headers for the exact matching immutable Rust world revision.
pub fn compact_snapshot(
    snapshot: &mut Value,
    view: &SharedProjectedWorldView,
) -> Result<usize, String> {
    if snapshot.get("sequence").and_then(Value::as_u64) != Some(view.sequence()) {
        return Err("VM snapshot and shared world revisions differ".into());
    }
    #[cfg(feature = "rust-host")]
    if let Some(metadata) = snapshot.as_object_mut() {
        // The shared projection already retains property types. These legacy
        // C++ catalogs have no Rust host consumer; keep event signatures,
        // which Rust interactions actually use, in the startup document.
        metadata.remove("class_property_types");
        metadata.remove("class_events");
    }
    let nodes = snapshot
        .get_mut("nodes")
        .and_then(Value::as_array_mut)
        .ok_or("VM snapshot nodes missing")?;
    let mut compacted = 0;
    for node in nodes.iter_mut() {
        compacted += usize::from(compact_node(node, view)?);
    }
    let view_nodes = snapshot
        .as_object_mut()
        .and_then(|object| object.remove(VIEW_NODES_MARKER))
        .is_some();
    if view_nodes {
        // Every received node, including the verified headers above, is
        // built by the host from the projected view.
        snapshot["nodes"] = Value::Array(Vec::new());
        return Ok(view.node_count());
    }
    Ok(compacted)
}

/// Compact creates only when their final record also represents the state at
/// that ordered action. Repeated mutations preserve their full JSON fallback.
pub fn compact_delta(delta: &mut Value, view: &SharedProjectedWorldView) -> Result<usize, String> {
    compact_delta_with_candidates(delta, view, &[])
}

/// Validate headers emitted without property copies by the shared normalizer.
/// A candidate that cannot bind its exact final create record is an error.
pub fn compact_delta_with_candidates(
    delta: &mut Value,
    view: &SharedProjectedWorldView,
    candidates: &[String],
) -> Result<usize, String> {
    if delta.get("sequence").and_then(Value::as_u64) != Some(view.sequence()) {
        return Err("VM delta and shared world revisions differ".into());
    }
    let mut pending = if candidates.is_empty() {
        HashSet::new()
    } else {
        let set: HashSet<&str> = candidates.iter().map(String::as_str).collect();
        if set.len() != candidates.len() {
            return Err("shared create candidates contain duplicate IDs".into());
        }
        set
    };
    let actions = delta
        .get_mut("actions")
        .and_then(Value::as_array_mut)
        .ok_or("VM delta actions missing")?;
    let single_mutation = {
        let actions_ref = actions.as_slice();
        let has_create = actions_ref
            .iter()
            .any(|action| action.get("kind").and_then(Value::as_str) == Some("create"));
        if !has_create {
            if !pending.is_empty() {
                return Err("shared create candidates have no matching action".into());
            }
            return Ok(0);
        }
        let mut mutations = HashMap::<&str, usize>::with_capacity(actions_ref.len());
        for action in actions_ref {
            if matches!(
                action.get("kind").and_then(Value::as_str),
                Some("create" | "set" | "remove")
            ) {
                if let Some(id) = action
                    .get("id")
                    .and_then(Value::as_str)
                    .or_else(|| action.get("node")?.get("id")?.as_str())
                {
                    *mutations.entry(id).or_default() += 1;
                }
            }
        }
        actions_ref
            .iter()
            .map(|action| {
                action.get("kind").and_then(Value::as_str) == Some("create")
                    && action
                        .get("node")
                        .and_then(|node| node.get("id"))
                        .and_then(Value::as_str)
                        .is_some_and(|id| mutations.get(id) == Some(&1))
            })
            .collect::<Vec<bool>>()
    };
    let mut compacted = 0;
    for (idx, action) in actions.iter_mut().enumerate() {
        if action.get("kind").and_then(Value::as_str) != Some("create") {
            continue;
        }
        let is_single = single_mutation[idx];
        let sequence = action.get("sequence").and_then(Value::as_u64);
        let node = action.get_mut("node").ok_or("VM create node missing")?;
        let object = node.as_object_mut().ok_or("VM node must be an object")?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or("VM create id missing")?;
        // A create followed by set/remove/recreate must expose its original
        // intermediate values during events. It receives a shared final handle
        // only once all ordered actions have finished in the native world.
        if pending.remove(id) {
            let shared = view
                .lookup_node(id)
                .ok_or("shared create candidate node is missing")?;
            if !is_single
                || sequence.is_none()
                || shared.raw().created_sequence() != sequence
                || object.get("class_name").and_then(Value::as_str) != Some(shared.class_name())
                || ["properties", "origins", "property_revisions"]
                    .iter()
                    .any(|key| object.contains_key(*key))
            {
                return Err("shared create candidate does not match its final record".into());
            }
            compact_node_object(object, &shared)?;
            compacted += 1;
            continue;
        }
        if !object.get("properties").is_some_and(Value::is_object) {
            return Err("create without property data is not a shared candidate".into());
        }
        if is_single {
            compacted += usize::from(compact_node(node, view)?);
        }
    }
    if !pending.is_empty() {
        return Err("shared create candidates have no matching action".into());
    }
    Ok(compacted)
}

/// Projection state stays with the live receive owner. Compact ordered deltas
/// and immutable per-frame views cross into the VM thread; native nodes retain
/// only individual Rust records, never the complete historical world view.
#[derive(Default)]
struct RemoteServerState {
    calls: Vec<Value>,
    results: Vec<Value>,
    active: HashSet<u64>,
}

const MAX_REMOTE_PHYSICS_POSES: usize = 256;

/// Coalesced server-authoritative pose from an `ID_PHYSICS` (`133`/`231`) packet
/// for a remote player's character root or server-simulated unanchored part.
#[derive(Clone, Debug, PartialEq)]
pub struct RemotePhysicsPoseUpdate {
    pub id: String,
    pub position: [f64; 3],
    pub rotation: [f64; 9],
    pub linear_velocity: [f64; 3],
    pub angular_velocity: [f64; 3],
    pub reference_id: Option<String>,
}

/// Preserve the next causal update while coalescing newer predictions. A
/// single latest-value slot can starve forever when the receive owner stays
/// one world revision ahead of the VM. Two slots bound memory without moving
/// the revision barrier of the update the consumer is trying to reach.
#[derive(Default)]
struct PhysicsFeedbackQueue {
    next: Option<(u64, Value)>,
    latest: Option<(u64, Value)>,
    submitted: u64,
    coalesced: u64,
    deferred: u64,
    stale_character: u64,
    move_to_events: VecDeque<(u64, String, Value)>,
    move_to_cursor: u64,
    remote_poses: std::collections::BTreeMap<String, RemotePhysicsPoseUpdate>,
    remote_poses_submitted: u64,
    remote_poses_coalesced: u64,
}
impl PhysicsFeedbackQueue {
    fn push(&mut self, sequence: u64, mut feedback: Value) -> Result<(), String> {
        if let Some(result) = feedback.get("move_to_result") {
            let command = result["sequence"]
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or("Invalid physics MoveTo result sequence")?;
            if !result["reached"].is_boolean() {
                return Err("Invalid physics MoveTo result".into());
            }
            let humanoid = feedback["humanoid_id"]
                .as_str()
                .filter(|id| id.len() <= 1024)
                .ok_or("Invalid physics MoveTo Humanoid")?;
            if command > self.move_to_cursor {
                if self.move_to_events.len() >= 256 {
                    return Err("Physics completion event queue limit exceeded".into());
                }
                self.move_to_events
                    .push_back((sequence, humanoid.into(), result.clone()));
                self.move_to_cursor = command;
            }
            feedback.as_object_mut().unwrap().remove("move_to_result");
        }
        self.submitted += 1;
        if self.next.is_none() {
            self.next = Some((sequence, feedback));
        } else if self
            .next
            .as_ref()
            .is_some_and(|(minimum, _)| *minimum == sequence)
            && self.latest.is_none()
        {
            self.next = Some((sequence, feedback));
            self.coalesced += 1;
        } else {
            self.coalesced += u64::from(self.latest.is_some());
            self.latest = Some((sequence, feedback));
        }
        Ok(())
    }
    fn take_ready(&mut self, sequence: u64) -> Option<Value> {
        let item = if self
            .latest
            .as_ref()
            .is_some_and(|(minimum, _)| *minimum <= sequence)
        {
            // Both updates are visible; only the newest full pose is needed.
            self.coalesced += u64::from(self.next.take().is_some());
            self.latest.take()
        } else if self
            .next
            .as_ref()
            .is_some_and(|(minimum, _)| *minimum <= sequence)
        {
            let item = self.next.take();
            self.next = self.latest.take();
            item
        } else {
            self.deferred += u64::from(self.next.is_some());
            None
        };
        let (revision, mut feedback) = item?;
        let mut events = Vec::new();
        while self
            .move_to_events
            .front()
            .is_some_and(|(minimum, _, _)| *minimum <= revision)
        {
            let (_, humanoid, result) = self.move_to_events.pop_front().unwrap();
            // A replaced character must not receive its predecessor's event.
            if feedback["humanoid_id"].as_str() == Some(humanoid.as_str()) {
                events.push(result);
            }
        }
        if self.move_to_events.is_empty() && self.move_to_events.capacity() > 8 {
            self.move_to_events.shrink_to(0);
        }
        if !events.is_empty() {
            feedback["move_to_finished"] = Value::Array(events);
        }
        Some(feedback)
    }
    fn push_remote_poses(&mut self, poses: Vec<RemotePhysicsPoseUpdate>) {
        for pose in poses {
            if pose.id.is_empty()
                || pose.id.len() > 256
                || !pose
                    .position
                    .iter()
                    .all(|v| v.is_finite() && v.abs() <= 1.0e9)
                || !pose.rotation.iter().all(|v| v.is_finite())
                || !pose
                    .linear_velocity
                    .iter()
                    .all(|v| v.is_finite() && v.abs() <= 1.0e9)
                || !pose
                    .angular_velocity
                    .iter()
                    .all(|v| v.is_finite() && v.abs() <= 1.0e9)
            {
                continue;
            }
            self.remote_poses_submitted += 1;
            if let Some(existing) = self.remote_poses.get_mut(&pose.id) {
                *existing = pose;
                self.remote_poses_coalesced += 1;
            } else if self.remote_poses.len() < MAX_REMOTE_PHYSICS_POSES {
                self.remote_poses.insert(pose.id.clone(), pose);
            } else {
                self.remote_poses_coalesced += 1;
            }
        }
    }
    fn take_remote_poses(&mut self) -> Vec<RemotePhysicsPoseUpdate> {
        std::mem::take(&mut self.remote_poses)
            .into_values()
            .collect()
    }
}

/// One session's latest measured round trip (the transport's RTT, or a
/// validated time-sync echo) and network data rates. NaN
/// means no measurement; cloning shares the current session, while a fresh
/// default starts unknown.
#[derive(Clone)]
pub(crate) struct SessionRtt(Arc<[AtomicU64; 5]>);
impl Default for SessionRtt {
    fn default() -> Self {
        Self(Arc::new(std::array::from_fn(|_| AtomicU64::new(f64::NAN.to_bits()))))
    }
}
impl SessionRtt {
    pub(crate) fn observe(&self, millis: f64) {
        if millis.is_finite() && millis >= 0.0 {
            self.0[0].store(millis.to_bits(), Ordering::Relaxed);
        }
    }
    /// Stats.DataReceiveKbps / DataSendKbps: the session's smoothed data rates
    /// in kilobytes per second (see `DataRateMeter`).
    pub(crate) fn observe_data_rates(&self, receive_kbps: f64, send_kbps: f64) {
        for (slot, value) in [(1, receive_kbps), (2, send_kbps)] {
            if value.is_finite() && value >= 0.0 {
                self.0[slot].store(value.to_bits(), Ordering::Relaxed);
            }
        }
    }
    pub(crate) fn observe_physics_rates(&self, receive: f64, send: f64) {
        if receive.is_finite() && send.is_finite() && receive >= 0. && send >= 0. {
            self.0[3].store(receive.to_bits(), Ordering::Relaxed);
            self.0[4].store(send.to_bits(), Ordering::Relaxed);
        }
    }
    fn statistics(&self) -> Option<Value> {
        let read = |slot: usize| {
            Some(f64::from_bits(self.0[slot].load(Ordering::Relaxed)))
                .filter(|value| value.is_finite())
        };
        let mut stats = serde_json::Map::new();
        if let Some(millis) = read(0) {
            stats.insert("network_rtt_ms".into(), json!(millis));
            stats.insert("source".into(), json!("session_transport_rtt"));
        }
        if let (Some(receive), Some(send)) = (read(1), read(2)) {
            stats.insert("data_receive_kbps".into(), json!(receive));
            stats.insert("data_send_kbps".into(), json!(send));
        }
        if let (Some(receive), Some(send)) = (read(3), read(4)) {
            stats.insert("physics_receive_kbps".into(), json!(receive));
            stats.insert("physics_send_kbps".into(), json!(send));
        }
        (!stats.is_empty()).then_some(Value::Object(stats))
    }
}

/// Turns a connection's running byte totals into Roblox-style data rates:
/// kilobytes per second over each one-second window, eased toward the newest
/// window so the value moves like the Stats readout rather than jumping.
#[derive(Debug, Default)]
pub(crate) struct DataRateMeter {
    last: Option<(Instant, u64, u64)>,
    rates: Option<(f64, f64)>,
}
impl DataRateMeter {
    const WINDOW: Duration = Duration::from_secs(1);
    const EASE: f64 = 0.5;

    /// Feed the running received/sent byte totals; returns the new rates
    /// (receive, send) once a window has closed.
    pub(crate) fn sample(&mut self, now: Instant, received: u64, sent: u64) -> Option<(f64, f64)> {
        let Some((at, last_received, last_sent)) = self.last else {
            self.last = Some((now, received, sent));
            return None;
        };
        let elapsed = now.saturating_duration_since(at);
        if elapsed < Self::WINDOW {
            return None;
        }
        let seconds = elapsed.as_secs_f64();
        let receive = received.saturating_sub(last_received) as f64 / 1000.0 / seconds;
        let send = sent.saturating_sub(last_sent) as f64 / 1000.0 / seconds;
        self.last = Some((now, received, sent));
        let rates = match self.rates {
            Some((old_receive, old_send)) => (
                old_receive + (receive - old_receive) * Self::EASE,
                old_send + (send - old_send) * Self::EASE,
            ),
            None => (receive, send),
        };
        self.rates = Some(rates);
        Some(rates)
    }
}

/// `WIDTHxHEIGHT`: the window a live session lays out in (`rove join --display`).
pub(crate) const DISPLAY_ENV: &str = "ROVE_DISPLAY";

/// A desktop window of that size: Roblox's 58 px topbar on top, no device insets.
fn display_from_env() -> Option<Value> {
    let value = std::env::var(DISPLAY_ENV).ok()?;
    let (width, height) = value.split_once('x')?;
    let size = [width.parse::<u32>().ok()?, height.parse::<u32>().ok()?];
    Some(json!({"size": size, "device_insets": [0, 0, 0, 0], "core_insets": [0, 58, 0, 0]}))
}

pub struct LiveRuntime {
    stage_timings: std::collections::BTreeMap<&'static str, crate::stage_timing::StageTiming>,
    /// A window size for the session (`rove join --display`), handed to the
    /// world with the first receipt.
    display: Option<Value>,
    mailbox: Arc<Mailbox>,
    owner: Option<JoinHandle<Value>>,
    normalizer: Option<RuntimeDeltaNormalizer>,
    projection: Option<Arc<ProjectionContext>>,
    class_parents: Value,
    job_id: String,
    initialized: bool,
    load_dashboard: Option<crate::dashboard::DashboardControl>,
    load_stage: &'static str,
    local_player: Option<String>,
    initial_ready: bool,
    submitted: u64,
    last_submitted_sequence: u64,
    no_op_receipts: u64,
    compacted_nodes: u64,
    remote_client_replies: Arc<Mutex<Vec<Value>>>,
    remote_server_events: Arc<Mutex<Vec<Value>>>,
    movement_intents: Arc<Mutex<Vec<Value>>>,
    input_actions: Arc<Mutex<Option<Value>>>,
    physics_feedback: Arc<Mutex<PhysicsFeedbackQueue>>,
    remote_server: Arc<Mutex<RemoteServerState>>,
    integrity: Arc<Mutex<Option<SessionIntegrityObserver>>>,
    session_rtt: SessionRtt,
    pub(crate) teleport_failures: tokio::sync::mpsc::Sender<crate::session_control::TeleportFailure>,
    last_session_stats: Option<Value>,
    private_server: Option<Value>,
    pub(crate) session_place: Option<Value>,
    roblox_locale: Option<String>,
    session_player: Option<SessionPlayer>,
}
impl LiveRuntime {
    pub(crate) fn stream_requests(&self) -> &crate::stream_prefetch::Prefetch {
        &self.mailbox.streams
    }

    /// Backpressure before decoding the next packet prevents two large JSON
    /// transactions from overlapping across the world and VM owner threads.
    pub(crate) fn wait_for_update_capacity(&self) -> Result<(), String> {
        self.mailbox.wait_for_large_update()
    }

    /// The world owner holds a received message it has not turned into an
    /// update yet (or no longer does); see `Mailbox::producer_backlog`.
    pub(crate) fn note_receive_backlog(&self, backlog: bool) {
        self.mailbox.note_producer_backlog(backlog);
    }

    /// How long ago (ms) the message the world owner holds was received.
    pub(crate) fn note_receive_age(&self, age_ms: u64) {
        self.mailbox.note_producer_age(age_ms);
    }

    /// Whether the next update would block on the VM; see `Mailbox::update_would_wait`.
    pub(crate) fn update_would_wait(&self) -> bool {
        self.mailbox.update_would_wait()
    }

    // A normal VM shutdown only starts when finish/drop takes ownership.
    pub(crate) fn owner_stopped(&self) -> bool {
        self.owner.as_ref().is_some_and(JoinHandle::is_finished)
    }

    #[cfg(test)]
    pub(crate) fn submit_invalid_delta(&self) {
        self.mailbox.push(Frame::Delta(json!({}))).unwrap();
    }

    pub fn new(config: RuntimeConfig, job_id: String) -> Result<Self, String> {
        Self::with_optional_integrity(config, job_id, None)
    }
    pub fn new_with_integrity(
        config: RuntimeConfig,
        job_id: String,
        observer: SessionIntegrityObserver,
    ) -> Result<Self, String> {
        Self::with_optional_integrity(config, job_id, Some(observer))
    }
    fn with_optional_integrity(
        config: RuntimeConfig,
        job_id: String,
        observer: Option<SessionIntegrityObserver>,
    ) -> Result<Self, String> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let class_parents = crate::runtime_sources::load_class_parents(root)
            .map_err(|_| "pinned class metadata unavailable")?;
        let mailbox = Arc::new(Mailbox::default());
        let queue = mailbox.clone();
        if afk_frame_interval().is_some() {
            // An AFK session sleeps past frames while idle: user input ends the wait.
            if let Some(dashboard) = &config.dashboard {
                let weak = Arc::downgrade(&mailbox);
                dashboard.set_waker(Box::new(move || {
                    if let Some(mailbox) = weak.upgrade() {
                        mailbox.poke();
                    }
                }));
            }
        }
        let integrity = Arc::new(Mutex::new(observer));
        let integrity_for_vm = integrity.clone();
        let remote_client_replies = Arc::new(Mutex::new(Vec::new()));
        let replies_for_vm = remote_client_replies.clone();
        let remote_server_events = Arc::new(Mutex::new(Vec::new()));
        let events_for_vm = remote_server_events.clone();
        let movement_intents = Arc::new(Mutex::new(Vec::new()));
        let movement_for_vm = movement_intents.clone();
        let input_actions = Arc::new(Mutex::new(None));
        let input_actions_for_vm = input_actions.clone();
        let physics_feedback = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));
        let physics_for_vm = physics_feedback.clone();
        let remote_server = Arc::new(Mutex::new(RemoteServerState::default()));
        let server_for_vm = remote_server.clone();
        let load_dashboard = config.dashboard.clone();
        let (teleport_failures, teleport_rx) = tokio::sync::mpsc::channel(8);
        if let Some(control) = &load_dashboard {
            control.update(json!({"load_stage":"globals"}));
        }
        let owner = thread::Builder::new()
            .name("rove-live-vm".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    vm_loop(
                        &queue,
                        config,
                        &integrity_for_vm,
                        &replies_for_vm,
                        &events_for_vm,
                        &movement_for_vm,
                        &input_actions_for_vm,
                        &physics_for_vm,
                        &server_for_vm,
                        teleport_rx,
                    )
                }))
                .unwrap_or_else(|_| json!({"ok":false,"error":"VM owner panicked"}));
                let failed = result["ok"] != true;
                let (peak, pending) = queue.finish(failed);
                let mut result = result;
                result["queue_peak_accounted_bytes"] = json!(peak);
                result["unapplied_queue_records"] = json!(pending);
                result
            })
            .map_err(|_| "VM owner thread unavailable")?;
        Ok(Self {
            stage_timings: Default::default(),
            display: display_from_env(),
            mailbox,
            owner: Some(owner),
            normalizer: None,
            projection: None,
            class_parents,
            job_id,
            initialized: false,
            load_dashboard,
            load_stage: "globals",
            local_player: None,
            initial_ready: false,
            submitted: 0,
            last_submitted_sequence: 0,
            no_op_receipts: 0,
            compacted_nodes: 0,
            remote_client_replies,
            remote_server_events,
            movement_intents,
            input_actions,
            physics_feedback,
            remote_server,
            integrity,
            session_rtt: SessionRtt::default(),
            teleport_failures,
            last_session_stats: None,
            private_server: None,
            session_place: None,
            roblox_locale: None,
            session_player: None,
        })
    }
    pub(crate) fn session_rtt(&self) -> SessionRtt { self.session_rtt.clone() }
    pub(crate) fn set_roblox_locale(&mut self, locale: Option<&str>) {
        self.roblox_locale = locale.and_then(session_locale);
    }

    pub(crate) fn set_session_player(&mut self, user: u64, fields: &Value) {
        self.session_player = SessionPlayer::from_fields(user, fields);
    }
    /// The join's private server id and owner, which a Roblox client shows as
    /// game.PrivateServerId / PrivateServerOwnerId. Set before the first world.
    pub(crate) fn set_private_server(&mut self, id: &str, owner_id: u64) {
        if !id.is_empty() {
            self.private_server = Some(json!({"id":id,"owner_id":owner_id}));
        }
    }
    pub fn set_integrity(&mut self, observer: SessionIntegrityObserver) {
        if let Ok(mut slot) = self.integrity.lock() {
            *slot = Some(observer);
        }
    }
    pub fn take_remote_client_replies(&mut self) -> Vec<Value> {
        self.remote_client_replies
            .lock()
            .map(|mut replies| std::mem::take(&mut *replies))
            .unwrap_or_default()
    }
    pub fn take_remote_server_events(&mut self) -> Vec<Value> {
        self.remote_server_events
            .lock()
            .map(|mut events| std::mem::take(&mut *events))
            .unwrap_or_default()
    }
    /// Coalesce predicted state separately from received world deltas. The VM
    /// consumes it only after applying the corresponding received received revision.
    pub fn queue_physics_feedback(&mut self, sequence: u64, feedback: Value) -> Result<(), String> {
        let mut pending = self
            .physics_feedback
            .lock()
            .map_err(|_| "Physics feedback queue poisoned")?;
        // Transport-only receipts advance the raw world sequence without a
        // VM delta. Waiting for that skipped sequence would strand feedback.
        pending.push(sequence.min(self.last_submitted_sequence), feedback)
    }

    /// Coalesce server-replicated `ID_PHYSICS` (`133`/`231`) poses for remote
    /// players and unanchored parts so the Luau VM observes live world motion
    /// without overwriting script-authored local teleports.
    pub fn queue_remote_physics_poses(
        &mut self,
        poses: Vec<RemotePhysicsPoseUpdate>,
    ) -> Result<(), String> {
        if poses.is_empty() {
            return Ok(());
        }
        let mut pending = self
            .physics_feedback
            .lock()
            .map_err(|_| "Physics feedback queue poisoned")?;
        pending.push_remote_poses(poses);
        Ok(())
    }

    /// The VM's newest replicated InputAction states (server-authority places).
    pub fn latest_input_actions(&self) -> Option<Value> {
        self.input_actions
            .lock()
            .ok()
            .and_then(|state| state.clone())
    }
    pub fn take_movement_intents(&mut self) -> Result<Vec<Value>, String> {
        self.movement_intents
            .lock()
            .map(|mut intents| crate::movement_queue::take_batch(&mut intents))
            .map_err(|_| "Movement intent queue poisoned".into())
    }
    pub fn take_remote_server_calls(&mut self) -> Result<Vec<Value>, String> {
        self.remote_server
            .lock()
            .map(|mut state| std::mem::take(&mut state.calls))
            .map_err(|_| "Remote server state poisoned".into())
    }
    pub fn queue_remote_server_results(&mut self, results: Vec<Value>) -> Result<(), String> {
        let mut state = self
            .remote_server
            .lock()
            .map_err(|_| "Remote server state poisoned")?;
        if state.results.len() + results.len() > 512 {
            return Err("RemoteFunction result queue limit exceeded".into());
        }
        state.results.extend(results);
        Ok(())
    }
    pub(crate) fn loading_control(&self) -> Option<crate::dashboard::DashboardControl> {
        self.load_dashboard.clone()
    }
    pub fn active_remote_server_requests(&mut self) -> Result<HashSet<u64>, String> {
        self.remote_server
            .lock()
            .map(|state| state.active.clone())
            .map_err(|_| "Remote server state poisoned".into())
    }
    pub fn class_parents(&self) -> &Value {
        &self.class_parents
    }
    pub fn observe(
        &mut self,
        core: &SessionCore,
        previous: Option<WorldView>,
        record: &SessionRecord,
        ready: bool,
        local_player: Option<String>,
    ) -> Result<(), String> {
        // The tag can arrive on an otherwise empty receipt before the
        // local player exists. Publish that transition before no-op filtering.
        let stage = if !ready { "world" } else if local_player.is_none() { "local_player" } else { "runtime" };
        if self.load_stage != stage {
            self.load_stage = stage;
            if let Some(control) = &self.load_dashboard {
                control.update(json!({"load_stage":stage}));
            }
        }
        let ready = ready && local_player.is_some();
        let session_stats = self.session_rtt.statistics();
        if !self.initialized {
            if record.packet_kind != 129 {
                return Err("first VM world record must be globals".into());
            }
            drop(previous);
            let world = core.world_view().ok_or("initial world unavailable")?;
            let schema = core.schema().ok_or("initial schema unavailable")?;
            let mut snapshot = shared_startup_snapshot(
                schema,
                &world,
                &RuntimeSnapshotMetadata {
                    job_id: Some(&self.job_id),
                    class_parents: Some(&self.class_parents),
                    local_player: local_player.as_deref(),
                    initial_replication_complete: Some(ready),
                    session_stats: session_stats.as_ref(),
                    ..Default::default()
                },
            )?;
            drop(world);
            let mut normalizer = RuntimeDeltaNormalizer::new(schema)?;
            normalizer.bind_snapshot_services(&snapshot)?;
            let projection = ProjectionContext::from_normalizer(&normalizer);
            let view = SharedWorldView::projected(
                core.world_view()
                    .ok_or("initial shared world unavailable")?,
                projection.clone(),
            );
            // Headless sessions have no device probe. Publish the desktop
            // keyboard/mouse capability snapshot so PlayerMouse and input APIs
            // report real device support instead of collapsing to disabled.
            snapshot.as_object_mut().unwrap().insert(
                "input_capabilities".into(),
                json!({"KeyboardEnabled":true,"MouseEnabled":true,"TouchEnabled":false,
                       "GamepadEnabled":false,"AccelerometerEnabled":false,
                       "GyroscopeEnabled":false,"VREnabled":false}),
            );
            if let Some(locale) = self.roblox_locale.take() {
                install_session_locale(&mut snapshot, locale);
            }
            if let Some(player) = self.session_player.take() {
                player.install(&mut snapshot);
            }
            if let Some(place) = self.session_place.take() {
                snapshot["session_place"] = place;
            }
            if let Some(private_server) = &self.private_server {
                snapshot
                    .as_object_mut()
                    .unwrap()
                    .insert("private_server".into(), private_server.clone());
            }
            self.compacted_nodes += compact_snapshot(&mut snapshot, &view)? as u64;
            let sequence = snapshot["sequence"]
                .as_u64()
                .ok_or("VM initialization sequence missing")?;
            self.mailbox.push(Frame::SharedInit(snapshot, view))?;
            self.last_submitted_sequence = sequence;
            self.projection = Some(projection);
            self.normalizer = Some(normalizer);
            self.initialized = true;
        } else {
            let post_view = core
                .world_view()
                .ok_or("updated shared world unavailable")?;
            let stage = Instant::now();
            let normalized = self
                .normalizer
                .as_mut()
                .ok_or("VM normalizer missing")?
                .normalize_for_shared_view_worker(
                    previous.as_ref().ok_or("previous world view unavailable")?,
                    &post_view,
                    record,
                    ready,
                )?;
            self.stage_timings
                .entry("normalize")
                .or_default()
                .observe(stage);
            // The delta and post-view own everything the VM needs. Release
            // the old root before compaction or a bounded mailbox wait.
            drop(previous);
            let mut delta = normalized.worker_delta;
            let stats_changed = session_stats != self.last_session_stats;
            if stats_changed {
                if let Some(stats) = &session_stats {
                    delta["session_stats"] = stats.clone();
                }
            }
            if self.local_player != local_player {
                delta["local_player"] = json!(local_player);
            }
            if let Some(display) = self.display.take() {
                delta["display"] = display;
            }
            if ready == self.initial_ready {
                delta
                    .as_object_mut()
                    .unwrap()
                    .remove("initial_replication_complete");
            }
            if delta["actions"].as_array().is_some_and(Vec::is_empty)
                && ready == self.initial_ready
                && delta.get("replicated_first_complete").is_none()
                && delta.get("display").is_none()
                && self.local_player == local_player
                && !stats_changed
            {
                self.no_op_receipts += 1;
                return Ok(());
            }
            let view = SharedWorldView::projected(
                post_view,
                self.projection
                    .as_ref()
                    .ok_or("VM projection missing")?
                    .clone(),
            );
            self.compacted_nodes +=
                compact_delta_with_candidates(&mut delta, &view, &normalized.compact_create_ids)?
                    as u64;
            let sequence = delta["sequence"]
                .as_u64()
                .ok_or("VM delta sequence missing")?;
            let stage = Instant::now();
            self.mailbox.push(Frame::SharedDelta(delta, view))?;
            self.stage_timings
                .entry("mailbox_push")
                .or_default()
                .observe(stage);
            self.last_submitted_sequence = sequence;
        }
        self.local_player = local_player;
        self.last_session_stats = session_stats;
        self.initial_ready = ready;
        self.submitted += 1;
        Ok(())
    }
    pub fn finish(mut self) -> Value {
        self.mailbox.close();
        let mut report = self
            .owner
            .take()
            .unwrap()
            .join()
            .unwrap_or_else(|_| json!({"ok":false,"error":"VM owner join failed"}));
        report["updates_submitted"] = json!(self.submitted);
        report["delivery_stage_timings"] = json!(self.stage_timings);
        report["no_op_receipts"] = json!(self.no_op_receipts);
        report["compacted_received_nodes"] = json!(self.compacted_nodes);
        report
    }
}
impl Drop for LiveRuntime {
    fn drop(&mut self) {
        self.mailbox.close();
        if let Some(owner) = self.owner.take() {
            let _ = owner.join();
        }
    }
}

fn observe_integrity_response(
    slot: &Arc<Mutex<Option<SessionIntegrityObserver>>>,
    response: &Value,
) {
    let Ok(guard) = slot.lock() else { return };
    let Some(observer) = guard.as_ref() else {
        return;
    };
    observer.observe_vm_response("root", response);
    if let Some(actors) = response.get("actor_runtime").and_then(Value::as_array) {
        for actor in actors {
            let Some(id) = actor.get("actor_id").and_then(Value::as_str) else {
                continue;
            };
            if actor.get("vm_instantiated").and_then(Value::as_bool) == Some(true) {
                // Actor IDs can be reused after a VM is destroyed. The native
                // generation belongs to that actual World, not to a reply count.
                let Some(generation) = actor
                    .get("runtime_instance_generation")
                    .and_then(Value::as_u64)
                else {
                    observer.observe_vm_response("actor_missing_generation", &Value::Null);
                    continue;
                };
                observer.observe_vm_response(&format!("actor:{id}:{generation}"), actor);
            }
        }
    }
}

fn forward_remote_values(
    vm: &mut Runtime,
    shared: &Arc<Mutex<Vec<Value>>>,
    kind: &str,
    take: fn(&mut Runtime) -> Vec<Value>,
) -> Result<usize, String> {
    let mut pending = shared
        .lock()
        .map_err(|_| format!("Remote {kind} queue poisoned"))?;
    let values = take(vm);
    if pending.len() + values.len() > 512 {
        return Err(format!("Remote {kind} queue limit exceeded"));
    }
    let count = values.len();
    pending.extend(values);
    Ok(count)
}

fn forward_remote_client_replies(
    vm: &mut Runtime,
    remote_client_replies: &Arc<Mutex<Vec<Value>>>,
) -> Result<usize, String> {
    forward_remote_values(
        vm,
        remote_client_replies,
        "client reply",
        Runtime::take_remote_client_replies,
    )
}

fn forward_remote_server_events(
    vm: &mut Runtime,
    remote_server_events: &Arc<Mutex<Vec<Value>>>,
) -> Result<usize, String> {
    forward_remote_values(
        vm,
        remote_server_events,
        "server event",
        Runtime::take_remote_server_events,
    )
}

fn forward_movement_intents(
    vm: &mut Runtime,
    movement_intents: &Arc<Mutex<Vec<Value>>>,
) -> Result<(Vec<(String, Value)>, usize), String> {
    let mut pending = movement_intents
        .lock()
        .map_err(|_| "Movement intent queue poisoned")?;
    // Leave overflow on the VM owner until the physics thread makes room.
    // Draining first and then checking capacity would lose accepted commands.
    let available = crate::movement_queue::PENDING_LIMIT.saturating_sub(pending.len());
    let taken = vm.take_movement_intents_up_to(available);
    let mut summary = (Vec::new(), 0usize);
    for intent in &taken {
        match (intent["kind"].as_str(), intent["instance_id"].as_str()) {
            (Some("Move"), Some(id)) => summary.0.push((format!("Move:{id}"), intent["vector"].clone())),
            (Some(kind), Some(id)) => {
                // The intent's content without its queue bookkeeping.
                let mut content = intent.clone();
                if let Some(fields) = content.as_object_mut() {
                    fields.remove("sequence");
                    fields.remove("mutation_cursor");
                }
                summary.0.push((format!("{kind}:{id}"), content));
            }
            _ => summary.1 += 1,
        }
    }
    pending.extend(taken);
    Ok(summary)
}

fn forward_remote_server_calls(
    vm: &mut Runtime,
    remote_server: &Arc<Mutex<RemoteServerState>>,
) -> Result<usize, String> {
    let calls = vm.take_remote_server_calls();
    let active = vm.active_remote_server_requests().into_iter().collect();
    let mut state = remote_server
        .lock()
        .map_err(|_| "Remote server state poisoned")?;
    if state.calls.len() + calls.len() > 512 {
        return Err("RemoteFunction call queue limit exceeded".into());
    }
    state.active = active;
    let count = calls.len();
    state.calls.extend(calls);
    Ok(count)
}

/// What one reply sent on: remote traffic for the server and movement intents.
#[derive(Default)]
struct Forwarded {
    remotes: usize,
    /// Movement intents by kind and instance, with what they ask for: a Move's
    /// direction, the whole intent for other kinds. Control and camera scripts
    /// send the same Move and Facing every frame.
    moves: Vec<(String, Value)>,
    /// Intents for no instance.
    other_intents: usize,
}

fn forward_remote_io(
    vm: &mut Runtime,
    remote_client_replies: &Arc<Mutex<Vec<Value>>>,
    remote_server_events: &Arc<Mutex<Vec<Value>>>,
    movement_intents: &Arc<Mutex<Vec<Value>>>,
    input_actions: &Arc<Mutex<Option<Value>>>,
    remote_server: &Arc<Mutex<RemoteServerState>>,
) -> Result<Forwarded, String> {
    let mut remotes = forward_remote_client_replies(vm, remote_client_replies)?;
    remotes += forward_remote_server_events(vm, remote_server_events)?;
    let (moves, other_intents) = forward_movement_intents(vm, movement_intents)?;
    if let Some(actions) = vm.take_input_actions() {
        *input_actions
            .lock()
            .map_err(|_| "Input action state poisoned")? = Some(actions);
    }
    remotes += forward_remote_server_calls(vm, remote_server)?;
    Ok(Forwarded { remotes, moves, other_intents })
}

fn deliver_remote_server_results(
    vm: &mut Runtime,
    remote_server: &Arc<Mutex<RemoteServerState>>,
    timeout_ms: u32,
) -> Result<Option<Value>, String> {
    let results = {
        let mut state = remote_server
            .lock()
            .map_err(|_| "Remote server state poisoned")?;
        std::mem::take(&mut state.results)
    };
    if results.is_empty() {
        return Ok(None);
    }
    vm.complete_remote_server_results(results, timeout_ms)
        .map(Some)
}

#[cfg(feature = "rust-host")]
mod remote_pose_apply {
    use super::RemotePhysicsPoseUpdate;
    use crate::rust_host::{
        actors,
        joint_graph::{Graph, Scope},
        lua_api::Lua,
        world::{self, NodeData, WorldRef},
    };
    use serde_json::{json, Value};
    use std::time::{SystemTime, UNIX_EPOCH};

    const REMOTE_POSE_REV_KEY: &str = "__RemotePhysicsLocalRevision";
    use crate::rust_host::world::REMOTE_POSE_META_KEY;
    const MAX_REBASED_LIMBS: usize = 64;
    const SYNC_KEYS: &[&str] = &[
        "CFrame",
        "Position",
        "Orientation",
        "Rotation",
        "AssemblyLinearVelocity",
        "AssemblyAngularVelocity",
        REMOTE_POSE_REV_KEY,
        REMOTE_POSE_META_KEY,
    ];

    fn now_seconds() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    }

    fn wire_selector_matrix(selector: u64) -> Option<[f64; 9]> {
        if !(1..=36).contains(&selector) {
            return None;
        }
        let code = (selector - 1) as usize;
        let axes: [[f64; 3]; 6] = [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [-1.0, 0.0, 0.0],
            [0.0, -1.0, 0.0],
            [0.0, 0.0, -1.0],
        ];
        let first = axes[code / 6];
        let second = axes[code % 6];
        let dot = first[0] * second[0] + first[1] * second[1] + first[2] * second[2];
        if dot != 0.0 {
            return None;
        }
        let cross = [
            first[1] * second[2] - first[2] * second[1],
            first[2] * second[0] - first[0] * second[2],
            first[0] * second[1] - first[1] * second[0],
        ];
        Some([
            first[0], second[0], cross[0], first[1], second[1], cross[1], first[2], second[2],
            cross[2],
        ])
    }

    fn parse_cframe_json(value: &Value) -> Option<([f64; 3], [f64; 9])> {
        let raw = value.get("$cframe").unwrap_or(value);
        let p = raw.get("position").and_then(Value::as_array)?;
        if p.len() != 3 {
            return None;
        }
        let mut pos = [0.0; 3];
        for (dst, src) in pos.iter_mut().zip(p) {
            *dst = src.as_f64().filter(|n| n.is_finite())?;
        }
        if let Some(r) = raw.get("rotation").and_then(Value::as_array) {
            if r.len() != 9 {
                return None;
            }
            let mut rot = [0.0; 9];
            for (dst, src) in rot.iter_mut().zip(r) {
                *dst = src.as_f64().filter(|n| n.is_finite())?;
            }
            return Some((pos, rot));
        }
        if let Some(id) = raw
            .get("rotation_id")
            .or_else(|| raw.get("rotation_selector"))
            .and_then(Value::as_u64)
        {
            if let Some(rot) = wire_selector_matrix(id) {
                return Some((pos, rot));
            }
        }
        None
    }

    fn decode_node_cframe(ctx: &WorldRef, id: &str) -> Option<([f64; 3], [f64; 9])> {
        let cf = world::get_property(ctx, id, "CFrame").ok()?;
        parse_cframe_json(&cf)
    }

    fn euler_angles(rotation: [f64; 9], yxz: bool) -> [f64; 3] {
        let (x, y, z) = if yxz {
            let x = (-rotation[5]).clamp(-1.0, 1.0).asin();
            if x.cos().abs() > 1e-7 {
                (
                    x,
                    rotation[2].atan2(rotation[8]),
                    rotation[3].atan2(rotation[4]),
                )
            } else {
                (x, (-rotation[6]).atan2(rotation[0]), 0.0)
            }
        } else {
            let y = rotation[2].clamp(-1.0, 1.0).asin();
            if y.cos().abs() > 1e-7 {
                (
                    (-rotation[5]).atan2(rotation[8]),
                    y,
                    (-rotation[1]).atan2(rotation[0]),
                )
            } else {
                (rotation[7].atan2(rotation[4]), y, 0.0)
            }
        };
        [x.to_degrees(), y.to_degrees(), z.to_degrees()]
    }

    fn mul_mat3(a: [f64; 9], b: [f64; 9]) -> [f64; 9] {
        let mut out = [0.0; 9];
        for i in 0..3 {
            for j in 0..3 {
                out[i * 3 + j] =
                    a[i * 3] * b[j] + a[i * 3 + 1] * b[3 + j] + a[i * 3 + 2] * b[6 + j];
            }
        }
        out
    }

    fn transpose_mat3(m: [f64; 9]) -> [f64; 9] {
        [m[0], m[3], m[6], m[1], m[4], m[7], m[2], m[5], m[8]]
    }

    fn mat3_vec3(m: [f64; 9], v: [f64; 3]) -> [f64; 3] {
        [
            m[0] * v[0] + m[1] * v[1] + m[2] * v[2],
            m[3] * v[0] + m[4] * v[1] + m[5] * v[2],
            m[6] * v[0] + m[7] * v[1] + m[8] * v[2],
        ]
    }

    fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    }

    fn is_descendant_in_world(ctx: &WorldRef, id: &str, ancestor: &str) -> bool {
        if id == ancestor {
            return true;
        }
        let w = ctx.borrow();
        let mut cur = w.nodes.live_parent(id);
        for _ in 0..64 {
            let Some(p) = cur else {
                return false;
            };
            if p == ancestor {
                return true;
            }
            cur = w.nodes.live_parent(&p);
        }
        false
    }

    fn model_has_explicit_pivot(
        data: &NodeData,
        _: Option<&crate::engine_world_projection::ProjectedNode>,
    ) -> bool {
        data.local_overrides.contains_key("WorldPivot")
            || data.local_overrides.contains_key(world::EXPLICIT_PIVOT)
    }

    fn needs_pin_inspection(
        data: &NodeData,
        _: Option<&crate::engine_world_projection::ProjectedNode>,
    ) -> bool {
        data.local_overrides.contains_key("CFrame")
            && data
                .local_overrides
                .get(REMOTE_POSE_REV_KEY)
                .and_then(Value::as_u64)
                != Some(data.local_revision)
    }

    /// True if a script explicitly pinned this part's CFrame (or its parent
    /// Model's pivot via `PivotTo` / `MoveTo`) since the last received pose.
    /// In-VM physics steps between packets don't count.
    fn is_script_pinned(ctx: &WorldRef, id: &str, _now_secs: f64) -> bool {
        {
            let w = ctx.borrow();
            if let Some(parent) = w.nodes.live_parent(id) {
                if w.nodes.class_name(&parent) == Some("Model")
                    && w.nodes
                        .local_data_matches(&parent, model_has_explicit_pivot)
                {
                    return true;
                }
            }
            if !w.nodes.local_data_matches(id, needs_pin_inspection) {
                return false;
            }
        }
        let w = ctx.borrow();
        w.nodes
            .with_node(id, |node| {
                let Some(meta) = node
                    .local_overrides
                    .get(REMOTE_POSE_META_KEY)
                    .and_then(Value::as_array)
                    .filter(|arr| arr.len() == 7)
                else {
                    // CFrame override exists without remote-physics metadata: script-authored!
                    return true;
                };
                // The pose metadata goes when a script moves the part (see
                // world::forget_remote_pose); while it is there, any local
                // write since the last pose was to another property (a game
                // turning off CanCollide or fading the part), and the part
                // keeps following the server as on Roblox. This used to be
                // judged against wall-clock dead reckoning, which pinned a
                // moving part for good after any gap between packets (weird
                // strict dad's NPC froze mid-chase for the rest of the night).
                !meta.iter().all(|v| v.as_f64().is_some_and(f64::is_finite))
            })
            .unwrap_or(false)
    }

    fn is_live_server_basepart(ctx: &WorldRef, id: &str) -> bool {
        let live_and_server = {
            let w = ctx.borrow();
            w.nodes.is_live(id) && w.nodes.with_node(id, |n| n.server_owned).unwrap_or(false)
        };
        live_and_server && world::is_a(ctx, id, "BasePart") && !world::is_a(ctx, id, "Terrain")
    }

    fn is_unanchored(ctx: &WorldRef, id: &str) -> bool {
        world::get_property(ctx, id, "Anchored")
            .ok()
            .and_then(|v| v.as_bool())
            != Some(true)
    }

    fn collect_character_limbs(ctx: &WorldRef, root_id: &str) -> Vec<String> {
        let mut limbs = Vec::new();
        let mut seen = std::collections::HashSet::from([root_id.to_owned()]);
        if let Ok(graph) = Graph::build(ctx, Scope::Rigid) {
            if let Ok(connected) = graph.connected(root_id, true) {
                for id in connected {
                    if limbs.len() >= MAX_REBASED_LIMBS {
                        break;
                    }
                    if seen.insert(id.clone()) {
                        limbs.push(id);
                    }
                }
            }
        }
        let parent_model = {
            let w = ctx.borrow();
            w.nodes
                .live_parent(root_id)
                .filter(|p| w.nodes.class_name(p) == Some("Model"))
        };
        if let Some(model_id) = parent_model {
            let children = {
                let w = ctx.borrow();
                let kids = w.live_children(&model_id);
                let is_character = kids
                    .iter()
                    .any(|k| w.nodes.class_name(k) == Some("Humanoid"))
                    || w.nodes.class_ids("Player").iter().any(|pid| {
                        w.nodes
                            .with_node(pid, |p| {
                                world::node_property(p, "Character")
                                    .and_then(|v| {
                                        v.get("$ref").and_then(Value::as_str).map(str::to_owned)
                                    })
                                    .as_deref()
                                    == Some(model_id.as_str())
                            })
                            .unwrap_or(false)
                    });
                if is_character {
                    kids
                } else {
                    Vec::new()
                }
            };
            for child_id in children {
                if limbs.len() >= MAX_REBASED_LIMBS {
                    break;
                }
                if seen.contains(&child_id) {
                    continue;
                }
                if is_live_server_basepart(ctx, &child_id) && is_unanchored(ctx, &child_id) {
                    seen.insert(child_id.clone());
                    limbs.push(child_id);
                }
            }
        }
        limbs
    }

    #[allow(clippy::too_many_arguments)]
    fn write_engine_part_pose(
        ctx: &WorldRef,
        id: &str,
        pos: [f64; 3],
        rot: [f64; 9],
        linear: [f64; 3],
        angular: [f64; 3],
        now_secs: f64,
        touched: &mut Vec<String>,
    ) -> Result<(), String> {
        let rev = ctx.borrow().nodes.local_revision(id).unwrap_or(0);
        let fields = [
            (
                "CFrame",
                json!({"$cframe": {"position": pos, "rotation": rot}}),
            ),
            ("Position", json!({"$vector3": pos})),
            ("Orientation", json!({"$vector3": euler_angles(rot, true)})),
            ("Rotation", json!({"$vector3": euler_angles(rot, false)})),
            ("AssemblyLinearVelocity", json!({"$vector3": linear})),
            ("AssemblyAngularVelocity", json!({"$vector3": angular})),
            (REMOTE_POSE_REV_KEY, json!(rev)),
            (
                REMOTE_POSE_META_KEY,
                json!([pos[0], pos[1], pos[2], linear[0], linear[1], linear[2], now_secs]),
            ),
        ];
        for (key, value) in fields {
            world::set_engine_property(ctx, id, key, value, None).map_err(|e| e.to_string())?;
        }
        touched.push(id.to_owned());
        Ok(())
    }

    pub(super) fn apply(
        lua: &Lua,
        ctx: &WorldRef,
        poses: &[RemotePhysicsPoseUpdate],
    ) -> Result<usize, String> {
        let now_secs = now_seconds();
        let local_player = ctx
            .borrow()
            .snapshot
            .get("local_player")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let local_char = local_player.as_deref().and_then(|pid| {
            world::get_property(ctx, pid, "Character")
                .ok()
                .and_then(|v| v.get("$ref").and_then(Value::as_str).map(str::to_owned))
        });

        let mut roots_applied = 0usize;
        let mut touched_ids = Vec::new();

        for pose in poses {
            if !is_live_server_basepart(ctx, &pose.id) {
                continue;
            }
            if local_char
                .as_deref()
                .is_some_and(|own_char| is_descendant_in_world(ctx, &pose.id, own_char))
            {
                continue;
            }
            if is_script_pinned(ctx, &pose.id, now_secs) {
                continue;
            }
            let (world_pos, world_rot) = if let Some(ref_id) = pose.reference_id.as_deref() {
                let Some((ref_pos, ref_rot)) = decode_node_cframe(ctx, ref_id) else {
                    continue;
                };
                let rel = mat3_vec3(ref_rot, pose.position);
                (
                    [
                        ref_pos[0] + rel[0],
                        ref_pos[1] + rel[1],
                        ref_pos[2] + rel[2],
                    ],
                    mul_mat3(ref_rot, pose.rotation),
                )
            } else {
                (pose.position, pose.rotation)
            };
            if !world_pos.iter().all(|v| v.is_finite()) || !world_rot.iter().all(|v| v.is_finite())
            {
                continue;
            }

            let old_root = decode_node_cframe(ctx, &pose.id);
            let limbs = if old_root.is_some() {
                collect_character_limbs(ctx, &pose.id)
            } else {
                Vec::new()
            };

            write_engine_part_pose(
                ctx,
                &pose.id,
                world_pos,
                world_rot,
                pose.linear_velocity,
                pose.angular_velocity,
                now_secs,
                &mut touched_ids,
            )?;
            roots_applied += 1;

            if let Some((old_pos, old_rot)) = old_root {
                let delta_rot = mul_mat3(world_rot, transpose_mat3(old_rot));
                for limb_id in limbs {
                    if !is_live_server_basepart(ctx, &limb_id)
                        || !is_unanchored(ctx, &limb_id)
                        || is_script_pinned(ctx, &limb_id, now_secs)
                    {
                        continue;
                    }
                    let Some((limb_pos, limb_rot)) = decode_node_cframe(ctx, &limb_id) else {
                        continue;
                    };
                    let offset = [
                        limb_pos[0] - old_pos[0],
                        limb_pos[1] - old_pos[1],
                        limb_pos[2] - old_pos[2],
                    ];
                    let rotated_offset = mat3_vec3(delta_rot, offset);
                    let next_pos = [
                        world_pos[0] + rotated_offset[0],
                        world_pos[1] + rotated_offset[1],
                        world_pos[2] + rotated_offset[2],
                    ];
                    let next_rot = mul_mat3(delta_rot, limb_rot);
                    let omega_r = cross(pose.angular_velocity, rotated_offset);
                    let limb_linear = [
                        pose.linear_velocity[0] + omega_r[0],
                        pose.linear_velocity[1] + omega_r[1],
                        pose.linear_velocity[2] + omega_r[2],
                    ];
                    if !next_pos.iter().all(|v| v.is_finite())
                        || !next_rot.iter().all(|v| v.is_finite())
                        || !limb_linear.iter().all(|v| v.is_finite())
                    {
                        continue;
                    }
                    write_engine_part_pose(
                        ctx,
                        &limb_id,
                        next_pos,
                        next_rot,
                        limb_linear,
                        pose.angular_velocity,
                        now_secs,
                        &mut touched_ids,
                    )?;
                }
            }
        }

        if !touched_ids.is_empty() {
            world::refresh_derived_properties(lua).map_err(|e| e.to_string())?;
            if actors::memory_used(lua) > 0 {
                let snapshots = touched_ids
                    .iter()
                    .map(|id| {
                        let vals = SYNC_KEYS
                            .iter()
                            .filter_map(|key| {
                                world::get_property(ctx, id, key).ok().map(|v| (*key, v))
                            })
                            .collect::<Vec<_>>();
                        (id.as_str(), vals)
                    })
                    .collect::<Vec<_>>();
                actors::for_each_actor(lua, |_, actor_lua, actor_world, _| {
                    for (id, vals) in &snapshots {
                        if !actor_world.borrow().nodes.is_live(id)
                            || !world::is_a(actor_world, id, "BasePart")
                        {
                            continue;
                        }
                        for (key, value) in vals {
                            world::set_engine_property(actor_world, id, key, value.clone(), None)?;
                        }
                    }
                    world::refresh_derived_properties(actor_lua)
                })
                .map_err(|e| e.to_string())?;
            }
        }

        Ok(roots_applied)
    }
}

fn deliver_remote_physics_poses(
    vm: &mut Runtime,
    pending: &Arc<Mutex<PhysicsFeedbackQueue>>,
) -> Result<u64, String> {
    let poses = {
        let mut slot = pending
            .lock()
            .map_err(|_| "Physics feedback queue poisoned")?;
        slot.take_remote_poses()
    };
    if poses.is_empty() {
        return Ok(0);
    }
    #[cfg(feature = "rust-host")]
    {
        Ok(vm
            .with_host_world(|lua, ctx| remote_pose_apply::apply(lua, ctx, &poses))?
            .unwrap_or(0) as u64)
    }
    #[cfg(not(feature = "rust-host"))]
    {
        let _ = vm;
        Ok(0)
    }
}

/// The own character's motion as the VM last saw it (AFK wake-ups).
#[derive(Default)]
struct MotionWatch {
    /// The newest feedback showed motion or a new Humanoid state.
    moving: bool,
    /// The newest Humanoid state transition seen.
    state_sequence: u64,
}

/// Whether the character's predicted state is moving or changing: it has speed
/// or move input, a MoveTo finished, or its Humanoid state changed since `watch`
/// last looked.
fn feedback_shows_motion(feedback: &Value, watch: &mut MotionWatch) -> bool {
    const STILL: f64 = 0.05;
    let newest = feedback["state_transitions"]
        .as_array()
        .and_then(|rows| rows.last())
        .and_then(|row| row[0].as_u64())
        .unwrap_or(0);
    let state_changed = newest > watch.state_sequence;
    watch.state_sequence = watch.state_sequence.max(newest);
    let speed = feedback["motion"]["linear_velocity"]
        .as_array()
        .map_or(0.0, |v| v.iter().filter_map(Value::as_f64).map(f64::abs).fold(0.0, f64::max));
    let input = feedback["move_input"]
        .as_array()
        .map_or(0.0, |v| v.iter().filter_map(Value::as_f64).map(f64::abs).fold(0.0, f64::max));
    speed > STILL || input > 0.0 || state_changed
        || feedback.get("move_to_result").is_some() || feedback.get("move_to_finished").is_some()
}

fn deliver_physics_feedback(
    vm: &mut Runtime,
    pending: &Arc<Mutex<PhysicsFeedbackQueue>>,
    sequence: u64,
    motion: &mut MotionWatch,
) -> Result<bool, String> {
    let item = {
        let mut slot = pending
            .lock()
            .map_err(|_| "Physics feedback queue poisoned")?;
        slot.take_ready(sequence)
    };
    let Some(feedback) = item else {
        return Ok(false);
    };
    motion.moving = feedback_shows_motion(&feedback, motion);
    let mut feedback = feedback;
    // Server authority: the pose is the client's prediction, which received
    // (older) server poses of the root must not replace in the VM.
    let hold = feedback
        .as_object_mut()
        .and_then(|value| value.remove("hold_pose"))
        .is_some_and(|value| value == true);
    let poses = feedback
        .as_object_mut()
        .and_then(|value| value.remove("engine_poses"));
    let mut command = json!({"op":"physics_feedback","feedback":feedback,"timeout_ms":10});
    if let Some(poses) = poses {
        command["engine_poses"] = poses;
    }
    if hold {
        command["hold_pose"] = json!(true);
    }
    let response = vm.call(command)?;
    successful(&response)?;
    if response["engine_pose_result"]["status"]
        .as_str()
        .is_some_and(|s| s != "applied")
        || response["feedback_status"] == "stale_character"
    {
        pending
            .lock()
            .map_err(|_| "Physics feedback queue poisoned")?
            .stale_character += 1;
        return Ok(false);
    }
    Ok(true)
}

fn vm_loop(
    queue: &Mailbox,
    mut config: RuntimeConfig,
    integrity: &Arc<Mutex<Option<SessionIntegrityObserver>>>,
    remote_client_replies: &Arc<Mutex<Vec<Value>>>,
    remote_server_events: &Arc<Mutex<Vec<Value>>>,
    movement_intents: &Arc<Mutex<Vec<Value>>>,
    input_actions: &Arc<Mutex<Option<Value>>>,
    physics_feedback: &Arc<Mutex<PhysicsFeedbackQueue>>,
    remote_server: &Arc<Mutex<RemoteServerState>>,
    mut teleport_rx: tokio::sync::mpsc::Receiver<crate::session_control::TeleportFailure>,
) -> Value {
    // A yielded authored job resumes inside update/poll requests. Keep its
    // execution slice consistent with submission; a 5 ms maintenance request
    // otherwise terminates legitimate work such as cloning a live Instance.
    // This VM thread remains separate from the network receive owner.
    const VM_SLICE_MS: u32 = 50;
    let mut dashboard = config
        .dashboard
        .clone()
        .map(crate::dashboard::DashboardPump::new);
    let source_hash = format!("{:x}", Sha256::digest(config.source.as_bytes()));
    let mut source = Some(std::mem::take(&mut config.source));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut script_catalog = crate::script_catalog::Catalog::new(root, config.pinned_session_code);
    let mut vm = None::<Runtime>;
    let mut job = None;
    let mut submission_error = None;
    let mut ready = false;
    let mut bound = false;
    let mut dashboard_ready_seen = false;
    let mut packets_applied = 0;
    let mut batches = 0;
    let mut initializations = 0;
    let mut shared_frames = 0;
    let mut physics_feedback_applied = 0u64;
    let mut remote_physics_poses_applied = 0u64;
    let mut sequence = 0u64;
    let mut shared_drain = SharedDrainBudget::default();
    let mut stage_timings =
        std::collections::BTreeMap::<&'static str, crate::stage_timing::StageTiming>::new();
    let mut milestones = crate::stage_timing::Milestones::default();
    let mut pacing = FramePacing::new();
    let mut afk = AfkPacing::new(afk_frame_interval());
    let mut motion = MotionWatch::default();
    // A delta applied between frames whose frame has not run yet.
    let mut deferred_pending = false;
    let result = (|| -> Result<(), String> {
        while let Some(batch) = queue.next_queued_with_wait(vm.as_ref().map_or(Duration::from_millis(20), |vm| {
            let normal = vm.idle_poll_interval();
            if afk.enabled() {
                let now = Instant::now();
                afk.wait(now, &pacing, normal, afk.timer(now, &pacing, vm))
            } else {
                pacing.wait(Instant::now(), normal)
            }
        }))? {
            crate::memory_maintenance::between_batches();
            let _completion = (!batch.is_empty()).then(|| BatchCompletion(queue));
            if let Some(vm) = vm.as_mut() {
                if afk.enabled() {
                    let now = Instant::now();
                    let normal = vm.idle_poll_interval();
                    if !(ready && bound) {
                        afk.wake("joining", now, &mut pacing, normal);
                    }
                    if vm.has_active_jobs() {
                        afk.wake("script", now, &mut pacing, normal);
                    }
                    if let Some(activity) = dashboard.as_ref().map(crate::dashboard::DashboardPump::activity) {
                        if activity != afk.activity {
                            afk.activity = activity;
                            afk.wake("input", now, &mut pacing, normal);
                        }
                    }
                }
                #[cfg(feature = "rust-host")]
                if ready && bound && !teleport_rx.is_empty() && vm.drain_server_teleport_failures(&mut teleport_rx)? {
                    afk.wake("teleport_failed", Instant::now(), &mut pacing, vm.idle_poll_interval());
                }
                if let Some(dashboard) = dashboard.as_mut() {
                    dashboard.poll(vm, ready && bound)?;
                    dashboard_ready_seen |= config.dashboard.as_ref().is_some_and(|c| c.ready());
                }
                if let Some(response) =
                    deliver_remote_server_results(vm, remote_server, VM_SLICE_MS)?
                {
                    afk.wake("remote_reply", Instant::now(), &mut pacing, vm.idle_poll_interval());
                    shared_drain.observe(false, Instant::now());
                    observe_integrity_response(integrity, &response);
                    forward_remote_io(
                        vm,
                        remote_client_replies,
                        remote_server_events,
                        movement_intents,
                        input_actions,
                        remote_server,
                    )?;
                    successful(&response)?;
                }
            }
            if batch.is_empty() {
                if let Some(vm) = vm.as_mut() {
                    physics_feedback_applied +=
                        u64::from(deliver_physics_feedback(vm, physics_feedback, sequence, &mut motion)?);
                    remote_physics_poses_applied +=
                        deliver_remote_physics_poses(vm, physics_feedback)?;
                    let normal = vm.idle_poll_interval();
                    if motion.moving {
                        afk.wake("moving", Instant::now(), &mut pacing, normal);
                    }
                    let timer = afk.timer(Instant::now(), &pacing, vm);
                    let interval = afk.interval(Instant::now(), normal);
                    if afk.enabled() && !pacing.due(Instant::now(), interval)
                        && !timer.is_some_and(|due| due <= Instant::now() && due >= pacing.last + AfkPacing::TIMER_MIN)
                    {
                        // Woken before the next frame (only an AFK session sleeps
                        // past one, and only user input pokes it): input that
                        // just arrived woke it, so the frame runs at the normal
                        // cadence from the last one.
                        continue;
                    }
                    let frame_started = Instant::now();
                    let response = vm.poll_with_budget(VM_SLICE_MS)?;
                    let now = Instant::now();
                    afk.stepped(now, &pacing, timer);
                    pacing.stepped(now, afk.interval(now, normal));
                    deferred_pending = false;
                    shared_drain.observe(false, Instant::now());
                    shared_drain.frame_ran(frame_started);
                    observe_integrity_response(integrity, &response);
                    let forwarded = forward_remote_io(
                        vm,
                        remote_client_replies,
                        remote_server_events,
                        movement_intents,
                        input_actions,
                        remote_server,
                    )?;
                    afk.forwarded(&forwarded, now, &mut pacing, normal);
                    successful(&response)?;
                }
                continue;
            }
            let frames = if batch
                .first()
                .is_some_and(|queued| matches!(queued.frame, Frame::SharedDelta(..)))
            {
                batch
                    .into_iter()
                    .map(|queued| (queued.frame, 1usize, queued.charge))
                    .collect::<Vec<_>>()
            } else {
                let first_charge = batch[0].charge;
                let (merged, count) =
                    merge(batch.into_iter().map(|queued| queued.frame).collect())?;
                vec![(merged, count, first_charge)]
            };
            let frame_count = frames.len();
            for (frame_index, (frame, count, frame_charge)) in frames.into_iter().enumerate() {
            let final_frame = frame_index + 1 == frame_count;
            let continuable_shared =
                matches!(&frame, Frame::SharedDelta(..)) && frame_charge < LARGE_SHARED_BYTES;
            let (initialization, mut value, view) = frame.into_parts()?;
            // Any received delta with its world view, large or packed included.
            let shared_delta = !initialization && view.is_some();
            if let Some(view) = view.as_ref() {
                if let Some(catalog) = script_catalog.update(view, &value, initialization)? {
                    value["script_sources"] = catalog;
                }
            }
            if initialization && config.pinned_session_code {
                value["builtin_player_scripts"] = crate::runtime_sources::load_builtin_player_scripts(root)
                    .map_err(|e|e.to_string())?;
            }
            shared_frames += usize::from(view.is_some());
            if initialization {
                let snapshot = value;
                if vm.is_some() {
                    return Err("duplicate VM initialization".into());
                }
                ready = snapshot["initial_replication_complete"] == true;
                bound = snapshot["local_player"].is_string();
                sequence = snapshot["sequence"].as_u64().unwrap_or(0);
                milestones.mark("vm_initialized");
                if ready {
                    milestones.mark("vm_initial_replication_complete");
                }
                let stage = Instant::now();
                vm = Some(config.create_vm(snapshot, view.as_ref())?);
                #[cfg(feature = "rust-host")]
                if let Some(vm) = vm.as_mut() {
                    vm.with_host_world(|lua, _| {
                        lua.set_app_data(queue.streams.clone());
                        crate::rust_host::frame_phases::local_physics::set_frame_budget(
                            lua,
                            Some(crate::rust_host::frame_phases::local_physics::LIVE_PHYSICS_FRAME_BUDGET),
                        );
                        Ok(())
                    })?;
                }
                stage_timings.entry("vm_init").or_default().observe(stage);
                initializations += 1;
            } else {
                let delta = value;
                if !ready && delta["initial_replication_complete"] == true {
                    ready = true;
                    milestones.mark("vm_initial_replication_complete");
                }
                if delta["replicated_first_complete"] == true {
                    milestones.mark("vm_replicated_first_complete");
                }
                if delta.get("local_player").is_some() {
                    bound = delta["local_player"].is_string();
                }
                sequence = delta["sequence"]
                    .as_u64()
                    .ok_or("VM delta sequence missing")?;
                if afk.enabled() {
                    let normal = vm.as_ref().map_or(Duration::from_micros(16_667), Runtime::idle_poll_interval);
                    afk.received(&delta, Instant::now(), &mut pacing, normal);
                    if delta.get("local_player").is_some() {
                        afk.wake("local_player", Instant::now(), &mut pacing, normal);
                    }
                }
                let mut command = json!({"op":"update","timeout_ms":VM_SLICE_MS});
                let drain_permits = shared_drain.permits(Instant::now());
                let wait = if drain_permits { shared_drain.backlog_wait(Instant::now(), queue.producer_behind()) } else { Duration::ZERO };
                // Continuous receipts may prevent an empty mailbox poll.
                // Honor the same idle timer deadline on this path too.
                let now = Instant::now();
                let timer = vm.as_ref().and_then(|vm| afk.timer(now, &pacing, vm));
                let timer_due = timer.is_some_and(|due| due <= now);
                let more_shared = !timer_due && continuable_shared && delta.get("local_player").is_none()
                    && (!final_frame || queue.next_shared_compatible_within(&delta, wait)?);
                // Received data between two frames is applied now and seen by
                // scripts at the next frame, as a Roblox client processes it once
                // per frame: a delta must not run a frame of its own, however large
                // (the VM still runs the frame when the receipts it would hold for
                // the next one pass their bound).
                let between_frames = !timer_due && shared_delta
                    && delta.get("local_player").is_none()
                    && vm.as_ref().is_some_and(|vm| {
                        let now = Instant::now();
                        !pacing.due(now, afk.interval(now, vm.idle_poll_interval()))
                    });
                if cfg!(feature = "rust-host")
                    && ((more_shared && drain_permits) || between_frames)
                {
                    command["defer_script_step"] = json!(true);
                }
                let command_deferred = command["defer_script_step"] == true;
                command["delta"] = delta;
                let runtime = vm.as_mut().ok_or("VM update before initialization")?;
                let stage = Instant::now();
                let response = match view.as_ref() {
                    Some(view) => runtime.call_with_shared_world(command, view)?,
                    None => runtime.call(command)?,
                };
                stage_timings.entry("vm_update").or_default().observe(stage);
                shared_drain.observe(response["script_step_deferred"] == true, stage);
                deferred_pending = response["script_step_deferred"] == true;
                if !deferred_pending {
                    shared_drain.frame_ran(stage);
                }
                if !deferred_pending {
                    let runtime = vm.as_ref().unwrap();
                    let now = Instant::now();
                    if !timer_due && afk.idle(now) && !pacing.due(now, afk.interval(now, runtime.idle_poll_interval())) {
                        let why = if !shared_delta { "unshared" }
                            else if command_deferred { "vm_declined" } else { "other" };
                        *afk.early_frames.entry(why).or_default() += 1;
                    }
                    afk.stepped(now, &pacing, timer);
                    pacing.stepped(now, afk.interval(now, runtime.idle_poll_interval()));
                }
                if response["script_runtime"]["local_scripts"].as_u64().is_some_and(|n| n > 0) {
                    milestones.mark("vm_game_scripts_started");
                }
                if response["script_step_deferred"] != true {
                    observe_integrity_response(integrity, &response);
                }
                let forwarded = forward_remote_io(
                    vm.as_mut().unwrap(),
                    remote_client_replies,
                    remote_server_events,
                    movement_intents,
                    input_actions,
                    remote_server,
                )?;
                if afk.enabled() && !deferred_pending {
                    let normal = vm.as_ref().unwrap().idle_poll_interval();
                    afk.forwarded(&forwarded, Instant::now(), &mut pacing, normal);
                }
                successful(&response)?;
                batches += 1;
            }
            packets_applied += count;
            physics_feedback_applied += u64::from(deliver_physics_feedback(
                vm.as_mut().unwrap(),
                physics_feedback,
                sequence,
                &mut motion,
            )?);
            if motion.moving {
                let normal = vm.as_ref().unwrap().idle_poll_interval();
                afk.wake("moving", Instant::now(), &mut pacing, normal);
            }
            remote_physics_poses_applied +=
                deliver_remote_physics_poses(vm.as_mut().unwrap(), physics_feedback)?;
            if final_frame && ready && bound {
                if let Some(source) = source.take() {
                    let mut command = json!({"op":"execute","timeout_ms":VM_SLICE_MS,
                        "resume_across_frames":true});
                    command["source"] = json!(source);
                    let response = vm.as_mut().unwrap().call(command)?;
                    shared_drain.observe(false, Instant::now());
                    observe_integrity_response(integrity, &response);
                    forward_remote_io(
                        vm.as_mut().unwrap(),
                        remote_client_replies,
                        remote_server_events,
                        movement_intents,
                        input_actions,
                        remote_server,
                    )?;
                    job = response["job_id"].as_u64();
                    milestones.mark("source_submitted");
                    if response["state_lost"] == true {
                        return Err("authored script lost the VM state".into());
                    }
                    if job.is_none() && response["ok"] == false {
                        // A compile/ordinary Lua error belongs to this script,
                        // not the live receive owner. Continue applying data.
                        submission_error = Some(response);
                    } else if job.is_none() {
                        return Err("submitted source has no job id".into());
                    }
                }
            }
            }
        }
        // The last delta may have been applied between frames: run its frame
        // so scripts still see it before the session ends.
        if let Some(vm) = vm.as_mut().filter(|_| deferred_pending) {
            let response = vm.poll_with_budget(VM_SLICE_MS)?;
            successful(&response)?;
            observe_integrity_response(integrity, &response);
            forward_remote_io(vm, remote_client_replies, remote_server_events,
                movement_intents, input_actions, remote_server)?;
        }
        // The last delta may leave the authored coroutine ready after its
        // slice ends. Closing the receive queue must not discard that work.
        // Drain only runnable work, with a bounded grace period; don't wait
        // for timers, user input, or a server reply after the queue closes.
        if let (Some(vm), Some(job)) = (vm.as_mut(), job) {
            let deadline = Instant::now() + Duration::from_millis(100);
            while Instant::now() < deadline
                && vm.status(job).ok().is_some_and(|status| {
                    status["completed"] != true && status["scheduler_state"] == "ready"
                })
            {
                let response = vm.poll_with_budget(5)?;
                successful(&response)?;
                observe_integrity_response(integrity, &response);
                forward_remote_io(vm, remote_client_replies, remote_server_events,
                    movement_intents, input_actions, remote_server)?;
            }
        }
        Ok(())
    })();
    #[cfg(feature = "rust-host")]
    if result.is_ok() && crate::session_control::teleport_pending() {
        if let Some(vm) = vm.as_mut() {
            config.save_teleport_settings(vm);
        }
    }
    let mut report = json!({"ok":result.is_ok(),"initialized":vm.is_some(),"source_sha256":source_hash,
        "source_completed_successfully":false,
        "source_submitted":job.is_some(),"snapshot_initializations":initializations,"updates_applied":packets_applied,
        "shared_world_frames_applied":shared_frames,"physics_feedback_applied":physics_feedback_applied,
        "update_batches":batches,"last_applied_sequence":sequence,"initial_replication_complete":ready,
        "local_player_bound":bound,"engine_logic_still_native":!cfg!(feature = "rust-host"),
        "engine_host":if cfg!(feature = "rust-host") { "rust" } else { "legacy_cpp" }});
    if dashboard.is_some() {
        // Final bindings alone cannot tell whether an interactive session
        // ever opened: the player may disappear again before shutdown.
        report["dashboard_ready_seen"] = json!(dashboard_ready_seen);
    }
    report["script_catalog"] = script_catalog.report();
    report["vm_stage_timings"] = json!(stage_timings);
    report["join_milestones_unix_ms"] = json!(milestones);
    report["remote_physics_poses_applied"] = json!(remote_physics_poses_applied);
    report["afk"] = afk.report();
    #[cfg(feature = "rust-host")]
    {
        let (hits, builds) = crate::rust_host::playback::animation_rig_cache_stats();
        report["animation_rig_cache"] = json!({"hits":hits,"builds":builds});
        let (runs, scans) = crate::rust_host::frame_phases::local_physics::simulation_counts();
        report["local_simulation"] = json!({"frames":runs,"world_scans":scans});
    }
    if let Ok(queue) = physics_feedback.lock() {
        report["physics_feedback_submitted"] = json!(queue.submitted);
        report["physics_feedback_coalesced"] = json!(queue.coalesced);
        report["physics_feedback_deferred"] = json!(queue.deferred);
        report["physics_feedback_stale_character"] = json!(queue.stale_character);
        report["physics_move_to_events_pending"] = json!(queue.move_to_events.len());
        report["physics_feedback_pending"] =
            json!(usize::from(queue.next.is_some()) + usize::from(queue.latest.is_some()));
        report["remote_physics_poses_submitted"] = json!(queue.remote_poses_submitted);
        report["remote_physics_poses_coalesced"] = json!(queue.remote_poses_coalesced);
        report["remote_physics_poses_pending"] = json!(queue.remote_poses.len());
    }
    if let Some(vm) = vm.as_mut() {
        if let Some(job) = job {
            let status = vm
                .status(job)
                .unwrap_or_else(|_| json!({"ok":false,"error":"script result unavailable"}));
            report["source_completed_successfully"] =
                json!(status["ok"] == true && status["completed"] == true);
            report["script_result"] = status;
        } else if let Some(error) = submission_error {
            report["script_result"] = error;
        }
        report["runtime"] = vm.summary();
        // Preserve the bounded event history, including actual script test
        // output. Process completion alone is not a compatibility result.
        report["events"] = vm.events(0);
        report["remote_client_replies"] = json!(remote_client_replies.lock().unwrap().clone());
        vm.close();
    }
    // Native diagnostics can contain script text/instance ids. Keep details in
    // this local report; the bot's formatter selects only numeric outcomes.
    if let Err(error) = result {
        report["error"] = json!(error);
    }
    report
}

pub(crate) fn session_place_metadata((place, universe): (i64, i64), fields: &Value) -> Value {
    // A join's GameId is a job string, never an experience identifier.
    if fields.get("PlaceId").is_some_and(|id| id.as_i64() != Some(place)) {
        return json!({"PlaceId":place, "GameId":universe});
    }
    let mut row = json!({"PlaceId":place, "GameId":universe});
    for key in ["PlaceVersion", "CreatorId", "CreatorType"] {
        if let Some(value) = fields[key].as_u64() {
            row[key] = value.into();
        }
    }
    row
}

// Retain only validated public values, bound to the issued account.
struct SessionPlayer {
    user: u64,
    join_data: Option<Value>,
    region: Option<String>,
    party: Option<String>,
    properties: serde_json::Map<String, Value>,
}

impl SessionPlayer {
    fn from_fields(user: u64, fields: &Value) -> Option<Self> {
        if !(1..=9_007_199_254_740_991).contains(&user) {
            return None;
        }
        let region = fields["CountryCode"].as_str()
            .filter(|s| s.len() == 2 && s.bytes().all(|c| c.is_ascii_alphabetic()))
            .map(str::to_ascii_uppercase);
        let party = fields["PartyId"].as_str()
            .filter(|s| (1..=512).contains(&s.len()) && !s.chars().any(char::is_control))
            .map(str::to_owned);
        let mut properties = serde_json::Map::new();
        // Join metadata may use the numeric enum or its login wire string.
        // Unknown codes are not evidence of either verification status.
        let checked = match fields["AgeChecked"].as_str() {
            Some("0") => Some(0),
            Some("1") => Some(1),
            _ => fields["AgeChecked"].as_u64().filter(|n| *n <= 1),
        };
        if let Some(code) = checked {
            properties.insert("AgeChecked".into(), code.into());
        }
        for key in ["HasVerifiedBadge", "HasRobloxSubscription"] {
            if let Some(value) = fields[key].as_bool() {
                properties.insert(key.into(), Value::Bool(value));
            }
        }
        for (source, key, max) in [
            ("AccountAge", "AccountAge", i32::MAX as u64),
            ("FollowUserId", "FollowUserId", 9_007_199_254_740_991),
            ("characterAppearanceId", "CharacterAppearanceId", 9_007_199_254_740_991),
            ("MembershipType", "MembershipType", 4),
        ] {
            if let Some(value) = fields[source].as_u64().filter(|n| *n <= max) {
                properties.insert(key.into(), value.into());
            }
        }
        let join_data = crate::player_join_data::project(user, &fields["ClientJoinData"], &fields["GameJoinContext"]);
        (region.is_some() || party.is_some() || !properties.is_empty() || join_data.is_some())
            .then_some(Self { user, region, party, properties, join_data })
    }

    fn install(self, snapshot: &mut Value) {
        let Some(root) = snapshot.as_object_mut() else { return };
        if !self.properties.is_empty() || self.join_data.is_some() {
            let mut session = json!({
                "user": self.user, "properties": self.properties
            });
            if let Some(data) = self.join_data { session["joinData"] = data; }
            root.entry("session_player").or_insert(session);
        }
        let Some(api) = root.entry("client_api").or_insert_with(|| json!({})).as_object_mut() else { return };
        for (topic, value) in [("region", self.region), ("initialPartyId", self.party)] {
            let Some(value) = value else { continue };
            if let Some(rows) = api.entry(topic).or_insert_with(|| json!({})).as_object_mut() {
                rows.entry(self.user.to_string()).or_insert(Value::String(value));
            }
        }
    }
}

// Only the account language tag belongs in the client settings. Do not
// export the join document or infer device locale from account preferences.
fn session_locale(raw: &str) -> Option<String> {
    if !(2..=63).contains(&raw.len()) { return None; }
    let mut parts = raw.split('-');
    let language = parts.next()?;
    if !(2..=3).contains(&language.len()) || !language.bytes().all(|b| b.is_ascii_alphabetic())
        || !parts.all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return None;
    }
    Some(raw.to_ascii_lowercase())
}

fn install_session_locale(snapshot: &mut Value, locale: String) {
    let Some(root) = snapshot.as_object_mut() else { return };
    let Some(api) = root.entry("client_api").or_insert_with(|| json!({})).as_object_mut() else { return };
    let Some(settings) = api.entry("clientSettings").or_insert_with(|| json!({})).as_object_mut() else { return };
    settings.entry("RobloxLocaleId").or_insert(Value::String(locale));
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "rust-host")]
    #[test]
    fn session_friends_reach_only_the_joined_player_through_read_only_pages() {
        use super::*;
        use crate::rust_host::web_lookup::{Fetch, Request, set_fetch};
        struct Profiles;
        impl Fetch for Profiles {
            fn fetch(&self, req: &Request) -> Result<Value, String> {
                let Request::PostJson(url, body) = req else { return Err("unexpected request".into()) };
                assert_eq!(url, "https://users.roblox.com/v1/users");
                assert_eq!(serde_json::from_str::<Value>(body).unwrap()["userIds"], json!([7,11]));
                Ok(json!({"data":[{"id":7,"name":"Seven"},{"id":11,"name":"Eleven","displayName":"Sky"}]}))
            }
        }
        let (session, log) = crate::allocation::scripted_web_session(vec![
            (403, None, "{}".into()),
            (200, None, json!({"PageItems":[{"id":31},{"id":32}]}).to_string()),
            (200, None, json!({"PageItems":[{"id":11,"presence":"hidden"}],"NextCursor":"a+/=&b"}).to_string()),
            (200, None, json!({"PageItems":[{"id":7}],"NextCursor":null}).to_string()),
            (403, None, "{}".into()),
            (200, None, json!({"PageItems":[{"id":11},{"id":11}]}).to_string()),
        ]);
        let assets = Arc::new(crate::animation_assets::AnimationAssetBackend::authenticated(None, session));
        let config = RuntimeConfig::owned_fixture("").with_session_assets(19, assets);
        let mut vm = config.create_vm(json!({
            "version":1,"sequence":0,"initial_replication_complete":true,
            "services":{"Players":"players","Workspace":"ws"},"local_player":"p",
            "nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game"},
                {"id":"players","class_name":"Players","name":"Players","parent":"game"},
                {"id":"p","class_name":"Player","name":"Tester","parent":"players","properties":{"UserId":19}},
                {"id":"stay","class_name":"Player","name":"Stay","parent":"players","properties":{"UserId":31}},
                {"id":"leave","class_name":"Player","name":"Leave","parent":"players","properties":{"UserId":32}},
                {"id":"next","class_name":"Player","name":"Next","parent":"players","properties":{"UserId":11,"DisplayName":"Sky"}}
            ]
        }), None).unwrap();
        vm.with_host_world(|lua, _| { set_fetch(lua, Arc::new(Profiles)); Ok(()) }).unwrap().unwrap();
        let reply = vm.call(json!({"op":"execute","timeout_ms":1000,"source":r#"
            local p=game.Players
            assert(#p:GetFriendsAsync(20):GetCurrentPage()==0)
            assert(#p:GetFriendsAsync(User.fromId(19)):GetCurrentPage()==0)
            local me=p.LocalPlayer
            assert(not me:IsFriendsWithAsync(User.fromId(31)))
            assert(not me:IsFriendsWithAsync(19))
            assert(not pcall(me.IsFriendsWithAsync,me,31))
            task.defer(function() p.Leave:Destroy() end)
            local current=me:GetFriendsInServerAsync()
            assert(#current==1 and current[1]==p.Stay, "unexpected roster size: "..#current)
            assert(me:GetFriendsOnlineAsync(1)[1].VisitorId==31)
            assert(me:GetFriendsInUniverseAsync()[1].VisitorId==31)
            assert(me:GetFriendsWhoPlayedAsync()[1]==31)
            assert(me:IsFriendsWithAsync(31) and me:IsFriendsWith(31))
            assert(not me:IsFriendsWithAsync(11))
            local rows=p:GetFriendsAsync(19):GetCurrentPage()
            assert(not me:IsFriendsWithAsync(31))
            local updated=me:GetFriendsInServerAsync()
            assert(#updated==1 and updated[1]==p.Next)
            assert(rows[1].presence==nil and rows[1].DisplayName=="Sky")
            assert(p.LocalPlayer:IsFriendsWithAsync(11) and p.LocalPlayer:IsFriendsWith(7))
            assert(not p.LocalPlayer:IsFriendsWithAsync(20))
            assert(not p.LocalPlayer:isFriendsWith(19))
            assert(not pcall(p.GetFriendsAsync,p,19))
            assert(not pcall(p.GetFriendsAsync,p,19))
            return #rows,rows[1].Id,rows[2].Username
        "#})).unwrap();
        successful(&reply).unwrap();
        let job = reply["job_id"].as_u64().unwrap();
        let mut reply = vm.status(job).unwrap();
        // Every lookup yields at least once and its reply comes from a worker
        // thread: poll until the job is done, however loaded the machine is.
        let started = Instant::now();
        while reply["completed"] != true {
            assert!(started.elapsed() < Duration::from_secs(60), "{reply}");
            thread::sleep(Duration::from_millis(2));
            vm.poll_with_budget(50).unwrap();
            reply = vm.status(job).unwrap();
        }
        assert_eq!(reply["values"], json!([2.,11.,"Seven"]), "{reply}");
        let calls = log.lock().unwrap();
        assert_eq!(calls.len(), 6);
        for (i, (host, method, path, _, body)) in calls.iter().enumerate() {
            assert_eq!(host, "friends.roblox.com");
            assert_eq!(method, "GET");
            assert!(body.is_none());
            let suffix = if i == 3 { "&cursor=a%2B%2F%3D%26b" } else { "" };
            assert_eq!(path, &format!("/v1/users/19/friends/find?limit=50{suffix}"));
        }
    }

    #[cfg(feature = "rust-host")]
    #[test]
    fn session_badges_reach_luau_through_the_configured_transport() {
        use super::*;
        let (session, log) = crate::allocation::scripted_web_session(vec![
            (200, None, json!({"data":[{"badgeId":7,"awardedDate":"2020-01-01T00:00:00.125Z"}]}).to_string()),
            (200, None, json!({"data":[]}).to_string()),
            (403, None, "{}".into()),
        ]);
        let assets = Arc::new(crate::animation_assets::AnimationAssetBackend::authenticated(None, session));
        let config = RuntimeConfig::owned_fixture("").with_session_assets(19, assets);
        let mut vm = config.create_vm(json!({
            "version":1,"sequence":0,"initial_replication_complete":true,
            "services":{"Players":"players","Workspace":"ws"},"local_player":"p",
            "client_api":{"badges":{"19":{"7":true,"9":123,"10":false,"12":true}}},
            "nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game"},
                {"id":"players","class_name":"Players","name":"Players","parent":"game"},
                {"id":"p","class_name":"Player","name":"Tester","parent":"players","properties":{"UserId":19}}
            ]
        }), None).unwrap();
        let reply = vm.call(json!({"op":"execute","timeout_ms":1000,"source":r#"
            local b=game:GetService("BadgeService")
            local uid=game.Players.LocalPlayer.UserId
            assert(b:UserHasBadgeAsync(uid,7))
            assert(table.concat(b:CheckUserBadgesAsync(uid,{7,10,12}),",")=="7,12")
            local rows=b:GetUserBadgesAsync(uid,{9,8,7,7,10})
            assert(not pcall(b.GetUserBadgesAsync,b,uid,{12}))
            assert(b:UserHasBadgeAsync(uid,12))
            local ok=pcall(b.UserHasBadgeAsync,b,uid,11)
            return rows[1].BadgeId,rows[2].BadgeId,rows[2].AwardedDate.UnixTimestampMillis,ok
        "#})).unwrap();
        successful(&reply).unwrap();
        let job = reply["job_id"].as_u64().unwrap();
        let mut reply = vm.status(job).unwrap();
        for _ in 0..100 {
            if reply["completed"] == true { break; }
            thread::sleep(Duration::from_millis(2));
            vm.poll_with_budget(50).unwrap();
            reply = vm.status(job).unwrap();
        }
        assert_eq!(reply["completed"], true);
        assert_eq!(reply["values"], json!([9.,7.,1577836800125.,false]));
        let calls = log.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].2, "/v1/users/19/badges/awarded-dates?badgeIds=7,8");
        assert_eq!(calls[1].2, "/v1/users/19/badges/awarded-dates?badgeIds=12");
        assert_eq!(calls[2].2, "/v1/users/19/badges/awarded-dates?badgeIds=11");
    }

    #[cfg(feature = "rust-host")]
    #[test]
    fn session_badge_reader_is_bound_to_joined_user_and_read_only() {
        use super::*;
        use crate::rust_host::client_data::BadgeAwardReader;
        let data = json!({"data":[{"badgeId":7,"awardedDate":123}]});
        let (mut session, log) = crate::allocation::scripted_web_session(vec![
            (200, None, data.to_string()), (403, None, "{}".into()),
        ]);
        let path = "/v1/users/19/badges/awarded-dates?badgeIds=7,8";
        assert!(session.request("badges.roblox.com", path, "POST", None, false).is_err());
        assert!(session.request("badges.roblox.com", "/v1/users/19", "GET", None, false).is_err());
        let assets = Arc::new(crate::animation_assets::AnimationAssetBackend::authenticated(None, session));
        let config = RuntimeConfig::owned_fixture("").with_session_assets(19, assets);
        let reader = config.awards.as_ref().unwrap();
        assert!(reader.read(20, &[7]).is_err());
        assert!(reader.read(19, &[-1]).is_err());
        assert!(reader.read(19, &[1;101]).is_err());
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(reader.read(19, &[7,8]).unwrap(), data);
        assert!(reader.read(19, &[7,8]).is_err());
        let calls = log.lock().unwrap();
        assert_eq!(calls.len(), 2);
        for (host, method, url, _, body) in calls.iter() {
            assert_eq!(host, "badges.roblox.com");
            assert_eq!(method, "GET");
            assert_eq!(url, path);
            assert!(body.is_none());
        }
    }

    #[test]
    fn session_region_validates_input_and_preserves_host_overrides() {
        use super::*;
        assert!(SessionPlayer::from_fields(0, &json!({"CountryCode":"US","PartyId":"team"})).is_none());
        assert!(SessionPlayer::from_fields(7, &json!({
            "AccountAge":-1,"HasVerifiedBadge":"true","HasRobloxSubscription":1,
            "MembershipType":5,"FollowUserId":1.5,"Other":"ignored"
        })).is_none());
        for invalid in ["", "x", "FR ", "US\n", "en-US", "é", "1A", "A!"] {
            assert!(SessionPlayer::from_fields(7, &json!({"CountryCode":invalid})).is_none());
        }
        for invalid in ["", "foo\n", "a\0b", &"x".repeat(513)] {
            assert!(SessionPlayer::from_fields(7, &json!({"PartyId":invalid})).is_none());
        }
        for value in [json!(null), json!("FR"), json!(false)] {
            let mut snapshot = json!({"client_api":{"region":{"7":value,"8":"GB"}}});
            let before = snapshot.clone();
            SessionPlayer::from_fields(7, &json!({"CountryCode":"cA"})).unwrap().install(&mut snapshot);
            assert_eq!(snapshot, before);
        }
    }

    #[test]
    fn session_locale_preserves_explicit_host_settings_and_rejects_invalid_tags() {
        use super::*;
        for raw in ["", "4x", "en--gb", "en/US", "en-123456789", "en_us", "en-US\n"] {
            assert!(session_locale(raw).is_none());
        }
        assert_eq!(session_locale("zh-Hant-TW").as_deref(), Some("zh-hant-tw"));
        let mut snapshot = json!({"client_api":{"clientSettings":{"RobloxLocaleId":"fr","SystemLocaleId":"de"}}});
        let before = snapshot.clone();
        install_session_locale(&mut snapshot, "es".into());
        assert_eq!(snapshot, before);
    }

    #[test]
    #[cfg(feature="rust-host")]
    fn session_place_stays_with_its_world_and_respects_explicit_properties() {
        use super::*;
        let runtime = |ids: Value, properties: Value| {
            let mut snapshot = json!({
                "version":1,"sequence":0,"offline_sandbox":true,"initial_replication_complete":true,
                "session_place":ids,"nodes":[
                    {"id":"game","class_name":"DataModel","name":"game","properties":properties}
                ]
            });
            let view = fixture_shared_view(&snapshot);
            compact_snapshot(&mut snapshot, &view).unwrap();
            Runtime::new_with_shared_world(snapshot, 32, &view).unwrap()
        };
        let issued = json!({"PlaceId":9000000001_u64,"UniverseId":"77",
            "PlaceVersion":819,"CreatorId":9000000002_u64,"CreatorType":"Group",
            "ServerRegion":"IAD","CountryCode":"US"});
        let fields = crate::login::retain_issued_game_fields(issued.as_object().unwrap());
        let resolved = crate::session_control::resolve_place(None, Some((9000000001, &fields))).unwrap().unwrap();
        let ids = session_place_metadata(resolved, &fields);
        assert_eq!(ids.as_object().unwrap().len(), 5);
        let mut first = runtime(ids.clone(), json!({}));
        let mut reassigned = runtime(ids.clone(), json!({"PlaceId":43}));
        let mut second = runtime(ids, json!({"PlaceId":42,"GameId":0,"PlaceVersion":0,
            "CreatorId":7,"CreatorType":{"$enum":{"type":"CreatorType","name":"User","value":0}}}));
        let mut offline = runtime(Value::Null, json!({}));
        for (vm, expected) in [
            (&mut first, json!([9000000001.0,77.0,819.0,9000000002.0,true,""])),
            (&mut reassigned, json!([43.0,0.0,0.0,0.0,false,""])),
            (&mut second, json!([42.0,0.0,0.0,7.0,false,""])),
            (&mut offline, json!([0.0,0.0,0.0,0.0,false,""])),
        ] {
            let reply = vm.call(json!({"op":"execute","timeout_ms":500,
                "source":"return game.PlaceId,game.GameId,game.PlaceVersion,game.CreatorId,game.CreatorType==Enum.CreatorType.Group,game.ServerRegion"})).unwrap();
            successful(&reply).unwrap();
            assert_eq!(reply["values"], expected);
        }
    }

    #[test]
    #[cfg(feature="rust-host")]
    fn session_join_data_is_scoped_and_typed_in_luau() {
        use super::*;
        let mut snapshot = json!({
            "version":1,"sequence":0,"offline_sandbox":true,"initial_replication_complete":true,
            "services":{"Players":"players","Workspace":"ws"},"local_player":"p",
            "nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game"},
                {"id":"players","class_name":"Players","name":"Players","parent":"game"},
                {"id":"p","class_name":"Player","name":"Tester","parent":"players","properties":{"UserId":7}},
                {"id":"q","class_name":"Player","name":"Guest","parent":"players","properties":{"UserId":8}}
            ]
        });
        SessionPlayer::from_fields(7, &json!({
            "CountryCode":"CA",
            "ClientJoinData":json!({"launchData":"{\"room\":42}","referredByPlayerId":9,
                "TeleportData":"hidden","Internal":"hidden","members":[7,8]}).to_string(),
            "GameJoinContext":{"joinSource":1,"itemType":"Asset","assetType":8,"assetId":"123",
                "Internal":"hidden"}
        })).unwrap().install(&mut snapshot);
        assert!(!snapshot.to_string().contains("hidden"));
        let view=fixture_shared_view(&snapshot);
        compact_snapshot(&mut snapshot,&view).unwrap();
        let mut vm=Runtime::new_with_shared_world(snapshot,32,&view).unwrap();
        let reply=vm.call(json!({"op":"execute","timeout_ms":500,"source":r#"
            local p=game.Players.LocalPlayer
            local row=p:GetJoinData()
            assert(row.LaunchData=='{"room":42}' and row.ReferredByPlayerId==9)
            assert(row.Members[2]==8 and not row.TeleportData and not row.Internal)
            local c=row.GameJoinContext
            assert(c.JoinSource==Enum.JoinSource.CreatedItemAttribution)
            assert(c.ItemType==Enum.AvatarItemType.Asset and c.AssetType==Enum.AssetType.Hat)
            assert(c.AssetId=="123" and not c.Internal)
            row.Members[2]=99
            assert(p:GetJoinData().Members[2]==8)
            assert(next(game.Players.Guest:GetJoinData())==nil)
        "#})).unwrap();
        successful(&reply).unwrap();
    }

    #[test]
    #[cfg(feature="rust-host")]
    fn session_player_properties_reach_only_the_issued_player() {
        use super::*;
        for invalid in [json!(-1), json!(2), json!(7), json!(false), json!("01"), json!("Checked")] {
            assert!(SessionPlayer::from_fields(7, &json!({"AgeChecked":invalid})).is_none());
        }
        for (raw, status) in [(json!(0),0), (json!("0"),0), (json!(1),1), (json!("1"),1)] {
            let player = SessionPlayer::from_fields(7, &json!({"AgeChecked":raw})).unwrap();
            assert_eq!(player.properties["AgeChecked"], json!(status));
        }
        for invalid in [json!(-1), json!(1.5), json!("123"), json!(9_007_199_254_740_992_u64)] {
            assert!(SessionPlayer::from_fields(7, &json!({"characterAppearanceId":invalid})).is_none());
        }
        let mut snapshot = json!({
            "version":1,"sequence":0,"offline_sandbox":true,"initial_replication_complete":true,
            "services":{"Players":"players","Workspace":"ws"},"local_player":"p",
            "nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game"},
                {"id":"players","class_name":"Players","name":"Players","parent":"game"},
                {"id":"p","class_name":"Player","name":"Tester","parent":"players","properties":{"UserId":7}},
                {"id":"q","class_name":"Player","name":"Guest","parent":"players","properties":{"UserId":8}}
            ]
        });
        install_session_locale(&mut snapshot,session_locale("pt-BR").unwrap());
        SessionPlayer::from_fields(7, &json!({
            "CountryCode":"cA","PartyId":"team","AccountAge":456,"HasVerifiedBadge":true,
            "HasRobloxSubscription":true,"MembershipType":4,"FollowUserId":8,"Other":"ignored",
            "characterAppearanceId":9000000002_u64,"AgeChecked":"1"
        })).unwrap().install(&mut snapshot);
        assert_eq!(snapshot["session_player"]["properties"].as_object().unwrap().len(),7);
        assert_eq!(snapshot["client_api"],json!({"clientSettings":{"RobloxLocaleId":"pt-br"},"region":{"7":"CA"},"initialPartyId":{"7":"team"}}));
        let view = fixture_shared_view(&snapshot);
        compact_snapshot(&mut snapshot, &view).unwrap();
        let mut vm = Runtime::new_with_shared_world(snapshot, 32, &view).unwrap();
        let reply=vm.call(json!({"op":"execute","timeout_ms":500,"source":r#"
            local l=game:GetService("LocalizationService")
            local p=game:GetService("Players").LocalPlayer
            local guest=game.Players.Guest
            assert(guest.UserId==8 and guest.LocaleId=="en-us")
            assert(p.UserId==7 and p.CharacterAppearanceId==9000000002)
            assert(guest.CharacterAppearanceId==guest.UserId)
            p.CharacterAppearanceId=0
            assert(p.CharacterAppearanceId==0 and p.UserId==7)
            assert(p.AccountAge==456 and guest.AccountAge==0)
            assert(p.AgeChecked==Enum.AgeCheckStatus.Checked)
            local original=getthreadidentity()
            setthreadidentity(2)
            local wrote, reason=pcall(function() p.AgeChecked=Enum.AgeCheckStatus.Unchecked end)
            setthreadidentity(original)
            assert(not wrote and string.find(tostring(reason),"RobloxEngine",1,true),tostring(reason))
            assert(p.AgeChecked==Enum.AgeCheckStatus.Checked)
            assert(guest.AgeChecked==Enum.AgeCheckStatus.Unchecked)
            assert(p.HasVerifiedBadge and not guest.HasVerifiedBadge)
            assert(p.HasRobloxSubscription and not guest.HasRobloxSubscription)
            local store=game:GetService("MarketplaceService")
            local details=store:GetRobloxSubscriptionDetailsAsync(p)
            assert(details.IsSubscribed and details.StartTime==nil and not details.IsOriginExperience)
            assert(not pcall(store.GetRobloxSubscriptionDetailsAsync,store,guest))
            assert(p.FollowUserId==8 and guest.FollowUserId==0)
            assert(p.MembershipType==Enum.MembershipType.Premium)
            assert(not pcall(l.GetCountryRegionForPlayerAsync,l,guest))
            local social=game:GetService("SocialService")
            assert(p.PartyId=="team" and guest.PartyId=="")
            local members=social:GetPlayersByPartyId("team")
            assert(#members==1 and members[1]==p)
            local roster=social:GetPartyAsync("team")
            assert(#roster==1 and roster[1].UserId==7)
            return l.RobloxLocaleId,p.LocaleId,l:GetTranslatorForPlayerAsync(p).LocaleId,l:GetCountryRegionForPlayerAsync(p)
        "#})).unwrap();
        successful(&reply).unwrap();
        assert_eq!(reply["values"],json!(["pt-br","pt-br","pt-br","CA"]));
        vm.patch_client_data(json!({"robloxSubscription":{"7":{"IsSubscribed":false}}})).unwrap();
        let reply=vm.call(json!({"op":"execute","timeout_ms":500,"source":r#"
            return game.MarketplaceService:GetRobloxSubscriptionDetailsAsync(game.Players.LocalPlayer).IsSubscribed
        "#})).unwrap();
        successful(&reply).unwrap();
        assert_eq!(reply["values"],json!([false]));
        vm.patch_client_data(json!({"partyId":{"7":""}})).unwrap();
        let reply=vm.call(json!({"op":"execute","timeout_ms":500,"source":r#"
            return game.Players.LocalPlayer.PartyId,#game:GetService("SocialService"):GetPlayersByPartyId("team")
        "#})).unwrap();
        successful(&reply).unwrap();
        assert_eq!(reply["values"],json!(["",0.0]));
    }
    #[test]
    fn afk_pacing_sleeps_while_idle_and_wakes_to_the_normal_cadence() {
        use super::*;
        let normal = Duration::from_micros(16_667);
        let idle = Duration::from_millis(100);
        let mut pacing = FramePacing::new();
        let start = pacing.last;
        // Off: exactly the normal pacing.
        let off = AfkPacing::new(None);
        assert_eq!(off.interval(start, normal), normal);
        assert_eq!(off.wait(start, &pacing, normal, Some(start + Duration::from_millis(500))), pacing.wait(start, normal));
        let mut afk = AfkPacing::new(Some(idle));
        assert!(afk.idle(start));
        pacing.stepped(start, afk.interval(start, normal));
        // Idle: the next frame is one idle interval after the last.
        assert_eq!(pacing.next, start + idle);
        assert_eq!(afk.wait(start, &pacing, normal, None), idle);
        // A timer due well after the last frame gets a frame at its own time...
        let due = start + Duration::from_millis(60);
        assert_eq!(afk.wait(start, &pacing, normal, Some(due)), Duration::from_millis(61));
        // ...a task.wait() (due at once) or a short wait follows the idle frames.
        assert_eq!(afk.wait(start, &pacing, normal, Some(start)), idle);
        assert_eq!(afk.wait(start, &pacing, normal, Some(start + Duration::from_millis(20))), idle);
        // Something happens 5 ms after the frame: the next frame comes one normal
        // interval after the last, as without AFK mode, and stays at that rate.
        let event = start + Duration::from_millis(5);
        afk.wake("remote_event", event, &mut pacing, normal);
        assert_eq!(pacing.next, start + normal);
        assert_eq!(afk.interval(event, normal), normal);
        assert_eq!(afk.wakes.get("remote_event"), Some(&1));
        let frame = start + normal;
        afk.stepped(frame, &pacing, None);
        pacing.stepped(frame, afk.interval(frame, normal));
        assert_eq!(pacing.next, start + normal * 2);
        assert_eq!(afk.frames_awake, 1);
        // A wake while awake extends the hold without counting a new wake-up.
        afk.wake("remote_event", frame, &mut pacing, normal);
        assert_eq!(afk.wakes.get("remote_event"), Some(&1));
        // After the hold it is idle again.
        let later = frame + AfkPacing::HOLD;
        assert!(afk.idle(later));
        assert_eq!(afk.interval(later, normal), idle);
        // An FPS cap slower than the idle rate keeps the cap.
        assert_eq!(afk.interval(later, Duration::from_millis(200)), Duration::from_millis(200));
    }

    #[test]
    fn afk_broadcast_events_wait_but_invokes_and_answered_remotes_wake() {
        use super::*;
        let normal = Duration::from_micros(16_667);
        let mut pacing = FramePacing::new();
        let start = pacing.last;
        let mut afk = AfkPacing::new(Some(Duration::from_millis(100)));
        pacing.stepped(start, afk.interval(start, normal));
        let event = |id: &str, name: &str| json!({"actions":[{"kind":"event","id":id,"name":name,"sequence":5}]});
        // A broadcast event waits for the next idle frame.
        afk.received(&event("vr", "OnClientEvent"), start, &mut pacing, normal);
        assert!(afk.idle(start));
        assert_eq!(pacing.next, start + Duration::from_millis(100));
        // The frame that handled it sent nothing: still idle, not learned.
        afk.forwarded(&Forwarded::default(), start, &mut pacing, normal);
        assert!(afk.idle(start) && !afk.answered("vr"));
        // An event whose frames sent a remote twice is learned as answered...
        afk.received(&event("ping", "OnClientEvent"), start, &mut pacing, normal);
        afk.forwarded(&Forwarded { remotes: 1, ..Default::default() }, start, &mut pacing, normal);
        // Sending a remote does not wake the client by itself.
        assert!(afk.idle(start) && !afk.answered("ping"));
        afk.received(&event("ping", "OnClientEvent"), start, &mut pacing, normal);
        afk.forwarded(&Forwarded { remotes: 1, ..Default::default() }, start, &mut pacing, normal);
        assert!(afk.answered("ping"));
        // A broadcast that coincided with one remote among many frames is not answered.
        for frame in 0..8 {
            afk.received(&event("vr", "OnClientEvent"), start, &mut pacing, normal);
            afk.forwarded(&Forwarded { remotes: usize::from(frame == 0), ..Default::default() }, start, &mut pacing, normal);
        }
        assert!(!afk.answered("vr"));
        let later = start + AfkPacing::HOLD * 2;
        pacing.stepped(later, afk.interval(later, normal));
        assert!(afk.idle(later));
        // ...and its next event gets a frame at the normal cadence.
        afk.received(&event("ping", "OnClientEvent"), later, &mut pacing, normal);
        assert!(!afk.idle(later));
        assert_eq!(pacing.next, later + normal);
        // InvokeClient always wakes.
        let mut afk = AfkPacing::new(Some(Duration::from_millis(100)));
        afk.received(&event("rf", "RemoteOnInvokeClient"), start, &mut pacing, normal);
        assert_eq!(afk.wakes.get("invoke_client"), Some(&1));
        // The same Move direction every frame does not wake; a changed one does.
        let mut afk = AfkPacing::new(Some(Duration::from_millis(100)));
        let still = Forwarded { moves: vec![("h".into(), json!([0.0, 0.0, 0.0]))], ..Default::default() };
        afk.forwarded(&still, start, &mut pacing, normal);
        assert_eq!(afk.wakes.get("intent_changed"), Some(&1));
        afk.awake_until = None;
        afk.forwarded(&still, start, &mut pacing, normal);
        assert!(afk.idle(start));
        let walk = Forwarded { moves: vec![("h".into(), json!([1.0, 0.0, 0.0]))], ..Default::default() };
        afk.forwarded(&walk, start, &mut pacing, normal);
        assert!(!afk.idle(start));
        afk.awake_until = None;
        afk.forwarded(&Forwarded { other_intents: 1, ..Default::default() }, start, &mut pacing, normal);
        assert!(!afk.idle(start));
    }

    #[test]
    fn afk_wake_ups_see_server_events_and_character_motion() {
        use super::*;
        assert!(delta_has_server_event(&json!({"actions":[{"kind":"set"},{"kind":"event","name":"OnClientEvent"}]})));
        assert!(!delta_has_server_event(&json!({"actions":[{"kind":"set"}]})));
        assert!(!delta_has_server_event(&json!({"actions":[]})));
        let mut watch = MotionWatch::default();
        let still = json!({"motion":{"linear_velocity":[0.0,0.0,0.0]},"move_input":[0.0,0.0,0.0],
            "state_transitions":[[3,8]]});
        // The first look sees the state log's newest transition as new.
        assert!(feedback_shows_motion(&still, &mut watch));
        assert!(!feedback_shows_motion(&still, &mut watch));
        let falling = json!({"motion":{"linear_velocity":[0.0,-12.0,0.0]},"move_input":[0.0,0.0,0.0],
            "state_transitions":[[3,8]]});
        assert!(feedback_shows_motion(&falling, &mut watch));
        let walking = json!({"motion":{"linear_velocity":[0.0,0.0,0.0]},"move_input":[1.0,0.0,0.0],
            "state_transitions":[[3,8]]});
        assert!(feedback_shows_motion(&walking, &mut watch));
        let landed = json!({"motion":{"linear_velocity":[0.0,0.0,0.0]},"move_input":[0.0,0.0,0.0],
            "state_transitions":[[3,8],[4,7]]});
        assert!(feedback_shows_motion(&landed, &mut watch));
        assert!(!feedback_shows_motion(&landed, &mut watch));
    }

    #[test]
    fn session_echo_statistics_reach_luau_without_invented_defaults() {
        use super::*;
        let sample = SessionRtt::default();
        let other_session = SessionRtt::default();
        assert!(sample.statistics().is_none());
        sample.observe(f64::NAN);
        sample.observe(-1.0);
        assert!(sample.statistics().is_none());
        let mut vm = Runtime::new(
            json!({"version":1,"sequence":0,"nodes":[],"services":{}}),
            32,
        )
        .unwrap();
        let initial = vm.execute_control("local s=stats(); ping=s.Network.ServerStatsItem['Data Ping']; assert(s.Network==s.Network); assert(ping:IsA('StatsItem')); assert(#s:GetChildren()==2); assert(ping.ClassName=='RunningAverageItemInt'); assert(not pcall(Instance.new,'StatsItem')); return ping:GetValue(),ping:GetValueString()".into(),100).unwrap();
        // Nothing measured yet: the item reads 0 and an empty string (a real
        // client never fails the call). Only the session's samples change it.
        assert_eq!(initial["values"], json!([0., ""]));
        for millis in [28.375, 41.25] {
            sample.observe(millis);
            let delta = json!({"version":1,"delta":true,"sequence":0,"actions":[],"session_stats":sample.statistics().unwrap()});
            successful(
                &vm.call(json!({"op":"update","timeout_ms":100,"delta":delta}))
                    .unwrap(),
            )
            .unwrap();
            let result = vm.execute_control("return ping:GetValue(),ping:GetValueString(),#stats().Network.ServerStatsItem:GetChildren()".into(),100).unwrap();
            assert_eq!(
                result["values"],
                json!([millis, format!("{millis:.3} ms"), 3.])
            );
        }
        assert!(other_session.statistics().is_none());
        assert_eq!(sample.clone().statistics(), sample.statistics());
    }

    #[test]
    fn physics_rates_reach_luau_independently_of_transport_totals() {
        use super::*;
        let sample = SessionRtt::default();
        let mut vm = Runtime::new(json!({"version":1,"sequence":0,"nodes":[],"services":{}}),32).unwrap();
        let read = "local s=stats() return s.PhysicsReceiveKbps,s.PhysicsSendKbps,s.DataReceiveKbps,s.DataSendKbps";
        assert_eq!(vm.execute_control(read.into(),100).unwrap()["values"], json!([0.,0.,0.,0.]));
        sample.observe_data_rates(80., 12.);
        for (rx, tx) in [(10.5, 1.75), (5.25, 0.875), (0., 0.)] {
            sample.observe_physics_rates(rx, tx);
            sample.observe_physics_rates(f64::NAN, -1.);
            let delta = json!({"version":1,"delta":true,"sequence":0,"actions":[],"session_stats":sample.statistics().unwrap()});
            successful(&vm.call(json!({"op":"update","timeout_ms":100,"delta":delta})).unwrap()).unwrap();
            assert_eq!(vm.execute_control(read.into(),100).unwrap()["values"], json!([rx,tx,80.,12.]));
        }
        assert!(SessionRtt::default().statistics().is_none());
    }

    #[test]
    fn data_rates_are_per_second_kilobytes_eased_toward_each_window() {
        use super::*;
        let start = Instant::now();
        let mut meter = DataRateMeter::default();
        assert_eq!(meter.sample(start, 1_000, 500), None);
        // Under a second: no new window yet.
        assert_eq!(
            meter.sample(start + Duration::from_millis(400), 30_000, 900),
            None
        );
        // First window: 100 kB received and 2 kB sent in 1 s.
        assert_eq!(
            meter.sample(start + Duration::from_secs(1), 101_000, 2_500),
            Some((100.0, 2.0))
        );
        // Next window 50 kB/s and 4 kB/s: the readout moves half way.
        assert_eq!(
            meter.sample(start + Duration::from_secs(2), 151_000, 6_500),
            Some((75.0, 3.0))
        );
        let rtt = SessionRtt::default();
        rtt.observe_data_rates(75.0, 3.0);
        assert_eq!(
            rtt.statistics(),
            Some(json!({"data_receive_kbps":75.0,"data_send_kbps":3.0}))
        );
        rtt.observe(40.0);
        assert_eq!(rtt.statistics().unwrap()["network_rtt_ms"], json!(40.0));
        rtt.observe_physics_rates(42.0, 4.0);
        assert_eq!(
            rtt.statistics().unwrap()["physics_receive_kbps"],
            json!(42.0)
        );
        assert_eq!(rtt.statistics().unwrap()["physics_send_kbps"], json!(4.0));
    }

    #[test]
    fn shared_drain_has_time_and_record_limits() {
        use super::*;
        let now = Instant::now();
        let mut budget = SharedDrainBudget::default();
        assert!(budget.permits(now));
        for _ in 0..31 {
            budget.observe(true, now);
        }
        assert!(!budget.permits(now));
        budget.observe(false, now);
        budget.observe(true, now);
        assert!(budget.permits(now + Duration::from_millis(31)));
        assert!(!budget.permits(now + Duration::from_millis(32)));
        budget.observe(false, now + Duration::from_millis(32));
        assert!(budget.permits(now + Duration::from_millis(32)));
    }

    #[test]
    fn a_drain_waits_out_its_budget_for_a_world_owner_that_is_behind() {
        use super::*;
        // MM2 on a quarter of a core: the world owner took tens of ms per
        // delta, a 5 ms wait ended each drain after the mailbox's few
        // records, and remote calls came back 20-90 s late.
        let now = Instant::now();
        let mut budget = SharedDrainBudget::default();
        budget.frame_ran(now - Duration::from_millis(200));
        budget.observe(true, now);
        assert_eq!(budget.backlog_wait(now, false), Duration::from_millis(5));
        // (The frame cost is measured from its start, so a little over 200 ms.)
        let wait = budget.backlog_wait(now + Duration::from_millis(50), true);
        assert!(wait >= Duration::from_millis(150) && wait < Duration::from_millis(160), "{wait:?}");
        assert_eq!(budget.backlog_wait(now + Duration::from_millis(250), true), Duration::ZERO);
        // A fast frame's drain stays short either way.
        budget.frame_ran(Instant::now());
        budget.observe(false, now);
        budget.observe(true, now);
        assert!(budget.backlog_wait(now, true) <= Duration::from_millis(32));

        let mailbox = Mailbox::default();
        mailbox.note_producer_age(500);
        assert!(!mailbox.producer_behind(), "no message held");
        mailbox.note_producer_backlog(true);
        assert!(mailbox.producer_behind());
        mailbox.note_producer_age(20);
        assert!(!mailbox.producer_behind(), "a fresh message is not behind");
    }

    #[test]
    fn a_slow_frame_lets_received_data_drain_as_long_as_the_frame_took() {
        use super::*;
        // Frames of 150 ms (a heavy game): a fixed 32 ms drain let the
        // received data fall further behind every frame.
        let now = Instant::now();
        let mut budget = SharedDrainBudget::default();
        budget.frame_ran(now - Duration::from_millis(150));
        budget.observe(true, now);
        assert!(budget.permits(now + Duration::from_millis(140)));
        assert!(!budget.permits(now + Duration::from_millis(160)));
        for _ in 0..100 { budget.observe(true, now); }
        assert!(budget.permits(now + Duration::from_millis(1)));
        // The frame's cost stays known after the drain ends.
        budget.observe(false, now);
        assert!(budget.permits(now + Duration::from_millis(140)));
        // At most 250 ms however slow the frame.
        budget.frame_ran(now - Duration::from_secs(2));
        budget.observe(true, now);
        assert!(budget.permits(now + Duration::from_millis(240)));
        assert!(!budget.permits(now + Duration::from_millis(260)));
        // A fast frame keeps the 32 ms drain.
        budget.frame_ran(Instant::now());
        budget.observe(false, now);
        budget.observe(true, now);
        assert!(!budget.permits(now + Duration::from_millis(33)));
    }

    #[test]
    fn continuing_receive_drain_keeps_binding_barriers() {
        use super::*;
        let queue = Mailbox::default();
        // An ordinary/non-shared record cannot continue a shared drain.
        queue.push(Frame::Delta(json!({"sequence":2}))).unwrap();
        assert!(!queue
            .next_shared_compatible(&json!({"sequence":1}))
            .unwrap());
        assert!(!queue
            .next_shared_compatible(&json!({"local_player":"1:2"}))
            .unwrap());
        queue.next().unwrap();
        let view = fixture_shared_view(&json!({"version":1,"sequence":0,"nodes":[]}));
        queue
            .push(Frame::SharedDelta(
                json!({"sequence":2,"actions":[]}),
                view.clone(),
            ))
            .unwrap();
        assert!(queue
            .next_shared_compatible(&json!({"sequence":1}))
            .unwrap());
        assert!(!queue
            .next_shared_compatible(&json!({"sequence":1,"initial_replication_complete":true}))
            .unwrap());
        queue.next().unwrap();
        queue
            .push(Frame::SharedDelta(
                json!({"sequence":3,"local_player":"1:2"}),
                view.clone(),
            ))
            .unwrap();
        assert!(!queue
            .next_shared_compatible(&json!({"sequence":2}))
            .unwrap());
        queue.next().unwrap();
        queue
            .push(Frame::SharedDelta(
                json!({"sequence":4,"large":"x".repeat(LARGE_SHARED_BYTES)}),
                view,
            ))
            .unwrap();
        assert!(!queue
            .next_shared_compatible(&json!({"sequence":3}))
            .unwrap());
    }

    use super::*;
    #[test]
    fn r6_character_with_head_primary_part_takes_root_writes_and_feedback() {
        r6_head_primary_case(true);
    }
    fn r6_head_primary_case(complete: bool) {
        // weird strict dad: R6, Model.PrimaryPart = Head, the root owned by
        // this client, the limbs by the server, created at the template pose.
        let part = move |id: &str, name: &str, y: f64, size: [f64; 3], owner: u64| json!({"id": id, "class_name": "Part", "name": name, "parent": "character",
            "received_creation_complete": complete, "properties": {
            "Size": {"$vector3": size}, "NetworkOwnerV3": owner, "CanCollide": name != "HumanoidRootPart",
            "PivotOffset": {"$cframe": {"position": [0, 0, 0], "rotation_id": 2}},
            "CFrame": {"$cframe": {"position": [97.5, y, 96.0], "rotation_id": 2, "packed_rotation": null}}}});
        let motor = |id: &str, name: &str, parent: &str, p0: &str, p1: &str, c0: f64, c1: f64| json!({"id": id, "class_name": "Motor6D", "name": name, "parent": parent, "properties": {
            "Enabled": true, "Part0": {"$ref": p0}, "Part1": {"$ref": p1},
            "C0": {"$cframe": {"position": [0, c0, 0], "rotation_id": 2}},
            "C1": {"$cframe": {"position": [0, c1, 0], "rotation_id": 2}}}});
        let snapshot = json!({"version":1,"sequence":10,"local_player":"player",
            "services":{"Players":"players","Workspace":"workspace"},
            "nodes":[{"id":"game","class_name":"DataModel","name":"Game","properties":{}},
                {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{}},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{"Gravity":196.2}},
                {"id":"player","class_name":"Player","name":"Player","parent":"players","properties":{"Character":{"$ref":"character"}}},
                {"id":"character","class_name":"Model","name":"Player","parent":"workspace","properties":{"PrimaryPart":{"$ref":"head"}}},
                {"id":"humanoid","class_name":"Humanoid","name":"Humanoid","parent":"character","properties":{"HipHeight":0,"RigType":0}},
                part("root", "HumanoidRootPart", 4.5, [2., 2., 1.], 227),
                part("torso", "Torso", 4.5, [2., 2., 1.], 2),
                part("head", "Head", 6.0, [2., 1., 1.], 2),
                part("lleg", "Left Leg", 2.5, [1., 2., 1.], 2),
                motor("rootj", "RootJoint", "root", "root", "torso", 0., 0.),
                motor("neck", "Neck", "torso", "torso", "head", 1., -0.5),
                motor("lhip", "Left Hip", "torso", "torso", "lleg", -1., 1.)
        ]});
        let view = fixture_shared_view(&snapshot);
        // As `rove join` runs live sessions.
        std::env::set_var("ROVE_TOLERATE_UNKNOWN_SETS", "1");
        let vm = Runtime::new_with_shared_world(snapshot, 32, &view);
        std::env::remove_var("ROVE_TOLERATE_UNKNOWN_SETS");
        let mut vm = vm.unwrap();
        let pending = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));
        pending.lock().unwrap().push(10, json!({"humanoid_id":"humanoid",
            "state":{"name":"Running","value":8},"running_speed":0,
            "motion":{"root_id":"root","linear_velocity":[0,0,0]},
            "engine_poses":{"character_id":"character","root_id":"root","frames":[
                {"id":"root","cframe":{"$cframe":{"position":[97.5,5.5,96],"rotation":[1,0,0,0,1,0,0,0,1]}}}]}})).unwrap();
        // A game LocalScript places the character before the first prediction.
        let early = vm.execute_control("local c=game:GetService('Players').LocalPlayer.Character; c.HumanoidRootPart.CFrame = CFrame.new(98.5,5.51,92.2)*CFrame.Angles(0,math.pi,0); return c.HumanoidRootPart.Position.Z".into(), 50).unwrap();
        assert_eq!(early["values"][0].as_f64().map(|z| (z * 10.).round() / 10.), Some(92.2), "{early}");
        assert!(deliver_physics_feedback(&mut vm, &pending, 10, &mut MotionWatch::default()).unwrap());
        let result = vm.execute_control("local r=game:GetService('Players').LocalPlayer.Character.HumanoidRootPart; local y0=r.Position.Y; r.CFrame=r.CFrame+Vector3.new(0,15,0); return y0, r.Position.Y, r.Position.Z".into(), 50).unwrap();
        assert_eq!(result["values"], json!([5.5, 20.5, 96.0]), "{result}");
        let queue = Arc::new(Mutex::new(Vec::new()));
        forward_movement_intents(&mut vm, &queue).unwrap();
        let intents = queue.lock().unwrap().clone();
        assert!(intents.iter().any(|i| i["kind"] == "PivotTo" && i["root_id"] == "root"), "{intents:?}");
    }

    /// weird strict dad's Glass of Water: a Handle and a Union joined by a
    /// WeldConstraint, held by the Right Arm's RightGrip, with nothing animating
    /// RootJoint (the R6 ToolNoneAnim holds the Torso still). The predicted root
    /// walks; the Torso, Head, arm and both tool parts keep their offsets from it,
    /// as on Roblox, where they are one assembly rooted at the HumanoidRootPart.
    /// A part outside the character welded to the root (a seat) stays put.
    #[test]
    fn the_body_and_a_welded_tool_follow_the_predicted_root_without_animation() {
      for seated in [false, true] {
        let part = |id: &str, cls: &str, name: &str, parent: &str, p: [f64; 3], size: [f64; 3]| json!({"id": id, "class_name": cls, "name": name, "parent": parent,
            "received_creation_complete": true, "properties": {
            "Size": {"$vector3": size}, "NetworkOwnerV3": 227, "CanCollide": name != "HumanoidRootPart",
            "CFrame": {"$cframe": {"position": p, "rotation_id": 2}}}});
        let joint = |id: &str, cls: &str, name: &str, parent: &str, p0: &str, p1: &str, c0: [f64; 3], c1: [f64; 3]| json!({"id": id, "class_name": cls, "name": name, "parent": parent,
            "received_creation_complete": true, "properties": {
            "Enabled": true, "Part0": {"$ref": p0}, "Part1": {"$ref": p1},
            "C0": {"$cframe": {"position": c0, "rotation_id": 2}},
            "C1": {"$cframe": {"position": c1, "rotation_id": 2}}}});
        let mut snapshot = json!({"version":1,"sequence":10,"local_player":"player",
            "services":{"Players":"players","Workspace":"workspace"},
            "nodes":[{"id":"game","class_name":"DataModel","name":"Game","properties":{}},
                {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{}},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{"Gravity":196.2}},
                {"id":"player","class_name":"Player","name":"Player","parent":"players","properties":{"Character":{"$ref":"character"}}},
                {"id":"character","class_name":"Model","name":"Player","parent":"workspace","properties":{"PrimaryPart":{"$ref":"head"}}},
                {"id":"humanoid","class_name":"Humanoid","name":"Humanoid","parent":"character","properties":{"HipHeight":0,"RigType":0}},
                part("root", "Part", "HumanoidRootPart", "character", [0., 3., 0.], [2., 2., 1.]),
                part("torso", "Part", "Torso", "character", [0., 3., 0.], [2., 2., 1.]),
                part("head", "Part", "Head", "character", [0., 4.5, 0.], [2., 1., 1.]),
                part("rarm", "Part", "Right Arm", "character", [1.5, 3., 0.], [1., 2., 1.]),
                joint("rootj", "Motor6D", "RootJoint", "root", "root", "torso", [0., 0., 0.], [0., 0., 0.]),
                joint("neck", "Motor6D", "Neck", "torso", "torso", "head", [0., 1., 0.], [0., -0.5, 0.]),
                joint("rsh", "Motor6D", "Right Shoulder", "torso", "torso", "rarm", [1., 0.5, 0.], [-0.5, 0.5, 0.]),
                {"id":"tool","class_name":"Tool","name":"Glass of Water","parent":"character","received_creation_complete":true,"properties":{}},
                part("handle", "Part", "Handle", "tool", [1.5, 2., -1.], [0.56, 1.27, 0.56]),
                part("union", "UnionOperation", "Union", "tool", [1.5, 2.1, -1.], [0.75, 1.5, 0.75]),
                {"id":"wc","class_name":"WeldConstraint","name":"WeldConstraint","parent":"handle","received_creation_complete":true,"properties":{
                    "Enabled": true, "Part0": {"$ref":"union"}, "Part1": {"$ref":"handle"}}},
                joint("grip", "Weld", "RightGrip", "rarm", "rarm", "handle", [0., -1., 0.], [0., 0., 1.]),
                part("seat", "Seat", "Seat", "workspace", [0., 1.5, 0.], [2., 1., 2.]),
        ]});
        if seated {
            snapshot["nodes"].as_array_mut().unwrap().push(joint("seatweld", "Weld", "SeatWeld", "seat", "seat", "root", [0., 1.5, 0.], [0., 0., 0.]));
        }
        let view = fixture_shared_view(&snapshot);
        std::env::set_var("ROVE_TOLERATE_UNKNOWN_SETS", "1");
        let vm = Runtime::new_with_shared_world(snapshot, 32, &view);
        std::env::remove_var("ROVE_TOLERATE_UNKNOWN_SETS");
        let mut vm = vm.unwrap();
        let read = "local c=game.Players.LocalPlayer.Character; local t=c['Glass of Water']; local r=c.HumanoidRootPart.CFrame; \
            local out={} for _,p in {c.Torso,c.Head,c['Right Arm'],t.Handle,t.Union,workspace.Seat} do \
            local o=r:ToObjectSpace(p.CFrame) table.insert(out, string.format('%s %.3f %.3f %.3f %s', p.Name, o.X, o.Y, o.Z, p.AssemblyRootPart and p.AssemblyRootPart.Name or 'nil')) end \
            return table.concat(out, '; '), workspace.Seat.Position";
        let before = vm.execute_control(read.into(), 50).unwrap();
        let before_offsets = before["values"][0].as_str().unwrap().to_owned();
        // Roblox (checked): every part of the rig and the tool reads the root as its
        // assembly root; seated, the seat is the root (a Seat outranks it).
        assert_eq!(before_offsets.matches(if seated { "Seat;" } else { "HumanoidRootPart;" }).count(), 5, "{before_offsets}");
        let pending = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));
        let turn = std::f64::consts::FRAC_PI_2;
        for (i, (x, z, yaw)) in [(4.0f64, 0.0f64, 0.0f64), (9.0, 2.0, turn), (15.0, 7.0, turn)].iter().enumerate() {
            let seq = 10 + i as u64;
            let (s, c) = yaw.sin_cos();
            pending.lock().unwrap().push(seq, json!({"humanoid_id":"humanoid",
                "state":{"name":"Running","value":8},"running_speed":16,
                "motion":{"root_id":"root","linear_velocity":[16,0,0]},
                "engine_poses":{"character_id":"character","root_id":"root","frames":[
                    {"id":"root","cframe":{"$cframe":{"position":[x,3,z],"rotation":[c,0,s,0,1,0,-s,0,c]}}}]}})).unwrap();
            assert!(deliver_physics_feedback(&mut vm, &pending, seq, &mut MotionWatch::default()).unwrap());
            let after = vm.execute_control(read.into(), 50).unwrap();
            let offsets = after["values"][0].as_str().unwrap();
            // Offsets in the root's space are unchanged: Seat aside, nothing was left behind.
            let body = |text: &str| text.split("; ").filter(|p| !p.starts_with("Seat")).collect::<Vec<_>>().join("; ");
            assert_eq!(body(offsets), body(&before_offsets), "step {i}: {after}");
            // The seat is outside the character: it stays where the server put it.
            assert_eq!(after["values"][1], json!({"$vector3": [0.0, 1.5, 0.0]}), "step {i}: {after}");
        }
      }
    }

    /// An R15 character with the avatar joint upgrade (NDS): kinematic
    /// AnimationConstraints join the body to the root, with BallSocketConstraints
    /// beside them and a CollisionPart welded to the root. Checked on a Roblox
    /// server: the body is one assembly rooted at the HumanoidRootPart; a script's
    /// HumanoidRootPart.CFrame moves all of it; HumanoidRootPart.Position moves the
    /// body (carried by the constraints) while the welded part stays (its Weld is
    /// rebased); with IsKinematic false the parts are separate assemblies. Only
    /// the root's pose goes out. On a real 0.751 client a Position or CFrame
    /// written to a part only socket joints hold (the UpperTorso; a limb, the
    /// head) moves nothing: the server moved the UpperTorso alone.
    #[test]
    fn a_script_moving_the_root_moves_an_avatar_joint_upgrade_body() {
        let part = |id: &str, name: &str, y: f64, size: [f64; 3]| json!({"id": id, "class_name": "Part", "name": name, "parent": "character",
            "received_creation_complete": true, "properties": {
            "Size": {"$vector3": size}, "NetworkOwnerV3": 227, "CanCollide": name != "HumanoidRootPart",
            "CFrame": {"$cframe": {"position": [0., y, 0.], "rotation_id": 2}}}});
        let att = |id: &str, parent: &str, y: f64| json!({"id": id, "class_name": "Attachment", "name": id, "parent": parent,
            "received_creation_complete": true, "properties": {"CFrame": {"$cframe": {"position": [0., y, 0.], "rotation_id": 2}}}});
        let constraint = |id: &str, class: &str, parent: &str, a0: &str, a1: &str| json!({"id": id, "class_name": class, "name": id, "parent": parent,
            "received_creation_complete": true, "properties": {"Enabled": true, "IsKinematic": true,
            "Attachment0": {"$ref": a0}, "Attachment1": {"$ref": a1}}});
        let snapshot = json!({"version":1,"sequence":10,"local_player":"player",
            "services":{"Players":"players","Workspace":"workspace"},
            "nodes":[{"id":"game","class_name":"DataModel","name":"Game","properties":{}},
                {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{}},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{"Gravity":196.2}},
                {"id":"player","class_name":"Player","name":"Player","parent":"players","properties":{"Character":{"$ref":"character"}}},
                {"id":"character","class_name":"Model","name":"Player","parent":"workspace","properties":{"PrimaryPart":{"$ref":"root"}}},
                {"id":"humanoid","class_name":"Humanoid","name":"Humanoid","parent":"character","properties":{"HipHeight":2,"RigType":1}},
                part("root", "HumanoidRootPart", 3.0, [2., 2., 1.]),
                part("lt", "LowerTorso", 2.0, [2., 0.4, 1.]),
                part("ut", "UpperTorso", 2.8, [2., 1.6, 1.]),
                part("head", "Head", 4.2, [1.2, 1.2, 1.2]),
                part("cp", "CollisionPart", 3.0, [1., 1., 1.]),
                att("rootrig", "root", -1.0), att("ltroot", "lt", 0.0),
                att("ltwaist", "lt", 0.2), att("utwaist", "ut", -0.6),
                att("utneck", "ut", 0.8), att("headneck", "head", -0.6),
                constraint("rootj", "AnimationConstraint", "lt", "rootrig", "ltroot"),
                constraint("rootb", "BallSocketConstraint", "lt", "rootrig", "ltroot"),
                constraint("waist", "AnimationConstraint", "ut", "ltwaist", "utwaist"),
                constraint("waistb", "BallSocketConstraint", "ut", "ltwaist", "utwaist"),
                constraint("neck", "AnimationConstraint", "head", "utneck", "headneck"),
                {"id":"weld","class_name":"Weld","name":"Weld","parent":"cp","received_creation_complete":true,"properties":{
                    "Enabled": true, "Part0": {"$ref":"cp"}, "Part1": {"$ref":"root"},
                    "C0": {"$cframe": {"position": [0., 0., 0.], "rotation_id": 2}}, "C1": {"$cframe": {"position": [0., 0., 0.], "rotation_id": 2}}}},
        ]});
        let view = fixture_shared_view(&snapshot);
        std::env::set_var("ROVE_TOLERATE_UNKNOWN_SETS", "1");
        let vm = Runtime::new_with_shared_world(snapshot, 32, &view);
        std::env::remove_var("ROVE_TOLERATE_UNKNOWN_SETS");
        let mut vm = vm.unwrap();
        let run = |vm: &mut Runtime, source: &str| -> Value {
            let reply = vm.execute_control(format!("local c=game.Players.LocalPlayer.Character; \
                local r,lt,ut,h,cp=c.HumanoidRootPart,c.LowerTorso,c.UpperTorso,c.Head,c.CollisionPart; \
                local function p(x) return string.format('%.2f,%.2f,%.2f', x.Position.X, x.Position.Y, x.Position.Z) end; {source}"), 50).unwrap();
            assert!(reply["ok"] == true && reply["task_errors"].as_array().is_none_or(Vec::is_empty), "{reply}");
            reply["values"].clone()
        };
        assert_eq!(run(&mut vm, "return ut.AssemblyRootPart.Name, h.AssemblyRootPart.Name, cp.AssemblyRootPart.Name, #r:GetConnectedParts(true)"),
            json!(["HumanoidRootPart", "HumanoidRootPart", "HumanoidRootPart", 5.0]));
        // CFrame: the whole assembly.
        assert_eq!(run(&mut vm, "r.CFrame = r.CFrame + Vector3.new(12, 0, 0) return p(r), p(lt), p(ut), p(h), p(cp)"),
            json!(["12.00,3.00,0.00", "12.00,2.00,0.00", "12.00,2.80,0.00", "12.00,4.20,0.00", "12.00,3.00,0.00"]));
        let intents = vm.take_movement_intents();
        assert!(intents.iter().any(|i| i["kind"] == "PivotTo" && i["root_id"] == "root"), "{intents:?}");
        assert!(intents.iter().all(|i| i["kind"] != "OwnedPartCFrame"), "only the root's pose goes out: {intents:?}");
        // Position: the body is carried, the welded part stays.
        assert_eq!(run(&mut vm, "r.Position = r.Position + Vector3.new(0, 0, 12) return p(r), p(lt), p(ut), p(h), p(cp)"),
            json!(["12.00,3.00,12.00", "12.00,2.00,12.00", "12.00,2.80,12.00", "12.00,4.20,12.00", "12.00,3.00,0.00"]));
        // Held by socket joints alone, a part takes neither (real 0.751 client,
        // 24 Dec 2026, probes phys3 and phys5).
        assert_eq!(run(&mut vm, "ut.Position = ut.Position + Vector3.new(5, 0, 0) h.CFrame = h.CFrame + Vector3.new(0, 9, 0) return p(r), p(lt), p(ut), p(h)"),
            json!(["12.00,3.00,12.00", "12.00,2.00,12.00", "12.00,2.80,12.00", "12.00,4.20,12.00"]));
        // Not kinematic: no longer one assembly.
        assert_eq!(run(&mut vm, "c.LowerTorso.rootj.IsKinematic = false return lt.AssemblyRootPart ~= r, #r:GetConnectedParts(true)"),
            json!([true, 2.0]));
    }

    #[test]
    fn movement_backpressure_preserves_commands_until_physics_drains_them() {
        let snapshot = json!({"version":1,"sequence":0,
        "services":{"Workspace":"workspace"},"nodes":[
            {"id":"game","class_name":"DataModel","name":"Game","properties":{}},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}},
            {"id":"hum","class_name":"Humanoid","name":"Humanoid","parent":"workspace","properties":{}}
        ]});
        let view = fixture_shared_view(&snapshot);
        let mut vm = Runtime::new_with_shared_world(snapshot, 32, &view).unwrap();
        let queue = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..3 {
            let result = vm
                .execute_control(
                    "local h=workspace.Humanoid; for i=1,200 do h:Move(Vector3.new(1,0,0)) end"
                        .into(),
                    100,
                )
                .unwrap();
            successful(&result).unwrap();
            forward_movement_intents(&mut vm, &queue).unwrap();
        }
        assert_eq!(queue.lock().unwrap().len(), 512);
        // This call used to drain the VM before reporting an overflow error.
        forward_movement_intents(&mut vm, &queue).unwrap();
        assert_eq!(queue.lock().unwrap().len(), 512);
        let mut observed = crate::movement_queue::take_batch(&mut queue.lock().unwrap());
        assert_eq!(observed.len(), 256);
        forward_movement_intents(&mut vm, &queue).unwrap();
        assert_eq!(queue.lock().unwrap().len(), 344);
        let next = crate::movement_queue::take_batch(&mut queue.lock().unwrap());
        assert_eq!(next.len(), 256);
        observed.extend(next);
        let last = crate::movement_queue::take_batch(&mut queue.lock().unwrap());
        assert_eq!(last.len(), 88);
        observed.extend(last);
        assert_eq!(observed.len(), 600);
        for (index, intent) in observed.iter().enumerate() {
            assert_eq!(intent["sequence"], index + 1);
            assert_eq!(intent["kind"], "Move");
        }
        assert!(vm.take_movement_intents().is_empty());
        assert!(queue.lock().unwrap().is_empty());
    }

    #[test]
    fn dashboard_closing_before_globals_never_published_ready() {
        let control = crate::dashboard::DashboardControl::new();
        let config = RuntimeConfig::interactive(32, control).unwrap();
        let engine = LiveRuntime::new(config, "no-world".into()).unwrap();
        let report = engine.finish();
        assert_eq!(report["ok"], true);
        assert_eq!(report["dashboard_ready_seen"], false);
        assert_eq!(report["initialized"], false);
    }

    #[test]
    #[cfg(feature = "rust-host")]
    fn teleport_settings_are_scoped_and_consumed_between_live_vms() {
        let config = RuntimeConfig::owned_fixture("").with_teleport_settings(TeleportSettings::default());
        let create = |config: &RuntimeConfig| {
            let mut snapshot: Value = serde_json::from_str(include_str!(
                "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
            )).unwrap();
            snapshot["initial_replication_complete"] = json!(true);
            config.create_vm(snapshot, None).unwrap()
        };
        let mut source = config.clone();
        source.bind_teleport_scope(7, 123);
        let mut vm = create(&source);
        let reply = vm.call(json!({"op":"execute","timeout_ms":500,"source":r#"
            local ts = game:GetService("TeleportService")
            ts:SetTeleportSetting("route",{level=4})
            local screen = Instance.new("ScreenGui")
            screen.Name = "Handoff"
            Instance.new("TextLabel", screen).Text = "Arriving"
            Instance.new("ObjectValue", screen)
            ts:SetTeleportGui(screen)
        "#})).unwrap();
        successful(&reply).unwrap();
        for (user, universe, expected) in [(7,123,4), (7,124,0), (8,123,0), (7,0,0)] {
            source.save_teleport_settings(&mut vm);
            let mut target = config.clone();
            target.bind_teleport_scope(user, universe);
            let mut next = create(&target);
            let reply = next.call(json!({"op":"execute","timeout_ms":500,"source":r#"
                local ts = game:GetService("TeleportService")
                local route = ts:GetTeleportSetting("route")
                local screen = ts:GetArrivingTeleportGui()
                assert(ts:GetTeleportGui() == nil)
                if screen then
                    assert(screen.Name == "Handoff" and screen.Parent == nil)
                    assert(#screen:GetChildren() == 1 and screen.TextLabel.Text == "Arriving")
                    assert(ts:GetArrivingTeleportGui() == screen)
                end
                return route and route.level or 0, screen ~= nil
            "#})).unwrap();
            successful(&reply).unwrap();
            assert_eq!(reply["values"][0].as_f64(), Some(expected as f64));
            assert_eq!(reply["values"][1], expected != 0);
            // An arriving screen isn't automatically the next outgoing one.
            if let Some(payload) = next.export_teleport_settings().unwrap() {
                assert!(payload.screen.is_none());
            }
            let empty = create(&source).export_teleport_settings().unwrap().unwrap();
            assert!(empty.settings.is_empty() && empty.screen.is_none());
        }
    }

    #[test]
    #[cfg(feature = "rust-host")]
    fn teleport_settings_are_scoped_without_masking_destination_provider() {
        use crate::rust_host::client_data::{Provider, Query};
        struct Arrival;
        impl Provider for Arrival {
            fn lookup(&self, query: Query<'_>) -> Option<Value> {
                (query.topic == "teleportArrival").then(|| json!({
                    "data":{"level":7},"settings":{"route":"destination"}
                }))
            }
        }
        let mut config = RuntimeConfig::owned_fixture("").with_teleport_settings(TeleportSettings::default());
        config.bind_teleport_scope(7, 123);
        let mut snapshot: Value = serde_json::from_str(include_str!(
            "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
        )).unwrap();
        snapshot["initial_replication_complete"] = json!(true);
        let mut source = config.create_vm(snapshot.clone(), None).unwrap();
        successful(&source.call(json!({"op":"execute","timeout_ms":500,"source":r#"
            local ts = game:GetService("TeleportService")
            ts:SetTeleportSetting("route","source")
            ts:SetTeleportSetting("volume",0.5)
        "#})).unwrap()).unwrap();
        config.save_teleport_settings(&mut source);
        let mut target = config.create_vm(snapshot, None).unwrap();
        target.set_client_data_provider(Some(Box::new(Arrival))).unwrap();
        let reply = target.call(json!({"op":"execute","timeout_ms":500,"source":r#"
            local ts = game:GetService("TeleportService")
            local data = ts:GetLocalPlayerTeleportData()
            return data and data.level, ts:GetTeleportSetting("route"), ts:GetTeleportSetting("volume")
        "#})).unwrap();
        successful(&reply).unwrap();
        assert_eq!(reply["values"], json!([7.0,"destination",0.5]));
    }

    #[test]
    #[cfg(feature = "rust-host")]
    fn teleport_settings_are_scoped_even_for_empty_arrivals() {
        let mut config = RuntimeConfig::owned_fixture("").with_teleport_settings(TeleportSettings::default());
        config.bind_teleport_scope(7, 123);
        let mut snapshot: Value = serde_json::from_str(include_str!(
            "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
        )).unwrap();
        snapshot["initial_replication_complete"] = json!(true);
        let mut source = config.create_vm(snapshot.clone(), None).unwrap();
        config.save_teleport_settings(&mut source);
        for expected in [1., 0.] {
            let mut next = config.create_vm(snapshot.clone(), None).unwrap();
            let reply = next.call(json!({"op":"execute","timeout_ms":500,"source":r#"
                _G.arrivals = 0
                game:GetService("TeleportService").LocalPlayerArrivedFromTeleport:Connect(function(gui,data)
                    assert(gui == nil and data == nil)
                    _G.arrivals += 1
                end)
            "#})).unwrap();
            successful(&reply).unwrap();
            for _ in 0..3 { next.step_frame().unwrap(); }
            let reply = next.call(json!({"op":"execute","timeout_ms":500,"source":"return _G.arrivals"})).unwrap();
            successful(&reply).unwrap();
            assert_eq!(reply["values"][0].as_f64(), Some(expected));
        }
    }

    #[test]
    #[cfg(feature = "rust-host")]
    fn dashboard_server_teleport_refusal_reaches_both_signals_once() {
        let control = crate::dashboard::DashboardControl::new();
        let config = RuntimeConfig::interactive(32, control.clone()).unwrap();
        let engine = LiveRuntime::new(config, "refusal-fixture".into()).unwrap();
        let mut snapshot: Value = serde_json::from_str(include_str!(
            "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
        )).unwrap();
        snapshot["initial_replication_complete"] = json!(true);
        engine.mailbox.push(Frame::Init(snapshot)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let wait = |stage: &str, done: &dyn Fn() -> bool| {
            while !done() {
                assert!(Instant::now() < deadline, "timed out waiting for {stage}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait("VM", &|| control.ready());
        control.execute(r#"
            local p = game:GetService("Players").LocalPlayer
            local ts = game:GetService("TeleportService")
            local counts = {0,0,0}
            p.OnTeleport:Connect(function(state, place)
                if state == Enum.TeleportState.Failed and place == 42 then counts[1] += 1 end
            end)
            ts.TeleportInitFailed:Connect(function(player, result, msg, place, options)
                if player == p and result == Enum.TeleportResult.GameFull and msg == "full"
                    and place == 42 and options:IsA("TeleportOptions") then counts[2] += 1 end
                if player == p and result == Enum.TeleportResult.Flooded
                    and place == 42 and options:IsA("TeleportOptions") then counts[3] += 1 end
            end)
            _G.readRefusal = function() return counts[1], counts[2], counts[3] end
            return "listening"
        "#.into()).unwrap();
        let observed = |values: Value| control.drain_events().iter().any(|e| {
            assert_ne!(e["reply"]["ok"], false, "fixture error: {}", e["reply"]["error"]);
            e["reply"]["values"] == values
                || e["reply"]["completed_jobs"].as_array().is_some_and(|jobs|
                    jobs.iter().any(|job| job["ok"] == true && job["values"] == values))
        });
        wait("listeners", &|| observed(json!(["listening"])));
        engine.teleport_failures.try_send(crate::session_control::TeleportFailure {
            place: 42, result: "GameFull", message: "full".into(),
        }).unwrap();
        control.execute("task.wait(); task.wait(); return _G.readRefusal()".into()).unwrap();
        wait("signals", &|| observed(json!([1.0,1.0,0.0])));
        let answer = crate::join_coordinator::JoinOutcome::Rejected {
            attempts: 1, http_status: 429, status: Some(6), message: None,
        };
        engine.teleport_failures.try_send(crate::session_control::TeleportFailure::from_answer(
            42, Ok(answer))).unwrap();
        control.execute("task.wait(); task.wait(); return _G.readRefusal()".into()).unwrap();
        wait("rate limit", &|| observed(json!([2.0,1.0,1.0])));
        // More than both the network channel and the host feedback queue.
        for _ in 0..72 {
            wait("VM feedback capacity", &|| engine.teleport_failures.capacity() > 0);
            engine.teleport_failures.try_send(crate::session_control::TeleportFailure {
                place: 42, result: "GameFull", message: "full".into(),
            }).unwrap();
        }
        control.execute("while select(1, _G.readRefusal()) < 74 do task.wait() end; task.wait(); return _G.readRefusal()".into()).unwrap();
        wait("burst", &|| observed(json!([74.0,73.0,1.0])));
        assert!(control.ready());
        assert_eq!(engine.finish()["ok"], true);
    }

    #[test]
    fn dashboard_commands_reach_the_live_vm_owner() {
        let control = crate::dashboard::DashboardControl::new();
        let config = RuntimeConfig::interactive(32, control.clone()).unwrap();
        let engine = LiveRuntime::new(config, "dashboard-fixture".into()).unwrap();
        let mut snapshot: Value = serde_json::from_str(include_str!(
            "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
        ))
        .unwrap();
        snapshot["initial_replication_complete"] = json!(true);
        engine.mailbox.push(Frame::Init(snapshot)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !control.ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(control.ready(), "live VM did not accept dashboard commands");
        control
            .execute("return 6*7, game:GetService('Players').LocalPlayer ~= nil".into())
            .unwrap();
        let mut observed = false;
        while !observed && Instant::now() < deadline {
            observed = control
                .drain_events()
                .iter()
                .any(|event| event["reply"]["values"] == json!([42.0, true]));
            std::thread::sleep(Duration::from_millis(5));
        }
        let report = engine.finish();
        assert!(observed, "dashboard job never completed: {report}");
        assert_eq!(report["dashboard_ready_seen"], true);
        assert_eq!(report["ok"], true, "{report}");
        assert!(!control.ready());
    }
    fn fixture_shared_view(snapshot: &Value) -> SharedProjectedWorldView {
        fixture_shared_store(&rove_client_core::world::WorldStore::from_snapshot(snapshot).unwrap())
    }
    fn fixture_shared_store(
        store: &rove_client_core::world::WorldStore,
    ) -> SharedProjectedWorldView {
        let schema = rove_client_core::schema::Schema {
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
        SharedWorldView::projected(store.view(), context)
    }
    #[test]
    fn compact_candidates_require_the_exact_create_record_and_cannot_lose_fallback_data() {
        let mut store = rove_client_core::world::WorldStore::from_snapshot(
            &json!({"version":1,"sequence":0,"nodes":[]}),
        )
        .unwrap();
        let full = json!({"version":1,"delta":true,"sequence":7,"actions":[
            {"sequence":7,"kind":"create","node":{"id":"p","class_name":"Part","name":"p","properties":{"Transparency":0.2}}}
        ]});
        store.apply_delta(&full).unwrap();
        let view = fixture_shared_store(&store);
        let mut header = full.clone();
        header["actions"][0]["node"]
            .as_object_mut()
            .unwrap()
            .remove("properties");
        assert!(compact_delta(&mut header.clone(), &view).is_err());
        let ids = vec!["p".into()];
        assert_eq!(
            compact_delta_with_candidates(&mut header.clone(), &view, &ids).unwrap(),
            1
        );
        let mut wrong_sequence = header.clone();
        wrong_sequence["actions"][0]["sequence"] = json!(6);
        assert!(compact_delta_with_candidates(&mut wrong_sequence, &view, &ids).is_err());
        let mut wrong_class = header.clone();
        wrong_class["actions"][0]["node"]["class_name"] = json!("Folder");
        assert!(compact_delta_with_candidates(&mut wrong_class, &view, &ids).is_err());
        assert!(
            compact_delta_with_candidates(&mut header.clone(), &view, &["missing".into()]).is_err()
        );
        assert!(compact_delta_with_candidates(
            &mut header.clone(),
            &view,
            &["p".into(), "p".into()]
        )
        .is_err());
        assert!(compact_delta_with_candidates(&mut full.clone(), &view, &ids).is_err());
        compact_delta_with_candidates(&mut header, &view, &ids).unwrap();
        assert_eq!(header["actions"][0]["node"]["_rust_shared_node"], true);
    }
    #[test]
    fn compact_headers_keep_metadata_and_ordered_intermediate_create_values() {
        let raw = json!({"version":1,"sequence":5,"nodes":[
            {"id":"a","class_name":"Part","name":"a","properties":{"Transparency":0.9},
                "origins":{"Transparency":"received"},"property_revisions":{"Transparency":4}},
            {"id":"b","class_name":"Part","name":"b","properties":{"Transparency":0.2},
                "origins":{"Transparency":"received"},"property_revisions":{"Transparency":2},
                "attributes":{"score":7},"collection_tags":["tag"]}]});
        let view = fixture_shared_view(&raw);
        let mut snapshot = raw.clone();
        assert_eq!(compact_snapshot(&mut snapshot, &view).unwrap(), 2);
        assert!(snapshot["nodes"][1].get("properties").is_none());
        assert!(snapshot["nodes"][1].get("origins").is_none());
        assert_eq!(snapshot["nodes"][1]["attributes"], json!({"score":7}));
        assert_eq!(snapshot["nodes"][1]["collection_tags"], json!(["tag"]));
        let mut delta = json!({"sequence":5,"actions":[
            {"kind":"create","sequence":1,"node":{"id":"a","class_name":"Part","name":"a","properties":{"Transparency":0.1}}},
            {"kind":"create","sequence":2,"node":raw["nodes"][1]},
            {"kind":"set","sequence":3,"id":"a","fields":{"Transparency":0.9}},
            {"kind":"create","sequence":4,"node":{"id":"removed","class_name":"Part","name":"removed","properties":{}}},
            {"kind":"remove","sequence":5,"id":"removed"}]});
        assert_eq!(compact_delta(&mut delta, &view).unwrap(), 1);
        assert_eq!(
            delta["actions"][0]["node"]["properties"]["Transparency"],
            0.1
        );
        assert_eq!(delta["actions"][1]["node"]["_rust_shared_node"], true);
        assert!(delta["actions"][3]["node"]
            .get("_rust_shared_node")
            .is_none());
        delta["sequence"] = json!(6);
        assert!(compact_delta(&mut delta, &view).is_err());
    }
    #[test]
    fn shared_revisions_are_not_merged_and_have_a_separate_queue_bound() {
        let view = fixture_shared_view(&json!({"version":1,"nodes":[]}));
        let queue = Arc::new(Mailbox::default());
        let frame = || Frame::SharedDelta(json!({"sequence":1,"actions":[]}), view.clone());
        assert!(!mergeable(&frame(), &frame()));
        for _ in 0..SHARED_QUEUE_RECORDS {
            queue.push(frame()).unwrap();
        }
        let sender = queue.clone();
        let next = frame();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            done_tx.send(sender.push(next)).unwrap();
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        let applied = queue.next().unwrap().unwrap().len();
        assert_eq!(
            applied,
            if cfg!(feature = "rust-host") {
                SHARED_QUEUE_RECORDS
            } else {
                1
            }
        );
        done_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap();
        thread.join().unwrap();
        queue.close();
        for _ in 0..SHARED_QUEUE_RECORDS + 1 - applied {
            assert_eq!(queue.next().unwrap().unwrap().len(), 1);
        }
        assert!(queue.next().unwrap().is_none());
    }
    #[test]
    fn packed_headers_preserve_values_and_backpressure_until_application_finishes() {
        let view = fixture_shared_view(&json!({"version":1,"sequence":1,"nodes":[]}));
        let value = json!({"version":1,"delta":true,"sequence":1,"actions":[],
            "text":"héllo\n\u{0000}".repeat(LARGE_SHARED_BYTES / 4),
            "values":[-0.0,1.2345678901234567,u64::MAX,null,{"nested":[true,false]}]});
        for initialization in [false, true] {
            let frame = if initialization {
                Frame::SharedInit(value.clone(), view.clone())
            } else {
                Frame::SharedDelta(value.clone(), view.clone())
            };
            let charge = frame.charge();
            let packed = frame.pack(charge).unwrap();
            assert!(matches!(&packed, Frame::PackedShared { .. }));
            assert_eq!(
                packed.charge(),
                charge,
                "packing must preserve conservative queue accounting"
            );
            let (initial, decoded, pinned) = packed.into_parts().unwrap();
            assert_eq!(initial, initialization);
            assert_eq!(decoded, value);
            assert_eq!(
                decoded["values"][0].as_f64().unwrap().to_bits(),
                (-0.0f64).to_bits()
            );
            assert_eq!(pinned.unwrap().sequence(), 1);
        }
        let queue = Arc::new(Mailbox::default());
        queue
            .push(Frame::SharedDelta(value.clone(), view.clone()))
            .unwrap();
        let waiter = queue.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            tx.send(waiter.wait_for_large_update()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(20)).is_err());
        let mut batch = queue.next().unwrap().unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(20)).is_err(),
            "popping a frame must not release the in-flight budget"
        );
        assert_eq!(batch.pop().unwrap().into_parts().unwrap().1, value);
        drop(BatchCompletion(&queue));
        rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
        worker.join().unwrap();
        queue.push(Frame::SharedDelta(value, view)).unwrap();
        let waiter = queue.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            tx.send(waiter.wait_for_large_update()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(20)).is_err());
        queue.close();
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap().is_err());
        worker.join().unwrap();
        assert_eq!(
            queue.next().unwrap().unwrap().len(),
            1,
            "close must preserve accepted frames"
        );
    }

    fn delta(sequence: u64) -> Frame {
        Frame::Delta(json!({"version":1,"delta":true,"sequence":sequence,
        "actions":[{"sequence":sequence,"kind":"set","id":"p","fields":{"Transparency":sequence}}]}))
    }
    #[test]
    fn batching_preserves_every_action_and_stops_at_session_boundaries() {
        let (Frame::Delta(value), count) = merge(vec![delta(1), delta(2), delta(3)]).unwrap()
        else {
            panic!()
        };
        assert_eq!(count, 3);
        assert_eq!(value["sequence"], 3);
        assert_eq!(
            value["actions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["sequence"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(merge(vec![delta(2), delta(1)]).is_err());
        let mut boundary = delta(2);
        if let Frame::Delta(value) = &mut boundary {
            value["local_player"] = json!("player");
        }
        assert!(merge(vec![delta(1), boundary]).is_err());
    }
    #[test]
    fn a_drain_waits_briefly_for_the_world_owners_next_delta_only_while_it_has_one() {
        let queue = std::sync::Arc::new(Mailbox::default());
        let view = fixture_shared_view(&json!({"version":1,"sequence":0,"nodes":[]}));
        let current = json!({"sequence":1,"actions":[]});
        // Nothing on its way: no wait, the frame runs.
        let start = Instant::now();
        assert!(!queue.next_shared_compatible_within(&current, Duration::from_millis(200)).unwrap());
        assert!(start.elapsed() < Duration::from_millis(100));
        // The world owner holds a message: the drain waits for its delta.
        queue.note_producer_backlog(true);
        let producer = {
            let queue = queue.clone();
            let view = view.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                queue.push(Frame::SharedDelta(json!({"sequence":2,"actions":[]}), view)).unwrap();
            })
        };
        assert!(queue.next_shared_compatible_within(&current, Duration::from_secs(5)).unwrap());
        producer.join().unwrap();
        queue.next().unwrap();
        // The owner went idle meanwhile: the wait ends at once.
        let idle = {
            let queue = queue.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                queue.note_producer_backlog(false);
            })
        };
        let start = Instant::now();
        assert!(!queue.next_shared_compatible_within(&current, Duration::from_secs(5)).unwrap());
        assert!(start.elapsed() < Duration::from_secs(2));
        idle.join().unwrap();
    }

    #[test]
    fn update_would_wait_reports_exactly_when_a_push_would_block() {
        let queue = Mailbox::default();
        assert!(!queue.update_would_wait());
        let view = fixture_shared_view(&json!({"version":1,"sequence":0,"nodes":[]}));
        for n in 0..SHARED_QUEUE_RECORDS {
            assert!(!queue.update_would_wait(), "room for shared record {n}");
            queue
                .push(Frame::SharedDelta(
                    json!({"sequence":n+1,"actions":[]}),
                    view.clone(),
                ))
                .unwrap();
        }
        // The shared bound is reached: the world owner must keep simulating instead.
        assert!(queue.update_would_wait());
        queue.next().unwrap();
        assert!(!queue.update_would_wait());
        while queue.next().unwrap().is_some_and(|batch| !batch.is_empty()) {}
        // A large shared frame in flight blocks the next update until released.
        queue
            .push(Frame::SharedDelta(
                json!({"large":"x".repeat(LARGE_SHARED_BYTES)}),
                view,
            ))
            .unwrap();
        assert!(queue.update_would_wait());
        queue.next().unwrap();
        assert!(queue.update_would_wait());
        queue.release_batch();
        assert!(!queue.update_would_wait());
        // Ordinary records use the larger record bound.
        for n in 0..8 {
            queue.push(delta(n + 10)).unwrap();
        }
        assert!(!queue.update_would_wait());
        queue.close();
        assert!(
            !queue.update_would_wait(),
            "a closed queue reports through push"
        );
    }
    #[test]
    fn mailbox_shutdown_releases_stream_waiters_and_rejects_late_requests() {
        for owner_failed in [false, true] {
            let queue = Mailbox::default();
            let now = Instant::now();
            let request = |timeout| queue.streams.request([0.; 3], 64., timeout, true, now);
            let sent = request(0.).unwrap();
            assert!(queue.streams.service(now, true, false, |_| false).is_some());
            let pending = request(5.).unwrap();
            assert!(!sent.done(now) && !pending.done(now));
            if owner_failed {
                queue.finish(true);
            } else {
                queue.close();
            }
            assert!(sent.done(now) && pending.done(now));
            assert!(!queue.streams.active());
            queue.streams.cancel_all();
            queue.streams.refresh_settings(Some(true), 128.);
            assert!(request(0.).is_none());
            assert!(queue.streams.service(now, true, false, |_| false).is_none());
        }
    }
    #[test]
    fn bounded_queue_closure_wakes_producers_and_preserves_queued_data() {
        let queue = Mailbox::default();
        queue.push(delta(1)).unwrap();
        queue.close();
        assert!(queue.push(delta(2)).is_err());
        assert_eq!(queue.next().unwrap().unwrap().len(), 1);
        assert!(queue.next().unwrap().is_none());
        assert!(queue
            .push(Frame::Delta(json!("x".repeat(MAX_RECORD_BYTES))))
            .is_err());
    }
    #[test]
    fn a_record_over_the_record_limit_still_reaches_the_vm_alone() {
        // Refusing one ("VM update exceeds bounded queue capacity") left the
        // VM's world without that update and failed every Adopt Me session.
        let queue = Arc::new(Mailbox::default());
        queue.push(delta(1)).unwrap();
        let sender = queue.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            done_tx
                .send(sender.push(Frame::Delta(json!("x".repeat(MAX_RECORD_BYTES)))))
                .unwrap();
        });
        // It waits for the queue to empty...
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        assert_eq!(queue.next().unwrap().unwrap().len(), 1);
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        thread.join().unwrap();
        // ...and is then queued alone: the next record waits for it.
        let sender = queue.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            done_tx.send(sender.push(delta(3))).unwrap();
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        let batch = queue.next().unwrap().unwrap();
        assert_eq!(batch.len(), 1);
        assert!(matches!(&batch[0], Frame::Delta(Value::String(text)) if text.len() == MAX_RECORD_BYTES));
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        thread.join().unwrap();
        queue.close();
        assert_eq!(queue.next().unwrap().unwrap().len(), 1);
        assert!(queue.next().unwrap().is_none());
    }
    #[test]
    fn a_world_update_over_the_record_limit_reaches_the_live_vms_scripts() {
        // An update of Adopt Me's world (over 70,000 instances) was estimated
        // at more than MAX_RECORD_BYTES and refused: the VM's world went
        // without it for the rest of the session, and the session ended with
        // "VM update exceeds bounded queue capacity". It is applied now.
        let control = crate::dashboard::DashboardControl::new();
        let config = RuntimeConfig::interactive(128, control.clone()).unwrap();
        let engine = LiveRuntime::new(config, "large-update-fixture".into()).unwrap();
        let mut snapshot: Value = serde_json::from_str(include_str!(
            "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
        ))
        .unwrap();
        snapshot["initial_replication_complete"] = json!(true);
        let first = snapshot["sequence"].as_u64().unwrap() + 1;
        engine.mailbox.push(Frame::Init(snapshot)).unwrap();
        let count = 20_000u64;
        let actions: Vec<Value> = (0..count)
            .map(|i| json!({"sequence":first + i,"kind":"create","node":{"id":format!("bulk-{i}"),
                "class_name":"Folder","name":"Bulk","parent":"scope:workspace","properties":{}}}))
            .collect();
        let delta = json!({"version":1,"delta":true,"sequence":first + count - 1,"actions":actions});
        assert!(Frame::Delta(delta.clone()).charge() > MAX_RECORD_BYTES);
        engine.mailbox.push(Frame::Delta(delta)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        while !control.ready() {
            assert!(Instant::now() < deadline, "the live VM never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        control
            .execute(r#"
                local function bulk()
                    local n = 0
                    for _, child in workspace:GetChildren() do
                        if child.Name == "Bulk" then n += 1 end
                    end
                    return n
                end
                local frames = 0
                while bulk() == 0 and frames < 6000 do frames += 1 task.wait() end
                return bulk()
            "#.into())
            .unwrap();
        let mut answer = None;
        while answer.is_none() && Instant::now() < deadline {
            for event in control.drain_events() {
                assert_ne!(event["reply"]["ok"], false, "fixture error: {}", event["reply"]["error"]);
                for job in event["reply"]["completed_jobs"].as_array().into_iter().flatten() {
                    if job["ok"] == true && job["values"].as_array().is_some_and(|v| !v.is_empty()) {
                        answer = Some(job["values"].clone());
                    }
                }
                if event["reply"]["values"].as_array().is_some_and(|v| !v.is_empty()) {
                    answer = Some(event["reply"]["values"].clone());
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let report = engine.finish();
        assert_eq!(answer, Some(json!([count as f64])), "{report}");
        assert_eq!(report["ok"], true, "{report}");
    }
    #[test]
    fn one_large_record_keeps_order_without_permitting_a_large_backlog() {
        let queue = Arc::new(Mailbox::default());
        queue
            .push(Frame::Delta(json!("x".repeat(QUEUE_BYTES))))
            .unwrap();
        let sender = queue.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            done_tx.send(sender.push(delta(2))).unwrap();
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        assert_eq!(queue.next().unwrap().unwrap().len(), 1);
        done_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap();
        thread.join().unwrap();
        queue.close();
        assert_eq!(queue.next().unwrap().unwrap().len(), 1);
        assert!(queue.next().unwrap().is_none());
        assert!(queue.finish(false).0 <= QUEUE_BYTES + 128);
    }
    #[test]
    fn full_queue_failure_releases_a_waiting_producer() {
        let queue = Arc::new(Mailbox::default());
        for i in 0..QUEUE_RECORDS {
            queue.push(delta(i as u64)).unwrap();
        }
        let sender = queue.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = sender.push(delta(1000));
            done_tx.send(result).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        assert_eq!(queue.finish(true).1, QUEUE_RECORDS);
        assert!(done_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .is_err());
        thread.join().unwrap();
    }
    #[test]
    fn late_session_binding_is_visible_to_luau_and_rejects_non_players() {
        let snapshot = json!({"version":1,"sequence":0,"services":{"Players":"players","Workspace":"workspace"},
            "nodes":[{"id":"game","class_name":"DataModel","name":"Game","properties":{}},
                {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{}},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}},
                {"id":"player","class_name":"Player","name":"Player","parent":"players","properties":{"UserId":42}}]});
        let mut vm = Runtime::new(snapshot, 32).unwrap();
        let source="local p=game:GetService('Players'); shared.changes=0; p:GetPropertyChangedSignal('LocalPlayer'):Connect(function() shared.changes+=1 end); return p.LocalPlayer==nil";
        assert_eq!(
            vm.execute_control(source.into(), 50).unwrap()["values"],
            json!([true])
        );
        let command = |binding: Value| {
            json!({"op":"update","timeout_ms":50,"delta":{
            "version":1,"delta":true,"sequence":0,"actions":[],"local_player":binding}})
        };
        successful(&vm.call(command(json!("player"))).unwrap()).unwrap();
        successful(&vm.call(command(json!("player"))).unwrap()).unwrap();
        assert_eq!(
            vm.execute_control(
                "return game:GetService('Players').LocalPlayer.UserId,shared.changes".into(),
                50
            )
            .unwrap()["values"],
            json!([42.0, 1.0])
        );
        assert_eq!(vm.call(command(json!("workspace"))).unwrap()["ok"], false);
        assert_eq!(vm.call(command(json!(7))).unwrap()["ok"], false);
        successful(&vm.call(command(Value::Null)).unwrap()).unwrap();
        assert_eq!(
            vm.execute_control(
                "return game:GetService('Players').LocalPlayer==nil,shared.changes".into(),
                50
            )
            .unwrap()["values"],
            json!([true, 2.0])
        );
    }

    #[test]
    fn real_luau_move_to_arrival_and_timeout_flow_through_prediction_and_feedback() {
        let snapshot = json!({"version":1,"sequence":1,"local_player":"1:2",
            "services":{"Players":"1:1","Workspace":"1:4"},"nodes":[
            {"id":"game","class_name":"DataModel","name":"Game","properties":{}},
            {"id":"1:1","class_name":"Players","name":"Players","parent":"game","properties":{}},
            {"id":"1:2","class_name":"Player","name":"Runner","parent":"1:1","properties":{"UserId":42,"Character":{"$ref":"1:3"}}},
            {"id":"1:3","class_name":"Model","name":"Runner","parent":"1:4","properties":{"PrimaryPart":{"$ref":"1:6"}}},
            {"id":"1:4","class_name":"Workspace","name":"Workspace","parent":"game","properties":{"Gravity":10}},
            {"id":"1:5","class_name":"Humanoid","name":"Humanoid","parent":"1:3","properties":{"WalkSpeed":16,"RootPart":{"$ref":"1:6"}}},
            {"id":"1:6","class_name":"Part","name":"HumanoidRootPart","parent":"1:3","received_creation_complete":true,"properties":{
                "CFrame":{"$cframe":{"position":[0,2,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                "Size":{"$vector3":[2,4,2]},"Anchored":false,"NetworkOwnerV3":7,"AssemblyRootPart":{"$ref":"1:6"}}}
        ]});
        let world = rove_client_core::world::WorldStore::from_snapshot(&snapshot).unwrap();
        let view = fixture_shared_view(&snapshot);
        let mut vm = Runtime::new_with_shared_world(snapshot, 32, &view).unwrap();
        let pending = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));
        let mut prediction = crate::live_physics::LocalPrediction::default();
        let parents = HashMap::from([("Part".into(), "BasePart".into())]);
        let result = vm.execute_control(
            "h=game:GetService('Players').LocalPlayer.Character.Humanoid; results={}; h.MoveToFinished:Connect(function(reached) table.insert(results,tostring(reached)) end); task.spawn(function() waited=h.MoveToFinished:Wait() end); h:MoveTo(Vector3.new(0,2,0))".into(),100).unwrap();
        successful(&result).unwrap();
        successful(&vm.poll_with_budget(100).unwrap()).unwrap();
        prediction.advance(&world.view(), &parents, "1:2", 42, 7, true,
            &vm.take_movement_intents(), 1.).unwrap().unwrap();
        pending.lock().unwrap().push(1, prediction.feedback().unwrap()).unwrap();
        assert!(deliver_physics_feedback(&mut vm, &pending, 1, &mut MotionWatch::default()).unwrap());
        successful(&vm.poll_with_budget(100).unwrap()).unwrap();
        let result = vm
            .execute_control("return table.concat(results,','),waited".into(), 100)
            .unwrap();
        assert_eq!(result["values"], json!(["true", true]));
        successful(
            &vm.execute_control("h:MoveTo(Vector3.new(1000,2,0))".into(), 100)
                .unwrap(),
        )
        .unwrap();
        prediction
            .advance(
                &world.view(),
                &parents,
                "1:2",
                42,
                7,
                true,
                &vm.take_movement_intents(),
                2.,
            )
            .unwrap()
            .unwrap();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 10.)
            .unwrap()
            .unwrap();
        let feedback = prediction.feedback().unwrap();
        assert_eq!(feedback["move_to_result"]["reached"], false);
        pending.lock().unwrap().push(1, feedback.clone()).unwrap();
        pending.lock().unwrap().push(1, feedback).unwrap();
        assert!(deliver_physics_feedback(&mut vm, &pending, 1, &mut MotionWatch::default()).unwrap());
        successful(&vm.poll_with_budget(100).unwrap()).unwrap();
        let result = vm
            .execute_control("return table.concat(results,',')".into(), 100)
            .unwrap();
        assert_eq!(result["values"], json!(["true,false"]));
        assert_eq!(prediction.report()["completed_move_to"], 1);
        assert_eq!(prediction.report()["expired_move_to"], 1);
        successful(&vm.execute_control("h:MoveTo(Vector3.new(1000,2,0))".into(),100).unwrap()).unwrap();
        prediction.advance(&world.view(), &parents, "1:2", 42, 7, true,
            &vm.take_movement_intents(), 11.).unwrap().unwrap();
        assert!(prediction.advance(&world.view(), &parents, "1:2", 42, 7, false,
            &[], 18.99).unwrap().is_none());
        assert!(prediction.feedback().is_none());
        assert!(prediction.advance(&world.view(), &parents, "1:2", 42, 7, false,
            &[], 19.).unwrap().is_none());
        let timeout = prediction.feedback().expect("timeout without a simulated body");
        assert!(timeout.get("engine_poses").is_none() && timeout.get("motion").is_none());
        pending.lock().unwrap().push(1, timeout).unwrap();
        let mut watch = MotionWatch::default();
        assert!(deliver_physics_feedback(&mut vm, &pending, 1, &mut watch).unwrap());
        assert!(watch.moving, "timeout must wake the VM even with no pose");
        prediction.advance(&world.view(), &parents, "1:2", 42, 7, false, &[], 19.1).unwrap();
        assert!(prediction.feedback().is_none());
        prediction.advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 19.2).unwrap().unwrap();
        pending.lock().unwrap().push(1, prediction.feedback().unwrap()).unwrap();
        assert!(deliver_physics_feedback(&mut vm, &pending, 1, &mut watch).unwrap());
        successful(&vm.poll_with_budget(100).unwrap()).unwrap();
        let result = vm.execute_control("return table.concat(results,',')".into(),100).unwrap();
        assert_eq!(result["values"], json!(["true,false,false"]));
        assert_eq!(prediction.report()["expired_move_to"], 2);
    }

    #[test]
    fn move_to_events_survive_pose_coalescing_and_respect_revision_and_character() {
        let mut queue = PhysicsFeedbackQueue::default();
        let observation = |humanoid: &str, sequence, reached| {
            json!({
                "humanoid_id":humanoid,"move_to_result":{"sequence":sequence,"reached":reached}
            })
        };
        queue.push(10, observation("old", 1, true)).unwrap();
        queue.push(11, observation("old", 2, false)).unwrap();
        queue.push(12, observation("old", 3, true)).unwrap();
        assert!(queue.take_ready(9).is_none());
        assert_eq!(
            queue.take_ready(10).unwrap()["move_to_finished"],
            json!([{"sequence":1,"reached":true}])
        );
        assert!(queue.take_ready(11).is_none());
        assert_eq!(
            queue.take_ready(12).unwrap()["move_to_finished"],
            json!([{"sequence":2,"reached":false},{"sequence":3,"reached":true}])
        );
        queue.push(12, observation("old", 3, true)).unwrap();
        assert!(queue
            .take_ready(12)
            .unwrap()
            .get("move_to_finished")
            .is_none());
        queue.push(13, observation("old", 4, true)).unwrap();
        queue.push(14, observation("new", 5, false)).unwrap();
        let feedback = queue.take_ready(14).unwrap();
        assert_eq!(feedback["humanoid_id"], "new");
        assert_eq!(
            feedback["move_to_finished"],
            json!([{"sequence":5,"reached":false}])
        );
        assert!(queue.move_to_events.is_empty());
    }

    #[test]
    fn move_to_event_backlog_is_bounded_and_overflow_preserves_accepted_results() {
        let mut queue = PhysicsFeedbackQueue::default();
        let observation = |sequence| {
            json!({"humanoid_id":"h",
            "move_to_result":{"sequence":sequence,"reached":true}})
        };
        for sequence in 1..=256 {
            queue.push(1, observation(sequence)).unwrap();
        }
        assert!(queue.push(1, observation(257)).is_err());
        assert_eq!(queue.move_to_cursor, 256);
        let results = queue.take_ready(1).unwrap();
        let results = results["move_to_finished"].as_array().unwrap();
        assert_eq!(results.len(), 256);
        for (index, event) in results.iter().enumerate() {
            assert_eq!(event["sequence"], index + 1);
        }
        queue.push(1, observation(257)).unwrap();
        assert_eq!(
            queue.take_ready(1).unwrap()["move_to_finished"],
            json!([{"sequence":257,"reached":true}])
        );
    }

    #[test]
    fn physics_feedback_does_not_starve_when_producer_stays_a_revision_ahead() {
        let mut queue = PhysicsFeedbackQueue::default();
        queue.push(10, json!({"x":10})).unwrap();
        for sequence in 11..100 {
            queue.push(sequence, json!({"x":sequence})).unwrap();
            assert_eq!(
                queue.take_ready(sequence - 1),
                Some(json!({"x":sequence - 1}))
            );
        }
        assert_eq!(queue.take_ready(99), Some(json!({"x":99})));
        assert!(queue.next.is_none() && queue.latest.is_none());
    }

    #[test]
    fn physics_feedback_coalesces_bounded_backlog_without_exposing_future_pose() {
        let mut queue = PhysicsFeedbackQueue::default();
        for sequence in 10..1000 {
            queue.push(sequence, json!({"x":sequence})).unwrap();
        }
        assert_eq!(queue.take_ready(9), None);
        assert_eq!(queue.take_ready(10), Some(json!({"x":10})));
        assert_eq!(queue.take_ready(998), None);
        assert_eq!(queue.take_ready(999), Some(json!({"x":999})));
        assert!(queue.next.is_none() && queue.latest.is_none());
        assert_eq!(queue.coalesced, 988);
    }

    #[test]
    fn physics_feedback_waits_for_received_revision_and_updates_real_luau_reads() {
        let mut snapshot = json!({"version":1,"sequence":10,"local_player":"player",
            "services":{"Players":"players","Workspace":"workspace"},
            "nodes":[{"id":"players","class_name":"Players","properties":{}},
                {"id":"workspace","class_name":"Workspace","properties":{}},
                {"id":"player","class_name":"Player","parent":"players","properties":{"Character":{"$ref":"character"}}},
                {"id":"character","class_name":"Model","parent":"workspace","properties":{"PrimaryPart":{"$ref":"root"}}},
                {"id":"humanoid","class_name":"Humanoid","name":"Humanoid","parent":"character","properties":{}},
                {"id":"root","class_name":"Part","name":"HumanoidRootPart","parent":"character","properties":{}}
        ]});
        for node in snapshot["nodes"].as_array_mut().unwrap() {
            if node.get("name").is_none() {
                node["name"] = node["class_name"].clone();
            }
        }
        let mut vm = Runtime::new(snapshot, 32).unwrap();
        let pending = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));
        pending.lock().unwrap().push(
            10,
            json!({"humanoid_id":"humanoid",
            "state":{"name":"Freefall","value":5},"running_speed":5,
            "motion":{"root_id":"root","linear_velocity":[3,-4,4]},
            "engine_poses":{"character_id":"character","root_id":"root","frames":[
                {"id":"root","cframe":{"$cframe":{"position":[10,6,20],"rotation":[1,0,0,0,1,0,0,0,1]}}}]}}),
        ).unwrap();
        assert!(!deliver_physics_feedback(&mut vm, &pending, 9, &mut MotionWatch::default()).unwrap());
        assert!(pending.lock().unwrap().next.is_some());
        assert!(deliver_physics_feedback(&mut vm, &pending, 10, &mut MotionWatch::default()).unwrap());
        assert!(!deliver_physics_feedback(&mut vm, &pending, 10, &mut MotionWatch::default()).unwrap());
        let result=vm.execute_control("local c=game:GetService('Players').LocalPlayer.Character; local v=c.HumanoidRootPart.AssemblyLinearVelocity; return c.Humanoid:GetState().Name,v.X,v.Y,v.Z,c.HumanoidRootPart.Position.Y".into(),50).unwrap();
        assert_eq!(result["values"], json!(["Freefall", 3., -4., 4., 6.]));
    }

    #[test]
    fn deliver_physics_feedback_counts_stale_character_and_foreign_root_as_non_fatal() {
        let mut snapshot = json!({"version":1,"sequence":10,"local_player":"player",
        "services":{"Players":"players","Workspace":"workspace"},
        "nodes":[
            {"id":"players","class_name":"Players","properties":{}},
            {"id":"workspace","class_name":"Workspace","properties":{}},
            {"id":"player","class_name":"Player","parent":"players","properties":{"Character":{"$ref":"char_new"}}},
            {"id":"char_new","class_name":"Model","parent":"workspace","properties":{"PrimaryPart":{"$ref":"root_new"}}},
            {"id":"hum_new","class_name":"Humanoid","name":"Humanoid","parent":"char_new","properties":{}},
            {"id":"root_new","class_name":"Part","name":"HumanoidRootPart","parent":"char_new","properties":{}},
            {"id":"char_old","class_name":"Model","parent":"workspace","properties":{"PrimaryPart":{"$ref":"root_old"}}},
            {"id":"hum_old","class_name":"Humanoid","name":"Humanoid","parent":"char_old","properties":{}},
            {"id":"root_old","class_name":"Part","name":"HumanoidRootPart","parent":"char_old","properties":{}}
        ]});
        for node in snapshot["nodes"].as_array_mut().unwrap() {
            if node.get("name").is_none() {
                node["name"] = node["class_name"].clone();
            }
        }
        let mut vm = Runtime::new(snapshot, 32).unwrap();
        let pending = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));

        // feedback_status == "stale_character" (old Humanoid no longer under LocalPlayer.Character)
        pending
            .lock()
            .unwrap()
            .push(
                10,
                json!({
                    "humanoid_id": "hum_old",
                    "running_speed": 8.0,
                    "motion": {"root_id": "root_old", "linear_velocity": [1, 0, 0]}
                }),
            )
            .unwrap();
        assert!(!deliver_physics_feedback(&mut vm, &pending, 10, &mut MotionWatch::default()).unwrap());
        assert_eq!(pending.lock().unwrap().stale_character, 1);

        // engine_pose_result.status == "stale_character" (valid current Humanoid, old character in engine_poses)
        pending.lock().unwrap().push(
            10,
            json!({
                "humanoid_id": "hum_new",
                "running_speed": 8.0,
                "engine_poses": {
                    "character_id": "char_old",
                    "root_id": "root_old",
                    "frames": [{
                        "id": "root_old",
                        "cframe": {"$cframe": {"position": [1, 2, 3], "rotation": [1,0,0,0,1,0,0,0,1]}}
                    }]
                }
            }),
        ).unwrap();
        assert!(!deliver_physics_feedback(&mut vm, &pending, 10, &mut MotionWatch::default()).unwrap());
        assert_eq!(pending.lock().unwrap().stale_character, 2);

        // engine_pose_result.status == "foreign_root" (current Character matches, root belongs to another model)
        pending.lock().unwrap().push(
            10,
            json!({
                "humanoid_id": "hum_new",
                "running_speed": 8.0,
                "engine_poses": {
                    "character_id": "char_new",
                    "root_id": "root_old",
                    "frames": [{
                        "id": "root_old",
                        "cframe": {"$cframe": {"position": [4, 5, 6], "rotation": [1,0,0,0,1,0,0,0,1]}}
                    }]
                }
            }),
        ).unwrap();
        assert!(!deliver_physics_feedback(&mut vm, &pending, 10, &mut MotionWatch::default()).unwrap());
        assert_eq!(pending.lock().unwrap().stale_character, 3);
    }

    #[test]
    fn fixture_native_vm_reports_real_monotonic_observations_and_fresh_invocations() {
        let make_response = || {
            let snapshot: Value = serde_json::from_str(include_str!(
                "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
            ))
            .unwrap();
            let mut runtime = Runtime::new(snapshot, 32).unwrap();
            let response = runtime
                .call(json!({"op":"execute","timeout_ms":50,"source":"return 7"}))
                .unwrap();
            runtime.close();
            response
        };
        let observer = SessionIntegrityObserver::new();
        let first = make_response();
        let second = make_response();
        for response in [&first, &second] {
            assert!(
                response["runtime_thread_integrity"]["checks"]
                    .as_u64()
                    .unwrap()
                    > 0
            );
            assert!(
                response["runtime_protected_integrity"]["constructions"]
                    .as_u64()
                    .unwrap()
                    > 0
            );
        }
        observer.observe_oneshot_response(&first);
        observer.observe_oneshot_response(&second);
        let report = observer.report();
        assert_eq!(report["observed_subset_available"], true);
        assert_eq!(report["wire_status_available"], true);
        assert_eq!(observer.wire_status(), Ok(0));
        assert_eq!(report["oneshot_worker_invocations"], 2);
        assert_eq!(
            report["script_thread_checks"],
            first["runtime_thread_integrity"]["checks"]
                .as_u64()
                .unwrap()
                + second["runtime_thread_integrity"]["checks"]
                    .as_u64()
                    .unwrap()
        );
        assert_eq!(
            report["protected_string_constructions"],
            first["runtime_protected_integrity"]["constructions"]
                .as_u64()
                .unwrap()
                + second["runtime_protected_integrity"]["constructions"]
                    .as_u64()
                    .unwrap()
        );
    }

    #[test]
    fn uncontended_large_shared_frame_skips_re_serialization_while_contended_packs() {
        let view = fixture_shared_view(&json!({"version":1,"sequence":1,"nodes":[]}));
        let large_delta = json!({
            "version": 1,
            "delta": true,
            "sequence": 1,
            "actions": [],
            "blob": "z".repeat(LARGE_SHARED_BYTES),
        });
        let queue = Mailbox::default();
        queue
            .push(Frame::SharedDelta(large_delta.clone(), view.clone()))
            .unwrap();
        assert!(matches!(
            &queue.state.lock().unwrap().records.front().unwrap().frame,
            Frame::SharedDelta(..)
        ));

        // While the first large frame is still queued, a second large frame
        // compacts to `PackedShared` so queued backlog maps do not accumulate.
        queue
            .push(Frame::SharedDelta(large_delta.clone(), view))
            .unwrap();
        assert!(matches!(
            &queue.state.lock().unwrap().records[1].frame,
            Frame::PackedShared { .. }
        ));

        // Large shared frames never batch together across `next()`.
        let first_batch = queue.next().unwrap().unwrap();
        assert_eq!(first_batch.len(), 1);
        assert!(matches!(&first_batch[0], Frame::SharedDelta(..)));
        drop(BatchCompletion(&queue));

        let second_batch = queue.next().unwrap().unwrap();
        assert_eq!(second_batch.len(), 1);
        assert!(matches!(&second_batch[0], Frame::PackedShared { .. }));
        assert_eq!(
            second_batch
                .into_iter()
                .next()
                .unwrap()
                .into_parts()
                .unwrap()
                .1,
            large_delta
        );
    }

    #[test]
    fn mailbox_shrinks_vecdeque_capacity_after_burst_drains() {
        let queue = Mailbox::default();
        for i in 0..QUEUE_RECORDS {
            queue.push(delta(i as u64 + 1)).unwrap();
        }
        assert!(queue.state.lock().unwrap().records.capacity() >= QUEUE_RECORDS);
        while !queue.state.lock().unwrap().records.is_empty() {
            let batch = queue.next().unwrap().unwrap();
            assert!(!batch.is_empty());
        }
        assert!(
            queue.state.lock().unwrap().records.capacity() <= MAILBOX_SHRINK_MIN_CAPACITY,
            "mailbox VecDeque must release burst capacity once drained"
        );
    }

    #[test]
    fn iterative_estimated_bytes_matches_recursive_reference_across_depths() {
        fn recursive_ref(value: &Value) -> usize {
            128 + match value {
                Value::String(v) => v.len(),
                Value::Array(v) => v.iter().map(recursive_ref).sum(),
                Value::Object(v) => v.iter().map(|(k, v)| k.len() + 64 + recursive_ref(v)).sum(),
                _ => 0,
            }
        }

        let mut deep =
            json!({"leaf": "payload", "nums": [1, 2, 3], "empty_arr": [], "empty_obj": {}});
        for level in 0..24 {
            deep = json!({ format!("lvl_{level}"): [deep, null, true, "ok"] });
        }
        for sample in [
            json!(null),
            json!(false),
            json!(42),
            json!("hello world"),
            json!([]),
            json!({}),
            deep,
        ] {
            assert_eq!(estimated_bytes(&sample), recursive_ref(&sample));
        }
    }

    #[cfg(feature = "rust-host")]
    #[test]
    fn remote_physics_poses_update_live_players_and_parts_without_overwriting_local_pins() {
        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let snapshot = json!({
            "version": 1,
            "sequence": 5,
            "local_player": "1:2",
            "services": {"Players": "1:1", "Workspace": "1:4"},
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "Game", "properties": {}},
                {"id": "1:1", "class_name": "Players", "name": "Players", "parent": "game", "properties": {}},
                {"id": "1:2", "class_name": "Player", "name": "Me", "parent": "1:1", "properties": {"UserId": 10, "Character": {"$ref": "1:3"}}},
                {"id": "1:3", "class_name": "Model", "name": "Me", "parent": "1:4", "properties": {"PrimaryPart": {"$ref": "1:6"}}},
                {"id": "1:4", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {"Gravity": 196.2}},
                {"id": "1:5", "class_name": "Humanoid", "name": "Humanoid", "parent": "1:3", "properties": {}},
                {"id": "1:6", "class_name": "Part", "name": "HumanoidRootPart", "parent": "1:3", "received_creation_complete": true, "properties": {
                    "CFrame": {"$cframe": {"position": [0.0, 4.0, 0.0], "rotation": identity}},
                    "Size": {"$vector3": [2.0, 2.0, 1.0]},
                    "Anchored": false
                }},
                {"id": "1:10", "class_name": "Player", "name": "Other", "parent": "1:1", "properties": {"UserId": 20, "Character": {"$ref": "1:11"}}},
                {"id": "1:11", "class_name": "Model", "name": "Other", "parent": "1:4", "properties": {"PrimaryPart": {"$ref": "1:13"}}},
                {"id": "1:12", "class_name": "Humanoid", "name": "Humanoid", "parent": "1:11", "properties": {}},
                {"id": "1:13", "class_name": "Part", "name": "HumanoidRootPart", "parent": "1:11", "received_creation_complete": true, "properties": {
                    "CFrame": {"$cframe": {"position": [10.0, 4.0, 0.0], "rotation": identity}},
                    "Size": {"$vector3": [2.0, 2.0, 1.0]},
                    "Anchored": false
                }},
                {"id": "1:14", "class_name": "Part", "name": "Head", "parent": "1:11", "received_creation_complete": true, "properties": {
                    "CFrame": {"$cframe": {"position": [10.0, 5.5, 0.0], "rotation": identity}},
                    "Size": {"$vector3": [1.0, 1.0, 1.0]},
                    "Anchored": false
                }},
                {"id": "1:20", "class_name": "Part", "name": "Crate", "parent": "1:4", "received_creation_complete": true, "properties": {
                    "CFrame": {"$cframe": {"position": [-5.0, 2.0, 0.0], "rotation": identity}},
                    "Size": {"$vector3": [4.0, 4.0, 4.0]},
                    "Anchored": false
                }}
            ]
        });
        let view = fixture_shared_view(&snapshot);
        let mut vm = Runtime::new_with_shared_world(snapshot, 32, &view).unwrap();
        let pending = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));

        // Coalesce two consecutive 60Hz poses for Other + one for Crate + one for own root (ignored).
        pending.lock().unwrap().push_remote_poses(vec![
            RemotePhysicsPoseUpdate {
                id: "1:13".into(),
                position: [50.0, 8.0, -20.0],
                rotation: identity,
                linear_velocity: [8.0, 0.0, -4.0],
                angular_velocity: [0.0, 0.0, 0.0],
                reference_id: None,
            },
            RemotePhysicsPoseUpdate {
                id: "1:13".into(),
                position: [120.0, 10.0, -40.0],
                rotation: identity,
                linear_velocity: [16.0, 0.0, -8.0],
                angular_velocity: [0.0, 1.5, 0.0],
                reference_id: None,
            },
            RemotePhysicsPoseUpdate {
                id: "1:20".into(),
                position: [30.0, 6.0, 15.0],
                rotation: identity,
                linear_velocity: [0.0, -10.0, 0.0],
                angular_velocity: [0.0, 0.0, 0.0],
                reference_id: None,
            },
            RemotePhysicsPoseUpdate {
                id: "1:6".into(),
                position: [999.0, 999.0, 999.0],
                rotation: identity,
                linear_velocity: [0.0; 3],
                angular_velocity: [0.0; 3],
                reference_id: None,
            },
        ]);
        assert_eq!(pending.lock().unwrap().remote_poses_coalesced, 1);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 2);

        let res = vm
            .execute_control(
                r#"
            local Players = game:GetService("Players")
            local me = Players.LocalPlayer
            local other = Players.Other
            local hrp = other.Character.HumanoidRootPart
            local head = other.Character.Head
            local vel = hrp.AssemblyLinearVelocity
            -- Teleport ourselves to otherPlayer's live position:
            me.Character.HumanoidRootPart.CFrame = hrp.CFrame
            return me.Character.HumanoidRootPart.Position.X,
                   me.Character.HumanoidRootPart.Position.Z,
                   head.Position.X,
                   head.Position.Y,
                   vel.X,
                   workspace.Crate.Position.X
            "#
                .into(),
                100,
            )
            .unwrap();
        assert_eq!(
            res["values"],
            json!([120.0, -40.0, 120.0, 11.5, 16.0, 30.0])
        );

        // Second live update continues advancing untouched remote player at 60Hz:
        pending
            .lock()
            .unwrap()
            .push_remote_poses(vec![RemotePhysicsPoseUpdate {
                id: "1:13".into(),
                position: [140.0, 10.0, -50.0],
                rotation: identity,
                linear_velocity: [16.0, 0.0, -8.0],
                angular_velocity: [0.0, 0.0, 0.0],
                reference_id: None,
            }]);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 1);
        let res2 = vm
            .execute_control(
                "local c = game:GetService('Players').Other.Character; return c.HumanoidRootPart.Position.X, c.Head.Position.X, c:GetPivot().Position.Z".into(),
                100,
            )
            .unwrap();
        assert_eq!(res2["values"], json!([140.0, 140.0, -50.0]));

        // Now user script "brings" Other to a local position via PivotTo (+ zeroes velocity):
        successful(
            &vm.execute_control(
                "local c = game:GetService('Players').Other.Character; c.HumanoidRootPart.AssemblyLinearVelocity = Vector3.zero; c:PivotTo(CFrame.new(5, 4, 5))".into(),
                100,
            )
            .unwrap(),
        )
        .unwrap();
        // Subsequent server ID_PHYSICS must NOT overwrite the brought character:
        pending
            .lock()
            .unwrap()
            .push_remote_poses(vec![RemotePhysicsPoseUpdate {
                id: "1:13".into(),
                position: [300.0, 10.0, -90.0],
                rotation: identity,
                linear_velocity: [16.0, 0.0, 0.0],
                angular_velocity: [0.0, 0.0, 0.0],
                reference_id: None,
            }]);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 0);
        let res3 = vm
            .execute_control(
                "local c = game:GetService('Players').Other.Character; return c.HumanoidRootPart.Position.X, c.HumanoidRootPart.Position.Z".into(),
                100,
            )
            .unwrap();
        assert_eq!(res3["values"], json!([5.0, 5.0]));
    }

    #[cfg(feature = "rust-host")]
    #[test]
    fn a_moving_server_part_keeps_following_the_server_after_a_local_write_to_another_property() {
        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let snapshot = json!({
            "version": 1,
            "sequence": 5,
            "services": {"Workspace": "1:4"},
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "Game", "properties": {}},
                {"id": "1:4", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {"Gravity": 196.2}},
                {"id": "1:30", "class_name": "Model", "name": "Npc", "parent": "1:4", "properties": {}},
                {"id": "1:31", "class_name": "Humanoid", "name": "Humanoid", "parent": "1:30", "properties": {}},
                {"id": "1:32", "class_name": "Part", "name": "HumanoidRootPart", "parent": "1:30", "received_creation_complete": true, "properties": {
                    "CFrame": {"$cframe": {"position": [0.0, 4.0, 0.0], "rotation": identity}},
                    "Size": {"$vector3": [2.0, 2.0, 1.0]},
                    "Anchored": false
                }}
            ]
        });
        let view = fixture_shared_view(&snapshot);
        let mut vm = Runtime::new_with_shared_world(snapshot, 32, &view).unwrap();
        let pending = Arc::new(Mutex::new(PhysicsFeedbackQueue::default()));
        let pose = |x: f64, vx: f64| RemotePhysicsPoseUpdate {
            id: "1:32".into(),
            position: [x, 4.0, 0.0],
            rotation: identity,
            linear_velocity: [vx, 0.0, 0.0],
            angular_velocity: [0.0; 3],
            reference_id: None,
        };
        // Walking at 24 studs/s; a game script then turns off its collisions.
        pending.lock().unwrap().push_remote_poses(vec![pose(10.0, 24.0)]);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 1);
        // Each control script is one statement; its budget is wall-clock time,
        // which a stalled test process (a loaded machine) ran out of at 100 ms.
        const BUDGET_MS: u32 = 2000;
        successful(&vm.execute_control("workspace.Npc.HumanoidRootPart.CanCollide = false".into(), BUDGET_MS).unwrap()).unwrap();
        // The next pose comes after a gap (0.3 s here) and must still apply.
        std::thread::sleep(std::time::Duration::from_millis(300));
        pending.lock().unwrap().push_remote_poses(vec![pose(17.2, 24.0)]);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 1);
        // The same for a part standing still when the write came.
        pending.lock().unwrap().push_remote_poses(vec![pose(17.2, 0.0)]);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 1);
        successful(&vm.execute_control("workspace.Npc.HumanoidRootPart.Transparency = 0.5".into(), BUDGET_MS).unwrap()).unwrap();
        pending.lock().unwrap().push_remote_poses(vec![pose(30.0, 24.0)]);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 1);
        let res = vm
            .execute_control("local p = workspace.Npc.HumanoidRootPart return p.Position.X, p.CanCollide, p.Transparency".into(), BUDGET_MS)
            .unwrap();
        assert_eq!(res["values"], json!([30.0, false, 0.5]));
        // A local move of the part itself still holds (the pin rule above is unchanged).
        successful(&vm.execute_control("workspace.Npc.HumanoidRootPart.CFrame = CFrame.new(-50, 4, 0)".into(), BUDGET_MS).unwrap()).unwrap();
        pending.lock().unwrap().push_remote_poses(vec![pose(40.0, 0.0)]);
        assert_eq!(deliver_remote_physics_poses(&mut vm, &pending).unwrap(), 0);
    }
}
