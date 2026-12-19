use std::os::raw::c_int;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::state::{ExtraData, RawLua};
use crate::util::{self, WrappedFailure, get_internal_metatable};

struct StateGuard<'a>(&'a RawLua, *mut ffi::lua_State);

impl<'a> StateGuard<'a> {
    fn new(inner: &'a RawLua, mut state: *mut ffi::lua_State) -> Self {
        state = inner.state.replace(state);
        Self(inner, state)
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        self.0.state.set(self.1);
    }
}

// An optimized version of `callback_error` that does not allocate `WrappedFailure` userdata
// and instead reuses unused values from previous calls (or allocates new).
/// Rove: Luau has no integer type; mlua names its integer values "integer"
/// ("thread expected, got number" on Roblox).
fn rove_got_type(from: &str) -> &str {
    if from == "integer" { "number" } else { from }
}

/// Rove: Luau's name for a value type in argument errors (mlua reports
/// Rust types such as f64).
fn rove_lua_type(name: &str) -> String {
    match name {
        "f32" | "f64" | "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64"
        | "u128" | "usize" | "Number" | "Integer" => "number".into(),
        "String" | "LuaString" | "BString" | "StdString" | "str" | "&str" => "string".into(),
        "Table" => "table".into(),
        "Function" => "function".into(),
        "Thread" => "thread".into(),
        "bool" | "Boolean" => "boolean".into(),
        "AnyUserData" | "UserData" => "userdata".into(),
        "Vector" => "Vector3".into(),
        other => other.to_lowercase(),
    }
}

/// Rove: the message Roblox shows for an error from a native function.
/// `function` is the debug name of the failing function when mlua lacks one.
fn rove_error_message(err: &Error, function: Option<&str>) -> String {
    rove_error_message_n(err, function, i32::MAX)
}

/// `nargs` is how many arguments the call received: like luaL_typeerror, an
/// argument past the end is "missing argument #N to 'f' (T expected)".
fn rove_error_message_n(err: &Error, function: Option<&str>, nargs: i32) -> String {
    match err {
        // A Luau error passed through a host call carries mlua's traceback;
        // Roblox's native functions raise the message alone.
        Error::RuntimeError(msg) => msg.split("\nstack traceback:").next().unwrap_or(msg).to_owned(),
        Error::CallbackError { cause, .. } => rove_error_message_n(cause, function, nargs),
        Error::WithContext { context, cause } => format!("{context}: {}", rove_error_message_n(cause, function, nargs)),
        Error::BadArgument { to, pos, cause, .. } => {
            // Roblox Instance member functions: a bad self is a '.' call, and
            // a nil argument is counted without self.
            if let Some(method) = to.as_deref().and_then(|t| t.strip_prefix("InstanceHandle.")) {
                if *pos == 1 {
                    return format!("Expected ':' not '.' calling member function {method}");
                }
                if let Error::FromLuaConversionError { from: "nil", .. } = cause.as_ref() {
                    return format!("Argument {} missing or nil", pos - 1);
                }
            }
            if let Error::FromLuaConversionError { from: "nil", to: expected, .. } = cause.as_ref() {
                if (*pos as i64) > nargs as i64 {
                    let name = to
                        .as_deref()
                        .map(|name| name.rsplit(['.', ':', ' ']).next().unwrap_or(name).trim_matches('\'').to_owned())
                        .or_else(|| function.map(str::to_owned));
                    let expected = rove_lua_type(expected);
                    return match name {
                        Some(name) => format!("missing argument #{pos} to '{name}' ({expected} expected)"),
                        None => format!("missing argument #{pos} ({expected} expected)"),
                    };
                }
            }
            let detail = match cause.as_ref() {
                Error::FromLuaConversionError { from, to: expected, .. } => {
                    format!("{} expected, got {}", rove_lua_type(expected), rove_got_type(from))
                }
                other => rove_error_message(other, None),
            };
            let name = to
                .as_deref()
                .map(|name| name.rsplit(['.', ':', ' ']).next().unwrap_or(name).trim_matches('\'').to_owned())
                .or_else(|| function.map(str::to_owned));
            match name {
                Some(name) => format!("invalid argument #{pos} to '{name}' ({detail})"),
                None => format!("invalid argument #{pos} ({detail})"),
            }
        }
        Error::FromLuaConversionError { from, to, .. } => {
            format!("{} expected, got {}", rove_lua_type(to), rove_got_type(from))
        }
        other => other.to_string(),
    }
}

/// "invalid argument #2 to 'Dot' (...)" -> "invalid argument #2 (...)", and
/// the same for "missing argument #N to 'f' (...)".
fn strip_argument_function_name(msg: String) -> String {
    for prefix in ["invalid argument #", "missing argument #"] {
        let Some(rest) = msg.strip_prefix(prefix) else { continue };
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let tail = &rest[digits..];
        if digits == 0 || !tail.starts_with(" to '") {
            return msg;
        }
        let Some(close) = tail[5..].find("' (") else { return msg };
        return format!("{prefix}{}{}", &rest[..digits], &tail[5 + close + 1..]);
    }
    msg
}

// Rove (vendor/luau ldo.cpp): nested calls a Rust callback makes don't cost
// the script call-stack depth (Roblox's built-ins are one native frame).
unsafe extern "C-unwind" {
    fn rove_mark_host_frame(state: *mut ffi::lua_State);
}

// Rove: the `Ok(None)` arm below raises a plain Luau error string via
// `ffi::lua_error` (a longjmp that never returns), so mlua's original
// `wrap_error`/CallbackError/traceback tail is intentionally unreachable.
// That leaves `wrap_error` unused and `err`'s `mut` unneeded here.
#[allow(unreachable_code, unused_variables, unused_mut)]
pub(crate) unsafe fn callback_error_ext<F, R>(
    state: *mut ffi::lua_State,
    mut extra: *mut ExtraData,
    wrap_error: bool,
    f: F,
) -> R
where
    F: FnOnce(*mut ExtraData, c_int) -> Result<R>,
{
    if extra.is_null() {
        extra = ExtraData::get(state);
    }
    rove_mark_host_frame(state);

    let nargs = ffi::lua_gettop(state);

    enum PreallocatedFailure {
        New(NonNull<WrappedFailure>),
        Reserved,
    }

    impl PreallocatedFailure {
        #[inline(always)]
        unsafe fn reserve(state: *mut ffi::lua_State, extra: *mut ExtraData) -> Self {
            if (*extra).wrapped_failure_top > 0 {
                (*extra).wrapped_failure_top -= 1;
                return PreallocatedFailure::Reserved;
            }

            Self::reserve_new(state)
        }

        #[cold]
        #[inline(never)]
        unsafe fn reserve_new(state: *mut ffi::lua_State) -> Self {
            // We need to check stack for Luau in case when callback is called from interrupt
            // See https://github.com/luau-lang/luau/issues/446 and mlua #142 and #153
            #[cfg(feature = "luau")]
            ffi::lua_rawcheckstack(state, 2);
            // Place it to the beginning of the stack
            let ud = WrappedFailure::new_userdata(state);
            ffi::lua_insert(state, 1);
            // Lua raises an error on allocation failure instead of returning null
            PreallocatedFailure::New(NonNull::new_unchecked(ud))
        }

        #[cold]
        unsafe fn r#use(&self, state: *mut ffi::lua_State, extra: *mut ExtraData) -> *mut WrappedFailure {
            let ref_thread = (*extra).ref_thread;
            match *self {
                PreallocatedFailure::New(ud) => {
                    ffi::lua_settop(state, 1);
                    ud.as_ptr()
                }
                PreallocatedFailure::Reserved => {
                    let index = (*extra).wrapped_failure_pool.pop().unwrap();
                    ffi::lua_settop(state, 0);
                    #[cfg(feature = "luau")]
                    ffi::lua_rawcheckstack(state, 2);
                    ffi::lua_xpush(ref_thread, state, index);
                    ffi::lua_pushnil(ref_thread);
                    ffi::lua_replace(ref_thread, index);
                    (*extra).ref_free.push(index);
                    ffi::lua_touserdata(state, -1) as *mut WrappedFailure
                }
            }
        }

        #[inline(always)]
        unsafe fn release(self, state: *mut ffi::lua_State, extra: *mut ExtraData) {
            match self {
                PreallocatedFailure::New(_) => Self::release_new(state, extra),
                PreallocatedFailure::Reserved => (*extra).wrapped_failure_top += 1,
            }
        }

        #[cold]
        #[inline(never)]
        unsafe fn release_new(state: *mut ffi::lua_State, extra: *mut ExtraData) {
            let ref_thread = (*extra).ref_thread;
            ffi::lua_rotate(state, 1, -1);
            ffi::lua_xmove(state, ref_thread, 1);
            if let Ok(index) = (*extra).try_ref_stack_pop() {
                (*extra).wrapped_failure_pool.push(index);
                (*extra).wrapped_failure_top += 1;
            }
        }
    }

    // We cannot shadow Rust errors with Lua ones, so we need to reserve pre-allocated memory
    // to store a wrapped failure (error or panic) *before* we proceed.
    let prealloc_failure = PreallocatedFailure::reserve(state, extra);

    // Keep the Error payload out of catch_unwind return value
    let mut callback_error = None;
    match catch_unwind(AssertUnwindSafe(|| {
        let rawlua = (*extra).raw_lua();
        let _guard = StateGuard::new(rawlua, state);
        match f(extra, nargs) {
            Ok(result) => Some(result),
            Err(err) => {
                callback_error = Some(err);
                None
            }
        }
    })) {
        Ok(Some(r)) => {
            // Return unused `WrappedFailure` to the pool
            prealloc_failure.release(state, extra);
            r
        }
        Ok(None) => {
            let mut err = callback_error.take().unwrap();
            // Rove: a plain runtime error from a Rust callback is raised as
            // its message string, the way Luau's own C functions raise
            // errors (no "runtime error: " prefix, no traceback, a string
            // value). Scripts compare and match these messages.
            {
                unsafe extern "C" {
                    fn rove_vm_current_cname(state: *mut ffi::lua_State) -> *const std::os::raw::c_char;
                }
                let cname = rove_vm_current_cname(state);
                let cname = if cname.is_null() {
                    None
                } else {
                    Some(std::ffi::CStr::from_ptr(cname).to_string_lossy().into_owned())
                };
                let mut msg = rove_error_message_n(&err, cname.as_deref(), nargs);
                // obj:Method(...) on a userdata or vector: Roblox's argument
                // errors there carry no function name.
                {
                    unsafe extern "C" {
                        fn rove_vm_called_by_namecall(state: *mut ffi::lua_State) -> std::os::raw::c_int;
                    }
                    if rove_vm_called_by_namecall(state) != 0 {
                        msg = strip_argument_function_name(msg);
                    }
                }
                // Argument errors carry the calling script's position, as
                // luaL_error gives them in Roblox ("Script:12: invalid
                // argument #1 to ..."); reflection errors (members, services)
                // do not.
                if msg.starts_with("invalid argument #")
                    || msg.starts_with("missing argument #")
                    || msg.starts_with("'setfenv' cannot change environment")
                    || msg == "cannot cancel thread"
                    || msg == "collectgarbage must be called with 'count'; use gcinfo() instead"
                {
                    ffi::luaL_where(state, 1);
                    let mut len = 0usize;
                    let mut p = ffi::lua_tolstring(state, -1, &mut len);
                    // A field setter runs under mlua's own `__mlua_newindex` helper;
                    // the position is the script line that assigned, one level up.
                    if !p.is_null()
                        && std::slice::from_raw_parts(p as *const u8, len).starts_with(b"__mlua_")
                    {
                        ffi::lua_pop(state, 1);
                        ffi::luaL_where(state, 2);
                        p = ffi::lua_tolstring(state, -1, &mut len);
                    }
                    if !p.is_null() && len > 0 {
                        let bytes = std::slice::from_raw_parts(p as *const u8, len);
                        msg = format!("{}{}", String::from_utf8_lossy(bytes), msg);
                    }
                    ffi::lua_pop(state, 1);
                }
                prealloc_failure.release(state, extra);
                ffi::lua_settop(state, 0);
                ffi::lua_pushlstring(state, msg.as_ptr() as *const _, msg.len());
                ffi::lua_error(state)
            }
            let wrapped_error = prealloc_failure.r#use(state, extra);
            if wrap_error {
                err = Error::CallbackError {
                    traceback: String::new(),
                    cause: Arc::new(err),
                };
            }

            // Store the error before traceback generation can fail or run GC.
            ptr::write(wrapped_error, WrappedFailure::Error(err));
            get_internal_metatable::<WrappedFailure>(state);
            ffi::lua_setmetatable(state, -2);

            if wrap_error {
                if (*extra).raw_lua().unlikely_memory_error() {
                    if ffi::lua_checkstack(state, ffi::LUA_TRACEBACK_STACK) != 0 {
                        ffi::luaL_traceback(state, state, ptr::null(), 0);
                    }
                } else if let Err(p) = catch_unwind(AssertUnwindSafe(
                    || protect_lua!(state, 0, 1, fn(state) ffi::luaL_traceback(state, state, ptr::null(), 1)),
                )) {
                    // Let Lua restore its frames before resuming a hook panic.
                    *wrapped_error = WrappedFailure::Panic(Some(p));
                }
                if let WrappedFailure::Error(Error::CallbackError { traceback, .. }) = &mut *wrapped_error {
                    // A successful call leaves the traceback above the stored error.
                    *traceback = if ffi::lua_type(state, -1) == ffi::LUA_TSTRING {
                        util::to_string(state, -1)
                    } else {
                        "<traceback unavailable>".to_string()
                    };
                }
            }

            ffi::lua_settop(state, 1);
            ffi::lua_error(state)
        }
        Err(p) => {
            let wrapped_panic = prealloc_failure.r#use(state, extra);
            ptr::write(wrapped_panic, WrappedFailure::Panic(Some(p)));
            get_internal_metatable::<WrappedFailure>(state);
            ffi::lua_setmetatable(state, -2);
            ffi::lua_error(state)
        }
    }
}
