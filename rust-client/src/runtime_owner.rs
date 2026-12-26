//! one owner for the official luau vm, running in this process.
//! keep the VM on its owner thread. frontends send bounded commands
//! instead of sharing the raw handle or copying the world into another vm.
use crate::animation_assets::{self, AnimationBackend};
use crate::animation_queue::AnimationQueue;
use crate::engine_services::{TextServiceBackend, TextServiceQueue};
use crate::engine_world_view::SharedProjectedWorldView;
use crate::native::Session;
use crate::render_projection::{project_frame, RenderProjection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplyMode {
    Full,
    Control,
    Frame,
}

pub struct Runtime {
    vm: Option<Session>,
    buffer: Vec<u8>,
    pub calls: u64,
    pub actor_vms: usize,
    completed: VecDeque<(u64, Value, usize)>,
    completed_bytes: usize,
    active: BTreeMap<u64, Value>,
    events: EventHistory,
    diagnostics: Value,
    text_backend: Option<Arc<dyn TextServiceBackend>>,
    text_measurements: std::rc::Rc<crate::engine_text_measure::Context>,
    text_service: Option<TextServiceQueue>,
    animation_backend: Arc<dyn AnimationBackend>,
    animation_service: Option<AnimationQueue>,
    local_errors: VecDeque<Value>,
    remote_client_replies: VecDeque<Value>,
    remote_server_events: VecDeque<Value>,
    /// Latest replicated InputAction states (server-authority places only).
    input_actions: Option<Value>,
    haptic_motors: Option<Value>,
    remote_server_calls: VecDeque<Value>,
    remote_server_active: BTreeSet<u64>,
    movement_intents: VecDeque<Value>,
    networked: bool,
    unhandled_effects: BTreeMap<&'static str, u64>,
    render_cache: Option<(Instant, u64, RenderProjection)>,
    render_has_parts: bool,
    render_sample: u64,
    started: Instant,
    original_input_devices: [bool; 2],
    pub(crate) original_gamepad: bool,
    pub(crate) original_touch: bool,
}
impl Runtime {
    pub fn new(snapshot: Value, memory: u32) -> Result<Self, String> {
        Self::with_optional_world(snapshot, memory, None)
    }
    pub fn new_with_shared_world(
        snapshot: Value,
        memory: u32,
        world: &SharedProjectedWorldView,
    ) -> Result<Self, String> {
        Self::with_optional_world(snapshot, memory, Some(world))
    }
    fn with_optional_world(
        snapshot: Value,
        memory: u32,
        world: Option<&SharedProjectedWorldView>,
    ) -> Result<Self, String> {
        let backend = Some(
            Arc::new(crate::engine_services::local_text::LocalTextBackend::default())
                as Arc<dyn TextServiceBackend>,
        );
        Self::with_services(
            snapshot,
            memory,
            backend,
            animation_assets::default_backend(),
            world,
        )
    }
    pub fn with_text_backend(
        snapshot: Value,
        memory: u32,
        text_backend: Option<Arc<dyn TextServiceBackend>>,
    ) -> Result<Self, String> {
        Self::with_services(
            snapshot,
            memory,
            text_backend,
            animation_assets::default_backend(),
            None,
        )
    }
    pub fn with_text_backend_and_shared_world(
        snapshot: Value,
        memory: u32,
        text_backend: Option<Arc<dyn TextServiceBackend>>,
        world: &SharedProjectedWorldView,
    ) -> Result<Self, String> {
        Self::with_services(
            snapshot,
            memory,
            text_backend,
            animation_assets::default_backend(),
            Some(world),
        )
    }
    pub fn with_animation_backend(
        snapshot: Value,
        memory: u32,
        animation_backend: Arc<dyn AnimationBackend>,
        world: Option<&SharedProjectedWorldView>,
    ) -> Result<Self, String> {
        let text = Some(
            Arc::new(crate::engine_services::local_text::LocalTextBackend::default())
                as Arc<dyn TextServiceBackend>,
        );
        Self::with_services(snapshot, memory, text, animation_backend, world)
    }
    pub fn with_services(
        snapshot: Value,
        memory: u32,
        text_backend: Option<Arc<dyn TextServiceBackend>>,
        animation_backend: Arc<dyn AnimationBackend>,
        world: Option<&SharedProjectedWorldView>,
    ) -> Result<Self, String> {
        if !(8..=1536).contains(&memory) {
            return Err("Lua memory limit must be 8..512 MiB".into());
        }
        let text_measurements = crate::engine_text_measure::Context::new(text_backend.clone());
        let mut driver = Self {
            vm: Some(Session::new()),
            buffer: Vec::new(),
            calls: 0,
            actor_vms: 0,
            completed: VecDeque::new(),
            completed_bytes: 0,
            active: BTreeMap::new(),
            events: EventHistory::default(),
            diagnostics: json!({}),
            text_backend,
            text_measurements,
            text_service: None,
            animation_backend,
            animation_service: None,
            local_errors: VecDeque::new(),
            remote_client_replies: VecDeque::new(),
            remote_server_events: VecDeque::new(),
            input_actions: None,
            haptic_motors: None,
            remote_server_calls: VecDeque::new(),
            remote_server_active: BTreeSet::new(),
            movement_intents: VecDeque::new(),
            networked: world.is_some(),
            unhandled_effects: BTreeMap::new(),
            render_cache: None,
            render_has_parts: false,
            render_sample: 0,
            started: Instant::now(),
            original_input_devices: ["KeyboardEnabled", "MouseEnabled"].map(|key| {
                snapshot
                    .get("input_capabilities")
                    .and_then(|v| v.get(key))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            }),
            original_gamepad: snapshot.get("input_capabilities")
                .and_then(|v| v.get("GamepadEnabled")).and_then(Value::as_bool).unwrap_or(false),
            original_touch: snapshot.get("input_capabilities")
                .and_then(|v| v.get("TouchEnabled")).and_then(Value::as_bool).unwrap_or(false),
        };
        #[cfg(feature = "rust-host")]
        if let Some(account) = driver.animation_backend.platform_content_session() {
            driver.with_host_world(|lua, _| {
                lua.set_app_data(account);
                Ok(())
            })?;
        }
        let animation_backend = driver.animation_backend.clone();
        driver.with_host_world(|lua, _| {
            lua.set_app_data(animation_backend);
            Ok(())
        })?;
        let mut command = json!({"op":"init","memory_mb":memory});
        command["snapshot"] = snapshot;
        let result = driver.call_inner(command, ReplyMode::Full, world)?;
        successful(&result)?;
        #[cfg(feature = "rust-host")]
        {
            let backend = driver.animation_backend.clone();
            driver.with_host_world(|lua, _| {
                lua.set_app_data(backend);
                Ok(())
            })?;
        }
        Ok(driver)
    }
    pub fn call(&mut self, command: Value) -> Result<Value, String> {
        self.call_inner(command, ReplyMode::Full, None)
    }
    /// The session's asset backend (the account's own in a live session):
    /// what the live 3D view downloads meshes through, off the owner thread.
    pub(crate) fn asset_backend(&self) -> Arc<dyn AnimationBackend> {
        self.animation_backend.clone()
    }
    /// Install or remove an in-process CaptureService review queue on the
    /// root client. Does not grant access to the gallery. Reconfiguration
    /// cancels outstanding requests; not exposed as a script command.
    #[cfg(feature = "rust-host")]
    pub fn set_capture_review(&mut self, enabled: bool) -> Result<(), String> {
        use crate::rust_host::capture_host;
        self.with_host_world(|lua, world| {
            if enabled {
                capture_host::enable(lua, world);
            } else {
                capture_host::disable(lua);
            }
            Ok(())
        })?.ok_or_else(|| "Client closed".to_owned())
    }

    /// Drain one saved game preview for host review. The host is responsible
    /// for user consent and reporting the outcome. No network I/O is performed.
    #[cfg(feature = "rust-host")]
    pub fn take_capture_review(&mut self) -> Result<Option<crate::rust_host::capture_host::Request>, String> {
        self.with_host_world(|lua, _| {
            crate::rust_host::capture_host::take(lua).map_err(|e| e.to_string())
        })?.ok_or_else(|| "Client closed".to_owned())
    }

    /// Enable host review of rating prompts. Reconfiguration cancels open prompts.
    #[cfg(feature = "rust-host")]
    pub fn set_rating_prompt(&mut self, enabled: bool) -> Result<(), String> {
        self.with_host_world(|lua, _| {
            crate::rust_host::rating_host::configure(lua, enabled);
            Ok(())
        })?.ok_or_else(|| "Client closed".to_owned())
    }

    #[cfg(feature = "rust-host")]
    pub fn take_rating_prompt(&mut self) -> Result<Option<crate::rust_host::rating_host::Request>, String> {
        self.with_host_world(|lua, _| Ok(crate::rust_host::rating_host::take(lua)))?
            .ok_or_else(|| "Client closed".to_owned())
    }

    pub fn call_with_shared_world(
        &mut self,
        command: Value,
        world: &SharedProjectedWorldView,
    ) -> Result<Value, String> {
        self.call_inner(command, ReplyMode::Full, Some(world))
    }
    #[cfg(feature = "rust-host")]
    pub(crate) fn with_host_world<R>(
        &mut self,
        f: impl FnOnce(
            &crate::rust_host::lua_api::Lua,
            &crate::rust_host::world::WorldRef,
        ) -> Result<R, String>,
    ) -> Result<Option<R>, String> {
        let Some(session) = self.vm.as_mut() else {
            return Ok(None);
        };
        session.with_host_world(f)
    }
    /// One native live request (rust_host/live.rs `live_<group>_<verb>`) for
    /// the app's live control (live_ops), straight on the world without a
    /// script step or the full request path: reads and direct world work
    /// only. Answers the request's `data`.
    #[cfg(feature = "rust-host")]
    pub(crate) fn live_native(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        let reply = self
            .with_host_world(|lua, world| crate::rust_host::live::request(lua, world, name, args))?
            .ok_or("Runtime is closed")?;
        Ok(reply.get("data").cloned().unwrap_or(Value::Null))
    }
    #[cfg(not(feature = "rust-host"))]
    pub(crate) fn live_native(&mut self, _name: &str, _args: &Value) -> Result<Value, String> {
        Err("This Rove build has no live control".into())
    }
    /// Whether this runtime is a live game session (not a local sandbox).
    pub(crate) fn is_networked(&self) -> bool {
        self.networked
    }
    fn call_inner(
        &mut self,
        mut command: Value,
        mode: ReplyMode,
        world: Option<&SharedProjectedWorldView>,
    ) -> Result<Value, String> {
        let control = mode == ReplyMode::Control;
        if self.vm.is_none() {
            return Err("Runtime is closed".into());
        }
        let _text_scope = crate::engine_text_measure::enter(&self.text_measurements);
        let operation = command
            .get("op")
            .and_then(Value::as_str)
            .ok_or("Runtime request needs an operation")?
            .to_owned();
        // (A live control request, `live_*`, is answered before the VM looks
        // at service responses: they wait for the next ordinary request.)
        if !matches!(
            operation.as_str(),
            "init" | "render" | "host_io" | "physics_feedback"
        ) && !operation.starts_with("live_") {
            if command.get("loaded_animation_responses").is_some() {
                return Err("Animation loading responses are owned by this runtime".into());
            }
            if command.get("animation_responses").is_none()
                && command
                    .get("delta")
                    .and_then(|v| v.get("animation_responses"))
                    .is_none()
            {
                if let Some(service) = &self.animation_service {
                    let ready = service.drain();
                    if !ready.is_empty() {
                        command["loaded_animation_responses"] = Value::Array(ready);
                    }
                }
            }
            if let Some(service) = &self.text_service {
                let ready = service.drain();
                if !ready.is_empty() {
                    if command.get("text_service_responses").is_some() {
                        return Err("Text service responses are owned by this runtime".into());
                    }
                    command["text_service_responses"] = Value::Array(ready);
                }
            }
        }
        #[cfg(feature = "rust-host")]
        let mut parsed = {
            let known = if mode == ReplyMode::Frame { self.diagnostics.get("script_runtime") } else { None };
            let reply = self.vm.as_mut().unwrap().request_value(&command, world, mode != ReplyMode::Frame, known)?;
            drop(command);
            reply
        };
        #[cfg(not(feature = "rust-host"))]
        let mut parsed: Value = {
            self.buffer.clear();
            serde_json::to_writer(&mut self.buffer, &command).map_err(|e| e.to_string())?;
            drop(command);
            let result = self
                .vm
                .as_mut()
                .unwrap()
                .request_owned_with_world(&self.buffer, world)?;
            serde_json::from_slice(result.as_bytes())
                .map_err(|e| format!("invalid VM reply: {e}"))?
        };
        self.calls += 1;
        // Large one-off source/init frames must not remain resident forever.
        if self.buffer.capacity() > 256 * 1024 {
            self.buffer = Vec::new();
        }
        if !parsed.get("ok").is_some_and(Value::is_boolean)
            || !parsed.get("values").is_some_and(Value::is_array)
        {
            self.close();
            return Err("VM returned an invalid result envelope".into());
        }
        if operation != "render" {
            let mut observed = if control { parsed.clone() } else { Value::Null };
            if control {
                let id = observed.get("job_id").and_then(Value::as_u64);
                for key in ["job_id", "state", "completed", "values"] {
                    observed.as_object_mut().unwrap().remove(key);
                }
                for key in ["completed_jobs", "job_diagnostics"] {
                    if let Some(jobs) = observed.get_mut(key).and_then(Value::as_array_mut) {
                        jobs.retain(|job| job.get("job_id").and_then(Value::as_u64) != id);
                    }
                }
            }
            let observed = if control { &observed } else { &parsed };
            self.remember(observed)?;
            self.observe_services(&parsed)?;
            self.events.record(observed);
            parsed["runtime_sequence"] = json!(self.events.sequence);
        }
        if parsed.get("state_lost").and_then(Value::as_bool) == Some(true) {
            self.close();
        }
        Ok(parsed)
    }
    pub fn poll(&mut self) -> Result<Value, String> {
        // Headless sleeping, not a display, paces this VM: games with a few
        // hundred RenderStepped handlers need far more than one frame's worth
        // of CPU to finish a batch without aborting callbacks mid-flight.
        self.poll_inner(64, ReplyMode::Full)
    }

    /// Advance a worker that observes jobs and events but discards the
    /// direct poll result. Public poll() still exports every mutation.
    pub fn step_frame(&mut self) -> Result<(), String> {
        self.poll_with_budget(64).map(drop)
    }
    /// How long a live session waits between frames (see `FramePacing`).
    pub(crate) fn idle_poll_interval(&self) -> Duration {
        #[cfg(feature = "rust-host")]
        if let Some(handle) = self.vm.as_ref().and_then(Session::fps_cap_handle) {
            let bits = handle.load(std::sync::atomic::Ordering::Acquire);
            if bits != u64::MAX {
                let fps = f64::from_bits(bits);
                if fps == 0.0 {
                    return Duration::from_millis(2);
                }
                if fps.is_finite() && fps > 0.0 {
                    return Duration::from_secs_f64((1.0 / fps).clamp(0.001, 0.250));
                }
            }
        }
        // Roblox's default frame rate is 60.
        cpu_saver_interval().unwrap_or(Duration::from_micros(16_667))
    }
    /// Earliest eligible sleeping task or world cleanup deadline.
    pub(crate) fn next_timer_wake(&self, earliest: Instant) -> Option<Instant> {
        #[cfg(feature = "rust-host")]
        {
            self.vm.as_ref().and_then(|vm| vm.next_timer_wake(earliest))
        }
        #[cfg(not(feature = "rust-host"))]
        {
            None
        }
    }
    /// Whether a submitted (authored or console) script is still running.
    pub(crate) fn has_active_jobs(&self) -> bool {
        !self.active.is_empty()
    }
    /// How many submitted scripts are still running (`summary()["active_jobs"]`).
    pub fn active_job_count(&self) -> usize {
        self.active.len()
    }
    /// Frame driver only. Jobs, service queues and diagnostics are still
    /// collected; callers observing local mutation rows use poll() instead.
    pub(crate) fn poll_with_budget(&mut self, timeout_ms: u32) -> Result<Value, String> {
        self.poll_inner(timeout_ms, ReplyMode::Frame)
    }
    fn poll_inner(&mut self, timeout_ms: u32, mode: ReplyMode) -> Result<Value, String> {
        if !(1..=2000).contains(&timeout_ms) {
            return Err("VM polling budget must be 1..2000 ms".into());
        }
        let mut command = self
            .local_errors
            .pop_front()
            .unwrap_or_else(|| json!({"op":"poll"}));
        command["timeout_ms"] = json!(timeout_ms);
        self.call_inner(command, mode, None)
    }
    pub fn execute_control(&mut self, source: String, timeout_ms: u32) -> Result<Value, String> {
        let response = self.call_inner(
            json!({"op":"execute","source":source,"timeout_ms":timeout_ms}),
            ReplyMode::Control,
            None,
        )?;
        successful(&response)?;
        if response.get("state").and_then(Value::as_str) == Some("running") {
            return Err("Local control did not complete in its execution slice".into());
        }
        Ok(response)
    }
    pub fn own_humanoid_available(&mut self) -> Result<bool, String> {
        let response = self.execute_control(
            "local p=game:GetService('Players').LocalPlayer; local c=p and p.Character; return c~=nil and c:FindFirstChildOfClass('Humanoid')~=nil".into(), 30)?;
        response
            .get("values")
            .and_then(Value::as_array)
            .and_then(|v| v.first())
            .and_then(Value::as_bool)
            .ok_or_else(|| "Own Humanoid lookup returned no result".into())
    }
    fn remember(&mut self, response: &Value) -> Result<(), String> {
        if let Some(active) = response
            .get("active_remote_server_requests")
            .and_then(Value::as_array)
        {
            self.remote_server_active = active
                .iter()
                .map(|id| {
                    id.as_u64()
                        .ok_or_else(|| "Invalid active RemoteFunction token".to_owned())
                })
                .collect::<Result<BTreeSet<_>, _>>()?;
        }
        // The end report tracks only a small subset of the frame. A
        // single scan avoids searching the reply again for every key,
        // most of which are absent between diagnostics intervals.
        if let Some(fields) = response.as_object() {
            for (key, value) in fields {
                if !matches!(key.as_str(),
                    "pending_tasks" | "active_jobs" | "world_revision" | "script_runtime"
                    | "root_pending_tasks" | "actor_pending_tasks" | "runtime_stage_timings_ms"
                    | "host_stage_timings" | "frame_stage_timings" | "actor_stage_timings"
                    | "far_nodes_pruned" | "wrappers_compacted" | "script_cpu_ms" | "lua_hot_lines"
                ) {
                    continue;
                }
                // Keep a compact diagnostic view; full actor/source catalogs
                // and snapshots must never become a second retained world.
                if crate::json_bounds::encoded_within(value, 16 * 1024) {
                    if let Some(slot) = self.diagnostics.get_mut(key) {
                        if slot != value {
                            *slot = value.clone();
                        }
                    } else {
                        self.diagnostics[key] = value.clone();
                    }
                }
            }
        }
        if let Some(actors) = response.get("actor_runtime").and_then(Value::as_array) {
            // Dormant Actor Instances also have diagnostic rows. Count only
            // states the native runtime actually instantiated and stepped.
            self.actor_vms = actors
                .iter()
                .filter(|actor| {
                    actor.get("actor_id").and_then(Value::as_str).is_some()
                        && actor.get("vm_instantiated").and_then(Value::as_bool) == Some(true)
                })
                .count();
        }
        if let Some(jobs) = response.get("completed_jobs").and_then(Value::as_array) {
            for job in jobs {
                self.remember_completion(job);
            }
        }
        if let Some(id) = response.get("job_id").and_then(Value::as_u64) {
            if response.get("state").and_then(Value::as_str) == Some("running") {
                self.active.insert(
                    id,
                    json!({"ok":true,"values":[],"job_id":id,"state":"running"}),
                );
            } else {
                self.remember_completion(response);
            }
        }
        // Diagnostics are observations for this reply only. Clear older
        // scheduler states instead of keeping a stale sleeping/ready label.
        for state in self.active.values_mut() {
            state.as_object_mut().unwrap().remove("scheduler_state");
        }
        if let Some(jobs) = response.get("job_diagnostics").and_then(Value::as_array) {
            for job in jobs {
                if let Some(id) = job.get("job_id").and_then(Value::as_u64) {
                    if self.completed.iter().any(|entry| entry.0 == id) {
                        continue;
                    }
                    let mut status = json!({"ok":true,"values":[],"job_id":id,"state":"running",
                        "scheduler_state":job.get("scheduler_state")});
                    // Preserve measured progress so callers can distinguish a
                    // busy coroutine from one waiting on an external result.
                    for key in [
                        "resume_count",
                        "yield_count",
                        "slice_interruptions",
                        "execution_ms",
                    ] {
                        if let Some(value) = job.get(key).filter(|value| value.is_number()) {
                            status[key] = value.clone();
                        }
                    }
                    self.active.insert(id, status);
                }
            }
        }
        Ok(())
    }
    fn remember_completion(&mut self, job: &Value) {
        let Some(id) = job.get("job_id").and_then(Value::as_u64) else {
            return;
        };
        self.active.remove(&id);
        if self.completed.iter().any(|entry| entry.0 == id) {
            return;
        }
        let mut summary = serde_json::Map::new();
        for key in [
            "ok",
            "values",
            "error",
            "job_id",
            "state",
            "completed",
            "timed_out",
        ] {
            if let Some(value) = job.get(key) {
                summary.insert(key.into(), value.clone());
            }
        }
        let summary = Value::Object(summary);
        let size = serde_json::to_vec(&summary).map_or(usize::MAX, |bytes| bytes.len());
        if size > 1024 * 1024 {
            return;
        }
        while self.completed.len() >= 128 || self.completed_bytes + size > 1024 * 1024 {
            if let Some((_, _, removed)) = self.completed.pop_front() {
                self.completed_bytes -= removed;
            } else {
                break;
            }
        }
        self.completed_bytes += size;
        self.completed.push_back((id, summary, size));
    }
    pub fn status(&self, id: u64) -> Result<Value, String> {
        self.completed
            .iter()
            .find(|entry| entry.0 == id)
            .map(|entry| entry.1.clone())
            .or_else(|| self.active.get(&id).cloned())
            .ok_or("unknown or expired job result".into())
    }
    pub fn original_input_devices(&self) -> [bool; 2] {
        self.original_input_devices
    }

    fn observe_services(&mut self, response: &Value) -> Result<(), String> {
        #[cfg(feature = "rust-host")]
        {
            if self.animation_service.is_none() && AnimationQueue::has_requests(response) {
                self.animation_service = Some(AnimationQueue::new(self.animation_backend.clone())?);
            }
            if let Some(service) = &self.animation_service {
                service.observe(response)?;
            }
        }
        if let Some(active) = response
            .get("active_text_service_requests")
            .and_then(Value::as_array)
        {
            let active = active
                .iter()
                .map(|id| id.as_u64().ok_or("Invalid text request identity"))
                .collect::<Result<Vec<_>, _>>()?;
            let requests = response
                .get("text_service_requests")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if self.text_service.is_none() && !requests.is_empty() {
                self.text_service = Some(
                    TextServiceQueue::new(
                        self.text_backend
                            .clone()
                            .unwrap_or_else(|| Arc::new(UnavailableTextBackend)),
                    )
                    .map_err(|e| e.to_string())?,
                );
            }
            if let Some(service) = &self.text_service {
                service.submit(requests, &active)?;
            }
        }
        // Local snapshot/replay has no server. Complete waiting operations
        // with that real local error rather than hanging or inventing a reply.
        for (field, operation) in [
            ("remote_server_calls", "remote_server_results"),
            ("chat_requests", "chat"),
        ] {
            if self.networked && field == "remote_server_calls" {
                continue;
            }
            if let Some(requests) = response.get(field).and_then(Value::as_array) {
                if requests.len() > 512 {
                    return Err("Host request batch exceeds limit".into());
                }
                let mut results = Vec::with_capacity(requests.len());
                for request in requests {
                    let mut result = json!({"request_id":request.get("request_id"),
                        "error":"No server connection exists in this local runtime"});
                    if operation == "remote_server_results" {
                        result["node"] = request.get("node").cloned().unwrap_or(Value::Null);
                        result["ok"] = json!(false);
                    }
                    results.push(result);
                }
                if !results.is_empty() {
                    if self.local_errors.len() >= 16 {
                        return Err("Host result queue is full".into());
                    }
                    self.local_errors
                        .push_back(json!({"op":operation,"responses":results,"timeout_ms":5}));
                    *self.unhandled_effects.entry(field).or_default() += requests.len() as u64;
                }
            }
        }
        if let Some(items) = response
            .get("remote_client_replies")
            .and_then(Value::as_array)
        {
            self.remote_client_replies.extend(items.iter().cloned());
        }
        if let Some(items) = response
            .get("remote_server_events")
            .and_then(Value::as_array)
        {
            self.remote_server_events.extend(items.iter().cloned());
        }
        if let Some(actions) = response.get("input_actions").filter(|v| v.is_object()) {
            self.input_actions = Some(actions.clone());
        }
        if let Some(devices) = response.get("haptic_motors").and_then(Value::as_object) {
            let pending=self.haptic_motors.get_or_insert_with(|| json!({}));
            for (slot,levels) in devices {
                if let Some(motors)=levels.as_object() {
                    for (key,level) in motors {
                        pending[slot][key]=level.clone();
                    }
                }
            }
        }
        if self.networked {
            if let Some(calls) = response
                .get("remote_server_calls")
                .and_then(Value::as_array)
            {
                if self.remote_server_calls.len() + calls.len() > 512 {
                    return Err("RemoteFunction call queue limit exceeded".into());
                }
                self.remote_server_calls.extend(calls.iter().cloned());
            }
        }
        if self.networked {
            if let Some(intents) = response.get("movement_intents").and_then(Value::as_array) {
                // Each intent supersedes the ones before it, so a full queue drops the oldest
                // instead of ending the session (a long-running script can hold the network
                // side off for a while).
                self.movement_intents.extend(intents.iter().cloned());
                let excess = self
                    .movement_intents
                    .len()
                    .saturating_sub(crate::movement_queue::PENDING_LIMIT);
                if excess > 0 {
                    self.movement_intents.drain(..excess);
                }
            }
        }
        for field in ["animation_intents", "movement_intents"] {
            if self.networked && field == "movement_intents" {
                continue;
            }
            if let Some(items) = response.get(field).and_then(Value::as_array) {
                *self.unhandled_effects.entry(field).or_default() += items.len() as u64;
            }
        }
        Ok(())
    }

    pub fn take_remote_client_replies(&mut self) -> Vec<Value> {
        self.remote_client_replies.drain(..).collect()
    }

    pub fn take_remote_server_events(&mut self) -> Vec<Value> {
        self.remote_server_events.drain(..).collect()
    }

    /// The newest replicated InputAction states, if any arrived since the last call.
    pub fn take_input_actions(&mut self) -> Option<Value> {
        self.input_actions.take()
    }

    /// Local device output only. Never forward with replicated InputActions.
    pub fn take_haptic_motors(&mut self) -> Option<Value> {
        self.haptic_motors.take()
    }

    pub fn take_remote_server_calls(&mut self) -> Vec<Value> {
        self.remote_server_calls.drain(..).collect()
    }

    pub fn take_movement_intents(&mut self) -> Vec<Value> {
        self.take_movement_intents_up_to(crate::movement_queue::BATCH_LIMIT)
    }

    pub(crate) fn take_movement_intents_up_to(&mut self, available: usize) -> Vec<Value> {
        let count = self
            .movement_intents
            .len()
            .min(available)
            .min(crate::movement_queue::BATCH_LIMIT);
        self.movement_intents.drain(..count).collect()
    }

    pub fn active_remote_server_requests(&self) -> BTreeSet<u64> {
        self.remote_server_active.clone()
    }

    pub fn complete_remote_server_results(
        &mut self,
        responses: Vec<Value>,
        timeout_ms: u32,
    ) -> Result<Value, String> {
        if responses.is_empty() || responses.len() > 128 {
            return Err("RemoteFunction result batch must contain 1..128 items".into());
        }
        self.call(json!({"op":"remote_server_results","responses":responses,
            "timeout_ms":timeout_ms}))
    }

    pub(crate) fn pending_task_count(&self) -> u64 {
        self.diagnostics.get("pending_tasks").and_then(Value::as_u64).unwrap_or(0)
    }

    pub(crate) fn event_cursor(&self) -> u64 {
        self.events.sequence
    }

    pub fn events(&self, after: u64) -> Value {
        self.events.read(after, self.pending_task_count())
    }

    pub fn summary(&self) -> Value {
        json!({"ok":true,"values":[],"connected":self.vm.is_some(),"closed":self.vm.is_none(),
            "runtime":"rust_in_process_official_luau","live_game_session":false,
            "engine_host":if cfg!(feature = "rust-host") { "rust" } else { "legacy_cpp" },
            "rust_engine_bindings":if cfg!(feature = "rust-host") {
                &[
                    "world", "typed_values", "attributes", "services", "signals",
                    "scheduler", "script_lifecycle", "actors", "shared_tables", "remotes",
                    "movement", "spatial_queries", "input", "gui", "drawing", "playback",
                    "files", "console", "http", "websockets",
                ][..]
            } else {
                &["class_ancestry","Vector2int16","Vector3int16","Region3int16","PhysicalProperties","Color3","Vector2","InstanceAttributes"][..]
            },
            "elapsed_seconds":self.started.elapsed().as_secs_f64(),"vm_requests":self.calls,
            "actor_vm_count":self.actor_vms,"active_jobs":self.active.len(),
            "cached_job_results":self.completed.len(),"event_bytes":self.events.bytes,
            "diagnostics":self.diagnostics,"unhandled_host_effects":self.unhandled_effects})
    }

    pub fn render(&mut self, after: Option<u64>) -> Result<Value, String> {
        self.render_view(after, true)
    }

    /// `parts: false` samples only the GUI (the frame's `parts` stay empty);
    /// a cached sample that has parts still serves such a request.
    pub fn render_view(&mut self, after: Option<u64>, parts: bool) -> Result<Value, String> {
        // All callers see a sample from this same VM. Cache only its bounded
        // display projection, never a second complete world snapshot.
        if (parts && !self.render_has_parts)
            || self
                .render_cache
                .as_ref()
                .is_none_or(|(at, _, _)| at.elapsed() >= Duration::from_millis(100))
        {
            let mut response = self.call(json!({"op":"render","parts":parts}))?;
            successful(&response)?;
            let frame = response
                .get_mut("frame")
                .ok_or("Runtime did not return a frame")?
                .take();
            // A new measurement need not mean a new image. Reuse only
            // exactly equal, previously validated projections. Comparing
            // the full value includes GUI edits, local assets, effects,
            // input focus and the received sequence (not just part poses).
            let same = parts == self.render_has_parts
                && self.render_cache.as_ref().is_some_and(|(_, _, old)| old.frame() == &frame);
            if same {
                self.render_cache.as_mut().unwrap().0 = Instant::now();
            } else {
                let projection = project_frame(frame).map_err(|e| e.to_string())?;
                self.render_sample = self
                    .render_sample
                    .checked_add(1)
                    .ok_or("Render sequence exhausted")?;
                self.render_cache = Some((Instant::now(), self.render_sample, projection));
                self.render_has_parts = parts;
            }
        }
        let (at, sample, projection) = self.render_cache.as_ref().unwrap();
        if after == Some(*sample) {
            return Ok(
                json!({"ok":true,"unchanged":true,"sample":sample,"age_ms":at.elapsed().as_millis(),"shadowMetrics":true}),
            );
        }
        Ok(
            json!({"ok":true,"frame":projection.frame(),"sample":sample,"age_ms":at.elapsed().as_millis(),"shadowMetrics":true}),
        )
    }

    pub fn render_projection(&self) -> Option<&RenderProjection> {
        self.render_cache.as_ref().map(|(_, _, frame)| frame)
    }

    pub fn observe_render_metrics(&mut self, metrics: &Value) -> Result<(), String> {
        #[cfg(feature = "rust-host")]
        {
            self.with_host_world(|_, world| {
                let mut world = world.borrow_mut();
                let stats = world.snapshot["session_stats"].as_object().cloned().unwrap_or_default();
                let mut stats = stats;
                stats.insert("render_observed".into(), metrics.clone());
                world.snapshot["session_stats"] = Value::Object(stats);
                Ok(())
            })?;
            Ok(())
        }
        #[cfg(not(feature = "rust-host"))]
        {
            let _ = metrics;
            Ok(())
        }
    }

    pub fn take_screenshot_requests(&mut self) -> Result<Vec<Value>, String> {
        #[cfg(feature = "rust-host")]
        {
            Ok(self.with_host_world(|lua, _| {
                crate::rust_host::client_0751::take_screenshot_requests(lua)
            })?.unwrap_or_default())
        }
        #[cfg(not(feature = "rust-host"))]
        {
            Ok(Vec::new())
        }
    }

    pub fn complete_screenshot(&mut self, payload: &Value) -> Result<Value, String> {
        #[cfg(feature = "rust-host")]
        {
            self.with_host_world(|lua, world| {
                crate::rust_host::client_0751::complete_screenshot(lua, world, payload)
            })?.ok_or("Runtime is closed".into())
        }
        #[cfg(not(feature = "rust-host"))]
        {
            let _ = payload;
            Err("Screenshot capture requires the Rust host".into())
        }
    }

    pub fn preview_asset(&mut self, value: &Value) -> Result<Option<Value>, String> {
        #[cfg(feature = "rust-host")]
        {
            self.with_host_world(|lua, _| Ok(crate::rust_host::client_0751::preview_asset(lua, value))).map(|value| value.flatten())
        }
        #[cfg(not(feature = "rust-host"))]
        {
            let _ = value;
            Ok(None)
        }
    }

    pub fn close(&mut self) {
        self.vm.take(); // The selected Session backend owns and closes its VM.
        if let Some(mut queue) = self.text_service.take() {
            queue.close();
        }
        self.animation_service.take();
        self.local_errors.clear();
        self.render_cache = None;
        self.buffer = Vec::new();
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.close();
    }
}

struct UnavailableTextBackend;
impl TextServiceBackend for UnavailableTextBackend {
    fn handle(&self, _: &crate::engine_services::TextRequest) -> Result<Value, String> {
        Err("A local font backend is not configured for this runtime".into())
    }
}

#[derive(Default)]
struct EventHistory {
    sequence: u64,
    bytes: usize,
    entries: VecDeque<(Value, usize)>,
}
impl EventHistory {
    const MAX_BYTES: usize = 512 * 1024;
    fn record(&mut self, response: &Value) {
        let meaningful = response.get("job_id").is_some()
            || response.get("ok") == Some(&json!(false))
            || [
                "output",
                "console_events",
                "task_errors",
                "completed_jobs",
                "chat_outcomes",
            ]
            .iter()
            .any(|key| {
                response.get(key).is_some_and(|v| match v {
                    Value::Array(a) => !a.is_empty(),
                    Value::String(s) => !s.is_empty(),
                    _ => false,
                })
            });
        if !meaningful {
            return;
        }
        self.sequence += 1;
        let mut event = json!({"sequence":self.sequence});
        for key in [
            "ok",
            "output",
            "output_truncated",
            "task_errors",
            "completed_jobs",
            "job_id",
            "state",
            "completed",
            "error",
            "error_type",
            "values",
            "pending_tasks",
            "chat_outcomes",
            "console_events",
        ] {
            if let Some(value) = response.get(key) {
                event[key] = value.clone();
            }
        }
        let mut size = serde_json::to_vec(&event).map_or(usize::MAX, |v| v.len());
        if size > Self::MAX_BYTES {
            // Native replies are independently capped at 1 MiB. If a return
            // value fills one, retain the outcome and explicitly mark omitted
            // detail instead of retaining an oversized history entry.
            for key in [
                "values",
                "completed_jobs",
                "console_events",
                "task_errors",
                "chat_outcomes",
            ] {
                event.as_object_mut().unwrap().remove(key);
            }
            event["details_omitted"] = json!(true);
            size = serde_json::to_vec(&event).map_or(usize::MAX, |v| v.len());
            if size > Self::MAX_BYTES {
                event = json!({"sequence":self.sequence,"ok":response.get("ok"),
                    "job_id":response.get("job_id"),"state":response.get("state"),"details_omitted":true});
                size = serde_json::to_vec(&event).unwrap().len();
            }
        }
        while self.entries.len() >= 256 || self.bytes + size > Self::MAX_BYTES {
            if let Some((_, removed)) = self.entries.pop_front() {
                self.bytes -= removed;
            } else {
                break;
            }
        }
        self.bytes += size;
        self.entries.push_back((event, size));
    }
    fn read(&self, after: u64, pending: u64) -> Value {
        if after == self.sequence {
            // Caught up: no history walk or list of event references.
            let mut reply = serde_json::Map::with_capacity(7);
            reply.insert("cursor".into(), after.into());
            reply.insert("events".into(), Value::Array(Vec::new()));
            reply.insert("ok".into(), true.into());
            reply.insert("overrun".into(), false.into());
            reply.insert("pending_tasks".into(), pending.into());
            reply.insert("reset".into(), false.into());
            reply.insert("values".into(), Value::Array(Vec::new()));
            return Value::Object(reply);
        }
        let reset = after > self.sequence;
        let after = if reset { 0 } else { after };
        let overrun = self
            .entries
            .front()
            .is_some_and(|(e, _)| after.saturating_add(1) < e["sequence"].as_u64().unwrap());
        let entries: Vec<_> = self
            .entries
            .iter()
            .filter(|(e, _)| e["sequence"].as_u64().unwrap() > after)
            .map(|(e, _)| e)
            .collect();
        json!({"ok":true,"values":[],"events":entries,"cursor":self.sequence,
            "reset":reset,"overrun":overrun,"pending_tasks":pending})
    }
}

/// The world a local sandbox client starts in: the small fixture world, with
/// what a joined game has once it has loaded.
///
/// It is complete from the start (`game:IsLoaded()` is true, so
/// `game.Loaded:Wait()` guards in scripts do not hang). A Roblox server gives
/// every character it spawns the default `Animate` LocalScript with its
/// `PlayEmote` BindableFunction, and scripts written for real games read
/// `Character.Animate`. The sandbox has no server, so they are added here when
/// the content folder has Roblox's R15 Animate at the pinned client version
/// (`crate::roblox_content`, set `avatar-scripts`): that script is Roblox's,
/// so it is not in this repository or the binary. Without it the character
/// has no Animate, as before.
pub fn sandbox_snapshot() -> Result<Value, String> {
    static ANIMATE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let animate = ANIMATE.get_or_init(|| {
        animate_script(crate::engine_services::local_text::default_content_root().as_deref())
    });
    sandbox_snapshot_with(animate.as_deref())
}

/// Roblox's R15 Animate script, if the content folder `root` has the pinned file.
fn animate_script(root: Option<&std::path::Path>) -> Option<String> {
    crate::roblox_content::load(root, "avatar-scripts")
        .into_iter()
        .find_map(|(path, text)| (path == "humanoidAnimateR15.lua").then_some(text))
}

fn sandbox_snapshot_with(animate_source: Option<&str>) -> Result<Value, String> {
    let mut snapshot: Value = serde_json::from_str(include_str!(
        "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
    ))
    .map_err(|_| "Local sandbox fixture is invalid")?;
    snapshot["initial_replication_complete"] = json!(true);
    // The replication fixture includes a sample job id. It is still a local
    // client with no server. Don't infer online status from that id.
    snapshot["offline_sandbox"] = json!(true);
    // The compact replication sample predates player UI. PlayerGui is a
    // per-player engine container, not something a LocalScript can create.
    if let Some(player) = snapshot["local_player"].as_str().map(str::to_owned) {
        let nodes = snapshot["nodes"].as_array_mut().ok_or("Sandbox nodes missing")?;
        if !nodes.iter().any(|node| node["parent"] == player && node["class_name"] == "PlayerGui") {
            nodes.push(json!({
                "id": format!("{player}:gui"), "class_name":"PlayerGui", "name":"PlayerGui",
                "parent":player, "properties":{}
            }));
        }
    }
    let Some(source) = animate_source else {
        return Ok(snapshot);
    };
    let character = snapshot["local_player"].as_str().and_then(|player| {
        snapshot["nodes"]
            .as_array()?
            .iter()
            .find(|node| node["id"] == player)?["properties"]["Character"]["$ref"]
            .as_str()
            .map(str::to_owned)
    });
    if let (Some(character), Some(nodes)) = (character, snapshot["nodes"].as_array_mut()) {
        let animate = format!("{character}:animate");
        // A client holds a LocalScript's code, not its text: Source reads empty.
        nodes.push(json!({"id":animate,"class_name":"LocalScript","name":"Animate","parent":character,"properties":{"Source":""}}));
        nodes.push(json!({"id":format!("{animate}:play-emote"),"class_name":"BindableFunction","name":"PlayEmote","parent":animate,"properties":{}}));
        snapshot["script_sources"][animate.as_str()] = json!({"source":source});
    }
    Ok(snapshot)
}

pub fn successful(response: &Value) -> Result<(), String> {
    if response.get("ok") == Some(&Value::Bool(true)) {
        Ok(())
    } else {
        Err(response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("VM operation failed")
            .to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
        ))
        .unwrap()
    }

    /// Polls the sandbox world until its character's Animate is a running script.
    fn animate_starts(snapshot: Value) -> bool {
        let mut runtime = Runtime::new(snapshot, 64).unwrap();
        for _ in 0..400 {
            runtime.poll().unwrap();
            let probe = runtime
                .call(json!({"op":"execute","timeout_ms":1000,"source":r#"
                    local animate = game:GetService("Players").LocalPlayer.Character:FindFirstChild("Animate")
                    if not animate or not animate:FindFirstChild("PlayEmote") then return false end
                    if animate.ClassName ~= "LocalScript" or animate.Source ~= "" then return false end
                    if not animate.PlayEmote:IsA("BindableFunction") then return false end
                    for _, item in getrunningscripts() do
                        if item == animate then return true end
                    end
                    return false
                "#}))
                .unwrap();
            if probe["values"] == json!([true]) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// Without Animate the sandbox adds only the player's UI container,
    /// not a script. The compact source fixture stays unchanged.
    #[test]
    fn sandbox_world_without_the_content_folder_is_the_loaded_fixture() {
        assert_eq!(animate_script(None), None);
        let nowhere =
            std::env::temp_dir().join(format!("rove-no-avatar-content-{}", std::process::id()));
        assert_eq!(animate_script(Some(&nowhere)), None);
        let mut expected = fixture();
        expected["initial_replication_complete"] = json!(true);
        expected["offline_sandbox"] = json!(true);
        let player = expected["local_player"].as_str().unwrap().to_owned();
        expected["nodes"].as_array_mut().unwrap().push(json!({
            "id":format!("{player}:gui"),"class_name":"PlayerGui","name":"PlayerGui",
            "parent":player,"properties":{}
        }));
        assert_eq!(sandbox_snapshot_with(None).unwrap(), expected);
        let mut runtime = Runtime::new(sandbox_snapshot_with(None).unwrap(), 64).unwrap();
        runtime.poll().unwrap();
        let probe = runtime
            .call(json!({"op":"execute","timeout_ms":1000,"source":r#"
                local player = game:GetService("Players").LocalPlayer
                local pg = player.PlayerGui
                assert(pg:IsA("PlayerGui") and pg.Parent == player)
                local button = Instance.new("TextButton", Instance.new("ScreenGui", pg))
                button.Size = UDim2.fromOffset(120, 40)
                assert(pg:GetGuiObjectsAtPosition(20, 20)[1] == button)
                return game:IsLoaded(), player.Character:FindFirstChild("Animate") == nil
            "#}))
            .unwrap();
        assert_eq!(probe["values"], json!([true, true]));
    }

    /// The machinery, with a script this test writes: the character gets an
    /// Animate LocalScript with PlayEmote, and the script runs.
    #[test]
    fn sandbox_character_runs_the_animate_script_it_is_given() {
        let snapshot = sandbox_snapshot_with(Some("while true do task.wait(1) end")).unwrap();
        assert_eq!(snapshot["script_sources"].as_object().unwrap().len(), 1);
        assert!(
            animate_starts(snapshot),
            "the sandbox character's Animate script did not start"
        );
    }

    /// Roblox's own Animate, where this machine has the file.
    #[test]
    fn sandbox_character_has_roblox_default_animate_script_running() {
        let Some(root) = crate::roblox_content::tests::installed(
            "avatar-scripts",
            "sandbox_character_has_roblox_default_animate_script_running",
        ) else {
            return;
        };
        let source = animate_script(Some(&root)).expect("the pinned Animate script");
        let snapshot = sandbox_snapshot_with(Some(&source)).unwrap();
        assert_eq!(snapshot["initial_replication_complete"], true);
        assert!(
            animate_starts(snapshot),
            "the sandbox character's Animate script did not start"
        );
    }

    #[test]
    fn bounded_history_reports_overrun_and_resets_foreign_cursor() {
        let mut history = EventHistory::default();
        for i in 0..300 {
            history.record(&json!({"ok":true,"output":format!("line {i}\n")}));
        }
        assert_eq!(history.entries.len(), 256);
        assert!(history.bytes <= EventHistory::MAX_BYTES);
        let result = history.read(0, 3);
        assert_eq!(result["overrun"], true);
        assert_eq!(result["cursor"], 300);
        let reset = history.read(u64::MAX, 0);
        assert_eq!(reset["reset"], true);
        assert_eq!(reset["events"].as_array().unwrap().len(), 256);
        assert_eq!(history.read(300, 9), json!({"ok":true,"values":[],"events":[],
            "cursor":300,"reset":false,"overrun":false,"pending_tasks":9}));
    }

    #[test]
    fn oversized_result_is_marked_without_growing_the_history_budget() {
        let mut history = EventHistory::default();
        history.record(&json!({"ok":true,"job_id":1,"values":["x".repeat(700_000)]}));
        assert!(history.bytes < 1024);
        assert_eq!(history.read(0, 0)["events"][0]["details_omitted"], true);
    }

    #[test]
    fn one_vm_keeps_shared_globals_results_events_and_closes_once() {
        let mut snapshot = fixture();
        snapshot["input_capabilities"] = json!({"KeyboardEnabled":true,"MouseEnabled":false});
        let mut runtime = Runtime::new(snapshot, 32).unwrap();
        assert_eq!(runtime.original_input_devices(), [true, false]);
        let first = runtime.call(json!({"op":"execute","source":"shared.answer=37; print('owner-ready'); return 1","timeout_ms":250})).unwrap();
        successful(&first).unwrap();
        let next = runtime
            .call(json!({"op":"execute","source":"return shared.answer+5","timeout_ms":250}))
            .unwrap();
        assert_eq!(next["values"], json!([42.0]));
        assert_eq!(
            runtime.status(first["job_id"].as_u64().unwrap()).unwrap()["values"],
            json!([1.0])
        );
        assert!(runtime.events(0).to_string().contains("owner-ready"));
        runtime.close();
        runtime.close();
        assert_eq!(runtime.summary()["connected"], false);
        assert!(runtime.poll().is_err());
    }

    #[test]
    fn control_jobs_do_not_replace_user_history_and_render_stays_local() {
        let mut runtime = Runtime::new(fixture(), 32).unwrap();
        runtime.execute_control("return 7".into(), 30).unwrap();
        assert!(runtime.completed.is_empty());
        assert_eq!(runtime.events(0)["events"], json!([]));
        let first = runtime.render(None).unwrap();
        assert_eq!(first["frame"]["version"], 2);
        let second = runtime.render(first["sample"].as_u64()).unwrap();
        assert_eq!(second["unchanged"], true);
        assert_eq!(runtime.summary()["live_game_session"], false);
    }

    #[test]
    fn identical_preview_resamples_stay_small_but_local_edits_reach_every_viewer() {
        let mut runtime = Runtime::new(fixture(), 32).unwrap();
        let expire = |vm: &mut Runtime| vm.render_cache.as_mut().unwrap().0 -= Duration::from_secs(1);
        let first = runtime.render(None).unwrap();
        let sample = first["sample"].as_u64();
        expire(&mut runtime);
        let second = runtime.render(sample).unwrap();
        assert_eq!(second["unchanged"], true);
        assert_eq!(second["sample"], first["sample"]);
        assert!(second.get("frame").is_none());
        assert!(second.to_string().len() < 128);
        assert_eq!(runtime.render(None).unwrap()["frame"], first["frame"]);
        let setup = runtime
            .call(json!({"op":"execute","timeout_ms":500,"source":r#"
                local gui = Instance.new("ScreenGui",game:GetService("CoreGui"))
                local label = Instance.new("TextLabel",gui)
                label.Name = "LocalNotice"
                label.Size = UDim2.fromOffset(90,20)
                label.Text = "Changed"
            "#}))
            .unwrap();
        successful(&setup).unwrap();
        expire(&mut runtime);
        let edited = runtime.render(sample).unwrap();
        assert_ne!(edited["sample"], first["sample"]);
        assert_eq!(edited["frame"]["sequence"], first["frame"]["sequence"]);
        assert!(edited["frame"]["gui"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["name"] == "LocalNotice"));
        assert_eq!(runtime.render(sample).unwrap()["frame"], edited["frame"]);
        expire(&mut runtime);
        let gui = runtime
            .render_view(edited["sample"].as_u64(), false)
            .unwrap();
        assert_eq!(gui["frame"]["parts"], json!([]));
        let full = runtime.render(gui["sample"].as_u64()).unwrap();
        assert_ne!(full["sample"], gui["sample"]);
        assert_eq!(full["frame"], edited["frame"]);
    }

    #[test]
    fn incremental_service_updates_register_and_remove_luau_services() {
        let mut runtime = Runtime::new(fixture(), 32).unwrap();
        runtime
            .execute_control("shared.beforeService=41".into(), 30)
            .unwrap();
        let created = runtime
            .call(json!({"op":"update","timeout_ms":50,"delta":{
                "version":1,"delta":true,"sequence":1000000,
                "actions":[{"sequence":1000000,"kind":"create","id":"rs","node":{
                    "id":"rs","class_name":"Stats","name":"Stats","parent":"game","properties":{}
                }}],
                "services":{"Stats":"rs"}
            }}))
            .unwrap();
        successful(&created).unwrap();
        let result = runtime
            .execute_control(
                "local s=game:GetService('Stats'); return s.ClassName,s.Parent==game,shared.beforeService+1"
                    .into(),
                30,
            )
            .unwrap();
        assert_eq!(result["values"], json!(["Stats", true, 42.0]));

        let removed = runtime
            .call(json!({"op":"update","timeout_ms":50,"delta":{
                "version":1,"delta":true,"sequence":1000001,
                "actions":[{"sequence":1000001,"kind":"remove","id":"rs"}],
                "services":{"Stats":null,"Workspace":null}
            }}))
            .unwrap();
        successful(&removed).unwrap();
        let result = runtime
            .execute_control("return game:FindService('Workspace')==nil".into(), 30)
            .unwrap();
        assert_eq!(result["values"], json!([true]));
    }

    #[test]
    fn remote_client_replies_are_drained_from_real_luau_callbacks() {
        let mut snapshot = fixture();
        snapshot["nodes"].as_array_mut().unwrap().extend([
            json!({"id":"scope:remote","class_name":"RemoteFunction","name":"TestRemote","parent":"scope:workspace","properties":{}}),
            json!({"id":"scope:callback","class_name":"BindableFunction","name":"AddOne","parent":"scope:workspace","properties":{}}),
        ]);
        let mut runtime = Runtime::new(snapshot, 32).unwrap();
        let bound = runtime.call(json!({"op":"execute","source":
            "local b=game:GetService('Workspace'):FindFirstChild('AddOne'); b.OnInvoke=function(x) return x+1 end; local direct=b:Invoke(2); assert(direct==3); local r=game:GetService('Workspace'):FindFirstChild('TestRemote'); r.OnClientInvoke=function(x) return x+1 end",
            "timeout_ms":50}));
        successful(&bound.unwrap()).unwrap();
        let invoked = runtime
            .call(json!({"op":"update","timeout_ms":50,"delta":{
                "version":1,"delta":true,"sequence":1000000,
                "actions":[{"sequence":1000000,"kind":"event","id":"scope:remote","name":"RemoteOnInvokeClient","arguments":[41,[2]]}]
            }}))
            .unwrap();
        successful(&invoked).unwrap();
        let polled = runtime.poll_with_budget(50).unwrap();
        successful(&polled).unwrap();
        let replies = runtime.take_remote_client_replies();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["node"], "scope:remote");
        assert_eq!(replies[0]["request_id"], 41);
        assert_eq!(replies[0]["ok"], true);
        assert_eq!(replies[0]["values"], json!([3.0]));
        assert!(runtime.take_remote_client_replies().is_empty());
    }

    #[test]
    fn remote_server_events_are_drained_from_real_luau() {
        let mut snapshot = fixture();
        snapshot["nodes"].as_array_mut().unwrap().extend([
            json!({"id":"scope:reliable","class_name":"RemoteEvent","name":"Reliable","parent":"scope:workspace","properties":{}}),
            json!({"id":"scope:unreliable","class_name":"UnreliableRemoteEvent","name":"Unreliable","parent":"scope:workspace","properties":{}}),
        ]);
        let mut runtime = Runtime::new(snapshot, 32).unwrap();
        let result = runtime.call(json!({"op":"execute","timeout_ms":50,"source":
            "local w=game:GetService('Workspace'); w.Reliable:FireServer('hello',2,nil); w.Unreliable:FireServer(true)"}))
            .unwrap();
        successful(&result).unwrap();
        let events = runtime.take_remote_server_events();
        assert_eq!(
            events,
            vec![
                json!({"node":"scope:reliable","arguments":["hello",2.0,null]}),
                json!({"node":"scope:unreliable","arguments":[true]})
            ]
        );
        assert!(runtime.take_remote_server_events().is_empty());
    }

    /// Executed code looks like a native executor's: its `script` is a
    /// nil-parented LocalScript named in its chunk (errors, debug.info), not
    /// the calling script; the Instance metatable has a native __namecall
    /// before any hook; and every way of hooking that __namecall (assigning
    /// the field, hookfunction on it, hookmetamethod) takes effect even after
    /// plain method calls cached the default as absent, and undoes cleanly.
    #[test]
    fn executed_code_has_an_executor_script_and_a_native_namecall() {
        let mut runtime = Runtime::new(fixture(), 32).unwrap();
        let probe = runtime
            .call(json!({"op":"execute","timeout_ms":1000,"source":r#"
                local out = {}
                local function add(v) out[#out + 1] = v end
                add(script.ClassName); add(script.Parent == nil); add(script:GetFullName())
                add(getcallingscript() == nil); add(debug.info(1, "s"))
                add((select(2, pcall(function() error("boom") end))))
                add(rawequal(getgenv().script, script))
                local mt = getrawmetatable(game)
                local default = mt.__namecall
                add(iscclosure(default)); add(debug.info(default, "s")); add(isexecutorclosure(default))
                local ok, missing = pcall(function() return game:NoSuchMember() end)
                add(missing)
                for i = 1, 50 do game:GetService("Workspace") end -- caches the default as absent
                local seen = 0
                setreadonly(mt, false)
                mt.__namecall = newcclosure(function(self, ...) seen += 1; return default(self, ...) end)
                setreadonly(mt, true)
                game:GetService("Workspace")
                add(seen)
                setreadonly(mt, false); mt.__namecall = default; setreadonly(mt, true)
                game:GetService("Workspace")
                add(seen)
                local old; old = hookfunction(default, newcclosure(function(self, ...) seen += 10; return old(self, ...) end))
                local ws = game:GetService("Workspace")
                add(seen); add(ws == workspace)
                restorefunction(default)
                game:GetService("Workspace")
                add(seen)
                local method
                local original; original = hookmetamethod(game, "__namecall", function(...)
                    method = getnamecallmethod(); return original(...)
                end)
                add(iscclosure(mt.__namecall)); add(rawequal(original, default))
                game:GetService("Workspace")
                add(method)
                hookmetamethod(game, "__namecall", original)
                add(rawequal(mt.__namecall, default))
                -- Roblox's metatable is read-only and has no __gc; a bare
                -- newcclosure has no debug name, like other [C] functions.
                add(isreadonly(mt)); add(rawget(mt, "__gc") == nil)
                add(pcall(function() mt.__index = nil end) == false)
                add(debug.info(newcclosure(function() end), "n"))
                return table.unpack(out)
            "#}))
            .unwrap();
        successful(&probe).unwrap();
        assert_eq!(
            probe["values"],
            json!([
                "LocalScript", true, "LocalScript", true, "LocalScript",
                "LocalScript:6: boom", true,
                true, "[C]", false,
                "NoSuchMember is not a valid member of DataModel \"Game\"",
                1.0, 1.0, 11.0, true, 11.0,
                true, true, "GetService", true,
                true, true, true, ""
            ])
        );
    }

    #[test]
    fn humanoid_move_intents_are_drained_from_real_luau() {
        let mut snapshot = fixture();
        snapshot["nodes"].as_array_mut().unwrap().push(
            json!({"id":"scope:humanoid","class_name":"Humanoid","name":"Humanoid","parent":"scope:workspace","properties":{}}),
        );
        let mut runtime = Runtime::new(snapshot, 32).unwrap();
        runtime.networked = true;
        let result = runtime
            .call(json!({"op":"execute","timeout_ms":50,"source":
            "local h=game:GetService('Workspace').Humanoid; h:Move(Vector3.new(2,0,1),false); h:Move(Vector3.new(0,0,-1),true); game:GetService('Players').LocalPlayer:Move(Vector3.new(1,0,0),false); h.Jump=true; h:MoveTo(Vector3.new(4,0,0))"}))
            .unwrap();
        successful(&result).unwrap();
        let mut intents = runtime.take_movement_intents();
        assert_eq!(intents.len(), 5);
        // Humanoid:Move carries the Humanoid's facing settings for the predictor.
        let facing = intents[0]
            .as_object_mut()
            .unwrap()
            .remove("facing")
            .unwrap();
        assert_eq!(facing["humanoid_id"], "scope:humanoid");
        // The cursor counts the world mutations before the intent: the first
        // execution creates executed code's `script` (a nil-parented local
        // LocalScript), which is one mutation row.
        assert_eq!(
            intents[0],
            json!({
                "sequence":1,"kind":"Move","instance_id":"scope:humanoid",
                "vector":[2.0,0.0,1.0],"relative_to_camera":false,"mutation_cursor":1
            })
        );
        assert_eq!(intents[1]["sequence"], 2);
        assert_eq!(intents[1]["vector"], json!([0.0, 0.0, -1.0]));
        assert_eq!(intents[1]["relative_to_camera"], true);
        assert_eq!(
            intents[1]["camera"]["rotation"].as_array().unwrap().len(),
            9
        );
        assert_eq!(intents[2]["sequence"], 3);
        assert_eq!(intents[2]["instance_id"], "scope:player-1");
        assert_eq!(intents[2]["vector"], json!([1.0, 0.0, 0.0]));
        assert_eq!(intents[2]["relative_to_camera"], false);
        assert_eq!(intents[3]["sequence"], 4);
        assert_eq!(intents[3]["kind"], "Jump");
        assert_eq!(intents[3]["instance_id"], "scope:humanoid");
        assert!(intents[3]["jump_settings"].is_object());
        assert_eq!(intents[4]["sequence"], 5);
        assert_eq!(intents[4]["kind"], "MoveTo");
        assert_eq!(intents[4]["instance_id"], "scope:humanoid");
        assert_eq!(intents[4]["vector"], json!([4.0, 0.0, 0.0]));
        assert!(runtime.take_movement_intents().is_empty());
    }

    #[test]
    fn datetime_formats_universal_and_local_time_inside_luau() {
        let mut runtime = Runtime::new(fixture(), 32).unwrap();
        let result = runtime
            .execute_control(
                r#"
                local d=DateTime.fromUnixTimestampMillis(1577934245006)
                local localD=DateTime.fromLocalTime(2020,1,2,3,4,5,6)
                -- Roblox (checked): both arguments are required, '%' is
                -- plain text and a locale without a config formats as en-us.
                assert(not pcall(function()return d:FormatUniversalTime('YYYY')end))
                return d:FormatUniversalTime('YYYY-MM-DD HH:mm:ss.SSS','en-us'),
                    d:FormatUniversalTime('dddd ddd MMMM MMM D DDDD hh A LTS','en-us'),
                    localD:FormatLocalTime('YYYY-MM-DD HH:mm:ss','en-us'),
                    d:FormatUniversalTime('literal %% %Y [YYYY] YYYY','zz'),
                    d:FormatUniversalTime('LLLL','en-gb')
                "#
                .into(),
                50,
            )
            .unwrap();
        assert_eq!(
            result["values"],
            json!([
                "2020-01-02 03:04:05.006",
                "Thursday Thu January Jan 2 002 03 AM 3:04:05 AM",
                "2020-01-02 03:04:05",
                "1/2/2020iteram1/2/2020 %% %Y YYYY 2020",
                "Thursday, 2 January 2020 03:04"
            ])
        );
    }

    #[test]
    #[cfg(feature = "rust-host")]
    fn unchanged_script_details_stay_available_when_internal_frames_omit_them() {
        let mut runtime = Runtime::new(fixture(), 32).unwrap();
        let status = runtime.poll().unwrap()["script_runtime"].clone();
        assert!(status.is_object());
        let frame = runtime.poll_with_budget(64).unwrap();
        assert!(frame.get("script_runtime").is_none());
        assert_eq!(runtime.summary()["diagnostics"]["script_runtime"], status);
        assert_eq!(runtime.poll().unwrap()["script_runtime"], status);

        // A driver with stale information must receive the current status.
        runtime.diagnostics["script_runtime"] = Value::Null;
        assert_eq!(runtime.poll_with_budget(64).unwrap()["script_runtime"], status);
        assert_eq!(runtime.summary()["diagnostics"]["script_runtime"], status);
    }

    #[test]
    #[cfg(feature = "rust-host")]
    fn private_frames_skip_public_snapshots_without_losing_counters() {
        let mut runtime = Runtime::new(fixture(), 32).unwrap();
        let first = runtime.poll().unwrap();
        let frame = runtime.poll_with_budget(64).unwrap();
        let next = runtime.poll().unwrap();
        for field in [
            "actor_vm_memory_bytes", "vm_memory_bytes", "total_vm_memory_bytes",
            "engine_owned_part_feedback_version", "persistent", "actor_message_drops",
            "destroyed_forgotten", "idle_control",
        ] {
            assert!(frame.get(field).is_none(), "{field}");
            assert!(first.get(field).is_some() && next.get(field).is_some(), "{field}");
        }
        for report in [&first, &next] {
            assert_eq!(report["persistent"], true);
            assert_eq!(report["engine_owned_part_feedback_version"], 1);
            assert_eq!(report["total_vm_memory_bytes"].as_u64().unwrap(),
                report["vm_memory_bytes"].as_u64().unwrap()
                    + report["actor_vm_memory_bytes"].as_u64().unwrap());
        }
        for field in [
            "active_jobs", "pending_tasks", "actor_pending_tasks", "root_pending_tasks",
            "world_revision", "far_nodes_pruned", "wrappers_compacted",
        ] {
            assert!(frame[field].is_u64(), "{field}");
        }
    }

    #[test]
    #[cfg(feature = "rust-host")]
    fn frame_driver_keeps_counts_but_only_public_polls_export_logs_and_queue_details() {
        let mut runtime = Runtime::new(fixture(), 32).unwrap();
        let started = runtime.call(json!({
            "op":"execute", "timeout_ms":1000,
            "source":r#"
                local step = game:GetService("RunService").Heartbeat
                local p = Instance.new("Part")
                p.Anchored = true
                for x=1,4 do
                    step:Wait()
                    p.CFrame = CFrame.new(x, 42, 0)
                    assert(p.Position.X == x)
                end
                return p.Position.X
            "#
        })).unwrap();
        successful(&started).unwrap();
        let id = started["job_id"].as_u64().unwrap();
        assert_eq!(started["completed"], false);
        // execute pumps the first Heartbeat before returning the job.
        let positions = |reply: &Value| {
            reply["mutations"].as_array().unwrap().iter()
                .filter(|row| row["property"] == "Position")
                .map(|row| row["value"]["$vector3"][0].as_f64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(positions(&started), [1.0]);
        for x in 2..=4 {
            let reply = if x == 3 { runtime.poll_with_budget(64) } else { runtime.poll() }.unwrap();
            successful(&reply).unwrap();
            assert!(reply["root_pending_tasks"].is_u64());
            for name in ["root_scheduler", "root_ready_owners", "signal_diagnostics"] {
                assert_eq!(reply.get(name).is_some_and(Value::is_object), x != 3);
            }
            if x == 3 {
                assert!(reply["mutations"].as_array().unwrap().is_empty());
                assert!(reply.get("mutations_truncated").is_none());
            } else {
                assert_eq!(positions(&reply), [f64::from(x)]);
            }
        }
        let status = runtime.status(id).unwrap();
        assert_eq!(status["completed"], true);
        assert_eq!(status["values"], json!([4.0]));
    }

    #[test]
    fn yielded_authored_work_keeps_its_execution_slice_when_polled() {
        let mut runtime = Runtime::new(fixture(), 32).unwrap();
        let submitted=runtime.call(json!({"op":"execute","timeout_ms":50,"source":
            "task.wait(0.1); local untilTime=os.clock()+0.015; while os.clock()<untilTime do end; return 42"
        })).unwrap();
        successful(&submitted).unwrap();
        let id = submitted["job_id"].as_u64().unwrap();
        assert_eq!(submitted["completed"], false);
        std::thread::sleep(std::time::Duration::from_millis(120));
        successful(&runtime.poll_with_budget(50).unwrap()).unwrap();
        let result = runtime.status(id).unwrap();
        assert_eq!(result["completed"], true, "{result}");
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["values"], json!([42.0]));
        assert!(runtime.poll_with_budget(0).is_err());
        assert!(runtime.poll_with_budget(2001).is_err());
    }
}

/// Opt-in CPU saver (`ROVE_CPU_SAVER=1` for 30 frames per second, or a frame
/// rate from 5 to 59): live sessions run fewer frames when no FPS cap was set.
/// Scripts then see a slower client (Heartbeat's step grows to match), as on a
/// low-end device; every frame still runs in full. Off by default.
fn cpu_saver_interval() -> Option<Duration> {
    static INTERVAL: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *INTERVAL.get_or_init(|| {
        let text = std::env::var("ROVE_CPU_SAVER").ok()?;
        let fps = match text.trim() {
            "" | "0" | "off" | "false" => return None,
            "1" | "on" | "true" => 30.0,
            other => other
                .parse::<f64>()
                .ok()
                .filter(|fps| (5.0..60.0).contains(fps))?,
        };
        Some(Duration::from_secs_f64(1.0 / fps))
    })
}
