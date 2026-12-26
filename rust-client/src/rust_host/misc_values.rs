//! Remaining small Roblox value types and spatial query configuration values.
//!
//! This module deliberately keeps the host representation independent of the
//! renderer. Tagged JSON is the boundary used by snapshots and the world query
//! layer.
use super::world::{self, World, WorldRef};
use crate::rust_host::{
    numeric::Vector2,
    values::{self, Codec},
};
use mlua::{
    AnyUserData, Lua, MetaMethod, MultiValue, Result, UserData, UserDataFields, UserDataMethods, Value, Vector,
};
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

fn err(s: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(s.into())
}
fn f32v(n: f64, what: &str) -> Result<f32> {
    if !n.is_finite() || n.abs() > f32::MAX as f64 {
        Err(err(format!("{what} must be a finite float")))
    } else {
        Ok(n as f32)
    }
}
fn push_v3(_lua: &Lua, v: [f32; 3]) -> Value {
    Value::Vector(Vector::new(v[0], v[1], v[2]))
}
/// A float32 component as JSON: non-finite values as `$number` tags (serde
/// would write null), as `values::json_number_tagged` writes them.
fn component_json(value: f32) -> Json {
    values::json_number_tagged(f64::from(value))
}
fn tag_body<'a>(j: &'a Json, tag: &str) -> Result<&'a Json> {
    if j.as_object().is_some_and(|m| m.len() == 1) {
        j.get(tag).ok_or_else(|| err(format!("expected {tag} tag")))
    } else {
        Err(err(format!("expected {tag} tag")))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region3 {
    min: [f32; 3],
    max: [f32; 3],
}
impl UserData for Region3 {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Region3");
        f.add_field_method_get("Size", |_, v| {
            Ok(push_v3_dummy(std::array::from_fn(|i| v.max[i] - v.min[i])))
        });
        f.add_field_method_get("CFrame", |lua, v| {
            let c: mlua::Table = lua.globals().get("CFrame")?;
            let new: mlua::Function = c.get("new")?;
            new.call::<Value>((
                (v.min[0] as f64 + v.max[0] as f64) * 0.5,
                (v.min[1] as f64 + v.max[1] as f64) * 0.5,
                (v.min[2] as f64 + v.max[2] as f64) * 0.5,
            ))
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::NewIndex, |_, _, (k, _): (Value, Value)| {
            Err::<(), _>(err(format!("Region3 values are immutable ({k:?})")))
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            // Roblox prints the CFrame (centre, axis-aligned) then the size.
            let c = |i: usize| super::cframe::roblox_float_text_caps(((v.min[i] + v.max[i]) * 0.5) as f64);
            let s = |i: usize| super::cframe::roblox_float_text_caps((v.max[i] - v.min[i]) as f64);
            Ok(format!(
                "{}, {}, {}, 1, 0, 0, 0, 1, 0, 0, 0, 1; {}, {}, {}",
                c(0), c(1), c(2), s(0), s(1), s(2)
            ))
        });
        // Reflection-bound on Roblox ("Unable to cast double to Region3",
        // "Unable to cast string to float"). Roblox stores a Region3 as a
        // centre and a size, so the corners are re-derived from those
        // before snapping; float32 throughout. Checked on a live server.
        m.add_function("ExpandToGrid", |lua, args: MultiValue| {
            let v = match args.get(0) {
                None | Some(Value::Nil) => return Err(err("Argument 1 missing or nil")),
                Some(Value::UserData(u)) if u.borrow::<Region3>().is_ok() => *u.borrow::<Region3>()?,
                Some(other) => {
                    return Err(err(format!(
                        "Unable to cast {} to Region3",
                        super::arg_cast::cast_source_name(lua, other)
                    )))
                }
            };
            let r = super::arg_cast::reflect_float(lua, &args, 1)?;
            if !(r > 0.0) || r.abs() > f32::MAX {
                return Err(err("Resolution has to be a positive number"));
            }
            let inv = 1.0 / r;
            let mut lo = [0f32; 3];
            let mut hi = [0f32; 3];
            for i in 0..3 {
                let center = (v.min[i] + v.max[i]) * 0.5;
                let size = v.max[i] - v.min[i];
                lo[i] = ((center + size * -0.5) * inv).floor() * r;
                hi[i] = ((size * 0.5 + center) * inv).ceil() * r;
            }
            lua.create_userdata(Self { min: lo, max: hi })
        });
    }
}
fn push_v3_dummy(v: [f32; 3]) -> Vector {
    Vector::new(v[0], v[1], v[2])
}
fn dec_region(lua: &Lua, j: &Json) -> Result<Value> {
    let b = tag_body(j, "$region3")?;
    let a = b
        .as_array()
        .filter(|x| x.len() == 2)
        .ok_or_else(|| err("invalid Region3 component count"))?;
    fn part(j: &Json) -> Result<[f32; 3]> {
        let a = j
            .as_array()
            .filter(|x| x.len() == 3)
            .ok_or_else(|| err("invalid Region3 vector"))?;
        Ok([
            f32v(
                a[0].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
            f32v(
                a[1].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
            f32v(
                a[2].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
        ])
    }
    Ok(Value::UserData(lua.create_userdata(Region3 {
        min: part(&a[0])?,
        max: part(&a[1])?,
    })?))
}
fn enc_region(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<Region3>() else {
        return Ok(None);
    };
    Ok(Some(json!({"$region3":[v.min.map(component_json),v.max.map(component_json)]})))
}
pub fn region_bounds(u: &AnyUserData) -> Option<([f64; 3], [f64; 3])> {
    let v = u.borrow::<Region3>().ok()?;
    Some((v.min.map(f64::from), v.max.map(f64::from)))
}
pub fn region3_bounds(value: &Value) -> Option<([f64; 3], [f64; 3])> {
    let Value::UserData(userdata) = value else {
        return None;
    };
    region_bounds(userdata)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ray {
    pub origin: [f32; 3],
    pub direction: [f32; 3],
}
impl UserData for Ray {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Ray");
        f.add_field_method_get("Origin", |_, v| Ok(push_v3_dummy(v.origin)));
        f.add_field_method_get("Direction", |_, v| Ok(push_v3_dummy(v.direction)));
        // Roblox: direction * (1 / |direction|) in float32, so a zero
        // direction gives NaN rather than an error.
        for name in ["Unit", "unit"] {
            f.add_field_method_get(name, |lua, v| {
                let [x, y, z] = v.direction;
                let inv = 1.0 / ((x * x + y * y) + z * z).sqrt();
                lua.create_userdata(Self {
                    origin: v.origin,
                    direction: [x * inv, y * inv, z * inv],
                })
            });
        }
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
            Err::<(), _>(err("Ray values are immutable"))
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            // Roblox: "{0, 0, 0}, {0, 0, 1}" (Vector3 formatting).
            let f = |x: f32| super::cframe::roblox_float_text_caps(x as f64);
            Ok(format!(
                "{{{}, {}, {}}}, {{{}, {}, {}}}",
                f(v.origin[0]),
                f(v.origin[1]),
                f(v.origin[2]),
                f(v.direction[0]),
                f(v.direction[1]),
                f(v.direction[2])
            ))
        });
        m.add_function("ClosestPoint", |lua, args: MultiValue| {
            let (ray, p) = ray_point_args(lua, &args, "ClosestPoint")?;
            Ok(push_v3(lua, ray.closest_point(p).map(|x| x as f32)))
        });
        m.add_function("Distance", |lua, args: MultiValue| {
            let (ray, p) = ray_point_args(lua, &args, "Distance")?;
            let c = ray.closest_point(p);
            let d: [f64; 3] = std::array::from_fn(|i| c[i] - p[i] as f64);
            Ok((d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt())
        });
    }
}
impl Ray {
    /// Roblox's Ray closest point, in double precision: the origin when the
    /// direction's squared length is zero or within 1e-5 * (len^2 + 1) of
    /// it, else origin + max((p - o).d, 0) / |d|^2 * d. Checked on a live
    /// server (NaN directions give NaN).
    fn closest_point(&self, p: [f32; 3]) -> [f64; 3] {
        let o = self.origin.map(f64::from);
        let d = self.direction.map(f64::from);
        let dd = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
        let a = dd.abs();
        let tolerance = if a + 1.0 == f64::INFINITY { 0.00001 } else { (a + 1.0) * 0.00001 };
        if dd == 0.0 || a <= tolerance {
            return o;
        }
        let along = (p[0] as f64 - o[0]) * d[0] + (p[1] as f64 - o[1]) * d[1] + (p[2] as f64 - o[2]) * d[2];
        let t = along.max(0.0) / dd;
        std::array::from_fn(|i| t * d[i] + o[i])
    }
}
/// A Ray self and a Vector3 argument, both checked like luaL_checkudata.
fn ray_point_args(lua: &Lua, args: &MultiValue, function: &str) -> Result<(Ray, [f32; 3])> {
    let ray = match args.get(0) {
        Some(Value::UserData(u)) if u.borrow::<Ray>().is_ok() => *u.borrow::<Ray>()?,
        _ => return Err(super::arg_cast::type_error(lua, args, 0, function, "Ray")),
    };
    let p = super::arg_cast::check_vector3(lua, args, 1, function)?;
    Ok((ray, p))
}
fn dec_ray(lua: &Lua, j: &Json) -> Result<Value> {
    let b = tag_body(j, "$ray")?;
    let a = b
        .as_array()
        .filter(|x| x.len() == 2)
        .ok_or_else(|| err("invalid Ray"))?;
    fn v(j: &Json) -> Result<[f32; 3]> {
        let x = j
            .as_array()
            .filter(|x| x.len() == 3)
            .ok_or_else(|| err("invalid Ray vector"))?;
        Ok([
            f32v(
                x[0].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
            f32v(
                x[1].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
            f32v(
                x[2].as_f64().ok_or_else(|| err("number expected"))?,
                "component",
            )?,
        ])
    }
    Ok(Value::UserData(lua.create_userdata(Ray {
        origin: v(&a[0])?,
        direction: v(&a[1])?,
    })?))
}
fn enc_ray(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<Ray>() else {
        return Ok(None);
    };
    Ok(Some(json!({"$ray":[v.origin.map(component_json),v.direction.map(component_json)]})))
}

#[derive(Clone, Debug)]
pub struct Font {
    family: String,
    weight: i32,
    style: i32,
    /// The font file a 0.751 client keeps with the value (its CachedFaceId,
    /// sent with it): Font.fromEnum sets "rbxasset://fonts/<file>"
    /// (`sub_1026DDB10`, the file from `sub_1026DC5C0`), a received value
    /// keeps the server's, Font.new, fromName and fromId leave it empty.
    cached_face_id: String,
}
// Equality is Family, Weight and Style, as before the cached face was kept.
impl PartialEq for Font {
    fn eq(&self, other: &Self) -> bool {
        self.family == other.family && self.weight == other.weight && self.style == other.style
    }
}
/// Font.fromEnum's face file for each Enum.Font value (0.751 `off_106BBC508`
/// for 2..=51; Legacy, Arial and any other value read "Arimo-Regular.ttf").
const LEGACY_FONT_FACES: [&str; 52] = [
    "Arimo-Regular.ttf", "Arimo-Regular.ttf", "Arimo-Bold.ttf", "SourceSansPro-Regular.ttf",
    "SourceSansPro-Bold.ttf", "SourceSansPro-Light.ttf", "SourceSansPro-It.ttf",
    "AccanthisADFStd-Regular.otf", "Guru-Regular.otf", "ComicNeue-Angular-Bold.ttf",
    "Inconsolata-Regular.ttf", "HWYGOTH.ttf", "zekton_rg.ttf", "PressStart2P-Regular.ttf",
    "Balthazar-Regular.ttf", "RomanAntique.otf", "SourceSansPro-Semibold.ttf",
    "Montserrat-Regular.ttf", "Montserrat-Medium.ttf", "Montserrat-Bold.ttf",
    "Montserrat-Black.ttf", "AmaticSC-Regular.ttf", "Bangers-Regular.ttf",
    "Creepster-Regular.ttf", "DenkOne-Regular.ttf", "Fondamento-Regular.ttf",
    "FredokaOne-Regular.ttf", "GrenzeGotisch-Regular.ttf", "IndieFlower-Regular.ttf",
    "JosefinSans-Regular.ttf", "Jura-Regular.ttf", "Kalam-Regular.ttf",
    "LuckiestGuy-Regular.ttf", "Merriweather-Regular.ttf", "Michroma-Regular.ttf",
    "Nunito-Regular.ttf", "Oswald-Regular.ttf", "PatrickHand-Regular.ttf",
    "PermanentMarker-Regular.ttf", "Roboto-Regular.ttf", "RobotoCondensed-Regular.ttf",
    "RobotoMono-Regular.ttf", "Sarpanch-Regular.ttf", "SpecialElite-Regular.ttf",
    "TitilliumWeb-Regular.ttf", "Ubuntu-Regular.ttf", "BuilderSans-Regular.otf",
    "BuilderSans-Medium.otf", "BuilderSans-Bold.otf", "BuilderSans-ExtraBold.otf",
    "Arimo-Regular.ttf", "Arimo-Bold.ttf",
];
/// The Enum.Font value whose Font.fromEnum is exactly this Font, its face
/// file included (the remote spy writes such a Font back as Font.fromEnum).
pub(crate) fn font_enum_value(family: &str, weight: f64, style: f64, face: &str) -> Option<i64> {
    LEGACY_FONTS.iter().zip(LEGACY_FONT_FACES).position(|(&(name, w, s), file)| {
        f64::from(w) == weight
            && f64::from(s) == style
            && family.strip_prefix("rbxasset://fonts/families/").and_then(|rest| rest.strip_suffix(".json")) == Some(name)
            && face.strip_prefix("rbxasset://fonts/") == Some(file)
    })
    .map(|n| n as i64)
}
impl UserData for Font {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Font");
        f.add_field_method_get("Family", |_, v| Ok(v.family.clone()));
        f.add_field_method_set("Family", |_, v, s: String| {
            if s.len() > 4096 || s.as_bytes().contains(&0) {
                return Err(err("invalid Font family"));
            }
            v.family = s;
            Ok(())
        });
        f.add_field_method_get("Weight", |lua, v| enum_value(lua, "FontWeight", v.weight));
        f.add_field_method_set("Weight", |lua, v, x: Value| {
            v.weight = read_enum(&lua, x, "FontWeight")?;
            if !(100..=900).contains(&v.weight) || v.weight % 100 != 0 {
                return Err(err("invalid FontWeight"));
            }
            Ok(())
        });
        f.add_field_method_get("Style", |lua, v| enum_value(lua, "FontStyle", v.style));
        f.add_field_method_set("Style", |lua, v, x: Value| {
            v.style = read_enum(&lua, x, "FontStyle")?;
            if !(0..=1).contains(&v.style) {
                return Err(err("invalid FontStyle"));
            }
            Ok(())
        });
        f.add_field_method_get("Bold", |_, v| Ok(v.weight >= 600));
        f.add_field_method_set("Bold", |_, v, b: bool| {
            v.weight = if b { 700 } else { 400 };
            Ok(())
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::Index, |_, _, key: Value| -> Result<Value> {
            let key = match &key {
                Value::String(s) => s.to_string_lossy().to_string(),
                other => format!("{other:?}"),
            };
            Err(err(format!("'{key}' is not a valid member of Font")))
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            let weight = match v.weight {
                100 => "Thin".to_owned(), 200 => "ExtraLight".to_owned(), 300 => "Light".to_owned(),
                400 => "Regular".to_owned(), 500 => "Medium".to_owned(), 600 => "SemiBold".to_owned(),
                700 => "Bold".to_owned(), 800 => "ExtraBold".to_owned(), 900 => "Heavy".to_owned(),
                other => other.to_string(),
            };
            let style = if v.style == 1 { "Italic" } else { "Normal" };
            Ok(format!(
                "Font {{ Family = {}, Weight = {}, Style = {} }}",
                v.family, weight, style
            ))
        });
    }
}
pub(crate) const LEGACY_FONTS: &[(&str, i32, i32)] = &[
    ("LegacyArial", 400, 0),
    ("Arial", 400, 0),
    ("Arial", 700, 0),
    ("SourceSansPro", 400, 0),
    ("SourceSansPro", 700, 0),
    ("SourceSansPro", 300, 0),
    ("SourceSansPro", 400, 1),
    ("AccanthisADFStd", 400, 0),
    ("Guru", 400, 0),
    ("ComicNeueAngular", 400, 0),
    ("Inconsolata", 400, 0),
    ("HighwayGothic", 400, 0),
    ("Zekton", 400, 0),
    ("PressStart2P", 400, 0),
    ("Balthazar", 400, 0),
    ("RomanAntique", 400, 0),
    ("SourceSansPro", 600, 0),
    ("GothamSSm", 400, 0),
    ("GothamSSm", 500, 0),
    ("GothamSSm", 700, 0),
    ("GothamSSm", 900, 0),
    ("AmaticSC", 400, 0),
    ("Bangers", 400, 0),
    ("Creepster", 400, 0),
    ("DenkOne", 400, 0),
    ("Fondamento", 400, 0),
    ("FredokaOne", 400, 0),
    ("GrenzeGotisch", 400, 0),
    ("IndieFlower", 400, 0),
    ("JosefinSans", 400, 0),
    ("Jura", 400, 0),
    ("Kalam", 400, 0),
    ("LuckiestGuy", 400, 0),
    ("Merriweather", 400, 0),
    ("Michroma", 400, 0),
    ("Nunito", 400, 0),
    ("Oswald", 400, 0),
    ("PatrickHand", 400, 0),
    ("PermanentMarker", 400, 0),
    ("Roboto", 400, 0),
    ("RobotoCondensed", 400, 0),
    ("RobotoMono", 400, 0),
    ("Sarpanch", 400, 0),
    ("SpecialElite", 400, 0),
    ("TitilliumWeb", 400, 0),
    ("Ubuntu", 400, 0),
    ("BuilderSans", 400, 0),
    ("BuilderSans", 500, 0),
    ("BuilderSans", 700, 0),
    ("BuilderSans", 800, 0),
    ("Arimo", 400, 0),
    ("Arimo", 700, 0),
];
fn enum_value(lua: &Lua, ty: &str, n: i32) -> Result<Value> {
    values::from_json(lua, &json!({"$enum":{"type":ty,"value":n}}))
}
fn read_enum(_lua: &Lua, v: Value, ty: &str) -> Result<i32> {
    let Value::UserData(item) = v else {
        return Err(err(format!("Enum.{ty} item expected")));
    };
    if !super::enums::enum_item_matches(&item, ty)? {
        return Err(err(format!("Enum.{ty} item expected")));
    }
    super::enums::enum_item_value(&item)
}
fn dec_font(lua: &Lua, j: &Json) -> Result<Value> {
    let b = tag_body(j, "$font")?;
    let family = b
        .get("family")
        .and_then(Json::as_str)
        .ok_or_else(|| err("invalid Font family"))?;
    let weight = b
        .get("weight")
        .and_then(Json::as_i64)
        .ok_or_else(|| err("invalid Font weight"))? as i32;
    let style = b
        .get("style")
        .and_then(Json::as_i64)
        .ok_or_else(|| err("invalid Font style"))? as i32;
    if family.len() > 4096
        || family.as_bytes().contains(&0)
        || !(100..=900).contains(&weight)
        || weight % 100 != 0
        || !(0..=1).contains(&style)
    {
        return Err(err("invalid Font components"));
    }
    let cached_face_id = match b.get("cached_face_id") {
        None | Some(Json::Null) => String::new(),
        Some(Json::String(face)) if face.len() <= 4096 => face.clone(),
        Some(_) => return Err(err("invalid Font cached_face_id")),
    };
    Ok(Value::UserData(lua.create_userdata(Font {
        family: family.into(),
        weight,
        style,
        cached_face_id,
    })?))
}
fn enc_font(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<Font>() else {
        return Ok(None);
    };
    if v.cached_face_id.is_empty() {
        return Ok(Some(json!({"$font":{"family":v.family,"weight":v.weight,"style":v.style}})));
    }
    Ok(Some(json!({"$font":{
        "family":v.family,"weight":v.weight,"style":v.style,"cached_face_id":v.cached_face_id
    }})))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirectionSet {
    bits: u8,
    axes: bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AxesValue(DirectionSet);
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FacesValue(DirectionSet);
macro_rules! impl_direction_userdata {
    ($wrapper:ident,$name:literal,$is_axes:expr) => {
        impl UserData for $wrapper {
            fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
                f.add_meta_field("__type", $name);
                for (field, index, axes_only) in [
                    ("X", 0, true),
                    ("Y", 1, true),
                    ("Z", 2, true),
                    ("Right", 0, false),
                    ("Top", 1, false),
                    ("Back", 2, false),
                    ("Left", 3, false),
                    ("Bottom", 4, false),
                    ("Front", 5, false),
                ] {
                    f.add_field_method_get(field, move |_, v| {
                        if axes_only && !$is_axes {
                            return Err(err("unknown direction-set member"));
                        }
                        let bit = if $is_axes { index % 3 } else { index };
                        Ok(v.0.bits & (1 << bit) != 0)
                    });
                }
            }
            fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
                m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
                    Err::<(), _>(err("Axes and Faces are immutable"))
                });
                m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
                    Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
                });
                m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
                    let names = if $is_axes {
                        ["X", "Y", "Z", "", "", ""]
                    } else {
                        ["Right", "Top", "Back", "Left", "Bottom", "Front"]
                    };
                    let count = if $is_axes { 3 } else { 6 };
                    Ok((0..count)
                        .filter(|i| v.0.bits & (1 << i) != 0)
                        .map(|i| names[i])
                        .collect::<Vec<_>>()
                        .join(", "))
                });
            }
        }
    };
}
impl_direction_userdata!(AxesValue, "Axes", true);
impl_direction_userdata!(FacesValue, "Faces", false);

#[derive(Clone, Debug)]
pub struct CellId {
    is_nil: bool,
    location: [f32; 3],
}
impl UserData for CellId {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "CellId");
        f.add_field_method_get("IsNil", |_, v| Ok(v.is_nil));
        f.add_field_method_get("Location", |_, v| {
            Ok(Vector::new(v.location[0], v.location[1], v.location[2]))
        });
        f.add_field_method_get("TerrainPart", |_, _| Ok(Value::Nil));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
            Err::<(), _>(err("CellId is read-only"))
        });
    }
}
fn dec_cell(lua: &Lua, j: &Json) -> Result<Value> {
    let b = tag_body(j, "$cell_id")?;
    let a = b
        .get("location")
        .and_then(Json::as_array)
        .filter(|v| v.len() == 3)
        .ok_or_else(|| err("invalid CellId location"))?;
    let mut loc = [0.; 3];
    for i in 0..3 {
        loc[i] = f32v(
            a[i].as_f64()
                .ok_or_else(|| err("invalid CellId location"))?,
            "location",
        )?
    }
    Ok(Value::UserData(
        lua.create_userdata(CellId {
            is_nil: b
                .get("is_nil")
                .and_then(Json::as_bool)
                .ok_or_else(|| err("invalid CellId"))?,
            location: loc,
        })?,
    ))
}
fn enc_cell(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<CellId>() else {
        return Ok(None);
    };
    Ok(Some(
        json!({"$cell_id":{"is_nil":v.is_nil,"location":v.location,"terrain_part":null}}),
    ))
}

#[derive(Clone, Debug)]
struct PluginDrag {
    fields: [Vec<u8>; 5],
    hotspot: [f32; 2],
}
impl UserData for PluginDrag {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "PluginDrag");
        for (i, name) in ["Sender", "MimeType", "Data", "MouseIcon", "DragIcon"]
            .iter()
            .enumerate()
        {
            f.add_field_method_get(*name, move |lua, v| {
                Ok(Value::String(lua.create_string(&v.fields[i])?))
            });
        }
        f.add_field_method_get("HotSpot", |lua, v| {
            lua.create_userdata(Vector2 {
                x: v.hotspot[0] as f64,
                y: v.hotspot[1] as f64,
            })
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::NewIndex, |_, _, (key, _): (String, Value)| {
            Err::<(), _>(err(format!("{key} member of PluginDrag is read-only")))
        });
    }
}
fn encode_bytes(b: &[u8]) -> Json {
    if let Ok(s) = std::str::from_utf8(b) {
        json!(s)
    } else {
        json!({"$bytes_hex":hex(b)})
    }
}
fn decode_bytes(j: &Json) -> Result<Vec<u8>> {
    if let Some(s) = j.as_str() {
        Ok(s.as_bytes().to_vec())
    } else {
        decode_hex(
            j.get("$bytes_hex")
                .and_then(Json::as_str)
                .ok_or_else(|| err("invalid encoded byte string"))?,
        )
    }
}
fn dec_plugin_drag(lua: &Lua, j: &Json) -> Result<Value> {
    let b = tag_body(j, "$plugin_drag")?;
    if b.as_object().map_or(0, |m| m.len()) != 6 {
        return Err(err("invalid PluginDrag fields"));
    }
    let names = ["sender", "mime_type", "data", "mouse_icon", "drag_icon"];
    let mut fields: [Vec<u8>; 5] = std::array::from_fn(|_| vec![]);
    for (i, k) in names.iter().enumerate() {
        fields[i] = decode_bytes(b.get(*k).ok_or_else(|| err("missing PluginDrag field"))?)?;
    }
    let spot = b["hot_spot"]
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(|| err("invalid PluginDrag HotSpot"))?;
    let mut hotspot = [0.; 2];
    for i in 0..2 {
        hotspot[i] = json_float(&spot[i])? as f32
    }
    Ok(Value::UserData(
        lua.create_userdata(PluginDrag { fields, hotspot })?,
    ))
}
fn json_float(j: &Json) -> Result<f64> {
    if let Some(n) = j.as_f64() {
        Ok(n)
    } else {
        match j.get("$number").and_then(Json::as_str) {
            Some("nan") => Ok(f64::NAN),
            Some("inf") => Ok(f64::INFINITY),
            Some("-inf") => Ok(f64::NEG_INFINITY),
            _ => Err(err("number expected")),
        }
    }
}
fn num_json(n: f32) -> Json {
    if n.is_nan() {
        json!({"$number":"nan"})
    } else if n == f32::INFINITY {
        json!({"$number":"inf"})
    } else if n == f32::NEG_INFINITY {
        json!({"$number":"-inf"})
    } else {
        json!(n)
    }
}
fn enc_plugin_drag(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<PluginDrag>() else {
        return Ok(None);
    };
    Ok(Some(
        json!({"$plugin_drag":{"sender":encode_bytes(&v.fields[0]),"mime_type":encode_bytes(&v.fields[1]),"data":encode_bytes(&v.fields[2]),"mouse_icon":encode_bytes(&v.fields[3]),"drag_icon":encode_bytes(&v.fields[4]),"hot_spot":[num_json(v.hotspot[0]),num_json(v.hotspot[1])]}}),
    ))
}
fn install_plugin_drag(lua: &Lua) -> Result<()> {
    let t = lua.create_table()?;
    t.set(
        "new",
        lua.create_function(|lua, args: mlua::Variadic<Value>| {
            let mut fields: [Vec<u8>; 5] = std::array::from_fn(|_| vec![]);
            for (i, v) in args.iter().take(5).enumerate() {
                let Value::String(s) = v else {
                    return Err(err(format!(
                        "PluginDrag.new argument {} must be a string/ContentId",
                        i + 1
                    )));
                };
                fields[i] = s.as_bytes().to_vec()
            }
            let hotspot = if args.len() >= 6 {
                let Value::UserData(d) = &args[5] else {
                    return Err(err(
                        "PluginDrag.new sixth arg should be a Vector2 for HotSpot",
                    ));
                };
                let v = d
                    .borrow::<Vector2>()
                    .map_err(|_| err("PluginDrag.new sixth arg should be a Vector2 for HotSpot"))?;
                [v.x as f32, v.y as f32]
            } else {
                [0., 0.]
            };
            lua.create_userdata(PluginDrag { fields, hotspot })
        })?,
    )?;
    lua.globals().set("PluginDrag", t)?;
    values::register_codec(
        lua,
        Codec {
            key: "$plugin_drag",
            type_name: "PluginDrag",
            decode: dec_plugin_drag,
            encode: enc_plugin_drag,
        },
    )
}

#[derive(Clone, Debug)]
struct Content {
    kind: i32,
    uri: Vec<u8>,
    object: Option<String>,
    editable: Option<super::editable::Object>,
    world: Weak<RefCell<World>>,
}
pub(super) fn content_uri(lua: &Lua, value: Option<&Value>) -> Result<Option<mlua::LuaString>> {
    let Some(Value::UserData(u)) = value else { return Ok(None) };
    let content = u.borrow::<Content>().map_err(|_| err("Content expected"))?;
    (content.kind == 1).then(|| lua.create_string(&content.uri)).transpose()
}

pub(super) fn local_asset(value: Option<&Value>, ctx: &WorldRef) -> Result<super::editable::Object> {
    let Some(Value::UserData(u)) = value else { return Err(err("Content expected")) };
    let content = u.borrow::<Content>().map_err(|_| err("Content expected"))?;
    if !content.world.ptr_eq(&Rc::downgrade(ctx)) {
        return Err(err("Content is not available in this world"));
    }
    content.editable.clone().ok_or_else(|| err("Local editable object required; external content is unavailable"))
}
impl UserData for Content {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "Content");
        f.add_field_method_get("SourceType", |lua, v| {
            enum_value(lua, "ContentSourceType", v.kind)
        });
        f.add_field_method_get("Uri", |lua, v| {
            if v.kind == 1 {
                Ok(Value::String(lua.create_string(&v.uri)?))
            } else {
                Ok(Value::Nil)
            }
        });
        f.add_field_method_get("Object", |lua, v| {
            if v.kind == 3 {
                return Ok(Value::Nil);
            }
            if let Some(asset) = &v.editable {
                return asset.value(lua);
            }
            if v.kind == 2 {
                if let (Some(w), Some(id)) = (v.world.upgrade(), v.object.as_ref()) {
                    world::instance(&lua, &w, id)
                } else {
                    Ok(Value::Nil)
                }
            } else {
                Ok(Value::Nil)
            }
        });
        f.add_field_method_get("Opaque", |_, _| Ok(Value::Nil));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
            Err::<(), _>(err("Content values are immutable"))
        });
        // Roblox (checked): `Content{SourceType=None}`, `Content{SourceType=Uri,
        // Uri=rbxassetid://1}`, `Content{SourceType=Object, Object=EditableImage}`.
        m.add_meta_method(MetaMethod::ToString, |lua, v, ()| {
            let mut text = b"Content{SourceType=".to_vec();
            match v.kind {
                1 => {
                    text.extend_from_slice(b"Uri, Uri=");
                    text.extend_from_slice(&v.uri);
                }
                2 => {
                    text.extend_from_slice(b"Object, Object=");
                    let name = match (v.world.upgrade(), v.object.as_ref()) {
                        _ if v.editable.is_some() => v.editable.as_ref().map(|o| o.class().to_owned()),
                        (Some(w), Some(id)) => w.borrow().nodes.get(id).map(|node| node.name.clone()),
                        _ => None,
                    };
                    text.extend_from_slice(name.unwrap_or_default().as_bytes());
                }
                3 => text.extend_from_slice(b"Opaque"),
                _ => text.extend_from_slice(b"None"),
            }
            text.push(b'}');
            lua.create_string(&text)
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>()
                .map(|b| {
                    a.kind == b.kind
                        && a.uri == b.uri
                        && a.object == b.object
                        && a.editable == b.editable
                        && (a.kind != 2 || Weak::ptr_eq(&a.world, &b.world))
                })
                .unwrap_or(false))
        });
    }
}
fn decode_hex(s: &str) -> Result<Vec<u8>> {
    if s.len() % 2 != 0 || s.len() > 2 * 1024 * 1024 {
        return Err(err("invalid hex bytes"));
    }
    let mut b = Vec::with_capacity(s.len() / 2);
    for p in s.as_bytes().chunks_exact(2) {
        let h = (p[0] as char)
            .to_digit(16)
            .ok_or_else(|| err("invalid hex bytes"))?;
        let l = (p[1] as char)
            .to_digit(16)
            .ok_or_else(|| err("invalid hex bytes"))?;
        b.push(((h << 4) | l) as u8)
    }
    Ok(b)
}
fn hex(b: &[u8]) -> String {
    const D: &[u8] = b"0123456789abcdef";
    let mut s = String::with_capacity(2 * b.len());
    for x in b {
        s.push(D[(x >> 4) as usize] as char);
        s.push(D[(x & 15) as usize] as char)
    }
    s
}
fn dec_content(lua: &Lua, j: &Json, ctx: &WorldRef) -> Result<Value> {
    let b = tag_body(j, "$content")?;
    let k = b
        .get("source_type")
        .and_then(Json::as_i64)
        .ok_or_else(|| err("invalid Content source"))? as i32;
    let v = match k {
        0 if b.as_object().is_some_and(|m| m.len() == 1) => Content {
            editable: None,
            kind: 0,
            uri: vec![],
            object: None,
            world: Rc::downgrade(ctx),
        },
        1 if b.as_object().is_some_and(|m| m.len() == 2) => {
            let uri = decode_hex(
                b.get("uri_hex")
                    .and_then(Json::as_str)
                    .ok_or_else(|| err("missing Content uri"))?,
            )?;
            if uri.is_empty() {
                return Err(err("invalid empty Content URI"));
            }
            Content {
                kind: 1,
                editable: None,
                uri,
                object: None,
                world: Rc::downgrade(ctx),
            }
        }
        2 | 3 if b.as_object().is_some_and(|m| m.len() == 2) => {
            let id = b
                .get("object_id")
                .and_then(Json::as_str)
                .ok_or_else(|| err("missing Content object id"))?;
            let editable = ctx.borrow().assets.find(id);
            if editable.is_none() && (k == 3 || !ctx.borrow().nodes.contains_key(id)) {
                return Err(err("Content object is unavailable"));
            }
            Content {
                kind: k,
                editable,
                uri: vec![],
                object: Some(id.into()),
                world: Rc::downgrade(ctx),
            }
        }
        _ => return Err(err("invalid Content value")),
    };
    Ok(Value::UserData(lua.create_userdata(v)?))
}
pub(super) fn enc_content(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<Content>() else {
        return Ok(None);
    };
    let mut b = json!({"source_type":v.kind});
    if v.kind == 1 {
        b["uri_hex"] = json!(hex(&v.uri))
    }
    if matches!(v.kind, 2 | 3) {
        b["object_id"] = json!(v.object)
    }
    Ok(Some(json!({"$content":b})))
}

#[derive(Clone, Debug, PartialEq)]
struct Catalog {
    search_keyword: Vec<u8>,
    min_price: f64,
    max_price: f64,
    sort_type: i32,
    sort_aggregation: i32,
    category_filter: i32,
    sales_type_filter: i32,
    bundle_types: Vec<i32>,
    asset_types: Vec<i32>,
    include_off_sale: bool,
    creator_name: Vec<u8>,
    creator_type: i32,
    creator_id: f64,
    limit: i32,
}
impl Default for Catalog {
    fn default() -> Self {
        Self {
            search_keyword: Vec::new(),
            min_price: 0.0,
            max_price: i32::MAX as f64,
            sort_type: 1,
            sort_aggregation: 6,
            category_filter: 1,
            sales_type_filter: 1,
            bundle_types: Vec::new(),
            asset_types: Vec::new(),
            include_off_sale: false,
            creator_name: Vec::new(),
            creator_type: 2,
            creator_id: 0.0,
            limit: 30,
        }
    }
}
const CAT_FIELDS: &[&str] = &[
    "SearchKeyword",
    "MinPrice",
    "MaxPrice",
    "SortType",
    "SortAggregation",
    "CategoryFilter",
    "SalesTypeFilter",
    "BundleTypes",
    "AssetTypes",
    "IncludeOffSale",
    "CreatorName",
    "CreatorType",
    "CreatorId",
    "Limit",
];
fn enum_list_table(lua: &Lua, ty: &str, items: &[i32]) -> Result<mlua::Table> {
    let t = lua.create_table_with_capacity(items.len(), 0)?;
    for (i, &n) in items.iter().enumerate() {
        t.raw_set(i + 1, enum_value(lua, ty, n)?)?;
    }
    t.set_readonly(true);
    Ok(t)
}
fn parse_dense_index(k: Value, max_len: usize, err_msg: &str) -> Result<usize> {
    match k {
        Value::Integer(i) if i >= 1 && (i as usize) <= max_len => Ok(i as usize),
        Value::Number(n)
            if n.is_finite() && n.fract() == 0.0 && n >= 1.0 && n <= max_len as f64 =>
        {
            Ok(n as usize)
        }
        _ => Err(err(err_msg)),
    }
}
fn parse_enum_array(lua: &Lua, value: Value, ty: &str) -> Result<Vec<i32>> {
    let Value::Table(t) = value else {
        return Err(err("enum array expected"));
    };
    let mut pairs = Vec::new();
    for pair in t.pairs::<Value, Value>() {
        let (k, x) = pair?;
        let idx = parse_dense_index(k, 4096, "dense enum array expected")?;
        if pairs.len() >= 4096 {
            return Err(err("dense enum array expected"));
        }
        pairs.push((idx, read_enum(lua, x, ty)?));
    }
    pairs.sort_unstable_by_key(|x| x.0);
    if pairs.iter().enumerate().any(|(i, x)| x.0 != i + 1) {
        return Err(err("dense enum array expected"));
    }
    Ok(pairs.into_iter().map(|x| x.1).collect())
}
fn finite_lua_number(value: Value, what: &str) -> Result<f64> {
    let n = match value {
        Value::Number(n) => n,
        Value::Integer(n) => n as f64,
        _ => return Err(err(format!("{what} expects a number"))),
    };
    if !n.is_finite() {
        return Err(err(format!("{what} must be finite")));
    }
    Ok(n)
}
fn catalog_num_json(n: f64) -> Json {
    if n.fract() == 0.0 && n >= i64::MIN as f64 && n < 9_223_372_036_854_775_808.0 {
        json!(n as i64)
    } else {
        json!(n)
    }
}
impl UserData for Catalog {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "CatalogSearchParams");
        f.add_field_method_get("SearchKeyword", |lua, v| {
            Ok(Value::String(lua.create_string(&v.search_keyword)?))
        });
        f.add_field_method_get("MinPrice", |_, v| Ok(v.min_price));
        f.add_field_method_get("MaxPrice", |_, v| Ok(v.max_price));
        f.add_field_method_get("SortType", |lua, v| {
            enum_value(lua, "CatalogSortType", v.sort_type)
        });
        f.add_field_method_get("SortAggregation", |lua, v| {
            enum_value(lua, "CatalogSortAggregation", v.sort_aggregation)
        });
        f.add_field_method_get("CategoryFilter", |lua, v| {
            enum_value(lua, "CatalogCategoryFilter", v.category_filter)
        });
        f.add_field_method_get("SalesTypeFilter", |lua, v| {
            enum_value(lua, "SalesTypeFilter", v.sales_type_filter)
        });
        f.add_field_method_get("BundleTypes", |lua, v| {
            enum_list_table(lua, "BundleType", &v.bundle_types)
        });
        f.add_field_method_get("AssetTypes", |lua, v| {
            enum_list_table(lua, "AvatarAssetType", &v.asset_types)
        });
        f.add_field_method_get("IncludeOffSale", |_, v| Ok(v.include_off_sale));
        f.add_field_method_get("CreatorName", |lua, v| {
            Ok(Value::String(lua.create_string(&v.creator_name)?))
        });
        f.add_field_method_get("CreatorType", |lua, v| {
            enum_value(lua, "CreatorTypeFilter", v.creator_type)
        });
        f.add_field_method_get("CreatorId", |_, v| Ok(v.creator_id));
        f.add_field_method_get("Limit", |_, v| Ok(v.limit));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::Index, |_, _, key: Value| -> Result<Value> {
            // Roblox's message (checked): "'Bogus' is not a valid member of CatalogSearchParams".
            let key = match key {
                Value::String(key) => key.to_string_lossy().to_string(),
                Value::Integer(n) => n.to_string(),
                Value::Number(n) => n.to_string(),
                _ => return Err(err("unknown CatalogSearchParams member")),
            };
            Err(err(format!("'{key}' is not a valid member of CatalogSearchParams")))
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        // Roblox's text (checked on a server for the defaults): enum names,
        // no prices or creator id.
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            let name = |kind: &str, value: i32| {
                super::enums::catalog_items(kind)
                    .and_then(|items| items.into_iter().find(|(_, n)| *n == value))
                    .map(|(name, _)| name)
                    .unwrap_or_else(|| value.to_string())
            };
            let names = |kind: &str, values: &[i32]| {
                values.iter().map(|value| name(kind, *value)).collect::<Vec<_>>().join(", ")
            };
            Ok(format!(
                "CatalogSearchParams{{SearchKeyword={}, CategoryFilter={}, SortType={}, SortAggregation={}, SalesTypeFilter={}, CreatorName={}, Limit={}, CreatorType={}, BundleTypes={}, AssetTypes={}, IncludeOffSale={}}}",
                String::from_utf8_lossy(&v.search_keyword),
                name("CatalogCategoryFilter", v.category_filter),
                name("CatalogSortType", v.sort_type),
                name("CatalogSortAggregation", v.sort_aggregation),
                name("SalesTypeFilter", v.sales_type_filter),
                String::from_utf8_lossy(&v.creator_name),
                v.limit,
                name("CreatorTypeFilter", v.creator_type),
                names("BundleType", &v.bundle_types),
                names("AvatarAssetType", &v.asset_types),
                v.include_off_sale,
            ))
        });
        m.add_meta_method_mut(
            MetaMethod::NewIndex,
            |lua, v, (key, value): (Value, Value)| {
                let Value::String(key_str) = key else {
                    return Err(err("unknown CatalogSearchParams member"));
                };
                let key = key_str
                    .to_str()
                    .map_err(|_| err("unknown CatalogSearchParams member"))?;
                match &*key {
                    "SearchKeyword" => {
                        let Value::String(text) = value else {
                            return Err(err("string expected"));
                        };
                        let b = text.as_bytes();
                        if b.len() > 1024 * 1024 {
                            return Err(err("catalog string exceeds host limit"));
                        }
                        v.search_keyword = b.to_vec();
                    }
                    "CreatorName" => {
                        let Value::String(text) = value else {
                            return Err(err("string expected"));
                        };
                        let b = text.as_bytes();
                        if b.len() > 1024 * 1024 {
                            return Err(err("catalog string exceeds host limit"));
                        }
                        v.creator_name = b.to_vec();
                    }
                    "IncludeOffSale" => {
                        let Value::Boolean(x) = value else {
                            return Err(err("boolean expected"));
                        };
                        v.include_off_sale = x;
                    }
                    "MinPrice" => v.min_price = finite_lua_number(value, "MinPrice")?,
                    "MaxPrice" => v.max_price = finite_lua_number(value, "MaxPrice")?,
                    "CreatorId" => v.creator_id = finite_lua_number(value, "CreatorId")?,
                    "Limit" => {
                        let n = finite_lua_number(value, "Limit")?;
                        if ![10., 28., 30., 60., 120.].contains(&n) {
                            return Err(err("Limit must be 10, 28, 30, 60, or 120"));
                        }
                        v.limit = n as i32;
                    }
                    "SortType" => v.sort_type = read_enum(lua, value, "CatalogSortType")?,
                    "SortAggregation" => {
                        v.sort_aggregation = read_enum(lua, value, "CatalogSortAggregation")?
                    }
                    "CategoryFilter" => {
                        v.category_filter = read_enum(lua, value, "CatalogCategoryFilter")?
                    }
                    "SalesTypeFilter" => {
                        v.sales_type_filter = read_enum(lua, value, "SalesTypeFilter")?
                    }
                    "CreatorType" => {
                        v.creator_type = read_enum(lua, value, "CreatorTypeFilter")?
                    }
                    "BundleTypes" => v.bundle_types = parse_enum_array(lua, value, "BundleType")?,
                    "AssetTypes" => {
                        v.asset_types = parse_enum_array(lua, value, "AvatarAssetType")?
                    }
                    _ => return Err(err("unknown CatalogSearchParams member")),
                }
                Ok(())
            },
        );
    }
}
fn dec_catalog_str(item: &Json) -> Result<Vec<u8>> {
    let Some(obj) = item.as_object().filter(|m| m.len() == 1) else {
        return Err(err("invalid catalog string"));
    };
    let h = obj
        .get("hex")
        .and_then(Json::as_str)
        .ok_or_else(|| err("invalid catalog string"))?;
    decode_hex(h)
}
fn dec_catalog_num(item: &Json) -> Result<f64> {
    let n = item.as_f64().ok_or_else(|| err("invalid catalog number"))?;
    if !n.is_finite() {
        return Err(err("invalid catalog number"));
    }
    Ok(n)
}
fn dec_catalog_enum(lua: &Lua, item: &Json, ty: &str) -> Result<i32> {
    let n = item
        .as_i64()
        .filter(|&n| (i32::MIN as i64..=i32::MAX as i64).contains(&n))
        .ok_or_else(|| err("invalid catalog enum value"))? as i32;
    let _ = enum_value(lua, ty, n)?;
    Ok(n)
}
fn dec_catalog_enum_list(lua: &Lua, item: &Json, ty: &str) -> Result<Vec<i32>> {
    let a = item
        .as_array()
        .filter(|a| a.len() <= 4096)
        .ok_or_else(|| err("invalid catalog enum array"))?;
    a.iter().map(|n| dec_catalog_enum(lua, n, ty)).collect()
}
fn dec_catalog(lua: &Lua, j: &Json) -> Result<Value> {
    let b = tag_body(j, "$catalog_search_params")?;
    if b.as_object().map_or(0, |m| m.len()) != CAT_FIELDS.len() {
        return Err(err("invalid CatalogSearchParams fields"));
    }
    for &k in CAT_FIELDS {
        if b.get(k).is_none() {
            return Err(err("missing CatalogSearchParams field"));
        }
    }
    let limit = dec_catalog_num(&b["Limit"])?;
    if ![10., 28., 30., 60., 120.].contains(&limit) {
        return Err(err("invalid catalog number"));
    }
    let catalog = Catalog {
        search_keyword: dec_catalog_str(&b["SearchKeyword"])?,
        min_price: dec_catalog_num(&b["MinPrice"])?,
        max_price: dec_catalog_num(&b["MaxPrice"])?,
        sort_type: dec_catalog_enum(lua, &b["SortType"], "CatalogSortType")?,
        sort_aggregation: dec_catalog_enum(lua, &b["SortAggregation"], "CatalogSortAggregation")?,
        category_filter: dec_catalog_enum(lua, &b["CategoryFilter"], "CatalogCategoryFilter")?,
        sales_type_filter: dec_catalog_enum(lua, &b["SalesTypeFilter"], "SalesTypeFilter")?,
        bundle_types: dec_catalog_enum_list(lua, &b["BundleTypes"], "BundleType")?,
        asset_types: dec_catalog_enum_list(lua, &b["AssetTypes"], "AvatarAssetType")?,
        include_off_sale: b["IncludeOffSale"]
            .as_bool()
            .ok_or_else(|| err("invalid catalog boolean"))?,
        creator_name: dec_catalog_str(&b["CreatorName"])?,
        creator_type: dec_catalog_enum(lua, &b["CreatorType"], "CreatorTypeFilter")?,
        creator_id: dec_catalog_num(&b["CreatorId"])?,
        limit: limit as i32,
    };
    Ok(Value::UserData(lua.create_userdata(catalog)?))
}
fn enc_catalog(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<Catalog>() else {
        return Ok(None);
    };
    Ok(Some(json!({
        "$catalog_search_params": {
            "SearchKeyword": {"hex": hex(&v.search_keyword)},
            "MinPrice": catalog_num_json(v.min_price),
            "MaxPrice": catalog_num_json(v.max_price),
            "SortType": v.sort_type,
            "SortAggregation": v.sort_aggregation,
            "CategoryFilter": v.category_filter,
            "SalesTypeFilter": v.sales_type_filter,
            "BundleTypes": v.bundle_types,
            "AssetTypes": v.asset_types,
            "IncludeOffSale": v.include_off_sale,
            "CreatorName": {"hex": hex(&v.creator_name)},
            "CreatorType": v.creator_type,
            "CreatorId": catalog_num_json(v.creator_id),
            "Limit": v.limit,
        }
    })))
}

/// Membership is independent of scene ancestry. Keep the original order
/// (including duplicates) for getters and serialization. Only lists used
/// for repeated lookups need a compact index into the existing strings.
#[derive(Clone, Debug, Default)]
pub(super) struct QueryIds(Option<Rc<QueryRows>>);

#[derive(Clone, Debug, Default)]
struct QueryRows {
    ids: Vec<String>,
    order: std::cell::OnceCell<Box<[u32]>>,
}

impl From<Vec<String>> for QueryIds {
    fn from(ids: Vec<String>) -> Self {
        Self((!ids.is_empty()).then(|| Rc::new(QueryRows { ids, order: Default::default() })))
    }
}
impl std::ops::Deref for QueryIds {
    type Target = [String];
    fn deref(&self) -> &[String] {
        self.0.as_ref().map_or(&[], |rows| rows.ids.as_slice())
    }
}
impl PartialEq for QueryIds {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}
impl QueryIds {
    fn grow(&mut self) -> &mut Vec<String> {
        let rows = Rc::make_mut(self.0.get_or_insert_with(Default::default));
        rows.order.take();
        &mut rows.ids
    }
    pub(super) fn push(&mut self, id: String) {
        self.grow().push(id);
    }
    pub(super) fn contains_id(&self, id: &str) -> bool {
        let Some(rows) = self.0.as_ref() else { return false };
        let ids = &rows.ids;
        // Lists of any length: never truncate a candidate.
        if ids.len() <= 8 || ids.len() > u32::MAX as usize {
            return ids.iter().any(|entry| entry == id);
        }
        let order = rows.order.get_or_init(|| {
            let mut order: Box<[_]> = (0..ids.len() as u32).collect();
            order.sort_unstable_by_key(|&i| ids[i as usize].as_str());
            order
        });
        order.binary_search_by(|&i| ids[i as usize].as_str().cmp(id)).is_ok()
    }
}

#[derive(Clone, Debug)]
struct QueryParams {
    world: Weak<RefCell<World>>,
    filter_type: i32,
    legacy: QueryIds,
    include: Option<QueryIds>,
    exclude: Option<QueryIds>,
    respect: bool,
    brute: bool,
    group: String,
    ignore_water: bool,
    margin: f64,
    size_gradient: f64,
    /// As scripts set it (Roblox keeps negative values); queries use max(0).
    max_parts: i32,
    tolerance: f64,
}
impl PartialEq for QueryParams {
    fn eq(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.world, &other.world)
            && self.filter_type == other.filter_type
            && self.legacy == other.legacy
            && self.include == other.include
            && self.exclude == other.exclude
            && self.respect == other.respect
            && self.brute == other.brute
            && self.group == other.group
            && self.ignore_water == other.ignore_water
            && self.margin == other.margin
            && self.size_gradient == other.size_gradient
            && self.max_parts == other.max_parts
            && self.tolerance == other.tolerance
    }
}
#[derive(Clone, Debug, PartialEq)]
struct RaycastParamsValue(QueryParams);
#[derive(Clone, Debug, PartialEq)]
struct OverlapParamsValue(QueryParams);
impl std::ops::Deref for RaycastParamsValue {
    type Target = QueryParams;
    fn deref(&self) -> &QueryParams {
        &self.0
    }
}
impl std::ops::DerefMut for RaycastParamsValue {
    fn deref_mut(&mut self) -> &mut QueryParams {
        &mut self.0
    }
}
impl std::ops::Deref for OverlapParamsValue {
    type Target = QueryParams;
    fn deref(&self) -> &QueryParams {
        &self.0
    }
}
impl std::ops::DerefMut for OverlapParamsValue {
    fn deref_mut(&mut self) -> &mut QueryParams {
        &mut self.0
    }
}
#[derive(Clone, Debug)]
pub struct QueryConfig<Ids = Vec<String>> {
    pub overlap: bool,
    pub filter_type: i32,
    pub legacy: Ids,
    pub include: Option<Ids>,
    pub exclude: Option<Ids>,
    pub respect: bool,
    pub brute: bool,
    pub group: String,
    pub ignore_water: bool,
    pub margin: f64,
    pub size_gradient: f64,
    pub max_parts: u32,
    pub tolerance: f64,
}
pub fn query_config(value: &Value) -> Option<QueryConfig> {
    read_query_config(value, |ids| ids.to_vec())
}
pub(super) fn spatial_config(value: &Value) -> Option<QueryConfig<QueryIds>> {
    read_query_config(value, |ids| ids)
}
fn read_query_config<I>(value: &Value, convert: impl Fn(QueryIds) -> I) -> Option<QueryConfig<I>> {
    let Value::UserData(u) = value else {
        return None;
    };
    let (p, overlap) = if let Ok(v) = u.borrow::<RaycastParamsValue>() {
        (v.0.clone(), false)
    } else if let Ok(v) = u.borrow::<OverlapParamsValue>() {
        (v.0.clone(), true)
    } else {
        return None;
    };
    Some(QueryConfig {
        overlap,
        filter_type: p.filter_type,
        legacy: convert(p.legacy),
        include: p.include.map(&convert),
        exclude: p.exclude.map(convert),
        respect: p.respect,
        brute: p.brute,
        group: p.group,
        ignore_water: p.ignore_water,
        margin: p.margin,
        size_gradient: p.size_gradient,
        max_parts: p.max_parts.max(0) as u32,
        tolerance: p.tolerance,
    })
}
pub fn query_params_belongs_to(value: &Value, world: &WorldRef) -> bool {
    let Value::UserData(u) = value else {
        return false;
    };
    u.borrow::<RaycastParamsValue>()
        .map(|p| Weak::ptr_eq(&p.world, &Rc::downgrade(world)))
        .or_else(|_| {
            u.borrow::<OverlapParamsValue>()
                .map(|p| Weak::ptr_eq(&p.world, &Rc::downgrade(world)))
        })
        .unwrap_or(false)
}
fn format_filter_names(world: &Weak<RefCell<World>>, ids: &[String]) -> String {
    let Some(w) = world.upgrade() else {
        return String::new();
    };
    let w = w.borrow();
    ids.iter()
        .filter_map(|id| w.nodes.header_name(id).map(|n| n.into_owned()))
        .collect::<Vec<_>>()
        .join(", ")
}
/// Roblox (checked: IgnoreWater = "x" reads true): these flags take any
/// value by truthiness.
fn strict_bool(value: Value, _name: &str) -> Result<bool> {
    Ok(!matches!(value, Value::Nil | Value::Boolean(false)))
}
/// C "%g" text, as Roblox prints these datatypes' numbers.
pub(crate) fn format_g(n: f64) -> String {
    let mut buffer = [0u8; 64];
    let len = unsafe { libc::snprintf(buffer.as_mut_ptr().cast(), buffer.len(), c"%g".as_ptr(), super::numeric::unsigned_nan(n)) };
    String::from_utf8_lossy(&buffer[..(len.max(0) as usize).min(buffer.len() - 1)]).into_owned()
}

/// "%g"-style text for the params' number fields in tostring.
fn short_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}
fn strict_collision_group(value: Value) -> Result<String> {
    // Roblox (checked): CollisionGroup = 5 reads "5".
    let value = match value {
        Value::Integer(n) => return Ok(n.to_string()),
        Value::Number(n) => return Ok(if n.fract() == 0.0 && n.abs() < 1e15 { (n as i64).to_string() } else { n.to_string() }),
        other => other,
    };
    let Value::String(s) = value else {
        return Err(err("CollisionGroup requires a string"));
    };
    let text = s
        .to_str()
        .map_err(|_| err("invalid CollisionGroup name"))?;
    checked_group_name(&text)
}
fn checked_group_name(text: &str) -> Result<String> {
    if text.is_empty() || text.len() > 100 || text.as_bytes().contains(&0) {
        return Err(err("invalid CollisionGroup name"));
    }
    Ok(text.to_owned())
}

macro_rules! add_common_query_fields {
    ($f:ident) => {
        $f.add_field_method_get("RespectCanCollide", |_, v| Ok(v.respect));
        $f.add_field_method_set("RespectCanCollide", |_, v, x: Value| {
            v.respect = strict_bool(x, "RespectCanCollide")?;
            Ok(())
        });
        $f.add_field_method_get("BruteForceAllSlow", |_, v| Ok(v.brute));
        $f.add_field_method_set("BruteForceAllSlow", |_, v, x: Value| {
            v.brute = strict_bool(x, "BruteForceAllSlow")?;
            Ok(())
        });
        $f.add_field_method_get("CollisionGroup", |_, v| Ok(v.group.clone()));
        $f.add_field_method_set("CollisionGroup", |_, v, x: Value| {
            v.group = strict_collision_group(x)?;
            Ok(())
        });
        $f.add_field_method_get("FilterType", |lua, v| {
            enum_value(lua, "RaycastFilterType", v.filter_type)
        });
        $f.add_field_method_set("FilterType", |lua, v, x: Value| {
            // Roblox (checked): only the enum item itself; a number or name is
            // "Invalid value for enum 'RaycastFilterType'", another enum's item
            // "Invalid type 'Material' for enum 'RaycastFilterType'".
            if let Value::UserData(item) = &x {
                if let Some(other) = super::enums::enum_item_type(item) {
                    if other != "RaycastFilterType" {
                        return Err(err(format!("Invalid type '{other}' for enum 'RaycastFilterType'")));
                    }
                }
            }
            v.filter_type = read_enum(lua, x, "RaycastFilterType")
                .map_err(|_| err("Invalid value for enum 'RaycastFilterType'"))?;
            Ok(())
        });
        $f.add_field_method_get("FilterDescendantsInstances", |lua, v| {
            let w = v.world.upgrade().ok_or_else(|| err("world released"))?;
            id_array(lua, &w, &v.legacy)
        });
        $f.add_field_method_set("FilterDescendantsInstances", |_, v, x: Value| {
            // Roblox's messages (checked).
            if !matches!(x, Value::Table(_)) {
                return Err(err("Invalid value type; expected a table"));
            }
            v.legacy = parse_ids(x, &v.world).map_err(|error| match &error {
                mlua::Error::RuntimeError(message) if message == "filter requires Instances" => {
                    err("Invalid value type; table must only contain Instances and other tables")
                }
                _ => error,
            })?.into();
            Ok(())
        });
        $f.add_field_method_get("IncludeInstances", |lua, v| {
            if let Some(a) = &v.include {
                id_array(
                    lua,
                    &v.world.upgrade().ok_or_else(|| err("world released"))?,
                    a,
                )
            } else {
                Ok(Value::Nil)
            }
        });
        $f.add_field_method_set("IncludeInstances", |_, v, x: Value| {
            v.include = if matches!(x, Value::Nil) {
                None
            } else {
                Some(parse_ids(x, &v.world)?.into())
            };
            Ok(())
        });
        $f.add_field_method_get("ExcludeInstances", |lua, v| {
            if let Some(a) = &v.exclude {
                id_array(
                    lua,
                    &v.world.upgrade().ok_or_else(|| err("world released"))?,
                    a,
                )
            } else {
                Ok(Value::Nil)
            }
        });
        $f.add_field_method_set("ExcludeInstances", |_, v, x: Value| {
            v.exclude = if matches!(x, Value::Nil) {
                None
            } else {
                Some(parse_ids(x, &v.world)?.into())
            };
            Ok(())
        });
    };
}

macro_rules! add_common_query_methods {
    ($m:ident, $type_name:literal) => {
        // Roblox's messages (checked): rp.Bogus is "Bogus is not a valid
        // member of RaycastParams", rp[1] an argument error.
        $m.add_meta_method(MetaMethod::Index, |lua, _, key: Value| -> Result<Value> {
            match key {
                Value::String(key) => Err(err(format!(
                    "{} is not a valid member of {}",
                    key.to_string_lossy(),
                    $type_name
                ))),
                other => Err(err(format!(
                    "invalid argument #2 (string expected, got {})",
                    world::luau_typeof(lua, &other)
                ))),
            }
        });
        $m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<Self>().map(|b| a == &*b).unwrap_or(false))
        });
        $m.add_method_mut("AddToFilter", |_, v, args: mlua::Variadic<Value>| {
            // Roblox (checked): extra arguments are ignored.
            let first = args.into_iter().next().unwrap_or(Value::Nil);
            if world::instance_id(&first).is_none() && !matches!(first, Value::Table(_)) {
                return Err(err("Expected a table or Instance"));
            }
            let ids = parse_ids_single_or_table(first, &v.world)?;
            if v.legacy.len() + ids.len() > MAX_FILTER_IDS {
                return Err(err("spatial query filter limit exceeded"));
            }
            if !ids.is_empty() {
                v.legacy.grow().extend(ids);
            }
            Ok(())
        });
    };
}

impl UserData for RaycastParamsValue {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "RaycastParams");
        add_common_query_fields!(f);
        f.add_field_method_get("IgnoreWater", |_, v| Ok(v.ignore_water));
        f.add_field_method_set("IgnoreWater", |_, v, x: Value| {
            v.ignore_water = strict_bool(x, "IgnoreWater")?;
            Ok(())
        });
        f.add_field_method_get("Margin", |_, v| Ok(v.margin));
        f.add_field_method_set("Margin", |_, v, x: Value| {
            let n = finite_lua_number(x, "Margin")?;
            if n < 0.0 {
                return Err(err("invalid Margin"));
            }
            v.margin = n;
            Ok(())
        });
        f.add_field_method_get("SizeGradient", |_, v| Ok(v.size_gradient));
        f.add_field_method_set("SizeGradient", |_, v, x: Value| {
            let n = finite_lua_number(x, "SizeGradient")?;
            if n < -1.0 {
                return Err(err("invalid SizeGradient"));
            }
            v.size_gradient = n;
            Ok(())
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        add_common_query_methods!(m, "RaycastParams");
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            Ok(format!(
                "RaycastParams{{IgnoreWater={}, Margin={}, SizeGradient={}, BruteForceAllSlow={}, RespectCanCollide={}, CollisionGroup={}, FilterDescendantsInstances={{{}}}}}",
                v.ignore_water,
                short_number(v.margin),
                short_number(v.size_gradient),
                v.brute,
                v.respect,
                v.group,
                format_filter_names(&v.world, &v.legacy),
            ))
        });
    }
}

impl UserData for OverlapParamsValue {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "OverlapParams");
        add_common_query_fields!(f);
        f.add_field_method_get("MaxParts", |_, v| Ok(v.max_parts));
        // Roblox (checked): an int conversion; "7" is 7, "x" 0, 2.7 is 2 and
        // negative values are kept.
        f.add_field_method_set("MaxParts", |lua, v, x: Value| {
            let n = match x {
                Value::Integer(n) => n as f64,
                Value::Number(n) => n,
                other => lua.coerce_number(other).ok().flatten().unwrap_or(0.0),
            };
            v.max_parts = if n.is_nan() { 0 } else { n.trunc().clamp(i32::MIN as f64, i32::MAX as f64) as i32 };
            Ok(())
        });
        f.add_field_method_get("Tolerance", |_, v| Ok(v.tolerance));
        f.add_field_method_set("Tolerance", |_, v, x: Value| {
            let n = finite_lua_number(x, "Tolerance")?;
            v.tolerance = n.clamp(0., 0.05);
            Ok(())
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        add_common_query_methods!(m, "OverlapParams");
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            Ok(format!(
                "OverlapParams{{MaxParts={}, Tolerance={}, BruteForceAllSlow={}, RespectCanCollide={}, CollisionGroup={}, FilterDescendantsInstances={{{}}}}}",
                v.max_parts,
                short_number(v.tolerance),
                v.brute,
                v.respect,
                v.group,
                format_filter_names(&v.world, &v.legacy),
            ))
        });
    }
}

fn parse_ids(v: Value, w: &Weak<RefCell<World>>) -> Result<Vec<String>> {
    let t = match v {
        Value::Table(t) => t,
        _ => return Err(err("Invalid value type; expected a table")),
    };
    let owner = w.upgrade().ok_or_else(|| err("world released"))?;
    let mut ids = Vec::new();
    collect_filter_ids(&t, &owner, &mut ids, 0, &mut Default::default())?;
    validate_world_ids(&ids, w)?;
    Ok(ids)
}
/// How long and how deeply nested a filter list may be. A real 0.751 client
/// takes 10000 instances (and AddToFilter of 10000 more) and a list nested 80
/// tables deep (24 Dec 2026, probe nan6); these bounds only keep a runaway
/// list from exhausting memory or the stack.
const MAX_FILTER_IDS: usize = 1 << 20;
const MAX_FILTER_DEPTH: usize = 1024;
/// Roblox's reading of a filter list (checked): the array items 1..#t in
/// order, nils skipped, nested tables flattened, keyed entries ignored;
/// anything else in the array is refused.
fn collect_filter_ids(
    t: &mlua::Table,
    owner: &WorldRef,
    ids: &mut Vec<String>,
    depth: usize,
    seen: &mut std::collections::HashMap<usize, Option<(std::ops::Range<usize>, usize)>>,
) -> Result<usize> {
    if depth > MAX_FILTER_DEPTH {
        return Err(err("spatial query filter limit exceeded"));
    }
    // Only nested tables need memoization. None marks a table on the
    // current path. Keep subtree height so sharing can't bypass depth limits.
    let key = t.to_pointer() as usize;
    let start = ids.len();
    if depth != 0 {
        if let Some(entry) = seen.get(&key) {
            let Some((range, height)) = entry else {
                return Err(err("spatial query filter limit exceeded"));
            };
            if depth + height > MAX_FILTER_DEPTH || start + range.len() > MAX_FILTER_IDS {
                return Err(err("spatial query filter limit exceeded"));
            }
            ids.extend_from_within(range.clone());
            return Ok(*height);
        }
        seen.insert(key, None);
    }
    let mut height = 0;
    for index in 1..=t.raw_len() {
        match t.raw_get::<Value>(index)? {
            Value::Nil => {}
            Value::Table(inner) => {
                let child = collect_filter_ids(&inner, owner, ids, depth + 1, seen)?;
                height = height.max(child + 1);
            }
            x => {
                let id = world::instance_id_in(&x, owner)
                    .ok_or_else(|| err("Invalid value type; table must only contain Instances and other tables"))?;
                if ids.len() >= MAX_FILTER_IDS {
                    return Err(err("spatial query filter limit exceeded"));
                }
                ids.push(id);
            }
        }
    }
    if depth != 0 {
        seen.insert(key, Some((start..ids.len(), height)));
    }
    Ok(height)
}
fn parse_ids_single_or_table(v: Value, w: &Weak<RefCell<World>>) -> Result<Vec<String>> {
    if let Some(id) = world::instance_id(&v) {
        let owner = w.upgrade().ok_or_else(|| err("world released"))?;
        if !world::instance_belongs_to(&v, &owner) {
            return Err(err("filter Instance belongs to another world"));
        }
        validate_world_ids(std::slice::from_ref(&id), w)?;
        Ok(vec![id])
    } else {
        parse_ids(v, w)
    }
}
fn validate_world_ids(ids: &[String], w: &Weak<RefCell<World>>) -> Result<()> {
    let world = w.upgrade().ok_or_else(|| err("world released"))?;
    let borrowed = world.borrow();
    for id in ids {
        if !borrowed.nodes.contains_key(id) {
            return Err(err("filter Instance belongs to another world"));
        }
    }
    Ok(())
}
fn id_array(lua: &Lua, w: &WorldRef, ids: &[String]) -> Result<Value> {
    let t = lua.create_table_with_capacity(ids.len(), 0)?;
    let mut out = 1usize;
    for id in ids {
        if w.borrow().nodes.contains_key(id) {
            t.raw_set(out, world::instance(lua, w, id)?)?;
            out += 1;
        }
    }
    Ok(Value::Table(t))
}
fn install_query_params(lua: &Lua, ctx: &WorldRef) -> Result<()> {
    let c = Rc::downgrade(ctx);
    for (name, is_overlap) in [("RaycastParams", false), ("OverlapParams", true)] {
        let world_weak = c.clone();
        let t = lua.create_table()?;
        t.set(
            "new",
            lua.create_function(move |lua, args: mlua::Variadic<Value>| {
                if !args.is_empty() {
                    return Err(err(format!("{name}.new takes no arguments")));
                }
                let data = QueryParams {
                    world: world_weak.clone(),
                    filter_type: 0,
                    legacy: QueryIds::default(),
                    include: None,
                    exclude: None,
                    respect: false,
                    brute: false,
                    group: "Default".into(),
                    ignore_water: false,
                    margin: 0.,
                    size_gradient: 0.,
                    max_parts: 0,
                    tolerance: 0.,
                };
                if is_overlap {
                    lua.create_userdata(OverlapParamsValue(data))
                } else {
                    lua.create_userdata(RaycastParamsValue(data))
                }
            })?,
        )?;
        t.set_readonly(true);
        lua.globals().set(name, t)?;
        if is_overlap {
            values::register_codec(
                lua,
                Codec {
                    key: "$overlap_params",
                    type_name: "OverlapParams",
                    decode: dec_query,
                    encode: enc_query,
                },
            )?
        } else {
            values::register_codec(
                lua,
                Codec {
                    key: "$raycast_params",
                    type_name: "RaycastParams",
                    decode: dec_query,
                    encode: enc_query,
                },
            )?
        }
    }
    Ok(())
}
fn enc_query(u: &AnyUserData) -> Result<Option<Json>> {
    let (p, is_overlap) = if let Ok(v) = u.borrow::<OverlapParamsValue>() {
        (v.0.clone(), true)
    } else if let Ok(v) = u.borrow::<RaycastParamsValue>() {
        (v.0.clone(), false)
    } else {
        return Ok(None);
    };
    let body = json!({"filter_type":p.filter_type,"legacy":&*p.legacy,"include":p.include.as_deref(),"exclude":p.exclude.as_deref(),"respect_can_collide":p.respect,"brute_force":p.brute,"collision_group":p.group,"ignore_water":p.ignore_water,"margin":p.margin,"size_gradient":p.size_gradient,"max_parts":p.max_parts,"tolerance":p.tolerance});
    Ok(Some(if is_overlap {
        json!({"$overlap_params":body})
    } else {
        json!({"$raycast_params":body})
    }))
}
fn dec_query(lua: &Lua, j: &Json) -> Result<Value> {
    let b = if j.get("$overlap_params").is_some() {
        tag_body(j, "$overlap_params")?
    } else {
        tag_body(j, "$raycast_params")?
    };
    let parse = |k: &str| b.get(k).ok_or_else(|| err(format!("missing {k}")));
    let list = |k: &str| -> Result<Vec<String>> {
        let values = parse(k)?
            .as_array()
            .ok_or_else(|| err("invalid filter"))?;
        if values.len() > 4096 {
            return Err(err("spatial query filter limit exceeded"));
        }
        values.iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| err("invalid filter id"))
            })
            .collect()
    };
    let legacy = list("legacy")?;
    let include = if parse("include")?.is_null() {
        None
    } else {
        Some(list("include")?)
    };
    let exclude = if parse("exclude")?.is_null() {
        None
    } else {
        Some(list("exclude")?)
    };
    let context = lua
        .app_data_ref::<WorldRef>()
        .map(|w| w.clone())
        .ok_or_else(|| err("spatial query params require a World"))?;
    let weak = Rc::downgrade(&context);
    for ids in [Some(&legacy), include.as_ref(), exclude.as_ref()].into_iter().flatten() {
        validate_world_ids(ids, &weak)?;
    }
    let boolean = |key: &str| parse(key)?.as_bool().ok_or_else(|| err(format!("invalid {key}")));
    let number = |key: &str| parse(key)?.as_f64().filter(|n| n.is_finite())
        .ok_or_else(|| err(format!("invalid {key}")));
    let filter_type = parse("filter_type")?.as_i64().filter(|&v| matches!(v, 0 | 1))
        .ok_or_else(|| err("invalid FilterType"))?;
    let margin = number("margin")?;
    let size_gradient = number("size_gradient")?;
    if margin < 0. { return Err(err("invalid Margin")); }
    if size_gradient < -1. { return Err(err("invalid SizeGradient")); }
    let p = QueryParams {
        world: weak,
        filter_type: filter_type as i32,
        legacy: legacy.into(),
        include: include.map(Into::into),
        exclude: exclude.map(Into::into),
        respect: boolean("respect_can_collide")?,
        brute: boolean("brute_force")?,
        group: checked_group_name(parse("collision_group")?.as_str()
            .ok_or_else(|| err("invalid CollisionGroup name"))?)?,
        ignore_water: boolean("ignore_water")?,
        margin,
        size_gradient,
        max_parts: parse("max_parts")?
            .as_i64()
            .ok_or_else(|| err("invalid MaxParts"))?
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        tolerance: number("tolerance")?.clamp(0., 0.05),
    };
    if j.get("$overlap_params").is_some() {
        Ok(Value::UserData(lua.create_userdata(OverlapParamsValue(p))?))
    } else {
        Ok(Value::UserData(lua.create_userdata(RaycastParamsValue(p))?))
    }
}

#[derive(Clone, Debug)]
struct DockInfo {
    enabled: bool,
    state: i32,
    override_enabled: bool,
    width: f64,
    height: f64,
    min_width: f64,
    min_height: f64,
}
impl UserData for DockInfo {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "DockWidgetPluginGuiInfo");
        f.add_field_method_get("InitialEnabled", |_, v| Ok(v.enabled));
        f.add_field_method_get("InitialDockState", |lua, v| {
            enum_value(lua, "InitialDockState", v.state)
        });
        f.add_field_method_get("OverrideEnabled", |_, v| Ok(v.override_enabled));
        f.add_field_method_get("FloatingXSize", |_, v| Ok(v.width));
        f.add_field_method_get("FloatingYSize", |_, v| Ok(v.height));
        f.add_field_method_get("MinWidth", |_, v| Ok(v.min_width));
        f.add_field_method_get("MinHeight", |_, v| Ok(v.min_height));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
            Err::<(), _>(err("DockWidgetPluginGuiInfo is immutable"))
        });
        // Roblox's text (checked): "InitialDockState:Right InitialEnabled:0 ...".
        m.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            let state = super::enums::catalog_items("InitialDockState")
                .and_then(|items| items.into_iter().find(|(_, value)| *value == v.state))
                .map(|(name, _)| name)
                .unwrap_or_default();
            Ok(format!(
                "InitialDockState:{state} InitialEnabled:{} InitialEnabledShouldOverrideRestore:{} FloatingXSize:{} FloatingYSize:{} MinWidth:{} MinHeight:{}",
                v.enabled as i32,
                v.override_enabled as i32,
                format_g(v.width),
                format_g(v.height),
                format_g(v.min_width),
                format_g(v.min_height)
            ))
        });
    }
}
fn dec_dock(lua: &Lua, j: &Json) -> Result<Value> {
    let b = tag_body(j, "$dock_widget_plugin_gui_info")?;
    let p = DockInfo {
        enabled: b["enabled"]
            .as_bool()
            .ok_or_else(|| err("invalid enabled"))?,
        state: b["state"].as_i64().ok_or_else(|| err("invalid state"))? as i32,
        override_enabled: b["override_enabled"]
            .as_bool()
            .ok_or_else(|| err("invalid override"))?,
        width: b["width"].as_f64().ok_or_else(|| err("invalid width"))?,
        height: b["height"].as_f64().ok_or_else(|| err("invalid height"))?,
        min_width: b["min_width"]
            .as_f64()
            .ok_or_else(|| err("invalid min width"))?,
        min_height: b["min_height"]
            .as_f64()
            .ok_or_else(|| err("invalid min height"))?,
    };
    Ok(Value::UserData(lua.create_userdata(p)?))
}
fn enc_dock(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<DockInfo>() else {
        return Ok(None);
    };
    Ok(Some(
        json!({"$dock_widget_plugin_gui_info":{"enabled":v.enabled,"state":v.state,"override_enabled":v.override_enabled,"width":v.width,"height":v.height,"min_width":v.min_width,"min_height":v.min_height}}),
    ))
}

/// Optional FontWeight/FontStyle arguments of the Font constructors: a slot
/// that is passed (nil included) must hold an item of that enum.
fn font_weight_style(args: &[Value], first: usize) -> Result<(i32, i32)> {
    use super::ctor_args::enum_value;
    let weight = if args.len() > first { enum_value(args.get(first), "FontWeight")?.1 } else { 400 };
    let style = if args.len() > first + 1 { enum_value(args.get(first + 1), "FontStyle")?.1 } else { 0 };
    Ok((weight, style))
}
/// Font constructors with Roblox's argument rules (checked on a server).
fn install_font(lua: &Lua) -> Result<()> {
    use super::ctor_args::{c_str, check_number, check_string, trunc_i64};
    let t = lua.create_table()?;
    t.set(
        "new",
        lua.create_function(|lua, args: mlua::MultiValue| {
            let args = args.into_vec();
            // 0.751 reads the family up to a NUL and turns every '\\' into '/'
            // (`sub_100426EA8`).
            let family = String::from_utf8_lossy(c_str(&check_string(lua, &args, 0, "new")?.as_bytes()))
                .replace('\\', "/");
            let (weight, style) = font_weight_style(&args, 1)?;
            lua.create_userdata(Font { family, weight, style, cached_face_id: String::new() })
        })?,
    )?;
    t.set(
        "fromName",
        lua.create_function(|lua, args: mlua::MultiValue| {
            let args = args.into_vec();
            let text = check_string(lua, &args, 0, "fromName")?;
            let name = c_str(&text.as_bytes()).to_vec();
            let (weight, style) = font_weight_style(&args, 1)?;
            if name.is_empty() || !name.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-') {
                return Err(err(
                    "Name passed to Font.fromName must only contain alphanumeric characters, underscores, and hyphens.",
                ));
            }
            lua.create_userdata(Font {
                family: format!("rbxasset://fonts/families/{}.json", String::from_utf8_lossy(&name)),
                weight,
                style,
                cached_face_id: String::new(),
            })
        })?,
    )?;
    t.set(
        "fromId",
        lua.create_function(|lua, args: mlua::MultiValue| {
            let args = args.into_vec();
            let id = trunc_i64(check_number(lua, &args, 0, "fromId")?);
            let (weight, style) = font_weight_style(&args, 1)?;
            if id <= 0 {
                return Err(err("ID passed to Font.fromId must be greater than zero."));
            }
            lua.create_userdata(Font {
                family: format!("rbxassetid://{id}"),
                weight,
                style,
                cached_face_id: String::new(),
            })
        })?,
    )?;
    t.set(
        "fromEnum",
        lua.create_function(|lua, args: mlua::MultiValue| {
            let (item, n) = super::ctor_args::enum_value(args.front(), "Font")?;
            let (name, weight, style) = *LEGACY_FONTS
                .get(n as usize)
                .filter(|_| super::enums::enum_item_name(&item).ok().as_deref() != Some("Unknown"))
                .ok_or_else(|| err("Enum.Font.Unknown can't be passed to Font.fromEnum"))?;
            lua.create_userdata(Font {
                family: format!("rbxasset://fonts/families/{name}.json"),
                weight,
                style,
                cached_face_id: format!(
                    "rbxasset://fonts/{}",
                    LEGACY_FONT_FACES.get(n as usize).copied().unwrap_or("Arimo-Regular.ttf")
                ),
            })
        })?,
    )?;
    lua.globals().set("Font", t)
}
/// Axes.new / Faces.new (checked on a Roblox server): arguments that are not
/// EnumItems are ignored; an EnumItem of another enum is an error. Axes take
/// Axis or NormalId items (a NormalId selects its axis); Faces take NormalId.
fn install_directions(lua: &Lua) -> Result<()> {
    for (name, is_axes) in [("Axes", true), ("Faces", false)] {
        let ctor = lua.create_table()?;
        ctor.set(
            "new",
            lua.create_function(move |lua, args: mlua::MultiValue| {
                let mut bits = 0u8;
                for value in args.iter() {
                    let Value::UserData(item) = value else { continue };
                    let Some(kind) = super::enums::enum_item_type(item) else { continue };
                    let n = super::enums::enum_item_value(item)?;
                    match (kind, is_axes) {
                        ("Axis", true) if (0..3).contains(&n) => bits |= 1 << n,
                        ("NormalId", true) if (0..6).contains(&n) => bits |= 1 << (n % 3),
                        ("NormalId", false) if (0..6).contains(&n) => bits |= 1 << n,
                        (_, true) => return Err(err("Axes.new expects Enum.Axis or Enum.NormalId inputs")),
                        (_, false) => return Err(err("Faces.new expects Enum.NormalId inputs")),
                    }
                }
                if is_axes {
                    lua.create_userdata(AxesValue(DirectionSet { bits, axes: true }))
                } else {
                    lua.create_userdata(FacesValue(DirectionSet { bits, axes: false }))
                }
            })?,
        )?;
        lua.globals().set(name, ctor)?
    }
    Ok(())
}
fn install_cell(lua: &Lua) -> Result<()> {
    let t = lua.create_table()?;
    t.set(
        "new",
        lua.create_function(
            |lua, (nil, x, y, z): (Option<bool>, Option<f64>, Option<f64>, Option<f64>)| {
                let l = [
                    f32v(x.unwrap_or(0.), "x")?,
                    f32v(y.unwrap_or(0.), "y")?,
                    f32v(z.unwrap_or(0.), "z")?,
                ];
                lua.create_userdata(CellId {
                    is_nil: nil.unwrap_or(false),
                    location: l,
                })
            },
        )?,
    )?;
    lua.globals().set("CellId", t)
}
fn install_content(lua: &Lua, ctx: &WorldRef) -> Result<()> {
    let t = lua.create_table()?;
    t.set(
        "none",
        lua.create_userdata(Content {
            kind: 0,
            editable: None,
            uri: vec![],
            object: None,
            world: Rc::downgrade(ctx),
        })?,
    )?;
    t.set(
        "fromUri",
        lua.create_function(|lua, s: mlua::LuaString| {
            let b = s.as_bytes().to_vec();
            if b.len() > 1024 * 1024 {
                return Err(err("Content URI exceeds limit"));
            }
            lua.create_userdata(Content {
                kind: if b.is_empty() { 0 } else { 1 },
                editable: None,
                uri: b,
                object: None,
                world: Weak::new(),
            })
        })?,
    )?;
    let c = Rc::downgrade(ctx);
    t.set(
        "fromAssetId",
        lua.create_function(move |lua, id: f64| {
            if !id.is_finite() {
                return Err(err("finite asset ID expected"));
            }
            let uri = if id == 0. {
                vec![]
            } else {
                format!("rbxassetid://{id}").into_bytes()
            };
            lua.create_userdata(Content {
                kind: if id == 0. { 0 } else { 1 },
                editable: None,
                uri,
                object: None,
                world: c.clone(),
            })
        })?,
    )?;
    let c = Rc::downgrade(ctx);
    t.set(
        "fromObject",
        lua.create_function(move |lua, v: Value| {
            let w = c.upgrade().ok_or_else(|| err("world released"))?;
            if let Some(uri)=super::engine_methods::capture_uri(&v){
                return lua.create_userdata(Content{kind:1,uri:uri.into_bytes(),object:None,editable:None,world:c.clone()});
            }
            if let Some(asset) = super::editable::Object::from_value(&v, &w)? {
                return lua.create_userdata(Content {
                    kind: 2,
                    uri: vec![],
                    object: Some(asset.id().into()),
                    editable: Some(asset),
                    world: c.clone(),
                });
            }
            if !world::instance_belongs_to(&v, &w) {
                return Err(err("Instance belongs to another world"));
            }
            let id = world::instance_id(&v).ok_or_else(|| err("Instance expected"))?;
            if !w.borrow().nodes.contains_key(&id) {
                return Err(err("Instance belongs to another world"));
            }
            lua.create_userdata(Content {
                kind: 2,
                editable: None,
                uri: vec![],
                object: Some(id),
                world: c.clone(),
            })
        })?,
    )?;
    lua.globals().set("Content", t)?;
    values::register_codec(
        lua,
        Codec {
            key: "$content",
            type_name: "Content",
            decode: |lua, j| {
                let w = lua
                    .app_data_ref::<WorldRef>()
                    .ok_or_else(|| err("Content requires world context"))?;
                dec_content(lua, j, &w)
            },
            encode: enc_content,
        },
    )
}
fn install_catalog(lua: &Lua) -> Result<()> {
    let t = lua.create_table()?;
    t.set(
        "new",
        lua.create_function(|lua, args: mlua::Variadic<Value>| {
            if !args.is_empty() {
                return Err(err("CatalogSearchParams.new takes no arguments"));
            }
            lua.create_userdata(Catalog::default())
        })?,
    )?;
    t.set_readonly(true);
    lua.globals().set("CatalogSearchParams", t)?;
    values::register_codec(
        lua,
        Codec {
            key: "$catalog_search_params",
            type_name: "CatalogSearchParams",
            decode: dec_catalog,
            encode: enc_catalog,
        },
    )?;
    values::register_codec(
        lua,
        Codec {
            key: "$dock_widget_plugin_gui_info",
            type_name: "DockWidgetPluginGuiInfo",
            decode: dec_dock,
            encode: enc_dock,
        },
    )?;
    let t = lua.create_table()?;
    t.set(
        "new",
        lua.create_function(
            |lua,
             (state, enabled, over, width, height, min_width, min_height): (
                Value,
                Value,
                Value,
                Option<f64>,
                Option<f64>,
                Option<f64>,
                Option<f64>,
            )| {
                // Roblox (checked): every argument is optional; the default
                // is Right, disabled, no override and zero sizes.
                let state = if state.is_nil() { 3 } else { read_enum(lua, state, "InitialDockState")? };
                let enabled = match enabled {
                    Value::Nil => false,
                    Value::Boolean(enabled) => enabled,
                    _ => return Err(err("InitialEnabled must be a boolean")),
                };
                let over = match over {
                    Value::Nil => false,
                    Value::Boolean(over) => over,
                    _ => return Err(err("InitialEnabledShouldOverrideRestore must be a boolean")),
                };
                let [width, height, min_width, min_height] =
                    [width, height, min_width, min_height].map(|n| n.unwrap_or(0.0));
                for n in [width, height, min_width, min_height] {
                    if !n.is_finite() {
                        return Err(err("DockWidget sizes must be finite"));
                    }
                }
                lua.create_userdata(DockInfo {
                    enabled,
                    state,
                    override_enabled: over,
                    width,
                    height,
                    min_width,
                    min_height,
                })
            },
        )?,
    )?;
    t.set_readonly(true);
    lua.globals().set("DockWidgetPluginGuiInfo", t)
}
fn dec_waypoint_fallback(lua: &Lua, j: &Json) -> Result<Value> {
    let d = tag_body(j, "$path_waypoint")?;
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
        p[i] = json_float(&pos[i])? as f32;
    }
    let label_hex = d
        .get("label_hex")
        .and_then(Json::as_str)
        .ok_or_else(|| err("invalid PathWaypoint label"))?;
    if !label_hex
        .as_bytes()
        .iter()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        return Err(err("invalid PathWaypoint label encoding"));
    }
    let label = decode_hex(label_hex)?;
    Ok(Value::UserData(lua.create_userdata(
        super::sequences::PathWaypoint {
            position: Vector::new(p[0], p[1], p[2]),
            action: a,
            label,
        },
    )?))
}
fn enc_waypoint_fallback(u: &AnyUserData) -> Result<Option<Json>> {
    let Ok(v) = u.borrow::<super::sequences::PathWaypoint>() else {
        return Ok(None);
    };
    let p = [
        num_json(v.position.x()),
        num_json(v.position.y()),
        num_json(v.position.z()),
    ];
    Ok(Some(json!({
        "$path_waypoint": {
            "position": p,
            "action": v.action,
            "label_hex": hex(&v.label),
        }
    })))
}
fn install_path_waypoint(lua: &Lua) -> Result<()> {
    if matches!(lua.globals().get::<Value>("PathWaypoint")?, Value::Nil) {
        values::register_codec(
            lua,
            Codec {
                key: "$path_waypoint",
                type_name: "PathWaypoint",
                decode: dec_waypoint_fallback,
                encode: enc_waypoint_fallback,
            },
        )?;
    }
    let pw = lua.create_table()?;
    pw.set(
        "new",
        lua.create_function(|lua, args: mlua::Variadic<Value>| {
            if args.len() > 3 {
                return Err(err("PathWaypoint.new expects at most 3 arguments"));
            }
            let position = match args.first() {
                None | Some(Value::Nil) => Vector::new(0.0, 0.0, 0.0),
                Some(Value::Vector(v)) => *v,
                _ => return Err(err("Vector3 expected")),
            };
            let action = match args.get(1) {
                None | Some(Value::Nil) => 0,
                Some(v) => {
                    let a = read_enum(lua, v.clone(), "PathWaypointAction")?;
                    if !(0..=2).contains(&a) {
                        return Err(err("Enum.PathWaypointAction expected"));
                    }
                    a
                }
            };
            let label = match args.get(2) {
                None | Some(Value::Nil) => Vec::new(),
                Some(Value::String(s)) => {
                    let b = s.as_bytes();
                    if b.len() > 1024 * 1024 {
                        return Err(err("PathWaypoint label exceeds limit"));
                    }
                    b.to_vec()
                }
                _ => return Err(err("string expected")),
            };
            lua.create_userdata(super::sequences::PathWaypoint {
                position,
                action,
                label,
            })
        })?,
    )?;
    pw.set_readonly(true);
    lua.globals().set("PathWaypoint", pw)
}
fn dec_physical_fallback(lua: &Lua, value: &Json) -> Result<Value> {
    let a = tag_body(value, "$physical_properties")?
        .as_array()
        .filter(|a| matches!(a.len(), 5 | 6))
        .ok_or_else(|| err("invalid $physical_properties payload"))?;
    // Five components predate AcousticAbsorption, which then reads its default 1.
    let mut n = [0., 0., 0., 0., 0., 1.0f64];
    for i in 0..a.len() {
        n[i] = a[i]
            .as_f64()
            .ok_or_else(|| err("invalid PhysicalProperties component"))?;
    }
    let p = crate::engine_physical_properties::PhysicalPropertiesValue::from_six(n)
        .map_err(|_| err("PhysicalProperties component must be finite"))?;
    Ok(Value::UserData(lua.create_userdata(p)?))
}
fn enc_physical_fallback(ud: &AnyUserData) -> Result<Option<Json>> {
    let Ok(p) = ud.borrow::<crate::engine_physical_properties::PhysicalPropertiesValue>() else {
        return Ok(None);
    };
    Ok(Some(json!({"$physical_properties": p.components().map(component_json)})))
}
/// PhysicalProperties.new with Roblox's argument rules (checked on a server).
/// Clamp warnings go to the world's output when one is given.
pub(crate) fn physical_properties_new(lua: &Lua, args: &[Value], world: Option<&WorldRef>) -> Result<AnyUserData> {
    use crate::engine_physical_properties::PhysicalPropertiesValue;
    // Roblox (checked on a server) dispatches on the argument count.
    // One argument: an Enum.Material gives that material's defaults,
    // another EnumItem is an error and anything else is the empty
    // "default" value (all zero).
    if args.len() == 1 {
        let Value::UserData(ud) = &args[0] else {
            return lua.create_userdata(PhysicalPropertiesValue::default());
        };
        return match super::enums::enum_item_type(ud) {
            Some("Material") => {
                let material = super::enums::enum_item_value(ud)? as i64;
                let p = PhysicalPropertiesValue::from_material(material)
                    .ok_or_else(|| err("physical defaults for this material are unavailable"))?;
                lua.create_userdata(p)
            }
            Some(_) => Err(err("PhysicalProperties.new with 1 argument expects Enum.Material inputs")),
            None => lua.create_userdata(PhysicalPropertiesValue::default()),
        };
    }
    if !matches!(args.len(), 3 | 5 | 6) {
        return Err(err(format!(
            "Invalid number of arguments: {}. Four ways to call PhysicalProperties.new:\n\
             \t\t\t\t\t1. new(material: Material)  -- returns default properties for the given material\n\
             \t\t\t\t\t2. new(density: number, friction: number, elasticity: number)\n\
             \t\t\t\t\t3. new(density: number, friction: number, elasticity: number, frictionWeight: number, elasticityWeight: number)\n\
             \t\t\t\t\t4. new(density: number, friction: number, elasticity: number, frictionWeight: number, elasticityWeight: number, acousticAbsorption: number)\n",
            args.len()
        )));
    }
    // Numbers via lua_tonumber (anything else is 0); omitted weights
    // and absorption are 1. Out-of-range values are clamped with one
    // warning listing every clamped component; NaN is kept.
    const NAMES: [&str; 6] =
        ["Density", "Friction", "Elasticity", "FrictionWeight", "ElasticityWeight", "AcousticAbsorption"];
    const RANGE: [(f32, f32); 6] = [(0.0001, 100.), (0., 2.), (0., 1.), (0., 100.), (0., 100.), (0., 1.)];
    let mut values = [1.0f32; 6];
    let mut warnings = Vec::new();
    for (i, value) in values.iter_mut().enumerate().take(args.len()) {
        let raw = super::ctor_args::number_or_zero(lua, &args, i) as f32;
        let (lo, hi) = RANGE[i];
        let clamped = if raw < lo { lo } else if raw > hi { hi } else { raw };
        if clamped != raw && !raw.is_nan() {
            let g = |v: f32| super::ctor_args::fmt_g(v as f64);
            warnings.push(format!(
                "Clamped specified {} value of {} to {}. Acceptable range is {} to {}",
                NAMES[i], g(raw), g(clamped), g(lo), g(hi)
            ));
        }
        *value = clamped;
    }
    if !warnings.is_empty() {
        if let Some(world) = world {
            super::source_helpers::engine_warning(lua, world, &warnings.join("\n"))?;
        }
    }
    lua.create_userdata(PhysicalPropertiesValue {
        density: values[0],
        friction: values[1],
        elasticity: values[2],
        friction_weight: values[3],
        elasticity_weight: values[4],
        acoustic_absorption: values[5],
    })
}
fn install_physical_properties(lua: &Lua, ctx: &WorldRef) -> Result<()> {
    if matches!(lua.globals().get::<Value>("PhysicalProperties")?, Value::Nil) {
        values::register_codec(
            lua,
            Codec {
                key: "$physical_properties",
                type_name: "PhysicalProperties",
                decode: dec_physical_fallback,
                encode: enc_physical_fallback,
            },
        )?;
    }
    let pp = lua.create_table()?;
    let world = Rc::downgrade(ctx);
    pp.set(
        "new",
        lua.create_function(move |lua, args: mlua::Variadic<Value>| {
            physical_properties_new(lua, &args, world.upgrade().as_ref())
        })?,
    )?;
    // Roblox's PhysicalProperties.new reports an internal closure name.
    if let Ok(Value::Function(f)) = pp.raw_get::<Value>("new") {
        let name = "newPhysicalPropertiesWithClampedMsgClosure";
        let one = lua.create_table()?;
        one.raw_set(name, f)?;
        super::closures::name_aliases(lua, one.clone())?;
        pp.raw_set("new", one.raw_get::<Value>(name)?)?;
    }
    pp.set_readonly(true);
    lua.globals().set("PhysicalProperties", pp)
}

/// Installs scalar value types and query parameter userdata for one world.
pub fn install(lua: &Lua, ctx: &WorldRef) -> Result<()> {
    let g = lua.globals();
    lua.set_app_data(ctx.clone());
    let reg = lua.create_table()?;
    reg.set(
        "new",
        // Roblox: a Vector3 that is not passed is zero (Region3.new() works),
        // an explicit nil or other value is a type error.
        lua.create_function(|lua, args: MultiValue| {
            use super::arg_cast::opt_vector3;
            let a = opt_vector3(lua, &args, 0, "new", [0.0; 3])?;
            let b = opt_vector3(lua, &args, 1, "new", [0.0; 3])?;
            Ok(lua.create_userdata(Region3 { min: a, max: b })?)
        })?,
    )?;
    reg.set_readonly(true);
    g.set("Region3", reg)?;
    let ray = lua.create_table()?;
    ray.set(
        "new",
        lua.create_function(|lua, args: MultiValue| {
            use super::arg_cast::opt_vector3;
            Ok(lua.create_userdata(Ray {
                origin: opt_vector3(lua, &args, 0, "new", [0.0; 3])?,
                direction: opt_vector3(lua, &args, 1, "new", [0.0; 3])?,
            })?)
        })?,
    )?;
    ray.set_readonly(true);
    g.set("Ray", ray)?;
    for (key, ty, dec, enc) in [
        (
            "$region3",
            "Region3",
            dec_region as fn(&Lua, &Json) -> Result<Value>,
            enc_region as fn(&AnyUserData) -> Result<Option<Json>>,
        ),
        ("$ray", "Ray", dec_ray, enc_ray),
        ("$font", "Font", dec_font, enc_font),
        ("$cell_id", "CellId", dec_cell, enc_cell),
    ] {
        values::register_codec(
            lua,
            Codec {
                key,
                type_name: ty,
                decode: dec,
                encode: enc,
            },
        )?;
    }
    values::register_codec(
        lua,
        Codec {
            key: "$axes",
            type_name: "Axes",
            decode: dec_direction,
            encode: enc_direction,
        },
    )?;
    values::register_codec(
        lua,
        Codec {
            key: "$faces",
            type_name: "Faces",
            decode: dec_direction,
            encode: enc_direction,
        },
    )?;
    install_font(lua)?;
    install_directions(lua)?;
    install_cell(lua)?;
    install_plugin_drag(lua)?;
    install_content(lua, ctx)?;
    install_catalog(lua)?;
    install_query_params(lua, ctx)?;
    install_path_waypoint(lua)?;
    install_physical_properties(lua, ctx)?;
    Ok(())
}
#[cfg(test)]
#[path = "misc_values_tests.rs"]
mod tests;
fn dec_direction(lua: &Lua, j: &Json) -> Result<Value> {
    let (body, is_axes) = if let Some(b) = j.get("$axes") {
        (b, true)
    } else if let Some(b) = j.get("$faces") {
        (b, false)
    } else {
        return Err(err("direction set tag expected"));
    };
    let n = body
        .as_u64()
        .filter(|n| *n < 64)
        .ok_or_else(|| err("invalid direction mask"))?;
    if is_axes {
        Ok(Value::UserData(lua.create_userdata(AxesValue(
            DirectionSet {
                bits: n as u8,
                axes: true,
            },
        ))?))
    } else {
        Ok(Value::UserData(lua.create_userdata(FacesValue(
            DirectionSet {
                bits: n as u8,
                axes: false,
            },
        ))?))
    }
}
fn enc_direction(u: &AnyUserData) -> Result<Option<Json>> {
    if let Ok(v) = u.borrow::<AxesValue>() {
        return Ok(Some(json!({"$axes":v.0.bits})));
    }
    if let Ok(v) = u.borrow::<FacesValue>() {
        return Ok(Some(json!({"$faces":v.0.bits})));
    }
    Ok(None)
}
