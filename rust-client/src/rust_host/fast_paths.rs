//! Native front ends for the datatype operations scripts run most
//! (`CFrame.new(x, y, z)`, `cf * cf`, `cf.Position`, `Color3.new`,
//! `UDim2.new`, ...). Each is a plain `lua_CFunction` placed in front of the
//! ordinary host function: it answers the well-typed case itself, with the
//! same arithmetic, and hands every other call (other overloads, conversions,
//! errors) to the function it wraps, so results and messages are unchanged.
//! What it skips is the general callback layer: arguments converted to
//! `Value`s and back, reference-thread round trips, a protected call per
//! allocation. That layer was four fifths of a `CFrame.new`.
//!
//! Upvalue 1 of every front end is the wrapped function and upvalue 2 the
//! userdata type's metatable, or `false` until it is known (see
//! `learn_metatable`).
//!
//! Nothing here can raise a Lua error except the fallback call, which is made
//! with no Rust value alive: see `mlua::rove_fast` for why the allocation
//! cannot fail.

use std::os::raw::{c_char, c_int};

use mlua::ffi::{self, lua_State};
use mlua::{Function, Lua, Table, Value};

pub(crate) use mlua::rove_fast::{borrow, has_metatable, push_new};

unsafe extern "C-unwind" {
    /// vm_closures.cpp: calls the function in upvalue 1 of the running
    /// function with the `nargs` values on top, leaving `nresults` results;
    /// raises its error with the calling script's position where the host
    /// would have added it.
    fn rove_vm_fast_fallback(state: *mut lua_State, nargs: c_int, nresults: c_int) -> c_int;
}

/// The metatable upvalue of the running front end.
pub(crate) const METATABLE: c_int = ffi::lua_upvalueindex(2);

/// Whether the front end knows its type's metatable yet.
#[inline]
pub(crate) unsafe fn metatable_known(state: *mut lua_State) -> bool {
    ffi::lua_type(state, METATABLE) == ffi::LUA_TTABLE
}

/// The ordinary function, with every argument, for one result.
#[inline]
pub(crate) unsafe fn fallback(state: *mut lua_State) -> c_int {
    rove_vm_fast_fallback(state, ffi::lua_gettop(state), 1)
}

/// `fallback` for a constructor whose type has no metatable until its first
/// value is made: the metatable of the userdata it returns is remembered, so
/// later calls can make their own.
#[inline]
pub(crate) unsafe fn fallback_learning(state: *mut lua_State) -> c_int {
    let results = rove_vm_fast_fallback(state, ffi::lua_gettop(state), 1);
    if !metatable_known(state) && ffi::lua_type(state, -1) == ffi::LUA_TUSERDATA && ffi::lua_getmetatable(state, -1) != 0 {
        ffi::lua_replace(state, METATABLE);
    }
    results
}

/// Whether arguments `from..=to` are all numbers.
#[inline]
pub(crate) unsafe fn all_numbers(state: *mut lua_State, from: c_int, to: c_int) -> bool {
    (from..=to).all(|i| ffi::lua_type(state, i) == ffi::LUA_TNUMBER)
}

/// Argument `index` when it is a number, 0 when it is nil or absent, and
/// `None` for anything else (the ordinary function converts those).
#[inline]
pub(crate) unsafe fn number_or_absent(state: *mut lua_State, index: c_int) -> Option<f64> {
    match ffi::lua_type(state, index) {
        ffi::LUA_TNUMBER => Some(ffi::lua_tonumber(state, index)),
        ffi::LUA_TNIL | ffi::LUA_TNONE => Some(0.0),
        _ => None,
    }
}

/// Puts `front` in front of `original`. `metatable` is the userdata type's
/// metatable when it already exists.
pub(crate) fn wrap(
    lua: &Lua,
    original: Function,
    metatable: Option<&Table>,
    front: ffi::lua_CFunction,
) -> mlua::Result<Function> {
    let metatable = match metatable {
        Some(table) => Value::Table(table.clone()),
        None => Value::Boolean(false),
    };
    unsafe {
        lua.exec_raw((original, metatable), |state| {
            ffi::lua_pushcclosurek(state, front, std::ptr::null::<c_char>(), 2, None);
        })
    }
}

/// The raw metatable of a userdata value.
pub(crate) fn metatable_of(lua: &Lua, userdata: &mlua::AnyUserData) -> mlua::Result<Option<Table>> {
    unsafe {
        lua.exec_raw((userdata.clone(),), |state| {
            if ffi::lua_getmetatable(state, -1) == 0 {
                ffi::lua_pushnil(state);
            }
            ffi::lua_remove(state, -2);
        })
    }
}

/// Puts `front` in front of the metamethod `name` of `metatable`.
pub(crate) fn wrap_metamethod(
    lua: &Lua,
    metatable: &Table,
    name: &str,
    front: ffi::lua_CFunction,
) -> mlua::Result<()> {
    let Value::Function(original) = metatable.raw_get::<Value>(name)? else {
        return Ok(());
    };
    let wrapped = wrap(lua, original, Some(metatable), front)?;
    // The type's __namecall finds methods without the lookup while __index
    // is the type's own: tell it this is still the type's own.
    if name == "__index" {
        if let Value::Function(namecall) = metatable.raw_get::<Value>("__namecall")? {
            unsafe {
                lua.exec_raw::<()>((namecall, wrapped.clone()), |state| {
                    ffi::lua_setupvalue(state, -2, 3);
                    ffi::lua_pop(state, 1);
                })?;
            }
        }
    }
    let readonly = metatable.is_readonly();
    metatable.set_readonly(false);
    let stored = metatable.raw_set(name, wrapped);
    metatable.set_readonly(readonly);
    stored
}
