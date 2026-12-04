//! mlua's protected-call helper closures (the C functions every protected
//! host call runs through) read their argument as a raw pointer, so a script
//! that got hold of one and called it would crash the VM. They are kept for
//! the VM's lifetime, where no script can reach them: these tests enumerate
//! everything a script can enumerate and inspect and find none. The same goes
//! for the thread whose stack holds the host's references (mlua's reference
//! thread): a script that resumed or closed it would wreck them.
use super::{
    scheduler::{self, Scheduler},
    world::{World, WorldRef},
};
use mlua::{Function, Lua, MultiValue, Table, Thread, Value};
use serde_json::json;
use std::{
    cell::RefCell,
    ffi::c_int,
    rc::Rc,
    time::{Duration, Instant},
};

unsafe extern "C-unwind" {
    /// Whether closures of this C function are hidden from scripts (vendor/luau ldo.cpp).
    fn rove_cfunction_hidden(f: Option<mlua::ffi::lua_CFunction>) -> c_int;
    /// Hidden closures alive in the VM's heap (rust-runtime-sys vm_inspection.cpp).
    fn rove_vm_count_hidden_closures(state: *mut mlua::ffi::lua_State) -> c_int;
    /// The thread the VM keeps for the host, or null (vendor/luau ldo.cpp).
    fn rove_host_thread(state: *mut mlua::ffi::lua_State) -> *mut mlua::ffi::lua_State;
}

fn setup() -> (Lua, WorldRef, scheduler::SchedulerRef) {
    let snapshot = json!({"version":1,"sequence":1,
        "services":{"Workspace":"ws","PathfindingService":"paths"},
        "nodes":[
        {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true},
        {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"server_owned":true},
        {"id":"paths","class_name":"PathfindingService","name":"PathfindingService","parent":"game","properties":{},"server_owned":true},
        {"id":"floor","class_name":"Part","name":"Floor","parent":"ws","properties":{"Anchored":true},"server_owned":true}
    ]});
    let lua = Lua::new();
    let ctx = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &sched).unwrap();
    super::install_bindings(&lua, &ctx).unwrap();
    (lua, ctx, sched)
}

/// Runs `source` as a scheduled task to completion.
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

/// Hidden helper closures alive in the heap.
fn hidden_alive(lua: &Lua) -> i64 {
    unsafe {
        lua.exec_raw::<i64>((), |state| {
            let count = rove_vm_count_hidden_closures(state);
            mlua::ffi::lua_pushnumber(state, f64::from(count));
        })
    }
    .unwrap()
}

/// Whether `function` is a closure of a hidden helper.
fn is_hidden(lua: &Lua, function: &Function) -> bool {
    unsafe {
        lua.exec_raw::<bool>((function.clone(),), |state| {
            let hidden = rove_cfunction_hidden(mlua::ffi::lua_tocfunction(state, -1)) != 0;
            mlua::ffi::lua_pop(state, 1);
            mlua::ffi::lua_pushboolean(state, c_int::from(hidden));
        })
    }
    .unwrap()
}

/// Whether `thread` is the host's own thread; panics if the VM has none.
fn is_host_thread(lua: &Lua, thread: &Thread) -> bool {
    unsafe {
        lua.exec_raw::<bool>((thread.clone(),), |state| {
            let host = rove_host_thread(state);
            assert!(!host.is_null(), "the VM keeps no host thread");
            let same = mlua::ffi::lua_tothread(state, -1) == host;
            mlua::ffi::lua_pop(state, 1);
            mlua::ffi::lua_pushboolean(state, c_int::from(same));
        })
    }
    .unwrap()
}

/// Everything a script can enumerate: both heap snapshots, every filtergc
/// kind, the registry and all tables reachable from any of them (keys and
/// values), then the frames and registers of a stack with a helper on it.
const ENUMERATE: &str = r##"
    local found, seen, threads = {}, {}, {}
    local function add(value)
        if type(value) == "function" and not seen[value] then
            seen[value] = true
            found[#found + 1] = value
        elseif type(value) == "thread" and not seen[value] then
            seen[value] = true
            threads[#threads + 1] = value
        end
    end
    -- A thread of the script's own, kept where the walk below finds it.
    local own = coroutine.create(function() end)
    getgenv().__own_thread = own
    -- Host calls of many kinds, so that their helpers exist.
    local part = Instance.new("Part")
    part.Name = "Probe"
    part.Parent = workspace
    local _ = part.CFrame * CFrame.new(1, 2, 3), workspace:FindFirstChild("Probe"), #workspace:GetChildren()
    local bindable = Instance.new("BindableEvent")
    bindable.Event:Connect(function() end)
    bindable:Fire(1)
    pcall(function() return part.NoSuchMember end)
    game:GetService("PathfindingService"):CreatePath({ AgentRadius = 2 })

    local visited, queue = {}, {}
    visited[visited], visited[queue], visited[found], visited[seen] = true, true, true, true
    visited[threads] = true
    local function walk(root)
        if type(root) ~= "table" or visited[root] then return end
        visited[root] = true
        queue[#queue + 1] = root
        while #queue > 0 do
            local current = table.remove(queue)
            for key, value in next, current do
                add(key)
                add(value)
                if type(key) == "table" and not visited[key] then visited[key] = true queue[#queue + 1] = key end
                if type(value) == "table" and not visited[value] then visited[value] = true queue[#queue + 1] = value end
            end
        end
    end
    local function take(list)
        for _, value in ipairs(list) do
            add(value)
            walk(value)
        end
    end
    take(getgc())
    take(getgc(true))
    take(filtergc("function", {}))
    take(filtergc("function", { IgnoreExecutor = false }))
    take(filtergc("table", {}))
    take(filtergc("table", { IgnoreExecutor = false }))
    assert(getreg() == debug.getregistry() and getreg() == getregistry())
    walk(getreg())
    walk(getrenv())
    walk(getgenv())
    take(getallthreads())
    take(getthreads())
    assert(seen[own], "the walk did not find the script's own thread")

    -- A metamethod the host runs from inside a protected call has the helper
    -- as the frame above it: __index <- helper <- __probe.
    local standin
    local probe = setmetatable({}, { __index = function()
        assert(debug.info(3, "f") == __probe, "expected __index <- helper <- __probe")
        standin = debug.info(2, "f")
        for level = 1, 12 do
            local ok, f = pcall(debug.info, level + 1, "f")
            if ok then add(f) end
            local got, info = pcall(debug.getinfo, level + 1)
            if got and type(info) == "table" then add(info.func) end
            local read, registers = pcall(debug.getstack, level + 1)
            if read and type(registers) == "table" then
                for _, value in pairs(registers) do add(value) walk(value) end
            end
        end
        return nil
    end })
    __probe(probe)
    -- What stack inspection gives for the helper's frame looks like it did
    -- (an unnamed C function) and does nothing when called.
    assert(type(standin) == "function" and iscclosure(standin) and standin ~= __probe)
    assert(debug.info(standin, "n") == "" and debug.info(standin, "s") == "[C]")
    assert(select("#", standin(1, {}, "x")) == 0)
    add(standin)
    __reachable = found
    __threads = threads
"##;

#[test]
fn no_enumeration_or_stack_inspection_gives_a_script_a_protected_call_helper() {
    let (lua, _ctx, sched) = setup();
    let probe = lua
        .create_function(|_, table: Table| {
            // A non-raw read: mlua runs `__index` inside a protected call.
            let _: Value = table.get("anything")?;
            Ok(())
        })
        .unwrap();
    lua.globals().set("__probe", probe).unwrap();
    run(&lua, &sched, ENUMERATE);

    // The helpers exist (the error handler and one per kind of protected call)...
    let alive = hidden_alive(&lua);
    assert!(alive >= 2, "expected the VM to hold helper closures, found {alive}");
    // ...and a script found a great many functions, none of them a helper.
    let reachable: Table = lua.globals().get("__reachable").unwrap();
    let mut checked = 0;
    for function in reachable.sequence_values::<Function>() {
        let function = function.unwrap();
        assert!(
            !is_hidden(&lua, &function),
            "a script reached a protected-call helper: {:?}",
            function.info().name
        );
        checked += 1;
    }
    assert!(checked > 300, "expected to check the VM's functions, saw only {checked}");

    // Nor is any thread it found the one holding the host's references.
    let threads: Table = lua.globals().get("__threads").unwrap();
    let mut threads_checked = 0;
    for thread in threads.sequence_values::<Thread>() {
        assert!(
            !is_host_thread(&lua, &thread.unwrap()),
            "a script reached the host's reference thread"
        );
        threads_checked += 1;
    }
    assert!(threads_checked >= 1);
}

#[test]
fn closing_every_thread_a_script_can_find_leaves_the_host_working() {
    let (lua, _ctx, sched) = setup();
    // Scripts that clean up after themselves do this (sUNC's getreg test
    // closes a thread it finds there).
    run(
        &lua,
        &sched,
        r#"
        local me = coroutine.running()
        local part = Instance.new("Part")
        part.Name = "Before"
        part.Parent = workspace
        local parked = coroutine.create(function() coroutine.yield() end)
        coroutine.resume(parked)
        getgenv().__parked = parked
        local closed = 0
        local function close(value)
            if type(value) == "thread" and value ~= me and pcall(coroutine.close, value) then
                closed += 1
            end
        end
        for _, thread in getallthreads() do close(thread) end
        for _, value in next, getreg() do close(value) end
        close(getgenv().__parked)
        assert(closed >= 1 and coroutine.status(parked) == "dead")
        -- Values the host held across that are intact and it can take more.
        assert(part.Name == "Before" and workspace:FindFirstChild("Before") == part)
        local after = Instance.new("Part")
        after.Name = "After"
        after.Parent = workspace
        assert(workspace:FindFirstChild("After") == after and #workspace:GetChildren() >= 3)
        __closed = closed
    "#,
    );
    assert!(lua.globals().get::<i64>("__closed").unwrap() >= 1);
    // The host's own references made before the script ran still resolve.
    let workspace: Value = lua.load("return workspace").eval().unwrap();
    assert!(matches!(workspace, Value::UserData(_)));
}

#[test]
fn a_new_helper_changes_nothing_scripts_can_count() {
    let (lua, _ctx, _sched) = setup();
    // What sUNC and Myriad count or search: both snapshots, filtergc of each
    // kind, and the registry. Objects a script made must be in them.
    let measure: Function = lua
        .load(
            r#"
            local marker = function() return "marker-constant" end
            local wrapped = newcclosure(marker)
            local keyed = { __host_helper_test_key = true }
            _G.__keep = { marker, wrapped, keyed }
            return function()
                local functions, tables, userdata = 0, 0, 0
                local saw_marker, saw_wrapped, saw_keyed = false, false, false
                for _, value in ipairs(getgc(true)) do
                    local kind = type(value)
                    if kind == "function" then functions += 1
                    elseif kind == "table" then tables += 1
                    elseif kind == "userdata" then userdata += 1 end
                    if value == marker then saw_marker = true end
                    if value == wrapped then saw_wrapped = true end
                    if value == keyed then saw_keyed = true end
                end
                assert(saw_marker and saw_wrapped and saw_keyed, "getgc(true) lost a script object")
                local plain = 0
                saw_marker, saw_wrapped = false, false
                for _, value in ipairs(getgc()) do
                    if type(value) == "function" then plain += 1 end
                    if value == marker then saw_marker = true end
                    if value == wrapped then saw_wrapped = true end
                end
                assert(saw_marker and saw_wrapped, "getgc() lost a script function")
                assert(plain == functions, "getgc() and getgc(true) disagree on functions")
                local unmarked = filtergc("function", {})
                local everything = filtergc("function", { IgnoreExecutor = false })
                saw_marker, saw_wrapped = false, false
                for _, value in ipairs(unmarked) do
                    if value == marker then saw_marker = true end
                end
                for _, value in ipairs(everything) do
                    if value == wrapped then saw_wrapped = true end
                end
                assert(saw_marker and saw_wrapped, "filtergc lost a script function")
                local registry, registry_functions = 0, 0
                for _, value in next, getreg() do
                    registry += 1
                    if type(value) == "function" then registry_functions += 1 end
                end
                return functions, tables, userdata,
                    #unmarked, #everything, #filtergc("table", {}), registry, registry_functions
            end
        "#,
        )
        .call(())
        .unwrap();
    type Counts = (i64, i64, i64, i64, i64, i64, i64, i64);
    // First uses (this test's own helpers included) happen here.
    let _: Counts = measure.call(()).unwrap();
    hidden_alive(&lua);
    let before: Counts = measure.call(()).unwrap();
    let helpers_before = hidden_alive(&lua);

    // A protected call of a kind the VM has not seen (this closure's type is
    // its own) makes exactly one new helper...
    unsafe { lua.exec_raw::<()>((), |_state| {}) }.unwrap();
    assert_eq!(hidden_alive(&lua), helpers_before + 1);
    // ...and no count a script can take moves.
    let after: Counts = measure.call(()).unwrap();
    assert_eq!(after, before);
}
