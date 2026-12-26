//! Bounded local dashboard control. No sockets, credentials, or world copies.
use crate::runtime_owner::Runtime;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

pub const MAX_DASHBOARD_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_EVENTS: usize = 128;
const MAX_EVENT_BYTES: usize = 512 * 1024;

enum Command {
    Execute(String),
    Status(u64),
}

#[derive(Default)]
struct State {
    commands: VecDeque<Command>,
    events: VecDeque<(Value, usize)>,
    bytes: usize,
    dropped: u64,
    telemetry: serde_json::Map<String, Value>,
}
#[derive(Default)]
struct Shared {
    generation: AtomicU64,
    leave: AtomicBool,
    ready: AtomicBool,
    state: Mutex<State>,
    /// The app's UI preview, when the frontend attached one.
    ui: std::sync::OnceLock<Arc<crate::ui_preview::UiPreview>>,
    /// Live control (world view, input, chat), when the frontend attached it.
    live: std::sync::OnceLock<Arc<crate::live_ops::LiveOps>>,
    /// Counts user requests that act on the game (console scripts, GUI and
    /// display input); an AFK session returns to full frame rate on a change.
    activity: AtomicU64,
    /// Wakes the VM owner when such a request arrives (set by each AFK session's
    /// runtime; a teleport replaces it).
    waker: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

/// A frontend can submit work without ever owning or blocking the VM thread.
#[derive(Clone, Default)]
pub struct DashboardControl(Arc<Shared>);

impl DashboardControl {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn request_leave(&self) {
        self.0.leave.store(true, Ordering::Release);
    }
    pub fn leave_requested(&self) -> bool {
        self.0.leave.load(Ordering::Acquire)
    }
    pub fn ready(&self) -> bool {
        self.0.ready.load(Ordering::Acquire)
    }
    pub fn execute(&self, source: String) -> Result<(), String> {
        if source.is_empty() || source.len() > MAX_DASHBOARD_SOURCE_BYTES {
            return Err("Console source must be 1 byte to 1 MiB".into());
        }
        self.enqueue(Command::Execute(source))
    }
    pub fn status(&self, job: u64) -> Result<(), String> {
        self.enqueue(Command::Status(job))
    }
    /// Answer UI preview requests (render, GUI, assets, display, screenshots)
    /// through `ui`'s reply sink.
    pub fn attach_ui(&self, ui: Arc<crate::ui_preview::UiPreview>) {
        let _ = self.0.ui.set(ui);
    }
    pub fn ui(&self) -> Option<&Arc<crate::ui_preview::UiPreview>> {
        self.0.ui.get()
    }
    /// Submit one UI preview request; it is always answered through the sink.
    pub fn ui_request(&self, op: &str, request: Value) -> Result<(), String> {
        let ui = self.ui().ok_or("UI preview is unavailable")?;
        let generation = self.0.generation.load(Ordering::Acquire);
        ui.submit_checked(op, request, || self.ready() && !self.leave_requested()
            && self.0.generation.load(Ordering::Acquire) == generation);
        // A render sample only reads the current state; input acts on the game.
        if matches!(op, "ui_gui" | "ui_display") {
            self.note_activity();
        }
        Ok(())
    }
    /// Answer live requests (world view, input, chat; `{"op":"live",...}`)
    /// through `live`'s reply sink.
    pub fn attach_live(&self, live: Arc<crate::live_ops::LiveOps>) {
        let _ = self.0.live.set(live);
    }
    pub fn live(&self) -> Option<&Arc<crate::live_ops::LiveOps>> {
        self.0.live.get()
    }
    /// Submit one live request; it is always answered through the sink.
    pub fn live_request(&self, request: Value) {
        let Some(live) = self.live() else { return };
        let acts = request["action"]
            .as_str()
            .is_some_and(|a| a.starts_with("input.") || a == "chat.send");
        let generation = self.0.generation.load(Ordering::Acquire);
        live.submit(request, || {
            self.ready() && !self.leave_requested() && self.0.generation.load(Ordering::Acquire) == generation
        });
        // Input and chat act on the game: an idle AFK-profile session wakes up.
        if acts {
            self.note_activity();
        }
    }
    /// AFK mode (`--join-only`): no VM runs, so live requests are answered
    /// with why at once.
    pub fn set_presence_only(&self, on: bool) {
        if let Some(live) = self.live() {
            live.set_presence_only(on);
        }
    }
    /// What this worker can do live (null without live control attached).
    pub fn live_capabilities(&self) -> Value {
        self.live().map_or(Value::Null, |live| live.capabilities())
    }
    /// How many user requests that act on the game have arrived so far.
    pub fn activity(&self) -> u64 {
        self.0.activity.load(Ordering::Acquire)
    }
    /// Set by a session that sleeps between frames while idle (AFK mode).
    pub fn set_waker(&self, waker: Box<dyn Fn() + Send + Sync>) {
        if let Ok(mut slot) = self.0.waker.lock() {
            *slot = Some(waker);
        }
    }
    fn note_activity(&self) {
        self.0.activity.fetch_add(1, Ordering::AcqRel);
        if let Ok(slot) = self.0.waker.lock() {
            if let Some(wake) = slot.as_ref() {
                wake();
            }
        }
    }
    fn enqueue(&self, command: Command) -> Result<(), String> {
        let generation = self.0.generation.load(Ordering::Acquire);
        if self.leave_requested() {
            return Err("Session is leaving".into());
        }
        if !self.ready() {
            return Err("Luau is waiting for the live world; try again when ready".into());
        }
        let mut state = self
            .0
            .state
            .lock()
            .map_err(|_| "Console queue unavailable")?;
        if !self.ready() || self.leave_requested()
            || self.0.generation.load(Ordering::Acquire) != generation
        {
            return Err("Session changed before the command was queued".into());
        }
        // Only four source buffers may wait behind a busy script.
        if state.commands.len() >= 4 {
            return Err("Console queue is full; wait for the current scripts".into());
        }
        state.commands.push_back(command);
        drop(state);
        self.note_activity();
        Ok(())
    }
    /// Called after the old runtime stops, before the destination is assigned.
    /// Keep the worker identity and queued events, not the old connection.
    pub fn begin_teleport(&self, place_id: u64, allocation_seq: u64) {
        if let Ok(mut state) = self.0.state.lock() {
            let account = state.telemetry.remove("account");
            state.telemetry.clear();
            if let Some(account) = account {
                state.telemetry.insert("account".into(), account);
            }
            state.telemetry.insert("phase".into(), json!("teleporting"));
            state.telemetry.insert("place_id".into(), place_id.into());
            state.telemetry.insert("allocation_seq".into(), allocation_seq.into());
        }
    }
    pub fn update(&self, fields: Value) {
        if let (Value::Object(fields), Ok(mut state)) = (fields, self.0.state.lock()) {
            state.telemetry.extend(fields);
        }
    }
    /// Quiet frames update three numbers. Keep the existing key storage
    /// instead of allocating and merging another object.
    fn update_frame(&self, vm: &Runtime) {
        let values = [
            ("active_jobs", vm.active_job_count() as u64),
            ("vm_requests", vm.calls),
            ("pending_tasks", vm.pending_task_count()),
        ];
        if let Ok(mut state) = self.0.state.lock() {
            for (name, value) in values {
                if let Some(slot) = state.telemetry.get_mut(name) {
                    *slot = value.into();
                } else {
                    state.telemetry.insert(name.into(), value.into());
                }
            }
        }
    }
    pub fn telemetry(&self) -> Value {
        let (ready, mut result) = self
            .0
            .state
            .lock()
            .map(|mut s| {
                // A teleport can replace the allocation while we wait for
                // this lock. Never use the previous VM's readiness here.
                let ready = self.ready();
                // Discard the loading-only counters before cloning telemetry
                // so long-running sessions don't copy them on every sample.
                if ready {
                    s.telemetry.remove("load_progress");
                }
                (ready, Value::Object(s.telemetry.clone()))
            })
            .unwrap_or_else(|_| (false, json!({})));
        result["luau_ready"] = json!(ready);
        if ready {
            if let Some(stage) = result.get_mut("load_stage") {
                *stage = json!("ready");
            }
        }
        result
    }
    pub fn emit(&self, mut event: Value) {
        let mut bytes = serde_json::to_vec(&event).map_or(usize::MAX, |v| v.len());
        if bytes > 64 * 1024 {
            event = json!({"kind":"notice","message":"Large console result omitted (over 64 KiB); use :status for the job outcome"});
            bytes = 160;
        }
        if let Ok(mut state) = self.0.state.lock() {
            while state.events.len() >= MAX_EVENTS || state.bytes + bytes > MAX_EVENT_BYTES {
                if let Some((_, size)) = state.events.pop_front() {
                    state.bytes -= size;
                    state.dropped += 1;
                } else {
                    break;
                }
            }
            state.bytes += bytes;
            state.events.push_back((event, bytes));
        }
    }
    pub fn drain_events(&self) -> Vec<Value> {
        let Ok(mut state) = self.0.state.lock() else {
            return vec![];
        };
        let mut events: Vec<_> = state.events.drain(..).map(|(v, _)| v).collect();
        state.bytes = 0;
        if state.dropped != 0 {
            events.insert(0, json!({"kind":"notice","message":format!("{} older console events dropped while the display was busy", state.dropped)}));
            state.dropped = 0;
        }
        events
    }
}

/// Lives on the VM owner thread. Both local sandbox and live mode use this.
pub struct DashboardPump {
    control: DashboardControl,
    cursor: u64,
}
impl DashboardPump {
    pub fn new(control: DashboardControl) -> Self {
        Self { control, cursor: 0 }
    }
    /// See `DashboardControl::activity`.
    pub fn activity(&self) -> u64 {
        self.control.activity()
    }
    pub fn poll(&mut self, vm: &mut Runtime, ready: bool) -> Result<(), String> {
        let ready = ready && !self.control.leave_requested();
        self.control.0.ready.store(ready, Ordering::Release);
        if let Some(ui) = self.control.0.ui.get() {
            ui.poll(vm, ready);
        }
        if let Some(live) = self.control.0.live.get() {
            live.poll(vm, ready);
        }
        if ready {
            let command = self
                .control
                .0
                .state
                .lock()
                .map_err(|_| "Console queue unavailable")?
                .commands
                .pop_front();
            if let Some(command) = command {
                match command {
                    Command::Execute(source) => {
                        // One normal authored job per turn; yielding still uses the live scheduler.
                        let response = vm.call(json!({"op":"execute", "source":source, "timeout_ms":50, "resume_across_frames":true}))?;
                        if response["state_lost"] == true {
                            return Err("Console script lost VM state".into());
                        }
                    }
                    Command::Status(id) => {
                        let reply = vm
                            .status(id)
                            .unwrap_or_else(|e| json!({"ok":false,"error":e}));
                        self.control.emit(json!({"kind":"job","reply":reply}));
                    }
                }
            }
        }
        // Equality only: a cursor from a previous VM can require a reset.
        if self.cursor != vm.event_cursor() {
            let events = vm.events(self.cursor);
            self.cursor = events["cursor"].as_u64().unwrap_or(self.cursor);
            if events["overrun"] == true {
                self.control.emit(json!({"kind":"notice","message":"VM console history overran; older output omitted"}));
            }
            if let Some(rows) = events["events"].as_array() {
                for row in rows {
                    self.control.emit(json!({"kind":"runtime","reply":row}));
                }
            }
        }
        self.control.update_frame(vm);
        Ok(())
    }
}
impl Drop for DashboardPump {
    fn drop(&mut self) {
        self.control.0.ready.store(false, Ordering::Release);
        self.control.0.generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut state) = self.control.0.state.lock() {
            state.commands.clear();
            for key in ["load_stage", "load_progress", "active_jobs", "pending_tasks", "vm_requests"] {
                state.telemetry.remove(key);
            }
        }
        if let Some(ui) = self.control.ui() {
            ui.end_session();
        }
        if let Some(live) = self.control.live() {
            live.end_session();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dashboard_rejects_early_and_oversized_commands_and_bounds_backlog() {
        let c = DashboardControl::new();
        assert!(c.execute("return 1".into()).is_err());
        c.0.ready.store(true, Ordering::Release);
        assert!(c
            .execute("x".repeat(MAX_DASHBOARD_SOURCE_BYTES + 1))
            .is_err());
        for _ in 0..4 {
            c.execute("return 1".into()).unwrap();
        }
        assert!(c.execute("return 2".into()).is_err());
        c.request_leave();
        assert!(c.status(1).is_err());
    }
    #[test]
    fn dashboard_samples_readiness_from_the_same_allocation_as_progress() {
        let c = DashboardControl::new();
        let writer = c.clone();
        let publish = std::thread::spawn(move || {
            for seq in 1..=4000 {
                let mut state = writer.0.state.lock().unwrap();
                state.telemetry.insert("allocation_seq".into(), json!(seq));
                state.telemetry.insert("load_stage".into(), json!("world"));
                state.telemetry.insert("load_progress".into(), json!({"world_nodes":seq}));
                writer.0.ready.store(seq % 2 == 1, Ordering::Release);
            }
        });
        while !publish.is_finished() {
            let sample = c.telemetry();
            let Some(seq) = sample["allocation_seq"].as_u64() else { continue };
            assert_eq!(sample["luau_ready"], seq % 2 == 1, "{sample}");
            if seq % 2 == 0 {
                assert_eq!(sample["load_stage"], "world");
                assert_eq!(sample["load_progress"]["world_nodes"], seq);
            } else {
                assert_eq!(sample["load_stage"], "ready");
                assert!(sample.get("load_progress").is_none());
            }
        }
        publish.join().unwrap();
        assert_eq!(c.telemetry()["load_progress"]["world_nodes"], 4000);
    }
    #[test]
    fn dashboard_teleport_discards_previous_server_measurements() {
        let c = DashboardControl::new();
        c.update(json!({"phase":"connected","job_id":"old","account":"fixture",
            "place_id":1,"rtt_ms":42,"connected_seconds":23,"messages_received":130,
            "load_progress":{"world_nodes":20},"active_jobs":3}));
        c.emit(json!({"kind":"notice"}));
        c.begin_teleport(2, 1);
        assert_eq!(c.telemetry(), json!({"phase":"teleporting","place_id":2,
            "account":"fixture","allocation_seq":1,"luau_ready":false}));
        assert_eq!(c.drain_events().len(), 1);
        c.update(json!({"phase":"connecting","job_id":null}));
        assert_eq!(c.telemetry()["allocation_seq"], 1);
    }
    #[test]
    fn dropping_owner_rejects_pending_work_and_resets_load_state() {
        let c = DashboardControl::new();
        let replies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let output = replies.clone();
        c.attach_ui(crate::ui_preview::UiPreview::new(Box::new(move |line| {
            output.lock().unwrap().push(serde_json::from_slice(line).unwrap());
        }), None));
        let pump = DashboardPump::new(c.clone());
        c.0.ready.store(true, Ordering::Release);
        c.update(json!({"load_stage":"runtime","connected_seconds":30,"active_jobs":2,
            "pending_tasks":3,"load_progress":{"world_nodes":10}}));
        assert!(c.telemetry().get("load_progress").is_none());
        c.update(json!({"load_progress":{"world_nodes":11}}));
        c.status(1).unwrap();
        c.ui_request("ui_render", json!({"id":7})).unwrap();
        assert!(replies.lock().unwrap().is_empty());
        drop(pump);
        assert!(!c.ready());
        let rows = replies.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], 7);
        assert_eq!(rows[0]["ok"], false);
        assert!(c.0.state.lock().unwrap().commands.is_empty());
        let data = c.telemetry();
        for key in ["load_stage", "load_progress", "active_jobs", "pending_tasks"] {
            assert!(data.get(key).is_none(), "{key}");
        }
        assert_eq!(data["connected_seconds"], 30);
    }
    #[test]
    fn dashboard_reports_output_loss_and_retains_bounded_events() {
        let c = DashboardControl::new();
        for n in 0..300 {
            c.emit(json!({"kind":"notice", "message":n}));
        }
        let events = c.drain_events();
        assert_eq!(events.len(), MAX_EVENTS + 1);
        assert!(events[0]["message"].as_str().unwrap().contains("172"));
        assert!(c.drain_events().is_empty());
    }
    #[test]
    fn dashboard_runs_real_luau_and_keeps_errors_local_to_the_job() {
        let fixture = serde_json::from_str(include_str!(
            "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
        ))
        .unwrap();
        let mut vm = Runtime::new(fixture, 32).unwrap();
        let c = DashboardControl::new();
        let mut pump = DashboardPump::new(c.clone());
        pump.poll(&mut vm, true).unwrap();
        c.execute("print('dashboard hello'); return 6*7".into())
            .unwrap();
        pump.poll(&mut vm, true).unwrap();
        let output = c.drain_events();
        c.update(json!({"phase":"sandbox","pending_tasks":999999}));
        let cursor = vm.event_cursor();
        vm.step_frame().unwrap();
        pump.poll(&mut vm, true).unwrap();
        assert_eq!(cursor, vm.event_cursor());
        assert!(c.drain_events().is_empty());
        let telemetry = c.telemetry();
        assert_eq!(telemetry["phase"], "sandbox");
        assert_eq!(telemetry["pending_tasks"], vm.events(cursor)["pending_tasks"]);
        assert_eq!(telemetry["active_jobs"], vm.active_job_count() as u64);
        assert_eq!(telemetry["vm_requests"], vm.calls);
        assert!(
            output.iter().any(|r| r["reply"]["values"] == json!([42.0])),
            "{output:?}"
        );
        c.execute("error('console failure')".into()).unwrap();
        pump.poll(&mut vm, true).unwrap();
        assert!(c.drain_events().iter().any(|r| r["reply"]["ok"] == false));
        c.execute("return 'still alive'".into()).unwrap();
        pump.poll(&mut vm, true).unwrap();
        assert!(c
            .drain_events()
            .iter()
            .any(|r| r["reply"]["values"] == json!(["still alive"])));
    }
}
