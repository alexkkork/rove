//! Lighting from the place's `Lighting` service: the sun (or the moon at
//! night) with its colour through the day, Ambient and OutdoorAmbient,
//! ExposureCompensation, ColorShift_Top, fog (FogStart..FogEnd, or an
//! Atmosphere's haze), and the colours of the procedural sky.

use glam::Vec3;
use rove_scene_format::{Atmosphere, Lighting, Sky};

/// sRGB (0..1) to linear.
pub fn linear(c: [f32; 3]) -> Vec3 {
    let f = |v: f32| {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    Vec3::new(f(c[0]), f(c[1]), f(c[2]))
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Everything the shaders need about the light and the sky, in linear colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Environment {
    /// Toward the light that casts shadows (the sun, or the moon at night).
    pub light_dir: Vec3,
    pub light_color: Vec3,
    pub shadows: bool,
    pub ambient: Vec3,
    pub outdoor: Vec3,
    pub env_diffuse: f32,
    pub env_specular: f32,
    /// 0 none, 1 linear fog, 2 atmosphere.
    pub fog_mode: f32,
    pub fog_color: Vec3,
    pub fog_start: f32,
    pub fog_end: f32,
    pub density: f32,
    pub haze: f32,
    pub zenith: Vec3,
    pub horizon: Vec3,
    pub ground: Vec3,
    /// 0 night .. 1 day.
    pub day: f32,
    /// How much sunrise/sunset glow the sky has.
    pub sunset: f32,
    /// Toward the sun disc.
    pub sun_dir: Vec3,
    /// cos of the sun disc's radius (2.0 = no disc: CelestialBodiesShown off).
    pub sun_cos: f32,
    pub exposure: f32,
}

/// A sun direction for a ClockTime (hours), for when the stream doesn't send
/// one: up at noon, down at midnight, a little to the south.
pub fn sun_for_clock(hours: f32) -> Vec3 {
    let a = (hours / 24.0) * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
    Vec3::new(-a.cos(), a.sin(), 0.35).normalize()
}

pub fn environment(l: &Lighting, atmosphere: &Atmosphere, sky: &Sky) -> Environment {
    let mut sun = Vec3::from(l.sun_direction);
    if !sun.is_finite() || sun.length_squared() < 1e-6 {
        sun = sun_for_clock(l.clock_time);
    }
    let sun = sun.normalize();
    let e = sun.y;
    let day = smoothstep(-0.14, 0.14, e);
    let sunset = (1.0 - smoothstep(0.0, 0.32, e.abs())) * smoothstep(-0.25, 0.02, e);
    let brightness = l.brightness.clamp(0.0, 10.0);

    // The sun from a little below the horizon up; the moon (opposite it) at night.
    let (light_dir, mut light_color) = if e > -0.06 {
        let warm = Vec3::new(1.0, 0.56, 0.32);
        let white = Vec3::new(1.0, 0.97, 0.92);
        let tint = warm.lerp(white, smoothstep(0.0, 0.42, e));
        (sun, tint * brightness * 1.05 * smoothstep(-0.06, 0.1, e))
    } else {
        (-sun, Vec3::new(0.42, 0.5, 0.72) * brightness * 0.14 * smoothstep(-0.06, -0.2, e))
    };
    light_color *= Vec3::ONE + Vec3::from(l.color_shift_top).clamp(Vec3::ZERO, Vec3::ONE);

    let crate::sky::Colors { zenith, horizon, ground } = crate::sky::colors(day);

    let (fog_mode, fog_color) = if atmosphere.present {
        (2.0, linear(atmosphere.color))
    } else if l.fog_end < 99_999.0 && l.fog_end > l.fog_start {
        (1.0, linear(l.fog_color))
    } else {
        (0.0, linear(l.fog_color))
    };

    let sun_cos = crate::sky::sun_disc_cos(sky);

    Environment {
        light_dir,
        light_color,
        shadows: l.global_shadows,
        ambient: linear(l.ambient),
        outdoor: linear(l.outdoor_ambient) * (0.45 + 0.55 * day),
        env_diffuse: l.environment_diffuse_scale.clamp(0.0, 1.0),
        env_specular: l.environment_specular_scale.clamp(0.0, 1.0),
        fog_mode,
        fog_color,
        fog_start: l.fog_start,
        fog_end: l.fog_end,
        density: atmosphere.density.clamp(0.0, 1.0),
        haze: atmosphere.haze.clamp(0.0, 10.0),
        zenith,
        horizon,
        ground,
        day,
        sunset,
        sun_dir: sun,
        sun_cos,
        exposure: 2f32.powf(l.exposure_compensation.clamp(-3.0, 3.0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noon_is_bright_white_light_and_midnight_is_dim_moonlight() {
        let noon = Lighting { sun_direction: [0.2, 0.95, 0.1], ..Lighting::default() };
        let env = environment(&noon, &Atmosphere::default(), &Sky::default());
        assert!(env.day > 0.99 && env.light_dir.y > 0.9);
        assert!(env.light_color.x > 1.9 && env.light_color.z > 1.8, "{}", env.light_color);
        let midnight = Lighting { sun_direction: [0.1, -0.95, 0.2], ..Lighting::default() };
        let env = environment(&midnight, &Atmosphere::default(), &Sky::default());
        assert!(env.day < 0.01);
        assert!(env.light_dir.y > 0.9, "the moon is up: {}", env.light_dir);
        assert!(env.light_color.length() < 0.5);
        assert!(env.zenith.length() < 0.05);
    }

    #[test]
    fn sunsets_are_warm_and_fog_follows_lighting_or_the_atmosphere() {
        let dusk = Lighting { sun_direction: [0.97, 0.08, 0.2], ..Lighting::default() };
        let env = environment(&dusk, &Atmosphere::default(), &Sky::default());
        assert!(env.sunset > 0.5);
        assert!(env.light_color.x > env.light_color.z * 1.3, "{}", env.light_color);
        assert_eq!(env.fog_mode, 0.0);
        let foggy = Lighting { fog_start: 10.0, fog_end: 300.0, ..Lighting::default() };
        assert_eq!(environment(&foggy, &Atmosphere::default(), &Sky::default()).fog_mode, 1.0);
        let atm = Atmosphere { present: true, density: 0.4, color: [0.8, 0.7, 0.5], ..Atmosphere::default() };
        let env = environment(&foggy, &atm, &Sky::default());
        assert_eq!(env.fog_mode, 2.0);
        assert!((env.density - 0.4).abs() < 1e-6);
    }

    #[test]
    fn exposure_and_hidden_sun() {
        let l = Lighting { exposure_compensation: 1.0, ..Lighting::default() };
        let sky = Sky { present: true, celestial_bodies_shown: false, ..Sky::default() };
        let env = environment(&l, &Atmosphere::default(), &sky);
        assert!((env.exposure - 2.0).abs() < 1e-6);
        assert_eq!(env.sun_cos, 2.0);
        assert!((linear([1.0, 0.0, 0.5]) - Vec3::new(1.0, 0.0, 0.214)).abs().max_element() < 1e-3);
    }
}
