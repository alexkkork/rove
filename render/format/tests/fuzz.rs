//! Random and damaged bytes against the stream's readers: `decode` (RSC1
//! frames), `mesh::decode` (RSM1 blobs) and `Scene::apply` never panic, keep
//! what they build proportional to the bytes they were given, and whatever
//! they accept the writer can write again.
//!
//! The renderer runs these readers in the browser (WebAssembly built with
//! `panic = "abort"`), where a panic ends the 3D view, so every input either
//! decodes or is refused with an error. `ROVE_FUZZ_ROUNDS=<n>` runs n times
//! as many inputs (the default takes a few seconds).
use rove_scene_format::{
    self as format, mesh, quat, Atmosphere, Frame, Lighting, Look, MeshKind, MeshRef, Pose, Record, Scene, Shape, Sky,
    Writer, FLAG_MORE, FLAG_RESET, HEADER_BYTES, MAGIC,
};

/// xorshift64*: the same inputs on every run.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.max(1))
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
    fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.byte()).collect()
    }
    /// A float that is often awkward: zero, huge, tiny, negative, non-finite.
    fn float(&mut self) -> f32 {
        match self.below(12) {
            0 => 0.0,
            1 => -0.0,
            2 => f32::MAX,
            3 => f32::MIN_POSITIVE,
            4 => 1.0e30,
            5 => -1.0e30,
            6 => f32::NAN,
            7 => f32::INFINITY,
            _ => (self.next() as i32 as f32) / 65536.0,
        }
    }
    fn vec3(&mut self) -> [f32; 3] {
        [self.float(), self.float(), self.float()]
    }
    fn text(&mut self) -> String {
        let n = self.below(300) as usize;
        let bytes = self.bytes(n);
        // Text of every kind: ASCII, multi-byte characters, replacement characters.
        match self.below(3) {
            0 => bytes.iter().map(|b| (b % 95 + 32) as char).collect(),
            1 => String::from_utf8_lossy(&bytes).into_owned(),
            _ => "✓é😀".repeat(n / 7 + 1),
        }
    }
}

fn rounds() -> u64 {
    std::env::var("ROVE_FUZZ_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(1).max(1)
}

fn look(rng: &mut Rng) -> Look {
    Look {
        shape: Shape::from_u8(rng.below(8) as u8).unwrap(),
        flags: rng.next() as u16,
        size: rng.vec3(),
        color: [rng.byte(), rng.byte(), rng.byte()],
        transparency: rng.byte(),
        reflectance: rng.byte(),
        material: rng.next() as u16,
    }
}

fn pose(rng: &mut Rng) -> Pose {
    Pose { position: rng.vec3(), rotation: [rng.float(), rng.float(), rng.float(), rng.float()] }
}

fn id(rng: &mut Rng) -> u32 {
    // Mostly a few ids, so records meet the parts they name.
    if rng.chance(8) {
        rng.next() as u32
    } else {
        rng.below(40) as u32
    }
}

fn record(rng: &mut Rng) -> Record {
    match rng.below(14) {
        0 | 1 => Record::PartNew { id: id(rng), look: look(rng), pose: pose(rng), group: id(rng), name: rng.text(), instance: rng.text() },
        2 | 3 => Record::PartPose { id: id(rng), pose: pose(rng) },
        4 => Record::PartLook { id: id(rng), look: look(rng) },
        5 => Record::PartMesh {
            id: id(rng),
            mesh: MeshRef {
                kind: MeshKind::from_u8(rng.below(4) as u8).unwrap(),
                mesh_type: rng.byte(),
                mesh: rng.next(),
                texture: rng.next(),
                scale: rng.vec3(),
                offset: rng.vec3(),
                vertex_color: rng.vec3(),
            },
        },
        6 => Record::PartDel { id: id(rng) },
        7 => Record::Character {
            id: id(rng),
            local: rng.chance(2),
            root: id(rng),
            head: id(rng),
            health: rng.float(),
            max_health: rng.float(),
            team_color: [rng.byte(), rng.byte(), rng.byte()],
            name: rng.text(),
            display_name: rng.text(),
        },
        8 => Record::CharacterDel { id: id(rng) },
        9 => Record::Lighting(Lighting {
            clock_time: rng.float(),
            sun_direction: rng.vec3(),
            brightness: rng.float(),
            ambient: rng.vec3(),
            outdoor_ambient: rng.vec3(),
            color_shift_top: rng.vec3(),
            fog_start: rng.float(),
            fog_end: rng.float(),
            fog_color: rng.vec3(),
            exposure_compensation: rng.float(),
            environment_diffuse_scale: rng.float(),
            environment_specular_scale: rng.float(),
            global_shadows: rng.chance(2),
            technology: rng.byte(),
        }),
        10 => Record::Sky(Sky {
            present: rng.chance(2),
            faces: [rng.next(), rng.next(), rng.next(), rng.next(), rng.next(), rng.next()],
            sun_texture: rng.next(),
            moon_texture: rng.next(),
            sun_angular_size: rng.float(),
            moon_angular_size: rng.float(),
            star_count: rng.next() as u16,
            celestial_bodies_shown: rng.chance(2),
        }),
        11 => Record::Atmosphere(Atmosphere {
            present: rng.chance(2),
            density: rng.float(),
            offset: rng.float(),
            color: rng.vec3(),
            decay: rng.vec3(),
            glare: rng.float(),
            haze: rng.float(),
        }),
        12 => {
            if rng.chance(2) {
                Record::Camera { pose: pose(rng), fov: rng.float() }
            } else {
                Record::Focus { position: rng.vec3(), radius: rng.float() }
            }
        }
        _ => {
            // A record kind from a later version (any tag the reader doesn't know).
            let tag = loop {
                let t = rng.byte();
                if !matches!(t, 0x01..=0x05 | 0x10 | 0x11 | 0x20..=0x22 | 0x30 | 0x31) {
                    break t;
                }
            };
            let n = rng.below(200) as usize;
            Record::Unknown { tag, payload: rng.bytes(n) }
        }
    }
}

fn frame(rng: &mut Rng) -> Frame {
    let n = rng.below(60) as usize;
    Frame {
        flags: [0, FLAG_RESET, FLAG_MORE, FLAG_RESET | FLAG_MORE, rng.byte()][rng.below(5) as usize],
        generation: rng.below(4) as u32,
        cursor: rng.next(),
        records: (0..n).map(|_| record(rng)).collect(),
    }
}

/// One random edit: flip bits, overwrite, cut, grow, repeat a slice, or set a
/// length or count field to an extreme.
fn mutate(rng: &mut Rng, bytes: &mut Vec<u8>) {
    let len = bytes.len();
    match rng.below(9) {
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
            let extra = rng.below(64) as usize;
            let junk = rng.bytes(extra);
            let at = rng.below(len as u64 + 1) as usize;
            bytes.splice(at..at, junk);
        }
        4 if len > 1 => {
            let a = rng.below(len as u64) as usize;
            let b = (a + rng.below(64) as usize).min(len);
            let piece = bytes[a..b].to_vec();
            let at = rng.below(len as u64 + 1) as usize;
            bytes.splice(at..at, piece);
        }
        5 | 6 if len >= 4 => {
            // A u16 or u32 field (a record length, the record count, a vertex
            // count) set to a boundary value.
            let wide = rng.chance(2);
            let width = if wide { 4 } else { 2 };
            let at = rng.below((len - width + 1) as u64) as usize;
            let value: u32 = [0, 1, 2, 0x7f, 0xff, 0xffff, 0x1_0000, 0x00ff_ffff, u32::MAX, len as u32, (len as u32).wrapping_sub(1)]
                [rng.below(11) as usize];
            bytes[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
        }
        7 if len > 0 => {
            let a = rng.below(len as u64) as usize;
            let b = (a + rng.below(16) as usize).min(len);
            bytes.drain(a..b);
        }
        _ => {
            if len > 0 {
                let i = rng.below(len as u64) as usize;
                bytes[i] = bytes[i].wrapping_add(1);
            }
        }
    }
}

/// What a decoded frame may hold for the bytes it came from.
fn check_bounded(bytes: &[u8], frame: &Frame) {
    // Each record takes at least its tag and length (3 bytes).
    assert!(frame.records.len() <= bytes.len().saturating_sub(HEADER_BYTES) / 3, "{} records from {} bytes", frame.records.len(), bytes.len());
    // Strings come from at most 255 bytes each (a replacement character is 3 bytes).
    let text: usize = frame
        .records
        .iter()
        .map(|r| match r {
            Record::PartNew { name, instance, .. } => name.len() + instance.len(),
            Record::Character { name, display_name, .. } => name.len() + display_name.len(),
            Record::Unknown { payload, .. } => payload.len(),
            _ => 0,
        })
        .sum();
    assert!(text <= bytes.len() * 3, "{text} bytes of text from {} bytes", bytes.len());
    for r in &frame.records {
        let rotation = match r {
            Record::PartNew { pose, .. } | Record::PartPose { pose, .. } | Record::Camera { pose, .. } => Some(pose.rotation),
            _ => None,
        };
        if let Some(q) = rotation {
            let len = q.iter().map(|v| v * v).sum::<f32>().sqrt();
            assert!(q.iter().all(|v| v.is_finite()) && (len - 1.0).abs() < 1e-3, "rotation {q:?}");
        }
    }
}

/// Whatever the reader accepts, the writer writes again, and that reads back.
fn check_rewrites(frame: &Frame) {
    let again = format::encode(frame);
    let back = format::decode(&again).unwrap_or_else(|e| panic!("a decoded frame didn't read back: {e}"));
    assert_eq!(back.records.len(), frame.records.len());
    assert_eq!((back.flags, back.generation, back.cursor), (frame.flags, frame.generation, frame.cursor));
}

#[test]
fn noise_is_refused_or_read_never_a_panic() {
    let mut rng = Rng::new(0x5eed_0001);
    let mut scene = Scene::new();
    let mut accepted = 0;
    for _ in 0..20_000 * rounds() {
        let n = rng.below(600) as usize;
        let mut bytes = rng.bytes(n);
        // Often a real header, so the noise reaches the records.
        if rng.chance(2) && bytes.len() >= 6 {
            bytes[..4].copy_from_slice(&MAGIC);
            bytes[4] = 1;
            if bytes.len() >= HEADER_BYTES && rng.chance(2) {
                let count = rng.below(8) as u32;
                bytes[20..24].copy_from_slice(&count.to_le_bytes());
            }
        }
        if let Ok(frame) = format::decode(&bytes) {
            accepted += 1;
            check_bounded(&bytes, &frame);
            check_rewrites(&frame);
            scene.apply(&frame);
        }
        let _ = mesh::decode(&bytes);
    }
    assert!(accepted > 0, "no noise input ever decoded: the header trick isn't reaching the records");
}

/// Applies a frame and checks the scene holds no more than frames put there
/// since it last started over.
fn apply_counted(scene: &mut Scene, frame: &Frame, created: &mut usize) {
    if frame.reset() || frame.generation != scene.generation {
        *created = 0;
    }
    *created += frame.records.iter().filter(|r| matches!(r, Record::PartNew { .. } | Record::Character { .. })).count();
    scene.apply(frame);
    assert!(scene.parts.len() + scene.characters.len() <= *created, "{} parts and characters from {created} records", scene.parts.len() + scene.characters.len());
}

#[test]
fn damaged_frames_are_refused_or_read_never_a_panic() {
    let mut rng = Rng::new(0x5eed_0002);
    let mut scene = Scene::new();
    let mut created = 0usize;
    let (mut accepted, mut refused) = (0u64, 0u64);
    for _ in 0..4_000 * rounds() {
        let original = frame(&mut rng);
        let bytes = format::encode(&original);
        // Undamaged, a frame reads back as it was written (floats as the wire keeps them).
        let clean = format::decode(&bytes).expect("a written frame reads back");
        assert_eq!(clean.records.len(), original.records.len());
        check_rewrites(&clean);
        apply_counted(&mut scene, &clean, &mut created);
        let mut damaged = bytes.clone();
        for _ in 0..1 + rng.below(4) {
            mutate(&mut rng, &mut damaged);
        }
        match format::decode(&damaged) {
            Ok(frame) => {
                accepted += 1;
                check_bounded(&damaged, &frame);
                check_rewrites(&frame);
                apply_counted(&mut scene, &frame, &mut created);
            }
            Err(_) => refused += 1,
        }
    }
    assert!(accepted > 0 && refused > 0, "accepted {accepted}, refused {refused}");
}

#[test]
fn the_writer_keeps_its_budget_with_any_record() {
    let mut rng = Rng::new(0x5eed_0003);
    for _ in 0..2_000 * rounds() {
        let limit = HEADER_BYTES + rng.below(4096) as usize;
        let mut w = Writer::new(rng.byte(), rng.next() as u32, rng.next(), limit);
        for _ in 0..rng.below(200) {
            let r = record(&mut rng);
            let fits = w.room() >= format::record_len(&r).min(3 + u16::MAX as usize);
            let pushed = w.push(&r);
            assert_eq!(pushed, fits, "push answered {pushed} with {} free for a {}-byte record", w.room(), format::record_len(&r));
            assert!(w.len() <= limit);
        }
        let count = w.count();
        let bytes = w.finish();
        assert!(bytes.len() <= limit);
        let frame = format::decode(&bytes).expect("a budgeted frame reads back");
        assert_eq!(frame.records.len() as u32, count);
    }
}

fn mesh_of(rng: &mut Rng) -> mesh::Mesh {
    let most = if rng.chance(20) { 70_000 } else { 300 };
    let n = 1 + rng.below(most) as usize;
    let normals = rng.chance(2);
    let uvs = rng.chance(2);
    let m = 3 * rng.below(200) as usize;
    mesh::Mesh {
        positions: (0..n).map(|_| [rng.float(), rng.float(), rng.float()].map(|v| if v.is_finite() { v } else { 1.0 })).collect(),
        normals: if normals { (0..n).map(|_| rng.vec3()).collect() } else { Vec::new() },
        uvs: if uvs { (0..n).map(|_| [rng.float(), rng.float()]).collect() } else { Vec::new() },
        indices: (0..m).map(|_| rng.below(n as u64) as u32).collect(),
    }
}

fn check_mesh(bytes: &[u8], m: &mesh::Mesh) {
    let n = m.positions.len();
    assert!(n <= mesh::MAX_VERTICES as usize && n <= bytes.len() / 12, "{n} vertices from {} bytes", bytes.len());
    assert!(m.indices.len() <= bytes.len() / 2 && m.indices.len() % 3 == 0);
    assert!(m.indices.iter().all(|i| (*i as usize) < n));
    assert!(m.normals.is_empty() || m.normals.len() == n);
    assert!(m.uvs.is_empty() || m.uvs.len() == n);
    assert!(m.positions.iter().flatten().all(|v| v.is_finite()));
}

#[test]
fn damaged_meshes_are_refused_or_read_never_a_panic() {
    let mut rng = Rng::new(0x5eed_0004);
    let (mut accepted, mut refused) = (0u64, 0u64);
    for _ in 0..1_500 * rounds() {
        let original = mesh_of(&mut rng);
        let bytes = mesh::encode(&original).expect("a valid mesh encodes");
        let clean = mesh::decode(&bytes).expect("a written mesh reads back");
        assert_eq!((clean.positions.len(), clean.indices.len()), (original.positions.len(), original.indices.len()));
        check_mesh(&bytes, &clean);
        let mut damaged = bytes;
        for _ in 0..1 + rng.below(4) {
            mutate(&mut rng, &mut damaged);
        }
        match mesh::decode(&damaged) {
            Ok(m) => {
                accepted += 1;
                check_mesh(&damaged, &m);
                assert!(mesh::encode(&m).is_ok(), "a decoded mesh encodes again");
            }
            Err(_) => refused += 1,
        }
    }
    assert!(accepted > 0 && refused > 0, "accepted {accepted}, refused {refused}");
}

#[test]
fn claimed_counts_never_allocate_more_than_the_bytes_hold() {
    // Headers that promise the most records and vertices a reader accepts,
    // with nothing after them: refused at once, nothing big allocated (the
    // readers reserve by the bytes they have, not by the count they read).
    let mut header = Vec::new();
    header.extend_from_slice(&MAGIC);
    header.extend_from_slice(&[1, 0, 0, 0]);
    header.extend_from_slice(&7u32.to_le_bytes());
    header.extend_from_slice(&9u64.to_le_bytes());
    header.extend_from_slice(&format::MAX_RECORDS.to_le_bytes());
    assert_eq!(format::decode(&header), Err(format::Error::Truncated));
    let mut too_many = header.clone();
    too_many[20..24].copy_from_slice(&(format::MAX_RECORDS + 1).to_le_bytes());
    assert_eq!(format::decode(&too_many), Err(format::Error::TooLarge));
    let mut blob = Vec::new();
    blob.extend_from_slice(&mesh::MAGIC);
    blob.extend_from_slice(&[1, mesh::FLAG_NORMALS | mesh::FLAG_UVS | mesh::FLAG_U32, 0, 0]);
    blob.extend_from_slice(&mesh::MAX_VERTICES.to_le_bytes());
    blob.extend_from_slice(&mesh::MAX_INDICES.to_le_bytes());
    blob.extend_from_slice(&[0; 24]);
    assert_eq!(mesh::decode(&blob), Err(format::Error::Truncated));
    let started = std::time::Instant::now();
    for _ in 0..1000 {
        let _ = format::decode(&header);
        let _ = mesh::decode(&blob);
    }
    assert!(started.elapsed().as_secs_f64() < 2.0, "refusing a short header took {:?} for 1000", started.elapsed());
}

#[test]
fn rotations_from_any_bits_are_unit_quaternions() {
    let mut rng = Rng::new(0x5eed_0005);
    for _ in 0..50_000 * rounds() {
        let packed = [rng.next() as i16, rng.next() as i16, rng.next() as i16, rng.next() as i16];
        let q = quat::unpack(packed);
        let len = q.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!(q.iter().all(|v| v.is_finite()) && (len - 1.0).abs() < 1e-3 && q[3] >= 0.0, "{packed:?} -> {q:?}");
        let m = [rng.float(), rng.float(), rng.float(), rng.float(), rng.float(), rng.float(), rng.float(), rng.float(), rng.float()];
        let q = quat::from_matrix(m);
        let len = q.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!(q.iter().all(|v| v.is_finite()) && (len - 1.0).abs() < 1e-3, "{m:?} -> {q:?}");
    }
}
