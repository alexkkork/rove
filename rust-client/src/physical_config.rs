//! The collision hulls Roblox replicates for a MeshPart or a union
//! (`TriangleMeshPart.PhysicalConfigData`, a SharedString).
//!
//! Version 8 (RobloxPlayer `sub_102AAA3E4`, Dec 2026): `"CSGPHS"`, a u32
//! version (8), a format byte (at most 7), a pad byte, then one zstd frame.
//! The frame holds nine u32s (hull count, vertex count, triangle count, the
//! largest hull's vertex and triangle counts, the byte length of the explicit
//! meshes, the connectivity bit count, its byte length and the vertex byte
//! length), the hulls' bounding box (min and max, six f32s), then the three
//! blocks in that order. Explicit meshes come first; each further hull is
//! Edgebreaker-coded (`sub_102AB9C34`): symbols are `0` (C, a new vertex) or
//! `1` and two more bits (4 S, 5 L, 6 R, 7 E); a hull ends at the E that
//! closes its last open S, and has three vertices plus one per C, taken in
//! order from the vertex block. Each hull is convex, so its points are all the
//! touch and spatial-query solvers need. Points are in the part's space at the
//! size the box describes; a resized part scales them by Size / box size.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::Arc,
};

use serde_json::Value;

pub type Point = [f64; 3];

#[derive(Debug, Clone, PartialEq)]
pub struct Hulls {
    /// The hulls' bounding box in the part's space.
    pub min: Point,
    pub max: Point,
    /// Convex point sets, in the part's space at `max - min` size.
    pub hulls: Vec<Vec<Point>>,
}

impl Hulls {
    /// The hulls in the space of a part of `size` centred on its CFrame:
    /// the box maps onto the part's box.
    pub fn scaled_to(&self, size: Point) -> Vec<Vec<Point>> {
        let mut scale = [1.; 3];
        let mut center = [0.; 3];
        for i in 0..3 {
            let extent = self.max[i] - self.min[i];
            scale[i] = if extent > 1e-9 { size[i] / extent } else { 1. };
            center[i] = (self.max[i] + self.min[i]) / 2.;
        }
        self.hulls
            .iter()
            .map(|hull| {
                hull.iter()
                    .map(|p| [0, 1, 2].map(|i| (p[i] - center[i]) * scale[i]))
                    .collect()
            })
            .collect()
    }
}

const MAX_HULLS: usize = 4096;
const MAX_VERTICES: usize = 1 << 20;
const MAX_EXPANDED: usize = 64 << 20;

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(offset..offset + 4)?.try_into().ok()?))
}
fn f32_at(data: &[u8], offset: usize) -> Option<f64> {
    let v = f32::from_le_bytes(data.get(offset..offset + 4)?.try_into().ok()?) as f64;
    v.is_finite().then_some(v)
}

/// Decode version-8 PhysicalConfigData. `None` for any other version or a
/// payload that does not parse (the caller falls back to the part's box).
pub fn decode(raw: &[u8]) -> Option<Hulls> {
    if raw.len() < 12 || &raw[..6] != b"CSGPHS" || u32_at(raw, 6)? != 8 || raw[10] > 7 {
        return None;
    }
    let mut data = Vec::new();
    {
        use std::io::Read;
        let decoder = zstd::stream::read::Decoder::new(&raw[12..]).ok()?;
        decoder.take(MAX_EXPANDED as u64 + 1).read_to_end(&mut data).ok()?;
    }
    if data.len() > MAX_EXPANDED || data.len() < 60 {
        return None;
    }
    let header: Vec<usize> = (0..9).map(|i| u32_at(&data, i * 4).map(|v| v as usize)).collect::<Option<_>>()?;
    let (coded_hulls, explicit_len, bits, bits_len, vertex_len) =
        (header[0], header[5], header[6], header[7], header[8]);
    let min = [f32_at(&data, 36)?, f32_at(&data, 40)?, f32_at(&data, 44)?];
    let max = [f32_at(&data, 48)?, f32_at(&data, 52)?, f32_at(&data, 56)?];
    let body = &data[60..];
    if explicit_len % 4 != 0
        || bits_len % 4 != 0
        || vertex_len % 12 != 0
        || explicit_len.checked_add(bits_len)?.checked_add(vertex_len)? != body.len()
        || bits_len / 4 < bits.div_ceil(32)
        || coded_hulls > MAX_HULLS
    {
        return None;
    }
    let mut hulls = explicit_meshes(&body[..explicit_len])?;
    let words: Vec<u32> =
        (0..bits_len / 4).map(|i| u32_at(&body[explicit_len..], i * 4)).collect::<Option<_>>()?;
    let vertex_block = &body[explicit_len + bits_len..];
    let vertex_count = vertex_len / 12;
    if vertex_count > MAX_VERTICES {
        return None;
    }
    let mut reader = Bits { words: &words, total: bits, position: 0 };
    let mut next_vertex = 0usize;
    for _ in 0..coded_hulls {
        let count = reader.hull_vertex_count()?;
        let end = next_vertex.checked_add(count).filter(|e| *e <= vertex_count)?;
        let hull = (next_vertex..end)
            .map(|v| Some([f32_at(vertex_block, v * 12)?, f32_at(vertex_block, v * 12 + 4)?, f32_at(vertex_block, v * 12 + 8)?]))
            .collect::<Option<Vec<_>>>()?;
        hulls.push(hull);
        next_vertex = end;
    }
    if hulls.is_empty() || hulls.len() > MAX_HULLS {
        return None;
    }
    Some(Hulls { min, max, hulls })
}

/// The explicit meshes (`sub_102ABA3B0`): an index table then a vertex
/// table, each a u32 count of offsets, the offsets (from 0, not decreasing)
/// and the u32 indices or f32 coordinates they delimit. Only the vertices
/// matter for a convex hull.
fn explicit_meshes(block: &[u8]) -> Option<Vec<Vec<Point>>> {
    if block.is_empty() {
        return Some(Vec::new());
    }
    let table = |at: usize| -> Option<(Vec<usize>, usize, usize)> {
        let n = u32_at(block, at)? as usize;
        if n == 0 || n > MAX_HULLS + 1 {
            return None;
        }
        let offsets: Vec<usize> =
            (0..n).map(|i| u32_at(block, at + 4 + i * 4).map(|v| v as usize)).collect::<Option<_>>()?;
        if offsets[0] != 0 || offsets.windows(2).any(|w| w[1] < w[0]) {
            return None;
        }
        let data = at + 4 + n * 4;
        let len = *offsets.last()?;
        (data + len * 4 <= block.len()).then_some((offsets, data, data + len * 4))
    };
    let (index_offsets, _, after_indices) = table(0)?;
    let (vertex_offsets, vertex_data, end) = table(after_indices)?;
    if end != block.len() || index_offsets.len() != vertex_offsets.len() {
        return None;
    }
    vertex_offsets
        .windows(2)
        .map(|w| {
            if (w[1] - w[0]) % 3 != 0 || w[1] == w[0] {
                return None;
            }
            (w[0] / 3..w[1] / 3)
                .map(|v| {
                    let at = vertex_data + v * 12;
                    Some([f32_at(block, at)?, f32_at(block, at + 4)?, f32_at(block, at + 8)?])
                })
                .collect()
        })
        .collect()
}

struct Bits<'a> {
    words: &'a [u32],
    total: usize,
    position: usize,
}

impl Bits<'_> {
    /// Bits are read from the top of each little-endian u32; the last word
    /// holds only the remaining bits, at its bottom (`sub_102AB9934`).
    fn bit(&mut self) -> Option<bool> {
        if self.position >= self.total {
            return None;
        }
        let word = self.position / 32;
        let width = if word + 1 == self.words.len() { self.total - 32 * word } else { 32 };
        let shift = width.checked_sub(1 + self.position % 32)?;
        self.position += 1;
        Some(self.words.get(word)? >> shift & 1 == 1)
    }
    fn symbol(&mut self) -> Option<u8> {
        if !self.bit()? {
            return Some(0);
        }
        let high = if self.bit()? { 6 } else { 4 };
        Some(high | u8::from(self.bit()?))
    }
    fn hull_vertex_count(&mut self) -> Option<usize> {
        let (mut open, mut vertices) = (1usize, 3usize);
        loop {
            match self.symbol()? {
                0 => vertices += 1,
                4 => open += 1,
                7 => {
                    open -= 1;
                    if open == 0 {
                        return Some(vertices);
                    }
                }
                _ => {}
            }
            if vertices > MAX_VERTICES {
                return None;
            }
        }
    }
}

/// The bytes of a received binary property (`$bytes_hex`, or text when the
/// bytes happened to be UTF-8).
pub fn bytes(value: &Value) -> Option<Vec<u8>> {
    if let Some(text) = value.as_str() {
        return Some(text.as_bytes().to_vec());
    }
    let hex = value.get("$bytes_hex")?.as_str()?;
    if hex.len() % 2 != 0 {
        return None;
    }
    hex.as_bytes()
        .chunks_exact(2)
        .map(|c| Some(((c[0] as char).to_digit(16)? * 16 + (c[1] as char).to_digit(16)?) as u8))
        .collect()
}

thread_local! {
    static CACHE: RefCell<HashMap<u64, Option<Arc<Hulls>>>> = RefCell::new(HashMap::new());
}

/// Decoded hulls for a PhysicalConfigData value, memoised by content (the
/// same mesh appears on many parts and is asked for every frame).
#[allow(dead_code)]
pub fn hulls(value: &Value) -> Option<Arc<Hulls>> {
    collision_hulls(value, None)
}

pub(crate) fn fidelity(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v["$enum"].as_i64()).or_else(|| v["$enum"]["value"].as_i64())
}

/// Hull uses a single support set across all pieces. Keep it separate
/// from the detailed decomposition even when both parts share the asset.
pub(crate) fn collision_hulls(value: &Value, mode: Option<i64>) -> Option<Arc<Hulls>> {
    if mode == Some(2) { return None; }
    let combined = mode == Some(1);
    let raw = bytes(value)?;
    let key = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        raw.hash(&mut hasher);
        combined.hash(&mut hasher);
        hasher.finish()
    };
    if let Some(hit) = CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let decoded = decode(&raw).map(|mut data| {
        if combined && data.hulls.len() > 1 {
            data.hulls = vec![data.hulls.into_iter().flatten().collect()];
        }
        Arc::new(data)
    });
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 4096 {
            c.clear();
        }
        c.insert(key, decoded.clone());
    });
    decoded
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn platform_hex(kind:u8)->String {
        let ramp=kind==3;
        // Version 8 explicit vertex tables for two separate platforms.
        let count=if ramp {14} else {16};
        let mut words=vec![3u32,0,0,0,3,0,24,count*3];
        for x in [-3f32,1.] {
            for i in 0..8 {
                if ramp && x>0. && i&6==2 {continue;}
                let mut p=[x+2.*(i&1) as f32,((i>>1)&1) as f32,2.*((i>>2)&1) as f32];
                if kind==5 && x>0. && p[1]>0. {p[2]=0.75+0.25*p[2];}
                words.extend(p.map(f32::to_bits));
            }
        }
        let mut data=vec![0u32,count,0,8,0,words.len() as u32*4,0,0,0];
        data.extend([-3f32,0.,0.,3.,1.,2.].map(f32::to_bits));
        data.extend(words);
        let mut raw=b"CSGPHS\x08\0\0\0\x02\0".to_vec();
        let bytes:Vec<_>=data.into_iter().flat_map(u32::to_le_bytes).collect();
        raw.extend(zstd::stream::encode_all(bytes.as_slice(),1).unwrap());
        assert_eq!(crate::physical_config::decode(&raw).unwrap().hulls.len(),2);
        raw.iter().map(|b|format!("{b:02x}")).collect()
    }

    /// weird strict dad's Workspace.House.HouseHitbox (a 69 x 25 x 59 union),
    /// received live on 6 Dec 2026.
    pub(crate) const HOUSE_HITBOX: &str = concat!(
        "43534750485308000000020028b52ffd600c02050c00540f060000003a0000005c0000000c0000001400b218b8020000f046",
        "0ac266544bc11eabebc1f2460a4266544b4104b1eb4172ab5528bc3d29de42b9dda2a528b7dd5a505e9f6f7b02007b438a41",
        "344a4b4100c0bc3a0000803665542c3b983fbc840f415a284132a56b410040de3af8943d10a33aa118ce40344ae866770440",
        "8a4166544bc10586000080b600f0a2ba702a4102b16b00803500f05d3b80bc3ae04d8a4164544b41ec820f90e53a36450a42",
        "00000036bd15c44004b1eb419832414164101bd0bc6b8036000000001eabebc136a504404b414136a59007983f805dbb34a5",
        "ec31c141d28879bf27e523f0460ac236a5ebc150a8210ea232480b52a33d03a05030739b03415c8a482b52d31c90e9326e07",
        "5dedd7d7fae5feffb0b6fb900372e10deb4e84a29d717ec8fe9c58702019b638fc1c117739fece839893ffc8a43e01da6d25",
        "ae83f2c7ff7dc87ca193ee37d7ec582353f767ce86ad3203e1357fe8ac1ccb3c679258aaf388a207b1c59c8f736e2ea571b8",
        "6acb6bc11435",
    );

    pub(crate) fn house_hitbox() -> Vec<u8> {
        bytes(&serde_json::json!({"$bytes_hex": HOUSE_HITBOX})).unwrap()
    }

    #[test]
    fn a_union_s_hulls_decode_from_its_physical_config_data() {
        let hulls = decode(&house_hitbox()).expect("version 8 decodes");
        let counts: Vec<usize> = hulls.hulls.iter().map(Vec::len).collect();
        assert_eq!(counts, [12, 8, 8, 9, 10, 11]);
        assert!((hulls.max[0] - 34.569).abs() < 1e-3 && (hulls.min[1] + 12.708).abs() < 1e-3);
        // The third hull is the box between x 17.3 and 34.6, z 0 and 9.
        let third = &hulls.hulls[2];
        let lo = |i: usize| third.iter().map(|p| p[i]).fold(f64::MAX, f64::min);
        let hi = |i: usize| third.iter().map(|p| p[i]).fold(f64::MIN, f64::max);
        assert!((lo(0) - 17.288).abs() < 1e-2 && (hi(0) - 34.568).abs() < 1e-2);
        assert!((lo(2) - 0.002).abs() < 1e-2 && (hi(2) - 8.969).abs() < 1e-2);
        // Scaling to double the size doubles the points.
        let scaled = hulls.scaled_to([138.27711, 50.83242, 117.84575]);
        assert!((scaled[5].iter().map(|p| p[0]).fold(f64::MAX, f64::min) + 69.138).abs() < 1e-2);
        // Older versions, other data and truncated frames are not hulls.
        let mut v7 = house_hitbox();
        v7[6] = 7;
        assert_eq!(decode(&v7), None);
        assert_eq!(decode(b"CSGPHS\0\0\0\0BLOCK"), None);
        let raw = house_hitbox();
        assert_eq!(decode(&raw[..raw.len() - 20]), None);
        assert!(hulls_of_hex_value_are_memoised());
    }

    fn hulls_of_hex_value_are_memoised() -> bool {
        let value = serde_json::json!({"$bytes_hex": HOUSE_HITBOX});
        let a = hulls(&value).unwrap();
        let b = hulls(&value).unwrap();
        Arc::ptr_eq(&a, &b)
    }
}
