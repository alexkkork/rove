//! The shapes parts are drawn with: Roblox's primitives (block, wedge, corner
//! wedge, the X-axis cylinder, ball, SpecialMesh head and Y cylinder) built
//! here, and mesh assets that arrive as `RSM1` blobs (decoded from Roblox's
//! own mesh files by the session worker). Plus the rule that turns a part's
//! look and mesh record into "which mesh, scaled and offset how".

use glam::Vec3;
use rove_scene_format::{mesh, Look, MeshKind, MeshRef, Shape};

/// One vertex as the GPU reads it.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Vertex {
    pub position: [f32; 3],
    pub normal: [f32; 3],
}

/// A mesh on the CPU: triangles with counter-clockwise front faces.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CpuMesh {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
}

impl CpuMesh {
    pub fn triangles(&self) -> usize {
        self.indices.len() / 3
    }

    pub fn bounds(&self) -> (Vec3, Vec3) {
        let mut it = self.vertices.iter();
        let Some(first) = it.next() else { return (Vec3::ZERO, Vec3::ZERO) };
        let (mut lo, mut hi) = (Vec3::from(first.position), Vec3::from(first.position));
        for v in it {
            lo = lo.min(Vec3::from(v.position));
            hi = hi.max(Vec3::from(v.position));
        }
        (lo, hi)
    }

    fn push(&mut self, position: Vec3, normal: Vec3) -> u32 {
        self.vertices.push(Vertex { position: position.to_array(), normal: normal.to_array() });
        (self.vertices.len() - 1) as u32
    }

    /// A flat convex polygon (its points in any winding; the face is turned
    /// to point away from `inside`).
    fn polygon(&mut self, points: &[Vec3], inside: Vec3) {
        let centre = points.iter().copied().sum::<Vec3>() / points.len() as f32;
        let mut normal = (points[1] - points[0]).cross(points[2] - points[0]).normalize_or_zero();
        let mut order: Vec<Vec3> = points.to_vec();
        if normal.dot(centre - inside) < 0.0 {
            normal = -normal;
            order.reverse();
        }
        let base = self.vertices.len() as u32;
        for p in &order {
            self.push(*p, normal);
        }
        for i in 1..order.len() as u32 - 1 {
            self.indices.extend([base, base + i, base + i + 1]);
        }
    }

    /// Turns every triangle so its front face agrees with its vertex normals
    /// (generated shapes and decoded meshes then share one winding rule).
    fn orient(&mut self) {
        for tri in self.indices.chunks_exact_mut(3) {
            let [a, b, c] = [tri[0], tri[1], tri[2]].map(|i| self.vertices[i as usize]);
            let face = (Vec3::from(b.position) - Vec3::from(a.position)).cross(Vec3::from(c.position) - Vec3::from(a.position));
            let normals = Vec3::from(a.normal) + Vec3::from(b.normal) + Vec3::from(c.normal);
            if face.dot(normals) < 0.0 {
                tri.swap(1, 2);
            }
        }
    }
}

/// Which mesh a part is drawn with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MeshKey {
    Block,
    Wedge,
    CornerWedge,
    /// Roblox's part cylinder: its axis is X.
    CylinderX,
    /// SpecialMesh / CylinderMesh cylinders stand on Y.
    CylinderY,
    Ball,
    /// SpecialMesh MeshType Head: a cylinder with rounded edges.
    Head,
    /// A mesh asset (RSM1), by Roblox asset id.
    Asset(u64),
}

impl MeshKey {
    pub const PRIMITIVES: [MeshKey; 7] = [MeshKey::Block, MeshKey::Wedge, MeshKey::CornerWedge, MeshKey::CylinderX, MeshKey::CylinderY, MeshKey::Ball, MeshKey::Head];

    /// The CPU mesh of a primitive (`None` for assets).
    pub fn primitive(self) -> Option<CpuMesh> {
        Some(match self {
            MeshKey::Block => block(),
            MeshKey::Wedge => wedge(),
            MeshKey::CornerWedge => corner_wedge(),
            MeshKey::CylinderX => cylinder(true, 32),
            MeshKey::CylinderY => cylinder(false, 32),
            MeshKey::Ball => sphere(32, 20),
            MeshKey::Head => head(28),
            MeshKey::Asset(_) => return None,
        })
    }
}

/// A unit cube centred on the origin.
pub fn block() -> CpuMesh {
    let mut m = CpuMesh::default();
    let axes = [
        (Vec3::X, Vec3::Y, Vec3::Z),
        (Vec3::NEG_X, Vec3::Z, Vec3::Y),
        (Vec3::Y, Vec3::Z, Vec3::X),
        (Vec3::NEG_Y, Vec3::X, Vec3::Z),
        (Vec3::Z, Vec3::X, Vec3::Y),
        (Vec3::NEG_Z, Vec3::Y, Vec3::X),
    ];
    for (n, u, v) in axes {
        let c = n * 0.5;
        let (u, v) = (u * 0.5, v * 0.5);
        m.polygon(&[c - u - v, c + u - v, c + u + v, c - u + v], Vec3::ZERO);
    }
    m
}

/// Roblox's WedgePart: full height at the back (+Z), sloping down to the front (-Z).
pub fn wedge() -> CpuMesh {
    let p = [
        Vec3::new(-0.5, -0.5, -0.5),
        Vec3::new(0.5, -0.5, -0.5),
        Vec3::new(0.5, -0.5, 0.5),
        Vec3::new(-0.5, -0.5, 0.5),
        Vec3::new(-0.5, 0.5, 0.5),
        Vec3::new(0.5, 0.5, 0.5),
    ];
    let inside = Vec3::new(0.0, -0.2, 0.15);
    let mut m = CpuMesh::default();
    m.polygon(&[p[0], p[1], p[2], p[3]], inside);
    m.polygon(&[p[3], p[2], p[5], p[4]], inside);
    m.polygon(&[p[0], p[1], p[5], p[4]], inside);
    m.polygon(&[p[0], p[3], p[4]], inside);
    m.polygon(&[p[1], p[2], p[5]], inside);
    m
}

/// Roblox's CornerWedgePart: a pyramid over the bottom face with its top at
/// the (+X, +Y, -Z) corner.
pub fn corner_wedge() -> CpuMesh {
    let p = [
        Vec3::new(-0.5, -0.5, -0.5),
        Vec3::new(0.5, -0.5, -0.5),
        Vec3::new(0.5, -0.5, 0.5),
        Vec3::new(-0.5, -0.5, 0.5),
        Vec3::new(0.5, 0.5, -0.5),
    ];
    let inside = Vec3::new(0.2, -0.3, -0.2);
    let mut m = CpuMesh::default();
    m.polygon(&[p[0], p[1], p[2], p[3]], inside);
    m.polygon(&[p[1], p[2], p[4]], inside);
    m.polygon(&[p[0], p[1], p[4]], inside);
    m.polygon(&[p[0], p[3], p[4]], inside);
    m.polygon(&[p[3], p[2], p[4]], inside);
    m
}

/// A unit cylinder (diameter 1, length 1), along X (`x_axis`) or Y.
pub fn cylinder(x_axis: bool, segments: u32) -> CpuMesh {
    let mut m = CpuMesh::default();
    // Built along Y, then turned.
    let ring = |i: u32| {
        let a = i as f32 / segments as f32 * std::f32::consts::TAU;
        (a.cos() * 0.5, a.sin() * 0.5)
    };
    for i in 0..segments {
        let (x0, z0) = ring(i);
        let (x1, z1) = ring(i + 1);
        let n0 = Vec3::new(x0, 0.0, z0).normalize();
        let n1 = Vec3::new(x1, 0.0, z1).normalize();
        let a = m.push(Vec3::new(x0, -0.5, z0), n0);
        let b = m.push(Vec3::new(x1, -0.5, z1), n1);
        let c = m.push(Vec3::new(x1, 0.5, z1), n1);
        let d = m.push(Vec3::new(x0, 0.5, z0), n0);
        m.indices.extend([a, b, c, a, c, d]);
    }
    for (y, n) in [(0.5f32, Vec3::Y), (-0.5, Vec3::NEG_Y)] {
        let centre = m.push(Vec3::new(0.0, y, 0.0), n);
        for i in 0..segments {
            let (x0, z0) = ring(i);
            let (x1, z1) = ring(i + 1);
            let a = m.push(Vec3::new(x0, y, z0), n);
            let b = m.push(Vec3::new(x1, y, z1), n);
            m.indices.extend([centre, a, b]);
        }
    }
    if x_axis {
        // Y -> X: (x, y, z) -> (y, -x, z) keeps it right-handed.
        for v in &mut m.vertices {
            let [x, y, z] = v.position;
            v.position = [y, -x, z];
            let [nx, ny, nz] = v.normal;
            v.normal = [ny, -nx, nz];
        }
    }
    m.orient();
    m
}

/// A unit sphere (diameter 1).
pub fn sphere(segments: u32, rings: u32) -> CpuMesh {
    let mut m = CpuMesh::default();
    for r in 0..=rings {
        let phi = r as f32 / rings as f32 * std::f32::consts::PI;
        for s in 0..=segments {
            let theta = s as f32 / segments as f32 * std::f32::consts::TAU;
            let n = Vec3::new(phi.sin() * theta.cos(), phi.cos(), phi.sin() * theta.sin());
            m.push(n * 0.5, n);
        }
    }
    let row = segments + 1;
    for r in 0..rings {
        for s in 0..segments {
            let a = r * row + s;
            let b = a + row;
            m.indices.extend([a, b, a + 1, a + 1, b, b + 1]);
        }
    }
    m.orient();
    m
}

/// The classic head (SpecialMesh MeshType Head): a Y cylinder with rounded rims.
pub fn head(segments: u32) -> CpuMesh {
    // The profile from the bottom centre to the top centre: (radius, height, normal r, normal y).
    let e = 0.22f32;
    let mut profile: Vec<(f32, f32, f32, f32)> = vec![(0.0, -0.5, 0.0, -1.0)];
    let arc = |profile: &mut Vec<(f32, f32, f32, f32)>, cy: f32, from: f32, to: f32| {
        for k in 0..=5 {
            let a = from + (to - from) * k as f32 / 5.0;
            profile.push((0.5 - e + e * a.cos(), cy + e * a.sin(), a.cos(), a.sin()));
        }
    };
    arc(&mut profile, -0.5 + e, -std::f32::consts::FRAC_PI_2, 0.0);
    arc(&mut profile, 0.5 - e, 0.0, std::f32::consts::FRAC_PI_2);
    profile.push((0.0, 0.5, 0.0, 1.0));
    let mut m = CpuMesh::default();
    let row = segments + 1;
    for &(r, y, nr, ny) in &profile {
        for s in 0..=segments {
            let a = s as f32 / segments as f32 * std::f32::consts::TAU;
            let n = Vec3::new(nr * a.cos(), ny, nr * a.sin()).normalize_or_zero();
            m.push(Vec3::new(r * a.cos(), y, r * a.sin()), if n == Vec3::ZERO { Vec3::Y } else { n });
        }
    }
    for p in 0..profile.len() as u32 - 1 {
        for s in 0..segments {
            let a = p * row + s;
            let b = a + row;
            m.indices.extend([a, a + 1, b, a + 1, b + 1, b]);
        }
    }
    // Drop the zero-area triangles at the poles.
    let mut kept = Vec::with_capacity(m.indices.len());
    for tri in m.indices.chunks_exact(3) {
        let [a, b, c] = [tri[0], tri[1], tri[2]].map(|i| Vec3::from(m.vertices[i as usize].position));
        if (b - a).cross(c - a).length_squared() > 1e-12 {
            kept.extend_from_slice(tri);
        }
    }
    m.indices = kept;
    m.orient();
    m
}

/// A decoded `RSM1` mesh as the GPU wants it (normals made when the blob has none).
pub fn from_rsm1(mesh: &mesh::Mesh) -> CpuMesh {
    let n = mesh.positions.len();
    let mut out = CpuMesh { vertices: Vec::with_capacity(n), indices: mesh.indices.clone() };
    let normals: Vec<Vec3> = if mesh.normals.len() == n {
        mesh.normals.iter().map(|v| Vec3::from(*v).normalize_or(Vec3::Y)).collect()
    } else {
        smooth_normals(&mesh.positions, &mesh.indices)
    };
    for (p, nrm) in mesh.positions.iter().zip(normals) {
        out.vertices.push(Vertex { position: *p, normal: nrm.to_array() });
    }
    out
}

/// Area-weighted vertex normals.
pub fn smooth_normals(positions: &[[f32; 3]], indices: &[u32]) -> Vec<Vec3> {
    let mut acc = vec![Vec3::ZERO; positions.len()];
    for tri in indices.chunks_exact(3) {
        let [a, b, c] = [tri[0], tri[1], tri[2]].map(|i| i as usize);
        if a >= positions.len() || b >= positions.len() || c >= positions.len() {
            continue;
        }
        let (pa, pb, pc) = (Vec3::from(positions[a]), Vec3::from(positions[b]), Vec3::from(positions[c]));
        let face = (pb - pa).cross(pc - pa);
        acc[a] += face;
        acc[b] += face;
        acc[c] += face;
    }
    acc.into_iter().map(|v| v.normalize_or(Vec3::Y)).collect()
}

/// What the view knows about a loaded mesh asset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeshInfo {
    pub min: Vec3,
    pub max: Vec3,
    pub vertices: u32,
    pub triangles: u32,
}

impl MeshInfo {
    pub fn of(mesh: &CpuMesh) -> MeshInfo {
        let (min, max) = mesh.bounds();
        MeshInfo { min, max, vertices: mesh.vertices.len() as u32, triangles: mesh.triangles() as u32 }
    }
}

/// How one part is drawn: a mesh, placed in the part's space by
/// `vertex * scale + offset`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    pub key: MeshKey,
    pub scale: Vec3,
    pub offset: Vec3,
    /// A colour multiplier (SpecialMesh.VertexColor).
    pub tint: Vec3,
    /// Draw both faces (mesh assets: their winding isn't ours to trust).
    pub two_sided: bool,
    /// The mesh asset this part wants but the view doesn't have yet (drawn as its box).
    pub waiting_for: Option<u64>,
}

impl Geometry {
    fn primitive(key: MeshKey, scale: Vec3) -> Geometry {
        Geometry { key, scale, offset: Vec3::ZERO, tint: Vec3::ONE, two_sided: false, waiting_for: None }
    }
}

/// The geometry of a part: its shape and size, changed by its mesh (MeshPart
/// mesh, SpecialMesh, BlockMesh, CylinderMesh). `loaded` says what the view
/// knows about a mesh asset (`None` = not loaded, or failed: drawn as the box).
pub fn geometry(look: &Look, mesh: Option<&MeshRef>, loaded: impl Fn(u64) -> Option<MeshInfo>) -> Geometry {
    let size = Vec3::from(look.size).max(Vec3::splat(0.0));
    let boxed = Geometry::primitive(MeshKey::Block, size);
    if let Some(mesh) = mesh {
        let scale = Vec3::from(mesh.scale);
        let offset = Vec3::from(mesh.offset);
        let with = |key: MeshKey, s: Vec3| Geometry { key, scale: s, offset, tint: Vec3::ONE, two_sided: false, waiting_for: None };
        match mesh.kind {
            MeshKind::BlockMesh => return with(MeshKey::Block, size * scale),
            MeshKind::CylinderMesh => return with(MeshKey::CylinderY, size * scale),
            MeshKind::SpecialMesh => {
                let tint = Vec3::from(mesh.vertex_color).clamp(Vec3::ZERO, Vec3::splat(2.0));
                let mut g = match mesh.mesh_type {
                    0 => {
                        // The head keeps its round shape: as wide as the part's smaller side.
                        let w = size.x.min(size.z);
                        with(MeshKey::Head, Vec3::new(w, size.y, w) * scale)
                    }
                    2 | 7 | 9 | 10 => with(MeshKey::Wedge, size * scale),
                    3 => with(MeshKey::Ball, size * scale),
                    4 => with(MeshKey::CylinderY, size * scale),
                    8 | 11 => with(MeshKey::CornerWedge, size * scale),
                    5 => {
                        // FileMesh: the mesh at its own size times Scale (not the part's size).
                        if mesh.mesh != 0 {
                            if loaded(mesh.mesh).is_some() {
                                Geometry { key: MeshKey::Asset(mesh.mesh), scale, offset, tint: Vec3::ONE, two_sided: true, waiting_for: None }
                            } else {
                                Geometry { waiting_for: Some(mesh.mesh), ..boxed }
                            }
                        } else {
                            boxed
                        }
                    }
                    _ => with(MeshKey::Block, size * scale),
                };
                g.tint = tint;
                return g;
            }
            MeshKind::MeshPart => {
                if mesh.mesh != 0 {
                    return match loaded(mesh.mesh) {
                        Some(info) => {
                            // Roblox scales a MeshPart's mesh by Size / MeshSize (the stream's
                            // `scale`), centred on the mesh's own box. An axis of 0 means the
                            // worker didn't know MeshSize: fit the mesh's box to the Size then.
                            let extent = info.max - info.min;
                            let fit = Vec3::new(fit_axis(size.x, extent.x), fit_axis(size.y, extent.y), fit_axis(size.z, extent.z));
                            let given = Vec3::from(mesh.scale);
                            let scale = if given.is_finite() && given.min_element() > 0.0 { given } else { fit };
                            let centre = (info.min + info.max) * 0.5;
                            Geometry { key: MeshKey::Asset(mesh.mesh), scale, offset: -centre * scale, tint: Vec3::ONE, two_sided: true, waiting_for: None }
                        }
                        None => Geometry { waiting_for: Some(mesh.mesh), ..boxed },
                    };
                }
                return boxed;
            }
        }
    }
    match look.shape {
        Shape::Block | Shape::Truss | Shape::Union | Shape::Mesh => boxed,
        Shape::Ball => Geometry::primitive(MeshKey::Ball, Vec3::splat(size.min_element())),
        Shape::Cylinder => {
            let d = size.y.min(size.z);
            Geometry::primitive(MeshKey::CylinderX, Vec3::new(size.x, d, d))
        }
        Shape::Wedge => Geometry::primitive(MeshKey::Wedge, size),
        Shape::CornerWedge => Geometry::primitive(MeshKey::CornerWedge, size),
    }
}

/// The classic rounded head filling a part of `size` (a character's Head whose
/// own mesh isn't here: better than its box).
pub fn head_geometry(size: Vec3) -> Geometry {
    let w = size.x.min(size.z).max(0.0);
    Geometry::primitive(MeshKey::Head, Vec3::new(w, size.y.max(0.0), w))
}

fn fit_axis(size: f32, extent: f32) -> f32 {
    if extent > 1e-5 { size / extent } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closed_and_outward(m: &CpuMesh) {
        assert!(m.triangles() > 0);
        let (lo, hi) = m.bounds();
        let centre = (lo + hi) * 0.5;
        // Every face points away from the centre (convex shapes), and the
        // triangles' winding agrees with their normals.
        for tri in m.indices.chunks_exact(3) {
            let [a, b, c] = [tri[0], tri[1], tri[2]].map(|i| Vec3::from(m.vertices[i as usize].position));
            let face = (b - a).cross(c - a);
            assert!(face.dot((a + b + c) / 3.0 - centre) > -1e-6, "a face points inward");
        }
        // Signed volume > 0 means a closed, outward-facing surface.
        let volume: f32 = m
            .indices
            .chunks_exact(3)
            .map(|t| {
                let [a, b, c] = [t[0], t[1], t[2]].map(|i| Vec3::from(m.vertices[i as usize].position));
                a.dot(b.cross(c)) / 6.0
            })
            .sum();
        assert!(volume > 0.0, "volume {volume}");
    }

    #[test]
    fn primitives_are_closed_unit_shapes_facing_out() {
        let block = block();
        assert_eq!((block.vertices.len(), block.triangles()), (24, 12));
        assert_eq!(block.bounds(), (Vec3::splat(-0.5), Vec3::splat(0.5)));
        for key in MeshKey::PRIMITIVES {
            let m = key.primitive().unwrap();
            closed_and_outward(&m);
            let (lo, hi) = m.bounds();
            assert!((hi - lo - Vec3::ONE).abs().max_element() < 1e-4, "{key:?} is a unit shape: {lo} {hi}");
        }
        assert!(MeshKey::Asset(5).primitive().is_none());
    }

    #[test]
    fn the_wedge_is_tall_at_the_back_and_the_corner_wedge_peaks_at_plus_x_minus_z() {
        let w = wedge();
        let top: Vec<Vec3> = w.vertices.iter().map(|v| Vec3::from(v.position)).filter(|p| p.y > 0.4).collect();
        assert!(!top.is_empty() && top.iter().all(|p| p.z > 0.4));
        let c = corner_wedge();
        let apex: Vec<Vec3> = c.vertices.iter().map(|v| Vec3::from(v.position)).filter(|p| p.y > 0.4).collect();
        assert!(!apex.is_empty() && apex.iter().all(|p| (*p - Vec3::new(0.5, 0.5, -0.5)).length() < 1e-5));
    }

    #[test]
    fn the_part_cylinder_lies_along_x_and_the_mesh_cylinder_stands_on_y() {
        let x = cylinder(true, 16);
        let caps_x = x.vertices.iter().filter(|v| v.normal == [1.0, 0.0, 0.0] || v.normal == [-1.0, 0.0, 0.0]).count();
        assert!(caps_x > 0);
        let y = cylinder(false, 16);
        assert!(y.vertices.iter().any(|v| v.normal == [0.0, 1.0, 0.0]));
    }

    fn look(shape: Shape, size: [f32; 3]) -> Look {
        Look { shape, flags: 0, size, color: [200; 3], transparency: 0, reflectance: 0, material: 256 }
    }

    fn mesh_ref(kind: MeshKind, mesh_type: u8, id: u64, scale: [f32; 3]) -> MeshRef {
        MeshRef { kind, mesh_type, mesh: id, texture: 0, scale, offset: [0.0, 0.5, 0.0], vertex_color: [1.0; 3] }
    }

    #[test]
    fn shapes_and_meshes_pick_their_geometry() {
        let none = |_: u64| None;
        let g = geometry(&look(Shape::Ball, [4.0, 3.0, 5.0]), None, none);
        assert_eq!((g.key, g.scale), (MeshKey::Ball, Vec3::splat(3.0)));
        let g = geometry(&look(Shape::Cylinder, [6.0, 2.0, 3.0]), None, none);
        assert_eq!((g.key, g.scale), (MeshKey::CylinderX, Vec3::new(6.0, 2.0, 2.0)));
        let g = geometry(&look(Shape::Truss, [2.0, 2.0, 10.0]), None, none);
        assert_eq!(g.key, MeshKey::Block);

        // A MeshPart waits for its mesh as a box, then draws it at Size / MeshSize.
        let part = look(Shape::Mesh, [4.0, 2.0, 2.0]);
        let mp = mesh_ref(MeshKind::MeshPart, 0, 77, [2.0, 1.0, 0.5]);
        let g = geometry(&part, Some(&mp), none);
        assert_eq!((g.key, g.waiting_for), (MeshKey::Block, Some(77)));
        let info = MeshInfo { min: Vec3::new(-1.0, 0.0, -1.0), max: Vec3::new(1.0, 2.0, 1.0), vertices: 3, triangles: 1 };
        let g = geometry(&part, Some(&mp), |id| (id == 77).then_some(info));
        assert_eq!(g.key, MeshKey::Asset(77));
        assert_eq!(g.scale, Vec3::new(2.0, 1.0, 0.5));
        // The mesh's centre (0, 1, 0) lands on the part's centre.
        assert_eq!(Vec3::new(0.0, 1.0, 0.0) * g.scale + g.offset, Vec3::ZERO);
        assert!(g.two_sided);
        // MeshSize unknown (an axis of 0): the mesh's box fills the Size.
        let unknown = mesh_ref(MeshKind::MeshPart, 0, 77, [0.0; 3]);
        let g = geometry(&part, Some(&unknown), |_| Some(info));
        assert_eq!(g.scale, Vec3::new(2.0, 1.0, 1.0));

        // A FileMesh keeps its own size times Scale, plus Offset.
        let fm = mesh_ref(MeshKind::SpecialMesh, 5, 9, [2.0, 2.0, 2.0]);
        let g = geometry(&part, Some(&fm), |_| Some(info));
        assert_eq!((g.key, g.scale, g.offset), (MeshKey::Asset(9), Vec3::splat(2.0), Vec3::new(0.0, 0.5, 0.0)));
        // Other SpecialMesh types scale the part's size.
        let head = mesh_ref(MeshKind::SpecialMesh, 0, 0, [1.25; 3]);
        let g = geometry(&look(Shape::Block, [2.0, 1.0, 1.0]), Some(&head), none);
        assert_eq!((g.key, g.scale), (MeshKey::Head, Vec3::splat(1.25)));
        let sphere = mesh_ref(MeshKind::SpecialMesh, 3, 0, [1.0, 0.5, 1.0]);
        let g = geometry(&look(Shape::Block, [2.0, 2.0, 2.0]), Some(&sphere), none);
        assert_eq!((g.key, g.scale), (MeshKey::Ball, Vec3::new(2.0, 1.0, 2.0)));
        let cyl = mesh_ref(MeshKind::CylinderMesh, 0, 0, [1.0; 3]);
        assert_eq!(geometry(&look(Shape::Block, [1.0, 3.0, 1.0]), Some(&cyl), none).key, MeshKey::CylinderY);
    }

    #[test]
    fn decoded_meshes_get_normals_when_the_blob_has_none() {
        let m = mesh::Mesh { positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]], normals: vec![], uvs: vec![], indices: vec![0, 1, 2] };
        let cpu = from_rsm1(&m);
        for v in &cpu.vertices {
            assert!((Vec3::from(v.normal) - Vec3::Y).length() < 1e-5, "{:?}", v.normal);
        }
        let info = MeshInfo::of(&cpu);
        assert_eq!((info.vertices, info.triangles), (3, 1));
    }
}
