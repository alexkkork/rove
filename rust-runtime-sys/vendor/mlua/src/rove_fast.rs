//! Rove: the pieces a hand-written `lua_CFunction` needs to read and make
//! userdata of a registered type without the callback layer (argument
//! conversion into `Value`s, reference-thread round trips, a protected call
//! per allocation). The host puts such a function in front of its hottest
//! constructors and operators (`CFrame.new`, `CFrame * CFrame`, `Color3.new`)
//! and falls back to the ordinary callback for everything it does not handle.
//!
//! None of these functions can raise a Lua error:
//! * `borrow` only reads the stack;
//! * `push_new` allocates one small userdata, and only when
//!   `ample_headroom` says the memory limit is far away (otherwise it
//!   refuses and the caller takes its ordinary, protected path).

use std::os::raw::c_int;

use crate::memory::MemoryState;
use crate::userdata::{collect_userdata, UserDataStorage};

/// True when at least 8 MiB remain under the Lua memory limit (and the limit
/// was not just hit), so a small allocation cannot fail. The same test as
/// `RawLua::ample_memory_headroom`.
#[inline]
pub unsafe fn ample_headroom(state: *mut ffi::lua_State) -> bool {
    let mem_state = MemoryState::get(state);
    if mem_state.is_null() {
        return false;
    }
    let limit = (*mem_state).memory_limit();
    let used = (*mem_state).used_memory();
    limit > 0 && limit > used && limit - used > 8 * 1024 * 1024 && !MemoryState::limit_reached(state)
}

/// Whether the value at `index` is a userdata whose metatable is the table
/// at `metatable` (a stack or upvalue index).
#[inline]
pub unsafe fn has_metatable(state: *mut ffi::lua_State, index: c_int, metatable: c_int) -> bool {
    if ffi::lua_type(state, index) != ffi::LUA_TUSERDATA {
        return false;
    }
    let ours = ffi::lua_topointer(state, metatable);
    !ours.is_null() && ffi::lua_getmetatablepointer(state, index) == ours
}

/// Calls `f` with the `T` in the userdata at `index`. The caller must have
/// established that the userdata is a `T` (its metatable is the one mlua
/// registered for `T`: see `has_metatable`; a destructed userdata has
/// another). `None` when the value is mutably borrowed.
#[inline]
pub unsafe fn borrow<T: 'static, R>(state: *mut ffi::lua_State, index: c_int, f: impl FnOnce(&T) -> R) -> Option<R> {
    let storage = ffi::lua_touserdata(state, index) as *const UserDataStorage<T>;
    if storage.is_null() {
        return None;
    }
    (*storage).try_borrow_scoped(f).ok()
}

/// Pushes a new userdata holding `value` with the metatable at `metatable`
/// (which must be the one mlua registered for `T`). Returns false, pushing
/// nothing, when memory is too tight to allocate without a protected call.
/// Needs two free stack slots.
#[inline]
pub unsafe fn push_new<T: 'static>(state: *mut ffi::lua_State, metatable: c_int, value: T) -> bool {
    if std::mem::size_of::<UserDataStorage<T>>() >= 64 * 1024 || !ample_headroom(state) {
        return false;
    }
    // An absolute index: the userdata is pushed before the metatable is read.
    let metatable = if metatable < 0 && metatable > ffi::LUA_REGISTRYINDEX {
        ffi::lua_absindex(state, metatable)
    } else {
        metatable
    };
    let storage = ffi::lua_newuserdatadtor(
        state,
        std::mem::size_of::<UserDataStorage<T>>(),
        collect_userdata::<UserDataStorage<T>>,
    ) as *mut UserDataStorage<T>;
    std::ptr::write(storage, UserDataStorage::new(value));
    ffi::lua_pushvalue(state, metatable);
    ffi::lua_setmetatable(state, -2);
    true
}
