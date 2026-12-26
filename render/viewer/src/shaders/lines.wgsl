// Overlay lines (the selection box). Appended to common.wgsl.

struct LineIn {
    @location(0) position: vec3<f32>,
    // sRGB colour and opacity
    @location(1) color: vec4<f32>,
}

struct LineOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec4<f32>,
}

@vertex
fn vs_line(v: LineIn) -> LineOut {
    var out: LineOut;
    out.clip = frame.view_proj * vec4<f32>(v.position, 1.0);
    out.color = v.color;
    return out;
}

@fragment
fn fs_line(in: LineOut) -> @location(0) vec4<f32> {
    var c = in.color.rgb;
    if (frame.params.y < 0.5) {
        // The target is an sRGB format: it wants linear values.
        c = to_linear(c);
    }
    return vec4<f32>(c, in.color.a);
}
