//! Color3 constructors (new, fromRGB, fromHSV, fromHex, toHSV) with Roblox's
//! argument handling, checked against a Roblox server: numeric arguments use
//! `lua_tonumber` and fall back to 0 (strings like " 5 " convert, tables and
//! booleans read as 0), components are stored as float, and non-finite values
//! are kept rather than rejected.

use super::ctor_args::{arg_error, c_str, err, number_or_zero};
use super::numeric::Color3;
use crate::engine_color3::Color3Value;
use mlua::{Lua, MultiValue, Result, Value};

fn color(lua: &Lua, value: Color3Value) -> Result<mlua::AnyUserData> {
    lua.create_userdata(Color3 { r: value.r, g: value.g, b: value.b }.to_f32())
}

fn hex_digit(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

/// "#rgb", "rgb", "#rrggbb" or "rrggbb" (one optional '#', nothing else).
fn parse_hex(text: &[u8]) -> Option<[u8; 3]> {
    let digits = text.strip_prefix(b"#").unwrap_or(text);
    let d = digits.iter().map(|b| hex_digit(*b)).collect::<Option<Vec<_>>>()?;
    match d.len() {
        3 => Some([d[0] * 17, d[1] * 17, d[2] * 17]),
        6 => Some([d[0] * 16 + d[1], d[2] * 16 + d[3], d[4] * 16 + d[5]]),
        _ => None,
    }
}

/// Native front ends (see `fast_paths`) for `Color3.new` and
/// `Color3.fromRGB` given numbers (or nothing): the same conversions as the
/// functions below, which take every other call.
mod fast {
    use super::super::fast_paths::{self, push_new, METATABLE};
    use super::Color3;
    use mlua::ffi::lua_State;
    use std::os::raw::c_int;

    #[inline]
    unsafe fn three(state: *mut lua_State) -> Option<[f64; 3]> {
        Some([
            fast_paths::number_or_absent(state, 1)?,
            fast_paths::number_or_absent(state, 2)?,
            fast_paths::number_or_absent(state, 3)?,
        ])
    }

    pub(super) unsafe extern "C-unwind" fn new(state: *mut lua_State) -> c_int {
        if fast_paths::metatable_known(state) {
            if let Some([r, g, b]) = three(state) {
                if push_new(state, METATABLE, Color3 { r, g, b }.to_f32()) {
                    return 1;
                }
            }
        }
        fast_paths::fallback_learning(state)
    }

    pub(super) unsafe extern "C-unwind" fn from_rgb(state: *mut lua_State) -> c_int {
        if fast_paths::metatable_known(state) {
            if let Some(rgb) = three(state) {
                // float(v) / 255.0f, as the engine computes it.
                let [r, g, b] = rgb.map(|v| (v as f32 / 255.0) as f64);
                if push_new(state, METATABLE, Color3 { r, g, b }.to_f32()) {
                    return 1;
                }
            }
        }
        fast_paths::fallback_learning(state)
    }
}

/// Replaces the Color3 constructors on the global Color3 table.
pub(crate) fn install(lua: &Lua) -> Result<()> {
    let Value::Table(col) = lua.globals().get::<Value>("Color3")? else {
        return Ok(());
    };
    col.set_readonly(false);
    col.set(
        "new",
        lua.create_function(|lua, args: MultiValue| {
            let a = args.into_vec();
            let c = |i| number_or_zero(lua, &a, i);
            color(lua, Color3Value { r: c(0), g: c(1), b: c(2) })
        })?,
    )?;
    col.set(
        "fromRGB",
        lua.create_function(|lua, args: MultiValue| {
            let a = args.into_vec();
            // float(v) / 255.0f, as the engine computes it.
            let c = |i| (number_or_zero(lua, &a, i) as f32 / 255.0) as f64;
            color(lua, Color3Value { r: c(0), g: c(1), b: c(2) })
        })?,
    )?;
    col.set(
        "fromHSV",
        lua.create_function(|lua, args: MultiValue| {
            let a = args.into_vec();
            if a.len() < 3 {
                return Err(err("Color3.fromHSV requires three arguments"));
            }
            let c = |i| number_or_zero(lua, &a, i);
            let value = crate::engine_color3::from_hsv(c(0), c(1), c(2)).unwrap_or_default();
            color(lua, value)
        })?,
    )?;
    col.set(
        "fromHex",
        lua.create_function(|lua, args: MultiValue| {
            let Some(first) = args.front() else {
                return Err(err("Color3.fromHex requires one argument"));
            };
            let bad = || err("Unable to convert characters to hex value");
            let text = match first {
                Value::String(_) | Value::Number(_) | Value::Integer(_) => {
                    lua.coerce_string(first.clone())?.ok_or_else(bad)?
                }
                _ => return Err(bad()),
            };
            let [r, g, b] = parse_hex(c_str(&text.as_bytes())).ok_or_else(bad)?;
            let c = |v: u8| (v as f32 / 255.0) as f64;
            color(lua, Color3Value { r: c(r), g: c(g), b: c(b) })
        })?,
    )?;
    col.set(
        "toHSV",
        lua.create_function(|lua, args: MultiValue| {
            let a = args.into_vec();
            if a.is_empty() {
                return Err(err("Color3.toHSV requires a Color3 argument"));
            }
            let c = match &a[0] {
                Value::UserData(ud) => ud.borrow::<Color3>().ok().map(|c| *c),
                _ => None,
            }
            .ok_or_else(|| arg_error(lua, &a, 0, "toHSV", "Color3"))?;
            let hsv = crate::engine_color3::to_hsv(Color3Value { r: c.r, g: c.g, b: c.b }).unwrap_or_default();
            Ok((hsv.h, hsv.s, hsv.v))
        })?,
    )?;
    for (name, front) in [
        ("new", fast::new as mlua::ffi::lua_CFunction),
        ("fromRGB", fast::from_rgb as mlua::ffi::lua_CFunction),
    ] {
        let original: mlua::Function = col.raw_get(name)?;
        col.set(name, super::fast_paths::wrap(lua, original, None, front)?)?;
    }
    col.set_readonly(true);
    Ok(())
}
