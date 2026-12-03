use rove_runtime_sys::mlua::{Error, Lua, Result, UserData, UserDataMethods, VmState};
use std::ffi::c_void;
use std::time::Duration;

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
    fn realloc(ptr: *mut c_void, size: usize) -> *mut c_void;
    fn free(ptr: *mut c_void);
}

unsafe extern "C" fn test_alloc(
    _: *mut c_void,
    ptr: *mut c_void,
    _: usize,
    size: usize,
) -> *mut c_void {
    if size == 0 {
        unsafe { free(ptr) };
        std::ptr::null_mut()
    } else if ptr.is_null() {
        unsafe { malloc(size) }
    } else {
        unsafe { realloc(ptr, size) }
    }
}

#[test]
fn raw_vm_state_create_and_close() {
    eprintln!("probe: raw lua_newstate");
    let state = unsafe { rove_runtime_sys::ffi::lua_newstate(test_alloc, std::ptr::null_mut()) };
    eprintln!("probe: raw state = {state:p}");
    assert!(!state.is_null());
    unsafe { rove_runtime_sys::ffi::lua_close(state) };
}

#[test]
fn rust_ffi_layout_matches_pinned_vm_headers() {
    rove_runtime_sys::verify_abi().expect("Rust FFI and VM public ABI match");
}

#[test]
fn mlua_flag_adapter_links_and_rejects_unknown_flags() {
    // This lookup does not mutate the global registry, so it is also safe when
    // the other VM tests run concurrently. MSVC links this API even if unused.
    assert!(Lua::set_fflag("RoveNonexistentFlagForAbiTest", false).is_err());
    assert!(Lua::set_fflag("invalid\0flag", true).is_err());
}

#[test]
fn compiler_emits_bytecode_for_text() {
    let bytecode = unsafe { rove_runtime_sys::ffi::luau_compile(b"return 42", Default::default()) };
    assert!(!bytecode.is_empty());
    // Vendor Luau targets 13 and accepts up to 14 (Bytecode.h LBC_VERSION_TARGET /
    // LBC_VERSION_MAX). Windows CI emits 14 while other tests in this binary set
    // compiler flags concurrently; both are valid vendor bytecode.
    assert!(
        (13..=14).contains(&bytecode[0]),
        "compiled bytecode version {} is outside vendor Luau's 13..=14",
        bytecode[0]
    );
    assert!(unsafe {
        rove_runtime_sys::ffi::luaL_isbytecode(bytecode.as_ptr().cast(), bytecode.len())
    });
}

#[derive(Clone, Copy)]
struct BoxedValue(i64);

impl UserData for BoxedValue {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("get", |_, this, ()| Ok(this.0));
    }
}

#[test]
fn official_vm_runs_source_and_lua_callback_and_userdata() -> Result<()> {
    let lua = Lua::new();
    lua.globals().set("native_value", BoxedValue(41))?;
    let callback = lua.create_function(|_, value: i64| Ok(value + 1))?;
    lua.globals().set("native_add", callback)?;
    let got: (i64, String) = lua
        .load("return native_add(native_value:get()), 'official-luau'")
        .eval()?;
    assert_eq!(got, (42, "official-luau".to_owned()));
    Ok(())
}

#[test]
fn callback_errors_are_protected_and_reported_to_rust() -> Result<()> {
    let lua = Lua::new();
    let callback = lua.create_function(|_, ()| -> Result<()> {
        Err(Error::RuntimeError("callback sentinel".to_owned()))
    })?;
    lua.globals().set("fail_native", callback)?;
    let err = lua.load("fail_native()").exec().unwrap_err();
    assert!(err.to_string().contains("callback sentinel"), "{err}");
    // A protected callback error must leave the state usable.
    assert_eq!(lua.load("return 6 * 7").eval::<i64>()?, 42);
    Ok(())
}

#[test]
fn memory_limit_and_instruction_deadline_are_enforced() -> Result<()> {
    let lua = Lua::new();
    lua.set_memory_limit(2 * 1024 * 1024)?;
    let memory_err = lua
        .load("local t = {}; for i = 1, 200000 do t[i] = string.rep('x', 64) end")
        .exec()
        .unwrap_err();
    assert!(
        memory_err.to_string().to_lowercase().contains("memory"),
        "{memory_err}"
    );

    let deadline = Lua::new();
    let deadline_started = std::time::Instant::now();
    deadline.set_interrupt(move |_| {
        if deadline_started.elapsed() > Duration::from_millis(10) {
            Err(Error::RuntimeError("execution deadline".to_owned()))
        } else {
            Ok(VmState::Continue)
        }
    });
    let err = deadline.load("while true do end").exec().unwrap_err();
    assert!(err.to_string().contains("execution deadline"), "{err}");
    Ok(())
}

#[test]
fn bytecode_v9_fixtures_load_and_execute() -> Result<()> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let bytes = std::fs::read(root.join("tests/fixtures/luau-v9/tiny.luac"))
        .expect("tiny fixture bytecode");
    let lua = Lua::new();
    let got: i64 = lua.load(&bytes).eval()?;
    assert_eq!(got, 19);

    let bytes = std::fs::read(root.join("tests/fixtures/luau-v9/calculation.luac"))
        .expect("calculation fixture bytecode");
    let lua = Lua::new();
    let got: (i64, String) = lua.load(&bytes).call((2_i64, 3_i64))?;
    assert_eq!(got, (0x1234 ^ 6, "owned-v9".to_owned()));
    Ok(())
}

unsafe extern "C" {
    fn rove_vm_closures_install(state: *mut rove_runtime_sys::ffi::lua_State);
    fn rove_vm_closures_mark(state: *mut rove_runtime_sys::ffi::lua_State, index: std::ffi::c_int);
}

#[test]
fn hookfunction_lua_target_preserves_proto_identity_arity_varargs_yields_and_gc() -> Result<()> {
    let lua = Lua::new();
    unsafe {
        lua.exec_raw::<()>((), |state| {
            rove_vm_closures_install(state);
        })?;
    }
    let make_exec_hook: rove_runtime_sys::mlua::Function = lua
        .load(
            r#"
            return function(tag)
                local function repl_equal(a, b, ...)
                    return tag .. ":eq:" .. tostring(a), b, ...
                end
                local u1, u2 = 10, 20
                local function repl_more(a, b, ...)
                    return tag .. ":gt:" .. tostring(a + u1 + u2), b, ...
                end
                local repl_yield = function(a, ...)
                    local resumed = coroutine.yield(tag .. ":yield:" .. tostring(a))
                    return "resumed:" .. tostring(resumed), ...
                end
                return repl_equal, repl_more, repl_yield
            end
        "#,
        )
        .set_name("@exec_chunk")
        .eval()?;
    unsafe {
        lua.exec_raw::<()>((make_exec_hook.clone(),), |state| {
            rove_vm_closures_mark(state, -1);
        })?;
    }
    lua.globals().set("make_exec_hook", make_exec_hook)?;

    let ok: bool = lua
        .load(
            r##"
            local repl_eq, repl_gt, repl_yield = make_exec_hook("H")
            assert(isexecutorclosure(repl_eq) and isexecutorclosure(repl_gt) and isexecutorclosure(repl_yield))

            local up = 7
            local function game_fixed(x, y)
                return x + y + up
            end
            local function game_vararg(first, second, ...)
                return first, second, select("#", ...), ...
            end

            local orig_fixed_src, orig_fixed_line, orig_fixed_name, orig_fixed_n, orig_fixed_v =
                debug.info(game_fixed, "slna")
            local orig_va_src, orig_va_line, orig_va_name, orig_va_n, orig_va_v =
                debug.info(game_vararg, "slna")

            assert(not isexecutorclosure(game_fixed))
            assert(not isexecutorclosure(game_vararg))
            assert(orig_fixed_n == 2 and orig_fixed_v == false)
            assert(orig_va_n == 2 and orig_va_v == true)

            -- 1) <= nupvalues (game_fixed has 1 upvalue, repl_eq has 1 upvalue)
            local old_fixed_1 = hookfunction(game_fixed, repl_eq)
            assert(not isexecutorclosure(game_fixed), "target flipped to executor closure")
            assert(isexecutorclosure(repl_eq), "replacement lost executor tag")
            local s, l, n, np, iv = debug.info(game_fixed, "slna")
            assert(s == orig_fixed_src and l == orig_fixed_line and n == orig_fixed_name)
            assert(np == orig_fixed_n and iv == orig_fixed_v)
            local r1, r2 = game_fixed(1, 2, 99)
            assert(r1 == "H:eq:1" and r2 == 2)
            assert(old_fixed_1(3, 4) == 14)
            local cloned_hooked_fixed = clonefunction(game_fixed)
            collectgarbage("collect")
            local cr1, cr2 = cloned_hooked_fixed(5, 6)
            assert(cr1 == "H:eq:5" and cr2 == 6 and not isexecutorclosure(cloned_hooked_fixed))

            -- 2) > nupvalues + vararg forwarding + GC steps
            local old_va_1 = hookfunction(game_vararg, repl_gt)
            assert(not isexecutorclosure(game_vararg))
            assert(isexecutorclosure(repl_gt))
            local vs, vl, vn, vnp, viv = debug.info(game_vararg, "slna")
            assert(vs == orig_va_src and vl == orig_va_line and vn == orig_va_name)
            assert(vnp == orig_va_n and viv == orig_va_v)
            collectgarbage("step", 50)
            local a, b, c, d = game_vararg(5, "two", nil, "tail")
            assert(a == "H:gt:35" and b == "two" and c == nil and d == "tail")
            local o1, o2, o3, o4 = old_va_1(1, 2, "x")
            assert(o1 == 1 and o2 == 2 and o3 == 1 and o4 == "x")

            -- 3) Chained hook + newcclosure + yielding through forwarding proto + GC collect
            local c_hook = newcclosure(function(a, b, ...)
                return "C:" .. tostring(a), b, ...
            end)
            local old_va_2 = hookfunction(game_vararg, c_hook)
            assert(not isexecutorclosure(game_vararg))
            local vs2, vl2, vn2, vnp2, viv2 = debug.info(game_vararg, "slna")
            assert(vs2 == orig_va_src and vl2 == orig_va_line and vn2 == orig_va_name and vnp2 == 2 and viv2 == true)
            local ca, cb, cc = game_vararg(11, 22, 33)
            assert(ca == "C:11" and cb == 22 and cc == 33)
            local p1, p2 = old_va_2(4, 5)
            assert(p1 == "H:gt:34" and p2 == 5)

            hookfunction(game_vararg, repl_yield)
            local co = coroutine.create(function()
                return game_vararg("alpha", "beta", "gamma")
            end)
            local y_ok, y_val = coroutine.resume(co)
            assert(y_ok and y_val == "H:yield:alpha")
            collectgarbage("collect")
            local r_ok, r_a, r_b, r_c = coroutine.resume(co, "omega")
            assert(r_ok and r_a == "resumed:omega" and r_b == "beta" and r_c == "gamma")

            restorefunction(game_fixed)
            restorefunction(game_vararg)
            collectgarbage("collect")
            assert(not isexecutorclosure(game_fixed) and game_fixed(2, 3) == 12)
            assert(not isexecutorclosure(game_vararg))
            local fa, fb, fn, fv = game_vararg(8, 9, "ok")
            assert(fa == 8 and fb == 9 and fn == 1 and fv == "ok")

            -- 4) Synchronous self-restore inside hook + full GC (ci->p UAF test)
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

            -- 5) Suspended coroutine yielded inside hooked target across restore + re-hook + GC
            local function susp_target(x, y)
                return x + y
            end
            local ts, tl, tn, tnp, tiv = debug.info(susp_target, "slna")
            local active_line = nil
            hookfunction(susp_target, function(x, y)
                active_line = debug.info(2, "l")
                local resumed = coroutine.yield(x .. ":" .. y)
                return resumed
            end)
            local co_susp = coroutine.create(function()
                return susp_target("a", "b")
            end)
            local ok_s1, y_s1 = coroutine.resume(co_susp)
            assert(ok_s1 and y_s1 == "a:b" and active_line == tl)
            -- Drop intermediate forwarding proto via re-hook & restore while co_susp is suspended, then GC.
            hookfunction(susp_target, function() return "rehooked" end)
            restorefunction(susp_target)
            collectgarbage("collect")
            local cs, cl, cn, cnp, civ = debug.info(co_susp, 2, "slna")
            assert(cs == ts and cl == tl and cn == tn and cnp == tnp and civ == tiv)
            local ok_s2, y_s2 = coroutine.resume(co_susp, "survived")
            assert(ok_s2 and y_s2 == "survived")

            -- 6) Hooked active/yielded closure with mutable upvalues (uprefs not nilled)
            local mut_uv = 10
            local function active_uv_target()
                local d = coroutine.yield(mut_uv)
                mut_uv = mut_uv + d
                return mut_uv
            end
            local co_uv = coroutine.create(active_uv_target)
            local uv_ok1, uv_v1 = coroutine.resume(co_uv)
            assert(uv_ok1 and uv_v1 == 10)
            hookfunction(active_uv_target, function() return -99 end)
            collectgarbage("collect")
            local uv_ok2, uv_v2 = coroutine.resume(co_uv, 5)
            assert(uv_ok2 and uv_v2 == 15 and mut_uv == 15)
            assert(active_uv_target() == -99)

            -- 7) Caller passing < numparams args preserves exact arg count (no nil-padding)
            local function two_param(a, b)
                return tostring(a) .. ":" .. tostring(b)
            end
            hookfunction(two_param, function(...)
                return select("#", ...), ...
            end)
            assert(two_param() == 0)
            local cnt1, arg1 = two_param("only1")
            assert(cnt1 == 1 and arg1 == "only1")
            hookfunction(two_param, coroutine.yield)
            local co_np = coroutine.create(function()
                return two_param("pause")
            end)
            local np_ok, np_vals = coroutine.resume(co_np)
            assert(np_ok and np_vals == "pause")
            coroutine.resume(co_np, "done")
            return true
        "##,
        )
        .set_name("@game_chunk")
        .eval()?;
    assert!(ok);

    // 8) 150-param (>126) Lua target forwarding + arity preservation
    let params = (1..=150)
        .map(|i| format!("p{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let src150 = format!(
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
        local c, a1, a150 = wide({args})
        assert(c == 150 and a1 == 1 and a150 == 150)
        restorefunction(wide)
        local r1, r150 = wide({args})
        return r1 == 1 and r150 == 150
    "##,
        args = (1..=150).map(|i| i.to_string()).collect::<Vec<_>>().join(", ")
    );
    assert!(lua.load(&src150).eval::<bool>()?);

    // 9) Direct ffi::lua_getargument coverage on PEF_HOOK_FORWARD frames
    //    (fixed under-supplied, exact, over-supplied, vararg, and chained).
    let inspect_args = lua.create_function(|lua, (level, max_n): (i32, i32)| {
        let mut out = Vec::new();
        unsafe {
            lua.exec_raw::<()>((), |state| {
                // Deliberately keep all pushed values on the stack until after
                // the loop finishes to verify consecutive calls don't depend on L->top.
                let mut pushed = 0i32;
                for n in 1..=max_n {
                    let ok = rove_runtime_sys::ffi::lua_getargument(state, level + 1, n);
                    if ok == 0 {
                        out.push(None);
                    } else {
                        pushed += 1;
                        let s = if rove_runtime_sys::ffi::lua_isnil(state, -1) != 0 {
                            Some("<nil>".to_owned())
                        } else {
                            let mut len = 0usize;
                            let ptr = rove_runtime_sys::ffi::lua_tolstring(state, -1, &mut len);
                            let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), len);
                            Some(String::from_utf8_lossy(slice).into_owned())
                        };
                        out.push(s);
                    }
                }
                if pushed > 0 {
                    rove_runtime_sys::ffi::lua_pop(state, pushed);
                }
            })?;
        }
        Ok(out
            .into_iter()
            .map(|v| v.unwrap_or_else(|| "<none>".to_owned()))
            .collect::<Vec<_>>()
            .join(","))
    })?;
    lua.globals().set("inspect_c_args", inspect_args)?;

    let getarg_ok: bool = lua
        .load(
            r#"
            local function fixed3(a, b, c)
                return a, b, c
            end
            local captured = nil
            hookfunction(fixed3, function(...)
                -- Stack: 0=inspect_c_args, 1=this hook closure, 2=fixed3 (PEF_HOOK_FORWARD)
                captured = inspect_c_args(2, 5)
                return ...
            end)
            fixed3("x")
            assert(captured == "x,<nil>,<nil>,<none>,<none>", "under-supplied: " .. tostring(captured))
            fixed3("a", "b", "c")
            assert(captured == "a,b,c,<none>,<none>", "exact: " .. tostring(captured))
            fixed3("a", "b", "c", "extra")
            assert(captured == "a,b,c,<none>,<none>", "over-supplied fixed: " .. tostring(captured))

            -- Chained re-hook on fixed3 preserves hook_numparams=3
            hookfunction(fixed3, function(...)
                captured = inspect_c_args(2, 4)
                return ...
            end)
            fixed3("p")
            assert(captured == "p,<nil>,<nil>,<none>", "chained fixed: " .. tostring(captured))

            -- Hooked vararg target (1 fixed param + ...)
            local function va1(a, ...)
                return a, ...
            end
            hookfunction(va1, function(...)
                captured = inspect_c_args(2, 4)
                return ...
            end)
            va1("head")
            assert(captured == "head,<none>,<none>,<none>", "va1 exact: " .. tostring(captured))
            va1("head", "v1", "v2")
            assert(captured == "head,v1,v2,<none>", "va1 varargs: " .. tostring(captured))
            return true
        "#,
        )
        .eval()?;
    assert!(getarg_ok);
    Ok(())
}

#[test]
fn newcclosure_omits_default_debug_name_and_validates_name_arg() -> Result<()> {
    let lua = Lua::new();
    unsafe {
        lua.exec_raw::<()>((), |state| {
            rove_vm_closures_install(state);
        })?;
    }
    let debug_name_is_null = lua.create_function(|lua, func: rove_runtime_sys::mlua::Function| unsafe {
        lua.exec_raw::<bool>((func,), |state| {
            let mut ar: rove_runtime_sys::ffi::lua_Debug = std::mem::zeroed();
            let ok = rove_runtime_sys::ffi::lua_getinfo(state, -1, c"n".as_ptr(), &mut ar);
            rove_runtime_sys::ffi::lua_pop(state, 1);
            rove_runtime_sys::ffi::lua_pushboolean(state, if ok != 0 && ar.name.is_null() { 1 } else { 0 });
        })
    })?;
    lua.globals().set("debug_name_is_null", debug_name_is_null)?;
    let ok: bool = lua
        .load(
            r#"
            local unnamed = newcclosure(function(x)
                return debug.info(2, "n"), x + 1
            end)
            assert(debug_name_is_null(unnamed) and debug.info(unnamed, "n") == "")
            local active_n, val = unnamed(41)
            assert(active_n == "" and val == 42)

            local with_nil = newcclosure(function() return 1 end, nil)
            assert(debug_name_is_null(with_nil) and debug.info(with_nil, "n") == "")

            local with_empty = newcclosure(function()
                return debug.info(2, "n")
            end, "")
            assert(debug_name_is_null(with_empty) and debug.info(with_empty, "n") == "")
            assert(with_empty() == "")

            local with_nul = newcclosure(function()
                return debug.info(2, "n")
            end, "\0")
            assert(debug_name_is_null(with_nul) and debug.info(with_nul, "n") == "")
            assert(with_nul() == "")

            local with_embedded_nul = newcclosure(function() return 1 end, "foo\0bar")
            assert(not debug_name_is_null(with_embedded_nul) and debug.info(with_embedded_nul, "n") == "foo")

            local named = newcclosure(function()
                return debug.info(2, "n")
            end, "custom_probe")
            assert(not debug_name_is_null(named) and debug.info(named, "n") == "custom_probe")
            assert(named() == "custom_probe")

            local wrapped_named_c = newcclosure(tostring, "custom_tostring")
            assert(wrapped_named_c ~= tostring and iscclosure(wrapped_named_c) and isnewcclosure(wrapped_named_c) and isexecutorclosure(wrapped_named_c))
            assert(debug.info(wrapped_named_c, "n") == "custom_tostring")
            assert(wrapped_named_c(123) == "123")

            local sandbox = setmetatable({}, { __index = _G })
            local co_c = coroutine.create(function()
                setfenv(0, sandbox)
                local w_sb = newcclosure(tostring, "sb_tostring")
                assert(getfenv(w_sb) == sandbox and getfenv(w_sb) == getfenv(tostring))
                return true
            end)
            local co_c_ok, co_c_res = coroutine.resume(co_c)
            assert(co_c_ok and co_c_res)

            local cloned_unnamed = clonefunction(unnamed)
            local cloned_named = clonefunction(named)
            assert(debug_name_is_null(cloned_unnamed) and debug.info(cloned_unnamed, "n") == "")
            assert(debug.info(cloned_named, "n") == "custom_probe")

            hookfunction(unnamed, function(x) return x * 2 end)
            assert(debug_name_is_null(unnamed) and debug.info(unnamed, "n") == "" and unnamed(5) == 10)
            restorefunction(unnamed)
            local r_n, r_v = unnamed(5)
            assert(debug_name_is_null(unnamed) and debug.info(unnamed, "n") == "" and r_n == "" and r_v == 6)

            assert(newcclosure(print) == print and not isnewcclosure(print))
            assert(newcclosure(print, nil) == print and newcclosure(print, "") == print and newcclosure(print, "\0") == print)
            assert(not pcall(newcclosure, function() end, 123))
            assert(not pcall(newcclosure, function() end, {}))
            assert(not pcall(newcclosure, function() end, true))
            assert(not pcall(newcclosure, print, 123))
            return true
        "#,
        )
        .eval()?;
    assert!(ok);
    Ok(())
}

#[test]
fn newlclosure_wraps_c_and_lua_functions_and_preserves_proto_upvalue_yields_and_gc() -> Result<()> {
    let lua = Lua::new();
    unsafe {
        lua.exec_raw::<()>((), |state| {
            rove_vm_closures_install(state);
        })?;
    }
    let proto_id_of = lua.create_function(|lua, func: rove_runtime_sys::mlua::Function| unsafe {
        lua.exec_raw::<i32>((func,), |state| {
            let mut ar: rove_runtime_sys::ffi::lua_Debug = std::mem::zeroed();
            let ok = rove_runtime_sys::ffi::lua_getinfo(state, -1, c"p".as_ptr(), &mut ar);
            rove_runtime_sys::ffi::lua_pop(state, 1);
            rove_runtime_sys::ffi::lua_pushinteger(
                state,
                if ok != 0 { ar.protoid as rove_runtime_sys::ffi::lua_Integer } else { 0 },
            );
        })
    })?;
    lua.globals().set("proto_id_of", proto_id_of)?;
    let ok: bool = lua
        .load(
            r##"
            -- 1) Rejects non-function arg #1 and non-string arg #2 cleanly.
            assert(not pcall(newlclosure))
            assert(not pcall(newlclosure, nil))
            assert(not pcall(newlclosure, 123))
            assert(not pcall(newlclosure, "str"))
            assert(not pcall(newlclosure, {}))
            assert(not pcall(newlclosure, function() end, 123))
            assert(not pcall(newlclosure, function() end, {}))
            assert(not pcall(newlclosure, print, false))

            -- newlclosure itself is marked and named.
            assert(iscclosure(newlclosure) and isexecutorclosure(newlclosure))
            assert(debug.info(newlclosure, "n") == "newlclosure")

            -- 2) Always creates a new executor-marked Lua closure for both C and Lua targets.
            local wrapped_c = newlclosure(tostring)
            assert(wrapped_c ~= tostring)
            assert(islclosure(wrapped_c) and not iscclosure(wrapped_c))
            assert(not isnewcclosure(wrapped_c) and isexecutorclosure(wrapped_c))
            assert(wrapped_c(99) == "99")

            local wrapped_from_nil_name = newlclosure(tostring, nil)
            assert(islclosure(wrapped_from_nil_name) and debug.info(wrapped_from_nil_name, "n") == "")

            local function orig_lua(a, b, ...)
                return select("#", ...), a, b, ...
            end
            assert(not isexecutorclosure(orig_lua))
            local wrapped_lua = newlclosure(orig_lua)
            assert(wrapped_lua ~= orig_lua)
            assert(islclosure(wrapped_lua) and not iscclosure(wrapped_lua))
            assert(not isnewcclosure(wrapped_lua) and isexecutorclosure(wrapped_lua))

            -- Wrapping a newcclosure yields a distinct Lua closure.
            local nc = newcclosure(function(x) return x * 2 end)
            local wrapped_nc = newlclosure(nc)
            assert(wrapped_nc ~= nc and islclosure(wrapped_nc) and not isnewcclosure(wrapped_nc) and isexecutorclosure(wrapped_nc))
            assert(wrapped_nc(21) == 42)

            -- 3) debug.info("slna") both by value and on active frame (default unnamed + custom name).
            local s, l, n, np, va = debug.info(wrapped_lua, "slna")
            assert(s == "[C]" and l == 1 and n == "" and np == 0 and va == true)

            local named_l = newlclosure(function()
                return debug.info(2, "slna")
            end, "custom_l_name")
            local vs, vl, vn, vnp, vva = debug.info(named_l, "slna")
            assert(vs == "[C]" and vl == 1 and vn == "custom_l_name" and vnp == 0 and vva == true)
            local as, al, an, anp, ava = named_l()
            assert(as == "[C]" and al == 1 and an == "custom_l_name" and anp == 0 and ava == true)

            -- 4) Preserves exact arg count (nil holes), multi-returns (trailing nils), and errors.
            local pack_target = newlclosure(function(...)
                local n_args = select("#", ...)
                local a, b, c, d = ...
                return n_args, a, b, c, d, nil
            end)
            local r = table.pack(pack_target("first", nil, "third"))
            assert(r.n == 6 and r[1] == 3 and r[2] == "first" and r[3] == nil and r[4] == "third" and r[5] == nil and r[6] == nil)
            local r0 = table.pack(pack_target())
            assert(r0.n == 6 and r0[1] == 0)

            local failing = newlclosure(function() error("lclosure_boom") end)
            local fok, ferr = pcall(failing)
            assert(not fok and string.find(tostring(ferr), "lclosure_boom", 1, true) ~= nil)

            -- 5) Environment inheritance (target env -> wrapper env).
            local custom_env = setmetatable({ custom_val = 777 }, { __index = _G })
            local env_fn = function() return custom_val end
            setfenv(env_fn, custom_env)
            local wrapped_env = newlclosure(env_fn)
            assert(getfenv(wrapped_env) == custom_env and wrapped_env() == 777)

            -- 6) Yielding: newlclosure(coroutine.yield) and yielding Lua closure.
            local wrapped_yield = newlclosure(coroutine.yield)
            assert(islclosure(wrapped_yield) and isexecutorclosure(wrapped_yield))
            local co_y = coroutine.create(function(x)
                local a, b, c = wrapped_yield("yield1", nil, x)
                return a, b, c
            end)
            local y1_ok, y1_a, y1_b, y1_c = coroutine.resume(co_y, "yield3")
            assert(y1_ok and y1_a == "yield1" and y1_b == nil and y1_c == "yield3")
            local y2_ok, y2_a, y2_b, y2_c = coroutine.resume(co_y, "resA", nil, "resC")
            assert(y2_ok and y2_a == "resA" and y2_b == nil and y2_c == "resC")

            local wrapped_lua_yield = newlclosure(function(v)
                local got = coroutine.yield(v + 10)
                return got + 5, nil
            end)
            local co_ly = coroutine.create(function()
                return wrapped_lua_yield(3)
            end)
            local ly1_ok, ly1_v = coroutine.resume(co_ly)
            assert(ly1_ok and ly1_v == 13)
            local ly2 = table.pack(coroutine.resume(co_ly, 100))
            assert(ly2.n == 3 and ly2[1] == true and ly2[2] == 105 and ly2[3] == nil)

            -- 7) clonefunction, hookfunction, restorefunction, and hook-with-newlclosure.
            local cloned = clonefunction(wrapped_lua)
            assert(cloned ~= wrapped_lua and islclosure(cloned) and isexecutorclosure(cloned))
            assert(getfenv(cloned) == getfenv(wrapped_lua))
            local c_n, c_a, c_b, c_c = cloned(1, 2, "tail")
            assert(c_n == 1 and c_a == 1 and c_b == 2 and c_c == "tail")

            local prev = hookfunction(wrapped_lua, function(a, b, ...)
                return "hooked", a, b, select("#", ...)
            end)
            assert(isexecutorclosure(wrapped_lua))
            local hk, h_a, h_b, h_n = wrapped_lua(10, 20, "x", "y")
            assert(hk == "hooked" and h_a == 10 and h_b == 20 and h_n == 2)
            local pn, pa, pb, pc = prev(10, 20, "z")
            assert(pn == 1 and pa == 10 and pb == 20 and pc == "z")
            restorefunction(wrapped_lua)
            local rn, ra, rb, rc = wrapped_lua(5, 6, "r")
            assert(rn == 1 and ra == 5 and rb == 6 and rc == "r")

            local target_fn = function(x) return x + 1 end
            hookfunction(target_fn, newlclosure(function(x) return x + 100 end))
            assert(target_fn(4) == 104)
            restorefunction(target_fn)
            assert(target_fn(4) == 5)

            -- 8) Aggressive GC stress when only the newlclosure wrapper roots its inner target + dynamic name.
            local weak_inner = setmetatable({}, { __mode = "v" })
            local wrappers = {}
            for i = 1, 25 do
                local captured_tag = "inner_" .. tostring(i)
                local inner = function(v) return captured_tag .. ":" .. tostring(v) end
                weak_inner[i] = inner
                local dyn_name = "dyn_l_" .. tostring(i)
                wrappers[i] = newlclosure(inner, dyn_name)
                collectgarbage("step", 50)
            end
            collectgarbage("collect")
            for i = 1, 25 do
                assert(weak_inner[i] ~= nil, "inner target prematurely collected at " .. tostring(i))
                assert(debug.info(wrappers[i], "n") == "dyn_l_" .. tostring(i))
                assert(wrappers[i]("ok") == "inner_" .. tostring(i) .. ":ok")
            end
            wrappers = nil
            collectgarbage("collect")
            collectgarbage("collect")
            for i = 1, 25 do
                assert(weak_inner[i] == nil, "wrapped target leaked after wrapper dropped at " .. tostring(i))
            end

            -- 9) protoid != 0, empty "" debugname traceback, setfenv(0, sandbox) C-target env isolation,
            --    setfenv(wl, new_env), direct coroutine.create(wl), 0-return, pcall/xpcall, newcclosure(wl), and >255 varargs.
            local p1 = newlclosure(tostring)
            local p2 = newlclosure(tostring)
            assert(proto_id_of(p1) ~= 0 and proto_id_of(p2) ~= 0 and proto_id_of(p1) ~= proto_id_of(p2))

            local empty_l = newlclosure(function() return debug.traceback("", 2) end, "")
            assert(debug.info(empty_l, "n") == "")
            local empty_l_trace = empty_l()
            assert(string.find(empty_l_trace, "function ", 1, true) == nil, "empty newlclosure debugname leaked 'function ' into traceback: " .. tostring(empty_l_trace))

            local nul_l = newlclosure(function() return debug.traceback("", 2) end, "\0")
            assert(debug.info(nul_l, "n") == "")
            local nul_l_trace = nul_l()
            assert(string.find(nul_l_trace, "function ", 1, true) == nil, "leading-NUL newlclosure debugname leaked 'function ' into traceback: " .. tostring(nul_l_trace))

            local emb_l = newlclosure(function() return debug.info(2, "n") end, "foo\0bar")
            assert(debug.info(emb_l, "n") == "foo" and emb_l() == "foo")

            local root_env = getfenv(0)
            local sandbox = setmetatable({ only_in_sandbox = "yes" }, { __index = root_env })
            local co_env = coroutine.create(function()
                setfenv(0, sandbox)
                local wt = newlclosure(tostring)
                assert(getfenv(wt) == sandbox and getfenv(wt) ~= root_env and getfenv(wt) == getfenv(tostring))
                setfenv(wt, root_env)
                assert(getfenv(wt) == root_env)
                return true
            end)
            local env_ok, env_res = coroutine.resume(co_env)
            assert(env_ok and env_res)

            local zero_ret = newlclosure(function() end)
            assert(table.pack(zero_ret()).n == 0)

            local direct_y = newlclosure(function(x)
                local r = coroutine.yield(x + 1)
                return r * 2
            end)
            local co_direct = coroutine.create(direct_y)
            local cd1, cv1 = coroutine.resume(co_direct, 9)
            assert(cd1 and cv1 == 10)
            local cd2, cv2 = coroutine.resume(co_direct, 21)
            assert(cd2 and cv2 == 42)

            local co_pcall = coroutine.create(function()
                local ok_pc, v_pc = pcall(direct_y, 4)
                return ok_pc, v_pc
            end)
            local pc1_ok, pc1_val = coroutine.resume(co_pcall)
            assert(pc1_ok and pc1_val == 5)
            local pc2_ok, pc2_in_ok, pc2_val = coroutine.resume(co_pcall, 15)
            assert(pc2_ok and pc2_in_ok and pc2_val == 30)

            local x_ok, x_msg = xpcall(newlclosure(function() error("xp_boom") end), function(e) return "caught:" .. tostring(e) end)
            assert(not x_ok and string.find(x_msg, "caught:", 1, true) ~= nil)

            local nc_over_wl = newcclosure(newlclosure(function(a, b) return a + b, nil end))
            local nc_pack = table.pack(nc_over_wl(12, 30))
            assert(nc_pack.n == 2 and nc_pack[1] == 42 and nc_pack[2] == nil)

            local wide_in = {}
            for i = 1, 260 do wide_in[i] = i end
            local wide_l = newlclosure(function(...)
                return select("#", ...), select(1, ...), select(260, ...)
            end)
            local wc, w1, w260 = wide_l(table.unpack(wide_in, 1, 260))
            assert(wc == 260 and w1 == 1 and w260 == 260)

            return true
        "##,
        )
        .eval()?;
    assert!(ok);
    Ok(())
}
