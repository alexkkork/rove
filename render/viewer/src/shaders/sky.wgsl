// The sky: one triangle over the whole screen at the far plane (reverse Z: depth 0),
// drawn after the opaque parts so it only fills what they left. Appended to common.wgsl.

struct SkyOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) ndc: vec2<f32>,
}

@vertex
fn vs_sky(@builtin(vertex_index) index: u32) -> SkyOut {
    var corners = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
    let xy = corners[index];
    var out: SkyOut;
    out.clip = vec4<f32>(xy, 0.0, 1.0);
    out.ndc = xy;
    return out;
}

@fragment
fn fs_sky(in: SkyOut) -> @location(0) vec4<f32> {
    let p = frame.inv_view_proj * vec4<f32>(in.ndc, 0.5, 1.0);
    let dir = normalize(p.xyz / p.w - frame.camera.xyz);
    var c = sky_color(dir);
    let day = frame.zenith.w;
    let above = smoothstep(-0.03, 0.03, dir.y);

    // The sun disc and its glow; the moon opposite it at night.
    let cos_sun = dot(dir, frame.sun.xyz);
    let disc = smoothstep(frame.sun.w - 0.00012, frame.sun.w + 0.00004, cos_sun);
    let glow = pow(max(cos_sun, 0.0), 420.0) * 1.3 + pow(max(cos_sun, 0.0), 22.0) * 0.1;
    c = c + (vec3<f32>(16.0, 14.5, 12.0) * disc + vec3<f32>(1.0, 0.82, 0.58) * glow) * above * clamp(day * 1.4, 0.1, 1.0);
    let cos_moon = dot(dir, -frame.sun.xyz);
    let moon = smoothstep(frame.sun.w - 0.00008, frame.sun.w + 0.00003, cos_moon);
    c = c + vec3<f32>(1.1, 1.12, 1.2) * moon * above * (1.0 - day);

    // Stars at night.
    if (day < 0.65 && dir.y > 0.0) {
        let q = dir * 160.0;
        let f = fract(q) - vec3<f32>(0.5);
        let star = step(0.9975, hash3(vec3<i32>(floor(q)))) * (1.0 - smoothstep(0.08, 0.32, length(f)));
        c = c + vec3<f32>(star * (0.65 - day) * 2.0);
    }

    // Soft clouds (high quality).
    if (frame.ground.w > 0.5 && dir.y > 0.005) {
        let uv = dir.xz / (dir.y + 0.1) * 1.4 + vec2<f32>(frame.camera.w * 0.004, frame.camera.w * 0.0016);
        let n = noise3(vec3<f32>(uv, 0.0)) * 0.55 + noise3(vec3<f32>(uv * 2.3, 1.7)) * 0.3 + noise3(vec3<f32>(uv * 5.1, 3.1)) * 0.15;
        let cover = smoothstep(0.5, 0.78, n) * smoothstep(0.005, 0.22, dir.y);
        let lit = mix(vec3<f32>(0.32, 0.34, 0.4), vec3<f32>(1.0, 0.99, 0.97), day) * (0.78 + 0.32 * n);
        c = mix(c, lit * mix(0.08, 1.0, day), cover * 0.82);
    }
    return vec4<f32>(finish(c), 1.0);
}
