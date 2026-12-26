// Neon glow (high quality): blur the quarter-size glow image, then add it to the frame.
// Standalone (doesn't use common.wgsl's uniforms).

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var source_sampler: sampler;

struct PostOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_post(@builtin(vertex_index) index: u32) -> PostOut {
    var corners = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
    let xy = corners[index];
    var out: PostOut;
    out.clip = vec4<f32>(xy, 0.0, 1.0);
    out.uv = vec2<f32>(xy.x * 0.5 + 0.5, 0.5 - xy.y * 0.5);
    return out;
}

// A 9-tap Gaussian in 5 fetches (linear filtering does the in-between weights).
fn blur(uv: vec2<f32>, dir: vec2<f32>) -> vec4<f32> {
    let stride = dir / vec2<f32>(textureDimensions(source));
    var c = textureSampleLevel(source, source_sampler, uv, 0.0) * 0.2270270270;
    c = c + (textureSampleLevel(source, source_sampler, uv + stride * 1.3846153846, 0.0) + textureSampleLevel(source, source_sampler, uv - stride * 1.3846153846, 0.0)) * 0.3162162162;
    c = c + (textureSampleLevel(source, source_sampler, uv + stride * 3.2307692308, 0.0) + textureSampleLevel(source, source_sampler, uv - stride * 3.2307692308, 0.0)) * 0.0702702703;
    return c;
}

@fragment
fn fs_blur_h(in: PostOut) -> @location(0) vec4<f32> {
    return blur(in.uv, vec2<f32>(1.0, 0.0));
}

@fragment
fn fs_blur_v(in: PostOut) -> @location(0) vec4<f32> {
    return blur(in.uv, vec2<f32>(0.0, 1.0));
}

fn glow_at(uv: vec2<f32>) -> vec3<f32> {
    let g = textureSampleLevel(source, source_sampler, uv, 0.0).rgb * 1.6;
    return vec3<f32>(1.0) - exp(-g);
}

// Added onto a target the scene shaders already encoded as sRGB.
@fragment
fn fs_glow_add_srgb(in: PostOut) -> @location(0) vec4<f32> {
    let g = clamp(glow_at(in.uv), vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(pow(g, vec3<f32>(1.0 / 2.2)) * 0.55, 1.0);
}

// Added onto an sRGB-format target (it encodes on write).
@fragment
fn fs_glow_add_linear(in: PostOut) -> @location(0) vec4<f32> {
    return vec4<f32>(glow_at(in.uv) * 0.3, 1.0);
}
