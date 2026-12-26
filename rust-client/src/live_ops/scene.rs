//! Live `scene.*` requests: the live 3D view's scene stream (features wave
//! C, C2; ~/relcheck/features/wave-c-arch.md section 4.2). A viewer
//! subscribes, then pulls RSC1 frames (crate::scene_format): the first
//! snapshot in parts (`more`), then what changed, culled by distance around
//! the character, the camera or a fly point, within a byte budget. Every
//! frame is delivered exactly once over a lossy RPC (see
//! rust_host::live_scene). Meshes come through `scene.asset`: fetched off
//! the owner thread from the session's own asset backend (the account's,
//! the same delivery service the real client downloads them from), decoded
//! by the engine's mesh reader and sent as RSM1 blobs.
//!
//! Verbs:
//! - `subscribe {radius 64-2048 (384), max_parts 500-20000 (6000), focus
//!   "character"|"camera"|{"position":[x,y,z]}, include [..]}` → `{sub, gen,
//!   format, radius, max_parts, max_bytes}`; at most two per worker (a third
//!   replaces the oldest).
//! - `pull {sub, ack, max_bytes 16 KiB-2 MiB (512 KiB)}` → `{frame (base64),
//!   cursor, more, gen, stats}`.
//! - `focus {sub, focus, radius?}`, `unsubscribe {sub}` → `{}`.
//! - `asset {kind:"mesh", id}` → `{state:"pending", retry_ms}` |
//!   `{state:"ready", mesh (base64 RSM1), vertices, triangles}` |
//!   `{state:"failed", error}`; only ids a live subscription has sent.
//! - `stats` → `{subs, cache_meshes, cache_bytes, ...}`.
//!
//! Nothing is pushed as an event: frames are pulled, so a busy scene never
//! crowds the console out of the session's event stream. `tick` expires
//! subscriptions 30 s after their last pull and spends a little of each
//! frame finding parts while the first snapshot is still being built.
use super::Emit;
use crate::runtime_owner::Runtime;
use serde_json::Value;

/// Whether this build answers `scene.*` requests (reported by `live.status`).
#[cfg(feature = "rust-host")]
pub const CAPABLE: bool = true;
#[cfg(not(feature = "rust-host"))]
pub const CAPABLE: bool = false;

#[cfg(feature = "rust-host")]
pub use imp::State;

#[cfg(not(feature = "rust-host"))]
#[derive(Default)]
pub struct State {}

pub fn run(state: &mut State, vm: &mut Runtime, verb: &str, args: &Value, emit: Emit<'_>) -> Result<Value, String> {
    let _ = emit;
    #[cfg(feature = "rust-host")]
    {
        imp::run(state, vm, verb, args)
    }
    #[cfg(not(feature = "rust-host"))]
    {
        let _ = (state, vm, args);
        Err(format!("This Rove worker doesn't support scene.{verb} yet; update Rove and relaunch the client"))
    }
}

pub fn tick(state: &mut State, vm: &mut Runtime, emit: Emit<'_>) {
    let _ = emit;
    #[cfg(feature = "rust-host")]
    imp::tick(state, vm);
    #[cfg(not(feature = "rust-host"))]
    let _ = (state, vm);
}

pub fn reset(state: &mut State) {
    // A teleport or leaving: every view starts over in the next world, with
    // a new generation, so nothing from before can match after it.
    #[cfg(feature = "rust-host")]
    imp::reset(state);
    #[cfg(not(feature = "rust-host"))]
    let _ = state;
}

#[cfg(feature = "rust-host")]
mod imp {
    use super::meshes::{self, Cache};
    use crate::runtime_owner::Runtime;
    use crate::rust_host::live_scene::{Focus, Include, Settings, Tracker, View};
    use base64::Engine;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// The world's generation: `reset` (a teleport, leaving) moves it on.
    /// Process-wide and outside `State`, which `reset` rebuilds.
    static GENERATION: AtomicU32 = AtomicU32::new(1);
    static NEXT_SUB: AtomicU32 = AtomicU32::new(1);

    const MAX_SUBSCRIPTIONS: usize = 2;
    const EXPIRE: Duration = Duration::from_secs(30);
    const DEFAULT_MAX_BYTES: usize = 512 * 1024;
    const MIN_MAX_BYTES: usize = 16 * 1024;
    const MAX_MAX_BYTES: usize = 2 * 1024 * 1024;
    /// Owner-thread time a pull may spend (tracker refresh, then the frame).
    const REFRESH_BUDGET: Duration = Duration::from_millis(3);
    const BUILD_BUDGET: Duration = Duration::from_millis(4);
    /// While the first pass looks for parts, pulls give it more time.
    const DISCOVER_BUDGET: Duration = Duration::from_millis(8);
    /// And every frame gives it this much between pulls.
    const TICK_BUDGET: Duration = Duration::from_micros(1500);

    struct Sub {
        id: u32,
        view: View,
        created: Instant,
        last_pull: Instant,
        pulls: u64,
        bytes_sent: u64,
        build_ms: f64,
    }

    #[derive(Default)]
    pub struct State {
        subs: Vec<Sub>,
        tracker: Option<Tracker>,
        meshes: Option<Arc<Cache>>,
    }

    pub(super) fn generation() -> u32 {
        GENERATION.load(Ordering::Acquire)
    }

    /// CPU time this thread has used: a pull's own cost even on a busy
    /// machine, where wall time also counts the time it waited for a core.
    fn thread_cpu() -> Option<Duration> {
        #[cfg(unix)]
        {
            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: clock_gettime writes one timespec we own.
            if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0 {
                return Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32));
            }
        }
        None
    }

    fn finite(v: &Value) -> Option<f64> {
        v.as_f64().filter(|n| n.is_finite())
    }

    fn parse_focus(v: &Value) -> Result<Option<Focus>, String> {
        match v {
            Value::Null => Ok(None),
            Value::String(s) if s == "character" => Ok(Some(Focus::Character)),
            Value::String(s) if s == "camera" => Ok(Some(Focus::Camera)),
            Value::Object(o) => {
                let p = o.get("position").and_then(Value::as_array).filter(|a| a.len() == 3);
                let p = p.and_then(|a| Some([finite(&a[0])?, finite(&a[1])?, finite(&a[2])?]));
                match p {
                    Some(p) if p.iter().all(|v| v.abs() < 1.0e7) => Ok(Some(Focus::Point(p.map(|v| v as f32)))),
                    _ => Err("focus.position must be three finite numbers".into()),
                }
            }
            _ => Err(r#"focus must be "character", "camera" or {"position":[x,y,z]}"#.into()),
        }
    }

    fn parse_radius(v: &Value) -> Result<Option<f32>, String> {
        match v {
            Value::Null => Ok(None),
            v => finite(v).map(|r| Some(r.clamp(64.0, 2048.0) as f32)).ok_or_else(|| "radius must be a number of studs (64-2048)".into()),
        }
    }

    fn parse_include(v: &Value) -> Result<Include, String> {
        let Some(list) = v.as_array() else {
            return if v.is_null() { Ok(Include::default()) } else { Err("include must be a list".into()) };
        };
        let mut include = Include { parts: false, characters: false, lighting: false, camera: false };
        for item in list {
            match item.as_str() {
                Some("parts") => include.parts = true,
                Some("characters") => include.characters = true,
                Some("lighting") => include.lighting = true,
                Some("camera") => include.camera = true,
                _ => return Err(r#"include may hold "parts", "characters", "lighting" and "camera""#.into()),
            }
        }
        Ok(include)
    }

    fn sub_id(args: &Value) -> Result<u32, String> {
        args["sub"].as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| "A scene request needs its sub".into())
    }

    fn find<'a>(state: &'a mut State, args: &Value) -> Result<&'a mut Sub, String> {
        let id = sub_id(args)?;
        state.subs.iter_mut().find(|s| s.id == id).ok_or_else(|| "That view expired; subscribe again".into())
    }

    pub(super) fn run(state: &mut State, vm: &mut Runtime, verb: &str, args: &Value) -> Result<Value, String> {
        match verb {
            "subscribe" => {
                let radius = parse_radius(&args["radius"])?.unwrap_or(384.0);
                let max_parts = match &args["max_parts"] {
                    Value::Null => 6000,
                    v => v.as_u64().ok_or("max_parts must be a whole number (500-20000)")?.clamp(500, 20_000) as usize,
                };
                let focus = parse_focus(&args["focus"])?.unwrap_or(Focus::Character);
                let include = parse_include(&args["include"])?;
                if state.subs.len() >= MAX_SUBSCRIPTIONS {
                    // The oldest view gives way to the new one.
                    let oldest = state.subs.iter().enumerate().min_by_key(|(_, s)| s.created).map(|(i, _)| i).unwrap_or(0);
                    state.subs.remove(oldest);
                }
                let id = NEXT_SUB.fetch_add(1, Ordering::Relaxed);
                let now = Instant::now();
                state.subs.push(Sub {
                    id,
                    view: View::new(Settings { radius, max_parts, focus, include }),
                    created: now,
                    last_pull: now,
                    pulls: 0,
                    bytes_sent: 0,
                    build_ms: 0.0,
                });
                state.tracker.get_or_insert_with(Tracker::new);
                Ok(json!({
                    "sub": id,
                    "gen": generation(),
                    "format": crate::scene_format::VERSION,
                    "radius": radius,
                    "max_parts": max_parts,
                    "max_bytes": DEFAULT_MAX_BYTES,
                    "max_bytes_limit": MAX_MAX_BYTES,
                }))
            }
            "pull" => {
                let ack = match &args["ack"] {
                    Value::Null => 0,
                    v => v.as_u64().ok_or("ack must be the cursor of the last frame applied (0 = none)")?,
                };
                let max_bytes = match &args["max_bytes"] {
                    Value::Null => DEFAULT_MAX_BYTES,
                    v => (v.as_u64().ok_or("max_bytes must be a whole number")? as usize).clamp(MIN_MAX_BYTES, MAX_MAX_BYTES),
                };
                let generation = generation();
                let start = Instant::now();
                let cpu_start = thread_cpu();
                let tracker = state.tracker.get_or_insert_with(Tracker::new);
                let refresh = if tracker.complete() { REFRESH_BUDGET } else { DISCOVER_BUDGET };
                let id = sub_id(args)?;
                let sub = state.subs.iter_mut().find(|s| s.id == id).ok_or("That view expired; subscribe again")?;
                let mut refresh_ms = 0.0;
                let built = vm
                    .with_host_world(|_, world| {
                        let at = Instant::now();
                        tracker.refresh(world, refresh);
                        refresh_ms = at.elapsed().as_secs_f64() * 1000.0;
                        Ok(sub.view.pull(tracker, world, ack, max_bytes, generation, BUILD_BUDGET))
                    })?
                    .ok_or("The client closed")?;
                let build_ms = start.elapsed().as_secs_f64() * 1000.0;
                let cpu_ms = match (cpu_start, thread_cpu()) {
                    (Some(a), Some(b)) => b.saturating_sub(a).as_secs_f64() * 1000.0,
                    _ => build_ms,
                };
                sub.last_pull = Instant::now();
                sub.pulls += 1;
                sub.bytes_sent += built.bytes.len() as u64;
                sub.build_ms = build_ms;
                let pending = state.meshes.as_ref().map_or(0, |cache| cache.pending_of(sub.view.meshes.iter()));
                let s = built.stats;
                Ok(json!({
                    "frame": base64::engine::general_purpose::STANDARD.encode(&built.bytes),
                    "cursor": built.cursor,
                    "more": built.more,
                    "reset": built.reset,
                    "gen": generation,
                    "bytes": built.bytes.len(),
                    "stats": {
                        "in_view": s.in_view,
                        "total_parts": s.total_parts,
                        "culled": s.culled,
                        "over_budget": s.over_budget,
                        "characters": s.characters,
                        "records": s.records,
                        "meshes_pending": pending,
                        "discovering": s.discovering,
                        "lightweight": rove_client_core::lightweight::enabled(),
                        "build_ms": (build_ms * 100.0).round() / 100.0,
                        "refresh_ms": (refresh_ms * 100.0).round() / 100.0,
                        "cpu_ms": (cpu_ms * 100.0).round() / 100.0,
                    },
                }))
            }
            "focus" => {
                let focus = parse_focus(&args["focus"])?;
                let radius = parse_radius(&args["radius"])?;
                let sub = find(state, args)?;
                if let Some(focus) = focus {
                    sub.view.settings.focus = focus;
                }
                if let Some(radius) = radius {
                    sub.view.settings.radius = radius;
                }
                sub.last_pull = Instant::now();
                Ok(json!({}))
            }
            "unsubscribe" => {
                let id = sub_id(args)?;
                state.subs.retain(|s| s.id != id);
                if state.subs.is_empty() {
                    state.tracker = None;
                }
                Ok(json!({}))
            }
            "asset" => {
                if args["kind"].as_str() != Some("mesh") {
                    return Err(r#"scene.asset needs kind "mesh""#.into());
                }
                let id = args["id"].as_u64().filter(|id| *id > 0).ok_or("scene.asset needs a mesh asset id")?;
                if !state.subs.iter().any(|s| s.view.meshes.contains(&id)) {
                    return Err("That mesh isn't in a view of this client".into());
                }
                let cache = state.meshes.get_or_insert_with(|| Arc::new(Cache::new()));
                Ok(match cache.request(id, || vm.asset_backend()) {
                    meshes::Answer::Pending(retry) => json!({"state": "pending", "retry_ms": retry}),
                    meshes::Answer::Ready { base64, vertices, triangles } => {
                        json!({"state": "ready", "mesh": &*base64, "vertices": vertices, "triangles": triangles})
                    }
                    meshes::Answer::Failed(error) => json!({"state": "failed", "error": error}),
                })
            }
            "stats" => {
                let subs: Vec<Value> = state
                    .subs
                    .iter()
                    .map(|s| {
                        json!({
                            "sub": s.id,
                            "in_view": s.view.shown(),
                            "bytes_sent": s.bytes_sent,
                            "pulls": s.pulls,
                            "last_build_ms": (s.build_ms * 100.0).round() / 100.0,
                            "radius": s.view.settings.radius,
                            "max_parts": s.view.settings.max_parts,
                        })
                    })
                    .collect();
                let (cache_meshes, cache_bytes, fetches, failures) = state.meshes.as_ref().map_or((0, 0, 0, 0), |c| c.totals());
                let tracker = state.tracker.as_ref();
                Ok(json!({
                    "gen": generation(),
                    "subs": subs,
                    "cache_meshes": cache_meshes,
                    "cache_bytes": cache_bytes,
                    "mesh_fetches": fetches,
                    "mesh_failures": failures,
                    "tracked_parts": tracker.map_or(0, Tracker::part_count),
                    "tracker_complete": tracker.is_some_and(Tracker::complete),
                    "tracker_passes": tracker.map_or(0, |t| t.passes),
                    "last_refresh_us": tracker.map(|t| json!({
                        "characters": t.timing[0], "header_log": t.timing[1], "subtrees": t.timing[2], "sync_log": t.timing[3],
                        "mesh_children": t.timing[4], "pass": t.timing[5], "dirty": t.timing[6],
                        "header_ids": t.work[0], "subtrees_walked": t.work[1], "sync_entries": t.work[2], "settled": t.work[3],
                    })),
                    "settle_cost": tracker.map(|t| json!({
                        "pose_reads": t.reads[1], "pose_us_each": t.reads[0] as f64 / 1000.0 / t.reads[1].max(1) as f64,
                        "look_reads": t.reads[3], "look_us_each": t.reads[2] as f64 / 1000.0 / t.reads[3].max(1) as f64,
                        "pose_paths": crate::rust_host::live_scene::PATHS.with(|p| p.get()),
                        "differences": crate::rust_host::live_scene::DIFFERENCES.with(|d| d.borrow().clone()),
                    })),
                    "lightweight": rove_client_core::lightweight::enabled(),
                }))
            }
            _ => Err(format!("Unknown scene request: scene.{verb}")),
        }
    }

    pub(super) fn tick(state: &mut State, vm: &mut Runtime) {
        if state.subs.is_empty() {
            return;
        }
        let now = Instant::now();
        state.subs.retain(|s| now.duration_since(s.last_pull) < EXPIRE);
        if state.subs.is_empty() {
            state.tracker = None;
            return;
        }
        // The first snapshot: find parts between pulls too.
        if let Some(tracker) = state.tracker.as_mut().filter(|t| !t.complete()) {
            let _ = vm.with_host_world(|_, world| {
                tracker.discover(world, TICK_BUDGET);
                Ok(())
            });
        }
    }

    pub(super) fn reset(state: &mut State) {
        GENERATION.fetch_add(1, Ordering::AcqRel);
        if let Some(cache) = state.meshes.take() {
            cache.close();
        }
        // The subscriptions stay (a pull after the teleport starts the viewer
        // over with the new generation); what they showed and the world goes.
        state.tracker = None;
        for sub in &mut state.subs {
            sub.view.restart();
        }
    }
}

/// Meshes for the 3D view, fetched off the owner thread: at most two
/// threads, 40 delivery requests a minute per worker (up to 16 meshes each,
/// as Roblox's client batches them), decoded once into RSM1 and kept
/// (base64) in a 32 MiB LRU; failures are remembered for 10 minutes.
#[cfg(feature = "rust-host")]
pub(crate) mod meshes {
    use crate::animation_assets::{AnimationBackend, AssetError};
    use crate::scene_format::mesh as rsm;
    use base64::Engine;
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    pub(crate) const MAX_VERTICES: usize = 65_536;
    pub(crate) const MAX_BLOB: usize = 2 * 1024 * 1024;
    const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;
    const MAX_ENTRIES: usize = 8192;
    const MAX_QUEUE: usize = 1024;
    const THREADS: usize = 2;
    const BATCH: usize = 16;
    const PER_MINUTE: f64 = 40.0;
    const BURST: f64 = 10.0;
    const FAILURE_TTL: Duration = Duration::from_secs(600);
    const IDLE_EXIT: Duration = Duration::from_secs(20);

    pub(crate) enum Answer {
        Pending(u64),
        Ready { base64: Arc<str>, vertices: u32, triangles: u32 },
        Failed(String),
    }

    enum Entry {
        Waiting,
        Ready { base64: Arc<str>, vertices: u32, triangles: u32, used: u64 },
        Failed { error: String, at: Instant },
    }

    struct Inner {
        entries: HashMap<u64, Entry>,
        bytes: usize,
        queue: VecDeque<u64>,
        threads: usize,
        tokens: f64,
        refilled: Instant,
        clock: u64,
        closed: bool,
        fetches: u64,
        failures: u64,
    }

    pub(crate) struct Cache {
        inner: Mutex<Inner>,
        wake: Condvar,
    }

    /// A mesh blob from Roblox mesh bytes: decoded by the engine's reader
    /// (versions 1.00-5.00, first LOD), checked against the limits.
    pub(crate) fn blob(raw: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
        // Text meshes (versions 1.00 and 1.01) saved with Windows line
        // endings: the decoder reads "version 1.00\r" as an unknown version
        // (10 of 180 meshes in Natural Disaster Survival, 26 Dec 2026). A text
        // mesh is numbers, brackets and commas, so the carriage returns go.
        let unix;
        let raw = if raw.starts_with(b"version 1.0") && raw.contains(&b'\r') {
            unix = raw.iter().copied().filter(|b| *b != b'\r').collect::<Vec<u8>>();
            &unix[..]
        } else {
            raw
        };
        // The mesh file's first line ("version 6.00"), to say which format a
        // refused mesh is in.
        let header = raw
            .split(|b| *b == b'\n')
            .next()
            .filter(|line| line.starts_with(b"version ") && line.len() <= 16)
            .and_then(|line| std::str::from_utf8(line).ok())
            .map(|line| line.trim().to_owned());
        let decoded = crate::render_assets::decode_mesh(raw).map_err(|error| match error {
            crate::render_assets::RenderAssetError::InvalidAsset(why) => match &header {
                Some(version) => format!("Rove can't read this mesh ({why}: {version})"),
                None => format!("Rove can't read this mesh ({why})"),
            },
            crate::render_assets::RenderAssetError::TooLarge => "This mesh is too large to show".to_owned(),
            other => format!("Rove can't read this mesh ({other})"),
        })?;
        let n = decoded.positions.len() / 3;
        if n > MAX_VERTICES {
            return Err("This mesh is too large to show".into());
        }
        let positions: Vec<[f32; 3]> = decoded.positions.chunks_exact(3).map(|p| [p[0] as f32, p[1] as f32, p[2] as f32]).collect();
        let normals: Vec<[f32; 3]> = if decoded.normals.len() == n * 3 {
            decoded.normals.chunks_exact(3).map(|p| [p[0] as f32, p[1] as f32, p[2] as f32]).collect()
        } else {
            Vec::new()
        };
        let uvs: Vec<[f32; 2]> = if decoded.uv.len() == n * 2 {
            decoded.uv.chunks_exact(2).map(|p| [p[0] as f32, p[1] as f32]).collect()
        } else {
            Vec::new()
        };
        let mesh = rsm::Mesh { positions, normals, uvs, indices: decoded.indices.to_vec() };
        let triangles = mesh.triangles() as u32;
        let bytes = rsm::encode(&mesh).map_err(|e| format!("Rove can't read this mesh ({e})"))?;
        if bytes.len() > MAX_BLOB {
            return Err("This mesh is too large to show".into());
        }
        Ok((bytes, n as u32, triangles))
    }

    fn sentence(error: &AssetError) -> String {
        match error {
            AssetError::Http(status) => format!("Roblox didn't deliver this mesh (HTTP {status})"),
            AssetError::AuthenticationRequired => "Meshes need a signed-in client".into(),
            AssetError::Challenge => "Roblox asked this account for a challenge; meshes are paused".into(),
            AssetError::TooLarge => "This mesh is too large to show".into(),
            AssetError::InvalidDelivery => "Roblox has no file for this mesh".into(),
            other => format!("Couldn't download this mesh ({other})"),
        }
    }

    impl Cache {
        pub(crate) fn new() -> Self {
            Cache {
                inner: Mutex::new(Inner {
                    entries: HashMap::new(),
                    bytes: 0,
                    queue: VecDeque::new(),
                    threads: 0,
                    tokens: BURST,
                    refilled: Instant::now(),
                    clock: 0,
                    closed: false,
                    fetches: 0,
                    failures: 0,
                }),
                wake: Condvar::new(),
            }
        }

        /// The worker's world ended: fetch threads stop after their batch.
        pub(crate) fn close(&self) {
            if let Ok(mut inner) = self.inner.lock() {
                inner.closed = true;
                inner.queue.clear();
            }
            self.wake.notify_all();
        }

        pub(crate) fn totals(&self) -> (usize, usize, u64, u64) {
            self.inner.lock().map_or((0, 0, 0, 0), |i| {
                let ready = i.entries.values().filter(|e| matches!(e, Entry::Ready { .. })).count();
                (ready, i.bytes, i.fetches, i.failures)
            })
        }

        /// Meshes of `ids` not ready yet (waiting or never asked for).
        pub(crate) fn pending_of<'a>(&self, ids: impl Iterator<Item = &'a u64>) -> usize {
            self.inner.lock().map_or(0, |i| ids.filter(|id| !matches!(i.entries.get(*id), Some(Entry::Ready { .. } | Entry::Failed { .. }))).count())
        }

        /// What the cache holds for `id`; a miss queues it (and starts a
        /// fetch thread with the backend `backend` gives).
        pub(crate) fn request(self: &Arc<Self>, id: u64, backend: impl FnOnce() -> Arc<dyn AnimationBackend>) -> Answer {
            let Ok(mut inner) = self.inner.lock() else { return Answer::Failed("The mesh cache is unavailable".into()) };
            inner.clock += 1;
            let clock = inner.clock;
            match inner.entries.get_mut(&id) {
                Some(Entry::Ready { base64, vertices, triangles, used }) => {
                    *used = clock;
                    return Answer::Ready { base64: base64.clone(), vertices: *vertices, triangles: *triangles };
                }
                Some(Entry::Failed { error, at }) if at.elapsed() < FAILURE_TTL => return Answer::Failed(error.clone()),
                Some(Entry::Waiting) => return Answer::Pending(retry_ms(inner.queue.len())),
                _ => {}
            }
            if inner.closed {
                return Answer::Failed("The client moved on".into());
            }
            if inner.queue.len() >= MAX_QUEUE {
                return Answer::Pending(2000);
            }
            if inner.entries.len() >= MAX_ENTRIES {
                // Old failures go first, then the least recently used meshes.
                inner.entries.retain(|_, e| !matches!(e, Entry::Failed { at, .. } if at.elapsed() >= FAILURE_TTL));
            }
            inner.entries.insert(id, Entry::Waiting);
            inner.queue.push_back(id);
            let waiting = inner.queue.len();
            if inner.threads < THREADS && (inner.threads == 0 || waiting > BATCH) {
                inner.threads += 1;
                let cache = self.clone();
                let backend = backend();
                let spawned = std::thread::Builder::new().name("rove-scene-meshes".into()).spawn(move || cache.fetch_loop(backend));
                if spawned.is_err() {
                    inner.threads -= 1;
                }
            }
            drop(inner);
            self.wake.notify_one();
            Answer::Pending(retry_ms(waiting))
        }

        fn fetch_loop(self: Arc<Self>, backend: Arc<dyn AnimationBackend>) {
            loop {
                let batch: Vec<u64> = {
                    let Ok(mut inner) = self.inner.lock() else { return };
                    let idle_since = Instant::now();
                    loop {
                        if inner.closed {
                            inner.threads -= 1;
                            return;
                        }
                        // Refill the delivery allowance.
                        let now = Instant::now();
                        let earned = now.duration_since(inner.refilled).as_secs_f64() * PER_MINUTE / 60.0;
                        inner.tokens = (inner.tokens + earned).min(BURST);
                        inner.refilled = now;
                        if !inner.queue.is_empty() && inner.tokens >= 1.0 {
                            inner.tokens -= 1.0;
                            let n = inner.queue.len().min(BATCH);
                            break inner.queue.drain(..n).collect();
                        }
                        if inner.queue.is_empty() && idle_since.elapsed() >= IDLE_EXIT {
                            inner.threads -= 1;
                            return;
                        }
                        let wait = if inner.queue.is_empty() {
                            Duration::from_secs(1)
                        } else {
                            Duration::from_secs_f64(((1.0 - inner.tokens) * 60.0 / PER_MINUTE).clamp(0.05, 2.0))
                        };
                        inner = match self.wake.wait_timeout(inner, wait) {
                            Ok((guard, _)) => guard,
                            Err(_) => return,
                        };
                    }
                };
                let references: Vec<String> = batch.iter().map(|id| format!("rbxassetid://{id}")).collect();
                let mut results: Vec<Option<Result<(Vec<u8>, u32, u32), String>>> = (0..batch.len()).map(|_| None).collect();
                backend.content_bytes_each(&references, &mut |index, bytes| {
                    if let Some(slot) = results.get_mut(index) {
                        *slot = Some(bytes.map_err(|e| sentence(&e)).and_then(|raw| blob(&raw)));
                    }
                });
                let Ok(mut inner) = self.inner.lock() else { return };
                inner.fetches += 1;
                for (id, result) in batch.into_iter().zip(results) {
                    let result = result.unwrap_or_else(|| Err("Roblox didn't answer for this mesh".into()));
                    match result {
                        Ok((bytes, vertices, triangles)) => {
                            let base64: Arc<str> = base64::engine::general_purpose::STANDARD.encode(&bytes).into();
                            inner.bytes += base64.len();
                            inner.clock += 1;
                            let used = inner.clock;
                            if let Some(Entry::Ready { base64: old, .. }) = inner.entries.insert(id, Entry::Ready { base64, vertices, triangles, used }) {
                                inner.bytes -= old.len();
                            }
                        }
                        Err(error) => {
                            inner.failures += 1;
                            inner.entries.insert(id, Entry::Failed { error, at: Instant::now() });
                        }
                    }
                }
                // Least recently used first, down to the cap.
                while inner.bytes > MAX_CACHE_BYTES {
                    let oldest = inner.entries.iter().filter_map(|(id, e)| match e {
                        Entry::Ready { used, .. } => Some((*used, *id)),
                        _ => None,
                    }).min();
                    let Some((_, id)) = oldest else { break };
                    if let Some(Entry::Ready { base64, .. }) = inner.entries.remove(&id) {
                        inner.bytes -= base64.len();
                    }
                }
            }
        }
    }

    fn retry_ms(waiting: usize) -> u64 {
        (500 + waiting as u64 * 100).min(5000)
    }
}

#[cfg(all(test, feature = "rust-host"))]
mod tests {
    use super::meshes::{self, Answer, Cache};
    use super::*;
    use crate::animation_assets::{AnimationBackend, AssetError};
    use crate::live_ops::LiveOps;
    use crate::scene_format as format;
    use base64::Engine;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn fixture() -> Runtime {
        let snapshot = serde_json::from_str(include_str!("../../../tools/fixtures/rust-rewrite/compact/snapshot.json")).unwrap();
        Runtime::new(snapshot, 32).unwrap()
    }

    fn call(state: &mut State, vm: &mut Runtime, verb: &str, args: Value) -> Result<Value, String> {
        run(state, vm, verb, &args, &|_, _| {})
    }

    fn frame_of(reply: &Value) -> format::Frame {
        let bytes = base64::engine::general_purpose::STANDARD.decode(reply["frame"].as_str().unwrap()).unwrap();
        format::decode(&bytes).unwrap()
    }

    /// Subscribes and pulls until the snapshot is complete.
    fn snapshot(state: &mut State, vm: &mut Runtime, args: Value) -> (u64, format::Scene, u64, Value) {
        let sub = call(state, vm, "subscribe", args).unwrap();
        let id = sub["sub"].as_u64().unwrap();
        let mut scene = format::Scene::new();
        let mut ack = 0;
        for _ in 0..100 {
            let reply = call(state, vm, "pull", json!({"sub": id, "ack": ack})).unwrap();
            scene.apply(&frame_of(&reply));
            ack = reply["cursor"].as_u64().unwrap();
            if reply["more"] == false {
                return (id, scene, ack, reply);
            }
        }
        panic!("the snapshot never completed");
    }

    #[test]
    fn subscribe_and_pull_stream_the_fixture_world() {
        let mut vm = fixture();
        let mut state = State::default();
        let sub = call(&mut state, &mut vm, "subscribe", json!({"radius": 2048, "focus": {"position": [0, 0, 0]}})).unwrap();
        assert_eq!((sub["format"].clone(), sub["radius"].clone(), sub["max_parts"].clone()), (json!(1), json!(2048.0), json!(6000)));
        assert_eq!(sub["max_bytes"], 512 * 1024);
        let (id, scene, ack, last) = snapshot(&mut state, &mut vm, json!({"radius": 2048, "focus": {"position": [0, 0, 0]}}));
        assert!(!scene.parts.is_empty());
        let stats = &last["stats"];
        for key in ["in_view", "total_parts", "culled", "over_budget", "meshes_pending", "build_ms", "lightweight", "characters"] {
            assert!(!stats[key].is_null(), "stats.{key} in {stats}");
        }
        assert_eq!(stats["in_view"].as_u64().unwrap() as usize, scene.parts.len());
        assert_eq!(last["gen"], sub["gen"]);
        // Nothing changed: an empty delta.
        let quiet = call(&mut state, &mut vm, "pull", json!({"sub": id, "ack": ack})).unwrap();
        assert!(frame_of(&quiet).records.iter().all(|r| !matches!(r, format::Record::PartNew { .. } | format::Record::PartPose { .. })));
        // Stats of the worker.
        let stats = call(&mut state, &mut vm, "stats", json!({})).unwrap();
        assert_eq!(stats["subs"].as_array().unwrap().len(), 2);
        assert!(stats["tracked_parts"].as_u64().unwrap() > 0);
    }

    #[test]
    fn requests_are_checked_and_a_third_view_replaces_the_oldest() {
        let mut vm = fixture();
        let mut state = State::default();
        for (args, why) in [
            (json!({"focus": "sideways"}), "focus must be"),
            (json!({"focus": {"position": [1, 2]}}), "focus.position"),
            (json!({"include": ["parts", "sounds"]}), "include may hold"),
            (json!({"radius": "far"}), "radius must be"),
        ] {
            let error = call(&mut state, &mut vm, "subscribe", args).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
        assert!(call(&mut state, &mut vm, "pull", json!({"sub": 999_999, "ack": 0})).unwrap_err().contains("expired"));
        assert!(call(&mut state, &mut vm, "pull", json!({})).unwrap_err().contains("needs its sub"));
        let clamped = call(&mut state, &mut vm, "subscribe", json!({"radius": 5, "max_parts": 1})).unwrap();
        assert_eq!((clamped["radius"].clone(), clamped["max_parts"].clone()), (json!(64.0), json!(500)));
        let first = clamped["sub"].as_u64().unwrap();
        call(&mut state, &mut vm, "subscribe", json!({})).unwrap();
        call(&mut state, &mut vm, "subscribe", json!({})).unwrap();
        assert!(call(&mut state, &mut vm, "pull", json!({"sub": first, "ack": 0})).unwrap_err().contains("expired"), "the oldest gave way");
        assert!(call(&mut state, &mut vm, "focus", json!({"sub": first, "focus": "camera"})).is_err());
        assert!(call(&mut state, &mut vm, "asset", json!({"kind": "mesh", "id": 5})).unwrap_err().contains("isn't in a view"));
        assert!(call(&mut state, &mut vm, "asset", json!({"kind": "texture", "id": 5})).is_err());
        assert!(call(&mut state, &mut vm, "teleport", json!({})).is_err());
    }

    #[test]
    fn focus_moves_the_view_and_unsubscribe_ends_it() {
        let mut vm = fixture();
        let mut state = State::default();
        // Parts only: the local character would stay in view wherever the focus goes.
        let (id, scene, ack, _) = snapshot(&mut state, &mut vm, json!({"radius": 2048, "focus": {"position": [0, 0, 0]}, "include": ["parts"]}));
        let near = scene.parts.len();
        assert!(near > 0);
        call(&mut state, &mut vm, "focus", json!({"sub": id, "focus": {"position": [100000, 0, 0]}, "radius": 2048})).unwrap();
        let away = call(&mut state, &mut vm, "pull", json!({"sub": id, "ack": ack})).unwrap();
        let removed = frame_of(&away).records.iter().filter(|r| matches!(r, format::Record::PartDel { .. })).count();
        assert_eq!(removed, near, "everything left the view");
        call(&mut state, &mut vm, "unsubscribe", json!({"sub": id})).unwrap();
        assert!(call(&mut state, &mut vm, "pull", json!({"sub": id, "ack": 0})).is_err());
    }

    #[test]
    fn a_reset_moves_the_generation_and_starts_every_view_over() {
        let mut vm = fixture();
        let mut state = State::default();
        let (id, _, ack, last) = snapshot(&mut state, &mut vm, json!({"radius": 2048, "focus": {"position": [0, 0, 0]}}));
        reset(&mut state);
        let after = call(&mut state, &mut vm, "pull", json!({"sub": id, "ack": ack})).unwrap();
        assert_ne!(after["gen"], last["gen"]);
        let frame = frame_of(&after);
        assert!(frame.reset());
        assert_eq!(frame.generation as u64, after["gen"].as_u64().unwrap());
    }

    #[test]
    fn the_worker_answers_scene_requests_through_live_ops() {
        let mut vm = fixture();
        let lines = Arc::new(Mutex::new(Vec::<Value>::new()));
        let out = lines.clone();
        let live = LiveOps::new(Box::new(move |line| out.lock().unwrap().push(serde_json::from_slice(line).unwrap())));
        // Only the replies: other groups push their own events between them
        // (the world group's roster on the first frame).
        let replies = |lines: &Mutex<Vec<Value>>| -> Vec<Value> {
            lines.lock().unwrap().iter().filter(|l| l["kind"] == "live_reply").cloned().collect()
        };
        live.submit(json!({"op":"live","id":1,"action":"live.status"}), || true);
        live.submit(json!({"op":"live","id":2,"action":"scene.subscribe","args":{"radius":2048,"focus":{"position":[0,0,0]}}}), || true);
        live.poll(&mut vm, true);
        let sub = {
            let lines = replies(&lines);
            assert_eq!(lines[0]["data"]["scene"], true);
            assert_eq!(lines[1]["ok"], true, "{}", lines[1]);
            lines[1]["data"]["sub"].as_u64().unwrap()
        };
        live.submit(json!({"op":"live","id":3,"action":"scene.pull","args":{"sub":sub,"ack":0}}), || true);
        live.poll(&mut vm, true);
        let lines = replies(&lines);
        assert_eq!((lines[2]["id"].clone(), lines[2]["ok"].clone()), (json!(3), json!(true)), "{}", lines[2]);
        assert!(frame_of(&lines[2]["data"]).reset());
    }

    // ----- meshes

    /// One triangle in the text mesh format (version 1.01).
    const TRIANGLE: &[u8] = b"version 1.01\n1\n[0,0,0][0,1,0][0,0,0][1,0,0][0,1,0][1,0,0][0,0,1][0,1,0][0,1,0]";

    struct Fake;
    impl AnimationBackend for Fake {
        fn load(&self, _: &str) -> Result<Value, AssetError> {
            Err(AssetError::LocalUnavailable)
        }
        fn content_bytes(&self, reference: &str) -> Result<Vec<u8>, AssetError> {
            match reference {
                "rbxassetid://1" => Ok(TRIANGLE.to_vec()),
                "rbxassetid://2" => Ok(b"version 9.00\nwho knows".to_vec()),
                _ => Err(AssetError::Http(403)),
            }
        }
    }

    fn wait(cache: &Arc<Cache>, id: u64) -> Answer {
        let start = Instant::now();
        loop {
            match cache.request(id, || Arc::new(Fake)) {
                Answer::Pending(retry) => {
                    assert!((500..=5000).contains(&retry));
                    assert!(start.elapsed() < Duration::from_secs(10), "mesh {id} never arrived");
                    std::thread::sleep(Duration::from_millis(20));
                }
                answer => return answer,
            }
        }
    }

    #[test]
    fn meshes_are_fetched_off_the_owner_thread_decoded_and_cached() {
        let cache = Arc::new(Cache::new());
        assert!(matches!(cache.request(1, || Arc::new(Fake)), Answer::Pending(_)), "a miss is queued, never fetched here");
        let Answer::Ready { base64, vertices, triangles } = wait(&cache, 1) else { panic!("mesh 1 should decode") };
        assert_eq!((vertices, triangles), (3, 1));
        let blob = base64::engine::general_purpose::STANDARD.decode(&*base64).unwrap();
        let mesh = format::mesh::decode(&blob).unwrap();
        assert_eq!(mesh.positions, vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]]);
        assert_eq!(mesh.indices, vec![0, 1, 2]);
        let Answer::Failed(unreadable) = wait(&cache, 2) else { panic!() };
        assert!(unreadable.contains("can't read this mesh") && unreadable.contains("version 9.00"), "{unreadable}");
        let Answer::Failed(refused) = wait(&cache, 3) else { panic!() };
        assert_eq!(refused, "Roblox didn't deliver this mesh (HTTP 403)");
        // Remembered: no new fetch for a failure or a ready mesh.
        let (ready, bytes, fetches, failures) = cache.totals();
        assert_eq!((ready, failures), (1, 2));
        assert!(bytes > 0 && fetches >= 1);
        assert!(matches!(cache.request(3, || Arc::new(Fake)), Answer::Failed(_)));
        assert!(matches!(cache.request(1, || Arc::new(Fake)), Answer::Ready { .. }));
        assert_eq!(cache.totals().2, fetches);
        cache.close();
        assert!(matches!(cache.request(9, || Arc::new(Fake)), Answer::Failed(_)), "closed with the world");
    }

    #[test]
    fn mesh_blobs_keep_their_limits() {
        let (bytes, vertices, triangles) = meshes::blob(TRIANGLE).unwrap();
        assert_eq!((vertices, triangles), (3, 1));
        assert!(bytes.starts_with(b"RSM1"));
        // The same text mesh with Windows line endings.
        let crlf: Vec<u8> = String::from_utf8(TRIANGLE.to_vec()).unwrap().replace('\n', "\r\n").into_bytes();
        assert_eq!(meshes::blob(&crlf).unwrap(), (bytes, vertices, triangles));
        assert!(meshes::blob(b"version 1.01\n0\n").is_err());
        assert!(meshes::blob(b"").is_err());
    }
}

#[cfg(all(test, feature = "rust-host"))]
#[path = "scene_fuzz_tests.rs"]
mod fuzz_tests;
