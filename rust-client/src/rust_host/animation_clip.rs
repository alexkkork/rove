//! Compact pose channels. The JSON timeline keeps markers, not a second pose tree.
use super::{err, Json};
use crate::rust_host::cframe::{self, CFrameValue};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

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
    /// `name` when it is text (it is in every received clip). Shared by the
    /// clip's keyframes of the same name (most are "Keyframe").
    pub name: Option<Rc<str>>,
    /// Any other field, except empty `number_poses` and `markers` arrays.
    rest: Option<Box<serde_json::Map<String, Json>>>,
    /// `number_poses`, as the clip's number channels in their original order,
    /// when those channels hold exactly what the keyframe had (see `compile`).
    /// Shared by keyframes with the same list (facial clips repeat one list).
    numbers: Option<Rc<[u32]>>,
    empty_numbers: bool,
    empty_markers: bool,
}
impl KeyframeMeta {
    fn new(frame: &serde_json::Map<String, Json>, time: f64, names: &mut HashMap<String, Rc<str>>) -> Self {
        let mut meta = Self { time, name: None, rest: None, numbers: None, empty_numbers: false, empty_markers: false };
        let mut rest = serde_json::Map::new();
        for (key, value) in frame {
            match (key.as_str(), value) {
                ("poses" | "time", _) => {}
                ("name", Json::String(name)) => {
                    meta.name = Some(names.entry(name.clone()).or_insert_with(|| name.as_str().into()).clone())
                }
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
/// those, by column, and orthonormalize the rotation when sampled, giving the
/// same numbers as orthonormalizing once at load. A channel with any value
/// float32 cannot hold exactly keeps full keys.
enum Keys {
    Narrow(Columns),
    Wide(Box<[Key]>),
}
/// Float32 keys by column: about 49 bytes a key on real clips instead of 72.
/// A key's time is its keyframe's (`times`, shared by the clip's channels), and
/// a column whose every value is the default is not stored.
struct Columns {
    times: Rc<[f64]>,
    frames: Box<[u32]>,
    /// As authored, before orthonormalizing.
    rotation: Box<[[f32; 9]]>,
    /// `None`: every position is +0.
    position: Option<Box<[[f32; 3]]>>,
    /// `None`: every weight is 1.
    weight: Option<Box<[f32]>>,
    /// `None`: every mask weight is +0.
    mask_weight: Option<Box<[f32]>>,
    /// `style | direction << 4`; `None`: all 0.
    easing: Option<Box<[u8]>>,
}
impl Columns {
    fn key(&self, index: usize) -> Option<Key> {
        let frame_index = *self.frames.get(index)?;
        let rotation = self.rotation[index].map(f64::from);
        let easing = self.easing.as_ref().map_or(0, |e| e[index]);
        Some(Key {
            time: self.times[frame_index as usize],
            frame: KeyFrame {
                position: self.position.as_ref().map_or([0.; 3], |p| p[index].map(f64::from)),
                // Succeeded on this same input when the clip was compiled.
                rotation: orthonormalize(rotation).unwrap_or(rotation),
            },
            weight: self.weight.as_ref().map_or(1., |w| f64::from(w[index])),
            mask_weight: self.mask_weight.as_ref().map_or(0., |w| f64::from(w[index])),
            frame_index,
            style: easing & 15,
            direction: easing >> 4,
        })
    }
}
fn f32_exact(value: f64) -> bool {
    f64::from(value as f32) == value
}
/// A column, unless every value is `default` (compared by bits).
fn column<T: Copy, const N: usize>(values: &[[T; N]], default: [u32; N], bits: impl Fn(T) -> u32) -> Option<Box<[[T; N]]>> {
    values
        .iter()
        .any(|v| v.iter().zip(default).any(|(x, d)| bits(*x) != d))
        .then(|| values.into())
}
impl Keys {
    fn pack(keys: Vec<(Key, [f64; 9])>, times: &Rc<[f64]>) -> Self {
        let narrow = keys.iter().all(|(key, authored)| {
            key.frame.position.iter().chain(authored).all(|v| f32_exact(*v))
                && f32_exact(key.weight)
                && f32_exact(key.mask_weight)
                && key.style < 16
                && key.direction < 16
                && times.get(key.frame_index as usize).is_some_and(|t| t.to_bits() == key.time.to_bits())
        });
        if !narrow {
            // Collected from a borrowing iterator: collecting `into_iter()` reuses
            // the 200-byte-per-key source buffer for 128-byte keys.
            return Self::Wide(keys.iter().map(|(key, _)| key.clone()).collect());
        }
        let position: Vec<[f32; 3]> = keys.iter().map(|(k, _)| k.frame.position.map(|v| v as f32)).collect();
        let weight: Vec<[f32; 1]> = keys.iter().map(|(k, _)| [k.weight as f32]).collect();
        let mask: Vec<[f32; 1]> = keys.iter().map(|(k, _)| [k.mask_weight as f32]).collect();
        let easing: Vec<u8> = keys.iter().map(|(k, _)| k.style | k.direction << 4).collect();
        Self::Narrow(Columns {
            times: times.clone(),
            frames: keys.iter().map(|(k, _)| k.frame_index).collect(),
            rotation: keys.iter().map(|(_, authored)| authored.map(|v| v as f32)).collect(),
            position: column(&position, [0; 3], f32::to_bits),
            weight: column(&weight, [1f32.to_bits()], f32::to_bits).map(|w| w.iter().map(|[v]| *v).collect()),
            mask_weight: column(&mask, [0], f32::to_bits).map(|w| w.iter().map(|[v]| *v).collect()),
            easing: easing.iter().any(|e| *e != 0).then(|| easing.into()),
        })
    }
    #[cfg(test)]
    fn len(&self) -> usize {
        match self {
            Self::Narrow(keys) => keys.frames.len(),
            Self::Wide(keys) => keys.len(),
        }
    }
    fn get(&self, index: usize) -> Option<Key> {
        match self {
            Self::Narrow(keys) => keys.key(index),
            Self::Wide(keys) => keys.get(index).cloned(),
        }
    }
    /// Keys at or before `time`.
    fn count_until(&self, time: f64) -> usize {
        match self {
            Self::Narrow(keys) => keys.frames.partition_point(|f| keys.times[*f as usize] <= time),
            Self::Wide(keys) => keys.partition_point(|k| k.time <= time),
        }
    }
    fn find_frame(&self, frame_index: usize) -> Option<usize> {
        match self {
            Self::Narrow(keys) => keys.frames.binary_search_by_key(&frame_index, |f| *f as usize).ok(),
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
    keys: NumberKeys,
}
struct NumberKey {
    time: f64,
    frame: u32,
    value: f64,
    weight: f64,
    style: i32,
    direction: i32,
}
/// A number channel's keys by column (12 to 21 bytes a key instead of 40),
/// with times from the clip's keyframes as for pose keys.
struct NumberKeys {
    times: Rc<[f64]>,
    frames: Box<[u32]>,
    values: Box<[f64]>,
    /// `None`: every weight is 1.
    weights: Option<Box<[f64]>>,
    /// `style | direction << 4`; `None`: all 0.
    easing: Option<Box<[u8]>>,
}
impl NumberKeys {
    /// Keys whose time is their keyframe's and whose easing is a Pose enum
    /// value (`compile` makes no others).
    fn pack(keys: &[NumberKey], times: &Rc<[f64]>) -> Self {
        let easing: Vec<u8> = keys
            .iter()
            .map(|key| {
                debug_assert_eq!(times[key.frame as usize].to_bits(), key.time.to_bits());
                debug_assert!((0..16).contains(&key.style) && (0..16).contains(&key.direction));
                key.style as u8 | (key.direction as u8) << 4
            })
            .collect();
        Self {
            times: times.clone(),
            frames: keys.iter().map(|k| k.frame).collect(),
            values: keys.iter().map(|k| k.value).collect(),
            weights: keys
                .iter()
                .any(|k| k.weight.to_bits() != 1f64.to_bits())
                .then(|| keys.iter().map(|k| k.weight).collect()),
            easing: easing.iter().any(|e| *e != 0).then(|| easing.into()),
        }
    }
    fn get(&self, index: usize) -> Option<NumberKey> {
        let frame = *self.frames.get(index)?;
        let easing = self.easing.as_ref().map_or(0, |e| e[index]);
        Some(NumberKey {
            time: self.times[frame as usize],
            frame,
            value: self.values[index],
            weight: self.weights.as_ref().map_or(1., |w| w[index]),
            style: i32::from(easing & 15),
            direction: i32::from(easing >> 4),
        })
    }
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
/// A keyframe's rows: its JSON array, or, in a clip from this runtime's loader,
/// packed rows expanded one at a time into the JSON rows they were.
fn each_row(
    frame: &Json,
    key: &str,
    paths: Option<&[Json]>,
    mut row: impl FnMut(&Json) -> mlua::Result<()>,
) -> mlua::Result<()> {
    if let (Some(paths), Some(Json::String(text))) = (paths, frame.get(key)) {
        let invalid = || err(format!("invalid animation {key}"));
        let rows: Box<dyn Iterator<Item = Option<Json>>> = if key == "poses" {
            Box::new(animation_codec::packed::expand_poses(text, paths).ok_or_else(invalid)?)
        } else {
            Box::new(animation_codec::packed::expand_numbers(text, paths).ok_or_else(invalid)?)
        };
        for value in rows {
            row(&value.ok_or_else(invalid)?)?;
        }
        return Ok(());
    }
    optional_array(frame, key)?.iter().try_for_each(row)
}

impl Clip {
    #[cfg(test)]
    pub fn compile(input: &Json) -> mlua::Result<Self> {
        Self::compile_loaded(input, false)
    }
    /// `loaded`: the clip came from this runtime's loader and may hold packed
    /// rows (`animation_codec::packed`). Packed or not, each row is checked
    /// and compiled the same way.
    pub fn compile_loaded(input: &Json, loaded: bool) -> mlua::Result<Self> {
        let table: Option<&[Json]> = match input.get(animation_codec::packed::PATHS) {
            _ if !loaded => None,
            None => Some(&[]),
            Some(Json::Array(paths)) => Some(paths),
            Some(_) => return Err(err("invalid animation pose paths")),
        };
        let mut channels: BTreeMap<Vec<String>, Vec<(Key, [f64; 9])>> = BTreeMap::new();
        let mut numbers: BTreeMap<Vec<String>, Vec<NumberKey>> = BTreeMap::new();
        let mut number_paths: Vec<Vec<Vec<String>>> = Vec::new();
        let mut numbers_replaced = false;
        let mut count = 0usize;
        let mut times = Vec::new();
        for (frame_index, frame) in input["keyframes"]
            .as_array()
            .ok_or_else(|| err("invalid animation keyframes"))?
            .iter()
            .enumerate()
        {
            let time = frame["time"]
                .as_f64()
                .ok_or_else(|| err("invalid animation time"))?;
            times.push(time);
            each_row(frame, "poses", table, |pose| {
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
                Ok(())
            })?;
            let mut frame_numbers = Vec::new();
            each_row(frame, "number_poses", table, |number_pose| {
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
                    frame: u32::try_from(frame_index).map_err(|_| err("animation keyframe limit exceeded"))?,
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
                Ok(())
            })?;
            number_paths.push(frame_numbers);
        }
        // Keep timeline metadata without first cloning every numeric pose.
        let timeline = Json::Object(
            input
                .as_object()
                .ok_or_else(|| err("invalid animation clip"))?
                .iter()
                .filter(|(key, _)| {
                    key.as_str() != "keyframes"
                        && !(table.is_some()
                            && [animation_codec::packed::PATHS, crate::animation_assets::PLAIN_LEN].contains(&key.as_str()))
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        let mut names = HashMap::new();
        let mut keyframes = input["keyframes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|frame| {
                let fields = frame.as_object().ok_or_else(|| err("invalid animation keyframe"))?;
                let time = frame["time"].as_f64().ok_or_else(|| err("invalid animation time"))?;
                Ok(KeyframeMeta::new(fields, time, &mut names))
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
            let mut lists: HashMap<Vec<u32>, Rc<[u32]>> = HashMap::new();
            for (meta, paths) in keyframes.iter_mut().zip(&number_paths) {
                if paths.is_empty() {
                    continue;
                }
                let Some(rest) = meta.rest.as_mut() else { continue };
                if !matches!(rest.get("number_poses"), Some(Json::Array(_)))
                    && !(table.is_some() && matches!(rest.get("number_poses"), Some(Json::String(_))))
                {
                    continue;
                }
                rest.remove("number_poses");
                let list: Vec<u32> = paths.iter().map(|path| index[path]).collect();
                meta.numbers = Some(match lists.get(&list) {
                    Some(shared) => shared.clone(),
                    None => lists.entry(list.clone()).or_insert_with(|| list.into()).clone(),
                });
                if rest.is_empty() {
                    meta.rest = None;
                }
            }
        } else if let Some(table) = table {
            // The JSON stays: as the rows it was, not packed text.
            for meta in &mut keyframes {
                let Some(rest) = meta.rest.as_mut() else { continue };
                if let Some(Json::String(text)) = rest.get("number_poses") {
                    let rows = animation_codec::packed::expand_numbers(text, table)
                        .and_then(|rows| rows.collect::<Option<Vec<_>>>())
                        .ok_or_else(|| err("invalid animation number_poses"))?;
                    rest.insert("number_poses".into(), Json::Array(rows));
                }
            }
        }
        let times: Rc<[f64]> = times.into();
        Ok(Self {
            timeline,
            keyframes,
            channels: channels
                .into_iter()
                .map(|(path, keys)| Channel { path, keys: Keys::pack(keys, &times) })
                .collect(),
            numbers: numbers
                .into_iter()
                .map(|(path, keys)| NumberChannel { keys: NumberKeys::pack(&keys, &times), path })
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
    fn key_at(&self, time: f64) -> Option<NumberKey> {
        let keys = &self.keys;
        keys.frames
            .binary_search_by(|f| keys.times[*f as usize].partial_cmp(&time).unwrap_or(std::cmp::Ordering::Less))
            .ok()
            .and_then(|index| keys.get(index))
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
        let keys = &self.keys;
        let end = keys.frames.partition_point(|f| keys.times[*f as usize] <= time);
        let a = keys.get(end.saturating_sub(1)).ok_or_else(|| err("animation channel has no keys"))?;
        let Some(b) = keys.get(end).filter(|_| end > 0) else {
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
