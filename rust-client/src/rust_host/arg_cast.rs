//! Argument rules shared by the datatype constructors (Vector3, CFrame, UDim,
//! Rect, Ray, ...). Each rule was checked against a live Roblox server.
//!
//! Roblox binds these constructors in two different ways, and they fail in
//! two different styles:
//! - Luau-style checks (`Vector3.new`, `CFrame.new`, `CFrame.lookAt`, ...):
//!   numbers convert like `tonumber` and anything else is 0, while a Vector3
//!   argument must be a Vector3: "invalid argument #1 to 'new' (Vector3
//!   expected, got nil)", or "missing argument #1 ..." when it was not passed.
//! - Reflection casts (`CFrame.Angles`, `CFrame.fromAxisAngle`, ...): a
//!   missing or nil argument is "Argument 1 missing or nil", any other wrong
//!   value is "Unable to cast <source> to <target>".

use mlua::{AnyUserData, FromLua, Lua, MultiValue, Value};

fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

/// The name Roblox's reflection layer gives a value in
/// "Unable to cast <name> to <type>".
pub(crate) fn cast_source_name(lua: &Lua, value: &Value) -> String {
    match value {
        Value::Nil => "nil".into(),
        Value::Boolean(_) => "bool".into(),
        Value::Integer(_) | Value::Number(_) => "double".into(),
        Value::String(_) => "string".into(),
        Value::Vector(_) => "Vector3".into(),
        // An empty table or one with an array part casts as an Array.
        Value::Table(t) => {
            if t.raw_len() > 0 || t.is_empty() {
                "Array".into()
            } else {
                "Dictionary".into()
            }
        }
        Value::Function(_) => "Function".into(),
        Value::Buffer(_) => "buffer".into(),
        Value::UserData(ud) => {
            if let Some(name) = super::enums::enum_item_type_name(ud) {
                return name.into();
            }
            match super::world::luau_typeof(lua, value).as_str() {
                "CFrame" => "CoordinateFrame".into(),
                "Rect" => "Rect2D".into(),
                "RBXScriptSignal" => "EventInstance".into(),
                "RBXScriptConnection" => "Connection".into(),
                "Enum" | "Enums" | "userdata" => "null".into(),
                other => other.into(),
            }
        }
        _ => "null".into(),
    }
}

fn missing_or_nil(index: usize) -> mlua::Error {
    err(format!("Argument {} missing or nil", index + 1))
}

/// A reflection `float` argument. Booleans are 1 or 0 and strings are read
/// like C's strtod (a numeric prefix is enough: "5x" is 5).
pub(crate) fn reflect_float(lua: &Lua, args: &MultiValue, index: usize) -> mlua::Result<f32> {
    match args.get(index) {
        None | Some(Value::Nil) => Err(missing_or_nil(index)),
        Some(Value::Number(n)) => Ok(*n as f32),
        Some(Value::Integer(n)) => Ok(*n as f32),
        Some(Value::Boolean(b)) => Ok(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(s)) => strtod_prefix(&s.as_bytes())
            .map(|n| n as f32)
            .ok_or_else(|| err("Unable to cast string to float")),
        Some(other) => Err(err(format!(
            "Unable to cast {} to float",
            cast_source_name(lua, other)
        ))),
    }
}

/// A reflection `Vector3` argument.
pub(crate) fn reflect_vector3(lua: &Lua, args: &MultiValue, index: usize) -> mlua::Result<[f32; 3]> {
    match args.get(index) {
        None | Some(Value::Nil) => Err(missing_or_nil(index)),
        Some(Value::Vector(v)) => Ok([v.x(), v.y(), v.z()]),
        Some(other) => Err(err(format!(
            "Unable to cast {} to Vector3",
            cast_source_name(lua, other)
        ))),
    }
}

/// A reflection argument of a userdata datatype (`Vector2`, `Color3`,
/// `UDim2`, ...): "Argument N missing or nil" or "Unable to cast <source>
/// to <type_name>".
pub(crate) fn reflect_userdata<T: Copy + 'static>(
    lua: &Lua,
    args: &MultiValue,
    index: usize,
    type_name: &str,
) -> mlua::Result<T> {
    match args.get(index) {
        None | Some(Value::Nil) => Err(missing_or_nil(index)),
        Some(Value::UserData(ud)) if ud.borrow::<T>().is_ok() => Ok(*ud.borrow::<T>()?),
        Some(other) => Err(err(format!(
            "Unable to cast {} to {type_name}",
            cast_source_name(lua, other)
        ))),
    }
}

/// A required userdata datatype argument, Luau style: "invalid argument #N
/// to 'f' (<type_name> expected, got <typeof>)".
pub(crate) fn check_userdata<T: Copy + 'static>(
    lua: &Lua,
    args: &MultiValue,
    index: usize,
    function: &str,
    type_name: &str,
) -> mlua::Result<T> {
    match args.get(index) {
        Some(Value::UserData(ud)) if ud.borrow::<T>().is_ok() => Ok(*ud.borrow::<T>()?),
        _ => Err(type_error(lua, args, index, function, type_name)),
    }
}

/// A required boolean argument, like `luaL_checkboolean`.
pub(crate) fn check_boolean(
    lua: &Lua,
    args: &MultiValue,
    index: usize,
    function: &str,
) -> mlua::Result<bool> {
    match args.get(index) {
        Some(Value::Boolean(b)) => Ok(*b),
        _ => Err(type_error(lua, args, index, function, "boolean")),
    }
}

/// A required string argument, like `luaL_checkstring`: numbers convert to
/// their string form.
pub(crate) fn check_string(
    lua: &Lua,
    args: &MultiValue,
    index: usize,
    function: &str,
) -> mlua::Result<mlua::LuaString> {
    match args.get(index) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v @ (Value::Number(_) | Value::Integer(_))) => lua
            .coerce_string(v.clone())?
            .ok_or_else(|| type_error(lua, args, index, function, "string")),
        _ => Err(type_error(lua, args, index, function, "string")),
    }
}

/// A number when the value is one (or a numeric string), like
/// `lua_tonumber`; None otherwise.
pub(crate) fn to_number(lua: &Lua, value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(n)) => Some(*n),
        Some(Value::Integer(n)) => Some(*n as f64),
        Some(v @ Value::String(_)) => lua.coerce_number(v.clone()).ok().flatten(),
        _ => None,
    }
}

/// Luau's argument type error, as `luaL_typeerror` words it.
pub(crate) fn type_error(
    lua: &Lua,
    args: &MultiValue,
    index: usize,
    function: &str,
    expected: &str,
) -> mlua::Error {
    match args.get(index) {
        None => err(format!(
            "missing argument #{} to '{function}' ({expected} expected)",
            index + 1
        )),
        Some(value) => err(format!(
            "invalid argument #{} to '{function}' ({expected} expected, got {})",
            index + 1,
            super::world::luau_typeof(lua, value)
        )),
    }
}

/// A required Vector3 argument (Luau-style check).
pub(crate) fn check_vector3(
    lua: &Lua,
    args: &MultiValue,
    index: usize,
    function: &str,
) -> mlua::Result<[f32; 3]> {
    match args.get(index) {
        Some(Value::Vector(v)) => Ok([v.x(), v.y(), v.z()]),
        _ => Err(type_error(lua, args, index, function, "Vector3")),
    }
}

/// An optional Vector3 argument: only an argument that was not passed takes
/// the default; an explicit nil is still a type error.
pub(crate) fn opt_vector3(
    lua: &Lua,
    args: &MultiValue,
    index: usize,
    function: &str,
    default: [f32; 3],
) -> mlua::Result<[f32; 3]> {
    if index >= args.len() {
        return Ok(default);
    }
    check_vector3(lua, args, index, function)
}

/// A required number argument, like `luaL_checknumber` (numeric strings
/// convert).
pub(crate) fn check_number(
    lua: &Lua,
    args: &MultiValue,
    index: usize,
    function: &str,
) -> mlua::Result<f64> {
    match args.get(index) {
        Some(Value::Number(n)) => Ok(*n),
        Some(Value::Integer(n)) => Ok(*n as f64),
        Some(v @ Value::String(_)) => lua
            .coerce_number(v.clone())
            .ok()
            .flatten()
            .ok_or_else(|| type_error(lua, args, index, function, "number")),
        _ => Err(type_error(lua, args, index, function, "number")),
    }
}

/// A number component of `Vector3.new`, `CFrame.new`, `UDim.new` and the
/// like: whatever `tonumber` accepts, and 0 for anything else (nil, tables,
/// booleans, other datatypes, non-numeric strings).
pub(crate) fn number_or_zero(lua: &Lua, value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => *n,
        Some(Value::Integer(n)) => *n as f64,
        Some(v @ Value::String(_)) => lua.coerce_number(v.clone()).ok().flatten().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Component `index` of a constructor's arguments, as `number_or_zero`.
pub(crate) fn component(lua: &Lua, args: &MultiValue, index: usize) -> f64 {
    number_or_zero(lua, args.get(index))
}

/// A double converted to a 32-bit offset the way x86 `cvttsd2si` does:
/// truncated toward zero, and INT_MIN for NaN or anything out of range
/// (`UDim.new(0, 2^31).Offset` is -2147483648 on Roblox).
pub(crate) fn int32_trunc(value: f64) -> i32 {
    if value > -2147483649.0 && value < 2147483648.0 {
        value as i32
    } else {
        i32::MIN
    }
}

/// C `strtod` on a NUL-terminated string: the longest numeric prefix after
/// leading whitespace (decimal, hexadecimal, inf/infinity or nan, any case),
/// or None when no number starts the string.
pub(crate) fn strtod_prefix(bytes: &[u8]) -> Option<f64> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let s = &bytes[..end];
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let mut negative = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        negative = s[i] == b'-';
        i += 1;
    }
    let rest = &s[i..];
    let starts = |word: &[u8]| rest.len() >= word.len() && rest[..word.len()].eq_ignore_ascii_case(word);
    let sign = |v: f64| if negative { -v } else { v };
    if starts(b"inf") {
        return Some(sign(f64::INFINITY));
    }
    if starts(b"nan") {
        return Some(sign(f64::NAN));
    }
    if rest.len() >= 2 && rest[0] == b'0' && (rest[1] | 0x20) == b'x' {
        if let Some(v) = hex_float(&rest[2..]) {
            return Some(sign(v));
        }
        // "0x" with no hex digits after it reads as the "0".
        return Some(sign(0.0));
    }
    let mut j = 0;
    let mut digits = 0;
    while j < rest.len() && rest[j].is_ascii_digit() {
        j += 1;
        digits += 1;
    }
    if j < rest.len() && rest[j] == b'.' {
        j += 1;
        while j < rest.len() && rest[j].is_ascii_digit() {
            j += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    if j < rest.len() && (rest[j] | 0x20) == b'e' {
        let mut k = j + 1;
        if k < rest.len() && (rest[k] == b'+' || rest[k] == b'-') {
            k += 1;
        }
        if k < rest.len() && rest[k].is_ascii_digit() {
            while k < rest.len() && rest[k].is_ascii_digit() {
                k += 1;
            }
            j = k;
        }
    }
    let text = std::str::from_utf8(&rest[..j]).ok()?;
    // Rust's parser rejects a bare trailing "." ("5."), which C accepts.
    let text = text.strip_suffix('.').unwrap_or(text);
    let text = if text.starts_with('.') { format!("0{text}") } else { text.to_owned() };
    text.parse::<f64>().ok().map(sign)
}

/// The digits of a C hexadecimal float after "0x": hex digits, an optional
/// fraction and an optional binary exponent ("p-3").
fn hex_float(s: &[u8]) -> Option<f64> {
    let mut mantissa: u64 = 0;
    let mut exponent: i64 = 0;
    let mut digits = 0;
    let mut i = 0;
    let mut fraction = false;
    while i < s.len() {
        let c = s[i];
        if c == b'.' && !fraction {
            fraction = true;
            i += 1;
            continue;
        }
        let Some(d) = (c as char).to_digit(16) else { break };
        digits += 1;
        if mantissa >> 59 == 0 {
            mantissa = mantissa * 16 + d as u64;
            if fraction {
                exponent -= 4;
            }
        } else if !fraction {
            // Digits beyond 64 bits of precision only scale the value.
            exponent += 4;
        }
        i += 1;
    }
    if digits == 0 {
        return None;
    }
    if i < s.len() && (s[i] | 0x20) == b'p' {
        let mut k = i + 1;
        let mut negative = false;
        if k < s.len() && (s[k] == b'+' || s[k] == b'-') {
            negative = s[k] == b'-';
            k += 1;
        }
        if k < s.len() && s[k].is_ascii_digit() {
            let mut e: i64 = 0;
            while k < s.len() && s[k].is_ascii_digit() {
                e = (e * 10 + (s[k] - b'0') as i64).min(100_000);
                k += 1;
            }
            exponent += if negative { -e } else { e };
        }
    }
    Some(mantissa as f64 * 2f64.powi(exponent.clamp(-100_000, 100_000) as i32))
}

/// A reflection `string` parameter of an Instance method (checked on a
/// server): nil is "Argument N missing or nil" (mlua's conversion error,
/// counted without self), anything else is read like `reflected_string_arg`
/// (numbers as "%.20g", a table as "{}", an Instance as "Instance", ...,
/// with Roblox's "argument #N expects a string" warning for non-strings).
pub(crate) struct RString(Value);

impl FromLua for RString {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        match value {
            Value::Nil => Err(mlua::Error::FromLuaConversionError {
                from: "nil",
                to: "string".into(),
                message: None,
            }),
            value => Ok(Self(value)),
        }
    }
}

impl RString {
    /// Instance names preserve arbitrary Lua bytes, unlike reflected text.
    pub(crate) fn instance_name(&self, lua: &Lua, position: usize) -> mlua::Result<String> {
        if let Value::String(value) = &self.0 {
            return Ok(super::world::name_text_keeping_nul(&value.as_bytes()));
        }
        self.text(lua, position)
    }

    /// The text; `position` is the argument number warnings name (self not counted).
    pub(crate) fn text(&self, lua: &Lua, position: usize) -> mlua::Result<String> {
        super::services::reflected_string_arg(lua, &self.0, position)
    }

    /// `f` of the text, without copying a UTF-8 string argument (the common
    /// case, in hot methods such as `IsA`); anything else reads as `text`.
    pub(crate) fn with_text<R>(
        &self,
        lua: &Lua,
        position: usize,
        f: impl FnOnce(&str) -> R,
    ) -> mlua::Result<R> {
        if let Value::String(value) = &self.0 {
            let bytes = value.as_bytes();
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            if let Ok(text) = std::str::from_utf8(&bytes[..end]) {
                return Ok(f(text));
            }
        }
        Ok(f(&self.text(lua, position)?))
    }
}

/// A reflection `bool` parameter (checked on a server): nil or absent is
/// false, a number is true unless 0, a string is "true" or "false" in any
/// case, anything else is "Unable to cast <type> to bool".
pub(crate) struct RBool(Value);

impl FromLua for RBool {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        Ok(Self(value))
    }
}

impl RBool {
    pub(crate) fn get(&self, lua: &Lua) -> mlua::Result<bool> {
        reflect_bool_value(lua, &self.0)
    }
}

pub(crate) fn reflect_bool_value(lua: &Lua, value: &Value) -> mlua::Result<bool> {
    match value {
        Value::Nil => Ok(false),
        Value::Boolean(b) => Ok(*b),
        Value::Integer(n) => Ok(*n != 0),
        Value::Number(n) => Ok(*n != 0.0),
        Value::String(s) => {
            let bytes = s.as_bytes();
            if bytes.eq_ignore_ascii_case(b"true") {
                Ok(true)
            } else if bytes.eq_ignore_ascii_case(b"false") {
                Ok(false)
            } else {
                Err(err("Unable to cast string to bool"))
            }
        }
        other => Err(err(format!("Unable to cast {} to bool", cast_source_name(lua, other)))),
    }
}

/// A reflection `Object` (Instance) parameter (checked on a server): nil and
/// values the reflection layer reads as null (a thread, newproxy(), Enum, an
/// Enum type) are no Instance; any other non-Instance is "Unable to cast
/// value to Object".
pub(crate) struct RObject(Value);

impl FromLua for RObject {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        Ok(Self(value))
    }
}

impl RObject {
    pub(crate) fn from_value(value: Value) -> Self {
        Self(value)
    }

    pub(crate) fn get(&self, lua: &Lua) -> mlua::Result<Option<AnyUserData>> {
        match &self.0 {
            Value::Nil => Ok(None),
            Value::UserData(ud) if super::world::instance_id(&self.0).is_some() => Ok(Some(ud.clone())),
            other if cast_source_name(lua, other) == "null" => Ok(None),
            _ => Err(err("Unable to cast value to Object")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strtod_matches_c_prefix_rules() {
        // Each case was checked on Roblox through CFrame.Angles("<text>", 0, 0).
        let cases: &[(&str, Option<f64>)] = &[
            ("5", Some(5.0)),
            (" 5 ", Some(5.0)),
            ("5x", Some(5.0)),
            ("0x10", Some(16.0)),
            ("0X1A", Some(26.0)),
            ("0x10.8", Some(16.5)),
            ("0x1p4", Some(16.0)),
            ("0x", Some(0.0)),
            ("0b1", Some(0.0)),
            ("1e", Some(1.0)),
            ("1e1", Some(10.0)),
            ("5e+2", Some(500.0)),
            (".5", Some(0.5)),
            ("5.", Some(5.0)),
            ("+5", Some(5.0)),
            ("\t5", Some(5.0)),
            ("1,5", Some(1.0)),
            ("08", Some(8.0)),
            ("1.5e3x", Some(1500.0)),
            ("x", None),
            ("", None),
            ("  ", None),
            ("- 5", None),
            ("x5", None),
            ("\0", None),
            ("5\0x", Some(5.0)),
        ];
        for (text, want) in cases {
            assert_eq!(strtod_prefix(text.as_bytes()), *want, "{text:?}");
        }
        assert_eq!(strtod_prefix(b"-inf"), Some(f64::NEG_INFINITY));
        assert_eq!(strtod_prefix(b"Infinity"), Some(f64::INFINITY));
        assert!(strtod_prefix(b"nan(1)").unwrap().is_nan());
        assert_eq!(strtod_prefix(b"1e400"), Some(f64::INFINITY));
    }

    #[test]
    fn int32_trunc_saturates_like_cvttsd2si() {
        assert_eq!(int32_trunc(7.9), 7);
        assert_eq!(int32_trunc(-7.9), -7);
        assert_eq!(int32_trunc(2147483647.0), 2147483647);
        assert_eq!(int32_trunc(2147483648.0), i32::MIN);
        assert_eq!(int32_trunc(-2147483649.0), i32::MIN);
        assert_eq!(int32_trunc(f64::NAN), i32::MIN);
        assert_eq!(int32_trunc(f64::INFINITY), i32::MIN);
    }
}
