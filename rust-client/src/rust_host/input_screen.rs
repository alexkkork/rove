//! Mouse input at a point of the screen (features wave A, world-input): what a
//! real 0.751 client does when a mouse button goes down or up at a point, or the
//! cursor moves there. The GUI under the point sees it first and may sink it;
//! PlayerMouse, ClickDetectors and the equipped Tool see what the GUI didn't;
//! UserInputService fires last, its gameProcessedEvent saying whether the GUI
//! sank it. Used by the app's live input (live_ops/input.rs), the executor's
//! mouse functions and VirtualInputManager-like calls; batches opt in with
//! `"screen": true` (input.rs `dispatch_batch`), so the older UI preview, which
//! clicks GUI objects by id, is unchanged.
//!
//! Coordinates: `position` is the GuiObject space (AbsolutePosition,
//! InputObject.Position, PlayerMouse.X/Y, GetGuiObjectsAtPosition), the window
//! less GuiService:GetGuiInset(); GetMouseLocation and the x, y of the GuiObject
//! mouse signals (MouseEnter, MouseButton1Down...) are window coordinates.
//!
//! Order and coordinates read on a real 0.751 client (Crossroads, 26 Dec 2026,
//! VirtualInputManager SendMouseMoveEvent/SendMouseButtonEvent at window
//! coordinates, inset 0,58; signals recorded in firing order):
//! - press on a TextButton: MouseButton1Down(window x, y), its InputBegan
//!   (Position in GuiObject space), UserInputService.InputBegan (true); no
//!   PlayerMouse.Button1Down;
//! - release over it: MouseButton1Click, MouseButton1Up, Activated(input, 0),
//!   its InputEnded, UserInputService.InputEnded (true);
//! - a Frame with Active false under the cursor gets InputBegan and lets the
//!   press through (PlayerMouse.Button1Down, then InputBegan false); with
//!   Active true it sinks it (InputBegan, InputEnded; no PlayerMouse event);
//! - off the GUI: PlayerMouse.Button1Down then InputBegan (false), and
//!   PlayerMouse.Button1Up then InputEnded (false);
//! - pressed on the button and released away from it: the button's InputEnded,
//!   PlayerMouse.Button1Up, InputEnded (false), and no click;
//! - right button on the button: its InputBegan/InputEnded, gameProcessed true;
//! - the cursor entering the button: MouseEnter, its InputBegan with the
//!   MouseMovement input, then UserInputService.InputChanged, gameProcessed
//!   true while over an object that sinks input; leaving: MouseLeave, its
//!   InputEnded, InputChanged (false).
//!
//! ClickDetectors (within their MaxActivationDistance, on the part under the
//! cursor or an ancestor): the cursor reaching one is MouseHoverEnter and
//! leaving it MouseHoverLeave, each sent to the server once as it changes (a
//! real client's hover reaches the server, see `fireclickdetector`), so a
//! click always follows its hover; a left press and release on the same part
//! is MouseClick, a right one RightMouseClick (not after a right-button drag,
//! which turns the camera).
use super::world::{self, WorldRef};
use mlua::{Lua, MultiValue, Value};
use serde_json::{json, Value as Json};
use std::cell::RefCell;
use std::time::{Duration, Instant};

/// A second click on the same button this soon counts up Activated's clickCount.
const MULTI_CLICK: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Press {
    /// Got InputBegan: they get InputEnded on release, wherever it is.
    objects: Vec<String>,
    /// The GuiButton pressed: clicked if released over it.
    button: Option<String>,
    sunk: bool,
    /// The part under the cursor at the press (a ClickDetector click needs
    /// the release on the same one).
    part: Option<String>,
    tool: Option<String>,
    /// The cursor moved while the button was down (a drag, such as a camera
    /// turn with the right button, not a click).
    dragged: bool,
}

#[derive(Default)]
struct Screen {
    /// Objects under the cursor, topmost first, down to the first one that
    /// sinks input.
    hover: Vec<String>,
    presses: [Option<Press>; 3],
    last_click: Option<(String, Instant, i64)>,
    /// The ClickDetector the cursor is over (within its reach): a real client
    /// tells the server MouseHoverEnter and MouseHoverLeave as that changes,
    /// so a click on one always follows its hover.
    detector: Option<String>,
}

struct ScreenRef(RefCell<Screen>);

fn with_screen<R>(lua: &Lua, f: impl FnOnce(&mut Screen) -> R) -> R {
    if lua.app_data_ref::<ScreenRef>().is_none() {
        lua.set_app_data(ScreenRef(RefCell::new(Screen::default())));
    }
    let screen = lua.app_data_ref::<ScreenRef>().expect("screen input state");
    let mut screen = screen.0.borrow_mut();
    f(&mut screen)
}

/// GuiService:GetGuiInset()'s top left: window = GuiObject space + this.
pub fn inset(ctx: &WorldRef) -> [f64; 2] {
    super::gui::screen_metrics(ctx).0
}

/// The display size (ui_display, else Roblox's 1920x1080 desktop default).
pub fn viewport(ctx: &WorldRef) -> [f64; 2] {
    super::gui::screen_metrics(ctx).1
}

/// Whether a GUI object takes the input at its point instead of passing it on.
fn sinks(ctx: &WorldRef, id: &str) -> bool {
    world::is_a(ctx, id, "GuiButton")
        || world::is_a(ctx, id, "TextBox")
        || world::get_property(ctx, id, "Active").ok().and_then(|v| v.as_bool()) == Some(true)
}

/// The GUI objects at `point` (GuiObject space) that see input there: topmost
/// first, down to and including the first that sinks it; with that one.
pub fn under(ctx: &WorldRef, point: [f64; 2]) -> (Vec<String>, Option<String>) {
    let mut out = Vec::new();
    for id in super::gui::objects_at_point(ctx, point) {
        if !world::is_a(ctx, &id, "GuiObject") {
            continue;
        }
        let sink = sinks(ctx, &id);
        out.push(id);
        if sink {
            let sinker = out.last().cloned();
            return (out, sinker);
        }
    }
    (out, None)
}

/// What a click at `point` would reach, for the app: the GUI object that
/// takes it, or "world" (with the part under the cursor) or "none".
pub fn describe(ctx: &WorldRef, id: &str) -> Json {
    let text = world::get_property(ctx, id, "Text").ok().filter(Json::is_string);
    let mut out = json!({
        "kind": "gui",
        "id": id,
        "class": ctx.borrow().nodes.class_name(id).unwrap_or_default(),
        "name": ctx.borrow().nodes.header_name(id).map(|n| n.into_owned()).unwrap_or_default(),
    });
    if let Some(text) = text {
        let text = text.as_str().unwrap_or_default();
        out["text"] = json!(text.chars().take(200).collect::<String>());
    }
    out
}

fn button_ready(ctx: &WorldRef, id: &str) -> bool {
    world::is_a(ctx, id, "GuiButton")
        && super::gui::is_visible(ctx, id)
        && super::gui::interactable(ctx, id)
        && ctx.borrow().nodes.is_live(id)
}

fn fire(lua: &Lua, ctx: &WorldRef, id: &str, name: &str, args: Vec<Value>) -> mlua::Result<()> {
    if ctx.borrow().nodes.is_live(id) {
        super::signals::fire(lua, ctx, id, name, MultiValue::from_vec(args))?;
    }
    Ok(())
}

fn xy(point: [f64; 2]) -> Vec<Value> {
    vec![Value::Number(point[0]), Value::Number(point[1])]
}

fn player_mice(ctx: &WorldRef) -> Vec<String> {
    ctx.borrow().nodes.live_class_ids("PlayerMouse").into_iter().map(str::to_owned).collect()
}

fn local_character(ctx: &WorldRef) -> Option<String> {
    let player = ctx.borrow().snapshot.get("local_player").and_then(Json::as_str).map(str::to_owned)?;
    world::get_property(ctx, &player, "Character").ok()?["$ref"].as_str().map(str::to_owned)
}

/// The Tool the local character holds, if it can be activated by a click.
fn equipped_tool(ctx: &WorldRef) -> Option<String> {
    let character = local_character(ctx)?;
    world::children(ctx, &character).into_iter().find(|child| {
        world::is_a(ctx, child, "Tool")
            && world::get_property(ctx, child, "ManualActivationOnly").ok().and_then(|v| v.as_bool()) != Some(true)
    })
}

fn call_method(lua: &Lua, ctx: &WorldRef, class: &str, id: &str, name: &str) -> mlua::Result<()> {
    let method = ctx.borrow().methods.get(&(class, name)).cloned();
    if let Some(method) = method {
        method(lua, ctx, id, MultiValue::new())?;
    }
    Ok(())
}

/// The ClickDetector a click on `part` reaches (on it or up to eight
/// ancestors), within its MaxActivationDistance of the local character.
fn detector_for(ctx: &WorldRef, part: &str) -> Option<String> {
    let reference = local_character(ctx)
        .and_then(|c| world::children(ctx, &c).into_iter().find(|p| {
            ctx.borrow().nodes.header_name(p).as_deref() == Some("HumanoidRootPart")
        }))
        .and_then(|root| position_of(ctx, &root));
    let mut current = Some(part.to_owned());
    for _ in 0..9 {
        let node = current?;
        if let Some(detector) = world::children(ctx, &node).into_iter().find(|c| world::is_a(ctx, c, "ClickDetector")) {
            let reach = world::get_property(ctx, &detector, "MaxActivationDistance").ok().and_then(|v| v.as_f64()).unwrap_or(32.);
            // A detector in a Model is reached through the part clicked: that
            // part's distance counts (never no distance check at all, which
            // would send the server a click a real client couldn't make).
            let at = position_of(ctx, &node).or_else(|| position_of(ctx, part));
            let close = match (reference, at) {
                (Some(a), Some(b)) => ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt() <= reach,
                _ => true,
            };
            return close.then_some(detector);
        }
        current = ctx.borrow().nodes.parent(&node).flatten();
    }
    None
}

fn position_of(ctx: &WorldRef, id: &str) -> Option<[f64; 3]> {
    if !world::is_a(ctx, id, "BasePart") {
        return None;
    }
    let frame = super::geometry::current_part_frame(&ctx.borrow(), id, false).ok()?;
    Some(frame.position)
}

/// The cursor is now over `part` (None: the sky, or a GUI object that takes
/// the input): MouseHoverLeave for the ClickDetector it left, then
/// MouseHoverEnter for the one it reached, each once, as a real client sends
/// them while the mouse moves.
fn hover_detector(lua: &Lua, ctx: &WorldRef, part: Option<&str>) -> mlua::Result<()> {
    let next = part.and_then(|part| detector_for(ctx, part));
    let previous = with_screen(lua, |screen| {
        if screen.detector == next {
            None
        } else {
            Some(std::mem::replace(&mut screen.detector, next.clone()))
        }
    });
    let Some(previous) = previous else { return Ok(()) };
    if let Some(left) = previous.filter(|id| ctx.borrow().nodes.is_live(id)) {
        super::interactions::local_detector_action(lua, ctx, &left, "MouseHoverLeave")?;
    }
    if let Some(entered) = next {
        super::interactions::local_detector_action(lua, ctx, &entered, "MouseHoverEnter")?;
    }
    Ok(())
}

fn button_number(input_type: &str) -> Option<usize> {
    match input_type {
        "MouseButton1" => Some(0),
        "MouseButton2" => Some(1),
        "MouseButton3" => Some(2),
        _ => None,
    }
}

/// One mouse event of a screen batch, before UserInputService sees it:
/// fires what the GUI, PlayerMouse, ClickDetectors and the Tool fire first and
/// answers whether the GUI sank it (the event's gameProcessedEvent).
/// `input` is the event's InputObject; `pick` resolves the part under the
/// cursor (Mouse.Target), only asked for when the GUI didn't sink a press.
pub(super) fn route(
    lua: &Lua,
    ctx: &WorldRef,
    input_type: &str,
    state: &str,
    input: &str,
    event: &Json,
    pick: &dyn Fn() -> Option<String>,
) -> mlua::Result<Option<bool>> {
    let point = match event.get("position").and_then(Json::as_array) {
        Some(p) if p.len() >= 2 => [p[0].as_f64().unwrap_or(0.), p[1].as_f64().unwrap_or(0.)],
        _ => return Ok(None),
    };
    let window = {
        let [ix, iy] = inset(ctx);
        [point[0] + ix, point[1] + iy]
    };
    if let Some(button) = button_number(input_type) {
        return match state {
            "Begin" => press(lua, ctx, button, input, point, window, pick).map(Some),
            "End" | "Cancel" => release(lua, ctx, button, input, point, window, state == "Cancel", pick).map(Some),
            _ => Ok(None),
        };
    }
    match input_type {
        "MouseMovement" => moved(lua, ctx, input, point, window, pick).map(Some),
        "MouseWheel" => wheel(lua, ctx, event, point).map(Some),
        _ => Ok(None),
    }
}

fn press(
    lua: &Lua,
    ctx: &WorldRef,
    button: usize,
    input: &str,
    point: [f64; 2],
    window: [f64; 2],
    pick: &dyn Fn() -> Option<String>,
) -> mlua::Result<bool> {
    let (objects, sink) = under(ctx, point);
    let sunk = sink.is_some();
    let pressed = sink.clone().filter(|id| button < 2 && button_ready(ctx, id));
    if let Some(id) = pressed.as_deref() {
        if button == 0 {
            super::gui::interaction::press(lua, ctx, id, true)?;
        }
        fire(lua, ctx, id, if button == 0 { "MouseButton1Down" } else { "MouseButton2Down" }, xy(window))?;
    }
    let input_value = world::instance(lua, ctx, input)?;
    for id in &objects {
        fire(lua, ctx, id, "InputBegan", vec![input_value.clone()])?;
    }
    if button == 0 {
        // A click in a TextBox focuses it; anywhere else lets go of the focused one.
        match sink.as_deref() {
            Some(id) if world::is_a(ctx, id, "TextBox") => super::input::focus_textbox(lua, ctx, id)?,
            _ => super::input::blur_textbox(lua, ctx)?,
        }
    }
    let mut record = Press { objects, button: pressed, sunk, ..Press::default() };
    if !sunk {
        if button < 2 {
            // The hover a real client has already sent by now (the cursor's
            // part, as of this frame), then the press on that part.
            record.part = pick();
            hover_detector(lua, ctx, record.part.as_deref())?;
        }
        let name = match button {
            0 => Some("Button1Down"),
            1 => Some("Button2Down"),
            _ => None,
        };
        if let Some(name) = name {
            for mouse in player_mice(ctx) {
                fire(lua, ctx, &mouse, name, Vec::new())?;
            }
        }
        if button == 0 {
            if let Some(tool) = equipped_tool(ctx) {
                call_method(lua, ctx, "Tool", &tool, "Activate")?;
                record.tool = Some(tool);
            }
        }
    }
    with_screen(lua, |screen| screen.presses[button] = Some(record));
    Ok(sunk)
}

#[allow(clippy::too_many_arguments)]
fn release(
    lua: &Lua,
    ctx: &WorldRef,
    button: usize,
    input: &str,
    point: [f64; 2],
    window: [f64; 2],
    cancel: bool,
    pick: &dyn Fn() -> Option<String>,
) -> mlua::Result<bool> {
    let record = with_screen(lua, |screen| screen.presses[button].take()).unwrap_or_default();
    let (_, sink) = if cancel { (Vec::new(), None) } else { under(ctx, point) };
    let sunk = if cancel { record.sunk } else { sink.is_some() };
    let over = sink.filter(|id| button < 2 && button_ready(ctx, id));
    let input_value = world::instance(lua, ctx, input)?;
    let (click, up) = if button == 0 {
        ("MouseButton1Click", "MouseButton1Up")
    } else {
        ("MouseButton2Click", "MouseButton2Up")
    };
    match (&record.button, &over) {
        (Some(pressed), Some(now)) if pressed == now && !cancel => {
            fire(lua, ctx, now, click, Vec::new())?;
            fire(lua, ctx, now, up, xy(window))?;
            if button == 0 && super::gui::button_active(ctx, now) {
                let count = with_screen(lua, |screen| {
                    let at = Instant::now();
                    let count = match &screen.last_click {
                        Some((id, when, n)) if id == now && at.duration_since(*when) < MULTI_CLICK => n + 1,
                        _ => 0,
                    };
                    screen.last_click = Some((now.clone(), at, count));
                    count
                });
                fire(lua, ctx, now, "Activated", vec![input_value.clone(), Value::Integer(count)])?;
            }
        }
        (_, Some(now)) if !cancel => fire(lua, ctx, now, up, xy(window))?,
        _ => {}
    }
    for id in &record.objects {
        fire(lua, ctx, id, "InputEnded", vec![input_value.clone()])?;
    }
    if button == 0 {
        if let Some(pressed) = &record.button {
            super::gui::interaction::press(lua, ctx, pressed, false)?;
        }
    }
    if !cancel && !sunk {
        let name = match button {
            0 => Some("Button1Up"),
            1 => Some("Button2Up"),
            _ => None,
        };
        if let Some(name) = name {
            for mouse in player_mice(ctx) {
                fire(lua, ctx, &mouse, name, Vec::new())?;
            }
        }
    }
    if button == 0 {
        if let Some(tool) = &record.tool {
            if ctx.borrow().nodes.is_live(tool) {
                call_method(lua, ctx, "Tool", tool, "Deactivate")?;
            }
        }
    }
    // ClickDetector.MouseClick (left) and RightMouseClick: pressed and
    // released on the same part. A right-button drag turns the camera
    // instead of clicking.
    let right_click = button == 1 && !record.dragged;
    if (button == 0 || right_click) && !cancel && !sunk && !record.sunk {
        if let (Some(part), Some(now)) = (record.part.as_deref(), pick()) {
            if part == now {
                if let Some(detector) = detector_for(ctx, part) {
                    let event = if button == 0 { "MouseClick" } else { "RightMouseClick" };
                    super::interactions::local_detector_action(lua, ctx, &detector, event)?;
                }
            }
        }
    }
    Ok(sunk)
}

fn moved(
    lua: &Lua,
    ctx: &WorldRef,
    input: &str,
    point: [f64; 2],
    window: [f64; 2],
    pick: &dyn Fn() -> Option<String>,
) -> mlua::Result<bool> {
    let (objects, sink) = under(ctx, point);
    let old = with_screen(lua, |screen| {
        for press in screen.presses.iter_mut().flatten() {
            press.dragged = true;
        }
        std::mem::replace(&mut screen.hover, objects.clone())
    });
    let input_value = world::instance(lua, ctx, input)?;
    for id in old.iter().filter(|id| !objects.contains(id)) {
        fire(lua, ctx, id, "MouseLeave", xy(window))?;
        fire(lua, ctx, id, "InputEnded", vec![input_value.clone()])?;
    }
    for id in &objects {
        if old.contains(id) {
            fire(lua, ctx, id, "InputChanged", vec![input_value.clone()])?;
        } else {
            fire(lua, ctx, id, "MouseEnter", xy(window))?;
            fire(lua, ctx, id, "InputBegan", vec![input_value.clone()])?;
        }
    }
    let hovered = objects.iter().find(|id| world::is_a(ctx, id, "GuiButton")).cloned();
    super::gui::interaction::set_hovered(lua, ctx, hovered.as_deref())?;
    for mouse in player_mice(ctx) {
        fire(lua, ctx, &mouse, "Move", Vec::new())?;
    }
    // Over the GUI's input the world gets no hover.
    let part = if sink.is_some() { None } else { pick() };
    hover_detector(lua, ctx, part.as_deref())?;
    Ok(sink.is_some())
}

/// A wheel turn at the point. Over the GUI, live input and the executor
/// scroll the object under the cursor through input.rs `scroll_action` (by id,
/// which fires the GUI's wheel signals itself); a raw wheel event here only
/// reaches PlayerMouse when nothing on the GUI is under the cursor.
fn wheel(lua: &Lua, ctx: &WorldRef, event: &Json, point: [f64; 2]) -> mlua::Result<bool> {
    let step = event["delta"][2].as_f64().or_else(|| event["position"][2].as_f64()).unwrap_or(0.);
    let (objects, sink) = under(ctx, point);
    if objects.is_empty() && step != 0. {
        for mouse in player_mice(ctx) {
            fire(lua, ctx, &mouse, if step > 0. { "WheelForward" } else { "WheelBackward" }, Vec::new())?;
        }
    }
    Ok(sink.is_some())
}

/// The topmost GUI object under `point`, for a wheel turn to scroll.
pub fn wheel_target(ctx: &WorldRef, point: [f64; 2]) -> Option<String> {
    under(ctx, point).0.into_iter().next()
}

/// Installed with the input service, before any app data is borrowed.
pub(super) fn install(lua: &Lua) {
    if lua.app_data_ref::<ScreenRef>().is_none() {
        lua.set_app_data(ScreenRef(RefCell::new(Screen::default())));
    }
}

/// The window's focus went away or the device was removed: forget presses and
/// hover without firing (input.rs cancels the inputs themselves).
pub(super) fn forget(lua: &Lua) {
    if lua.app_data_ref::<ScreenRef>().is_some() {
        with_screen(lua, |screen| {
            screen.presses = Default::default();
            screen.hover.clear();
            screen.detector = None;
        });
    }
}

/// What a press at `point` would reach, without pressing (the app's click
/// reply): the GUI object that takes it, else the part under the cursor.
pub fn target(ctx: &WorldRef, point: [f64; 2], pick: Option<String>) -> Json {
    if let (_, Some(sink)) = under(ctx, point) {
        return describe(ctx, &sink);
    }
    match pick {
        Some(part) => {
            let w = ctx.borrow();
            json!({"kind": "world", "id": part, "class": w.nodes.class_name(&part).unwrap_or_default(),
                "name": w.nodes.header_name(&part).map(|n| n.into_owned()).unwrap_or_default()})
        }
        None => json!({"kind": "none"}),
    }
}
