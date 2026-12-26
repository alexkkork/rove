//! The native member and datatype paths give exactly what the ordinary paths
//! behind them give: Instance `__index` against the generated helper it
//! stands in front of, each datatype front end against the function it wraps.

use super::world::{World, WorldRef};
use mlua::{ffi, Function, Lua, MultiValue, Table, Value};
use serde_json::json;
use std::{cell::RefCell, os::raw::c_int, rc::Rc};

fn world() -> WorldRef {
    let snapshot = json!({"version":1,"sequence":1,
        "services":{"Workspace":"ws","Players":"players"},
        "nodes":[
            {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true},
            {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{"Gravity":196.2},"server_owned":true},
            {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{},"server_owned":true},
            {"id":"floor","class_name":"Part","name":"Floor","parent":"ws","properties":{"Anchored":true},"server_owned":true}
        ]});
    Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()))
}

fn setup() -> (Lua, WorldRef) {
    let lua = Lua::new();
    let ctx = world();
    super::install_bindings(&lua, &ctx).unwrap();
    (lua, ctx)
}

/// The same world in a VM with a scheduler, for scripts that nest coroutines.
fn setup_scheduled() -> (Lua, WorldRef, super::scheduler::SchedulerRef) {
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::scheduler::Scheduler::new()));
    super::scheduler::install(&lua, &sched).unwrap();
    let ctx = world();
    super::install_bindings(&lua, &ctx).unwrap();
    (lua, ctx, sched)
}

/// Runs `source` as a scheduled task until it has finished.
fn run_scheduled(lua: &Lua, sched: &super::scheduler::SchedulerRef, source: &str) {
    use super::scheduler;
    use std::time::{Duration, Instant};
    lua.globals().set("__done", false).unwrap();
    let function = lua
        .load(format!("{source}\n__done = true"))
        .set_name("=Workspace.LocalScript")
        .into_function()
        .unwrap();
    scheduler::enqueue_with_policy(lua, function, MultiValue::new(), scheduler::TaskPolicy::default()).unwrap();
    let started = Instant::now();
    while !lua.globals().get::<bool>("__done").unwrap() {
        assert!(started.elapsed() < Duration::from_secs(120), "task did not finish");
        let report = scheduler::step(lua, sched, Instant::now(), Duration::from_millis(50));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
}

/// The raw metamethod `name` of a value's metatable.
fn metamethod(lua: &Lua, value: Value, name: &std::ffi::CStr) -> Value {
    unsafe {
        lua.exec_raw((value,), |state| {
            if ffi::lua_getmetatable(state, -1) == 0 {
                ffi::lua_pushnil(state);
            } else {
                ffi::lua_pushstring(state, name.as_ptr());
                ffi::lua_rawget(state, -2);
                ffi::lua_remove(state, -2);
            }
            ffi::lua_remove(state, -2);
        })
    }
    .unwrap()
}

/// Upvalue `index` of a function, or `None` past the last one.
fn upvalue(lua: &Lua, function: &Function, index: c_int) -> Option<Value> {
    let (value, found): (Value, bool) = unsafe {
        lua.exec_raw((function.clone(),), |state| {
            let found = !ffi::lua_getupvalue(state, -1, index).is_null();
            if !found {
                ffi::lua_pushnil(state);
            }
            ffi::lua_pushboolean(state, found as c_int);
            ffi::lua_remove(state, -3);
        })
    }
    .unwrap();
    found.then_some(value)
}

/// Replaces upvalue `index` of a function.
fn set_upvalue(lua: &Lua, function: &Function, index: c_int, value: Value) {
    unsafe {
        lua.exec_raw::<()>((function.clone(), value), |state| {
            ffi::lua_setupvalue(state, -2, index);
            ffi::lua_pop(state, 1);
        })
    }
    .unwrap();
}

/// A function standing where a front end's wrapped function was: whatever
/// reaches it was not answered natively.
fn slow_path_sentinel(lua: &Lua) -> Value {
    let sentinel = lua
        .create_function(|_, _: MultiValue| -> mlua::Result<()> { Err(mlua::Error::runtime("slow path taken")) })
        .unwrap();
    Value::Function(sentinel)
}

/// Luau: `bits(...)` is the exact text of every value (numbers with all 17
/// digits) and `same(what, fast, slow, ...)` checks that two functions give
/// the same values or the same error for the same arguments.
const COMPARE: &str = r#"
    local function bits(...)
        local t = table.pack(...)
        for i = 1, t.n do
            local v = t[i]
            local kind = typeof(v)
            if kind == "CFrame" then
                local c = { v:GetComponents() }
                for j = 1, 12 do c[j] = string.format("%.17g", c[j]) end
                t[i] = "CFrame(" .. table.concat(c, ",") .. ")"
            elseif kind == "Vector3" then
                t[i] = string.format("Vector3(%.17g,%.17g,%.17g)", v.X, v.Y, v.Z)
            elseif kind == "Vector2" then
                t[i] = string.format("Vector2(%.17g,%.17g)", v.X, v.Y)
            elseif kind == "Color3" then
                t[i] = string.format("Color3(%.17g,%.17g,%.17g)", v.R, v.G, v.B)
            elseif kind == "UDim2" then
                t[i] = string.format("UDim2(%.17g,%d,%.17g,%d)", v.X.Scale, v.X.Offset, v.Y.Scale, v.Y.Offset)
            elseif kind == "number" then
                t[i] = string.format("%.17g", v)
            elseif kind == "function" then
                t[i] = "function"
            else
                t[i] = kind .. ":" .. tostring(v)
            end
        end
        return table.concat(t, " ", 1, t.n)
    end
    local function same(what, fast, slow, ...)
        local a = bits(pcall(fast, ...))
        local b = bits(pcall(slow, ...))
        if a ~= b then error(what .. ": " .. a .. " ~= " .. b, 0) end
    end
"#;

// Roblox's constructors are leaf native functions: a script can call one
// with the C-call count at its limit (see env_fidelity_tests,
// host_functions_cost_no_c_call_depth_at_the_limit). A front end must run
// wherever the constructor it wraps runs, also when it hands the call on.
#[test]
fn constructor_front_ends_run_wherever_the_constructors_they_wrap_run() {
    let (lua, _ctx, sched) = setup_scheduled();
    lua.set_memory_limit(1 << 30).unwrap();
    let slow = lua.create_table().unwrap();
    for (table, name) in [
        ("CFrame", "new"),
        ("Color3", "new"),
        ("Color3", "fromRGB"),
        ("UDim2", "new"),
        ("UDim2", "fromScale"),
        ("UDim2", "fromOffset"),
        ("Vector2", "new"),
    ] {
        let front: Function = lua.globals().get::<Table>(table).unwrap().get(name).unwrap();
        let Some(Value::Function(wrapped)) = upvalue(&lua, &front, 1) else {
            panic!("{table}.{name}: upvalue 1 is the wrapped constructor");
        };
        slow.set(format!("{table}.{name}"), wrapped).unwrap();
    }
    lua.globals().set("__slow", slow).unwrap();
    run_scheduled(&lua, &sched, r#"
        local slow = __slow
        local function at(n, f, args)
            local g = function() return f(table.unpack(args, 1, args.n)) end
            for _ = 1, n do g = coroutine.wrap(g) end
            return pcall(g)
        end
        local v3, u = Vector3.new(1, 2, 3), UDim.new(0.5, 3)
        -- name, front end, arguments, whether the front end builds the value itself
        local cases = {
            { "CFrame.new", CFrame.new, table.pack(1, 2, 3), true },
            { "CFrame.new", CFrame.new, table.pack(v3), false },
            { "CFrame.new", CFrame.new, table.pack(), false },
            { "CFrame.new", CFrame.new, table.pack(v3, v3 * 2), false },
            { "Color3.new", Color3.new, table.pack(1, 0, 0), true },
            { "Color3.new", Color3.new, table.pack("1", 0, 0), false },
            { "Color3.fromRGB", Color3.fromRGB, table.pack(1, 2, 3), true },
            { "Color3.fromRGB", Color3.fromRGB, table.pack("1", 2, 3), false },
            { "UDim2.new", UDim2.new, table.pack(0, 1, 0, 2), true },
            { "UDim2.new", UDim2.new, table.pack(u, u), false },
            { "UDim2.fromScale", UDim2.fromScale, table.pack(1, 2), true },
            { "UDim2.fromScale", UDim2.fromScale, table.pack("1", 2), false },
            { "UDim2.fromOffset", UDim2.fromOffset, table.pack(1, 2), true },
            { "UDim2.fromOffset", UDim2.fromOffset, table.pack("1", 2), false },
            { "Vector2.new", Vector2.new, table.pack(1, 2), true },
            { "Vector2.new", Vector2.new, table.pack("1", 2), false },
        }
        local both = 0
        for i, case in cases do
            local name, front, args, native = case[1], case[2], case[3], case[4]
            -- The first call of a constructor learns its type's metatable.
            assert(type(front(table.unpack(args, 1, args.n))) == "userdata")
            for n = 190, 198 do
                local ok, value = at(n, front, args)
                local slow_ok = at(n, slow[name], args)
                local where = name .. " #" .. i .. " under " .. n .. " coroutines: " .. tostring(value)
                assert(ok or not slow_ok, where)
                assert(ok or not native, where)
                assert(not ok or type(value) == "userdata", where)
                if ok and slow_ok then both += 1 end
            end
        end
        -- The comparison is only vacuous if the constructors themselves fail there.
        assert(both >= #cases * 8, both)
    "#);
}

#[test]
fn instance_index_answers_natively_what_the_generated_helper_answers() {
    let (lua, _ctx) = setup();
    let game: Value = lua.globals().get("game").unwrap();
    let Value::Function(index) = metamethod(&lua, game, c"__index") else {
        panic!("Instance has no __index function");
    };
    assert_eq!(index.info().what, "C");
    // The native __index holds the helper it stands in front of, the type's
    // field getters, its methods, the host's own lookup and the metatable
    // Instances are made with.
    let Some(Value::Function(helper)) = upvalue(&lua, &index, 1) else {
        panic!("upvalue 1 is the generated helper");
    };
    assert_eq!(helper.info().what, "Lua");
    assert!(matches!(upvalue(&lua, &index, 2), Some(Value::Table(_))), "field getters");
    assert!(matches!(upvalue(&lua, &index, 3), Some(Value::Table(_))), "methods");
    assert!(matches!(upvalue(&lua, &index, 4), Some(Value::Function(_))), "host __index");
    let Some(Value::Table(own)) = upvalue(&lua, &index, 5) else {
        panic!("upvalue 5 is the Instance metatable");
    };
    let game_metatable: mlua::Table = lua.load("return getrawmetatable(game)").eval().unwrap();
    assert_eq!(own.to_pointer(), game_metatable.to_pointer());
    assert!(upvalue(&lua, &index, 6).is_none());

    lua.load(r#"
        local index, helper = ...
        local part = Instance.new("Part")
        part.Name = "P"
        part.Parent = workspace
        local kid = Instance.new("Folder")
        kid.Name = "Kid"
        kid.Parent = part
        part:SetAttribute("a", 1)
        local function same(a, b)
            if rawequal(a, b) then return true end
            if type(a) == "function" and type(b) == "function" then return true end
            return typeof(a) == typeof(b) and tostring(a) == tostring(b)
        end
        -- Field getters, methods, properties and children the host looks up,
        -- deprecated spellings, missing members, and numbers (looked up as text).
        local keys = { "Name", "ClassName", "Parent", "Archivable", "Transparency", "Anchored", "CFrame",
            "Position", "Size", "Material", "Shape", "Color", "BrickColor", "Kid", "Floor", "Players",
            "IsA", "FindFirstChild", "GetAttribute", "GetFullName", "GetChildren", "Destroy", "Clone",
            "GetService", "service", "FindService", "Changed", "Touched", "AncestryChanged", "NotAMember",
            "", "name", "className", "archivable", "isA", "children", "Gravity", "PlaceId", 1, 1.5, -0 }
        local compared = 0
        for _, target in { part, kid, workspace, game } do
            for _, key in keys do
                local fast = table.pack(pcall(index, target, key))
                local slow = table.pack(pcall(helper, target, key))
                local direct = table.pack(pcall(function() return target[key] end))
                local where = tostring(target) .. "[" .. tostring(key) .. "]: "
                assert(fast.n == slow.n and fast[1] == slow[1] and same(fast[2], slow[2]),
                    where .. tostring(fast[2]) .. " ~= " .. tostring(slow[2]))
                assert(direct.n == fast.n and direct[1] == fast[1] and same(direct[2], fast[2]),
                    where .. tostring(direct[2]) .. " ~= " .. tostring(fast[2]))
                compared += 1
            end
        end
        assert(compared == 4 * #keys)
        -- A method comes from the type's method table: the same function each time.
        assert(rawequal(part.IsA, part.IsA) and rawequal(part.IsA, kid.IsA))
        assert(part.ClassName == "Part" and part.Name == "P" and part.Parent == workspace and part.Kid == kid)
        assert(part:IsA("BasePart") and part:FindFirstChild("Kid") == kid and part:GetAttribute("a") == 1)
        -- obj:Property() finds no member: Roblox's Instance method lookup
        -- only finds methods.
        local function refused(call, name)
            local ok, message = pcall(call)
            assert(not ok and message == name .. ' is not a valid member of Part "Workspace.P"', tostring(message))
        end
        refused(function() return part:ClassName() end, "ClassName")
        refused(function() return part:Name() end, "Name")
        refused(function() return part:Parent() end, "Parent")
        -- The lookup is one native frame, as on Roblox: no helper frame shows.
        local _, trace = xpcall(function() return part.NotAMember end, debug.traceback)
        assert(string.find(trace, "NotAMember is not a valid member of Part", 1, true), trace)
        assert(not string.find(trace, "__mlua", 1, true), trace)
    "#)
    .call::<()>((index, helper))
    .unwrap();
}

#[test]
fn cframe_front_ends_give_what_the_functions_they_wrap_give() {
    let (lua, _ctx) = setup();
    // A front end makes its value itself only with ample room under a memory limit.
    lua.set_memory_limit(1 << 30).unwrap();
    let cframe: Table = lua.globals().get("CFrame").unwrap();
    let new: Function = cframe.get("new").unwrap();
    let sample: Value = new.call((1, 2, 3)).unwrap();
    let Value::Function(mul) = metamethod(&lua, sample.clone(), c"__mul") else { panic!("no __mul") };
    let Value::Function(index) = metamethod(&lua, sample, c"__index") else { panic!("no __index") };
    let wrapped = |front: &Function| match upvalue(&lua, front, 1) {
        Some(Value::Function(function)) => function,
        other => panic!("upvalue 1 is the wrapped function, got {other:?}"),
    };
    let (slow_new, slow_mul, slow_index) = (wrapped(&new), wrapped(&mul), wrapped(&index));
    for front in [&new, &mul, &index] {
        assert_eq!(front.info().what, "C");
    }
    lua.load(format!("{COMPARE}{}", r#"
        local new, slow_new, mul, slow_mul, index, slow_index = ...
        for _, t in { { 0.1, 2.5, -3 }, { 1e40, -1e40, 0 / 0 }, { 1 / 3, 2 ^ 60, 1e-45 }, { -0, 0, 5e-324 },
            { math.huge, -math.huge, 1 }, { 16777217, 0.1 + 0.2, -1e-39 } } do
            same("new", new, slow_new, t[1], t[2], t[3])
        end
        same("new()", new, slow_new)
        same("new(v3)", new, slow_new, Vector3.new(1, 2, 3))
        same("new(v3, v3)", new, slow_new, Vector3.new(1, 2, 3), Vector3.new(4, 5, 6))
        same("new(strings)", new, slow_new, "1", "2.5", "x")
        same("new(1, 2, nil)", new, slow_new, 1, 2, nil)
        same("new(true, {}, 3)", new, slow_new, true, {}, 3)
        same("new(1, 2)", new, slow_new, 1, 2)
        same("new(4 numbers)", new, slow_new, 1, 2, 3, 4)
        same("new(7 numbers)", new, slow_new, 1, 2, 3, 0, 0.7071, 0, 0.7071)
        same("new(12 numbers)", new, slow_new, 1, 2, 3, 1, 0, 0, 0, 1, 0, 0, 0, 1)

        local a = CFrame.new(1.5, -2.25, 3.125) * CFrame.Angles(0.3, 1.1, -0.7)
        local b = CFrame.fromAxisAngle(Vector3.new(1, 2, 3).Unit, 0.9) + Vector3.new(7, 8, 9)
        local operands = { a, b, CFrame.identity, CFrame.new(1, 2, 3), CFrame.new(0.1, 1e30, -0),
            Vector3.new(7, 8, 9), Vector3.new(0.1, 0.2, 0.3), Vector3.new(1e20, 1, -1), 2, "x", Color3.new(), workspace }
        for i, x in operands do
            for j, y in operands do
                same("mul " .. i .. " " .. j, mul, slow_mul, x, y)
            end
        end
        same("mul nil", mul, slow_mul, a, nil)
        same("mul one operand", mul, slow_mul, a)
        assert(bits(a * b) == bits(slow_mul(a, b)) and bits(a * a * a) == bits(slow_mul(slow_mul(a, a), a)))
        assert(bits(a * Vector3.new(7, 8, 9)) == bits(slow_mul(a, Vector3.new(7, 8, 9))))

        local keys = { "Position", "p", "X", "Y", "Z", "x", "y", "z", "LookVector", "RightVector", "UpVector",
            "XVector", "YVector", "ZVector", "lookVector", "rightVector", "upVector", "xVector", "yVector",
            "zVector", "Rotation", "Inverse", "Nope", "position", "", 1 }
        for _, cf in { a, b, CFrame.identity, CFrame.new(0.1, 1e30, -0) } do
            for _, key in keys do
                same("index " .. tostring(key), index, slow_index, cf, key)
                if type(key) == "string" then
                    assert(bits(pcall(function() return cf[key] end)) == bits(pcall(slow_index, cf, key)), key)
                end
            end
        end
        same("index nil", index, slow_index, a, nil)
        same("index of a number", index, slow_index, 5, "X")
        assert(typeof(a.Inverse) == "function" and a.Inverse ~= a.Inverse)
        assert(bits(a:Inverse()) == bits(a.Inverse(a)) and a:Inverse() * a ~= nil)
    "#))
    .call::<()>((new.clone(), slow_new.clone(), mul.clone(), slow_mul.clone(), index.clone(), slow_index.clone()))
    .unwrap();

    // The plain cases are answered without the wrapped function.
    for front in [&new, &mul, &index] {
        set_upvalue(&lua, front, 1, slow_path_sentinel(&lua));
    }
    lua.load(r#"
        local a = CFrame.new(1, 2, 3)
        local b = a * CFrame.new(0.5, 0, 0)
        local v = a * Vector3.new(1, 1, 1)
        assert(b.X == 1.5 and b.Y == 2 and b.Z == 3 and v == Vector3.new(2, 3, 4))
        assert(a.Position == Vector3.new(1, 2, 3) and a.p == a.Position)
        assert(a.LookVector == Vector3.new(0, 0, -1) and a.RightVector == Vector3.new(1, 0, 0) and a.UpVector == Vector3.new(0, 1, 0))
        assert(a.XVector == Vector3.new(1, 0, 0) and a.YVector == Vector3.new(0, 1, 0) and a.ZVector == Vector3.new(0, 0, 1))
        -- (a:Inverse() is dispatched by the type's __namecall, without __index.)
        assert(a:Inverse() == CFrame.new(-1, -2, -3))
        for _, other in { function() return CFrame.new("1", 2, 3) end, function() return CFrame.new() end,
            function() return a.Rotation end, function() return a * 2 end, function() return a.Inverse end } do
            local ok, message = pcall(other)
            assert(not ok and string.find(tostring(message), "slow path taken", 1, true), tostring(message))
        end
    "#)
    .exec()
    .unwrap();
    set_upvalue(&lua, &new, 1, Value::Function(slow_new));
    set_upvalue(&lua, &mul, 1, Value::Function(slow_mul));
    set_upvalue(&lua, &index, 1, Value::Function(slow_index));
}

#[test]
fn value_constructor_front_ends_give_what_the_constructors_they_wrap_give() {
    let (lua, _ctx) = setup();
    lua.set_memory_limit(1 << 30).unwrap();
    let fronts: Vec<(&str, &str, Function)> = [
        ("Color3", "new"),
        ("Color3", "fromRGB"),
        ("UDim2", "new"),
        ("UDim2", "fromScale"),
        ("UDim2", "fromOffset"),
        ("Vector2", "new"),
    ]
    .into_iter()
    .map(|(table, name)| {
        let front: Function = lua.globals().get::<Table>(table).unwrap().get(name).unwrap();
        assert_eq!(front.info().what, "C", "{table}.{name}");
        (table, name, front)
    })
    .collect();
    let compare = lua
        .load(format!("{COMPARE}{}", r#"
            local what, front, slow = ...
            local cases = { table.pack(), table.pack(0.5), table.pack(0.5, 0.25), table.pack(0.1, 0.2, 0.3),
                table.pack(1, 2, 3, 4), table.pack(1, 2, 3, 4, 5), table.pack(255, 128, 0), table.pack(-1, 1e40, 0 / 0),
                table.pack(math.huge, -math.huge, 2 ^ 31, -2 ^ 31), table.pack(2 ^ 31 - 1, -2 ^ 31 - 1, 2 ^ 53, 0 / 0),
                table.pack(0.1 + 0.2, 1e-45, 5e-324, -0), table.pack(1.5, 2.5, -2.5, 1e10), table.pack(nil, 2),
                table.pack(1, nil, 3), table.pack(nil, nil, nil, 7), table.pack("1", 2, 3), table.pack(" 5 ", "x", true),
                table.pack({}, 2), table.pack(UDim.new(0.5, 3), UDim.new(1, 2)), table.pack(UDim.new(0.5, 3)),
                table.pack(Vector2.new(1, 2)), table.pack(Color3.new(1, 0, 0), 1) }
            -- Twice: the first call of a constructor learns its type's metatable.
            for round = 1, 2 do
                for i, case in cases do
                    same(what .. " case " .. i, front, slow, table.unpack(case, 1, case.n))
                end
            end
        "#))
        .into_function()
        .unwrap();
    for (table, name, front) in &fronts {
        let Some(Value::Function(slow)) = upvalue(&lua, front, 1) else {
            panic!("{table}.{name}: upvalue 1 is the wrapped constructor");
        };
        compare.call::<()>((format!("{table}.{name}"), front.clone(), slow.clone())).unwrap();
        // Numbers (or nothing) are built without the wrapped constructor.
        set_upvalue(&lua, front, 1, slow_path_sentinel(&lua));
        lua.load(r#"
            local front = ...
            for _, args in { table.pack(), table.pack(0.25), table.pack(0.25, 0.5), table.pack(0.25, 0.5, 0.75),
                table.pack(1, 2, 3, 4), table.pack(nil, 2) } do
                local value = front(table.unpack(args, 1, args.n))
                assert(type(value) == "userdata")
            end
            local ok, message = pcall(front, "1", 2)
            assert(not ok and string.find(tostring(message), "slow path taken", 1, true), tostring(message))
        "#)
        .call::<()>(front.clone())
        .unwrap();
        set_upvalue(&lua, front, 1, Value::Function(slow));
    }
    lua.load(r#"
        local c, u, v = Color3.new(0.1, 0.2, 0.3), UDim2.new(0.5, 10, 0.25, 20), Vector2.new(0.1, 3)
        assert(typeof(c) == "Color3" and typeof(u) == "UDim2" and typeof(v) == "Vector2")
        assert(c == Color3.new(0.1, 0.2, 0.3) and c.R == 0.10000000149011612 and Color3.fromRGB(255, 0, 51).B == 0.20000000298023224)
        assert(u == UDim2.new(UDim.new(0.5, 10), UDim.new(0.25, 20)) and u.X.Offset == 10 and u.Y.Scale == 0.25)
        assert(UDim2.fromScale(0.5, 1) == UDim2.new(0.5, 0, 1, 0) and UDim2.fromOffset(3, 4) == UDim2.new(0, 3, 0, 4))
        assert(v == Vector2.new(0.1, 3) and v.X == 0.10000000149011612 and v.Magnitude == Vector2.new(0.1, 3).Magnitude)
        assert(tostring(Color3.new(1, 0.5, 0)) == "1, 0.5, 0" and tostring(Vector2.new(1, 2)) == "1, 2")
    "#)
    .exec()
    .unwrap();
}

#[test]
fn an_enum_property_read_finds_the_item_made_before() {
    use super::enums::made_enum_item;
    let (lua, ctx) = setup();
    let decode = |tag: serde_json::Value| super::world::value_from_json(&lua, &ctx, &json!({ "$enum": tag }));
    let item = |source: &str| lua.load(source).eval::<Value>().unwrap();
    let same = |made: Option<mlua::AnyUserData>, expected: &Value| made.is_some_and(|made| &Value::UserData(made) == expected);

    // The item a script made is found by type, name and value, and only then.
    let plastic = item("return Enum.Material.Plastic");
    assert!(same(made_enum_item(&lua, "Material", "Plastic", 256).unwrap(), &plastic));
    assert!(made_enum_item(&lua, "Material", "Plastic", 257).unwrap().is_none());
    assert!(made_enum_item(&lua, "Material", "NoSuchItem", 256).unwrap().is_none());
    assert!(made_enum_item(&lua, "NoSuchEnum", "Plastic", 256).unwrap().is_none());
    assert!(made_enum_item(&lua, "PartType", "Plastic", 256).unwrap().is_none());

    // A received enum value decodes to that same userdata; a tag whose value
    // disagrees with its name is refused as before.
    assert_eq!(decode(json!({"type":"Material","name":"Plastic","value":256})).unwrap(), plastic);
    assert!(decode(json!({"type":"Material","name":"Plastic","value":257})).is_err());
    assert!(decode(json!({"type":"Material","name":"NoSuchItem","value":256})).is_err());
    // An item made by the decode itself is the one found from then on, and
    // the one a script gets by name.
    let neon = decode(json!({"type":"Material","name":"Neon","value":288})).unwrap();
    assert!(same(made_enum_item(&lua, "Material", "Neon", 288).unwrap(), &neon));
    assert_eq!(decode(json!({"type":"Material","name":"Neon","value":288})).unwrap(), neon);
    assert_eq!(item("return Enum.Material.Neon"), neon);
    // By value alone (no name in the tag) the ordinary lookup answers.
    assert_eq!(decode(json!({"type":"Material","value":288})).unwrap(), neon);

    lua.load(r#"
        local part = Instance.new("Part")
        part.Parent = workspace
        local first = part.Material
        assert(typeof(first) == "EnumItem" and rawequal(first, Enum.Material.Plastic), tostring(first))
        for _ = 1, 3 do
            assert(rawequal(part.Material, first))
        end
        part.Material = Enum.Material.Neon
        assert(rawequal(part.Material, Enum.Material.Neon) and part.Material.Name == "Neon" and part.Material.Value == 288)
        assert(rawequal(part.Shape, Enum.PartType.Block) and rawequal(part.Shape, part.Shape))
        assert(tostring(part.Shape) == "Enum.PartType.Block" and part.Shape.EnumType == Enum.PartType)
        assert(rawequal(workspace.Floor.Material, Enum.Material.Plastic))
    "#)
    .exec()
    .unwrap();
}

#[test]
fn datatype_method_calls_dispatch_natively_and_give_what_the_lookup_gives() {
    let (lua, _ctx) = setup();
    lua.set_memory_limit(1 << 30).unwrap();
    lua.load(format!("{COMPARE}{}", r#"
        local be = Instance.new("BindableEvent")
        local a = CFrame.new(1.5, -2.25, 3.125) * CFrame.Angles(0.3, 1.1, -0.7)
        local b = CFrame.fromAxisAngle(Vector3.new(1, 2, 3).Unit, 0.9) + Vector3.new(7, 8, 9)
        local v2, c3, ud = Vector2.new(3, 4), Color3.new(0.2, 0.4, 0.6), UDim2.new(0.5, 10, 0.25, 20)
        local via = {
            Inverse = function(o, ...) return o:Inverse(...) end,
            ToWorldSpace = function(o, ...) return o:ToWorldSpace(...) end,
            ToObjectSpace = function(o, ...) return o:ToObjectSpace(...) end,
            PointToWorldSpace = function(o, ...) return o:PointToWorldSpace(...) end,
            VectorToObjectSpace = function(o, ...) return o:VectorToObjectSpace(...) end,
            Lerp = function(o, ...) return o:Lerp(...) end,
            ToEulerAnglesXYZ = function(o, ...) return o:ToEulerAnglesXYZ(...) end,
            ToOrientation = function(o, ...) return o:ToOrientation(...) end,
            GetComponents = function(o, ...) return o:GetComponents(...) end,
            FuzzyEq = function(o, ...) return o:FuzzyEq(...) end,
            Orthonormalize = function(o, ...) return o:Orthonormalize(...) end,
            Dot = function(o, ...) return o:Dot(...) end,
            Cross = function(o, ...) return o:Cross(...) end,
            ToHSV = function(o, ...) return o:ToHSV(...) end,
            ToHex = function(o, ...) return o:ToHex(...) end,
            -- no such method; a property; a method under its deprecated name
            Nope = function(o, ...) return o:Nope(...) end,
            X = function(o, ...) return o:X(...) end,
            inverse = function(o, ...) return o:inverse(...) end,
        }
        local calls = {
            table.pack(a, "Inverse"), table.pack(a, "ToWorldSpace", b), table.pack(a, "ToObjectSpace", b),
            table.pack(a, "ToWorldSpace", b, a, b), table.pack(a, "PointToWorldSpace", Vector3.new(1, 2, 3)),
            table.pack(a, "VectorToObjectSpace", Vector3.new(1, 2, 3)), table.pack(a, "Lerp", b, 0.25),
            table.pack(a, "ToEulerAnglesXYZ"), table.pack(a, "ToOrientation"), table.pack(a, "GetComponents"),
            table.pack(a, "FuzzyEq", b), table.pack(a, "FuzzyEq", a), table.pack(a, "Orthonormalize"), table.pack(a, "inverse"),
            table.pack(v2, "Dot", Vector2.new(1, 1)), table.pack(v2, "Cross", Vector2.new(1, 2)),
            table.pack(v2, "Lerp", Vector2.new(1, 1), 0.5), table.pack(c3, "Lerp", Color3.new(1, 1, 1), 0.5),
            table.pack(c3, "ToHSV"), table.pack(c3, "ToHex"), table.pack(ud, "Lerp", UDim2.new(1, 0, 1, 0), 0.5),
            -- wrong arguments, missing methods and properties called as methods
            table.pack(a, "ToWorldSpace", 5), table.pack(a, "Lerp", b), table.pack(a, "Lerp", nil, 0.5), table.pack(v2, "Dot", 5),
            table.pack(c3, "Lerp"), table.pack(ud, "Lerp", 1, 2), table.pack(a, "Nope"), table.pack(v2, "Nope", 1),
            table.pack(a, "X"), table.pack(v2, "X"), table.pack(c3, "Nope"), table.pack(ud, "X"),
        }
        local function results()
            local out = {}
            for i, call in calls do
                out[i] = bits(pcall(via[call[2]], call[1], table.unpack(call, 3, call.n)))
            end
            return out
        end
        -- The dispatcher is a native function on the datatypes, as on Roblox...
        for _, object in { a, v2, c3, ud, Random.new(1), DateTime.now() } do
            local namecall = getrawmetatable(object).__namecall
            assert(type(namecall) == "function" and iscclosure(namecall) and debug.info(namecall, "s") == "[C]", typeof(object))
        end
        -- ...while signals, connections and enums have none there, and Instances keep their own.
        local connection = be.Event:Connect(function() end)
        for _, object in { be.Event, connection, Enum.Material, Enum.Material.Plastic, Enum } do
            assert(getrawmetatable(object).__namecall == nil, typeof(object))
        end

        local direct = results()
        assert(string.find(direct[1], "^boolean:true CFrame%(") and direct[15] == "boolean:true 7", direct[1] .. " " .. direct[15])
        assert(direct[28] == "boolean:false string:Nope is not a valid member of CFrame", direct[28])
        assert(direct[30] == "boolean:false string:X is not a valid member of CFrame", direct[30])
        assert(direct[31] == "boolean:false string:X is not a valid member of Vector2", direct[31])
        -- With __index hooked, every method is looked up through the hook
        -- (the ordinary path): the same results and the same errors.
        local seen, hooked = 0, {}
        for _, object in { a, v2, c3, ud } do
            local old
            old = hookmetamethod(object, "__index", function(self, key)
                seen += 1
                return old(self, key)
            end)
            table.insert(hooked, { object, old })
        end
        local looked_up = results()
        assert(seen >= #calls, "the __index hook saw " .. seen .. " lookups")
        for i = 1, #calls do
            assert(direct[i] == looked_up[i], calls[i][2] .. " #" .. i .. ": " .. direct[i] .. " ~= " .. looked_up[i])
        end
        for _, pair in hooked do
            hookmetamethod(pair[1], "__index", pair[2])
        end
        local again = results()
        for i = 1, #calls do
            assert(direct[i] == again[i], calls[i][2] .. " #" .. i .. " after the hook: " .. again[i])
        end

        -- A __namecall hook sees the method name and its original runs the method.
        local name, old
        old = hookmetamethod(v2, "__namecall", function(self, ...)
            name = getnamecallmethod()
            return old(self, ...)
        end)
        assert(v2:Dot(Vector2.new(1, 1)) == 7 and name == "Dot")
        local ok, message = pcall(function() return v2:X() end)
        assert(not ok and message == "X is not a valid member of Vector2" and name == "X", tostring(message))
        hookmetamethod(v2, "__namecall", old)
        assert(v2:Dot(Vector2.new(1, 1)) == 7 and a:Inverse() * a ~= nil)
        -- A method indexed as a value is still a fresh function each time.
        assert(a.Inverse ~= a.Inverse and v2.Dot ~= v2.Dot and typeof(a.Inverse) == "function")
    "#))
    .exec()
    .unwrap();
}

/// Luau: `deep(n, f)` calls `f` under `n` nested calls of a script function,
/// and `limit` is the deepest `n` at which a function still runs.
const CALL_DEPTH: &str = r#"
    local function deep(n, f)
        if n <= 0 then return f() end
        local result = deep(n - 1, f)
        return result
    end
    local limit, above = 1000, 40000
    while limit < above do
        local middle = (limit + above + 1) // 2
        if pcall(deep, middle, function() return 1 end) then limit = middle else above = middle - 1 end
    end
"#;

#[test]
fn a_method_a_datatype_does_not_have_says_so_at_the_call_stack_limit() {
    let (lua, _ctx) = setup();
    lua.set_memory_limit(1 << 30).unwrap();
    lua.load(format!("{CALL_DEPTH}{}", r#"
        local cf, v2 = CFrame.new(1, 2, 3), Vector2.new(3, 4)
        assert(limit > 10000, limit)
        -- Roblox answers obj:Name() in one native frame, so wherever a
        -- script can still call a function it gets the member's own message,
        -- never "stack overflow" from the lookup made in that frame's place.
        local cases = {
            { function() return cf:Nope() end, "Nope is not a valid member of CFrame" },
            { function() return cf:X() end, "X is not a valid member of CFrame" },
            { function() return v2:Nope() end, "Nope is not a valid member of Vector2" },
            { function() return v2:X() end, "X is not a valid member of Vector2" },
        }
        for below = 6, 1, -1 do
            for i, case in cases do
                local ok, message = pcall(deep, limit - below, case[1])
                assert(not ok and string.find(tostring(message), case[2], 1, true),
                    "case " .. i .. ", " .. below .. " calls below the limit: " .. tostring(message))
            end
            -- A method the type has runs there too.
            local ok, kind = pcall(deep, limit - below, function() return typeof(cf:Inverse()) end)
            assert(ok and kind == "CFrame", below .. " calls below the limit: " .. tostring(kind))
        end
    "#))
    .exec()
    .unwrap();
}

#[test]
fn a_method_a_datatype_does_not_have_says_so_at_the_c_call_limit() {
    let (lua, _ctx, sched) = setup_scheduled();
    lua.set_memory_limit(1 << 30).unwrap();
    run_scheduled(&lua, &sched, r#"
        local cf, v2 = CFrame.new(1, 2, 3), Vector2.new(3, 4)
        local function at(n, f)
            for _ = 1, n do f = coroutine.wrap(f) end
            return pcall(f)
        end
        local checked = 0
        for n = 150, 199 do
            -- Wherever a function runs at all under n nested coroutines...
            if at(n, function() return 1 end) then
                -- ...a missing method reports itself, not "C stack overflow"
                -- from the lookup the native __namecall makes in its place,
                local ok, message = at(n, function() return cf:Nope() end)
                assert(not ok and string.find(tostring(message), "Nope is not a valid member of CFrame", 1, true),
                    "cf:Nope() under " .. n .. " coroutines: " .. tostring(message))
                ok, message = at(n, function() return v2:Nope() end)
                assert(not ok and string.find(tostring(message), "Nope is not a valid member of Vector2", 1, true),
                    "v2:Nope() under " .. n .. " coroutines: " .. tostring(message))
                -- and a method the type has runs.
                local ran, kind = at(n, function() return typeof(cf:Inverse()) end)
                assert(ran and kind == "CFrame", "cf:Inverse() under " .. n .. " coroutines: " .. tostring(kind))
                checked += 1
            end
        end
        assert(checked >= 40, checked)
    "#);
}

/// Luau: assignments the native `__newindex` refuses after looking the key up
/// as a member in its own place (a read-only datatype member, a member of a
/// mutable datatype that has no setter), `write` a plain property write, and
/// `expected` each refusal's message far from any limit.
const MEMBER_REFUSALS: &str = r#"
    local folder = Instance.new("Folder")
    local function write() folder.Name = "x" end
    local cf, v2, c3, udim = CFrame.new(1, 2, 3), Vector2.new(3, 4), Color3.new(1, 0, 0), UDim2.new()
    local point = Path2DControlPoint.new()
    local cases = {
        ["cf.X"] = function() cf.X = 1 end,
        ["cf.Inverse"] = function() cf.Inverse = 1 end,
        ["v2.X"] = function() v2.X = 1 end,
        ["c3.R"] = function() c3.R = 1 end,
        ["udim.X"] = function() udim.X = 1 end,
        ["point.Position"] = function() point.Position = udim end,
    }
    local expected = {}
    for name, case in cases do
        local ok, message = pcall(case)
        assert(not ok and not string.find(message, "not a valid member", 1, true), `{name}: {message}`)
        expected[name] = message
    end
"#;

// Roblox refuses these in its one native __newindex frame, so wherever a
// script can still assign a property it gets the refusal it gets anywhere
// else, never "X is not a valid member of CFrame" because the member lookup
// made in that frame's place ran out of stack.
#[test]
fn a_member_that_cannot_be_assigned_says_so_at_the_call_stack_limit() {
    let (lua, _ctx) = setup();
    lua.set_memory_limit(1 << 30).unwrap();
    lua.load(format!("{CALL_DEPTH}{MEMBER_REFUSALS}{}", r#"
        assert(limit > 10000, limit)
        local checked = 0
        for below = 12, 0, -1 do
            if pcall(deep, limit - below, write) then
                for name, case in cases do
                    local ok, message = pcall(deep, limit - below, case)
                    assert(not ok and message == expected[name], `{name}, {below} calls below the limit: {message}`)
                end
                checked += 1
            end
        end
        assert(checked >= 8, checked)
    "#))
    .exec()
    .unwrap();
}

#[test]
fn a_member_that_cannot_be_assigned_says_so_at_the_c_call_limit() {
    let (lua, _ctx, sched) = setup_scheduled();
    lua.set_memory_limit(1 << 30).unwrap();
    run_scheduled(&lua, &sched, &format!("{MEMBER_REFUSALS}{}", r#"
        local function at(n, f)
            for _ = 1, n do f = coroutine.wrap(f) end
            return pcall(f)
        end
        local checked = 0
        for n = 150, 199 do
            if at(n, write) then
                for name, case in cases do
                    local ok, message = at(n, case)
                    assert(not ok and string.find(tostring(message), expected[name], 1, true),
                        `{name} under {n} coroutines: {message}`)
                end
                checked += 1
            end
        end
        assert(checked >= 40, checked)
    "#));
}

#[test]
fn a_property_called_as_a_method_names_the_instance_whatever_hooks_getfullname() {
    let (lua, _ctx) = setup();
    lua.load(r#"
        local part = Instance.new("Part")
        part.Name = "P"
        part.Parent = workspace
        local old
        old = hookfunction(part.GetFullName, function(self) return "HOOKED" end)
        -- The hook is reached by calling the function it was placed on...
        assert(part.GetFullName(part) == "HOOKED")
        -- ...but the engine writes this message itself, as the generated
        -- helper did by calling self:GetFullName() (a method call runs the
        -- method's own body, never a hookfunction on it).
        local ok, message = pcall(function() return part:Name() end)
        assert(not ok and message == 'Name is not a valid member of Part "Workspace.P"', tostring(message))
        ok, message = pcall(function() return part:ClassName() end)
        assert(not ok and message == 'ClassName is not a valid member of Part "Workspace.P"', tostring(message))
        assert(old(part) == "Workspace.P")
    "#)
    .exec()
    .unwrap();
}

#[test]
fn filtergc_finds_the_tables_a_loaded_script_names() {
    let (lua, _ctx) = setup();
    // A game script's environment: its own table over the engine globals,
    // safe, so the chunk's imports are resolved against it when it loads.
    let env: Table = lua.load("return setmetatable({}, { __index = getrenv() })").eval().unwrap();
    super::closures::raw_vm_debug::mark_environment_safe(&lua, env.clone()).unwrap();
    let bytecode = mlua::chunk::Compiler::new()
        .set_debug_level(2)
        .compile(r#"return function()
            local literal = { template_marker = 1, other = 2 }
            return shared, math, _G, literal
        end"#)
        .unwrap();
    let chunk = super::integrity::load_bytecode_in(&lua, "=Workspace.Probe", &[], &bytecode, Some(&env)).unwrap();
    let read: Function = chunk.call(()).unwrap();
    lua.load(r#"
        local read = ...
        local engine = getrenv()
        local a, b, c, made = read()
        assert(a == engine.shared and b == engine.math and c == engine._G and made.template_marker == 1)
        -- The imports were resolved when the chunk loaded: a global replaced
        -- afterwards is not read again, and the tables they resolved to are
        -- among the function's constants, beside the table literal's template.
        local real = engine.shared
        engine.shared = { replaced = true }
        assert(read() == real, "imports are resolved at load")
        engine.shared = real
        local template, cached = nil, 0
        for _, value in debug.getconstants(read) do
            if type(value) == "table" then
                if rawequal(value, engine.shared) or rawequal(value, engine.math) or rawequal(value, engine._G) then
                    cached += 1
                elseif rawget(value, "template_marker") ~= nil then
                    template = value
                end
            end
        end
        assert(cached == 3 and template and not rawequal(template, made), tostring(cached))

        -- filtergc leaves out a table literal's template (a constant of the
        -- compiler's, copied each time the literal runs), and only that: the
        -- tables a script names are found, as before imports were resolved.
        local function has(list, wanted)
            for _, value in list do
                if rawequal(value, wanted) then return true end
            end
            return false
        end
        engine.shared.import_cache_marker = true
        engine._G.import_cache_marker_g = true
        assert(has(filtergc("table", { Keys = { "import_cache_marker" } }), engine.shared), "shared")
        assert(has(filtergc("table", { Keys = { "import_cache_marker_g" } }), engine._G), "_G")
        assert(has(filtergc("table", { Keys = { "floor", "sqrt", "pi" } }), engine.math), "math")
        local literals = filtergc("table", { Keys = { "template_marker" } })
        assert(has(literals, made) and not has(literals, template), "the literal's copy, not its template")
        engine.shared.import_cache_marker = nil
        engine._G.import_cache_marker_g = nil
    "#)
    .call::<()>(read)
    .unwrap();
}

/// mlua's generated `__newindex` helper as it was (the `=__mlua_newindex`
/// chunk, with `error` raising its message as it is): the reference the
/// native `__newindex` of every type is checked against.
const GENERATED_NEWINDEX: &str = r#"
    local error, isfunction = ...
    local OWN = { Instance = true, Font = true, Path2DControlPoint = true }
    local IMMUTABLE = { BrickColor = true, Color3 = true, CFrame = true, UDim = true, UDim2 = true,
        Vector2 = true, Rect = true, NumberRange = true, TweenInfo = true, Region3 = true, Ray = true,
        DateTime = true, EnumItem = true, Enum = true, Enums = true, Random = true,
        RBXScriptSignal = true, Vector3int16 = true, Vector2int16 = true,
        Region3int16 = true, NumberSequence = true, ColorSequence = true, NumberSequenceKeypoint = true,
        ColorSequenceKeypoint = true, Axes = true, Faces = true, PhysicalProperties = true }
    local NEVER_MEMBER = { EnumItem = true, Enum = true, Enums = true, Random = true,
        RBXScriptSignal = true, RBXScriptConnection = true }
    local function refuse(self, key)
        local t = typeof(self)
        if type(key) ~= "string" then
            if type(key) == "number" then
                error(tostring(key) .. " is not a valid member of " .. t)
            end
            error("invalid argument #2 (string expected, got " .. typeof(key) .. ")")
        end
        if not NEVER_MEMBER[t] and pcall(function() return self[key] end) then
            error(key .. " member of " .. t .. " is read-only and cannot be assigned to")
        end
        error(key .. " is not a valid member of " .. t)
    end
    return function (__newindex, field_setters)
        return function (self, key, value)
            local t = typeof(self)
            if t == "Instance" and type(key) ~= "string" then
                error("invalid argument #2 (string expected, got " .. typeof(key) .. ")")
            end
            if field_setters ~= nil then
                local field_setter = field_setters[key]
                if field_setter ~= nil then
                    field_setter(self, value)
                    return
                end
            end
            if IMMUTABLE[t] then
                refuse(self, key)
            end
            if OWN[t] and t ~= "Instance" and (type(key) ~= "string" or not pcall(function() return self[key] end)) then
                refuse(self, key)
            end
            if isfunction(__newindex) then
                __newindex(self, key, value)
            elseif __newindex == nil then
                if (OWN[t] and type(key) == "string") or t == "RaycastParams" or t == "OverlapParams" then
                    error(tostring(key) .. " is not a valid member of " .. t)
                end
                error("attempt to set an unknown field '" .. tostring(key) .. "'")
            else
                __newindex[key] = value
            end
        end
    end
"#;

/// Values of the host's types with a `__newindex`, by name (Luau).
const NEWINDEX_SAMPLES: &str = r#"
    local part = Instance.new("Part")
    part.Name = "P"
    part.Parent = workspace
    local samples = {
        { "Part", part }, { "Workspace", workspace }, { "DataModel", game },
        { "Folder", Instance.new("Folder") }, { "TextLabel", Instance.new("TextLabel") },
        { "CFrame", CFrame.new(1, 2, 3) }, { "Vector2", Vector2.new(1, 2) }, { "Color3", Color3.new(1, 0, 0) },
        { "UDim", UDim.new(1, 2) }, { "UDim2", UDim2.new(1, 2, 3, 4) }, { "BrickColor", BrickColor.new("Bright red") },
        { "TweenInfo", TweenInfo.new(1) }, { "Random", Random.new(1) }, { "EnumItem", Enum.Material.Plastic },
        { "Enum", Enum.Material }, { "Enums", Enum }, { "RBXScriptSignal", workspace.ChildAdded },
        { "RBXScriptConnection", workspace.ChildAdded:Connect(function() end) },
        { "NumberRange", NumberRange.new(1, 2) }, { "Rect", Rect.new(1, 2, 3, 4) },
        { "Region3", Region3.new(Vector3.new(), Vector3.new(1, 1, 1)) }, { "Ray", Ray.new(Vector3.new(), Vector3.new(1, 0, 0)) },
        { "DateTime", DateTime.now() }, { "Vector3int16", Vector3int16.new(1, 2, 3) }, { "Vector2int16", Vector2int16.new(1, 2) },
        { "NumberSequence", NumberSequence.new(1) }, { "ColorSequence", ColorSequence.new(Color3.new()) },
        { "NumberSequenceKeypoint", NumberSequenceKeypoint.new(0, 1) },
        { "ColorSequenceKeypoint", ColorSequenceKeypoint.new(0, Color3.new()) },
        { "Axes", Axes.new(Enum.Axis.X) }, { "Faces", Faces.new(Enum.NormalId.Top) },
        { "PhysicalProperties", PhysicalProperties.new(1, 0.3, 0.5) },
        { "RaycastParams", RaycastParams.new() }, { "OverlapParams", OverlapParams.new() },
        { "Font", Font.new("rbxasset://fonts/families/SourceSansPro.json") },
    }
    if Path2DControlPoint then samples[#samples + 1] = { "Path2DControlPoint", Path2DControlPoint.new() } end
"#;

#[test]
fn every_types_newindex_is_one_native_function_answering_what_the_generated_helper_answered() {
    let (lua, _ctx) = setup();
    let generator: Function = lua
        .load(GENERATED_NEWINDEX)
        .set_name("=__mlua_newindex")
        .call((
            lua.load("return function(message) error(message, 0) end").eval::<Function>().unwrap(),
            lua.load("return function(value) return type(value) == 'function' end").eval::<Function>().unwrap(),
        ))
        .unwrap();
    // The native __newindex of every sample's type, with the reference helper
    // made from the same two values the native one holds.
    let pairs: Table = lua
        .load(format!("{NEWINDEX_SAMPLES}\nlocal out = {{}}\nfor _, s in samples do out[#out + 1] = {{ s[1], s[2], getrawmetatable(s[2]).__newindex }} end\nreturn out"))
        .eval()
        .unwrap();
    let mut checked = 0;
    for pair in pairs.sequence_values::<Table>() {
        let pair = pair.unwrap();
        let name: String = pair.get(1).unwrap();
        let native: Function = pair.get(3).unwrap();
        assert_eq!(native.info().what, "C", "{name}: __newindex is a C function");
        let own = upvalue(&lua, &native, 1).expect("upvalue 1 is the type's own __newindex");
        let setters = upvalue(&lua, &native, 2).expect("upvalue 2 is the type's field setters");
        assert!(upvalue(&lua, &native, 3).is_none(), "{name}: two upvalues");
        assert!(matches!(own, Value::Nil | Value::Table(_) | Value::Function(_)), "{name}: {own:?}");
        assert!(matches!(setters, Value::Nil | Value::Table(_)), "{name}: {setters:?}");
        let reference: Function = generator.call((own, setters)).unwrap();
        pair.set(4, reference).unwrap();
        checked += 1;
    }
    assert!(checked >= 34, "{checked}");
    lua.load(format!(r#"{COMPARE}
        local pairs = ...
        local keys = {{ "Name", "X", "Magnitude", "R", "Nope", "Value", "Transparency", "Anchored", "Archivable",
            "FilterType", "FilterDescendantsInstances", "CollisionGroup", "Weight", "Style", "Family",
            "Time", "Min", "Scale", "Offset", "Connected", "Width", "", "name", 1, 1.5, -0, true, {{}}, Vector3.new(1, 2, 3) }}
        local values = {{ 1, "x", true, false, Vector3.new(), Enum.FontWeight.Bold, {{}} }}
        local compared = 0
        local foreign = {{ {{}}, 5, "s", newproxy(true) }}
        for _, pair in pairs do
            local name, sample, native, reference = pair[1], pair[2], pair[3], pair[4]
            for _, key in keys do
                for _, value in values do
                    same(name .. "[" .. tostring(key) .. "] = " .. tostring(value), native, reference, sample, key, value)
                    compared += 1
                end
            end
            -- Called directly with a value of another type (or none), as
            -- getrawmetatable(x).__newindex(y, k, v) does.
            for _, other in foreign do
                same(name .. " on " .. typeof(other), native, reference, other, "X", 1)
                same(name .. " on " .. typeof(other) .. " [1]", native, reference, other, 1, 1)
            end
            same(name .. " with no key", native, reference, sample)
            same(name .. " on nothing", native, reference)
        end
        assert(compared >= 34 * 29 * 7, compared)
    "#))
    .call::<()>(pairs)
    .unwrap();
}

#[test]
fn assignments_raise_the_engine_messages_at_the_line_that_assigned() {
    let (lua, _ctx) = setup();
    lua.load(r#"
        local function fails(f, expected, positioned)
            local ok, message = pcall(f)
            assert(not ok, expected)
            local line = debug.info(f, "l")
            local want = positioned and ("Workspace.LocalScript:" .. line .. ": " .. expected) or expected
            assert(message == want, tostring(message) .. " ~= " .. want)
        end
        local part = Instance.new("Part")
        fails(function() part[{}] = 1 end, "invalid argument #2 (string expected, got table)", true)
        fails(function() part[Vector3.new()] = 1 end, "invalid argument #2 (string expected, got Vector3)", true)
        fails(function() part[1] = 1 end, "invalid argument #2 (string expected, got number)", true)
        fails(function() part.NotAProp = 1 end, 'NotAProp is not a valid member of Part "Part"', false)
        local cf = CFrame.new()
        fails(function() cf.X = 1 end, "X member of CFrame is read-only and cannot be assigned to", false)
        fails(function() cf.Nope = 1 end, "Nope is not a valid member of CFrame", false)
        fails(function() cf[1] = 1 end, "1 is not a valid member of CFrame", false)
        fails(function() cf[1.5] = 1 end, "1.5 is not a valid member of CFrame", false)
        fails(function() cf[{}] = 1 end, "invalid argument #2 (string expected, got table)", true)
        local v2 = Vector2.new()
        fails(function() v2.X = 1 end, "X member of Vector2 is read-only and cannot be assigned to", false)
        fails(function() Color3.new().R = 1 end, "R member of Color3 is read-only and cannot be assigned to", false)
        fails(function() Enum.Material.Plastic.Name = "x" end, "Name is not a valid member of EnumItem", false)
        fails(function() Enum.Material.Plastic.Nope = "x" end, "Nope is not a valid member of EnumItem", false)
        fails(function() workspace.ChildAdded.X = 1 end, "X is not a valid member of RBXScriptSignal", false)
        fails(function() Random.new(1).Seed = 1 end, "Seed is not a valid member of Random", false)
        fails(function() RaycastParams.new().Nope = 1 end, "Nope is not a valid member of RaycastParams", false)
        fails(function() OverlapParams.new().Nope = 1 end, "Nope is not a valid member of OverlapParams", false)
        local font = Font.new("rbxasset://fonts/families/SourceSansPro.json")
        fails(function() font.Nope = 1 end, "Nope is not a valid member of Font", false)
        fails(function() font[1] = 1 end, "1 is not a valid member of Font", false)
        -- Writes that are allowed still go through.
        part.Name = "Q"
        part.Transparency = 0.5
        part.Anchored = true
        part.CFrame = CFrame.new(1, 2, 3)
        assert(part.Name == "Q" and part.Transparency == 0.5 and part.Anchored and part.Position == Vector3.new(1, 2, 3))
        font.Weight = Enum.FontWeight.Bold
        assert(font.Weight == Enum.FontWeight.Bold)
        local params = RaycastParams.new()
        params.FilterDescendantsInstances = { part }
        assert(params.FilterDescendantsInstances[1] == part)
    "#)
    .set_name("=Workspace.LocalScript")
    .exec()
    .unwrap();
}

#[test]
fn a_failed_assignment_shows_one_native_frame_and_no_helper_to_the_script() {
    let (lua, _ctx) = setup();
    lua.load(r#"
        -- What a game script's error handler sees between itself and the
        -- line that assigned: on Roblox the one C function that refused it.
        local function frames(f)
            local out = {}
            xpcall(f, function()
                for level = 2, 3 do
                    local s, l, n = debug.info(level, "sln")
                    out[#out + 1] = tostring(s) .. ":" .. tostring(l) .. ":" .. tostring(n)
                end
            end)
            return out
        end
        local part = Instance.new("Part")
        local cf = CFrame.new()
        for _, case in {
            { function() cf.X = 1 end, "cf.X" },
            { function() cf[{}] = 1 end, "cf[{}]" },
            { function() part.NotAProp = 1 end, "part.NotAProp" },
            { function() part[{}] = 1 end, "part[{}]" },
            { function() Enum.Material.Plastic.Name = "x" end, "EnumItem.Name" },
            { function() RaycastParams.new().Nope = 1 end, "RaycastParams.Nope" },
        } do
            local f, what = case[1], case[2]
            local seen = frames(f)
            assert(seen[1] == "[C]:-1:", what .. ": " .. tostring(seen[1]))
            assert(seen[2] == "Workspace.LocalScript:" .. debug.info(f, "l") .. ":", what .. ": " .. tostring(seen[2]))
            local _, trace = xpcall(f, debug.traceback)
            assert(not string.find(trace, "__mlua", 1, true) and not string.find(trace, "refuse", 1, true), trace)
        end
    "#)
    .set_name("=Workspace.LocalScript")
    .exec()
    .unwrap();
}

#[test]
fn newindex_metamethods_are_c_functions_to_the_debug_library() {
    let (lua, _ctx) = setup();
    lua.load(r#"
        for _, value in { game, Instance.new("Part"), CFrame.new(), Vector2.new(), Color3.new(), UDim2.new(),
            BrickColor.new("Bright red"), TweenInfo.new(1), Random.new(1), Enum.Material.Plastic, Enum.Material,
            workspace.ChildAdded } do
            local f = getrawmetatable(value).__newindex
            local what = typeof(value) .. ".__newindex"
            assert(iscclosure(f) and not islclosure(f), what)
            assert(debug.info(f, "s") == "[C]" and debug.info(f, "l") == -1, what)
            -- A C function has no constants, upvalues or prototypes to read
            -- or replace: no script can change what every write does.
            assert(not pcall(debug.getconstants, f), what)
            assert(not pcall(debug.getupvalues, f), what)
            assert(not pcall(debug.getprotos, f), what)
            assert(not pcall(debug.setupvalue, f, 1, print), what)
            assert(not pcall(debug.setconstant, f, 1, "x"), what)
        end
        local part = Instance.new("Part")
        part.Name = "still"
        assert(part.Name == "still")
    "#)
    .exec()
    .unwrap();
}

/// mlua's generated `__index` helper as it was (the `=__mlua_index` chunk),
/// the reference the native `__index` of every datatype is checked against.
const GENERATED_INDEX: &str = r#"
    local error, isfunction, istable, isnamecall, selftype, memberfor = ...
    local FRESH = { Vector2 = true, Color3 = true, UDim2 = true, Random = true, DateTime = true, CFrame = true,
        RBXScriptSignal = true, RBXScriptConnection = true }
    local QUOTED = { BrickColor = true, Path2DControlPoint = true, NumberRange = true, Rect = true,
        TweenInfo = true, UDim = true, Font = true, PhysicalProperties = true, Faces = true, Axes = true,
        Vector3int16 = true, NumberSequence = true, ColorSequence = true, NumberSequenceKeypoint = true,
        PathWaypoint = true, CatalogSearchParams = true }
    local COERCE = { Instance = true, Enums = true, Enum = true, EnumItem = true,
        RBXScriptSignal = true, RBXScriptConnection = true }
    local STRICT = { Color3 = true, CFrame = true, UDim2 = true, Vector2 = true, DateTime = true,
        Random = true, Ray = true, Region3 = true, Vector3int16 = true, Vector2int16 = true,
        Region3int16 = true, NumberSequence = true, ColorSequence = true, NumberSequenceKeypoint = true,
        ColorSequenceKeypoint = true, Axes = true, Faces = true, PhysicalProperties = true }
    local function ruled(t)
        return QUOTED[t] or COERCE[t] or STRICT[t]
    end
    local function badkey(self, key)
        local t = typeof(self)
        if not ruled(t) then
            return key
        end
        local kt = type(key)
        if kt == "number" then
            if QUOTED[t] then
                error("'" .. tostring(key) .. "' is not a valid member of " .. t)
            elseif COERCE[t] then
                return tostring(key)
            end
        end
        error("invalid argument #2 (string expected, got " .. typeof(key) .. ")")
    end
    local function unknown(self, key)
        local t = typeof(self)
        if type(key) ~= "string" then
            return nil
        end
        if QUOTED[t] then
            error("'" .. key .. "' is not a valid member of " .. t)
        end
        error(key .. " is not a valid member of " .. t)
    end
    return function (__index, field_getters, methods, typename, metatable)
        local fresh = FRESH[typename] == true
        local function refuse(key, got)
            if type(key) == "string" then
                error("invalid argument #1 to '" .. key .. "' (" .. typename .. " expected, got " .. got .. ")")
            end
            error("invalid argument #1 (" .. typename .. " expected, got " .. got .. ")")
        end
        local function checkself(self, key)
            local got = selftype(self, metatable)
            if got ~= nil then
                refuse(key, got)
            end
        end
        if field_getters ~= nil and methods == nil and istable(__index) then
            return function (self, key)
                if type(key) ~= "string" then
                    checkself(self, key)
                    key = badkey(self, key)
                end
                local field_getter = field_getters[key]
                if field_getter ~= nil then
                    return field_getter(self)
                end
                local value, got = memberfor(__index[key], self, metatable, fresh)
                if got ~= nil then
                    refuse(key, got)
                end
                if value == nil then
                    unknown(self, key)
                end
                return value
            end
        end
        local instance = typename == "Instance"
        return function (self, key)
            if type(key) ~= "string" then
                checkself(self, key)
                key = badkey(self, key)
            end
            if field_getters ~= nil then
                local field_getter = field_getters[key]
                if field_getter ~= nil then
                    local value = field_getter(self)
                    if instance and not isfunction(value) and isnamecall(key) then
                        error("unreachable for datatypes")
                    end
                    return value
                end
            end
            if methods ~= nil then
                local method = methods[key]
                if method ~= nil then
                    local value, got = memberfor(method, self, metatable, fresh)
                    if got ~= nil then
                        refuse(key, got)
                    end
                    return value
                end
            end
            if isfunction(__index) then
                return __index(self, key)
            elseif __index == nil then
                checkself(self, key)
                unknown(self, key)
                error(tostring(key) .. " is not a valid member of " .. typeof(self))
            else
                local value, got = memberfor(__index[key], self, metatable, fresh)
                if got ~= nil then
                    refuse(key, got)
                end
                if value == nil and ruled(typeof(self)) then
                    unknown(self, key)
                end
                return value
            end
        end
    end
"#;

unsafe extern "C-unwind" {
    fn rove_vm_member_for(state: *mut ffi::lua_State) -> c_int;
    fn rove_userdata_type_metatable(state: *mut ffi::lua_State, index: c_int) -> *const std::ffi::c_void;
    fn rove_value_typename(state: *mut ffi::lua_State, index: c_int, len: *mut usize) -> *const std::os::raw::c_char;
}

/// The generated helper's `selftype`: nil for a value made with the metatable
/// at 2, else what the value is.
unsafe extern "C-unwind" fn reference_selftype(state: *mut ffi::lua_State) -> c_int {
    let made_with = rove_userdata_type_metatable(state, 1);
    if !made_with.is_null() && made_with == ffi::lua_topointer(state, 2) {
        ffi::lua_pushnil(state);
    } else {
        let mut len = 0usize;
        let name = rove_value_typename(state, 1, &mut len);
        ffi::lua_pushlstring(state, name, len);
    }
    1
}

#[test]
fn every_datatypes_index_is_one_native_function_answering_what_the_generated_helper_answered() {
    let (lua, _ctx) = setup();
    let (selftype, memberfor): (Function, Function) = unsafe {
        lua.exec_raw((), |state| {
            ffi::lua_pushcfunction(state, reference_selftype);
            ffi::lua_pushcfunction(state, rove_vm_member_for);
        })
    }
    .unwrap();
    let generator: Function = lua
        .load(GENERATED_INDEX)
        .set_name("=__mlua_index")
        .call((
            lua.load("return function(message) error(message, 0) end").eval::<Function>().unwrap(),
            lua.load("return function(value) return type(value) == 'function' end").eval::<Function>().unwrap(),
            lua.load("return function(value) return type(value) == 'table' end").eval::<Function>().unwrap(),
            lua.load("return function() return false end").eval::<Function>().unwrap(),
            selftype,
            memberfor,
        ))
        .unwrap();
    let pairs: Table = lua
        .load(format!("{NEWINDEX_SAMPLES}\nlocal out = {{}}\nfor _, s in samples do if typeof(s[2]) ~= 'Instance' then out[#out + 1] = {{ s[1], s[2], getrawmetatable(s[2]).__index }} end end\nreturn out"))
        .eval()
        .unwrap();
    let mut checked = 0;
    for pair in pairs.sequence_values::<Table>() {
        let pair = pair.unwrap();
        let name: String = pair.get(1).unwrap();
        let Value::Function(mut native) = pair.get::<Value>(3).unwrap() else {
            continue;
        };
        assert_eq!(native.info().what, "C", "{name}: __index is a C function");
        // A datatype front end (CFrame, ...) holds the native __index it
        // stands in front of.
        if upvalue(&lua, &native, 6).is_none() {
            match upvalue(&lua, &native, 1) {
                Some(Value::Function(inner)) if upvalue(&lua, &inner, 6).is_some() => native = inner,
                _ => continue,
            }
        }
        assert_eq!(native.info().what, "C", "{name}: the native __index");
        let ups: Vec<Value> = (1..=5).map(|i| upvalue(&lua, &native, i).unwrap()).collect();
        assert!(upvalue(&lua, &native, 7).is_none(), "{name}: six upvalues");
        let reference: Function = generator.call(MultiValue::from_vec(ups)).unwrap();
        pair.set(3, native).unwrap();
        pair.set(4, reference).unwrap();
        checked += 1;
    }
    assert!(checked >= 25, "{checked}");
    lua.load(format!(r#"{COMPARE}
        local pairs = ...
        local keys = {{ "X", "Y", "Magnitude", "Unit", "R", "G", "Position", "LookVector", "Name", "Value", "EnumType",
            "Lerp", "Dot", "Inverse", "ToHSV", "NextNumber", "Connect", "Wait", "Once", "Disconnect", "Connected",
            "Min", "Max", "Scale", "Offset", "Time", "Envelope", "Keypoints", "Width", "Height", "Weight", "Family",
            "FilterType", "Nope", "nope", "", "x", "magnitude", "GetEnumItems", "Plastic", "Material",
            1, 1.5, -0, 0, true, {{}}, Vector3.new(1, 2, 3) }}
        local compared = 0
        local foreign = {{ {{}}, 5, "s", newproxy(true), Instance.new("Part") }}
        -- A getter may build a fresh table (NumberSequence.Keypoints): compared by size.
        local function shape(...)
            local t = table.pack(...)
            for i = 1, t.n do
                if type(t[i]) == "table" then t[i] = "table#" .. #t[i] end
            end
            return table.unpack(t, 1, t.n)
        end
        local function alike(what, fast, slow, ...)
            local a = bits(shape(pcall(fast, ...)))
            local b = bits(shape(pcall(slow, ...)))
            if a ~= b then error(what .. ": " .. a .. " ~= " .. b, 0) end
        end
        for _, pair in pairs do
            local name, sample, native, reference = pair[1], pair[2], pair[3], pair[4]
            for _, key in keys do
                alike(name .. "[" .. tostring(key) .. "]", native, reference, sample, key)
                compared += 1
            end
            for _, other in foreign do
                same(name .. " on " .. typeof(other), native, reference, other, "X")
                same(name .. " on " .. typeof(other) .. " Nope", native, reference, other, "Nope")
                same(name .. " on " .. typeof(other) .. " [1]", native, reference, other, 1)
                same(name .. " on " .. typeof(other) .. " [{{}}]", native, reference, other, {{}})
            end
            same(name .. " with no key", native, reference, sample)
            same(name .. " on nothing", native, reference)
        end
        assert(compared >= 25 * 48, compared)
        -- Methods handed out fresh stay fresh; the others are the same function.
        local v = Vector2.new(1, 2)
        assert(v.Dot ~= v.Dot and v:Dot(Vector2.new(1, 0)) == 1)
        assert(workspace.ChildAdded.Connect ~= workspace.ChildAdded.Connect)
        local seq = NumberSequence.new(1)
        assert(seq.Keypoints[1].Value == 1)
    "#))
    .call::<()>(pairs)
    .unwrap();
}

#[test]
fn a_failed_datatype_lookup_shows_one_native_frame_and_no_helper_to_the_script() {
    let (lua, _ctx) = setup();
    lua.load(r#"
        local function frames(f)
            local out = {}
            xpcall(f, function()
                for level = 2, 3 do
                    local s, l, n = debug.info(level, "sln")
                    out[#out + 1] = tostring(s) .. ":" .. tostring(l) .. ":" .. tostring(n)
                end
            end)
            return out
        end
        local v2, c3, rng = Vector2.new(), Color3.new(), Random.new(1)
        for _, case in {
            { function() return v2.Nope end, "Vector2.Nope", "Nope is not a valid member of Vector2" },
            { function() return c3.Nope end, "Color3.Nope", "Nope is not a valid member of Color3" },
            { function() return rng.Nope end, "Random.Nope", "Nope is not a valid member of Random" },
            { function() return UDim2.new().Nope end, "UDim2.Nope", "Nope is not a valid member of UDim2" },
            { function() return BrickColor.new("Bright red").Nope end, "BrickColor.Nope", "'Nope' is not a valid member of BrickColor" },
            { function() return TweenInfo.new(1)[1] end, "TweenInfo[1]", "'1' is not a valid member of TweenInfo" },
            { function() return workspace.ChildAdded.Nope end, "RBXScriptSignal.Nope", "Nope is not a valid member of RBXScriptSignal" },
        } do
            local f, what, message = case[1], case[2], case[3]
            local ok, got = pcall(f)
            assert(not ok and got == message, what .. ": " .. tostring(got))
            local seen = frames(f)
            assert(seen[1] == "[C]:-1:", what .. ": " .. tostring(seen[1]))
            assert(seen[2] == "Workspace.LocalScript:" .. debug.info(f, "l") .. ":", what .. ": " .. tostring(seen[2]))
            local _, trace = xpcall(f, debug.traceback)
            assert(not string.find(trace, "__mlua", 1, true) and not string.find(trace, "unknown", 1, true), trace)
        end
        -- A non-string key is refused at the line that indexed.
        local ok, message = pcall(function() return v2[{}] end)
        assert(not ok and string.match(message, "^Workspace%.LocalScript:%d+: invalid argument #2 %(string expected, got table%)$"), message)
        -- A self that is no value of the type, at the line that indexed.
        ok, message = pcall(function() return getrawmetatable(v2).__index({}, "X") end)
        assert(not ok and string.match(message, "^Workspace%.LocalScript:%d+: invalid argument #1 to 'X' %(Vector2 expected, got table%)$"), message)
        for _, value in { Vector2.new(), Color3.new(), UDim2.new(), BrickColor.new("Bright red"), TweenInfo.new(1), Random.new(1),
            Enum.Material.Plastic, Enum.Material, workspace.ChildAdded } do
            local f = getrawmetatable(value).__index
            local what = typeof(value) .. ".__index"
            assert(iscclosure(f) and not islclosure(f), what)
            assert(not pcall(debug.getconstants, f) and not pcall(debug.getupvalues, f), what)
            assert(not pcall(debug.setupvalue, f, 1, print), what)
        end
    "#)
    .set_name("=Workspace.LocalScript")
    .exec()
    .unwrap();
}
