//! The live 3D view's scene stream (features wave C, C2; see
//! ~/relcheck/features/wave-c-arch.md section 4.2.1): the parts, characters,
//! lighting and camera of the client's own world as RSC1 frames
//! (crate::scene_format), read straight from the world. Nothing here runs
//! Luau or calls a getter a game registered, so no game script can see it.
//!
//! Two pieces, both plain data (no `Rc`), kept by `live_ops::scene` on the VM
//! owner thread:
//! - `Tracker`: every BasePart under Workspace (Terrain aside) with its pose
//!   and bounds, and the characters (models with a Humanoid), kept current
//!   from the world's header log (what entered or left Workspace) and sync
//!   log (what changed). A first pass finds the parts in receipt order, a
//!   bounded slice at a time; another pass runs only when a log can't say
//!   what changed, and every 30 s as a safety net. Looks and meshes are read
//!   lazily, for parts a view shows.
//! - `View`: one subscription. Culls the tracker around its focus (bounding
//!   sphere, or box distance for big parts, with 10 % hysteresis; characters
//!   to four times the radius), keeps the nearest `max_parts`, and writes
//!   the records that turn what the viewer acknowledged into what the world
//!   holds now, within a byte and a time budget.
//!
//! Exactly once over a lossy pull: a pull acknowledging the pending frame
//! commits it and gets the next; one acknowledging the committed frame (the
//! last reply was lost) gets the pending one rebuilt from the committed
//! state; anything else starts over with `FLAG_RESET`.
use super::world::{self, HeaderMark, SyncCursor, World, WorldRef};
use crate::scene_format::{
    self as format, part_flags, Atmosphere, Lighting, Look, MeshKind, MeshRef, Pose, Record, Shape, Sky, Writer,
};
use mlua::Lua;
use serde_json::{json, Value as Json};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

/// Hash maps keyed by slots and ids, which every pull reads thousands of times.
type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;
type HashSet<K> = std::collections::HashSet<K, foldhash::fast::RandomState>;

/// Characters a view sends at most (each with at most `MAX_CHARACTER_PARTS`).
pub(crate) const MAX_CHARACTERS: usize = 200;
const MAX_CHARACTER_PARTS: usize = 200;
/// Parts whose bounding sphere is bigger than this are culled by the
/// distance to their box (a 2048-stud baseplate under you stays in view).
const BIG_RADIUS: f32 = 24.0;
/// A part in view leaves only beyond this many times the radius.
const STAY: f32 = 1.1;
/// Characters are culled at this many times the radius.
const CHARACTER_RANGE: f32 = 4.0;
/// A part moved less than this (studs) keeps its last sent pose.
const POSE_EPSILON: f32 = 0.002;
/// A safety pass over the whole world this often, while subscribed.
const RESCAN_EVERY: Duration = Duration::from_secs(30);
/// Subtrees of containers that moved into or out of Workspace walked per
/// refresh, and nodes visited by them; past either, a pass looks instead.
const MAX_ENUMERATIONS: usize = 64;
const MAX_ENUMERATED: usize = 20_000;
/// Character records (players' names, team colours) are re-read this often
/// even when nothing logged a change.
const CHARACTER_REFRESH: Duration = Duration::from_secs(2);
/// What a refresh spends at most on parts no view may show yet.
const DIRTY_BUDGET: Duration = Duration::from_millis(1);
/// The players' characters are matched to players again this often.
const ROSTER_REFRESH: Duration = Duration::from_secs(1);
/// Changed parts and new parts every pull handles whatever its time budget
/// says (the byte budget still applies): on a busy or loaded machine the
/// budget can be gone before the first of them, and the view would then
/// never fill in (a snapshot stuck at a few hundred parts, `more` forever).
const MIN_CHANGED: usize = 256;
const MIN_FRESH: usize = 256;

/// What a subscription culls around.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Focus {
    /// The local character's HumanoidRootPart (else its head, else the camera).
    Character,
    /// `Workspace.CurrentCamera.Focus` (else the camera's own position).
    Camera,
    /// A point (the free-fly camera).
    Point([f32; 3]),
}

/// The record groups a subscription wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Include {
    pub parts: bool,
    pub characters: bool,
    pub lighting: bool,
    pub camera: bool,
}

impl Default for Include {
    fn default() -> Self {
        Include { parts: true, characters: true, lighting: true, camera: true }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Settings {
    pub radius: f32,
    pub max_parts: usize,
    pub focus: Focus,
    pub include: Include,
}

/// Counts for `scene.pull`'s `stats`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FrameStats {
    pub in_view: usize,
    pub total_parts: usize,
    pub culled: usize,
    pub over_budget: usize,
    pub characters: usize,
    pub records: u32,
    pub discovering: bool,
}

/// One built frame.
pub(crate) struct Built {
    pub bytes: Vec<u8>,
    pub cursor: u64,
    pub more: bool,
    pub reset: bool,
    pub stats: FrameStats,
}

// ---------------------------------------------------------------- tracker

const DIRTY_POSE: u8 = 1;
const DIRTY_LOOK: u8 = 2;
const DIRTY_MESH: u8 = 4;

/// A part's appearance as last read (`None` in `Slot::look` = read again).
#[derive(Clone, Debug)]
struct LookInfo {
    look: Look,
    name: Box<str>,
    /// Hash of `look` (a PartLook record) and of the name (only PartNew carries it).
    hash: u64,
    name_hash: u64,
}

#[derive(Clone, Debug)]
struct Slot {
    /// 0 = free. Unique for the tracker's life, so a view can tell a reused slot.
    uid: u64,
    id: Box<str>,
    shape: Shape,
    position: [f32; 3],
    rotation: [f32; 4],
    half: [f32; 3],
    /// Bounding sphere radius (half the size's diagonal).
    radius: f32,
    /// Fully transparent: views leave it out unless it belongs to a character.
    hidden: bool,
    /// Its pose and bounds were read (a part the header log named is read
    /// later, within the refresh budget; until then no view culls it).
    known: bool,
    /// Character slot + 1 (0 = not part of a character).
    character: u32,
    dirty: u8,
    /// `Tracker::seq` when it was last read again (a view checks the parts
    /// read since its last frame).
    changed: u64,
    look: Option<LookInfo>,
    /// `None` = read again; `Some(None)` = the part has no mesh.
    mesh: Option<Option<MeshRef>>,
    pass: u32,
}

#[derive(Clone, Debug, Default)]
struct CharInfo {
    name: String,
    display_name: String,
    health: f32,
    max_health: f32,
    team_color: [u8; 3],
}

#[derive(Clone, Debug)]
struct CharSlot {
    uid: u64,
    model: Box<str>,
    humanoid: Box<str>,
    player: Option<Box<str>>,
    local: bool,
    root: Option<Box<str>>,
    head: Option<Box<str>>,
    info: Option<CharInfo>,
    read_at: Option<Instant>,
}

/// A pass over the world's receipt order looking for parts.
#[derive(Clone, Debug)]
struct Scan {
    order_epoch: u64,
    next: usize,
}

#[derive(Default)]
pub(crate) struct Tracker {
    slots: Vec<Slot>,
    free: Vec<u32>,
    index: HashMap<Box<str>, u32>,
    next_uid: u64,
    header: Option<HeaderMark>,
    sync: Option<SyncCursor>,
    scan: Option<Scan>,
    pass: u32,
    /// The first pass finished: every part under Workspace is known.
    complete: bool,
    rescan_at: Option<Instant>,
    part_classes: HashMap<Box<str>, bool>,
    workspace: Option<Box<str>>,
    local_character: Option<Box<str>>,
    chars: Vec<Option<CharSlot>>,
    /// Character model id -> character slot.
    char_index: HashMap<Box<str>, u32>,
    /// Humanoid, player and model ids -> character slot (for the sync log).
    char_watch: HashMap<Box<str>, u32>,
    roster: Option<(u64, Instant)>,
    player_of: HashMap<Box<str>, Box<str>>,
    /// Part id -> its SpecialMesh / BlockMesh / CylinderMesh child, and back.
    mesh_children: HashMap<Box<str>, Box<str>>,
    mesh_owner: HashMap<Box<str>, Box<str>>,
    mesh_children_stale: bool,
    dirty: std::collections::VecDeque<u32>,
    /// Parts named by a log but never read (no pose yet): read first.
    fresh: std::collections::VecDeque<u32>,
    /// Counts reads of dirty parts (see `Slot::changed`).
    seq: u64,
    /// Ids whose subtree must be walked (moved into or out of Workspace).
    enumerate: Vec<Box<str>>,
    pub(crate) refreshed: u64,
    pub(crate) passes: u64,
    /// Microseconds the last refresh spent: characters, header log,
    /// subtrees, sync log, mesh children, pass, dirty parts.
    pub(crate) timing: [u32; 7],
    /// What the last refresh did: header ids, subtrees walked, sync entries,
    /// parts settled.
    pub(crate) work: [u32; 4],
    /// Cumulative cost of settling parts: pose reads (ns, count), look
    /// reads (ns, count).
    pub(crate) reads: [u64; 4],
}

/// This thread's CPU time in ns (0 where it can't be read): costs that
/// don't count the time a busy machine kept the thread waiting.
pub(crate) fn cpu_ns() -> u64 {
    #[cfg(unix)]
    {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime writes one timespec we own.
        if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0 {
            return ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64;
        }
    }
    0
}

fn hash_of(value: impl Hash) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn look_hash(look: &Look) -> u64 {
    hash_of((
        look.shape as u8,
        look.flags,
        look.size.map(f32::to_bits),
        look.color,
        look.transparency,
        look.reflectance,
        look.material,
    ))
}

fn mesh_hash(mesh: &Option<MeshRef>) -> u64 {
    match mesh {
        None => 0,
        Some(m) => hash_of((
            m.kind as u8,
            m.mesh_type,
            m.mesh,
            m.texture,
            m.scale.map(f32::to_bits),
            m.offset.map(f32::to_bits),
            m.vertex_color.map(f32::to_bits),
        )) | 1,
    }
}

// ----- typed reads of the world (never Luau)

fn prop(w: &World, id: &str, key: &str) -> Option<Json> {
    world::get_property_from_world(w, id, key).ok().filter(|v| !v.is_null())
}

fn number(v: &Json) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite())
}

fn read_f32(w: &World, id: &str, key: &str) -> Option<f32> {
    prop(w, id, key).as_ref().and_then(number).map(|n| n as f32)
}

fn read_bool(w: &World, id: &str, key: &str) -> Option<bool> {
    prop(w, id, key).and_then(|v| v.as_bool())
}

fn read_enum(w: &World, id: &str, key: &str) -> Option<i64> {
    let v = prop(w, id, key)?;
    v.as_i64().or_else(|| v.get("$enum")?.get("value")?.as_i64())
}

fn vec3_of(v: &Json) -> Option<[f32; 3]> {
    let a = v.get("$vector3").unwrap_or(v).as_array().filter(|a| a.len() == 3)?;
    let mut out = [0.0f32; 3];
    for (o, x) in out.iter_mut().zip(a) {
        *o = number(x)? as f32;
    }
    Some(out)
}

fn read_vec3(w: &World, id: &str, key: &str) -> Option<[f32; 3]> {
    prop(w, id, key).as_ref().and_then(vec3_of)
}

fn color_of(v: &Json) -> Option<[f32; 3]> {
    let v = if v.get("$brickcolor").is_some() { super::sequences::brick_color_json(v).ok()? } else { v.clone() };
    let a = v.get("$color3")?.as_array().filter(|a| a.len() == 3)?;
    Some([number(&a[0])? as f32, number(&a[1])? as f32, number(&a[2])? as f32])
}

fn read_color(w: &World, id: &str, key: &str) -> Option<[f32; 3]> {
    prop(w, id, key).as_ref().and_then(color_of)
}

fn rgb8(c: [f32; 3]) -> [u8; 3] {
    c.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn unit8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn read_text(w: &World, id: &str, key: &str) -> String {
    match prop(w, id, key).map(super::reflection::as_address) {
        Some(Json::String(s)) => s,
        Some(Json::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn read_ref(w: &World, id: &str, key: &str) -> Option<String> {
    prop(w, id, key)?.get("$ref")?.as_str().map(str::to_owned)
}

/// The Roblox asset id in a content address: `rbxassetid://N`,
/// `http(s)://www.roblox.com/asset/?id=N` and the like, or a bare number. 0
/// for anything else (local `rbxasset://` files, empty).
pub(crate) fn asset_id(address: &str) -> u64 {
    let s = address.trim();
    let digits = |t: &str| -> u64 {
        let end = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
        if end == 0 || end > 19 {
            return 0;
        }
        t[..end].parse::<u64>().unwrap_or(0)
    };
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("rbxassetid://") {
        return digits(rest);
    }
    if lower.starts_with("rbxasset://") || lower.starts_with("rbxthumb://") || lower.starts_with("rbxhttp://") {
        return 0;
    }
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let Some(at) = lower.find("id=") else { return 0 };
        return digits(&lower[at + 3..]);
    }
    if !lower.is_empty() && lower.bytes().all(|b| b.is_ascii_digit()) {
        return digits(&lower);
    }
    0
}

fn read_asset(w: &World, id: &str, keys: &[&str]) -> u64 {
    for key in keys {
        let found = asset_id(&read_text(w, id, key));
        if found != 0 {
            return found;
        }
    }
    0
}

/// `Workspace.CurrentCamera` (as camera.rs reads it, from a borrowed world).
fn current_camera_of(w: &World) -> Option<String> {
    let workspace = w.services.get("Workspace")?;
    read_ref(w, workspace, "CurrentCamera").filter(|id| w.nodes.is_live(id))
}

fn frame_of(v: &Json) -> Option<([f64; 3], [f64; 9])> {
    let cf = v.get("$cframe")?;
    let p = cf.get("position")?.as_array().filter(|a| a.len() == 3)?;
    let r = cf.get("rotation")?.as_array().filter(|a| a.len() == 9)?;
    let mut position = [0.0; 3];
    for (o, x) in position.iter_mut().zip(p) {
        *o = number(x)?;
    }
    let mut rotation = [0.0; 9];
    for (o, x) in rotation.iter_mut().zip(r) {
        *o = number(x)?;
    }
    Some((position, rotation))
}

fn pose_from(position: [f64; 3], rotation: [f64; 9]) -> Option<([f32; 3], [f32; 4])> {
    if !position.iter().chain(rotation.iter()).all(|v| v.is_finite() && v.abs() < 1.0e30) {
        return None;
    }
    Some((position.map(|v| v as f32), format::quat::from_matrix(rotation.map(|v| v as f32))))
}

thread_local! {
    /// How poses were read (local packed frame, received frame without JSON,
    /// stored CFrame, the engine's reader), and the sampled cross-checks of
    /// the fast paths against the engine's reader (checked, differing).
    pub(crate) static PATHS: std::cell::Cell<[u64; 6]> = const { std::cell::Cell::new([0; 6]) };
}

fn count_path(slot: usize) {
    PATHS.with(|p| {
        let mut v = p.get();
        v[slot] += 1;
        p.set(v);
    });
}

/// The engine's own reader (`geometry::current_part_frame`): what scripts
/// read, merging a Position or angles that arrived after the CFrame.
fn engine_pose(w: &World, id: &str) -> Option<([f32; 3], [f32; 4])> {
    // A part known only by its Position (no CFrame or angles) stands unrotated.
    let frame = super::geometry::current_part_frame(w, id, true)
        .or_else(|_| super::geometry::current_part_frame(w, id, false))
        .ok()?;
    pose_from(frame.position, frame.rotation)
}

/// Every 64th fast read is checked against the engine's reader (the counts
/// are in `scene.stats`): the fast paths must give what scripts see.
fn checked(w: &World, id: &str, path: usize, pose: Option<([f32; 3], [f32; 4])>) -> Option<([f32; 3], [f32; 4])> {
    let n = PATHS.with(|p| p.get()[0] + p.get()[1] + p.get()[2]);
    if n % 64 == 0 {
        if let (Some((p, r)), Some((ep, er))) = (pose, engine_pose(w, id)) {
            count_path(4);
            let moved = (0..3).map(|k| (p[k] - ep[k]).abs()).fold(0.0f32, f32::max);
            let turned = format::quat::pack(r).iter().zip(format::quat::pack(er)).map(|(a, b)| (*a as i32 - b as i32).abs()).max().unwrap_or(0);
            if moved > 0.01 || turned > 1 {
                count_path(5);
                DIFFERENCES.with(|d| {
                    let mut d = d.borrow_mut();
                    if d.len() >= 8 {
                        d.remove(0);
                    }
                    d.push((path as u8, moved, turned));
                });
                return Some((ep, er));
            }
        }
    }
    pose
}

thread_local! {
    /// The last fast reads the check found different: (path, studs, packed rotation units).
    pub(crate) static DIFFERENCES: std::cell::RefCell<Vec<(u8, f32, i32)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn read_pose(w: &World, id: &str) -> Option<([f32; 3], [f32; 4])> {
    // Only a part whose CFrame is its newest pose takes a fast path; one
    // with a Position or angles received after it takes the engine's reader.
    let (position_newer, angles_newer) = super::geometry::pose_components(w, id, true);
    if !position_newer && !angles_newer {
        // A frame this client wrote (physics, animation): numbers, no JSON.
        if let Some((position, rotation)) = world::local_fields(w, id).and_then(|f| f.packed_frame()) {
            count_path(0);
            return checked(w, id, 0, pose_from(position, rotation));
        }
        // A received part not yet expanded: its CFrame or ReplicationPV,
        // whichever is newer, without JSON.
        if !w.nodes.is_materialized(id) {
            if let Some((position, rotation)) = w.nodes.projected(id).and_then(|p| p.projected_cframe()) {
                count_path(1);
                return checked(w, id, 1, pose_from(position, rotation));
            }
        }
        if let Some((position, rotation)) = prop(w, id, "CFrame").as_ref().and_then(frame_of) {
            count_path(2);
            return checked(w, id, 2, pose_from(position, rotation));
        }
    }
    // (Measured live in place 1818, 26 Dec 2026: for 79 % of these the
    // received frame differs from what the engine reports, which merges
    // local animation and physics, so there is no cheaper equivalent.)
    count_path(3);
    engine_pose(w, id)
}

fn shape_of(w: &World, id: &str, class: &str) -> Shape {
    match class {
        "WedgePart" => Shape::Wedge,
        "CornerWedgePart" => Shape::CornerWedge,
        "TrussPart" => Shape::Truss,
        "MeshPart" => Shape::Mesh,
        "UnionOperation" | "NegateOperation" | "IntersectOperation" | "PartOperation" => Shape::Union,
        _ if world::class_is_a(class, "Part") => match read_enum(w, id, "Shape").unwrap_or(1) {
            0 => Shape::Ball,
            2 => Shape::Cylinder,
            3 => Shape::Wedge,
            4 => Shape::CornerWedge,
            _ => Shape::Block,
        },
        _ => Shape::Block,
    }
}

/// `Transparency` with `LocalTransparencyModifier`, as the client draws it.
fn transparency(w: &World, id: &str, local_modifier: bool) -> f32 {
    let t = read_f32(w, id, "Transparency").unwrap_or(0.0).clamp(0.0, 1.0);
    if !local_modifier {
        return t;
    }
    let l = read_f32(w, id, "LocalTransparencyModifier").unwrap_or(0.0).clamp(0.0, 1.0);
    1.0 - (1.0 - t) * (1.0 - l)
}

fn read_look(w: &World, id: &str, shape: Shape, size: [f32; 3], character: bool) -> LookInfo {
    let mut flags = 0u16;
    if read_bool(w, id, "CastShadow").unwrap_or(true) {
        flags |= part_flags::CAST_SHADOW;
    }
    if read_bool(w, id, "Anchored").unwrap_or(false) {
        flags |= part_flags::ANCHORED;
    }
    let color = read_color(w, id, "Color").map(rgb8).unwrap_or([163, 162, 165]);
    let look = Look {
        shape,
        flags,
        size,
        color,
        transparency: unit8(transparency(w, id, character)),
        reflectance: unit8(read_f32(w, id, "Reflectance").unwrap_or(0.0)),
        material: read_enum(w, id, "Material").unwrap_or(256).clamp(0, u16::MAX as i64) as u16,
    };
    let name: Box<str> = w.nodes.header_name(id).map(|n| n.into_owned()).unwrap_or_default().into_boxed_str();
    let (hash, name_hash) = (look_hash(&look), hash_of(&*name));
    LookInfo { look, name, hash, name_hash }
}

fn read_mesh(w: &World, id: &str, class: &str, size: [f32; 3], child: Option<&str>) -> Option<MeshRef> {
    if class == "MeshPart" {
        let mesh = read_asset(w, id, &["MeshId", "MeshContent"]);
        let texture = read_asset(w, id, &["TextureID", "TextureContent"]);
        // Size / MeshSize scales the mesh's own bounds to the part; 0 on an
        // axis = MeshSize unknown, fit the mesh's bounds to Size instead.
        let mesh_size = read_vec3(w, id, "MeshSize").unwrap_or([0.0; 3]);
        let scale = std::array::from_fn(|k| if mesh_size[k].abs() > 1e-6 { size[k] / mesh_size[k] } else { 0.0 });
        return Some(MeshRef { kind: MeshKind::MeshPart, mesh_type: 0, mesh, texture, scale, offset: [0.0; 3], vertex_color: [1.0; 3] });
    }
    let child = child?;
    let class = w.nodes.live_class_name(child)?;
    let scale = read_vec3(w, child, "Scale").unwrap_or([1.0; 3]);
    let offset = read_vec3(w, child, "Offset").unwrap_or([0.0; 3]);
    Some(match class {
        "SpecialMesh" => MeshRef {
            kind: MeshKind::SpecialMesh,
            mesh_type: read_enum(w, child, "MeshType").unwrap_or(5).clamp(0, 255) as u8,
            mesh: read_asset(w, child, &["MeshId", "MeshContent"]),
            texture: read_asset(w, child, &["TextureId", "TextureContent"]),
            scale,
            offset,
            vertex_color: read_vec3(w, child, "VertexColor").unwrap_or([1.0; 3]),
        },
        "BlockMesh" => MeshRef { kind: MeshKind::BlockMesh, mesh_type: 6, mesh: 0, texture: 0, scale, offset, vertex_color: [1.0; 3] },
        "CylinderMesh" => MeshRef { kind: MeshKind::CylinderMesh, mesh_type: 4, mesh: 0, texture: 0, scale, offset, vertex_color: [1.0; 3] },
        _ => return None,
    })
}

const MESH_CLASSES: [&str; 3] = ["SpecialMesh", "BlockMesh", "CylinderMesh"];

impl Tracker {
    pub(crate) fn new() -> Self {
        Self { next_uid: 1, pass: 1, mesh_children_stale: true, ..Self::default() }
    }

    pub(crate) fn part_count(&self) -> usize {
        self.index.len()
    }

    pub(crate) fn complete(&self) -> bool {
        self.complete
    }

    /// Parts found and not read yet: a view can't place them until they are.
    pub(crate) fn unread(&self) -> usize {
        self.fresh.len()
    }

    fn is_part_class(&mut self, class: &str) -> bool {
        if let Some(&known) = self.part_classes.get(class) {
            return known;
        }
        let part = class != "Terrain" && world::class_is_a(class, "BasePart");
        if self.part_classes.len() < 4096 {
            self.part_classes.insert(class.into(), part);
        }
        part
    }

    /// Whether `id` is a live descendant of Workspace, and the character it
    /// belongs to (the nearest character model above it).
    fn placement(&self, w: &World, id: &str) -> Option<u32> {
        let workspace = self.workspace.as_deref()?;
        let (_, live, mut parent) = w.nodes.ancestry_ref(id)?;
        if !live {
            return None;
        }
        let mut character = None;
        if let Some(&c) = self.char_index.get(id) {
            character = Some(c);
        }
        for _ in 0..128 {
            let current = parent?;
            if current == workspace {
                return Some(character.map_or(0, |c| c + 1));
            }
            if character.is_none() {
                if let Some(&c) = self.char_index.get(current) {
                    character = Some(c);
                }
            }
            let (_, live, up) = w.nodes.ancestry_ref(current)?;
            if !live {
                return None;
            }
            parent = up;
        }
        None
    }

    /// Adds or refreshes the part `id` found under Workspace in character
    /// `character` (+1, 0 = none). A new part's pose and bounds are read now
    /// (`read`, a pass, which keeps its own time budget) or later, within
    /// the refresh budget (`settle`).
    fn upsert(&mut self, w: &World, id: &str, class: &str, character: u32, read: bool) {
        if let Some(&slot) = self.index.get(id) {
            let pass = self.pass;
            let s = &mut self.slots[slot as usize];
            s.pass = pass;
            if s.character != character {
                s.character = character;
                s.look = None;
                // Character parts show even when transparent: visibility changes.
                self.mark(slot, DIRTY_LOOK);
            }
            return;
        }
        let uid = self.next_uid;
        self.next_uid += 1;
        let mut slot = Slot {
            uid,
            id: id.into(),
            shape: shape_of(w, id, class),
            position: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            half: [0.5; 3],
            radius: 0.87,
            hidden: false,
            known: false,
            character,
            dirty: 0,
            changed: self.seq,
            look: None,
            mesh: None,
            pass: self.pass,
        };
        if read {
            let Some((position, rotation)) = read_pose(w, id) else { return };
            let size = read_vec3(w, id, "Size").unwrap_or([4.0, 1.0, 2.0]).map(|v| v.abs());
            slot.position = position;
            slot.rotation = rotation;
            slot.half = size.map(|v| v * 0.5);
            slot.radius = (slot.half[0] * slot.half[0] + slot.half[1] * slot.half[1] + slot.half[2] * slot.half[2]).sqrt();
            slot.hidden = character == 0 && transparency(w, id, false) >= 0.999;
            slot.known = true;
        }
        let index = match self.free.pop() {
            Some(index) => {
                self.slots[index as usize] = slot;
                index
            }
            None => {
                self.slots.push(slot);
                (self.slots.len() - 1) as u32
            }
        };
        self.index.insert(id.into(), index);
        if !read {
            self.slots[index as usize].dirty = DIRTY_POSE | DIRTY_LOOK;
            self.fresh.push_back(index);
        }
    }

    fn remove(&mut self, id: &str) {
        if let Some(slot) = self.index.remove(id) {
            if !self.slots[slot as usize].known {
                self.fresh.retain(|f| *f != slot);
            }
            let s = &mut self.slots[slot as usize];
            s.uid = 0;
            s.look = None;
            s.mesh = None;
            s.dirty = 0;
            self.free.push(slot);
        }
    }

    /// Re-checks one id the header log named: a part (enters, moves or
    /// leaves), a container (its subtree may have), a mesh child or a Humanoid.
    fn recheck(&mut self, w: &World, id: &str) {
        let Some((class, _, _)) = w.nodes.ancestry_ref(id) else {
            // Gone from the world.
            self.remove(id);
            if self.mesh_owner.contains_key(id) {
                self.mesh_children_stale = true;
            }
            return;
        };
        let class: Box<str> = class.into();
        if self.is_part_class(&class) {
            match self.placement(w, id) {
                Some(character) => {
                    self.upsert(w, id, &class, character, false);
                    if let Some(&slot) = self.index.get(id) {
                        // A rename or a move: read the look (name) again.
                        self.mark(slot, DIRTY_POSE | DIRTY_LOOK | DIRTY_MESH);
                    }
                }
                None => self.remove(id),
            }
            return;
        }
        if MESH_CLASSES.contains(&&*class) {
            self.mesh_children_stale = true;
            return;
        }
        // (Humanoids and character models: `refresh_characters` reads them
        // every refresh.) A container: what it holds may have entered or
        // left Workspace.
        let mut limit = 4096usize;
        if w.holds_part_within(id, &mut limit) != Some(false) && self.enumerate.iter().all(|e| &**e != id) {
            self.enumerate.push(id.into());
        }
    }

    fn mark(&mut self, slot: u32, bits: u8) {
        let s = &mut self.slots[slot as usize];
        if s.uid == 0 {
            return;
        }
        if s.dirty == 0 {
            self.dirty.push_back(slot);
        }
        s.dirty |= bits;
    }

    /// Reads what a dirty slot needs: its pose, its bounds and visibility,
    /// and forgets the look and mesh read before (read again when shown).
    fn settle(&mut self, w: &World, slot: u32) {
        let s = &mut self.slots[slot as usize];
        if s.uid == 0 || s.dirty == 0 {
            return;
        }
        self.seq += 1;
        s.changed = self.seq;
        let dirty = std::mem::take(&mut s.dirty);
        let at = cpu_ns();
        if dirty & DIRTY_POSE != 0 {
            if let Some((position, rotation)) = read_pose(w, &s.id) {
                s.position = position;
                s.rotation = rotation;
                s.known = true;
            }
            self.reads[0] += cpu_ns().saturating_sub(at);
            self.reads[1] += 1;
        }
        if dirty & DIRTY_LOOK != 0 {
            let at = cpu_ns();
            if let Some(size) = read_vec3(w, &s.id, "Size") {
                let size = size.map(f32::abs);
                s.half = size.map(|v| v * 0.5);
                s.radius = (s.half[0] * s.half[0] + s.half[1] * s.half[1] + s.half[2] * s.half[2]).sqrt();
            }
            s.hidden = s.character == 0 && transparency(w, &s.id, false) >= 0.999;
            s.look = None;
            // A MeshPart's mesh scale follows its size.
            s.mesh = None;
            self.reads[2] += cpu_ns().saturating_sub(at);
            self.reads[3] += 1;
        }
        if dirty & DIRTY_MESH != 0 {
            s.mesh = None;
        }
    }

    fn refresh_mesh_children(&mut self, w: &World) {
        self.mesh_children_stale = false;
        let mut children: HashMap<Box<str>, Box<str>> = HashMap::default();
        for class in MESH_CLASSES {
            for child in w.nodes.live_class_ids(class) {
                let Some(parent) = w.nodes.live_parent_str(child) else { continue };
                if !self.index.contains_key(parent.as_ref()) {
                    continue;
                }
                children.entry(parent.as_ref().into()).or_insert_with(|| child.into());
            }
        }
        // Parts whose mesh child changed read their mesh again.
        let mut changed = Vec::new();
        for (part, child) in &children {
            if self.mesh_children.get(part) != Some(child) {
                changed.push(part.clone());
            }
        }
        for part in self.mesh_children.keys() {
            if !children.contains_key(part) {
                changed.push(part.clone());
            }
        }
        for part in changed {
            if let Some(&slot) = self.index.get(&part) {
                self.mark(slot, DIRTY_MESH);
            }
        }
        self.mesh_owner = children.iter().map(|(p, c)| (c.clone(), p.clone())).collect();
        self.mesh_children = children;
    }

    /// The characters: models under Workspace holding a Humanoid.
    fn refresh_characters(&mut self, w: &World, now: Instant) {
        let workspace = self.workspace.clone();
        // Which player each character belongs to.
        let roster = w.nodes.roster_epoch;
        let roster_due = self.roster.is_none_or(|(epoch, at)| epoch != roster || now.duration_since(at) >= ROSTER_REFRESH);
        if roster_due {
            self.roster = Some((roster, now));
            self.player_of.clear();
            if let Some(players) = w.services.get("Players") {
                for player in world::world_children(w, players).into_iter().take(1000) {
                    if w.nodes.live_class_name(&player) != Some("Player") {
                        continue;
                    }
                    if let Some(model) = read_ref(w, &player, "Character") {
                        self.player_of.insert(model.into(), player.into());
                    }
                }
            }
            self.local_character = super::services::live_local_player(w)
                .and_then(|player| read_ref(w, player, "Character"))
                .map(Into::into);
        }
        let mut found: Vec<(Box<str>, Box<str>)> = Vec::new();
        for humanoid in w.nodes.live_class_ids("Humanoid") {
            let Some(model) = w.nodes.live_parent_str(humanoid) else { continue };
            if w.nodes.live_class_name(&model) != Some("Model") {
                continue;
            }
            // Under Workspace?
            let mut cur = w.nodes.live_parent_str(&model).map(|p| p.into_owned());
            let mut inside = false;
            for _ in 0..128 {
                let Some(id) = cur else { break };
                if workspace.as_deref() == Some(id.as_str()) {
                    inside = true;
                    break;
                }
                cur = w.nodes.live_parent_str(&id).map(|p| p.into_owned());
            }
            if inside && !found.iter().any(|(m, _)| **m == *model) {
                found.push((model.as_ref().into(), humanoid.into()));
            }
            if found.len() >= 4 * MAX_CHARACTERS {
                break;
            }
        }
        let mut retag: Vec<Box<str>> = Vec::new();
        // Characters that are gone.
        for c in 0..self.chars.len() {
            let gone = match &self.chars[c] {
                Some(ch) => !found.iter().any(|(m, h)| *m == ch.model && *h == ch.humanoid),
                None => false,
            };
            if gone {
                let ch = self.chars[c].take().unwrap();
                self.char_index.remove(&ch.model);
                retag.push(ch.model);
            }
        }
        // New ones.
        for (model, humanoid) in found {
            if self.char_index.contains_key(&model) {
                continue;
            }
            let uid = self.next_uid;
            self.next_uid += 1;
            let slot = CharSlot {
                uid,
                model: model.clone(),
                humanoid,
                player: None,
                local: false,
                root: None,
                head: None,
                info: None,
                read_at: None,
            };
            let index = match self.chars.iter().position(Option::is_none) {
                Some(i) => {
                    self.chars[i] = Some(slot);
                    i
                }
                None => {
                    self.chars.push(Some(slot));
                    self.chars.len() - 1
                }
            };
            self.char_index.insert(model.clone(), index as u32);
            retag.push(model);
        }
        // Parts of characters that came or went change their membership.
        for model in retag {
            if self.enumerate.iter().all(|e| *e != model) {
                self.enumerate.push(model);
            }
        }
        // Who each character is, its root and head; what the sync log watches.
        self.char_watch.clear();
        let local = self.local_character.clone();
        for (c, ch) in self.chars.iter_mut().enumerate() {
            let Some(ch) = ch else { continue };
            let player = self.player_of.get(&ch.model).cloned();
            if player != ch.player {
                ch.player = player;
                ch.info = None;
            }
            ch.local = local.as_deref() == Some(&*ch.model);
            // Its root and head: looked up when it appears and then with the
            // roster (once a second), not on every pull.
            if ch.read_at.is_none() || roster_due {
                ch.root = w.first_child_named(&ch.model, "HumanoidRootPart").map(Into::into);
                ch.head = w.first_child_named(&ch.model, "Head").map(Into::into);
            }
            if ch.read_at.is_none_or(|at| now.duration_since(at) >= CHARACTER_REFRESH) {
                ch.info = None;
            }
            for id in [Some(&ch.model), Some(&ch.humanoid), ch.player.as_ref()].into_iter().flatten() {
                self.char_watch.insert(id.clone(), c as u32);
            }
        }
    }

    fn char_info(&mut self, w: &World, c: u32, now: Instant) -> Option<&CharInfo> {
        let ch = self.chars.get_mut(c as usize)?.as_mut()?;
        if ch.info.is_none() {
            let health = read_f32(w, &ch.humanoid, "Health").unwrap_or(100.0);
            let max_health = read_f32(w, &ch.humanoid, "MaxHealth").unwrap_or(100.0);
            let model_name = w.nodes.header_name(&ch.model).map(|n| n.into_owned()).unwrap_or_default();
            let (name, player_display, team_color) = match &ch.player {
                Some(player) => {
                    let name = w.nodes.header_name(player).map(|n| n.into_owned()).unwrap_or_else(|| model_name.clone());
                    let display = read_text(w, player, "DisplayName");
                    let neutral = read_bool(w, player, "Neutral").unwrap_or(true);
                    let team = if neutral { None } else { read_color(w, player, "TeamColor").map(rgb8) };
                    (name, display, team.unwrap_or([255, 255, 255]))
                }
                None => (model_name.clone(), String::new(), [255, 255, 255]),
            };
            let humanoid_display = read_text(w, &ch.humanoid, "DisplayName");
            let display_name = [humanoid_display, player_display].into_iter().find(|s| !s.is_empty()).unwrap_or_else(|| name.clone());
            ch.info = Some(CharInfo { name, display_name, health, max_health, team_color });
            ch.read_at = Some(now);
        }
        ch.info.as_ref()
    }

    /// Brings the tracker up to date: the logs since the last refresh, then
    /// the pass in progress and the dirty parts, within `budget`.
    pub(crate) fn refresh(&mut self, world: &WorldRef, budget: Duration) {
        let start = Instant::now();
        let deadline = start + budget;
        let w = world.borrow();
        self.refreshed += 1;
        let workspace: Option<Box<str>> = w.services.get("Workspace").map(|s| s.as_str().into());
        if workspace != self.workspace {
            // A new Workspace (or the first look): start over.
            let (next_uid, pass, seq) = (self.next_uid, self.pass, self.seq);
            *self = Tracker { next_uid, pass: pass + 1, seq, mesh_children_stale: true, ..Tracker::default() };
            self.workspace = workspace;
        }
        if self.workspace.is_none() {
            return;
        }
        let now = Instant::now();
        let mut lap = Instant::now();
        let mut phase = |timing: &mut [u32; 7], slot: usize| {
            let now = Instant::now();
            timing[slot] = now.duration_since(lap).as_micros().min(u32::MAX as u128) as u32;
            lap = now;
        };
        self.work = [0; 4];
        self.refresh_characters(&w, now);
        phase(&mut self.timing, 0);
        // The header log: what entered, moved within or left Workspace.
        match self.header {
            Some(mark) => {
                let mut ids: Vec<Box<str>> = Vec::new();
                let mut seen: HashSet<Box<str>> = HashSet::default();
                let known = w.nodes.header_changes_since(mark, |id| {
                    if !seen.contains(id) {
                        seen.insert(id.into());
                        ids.push(id.into());
                    }
                    false
                });
                if known.is_none() {
                    self.start_pass(&w);
                } else {
                    self.work[0] = ids.len() as u32;
                    for id in ids {
                        self.recheck(&w, &id);
                    }
                }
            }
            None => self.start_pass(&w),
        }
        self.header = Some(w.nodes.header_mark());
        phase(&mut self.timing, 1);
        // Containers that moved: their parts, a bounded number of subtrees.
        if !self.enumerate.is_empty() {
            let mut roots = std::mem::take(&mut self.enumerate);
            // A subtree inside another one walked here is covered by it (a
            // character spawning names its model and every accessory).
            let named: HashSet<Box<str>> = roots.iter().cloned().collect();
            roots.retain(|root| {
                let mut up = w.nodes.parent_str(root).flatten().map(|p| p.into_owned());
                for _ in 0..128 {
                    let Some(id) = up else { return true };
                    if named.contains(id.as_str()) {
                        return false;
                    }
                    up = w.nodes.parent_str(&id).flatten().map(|p| p.into_owned());
                }
                true
            });
            self.work[1] = roots.len() as u32;
            if roots.len() > MAX_ENUMERATIONS {
                self.start_pass(&w);
            } else {
                let mut visited = 0usize;
                for root in roots {
                    let below = world::world_descendants(&w, &root);
                    visited += below.len();
                    if visited > MAX_ENUMERATED {
                        self.start_pass(&w);
                        break;
                    }
                    for id in std::iter::once(root.to_string()).chain(below) {
                        let Some(class) = w.nodes.live_class_name(&id).map(str::to_owned) else {
                            self.remove(&id);
                            continue;
                        };
                        if !self.is_part_class(&class) {
                            continue;
                        }
                        match self.placement(&w, &id) {
                            Some(character) => self.upsert(&w, &id, &class, character, false),
                            None => self.remove(&id),
                        }
                    }
                }
            }
        }
        phase(&mut self.timing, 2);
        // The sync log: what changed.
        if let Some(cursor) = self.sync {
            // Which tracked parts were written, and how: a pose or a received
            // motion (CFrame, velocities) moves a part; anything else may
            // change its look. Every entry comes through the first walk; the
            // second (the physics journal) leaves out visual-only writes and
            // marks motion, so a part's look is read again only for a visual
            // write (more entries in the first walk) or a general one.
            let mut writes: HashMap<u32, [u32; 3]> = HashMap::default();
            let Tracker { index, slots, dirty, mesh_owner, char_watch, chars, .. } = self;
            let mut stale_chars: Vec<u32> = Vec::new();
            let mut entries = 0u32;
            let known = w.nodes.changes_with_pose_since(cursor, |id, pose_only| {
                entries += 1;
                if let Some(&slot) = index.get(id) {
                    let counts = writes.entry(slot).or_default();
                    if !pose_only {
                        counts[0] += 1;
                    }
                } else if let Some(part) = mesh_owner.get(id) {
                    if let Some(&slot) = index.get(part) {
                        let s = &mut slots[slot as usize];
                        if s.dirty == 0 {
                            dirty.push_back(slot);
                        }
                        s.dirty |= DIRTY_MESH;
                    }
                } else if let Some(&c) = char_watch.get(id) {
                    stale_chars.push(c);
                }
            });
            let physics = known
                && w.nodes.physics_changes_with_motion_since(cursor, |id, pose, motion| {
                    if let Some(counts) = index.get(id).and_then(|slot| writes.get_mut(slot)) {
                        if !pose {
                            counts[1] += 1;
                            if !motion {
                                counts[2] += 1;
                            }
                        }
                    }
                });
            for (slot, [all, physical, general]) in writes {
                let look = if physics { general > 0 || all > physical } else { all > 0 };
                let s = &mut slots[slot as usize];
                if s.dirty == 0 {
                    dirty.push_back(slot);
                }
                s.dirty |= if look { DIRTY_POSE | DIRTY_LOOK } else { DIRTY_POSE };
            }
            for c in stale_chars {
                if let Some(Some(ch)) = chars.get_mut(c as usize) {
                    ch.info = None;
                }
            }
            self.work[2] = entries;
            if !known {
                // The log can't say: read every part again, a slice at a time.
                for slot in 0..self.slots.len() as u32 {
                    self.mark(slot, DIRTY_POSE | DIRTY_LOOK | DIRTY_MESH);
                }
            }
        }
        self.sync = Some(w.nodes.sync_cursor());
        phase(&mut self.timing, 3);
        if self.mesh_children_stale {
            self.refresh_mesh_children(&w);
        }
        phase(&mut self.timing, 4);
        if self.rescan_at.is_some_and(|at| now >= at) && self.scan.is_none() {
            self.start_pass(&w);
        }
        // The pass in progress, then the dirty parts, in what is left: at
        // most DIRTY_BUDGET of it, oldest first. A view reads the parts it
        // shows itself (`settle` on demand); this keeps the others' poses
        // current enough to cull.
        self.discover_with(&w, deadline);
        phase(&mut self.timing, 5);
        while Instant::now() < deadline {
            let Some(slot) = self.fresh.pop_front() else { break };
            self.settle(&w, slot);
            self.work[3] += 1;
        }
        let dirty_deadline = deadline.min(Instant::now() + DIRTY_BUDGET);
        while Instant::now() < dirty_deadline {
            let Some(slot) = self.dirty.pop_front() else { break };
            self.settle(&w, slot);
            self.work[3] += 1;
        }
        phase(&mut self.timing, 6);
    }

    fn start_pass(&mut self, w: &World) {
        self.pass = self.pass.wrapping_add(1);
        self.scan = Some(Scan { order_epoch: w.order_epoch, next: 0 });
        self.mesh_children_stale = true;
    }

    /// Advances the pass in progress until `budget` is spent (VM owner
    /// thread, between frames).
    pub(crate) fn discover(&mut self, world: &WorldRef, budget: Duration) {
        if self.scan.is_none() || self.workspace.is_none() {
            return;
        }
        let w = world.borrow();
        self.discover_with(&w, Instant::now() + budget);
    }

    fn discover_with(&mut self, w: &World, deadline: Instant) {
        let Some(mut scan) = self.scan.take() else { return };
        if scan.order_epoch != w.order_epoch {
            // The receipt order was replaced: start the pass over.
            scan = Scan { order_epoch: w.order_epoch, next: 0 };
        }
        let mut checked = 0usize;
        let order_len = w.order_len();
        while scan.next < order_len {
            if checked % 256 == 0 && Instant::now() >= deadline {
                self.scan = Some(scan);
                return;
            }
            checked += 1;
            let Some(id) = w.header_order_from(scan.next).next() else { break };
            scan.next += 1;
            let Some((class, live, _)) = w.nodes.ancestry_ref(id) else { continue };
            if !live {
                continue;
            }
            let class: Box<str> = class.into();
            if !self.is_part_class(&class) {
                continue;
            }
            if let Some(character) = self.placement(w, id) {
                self.upsert(w, id, &class, character, true);
            }
        }
        // The pass is over: what it didn't find has left.
        let pass = self.pass;
        let stale: Vec<Box<str>> = self.slots.iter().filter(|s| s.uid != 0 && s.pass != pass).map(|s| s.id.clone()).collect();
        for id in stale {
            self.remove(&id);
        }
        self.complete = true;
        self.passes += 1;
        self.rescan_at = Some(Instant::now() + RESCAN_EVERY);
        self.mesh_children_stale = true;
        self.refresh_mesh_children(w);
    }

    fn slot_look(&mut self, w: &World, slot: u32) -> &LookInfo {
        self.settle(w, slot);
        let local_character = self.local_character.clone();
        let char_model = {
            let s = &self.slots[slot as usize];
            (s.character != 0).then(|| self.chars.get(s.character as usize - 1).and_then(|c| c.as_ref()).map(|c| c.model.clone())).flatten()
        };
        let s = &mut self.slots[slot as usize];
        if s.look.is_none() {
            let mut info = read_look(w, &s.id, s.shape, s.half.map(|v| v * 2.0), s.character != 0);
            if s.character != 0 {
                info.look.flags |= part_flags::CHARACTER;
                if char_model.is_some() && char_model == local_character {
                    info.look.flags |= part_flags::LOCAL_CHARACTER;
                }
                info.hash = look_hash(&info.look);
            }
            s.look = Some(info);
        }
        s.look.as_ref().unwrap()
    }

    fn slot_mesh(&mut self, w: &World, slot: u32) -> Option<MeshRef> {
        self.settle(w, slot);
        let s = &self.slots[slot as usize];
        if let Some(mesh) = s.mesh {
            return mesh;
        }
        let class = w.nodes.live_class_name(&s.id).unwrap_or("").to_owned();
        let child = self.mesh_children.get(&s.id).cloned();
        let mesh = read_mesh(w, &s.id, &class, s.half.map(|v| v * 2.0), child.as_deref());
        self.slots[slot as usize].mesh = Some(mesh);
        mesh
    }

    /// The focus point of `focus`, and whether it is known.
    fn focus_point(&self, w: &World, focus: &Focus) -> Option<[f32; 3]> {
        let camera = || -> Option<[f32; 3]> {
            let camera = current_camera_of(w)?;
            prop(w, &camera, "Focus")
                .and_then(|f| f.get("$cframe")?.get("position").and_then(vec3_of))
                .or_else(|| prop(w, &camera, "CFrame").and_then(|f| f.get("$cframe")?.get("position").and_then(vec3_of)))
        };
        match focus {
            Focus::Point(p) => Some(*p),
            Focus::Camera => camera(),
            Focus::Character => {
                let model = self.local_character.as_deref();
                let part = model.and_then(|m| {
                    w.first_child_named(m, "HumanoidRootPart")
                        .or_else(|| w.first_child_named(m, "Head"))
                        .or_else(|| read_ref(w, m, "PrimaryPart"))
                });
                part.and_then(|p| self.index.get(p.as_str()).map(|&s| self.slots[s as usize].position).or_else(|| read_pose(w, &p).map(|(pos, _)| pos)))
                    .or_else(camera)
            }
        }
    }
}

/// Distance from `point` to a part: its box for big parts, else its
/// bounding sphere.
fn distance(s: &Slot, point: [f32; 3]) -> f32 {
    let d = [point[0] - s.position[0], point[1] - s.position[1], point[2] - s.position[2]];
    if s.radius <= BIG_RADIUS {
        return ((d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() - s.radius).max(0.0);
    }
    // Into the part's frame: R^T d.
    let m = format::quat::to_matrix(s.rotation);
    let local = [
        m[0] * d[0] + m[3] * d[1] + m[6] * d[2],
        m[1] * d[0] + m[4] * d[1] + m[7] * d[2],
        m[2] * d[0] + m[5] * d[1] + m[8] * d[2],
    ];
    let q = std::array::from_fn::<f32, 3, _>(|k| (local[k].abs() - s.half[k]).max(0.0));
    (q[0] * q[0] + q[1] * q[1] + q[2] * q[2]).sqrt()
}

fn packed_pose(position: [f32; 3], rotation: [f32; 4]) -> ([f32; 3], [i16; 4]) {
    (position, format::quat::pack(rotation))
}

// ---------------------------------------------------------------- view

#[derive(Clone, Copy, Debug)]
struct ShownPart {
    uid: u64,
    eid: u32,
    position: [f32; 3],
    rotation: [i16; 4],
    look: u64,
    name: u64,
    mesh: u64,
    group: u32,
}

#[derive(Clone, Copy, Debug)]
struct ShownChar {
    uid: u64,
    eid: u32,
    hash: u64,
}

#[derive(Clone, Debug, Default)]
struct Shown {
    /// The frame the viewer applied last (0 = it has nothing).
    cursor: u64,
    parts: HashMap<u32, ShownPart>,
    /// One bit per tracker slot in `parts` (any uid).
    bits: Vec<u64>,
    chars: HashMap<u32, ShownChar>,
    lighting: Option<u64>,
    sky: Option<u64>,
    atmosphere: Option<u64>,
    camera: Option<u64>,
    camera_at: Option<Instant>,
    focus: Option<([f32; 3], f32)>,
    /// The tracker's `seq` this frame was built at: parts read again since
    /// then are checked, and so are `recheck` (changes a frame had no room for).
    seq: u64,
    recheck: Vec<u32>,
}

impl Shown {
    fn set_bit(&mut self, slot: u32, on: bool) {
        let word = slot as usize / 64;
        if word >= self.bits.len() {
            if !on {
                return;
            }
            self.bits.resize(word + 1, 0);
        }
        if on {
            self.bits[word] |= 1 << (slot % 64);
        } else {
            self.bits[word] &= !(1 << (slot % 64));
        }
    }
    fn has(&self, slot: u32) -> bool {
        self.bits.get(slot as usize / 64).is_some_and(|w| w & (1 << (slot % 64)) != 0)
    }
}

enum Op {
    Part(u32, Option<ShownPart>),
    Char(u32, Option<ShownChar>),
}

struct Pending {
    cursor: u64,
    seq: u64,
    recheck: Vec<u32>,
    ops: Vec<Op>,
    lighting: Option<u64>,
    sky: Option<u64>,
    atmosphere: Option<u64>,
    camera: Option<(u64, Instant)>,
    focus: Option<([f32; 3], f32)>,
}

pub(crate) struct View {
    pub settings: Settings,
    committed: Shown,
    pending: Option<Pending>,
    next_eid: u32,
    next_cursor: u64,
    /// Mesh asset ids this view has sent (what `scene.asset` may fetch).
    pub meshes: HashSet<u64>,
    want: Vec<u64>,
    /// The stream id of each character (by character slot, with its uid),
    /// kept while it is in view or about to be, so a frame that didn't fit
    /// its Character record doesn't renumber it.
    char_eids: HashMap<u32, (u64, u32)>,
}

/// What the build reads from the world for the scalar records.
fn lighting_records(w: &World, world: &WorldRef) -> Option<(Lighting, Sky, Atmosphere)> {
    let id = w.services.get("Lighting").filter(|id| w.nodes.is_live(id))?.clone();
    let mut l = Lighting::default();
    let (clock, sun) = super::services::preview_sun(world, &id);
    l.clock_time = clock as f32;
    l.sun_direction = sun;
    l.brightness = read_f32(w, &id, "Brightness").unwrap_or(l.brightness);
    l.ambient = read_color(w, &id, "Ambient").unwrap_or(l.ambient);
    l.outdoor_ambient = read_color(w, &id, "OutdoorAmbient").unwrap_or(l.outdoor_ambient);
    l.color_shift_top = read_color(w, &id, "ColorShift_Top").unwrap_or(l.color_shift_top);
    l.fog_start = read_f32(w, &id, "FogStart").unwrap_or(l.fog_start);
    l.fog_end = read_f32(w, &id, "FogEnd").unwrap_or(l.fog_end);
    l.fog_color = read_color(w, &id, "FogColor").unwrap_or(l.fog_color);
    l.exposure_compensation = read_f32(w, &id, "ExposureCompensation").unwrap_or(0.0);
    l.environment_diffuse_scale = read_f32(w, &id, "EnvironmentDiffuseScale").unwrap_or(1.0);
    l.environment_specular_scale = read_f32(w, &id, "EnvironmentSpecularScale").unwrap_or(1.0);
    l.global_shadows = read_bool(w, &id, "GlobalShadows").unwrap_or(true);
    l.technology = read_enum(w, &id, "Technology").unwrap_or(3).clamp(0, 255) as u8;
    let mut sky = Sky::default();
    if let Some(s) = w.first_child_of_class(&id, "Sky") {
        sky.present = true;
        for (slot, key) in ["SkyboxBk", "SkyboxDn", "SkyboxFt", "SkyboxLf", "SkyboxRt", "SkyboxUp"].into_iter().enumerate() {
            sky.faces[slot] = read_asset(w, &s, &[key]);
        }
        sky.sun_texture = read_asset(w, &s, &["SunTextureId"]);
        sky.moon_texture = read_asset(w, &s, &["MoonTextureId"]);
        sky.sun_angular_size = read_f32(w, &s, "SunAngularSize").unwrap_or(21.0);
        sky.moon_angular_size = read_f32(w, &s, "MoonAngularSize").unwrap_or(11.0);
        sky.star_count = read_f32(w, &s, "StarCount").unwrap_or(3000.0).clamp(0.0, 65535.0) as u16;
        sky.celestial_bodies_shown = read_bool(w, &s, "CelestialBodiesShown").unwrap_or(true);
    }
    let mut atmosphere = Atmosphere::default();
    if let Some(a) = w.first_child_of_class(&id, "Atmosphere") {
        atmosphere.present = true;
        atmosphere.density = read_f32(w, &a, "Density").unwrap_or(0.395);
        atmosphere.offset = read_f32(w, &a, "Offset").unwrap_or(0.0);
        atmosphere.color = read_color(w, &a, "Color").unwrap_or([0.78, 0.67, 0.42]);
        atmosphere.decay = read_color(w, &a, "Decay").unwrap_or([0.36, 0.24, 0.0]);
        atmosphere.glare = read_f32(w, &a, "Glare").unwrap_or(0.0);
        atmosphere.haze = read_f32(w, &a, "Haze").unwrap_or(0.0);
    }
    Some((l, sky, atmosphere))
}

fn lighting_hash(l: &Lighting) -> u64 {
    hash_of((
        l.clock_time.to_bits() >> 8,
        l.sun_direction.map(|v| (v * 1000.0) as i32),
        l.brightness.to_bits(),
        l.ambient.map(f32::to_bits),
        l.outdoor_ambient.map(f32::to_bits),
        l.color_shift_top.map(f32::to_bits),
        l.fog_start.to_bits(),
        l.fog_end.to_bits(),
        l.fog_color.map(f32::to_bits),
        l.exposure_compensation.to_bits(),
        (l.environment_diffuse_scale.to_bits(), l.environment_specular_scale.to_bits(), l.global_shadows, l.technology),
    ))
}

fn sky_hash(s: &Sky) -> u64 {
    hash_of((s.present, s.faces, s.sun_texture, s.moon_texture, s.sun_angular_size.to_bits(), s.moon_angular_size.to_bits(), s.star_count, s.celestial_bodies_shown))
}

fn atmosphere_hash(a: &Atmosphere) -> u64 {
    hash_of((a.present, a.density.to_bits(), a.offset.to_bits(), a.color.map(f32::to_bits), a.decay.map(f32::to_bits), a.glare.to_bits(), a.haze.to_bits()))
}

fn camera_record(w: &World) -> Option<(Pose, f32)> {
    let camera = current_camera_of(w)?;
    let frame = prop(w, &camera, "CFrame")?;
    let cf = frame.get("$cframe")?;
    let position = vec3_of(cf.get("position")?)?;
    let r = cf.get("rotation")?.as_array().filter(|r| r.len() == 9)?;
    let mut m = [0.0f32; 9];
    for (o, v) in m.iter_mut().zip(r) {
        *o = number(v)? as f32;
    }
    let fov = read_f32(w, &camera, "FieldOfView").unwrap_or(70.0).clamp(1.0, 120.0);
    Some((Pose::from_cframe(position, m), fov))
}

/// A record pushed into a frame, or why it wasn't.
macro_rules! put {
    ($writer:expr, $record:expr, $full:ident) => {{
        if $writer.push(&$record) {
            true
        } else {
            $full = true;
            false
        }
    }};
}

impl View {
    pub(crate) fn new(settings: Settings) -> Self {
        View {
            settings,
            committed: Shown::default(),
            pending: None,
            next_eid: 1,
            next_cursor: 1,
            meshes: HashSet::default(),
            want: Vec::new(),
            char_eids: HashMap::default(),
        }
    }

    /// Parts the viewer holds (as of its last acknowledged frame).
    pub(crate) fn shown(&self) -> usize {
        self.committed.parts.len()
    }

    /// Forget what the viewer holds: the next frame starts over with RESET.
    pub(crate) fn restart(&mut self) {
        self.committed = Shown::default();
        self.pending = None;
        self.meshes.clear();
        self.char_eids.clear();
    }

    fn commit(&mut self, pending: Pending) {
        let c = &mut self.committed;
        for op in pending.ops {
            match op {
                Op::Part(slot, Some(part)) => {
                    c.parts.insert(slot, part);
                    c.set_bit(slot, true);
                }
                Op::Part(slot, None) => {
                    c.parts.remove(&slot);
                    c.set_bit(slot, false);
                }
                Op::Char(slot, Some(ch)) => {
                    c.chars.insert(slot, ch);
                }
                Op::Char(slot, None) => {
                    c.chars.remove(&slot);
                }
            }
        }
        if pending.lighting.is_some() {
            c.lighting = pending.lighting;
        }
        if pending.sky.is_some() {
            c.sky = pending.sky;
        }
        if pending.atmosphere.is_some() {
            c.atmosphere = pending.atmosphere;
        }
        if let Some((hash, at)) = pending.camera {
            c.camera = Some(hash);
            c.camera_at = Some(at);
        }
        if pending.focus.is_some() {
            c.focus = pending.focus;
        }
        c.cursor = pending.cursor;
        c.seq = pending.seq;
        c.recheck = pending.recheck;
    }

    /// One pull: settle `ack` (commit, resend or start over), then build the
    /// next frame within `max_bytes` and `budget`.
    pub(crate) fn pull(&mut self, tracker: &mut Tracker, world: &WorldRef, ack: u64, max_bytes: usize, generation: u32, budget: Duration) -> Built {
        match self.pending.take() {
            Some(pending) if ack == pending.cursor && ack != 0 => self.commit(pending),
            _ if ack == self.committed.cursor => {}
            _ => self.restart(),
        }
        self.build(tracker, world, max_bytes, generation, budget)
    }

    fn build(&mut self, tracker: &mut Tracker, world: &WorldRef, max_bytes: usize, generation: u32, budget: Duration) -> Built {
        let deadline = Instant::now() + budget;
        let reset = self.committed.cursor == 0;
        let cursor = self.next_cursor;
        self.next_cursor += 1;
        let mut writer = Writer::new(if reset { format::FLAG_RESET } else { 0 }, generation, cursor, max_bytes.max(format::HEADER_BYTES + 64));
        let mut pending = Pending { cursor, seq: 0, recheck: Vec::new(), ops: Vec::new(), lighting: None, sky: None, atmosphere: None, camera: None, focus: None };
        let mut stats = FrameStats { total_parts: tracker.part_count(), discovering: !tracker.complete(), ..FrameStats::default() };
        let mut full = false;
        let mut more = !tracker.complete() || tracker.unread() > 0;
        let w = world.borrow();
        let settings = self.settings.clone();
        let include = settings.include;
        let now = Instant::now();

        // Lighting, sky, atmosphere, the client's camera and the focus.
        if include.lighting {
            if let Some((lighting, sky, atmosphere)) = lighting_records(&w, world) {
                let (lh, sh, ah) = (lighting_hash(&lighting), sky_hash(&sky), atmosphere_hash(&atmosphere));
                if self.committed.lighting != Some(lh) && put!(writer, Record::Lighting(lighting), full) {
                    pending.lighting = Some(lh);
                }
                if self.committed.sky != Some(sh) && put!(writer, Record::Sky(sky), full) {
                    pending.sky = Some(sh);
                }
                if self.committed.atmosphere != Some(ah) && put!(writer, Record::Atmosphere(atmosphere), full) {
                    pending.atmosphere = Some(ah);
                }
            }
        }
        if include.camera {
            if let Some((pose, fov)) = camera_record(&w) {
                let (p, r) = packed_pose(pose.position, pose.rotation);
                let hash = hash_of((p.map(|v| (v * 100.0) as i64), r, fov.to_bits()));
                let due = settings.focus == Focus::Camera
                    || self.committed.camera_at.is_none_or(|at| now.duration_since(at) >= Duration::from_millis(500));
                if self.committed.camera != Some(hash) && due && put!(writer, Record::Camera { pose, fov }, full) {
                    pending.camera = Some((hash, now));
                }
            }
        }
        let focus = tracker.focus_point(&w, &settings.focus).unwrap_or_else(|| self.committed.focus.map_or([0.0; 3], |f| f.0));
        let radius = settings.radius;
        let focus_moved = self.committed.focus.is_none_or(|(p, r)| {
            r != radius || (0..3).any(|k| (p[k] - focus[k]).abs() > 0.5)
        });
        if focus_moved && put!(writer, Record::Focus { position: focus, radius }, full) {
            pending.focus = Some((focus, radius));
        }

        // What should be in view: the nearest parts within the radius and the
        // characters within four times it.
        let slot_count = tracker.slots.len();
        self.want.clear();
        self.want.resize(slot_count.div_ceil(64), 0);
        let mut candidates: Vec<(f32, u32)> = Vec::new();
        let mut members: HashMap<u32, Vec<u32>> = HashMap::default();
        for (i, s) in tracker.slots.iter().enumerate() {
            if s.uid == 0 || !s.known {
                continue;
            }
            let slot = i as u32;
            if s.character != 0 {
                if include.characters {
                    let list = members.entry(s.character - 1).or_default();
                    if list.len() < MAX_CHARACTER_PARTS {
                        list.push(slot);
                    }
                }
                continue;
            }
            if !include.parts || s.hidden {
                continue;
            }
            let d = distance(s, focus);
            let shown = self.committed.has(slot) && self.committed.parts.get(&slot).is_some_and(|p| p.uid == s.uid);
            if d <= if shown { radius * STAY } else { radius } {
                // What is shown is a little stickier at the budget's edge.
                candidates.push((if shown { d * 0.95 } else { d }, slot));
            } else {
                stats.culled += 1;
            }
        }
        if candidates.len() > settings.max_parts {
            stats.over_budget = candidates.len() - settings.max_parts;
            candidates.select_nth_unstable_by(settings.max_parts, |a, b| a.0.total_cmp(&b.0));
            candidates.truncate(settings.max_parts);
        }
        // Characters: each whole, nearest first.
        let mut char_candidates: Vec<(f32, u32)> = Vec::new();
        for (&c, list) in &members {
            let Some(Some(ch)) = tracker.chars.get(c as usize) else { continue };
            let root = ch.root.as_deref().and_then(|r| tracker.index.get(r)).copied().filter(|r| list.contains(r));
            let anchor = root.unwrap_or(list[0]);
            let p = tracker.slots[anchor as usize].position;
            let d = ((p[0] - focus[0]).powi(2) + (p[1] - focus[1]).powi(2) + (p[2] - focus[2]).powi(2)).sqrt();
            let shown = self.committed.chars.get(&c).is_some_and(|s| s.uid == ch.uid);
            let range = radius * CHARACTER_RANGE * if shown { STAY } else { 1.0 };
            if d <= range || ch.local {
                char_candidates.push((if ch.local { -1.0 } else { d }, c));
            }
        }
        char_candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
        char_candidates.truncate(MAX_CHARACTERS);
        stats.characters = char_candidates.len();
        let mut wanted_parts: Vec<(f32, u32)> = Vec::with_capacity(candidates.len() + 64);
        for (rank, &(_, c)) in char_candidates.iter().enumerate() {
            for &slot in &members[&c] {
                // Characters before parts, the nearest characters first.
                wanted_parts.push((-1.0e9 + rank as f32, slot));
            }
        }
        wanted_parts.extend(candidates.iter().copied());
        for &(_, slot) in &wanted_parts {
            self.want[slot as usize / 64] |= 1 << (slot % 64);
        }
        let wants = |want: &Vec<u64>, slot: u32| want.get(slot as usize / 64).is_some_and(|w| w & (1 << (slot % 64)) != 0);
        let wanted_chars: HashSet<u32> = char_candidates.iter().map(|c| c.1).collect();

        // Parts that left the view, then characters.
        let mut gone: Vec<(u32, u32)> = Vec::new();
        for (&slot, part) in &self.committed.parts {
            let s = tracker.slots.get(slot as usize);
            if s.is_none_or(|s| s.uid != part.uid) || !wants(&self.want, slot) {
                gone.push((slot, part.eid));
            }
        }
        gone.sort_unstable();
        for (slot, eid) in gone {
            if !put!(writer, Record::PartDel { id: eid }, full) {
                // What left the view comes out before what changed in it.
                more = true;
                break;
            }
            pending.ops.push(Op::Part(slot, None));
        }
        let mut chars_gone: Vec<(u32, u32)> = Vec::new();
        for (&c, shown) in &self.committed.chars {
            let alive = tracker.chars.get(c as usize).and_then(|c| c.as_ref()).is_some_and(|ch| ch.uid == shown.uid);
            if !alive || !wanted_chars.contains(&c) {
                chars_gone.push((c, shown.eid));
            }
        }
        chars_gone.sort_unstable();
        for (c, eid) in chars_gone {
            if full || !put!(writer, Record::CharacterDel { id: eid }, full) {
                break;
            }
            pending.ops.push(Op::Char(c, None));
        }

        // Parts still in view that changed: pose, look, mesh (a part whose
        // mesh went away, or that was renamed, is sent anew).
        let base = self.committed.seq;
        let recheck: HashSet<u32> = self.committed.recheck.iter().copied().collect();
        let mut changed_slots: Vec<u32> = self
            .committed
            .parts
            .iter()
            .filter(|(slot, part)| {
                let s = &tracker.slots[**slot as usize];
                s.uid == part.uid && wants(&self.want, **slot) && (s.changed > base || s.dirty != 0 || recheck.contains(*slot))
            })
            .map(|(slot, _)| *slot)
            .collect();
        changed_slots.sort_unstable();
        let mut groups: HashMap<u32, u32> = HashMap::default();
        let committed_chars = &self.committed.chars;
        self.char_eids.retain(|c, (uid, _)| {
            wanted_chars.contains(c) || committed_chars.get(c).is_some_and(|s| s.uid == *uid)
        });
        for &(_, c) in &char_candidates {
            let Some(uid) = tracker.chars[c as usize].as_ref().map(|ch| ch.uid) else { continue };
            let eid = match (self.committed.chars.get(&c), self.char_eids.get(&c)) {
                (Some(shown), _) if shown.uid == uid => shown.eid,
                (_, Some(&(known, eid))) if known == uid => eid,
                _ => {
                    let eid = self.next_eid;
                    self.next_eid += 1;
                    eid
                }
            };
            self.char_eids.insert(c, (uid, eid));
            groups.insert(c, eid);
        }
        // Changes that don't fit this frame (no room or time) are checked again
        // in the next one, at the view's own pace: they don't ask for a pull
        // at once (`more`), which a busy scene would otherwise ask for on
        // every pull, each costing the game its time budget again.
        for (n, &slot) in changed_slots.iter().enumerate() {
            if full || (n >= MIN_CHANGED && n % 64 == 0 && Instant::now() >= deadline) {
                pending.recheck.extend_from_slice(&changed_slots[n..]);
                break;
            }
            let shown = self.committed.parts[&slot];
            tracker.settle(&w, slot);
            let (position, rotation, character) = {
                let s = &tracker.slots[slot as usize];
                (s.position, s.rotation, s.character)
            };
            let group = if character == 0 { 0 } else { groups.get(&(character - 1)).copied().unwrap_or(0) };
            let info = tracker.slot_look(&w, slot).clone();
            let mesh = tracker.slot_mesh(&w, slot);
            let mesh_h = mesh_hash(&mesh);
            let (p, r) = packed_pose(position, rotation);
            let mut next = shown;
            let pose = Pose { position, rotation };
            let renew = group != shown.group || info.name_hash != shown.name || (shown.mesh != 0 && mesh.is_none());
            if renew {
                let record = Record::PartNew { id: shown.eid, look: info.look, pose, group, name: info.name.to_string(), instance: tracker.slots[slot as usize].id.to_string() };
                if !put!(writer, record, full) {
                    pending.recheck.extend_from_slice(&changed_slots[n..]);
                    break;
                }
                next = ShownPart { uid: shown.uid, eid: shown.eid, position: p, rotation: r, look: info.hash, name: info.name_hash, mesh: 0, group };
                if let Some(mesh) = mesh {
                    if put!(writer, Record::PartMesh { id: shown.eid, mesh }, full) {
                        next.mesh = mesh_h;
                        if mesh.mesh != 0 {
                            self.meshes.insert(mesh.mesh);
                        }
                    } else {
                        pending.recheck.push(slot);
                    }
                }
                pending.ops.push(Op::Part(slot, Some(next)));
                continue;
            }
            let moved = r != shown.rotation || (0..3).any(|k| (p[k] - shown.position[k]).abs() > POSE_EPSILON);
            if moved && put!(writer, Record::PartPose { id: shown.eid, pose }, full) {
                next.position = p;
                next.rotation = r;
            }
            if info.hash != shown.look && !full && put!(writer, Record::PartLook { id: shown.eid, look: info.look }, full) {
                next.look = info.hash;
            }
            if mesh_h != shown.mesh && !full {
                if let Some(mesh) = mesh {
                    if put!(writer, Record::PartMesh { id: shown.eid, mesh }, full) {
                        next.mesh = mesh_h;
                        if mesh.mesh != 0 {
                            self.meshes.insert(mesh.mesh);
                        }
                    }
                }
            }
            if next.position != shown.position || next.rotation != shown.rotation || next.look != shown.look || next.mesh != shown.mesh {
                pending.ops.push(Op::Part(slot, Some(next)));
            }
            if full {
                // Part of this part's change didn't fit.
                pending.recheck.push(slot);
            }
        }

        // New parts: characters' first, then the nearest.
        let mut fresh: Vec<(f32, u32)> = wanted_parts
            .iter()
            .copied()
            .filter(|&(_, slot)| !(self.committed.has(slot) && self.committed.parts.get(&slot).is_some_and(|p| p.uid == tracker.slots[slot as usize].uid)))
            .collect();
        fresh.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut sent_parts: HashMap<u32, u32> = HashMap::default();
        for (n, (_, slot)) in fresh.iter().copied().enumerate() {
            if full || (n >= MIN_FRESH && n % 32 == 0 && Instant::now() >= deadline) {
                more = true;
                break;
            }
            tracker.settle(&w, slot);
            let (position, rotation, character, uid) = {
                let s = &tracker.slots[slot as usize];
                (s.position, s.rotation, s.character, s.uid)
            };
            let group = if character == 0 { 0 } else { groups.get(&(character - 1)).copied().unwrap_or(0) };
            let info = tracker.slot_look(&w, slot).clone();
            let mesh = tracker.slot_mesh(&w, slot);
            let eid = self.next_eid;
            let pose = Pose { position, rotation };
            let record = Record::PartNew { id: eid, look: info.look, pose, group, name: info.name.to_string(), instance: tracker.slots[slot as usize].id.to_string() };
            if !put!(writer, record, full) {
                more = true;
                break;
            }
            self.next_eid += 1;
            let (p, r) = packed_pose(position, rotation);
            let mut shown = ShownPart { uid, eid, position: p, rotation: r, look: info.hash, name: info.name_hash, mesh: 0, group };
            if let Some(mesh) = mesh {
                if put!(writer, Record::PartMesh { id: eid, mesh }, full) {
                    shown.mesh = mesh_hash(&Some(mesh));
                    if mesh.mesh != 0 {
                        self.meshes.insert(mesh.mesh);
                    }
                } else {
                    more = true;
                    pending.recheck.push(slot);
                }
            }
            sent_parts.insert(slot, eid);
            pending.ops.push(Op::Part(slot, Some(shown)));
        }

        // Character records, after their parts (root and head name part ids).
        let mut rows: Vec<(u32, u64, bool, u32, u32)> = Vec::new();
        for &(_, c) in &char_candidates {
            let Some(Some(ch)) = tracker.chars.get(c as usize) else { continue };
            let eid_of = |part: Option<&str>| -> u32 {
                let Some(slot) = part.and_then(|p| tracker.index.get(p)).copied() else { return 0 };
                sent_parts.get(&slot).copied().unwrap_or_else(|| {
                    self.committed
                        .parts
                        .get(&slot)
                        .filter(|p| p.uid == tracker.slots[slot as usize].uid && wants(&self.want, slot))
                        .map_or(0, |p| p.eid)
                })
            };
            rows.push((c, ch.uid, ch.local, eid_of(ch.root.as_deref()), eid_of(ch.head.as_deref())));
        }
        let mut char_records: Vec<(u32, Record, ShownChar)> = Vec::new();
        for (c, uid, local, root, head) in rows {
            let eid = groups[&c];
            let Some(info) = tracker.char_info(&w, c, now).cloned() else { continue };
            let hash = hash_of((local, root, head, info.health.to_bits(), info.max_health.to_bits(), info.team_color, &info.name, &info.display_name));
            if self.committed.chars.get(&c).is_some_and(|s| s.uid == uid && s.hash == hash) {
                continue;
            }
            let record = Record::Character {
                id: eid,
                local,
                root,
                head,
                health: info.health,
                max_health: info.max_health,
                team_color: info.team_color,
                name: info.name,
                display_name: info.display_name,
            };
            char_records.push((c, record, ShownChar { uid, eid, hash }));
        }
        for (c, record, shown) in char_records {
            if full || !put!(writer, record, full) {
                more = true;
                break;
            }
            pending.ops.push(Op::Char(c, Some(shown)));
        }

        if more {
            writer.set_flags(writer_flags(reset, true));
        }
        stats.records = writer.count();
        // In view as of this frame (what the viewer holds once it applies it).
        let mut in_view = self.committed.parts.len() as isize;
        for op in &pending.ops {
            if let Op::Part(slot, part) = op {
                let had = self.committed.has(*slot) && self.committed.parts.contains_key(slot);
                match (had, part.is_some()) {
                    (false, true) => in_view += 1,
                    (true, false) => in_view -= 1,
                    _ => {}
                }
            }
        }
        stats.in_view = in_view.max(0) as usize;
        drop(w);
        let bytes = writer.finish();
        pending.seq = tracker.seq;
        pending.recheck.sort_unstable();
        pending.recheck.dedup();
        self.pending = Some(pending);
        Built { bytes, cursor, more, reset, stats }
    }
}

fn writer_flags(reset: bool, more: bool) -> u8 {
    (if reset { format::FLAG_RESET } else { 0 }) | (if more { format::FLAG_MORE } else { 0 })
}

/// `{"op":"live_scene_<verb>"}` through `Runtime::call` (rust_host::live):
/// the stream keeps per-subscription state, which lives in `live_ops::scene`
/// and reads the world directly (`Runtime::with_host_world`), so the native
/// op only answers `snapshot`, a one-off look at the parts around a point
/// for diagnostics.
pub fn request(lua: &Lua, world: &WorldRef, verb: &str, command: &Json) -> Result<Json, String> {
    let _ = lua;
    match verb {
        "snapshot" => {
            let mut tracker = Tracker::new();
            tracker.refresh(world, Duration::from_millis(50));
            let radius = command["radius"].as_f64().unwrap_or(384.0).clamp(64.0, 2048.0) as f32;
            let mut view = View::new(Settings { radius, max_parts: 2000, focus: Focus::Character, include: Include::default() });
            let built = view.pull(&mut tracker, world, 0, 1 << 20, 0, Duration::from_millis(50));
            Ok(json!({"ok": true, "values": [], "records": built.stats.records, "in_view": built.stats.in_view, "total_parts": built.stats.total_parts, "bytes": built.bytes.len()}))
        }
        _ => Err(format!("unsupported live request: scene_{verb}")),
    }
}
