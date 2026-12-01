//! Argument conversions shared by the datatype constructors (Color3,
//! BrickColor, sequences, TweenInfo, Font, ...). Each rule here was checked
//! against a real Roblox server; the constructors pick the rule their Roblox
//! binding uses (plain Luau checks, reflection casts, or lenient coercion).

use mlua::{AnyUserData, Lua, LuaString, Result, Value};

pub(crate) fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

/// `typeof(value)`.
pub(crate) fn type_name(lua: &Lua, value: &Value) -> String {
    super::world::luau_typeof(lua, value)
}

/// luaL_typeerror wording: "missing argument #N" when the slot was not
/// passed at all, "invalid argument #N ... got T" otherwise.
pub(crate) fn arg_error(lua: &Lua, args: &[Value], index: usize, function: &str, expected: &str) -> mlua::Error {
    match args.get(index) {
        None => err(format!("missing argument #{} to '{function}' ({expected} expected)", index + 1)),
        Some(value) => err(format!(
            "invalid argument #{} to '{function}' ({expected} expected, got {})",
            index + 1,
            type_name(lua, value)
        )),
    }
}

/// `lua_tonumber`: a number, or a string Luau can convert (" 5 ", "0x1A").
pub(crate) fn to_number(lua: &Lua, value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => Some(*n),
        Value::Integer(n) => Some(*n as f64),
        Value::String(_) => lua.coerce_number(value.clone()).ok().flatten(),
        _ => None,
    }
}

/// `lua_tonumber` with 0 for anything that is not convertible or missing.
pub(crate) fn number_or_zero(lua: &Lua, args: &[Value], index: usize) -> f64 {
    args.get(index).and_then(|v| to_number(lua, v)).unwrap_or(0.0)
}

/// A value whose Luau type is number (strings are not converted).
pub(crate) fn plain_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => Some(*n),
        Value::Integer(n) => Some(*n as f64),
        _ => None,
    }
}

/// `luaL_checknumber`.
pub(crate) fn check_number(lua: &Lua, args: &[Value], index: usize, function: &str) -> Result<f64> {
    args.get(index)
        .and_then(|v| to_number(lua, v))
        .ok_or_else(|| arg_error(lua, args, index, function, "number"))
}

/// `luaL_checkstring`: strings, and numbers converted with Luau's formatting.
pub(crate) fn check_string(lua: &Lua, args: &[Value], index: usize, function: &str) -> Result<LuaString> {
    match args.get(index) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v @ (Value::Number(_) | Value::Integer(_))) => lua
            .coerce_string(v.clone())?
            .ok_or_else(|| arg_error(lua, args, index, function, "string")),
        _ => Err(arg_error(lua, args, index, function, "string")),
    }
}

/// The engine reads string arguments as C strings: text after a NUL is ignored.
pub(crate) fn c_str(bytes: &[u8]) -> &[u8] {
    bytes.split(|b| *b == 0).next().unwrap_or(bytes)
}

/// x86 `cvttsd2si` (C++ `(int)value`): truncates; NaN and out-of-range give INT_MIN.
pub(crate) fn trunc_i32(value: f64) -> i32 {
    let t = value.trunc();
    if t >= i32::MIN as f64 && t <= i32::MAX as f64 { t as i32 } else { i32::MIN }
}

/// 64-bit `cvttsd2si`: NaN and out-of-range give INT64_MIN.
pub(crate) fn trunc_i64(value: f64) -> i64 {
    let t = value.trunc();
    if t >= -9_223_372_036_854_775_808.0 && t < 9_223_372_036_854_775_808.0 { t as i64 } else { i64::MIN }
}

/// Type names in reflection cast errors ("Unable to cast Array to int").
pub(crate) fn reflected_type_name(lua: &Lua, value: &Value) -> String {
    match value {
        Value::Boolean(_) => "bool".into(),
        Value::Number(_) | Value::Integer(_) => "double".into(),
        Value::String(_) => "string".into(),
        Value::Function(_) => "Function".into(),
        Value::Table(t) => {
            let len = t.raw_len();
            let mut pairs = 0usize;
            for pair in t.clone().pairs::<Value, Value>() {
                if pair.is_err() {
                    break;
                }
                pairs += 1;
            }
            if pairs == 0 || pairs == len { "Array".into() } else { "Dictionary".into() }
        }
        Value::UserData(ud) => super::enums::enum_item_type(ud)
            .map(str::to_owned)
            .unwrap_or_else(|| type_name(lua, value)),
        other => type_name(lua, other),
    }
}

/// Reflection cast of argument `index` to int: numbers (and numeric strings)
/// round half away from zero, booleans are 0/1, nil is "Argument N missing or nil".
pub(crate) fn cast_int(lua: &Lua, args: &[Value], index: usize) -> Result<i32> {
    let value = match args.get(index) {
        None | Some(Value::Nil) => return Err(err(format!("Argument {} missing or nil", index + 1))),
        Some(v) => v,
    };
    let number = match value {
        Value::Boolean(b) => return Ok(*b as i32),
        Value::Number(_) | Value::Integer(_) | Value::String(_) => to_number(lua, value),
        _ => None,
    };
    let Some(number) = number else {
        return Err(err(format!("Unable to cast {} to int", reflected_type_name(lua, value))));
    };
    let rounded = number.round();
    Ok(if rounded >= i32::MIN as f64 && rounded <= i32::MAX as f64 { rounded as i32 } else { i32::MIN })
}

/// An enum argument read the way Font/FontWeight/FontStyle read theirs: only
/// an item of that enum is accepted.
pub(crate) fn enum_value(value: Option<&Value>, enum_name: &str) -> Result<(AnyUserData, i32)> {
    if let Some(Value::UserData(ud)) = value {
        if let Some(kind) = super::enums::enum_item_type(ud) {
            if kind != enum_name {
                return Err(err(format!("Invalid type '{kind}' for enum '{enum_name}'")));
            }
            return Ok((ud.clone(), super::enums::enum_item_value(ud)?));
        }
    }
    Err(err(format!("Invalid value for enum '{enum_name}'")))
}

/// C `printf("%g")`, which Roblox uses for most datatype `tostring`s.
pub(crate) fn fmt_g(value: f64) -> String {
    let mut buf = [0u8; 64];
    // SAFETY: the buffer is writable for its full length and the format
    // string is NUL-terminated; snprintf never writes past `buf.len()`.
    let n = unsafe { libc::snprintf(buf.as_mut_ptr().cast(), buf.len(), b"%g\0".as_ptr().cast(), value) };
    let n = (n.max(0) as usize).min(buf.len() - 1);
    String::from_utf8_lossy(&buf[..n]).into_owned()
}
