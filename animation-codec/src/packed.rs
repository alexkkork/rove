//! Compact pose rows for decoded clips.
//!
//! As JSON objects a pose takes about 1.3 KB (an object node, a path array,
//! twelve 32-byte numbers), so a large clip held tens of megabytes while it
//! travelled from the loader to the VM that compiles it. `decode_packed`
//! turns each keyframe's rows into fixed-size records as soon as the keyframe
//! is decoded: the keyframe's `poses` (and `number_poses`) become a base64
//! string of records and the paths go to one table, `pose_paths`. Each record
//! keeps exactly what its JSON row held, so `expand_pose`/`expand_number`
//! give back the row `decode` builds, and `legacy_len` reports the length of
//! the JSON `decode` would have returned (size limits are counted in it).
use serde_json::{Map, Value};
use std::collections::HashMap;

/// Clip field holding the path table of packed rows.
pub const PATHS: &str = "pose_paths";

const WEIGHT: u8 = 1;
const MASK_WEIGHT: u8 = 2;
const STYLE: u8 = 4;
const DIRECTION: u8 = 8;
/// Position and rotation are stored as float32 (each value is one exactly).
const NARROW: u8 = 16;

pub(crate) struct Packer {
    paths: Vec<Value>,
    index: HashMap<Vec<String>, u32>,
    /// Legacy minus packed encoded bytes of the rows replaced so far.
    extra: isize,
}

impl Packer {
    pub(crate) fn new() -> Self {
        Self { paths: Vec::new(), index: HashMap::new(), extra: 0 }
    }

    /// A keyframe's `poses` or `number_poses` value: the rows themselves when
    /// empty or not of the shape `decode` builds, else packed records.
    pub(crate) fn pack(&mut self, rows: Vec<Value>, numbers: bool) -> Value {
        let rows = Value::Array(rows);
        let Value::Array(list) = &rows else { unreachable!() };
        if list.is_empty() {
            return rows;
        }
        let mut bytes = Vec::with_capacity(list.len() * if numbers { 30 } else { 78 });
        for row in list {
            let ok = if numbers { self.number(row, &mut bytes) } else { self.pose(row, &mut bytes) };
            if ok.is_none() {
                return rows;
            }
        }
        let text = base64(&bytes);
        self.extra += encoded_len(&rows) as isize - (text.len() + 2) as isize;
        Value::String(text)
    }

    fn path(&mut self, path: &Value) -> Option<u32> {
        let names = path
            .as_array()?
            .iter()
            .map(|name| name.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        if let Some(index) = self.index.get(&names) {
            return Some(*index);
        }
        let index = u32::try_from(self.paths.len()).ok()?;
        self.paths.push(path.clone());
        self.index.insert(names, index);
        Some(index)
    }

    fn pose(&mut self, row: &Value, out: &mut Vec<u8>) -> Option<()> {
        let row = row.as_object()?;
        let mut flags = 0;
        let mut components = [0f64; 12];
        for (key, value) in row {
            match key.as_str() {
                "path" => {}
                "position" | "rotation" => {
                    let values = value.as_array()?;
                    let at = if key == "position" { 0 } else { 3 };
                    if values.len() != if at == 0 { 3 } else { 9 } {
                        return None;
                    }
                    for (slot, v) in components[at..].iter_mut().zip(values) {
                        *slot = float(v)?;
                    }
                }
                "weight" => flags |= float(value).map(|_| WEIGHT)?,
                "mask_weight" => flags |= float(value).map(|_| MASK_WEIGHT)?,
                "easing_style" => flags |= value.as_u64().filter(|v| *v <= u32::MAX as u64).map(|_| STYLE)?,
                "easing_direction" => {
                    flags |= value.as_u64().filter(|v| *v <= u32::MAX as u64).map(|_| DIRECTION)?
                }
                _ => return None,
            }
        }
        if !row.contains_key("position") || !row.contains_key("rotation") {
            return None;
        }
        if components.iter().all(|v| f64::from(*v as f32).to_bits() == v.to_bits()) {
            flags |= NARROW;
        }
        out.extend(self.path(row.get("path")?)?.to_le_bytes());
        out.push(flags);
        for v in components {
            if flags & NARROW != 0 {
                out.extend((v as f32).to_le_bytes());
            } else {
                out.extend(v.to_le_bytes());
            }
        }
        if flags & WEIGHT != 0 {
            out.extend(row["weight"].as_f64()?.to_le_bytes());
        }
        if flags & MASK_WEIGHT != 0 {
            out.extend(row["mask_weight"].as_f64()?.to_le_bytes());
        }
        if flags & STYLE != 0 {
            out.extend((row["easing_style"].as_u64()? as u32).to_le_bytes());
        }
        if flags & DIRECTION != 0 {
            out.extend((row["easing_direction"].as_u64()? as u32).to_le_bytes());
        }
        Some(())
    }

    fn number(&mut self, row: &Value, out: &mut Vec<u8>) -> Option<()> {
        let row = row.as_object()?;
        if row.len() != 5 {
            return None;
        }
        let value = float(row.get("value")?)?;
        let weight = float(row.get("weight")?)?;
        let mut flags = 0;
        let mut easing = [0u32; 2];
        for (bit, key, slot) in [(STYLE, "easing_style", 0), (DIRECTION, "easing_direction", 1)] {
            match row.get(key)? {
                Value::Null => {}
                v => {
                    easing[slot] = v.as_u64().filter(|v| *v <= u32::MAX as u64)? as u32;
                    flags |= bit;
                }
            }
        }
        out.extend(self.path(row.get("path")?)?.to_le_bytes());
        out.push(flags);
        out.extend(value.to_le_bytes());
        out.extend(weight.to_le_bytes());
        for (bit, value) in [(STYLE, easing[0]), (DIRECTION, easing[1])] {
            if flags & bit != 0 {
                out.extend(value.to_le_bytes());
            }
        }
        Some(())
    }

    /// Adds the path table to a clip built with packed rows and returns the
    /// encoded length the unpacked clip would have.
    pub(crate) fn finish(self, clip: &mut Value) -> usize {
        let legacy = (encoded_len(clip) as isize + self.extra) as usize;
        if !self.paths.is_empty() {
            clip[PATHS] = Value::Array(self.paths);
        }
        legacy
    }
}

/// A JSON float as `decode` writes it (never an integer).
fn float(value: &Value) -> Option<f64> {
    value.as_number().filter(|n| n.is_f64()).and_then(|n| n.as_f64())
}

/// The exact length of serde_json's compact encoding.
pub(crate) fn encoded_len(value: &Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn unbase64(text: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| ALPHABET.iter().position(|a| *a == c).map(|v| v as u32);
    let text = text.as_bytes();
    if text.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 2);
    for chunk in text.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= digit(*c)? << (18 - 6 * i);
        }
        for i in 0..chunk.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

struct Cursor<'a>(&'a [u8]);
impl Cursor<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_at_checked(N)?;
        self.0 = rest;
        head.try_into().ok()
    }
    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }
    fn f64(&mut self) -> Option<f64> {
        self.take().map(f64::from_le_bytes)
    }
    fn f32(&mut self) -> Option<f64> {
        self.take().map(|b| f32::from_le_bytes(b).into())
    }
}

fn table_path(paths: &[Value], cursor: &mut Cursor) -> Option<Value> {
    paths.get(cursor.u32()? as usize).cloned()
}

/// The JSON rows of a packed `poses` string, as `decode` builds them, one at
/// a time. `None` for text that is not packed rows of this table.
pub fn expand_poses<'a>(text: &str, paths: &'a [Value]) -> Option<impl Iterator<Item = Option<Value>> + 'a> {
    let bytes = unbase64(text)?;
    let mut at = 0;
    Some(std::iter::from_fn(move || {
        if at == bytes.len() {
            return None;
        }
        let mut cursor = Cursor(&bytes[at..]);
        let row = (|| {
            let path = table_path(paths, &mut cursor)?;
            let [flags] = cursor.take::<1>()?;
            let mut components = [0f64; 12];
            for v in &mut components {
                *v = if flags & NARROW != 0 { cursor.f32()? } else { cursor.f64()? };
            }
            let mut row = Map::new();
            row.insert("path".into(), path);
            row.insert("position".into(), Value::from(components[..3].to_vec()));
            row.insert("rotation".into(), Value::from(components[3..].to_vec()));
            if flags & WEIGHT != 0 {
                row.insert("weight".into(), Value::from(cursor.f64()?));
            }
            if flags & MASK_WEIGHT != 0 {
                row.insert("mask_weight".into(), Value::from(cursor.f64()?));
            }
            if flags & STYLE != 0 {
                row.insert("easing_style".into(), Value::from(cursor.u32()?));
            }
            if flags & DIRECTION != 0 {
                row.insert("easing_direction".into(), Value::from(cursor.u32()?));
            }
            Some(Value::Object(row))
        })();
        at = bytes.len() - cursor.0.len();
        if row.is_none() {
            at = bytes.len();
        }
        Some(row)
    }))
}

/// The JSON rows of a packed `number_poses` string, one at a time.
pub fn expand_numbers<'a>(text: &str, paths: &'a [Value]) -> Option<impl Iterator<Item = Option<Value>> + 'a> {
    let bytes = unbase64(text)?;
    let mut at = 0;
    Some(std::iter::from_fn(move || {
        if at == bytes.len() {
            return None;
        }
        let mut cursor = Cursor(&bytes[at..]);
        let row = (|| {
            let path = table_path(paths, &mut cursor)?;
            let [flags] = cursor.take::<1>()?;
            let mut row = Map::new();
            row.insert("path".into(), path);
            row.insert("value".into(), Value::from(cursor.f64()?));
            row.insert("weight".into(), Value::from(cursor.f64()?));
            for (bit, key) in [(STYLE, "easing_style"), (DIRECTION, "easing_direction")] {
                let value = if flags & bit != 0 { Value::from(cursor.u32()?) } else { Value::Null };
                row.insert(key.into(), value);
            }
            Some(Value::Object(row))
        })();
        at = bytes.len() - cursor.0.len();
        if row.is_none() {
            at = bytes.len();
        }
        Some(row)
    }))
}

/// The clip `decode` returns, from one `decode_packed` returned.
pub fn expand(clip: &Value) -> Option<Value> {
    let mut clip = clip.clone();
    let paths = match clip.as_object_mut()?.remove(PATHS) {
        Some(Value::Array(paths)) => paths,
        None => Vec::new(),
        Some(_) => return None,
    };
    for frame in clip.get_mut("keyframes")?.as_array_mut()? {
        for key in ["poses", "number_poses"] {
            if let Some(Value::String(text)) = frame.get(key) {
                let rows = if key == "poses" {
                    expand_poses(text, &paths)?.collect::<Option<Vec<_>>>()?
                } else {
                    expand_numbers(text, &paths)?.collect::<Option<Vec<_>>>()?
                };
                frame[key] = Value::Array(rows);
            }
        }
    }
    Some(clip)
}

/// Packs the rows of a clip `decode` returned, as `decode_packed` does, and
/// returns its plain encoded length.
pub fn pack(clip: &Value) -> Option<(Value, usize)> {
    let mut clip = clip.clone();
    if clip.get(PATHS).is_some() {
        return None;
    }
    let mut packer = Packer::new();
    for frame in clip.get_mut("keyframes")?.as_array_mut()? {
        for (key, numbers) in [("poses", false), ("number_poses", true)] {
            if let Some(Value::Array(rows)) = frame.get_mut(key) {
                let rows = std::mem::take(rows);
                frame[key] = packer.pack(rows, numbers);
            }
        }
    }
    let len = packer.finish(&mut clip);
    Some((clip, len))
}
