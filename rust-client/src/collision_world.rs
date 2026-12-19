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
    /// Distance and outward normal for a sphere approaching an underside.
    /// The caller supplies a unit direction in the collider's rest frame.
    pub(crate) fn head_impact(&self, start: Vec3, dir: Vec3, radius: f64, limit: f64) -> Option<(f64, Vec3)> {
        self.sphere_impact(start, dir, radius, limit).filter(|(_, n)| n[1] < -1e-6)
    }

    pub(crate) fn sphere_impact(&self, start: Vec3, dir: Vec3, radius: f64, limit: f64) -> Option<(f64, Vec3)> {
        if self.kind == ShapeKind::Ball {
            return self.ball_impact(start, 0., dir, radius, limit).map(|(t, n, _)| (t, n));
        }
        if self.upright_cylinder() && radius > 0. {
            if dir[0] == 0. && dir[2] == 0. {
                return self.vertical_cylinder_impact(start, 0., dir[1], radius, limit).map(|(t, n, _)| (t, n));
            }
            if dir[1] == 0. {
                return self.horizontal_cylinder_impact(start, 0., dir, radius, limit).map(|(t, n, _)| (t, n));
            }
        }
        let mut t = 0.0;
        for _ in 0..20 {
            let position = std::array::from_fn(|k| start[k] + dir[k] * t);
            // Inflating by the remaining travel gives the surface gap.
            let probe = radius + (limit - t) + 1e-6;
            let (normal, depth) = self.sphere_contact(position, probe)?;
            let approach = -dot(dir, normal);
            if approach <= EPS { return None; }
            let gap = probe - depth - radius;
            if gap <= 1e-7 {
                return (t > 0.0 || gap >= -1e-6).then_some((t, normal));
            }
            // Convex shapes cannot be hit before the supporting plane.
            t += gap / approach;
            if t > limit { break; }
        }
        None
    }

    fn round_entry(o: Vec3, d: Vec3, r: f64, limit: f64) -> Option<(f64, Vec3)> {
        let a = dot(d, d);
        let b = dot(o, d);
        if a == 0. || b >= 0. { return None; }
        let offset = cross(o, d);
        let squared = a * r * r;
        let disc = squared - dot(offset, offset);
        // A tangent has no inward velocity. Allow for rounding in
        // the squared offset so sliding past a ball cannot snag.
        if disc <= 8. * f64::EPSILON * squared { return None; }
        let t = (-b - disc.sqrt()) / a;
        if t > limit || (t < 0. && length(o) < r - 1e-6) { return None; }
        let t = t.max(0.);
        let n = normalize(std::array::from_fn(|i| o[i] + d[i] * t));
        (dot(n, d) < -EPS).then_some((t, n))
    }

    fn upright_cylinder(&self) -> bool {
        self.kind == ShapeKind::Cylinder
            && self.rotation[0].abs() < EPS && self.rotation[6].abs() < EPS
            && self.rotation[3].abs() == 1.
    }

    // For straight jumps and falls the radial distance is constant. The
    // leading endpoint reaches either the flat cap or its rounded rim.
    fn vertical_cylinder_impact(&self, bottom: Vec3, height: f64, dy: f64, radius: f64, limit: f64)
        -> Option<(f64, Vec3, f64)>
    {
        if dy.abs() <= EPS { return None; }
        let x = bottom[0] - self.center[0];
        let z = bottom[2] - self.center[2];
        let radial = (x * x + z * z).sqrt();
        let gap = (radial - self.half[1].min(self.half[2])).max(0.);
        if gap >= radius { return None; }
        let reach = ((radius - gap) * (radius + gap)).sqrt();
        let (y, plane) = if dy > 0. {
            (bottom[1] + height, self.minimum[1] - reach)
        } else {
            (bottom[1], self.maximum[1] + reach)
        };
        let t = (plane - y) / dy;
        if t < -1e-6 || t > limit { return None; }
        let scale = if gap > 0. { gap / (radius * radial) } else { 0. };
        Some((t.max(0.), [x * scale, -dy.signum() * reach / radius, z * scale], y))
    }

    // Horizontal motion keeps the gap between the two vertical intervals
    // constant. At the rim only the remaining radial reach can hit the disk.
    fn horizontal_cylinder_impact(&self, bottom: Vec3, height: f64, dir: Vec3, radius: f64, limit: f64)
        -> Option<(f64, Vec3, f64)>
    {
        let y = self.center[1].clamp(bottom[1], bottom[1] + height);
        let gap = y - y.clamp(self.minimum[1], self.maximum[1]);
        if gap.abs() >= radius { return None; }
        let reach = (radius * radius - gap * gap).sqrt();
        let r = self.half[1].min(self.half[2]) + reach;
        let p = [bottom[0] - self.center[0], 0., bottom[2] - self.center[2]];
        let (t, n) = Self::round_entry(p, dir, r, limit)?;
        let normal = [n[0] * reach / radius, gap / radius, n[2] * reach / radius];
        Some((t, normal, y))
    }

    // Expand the ball by the moving radius. The closest axis point is
    // either on the vertical side or one of the two hemispherical ends.
    fn ball_impact(&self, bottom: Vec3, height: f64, dir: Vec3, radius: f64, limit: f64)
        -> Option<(f64, Vec3, f64)>
    {
        let r = radius + self.half[0].min(self.half[1]).min(self.half[2]);
        let p = sub(bottom, self.center);
        let entry = |o, d| Self::round_entry(o, d, r, limit);
        if height == 0. {
            return entry(p, dir).map(|(t, n)| (t, n, bottom[1]));
        }
        if let Some((t, n)) = entry([p[0], 0., p[2]], [dir[0], 0., dir[2]]) {
            let h = -(p[1] + dir[1] * t);
            if (0.0..=height).contains(&h) {
                return Some((t, n, bottom[1] + h));
            }
        }
        // Ignore the inward halves: they lie inside the swept side.
        if p[1].max(p[1] + dir[1] * limit) >= 0. {
            if let Some((t, n)) = entry(p, dir) {
                if n[1] >= 0. { return Some((t, n, bottom[1])); }
            }
        }
        if p[1].min(p[1] + dir[1] * limit) + height <= 0. {
            let (t, n) = entry([p[0], p[1] + height, p[2]], dir)?;
            if n[1] <= 0. { return Some((t, n, bottom[1] + height)); }
        }
        None
    }

    pub(crate) fn axis_contact(&self, mut p: Vec3, height: f64, radius: f64) -> Option<(Vec3, f64, f64)> {
        let probe = radius + height + 1e-6;
        let base = p[1];
        let (mut lo, mut hi) = (base, base + height);
        // Distance to a convex solid is convex along the capsule axis.
        // The vertical normal gives its derivative. A ball's closest
        // axis point is known directly; a flat face often takes one probe.
        p[1] = self.center[1].clamp(lo, hi);
        let mut contact = self.sphere_contact(p, probe)?;
        for iteration in 0..32 {
            let ny = contact.0[1];
            if ny.abs() < 1e-10 || self.kind == ShapeKind::Ball { break; }
            if ny > 0. { hi = p[1]; } else { lo = p[1]; }
            if hi - lo < 1e-9 { break; }
            p[1] = if iteration == 0 {
                if ny > 0. { lo } else { hi }
            } else {
                0.5 * (lo + hi)
            };
            contact = self.sphere_contact(p, probe)?;
        }
        let depth = contact.1 - (probe - radius);
        (depth > 0.).then_some((contact.0, depth, p[1]))
    }

    /// Cast a vertical capsule against a convex primitive. Return travel,
    /// outward normal and the initial height of the contacting axis point.
    pub(crate) fn capsule_impact(&self, bottom: Vec3, height: f64, dir: Vec3, radius: f64, limit: f64)
        -> Option<(f64, Vec3, f64)>
    {
        if self.kind == ShapeKind::Ball {
            return self.ball_impact(bottom, height, dir, radius, limit);
        }
        if self.upright_cylinder() && radius > 0. {
            if dir[0] == 0. && dir[2] == 0. {
                return self.vertical_cylinder_impact(bottom, height, dir[1], radius, limit);
            }
            if dir[1] == 0. {
                return self.horizontal_cylinder_impact(bottom, height, dir, radius, limit);
            }
        }
        let mut t = 0.;
        for _ in 0..20 {
            let p = std::array::from_fn(|i| bottom[i] + t * dir[i]);
            let probe = radius + (limit - t) + 1e-6;
            let (normal, depth, y) = self.axis_contact(p, height, probe)?;
            let approach = -dot(dir, normal);
            if approach <= EPS { return None; }
            let gap = probe - depth - radius;
            if gap <= 1e-7 {
                return (t > 0. || gap >= -1e-6).then_some((t, normal, y - t * dir[1]));
            }
            t += gap / approach;
            if t > limit { break; }
        }
        None
    }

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
        // Bound the physical shape, not the enclosing rotated Size box.
        if matches!(kind, ShapeKind::Wedge | ShapeKind::CornerWedge) {
            // Project the rectangular base and the upper edge (wedge)
            // or single upper vertex (corner wedge) onto each world axis.
            // Their union need not be symmetric about the part's pivot.
            let mut minimum = center;
            let mut maximum = center;
            for i in 0..3 {
                let x = rotation[3 * i] * half[0];
                let y = rotation[3 * i + 1] * half[1];
                let z = rotation[3 * i + 2] * half[2];
                let base = x.abs() + z.abs();
                let (top_min, top_max) = if kind == ShapeKind::Wedge {
                    (y + z - x.abs(), y + z + x.abs())
                } else {
                    (x + y - z, x + y - z)
                };
                minimum[i] += (-y - base).min(top_min);
                maximum[i] += (-y + base).max(top_max);
            }
            return Self { kind, center, rotation, half, minimum, maximum, climbable };
        }
        // A cylinder projects to its axial segment plus the projected disk.
        let extent: Vec3 = match kind {
            ShapeKind::Ball => [half[0].min(half[1]).min(half[2]); 3],
            ShapeKind::Cylinder => {
                let radius = half[1].min(half[2]);
                std::array::from_fn(|i| {
                    let row = i * 3;
                    let y = rotation[row + 1];
                    let z = rotation[row + 2];
                    rotation[row].abs() * half[0] + radius * (y * y + z * z).sqrt()
                })
            }
            _ => std::array::from_fn(|i| (0..3).map(|j| rotation[i * 3 + j].abs() * half[j]).sum()),
        };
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
                // Squaring the distance along a long ray can round away
                // the entire radius. Use the perpendicular offset instead.
                let a = dot(d, d);
                let offset = cross(o, d);
                let disc = a * r * r - dot(offset, offset);
                if disc < 0.0 || a == 0.0 {
                    return None;
                }
                let t = (-b - disc.sqrt()) / a;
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
                // a is squared speed, not speed. Even a shallow approach
                // can reach the wall before passing the far cap.
                if a > EPS * EPS {
                    let b = o[1] * d[1] + o[2] * d[2];
                    let offset = o[1] * d[2] - o[2] * d[1];
                    let disc = a * r * r - offset * offset;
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
const CELL_LIMIT: i32 = 1_000_000_000;
/// Colliders covering more cells than this go to the always-checked list.
const MAX_CELLS_PER_COLLIDER: i64 = 256;

/// Static colliders with a uniform XZ grid index.
///
/// The grid is stored flat: the occupied cells sorted by (x, z), each with the
/// start of its run in `cell_items` (collider indices, ascending in each cell).
/// Cell keys cost 2, 4 or 8 bytes, offsets 0 or 4 bytes and entries 4 bytes.
#[derive(Debug, Default)]
pub(crate) struct CollisionWorld {
    colliders: Vec<Collider>,
    cell_keys: Vec<(i32, i32)>,
    packed: Vec<u32>,
    /// Optional per-X boundaries when cheaper than repeated full-grid searches.
    columns: Vec<u32>,
    rows: Vec<u16>,
    base: (i32, i32),
    /// Nonzero for a row-major rectangle indexed directly by (x, z).
    depth: usize,
    /// Inclusive bounds of indexed parts only. Large parts are tested separately.
    grid_bounds: [i32; 4],
    /// Run boundaries, or just the end sentinel when every cell has one item.
    cell_starts: Vec<u32>,
    cell_items: Vec<u32>,
    large: Vec<u32>,
}

fn cell_of(v: f64) -> i64 {
    (v / CELL).floor().clamp(-f64::from(CELL_LIMIT), f64::from(CELL_LIMIT)) as i64
}

fn grid_span(c: &Collider) -> (i64, i64, i64, i64) {
    (cell_of(c.minimum[0]), cell_of(c.maximum[0]), cell_of(c.minimum[2]), cell_of(c.maximum[2]))
}

impl CollisionWorld {
    /// A small set already culled by a simulation's own broad phase. Keep
    /// the allocation for nearby queries without building another grid.
    pub(crate) fn local_set(&mut self) -> &mut Vec<Collider> {
        debug_assert!(self.cell_starts.is_empty() && self.large.is_empty());
        self.colliders.clear();
        &mut self.colliders
    }

    pub(crate) fn new(colliders: Vec<Collider>) -> Self {
        let mut world = Self { colliders, ..Self::default() };
        let (mut left, mut right, mut back, mut front) = (i64::MAX, i64::MIN, i64::MAX, i64::MIN);
        let mut total = 0usize;
        for (index, c) in world.colliders.iter().enumerate() {
            let (x0, x1, z0, z1) = grid_span(c);
            let count = (x1 - x0 + 1).saturating_mul(z1 - z0 + 1);
            if count > MAX_CELLS_PER_COLLIDER || x0 < i32::MIN as i64 || x1 > i32::MAX as i64 || z0 < i32::MIN as i64 || z1 > i32::MAX as i64 {
                world.large.push(index as u32);
                continue;
            }
            total += count as usize;
            left = left.min(x0);
            right = right.max(x1);
            back = back.min(z0);
            front = front.max(z1);
        }
        if total == 0 {
            world.large.shrink_to_fit();
            world.cell_starts.push(0);
            return world;
        }
        let area = (right - left + 1).saturating_mul(front - back + 1);
        world.grid_bounds = [left as i32, right as i32, back as i32, front as i32];
        // A compact scene can count directly into the final offsets.
        // Never allocate the bounding rectangle of a sparse world.
        world.large.shrink_to_fit();
        if total >= 128 && area <= total as i64 {
            world.build_dense(left, back, front - back + 1, area as usize);
        } else if right - left <= u16::MAX as i64 && front - back <= u16::MAX as i64 {
            // Pack relative cells above the collider ID. Numeric order is
            // exactly (x, z, id), with no truncation of world coordinates.
            world.base = (left as i32, back as i32);
            let width = (right - left + 1) as usize;
            world.build_sparse::<_, true>(total, width,
                |x, z, id| ((x - left) as u64) << 48 | ((z - back) as u64) << 32 | id as u64,
                |entry| (((left + (entry >> 48) as i64) as i32,
                    (back + (entry >> 32) as u16 as i64) as i32), entry as u32));
        } else {
            world.build_sparse::<_, false>(total, 0, |x, z, id| ((x as i32, z as i32), id), |entry| entry);
        }
        world
    }

    fn build_sparse<T: Ord + Copy, const PACKED: bool>(&mut self, total: usize, width: usize,
        pack: impl Fn(i64, i64, u32) -> T, unpack: impl Fn(T) -> ((i32, i32), u32)) {
        let mut entries = Vec::with_capacity(total);
        let mut large = self.large.iter().copied().peekable();
        for (index, c) in self.colliders.iter().enumerate() {
            if large.next_if_eq(&(index as u32)).is_some() { continue; }
            let (x0, x1, z0, z1) = grid_span(c);
            for x in x0..=x1 {
                for z in z0..=z1 {
                    entries.push(pack(x, z, index as u32));
                }
            }
        }
        // Stable order inside a cell is the collider order, as pushing did.
        entries.sort_unstable();
        self.cell_items.reserve_exact(total);
        // Count distinct cells only when columns could pay for themselves.
        // Write rows directly instead of holding two key formats at once.
        let by_column = PACKED && width + 1 <= total / 32 && {
            let cells = 1 + entries.windows(2).filter(|pair| unpack(pair[0]).0 != unpack(pair[1]).0).count();
            if width + 1 <= cells / 32 {
                self.columns.reserve_exact(width + 1);
                self.rows.reserve_exact(cells);
                true
            } else {
                false
            }
        };
        let mut last = None;
        for (k, entry) in entries.into_iter().enumerate() {
            let (cell, index) = unpack(entry);
            if last != Some(cell) {
                last = Some(cell);
                if by_column {
                    let x = (cell.0 - self.base.0) as usize;
                    if self.columns.len() <= x {
                        self.columns.resize(x + 1, self.rows.len() as u32);
                    }
                    self.rows.push((cell.1 - self.base.1) as u16);
                } else if PACKED {
                    self.packed.push(((cell.0 - self.base.0) as u32) << 16 | (cell.1 - self.base.1) as u32);
                } else {
                    self.cell_keys.push(cell);
                }
                if !self.cell_starts.is_empty() {
                    self.cell_starts.push(k as u32);
                }
            } else if self.cell_starts.is_empty() {
                // Until the first shared cell, offsets are the identity.
                // Avoid allocating and writing them for isolated parts.
                self.cell_starts.extend(0..k as u32);
            }
            self.cell_items.push(index);
        }
        self.cell_starts.push(total as u32);
        if by_column { self.columns.push(self.rows.len() as u32); }
        self.packed.shrink_to_fit();
        self.cell_keys.shrink_to_fit();
        self.cell_starts.shrink_to_fit();
    }

    fn build_dense(&mut self, left: i64, back: i64, depth: i64, area: usize) {
        let visit = |emit: &mut dyn FnMut(usize, u32)| {
            let mut large = self.large.iter().copied().peekable();
            for (index, c) in self.colliders.iter().enumerate() {
                if large.next_if_eq(&(index as u32)).is_some() { continue; }
                let (x0, x1, z0, z1) = grid_span(c);
                for x in x0..=x1 {
                    let base = (x - left) * depth - back;
                    for z in z0..=z1 {
                        emit((base + z) as usize, index as u32);
                    }
                }
            }
        };
        let starts = &mut self.cell_starts;
        starts.resize(area + 1, 0);
        visit(&mut |cell, _| starts[cell] += 1);
        let mut total = 0;
        let mut occupied = 0;
        for count in &mut starts[..area] {
            let n = *count;
            occupied += usize::from(n != 0);
            *count = total;
            total += n;
        }
        self.cell_items.resize(total as usize, 0);
        visit(&mut |cell, id| {
            self.cell_items[starts[cell] as usize] = id;
            starts[cell] += 1;
        });
        // Keep empty offsets only if they cost no more than explicit
        // coordinates. The write cursors already hold exclusive ends.
        // Very crowded cells spend most of their time filtering parts.
        // Keep the compact sorted path there instead of paying for a
        // rectangle to avoid searches over an already small key set.
        if area <= occupied * 3 && total as usize <= occupied * 64 {
            self.base = (left as i32, back as i32);
            self.depth = depth as usize;
            starts.copy_within(..area, 1);
            starts[0] = 0;
            return;
        }
        // Cursors now mark run ends. Compact occupied cells in place
        // while restoring starts and retaining insertion order per cell.
        let mut previous = 0;
        for i in 0..area {
            let end = starts[i];
            if end == previous { continue; }
            starts[self.cell_keys.len()] = previous;
            self.cell_keys.push(((left + i as i64 / depth) as i32, (back + i as i64 % depth) as i32));
            previous = end;
        }
        starts.truncate(self.cell_keys.len() + 1);
        starts[self.cell_keys.len()] = total;
        starts.shrink_to_fit();
        self.cell_keys.shrink_to_fit();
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
    fn column(&self, x: i32, z0: i32, z1: i32) -> impl Iterator<Item = (i32, &[u32])> + '_ {
        let first = self.cell_keys.partition_point(|&key| key < (x, z0));
        let single = self.cell_starts.len() == 1;
        self.cell_keys[first..].iter().enumerate()
            .take_while(move |(_, key)| **key <= (x, z1))
            .map(move |(k, &(_, z))| {
                let k = first + k;
                let ids = if single {
                    &self.cell_items[k..k + 1]
                } else {
                    &self.cell_items[self.cell_starts[k] as usize..self.cell_starts[k + 1] as usize]
                };
                (z, ids)
            })
    }

    fn packed_column(&self, x: i32, z0: i32, z1: i32, mut visit: impl FnMut(i32, &[u32])) {
        let single = self.cell_starts.len() == 1;
        let ids = |k: usize| if single {
            &self.cell_items[k..k + 1]
        } else {
            &self.cell_items[self.cell_starts[k] as usize..self.cell_starts[k + 1] as usize]
        };
        let dx = x - self.base.0;
        let low = (z0 - self.base.1).max(0);
        let high = (z1 - self.base.1).min(u16::MAX as i32);
        if dx as u32 > u16::MAX as u32 || low > high { return; }
        if !self.columns.is_empty() {
            let x = dx as usize;
            if x + 1 >= self.columns.len() { return; }
            let start = self.columns[x] as usize;
            let end = self.columns[x + 1] as usize;
            let first = start + self.rows[start..end].partition_point(|&z| z < low as u16);
            for (i, &z) in self.rows[first..end].iter().enumerate() {
                if z > high as u16 { break; }
                visit(self.base.1 + z as i32, ids(first + i));
            }
            return;
        }
        let prefix = (dx as u32) << 16;
        let first = self.packed.partition_point(|&key| key < (prefix | low as u32));
        for (i, &key) in self.packed[first..].iter().enumerate() {
            if key > (prefix | high as u32) { break; }
            visit(self.base.1 + key as u16 as i32, ids(first + i));
        }
    }

    fn direct_query(&self, lo: Vec3, hi: Vec3, cells: (i64, i64, i64, i64), out: &mut Vec<u32>) {
        let (x0, x1, z0, z1) = cells;
        let left = self.base.0 as i64;
        let back = self.base.1 as i64;
        let width = (self.cell_starts.len() - 1) / self.depth;
        let last_x = left + width as i64 - 1;
        let last_z = back + self.depth as i64 - 1;
        for x in x0.max(left)..=x1.min(last_x) {
            let start = (x - left) as usize * self.depth;
            for z in z0.max(back)..=z1.min(last_z) {
                let k = start + (z - back) as usize;
                let ids = &self.cell_items[self.cell_starts[k] as usize..self.cell_starts[k + 1] as usize];
                for &i in ids {
                    let c = &self.colliders[i as usize];
                    if (if x == x0 { c.maximum[0] >= lo[0] } else { c.minimum[0] >= x as f64 * CELL })
                        && (if z == z0 { c.maximum[2] >= lo[2] } else { c.minimum[2] >= z as f64 * CELL })
                        && (x != x1 || c.minimum[0] <= hi[0])
                        && (z != z1 || c.minimum[2] <= hi[2])
                        && c.minimum[1] <= hi[1] && c.maximum[1] >= lo[1]
                    {
                        out.push(i);
                    }
                }
            }
        }
    }

    /// Colliders whose bounds overlap the world box `[lo, hi]`, each once.
    pub(crate) fn query(&self, lo: Vec3, hi: Vec3, out: &mut Vec<u32>) {
        out.clear();
        // Unbounded axes are valid. Reject NaNs and inverted boxes
        // before computing cell counts (zero rows can mask a huge span).
        if !(lo[0] <= hi[0] && lo[1] <= hi[1] && lo[2] <= hi[2]) {
            return;
        }
        let overlaps = |c: &Collider| (0..3).all(|i| c.maximum[i] >= lo[i] && c.minimum[i] <= hi[i]);
        // An indexed world always has a trailing start offset, even if
        // every collider was large. Only local sets omit this sentinel.
        if self.cell_starts.is_empty() {
            for (i, c) in self.colliders.iter().enumerate() {
                if overlaps(c) {
                    out.push(i as u32);
                }
            }
            return;
        }
        for &i in &self.large {
            if overlaps(&self.colliders[i as usize]) {
                out.push(i);
            }
        }
        self.query_grid(lo, hi, out);
    }

    /// Append only indexed parts. Segmented rays test oversized parts once.
    fn query_grid(&self, lo: Vec3, hi: Vec3, out: &mut Vec<u32>) {
        let overlaps = |c: &Collider| (0..3).all(|i| c.maximum[i] >= lo[i] && c.minimum[i] <= hi[i]);
        let (mut x0, mut x1, mut z0, mut z1) = (cell_of(lo[0]), cell_of(hi[0]), cell_of(lo[2]), cell_of(hi[2]));
        let cells = (x1 - x0 + 1).saturating_mul(z1 - z0 + 1);
        let limit = 4096.min(self.colliders.len() as i64);
        if cells > limit {
            // A long ray leaving the scene may visit very few occupied
            // cells. Clip only oversized queries before falling back.
            let [left, right, back, front] = self.grid_bounds;
            x0 = x0.max(left as i64);
            x1 = x1.min(right as i64);
            z0 = z0.max(back as i64);
            z1 = z1.min(front as i64);
            if x0 > x1 || z0 > z1 || self.cell_items.is_empty() { return; }
        }
        if cells > limit && (x1 - x0 + 1).saturating_mul(z1 - z0 + 1) > limit {
            // Both lists are in insertion order. Skip the already emitted
            // large parts in a single pass, preserving tie-breaking order.
            let mut large = self.large.iter().copied().peekable();
            for (i, c) in self.colliders.iter().enumerate() {
                if large.next_if_eq(&(i as u32)).is_none() && overlaps(c) {
                    out.push(i as u32);
                }
            }
            return;
        }
        let first_cell = out.len();
        let (z0c, z1c) = (z0 as i32, z1 as i32);
        // Keep the two column loops specialized. Only emit a part in
        // the first cell shared by its bounds and the query rectangle.
        if self.depth != 0 {
            self.direct_query(lo, hi, (x0, x1, z0, z1), out);
        } else if self.packed.is_empty() && self.columns.is_empty() {
            for x in x0..=x1 {
                for (z, ids) in self.column(x as i32, z0c, z1c) {
                    for &i in ids {
                        let c = &self.colliders[i as usize];
                        // Beyond the first column/row, membership in this
                        // cell already guarantees overlap along that axis.
                        if (if x == x0 { c.maximum[0] >= lo[0] } else { c.minimum[0] >= x as f64 * CELL })
                            && (if z == z0c { c.maximum[2] >= lo[2] } else { c.minimum[2] >= z as f64 * CELL })
                            && c.minimum[0] <= hi[0] && c.minimum[2] <= hi[2]
                            && c.minimum[1] <= hi[1] && c.maximum[1] >= lo[1]
                        {
                            out.push(i);
                        }
                    }
                }
            }
        } else {
            for x in x0..=x1 {
                self.packed_column(x as i32, z0c, z1c, |z, ids| {
                    for &i in ids {
                        let c = &self.colliders[i as usize];
                        if (x == x0 || c.minimum[0] >= x as f64 * CELL)
                            && (z == z0c || c.minimum[2] >= z as f64 * CELL)
                            && overlaps(c)
                        {
                            out.push(i);
                        }
                    }
                });
            }
        }
        if x1 > x0 || z1 > z0 {
            out[first_cell..].sort_unstable();
        }
    }

    /// Whether a world point is inside any collider.
    pub(crate) fn point_inside(&self, point: Vec3, scratch: &mut Vec<u32>) -> bool {
        self.query(point, point, scratch);
        scratch.iter().any(|&i| self.colliders[i as usize].contains(point))
    }

    /// Nearest hit along a ray (unit `dir`).
    pub(crate) fn raycast(&self, origin: Vec3, dir: Vec3, max: f64, scratch: &mut Vec<u32>) -> Option<RayHit> {
        let end = [origin[0] + dir[0] * max, origin[1] + dir[1] * max, origin[2] + dir[2] * max];
        // A diagonal's bounding rectangle grows quadratically. Walk small
        // boxes in ray order, but always cast from the original origin:
        // starting inside a part must not create a hit at a segment edge.
        if self.cell_items.len() >= 512 {
            let pace = dir[0].abs().min(dir[2].abs());
            let budget = 256.min((self.colliders.len() - self.large.len()) / 32);
            if budget >= 3 && max.is_finite() && pace * max > 16. * CELL {
                let lo: Vec3 = std::array::from_fn(|i| origin[i].min(end[i]));
                let hi: Vec3 = std::array::from_fn(|i| origin[i].max(end[i]));
                let large = self.large.iter().copied().filter(|&id| {
                    let c = &self.colliders[id as usize];
                    (0..3).all(|i| c.maximum[i] >= lo[i] && c.minimum[i] <= hi[i])
                });
                let best = self.nearest(origin, dir, max, large, None);
                let mut stop = best.map_or(max, |h| h.distance);
                let mut start: f64 = 0.;
                scratch.clear();
                // Only the interval inside the indexed XZ rectangle needs
                // subdivision. Oversized parts outside it were tested above.
                // The extreme cells are open-ended because cell_of saturates.
                for (axis, pair) in [(0, 0), (2, 2)] {
                    let min = self.grid_bounds[pair];
                    let max = self.grid_bounds[pair + 1];
                    let low = if min == -CELL_LIMIT { f64::NEG_INFINITY } else { min as f64 * CELL };
                    let high = if max == CELL_LIMIT { f64::INFINITY } else { (max as f64 + 1.) * CELL };
                    let a = (low - origin[axis]) / dir[axis];
                    let b = (high - origin[axis]) / dir[axis];
                    start = start.max(a.min(b));
                    stop = stop.min(a.max(b));
                }
                if start > stop { return best; }
                let span = (stop - start) / CELL;
                let mut steps = ((span * pace / 8.).ceil() as usize).clamp(1, budget);
                // If even the small boxes would trigger full-grid scans,
                // do one instead of repeating it for every segment.
                let cells = |axis: usize| (span * dir[axis].abs() / steps as f64).ceil() + 1.;
                if cells(0) * cells(2) > self.colliders.len().min(4096) as f64 {
                    steps = 1;
                }
                let mut from: Vec3 = std::array::from_fn(|i| origin[i] + dir[i] * start);
                for step in 1..=steps {
                    let limit = if step == steps { stop } else { start + (stop - start) * (step as f64 / steps as f64) };
                    let to = std::array::from_fn(|i| origin[i] + dir[i] * limit);
                    scratch.clear();
                    self.query_grid(std::array::from_fn(|i| from[i].min(to[i])),
                        std::array::from_fn(|i| from[i].max(to[i])), scratch);
                    let hit = self.nearest(origin, dir, limit, scratch.iter().copied(), best);
                    if hit.is_some_and(|h| h.distance <= limit) {
                        return hit;
                    }
                    from = to;
                }
                return best;
            }
        }
        let lo = std::array::from_fn(|i| origin[i].min(end[i]));
        let hi = std::array::from_fn(|i| origin[i].max(end[i]));
        self.query(lo, hi, scratch);
        self.nearest(origin, dir, max, scratch.iter().copied(), None)
    }

    fn nearest(&self, origin: Vec3, dir: Vec3, max: f64, ids: impl Iterator<Item = u32>, mut best: Option<RayHit>) -> Option<RayHit> {
        for i in ids {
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

    /// First underside reached by a rising sphere. Position is the sphere
    /// center at impact. Side contacts are handled by the body solver.
    pub(crate) fn sweep_head(&self, start: Vec3, end: Vec3, radius: f64, scratch: &mut Vec<u32>) -> Option<RayHit> {
        let delta = sub(end, start);
        let mut limit = length(delta);
        if limit <= EPS {
            return None;
        }
        let dir = scale(delta, 1.0 / limit);
        let lo = std::array::from_fn(|i| start[i].min(end[i]) - radius);
        let hi = std::array::from_fn(|i| start[i].max(end[i]) + radius);
        self.query(lo, hi, scratch);
        let mut best = None;
        for &i in scratch.iter() {
            let shape = &self.colliders[i as usize];
            if let Some((t, normal)) = shape.head_impact(start, dir, radius, limit) {
                let position = std::array::from_fn(|k| start[k] + dir[k] * t);
                best = Some(RayHit { distance: t, position, normal, collider: i });
                limit = t;
            }
        }
        best
    }

    /// Follow the rising part of a jump, using fractions of the whole step.
    /// The displacement at t is linear*t + [0, bend*t², 0].
    pub(crate) fn jump_head(&self, start: Vec3, linear: Vec3, bend: f64, radius: f64, scratch: &mut Vec<u32>) -> Option<(f64, RayHit)> {
        let limit = if bend < 0. { (-linear[1] / (2. * bend)).min(1.) } else { 1. };
        self.sweep_arc(start, linear, bend, radius, limit, |n| n[1] < -1e-6, scratch)
    }

    /// A downward point probe following the same gravity as the root.
    pub(crate) fn falling_foot(&self, start: Vec3, linear: Vec3, bend: f64, slope: f64, scratch: &mut Vec<u32>) -> Option<(f64, RayHit)> {
        self.sweep_arc(start, linear, bend, 0., 1., |n| n[1] >= slope, scratch)
    }

    #[allow(clippy::too_many_arguments)]
    fn sweep_arc(&self, start: Vec3, linear: Vec3, bend: f64, radius: f64, mut limit: f64,
        accept: impl Fn(Vec3) -> bool, scratch: &mut Vec<u32>) -> Option<(f64, RayHit)> {
        let at = |t: f64| [
            start[0] + linear[0] * t,
            start[1] + (linear[1] + bend * t) * t,
            start[2] + linear[2] * t,
        ];
        let end = at(limit);
        self.query(
            std::array::from_fn(|i| start[i].min(end[i]) - radius),
            std::array::from_fn(|i| start[i].max(end[i]) + radius),
            scratch,
        );
        let mut best = None;
        for &i in scratch.iter() {
            let shape = &self.colliders[i as usize];
            if linear[0] == 0. && linear[2] == 0. && radius > 0. && shape.upright_cylinder() {
                // Convert the exact rise at contact back to jump time.
                let Some((rise, normal, _)) = shape.vertical_cylinder_impact(
                    start, 0., 1., radius, at(limit)[1] - start[1],
                ) else { continue };
                let speed = (linear[1] * linear[1] + 4. * bend * rise).max(0.).sqrt();
                if speed * -normal[1] > EPS && accept(normal) {
                    let t = 2. * rise / (linear[1] + speed);
                    if t <= limit {
                        limit = t;
                        best = Some((t, RayHit { position: at(t), normal, collider: i, distance: rise }));
                    }
                }
                continue;
            }
            let mut t = 0.;
            for _ in 0..20 {
                let position = at(t);
                // The arc is monotone on each axis, so the box
                // diagonal bounds the distance to any remaining contact.
                let probe = radius + length(sub(at(limit), position)) + 1e-6;
                let Some((normal, depth)) = shape.sphere_contact(position, probe) else { break };
                let gap = probe - depth - radius;
                let approach = -dot(linear, normal) - 2. * bend * t * normal[1];
                if gap <= 1e-7 {
                    if accept(normal) && approach > EPS && (t > 0. || gap >= -1e-6) {
                        limit = t;
                        best = Some((t, RayHit { position, normal, collider: i, distance: length(sub(position, start)) }));
                    }
                    break;
                }
                // Earliest crossing of the convex supporting plane.
                let disc = approach * approach - 4. * bend * normal[1] * gap;
                if disc < 0. { break; }
                let denom = approach + disc.sqrt();
                if denom <= EPS { break; }
                t += 2. * gap / denom;
                if t > limit { break; }
            }
        }
        best
    }

    /// One broad-phase query per body, including the spaces between the
    /// former sphere samples. Upright boxes need only one closest-point test.
    pub(crate) fn capsule_contact(&self, bottom: Vec3, top: f64, radius: f64, scratch: &mut Vec<u32>)
        -> Option<(Contact, f64)>
    {
        let lo = bottom.map(|x| x - radius);
        let hi = [bottom[0] + radius, top + radius, bottom[2] + radius];
        self.query(lo, hi, scratch);
        let mut best: Option<(Contact, f64)> = None;
        for &i in scratch.iter() {
            let shape = &self.colliders[i as usize];
            let hit = if shape.kind == ShapeKind::Block && shape.rotation[1] == 0. && shape.rotation[7] == 0. {
                let y = shape.center[1].clamp(bottom[1], top);
                shape.sphere_contact([bottom[0], y, bottom[2]], radius).map(|(n, d)| (n, d, y))
            } else {
                shape.axis_contact(bottom, top - bottom[1], radius)
            };
            if let Some((normal, depth, y)) = hit {
                if best.is_none_or(|(b, _)| depth > b.depth) {
                    best = Some((Contact { normal, depth, collider: i }, y));
                }
            }
        }
        best
    }

    /// The deepest contact of a sphere with any collider.
    #[allow(dead_code)]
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
    fn vertical_cylinder_sweeps_and_jump_arcs_resolve_cap_and_rim() {
        let rotation = [0., -1., 0., 1., 0., 0., 0., 0., 1.];
        let c = Collider::new(ShapeKind::Cylinder, [0.; 3], rotation, [2., 2., 4.], false).unwrap();
        for sign in [-1., 1.] {
            let dir = [0., -sign, 0.];
            let sweep = |x| c.capsule_impact([x, 9. * sign - 1., 0.], 2., dir, 0.75, 20.);
            assert_eq!(sweep(0.), Some((6.25, [0., sign, 0.], 8. * sign)));
            assert_eq!(sweep(1.75), None);
            assert_eq!(sweep(1.75000001), None);
            let (t, n, y) = sweep(1.45).unwrap();
            assert!((t - 6.4).abs() < 1e-10 && y == 8. * sign);
            assert!((n[0] - 0.6).abs() < 1e-10 && (n[1] - sign * 0.8).abs() < 1e-10);
            assert!(c.sphere_impact([1.45, y, 0.], dir, 0.75, 6.39).is_none());
        }
        let world = CollisionWorld::new(vec![c]);
        let jump = |x| world.jump_head([x, -8., 0.], [0., 16., 0.], -6.4, 0.75, &mut Vec::new());
        let (t, hit) = jump(1.45).unwrap();
        assert!((t - 0.5).abs() < 1e-10 && (hit.position[1] + 1.6).abs() < 1e-10);
        assert!(jump(1.75).is_none());
    }

    #[test]
    fn horizontal_cylinder_sweeps_use_side_and_rim_reach() {
        let right = [1., 0., 0.];
        for sign in [-1., 1.] {
            let rotation = [0., -sign, 0., sign, 0., 0., 0., 0., 1.];
            let c = Collider::new(ShapeKind::Cylinder, [0.; 3], rotation, [2., 2., 4.], false).unwrap();
            let sweep = |y, z| c.capsule_impact([-10., y, z], 2., right, 0.75, 20.);
            assert_eq!(sweep(-1., 1.75000001), None);
            assert_eq!(sweep(-1., 1.75), None);
            assert_eq!(sweep(-1., 0.), Some((8.25, [-1., 0., 0.], 0.)));
            assert_eq!(sweep(1.75, 0.), None);
            assert_eq!(sweep(-3.75, 0.), None);
            for side in [-1.0_f64, 1.] {
                let y = side * 1.45;
                let (t, n, axis) = sweep(y.min(y + side * 2.), 0.).unwrap();
                assert!((t - 8.4).abs() < 1e-10);
                assert!((axis - y).abs() < 1e-10);
                assert!((n[0] + 0.8).abs() < 1e-10 && (n[1] - side * 0.6).abs() < 1e-10);
                let start = [-10., y, 0.];
                assert!(c.sphere_impact(start, right, 0.75, 8.39).is_none());
                assert!(c.sphere_impact(start, right, 0.75, 8.41).is_some());
            }
        }
    }

    #[test]
    fn capsule_ball_sweeps_distinguish_grazes_and_select_the_exposed_end() {
        let ball = Collider::new(ShapeKind::Ball, [0.; 3], I, [2., 4., 6.], false).unwrap();
        let right = [1., 0., 0.];
        let side = |z| ball.capsule_impact([-10., -1., z], 2., right, 0.75, 20.);
        assert_eq!(side(1.75000001), None);
        assert_eq!(side(1.75), None);
        assert_eq!(ball.capsule_impact([-10., 1.05, 1.4], 2., right, 0.75, 20.), None);
        let z = 1.74999999;
        let (t, n, y) = side(z).unwrap();
        assert!((t - (10. - (1.75_f64.powi(2) - z*z).sqrt())).abs() < 1e-9);
        assert_eq!(y, 0.);
        assert!(n[0] < 0. && n[1] == 0.);
        for sign in [-1., 1.] {
            let start = [0., 6. * sign - 1., 0.];
            let dir = [0., -sign, 0.];
            assert_eq!(ball.capsule_impact(start, 2., dir, 0.75, 10.),
                Some((3.25, [0., sign, 0.], 5. * sign)));
            assert_eq!(ball.capsule_impact(start, 2., dir, 0.75, 3.), None);
            assert_eq!(ball.sphere_impact(start, dir, 0.75, 10.),
                Some((start[1].abs() - 1.75, [0., sign, 0.])));
        }
        assert_eq!(ball.capsule_impact([-1., -1., 0.], 2., right, 0.75, 10.), None);
        assert_eq!(ball.capsule_impact([1.75, -1., 0.], 2., right, 0.75, 10.), None);
    }

    #[test]
    fn capsule_finds_off_center_edge_of_a_tilted_box_during_vertical_motion() {
        let c = std::f64::consts::FRAC_1_SQRT_2;
        let rotation = [c, -c, 0., c, c, 0., 0., 0., 1.];
        let part = Collider::new(ShapeKind::Block, [3., 2., 0.], rotation, [0.2, 1., 2.], false).unwrap();
        // The leftmost edge is the local (-0.1, 0.5) corner.
        let (t, normal, y) = part.capsule_impact([0., 0., 0.], 2., [0.8, 0.6, 0.], 0.75, 5.).unwrap();
        assert!((0.8 * t + 0.75 - (3. - 0.6 * c)).abs() < 1e-6);
        assert!((y + 0.6 * t - (2. + 0.4 * c)).abs() < 1e-6);
        assert!((normal[0] + 1.).abs() < 1e-6);
        assert!(part.capsule_impact([0., 0., 1.76], 2., [0.8, 0.6, 0.], 0.75, 5.).is_none());
    }

    #[test]
    fn head_sweep_selects_nearest_approaching_surface() {
        let ball = |y| Collider::new(ShapeKind::Ball, [0., y, 0.], I, [2.; 3], false).unwrap();
        let world = CollisionWorld::new(vec![ball(7.), ball(-1.5), ball(4.)]);
        let mut s = Vec::new();
        let hit = world.sweep_head([0.; 3], [0., 10., 0.], 0.5, &mut s).unwrap();
        assert_eq!(hit.collider, 2);
        assert!((hit.distance - 2.5).abs() < 1e-7);
        assert!(world.sweep_head([1.51, 0., 0.], [1.51, 10., 0.], 0.5, &mut s).is_none());
    }

    #[test]
    fn jump_arc_finds_first_underside_before_returning_below_it() {
        let roof = |y| Collider::new(ShapeKind::Block, [1., y + 0.25, 0.], I, [4., 0.5, 4.], false).unwrap();
        let mut scratch = Vec::new();
        // y(t) = 4t(1-t), with peak 1 and sphere radius 0.5.
        let cast = |world: &CollisionWorld, scratch: &mut Vec<u32>| {
            world.jump_head([0.; 3], [2., 4., 0.], -4., 0.5, scratch)
        };
        let world = CollisionWorld::new(vec![roof(1.49), roof(1.25)]);
        let (time, hit) = cast(&world, &mut scratch).unwrap();
        assert_eq!(hit.collider, 1);
        assert!((time - 0.25).abs() < 1e-7);
        assert!(length(sub(hit.position, [0.5, 0.75, 0.])) < 1e-7);
        assert!(cast(&CollisionWorld::new(vec![roof(1.51)]), &mut scratch).is_none());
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
    fn queries_beyond_grid_edges_include_large_parts_and_unbounded_axes() {
        let part = |x, size| Collider::new(ShapeKind::Block, [x, 0., 0.], I, [size, 2., size], false).unwrap();
        let world = CollisionWorld::new(vec![part(-32., 4.), part(0., 4000.), part(32., 4.)]);
        let mut hits = Vec::new();
        world.query([100., -1., 0.], [1e12, 1., 0.], &mut hits);
        assert_eq!(hits, [1]);
        world.query([32., f64::NEG_INFINITY, 0.], [f64::INFINITY, f64::INFINITY, 0.], &mut hits);
        assert_eq!(hits, [1, 2]);
        world.query([f64::NEG_INFINITY; 3], [f64::INFINITY; 3], &mut hits);
        assert_eq!(hits, [1, 0, 2]);
        world.query([-1e12, 0., 1.], [1e12, 0., -1.], &mut hits);
        assert!(hits.is_empty());
    }

    #[test]
    fn sparse_columns_skip_gaps_and_preserve_shared_rows_at_coordinate_limits() {
        let part = |x: i32, z: i32| Collider::new(ShapeKind::Block,
            [x as f64 * CELL + 8., 0., z as f64 * CELL + 8.], I, [2.; 3], false).unwrap();
        let mut parts = Vec::new();
        for x in [-2, 1] {
            for z in -50..50 { parts.push(part(x, z)); }
        }
        parts.push(part(1, 65535 - 50));
        parts.push(parts[200]);
        let world = CollisionWorld::new(parts);
        assert!(world.packed.is_empty());
        assert_eq!(world.columns, [0, 100, 100, 100, 201]);
        assert_eq!(world.rows.len(), 201);
        let mut out = Vec::new();
        for (i, c) in world.colliders.iter().take(200).enumerate() {
            world.query(c.minimum, c.maximum, &mut out);
            assert_eq!(out, [i as u32]);
        }
        let far = world.collider(200).center;
        world.query(far, far, &mut out);
        assert_eq!(out, [200, 201]);
        world.query([-16., -1., -16.], [15., 1., 16.], &mut out);
        assert!(out.is_empty());
        world.query([-96., -1., -32.], [96., 1., 32.], &mut out);
        assert_eq!(out, [48, 49, 50, 51, 148, 149, 150, 151]);
    }

    #[test]
    fn segmented_rays_preserve_inside_exclusion_and_boundary_ties() {
        let block = |pos, size| Collider::new(ShapeKind::Block, pos, I, size, false).unwrap();
        let mut parts = vec![
            block([0.; 3], [600., 8., 600.]),
            block([129., 0., 129.], [2.; 3]),
            block([129., 0., 129.], [2.; 3]),
        ];
        parts.resize(1024, block([0., 50., 0.], [1.; 3]));
        let world = CollisionWorld::new(parts);
        let mut scratch = Vec::new();
        let dir = normalize([1., 0., 1.]);
        let hit = world.raycast([0.; 3], dir, 512. / dir[0], &mut scratch).unwrap();
        assert_eq!(hit.collider, 1);
        assert!((hit.position[0] - 128.).abs() < 1e-9);
        assert!(world.raycast([0.; 3], dir, 127. / dir[0], &mut scratch).is_none());
    }

    #[test]
    fn diagonal_rays_check_oversized_parts_once_and_keep_large_first_ties() {
        let block = |x, z, width| Collider::new(ShapeKind::Block,
            [x, 0., z], I, [width, 4., width], false).unwrap();
        let mut parts = Vec::new();
        for x in 0..64 {
            for z in 0..64 {
                parts.push(block(x as f64 * CELL + 8., z as f64 * CELL + 8., 4.));
            }
        }
        let large_id = parts.len() as u32;
        parts.push(block(206., 206., 400.));
        parts.resize(4500, block(0., 0., 4096.));
        let world = CollisionWorld::new(parts);
        let mut scratch = Vec::new();
        let dir = normalize([1., 0., 1.]);
        let tie = world.raycast([0.; 3], dir, 1500., &mut scratch).unwrap();
        assert_eq!(tie.collider, large_id);
        // From the other side the large block is farther away. Its hit
        // must not hide the closer indexed block in the first segment.
        let near = world.raycast([1024., 0., 1024.], scale(dir, -1.), 1500., &mut scratch).unwrap();
        assert_eq!(near.collider, 4095);
        let inside = world.raycast([10., 0., 10.], dir, 1500., &mut scratch).unwrap();
        assert_eq!(inside.collider, 65);
        assert!(scratch.capacity() <= 256, "scratch capacity {}", scratch.capacity());
    }

    #[test]
    fn tilted_wedge_bounds_match_transformed_vertices_and_keep_the_pivot() {
        let rotation = [0.8, -0.48, 0.36, 0.6, 0.64, -0.48, 0., 0.6, 0.8];
        let center = [-16., 7., 32.];
        for kind in [ShapeKind::Wedge, ShapeKind::CornerWedge] {
            let c = Collider::new(kind, center, rotation, [8., 24., 18.], false).unwrap();
            assert_eq!(c.center, center);
            let mut min = [f64::INFINITY; 3];
            let mut max = [f64::NEG_INFINITY; 3];
            for x in [-4., 4.] {
                for y in [-12., 12.] {
                    for z in [-9., 9.] {
                        if y > 0. && match kind {
                            ShapeKind::Wedge => z < 0.,
                            _ => x < 0. || z > 0.,
                        } { continue; }
                        let delta = c.dir_to_world([x, y, z]);
                        for i in 0..3 {
                            min[i] = min[i].min(center[i] + delta[i]);
                            max[i] = max[i].max(center[i] + delta[i]);
                        }
                    }
                }
            }
            for i in 0..3 {
                assert!((c.minimum[i] - min[i]).abs() < 1e-12);
                assert!((c.maximum[i] - max[i]).abs() < 1e-12);
            }
            let world = CollisionWorld::new(vec![c]);
            let mut scratch = Vec::new();
            for x in -18..=18 {
                for z in -18..=18 {
                    let origin = [center[0] + x as f64, 40., center[2] + z as f64];
                    let dir = [0., -1., 0.];
                    assert_eq!(world.raycast(origin, dir, 80., &mut scratch),
                        world.nearest(origin, dir, 80., 0..1, None));
                }
            }
        }
    }

    #[test]
    fn curved_grid_bounds_follow_physical_radius_and_rotated_axis() {
        let rot = [0.8, 0., 0.6, 0., 1., 0., -0.6, 0., 0.8];
        let ball = Collider::new(ShapeKind::Ball, [8.; 3], rot, [512., 4., 512.], false).unwrap();
        assert_eq!(ball.minimum, [6.; 3]);
        assert_eq!(ball.maximum, [10.; 3]);
        let cylinder = Collider::new(ShapeKind::Cylinder, [0.; 3], rot, [10., 4., 512.], false).unwrap();
        for (axis, extent) in [5.2, 2., 4.6].into_iter().enumerate() {
            assert!((cylinder.maximum[axis] - extent).abs() < 1e-12);
            assert!((cylinder.minimum[axis] + extent).abs() < 1e-12);
        }
        let world = CollisionWorld::new(vec![ball, cylinder]);
        assert!(world.large.is_empty());
        assert_eq!(world.cell_items.len(), 5);
        let mut scratch = Vec::new();
        for x in -12..=20 {
            for z in -12..=20 {
                let origin = [x as f64 * 0.5, 20., z as f64 * 0.5];
                let direction = [0., -1., 0.];
                let expected = world.nearest(origin, direction, 30., 0..2, None);
                assert_eq!(world.raycast(origin, direction, 30., &mut scratch), expected);
            }
        }
    }

    #[test]
    fn distant_curved_hits_preserve_radius_and_normal() {
        for kind in [ShapeKind::Ball, ShapeKind::Cylinder] {
            let shape = Collider::new(kind, [0.; 3], I, [2.; 3], false).unwrap();
            let dir = [0., 0., 1.];
            assert_eq!(shape.raycast([0., 1.01, -1e9], dir, 2e9), None);
            assert_eq!(shape.raycast([0., 0., -1e9], dir, 2e9),
                Some((1e9 - 1., [0., 0., -1.])));
            assert_eq!(shape.raycast([0., 0., -1e9], dir, 1e9 - 2.), None);
        }
    }

    #[test]
    fn shallow_rays_hit_cylinder_side_before_end_cap() {
        let shape = Collider::new(ShapeKind::Cylinder, [0.; 3], I, [200., 2., 2.], false).unwrap();
        let dir = normalize([1., -0.00002, 0.]);
        let start = [-100., 1.001, 0.];
        let (t, normal) = shape.raycast(start, dir, 200.).unwrap();
        assert!((t - 50. / dir[0]).abs() < 1e-8);
        assert_eq!(normal, [0., 1., 0.]);
        assert_eq!(shape.raycast(start, dir, 49.), None);
    }

    #[test]
    fn remote_diagonal_rays_only_search_the_crossed_grid_interval() {
        let mut parts = Vec::new();
        for x in -32..32 {
            for z in -32..32 {
                parts.push(Collider::new(ShapeKind::Block,
                    [x as f64 * CELL + 8., 0., z as f64 * CELL + 8.], I, [4.; 3], false).unwrap());
            }
        }
        parts.push(Collider::new(ShapeKind::Block, [2000., 0., 2000.], I, [400.; 3], false).unwrap());
        let world = CollisionWorld::new(parts);
        let mut scratch = Vec::new();
        for (origin, direction) in [
            ([-100000., 0., -100000.], [1., 0., 1.]),
            ([-100000., 0., -99992.], [1., 0., 1.]),
            ([100000., 0., 100000.], [-1., 0., -1.]),
            ([100000., 0., -100000.], [-1., 0., 1.]),
            ([-100000., 0., -98000.], [1., 0., 1.]),
        ] {
            let dir = normalize(direction);
            let expected = world.nearest(origin, dir, 300000., 0..world.len() as u32, None);
            assert_eq!(world.raycast(origin, dir, 300000., &mut scratch), expected);
            assert!(scratch.capacity() <= 256, "scratch capacity {}", scratch.capacity());
        }
    }

    #[test]
    fn long_diagonal_rays_bound_scratch_and_match_exhaustive_hits() {
        let mut parts = Vec::new();
        for x in -64..64 {
            for z in -64..64 {
                parts.push(Collider::new(ShapeKind::Block,
                    [x as f64 * CELL + 8., 0., z as f64 * CELL + 8.], I, [4.; 3], false).unwrap());
            }
        }
        let world = CollisionWorld::new(parts);
        let mut scratch = Vec::new();
        for (origin, direction) in [
            ([-1024., 0., -1024.], [1., 0., 1.]),
            ([1024., 0., 1024.], [-1., 0., -1.]),
            ([-1024., 0., -1016.], [1., 0., 1.]),
            ([-1024., 45., 1024.], [1., -0.03, -1.]),
        ] {
            let dir = normalize(direction);
            let expected = world.colliders.iter().enumerate().filter_map(|(i, c)| {
                c.raycast(origin, dir, 3000.).map(|(t, _)| (t, i as u32))
            }).min_by(|a,b| a.0.total_cmp(&b.0));
            let hit = world.raycast(origin, dir, 3000., &mut scratch);
            assert_eq!(hit.map(|h| (h.distance, h.collider)), expected);
            assert!(scratch.capacity() <= 512, "scratch capacity {}", scratch.capacity());
        }
    }

    #[test]
    fn sparse_singletons_need_no_offset_array_until_a_shared_cell() {
        let mut parts = (0..1000).map(|i| Collider::new(ShapeKind::Block,
            [i as f64 * 64. + 8., 0., 8.], I, [2.; 3], false).unwrap()).collect::<Vec<_>>();
        let world = CollisionWorld::new(parts.clone());
        assert_eq!(world.cell_starts, [1000]);
        let mut hits = Vec::new();
        let p = parts[999].center;
        world.query(p, p, &mut hits);
        assert_eq!(hits, [999]);
        parts.push(parts[998]);
        let shared = CollisionWorld::new(parts);
        let q = shared.collider(998).center;
        shared.query(q, q, &mut hits);
        assert_eq!(hits, [998, 1000]);
        shared.query(p, p, &mut hits);
        assert_eq!(hits, [999]);
    }

    #[test]
    fn sparse_grid_preserves_cells_across_packing_boundary() {
        for width in [65535, 65536, 1000000] {
            let origin = -500000;
            let part = |x: i32, z: i32| Collider::new(ShapeKind::Block,
                [x as f64 * CELL + 8., 0., z as f64 * CELL + 8.], I, [2.; 3], false).unwrap();
            let far = origin + width;
            let big = Collider::new(ShapeKind::Block, [0.; 3], I, [4096.; 3], false).unwrap();
            let world = CollisionWorld::new(vec![part(far, far), big, part(origin, far),
                part(far, origin), part(origin, origin), part(far, far)]);
            assert_eq!(world.large, [1]);
            if width == 65535 {
                assert_eq!(world.packed, [0, 65535, 0xffff0000, u32::MAX]);
            } else {
                assert_eq!(world.cell_keys, [(origin, origin), (origin, far), (far, origin), (far, far)]);
            }
            assert_eq!(world.cell_items, [4, 2, 3, 0, 5]);
            assert_eq!(world.cell_starts, [0, 1, 2, 3, 5]);
            let mut hits = Vec::new();
            let p = world.collider(0).center;
            world.query(p, p, &mut hits);
            assert_eq!(hits, [0, 5]);
        }
    }

    #[test]
    fn direct_grid_handles_empty_rows_and_queries_crossing_its_edges() {
        let mut parts = Vec::new();
        for x in -8..8 {
            for z in -8..8 {
                if x == 0 || z == 0 { continue; }
                parts.push(Collider::new(ShapeKind::Block,
                    [x as f64 * CELL + 8., 0., z as f64 * CELL + 8.], I, [2.; 3], false).unwrap());
            }
        }
        parts.extend_from_within(..);
        let world = CollisionWorld::new(parts);
        assert_eq!(world.depth, 16);
        assert!(world.cell_keys.is_empty());
        assert_eq!(world.cell_starts.len(), 257);
        let mut hits = Vec::new();
        for (lo, hi) in [(-150., -100.), (-8., 8.), (0., 64.), (114., 148.), (160., 240.)] {
            world.query([lo, -2., lo], [hi, 2., hi], &mut hits);
            let expected: Vec<_> = world.colliders.iter().enumerate()
                .filter(|(_, c)| [0, 2].iter().all(|&i| c.minimum[i] <= hi && c.maximum[i] >= lo))
                .map(|(i, _)| i as u32).collect();
            assert_eq!(hits, expected);
        }
    }

    #[test]
    fn dense_grid_preserves_empty_cells_negative_coordinates_and_large_order() {
        let a = Collider::new(ShapeKind::Block, [-24., 0., -24.], I, [8.; 3], false).unwrap();
        let b = Collider::new(ShapeKind::Block, [16., 0., 16.], I, [8.; 3], false).unwrap();
        let large = Collider::new(ShapeKind::Block, [0.; 3], I, [2000.; 3], false).unwrap();
        let mut parts = vec![a, large, b, large];
        parts.extend([a, b].into_iter().cycle().take(200));
        let world = CollisionWorld::new(parts);
        assert_eq!(world.cell_keys, [(-2,-2), (0,0), (0,1), (1,0), (1,1)]);
        assert_eq!(world.cell_starts, [0, 101, 202, 303, 404, 505]);
        let mut out = Vec::new();
        world.query([-32.; 3], [32.; 3], &mut out);
        assert_eq!(&out[..4], &[1, 3, 0, 2]);
        assert!(out[4..].iter().copied().eq(4..204));
        world.query([-8.; 3], [-8.; 3], &mut out);
        assert_eq!(out, [1, 3]);
    }

    #[test]
    fn wide_queries_keep_large_first_order_without_duplicate_scratch_entries() {
        let small = Collider::new(ShapeKind::Block, [0.; 3], I, [240., 2., 240.], false).unwrap();
        let large = Collider::new(ShapeKind::Block, [0.; 3], I, [400., 2., 400.], false).unwrap();
        let high = Collider::new(ShapeKind::Block, [0., 50., 0.], I, [400., 2., 400.], false).unwrap();
        let mut parts = vec![small, large, high, small, large, small];
        // Keep the 200-stud case on the grid and the 1000-stud one on
        // the full scan, with the same matching parts in both.
        parts.resize(800, Collider::new(ShapeKind::Block, [3000.; 3], I, [1.; 3], false).unwrap());
        let world = CollisionWorld::new(parts);
        let mut out = Vec::with_capacity(5);
        for half in [1000., 200., 10., 0.] {
            world.query([-half, -1., -half], [half, 1., half], &mut out);
            assert_eq!(out, [1, 4, 0, 3, 5]);
            assert_eq!(out.capacity(), 5, "half width {half}");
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
