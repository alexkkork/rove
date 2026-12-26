//! A Studio-like procedural sky: a gradient from the horizon to the zenith
//! that follows the time of day, sunrise/sunset glow toward the sun, the sun
//! disc and its glow, the moon and stars at night, soft clouds on high
//! quality, and haze at the horizon when the place has an Atmosphere.
//!
//! The drawing is `shaders/sky.wgsl` (and `sky_color` in `common.wgsl`, which
//! shiny parts reflect); this picks its colours. A place's own Sky textures
//! (SkyboxBk..Up) are not drawn yet: only meshes are fetched from Roblox.

use glam::Vec3;
use rove_scene_format::Sky;

/// The sky's colours (linear) for `day` (0 night .. 1 day).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colors {
    pub zenith: Vec3,
    pub horizon: Vec3,
    pub ground: Vec3,
}

pub fn colors(day: f32) -> Colors {
    let night = 1.0 - day.clamp(0.0, 1.0);
    Colors {
        zenith: Vec3::new(0.06, 0.22, 0.68).lerp(Vec3::new(0.004, 0.007, 0.022), night),
        horizon: Vec3::new(0.42, 0.6, 0.82).lerp(Vec3::new(0.016, 0.024, 0.05), night),
        // Below the horizon Roblox's default sky fades to a pale blue-grey, not a floor colour.
        ground: Vec3::new(0.3, 0.36, 0.44).lerp(Vec3::new(0.012, 0.014, 0.02), night),
    }
}

/// cos of the sun disc's radius for a place's Sky (2.0: no disc, when
/// CelestialBodiesShown is off). Roblox's SunAngularSize (default 21) is the
/// size of its sun sprite with the glow; the bright disc is about a tenth.
pub fn sun_disc_cos(sky: &Sky) -> f32 {
    if sky.present && !sky.celestial_bodies_shown {
        return 2.0;
    }
    let size = if sky.present && sky.sun_angular_size > 0.0 { sky.sun_angular_size } else { 21.0 };
    (size.clamp(1.0, 60.0) * 0.1).to_radians().cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_skies_are_blue_overhead_and_paler_at_the_horizon() {
        let day = colors(1.0);
        assert!(day.zenith.z > day.zenith.x * 5.0);
        assert!(day.horizon.x > day.zenith.x && day.horizon.length() > day.zenith.length() * 0.9);
        let night = colors(0.0);
        assert!(night.zenith.length() < 0.03);
        assert!(sun_disc_cos(&Sky::default()) < 1.0);
        assert_eq!(sun_disc_cos(&Sky { present: true, celestial_bodies_shown: false, ..Sky::default() }), 2.0);
    }
}
