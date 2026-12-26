// Shared by every pass: the frame's uniforms, colour helpers, the sky.
// WebGL2-safe: one uniform buffer under 16 KiB, no storage buffers, no compute.

struct Frame {
    view_proj: mat4x4<f32>,
    inv_view_proj: mat4x4<f32>,
    light_proj: mat4x4<f32>,
    // xyz camera position, w seconds since the viewer started (animations)
    camera: vec4<f32>,
    // xyz toward the light that casts shadows (the sun, or the moon at night), w unused
    light_dir: vec4<f32>,
    // rgb irradiance of that light, w 1 = shadows on
    light_color: vec4<f32>,
    // rgb Lighting.Ambient (linear), w EnvironmentDiffuseScale
    ambient: vec4<f32>,
    // rgb Lighting.OutdoorAmbient (linear), w EnvironmentSpecularScale
    outdoor: vec4<f32>,
    // rgb fog colour (linear), w 0 none / 1 linear (FogStart..FogEnd) / 2 atmosphere
    fog_color: vec4<f32>,
    // x FogStart, y FogEnd, z atmosphere density, w atmosphere haze
    fog: vec4<f32>,
    // rgb sky overhead, w how much day it is (0 night .. 1 day)
    zenith: vec4<f32>,
    // rgb sky at the horizon, w sunset glow (0..1)
    horizon: vec4<f32>,
    // rgb below the horizon, w clouds on (1) / off (0)
    ground: vec4<f32>,
    // xyz toward the sun disc, w cos(disc radius)
    sun: vec4<f32>,
    // x exposure, y 1 = encode sRGB here (the target isn't an sRGB format), z 1/shadow map size, w shadow taps (0, 4 or 9)
    params: vec4<f32>,
    // xyz selection colour, w normal offset for shadow lookups (studs)
    highlight: vec4<f32>,
}

@group(0) @binding(0) var<uniform> frame: Frame;

fn to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

fn to_srgb(c: vec3<f32>) -> vec3<f32> {
    let x = clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
    let lo = x * 12.92;
    let hi = 1.055 * pow(x, vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(hi, lo, x <= vec3<f32>(0.0031308));
}

// ACES filmic curve (Narkowicz's fit): bright, a little contrast, like Roblox's tone mapping.
fn tonemap(c: vec3<f32>) -> vec3<f32> {
    let x = max(c * frame.params.x, vec3<f32>(0.0));
    return clamp((x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14), vec3<f32>(0.0), vec3<f32>(1.0));
}

// Linear scene colour -> what the target stores.
fn finish(c: vec3<f32>) -> vec3<f32> {
    let mapped = tonemap(c);
    if (frame.params.y > 0.5) {
        return to_srgb(mapped);
    }
    return mapped;
}

// Integer hash -> [0, 1). Stable on every backend (no sin()).
fn hash3(p: vec3<i32>) -> f32 {
    var h = (u32(p.x) * 73856093u) ^ (u32(p.y) * 19349663u) ^ (u32(p.z) * 83492791u);
    h = (h ^ (h >> 13u)) * 1274126177u;
    h = h ^ (h >> 16u);
    return f32(h & 0x00ffffffu) / 16777216.0;
}

fn noise3(p: vec3<f32>) -> f32 {
    let i = vec3<i32>(floor(p));
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = mix(hash3(i), hash3(i + vec3<i32>(1, 0, 0)), u.x);
    let b = mix(hash3(i + vec3<i32>(0, 1, 0)), hash3(i + vec3<i32>(1, 1, 0)), u.x);
    let c = mix(hash3(i + vec3<i32>(0, 0, 1)), hash3(i + vec3<i32>(1, 0, 1)), u.x);
    let d = mix(hash3(i + vec3<i32>(0, 1, 1)), hash3(i + vec3<i32>(1, 1, 1)), u.x);
    return mix(mix(a, b, u.y), mix(c, d, u.y), u.z);
}

// The sky's colour in a direction, without the sun disc or clouds (also what shiny parts reflect).
fn sky_color(dir: vec3<f32>) -> vec3<f32> {
    let up = dir.y;
    var c = mix(frame.horizon.rgb, frame.zenith.rgb, pow(clamp(up, 0.0, 1.0), 0.6));
    // Sunrise and sunset warm the sky around the sun, most at the horizon.
    let flat_sun = normalize(vec3<f32>(frame.sun.x, 0.0, frame.sun.z) + vec3<f32>(0.0001, 0.0, 0.0));
    let flat_dir = normalize(vec3<f32>(dir.x, 0.0, dir.z) + vec3<f32>(0.0, 0.0, 0.0001));
    let toward = max(dot(flat_dir, flat_sun), 0.0);
    let near_horizon = 1.0 - clamp(abs(up) * 3.0, 0.0, 1.0);
    c = c + vec3<f32>(1.0, 0.42, 0.16) * frame.horizon.w * pow(toward, 3.0) * near_horizon * 0.8;
    if (up < 0.0) {
        c = mix(c, frame.ground.rgb, clamp(-up * 5.0, 0.0, 1.0));
    }
    // Atmosphere haze tints the horizon.
    if (frame.fog_color.w > 1.5) {
        let haze = clamp(frame.fog.w * 0.15 + frame.fog.z * 0.6, 0.0, 0.9) * (1.0 - clamp(abs(up) * 2.5, 0.0, 1.0));
        c = mix(c, frame.fog_color.rgb, haze);
    }
    return c;
}

// Fog toward `fog_color` for a point `dist` studs away.
fn fog_amount(dist: f32) -> f32 {
    let mode = frame.fog_color.w;
    if (mode > 1.5) {
        return 1.0 - exp(-dist * frame.fog.z * 0.0045);
    }
    if (mode > 0.5) {
        return clamp((dist - frame.fog.x) / max(frame.fog.y - frame.fog.x, 0.001), 0.0, 1.0);
    }
    return 0.0;
}
