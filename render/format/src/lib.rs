//! Rove's live 3D scene stream (`RSC1` frames) and mesh blobs (`RSM1`).
//!
//! The session worker (rust-client `live_ops::scene`, features wave C) writes
//! these frames from the client's own world; the renderer (`render/viewer`,
//! compiled to WebAssembly for the browser and natively for the desktop app)
//! reads them. This crate is the whole contract between the two: it has no
//! dependencies and no I/O, so both sides use the same code.
//!
//! A frame is what one `scene.pull` returns: every change since the cursor the
//! viewer acknowledged, as records. All numbers are little-endian.
//!
//! ```text
//! frame   = "RSC1" version:u8 flags:u8 reserved:u16 generation:u32 cursor:u64 count:u32 record*
//! record  = tag:u8 len:u16 payload[len]
//! ```
//!
//! A reader skips records whose tag it does not know (their length says how
//! far), so new record kinds can be added without a new version. A change to
//! an existing payload's layout needs a new `VERSION`.
//!
//! Identities: `id` in part records is the stream's own small number for a
//! part (stable for a subscription's life, never reused within a generation);
//! `instance` is the instance id the engine uses (the explorer's id, so a click
//! in the view can select the part in the explorer). `generation` changes when
//! the client's world is replaced (a teleport, a rejoin): every id from an
//! older generation is gone, and the frame carries `FLAG_RESET`.
#![forbid(unsafe_code)]

pub use state::{Applied, Scene, SceneCharacter, ScenePart};

/// The first bytes of every frame.
pub const MAGIC: [u8; 4] = *b"RSC1";
/// The payload layouts below. Readers refuse other versions.
pub const VERSION: u8 = 1;
/// Bytes before the first record.
pub const HEADER_BYTES: usize = 24;
/// The most records one frame may hold (a reader refuses more).
pub const MAX_RECORDS: u32 = 1_000_000;
/// Longest string in a record (names and instance ids are cut to this, on a
/// character boundary).
pub const MAX_STRING: usize = 255;

/// Drop everything you have before applying this frame (a new subscription,
/// a new generation, or the worker lost the viewer's state).
pub const FLAG_RESET: u8 = 1;
/// The worker has more for this cursor (a large first snapshot is sent in
/// parts): pull again at once instead of waiting for the next tick.
pub const FLAG_MORE: u8 = 2;

/// Record tags.
pub mod tag {
    pub const PART_NEW: u8 = 0x01;
    pub const PART_POSE: u8 = 0x02;
    pub const PART_LOOK: u8 = 0x03;
    pub const PART_MESH: u8 = 0x04;
    pub const PART_DEL: u8 = 0x05;
    pub const CHARACTER: u8 = 0x10;
    pub const CHARACTER_DEL: u8 = 0x11;
    pub const LIGHTING: u8 = 0x20;
    pub const SKY: u8 = 0x21;
    pub const ATMOSPHERE: u8 = 0x22;
    pub const CAMERA: u8 = 0x30;
    pub const FOCUS: u8 = 0x31;
}

/// `Look::flags` bits.
pub mod part_flags {
    /// `BasePart.CastShadow`.
    pub const CAST_SHADOW: u16 = 1 << 0;
    /// Part of a character (any player's or an NPC's Humanoid model).
    pub const CHARACTER: u16 = 1 << 1;
    /// Part of this client's own character.
    pub const LOCAL_CHARACTER: u16 = 1 << 2;
    /// `BasePart.Anchored` (the renderer may batch it as static).
    pub const ANCHORED: u16 = 1 << 3;
    /// The part has Decals or Textures (sent later; reserved in version 1).
    pub const HAS_DECALS: u16 = 1 << 4;
}

/// What a part looks like before its mesh is known. `Mesh` and `Union` parts
/// are drawn as their box until a `PartMesh` record and the mesh data arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Shape {
    Block = 0,
    Ball = 1,
    /// Roblox's cylinder: its axis is the part's X axis.
    Cylinder = 2,
    Wedge = 3,
    CornerWedge = 4,
    Truss = 5,
    /// A MeshPart (see `PartMesh`).
    Mesh = 6,
    /// A UnionOperation (CSG); drawn as its box in version 1.
    Union = 7,
}

impl Shape {
    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Block,
            1 => Self::Ball,
            2 => Self::Cylinder,
            3 => Self::Wedge,
            4 => Self::CornerWedge,
            5 => Self::Truss,
            6 => Self::Mesh,
            7 => Self::Union,
            _ => return None,
        })
    }
}

/// Where a part is: its CFrame. `rotation` is a unit quaternion (x, y, z, w);
/// on the wire each component is an i16 (see `quat`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub position: [f32; 3],
    pub rotation: [f32; 4],
}

impl Pose {
    pub const IDENTITY: Pose = Pose { position: [0.0; 3], rotation: [0.0, 0.0, 0.0, 1.0] };

    /// From a Roblox CFrame's components: position and the row-major 3x3
    /// rotation (R00 R01 R02 R10 R11 R12 R20 R21 R22).
    pub fn from_cframe(position: [f32; 3], rotation: [f32; 9]) -> Self {
        Pose { position, rotation: quat::from_matrix(rotation) }
    }
}

/// A part's appearance: everything but its mesh and pose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub shape: Shape,
    /// `part_flags` bits.
    pub flags: u16,
    /// `BasePart.Size`, studs.
    pub size: [f32; 3],
    /// `BasePart.Color`, 0..255 per channel.
    pub color: [u8; 3],
    /// `Transparency` (with `LocalTransparencyModifier` applied) * 255.
    pub transparency: u8,
    /// `Reflectance` * 255.
    pub reflectance: u8,
    /// `Enum.Material` value (Plastic 256, SmoothPlastic 272, Neon 288,
    /// Glass 1568, ForceField 1584, ...), as Roblox numbers them.
    pub material: u16,
}

/// Which instance gives a part its mesh.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MeshKind {
    /// `MeshPart.MeshId` (or `MeshContent`); `scale` is Size / MeshSize per
    /// axis (the mesh's own units to the part's size, centred on the mesh's
    /// bounds). An axis of 0 means the stream doesn't know MeshSize: fit the
    /// mesh's bounds (RSM1 `bounds_min`/`bounds_max`) to the part's Size.
    MeshPart = 0,
    /// A `SpecialMesh` child: `mesh_type` is its `Enum.MeshType`; `scale`,
    /// `offset` and `vertex_color` are its own properties.
    SpecialMesh = 1,
    /// A `BlockMesh` child (scale and offset only).
    BlockMesh = 2,
    /// A `CylinderMesh` child (scale and offset only).
    CylinderMesh = 3,
}

impl MeshKind {
    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::MeshPart,
            1 => Self::SpecialMesh,
            2 => Self::BlockMesh,
            3 => Self::CylinderMesh,
            _ => return None,
        })
    }
}

/// A part's mesh. Asset ids are Roblox asset ids (`rbxassetid://N`); 0 = none.
/// Local `rbxasset://` meshes are not streamed in version 1 (id 0), and a
/// client in lightweight mode has no mesh ids at all (every mesh is 0): draw
/// the part's primitive or box. A part that loses its mesh is sent again as
/// a `PartNew` (which carries no mesh).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeshRef {
    pub kind: MeshKind,
    /// `Enum.MeshType` for SpecialMesh (Head 0, Torso 1, Wedge 2, Sphere 3,
    /// Cylinder 4, FileMesh 5, Brick 6, ...); 0 otherwise.
    pub mesh_type: u8,
    pub mesh: u64,
    pub texture: u64,
    pub scale: [f32; 3],
    pub offset: [f32; 3],
    pub vertex_color: [f32; 3],
}

/// `Lighting`'s values the view uses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lighting {
    pub clock_time: f32,
    /// Toward the sun, a unit vector (the engine's own sun position).
    pub sun_direction: [f32; 3],
    pub brightness: f32,
    pub ambient: [f32; 3],
    pub outdoor_ambient: [f32; 3],
    pub color_shift_top: [f32; 3],
    pub fog_start: f32,
    pub fog_end: f32,
    pub fog_color: [f32; 3],
    pub exposure_compensation: f32,
    pub environment_diffuse_scale: f32,
    pub environment_specular_scale: f32,
    pub global_shadows: bool,
    /// `Enum.Technology` value.
    pub technology: u8,
}

impl Default for Lighting {
    /// Roblox's defaults for a new place.
    fn default() -> Self {
        Lighting {
            clock_time: 14.0,
            sun_direction: [0.0, 1.0, 0.0],
            brightness: 2.0,
            ambient: [0.27, 0.27, 0.27],
            outdoor_ambient: [0.5, 0.5, 0.5],
            color_shift_top: [0.0; 3],
            fog_start: 0.0,
            fog_end: 100_000.0,
            fog_color: [0.75, 0.75, 0.75],
            exposure_compensation: 0.0,
            environment_diffuse_scale: 1.0,
            environment_specular_scale: 1.0,
            global_shadows: true,
            technology: 3,
        }
    }
}

/// A `Sky` in Lighting. Asset ids; 0 = Roblox's default for that slot.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Sky {
    pub present: bool,
    /// SkyboxBk, SkyboxDn, SkyboxFt, SkyboxLf, SkyboxRt, SkyboxUp.
    pub faces: [u64; 6],
    pub sun_texture: u64,
    pub moon_texture: u64,
    pub sun_angular_size: f32,
    pub moon_angular_size: f32,
    pub star_count: u16,
    pub celestial_bodies_shown: bool,
}

/// An `Atmosphere` in Lighting.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Atmosphere {
    pub present: bool,
    pub density: f32,
    pub offset: f32,
    pub color: [f32; 3],
    pub decay: [f32; 3],
    pub glare: f32,
    pub haze: f32,
}

/// One change in the scene.
#[derive(Clone, Debug, PartialEq)]
pub enum Record {
    /// A part enters the view (or the view starts over). `group` is the
    /// character id (`Character` records) the part belongs to, 0 if none.
    PartNew { id: u32, look: Look, pose: Pose, group: u32, name: String, instance: String },
    /// A part moved.
    PartPose { id: u32, pose: Pose },
    /// A part's size, colour, material, transparency or flags changed.
    PartLook { id: u32, look: Look },
    /// A part's mesh is known (or changed).
    PartMesh { id: u32, mesh: MeshRef },
    /// A part left the view: destroyed, culled by distance, or over the budget.
    PartDel { id: u32 },
    /// A character (a model with a Humanoid) is in view or changed. `root`
    /// and `head` are part ids (0 while not in view).
    Character {
        id: u32,
        local: bool,
        root: u32,
        head: u32,
        health: f32,
        max_health: f32,
        team_color: [u8; 3],
        name: String,
        display_name: String,
    },
    CharacterDel { id: u32 },
    Lighting(Lighting),
    Sky(Sky),
    Atmosphere(Atmosphere),
    /// The client's own camera (`Workspace.CurrentCamera`), for the
    /// "game camera" view.
    Camera { pose: Pose, fov: f32 },
    /// The point the stream culls around and its radius, studs.
    Focus { position: [f32; 3], radius: f32 },
    /// A record this version doesn't know (kept so a frame can be passed on).
    Unknown { tag: u8, payload: Vec<u8> },
}

/// One pull's worth of records.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Frame {
    pub flags: u8,
    pub generation: u32,
    pub cursor: u64,
    pub records: Vec<Record>,
}

impl Frame {
    pub fn reset(&self) -> bool {
        self.flags & FLAG_RESET != 0
    }
    pub fn more(&self) -> bool {
        self.flags & FLAG_MORE != 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The bytes end inside the header or a record.
    Truncated,
    /// Not a scene frame (or a mesh blob, for `mesh::decode`).
    BadMagic,
    /// A version this reader doesn't know.
    Version(u8),
    /// A known record whose payload is malformed (its tag).
    BadRecord(u8),
    /// More records or vertices than a reader accepts.
    TooLarge,
    /// A mesh blob whose counts or indices don't add up.
    BadMesh,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Truncated => f.write_str("scene data ends early"),
            Error::BadMagic => f.write_str("not Rove scene data"),
            Error::Version(v) => write!(f, "scene data version {v} is not supported"),
            Error::BadRecord(t) => write!(f, "malformed scene record 0x{t:02x}"),
            Error::TooLarge => f.write_str("scene data is too large"),
            Error::BadMesh => f.write_str("malformed mesh data"),
        }
    }
}

impl std::error::Error for Error {}

// ---------------------------------------------------------------- writing

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_f32(out: &mut Vec<u8>, v: f32) {
    let v = if v.is_finite() { v } else { 0.0 };
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_vec3(out: &mut Vec<u8>, v: [f32; 3]) {
    for c in v {
        put_f32(out, c);
    }
}
fn put_str(out: &mut Vec<u8>, s: &str) {
    let mut end = s.len().min(MAX_STRING);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    out.push(end as u8);
    out.extend_from_slice(&s.as_bytes()[..end]);
}
fn put_pose(out: &mut Vec<u8>, pose: &Pose) {
    put_vec3(out, pose.position);
    for c in quat::pack(pose.rotation) {
        out.extend_from_slice(&c.to_le_bytes());
    }
}
fn put_look(out: &mut Vec<u8>, look: &Look) {
    out.push(look.shape as u8);
    put_u16(out, look.flags);
    put_vec3(out, look.size);
    out.extend_from_slice(&look.color);
    out.push(look.transparency);
    out.push(look.reflectance);
    put_u16(out, look.material);
}

fn tag_of(record: &Record) -> u8 {
    match record {
        Record::PartNew { .. } => tag::PART_NEW,
        Record::PartPose { .. } => tag::PART_POSE,
        Record::PartLook { .. } => tag::PART_LOOK,
        Record::PartMesh { .. } => tag::PART_MESH,
        Record::PartDel { .. } => tag::PART_DEL,
        Record::Character { .. } => tag::CHARACTER,
        Record::CharacterDel { .. } => tag::CHARACTER_DEL,
        Record::Lighting(_) => tag::LIGHTING,
        Record::Sky(_) => tag::SKY,
        Record::Atmosphere(_) => tag::ATMOSPHERE,
        Record::Camera { .. } => tag::CAMERA,
        Record::Focus { .. } => tag::FOCUS,
        Record::Unknown { tag, .. } => *tag,
    }
}

fn payload(record: &Record, out: &mut Vec<u8>) {
    match record {
        Record::PartNew { id, look, pose, group, name, instance } => {
            put_u32(out, *id);
            put_look(out, look);
            put_pose(out, pose);
            put_u32(out, *group);
            put_str(out, name);
            put_str(out, instance);
        }
        Record::PartPose { id, pose } => {
            put_u32(out, *id);
            put_pose(out, pose);
        }
        Record::PartLook { id, look } => {
            put_u32(out, *id);
            put_look(out, look);
        }
        Record::PartMesh { id, mesh } => {
            put_u32(out, *id);
            out.push(mesh.kind as u8);
            out.push(mesh.mesh_type);
            put_u64(out, mesh.mesh);
            put_u64(out, mesh.texture);
            put_vec3(out, mesh.scale);
            put_vec3(out, mesh.offset);
            put_vec3(out, mesh.vertex_color);
        }
        Record::PartDel { id } | Record::CharacterDel { id } => put_u32(out, *id),
        Record::Character { id, local, root, head, health, max_health, team_color, name, display_name } => {
            put_u32(out, *id);
            out.push(u8::from(*local));
            put_u32(out, *root);
            put_u32(out, *head);
            put_f32(out, *health);
            put_f32(out, *max_health);
            out.extend_from_slice(team_color);
            put_str(out, name);
            put_str(out, display_name);
        }
        Record::Lighting(l) => {
            put_f32(out, l.clock_time);
            put_vec3(out, l.sun_direction);
            put_f32(out, l.brightness);
            put_vec3(out, l.ambient);
            put_vec3(out, l.outdoor_ambient);
            put_vec3(out, l.color_shift_top);
            put_f32(out, l.fog_start);
            put_f32(out, l.fog_end);
            put_vec3(out, l.fog_color);
            put_f32(out, l.exposure_compensation);
            put_f32(out, l.environment_diffuse_scale);
            put_f32(out, l.environment_specular_scale);
            out.push(u8::from(l.global_shadows));
            out.push(l.technology);
        }
        Record::Sky(s) => {
            out.push(u8::from(s.present));
            for face in s.faces {
                put_u64(out, face);
            }
            put_u64(out, s.sun_texture);
            put_u64(out, s.moon_texture);
            put_f32(out, s.sun_angular_size);
            put_f32(out, s.moon_angular_size);
            put_u16(out, s.star_count);
            out.push(u8::from(s.celestial_bodies_shown));
        }
        Record::Atmosphere(a) => {
            out.push(u8::from(a.present));
            put_f32(out, a.density);
            put_f32(out, a.offset);
            put_vec3(out, a.color);
            put_vec3(out, a.decay);
            put_f32(out, a.glare);
            put_f32(out, a.haze);
        }
        Record::Camera { pose, fov } => {
            put_pose(out, pose);
            put_f32(out, *fov);
        }
        Record::Focus { position, radius } => {
            put_vec3(out, *position);
            put_f32(out, *radius);
        }
        Record::Unknown { payload, .. } => out.extend_from_slice(&payload[..payload.len().min(u16::MAX as usize)]),
    }
}

/// The bytes one record takes in a frame (tag, length and payload).
pub fn record_len(record: &Record) -> usize {
    let mut scratch = Vec::with_capacity(64);
    payload(record, &mut scratch);
    3 + scratch.len()
}

/// Builds one frame within a byte budget.
pub struct Writer {
    buf: Vec<u8>,
    count: u32,
    limit: usize,
    scratch: Vec<u8>,
}

impl Writer {
    /// A frame of at most `limit` bytes (never less than the header).
    pub fn new(flags: u8, generation: u32, cursor: u64, limit: usize) -> Self {
        let mut buf = Vec::with_capacity(limit.clamp(HEADER_BYTES, 64 * 1024));
        buf.extend_from_slice(&MAGIC);
        buf.push(VERSION);
        buf.push(flags);
        put_u16(&mut buf, 0);
        put_u32(&mut buf, generation);
        put_u64(&mut buf, cursor);
        put_u32(&mut buf, 0);
        Writer { buf, count: 0, limit: limit.max(HEADER_BYTES), scratch: Vec::with_capacity(128) }
    }

    /// Appends `record`, or returns false (and writes nothing) when it would
    /// take the frame over its budget.
    pub fn push(&mut self, record: &Record) -> bool {
        self.scratch.clear();
        payload(record, &mut self.scratch);
        let len = self.scratch.len().min(u16::MAX as usize);
        if self.buf.len() + 3 + len > self.limit || self.count >= MAX_RECORDS {
            return false;
        }
        self.buf.push(tag_of(record));
        put_u16(&mut self.buf, len as u16);
        self.buf.extend_from_slice(&self.scratch[..len]);
        self.count += 1;
        true
    }

    pub fn count(&self) -> u32 {
        self.count
    }
    pub fn len(&self) -> usize {
        self.buf.len()
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    /// Bytes still free in the budget.
    pub fn room(&self) -> usize {
        self.limit.saturating_sub(self.buf.len())
    }
    pub fn set_flags(&mut self, flags: u8) {
        self.buf[5] = flags;
    }
    pub fn set_cursor(&mut self, cursor: u64) {
        self.buf[12..20].copy_from_slice(&cursor.to_le_bytes());
    }

    pub fn finish(mut self) -> Vec<u8> {
        let count = self.count.to_le_bytes();
        self.buf[20..24].copy_from_slice(&count);
        self.buf
    }
}

/// The bytes of `frame` (no budget).
pub fn encode(frame: &Frame) -> Vec<u8> {
    let mut w = Writer::new(frame.flags, frame.generation, frame.cursor, usize::MAX);
    for record in &frame.records {
        w.push(record);
    }
    w.finish()
}

// ---------------------------------------------------------------- reading

pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, at: 0 }
    }
    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.at.checked_add(n).filter(|e| *e <= self.bytes.len()).ok_or(Error::Truncated)?;
        let s = &self.bytes[self.at..end];
        self.at = end;
        Ok(s)
    }
    pub(crate) fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }
    pub(crate) fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub(crate) fn i16(&mut self) -> Result<i16, Error> {
        Ok(i16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub(crate) fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub(crate) fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub(crate) fn f32(&mut self) -> Result<f32, Error> {
        let v = f32::from_le_bytes(self.take(4)?.try_into().unwrap());
        Ok(if v.is_finite() { v } else { 0.0 })
    }
    pub(crate) fn vec3(&mut self) -> Result<[f32; 3], Error> {
        Ok([self.f32()?, self.f32()?, self.f32()?])
    }
    fn rgb(&mut self) -> Result<[u8; 3], Error> {
        let s = self.take(3)?;
        Ok([s[0], s[1], s[2]])
    }
    fn str(&mut self) -> Result<String, Error> {
        let n = self.u8()? as usize;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    fn pose(&mut self) -> Result<Pose, Error> {
        let position = self.vec3()?;
        let packed = [self.i16()?, self.i16()?, self.i16()?, self.i16()?];
        Ok(Pose { position, rotation: quat::unpack(packed) })
    }
    fn look(&mut self, tag: u8) -> Result<Look, Error> {
        let shape = Shape::from_u8(self.u8()?).ok_or(Error::BadRecord(tag))?;
        Ok(Look {
            shape,
            flags: self.u16()?,
            size: self.vec3()?,
            color: self.rgb()?,
            transparency: self.u8()?,
            reflectance: self.u8()?,
            material: self.u16()?,
        })
    }
    pub(crate) fn done(&self) -> bool {
        self.at == self.bytes.len()
    }
}

fn record(tag: u8, payload: &[u8]) -> Result<Record, Error> {
    let mut r = Reader::new(payload);
    let bad = |_: Error| Error::BadRecord(tag);
    let record = (|| -> Result<Record, Error> {
        Ok(match tag {
            tag::PART_NEW => Record::PartNew {
                id: r.u32()?,
                look: r.look(tag)?,
                pose: r.pose()?,
                group: r.u32()?,
                name: r.str()?,
                instance: r.str()?,
            },
            tag::PART_POSE => Record::PartPose { id: r.u32()?, pose: r.pose()? },
            tag::PART_LOOK => Record::PartLook { id: r.u32()?, look: r.look(tag)? },
            tag::PART_MESH => Record::PartMesh {
                id: r.u32()?,
                mesh: MeshRef {
                    kind: MeshKind::from_u8(r.u8()?).ok_or(Error::BadRecord(tag))?,
                    mesh_type: r.u8()?,
                    mesh: r.u64()?,
                    texture: r.u64()?,
                    scale: r.vec3()?,
                    offset: r.vec3()?,
                    vertex_color: r.vec3()?,
                },
            },
            tag::PART_DEL => Record::PartDel { id: r.u32()? },
            tag::CHARACTER => Record::Character {
                id: r.u32()?,
                local: r.u8()? != 0,
                root: r.u32()?,
                head: r.u32()?,
                health: r.f32()?,
                max_health: r.f32()?,
                team_color: r.rgb()?,
                name: r.str()?,
                display_name: r.str()?,
            },
            tag::CHARACTER_DEL => Record::CharacterDel { id: r.u32()? },
            tag::LIGHTING => Record::Lighting(Lighting {
                clock_time: r.f32()?,
                sun_direction: r.vec3()?,
                brightness: r.f32()?,
                ambient: r.vec3()?,
                outdoor_ambient: r.vec3()?,
                color_shift_top: r.vec3()?,
                fog_start: r.f32()?,
                fog_end: r.f32()?,
                fog_color: r.vec3()?,
                exposure_compensation: r.f32()?,
                environment_diffuse_scale: r.f32()?,
                environment_specular_scale: r.f32()?,
                global_shadows: r.u8()? != 0,
                technology: r.u8()?,
            }),
            tag::SKY => Record::Sky(Sky {
                present: r.u8()? != 0,
                faces: [r.u64()?, r.u64()?, r.u64()?, r.u64()?, r.u64()?, r.u64()?],
                sun_texture: r.u64()?,
                moon_texture: r.u64()?,
                sun_angular_size: r.f32()?,
                moon_angular_size: r.f32()?,
                star_count: r.u16()?,
                celestial_bodies_shown: r.u8()? != 0,
            }),
            tag::ATMOSPHERE => Record::Atmosphere(Atmosphere {
                present: r.u8()? != 0,
                density: r.f32()?,
                offset: r.f32()?,
                color: r.vec3()?,
                decay: r.vec3()?,
                glare: r.f32()?,
                haze: r.f32()?,
            }),
            tag::CAMERA => Record::Camera { pose: r.pose()?, fov: r.f32()? },
            tag::FOCUS => Record::Focus { position: r.vec3()?, radius: r.f32()? },
            other => return Ok(Record::Unknown { tag: other, payload: payload.to_vec() }),
        })
    })()
    .map_err(bad)?;
    // A known record carries exactly its payload: anything after it means a
    // writer and reader disagree on the layout.
    if !matches!(record, Record::Unknown { .. }) && !r.done() {
        return Err(Error::BadRecord(tag));
    }
    Ok(record)
}

/// Reads one frame.
pub fn decode(bytes: &[u8]) -> Result<Frame, Error> {
    let mut r = Reader::new(bytes);
    if r.take(4).map_err(|_| Error::BadMagic)? != MAGIC {
        return Err(Error::BadMagic);
    }
    let version = r.u8()?;
    if version != VERSION {
        return Err(Error::Version(version));
    }
    let flags = r.u8()?;
    let _reserved = r.u16()?;
    let generation = r.u32()?;
    let cursor = r.u64()?;
    let count = r.u32()?;
    if count > MAX_RECORDS {
        return Err(Error::TooLarge);
    }
    let mut records = Vec::with_capacity((count as usize).min(bytes.len() / 7 + 1));
    for _ in 0..count {
        let tag = r.u8()?;
        let len = r.u16()? as usize;
        records.push(record(tag, r.take(len)?)?);
    }
    if !r.done() {
        return Err(Error::Truncated);
    }
    Ok(Frame { flags, generation, cursor, records })
}

// ---------------------------------------------------------------- rotations

pub mod quat {
    //! Rotations on the wire: a unit quaternion (x, y, z, w), each component an
    //! i16 scaled by 32767. About 3e-5 per component, far below a pixel at any
    //! distance the view draws.

    /// The quaternion of a row-major 3x3 rotation matrix (Roblox's CFrame
    /// components R00 R01 R02 R10 R11 R12 R20 R21 R22). A matrix that isn't a
    /// rotation (zero, scaled, NaN) still gives a unit quaternion.
    pub fn from_matrix(m: [f32; 9]) -> [f32; 4] {
        let [m00, m01, m02, m10, m11, m12, m20, m21, m22] = m.map(|v| if v.is_finite() { v as f64 } else { 0.0 });
        // No rotation to read (a zero or broken matrix): the identity.
        if [m00, m11, m22, m01, m02, m10, m12, m20, m21].iter().all(|v| v.abs() < 1e-9) {
            return [0.0, 0.0, 0.0, 1.0];
        }
        let trace = m00 + m11 + m22;
        let q = if trace > 0.0 {
            let s = (trace + 1.0).sqrt() * 2.0;
            [(m21 - m12) / s, (m02 - m20) / s, (m10 - m01) / s, 0.25 * s]
        } else if m00 > m11 && m00 > m22 {
            let s = (1.0 + m00 - m11 - m22).max(0.0).sqrt() * 2.0;
            [0.25 * s, (m01 + m10) / s, (m02 + m20) / s, (m21 - m12) / s]
        } else if m11 > m22 {
            let s = (1.0 + m11 - m00 - m22).max(0.0).sqrt() * 2.0;
            [(m01 + m10) / s, 0.25 * s, (m12 + m21) / s, (m02 - m20) / s]
        } else {
            let s = (1.0 + m22 - m00 - m11).max(0.0).sqrt() * 2.0;
            [(m02 + m20) / s, (m12 + m21) / s, 0.25 * s, (m10 - m01) / s]
        };
        normalize(q.map(|v| v as f32))
    }

    /// The row-major 3x3 matrix of a quaternion.
    pub fn to_matrix(q: [f32; 4]) -> [f32; 9] {
        let [x, y, z, w] = normalize(q);
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - z * w),
            2.0 * (x * z + y * w),
            2.0 * (x * y + z * w),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - x * w),
            2.0 * (x * z - y * w),
            2.0 * (y * z + x * w),
            1.0 - 2.0 * (x * x + y * y),
        ]
    }

    /// A unit quaternion; the identity for anything that can't be normalized.
    pub fn normalize(q: [f32; 4]) -> [f32; 4] {
        // The length in f64: squares of large finite components (a scaled
        // matrix's, up to f32::MAX) overflow f32 and would leave all zeros.
        let q = q.map(|v| if v.is_finite() { v as f64 } else { 0.0 });
        let len = q.iter().map(|v| v * v).sum::<f64>().sqrt();
        if !(1e-6..=f64::MAX).contains(&len) {
            return [0.0, 0.0, 0.0, 1.0];
        }
        // One sign for each rotation (w >= 0), so equal poses pack equally.
        let sign = if q[3] < 0.0 { -1.0 } else { 1.0 };
        q.map(|v| (v * sign / len) as f32)
    }

    pub fn pack(q: [f32; 4]) -> [i16; 4] {
        normalize(q).map(|v| (v * 32767.0).round().clamp(-32767.0, 32767.0) as i16)
    }

    pub fn unpack(p: [i16; 4]) -> [f32; 4] {
        normalize(p.map(|v| v as f32 / 32767.0))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn near(a: [f32; 9], b: [f32; 9]) -> bool {
            a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-3)
        }

        #[test]
        fn rotations_survive_matrix_quaternion_and_packing() {
            let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
            assert_eq!(from_matrix(identity), [0.0, 0.0, 0.0, 1.0]);
            // 90 degrees about Y, 180 about X, and an arbitrary one.
            let (s, c) = (0.6f32.sin(), 0.6f32.cos());
            let (s2, c2) = (1.1f32.sin(), 1.1f32.cos());
            let about_z_then_x = {
                let rz = [c, -s, 0.0, s, c, 0.0, 0.0, 0.0, 1.0];
                let rx = [1.0, 0.0, 0.0, 0.0, c2, -s2, 0.0, s2, c2];
                let mut m = [0.0f32; 9];
                for i in 0..3 {
                    for j in 0..3 {
                        m[i * 3 + j] = (0..3).map(|k| rx[i * 3 + k] * rz[k * 3 + j]).sum();
                    }
                }
                m
            };
            for m in [[0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0], [1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, -1.0], about_z_then_x] {
                let q = from_matrix(m);
                assert!(near(to_matrix(q), m), "{m:?}");
                assert!(near(to_matrix(unpack(pack(q))), m), "{m:?} packed");
            }
        }

        #[test]
        fn broken_input_still_gives_a_unit_quaternion() {
            assert_eq!(from_matrix([0.0; 9]), [0.0, 0.0, 0.0, 1.0]);
            assert_eq!(from_matrix([f32::NAN; 9]), [0.0, 0.0, 0.0, 1.0]);
            assert_eq!(normalize([f32::NAN, 0.0, 0.0, 0.0]), [0.0, 0.0, 0.0, 1.0]);
            assert_eq!(pack([0.0, 0.0, 0.0, -2.0]), [0, 0, 0, 32767]);
        }
    }
}

// ---------------------------------------------------------------- meshes

/// Mesh blobs (`RSM1`): one decoded mesh asset as the renderer uploads it.
///
/// ```text
/// "RSM1" version:u8 flags:u8 reserved:u16 vertices:u32 indices:u32
/// bounds_min:f32x3 bounds_max:f32x3 positions:f32x3[vertices]
/// normals:i8x3[vertices] (flag 1)  uvs:f32x2[vertices] (flag 2)  indices:u16|u32[indices] (flag 4 = u32)
/// ```
///
/// Positions are in the mesh's own units (studs for Roblox meshes); the
/// bounds let the renderer scale a MeshPart's mesh to its Size.
pub mod mesh {
    use super::{Error, Reader};

    pub const MAGIC: [u8; 4] = *b"RSM1";
    pub const VERSION: u8 = 1;
    pub const MAX_VERTICES: u32 = 200_000;
    pub const MAX_INDICES: u32 = 1_200_000;
    pub const FLAG_NORMALS: u8 = 1;
    pub const FLAG_UVS: u8 = 2;
    pub const FLAG_U32: u8 = 4;

    #[derive(Clone, Debug, PartialEq, Default)]
    pub struct Mesh {
        pub positions: Vec<[f32; 3]>,
        /// Empty, or one per position (unit vectors; 1/127 precision on the wire).
        pub normals: Vec<[f32; 3]>,
        /// Empty, or one per position.
        pub uvs: Vec<[f32; 2]>,
        /// Triangles: three per face, each < positions.len().
        pub indices: Vec<u32>,
    }

    impl Mesh {
        /// The smallest box holding every position (zero for an empty mesh).
        pub fn bounds(&self) -> ([f32; 3], [f32; 3]) {
            let mut it = self.positions.iter();
            let Some(first) = it.next() else { return ([0.0; 3], [0.0; 3]) };
            let (mut lo, mut hi) = (*first, *first);
            for p in it {
                for k in 0..3 {
                    lo[k] = lo[k].min(p[k]);
                    hi[k] = hi[k].max(p[k]);
                }
            }
            (lo, hi)
        }

        pub fn triangles(&self) -> usize {
            self.indices.len() / 3
        }

        fn check(&self) -> Result<(), Error> {
            let n = self.positions.len();
            if n > MAX_VERTICES as usize || self.indices.len() > MAX_INDICES as usize {
                return Err(Error::TooLarge);
            }
            let ok = self.indices.len() % 3 == 0
                && (self.normals.is_empty() || self.normals.len() == n)
                && (self.uvs.is_empty() || self.uvs.len() == n)
                && self.indices.iter().all(|i| (*i as usize) < n)
                && self.positions.iter().flatten().all(|v| v.is_finite());
            if ok { Ok(()) } else { Err(Error::BadMesh) }
        }
    }

    pub fn encode(mesh: &Mesh) -> Result<Vec<u8>, Error> {
        mesh.check()?;
        let n = mesh.positions.len();
        let wide = n > u16::MAX as usize + 1;
        let mut flags = 0;
        if !mesh.normals.is_empty() {
            flags |= FLAG_NORMALS;
        }
        if !mesh.uvs.is_empty() {
            flags |= FLAG_UVS;
        }
        if wide {
            flags |= FLAG_U32;
        }
        let mut out = Vec::with_capacity(36 + n * 23 + mesh.indices.len() * if wide { 4 } else { 2 });
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        out.push(flags);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(n as u32).to_le_bytes());
        out.extend_from_slice(&(mesh.indices.len() as u32).to_le_bytes());
        let (lo, hi) = mesh.bounds();
        for v in lo.iter().chain(hi.iter()) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for p in &mesh.positions {
            for v in p {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        for nrm in &mesh.normals {
            for v in nrm {
                let v = if v.is_finite() { *v } else { 0.0 };
                out.push(((v.clamp(-1.0, 1.0) * 127.0).round() as i8) as u8);
            }
        }
        for uv in &mesh.uvs {
            for v in uv {
                let v = if v.is_finite() { *v } else { 0.0 };
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        for i in &mesh.indices {
            if wide {
                out.extend_from_slice(&i.to_le_bytes());
            } else {
                out.extend_from_slice(&(*i as u16).to_le_bytes());
            }
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Mesh, Error> {
        let mut r = Reader::new(bytes);
        if r.take(4).map_err(|_| Error::BadMagic)? != MAGIC {
            return Err(Error::BadMagic);
        }
        let version = r.u8()?;
        if version != VERSION {
            return Err(Error::Version(version));
        }
        let flags = r.u8()?;
        let _reserved = r.u16()?;
        let n = r.u32()?;
        let m = r.u32()?;
        if n > MAX_VERTICES || m > MAX_INDICES {
            return Err(Error::TooLarge);
        }
        let (n, m) = (n as usize, m as usize);
        let _bounds = (r.vec3()?, r.vec3()?);
        let mut mesh = Mesh::default();
        mesh.positions.reserve(n.min(bytes.len() / 12));
        for _ in 0..n {
            mesh.positions.push(r.vec3()?);
        }
        if flags & FLAG_NORMALS != 0 {
            for _ in 0..n {
                let s = r.take(3)?;
                mesh.normals.push([s[0] as i8 as f32 / 127.0, s[1] as i8 as f32 / 127.0, s[2] as i8 as f32 / 127.0]);
            }
        }
        if flags & FLAG_UVS != 0 {
            for _ in 0..n {
                mesh.uvs.push([r.f32()?, r.f32()?]);
            }
        }
        mesh.indices.reserve(m.min(bytes.len() / 2));
        for _ in 0..m {
            mesh.indices.push(if flags & FLAG_U32 != 0 { r.u32()? } else { r.u16()? as u32 });
        }
        if !r.done() {
            return Err(Error::Truncated);
        }
        mesh.check()?;
        Ok(mesh)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn quad() -> Mesh {
            Mesh {
                positions: vec![[-1.0, 0.0, -1.0], [1.0, 0.0, -1.0], [1.0, 0.5, 1.0], [-1.0, 0.0, 1.0]],
                normals: vec![[0.0, 1.0, 0.0]; 4],
                uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                indices: vec![0, 1, 2, 0, 2, 3],
            }
        }

        #[test]
        fn meshes_round_trip_with_and_without_optional_streams() {
            let mesh = quad();
            assert_eq!(mesh.bounds(), ([-1.0, 0.0, -1.0], [1.0, 0.5, 1.0]));
            assert_eq!(decode(&encode(&mesh).unwrap()).unwrap(), mesh);
            let bare = Mesh { normals: vec![], uvs: vec![], ..quad() };
            assert_eq!(decode(&encode(&bare).unwrap()).unwrap(), bare);
        }

        #[test]
        fn big_meshes_switch_to_32_bit_indices() {
            let n = 70_000u32;
            let mesh = Mesh {
                positions: (0..n).map(|i| [i as f32, 0.0, 0.0]).collect(),
                indices: vec![0, 1, n - 1],
                ..Mesh::default()
            };
            let bytes = encode(&mesh).unwrap();
            assert_eq!(bytes[5] & FLAG_U32, FLAG_U32);
            assert_eq!(decode(&bytes).unwrap().indices, vec![0, 1, n - 1]);
        }

        #[test]
        fn broken_meshes_are_refused() {
            let mut bad = quad();
            bad.indices.push(9);
            assert_eq!(encode(&bad), Err(Error::BadMesh));
            let mut bytes = encode(&quad()).unwrap();
            bytes.pop();
            assert_eq!(decode(&bytes), Err(Error::Truncated));
            let mut out_of_range = encode(&Mesh { normals: vec![], uvs: vec![], ..quad() }).unwrap();
            let last = out_of_range.len() - 2;
            out_of_range[last] = 200;
            assert_eq!(decode(&out_of_range), Err(Error::BadMesh));
            assert_eq!(decode(b"RSC1"), Err(Error::BadMagic));
        }
    }
}

// ---------------------------------------------------------------- what a viewer keeps

mod state {
    use super::*;
    use std::collections::HashMap;

    /// A part as the viewer holds it.
    #[derive(Clone, Debug, PartialEq)]
    pub struct ScenePart {
        pub id: u32,
        pub look: Look,
        pub pose: Pose,
        pub mesh: Option<MeshRef>,
        pub group: u32,
        pub name: String,
        pub instance: String,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct SceneCharacter {
        pub id: u32,
        pub local: bool,
        pub root: u32,
        pub head: u32,
        pub health: f32,
        pub max_health: f32,
        pub team_color: [u8; 3],
        pub name: String,
        pub display_name: String,
    }

    /// What one `apply` changed.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Applied {
        pub reset: bool,
        pub added: u32,
        pub moved: u32,
        pub changed: u32,
        pub removed: u32,
    }

    /// The scene a viewer keeps: frames applied in order.
    #[derive(Clone, Debug, Default)]
    pub struct Scene {
        pub generation: u32,
        pub cursor: u64,
        pub parts: HashMap<u32, ScenePart>,
        pub characters: HashMap<u32, SceneCharacter>,
        pub lighting: Lighting,
        pub sky: Sky,
        pub atmosphere: Atmosphere,
        /// The client's camera and field of view, once sent.
        pub camera: Option<(Pose, f32)>,
        /// The stream's culling centre and radius, once sent.
        pub focus: Option<([f32; 3], f32)>,
        /// Goes up with every frame that changed something.
        pub revision: u64,
    }

    impl Scene {
        pub fn new() -> Self {
            Self::default()
        }

        /// Forget everything (a reset, a new generation).
        pub fn clear(&mut self) {
            let revision = self.revision + 1;
            *self = Scene { revision, ..Scene::default() };
        }

        /// Applies one frame. A `FLAG_RESET` frame, or one from another
        /// generation, first clears the scene. Records about parts the scene
        /// doesn't have are ignored (they were culled before this frame).
        pub fn apply(&mut self, frame: &Frame) -> Applied {
            let mut done = Applied::default();
            if frame.reset() || frame.generation != self.generation {
                self.clear();
                self.generation = frame.generation;
                done.reset = true;
            }
            for record in &frame.records {
                match record {
                    Record::PartNew { id, look, pose, group, name, instance } => {
                        let old = self.parts.insert(*id, ScenePart { id: *id, look: *look, pose: *pose, mesh: None, group: *group, name: name.clone(), instance: instance.clone() });
                        if old.is_none() {
                            done.added += 1;
                        } else {
                            done.changed += 1;
                        }
                    }
                    Record::PartPose { id, pose } => {
                        if let Some(p) = self.parts.get_mut(id) {
                            p.pose = *pose;
                            done.moved += 1;
                        }
                    }
                    Record::PartLook { id, look } => {
                        if let Some(p) = self.parts.get_mut(id) {
                            p.look = *look;
                            done.changed += 1;
                        }
                    }
                    Record::PartMesh { id, mesh } => {
                        if let Some(p) = self.parts.get_mut(id) {
                            p.mesh = Some(*mesh);
                            done.changed += 1;
                        }
                    }
                    Record::PartDel { id } => {
                        if self.parts.remove(id).is_some() {
                            done.removed += 1;
                        }
                    }
                    Record::Character { id, local, root, head, health, max_health, team_color, name, display_name } => {
                        self.characters.insert(*id, SceneCharacter {
                            id: *id,
                            local: *local,
                            root: *root,
                            head: *head,
                            health: *health,
                            max_health: *max_health,
                            team_color: *team_color,
                            name: name.clone(),
                            display_name: display_name.clone(),
                        });
                        done.changed += 1;
                    }
                    Record::CharacterDel { id } => {
                        if self.characters.remove(id).is_some() {
                            done.removed += 1;
                        }
                    }
                    Record::Lighting(l) => {
                        self.lighting = *l;
                        done.changed += 1;
                    }
                    Record::Sky(s) => {
                        self.sky = *s;
                        done.changed += 1;
                    }
                    Record::Atmosphere(a) => {
                        self.atmosphere = *a;
                        done.changed += 1;
                    }
                    Record::Camera { pose, fov } => {
                        self.camera = Some((*pose, *fov));
                        done.moved += 1;
                    }
                    Record::Focus { position, radius } => {
                        self.focus = Some((*position, *radius));
                    }
                    Record::Unknown { .. } => {}
                }
            }
            self.cursor = frame.cursor;
            if done != Applied::default() {
                self.revision += 1;
            }
            done
        }

        /// The mesh asset ids the scene's parts use (each once).
        pub fn mesh_ids(&self) -> Vec<u64> {
            let mut ids: Vec<u64> = self.parts.values().filter_map(|p| p.mesh).map(|m| m.mesh).filter(|id| *id != 0).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        }

        /// The local player's character, if it is in view.
        pub fn local_character(&self) -> Option<&SceneCharacter> {
            self.characters.values().find(|c| c.local)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn part(id: u32) -> Record {
            Record::PartNew {
                id,
                look: Look { shape: Shape::Block, flags: 0, size: [1.0; 3], color: [255, 255, 255], transparency: 0, reflectance: 0, material: 256 },
                pose: Pose::IDENTITY,
                group: 0,
                name: format!("P{id}"),
                instance: format!("1:{id}"),
            }
        }

        #[test]
        fn frames_add_move_change_and_remove_parts() {
            let mut scene = Scene::new();
            let first = Frame { flags: FLAG_RESET, generation: 3, cursor: 1, records: vec![part(1), part(2)] };
            let done = scene.apply(&first);
            assert!(done.reset);
            assert_eq!((done.added, scene.parts.len(), scene.cursor), (2, 2, 1));
            let moved = Pose { position: [0.0, 5.0, 0.0], ..Pose::IDENTITY };
            let mesh = MeshRef { kind: MeshKind::MeshPart, mesh_type: 0, mesh: 77, texture: 0, scale: [1.0; 3], offset: [0.0; 3], vertex_color: [1.0; 3] };
            let next = Frame {
                flags: 0,
                generation: 3,
                cursor: 2,
                records: vec![Record::PartPose { id: 1, pose: moved }, Record::PartMesh { id: 2, mesh }, Record::PartDel { id: 9 }, Record::PartPose { id: 9, pose: moved }],
            };
            let done = scene.apply(&next);
            assert_eq!((done.reset, done.moved, done.changed, done.removed), (false, 1, 1, 0));
            assert_eq!(scene.parts[&1].pose.position, [0.0, 5.0, 0.0]);
            assert_eq!(scene.mesh_ids(), vec![77]);
            scene.apply(&Frame { flags: 0, generation: 3, cursor: 3, records: vec![Record::PartDel { id: 1 }] });
            assert_eq!(scene.parts.len(), 1);
        }

        #[test]
        fn a_new_generation_starts_over_even_without_the_reset_flag() {
            let mut scene = Scene::new();
            scene.apply(&Frame { flags: FLAG_RESET, generation: 1, cursor: 5, records: vec![part(1)] });
            let done = scene.apply(&Frame { flags: 0, generation: 2, cursor: 1, records: vec![part(4)] });
            assert!(done.reset);
            assert_eq!(scene.parts.keys().copied().collect::<Vec<_>>(), vec![4]);
            assert_eq!(scene.generation, 2);
        }

        #[test]
        fn decoded_frames_apply_like_the_originals() {
            let frame = Frame {
                flags: FLAG_RESET,
                generation: 8,
                cursor: 4,
                records: vec![
                    part(1),
                    Record::Character { id: 1, local: true, root: 1, head: 0, health: 100.0, max_health: 100.0, team_color: [0, 0, 0], name: "a".into(), display_name: "A".into() },
                    Record::Camera { pose: Pose::IDENTITY, fov: 70.0 },
                ],
            };
            let mut a = Scene::new();
            let mut b = Scene::new();
            a.apply(&frame);
            b.apply(&decode(&encode(&frame)).unwrap());
            assert_eq!(a.parts, b.parts);
            assert_eq!(a.characters, b.characters);
            assert_eq!(b.local_character().map(|c| c.name.as_str()), Some("a"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look() -> Look {
        Look { shape: Shape::Block, flags: part_flags::CAST_SHADOW | part_flags::ANCHORED, size: [4.0, 1.0, 2.0], color: [163, 162, 165], transparency: 0, reflectance: 0, material: 256 }
    }

    fn sample() -> Frame {
        let pose = Pose { position: [1.5, -2.0, 300.25], rotation: quat::from_matrix([0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0]) };
        Frame {
            flags: FLAG_RESET | FLAG_MORE,
            generation: 7,
            cursor: 123_456_789_012,
            records: vec![
                Record::PartNew { id: 1, look: look(), pose, group: 0, name: "Baseplate".into(), instance: "1:42".into() },
                Record::PartPose { id: 1, pose: Pose::IDENTITY },
                Record::PartLook { id: 1, look: Look { shape: Shape::Mesh, transparency: 128, ..look() } },
                Record::PartMesh { id: 1, mesh: MeshRef { kind: MeshKind::SpecialMesh, mesh_type: 5, mesh: 1_234_567_890_123, texture: 9, scale: [1.0, 2.0, 3.0], offset: [0.0, 0.5, 0.0], vertex_color: [1.0, 1.0, 1.0] } },
                Record::Character { id: 3, local: true, root: 1, head: 0, health: 75.0, max_health: 100.0, team_color: [255, 0, 0], name: "builderman".into(), display_name: "Builder".into() },
                Record::Lighting(Lighting::default()),
                Record::Sky(Sky { present: true, faces: [1, 2, 3, 4, 5, 6], star_count: 3000, celestial_bodies_shown: true, ..Sky::default() }),
                Record::Atmosphere(Atmosphere { present: true, density: 0.3, ..Atmosphere::default() }),
                Record::Camera { pose, fov: 70.0 },
                Record::Focus { position: [0.0, 5.0, 0.0], radius: 256.0 },
                Record::CharacterDel { id: 3 },
                Record::PartDel { id: 1 },
            ],
        }
    }

    fn close(a: &Record, b: &Record) -> bool {
        // Quaternions lose precision on the wire; everything else is exact.
        let rot = |p: &Pose| p.rotation;
        match (a, b) {
            (Record::PartNew { pose: pa, .. }, Record::PartNew { pose: pb, .. })
            | (Record::PartPose { pose: pa, .. }, Record::PartPose { pose: pb, .. })
            | (Record::Camera { pose: pa, .. }, Record::Camera { pose: pb, .. }) => {
                pa.position == pb.position && rot(pa).iter().zip(rot(pb)).all(|(x, y)| (x - y).abs() < 1e-4)
            }
            _ => a == b,
        }
    }

    #[test]
    fn every_record_kind_survives_a_round_trip() {
        let frame = sample();
        let bytes = encode(&frame);
        let back = decode(&bytes).unwrap();
        assert_eq!((back.flags, back.generation, back.cursor), (frame.flags, frame.generation, frame.cursor));
        assert!(back.reset() && back.more());
        assert_eq!(back.records.len(), frame.records.len());
        for (a, b) in frame.records.iter().zip(&back.records) {
            assert!(close(a, b), "{a:?} != {b:?}");
        }
    }

    #[test]
    fn the_writer_keeps_its_budget_and_patches_the_header() {
        let frame = sample();
        let first = record_len(&frame.records[0]);
        let mut w = Writer::new(0, 1, 5, HEADER_BYTES + first + 10);
        assert!(w.push(&frame.records[0]));
        assert!(!w.push(&frame.records[0]), "a second PartNew does not fit");
        assert!(w.push(&Record::PartDel { id: 9 }), "a small record still fits");
        w.set_flags(FLAG_MORE);
        w.set_cursor(99);
        let back = decode(&w.finish()).unwrap();
        assert_eq!(back.records.len(), 2);
        assert_eq!((back.flags, back.cursor), (FLAG_MORE, 99));
    }

    #[test]
    fn readers_skip_unknown_records_and_refuse_damage() {
        let mut frame = sample();
        frame.records.insert(1, Record::Unknown { tag: 0x7e, payload: vec![1, 2, 3] });
        let bytes = encode(&frame);
        let back = decode(&bytes).unwrap();
        assert_eq!(back.records[1], Record::Unknown { tag: 0x7e, payload: vec![1, 2, 3] });
        assert_eq!(decode(&bytes[..bytes.len() - 1]), Err(Error::Truncated));
        assert_eq!(decode(b"RSM1...................."), Err(Error::BadMagic));
        let mut newer = bytes.clone();
        newer[4] = 2;
        assert_eq!(decode(&newer), Err(Error::Version(2)));
        // A PartDel whose payload is too long: writer and reader disagree.
        let mut w = Writer::new(0, 0, 0, usize::MAX);
        assert!(w.push(&Record::Unknown { tag: tag::PART_DEL, payload: vec![0; 5] }));
        assert_eq!(decode(&w.finish()), Err(Error::BadRecord(tag::PART_DEL)));
        let mut trailing = bytes;
        trailing.push(0);
        assert_eq!(decode(&trailing), Err(Error::Truncated));
    }

    #[test]
    fn long_names_are_cut_on_a_character_boundary() {
        let name = "é".repeat(200);
        let rec = Record::PartNew { id: 1, look: look(), pose: Pose::IDENTITY, group: 0, name, instance: String::new() };
        let back = decode(&encode(&Frame { records: vec![rec], ..Frame::default() })).unwrap();
        let Record::PartNew { name, .. } = &back.records[0] else { panic!() };
        assert_eq!(name.len(), 254);
        assert!(name.chars().all(|c| c == 'é'));
    }

    #[test]
    fn non_finite_numbers_are_written_as_zero() {
        let rec = Record::Focus { position: [f32::NAN, f32::INFINITY, 1.0], radius: f32::NEG_INFINITY };
        let back = decode(&encode(&Frame { records: vec![rec], ..Frame::default() })).unwrap();
        assert_eq!(back.records[0], Record::Focus { position: [0.0, 0.0, 1.0], radius: 0.0 });
    }
}
