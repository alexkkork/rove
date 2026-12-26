//! A native function that hands a call to the host in its own place (the
//! datatype front ends' fallback to the host function, the Instance
//! metatable's __index calling a getter or the member helper) makes that call
//! one C-call level down, so it costs the script nothing. That count alone put
//! the call at the level a script can yield at whenever the native function
//! was itself called from such a point (`pcall(getrawmetatable(cf).__index, cf,
//! {})`, a call from a coroutine's body): the deadline interrupt then preempted
//! the thread inside the host's Luau helper, across the native frame, which
//! returned on top of the suspended helper. pcall gave true with no values and
//! the client crashed soon after, whenever a slice happened to end inside the
//! helper (a run of 300,000 such calls crashed in about one run in four). Here
//! the interrupt preempts at every point it may (see
//! `deadline_interrupt::preempt_at_every_point`), so each of those calls is
//! cut wherever the VM lets it be, every time.
use super::{scheduler, world::World};
use mlua::{LightUserData, Lua, MultiValue};
use serde_json::json;
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

fn setup() -> (Lua, scheduler::SchedulerRef) {
    let lua = Lua::new();
    // (The datatype front ends make values only while the limit is far away.)
    lua.set_memory_limit(1 << 30).unwrap();
    let ctx = Rc::new(RefCell::new(
        World::from_snapshot(
            &json!({"version":1,"sequence":1,"services":{"Workspace":"ws","Players":"players"},"nodes":[
                {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true},
                {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"server_owned":true},
                {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{},"server_owned":true}
            ]}),
            None,
        )
        .unwrap(),
    ));
    let sched = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&lua, &sched).unwrap();
    super::install_bindings(&lua, &ctx).unwrap();
    super::source_helpers::executor_chunk_name(&lua);
    (lua, sched)
}

static LIGHT_TARGET: u8 = 0;

/// Runs `f` on a thread with the session worker's 2 MB stack.
fn on_worker_stack<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    std::thread::Builder::new().stack_size(2 << 20).spawn(f).unwrap().join().unwrap()
}

/// `preempt_at_every_point` while alive (also when a test fails).
struct EveryPoint;

impl EveryPoint {
    fn on() -> Self {
        scheduler::preempt_at_every_point(true);
        EveryPoint
    }
}

impl Drop for EveryPoint {
    fn drop(&mut self) {
        scheduler::preempt_at_every_point(false);
    }
}

/// Runs `source` as a scheduled task with a slice no wall clock ends, so with
/// `every_point` off it is never preempted, and with it on it is preempted
/// at every point it can yield at. Returns the script's `__result` and how
/// many times it was preempted.
fn run(source: &str, every_point: bool) -> (String, usize) {
    let (lua, sched) = setup();
    lua.globals().set("LIGHT", LightUserData(std::ptr::addr_of!(LIGHT_TARGET) as *mut _)).unwrap();
    lua.globals().set("__done", false).unwrap();
    let f = lua
        .load(format!("{source}\n__done = true"))
        .set_name("=Workspace.LocalScript")
        .into_function()
        .unwrap();
    let policy =
        scheduler::TaskPolicy::new(Duration::from_secs(600), Duration::from_secs(600), true).unwrap();
    let _every = every_point.then(EveryPoint::on);
    scheduler::enqueue_with_policy(&lua, f, MultiValue::new(), policy).unwrap();
    let started = Instant::now();
    let mut preempted = 0;
    while !lua.globals().get::<bool>("__done").unwrap() {
        assert!(started.elapsed() < Duration::from_secs(300), "task did not finish");
        let report = scheduler::step(&lua, &sched, Instant::now(), Duration::from_secs(60));
        assert!(
            report.errors.is_empty(),
            "{:?} (every point {every_point}, at {:?})",
            report.errors,
            lua.globals().get::<String>("__at").unwrap_or_default()
        );
        preempted += report.preempted;
    }
    (lua.globals().get::<String>("__result").unwrap(), preempted)
}

/// Each case is called 40 times through pcall; one line per case lists every
/// distinct outcome (the result count, then each value, typeof for the ones
/// that print an address).
const CASES: &str = r#"
    local cf, v3 = CFrame.new(1, 2, 3), Vector3.new(1, 2, 3)
    local cfmt, v3mt, imt = getrawmetatable(cf), getrawmetatable(v3), getrawmetatable(game)
    local cases = {}
    local function case(name, f, ...)
        table.insert(cases, {name = name, f = f, args = table.pack(...)})
    end
    -- The CFrame front end's fallback runs the type's Luau member helper.
    case("cf.__index(cf, {})", cfmt.__index, cf, {})
    case("cf.__index(cf, 'Nope')", cfmt.__index, cf, "Nope")
    case("cf.__index(game, game)", cfmt.__index, game, game)
    case("cf.__index(cf, 'Lerp')", cfmt.__index, cf, "Lerp")
    case("cf.__mul(cf, {})", cfmt.__mul, cf, {})
    case("cf.__mul(game, cf)", cfmt.__mul, game, cf)
    -- Vector3's native __index and the host function behind it.
    case("v3.__index(v3, {})", v3mt.__index, v3, {})
    case("v3.__index(v3, 'Nope')", v3mt.__index, v3, "Nope")
    case("v3.__index(cf, 'X')", v3mt.__index, cf, "X")
    -- Instance's native __index: getters, the host's own __index, methods.
    case("game.__index(game, 'Nope')", imt.__index, game, "Nope")
    case("game.__index(workspace, 'Name')", imt.__index, workspace, "Name")
    case("game.__index(workspace, 'Parent')", imt.__index, workspace, "Parent")
    case("game.__index(game, 'Workspace')", imt.__index, game, "Workspace")
    case("game.__index(game, 'GetService')", imt.__index, game, "GetService")
    case("game.__index(cf, 'Name')", imt.__index, cf, "Name")
    case("game.__index(game, {})", imt.__index, game, {})
    -- The native __newindex of every type and the datatypes' native __index:
    -- a setter or the host's own function run in their place, a read-only
    -- member is looked up in their place, the enums' cache calls the lookup.
    local folder, v2 = Instance.new("Folder"), Vector2.new(3, 4)
    local font = Font.new("rbxasset://fonts/families/SourceSansPro.json")
    local params, point = RaycastParams.new(), Path2DControlPoint.new()
    local v2mt, fontmt, paramsmt = getrawmetatable(v2), getrawmetatable(font), getrawmetatable(params)
    case("game.__newindex(folder, 'Name', 'x')", imt.__newindex, folder, "Name", "x")
    case("game.__newindex(folder, 'Nope', 1)", imt.__newindex, folder, "Nope", 1)
    case("game.__newindex(folder, 1, 1)", imt.__newindex, folder, 1, 1)
    case("game.__newindex(cf, 'Name', 'x')", imt.__newindex, cf, "Name", "x")
    case("cf.__newindex(cf, 'X', 1)", cfmt.__newindex, cf, "X", 1)
    case("cf.__newindex(cf, 'Nope', 1)", cfmt.__newindex, cf, "Nope", 1)
    case("cf.__newindex(cf, {}, 1)", cfmt.__newindex, cf, {}, 1)
    case("font.__newindex(font, 'Weight', Bold)", fontmt.__newindex, font, "Weight", Enum.FontWeight.Bold)
    case("font.__newindex(font, 'Nope', 1)", fontmt.__newindex, font, "Nope", 1)
    case("point.__newindex(point, 'Position', udim2)", getrawmetatable(point).__newindex, point, "Position", UDim2.new())
    case("params.__newindex(params, 'FilterType', 5)", paramsmt.__newindex, params, "FilterType", 5)
    case("params.__newindex(params, 'Nope', 1)", paramsmt.__newindex, params, "Nope", 1)
    case("v2.__index(v2, 'X')", v2mt.__index, v2, "X")
    case("v2.__index(v2, 'Dot')", v2mt.__index, v2, "Dot")
    case("v2.__index(v2, 'Nope')", v2mt.__index, v2, "Nope")
    case("v2.__index(cf, 'X')", v2mt.__index, cf, "X")
    case("Enum.__index(Enum.KeyCode, 'A')", getrawmetatable(Enum.KeyCode).__index, Enum.KeyCode, "A")
    case("Enum.__index(Enum.KeyCode, 'Nope')", getrawmetatable(Enum.KeyCode).__index, Enum.KeyCode, "Nope")
    case("cf.X = 1", function() cf.X = 1 end)
    case("folder.Name = 'y'", function() folder.Name = "y" end)
    -- Constructors whose front ends hand other arguments to the host (as a
    -- game script calls them).
    case("Vector3.new('x')", Vector3.new, "x")
    case("Vector3.new('x', {}, 3)", Vector3.new, "x", {}, 3)
    case("CFrame.new(1, 2, {})", CFrame.new, 1, 2, {})
    case("CFrame.new('a')", CFrame.new, "a")
    case("Color3.new({})", Color3.new, {})
    case("Color3.fromRGB('x')", Color3.fromRGB, "x")
    case("UDim2.new({})", UDim2.new, {})
    case("UDim2.fromScale('x')", UDim2.fromScale, "x")
    case("Vector2.new({})", Vector2.new, {})
    -- The same members through the VM's own metamethod calls.
    case("cf.Nope", function() return cf.Nope end)
    case("cf[{}]", function() return cf[{}] end)
    case("v3.Nope", function() return v3.Nope end)
    case("game.Nope", function() return game.Nope end)
    case("workspace.Name", function() return workspace.Name end)
    case("cf * {}", function() return cf * {} end)
    -- Yields the script makes itself, preempted around.
    case("coroutine.wrap generator", function()
        local gen = coroutine.wrap(function() for i = 1, 3 do coroutine.yield(i) end return "end" end)
        return gen(), gen(), gen(), gen()
    end)
    case("coroutine.resume", function()
        local co = coroutine.create(function(a) local b = coroutine.yield(a + 1) return b * 2 end)
        local _, x = coroutine.resume(co, 1)
        return x, coroutine.resume(co, 10)
    end)
    case("task.wait in pcall", function() task.wait() return "waited" end)
    case("error after a yield", function()
        local co = coroutine.create(function()
            return pcall(function() coroutine.yield("y") error("late", 0) end)
        end)
        local _, y = coroutine.resume(co)
        return y, coroutine.resume(co)
    end)

    local function describe(r)
        local parts = {tostring(r.n)}
        for i = 1, r.n do
            local v = r[i]
            local t = typeof(v)
            table.insert(parts, if t == "string" or t == "number" or t == "boolean" or t == "nil" then tostring(v) else t)
        end
        return table.concat(parts, "|")
    end
    local lines = {}
    for _, c in cases do
        __at = c.name
        local seen, order = {}, {}
        for _ = 1, 40 do
            local r = table.pack(pcall(c.f, table.unpack(c.args, 1, c.args.n)))
            local d = describe(r)
            if not seen[d] then
                seen[d] = 0
                table.insert(order, d)
            end
            seen[d] += 1
        end
        local outcomes = {}
        for _, d in order do
            table.insert(outcomes, if #order > 1 then seen[d] .. "x " .. d else d)
        end
        table.insert(lines, c.name .. " => " .. table.concat(outcomes, " / "))
    end
    __result = table.concat(lines, "\n")
"#;

#[test]
fn native_calls_into_the_host_give_the_same_results_when_preempted_at_every_point() {
    let (plain, plain_preempted) = run(CASES, false);
    assert_eq!(plain_preempted, 0);
    let (cut, preempted) = run(CASES, true);
    // Every case was cut around its calls, many times over.
    assert!(preempted > 2000, "preempted {preempted} times");
    assert_eq!(cut, plain, "preempted at every point:\n{cut}\n\nrun straight through:\n{plain}");
    // The errors are still caught, with the messages a run straight through gives.
    for expected in [
        "cf.__index(cf, {}) => 2|false|invalid argument #2 (string expected, got table)",
        "cf.__index(cf, 'Nope') => 2|false|Nope is not a valid member of CFrame",
        "cf.__index(game, game) => 2|false|invalid argument #1 (CFrame expected, got Instance)",
        "cf.__index(cf, 'Lerp') => 2|true|function",
        "game.__index(game, 'Nope') => 2|false|Nope is not a valid member of DataModel \"game\"",
        "game.__index(workspace, 'Name') => 2|true|Workspace",
        "game.__newindex(folder, 'Name', 'x') => 1|true",
        "cf.__newindex(cf, 'X', 1) => 2|false|X member of CFrame is read-only and cannot be assigned to",
        "font.__newindex(font, 'Nope', 1) => 2|false|Nope is not a valid member of Font",
        "font.__newindex(font, 'Weight', Bold) => 1|true",
        "v2.__index(v2, 'X') => 2|true|3",
        "v2.__index(v2, 'Dot') => 2|true|function",
        "Enum.__index(Enum.KeyCode, 'A') => 2|true|EnumItem",
        "coroutine.wrap generator => 5|true|1|2|3|end",
        "coroutine.resume => 4|true|2|true|20",
        "task.wait in pcall => 2|true|waited",
        "error after a yield => 5|true|y|true|false|late",
    ] {
        assert!(plain.lines().any(|line| line == expected), "{expected}\nnot in:\n{plain}");
    }
}

const SWAP_ALL: &str = include_str!("../../../tests/fixtures/metatable-swap.luau");
const SWAP_ARGUMENTS: &str = include_str!("../../../tests/fixtures/metatable-swap-arguments.luau");

/// The metatable-swap fixtures call every function of every metatable
/// directly with values of other types, through pcall: one of them returning
/// is a wrong self "accepted". A run the deadline cut inside one of those
/// calls used to accept one now and then.
#[test]
fn the_metatable_swap_fixtures_accept_no_wrong_value_when_preempted_at_every_point() {
    for (name, fixture) in [("metatable-swap", SWAP_ALL), ("metatable-swap-arguments", SWAP_ARGUMENTS)] {
        let source = format!(
            "local function fixture(...)\n{fixture}\nend\nlocal results = table.pack(fixture())\n\
             __result = results[1] .. '\\n' .. results[results.n]"
        );
        let (result, preempted) = on_worker_stack(move || run(&source, true));
        let (summary, accepted) = result.split_once('\n').unwrap();
        assert!(summary.starts_with("DONE "), "{name}: {summary}");
        assert!(accepted.is_empty(), "{name}: {summary}\n{accepted}");
        assert!(preempted > 10_000, "{name}: preempted {preempted} times");
    }
}
