//! A clip's channels packed into bytes while nothing plays it, and back.
//!
//! The encoding holds every field of every channel bit for bit; float columns
//! are written as byte planes (all first bytes, then all second bytes, ...),
//! which compresses about a third better than plain floats. `pack` decodes
//! what it wrote and re-encodes it before keeping it, so a clip is only kept
//! packed when unpacking gives back exactly what it had.
use super::{Channel, Columns, Frames, Key, KeyFrame, Keys, NumberChannel, NumberKeys, PoseData};
use std::rc::Rc;

/// zstd level: a cold default clip (~100 KB of columns) packs in well under a
/// millisecond and unpacks faster.
const LEVEL: i32 = 3;
/// Smaller clips stay as they are.
const MIN_BYTES: usize = 4096;

/// The clip's channels encoded and compressed, with the encoded length.
/// `None` when the clip is small, compression gains nothing, or the encoding
/// would not give back exactly these channels.
pub(super) fn pack(data: &PoseData, times: &Rc<[f64]>) -> Option<(usize, Box<[u8]>)> {
    let mut raw = Vec::new();
    encode(data, &mut raw);
    if raw.len() < MIN_BYTES {
        return None;
    }
    let mut check = Vec::with_capacity(raw.len());
    encode(&decode_raw(&raw, times)?, &mut check);
    if check != raw {
        return None;
    }
    let bytes = zstd::bulk::compress(&raw, LEVEL).ok()?;
    (bytes.len() < raw.len() / 10 * 9).then(|| (raw.len(), bytes.into_boxed_slice()))
}

pub(super) fn decode(bytes: &[u8], len: usize, times: &Rc<[f64]>) -> Option<PoseData> {
    let raw = zstd::bulk::decompress(bytes, len).ok()?;
    (raw.len() == len).then_some(())?;
    decode_raw(&raw, times)
}

fn decode_raw(raw: &[u8], times: &Rc<[f64]>) -> Option<PoseData> {
    let mut r = Reader(raw);
    let channels = (0..r.u32()?)
        .map(|_| Some(Channel { path: r.path()?, keys: r.keys(times)? }))
        .collect::<Option<Vec<_>>>()?;
    let numbers = (0..r.u32()?)
        .map(|_| Some(NumberChannel { path: r.path()?, keys: r.number_keys(times)? }))
        .collect::<Option<Vec<_>>>()?;
    r.0.is_empty().then_some(PoseData { channels, numbers })
}

fn encode(data: &PoseData, out: &mut Vec<u8>) {
    put_u32(out, data.channels.len() as u32);
    for channel in &data.channels {
        put_path(out, &channel.path);
        match &channel.keys {
            Keys::Narrow(c) => {
                out.push(0);
                match &c.frames {
                    Frames::Run { start, len } => {
                        out.push(0);
                        put_u32(out, *start);
                        put_u32(out, *len);
                    }
                    Frames::Short(frames) => {
                        out.push(1);
                        put_u32(out, frames.len() as u32);
                        frames.iter().for_each(|f| out.extend_from_slice(&f.to_le_bytes()));
                    }
                    Frames::Long(frames) => {
                        out.push(2);
                        put_u32(out, frames.len() as u32);
                        frames.iter().for_each(|f| out.extend_from_slice(&f.to_le_bytes()));
                    }
                }
                out.push(
                    u8::from(c.position.is_some())
                        | u8::from(c.weight.is_some()) << 1
                        | u8::from(c.mask_weight.is_some()) << 2
                        | u8::from(c.easing.is_some()) << 3,
                );
                // Each column: its length (one value per key, or one for all), then the values.
                put_u32(out, c.rotation.len() as u32);
                put_planes(out, c.rotation.iter().flatten().map(|v| v.to_bits().to_le_bytes()));
                if let Some(p) = &c.position {
                    put_u32(out, p.len() as u32);
                    put_planes(out, p.iter().flatten().map(|v| v.to_bits().to_le_bytes()));
                }
                if let Some(w) = &c.weight {
                    put_u32(out, w.len() as u32);
                    put_planes(out, w.iter().map(|v| v.to_bits().to_le_bytes()));
                }
                if let Some(w) = &c.mask_weight {
                    put_u32(out, w.len() as u32);
                    put_planes(out, w.iter().map(|v| v.to_bits().to_le_bytes()));
                }
                if let Some(e) = &c.easing {
                    put_u32(out, e.len() as u32);
                    out.extend_from_slice(e);
                }
            }
            Keys::Wide(keys) => {
                out.push(1);
                put_u32(out, keys.len() as u32);
                for k in keys.iter() {
                    for v in [k.time]
                        .iter()
                        .chain(&k.frame.position)
                        .chain(&k.frame.rotation)
                        .chain(&[k.weight, k.mask_weight])
                    {
                        out.extend_from_slice(&v.to_bits().to_le_bytes());
                    }
                    put_u32(out, k.frame_index);
                    out.extend_from_slice(&[k.style, k.direction]);
                }
            }
        }
    }
    put_u32(out, data.numbers.len() as u32);
    for channel in &data.numbers {
        put_path(out, &channel.path);
        let k = &channel.keys;
        put_u32(out, k.frames.len() as u32);
        k.frames.iter().for_each(|f| out.extend_from_slice(&f.to_le_bytes()));
        put_planes(out, k.values.iter().map(|v| v.to_bits().to_le_bytes()));
        out.push(u8::from(k.weights.is_some()) | u8::from(k.easing.is_some()) << 1);
        if let Some(w) = &k.weights {
            put_planes(out, w.iter().map(|v| v.to_bits().to_le_bytes()));
        }
        if let Some(e) = &k.easing {
            out.extend_from_slice(e);
        }
    }
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_path(out: &mut Vec<u8>, path: &[String]) {
    put_u32(out, path.len() as u32);
    for name in path {
        put_u32(out, name.len() as u32);
        out.extend_from_slice(name.as_bytes());
    }
}
/// Values of N bytes each, written byte plane by byte plane.
fn put_planes<const N: usize>(out: &mut Vec<u8>, values: impl Iterator<Item = [u8; N]> + Clone) {
    for plane in 0..N {
        out.extend(values.clone().map(|bytes| bytes[plane]));
    }
}

struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        (n <= self.0.len()).then_some(())?;
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn len(&mut self) -> Option<usize> {
        let n = self.u32()? as usize;
        // Every encoded item takes at least a byte: a length past the rest is corrupt.
        (n <= self.0.len()).then_some(n)
    }
    /// A column's length: `keys` values, or one for all of them.
    fn column_len(&mut self, keys: usize) -> Option<usize> {
        let len = self.u32()? as usize;
        (len == keys || (len == 1 && keys > 0)).then_some(len)
    }
    fn path(&mut self) -> Option<Vec<String>> {
        (0..self.len()?)
            .map(|_| {
                let n = self.len()?;
                String::from_utf8(self.take(n)?.to_vec()).ok()
            })
            .collect()
    }
    /// `count` values of N bytes written by `put_planes`.
    fn planes<const N: usize>(&mut self, count: usize) -> Option<Vec<[u8; N]>> {
        let bytes = self.take(count.checked_mul(N)?)?;
        Some((0..count).map(|i| std::array::from_fn(|plane| bytes[plane * count + i])).collect())
    }
    fn f32s(&mut self, count: usize) -> Option<Vec<f32>> {
        Some(self.planes::<4>(count)?.into_iter().map(|b| f32::from_bits(u32::from_le_bytes(b))).collect())
    }
    fn f64s(&mut self, count: usize) -> Option<Vec<f64>> {
        Some(self.planes::<8>(count)?.into_iter().map(|b| f64::from_bits(u64::from_le_bytes(b))).collect())
    }
    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_bits(u64::from_le_bytes(self.take(8)?.try_into().ok()?)))
    }
    fn keys(&mut self, times: &Rc<[f64]>) -> Option<Keys> {
        match self.u8()? {
            0 => {
                let frames = match self.u8()? {
                    0 => Frames::Run { start: self.u32()?, len: self.u32()? },
                    1 => {
                        let n = self.len()?;
                        let bytes = self.take(n.checked_mul(2)?)?;
                        Frames::Short(bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect())
                    }
                    2 => {
                        let n = self.len()?;
                        let bytes = self.take(n.checked_mul(4)?)?;
                        Frames::Long(bytes.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect())
                    }
                    _ => return None,
                };
                let n = frames.len();
                let flags = self.u8()?;
                let len = self.column_len(n)?;
                let rotation = self.f32s(len.checked_mul(6)?)?;
                let rotation = rotation.chunks_exact(6).map(|r| std::array::from_fn(|i| r[i])).collect();
                let position = if flags & 1 != 0 {
                    let len = self.column_len(n)?;
                    let p = self.f32s(len.checked_mul(3)?)?;
                    Some(p.chunks_exact(3).map(|p| [p[0], p[1], p[2]]).collect())
                } else {
                    None
                };
                let weight = if flags & 2 != 0 {
                    let len = self.column_len(n)?;
                    Some(self.f32s(len)?.into())
                } else {
                    None
                };
                let mask_weight = if flags & 4 != 0 {
                    let len = self.column_len(n)?;
                    Some(self.f32s(len)?.into())
                } else {
                    None
                };
                let easing = if flags & 8 != 0 {
                    let len = self.column_len(n)?;
                    Some(self.take(len)?.into())
                } else {
                    None
                };
                (flags < 16).then_some(())?;
                Some(Keys::Narrow(Columns {
                    times: times.clone(),
                    frames,
                    rotation,
                    position,
                    weight,
                    mask_weight,
                    easing,
                }))
            }
            1 => {
                let n = self.len()?;
                let keys = (0..n)
                    .map(|_| {
                        let mut v = [0.; 15];
                        for slot in &mut v {
                            *slot = self.f64()?;
                        }
                        let frame_index = self.u32()?;
                        let [style, direction] = [self.u8()?, self.u8()?];
                        Some(Key {
                            time: v[0],
                            frame: KeyFrame {
                                position: [v[1], v[2], v[3]],
                                rotation: std::array::from_fn(|i| v[4 + i]),
                            },
                            weight: v[13],
                            mask_weight: v[14],
                            frame_index,
                            style,
                            direction,
                        })
                    })
                    .collect::<Option<Box<[Key]>>>()?;
                Some(Keys::Wide(keys))
            }
            _ => None,
        }
    }
    fn number_keys(&mut self, times: &Rc<[f64]>) -> Option<NumberKeys> {
        let n = self.len()?;
        let bytes = self.take(n.checked_mul(4)?)?;
        let frames = bytes.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
        let values = self.f64s(n)?.into();
        let flags = self.u8()?;
        let weights = if flags & 1 != 0 { Some(self.f64s(n)?.into()) } else { None };
        let easing = if flags & 2 != 0 { Some(self.take(n)?.into()) } else { None };
        (flags < 4).then_some(())?;
        Some(NumberKeys { times: times.clone(), frames, values, weights, easing })
    }
}
