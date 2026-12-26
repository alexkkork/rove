//! Synthetic scenes for the demo's fixtures and the golden-image tests: every
//! shape, many materials, transparency, Neon, meshes (one that fails), and
//! blocky characters walking about. No real players: the names are made up.
//!
//! `showcase()`, `sunset()` and `city(parts)` return recordings in the same
//! format the session worker's recorder writes (`recording.rs`).

use crate::recording::{Event, Meta, Recording};
use glam::{Mat3, Quat, Vec3};
use rove_scene_format::{
    self as fmt, mesh, part_flags, Atmosphere, Lighting, Look, MeshKind, MeshRef, Pose, Record, Shape, Sky, Writer, FLAG_MORE, FLAG_RESET,
};
use std::f32::consts::{PI, TAU};

/// A deterministic random sequence (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }
}

#[derive(Clone, Copy, Debug)]
struct Cf {
    p: Vec3,
    r: Quat,
}

impl Cf {
    fn at(p: Vec3) -> Cf {
        Cf { p, r: Quat::IDENTITY }
    }
    fn new(p: Vec3, r: Quat) -> Cf {
        Cf { p, r }
    }
    fn then(self, o: Cf) -> Cf {
        Cf { p: self.p + self.r * o.p, r: (self.r * o.r).normalize() }
    }
    fn pose(self) -> Pose {
        Pose { position: self.p.to_array(), rotation: fmt::quat::normalize(self.r.to_array()) }
    }
}

/// A camera's rotation looking along `look` (its -Z), Y up.
fn looking(look: Vec3) -> Quat {
    let back = -look.normalize();
    let right = Vec3::Y.cross(back).normalize_or(Vec3::X);
    let up = back.cross(right);
    Quat::from_mat3(&Mat3::from_cols(right, up, back)).normalize()
}

#[derive(Clone, Copy)]
enum Motion {
    Still(Cf),
    /// Up and down around `base` (an elevator).
    Bob { base: Cf, height: f32, period: f32 },
    /// Turning about Y.
    Spin { base: Cf, rate: f32 },
    /// Back and forth between `a` and `b` (a car).
    Slide { a: Vec3, b: Vec3, period: f32, phase: f32 },
    /// One limb of a character.
    Limb { ch: usize, limb: usize },
}

struct Part {
    id: u32,
    look: Look,
    name: String,
    group: u32,
    mesh: Option<MeshRef>,
    motion: Motion,
}

#[derive(Clone, Copy)]
enum Path {
    Circle { centre: Vec3, radius: f32, speed: f32, phase: f32 },
    Line { a: Vec3, b: Vec3, speed: f32 },
    Idle { at: Vec3, facing: f32, jump: bool },
}

struct Character {
    id: u32,
    name: String,
    display: String,
    local: bool,
    team: [u8; 3],
    path: Path,
    parts: [u32; 7],
}

// Limbs: root, torso, head, left arm, right arm, left leg, right leg.
const LIMBS: [(&str, [f32; 3]); 7] = [
    ("HumanoidRootPart", [2.0, 2.0, 1.0]),
    ("Torso", [2.0, 2.0, 1.0]),
    ("Head", [2.0, 1.0, 1.0]),
    ("Left Arm", [1.0, 2.0, 1.0]),
    ("Right Arm", [1.0, 2.0, 1.0]),
    ("Left Leg", [1.0, 2.0, 1.0]),
    ("Right Leg", [1.0, 2.0, 1.0]),
];

impl Character {
    /// The root's CFrame at `t` seconds and whether it is walking.
    fn root(&self, t: f32) -> (Cf, bool) {
        match self.path {
            Path::Circle { centre, radius, speed, phase } => {
                let a = phase + t * speed / radius;
                let p = centre + Vec3::new(a.cos() * radius, 3.0, a.sin() * radius);
                // Walking counter-clockwise seen from above: facing along the tangent.
                let tangent = Vec3::new(-a.sin(), 0.0, a.cos()) * speed.signum();
                (Cf::new(p, looking(tangent)), true)
            }
            Path::Line { a, b, speed } => {
                let len = (b - a).length().max(0.01);
                let s = (t * speed) % (2.0 * len);
                let (u, dir) = if s < len { (s / len, b - a) } else { (2.0 - s / len, a - b) };
                (Cf::new(a.lerp(b, u) + Vec3::Y * 3.0, looking(dir)), true)
            }
            Path::Idle { at, facing, jump } => {
                let hop = if jump { ((t * 2.2).sin().max(0.0)).powf(0.7) * 4.0 } else { 0.0 };
                (Cf::new(at + Vec3::Y * (3.0 + hop), Quat::from_rotation_y(facing)), false)
            }
        }
    }

    fn limb(&self, t: f32, limb: usize) -> Cf {
        let (root, walking) = self.root(t);
        let swing = if walking { (t * TAU * 1.5).sin() * 0.7 } else { (t * 1.3).sin() * 0.06 };
        let at = |pivot: [f32; 3], angle: f32| root.then(Cf::new(Vec3::from(pivot), Quat::from_rotation_x(angle))).then(Cf::at(Vec3::new(0.0, -0.5, 0.0)));
        match limb {
            0 | 1 => root,
            2 => root.then(Cf::at(Vec3::new(0.0, 1.5, 0.0))),
            3 => at([-1.5, 0.5, 0.0], swing),
            4 => at([1.5, 0.5, 0.0], -swing),
            5 => root.then(Cf::new(Vec3::new(-0.5, -1.0, 0.0), Quat::from_rotation_x(-swing))).then(Cf::at(Vec3::new(0.0, -1.0, 0.0))),
            _ => root.then(Cf::new(Vec3::new(0.5, -1.0, 0.0), Quat::from_rotation_x(swing))).then(Cf::at(Vec3::new(0.0, -1.0, 0.0))),
        }
    }
}

/// A scene being built.
struct Synth {
    parts: Vec<Part>,
    chars: Vec<Character>,
    meshes: Vec<(u64, f64, Option<mesh::Mesh>)>,
    lighting: Lighting,
    sky: Sky,
    atmosphere: Atmosphere,
    next: u32,
    focus: Vec3,
}

fn look(shape: Shape, size: [f32; 3], color: [u8; 3], material: u16) -> Look {
    Look { shape, flags: part_flags::CAST_SHADOW | part_flags::ANCHORED, size, color, transparency: 0, reflectance: 0, material }
}

impl Synth {
    fn new(clock: f32) -> Synth {
        let a = (clock / 24.0) * TAU - PI / 2.0;
        let sun = Vec3::new(-a.cos() * 0.82, a.sin(), 0.42).normalize();
        Synth {
            parts: vec![],
            chars: vec![],
            meshes: vec![],
            lighting: Lighting { clock_time: clock, sun_direction: sun.to_array(), ..Lighting::default() },
            sky: Sky { present: true, sun_angular_size: 21.0, moon_angular_size: 11.0, star_count: 3000, celestial_bodies_shown: true, ..Sky::default() },
            atmosphere: Atmosphere::default(),
            next: 1,
            focus: Vec3::ZERO,
        }
    }

    fn id(&mut self) -> u32 {
        let id = self.next;
        self.next += 1;
        id
    }

    fn add(&mut self, name: &str, look: Look, motion: Motion) -> u32 {
        let id = self.id();
        self.parts.push(Part { id, look, name: name.to_string(), group: 0, mesh: None, motion });
        id
    }

    fn still(&mut self, name: &str, look: Look, at: Vec3) -> u32 {
        self.add(name, look, Motion::Still(Cf::at(at)))
    }

    fn with_mesh(&mut self, id: u32, mesh: MeshRef) {
        if let Some(p) = self.parts.iter_mut().find(|p| p.id == id) {
            p.mesh = Some(mesh);
            if mesh.kind == MeshKind::MeshPart {
                p.look.shape = Shape::Mesh;
            }
        }
    }

    /// A MeshPart's `scale` is Size / MeshSize, as the worker sends it (0 when the
    /// mesh isn't known, like a mesh the worker couldn't decode).
    fn mesh_part_scales(&mut self) {
        for p in &mut self.parts {
            let Some(m) = p.mesh.as_mut() else { continue };
            if m.kind != MeshKind::MeshPart {
                continue;
            }
            m.scale = match self.meshes.iter().find(|(id, _, _)| *id == m.mesh).and_then(|(_, _, mesh)| mesh.as_ref()) {
                Some(mesh) => {
                    let (lo, hi) = mesh.bounds();
                    let mut s = [0.0f32; 3];
                    for k in 0..3 {
                        s[k] = if hi[k] - lo[k] > 1e-5 { p.look.size[k] / (hi[k] - lo[k]) } else { 0.0 };
                    }
                    s
                }
                None => [0.0; 3],
            };
        }
    }

    fn character(&mut self, name: &str, display: &str, local: bool, team: [u8; 3], path: Path, colors: [[u8; 3]; 3]) -> usize {
        let index = self.chars.len();
        let id = index as u32 + 1;
        let mut parts = [0u32; 7];
        for (limb, (limb_name, size)) in LIMBS.iter().enumerate() {
            let color = match limb {
                1 => colors[1],
                5 | 6 => colors[2],
                _ => colors[0],
            };
            let mut flags = part_flags::CAST_SHADOW | part_flags::CHARACTER;
            if local {
                flags |= part_flags::LOCAL_CHARACTER;
            }
            let look = Look { shape: Shape::Block, flags, size: *size, color, transparency: if limb == 0 { 255 } else { 0 }, reflectance: 0, material: 256 };
            let pid = self.id();
            self.parts.push(Part { id: pid, look, name: limb_name.to_string(), group: id, mesh: None, motion: Motion::Limb { ch: index, limb } });
            parts[limb] = pid;
            if limb == 2 {
                self.parts.last_mut().unwrap().mesh = Some(MeshRef { kind: MeshKind::SpecialMesh, mesh_type: 0, mesh: 0, texture: 0, scale: [1.25; 3], offset: [0.0; 3], vertex_color: [1.0; 3] });
            }
        }
        self.chars.push(Character { id, name: name.to_string(), display: display.to_string(), local, team, path, parts });
        index
    }

    fn pose_at(&self, part: &Part, t: f32) -> Pose {
        match part.motion {
            Motion::Still(cf) => cf.pose(),
            Motion::Bob { base, height, period } => Cf::new(base.p + Vec3::Y * (((t / period) * TAU).sin() * 0.5 + 0.5) * height, base.r).pose(),
            Motion::Spin { base, rate } => Cf::new(base.p, base.r * Quat::from_rotation_y(t * rate)).pose(),
            Motion::Slide { a, b, period, phase } => {
                let u = ((t / period + phase) % 1.0) * 2.0;
                let u = if u > 1.0 { 2.0 - u } else { u };
                let dir = if (t / period + phase) % 1.0 < 0.5 { b - a } else { a - b };
                Cf::new(a.lerp(b, u), looking(dir)).pose()
            }
            Motion::Limb { ch, limb } => self.chars[ch].limb(t, limb).pose(),
        }
    }

    fn moving(part: &Part) -> bool {
        !matches!(part.motion, Motion::Still(_))
    }

    fn character_record(&self, c: &Character, t: f32) -> Record {
        let health = if c.name == "Builder_3" { 60.0 + 40.0 * ((t * 0.4).sin() * 0.5 + 0.5) } else { 100.0 };
        Record::Character { id: c.id, local: c.local, root: c.parts[0], head: c.parts[2], health: health.round(), max_health: 100.0, team_color: c.team, name: c.name.clone(), display_name: c.display.clone() }
    }

    fn camera_record(&self, t: f32) -> Option<Record> {
        let c = self.chars.iter().find(|c| c.local)?;
        let (root, _) = c.root(t);
        let behind = root.r * Vec3::new(0.0, 0.0, 1.0);
        let eye = root.p + behind * 13.0 + Vec3::Y * 5.0;
        let target = root.p + Vec3::Y * 1.5;
        Some(Record::Camera { pose: Cf::new(eye, looking(target - eye)).pose(), fov: 70.0 })
    }

    /// Records `seconds` of the scene at `hz` pulls a second.
    fn record(mut self, seconds: f32, hz: f32, budget: usize) -> Recording {
        self.mesh_part_scales();
        let generation = 1;
        let mut cursor = 1u64;
        let mut events = Vec::new();
        // The first snapshot: lighting, characters and their parts first, then the rest by distance.
        let focus = self.chars.iter().find(|c| c.local).map(|c| c.root(0.0).0.p).unwrap_or(self.focus);
        self.focus = focus;
        let mut snapshot: Vec<Record> = vec![
            Record::Lighting(self.lighting),
            Record::Sky(self.sky),
            Record::Atmosphere(self.atmosphere),
            Record::Focus { position: focus.to_array(), radius: 384.0 },
        ];
        let mut order: Vec<usize> = (0..self.parts.len()).collect();
        order.sort_by(|&a, &b| {
            let (pa, pb) = (&self.parts[a], &self.parts[b]);
            let da = if pa.group != 0 { -1.0 } else { (Vec3::from(self.pose_at(pa, 0.0).position) - focus).length() };
            let db = if pb.group != 0 { -1.0 } else { (Vec3::from(self.pose_at(pb, 0.0).position) - focus).length() };
            da.total_cmp(&db).then(pa.id.cmp(&pb.id))
        });
        for c in &self.chars {
            snapshot.push(self.character_record(c, 0.0));
        }
        for i in order {
            let p = &self.parts[i];
            snapshot.push(Record::PartNew { id: p.id, look: p.look, pose: self.pose_at(p, 0.0), group: p.group, name: p.name.clone(), instance: format!("synth:{}", p.id) });
            if let Some(m) = p.mesh {
                snapshot.push(Record::PartMesh { id: p.id, mesh: m });
            }
        }
        if let Some(cam) = self.camera_record(0.0) {
            snapshot.push(cam);
        }
        let mut t_ms = 0.0f64;
        let mut first = true;
        let mut rest = snapshot.as_slice();
        while !rest.is_empty() {
            let mut w = Writer::new(if first { FLAG_RESET } else { 0 }, generation, cursor, budget);
            let mut n = 0;
            while n < rest.len() && w.push(&rest[n]) {
                n += 1;
            }
            if n == 0 {
                // A record bigger than the budget gets a frame of its own.
                w = Writer::new(if first { FLAG_RESET } else { 0 }, generation, cursor, usize::MAX);
                w.push(&rest[0]);
                n = 1;
            }
            rest = &rest[n..];
            let more = !rest.is_empty();
            if more {
                w.set_flags(if first { FLAG_RESET | FLAG_MORE } else { FLAG_MORE });
            }
            events.push(Event::Frame { t: t_ms, bytes: w.finish(), more });
            cursor += 1;
            t_ms += 6.0;
            first = false;
        }
        for (id, at, mesh) in &self.meshes {
            match mesh {
                Some(m) => events.push(Event::Mesh { t: *at, id: *id, bytes: mesh::encode(m).expect("synthetic meshes are valid") }),
                None => events.push(Event::MeshFailed { t: *at, id: *id, error: "That mesh could not be decoded".into() }),
            }
        }
        let steps = (seconds * hz) as u32;
        let dt = 1000.0 / hz as f64;
        for k in 1..=steps {
            let t = k as f64 * dt;
            let ts = t as f32 / 1000.0;
            let mut records: Vec<Record> = self.parts.iter().filter(|p| Self::moving(p)).map(|p| Record::PartPose { id: p.id, pose: self.pose_at(p, ts) }).collect();
            if let Some(cam) = self.camera_record(ts) {
                records.push(cam);
            }
            if k % 10 == 0 {
                for c in &self.chars {
                    records.push(self.character_record(c, ts));
                }
            }
            events.push(Event::Frame { t, bytes: fmt::encode(&fmt::Frame { flags: 0, generation, cursor, records }), more: false });
            cursor += 1;
        }
        events.sort_by(|a, b| a.t().total_cmp(&b.t()));
        let end = events.last().map(Event::t).unwrap_or(0.0);
        events.push(Event::End { t: end });
        Recording { meta: Meta { place_id: 0, seconds: seconds as f64, radius: 384.0, lightweight: false }, events }
    }
}

/// A torus (ring), R = 1, r = 0.35, with normals.
pub fn torus_mesh() -> mesh::Mesh {
    let (big, small, segs, sides) = (1.0f32, 0.35f32, 40u32, 18u32);
    let mut m = mesh::Mesh::default();
    for i in 0..=segs {
        let a = i as f32 / segs as f32 * TAU;
        for j in 0..=sides {
            let b = j as f32 / sides as f32 * TAU;
            let n = Vec3::new(a.cos() * b.cos(), b.sin(), a.sin() * b.cos());
            let p = Vec3::new(a.cos() * big, 0.0, a.sin() * big) + n * small;
            m.positions.push(p.to_array());
            m.normals.push(n.to_array());
            m.uvs.push([i as f32 / segs as f32, j as f32 / sides as f32]);
        }
    }
    let row = sides + 1;
    for i in 0..segs {
        for j in 0..sides {
            let a = i * row + j;
            let b = a + row;
            m.indices.extend([a, a + 1, b, a + 1, b + 1, b]);
        }
    }
    m
}

/// A lumpy rock without normals (the viewer makes them).
pub fn rock_mesh() -> mesh::Mesh {
    let (segs, rings) = (20u32, 12u32);
    let mut rng = Rng(0x5eed_1234_abcd);
    let mut m = mesh::Mesh::default();
    let bumps: Vec<f32> = (0..((segs + 1) * (rings + 1))).map(|_| rng.range(0.82, 1.12)).collect();
    for r in 0..=rings {
        let phi = r as f32 / rings as f32 * PI;
        for s in 0..=segs {
            let theta = s as f32 / segs as f32 * TAU;
            // Seams (s == segs, poles) reuse the same bump so the rock stays closed.
            let key = if r == 0 || r == rings { r * (segs + 1) } else { r * (segs + 1) + s % segs };
            let k = bumps[key as usize];
            m.positions.push([phi.sin() * theta.cos() * k * 1.3, phi.cos() * k * 0.8, phi.sin() * theta.sin() * k]);
        }
    }
    let row = segs + 1;
    for r in 0..rings {
        for s in 0..segs {
            let a = r * row + s;
            let b = a + row;
            m.indices.extend([a, b, a + 1, a + 1, b, b + 1]);
        }
    }
    m
}

/// A spire: a cone on a short drum, with normals.
pub fn spire_mesh() -> mesh::Mesh {
    let segs = 24u32;
    let mut m = mesh::Mesh::default();
    let push = |m: &mut mesh::Mesh, p: Vec3, n: Vec3| {
        m.positions.push(p.to_array());
        m.normals.push(n.normalize().to_array());
        (m.positions.len() - 1) as u32
    };
    for i in 0..segs {
        let (a0, a1) = (i as f32 / segs as f32 * TAU, (i + 1) as f32 / segs as f32 * TAU);
        let (c0, s0, c1, s1) = (a0.cos(), a0.sin(), a1.cos(), a1.sin());
        // Drum side.
        let v0 = push(&mut m, Vec3::new(c0, 0.0, s0), Vec3::new(c0, 0.0, s0));
        let v1 = push(&mut m, Vec3::new(c1, 0.0, s1), Vec3::new(c1, 0.0, s1));
        let v2 = push(&mut m, Vec3::new(c1, 0.6, s1), Vec3::new(c1, 0.0, s1));
        let v3 = push(&mut m, Vec3::new(c0, 0.6, s0), Vec3::new(c0, 0.0, s0));
        m.indices.extend([v0, v2, v1, v0, v3, v2]);
        // Cone.
        let slope = |c: f32, s: f32| Vec3::new(c * 4.0, 1.0, s * 4.0);
        let w0 = push(&mut m, Vec3::new(c0, 0.6, s0), slope(c0, s0));
        let w1 = push(&mut m, Vec3::new(c1, 0.6, s1), slope(c1, s1));
        let tip = push(&mut m, Vec3::new(0.0, 4.6, 0.0), slope((c0 + c1) * 0.5, (s0 + s1) * 0.5));
        m.indices.extend([w0, tip, w1]);
        // Base.
        let b0 = push(&mut m, Vec3::new(c0, 0.0, s0), Vec3::NEG_Y);
        let b1 = push(&mut m, Vec3::new(c1, 0.0, s1), Vec3::NEG_Y);
        let bc = push(&mut m, Vec3::ZERO, Vec3::NEG_Y);
        m.indices.extend([bc, b0, b1]);
    }
    m
}

fn mesh_part(kind: MeshKind, id: u64) -> MeshRef {
    MeshRef { kind, mesh_type: if kind == MeshKind::SpecialMesh { 5 } else { 0 }, mesh: id, texture: 0, scale: [1.0; 3], offset: [0.0; 3], vertex_color: [1.0; 3] }
}

/// Every shape, many materials, transparency, Neon, meshes and four
/// characters walking around a plaza (20 s at 10 pulls a second).
pub fn showcase() -> Recording {
    let mut s = Synth::new(14.5);
    s.still("Baseplate", look(Shape::Block, [512.0, 1.0, 512.0], [99, 95, 98], 256), Vec3::new(0.0, -0.5, 0.0));

    // A row of shapes.
    let shapes: [(&str, Shape, [f32; 3], [u8; 3]); 7] = [
        ("Block", Shape::Block, [4.0, 4.0, 4.0], [196, 40, 28]),
        ("Ball", Shape::Ball, [4.0, 4.0, 4.0], [13, 105, 172]),
        ("Cylinder", Shape::Cylinder, [6.0, 4.0, 4.0], [75, 151, 75]),
        ("Wedge", Shape::Wedge, [4.0, 4.0, 6.0], [245, 205, 48]),
        ("CornerWedge", Shape::CornerWedge, [4.0, 4.0, 4.0], [218, 133, 65]),
        ("Truss", Shape::Truss, [2.0, 12.0, 2.0], [163, 162, 165]),
        ("Union", Shape::Union, [5.0, 3.0, 3.0], [107, 50, 124]),
    ];
    for (i, (name, shape, size, color)) in shapes.iter().enumerate() {
        let x = -27.0 + i as f32 * 9.0;
        s.still(name, look(*shape, *size, *color, 256), Vec3::new(x, size[1] * 0.5, -22.0));
    }

    // A row of materials (each a 4-stud block).
    let materials: [(u16, [u8; 3]); 22] = [
        (256, [163, 162, 165]),
        (272, [196, 40, 28]),
        (288, [4, 175, 236]),
        (512, [160, 95, 53]),
        (528, [124, 92, 70]),
        (784, [242, 243, 243]),
        (800, [99, 95, 98]),
        (816, [163, 162, 165]),
        (832, [130, 128, 130]),
        (848, [138, 86, 62]),
        (880, [120, 118, 112]),
        (1280, [75, 151, 75]),
        (1296, [226, 220, 188]),
        (1312, [180, 50, 60]),
        (1088, [163, 162, 165]),
        (1056, [150, 150, 155]),
        (1040, [110, 120, 128]),
        (1072, [200, 200, 205]),
        (1536, [175, 221, 255]),
        (1568, [120, 160, 200]),
        (1584, [80, 200, 255]),
        (804, [70, 60, 58]),
    ];
    for (i, (material, color)) in materials.iter().enumerate() {
        let x = -42.0 + i as f32 * 4.0;
        let mut lk = look(Shape::Block, [3.5, 3.5, 3.5], *color, *material);
        if *material == 1568 {
            lk.transparency = 90;
        }
        s.still(crate::materials::material(*material).name, lk, Vec3::new(x, 1.75, -34.0));
    }

    // Transparency and reflectance.
    for (i, tr) in [0u8, 64, 128, 191].iter().enumerate() {
        let mut lk = look(Shape::Block, [1.0, 7.0, 6.0], [255, 255, 255], 1568);
        lk.transparency = *tr;
        s.still("Pane", lk, Vec3::new(22.0 + i as f32 * 3.0, 3.5, -6.0));
        let mut cube = look(Shape::Block, [3.0, 3.0, 3.0], [255, 89, 89], 256);
        cube.transparency = *tr;
        s.still("Ghost", cube, Vec3::new(22.0 + i as f32 * 4.0, 1.5, 4.0));
    }
    let mut mirror = look(Shape::Ball, [5.0, 5.0, 5.0], [220, 220, 225], 1088);
    mirror.reflectance = 170;
    s.still("Mirror ball", mirror, Vec3::new(36.0, 2.5, 4.0));

    // Neon bars and an arch.
    for (i, c) in [[255, 0, 191], [0, 255, 255], [255, 176, 0]].iter().enumerate() {
        s.still("Neon", look(Shape::Block, [0.6, 9.0, 0.6], *c, 288), Vec3::new(-36.0 + i as f32 * 3.0, 4.5, 6.0));
    }
    s.still("Arch left", look(Shape::Block, [2.0, 10.0, 2.0], [242, 243, 243], 784), Vec3::new(-8.0, 5.0, 30.0));
    s.still("Arch right", look(Shape::Block, [2.0, 10.0, 2.0], [242, 243, 243], 784), Vec3::new(8.0, 5.0, 30.0));
    s.still("Arch top", look(Shape::Block, [18.0, 2.0, 2.0], [242, 243, 243], 784), Vec3::new(0.0, 11.0, 30.0));
    let wedge_roof = s.add("Roof", look(Shape::Wedge, [18.0, 3.0, 4.0], [138, 86, 62], 848), Motion::Still(Cf::new(Vec3::new(0.0, 13.5, 28.0), Quat::IDENTITY)));
    let _ = wedge_roof;

    // Moving things.
    s.add("Elevator", look(Shape::Block, [8.0, 1.0, 8.0], [91, 93, 105], 1056), Motion::Bob { base: Cf::at(Vec3::new(-30.0, 0.5, 20.0)), height: 10.0, period: 6.0 });
    s.add("Spinner", look(Shape::Block, [14.0, 1.0, 1.0], [255, 0, 0], 288), Motion::Spin { base: Cf::at(Vec3::new(30.0, 6.0, 22.0)), rate: 1.4 });

    // Meshes: a ring, a rock and a spire arrive over the first seconds; one fails.
    let ring = s.add("Ring", look(Shape::Mesh, [6.0, 1.4, 6.0], [255, 176, 0], 1088), Motion::Spin { base: Cf::new(Vec3::new(-14.0, 6.0, 12.0), Quat::from_rotation_x(PI / 2.0)), rate: 0.9 });
    s.with_mesh(ring, mesh_part(MeshKind::MeshPart, 1001));
    let rock = s.still("Rock", look(Shape::Mesh, [7.0, 4.0, 5.5], [110, 105, 95], 896), Vec3::new(14.0, 2.0, 14.0));
    s.with_mesh(rock, mesh_part(MeshKind::MeshPart, 1002));
    let spire = s.still("Spire", look(Shape::Block, [2.0, 2.0, 2.0], [242, 243, 243], 272), Vec3::new(-20.0, 0.0, -8.0));
    s.with_mesh(spire, MeshRef { scale: [2.0, 2.0, 2.0], ..mesh_part(MeshKind::SpecialMesh, 1003) });
    let broken = s.still("Broken mesh", look(Shape::Mesh, [3.0, 3.0, 3.0], [255, 102, 204], 256), Vec3::new(20.0, 1.5, -12.0));
    s.with_mesh(broken, mesh_part(MeshKind::MeshPart, 1004));
    s.meshes.push((1001, 1500.0, Some(torus_mesh())));
    s.meshes.push((1002, 2000.0, Some(rock_mesh())));
    s.meshes.push((1003, 2500.0, Some(spire_mesh())));
    s.meshes.push((1004, 1800.0, None));

    // Characters.
    let classic = [[245, 205, 48], [13, 105, 172], [75, 151, 75]];
    s.character("Player1", "Player One", true, [13, 105, 172], Path::Circle { centre: Vec3::new(0.0, 0.0, 6.0), radius: 14.0, speed: 12.0, phase: 0.0 }, classic);
    s.character("Guest_2", "Guest", false, [196, 40, 28], Path::Line { a: Vec3::new(-24.0, 0.0, -10.0), b: Vec3::new(24.0, 0.0, -10.0), speed: 14.0 }, [[204, 142, 105], [196, 40, 28], [40, 40, 40]]);
    s.character("Builder_3", "Builder", false, [245, 205, 48], Path::Idle { at: Vec3::new(-6.0, 0.0, -14.0), facing: 0.6, jump: true }, [[245, 205, 48], [218, 133, 65], [99, 95, 98]]);
    s.character("Noob_4", "Noob", false, [75, 151, 75], Path::Circle { centre: Vec3::new(10.0, 0.0, 18.0), radius: 6.0, speed: -8.0, phase: 1.0 }, [[245, 205, 48], [13, 105, 172], [75, 151, 75]]);
    s.record(20.0, 10.0, 6 * 1024)
}

/// Dusk with an Atmosphere: a short street of buildings, Neon signs, one walker.
pub fn sunset() -> Recording {
    let mut s = Synth::new(17.5);
    s.atmosphere = Atmosphere { present: true, density: 0.32, offset: 0.1, color: [0.78, 0.66, 0.55], decay: [0.42, 0.3, 0.2], glare: 0.4, haze: 1.6 };
    s.lighting.brightness = 2.4;
    s.lighting.outdoor_ambient = [0.45, 0.42, 0.45];
    s.still("Road", look(Shape::Block, [400.0, 1.0, 400.0], [60, 60, 66], 1376), Vec3::new(0.0, -0.5, 0.0));
    let mut rng = Rng(0xdec0_ded5);
    let wall = [[163, 162, 165], [138, 86, 62], [226, 220, 188], [99, 95, 98], [160, 95, 53]];
    for side in [-1.0f32, 1.0] {
        for k in 0..8 {
            let h = rng.range(10.0, 34.0);
            let w = rng.range(10.0, 14.0);
            let c = wall[(rng.next() % wall.len() as u64) as usize];
            let mat = [816u16, 848, 912, 800, 528][(rng.next() % 5) as usize];
            let z = -70.0 + k as f32 * 18.0;
            s.still("Building", look(Shape::Block, [w, h, 14.0], c, mat), Vec3::new(side * 22.0, h * 0.5, z));
            if k % 2 == 0 {
                let neon = [[255, 0, 191], [0, 255, 255], [255, 176, 0]][(k / 2 % 3) as usize];
                s.still("Sign", look(Shape::Block, [0.4, 1.6, 6.0], neon, 288), Vec3::new(side * (22.0 - w * 0.5 - 0.3), h.min(14.0) - 3.0, z));
            }
        }
        for k in 0..10 {
            let z = -80.0 + k as f32 * 18.0;
            // A part cylinder lies along X: stand it up.
            s.add("Lamp post", look(Shape::Cylinder, [8.0, 0.5, 0.5], [40, 40, 40], 1088), Motion::Still(Cf::new(Vec3::new(side * 12.0, 4.0, z), Quat::from_rotation_z(PI / 2.0))));
            s.still("Lamp", look(Shape::Ball, [1.2, 1.2, 1.2], [255, 220, 160], 288), Vec3::new(side * 12.0, 8.4, z));
        }
    }
    s.character("Player1", "Player One", true, [13, 105, 172], Path::Line { a: Vec3::new(-3.0, 0.0, -50.0), b: Vec3::new(3.0, 0.0, 60.0), speed: 14.0 }, [[245, 205, 48], [13, 105, 172], [75, 151, 75]]);
    s.record(8.0, 10.0, 8 * 1024)
}

/// A city of about `parts` parts on a grid (performance tests), a few of them moving.
pub fn city(parts: usize) -> Recording {
    let mut s = Synth::new(13.0);
    s.still("Ground", look(Shape::Block, [2048.0, 1.0, 2048.0], [75, 151, 75], 1280), Vec3::new(0.0, -0.5, 0.0));
    let mut rng = Rng(0xc17e_5eed);
    let per_block = 2;
    let blocks = parts.saturating_sub(60) / per_block;
    let side = (blocks as f32).sqrt().ceil() as i32;
    let colors = [[163, 162, 165], [242, 243, 243], [138, 86, 62], [99, 95, 98], [13, 105, 172], [226, 220, 188], [160, 95, 53], [91, 93, 105]];
    let mats = [256u16, 272, 816, 848, 1088, 1568, 800, 528];
    let mut placed = 0;
    'grid: for gx in 0..side {
        for gz in 0..side {
            if placed >= blocks {
                break 'grid;
            }
            placed += 1;
            let x = (gx - side / 2) as f32 * 14.0;
            let z = (gz - side / 2) as f32 * 14.0;
            let h = rng.range(4.0, 40.0) * if (gx - side / 2).abs() < 4 && (gz - side / 2).abs() < 4 { 2.0 } else { 1.0 };
            let c = colors[(rng.next() % colors.len() as u64) as usize];
            let m = mats[(rng.next() % mats.len() as u64) as usize];
            let mut lk = look(Shape::Block, [10.0, h, 10.0], c, m);
            if m == 1568 {
                lk.transparency = 70;
            }
            s.still("Tower", lk, Vec3::new(x, h * 0.5, z));
            let roof = if rng.unit() < 0.3 { Shape::Wedge } else { Shape::Block };
            s.still("Roof", look(roof, [10.5, 1.5, 10.5], [99, 95, 98], 800), Vec3::new(x, h + 0.75, z));
        }
    }
    for k in 0..12 {
        let lane = (k as f32 - 6.0) * 14.0 + 7.0;
        let (a, b) = (Vec3::new(lane, 1.0, -120.0), Vec3::new(lane, 1.0, 120.0));
        s.add("Car", look(Shape::Block, [4.0, 2.0, 8.0], colors[k % colors.len()], 272), Motion::Slide { a, b, period: 12.0 + k as f32, phase: k as f32 * 0.37 });
    }
    s.character("Player1", "Player One", true, [13, 105, 172], Path::Circle { centre: Vec3::new(7.0, 0.0, 7.0), radius: 30.0, speed: 14.0, phase: 0.0 }, [[245, 205, 48], [13, 105, 172], [75, 151, 75]]);
    s.record(10.0, 10.0, 256 * 1024)
}

/// The fixtures the demo ships: (file name, recording).
pub fn fixtures() -> Vec<(&'static str, Recording)> {
    vec![("showcase.jsonl", showcase()), ("sunset.jsonl", sunset())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rove_scene_format::Scene;

    fn play(rec: &Recording, until: f64) -> Scene {
        let mut scene = Scene::new();
        for e in &rec.events {
            if e.t() > until {
                break;
            }
            if let Event::Frame { bytes, .. } = e {
                scene.apply(&fmt::decode(bytes).unwrap());
            }
        }
        scene
    }

    #[test]
    fn the_showcase_snapshot_comes_in_parts_and_then_moves() {
        let rec = showcase();
        let frames: Vec<&Event> = rec.events.iter().filter(|e| matches!(e, Event::Frame { .. })).collect();
        let first = fmt::decode(match frames[0] { Event::Frame { bytes, .. } => bytes, _ => unreachable!() }).unwrap();
        assert!(first.reset() && first.more(), "the snapshot is split");
        let scene = play(&rec, 50.0);
        assert!(scene.parts.len() > 60, "{} parts", scene.parts.len());
        assert_eq!(scene.characters.len(), 4);
        assert_eq!(scene.local_character().map(|c| c.name.as_str()), Some("Player1"));
        assert_eq!(scene.mesh_ids(), vec![1001, 1002, 1003, 1004]);
        let later = play(&rec, 5000.0);
        let root = scene.local_character().unwrap().root;
        assert_ne!(scene.parts[&root].pose.position, later.parts[&root].pose.position, "the local character walks");
        assert!(rec.events.iter().any(|e| matches!(e, Event::MeshFailed { id: 1004, .. })));
        assert!(rec.events.iter().any(|e| matches!(e, Event::Mesh { id: 1001, .. })));
    }

    #[test]
    fn fixtures_are_deterministic_and_round_trip_through_jsonl() {
        let a = showcase().to_jsonl(0, "showcase");
        let b = showcase().to_jsonl(0, "showcase");
        assert_eq!(a, b);
        let back = Recording::parse(&a).unwrap();
        assert_eq!(back.events, showcase().events);
        let city = city(6000);
        // The snapshot arrives in parts a few ms apart.
        let scene = play(&city, 50.0);
        assert!(scene.parts.len() >= 5900 && scene.parts.len() <= 6100, "{}", scene.parts.len());
    }

    #[test]
    fn synthetic_meshes_are_valid_rsm1() {
        for m in [torus_mesh(), rock_mesh(), spire_mesh()] {
            let bytes = mesh::encode(&m).unwrap();
            assert_eq!(mesh::decode(&bytes).unwrap().indices.len(), m.indices.len());
        }
    }
}
