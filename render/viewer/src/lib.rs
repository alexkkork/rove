//! # rove-render
//!
//! Rove's 3D view of a client's world, drawn like Roblox Studio's viewport:
//! parts with their shape, size, CFrame, colour, material (approximated),
//! transparency and reflectance; MeshParts and SpecialMeshes with their real
//! meshes; characters with name tags; Lighting (time of day, sun, ambient,
//! fog, Atmosphere) and a procedural sky; soft sun shadows.
//!
//! It reads the session worker's live scene stream (`RSC1` frames and `RSM1`
//! meshes, crate `rove-scene-format`) and draws with wgpu:
//!
//! - in the browser (feature `web`, target `wasm32-unknown-unknown`):
//!   WebGPU when it works, else WebGL2 (`web.rs`, the API in
//!   `~/relcheck/features/wave-c-contract.md` section 2);
//! - natively (feature `native`): offscreen to RGBA/PNG on Vulkan, Metal,
//!   DX12 or GL (`native.rs`), for tests and later the desktop app.
//!
//! The pieces: [`SceneView`] keeps the scene, smooth motion, the camera and
//! selection, and builds the frame's draw list on the CPU (no GPU needed:
//! unit-testable); [`Viewer`] adds the GPU device and the renderer.

pub mod camera;
pub mod draw;
pub mod gpu;
pub mod interp;
pub mod lighting;
pub mod materials;
pub mod meshes;
pub mod picking;
pub mod recording;
pub mod shadows;
pub mod sky;
pub mod synth;

#[cfg(feature = "native")]
pub mod native;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod web;

pub use camera::{CameraMode, Pointer, PointerKind};
pub use gpu::Gpu;
pub use rove_scene_format as format;

use draw::{flags, Batch, DrawList, DrawStats, Instance, LineVertex, Uniforms};
use format::{part_flags, Record, Shape};
use glam::{Mat4, Quat, Vec3, Vec4};
use meshes::{MeshInfo, MeshKey};
use std::collections::{BTreeMap, HashMap, HashSet};

/// How much work each frame does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Quality {
    /// No shadows, no MSAA, no clouds, at most 1 pixel per CSS pixel.
    Low,
    /// 1024 shadow map (4 taps), 4x MSAA, up to 1.5 pixels per CSS pixel.
    Medium,
    /// 2048 shadow map (9 taps), 4x MSAA, clouds, Neon glow, up to 2 pixels per CSS pixel.
    High,
}

impl Quality {
    pub fn parse(s: &str) -> Option<Quality> {
        Some(match s {
            "low" => Quality::Low,
            "medium" => Quality::Medium,
            "high" => Quality::High,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Quality::Low => "low",
            Quality::Medium => "medium",
            Quality::High => "high",
        }
    }
    pub fn shadow_size(self) -> u32 {
        match self {
            Quality::Low => 0,
            Quality::Medium => 1024,
            Quality::High => 2048,
        }
    }
    /// Studs the shadow map covers each side of the camera's focus.
    pub fn shadow_reach(self) -> f32 {
        match self {
            Quality::Low => 0.0,
            Quality::Medium => 110.0,
            Quality::High => 160.0,
        }
    }
    pub fn shadow_taps(self) -> f32 {
        match self {
            Quality::Low => 0.0,
            Quality::Medium => 4.0,
            Quality::High => 9.0,
        }
    }
    pub fn msaa(self) -> bool {
        self >= Quality::Medium
    }
    pub fn clouds(self) -> bool {
        self == Quality::High
    }
    /// The most device pixels per CSS pixel the canvas uses.
    pub fn max_pixel_ratio(self) -> f64 {
        match self {
            Quality::Low => 1.0,
            Quality::Medium => 1.5,
            Quality::High => 2.0,
        }
    }
    pub fn lower(self) -> Option<Quality> {
        match self {
            Quality::High => Some(Quality::Medium),
            Quality::Medium => Some(Quality::Low),
            Quality::Low => None,
        }
    }
}

/// What applying one frame did (`viewer.apply_frame`'s answer).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameInfo {
    pub reset: bool,
    pub more: bool,
    pub cursor: u64,
    pub generation: u32,
    pub added: u32,
    pub moved: u32,
    pub changed: u32,
    pub removed: u32,
}

/// A name tag over a character, in canvas CSS pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Label {
    pub id: u32,
    pub name: String,
    pub display_name: String,
    pub local: bool,
    pub health: f32,
    pub max_health: f32,
    pub x: f32,
    pub y: f32,
    /// In front of the camera, on screen and near enough to read.
    pub visible: bool,
    pub distance: f32,
}

/// The view's numbers (`viewer.stats()`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats {
    pub fps: f64,
    /// CPU time of the last frames (build + submit), ms.
    pub frame_ms: f64,
    pub parts: u32,
    pub drawn: u32,
    pub meshes: u32,
    pub meshes_missing: u32,
    pub moving: u32,
    pub draw_calls: u32,
    pub triangles: u64,
    pub backend: String,
    pub adapter: String,
    pub quality: String,
    pub msaa: u32,
    pub shadow_map: u32,
    pub width: u32,
    pub height: u32,
}

const SELECTION_RGBA: [u8; 4] = [25, 153, 255, 255];

/// The CPU side of the view: the scene as the stream built it, smooth
/// motion, the camera, selection, and the draw list of the next frame.
pub struct SceneView {
    pub scene: format::Scene,
    pub interp: interp::Interp,
    pub camera: camera::Camera,
    mesh_info: HashMap<u64, MeshInfo>,
    failed: HashSet<u64>,
    selected: Option<String>,
    selected_part: Option<u32>,
    last_now: Option<f64>,
    started: Option<f64>,
    draw_time: f64,
    prev_more: bool,
    /// The frame being drawn.
    pub list: DrawList,
    picks: Vec<picking::Target>,
    buckets: BTreeMap<(bool, MeshKey), Vec<Instance>>,
    blend: Vec<(f32, u32, MeshKey, bool, Instance)>,
    /// Canvas size in CSS pixels (picking and labels).
    pub viewport: (f32, f32),
}

impl Default for SceneView {
    fn default() -> Self {
        SceneView {
            scene: format::Scene::new(),
            interp: interp::Interp::new(),
            camera: camera::Camera::new(),
            mesh_info: HashMap::new(),
            failed: HashSet::new(),
            selected: None,
            selected_part: None,
            last_now: None,
            started: None,
            draw_time: 0.0,
            prev_more: false,
            list: DrawList::default(),
            picks: Vec::new(),
            buckets: BTreeMap::new(),
            blend: Vec::new(),
            viewport: (1280.0, 720.0),
        }
    }
}

fn quat(r: [f32; 4]) -> Quat {
    Quat::from_array(r).normalize()
}

impl SceneView {
    pub fn new() -> SceneView {
        SceneView::default()
    }

    /// Applies one RSC1 frame that arrived at `t` (ms, the clock `update` is given).
    pub fn apply_frame_at(&mut self, bytes: &[u8], t: f64) -> Result<FrameInfo, format::Error> {
        let frame = format::decode(bytes)?;
        Ok(self.apply(&frame, t))
    }

    pub fn apply(&mut self, frame: &format::Frame, t: f64) -> FrameInfo {
        let reset = frame.reset() || frame.generation != self.scene.generation;
        if reset {
            self.interp.clear();
            self.camera.snap();
            self.selected_part = None;
        }
        for record in &frame.records {
            match record {
                Record::PartNew { id, .. } | Record::PartDel { id } => self.interp.forget(*id),
                Record::PartPose { id, pose } if !reset => {
                    if let Some(old) = self.scene.parts.get(id).map(|p| p.pose) {
                        self.interp.moved(*id, t, Some(old), *pose);
                    }
                }
                Record::Camera { pose, .. } => {
                    let old = if reset { None } else { self.scene.camera.map(|c| c.0) };
                    self.interp.camera_moved(t, old, *pose);
                }
                _ => {}
            }
        }
        // Learn the pull interval from ordinary pulls (not a snapshot's parts).
        if !frame.more() && !self.prev_more {
            self.interp.frame_arrived(t);
        }
        self.prev_more = frame.more();
        let applied = self.scene.apply(frame);
        FrameInfo {
            reset: applied.reset,
            more: frame.more(),
            cursor: frame.cursor,
            generation: frame.generation,
            added: applied.added,
            moved: applied.moved,
            changed: applied.changed,
            removed: applied.removed,
        }
    }

    /// A mesh asset arrived (decoded RSM1).
    pub fn add_mesh_info(&mut self, id: u64, info: MeshInfo) {
        self.mesh_info.insert(id, info);
        self.failed.remove(&id);
    }

    /// The worker couldn't give this mesh: keep drawing its box.
    pub fn mesh_failed(&mut self, id: u64) {
        self.failed.insert(id);
    }

    pub fn forget_mesh(&mut self, id: u64) {
        self.mesh_info.remove(&id);
    }

    /// Mesh asset ids the scene's parts draw with (MeshParts, FileMeshes).
    pub fn needed_meshes(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .scene
            .parts
            .values()
            .filter_map(|p| p.mesh)
            .filter(|m| m.mesh != 0 && (m.kind == format::MeshKind::MeshPart || (m.kind == format::MeshKind::SpecialMesh && m.mesh_type == 5)))
            .map(|m| m.mesh)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Mesh ids the scene needs and the view neither has nor gave up on.
    pub fn missing_meshes(&self) -> Vec<u64> {
        self.needed_meshes().into_iter().filter(|id| !self.mesh_info.contains_key(id) && !self.failed.contains(id)).collect()
    }

    pub fn loaded_meshes(&self) -> usize {
        self.mesh_info.len()
    }

    /// Selects the part whose explorer id is `instance` (or nothing).
    pub fn select(&mut self, instance: Option<&str>) {
        self.selected = instance.map(str::to_string);
        self.selected_part = None;
        self.resolve_selection();
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    fn resolve_selection(&mut self) {
        let Some(want) = &self.selected else { return };
        if self.selected_part.is_some_and(|id| self.scene.parts.get(&id).is_some_and(|p| &p.instance == want)) {
            return;
        }
        self.selected_part = self.scene.parts.values().find(|p| &p.instance == want).map(|p| p.id);
    }

    /// A part's pose at the draw time (smoothed while it moves).
    pub fn pose_of(&self, id: u32) -> Option<format::Pose> {
        self.interp.pose(id, self.draw_time).or_else(|| self.scene.parts.get(&id).map(|p| p.pose))
    }

    fn subject(&self) -> camera::Subject {
        let mut s = camera::Subject::default();
        if let Some(ch) = self.scene.local_character() {
            let anchor = [ch.root, ch.head].into_iter().find(|id| *id != 0 && self.scene.parts.contains_key(id));
            if let Some(id) = anchor {
                if let Some(pose) = self.pose_of(id) {
                    let lift = if id == ch.root { 1.5 } else { 0.0 };
                    s.target = Some(Vec3::from(pose.position) + Vec3::Y * lift);
                    s.facing = Some(camera::yaw_of(quat(pose.rotation)));
                    s.moving = self.interp.pose(id, self.draw_time).is_some();
                }
            }
        }
        if s.target.is_none() {
            if let Some((p, _)) = self.scene.focus {
                s.target = Some(Vec3::from(p));
            }
        }
        if s.target.is_none() && !self.scene.parts.is_empty() {
            // Nothing to follow: the middle of what is there.
            let sum: Vec3 = self.scene.parts.values().take(512).map(|p| Vec3::from(p.pose.position)).sum();
            s.target = Some(sum / self.scene.parts.len().min(512) as f32);
        }
        let game = self.interp.camera(self.draw_time).or(self.scene.camera.map(|c| c.0));
        if let (Some(pose), Some((_, fov))) = (game, self.scene.camera) {
            s.game = Some((Vec3::from(pose.position), quat(pose.rotation), fov));
        }
        s
    }

    /// Advances the clock to `now` (ms) and moves the camera.
    pub fn update(&mut self, now: f64) {
        let dt = self.last_now.map(|l| ((now - l) / 1000.0) as f32).unwrap_or(0.0);
        self.last_now = Some(now);
        self.started.get_or_insert(now);
        self.draw_time = self.interp.draw_time(now);
        self.interp.prune(self.draw_time);
        self.resolve_selection();
        let subject = self.subject();
        self.camera.update(dt, now, &subject);
        self.pop_camera();
    }

    /// Follow comes in front of a wall between the camera and the character, as
    /// Roblox's camera does, instead of looking through it. (Orbit is Studio's
    /// camera: it goes where it is put.)
    fn pop_camera(&mut self) {
        if self.camera.mode != CameraMode::Follow {
            return;
        }
        let (target, eye) = (self.camera.target, self.camera.eye);
        let along = eye - target;
        let dist = along.length();
        if dist < 1.0 {
            return;
        }
        let ray = picking::Ray { origin: target, dir: along / dist };
        if let Some(hit) = picking::clearance(&ray, &self.picks) {
            if hit < dist {
                self.camera.eye = target + ray.dir * (hit - 0.4).max(0.5);
            }
        }
    }

    /// The clock the view last drew at (ms).
    pub fn now(&self) -> f64 {
        self.last_now.unwrap_or(0.0)
    }

    /// Builds the draw list and the frame's uniforms.
    pub fn build(&mut self, quality: Quality, encode_srgb: bool) -> Uniforms {
        let env = lighting::environment(&self.scene.lighting, &self.scene.atmosphere, &self.scene.sky);
        let eye = self.camera.eye;
        let t = self.draw_time;
        let SceneView { scene, interp, mesh_info, list, picks, buckets, blend, selected_part, .. } = self;
        list.clear();
        picks.clear();
        blend.clear();
        for b in buckets.values_mut() {
            b.clear();
        }
        let mut ids: Vec<u32> = scene.parts.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let p = &scene.parts[&id];
            let opacity = 1.0 - p.look.transparency as f32 / 255.0;
            let mat = materials::material(p.look.material);
            if opacity < 0.015 && mat.class != materials::class::FORCEFIELD {
                continue;
            }
            let pose = interp.pose(id, t).unwrap_or(p.pose);
            let mut geo = meshes::geometry(&p.look, p.mesh.as_ref(), |mid| mesh_info.get(&mid).copied());
            if geo.waiting_for.is_some() && p.look.flags & part_flags::CHARACTER != 0 {
                // A character's mesh that isn't here (still coming, or one the worker
                // can't decode): an accessory shows nothing rather than a box over the
                // head, and a head shows the classic round head.
                match p.name.as_str() {
                    "Handle" => continue,
                    "Head" => geo = meshes::head_geometry(Vec3::from(p.look.size)),
                    _ => {}
                }
            }
            let tint = |c: u8, k: f32| (c as f32 * k).round().clamp(0.0, 255.0) as u8;
            let truss = p.look.shape == Shape::Truss && geo.key == MeshKey::Block;
            let mut fl = 0u8;
            if *selected_part == Some(id) {
                fl |= flags::SELECTED;
            }
            if p.look.flags & part_flags::CAST_SHADOW != 0 && materials::shadows(&mat, opacity) {
                fl |= flags::CAST_SHADOW;
            }
            if p.look.flags & part_flags::CHARACTER != 0 {
                fl |= flags::CHARACTER;
            }
            if truss {
                fl |= flags::TRUSS;
            }
            let inst = Instance {
                rotation: pose.rotation,
                origin: pose.position,
                scale: geo.scale.to_array(),
                offset: geo.offset.to_array(),
                color: [tint(p.look.color[0], geo.tint.x), tint(p.look.color[1], geo.tint.y), tint(p.look.color[2], geo.tint.z), (opacity * 255.0).round() as u8],
                params: [mat.class, p.look.reflectance, fl, mat.pattern],
            };
            let two_sided = geo.two_sided || truss;
            if !materials::blended(&mat, opacity) && (mat.class == materials::class::NEON || mat.pattern == materials::pattern::LAVA) {
                list.glowing = true;
            }
            if materials::blended(&mat, opacity) {
                blend.push((eye.distance_squared(Vec3::from(pose.position)), id, geo.key, two_sided, inst));
            } else {
                buckets.entry((two_sided, geo.key)).or_default().push(inst);
            }
            picks.push(picking::Target {
                id,
                centre: Vec3::from(pose.position),
                rotation: quat(pose.rotation),
                half: Vec3::from(p.look.size) * 0.5,
                ball: geo.key == MeshKey::Ball && p.look.shape == Shape::Ball,
                solid: opacity >= 0.5 && p.look.flags & part_flags::CHARACTER == 0 && mat.class != materials::class::FORCEFIELD,
            });
            if *selected_part == Some(id) {
                selection_box(&mut list.lines, Vec3::from(pose.position), quat(pose.rotation), Vec3::from(p.look.size) * 0.5 + Vec3::splat(0.06));
            }
        }
        for ((two_sided, key), insts) in buckets.iter() {
            if insts.is_empty() {
                continue;
            }
            let start = list.instances.len() as u32;
            list.instances.extend_from_slice(insts);
            list.opaque.push(Batch { key: *key, two_sided: *two_sided, start, count: insts.len() as u32 });
        }
        buckets.retain(|_, v| !v.is_empty());
        // Transparent parts: far to near.
        blend.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        for (_, _, key, two_sided, inst) in blend.iter() {
            match list.blended.last_mut() {
                Some(b) if b.key == *key && b.two_sided == *two_sided => b.count += 1,
                _ => list.blended.push(Batch { key: *key, two_sided: *two_sided, start: list.instances.len() as u32, count: 1 }),
            }
            list.instances.push(*inst);
        }

        let view_proj = self.camera.view_projection();
        let shadows_on = env.shadows && quality.shadow_size() > 0;
        let reach = quality.shadow_reach();
        let light = if shadows_on { shadows::light_matrix(self.camera.focus_point(), env.light_dir, reach, quality.shadow_size()) } else { Mat4::IDENTITY };
        let texel = shadows::texel_studs(reach.max(1.0), quality.shadow_size().max(1));
        let seconds = ((self.last_now.unwrap_or(0.0) - self.started.unwrap_or(0.0)) / 1000.0) as f32;
        let v4 = |v: Vec3, w: f32| [v.x, v.y, v.z, w];
        Uniforms {
            view_proj: view_proj.to_cols_array_2d(),
            inv_view_proj: view_proj.inverse().to_cols_array_2d(),
            light_proj: light.to_cols_array_2d(),
            camera: v4(eye, seconds % 3600.0),
            light_dir: v4(env.light_dir, 0.0),
            light_color: v4(env.light_color, if shadows_on { 1.0 } else { 0.0 }),
            ambient: v4(env.ambient, env.env_diffuse),
            outdoor: v4(env.outdoor, env.env_specular),
            fog_color: v4(env.fog_color, env.fog_mode),
            fog: [env.fog_start, env.fog_end, env.density, env.haze],
            zenith: v4(env.zenith, env.day),
            horizon: v4(env.horizon, env.sunset),
            ground: v4(env.ground, if quality.clouds() { 1.0 } else { 0.0 }),
            sun: v4(env.sun_dir, env.sun_cos),
            params: [env.exposure, if encode_srgb { 1.0 } else { 0.0 }, 1.0 / quality.shadow_size().max(1) as f32, quality.shadow_taps()],
            highlight: [0.0, 0.36, 1.0, texel * 1.5],
        }
    }

    /// The explorer id of the part under a point of the canvas (CSS pixels).
    pub fn pick(&self, x: f32, y: f32) -> Option<String> {
        let (w, h) = self.viewport;
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let ray = self.camera.ray(2.0 * x / w - 1.0, 1.0 - 2.0 * y / h);
        let (id, _) = picking::nearest(&ray, &self.picks)?;
        self.scene.parts.get(&id).map(|p| p.instance.clone())
    }

    /// Name tags for the characters, in canvas CSS pixels.
    pub fn labels(&self) -> Vec<Label> {
        let vp = self.camera.view_projection();
        let (w, h) = self.viewport;
        let mut out: Vec<Label> = Vec::new();
        for c in self.scene.characters.values() {
            let (anchor, lift) = if c.head != 0 && self.scene.parts.contains_key(&c.head) {
                (c.head, self.scene.parts[&c.head].look.size[1] * 0.5 + 1.3)
            } else if c.root != 0 && self.scene.parts.contains_key(&c.root) {
                (c.root, 3.3)
            } else {
                continue;
            };
            let Some(pose) = self.pose_of(anchor) else { continue };
            let top = Vec3::from(pose.position) + Vec3::Y * lift;
            let clip = vp * Vec4::new(top.x, top.y, top.z, 1.0);
            let distance = top.distance(self.camera.eye);
            let (mut x, mut y, mut visible) = (0.0, 0.0, false);
            if clip.w > 0.05 {
                let ndc = clip.truncate() / clip.w;
                x = (ndc.x * 0.5 + 0.5) * w;
                y = (0.5 - ndc.y * 0.5) * h;
                visible = ndc.x.abs() <= 1.05 && ndc.y.abs() <= 1.05 && distance < 250.0;
            }
            out.push(Label { id: c.id, name: c.name.clone(), display_name: c.display_name.clone(), local: c.local, health: c.health, max_health: c.max_health, x, y, visible, distance });
        }
        out.sort_by_key(|l| l.id);
        out
    }

    /// Parts in the scene, and drawn in the last built frame.
    pub fn counts(&self) -> (u32, u32) {
        (self.scene.parts.len() as u32, self.picks.len() as u32)
    }
}

fn selection_box(lines: &mut Vec<LineVertex>, centre: Vec3, rotation: Quat, half: Vec3) {
    let corner = |sx: f32, sy: f32, sz: f32| centre + rotation * (half * Vec3::new(sx, sy, sz));
    let c = [
        corner(-1.0, -1.0, -1.0),
        corner(1.0, -1.0, -1.0),
        corner(1.0, 1.0, -1.0),
        corner(-1.0, 1.0, -1.0),
        corner(-1.0, -1.0, 1.0),
        corner(1.0, -1.0, 1.0),
        corner(1.0, 1.0, 1.0),
        corner(-1.0, 1.0, 1.0),
    ];
    const EDGES: [(usize, usize); 12] = [(0, 1), (1, 2), (2, 3), (3, 0), (4, 5), (5, 6), (6, 7), (7, 4), (0, 4), (1, 5), (2, 6), (3, 7)];
    for (a, b) in EDGES {
        lines.push(LineVertex { position: c[a].to_array(), color: SELECTION_RGBA });
        lines.push(LineVertex { position: c[b].to_array(), color: SELECTION_RGBA });
    }
}

/// How the quality is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityChoice {
    /// Start high and step down while frames take too long.
    Auto,
    Fixed(Quality),
}

impl QualityChoice {
    pub fn parse(s: &str) -> Option<QualityChoice> {
        if s == "auto" {
            return Some(QualityChoice::Auto);
        }
        Quality::parse(s).map(QualityChoice::Fixed)
    }
}

/// Mesh assets kept on the GPU beyond what the scene uses (LRU by id): 96 MiB.
const MESH_BUDGET: u64 = 96 * 1024 * 1024;

/// The whole view: the scene side plus the GPU.
pub struct Viewer {
    pub view: SceneView,
    pub gpu: Gpu,
    renderer: draw::Renderer,
    quality: Quality,
    auto: bool,
    slow_since: Option<f64>,
    fps: f64,
    cpu_ms: f64,
    last: DrawStats,
    width: u32,
    height: u32,
    mesh_used: HashMap<u64, f64>,
}

impl Viewer {
    /// A viewer drawing into `format` targets.
    pub fn new(gpu: Gpu, format: wgpu::TextureFormat, choice: QualityChoice) -> Viewer {
        let quality = match choice {
            QualityChoice::Auto => Quality::High,
            QualityChoice::Fixed(q) => q,
        };
        let samples = if quality.msaa() && gpu.msaa { 4 } else { 1 };
        let mut renderer = draw::Renderer::new(&gpu.device, format, samples, quality.shadow_size());
        for key in MeshKey::PRIMITIVES {
            renderer.upload_mesh(&gpu.device, key, &key.primitive().expect("a primitive"));
        }
        Viewer {
            view: SceneView::new(),
            gpu,
            renderer,
            quality,
            auto: choice == QualityChoice::Auto,
            slow_since: None,
            fps: 0.0,
            cpu_ms: 0.0,
            last: DrawStats::default(),
            width: 1,
            height: 1,
            mesh_used: HashMap::new(),
        }
    }

    pub fn quality(&self) -> Quality {
        self.quality
    }

    pub fn set_quality(&mut self, choice: QualityChoice) {
        self.auto = choice == QualityChoice::Auto;
        let q = match choice {
            QualityChoice::Auto => self.quality,
            QualityChoice::Fixed(q) => q,
        };
        self.apply_quality(q);
    }

    fn apply_quality(&mut self, q: Quality) {
        self.quality = q;
        let samples = if q.msaa() && self.gpu.msaa { 4 } else { 1 };
        self.renderer.set_samples(&self.gpu.device, samples);
        self.renderer.set_shadow_size(&self.gpu.device, q.shadow_size());
    }

    /// The target's size in pixels and the canvas's in CSS pixels.
    pub fn resize(&mut self, width: u32, height: u32, css_width: f32, css_height: f32) {
        self.width = width.max(1);
        self.height = height.max(1);
        self.view.viewport = (css_width.max(1.0), css_height.max(1.0));
        self.view.camera.aspect = self.width as f32 / self.height as f32;
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn apply_frame_at(&mut self, bytes: &[u8], t: f64) -> Result<FrameInfo, format::Error> {
        self.view.apply_frame_at(bytes, t)
    }

    /// An RSM1 mesh blob for asset `id`.
    pub fn add_mesh(&mut self, id: u64, bytes: &[u8]) -> Result<(), format::Error> {
        let mesh = format::mesh::decode(bytes)?;
        let cpu = meshes::from_rsm1(&mesh);
        if cpu.vertices.is_empty() || cpu.indices.is_empty() {
            self.view.mesh_failed(id);
            return Ok(());
        }
        self.renderer.upload_mesh(&self.gpu.device, MeshKey::Asset(id), &cpu);
        self.view.add_mesh_info(id, MeshInfo::of(&cpu));
        self.mesh_used.insert(id, self.view.now());
        self.evict_meshes();
        Ok(())
    }

    pub fn mesh_failed(&mut self, id: u64) {
        self.view.mesh_failed(id);
    }

    pub fn missing_meshes(&self) -> Vec<u64> {
        self.view.missing_meshes()
    }

    /// Over budget: drop the meshes the scene no longer uses, oldest first.
    fn evict_meshes(&mut self) {
        if self.renderer.mesh_bytes <= MESH_BUDGET {
            return;
        }
        let needed: HashSet<u64> = self.view.needed_meshes().into_iter().collect();
        let mut idle: Vec<(f64, u64)> = self.renderer.asset_ids().into_iter().filter(|id| !needed.contains(id)).map(|id| (self.mesh_used.get(&id).copied().unwrap_or(0.0), id)).collect();
        idle.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, id) in idle {
            if self.renderer.mesh_bytes <= MESH_BUDGET {
                break;
            }
            self.renderer.remove_mesh(MeshKey::Asset(id));
            self.view.forget_mesh(id);
            self.mesh_used.remove(&id);
        }
    }

    pub fn set_camera(&mut self, mode: CameraMode) {
        self.view.camera.set_mode(mode);
    }

    pub fn pointer(&mut self, p: &Pointer) {
        let now = self.view.now();
        self.view.camera.pointer(p, now);
    }

    pub fn key(&mut self, code: &str, down: bool) {
        self.view.camera.key(code, down);
    }

    /// Moves the clock to `now` (ms), then draws into `target` (the viewer's format and size).
    pub fn frame(&mut self, now: f64, target: &wgpu::TextureView) {
        if let Some(last) = self.view.last_now {
            let dt = now - last;
            if dt > 0.0 && dt < 1000.0 {
                let fps = 1000.0 / dt;
                self.fps = if self.fps == 0.0 { fps } else { self.fps + (fps - self.fps) * 0.08 };
                self.auto_quality(now);
            }
        }
        self.view.update(now);
        let uniforms = self.view.build(self.quality, self.renderer.encode_srgb);
        let shadows = uniforms.light_color[3] > 0.5;
        for b in self.view.list.opaque.iter().chain(&self.view.list.blended) {
            if let MeshKey::Asset(id) = b.key {
                self.mesh_used.insert(id, now);
            }
        }
        let glow = self.quality == Quality::High;
        self.last = self.renderer.render(&self.gpu.device, &self.gpu.queue, target, self.width, self.height, &uniforms, &self.view.list, shadows, glow);
    }

    /// The platform measured `ms` of CPU time for the last `frame`.
    pub fn record_cpu_ms(&mut self, ms: f64) {
        self.cpu_ms = if self.cpu_ms == 0.0 { ms } else { self.cpu_ms + (ms - self.cpu_ms) * 0.1 };
    }

    fn auto_quality(&mut self, now: f64) {
        if !self.auto {
            return;
        }
        if self.fps >= 20.0 {
            self.slow_since = None;
            return;
        }
        let since = *self.slow_since.get_or_insert(now);
        if now - since >= 2000.0 {
            if let Some(lower) = self.quality.lower() {
                log::info!("rove-render: {:.0} fps for 2 s, quality {} -> {}", self.fps, self.quality.name(), lower.name());
                self.apply_quality(lower);
                self.fps = 0.0;
            }
            self.slow_since = None;
        }
    }

    pub fn pick(&self, x: f32, y: f32) -> Option<String> {
        self.view.pick(x, y)
    }

    pub fn select(&mut self, instance: Option<&str>) {
        self.view.select(instance);
    }

    pub fn focus_point(&self) -> [f32; 3] {
        self.view.camera.focus_point().to_array()
    }

    pub fn labels(&self) -> Vec<Label> {
        self.view.labels()
    }

    pub fn stats(&self) -> Stats {
        let (parts, drawn) = self.view.counts();
        Stats {
            fps: self.fps,
            frame_ms: self.cpu_ms,
            parts,
            drawn,
            meshes: self.view.loaded_meshes() as u32,
            meshes_missing: self.view.missing_meshes().len() as u32,
            moving: self.view.interp.moving() as u32,
            draw_calls: self.last.draw_calls,
            triangles: self.last.triangles,
            backend: self.gpu.backend.to_string(),
            adapter: self.gpu.adapter_name.clone(),
            quality: self.quality.name().to_string(),
            msaa: self.renderer.samples(),
            shadow_map: if self.quality.shadow_size() > 0 { self.renderer.shadow_size() } else { 0 },
            width: self.width,
            height: self.height,
        }
    }
}

impl recording::Sink for Viewer {
    fn frame(&mut self, bytes: &[u8], t: f64) {
        if let Err(e) = self.apply_frame_at(bytes, t) {
            log::warn!("rove-render: skipped a frame: {e}");
        }
    }
    fn mesh(&mut self, id: u64, bytes: &[u8]) {
        if self.add_mesh(id, bytes).is_err() {
            self.mesh_failed(id);
        }
    }
    fn mesh_failed(&mut self, id: u64) {
        Viewer::mesh_failed(self, id);
    }
}

impl recording::Sink for SceneView {
    fn frame(&mut self, bytes: &[u8], t: f64) {
        let _ = self.apply_frame_at(bytes, t);
    }
    fn mesh(&mut self, id: u64, bytes: &[u8]) {
        match format::mesh::decode(bytes) {
            Ok(m) => self.add_mesh_info(id, MeshInfo::of(&meshes::from_rsm1(&m))),
            Err(_) => self.mesh_failed(id),
        }
    }
    fn mesh_failed(&mut self, id: u64) {
        SceneView::mesh_failed(self, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use format::{encode, Frame, Look, Pose, FLAG_RESET};

    fn part(id: u32, x: f32, transparency: u8, material: u16) -> Record {
        Record::PartNew {
            id,
            look: Look { shape: Shape::Block, flags: part_flags::CAST_SHADOW, size: [2.0; 3], color: [200, 100, 50], transparency, reflectance: 0, material },
            pose: Pose { position: [x, 1.0, 0.0], rotation: [0.0, 0.0, 0.0, 1.0] },
            group: 0,
            name: format!("P{id}"),
            instance: format!("i{id}"),
        }
    }

    fn view_with(records: Vec<Record>) -> SceneView {
        let mut v = SceneView::new();
        let bytes = encode(&Frame { flags: FLAG_RESET, generation: 1, cursor: 1, records });
        v.apply_frame_at(&bytes, 0.0).unwrap();
        v.update(16.0);
        v
    }

    #[test]
    fn opaque_parts_batch_by_mesh_and_transparent_ones_sort_far_to_near() {
        let mut v = view_with(vec![part(1, 0.0, 0, 256), part(2, 4.0, 0, 256), part(3, -50.0, 128, 256), part(4, 50.0, 128, 256), part(5, 8.0, 255, 256), part(6, 9.0, 0, 1584)]);
        v.camera.set_mode(CameraMode::Fly);
        v.camera.eye = Vec3::new(45.0, 1.0, 10.0);
        let u = v.build(Quality::High, true);
        // Two opaque blocks in one batch; the invisible part isn't drawn.
        assert_eq!(v.list.opaque, vec![Batch { key: MeshKey::Block, two_sided: false, start: 0, count: 2 }]);
        // Transparent: part 3 (far) first, then the force field (6), then 4 (near).
        assert_eq!(v.list.blended.iter().map(|b| b.count).sum::<u32>(), 3);
        let order: Vec<f32> = v.list.instances[2..].iter().map(|i| i.origin[0]).collect();
        assert_eq!(order, vec![-50.0, 9.0, 50.0]);
        assert_eq!(v.counts(), (6, 5));
        assert_eq!(u.params[1], 1.0, "the shader encodes sRGB");
        assert_eq!(u.light_color[3], 1.0, "shadows on at high quality");
        let low = v.build(Quality::Low, false);
        assert_eq!((low.light_color[3], low.params[3]), (0.0, 0.0));
    }

    #[test]
    fn meshes_are_missing_until_they_arrive_or_fail() {
        let mesh = format::MeshRef { kind: format::MeshKind::MeshPart, mesh_type: 0, mesh: 42, texture: 0, scale: [1.0; 3], offset: [0.0; 3], vertex_color: [1.0; 3] };
        let file = format::MeshRef { kind: format::MeshKind::SpecialMesh, mesh_type: 5, mesh: 43, ..mesh };
        let brick = format::MeshRef { kind: format::MeshKind::SpecialMesh, mesh_type: 6, mesh: 44, ..mesh };
        let mut v = view_with(vec![part(1, 0.0, 0, 256), Record::PartMesh { id: 1, mesh }, part(2, 0.0, 0, 256), Record::PartMesh { id: 2, mesh: file }, part(3, 0.0, 0, 256), Record::PartMesh { id: 3, mesh: brick }]);
        assert_eq!(v.missing_meshes(), vec![42, 43]);
        v.add_mesh_info(42, MeshInfo { min: Vec3::splat(-1.0), max: Vec3::splat(1.0), vertices: 3, triangles: 1 });
        v.mesh_failed(43);
        assert!(v.missing_meshes().is_empty());
        v.build(Quality::Low, true);
        let keys: Vec<MeshKey> = v.list.opaque.iter().map(|b| b.key).collect();
        assert!(keys.contains(&MeshKey::Asset(42)));
        assert!(!keys.contains(&MeshKey::Asset(43)), "a failed mesh draws as its box");
    }

    #[test]
    fn moving_parts_are_smoothed_and_picking_finds_the_part_under_the_cursor() {
        let mut v = view_with(vec![part(1, 0.0, 0, 256), part(2, 30.0, 0, 256)]);
        v.interp.fixed_delay = Some(100.0);
        let moved = encode(&Frame { flags: 0, generation: 1, cursor: 2, records: vec![Record::PartPose { id: 1, pose: Pose { position: [10.0, 1.0, 0.0], rotation: [0.0, 0.0, 0.0, 1.0] } }] });
        v.apply_frame_at(&moved, 1000.0).unwrap();
        v.update(1050.0);
        let x = v.pose_of(1).unwrap().position[0];
        assert!(x > 0.0 && x < 10.0, "between the two poses: {x}");
        v.update(1200.0);
        assert_eq!(v.pose_of(1).unwrap().position[0], 10.0);

        v.camera.set_mode(CameraMode::Fly);
        v.camera.eye = Vec3::new(10.0, 1.0, 20.0);
        v.camera.yaw = 0.0;
        v.camera.pitch = 0.0;
        v.update(1216.0);
        v.viewport = (800.0, 600.0);
        v.build(Quality::Low, true);
        assert_eq!(v.pick(400.0, 300.0).as_deref(), Some("i1"));
        assert_eq!(v.pick(5.0, 5.0), None);
        v.select(Some("i1"));
        v.build(Quality::Low, true);
        assert_eq!(v.list.lines.len(), 24, "a selection box");
        assert_eq!(v.list.instances[0].params[2] & flags::SELECTED, flags::SELECTED);
    }

    #[test]
    fn follow_frames_the_local_character_and_labels_sit_over_heads() {
        let rec = synth::showcase();
        let mut v = SceneView::new();
        rec.play(0, 3000.0, &mut v);
        v.viewport = (1280.0, 720.0);
        v.update(3000.0);
        v.update(3016.0);
        let local = v.scene.local_character().unwrap().clone();
        let root = Vec3::from(v.pose_of(local.root).unwrap().position);
        assert!((v.camera.focus_point() - root).length() < 3.0, "the camera looks at the local character");
        let labels = v.labels();
        assert_eq!(labels.len(), 4);
        let mine = labels.iter().find(|l| l.local).unwrap();
        assert!(mine.visible, "{mine:?}");
        assert!(mine.x > 300.0 && mine.x < 980.0 && mine.y > 0.0 && mine.y < 360.0, "{mine:?}");
        v.build(Quality::Medium, true);
        assert!(v.list.opaque.len() >= 5 && !v.list.blended.is_empty());
    }

    #[test]
    fn follow_comes_in_front_of_a_wall_behind_the_character() {
        let wall = Record::PartNew {
            id: 9,
            look: Look { shape: Shape::Block, flags: 0, size: [40.0, 40.0, 1.0], color: [9, 9, 9], transparency: 0, reflectance: 0, material: 256 },
            pose: Pose { position: [0.0, 10.0, 8.0], rotation: [0.0, 0.0, 0.0, 1.0] },
            group: 0,
            name: "Wall".into(),
            instance: "w".into(),
        };
        let mut v = view_with(vec![wall]);
        v.camera.set_mode(CameraMode::Orbit);
        v.camera.orbit_centre = Some(Vec3::new(0.0, 2.0, 0.0));
        v.camera.yaw = 0.0;
        v.camera.pitch = 0.0;
        v.camera.distance = 20.0;
        v.build(Quality::Low, true);
        v.update(32.0);
        assert!(v.camera.eye.z > 19.0, "orbit goes where it is put: {}", v.camera.eye);
        v.camera.set_mode(CameraMode::Follow);
        v.update(48.0);
        // Following, it stops just in front of the wall's near face (z = 7.5).
        assert!(v.camera.eye.z < 7.5 && v.camera.eye.z > 6.0, "{}", v.camera.eye);
    }

    #[test]
    fn character_meshes_that_are_missing_hide_hats_and_round_heads() {
        let mesh = |id| format::MeshRef { kind: format::MeshKind::MeshPart, mesh_type: 0, mesh: id, texture: 0, scale: [1.0; 3], offset: [0.0; 3], vertex_color: [1.0; 3] };
        let char_part = |id: u32, name: &str| Record::PartNew {
            id,
            look: Look { shape: Shape::Mesh, flags: part_flags::CHARACTER, size: [1.2, 1.2, 1.2], color: [200; 3], transparency: 0, reflectance: 0, material: 256 },
            pose: Pose::IDENTITY,
            group: 1,
            name: name.into(),
            instance: format!("c{id}"),
        };
        let mut v = view_with(vec![char_part(1, "Handle"), Record::PartMesh { id: 1, mesh: mesh(50) }, char_part(2, "Head"), Record::PartMesh { id: 2, mesh: mesh(51) }, part(3, 5.0, 0, 256), Record::PartMesh { id: 3, mesh: mesh(52) }]);
        v.mesh_failed(50);
        v.mesh_failed(51);
        v.mesh_failed(52);
        v.build(Quality::Low, true);
        let keys: Vec<(MeshKey, u32)> = v.list.opaque.iter().map(|b| (b.key, b.count)).collect();
        // The hat is gone, the head is round, a world part keeps its box.
        assert_eq!(keys, vec![(MeshKey::Block, 1), (MeshKey::Head, 1)]);
    }

    #[test]
    fn damaged_frames_and_meshes_never_panic() {
        // Bytes flipped in real frames and meshes, and plain noise: each is refused
        // with an error or drawn as whatever it decodes to, never a panic.
        let rec = synth::showcase();
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut v = SceneView::new();
        let mut t = 0.0;
        for round in 0..3 {
            for e in &rec.events {
                let (bytes, is_mesh) = match e {
                    recording::Event::Frame { bytes, .. } => (bytes.clone(), false),
                    recording::Event::Mesh { bytes, .. } => (bytes.clone(), true),
                    _ => continue,
                };
                let mut damaged = bytes.clone();
                for _ in 0..(1 + next() % 6) {
                    let i = (next() % damaged.len() as u64) as usize;
                    damaged[i] = next() as u8;
                }
                if next() % 5 == 0 {
                    damaged.truncate((next() % damaged.len() as u64) as usize);
                }
                t += 37.0;
                if is_mesh {
                    recording::Sink::mesh(&mut v, next() % 8, &damaged);
                } else {
                    let _ = v.apply_frame_at(&damaged, t);
                    let _ = v.apply_frame_at(&bytes, t);
                }
                let noise: Vec<u8> = (0..(next() % 300)).map(|_| next() as u8).collect();
                let _ = v.apply_frame_at(&noise, t);
                if round == 0 || next() % 4 == 0 {
                    v.update(t + 16.0);
                    v.build(Quality::High, true);
                    let _ = v.labels();
                    let _ = v.pick(640.0, 360.0);
                }
            }
        }
    }

    #[test]
    fn a_new_generation_drops_motion_and_selection() {
        let mut v = view_with(vec![part(1, 0.0, 0, 256)]);
        v.select(Some("i1"));
        v.build(Quality::Low, true);
        assert!(!v.list.lines.is_empty());
        let other = encode(&Frame { flags: 0, generation: 2, cursor: 1, records: vec![part(7, 0.0, 0, 256)] });
        let info = v.apply_frame_at(&other, 100.0).unwrap();
        assert!(info.reset);
        v.update(116.0);
        v.build(Quality::Low, true);
        assert!(v.list.lines.is_empty(), "the old selection is gone");
        assert_eq!(v.scene.parts.len(), 1);
    }
}
