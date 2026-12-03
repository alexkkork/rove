//! Compact pose channels. The JSON timeline keeps markers, not a second pose tree.
use super::{err, Json};
use crate::rust_host::cframe::{self, CFrameValue};
use std::collections::BTreeMap;

pub(super) struct Clip {
    timeline: Json,
    pub channels: Vec<Channel>,
    pub numbers: Vec<NumberChannel>,
}
impl std::ops::Deref for Clip {
    type Target = Json;
    fn deref(&self) -> &Json {
        &self.timeline
    }
}
pub(super) struct Channel {
    pub path: Vec<String>,
    keys: Vec<Key>,
}
/// One pose sample. Default animations hold tens of thousands of these for
/// the whole session, so it keeps just the pose components (a `CFrameValue`
/// carries its source JSON) and small integer fields: 128 bytes, not 176.
pub(super) struct Key {
    time: f64,
    pub frame: KeyFrame,
    pub weight: f64,
    pub mask_weight: f64,
    frame_index: u32,
    pub style: u8,
    pub direction: u8,
}
pub(super) struct KeyFrame {
    pub position: [f64; 3],
    pub rotation: [f64; 9],
}
impl KeyFrame {
    fn value(&self) -> CFrameValue {
        CFrameValue::new(self.position, self.rotation)
    }
}
pub(super) struct NumberChannel {
    pub path: Vec<String>,
    keys: Vec<NumberKey>,
}
struct NumberKey {
    time: f64,
    value: f64,
    weight: f64,
    style: i32,
    direction: i32,
}

fn optional_array<'a>(value: &'a Json, key: &str) -> mlua::Result<&'a [Json]> {
    match value.get(key) {
        None => Ok(&[]),
        Some(Json::Array(rows)) => Ok(rows),
        _ => Err(err(format!("invalid animation {key}"))),
    }
}

fn number(value: &Json, default: f64) -> mlua::Result<f64> {
    if value.is_null() {
        return Ok(default);
    }
    value
        .as_f64()
        .filter(|n| n.is_finite())
        .ok_or_else(|| err("invalid pose number"))
}
fn enumeration(value: &Json, default: i32, max: i32) -> mlua::Result<i32> {
    if value.is_null() {
        return Ok(default);
    }
    value
        .as_i64()
        .filter(|n| (0..=max as i64).contains(n))
        .map(|n| n as i32)
        .ok_or_else(|| err("invalid pose easing enum"))
}
fn array<const N: usize>(value: &Json) -> mlua::Result<[f64; N]> {
    let values = value
        .as_array()
        .filter(|a| a.len() == N)
        .ok_or_else(|| err("invalid pose frame shape"))?;
    let mut out = [0.; N];
    for (dst, src) in out.iter_mut().zip(values) {
        *dst = number(src, f64::NAN)?;
    }
    if out
        .iter()
        .any(|v| !v.is_finite() || v.abs() > f32::MAX as f64)
    {
        return Err(err("pose frame must be finite"));
    }
    Ok(out)
}
impl Clip {
    pub fn compile(input: &Json) -> mlua::Result<Self> {
        let mut channels: BTreeMap<Vec<String>, Vec<Key>> = BTreeMap::new();
        let mut numbers: BTreeMap<Vec<String>, Vec<NumberKey>> = BTreeMap::new();
        let mut count = 0usize;
        for (frame_index, frame) in input["keyframes"]
            .as_array()
            .ok_or_else(|| err("invalid animation keyframes"))?
            .iter()
            .enumerate()
        {
            let time = frame["time"]
                .as_f64()
                .ok_or_else(|| err("invalid animation time"))?;
            for pose in optional_array(frame, "poses")? {
                count += 1;
                if count > 65_536 {
                    return Err(err("animation pose sample limit exceeded"));
                }
                let path = pose["path"]
                    .as_array()
                    .filter(|p| !p.is_empty() && p.len() <= 64)
                    .ok_or_else(|| err("invalid pose path"))?
                    .iter()
                    .map(|name| {
                        name.as_str()
                            .filter(|s| s.len() <= 256)
                            .map(str::to_owned)
                            .ok_or_else(|| err("invalid pose name"))
                    })
                    .collect::<mlua::Result<Vec<_>>>()?;
                if !channels.contains_key(&path) && channels.len() >= 4096 {
                    return Err(err("animation channel limit exceeded"));
                }
                let position = array::<3>(&pose["position"])?;
                // Authored rotations drift from orthonormal (float storage,
                // tools); Roblox plays them, so re-orthonormalize instead of
                // rejecting the whole animation.
                let rotation = orthonormalize(array::<9>(&pose["rotation"])?)
                    .ok_or_else(|| err("pose rotation must be orthonormal"))?;
                let r = rotation;
                if r[0] * (r[4] * r[8] - r[5] * r[7]) - r[1] * (r[3] * r[8] - r[5] * r[6])
                    + r[2] * (r[3] * r[7] - r[4] * r[6])
                    < 0.
                {
                    return Err(err("pose rotation must be right handed"));
                }
                let weight = number(&pose["weight"], 1.)?.clamp(0., 1.);
                let key = Key {
                    frame_index: u32::try_from(frame_index)
                        .map_err(|_| err("animation keyframe limit exceeded"))?,
                    time,
                    frame: KeyFrame { position, rotation },
                    weight,
                    mask_weight: number(&pose["mask_weight"], 0.)?,
                    // `enumeration` bounds these to 0..=5 and 0..=2.
                    style: enumeration(&pose["easing_style"], 0, 5)? as u8,
                    direction: enumeration(&pose["easing_direction"], 0, 2)? as u8,
                };
                let keys = channels.entry(path).or_default();
                // Roblox keeps the later of two keys at the same time and
                // orders keyframes by time.
                match keys.binary_search_by(|k| k.time.partial_cmp(&time).unwrap_or(std::cmp::Ordering::Less)) {
                    Ok(index) => keys[index] = key,
                    Err(index) => keys.insert(index, key),
                }
            }
            for number_pose in optional_array(frame, "number_poses")? {
                count += 1;
                if count > 65_536 {
                    return Err(err("animation pose sample limit exceeded"));
                }
                let path = number_pose["path"]
                    .as_array()
                    .filter(|p| !p.is_empty() && p.len() <= 64)
                    .ok_or_else(|| err("invalid number pose path"))?
                    .iter()
                    .map(|name| {
                        name.as_str()
                            .filter(|s| s.len() <= 256)
                            .map(str::to_owned)
                            .ok_or_else(|| err("invalid number pose name"))
                    })
                    .collect::<mlua::Result<Vec<_>>>()?;
                if path.len() < 3
                    || path[path.len() - 2] != "FaceControls"
                    || path[path.len() - 3] != "Head"
                {
                    return Err(err("unsupported number pose path"));
                }
                if !numbers.contains_key(&path) && numbers.len() >= 4096 {
                    return Err(err("animation channel limit exceeded"));
                }
                let weight = number(&number_pose["weight"], 1.)?;
                if !(0. ..=1.).contains(&weight) {
                    return Err(err("number pose weight must be in 0..1"));
                }
                let key = NumberKey {
                    time,
                    value: number(&number_pose["value"], 0.)?,
                    weight,
                    style: enumeration(&number_pose["easing_style"], 0, 5)?,
                    direction: enumeration(&number_pose["easing_direction"], 0, 2)?,
                };
                let keys = numbers.entry(path).or_default();
                match keys.binary_search_by(|k| k.time.partial_cmp(&time).unwrap_or(std::cmp::Ordering::Less)) {
                    Ok(index) => keys[index] = key,
                    Err(index) => keys.insert(index, key),
                }
            }
        }
        // Keep timeline metadata without first cloning every numeric pose.
        let mut timeline = Json::Object(
            input
                .as_object()
                .ok_or_else(|| err("invalid animation clip"))?
                .iter()
                .filter(|(key, _)| key.as_str() != "keyframes")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        timeline["keyframes"] = Json::Array(
            input["keyframes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|frame| {
                    Json::Object(
                        frame
                            .as_object()
                            .unwrap()
                            .iter()
                            .filter(|(key, _)| key.as_str() != "poses")
                            .map(|(key, value)| (key.clone(), value.clone()))
                            .collect(),
                    )
                })
                .collect(),
        );
        Ok(Self {
            timeline,
            channels: channels
                .into_iter()
                .map(|(path, keys)| Channel { path, keys })
                .collect(),
            numbers: numbers
                .into_iter()
                .map(|(path, keys)| NumberChannel { path, keys })
                .collect(),
        })
    }
}

impl Channel {
    pub fn key_at_frame(&self, frame_index: usize) -> Option<&Key> {
        self.keys
            .binary_search_by_key(&frame_index, |key| key.frame_index as usize)
            .ok()
            .map(|index| &self.keys[index])
    }
    pub fn sample(&self, time: f64) -> mlua::Result<(CFrameValue, f64)> {
        let end = self.keys.partition_point(|k| k.time <= time);
        let a = &self.keys[end.saturating_sub(1)];
        let Some(b) = self.keys.get(end).filter(|_| end > 0) else {
            return Ok((a.frame.value(), a.weight));
        };
        let t = ((time - a.time) / (b.time - a.time)).clamp(0., 1.);
        let eased = pose_ease(i32::from(a.style), i32::from(a.direction), t);
        Ok((
            CFrameValue::new(
                std::array::from_fn(|i| {
                    a.frame.position[i] + (b.frame.position[i] - a.frame.position[i]) * eased
                }),
                cframe::slerp(a.frame.rotation, b.frame.rotation, eased)?,
            ),
            (a.weight + (b.weight - a.weight) * t).clamp(0., 1.),
        ))
    }
}

impl NumberChannel {
    pub fn sample(&self, time: f64) -> mlua::Result<(f64, f64)> {
        let end = self.keys.partition_point(|k| k.time <= time);
        let a = &self.keys[end.saturating_sub(1)];
        let Some(b) = self.keys.get(end).filter(|_| end > 0) else {
            return Ok((a.value.clamp(0., 1.), a.weight));
        };
        let t = ((time - a.time) / (b.time - a.time)).clamp(0., 1.);
        let eased = pose_ease(a.style, a.direction, t);
        Ok((
            (a.value + (b.value - a.value) * eased).clamp(0., 1.),
            (a.weight + (b.weight - a.weight) * t).clamp(0., 1.),
        ))
    }
}

fn pose_ease(style: i32, direction: i32, t: f64) -> f64 {
    if t <= 0. || t >= 1. {
        return t;
    }
    match style {
        0 => t,
        // Constant holds the earlier sample until the next key.
        1 => 0.,
        // Legacy Pose directions are reversed relative to TweenService.
        2 => super::ease(
            7,
            if direction < 2 {
                1 - direction
            } else {
                direction
            },
            t,
        ),
        3 => super::ease(
            10,
            if direction < 2 {
                1 - direction
            } else {
                direction
            },
            t,
        ),
        4 => super::ease(
            6,
            if direction < 2 {
                1 - direction
            } else {
                direction
            },
            t,
        ),
        _ => super::ease(10, direction, t),
    }
}

#[cfg(test)]
#[path = "animation_clip_tests.rs"]
mod tests;

/// Gram-Schmidt on the columns of a row-major 3x3 rotation; None when the
/// matrix is degenerate (zero or parallel columns, NaN).
fn orthonormalize(m: [f64; 9]) -> Option<[f64; 9]> {
    let col = |c: usize| [m[c], m[3 + c], m[6 + c]];
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let norm = |a: [f64; 3]| {
        let l = dot(a, a).sqrt();
        (l.is_finite() && l > 1e-6).then(|| [a[0] / l, a[1] / l, a[2] / l])
    };
    let x = norm(col(0))?;
    let y0 = col(1);
    let d = dot(x, y0);
    let y = norm([y0[0] - d * x[0], y0[1] - d * x[1], y0[2] - d * x[2]])?;
    let z = [x[1] * y[2] - x[2] * y[1], x[2] * y[0] - x[0] * y[2], x[0] * y[1] - x[1] * y[0]];
    Some([x[0], y[0], z[0], x[1], y[1], z[1], x[2], y[2], z[2]])
}
