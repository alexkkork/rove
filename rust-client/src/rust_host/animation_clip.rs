//! Compact pose channels. The JSON timeline keeps markers, not a second pose tree.
use super::{err, Json};
use crate::rust_host::cframe::{self, CFrameValue};
use std::collections::{BTreeMap, HashMap};

pub(super) struct Clip {
    /// Clip fields other than `keyframes`.
    timeline: Json,
    keyframes: Vec<KeyframeMeta>,
    pub channels: Vec<Channel>,
    pub numbers: Vec<NumberChannel>,
}
/// A keyframe without its poses. Dense default animations have thousands of
/// keyframes; as JSON objects each took ~700 bytes (a map node plus two empty
/// arrays), so the fields are kept as values and the rest only when present.
pub(super) struct KeyframeMeta {
    pub time: f64,
    /// `name` when it is text (it is in every received clip).
    pub name: Option<Box<str>>,
    /// Any other field, except empty `number_poses` and `markers` arrays.
    rest: Option<Box<serde_json::Map<String, Json>>>,
    /// `number_poses`, as the clip's number channels in their original order,
    /// when those channels hold exactly what the keyframe had (see `compile`).
    numbers: Option<Box<[u32]>>,
    empty_numbers: bool,
    empty_markers: bool,
}
impl KeyframeMeta {
    fn new(frame: &serde_json::Map<String, Json>, time: f64) -> Self {
        let mut meta = Self { time, name: None, rest: None, numbers: None, empty_numbers: false, empty_markers: false };
        let mut rest = serde_json::Map::new();
        for (key, value) in frame {
            match (key.as_str(), value) {
                ("poses" | "time", _) => {}
                ("name", Json::String(name)) => meta.name = Some(name.as_str().into()),
                ("number_poses", Json::Array(rows)) if rows.is_empty() => meta.empty_numbers = true,
                ("markers", Json::Array(rows)) if rows.is_empty() => meta.empty_markers = true,
                _ => {
                    rest.insert(key.clone(), value.clone());
                }
            }
        }
        meta.rest = (!rest.is_empty()).then(|| Box::new(rest));
        meta
    }
    fn field(&self, key: &str) -> Option<&Json> {
        self.rest.as_ref().and_then(|rest| rest.get(key))
    }
    /// The keyframe's markers (empty when it has none).
    pub fn markers(&self) -> &[Json] {
        self.field("markers").and_then(Json::as_array).map_or(&[], Vec::as_slice)
    }
    /// The keyframe as its clip JSON had it, without `poses`.
    fn json(&self, numbers: &[NumberChannel]) -> Json {
        let mut out = self.rest.as_deref().cloned().unwrap_or_default();
        if let Some(channels) = &self.numbers {
            let rows = channels
                .iter()
                .filter_map(|&index| {
                    let channel = numbers.get(index as usize)?;
                    let key = channel.key_at(self.time)?;
                    let mut row = serde_json::Map::new();
                    row.insert("path".into(), Json::from(channel.path.clone()));
                    row.insert("value".into(), Json::from(key.value));
                    row.insert("weight".into(), Json::from(key.weight));
                    row.insert("easing_style".into(), Json::from(key.style));
                    row.insert("easing_direction".into(), Json::from(key.direction));
                    Some(Json::Object(row))
                })
                .collect();
            out.insert("number_poses".into(), Json::Array(rows));
        }
        out.insert("time".into(), Json::from(self.time));
        if let Some(name) = &self.name {
            out.insert("name".into(), Json::String(name.to_string()));
        }
        if self.empty_numbers {
            out.insert("number_poses".into(), Json::Array(Vec::new()));
        }
        if self.empty_markers {
            out.insert("markers".into(), Json::Array(Vec::new()));
        }
        Json::Object(out)
    }
}
impl std::ops::Deref for Clip {
    type Target = Json;
    fn deref(&self) -> &Json {
        &self.timeline
    }
}
pub(super) struct Channel {
    pub path: Vec<String>,
    keys: Keys,
}
/// A channel's keys. Decoded assets store float32 values, so their keys keep
/// those (72 bytes a key instead of 128) and orthonormalize the rotation when
/// sampled, giving the same numbers as orthonormalizing once at load. A channel
/// with any value float32 cannot hold exactly keeps full keys.
enum Keys {
    Narrow(Vec<NarrowKey>),
    Wide(Vec<Key>),
}
struct NarrowKey {
    time: f64,
    position: [f32; 3],
    /// As authored, before orthonormalizing.
    rotation: [f32; 9],
    weight: f32,
    mask_weight: f32,
    frame_index: u32,
    style: u8,
    direction: u8,
}
impl NarrowKey {
    fn key(&self) -> Key {
        let rotation = self.rotation.map(f64::from);
        Key {
            time: self.time,
            frame: KeyFrame {
                position: self.position.map(f64::from),
                // Succeeded on this same input when the clip was compiled.
                rotation: orthonormalize(rotation).unwrap_or(rotation),
            },
            weight: f64::from(self.weight),
            mask_weight: f64::from(self.mask_weight),
            frame_index: self.frame_index,
            style: self.style,
            direction: self.direction,
        }
    }
}
fn f32_exact(value: f64) -> bool {
    f64::from(value as f32) == value
}
impl Keys {
    fn pack(keys: Vec<(Key, [f64; 9])>) -> Self {
        let narrow = keys.iter().all(|(key, authored)| {
            key.frame.position.iter().chain(authored).all(|v| f32_exact(*v))
                && f32_exact(key.weight)
                && f32_exact(key.mask_weight)
        });
        if !narrow {
            return Self::Wide(keys.into_iter().map(|(key, _)| key).collect());
        }
        Self::Narrow(
            keys.into_iter()
                .map(|(key, authored)| NarrowKey {
                    time: key.time,
                    position: key.frame.position.map(|v| v as f32),
                    rotation: authored.map(|v| v as f32),
                    weight: key.weight as f32,
                    mask_weight: key.mask_weight as f32,
                    frame_index: key.frame_index,
                    style: key.style,
                    direction: key.direction,
                })
                .collect(),
        )
    }
    fn len(&self) -> usize {
        match self {
            Self::Narrow(keys) => keys.len(),
            Self::Wide(keys) => keys.len(),
        }
    }
    fn get(&self, index: usize) -> Option<Key> {
        match self {
            Self::Narrow(keys) => keys.get(index).map(NarrowKey::key),
            Self::Wide(keys) => keys.get(index).cloned(),
        }
    }
    /// Keys at or before `time`.
    fn count_until(&self, time: f64) -> usize {
        match self {
            Self::Narrow(keys) => keys.partition_point(|k| k.time <= time),
            Self::Wide(keys) => keys.partition_point(|k| k.time <= time),
        }
    }
    fn find_frame(&self, frame_index: usize) -> Option<usize> {
        match self {
            Self::Narrow(keys) => keys.binary_search_by_key(&frame_index, |k| k.frame_index as usize).ok(),
            Self::Wide(keys) => keys.binary_search_by_key(&frame_index, |k| k.frame_index as usize).ok(),
        }
    }
}
/// One pose sample. Default animations hold tens of thousands of these for
/// the whole session, so it keeps just the pose components (a `CFrameValue`
/// carries its source JSON) and small integer fields: 128 bytes, not 176.
#[derive(Clone)]
pub(super) struct Key {
    time: f64,
    pub frame: KeyFrame,
    pub weight: f64,
    pub mask_weight: f64,
    frame_index: u32,
    pub style: u8,
    pub direction: u8,
}
#[derive(Clone)]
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
        let mut channels: BTreeMap<Vec<String>, Vec<(Key, [f64; 9])>> = BTreeMap::new();
        let mut numbers: BTreeMap<Vec<String>, Vec<NumberKey>> = BTreeMap::new();
        let mut number_paths: Vec<Vec<Vec<String>>> = Vec::new();
        let mut numbers_replaced = false;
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
                let authored = array::<9>(&pose["rotation"])?;
                let rotation = orthonormalize(authored)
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
                match keys.binary_search_by(|(k, _)| k.time.partial_cmp(&time).unwrap_or(std::cmp::Ordering::Less)) {
                    Ok(index) => keys[index] = (key, authored),
                    Err(index) => keys.insert(index, (key, authored)),
                }
            }
            let mut frame_numbers = Vec::new();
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
                frame_numbers.push(path.clone());
                let keys = numbers.entry(path).or_default();
                match keys.binary_search_by(|k| k.time.partial_cmp(&time).unwrap_or(std::cmp::Ordering::Less)) {
                    Ok(index) => {
                        keys[index] = key;
                        numbers_replaced = true;
                    }
                    Err(index) => keys.insert(index, key),
                }
            }
            number_paths.push(frame_numbers);
        }
        // Keep timeline metadata without first cloning every numeric pose.
        let timeline = Json::Object(
            input
                .as_object()
                .ok_or_else(|| err("invalid animation clip"))?
                .iter()
                .filter(|(key, _)| key.as_str() != "keyframes")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        let mut keyframes = input["keyframes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|frame| {
                let fields = frame.as_object().ok_or_else(|| err("invalid animation keyframe"))?;
                let time = frame["time"].as_f64().ok_or_else(|| err("invalid animation time"))?;
                Ok(KeyframeMeta::new(fields, time))
            })
            .collect::<mlua::Result<Vec<_>>>()?;
        // Facial animation repeats ~50 number poses in every keyframe; as JSON they
        // were most of a dense clip's memory. The number channels already hold each
        // value, so a keyframe keeps only which channels it had, in order, unless a
        // key was replaced (two at one time): then the channels no longer say what
        // each keyframe held and the JSON stays.
        if !numbers_replaced {
            let index: HashMap<&Vec<String>, u32> =
                numbers.keys().enumerate().map(|(i, path)| (path, i as u32)).collect();
            for (meta, paths) in keyframes.iter_mut().zip(&number_paths) {
                if paths.is_empty() {
                    continue;
                }
                let Some(rest) = meta.rest.as_mut() else { continue };
                if !matches!(rest.get("number_poses"), Some(Json::Array(_))) {
                    continue;
                }
                rest.remove("number_poses");
                meta.numbers = Some(paths.iter().map(|path| index[path]).collect());
                if rest.is_empty() {
                    meta.rest = None;
                }
            }
        }
        Ok(Self {
            timeline,
            keyframes,
            channels: channels
                .into_iter()
                .map(|(path, keys)| Channel { path, keys: Keys::pack(keys) })
                .collect(),
            numbers: numbers
                .into_iter()
                .map(|(path, keys)| NumberChannel { path, keys })
                .collect(),
        })
    }
}

impl Clip {
    pub fn keyframes(&self) -> &[KeyframeMeta] {
        &self.keyframes
    }
    /// Keyframe `index` as the clip JSON had it, without `poses`.
    pub fn keyframe_json(&self, index: usize) -> Option<Json> {
        self.keyframes.get(index).map(|frame| frame.json(&self.numbers))
    }
}
impl NumberChannel {
    fn key_at(&self, time: f64) -> Option<&NumberKey> {
        self.keys
            .binary_search_by(|k| k.time.partial_cmp(&time).unwrap_or(std::cmp::Ordering::Less))
            .ok()
            .map(|index| &self.keys[index])
    }
}

impl Channel {
    pub fn key_at_frame(&self, frame_index: usize) -> Option<Key> {
        self.keys.find_frame(frame_index).and_then(|index| self.keys.get(index))
    }
    #[cfg(test)]
    pub fn key_count(&self) -> usize {
        self.keys.len()
    }
    pub fn sample(&self, time: f64) -> mlua::Result<(CFrameValue, f64)> {
        let end = self.keys.count_until(time);
        let a = self
            .keys
            .get(end.saturating_sub(1))
            .ok_or_else(|| err("animation channel has no keys"))?;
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
