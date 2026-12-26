//! The demo's committed fixtures are what the generator writes (regenerate
//! with `cargo run --example synth_scene`). Compared record by record with a
//! small tolerance, so another platform's sin/cos can't fail it.

use rove_render::format::{decode, Record};
use rove_render::recording::{Event, Recording};
use std::path::PathBuf;

fn close(a: &Record, b: &Record) -> bool {
    let near = |x: &[f32], y: &[f32]| x.iter().zip(y).all(|(p, q)| (p - q).abs() < 2e-3);
    match (a, b) {
        (Record::PartNew { id: ia, pose: pa, look: la, .. }, Record::PartNew { id: ib, pose: pb, look: lb, .. }) => {
            ia == ib && la.shape == lb.shape && la.color == lb.color && near(&pa.position, &pb.position) && near(&pa.rotation, &pb.rotation)
        }
        (Record::PartPose { id: ia, pose: pa }, Record::PartPose { id: ib, pose: pb }) => ia == ib && near(&pa.position, &pb.position) && near(&pa.rotation, &pb.rotation),
        (Record::Camera { pose: pa, .. }, Record::Camera { pose: pb, .. }) => near(&pa.position, &pb.position),
        (Record::Lighting(x), Record::Lighting(y)) => near(&x.sun_direction, &y.sun_direction),
        (Record::Focus { position: x, .. }, Record::Focus { position: y, .. }) => near(x, y),
        _ => std::mem::discriminant(a) == std::mem::discriminant(b),
    }
}

#[test]
fn committed_fixtures_match_the_generator() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../web/fixtures");
    for (name, made) in rove_render::synth::fixtures() {
        let path = dir.join(name);
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e} (run: cargo run --example synth_scene)", path.display()));
        let committed = Recording::parse(&text).unwrap();
        assert_eq!(committed.events.len(), made.events.len(), "{name}: regenerate with cargo run --example synth_scene");
        for (a, b) in committed.events.iter().zip(&made.events) {
            assert!((a.t() - b.t()).abs() < 1e-6, "{name}: event times differ");
            match (a, b) {
                (Event::Frame { bytes: x, .. }, Event::Frame { bytes: y, .. }) => {
                    let (fx, fy) = (decode(x).unwrap(), decode(y).unwrap());
                    assert_eq!((fx.flags, fx.cursor, fx.records.len()), (fy.flags, fy.cursor, fy.records.len()), "{name}");
                    for (rx, ry) in fx.records.iter().zip(&fy.records) {
                        assert!(close(rx, ry), "{name}: {rx:?} != {ry:?}");
                    }
                }
                (Event::Mesh { id: x, .. }, Event::Mesh { id: y, .. }) | (Event::MeshFailed { id: x, .. }, Event::MeshFailed { id: y, .. }) => assert_eq!(x, y),
                (Event::End { .. }, Event::End { .. }) => {}
                _ => panic!("{name}: events differ: {a:?} vs {b:?}"),
            }
        }
    }
}
