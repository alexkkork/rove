//! Live input (live_ops/input.rs, input_screen.rs) on a fixture VM: coordinate
//! clicks reach GUI buttons in the real 0.751 client's order (see
//! input_screen.rs), keys reach UserInputService and ContextActionService,
//! held input lets go when its page goes quiet, and the executor's mouse
//! functions click buttons too.
use crate::live_ops::LiveOps;
use crate::runtime_owner::Runtime;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn snapshot() -> Value {
    let mut s: Value =
        serde_json::from_str(include_str!("../../../tools/fixtures/rust-rewrite/compact/snapshot.json")).unwrap();
    s["nodes"].as_array_mut().unwrap().push(json!({
        "id": "scope:player-gui", "class_name": "PlayerGui", "name": "PlayerGui",
        "parent": "scope:player-1", "properties": {}
    }));
    s["nodes"].as_array_mut().unwrap().push(json!({
        "id": "scope:vim", "class_name": "VirtualInputManager", "name": "VirtualInputManager",
        "parent": "game", "properties": {}, "server_owned": true
    }));
    s["services"]["VirtualInputManager"] = json!("scope:vim");
    s
}

struct Rig {
    vm: Runtime,
    live: Arc<LiveOps>,
    lines: Arc<Mutex<Vec<Value>>>,
    next: u64,
}

impl Rig {
    fn new() -> Self {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let out = lines.clone();
        let live = LiveOps::new(Box::new(move |line| out.lock().unwrap().push(serde_json::from_slice(line).unwrap())));
        let mut vm = Runtime::new(snapshot(), 64).unwrap();
        vm.poll().unwrap();
        Self { vm, live, lines, next: 0 }
    }

    fn lua(&mut self, source: &str) -> Value {
        self.vm.execute_control(source.into(), 200).unwrap()
    }

    fn text(&mut self, source: &str) -> String {
        let reply = self.lua(source);
        reply["values"][0].as_str().unwrap_or_default().to_owned()
    }

    /// One live request, answered on this "owner thread", then a frame.
    fn ask(&mut self, action: &str, args: Value) -> Result<Value, String> {
        self.next += 1;
        let id = self.next;
        self.live.submit(json!({"op": "live", "id": id, "action": action, "args": args}), || true);
        self.live.poll(&mut self.vm, true);
        self.vm.poll().unwrap();
        let lines = self.lines.lock().unwrap();
        let reply = lines.iter().find(|l| l["kind"] == "live_reply" && l["id"] == id).cloned().expect("a reply");
        if reply["ok"] == true {
            Ok(reply["data"].clone())
        } else {
            Err(reply["error"].as_str().unwrap_or_default().to_owned())
        }
    }

    /// Let timers (key and button releases) run.
    fn settle(&mut self, ms: u64) {
        let until = std::time::Instant::now() + Duration::from_millis(ms);
        while std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
            self.live.poll(&mut self.vm, true);
            self.vm.poll().unwrap();
        }
    }

    fn events(&self, name: &str) -> Vec<Value> {
        let lines = self.lines.lock().unwrap();
        lines.iter().filter(|l| l["kind"] == "live_event" && l["event"] == name).map(|l| l["data"].clone()).collect()
    }
}

const RECORDER: &str = r#"
    local order = {}
    _G.order = order
    local function add(s) table.insert(order, s) end
    local p = game:GetService("Players").LocalPlayer
    local pg = p:FindFirstChildOfClass("PlayerGui")
    local sg = Instance.new("ScreenGui")
    sg.Name = "Probe"
    sg.Parent = pg
    local b = Instance.new("TextButton")
    b.Name = "ProbeButton"
    b.Size = UDim2.fromOffset(200, 100)
    b.Position = UDim2.fromOffset(300, 200)
    b.Parent = sg
    local f = Instance.new("Frame")
    f.Name = "Passive"
    f.Size = UDim2.fromOffset(150, 80)
    f.Position = UDim2.fromOffset(600, 200)
    f.Parent = sg
    local uis = game:GetService("UserInputService")
    local function button(i) return i.UserInputType == Enum.UserInputType.MouseButton1 end
    b.MouseButton1Down:Connect(function(x, y) add("Down " .. x .. "," .. y) end)
    b.MouseButton1Up:Connect(function(x, y) add("Up " .. x .. "," .. y) end)
    b.MouseButton1Click:Connect(function() add("Click") end)
    b.Activated:Connect(function(i, n) add("Activated " .. i.UserInputType.Name .. " " .. tostring(n)) end)
    b.InputBegan:Connect(function(i) if button(i) then add("InputBegan " .. tostring(i.Position)) end end)
    b.InputEnded:Connect(function(i) if button(i) then add("InputEnded") end end)
    f.InputBegan:Connect(function(i) if button(i) then add("Passive.InputBegan") end end)
    uis.InputBegan:Connect(function(i, g) if button(i) then add("UIS.InputBegan " .. tostring(g)) end end)
    uis.InputEnded:Connect(function(i, g) if button(i) then add("UIS.InputEnded " .. tostring(g)) end end)
    local m = p:GetMouse()
    m.Button1Down:Connect(function() add("Mouse.Button1Down") end)
    m.Button1Up:Connect(function() add("Mouse.Button1Up") end)
"#;

fn order(rig: &mut Rig) -> String {
    let order = rig.text("local s = table.concat(_G.order, '|') table.clear(_G.order) return s");
    order
}

#[test]
fn a_click_at_a_text_buttons_centre_fires_its_events_in_the_real_clients_order() {
    let mut rig = Rig::new();
    rig.lua(RECORDER);
    // GuiObject space; the default display's topbar is 58 px (window y = 308).
    let reply = rig.ask("input.click", json!({"x": 400, "y": 250})).unwrap();
    assert_eq!(reply["target"]["kind"], "gui");
    assert_eq!(reply["target"]["name"], "ProbeButton");
    rig.settle(150);
    assert_eq!(
        order(&mut rig),
        "Down 400,308|InputBegan 400, 250, 0|UIS.InputBegan true|Click|Up 400,308|Activated MouseButton1 0|InputEnded|UIS.InputEnded true"
    );
    // Off the GUI: PlayerMouse first, then UserInputService, not processed.
    rig.ask("input.click", json!({"x": 900, "y": 700})).unwrap();
    rig.settle(150);
    assert_eq!(order(&mut rig), "Mouse.Button1Down|UIS.InputBegan false|Mouse.Button1Up|UIS.InputEnded false");
    // A Frame with Active false sees the press and lets it through.
    rig.ask("input.click", json!({"x": 675, "y": 240})).unwrap();
    rig.settle(150);
    assert_eq!(order(&mut rig), "Passive.InputBegan|Mouse.Button1Down|UIS.InputBegan false|Mouse.Button1Up|UIS.InputEnded false");
}

#[test]
fn a_press_dragged_off_the_button_ends_it_without_a_click() {
    let mut rig = Rig::new();
    rig.lua(RECORDER);
    let driver = "page_driver_0123456789abcdefghijklmnop";
    let attached = rig.ask("input.attach", json!({"client": driver})).unwrap();
    let lease = attached["lease"].as_str().unwrap().to_owned();
    assert_eq!(attached["ttl_ms"], 2000);
    let mouse = |kind: &str, phase: &str, x: f64, y: f64| {
        json!({"input_type": kind, "phase": phase, "position": [x, y, 0], "delta": [0, 0, 0], "mouse_location": [x, y]})
    };
    rig.ask("input.events", json!({"client": driver, "lease": lease, "sequence": 1, "events": [
        mouse("MouseMovement", "change", 400., 250.), mouse("MouseButton1", "begin", 400., 250.)
    ]})).unwrap();
    rig.ask("input.events", json!({"client": driver, "lease": lease, "sequence": 2, "events": [
        mouse("MouseMovement", "change", 400., 450.), mouse("MouseButton1", "end", 400., 450.)
    ]})).unwrap();
    assert_eq!(
        order(&mut rig),
        "Down 400,308|InputBegan 400, 250, 0|UIS.InputBegan true|InputEnded|Mouse.Button1Up|UIS.InputEnded false"
    );
    // A repeated sequence with the same content is answered again; changed, refused.
    rig.ask("input.events", json!({"client": driver, "lease": lease, "sequence": 2, "events": [
        mouse("MouseMovement", "change", 400., 450.), mouse("MouseButton1", "end", 400., 450.)
    ]})).unwrap();
    let reused = rig.ask("input.events", json!({"client": driver, "lease": lease, "sequence": 2, "events": [
        mouse("MouseMovement", "change", 10., 10.)
    ]}));
    assert!(reused.unwrap_err().contains("reused"));
    // Another page can't drive or click while this one holds the lease.
    let other = "other_page_driver_0123456789abcdefghij";
    assert_eq!(rig.ask("input.attach", json!({"client": other})).unwrap_err(), "Another page controls this client");
    assert_eq!(rig.ask("input.jump", json!({})).unwrap_err(), "Another page controls this client");
    // ...unless it takes control.
    assert!(rig.ask("input.attach", json!({"client": other, "steal": true})).is_ok());
    assert!(rig.ask("input.events", json!({"client": driver, "lease": lease, "sequence": 3, "events": [
        mouse("MouseMovement", "change", 5., 5.)
    ]})).unwrap_err().contains("ended"));
}

#[test]
fn keys_reach_user_input_service_and_bound_actions_and_let_go_when_the_page_goes_quiet() {
    let mut rig = Rig::new();
    rig.lua(r#"
        _G.order = {}
        local uis = game:GetService("UserInputService")
        uis.InputBegan:Connect(function(i, g)
            if i.KeyCode == Enum.KeyCode.W then table.insert(_G.order, "UIS.InputBegan " .. tostring(g)) end
        end)
        uis.InputEnded:Connect(function(i, g)
            if i.KeyCode == Enum.KeyCode.W then table.insert(_G.order, "UIS.InputEnded " .. i.UserInputState.Name) end
        end)
        game:GetService("ContextActionService"):BindAction("rove_test_forward", function(_, state)
            table.insert(_G.order, "CAS " .. state.Name)
            return Enum.ContextActionResult.Pass
        end, false, Enum.KeyCode.W)
    "#);
    let driver = "page_driver_keys_0123456789abcdefghij";
    let lease = rig.ask("input.attach", json!({"client": driver})).unwrap()["lease"].as_str().unwrap().to_owned();
    rig.ask("input.key", json!({"client": driver, "lease": lease, "sequence": 1, "key": "W", "down": true})).unwrap();
    rig.settle(50);
    assert_eq!(rig.text("return tostring(game:GetService('UserInputService'):IsKeyDown(Enum.KeyCode.W))"), "true");
    // The page goes quiet: after 2 s the client lets go by itself.
    rig.settle(2300);
    assert_eq!(rig.text("return tostring(game:GetService('UserInputService'):IsKeyDown(Enum.KeyCode.W))"), "false");
    let order = order(&mut rig);
    assert!(order.starts_with("UIS.InputBegan false|CAS Begin"), "{order}");
    assert!(order.contains("UIS.InputEnded Cancel"), "{order}");
    let released = rig.events("input");
    assert_eq!(released.len(), 1);
    assert_eq!(released[0]["released"], true);
    // A heartbeat brings the lease back; `move` holds the stick's keys.
    rig.ask("input.heartbeat", json!({"client": driver, "lease": lease, "sequence": 2})).unwrap();
    let moved = rig.ask("input.move", json!({"client": driver, "lease": lease, "sequence": 3, "direction": [0.7, -0.7]}));
    assert_eq!(moved.unwrap()["keys"], json!(["W", "D"]));
    let moved = rig.ask("input.move", json!({"client": driver, "lease": lease, "sequence": 4, "direction": null}));
    assert_eq!(moved.unwrap()["keys"], json!([]));
    assert_eq!(rig.text("return tostring(#game:GetService('UserInputService'):GetKeysPressed())"), "0");
}

#[test]
fn the_executors_mouse1click_over_a_button_clicks_it() {
    let mut rig = Rig::new();
    rig.lua(RECORDER);
    // Window coordinates, like a real executor's (the button is at 300,200
    // in GuiObject space, under the 58 px topbar).
    rig.lua("mousemoveabs(400, 308) mouse1click()");
    rig.vm.poll().unwrap();
    let order = order(&mut rig);
    assert!(order.contains("Down 400,308|InputBegan 400, 250, 0|UIS.InputBegan true|Click|Up 400,308|Activated MouseButton1 0"), "{order}");
    assert!(!order.contains("Mouse.Button1Down"), "{order}");
}

#[test]
fn live_input_reports_what_it_can_do_and_refuses_bad_requests_plainly() {
    let mut rig = Rig::new();
    assert_eq!(rig.ask("input.click", json!({"x": "a"})).unwrap_err(), "A point needs x and y in the client's screen pixels");
    assert!(rig.ask("input.turn", json!({})).is_err());
    assert!(rig.ask("input.attach", json!({"client": "short"})).is_err());
    assert_eq!(rig.ask("input.text", json!({"text": "hi"})).unwrap_err(), "No text box has focus; click one first");
    let status = {
        rig.live.submit(json!({"op": "live", "id": 999, "action": "live.status"}), || true);
        let lines = rig.lines.lock().unwrap();
        lines.iter().find(|l| l["id"] == 999).unwrap()["data"].clone()
    };
    assert_eq!(status["input"], true);
    assert_eq!(status["world"], true);
}

#[test]
fn the_mouse_reads_the_gui_object_space_and_its_first_movement_begins_its_input() {
    // A real 0.751 client (world-input's capture): the first movement of the
    // mouse makes its InputObject in Begin (UserInputService.InputBegan and the
    // GUI object's InputBegan); later ones are Changes. PlayerMouse.X/Y are
    // GetMouseLocation less the 58 px topbar inset.
    let mut rig = Rig::new();
    rig.lua(RECORDER);
    rig.lua(r#"
        local uis = game:GetService("UserInputService")
        local b = game:GetService("Players").LocalPlayer:FindFirstChildOfClass("PlayerGui").Probe.ProbeButton
        local function moved(i) return i.UserInputType == Enum.UserInputType.MouseMovement end
        uis.InputBegan:Connect(function(i, g) if moved(i) then table.insert(_G.order, "UIS.InputBegan " .. i.UserInputState.Name .. " " .. tostring(g)) end end)
        uis.InputChanged:Connect(function(i, g) if moved(i) then table.insert(_G.order, "UIS.InputChanged " .. i.UserInputState.Name .. " " .. tostring(g)) end end)
        b.InputBegan:Connect(function(i) if moved(i) then table.insert(_G.order, "Button.InputBegan " .. i.UserInputState.Name) end end)
        b.MouseEnter:Connect(function(x, y) table.insert(_G.order, "Enter " .. x .. "," .. y) end)
        -- A desktop client prefers the keyboard and mouse from the start: the
        -- first movement changes nothing there.
        uis:GetPropertyChangedSignal("PreferredInput"):Connect(function() table.insert(_G.order, "PreferredInput " .. uis.PreferredInput.Name) end)
    "#);
    assert_eq!(rig.text("return game:GetService('UserInputService').PreferredInput.Name"), "KeyboardAndMouse");
    rig.ask("input.pointer", json!({"x": 400, "y": 250})).unwrap();
    rig.ask("input.pointer", json!({"x": 410, "y": 260})).unwrap();
    rig.settle(30);
    assert_eq!(order(&mut rig), "Enter 400,308|Button.InputBegan Begin|UIS.InputBegan Begin true|UIS.InputChanged Change true");
    let read = "local m = game:GetService('Players').LocalPlayer:GetMouse() \
        local l = game:GetService('UserInputService'):GetMouseLocation() \
        return m.X .. ',' .. m.Y .. ' ' .. l.X .. ',' .. l.Y";
    assert_eq!(rig.text(read), "410,260 410,318");
    // The executor's mousemoveabs takes window coordinates, like a real one's.
    rig.lua("mousemoveabs(500, 508)");
    assert_eq!(rig.text(read), "500,450 500,508");
}

#[test]
fn virtual_input_manager_clicks_a_button_at_window_coordinates_as_the_real_client_does() {
    // world-input's real-client capture was made with these very calls: the
    // press at window 400,308 is the button at GuiObject 400,250.
    let mut rig = Rig::new();
    rig.lua(RECORDER);
    rig.lua(r#"
        local vim = game:GetService("VirtualInputManager")
        vim:SendMouseMoveEvent(400, 308, game)
        vim:SendMouseButtonEvent(400, 308, 0, true, game, 1)
        vim:SendMouseButtonEvent(400, 308, 0, false, game, 1)
    "#);
    rig.vm.poll().unwrap();
    let clicked = order(&mut rig);
    assert!(
        clicked.contains("Down 400,308|InputBegan 400, 250, 0|UIS.InputBegan true|Click|Up 400,308|Activated MouseButton1 0|InputEnded|UIS.InputEnded true"),
        "{clicked}"
    );
    assert!(!clicked.contains("Mouse.Button1Down"), "{clicked}");
    assert_eq!(rig.text("local m = game:GetService('Players').LocalPlayer:GetMouse() return m.X .. ',' .. m.Y"), "400,250");
    // Window 400,250 is above the button (GuiObject y 192): it reaches the world.
    rig.lua(r#"
        local vim = game:GetService("VirtualInputManager")
        vim:SendMouseButtonEvent(400, 250, 0, true, game, 1)
        vim:SendMouseButtonEvent(400, 250, 0, false, game, 1)
    "#);
    rig.vm.poll().unwrap();
    assert_eq!(order(&mut rig), "Mouse.Button1Down|UIS.InputBegan false|Mouse.Button1Up|UIS.InputEnded false");
}

#[test]
fn a_wheel_over_the_gui_keeps_the_mouse_at_its_window_point() {
    let mut rig = Rig::new();
    rig.lua(RECORDER);
    rig.lua("mousemoveabs(400, 308)");
    rig.ask("input.scroll", json!({"x": 400, "y": 250, "delta": 1})).unwrap();
    rig.lua("mousescroll(120)");
    rig.lua("game:GetService('VirtualInputManager'):SendMouseWheelEvent(400, 308, true, game)");
    let read = "local l = game:GetService('UserInputService'):GetMouseLocation() return l.X .. ',' .. l.Y";
    assert_eq!(rig.text(read), "400,308");
}

#[test]
fn clicks_and_hovers_stay_on_the_clients_screen() {
    let mut rig = Rig::new();
    // 1920x1080 with the 58 px topbar: GuiObject y runs from -58 to 1021.
    for (x, y) in [(-1., 10.), (1920., 10.), (10., -59.), (10., 1022.)] {
        let error = rig.ask("input.click", json!({"x": x, "y": y})).unwrap_err();
        assert!(error.starts_with("That point is off the client's screen"), "{error}");
        assert!(rig.ask("input.pointer", json!({"x": x, "y": y})).is_err());
    }
    assert!(rig.ask("input.pointer", json!({"x": 1919, "y": -58})).is_ok());
    assert!(rig.ask("input.pointer", json!({"x": 0, "y": 1021})).is_ok());
    let attached = rig.ask("input.attach", json!({"client": "page_driver_inset_0123456789abcdefghij"})).unwrap();
    assert_eq!(attached["inset"], json!([0.0, 58.0]));
}

#[test]
fn the_cursor_hovers_a_click_detector_before_it_clicks_it() {
    // A real client sends MouseHoverEnter as the cursor reaches a
    // ClickDetector's part and MouseHoverLeave as it leaves; a click comes
    // between them, never alone.
    let mut rig = Rig::new();
    rig.lua(r#"
        _G.order = {}
        -- In reach of the character (the detector's 32 studs), the camera
        -- looking at it from behind the character.
        local root = game:GetService("Players").LocalPlayer.Character:FindFirstChild("HumanoidRootPart")
        local at = (root and root.Position or Vector3.zero) + Vector3.new(0, 0, -12)
        workspace.CurrentCamera.CFrame = CFrame.lookAt(at + Vector3.new(0, 0, 30), at)
        local p = Instance.new("Part")
        p.Name = "Lever"
        p.Anchored = true
        p.Size = Vector3.new(6, 6, 2)
        p.CFrame = CFrame.new(at)
        p.Parent = workspace
        local cd = Instance.new("ClickDetector")
        cd.Parent = p
        for _, name in ipairs({"MouseHoverEnter", "MouseHoverLeave", "MouseClick", "RightMouseClick"}) do
            cd[name]:Connect(function() table.insert(_G.order, name) end)
        end
    "#);
    // The window's centre (960, 540) is GuiObject 960, 482 under the topbar.
    rig.ask("input.pointer", json!({"x": 960, "y": 482})).unwrap();
    let hit = rig.ask("input.pointer", json!({"x": 962, "y": 484})).unwrap();
    assert_eq!(hit["target"]["name"], "Lever");
    rig.ask("input.click", json!({"x": 962, "y": 484})).unwrap();
    rig.settle(150);
    rig.ask("input.click", json!({"x": 962, "y": 484, "button": 2})).unwrap();
    rig.settle(150);
    rig.ask("input.pointer", json!({"x": 10, "y": 10})).unwrap();
    rig.settle(30);
    assert_eq!(order(&mut rig), "MouseHoverEnter|MouseClick|RightMouseClick|MouseHoverLeave");
    // A click straight at the part (no movement first) still hovers it first.
    rig.ask("input.click", json!({"x": 960, "y": 482})).unwrap();
    rig.settle(150);
    assert_eq!(order(&mut rig), "MouseHoverEnter|MouseClick");
}

#[test]
fn a_key_reaches_the_games_input_handlers_before_the_controls_move_the_character() {
    // A real client processes input at the start of its frame and resumes
    // what it fired there, before the render step and the simulation: a
    // game's InputBegan handler sees the key before a PlayerModule that reads
    // it in PreSimulation (as server-authority places' does with its
    // InputActions) changes Humanoid.MoveDirection and Jump.
    let mut rig = Rig::new();
    rig.lua(r#"
        _G.order = {}
        local uis = game:GetService("UserInputService")
        local run = game:GetService("RunService")
        local hum = game:GetService("Players").LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
        local moving = false
        uis.InputBegan:Connect(function(i) if i.KeyCode == Enum.KeyCode.W then table.insert(_G.order, "InputBegan W") end end)
        uis.InputEnded:Connect(function(i) if i.KeyCode == Enum.KeyCode.W then table.insert(_G.order, "InputEnded W") end end)
        run.PreSimulation:Connect(function()
            local held = uis:IsKeyDown(Enum.KeyCode.W)
            if held ~= moving then
                moving = held
                hum:Move(held and Vector3.new(0, 0, -1) or Vector3.zero, false)
            end
        end)
        hum:GetPropertyChangedSignal("MoveDirection"):Connect(function()
            table.insert(_G.order, "MoveDirection " .. tostring(hum.MoveDirection))
        end)
    "#);
    let driver = "page_driver_keys_0123456789abcdefghij";
    let lease = rig.ask("input.attach", json!({"client": driver})).unwrap()["lease"].as_str().unwrap().to_owned();
    rig.ask("input.move", json!({"client": driver, "lease": lease, "sequence": 1, "direction": [0, -1]})).unwrap();
    rig.settle(100);
    rig.ask("input.move", json!({"client": driver, "lease": lease, "sequence": 2, "direction": null})).unwrap();
    rig.settle(100);
    assert_eq!(order(&mut rig), "InputBegan W|MoveDirection 0, 0, -1|InputEnded W|MoveDirection 0, 0, 0");
}

#[test]
fn the_mouse_is_always_at_a_whole_pixel_inside_the_window() {
    let mut rig = Rig::new();
    rig.lua(RECORDER);
    let read = "local m = game:GetService('Players').LocalPlayer:GetMouse() \
        local l = game:GetService('UserInputService'):GetMouseLocation() \
        return m.X .. ',' .. m.Y .. ' ' .. l.X .. ',' .. l.Y";
    // A page's scaled preview gives fractions; a real mouse never does.
    rig.ask("input.click", json!({"x": 400.4, "y": 249.6})).unwrap();
    rig.settle(150);
    assert!(order(&mut rig).starts_with("Down 400,308|InputBegan 400, 250, 0"));
    assert_eq!(rig.text(read), "400,250 400,308");
    // An executor's cursor stays on the screen, on whole pixels.
    rig.lua("mousemoveabs(500.6, 508.4)");
    assert_eq!(rig.text(read), "501,450 501,508");
    rig.lua("mousemoveabs(5000, -10)");
    assert_eq!(rig.text(read), "1919,-58 1919,0");
    rig.lua("mousemoverel(-30.4, 20.2)");
    assert_eq!(rig.text(read), "1889,-38 1889,20");
}
