//! Offscreen renders of the synthetic fixtures against golden PNGs.
//!
//! Needs a GPU (or lavapipe), so it only runs when asked:
//!
//! ```text
//! ROVE_RENDER_GPU_TESTS=1 VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json \
//!     cargo test --release --features native --test golden
//! ```
//!
//! `ROVE_RENDER_UPDATE_GOLDEN=1` writes the images instead of comparing (look
//! at them before committing). A failed comparison leaves `<name>.actual.png`.
#![cfg(feature = "native")]

use rove_render::native::{self, Offscreen};
use rove_render::recording::Recording;
use rove_render::{synth, CameraMode, Quality, QualityChoice};
use std::path::PathBuf;

const W: u32 = 320;
const H: u32 = 180;

fn render(rec: &Recording, t: f64, quality: Quality, setup: impl Fn(&mut rove_render::camera::Camera)) -> Vec<u8> {
    let mut off = Offscreen::new(W, H, QualityChoice::Fixed(quality)).expect("a GPU adapter (set VK_ICD_FILENAMES for lavapipe)");
    off.viewer.view.interp.fixed_delay = Some(100.0);
    setup(&mut off.viewer.view.camera);
    let mut now = (t - 1000.0).max(0.0);
    let mut next = rec.play(0, now, &mut off.viewer);
    while now < t {
        next = rec.play(next, now, &mut off.viewer);
        off.draw(now);
        now += 1000.0 / 30.0;
    }
    rec.play(next, t, &mut off.viewer);
    off.render(t).expect("read back")
}

#[test]
fn fixture_scenes_match_their_golden_images() {
    if std::env::var("ROVE_RENDER_GPU_TESTS").as_deref() != Ok("1") {
        eprintln!("skipped: set ROVE_RENDER_GPU_TESTS=1 to render on the GPU");
        return;
    }
    let update = std::env::var("ROVE_RENDER_UPDATE_GOLDEN").as_deref() == Ok("1");
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    std::fs::create_dir_all(&dir).unwrap();
    let showcase = synth::showcase();
    let sunset = synth::sunset();
    type Setup = Box<dyn Fn(&mut rove_render::camera::Camera)>;
    type Case<'a> = (&'a str, &'a Recording, f64, Quality, Setup);
    let cases: Vec<Case> = vec![
        ("showcase-follow", &showcase, 8000.0, Quality::High, Box::new(|c| c.set_mode(CameraMode::Follow))),
        (
            "showcase-orbit",
            &showcase,
            12000.0,
            Quality::Medium,
            Box::new(|c| {
                c.set_mode(CameraMode::Orbit);
                c.orbit_centre = Some(glam::Vec3::new(0.0, 2.0, -20.0));
                c.yaw = 0.35;
                c.pitch = -0.42;
                c.distance = 70.0;
            }),
        ),
        ("showcase-low", &showcase, 4000.0, Quality::Low, Box::new(|c| c.set_mode(CameraMode::Game))),
        ("sunset-game", &sunset, 5000.0, Quality::High, Box::new(|c| c.set_mode(CameraMode::Game))),
    ];
    let mut failures = vec![];
    for (name, rec, t, quality, setup) in cases {
        let pixels = render(rec, t, quality, setup);
        // Not blank: the frame has sky, ground and parts in it.
        let distinct: std::collections::HashSet<[u8; 3]> = pixels.chunks_exact(4).map(|p| [p[0] / 16, p[1] / 16, p[2] / 16]).collect();
        assert!(distinct.len() > 40, "{name}: only {} colours", distinct.len());
        let path = dir.join(format!("{name}.png"));
        if update || !path.exists() {
            native::write_png(&path, W, H, &pixels).unwrap();
            eprintln!("wrote {}", path.display());
            continue;
        }
        let (gw, gh, golden) = native::read_png(&path).unwrap();
        assert_eq!((gw, gh), (W, H), "{name}: golden size");
        let (off, mean) = native::compare(&pixels, &golden, 24);
        eprintln!("{name}: {:.2}% of pixels differ, mean difference {mean:.2}", off * 100.0);
        if off > 0.01 || mean > 2.0 {
            native::write_png(&dir.join(format!("{name}.actual.png")), W, H, &pixels).unwrap();
            failures.push(format!("{name}: {:.2}% of pixels differ (mean {mean:.2})", off * 100.0));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}
