//! Numeric/geometry value bindings. Luau's Vector3 remains the VM's native
//! vector value; the other values are immutable Rust userdata.
use mlua::{
    AnyUserData, Lua, MetaMethod, Result, UserData, UserDataFields, UserDataMethods, Value, Vector,
};
use serde_json::{json, Value as Json};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vector2 {
    pub x: f64,
    pub y: f64,
}
impl Vector2 {
    /// Roblox stores Vector2 components as 32-bit floats, so
    /// `Vector2.new(0.1, 0).X` is 0.10000000149011612 (scripts and
    /// obfuscators rely on it).
    pub fn new(x: f64, y: f64) -> Self {
        Self { x: x as f32 as f64, y: y as f32 as f64 }
    }
    fn magnitude(self) -> f64 {
        // Roblox: sqrtf(x*x + y*y) in float32.
        let (x, y) = (self.x as f32, self.y as f32);
        (x * x + y * y).sqrt() as f64
    }
}
pub fn push_vector2(lua: &Lua, x: f64, y: f64) -> Result<AnyUserData> {
    lua.create_userdata(Vector2::new(x, y))
}
impl fmt::Display for Vector2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&vector2_text(self.x, self.y))
    }
}
/// Roblox prints Vector2 (32-bit floats) with 9 significant digits
/// ("0.100000001, 1"), and NaN or infinite components as NAN, INF and -INF.
fn vector2_text(x: f64, y: f64) -> String {
    let one = |v: f64| {
        if v.is_finite() {
            let mut buf = [0u8; 64];
            format_c_numbers(&mut buf, &[v], 9).to_owned()
        } else {
            super::cframe::roblox_float_text_caps(v)
        }
    };
    format!("{}, {}", one(x), one(y))
}
/// A NaN with its sign bit cleared, for text only: the real client is arm64
/// macOS, where Apple's printf writes any NaN as "nan" and Luau's own number
/// printer never writes a sign for one; glibc's printf on x86-64 would write
/// "-nan" for the negative NaN 0/0 makes there. Other values pass unchanged.
#[inline]
pub(crate) fn unsigned_nan(v: f64) -> f64 {
    if v.is_nan() { f64::from_bits(v.to_bits() & !(1u64 << 63)) } else { v }
}
fn format_c_numbers<'a>(buf: &'a mut [u8], values: &[f64], precision: i32) -> &'a str {
    let mut offset = 0usize;
    for (idx, &value) in values.iter().enumerate() {
        if idx > 0 && offset + 2 < buf.len() {
            buf[offset] = b',';
            buf[offset + 1] = b' ';
            offset += 2;
        }
        let rem = buf.len().saturating_sub(offset);
        if rem <= 1 {
            break;
        }
        // libc formatting matches the legacy native binding's %g output.
        let written = unsafe {
            libc::snprintf(
                buf.as_mut_ptr().add(offset).cast(),
                rem,
                b"%.*g\0".as_ptr().cast(),
                precision,
                unsigned_nan(value),
            )
        };
        if written > 0 {
            offset = (offset + written as usize).min(buf.len() - 1);
        }
    }
    std::str::from_utf8(&buf[..offset]).unwrap_or("")
}
impl UserData for Vector2 {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Vector2");
        f.add_field_method_get("X", |_, v| Ok(v.x));
        f.add_field_method_get("Y", |_, v| Ok(v.y));
        // Lowercase aliases used by builtin camera scripts.
        f.add_field_method_get("x", |_, v| Ok(v.x));
        f.add_field_method_get("y", |_, v| Ok(v.y));
        f.add_field_method_get("Magnitude", |_, v| Ok(v.magnitude()));
        f.add_field_method_get("magnitude", |_, v| Ok(v.magnitude()));
        for name in ["Unit", "unit"] {
            f.add_field_method_get(name, |lua, v| {
                let m = v.magnitude();
                lua.create_userdata(if m == 0.0 {
                    Self::new(f64::NAN, f64::NAN)
                } else {
                    {
                        let inv = 1.0f32 / (m as f32);
                        Self::new(((v.x as f32) * inv) as f64, ((v.y as f32) * inv) as f64)
                    }
                })
            });
        }
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |lua, v, ()| {
            lua.create_string(vector2_text(v.x, v.y))
        });
        m.add_meta_method(MetaMethod::NewIndex, |_, _, (k, _): (Value, Value)| {
            Err::<(), _>(mlua::Error::RuntimeError(format!(
                "Vector2 values are immutable ({k:?})"
            )))
        });
        // Roblox: "invalid argument #1 (Vector2 expected, got Vector3)" when
        // the left operand is the wrong one, #2 for the right one.
        m.add_meta_function(MetaMethod::Add, |lua, args: mlua::MultiValue| {
            let (a, b) = (v2_operand(lua, &args, 0)?, v2_operand(lua, &args, 1)?);
            push_vector2(lua, a.x + b.x, a.y + b.y)
        });
        m.add_meta_function(MetaMethod::Sub, |lua, args: mlua::MultiValue| {
            let (a, b) = (v2_operand(lua, &args, 0)?, v2_operand(lua, &args, 1)?);
            push_vector2(lua, a.x - b.x, a.y - b.y)
        });
        // Multiplication and division take a Vector2 and a Vector2 or number
        // (numeric strings convert); NaN, infinite results and division by
        // zero are allowed.
        for (meta, verb, op) in [
            (MetaMethod::Mul, "multiply", 0u8),
            (MetaMethod::Div, "divide", 1u8),
            (MetaMethod::IDiv, "floor divide", 2u8),
        ] {
            m.add_meta_function(meta, move |lua, (a, b): (Value, Value)| {
                let operand = |v: &Value| -> Option<(f64, f64)> {
                    if let Value::UserData(ud) = v {
                        return ud.borrow::<Self>().ok().map(|v| (v.x, v.y));
                    }
                    super::arg_cast::to_number(lua, Some(v)).map(|n| (n, n))
                };
                let scalar = |v: &Value| !matches!(v, Value::UserData(_));
                match (operand(&a), operand(&b)) {
                    (Some((ax, ay)), Some((bx, by))) if !(scalar(&a) && scalar(&b)) => {
                        // In float32, like Roblox: Vector2.new(0, 3) * 1.0000001
                        // is 3.0000004768371582, and a Vector2 divided by a
                        // number is multiplied by its reciprocal
                        // (Vector2.new(41, 0) / 41 is 0.99999994).
                        let by_scalar = op == 1 && scalar(&b);
                        let f = |p: f64, q: f64| {
                            let (p, q) = (p as f32, q as f32);
                            (match op {
                                0 => p * q,
                                1 if by_scalar => p * (1.0 / q),
                                1 => p / q,
                                _ => (p / q).floor(),
                            }) as f64
                        };
                        push_vector2(lua, f(ax, bx), f(ay, by))
                    }
                    _ => Err(mlua::Error::RuntimeError(format!(
                        "attempt to {verb} a Vector2 with an incompatible value type or nil"
                    ))),
                }
            });
        }
        m.add_meta_method(MetaMethod::Unm, |lua, a, ()| push_vector2(lua, -a.x, -a.y));
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>()
                .map(|b| a.x == b.x && a.y == b.y)
                .unwrap_or(false))
        });
        // Dot, Cross and Lerp are reflection-bound: "Argument 2 missing or
        // nil", "Unable to cast double to Vector2", and a float alpha that
        // takes booleans and strtod strings ("0.5x" is 0.5).
        m.add_function("Dot", |lua, args: mlua::MultiValue| {
            let (a, b) = (v2_reflect(lua, &args, 0)?, v2_reflect(lua, &args, 1)?);
            Ok(((a.x as f32) * (b.x as f32) + (a.y as f32) * (b.y as f32)) as f64)
        });
        m.add_function("Cross", |lua, args: mlua::MultiValue| {
            let (a, b) = (v2_reflect(lua, &args, 0)?, v2_reflect(lua, &args, 1)?);
            Ok(((a.x as f32) * (b.y as f32) - (a.y as f32) * (b.x as f32)) as f64)
        });
        for name in ["Lerp", "lerp"] {
            m.add_function(name, |lua, args: mlua::MultiValue| {
                let (a, b) = (v2_reflect(lua, &args, 0)?, v2_reflect(lua, &args, 1)?);
                let t32 = super::arg_cast::reflect_float(lua, &args, 2)?;
                // float32, like Roblox: a + (b - a) * t.
                let l = |p: f64, q: f64| ((p as f32) + ((q as f32) - (p as f32)) * t32) as f64;
                push_vector2(lua, l(a.x, b.x), l(a.y, b.y))
            });
        }
        // The other methods check their arguments Luau-style.
        m.add_function("Angle", |lua, args: mlua::MultiValue| {
            if args.len() < 2 {
                return Err(mlua::Error::RuntimeError(format!(
                    "Invalid number of arguments: {}, Vector2.Angle expects 2 or 3.",
                    args.len()
                )));
            }
            let (a, b) = (v2_check(lua, &args, 0, "Angle")?, v2_check(lua, &args, 1, "Angle")?);
            let signed = if args.len() >= 3 {
                super::arg_cast::check_boolean(lua, &args, 2, "Angle")?
            } else {
                false
            };
            Ok(angle2([a.x, a.y], [b.x, b.y], signed))
        });
        m.add_function("FuzzyEq", |lua, args: mlua::MultiValue| {
            if args.len() < 2 {
                return Err(mlua::Error::RuntimeError(format!(
                    "Invalid number of arguments: {}, Vector2.FuzzyEq expects 2 or 3.",
                    args.len()
                )));
            }
            let (a, b) = (v2_check(lua, &args, 0, "FuzzyEq")?, v2_check(lua, &args, 1, "FuzzyEq")?);
            let e = if args.len() >= 3 {
                super::arg_cast::check_number(lua, &args, 2, "FuzzyEq")?
            } else {
                1e-5
            };
            // NaN passes the check (and then matches only equal components).
            if e.abs() > 0.1 {
                return Err(mlua::Error::RuntimeError(
                    "The eps value provided to FuzzyEq should be a small positive value <= 0.1"
                        .into(),
                ));
            }
            Ok(fuzzy(a.x, b.x, e.abs()) && fuzzy(a.y, b.y, e.abs()))
        });
        for (name, maximum) in [("Min", false), ("Max", true)] {
            m.add_function(name, move |lua, args: mlua::MultiValue| {
                let mut v = v2_check(lua, &args, 0, name)?;
                for i in 1..args.len() {
                    let o = v2_check(lua, &args, i, name)?;
                    // Replaced unless strictly better: a NaN in either
                    // operand comes from the argument.
                    let pick = |r: f64, b: f64| {
                        let keep = if maximum { b < r } else { b > r };
                        if keep { r } else { b }
                    };
                    v = Vector2 { x: pick(v.x, o.x), y: pick(v.y, o.y) };
                }
                lua.create_userdata(v)
            });
        }
        for (name, op) in [
            ("Abs", f64::abs as fn(f64) -> f64),
            ("Floor", f64::floor),
            ("Ceil", f64::ceil),
            ("Sign", sign),
        ] {
            m.add_function(name, move |lua, args: mlua::MultiValue| {
                let a = v2_check(lua, &args, 0, name)?;
                push_vector2(lua, op(a.x), op(a.y))
            });
        }
    }
}
fn v2_reflect(lua: &Lua, args: &mlua::MultiValue, index: usize) -> Result<Vector2> {
    super::arg_cast::reflect_userdata::<Vector2>(lua, args, index, "Vector2")
}
fn v2_check(lua: &Lua, args: &mlua::MultiValue, index: usize, function: &str) -> Result<Vector2> {
    super::arg_cast::check_userdata::<Vector2>(lua, args, index, function, "Vector2")
}
/// An operand of Vector2 + and -.
fn v2_operand(lua: &Lua, args: &mlua::MultiValue, index: usize) -> Result<Vector2> {
    match args.get(index) {
        Some(Value::UserData(ud)) if ud.borrow::<Vector2>().is_ok() => Ok(*ud.borrow::<Vector2>()?),
        other => Err(mlua::Error::RuntimeError(format!(
            "invalid argument #{} (Vector2 expected, got {})",
            index + 1,
            super::world::luau_typeof(lua, other.unwrap_or(&Value::Nil))
        ))),
    }
}
fn sign(v: f64) -> f64 {
    if v > 0.0 {
        1.0
    } else if v < 0.0 {
        -1.0
    } else {
        0.0
    }
}
pub(super) fn angle2(a: [f64; 2], b: [f64; 2], signed: bool) -> f64 {
    let v = (a[0] * b[1] - a[1] * b[0]).atan2(a[0] * b[0] + a[1] * b[1]);
    (if signed { v } else { v.abs() }) as f32 as f64
}

pub(super) fn angle3(a: [f32; 3], b: [f32; 3], axis: Option<[f32; 3]>) -> f64 {
    let c = v3_cross(a, b);
    let sin = (c.x() * c.x() + c.y() * c.y() + c.z() * c.z()).sqrt();
    let cos = a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    // The result is a float: Vector3.xAxis:Angle(Vector3.yAxis) is
    // 1.5707963705062866.
    let mut angle = (sin as f64).atan2(cos as f64) as f32;
    if let Some(axis) = axis {
        if c.x() * axis[0] + c.y() * axis[1] + c.z() * axis[2] < 0.0 {
            angle = -angle;
        }
    }
    angle as f64
}

pub(super) fn fuzzy(a: f64, b: f64, e: f64) -> bool {
    let (a, b, e) = (a as f32, b as f32, e as f32);
    a == b || (a - b).abs() <= e * (1.0 + a.abs())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color3 {
    pub r: f64,
    pub g: f64,
    pub b: f64,
}
impl Color3 {
    /// Roblox stores Color3 components as float32: Color3.new(0.1, 0, 0).R
    /// is 0.10000000149011612.
    pub fn to_f32(self) -> Self {
        let f = |v: f64| if v.is_finite() { v as f32 as f64 } else { v };
        Color3 { r: f(self.r), g: f(self.g), b: f(self.b) }
    }
    fn valid(self) -> bool {
        self.r.is_finite() && self.g.is_finite() && self.b.is_finite()
    }
    // WCAG 2.1 relative luminance. Clamp the encoded channels for the
    // calculation only; GetContrastingColor must return the original color.
    fn luminance(self) -> f64 {
        fn linear(channel: f64) -> f64 {
            let v = channel.clamp(0.0, 1.0);
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linear(self.r) + 0.7152 * linear(self.g) + 0.0722 * linear(self.b)
    }

    fn contrast(a: f64, b: f64) -> f64 {
        let (light, dark) = if a > b { (a, b) } else { (b, a) };
        (light + 0.05) / (dark + 0.05)
    }

    fn hex_bytes(self) -> [u8; 6] {
        let input = crate::engine_color3::Color3Value {
            r: self.r,
            g: self.g,
            b: self.b,
        };
        crate::engine_color3::to_hex(input).unwrap_or(*b"000000")
    }
    /// A component above 1 or below 0, compared as floats (NaN is neither).
    fn out_of_unit_range(&self) -> bool {
        [self.r, self.g, self.b].iter().any(|&v| { let v = v as f32; v > 1.0 || v < 0.0 })
    }
    fn hsv(self) -> (f64, f64, f64) {
        let input = crate::engine_color3::Color3Value {
            r: self.r,
            g: self.g,
            b: self.b,
        };
        crate::engine_color3::to_hsv(input)
            .map(|h| (h.h, h.s, h.v))
            .unwrap_or((0., 0., 0.))
    }
}
fn color3_from_engine(c: crate::engine_color3::Color3Value) -> Color3 {
    Color3 {
        r: c.r,
        g: c.g,
        b: c.b,
    }
}
impl UserData for Color3 {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Color3");
        f.add_field_method_get("R", |_, v| Ok(v.r));
        f.add_field_method_get("G", |_, v| Ok(v.g));
        f.add_field_method_get("B", |_, v| Ok(v.b));
        // Roblox also answers to lowercase r, g and b.
        f.add_field_method_get("r", |_, v| Ok(v.r));
        f.add_field_method_get("g", |_, v| Ok(v.g));
        f.add_field_method_get("b", |_, v| Ok(v.b));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::ToString, |lua, v, ()| {
            let mut buf = [0u8; 192];
            let s = format_c_numbers(&mut buf, &[v.r, v.g, v.b], 6);
            lua.create_string(s.as_bytes())
        });
        m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
            Err::<(), _>(mlua::Error::RuntimeError(
                "Color3 values are immutable".into(),
            ))
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        // Lerp is reflection-bound ("Argument 2 missing or nil", "Unable to
        // cast double to Color3", a float alpha that takes booleans and
        // strtod strings); NaN and infinite results are allowed.
        for name in ["Lerp", "lerp"] {
            m.add_function(name, |lua, args: mlua::MultiValue| {
                let a = super::arg_cast::reflect_userdata::<Self>(lua, &args, 0, "Color3")?;
                let b = super::arg_cast::reflect_userdata::<Self>(lua, &args, 1, "Color3")?;
                let t = super::arg_cast::reflect_float(lua, &args, 2)?;
                // In float32: a + (b - a) * t.
                let l = |p: f64, q: f64| {
                    let (p, q) = (p as f32, q as f32);
                    (p + (q - p) * t) as f64
                };
                lua.create_userdata(Self { r: l(a.r, b.r), g: l(a.g, b.g), b: l(a.b, b.b) })
            });
        }
        // ToHSV clamps each component to [0, 1] first (Roblox warns "color
        // values must be within the range of [0, 1]"); NaN stays NaN.
        m.add_function("ToHSV", |lua, args: mlua::MultiValue| {
            let c = super::arg_cast::check_userdata::<Self>(lua, &args, 0, "ToHSV", "Color3")?;
            let clamp = |v: f64| if v < 0.0 { 0.0 } else if v > 1.0 { 1.0 } else { v };
            let hsv = Self { r: clamp(c.r), g: clamp(c.g), b: clamp(c.b) }.hsv();
            // 0.751 (sub_101416580): the warning, after the conversion.
            if c.out_of_unit_range() {
                super::source_helpers::engine_warning_with_stack(
                    lua,
                    "When converting to HSV, color values must be within the range of [0, 1]. Out-of-range values have been clamped.",
                )?;
            }
            Ok(hsv)
        });
        m.add_function("ToHex", |lua, args: mlua::MultiValue| {
            let c = super::arg_cast::check_userdata::<Self>(lua, &args, 0, "ToHex", "Color3")?;
            // Out-of-range components clamp (inf is "ff"); NaN has no hex code.
            if c.r.is_nan() || c.g.is_nan() || c.b.is_nan() {
                return Err(mlua::Error::RuntimeError(
                    "Unable to convert color to valid hex code".into(),
                ));
            }
            let clamp = |v: f64| v.clamp(0.0, 1.0);
            let hex = lua.create_string(Self { r: clamp(c.r), g: clamp(c.g), b: clamp(c.b) }.hex_bytes())?;
            // 0.751 (sub_101416760).
            if c.out_of_unit_range() {
                super::source_helpers::engine_warning_with_stack(
                    lua,
                    "When converting to Hex, color values must be within the range of [0, 1]. Out-of-range values have been clamped.",
                )?;
            }
            Ok(hex)
        });
        m.add_function("GetLuminance", |lua, args: mlua::MultiValue| {
            let c = super::arg_cast::check_userdata::<Self>(lua, &args, 0, "GetLuminance", "Color3")?;
            Ok(c.luminance())
        });
        m.add_function("GetContrastRatio", |lua, args: mlua::MultiValue| {
            let color = |i| super::arg_cast::check_userdata::<Self>(lua, &args, i, "GetContrastRatio", "Color3");
            Ok(Self::contrast(color(0)?.luminance(), color(1)?.luminance()))
        });
        m.add_function("GetContrastingColor", |lua, args: mlua::MultiValue| {
            let color = |i| super::arg_cast::check_userdata::<Self>(lua, &args, i, "GetContrastingColor", "Color3");
            let base = color(0)?.luminance();
            if args.len() == 1 {
                // The default pair is black first, then white.
                let v = if Self::contrast(base, 1.0) > Self::contrast(base, 0.0) { 1.0 } else { 0.0 };
                return lua.create_userdata(Self { r: v, g: v, b: v });
            }
            let mut best = color(1)?;
            let mut score = Self::contrast(base, best.luminance());
            for i in 2..args.len() {
                let candidate = color(i)?;
                let ratio = Self::contrast(base, candidate.luminance());
                if ratio > score {
                    best = candidate;
                    score = ratio;
                }
            }
            lua.create_userdata(best)
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntVec {
    pub dim: u8,
    pub v: [i32; 3],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vector2int16(pub IntVec);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vector3int16(pub IntVec);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionI {
    pub min: IntVec,
    pub max: IntVec,
}
fn narrow(n: f64) -> i32 {
    crate::engine_datatypes::narrow(n)
}
fn lua_number(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => *n,
        Some(Value::Integer(n)) => *n as f64,
        Some(Value::String(s)) => s
            .to_str()
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.),
        _ => 0.,
    }
}
fn int_text(v: &IntVec) -> String {
    if v.dim == 2 {
        format!("{}, {}", v.v[0], v.v[1])
    } else {
        format!("{}, {}, {}", v.v[0], v.v[1], v.v[2])
    }
}
fn int_data(u: &AnyUserData) -> Result<IntVec> {
    if let Ok(v) = u.borrow::<Vector2int16>() {
        return Ok(v.0);
    }
    if let Ok(v) = u.borrow::<Vector3int16>() {
        return Ok(v.0);
    }
    Err(mlua::Error::RuntimeError("integer vector expected".into()))
}
fn int_result(lua: &Lua, v: IntVec) -> Result<AnyUserData> {
    if v.dim == 2 {
        lua.create_userdata(Vector2int16(v))
    } else {
        lua.create_userdata(Vector3int16(v))
    }
}
macro_rules! impl_int_vector {
    ($ty:ty,$dim:expr,$typename:expr) => {
        impl UserData for $ty {
            fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
                f.add_meta_field("__type", $typename);
                for (i, k) in ["X", "Y", "Z", "x", "y", "z"].iter().enumerate() {
                    let i = i % 3;
                    if i >= $dim {
                        continue;
                    }
                    f.add_field_method_get(*k, move |_, value| Ok(value.0.v[i]));
                }
            }
            fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
                m.add_meta_method(MetaMethod::ToString, |_, v, ()| Ok(int_text(&v.0)));
                m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
                    Err::<(), _>(mlua::Error::RuntimeError(
                        "integer vector and region values are immutable".into(),
                    ))
                });
                m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
                    Ok(int_data(&b).map(|b| a.0 == b).unwrap_or(false))
                });
                m.add_meta_method(MetaMethod::Unm, |lua, a, ()| {
                    int_result(
                        lua,
                        IntVec {
                            dim: $dim,
                            v: a.0.v.map(|x| narrow(-(x as f64))),
                        },
                    )
                });
                for (meta, op) in [
                    (MetaMethod::Add, 0),
                    (MetaMethod::Sub, 1),
                    (MetaMethod::Mul, 2),
                    (MetaMethod::Div, 3),
                ] {
                    m.add_meta_function(meta, move |lua, (a, b): (Value, Value)| {
                        intop(lua, a, b, op, $dim)
                    });
                }
            }
        }
    };
}
impl_int_vector!(Vector2int16, 2, "Vector2int16");
impl_int_vector!(Vector3int16, 3, "Vector3int16");
fn numeric_scalar(v: &Value) -> Option<f64> {
    match v {
        Value::Integer(i) => Some(*i as f64),
        Value::Number(n) => Some(*n),
        _ => None,
    }
}
/// `a op b` for the metatable of the integer vectors of dimension `own`
/// (each type's operators are their own: Vector2int16's are no way to
/// compute with a Vector3int16, called directly or put on one).
fn intop(lua: &Lua, a: Value, b: Value, op: u8, own: u8) -> Result<AnyUserData> {
    let (left_vec, right_vec, left_scalar, right_scalar) = match (&a, &b) {
        (Value::UserData(a), Value::UserData(b)) => {
            (Some(int_data(a)?), Some(int_data(b)?), None, None)
        }
        (Value::UserData(a), _) => (Some(int_data(a)?), None, None, numeric_scalar(&b)),
        (_, Value::UserData(b)) => (Some(int_data(b)?), None, numeric_scalar(&a), None),
        _ => (None, None, numeric_scalar(&a), numeric_scalar(&b)),
    };
    let (base, other, scalar_left) = if let Some(a) = left_vec {
        (a, right_vec, left_scalar.is_some())
    } else if let Some(b) = right_vec {
        (b, None, true)
    } else {
        return Err(mlua::Error::RuntimeError("integer vector expected".into()));
    };
    if base.dim != own {
        let (position, operand) = if matches!(a, Value::UserData(_)) { (1, &a) } else { (2, &b) };
        return Err(mlua::Error::RuntimeError(format!(
            "invalid argument #{position} ({} expected, got {})",
            if own == 2 { "Vector2int16" } else { "Vector3int16" },
            super::world::luau_typeof(lua, operand)
        )));
    }
    if scalar_left && op != 2 {
        return Err(mlua::Error::RuntimeError(
            "only scalar multiplication supports a left scalar".into(),
        ));
    }
    if other.is_none() && op < 2 {
        return Err(mlua::Error::RuntimeError(
            "integer vector addition and subtraction require matching vectors".into(),
        ));
    }
    let scalar = if scalar_left {
        left_scalar
    } else {
        right_scalar
    };
    if other.is_none() && scalar.is_none() {
        return Err(mlua::Error::RuntimeError(
            "integer vector operand mismatch".into(),
        ));
    }
    if let Some(v) = other {
        if v.dim != base.dim {
            return Err(mlua::Error::RuntimeError(
                "integer vectors must match dimensions".into(),
            ));
        }
    }
    let mut vals = [0; 3];
    for i in 0..base.dim as usize {
        let av = base.v[i] as f64;
        let x = if let Some(v) = other {
            v.v[i] as f64
        } else {
            let mut s = scalar.unwrap_or(0.0);
            s = (s as f32) as f64;
            if op == 2 && base.dim == 3 {
                s = narrow(s) as f64;
            }
            s
        };
        let (l, r) = if scalar_left { (x, av) } else { (av, x) };
        if op == 3 && base.dim == 2 && r == 0.0 {
            return Err(mlua::Error::RuntimeError(
                "Vector2int16 division by zero".into(),
            ));
        }
        vals[i] = narrow(match op {
            0 => l + r,
            1 => l - r,
            2 => l * r,
            _ => l / r,
        });
    }
    int_result(
        lua,
        IntVec {
            dim: base.dim,
            v: vals,
        },
    )
}
impl UserData for RegionI {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Region3int16");
        f.add_field_method_get("Min", |lua, v| lua.create_userdata(Vector3int16(v.min)));
        f.add_field_method_get("Max", |lua, v| lua.create_userdata(Vector3int16(v.max)));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
            Err::<(), _>(mlua::Error::RuntimeError(
                "integer vector and region values are immutable".into(),
            ))
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            Ok(format!(
                "{}, {}, {}; {}, {}, {}",
                v.min.v[0], v.min.v[1], v.min.v[2], v.max.v[0], v.max.v[1], v.max.v[2]
            ))
        });
    }
}

/// Installs numeric globals. CFrame is installed by its dedicated module.
pub fn install(lua: &Lua) -> Result<()> {
    let globals = lua.globals();
    let v2 = lua.create_table()?;
    v2.set(
        "new",
        // Roblox: each component is what tonumber gives (0 for anything else,
        // NaN and inf included), stored as a float.
        lua.create_function(|lua, args: mlua::MultiValue| {
            use super::arg_cast::component;
            lua.create_userdata(Vector2::new(component(lua, &args, 0), component(lua, &args, 1)))
        })?,
    )?;
    for (n, x, y) in [
        ("zero", 0., 0.),
        ("one", 1., 1.),
        ("xAxis", 1., 0.),
        ("yAxis", 0., 1.),
    ] {
        v2.set(n, lua.create_userdata(Vector2::new(x, y))?)?;
    }
    // Vector2.min / Vector2.max (Roblox has no capitalised forms).
    for (name, maximum) in [("min", false), ("max", true)] {
        v2.set(
            name,
            lua.create_function(move |lua, args: mlua::MultiValue| {
                let mut value: Option<Vector2> = None;
                for (i, item) in args.iter().enumerate() {
                    let v = match item {
                        Value::UserData(ud) => ud.borrow::<Vector2>().ok().map(|v| *v),
                        _ => None,
                    };
                    let Some(v) = v else {
                        return Err(mlua::Error::RuntimeError(format!(
                            "invalid argument #{} to '{name}' (Vector2 expected, got {})",
                            i + 1,
                            super::world::luau_typeof(lua, item)
                        )));
                    };
                    value = Some(match value {
                        None => v,
                        Some(mut acc) => {
                            if maximum {
                                acc.x = acc.x.max(v.x);
                                acc.y = acc.y.max(v.y);
                            } else {
                                acc.x = acc.x.min(v.x);
                                acc.y = acc.y.min(v.y);
                            }
                            acc
                        }
                    });
                }
                let Some(value) = value else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "missing argument #1 to '{name}' (Vector2 expected)"
                    )));
                };
                lua.create_userdata(value)
            })?,
        )?;
    }
    {
        let new: mlua::Function = v2.raw_get("new")?;
        v2.set("new", super::fast_paths::wrap(lua, new, None, fast::vector2_new)?)?;
    }
    v2.set_readonly(true);
    globals.set("Vector2", v2)?;
    let col = lua.create_table()?;
    col.set(
        "new",
        lua.create_function(|lua, (r, g, b): (Option<f64>, Option<f64>, Option<f64>)| {
            let c = Color3 {
                r: r.unwrap_or(0.),
                g: g.unwrap_or(0.),
                b: b.unwrap_or(0.),
            };
            if !c.valid() {
                return Err(mlua::Error::RuntimeError(
                    "Color3 components must be finite".into(),
                ));
            }
            lua.create_userdata(c.to_f32())
        })?,
    )?;
    col.set(
        "fromRGB",
        lua.create_function(|lua, (r, g, b): (f64, f64, f64)| {
            let value = crate::engine_color3::from_rgb(r, g, b).ok_or_else(|| {
                mlua::Error::RuntimeError("Color3 components must be finite".into())
            })?;
            lua.create_userdata(color3_from_engine(value).to_f32())
        })?,
    )?;
    col.set(
        "fromHSV",
        lua.create_function(|lua, (h, s, v): (f64, f64, f64)| {
            let value = crate::engine_color3::from_hsv(h, s, v).ok_or_else(|| {
                mlua::Error::RuntimeError("Color3 components must be finite".into())
            })?;
            lua.create_userdata(color3_from_engine(value).to_f32())
        })?,
    )?;
    col.set(
        "fromHex",
        lua.create_function(|lua, args: mlua::MultiValue| {
            if args.len() != 1 {
                return Err(mlua::Error::RuntimeError(
                    "Color3.fromHex expects a single hex string".into(),
                ));
            }
            let Some(Value::String(s)) = args.front() else {
                return Err(mlua::Error::RuntimeError(
                    "Color3.fromHex expects a string".into(),
                ));
            };
            let bytes = s.as_bytes();
            let bare = bytes.strip_prefix(b"#").unwrap_or(&bytes);
            if bare.len() != 3 && bare.len() != 6 {
                return Err(mlua::Error::RuntimeError(
                    "Color3.fromHex expects three or six hexadecimal digits".into(),
                ));
            }
            let value = crate::engine_color3::from_hex(&bytes).ok_or_else(|| {
                mlua::Error::RuntimeError("Color3.fromHex expects hexadecimal digits".into())
            })?;
            lua.create_userdata(color3_from_engine(value).to_f32())
        })?,
    )?;
    col.set(
        "toHSV",
        lua.create_function(|_, args: mlua::MultiValue| {
            if args.len() != 1 {
                return Err(mlua::Error::RuntimeError(
                    "Color3.toHSV expects a single Color3".into(),
                ));
            }
            let Some(Value::UserData(c)) = args.front() else {
                return Err(mlua::Error::RuntimeError("Color3 expected".into()));
            };
            Ok(c.borrow::<Color3>()?.hsv())
        })?,
    )?;
    col.set_readonly(true);
    globals.set("Color3", col)?;
    install_int_ctor(lua, &globals, "Vector2int16", 2)?;
    install_int_ctor(lua, &globals, "Vector3int16", 3)?;
    let region = lua.create_table()?;
    region.set(
        "new",
        lua.create_function(
            |lua, (min, max): (Option<AnyUserData>, Option<AnyUserData>)| {
                fn cv(x: Option<AnyUserData>) -> Result<IntVec> {
                    if let Some(x) = x {
                        Ok(x.borrow::<Vector3int16>()?.0)
                    } else {
                        Ok(IntVec { dim: 3, v: [0; 3] })
                    }
                }
                lua.create_userdata(RegionI {
                    min: cv(min)?,
                    max: cv(max)?,
                })
            },
        )?,
    )?;
    region.set_readonly(true);
    globals.set("Region3int16", region)?;
    install_vector3(lua)?;
    register_numeric_codecs(lua)?;
    Ok(())
}
fn install_int_ctor(lua: &Lua, g: &mlua::Table, name: &str, dim: u8) -> Result<()> {
    let t = lua.create_table()?;
    if dim == 2 {
        t.set(
            "new",
            lua.create_function(|lua, (a, b): (Option<Value>, Option<Value>)| {
                let v = [
                    narrow(lua_number(a.as_ref())),
                    narrow(lua_number(b.as_ref())),
                    0,
                ];
                lua.create_userdata(Vector2int16(IntVec { dim: 2, v }))
            })?,
        )?;
    } else {
        t.set(
            "new",
            lua.create_function(
                |lua, (a, b, c): (Option<Value>, Option<Value>, Option<Value>)| {
                    let v = [
                        narrow(lua_number(a.as_ref())),
                        narrow(lua_number(b.as_ref())),
                        narrow(lua_number(c.as_ref())),
                    ];
                    lua.create_userdata(Vector3int16(IntVec { dim: 3, v }))
                },
            )?,
        )?;
    }
    t.set_readonly(true);
    g.set(name, t)
}

/// A Vector3 argument of a Vector3 method (Luau-style error).
fn v3_arg(lua: &Lua, args: &mlua::MultiValue, index: usize, function: &str) -> Result<[f32; 3]> {
    super::arg_cast::check_vector3(lua, args, index, function)
}
fn v3_cross(a: [f32; 3], b: [f32; 3]) -> Vector {
    Vector::new(a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0])
}

unsafe extern "C-unwind" {
    fn rove_vm_wrap_vector3_new(state: *mut mlua::ffi::lua_State);
    fn rove_vm_wrap_vector_index(state: *mut mlua::ffi::lua_State);
}

/// Put one of the native Vector3 fast paths in front of `function`, which it
/// calls for every case it does not answer itself.
fn native_vector_wrap(
    lua: &Lua,
    function: mlua::Function,
    wrap: unsafe extern "C-unwind" fn(*mut mlua::ffi::lua_State),
) -> Result<mlua::Function> {
    unsafe { lua.exec_raw::<mlua::Function>(function, |state| wrap(state)) }
}

/// Native front end (see `fast_paths`) for `Vector2.new`, with the
/// conversions of the function it stands in front of.
mod fast {
    use super::super::fast_paths::{self, push_new, METATABLE};
    use super::Vector2;
    use mlua::ffi::lua_State;
    use std::os::raw::c_int;

    pub(super) unsafe extern "C-unwind" fn vector2_new(state: *mut lua_State) -> c_int {
        if fast_paths::metatable_known(state) {
            if let (Some(x), Some(y)) = (fast_paths::number_or_absent(state, 1), fast_paths::number_or_absent(state, 2)) {
                if push_new(state, METATABLE, Vector2::new(x, y)) {
                    return 1;
                }
            }
        }
        fast_paths::fallback_learning::<Vector2>(state)
    }
}

fn install_vector3(lua: &Lua) -> Result<()> {
    // Roblox's Vector3 methods are its own native functions, not the vector
    // library: their argument errors name "Vector3" ("invalid argument #2 to
    // 'Dot' (Vector3 expected, got number)"), and Angle, FuzzyEq, Max and Min
    // differ in details (checked on a Roblox server).
    let named = |name: &str, f: mlua::Function| -> Result<mlua::Function> {
        super::closures::set_cname(lua, &f, name)?;
        Ok(f)
    };
    let fn_dot = named("Dot", lua.create_function(|lua, args: mlua::MultiValue| {
        let (a, b) = (v3_arg(lua, &args, 0, "Dot")?, v3_arg(lua, &args, 1, "Dot")?);
        Ok((a[0] * b[0] + a[1] * b[1] + a[2] * b[2]) as f64)
    })?)?;
    let fn_cross = named("Cross", lua.create_function(|lua, args: mlua::MultiValue| {
        let (a, b) = (v3_arg(lua, &args, 0, "Cross")?, v3_arg(lua, &args, 1, "Cross")?);
        Ok(v3_cross(a, b))
    })?)?;
    let lerp = |name: &'static str| {
        lua.create_function(move |lua, args: mlua::MultiValue| {
            let (a, b) = (v3_arg(lua, &args, 0, name)?, v3_arg(lua, &args, 1, name)?);
            let t = super::arg_cast::check_number(lua, &args, 2, name)? as f32;
            // Roblox (checked on a server): plain a + (b - a) * t, so t = 1
            // is not exactly b (only the vector library's lerp is).
            let l = |p: f32, q: f32| p + (q - p) * t;
            Ok(Vector::new(l(a[0], b[0]), l(a[1], b[1]), l(a[2], b[2])))
        })
    };
    let fn_lerp = named("Lerp", lerp("Lerp")?)?;
    // Roblox also has a lowercase `lerp` (debug name "lerp"); `dot`, `cross`
    // and the other lowercase names do not exist.
    let fn_lerp_lower = named("lerp", lerp("lerp")?)?;
    let fn_angle = named("Angle", lua.create_function(|lua, args: mlua::MultiValue| {
        if args.len() < 2 {
            return Err(mlua::Error::RuntimeError(format!(
                "Invalid number of arguments: {}, Vector3.Angle expect 2 or 3",
                args.len()
            )));
        }
        let (a, b) = (v3_arg(lua, &args, 0, "Angle")?, v3_arg(lua, &args, 1, "Angle")?);
        // An explicit nil axis is an error; only a missing one is optional.
        let axis = if args.len() >= 3 { Some(v3_arg(lua, &args, 2, "Angle")?) } else { None };
        Ok(angle3(a, b, axis))
    })?)?;
    let fn_fuzzy_eq = named("FuzzyEq", lua.create_function(|lua, args: mlua::MultiValue| {
        let (a, b) = (v3_arg(lua, &args, 0, "FuzzyEq")?, v3_arg(lua, &args, 1, "FuzzyEq")?);
        // Any epsilon is accepted (negative, huge, NaN); a value that is not
        // a number leaves the default.
        let e = super::arg_cast::to_number(lua, args.get(2)).unwrap_or(1e-5).abs() as f32;
        let component = |x: f32, y: f32| x == y || (x - y).abs() <= e * (1.0 + x.abs());
        Ok(component(a[0], b[0]) && component(a[1], b[1]) && component(a[2], b[2]))
    })?)?;
    let extreme = |name: &'static str, maximum: bool| {
        lua.create_function(move |lua, args: mlua::MultiValue| {
            let mut r = v3_arg(lua, &args, 0, name)?;
            for i in 1..args.len() {
                let b = v3_arg(lua, &args, i, name)?;
                for k in 0..3 {
                    // A component is replaced unless it is strictly better,
                    // so a NaN in either operand comes from the argument.
                    let keep = if maximum { b[k] < r[k] } else { b[k] > r[k] };
                    if !keep {
                        r[k] = b[k];
                    }
                }
            }
            Ok(Vector::new(r[0], r[1], r[2]))
        })
    };
    let fn_max = named("Max", extreme("Max", true)?)?;
    let fn_min = named("Min", extreme("Min", false)?)?;
    let unary = |name: &'static str, op: fn(f32) -> f32| {
        lua.create_function(move |lua, args: mlua::MultiValue| {
            let a = v3_arg(lua, &args, 0, name)?;
            Ok(Vector::new(op(a[0]), op(a[1]), op(a[2])))
        })
    };
    let fn_abs = named("Abs", unary("Abs", f32::abs)?)?;
    let fn_floor = named("Floor", unary("Floor", f32::floor)?)?;
    let fn_ceil = named("Ceil", unary("Ceil", f32::ceil)?)?;
    let fn_sign = named("Sign", unary("Sign", |v| if v > 0.0 { 1.0 } else if v < 0.0 { -1.0 } else { 0.0 })?)?;

    // Roblox hands out a fresh function on every index
    // (Vector3.one.Dot ~= Vector3.one.Dot).
    let methods = lua.create_table_with_capacity(0, 13)?;
    for (name, method) in [
        ("Dot", fn_dot), ("Cross", fn_cross), ("Lerp", fn_lerp), ("lerp", fn_lerp_lower),
        ("Angle", fn_angle), ("Abs", fn_abs), ("Floor", fn_floor), ("Ceil", fn_ceil),
        ("Sign", fn_sign), ("Min", fn_min), ("Max", fn_max),
        ("isClose", fn_fuzzy_eq.clone()), ("FuzzyEq", fn_fuzzy_eq),
    ] {
        methods.raw_set(name, method)?;
    }
    methods.set_readonly(true);
    let mt = lua.create_table()?;
    mt.set("__type", "Vector3")?;
    mt.set("__metatable", "The metatable is locked")?;
    let index =
        lua.create_function(move |lua, (v, key): (Vector, Value)| {
            let Value::String(s) = key else {
                return Err(mlua::Error::RuntimeError(format!(
                    "invalid argument #2 (string expected, got {})",
                    super::world::luau_typeof(lua, &key)
                )));
            };
            let bytes = s.as_bytes();
            match &*bytes {
                b"X" | b"x" => Ok(Value::Number(v.x() as f64)),
                b"Y" | b"y" => Ok(Value::Number(v.y() as f64)),
                b"Z" | b"z" => Ok(Value::Number(v.z() as f64)),
                b"Magnitude" | b"magnitude" => {
                    let m = (v.x() * v.x() + v.y() * v.y() + v.z() * v.z()).sqrt();
                    Ok(Value::Number(m as f64))
                }
                b"Unit" | b"unit" => {
                    let inv = 1.0f32 / (v.x() * v.x() + v.y() * v.y() + v.z() * v.z()).sqrt();
                    Ok(Value::Vector(Vector::new(
                        v.x() * inv,
                        v.y() * inv,
                        v.z() * inv,
                    )))
                }
                _ => Err(mlua::Error::RuntimeError(format!(
                    "{} is not a valid member of Vector3",
                    s.to_string_lossy()
                ))),
            }
        })?;
    // Native fast paths around the function above (see vm_closures.cpp).
    let index = unsafe {
        lua.exec_raw::<mlua::Function>((index, methods), |state| rove_vm_wrap_vector_index(state))?
    };
    mt.set("__index", index)?;
    mt.set(
        "__newindex",
        lua.create_function(|lua, (_a, key, _c): (Value, Value, Value)| {
            let key = match &key {
                Value::String(s) => s.to_string_lossy().to_string(),
                Value::Number(_) | Value::Integer(_) => lua.coerce_string(key.clone())?.map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
                other => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "invalid argument #2 (string expected, got {})",
                        super::world::luau_typeof(lua, other)
                    )))
                }
            };
            Err::<(), _>(mlua::Error::RuntimeError(format!("{key} cannot be assigned to")))
        })?,
    )?;
    // A real 0.751 client prints each component as the float widened to a
    // double, the way tostring(number) prints it (Luau's shortest round-trip
    // text): Vector3.new(1/3, 2, 3) is "0.3333333432674408, 2, 3",
    // -Vector3.new(1, 0, 0) is "-1, -0, -0" and Vector3.new(1, 0, 0) / 0 is
    // "inf, nan, nan" (read on a real 0.751 client, 23 Dec 2026). The VM's
    // own number-to-text conversion is that printer.
    mt.set(
        "__tostring",
        lua.create_function(|lua, v: Vector| {
            let mut text = Vec::with_capacity(64);
            for (i, c) in [v.x(), v.y(), v.z()].into_iter().enumerate() {
                if i != 0 {
                    text.extend_from_slice(b", ");
                }
                if let Some(s) = lua.coerce_string(Value::Number(c as f64))? {
                    text.extend_from_slice(&s.as_bytes());
                }
            }
            lua.create_string(text)
        })?,
    )?;
    mt.set_readonly(true);
    lua.set_type_metatable::<Vector>(Some(mt));
    let t = lua.create_table()?;
    // Roblox: Vector3.new("x", {}, true) is 0, 0, 0; numeric strings convert.
    let new = lua.create_function(|lua, args: mlua::MultiValue| {
        use super::arg_cast::component;
        Ok(Vector::new(
            component(lua, &args, 0) as f32,
            component(lua, &args, 1) as f32,
            component(lua, &args, 2) as f32,
        ))
    })?;
    t.set("new", native_vector_wrap(lua, new, rove_vm_wrap_vector3_new)?)?;
    let from_normal_id = lua.create_function(|lua, args: mlua::MultiValue| {
        let face = super::enums::cast_enum_arg(lua, "NormalId", args.front(), 1)?;
        if !(0..6).contains(&face) {
            return Err(mlua::Error::RuntimeError(
                "Enum.NormalId item expected".into(),
            ));
        }
        let axis = face % 3;
        let sign = if face < 3 { 1.0 } else { -1.0 };
        Ok(Vector::new(
            if axis == 0 { sign } else { 0.0 },
            if axis == 1 { sign } else { 0.0 },
            if axis == 2 { sign } else { 0.0 },
        ))
    })?;
    // Vector3.min / Vector3.max over any number of vectors.
    for (name, maximum) in [("min", false), ("max", true)] {
        t.set(
            name,
            lua.create_function(move |lua, args: mlua::MultiValue| {
                let mut value: Option<Vector> = None;
                for (i, item) in args.iter().enumerate() {
                    let Value::Vector(v) = item else {
                        return Err(mlua::Error::RuntimeError(format!(
                            "invalid argument #{} to '{name}' (Vector3 expected, got {})",
                            i + 1,
                            super::world::luau_typeof(lua, item)
                        )));
                    };
                    value = Some(match value {
                        None => *v,
                        Some(acc) => {
                            let pick = |a: f32, b: f32| if maximum { a.max(b) } else { a.min(b) };
                            Vector::new(pick(acc.x(), v.x()), pick(acc.y(), v.y()), pick(acc.z(), v.z()))
                        }
                    });
                }
                value.map(Value::Vector).ok_or_else(|| {
                    mlua::Error::RuntimeError(format!("missing argument #1 to '{name}' (Vector3 expected)"))
                })
            })?,
        )?;
    }
    t.set("FromNormalId", from_normal_id.clone())?;
    t.set("fromNormalId", from_normal_id)?;
    let from_axis = lua.create_function(|lua, args: mlua::MultiValue| {
        match super::enums::cast_enum_arg(lua, "Axis", args.front(), 1)? {
            0 => Ok(Vector::new(1.0, 0.0, 0.0)),
            1 => Ok(Vector::new(0.0, 1.0, 0.0)),
            2 => Ok(Vector::new(0.0, 0.0, 1.0)),
            _ => Err(mlua::Error::RuntimeError("Enum.Axis item expected".into())),
        }
    })?;
    t.set("FromAxis", from_axis.clone())?;
    t.set("fromAxis", from_axis)?;
    for (name, x, y, z) in [
        ("zero", 0., 0., 0.),
        ("one", 1., 1., 1.),
        ("xAxis", 1., 0., 0.),
        ("yAxis", 0., 1., 0.),
        ("zAxis", 0., 0., 1.),
    ] {
        t.set(name, Vector::new(x, y, z))?;
    }
    t.set_readonly(true);
    lua.globals().set("Vector3", t)?;
    Ok(())
}

#[inline]
fn finite_json(n: f64) -> Json {
    if n.is_finite() {
        serde_json::Number::from_f64(n)
            .map(Json::Number)
            .unwrap_or(Json::Null)
    } else {
        let s = if n.is_nan() {
            "nan"
        } else if n.is_sign_positive() {
            "inf"
        } else {
            "-inf"
        };
        let mut m = serde_json::Map::new();
        m.insert("$number".to_owned(), Json::String(s.to_owned()));
        Json::Object(m)
    }
}
#[inline]
fn tagged_field<'a>(v: &'a Json, key: &str) -> Option<&'a Json> {
    let obj = v.as_object()?;
    if obj.len() == 1 {
        obj.iter()
            .next()
            .and_then(|(k, val)| (k == key).then_some(val))
    } else {
        obj.get(key)
    }
}
#[inline]
fn json_num(v: &Json) -> Result<f64> {
    if let Some(n) = v.as_f64() {
        return Ok(n);
    }
    match tagged_field(v, "$number").and_then(Json::as_str) {
        Some("nan") => Ok(f64::NAN),
        Some("inf") => Ok(f64::INFINITY),
        Some("-inf") => Ok(f64::NEG_INFINITY),
        _ => Err(mlua::Error::RuntimeError("numeric value expected".into())),
    }
}
#[inline]
fn array<const N: usize>(v: &Json, key: &str) -> Result<[f64; N]> {
    let a = tagged_field(v, key)
        .and_then(Json::as_array)
        .filter(|a| a.len() == N)
        .ok_or_else(|| mlua::Error::RuntimeError(format!("{key} requires {N} components")))?;
    let mut out = [0.0; N];
    for (slot, x) in out.iter_mut().zip(a) {
        *slot = json_num(x)?;
    }
    Ok(out)
}
fn decode_v2(lua: &Lua, v: &Json) -> Result<Value> {
    let [x, y] = array::<2>(v, "$vector2")?;
    Ok(Value::UserData(lua.create_userdata(Vector2::new(x, y))?))
}
fn encode_v2(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<Vector2>() else {
        return Ok(None);
    };
    let mut m = serde_json::Map::new();
    m.insert(
        "$vector2".to_owned(),
        Json::Array(vec![finite_json(v.x), finite_json(v.y)]),
    );
    Ok(Some(Json::Object(m)))
}
fn decode_color(lua: &Lua, v: &Json) -> Result<Value> {
    // Float32 channels, NaN and the infinities included: a server's
    // Color3.new(0/0, 0, 0) or math.huge channel reaches the script as it
    // was sent, as Color3.new keeps them (color3_ctors.rs).
    let [r, g, b] = array::<3>(v, "$color3")?;
    Ok(Value::UserData(lua.create_userdata(Color3 { r, g, b }.to_f32())?))
}
fn encode_color(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<Color3>() else {
        return Ok(None);
    };
    let mut m = serde_json::Map::new();
    m.insert(
        "$color3".to_owned(),
        Json::Array(vec![finite_json(v.r), finite_json(v.g), finite_json(v.b)]),
    );
    Ok(Some(Json::Object(m)))
}
#[inline]
fn parse_i16_component(item: &Json, what: &str) -> Result<i32> {
    if let Some(i) = item.as_i64() {
        if i < i64::from(i16::MIN) || i > i64::from(i16::MAX) {
            return Err(mlua::Error::RuntimeError(format!(
                "{what} component out of i16 range"
            )));
        }
        return Ok(i as i32);
    }
    if let Some(u) = item.as_u64() {
        if u > i16::MAX as u64 {
            return Err(mlua::Error::RuntimeError(format!(
                "{what} component out of i16 range"
            )));
        }
        return Ok(u as i32);
    }
    if let Some(f) = item
        .as_f64()
        .filter(|f| f.is_finite() && f.fract() == 0.0)
    {
        if f < f64::from(i16::MIN) || f > f64::from(i16::MAX) {
            return Err(mlua::Error::RuntimeError(format!(
                "{what} component out of i16 range"
            )));
        }
        return Ok(f as i32);
    }
    Err(mlua::Error::RuntimeError(format!(
        "{what} component must be an integer"
    )))
}
fn decode_int_dim(lua: &Lua, v: &Json, key: &str, dim: u8) -> Result<Value> {
    let raw = tagged_field(v, key)
        .and_then(Json::as_array)
        .filter(|a| a.len() == dim as usize)
        .ok_or_else(|| mlua::Error::RuntimeError(format!("{key} requires {dim} components")))?;
    let mut vals = [0; 3];
    for (slot, n) in vals.iter_mut().zip(raw) {
        *slot = parse_i16_component(n, key)?;
    }
    let v = IntVec { dim, v: vals };
    if dim == 2 {
        Ok(Value::UserData(lua.create_userdata(Vector2int16(v))?))
    } else {
        Ok(Value::UserData(lua.create_userdata(Vector3int16(v))?))
    }
}
fn decode_i2(lua: &Lua, v: &Json) -> Result<Value> {
    decode_int_dim(lua, v, "$vector2int16", 2)
}
fn decode_i3(lua: &Lua, v: &Json) -> Result<Value> {
    decode_int_dim(lua, v, "$vector3int16", 3)
}
fn encode_i2(u: &AnyUserData) -> Result<Option<Json>> {
    if let Ok(v) = u.borrow::<Vector2int16>() {
        return Ok(Some(json!({"$vector2int16":[v.0.v[0],v.0.v[1]]})));
    }
    Ok(None)
}
fn encode_i3(u: &AnyUserData) -> Result<Option<Json>> {
    if let Ok(v) = u.borrow::<Vector3int16>() {
        return Ok(Some(json!({"$vector3int16":[v.0.v[0],v.0.v[1],v.0.v[2]]})));
    }
    Ok(None)
}
fn decode_region(lua: &Lua, v: &Json) -> Result<Value> {
    let Some([min_json, max_json]) = tagged_field(v, "$region3int16")
        .and_then(Json::as_array)
        .map(Vec::as_slice)
    else {
        return Err(mlua::Error::RuntimeError(
            "$region3int16 requires Min and Max".into(),
        ));
    };
    let read = |a: &Json| -> Result<IntVec> {
        let inner = tagged_field(a, "$vector3int16").unwrap_or(a);
        let Some([x, y, z]) = inner.as_array().map(Vec::as_slice) else {
            return Err(mlua::Error::RuntimeError(
                "region point must have three components".into(),
            ));
        };
        Ok(IntVec {
            dim: 3,
            v: [
                parse_i16_component(x, "$region3int16")?,
                parse_i16_component(y, "$region3int16")?,
                parse_i16_component(z, "$region3int16")?,
            ],
        })
    };
    Ok(Value::UserData(lua.create_userdata(RegionI {
        min: read(min_json)?,
        max: read(max_json)?,
    })?))
}
fn encode_region(u: &AnyUserData) -> Result<Option<Json>> {
    if let Ok(v) = u.borrow::<RegionI>() {
        Ok(Some(json!({"$region3int16":[v.min.v,v.max.v]})))
    } else {
        Ok(None)
    }
}
fn register_numeric_codecs(lua: &Lua) -> Result<()> {
    use super::values::{register_codec, Codec};
    for codec in [
        Codec {
            key: "$vector2",
            type_name: "Vector2",
            decode: decode_v2,
            encode: encode_v2,
        },
        Codec {
            key: "$color3",
            type_name: "Color3",
            decode: decode_color,
            encode: encode_color,
        },
        Codec {
            key: "$vector2int16",
            type_name: "Vector2int16",
            decode: decode_i2,
            encode: encode_i2,
        },
        Codec {
            key: "$vector3int16",
            type_name: "Vector3int16",
            decode: decode_i3,
            encode: encode_i3,
        },
        Codec {
            key: "$region3int16",
            type_name: "Region3int16",
            decode: decode_region,
            encode: encode_region,
        },
    ] {
        register_codec(lua, codec)?;
    }
    Ok(())
}

// Intentionally useful local parity checks; host integration owns the shared
// Luau fixture runner and codec tests.
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn int16_wraps_and_truncates() {
        assert_eq!(narrow(-1.9), -1);
        assert_eq!(narrow(32768.), -32768);
        assert_eq!(narrow(65537.), 1);
        assert_eq!(narrow(f64::NAN), 0);
    }
    #[test]
    fn color_hsv_red_uses_one() {
        assert_eq!(
            Color3 {
                r: 1.,
                g: 0.,
                b: 0.
            }
            .hsv(),
            (1., 1., 1.)
        );
    }
    #[test]
    fn fuzzy_has_relative_f32_tolerance() {
        assert!(fuzzy(10000.0, 10000.5, 0.0001));
    }
    #[test]
    fn vector3_index_and_dual_int16_codecs_avoid_intermediate_wrappers() {
        let lua = Lua::new();
        super::super::enums::install(&lua).unwrap();
        install(&lua).unwrap();
        lua.load(
            r#"
            local z = Vector3.zero.Unit
            assert(z.X ~= z.X and z.Y ~= z.Y and z.Z ~= z.Z)
            local v = Vector3.new(3, 4, 12)
            for _,key in {"Dot","Cross","Lerp","lerp","Angle","Abs","Floor","Ceil","Sign","Min","Max","FuzzyEq","isClose"} do
                assert(type(v[key]) == "function" and v[key] ~= v[key], key)
            end
            assert(v.Dot(v,v) == 169 and v:Dot(v) == 169)
            assert(v:isClose(v) and v:Cross(v) == Vector3.zero)
            assert(not pcall(function() return v.dot end))
            local ok, message = pcall(v.Dot, v, 5)
            assert(not ok and string.find(message, "Vector3 expected", 1, true), tostring(message))
            assert(v.Magnitude == 13 and v.magnitude == 13)
            assert(v.Unit:FuzzyEq(Vector3.new(3/13, 4/13, 12/13)))
            assert(not pcall(function() return v.UnknownField end))
            assert(not pcall(function() return v[1] end))
            assert(tostring(Color3.new(0.25, 0.5, 1)) == "0.25, 0.5, 1")
            "#,
        )
        .exec()
        .unwrap();

        let wrapped_reg = json!({
            "$region3int16": [
                {"$vector3int16": [-10.0, 0, 25]},
                [10, 20.0, 30]
            ]
        });
        let decoded = super::super::values::from_json(&lua, &wrapped_reg).unwrap();
        assert_eq!(
            super::super::values::to_json(&lua, &decoded).unwrap(),
            json!({"$region3int16": [[-10, 0, 25], [10, 20, 30]]})
        );
    }
}
