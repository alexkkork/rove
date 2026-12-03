//! Safe entry points for the small, layout-sensitive adapter compiled against
//! this checkout's pinned official Luau VM headers.

use mlua::{Function, Lua};

unsafe extern "C" {
    fn rove_vm_closures_install(state: *mut mlua::ffi::lua_State);
    fn rove_vm_closures_mark(state: *mut mlua::ffi::lua_State, index: i32);
    fn rove_vm_name_unnamed(state: *mut mlua::ffi::lua_State, index: i32);
    fn rove_vm_set_cname(state: *mut mlua::ffi::lua_State, index: i32, name: *const std::ffi::c_char);
    fn rove_vm_name_aliases(state: *mut mlua::ffi::lua_State, index: i32);
    fn rove_vm_make_task_wait(state: *mut mlua::ffi::lua_State);
    fn rove_vm_make_register_then_yield(state: *mut mlua::ffi::lua_State, index: i32, name: *const std::ffi::c_char);
    fn rove_vm_wrap_builtin(state: *mut mlua::ffi::lua_State, index: i32, name: *const std::ffi::c_char);
    fn rove_vm_wrap_builtin_checked(state: *mut mlua::ffi::lua_State, index: i32, check: i32, name: *const std::ffi::c_char);
    fn rove_vm_coroutines_wrap(state: *mut mlua::ffi::lua_State);
}

unsafe extern "C-unwind" {
    fn rove_vm_clone_cfunction(state: *mut mlua::ffi::lua_State) -> std::os::raw::c_int;
}

/// The C function that returns a fresh copy of a C function (same body,
/// name and upvalues), for methods Roblox hands out anew on every index.
pub(super) fn clone_function(lua: &Lua) -> mlua::Result<Function> {
    unsafe { lua.create_c_function(rove_vm_clone_cfunction) }
}

pub(super) fn install(lua: &Lua) -> mlua::Result<()> {
    unsafe {
        lua.exec_raw::<()>((), |state| rove_vm_closures_install(state))?;
    }
    Ok(())
}

pub(super) fn wrap_coroutines(lua: &Lua) -> mlua::Result<()> {
    unsafe {
        lua.exec_raw::<()>((), |state| rove_vm_coroutines_wrap(state))?;
    }
    Ok(())
}

pub(super) fn mark(lua: &Lua, function: &Function) -> mlua::Result<()> {
    unsafe {
        lua.exec_raw::<()>((function,), |state| rove_vm_closures_mark(state, -1))?;
    }
    Ok(())
}

/// Give every unnamed host function in `table` (and its library sub-tables)
/// its key as debug name, like Luau's built-ins.
pub(super) fn name_unnamed(lua: &Lua, table: mlua::Table) -> mlua::Result<()> {
    unsafe { lua.exec_raw::<()>((table,), |state| rove_vm_name_unnamed(state, -1)) }
}
pub(super) fn name_aliases(lua: &Lua, table: mlua::Table) -> mlua::Result<()> {
    unsafe { lua.exec_raw::<()>((table,), |state| rove_vm_name_aliases(state, -1)) }
}

/// A plain named C closure forwarding to a Luau-written built-in.
pub(super) fn wrap_builtin(lua: &Lua, function: Function, name: &str) -> mlua::Result<Function> {
    let name = std::ffi::CString::new(name).map_err(|_| mlua::Error::RuntimeError("name contains NUL".into()))?;
    unsafe {
        lua.exec_raw::<Function>((function,), |state| {
            rove_vm_wrap_builtin(state, -1, name.as_ptr());
            mlua::ffi::lua_remove(state, -2);
        })
    }
}

/// Name a native function in place (its debug.info "n"), if unnamed.
pub(super) fn set_cname(lua: &Lua, function: &Function, name: &str) -> mlua::Result<()> {
    let name = std::ffi::CString::new(name).map_err(|_| mlua::Error::RuntimeError("name contains NUL".into()))?;
    unsafe {
        lua.exec_raw::<()>((function.clone(),), |state| {
            rove_vm_set_cname(state, -1, name.as_ptr());
        })
    }
}

/// wrap_builtin with a validator run first: its error, or a string it
/// returns, is raised from the named native frame.
pub(super) fn wrap_builtin_checked(lua: &Lua, function: Function, check: Function, name: &str) -> mlua::Result<Function> {
    let name = std::ffi::CString::new(name).map_err(|_| mlua::Error::RuntimeError("name contains NUL".into()))?;
    unsafe {
        lua.exec_raw::<Function>((function, check), |state| {
            rove_vm_wrap_builtin_checked(state, -2, -1, name.as_ptr());
            mlua::ffi::lua_remove(state, -2);
            mlua::ffi::lua_remove(state, -2);
        })
    }
}

/// task.wait as a native closure over the scheduler's yield marker.
/// A native built-in that calls `register` with its arguments and then
/// yields; the thread's resume values are its results (RBXScriptSignal:Wait).
pub(super) fn register_then_yield(lua: &Lua, register: Function, name: &str) -> mlua::Result<Function> {
    let name = std::ffi::CString::new(name).map_err(|_| mlua::Error::RuntimeError("name contains NUL".into()))?;
    unsafe {
        lua.exec_raw::<Function>((register,), |state| {
            rove_vm_make_register_then_yield(state, -1, name.as_ptr());
            mlua::ffi::lua_remove(state, -2);
        })
    }
}

pub(super) fn make_task_wait(lua: &Lua, marker: mlua::Value) -> mlua::Result<Function> {
    unsafe { lua.exec_raw::<Function>((marker,), |state| rove_vm_make_task_wait(state)) }
}
