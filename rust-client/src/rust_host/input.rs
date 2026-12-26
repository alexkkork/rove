//! Local input state for one Luau VM. Inputs are simulated inside this
//! runtime; this module never injects events into the host desktop.

use mlua::{Function, Lua, MultiValue, Value};
use serde_json::{json, Value as Json};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc, time::Instant};

use super::{
    gui,
    world::{self, Node, WorldRef},
};

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
#[path = "gamepads.rs"]
mod gamepads;
#[path = "input_pinch.rs"]
mod pinch;
#[path = "input_gestures.rs"]
mod gestures;
#[path = "drag_detector.rs"]
mod drag;
#[cfg(test)]
#[path = "drag_detector_tests.rs"]
mod drag_tests;

const MAX_BATCH: usize = 128;
const MAX_HELD: usize = 128;
const INPUT_CAPABILITY_KEYS: [&str; 7] = [
    "TouchEnabled",
    "KeyboardEnabled",
    "MouseEnabled",
    "GamepadEnabled",
    "AccelerometerEnabled",
    "GyroscopeEnabled",
    "VREnabled",
];

#[derive(Clone)]
struct Contact {
    playback: bool,
    driving: bool,
    id: String,
    input_type: String,
    key: String,
    pressure: f64,
    order: u64,
    touch_slot: Option<usize>,
    touch_position: Option<[f32;3]>,
}

fn button_key(input_type:&str)->Option<&'static str>{
    match input_type {
        "MouseButton1"=>Some("MouseLeftButton"),
        "MouseButton2"=>Some("MouseRightButton"),
        "MouseButton3"=>Some("MouseMiddleButton"),
        _=>None,
    }
}

impl Contact {
    fn action_key(&self)->&str {
        button_key(&self.input_type).unwrap_or(&self.key)
    }

    fn cancel(&self, identity:&str)->Json {
        let mut event=json!({"phase":"cancel","input_type":self.input_type});
        if self.input_type=="Keyboard" || gamepads::slot(&self.input_type).is_some() {
            event["key_code"]=json!(self.key);
        } else if let Some((_,id))=identity.split_once(':') {
            event["input_id"]=json!(id);
        }
        event
    }
}

/// A real 0.751 client that has had no input yet reads LastInputType as
/// Focus (the window gaining focus counts as input; read on a real 0.751
/// client, 23 Dec 2026).
const LAST_INPUT_AT_REST: &str = "Focus";

#[derive(Default)]
struct InputState {
    vehicle: Option<Box<VehicleInput>>,
    controller_buttons: BTreeMap<String, BTreeMap<i32, Box<[u8]>>>,
    capabilities: BTreeMap<String, bool>,
    /// Gamepad slots that are NOT navigation gamepads. A real 0.751 client
    /// starts with all eight as navigation gamepads (GetNavigationGamepads
    /// lists Gamepad1..Gamepad8 with none connected; read on a real 0.751
    /// client, 23 Dec 2026).
    non_navigation_gamepads: u8,
    gamepads: BTreeMap<u8, gamepads::Pad>,
    contacts: BTreeMap<String, Contact>,
    // A device can report its physical release after focus cancellation.
    // Only tolerate releases for known cancelled identities, never stray ends.
    cancelled_contacts: std::collections::VecDeque<String>,
    continuous: BTreeMap<String, String>,
    last_type: String,
    preferred: String,
    mouse: [f32; 2],
    mouse_inset: [f32; 2],
    frame_delta: [f32; 2],
    mouse_motion_pending: bool,
    pointer_clock: Option<Instant>,
    pointer_dt: Option<f64>,
    pinch: pinch::Tracker,
    pan: Option<Box<pinch::Pan>>,
    gesture: Option<Box<gestures::Gesture>>,
    next_id: u64,
    released: Vec<String>,
    release_marker: Option<mlua::Table>,
    next_press: u64,
    properties: BTreeMap<String, Json>,
    gui_pointer_target: Option<String>,
    gui_pointer_input: Option<String>,
    context_actions: BTreeMap<String, ContextBinding>,
    next_context_sequence: u64,
    gui_pointer_position: [f64; 2],
    player_modes: BTreeMap<String, PlayerModeState>,
    recording_started: Option<Instant>,
    recording_duration: f64,
    recording_events: Vec<Json>,
    recording_bytes: usize,
    recording_initial_mouse: [f32; 2],
    recording_initial_inset: [f32; 2],
    additional_lua_state: String,
    recording_last_error: String,
    playback_events: Vec<Json>,
    playback_duration: f64,
    playback_started_at: Option<Instant>,
    playback_cursor: usize,
    playback_additional_state: String,
    playback_last_error: String,
    playback_owned_gui_pointer: Option<String>,
    /// Latest world pick under the virtual cursor, refreshed on move/click so
    /// PlayerMouse.Target/Hit and VirtualUser clicks stay coherent.
    mouse_pick: Option<MousePick>,
    drag: Option<Box<drag::Active>>,
    /// Mirrors VirtualUser:CaptureController so subsequent synthetic mouse
    /// input is attributed to a captured controller.
    controller_captured: bool,
    /// Tracks whether this runtime's window surface currently holds focus.
    window_focused: bool,
}

#[derive(Clone)]
struct MousePick {
    target: String,
    position: [f64; 3],
    normal: [f64; 3],
    distance: f64,
}

#[derive(Clone, Default)]
struct PlayerModeState {
    registered: [bool; 4],
    values: [Vec<i32>; 4],
}

#[derive(Clone)]
struct ContextBinding {
    callback: Function,
    priority: i32,
    inputs: Vec<(String, String)>,
    sequence: u64,
}
#[derive(Clone)]
struct ContextDispatcher(Function);

#[derive(Clone)]
struct InputStateRef(Rc<RefCell<InputState>>);

fn state(lua: &Lua) -> mlua::Result<Rc<RefCell<InputState>>> {
    lua.app_data_ref::<InputStateRef>()
        .map(|s| s.0.clone())
        .ok_or_else(|| mlua::Error::RuntimeError("input bindings are not installed".into()))
}

fn enum_json_lua(lua: &Lua, kind: &str, name: &str) -> mlua::Result<Json> {
    let item = super::enums::enum_item(lua, kind, name)?;
    Ok(
        json!({"$enum":{"type":kind,"name":super::enums::enum_item_name(&item)?,"value":super::enums::enum_item_value(&item)?}}),
    )
}

fn ensure_service(ctx: &WorldRef, class: &str, key: &str) -> bool {
    world::is_a(ctx, key, class)
}

fn getter(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Option<Value>> {
    // VREnabled is also a non-replicated VRService property. Its value comes
    // from the trusted local runtime capability snapshot; false means this
    // runtime is not in a VR session, not that the host lacks a headset.
    if key == "VREnabled" && ensure_service(ctx, "VRService", id) {
        let current = state(lua)?;
        let enabled = current
            .borrow()
            .capabilities
            .get(key)
            .copied()
            .unwrap_or(false);
        return Ok(Some(Value::Boolean(enabled)));
    }
    if !ensure_service(ctx, "UserInputService", id) {
        return Ok(None);
    }
    let current = state(lua)?;
    let s = current.borrow();
    if let Some(value) = s.capabilities.get(key) {
        return Ok(Some(Value::Boolean(*value)));
    }
    let value = match key {
        "PreferredInput" => Some(enum_json_lua(
            lua,
            "PreferredInput",
            if s.preferred.is_empty() {
                "KeyboardAndMouse"
            } else {
                &s.preferred
            },
        )?),
        "LastInputType" => Some(enum_json_lua(
            lua,
            "UserInputType",
            if s.last_type.is_empty() {
                LAST_INPUT_AT_REST
            } else {
                &s.last_type
            },
        )?),
        "MouseBehavior" => Some(s.properties.get(key).cloned().unwrap_or(enum_json_lua(
            lua,
            "MouseBehavior",
            "Default",
        )?)),
        "MouseIconEnabled" => Some(s.properties.get(key).cloned().unwrap_or(json!(true))),
        "MouseDeltaSensitivity" => Some(s.properties.get(key).cloned().unwrap_or(json!(1.0))),
        _ => None,
    };
    value.map(|v| super::values::from_json(lua, &v)).transpose()
}

fn setter(lua: &Lua, ctx: &WorldRef, id: &str, value: Value, key: &str) -> mlua::Result<bool> {
    if !ensure_service(ctx, "UserInputService", id) {
        return Ok(false);
    }
    let v = super::values::to_json(lua, &value)?;
    let current = state(lua)?;
    let mut s = current.borrow_mut();
    if key == "MouseBehavior" {
        if v.get("$enum")
            .and_then(|e| e.get("type"))
            .and_then(Json::as_str)
            != Some("MouseBehavior")
        {
            return Err(mlua::Error::RuntimeError(
                "MouseBehavior must be a MouseBehavior enum item".into(),
            ));
        }
        s.properties.insert(key.into(), v);
        return Ok(true);
    }
    if key == "MouseIconEnabled" {
        let enabled = v
            .as_bool()
            .ok_or_else(|| mlua::Error::RuntimeError("MouseIconEnabled must be boolean".into()))?;
        s.properties.insert(key.into(), json!(enabled));
        return Ok(true);
    }
    if key == "MouseDeltaSensitivity" {
        // Real 0.751 client: clamped to -10..10 (`write_rules`), NaN stored.
        let number = match &v {
            Json::Object(_) => super::values::json_number(&v)?,
            _ => v.as_f64().ok_or_else(|| {
                mlua::Error::RuntimeError("MouseDeltaSensitivity must be numeric".into())
            })?,
        };
        let number = (number as f32).clamp(-10.0, 10.0) as f64;
        let stored = if number.is_finite() { json!(number) } else { json!({"$number": "nan"}) };
        s.properties.insert(key.into(), stored);
        return Ok(true);
    }
    Ok(false)
}

fn input_method(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    mut args: MultiValue,
    method: &str,
) -> mlua::Result<MultiValue> {
    if !ensure_service(ctx, "UserInputService", id) {
        return Err(mlua::Error::RuntimeError(
            "live UserInputService receiver required".into(),
        ));
    }
    let mut out = MultiValue::new();
    match method {
        "GetSupportedGamepadKeyCodes" | "IsNavigationGamepad" | "SetNavigationGamepad"
        | "GetGamepadState" | "GetConnectedGamepads" | "GetNavigationGamepads"
        | "GetGamepadConnected" | "GamepadSupports" | "IsGamepadButtonDown" => {
            return gamepads::query(lua, ctx, &args, method);
        }
        "GetLastInputType" => out.push_back(super::values::from_json(
            lua,
            &enum_json_lua(
                lua,
                "UserInputType",
                &state(lua)?.borrow().last_type.clone().if_empty(LAST_INPUT_AT_REST),
            )?,
        )?),
        "GetFocusedTextBox" => out.push_back(
            focused_textbox(ctx)
                .map(|id| world::instance(lua, ctx, &id))
                .transpose()?
                .unwrap_or(Value::Nil),
        ),
        "GetMouseLocation" => {
            let s = state(lua)?;
            let s = s.borrow();
            out.push_back(super::values::from_json(
                lua,
                &json!({"$vector2":[s.mouse[0],s.mouse[1]]}),
            )?);
        }
        "GetMouseDelta" => {
            let s = state(lua)?;
            let s = s.borrow();
            let behavior = s
                .properties
                .get("MouseBehavior")
                .and_then(|v| v.get("$enum"))
                .and_then(|v| v.get("value"))
                .and_then(Json::as_i64)
                .unwrap_or(0);
            let sensitivity = s
                .properties
                .get("MouseDeltaSensitivity")
                .and_then(Json::as_f64)
                .unwrap_or(1.) as f32;
            let scale = if behavior == 0 { 0. } else { sensitivity };
            out.push_back(super::values::from_json(
                lua,
                &json!({"$vector2":[s.frame_delta[0]*scale,s.frame_delta[1]*scale]}),
            )?);
        }
        "IsKeyDown" | "IsMouseButtonPressed" => {
            let arg = args.pop_front().unwrap_or(Value::Nil);
            let encoded = super::values::to_json(lua, &arg)?;
            let wanted = encoded
                .get("$enum")
                .and_then(|e| e.get("name"))
                .and_then(Json::as_str)
                .unwrap_or("");
            let down = state(lua)?.borrow().contacts.values().any(|c| {
                if method == "IsKeyDown" {
                    c.input_type == "Keyboard" && c.key == wanted
                } else {
                    c.input_type == wanted
                }
            });
            out.push_back(Value::Boolean(down));
        }
        "GetKeysPressed" | "GetMouseButtonsPressed" => {
            let s = state(lua)?;
            let s = s.borrow();
            let result = lua.create_table()?;
            let mut i = 1;
            for contact in s.contacts.values() {
                let matches = if method == "GetKeysPressed" {
                    contact.input_type == "Keyboard"
                } else {
                    contact.input_type.starts_with("MouseButton")
                };
                if matches {
                    let v = world::instance(lua, ctx, &contact.id)?;
                    result.raw_set(i, v)?;
                    i += 1;
                }
            }
            out.push_back(Value::Table(result));
        }
        _ => {
            return Err(mlua::Error::RuntimeError(
                "unsupported UserInputService method".into(),
            ))
        }
    }
    Ok(out)
}

trait EmptyFallback {
    fn if_empty<'a>(&'a self, fallback: &'a str) -> &'a str;
}
impl EmptyFallback for str {
    fn if_empty<'a>(&'a self, fallback: &'a str) -> &'a str {
        if self.is_empty() {
            fallback
        } else {
            self
        }
    }
}

fn method_keys(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    input_method(lua, ctx, id, args, "GetKeysPressed")
}
fn method_buttons(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    input_method(lua, ctx, id, args, "GetMouseButtonsPressed")
}
fn method_keydown(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    input_method(lua, ctx, id, args, "IsKeyDown")
}

/// A real client's ControllerService holds one engine-made HumanoidController
/// named "Instance", the class's default Name (read on a real 0.751 client,
/// 23 Dec 2026: ControllerService.Instance, ClassName HumanoidController).
pub(super) fn ensure_humanoid_controller(lua: &Lua, ctx: &WorldRef, service: &str) -> mlua::Result<()> {
    if !world::children(ctx, service).iter().any(|id| world::is_a(ctx, id, "HumanoidController")) {
        world::create_initialized_instance(
            lua, ctx, "HumanoidController", Some(service),
            Some((world::default_instance_name("HumanoidController"), Default::default())), None,
        )?;
    }
    Ok(())
}

struct VehicleInput {
    seat: String,
    rider: String,
    applied: [f64; 2],
}

pub(super) fn vehicle_leave(lua: &Lua, ctx: &WorldRef, seat: &str, rider: &str) -> mlua::Result<()> {
    let Ok(data) = state(lua) else { return Ok(()) };
    let old = data.borrow_mut().vehicle.take_if(|v| v.seat == seat && v.rider == rider);
    if let Some(old) = old {
        write_vehicle_axes(lua, ctx, seat, old.applied, [0.; 2])?;
    }
    Ok(())
}

pub(super) fn vehicle_enter(lua: &Lua, ctx: &WorldRef, seat: &str, rider: &str) -> mlua::Result<()> {
    if ctx.borrow().nodes.server_owned(seat) != Some(false) { return Ok(()); }
    let Ok(data) = state(lua) else { return Ok(()) };
    let old = data.borrow_mut().vehicle.replace(Box::new(VehicleInput {
        seat: seat.into(), rider: rider.into(), applied: [0.; 2],
    }));
    if let Some(old) = old {
        write_vehicle_axes(lua, ctx, &old.seat, old.applied, [0.; 2])?;
    }
    update_vehicle(lua, ctx)
}

fn write_vehicle_axes(lua: &Lua, ctx: &WorldRef, seat: &str, old: [f64; 2], next: [f64; 2]) -> mlua::Result<()> {
    if ctx.borrow().nodes.live_class_name(seat) != Some("VehicleSeat") { return Ok(()); }
    for (i, key) in ["ThrottleFloat", "SteerFloat"].into_iter().enumerate() {
        if old[i] == next[i] { continue; }
        // Releasing a control must not erase a newer script override.
        if next[i] == 0. && world::get_property(ctx, seat, key)?.as_f64() != Some(old[i]) {
            continue;
        }
        world::set_property(lua, ctx, seat, key, json!(next[i]))?;
    }
    Ok(())
}

pub(super) fn update_vehicle(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let Ok(data) = state(lua) else { return Ok(()) };
    let (seat, old, next) = {
        let mut s = data.borrow_mut();
        let Some(v) = s.vehicle.as_ref() else { return Ok(()) };
        if !super::seats::is_local_humanoid(ctx, &v.rider)
            || !ctx.borrow().nodes.is_live(&v.rider)
            || !ctx.borrow().nodes.is_live(&v.seat)
        {
            let stale = s.vehicle.take().unwrap();
            drop(s);
            return write_vehicle_axes(lua, ctx, &stale.seat, stale.applied, [0.; 2]);
        }
        // Stick and pedals belong to the same controller. Preserve the
        // other pads' held inputs so a slot handoff needs no new press.
        let active = s.gamepads.first_key_value();
        let mut throttle = KeyAxis::default();
        let mut steering = KeyAxis::default();
        let mut pedals = KeyAxis::default();
        let mut arrows = KeyAxis::default();
        for c in s.contacts.values().filter(|c| c.driving) {
            if c.input_type == "Keyboard" {
                match c.key.as_str() {
                    "W" | "Up" => throttle.positive = true,
                    "S" | "Down" => throttle.negative = true,
                    "D" => steering.positive = true,
                    "A" => steering.negative = true,
                    "Right" => arrows.positive = true,
                    "Left" => arrows.negative = true,
                    _ => {}
                }
            } else if active.is_some_and(|(&slot, _)| gamepads::slot(&c.input_type) == Some(slot)) {
                match c.key.as_str() {
                    "ButtonR2" => pedals.positive = true,
                    "ButtonL2" => pedals.negative = true,
                    _ => {}
                }
            }
        }
        // VehicleController applies digital pedal and steering actions
        // on top of the current movement vector, not as analog pressure.
        let [y,x] = movement_stick(active.map(|(_, pad)| pad));
        let next = [
            (throttle.resolve(y) + pedals.resolve(0.)).clamp(-1.,1.),
            (steering.resolve(x) + arrows.resolve(0.)).clamp(-1.,1.),
        ];
        if next == v.applied { return Ok(()); }
        let v = s.vehicle.as_mut().unwrap();
        (v.seat.clone(), std::mem::replace(&mut v.applied, next), next)
    };
    write_vehicle_axes(lua, ctx, &seat, old, next)
}

const JUMP: i32 = 32;
const DISMOUNT: i32 = 8;

fn controller_button(device: &str, key: &str) -> Option<i32> {
    match (device, key) {
        ("Keyboard", "Space") => Some(JUMP),
        (pad, "ButtonA") if gamepads::slot(pad).is_some() => Some(JUMP),
        ("Keyboard", "Backspace") => Some(DISMOUNT),
        _ => None,
    }
}

fn button_down(input: &InputState, button: i32) -> bool {
    input.contacts.values().any(|c| controller_button(&c.input_type, &c.key) == Some(button))
}

pub(super) fn forget_controller(lua: &Lua, id: &str) {
    if let Ok(input) = state(lua) {
        input.borrow_mut().controller_buttons.remove(id);
    }
}

fn controller_method(lua: &Lua, id: &str, args: MultiValue, method: &str) -> mlua::Result<MultiValue> {
    let button = super::enums::cast_enum_arg(lua, "Button", args.front(), 1)?;
    let input = state(lua)?;
    match method {
        "GetButton" | "getButton" => {
            let s = input.borrow();
            let held = s.controller_buttons.get(id).is_some_and(|b| b.contains_key(&button))
                && button_down(&s, button);
            return Ok(MultiValue::from_vec(vec![Value::Boolean(held)]));
        }
        "UnbindButton" => {
            let mut s = input.borrow_mut();
            if let Some(bindings) = s.controller_buttons.get_mut(id) {
                bindings.remove(&button);
                if bindings.is_empty() {
                    s.controller_buttons.remove(id);
                }
            }
        }
        _ => {
            let caption = super::arg_cast::check_string(lua, &args, 1, method)?;
            if caption.as_bytes().len() > 1024 {
                return Err(mlua::Error::RuntimeError("Caption too long".into()));
            }
            input.borrow_mut().controller_buttons.entry(id.to_owned()).or_default()
                .insert(button, caption.as_bytes().to_vec().into_boxed_slice());
        }
    }
    Ok(MultiValue::new())
}

#[derive(Default)]
struct KeyAxis {
    positive: bool,
    negative: bool,
}

impl KeyAxis {
    fn resolve(&self, analog: f64) -> f64 {
        // Opposing keys explicitly request neutral. Only an idle keyboard
        // hands the axis back to the current stick position.
        match (self.positive, self.negative) {
            (true, true) => 0.,
            (true, false) => 1.,
            (false, true) => -1.,
            (false, false) => analog,
        }
    }
}

fn stick_active([x,y]: [f64;2]) -> bool {
    x*x + y*y > 0.2*0.2
}

// Apply the radial deadzone only to movement, preserving raw queries.
fn movement_stick(active: Option<&gamepads::Pad>) -> [f64; 2] {
    active.and_then(|pad| {
        let [x, y] = pad.sticks[0];
        (pad.driving && stick_active([x,y])).then_some([y, x])
    }).unwrap_or_default()
}

pub(super) fn skateboard_axes(lua: &Lua) -> [f64; 2] {
    let Ok(input) = state(lua) else { return [0.; 2] };
    let input = input.borrow();
    let stick = movement_stick(input.gamepads.first_key_value().map(|(_, pad)| pad));
    let mut throttle = KeyAxis::default();
    let mut steering = KeyAxis::default();
    for c in input.contacts.values().filter(|c| c.driving) {
        match c.key.as_str() {
            "W" => throttle.positive = true,
            "S" => throttle.negative = true,
            "D" => steering.positive = true,
            "A" => steering.negative = true,
            _ => {}
        }
    }
    [throttle.resolve(stick[0]), steering.resolve(stick[1])].map(|v| v.clamp(-1.,1.))
}

fn modifier_down(lua: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let modifier = super::enums::cast_enum_arg(lua, "ModifierKey", args.front(), 1)?;
    let keys: &[&str] = match modifier {
        0 => &["LeftShift", "RightShift"],
        1 => &["LeftControl", "RightControl"],
        2 => &["LeftAlt", "RightAlt"],
        3 => &["LeftMeta", "RightMeta", "LeftSuper", "RightSuper"],
        _ => &[],
    };
    // Inspect this VM's held contacts, including modifiers on a mouse
    // click. Releasing one side cannot clear the other.
    let down =
        state(lua)?.borrow().contacts.values().any(|contact| {
            contact.input_type == "Keyboard" && keys.contains(&contact.key.as_str())
        });
    Ok(MultiValue::from_vec(vec![Value::Boolean(down)]))
}

fn method_buttondown(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    input_method(lua, ctx, id, args, "IsMouseButtonPressed")
}
fn method_last(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    input_method(lua, ctx, id, args, "GetLastInputType")
}
fn method_focused(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    input_method(lua, ctx, id, args, "GetFocusedTextBox")
}
fn method_location(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    input_method(lua, ctx, id, args, "GetMouseLocation")
}
fn method_delta(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    input_method(lua, ctx, id, args, "GetMouseDelta")
}

// A Lua handle, signal, child, tag or ObjectValue can outlive the release.
pub(super) fn prune_inputs(lua: &Lua, ctx: &WorldRef, ids: &mut Vec<String>) -> mlua::Result<()> {
    let cache = world::instance_cache_table(lua, ctx)?;
    let mut gone = Vec::new();
    {
        let w = ctx.borrow();
        for id in ids.iter() {
            if w.nodes.live_class_name(id) != Some("InputObject")
                || w.nodes.parent(id).flatten().is_some()
                || world::instance_belongs_to(&cache.raw_get_existing_str::<Value>(id.as_bytes())?, ctx)
                || super::signals::has_instance_signals(lua, &ctx, id)
                || w.nodes.tags_of(id).is_some_and(|tags| !tags.is_empty())
                || !w.live_children(id).is_empty()
            { continue; }
            gone.push(id.clone());
        }
        super::pathfinding::protect_object_references(&w, "InputObject", &mut gone);
    }
    if !gone.is_empty() {
        ctx.borrow_mut().forget_unreferenced_paths(&gone);
    }
    let w = ctx.borrow();
    ids.retain(|id| w.nodes.live_class_name(id) == Some("InputObject"));
    if ids.capacity() > ids.len().saturating_mul(4).max(128) {
        ids.shrink_to_fit();
    }
    Ok(())
}

impl InputState {
    fn sweep_released(&mut self, lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
        // Amortize the world index cleanup and skip scans between collections.
        if self.released.len() < 32 { return Ok(()); }
        if self.release_marker.is_none() {
            let marker = lua.create_table()?;
            let meta = lua.create_table()?;
            meta.set("__mode", "v")?;
            marker.set_metatable(Some(meta))?;
            self.release_marker = Some(marker);
        }
        let marker = self.release_marker.as_ref().unwrap();
        if marker.raw_get::<Value>(1)?.is_nil() {
            marker.raw_set(1, lua.create_table()?)?;
            prune_inputs(lua, ctx, &mut self.released)?;
        }
        Ok(())
    }
}

const INPUT_FIELDS: [&str;5] = ["UserInputType","KeyCode","Position","Delta","UserInputState"];

fn write_input_object(lua: &Lua, ctx: &WorldRef, id: &str, type_value: Json,
    key_value: Json, state_name: &str, event: &Json) -> mlua::Result<u8> {
    let vector = |key: &str| json!({"$vector3":event.get(key).cloned().unwrap_or_else(||json!([0,0,0]))});
    let fields = [type_value,key_value,vector("position"),vector("delta"),
        enum_json_lua(lua,"UserInputState",state_name)?];
    let mut w = ctx.borrow_mut();
    if w.nodes.live_class_name(id)==Some("InputObject") && w.nodes.server_owned(id)==Some(false) {
        let data = w.nodes.data_mut(id).ok_or_else(||mlua::Error::runtime("Input unavailable"))?;
        let mut changed = 0;
        for (i,(key,value)) in INPUT_FIELDS.into_iter().zip(fields).enumerate() {
            if data.local_overrides.get(key).or_else(||data.properties.get(key))!=Some(&value) {
                changed |= 1<<i;
            }
            data.local_overrides.remove(key);
            if data.properties.get(key)!=Some(&value) {
                data.properties.insert(key.into(),value);
            }
        }
        return Ok(changed);
    }
    if w.nodes.contains_key(id) {
        return Err(mlua::Error::runtime("Input identity unavailable"));
    }
    let mut data = world::NodeData::default();
    for (key,value) in INPUT_FIELDS.into_iter().zip(fields) {
        data.properties.insert(key.into(),value);
    }
    w.nodes.insert(id.to_owned(),Node {
        id:id.to_owned(), class_name:"InputObject".into(), name:"InputObject".into(),
        parent:None, destroyed:false, parent_locked:false, server_owned:false,
        received_creation_complete:false, attributes_known:true, collection_tags_known:true,
        projected:None, data:data.pack(),
    });
    Ok(0)
}

fn get_input(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Option<Value>> {
    if !world::is_a(ctx, id, "InputObject")
        || !matches!(
            key,
            "KeyCode" | "UserInputType" | "UserInputState" | "Position" | "Delta"
        )
    {
        return Ok(None);
    }
    let data = world::get_property(ctx, id, key)?;
    Ok(Some(super::values::from_json(lua, &data)?))
}

fn set_input(lua: &Lua, ctx: &WorldRef, id: &str, value: Value, key: &str) -> mlua::Result<bool> {
    if !world::is_a(ctx, id, "InputObject")
        || !matches!(
            key,
            "KeyCode" | "UserInputType" | "UserInputState" | "Position" | "Delta"
        )
    {
        return Ok(false);
    }
    let encoded = super::values::to_json(lua, &value)?;
    if matches!(key, "KeyCode" | "UserInputType" | "UserInputState")
        && encoded.get("$enum").is_none()
    {
        return Err(mlua::Error::RuntimeError(format!(
            "{key} must be an EnumItem"
        )));
    }
    if matches!(key, "Position" | "Delta") && encoded.get("$vector3").is_none() {
        return Err(mlua::Error::RuntimeError(format!("{key} must be Vector3")));
    }
    world::set_property(lua, ctx, id, key, encoded)?;
    Ok(true)
}

/// Apply a frontend/local input command to this VM. The accepted event fields
/// match the existing input bridge schema; an array may be supplied directly
/// or as `{ "events": [...] }`. No OS device is touched.
pub fn action(lua: &Lua, ctx: &WorldRef, action: &Json) -> mlua::Result<()> {
    action_with_origin(lua, ctx, action, false)
}

fn action_with_origin(
    lua: &Lua,
    ctx: &WorldRef,
    action: &Json,
    synthetic: bool,
) -> mlua::Result<()> {
    dispatch_batch(lua,ctx,action,synthetic,true,false)
}

// The focus event already represents these releases on a recording. Do not
// record them again before the batch containing the original press.
fn dispatch_batch(lua:&Lua,ctx:&WorldRef,action:&Json,synthetic:bool,record:bool,playback:bool)->mlua::Result<()> {
    if action
        .get("kind")
        .and_then(Json::as_str)
        .is_some_and(|k| matches!(k, "text_focus" | "text_blur" | "text_edit" | "text_select"))
    {
        return text_action(lua, ctx, action);
    }
    if let Some(kind) = action
        .get("kind")
        .and_then(Json::as_str)
        .filter(|k| matches!(*k, "pointer_enter" | "pointer_leave"))
    {
        let (Some(id), Some([x, y])) = (
            action["id"].as_str(),
            action["position"].as_array().map(Vec::as_slice),
        ) else {
            return Err(mlua::Error::RuntimeError("invalid GUI hover".into()));
        };
        if action.as_object().is_none_or(|o| o.len() != 3) || id.len() > 128 || id.is_empty() {
            return Err(mlua::Error::RuntimeError("invalid GUI hover".into()));
        }
        return gui::interaction::hover(
            lua, ctx, id, kind == "pointer_enter",
            bounded_number(x, 32768., "hover position")?,
            bounded_number(y, 32768., "hover position")?,
        );
    }
    if let Some(kind) = action
        .get("kind")
        .and_then(Json::as_str)
        .filter(|k| matches!(*k, "click" | "pointer_down" | "pointer_up" | "pointer_cancel"))
    {
        pointer_action(lua, ctx, action)?;
        let phase = if kind == "pointer_down" {
            "Begin"
        } else {
            "End"
        };
        super::idle::record_activity(lua, "MouseButton1", phase, synthetic);
        return Ok(());
    }
    if action
        .get("kind")
        .and_then(Json::as_str)
        .is_some_and(|k| matches!(k, "scroll" | "wheel" | "scroll_release"))
    {
        scroll_action(lua, ctx, action)?;
        if action["kind"] == "scroll_release" {
            super::idle::record_activity(lua, "Touch", "End", synthetic);
        } else {
            super::idle::record_activity(lua, "MouseWheel", "Change", synthetic);
        }
        return Ok(());
    }
    let events = action
        .as_array()
        .or_else(|| action.get("events").and_then(Json::as_array))
        .ok_or_else(|| mlua::Error::RuntimeError("input action requires an events array".into()))?;
    // Mouse events at screen points (live input, the executor's mouse
    // functions): the GUI under the point sees them first (input_screen.rs).
    let screen = action.get("screen") == Some(&Json::Bool(true));
    let screen_inset = if screen { super::input_screen::inset(ctx) } else { [0.; 2] };
    if events.len() > MAX_BATCH {
        return Err(mlua::Error::RuntimeError(
            "input batch limit exceeded".into(),
        ));
    }
    let sid = ctx
        .borrow()
        .services
        .get("UserInputService")
        .cloned()
        .ok_or_else(|| mlua::Error::RuntimeError("input service unavailable".into()))?;
    let mut parsed = Vec::with_capacity(events.len());
    for e in events {
        let phase = e
            .get("phase")
            .and_then(Json::as_str)
            .ok_or_else(|| mlua::Error::RuntimeError("input event phase is missing".into()))?;
        let input_type = e
            .get("input_type")
            .and_then(Json::as_str)
            .ok_or_else(|| mlua::Error::RuntimeError("input type is missing".into()))?;
        let key = e.get("key_code").and_then(Json::as_str).unwrap_or("None");
        let pad = gamepads::slot(input_type);
        if matches!(phase, "connect" | "disconnect") {
            if pad.is_none() || (e.as_object().is_none_or(|obj| obj.len() != 2)
                && crate::input_bridge::standard_pad(e).is_none())
                || (phase == "connect" && state(lua)?.borrow().capabilities.get("GamepadEnabled") != Some(&true))
            {
                return Err(mlua::Error::RuntimeError("invalid gamepad connection event".into()));
            }
            parsed.push((e.clone(), input_type.to_owned(), key.to_owned(), phase.to_owned(), None));
            continue;
        }
        if pad.is_none() && !matches!(
            input_type,
            "Keyboard"
                | "MouseButton1"
                | "MouseButton2"
                | "MouseButton3"
                | "MouseWheel"
                | "MouseMovement"
                | "Touch"
                | "Focus"
        ) {
            return Err(mlua::Error::RuntimeError(
                "unsupported local input type".into(),
            ));
        }
        let event_state = match phase {
            "begin" => "Begin",
            "change" => "Change",
            "end" => "End",
            "cancel" => "Cancel",
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "invalid input event phase".into(),
                ))
            }
        };
        if input_type == "Keyboard" && key == "None" {
            return Err(mlua::Error::RuntimeError(
                "keyboard input requires a KeyCode".into(),
            ));
        }
        let controller = match pad {
            Some(slot) => Some((slot, gamepads::code(lua, key)?)),
            None => None,
        };
        if input_type != "Keyboard" && pad.is_none() && key != "None" {
            return Err(mlua::Error::RuntimeError(
                "KeyCode is only valid for keyboard or gamepad input".into(),
            ));
        }
        if matches!(input_type, "MouseMovement" | "MouseWheel") && event_state != "Change" {
            return Err(mlua::Error::RuntimeError(
                "mouse movement and wheel require change phase".into(),
            ));
        }
        if input_type == "Touch" && event_input_id(e).is_none() {
            return Err(mlua::Error::RuntimeError(
                "touch input requires input_id".into(),
            ));
        }
        if e.get("processed").is_some_and(|v| !v.is_boolean()) {
            return Err(mlua::Error::RuntimeError(
                "processed must be boolean".into(),
            ));
        }
        for field in ["position", "delta"] {
            if let Some(v) = e.get(field) {
                check_vector(v, 3, field)?;
            }
        }
        if let Some(v) = e.get("mouse_location") {
            check_vector(v, 2, "mouse_location")?;
        }
        let cap = if pad.is_some() {
            "GamepadEnabled"
        } else if input_type == "Keyboard" {
            "KeyboardEnabled"
        } else if input_type == "Touch" {
            "TouchEnabled"
        } else if input_type == "Focus" {
            ""
        } else {
            "MouseEnabled"
        };
        if !cap.is_empty()
            && event_state != "End"
            && event_state != "Cancel"
            && state(lua)?.borrow().capabilities.get(cap) != Some(&true)
        {
            return Err(mlua::Error::RuntimeError(format!("{cap} is disabled")));
        }
        if input_type == "Focus" && !matches!(event_state, "Begin" | "End" | "Cancel") {
            return Err(mlua::Error::RuntimeError(
                "window focus input requires begin or end".into(),
            ));
        }
        parsed.push((
            e.clone(),
            input_type.to_owned(),
            key.to_owned(),
            event_state.to_owned(),
            controller,
        ));
    }
    for (mut event, input_type, key, state_name, controller) in parsed {
        let screen_mouse = screen && matches!(input_type.as_str(),
            "MouseButton1" | "MouseButton2" | "MouseButton3" | "MouseMovement" | "MouseWheel");
        if screen_mouse {
            // `position` is the GuiObject space; GetMouseLocation adds the inset.
            // A mouse is at a whole pixel (a page's scaled preview, or an
            // executor's mousemoveabs(400.5, 300.2), would give scripts a
            // PlayerMouse.X or MouseButton1Down x no real mouse gives).
            if let Some([x, y]) = event.get("position").and_then(Json::as_array)
                .and_then(|p| Some([p.first()?.as_f64()?, p.get(1)?.as_f64()?]))
            {
                let (x, y) = (x.round(), y.round());
                event["position"][0] = json!(x);
                event["position"][1] = json!(y);
                event["mouse_location"] = json!([x + screen_inset[0], y + screen_inset[1]]);
            }
            // A free cursor's movement has no Delta on a real client (the
            // camera scripts turn by every movement's Delta): only a locked
            // mouse (MouseBehavior LockCenter or LockCurrentPosition, as while
            // right-dragging the camera) reports one, in whole pixels too.
            if input_type == "MouseMovement" {
                let behavior = state(lua)?.borrow().properties.get("MouseBehavior")
                    .and_then(|v| v["$enum"]["value"].as_i64()).unwrap_or(0);
                if behavior == 0 {
                    event["delta"] = json!([0, 0, 0]);
                } else if let Some([dx, dy]) = event.get("delta").and_then(Json::as_array)
                    .and_then(|d| Some([d.first()?.as_f64()?, d.get(1)?.as_f64()?]))
                {
                    event["delta"] = json!([dx.round(), dy.round(), 0]);
                }
            }
        }
        if matches!(state_name.as_str(), "connect" | "disconnect") {
            let standard=crate::input_bridge::standard_pad(&event)
                .map(|(buttons,sticks,rumble)| (buttons,sticks,rumble && !playback && !synthetic));
            gamepads::connection(lua, ctx, &sid, &input_type, state_name == "connect",standard)?;
            continue;
        }
        super::idle::record_activity(lua, &input_type, &state_name, synthetic);
        let key_name = if input_type == "Keyboard" || controller.is_some() {
            key.as_str()
        } else {
            "None"
        };
        let input_tag = enum_json_lua(lua, "UserInputType", &input_type)?;
        let key_tag = enum_json_lua(lua, "KeyCode", key_name)?;
        let id;
        let changed;
        let (old_type, old_preferred);
        let mut connected = false;
        let mut stick_direction = None;
        let mut touch_slot = None;
        let button_before;
        // The InputObject's UserInputState and the signal it fires (see the
        // mouse's first movement below); handlers that follow the motion
        // itself keep the event's own phase.
        let mut object_state = state_name.as_str();
        {
            let state = state(lua)?;
            let mut s = state.borrow_mut();
            button_before = controller_button(&input_type, &key)
                .filter(|_| !s.controller_buttons.is_empty())
                .map(|button| (button, button_down(&s, button)));
            old_type = if s.last_type.is_empty() {
                LAST_INPUT_AT_REST.to_owned()
            } else {
                s.last_type.clone()
            };
            old_preferred = s.preferred.clone();
            let identity = if input_type == "Keyboard" {
                format!("key:{key}")
            } else if controller.is_some() {
                format!("{input_type}:{key}")
            } else if let Some(token) = event_input_id(&event) {
                format!("{input_type}:{token}")
            } else {
                input_type.to_owned()
            };
            let stick = controller.is_some_and(|(_, code)| matches!(code, 1016 | 1017));
            let driving = s.window_focused && event["processed"] != true
                && ctx.borrow().focused_textbox.is_none();
            let continuous = stick || matches!(input_type.as_str(), "MouseMovement" | "MouseWheel" | "Focus");
            if !continuous
                && state_name == "Begin"
                && !s.contacts.contains_key(&identity)
                && s.contacts.len() >= MAX_HELD
            {
                return Err(mlua::Error::RuntimeError(
                    "pressed input limit exceeded".into(),
                ));
            }
            if !continuous && state_name == "Begin" && s.contacts.contains_key(&identity) {
                return Err(mlua::Error::RuntimeError("input is already pressed".into()));
            }
            if !continuous && state_name != "Begin" && !s.contacts.contains_key(&identity) {
                if matches!(state_name.as_str(),"End"|"Cancel") {
                    if let Some(i)=s.cancelled_contacts.iter().position(|k|k==&identity) {
                        s.cancelled_contacts.remove(i);
                        continue;
                    }
                }
                return Err(mlua::Error::RuntimeError(
                    "input must begin before change or end".into(),
                ));
            }
            if matches!(input_type.as_str(), "MouseButton1" | "MouseButton2" | "MouseButton3" | "MouseMovement" | "MouseWheel") {
                // Paired samples establish the screen-to-viewport offset.
                // Button releases and focus cancellation may omit both points.
                let screen = event.get("mouse_location");
                let bounded = |v: f32| v.clamp(f32::MIN, f32::MAX);
                if let Some(point) = event.get("position") {
                    let xy = [0, 1].map(|i| point[i].as_f64().unwrap() as f32);
                    if let Some(loc) = screen {
                        s.mouse_inset = [0, 1].map(|i| bounded(loc[i].as_f64().unwrap() as f32 - xy[i]));
                    } else {
                        event["mouse_location"] = json!([0, 1].map(|i| bounded(xy[i] + s.mouse_inset[i])));
                    }
                } else {
                    let xy = [0, 1].map(|i| {
                        let raw = screen.map_or(s.mouse[i], |loc| loc[i].as_f64().unwrap() as f32);
                        bounded(raw - s.mouse_inset[i])
                    });
                    let steps = if input_type == "MouseWheel" {
                        event["delta"][2].as_f64().unwrap_or_default()
                    } else { 0.0 };
                    event["position"] = json!([xy[0], xy[1], steps]);
                }
            }
            let mut touch_position=None;
            if input_type=="Touch" {
                let contact=s.contacts.get(&identity);
                touch_slot=contact.and_then(|c|c.touch_slot).or_else(|| {
                    (0..MAX_HELD).find(|i| !s.contacts.values().any(|c|c.touch_slot==Some(*i)))
                });
                // Use device coordinates, not the script-writable InputObject.
                // Focus loss and device removal send a phase without a point.
                let previous=contact.and_then(|c|c.touch_position);
                if let Some(point)=event.get("position") {
                    let current=[0,1,2].map(|i|point[i].as_f64().unwrap_or_default() as f32);
                    if let Some(old)=previous.filter(|_|event.get("delta").is_none()) {
                        let delta=[0,1,2].map(|i|(current[i]-old[i]).clamp(f32::MIN,f32::MAX));
                        event["delta"]=json!(delta);
                    }
                    touch_position=Some(current);
                } else if let Some(old)=previous {
                    event["position"]=json!(old);
                    touch_position=Some(old);
                }
            }
            let mut pad_position = [0.;3];
            let existing = if let Some((slot, code)) = controller {
                connected = !s.gamepads.contains_key(&slot);
                let previous = s.gamepads.get(&slot).and_then(|p| p.inputs.get(&code));
                pad_position = gamepads::sample(&mut event,previous,&state_name,stick);
                previous.map(|sample| sample.id.clone())
            } else if continuous {
                s.continuous.get(&input_type).cloned()
            } else {
                s.contacts.get(&identity).map(|c| c.id.clone())
            };
            // The mouse's first movement makes its InputObject: on a real
            // 0.751 client it starts in Begin and fires InputBegan (the GUI
            // object's and UserInputService's); every later movement of that
            // object is a Change (world-input's capture, 26 Dec 2026).
            if input_type == "MouseMovement" && existing.is_none() {
                object_state = "Begin";
            }
            id = if let Some(id) = existing {
                id
            } else {
                s.sweep_released(lua,ctx)?;
                s.next_id = s.next_id.saturating_add(1);
                format!("__input_{}", s.next_id)
            };
            changed=write_input_object(lua,ctx,&id,input_tag.clone(),key_tag.clone(),object_state,&event)?;
            if let Some((slot, code)) = controller {
                let pad = s.gamepads.entry(slot).or_default();
                // A held stick produces Change events even while chat owns
                // input. Only a new excursion from neutral may resume driving.
                let can_steer = pad.driving || !stick_active(pad.sticks[0]);
                pad.observed |= 1 << (code-1000);
                pad.inputs.entry(code).and_modify(|s| s.position=pad_position)
                    .or_insert_with(|| gamepads::Sample { id:id.clone(), position:pad_position });
                if stick {
                    pad.playback_sticks[(code-1016) as usize] = playback
                        && !matches!(state_name.as_str(),"End"|"Cancel");
                    pad.sticks[(code-1016) as usize] = if matches!(state_name.as_str(),"End"|"Cancel") {
                        [0.;2]
                    } else {
                        [0,1].map(|i| event["position"][i].as_f64().unwrap_or(0.))
                    };
                }
                if code == 1016 {
                    stick_direction = pad.direction(&event, &state_name);
                    pad.driving = driving && can_steer && !matches!(state_name.as_str(), "End" | "Cancel");
                }
            }
            if continuous && !stick {
                s.continuous.insert(input_type.clone(), id.clone());
                if input_type == "Focus" {
                    s.window_focused = state_name == "Begin";
                    if !s.window_focused {
                        for (&slot,pad) in &mut s.gamepads { gamepads::stop(ctx,slot,pad,0); }
                    }
                }
            } else if stick || state_name == "End" || state_name == "Cancel" {
                // Gamepads keep stable per-button samples after release.
                if let Some(contact) = s.contacts.remove(&identity) {
                    if controller.is_none() { s.released.push(contact.id); }
                }
                if !stick && state_name=="Cancel" {
                    if s.cancelled_contacts.len()>=MAX_HELD {s.cancelled_contacts.pop_front();}
                    s.cancelled_contacts.push_back(identity);
                }
            } else {
                if state_name=="Begin" {
                    if let Some(i)=s.cancelled_contacts.iter().position(|k|k==&identity) {
                        s.cancelled_contacts.remove(i);
                    }
                }
                let (order,previous,owned,can_drive) = if let Some(contact) = s.contacts.get(&identity) {
                    (contact.order,contact.pressure,contact.playback && playback,contact.driving)
                } else {
                    s.next_press = s.next_press.saturating_add(1);
                    (s.next_press,1.,playback,true)
                };
                let pressure = if controller.is_some() && matches!(key.as_str(),"ButtonL2"|"ButtonR2") {
                    event["position"][2].as_f64().unwrap_or(previous).clamp(0.,1.)
                } else { 1. };
                s.contacts.insert(
                    identity,
                    Contact {
                        playback: owned,
                        driving: driving && can_drive && (input_type == "Keyboard" ||
                            (controller.is_some() && matches!(key.as_str(), "ButtonL2" | "ButtonR2"))),
                        touch_slot,
                        touch_position,
                        order,
                        pressure,
                        id: id.clone(),
                        input_type: input_type.clone(),
                        key: key.clone(),
                    },
                );
            }
            s.last_type = input_type.clone();
            if controller.is_some() && !matches!(state_name.as_str(), "End" | "Cancel") {
                s.preferred = "Gamepad".into();
            } else if input_type == "Touch" && state_name == "Begin" {
                s.preferred = "Touch".into();
            }
            if state_name != "End"
                && state_name != "Cancel"
                && matches!(
                    input_type.as_str(),
                    "Keyboard"
                        | "MouseButton1"
                        | "MouseButton2"
                        | "MouseButton3"
                        | "MouseWheel"
                        | "MouseMovement"
                )
                && (s.capabilities.get("KeyboardEnabled") == Some(&true)
                    || s.capabilities.get("MouseEnabled") == Some(&true))
            {
                s.preferred = "KeyboardAndMouse".into();
            }
            if let Some(loc) = event
                .get("mouse_location")
                .and_then(Json::as_array)
                .filter(|a| a.len() == 2)
            {
                s.mouse = [
                    loc[0].as_f64().unwrap_or(0.) as f32,
                    loc[1].as_f64().unwrap_or(0.) as f32,
                ];
            }
            if let Some(delta) = event
                .get("delta")
                .and_then(Json::as_array)
                .filter(|a| input_type=="MouseMovement" && s.window_focused && a.len()>=2)
            {
                if !playback && !s.mouse_motion_pending {
                    s.frame_delta=[0.;2];
                }
                for i in 0..2 {
                    s.frame_delta[i]=(s.frame_delta[i]+delta[i].as_f64().unwrap_or(0.) as f32)
                        .clamp(f32::MIN,f32::MAX);
                }
                // Playback runs inside step; host events precede the frame.
                s.mouse_motion_pending=!playback;
            }
        }
        if screen_mouse {
            let pick = || {
                refresh_mouse_pick(lua, ctx);
                state(lua).ok().and_then(|s| s.borrow().mouse_pick.as_ref().map(|p| p.target.clone()))
            };
            if let Some(sunk) = super::input_screen::route(lua, ctx, &input_type, &state_name, &id, &event, &pick)? {
                event["processed"] = Json::Bool(sunk);
            }
        }
        let mut args = MultiValue::new();
        args.push_back(world::instance(lua, ctx, &id)?);
        // Deliver after the contact map and device samples are committed.
        if changed!=0 && super::signals::has_instance_signals(lua,ctx,&id) {
            for (i,key) in INPUT_FIELDS.into_iter().enumerate() {
                if changed & (1<<i)!=0 {
                    world::emit_property_changed_direct(lua,ctx,&id,key)?;
                }
            }
        }
        args.push_back(Value::Boolean(
            event
                .get("processed")
                .and_then(Json::as_bool)
                .unwrap_or(false),
        ));
        // Before any input PreferredInput reads KeyboardAndMouse (a desktop
        // client's), so the first keyboard or mouse input changes nothing a
        // script can see: no Changed signal for the same value.
        let preferred_now = state(lua)?.borrow().preferred.clone();
        let shown = |p: &str| if p.is_empty() { "KeyboardAndMouse".to_owned() } else { p.to_owned() };
        if shown(&old_preferred) != shown(&preferred_now) {
            if !synthetic {
                super::styling::query::preferred(ctx, &preferred_now);
            }
            world::emit_property_changed(lua, ctx, &sid, "PreferredInput")?;
        }
        if connected {
            let item = super::enums::enum_item(lua, "UserInputType", &input_type)?;
            super::signals::fire(lua, ctx, &sid, "GamepadConnected",
                MultiValue::from_vec(vec![Value::UserData(item)]))?;
        }
        if old_type != input_type {
            let item = super::enums::enum_item(lua, "UserInputType", &input_type)?;
            super::signals::fire(
                lua,
                ctx,
                &sid,
                "LastInputTypeChanged",
                MultiValue::from_vec(vec![Value::UserData(item)]),
            )?;
        }
        let signal = match object_state {
            "Begin" => "InputBegan",
            "Change" => "InputChanged",
            _ => "InputEnded",
        };
        super::signals::fire(lua, ctx, &sid, signal, args)?;
        if connected || input_type == "Keyboard" || (controller.is_some()
            && matches!(key.as_str(), "Thumbstick1" | "ButtonL2" | "ButtonR2")) {
            update_vehicle(lua, ctx)?;
        }
        if let Some((button, before)) = button_before {
            // Merge physical sources: a second press or partial release
            // must not toggle a logical button. Include focus cancellation.
            let input = state(lua)?;
            let targets = {
                let s = input.borrow();
                if before == button_down(&s, button) {
                    Vec::new()
                } else {
                    s.controller_buttons.iter().filter(|(_, b)| b.contains_key(&button))
                        .map(|(id, _)| id.clone()).collect::<Vec<_>>()
                }
            };
            for target in targets {
                if ctx.borrow().nodes.is_live(&target) {
                    let item = super::enums::enum_item(lua, "Button", if button == JUMP { "Jump" } else { "Dismount" })?;
                    super::signals::fire(lua, ctx, &target, "ButtonChanged",
                        MultiValue::from_vec(vec![Value::UserData(item)]))?;
                }
            }
        }
        if input_type == "Keyboard" && key == "Escape" && state_name == "Begin"
            && ctx.borrow().nodes.static_class_count(&["SkateboardPlatform"]) != 0
        {
            super::seats::release_board(lua, ctx)?;
        }
        if input_type == "Focus" && state_name == "Begin" {
            super::signals::fire(lua, ctx, &sid, "WindowFocused", MultiValue::new())?;
        }
        if input_type == "Focus" && matches!(state_name.as_str(), "End" | "Cancel") {
            cancel_devices(lua,ctx,|_|true,None,false)?;
            super::signals::fire(lua, ctx, &sid, "WindowFocusReleased", MultiValue::new())?;
        }
        if input_type == "Touch" {
            let touch_signal = match state_name.as_str() {
                "Begin" => "TouchStarted",
                "Change" => "TouchMoved",
                _ => "TouchEnded",
            };
            let touch_args = MultiValue::from_vec(vec![
                world::instance(lua, ctx, &id)?,
                Value::Boolean(
                    event
                        .get("processed")
                        .and_then(Json::as_bool)
                        .unwrap_or(false),
                ),
            ]);
            super::signals::fire(lua, ctx, &sid, touch_signal, touch_args)?;
        }
        if matches!(input_type.as_str(), "MouseButton1" | "MouseMovement" | "Touch" | "Focus") {
            if let Err(error) = super::engine_methods::ui_pointer(lua,ctx,&input_type,&state_name,&id,&event) {
                let _ = super::source_helpers::engine_warning(lua,ctx,&format!("UIDragDetector: {error}"));
            }
            if let Err(error) = drag::dispatch(lua, ctx, &input_type, &state_name, &id, &event) {
                let _ = super::source_helpers::engine_warning(lua, ctx, &format!("DragDetector: {error}"));
            }
        }
        let ready = (controller.is_some() || input_type == "Keyboard")
            && event.get("processed").and_then(Json::as_bool) != Some(true)
            && ctx.borrow().focused_textbox.is_none();
        if !synthetic && (controller.is_some() || input_type=="Keyboard") && state_name!="Change" {
            super::engine_methods::activate(lua,ctx,&input_type,&key,&state_name,ready)?;
        }
        if let Some((slot, _)) = controller {
            if ready && state(lua)?.borrow().non_navigation_gamepads & (1 << slot) == 0 {
                if let Some(direction) = stick_direction {
                    gui::navigate_gamepad(lua, ctx, slot, direction, "Begin", &id)?;
                } else if !matches!(key.as_str(), "Thumbstick1" | "Thumbstick2") {
                    gui::navigate_gamepad(lua, ctx, slot, &key, &state_name, &id)?;
                }
            } else if key == "ButtonA" {
                gui::navigate_gamepad(lua, ctx, slot, &key, "Cancel", &id)?;
            }
        } else if input_type == "Keyboard" && ready && matches!(key.as_str(), "BackSlash" | "Up" | "Down" | "Left" | "Right") {
            gui::navigate_gamepad(lua, ctx, u8::MAX, &key, &state_name, &id)?;
        }
        if input_type == "Keyboard" || controller.is_some() || button_key(&input_type).is_some() {
            // Drive the new InputAction API (Pressed/Released/StateChanged).
            let changes = {
                let state=state(lua)?;
                let state=state.borrow();
                let analog=|k:&str| {
                    let i=usize::from(k=="Thumbstick2");
                    let norm=|v:&[f64;2]| v[0]*v[0]+v[1]*v[1];
                    state.gamepads.values().map(|pad|pad.sticks[i])
                        .max_by(|a,b|norm(a).total_cmp(&norm(b))).unwrap_or_default()
                };
                let contact = |k:&str| state.contacts.values()
                    .filter(|c| c.action_key()==k)
                    .max_by(|a,b|a.pressure.total_cmp(&b.pressure).then(a.order.cmp(&b.order)))
                    .map(|c|(c.pressure,c.order));
                super::input_actions::dispatch(ctx,button_key(&input_type).unwrap_or(&key),false,&contact,&analog)
            };
            for (action, value) in changes {
                if let Some(pressed) = value.as_bool() {
                    super::signals::fire(
                        lua,
                        ctx,
                        &action,
                        if pressed { "Pressed" } else { "Released" },
                        MultiValue::new(),
                    )?;
                }
                let state_value = super::values::from_json(lua, &value)?;
                super::signals::fire(
                    lua,
                    ctx,
                    &action,
                    "StateChanged",
                    MultiValue::from_vec(vec![state_value]),
                )?;
            }
        }
        if matches!(input_type.as_str(),"MouseMovement"|"MouseWheel"|"Touch") {
            let state=state(lua)?;
            let dt=state.borrow().pointer_dt.unwrap_or(1./60.);
            if let Some(slot)=touch_slot {
                gestures::update(lua,ctx,&sid,&state,slot,&event)?;
                if super::signals::has_listeners(lua,ctx,&sid,"TouchPan")? {
                    let pan=state.borrow_mut().pan.get_or_insert_with(Default::default)
                        .update(slot,&event,dt);
                    if let Some(sample)=pan {sample.emit(lua,ctx,&sid)?;}
                } else {
                    state.borrow_mut().pan=None;
                }
            }
            let gesture=touch_slot.and_then(|slot|
                state.borrow_mut().pinch.update(slot,&event,dt));
            if let Some(sample)=&gesture {
                sample.emit(lua,ctx,&sid)?;
            }
            super::input_actions::pointer::dispatch(lua,ctx,&event,touch_slot,dt,gesture.map(|g|g.velocity),|key|
                state.borrow().contacts.values().any(|c|c.action_key()==key))?;
        }
        dispatch_context_actions(
            lua,
            ctx,
            &sid,
            &id,
            &input_type,
            &key,
            &state_name,
            event
                .get("processed")
                .and_then(Json::as_bool)
                .unwrap_or(false),
        )?;
    }
    if record {record_input_events(lua, events)?;}
    Ok(())
}

fn cancel_devices(lua:&Lua,ctx:&WorldRef,disabled:impl Fn(&str)->bool,only_pad:Option<u8>,record:bool)->mlua::Result<()> {
    if only_pad.is_none() {
        super::input_screen::forget(lua);
    }
    let data=state(lua)?;
    let mut pending=Vec::new();
    let gui_target;
    {
        let mut s=data.borrow_mut();
        for (identity,c) in &s.contacts {
            if only_pad.is_some_and(|slot| gamepads::slot(&c.input_type) != Some(slot)) {
                continue;
            }
            let device=match c.input_type.as_str() {
                "Touch"=>"TouchEnabled",
                "Keyboard"=>"KeyboardEnabled",
                name if button_key(name).is_some()=>"MouseEnabled",
                _=>"GamepadEnabled",
            };
            if disabled(device) { pending.push(c.cancel(identity)); }
        }
        if disabled("GamepadEnabled") {
            for (slot,pad) in &s.gamepads {
                if only_pad.is_some_and(|target| *slot != target) { continue; }
                for (i,xy) in pad.sticks.iter().enumerate() {
                    if *xy!=[0.;2] {
                        pending.push(json!({"input_type":format!("Gamepad{}",slot+1),
                            "key_code":format!("Thumbstick{}",i+1),"phase":"cancel","position":[0,0,0]}));
                    }
                }
            }
        }
        gui_target=if disabled("MouseEnabled") {
            s.frame_delta=[0.;2];
            s.mouse_motion_pending=false;
            s.gui_pointer_target.clone()
        } else {None};
    }
    if let Some(target)=gui_target {
        pointer_action(lua,ctx,&json!({"kind":"pointer_cancel","id":target}))?;
    }
    while !pending.is_empty() {
        let rest=pending.split_off(pending.len().min(MAX_BATCH));
        dispatch_batch(lua,ctx,&Json::Array(pending),true,record,false)?;
        pending=rest;
    }
    Ok(())
}

/// Read the currently focused local TextBox from the per-session world.
pub fn focused_textbox(ctx: &WorldRef) -> Option<String> {
    ctx.borrow().focused_textbox.clone()
}

// A key held while chat opens must not keep driving or restart the
// vehicle as soon as the text field closes.
pub(super) fn suspend_driving(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    if let Ok(data) = state(lua) {
        let mut s = data.borrow_mut();
        for c in s.contacts.values_mut() {
            c.driving = false;
        }
        for pad in s.gamepads.values_mut() {
            pad.driving = false;
        }
    }
    update_vehicle(lua, ctx)
}

fn text_action(lua: &Lua, ctx: &WorldRef, action: &Json) -> mlua::Result<()> {
    let obj = action
        .as_object()
        .ok_or_else(|| mlua::Error::RuntimeError("Invalid TextBox interaction".into()))?;
    let kind = obj.get("kind").and_then(Json::as_str).unwrap_or("");
    let id = obj
        .get("id")
        .and_then(Json::as_str)
        .ok_or_else(|| mlua::Error::RuntimeError("TextBox target required".into()))?;
    if kind == "text_focus" {
        if obj.len() != 2 || !world::is_a(ctx, id, "TextBox") {
            return Err(mlua::Error::RuntimeError("Invalid TextBox focus".into()));
        }
        if !gui::is_visible(ctx, id)
            || world::get_property(ctx, id, "Interactable")
                .ok()
                .and_then(|v| v.as_bool())
                == Some(false)
        {
            return Ok(());
        }
        let previous = ctx.borrow().focused_textbox.clone();
        if previous.as_deref() == Some(id) {
            return Ok(());
        }
        if let Some(old) = previous {
            release_textbox(lua, ctx, &old, false)?;
        }
        let mut text = world::get_property(ctx, id, "Text")
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        if world::get_property(ctx, id, "ClearTextOnFocus")
            .ok()
            .and_then(|v| v.as_bool())
            == Some(true)
            && world::get_property(ctx, id, "TextEditable")
                .ok()
                .and_then(|v| v.as_bool())
                != Some(false)
        {
            if !text.is_empty() {
                world::set_property(lua, ctx, id, "Text", json!(""))?;
                text.clear();
            }
        }
        {
            let mut w = ctx.borrow_mut();
            w.focused_textbox = Some(id.to_owned());
            w.focused_text = text.clone();
            w.focused_text_revision = w.focused_text_revision.wrapping_add(1);
            w.focused_editor_revision = 0;
            w.focused_cursor = text.len().saturating_add(1).min(i32::MAX as usize) as i32;
            w.focused_anchor = -1;
        }
        suspend_driving(lua, ctx)?;
        super::signals::fire(lua, ctx, id, "Focused", MultiValue::new())?;
        fire_service_text_event(lua, ctx, "TextBoxFocused", id)?;
        return Ok(());
    }
    let revision = obj
        .get("revision")
        .and_then(Json::as_u64)
        .ok_or_else(|| mlua::Error::RuntimeError("Invalid TextBox revision".into()))?;
    let current = {
        let w = ctx.borrow();
        w.focused_textbox.as_deref() == Some(id) && w.focused_text_revision == revision
    };
    if !current {
        return Ok(());
    }
    if !gui::is_visible(ctx, id) {
        release_textbox(lua, ctx, id, false)?;
        return Ok(());
    }
    if kind == "text_blur" {
        if obj.len() != 4 {
            return Err(mlua::Error::RuntimeError(
                "Invalid TextBox submission".into(),
            ));
        }
        let submitted = obj
            .get("submitted")
            .and_then(Json::as_bool)
            .ok_or_else(|| mlua::Error::RuntimeError("Invalid TextBox submission".into()))?;
        release_textbox(lua, ctx, id, submitted)?;
        return Ok(());
    }
    let edit = kind == "text_edit";
    let selection = kind == "text_select" || (edit && obj.contains_key("editorRevision"));
    if !(kind == "text_select" || edit)
        || obj.len()
            != (if selection {
                if edit {
                    7
                } else {
                    6
                }
            } else {
                4
            })
    {
        return Err(mlua::Error::RuntimeError(
            "Invalid TextBox interaction".into(),
        ));
    }
    let (mut cursor, anchor, editor_revision) = if selection {
        let e = obj
            .get("editorRevision")
            .and_then(Json::as_u64)
            .ok_or_else(|| mlua::Error::RuntimeError("Invalid TextBox selection".into()))?;
        if e != ctx.borrow().focused_editor_revision {
            return Ok(());
        }
        let c = obj
            .get("cursor")
            .and_then(Json::as_u64)
            .filter(|v| (1..=4097).contains(v))
            .ok_or_else(|| mlua::Error::RuntimeError("Invalid TextBox selection".into()))?;
        let a = obj
            .get("anchor")
            .and_then(Json::as_i64)
            .filter(|v| *v >= -1 && *v != 0 && *v <= 4097)
            .ok_or_else(|| mlua::Error::RuntimeError("Invalid TextBox selection".into()))?;
        (c as i32, a as i32, e)
    } else {
        (1, -1, ctx.borrow().focused_editor_revision)
    };
    if edit {
        let text = obj
            .get("text")
            .and_then(Json::as_str)
            .filter(|s| s.len() <= 4096)
            .ok_or_else(|| mlua::Error::RuntimeError("Invalid TextBox text".into()))?
            .to_owned();
        if world::get_property(ctx, id, "TextEditable")
            .ok()
            .and_then(|v| v.as_bool())
            == Some(false)
        {
            return Err(mlua::Error::RuntimeError("TextBox is read-only".into()));
        }
        world::set_property(lua, ctx, id, "Text", json!(text))?;
        let mut w = ctx.borrow_mut();
        w.focused_text = text.clone();
        w.focused_editor_revision = w.focused_editor_revision.wrapping_add(1);
        if !selection {
            cursor = text.len().saturating_add(1).min(i32::MAX as usize) as i32;
        }
    }
    let mut w = ctx.borrow_mut();
    w.focused_cursor = cursor;
    w.focused_anchor = anchor;
    let _ = editor_revision;
    Ok(())
}

/// Live input's `text` (features wave A): types `text` at the end of the
/// focused TextBox, as text input does; false when no TextBox has focus.
pub(super) fn type_text(lua: &Lua, ctx: &WorldRef, text: &str) -> mlua::Result<bool> {
    let (id, revision) = {
        let w = ctx.borrow();
        (w.focused_textbox.clone(), w.focused_text_revision)
    };
    let Some(id) = id else { return Ok(false) };
    if world::get_property(ctx, &id, "TextEditable").ok().and_then(|v| v.as_bool()) == Some(false) {
        return Ok(false);
    }
    let mut value = world::get_property(ctx, &id, "Text").ok()
        .and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
    for c in text.chars() {
        if value.len() + c.len_utf8() > 4096 {
            break;
        }
        value.push(c);
    }
    text_action(lua, ctx, &json!({"kind": "text_edit", "id": id, "text": value, "revision": revision}))?;
    Ok(true)
}

/// UserInputService.MouseBehavior's value (0 Default, 1 LockCenter, 2
/// LockCurrentPosition), for live input's camera turns.
pub(super) fn mouse_behavior(lua: &Lua) -> i64 {
    state(lua).ok().and_then(|s| {
        s.borrow().properties.get("MouseBehavior").and_then(|v| v["$enum"]["value"].as_i64())
    }).unwrap_or(0)
}

/// UserInputService:GetMouseLocation() (window coordinates), for live input.
pub(super) fn mouse_location(lua: &Lua) -> [f64; 2] {
    state(lua).map(|s| {
        let m = s.borrow().mouse;
        [m[0] as f64, m[1] as f64]
    }).unwrap_or([0.; 2])
}

/// A mouse press in a TextBox at a screen point focuses it (input_screen.rs).
pub(super) fn focus_textbox(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    text_action(lua, ctx, &json!({"kind": "text_focus", "id": id}))
}

/// A mouse press anywhere else lets go of the focused TextBox (input_screen.rs).
pub(super) fn blur_textbox(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    match focused_textbox(ctx) {
        Some(id) => release_textbox(lua, ctx, &id, false),
        None => Ok(()),
    }
}

fn release_textbox(lua: &Lua, ctx: &WorldRef, id: &str, submitted: bool) -> mlua::Result<()> {
    let should_release = {
        let w = ctx.borrow();
        w.focused_textbox.as_deref() == Some(id)
    };
    if !should_release {
        return Ok(());
    }
    {
        let mut w = ctx.borrow_mut();
        w.focused_textbox = None;
        w.focused_text_revision = w.focused_text_revision.wrapping_add(1);
        w.focused_cursor = -1;
        w.focused_anchor = -1;
    }
    let mut args = MultiValue::new();
    args.push_back(Value::Boolean(submitted));
    if submitted {
        let input = gui_input(lua, ctx, "Keyboard", "Return", "Begin", [0.,0.], false)?;
        args.push_back(world::instance(lua, ctx, &input)?);
    } else {
        args.push_back(Value::Nil);
    }
    super::signals::fire(lua, ctx, id, "FocusLost", args)?;
    fire_service_text_event(lua, ctx, "TextBoxFocusReleased", id)
}

fn fire_service_text_event(lua: &Lua, ctx: &WorldRef, key: &str, id: &str) -> mlua::Result<()> {
    let sid = ctx.borrow().services.get("UserInputService").cloned();
    if let Some(sid) = sid {
        let mut args = MultiValue::new();
        args.push_back(world::instance(lua, ctx, id)?);
        super::signals::fire(lua, ctx, &sid, key, args)?;
    }
    Ok(())
}

// A captured press owns one object through release. Standalone actions
// must never rewrite a queued callback's input or the current capture.
fn gui_input(lua: &Lua, ctx: &WorldRef, kind: &str, key: &str, phase: &str,
    [x,y]: [f64;2], capture: bool) -> mlua::Result<String> {
    let data = state(lua)?;
    let mut s = data.borrow_mut();
    s.sweep_released(lua,ctx)?;
    s.next_id = s.next_id.saturating_add(1);
    let id = format!("__input_{}",s.next_id);
    write_input_object(lua,ctx,&id,enum_json_lua(lua,"UserInputType",kind)?,
        enum_json_lua(lua,"KeyCode",key)?,phase,&json!({"position":[x,y,0]}))?;
    if capture { s.gui_pointer_input=Some(id.clone()); }
    else { s.released.push(id.clone()); }
    Ok(id)
}

fn event_input_id(event: &Json) -> Option<&str> {
    event
        .get("input_id")
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 64)
}
fn check_vector(value: &Json, n: usize, name: &str) -> mlua::Result<()> {
    let values = value
        .as_array()
        .filter(|a| a.len() == n)
        .ok_or_else(|| mlua::Error::RuntimeError(format!("{name} requires {n} components")))?;
    if values.iter().any(|v| {
        v.as_f64()
            .is_none_or(|x| !x.is_finite() || x.abs() > f32::MAX as f64)
    }) {
        return Err(mlua::Error::RuntimeError(format!(
            "{name} values must be finite"
        )));
    }
    Ok(())
}

fn finish_button_click(lua: &Lua, ctx: &WorldRef, id: &str, input: &str) -> mlua::Result<()> {
    super::signals::fire(lua, ctx, id, "MouseButton1Click", MultiValue::new())?;
    // Active controls Activated, not the low-level press/release signals.
    if gui::button_active(ctx, id) {
        super::signals::fire(
            lua,
            ctx,
            id,
            "Activated",
            MultiValue::from_vec(vec![world::instance(lua, ctx, input)?, Value::Integer(1)]),
        )?;
    }
    Ok(())
}

fn pointer_action(lua: &Lua, ctx: &WorldRef, payload: &Json) -> mlua::Result<()> {
    let kind = payload.get("kind").and_then(Json::as_str).unwrap_or("");
    let id = payload
        .get("id")
        .and_then(Json::as_str)
        .ok_or_else(|| mlua::Error::RuntimeError("GUI target required".into()))?;
    let cancel = kind == "pointer_cancel";
    let release = cancel || kind == "pointer_up";
    if payload.as_object().is_none_or(|o| o.len() != 2)
        || (!release && !world::is_a(ctx, id, "GuiObject"))
    {
        return Err(mlua::Error::RuntimeError(
            "invalid local GUI pointer action".into(),
        ));
    }
    if kind == "click" {
        if !world::is_a(ctx, id, "GuiButton") || !gui::is_visible(ctx, id) {
            return Err(mlua::Error::RuntimeError(
                "GUI target is not an interactable button".into(),
            ));
        }
        if !gui::interactable(ctx, id) {
            return Err(mlua::Error::RuntimeError("GUI target is disabled".into()));
        }
        let bounds = gui::layout_bounds(ctx, id).map_err(mlua::Error::RuntimeError)?;
        let (x, y) = (bounds[0] + bounds[2] * 0.5, bounds[1] + bounds[3] * 0.5);
        let input = gui_input(lua,ctx,"MouseButton1","None","End",[x,y],false)?;
        super::signals::fire(
            lua,
            ctx,
            id,
            "MouseButton1Down",
            MultiValue::from_vec(vec![Value::Number(x), Value::Number(y)]),
        )?;
        super::signals::fire(
            lua,
            ctx,
            id,
            "MouseButton1Up",
            MultiValue::from_vec(vec![Value::Number(x), Value::Number(y)]),
        )?;
        finish_button_click(lua, ctx, id, &input)?;
        let service = ctx
            .borrow()
            .services
            .get("UserInputService")
            .cloned()
            .unwrap_or_default();
        dispatch_context_actions(
            lua,
            ctx,
            &service,
            &input,
            "MouseButton1",
            "None",
            "End",
            false,
        )?;
        return Ok(());
    }
    let down = kind == "pointer_down";
    if !down && !release {
        return Err(mlua::Error::RuntimeError(
            "unsupported GUI pointer action".into(),
        ));
    }
    let current = {
        let state = state(lua)?;
        let state = state.borrow();
        state.gui_pointer_target.clone()
    };
    if down {
        if !gui::is_visible(ctx, id) || current.is_some() || !gui::interactable(ctx, id) {
            return Err(mlua::Error::RuntimeError(
                "GUI target is unavailable for pointer input".into(),
            ));
        }
    } else if current.as_deref() != Some(id) {
        return Err(mlua::Error::RuntimeError(
            "GUI pointer must begin on this target".into(),
        ));
    }
    let (x, y, input) = if down {
        let bounds = gui::layout_bounds(ctx, id).map_err(mlua::Error::RuntimeError)?;
        let pos = [bounds[0] + bounds[2] * 0.5, bounds[1] + bounds[3] * 0.5];
        let input = gui_input(lua,ctx,"MouseButton1","None","Begin",pos,true)?;
        let state = state(lua)?;
        let mut state = state.borrow_mut();
        state.gui_pointer_target = Some(id.to_owned());
        state.gui_pointer_position = pos;
        (pos[0], pos[1], input)
    } else {
        let state = state(lua)?;
        let mut state = state.borrow_mut();
        // A validated release consumes the capture even if the control was
        // removed between frames, or a release callback fails.
        state.gui_pointer_target = None;
        let input = state.gui_pointer_input.take()
            .ok_or_else(|| mlua::Error::runtime("GUI pointer input unavailable"))?;
        state.released.push(input.clone());
        let phase = if cancel { "Cancel" } else { "End" };
        let [x,y]=state.gui_pointer_position;
        drop(state);
        let value=enum_json_lua(lua,"UserInputState",phase)?;
        if world::get_property(ctx,&input,"UserInputState")? != value {
            world::set_engine_property(ctx,&input,"UserInputState",value,None)?;
            world::emit_property_changed_direct(lua,ctx,&input,"UserInputState")?;
        }
        if !world::is_a(ctx, id, "GuiObject") {
            return Ok(());
        }
        (x,y,input)
    };
    gui::interaction::press(lua, ctx, id, down)?;
    if down {
        if world::is_a(ctx, id, "TextBox") {
            text_action(lua, ctx, &json!({"kind":"text_focus","id":id}))?;
        } else if let Some(focused) = focused_textbox(ctx) {
            release_textbox(lua, ctx, &focused, false)?;
        }
    }
    let phase = if down {
        "Begin"
    } else if cancel {
        "Cancel"
    } else {
        "End"
    };
    super::signals::fire(
        lua,
        ctx,
        id,
        if down { "InputBegan" } else { "InputEnded" },
        MultiValue::from_vec(vec![world::instance(lua, ctx, &input)?]),
    )?;
    if world::is_a(ctx, id, "GuiButton") {
        super::signals::fire(
            lua,
            ctx,
            id,
            if down {
                "MouseButton1Down"
            } else {
                "MouseButton1Up"
            },
            MultiValue::from_vec(vec![Value::Number(x), Value::Number(y)]),
        )?;
        if !down && !cancel && gui::is_visible(ctx, id) && gui::interactable(ctx, id) {
            finish_button_click(lua, ctx, id, &input)?;
        }
    }
    let service = ctx
        .borrow()
        .services
        .get("UserInputService")
        .cloned()
        .unwrap_or_default();
    dispatch_context_actions(
        lua,
        ctx,
        &service,
        &input,
        "MouseButton1",
        "None",
        phase,
        false,
    )?;
    Ok(())
}


fn scroll_action(lua: &Lua, ctx: &WorldRef, payload: &Json) -> mlua::Result<()> {
    let kind = payload.get("kind").and_then(Json::as_str).unwrap_or("");
    let id = payload
        .get("id")
        .and_then(Json::as_str)
        .ok_or_else(|| mlua::Error::RuntimeError("GUI target required".into()))?;
    let wheel = kind == "wheel";
    if !wheel && !matches!(kind, "scroll" | "scroll_release") {
        return Err(mlua::Error::RuntimeError(
            "unsupported scroll action".into(),
        ));
    }
    // A wheel at a screen point (live input, the executor's and
    // VirtualInputManager's wheel) also names the window point
    // (`mouse_location`): GetMouseLocation and the GuiObject wheel signals
    // report that one, as on a real client, while `position` stays the
    // GuiObject space.
    let window = payload.get("mouse_location").filter(|_| wheel);
    if payload
        .as_object()
        .is_none_or(|o| o.len() != if wheel { 5 + usize::from(window.is_some()) } else { 3 })
    {
        return Err(mlua::Error::RuntimeError(
            "invalid scroll interaction".into(),
        ));
    }
    let window = match window {
        Some(point) => {
            let p = point.as_array().filter(|a| a.len() == 2).ok_or_else(|| {
                mlua::Error::RuntimeError("wheel requires a window position".into())
            })?;
            Some([
                bounded_number(&p[0], 32768.0, "wheel position")?,
                bounded_number(&p[1], 32768.0, "wheel position")?,
            ])
        }
        None => None,
    };
    if !gui::is_visible(ctx, id) || !world::is_a(ctx, id, "GuiObject") {
        return Err(mlua::Error::RuntimeError(
            "GUI target is no longer visible".into(),
        ));
    }
    if kind == "scroll_release" {
        let v = payload
            .get("velocity")
            .and_then(Json::as_array)
            .filter(|a| a.len() == 2)
            .ok_or_else(|| {
                mlua::Error::RuntimeError("scroll release requires two velocities".into())
            })?;
        return gui::momentum::release(
            ctx,
            id,
            [
                bounded_number(&v[0], 8192., "scroll velocity")?,
                bounded_number(&v[1], 8192., "scroll velocity")?,
            ],
        );
    }
    let delta = payload
        .get("delta")
        .and_then(Json::as_array)
        .filter(|a| a.len() == 2)
        .ok_or_else(|| mlua::Error::RuntimeError("scroll requires two pixel deltas".into()))?;
    let mut dx = bounded_number(&delta[0], 4096.0, "scroll delta")?;
    let mut dy = bounded_number(&delta[1], 4096.0, "scroll delta")?;
    let (x, y, steps) = if wheel {
        let p = payload
            .get("position")
            .and_then(Json::as_array)
            .filter(|a| a.len() == 2)
            .ok_or_else(|| mlua::Error::RuntimeError("wheel requires a screen position".into()))?;
        let steps = payload
            .get("steps")
            .and_then(Json::as_i64)
            .filter(|v| (-128..=128).contains(v))
            .ok_or_else(|| {
                mlua::Error::RuntimeError("wheel steps must be an integer within bounds".into())
            })?;
        (
            bounded_number(&p[0], 32768.0, "wheel position")?,
            bounded_number(&p[1], 32768.0, "wheel position")?,
            steps as i32,
        )
    } else {
        (0., 0., 0)
    };
    let mut current = Some(id.to_owned());
    let mut consumed = false;
    for _ in 0..128 {
        let Some(target) = current.clone() else { break };
        if world::is_a(ctx, &target, "ScrollingFrame") {
            ctx.borrow_mut().scrolling.remove(&target);
            // Touch-down stops coasting in the entire chain. Once movement
            // has been consumed there's no reason to measure the outer layouts.
            if dx.abs() >= 1e-8 || dy.abs() >= 1e-8 {
                let used =
                    gui::scroll_by(ctx, &target, [dx, dy]).map_err(mlua::Error::RuntimeError)?;
                if used != [0., 0.] {
                    world::emit_property_changed_direct(lua, ctx, &target, "CanvasPosition")?;
                    consumed = true;
                }
                dx = (dx - used[0]).clamp(-4096., 4096.);
                dy = (dy - used[1]).clamp(-4096., 4096.);
            }
            if wheel && dx.abs() < 1e-8 && dy.abs() < 1e-8 {
                break;
            }
        }
        current = ctx
            .borrow()
            .nodes
            .get(&target)
            .and_then(|n| n.parent.clone());
        if current
            .as_deref()
            .is_some_and(|p| world::is_a(ctx, p, "ScreenGui"))
        {
            break;
        }
    }
    if consumed {
        world::refresh_derived_properties(lua)?;
    }
    if !wheel {
        return Ok(());
    }
    let input_delta = [
        dx,
        if steps != 0 { -40.0 * steps as f64 } else { dy },
        steps as f64,
    ];
    let [wx, wy] = window.unwrap_or([x, y]);
    let event = json!({"phase":"change","input_type":"MouseWheel","position":[x,y,steps],"delta":input_delta,"mouse_location":[wx,wy],"processed":consumed});
    with_synthetic_capabilities(lua, || action(lua, ctx, &json!({"events":[event]})))?;
    let input = {
        let state = state(lua)?;
        let state = state.borrow();
        state.continuous.get("MouseWheel").cloned()
    };
    if let Some(input) = input {
        let object = world::instance(lua, ctx, &input)?;
        let mut current = Some(id.to_owned());
        for _ in 0..128 {
            let Some(target) = current.clone() else { break };
            if world::is_a(ctx, &target, "GuiObject") && gui::is_visible(ctx, &target) {
                super::signals::fire(
                    lua,
                    ctx,
                    &target,
                    "InputChanged",
                    MultiValue::from_vec(vec![object.clone()]),
                )?;
                if steps != 0 {
                    super::signals::fire(
                        lua,
                        ctx,
                        &target,
                        if steps > 0 {
                            "MouseWheelForward"
                        } else {
                            "MouseWheelBackward"
                        },
                        MultiValue::from_vec(vec![Value::Number(wx), Value::Number(wy)]),
                    )?;
                }
            }
            current = ctx
                .borrow()
                .nodes
                .get(&target)
                .and_then(|n| n.parent.clone());
        }
    }
    Ok(())
}

fn bounded_number(value: &Json, bound: f64, name: &str) -> mlua::Result<f64> {
    let n = value
        .as_f64()
        .filter(|n| n.is_finite() && n.abs() <= bound)
        .ok_or_else(|| {
            mlua::Error::RuntimeError(format!("{name} must be finite and within bounds"))
        })?;
    Ok(n)
}
fn with_synthetic_capabilities<T>(
    lua: &Lua,
    run: impl FnOnce() -> mlua::Result<T>,
) -> mlua::Result<T> {
    let reference = state(lua)?;
    let (caps, preferred) = {
        let mut s = reference.borrow_mut();
        let caps = s.capabilities.clone();
        let preferred = s.preferred.clone();
        for key in ["KeyboardEnabled", "MouseEnabled", "TouchEnabled"] {
            s.capabilities.insert(key.into(), true);
        }
        (caps, preferred)
    };
    let result = run();
    let mut s = reference.borrow_mut();
    s.capabilities = caps;
    s.preferred = preferred;
    drop(s);
    result
}

fn context_action_method(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    method: &str,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "ContextActionService") {
        return Err(mlua::Error::RuntimeError(
            "live ContextActionService receiver required".into(),
        ));
    }
    let args: Vec<Value> = args.into_iter().collect();
    // UnbindAllActions and GetAllBoundActionInfo take no name argument.
    let named = !matches!(method, "UnbindAllActions" | "GetAllBoundActionInfo");
    let name = if named {
        match args.first() {
            Some(Value::String(s)) => s.to_str()?.to_string(),
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "context action name must be a string".into(),
                ))
            }
        }
    } else {
        String::new()
    };
    if name.len() > 256 {
        return Err(mlua::Error::RuntimeError(
            "context action name exceeds 256 bytes".into(),
        ));
    }
    let mut result = MultiValue::new();
    match method {
        "UnbindAction" => {
            let state = state(lua)?;
            state.borrow_mut().context_actions.remove(&name);
        }
        "UnbindAllActions" => {
            let state = state(lua)?;
            state.borrow_mut().context_actions.clear();
        }
        "GetBoundActionInfo" => {
            let state = state(lua)?;
            let state = state.borrow();
            let table = lua.create_table()?;
            if let Some(binding) = state.context_actions.get(&name) {
                table.set("priorityLevel", binding.priority)?;
                let inputs = lua.create_table()?;
                for (i, (kind, item)) in binding.inputs.iter().enumerate() {
                    inputs.set(i + 1, super::enums::enum_item(lua, kind, item)?)?;
                }
                table.set("inputTypes", inputs)?;
                table.set("createTouchButton", false)?;
            }
            result.push_back(Value::Table(table));
        }
        "GetAllBoundActionInfo" => {
            let state = state(lua)?;
            let state = state.borrow();
            let table = lua.create_table()?;
            for (name, binding) in &state.context_actions {
                let info = lua.create_table()?;
                info.set("priorityLevel", binding.priority)?;
                let inputs = lua.create_table()?;
                for (i, (kind, item)) in binding.inputs.iter().enumerate() {
                    inputs.set(i + 1, super::enums::enum_item(lua, kind, item)?)?;
                }
                info.set("inputTypes", inputs)?;
                info.set("createTouchButton", false)?;
                table.set(name.as_str(), info)?;
            }
            result.push_back(Value::Table(table));
        }
        "BindAction" | "BindActionAtPriority" | "BindActionToInputTypes" => {
            if args.len() < 3 {
                return Err(mlua::Error::RuntimeError(
                    "BindAction expects a name, callback and touch flag".into(),
                ));
            }
            let callback = match args.get(1) {
                Some(Value::Function(f)) => f.clone(),
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "context action callback must be a function".into(),
                    ))
                }
            };
            let touch = match args.get(2) {
                Some(Value::Boolean(v)) => *v,
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "createTouchButton must be boolean".into(),
                    ))
                }
            };
            let (priority, first) = if method == "BindActionAtPriority" {
                let p = args
                    .get(3)
                    .and_then(|v| match v {
                        Value::Integer(n) => Some(*n),
                        Value::Number(n) if n.is_finite() && n.fract() == 0. => Some(*n as i64),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        mlua::Error::RuntimeError("priorityLevel must be a signed integer".into())
                    })?;
                if p < i32::MIN as i64 || p > i32::MAX as i64 {
                    return Err(mlua::Error::RuntimeError(
                        "priorityLevel must fit signed 32-bit integer".into(),
                    ));
                }
                (p as i32, 4)
            } else {
                (2000, 3)
            };
            if args.len().saturating_sub(first) > 64 {
                return Err(mlua::Error::RuntimeError(
                    "context action accepts at most 64 input types".into(),
                ));
            }
            let mut inputs = Vec::new();
            for value in &args[first..] {
                let encoded = super::values::to_json(lua, value)?;
                if let Some(e) = encoded.get("$enum") {
                    let kind = e.get("type").and_then(Json::as_str).unwrap_or("");
                    let item = e.get("name").and_then(Json::as_str).unwrap_or("");
                    if !matches!(kind, "KeyCode" | "UserInputType" | "PlayerActions") {
                        return Err(mlua::Error::RuntimeError(
                            "context hotkey has incorrect enum type".into(),
                        ));
                    }
                    inputs.push((kind.to_owned(), item.to_owned()));
                } else if let Value::String(s) = value {
                    let text = s.to_str()?;
                    if text.len() > 256 {
                        return Err(mlua::Error::RuntimeError(
                            "context hotkey string is too long".into(),
                        ));
                    }
                    inputs.push(("string".into(), text.to_string()));
                } else {
                    return Err(mlua::Error::RuntimeError(
                        "context hotkey must be an input enum item or string".into(),
                    ));
                }
            }
            let state = state(lua)?;
            let mut state = state.borrow_mut();
            if !state.context_actions.contains_key(&name) && state.context_actions.len() >= 256 {
                return Err(mlua::Error::RuntimeError(
                    "context action binding limit exceeded".into(),
                ));
            }
            let sequence = state.next_context_sequence;
            state.next_context_sequence = sequence.wrapping_add(1);
            state.context_actions.insert(
                name,
                ContextBinding {
                    callback,
                    priority,
                    inputs,
                    sequence,
                },
            );
            let _ = touch;
        }
        "SetDescription" | "SetTitle" | "SetImage" | "SetPosition" | "GetButton" => {
            if method == "GetButton" {
                result.push_back(Value::Nil);
            }
        }
        _ => {
            return Err(mlua::Error::RuntimeError(
                "unsupported ContextActionService method".into(),
            ))
        }
    }
    Ok(result)
}

fn cas_bind(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "BindAction")
}
fn cas_bind_priority(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "BindActionAtPriority")
}
fn cas_bind_types(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "BindActionToInputTypes")
}
fn cas_unbind(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "UnbindAction")
}
fn cas_unbind_all(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "UnbindAllActions")
}
fn cas_info(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "GetBoundActionInfo")
}
fn cas_all_info(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "GetAllBoundActionInfo")
}
fn cas_button(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "GetButton")
}
fn cas_description(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "SetDescription")
}
fn cas_title(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "SetTitle")
}
fn cas_image(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "SetImage")
}
fn cas_position(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    context_action_method(lua, c, i, a, "SetPosition")
}

fn recording_document(lua: &Lua) -> mlua::Result<Json> {
    let state = state(lua)?;
    let state = state.borrow();
    let duration = state
        .recording_started
        .map(|start| start.elapsed().as_secs_f64())
        .unwrap_or(state.recording_duration);
    Ok(
        json!({"format":"rove.virtual-input","version":1,"duration":duration,"additionalLuaState":state.additional_lua_state,
        "initialMousePosition":state.recording_initial_mouse,"initialMouseInset":state.recording_initial_inset,
        "events":state.recording_events}),
    )
}
fn record_input_events(lua: &Lua, events: &[Json]) -> mlua::Result<()> {
    let state = state(lua)?;
    let mut state = state.borrow_mut();
    let Some(started) = state.recording_started else {
        return Ok(());
    };
    if state.recording_events.len().saturating_add(events.len()) > 10_000 {
        state.recording_last_error = "virtual input recording event limit exceeded".into();
        state.recording_duration = started.elapsed().as_secs_f64();
        state.recording_started = None;
        return Ok(());
    }
    for event in events {
        let entry =
            json!({"time":started.elapsed().as_secs_f64(),"method":"__host","args":[[event]]});
        let size = entry.to_string().len();
        if size > 2 * 1024 * 1024usize - state.recording_bytes {
            state.recording_last_error = "virtual input recording byte limit exceeded".into();
            state.recording_duration = started.elapsed().as_secs_f64();
            state.recording_started = None;
            return Ok(());
        }
        state.recording_bytes += size;
        state.recording_events.push(entry);
    }
    Ok(())
}

const MAX_TAPE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TAPE_EVENTS: usize = 10_000;
const MAX_PLAYBACK_PER_STEP: usize = 128;
const VIM_METHODS: [&str; 7] = [
    "SendKeyEvent",
    "SendMouseButtonEvent",
    "SendMouseMoveEvent",
    "SendMouseMoveDeltaEvent",
    "SendMouseWheelEvent",
    "SendTouchEvent",
    "SendTextInputCharacterEvent",
];

fn decode_tape_value(lua: &Lua, ctx: &WorldRef, value: &Json) -> mlua::Result<Value> {
    if let Some(reference) = value.get("$ref").and_then(Json::as_str) {
        return world::instance(lua, ctx, reference);
    }
    if let Some(tag) = value.get("$enum") {
        let kind = tag
            .get("type")
            .and_then(Json::as_str)
            .ok_or_else(|| mlua::Error::RuntimeError("recording enum has no type".into()))?;
        let name = tag
            .get("name")
            .and_then(Json::as_str)
            .ok_or_else(|| mlua::Error::RuntimeError("recording enum has no name".into()))?;
        return Ok(Value::UserData(super::enums::enum_item(lua, kind, name)?));
    }
    super::values::from_json(lua, value)
}

fn validate_tape(
    lua: &Lua,
    ctx: &WorldRef,
    content: &str,
) -> mlua::Result<(Vec<Json>, f64, String, [f32; 2], [f32; 2])> {
    if content.len() > MAX_TAPE_BYTES {
        return Err(mlua::Error::RuntimeError("recording exceeds 2 MiB".into()));
    }
    let doc: Json = serde_json::from_str(content)
        .map_err(|e| mlua::Error::RuntimeError(format!("invalid recording JSON: {e}")))?;
    if doc.get("format").and_then(Json::as_str) != Some("rove.virtual-input")
        || doc.get("version").and_then(Json::as_u64) != Some(1)
    {
        return Err(mlua::Error::RuntimeError(
            "expected a rove.virtual-input version 1 recording".into(),
        ));
    }
    let duration = doc
        .get("duration")
        .and_then(Json::as_f64)
        .filter(|n| n.is_finite() && (0.0..=3600.0).contains(n))
        .ok_or_else(|| mlua::Error::RuntimeError("recording duration is invalid".into()))?;
    let additional = doc
        .get("additionalLuaState")
        .and_then(Json::as_str)
        .filter(|s| s.len() <= 65536)
        .ok_or_else(|| mlua::Error::RuntimeError("recording additionalLuaState is invalid".into()))?
        .to_owned();
    let mut initial_mouse = [0.0f32; 2];
    let mut initial_inset = [0.0f32; 2];
    if let Some(inset) = doc.get("initialMouseInset") {
        check_vector(inset, 2, "initialMouseInset")?;
        initial_inset = [0, 1].map(|i| inset[i].as_f64().unwrap() as f32);
    }
    if let Some(mouse) = doc.get("initialMousePosition") {
        let items = mouse.as_array().filter(|a| a.len() == 2).ok_or_else(|| {
            mlua::Error::RuntimeError("recording initial mouse position is invalid".into())
        })?;
        if items.iter().any(|v| {
            v.as_f64()
                .is_none_or(|n| !n.is_finite() || n.abs() > 32768.0)
        }) {
            return Err(mlua::Error::RuntimeError(
                "recording initial mouse position is invalid".into(),
            ));
        }
        initial_mouse = [
            items[0].as_f64().unwrap() as f32,
            items[1].as_f64().unwrap() as f32,
        ];
    }
    let events = doc
        .get("events")
        .and_then(Json::as_array)
        .filter(|events| events.len() <= MAX_TAPE_EVENTS)
        .ok_or_else(|| {
            mlua::Error::RuntimeError("recording events are invalid or exceed the limit".into())
        })?;
    let mut last_time = 0.0;
    let mut validated = Vec::with_capacity(events.len());
    for event in events {
        let time = event
            .get("time")
            .and_then(Json::as_f64)
            .filter(|t| t.is_finite() && *t >= last_time && *t <= duration)
            .ok_or_else(|| {
                mlua::Error::RuntimeError(
                    "recording timestamps must be ordered within duration".into(),
                )
            })?;
        last_time = time;
        let method = event
            .get("method")
            .and_then(Json::as_str)
            .ok_or_else(|| mlua::Error::RuntimeError("recording event method is missing".into()))?;
        let args = event
            .get("args")
            .and_then(Json::as_array)
            .ok_or_else(|| mlua::Error::RuntimeError("recording event args are invalid".into()))?;
        if method == "__host" {
            // Older recordings wrote a single event instead of a batch.
            if args.len() == 1 && args[0].is_object() {
                validate_recorded_input(lua, &args[0])?;
                let mut normalized = event.clone();
                normalized["args"][0] = json!([args[0]]);
                validated.push(normalized);
                continue;
            }
            if args.len() != 1
                || !args[0].is_array()
                || args[0].as_array().unwrap().len() > MAX_BATCH
            {
                return Err(mlua::Error::RuntimeError(
                    "recorded host input batch is invalid".into(),
                ));
            }
            // Validate each action without dispatching it.
            for input in args[0].as_array().unwrap() {
                validate_recorded_input(lua, input)?;
            }
        } else if method == "__gui" {
            if args.len() != 1 || !args[0].is_object() {
                return Err(mlua::Error::RuntimeError(
                    "recorded GUI action is invalid".into(),
                ));
            }
        } else if let Some(index) = VIM_METHODS.iter().position(|m| *m == method) {
            let valid_count = match index {
                0 => (3..=4).contains(&args.len()),
                1 => (4..=6).contains(&args.len()),
                2 | 3 => (2..=3).contains(&args.len()),
                4 => (3..=4).contains(&args.len()),
                5 => args.len() == 4,
                _ => (1..=2).contains(&args.len()),
            };
            if !valid_count {
                return Err(mlua::Error::RuntimeError(format!(
                    "recorded {method} has invalid argument count"
                )));
            }
            validate_vim_tape_args(method, args)?;
            // Resolve tagged values up front so bad enums and stale references
            // fail before any event from the tape is played.
            for value in args {
                let _ = decode_tape_value(lua, ctx, value)?;
            }
        } else {
            return Err(mlua::Error::RuntimeError(format!(
                "unsupported recording method: {method}"
            )));
        }
        validated.push(event.clone());
    }
    Ok((validated, duration, additional, initial_mouse, initial_inset))
}

fn validate_vim_tape_args(method: &str, args: &[Json]) -> mlua::Result<()> {
    let number = |index: usize| -> mlua::Result<f64> {
        args.get(index)
            .and_then(Json::as_f64)
            .filter(|n| n.is_finite() && n.abs() <= 32768.0)
            .ok_or_else(|| {
                mlua::Error::RuntimeError("recorded numeric input argument is invalid".into())
            })
    };
    let boolean = |index: usize| -> mlua::Result<bool> {
        args.get(index).and_then(Json::as_bool).ok_or_else(|| {
            mlua::Error::RuntimeError("recorded boolean input argument is invalid".into())
        })
    };
    let layer = |index: usize| -> mlua::Result<()> {
        if let Some(value) = args.get(index) {
            if !value.is_null() && value.get("$ref").and_then(Json::as_str).is_none() {
                return Err(mlua::Error::RuntimeError(
                    "recorded input layer must be an instance reference".into(),
                ));
            }
        }
        Ok(())
    };
    match method {
        "SendKeyEvent" => {
            boolean(0)?;
            boolean(2)?;
            if args
                .get(1)
                .and_then(|v| v.get("$enum"))
                .and_then(|e| e.get("type"))
                .and_then(Json::as_str)
                != Some("KeyCode")
            {
                return Err(mlua::Error::RuntimeError(
                    "recorded keyboard event requires a KeyCode".into(),
                ));
            }
            layer(3)?;
        }
        "SendMouseButtonEvent" => {
            number(0)?;
            number(1)?;
            if args[2].as_i64().is_none_or(|n| !(0..=2).contains(&n)) {
                return Err(mlua::Error::RuntimeError(
                    "recorded mouse button is invalid".into(),
                ));
            }
            boolean(3)?;
            layer(4)?;
            if args.len() > 5
                && !args[5].is_null()
                && args[5]
                    .as_i64()
                    .is_none_or(|n| !(0..=i32::MAX as i64).contains(&n))
            {
                return Err(mlua::Error::RuntimeError(
                    "recorded mouse repeat count is invalid".into(),
                ));
            }
        }
        "SendMouseMoveEvent" | "SendMouseMoveDeltaEvent" => {
            number(0)?;
            number(1)?;
            layer(2)?;
        }
        "SendMouseWheelEvent" => {
            number(0)?;
            number(1)?;
            boolean(2)?;
            layer(3)?;
        }
        "SendTouchEvent" => {
            if args[0]
                .as_i64()
                .is_none_or(|n| n.unsigned_abs() > 9_007_199_254_740_991)
                || args[1].as_i64().is_none_or(|n| !(0..=3).contains(&n))
            {
                return Err(mlua::Error::RuntimeError(
                    "recorded touch event ID or state is invalid".into(),
                ));
            }
            number(2)?;
            number(3)?;
        }
        "SendTextInputCharacterEvent" => {
            if args[0]
                .as_str()
                .is_none_or(|s| s.len() > 65536 || s.contains('\0'))
            {
                return Err(mlua::Error::RuntimeError(
                    "recorded text input is invalid".into(),
                ));
            }
            layer(1)?;
        }
        _ => {
            return Err(mlua::Error::RuntimeError(
                "unsupported recording method".into(),
            ))
        }
    }
    Ok(())
}

fn validate_recorded_input(lua: &Lua, event: &Json) -> mlua::Result<()> {
    let phase = event.get("phase").and_then(Json::as_str);
    let input_type = event.get("input_type").and_then(Json::as_str);
    if input_type.and_then(gamepads::slot).is_some() {
        if (matches!(phase, Some("connect" | "disconnect"))
            && event.as_object().is_some_and(|o| o.len() == 2))
            || crate::input_bridge::standard_pad(event).is_some()
        {
            return Ok(());
        }
        if matches!(phase, Some("begin" | "change" | "end" | "cancel")) {
            gamepads::code(lua, event["key_code"].as_str().unwrap_or_default())?;
            for key in ["position", "delta"] {
                if let Some(v) = event.get(key) { check_vector(v, 3, key)?; }
            }
            return Ok(());
        }
    }
    let valid = matches!(phase, Some("begin" | "change" | "end" | "cancel"))
        && matches!(
            input_type,
            Some(
                "Keyboard"
                    | "MouseButton1"
                    | "MouseButton2"
                    | "MouseButton3"
                    | "MouseWheel"
                    | "MouseMovement"
                    | "Touch"
                    | "Focus"
            )
        );
    if !valid {
        return Err(mlua::Error::RuntimeError(
            "recorded host input event is invalid".into(),
        ));
    }
    Ok(())
}

fn start_playback(lua: &Lua, ctx: &WorldRef, content: &str) -> mlua::Result<()> {
    let (events, duration, additional, initial_mouse, initial_inset) = validate_tape(lua, ctx, content)?;
    let state = state(lua)?;
    let mut state = state.borrow_mut();
    if state.recording_started.is_some() || state.playback_started_at.is_some() {
        return Err(mlua::Error::RuntimeError(
            "stop the current recording or playback first".into(),
        ));
    }
    state.playback_events = events;
    state.playback_duration = duration;
    state.playback_cursor = 0;
    state.playback_additional_state = additional;
    state.mouse = initial_mouse;
    state.mouse_inset = initial_inset;
    state.playback_last_error.clear();
    state.playback_owned_gui_pointer = None;
    state.playback_started_at = Some(Instant::now());
    Ok(())
}

/// Advance playback against the caller's monotonic frame time. At most 128
/// due events are dispatched in one tick so a malformed/large recording cannot
/// monopolize a frame.
pub fn step(lua: &Lua, ctx: &WorldRef, now: Instant, _vm_started: Instant) -> mlua::Result<()> {
    gestures::tick(lua,ctx,now)?;
    {
        let state=state(lua)?;
        let mut s=state.borrow_mut();
        // Keep host motion visible throughout the upcoming render callbacks,
        // but never repeat it on an idle frame.
        if !std::mem::take(&mut s.mouse_motion_pending) {
            s.frame_delta=[0.;2];
        }
        if let Some(previous)=s.pointer_clock.replace(now) {
            let dt=now.saturating_duration_since(previous).as_secs_f64();
            if dt>0. {s.pointer_dt=Some(dt);}
        }
    }
    super::input_actions::pointer::reset(lua,ctx)?;
    super::input_actions::motion::step(lua, ctx, |key| {
        state(lua).is_ok_and(|s| s.borrow().contacts.values().any(|c| c.action_key() == key))
    })?;
    let (due, finish) = {
        let state = state(lua)?;
        if state.borrow().drag.is_some() {
            if let Err(error) = drag::hold(lua, ctx, now) {
                let _ = super::source_helpers::engine_warning(lua, ctx, &format!("DragDetector: {error}"));
                state.borrow_mut().drag = None;
            }
        }
        let mut state = state.borrow_mut();
        let Some(started) = state.playback_started_at else {
            return Ok(());
        };
        let elapsed = now.saturating_duration_since(started).as_secs_f64();
        let mut due = Vec::new();
        while state.playback_cursor < state.playback_events.len()
            && due.len() < MAX_PLAYBACK_PER_STEP
        {
            let event = &state.playback_events[state.playback_cursor];
            if event
                .get("time")
                .and_then(Json::as_f64)
                .unwrap_or(f64::INFINITY)
                > elapsed
            {
                break;
            }
            due.push(event.clone());
            state.playback_cursor += 1;
        }
        let finish = state.playback_cursor == state.playback_events.len()
            && elapsed >= state.playback_duration;
        (due, finish)
    };
    for event in due {
        if let Err(error) = dispatch_tape_event(lua, ctx, &event) {
            state(lua)?.borrow_mut().playback_last_error = error.to_string();
            let id = ctx
                .borrow()
                .services
                .get("VirtualInputManager")
                .cloned()
                .unwrap_or_default();
            if !id.is_empty() {
                stop_playback(lua, ctx, &id, false)?;
            }
            return Err(error);
        }
    }
    if finish {
        let id = ctx
            .borrow()
            .services
            .get("VirtualInputManager")
            .cloned()
            .unwrap_or_default();
        if !id.is_empty() {
            stop_playback(lua, ctx, &id, true)?;
        }
    }
    Ok(())
}

fn dispatch_tape_event(lua: &Lua, ctx: &WorldRef, event: &Json) -> mlua::Result<()> {
    let method = event
        .get("method")
        .and_then(Json::as_str)
        .unwrap_or_default();
    let args = event
        .get("args")
        .and_then(Json::as_array)
        .ok_or_else(|| mlua::Error::RuntimeError("invalid playback event args".into()))?;
    let manager = ctx
        .borrow()
        .services
        .get("VirtualInputManager")
        .cloned()
        .unwrap_or_default();
    let gui_before = state(lua)?.borrow().gui_pointer_target.clone();
    match method {
        "__host" => dispatch_batch(lua, ctx, &args[0], true, false, true)?,
        "__gui" => action_with_origin(lua, ctx, &args[0], true)?,
        method if VIM_METHODS.contains(&method) => {
            let lua_args = args
                .iter()
                .map(|v| decode_tape_value(lua, ctx, v))
                .collect::<mlua::Result<Vec<_>>>()?;
            let _ = virtual_input(lua, ctx, &manager, MultiValue::from_vec(lua_args), method, true)?;
        }
        _ => {
            return Err(mlua::Error::RuntimeError(
                "unsupported playback method".into(),
            ))
        }
    }
    let gui_current = state(lua)?.borrow().gui_pointer_target.clone();
    let state = state(lua)?;
    let mut state = state.borrow_mut();
    if gui_before.is_none() {
        state.playback_owned_gui_pointer = gui_current;
    } else if gui_current.is_none() {
        state.playback_owned_gui_pointer = None;
    }
    Ok(())
}

fn stop_playback(lua: &Lua, ctx: &WorldRef, id: &str, completed: bool) -> mlua::Result<()> {
    let (owned, owned_gui) = {
        let state = state(lua)?;
        let mut state = state.borrow_mut();
        if state.playback_started_at.take().is_none() {
            return Ok(());
        }
        // Track ownership on the input itself, not the reusable InputObject
        // ID. This also covers a tape failing halfway through a host batch.
        let mut owned = Vec::new();
        for (identity, contact) in &state.contacts {
            if contact.playback { owned.push(contact.cancel(identity)); }
        }
        for (slot, pad) in &state.gamepads {
            for (i, &active) in pad.playback_sticks.iter().enumerate() {
                if active {
                    owned.push(json!({"phase":"cancel","input_type":format!("Gamepad{}",slot+1),
                        "key_code":format!("Thumbstick{}",i+1),"position":[0,0,0]}));
                }
            }
        }
        (owned, state.playback_owned_gui_pointer.take())
    };
    if let Some(gui_id) = owned_gui {
        if state(lua)?.borrow().gui_pointer_target.as_deref() == Some(gui_id.as_str()) {
            let _ = action(lua, ctx, &json!({"kind":"pointer_up","id":gui_id}));
        }
    }
    for event in owned {
        let _ = dispatch_batch(lua, ctx, &Json::Array(vec![event]), true, false, false);
    }
    if completed {
        let additional = state(lua)?.borrow().playback_additional_state.clone();
        super::signals::fire(
            lua,
            ctx,
            id,
            "PlaybackCompleted",
            MultiValue::from_vec(vec![Value::String(lua.create_string(additional)?)]),
        )?;
    }
    let state = state(lua)?;
    let mut state = state.borrow_mut();
    state.playback_events.clear();
    state.playback_cursor = 0;
    state.playback_duration = 0.0;
    Ok(())
}
/// Refresh the cached world pick beneath the virtual cursor. Uses the live
/// CurrentCamera ray so PlayerMouse.Target/Hit and VirtualUser clicks agree.
fn refresh_mouse_pick(lua: &Lua, ctx: &WorldRef) {
    let Some(camera) = super::camera::current_camera(ctx) else {
        state(lua).map(|s| s.borrow_mut().mouse_pick = None).ok();
        return;
    };
    let Some(workspace) = ctx.borrow().services.get("Workspace").cloned() else {
        return;
    };
    let mouse = {
        let s = state(lua).map(|s| s.borrow().mouse);
        match s {
            Ok(m) => m,
            Err(_) => return,
        }
    };
    let point = [mouse[0] as f64, mouse[1] as f64];
    let Ok((origin, direction)) =
        super::camera::screen_ray(lua, ctx, &camera, point, false)
    else {
        state(lua).map(|s| s.borrow_mut().mouse_pick = None).ok();
        return;
    };
    let exclude = vec![];
    let pick = super::geometry::pick_ray(ctx, &workspace, origin, direction, MOUSE_RAY_LENGTH, &exclude)
        .ok()
        .flatten();
    let s = match state(lua) {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut s = s.borrow_mut();
    s.mouse_pick = pick.map(|p| MousePick {
        target: p.id,
        position: [
            origin[0] + direction[0] * p.distance,
            origin[1] + direction[1] * p.distance,
            origin[2] + direction[2] * p.distance,
        ],
        normal: p.normal,
        distance: p.distance,
    });
}

/// Fire the nearest enabled ProximityPrompt or ClickDetector on the picked
/// model (or the picked part itself) beneath the virtual cursor.
fn fire_prompt_under_cursor(lua: &Lua, ctx: &WorldRef, detectors: bool) -> mlua::Result<()> {
    let (target, distance) = {
        let s = state(lua)?;
        let s = s.borrow();
        match &s.mouse_pick {
            Some(p) => (p.target.clone(), p.distance),
            None => return Ok(()),
        }
    };
    // Walk up from the hit part looking for a prompt/detector, bounded.
    let mut cur = Some(target);
    let mut depth = 0;
    while let Some(node) = cur {
        if depth > 8 {
            break;
        }
        depth += 1;
        let children = world::children(ctx, &node);
        let mut prompt = None;
        let mut detector = None;
        for child in children {
            if prompt.is_none() && world::is_a(ctx, &child, "ProximityPrompt") {
                prompt = Some(child);
            } else if detector.is_none() && world::is_a(ctx, &child, "ClickDetector") {
                detector = Some(child);
            }
        }
        if let Some(prompt) = prompt {
            let enabled = world::get_property(ctx, &prompt, "Enabled")
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let reach = world::get_property(ctx, &prompt, "MaxActivationDistance")
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(10.);
            if enabled && distance <= reach {
                return super::interactions::trigger_local_prompt(lua, ctx, &prompt);
            }
        }
        if let Some(detector) = detector.filter(|_| detectors) {
            let reach = world::get_property(ctx, &detector, "MaxActivationDistance")
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(32.);
            if distance <= reach {
                return super::interactions::click_local_detector(lua, ctx, &detector);
            }
        }
        cur = ctx.borrow().nodes.get(&node).and_then(|n| n.parent.clone());
    }
    Ok(())
}

/// PlayerMouse read-only properties, resolved from the latest virtual pick.
fn player_mouse_getter(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<Value>> {
    if !world::is_a(ctx, id, "PlayerMouse") {
        return Ok(None);
    }
    let (mouse, pick, caps) = {
        let s = state(lua)?;
        let s = s.borrow();
        (s.mouse, s.mouse_pick.clone(), s.capabilities.clone())
    };
    let viewport = super::camera::current_camera(ctx)
        .map(|c| super::camera::viewport_size(ctx, &c))
        .unwrap_or([0., 0.]);
    let enabled = caps.get("MouseEnabled").copied().unwrap_or(false);
    let value = match key {
        // The GuiObject space, as on a real 0.751 client: GetMouseLocation
        // less GuiService:GetGuiInset() (window 400,308 reads 400,250 with the
        // 0,58 topbar inset; world-input's capture, 26 Dec 2026). The camera
        // rays below use the window point itself.
        "X" => json!(mouse[0] as f64 - super::input_screen::inset(ctx)[0]),
        "Y" => json!(mouse[1] as f64 - super::input_screen::inset(ctx)[1]),
        "ViewSizeX" => json!(viewport[0]),
        "ViewSizeY" => json!(viewport[1]),
        "Hit" | "hit" => {
            if !enabled {
                return Ok(Some(super::values::from_json(lua, &mouse_frame([0.; 3]))?));
            }
            let ray = super::camera::current_camera(ctx).and_then(|camera| {
                super::camera::screen_ray(lua, ctx, &camera, [mouse[0] as f64, mouse[1] as f64], false).ok()
            });
            match ray {
                Some((origin, direction)) => {
                    let position = pick.as_ref().map(|p| p.position).unwrap_or([
                        origin[0] + direction[0] * MOUSE_RAY_LENGTH,
                        origin[1] + direction[1] * MOUSE_RAY_LENGTH,
                        origin[2] + direction[2] * MOUSE_RAY_LENGTH,
                    ]);
                    mouse_look_frame(position, direction)
                }
                None => mouse_frame(pick.as_ref().map(|p| p.position).unwrap_or([0.; 3])),
            }
        }
        "Origin" => {
            let Some(camera) = super::camera::current_camera(ctx) else {
                return Ok(Some(super::values::from_json(lua, &mouse_frame([0.; 3]))?));
            };
            match super::camera::screen_ray(
                lua,
                ctx,
                &camera,
                [mouse[0] as f64, mouse[1] as f64],
                false,
            ) {
                Ok((origin, direction)) => mouse_look_frame(origin, direction),
                Err(_) => mouse_frame([0.; 3]),
            }
        }
        "UnitRay" => {
            let Some(camera) = super::camera::current_camera(ctx) else {
                return Ok(Some(Value::Nil));
            };
            match super::camera::screen_ray(
                lua,
                ctx,
                &camera,
                [mouse[0] as f64, mouse[1] as f64],
                false,
            ) {
                Ok((origin, direction)) => {
                    json!({"$ray":[origin, direction]})
                }
                Err(_) => return Ok(Some(Value::Nil)),
            }
        }
        "Target" | "target" => match pick.filter(|_| enabled) {
            Some(p) => json!({"$ref": p.target}),
            None => Json::Null,
        },
        "TargetSurface" => {
            let (name, value) = match pick.filter(|_| enabled) {
                Some(p) => {
                    let name = surface_normal_name(p.normal);
                    let value = match name {
                        "Right" => 0,
                        "Top" => 1,
                        "Back" => 2,
                        "Left" => 3,
                        "Bottom" => 4,
                        _ => 5,
                    };
                    (name, value)
                }
                None => ("Top", 1),
            };
            json!({"$enum":{"type":"NormalId","name":name,"value":value}})
        }
        _ => return Ok(None),
    };
    super::values::from_json(lua, &value).map(Some)
}

fn mouse_frame(position: [f64; 3]) -> Json {
    json!({"$cframe":{"position":position,"rotation":[1.,0.,0., 0.,1.,0., 0.,0.,1.]}})
}

/// How far the mouse's ray reaches (Roblox docs, Mouse.Hit: "The mouse's internal ray
/// extends for 1,000 studs"; pointing at the sky, Hit is 1,000 studs from the camera).
const MOUSE_RAY_LENGTH: f64 = 1_000.;

/// `CFrame.lookAt(position, position + direction)`: Mouse.Hit and Mouse.Origin face along
/// the mouse's ray (Roblox docs: "The orientation of the Hit CFrame corresponds with the
/// direction of the Mouse.UnitRay"; Origin is "oriented toward the mouse's 3D position").
fn mouse_look_frame(position: [f64; 3], direction: [f64; 3]) -> Json {
    let len = (direction[0] * direction[0] + direction[1] * direction[1] + direction[2] * direction[2]).sqrt();
    if !(len > 1e-9) || !len.is_finite() {
        return mouse_frame(position);
    }
    let look = [direction[0] / len, direction[1] / len, direction[2] / len];
    // right = look x up; when looking straight up or down use the back axis instead.
    let mut right = [-look[2], 0., look[0]];
    let mut rl = (right[0] * right[0] + right[2] * right[2]).sqrt();
    if rl < 1e-6 {
        right = [1., 0., 0.];
        rl = 1.;
    }
    let right = [right[0] / rl, right[1] / rl, right[2] / rl];
    let up = [
        right[1] * look[2] - right[2] * look[1],
        right[2] * look[0] - right[0] * look[2],
        right[0] * look[1] - right[1] * look[0],
    ];
    json!({"$cframe":{"position":position,"rotation":[
        right[0], up[0], -look[0],
        right[1], up[1], -look[1],
        right[2], up[2], -look[2],
    ]}})
}

fn surface_normal_name(normal: [f64; 3]) -> &'static str {
    if normal[1].abs() > 0.5 {
        if normal[1] > 0. { "Top" } else { "Bottom" }
    } else if normal[0].abs() > normal[2].abs() {
        if normal[0] > 0. { "Right" } else { "Left" }
    } else if normal[2] > 0. { "Back" } else { "Front" }
}

#[allow(dead_code)]
fn read_vector2(value: &Value, name: &str) -> mlua::Result<[f64; 2]> {
    let Value::UserData(data) = value else {
        return Err(mlua::Error::RuntimeError(format!("{name} must be a Vector2")));
    };
    let Ok(v) = data.borrow::<super::numeric::Vector2>() else {
        return Err(mlua::Error::RuntimeError(format!("{name} must be a Vector2")));
    };
    if !v.x.is_finite() || !v.y.is_finite() {
        return Err(mlua::Error::RuntimeError(format!("{name} must be finite")));
    }
    Ok([v.x, v.y])
}

fn mouse_origin(value: Option<&Value>, fallback: [f32; 2]) -> [f64; 2] {
    match value {
        Some(Value::UserData(data)) => data
            .borrow::<super::numeric::Vector2>()
            .map(|v| [v.x, v.y])
            .unwrap_or([fallback[0] as f64, fallback[1] as f64]),
        _ => [fallback[0] as f64, fallback[1] as f64],
    }
}

/// Emit a synthetic mouse press/release pair through the normal input path.
fn vu_mouse(
    lua: &Lua,
    ctx: &WorldRef,
    button: i64,
    down: bool,
    origin: [f64; 2],
) -> mlua::Result<()> {
    {
        let s = state(lua)?;
        let mut s = s.borrow_mut();
        s.mouse = [origin[0] as f32, origin[1] as f32];
    }
    refresh_mouse_pick(lua, ctx);
    let payload = json!({"events":[{
        "phase": if down {"begin"} else {"end"},
        "input_type": format!("MouseButton{}", button + 1),
        "position": [origin[0], origin[1], 0.],
        "delta": [0.,0.,0.],
        "mouse_location": [origin[0], origin[1]],
    }]});
    virtual_action(lua, ctx, &payload)
}

fn virtual_action(lua: &Lua, ctx: &WorldRef, payload: &Json) -> mlua::Result<()> {
    let old_caps;
    let old_preferred;
    {
        let s = state(lua)?;
        let mut s = s.borrow_mut();
        old_caps = s.capabilities.clone();
        old_preferred = s.preferred.clone();
        for key in ["KeyboardEnabled", "MouseEnabled", "TouchEnabled"] {
            s.capabilities.insert(key.into(), true);
        }
    }
    let result = action_with_origin(lua, ctx, payload, true);
    {
        let s = state(lua)?;
        let mut s = s.borrow_mut();
        s.capabilities = old_caps;
        s.preferred = old_preferred;
    }
    result
}

fn virtual_user_method(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    method: &str,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "VirtualUser") {
        return Err(mlua::Error::RuntimeError(
            "live VirtualUser receiver required".into(),
        ));
    }
    let args: Vec<Value> = args.into_iter().collect();
    let stored = state(lua)?.borrow().mouse;
    match method {
        "CaptureController" => {
            state(lua)?.borrow_mut().controller_captured = true;
        }
        "Button1Down" | "Button1Up" | "Button2Down" | "Button2Up" => {
            if args.len() > 2 {
                return Err(mlua::Error::RuntimeError(format!(
                    "{method} expects a position and optional camera"
                )));
            }
            let origin = mouse_origin(args.first(), stored);
            let button = if method.starts_with("Button2") { 1 } else { 0 };
            let down = method.ends_with("Down");
            vu_mouse(lua, ctx, button, down, origin)?;
        }
        "ClickButton1" | "ClickButton2" => {
            if args.len() > 2 {
                return Err(mlua::Error::RuntimeError(format!(
                    "{method} expects a position and optional camera"
                )));
            }
            let origin = mouse_origin(args.first(), stored);
            let button = if method == "ClickButton2" { 1 } else { 0 };
            vu_mouse(lua, ctx, button, true, origin)?;
            vu_mouse(lua, ctx, button, false, origin)?;
            if button == 0 {
                // A click also opens the pointed-at ProximityPrompt, matching
                // the engine's default prompt key binding.
                fire_prompt_under_cursor(lua, ctx, true)?;
            }
        }
        "MoveMouse" => {
            if args.len() > 2 {
                return Err(mlua::Error::RuntimeError(
                    "MoveMouse expects a position and optional camera".into(),
                ));
            }
            let origin = mouse_origin(args.first(), stored);
            {
                let s = state(lua)?;
                s.borrow_mut().mouse = [origin[0] as f32, origin[1] as f32];
            }
            refresh_mouse_pick(lua, ctx);
            let payload = json!({"events":[{
                "phase":"change",
                "input_type":"MouseMovement",
                "position":[origin[0], origin[1], 0.],
                "delta":[origin[0] - stored[0] as f64, origin[1] - stored[1] as f64, 0.],
                "mouse_location":[origin[0], origin[1]],
            }]});
            virtual_action(lua, ctx, &payload)?;
        }
        "TypeKey" | "SetKeyDown" | "SetKeyUp" => {
            if args.len() != 1 {
                return Err(mlua::Error::RuntimeError(format!(
                    "{method} expects one key name"
                )));
            }
            let Value::String(key) = &args[0] else {
                return Err(mlua::Error::RuntimeError(
                    "key must be a string KeyCode name".into(),
                ));
            };
            let key = key.to_str()?.to_string();
            if key.is_empty() || key == "Unknown" {
                return Err(mlua::Error::RuntimeError(format!(
                    "unknown key code {key:?}"
                )));
            }
            let manager = ctx
                .borrow()
                .services
                .get("VirtualInputManager")
                .cloned()
                .unwrap_or_default();
            if method == "TypeKey" {
                // TypeKey inserts literal text at the focused TextBox.
                if world::is_a(ctx, &manager, "VirtualInputManager") {
                    let mut a = MultiValue::new();
                    a.push_back(Value::String(lua.create_string(&key)?));
                    virtual_method(lua, ctx, &manager, a, "SendTextInputCharacterEvent")?;
                }
                return Ok(MultiValue::new());
            }
            if !world::is_a(ctx, &manager, "VirtualInputManager") {
                return Err(mlua::Error::RuntimeError(
                    "VirtualInputManager service required".into(),
                ));
            }
            let down = method == "SetKeyDown";
            let mut a = MultiValue::new();
            a.push_back(Value::Boolean(down));
            a.push_back(Value::UserData(super::enums::enum_item(
                lua, "KeyCode", &key,
            )?));
            a.push_back(Value::Boolean(false));
            virtual_method(lua, ctx, &manager, a, "SendKeyEvent")?;
        }
        "StartRecording" => {
            let manager = ctx
                .borrow()
                .services
                .get("VirtualInputManager")
                .cloned()
                .unwrap_or_default();
            if world::is_a(ctx, &manager, "VirtualInputManager") {
                virtual_tape_method(lua, ctx, &manager, MultiValue::new(), "StartRecording")?;
            }
        }
        "StopRecording" => {
            let manager = ctx
                .borrow()
                .services
                .get("VirtualInputManager")
                .cloned()
                .unwrap_or_default();
            if world::is_a(ctx, &manager, "VirtualInputManager") {
                return virtual_tape_method(
                    lua,
                    ctx,
                    &manager,
                    MultiValue::new(),
                    "StopRecording",
                );
            }
        }
        _ => {
            return Err(mlua::Error::RuntimeError(
                "unsupported VirtualUser method".into(),
            ))
        }
    }
    Ok(MultiValue::new())
}

fn virtual_tape_method(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    method: &str,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "VirtualInputManager") {
        return Err(mlua::Error::RuntimeError(
            "live VirtualInputManager receiver required".into(),
        ));
    }
    match method {
        "StartRecording" => {
            let state = state(lua)?;
            let mut state = state.borrow_mut();
            if state.recording_started.is_some() || state.playback_started_at.is_some() {
                return Err(mlua::Error::RuntimeError(
                    "stop the current recording or playback first".into(),
                ));
            }
            state.recording_events.clear();
            state.recording_bytes = 0;
            state.recording_duration = 0.;
            state.recording_last_error.clear();
            state.recording_initial_mouse = state.mouse;
            state.recording_initial_inset = state.mouse_inset;
            state.recording_started = Some(Instant::now());
        }
        "StopRecording" => {
            let duration = {
                let state = state(lua)?;
                let mut state = state.borrow_mut();
                let Some(start) = state.recording_started.take() else {
                    return Ok(MultiValue::new());
                };
                let duration = start.elapsed().as_secs_f64();
                state.recording_duration = duration;
                duration
            };
            let doc = recording_document(lua)?.to_string();
            super::signals::fire(
                lua,
                ctx,
                id,
                "RecordingCompleted",
                MultiValue::from_vec(vec![Value::String(lua.create_string(doc)?)]),
            )?;
            let _ = duration;
        }
        "Dump" => {
            let doc = recording_document(lua)?.to_string();
            let print: Function = lua.globals().get("print")?;
            print.call::<()>(doc)?;
        }
        "StartPlayingJSON" | "StartPlaying" => {
            let args: Vec<Value> = args.into_iter().collect();
            if args.len() != 1 {
                return Err(mlua::Error::RuntimeError(format!(
                    "{method} expects one string argument"
                )));
            }
            let source = match &args[0] {
                Value::String(s) => s.to_str()?.to_string(),
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "recording source must be a string".into(),
                    ))
                }
            };
            let content = if method == "StartPlayingJSON" {
                source
            } else {
                let readfile: Function = lua.globals().get("readfile").map_err(|_| {
                    mlua::Error::RuntimeError("VM workspace readfile is unavailable".into())
                })?;
                readfile.call::<String>(source)?
            };
            start_playback(lua, ctx, &content)?;
        }
        "StopPlaying" => stop_playback(lua, ctx, id, false)?,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "unsupported recording method".into(),
            ))
        }
    }
    Ok(MultiValue::new())
}
fn additional_state_getter(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<Value>> {
    if key != "AdditionalLuaState" || !world::is_a(ctx, id, "VirtualInputManager") {
        return Ok(None);
    }
    let state = state(lua)?;
    let text = state.borrow().additional_lua_state.clone();
    Ok(Some(Value::String(lua.create_string(text)?)))
}
fn additional_state_setter(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    value: Value,
) -> mlua::Result<bool> {
    if !world::is_a(ctx, id, "VirtualInputManager") {
        return Ok(false);
    }
    let text = match value {
        Value::String(s) => s.to_str()?.to_string(),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "AdditionalLuaState must be a string".into(),
            ))
        }
    };
    if text.len() > 65536 {
        return Err(mlua::Error::RuntimeError(
            "AdditionalLuaState exceeds 64 KiB".into(),
        ));
    }
    state(lua)?.borrow_mut().additional_lua_state = text;
    Ok(true)
}

const PLAYER_MODE_TYPES: [&str; 4] = [
    "ComputerCameraMovementMode",
    "ComputerMovementMode",
    "TouchCameraMovementMode",
    "TouchMovementMode",
];
const PLAYER_MODE_DEFAULTS: [[i32; 4]; 4] =
    [[0, 1, 2, 0], [0, 1, 2, 0], [0, 1, 2, 0], [0, 1, 4, 5]];
const PLAYER_MODE_COUNTS: [usize; 4] = [3, 3, 3, 4];
fn player_mode_method(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    kind: usize,
    operation: u8,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "PlayerScripts") {
        return Err(mlua::Error::RuntimeError(
            "live PlayerScripts receiver required".into(),
        ));
    }
    let mut output = MultiValue::new();
    if operation == 0 {
        let value = args.into_iter().next().unwrap_or(Value::Nil);
        let json = super::values::to_json(lua, &value)?;
        let enum_value = json
            .get("$enum")
            .and_then(|e| e.get("value"))
            .and_then(Json::as_i64)
            .ok_or_else(|| {
                mlua::Error::RuntimeError("matching movement-mode EnumItem required".into())
            })?;
        if json
            .get("$enum")
            .and_then(|e| e.get("type"))
            .and_then(Json::as_str)
            != Some(PLAYER_MODE_TYPES[kind])
        {
            return Err(mlua::Error::RuntimeError(
                "matching movement-mode EnumItem required".into(),
            ));
        }
        let state = state(lua)?;
        let mut state = state.borrow_mut();
        let modes = state
            .player_modes
            .entry(id.to_owned())
            .or_insert_with(|| PlayerModeState {
                registered: [false; 4],
                values: std::array::from_fn(|k| {
                    PLAYER_MODE_DEFAULTS[k][..PLAYER_MODE_COUNTS[k]].to_vec()
                }),
            });
        if !modes.registered[kind] {
            modes.values[kind].clear();
            modes.registered[kind] = true;
        }
        let value = enum_value as i32;
        if !modes.values[kind].contains(&value) {
            modes.values[kind].push(value);
            modes.values[kind].sort_unstable();
        }
        drop(state);
        super::signals::fire(
            lua,
            ctx,
            id,
            &format!("{}Registered", PLAYER_MODE_TYPES[kind]),
            MultiValue::new(),
        )?;
    } else if operation == 1 {
        let state = state(lua)?;
        let mut state = state.borrow_mut();
        let modes = state
            .player_modes
            .entry(id.to_owned())
            .or_insert_with(|| PlayerModeState {
                registered: [false; 4],
                values: std::array::from_fn(|k| {
                    PLAYER_MODE_DEFAULTS[k][..PLAYER_MODE_COUNTS[k]].to_vec()
                }),
            });
        modes.values[kind].clear();
    } else {
        let values = {
            let state = state(lua)?;
            let mut state = state.borrow_mut();
            let modes =
                state
                    .player_modes
                    .entry(id.to_owned())
                    .or_insert_with(|| PlayerModeState {
                        registered: [false; 4],
                        values: std::array::from_fn(|k| {
                            PLAYER_MODE_DEFAULTS[k][..PLAYER_MODE_COUNTS[k]].to_vec()
                        }),
                    });
            modes.values[kind].clone()
        };
        let names: &[&str] = match kind {
            0 => &["Default", "Classic", "Follow", "Orbital", "CameraToggle"],
            1 => &["Default", "KeyboardMouse", "ClickToMove"],
            2 => &["Default", "Classic", "Follow", "Orbital"],
            _ => &[
                "Default",
                "Thumbstick",
                "DPad",
                "Thumbpad",
                "ClickToMove",
                "DynamicThumbstick",
            ],
        };
        let table = lua.create_table()?;
        for (index, value) in values.iter().enumerate() {
            let name = names
                .iter()
                .find(|name| {
                    super::enums::enum_item(lua, PLAYER_MODE_TYPES[kind], name)
                        .ok()
                        .and_then(|item| super::enums::enum_item_value(&item).ok())
                        == Some(*value)
                })
                .ok_or_else(|| mlua::Error::RuntimeError("invalid stored movement mode".into()))?;
            table.set(
                index + 1,
                super::enums::enum_item(lua, PLAYER_MODE_TYPES[kind], name)?,
            )?;
        }
        output.push_back(Value::Table(table));
    }
    Ok(output)
}
macro_rules! player_mode_method {
    ($fn_name:ident,$kind:literal,$op:literal) => {
        fn $fn_name(
            lua: &Lua,
            ctx: &WorldRef,
            id: &str,
            args: MultiValue,
        ) -> mlua::Result<MultiValue> {
            player_mode_method(lua, ctx, id, args, $kind, $op)
        }
    };
}
player_mode_method!(register_computer_camera_mode, 0, 0);
player_mode_method!(clear_computer_camera_modes, 0, 1);
player_mode_method!(get_computer_camera_modes, 0, 2);
player_mode_method!(register_computer_mode, 1, 0);
player_mode_method!(clear_computer_modes, 1, 1);
player_mode_method!(get_computer_modes, 1, 2);
player_mode_method!(register_touch_camera_mode, 2, 0);
player_mode_method!(clear_touch_camera_modes, 2, 1);
player_mode_method!(get_touch_camera_modes, 2, 2);
player_mode_method!(register_touch_mode, 3, 0);
player_mode_method!(clear_touch_modes, 3, 1);
player_mode_method!(get_touch_modes, 3, 2);

fn virtual_method(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    operation: &str,
) -> mlua::Result<MultiValue> {
    virtual_input(lua, ctx, id, args, operation, false)
}

fn virtual_input(
    lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue, operation: &str, playback: bool,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "VirtualInputManager") {
        return Err(mlua::Error::RuntimeError(
            "live VirtualInputManager receiver required".into(),
        ));
    }
    let args: Vec<Value> = args.into_iter().collect();
    let mut event = serde_json::Map::new();
    let mut key_for_text: Option<String> = None;
    let mut key_down = false;
    // Mouse events at a window point go through the screen routing.
    let mut screen_point = false;
    match operation {
        "SendKeyEvent" => {
            if args.len() < 3 || args.len() > 4 {
                return Err(mlua::Error::RuntimeError(
                    "SendKeyEvent expects pressed, KeyCode, repeated and optional layer".into(),
                ));
            }
            let down = match args[0] {
                Value::Boolean(v) => v,
                _ => return Err(mlua::Error::RuntimeError("pressed must be boolean".into())),
            };
            let key = super::values::to_json(lua, &args[1])?;
            let kind = key
                .get("$enum")
                .and_then(|v| v.get("type"))
                .and_then(Json::as_str);
            let name = key
                .get("$enum")
                .and_then(|v| v.get("name"))
                .and_then(Json::as_str);
            if kind != Some("KeyCode") || name.is_none_or(|v| v == "None") {
                return Err(mlua::Error::RuntimeError("keyboard key required".into()));
            }
            let repeated = bool_arg(&args[2], "repeated")?;
            key_for_text = Some(name.unwrap().to_owned());
            key_down = down;
            let identity = format!("key:{}", name.unwrap());
            let held = {
                let s = state(lua)?;
                let s = s.borrow();
                s.contacts.contains_key(&identity)
            };
            if down && held && !repeated {
                return Ok(MultiValue::new());
            }
            if !down && !held {
                return Ok(MultiValue::new());
            }
            event.insert(
                "phase".into(),
                json!(if down {
                    if held {
                        "change"
                    } else {
                        "begin"
                    }
                } else {
                    "end"
                }),
            );
            event.insert("input_type".into(), json!("Keyboard"));
            event.insert("key_code".into(), json!(name.unwrap()));
        }
        "SendMouseButtonEvent" => {
            if args.len() < 4 || args.len() > 6 {
                return Err(mlua::Error::RuntimeError("SendMouseButtonEvent expects x, y, button, pressed and optional layer/repeat count".into()));
            }
            let x = number_arg(&args[0], "mouse x")?;
            let y = number_arg(&args[1], "mouse y")?;
            let button = int_arg(&args[2], "mouse button")?;
            if !(0..=2).contains(&button) {
                return Err(mlua::Error::RuntimeError(
                    "mouse button must be 0, 1, or 2".into(),
                ));
            }
            let down = bool_arg(&args[3], "pressed")?;
            let input_type = format!("MouseButton{}", button + 1);
            let held = {
                let s = state(lua)?;
                let s = s.borrow();
                s.contacts.contains_key(&input_type)
            };
            if down == held {
                return Ok(MultiValue::new());
            }
            // Window coordinates (GetMouseLocation's), as on a real 0.751
            // client: the event's Position is that less the GUI inset, and
            // the GUI under the point sees the press first (input_screen.rs).
            let [ix, iy] = super::input_screen::inset(ctx);
            event.insert("phase".into(), json!(if down { "begin" } else { "end" }));
            event.insert("input_type".into(), json!(input_type));
            event.insert("position".into(), json!([x - ix, y - iy, 0]));
            event.insert("delta".into(), json!([0, 0, 0]));
            event.insert("mouse_location".into(), json!([x, y]));
            screen_point = true;
        }
        "SendMouseMoveEvent" | "SendMouseMoveDeltaEvent" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(mlua::Error::RuntimeError(
                    "mouse move expects x, y and optional layer".into(),
                ));
            }
            let x = number_arg(&args[0], "mouse x")?;
            let y = number_arg(&args[1], "mouse y")?;
            let previous = {
                let s = state(lua)?;
                let s = s.borrow();
                s.mouse
            };
            let (px, py, dx, dy) = if operation == "SendMouseMoveDeltaEvent" {
                (previous[0] as f64 + x, previous[1] as f64 + y, x, y)
            } else {
                (x, y, x - previous[0] as f64, y - previous[1] as f64)
            };
            let [ix, iy] = super::input_screen::inset(ctx);
            event.insert("phase".into(), json!("change"));
            event.insert("input_type".into(), json!("MouseMovement"));
            event.insert("position".into(), json!([px - ix, py - iy, 0]));
            event.insert("delta".into(), json!([dx, dy, 0]));
            event.insert("mouse_location".into(), json!([px, py]));
            screen_point = true;
        }
        "SendMouseWheelEvent" => {
            if args.len() < 3 || args.len() > 4 {
                return Err(mlua::Error::RuntimeError(
                    "mouse wheel expects x, y, forward and optional layer".into(),
                ));
            }
            let x = number_arg(&args[0], "mouse x")?;
            let y = number_arg(&args[1], "mouse y")?;
            let forward = bool_arg(&args[2], "forward")?;
            let step = if forward { 1 } else { -1 };
            let [ix, iy] = super::input_screen::inset(ctx);
            let at = [x - ix, y - iy];
            // Over the GUI the object under the cursor scrolls (as the
            // executor's mousescroll does); elsewhere the wheel reaches
            // PlayerMouse and the camera.
            if let Some(target) = super::input_screen::wheel_target(ctx, at) {
                let wheel = json!({"kind":"wheel","id":target,"delta":[0.0, -40.0 * step as f64],
                    "position":[at[0], at[1]],"mouse_location":[x, y],"steps":step});
                with_synthetic_capabilities(lua, || scroll_action(lua, ctx, &wheel))?;
                return Ok(MultiValue::new());
            }
            event.insert("phase".into(), json!("change"));
            event.insert("input_type".into(), json!("MouseWheel"));
            event.insert("position".into(), json!([at[0], at[1], step]));
            event.insert("delta".into(), json!([0, 0, step]));
            event.insert("mouse_location".into(), json!([x, y]));
            screen_point = true;
        }
        "SendTouchEvent" => {
            if args.len() != 4 {
                return Err(mlua::Error::RuntimeError(
                    "SendTouchEvent expects id, state, x and y".into(),
                ));
            }
            let touch = int_arg(&args[0], "touch id")?;
            let touch_state = int_arg(&args[1], "touch state")?;
            if !(0..=3).contains(&touch_state) {
                return Err(mlua::Error::RuntimeError(
                    "touch state must be Begin, Change, End, or Cancel".into(),
                ));
            }
            let x = number_arg(&args[2], "touch x")?;
            let y = number_arg(&args[3], "touch y")?;
            let token = format!("virtual:{touch}");
            event.insert(
                "phase".into(),
                json!(match touch_state {
                    0 => "begin",
                    1 => "change",
                    2 => "end",
                    _ => "cancel",
                }),
            );
            event.insert("input_type".into(), json!("Touch"));
            event.insert("input_id".into(), json!(token));
            event.insert("position".into(), json!([x, y, 0]));
        }
        "SendTextInputCharacterEvent" => {
            if args.is_empty() || args.len() > 2 {
                return Err(mlua::Error::RuntimeError(
                    "SendTextInputCharacterEvent expects text and optional layer".into(),
                ));
            }
            let text = match &args[0] {
                Value::String(s) => s.to_str()?.to_string(),
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "text input must be a string".into(),
                    ))
                }
            };
            if text.len() > 65536 || text.contains('\0') {
                return Err(mlua::Error::RuntimeError(
                    "text input must be valid UTF-8 within 64 KiB".into(),
                ));
            }
            let focused = ctx.borrow().focused_textbox.clone();
            let Some(box_id) = focused else {
                return Ok(MultiValue::new());
            };
            if world::get_property(ctx, &box_id, "TextEditable")
                .ok()
                .and_then(|v| v.as_bool())
                == Some(false)
                || text.is_empty()
            {
                return Ok(MultiValue::new());
            }
            let old = world::get_property(ctx, &box_id, "Text")
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let (cursor, anchor) = {
                let w = ctx.borrow();
                (w.focused_cursor, w.focused_anchor)
            };
            let mut start = byte_boundary(
                &old,
                if cursor > 0 {
                    cursor as usize
                } else {
                    old.len() + 1
                },
            )
            .saturating_sub(1);
            let mut end = start;
            if anchor > 0 {
                let other = byte_boundary(&old, anchor as usize).saturating_sub(1);
                start = start.min(other);
                end = end.max(other);
            }
            if old
                .len()
                .saturating_sub(end - start)
                .saturating_add(text.len())
                > 65536
            {
                return Err(mlua::Error::RuntimeError(
                    "text input exceeds the local editor limit".into(),
                ));
            }
            let mut next = String::with_capacity(old.len() + text.len());
            next.push_str(&old[..start]);
            next.push_str(&text);
            next.push_str(&old[end..]);
            world::set_property(lua, ctx, &box_id, "Text", json!(next))?;
            let cursor = start
                .saturating_add(text.len())
                .saturating_add(1)
                .min(i32::MAX as usize) as i32;
            let mut w = ctx.borrow_mut();
            w.focused_text = next;
            w.focused_cursor = cursor;
            w.focused_anchor = -1;
            w.focused_editor_revision = w.focused_editor_revision.wrapping_add(1);
        }
        _ => {
            return Err(mlua::Error::RuntimeError(
                "unsupported VirtualInputManager method".into(),
            ))
        }
    }
    let old_caps;
    let old_preferred;
    {
        let s = state(lua)?;
        let mut s = s.borrow_mut();
        old_caps = s.capabilities.clone();
        old_preferred = s.preferred.clone();
        for key in ["KeyboardEnabled", "MouseEnabled", "TouchEnabled"] {
            s.capabilities.insert(key.into(), true);
        }
    }
    let payload = json!({"events":[Json::Object(event)], "screen": screen_point});
    let result = dispatch_batch(lua, ctx, &payload, true, !playback, playback);
    {
        let s = state(lua)?;
        let mut s = s.borrow_mut();
        s.capabilities = old_caps;
        s.preferred = old_preferred;
    }
    result?;
    if key_down {
        if let Some(key) = key_for_text {
            edit_focused_textbox_key(lua, ctx, &key)?;
        }
    }
    Ok(MultiValue::new())
}

fn edit_focused_textbox_key(lua: &Lua, ctx: &WorldRef, key: &str) -> mlua::Result<()> {
    let Some(id) = focused_textbox(ctx) else {
        return Ok(());
    };
    let (mut text, cursor, selection) = {
        let w = ctx.borrow();
        (w.focused_text.clone(), w.focused_cursor, w.focused_anchor)
    };
    let input = state(lua)?;
    let input = input.borrow();
    let control = ["LeftControl", "RightControl", "LeftMeta", "RightMeta"]
        .iter()
        .any(|key| input.contacts.contains_key(&format!("key:{key}")));
    let shift = ["LeftShift", "RightShift"]
        .iter()
        .any(|key| input.contacts.contains_key(&format!("key:{key}")));
    drop(input);
    let cursor = byte_boundary(
        &text,
        if cursor > 0 {
            cursor as usize
        } else {
            text.len() + 1
        },
    ) as i32;
    let anchor = if selection > 0 {
        byte_boundary(&text, selection as usize) as i32
    } else {
        cursor
    };
    if key == "Escape" {
        return release_textbox(lua, ctx, &id, false);
    }
    if key == "Return" || key == "KeypadEnter" {
        if world::get_property(ctx, &id, "MultiLine")
            .ok()
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            return insert_text_at_selection(lua, ctx, &id, &text, cursor, anchor, "\n");
        }
        return release_textbox(lua, ctx, &id, true);
    }
    if key == "A" && control {
        let mut w = ctx.borrow_mut();
        w.focused_cursor = text.len() as i32 + 1;
        w.focused_anchor = if text.is_empty() { -1 } else { 1 };
        return Ok(());
    }
    if key == "Backspace" || key == "Delete" {
        if world::get_property(ctx, &id, "TextEditable")
            .ok()
            .and_then(|v| v.as_bool())
            == Some(false)
        {
            return Ok(());
        }
        let mut begin = cursor.min(anchor);
        let mut end = cursor.max(anchor);
        if begin == end {
            if key == "Backspace" {
                begin = previous_boundary(&text, begin) as i32;
            } else {
                end = next_boundary(&text, end) as i32;
            }
        }
        if begin != end {
            let start = (begin.max(1) - 1) as usize;
            let stop = (end.max(1) - 1) as usize;
            text.replace_range(start..stop, "");
            world::set_property(lua, ctx, &id, "Text", json!(text.clone()))?;
            let mut w = ctx.borrow_mut();
            w.focused_text = text;
            w.focused_cursor = begin;
            w.focused_anchor = -1;
            w.focused_editor_revision = w.focused_editor_revision.wrapping_add(1);
        }
        return Ok(());
    }
    let target = match key {
        "Left" => {
            if !shift && anchor != cursor {
                anchor.min(cursor)
            } else {
                previous_boundary(&text, cursor) as i32
            }
        }
        "Right" => {
            if !shift && anchor != cursor {
                anchor.max(cursor)
            } else {
                next_boundary(&text, cursor) as i32
            }
        }
        "Home" => {
            if control {
                1
            } else {
                text[..(cursor - 1).max(0) as usize]
                    .rfind('\n')
                    .map(|i| i as i32 + 2)
                    .unwrap_or(1)
            }
        }
        "End" => {
            if control {
                text.len() as i32 + 1
            } else {
                text[cursor.max(1) as usize - 1..]
                    .find('\n')
                    .map(|i| cursor + i as i32)
                    .unwrap_or(text.len() as i32 + 1)
            }
        }
        _ => return Ok(()),
    };
    let mut w = ctx.borrow_mut();
    w.focused_cursor = target;
    w.focused_anchor = if shift {
        if selection > 0 {
            selection
        } else {
            cursor
        }
    } else {
        -1
    };
    Ok(())
}

fn previous_boundary(text: &str, position: i32) -> usize {
    let mut offset = (position.max(1) - 1) as usize;
    offset = offset.min(text.len());
    if offset > 0 {
        offset -= 1;
        while offset > 0 && (text.as_bytes()[offset] & 0xc0) == 0x80 {
            offset -= 1;
        }
    }
    offset + 1
}
fn next_boundary(text: &str, position: i32) -> usize {
    let mut offset = (position.max(1) - 1) as usize;
    offset = offset.min(text.len());
    if offset < text.len() {
        offset += 1;
        while offset < text.len() && (text.as_bytes()[offset] & 0xc0) == 0x80 {
            offset += 1;
        }
    }
    offset + 1
}
fn insert_text_at_selection(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    old: &str,
    cursor: i32,
    anchor: i32,
    value: &str,
) -> mlua::Result<()> {
    if world::get_property(ctx, id, "TextEditable")
        .ok()
        .and_then(|v| v.as_bool())
        == Some(false)
    {
        return Ok(());
    }
    let start = (cursor.min(anchor).max(1) - 1) as usize;
    let end = (cursor.max(anchor).max(1) - 1) as usize;
    let mut text = old.to_owned();
    text.replace_range(start..end, value);
    world::set_property(lua, ctx, id, "Text", json!(text.clone()))?;
    let mut w = ctx.borrow_mut();
    w.focused_text = text;
    w.focused_cursor = (start + value.len() + 1).min(i32::MAX as usize) as i32;
    w.focused_anchor = -1;
    w.focused_editor_revision = w.focused_editor_revision.wrapping_add(1);
    Ok(())
}

fn number_arg(value: &Value, name: &str) -> mlua::Result<f64> {
    let n = match value {
        Value::Number(v) => *v,
        Value::Integer(v) => *v as f64,
        _ => {
            return Err(mlua::Error::RuntimeError(format!(
                "{name} must be a number"
            )))
        }
    };
    if !n.is_finite() || n.abs() > 32768. {
        return Err(mlua::Error::RuntimeError(format!(
            "{name} must be finite and bounded"
        )));
    }
    Ok(n)
}
fn int_arg(value: &Value, name: &str) -> mlua::Result<i64> {
    let n = number_arg(value, name)?;
    if n.fract() != 0. {
        return Err(mlua::Error::RuntimeError(format!(
            "{name} must be an integer"
        )));
    }
    Ok(n as i64)
}
fn bool_arg(value: &Value, name: &str) -> mlua::Result<bool> {
    match value {
        Value::Boolean(v) => Ok(*v),
        _ => Err(mlua::Error::RuntimeError(format!("{name} must be boolean"))),
    }
}
fn byte_boundary(text: &str, position: usize) -> usize {
    let mut at = position.saturating_sub(1).min(text.len());
    while at > 0 && at < text.len() && (text.as_bytes()[at] & 0xc0) == 0x80 {
        at -= 1;
    }
    at + 1
}
fn vim_key(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_method(lua, c, i, a, "SendKeyEvent")
}
fn vim_button(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_method(lua, c, i, a, "SendMouseButtonEvent")
}
fn vim_move(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_method(lua, c, i, a, "SendMouseMoveEvent")
}
fn vim_move_delta(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_method(lua, c, i, a, "SendMouseMoveDeltaEvent")
}
fn vim_wheel(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_method(lua, c, i, a, "SendMouseWheelEvent")
}
fn vim_touch(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_method(lua, c, i, a, "SendTouchEvent")
}
fn vim_text(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_method(lua, c, i, a, "SendTextInputCharacterEvent")
}
fn vim_record_start(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_tape_method(lua, c, i, a, "StartRecording")
}
fn vim_record_stop(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_tape_method(lua, c, i, a, "StopRecording")
}
fn vim_record_dump(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_tape_method(lua, c, i, a, "Dump")
}
fn vim_record_play_json(
    lua: &Lua,
    c: &WorldRef,
    i: &str,
    a: MultiValue,
) -> mlua::Result<MultiValue> {
    virtual_tape_method(lua, c, i, a, "StartPlayingJSON")
}
fn vim_record_play(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_tape_method(lua, c, i, a, "StartPlaying")
}
fn vim_record_stop_playing(
    lua: &Lua,
    c: &WorldRef,
    i: &str,
    a: MultiValue,
) -> mlua::Result<MultiValue> {
    virtual_tape_method(lua, c, i, a, "StopPlaying")
}

fn dispatch_context_actions(
    lua: &Lua,
    ctx: &WorldRef,
    service: &str,
    input_id: &str,
    input_type: &str,
    key: &str,
    state_name: &str,
    processed: bool,
) -> mlua::Result<()> {
    if processed && state_name != "End" && state_name != "Cancel" {
        return Ok(());
    }
    let mut bindings: Vec<(String, ContextBinding)> = {
        let state = state(lua)?;
        let state = state.borrow();
        state
            .context_actions
            .iter()
            .map(|(n, b)| (n.clone(), b.clone()))
            .collect()
    };
    bindings.retain(|(_, binding)| {
        binding
            .inputs
            .iter()
            .any(|(kind, value)| match kind.as_str() {
                "KeyCode" => (input_type == "Keyboard" || gamepads::slot(input_type).is_some()) && value == key,
                "UserInputType" => value == input_type,
                "string" => {
                    input_type == "Keyboard" && value.len() == 1 && value.eq_ignore_ascii_case(key)
                }
                "PlayerActions" => {
                    input_type == "Keyboard"
                        && match value.as_str() {
                            "CharacterForward" => matches!(key, "W" | "Up"),
                            "CharacterBackward" => matches!(key, "S" | "Down"),
                            "CharacterLeft" => matches!(key, "A" | "Left"),
                            "CharacterRight" => matches!(key, "D" | "Right"),
                            "CharacterJump" => key == "Space",
                            _ => false,
                        }
                }
                _ => false,
            })
    });
    bindings.sort_by(|a, b| {
        b.1.priority
            .cmp(&a.1.priority)
            .then_with(|| b.1.sequence.cmp(&a.1.sequence))
    });
    if bindings.is_empty() {
        return Ok(());
    }
    let dispatcher = lua
        .app_data_ref::<ContextDispatcher>()
        .map(|d| d.0.clone())
        .ok_or_else(|| {
            mlua::Error::RuntimeError("context action dispatcher is not installed".into())
        })?;
    let list = lua.create_table_with_capacity(bindings.len(), 0)?;
    for (index, (name, binding)) in bindings.iter().enumerate() {
        let row = lua.create_table()?;
        row.set(1, name.as_str())?;
        row.set(2, binding.callback.clone())?;
        list.set(index + 1, row)?;
    }
    let input_state = state_name;
    let enum_value = super::enums::enum_item(lua, "UserInputState", input_state)?;
    super::scheduler::enqueue(
        lua,
        dispatcher,
        MultiValue::from_vec(vec![
            Value::Table(list),
            Value::UserData(enum_value),
            world::instance(lua, ctx, input_id)?,
        ]),
    )?;
    let _ = service;
    Ok(())
}

fn vu_capture(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "CaptureController")
}
fn vu_b1down(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "Button1Down")
}
fn vu_b1up(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "Button1Up")
}
fn vu_b2down(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "Button2Down")
}
fn vu_b2up(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "Button2Up")
}
fn vu_click1(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "ClickButton1")
}
fn vu_click2(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "ClickButton2")
}
fn vu_move(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "MoveMouse")
}
fn vu_type_key(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "TypeKey")
}
fn vu_key_down(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "SetKeyDown")
}
fn vu_key_up(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "SetKeyUp")
}
fn vu_start_recording(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "StartRecording")
}
fn vu_stop_recording(lua: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    virtual_user_method(lua, c, i, a, "StopRecording")
}
fn mouse_property(lua: &Lua, c: &WorldRef, i: &str, k: &str) -> mlua::Result<Option<Value>> {
    player_mouse_getter(lua, c, i, k)
}

pub(super) fn gamepad_slots(value: &Json) -> mlua::Result<u8> {
    gamepads::slots(value)
}

pub(super) fn refresh_gamepads(lua: &Lua,ctx: &WorldRef,slots: u8) -> mlua::Result<()> {
    gamepads::reconcile(lua,ctx,slots)
}

pub(super) fn refresh_haptics(lua: &Lua,ctx: &WorldRef) {
    gamepads::refresh(lua,ctx);
}

pub fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    super::input_screen::install(lua);
    for method in ["GetMotor","SetMotor","IsMotorSupported","IsVibrationSupported"] {
        world::register_method_closure(ctx,"HapticService",method,move |lua,ctx,_,args| {
            gamepads::haptic(lua,ctx,&args,method)
        });
    }
    for method in ["BindButton", "bindButton", "GetButton", "getButton", "UnbindButton"] {
        world::register_method_closure(ctx, "Controller", method, move |lua, _, id, args| {
            controller_method(lua, id, args, method)
        });
    }
    for (key,kind) in [("GetDeviceAcceleration","Accelerometer"),("GetDeviceGravity","Accelerometer"),("GetDeviceRotation","Gyro")] {
        world::register_method_closure(ctx,"UserInputService",key,move |lua,ctx,_,_| sensor(lua,ctx,key,kind));
    }
    drag::install(ctx);
    let mut initial = InputState {
        window_focused: ctx
            .borrow()
            .snapshot
            .get("window_focused")
            .and_then(Json::as_bool)
            .unwrap_or(true),
        ..InputState::default()
    };
    // This runtime has no implicit device probe. Treat capabilities absent
    // from the trusted host snapshot as unavailable, matching the host's
    // original_input_devices fallback instead of falling through to missing
    // replicated Instance properties.
    for key in INPUT_CAPABILITY_KEYS {
        initial.capabilities.insert(key.into(), false);
    }
    if let Some(caps) = ctx
        .borrow()
        .snapshot
        .get("input_capabilities")
        .and_then(Json::as_object)
    {
        for (key, value) in caps {
            if INPUT_CAPABILITY_KEYS.contains(&key.as_str()) {
                if let Some(enabled) = value.as_bool() {
                    initial.capabilities.insert(key.clone(), enabled);
                }
            }
        }
    }
    if initial.capabilities.get("GamepadEnabled") == Some(&true) {
        let slots = gamepads::slots(&ctx.borrow().snapshot["client_api"]["connectedGamepads"])?;
        for i in 0..8 {
            if slots & (1 << i) != 0 { initial.gamepads.insert(i,gamepads::Pad::default()); }
        }
    }
    if initial.capabilities.get("TouchEnabled") == Some(&true)
        && initial.capabilities.get("KeyboardEnabled") != Some(&true)
        && initial.capabilities.get("MouseEnabled") != Some(&true)
    {
        initial.preferred = "Touch".into();
    }
    super::styling::query::preferred(ctx, &initial.preferred);
    lua.set_app_data(InputStateRef(Rc::new(RefCell::new(initial))));
    let service = ctx.borrow().services.get("ControllerService").cloned();
    if let Some(id) = service.filter(|id| ctx.borrow().nodes.live_class_name(id) == Some("ControllerService")) {
        ensure_humanoid_controller(lua, ctx, &id)?;
    }
    let dispatcher: Function = lua
        .load(
            r#"return function(bindings, inputState, inputObject)
        for _, binding in ipairs(bindings) do
            local result = binding[2](binding[1], inputState, inputObject)
            if result == Enum.ContextActionResult.Sink then return end
        end
    end"#,
        ).set_name("=[C]")
        .eval()?;
    lua.set_app_data(ContextDispatcher(dispatcher));
    for (key, func) in [
        ("GetKeysPressed", method_keys as world::Method),
        ("GetMouseButtonsPressed", method_buttons),
        ("IsKeyDown", method_keydown),
        ("IsMouseButtonPressed", method_buttondown),
        ("GetLastInputType", method_last),
        ("GetFocusedTextBox", method_focused),
        ("GetMouseLocation", method_location),
        ("GetMouseDelta", method_delta),
    ] {
        world::register_method(ctx, "UserInputService", key, func);
    }
    for key in [
        "GetSupportedGamepadKeyCodes",
        "IsNavigationGamepad",
        "SetNavigationGamepad",
        "GetGamepadState",
        "GetConnectedGamepads",
        "GetNavigationGamepads",
        "GetGamepadConnected",
        "GamepadSupports",
        "IsGamepadButtonDown",
    ] {
        world::register_method_closure(ctx, "UserInputService", key, move |lua, ctx, id, args| {
            input_method(lua, ctx, id, args, key)
        });
    }
    for (name, func) in [
        ("BindAction", cas_bind as world::Method),
        ("BindActionAtPriority", cas_bind_priority),
        ("BindActionToInputTypes", cas_bind_types),
        ("UnbindAction", cas_unbind),
        ("UnbindAllActions", cas_unbind_all),
        ("GetBoundActionInfo", cas_info),
        ("GetAllBoundActionInfo", cas_all_info),
        ("GetButton", cas_button),
        ("SetDescription", cas_description),
        ("SetTitle", cas_title),
        ("SetImage", cas_image),
        ("SetPosition", cas_position),
    ] {
        world::register_method(ctx, "ContextActionService", name, func);
    }
    for (name, func) in [
        (
            "RegisterComputerCameraMovementMode",
            register_computer_camera_mode as world::Method,
        ),
        (
            "ClearComputerCameraMovementModes",
            clear_computer_camera_modes,
        ),
        (
            "GetRegisteredComputerCameraMovementModes",
            get_computer_camera_modes,
        ),
        ("RegisterComputerMovementMode", register_computer_mode),
        ("ClearComputerMovementModes", clear_computer_modes),
        ("GetRegisteredComputerMovementModes", get_computer_modes),
        (
            "RegisterTouchCameraMovementMode",
            register_touch_camera_mode,
        ),
        ("ClearTouchCameraMovementModes", clear_touch_camera_modes),
        (
            "GetRegisteredTouchCameraMovementModes",
            get_touch_camera_modes,
        ),
        ("RegisterTouchMovementMode", register_touch_mode),
        ("ClearTouchMovementModes", clear_touch_modes),
        ("GetRegisteredTouchMovementModes", get_touch_modes),
    ] {
        world::register_method(ctx, "PlayerScripts", name, func);
    }
    for (name, func) in [
        ("SendKeyEvent", vim_key as world::Method),
        ("SendMouseButtonEvent", vim_button),
        ("SendMouseMoveEvent", vim_move),
        ("SendMouseMoveDeltaEvent", vim_move_delta),
        ("SendMouseWheelEvent", vim_wheel),
        ("SendTouchEvent", vim_touch),
        ("SendTextInputCharacterEvent", vim_text),
    ] {
        world::register_method(ctx, "VirtualInputManager", name, func);
    }
    for (name, func) in [
        ("CaptureController", vu_capture as world::Method),
        ("Button1Down", vu_b1down),
        ("Button1Up", vu_b1up),
        ("Button2Down", vu_b2down),
        ("Button2Up", vu_b2up),
        ("ClickButton1", vu_click1),
        ("ClickButton2", vu_click2),
        ("MoveMouse", vu_move),
        ("TypeKey", vu_type_key),
        ("SetKeyDown", vu_key_down),
        ("SetKeyUp", vu_key_up),
        ("StartRecording", vu_start_recording),
        ("StopRecording", vu_stop_recording),
    ] {
        world::register_method(ctx, "VirtualUser", name, func);
    }
    for key in [
        "Hit",
        "hit",
        "Target",
        "target",
        "Origin",
        "UnitRay",
        "TargetSurface",
        "X",
        "Y",
        "ViewSizeX",
        "ViewSizeY",
    ] {
        world::register_keyed_getter(ctx, key, mouse_property);
    }
    for (name, func) in [
        ("StartRecording", vim_record_start as world::Method),
        ("StopRecording", vim_record_stop),
        ("StartPlayingJSON", vim_record_play_json),
        ("StartPlaying", vim_record_play),
        ("StopPlaying", vim_record_stop_playing),
        ("Dump", vim_record_dump),
    ] {
        world::register_method(ctx, "VirtualInputManager", name, func);
    }
    world::register_keyed_getter(ctx, "AdditionalLuaState", additional_state_getter);
    world::register_setter(ctx, "AdditionalLuaState", additional_state_setter);
    for key in [
        "PreferredInput",
        "LastInputType",
        "TouchEnabled",
        "KeyboardEnabled",
        "MouseEnabled",
        "GamepadEnabled",
        "AccelerometerEnabled",
        "GyroscopeEnabled",
        "VREnabled",
        "MouseBehavior",
        "MouseIconEnabled",
        "MouseDeltaSensitivity",
    ] {
        world::register_keyed_getter(ctx, key, getter);
    }
    world::register_setter(ctx, "MouseBehavior", set_mouse_behavior);
    world::register_setter(ctx, "MouseIconEnabled", set_mouse_icon_enabled);
    world::register_setter(ctx, "MouseDeltaSensitivity", set_mouse_sensitivity);
    world::register_method(ctx, "InputObject", "IsModifierKeyDown", modifier_down);
    world::register_class_keyed_getter(ctx, "InputObject", "KeyCode", input_getter);
    world::register_setter(ctx, "KeyCode", input_set_key);
    world::register_class_keyed_getter(ctx, "InputObject", "UserInputType", input_getter);
    world::register_setter(ctx, "UserInputType", input_set_type);
    world::register_class_keyed_getter(ctx, "InputObject", "UserInputState", input_getter);
    world::register_setter(ctx, "UserInputState", input_set_state);
    world::register_class_keyed_getter(ctx, "InputObject", "Position", input_getter);
    world::register_setter(ctx, "Position", input_set_position);
    world::register_class_keyed_getter(ctx, "InputObject", "Delta", input_getter);
    world::register_setter(ctx, "Delta", input_set_delta);
    install_executor_input(lua, ctx)?;
    Ok(())
}

fn resolve_virtual_key_name(lua: &Lua, value: Value) -> mlua::Result<String> {
    match value {
        Value::UserData(_) => {
            let encoded = super::values::to_json(lua, &value)?;
            let kind = encoded
                .get("$enum")
                .and_then(|v| v.get("type"))
                .and_then(Json::as_str);
            let name = encoded
                .get("$enum")
                .and_then(|v| v.get("name"))
                .and_then(Json::as_str);
            if kind == Some("KeyCode") {
                if let Some(name) = name.filter(|v| *v != "None" && *v != "Unknown") {
                    return Ok(name.to_owned());
                }
            }
            Err(mlua::Error::RuntimeError(
                "expected a valid KeyCode EnumItem or virtual key code".into(),
            ))
        }
        Value::String(s) => {
            let name = s.to_str()?.to_owned();
            if name.is_empty() || name == "None" || name == "Unknown" {
                return Err(mlua::Error::RuntimeError("invalid KeyCode name".into()));
            }
            super::enums::enum_item(lua, "KeyCode", &name)?;
            Ok(name)
        }
        Value::Integer(n) => virtual_key_code_name(lua, n),
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 => virtual_key_code_name(lua, n as i64),
        _ => Err(mlua::Error::RuntimeError(
            "expected a KeyCode EnumItem, key name, or integer virtual key code".into(),
        )),
    }
}

fn virtual_key_code_name(lua: &Lua, code: i64) -> mlua::Result<String> {
    const DIGITS: [&str; 10] = [
        "Zero", "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine",
    ];
    const NUMPAD: [&str; 10] = [
        "KeypadZero",
        "KeypadOne",
        "KeypadTwo",
        "KeypadThree",
        "KeypadFour",
        "KeypadFive",
        "KeypadSix",
        "KeypadSeven",
        "KeypadEight",
        "KeypadNine",
    ];
    let mapped: Option<String> = match code {
        0x08 => Some("Backspace".into()),
        0x09 => Some("Tab".into()),
        0x0C => Some("Clear".into()),
        0x0D => Some("Return".into()),
        0x10 | 0xA0 | 304 => Some("LeftShift".into()),
        0xA1 | 303 => Some("RightShift".into()),
        0x11 | 0xA2 | 306 => Some("LeftControl".into()),
        0xA3 | 305 => Some("RightControl".into()),
        0x12 | 0xA4 | 308 => Some("LeftAlt".into()),
        0xA5 | 307 => Some("RightAlt".into()),
        0x13 => Some("Pause".into()),
        0x14 | 301 => Some("CapsLock".into()),
        0x1B => Some("Escape".into()),
        0x20 => Some("Space".into()),
        0x21 | 280 => Some("PageUp".into()),
        0x22 | 281 => Some("PageDown".into()),
        0x23 | 279 => Some("End".into()),
        0x24 | 278 => Some("Home".into()),
        0x25 | 276 => Some("Left".into()),
        0x26 | 273 => Some("Up".into()),
        0x27 | 275 => Some("Right".into()),
        0x28 | 274 => Some("Down".into()),
        0x2D | 277 => Some("Insert".into()),
        0x2E | 127 => Some("Delete".into()),
        0x30..=0x39 => Some(DIGITS[(code - 0x30) as usize].into()),
        0x41..=0x5A => Some(((b'A' + (code - 0x41) as u8) as char).to_string()),
        97..=122 => Some(((b'A' + (code - 97) as u8) as char).to_string()),
        0x60..=0x69 => Some(NUMPAD[(code - 0x60) as usize].into()),
        256..=265 => Some(NUMPAD[(code - 256) as usize].into()),
        0x70..=0x7E => Some(format!("F{}", code - 0x70 + 1)),
        282..=296 => Some(format!("F{}", code - 282 + 1)),
        0x90 | 300 => Some("NumLock".into()),
        0x91 | 302 => Some("ScrollLock".into()),
        0xBA | 59 => Some("Semicolon".into()),
        0xBB | 61 => Some("Equals".into()),
        0xBC | 44 => Some("Comma".into()),
        0xBD => Some("Minus".into()),
        0xBE => Some("Period".into()),
        0xBF | 47 => Some("Slash".into()),
        0xC0 => Some("Backquote".into()),
        0xDB | 91 => Some("LeftBracket".into()),
        0xDC | 92 => Some("BackSlash".into()),
        0xDD | 93 => Some("RightBracket".into()),
        0xDE => Some("Quote".into()),
        _ => None,
    };
    let name = mapped.ok_or_else(|| {
        mlua::Error::RuntimeError(format!("unsupported virtual key code: {code}"))
    })?;
    super::enums::enum_item(lua, "KeyCode", &name)?;
    Ok(name)
}

fn executor_mouse_button(lua: &Lua, ctx: &WorldRef, button: i64, down: bool) -> mlua::Result<()> {
    let input_type = format!("MouseButton{}", button + 1);
    let (held, stored) = {
        let s = state(lua)?;
        let s = s.borrow();
        (s.contacts.contains_key(&input_type), s.mouse)
    };
    if down == held {
        return Ok(());
    }
    screen_mouse_button(lua, ctx, button, down, [stored[0] as f64, stored[1] as f64])
}

/// A mouse button at window point `at` (GetMouseLocation space), as the real
/// client handles a click there: the GUI under it sees it first
/// (input_screen.rs). Executor mouse functions; keeps them synthetic.
fn screen_mouse_button(lua: &Lua, ctx: &WorldRef, button: i64, down: bool, at: [f64; 2]) -> mlua::Result<()> {
    state(lua)?.borrow_mut().mouse = [at[0] as f32, at[1] as f32];
    refresh_mouse_pick(lua, ctx);
    let [ix, iy] = super::input_screen::inset(ctx);
    let payload = json!({"screen": true, "events": [{
        "phase": if down { "begin" } else { "end" },
        "input_type": format!("MouseButton{}", button + 1),
        "position": [at[0] - ix, at[1] - iy, 0.],
        "delta": [0., 0., 0.],
        "mouse_location": at,
    }]});
    virtual_action(lua, ctx, &payload)
}

fn executor_mouse_move(lua: &Lua, ctx: &WorldRef, x: f64, y: f64, relative: bool) -> mlua::Result<()> {
    if !x.is_finite() || !y.is_finite() {
        return Err(mlua::Error::RuntimeError(
            "mouse coordinates must be finite numbers".into(),
        ));
    }
    let stored = state(lua)?.borrow().mouse;
    let (px, py, dx, dy) = if relative {
        (stored[0] as f64 + x, stored[1] as f64 + y, x, y)
    } else {
        (x, y, x - stored[0] as f64, y - stored[1] as f64)
    };
    if px.abs() > 1_000_000.0 || py.abs() > 1_000_000.0 || dx.abs() > 1_000_000.0 || dy.abs() > 1_000_000.0 {
        return Err(mlua::Error::RuntimeError(
            "mouse coordinates exceed runtime bounds".into(),
        ));
    }
    // The cursor stays in the window, on a whole pixel, as the system cursor
    // a real executor moves does.
    let [width, height] = super::input_screen::viewport(ctx);
    let (px, py) = (px.round().clamp(0., (width - 1.).max(0.)), py.round().clamp(0., (height - 1.).max(0.)));
    let (dx, dy) = (px - stored[0] as f64, py - stored[1] as f64);
    state(lua)?.borrow_mut().mouse = [px as f32, py as f32];
    refresh_mouse_pick(lua, ctx);
    // Window coordinates, like a real executor's: InputObject.Position and
    // PlayerMouse.X/Y are those less GuiService:GetGuiInset().
    let [ix, iy] = super::input_screen::inset(ctx);
    let payload = json!({"screen": true, "events":[{
        "phase":"change",
        "input_type":"MouseMovement",
        "position":[px - ix, py - iy, 0.0],
        "delta":[dx, dy, 0.0],
        "mouse_location":[px, py],
    }]});
    virtual_action(lua, ctx, &payload)
}

fn install_executor_input(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let globals = lua.globals();

    let is_active = lua.create_function(|lua, ()| Ok(state(lua)?.borrow().window_focused))?;
    super::closures::mark_executor_closure(lua, &is_active)?;
    globals.set("isrbxactive", is_active.clone())?;
    globals.set("isgameactive", is_active.clone())?;
    globals.set("iswindowactive", is_active)?;

    for (name, button, mode) in [
        ("mouse1press", 0i64, 0u8),
        ("mouse1release", 0, 1),
        ("mouse1click", 0, 2),
        ("mouse2press", 1, 0),
        ("mouse2release", 1, 1),
        ("mouse2click", 1, 2),
    ] {
        let weak = Rc::downgrade(ctx);
        let func = lua.create_function(move |lua, ()| {
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            match mode {
                0 => executor_mouse_button(lua, &ctx, button, true)?,
                1 => executor_mouse_button(lua, &ctx, button, false)?,
                _ => {
                    executor_mouse_button(lua, &ctx, button, true)?;
                    executor_mouse_button(lua, &ctx, button, false)?;
                    if button == 0 {
                        // The release clicked any ClickDetector under the cursor.
                        fire_prompt_under_cursor(lua, &ctx, false)?;
                    }
                }
            }
            Ok(())
        })?;
        super::closures::mark_executor_closure(lua, &func)?;
        globals.set(name, func)?;
    }

    for (name, relative) in [("mousemoveabs", false), ("mousemoverel", true)] {
        let weak = Rc::downgrade(ctx);
        let func = lua.create_function(move |lua, (x, y): (f64, f64)| {
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            executor_mouse_move(lua, &ctx, x, y, relative)
        })?;
        super::closures::mark_executor_closure(lua, &func)?;
        globals.set(name, func)?;
    }

    {
        let weak = Rc::downgrade(ctx);
        let scroll = lua.create_function(move |lua, px: f64| {
            if !px.is_finite() {
                return Err(mlua::Error::RuntimeError(
                    "mousescroll delta must be a finite number".into(),
                ));
            }
            if px == 0.0 {
                return Ok(());
            }
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            let stored = state(lua)?.borrow().mouse;
            let step = if px > 0.0 { 1.0 } else { -1.0 };
            let [ix, iy] = super::input_screen::inset(&ctx);
            let at = [stored[0] as f64 - ix, stored[1] as f64 - iy];
            // Over the GUI the object under the cursor scrolls, as on a real client.
            if let Some(target) = super::input_screen::wheel_target(&ctx, at) {
                let wheel = json!({"kind":"wheel","id":target,"delta":[0.0, -40.0 * step],
                    "position":[at[0], at[1]],"mouse_location":[stored[0] as f64, stored[1] as f64],"steps":step as i64});
                return with_synthetic_capabilities(lua, || scroll_action(lua, &ctx, &wheel));
            }
            let payload = json!({"screen": true, "events":[{
                "phase":"change",
                "input_type":"MouseWheel",
                "position":[at[0], at[1], step],
                "delta":[0.0, 0.0, step],
                "mouse_location":[stored[0] as f64, stored[1] as f64],
            }]});
            virtual_action(lua, &ctx, &payload)
        })?;
        super::closures::mark_executor_closure(lua, &scroll)?;
        globals.set("mousescroll", scroll)?;
    }

    for (name, down) in [("keypress", true), ("keyrelease", false)] {
        let weak = Rc::downgrade(ctx);
        let func = lua.create_function(move |lua, key: Value| {
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            let key_name = resolve_virtual_key_name(lua, key)?;
            let identity = format!("key:{key_name}");
            let held = state(lua)?.borrow().contacts.contains_key(&identity);
            if down == held {
                return Ok(());
            }
            let payload = json!({"events":[{
                "phase": if down { "begin" } else { "end" },
                "input_type": "Keyboard",
                "key_code": key_name,
            }]});
            virtual_action(lua, &ctx, &payload)
        })?;
        super::closures::mark_executor_closure(lua, &func)?;
        globals.set(name, func)?;
    }

    // keyclick (alias keytap): a press and its release, as keypress then keyrelease.
    for name in ["keyclick", "keytap"] {
        let weak = Rc::downgrade(ctx);
        let func = lua.create_function(move |lua, key: Value| {
            let ctx = weak
                .upgrade()
                .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
            let key_name = resolve_virtual_key_name(lua, key)?;
            let held = state(lua)?.borrow().contacts.contains_key(&format!("key:{key_name}"));
            for phase in ["begin", "end"] {
                if phase == "begin" && held {
                    continue;
                }
                let event = json!({"phase":phase,"input_type":"Keyboard","key_code":key_name});
                virtual_action(lua, &ctx, &json!({"events":[event]}))?;
            }
            Ok(())
        })?;
        super::closures::mark_executor_closure(lua, &func)?;
        globals.set(name, func)?;
    }

    let is_key_down = lua.create_function(|lua, key: Value| {
        let key_name = resolve_virtual_key_name(lua, key)?;
        let identity = format!("key:{key_name}");
        Ok(state(lua)?.borrow().contacts.contains_key(&identity))
    })?;
    super::closures::mark_executor_closure(lua, &is_key_down)?;
    globals.set("iskeydown", is_key_down)?;
    Ok(())
}

fn input_getter(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Option<Value>> {
    get_input(lua, ctx, id, key)
}
fn set_mouse_behavior(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    setter(lua, ctx, id, value, "MouseBehavior")
}
fn set_mouse_icon_enabled(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    setter(lua, ctx, id, value, "MouseIconEnabled")
}
fn set_mouse_sensitivity(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    setter(lua, ctx, id, value, "MouseDeltaSensitivity")
}
fn input_set_key(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    set_input(lua, ctx, id, value, "KeyCode")
}
fn input_set_type(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    set_input(lua, ctx, id, value, "UserInputType")
}
fn input_set_state(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    set_input(lua, ctx, id, value, "UserInputState")
}
fn input_set_position(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    set_input(lua, ctx, id, value, "Position")
}
fn input_set_delta(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    set_input(lua, ctx, id, value, "Delta")
}

/// Whether this client reports a touch screen (UserInputService.TouchEnabled).
pub fn touch_enabled(lua: &Lua) -> bool {
    state(lua)
        .ok()
        .and_then(|s| s.borrow().capabilities.get("TouchEnabled").copied())
        .unwrap_or(false)
}

/// Update device availability from a trusted local host capability snapshot.
pub fn update_capabilities(lua: &Lua, patch: &Json) -> mlua::Result<()> {
    let object = patch.as_object().filter(|o| o.len() <= 7).ok_or_else(|| {
        mlua::Error::RuntimeError("input capabilities must be a bounded object".into())
    })?;
    for (key, value) in object {
        if !INPUT_CAPABILITY_KEYS.contains(&key.as_str()) || !value.is_boolean() {
            return Err(mlua::Error::RuntimeError(
                "invalid local input capability".into(),
            ));
        }
    }
    let current = state(lua)?;
    let mut current = current.borrow_mut();
    let mut changed = Vec::new();
    for (key, value) in object {
        let next = value.as_bool().unwrap();
        if current.capabilities.get(key) != Some(&next) {
            current.capabilities.insert(key.clone(), next);
            changed.push(key.as_str());
        }
    }
    let disconnect = object.get("GamepadEnabled") == Some(&Json::Bool(false))
        && !current.gamepads.is_empty();
    drop(current);
    let disabled=|device:&str|object.get(device)==Some(&Json::Bool(false));
    if changed.is_empty() && !disconnect && !["TouchEnabled","KeyboardEnabled","MouseEnabled"].into_iter().any(disabled) {
        return Ok(());
    }
    let Some(ctx) = lua.app_data_ref::<std::rc::Weak<RefCell<world::World>>>()
        .and_then(|weak| weak.upgrade()) else {
        return Ok(());
    };
    let Some(service) = ctx.borrow().services.get("UserInputService").cloned() else {
        return Ok(());
    };
    cancel_devices(lua,&ctx,disabled,None,true)?;
    if disconnect {
        gamepads::disconnect_all(lua, &ctx, &service)?;
    } else if changed.contains(&"GamepadEnabled") && !disabled("GamepadEnabled") {
        let slots = ctx.borrow().snapshot["client_api"].get("connectedGamepads")
            .map(gamepads::slots).transpose()?;
        if let Some(mask) = slots { gamepads::reconcile(lua,&ctx,mask)?; }
    }
    for key in changed {
        world::emit_property_changed_direct(lua, &ctx, &service, key)?;
    }
    Ok(())
}

// Reuse a stable InputObject per sensor. No desktop sensor is polled.
fn sensor(lua:&Lua,ctx:&WorldRef,key:&str,kind:&str)->mlua::Result<MultiValue>{
    let id=format!("__sensor_{key}");
    let sample=ctx.borrow().snapshot["client_api"]["sensors"][key].clone();
    let vector=|name:&str| -> mlua::Result<Json> {
        let Some(v)=sample.get(name) else{return Ok(json!({"$vector3":[0,0,0]}))};
        check_vector(v,3,name)?;
        Ok(json!({"$vector3":v}))
    };
    let props=json!({
        "UserInputType":enum_json_lua(lua,"UserInputType",kind)?,
        "UserInputState":enum_json_lua(lua,"UserInputState","Change")?,
        "KeyCode":enum_json_lua(lua,"KeyCode","None")?,
        "Position":vector("position")?,"Delta":vector("delta")?
    });
    let mut w=ctx.borrow_mut();
    if let Some(node)=w.nodes.get_mut(&id) {
        if node.class_name!="InputObject" || node.server_owned {return Err(mlua::Error::runtime("Input object unavailable"))}
        node.properties=props.as_object().cloned().unwrap_or_default().into();
    } else {
        w.nodes.insert(id.clone(),Node{
            id:id.clone(),class_name:"InputObject".into(),name:"InputObject".into(),
            parent:None,destroyed:false,parent_locked:true,server_owned:false,received_creation_complete:false,
            attributes_known:true,collection_tags_known:true,projected:None,
            data:world::NodeData{properties:props.as_object().cloned().unwrap_or_default().into(),local_overrides:Default::default(),
                attributes:Default::default(),revisions:Default::default(),local_revision:0,collection_tags:Default::default()}.pack(),
        });
    }
    drop(w);
    let mut result=MultiValue::from_vec(vec![world::instance(lua,ctx,&id)?]);
    if kind=="Gyro"{
        let cf=if let Some(raw)=sample.get("rotation"){super::movement::cframe_from_json_lenient(raw)?}
            else{super::cframe::CFrameValue::new([0.;3],super::cframe::IDENTITY_ROT)};
        result.push_back(Value::UserData(super::cframe::new_userdata(lua,cf)?));
    }
    Ok(result)
}
