//! Client environment values a LocalScript reads, each checked against a Roblox
//! server (oc-luau) or Roblox's own scripts and documentation.
use super::{
    scheduler::{self, Scheduler},
    world::{World, WorldRef},
};
use mlua::{Lua, MultiValue};
use serde_json::json;
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

fn fixture() -> WorldRef {
    let snapshot = json!({"version":1,"sequence":1,"input_capabilities":{"KeyboardEnabled":true,"MouseEnabled":true},
        "services":{"Workspace":"ws","RunService":"run","Stats":"stats","GuiService":"gui","SoundService":"sound",
            "ContextActionService":"cas","UserInputService":"uis","VRService":"vr","Players":"players"},
        "nodes":[
        {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true},
        {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"server_owned":true},
        {"id":"floor","class_name":"Part","name":"Floor","parent":"ws","properties":{"Anchored":true},"server_owned":true},
        {"id":"spawn","class_name":"SpawnLocation","name":"SpawnLocation","parent":"ws","properties":{"Anchored":true},"server_owned":true},
        {"id":"run","class_name":"RunService","name":"RunService","parent":"game","properties":{},"server_owned":true},
        {"id":"stats","class_name":"Stats","name":"Stats","parent":"game","properties":{},"server_owned":true},
        {"id":"gui","class_name":"GuiService","name":"GuiService","parent":"game","properties":{},"server_owned":true},
        {"id":"sound","class_name":"SoundService","name":"SoundService","parent":"game","properties":{},"server_owned":true},
        {"id":"cas","class_name":"ContextActionService","name":"ContextActionService","parent":"game","properties":{},"server_owned":true},
        {"id":"uis","class_name":"UserInputService","name":"UserInputService","parent":"game","properties":{},"server_owned":true},
        {"id":"vr","class_name":"VRService","name":"VRService","parent":"game","properties":{},"server_owned":true},
        {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{},"server_owned":true},
        {"id":"stored","class_name":"Part","name":"Stored","parent":"game","properties":{},"server_owned":true}
    ]});
    Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()))
}

fn setup() -> (Lua, WorldRef, scheduler::SchedulerRef) {
    let lua = Lua::new();
    let ctx = fixture();
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &sched).unwrap();
    super::install_bindings(&lua, &ctx).unwrap();
    (lua, ctx, sched)
}

/// Runs `source` as a scheduled task (so thread identities apply) to completion.
fn run(lua: &Lua, sched: &scheduler::SchedulerRef, source: &str) {
    lua.globals().set("__done", false).unwrap();
    let source = format!("{source}\n__done = true");
    let f = lua.load(&source).into_function().unwrap();
    scheduler::enqueue_with_policy(lua, f, MultiValue::new(), scheduler::TaskPolicy::default()).unwrap();
    for _ in 0..20 {
        let report = scheduler::step(lua, sched, Instant::now(), Duration::from_millis(50));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        if lua.globals().get::<bool>("__done").unwrap() {
            return;
        }
    }
    panic!("task did not finish");
}

#[test]
fn collectgarbage_accepts_only_count_and_answers_whole_kilobytes() {
    let (lua, _ctx, sched) = setup();
    run(&lua, &sched, r#"
        local c = collectgarbage("count")
        assert(c == math.floor(c) and c > 0, "whole KB")
        local function msg(...) local ok, e = pcall(collectgarbage, ...) assert(not ok) return tostring(e) end
        local must = "collectgarbage must be called with 'count'; use gcinfo() instead"
        assert(msg("collect") == must and msg("step") == must and msg("COUNT") == must and msg(1) == must)
        assert(msg() == "missing argument #1 to 'collectgarbage' (string expected)", msg())
        assert(msg(nil) == "invalid argument #1 to 'collectgarbage' (string expected, got nil)")
        assert(msg({}) == "invalid argument #1 to 'collectgarbage' (string expected, got table)")
        assert(collectgarbage("count", 5) > 0)
    "#);
}

#[test]
fn game_scripts_lack_plugin_and_internal_test_capabilities() {
    let (lua, _ctx, sched) = setup();
    run(&lua, &sched, r#"
        setthreadidentity(2)
        local run = game:GetService("RunService")
        local function msg(f) local ok, e = pcall(f) assert(not ok) return tostring(e) end
        assert(msg(settings) == "The current thread cannot call 'settings' (lacking capability Plugin)")
        assert(msg(PluginManager) == "The current thread cannot call 'PluginManager' (lacking capability Plugin)")
        assert(msg(function() return run.FrameNumber end) == "The current thread cannot read 'FrameNumber' (lacking capability InternalTest)")
        assert(msg(function() return run.frameNumber end) == "The current thread cannot read 'FrameNumber' (lacking capability InternalTest)")
        assert(msg(function() run.FrameNumber = 5 end) == "The current thread cannot write 'FrameNumber' (lacking capability InternalTest)")
        local stats = game:GetService("Stats")
        assert(msg(function() return stats:GetMemoryCategoryNames() end) == "The current thread cannot call 'GetMemoryCategoryNames' (lacking capability InternalTest)")
        assert(msg(function() return Instance.new("VideoFrame").MaximumResolution end) == "The current thread cannot read 'MaximumResolution' (lacking capability InternalTest)")
        setthreadidentity(8)
        assert(settings().ClassName == "GlobalSettings")
    "#);
}

#[test]
fn bind_to_render_step_casts_arguments_like_reflection() {
    let (lua, _ctx, sched) = setup();
    run(&lua, &sched, r#"
        local run = game:GetService("RunService")
        local f = function() end
        local function msg(...) local ok, e = pcall(run.BindToRenderStep, run, ...) assert(not ok) return tostring(e) end
        assert(msg() == "Argument 1 missing or nil")
        assert(msg("a") == "Argument 2 missing or nil")
        assert(msg("a", 1) == "Argument 3 missing or nil")
        assert(msg("a", 1, 5) == "Unable to cast double to Function")
        assert(msg("a", "x", f) == "Unable to cast string to int")
        assert(msg("a", {}, f) == "Unable to cast Array to int")
        assert(msg("a", Enum.RenderPriority.Camera, f) == "Unable to cast RenderPriority to int")
        assert(msg(nil, 1, f) == "Argument 1 missing or nil")
        for _, p in { -5, 1.7, 1e10, "5", true, 2001 } do
            assert(pcall(run.BindToRenderStep, run, "p", p, f))
        end
        assert(pcall(run.BindToRenderStep, run, 1, 1, f))
        assert(pcall(run.BindToRenderStep, run, "", 1, f))
        assert(pcall(run.BindToRenderStep, run, string.rep("a", 300), 1, f))
        local ok, e = pcall(run.UnbindFromRenderStep, run)
        assert(not ok and tostring(e) == "Argument 1 missing or nil")
        assert(pcall(run.UnbindFromRenderStep, run, 1))
        assert(pcall(run.UnbindFromRenderStep, run, "nope"))
    "#);
}

#[test]
fn stats_count_instances_and_workspace_parts_and_cast_memory_tags() {
    let (lua, _ctx, sched) = setup();
    run(&lua, &sched, r#"
        local stats = game:GetService("Stats")
        assert(stats.InstanceCount >= 13, stats.InstanceCount)
        local before = stats.InstanceCount
        local extra = Instance.new("Folder")
        assert(stats.InstanceCount == before + 1)
        -- Floor and SpawnLocation; the Part outside the Workspace is not simulated.
        assert(stats.PrimitivesCount == 2, stats.PrimitivesCount)
        Instance.new("Part").Parent = workspace
        assert(stats.PrimitivesCount == 3)
        local function msg(v) local ok, e = pcall(stats.GetMemoryUsageMbForTag, stats, v) assert(not ok) return tostring(e) end
        assert(msg(nil) == "Argument 1 missing or nil")
        assert(msg(true) == "Unable to cast bool to DeveloperMemoryTag")
        assert(msg({}) == "Unable to cast Array to DeveloperMemoryTag")
        assert(msg(Enum.KeyCode.A) == "Unable to cast KeyCode to DeveloperMemoryTag")
        assert(msg(999) == "Unable to cast double to DeveloperMemoryTag")
        assert(msg("gui") == "Unable to cast string to DeveloperMemoryTag")
        for _, v in { Enum.DeveloperMemoryTag.Gui, "Gui", 2.5, 5 } do
            assert(type(stats:GetMemoryUsageMbForTag(v)) == "number")
        end
    "#);
}

#[test]
fn client_settings_and_menus_answer_like_a_desktop_client() {
    let (lua, _ctx, sched) = setup();
    run(&lua, &sched, r#"
        local gs = UserSettings():GetService("UserGameSettings")
        -- CameraInput multiplies vertical rotation by this; 0 froze it.
        assert(gs:GetCameraYInvertValue() == 1 and gs:GetCameraYInvertValue(1) == 1)
        assert(gs:GetOnboardingCompleted("DynamicThumbstick") == false)
        local ok, e = pcall(gs.GetOnboardingCompleted, gs)
        assert(not ok and tostring(e) == "Argument 1 missing or nil")
        local camera = workspace.CurrentCamera
        assert(camera:GetPanSpeed() == 0 and camera:GetTiltSpeed() == 0)
        local gui = game:GetService("GuiService")
        assert(gui:GetEmotesMenuOpen() == false and gui:GetInspectMenuEnabled() == true)
        gui:SetInspectMenuEnabled(false)
        assert(gui:GetInspectMenuEnabled() == false)
        local kind, object = game:GetService("SoundService"):GetListener()
        assert(kind == Enum.ListenerType.Camera and object == nil)
        assert(game:GetService("ContextActionService"):GetCurrentLocalToolIcon() == "")
        assert(game:GetService("UserInputService"):IsGamepadButtonDown(Enum.UserInputType.Gamepad1, Enum.KeyCode.ButtonA) == false)
        local vr = game:GetService("VRService")
        assert(vr.GuiInputUserCFrame == Enum.UserCFrame.Head and vr.ThirdPersonFollowCamEnabled == true)
    "#);
}

/// Roblox (checked on a server): a camera outside the Workspace stays current; after
/// `CurrentCamera = nil` or destroying it, CurrentCamera reads nil / the dead camera
/// until the engine assigns a new Workspace camera a frame later.
#[test]
fn current_camera_is_replaced_a_frame_after_nil_or_destroy() {
    let (lua, ctx, sched) = setup();
    run(&lua, &sched, r#"
        local first = workspace.CurrentCamera
        assert(first and first.Parent == workspace)
        local loose = Instance.new("Camera")
        workspace.CurrentCamera = loose
        assert(workspace.CurrentCamera == loose and loose.Parent == nil)
        workspace.CurrentCamera = nil
        assert(workspace.CurrentCamera == nil)
    "#);
    super::camera::ensure_current_camera(&lua, &ctx).unwrap();
    run(&lua, &sched, r#"
        local second = workspace.CurrentCamera
        assert(second ~= nil and second:IsA("Camera") and second.Parent == workspace)
        assert(second.CameraType == Enum.CameraType.Custom)
        second:Destroy()
        assert(workspace.CurrentCamera == second)
        __destroyed = second
    "#);
    super::camera::ensure_current_camera(&lua, &ctx).unwrap();
    run(&lua, &sched, r#"
        local third = workspace.CurrentCamera
        assert(third ~= nil and third ~= __destroyed and third.Parent == workspace)
        local loose = Instance.new("Camera")
        workspace.CurrentCamera = loose
    "#);
    super::camera::ensure_current_camera(&lua, &ctx).unwrap();
    run(&lua, &sched, r#"assert(workspace.CurrentCamera.Parent == nil)"#);
}

#[test]
fn stats_frame_times_are_measured_each_frame() {
    let (lua, ctx, sched) = setup();
    for elapsed in [0.02, 0.015] {
        let report = super::frame_phases::step(&lua, &ctx, &sched, Instant::now(), elapsed, Duration::from_millis(20)).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
    run(&lua, &sched, r#"
        local stats = game:GetService("Stats")
        assert(stats.FrameTime == 0.015, stats.FrameTime)
        assert(stats.HeartbeatTime > 0 and stats.HeartbeatTime < 1)
        assert(math.abs(stats.HeartbeatTimeMs - stats.HeartbeatTime * 1000) < 1e-9)
        assert(stats.PhysicsStepTime >= 0 and stats.PhysicsStepTimeMs >= 0)
        assert(stats.HeartbeatTimeMs ~= 16.6)
    "#);
}
