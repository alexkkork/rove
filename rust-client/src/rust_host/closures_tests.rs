use super::closures;
use mlua::{Lua, Thread, UserData, UserDataMethods};
use std::{cell::RefCell, rc::Rc};

struct ClosureReceiver;

impl UserData for ClosureReceiver {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("GetService", |_, _, name: String| Ok(name));
    }
}

fn runtime() -> Lua {
    let lua = Lua::new();
    closures::install(&lua).expect("closure bindings install");
    lua
}

#[test]
fn function_metadata_vararg_flag_is_numeric_and_matches_the_function() {
    let lua = runtime();
    let (fixed, variadic, parameters): (i64, i64, i64) = lua
        .load(
            r#"
        local fixed = debug.getinfo(function(a,b) return a,b end)
        local variadic = debug.getinfo(function(a,...) return a,... end)
        assert(type(fixed.is_vararg) == 'number' and type(variadic.is_vararg) == 'number')
        return fixed.is_vararg, variadic.is_vararg, variadic.numparams
    "#,
        )
        .eval()
        .unwrap();
    assert_eq!((fixed, variadic, parameters), (0, 1, 1));
}

#[test]
fn environments_and_closure_kind_use_current_luau_functions() {
    let lua = runtime();
    let (env_is_global, local_environment_works, c, l): (bool, bool, bool, bool) = lua
        .load(
            r#"
            local f = function() return marker end
            local env = { marker = 42 }
            setfenv(f, env)
            return getfenv(0) == _G, f() == 42, iscclosure(print), islclosure(f)
        "#,
        )
        .eval()
        .expect("environment and closure kind checks");
    assert!(env_is_global && local_environment_works && c && l);
}

#[test]
fn function_metadata_clone_and_upvalue_read_write_are_real() {
    let lua = runtime();
    let value: (String, bool, i64, i64, bool, i64, i64) = lua
        .load(
            r#"
            local function factory(first, second)
                return function() return first, second end
            end
            local f = factory(11, 17)
            local copied = clonefunction(f)
            local info = debug.getinfo(f)
            local original1, original2 = getupvalue(f, 1), getupvalue(f, 2)
            local changed1 = debug.setupvalue(f, 1, 29)
            local changed2 = debug.setupvalue(f, 2, 31)
            local a, b = f()
            local old_a, old_b = copied()
            return info.what, type(info.source) == "string", original1, original2,
                changed1 and changed2 and a == 29 and b == 31,
                old_a, old_b
        "#,
        )
        .eval()
        .expect("function metadata and upvalue checks");
    assert_eq!(value.0, "Lua");
    assert!(value.1);
    assert_eq!((value.2, value.3), (11, 17));
    assert!(value.4, "setupvalue must return true for existing slots");
    assert_eq!((value.5, value.6), (11, 17));
}

#[test]
fn debug_getupvalue_accepts_a_live_stack_level() {
    let lua = runtime();
    let (same_value, c_closure_rejected): (bool, bool) = lua
        .load(
            r#"
            local captured = { marker = 17 }
            local function inspect()
                -- Referencing captured guarantees it is an upvalue of this
                -- active frame; level 1 means the current Luau function.
                return captured == debug.getupvalue(1, 1),
                    not pcall(debug.getupvalue, print, 1)
            end
            return inspect()
        "#,
        )
        .eval()
        .expect("debug.getupvalue reads function and active-frame targets");
    assert!(same_value && c_closure_rejected);
}

#[test]
fn upvalue_indices_are_one_based_and_out_of_range_is_explicit() {
    let lua = runtime();
    let (get_fails, setup_result, zero_fails): (bool, bool, bool) = lua
        .load(
            r#"
            local captured = 5
            local f = function() return captured end
            local get_ok = pcall(getupvalue, f, 2)
            local setup_ok = pcall(debug.setupvalue, f, 2, 8)
            local zero_ok = pcall(debug.setupvalue, f, 0, 8)
            return not get_ok, setup_ok, not zero_ok
        "#,
        )
        .eval()
        .expect("invalid upvalue paths return the documented outcome");
    assert!(get_fails, "missing getupvalue slot must raise an error");
    // Myriad (UNC): setting a missing slot errors, like reading one.
    assert!(!setup_result, "missing setupvalue slot must raise an error");
    assert!(zero_fails, "upvalue slots are one-based");
}

#[test]
fn setfenv_matches_official_function_and_thread_semantics() {
    let lua = runtime();
    let result: (bool, bool, bool) = lua
        .load(
            r#"
            local env = {}
            local f = function() end
            local returned = setfenv(f, env)
            local old = getfenv(0)
            local set_thread = setfenv(0, env) == nil and getfenv(0) == env
            setfenv(0, old)
            return returned == f, set_thread, not pcall(setfenv, print, env)
        "#,
        )
        .eval()
        .expect("official setfenv function/thread semantics");
    assert!(result.0 && result.1 && result.2);
}

#[test]
fn stack_debug_and_environment_helpers_accept_integral_float_levels() {
    let lua = runtime();
    let result: (bool, bool, bool, bool) = lua
        .load(
            r#"
            local info_ok = (function()
                local info = debug.getinfo(1.0)
                return info ~= nil and info.func ~= nil and info.currentline >= 0
            end)()
            local env = {marker=23}
            local function read_after_stack_set()
                setfenv(1.0, env)
                return marker
            end
            local stack_env_ok = read_after_stack_set() == 23
            local old = getfenv(0.0)
            setfenv(0.0, env)
            local thread_env_ok = getfenv(0.0) == env
            setfenv(0, old)
            -- Roblox runs Luau's getfenv, which truncates a fractional level.
            local fraction_ok = pcall(getfenv, 1.5)
            return info_ok, stack_env_ok, thread_env_ok, fraction_ok
        "#,
        )
        .eval()
        .expect("stack metadata and environment level behavior");
    assert!(result.0 && result.1 && result.2 && result.3);
}

#[test]
fn getupvalues_aliases_return_all_real_captures() {
    let lua = runtime();
    let values: (i64, i64, i64, i64) = lua
        .load(
            r#"
            local function factory(a, b)
                return function() return a, b end
            end
            local f = factory(12, 34)
            local a, b = debug.getupvalues(f), getupvals(f)
            return a[1], a[2], b[1], b[2]
        "#,
        )
        .eval()
        .expect("upvalue aliases");
    assert_eq!(values, (12, 34, 12, 34));
}

#[test]
fn current_thread_and_thread_environment_helpers_use_this_vm() {
    let lua = runtime();
    let result: (bool, bool, bool, bool) = lua
        .load(
            r#"
            local thread = coroutine.create(function()
                return getcurrentthread() == coroutine.running()
            end)
            local resumed, same_thread = coroutine.resume(thread)
            local env = gettenv(thread)
            local all = getallthreads()
            return resumed, same_thread, type(env) == "table", type(all) == "table"
        "#,
        )
        .eval()
        .expect("thread environment and registry enumeration helpers");
    assert!(result.0 && result.1 && result.2 && result.3);
}

#[test]
fn newcclosure_preserves_multiple_results_errors_and_yields() {
    let lua = runtime();
    let result: (bool, bool, i64, bool, String, bool, bool, i64, bool) = lua
        .load(
            r#"
            local wrapped = newcclosure(function(a, b)
                return a + b, nil, "tail"
            end)
            local values = table.pack(wrapped(4, 7))
            local failure = newcclosure(function() error("wrapped boom") end)
            local ok, message = pcall(failure)

            local yielding = newcclosure(function(value)
                local resumed = coroutine.yield(value + 1)
                return resumed + 2
            end)
            local thread = coroutine.create(function() return yielding(5) end)
            local first_ok, yielded = coroutine.resume(thread)
            local second_ok, returned = coroutine.resume(thread, 40)
            return isnewcclosure(wrapped), values.n == 3, values[1], values[2] == nil,
                tostring(message), not ok, first_ok, yielded, second_ok and returned == 42
        "#,
        )
        .eval()
        .expect("native closure forwarding and yield continuation");
    assert!(result.0 && result.1 && result.3 && result.5 && result.6);
    assert_eq!((result.2, result.7), (11, 6));
    assert!(result.4.contains("wrapped boom"));
    assert!(result.8);
}

#[test]
fn newcclosure_preserves_existing_c_function_identity() {
    let lua = runtime();
    let result: (bool, bool) = lua
        .load("local f=print; return newcclosure(f)==f, not isnewcclosure(f)")
        .eval()
        .expect("existing C closures are returned unchanged");
    assert!(result.0 && result.1);
}

#[test]
fn hook_clone_restore_and_executor_closure_markers_apply_to_this_vm() {
    let lua = runtime();
    // This exercises real closure identity and body replacement, including a
    // native closure target. A registry-based Lua wrapper cannot satisfy the
    // captured-reference assertions below.
    let value: (bool, bool, bool, bool, bool, bool, bool, bool, bool, bool) = lua
        .load(
            r#"
            local state = 0
            local target = function(x) state += 1; return x + 1 end
            local original = clonefunction(target)
            local old = hookfunction(target, function(x) state += 10; return x + 9 end)
            local hook_works = old(1) == 2 and target(1) == 10 and state == 11
            local ctarget = coroutine.resume
            local coriginal = clonefunction(ctarget)
            local previous = hookfunction(ctarget, function() return true, 'hooked' end)
            local copied_ok = not pcall(coriginal, {})
            local c_works = ctarget({}) == true and type(previous) == 'function'
            restorefunction(ctarget)
            local co = coroutine.create(function() return 6 end)
            local resumed, returned = ctarget(co)
            local restored_c = ctarget == coroutine.resume and resumed and returned == 6
            hookfunction(target, function(x) return x * 3 end)
            hookfunction(target, function(x) return x * 4 end)
            local stacked = target(2) == 8
            restorefunction(target)
            local restored = target(2) == 3
            local native = newcclosure(function() return 7 end)
            local clone_native = clonefunction(native)
            local tags = iscclosure(native) and iscclosure(clone_native)
                and isexecutorclosure(native) and isnewcclosure(native)
                and isexecutorclosure(isexecutorclosure)
                and not isexecutorclosure(table.concat)
                and not isexecutorclosure(function() end)
            return hook_works, original(1) == 2, c_works, copied_ok, restored_c,
                stacked, restored, tags,
                pcall(restorefunction, function() end) == false,
                iscclosure(coroutine.wrap), not islclosure(coroutine.wrap)
        "#,
        )
        .eval()
        .expect("official VM closure hooks, clones, and markers");
    assert!(value.0 && value.1 && value.2 && value.3 && value.4 && value.5 && value.6 && value.7);
    assert!(value.8 && value.9);
}

#[test]
fn closure_hooks_forward_extra_upvalues_and_lua_to_c_yields() {
    let lua = runtime();
    let values: (bool, bool, bool, bool, bool, bool) = lua
        .load(
            r#"
            local target = function(value) return value + 1 end
            local original = clonefunction(target)
            local replacement = (function(multiplier, addition)
                return function(value) return value * multiplier + addition end
            end)(4, 5)
            hookfunction(target, replacement)
            local extra_upvalues = target(3) == 17 and original(3) == 4
            restorefunction(target)
            local restored = target(3) == 4

            local yielding = function() return 'original' end
            hookfunction(yielding, coroutine.yield)
            local thread = coroutine.create(function() return yielding('pause') end)
            local first_ok, paused = coroutine.resume(thread)
            local second_ok, resumed = coroutine.resume(thread, 'continue')
            restorefunction(yielding)
            return extra_upvalues, restored, first_ok, paused == 'pause',
                second_ok, resumed == 'continue' and yielding() == 'original'
        "#,
        )
        .eval()
        .expect("closure replacement upvalue capacity and yield continuation");
    assert!(values.0 && values.1 && values.2 && values.3 && values.4 && values.5);
}

#[test]
fn hookmetamethod_updates_live_metatable_and_returns_previous_values() {
    let lua = runtime();
    let values: (bool, bool, bool, bool, bool) = lua
        .load(
            r#"
            local object = setmetatable({}, {
                __namecall = function(self, value) return 'original', value end,
            })
            local original = hookmetamethod(object, '__namecall', function(self, value)
                return getnamecallmethod(), value + 1
            end)
            local old_name, old_value = original(object, 9)

            local indexed = setmetatable({}, {})
            local previous = hookmetamethod(indexed, '__index', function(_, key)
                return 'read:' .. key
            end)
            return type(original) == 'function', original ~= nil,
                old_name == 'original' and old_value == 9,
                previous == nil and indexed.Answer == 'read:Answer',
                getnamecallmethod() == nil
        "#,
        )
        .eval()
        .expect("live metatable replacement and namecall atom");
    assert!(values.0 && values.1 && values.2 && values.3 && values.4);
}

#[test]
fn hookmetamethod_temporarily_updates_readonly_metatable_and_restores_flag() {
    let lua = runtime();
    let values: (bool, bool, bool, bool, bool) = lua
        .load(
            r#"
            local object = setmetatable({}, {__index = function() return 'old' end})
            local mt = getrawmetatable(object)
            setreadonly(mt, true)
            local old = hookmetamethod(object, '__index', function(_, key)
                return 'new:' .. key
            end)
            local readonly = isreadonly(mt)
            local blocked = not pcall(function() mt.__index = function() end end)
            return old(object, 'x') == 'old', object.x == 'new:x', readonly,
                blocked, isreadonly(mt)
        "#,
        )
        .eval()
        .expect("hooking a readonly metatable preserves its readonly state");
    assert!(values.0 && values.1 && values.2 && values.3 && values.4);
}

#[test]
fn scheduler_coroutine_wrappers_are_native_yieldable_and_keep_results() {
    let lua = Lua::new();
    let scheduler = Rc::new(RefCell::new(super::scheduler::Scheduler::new()));
    super::scheduler::install(&lua, &scheduler).expect("scheduler bindings");
    let coroutine: mlua::Table = lua.globals().get("coroutine").unwrap();
    unsafe {
        lua.exec_raw::<()>((coroutine.clone(),), |state| {
            mlua::ffi::lua_setreadonly(state, -1, 1);
        })
        .unwrap();
    }
    closures::install(&lua).expect("closure and native coroutine bindings");
    let values: (bool, bool, bool, bool, bool, bool, bool, bool, bool) = lua
        .load(
            r#"
            local co = coroutine.create(function(value)
                local resumed = coroutine.yield('paused', nil)
                return value, resumed, nil
            end)
            local first = table.pack(coroutine.resume(co, 'input'))
            local second = table.pack(coroutine.resume(co, 23))

            local wrapped = coroutine.wrap(function()
                local resumed = coroutine.yield('wrapped-wait', nil)
                return 'wrapped-done', resumed, nil
            end)
            local parent = coroutine.create(function()
                local first = table.pack(wrapped())
                local second = table.pack(wrapped(41))
                return first.n == 2 and first[1] == 'wrapped-wait' and first[2] == nil,
                    second.n == 3 and second[1] == 'wrapped-done'
                        and second[2] == 41 and second[3] == nil
            end)
            local wrap_results = table.pack(coroutine.resume(parent))

            local failing = coroutine.create(function() error('resume failure') end)
            local resume_error = table.pack(coroutine.resume(failing))
            local wrap_error = coroutine.wrap(function() error('wrap failure') end)
            local wrap_ok, wrap_message = pcall(wrap_error)
            return iscclosure(coroutine.create) and iscclosure(coroutine.resume)
                    and iscclosure(coroutine.wrap),
                not isexecutorclosure(coroutine.create)
                    and not isnewcclosure(coroutine.resume),
                first.n == 3 and first[1] and first[2] == 'paused' and first[3] == nil,
                second.n == 4 and second[1] and second[2] == 'input'
                    and second[3] == 23 and second[4] == nil,
                wrap_results.n == 3 and wrap_results[1] and wrap_results[2],
                wrap_results.n == 3 and wrap_results[3],
                resume_error.n == 2 and not resume_error[1]
                    and string.find(tostring(resume_error[2]), 'resume failure') ~= nil,
                not wrap_ok and string.find(tostring(wrap_message), 'wrap failure') ~= nil,
                isreadonly(coroutine)
        "#,
        )
        .eval()
        .expect("native coroutine adapters preserve scheduler results, errors, and yields");
    assert!(
        values.0 && values.1 && values.2 && values.3 && values.4 && values.5,
        "native identity / create resume / wrap results: {values:?}"
    );
    assert!(values.6 && values.7 && values.8);
}

#[test]
fn instance_namecall_hook_forwards_index_methods_and_yields() {
    let lua = runtime();
    lua.globals()
        .set("game", lua.create_userdata(ClosureReceiver).unwrap())
        .unwrap();
    let values: (String, String, bool, bool) = lua
        .load(
            r#"
            local mt = getrawmetatable(game)
            mt.__index = {
                GetService = function(_, name) return name end,
                InvokeServer = function(_, value)
                    local resumed = coroutine.yield('wait:' .. value)
                    return 'reply:' .. resumed
                end,
            }
            local old
            old = hookmetamethod(game, '__namecall', function(self, ...)
                assert(getnamecallmethod() ~= nil)
                return old(self, ...)
            end)
            local service = game:GetService('Players')
            local thread = coroutine.create(function()
                return game:InvokeServer('request')
            end)
            local first_ok, yielded = coroutine.resume(thread)
            local second_ok, returned = coroutine.resume(thread, 'done')
            return service, yielded, first_ok, second_ok and returned == 'reply:done'
        "#,
        )
        .eval()
        .expect("yieldable generic namecall forwarding");
    assert_eq!(
        values,
        ("Players".into(), "wait:request".into(), true, true)
    );
}

#[test]
fn registry_aliases_return_the_current_vm_registry() {
    let lua = runtime();
    let valid: bool = lua
        .load(
            "local r=getregistry(); return type(r)=='table' and r==getreg() and r==debug.getregistry() and r==debug.getreg()",
        )
        .eval()
        .expect("registry aliases");
    assert!(valid);
}

#[test]
fn raw_metatable_helpers_bypass_protection_and_return_the_target() {
    let lua = runtime();
    let result: (bool, bool, bool) = lua
        .load(
            r#"
            local value = setmetatable({}, {__metatable="locked", old=true})
            local hidden = getmetatable(value) == "locked"
            local raw = getrawmetatable(value)
            raw.old = false
            local returned = setrawmetatable(value, {new=true}) == value
            return hidden and raw.old == false, returned,
                debug.getmetatable(value).new == true
        "#,
        )
        .eval()
        .expect("raw metatable aliases");
    assert!(result.0 && result.1 && result.2);
}

#[test]
fn readonly_helpers_toggle_luau_table_write_protection() {
    let lua = runtime();
    let result: (bool, bool, bool, bool) = lua
        .load(
            r#"
            local value = {}
            local before = not isreadonly(value)
            setreadonly(value, true)
            local blocked = isreadonly(value) and not pcall(function() value.x=1 end)
            setreadonly(value, false)
            value.x = 2
            return before, blocked, not isreadonly(value), value.x == 2
        "#,
        )
        .eval()
        .expect("readonly table controls");
    assert!(result.0 && result.1 && result.2 && result.3);
}

#[test]
fn profiler_spans_are_nested_and_validate_limits() {
    let lua = runtime();
    // Roblox (checked with oc-luau): an unmatched profileend succeeds (it
    // only logs), long labels are accepted, and a missing/nil label has its
    // own message.
    let result: (bool, bool, bool, String) = lua
        .load(
            r#"
            local unmatched = pcall(debug.profileend)
            debug.profilebegin("outer")
            debug.profilebegin("inner")
            debug.profileend()
            debug.profileend()
            local extra = pcall(debug.profileend)
            local long = pcall(debug.profilebegin, string.rep("x", 1000))
            debug.profileend()
            local _, missing = pcall(debug.profilebegin)
            return unmatched, extra, long, missing
        "#,
        )
        .eval()
        .expect("profile span balance and label rules");
    assert!(result.0 && result.1 && result.2);
    assert_eq!(
        result.3,
        "debug.profilebegin(string) parameter must be string, got an unexpected type. Not opening profile block."
    );
}

#[test]
fn profiler_report_tracks_completed_local_vm_spans() {
    let lua = runtime();
    lua.load(
        r#"
        profile_thread = getcurrentthread()
        debug.profilebegin("local probe")
        debug.profileend()
    "#,
    )
    .exec()
    .expect("profile span");
    let thread: Thread = lua.globals().get("profile_thread").unwrap();
    let report = closures::raw_vm_debug::profiler_report(&lua, &thread)
        .expect("read local profiler report")
        .expect("report exists");
    assert_eq!(report.completed, 1);
    assert_eq!(
        report.by_label.get("local probe").map(|entry| entry.0),
        Some(1)
    );
    assert!(report.elapsed_seconds >= 0.0);
}

#[test]
fn memory_category_helpers_use_named_local_vm_categories() {
    let lua = runtime();
    // Roblox (checked with oc-luau): setmemorycategory returns the previous
    // name, accepts long names, keeps the name per thread (a new coroutine
    // starts with its creator's) and resetmemorycategory leaves the name.
    let result: (bool, String, bool, String, String, String) = lua
        .load(
            r#"
            local valid, previous = pcall(debug.setmemorycategory, "local-category")
            debug.resetmemorycategory()
            local long = pcall(debug.setmemorycategory, string.rep("x", 1000))
            debug.setmemorycategory("A")
            local inherited
            coroutine.wrap(function()
                inherited = debug.getmemorycategory()
                debug.setmemorycategory("B")
            end)()
            return valid, previous, long, inherited, debug.getmemorycategory(),
                debug.setmemorycategory("C")
        "#,
        )
        .eval()
        .expect("memory category names");
    assert!(result.0 && result.2);
    assert!(result.1.starts_with('='), "{}", result.1);
    assert_eq!(result.3, "A");
    assert_eq!(result.4, "A");
    assert_eq!(result.5, "A");
}

#[test]
fn public_local_debug_apis_read_and_write_active_luau_locals() {
    let lua = runtime();
    let result: (bool, bool, bool, bool, bool) = lua
        .load(
            r#"
            local function inspect(argument)
                local before = debug.getstack(1, 1)
                local locals = debug.getstack(1)
                local valid = validlevel(1.0) and isvalidlevel(1)
                local callstack = debug.getcallstack()
                local visible = locals[1] == argument and callstack[2].func == inspect
                debug.setstack(1, 1, 41)
                return before == 9, visible, valid, argument == 41,
                    pcall(debug.getstack, 1, 100000)
            end
            return inspect(9)
        "#,
        )
        // Lua's public lua_getlocal API needs compiler-emitted local metadata.
        .set_compiler(mlua::chunk::Compiler::new().set_debug_level(2))
        .eval()
        .expect("public Lua local inspection and write");
    assert!(
        result.0 && result.1 && result.2 && result.3 && !result.4,
        "{result:?}"
    );
}

#[test]
fn loaded_authored_source_has_locals_for_public_stack_debug_apis() {
    let lua = runtime();
    super::integrity::install(&lua).expect("integrity loader install");
    let function = super::integrity::load_source(
        &lua,
        "=authored-stack-debug-test",
        r#"
            local function inspect(argument)
                local before = debug.getstack(1, 1)
                debug.setstack(1, 1, 41)
                return before == 9 and argument == 41
            end
            return inspect(9)
        "#,
    )
    .expect("authored source compiles with local debug metadata");
    assert!(function
        .call::<bool>(())
        .expect("public stack APIs inspect real loaded-source locals"));
}

#[test]
fn stack_helpers_address_temporary_registers_without_local_names() {
    let lua = runtime();
    let marker = lua.create_table().unwrap();
    lua.globals().set("stack_marker", marker.clone()).unwrap();
    let result: bool = lua
        .load(
            r#"
            local function inspect()
                -- Force the compiler to reserve VM registers beyond the
                -- source locals in this frame.
                local holder = (function(a, b, c, d, e, f, g, h)
                    return a
                end)(1, 2, 3, 4, 5, 6, 7, 8)
                debug.setstack(1, 8, stack_marker)
                local indexed = debug.getstack(1, 8)
                local all = debug.getstack(1)
                local after_snapshot = debug.getstack(1, 8)
                collectgarbage('collect')
                return holder == 1 and indexed == stack_marker
                    and all[8] == stack_marker and after_snapshot == stack_marker
                    and stack_marker.marker == nil
            end
            return inspect()
        "#,
        )
        .eval()
        .expect("stack helpers read/write VM registers without local metadata");
    assert!(result);
    assert_eq!(marker.raw_len(), 0);
}

#[test]
fn filtergc_function_supports_name_hash_constants_upvalues_and_ignore_executor() {
    let lua = runtime();
    let exec_fn: mlua::Function = lua
        .load(
            r#"
            return (function(exec_upval)
                local function exec_named_target()
                    return "executor_only_const", 98765, exec_upval
                end
                return exec_named_target
            end)("executor_secret_upval")
        "#,
        )
        .eval()
        .expect("compile executor fixture");
    closures::mark_executor_closure(&lua, &exec_fn).expect("mark executor fixture");
    lua.globals()
        .set("__exec_named_target", exec_fn)
        .expect("store executor fixture");

    let game_fixtures: mlua::Table = lua
        .load(
            r#"
            local shared_tbl = { role = "upval_table" }
            return (function(captured_tbl, captured_num)
                local function game_alpha_target()
                    return "game_alpha_const_1", "game_alpha_const_2", 733100
                end
                local function game_upval_target()
                    return captured_tbl, captured_num, "game_beta_const"
                end
                local function pos_zero_fn() return 0 end
                local function neg_zero_fn() return -0 end
                return {
                    shared_tbl = shared_tbl,
                    alpha = game_alpha_target,
                    upval = game_upval_target,
                    pos_zero = pos_zero_fn,
                    neg_zero = neg_zero_fn,
                }
            end)(shared_tbl, 424242)
        "#,
        )
        .eval()
        .expect("compile unmarked game fixtures");
    lua.globals()
        .set("__game_fixtures", game_fixtures)
        .expect("store unmarked game fixtures");

    let ok: bool = lua
        .load(
            r#"
            local shared_tbl = __game_fixtures.shared_tbl
            local game_alpha_target = __game_fixtures.alpha
            local game_upval_target = __game_fixtures.upval
            local pos_zero_fn = __game_fixtures.pos_zero
            local neg_zero_fn = __game_fixtures.neg_zero
            __game_fixtures = nil
            _G.__keep_gc_live = {
                game_alpha_target,
                game_upval_target,
                pos_zero_fn,
                neg_zero_fn,
            }

            -- Omitted options defaults IgnoreExecutor to true and returns a 1-indexed array.
            local all_non_exec = filtergc("function")
            local saw_game_alpha, saw_exec_named, saw_filtergc = false, false, false
            for idx, fn_val in ipairs(all_non_exec) do
                assert(type(idx) == "number" and type(fn_val) == "function")
                if fn_val == game_alpha_target then saw_game_alpha = true end
                if fn_val == __exec_named_target then saw_exec_named = true end
                if fn_val == filtergc then saw_filtergc = true end
            end
            assert(saw_game_alpha, "unmarked game function must appear when options are omitted")
            assert(not saw_exec_named, "executor Lua closure must be excluded by default")
            assert(not saw_filtergc, "executor C closure must be excluded by default")

            -- IgnoreExecutor defaults to true unless explicitly false.
            assert(filtergc("function", { Name = "exec_named_target" }, true) == nil)
            assert(filtergc("function", { Name = "exec_named_target", IgnoreExecutor = true }, true) == nil)
            assert(
                filtergc("function", { Name = "exec_named_target", IgnoreExecutor = false }, true)
                    == __exec_named_target
            )
            assert(
                filtergc("function", {
                    Constants = { "executor_only_" .. "const", 98765 },
                    Upvalues = { "executor_secret_" .. "upval" },
                    IgnoreExecutor = false,
                }, true) == __exec_named_target
            )

            -- Name, Constants (safely skipping C closures like print/math.sin), Upvalues, and Hash.
            assert(filtergc("function", { Name = "game_alpha_target" }, true) == game_alpha_target)
            local alpha_prefix = tostring("game_alpha_")
            local by_consts = filtergc("function", {
                Constants = { alpha_prefix .. "const_1", alpha_prefix .. "const_2", 733100 },
            })
            assert(#by_consts == 1 and by_consts[1] == game_alpha_target)
            assert(
                filtergc("function", {
                    Constants = { alpha_prefix .. "const_1", "missing_const" },
                }, true) == nil
            )

            local by_upvals = filtergc("function", {
                Upvalues = { shared_tbl, 424242 },
            })
            assert(#by_upvals == 1 and by_upvals[1] == game_upval_target)

            local alpha_hash = getfunctionhash(game_alpha_target)
            assert(filtergc("function", { Hash = alpha_hash }, true) == game_alpha_target)
            assert(filtergc("function", { Hash = string.upper(alpha_hash) }, true) == game_alpha_target)
            assert(filtergc("function", { Hash = "not-a-sha384-digest" }, true) == nil)

            -- -0 vs +0 distinction even across integer/float representations.
            local neg_matches = filtergc("function", { Constants = { -0 } })
            local saw_neg, saw_pos = false, false
            for _, fn_val in ipairs(neg_matches) do
                if fn_val == neg_zero_fn then saw_neg = true end
                if fn_val == pos_zero_fn then saw_pos = true end
            end
            assert(saw_neg and not saw_pos, "-0 constant filter must not match +0")

            _G.__keep_gc_live = nil
            __exec_named_target = nil
            return true
        "#,
        )
        .eval()
        .expect("filtergc function filtering");
    assert!(ok);
}

#[test]
fn filtergc_table_uses_raw_inspection_ignores_hostile_metatables_and_excludes_filter_tables() {
    let lua = runtime();
    let ok: bool = lua
        .load(
            r#"
            local hostile_mt = {
                __metatable = "locked_meta",
                __index = function() error("hostile __index should not execute") end,
                __iter = function() error("hostile __iter should not execute") end,
                __eq = function() error("hostile __eq should not execute") end,
            }
            local target = {}
            target["alpha_" .. "key"] = 909
            target["beta_" .. "key"] = "unique_table_val_77"
            target["ref_" .. "key"] = hostile_mt
            setmetatable(target, hostile_mt)

            local decoy_via_index = setmetatable({}, {
                __index = function(_, key)
                    if key == "alpha_key" then return 909 end
                    if key == "beta_key" then return "unique_table_val_77" end
                    if key == "ref_key" then return hostile_mt end
                    return nil
                end,
            })
            _G.__keep_tables_live = { target, decoy_via_index }

            -- Omitted options returns all live GC tables including target.
            local all_tables = filtergc("table")
            local saw_target = false
            for _, tbl in ipairs(all_tables) do
                if rawequal(tbl, target) then saw_target = true; break end
            end
            assert(saw_target)

            -- Raw metatable match bypasses __metatable protection.
            local by_mt = filtergc("table", { Metatable = hostile_mt })
            assert(#by_mt == 1 and rawequal(by_mt[1], target))
            assert(rawequal(filtergc("table", { Metatable = hostile_mt }, true), target))

            -- Raw Keys, Values, and KeyValuePairs do not trigger __index/__iter/__eq and skip decoy.
            local by_keys = filtergc("table", { Keys = { "alpha_key", "beta_key", "ref_key" } })
            assert(#by_keys == 1 and rawequal(by_keys[1], target))

            local by_vals = filtergc("table", { Values = { "unique_table_val_77", hostile_mt } })
            assert(#by_vals == 1 and rawequal(by_vals[1], target))

            local by_kv = filtergc("table", {
                KeyValuePairs = { alpha_key = 909, beta_key = "unique_table_val_77" },
            })
            assert(#by_kv == 1 and rawequal(by_kv[1], target))

            -- Frozen/readonly tables with locked metatables are also inspectable via filtergc.
            make_readonly(target)
            assert(rawequal(filtergc("table", {
                Keys = { "alpha_key" },
                Values = { "unique_table_val_77" },
                KeyValuePairs = { alpha_key = 909 },
                Metatable = hostile_mt,
            }, true), target))
            make_writeable(target)

            -- Filter specification tables themselves must never self-match on missing queries.
            assert(filtergc("table", { KeyValuePairs = { __absent_probe_key = 555111 } }, true) == nil)
            assert(#filtergc("table", { KeyValuePairs = { __absent_probe_key = 555111 } }) == 0)
            assert(filtergc("table", { Values = { "__absent_probe_value_888" } }, true) == nil)

            -- Argument validation errors cleanly on bad types or unknown filter_type.
            assert(not pcall(filtergc))
            assert(not pcall(filtergc, "thread", {}))
            assert(not pcall(filtergc, 123, {}))
            assert(not pcall(filtergc, "function", "not_a_table"))
            assert(not pcall(filtergc, "function", {}, "not_a_bool"))

            _G.__keep_tables_live = nil
            return true
        "#,
        )
        .eval()
        .expect("filtergc table raw filtering");
    assert!(ok);
}

#[test]
fn executor_closure_aliases_readonly_helpers_and_getrenv_isolation_are_complete() {
    let lua = Lua::new();
    let world = Rc::new(RefCell::new(
        super::world::World::from_snapshot(
            &serde_json::json!({
                "version": 1,
                "sequence": 0,
                "nodes": [{
                    "id": "game",
                    "class_name": "DataModel",
                    "name": "game",
                    "parent": null,
                    "properties": {}
                }]
            }),
            None,
        )
        .unwrap(),
    ));
    let scheduler = Rc::new(RefCell::new(super::scheduler::Scheduler::new()));
    super::scheduler::install(&lua, &scheduler).unwrap();
    super::integrity::install(&lua).unwrap();
    closures::install(&lua).unwrap();
    super::world::install(&lua, &world).unwrap();
    super::lifecycle::install(&lua, &world).unwrap();

    let ok: bool = lua
        .load(
            r#"
            assert(rawequal(isexecutorclosure, checkclosure))
            assert(rawequal(isexecutorclosure, isourclosure))

            -- make_readonly / make_writeable and aliases toggle table write protection.
            local tbl = { count = 1 }
            assert(not isreadonly(tbl))
            make_readonly(tbl)
            assert(isreadonly(tbl) and not pcall(function() tbl.count = 2 end))
            make_writeable(tbl)
            assert(not isreadonly(tbl))
            tbl.count = 3
            assert(tbl.count == 3)
            makereadonly(tbl)
            assert(isreadonly(tbl))
            makewriteable(tbl)
            assert(not isreadonly(tbl))

            local executor_closures = {
                isexecutorclosure, checkclosure, isourclosure,
                iscclosure, islclosure, newcclosure, isnewcclosure, newlclosure,
                clonefunction, clonefunc, hookfunction, replaceclosure,
                restorefunction, hookmetamethod,
                getnamecallmethod, get_namecall_method, get_namecall, getnamecall,
                setnamecallmethod, set_namecall_method,
                getupvalue, getupval, getupvalues, getupvals,
                debug.getupvalue, debug.getupval, debug.getupvalues, debug.getupvals,
                setupvalue, setupval, setupvals,
                debug.setupvalue, debug.setupval, debug.setupvals,
                getinfo, getfuncinfo, getfunctioninfo,
                debug.getinfo, debug.getfuncinfo, debug.getfunctioninfo,
                getconstant, getconstants, setconstant,
                debug.getconstant, debug.getconstants, debug.setconstant,
                getproto, getprotos, debug.getproto, debug.getprotos,
                getstack, setstack, debug.getstack, debug.setstack, debug.setcallstack,
                getcallstack, debug.getcallstack,
                validlevel, isvalidlevel, debug.validlevel, debug.isvalidlevel,
                getgc, filtergc, getfunctionhash, debug.getfunctionhash,
                getreg, getregistry, debug.getreg, debug.getregistry,
                getrawmetatable, setrawmetatable,
                debug.getmetatable, debug.getrawmetatable,
                debug.setmetatable, debug.setrawmetatable,
                setreadonly, isreadonly,
                make_writeable, makewriteable, make_readonly, makereadonly,
                getcurrentthread, getallthreads, getthreads,
                gettenv, getthreadenv, getscriptfromthread, getcallingscript, getcaller,
            }
            for idx, fn_val in ipairs(executor_closures) do
                assert(type(fn_val) == "function", "missing executor function at index " .. tostring(idx))
                assert(isexecutorclosure(fn_val), "unmarked executor closure at index " .. tostring(idx))
                assert(checkclosure(fn_val), "checkclosure returned false at index " .. tostring(idx))
                assert(isourclosure(fn_val), "isourclosure returned false at index " .. tostring(idx))
            end

            local engine_closures = {
                getfenv, setfenv, getmetatable, setmetatable,
                print, pcall, xpcall, rawequal, rawget, rawset,
                debug.info, debug.traceback, debug.profilebegin, debug.profileend,
                debug.setmemorycategory, debug.resetmemorycategory,
                coroutine.create, coroutine.resume, coroutine.wrap,
                coroutine.running, coroutine.status, coroutine.yield,
                coroutine.isyieldable, coroutine.close,
                function() end,
            }
            for idx, fn_val in ipairs(engine_closures) do
                assert(type(fn_val) == "function", "missing engine function at index " .. tostring(idx))
                assert(not isexecutorclosure(fn_val), "engine function marked at index " .. tostring(idx))
                assert(not checkclosure(fn_val), "checkclosure marked engine fn at index " .. tostring(idx))
                assert(not isourclosure(fn_val), "isourclosure marked engine fn at index " .. tostring(idx))
            end

            local renv = getrenv()
            for _, forbidden in ipairs({
                "filtergc", "getgc", "getfunctionhash",
                "isexecutorclosure", "checkclosure", "isourclosure",
                "iscclosure", "islclosure", "newcclosure", "isnewcclosure", "newlclosure",
                "clonefunction", "clonefunc", "hookfunction", "replaceclosure",
                "restorefunction", "hookmetamethod", "getnamecallmethod",
                "get_namecall_method", "get_namecall", "getnamecall",
                "setnamecallmethod", "set_namecall_method",
                "getupvalue", "getupval", "getupvalues", "getupvals",
                "setupvalue", "setupval", "setupvals",
                "getinfo", "getfuncinfo", "getfunctioninfo",
                "getconstant", "getconstants", "setconstant",
                "getproto", "getprotos", "getstack", "setstack", "getcallstack",
                "validlevel", "isvalidlevel",
                "getreg", "getregistry", "getrawmetatable", "setrawmetatable",
                "setreadonly", "isreadonly",
                "make_writeable", "makewriteable", "make_readonly", "makereadonly",
                "getcurrentthread", "getallthreads", "getthreads", "gettenv", "getthreadenv",
                "getscriptfromthread", "getcallingscript", "getcaller",
            }) do
                assert(renv[forbidden] == nil, "executor symbol leaked into getrenv: " .. forbidden)
            end
            for _, forbidden_debug in ipairs({
                "getinfo", "getfuncinfo", "getfunctioninfo",
                "getupvalue", "getupval", "getupvalues", "getupvals",
                "setupvalue", "setupval", "setupvals",
                "getconstant", "getconstants", "setconstant",
                "getproto", "getprotos", "getstack", "setstack", "setcallstack",
                "getcallstack", "validlevel", "isvalidlevel",
                "getreg", "getregistry", "getmetatable", "getrawmetatable",
                "setmetatable", "setrawmetatable", "getfunctionhash",
            }) do
                assert(
                    renv.debug[forbidden_debug] == nil,
                    "executor debug symbol leaked into getrenv().debug: " .. forbidden_debug
                )
            end
            assert(renv.getfenv == getfenv and renv.setfenv == setfenv)
            assert(renv.debug.info == debug.info and renv.debug.traceback == debug.traceback)
            assert(renv.debug.profilebegin == debug.profilebegin and renv.debug.profileend == debug.profileend)
            assert(
                renv.debug.setmemorycategory == debug.setmemorycategory
                    and renv.debug.resetmemorycategory == debug.resetmemorycategory
            )
            assert(renv.coroutine.create == coroutine.create and renv.coroutine.wrap == coroutine.wrap)
            return true
        "#,
        )
        .eval()
        .expect("executor closure tagging and getrenv isolation");
    assert!(ok);
}

#[test]
fn safe_environments_fastcall_builtins_until_getfenv_or_a_builtin_hook() {
    // Roblox (checked with oc-luau): a script environment is a Luau safe
    // environment, so builtins are fastcalls (an environment entry with the
    // same name is not consulted) until getfenv deoptimizes it.
    let lua = runtime();
    let environment = |shadow: bool| {
        let env = lua.create_table().unwrap();
        if shadow {
            env.set("type", lua.create_function(|_, _: mlua::Value| Ok("shadow")).unwrap())
                .unwrap();
        }
        let metatable = lua.create_table().unwrap();
        metatable.set("__index", lua.globals()).unwrap();
        env.set_metatable(Some(metatable)).unwrap();
        closures::raw_vm_debug::mark_environment_safe(&lua, env.clone()).unwrap();
        env
    };
    let probe = |env: mlua::Table| -> mlua::Function {
        lua.load("return function(x) return type(x) end")
            .set_environment(env)
            .eval()
            .unwrap()
    };
    let shadowed = probe(environment(true));
    assert_eq!(shadowed.call::<String>(1).unwrap(), "number");
    lua.globals().set("shadowed", shadowed.clone()).unwrap();
    lua.load("getfenv(shadowed)").exec().unwrap();
    assert_eq!(shadowed.call::<String>(1).unwrap(), "shadow");

    // Hooking a builtin from the executor deoptimizes safe environments so
    // the hook is not bypassed by fastcalls.
    let plain = probe(environment(false));
    assert_eq!(plain.call::<String>(1).unwrap(), "number");
    lua.load("hookfunction(type, function() return 'hooked' end)").exec().unwrap();
    assert_eq!(plain.call::<String>(1).unwrap(), "hooked");
}

// The forwarding __namecall that hookmetamethod inserts (instance_namecall)
// looks the method up with __index. A yield inside that lookup used to return
// into the native frame with the thread already suspended, which then
// corrupted the stack and crashed the process (a namecall hook in a live
// game). The lookup is not yieldable, like the VM's own NAMECALL lookup.
#[test]
fn hooked_namecall_method_lookup_cannot_yield_into_the_native_frame() {
    let lua = runtime();
    let values: Vec<String> = lua
        .load(
            r#"
            local proxy = newproxy(true)
            local mt = getmetatable(proxy)
            mt.__index = function(_, key)
                coroutine.yield(print)
                return function(_, value) return key .. ':' .. tostring(value) end
            end
            local direct = coroutine.create(function() return proxy:Probe(1) end)
            local direct_ok, direct_err = coroutine.resume(direct)
            local old
            old = hookmetamethod(proxy, '__namecall', function(self, ...)
                return old(self, ...)
            end)
            local out = {}
            for _ = 1, 3 do
                local thread = coroutine.create(function() return proxy:Probe(2) end)
                local ok, err = coroutine.resume(thread)
                table.insert(out, tostring(ok) .. '|' .. tostring(err):gsub('^.-:%d+: ', '') .. '|' .. coroutine.status(thread))
            end
            mt.__index = function(_, key) return function(_, value) return key .. ':' .. tostring(value) end end
            table.insert(out, proxy:Probe(3))
            table.insert(out, tostring(direct_ok) .. '|' .. tostring(direct_err):gsub('^.-:%d+: ', ''))
            return out
        "#,
        )
        .eval()
        .expect("hooked namecall with a yielding __index");
    let blocked = "false|attempt to yield across metamethod/C-call boundary|dead";
    assert_eq!(&values[..3], [blocked, blocked, blocked]);
    assert_eq!(values[3], "Probe:3");
    // Without the hook, the VM's own NAMECALL lookup reports the same error.
    assert_eq!(values[4], "false|attempt to yield across metamethod/C-call boundary");
}

#[test]
fn hookfunction_lua_targets_preserve_executor_tags_debug_info_yields_and_gc() {
    let lua = runtime();
    let make_exec: mlua::Function = lua
        .load(
            r#"
            return function()
                local function exec_equal(self, key)
                    return "exec_eq:" .. tostring(key), self
                end
                local u1, u2 = "k1", "k2"
                local function exec_extra(self, key, ...)
                    return "exec_gt:" .. u1 .. ":" .. u2 .. ":" .. tostring(key), ...
                end
                local exec_c = newcclosure(function(self, key, ...)
                    return "exec_c:" .. tostring(key), ...
                end)
                local function exec_yield(self, key, ...)
                    local resumed = coroutine.yield("paused:" .. tostring(key))
                    return "done:" .. tostring(resumed), ...
                end
                return exec_equal, exec_extra, exec_c, exec_yield
            end
        "#,
        )
        .set_name("@exec_hooks")
        .eval()
        .unwrap();
    closures::mark_executor_closure(&lua, &make_exec).unwrap();
    lua.globals().set("make_exec", make_exec).unwrap();

    let ok: bool = lua
        .load(
            r##"
            local exec_eq, exec_gt, exec_c, exec_yield = make_exec()
            assert(isexecutorclosure(exec_eq) and isexecutorclosure(exec_gt))
            assert(isexecutorclosure(exec_c) and isexecutorclosure(exec_yield))

            local up_a, up_b, up_c = "module_upval", 100, 23
            local function game_module_fn(self, key)
                return up_a .. ":" .. tostring(up_b + up_c) .. ":" .. tostring(key)
            end
            local function game_vararg_fn(self, key, ...)
                return key, ...
            end
            _G.__keep_hook_targets = { game_module_fn, game_vararg_fn }

            local src0, line0, name0, np0, va0 = debug.info(game_module_fn, "slna")
            local vsrc0, vline0, vname0, vnp0, vva0 = debug.info(game_vararg_fn, "slna")
            assert(not isexecutorclosure(game_module_fn) and np0 == 2 and va0 == false)
            assert(not isexecutorclosure(game_vararg_fn) and vnp0 == 2 and vva0 == true)

            -- <= nupvalues branch (previously used copy_body and corrupted userdata + debug.info)
            local orig_mod = hookfunction(game_module_fn, exec_eq)
            assert(not isexecutorclosure(game_module_fn))
            assert(isexecutorclosure(exec_eq))
            local s1, l1, n1, np1, va1 = debug.info(game_module_fn, "slna")
            assert(s1 == src0 and l1 == line0 and n1 == name0 and np1 == np0 and va1 == va0)
            local es, el, en, enp, eva = debug.info(exec_eq, "slna")
            assert(en == "exec_eq" or en == "exec_equal")
            assert(enp == 2 and eva == false and el ~= line0)
            local out, ret_self = game_module_fn({ id = 7 }, "probe")
            assert(out == "exec_eq:probe" and ret_self.id == 7)
            assert(orig_mod({}, "probe") == "module_upval:123:probe")
            -- Multi-upvalue hooked closure remains GC-consistent and cloneable.
            local cloned_hooked_mod = clonefunction(game_module_fn)
            collectgarbage("collect")
            local cout, cret = cloned_hooked_mod({ id = 9 }, "cloned")
            assert(cout == "exec_eq:cloned" and cret.id == 9 and not isexecutorclosure(cloned_hooked_mod))

            -- Hooked game function stays visible to IgnoreExecutor = true in filtergc,
            -- while executor closures stay hidden.
            local saw_game, saw_exec = false, false
            for _, fn_val in ipairs(filtergc("function", { IgnoreExecutor = true })) do
                if fn_val == game_module_fn then saw_game = true end
                if fn_val == exec_eq or fn_val == exec_gt then saw_exec = true end
            end
            assert(saw_game and not saw_exec)

            -- > nupvalues, chained hook, newcclosure, yielding, and GC stress on vararg target
            local prev1 = hookfunction(game_vararg_fn, exec_gt)
            assert(not isexecutorclosure(game_vararg_fn))
            local a1, b1, c1 = game_vararg_fn({}, "x", 10, 20)
            assert(a1 == "exec_gt:k1:k2:x" and b1 == 10 and c1 == 20)

            local prev2 = hookfunction(game_vararg_fn, exec_c)
            assert(not isexecutorclosure(game_vararg_fn))
            local vs2, vl2, vn2, vnp2, vva2 = debug.info(game_vararg_fn, "slna")
            assert(vs2 == vsrc0 and vl2 == vline0 and vn2 == vname0 and vnp2 == 2 and vva2 == true)
            local ca, cb = game_vararg_fn({}, "c", "tail")
            assert(ca == "exec_c:c" and cb == "tail")
            assert(prev2({}, "p", 5) == "exec_gt:k1:k2:p")
            assert(prev1({}, "o") == "o")

            hookfunction(game_vararg_fn, exec_yield)
            for round = 1, 3 do
                local co = coroutine.create(function()
                    return game_vararg_fn({}, "r" .. round, 111, 222)
                end)
                local ok1, y = coroutine.resume(co)
                assert(ok1 and y == "paused:r" .. round)
                collectgarbage("step", 200)
                local ok2, r1, r2, r3 = coroutine.resume(co, "ok" .. round)
                assert(ok2 and r1 == "done:ok" .. round and r2 == 111 and r3 == 222)
            end

            restorefunction(game_module_fn)
            restorefunction(game_vararg_fn)
            collectgarbage("collect")
            assert(not isexecutorclosure(game_module_fn))
            assert(game_module_fn({}, "restored") == "module_upval:123:restored")
            assert(not isexecutorclosure(game_vararg_fn))
            local rx, ry = game_vararg_fn({}, "va", 42)
            assert(rx == "va" and ry == 42)

            -- getinfo / getfunctionhash consistency on hooked vs restored target
            local hash_before = getfunctionhash(game_module_fn)
            hookfunction(game_module_fn, exec_eq)
            local hooked_info = getinfo(game_module_fn)
            assert(hooked_info.numparams == 2 and hooked_info.is_vararg == 0)
            local hash_hooked = getfunctionhash(game_module_fn)
            assert(type(hash_before) == "string" and type(hash_hooked) == "string")
            restorefunction(game_module_fn)
            assert(getfunctionhash(game_module_fn) == hash_before)

            -- Synchronous self-restore inside hook + full GC (ci->p UAF regression)
            local function self_restore_target(a, b)
                return a + b
            end
            hookfunction(self_restore_target, function(a, b)
                restorefunction(self_restore_target)
                collectgarbage("collect")
                return a * 10 + b
            end)
            assert(self_restore_target(3, 4) == 34)
            assert(self_restore_target(3, 4) == 7)

            -- Suspended coroutine across restore + re-hook + GC + debug.info(co, level, "slna")
            local function susp_target(x, y)
                return x + y
            end
            local ts, tl, tn, tnp, tiv = debug.info(susp_target, "slna")
            local seen_active_line = nil
            hookfunction(susp_target, function(x, y)
                seen_active_line = debug.info(2, "l")
                return coroutine.yield(x .. ":" .. y)
            end)
            local co_susp = coroutine.create(function()
                return susp_target("p", "q")
            end)
            local s_ok1, s_val1 = coroutine.resume(co_susp)
            assert(s_ok1 and s_val1 == "p:q" and seen_active_line == tl)
            hookfunction(susp_target, function() return "dropped" end)
            restorefunction(susp_target)
            collectgarbage("collect")
            local cs, cl, cn, cnp, civ = debug.info(co_susp, 2, "slna")
            assert(cs == ts and cl == tl and cn == tn and cnp == tnp and civ == tiv)
            local s_ok2, s_val2 = coroutine.resume(co_susp, "resumed_ok")
            assert(s_ok2 and s_val2 == "resumed_ok")

            -- Yielded closure with mutable upvalues (uprefs & getupvalues stay valid)
            local mut_u = 10
            local function active_uv_target()
                local d = coroutine.yield(mut_u)
                mut_u = mut_u + d
                return mut_u
            end
            local co_uv = coroutine.create(active_uv_target)
            local u_ok1, u_v1 = coroutine.resume(co_uv)
            assert(u_ok1 and u_v1 == 10)
            hookfunction(active_uv_target, function() return -7 end)
            assert(getupvalues(active_uv_target)[1] == 10)
            collectgarbage("collect")
            local u_ok2, u_v2 = coroutine.resume(co_uv, 5)
            assert(u_ok2 and u_v2 == 15 and mut_u == 15)
            assert(active_uv_target() == -7)

            -- Caller passing < numparams args preserves exact arg count (no nil-padding)
            local function two_param(a, b)
                return tostring(a) .. ":" .. tostring(b)
            end
            hookfunction(two_param, function(...)
                return select("#", ...), ...
            end)
            assert(two_param() == 0)
            local c1, a1 = two_param("one")
            assert(c1 == 1 and a1 == "one")
            hookfunction(two_param, coroutine.yield)
            local co_np = coroutine.create(function()
                return table.pack(two_param("pause"))
            end)
            local np_ok, np_y = coroutine.resume(co_np)
            assert(np_ok and np_y == "pause")
            coroutine.resume(co_np)

            _G.__keep_hook_targets = nil
            return true
        "##,
        )
        .set_name("@game_module")
        .eval()
        .expect("hookfunction Lua target preserves prototype integrity");
    assert!(ok);

    // 150-param (>126) Lua target forwarding + arity preservation
    let params = (1..=150)
        .map(|i| format!("p{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let args = (1..=150)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let wide_src = format!(
        r##"
        local function wide({params})
            return p1, p150
        end
        local s0, l0, n0, np0, va0 = debug.info(wide, "slna")
        assert(np0 == 150 and va0 == false)
        hookfunction(wide, function(...)
            return select("#", ...), select(1, ...), select(150, ...)
        end)
        local s1, l1, n1, np1, va1 = debug.info(wide, "slna")
        assert(s1 == s0 and l1 == l0 and n1 == n0 and np1 == 150 and va1 == false)
        assert(getinfo(wide).numparams == 150 and getinfo(wide).is_vararg == 0)
        local c, a1, a150 = wide({args})
        assert(c == 150 and a1 == 1 and a150 == 150)
        restorefunction(wide)
        local r1, r150 = wide({args})
        return r1 == 1 and r150 == 150
    "##
    );
    assert!(lua.load(&wide_src).eval::<bool>().unwrap());
}

#[test]
fn hooked_resumed_lua_frame_preserves_namecall_diagnostics_via_ci_proto() {
    let lua = Lua::new();
    let world = Rc::new(RefCell::new(
        super::world::World::from_snapshot(
            &serde_json::json!({
                "version": 1,
                "sequence": 0,
                "nodes": [{
                    "id": "game",
                    "class_name": "DataModel",
                    "name": "game",
                    "parent": null,
                    "properties": {}
                }]
            }),
            None,
        )
        .unwrap(),
    ));
    let scheduler = Rc::new(RefCell::new(super::scheduler::Scheduler::new()));
    super::scheduler::install(&lua, &scheduler).unwrap();
    super::numeric::install(&lua).unwrap();
    super::integrity::install(&lua).unwrap();
    closures::install(&lua).unwrap();
    super::world::install(&lua, &world).unwrap();
    super::lifecycle::install(&lua, &world).unwrap();

    let ok: bool = lua
        .load(
            r#"
            -- 1) rove_vm_called_by_namecall must inspect caller->p across resumed hooked frames.
            local function vec_call()
                coroutine.yield("ready")
                return Vector3.new(1, 0, 0):Dot("bad")
            end
            local co_vec = coroutine.create(vec_call)
            local y_ok, y_val = coroutine.resume(co_vec)
            assert(y_ok and y_val == "ready")
            hookfunction(vec_call, function() return "hooked" end)
            local r_ok, r_err = coroutine.resume(co_vec)
            assert(
                not r_ok
                    and string.find(tostring(r_err), "invalid argument #2 (Vector3 expected, got string)", 1, true) ~= nil
                    and string.find(tostring(r_err), "to 'Dot'", 1, true) == nil,
                "resumed hooked frame must keep rove_vm_called_by_namecall active: " .. tostring(r_err)
            )

            -- 2) rove_vm_index_by_namecall must inspect ci->p across resumed hooked frames
            -- so game:Name() still fails as a namecall rather than returning DataModel's Name.
            local function game_name_call()
                coroutine.yield("ready")
                return game:Name()
            end
            local co_game = coroutine.create(game_name_call)
            local gy_ok, gy_val = coroutine.resume(co_game)
            assert(gy_ok and gy_val == "ready")
            hookfunction(game_name_call, function() return "hooked" end)
            local gn_ok, gn_err = coroutine.resume(co_game)
            assert(
                not gn_ok and string.find(tostring(gn_err), "Name is not a valid member of DataModel", 1, true) ~= nil,
                "game:Name() inside resumed hooked frame must fail as a namecall: " .. tostring(gn_err)
            )
            return true
        "#,
        )
        .eval()
        .expect("rove_vm_called_by_namecall and rove_vm_index_by_namecall inspect ci->p across resumed hooked frames");
    assert!(ok);
}

#[test]
fn setnamecallmethod_redirects_restores_across_nested_namecalls_chains_and_gc() {
    let lua = Lua::new();
    let world = Rc::new(RefCell::new(
        super::world::World::from_snapshot(
            &serde_json::json!({
                "version": 1,
                "sequence": 0,
                "nodes": [
                    {
                        "id": "game",
                        "class_name": "DataModel",
                        "name": "game",
                        "parent": null,
                        "properties": {}
                    },
                    {
                        "id": "folder_1",
                        "class_name": "Folder",
                        "name": "Assets",
                        "parent": "game",
                        "properties": {}
                    },
                    {
                        "id": "child_1",
                        "class_name": "Part",
                        "name": "TargetPart",
                        "parent": "folder_1",
                        "properties": {}
                    }
                ]
            }),
            None,
        )
        .unwrap(),
    ));
    let scheduler = Rc::new(RefCell::new(super::scheduler::Scheduler::new()));
    super::scheduler::install(&lua, &scheduler).unwrap();
    super::integrity::install(&lua).unwrap();
    closures::install(&lua).unwrap();
    super::world::install(&lua, &world).unwrap();
    super::lifecycle::install(&lua, &world).unwrap();

    let ok: bool = lua
        .load(
            r#"
            assert(rawequal(setnamecallmethod, set_namecall_method))
            assert(iscclosure(setnamecallmethod) and isexecutorclosure(setnamecallmethod))

            -- Non-string inputs must raise errors cleanly.
            assert(not pcall(setnamecallmethod))
            assert(not pcall(setnamecallmethod, nil))
            assert(not pcall(setnamecallmethod, 123))
            assert(not pcall(setnamecallmethod, {}))
            assert(not pcall(setnamecallmethod, true))

            local assets = game:FindFirstChild("Assets")
            assert(assets ~= nil)

            -- Install inner hook (WaitForChild -> FindFirstChild) + outer hook (nested :IsA + save/restore).
            local inner_seen = {}
            local inner_old
            inner_old = hookmetamethod(game, "__namecall", function(self, ...)
                local m = getnamecallmethod()
                table.insert(inner_seen, m)
                if m == "WaitForChild" then
                    local redirected = "FindFirst" .. "Child"
                    setnamecallmethod(redirected)
                    collectgarbage("step", 200)
                    assert(getnamecallmethod() == "FindFirstChild")
                end
                return inner_old(self, ...)
            end)

            local outer_old
            outer_old = hookmetamethod(game, "__namecall", function(self, ...)
                local saved = getnamecallmethod()
                if saved == "WaitForChild" then
                    -- Nested namecall overwrites L->namecall to "IsA"; re-entry falls
                    -- straight through to outer_old without recursing.
                    local is_folder = self:IsA("Folder")
                    assert(is_folder and getnamecallmethod() == "IsA")
                    setnamecallmethod(string.sub(saved .. "!", 1, #saved))
                    -- Trigger incremental GC step while a dynamic TString sits in L->namecall.
                    collectgarbage("step", 150)
                    assert(getnamecallmethod() == saved)
                end
                return outer_old(self, ...)
            end)

            -- Non-existent child with WaitForChild redirected to FindFirstChild returns nil immediately
            -- instead of yielding/blocking on WaitForChild, and existing child returns TargetPart.
            local found = assets:WaitForChild("TargetPart")
            local missing = assets:WaitForChild("DoesNotExist")
            assert(found ~= nil and found.Name == "TargetPart")
            assert(missing == nil)
            assert(
                #inner_seen == 4
                    and inner_seen[1] == "IsA"
                    and inner_seen[2] == "WaitForChild"
                    and inner_seen[3] == "IsA"
                    and inner_seen[4] == "WaitForChild"
            )

            -- Direct redirect + GC stress on a custom __namecall userdata across dynamic method strings.
            local receiver = newproxy(true)
            getmetatable(receiver).__namecall = function(self, arg)
                return getnamecallmethod(), arg
            end
            local prev_recv
            prev_recv = hookmetamethod(receiver, "__namecall", function(self, arg)
                local dyn = ("Redirect" .. "_" .. tostring(arg))
                setnamecallmethod(dyn)
                dyn = nil
                collectgarbage("collect")
                return prev_recv(self, arg)
            end)
            for i = 1, 5 do
                local m, v = receiver:OriginalCall(i)
                assert(m == "Redirect_" .. tostring(i) and v == i)
            end

            -- Embedded NUL round-trip via setnamecallmethod / getnamecallmethod and instance_namecall.
            local nul_receiver = newproxy(true)
            local saw_nul = nil
            getmetatable(nul_receiver).__namecall = function(self)
                setnamecallmethod("Foo\0Bar")
                saw_nul = getnamecallmethod()
                return saw_nul
            end
            local got_nul = nul_receiver:ProbeNul()
            assert(#got_nul == 7 and got_nul == "Foo\0Bar" and saw_nul == "Foo\0Bar")

            -- instance_namecall must preserve embedded NULs on game (fail rather than silently
            -- truncating "FindFirstChild\0bogus" to "FindFirstChild") and on custom userdata
            -- __index tables/missing-method errors containing NULs.
            local game_nul_hook_old
            game_nul_hook_old = hookmetamethod(assets, "__namecall", function(self, ...)
                if getnamecallmethod() == "TriggerBogusNul" then
                    setnamecallmethod("FindFirstChild\0bogus")
                end
                return game_nul_hook_old(self, ...)
            end)
            local ok_missing, err_missing = pcall(function()
                return assets:TriggerBogusNul("TargetPart")
            end)
            assert(
                not ok_missing,
                "embedded NUL method must not truncate to FindFirstChild and succeed: " .. tostring(err_missing)
            )

            local nul_proxy = newproxy(true)
            local nul_mt = getmetatable(nul_proxy)
            local nul_index_table = {}
            nul_index_table["Foo\0Bar"] = function(_, suffix)
                return "matched:" .. suffix
            end
            nul_mt.__index = nul_index_table
            local proxy_old
            proxy_old = hookmetamethod(nul_proxy, "__namecall", function(self, ...)
                local m = getnamecallmethod()
                if m == "TriggerMissingNul" then
                    setnamecallmethod("Missing\0Method")
                else
                    setnamecallmethod("Foo\0Bar")
                end
                return proxy_old(self, ...)
            end)
            assert(nul_proxy:IgnoredMethod("ok") == "matched:ok")
            local ok_pm, err_pm = pcall(function()
                return nul_proxy:TriggerMissingNul()
            end)
            assert(
                not ok_pm and string.find(tostring(err_pm), "attempt to call missing method 'Missing\0Method'", 1, true) ~= nil,
                "expected full embedded NUL missing-method error: " .. tostring(err_pm)
            )

            -- 0-arg call to instance_namecall must fail cleanly rather than indexing
            -- the method string itself (e.g., ("sub")["sub"] -> string.sub).
            local zero_arg_proxy = newproxy(true)
            local zero_arg_old
            zero_arg_old = hookmetamethod(zero_arg_proxy, "__namecall", function(...)
                setnamecallmethod("sub")
                return zero_arg_old()
            end)
            local ok_zero, err_zero = pcall(function()
                return zero_arg_proxy:Probe()
            end)
            assert(
                not ok_zero and string.find(tostring(err_zero), "expected ':' not '.' calling member function", 1, true) ~= nil,
                "0-arg instance_namecall must error: " .. tostring(err_zero)
            )

            return true
        "#,
        )
        .eval()
        .expect("setnamecallmethod redirect, nested save/restore, chaining, and GC safety");
    assert!(ok);
}

#[test]
fn newcclosure_defaults_to_empty_debug_name_and_preserves_custom_name() {
    let lua = runtime();
    let info_name_is_none = lua
        .create_function(|_, func: mlua::Function| Ok(func.info().name.is_none()))
        .unwrap();
    lua.globals()
        .set("info_name_is_none", info_name_is_none)
        .unwrap();
    let ok: bool = lua
        .load(
            r#"
            local unnamed = newcclosure(function()
                return debug.info(2, "n"), debug.getinfo(2).name, getcallstack()[2].name
            end)
            assert(info_name_is_none(unnamed) and debug.info(unnamed, "n") == "" and debug.getinfo(unnamed).name == "")
            local active_info_n, active_getinfo_n, active_stack_n = unnamed()
            assert(active_info_n == "" and active_getinfo_n == "" and active_stack_n == "anonymous")

            local with_nil = newcclosure(function() return 1 end, nil)
            assert(info_name_is_none(with_nil) and debug.info(with_nil, "n") == "" and debug.getinfo(with_nil).name == "")

            local with_empty = newcclosure(function()
                return getcallstack()[2].name
            end, "")
            assert(info_name_is_none(with_empty) and debug.info(with_empty, "n") == "" and debug.getinfo(with_empty).name == "")
            assert(with_empty() == "anonymous")

            local with_nul = newcclosure(function()
                return getcallstack()[2].name
            end, "\0")
            assert(info_name_is_none(with_nul) and debug.info(with_nul, "n") == "" and debug.getinfo(with_nul).name == "")
            assert(with_nul() == "anonymous")

            local with_embedded_nul = newcclosure(function() return 1 end, "foo\0bar")
            assert(not info_name_is_none(with_embedded_nul) and debug.info(with_embedded_nul, "n") == "foo")

            local named = newcclosure(function()
                return debug.info(2, "n"), debug.getinfo(2).name
            end, "custom_c")
            assert(not info_name_is_none(named) and debug.info(named, "n") == "custom_c")
            assert(debug.getinfo(named).name == "custom_c")
            local cn1, cn2 = named()
            assert(cn1 == "custom_c" and cn2 == "custom_c")

            local wrapped_named_c = newcclosure(tostring, "custom_tostring")
            assert(wrapped_named_c ~= tostring and iscclosure(wrapped_named_c) and isnewcclosure(wrapped_named_c) and isexecutorclosure(wrapped_named_c))
            assert(debug.info(wrapped_named_c, "n") == "custom_tostring" and debug.getinfo(wrapped_named_c).name == "custom_tostring")
            assert(wrapped_named_c(456) == "456")

            local cloned = clonefunction(unnamed)
            assert(info_name_is_none(cloned) and debug.info(cloned, "n") == "" and debug.getinfo(cloned).name == "")
            local cloned_named = clonefunction(named)
            assert(debug.info(cloned_named, "n") == "custom_c" and debug.getinfo(cloned_named).name == "custom_c")

            local prev = hookfunction(unnamed, function() return "hooked" end)
            assert(info_name_is_none(unnamed) and debug.info(unnamed, "n") == "" and debug.getinfo(unnamed).name == "")
            assert(unnamed() == "hooked")
            assert(info_name_is_none(prev) and debug.info(prev, "n") == "")
            restorefunction(unnamed)
            assert(info_name_is_none(unnamed) and debug.info(unnamed, "n") == "")
            local rn1, rn2, rn3 = unnamed()
            assert(rn1 == "" and rn2 == "" and rn3 == "anonymous")

            assert(newcclosure(print) == print and not isnewcclosure(print))
            assert(newcclosure(print, nil) == print and newcclosure(print, "") == print and newcclosure(print, "\0") == print)
            assert(not pcall(newcclosure, function() end, 123))
            assert(not pcall(newcclosure, function() end, {}))
            assert(not pcall(newcclosure, function() end, false))
            assert(not pcall(newcclosure, print, 123))
            return true
        "#,
        )
        .eval()
        .expect("newcclosure debug_name default empty, custom name, and non-string rejection");
    assert!(ok);
}

#[test]
fn newlclosure_supports_full_host_debug_info_getinfo_upvalues_filtergc_hooks_and_yields() {
    let lua = Lua::new();
    let world = Rc::new(RefCell::new(
        super::world::World::from_snapshot(
            &serde_json::json!({
                "version": 1,
                "sequence": 0,
                "nodes": [{
                    "id": "game",
                    "class_name": "DataModel",
                    "name": "game",
                    "parent": null,
                    "properties": {}
                }]
            }),
            None,
        )
        .unwrap(),
    ));
    let scheduler = Rc::new(RefCell::new(super::scheduler::Scheduler::new()));
    super::scheduler::install(&lua, &scheduler).unwrap();
    super::integrity::install(&lua).unwrap();
    closures::install(&lua).unwrap();
    super::world::install(&lua, &world).unwrap();
    super::lifecycle::install(&lua, &world).unwrap();

    let ok: bool = lua
        .load(
            r##"
            assert(iscclosure(newlclosure) and isexecutorclosure(newlclosure))
            assert(debug.info(newlclosure, "n") == "newlclosure")
            assert(debug.getinfo(newlclosure).name == "newlclosure")
            assert(getrenv().newlclosure == nil)

            local wrapped_c = newlclosure(print)
            assert(islclosure(wrapped_c) and not iscclosure(wrapped_c))
            assert(not isnewcclosure(wrapped_c) and isexecutorclosure(wrapped_c))

            local function game_fn(x, ...)
                return x, select("#", ...), ...
            end
            local wl = newlclosure(game_fn)
            assert(wl ~= game_fn and islclosure(wl) and not iscclosure(wl))
            assert(not isnewcclosure(wl) and isexecutorclosure(wl))

            -- debug.getinfo / getinfo / debug.info metadata
            local info = debug.getinfo(wl)
            assert(info.what == "Lua" and info.short_src == "[C]" and info.source == "=[C]")
            assert(info.name == "" and info.linedefined == 1 and info.nups == 1)
            assert(info.numparams == 0 and info.is_vararg == 1 and info.func == wl)

            local named_wl = newlclosure(function()
                return debug.info(2, "n"), debug.getinfo(2)
            end, "host_l_named")
            assert(debug.info(named_wl, "n") == "host_l_named")
            assert(debug.getinfo(named_wl).name == "host_l_named")
            local an, ainfo = named_wl()
            assert(an == "host_l_named" and ainfo.name == "host_l_named" and ainfo.currentline == 1)

            -- Upvalues & constants & getfunctionhash
            assert(debug.getupvalue(wl, 1) == game_fn)
            local uvs = debug.getupvalues(wl)
            assert(#uvs == 1 and uvs[1] == game_fn)
            assert(#getconstants(wl) == 0)
            local h = getfunctionhash(wl)
            assert(type(h) == "string" and #h == 96)

            -- Mutual wrapping: newcclosure(newlclosure) and newlclosure(newcclosure)
            local nc = newcclosure(function(v) return v + 1 end)
            local l_over_c = newlclosure(nc)
            local c_over_l = newcclosure(wl)
            assert(islclosure(l_over_c) and not isnewcclosure(l_over_c) and isexecutorclosure(l_over_c) and l_over_c(9) == 10)
            assert(iscclosure(c_over_l) and isnewcclosure(c_over_l) and isexecutorclosure(c_over_l))

            -- filtergc exclusion when IgnoreExecutor = true (both newlclosure and wrapped closures),
            -- and safe enumeration when IgnoreExecutor = false.
            _G.__wl_gc_anchor = { wl, named_wl, l_over_c }
            for _, cand in ipairs(filtergc("function", { IgnoreExecutor = true })) do
                assert(cand ~= newlclosure, "filtergc IgnoreExecutor leaked newlclosure")
                assert(cand ~= wl and cand ~= named_wl and cand ~= l_over_c, "filtergc IgnoreExecutor leaked wrapped newlclosure")
            end
            local found_named_in_all = filtergc("function", { Name = "host_l_named", IgnoreExecutor = false }, true)
            assert(found_named_in_all == named_wl, "expected named newlclosure via filtergc IgnoreExecutor = false")

            -- Yielding + hookfunction + restorefunction + clonefunction under GC stress
            local wy = newlclosure(coroutine.yield)
            local co = coroutine.create(function() return wy("y1", nil) end)
            local ok1, y1a, y1b = coroutine.resume(co)
            assert(ok1 and y1a == "y1" and y1b == nil)
            local ok2, r2a, r2b = coroutine.resume(co, "back", 2)
            assert(ok2 and r2a == "back" and r2b == 2)

            local cloned = clonefunction(wl)
            assert(cloned ~= wl and isexecutorclosure(cloned) and islclosure(cloned))
            local old_wl = hookfunction(wl, function() return "hooked_wl" end)
            assert(wl() == "hooked_wl" and select(1, old_wl("v")) == "v")
            restorefunction(wl)
            assert(select(1, wl("restored")) == "restored")

            -- Upvalue mutation independence with clonefunction, empty getprotos / out-of-range getconstant,
            -- empty "" debugname traceback, setfenv, C-target sandbox env, newcclosure(wl), 0-return, >255 varargs, xpcall.
            local clone_ind = clonefunction(wl)
            debug.setupvalue(wl, 1, function(v) return "mutated:" .. tostring(v) end)
            assert(wl("a") == "mutated:a")
            assert(select(1, clone_ind("a")) == "a")
            assert(#getprotos(wl) == 0)
            assert(not pcall(getconstant, wl, 1))
            assert(not pcall(setconstant, wl, 1, 123))

            local empty_l = newlclosure(function() return debug.traceback("", 2) end, "")
            assert(debug.info(empty_l, "n") == "" and debug.getinfo(empty_l).name == "")
            assert(string.find(empty_l(), "function ", 1, true) == nil)

            local nul_l = newlclosure(function() return debug.traceback("", 2) end, "\0")
            assert(debug.info(nul_l, "n") == "" and debug.getinfo(nul_l).name == "")
            assert(string.find(nul_l(), "function ", 1, true) == nil)

            local emb_l = newlclosure(function() return debug.info(2, "n") end, "foo\0bar")
            assert(debug.info(emb_l, "n") == "foo" and debug.getinfo(emb_l).name == "foo" and emb_l() == "foo")

            -- Nested newlclosure, coroutine.wrap(newlclosure), newlclosure as __namecall hook,
            -- and newcclosure(named_newcclosure) vs newcclosure(named_newcclosure, "other").
            local nested_l = newlclosure(newlclosure(function(a, b) return a * b, nil end))
            assert(islclosure(nested_l) and isexecutorclosure(nested_l))
            local nl_pack = table.pack(nested_l(6, 7))
            assert(nl_pack.n == 2 and nl_pack[1] == 42 and nl_pack[2] == nil)

            local wrap_co = coroutine.wrap(newlclosure(function(v)
                local r = coroutine.yield(v + 1)
                return r + 2
            end))
            assert(wrap_co(10) == 11 and wrap_co(20) == 22)

            local nc_proxy = newproxy(true)
            getmetatable(nc_proxy).__namecall = function(self, arg)
                return getnamecallmethod(), arg
            end
            local prev_nc_hook
            prev_nc_hook = hookmetamethod(nc_proxy, "__namecall", newlclosure(function(self, arg)
                return getnamecallmethod(), prev_nc_hook(self, arg)
            end))
            local m1, m2, v1 = nc_proxy:ProbeNamecall("ok")
            assert(m1 == "ProbeNamecall" and m2 == "ProbeNamecall" and v1 == "ok")

            local named_nc = newcclosure(function(x) return x + 1 end, "orig_nc")
            assert(newcclosure(named_nc) == named_nc and debug.info(newcclosure(named_nc), "n") == "orig_nc")
            local rewrapped_nc = newcclosure(named_nc, "other_nc")
            assert(rewrapped_nc ~= named_nc and debug.info(rewrapped_nc, "n") == "other_nc" and rewrapped_nc(9) == 10)

            local new_env = setmetatable({ custom_k = 55 }, { __index = _G })
            setfenv(wl, new_env)
            assert(getfenv(wl) == new_env)

            local sandbox = setmetatable({}, { __index = getfenv(0) })
            local co_sandbox = coroutine.create(function()
                setfenv(0, sandbox)
                local wc_sb = newlclosure(print)
                assert(getfenv(wc_sb) == sandbox and getfenv(wc_sb) == getfenv(print))
                return true
            end)
            local sb_ok, sb_res = coroutine.resume(co_sandbox)
            assert(sb_ok and sb_res)

            local wrapped_back = newcclosure(newlclosure(function(x) return x + 7 end))
            assert(wrapped_back(3) == 10)
            assert(table.pack(newlclosure(function() end)()).n == 0)

            local big = {}
            for i = 1, 260 do big[i] = i end
            local big_l = newlclosure(function(...) return select("#", ...), select(260, ...) end)
            local big_n, big_last = big_l(table.unpack(big, 1, 260))
            assert(big_n == 260 and big_last == 260)

            local xp_ok, xp_err = xpcall(newlclosure(function() error("xp_host_boom") end), function(e) return "xp:" .. tostring(e) end)
            assert(not xp_ok and string.find(xp_err, "xp:", 1, true) ~= nil)

            collectgarbage("collect")
            _G.__wl_gc_anchor = nil
            return true
        "##,
        )
        .eval()
        .expect("full-host newlclosure inspection, filtergc exclusion, hooks, and yields");
    assert!(ok);
}
