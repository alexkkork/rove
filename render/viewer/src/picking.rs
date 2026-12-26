//! Clicking a part: a ray from the camera against every drawn part's box
//! (balls as spheres), on the CPU. The nearest hit is the part the explorer
//! selects.

use glam::{Quat, Vec3};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ray {
    pub origin: Vec3,
    /// A unit vector.
    pub dir: Vec3,
}

/// A part as picking sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Target {
    /// The stream's part id.
    pub id: u32,
    pub centre: Vec3,
    pub rotation: Quat,
    /// Half the part's size.
    pub half: Vec3,
    pub ball: bool,
    /// Blocks the camera (not a character's part, not see-through).
    pub solid: bool,
}

/// Distance along `ray` to an oriented box, if it hits (0 when the ray starts inside).
pub fn ray_box(ray: &Ray, centre: Vec3, rotation: Quat, half: Vec3) -> Option<f32> {
    let inv = rotation.conjugate();
    let o = inv * (ray.origin - centre);
    let d = inv * ray.dir;
    let mut near = f32::NEG_INFINITY;
    let mut far = f32::INFINITY;
    for k in 0..3 {
        let (ok, dk, hk) = (o[k], d[k], half[k].abs());
        if dk.abs() < 1e-9 {
            if ok.abs() > hk {
                return None;
            }
            continue;
        }
        let (mut t0, mut t1) = ((-hk - ok) / dk, (hk - ok) / dk);
        if t0 > t1 {
            std::mem::swap(&mut t0, &mut t1);
        }
        near = near.max(t0);
        far = far.min(t1);
        if near > far {
            return None;
        }
    }
    if far < 0.0 {
        return None;
    }
    Some(near.max(0.0))
}

/// Distance along `ray` to a sphere, if it hits.
pub fn ray_sphere(ray: &Ray, centre: Vec3, radius: f32) -> Option<f32> {
    let oc = ray.origin - centre;
    let b = oc.dot(ray.dir);
    let c = oc.length_squared() - radius * radius;
    let disc = b * b - c;
    if disc < 0.0 {
        return None;
    }
    let s = disc.sqrt();
    let (t0, t1) = (-b - s, -b + s);
    if t1 < 0.0 {
        return None;
    }
    Some(t0.max(0.0))
}

/// How far a camera can sit from `ray.origin` along `ray.dir` before a solid
/// target is in the way (parts the ray starts inside don't count).
pub fn clearance<'a>(ray: &Ray, targets: impl IntoIterator<Item = &'a Target>) -> Option<f32> {
    let mut best: Option<f32> = None;
    for t in targets {
        if !t.solid {
            continue;
        }
        let hit = if t.ball { ray_sphere(ray, t.centre, t.half.min_element()) } else { ray_box(ray, t.centre, t.rotation, t.half) };
        if let Some(d) = hit.filter(|d| *d > 1e-3) {
            if best.is_none_or(|b| d < b) {
                best = Some(d);
            }
        }
    }
    best
}

/// The nearest target the ray hits: its id and distance.
pub fn nearest<'a>(ray: &Ray, targets: impl IntoIterator<Item = &'a Target>) -> Option<(u32, f32)> {
    let mut best: Option<(u32, f32)> = None;
    for t in targets {
        let hit = if t.ball { ray_sphere(ray, t.centre, t.half.min_element()) } else { ray_box(ray, t.centre, t.rotation, t.half) };
        if let Some(d) = hit {
            if best.is_none_or(|(_, b)| d < b) {
                best = Some((t.id, d));
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn about(hit: Option<f32>, want: f32) -> bool {
        hit.is_some_and(|d| (d - want).abs() < 1e-4)
    }

    fn ray(o: [f32; 3], d: [f32; 3]) -> Ray {
        Ray { origin: Vec3::from(o), dir: Vec3::from(d).normalize() }
    }

    #[test]
    fn rays_hit_turned_boxes_and_miss_beside_them() {
        let r = ray([0.0, 0.0, 10.0], [0.0, 0.0, -1.0]);
        assert_eq!(ray_box(&r, Vec3::ZERO, Quat::IDENTITY, Vec3::splat(1.0)), Some(9.0));
        assert_eq!(ray_box(&r, Vec3::new(3.0, 0.0, 0.0), Quat::IDENTITY, Vec3::splat(1.0)), None);
        // A long thin box beside the ray reaches across it; turned upright above the ray, it does too.
        let thin = Vec3::new(5.0, 0.5, 0.5);
        let beside = Vec3::new(3.0, 0.0, 0.0);
        assert!(about(ray_box(&r, beside, Quat::IDENTITY, thin), 9.5));
        assert!(about(ray_box(&r, Vec3::new(0.0, 3.0, 0.0), Quat::from_rotation_z(std::f32::consts::FRAC_PI_2), thin), 9.5));
        assert_eq!(ray_box(&r, Vec3::new(0.0, 3.0, 0.0), Quat::IDENTITY, thin), None);
        // Behind the ray: no hit. Inside: distance 0.
        assert_eq!(ray_box(&r, Vec3::new(0.0, 0.0, 20.0), Quat::IDENTITY, Vec3::ONE), None);
        assert_eq!(ray_box(&r, Vec3::new(0.0, 0.0, 10.0), Quat::IDENTITY, Vec3::ONE), Some(0.0));
    }

    #[test]
    fn the_nearest_part_wins_and_balls_are_round() {
        let r = ray([0.0, 0.0, 10.0], [0.0, 0.0, -1.0]);
        let targets = [
            Target { id: 1, centre: Vec3::ZERO, rotation: Quat::IDENTITY, half: Vec3::ONE, ball: false, solid: true },
            Target { id: 2, centre: Vec3::new(0.0, 0.0, 4.0), rotation: Quat::IDENTITY, half: Vec3::ONE, ball: false, solid: false },
            Target { id: 3, centre: Vec3::new(0.0, 0.0, 30.0), rotation: Quat::IDENTITY, half: Vec3::ONE, ball: false, solid: true },
        ];
        assert_eq!(nearest(&r, &targets), Some((2, 5.0)));
        // A corner ray misses a ball that its box would catch.
        let corner = ray([0.95, 0.95, 10.0], [0.0, 0.0, -1.0]);
        let ball = [Target { id: 4, centre: Vec3::ZERO, rotation: Quat::IDENTITY, half: Vec3::ONE, ball: true, solid: true }];
        assert_eq!(nearest(&corner, &ball), None);
        assert!(nearest(&corner, &targets[..1]).is_some());
        // The camera's clearance skips see-through parts and the part it starts in.
        assert_eq!(clearance(&r, &targets), Some(9.0));
        let inside = ray([0.0, 0.0, 0.0], [0.0, 0.0, 1.0]);
        assert_eq!(clearance(&inside, &targets), Some(29.0));
    }
}
