//! `AudioEmitter` / `AudioListener` attenuation curves: `SetDistanceAttenuation`,
//! `GetDistanceAttenuation`, `SetAngleAttenuation` and `GetAngleAttenuation`.
//!
//! Roblox keeps each curve in a hidden BinaryString property (`DistanceAttenuation`,
//! `AngleAttenuation`): a version byte 0, then (key, volume) little-endian f32 pairs
//! sorted by key (read from a serialized AudioEmitter on a real server). Rules, all
//! checked on a real server with oc-luau:
//! - a non-table argument clears the curve; a table entry's key and value are numbers or
//!   numeric strings, else "<Class>:<Method>: numeric key expected." / "... numeric value
//!   expected." and the curve is left as it was;
//! - more than 400 points is "<Class>:<Method> called with too many points";
//! - volumes clamp to [0, 1] (NaN is 0); distances clamp to [0, FLT_MAX]; angles clamp to
//!   [0, 180]; keys that clamp to the same point keep the one iterated last;
//! - the getter returns a new table each call; neither call fires Changed.

use mlua::{Lua, MultiValue, Value};
use serde_json::json;

use super::world::{self, WorldRef};

const MAX_POINTS: usize = 400;

#[derive(Clone, Copy)]
enum Curve {
    Distance,
    Angle,
}

impl Curve {
    fn property(self) -> &'static str {
        match self {
            Curve::Distance => "DistanceAttenuation",
            Curve::Angle => "AngleAttenuation",
        }
    }

    fn setter(self) -> &'static str {
        match self {
            Curve::Distance => "SetDistanceAttenuation",
            Curve::Angle => "SetAngleAttenuation",
        }
    }

    fn clamp_key(self, key: f32) -> f32 {
        let max = match self {
            Curve::Distance => f32::MAX,
            Curve::Angle => 180.0,
        };
        if key.is_nan() {
            0.0
        } else if key < 0.0 {
            0.0
        } else if key > max {
            max
        } else {
            key
        }
    }
}

fn clamp_volume(volume: f32) -> f32 {
    if volume.is_nan() {
        0.0
    } else {
        volume.clamp(0.0, 1.0)
    }
}

/// The curve's points in Roblox's stored form (sorted by key).
pub(super) fn encode(points: &[(f32, f32)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + points.len() * 8);
    out.push(0);
    for (key, volume) in points {
        out.extend_from_slice(&key.to_le_bytes());
        out.extend_from_slice(&volume.to_le_bytes());
    }
    out
}

/// Points from the stored form; anything unreadable is an empty curve.
pub(super) fn decode(bytes: &[u8]) -> Vec<(f32, f32)> {
    let Some((&0, body)) = bytes.split_first() else {
        return Vec::new();
    };
    body.chunks_exact(8)
        .map(|pair| {
            let key = f32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]);
            let volume = f32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]);
            (key, volume)
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn stored_bytes(value: &serde_json::Value) -> Option<Vec<u8>> {
    match value {
        serde_json::Value::String(text) => Some(text.as_bytes().to_vec()),
        serde_json::Value::Object(map) => {
            let text = map.get("$bytes_hex")?.as_str()?;
            (0..text.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
                .collect()
        }
        _ => None,
    }
}

fn set(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue, curve: Curve) -> mlua::Result<MultiValue> {
    let class = ctx
        .borrow()
        .nodes
        .class_name(id)
        .map(str::to_owned)
        .unwrap_or_default();
    let mut points: Vec<(f32, f32)> = Vec::new();
    if let Some(Value::Table(table)) = args.into_iter().next() {
        let fail = |what: &str| {
            mlua::Error::RuntimeError(format!("{class}:{}: numeric {what} expected.", curve.setter()))
        };
        for pair in table.pairs::<Value, Value>() {
            let (key, value) = pair?;
            let key = lua.coerce_number(key)?.ok_or_else(|| fail("key"))?;
            let volume = lua.coerce_number(value)?.ok_or_else(|| fail("value"))?;
            let key = curve.clamp_key(key as f32);
            let volume = clamp_volume(volume as f32);
            // Keys that land on the same point: the one iterated last stays.
            match points.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = volume,
                None => points.push((key, volume)),
            }
        }
        if points.len() > MAX_POINTS {
            return Err(mlua::Error::RuntimeError(format!(
                "{class}:{} called with too many points",
                curve.setter()
            )));
        }
        points.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    world::set_engine_property(ctx, id, curve.property(), json!({"$bytes_hex": hex(&encode(&points))}), None)?;
    Ok(MultiValue::new())
}

fn get(lua: &Lua, ctx: &WorldRef, id: &str, curve: Curve) -> mlua::Result<MultiValue> {
    let points = world::stored_property(ctx, id, curve.property())
        .and_then(|value| stored_bytes(&value))
        .map(|bytes| decode(&bytes))
        .unwrap_or_default();
    let table = lua.create_table_with_capacity(0, points.len())?;
    for (key, volume) in points {
        table.raw_set(f64::from(key), f64::from(volume))?;
    }
    Ok(MultiValue::from_vec(vec![Value::Table(table)]))
}

pub(super) fn install(ctx: &WorldRef) {
    for class in ["AudioEmitter", "AudioListener"] {
        world::register_method(ctx, class, "SetDistanceAttenuation", |lua, ctx, id, args| {
            set(lua, ctx, id, args, Curve::Distance)
        });
        world::register_method(ctx, class, "GetDistanceAttenuation", |lua, ctx, id, _| {
            get(lua, ctx, id, Curve::Distance)
        });
        world::register_method(ctx, class, "SetAngleAttenuation", |lua, ctx, id, args| {
            set(lua, ctx, id, args, Curve::Angle)
        });
        world::register_method(ctx, class, "GetAngleAttenuation", |lua, ctx, id, _| {
            get(lua, ctx, id, Curve::Angle)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_form_matches_roblox() {
        // A real server serializes {[0]=1, [10]=0.5, [100]=0} as this BinaryString.
        let bytes = encode(&[(0.0, 1.0), (10.0, 0.5), (100.0, 0.0)]);
        assert_eq!(hex(&bytes), "00000000000000803f000020410000003f0000c84200000000");
        assert_eq!(decode(&bytes), vec![(0.0, 1.0), (10.0, 0.5), (100.0, 0.0)]);
        assert!(decode(&[]).is_empty());
    }
}
