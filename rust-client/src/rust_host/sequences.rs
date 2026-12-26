//! Luau sequence and small authored value types.
//!
//! These values are intentionally stored as Rust userdata so scripts can't
//! mutate a sequence behind the serializer's back.

use mlua::{
    AnyUserData, Lua, LuaString, MetaMethod, Result, Table, UserData, UserDataFields,
    UserDataMethods, Value, Vector,
};
use serde_json::{json, Value as Json};
use std::fmt;

use super::{
    numeric::Color3,
    values::{self, Codec},
};

const MAX_POINTS: usize = 1024;

// Match the C++ binding's snprintf("%.17g") instead of Rust's shorter
// round-trip Display formatting.
#[allow(dead_code)]
fn g17(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        }
        .into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.into();
    }
    let scientific = format!("{value:.16e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("scientific float");
    let exp: i32 = exponent.parse().expect("float exponent");
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    let digits = digits.trim_end_matches('0');
    let sign = if negative { "-" } else { "" };
    if exp < -4 || exp >= 17 {
        let tail = if digits.len() > 1 {
            format!(".{}", &digits[1..])
        } else {
            String::new()
        };
        return format!("{sign}{}{tail}e{exp:+03}", &digits[..1]);
    }
    let point = 1 + exp;
    if point <= 0 {
        format!("{sign}0.{}{}", "0".repeat((-point) as usize), digits)
    } else if point as usize >= digits.len() {
        format!(
            "{sign}{}{}",
            digits,
            "0".repeat(point as usize - digits.len())
        )
    } else {
        format!(
            "{sign}{}.{}",
            &digits[..point as usize],
            &digits[point as usize..]
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NumberSequenceKeypoint {
    pub time: f64,
    pub value: f64,
    pub envelope: f64,
}
impl fmt::Display for NumberSequenceKeypoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Roblox: "time value envelope " ("%g" of the float values, trailing space).
        let g = |v: f64| super::ctor_args::fmt_g(v as f32 as f64);
        write!(f, "{} {} {} ", g(self.time), g(self.value), g(self.envelope))
    }
}
impl UserData for NumberSequenceKeypoint {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "NumberSequenceKeypoint");
        f.add_field_method_get("Time", |_, v| Ok(v.time));
        f.add_field_method_get("Value", |_, v| Ok(v.value));
        f.add_field_method_get("Envelope", |_, v| Ok(v.envelope));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| Ok(v.to_string()));
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, _: (Value, Value)| -> Result<()> {
                Err(mlua::Error::RuntimeError(
                    "NumberSequence values are immutable".into(),
                ))
            },
        );
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NumberSequence {
    pub keypoints: Vec<NumberSequenceKeypoint>,
}
impl UserData for NumberSequence {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "NumberSequence");
        f.add_field_method_get("Keypoints", |lua, v| {
            let t = lua.create_table_with_capacity(v.keypoints.len(), 0)?;
            for (i, p) in v.keypoints.iter().enumerate() {
                t.raw_set(i + 1, *p)?;
            }
            Ok(t)
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            Ok(v.keypoints.iter().map(|k| k.to_string()).collect::<String>())
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, _: (Value, Value)| -> Result<()> {
                Err(mlua::Error::RuntimeError(
                    "NumberSequence values are immutable".into(),
                ))
            },
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorSequenceKeypoint {
    pub time: f64,
    pub value: Color3,
}
impl fmt::Display for ColorSequenceKeypoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Roblox: "time r g b 0 " ("%g" of the float values, trailing space).
        let g = |v: f64| super::ctor_args::fmt_g(v as f32 as f64);
        write!(f, "{} {} {} {} 0 ", g(self.time), g(self.value.r), g(self.value.g), g(self.value.b))
    }
}
impl UserData for ColorSequenceKeypoint {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "ColorSequenceKeypoint");
        f.add_field_method_get("Time", |_, v| Ok(v.time));
        f.add_field_method_get("Value", |lua, v| lua.create_userdata(v.value));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| Ok(v.to_string()));
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, _: (Value, Value)| -> Result<()> {
                Err(mlua::Error::RuntimeError(
                    "ColorSequence values are immutable".into(),
                ))
            },
        );
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColorSequence {
    pub keypoints: Vec<ColorSequenceKeypoint>,
}
impl UserData for ColorSequence {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "ColorSequence");
        f.add_field_method_get("Keypoints", |lua, v| {
            let t = lua.create_table_with_capacity(v.keypoints.len(), 0)?;
            for (i, p) in v.keypoints.iter().enumerate() {
                t.raw_set(i + 1, *p)?;
            }
            Ok(t)
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            Ok(v.keypoints.iter().map(|k| k.to_string()).collect::<String>())
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, _: (Value, Value)| -> Result<()> {
                Err(mlua::Error::RuntimeError(
                    "ColorSequence values are immutable".into(),
                ))
            },
        );
    }
}

fn err(s: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(s.into())
}
fn finite(n: f64, name: &str) -> Result<f64> {
    if !n.is_finite() {
        Err(err(format!("{name} must be finite")))
    } else {
        Ok(n)
    }
}
fn valid_number_point(p: NumberSequenceKeypoint) -> Result<()> {
    // The value and envelope may be NaN or infinite (real 0.751 client, 24
    // Dec 2026, probe nan7: NumberSequenceKeypoint.new(0, 0/0, math.huge)
    // reads 0 nan inf); the time may not.
    finite(p.time, "time")?;
    if !(0.0..=1.0).contains(&p.time) {
        return Err(err("NumberSequenceKeypoint time must be between 0 and 1"));
    }
    if p.envelope < 0.0 {
        return Err(err("NumberSequenceKeypoint envelope must be nonnegative"));
    }
    Ok(())
}
fn valid_color_point(p: ColorSequenceKeypoint) -> Result<()> {
    finite(p.time, "time")?;
    if !(0.0..=1.0).contains(&p.time) {
        return Err(err(
            "ColorSequenceKeypoint time must be finite and between 0 and 1",
        ));
    }
    if !p.value.r.is_finite() || !p.value.g.is_finite() || !p.value.b.is_finite() {
        return Err(err("Color3 components must be finite"));
    }
    Ok(())
}
fn number_point(value: Value) -> Result<NumberSequenceKeypoint> {
    let Value::UserData(u) = value else {
        return Err(err("NumberSequenceKeypoint expected"));
    };
    let p = *u.borrow::<NumberSequenceKeypoint>()?;
    valid_number_point(p)?;
    Ok(p)
}
fn color_point(value: Value) -> Result<ColorSequenceKeypoint> {
    let Value::UserData(u) = value else {
        return Err(err("ColorSequenceKeypoint expected"));
    };
    let p = *u.borrow::<ColorSequenceKeypoint>()?;
    valid_color_point(p)?;
    Ok(p)
}
/// Keypoint list checks shared by NumberSequence.new and ColorSequence.new, in
/// Roblox's order and wording (checked on a server).
fn check_times(kind: &str, times: &[f64]) -> Result<()> {
    if times.len() < 2 {
        return Err(err(format!("{kind}: requires at least 2 keypoints")));
    }
    if times.windows(2).any(|w| w[1] < w[0]) {
        return Err(err(format!("{kind}: all keypoints must be ordered by time")));
    }
    if times[0] != 0.0 {
        return Err(err(format!("{kind} must start at time=0.0")));
    }
    if times[times.len() - 1] != 1.0 {
        return Err(err(format!("{kind} must end at time=1.0")));
    }
    Ok(())
}
/// The keypoints of a table argument: raw length (metamethods ignored), at
/// most 20 entries, each one a `T`.
fn keypoint_table<T: Copy + 'static>(kind: &str, t: &Table, period: &str) -> Result<Vec<T>> {
    let len = t.raw_len();
    if len > 20 {
        return Err(err(format!("{kind}.new(): table is too long.")));
    }
    (1..=len)
        .map(|i| match t.raw_get::<Value>(i)? {
            Value::UserData(u) if u.borrow::<T>().is_ok() => Ok(*u.borrow::<T>()?),
            _ => Err(err(format!("{kind}.new(): expected '{kind}Keypoint' at index {i}{period}"))),
        })
        .collect()
}

fn color_from_value(v: Value) -> Result<Color3> {
    match v {
        Value::UserData(u) => Ok(*u.borrow::<Color3>()?),
        _ => Err(err("Color3 expected")),
    }
}
fn build_number(points: Vec<NumberSequenceKeypoint>) -> Result<NumberSequence> {
    check_times("NumberSequence", &points.iter().map(|p| p.time).collect::<Vec<_>>())?;
    Ok(NumberSequence { keypoints: points })
}
fn build_color(points: Vec<ColorSequenceKeypoint>) -> Result<ColorSequence> {
    check_times("ColorSequence", &points.iter().map(|p| p.time).collect::<Vec<_>>())?;
    Ok(ColorSequence { keypoints: points })
}
/// NumberSequence.new(value [, last]) or NumberSequence.new(keypoints).
/// Roblox: the first value may be a numeric string, a second argument must be
/// a number (nil means "same as the first"), and both are clamped to +-1e22.
fn number_sequence(lua: &Lua, args: mlua::Variadic<Value>) -> Result<AnyUserData> {
    let first = args.first().cloned().unwrap_or(Value::Nil);
    let keypoints = if let Some(a) = super::ctor_args::to_number(lua, &first) {
        let b = match args.get(1) {
            None | Some(Value::Nil) => a,
            Some(v) => super::ctor_args::plain_number(v)
                .ok_or_else(|| err("NumberSequence.new() arg #2: Number expected."))?,
        };
        let value = |v: f64| v.clamp(-1e22, 1e22) as f32 as f64;
        vec![
            NumberSequenceKeypoint { time: 0., value: value(a), envelope: 0. },
            NumberSequenceKeypoint { time: 1., value: value(b), envelope: 0. },
        ]
    } else if let Value::Table(t) = &first {
        let points = keypoint_table::<NumberSequenceKeypoint>("NumberSequence", t, "")?;
        check_times("NumberSequence", &points.iter().map(|p| p.time).collect::<Vec<_>>())?;
        points
    } else {
        return Err(err("NumberSequence.new(): table of NumberSequenceKeypoints expected."));
    };
    lua.create_userdata(NumberSequence { keypoints })
}
/// ColorSequence.new(color [, last]) or ColorSequence.new(keypoints). A second
/// argument that is not a Color3 is ignored (Roblox checked).
fn color_sequence(lua: &Lua, args: mlua::Variadic<Value>) -> Result<AnyUserData> {
    let first = args.first().cloned().unwrap_or(Value::Nil);
    let as_color = |v: Option<&Value>| match v {
        Some(Value::UserData(u)) => u.borrow::<Color3>().ok().map(|c| *c),
        _ => None,
    };
    let keypoints = if let Some(a) = as_color(Some(&first)) {
        let b = as_color(args.get(1)).unwrap_or(a);
        vec![
            ColorSequenceKeypoint { time: 0., value: a },
            ColorSequenceKeypoint { time: 1., value: b },
        ]
    } else if let Value::Table(t) = &first {
        let points = keypoint_table::<ColorSequenceKeypoint>("ColorSequence", t, ".")?;
        check_times("ColorSequence", &points.iter().map(|p| p.time).collect::<Vec<_>>())?;
        points
    } else {
        return Err(err("ColorSequence.new(): table expected."));
    };
    lua.create_userdata(ColorSequence { keypoints })
}
fn value_number(v: Value) -> Result<f64> {
    match v {
        Value::Number(n) => Ok(n),
        Value::Integer(n) => Ok(n as f64),
        _ => Err(err("number expected")),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TweenInfo {
    pub time: f64,
    pub style: i32,
    pub direction: i32,
    pub repeats: i32,
    pub reverses: bool,
    pub delay: f64,
}
impl UserData for TweenInfo {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "TweenInfo");
        f.add_field_method_get("Time", |_, v| Ok(v.time));
        f.add_field_method_get("EasingStyle", |lua, v| {
            let name = match v.style {
                0 => "Linear",
                1 => "Sine",
                2 => "Back",
                3 => "Quad",
                4 => "Quart",
                5 => "Quint",
                6 => "Bounce",
                7 => "Elastic",
                8 => "Exponential",
                9 => "Circular",
                _ => "Cubic",
            };
            super::enums::enum_item(lua, "EasingStyle", name)
        });
        f.add_field_method_get("EasingDirection", |lua, v| {
            let name = match v.direction {
                0 => "In",
                1 => "Out",
                _ => "InOut",
            };
            super::enums::enum_item(lua, "EasingDirection", name)
        });
        f.add_field_method_get("RepeatCount", |_, v| Ok(v.repeats));
        f.add_field_method_get("Reverses", |_, v| Ok(v.reverses));
        f.add_field_method_get("DelayTime", |_, v| Ok(v.delay));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| Ok(tween_info_text(v)));
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            if let Ok(b) = b.borrow::<super::playback::TweenInfo>() {
                return Ok(a.time == b.time
                    && a.style == b.style
                    && a.direction == b.direction
                    && a.repeats == b.repeats
                    && a.reverses == b.reverses
                    && a.delay == b.delay);
            }
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, _: (Value, Value)| -> Result<()> { Err(err("TweenInfo values are immutable")) },
        );
    }
}
/// An EasingStyle/EasingDirection argument: an item of that enum, or a
/// number whose truncation is one of its values.
fn tween_enum(value: &Value, kind: &str) -> Option<i32> {
    match value {
        Value::UserData(u) if super::enums::enum_item_type(u) == Some(kind) => {
            super::enums::enum_item_value(u).ok()
        }
        Value::Number(_) | Value::Integer(_) => {
            super::ctor_args::plain_number(value).map(super::ctor_args::trunc_i32)
        }
        _ => None,
    }
}
/// TweenInfo.new argument rules (checked on a Roblox server): each argument
/// that is passed, nil included, must have its exact type (no string
/// coercion); numbers are not range-checked (NaN, negative and huge times are
/// kept as floats, RepeatCount is a C int cast); extra arguments are ignored.
pub(crate) fn parse_tween_info(args: &[Value]) -> Result<TweenInfo> {
    use super::ctor_args::{plain_number, trunc_i32};
    let mut info = TweenInfo { time: 1., style: 3, direction: 1, repeats: 0, reverses: false, delay: 0. };
    if let Some(v) = args.first() {
        info.time = plain_number(v).ok_or_else(|| err("TweenInfo.new first argument expects a number for time."))? as f32 as f64;
    }
    if let Some(v) = args.get(1) {
        info.style = match tween_enum(v, "EasingStyle") {
            Some(n @ 0..=10) => n,
            // Enum.EasingStyle.Bezier = 11, Spring = 12.
            Some(11 | 12) => {
                return Err(err("TweenInfo.new does not support Enum.EasingStyle.Spring or Enum.EasingStyle.Bezier"))
            }
            _ => return Err(err("TweenInfo.new second argument expects Enum.EasingStyle input")),
        };
    }
    if let Some(v) = args.get(2) {
        info.direction = match tween_enum(v, "EasingDirection") {
            Some(n @ 0..=2) => n,
            _ => return Err(err("TweenInfo.new third argument expects Enum.EasingDirection input")),
        };
    }
    if let Some(v) = args.get(3) {
        let n = plain_number(v).ok_or_else(|| err("TweenInfo.new fourth arg should be a number for RepeatCount."))?;
        info.repeats = trunc_i32(n);
    }
    if let Some(v) = args.get(4) {
        let Value::Boolean(b) = v else {
            return Err(err("TweenInfo.new fifth arg should be a boolean for Reverses."));
        };
        info.reverses = *b;
    }
    if let Some(v) = args.get(5) {
        info.delay = plain_number(v).ok_or_else(|| err("TweenInfo.new sixth arg should be a number for DelayTime."))? as f32 as f64;
    }
    Ok(info)
}
/// Roblox's TweenInfo tostring ("%g" numbers).
pub(crate) fn tween_info_text(info: &TweenInfo) -> String {
    let style = match info.style {
        0 => "Linear", 1 => "Sine", 2 => "Back", 3 => "Quad", 4 => "Quart", 5 => "Quint",
        6 => "Bounce", 7 => "Elastic", 8 => "Exponential", 9 => "Circular", _ => "Cubic",
    };
    let direction = match info.direction { 0 => "In", 1 => "Out", _ => "InOut" };
    let g = super::ctor_args::fmt_g;
    format!(
        "Time:{} DelayTime:{} RepeatCount:{} Reverses:{} EasingDirection:{direction} EasingStyle:{style}",
        g(info.time), g(info.delay), info.repeats, if info.reverses { "True" } else { "False" }
    )
}
fn enum_num(v: &Value, kind: &str, items: &[(&str, i32)]) -> Result<i32> {
    let Value::UserData(u) = v else {
        return Err(err(format!("Enum.{kind} expected")));
    };
    if !super::enums::enum_item_matches(u, kind)? {
        return Err(err(format!("Enum.{kind} expected")));
    }
    let n = super::enums::enum_item_value(u)?;
    if items.iter().any(|(_, id)| *id == n) {
        Ok(n)
    } else {
        Err(err(format!("Enum.{kind} expected")))
    }
}
fn tween_new(lua: &Lua, args: mlua::Variadic<Value>) -> Result<AnyUserData> {
    lua.create_userdata(parse_tween_info(&args)?)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BrickColor {
    pub number: i32,
}
#[derive(Clone)]
struct BrickEntry {
    number: i32,
    name: &'static str,
    r: u8,
    g: u8,
    b: u8,
}
include!("brickcolor_data.rs");

fn brick_entries() -> &'static [BrickEntry] {
    BRICK_ENTRIES
}
fn brick_entry(n: i32) -> Option<&'static BrickEntry> {
    brick_entries().iter().find(|e| e.number == n)
}
pub(super) fn brick_name(value: &Json) -> Option<&'static str> {
    let number = i32::try_from(value.get("$brickcolor")?.as_i64()?).ok()?;
    Some(brick_entry(number)?.name)
}

fn brick_close(c: Color3) -> i32 {
    let mut best = (f64::INFINITY, 194);
    for e in brick_entries() {
        let d = (c.r - e.r as f64 / 255.).abs()
            + (c.g - e.g as f64 / 255.).abs()
            + (c.b - e.b as f64 / 255.).abs();
        if d < best.0 {
            best = (d, e.number)
        }
    }
    best.1
}

/// Shared palette conversion for BasePart properties and BrickColor userdata.
pub(crate) fn color_json(value: &Json) -> Result<Color3> {
    let channels = value.get("$color3").and_then(Json::as_array)
        .filter(|v| v.len() == 3).ok_or_else(|| err("Color requires a finite Color3"))?;
    let channel = |i: usize| channels[i].as_f64().filter(|v| v.is_finite())
        .ok_or_else(|| err("Color requires a finite Color3"));
    Ok(Color3 { r:channel(0)?,g:channel(1)?,b:channel(2)? })
}
pub(crate) fn closest_brick_json(value: &Json) -> Result<Json> {
    Ok(json!({"$brickcolor":brick_close(color_json(value)?)}))
}
pub(crate) fn brick_color_json(value: &Json) -> Result<Json> {
    let entry = value.get("$brickcolor").and_then(Json::as_i64)
        .and_then(|n| i32::try_from(n).ok()).and_then(brick_entry)
        .ok_or_else(|| err("BrickColor requires a valid BrickColor"))?;
    Ok(json!({"$color3":[entry.r as f64/255.,entry.g as f64/255.,entry.b as f64/255.]}))
}
/// `BrickColor.Color` as JSON: Roblox (checked) scales each channel by the float 1/255,
/// so Bright red's red reads 0.76862752437591553 (a part's Color takes 196/255 instead).
pub(crate) fn brick_color3_json(value: &Json) -> Result<Json> {
    let entry = value.get("$brickcolor").and_then(Json::as_i64)
        .and_then(|n| i32::try_from(n).ok()).and_then(brick_entry)
        .ok_or_else(|| err("BrickColor requires a valid BrickColor"))?;
    let channel = |c| f64::from(f32::from(c) * (1.0f32 / 255.0));
    Ok(json!({"$color3":[channel(entry.r),channel(entry.g),channel(entry.b)]}))
}
fn brick_palette() -> &'static [i32] {
    BRICK_PALETTE
}
impl UserData for BrickColor {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "BrickColor");
        f.add_field_method_get("Number", |_, v| Ok(v.number));
        f.add_field_method_get("Name", |_, v| {
            Ok(brick_entry(v.number)
                .map(|e| e.name)
                .unwrap_or("Medium stone grey"))
        });
        f.add_field_method_get("r", |_, v| Ok(brick_channels(v.number)[0]));
        f.add_field_method_get("g", |_, v| Ok(brick_channels(v.number)[1]));
        f.add_field_method_get("b", |_, v| Ok(brick_channels(v.number)[2]));
        f.add_field_method_get("Color", |lua, v| {
            let [r, g, b] = brick_channels(v.number);
            lua.create_userdata(Color3 { r, g, b })
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            Ok(brick_entry(v.number)
                .map(|e| e.name)
                .unwrap_or("Medium stone grey"))
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>()
                .map(|b| a.number == b.number)
                .unwrap_or(false))
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, _: (Value, Value)| -> Result<()> {
                Err(err("BrickColor values are immutable"))
            },
        );
    }
}
/// Palette channels the way the engine stores them: byte * (1.0f / 255).
fn brick_channels(number: i32) -> [f64; 3] {
    let (r, g, b) = brick_entry(number).map(|e| (e.r, e.g, e.b)).unwrap_or((163, 162, 165));
    [r, g, b].map(|c| (c as f32 * (1.0f32 / 255.0)) as f64)
}
/// BrickColor.new / BrickColor.New (checked on a Roblox server):
/// - no arguments: the colour closest to black (Really black);
/// - two or more: r, g, b read with lua_tonumber (anything else is 0);
/// - one number or numeric string: a palette number, truncated, with
///   Medium stone grey (194) for an unknown number;
/// - one string: an exact colour name, else Medium stone grey;
/// - one Color3: the closest colour; anything else is a type error.
fn brick_new(lua: &Lua, args: &[Value], function: &str) -> Result<AnyUserData> {
    let by_number = |n: f64| {
        let n = super::ctor_args::trunc_i32(n);
        if brick_entry(n).is_some() { n } else { 194 }
    };
    let n = match args {
        [] => brick_close(Color3 { r: 0., g: 0., b: 0. }),
        [one] => match one {
            Value::Number(_) | Value::Integer(_) | Value::String(_) => {
                if let Some(n) = super::ctor_args::to_number(lua, one) {
                    by_number(n)
                } else {
                    let Value::String(s) = one else { unreachable!() };
                    let bytes = s.as_bytes();
                    let name = super::ctor_args::c_str(&bytes);
                    brick_entries()
                        .iter()
                        .find(|e| e.name.as_bytes() == name)
                        .map(|e| e.number)
                        .unwrap_or(194)
                }
            }
            Value::UserData(u) if u.borrow::<Color3>().is_ok() => brick_close(*u.borrow::<Color3>()?),
            _ => return Err(super::ctor_args::arg_error(lua, args, 0, function, "Color3")),
        },
        _ => {
            let c = |i| super::ctor_args::number_or_zero(lua, args, i) as f32 as f64;
            brick_close(Color3 { r: c(0), g: c(1), b: c(2) })
        }
    };
    lua.create_userdata(BrickColor { number: n })
}

fn brick_palette_new(lua: &Lua, index: i32) -> Result<AnyUserData> {
    let n = *brick_palette()
        .get(index as usize)
        .ok_or_else(|| err(format!("palette index out of bounds ({index})")))?;
    lua.create_userdata(BrickColor { number: n })
}
fn install_brickcolor(lua: &Lua) -> Result<()> {
    let t = lua.create_table()?;
    // BrickColor.New and BrickColor.Random are their own functions in Roblox
    // (BrickColor.New ~= BrickColor.new); errors name the function called.
    for name in ["new", "New"] {
        t.set(name, lua.create_function(move |lua, args: mlua::Variadic<Value>| brick_new(lua, &args, name))?)?;
    }
    t.set(
        "palette",
        lua.create_function(|lua, args: mlua::Variadic<Value>| {
            // A reflection int argument: rounded, "Argument 1 missing or nil",
            // "Unable to cast <type> to int".
            let index = super::ctor_args::cast_int(lua, &args, 0)?;
            if !(0..brick_palette().len() as i32).contains(&index) {
                return Err(err(format!("palette index out of bounds ({index})")));
            }
            brick_palette_new(lua, index)
        })?,
    )?;
    t.set(
        "random",
        lua.create_function(|lua, _args: mlua::Variadic<Value>| {
            let mut bytes = [0u8; 4];
            let index = if rove_client_core::entropy::fill(&mut bytes).is_ok() {
                (u32::from_le_bytes(bytes) as usize) & 127
            } else {
                use std::sync::atomic::{AtomicU64, Ordering};
                static SEQUENCE: AtomicU64 = AtomicU64::new(0);
                let seed = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64;
                seed.wrapping_add(SEQUENCE.fetch_add(1, Ordering::Relaxed)) as usize
                    % brick_palette().len()
            };
            brick_palette_new(lua, index as i32)
        })?,
    )?;
    for (name, id) in [
        ("White", 1),
        ("Gray", 194),
        ("DarkGray", 199),
        ("Black", 26),
        ("Red", 21),
        ("Yellow", 24),
        ("Green", 28),
        ("Blue", 23),
    ] {
        t.set(
            name,
            lua.create_function(move |lua, _: mlua::MultiValue| lua.create_userdata(BrickColor { number: id }))?,
        )?;
    }
    let random_fn: mlua::Function = t.get("random")?;
    t.set("Random", lua.create_function(move |_, args: mlua::MultiValue| random_fn.call::<mlua::MultiValue>(args))?)?;
    t.set_readonly(true);
    lua.globals().set("BrickColor", t)?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FloatCurveKey {
    pub time: f64,
    pub value: f64,
    pub interpolation: i32,
    pub left: Option<f64>,
    pub right: Option<f64>,
}
impl UserData for FloatCurveKey {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "FloatCurveKey");
        f.add_field_method_get("Time", |_, v| Ok(v.time));
        f.add_field_method_set("Time", |_, v, n: f64| {
            v.time = n;
            Ok(())
        });
        f.add_field_method_get("Value", |_, v| Ok(v.value));
        f.add_field_method_set("Value", |_, v, n: f64| {
            v.value = n;
            Ok(())
        });
        f.add_field_method_get("Interpolation", |lua, v| {
            super::enums::enum_item(
                lua,
                "KeyInterpolationMode",
                ["Constant", "Linear", "Cubic"][v.interpolation as usize],
            )
        });
        f.add_field_method_set("Interpolation", |_, v, n: AnyUserData| {
            if !super::enums::enum_item_matches(&n, "KeyInterpolationMode")? {
                return Err(err("Enum.KeyInterpolationMode expected"));
            }
            let n = super::enums::enum_item_value(&n)?;
            if !(0..=2).contains(&n) {
                return Err(err("Enum.KeyInterpolationMode expected"));
            }
            v.interpolation = n;
            if n != 2 {
                v.right = None;
            }
            Ok(())
        });
        f.add_field_method_get("LeftTangent", |_, v| Ok(v.left));
        f.add_field_method_set("LeftTangent", |_, v, n: f64| {
            v.left = Some(n);
            Ok(())
        });
        f.add_field_method_get("RightTangent", |_, v| Ok(v.right));
        f.add_field_method_set("RightTangent", |_, v, n: f64| {
            if v.interpolation != 2 {
                return Err(err("RightTangent requires Cubic interpolation"));
            }
            v.right = Some(n);
            Ok(())
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // Roblox's text (checked): "{Linear, 0, 1, nil, nil}".
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            let tangent = |t: Option<f64>| t.map(super::misc_values::format_g).unwrap_or_else(|| "nil".into());
            Ok(format!(
                "{{{}, {}, {}, {}, {}}}",
                ["Constant", "Linear", "Cubic"][v.interpolation.clamp(0, 2) as usize],
                super::misc_values::format_g(v.time),
                super::misc_values::format_g(v.value),
                tangent(v.left),
                tangent(v.right)
            ))
        });
    }
}
fn float_key_new(lua: &Lua, args: mlua::Variadic<Value>) -> Result<AnyUserData> {
    if !(2..=3).contains(&args.len()) {
        return Err(err(
            "FloatCurveKey.new expects time, value, and optional interpolation mode",
        ));
    }
    let interpolation = if args.len() == 3 {
        enum_num(
            &args[2],
            "KeyInterpolationMode",
            &[("Constant", 0), ("Linear", 1), ("Cubic", 2)],
        )?
    } else {
        2
    };
    lua.create_userdata(FloatCurveKey {
        time: value_number(args[0].clone())?,
        value: value_number(args[1].clone())?,
        interpolation,
        left: None,
        right: None,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct RotationCurveKey {
    pub time: f64,
    pub frame: super::cframe::CFrameValue,
    pub interpolation: i32,
    pub left: Option<f64>,
    pub right: Option<f64>,
}
impl UserData for RotationCurveKey {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "RotationCurveKey");
        f.add_field_method_get("Time", |_, v| Ok(v.time));
        f.add_field_method_set("Time", |_, v, n: f64| {
            v.time = n;
            Ok(())
        });
        f.add_field_method_get("Value", |lua, v| super::cframe::new_userdata(lua, v.frame.clone().to_f32()));
        f.add_field_method_set("Value", |_, v, n: AnyUserData| {
            v.frame = super::cframe::userdata_value(&n)?;
            Ok(())
        });
        f.add_field_method_get("Interpolation", |lua, v| {
            let name = ["Constant", "Linear", "Cubic"][v.interpolation.clamp(0, 2) as usize];
            super::enums::enum_item(lua, "KeyInterpolationMode", name)
        });
        f.add_field_method_set("Interpolation", |_, v, n: AnyUserData| {
            if !super::enums::enum_item_matches(&n, "KeyInterpolationMode")? {
                return Err(err("Enum.KeyInterpolationMode expected"));
            }
            let id = super::enums::enum_item_value(&n)?;
            if !(0..=2).contains(&id) {
                return Err(err("Enum.KeyInterpolationMode expected"));
            }
            v.interpolation = id;
            if id != 2 {
                v.right = None
            }
            Ok(())
        });
        f.add_field_method_get("LeftTangent", |_, v| Ok(v.left));
        f.add_field_method_set("LeftTangent", |_, v, n: f64| {
            v.left = Some(n);
            Ok(())
        });
        f.add_field_method_get("RightTangent", |_, v| Ok(v.right));
        f.add_field_method_set("RightTangent", |_, v, n: f64| {
            if v.interpolation != 2 {
                return Err(err("RightTangent requires Cubic interpolation"));
            }
            v.right = Some(n);
            Ok(())
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // mlua builds __newindex from the field setters above. Unknown fields
        // remain rejected by that generated handler.
        // Roblox's text (checked): the rotation only (position reads 0, 0,
        // 0) and tangents as 0 when unset:
        // "{Constant, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0}".
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            let g = super::misc_values::format_g;
            let r = v.frame.clone().to_f32().rotation;
            let rotation = r.iter().map(|c| g(*c)).collect::<Vec<_>>().join(", ");
            Ok(format!(
                "{{{}, {}, 0, 0, 0, {rotation}, {}, {}}}",
                ["Constant", "Linear", "Cubic"][v.interpolation.clamp(0, 2) as usize],
                g(v.time),
                g(v.left.unwrap_or(0.0)),
                g(v.right.unwrap_or(0.0))
            ))
        });
    }
}
fn rotation_key_new(lua: &Lua, args: mlua::Variadic<Value>) -> Result<AnyUserData> {
    if args.len() < 2 || args.len() > 3 {
        return Err(err(
            "RotationCurveKey.new expects time, CFrame, and optional interpolation mode",
        ));
    }
    let time = value_number(args[0].clone())?;
    let Value::UserData(frame) = &args[1] else {
        return Err(err("CFrame expected"));
    };
    let frame = super::cframe::userdata_value(&frame)?;
    let interpolation = if args.len() == 3 {
        enum_num(
            &args[2],
            "KeyInterpolationMode",
            &[("Constant", 0), ("Linear", 1), ("Cubic", 2)],
        )?
    } else {
        2
    };
    lua.create_userdata(RotationCurveKey {
        time,
        frame,
        interpolation,
        left: None,
        right: None,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct PathWaypoint {
    pub position: Vector,
    pub action: i32,
    pub label: Vec<u8>,
}
impl UserData for PathWaypoint {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "PathWaypoint");
        f.add_field_method_get("Position", |_, v| Ok(v.position));
        f.add_field_method_get("Action", |lua, v| {
            let name = ["Walk", "Jump", "Custom"][v.action.clamp(0, 2) as usize];
            super::enums::enum_item(lua, "PathWaypointAction", name)
        });
        f.add_field_method_get("Label", |lua, v| lua.create_string(&v.label));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, _: (Value, Value)| -> Result<()> {
                Err(err("PathWaypoint values are immutable"))
            },
        );
        // Roblox's text (checked): "{1, 2, 3}, Jump, lbl".
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            let g = super::misc_values::format_g;
            let action = ["Walk", "Jump", "Custom"][v.action.clamp(0, 2) as usize];
            Ok(format!(
                "{{{}, {}, {}}}, {action}, {}",
                g(v.position.x() as f64),
                g(v.position.y() as f64),
                g(v.position.z() as f64),
                String::from_utf8_lossy(&v.label)
            ))
        });
    }
}
fn waypoint_new(
    lua: &Lua,
    (position, action, label): (Vector, AnyUserData, Option<LuaString>),
) -> Result<AnyUserData> {
    if !super::enums::enum_item_matches(&action, "PathWaypointAction")? {
        return Err(err("Enum.PathWaypointAction expected"));
    }
    let action = super::enums::enum_item_value(&action)?;
    if !(0..=2).contains(&action) {
        return Err(err("Enum.PathWaypointAction expected"));
    }
    let label = label.map(|s| s.as_bytes().to_vec()).unwrap_or_default();
    lua.create_userdata(PathWaypoint {
        position,
        action,
        label,
    })
}

fn decode_object<'a>(j: &'a Json, key: &str) -> Result<&'a Json> {
    j.as_object()
        .filter(|m| m.len() == 1)
        .and_then(|m| m.get(key))
        .ok_or_else(|| err(format!("invalid {key} value")))
}
fn number_json(v: &Json) -> Result<f64> {
    if let Some(n) = v.as_f64() {
        Ok(n)
    } else {
        match v.get("$number").and_then(Json::as_str) {
            Some("nan") => Ok(f64::NAN),
            Some("inf") => Ok(f64::INFINITY),
            Some("-inf") => Ok(f64::NEG_INFINITY),
            _ => Err(err("expected number")),
        }
    }
}
fn wire_number(value: f64) -> Json {
    if value.is_finite() {
        json!(value)
    } else if value.is_nan() {
        json!({"$number":"nan"})
    } else if value.is_sign_positive() {
        json!({"$number":"inf"})
    } else {
        json!({"$number":"-inf"})
    }
}
fn decode_number_key(lua: &Lua, j: &Json) -> Result<Value> {
    let a = decode_object(j, "$number_keypoint")?
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| err("invalid NumberSequenceKeypoint"))?;
    let p = NumberSequenceKeypoint {
        time: number_json(&a[0])?,
        value: number_json(&a[1])?,
        envelope: number_json(&a[2])?,
    };
    valid_number_point(p)?;
    Ok(Value::UserData(lua.create_userdata(p)?))
}
fn decode_color_key(lua: &Lua, j: &Json) -> Result<Value> {
    let a = decode_object(j, "$color_keypoint")?
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(|| err("invalid ColorSequenceKeypoint"))?;
    let value = values::from_json(lua, &a[1])?;
    let p = ColorSequenceKeypoint {
        time: number_json(&a[0])?,
        value: color_from_value(value)?,
    };
    valid_color_point(p)?;
    Ok(Value::UserData(lua.create_userdata(p)?))
}
fn decode_num_seq(lua: &Lua, j: &Json) -> Result<Value> {
    let a = decode_object(j, "$number_sequence")?
        .as_array()
        .filter(|a| a.len() <= MAX_POINTS)
        .ok_or_else(|| err("invalid NumberSequence"))?;
    let p = a
        .iter()
        .map(|j| number_point(decode_number_key(lua, j)?))
        .collect::<Result<Vec<_>>>()?;
    Ok(Value::UserData(lua.create_userdata(build_number(p)?)?))
}
fn decode_color_seq(lua: &Lua, j: &Json) -> Result<Value> {
    let a = decode_object(j, "$color_sequence")?
        .as_array()
        .filter(|a| a.len() <= MAX_POINTS)
        .ok_or_else(|| err("invalid ColorSequence"))?;
    let p = a
        .iter()
        .map(|j| color_point(decode_color_key(lua, j)?))
        .collect::<Result<Vec<_>>>()?;
    Ok(Value::UserData(lua.create_userdata(build_color(p)?)?))
}
fn encode_codec(u: &AnyUserData) -> Result<Option<Json>> {
    // Non-finite components are `$number` tags (serde would write null).
    let w = wire_number;
    if let Ok(v) = u.borrow::<NumberSequenceKeypoint>() {
        return Ok(Some(
            json!({"$number_keypoint":[w(v.time),w(v.value),w(v.envelope)]}),
        ));
    }
    if let Ok(v) = u.borrow::<NumberSequence>() {
        return Ok(Some(
            json!({"$number_sequence":v.keypoints.iter().map(|p|json!({"$number_keypoint":[w(p.time),w(p.value),w(p.envelope)]})).collect::<Vec<_>>()}),
        ));
    }
    if let Ok(v) = u.borrow::<ColorSequenceKeypoint>() {
        let color = json!({"$color3":[w(v.value.r),w(v.value.g),w(v.value.b)]});
        return Ok(Some(json!({"$color_keypoint":[w(v.time),color]})));
    }
    if let Ok(v) = u.borrow::<ColorSequence>() {
        let points = v
            .keypoints
            .iter()
            .map(
                |p| json!({"$color_keypoint":[w(p.time),{"$color3":[w(p.value.r),w(p.value.g),w(p.value.b)]}]}),
            )
            .collect::<Vec<_>>();
        return Ok(Some(json!({"$color_sequence":points})));
    }
    if let Ok(v) = u.borrow::<TweenInfo>() {
        return Ok(Some(
            json!({"$tween_info":[w(v.time),v.style,v.direction,v.repeats,v.reverses,w(v.delay)]}),
        ));
    }
    // TweenInfo.new's values (TweenService's type); attributes store them.
    if let Ok(v) = u.borrow::<super::playback::TweenInfo>() {
        return Ok(Some(
            json!({"$tween_info":[w(v.time),v.style,v.direction,v.repeats,v.reverses,w(v.delay)]}),
        ));
    }
    if let Ok(v) = u.borrow::<BrickColor>() {
        return Ok(Some(json!({"$brickcolor":v.number})));
    }
    if let Ok(v) = u.borrow::<FloatCurveKey>() {
        return Ok(Some(
            json!({"$float_curve_key":[wire_number(v.time),wire_number(v.value),v.interpolation,v.left.map(wire_number),v.right.map(wire_number)]}),
        ));
    }
    if let Ok(v) = u.borrow::<RotationCurveKey>() {
        if !v.frame.rotation_known {
            return Err(err("RotationCurveKey rotation is unavailable"));
        }
        let position = v.frame.position.map(wire_number);
        let rotation = v.frame.rotation.map(wire_number);
        return Ok(Some(
            json!({"$rotation_curve_key":[wire_number(v.time),{"position":position,"rotation":rotation},v.interpolation,v.left.map(wire_number),v.right.map(wire_number)]}),
        ));
    }
    if let Ok(v) = u.borrow::<PathWaypoint>() {
        let mut hex = String::with_capacity(v.label.len() * 2);
        for b in &v.label {
            hex.push_str(&format!("{b:02x}"))
        }
        let position = [v.position.x(), v.position.y(), v.position.z()];
        let p = position.map(|x| {
            if x.is_finite() {
                json!(x)
            } else if x.is_nan() {
                json!({"$number":"nan"})
            } else if x.is_sign_positive() {
                json!({"$number":"inf"})
            } else {
                json!({"$number":"-inf"})
            }
        });
        return Ok(Some(
            json!({"$path_waypoint":{"position":p,"action":v.action,"label_hex":hex}}),
        ));
    }
    Ok(None)
}

fn decode_tween(lua: &Lua, j: &Json) -> Result<Value> {
    let a = decode_object(j, "$tween_info")?
        .as_array()
        .filter(|a| a.len() == 6)
        .ok_or_else(|| err("invalid TweenInfo"))?;
    let time = number_json(&a[0])?;
    let delay = number_json(&a[5])?;
    let style = a[1]
        .as_i64()
        .ok_or_else(|| err("invalid TweenInfo style"))? as i32;
    let direction = a[2]
        .as_i64()
        .ok_or_else(|| err("invalid TweenInfo direction"))? as i32;
    let repeats = a[3]
        .as_i64()
        .ok_or_else(|| err("invalid TweenInfo repeat count"))?;
    if !time.is_finite()
        || time < 0.
        || !delay.is_finite()
        || delay < 0.
        || !(0..=10).contains(&style)
        || !(0..=2).contains(&direction)
        || repeats < i32::MIN as i64
        || repeats > i32::MAX as i64
        || !a[4].is_boolean()
    {
        return Err(err("invalid TweenInfo component range"));
    }
    // The same type TweenInfo.new makes, so a stored TweenInfo compares
    // equal to the original (Luau only calls __eq for a shared metamethod).
    Ok(Value::UserData(lua.create_userdata(super::playback::TweenInfo {
        time,
        style,
        direction,
        repeats: repeats as i32,
        reverses: a[4].as_bool().unwrap(),
        delay,
    })?))
}
fn decode_brick(lua: &Lua, j: &Json) -> Result<Value> {
    let n = j
        .get("$brickcolor")
        .and_then(Json::as_i64)
        .ok_or_else(|| err("invalid BrickColor"))? as i32;
    let n = if brick_entry(n).is_some() { n } else { 194 };
    Ok(Value::UserData(
        lua.create_userdata(BrickColor { number: n })?,
    ))
}
fn decode_float_key(lua: &Lua, j: &Json) -> Result<Value> {
    let a = decode_object(j, "$float_curve_key")?
        .as_array()
        .filter(|a| a.len() == 5)
        .ok_or_else(|| err("invalid FloatCurveKey"))?;
    let interpolation = a[2]
        .as_i64()
        .filter(|v| (0..=2).contains(v))
        .ok_or_else(|| err("invalid FloatCurveKey interpolation"))? as i32;
    let left = if a[3].is_null() {
        None
    } else {
        Some(number_json(&a[3])?)
    };
    let right = if a[4].is_null() {
        None
    } else {
        if interpolation != 2 {
            return Err(err(
                "FloatCurveKey right tangent requires Cubic interpolation",
            ));
        }
        Some(number_json(&a[4])?)
    };
    Ok(Value::UserData(lua.create_userdata(FloatCurveKey {
        time: number_json(&a[0])?,
        value: number_json(&a[1])?,
        interpolation,
        left,
        right,
    })?))
}
fn decode_rotation(lua: &Lua, j: &Json) -> Result<Value> {
    let a = decode_object(j, "$rotation_curve_key")?
        .as_array()
        .filter(|a| a.len() == 5)
        .ok_or_else(|| err("invalid RotationCurveKey"))?;
    let frame = &a[1];
    let p = frame
        .get("position")
        .and_then(Json::as_array)
        .filter(|v| v.len() == 3)
        .ok_or_else(|| err("invalid RotationCurveKey position"))?;
    let r = frame
        .get("rotation")
        .and_then(Json::as_array)
        .filter(|v| v.len() == 9)
        .ok_or_else(|| err("invalid RotationCurveKey rotation"))?;
    let mut pos = [0.; 3];
    let mut rot = [0.; 9];
    for i in 0..3 {
        pos[i] = number_json(&p[i])?
    }
    for i in 0..9 {
        rot[i] = number_json(&r[i])?
    }
    let interpolation =
        a[2].as_i64()
            .filter(|v| (0..=2).contains(v))
            .ok_or_else(|| err("invalid RotationCurveKey interpolation"))? as i32;
    let left = if a[3].is_null() {
        None
    } else {
        Some(number_json(&a[3])?)
    };
    let right = if a[4].is_null() {
        None
    } else {
        if interpolation != 2 {
            return Err(err(
                "RotationCurveKey right tangent requires Cubic interpolation",
            ));
        }
        Some(number_json(&a[4])?)
    };
    Ok(Value::UserData(lua.create_userdata(RotationCurveKey {
        time: number_json(&a[0])?,
        frame: super::cframe::CFrameValue::new(pos, rot),
        interpolation,
        left,
        right,
    })?))
}
fn decode_waypoint(lua: &Lua, j: &Json) -> Result<Value> {
    let d = decode_object(j, "$path_waypoint")?;
    if d.as_object().is_none_or(|o| o.len() != 3) {
        return Err(err("invalid PathWaypoint value"));
    }
    let a = d
        .get("action")
        .and_then(Json::as_i64)
        .filter(|v| (0..=2).contains(v))
        .ok_or_else(|| err("invalid PathWaypoint action"))? as i32;
    let pos = d
        .get("position")
        .and_then(Json::as_array)
        .filter(|v| v.len() == 3)
        .ok_or_else(|| err("invalid PathWaypoint position"))?;
    let mut p = [0f32; 3];
    for i in 0..3 {
        p[i] = number_json(&pos[i])? as f32
    }
    let hex = d
        .get("label_hex")
        .and_then(Json::as_str)
        .ok_or_else(|| err("invalid PathWaypoint label"))?;
    if hex.len() % 2 != 0 {
        return Err(err("invalid PathWaypoint label encoding"));
    }
    let mut label = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks_exact(2) {
        if !pair
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            return Err(err("invalid PathWaypoint label encoding"));
        }
        let s =
            std::str::from_utf8(pair).map_err(|_| err("invalid PathWaypoint label encoding"))?;
        label.push(
            u8::from_str_radix(s, 16).map_err(|_| err("invalid PathWaypoint label encoding"))?,
        )
    }
    Ok(Value::UserData(lua.create_userdata(PathWaypoint {
        position: Vector::new(p[0], p[1], p[2]),
        action: a,
        label,
    })?))
}

/// Install these globals and register their wire codecs.
pub fn install(lua: &Lua) -> Result<()> {
    let kp = lua.create_table()?;
    kp.set(
        "new",
        lua.create_function(|lua, args: mlua::Variadic<Value>| {
            if !(2..=3).contains(&args.len()) {
                return Err(err(
                    "NumberSequenceKeypoint.new expects time, value, and optional envelope",
                ));
            }
            let envelope = match args.get(2) {
                None | Some(Value::Nil) => 0.,
                Some(v) => value_number(v.clone())?,
            };
            // Roblox stores keypoint components as floats.
            let p = NumberSequenceKeypoint {
                time: value_number(args[0].clone())? as f32 as f64,
                value: value_number(args[1].clone())? as f32 as f64,
                envelope: envelope as f32 as f64,
            };
            valid_number_point(p)?;
            lua.create_userdata(p)
        })?,
    )?;
    kp.set_readonly(true);
    lua.globals().set("NumberSequenceKeypoint", kp)?;
    let seq = lua.create_table()?;
    seq.set("new", lua.create_function(number_sequence)?)?;
    seq.set_readonly(true);
    lua.globals().set("NumberSequence", seq)?;
    let ckp = lua.create_table()?;
    ckp.set(
        "new",
        lua.create_function(|lua, args: mlua::Variadic<Value>| {
            if args.len() != 2 {
                return Err(err(
                    "ColorSequenceKeypoint.new expects time and Color3 value",
                ));
            }
            let p = ColorSequenceKeypoint {
                time: value_number(args[0].clone())? as f32 as f64,
                value: color_from_value(args[1].clone())?,
            };
            valid_color_point(p)?;
            lua.create_userdata(p)
        })?,
    )?;
    ckp.set_readonly(true);
    lua.globals().set("ColorSequenceKeypoint", ckp)?;
    let cseq = lua.create_table()?;
    cseq.set("new", lua.create_function(color_sequence)?)?;
    cseq.set_readonly(true);
    lua.globals().set("ColorSequence", cseq)?;
    let tw = lua.create_table()?;
    tw.set("new", lua.create_function(tween_new)?)?;
    tw.set_readonly(true);
    lua.globals().set("TweenInfo", tw)?;
    install_brickcolor(lua)?;
    let fk = lua.create_table()?;
    fk.set("new", lua.create_function(float_key_new)?)?;
    fk.set_readonly(true);
    lua.globals().set("FloatCurveKey", fk)?;
    let rk = lua.create_table()?;
    rk.set("new", lua.create_function(rotation_key_new)?)?;
    rk.set_readonly(true);
    lua.globals().set("RotationCurveKey", rk)?;
    let pw = lua.create_table()?;
    pw.set("new", lua.create_function(waypoint_new)?)?;
    pw.set_readonly(true);
    lua.globals().set("PathWaypoint", pw)?;
    for (key, name, decode) in [
        (
            "$number_keypoint",
            "NumberSequenceKeypoint",
            decode_number_key as fn(&Lua, &Json) -> Result<Value>,
        ),
        ("$number_sequence", "NumberSequence", decode_num_seq),
        ("$color_keypoint", "ColorSequenceKeypoint", decode_color_key),
        ("$color_sequence", "ColorSequence", decode_color_seq),
        ("$tween_info", "TweenInfo", decode_tween),
        ("$brickcolor", "BrickColor", decode_brick),
        ("$float_curve_key", "FloatCurveKey", decode_float_key),
        ("$rotation_curve_key", "RotationCurveKey", decode_rotation),
        ("$path_waypoint", "PathWaypoint", decode_waypoint),
    ] {
        values::register_codec(
            lua,
            Codec {
                key,
                type_name: name,
                decode,
                encode: encode_codec,
            },
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "sequences_tests.rs"]
mod tests;
