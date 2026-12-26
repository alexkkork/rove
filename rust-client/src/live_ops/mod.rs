//! Live control of a running session from the app (features wave A): the
//! world view behind the minimap, player input ("drive") and in-game chat.
//!
//! The worker's JSON-lines protocol (see ~/relcheck/features/arch.md):
//! - request, on stdin:
//!   `{"op":"live","id":<u64 or string up to 64>,"action":"<group>.<verb>","args":{...}}`
//! - its one reply, on stdout:
//!   `{"kind":"live_reply","id":<same>,"ok":true,"data":<value>}` or
//!   `{"kind":"live_reply","id":<same>,"ok":false,"error":"<words>"}`
//! - pushed while something is subscribed or happening, on stdout:
//!   `{"kind":"live_event","event":"<name>","data":{...}}`
//!
//! Groups (features wave C adds `explore.*` and `scene.*`, see
//! ~/relcheck/features/wave-c-arch.md): `world.*` (world.rs: snapshots, the map, subscriptions),
//! `input.*` (input.rs: keys, mouse, movement, walk-to), `chat.*` (chat.rs:
//! the chat log, sending, the message stream). `live.status` is answered here.
//!
//! Requests are checked and queued on any thread and run on the VM owner
//! thread between frames (`poll`, called by the dashboard pump), like the UI
//! preview; every request gets exactly one reply. A session in AFK mode
//! (`--join-only`) has no VM: its requests are answered at once with why.
pub mod chat;
/// `explore.*`: the game explorer (features wave C, C1).
pub mod explore;
pub mod input;
/// `scene.*`: the live 3D view's stream (features wave C, C2).
pub mod scene;
pub mod world;

use crate::runtime_owner::Runtime;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

/// Writes one serialized line (without the newline) to the app.
pub type Sink = Box<dyn Fn(&[u8]) + Send + Sync>;
/// What a group calls to push a `live_event`.
pub type Emit<'a> = &'a dyn Fn(&str, Value);

const MAX_QUEUED: usize = 64;
const MAX_ARGS_BYTES: usize = 32 * 1024;
/// Replies carry snapshots and maps; events stay small (they are pushed).
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = 256 * 1024;
const WAITING: &str = "Luau is waiting for the live world; try again when ready";
const PRESENCE_ONLY: &str = "This client is in AFK mode: it runs no scripts and keeps no world, so there is nothing to show or control";

struct Request {
    id: Value,
    action: String,
    args: Value,
}

/// Each group's state, kept on the owner thread across frames.
#[derive(Default)]
pub struct Groups {
    pub world: world::State,
    pub input: input::State,
    pub chat: chat::State,
    pub explore: explore::State,
    pub scene: scene::State,
}

pub struct LiveOps {
    sink: Sink,
    queued: AtomicUsize,
    queue: Mutex<VecDeque<Request>>,
    groups: Mutex<Groups>,
    presence_only: AtomicBool,
}

impl LiveOps {
    pub fn new(sink: Sink) -> Arc<Self> {
        Arc::new(Self {
            sink,
            queued: AtomicUsize::new(0),
            queue: Mutex::new(VecDeque::new()),
            groups: Mutex::new(Groups::default()),
            presence_only: AtomicBool::new(false),
        })
    }

    /// The protocol op this module answers.
    pub fn handles(op: &str) -> bool {
        op == "live"
    }

    /// AFK mode (`--join-only`): no VM, so every request but `live.status`
    /// is answered at once with why.
    pub fn set_presence_only(&self, on: bool) {
        self.presence_only.store(on, Ordering::Release);
    }

    /// What this worker can do live, for `live.status` and its telemetry.
    pub fn capabilities(&self) -> Value {
        json!({
            "world": world::CAPABLE,
            "input": input::CAPABLE,
            "chat": chat::CAPABLE,
            "explore": explore::CAPABLE,
            "scene": scene::CAPABLE,
            "presence_only": self.presence_only.load(Ordering::Acquire),
        })
    }

    /// Accept one request line (any thread). `ready`: the VM takes work now;
    /// it is read under the queue lock, so a request never lands in the
    /// queue of a session that has just ended.
    pub fn submit(&self, mut request: Value, ready: impl Fn() -> bool) {
        let id = match request.get_mut("id").map(Value::take) {
            Some(id) if id.is_u64() || id.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 64) => id,
            _ => return self.reply(Value::Null, Err("A live request needs an id".into())),
        };
        let action = match request.get("action").and_then(Value::as_str) {
            Some(action) if !action.is_empty() && action.len() <= 64 && action.contains('.') => action.to_owned(),
            _ => return self.reply(id, Err("A live request needs an action like world.snapshot".into())),
        };
        let args = request.get_mut("args").map(Value::take).unwrap_or_else(|| json!({}));
        if !args.is_object() {
            return self.reply(id, Err("A live request's args must be an object".into()));
        }
        if serde_json::to_vec(&args).map_or(usize::MAX, |b| b.len()) > MAX_ARGS_BYTES {
            return self.reply(id, Err("That live request is too large".into()));
        }
        if action == "live.status" {
            return self.reply(id, Ok(self.capabilities()));
        }
        if self.presence_only.load(Ordering::Acquire) {
            return self.reply(id, Err(PRESENCE_ONLY.into()));
        }
        let group = action.split('.').next().unwrap_or("");
        if !matches!(group, "world" | "input" | "chat" | "explore" | "scene") {
            return self.reply(id, Err(format!("Unknown live action {action}")));
        }
        let Ok(mut queue) = self.queue.lock() else {
            return self.reply(id, Err("The live request queue is unavailable".into()));
        };
        if !ready() {
            drop(queue);
            return self.reply(id, Err(WAITING.into()));
        }
        if queue.len() >= MAX_QUEUED {
            drop(queue);
            return self.reply(id, Err("This client is busy; wait for its earlier requests".into()));
        }
        queue.push_back(Request { id, action, args });
        self.queued.store(queue.len(), Ordering::Release);
    }

    /// Run queued requests, then let each group do its per-frame work
    /// (subscriptions, held keys, the chat stream). VM owner thread only.
    pub fn poll(&self, vm: &mut Runtime, ready: bool) {
        let batch: Vec<Request> = if self.queued.load(Ordering::Acquire) == 0 {
            Vec::new()
        } else {
            match self.queue.lock() {
                Ok(mut queue) => {
                    self.queued.store(0, Ordering::Release);
                    queue.drain(..).collect()
                }
                Err(_) => Vec::new(),
            }
        };
        let Ok(mut groups) = self.groups.lock() else {
            for request in batch {
                self.reply(request.id, Err("Live state is unavailable".into()));
            }
            return;
        };
        let emit = |event: &str, data: Value| self.event(event, data);
        for request in batch {
            let result = if !ready {
                Err(WAITING.to_owned())
            } else {
                let (group, verb) = request.action.split_once('.').unwrap_or(("", ""));
                match group {
                    "world" => world::run(&mut groups.world, vm, verb, &request.args, &emit),
                    "input" => input::run(&mut groups.input, vm, verb, &request.args, &emit),
                    "chat" => chat::run(&mut groups.chat, vm, verb, &request.args, &emit),
                    "explore" => explore::run(&mut groups.explore, vm, verb, &request.args, &emit),
                    "scene" => scene::run(&mut groups.scene, vm, verb, &request.args, &emit),
                    _ => Err(format!("Unknown live action {}", request.action)),
                }
            };
            self.reply(request.id, result);
        }
        if ready {
            world::tick(&mut groups.world, vm, &emit);
            input::tick(&mut groups.input, vm, &emit);
            chat::tick(&mut groups.chat, vm, &emit);
            explore::tick(&mut groups.explore, vm, &emit);
            scene::tick(&mut groups.scene, vm, &emit);
        }
    }

    /// The session's VM ended (a teleport, leaving): fail what waits and
    /// forget every group's state. The next session starts clean.
    pub fn end_session(&self) {
        let pending = match self.queue.lock() {
            Ok(mut queue) => {
                self.queued.store(0, Ordering::Release);
                std::mem::take(&mut *queue)
            }
            Err(_) => VecDeque::new(),
        };
        for request in pending {
            self.reply(request.id, Err("The session ended before this live request ran".into()));
        }
        if let Ok(mut groups) = self.groups.lock() {
            world::reset(&mut groups.world);
            input::reset(&mut groups.input);
            chat::reset(&mut groups.chat);
            explore::reset(&mut groups.explore);
            scene::reset(&mut groups.scene);
        }
    }

    fn reply(&self, id: Value, result: Result<Value, String>) {
        let mut line = match result {
            Ok(data) => json!({"kind":"live_reply","id":id,"ok":true,"data":data}),
            Err(error) => json!({"kind":"live_reply","id":id,"ok":false,"error":error}),
        };
        let mut bytes = serde_json::to_vec(&line).unwrap_or_default();
        if bytes.len() > MAX_REPLY_BYTES {
            line = json!({"kind":"live_reply","id":line["id"].take(),"ok":false,"error":"The answer was too large to send"});
            bytes = serde_json::to_vec(&line).unwrap_or_default();
        }
        (self.sink)(&bytes);
    }

    fn event(&self, event: &str, data: Value) {
        let line = json!({"kind":"live_event","event":event,"data":data});
        let Ok(bytes) = serde_json::to_vec(&line) else { return };
        if bytes.len() <= MAX_EVENT_BYTES {
            (self.sink)(&bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collector() -> (Arc<LiveOps>, Arc<Mutex<Vec<Value>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let out = lines.clone();
        let live = LiveOps::new(Box::new(move |line| out.lock().unwrap().push(serde_json::from_slice(line).unwrap())));
        (live, lines)
    }

    #[test]
    fn every_request_gets_one_reply_with_its_id() {
        let (live, lines) = collector();
        live.submit(json!({"op":"live","action":"live.status"}), || true);
        live.submit(json!({"op":"live","id":1,"action":"live.status"}), || true);
        live.submit(json!({"op":"live","id":"a","action":"nowhere"}), || true);
        live.submit(json!({"op":"live","id":2,"action":"telepathy.read"}), || true);
        live.submit(json!({"op":"live","id":3,"action":"world.snapshot","args":[1]}), || true);
        live.submit(json!({"op":"live","id":4,"action":"world.snapshot"}), || false);
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0]["ok"], false);
        assert_eq!((lines[1]["id"].clone(), lines[1]["ok"].clone()), (json!(1), json!(true)));
        assert_eq!(lines[1]["data"]["presence_only"], false);
        assert!(lines[2..].iter().all(|l| l["kind"] == "live_reply" && l["ok"] == false && l["error"].is_string()));
        assert_eq!(lines[5]["error"], WAITING);
    }

    #[test]
    fn afk_mode_answers_at_once_and_ending_a_session_fails_what_waits() {
        let (live, lines) = collector();
        live.submit(json!({"op":"live","id":1,"action":"world.snapshot"}), || true);
        assert!(lines.lock().unwrap().is_empty(), "queued for the owner thread");
        live.end_session();
        live.set_presence_only(true);
        live.submit(json!({"op":"live","id":2,"action":"input.events"}), || true);
        live.submit(json!({"op":"live","id":3,"action":"live.status"}), || true);
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!((lines[0]["id"].clone(), lines[0]["ok"].clone()), (json!(1), json!(false)));
        assert_eq!(lines[1]["error"], PRESENCE_ONLY);
        assert_eq!(lines[2]["data"]["presence_only"], true);
    }

    #[test]
    fn wave_c_groups_are_routed_and_reported() {
        let (live, lines) = collector();
        live.submit(json!({"op":"live","id":1,"action":"live.status"}), || true);
        live.submit(json!({"op":"live","id":2,"action":"explore.roots"}), || true);
        live.submit(json!({"op":"live","id":3,"action":"scene.subscribe"}), || true);
        let lines = lines.lock().unwrap();
        // Status answers at once with every group's flag; the two requests wait for the owner thread.
        assert_eq!(lines.len(), 1);
        assert!(lines[0]["data"]["explore"].is_boolean() && lines[0]["data"]["scene"].is_boolean(), "{}", lines[0]);
    }

    #[test]
    fn queued_requests_run_on_the_owner_thread_and_unbuilt_groups_say_so() {
        let fixture = serde_json::from_str(include_str!("../../../tools/fixtures/rust-rewrite/compact/snapshot.json")).unwrap();
        let mut vm = Runtime::new(fixture, 32).unwrap();
        let (live, lines) = collector();
        for (id, action) in [(1, "world.snapshot"), (2, "input.events"), (3, "chat.log"), (4, "explore.roots"), (5, "scene.pull")] {
            live.submit(json!({"op":"live","id":id,"action":action,"args":{}}), || true);
        }
        live.poll(&mut vm, true);
        let lines = lines.lock().unwrap();
        let lines: Vec<&Value> = lines.iter().filter(|l| l["kind"] == "live_reply").collect();
        assert_eq!(lines.len(), 5);
        for (n, line) in lines.iter().enumerate() {
            assert_eq!(line["id"], json!(n + 1));
            // A group either answers or says why it can't; it never stays silent.
            assert!(line["ok"] == true || line["error"].is_string(), "{line}");
        }
    }
}
