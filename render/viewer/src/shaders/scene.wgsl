// Parts, meshes and characters. Appended to common.wgsl.
//
// Every part is one instance: per-instance vertex attributes (WebGL2 has no
// storage buffers in the vertex stage), drawn in batches by mesh.

@group(0) @binding(1) var shadow_map: texture_depth_2d;
@group(0) @binding(2) var shadow_sampler: sampler_comparison;

const FLAG_SELECTED: u32 = 1u;
const FLAG_CAST_SHADOW: u32 = 2u;
const FLAG_TRUSS: u32 = 8u;

// Lighting classes (materials.rs `class`).
const CLASS_PLASTIC: u32 = 0u;
const CLASS_SMOOTH: u32 = 1u;
const CLASS_NEON: u32 = 2u;
const CLASS_GLASS: u32 = 3u;
const CLASS_METAL: u32 = 4u;
const CLASS_FORCEFIELD: u32 = 5u;
const CLASS_ICE: u32 = 6u;
const CLASS_ROUGH: u32 = 7u;

struct VertexIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    // the part's rotation (unit quaternion x, y, z, w)
    @location(2) rotation: vec4<f32>,
    // the part's position
    @location(3) origin: vec3<f32>,
    // mesh space -> part space: position * scale + offset (studs)
    @location(4) scale: vec3<f32>,
    @location(5) offset: vec3<f32>,
    // sRGB colour, alpha = opacity
    @location(6) color: vec4<f32>,
    // x lighting class, y Reflectance * 255, z flags, w surface pattern
    @location(7) params: vec4<u32>,
}

struct VertexOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) local: vec3<f32>,
    @location(3) local_normal: vec3<f32>,
    @location(4) color: vec4<f32>,
    @location(5) @interpolate(flat) params: vec4<u32>,
}

fn rotate(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let t = 2.0 * cross(q.xyz, v);
    return v + q.w * t + cross(q.xyz, t);
}

fn part_space(v: VertexIn) -> vec3<f32> {
    return v.position * v.scale + v.offset;
}

@vertex
fn vs_main(v: VertexIn) -> VertexOut {
    let local = part_space(v);
    let world = v.origin + rotate(v.rotation, local);
    // Normals go through the inverse scale (a flattened sphere's normals tilt).
    let s = select(v.scale, vec3<f32>(0.0001), abs(v.scale) < vec3<f32>(0.0001));
    let local_normal = normalize(v.normal / s);
    var out: VertexOut;
    out.clip = frame.view_proj * vec4<f32>(world, 1.0);
    out.world = world;
    out.normal = rotate(v.rotation, local_normal);
    out.local = local;
    out.local_normal = local_normal;
    out.color = v.color;
    out.params = v.params;
    return out;
}

@vertex
fn vs_shadow(v: VertexIn) -> @builtin(position) vec4<f32> {
    if ((v.params.z & FLAG_CAST_SHADOW) == 0u) {
        // Outside the clip volume: the triangle is dropped.
        return vec4<f32>(0.0, 0.0, -2.0, 1.0);
    }
    let world = v.origin + rotate(v.rotation, part_space(v));
    return frame.light_proj * vec4<f32>(world, 1.0);
}

// How much sun reaches this point (1 lit .. 0 shadowed), soft-edged (PCF).
fn shadow_at(world: vec3<f32>, n: vec3<f32>) -> f32 {
    let taps = frame.params.w;
    if (frame.light_color.w < 0.5 || taps < 0.5) {
        return 1.0;
    }
    let lp = frame.light_proj * vec4<f32>(world + n * frame.highlight.w, 1.0);
    let ndc = lp.xyz / lp.w;
    if (abs(ndc.x) > 1.0 || abs(ndc.y) > 1.0 || ndc.z > 1.0 || ndc.z < 0.0) {
        return 1.0;
    }
    let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    let depth = ndc.z - 0.0006;
    let texel = frame.params.z;
    var sum = 0.0;
    if (taps > 4.5) {
        for (var y = -1; y <= 1; y = y + 1) {
            for (var x = -1; x <= 1; x = x + 1) {
                sum = sum + textureSampleCompareLevel(shadow_map, shadow_sampler, uv + vec2<f32>(f32(x), f32(y)) * texel * 1.2, depth);
            }
        }
        sum = sum / 9.0;
    } else {
        sum = textureSampleCompareLevel(shadow_map, shadow_sampler, uv + vec2<f32>(-0.6, -0.6) * texel, depth)
            + textureSampleCompareLevel(shadow_map, shadow_sampler, uv + vec2<f32>(0.6, -0.6) * texel, depth)
            + textureSampleCompareLevel(shadow_map, shadow_sampler, uv + vec2<f32>(-0.6, 0.6) * texel, depth)
            + textureSampleCompareLevel(shadow_map, shadow_sampler, uv + vec2<f32>(0.6, 0.6) * texel, depth);
        sum = sum * 0.25;
    }
    // Fade out toward the edge of the shadowed area.
    let edge = max(abs(ndc.x), abs(ndc.y));
    return mix(sum, 1.0, smoothstep(0.82, 1.0, edge));
}

fn face_uv(p: vec3<f32>, n: vec3<f32>) -> vec2<f32> {
    let a = abs(n);
    if (a.y >= a.x && a.y >= a.z) {
        return p.xz;
    }
    if (a.x >= a.z) {
        return p.zy;
    }
    return p.xy;
}

struct Detail {
    tint: f32,
    rough: f32,
    glow: f32,
}

// Procedural surface detail for Roblox's named materials (no Roblox textures
// are shipped): a brightness multiplier, a roughness change and a glow.
fn detail(kind: u32, p: vec3<f32>, n: vec3<f32>) -> Detail {
    var d = Detail(1.0, 0.0, 0.0);
    let uv = face_uv(p, n);
    switch kind {
        case 1u: {
            // Plastic: a faint grain.
            d.tint = 0.975 + 0.05 * noise3(p * 3.0);
        }
        case 2u, 3u: {
            // Wood / WoodPlanks: rings along the part's X axis.
            let g = length(p.yz) * 1.6 + noise3(p * vec3<f32>(0.25, 1.5, 1.5)) * 2.0;
            d.tint = 0.84 + 0.16 * (0.5 + 0.5 * sin(g * 6.2832)) + 0.05 * (noise3(p * vec3<f32>(0.5, 6.0, 6.0)) - 0.5);
            if (kind == 3u) {
                let row = floor(uv.y / 1.0);
                let seam_v = fract(uv.y);
                let shift = hash3(vec3<i32>(i32(row), 7, 3)) * 4.0;
                let seam_u = fract((uv.x + shift) / 4.0);
                if (seam_v < 0.04 || seam_u < 0.008) {
                    d.tint = d.tint * 0.62;
                }
                d.tint = d.tint * (0.9 + 0.2 * hash3(vec3<i32>(i32(row), i32(floor((uv.x + shift) / 4.0)), 1)));
            }
        }
        case 4u: {
            // Brick: 2 x 1 studs, every other row shifted, lighter mortar.
            let row = floor(uv.y);
            let x = uv.x * 0.5 + 0.5 * (row - 2.0 * floor(row * 0.5));
            let fy = fract(uv.y);
            let fx = fract(x);
            if (fy < 0.09 || fx < 0.045) {
                d.tint = 1.22;
                d.rough = 0.2;
            } else {
                d.tint = 0.86 + 0.18 * hash3(vec3<i32>(i32(row), i32(floor(x)), 5)) + 0.06 * (noise3(p * 4.0) - 0.5);
            }
        }
        case 5u: {
            // Marble: veins.
            let s = abs(sin(p.x * 0.8 + p.y * 0.6 + p.z * 0.4 + noise3(p * 0.45) * 5.0));
            d.tint = 0.95 - 0.28 * pow(1.0 - s, 14.0) + 0.04 * noise3(p * 2.0);
        }
        case 6u: {
            // DiamondPlate: raised diamonds.
            let c = fract(uv * vec2<f32>(1.25, 0.625)) - 0.5;
            let r = abs(c.x * 2.0) + abs(c.y);
            d.tint = select(0.9, 1.12, r < 0.28);
        }
        case 7u: {
            // Cobblestone: irregular stones.
            let q = uv * 0.9;
            let row = floor(q.y);
            let x = q.x + hash3(vec3<i32>(i32(row), 11, 2)) * 0.7;
            let cell = vec3<i32>(i32(floor(x)), i32(row), 4);
            let f = vec2<f32>(fract(x), fract(q.y));
            let edge = min(min(f.x, 1.0 - f.x), min(f.y, 1.0 - f.y));
            d.tint = select(0.55, 0.78 + 0.32 * hash3(cell), edge > 0.07) + 0.06 * (noise3(p * 3.0) - 0.5);
        }
        case 8u: {
            // Grass / LeafyGrass.
            d.tint = 0.82 + 0.26 * noise3(p * 2.4) * (0.6 + 0.4 * noise3(p * 0.5));
        }
        case 9u: {
            // Fabric: a weave.
            let w = fract(uv * 6.0);
            let a = select(0.0, 1.0, w.x > 0.5);
            let b = select(0.0, 1.0, w.y > 0.5);
            d.tint = 0.9 + 0.1 * abs(a - b) + 0.05 * (noise3(p * 8.0) - 0.5);
        }
        case 10u: {
            // Rock, Granite, Slate, Basalt: coarse noise.
            d.tint = 0.76 + 0.3 * noise3(p * 1.1) + 0.12 * (noise3(p * 4.5) - 0.5);
        }
        case 11u: {
            // Concrete, Pavement, Asphalt, Limestone, Sandstone: fine speckle.
            d.tint = 0.9 + 0.12 * noise3(p * 2.5) + 0.08 * (noise3(p * 12.0) - 0.5);
        }
        case 12u: {
            // Sand, Snow, Salt, Ground, Mud.
            d.tint = 0.92 + 0.1 * noise3(p * 6.0);
        }
        case 13u: {
            // CorrodedMetal: rust patches.
            let r = smoothstep(0.48, 0.7, noise3(p * 0.9));
            d.tint = mix(1.0, 0.62, r);
            d.rough = r * 0.5;
        }
        case 14u: {
            // Foil: crinkles.
            d.tint = 0.84 + 0.32 * noise3(p * 3.5);
        }
        case 15u: {
            // CrackedLava: dark rock, glowing cracks.
            let c = 1.0 - smoothstep(0.0, 0.05, abs(noise3(p * 0.9) - 0.5));
            d.tint = 0.55 + 0.15 * noise3(p * 3.0);
            d.glow = c;
        }
        default: {}
    }
    return d;
}

@fragment
fn fs_main(in: VertexOut, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    let mat_class = in.params.x;
    let reflectance = f32(in.params.y) / 255.0;
    let flags = in.params.z;
    var n = normalize(in.normal);
    var ln = in.local_normal;
    if (!front) {
        n = -n;
        ln = -ln;
    }
    if ((flags & FLAG_TRUSS) != 0u) {
        // A truss is a lattice: keep the bars of each 2-stud cell.
        let c = fract(face_uv(in.local, ln) * 0.5);
        let edge = min(min(c.x, 1.0 - c.x), min(c.y, 1.0 - c.y));
        if (edge > 0.09 && abs(c.x - c.y) > 0.07) {
            discard;
        }
    }
    let to_cam = frame.camera.xyz - in.world;
    let dist = length(to_cam);
    let v = to_cam / max(dist, 0.0001);
    let d = detail(in.params.w, in.local, ln);
    var albedo = to_linear(in.color.rgb) * d.tint;
    var alpha = in.color.a;

    var rough = 0.62;
    var spec = 0.35;
    var metal = 0.0;
    var emissive = vec3<f32>(0.0);
    switch mat_class {
        case 1u: {
            rough = 0.38;
            spec = 0.55;
        }
        case 2u: {
            // Neon glows in its own colour and barely takes light.
            emissive = albedo * 2.6;
            albedo = albedo * 0.12;
            rough = 0.3;
            spec = 0.2;
        }
        case 3u: {
            rough = 0.05;
            spec = 1.0;
        }
        case 4u: {
            rough = 0.32;
            spec = 1.0;
            metal = 0.85;
        }
        case 6u: {
            rough = 0.12;
            spec = 0.8;
        }
        case 7u: {
            rough = 0.86;
            spec = 0.12;
        }
        default: {}
    }
    rough = clamp(rough + d.rough, 0.02, 1.0);
    emissive = emissive + vec3<f32>(1.0, 0.36, 0.06) * d.glow * 2.2;

    let l = frame.light_dir.xyz;
    let ndl = max(dot(n, l), 0.0);
    var shadow = 1.0;
    if (ndl > 0.0) {
        shadow = shadow_at(in.world, n);
    }
    let hemi = n.y * 0.5 + 0.5;
    let ambient = frame.ambient.rgb * 0.6 + frame.outdoor.rgb * mix(0.55, 1.0, hemi);
    let sky_light = mix(frame.horizon.rgb, frame.zenith.rgb, hemi) * frame.ambient.w * 0.3;
    let sun = frame.light_color.rgb * ndl * shadow;
    var color = albedo * (sun + ambient + sky_light) * (1.0 - metal * 0.9);

    // Highlight (normalised Blinn-Phong) and sky reflections.
    let ndv = max(dot(n, v), 0.0);
    let fresnel = pow(1.0 - ndv, 5.0);
    let h = normalize(l + v);
    let shininess = exp2(11.0 * (1.0 - rough) + 1.0);
    let f0 = mix(vec3<f32>(0.04 * spec), albedo, metal);
    let fr = f0 + (vec3<f32>(1.0) - f0) * fresnel * spec;
    let highlight = pow(max(dot(n, h), 0.0), shininess) * (shininess + 8.0) / 25.0;
    color = color + frame.light_color.rgb * fr * highlight * ndl * shadow;
    let mirror = clamp(reflectance + metal * 0.75 + fresnel * spec * 0.6, 0.0, 1.0) * frame.outdoor.w * (1.0 - rough * 0.85);
    color = mix(color, sky_color(reflect(-v, n)) * mix(vec3<f32>(1.0), albedo, metal), mirror * 0.6);
    color = color + emissive;

    if (mat_class == CLASS_GLASS) {
        // Glass gets more opaque at grazing angles and where it shines.
        alpha = clamp(alpha + fresnel * 0.55 + highlight * 0.02, 0.0, 1.0);
    }
    if (mat_class == CLASS_FORCEFIELD) {
        let t = frame.camera.w;
        let band = 0.5 + 0.5 * sin(in.local.y * 2.5 - t * 2.2 + noise3(in.local * 1.3) * 4.0);
        let rim = pow(1.0 - ndv, 2.0);
        color = to_linear(in.color.rgb) * (0.5 + 1.8 * rim + 0.6 * band);
        alpha = clamp((0.12 + 0.65 * rim + 0.18 * band) * max(in.color.a, 0.3) * 1.6, 0.0, 1.0);
    }
    if ((flags & FLAG_SELECTED) != 0u) {
        color = mix(color, frame.highlight.rgb, 0.22) + frame.highlight.rgb * 0.25 * pow(1.0 - ndv, 2.0);
    }
    color = mix(color, frame.fog_color.rgb, fog_amount(dist));
    return vec4<f32>(finish(color), alpha);
}

// The glow image (high quality): Neon and lava cracks in their colour, everything
// else black so walls still hide what glows behind them.
@fragment
fn fs_glow(in: VertexOut) -> @location(0) vec4<f32> {
    var glow = vec3<f32>(0.0);
    if (in.params.x == CLASS_NEON) {
        glow = to_linear(in.color.rgb);
    }
    if (in.params.w == 15u) {
        glow = vec3<f32>(1.0, 0.36, 0.06) * detail(15u, in.local, in.local_normal).glow;
    }
    glow = glow * (1.0 - fog_amount(length(frame.camera.xyz - in.world)));
    return vec4<f32>(glow, 1.0);
}
