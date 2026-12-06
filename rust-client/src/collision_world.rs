//! Character-vs-world collision geometry for the local Humanoid controller.
//!
//! Every anchored, collidable received part becomes one oriented collider with
//! its real primitive shape, checked against a real Roblox server with
//! `workspace:Raycast` (2 Dec 2026, ~/luraph-agents/phys/rb/shapes.lua):
//! - Block (Part, Seat, SpawnLocation, TrussPart, ...): the oriented box.
//! - Wedge (WedgePart, Part.Shape Wedge): the box cut by the plane through its
//!   bottom front (-Z) edge and top back (+Z) edge: `y/hy <= z/hz`.
//! - CornerWedge (CornerWedgePart, Part.Shape CornerWedge): apex at (+X, +Y, -Z):
//!   `y/hy <= x/hx` and `y/hy <= -z/hz`.
//! - Cylinder: axis along local X, radius min(Y, Z)/2, length X.
//! - Ball: radius min(X, Y, Z)/2.
//! MeshPart, UnionOperation and other solid-model parts collide with their
//! oriented bounding box: Rove has no collision hull for them.
//!
//! The colliders live in a uniform XZ grid so a query only looks at nearby parts.

use rove_client_core::physics::Aabb;

pub(crate) type Vec3 = [f64; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShapeKind {
    Block,
    Wedge,
    CornerWedge,
    Cylinder,
    Ball,
}

impl ShapeKind {
    /// The shape of a received BasePart from its class and `Shape` (Enum.PartType:
    /// Ball 0, Block 1, Cylinder 2, Wedge 3, CornerWedge 4).
    pub(crate) fn of(class: &str, part_type: Option<i64>) -> Self {
        match class {
            "WedgePart" => Self::Wedge,
            "CornerWedgePart" => Self::CornerWedge,
            "Part" => match part_type {
                Some(0) => Self::Ball,
                Some(2) => Self::Cylinder,
                Some(3) => Self::Wedge,
                Some(4) => Self::CornerWedge,
                _ => Self::Block,
            },
            _ => Self::Block,
        }
    }
}

/// One static collider. `rotation` is row-major and maps local to world
/// (`world[i] = sum_j rotation[i*3+j] * local[j]`), as received CFrames are.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Collider {
    pub kind: ShapeKind,
    pub center: Vec3,
    pub rotation: [f64; 9],
    pub half: Vec3,
    pub minimum: Vec3,
    pub maximum: Vec3,
    /// A TrussPart: Humanoids climb it.
    pub climbable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RayHit {
    pub distance: f64,
    pub position: Vec3,
    pub normal: Vec3,
    pub collider: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Contact {
    /// World direction that pushes the sphere out of the collider.
    pub normal: Vec3,
    pub depth: f64,
    pub collider: u32,
}

const EPS: f64 = 1e-9;

fn dot(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn scale(a: Vec3, s: f64) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn length(a: Vec3) -> f64 {
    dot(a, a).sqrt()
}
fn normalize(a: Vec3) -> Vec3 {
    let l = length(a);
    if l > EPS { scale(a, 1.0 / l) } else { [0.0, 1.0, 0.0] }
}
fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

impl Collider {
    pub(crate) fn new(kind: ShapeKind, center: Vec3, rotation: [f64; 9], size: Vec3, climbable: bool) -> Option<Self> {
        if !center.iter().chain(rotation.iter()).chain(size.iter()).all(|v| v.is_finite())
            || size.iter().any(|v| *v <= 0.0)
        {
            return None;
        }
        Some(Self::from_half(kind, center, rotation, scale(size, 0.5), climbable))
    }

    /// The collider `new` makes for a size of twice `half` (no validation:
    /// `half` must come from a collider `new` made).
    pub(crate) fn from_half(kind: ShapeKind, center: Vec3, rotation: [f64; 9], half: Vec3, climbable: bool) -> Self {
        let extent: Vec3 = std::array::from_fn(|i| (0..3).map(|j| rotation[i * 3 + j].abs() * half[j]).sum());
        Self {
            kind,
            center,
            rotation,
            half,
            minimum: sub(center, extent),
            maximum: std::array::from_fn(|i| center[i] + extent[i]),
            climbable,
        }
    }

    /// An unrotated box (Terrain extent, tests, legacy surfaces).
    pub(crate) fn from_aabb(bounds: Aabb) -> Option<Self> {
        let size = std::array::from_fn(|i| bounds.maximum[i] - bounds.minimum[i]);
        let center = std::array::from_fn(|i| (bounds.maximum[i] + bounds.minimum[i]) / 2.0);
        Self::new(ShapeKind::Block, center, rove_client_core::physics::IDENTITY_ROTATION, size, false)
    }

    pub(crate) fn aabb(&self) -> Option<Aabb> {
        Aabb::new(self.minimum, self.maximum).ok()
    }

    fn to_local(&self, p: Vec3) -> Vec3 {
        let d = sub(p, self.center);
        let r = &self.rotation;
        [
            r[0] * d[0] + r[3] * d[1] + r[6] * d[2],
            r[1] * d[0] + r[4] * d[1] + r[7] * d[2],
            r[2] * d[0] + r[5] * d[1] + r[8] * d[2],
        ]
    }
    fn dir_to_local(&self, d: Vec3) -> Vec3 {
        let r = &self.rotation;
        [
            r[0] * d[0] + r[3] * d[1] + r[6] * d[2],
            r[1] * d[0] + r[4] * d[1] + r[7] * d[2],
            r[2] * d[0] + r[5] * d[1] + r[8] * d[2],
        ]
    }
    fn dir_to_world(&self, d: Vec3) -> Vec3 {
        let r = &self.rotation;
        [
            r[0] * d[0] + r[1] * d[1] + r[2] * d[2],
            r[3] * d[0] + r[4] * d[1] + r[5] * d[2],
            r[6] * d[0] + r[7] * d[1] + r[8] * d[2],
        ]
    }

    /// Local half-space planes `n . x <= d` of a polytope shape (unit normals).
    fn planes(&self) -> ([(Vec3, f64); 8], usize) {
        let [hx, hy, hz] = self.half;
        let mut out = [([0.0; 3], 0.0); 8];
        let base = [
            ([1.0, 0.0, 0.0], hx),
            ([-1.0, 0.0, 0.0], hx),
            ([0.0, 1.0, 0.0], hy),
            ([0.0, -1.0, 0.0], hy),
            ([0.0, 0.0, 1.0], hz),
            ([0.0, 0.0, -1.0], hz),
        ];
        out[..6].copy_from_slice(&base);
        let mut n = 6;
        match self.kind {
            ShapeKind::Wedge => {
                // y*hz - z*hy <= 0
                out[n] = (normalize([0.0, hz, -hy]), 0.0);
                n += 1;
            }
            ShapeKind::CornerWedge => {
                // y*hx - x*hy <= 0 and y*hz + z*hy <= 0
                out[n] = (normalize([-hy, hx, 0.0]), 0.0);
                out[n + 1] = (normalize([0.0, hz, hy]), 0.0);
                n += 2;
            }
            _ => {}
        }
        (out, n)
    }

    /// First hit of the ray `origin + t*dir` (unit `dir`) with `0 <= t <= max`.
    /// A ray starting inside the shape does not hit it (as Roblox raycasts).
    pub(crate) fn raycast(&self, origin: Vec3, dir: Vec3, max: f64) -> Option<(f64, Vec3)> {
        let o = self.to_local(origin);
        let d = self.dir_to_local(dir);
        let local = match self.kind {
            ShapeKind::Block | ShapeKind::Wedge | ShapeKind::CornerWedge => {
                let (planes, n) = self.planes();
                let mut t_in = f64::NEG_INFINITY;
                let mut t_out = f64::INFINITY;
                let mut normal = [0.0; 3];
                for &(pn, pd) in &planes[..n] {
                    let denom = dot(pn, d);
                    let dist = pd - dot(pn, o);
                    if denom.abs() < EPS {
                        if dist < 0.0 {
                            return None;
                        }
                        continue;
                    }
                    let t = dist / denom;
                    if denom < 0.0 {
                        if t > t_in {
                            t_in = t;
                            normal = pn;
                        }
                    } else if t < t_out {
                        t_out = t;
                    }
                    if t_in > t_out {
                        return None;
                    }
                }
                (t_in >= 0.0 && t_in <= max).then_some((t_in, normal))
            }
            ShapeKind::Ball => {
                let r = self.half[0].min(self.half[1]).min(self.half[2]);
                let b = dot(o, d);
                let c = dot(o, o) - r * r;
                if c < 0.0 {
                    return None;
                }
                let disc = b * b - c;
                if disc < 0.0 {
                    return None;
                }
                let t = -b - disc.sqrt();
                (t >= 0.0 && t <= max).then(|| (t, normalize([o[0] + d[0] * t, o[1] + d[1] * t, o[2] + d[2] * t])))
            }
            ShapeKind::Cylinder => {
                let r = self.half[1].min(self.half[2]);
                let hx = self.half[0];
                let inside = o[0].abs() <= hx && o[1] * o[1] + o[2] * o[2] <= r * r;
                if inside {
                    return None;
                }
                let mut best: Option<(f64, Vec3)> = None;
                // Side.
                let a = d[1] * d[1] + d[2] * d[2];
                if a > EPS {
                    let b = o[1] * d[1] + o[2] * d[2];
                    let c = o[1] * o[1] + o[2] * o[2] - r * r;
                    let disc = b * b - a * c;
                    if disc >= 0.0 {
                        let t = (-b - disc.sqrt()) / a;
                        let x = o[0] + d[0] * t;
                        if t >= 0.0 && x.abs() <= hx {
                            best = Some((t, normalize([0.0, o[1] + d[1] * t, o[2] + d[2] * t])));
                        }
                    }
                }
                // Caps.
                if d[0].abs() > EPS {
                    for sign in [1.0, -1.0] {
                        let t = (sign * hx - o[0]) / d[0];
                        let y = o[1] + d[1] * t;
                        let z = o[2] + d[2] * t;
                        if t >= 0.0 && y * y + z * z <= r * r && best.is_none_or(|(bt, _)| t < bt) && o[0] * sign > hx {
                            best = Some((t, [sign, 0.0, 0.0]));
                        }
                    }
                }
                best.filter(|(t, _)| *t <= max)
            }
        }?;
        Some((local.0, self.dir_to_world(local.1)))
    }

    /// Push-out of a sphere (world center, radius) from this shape, if they overlap.
    pub(crate) fn sphere_contact(&self, center: Vec3, radius: f64) -> Option<(Vec3, f64)> {
        let p = self.to_local(center);
        let (normal, depth) = match self.kind {
            ShapeKind::Ball => {
                let r = self.half[0].min(self.half[1]).min(self.half[2]);
                let l = length(p);
                let depth = r + radius - l;
                if depth <= 0.0 {
                    return None;
                }
                (if l > EPS { scale(p, 1.0 / l) } else { [0.0, 1.0, 0.0] }, depth)
            }
            ShapeKind::Cylinder => {
                let r = self.half[1].min(self.half[2]);
                let hx = self.half[0];
                let radial = (p[1] * p[1] + p[2] * p[2]).sqrt();
                let radial_dir = if radial > EPS { [0.0, p[1] / radial, p[2] / radial] } else { [0.0, 1.0, 0.0] };
                if p[0].abs() <= hx && radial <= r {
                    // Inside: leave through the nearer of the caps and the side.
                    let cap = hx - p[0].abs();
                    let side = r - radial;
                    if cap < side {
                        ([p[0].signum(), 0.0, 0.0], cap + radius)
                    } else {
                        (radial_dir, side + radius)
                    }
                } else {
                    let cx = p[0].clamp(-hx, hx);
                    let cr = radial.min(r);
                    let q = [cx, radial_dir[1] * cr, radial_dir[2] * cr];
                    let d = sub(p, q);
                    let l = length(d);
                    if l >= radius {
                        return None;
                    }
                    (if l > EPS { scale(d, 1.0 / l) } else { radial_dir }, radius - l)
                }
            }
            _ => {
                let (planes, n) = self.planes();
                let planes = &planes[..n];
                let mut max_sep = f64::NEG_INFINITY;
                let mut max_plane = 0;
                for (i, &(pn, pd)) in planes.iter().enumerate() {
                    let sep = dot(pn, p) - pd;
                    if sep > max_sep {
                        max_sep = sep;
                        max_plane = i;
                    }
                }
                if max_sep >= radius {
                    return None;
                }
                if max_sep <= 0.0 {
                    // Inside: the nearest face (redundant planes are never nearer).
                    (planes[max_plane].0, radius - max_sep)
                } else {
                    let q = closest_point_polytope(planes, p)?;
                    let d = sub(p, q);
                    let l = length(d);
                    if l >= radius {
                        return None;
                    }
                    (if l > EPS { scale(d, 1.0 / l) } else { planes[max_plane].0 }, radius - l)
                }
            }
        };
        Some((self.dir_to_world(normal), depth))
    }

    /// Whether a world point is inside the solid.
    pub(crate) fn contains(&self, point: Vec3) -> bool {
        let p = self.to_local(point);
        match self.kind {
            ShapeKind::Ball => length(p) <= self.half[0].min(self.half[1]).min(self.half[2]),
            ShapeKind::Cylinder => {
                let r = self.half[1].min(self.half[2]);
                p[0].abs() <= self.half[0] && p[1] * p[1] + p[2] * p[2] <= r * r
            }
            _ => {
                let (planes, n) = self.planes();
                planes[..n].iter().all(|&(pn, pd)| dot(pn, p) <= pd + 1e-9)
            }
        }
    }
}

/// The point of the convex region `{x : n.x <= d}` nearest to `p` (p outside),
/// from its faces, edges and vertices.
fn closest_point_polytope(planes: &[(Vec3, f64)], p: Vec3) -> Option<Vec3> {
    let feasible = |q: Vec3| planes.iter().all(|&(n, d)| dot(n, q) <= d + 1e-7);
    let mut best: Option<(f64, Vec3)> = None;
    let mut consider = |q: Vec3| {
        if q.iter().all(|v| v.is_finite()) && feasible(q) {
            let l = dot(sub(p, q), sub(p, q));
            if best.is_none_or(|(bl, _)| l < bl) {
                best = Some((l, q));
            }
        }
    };
    let n = planes.len();
    for i in 0..n {
        let (ni, di) = planes[i];
        let s = dot(ni, p) - di;
        if s > 0.0 {
            consider(sub(p, scale(ni, s)));
        }
    }
    for i in 0..n {
        for j in (i + 1)..n {
            let (ni, di) = planes[i];
            let (nj, dj) = planes[j];
            let dir = cross(ni, nj);
            let dd = dot(dir, dir);
            if dd < 1e-12 {
                continue;
            }
            // A point on both planes: x0 = ((di nj - dj ni) x dir) / |dir|^2 ... solved as below.
            let x0 = scale(
                cross(
                    [di * nj[0] - dj * ni[0], di * nj[1] - dj * ni[1], di * nj[2] - dj * ni[2]],
                    dir,
                ),
                -1.0 / dd,
            );
            let t = dot(sub(p, x0), dir) / dd;
            consider([x0[0] + dir[0] * t, x0[1] + dir[1] * t, x0[2] + dir[2] * t]);
            for k in (j + 1)..n {
                let (nk, dk) = planes[k];
                let det = dot(ni, cross(nj, nk));
                if det.abs() < 1e-12 {
                    continue;
                }
                let v = [
                    (di * cross(nj, nk)[0] + dj * cross(nk, ni)[0] + dk * cross(ni, nj)[0]) / det,
                    (di * cross(nj, nk)[1] + dj * cross(nk, ni)[1] + dk * cross(ni, nj)[1]) / det,
                    (di * cross(nj, nk)[2] + dj * cross(nk, ni)[2] + dk * cross(ni, nj)[2]) / det,
                ];
                consider(v);
            }
        }
    }
    best.map(|(_, q)| q)
}

const CELL: f64 = 16.0;
/// Colliders covering more cells than this go to the always-checked list.
const MAX_CELLS_PER_COLLIDER: i64 = 256;

/// Static colliders with a uniform XZ grid index.
///
/// The grid is stored flat: the occupied cells sorted by (x, z), each with the
/// start of its run in `cell_items` (collider indices, ascending in each cell).
/// That is 12 bytes a cell and 4 an entry, where a map of vectors was about
/// 90 bytes a cell (map slot, vector header, its own allocation).
#[derive(Debug, Default)]
pub(crate) struct CollisionWorld {
    colliders: Vec<Collider>,
    cell_keys: Vec<(i32, i32)>,
    /// `cell_starts[k]..cell_starts[k + 1]` is cell k's run; one longer than `cell_keys`.
    cell_starts: Vec<u32>,
    cell_items: Vec<u32>,
    large: Vec<u32>,
}

fn cell_of(v: f64) -> i64 {
    (v / CELL).floor().clamp(-1.0e9, 1.0e9) as i64
}

impl CollisionWorld {
    pub(crate) fn new(colliders: Vec<Collider>) -> Self {
        let mut world = Self { colliders, ..Self::default() };
        let mut entries: Vec<((i32, i32), u32)> = Vec::new();
        for (index, c) in world.colliders.iter().enumerate() {
            let (x0, x1, z0, z1) = (cell_of(c.minimum[0]), cell_of(c.maximum[0]), cell_of(c.minimum[2]), cell_of(c.maximum[2]));
            let count = (x1 - x0 + 1).saturating_mul(z1 - z0 + 1);
            if count > MAX_CELLS_PER_COLLIDER || x0 < i32::MIN as i64 || x1 > i32::MAX as i64 || z0 < i32::MIN as i64 || z1 > i32::MAX as i64 {
                world.large.push(index as u32);
                continue;
            }
            for x in x0..=x1 {
                for z in z0..=z1 {
                    entries.push(((x as i32, z as i32), index as u32));
                }
            }
        }
        // Stable order inside a cell is the collider order, as pushing did.
        entries.sort_unstable();
        world.cell_items.reserve_exact(entries.len());
        for (k, (cell, index)) in entries.iter().enumerate() {
            if k == 0 || entries[k - 1].0 != *cell {
                world.cell_keys.push(*cell);
                world.cell_starts.push(k as u32);
            }
            world.cell_items.push(*index);
        }
        world.cell_starts.push(entries.len() as u32);
        world.large.shrink_to_fit();
        world.cell_keys.shrink_to_fit();
        world.cell_starts.shrink_to_fit();
        world
    }

    pub(crate) fn from_aabbs(surfaces: &[Aabb]) -> Self {
        Self::new(surfaces.iter().filter_map(|s| Collider::from_aabb(*s)).collect())
    }

    pub(crate) fn len(&self) -> usize {
        self.colliders.len()
    }

    /// Axis-aligned bounds of every collider (for callers that only need boxes).
    pub(crate) fn aabbs(&self) -> Vec<Aabb> {
        self.colliders.iter().filter_map(Collider::aabb).collect()
    }

    /// The collider indices in cells `(x, z0..=z1)`, cell by cell.
    fn column(&self, x: i32, z0: i32, z1: i32) -> impl Iterator<Item = &[u32]> + '_ {
        let first = self.cell_keys.partition_point(|&key| key < (x, z0));
        self.cell_keys[first..].iter().enumerate()
            .take_while(move |(_, key)| **key <= (x, z1))
            .map(move |(k, _)| {
                let k = first + k;
                &self.cell_items[self.cell_starts[k] as usize..self.cell_starts[k + 1] as usize]
            })
    }

    /// Colliders whose bounds overlap the world box `[lo, hi]`, each once.
    pub(crate) fn query(&self, lo: Vec3, hi: Vec3, out: &mut Vec<u32>) {
        out.clear();
        let overlaps = |c: &Collider| (0..3).all(|i| c.maximum[i] >= lo[i] && c.minimum[i] <= hi[i]);
        for &i in &self.large {
            if overlaps(&self.colliders[i as usize]) {
                out.push(i);
            }
        }
        if !lo.iter().chain(hi.iter()).all(|v| v.is_finite()) {
            return;
        }
        let (x0, x1, z0, z1) = (cell_of(lo[0]), cell_of(hi[0]), cell_of(lo[2]), cell_of(hi[2]));
        if (x1 - x0 + 1).saturating_mul(z1 - z0 + 1) > 4096 {
            for (i, c) in self.colliders.iter().enumerate() {
                if overlaps(c) && !self.large.contains(&(i as u32)) {
                    out.push(i as u32);
                }
            }
            return;
        }
        let first_cell = out.len();
        // Cells beyond i32 hold nothing (such colliders are in `large`).
        let clamp = |v: i64| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let (z0c, z1c) = (clamp(z0), clamp(z1));
        for x in x0..=x1 {
            if x < i32::MIN as i64 || x > i32::MAX as i64 {
                continue;
            }
            for ids in self.column(x as i32, z0c, z1c) {
                for &i in ids {
                    if overlaps(&self.colliders[i as usize]) {
                        out.push(i);
                    }
                }
            }
        }
        if x1 > x0 || z1 > z0 {
            out[first_cell..].sort_unstable();
            let mut w = first_cell;
            for r in first_cell..out.len() {
                if r == first_cell || out[r] != out[w - 1] {
                    out[w] = out[r];
                    w += 1;
                }
            }
            out.truncate(w);
        }
    }

    /// Nearest hit along a ray (unit `dir`).
    pub(crate) fn raycast(&self, origin: Vec3, dir: Vec3, max: f64, scratch: &mut Vec<u32>) -> Option<RayHit> {
        let end = [origin[0] + dir[0] * max, origin[1] + dir[1] * max, origin[2] + dir[2] * max];
        let lo = std::array::from_fn(|i| origin[i].min(end[i]));
        let hi = std::array::from_fn(|i| origin[i].max(end[i]));
        self.query(lo, hi, scratch);
        let mut best: Option<RayHit> = None;
        for &i in scratch.iter() {
            let c = &self.colliders[i as usize];
            if let Some((t, normal)) = c.raycast(origin, dir, max) {
                if best.is_none_or(|b| t < b.distance) {
                    best = Some(RayHit {
                        distance: t,
                        position: [origin[0] + dir[0] * t, origin[1] + dir[1] * t, origin[2] + dir[2] * t],
                        normal,
                        collider: i,
                    });
                }
            }
        }
        best
    }

    /// The deepest contact of a sphere with any collider.
    pub(crate) fn sphere_contact(&self, center: Vec3, radius: f64, scratch: &mut Vec<u32>) -> Option<Contact> {
        let lo = [center[0] - radius, center[1] - radius, center[2] - radius];
        let hi = [center[0] + radius, center[1] + radius, center[2] + radius];
        self.query(lo, hi, scratch);
        let mut best: Option<Contact> = None;
        for &i in scratch.iter() {
            if let Some((normal, depth)) = self.colliders[i as usize].sphere_contact(center, radius) {
                if best.is_none_or(|b| depth > b.depth) {
                    best = Some(Contact { normal, depth, collider: i });
                }
            }
        }
        best
    }

    pub(crate) fn collider(&self, index: u32) -> &Collider {
        &self.colliders[index as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const I: [f64; 9] = [1., 0., 0., 0., 1., 0., 0., 0., 1.];

    fn down(world: &CollisionWorld, x: f64, z: f64) -> Option<f64> {
        let mut s = Vec::new();
        world.raycast([x, 600.0, z], [0.0, -1.0, 0.0], 200.0, &mut s).map(|h| h.position[1] - 500.0)
    }

    fn approx(a: Option<f64>, b: Option<f64>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-3,
            (None, None) => true,
            _ => false,
        }
    }

    /// The downward raycast grid of ~/luraph-agents/phys/rb/shapes.lua, as a real
    /// Roblox server returned it (x rows -1.6..1.6 / z columns, shape at y=500).
    #[test]
    fn primitive_shapes_match_roblox_raycasts() {
        let grid = |kind, size: Vec3| {
            let world = CollisionWorld::new(vec![Collider::new(kind, [0.0, 500.0, 0.0], I, size, false).unwrap()]);
            let mut rows = Vec::new();
            for ix in -2..=2 {
                for iz in -2..=2 {
                    rows.push(down(&world, ix as f64 / 2.5 * size[0] / 2.0, iz as f64 / 2.5 * size[2] / 2.0));
                }
            }
            rows
        };
        let parse = |text: &str| text.split(' ').map(|v| v.parse::<f64>().ok()).collect::<Vec<_>>();
        let cases = [
            (ShapeKind::Wedge, [4.0, 2.0, 6.0], "-0.800 -0.400 0.000 0.400 0.800 -0.800 -0.400 0.000 0.400 0.800 -0.800 -0.400 0.000 0.400 0.800 -0.800 -0.400 0.000 0.400 0.800 -0.800 -0.400 0.000 0.400 0.800"),
            (ShapeKind::CornerWedge, [4.0, 2.0, 6.0], "-0.800 -0.800 -0.800 -0.800 -0.800 -0.400 -0.400 -0.400 -0.400 -0.800 0.000 0.000 0.000 -0.400 -0.800 0.400 0.400 0.000 -0.400 -0.800 0.800 0.400 0.000 -0.400 -0.800"),
            (ShapeKind::Cylinder, [6.0, 4.0, 5.0], "- 1.732 2.000 1.732 - - 1.732 2.000 1.732 - - 1.732 2.000 1.732 - - 1.732 2.000 1.732 - - 1.732 2.000 1.732 -"),
            (ShapeKind::Ball, [6.0, 4.0, 5.0], "- - - - - - 1.249 1.600 1.249 - 0.000 1.732 2.000 1.732 0.000 - 1.249 1.600 1.249 - - - - - -"),
        ];
        for (kind, size, roblox) in cases {
            let ours = grid(kind, size);
            let expected = parse(roblox);
            for (i, (a, b)) in ours.iter().zip(&expected).enumerate() {
                // Roblox reports tangent hits (0.000) on the cylinder/ball rim; we may miss them.
                // Rays tangent to a ball or cylinder: Roblox reports some (0.000) and
                // misses others; ours may go either way there.
                let tangent = |v: &Option<f64>| v.is_none_or(|v| v.abs() < 1e-6);
                if matches!(kind, ShapeKind::Ball | ShapeKind::Cylinder) && tangent(a) && tangent(b) {
                    continue;
                }
                assert!(approx(*a, *b), "{kind:?} cell {i}: ours {a:?} roblox {b:?}");
            }
        }
        // Side rays at mid height (Roblox: wedge from -Z hits the slope at z=0, from +Z the back at 3).
        let wedge = CollisionWorld::new(vec![Collider::new(ShapeKind::Wedge, [0.0, 500.0, 0.0], I, [4.0, 2.0, 6.0], false).unwrap()]);
        let mut s = Vec::new();
        let hit = wedge.raycast([0.0, 500.0, -50.0], [0.0, 0.0, 1.0], 100.0, &mut s).unwrap();
        assert!((hit.position[2] - 0.0).abs() < 1e-9);
        assert!(hit.normal[1] > 0.0 && hit.normal[2] < 0.0);
        let hit = wedge.raycast([0.0, 500.4, 50.0], [0.0, 0.0, -1.0], 100.0, &mut s).unwrap();
        assert!((hit.position[2] - 3.0).abs() < 1e-9);
    }

    #[test]
    fn rotated_box_and_sphere_contacts() {
        // A box rotated 45 degrees about Y: its corner sticks out to x = 2*sqrt(2).
        let c = std::f64::consts::FRAC_1_SQRT_2;
        let rot = [c, 0.0, c, 0.0, 1.0, 0.0, -c, 0.0, c];
        let world = CollisionWorld::new(vec![Collider::new(ShapeKind::Block, [0.0, 0.0, 0.0], rot, [4.0, 4.0, 4.0], false).unwrap()]);
        let mut s = Vec::new();
        let hit = world.raycast([10.0, 0.0, 0.0], [-1.0, 0.0, 0.0], 20.0, &mut s).unwrap();
        assert!((hit.position[0] - 2.0 * 2f64.sqrt()).abs() < 1e-9);
        // The axis-aligned bound would say x=2.83 at z=2.5 too; the real box is not there.
        assert!(world.sphere_contact([2.6, 0.0, 2.6], 0.5, &mut s).is_none());
        let contact = world.sphere_contact([2.0, 0.0, 0.0], 1.0, &mut s).unwrap();
        assert!(contact.depth > 0.0 && contact.normal[0] > 0.5);
        // Beside the rotated box (inside its bounding box): no contact.
        assert!(world.sphere_contact([2.0, 2.3, 2.0], 0.5, &mut s).is_none());
        let contact = world.sphere_contact([0.0, 2.2, 0.0], 0.5, &mut s).unwrap();
        assert!((contact.depth - 0.3).abs() < 1e-9 && contact.normal[1] > 0.99);
    }

    #[test]
    fn wedge_contact_pushes_along_the_slope_normal() {
        let world = CollisionWorld::new(vec![Collider::new(ShapeKind::Wedge, [0.0, 0.0, 0.0], I, [4.0, 4.0, 4.0], false).unwrap()]);
        let mut s = Vec::new();
        // Point above the slope (slope is y = z), 0.3 from it.
        let n = normalize([0.0, 1.0, -1.0]);
        let p = [0.0, 0.0 + n[1] * 0.3, 0.0 + n[2] * 0.3];
        let contact = world.sphere_contact(p, 0.5, &mut s).unwrap();
        assert!((contact.depth - 0.2).abs() < 1e-6, "{contact:?}");
        assert!((dot(contact.normal, n) - 1.0).abs() < 1e-6);
        // Inside the solid near the back face.
        assert!(world.collider(0).contains([0.0, 0.0, 1.5]));
        assert!(!world.collider(0).contains([0.0, 1.5, 0.0]));
    }

    /// The flat grid finds exactly the colliders whose bounds overlap a box:
    /// checked against every collider on a seeded random scene of small,
    /// long and rotated parts, for small and wide query boxes.
    #[test]
    fn grid_queries_equal_a_full_scan() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let mut colliders = Vec::new();
        for i in 0..3000 {
            let (a, c, s) = (next() * 6.3, |v: f64| v.cos(), |v: f64| v.sin());
            let rot = if i % 3 == 0 { [c(a), 0., s(a), 0., 1., 0., -s(a), 0., c(a)] } else { I };
            let long = if i % 97 == 0 { 3000.0 } else if i % 13 == 0 { 120.0 } else { 6.0 };
            let size = [1.0 + next() * long, 1.0 + next() * 8.0, 1.0 + next() * 6.0];
            let center = [next() * 1600.0 - 800.0, next() * 100.0, next() * 1600.0 - 800.0];
            colliders.push(Collider::new(ShapeKind::Block, center, rot, size, false).unwrap());
        }
        let world = CollisionWorld::new(colliders.clone());
        let mut out = Vec::new();
        for q in 0..2000 {
            let half = if q % 10 == 0 { 300.0 } else { next() * 12.0 };
            let c = [next() * 1700.0 - 850.0, next() * 110.0, next() * 1700.0 - 850.0];
            let lo = [c[0] - half, c[1] - half, c[2] - half];
            let hi = [c[0] + half, c[1] + half, c[2] + half];
            world.query(lo, hi, &mut out);
            let mut got = out.clone();
            got.sort_unstable();
            let n = got.len();
            got.dedup();
            assert_eq!(n, got.len(), "query {q} returned an index twice");
            let expected: Vec<u32> = (0..colliders.len() as u32)
                .filter(|&i| { let k = &colliders[i as usize]; (0..3).all(|a| k.maximum[a] >= lo[a] && k.minimum[a] <= hi[a]) })
                .collect();
            assert_eq!(got, expected, "query {q}");
        }
    }

    #[test]
    fn grid_queries_find_only_nearby_colliders_and_large_parts() {
        let mut colliders = Vec::new();
        for i in 0..1000 {
            colliders.push(Collider::new(ShapeKind::Block, [i as f64 * 10.0, 0.0, 0.0], I, [2.0, 2.0, 2.0], false).unwrap());
        }
        colliders.push(Collider::new(ShapeKind::Block, [0.0, -10.0, 0.0], I, [20000.0, 2.0, 20000.0], false).unwrap());
        let world = CollisionWorld::new(colliders);
        let mut out = Vec::new();
        world.query([495.0, -20.0, -5.0], [515.0, 5.0, 5.0], &mut out);
        out.sort_unstable();
        assert_eq!(out, vec![50, 51, 1000]);
        world.query([495.0, 5.0, -5.0], [515.0, 6.0, 5.0], &mut out);
        assert!(out.is_empty());
    }
}
