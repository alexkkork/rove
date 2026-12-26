//! The 3D view's mesh reader against damaged and random Roblox mesh files:
//! `meshes::blob` (the engine's `decode_mesh` for versions 1.00-5.00, then
//! the RSM1 limits) refuses or reads every input without a panic, in time
//! proportional to its size, and what it accepts is a mesh the renderer can
//! draw. Mesh bytes come from Roblox's asset delivery (anyone can upload a
//! mesh), and a panic here would end the session worker's fetch thread.
//! `ROVE_FUZZ_ROUNDS=<n>` runs n times as many inputs.
use super::meshes;
use crate::scene_format::mesh as rsm;
use std::time::{Duration, Instant};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
    /// Mostly ordinary coordinates; now and then one a mesh may not hold
    /// (NaN, infinite, past 1e8), which makes the whole mesh refused.
    fn float(&mut self) -> f32 {
        match self.below(400) {
            0 => f32::NAN,
            1 => f32::INFINITY,
            2 => 1.0e9,
            3 => -1.0e-30,
            4..=20 => 0.0,
            _ => (self.next() as i32 as f32) / 1.0e7,
        }
    }
}

fn rounds() -> u64 {
    std::env::var("ROVE_FUZZ_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(1).max(1)
}

fn u16le(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn u32le(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// Version 1.00 or 1.01: text, nine vectors a face.
fn text_mesh(rng: &mut Rng) -> Vec<u8> {
    let version = if rng.chance(2) { "version 1.00" } else { "version 1.01" };
    let faces = 1 + rng.below(40);
    let mut s = format!("{version}\n{faces}\n");
    for _ in 0..faces * 9 {
        let n = |rng: &mut Rng| match rng.below(5) {
            0 => format!("{}", rng.below(100)),
            1 => format!("{:.3}", (rng.next() as i32 as f64) / 1e6),
            2 => format!("{:e}", (rng.next() as i32 as f64) / 1e3),
            3 => format!(" -{} ", rng.below(9)),
            _ => format!("{}", (rng.next() as i16 as f64) / 7.0),
        };
        s.push_str(&format!("[{},{},{}]", n(rng), n(rng), n(rng)));
    }
    if rng.chance(4) {
        s = s.replace('\n', "\r\n");
    }
    s.into_bytes()
}

fn vertices(rng: &mut Rng, out: &mut Vec<u8>, n: u32, stride: usize) {
    for _ in 0..n {
        let start = out.len();
        for _ in 0..8 {
            out.extend_from_slice(&rng.float().to_le_bytes());
        }
        while out.len() < start + stride {
            out.push(rng.byte());
        }
    }
}

fn faces(rng: &mut Rng, out: &mut Vec<u8>, n: u32, f: u32) {
    for _ in 0..f * 3 {
        u32le(out, rng.below(n as u64) as u32);
    }
}

fn lod_table(rng: &mut Rng, out: &mut Vec<u8>, f: u32, lods: u16) {
    let mut at = 0u32;
    for i in 0..lods {
        if i > 0 {
            at = (at + rng.below((f - at) as u64 + 1) as u32).min(f);
        }
        u32le(out, at);
    }
}

/// Version 2.00: 12-byte header, 36 or 40-byte vertices.
fn v2_mesh(rng: &mut Rng) -> Vec<u8> {
    let stride = if rng.chance(2) { 36 } else { 40 };
    let (n, f) = (3 + rng.below(60) as u32, 1 + rng.below(60) as u32);
    let mut out = b"version 2.00\n".to_vec();
    u16le(&mut out, 12);
    out.push(stride as u8);
    out.push(12);
    u32le(&mut out, n);
    u32le(&mut out, f);
    vertices(rng, &mut out, n, stride);
    faces(rng, &mut out, n, f);
    out
}

/// Version 3.00 or 3.01: 16-byte header and a LOD table.
fn v3_mesh(rng: &mut Rng) -> Vec<u8> {
    let version = if rng.chance(2) { "version 3.00\n" } else { "version 3.01\n" };
    let stride = if rng.chance(2) { 36 } else { 40 };
    let (n, f, lods) = (3 + rng.below(60) as u32, 1 + rng.below(60) as u32, rng.below(5) as u16);
    let mut out = version.as_bytes().to_vec();
    u16le(&mut out, 16);
    out.push(stride as u8);
    out.push(12);
    u16le(&mut out, 4);
    u16le(&mut out, lods);
    u32le(&mut out, n);
    u32le(&mut out, f);
    vertices(rng, &mut out, n, stride);
    faces(rng, &mut out, n, f);
    lod_table(rng, &mut out, f, lods);
    out
}

/// Version 4.00, 4.01 or 5.00: LODs, bones with names, skinning subsets
/// and (5.00) FACS data.
fn modern_mesh(rng: &mut Rng) -> Vec<u8> {
    let version = ["version 4.00\n", "version 4.01\n", "version 5.00\n"][rng.below(3) as usize];
    let v5 = version.starts_with("version 5");
    let (n, f, lods) = (3 + rng.below(50) as u32, 1 + rng.below(50) as u32, rng.below(4) as u16);
    let bones = if rng.chance(2) { 0 } else { 1 + rng.below(6) as u16 };
    let subsets = if bones == 0 { 0 } else { 1 + rng.below(3) as u16 };
    let mut names = Vec::new();
    let mut offsets = Vec::new();
    for b in 0..bones {
        offsets.push(names.len() as u32);
        names.extend_from_slice(format!("Bone{b}").as_bytes());
        if !rng.chance(5) {
            names.push(0);
        }
    }
    let facs = if v5 { rng.below(40) as u32 } else { 0 };
    let mut out = version.as_bytes().to_vec();
    u16le(&mut out, if v5 { 32 } else { 24 });
    u16le(&mut out, rng.below(3) as u16);
    u32le(&mut out, n);
    u32le(&mut out, f);
    u16le(&mut out, lods);
    u16le(&mut out, bones);
    u32le(&mut out, names.len() as u32);
    u16le(&mut out, subsets);
    out.push(rng.byte());
    out.push(0);
    if v5 {
        u32le(&mut out, 0);
        u32le(&mut out, facs);
    }
    vertices(rng, &mut out, n, 40);
    if bones > 0 {
        for _ in 0..n {
            for _ in 0..4 {
                out.push(rng.below(30) as u8);
            }
            for _ in 0..4 {
                out.push(rng.byte());
            }
        }
    }
    faces(rng, &mut out, n, f);
    lod_table(rng, &mut out, f, lods);
    for b in 0..bones as usize {
        u32le(&mut out, offsets[b]);
        u16le(&mut out, if b == 0 { u16::MAX } else { rng.below(b as u64) as u16 });
        u16le(&mut out, u16::MAX);
        out.extend_from_slice(&rng.float().to_le_bytes());
        for _ in 0..12 {
            out.extend_from_slice(&rng.float().to_le_bytes());
        }
    }
    out.extend_from_slice(&names);
    for _ in 0..subsets {
        u32le(&mut out, 0);
        u32le(&mut out, f);
        u32le(&mut out, 0);
        u32le(&mut out, n);
        u32le(&mut out, rng.below(30) as u32);
        for _ in 0..26 {
            u16le(&mut out, if rng.chance(3) { u16::MAX } else { rng.below(bones as u64 + 2) as u16 });
        }
    }
    for _ in 0..facs {
        out.push(rng.byte());
    }
    out
}

fn mesh_file(rng: &mut Rng) -> Vec<u8> {
    match rng.below(4) {
        0 => text_mesh(rng),
        1 => v2_mesh(rng),
        2 => v3_mesh(rng),
        _ => modern_mesh(rng),
    }
}

/// One random edit (bits, bytes, cuts, junk, repeated slices, a count or
/// offset field set to an extreme).
fn mutate(rng: &mut Rng, bytes: &mut Vec<u8>) {
    let len = bytes.len();
    match rng.below(8) {
        0 if len > 0 => {
            let i = rng.below(len as u64) as usize;
            bytes[i] ^= 1 << rng.below(8);
        }
        1 if len > 0 => {
            let i = rng.below(len as u64) as usize;
            bytes[i] = rng.byte();
        }
        2 => bytes.truncate(rng.below(len as u64 + 1) as usize),
        3 => {
            let at = rng.below(len as u64 + 1) as usize;
            let junk: Vec<u8> = (0..rng.below(48)).map(|_| rng.byte()).collect();
            bytes.splice(at..at, junk);
        }
        4 if len > 1 => {
            let a = rng.below(len as u64) as usize;
            let b = (a + rng.below(80) as usize).min(len);
            let piece = bytes[a..b].to_vec();
            let at = rng.below(len as u64 + 1) as usize;
            bytes.splice(at..at, piece);
        }
        5 | 6 if len >= 17 => {
            // Header fields (counts, sizes, offsets) are early in the file.
            let wide = rng.chance(2);
            let width = if wide { 4 } else { 2 };
            let near = (len - width).min(if rng.chance(2) { 48 } else { len - width });
            let at = rng.below(near as u64 + 1) as usize;
            let value: u32 = [0, 1, 3, 12, 16, 24, 32, 36, 40, 0xff, 0xffff, 0x1_0000, 65_537, 100_000, 100_001, 200_000, 200_001, u32::MAX, u32::MAX / 12]
                [rng.below(19) as usize];
            bytes[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
        }
        _ if len > 0 => {
            let a = rng.below(len as u64) as usize;
            let b = (a + rng.below(16) as usize).min(len);
            bytes.drain(a..b);
        }
        _ => {}
    }
}

/// Reads one input; panics name the input so a failure can be replayed.
fn read(bytes: &[u8], slowest: &mut Duration) -> Result<(Vec<u8>, u32, u32), String> {
    let started = Instant::now();
    let result = std::panic::catch_unwind(|| meshes::blob(bytes)).unwrap_or_else(|_| {
        panic!("meshes::blob panicked on {} bytes: {:02x?}", bytes.len(), &bytes[..bytes.len().min(256)])
    });
    let took = started.elapsed();
    if took > *slowest {
        *slowest = took;
    }
    if let Ok((blob, vertices, triangles)) = &result {
        assert!(*vertices as usize <= meshes::MAX_VERTICES && blob.len() <= meshes::MAX_BLOB);
        let mesh = rsm::decode(blob).unwrap_or_else(|e| panic!("an accepted mesh's RSM1 doesn't read back: {e}"));
        assert_eq!((mesh.positions.len() as u32, mesh.triangles() as u32), (*vertices, *triangles));
        assert!(mesh.positions.iter().flatten().all(|v| v.is_finite()));
        assert!(mesh.indices.iter().all(|i| (*i as usize) < mesh.positions.len()));
    }
    result
}

#[test]
fn every_mesh_version_reads_back_through_the_blob_limits() {
    let mut rng = Rng(0x6d65_7368_0001);
    let mut slowest = Duration::ZERO;
    let mut ok = [0u32; 4];
    for _ in 0..400 {
        let kind = rng.below(4) as usize;
        let bytes = match kind {
            0 => text_mesh(&mut rng),
            1 => v2_mesh(&mut rng),
            2 => v3_mesh(&mut rng),
            _ => modern_mesh(&mut rng),
        };
        // Generated floats include NaN and infinities (refused as a whole); the rest read.
        if read(&bytes, &mut slowest).is_ok() {
            ok[kind] += 1;
        }
    }
    assert!(ok.iter().all(|n| *n > 0), "every version should read at least once: {ok:?}");
}

#[test]
fn damaged_meshes_are_refused_or_read_never_a_panic() {
    let mut rng = Rng(0x6d65_7368_0002);
    let mut slowest = Duration::ZERO;
    let (mut accepted, mut refused) = (0u64, 0u64);
    for _ in 0..6_000 * rounds() {
        let mut bytes = mesh_file(&mut rng);
        for _ in 0..1 + rng.below(4) {
            mutate(&mut rng, &mut bytes);
        }
        match read(&bytes, &mut slowest) {
            Ok(_) => accepted += 1,
            Err(_) => refused += 1,
        }
    }
    assert!(accepted > 0 && refused > 0, "accepted {accepted}, refused {refused}");
    assert!(slowest < Duration::from_millis(250), "the slowest small mesh took {slowest:?}");
}

#[test]
fn noise_after_a_mesh_header_is_refused_never_a_panic() {
    let mut rng = Rng(0x6d65_7368_0003);
    let mut slowest = Duration::ZERO;
    let headers: [&[u8]; 9] = [
        b"version 1.00\n", b"version 1.01\n", b"version 2.00\n", b"version 3.00\n", b"version 3.01\n", b"version 4.00\n",
        b"version 4.01\n", b"version 5.00\n", b"version 1.00\r\n",
    ];
    for _ in 0..20_000 * rounds() {
        let mut bytes = if rng.chance(8) { Vec::new() } else { headers[rng.below(9) as usize].to_vec() };
        let n = rng.below(400);
        bytes.extend((0..n).map(|_| rng.byte()));
        let _ = read(&bytes, &mut slowest);
    }
    assert!(slowest < Duration::from_millis(250), "the slowest noise input took {slowest:?}");
}

#[test]
fn big_and_extreme_meshes_stay_within_the_blob_limits() {
    let mut slowest = Duration::ZERO;
    // The most faces a text mesh may claim, with nothing behind the claim.
    assert!(read(b"version 1.00\n200000\n", &mut slowest).is_err());
    assert!(read(b"version 1.01\n200001\n[0,0,0]", &mut slowest).is_err());
    // A binary mesh at the engine reader's vertex limit (100 000) reads, but
    // is over the 3D view's 65 536 and comes back "too large", not a panic.
    let n = 100_000u32;
    let mut big = b"version 2.00\n".to_vec();
    u16le(&mut big, 12);
    big.push(36);
    big.push(12);
    u32le(&mut big, n);
    u32le(&mut big, 1);
    for i in 0..n {
        for v in [i as f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0] {
            big.extend_from_slice(&v.to_le_bytes());
        }
        big.extend_from_slice(&[0; 4]);
    }
    for i in [0u32, 1, 2] {
        u32le(&mut big, i);
    }
    let error = read(&big, &mut slowest).unwrap_err();
    assert_eq!(error, "This mesh is too large to show");
    // Counts past the reader's limits (vertices, faces, LODs, bones) with a
    // body that is too short for them: refused at once.
    for (vertices, faces) in [(u32::MAX, 1), (100_001, 1), (3, u32::MAX), (3, 200_001), (u32::MAX / 36, u32::MAX / 12)] {
        let mut m = b"version 2.00\n".to_vec();
        u16le(&mut m, 12);
        m.push(36);
        m.push(12);
        u32le(&mut m, vertices);
        u32le(&mut m, faces);
        m.extend_from_slice(&[0; 64]);
        assert!(read(&m, &mut slowest).is_err());
    }
    let mut modern = b"version 5.00\n".to_vec();
    for v in [32u16, 0] {
        u16le(&mut modern, v);
    }
    u32le(&mut modern, 3);
    u32le(&mut modern, 1);
    for v in [256u16, u16::MAX] {
        u16le(&mut modern, v);
    }
    u32le(&mut modern, u32::MAX);
    u16le(&mut modern, u16::MAX);
    modern.extend_from_slice(&[0, 0]);
    u32le(&mut modern, 0);
    u32le(&mut modern, u32::MAX);
    modern.extend_from_slice(&[0; 200]);
    assert!(read(&modern, &mut slowest).is_err());
    assert!(slowest < Duration::from_secs(2), "the slowest took {slowest:?}");
}
