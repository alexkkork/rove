//! The Rust owner of a persistent official Luau VM.
//!
//! This is deliberately a synchronous, single-owner object. A Lua value never
//! crosses the worker boundary; only the existing bounded JSON protocol does.

use super::{
    gui, input, movement, playback, scheduler, services, signals, source_helpers, values, world,
};
use crate::engine_world_view::SharedProjectedWorldView;
use mlua::{Lua, MultiValue, Thread, Value};
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
    time::{Duration, Instant},
};

/// How long an executed script may run between two yields. Tools written for executors
/// pace themselves against a 30-second watchdog (a place saver yields every ten seconds),
/// so a shorter limit here cuts them off in the middle of their work. The script still
/// runs in 5 ms slices, so the client keeps going underneath it; this only bounds a
/// script that never yields at all.
const AUTHORED_RUN_LIMIT: Duration = Duration::from_secs(30);
/// How long a resumable executed script runs in one frame before the engine takes the frame
/// back. Roblox runs a script until it yields; a slice much shorter than a busy frame kept a
/// place-saving script (which yields only every few seconds) at a few percent of the engine
/// thread, so saving a large live game took many minutes. Scripts that yield sooner (most,
/// and every per-frame loop) are unaffected. `ROVE_SCRIPT_SLICE_MS` (1-200) overrides it.
const AUTHORED_SLICE_MS: u64 = 50;
fn authored_slice_ms() -> u64 {
    std::env::var("ROVE_SCRIPT_SLICE_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| (1..=200).contains(value))
        .unwrap_or(AUTHORED_SLICE_MS)
}
const MAX_SOURCE: usize = 100 * 1024 * 1024;
const MAX_SNAPSHOT: usize = 8 * 1024 * 1024;
const MAX_REQUEST: usize = 608 * 1024 * 1024;
const MAX_RESULT: usize = 8 * 1024 * 1024;

fn split_pump_budget(total: Duration, has_actor_vm: bool) -> (Duration, Duration) {
    if !has_actor_vm {
        return (total, Duration::ZERO);
    }
    let actor_budget = total / 2;
    (total.saturating_sub(actor_budget), actor_budget)
}

/// Count the actual JSON encoding without allocating a second command buffer.
/// Serialized bytes of `mutations` a single reply may carry.
const MAX_REPLY_MUTATION_BYTES: usize = 2 * 1024 * 1024;

/// Keep the longest prefix of `effects["mutations"]` that fits the reply
/// budget, expanding compact local create rows to their full public form one
/// at a time. Returns how many records were dropped.
fn cap_mutation_records(effects: &mut serde_json::Map<String, Json>) -> usize {
    let Some(Json::Array(records)) = effects.get_mut("mutations") else {
        return 0;
    };
    let encoded = |record: &Json| {
        let mut counter = ByteCounter(0);
        serde_json::to_writer(&mut counter, record).ok().map(|_| counter.0)
    };
    // Pose rows arrive every frame: bound the sizes cheaply while the total
    // surely fits, and count exact bytes only from where it might not.
    let mut bounded = 0usize;
    let mut start = records.len();
    for (index, record) in records.iter_mut().enumerate() {
        super::world::expand_create_row(record);
        let remaining = MAX_REPLY_MUTATION_BYTES.saturating_sub(bounded);
        match crate::json_bounds::upper_bound(record, remaining.saturating_sub(1)) {
            Some(bound) if remaining > 0 => bounded += bound + 1,
            _ => {
                start = index;
                break;
            }
        }
    }
    if start == records.len() {
        return 0;
    }
    let mut used = records[..start]
        .iter()
        .map(|record| encoded(record).map_or(usize::MAX / 2, |n| n + 1))
        .fold(0usize, usize::saturating_add);
    let mut keep = records.len();
    for (index, record) in records.iter_mut().enumerate().skip(start) {
        super::world::expand_create_row(record);
        let mut counter = ByteCounter(0);
        if serde_json::to_writer(&mut counter, record).is_err() {
            keep = index;
            break;
        }
        used = used.saturating_add(counter.0 + 1);
        if used > MAX_REPLY_MUTATION_BYTES {
            keep = index;
            break;
        }
    }
    let dropped = records.len() - keep;
    records.truncate(keep);
    if dropped > 0 {
        records.shrink_to_fit();
    }
    dropped
}

struct ByteCounter(usize);
impl std::io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn json_fits(value: &Json, limit: usize) -> bool {
    // Every request and reply passes here; a size bound settles all but huge ones
    // without formatting each number and string.
    crate::json_bounds::encoded_within(value, limit)
}

fn json_parser_depth(value: &Json, remaining: usize) -> bool {
    match value {
        Json::Array(values) => remaining > 1 && values.iter().all(|v| json_parser_depth(v, remaining - 1)),
        Json::Object(values) => remaining > 1 && values.values().all(|v| json_parser_depth(v, remaining - 1)),
        _ => true,
    }
}

#[derive(Default)]
pub struct Session {
    vm: Option<Vm>,
}

pub struct Response(Vec<u8>);
impl Response {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn fps_cap_handle(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicU64>> {
        self.vm
            .as_ref()
            .and_then(|vm| super::frame_phases::fps_cap_handle(&vm.lua))
    }

    /// A short task.wait follows the idle cadence, but must not hide a
    /// later cleanup deadline (or vice versa).
    pub fn next_timer_wake(&self, earliest: Instant) -> Option<Instant> {
        let vm = self.vm.as_ref()?;
        let world = vm.world.borrow();
        [
            scheduler::next_wake_at(&vm.scheduler, earliest),
            world.debris.next_deadline(earliest),
            vm.lagged.front().map(|(arrival, _)| {
                arrival.checked_add(vm.replication_lag()).unwrap_or(*arrival).max(earliest)
            }),
            super::actors::next_timer_wake(&vm.lua, &world, earliest),
        ].into_iter().flatten().min()
    }

    pub(crate) fn with_host_world<R>(
        &mut self,
        f: impl FnOnce(&Lua, &world::WorldRef) -> Result<R, String>,
    ) -> Result<Option<R>, String> {
        let Some(vm) = self.vm.as_mut() else {
            return Ok(None);
        };
        f(&vm.lua, &vm.world).map(Some)
    }

    pub fn request(&mut self, input: &[u8]) -> Result<Vec<u8>, String> {
        self.request_owned(input).map(|reply| reply.0)
    }

    pub fn request_owned(&mut self, input: &[u8]) -> Result<Response, String> {
        self.request_owned_with_world(input, None)
    }

    pub fn request_owned_with_world(
        &mut self,
        input: &[u8],
        shared: Option<&SharedProjectedWorldView>,
    ) -> Result<Response, String> {
        if input.len() > MAX_REQUEST {
            return Err("persistent request exceeds 608 MiB".into());
        }
        let command: Json =
            serde_json::from_slice(input).map_err(|e| format!("invalid runtime request: {e}"))?;
        let response = self.dispatch(&command, shared, true, None)?;
        let bytes = serde_json::to_vec(&response).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_RESULT {
            return Err("persistent response exceeds 8 MiB".into());
        }
        Ok(Response(bytes))
    }

    /// The Rust owner already has a JSON value. Keep the byte protocol's size
    /// and parser-depth bounds without serializing and parsing it a second time.
    pub fn request_value_with_world(
        &mut self,
        command: &Json,
        shared: Option<&SharedProjectedWorldView>,
    ) -> Result<Json, String> {
        self.request_value(command, shared, true, None)
    }

    /// Mutation records and detailed scheduler reports are public reply
    /// data. Only the in-process frame driver can decline that export.
    pub(crate) fn request_value(
        &mut self,
        command: &Json,
        shared: Option<&SharedProjectedWorldView>,
        export_mutations: bool,
        known_status: Option<&Json>,
    ) -> Result<Json, String> {
        if !json_parser_depth(command, 128) {
            return Err("invalid runtime request: recursion limit exceeded".into());
        }
        if !json_fits(command, MAX_REQUEST) {
            return Err("persistent request exceeds 608 MiB".into());
        }
        let response = self.dispatch(command, shared, export_mutations, known_status)?;
        if !json_parser_depth(&response, 128) {
            return Err("invalid VM reply: recursion limit exceeded".into());
        }
        if !json_fits(&response, MAX_RESULT) {
            return Err("persistent response exceeds 8 MiB".into());
        }
        Ok(response)
    }

    fn dispatch(
        &mut self,
        command: &Json,
        shared: Option<&SharedProjectedWorldView>,
        export_mutations: bool,
        known_status: Option<&Json>,
    ) -> Result<Json, String> {
        let operation = command
            .get("op")
            .and_then(Json::as_str)
            .ok_or("runtime request needs an operation")?;
        let result = if operation == "init" {
            if self.vm.is_some() {
                return Err("runtime is already initialized".into());
            }
            let snapshot = command.get("snapshot").ok_or("init requires snapshot")?;
            let memory = command
                .get("memory_mb")
                .and_then(Json::as_u64)
                .unwrap_or(512);
            self.vm = Some(Vm::new(snapshot, memory, shared)?);
            self.vm.as_mut().unwrap().request(command, shared, export_mutations, None)
        } else {
            self.vm
                .as_mut()
                .ok_or("runtime is not initialized")?
                .request(command, shared, export_mutations, known_status)
        };
        let response = match result {
            Ok(response) => response,
            Err(error) => json!({"ok":false,"values":[],"error":error,"persistent":true}),
        };
        Ok(response)
    }
}

const LAG_LIMIT: usize = 4 * 1024 * 1024;

// Keep the queue bound in actual payload bytes, not the encoded size of
// a retained tree of maps, strings and vectors. Local inputs run immediately.
fn pack_replication(delta: &Json, remaining: usize) -> Result<Box<[u8]>, String> {
    struct Limited(Vec<u8>, usize);
    impl std::io::Write for Limited {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.1 - self.0.len() {
                return Err(std::io::Error::other("offline replication lag queue is full"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    use serde::Serializer;
    let mut out = Limited(Vec::new(), remaining);
    let fields = delta.as_object().ok_or("expected a replication object")?;
    serde_json::Serializer::new(&mut out).collect_map(fields.iter().filter(|(key, _)| {
        !matches!(key.as_str(), "display" | "viewport" | "input_events" | "input_capabilities"
            | "engine_poses" | "engine_owned_part_updates")
    })).map_err(|e| e.to_string())?;
    Ok(out.0.into_boxed_slice())
}

/// What the handlers of one update's input may run before the frame (see
/// `input_events` in `request`); the rest run with the frame's queued work.
const INPUT_HANDLER_SLICE: Duration = Duration::from_millis(8);

fn actor_receipt(action: &Json, previous: u64) -> bool {
    action["sequence"].as_u64().unwrap_or(0) > previous
        && (super::collection_events::relevant(action) || super::attribute_events::relevant(action)
            || super::property_events::relevant(action))
}

struct Vm {
    lagged: std::collections::VecDeque<(Instant, Box<[u8]>)>,
    lagged_bytes: usize,
    deferred_receipts: Vec<Json>,
    /// An upper bound on the summed compact JSON sizes of `deferred_receipts`.
    deferred_receipt_bytes: usize,
    /// Errors of the input handlers that ran at an update's input (see
    /// `input_events` there), for the next frame's `task_errors`.
    input_errors: Vec<String>,
    stage_timings: BTreeMap<&'static str, crate::stage_timing::StageTiming>,
    lua: Lua,
    authored_environment: mlua::Table,
    world: world::WorldRef,
    scheduler: scheduler::SchedulerRef,
    jobs: BTreeMap<u64, Thread>,
    next_job: u64,
    started: Instant,
    last_step: Instant,
    arrival_checked: bool,
    memory_limit: usize,
    actor_io: super::actor_io::ActorIoRouter,
    last_prune: Instant,
    nodes_pruned: u64,
    last_destroyed_sweep: Instant,
    destroyed_forgotten: u64,
    /// When the reply last carried the diagnostic-only fields (see `pump`).
    last_diagnostics: Option<Instant>,
    wrappers_compacted: u64,
}

fn luau_pages_released() -> u64 {
    #[cfg(target_os = "linux")]
    return mlua::luau_pages::released();
    #[cfg(not(target_os = "linux"))]
    0
}

impl Drop for Vm {
    fn drop(&mut self) {
        crate::memory_diagnostics::heap("vm_before_drop");
        if std::env::var_os("ROVE_MEMORY_DIAGNOSTICS").is_some() {
            let w = self.world.borrow();
            let mut counts = [0usize; 7];
            let mut bytes = [0usize; 5];
            for node in w.nodes.materialized_values() {
                counts[0] += 1;
                counts[1] += usize::from(node.data.is_some());
                let properties = node.properties.to_map();
                let overrides = node.local_overrides.to_map();
                let attributes = node.attributes.to_map();
                for (i, map) in [&properties, &overrides, &attributes].into_iter().enumerate() {
                    counts[i + 2] += map.len();
                    bytes[i] += serde_json::to_vec(map).map_or(0, |v| v.len());
                }
                counts[5] += node.revisions.len();
                bytes[3] += node.revisions.len() * (std::mem::size_of::<String>() + std::mem::size_of::<u64>())
                    + node.revisions.keys().map(String::len).sum::<usize>();
                counts[6] += node.collection_tags.len();
                bytes[4] += node.id.capacity() + node.class_name.capacity() + node.name.capacity() + node.parent.as_ref().map_or(0, String::capacity);
            }
            let snapshot_keys: serde_json::Map<String, Json> = w
                .snapshot
                .iter()
                .map(|(k, v)| (k.clone(), json!(serde_json::to_vec(v).map_or(0, |v| v.len()))))
                .collect();
            eprintln!("MEMORY_DIAG_SNAPSHOT {}", Json::Object(snapshot_keys));
            // Which classes are fully materialized, and how big the records are.
            let mut by_class: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            for node in w.nodes.materialized_values() {
                // local = created here (Instance.new, Clone); received = expanded server record.
                let origin = if node.projected.is_some() { "received" } else if node.server_owned { "server" } else { "local" };
                *by_class.entry(format!("{}/{origin}", node.class_name)).or_default() += 1;
            }
            let mut top: Vec<_> = by_class.into_iter().collect();
            top.sort_by(|a, b| b.1.cmp(&a.1));
            top.truncate(15);
            eprintln!("MEMORY_DIAG_NODES {}", json!({
                "materialized_by_class": top.iter().map(|(c, n)| json!([c, n])).collect::<Vec<_>>(),
                "size_of": {
                    "Node": std::mem::size_of::<super::world::Node>(),
                    "NodeData": std::mem::size_of::<super::world::NodeData>(),
                    "ProjectedNode": std::mem::size_of::<crate::engine_world_projection::ProjectedNode>(),
                }
            }));
            eprintln!("MEMORY_DIAG_ANIMATION {}", super::playback::clip_diagnostics(&self.lua));
            eprintln!("MEMORY_DIAG_VM {}", json!({"node_count":w.nodes.len(),"materialized_node_count":w.nodes.materialized_count(),"counts_nodes_data_properties_overrides_attributes_revisions_tags":counts,"map_json_and_header_string_bytes":bytes,"vm_bytes":self.lua.used_memory(),"luau_pages_released":luau_pages_released(),"snapshot_bytes":serde_json::to_vec(&w.snapshot.to_json()).map_or(0,|v|v.len()),"rss":rove_client_core::memory::current_process_rss_bytes().ok()}));
        }
        luau_heap_report(&self.lua, "vm_before_drop");
        if std::env::var_os("ROVE_MEMORY_DIAGNOSTICS").is_some() {
            // What is live: the same report after a full collection.
            let _ = self.lua.gc_collect();
            luau_heap_report(&self.lua, "vm_before_drop_after_full_gc");
        }
        super::host_io_bindings::close(&self.lua);
    }
}

fn memory_diagnostics_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("ROVE_MEMORY_DIAGNOSTICS").is_some())
}

/// Opt-in (ROVE_MEMORY_DIAGNOSTICS): this VM's Luau heap by object kind, and
/// each live Actor VM's.
fn luau_heap_report(lua: &Lua, label: &str) {
    if !memory_diagnostics_enabled() {
        return;
    }
    unsafe extern "C-unwind" {
        fn rove_vm_heap_report(state: *mut mlua::ffi::lua_State, label: *const std::ffi::c_char);
    }
    let report = |lua: &Lua, label: &str| {
        let Ok(label) = std::ffi::CString::new(label) else { return };
        // SAFETY: walks the VM's own heap on its owning thread without allocating in it.
        let _ = unsafe { lua.exec_raw::<()>((), |state| rove_vm_heap_report(state, label.as_ptr())) };
    };
    report(lua, label);
    let (records, with_creator, distinct, finished, errored) = super::signals::creator_thread_stats(lua);
    eprintln!(
        "MEMORY_DIAG_SIGNALS {{\"label\":\"{label}\",\"records\":{records},\"with_creator\":{with_creator},\"creator_threads\":{distinct},\"finished_creator_threads\":{finished},\"errored_creator_threads\":{errored}}}"
    );
    let _ = super::actors::for_each_actor(lua, |id, actor_lua, _, _| {
        report(actor_lua, &format!("{label} actor {id}"));
        Ok(())
    });
}

impl Vm {
    fn new(
        snapshot: &Json,
        memory: u64,
        shared: Option<&SharedProjectedWorldView>,
    ) -> Result<Self, String> {
        rove_runtime_sys::verify_abi()?;
        if !(8..=1536).contains(&memory) {
            return Err("Lua memory limit must be 8..512 MiB".into());
        }
        if !snapshot.is_object()
            || !json_fits(snapshot, MAX_SNAPSHOT)
        {
            return Err("world snapshot must be an object no larger than 8 MiB".into());
        }
        let world = Rc::new(RefCell::new(world::World::from_snapshot(snapshot, shared)?));
        let lua = Lua::new();
        lua.set_memory_limit(memory as usize * 1024 * 1024)
            .map_err(|e| e.to_string())?;
        let scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
        scheduler::install(&lua, &scheduler).map_err(|e| e.to_string())?;
        super::install_bindings(&lua, &world).map_err(|e| e.to_string())?;
        let pool = lua
            .app_data_ref::<super::shared_tables::SharedTableRegistry>()
            .ok_or("shared table pool missing")?
            .clone();
        super::actors::install(&lua, &world, pool).map_err(|e| e.to_string())?;
        let authored_environment = source_helpers::executor_job_environment(&lua)
            .map_err(|e| e.to_string())?;
        super::idle::refresh(&lua, &world, Instant::now()).map_err(|e| e.to_string())?;
        super::seats::sync_all(&lua, &world).map_err(|e| e.to_string())?;
        super::actors::set_memory_limit(&lua, memory as usize * 1024 * 1024)
            .map_err(|e| e.to_string())?;
        let started = Instant::now();
        crate::memory_maintenance::start_cold_page_release();
        Ok(Self {
            lagged: Default::default(),
            lagged_bytes: 0,
            deferred_receipts: Vec::new(),
            deferred_receipt_bytes: 0,
            input_errors: Vec::new(),
            lua,
            authored_environment,
            world,
            scheduler,
            jobs: BTreeMap::new(),
            next_job: 1,
            started,
            last_step: started,
            arrival_checked: false,
            stage_timings: BTreeMap::new(),
            memory_limit: memory as usize * 1024 * 1024,
            actor_io: super::actor_io::ActorIoRouter::default(),
            last_prune: Instant::now(),
            last_destroyed_sweep: Instant::now(),
            destroyed_forgotten: 0,
            last_diagnostics: None,
            nodes_pruned: 0,
            wrappers_compacted: 0,
        })
    }

    fn reserve_root_memory(&self) -> Result<(), String> {
        let remaining = self
            .memory_limit
            .checked_sub(super::actors::memory_used(&self.lua))
            .ok_or("aggregate Lua memory limit exceeded")?;
        if remaining == 0 || remaining < self.lua.used_memory() {
            return Err("aggregate Lua memory limit exceeded".into());
        }
        self.lua
            .set_memory_limit(remaining)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn start(
        &mut self,
        source: &str,
        args: MultiValue,
        budget: u64,
        resumable: bool,
    ) -> Result<u64, String> {
        self.reserve_root_memory()?;
        if source.len() > MAX_SOURCE {
            return Err("source exceeds 100 MiB".into());
        }
        if self.jobs.len() >= 128 {
            return Err("too many active source jobs".into());
        }
        let chunk_name = source_helpers::executor_chunk_name(&self.lua);
        let function = super::integrity::load_source(&self.lua, &chunk_name, source)
            .map_err(|e| e.to_string())?;
        super::closures::mark_executor_closure(&self.lua, &function)
            .map_err(|e| e.to_string())?;
        let environment = self.authored_environment.clone();
        if !function
            .set_environment(environment.clone())
            .map_err(|e| e.to_string())?
        {
            return Err("could not set authored function environment".into());
        }
        self.start_function(function, args, budget, resumable)
    }

    fn start_function(
        &mut self,
        function: mlua::Function,
        args: MultiValue,
        budget: u64,
        resumable: bool,
    ) -> Result<u64, String> {
        // The current request bounds the first resume. Later polls may grant
        // a full 5 ms slice even if execute originally requested only 1 ms.
        let slice = if resumable { authored_slice_ms() } else { budget };
        let mut policy = scheduler::TaskPolicy::new(
            Duration::from_millis(slice),
            if resumable { AUTHORED_RUN_LIMIT } else { Duration::from_millis(budget) },
            resumable,
        )
        .map_err(|e| e.to_string())?;
        if resumable {
            policy.non_yielding_limit = AUTHORED_RUN_LIMIT;
        }
        let policy = super::authored_budget::from_environment(policy)?;
        let environment = function.environment();
        let thread = scheduler::enqueue_with_policy(&self.lua, function, args, policy)
            .map_err(|e| e.to_string())?;
        if let Some(environment) = environment {
            source_helpers::set_thread_environment(&self.lua, &thread, environment)
                .map_err(|e| e.to_string())?;
        }
        let id = self.next_job;
        self.next_job = self
            .next_job
            .checked_add(1)
            .ok_or("source job id exhausted")?;
        self.jobs.insert(id, thread);
        Ok(id)
    }

    fn replication_lag(&self) -> Duration {
        let w = self.world.borrow();
        if w.snapshot["offline_sandbox"] != true { return Duration::ZERO; }
        let seconds = world::local_data(&w, "local:engine:NetworkSettings")
            .and_then(|d| d.local_overrides.get("IncomingReplicationLag"))
            .and_then(Json::as_f64).unwrap_or(0.);
        Duration::try_from_secs_f64(seconds).unwrap_or_default()
    }

    /// Apply a received batch and fire its events. Also returns the batch as
    /// applied when `event_pins` held some of its removals back: those reach
    /// Actors from the root world once they apply, not as receipts now.
    fn receive(&mut self, delta: &Json, shared: Option<&SharedProjectedWorldView>) -> Result<(u64, Option<Json>), String> {
        // What the batch queues (handlers, resumed waiters, what they start)
        // is received work: a later batch's handlers never pass it.
        let _receipt = scheduler::receipt_scope(&self.lua);
        // A removal of an Instance a server event (or a CollectionService
        // tag it joins) hands a handler that has not started yet waits for
        // that handler (see `event_pins`).
        let (held, ticket) = super::event_pins::before_receive(&self.lua, &self.world, delta, shared)
            .map_err(|e| e.to_string())?;
        let applied = held.as_ref().unwrap_or(delta);
        let previous_sequence = self.world.borrow().sequence;
        let receipt_mark = scheduler::enqueue_mark(&self.lua);
        let stage = Instant::now();
        world::apply_delta_with_lua(&self.lua, &self.world, applied, shared)
            .map_err(|e| e.to_string())?;
        self.stage_timings.entry("apply_delta").or_default().observe(stage);
        // The batch is in the world: what it held back goes on to wait for
        // its handlers (or applies) even when a later step here fails.
        let mut mark = None;
        let events = self.receive_events(applied, previous_sequence, &mut mark);
        super::event_pins::after_events(&self.lua, &self.world, ticket, mark)
            .map_err(|e| e.to_string())?;
        // After the pins recorded their handlers' range: requeued frame
        // callbacks (and, in an Immediate place, the other unstarted work no
        // receipt queued) take sequence numbers past it.
        let immediate = super::immediate_signals::signal_behavior(&self.world).immediate();
        super::frame_phases::receipt_before_unstarted_work(&self.lua, &self.scheduler, receipt_mark, immediate);
        events?;
        Ok((previous_sequence, held))
    }

    fn receive_events(&mut self, delta: &Json, previous_sequence: u64, mark: &mut Option<u64>) -> Result<(), String> {
        self.actor_io
            .queue_delta_events(delta, previous_sequence)
            .map_err(|e| e.to_string())?;
        // `apply_delta` already admitted any catalog change into the world.
        if let Some(responses) = delta.get("animation_responses") {
            playback::complete_animation_requests(&self.lua, responses)
                .map_err(|e| e.to_string())?;
        }
        *mark = scheduler::enqueue_mark(&self.lua);
        super::remotes::process_delta_events(
            &self.lua,
            &self.world,
            delta,
            previous_sequence,
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Keep a received batch's Actor receipts for the next Actor sync.
    fn defer_receipts(&mut self, mut delta: Json, previous: u64) {
        if let Some(actions) = delta["actions"].as_array_mut() {
            for action in actions.drain(..).filter(|a| actor_receipt(a, previous)) {
                self.deferred_receipt_bytes = self.deferred_receipt_bytes.saturating_add(
                    crate::json_bounds::upper_bound(&action, LAG_LIMIT).unwrap_or(LAG_LIMIT + 1));
                self.deferred_receipts.push(action);
            }
        }
    }

    fn request(
        &mut self,
        command: &Json,
        shared: Option<&SharedProjectedWorldView>,
        export_mutations: bool,
        known_status: Option<&Json>,
    ) -> Result<Json, String> {
        let op = command["op"]
            .as_str()
            .ok_or("runtime request needs an operation")?;
        let budget = command
            .get("timeout_ms")
            .and_then(Json::as_u64)
            .unwrap_or(if op == "execute" { 250 } else { 10 });
        if !(1..=2000).contains(&budget) {
            return Err("CPU step budget must be 1..2000 ms".into());
        }
        if op == "render" {
            super::drawing::publish(&self.lua).map_err(|e| e.to_string())?;
            let parts = command.get("parts").and_then(Json::as_bool).unwrap_or(true);
            let frame = gui::render_view(&self.world, parts);
            self.world.borrow_mut().effects.remove("drawing_scene");
            // Move the projected frame. json! would serialize an entire
            // second copy of the nested geometry, effects and GUI.
            let mut reply = json!({"ok":true,"values":[]});
            reply["frame"] = frame.map_err(|e| e.to_string())?;
            super::text_chat::render_bubbles(&self.lua, &self.world, &mut reply["frame"]);
            return Ok(reply);
        }
        if op == "host_io" {
            let result = super::host_io_bindings::command(
                &self.lua,
                command.get("command").ok_or("host I/O command missing")?,
            )?;
            return Ok(json!({"ok":true,"values":[],"persistent":true,"host_io":result}));
        }
        // The app's live control (live_ops): native reads and actions of the
        // world view, input and chat groups, answered without a script step.
        if let Some(name) = op.strip_prefix("live_") {
            return super::live::request(&self.lua, &self.world, name, command);
        }
        let mut started_job = None;
        if let Some(rows) = command.get("text_service_responses") {
            let rows = rows
                .as_array()
                .ok_or("TextService responses must be an array")?;
            super::service_requests::complete_text(&self.lua, &self.world, rows)
                .map_err(|e| e.to_string())?;
        }
        if let Some(responses) = command.get("animation_responses") {
            playback::complete_animation_requests(&self.lua, responses)
                .map_err(|e| e.to_string())?;
        }
        if let Some(responses) = command.get("loaded_animation_responses") {
            playback::complete_loaded_animation_requests(&self.lua, responses)
                .map_err(|e| e.to_string())?;
        }
        let mut engine_pose = None;
        let mut engine_owned = None;
        let mut local_update = None;
        let mut received_changes = Vec::new();
        if !self.lagged.is_empty() {
            let lag = self.replication_lag();
            let now = Instant::now();
            // Never let a projected view overtake an older standalone batch.
            while self.lagged.front().is_some_and(|(arrival, _)|
                shared.is_some() || now.duration_since(*arrival) >= lag)
            {
                let (_, packed) = self.lagged.pop_front().unwrap();
                self.lagged_bytes -= packed.len();
                let delta: Json = serde_json::from_slice(&packed).map_err(|e| e.to_string())?;
                let (previous, applied) = self.receive(&delta, None)?;
                // Move only the event-producing rows into the next Actor
                // sync. A rejected later update cannot lose these receipts.
                self.defer_receipts(applied.unwrap_or(delta), previous);
            }
        }
        match op {
            "init" | "poll" => {}
            "execute" => {
                super::lifecycle::reconcile_only(&self.lua, &self.world).map_err(|e| e.to_string())?;
                let source = command
                    .get("source")
                    .and_then(Json::as_str)
                    .ok_or("execute requires source text")?;
                match self.start(
                    source,
                    MultiValue::new(),
                    budget,
                    command["resume_across_frames"].as_bool().unwrap_or(false),
                ) {
                    Ok(id) => started_job = Some(id),
                    Err(error) => {
                        return Ok(
                            json!({"ok":false,"values":[],"completed":true,"state":"failed","error":error}),
                        )
                    }
                }
            }
            "update" => {
                let delta = command.get("delta").ok_or("update requires delta")?;
                // A frontend's display or input update replicates nothing, so it
                // has no sequence of its own: apply it at the world's current one.
                let local_only = delta.get("sequence").is_none()
                    && delta["actions"].as_array().is_some_and(Vec::is_empty);
                let delta = if local_only {
                    let mut filled = delta.clone();
                    filled["sequence"] = json!(self.world.borrow().sequence);
                    &*local_update.insert(filled)
                } else {
                    delta
                };
                // Only offline, standalone replication is simulated. Display
                // and input commands without a sequence remain immediate.
                if shared.is_none() && !local_only && !self.replication_lag().is_zero()
                    && delta["sequence"].is_u64() && delta["actions"].is_array()
                {
                    if self.lagged.len() >= 256 {
                        return Err("offline replication lag queue is full".into());
                    }
                    let packed = pack_replication(delta, LAG_LIMIT - self.lagged_bytes)?;
                    // Apply local screen changes at the current revision. A
                    // delayed world receipt must never rewind the viewport.
                    if delta.get("display").is_some() || delta.get("viewport").is_some() {
                        let sequence = self.world.borrow().sequence;
                        let mut local = json!({"version":1,"delta":true,"sequence":sequence,"actions":[]});
                        for key in ["display", "viewport"] {
                            if let Some(profile) = delta.get(key) {
                                local[key] = profile.clone();
                            }
                        }
                        world::apply_delta_with_lua(&self.lua, &self.world, &local, None)
                            .map_err(|e| e.to_string())?;
                    }
                    self.lagged_bytes += packed.len();
                    self.lagged.push_back((Instant::now(), packed));
                } else {
                    match self.receive(delta, shared)? {
                        (previous, None) => received_changes.extend(delta["actions"].as_array().unwrap().iter()
                            .filter(|a| actor_receipt(a, previous))),
                        // Without the removals it held back (see `receive`).
                        (previous, Some(applied)) => self.defer_receipts(applied, previous),
                    }
                }
                if let Some(capabilities) = delta.get("input_capabilities") {
                    input::update_capabilities(&self.lua, capabilities)
                        .map_err(|e| e.to_string())?;
                }
                if let Some(events) = delta.get("input_events") {
                    // A Roblox client processes input at the start of its
                    // frame, before the render step and the simulation, and
                    // what the input fired (deferred UserInputService,
                    // ContextActionService and GUI handlers) resumes right
                    // there, a resumption point of its own ("Deferred engine
                    // events"). Run those handlers now: queued behind the
                    // frame's PreAnimation and PreSimulation work, a
                    // PlayerModule that reads its InputActions there set
                    // Humanoid.Jump and MoveDirection before the game's own
                    // InputBegan handler saw the key (live input in
                    // Crossroads, 26 Dec 2026). Work queued before stays
                    // where it was; what doesn't fit the slice runs with it.
                    let report = scheduler::step_phase(&self.lua, &self.scheduler, INPUT_HANDLER_SLICE, || {
                        input::action(&self.lua, &self.world, events)
                    })
                    .map_err(|e| e.to_string())?;
                    if self.input_errors.len() < 64 {
                        self.input_errors.extend(report.errors.into_iter().take(64));
                    }
                }
                if let Some(poses) = delta.get("engine_poses") {
                    engine_pose = Some(
                        movement::apply_engine_poses_with_lua(&self.lua, &self.world, poses)
                            .map_err(|e| e.to_string())?,
                    );
                }
                if let Some(parts) = delta.get("engine_owned_part_updates") {
                    let scope = parts
                        .get("scope")
                        .and_then(Json::as_u64)
                        .ok_or("owned parts require scope")?;
                    let scope = u32::try_from(scope).map_err(|_| "owned part scope overflow")?;
                    engine_owned = Some(
                        movement::apply_engine_owned_parts_with_lua(
                            &self.lua,
                            &self.world,
                            parts,
                            scope,
                        )
                        .map_err(|e| e.to_string())?,
                    );
                }
            }
            "physics_feedback" => {
                let feedback = command.get("feedback").ok_or("physics feedback missing")?;
                let mut prepared_feedback = None;
                if let Some(poses) = command.get("engine_poses") {
                    match movement::prepare_engine_poses(&self.world, poses)
                        .map_err(|e| e.to_string())?
                    {
                        movement::PreparedEnginePoses::NonApplied(non_applied) => {
                            movement::release_stale_predicted_pose(&self.world, poses);
                            engine_pose = Some(non_applied);
                        }
                        movement::PreparedEnginePoses::Ready(writes) => {
                            let prepared =
                                movement::prepare_physics_feedback(&self.world, feedback)
                                    .map_err(|e| e.to_string())?;
                            if matches!(prepared, movement::PreparedPhysicsFeedback::Stale) {
                                movement::hold_predicted_pose(&self.world, poses, false);
                                return Ok(json!({
                                    "ok": true,
                                    "values": [],
                                    "persistent": true,
                                    "engine_pose_result": json!({
                                        "status": "stale_character",
                                        "frames_applied": 0
                                    }),
                                    "feedback_status": "stale_character",
                                }));
                            }
                            prepared_feedback = Some(prepared);
                            let applied = movement::commit_engine_poses_with_lua(
                                &self.lua,
                                &self.world,
                                poses,
                                &writes,
                            )
                            .map_err(|e| e.to_string())?;
                            if applied["status"] == "applied" {
                                movement::hold_predicted_pose(
                                    &self.world,
                                    poses,
                                    command.get("hold_pose") == Some(&Json::Bool(true)),
                                );
                            }
                            engine_pose = Some(applied);
                        }
                    }
                }
                let mut feedback_status = None;
                if engine_pose
                    .as_ref()
                    .is_none_or(|r| r["status"] == "applied")
                {
                    let status = match prepared_feedback {
                        Some(prepared) => movement::commit_prepared_physics_feedback(
                            &self.lua,
                            &self.world,
                            prepared,
                        ),
                        None => movement::apply_physics_feedback_status(
                            &self.lua,
                            &self.world,
                            feedback,
                        ),
                    }
                    .map_err(|e| e.to_string())?;
                    if status == "stale_character" {
                        feedback_status = Some(status);
                    }
                }
                let mut reply = json!({
                    "ok": true,
                    "values": [],
                    "persistent": true,
                    "engine_pose_result": engine_pose,
                });
                if let Some(status) = feedback_status {
                    reply["feedback_status"] = json!(status);
                }
                return Ok(reply);
            }
            "gui_action" => input::action(
                &self.lua,
                &self.world,
                command.get("action").ok_or("GUI action missing")?,
            )
            .map_err(|e| e.to_string())?,
            "chat" => {
                let rows = command
                    .get("responses")
                    .and_then(Json::as_array)
                    .ok_or("chat responses must be an array")?;
                super::service_requests::complete_chat(&self.lua, &self.world, rows)
                    .map_err(|e| e.to_string())?;
            }
            "remote_server_results" => {
                let rows = command
                    .get("responses")
                    .and_then(Json::as_array)
                    .ok_or("remote responses must be an array")?;
                let root_rows = self
                    .actor_io
                    .route_server_results(&self.lua, rows)
                    .map_err(|e| e.to_string())?;
                super::remotes::complete_server_results(&self.lua, &self.world, &root_rows)
                    .map_err(|e| e.to_string())?;
            }
            _ => return Err(format!("unsupported runtime operation: {op}")),
        }
        // A bounded receive batch applies each revision with its own view.
        // Keep notification receipts until its final script step, matching the
        // Python owner's apply-then-poll boundary without merging world views.
        // The pending rows must stay within 2048 and 4 MiB as one JSON array. Their
        // sizes are summed as they come (bounds first, exact only near the limit),
        // instead of copying and measuring the whole list for every delta.
        const DEFERRED_RECEIPT_LIMIT: usize = 4 * 1024 * 1024;
        let rows = self.deferred_receipts.len() + received_changes.len();
        if op == "update" && command["defer_script_step"] == true && rows <= 2048 {
            let array = |sum: usize| sum.saturating_add(2 + rows.saturating_sub(1));
            let added = received_changes.iter().fold(0usize, |sum, row| {
                sum.saturating_add(crate::json_bounds::upper_bound(row, DEFERRED_RECEIPT_LIMIT)
                    .unwrap_or(DEFERRED_RECEIPT_LIMIT + 1))
            });
            let bound = self.deferred_receipt_bytes.saturating_add(added);
            let bytes = if array(bound) <= DEFERRED_RECEIPT_LIMIT {
                Some(bound)
            } else {
                let exact = self.deferred_receipts.iter().chain(received_changes.iter().copied())
                    .map(crate::json_bounds::encoded_len).sum::<usize>();
                (array(exact) <= DEFERRED_RECEIPT_LIMIT).then_some(exact)
            };
            if let Some(bytes) = bytes {
                self.deferred_receipts.extend(received_changes.iter().map(|row| (*row).clone()));
                self.deferred_receipt_bytes = bytes;
                return Ok(json!({"ok":true,"values":[],"script_step_deferred":true}));
            }
        }
        self.deferred_receipt_bytes = 0;
        let pending = std::mem::take(&mut self.deferred_receipts);
        let received_changes = pending.iter().chain(received_changes).collect::<Vec<_>>();
        let mut response = if !export_mutations && !super::actors::has_live_vms(&self.lua) {
            let world = self.world.clone();
            world::internal_frame(&world, || self.pump(budget, &received_changes, false, known_status))?
        } else {
            self.pump(budget, &received_changes, export_mutations, known_status)?
        };
        // Init pumps a frame before the owner can install its data provider.
        // The world marker can arrive before Players.LocalPlayer. Keep the
        // one-shot arrival pending until callbacks can see the destination player.
        if !self.arrival_checked && op != "init"
            && self.world.borrow().snapshot["initial_replication_complete"] == true
            && services::live_local_player(&self.world.borrow()).is_some()
        {
            self.arrival_checked = true;
            services::notify_teleport_arrival(&self.lua, &self.world)
                .map_err(|e| e.to_string())?;
        }
        response["far_nodes_pruned"] = json!(self.nodes_pruned);
        if export_mutations {
            response["destroyed_forgotten"] = json!(self.destroyed_forgotten);
        }
        response["wrappers_compacted"] = json!(self.wrappers_compacted);
        if op == "gui_action" {
            let world = self.world.borrow();
            response["textFocus"] = json!({"id":world.focused_textbox.as_deref().unwrap_or(""),"revision":world.focused_text_revision});
        }
        if let Some(result) = engine_pose {
            response["engine_pose_status"] = result["status"].clone();
            response["engine_pose_frames_applied"] = result["frames_applied"].clone();
        }
        if let Some(result) = engine_owned {
            response["engine_owned_part_status"] = result["status"].clone();
            response["engine_owned_part_frames_applied"] = result["frames_applied"].clone();
        }
        if let Some(id) = started_job {
            response["job_id"] = json!(id);
            response["state"] = json!("running");
            response["completed"] = json!(false);
            let completed = response["completed_jobs"]
                .as_array()
                .and_then(|rows| rows.iter().find(|r| r["job_id"].as_u64() == Some(id)))
                .cloned();
            if let Some(Json::Object(row)) = completed {
                response.as_object_mut().unwrap().extend(row);
            }
        }
        Ok(response)
    }

    /// Character position used by the far-node pruner, without allocating.
    fn own_position(&self) -> Option<[f64; 3]> {
        let trace = std::env::var_os("ROVE_PRUNE_TRACE").is_some();
        let Some(player) = self
            .world
            .borrow()
            .snapshot
            .get("local_player")
            .and_then(Json::as_str)
            .map(str::to_owned)
        else {
            if trace { eprintln!("PRUNE no-local-player"); }
            return None;
        };
        let player = player.as_str();
        let character = super::world::get_property(&self.world, player, "Character")
            .ok()
            .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
        let character = match character {
            Some(character) => character,
            None => {
                // Streaming servers publish the model before the Player ref.
                let workspace = self.world.borrow().services.get("Workspace")?.clone();
                super::world::children(&self.world, &workspace)
                    .into_iter()
                    .find(|child| {
                        self.world
                            .borrow()
                            .nodes
                            .get(child)
                            .is_some_and(|n| n.class_name == "Model" && n.name == player)
                    })?
            }
        };
        // Prefer the root part, then any part of the rig (custom names), then
        // the model pivot for rigs assembled later in the stream.
        let children = super::world::children(&self.world, &character);
        let root = children
            .iter()
            .find(|child| super::world::is_a(&self.world, child, "HumanoidRootPart"))
            .or_else(|| children.iter().find(|child| super::world::is_a(&self.world, child, "BasePart")))
            .cloned();
        let Some(root) = root else {
            if trace { eprintln!("PRUNE no-root char={character}"); }
            return None;
        };
        let cframe = super::world::get_property(&self.world, &root, "CFrame");
        let Ok(cframe) = cframe else {
            if trace { eprintln!("PRUNE no-cframe root={root}"); }
            return None;
        };
        let p = cframe.get("$cframe")?.get("position")?.as_array()?;
        Some([p[0].as_f64()?, p[1].as_f64()?, p[2].as_f64()?])
    }

    /// Release pristine far parts back to their shared records. Runs on a slow
    /// cadence with a bounded budget so a frame never stalls.
    fn prune_far_nodes(&mut self) {
        // Roblox itself streams far geometry out; 384 studs keeps a generous
        // gameplay bubble while still releasing the bulk of a large map.
        const KEEP_RADIUS: f64 = 384.;
        const PER_CALL: usize = 2048;
        if std::env::var_os("ROVE_NO_PRUNE").is_some() {
            return;
        }
        // Each pass scans every record; 1 s still releases up to PER_CALL parts a second.
        let now = Instant::now();
        if now.duration_since(self.last_prune) < Duration::from_millis(1000) {
            return;
        }
        self.last_prune = now;
        // Reads expand received records into cached wrappers that otherwise
        // stay for the session (Grow a Garden: ~40k, ~0.45 KB each); turn
        // those whose header is still their record's back into the record
        // (plus their local data). One that is read again is rebuilt then.
        const COMPACT_PER_CALL: usize = 4096;
        self.wrappers_compacted += self.world.borrow_mut().nodes.compact_wrappers(COMPACT_PER_CALL) as u64;
        self.forget_unreachable_destroyed(now);
        let Some(origin) = self.own_position() else { return };
        let pruned = self.world.borrow_mut().nodes.prune_far(Some(origin), KEEP_RADIUS, PER_CALL);

        self.nodes_pruned += pruned as u64;
    }

    /// Every few seconds (at most once per second during large bursts),
    /// forget destroyed instances no Luau handle in this VM
    /// still holds (the instance cache keeps its handles weakly, so a handle a
    /// script dropped is gone after the next collection). A script that keeps a
    /// destroyed instance can still read it, as on Roblox.
    fn forget_unreachable_destroyed(&mut self, now: Instant) {
        const EVERY: Duration = Duration::from_secs(5);
        let periodic = now.duration_since(self.last_destroyed_sweep) >= EVERY;
        if !super::gc_pacing::native_sweep_due(&self.lua, self.world.borrow().nodes.len(), periodic) {
            return;
        }
        self.last_destroyed_sweep = now;
        let destroyed = self.world.borrow().nodes.destroyed_ids();
        if destroyed.is_empty() {
            return;
        }
        let Ok(cache) = super::world::instance_cache_table(&self.lua, &self.world) else {
            return;
        };
        // A destroyed page a UIPageLayout still reports as CurrentPage stays.
        let pinned: std::collections::HashSet<String> =
            super::gui::stale_page_ids(&self.lua).into_iter().collect();
        let unreachable: Vec<String> = destroyed
            .into_iter()
            .filter(|id| !pinned.contains(id))
            .filter(|id| cache.raw_get::<Value>(id.as_str()).is_ok_and(|handle| handle.is_nil()))
            .collect();
        // Forgetting renumbers the order, which makes Actor worlds and
        // order-keyed caches rebuild once: wait for a batch worth it (a map
        // removed at the end of a round is thousands at once).
        let records = self.world.borrow().nodes.len();
        if unreachable.len() < 1024 && unreachable.len() * 8 < records {
            return;
        }
        self.destroyed_forgotten += self.world.borrow_mut().forget_destroyed(&unreachable) as u64;
    }

    fn pump(
        &mut self,
        budget: u64,
        received_changes: &[&Json],
        export_mutations: bool,
        known_status: Option<&Json>,
    ) -> Result<Json, String> {
        self.reserve_root_memory()?;
        if memory_diagnostics_enabled() {
            thread_local! { static LAST: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) }; }
            let now = Instant::now();
            if LAST.with(|last| last.get().is_none_or(|t| now.duration_since(t) >= Duration::from_secs(30))) {
                LAST.with(|last| last.set(Some(now)));
                luau_heap_report(&self.lua, &format!("pump {:.0}s", now.duration_since(self.started).as_secs_f64()));
            }
        }
        self.prune_far_nodes();
        let total_budget = Duration::from_millis(budget);
        let has_actor_vm = super::actors::has_planned_vm(&self.lua, &self.world);
        let (root_frame_budget, actor_budget) = split_pump_budget(total_budget, has_actor_vm);
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_step).as_secs_f64();
        self.last_step = now;
        let stage = Instant::now();
        services::tick(&self.lua, &self.world).map_err(|e| e.to_string())?;
        super::service_requests::tick(&self.lua, &self.world).map_err(|e| e.to_string())?;
        input::step(&self.lua, &self.world, now, self.started).map_err(|e| e.to_string())?;
        super::idle::step(&self.lua, &self.world, now).map_err(|e| e.to_string())?;
        super::lifecycle::reconcile_only(&self.lua, &self.world).map_err(|e| e.to_string())?;
        super::host_io_bindings::pump(&self.lua).map_err(|e| e.to_string())?;
        super::remotes::cleanup_destroyed_instances(&self.lua, &self.world)
            .map_err(|e| e.to_string())?;
        super::remotes::dispatch_client_invocations(&self.lua, &self.world)
            .map_err(|e| e.to_string())?;
        self.stage_timings.entry("before_frame").or_default().observe(stage);
        let stage = Instant::now();
        // Interactive jobs must remain responsive under a busy game callback
        // queue. Reserve at most a quarter of the root VM slice; unused time
        // remains available to normal frame and background processing.
        let interactive_allowance = root_frame_budget / 4;
        let interactive = scheduler::step_interactive(&self.lua, &self.scheduler, interactive_allowance);
        let mut report = super::frame_phases::step(
            &self.lua, &self.world, &self.scheduler, self.started, elapsed,
            root_frame_budget.saturating_sub(interactive.execution_time.min(interactive_allowance)),
        ).map_err(|e| e.to_string())?;
        report.execution_time += interactive.execution_time;
        report.resumed += interactive.resumed;
        report.completed += interactive.completed;
        report.preempted += interactive.preempted;
        report.errors.extend(interactive.errors);
        report.errors.append(&mut self.input_errors);
        super::event_pins::release_due(&self.lua, &self.world).map_err(|e| e.to_string())?;
        self.stage_timings.entry("frame").or_default().observe(stage);
        let stage = Instant::now();
        let pool = self
            .lua
            .app_data_ref::<super::shared_tables::SharedTableRegistry>()
            .ok_or("shared table pool missing")?
            .clone();
        let mut actor_status = super::actors::step_with_received(
            &self.lua,
            &self.world,
            &pool,
            actor_budget,
            received_changes,
            Some(elapsed),
        )
        .map_err(|e| e.to_string())?;
        self.stage_timings.entry("actors").or_default().observe(stage);
        let stage = Instant::now();
        let script_status = super::lifecycle::reconcile_changed(
            &self.lua, &self.world, if export_mutations { None } else { known_status },
        ).map_err(|e| e.to_string())?;
        super::host_io_bindings::pump(&self.lua).map_err(|e| e.to_string())?;
        let client_replies =
            super::remotes::collect_client_invocations(&self.lua, &self.world, &self.scheduler)
                .map_err(|e| e.to_string())?;
        let active_requests =
            super::remotes::active_requests(&self.lua).map_err(|e| e.to_string())?;
        // Recheck after the step: a script can have created or retired an
        // Actor this frame. With none to serve the root already has the
        // complete, sorted request list and its effects are still in place.
        let mut actor_io = if actor_status.as_array().is_some_and(Vec::is_empty)
            && !self.actor_io.has_pending_work()
            && !super::actors::has_live_vms(&self.lua)
        {
            None
        } else {
            Some(self.actor_io
                .collect_after_step(&self.lua, &self.world, &mut actor_status, &active_requests, &client_replies)
                .map_err(|e| e.to_string())?)
        };
        let active_services = super::service_requests::active_request_ids(&self.lua, &self.world)
            .map_err(|e| e.to_string())?;
        let (thread_integrity, protected_integrity) =
            super::integrity::report(&self.lua).map_err(|e| e.to_string())?;
        self.stage_timings.entry("after_frame").or_default().observe(stage);
        let mut completed = Vec::new();
        let mut finished = Vec::new();
        for (&id, thread) in &self.jobs {
            let outcome = scheduler::take_outcome(&self.scheduler, thread);
            let item = match outcome {
                Some(scheduler::TaskOutcome::Completed(tuple)) => {
                    let captured = tuple
                        .iter()
                        .map(|value| values::result_json(&self.lua, value))
                        .collect::<mlua::Result<Vec<_>>>();
                    match captured {
                        Ok(values) => {
                            json!({"job_id":id,"ok":true,"values":values,"completed":true,"state":"completed"})
                        }
                        Err(error) => {
                            json!({"job_id":id,"ok":false,"values":[],"completed":true,"state":"failed","error":error.to_string()})
                        }
                    }
                }
                Some(scheduler::TaskOutcome::Error(error)) => {
                    json!({"job_id":id,"ok":false,"values":[],"completed":true,"state":"failed","error":error,"timed_out":false})
                }
                Some(scheduler::TaskOutcome::TimedOut(error)) => {
                    json!({"job_id":id,"ok":false,"values":[],"completed":true,"state":"failed","error":error,"timed_out":true})
                }
                Some(scheduler::TaskOutcome::Cancelled) => {
                    json!({"job_id":id,"ok":false,"values":[],"completed":true,"state":"failed","error":"source task cancelled"})
                }
                Some(scheduler::TaskOutcome::Yielded(_)) | None => continue,
            };
            completed.push(item);
            finished.push(id);
        }
        for id in finished {
            self.jobs.remove(&id);
        }
        let mut output = String::new();
        let mut truncated = false;
        for (kind, text) in source_helpers::drain_console(&self.lua) {
            let line = if kind == "warn" {
                format!("WARN: {text}\n")
            } else {
                format!("{text}\n")
            };
            let room = (64usize * 1024).saturating_sub(output.len());
            let mut take = line.len().min(room);
            while !line.is_char_boundary(take) {
                take -= 1;
            }
            output.push_str(&line[..take]);
            truncated |= take < line.len();
        }
        let mut actor_pending = 0usize;
        if let Some(actors) = actor_status.as_array_mut() {
            for actor in actors {
                actor_pending = actor_pending
                    .saturating_add(actor["pending_tasks"].as_u64().unwrap_or(0) as usize);
                let id = actor["actor_id"].as_str().unwrap_or("?").to_owned();
                if let Some(fields) = actor.as_object_mut() {
                    if let Some(Json::String(text)) = fields.remove("output") {
                        if !text.is_empty() {
                            let line = format!("[Actor {id}] {text}");
                            let room = (64usize * 1024).saturating_sub(output.len());
                            let mut take = line.len().min(room);
                            while !line.is_char_boundary(take) {
                                take -= 1;
                            }
                            output.push_str(&line[..take]);
                            truncated |= take < line.len();
                        }
                    }
                    truncated |= fields
                        .remove("output_truncated")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                }
            }
        }
        super::signals::end_frame(&self.lua);
        super::gc_pacing::after_frame(&self.lua, root_frame_budget, report.execution_time);
        let actor_memory = export_mutations.then(|| super::actors::memory_used(&self.lua));
        super::movement::flush_move_to_target(&self.lua, &self.world).map_err(|e| e.to_string())?;
        super::movement::discard_invalid_owned_part_intents(&self.lua,&self.world).map_err(|e|e.to_string())?;
        super::frame_phases::local_physics::before_frame_reply(&self.lua, &self.world);
        let mut effects = self.world.borrow_mut().take_frame_effects(export_mutations);
        // Local mutation records exist for external observers only; nothing in
        // the host replays them from a reply. A script that builds thousands of
        // local instances in one step must not fail the whole reply with
        // "persistent response exceeds 8 MiB", so keep a bounded prefix and
        // report how many records were left out.
        let mutations_truncated = if export_mutations {
            cap_mutation_records(&mut effects)
        } else {
            // Actors and physics have already consumed the original log.
            // Do not expand compact creates, serialize or traverse rows that
            // the owner drops immediately. All other effects are still read.
            effects.remove("mutations");
            0
        };
        // Host I/O and Actor completion can enqueue root work after step().
        // Count the current queues rather than the earlier step report.
        let queues = scheduler::snapshot(&self.scheduler);
        let diagnostics: Vec<Json> = self.jobs.iter().filter_map(|(id,thread)|scheduler::diagnostics(&self.scheduler,thread).map(|d|json!({
            "job_id":id,"scheduler_state":d.state.map(|state|state.as_str()).unwrap_or("unknown"),
            "resume_count":d.resumes,"yield_count":d.yields,"slice_interruptions":d.slice_interruptions,"execution_ms":d.execution_ms
        }))).collect();
        // A typical reply has over 40 fields. Move already-owned arrays
        // directly into the reserved map, without another serialization.
        let mut fields = serde_json::Map::with_capacity(if export_mutations { 48 } else { 40 });
        fields.insert("active_jobs".into(), self.jobs.len().into());
        fields.insert("actor_pending_tasks".into(), actor_pending.into());
        fields.insert("completed_jobs".into(), Json::Array(completed));
        fields.insert("console_events".into(), super::host_io_bindings::drain(&self.lua));
        fields.insert("job_diagnostics".into(), Json::Array(diagnostics));
        fields.insert("ok".into(), true.into());
        fields.insert("output".into(), Json::String(output));
        fields.insert("output_truncated".into(), truncated.into());
        fields.insert("pending_tasks".into(), (queues.pending_tasks + actor_pending).into());
        fields.insert("root_pending_tasks".into(), queues.pending_tasks.into());
        fields.insert("task_errors".into(), report.errors.into());
        fields.insert("values".into(), Json::Array(Vec::new()));
        fields.insert("world_revision".into(), self.world.borrow().sequence.into());
        // The driver consumes the counters and effects, not the public VM
        // memory snapshot. Avoid walking every actor to build that snapshot.
        if let Some(actor_memory) = actor_memory {
            let vm_memory = self.lua.used_memory();
            fields.insert("actor_vm_memory_bytes".into(), actor_memory.into());
            fields.insert("engine_owned_part_feedback_version".into(), 1.into());
            fields.insert("persistent".into(), true.into());
            fields.insert("total_vm_memory_bytes".into(), vm_memory.saturating_add(actor_memory).into());
            fields.insert("vm_memory_bytes".into(), vm_memory.into());
        }
        let mut response = Json::Object(fields);
        // The internal frame driver reads the aggregate queue counts above.
        // Only external polls need the per-queue and owner breakdowns.
        if export_mutations {
            response["root_scheduler"] = json!({"tracked_tasks":queues.active_tasks,"pending_tasks":queues.pending_tasks,
                "ready_tasks":queues.ready,"sleeping_tasks":queues.sleeping,"waiting_tasks":queues.waiting,
                "running_tasks":queues.running,"done_tasks":queues.done,"cancelled_tasks":queues.cancelled,
                "ready_queue_entries":queues.ready_queue_entries,"sleeping_queue_entries":queues.sleeping_queue_entries,
                "callback_task_limit":queues.active_task_limit,"callback_ready_queue_limit":queues.queue_limit});
            response["root_ready_owners"] = json!({"available":queues.ready_owner_attribution_available,
                "owners":[],"total_ready_tasks":queues.ready,"unmapped_queue_entries":queues.ready_queue_entries});
        }
        // Diagnostic-only fields (read from the session's end report, never by
        // scripts or the server): sorting every script and sampled line each frame
        // cost real time, so they are refreshed at most once a second, and the
        // owner keeps the last copy.
        let diagnostics_due = self.last_diagnostics.is_none_or(|at| at.elapsed() >= DIAGNOSTICS_INTERVAL);
        if diagnostics_due {
        self.last_diagnostics = Some(Instant::now());
        // The scripts that have used the most of this client's time so far.
        response["script_cpu_ms"] = {
            let world = self.world.borrow();
            Json::Array(
                scheduler::top_owner_cpu(&self.scheduler, 8)
                    .into_iter()
                    .map(|(owner, ms)| {
                        let name = owner
                            .strip_prefix("script:")
                            .and_then(|id| super::world::instance_full_name(&world, id).ok())
                            .unwrap_or_else(|| owner.to_string());
                        json!({"script": name, "ms": (ms * 10.0).round() / 10.0})
                    })
                    .collect(),
            )
        };
        response["lua_hot_lines"] = Json::Array(
            scheduler::hot_lines(16)
                .into_iter()
                .map(|(line, samples)| json!({"line": line, "samples": samples}))
                .collect(),
        );
        response["host_stage_timings"] = json!(self.stage_timings);
        response["frame_stage_timings"] = super::frame_phases::timings(&self.lua);
        response["actor_stage_timings"] = super::actors::diagnostics(&self.lua).map_err(|e|e.to_string())?;
        }
        let fields = response.as_object_mut().unwrap();
        for key in [
            "mutations",
            "movement_intents",
            "chat_requests",
            "remote_server_events",
            "remote_server_calls",
            "text_service_requests",
            "animation_intents",
        ] {
            fields.insert(key.to_owned(), Json::Array(Vec::new()));
        }
        fields.extend(effects);
        if mutations_truncated > 0 {
            response["mutations_truncated"] = json!(mutations_truncated);
        }
        response["remote_client_replies"] = Json::Array(client_replies);
        for key in ["remote_server_calls", "remote_server_events"] {
            let target = response[key].as_array_mut().ok_or("remote output must be an array")?;
            if let Some(rows) = actor_io.as_mut().and_then(|report| report[key].as_array_mut()) {
                target.append(rows);
            }
        }
        response["active_remote_server_requests"] = match actor_io {
            Some(mut report) => report["active_remote_server_requests"].take(),
            None => active_requests,
        };
        if let Json::Object(fields) = active_services {
            response.as_object_mut().unwrap().extend(fields);
        }
        if let Some(actions) = super::input_actions::replicated_state(&self.world) {
            response["input_actions"] = actions;
        }
        response["actor_runtime"] = actor_status;
        if export_mutations {
            response["actor_message_drops"] =
                json!(super::actors::dropped_messages(&self.lua).map_err(|e| e.to_string())?);
        }
        let signal_report = signals::periodic_diagnostics(&self.lua, Instant::now())
            .map_err(|e| e.to_string())?;
        if export_mutations {
            response["signal_diagnostics"] = json!(signal_report);
            response["idle_control"] = super::idle::report(&self.lua, Instant::now());
        }
        if let Some(status) = script_status {
            response["script_runtime"] = status;
        }
        response["runtime_thread_integrity"] = thread_integrity;
        response["runtime_protected_integrity"] = protected_integrity;
        Ok(response)
    }
}

/// How often a reply carries the diagnostic-only fields.
const DIAGNOSTICS_INTERVAL: Duration = Duration::from_secs(1);

#[allow(dead_code)]
fn empty_snapshot(job_id: &str) -> Json {
    json!({"version":1,"sequence":0,"game":"game","services":{"RunService":"run","Workspace":"workspace"},"nodes":[
        {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{"JobId":job_id}},
        {"id":"run","class_name":"RunService","name":"RunService","parent":"game","properties":{}},
        {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}}
    ]})
}

pub fn run(
    source: &[u8],
    arguments: &[f64],
    snapshot: Option<&[u8]>,
    timeout_ms: u32,
    memory_mb: u32,
) -> Result<Vec<u8>, String> {
    Ok(match snapshot {
        Some(snapshot) => {
            super::standalone::run_with_snapshot(source, arguments, snapshot, timeout_ms, memory_mb)
        }
        None => super::standalone::run(source, arguments, timeout_ms, memory_mb),
    })
}

pub fn run_verified_program(
    program: &crate::program_check::VerifiedProgram,
    job_id: &str,
) -> Result<(Json, Json), String> {
    let normalized = crate::bytecode_format::normalize(program.original_bytes(), None)
        .map_err(|_| "verified-program-format-rejected")?;
    let arguments = program.arguments().map(f64::from);
    Ok((
        run_program_bytes(&normalized.bytes, &arguments, job_id)?,
        normalized.metadata,
    ))
}

// Only authenticated ProgramCheck values and compiler-owned unit fixtures call
// this raw loader. It is deliberately not a public script execution API.
fn run_program_bytes(program: &[u8], arguments: &[f64; 2], job_id: &str) -> Result<Json, String> {
    let uuid = job_id.len() == 36
        && job_id.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    if !uuid
        || arguments.iter().any(|v| !v.is_finite())
        || !(2..=128 * 1024).contains(&program.len())
    {
        return Err("invalid verified program context".into());
    }
    rove_runtime_sys::verify_abi()?;
    let lua = Lua::new();
    lua.set_memory_limit(32 * 1024 * 1024)
        .map_err(|e| e.to_string())?;
    super::integrity::install(&lua).map_err(|e| e.to_string())?;
    super::program_context::install(&lua, job_id).map_err(|e| e.to_string())?;
    for key in [
        "require",
        "loadstring",
        "dofile",
        "loadfile",
        "io",
        "debug",
        "print",
    ] {
        lua.globals()
            .set(key, Value::Nil)
            .map_err(|e| e.to_string())?;
    }
    lua.sandbox(true).map_err(|e| e.to_string())?;
    let timed_out = Rc::new(std::cell::Cell::new(false));
    let timeout_flag = timed_out.clone();
    let deadline = Instant::now() + Duration::from_secs(1);
    lua.set_interrupt(move |_| {
        if Instant::now() >= deadline {
            timeout_flag.set(true);
            Err(mlua::Error::RuntimeError(
                "execution time limit exceeded".into(),
            ))
        } else {
            Ok(mlua::VmState::Continue)
        }
    });
    let execution = (|| -> mlua::Result<Vec<Json>> {
        let function = super::integrity::load_bytecode(&lua, "=verified-program", b"", program)?;
        let thread = lua.create_thread(function)?;
        let tuple: MultiValue = thread.resume((arguments[0], arguments[1]))?;
        if thread.is_resumable() {
            return Err(mlua::Error::RuntimeError("verified program yielded".into()));
        }
        tuple.iter().map(strict_result).collect()
    })();
    let mut response = match execution {
        Ok(values) => json!({"ok":true,"values":values}),
        Err(error) => {
            json!({"ok":false,"values":[],"error":error.to_string(),"timed_out":timed_out.get()})
        }
    };
    let (thread_integrity, protected_integrity) =
        super::integrity::report(&lua).map_err(|e| e.to_string())?;
    response["runtime_thread_integrity"] = thread_integrity;
    response["runtime_protected_integrity"] = protected_integrity;
    if serde_json::to_vec(&response)
        .map_err(|e| e.to_string())?
        .len()
        > MAX_RESULT
    {
        return Err("verified program result exceeds 1 MiB".into());
    }
    Ok(response)
}

fn strict_result(value: &Value) -> mlua::Result<Json> {
    if let Value::Number(number) = value {
        if number.is_finite()
            && number.fract() == 0.0
            && number.abs() <= 9_007_199_254_740_991.0
            && !(*number == 0.0 && number.is_sign_negative())
        {
            return Ok(json!(*number as i64));
        }
    }
    values::strict_result_json(value)
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "session_actor_fairness_tests.rs"]
mod actor_fairness_tests;
