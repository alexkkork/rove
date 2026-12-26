//! One directional shadow map for the sun: an orthographic view from the
//! light over a square around the camera's focus, snapped to whole texels so
//! shadow edges don't shimmer as the camera moves. Off on the lowest quality.

use glam::{Mat4, Vec3, Vec4};

/// How far the light's view reaches toward and past the focus (studs).
const DEPTH: f32 = 700.0;

/// The light's view-projection for a shadow map of `size` texels covering
/// `half` studs each side of `centre`, lit from `toward_light`.
pub fn light_matrix(centre: Vec3, toward_light: Vec3, half: f32, size: u32) -> Mat4 {
    let dir = toward_light.normalize_or(Vec3::Y);
    let up = if dir.y.abs() > 0.99 { Vec3::Z } else { Vec3::Y };
    // A fixed basis for this light direction, so snapping is stable.
    let right = up.cross(dir).normalize();
    let up = dir.cross(right);
    let texel = 2.0 * half / size.max(1) as f32;
    let snap = |v: f32| (v / texel).round() * texel;
    let snapped = right * snap(centre.dot(right)) + up * snap(centre.dot(up)) + dir * centre.dot(dir);
    let view = Mat4::look_to_rh(snapped + dir * DEPTH, -dir, up);
    let proj = Mat4::orthographic_rh(-half, half, -half, half, 0.0, DEPTH * 2.0);
    proj * view
}

/// The world size of one shadow texel (for the normal offset that hides acne).
pub fn texel_studs(half: f32, size: u32) -> f32 {
    2.0 * half / size.max(1) as f32
}

/// Where a world point lands in the shadow map: (u, v, depth), u and v in 0..1.
pub fn project(m: &Mat4, p: Vec3) -> Vec3 {
    let c = *m * Vec4::new(p.x, p.y, p.z, 1.0);
    let ndc = c.truncate() / c.w;
    Vec3::new(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5, ndc.z)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_focus_lands_in_the_middle_and_nearer_the_light_is_shallower() {
        let sun = Vec3::new(0.3, 0.8, 0.2).normalize();
        let m = light_matrix(Vec3::new(10.0, 2.0, -5.0), sun, 100.0, 2048);
        let c = project(&m, Vec3::new(10.0, 2.0, -5.0));
        assert!((c.x - 0.5).abs() < 0.01 && (c.y - 0.5).abs() < 0.01, "{c}");
        assert!(c.z > 0.0 && c.z < 1.0);
        let above = project(&m, Vec3::new(10.0, 2.0, -5.0) + sun * 50.0);
        assert!(above.z < c.z, "closer to the light has smaller depth");
        // A point 90 studs off to the side is still on the map; 150 is not.
        let right = Vec3::Y.cross(sun).normalize();
        let edge = project(&m, Vec3::new(10.0, 2.0, -5.0) + right * 90.0);
        assert!(edge.x > 0.9 && edge.x <= 1.0, "{edge}");
        let off = project(&m, Vec3::new(10.0, 2.0, -5.0) + right * 150.0);
        assert!(off.x > 1.0);
    }

    #[test]
    fn small_camera_moves_keep_texels_in_place() {
        let sun = Vec3::new(0.3, 0.8, 0.2).normalize();
        let a = light_matrix(Vec3::new(0.0, 0.0, 0.0), sun, 100.0, 1024);
        let b = light_matrix(Vec3::new(0.01, 0.0, 0.0), sun, 100.0, 1024);
        // Under one texel of movement: points land on the same texels.
        let p = Vec3::new(3.0, 1.0, 2.0);
        let (pa, pb) = (project(&a, p), project(&b, p));
        assert!((pa.x - pb.x).abs() < 1e-6 && (pa.y - pb.y).abs() < 1e-6, "{pa} {pb}");
        assert!(texel_studs(100.0, 1024) > 0.19 && texel_studs(100.0, 1024) < 0.2);
    }
}
