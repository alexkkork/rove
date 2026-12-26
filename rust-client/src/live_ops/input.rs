//! Live `input.*` requests: player input from the app (features wave A):
//! keys, the mouse at screen points with GUI hit testing, movement, turning,
//! jumping and walk-to, through the same services and events the real client
//! uses.
//!
//! Keys and mouse buttons go through the engine's non-synthetic input path
//! (`update` input events, rust_host/input.rs `action`), batched for screen
//! routing (rust_host/input_screen.rs: the GUI under a point sees a press
//! first, then PlayerMouse, ClickDetectors and the Tool, then
//! UserInputService). So UserInputService, ContextActionService, the
//! PlayerModule's controls and camera, and GuiButton events fire as on a real
//! client, and movement replicates as character physics. Each update defers
//! its script step to the next frame, like input arriving between frames.
//!
//! One driver at a time: a page attaches (a lease), and while it holds the
//! lease focused, other pages and the lease-free one-shot verbs are refused.
//! Held input lets go by itself when its page goes quiet for 2 s (an
//! `input {released}` event). Under the leases sits one InputBridge (the local
//! session UI's), which validates events, remembers what is held and cancels
//! it like a window losing focus.
use super::Emit;
use crate::input_bridge::{InputBridge, InputPlan, OwnerAction};
use crate::runtime_owner::{successful, Runtime};
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Whether this build answers `input.*` requests (reported by `live.status`).
pub const CAPABLE: bool = true;

/// Held input lets go this long after its page's last call.
const TTL: Duration = Duration::from_secs(2);
/// A page that went quiet keeps its (unfocused) lease this long.
const KEEP_LEASE: Duration = Duration::from_secs(60);
/// The one driver the bridge sees; pages hold leases above it.
const BRIDGE_CLIENT: &str = "rove_live_input_bridge_driver_00";
/// About one frame: one camera or wheel step per frame, as CameraInput reads
/// only the last delta of a frame.
const STEP: Duration = Duration::from_millis(17);
/// Mouse pixels a turn moves per step (a quick human drag), and how often.
const TURN_STEP_PX: f64 = 80.;
const TURN_EVERY: Duration = Duration::from_millis(40);
const WALK_CHECK: Duration = Duration::from_millis(100);
const WALK_EVENT: Duration = Duration::from_millis(500);
/// Humanoid:MoveTo gives up after 8 s; a walk renews it well before.
const MOVE_TO_RENEW: Duration = Duration::from_secs(3);
const STUCK: Duration = Duration::from_secs(3);

const ANOTHER_PAGE: &str = "Another page controls this client";
const NO_PHYSICS: &str = "Movement needs physics on: relaunch with physics";
const NO_CHARACTER: &str = "Your character isn't in the game right now";
const LEASE_ENDED: &str = "This page's control of the client ended; attach again";

struct Owner {
    client: String,
    lease: String,
    focused: bool,
    last_sequence: u64,
    last: Option<(Value, Value)>,
    seen: Instant,
    /// W/A/S/D held by `move`.
    move_keys: Vec<&'static str>,
}

enum Step {
    /// Raw input events through the bridge.
    Events(Vec<Value>),
    /// A wheel step over the GUI: scroll the object under the cursor.
    GuiWheel(Value),
}

struct Walk {
    number: u64,
    /// Where it started: a walk that drops far below it fell (off an edge).
    start: [f64; 3],
    target: [f64; 3],
    player: Option<String>,
    stop_within: f64,
    deadline: Instant,
    waypoints: Vec<[f64; 4]>,
    index: usize,
    pathfind: bool,
    next_check: Instant,
    last_event: Instant,
    best: f64,
    best_at: Instant,
    recomputes: u32,
    last_move_to: Instant,
    last_follow: Instant,
}

/// A camera turn in progress: the right button is down; once the camera has
/// locked the mouse, movement steps until the camera faces `target` (read
/// back each step, so a frame that saw only one of two steps, or a game's own
/// camera speed, still ends where asked), then the button goes up.
struct Turn {
    at: [f64; 2],
    target: f64,
    locked: bool,
    lock_by: Instant,
    next: Instant,
    deadline: Instant,
}

#[derive(Default)]
pub struct State {
    turn: Option<Turn>,
    bridge: Option<InputBridge>,
    bridge_sequence: u64,
    bridge_lease: Option<String>,
    owner: Option<Owner>,
    timers: Vec<(Instant, Step)>,
    walk: Option<Walk>,
    /// Walks started so far, and how the last one ended (`walk_status`).
    walks: u64,
    last_walk: Option<Value>,
}

pub fn run(state: &mut State, vm: &mut Runtime, verb: &str, args: &Value, emit: Emit<'_>) -> Result<Value, String> {
    let now = Instant::now();
    match verb {
        "attach" => attach(state, vm, args, now),
        "events" | "heartbeat" | "release" | "detach" | "key" | "move" => leased(state, vm, verb, args, now),
        "jump" => {
            state.may_act(args, now)?;
            movement_ready(vm)?;
            // An automated press held exactly as long every time would be a
            // pattern: without an asked hold, 90 to 150 ms.
            let hold = bounded(args, "hold_ms", 60., 400., 90. + jitter(60.))?;
            state.press_key(vm, "Space", Duration::from_millis(hold as u64), now)?;
            Ok(json!({}))
        }
        "turn" => {
            state.may_act(args, now)?;
            turn(state, vm, args, now)
        }
        "click" => {
            state.may_act(args, now)?;
            click(state, vm, args, now)
        }
        "pointer" => {
            state.may_act(args, now)?;
            let point = screen_point(vm, args)?;
            let target = hit(vm, point)?;
            state.move_cursor(vm, point, now)?;
            Ok(json!({"target": target}))
        }
        "scroll" => {
            state.may_act(args, now)?;
            scroll(state, vm, args, now)
        }
        "text" => {
            state.may_act(args, now)?;
            let text = args["text"].as_str().filter(|t| !t.is_empty() && t.len() <= 4096).ok_or("Type 1 to 4096 characters")?;
            let typed = vm.live_native("input_text", &json!({"text": text}))?;
            if typed["typed"] != true {
                return Err("No text box has focus; click one first".into());
            }
            Ok(json!({}))
        }
        "walk_to" => {
            state.may_act(args, now)?;
            walk_to(state, vm, args, now, emit)
        }
        "walk_status" => {
            let distance = match (state.walk.as_ref().map(|w| w.target), character_position(vm)) {
                (Some(target), Some(here)) => json!((flat_distance(here, target) * 10.).round() / 10.),
                _ => Value::Null,
            };
            Ok(json!({"active": state.walk.is_some(), "walk": state.walks, "distance": distance, "last": state.last_walk}))
        }
        "stop" => {
            state.may_act(args, now)?;
            if state.walk.is_some() {
                end_walk(state, vm, "stopped", None, emit);
            }
            state.timers.clear();
            state.turn = None;
            state.release_all(vm, now)?;
            if let Some(owner) = state.owner.as_mut() {
                owner.move_keys.clear();
            }
            Ok(json!({}))
        }
        _ => Err(format!("Unknown live action input.{verb}")),
    }
}

pub fn tick(state: &mut State, vm: &mut Runtime, emit: Emit<'_>) {
    if state.bridge.is_none() && state.walk.is_none() && state.turn.is_none() {
        return;
    }
    let now = Instant::now();
    // A page that went quiet: let go of what it holds.
    let quiet = state.owner.as_ref().is_some_and(|o| o.focused && now.duration_since(o.seen) >= TTL);
    if quiet {
        if let Some(owner) = state.owner.as_mut() {
            owner.focused = false;
            owner.move_keys.clear();
        }
        let _ = state.release_all(vm, now);
        emit("input", json!({"released": true, "reason": "The page driving this client went quiet for 2 seconds, so it let go of every key"}));
    }
    if state.owner.as_ref().is_some_and(|o| !o.focused && now.duration_since(o.seen) >= KEEP_LEASE) {
        state.owner = None;
    }
    if !state.timers.is_empty() {
        let mut due = Vec::new();
        let mut index = 0;
        while index < state.timers.len() {
            if state.timers[index].0 <= now {
                due.push(state.timers.remove(index));
            } else {
                index += 1;
            }
        }
        due.sort_by_key(|(at, _)| *at);
        for (_, step) in due {
            let _ = match step {
                Step::Events(events) => state.send(vm, events, now).map(|_| ()),
                Step::GuiWheel(action) => apply_update(vm, json!({"input_events": action})),
            };
        }
    }
    // The bridge's own lease ran out: what it held is cancelled, devices restored.
    if let Some(bridge) = state.bridge.as_ref() {
        if state.bridge_lease.is_some() && bridge.expiry_due(now) {
            let plan = bridge.plan_expiry(now, None);
            if apply_plan(vm, state.bridge.as_mut().unwrap(), plan).is_ok() {
                state.bridge_lease = None;
            }
        }
    }
    if state.turn.as_ref().is_some_and(|t| now >= t.next) {
        turn_tick(state, vm, now);
    }
    if state.walk.as_ref().is_some_and(|w| now >= w.next_check) {
        walk_tick(state, vm, now, emit);
    }
}

fn turn_tick(state: &mut State, vm: &mut Runtime, now: Instant) {
    let Some(mut turn) = state.turn.take() else { return };
    if !turn.locked {
        let locked = vm.live_native("input_metrics", &json!({})).is_ok_and(|m| m["mouse_locked"] == true);
        if !locked && now < turn.lock_by {
            turn.next = now + STEP;
            state.turn = Some(turn);
            return;
        }
        turn.locked = true;
    }
    let yaw = vm.live_native("input_camera", &json!({})).ok().and_then(|c| c["yaw"].as_f64());
    let left = yaw.map(|yaw| (turn.target - yaw + 540.).rem_euclid(360.) - 180.);
    if let Some(left) = left.filter(|l| l.abs() > 1.5 && now < turn.deadline) {
        // Whole pixels, as a mouse reports them (at least one).
        let dx = (left / degrees_per_pixel()).clamp(-TURN_STEP_PX, TURN_STEP_PX).round();
        let dx = if dx == 0. { left.signum() } else { dx };
        let _ = state.send(vm, vec![mouse_event("MouseMovement", "change", turn.at, [dx, 0.])], now);
        // Two movements in one frame count once (CameraInput keeps the last).
        turn.next = now + TURN_EVERY;
        state.turn = Some(turn);
        return;
    }
    let _ = state.send(vm, vec![mouse_event("MouseButton2", "end", turn.at, [0., 0.])], now);
}

pub fn reset(state: &mut State) {
    *state = State::default();
}

// ---------- leases ----------

fn valid_driver(id: &str) -> bool {
    (32..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn attach(state: &mut State, vm: &mut Runtime, args: &Value, now: Instant) -> Result<Value, String> {
    let client = args["client"].as_str().filter(|c| valid_driver(c)).ok_or("A driver id is 32 to 64 letters, digits, - or _")?;
    let steal = args["steal"] == true;
    if let Some(owner) = &state.owner {
        let active = owner.focused && now.duration_since(owner.seen) < TTL;
        if owner.client != client && active && !steal {
            return Err(ANOTHER_PAGE.into());
        }
        if owner.client != client {
            state.release_all(vm, now)?;
        }
    }
    let lease = random_lease()?;
    state.ensure_bridge(vm, now)?;
    state.owner = Some(Owner {
        client: client.to_owned(),
        lease: lease.clone(),
        focused: true,
        last_sequence: 0,
        last: None,
        seen: now,
        move_keys: Vec::new(),
    });
    let metrics = vm.live_native("input_metrics", &json!({}))?;
    // `inset`: GuiService:GetGuiInset()'s top left, the topbar's strip the
    // GuiObject space (every x, y here) starts below.
    Ok(json!({"lease": lease, "ttl_ms": TTL.as_millis() as u64, "viewport": metrics["viewport"], "inset": metrics["inset"]}))
}

fn leased(state: &mut State, vm: &mut Runtime, verb: &str, args: &Value, now: Instant) -> Result<Value, String> {
    let sequence = args["sequence"].as_u64().filter(|n| *n >= 1 && *n < (1u64 << 53)).ok_or("A sequence is a whole number from 1")?;
    {
        let owner = state.owner.as_mut().ok_or(LEASE_ENDED)?;
        if args["client"].as_str() != Some(owner.client.as_str()) || args["lease"].as_str() != Some(owner.lease.as_str()) {
            return Err(LEASE_ENDED.into());
        }
        if sequence == owner.last_sequence {
            return match &owner.last {
                Some((request, reply)) if request == args => Ok(reply.clone()),
                _ => Err("This request reused a sequence number with different input".into()),
            };
        }
        if sequence < owner.last_sequence {
            return Err("This request arrived out of order".into());
        }
        owner.seen = now;
    }
    let reply = match verb {
        "events" => {
            let events = args["events"].as_array().filter(|e| !e.is_empty() && e.len() <= 64).ok_or("Send 1 to 64 events")?;
            if let Some(owner) = state.owner.as_mut() {
                owner.focused = true;
            }
            state.send(vm, events.clone(), now)?;
            json!({})
        }
        "heartbeat" => {
            if let Some(owner) = state.owner.as_mut() {
                owner.focused = true;
            }
            state.ensure_bridge(vm, now)?;
            state.bridge_call(vm, "heartbeat", None, now)?;
            json!({"focused": true})
        }
        "release" => {
            state.release_all(vm, now)?;
            if let Some(owner) = state.owner.as_mut() {
                owner.focused = false;
                owner.move_keys.clear();
            }
            json!({})
        }
        "detach" => {
            state.release_all(vm, now)?;
            state.owner = None;
            return Ok(json!({}));
        }
        "key" => {
            let key = args["key"].as_str().ok_or("A key is a KeyCode name, like W or Space")?;
            let down = args["down"].as_bool().ok_or("Say down: true or false")?;
            if let Some(owner) = state.owner.as_mut() {
                owner.focused = true;
            }
            let event = json!({"input_type": "Keyboard", "phase": if down { "begin" } else { "end" }, "key_code": key});
            tolerate_repeat(state.send(vm, vec![event], now))?;
            json!({})
        }
        "move" => {
            movement_ready(vm)?;
            let keys = move_keys(&args["direction"])?;
            if let Some(owner) = state.owner.as_mut() {
                owner.focused = true;
            }
            let held = state.owner.as_ref().map(|o| o.move_keys.clone()).unwrap_or_default();
            let mut events: Vec<Value> = held
                .iter()
                .filter(|k| !keys.contains(k))
                .map(|k| json!({"input_type": "Keyboard", "phase": "end", "key_code": k}))
                .collect();
            events.extend(keys.iter().filter(|k| !held.contains(k)).map(|k| json!({"input_type": "Keyboard", "phase": "begin", "key_code": k})));
            if !events.is_empty() {
                state.send(vm, events, now)?;
            }
            if let Some(owner) = state.owner.as_mut() {
                owner.move_keys = keys.clone();
            }
            json!({"keys": keys})
        }
        _ => unreachable!(),
    };
    if let Some(owner) = state.owner.as_mut() {
        owner.last_sequence = sequence;
        owner.last = Some((args.clone(), reply.clone()));
    }
    Ok(reply)
}

/// A key already down (or already up) is no error for a driver.
fn tolerate_repeat(result: Result<Value, String>) -> Result<Value, String> {
    match result {
        Err(e) if e == "Input is already down" || e == "Input is not down" => Ok(json!({})),
        other => other,
    }
}

/// Camera-relative stick `[x, z]` (x right, z back) as W/A/S/D: one of eight
/// directions, nothing inside the dead zone.
fn move_keys(direction: &Value) -> Result<Vec<&'static str>, String> {
    if direction.is_null() {
        return Ok(Vec::new());
    }
    let d = direction.as_array().filter(|d| d.len() == 2).ok_or("A direction is [x, z] or null")?;
    let (x, z) = (d[0].as_f64().unwrap_or(f64::NAN), d[1].as_f64().unwrap_or(f64::NAN));
    if !x.is_finite() || !z.is_finite() || x.abs() > 1. || z.abs() > 1. {
        return Err("A direction's x and z are -1 to 1".into());
    }
    if x.hypot(z) < 0.3 {
        return Ok(Vec::new());
    }
    let sector = ((x.atan2(-z).to_degrees() / 45.).round() as i64).rem_euclid(8);
    Ok(match sector {
        0 => vec!["W"],
        1 => vec!["W", "D"],
        2 => vec!["D"],
        3 => vec!["S", "D"],
        4 => vec!["S"],
        5 => vec!["S", "A"],
        6 => vec!["A"],
        _ => vec!["W", "A"],
    })
}

impl State {
    /// Lease-free verbs act as this worker's own driver: refused while a
    /// different page drives (a page may name itself with `client`).
    fn may_act(&self, args: &Value, now: Instant) -> Result<(), String> {
        match &self.owner {
            Some(owner) if owner.focused && now.duration_since(owner.seen) < TTL && args["client"].as_str() != Some(owner.client.as_str()) => {
                Err(ANOTHER_PAGE.into())
            }
            _ => Ok(()),
        }
    }

    fn bridge(&mut self, vm: &Runtime) -> &mut InputBridge {
        self.bridge.get_or_insert_with(|| {
            let [keyboard, mouse] = vm.original_input_devices();
            InputBridge::new(TTL, keyboard, mouse).with_gamepad(vm.original_gamepad).with_touch(vm.original_touch)
        })
    }

    fn bridge_call(&mut self, vm: &mut Runtime, action: &str, events: Option<Vec<Value>>, now: Instant) -> Result<Value, String> {
        self.bridge_sequence += 1;
        let mut request = json!({"action": action, "client_id": BRIDGE_CLIENT, "sequence": self.bridge_sequence});
        if action != "attach" {
            request["lease"] = json!(self.bridge_lease.clone().unwrap_or_default());
        }
        if let Some(events) = events {
            request["events"] = Value::Array(events);
        }
        let bridge = self.bridge(vm);
        let plan = bridge.plan_keyboard(&request, now).map_err(|e| e.to_string())?;
        let reply = apply_plan(vm, self.bridge.as_mut().unwrap(), plan)?;
        if action == "attach" {
            self.bridge_lease = reply["lease"].as_str().map(str::to_owned);
        }
        Ok(reply)
    }

    /// The bridge attached and focused (attaching restores it after its lease ran out).
    fn ensure_bridge(&mut self, vm: &mut Runtime, now: Instant) -> Result<(), String> {
        let expired = self.bridge.as_ref().is_some_and(|b| b.expiry_due(now));
        if expired {
            let plan = self.bridge.as_ref().unwrap().plan_expiry(now, None);
            apply_plan(vm, self.bridge.as_mut().unwrap(), plan)?;
            self.bridge_lease = None;
        }
        self.bridge_call(vm, "attach", None, now).map(|_| ())
    }

    /// Input events through the bridge; mouse wheel steps over the GUI become
    /// scrolls of the object under the cursor (as the real client does).
    fn send(&mut self, vm: &mut Runtime, events: Vec<Value>, now: Instant) -> Result<Value, String> {
        self.ensure_bridge(vm, now)?;
        let mut batch = Vec::new();
        for mut event in events {
            // Keys are `{input_type: "Keyboard", phase, key_code}`; the bridge
            // takes them without the type (it adds it back).
            if event["input_type"] == "Keyboard" {
                if let Some(object) = event.as_object_mut() {
                    object.remove("input_type");
                }
            }
            if event["input_type"] == "MouseWheel" {
                if let Some(action) = gui_wheel(vm, &event)? {
                    if !batch.is_empty() {
                        self.bridge_call(vm, "events", Some(std::mem::take(&mut batch)), now)?;
                    }
                    apply_update(vm, json!({"input_events": action}))?;
                    continue;
                }
            }
            batch.push(event);
        }
        if batch.is_empty() {
            return Ok(json!({}));
        }
        self.bridge_call(vm, "events", Some(batch), now)
    }

    /// Let go of everything held (the bridge's release: cancel, like a
    /// window losing focus), keeping the bridge attached.
    fn release_all(&mut self, vm: &mut Runtime, now: Instant) -> Result<(), String> {
        if self.bridge_lease.is_none() || self.bridge.as_ref().is_some_and(|b| b.expiry_due(now)) {
            return Ok(());
        }
        self.bridge_call(vm, "release", None, now).map(|_| ())
    }

    fn press_key(&mut self, vm: &mut Runtime, key: &str, hold: Duration, now: Instant) -> Result<(), String> {
        let begin = json!({"input_type": "Keyboard", "phase": "begin", "key_code": key});
        match self.send(vm, vec![begin], now) {
            Err(e) if e == "Input is already down" => return Ok(()),
            other => other?,
        };
        self.timers.push((now + hold, Step::Events(vec![json!({"input_type": "Keyboard", "phase": "end", "key_code": key})])));
        Ok(())
    }

    /// The cursor to `point` (GuiObject space) as one mouse movement, if it isn't there.
    fn move_cursor(&mut self, vm: &mut Runtime, point: [f64; 2], now: Instant) -> Result<(), String> {
        let from = cursor(vm)?;
        if (from[0] - point[0]).abs() < 0.01 && (from[1] - point[1]).abs() < 0.01 {
            return Ok(());
        }
        self.send(vm, vec![mouse_event("MouseMovement", "change", point, [point[0] - from[0], point[1] - from[1]])], now)?;
        Ok(())
    }
}

fn mouse_event(kind: &str, phase: &str, at: [f64; 2], delta: [f64; 2]) -> Value {
    json!({"input_type": kind, "phase": phase, "position": [at[0], at[1], 0], "delta": [delta[0], delta[1], 0], "mouse_location": [at[0], at[1]]})
}

/// GuiService:GetGuiInset()'s top left: window = GuiObject space + this.
fn inset(vm: &mut Runtime) -> Result<[f64; 2], String> {
    let metrics = vm.live_native("input_metrics", &json!({}))?;
    Ok([metrics["inset"][0].as_f64().unwrap_or(0.), metrics["inset"][1].as_f64().unwrap_or(0.)])
}

fn cursor(vm: &mut Runtime) -> Result<[f64; 2], String> {
    let metrics = vm.live_native("input_metrics", &json!({}))?;
    let m = &metrics["mouse"];
    Ok([m[0].as_f64().unwrap_or(0.), m[1].as_f64().unwrap_or(0.)])
}

fn hit(vm: &mut Runtime, point: [f64; 2]) -> Result<Value, String> {
    Ok(vm.live_native("input_hit", &json!({"x": point[0], "y": point[1]}))?["target"].take())
}

fn gui_wheel(vm: &mut Runtime, event: &Value) -> Result<Option<Value>, String> {
    let (Some(x), Some(y)) = (event["position"][0].as_f64(), event["position"][1].as_f64()) else { return Ok(None) };
    let target = vm.live_native("input_hit", &json!({"x": x, "y": y}))?;
    let steps = event["delta"][2].as_f64().or_else(|| event["position"][2].as_f64()).unwrap_or(0.).round() as i64;
    if target["target"]["kind"] != "gui" || steps == 0 {
        return Ok(None);
    }
    let wheel = vm.live_native("input_wheel_target", &json!({"x": x, "y": y}))?;
    let Some(id) = wheel["id"].as_str() else { return Ok(None) };
    // GetMouseLocation stays a window point (the GuiObject point plus the inset).
    let inset = inset(vm)?;
    Ok(Some(json!({"kind": "wheel", "id": id, "delta": [0.0, -40.0 * steps as f64], "position": [x, y],
        "mouse_location": [x + inset[0], y + inset[1]], "steps": steps.clamp(-128, 128)})))
}

fn apply_update(vm: &mut Runtime, fields: Value) -> Result<(), String> {
    let mut delta = json!({"version": 1, "delta": true, "actions": []});
    if let (Some(delta), Some(fields)) = (delta.as_object_mut(), fields.as_object()) {
        for (key, value) in fields {
            delta.insert(key.clone(), value.clone());
        }
    }
    successful(&vm.call(json!({"op": "update", "delta": delta, "defer_script_step": true, "timeout_ms": 20}))?)
}

/// Apply a bridge plan the way the local session UI does (session_ui.rs
/// `apply_plan`), with mouse events routed at their screen points, then
/// commit it.
fn apply_plan(vm: &mut Runtime, bridge: &mut InputBridge, plan: InputPlan) -> Result<Value, String> {
    for action in &plan.actions {
        match action {
            OwnerAction::InputEvents(events) => apply_update(vm, json!({"input_events": {"events": events, "screen": true}}))?,
            OwnerAction::InputCapabilities(value) => apply_update(vm, json!({"input_capabilities": value}))?,
            OwnerAction::Display(value) => apply_update(vm, json!({"display": value}))?,
            OwnerAction::ExecuteLocalLuau { source, timeout_ms } => {
                vm.execute_control(source.clone(), *timeout_ms)?;
            }
        }
    }
    let response = plan.response.clone();
    bridge.commit(plan);
    Ok(response)
}

/// 0 to `range` (ms), for automated presses only (never a person's own input).
fn jitter(range: f64) -> f64 {
    let mut byte = [0u8; 1];
    if rove_client_core::entropy::fill(&mut byte).is_err() {
        return range / 2.;
    }
    f64::from(byte[0]) / 255. * range
}

fn random_lease() -> Result<String, String> {
    let mut bytes = [0u8; 24];
    rove_client_core::entropy::fill(&mut bytes).map_err(|_| "Could not make a lease".to_owned())?;
    Ok(base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes))
}

fn bounded(args: &Value, key: &str, low: f64, high: f64, default: f64) -> Result<f64, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_f64().filter(|n| n.is_finite() && (low..=high).contains(n)).ok_or_else(|| format!("{key} is {low} to {high}")),
    }
}

fn point(args: &Value) -> Result<[f64; 2], String> {
    let (Some(x), Some(y)) = (args["x"].as_f64(), args["y"].as_f64()) else {
        return Err("A point needs x and y in the client's screen pixels".into());
    };
    if !x.is_finite() || !y.is_finite() || x.abs() > 32768. || y.abs() > 32768. {
        return Err("That point is off the screen".into());
    }
    // A real mouse is at a whole pixel; a page's scaled preview isn't.
    Ok([x.round(), y.round()])
}

/// A point on the client's screen, in the GuiObject space (`gui[].box`'s):
/// somewhere a real cursor can be, the topbar's strip above y 0 included. A
/// click or hover off the window would give game scripts an InputObject no
/// real mouse makes.
fn screen_point(vm: &mut Runtime, args: &Value) -> Result<[f64; 2], String> {
    let [x, y] = point(args)?;
    let metrics = vm.live_native("input_metrics", &json!({}))?;
    let number = |v: &Value| v.as_f64().unwrap_or(0.);
    let (inset, size) = ([number(&metrics["inset"][0]), number(&metrics["inset"][1])],
        [number(&metrics["viewport"][0]), number(&metrics["viewport"][1])]);
    let on_screen = (0.0..size[0]).contains(&(x + inset[0])) && (0.0..size[1]).contains(&(y + inset[1]));
    if size[0] > 0. && size[1] > 0. && !on_screen {
        return Err(format!(
            "That point is off the client's screen: x is 0 to {} and y {} to {}",
            size[0] - inset[0] - 1., -inset[1], size[1] - inset[1] - 1.
        ));
    }
    Ok([x, y])
}

/// Movement needs the character simulated: a live client launched without
/// physics can't walk.
fn movement_ready(vm: &mut Runtime) -> Result<Value, String> {
    let metrics = vm.live_native("input_metrics", &json!({}))?;
    if vm.is_networked() && metrics["physics"] != true {
        return Err(NO_PHYSICS.into());
    }
    if metrics["character"] != true {
        return Err(NO_CHARACTER.into());
    }
    Ok(metrics)
}

// ---------- turning, clicking, scrolling ----------

/// Degrees of camera yaw per mouse pixel while right-dragging: the pinned
/// CameraModule's ROTATION_SPEED_MOUSE (CameraInput.lua), read from Rove's
/// data folder (0.5 in the 0.751 scripts).
fn degrees_per_pixel() -> f64 {
    static VALUE: OnceLock<f64> = OnceLock::new();
    *VALUE.get_or_init(|| {
        let path = crate::runtime_sources::data_root()
            .join(crate::runtime_sources::DATA_BUNDLE)
            .join("StarterPlayerScripts/PlayerModule.module/CameraModule/CameraInput.lua");
        std::fs::read_to_string(path)
            .ok()
            .and_then(|source| {
                let line = source.lines().find(|l| l.contains("local ROTATION_SPEED_MOUSE"))?;
                let rad = line.split("math.rad(").nth(1)?.split(')').next()?.trim().parse::<f64>().ok()?;
                rad.is_finite().then_some(rad)
            })
            .filter(|d| *d > 0.)
            .unwrap_or(0.5)
    })
}

fn turn(state: &mut State, vm: &mut Runtime, args: &Value, now: Instant) -> Result<Value, String> {
    movement_ready(vm)?;
    let camera = vm.live_native("input_camera", &json!({}))?;
    let yaw = camera["yaw"].as_f64().ok_or("The camera isn't ready yet")?;
    let degrees = if let Some(to) = args.get("to_yaw").filter(|v| !v.is_null()) {
        let to = to.as_f64().filter(|n| n.is_finite()).ok_or("to_yaw is a number of degrees")?;
        (to - yaw + 540.).rem_euclid(360.) - 180.
    } else {
        bounded(args, "degrees", -360., 360., f64::NAN)?
    };
    if !degrees.is_finite() {
        return Err("Say how far to turn: degrees (-360 to 360) or to_yaw".into());
    }
    let mut at = cursor(vm)?;
    // A right-drag that starts on the GUI doesn't turn the camera: start it
    // in the middle of the screen, as a player would.
    if hit(vm, at)?["kind"] == "gui" {
        let metrics = vm.live_native("input_metrics", &json!({}))?;
        let inset = [metrics["inset"][0].as_f64().unwrap_or(0.), metrics["inset"][1].as_f64().unwrap_or(0.)];
        let size = [metrics["viewport"][0].as_f64().unwrap_or(1920.), metrics["viewport"][1].as_f64().unwrap_or(1080.)];
        at = [size[0] / 2. - inset[0], size[1] / 2. - inset[1]];
        state.move_cursor(vm, at, now)?;
    }
    if let Some(turn) = state.turn.take() {
        // A turn already under way ends first (its button goes up).
        let _ = state.send(vm, vec![mouse_event("MouseButton2", "end", turn.at, [0., 0.])], now);
    }
    let target = (yaw + degrees).rem_euclid(360.);
    let begin = mouse_event("MouseButton2", "begin", at, [0., 0.]);
    tolerate_repeat(state.send(vm, vec![begin], now))?;
    // The camera locks the mouse a frame or two after the right button goes
    // down; only then does movement turn it (a free cursor's movement has no
    // Delta). `tick` waits for that, then moves step by step.
    state.turn = Some(Turn {
        at,
        target,
        locked: false,
        lock_by: now + Duration::from_millis(400),
        next: now + STEP,
        deadline: now + Duration::from_millis(2500),
    });
    Ok(json!({"yaw": target.round().rem_euclid(360.)}))
}

fn click(state: &mut State, vm: &mut Runtime, args: &Value, now: Instant) -> Result<Value, String> {
    let point = screen_point(vm, args)?;
    let button = match args.get("button").and_then(Value::as_u64) {
        None => 1,
        Some(b @ (1 | 2)) => b,
        Some(_) => return Err("button is 1 (left) or 2 (right)".into()),
    };
    // Without an asked hold, 55 to 105 ms like a person's click (see `jump`).
    let hold = Duration::from_millis(bounded(args, "hold_ms", 20., 2000., 55. + jitter(50.))? as u64);
    let double = args["double"] == true;
    let target = hit(vm, point)?;
    state.move_cursor(vm, point, now)?;
    let kind = if button == 1 { "MouseButton1" } else { "MouseButton2" };
    state.send(vm, vec![mouse_event(kind, "begin", point, [0., 0.])], now)?;
    state.timers.push((now + hold, Step::Events(vec![mouse_event(kind, "end", point, [0., 0.])])));
    if double {
        let gap = hold + Duration::from_millis(70 + jitter(60.) as u64);
        state.timers.push((now + gap, Step::Events(vec![mouse_event(kind, "begin", point, [0., 0.])])));
        state.timers.push((now + gap + hold, Step::Events(vec![mouse_event(kind, "end", point, [0., 0.])])));
    }
    Ok(json!({"target": target}))
}

fn scroll(state: &mut State, vm: &mut Runtime, args: &Value, now: Instant) -> Result<Value, String> {
    let point = screen_point(vm, args)?;
    let delta = args["delta"].as_i64().filter(|d| (-10..=10).contains(d) && *d != 0).ok_or("delta is -10 to 10 wheel steps")?;
    state.move_cursor(vm, point, now)?;
    let step = delta.signum() as f64;
    for i in 0..delta.unsigned_abs() as u32 {
        let event = json!({"input_type": "MouseWheel", "phase": "change", "position": [point[0], point[1], step], "delta": [0, 0, step], "mouse_location": [point[0], point[1]]});
        let at = now + STEP * i;
        match gui_wheel(vm, &event)? {
            Some(action) if i == 0 => apply_update(vm, json!({"input_events": action}))?,
            Some(action) => state.timers.push((at, Step::GuiWheel(action))),
            None if i == 0 => {
                state.send(vm, vec![event], now)?;
            }
            None => state.timers.push((at, Step::Events(vec![event]))),
        }
    }
    Ok(json!({}))
}

// ---------- walk-to ----------

fn position(value: &Value) -> Option<[f64; 3]> {
    let v = value.as_array().filter(|v| v.len() == 3)?;
    let p = [v[0].as_f64()?, v[1].as_f64()?, v[2].as_f64()?];
    p.iter().all(|n| n.is_finite() && n.abs() < 1e6).then_some(p)
}

fn flat_distance(a: [f64; 3], b: [f64; 3]) -> f64 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

fn character_position(vm: &mut Runtime) -> Option<[f64; 3]> {
    let character = vm.live_native("input_character", &json!({})).ok()?;
    position(&character["pos"])
}

fn find_player(vm: &mut Runtime, name: &str) -> Result<[f64; 3], String> {
    let found = vm.live_native("input_player", &json!({"name": name}))?;
    if found["found"] != true {
        return Err(format!("No player called {name} is in this server"));
    }
    position(&found["pos"]).ok_or_else(|| format!("{name}'s character isn't near enough to see"))
}

/// A path to `target` from here: the engine's pathfinding (ClickToMove's
/// agent), or a straight line when there is none (or `pathfind` is off).
fn plan_path(vm: &mut Runtime, target: [f64; 3], pathfind: bool) -> Vec<[f64; 4]> {
    if pathfind {
        if let Ok(path) = vm.live_native("input_path", &json!({"to": target})) {
            if path["status"] == "Success" {
                let points: Vec<[f64; 4]> = path["waypoints"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|w| {
                        let w = w.as_array()?;
                        Some([w.first()?.as_f64()?, w.get(1)?.as_f64()?, w.get(2)?.as_f64()?, w.get(3)?.as_f64()?])
                    })
                    .collect();
                // The first waypoint is where the character stands.
                let points: Vec<[f64; 4]> = points.into_iter().skip(1).collect();
                if !points.is_empty() {
                    return points;
                }
            }
        }
    }
    vec![[target[0], target[1], target[2], 0.]]
}

fn move_to(vm: &mut Runtime, point: [f64; 3]) -> Result<(), String> {
    vm.live_native("input_move_to", &json!({"point": point})).map(|_| ())
}

fn walk_to(state: &mut State, vm: &mut Runtime, args: &Value, now: Instant, emit: Emit<'_>) -> Result<Value, String> {
    movement_ready(vm)?;
    let here = character_position(vm).ok_or(NO_CHARACTER)?;
    let player = args.get("player").and_then(Value::as_str).map(str::to_owned);
    let target = match (&player, args.get("position").filter(|v| !v.is_null())) {
        (Some(name), _) if !name.trim().is_empty() && name.len() <= 64 => find_player(vm, name)?,
        (_, Some(p)) => position(p).ok_or("A position is [x, y, z] in studs")?,
        _ => return Err("Say where to walk: position [x, y, z] or player \"name\"".into()),
    };
    let stop_within = bounded(args, "stop_within", 2., 50., 4.)?;
    let timeout = bounded(args, "timeout_s", 1., 120., 30.)?;
    let pathfind = args.get("pathfind").and_then(Value::as_bool).unwrap_or(true);
    if state.walk.is_some() {
        end_walk(state, vm, "stopped", Some("A new walk started"), emit);
    }
    let distance = flat_distance(here, target);
    let waypoints = plan_path(vm, target, pathfind);
    let first = waypoints[0];
    move_to(vm, [first[0], first[1], first[2]])?;
    let _ = vm.live_native("input_walk_mark", &json!({"target": target}));
    state.walks += 1;
    state.walk = Some(Walk {
        number: state.walks,
        start: here,
        target,
        player,
        stop_within,
        deadline: now + Duration::from_secs_f64(timeout),
        waypoints: waypoints.clone(),
        index: 0,
        pathfind,
        next_check: now + WALK_CHECK,
        last_event: now,
        best: distance,
        best_at: now,
        recomputes: 0,
        last_move_to: now,
        last_follow: now,
    });
    Ok(json!({"started": true, "walk": state.walks, "distance": (distance * 10.).round() / 10., "waypoints": waypoints.len()}))
}

fn end_walk(state: &mut State, vm: &mut Runtime, outcome: &str, reason: Option<&str>, emit: Emit<'_>) {
    let Some(walk) = state.walk.take() else { return };
    let here = character_position(vm);
    // Stop where it stands (a MoveTo to its own spot ends the walk at once).
    if let Some(here) = here {
        let _ = move_to(vm, here);
    }
    let _ = vm.live_native("input_walk_mark", &json!({"target": null}));
    let distance = here.map(|h| (flat_distance(h, walk.target) * 10.).round() / 10.);
    let mut data = json!({"state": outcome, "distance": distance, "walk": walk.number});
    if let Some(reason) = reason {
        data["reason"] = json!(reason);
    }
    state.last_walk = Some(data.clone());
    emit("walk", data);
}

fn walk_tick(state: &mut State, vm: &mut Runtime, now: Instant, emit: Emit<'_>) {
    let Some(here) = character_position(vm) else {
        return end_walk(state, vm, "failed", Some("The character is gone"), emit);
    };
    let walk = state.walk.as_mut().unwrap();
    walk.next_check = now + WALK_CHECK;
    // Following a player: aim where they are now.
    if let Some(name) = walk.player.clone() {
        if now.duration_since(walk.last_follow) >= Duration::from_secs(1) {
            walk.last_follow = now;
            if let Ok(moved) = find_player(vm, &name) {
                let walk = state.walk.as_mut().unwrap();
                if flat_distance(moved, walk.target) > walk.stop_within.max(4.) {
                    walk.target = moved;
                    walk.waypoints = vec![[moved[0], moved[1], moved[2], 0.]];
                    walk.index = 0;
                    walk.last_move_to = now - MOVE_TO_RENEW;
                }
            }
        }
    }
    let walk = state.walk.as_mut().unwrap();
    let remaining = flat_distance(here, walk.target);
    if remaining <= walk.stop_within {
        return end_walk(state, vm, "done", None, emit);
    }
    if here[1] < walk.start[1].min(walk.target[1]) - 40. {
        return end_walk(state, vm, "failed", Some("The character fell"), emit);
    }
    if now >= walk.deadline {
        return end_walk(state, vm, "timeout", Some("It didn't get there in time"), emit);
    }
    if remaining < walk.best - 1. {
        walk.best = remaining;
        walk.best_at = now;
    }
    let mut jump = false;
    let mut renew = now.duration_since(walk.last_move_to) >= MOVE_TO_RENEW;
    let current = walk.waypoints[walk.index.min(walk.waypoints.len() - 1)];
    if walk.index + 1 < walk.waypoints.len() && flat_distance(here, [current[0], current[1], current[2]]) < 2.5 {
        walk.index += 1;
        jump = walk.waypoints[walk.index][3] > 0.5;
        renew = true;
    }
    if now.duration_since(walk.best_at) >= STUCK {
        if walk.recomputes >= 3 {
            return end_walk(state, vm, "failed", Some("Something is in the way"), emit);
        }
        walk.recomputes += 1;
        walk.best_at = now;
        jump = true;
        let (target, pathfind) = (walk.target, walk.pathfind);
        let waypoints = plan_path(vm, target, pathfind);
        let walk = state.walk.as_mut().unwrap();
        walk.waypoints = waypoints;
        walk.index = 0;
        renew = true;
    }
    let walk = state.walk.as_mut().unwrap();
    let next = walk.waypoints[walk.index.min(walk.waypoints.len() - 1)];
    if renew {
        walk.last_move_to = now;
        let _ = move_to(vm, [next[0], next[1], next[2]]);
    }
    let event = now.duration_since(walk.last_event) >= WALK_EVENT;
    if event {
        walk.last_event = now;
    }
    if jump {
        // An automated press, held a little differently each time (see `jump`).
        let _ = state.press_key(vm, "Space", Duration::from_millis(90 + jitter(60.) as u64), now);
    }
    if event {
        let number = state.walk.as_ref().map_or(0, |w| w.number);
        emit("walk", json!({"state": "progress", "distance": (remaining * 10.).round() / 10., "walk": number}));
    }
}
