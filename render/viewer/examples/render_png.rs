//! One frame of a recorded scene stream to a PNG, drawn natively (Vulkan,
//! Metal, DX12 or GL; lavapipe works: VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json).
//!
//! ```text
//! cargo run --release --features native --example render_png -- <recording.jsonl | synthetic:showcase|sunset|city> <out.png>
//!     [--t SECONDS]           the moment to draw (default: the end of the recording)
//!     [--size 1280x720]
//!     [--quality high]        low | medium | high
//!     [--camera follow]       follow | orbit | fly | game
//!     [--yaw DEG] [--pitch DEG] [--distance STUDS] [--eye X,Y,Z] [--target X,Y,Z]
//!     [--bench FRAMES]        then draw FRAMES more frames and report the time per frame
//!     [--sequence SECONDS]    also write out-0001.png, out-0002.png, ... at 30 fps from --t on
//!                             (playing the recording as it goes; ffmpeg turns them into a clip)
//! ```
//!
//! Prints one JSON line: what was drawn and how long it took.

use rove_render::native::Offscreen;
use rove_render::recording::Recording;
use rove_render::{synth, CameraMode, Quality, QualityChoice};
use std::time::Instant;

fn arg<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn vec3(s: &str) -> Option<glam::Vec3> {
    let v: Vec<f32> = s.split(',').filter_map(|p| p.trim().parse().ok()).collect();
    (v.len() == 3).then(|| glam::Vec3::new(v[0], v[1], v[2]))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: render_png <recording.jsonl | synthetic:NAME> <out.png> [--t S] [--size WxH] [--quality Q] [--camera MODE] [--bench N]");
        std::process::exit(2);
    }
    let rec = match args[0].strip_prefix("synthetic:") {
        Some("showcase") => synth::showcase(),
        Some("sunset") => synth::sunset(),
        Some(city) if city.starts_with("city") => synth::city(city.trim_start_matches("city").trim_start_matches('-').parse().unwrap_or(6000)),
        Some(other) => panic!("no synthetic scene {other:?}"),
        None => Recording::parse(&std::fs::read_to_string(&args[0]).unwrap_or_else(|e| panic!("{}: {e}", args[0]))).unwrap_or_else(|e| panic!("{}: {e}", args[0])),
    };
    let out = std::path::PathBuf::from(&args[1]);
    let (w, h) = arg(&args, "--size").and_then(|s| s.split_once('x')).map(|(a, b)| (a.parse().unwrap_or(1280), b.parse().unwrap_or(720))).unwrap_or((1280, 720));
    let quality = arg(&args, "--quality").and_then(Quality::parse).unwrap_or(Quality::High);
    let duration = rec.duration();
    let t = arg(&args, "--t").and_then(|s| s.parse::<f64>().ok()).map(|s| s * 1000.0).unwrap_or(duration).min(duration);

    let started = Instant::now();
    let mut off = Offscreen::new(w, h, QualityChoice::Fixed(quality)).unwrap_or_else(|e| panic!("{e}"));
    let setup_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mode = arg(&args, "--camera").and_then(CameraMode::parse).unwrap_or(CameraMode::Follow);
    {
        let cam = &mut off.viewer.view.camera;
        cam.set_mode(mode);
        if let Some(y) = arg(&args, "--yaw").and_then(|s| s.parse::<f32>().ok()) {
            cam.yaw = y.to_radians();
        }
        if let Some(p) = arg(&args, "--pitch").and_then(|s| s.parse::<f32>().ok()) {
            cam.pitch = p.to_radians();
        }
        if let Some(d) = arg(&args, "--distance").and_then(|s| s.parse::<f32>().ok()) {
            cam.distance = d;
        }
        if let Some(e) = arg(&args, "--eye").and_then(vec3) {
            cam.eye = e;
        }
        if let Some(target) = arg(&args, "--target").and_then(vec3) {
            cam.orbit_centre = Some(target);
        }
    }

    // Play up to a second before the moment, then draw at 30 fps up to it, so
    // smoothing and the camera settle as they would live.
    let mut next = rec.play(0, (t - 1000.0).max(0.0), &mut off.viewer);
    let mut now = (t - 1000.0).max(0.0);
    while now < t {
        next = rec.play(next, now, &mut off.viewer);
        off.draw(now);
        now += 1000.0 / 30.0;
    }
    next = rec.play(next, t, &mut off.viewer);
    let frame_started = Instant::now();
    let rgba = off.render(t).unwrap_or_else(|e| panic!("{e}"));
    let first_ms = frame_started.elapsed().as_secs_f64() * 1000.0;
    rove_render::native::write_png(&out, w, h, &rgba).unwrap_or_else(|e| panic!("{e}"));

    if let Some(seconds) = arg(&args, "--sequence").and_then(|s| s.parse::<f64>().ok()) {
        let stem = out.with_extension("");
        let frames = (seconds * 30.0).round() as usize;
        for k in 1..=frames {
            let at = t + k as f64 * 1000.0 / 30.0;
            next = rec.play(next, at, &mut off.viewer);
            let rgba = off.render(at).unwrap_or_else(|e| panic!("{e}"));
            let path = std::path::PathBuf::from(format!("{}-{k:04}.png", stem.display()));
            rove_render::native::write_png(&path, w, h, &rgba).unwrap_or_else(|e| panic!("{e}"));
        }
    }

    let mut bench = String::new();
    if let Some(n) = arg(&args, "--bench").and_then(|s| s.parse::<usize>().ok()) {
        let mut times = Vec::with_capacity(n);
        for k in 0..n {
            let at = t + k as f64 * 16.7;
            let s = Instant::now();
            off.draw(at);
            off.wait();
            times.push(s.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(|a, b| a.total_cmp(b));
        let mean = times.iter().sum::<f64>() / times.len().max(1) as f64;
        let p95 = times.get((times.len() * 95 / 100).min(times.len().saturating_sub(1))).copied().unwrap_or(0.0);
        bench = format!(",\"bench_frames\":{n},\"frame_ms_mean\":{mean:.2},\"frame_ms_p95\":{p95:.2}");
    }
    let s = off.viewer.stats();
    println!(
        "{{\"out\":{:?},\"t\":{:.1},\"size\":\"{w}x{h}\",\"backend\":{:?},\"adapter\":{:?},\"quality\":{:?},\"camera\":{:?},\"parts\":{},\"drawn\":{},\"meshes\":{},\"meshes_missing\":{},\"draw_calls\":{},\"triangles\":{},\"setup_ms\":{setup_ms:.0},\"first_frame_ms\":{first_ms:.1}{bench}}}",
        out.display().to_string(),
        t / 1000.0,
        s.backend,
        s.adapter,
        s.quality,
        mode.name(),
        s.parts,
        s.drawn,
        s.meshes,
        s.meshes_missing,
        s.draw_calls,
        s.triangles
    );
}
