use std::any::TypeId;
use std::os::raw::c_int;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use rustc_hash::FxHashMap;

use super::UserDataStorage;
use crate::error::{Error, Result};
use crate::types::CallbackPtr;
use crate::util::{check_stack, get_userdata, rawget_field, rawset_field, take_userdata};

// Userdata type hints,  used to match types of wrapped userdata
#[derive(Clone, Copy)]
pub(crate) struct TypeIdHints {
    t: TypeId,

    #[cfg(all(feature = "userdata-wrappers", not(feature = "send")))]
    rc: TypeId,
    #[cfg(all(feature = "userdata-wrappers", not(feature = "send")))]
    rc_refcell: TypeId,

    #[cfg(feature = "userdata-wrappers")]
    arc: TypeId,
    #[cfg(feature = "userdata-wrappers")]
    arc_mutex: TypeId,
    #[cfg(feature = "userdata-wrappers")]
    arc_rwlock: TypeId,
    #[cfg(feature = "userdata-wrappers")]
    arc_pl_mutex: TypeId,
    #[cfg(feature = "userdata-wrappers")]
    arc_pl_rwlock: TypeId,
}

impl TypeIdHints {
    pub(crate) fn new<T: 'static>() -> Self {
        Self {
            t: TypeId::of::<T>(),

            #[cfg(all(feature = "userdata-wrappers", not(feature = "send")))]
            rc: TypeId::of::<std::rc::Rc<T>>(),
            #[cfg(all(feature = "userdata-wrappers", not(feature = "send")))]
            rc_refcell: TypeId::of::<std::rc::Rc<std::cell::RefCell<T>>>(),

            #[cfg(feature = "userdata-wrappers")]
            arc: TypeId::of::<std::sync::Arc<T>>(),
            #[cfg(feature = "userdata-wrappers")]
            arc_mutex: TypeId::of::<std::sync::Arc<std::sync::Mutex<T>>>(),
            #[cfg(feature = "userdata-wrappers")]
            arc_rwlock: TypeId::of::<std::sync::Arc<std::sync::RwLock<T>>>(),
            #[cfg(feature = "userdata-wrappers")]
            arc_pl_mutex: TypeId::of::<std::sync::Arc<parking_lot::Mutex<T>>>(),
            #[cfg(feature = "userdata-wrappers")]
            arc_pl_rwlock: TypeId::of::<std::sync::Arc<parking_lot::RwLock<T>>>(),
        }
    }

    #[inline(always)]
    pub(crate) fn type_id(&self) -> TypeId {
        self.t
    }
}

pub(crate) unsafe fn borrow_userdata_scoped<T, R>(
    state: *mut ffi::lua_State,
    idx: c_int,
    type_id: Option<TypeId>,
    type_hints: TypeIdHints,
    f: impl FnOnce(&T) -> R,
) -> Result<R> {
    match type_id {
        Some(type_id) if type_id == type_hints.t => {
            let ud = get_userdata::<UserDataStorage<T>>(state, idx);
            (*ud).try_borrow_scoped(|ud| f(ud))
        }

        #[cfg(all(feature = "userdata-wrappers", not(feature = "send")))]
        Some(type_id) if type_id == type_hints.rc => {
            let ud = get_userdata::<UserDataStorage<std::rc::Rc<T>>>(state, idx);
            (*ud).try_borrow_scoped(|ud| f(ud))
        }
        #[cfg(all(feature = "userdata-wrappers", not(feature = "send")))]
        Some(type_id) if type_id == type_hints.rc_refcell => {
            let ud = get_userdata::<UserDataStorage<std::rc::Rc<std::cell::RefCell<T>>>>(state, idx);
            (*ud).try_borrow_scoped(|ud| {
                let ud = ud.try_borrow().map_err(|_| Error::UserDataBorrowError)?;
                Ok(f(&ud))
            })?
        }

        #[cfg(feature = "userdata-wrappers")]
        Some(type_id) if type_id == type_hints.arc => {
            let ud = get_userdata::<UserDataStorage<std::sync::Arc<T>>>(state, idx);
            (*ud).try_borrow_scoped(|ud| f(ud))
        }
        #[cfg(feature = "userdata-wrappers")]
        Some(type_id) if type_id == type_hints.arc_mutex => {
            let ud = get_userdata::<UserDataStorage<std::sync::Arc<std::sync::Mutex<T>>>>(state, idx);
            (*ud).try_borrow_scoped(|ud| {
                let ud = ud.try_lock().map_err(|_| Error::UserDataBorrowError)?;
                Ok(f(&ud))
            })?
        }
        #[cfg(feature = "userdata-wrappers")]
        Some(type_id) if type_id == type_hints.arc_rwlock => {
            let ud = get_userdata::<UserDataStorage<std::sync::Arc<std::sync::RwLock<T>>>>(state, idx);
            (*ud).try_borrow_scoped(|ud| {
                let ud = ud.try_read().map_err(|_| Error::UserDataBorrowError)?;
                Ok(f(&ud))
            })?
        }
        #[cfg(feature = "userdata-wrappers")]
        Some(type_id) if type_id == type_hints.arc_pl_mutex => {
            let ud = get_userdata::<UserDataStorage<std::sync::Arc<parking_lot::Mutex<T>>>>(state, idx);
            (*ud).try_borrow_scoped(|ud| {
                let ud = ud.try_lock().ok_or(Error::UserDataBorrowError)?;
                Ok(f(&ud))
            })?
        }
        #[cfg(feature = "userdata-wrappers")]
        Some(type_id) if type_id == type_hints.arc_pl_rwlock => {
            let ud = get_userdata::<UserDataStorage<std::sync::Arc<parking_lot::RwLock<T>>>>(state, idx);
            (*ud).try_borrow_scoped(|ud| {
                let ud = ud.try_read().ok_or(Error::UserDataBorrowError)?;
                Ok(f(&ud))
            })?
        }
        _ => Err(Error::UserDataTypeMismatch),
    }
}

pub(crate) unsafe fn borrow_userdata_scoped_mut<T, R>(
    state: *mut ffi::lua_State,
    idx: c_int,
    type_id: Option<TypeId>,
    type_hints: TypeIdHints,
    f: impl FnOnce(&mut T) -> R,
) -> Result<R> {
    match type_id {
        Some(type_id) if type_id == type_hints.t => {
            let ud = get_userdata::<UserDataStorage<T>>(state, idx);
            (*ud).try_borrow_scoped_mut(|ud| f(ud))
        }

        #[cfg(all(feature = "userdata-wrappers", not(feature = "send")))]
        Some(type_id) if type_id == type_hints.rc => {
            let ud = get_userdata::<UserDataStorage<std::rc::Rc<T>>>(state, idx);
            (*ud).try_borrow_scoped_mut(|ud| match std::rc::Rc::get_mut(ud) {
                Some(ud) => Ok(f(ud)),
                None => Err(Error::UserDataBorrowMutError),
            })?
        }
        #[cfg(all(feature = "userdata-wrappers", not(feature = "send")))]
        Some(type_id) if type_id == type_hints.rc_refcell => {
            let ud = get_userdata::<UserDataStorage<std::rc::Rc<std::cell::RefCell<T>>>>(state, idx);
            (*ud).try_borrow_scoped(|ud| {
                let mut ud = ud.try_borrow_mut().map_err(|_| Error::UserDataBorrowMutError)?;
                Ok(f(&mut ud))
            })?
        }

        #[cfg(feature = "userdata-wrappers")]
        Some(type_id) if type_id == type_hints.arc => {
            let ud = get_userdata::<UserDataStorage<std::sync::Arc<T>>>(state, idx);
            (*ud).try_borrow_scoped_mut(|ud| match std::sync::Arc::get_mut(ud) {
                Some(ud) => Ok(f(ud)),
                None => Err(Error::UserDataBorrowMutError),
            })?
        }
        #[cfg(feature = "userdata-wrappers")]
        Some(type_id) if type_id == type_hints.arc_mutex => {
            let ud = get_userdata::<UserDataStorage<std::sync::Arc<std::sync::Mutex<T>>>>(state, idx);
            (*ud).try_borrow_scoped_mut(|ud| {
                let mut ud = ud.try_lock().map_err(|_| Error::UserDataBorrowMutError)?;
                Ok(f(&mut ud))
            })?
        }
        #[cfg(feature = "userdata-wrappers")]
        Some(type_id) if type_id == type_hints.arc_rwlock => {
            let ud = get_userdata::<UserDataStorage<std::sync::Arc<std::sync::RwLock<T>>>>(state, idx);
            (*ud).try_borrow_scoped_mut(|ud| {
                let mut ud = ud.try_write().map_err(|_| Error::UserDataBorrowMutError)?;
                Ok(f(&mut ud))
            })?
        }
        #[cfg(feature = "userdata-wrappers")]
        Some(type_id) if type_id == type_hints.arc_pl_mutex => {
            let ud = get_userdata::<UserDataStorage<std::sync::Arc<parking_lot::Mutex<T>>>>(state, idx);
            (*ud).try_borrow_scoped_mut(|ud| {
                let mut ud = ud.try_lock().ok_or(Error::UserDataBorrowMutError)?;
                Ok(f(&mut ud))
            })?
        }
        #[cfg(feature = "userdata-wrappers")]
        Some(type_id) if type_id == type_hints.arc_pl_rwlock => {
            let ud = get_userdata::<UserDataStorage<std::sync::Arc<parking_lot::RwLock<T>>>>(state, idx);
            (*ud).try_borrow_scoped_mut(|ud| {
                let mut ud = ud.try_write().ok_or(Error::UserDataBorrowMutError)?;
                Ok(f(&mut ud))
            })?
        }
        _ => Err(Error::UserDataTypeMismatch),
    }
}

// Populates the given table with the appropriate members to be a userdata metatable for the given
// type. This function takes the given table at the `metatable` index, and adds an appropriate
// `__gc` member to it for the given type and a `__metatable` entry to protect the table from script
// access. The function also, if given a `field_getters` or `methods` tables, will create an
// `__index` metamethod (capturing previous one) to lookup in `field_getters` first, then `methods`
// and falling back to the captured `__index` if no matches found.
// The same is also applicable for `__newindex` metamethod and `field_setters` table.
// Internally uses 9 stack spaces and does not call checkstack.
pub(crate) unsafe fn init_userdata_metatable(
    state: *mut ffi::lua_State,
    metatable: c_int,
    field_getters: Option<c_int>,
    field_setters: Option<c_int>,
    methods: Option<c_int>,
    _methods_map: Option<(FxHashMap<Vec<u8>, CallbackPtr>, c_int)>, // Used only in Luau for `__namecall`
) -> Result<()> {
    // Rove: every userdata with any __index (and every one for __newindex)
    // goes through the generated wrappers, so Roblox's member-lookup and
    // assignment rules apply uniformly.
    let has_custom_index = {
        let t = rawget_field(state, metatable, "__index")?;
        ffi::lua_pop(state, 1);
        t == ffi::LUA_TFUNCTION || t == ffi::LUA_TTABLE
    };
    if field_getters.is_some() || methods.is_some() || has_custom_index {
        // Rove: Instance's __index is one native function, like Roblox's
        // (scripts locate it on an error's stack), around the generated Luau
        // helper; every other type's is one native function by itself
        // (rust-runtime-sys vm_closures.cpp userdata_index).
        check_stack(state, 2)?;
        rawget_field(state, metatable, "__type")?;
        let (instance, own_dispatch) = {
            let mut len = 0usize;
            let name = ffi::lua_tolstring(state, -1, &mut len);
            let type_name: &[u8] = if name.is_null() { b"" } else { std::slice::from_raw_parts(name as *const u8, len) };
            let instance = type_name == b"Instance";
            // Types whose obj:Method(...) is not dispatched by the native
            // __namecall below (see there).
            let own_dispatch = instance
                || matches!(type_name, b"RBXScriptSignal" | b"RBXScriptConnection" | b"EnumItem" | b"Enum" | b"Enums");
            (instance, own_dispatch)
        };
        ffi::lua_pop(state, 1);

        // Instance's native lookup keeps the generated Luau helper behind it
        // for what it does not do itself (a property called as a method is
        // told apart from the caller's frames there). A type with field
        // getters, no methods and an `__index` table (the helper's common
        // case, without that rule: Tweens, tracks and the other Instance
        // types of their own) gets the native one behind it instead.
        let index_type = rawget_field(state, metatable, "__index")?;
        ffi::lua_pop(state, 1);
        let luau_helper =
            instance && !(field_getters.is_some() && methods.is_none() && index_type == ffi::LUA_TTABLE);
        if luau_helper {
            // Push `__index` generator function
            init_userdata_metatable_index(state)?;
        }

        let index_type = rawget_field(state, metatable, "__index")?;
        match index_type {
            ffi::LUA_TNIL | ffi::LUA_TTABLE | ffi::LUA_TFUNCTION => {
                for &idx in &[field_getters, methods] {
                    if let Some(idx) = idx {
                        ffi::lua_pushvalue(state, idx);
                    } else {
                        ffi::lua_pushnil(state);
                    }
                }
                // Rove: the type name, for the datatypes whose methods are
                // handed out fresh on every index, and the metatable, which
                // its values were made with.
                check_stack(state, 2)?;
                rawget_field(state, metatable, "__type")?;
                ffi::lua_pushvalue(state, metatable);

                if luau_helper {
                    // Generate `__index`
                    protect_lua!(state, 6, 1, fn(state) ffi::lua_call(state, 5, 1))?;
                } else {
                    unsafe extern "C-unwind" {
                        fn rove_vm_make_userdata_index(state: *mut ffi::lua_State);
                    }
                    protect_lua!(state, 5, 1, fn(state) rove_vm_make_userdata_index(state))?;
                }

                if instance {
                    unsafe extern "C-unwind" {
                        fn rove_vm_wrap_instance_index(state: *mut ffi::lua_State);
                    }
                    // The native __index does the generated helper's steps
                    // itself: it gets the getters, the methods and the
                    // type's own __index besides the helper, and the
                    // metatable its values are made with.
                    check_stack(state, 7)?;
                    for &idx in &[field_getters, methods] {
                        if let Some(idx) = idx {
                            ffi::lua_pushvalue(state, idx);
                        } else {
                            ffi::lua_pushnil(state);
                        }
                    }
                    rawget_field(state, metatable, "__index")?;
                    ffi::lua_pushvalue(state, metatable);
                    protect_lua!(state, 5, 1, fn(state) rove_vm_wrap_instance_index(state))?;
                }
                // Rove: obj:Method(...) on a host datatype goes through a
                // native __namecall, like Roblox's (the type's methods, its
                // field getters, the __index just made and the metatable its
                // values are made with). A type without
                // an `__index` of its own keeps its methods in the `__index`
                // table. Instances have their own dispatch, and signals,
                // connections and enums have no __namecall on Roblox either.
                if !own_dispatch && (methods.is_some() || index_type == ffi::LUA_TTABLE) {
                    unsafe extern "C-unwind" {
                        fn rove_vm_make_userdata_namecall(state: *mut ffi::lua_State);
                    }
                    check_stack(state, 6)?;
                    match methods {
                        Some(idx) => ffi::lua_pushvalue(state, idx),
                        None => {
                            rawget_field(state, metatable, "__index")?;
                        }
                    }
                    match field_getters {
                        Some(idx) => ffi::lua_pushvalue(state, idx),
                        None => ffi::lua_pushnil(state),
                    }
                    ffi::lua_pushvalue(state, -3);
                    ffi::lua_pushvalue(state, metatable);
                    protect_lua!(state, 4, 1, fn(state) rove_vm_make_userdata_namecall(state))?;
                    rawset_field(state, metatable, "__namecall")?;
                }
            }
            _ => mlua_panic!("improper `__index` type: {}", index_type),
        }

        rawset_field(state, metatable, "__index")?;

        #[cfg(feature = "luau")]
        if let Some((methods_map, owners)) = _methods_map {
            // In Luau we can speedup method calls by providing a dedicated `__namecall` metamethod
            push_userdata_metatable_namecall(state, methods_map, owners)?;
            rawset_field(state, metatable, "__namecall")?;
        }
    }

    {
        // Rove: every type's `__newindex` is one native function, like
        // Roblox's (rust-runtime-sys vm_closures.cpp userdata_newindex): the
        // field setters first, then Roblox's assignment rules, then the
        // type's own `__newindex` (captured here).
        unsafe extern "C-unwind" {
            fn rove_vm_make_userdata_newindex(state: *mut ffi::lua_State);
        }
        let newindex_type = rawget_field(state, metatable, "__newindex")?;
        match newindex_type {
            ffi::LUA_TNIL | ffi::LUA_TTABLE | ffi::LUA_TFUNCTION => {
                check_stack(state, 2)?;
                match field_setters {
                    Some(field_setters) => ffi::lua_pushvalue(state, field_setters),
                    None => ffi::lua_pushnil(state),
                }
                protect_lua!(state, 2, 1, fn(state) rove_vm_make_userdata_newindex(state))?;
            }
            _ => mlua_panic!("improper `__newindex` type: {}", newindex_type),
        }

        rawset_field(state, metatable, "__newindex")?;
    }

    // Rove: getmetatable(instance) answers like Roblox.
    ffi::lua_pushstring(state, cstr!("The metatable is locked"));
    rawset_field(state, metatable, "__metatable")?;

    Ok(())
}

unsafe extern "C-unwind" fn lua_error_impl(state: *mut ffi::lua_State) -> c_int {
    // Rove: an argument error from these member helpers carries the position
    // of the script line that indexed, as Roblox's own __index/__newindex
    // raise it ("Script:3: invalid argument #2 (string expected, got nil)").
    // The helpers' own frames (=__mlua_index / =__mlua_newindex) are skipped.
    let mut len = 0usize;
    let p = ffi::lua_tolstring(state, -1, &mut len);
    if !p.is_null() && std::slice::from_raw_parts(p as *const u8, len).starts_with(b"invalid argument #") {
        for level in 1..8 {
            ffi::luaL_where(state, level);
            let mut wlen = 0usize;
            let w = ffi::lua_tolstring(state, -1, &mut wlen);
            let where_ = if w.is_null() { &[][..] } else { std::slice::from_raw_parts(w as *const u8, wlen) };
            if where_.starts_with(b"__mlua_") {
                ffi::lua_pop(state, 1);
                continue;
            }
            if where_.is_empty() {
                ffi::lua_pop(state, 1);
            } else {
                ffi::lua_insert(state, -2);
                ffi::lua_concat(state, 2);
            }
            break;
        }
    }
    ffi::lua_error(state);
}

// Rove: whether the member lookup running under this helper was made by
// obj:key(...) for this key (see vm_closures.cpp).
unsafe extern "C-unwind" fn lua_isnamecall_impl(state: *mut ffi::lua_State) -> c_int {
    unsafe extern "C" {
        fn rove_vm_index_by_namecall(state: *mut ffi::lua_State, key: *const std::os::raw::c_char, key_len: usize) -> c_int;
    }
    let mut len = 0usize;
    let key = ffi::lua_tolstring(state, 1, &mut len);
    let found = !key.is_null() && rove_vm_index_by_namecall(state, key, len) != 0;
    ffi::lua_pushboolean(state, found as c_int);
    1
}

// Rove: nil when the value at 1 is a userdata made with the metatable at 2
// (a value of that type), else what it is ("table", "userdata", "Color3", ...).
unsafe extern "C-unwind" fn lua_selftype_impl(state: *mut ffi::lua_State) -> c_int {
    let made_with = crate::util::rove_userdata_type_metatable(state, 1);
    if !made_with.is_null() && made_with == ffi::lua_topointer(state, 2) {
        ffi::lua_pushnil(state);
    } else {
        let mut len = 0usize;
        let name = crate::util::rove_value_typename(state, 1, &mut len);
        ffi::lua_pushlstring(state, name, len);
    }
    1
}

unsafe extern "C-unwind" fn lua_isfunction_impl(state: *mut ffi::lua_State) -> c_int {
    ffi::lua_pushboolean(state, ffi::lua_isfunction(state, -1));
    1
}

unsafe extern "C-unwind" fn lua_istable_impl(state: *mut ffi::lua_State) -> c_int {
    ffi::lua_pushboolean(state, ffi::lua_istable(state, -1));
    1
}

unsafe extern "C-unwind" {
    // rust-runtime-sys (vm_closures.cpp): a found member, for a self that is
    // a value of the type, as a fresh copy for the types that hand those out.
    fn rove_vm_member_for(state: *mut ffi::lua_State) -> c_int;
}

unsafe fn init_userdata_metatable_index(state: *mut ffi::lua_State) -> Result<()> {
    let index_key = &USERDATA_METATABLE_INDEX as *const u8 as *const _;
    if ffi::lua_rawgetp(state, ffi::LUA_REGISTRYINDEX, index_key) == ffi::LUA_TFUNCTION {
        return Ok(());
    }
    ffi::lua_pop(state, 1);

    // Create and cache `__index` generator
    let code = cr#"
        local error, isfunction, istable, isnamecall, selftype, memberfor = ...
        -- Roblox makes a fresh function each time one of these datatypes'
        -- methods is indexed (Vector2.one.Dot ~= Vector2.one.Dot): see memberfor.
        local FRESH = { Vector2 = true, Color3 = true, UDim2 = true, Random = true, DateTime = true, CFrame = true,
            RBXScriptSignal = true, RBXScriptConnection = true }
        -- Rove: Roblox's member lookup rules. Most datatypes reject a
        -- non-string key; these quote it ('1' is not a valid member of X)
        -- and the Instance/Enum family looks numbers up as strings.
        local QUOTED = { BrickColor = true, Path2DControlPoint = true, NumberRange = true, Rect = true,
            TweenInfo = true, UDim = true, Font = true, PhysicalProperties = true, Faces = true, Axes = true,
            Vector3int16 = true, NumberSequence = true, ColorSequence = true, NumberSequenceKeypoint = true,
            PathWaypoint = true, CatalogSearchParams = true }
        local COERCE = { Instance = true, Enums = true, Enum = true, EnumItem = true,
            RBXScriptSignal = true, RBXScriptConnection = true }
        -- Only Roblox's own datatypes follow these rules; Rove's other
        -- userdata (Drawing, SharedTable, ...) keep their behaviour.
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
            -- Rove: a self that is no value of this type (a table or another
            -- value a script gave the type's metatable) is refused before a
            -- member is looked up for it, as Roblox's own __index refuses it.
            -- Field getters check their self themselves; `memberfor` checks
            -- it with the member it hands out.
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
            -- Common case: has field getters and index is a table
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

            -- Roblox: obj:Name() on an Instance finds methods only, so a
            -- property called that way is not a valid member.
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
                            -- The class name comes straight from its getter: self.ClassName
                            -- would come back here, and for game:ClassName() the caller's
                            -- namecall still matches, so it recursed to a C stack overflow.
                            local class_getter = field_getters.ClassName
                            local class_name = if class_getter then class_getter(self) else self.ClassName
                            error(key .. " is not a valid member of " .. class_name .. " \"" .. self:GetFullName() .. "\"")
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
                    -- The type's own __index checks its self.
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
    protect_lua!(state, 0, 1, |state| {
        let ret = ffi::luaL_loadbuffer(state, code.as_ptr(), code.count_bytes(), cstr!("=__mlua_index"));
        if ret != ffi::LUA_OK {
            ffi::lua_error(state);
        }
        ffi::lua_pushcfunction(state, lua_error_impl);
        ffi::lua_pushcfunction(state, lua_isfunction_impl);
        ffi::lua_pushcfunction(state, lua_istable_impl);
        ffi::lua_pushcfunction(state, lua_isnamecall_impl);
        ffi::lua_pushcfunction(state, lua_selftype_impl);
        ffi::lua_pushcfunction(state, rove_vm_member_for);
        ffi::lua_call(state, 6, 1);

        #[cfg(feature = "luau-jit")]
        if ffi::luau_codegen_supported() != 0 {
            ffi::luau_codegen_compile(state, -1);
        }

        // Store in the registry
        ffi::lua_pushvalue(state, -1);
        ffi::lua_rawsetp(state, ffi::LUA_REGISTRYINDEX, index_key);
    })
}

#[cfg(feature = "luau")]
unsafe fn push_userdata_metatable_namecall(
    state: *mut ffi::lua_State,
    methods_map: FxHashMap<Vec<u8>, CallbackPtr>,
    owners: c_int,
) -> Result<()> {
    unsafe extern "C-unwind" fn namecall(state: *mut ffi::lua_State) -> c_int {
        let name = ffi::lua_namecallatom(state, ptr::null_mut());
        if name.is_null() {
            ffi::luaL_error(state, cstr!("attempt to call an unknown method"));
        }
        let name_cs = std::ffi::CStr::from_ptr(name);
        let methods_map = get_userdata::<FxHashMap<Vec<u8>, CallbackPtr>>(state, ffi::lua_upvalueindex(1));
        let callback_ptr = match (*methods_map).get(name_cs.to_bytes()) {
            Some(ptr) => *ptr,
            #[rustfmt::skip]
            None => ffi::luaL_error(state, cstr!("attempt to call an unknown method '%s'"), name),
        };
        crate::state::callback_error_ext(state, ptr::null_mut(), true, |extra, nargs| {
            let rawlua = (*extra).raw_lua();
            (*callback_ptr)(rawlua, nargs)
        })
    }

    // Automatic destructor is provided for any Luau userdata
    crate::util::push_userdata(state, methods_map, true)?;
    ffi::lua_pushvalue(state, owners);
    protect_lua!(state, 2, 1, |state| {
        ffi::lua_pushcclosured(state, namecall, cstr!("__namecall"), 2);
    })
}

// This method is called by Lua GC when it's time to collect the userdata.
//
// This method is usually used to collect internal userdata.
#[cfg(not(feature = "luau"))]
pub(crate) unsafe extern "C-unwind" fn collect_userdata<T>(state: *mut ffi::lua_State) -> c_int {
    let ud = get_userdata::<T>(state, -1);
    // A GC finalizer must neither unwind through Lua nor raise a Lua error
    catch_unwind(AssertUnwindSafe(|| ptr::drop_in_place(ud))).unwrap_or_else(|_| std::process::abort());
    0
}

// This method is called by Luau GC when it's time to collect the userdata.
#[cfg(feature = "luau")]
pub(crate) unsafe extern "C" fn collect_userdata<T>(
    state: *mut ffi::lua_State,
    ud: *mut std::os::raw::c_void,
) {
    // Almost none Lua operations are allowed when destructor is running,
    // so we need to set a flag to prevent calling any Lua functions
    let extra = (*ffi::lua_callbacks(state)).userdata as *mut crate::state::ExtraData;
    if !extra.is_null() {
        (*extra).running_gc = true;
    }

    // Luau does not support _any_ panics in destructors (they are declared as "C", NOT as
    // "C-unwind"), so any panics will trigger `abort()`.
    ptr::drop_in_place(ud as *mut T);

    if !extra.is_null() {
        (*extra).running_gc = false;
    }
}

// This method can be called by user or Lua GC to destroy the userdata.
// It checks if the userdata is safe to destroy and sets the "destroyed" metatable
// to prevent further GC collection.
pub(super) unsafe extern "C-unwind" fn destroy_userdata_storage<T>(state: *mut ffi::lua_State) -> c_int {
    let destroy = |index| {
        let ud = get_userdata::<UserDataStorage<T>>(state, index);
        let safe_to_destroy = (*ud).is_safe_to_destroy();
        if safe_to_destroy {
            drop(take_userdata::<UserDataStorage<T>>(state, index));
        }
        ffi::lua_pushboolean(state, safe_to_destroy as c_int);
        1
    };
    if ffi::lua_toboolean(state, 2) != 0 {
        crate::state::callback_error_ext(state, ptr::null_mut(), false, |_, nargs| Ok(destroy(-nargs)))
    } else {
        catch_unwind(AssertUnwindSafe(|| destroy(1))).unwrap_or_else(|_| std::process::abort())
    }
}

static USERDATA_METATABLE_INDEX: u8 = 0;
