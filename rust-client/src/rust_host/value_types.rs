//! Immutable Luau value types which are not part of the native vector family.
//!
//! These are plain Rust userdata. Decoding a received tag constructs the value
//! directly and never calls a global Lua constructor (which scripts can replace).

use mlua::{
    AnyUserData, Error, Lua, MetaMethod, MultiValue, Result, UserData, UserDataFields,
    UserDataMethods, Value, Variadic, Vector,
};
use serde_json::{json, Value as Json};

use super::arg_cast::component;
use super::values::{self, Codec};

const MAX_COMPONENT: f64 = 1.0e9;

#[cfg(test)]
#[path = "value_types_tests.rs"]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq)]
struct UDim {
    scale: f32,
    offset: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct UDim2 {
    x: UDim,
    y: UDim,
}

/// A Path2D control point: a position and two tangents, all UDim2.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Path2DControlPoint {
    position: UDim2,
    left: UDim2,
    right: UDim2,
}

impl UserData for Path2DControlPoint {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "Path2DControlPoint");
        fields.add_field_method_get("Position", |lua, s| lua.create_userdata(s.position));
        fields.add_field_method_get("LeftTangent", |lua, s| lua.create_userdata(s.left));
        fields.add_field_method_get("RightTangent", |lua, s| lua.create_userdata(s.right));
    }
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method("__eq", |_, a, b: Value| {
            Ok(matches!(
                b,
                Value::UserData(ud) if ud.borrow::<Path2DControlPoint>().map(|b| a == &*b).unwrap_or(false)
            ))
        });
        methods.add_meta_method("__tostring", |_, a, ()| {
            let u = |v: &UDim2| format!("{{{}, {}}}, {{{}, {}}}", v.x.scale, v.x.offset, v.y.scale, v.y.offset);
            Ok(format!(
                "Path2DControlPoint {{ Position = {}, LeftTangent = {}, RightTangent = {} }}",
                u(&a.position),
                u(&a.left),
                u(&a.right)
            ))
        });
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (key, _): (Value, Value)| -> Result<()> {
                Err(err(format!("Path2DControlPoint values are immutable ({key:?})")))
            },
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct NumberRange {
    min: f32,
    max: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
}

fn err(message: impl Into<String>) -> Error {
    Error::RuntimeError(message.into())
}
/// A required number argument, like Luau's luaL_checknumber: a numeric
/// string converts, nil does not.
fn number(value: &Value) -> Result<f64> {
    match value {
        Value::Integer(n) => Ok(*n as f64),
        Value::Number(n) => Ok(*n),
        Value::String(s) => s
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .ok_or_else(|| err("expected a number")),
        _ => Err(err("expected a number")),
    }
}
/// Roblox stores a UDim's scale as a 32-bit float.
fn checked_udim(scale: impl Into<f64>, offset: f64) -> Result<UDim> {
    let scale: f64 = scale.into();
    if !scale.is_finite()
        || scale.abs() > MAX_COMPONENT
        || !offset.is_finite()
        || offset.abs() > i32::MAX as f64
    {
        return Err(err("UDim components are out of range"));
    }
    Ok(UDim {
        scale: scale as f32,
        offset: offset.trunc() as i32,
    })
}
/// A UDim from constructor components: a float scale and a 32-bit offset
/// truncated the way Roblox does (NaN or out of range is -2147483648).
fn udim_from(scale: f64, offset: f64) -> UDim {
    UDim {
        scale: scale as f32,
        offset: super::arg_cast::int32_trunc(offset),
    }
}
fn checked_float(value: f64, label: &str) -> Result<f32> {
    if !value.is_finite() || value.abs() > f32::MAX as f64 {
        return Err(err(format!("{label} must be a finite float")));
    }
    let out = value as f32;
    if !out.is_finite() {
        return Err(err(format!("{label} must be a finite float")));
    }
    Ok(out)
}
// Decoders are separate from the public constructors and intentionally bypass
// globals, protecting network snapshots from script monkey-patching.
fn decode_udim_value(value: &Json) -> Result<UDim> {
    let a = value
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(|| err("invalid $udim payload"))?;
    checked_udim(
        a[0].as_f64().ok_or_else(|| err("invalid UDim scale"))?,
        a[1].as_f64().ok_or_else(|| err("invalid UDim offset"))?,
    )
}
fn tagged_payload<'a>(value: &'a Json, key: &str) -> Result<&'a Json> {
    value
        .as_object()
        .filter(|o| o.len() == 1)
        .and_then(|o| o.get(key))
        .ok_or_else(|| err(format!("invalid {key} value")))
}

fn udim_add(a: UDim, b: UDim, subtract: bool) -> UDim {
    if subtract {
        UDim { scale: a.scale - b.scale, offset: a.offset.wrapping_sub(b.offset) }
    } else {
        UDim { scale: a.scale + b.scale, offset: a.offset.wrapping_add(b.offset) }
    }
}
fn udim_neg(a: UDim) -> UDim {
    UDim { scale: 0.0 - a.scale, offset: a.offset.wrapping_neg() }
}
fn udim_operand(lua: &Lua, args: &MultiValue, index: usize) -> Result<UDim> {
    let value = args.get(index).cloned().unwrap_or(Value::Nil);
    borrow_udim(&value, &format!("invalid argument #{} (UDim expected, got {})", index + 1, super::world::luau_typeof(lua, &value)))
}
fn udim2_operand(lua: &Lua, args: &MultiValue, index: usize) -> Result<UDim2> {
    let value = args.get(index).cloned().unwrap_or(Value::Nil);
    borrow_udim2(&value, &format!("invalid argument #{} (UDim2 expected, got {})", index + 1, super::world::luau_typeof(lua, &value)))
}
fn borrow_udim(value: &Value, message: &str) -> Result<UDim> {
    let Value::UserData(ud) = value else {
        return Err(err(message));
    };
    ud.borrow::<UDim>().map(|v| *v).map_err(|_| err(message))
}
fn borrow_udim2(value: &Value, message: &str) -> Result<UDim2> {
    let Value::UserData(ud) = value else {
        return Err(err(message));
    };
    ud.borrow::<UDim2>().map(|v| *v).map_err(|_| err(message))
}
#[derive(Clone, Copy, Debug, PartialEq)]
struct FallbackRegion3 {
    min: [f32; 3],
    max: [f32; 3],
}

impl UserData for FallbackRegion3 {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "Region3");
        fields.add_field_method_get("Size", |_, v| {
            Ok(Vector::new(
                v.max[0] - v.min[0],
                v.max[1] - v.min[1],
                v.max[2] - v.min[2],
            ))
        });
        fields.add_field_method_get("CFrame", |lua, v| {
            lua.create_userdata(super::cframe::CFrameValue::new(
                [
                    (v.min[0] as f64 + v.max[0] as f64) * 0.5,
                    (v.min[1] as f64 + v.max[1] as f64) * 0.5,
                    (v.min[2] as f64 + v.max[2] as f64) * 0.5,
                ],
                [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            ).to_f32())
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (k, _): (Value, Value)| -> Result<()> {
                Err(err(format!("Region3 values are immutable ({k:?})")))
            },
        );
        methods.add_meta_method(MetaMethod::Eq, |_, a, b: Value| {
            Ok(matches!(
                b,
                Value::UserData(ud) if ud.borrow::<Self>().map(|b| a == &*b).unwrap_or(false)
            ))
        });
        methods.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            Ok(format!(
                "{{{:.6}, {:.6}, {:.6}}}, {{{:.6}, {:.6}, {:.6}}}",
                v.min[0], v.min[1], v.min[2], v.max[0], v.max[1], v.max[2]
            ))
        });
        methods.add_method("ExpandToGrid", |lua, v, args: Variadic<Value>| {
            if args.len() != 1 {
                return Err(err("Region3:ExpandToGrid expects one resolution number"));
            }
            let r = checked_float(number(&args[0])?, "resolution")?;
            if r <= 0.0 {
                return Err(err("positive resolution expected"));
            }
            let mut lo = [0.0f32; 3];
            let mut hi = [0.0f32; 3];
            for i in 0..3 {
                if v.min[i] > v.max[i] {
                    return Err(err(
                        "ExpandToGrid requires nonnegative Region3 size components",
                    ));
                }
                lo[i] = checked_float(
                    (v.min[i] as f64 / r as f64).floor() * r as f64,
                    "expanded minimum",
                )?;
                hi[i] = checked_float(
                    (v.max[i] as f64 / r as f64).ceil() * r as f64,
                    "expanded maximum",
                )?;
            }
            lua.create_userdata(Self { min: lo, max: hi })
        });
    }
}

impl UserData for UDim {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "UDim");
        fields.add_field_method_get("Scale", |_, s| Ok(s.scale));
        fields.add_field_method_get("Offset", |_, s| Ok(s.offset));
    }
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // Roblox: float scale, wrapping 32-bit offset; "invalid argument #1
        // (UDim expected, got number)" names the wrong operand.
        methods.add_meta_function("__add", |lua, args: MultiValue| {
            let (a, b) = (udim_operand(lua, &args, 0)?, udim_operand(lua, &args, 1)?);
            Ok(udim_add(a, b, false))
        });
        methods.add_meta_function("__sub", |lua, args: MultiValue| {
            let (a, b) = (udim_operand(lua, &args, 0)?, udim_operand(lua, &args, 1)?);
            Ok(udim_add(a, b, true))
        });
        methods.add_meta_method(MetaMethod::Unm, |_, a, ()| Ok(udim_neg(*a)));
        methods.add_meta_method("__eq", |_, a, b: Value| {
            Ok(matches!(
                b,
                Value::UserData(ud) if ud.borrow::<UDim>().map(|b| a == &*b).unwrap_or(false)
            ))
        });
        methods.add_meta_method("__tostring", |_, a, ()| {
            Ok(format!("{}, {}", super::cframe::roblox_float_text_caps(a.scale as f64), a.offset))
        });
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (key, _): (Value, Value)| -> Result<()> {
                Err(err(format!("UDim values are immutable ({key:?})")))
            },
        );
    }
}

impl UserData for UDim2 {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "UDim2");
        fields.add_field_method_get("X", |lua, s| lua.create_userdata(s.x));
        fields.add_field_method_get("Width", |lua, s| lua.create_userdata(s.x));
        fields.add_field_method_get("Y", |lua, s| lua.create_userdata(s.y));
        fields.add_field_method_get("Height", |lua, s| lua.create_userdata(s.y));
    }
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_function("__add", |lua, args: MultiValue| {
            let (a, b) = (udim2_operand(lua, &args, 0)?, udim2_operand(lua, &args, 1)?);
            Ok(UDim2 { x: udim_add(a.x, b.x, false), y: udim_add(a.y, b.y, false) })
        });
        methods.add_meta_function("__sub", |lua, args: MultiValue| {
            let (a, b) = (udim2_operand(lua, &args, 0)?, udim2_operand(lua, &args, 1)?);
            Ok(UDim2 { x: udim_add(a.x, b.x, true), y: udim_add(a.y, b.y, true) })
        });
        methods.add_meta_method(MetaMethod::Unm, |_, a, ()| {
            Ok(UDim2 { x: udim_neg(a.x), y: udim_neg(a.y) })
        });
        methods.add_meta_method("__eq", |_, a, b: Value| {
            Ok(matches!(
                b,
                Value::UserData(ud) if ud.borrow::<UDim2>().map(|b| a == &*b).unwrap_or(false)
            ))
        });
        methods.add_meta_method("__tostring", |_, a, ()| {
            Ok(format!(
                "{{{}, {}}}, {{{}, {}}}",
                super::cframe::roblox_float_text_caps(a.x.scale as f64), a.x.offset, super::cframe::roblox_float_text_caps(a.y.scale as f64), a.y.offset
            ))
        });
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (key, _): (Value, Value)| -> Result<()> {
                Err(err(format!("UDim2 values are immutable ({key:?})")))
            },
        );
        // Reflection-bound: "Argument 2 missing or nil", "Unable to cast
        // double to UDim2", and a float alpha that takes booleans and strtod
        // strings. Any alpha works: the offset is lerped in float, rounded
        // half away from zero, and NaN or out of range is -2147483648.
        for name in ["Lerp", "lerp"] {
            methods.add_function(name, |lua, args: MultiValue| {
                use super::arg_cast::{reflect_float, reflect_userdata};
                let a = reflect_userdata::<UDim2>(lua, &args, 0, "UDim2")?;
                let goal = reflect_userdata::<UDim2>(lua, &args, 1, "UDim2")?;
                let t = reflect_float(lua, &args, 2)?;
                let lerp = |p: UDim, q: UDim| {
                    let scale = p.scale + (q.scale - p.scale) * t;
                    let offset = (p.offset as f32) + ((q.offset as f32) - (p.offset as f32)) * t;
                    UDim { scale, offset: super::arg_cast::int32_trunc(offset.round() as f64) }
                };
                lua.create_userdata(UDim2 { x: lerp(a.x, goal.x), y: lerp(a.y, goal.y) })
            });
        }
    }
}

impl UserData for NumberRange {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "NumberRange");
        fields.add_field_method_get("Min", |_, s| Ok(s.min));
        fields.add_field_method_get("Max", |_, s| Ok(s.max));
    }
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method("__eq", |_, a, b: mlua::AnyUserData| {
            Ok(b.borrow::<NumberRange>().map(|b| a == &*b).unwrap_or(false))
        });
        // Roblox formats with "%g": NumberRange.new(1/3) is "0.333333 0.333333 ".
        methods.add_meta_method("__tostring", |_, a, ()| {
            let g = super::ctor_args::fmt_g;
            Ok(format!("{} {} ", g(a.min as f64), g(a.max as f64)))
        });
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (key, _): (Value, Value)| -> Result<()> {
                Err(err(format!("NumberRange values are immutable ({key:?})")))
            },
        );
    }
}

impl UserData for Rect {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "Rect");
        fields.add_field_function_get("Min", |lua, ud| {
            let r = ud.borrow::<Rect>()?;
            super::numeric::push_vector2(lua, r.min_x as f64, r.min_y as f64)
        });
        fields.add_field_function_get("Max", |lua, ud| {
            let r = ud.borrow::<Rect>()?;
            super::numeric::push_vector2(lua, r.max_x as f64, r.max_y as f64)
        });
        fields.add_field_method_get("Width", |_, s| Ok(s.max_x - s.min_x));
        fields.add_field_method_get("Height", |_, s| Ok(s.max_y - s.min_y));
    }
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method("__eq", |_, a, b: mlua::AnyUserData| {
            Ok(b.borrow::<Rect>().map(|b| a == &*b).unwrap_or(false))
        });
        methods.add_meta_method("__tostring", |_, a, ()| {
            let g = |v: f32| super::cframe::roblox_float_text_caps(v as f64);
            Ok(format!("{}, {}, {}, {}", g(a.min_x), g(a.min_y), g(a.max_x), g(a.max_y)))
        });
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (key, _): (Value, Value)| -> Result<()> {
                Err(err(format!("Rect values are immutable ({key:?})")))
            },
        );
    }
}

fn decode_udim(lua: &Lua, value: &Json) -> Result<Value> {
    Ok(Value::UserData(lua.create_userdata(decode_udim_value(
        tagged_payload(value, "$udim")?,
    )?)?))
}
fn encode_udim(ud: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = ud.borrow::<UDim>() else {
        return Ok(None);
    };
    Ok(Some(json!({"$udim":[v.scale,v.offset]})))
}
fn decode_udim2(lua: &Lua, value: &Json) -> Result<Value> {
    let a = tagged_payload(value, "$udim2")?
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(|| err("invalid $udim2 payload"))?;
    let child = |x: &Json| -> Result<UDim> {
        let tagged = x.get("$udim").ok_or_else(|| err("invalid nested UDim"))?;
        decode_udim_value(tagged)
    };
    Ok(Value::UserData(lua.create_userdata(UDim2 {
        x: child(&a[0])?,
        y: child(&a[1])?,
    })?))
}
fn encode_udim2(ud: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = ud.borrow::<UDim2>() else {
        return Ok(None);
    };
    Ok(Some(
        json!({"$udim2":[{"$udim":[v.x.scale,v.x.offset]},{"$udim":[v.y.scale,v.y.offset]}]}),
    ))
}
fn decode_range(lua: &Lua, value: &Json) -> Result<Value> {
    let a = tagged_payload(value, "$number_range")?
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(|| err("invalid $number_range payload"))?;
    let min = checked_float(
        a[0].as_f64()
            .ok_or_else(|| err("invalid NumberRange minimum"))?,
        "NumberRange minimum",
    )?;
    let max = checked_float(
        a[1].as_f64()
            .ok_or_else(|| err("invalid NumberRange maximum"))?,
        "NumberRange maximum",
    )?;
    if min > max {
        return Err(err("NumberRange minimum must not exceed maximum"));
    }
    Ok(Value::UserData(
        lua.create_userdata(NumberRange { min, max })?,
    ))
}
fn encode_range(ud: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = ud.borrow::<NumberRange>() else {
        return Ok(None);
    };
    Ok(Some(json!({"$number_range":[v.min,v.max]})))
}
fn decode_rect(lua: &Lua, value: &Json) -> Result<Value> {
    let a = tagged_payload(value, "$rect")?
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(|| err("invalid $rect payload"))?;
    let xy = |j: &Json| -> Result<(f32, f32)> {
        let a = j
            .get("$vector2")
            .and_then(Json::as_array)
            .filter(|a| a.len() == 2)
            .ok_or_else(|| err("invalid Rect vector"))?;
        Ok((
            checked_float(
                a[0].as_f64().ok_or_else(|| err("invalid Rect x"))?,
                "Rect x",
            )?,
            checked_float(
                a[1].as_f64().ok_or_else(|| err("invalid Rect y"))?,
                "Rect y",
            )?,
        ))
    };
    let (ax, ay) = xy(&a[0])?;
    let (bx, by) = xy(&a[1])?;
    Ok(Value::UserData(lua.create_userdata(Rect {
        min_x: ax.min(bx),
        min_y: ay.min(by),
        max_x: ax.max(bx),
        max_y: ay.max(by),
    })?))
}
fn encode_rect(ud: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = ud.borrow::<Rect>() else {
        return Ok(None);
    };
    Ok(Some(
        json!({"$rect":[{"$vector2":[v.min_x,v.min_y]},{"$vector2":[v.max_x,v.max_y]}]}),
    ))
}

fn decode_fallback_region3(lua: &Lua, value: &Json) -> Result<Value> {
    let a = tagged_payload(value, "$region3")?
        .as_array()
        .filter(|x| x.len() == 2)
        .ok_or_else(|| err("invalid Region3 component count"))?;
    let part = |j: &Json| -> Result<[f32; 3]> {
        let v = j
            .as_array()
            .filter(|x| x.len() == 3)
            .ok_or_else(|| err("invalid Region3 vector"))?;
        Ok([
            checked_float(
                v[0].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
            checked_float(
                v[1].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
            checked_float(
                v[2].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
        ])
    };
    Ok(Value::UserData(lua.create_userdata(FallbackRegion3 {
        min: part(&a[0])?,
        max: part(&a[1])?,
    })?))
}
fn encode_fallback_region3(ud: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = ud.borrow::<FallbackRegion3>() else {
        return Ok(None);
    };
    Ok(Some(json!({"$region3":[v.min,v.max]})))
}
fn decode_fallback_ray(lua: &Lua, value: &Json) -> Result<Value> {
    let a = tagged_payload(value, "$ray")?
        .as_array()
        .filter(|x| x.len() == 2)
        .ok_or_else(|| err("invalid Ray"))?;
    let part = |j: &Json| -> Result<[f32; 3]> {
        let v = j
            .as_array()
            .filter(|x| x.len() == 3)
            .ok_or_else(|| err("invalid Ray vector"))?;
        Ok([
            checked_float(
                v[0].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
            checked_float(
                v[1].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
            checked_float(
                v[2].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
        ])
    };
    Ok(Value::UserData(lua.create_userdata(
        super::misc_values::Ray {
            origin: part(&a[0])?,
            direction: part(&a[1])?,
        },
    )?))
}
fn encode_fallback_ray(ud: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = ud.borrow::<super::misc_values::Ray>() else {
        return Ok(None);
    };
    Ok(Some(json!({"$ray":[v.origin,v.direction]})))
}

fn make_ctor(
    lua: &Lua,
    global: &str,
    func: impl Fn(&Lua, MultiValue) -> Result<Value> + 'static,
) -> Result<()> {
    let table = lua.create_table()?;
    table.set("new", lua.create_function(func)?)?;
    table.set_readonly(true);
    lua.globals().set(global, table)?;
    Ok(())
}

/// Native front ends (see `fast_paths`) for the UDim2 constructors, with the
/// conversions of the functions they stand in front of.
mod fast {
    use super::super::fast_paths::{self, push_new, METATABLE};
    use super::{udim_from, UDim2};
    use mlua::ffi::lua_State;
    use std::os::raw::c_int;

    #[inline]
    unsafe fn four(state: *mut lua_State, count: c_int) -> Option<[f64; 4]> {
        let mut out = [0.0; 4];
        for (i, slot) in out.iter_mut().enumerate().take(count as usize) {
            *slot = fast_paths::number_or_absent(state, i as c_int + 1)?;
        }
        Some(out)
    }

    pub(super) unsafe extern "C-unwind" fn new(state: *mut lua_State) -> c_int {
        if fast_paths::metatable_known(state) {
            if let Some([a, b, c, d]) = four(state, 4) {
                let value = UDim2 { x: udim_from(a, b), y: udim_from(c, d) };
                if push_new(state, METATABLE, value) {
                    return 1;
                }
            }
        }
        fast_paths::fallback_learning(state)
    }

    pub(super) unsafe extern "C-unwind" fn from_scale(state: *mut lua_State) -> c_int {
        if fast_paths::metatable_known(state) {
            if let Some([a, b, ..]) = four(state, 2) {
                let value = UDim2 { x: udim_from(a, 0.0), y: udim_from(b, 0.0) };
                if push_new(state, METATABLE, value) {
                    return 1;
                }
            }
        }
        fast_paths::fallback_learning(state)
    }

    pub(super) unsafe extern "C-unwind" fn from_offset(state: *mut lua_State) -> c_int {
        if fast_paths::metatable_known(state) {
            if let Some([a, b, ..]) = four(state, 2) {
                let value = UDim2 { x: udim_from(0.0, a), y: udim_from(0.0, b) };
                if push_new(state, METATABLE, value) {
                    return 1;
                }
            }
        }
        fast_paths::fallback_learning(state)
    }
}

pub fn install(lua: &Lua) -> Result<()> {
    values::register_codec(
        lua,
        Codec {
            key: "$udim",
            type_name: "UDim",
            decode: decode_udim,
            encode: encode_udim,
        },
    )?;
    values::register_codec(
        lua,
        Codec {
            key: "$udim2",
            type_name: "UDim2",
            decode: decode_udim2,
            encode: encode_udim2,
        },
    )?;
    values::register_codec(
        lua,
        Codec {
            key: "$number_range",
            type_name: "NumberRange",
            decode: decode_range,
            encode: encode_range,
        },
    )?;
    values::register_codec(
        lua,
        Codec {
            key: "$rect",
            type_name: "Rect",
            decode: decode_rect,
            encode: encode_rect,
        },
    )?;
    values::register_codec(
        lua,
        Codec {
            key: "$physical_properties",
            type_name: "PhysicalProperties",
            decode: decode_physical,
            encode: encode_physical,
        },
    )?;
    // Roblox: each component converts like tonumber (anything else is 0);
    // the offset is truncated to 32 bits, NaN or out of range giving
    // -2147483648. Extra arguments are ignored.
    make_ctor(lua, "UDim", |lua, args| {
        Ok(Value::UserData(lua.create_userdata(udim_from(
            component(lua, &args, 0),
            component(lua, &args, 1),
        ))?))
    })?;
    let udim2 = lua.create_table()?;
    // UDim2.new(UDim, UDim) when the first argument is a UDim (a second
    // argument that is not one reads as zero); otherwise four components
    // as for UDim.new.
    udim2.set(
        "new",
        lua.create_function(|lua, args: MultiValue| {
            let as_udim = |v: Option<&Value>| match v {
                Some(Value::UserData(u)) => u.borrow::<UDim>().ok().map(|u| *u),
                _ => None,
            };
            let v = match as_udim(args.front()) {
                Some(x) => UDim2 {
                    x,
                    y: as_udim(args.get(1)).unwrap_or(UDim { scale: 0.0, offset: 0 }),
                },
                None => UDim2 {
                    x: udim_from(component(lua, &args, 0), component(lua, &args, 1)),
                    y: udim_from(component(lua, &args, 2), component(lua, &args, 3)),
                },
            };
            Ok(Value::UserData(lua.create_userdata(v)?))
        })?,
    )?;
    udim2.set(
        "fromScale",
        lua.create_function(|lua, args: MultiValue| {
            Ok(lua.create_userdata(UDim2 {
                x: udim_from(component(lua, &args, 0), 0.0),
                y: udim_from(component(lua, &args, 1), 0.0),
            })?)
        })?,
    )?;
    udim2.set(
        "fromOffset",
        lua.create_function(|lua, args: MultiValue| {
            Ok(lua.create_userdata(UDim2 {
                x: udim_from(0.0, component(lua, &args, 0)),
                y: udim_from(0.0, component(lua, &args, 1)),
            })?)
        })?,
    )?;
    for (name, front) in [
        ("new", fast::new as mlua::ffi::lua_CFunction),
        ("fromScale", fast::from_scale as mlua::ffi::lua_CFunction),
        ("fromOffset", fast::from_offset as mlua::ffi::lua_CFunction),
    ] {
        let original: mlua::Function = udim2.raw_get(name)?;
        udim2.set(name, super::fast_paths::wrap(lua, original, None, front)?)?;
    }
    udim2.set_readonly(true);
    lua.globals().set("UDim2", udim2)?;
    // Path2DControlPoint.new([position [, leftTangent [, rightTangent]]]):
    // Roblox (checked on a server) takes zero, one or three arguments; every
    // passed argument must be a UDim2 (an explicit nil included).
    make_ctor(lua, "Path2DControlPoint", |lua, args| {
        if args.len() == 2 || args.len() > 3 {
            return Err(err("Trying to create a Path2DControlPoint with wrong number of arguments"));
        }
        let zero = UDim2 { x: UDim { scale: 0.0, offset: 0 }, y: UDim { scale: 0.0, offset: 0 } };
        let arg = |i: usize| -> Result<UDim2> {
            match args.get(i) {
                None => Ok(zero),
                Some(Value::UserData(u)) if u.borrow::<UDim2>().is_ok() => Ok(*u.borrow::<UDim2>()?),
                Some(_) => Err(super::ctor_args::arg_error(lua, &args.iter().cloned().collect::<Vec<_>>(), i, "new", "UDim2")),
            }
        };
        Ok(Value::UserData(lua.create_userdata(Path2DControlPoint {
            position: arg(0)?,
            left: arg(1)?,
            right: arg(2)?,
        })?))
    })?;
    // NumberRange.new(min [, max]) (checked on a server): min is
    // luaL_checknumber; a max that is not a number or numeric string means
    // max = min. Values are floats; NaN is kept and only min > max fails.
    make_ctor(lua, "NumberRange", |lua, args| {
        let min = super::ctor_args::check_number(lua, &args.iter().cloned().collect::<Vec<_>>(), 0, "new")? as f32;
        let max = args
            .get(1)
            .and_then(|v| super::ctor_args::to_number(lua, v))
            .map(|v| v as f32)
            .unwrap_or(min);
        if min > max {
            return Err(err("NumberRange: invalid range"));
        }
        Ok(Value::UserData(
            lua.create_userdata(NumberRange { min, max })?,
        ))
    })?;
    // Rect.new(), Rect.new(Vector2, Vector2) or Rect.new(x0, y0, x1, y1);
    // numbers convert like tonumber (else 0) and each axis is ordered so
    // that a NaN bound takes the other bound's place. Checked on Roblox.
    make_ctor(lua, "Rect", |lua, args| {
        let [x1, y1, x2, y2] = match args.len() {
            0 => [0.0f32; 4],
            2 => {
                let read = |i: usize| -> Result<(f32, f32)> {
                    match args.get(i) {
                        Some(Value::UserData(ud)) => {
                            if let Ok(p) = ud.borrow::<super::numeric::Vector2>() {
                                return Ok((p.x as f32, p.y as f32));
                            }
                        }
                        _ => {}
                    }
                    Err(super::arg_cast::type_error(lua, &args, i, "new", "Vector2"))
                };
                // Roblox orders two Vector2s the other way round from four
                // numbers, which only shows when a bound is NaN.
                let (x2, y2) = read(0)?;
                let (x1, y1) = read(1)?;
                [x1, y1, x2, y2]
            }
            4 => std::array::from_fn(|i| component(lua, &args, i) as f32),
            n => return Err(err(format!("Invalid number of arguments: {n}"))),
        };
        let low = |a: f32, b: f32| if b < a { b } else { a };
        let high = |a: f32, b: f32| if b > a { b } else { a };
        Ok(Value::UserData(lua.create_userdata(Rect {
            min_x: low(x1, x2),
            min_y: low(y1, y2),
            max_x: high(x1, x2),
            max_y: high(y1, y2),
        })?))
    })?;
    // PhysicalProperties uses the shared Roblox argument rules.
    make_ctor(lua, "PhysicalProperties", |lua, args| {
        super::misc_values::physical_properties_new(lua, &args.iter().cloned().collect::<Vec<_>>(), None).map(Value::UserData)
    })?;
    super::color3_ctors::install(lua)?;
    if matches!(lua.globals().get::<Value>("Ray")?, Value::Nil) {
        values::register_codec(
            lua,
            Codec {
                key: "$ray",
                type_name: "Ray",
                decode: decode_fallback_ray,
                encode: encode_fallback_ray,
            },
        )?;
        make_ctor(lua, "Ray", |lua, args| {
            Ok(Value::UserData(lua.create_userdata(
                super::misc_values::Ray {
                    origin: super::arg_cast::opt_vector3(lua, &args, 0, "new", [0.0; 3])?,
                    direction: super::arg_cast::opt_vector3(lua, &args, 1, "new", [0.0; 3])?,
                },
            )?))
        })?;
    }
    if matches!(lua.globals().get::<Value>("Region3")?, Value::Nil) {
        values::register_codec(
            lua,
            Codec {
                key: "$region3",
                type_name: "Region3",
                decode: decode_fallback_region3,
                encode: encode_fallback_region3,
            },
        )?;
        make_ctor(lua, "Region3", |lua, args| {
            Ok(Value::UserData(lua.create_userdata(FallbackRegion3 {
                min: super::arg_cast::opt_vector3(lua, &args, 0, "new", [0.0; 3])?,
                max: super::arg_cast::opt_vector3(lua, &args, 1, "new", [0.0; 3])?,
            })?))
        })?;
    }
    Ok(())
}

// PhysicalProperties already has an engine-level canonical value representation.
// The codec here follows its six-component authored tag.
impl UserData for crate::engine_physical_properties::PhysicalPropertiesValue {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "PhysicalProperties");
        fields.add_field_method_get("Density", |_, s| Ok(s.density));
        fields.add_field_method_get("Friction", |_, s| Ok(s.friction));
        fields.add_field_method_get("Elasticity", |_, s| Ok(s.elasticity));
        fields.add_field_method_get("FrictionWeight", |_, s| Ok(s.friction_weight));
        fields.add_field_method_get("ElasticityWeight", |_, s| Ok(s.elasticity_weight));
        fields.add_field_method_get("AcousticAbsorption", |_, s| Ok(s.acoustic_absorption));
    }
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method("__eq", |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        // Roblox: "0.699999988, 0.300000012, 0.5, 1, 1, 1".
        // PhysicalProperties.new(<not a Material>) is the empty value, shown as
        // "default"; NaN components print as "NAN" (both checked on Roblox).
        methods.add_meta_method("__tostring", |_, s, ()| {
            if *s == crate::engine_physical_properties::PhysicalPropertiesValue::default() {
                return Ok("default".to_owned());
            }
            let g = |v: f64| if v.is_nan() { "NAN".to_owned() } else { super::cframe::roblox_float_text(v) };
            Ok(format!(
                "{}, {}, {}, {}, {}, {}",
                g(s.density as f64),
                g(s.friction as f64),
                g(s.elasticity as f64),
                g(s.friction_weight as f64),
                g(s.elasticity_weight as f64),
                g(s.acoustic_absorption as f64)
            ))
        });
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (key, _): (Value, Value)| -> Result<()> {
                Err(err(format!(
                    "PhysicalProperties values are immutable ({key:?})"
                )))
            },
        );
    }
}
fn decode_physical(lua: &Lua, value: &Json) -> Result<Value> {
    let a = tagged_payload(value, "$physical_properties")?
        .as_array()
        .filter(|a| matches!(a.len(), 5 | 6))
        .ok_or_else(|| err("invalid $physical_properties payload"))?;
    let mut n = [0.0f64; 6];
    for i in 0..a.len() {
        n[i] = a[i]
            .as_f64()
            .ok_or_else(|| err("invalid PhysicalProperties component"))?;
    }
    let p = crate::engine_physical_properties::PhysicalPropertiesValue::from_six(n)
        .map_err(|_| err("PhysicalProperties component must be finite"))?;
    Ok(Value::UserData(lua.create_userdata(p)?))
}
fn encode_physical(ud: &AnyUserData) -> Result<Option<Json>> {
    let Ok(p) = ud.borrow::<crate::engine_physical_properties::PhysicalPropertiesValue>() else {
        return Ok(None);
    };
    Ok(Some(json!({"$physical_properties":p.components()})))
}
