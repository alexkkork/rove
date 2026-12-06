use super::*;
use serde_json::json;
fn input() -> Json {
    json!({"keyframes":[
        {"time":0.,"poses":[{"path":["Root","Arm"],"position":[0.,0.,0.],"rotation":[1.,0.,0.,0.,1.,0.,0.,0.,1.]}]},
        {"time":2.,"poses":[{"path":["Root","Arm"],"position":[4.,0.,0.],"rotation":[-1.,0.,0.,0.,-1.,0.,0.,0.,1.]}]}
    ]})
}
#[test]
fn sparse_pose_channels_lerp_positions_and_slerp_rotations() {
    let clip = Clip::compile(&input()).unwrap();
    let (f, w) = clip.poses().channels[0].sample(1.).unwrap();
    assert_eq!(f.position, [2., 0., 0.]);
    assert_eq!(w, 1.);
    assert!(f.rotation[0].abs() < 1e-9 && (f.rotation[3] - 1.).abs() < 1e-9);
    assert!(clip.keyframe_json(0).unwrap().get("poses").is_none());
    assert_eq!(clip.poses().channels[0].sample(-1.).unwrap().0.position, [0.; 3]);
    assert_eq!(
        clip.poses().channels[0].sample(3.).unwrap().0.position,
        [4., 0., 0.]
    );
}

#[test]
fn dense_body_clip_uses_compact_channels_without_retaining_pose_json() {
    let frames=(0..210).map(|time|json!({"time":time as f64/30.0,"name":"Frame","markers":[],
        "poses":(0..100).map(|channel|json!({"path":["Root",format!("Joint{channel}")],"position":[time as f64,0.,0.],
            "rotation":[1.,0.,0.,0.,1.,0.,0.,0.,1.]})).collect::<Vec<_>>()})).collect::<Vec<_>>();
    let clip = Clip::compile(&json!({"keyframes":frames})).unwrap();
    assert_eq!(clip.poses().channels.len(), 100);
    assert_eq!(clip.poses().channels[0].key_count(), 210);
    assert!((clip.poses().channels[0].sample(1.5).unwrap().0.position[0] - 45.).abs() < 1e-6);
    assert!((0..clip.keyframes().len()).all(|i| clip.keyframe_json(i).unwrap().get("poses").is_none()));
}
#[test]
fn constant_keys_hold_until_the_next_key() {
    let mut value = input();
    value["keyframes"][0]["poses"][0]["easing_style"] = json!(1);
    let clip = Clip::compile(&value).unwrap();
    assert_eq!(clip.poses().channels[0].sample(1.99).unwrap().0.position, [0.; 3]);
    assert_eq!(
        clip.poses().channels[0].sample(2.).unwrap().0.position,
        [4., 0., 0.]
    );
}
#[test]
fn invalid_frames_paths_enums_and_duplicate_keys_are_rejected() {
    for (field, value) in [
        ("path", json!([])),
        ("position", json!([0., 0.])),
        ("rotation", json!(vec![0.; 9])),
        ("easing_style", json!(9)),
        ("easing_direction", json!(9)),
    ] {
        let mut clip = input();
        clip["keyframes"][0]["poses"][0][field] = value;
        assert!(Clip::compile(&clip).is_err(), "{field}");
    }
    // Like Roblox: an out-of-range weight is clamped, and a key at the same
    // time as an earlier one replaces it instead of failing the animation.
    let mut clip = input();
    clip["keyframes"][0]["poses"][0]["weight"] = json!(-1);
    assert!(Clip::compile(&clip).is_ok());
    let mut clip = input();
    clip["keyframes"][1]["time"] = json!(0.);
    assert!(Clip::compile(&clip).is_ok());
}
#[test]
fn cubic_v2_and_legacy_directions_are_distinct() {
    assert!((pose_ease(5, 0, 0.25) - 0.015625).abs() < 1e-12);
    assert!((pose_ease(3, 0, 0.25) - 0.578125).abs() < 1e-12);
    for style in 0..=5 {
        for direction in 0..=2 {
            assert_eq!(pose_ease(style, direction, 0.), 0.);
            assert_eq!(pose_ease(style, direction, 1.), 1.);
        }
    }
}

#[test]
fn number_channels_interpolate_clamp_and_validate() {
    let mut value = input();
    value["keyframes"][0]["number_poses"] = json!([{
        "path":["Head","FaceControls","JawDrop"],"value":0.,"weight":0.
    }]);
    value["keyframes"][1]["number_poses"] = json!([{
        "path":["Head","FaceControls","JawDrop"],"value":1.25,"weight":1.
    }]);
    let clip = Clip::compile(&value).unwrap();
    assert_eq!(clip.poses().numbers.len(), 1);
    assert_eq!(clip.poses().numbers[0].sample(1.).unwrap(), (0.625, 0.5));
    assert_eq!(clip.poses().numbers[0].sample(3.).unwrap(), (1., 1.));
    assert!(clip.keyframe_json(0).unwrap().get("number_poses").is_some());

    // A second key at the same time replaces the first, as in Roblox.
    let mut duplicate = value.clone();
    duplicate["keyframes"][1]["time"] = json!(0.);
    assert!(Clip::compile(&duplicate).is_ok());
    let mut invalid = value;
    invalid["keyframes"][0]["number_poses"][0]["path"] = json!(["Root", "FaceControls", "JawDrop"]);
    assert!(Clip::compile(&invalid).is_err());
}

/// Loaded clips keep pose rows packed (`animation_codec::packed`); compiling
/// one must give exactly what compiling its plain JSON gives.
#[test]
fn packed_rows_compile_like_plain_json() {
    fn same(plain: &Json) {
        let (packed, _) = animation_codec::packed::pack(plain).unwrap();
        let rows = packed["keyframes"].as_array().unwrap();
        assert!(rows.iter().any(|f| f["poses"].is_string()));
        let (a, b) = (Clip::compile(plain), Clip::compile_loaded(&packed, true));
        let (a, b) = match (a, b) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(a), Err(b)) => return assert_eq!(a.to_string(), b.to_string()),
            (a, b) => panic!("{:?} {:?}", a.err(), b.err()),
        };
        assert_eq!(*a, *b);
        assert_eq!(a.keyframes().len(), b.keyframes().len());
        for i in 0..a.keyframes().len() {
            assert_eq!(a.keyframe_json(i), b.keyframe_json(i));
        }
        assert_eq!(a.poses().channels.len(), b.poses().channels.len());
        assert_eq!(a.poses().numbers.len(), b.poses().numbers.len());
        for (x, y) in a.poses().channels.iter().zip(&b.poses().channels) {
            assert_eq!(x.path, y.path);
            assert_eq!(x.key_count(), y.key_count());
            for step in 0..=40 {
                let (fx, wx) = x.sample(step as f64 * 0.05 - 0.1).unwrap();
                let (fy, wy) = y.sample(step as f64 * 0.05 - 0.1).unwrap();
                assert_eq!((fx.position, fx.rotation, wx), (fy.position, fy.rotation, wy));
            }
        }
        for (x, y) in a.poses().numbers.iter().zip(&b.poses().numbers) {
            assert_eq!(x.path, y.path);
            for step in 0..=40 {
                assert_eq!(x.sample(step as f64 * 0.05 - 0.1).unwrap(), y.sample(step as f64 * 0.05 - 0.1).unwrap());
            }
        }
        // Without the loader's trust the packed text is not rows.
        assert!(Clip::compile(&packed).is_err());
    }
    let pose = |path: &[&str], x: f64, extra: Json| {
        let mut row = json!({"path":path,"position":[x,0.1,-2.],"rotation":[0.,-1.,0.,1.,0.,0.,0.,0.,1.]});
        for (k, v) in extra.as_object().unwrap() {
            row[k] = v.clone();
        }
        row
    };
    let number = |name: &str, value: f64, style: Json| {
        json!({"path":["Head","FaceControls",name],"value":value,"weight":0.75,"easing_style":style,"easing_direction":Json::Null})
    };
    let frame = |time: f64, poses: Vec<Json>, numbers: Vec<Json>| {
        json!({"time":time,"name":"Keyframe","markers":[{"name":"Hit","value":"x"}],"poses":poses,"number_poses":numbers})
    };
    let clip = |frames: Vec<Json>| json!({"version":1,"kind":"KeyframeSequence","name":"Test","looped":true,"keyframes":frames});
    // Float32-exact and wider values, weights, mask weights, every easing.
    same(&clip(
        (0..12)
            .map(|i| {
                let t = i as f64 / 10.;
                frame(
                    t,
                    vec![
                        pose(&["HumanoidRootPart", "LowerTorso"], t * 3., json!({"easing_style":i % 6,"easing_direction":i % 3})),
                        pose(&["HumanoidRootPart", "LowerTorso", "UpperTorso"], 0.5, json!({"weight":0.25,"mask_weight":0.5})),
                    ],
                    vec![number("JawDrop", t, json!(i % 6)), number("Smile", 1. - t, Json::Null)],
                )
            })
            .collect(),
    ));
    // Two keyframes at one time: the later rows replace the earlier ones and
    // the keyframes keep their number rows as JSON.
    same(&clip(vec![
        frame(0., vec![pose(&["Root", "Arm"], 1., json!({}))], vec![number("JawDrop", 0.2, json!(2))]),
        frame(0., vec![pose(&["Root", "Arm"], 2., json!({}))], vec![number("JawDrop", 0.4, json!(1))]),
        frame(1., vec![pose(&["Root", "Arm"], 3., json!({}))], vec![]),
    ]));
    // Rejected the same way.
    same(&clip(vec![frame(0., vec![pose(&["Root", "Arm"], 1., json!({"easing_style":9}))], vec![])]));
    same(&clip(vec![frame(0., vec![pose(&["Root", "Arm"], 1., json!({}))], vec![number("Bad", 0., json!(7))])]));
}

/// Everything a clip gives back, bit for bit: samples of every channel at
/// many times, keys by keyframe, and the keyframes' JSON.
fn clip_readout(clip: &Clip) -> Vec<String> {
    let poses = clip.poses();
    let mut out = Vec::new();
    for channel in &poses.channels {
        out.push(format!("{:?} {}", channel.path, channel.key_count()));
        for step in 0..=300 {
            let t = step as f64 / 97. - 0.2;
            let (f, w) = channel.sample(t).unwrap();
            out.push(format!("{:?}", (f.position.map(f64::to_bits), f.rotation.map(f64::to_bits), w.to_bits())));
        }
        for frame in 0..clip.keyframes().len() + 2 {
            out.push(match channel.key_at_frame(frame) {
                Some(k) => format!(
                    "{:?}",
                    (k.frame.position.map(f64::to_bits), k.frame.rotation.map(f64::to_bits), k.weight.to_bits(),
                        k.mask_weight.to_bits(), k.style, k.direction)
                ),
                None => "-".into(),
            });
        }
    }
    for channel in &poses.numbers {
        out.push(format!("{:?}", channel.path));
        for step in 0..=300 {
            let (v, w) = channel.sample(step as f64 / 97. - 0.2).unwrap();
            out.push(format!("{} {}", v.to_bits(), w.to_bits()));
        }
    }
    drop(poses);
    for i in 0..clip.keyframes().len() {
        out.push(clip.keyframe_json(i).unwrap().to_string());
    }
    out
}

/// A clip nobody plays keeps its channels packed; reading it again gives back
/// exactly what it gave before, for every kind of channel.
#[test]
fn cold_clips_read_back_exactly() {
    let frames = (0..90)
        .map(|i| {
            let t = i as f64 / 30.;
            let (s, c) = ((t * 1.3).sin() as f32 as f64, (t * 1.3).cos() as f32 as f64);
            let mut poses = vec![
                // Float32 values in every keyframe: a run of narrow keys.
                json!({"path":["HumanoidRootPart","LowerTorso"],"position":[0.,(t as f32) as f64,0.],
                    "rotation":[c,-s,0.,s,c,0.,0.,0.,1.],"easing_style":i % 6,"easing_direction":i % 3}),
                // All defaults except the rotation.
                json!({"path":["HumanoidRootPart","LowerTorso","UpperTorso"],"position":[0.,0.,0.],
                    "rotation":[c,0.,s,0.,1.,0.,-s,0.,c]}),
                // The same values in every key: single-value columns.
                json!({"path":["HumanoidRootPart","LowerTorso","UpperTorso","LeftShoulder"],"position":[0.5,0.25,-1.],
                    "rotation":[0.,-1.,0.,1.,0.,0.,0.,0.,1.],"weight":0.5,"mask_weight":0.125,"easing_style":2,"easing_direction":1}),
                // Not float32: wide keys.
                json!({"path":["HumanoidRootPart","LowerTorso","Head"],"position":[0.1 * t,0.,0.],
                    "rotation":[1.,0.,0.,0.,1.,0.,0.,0.,1.],"weight":0.3}),
            ];
            if i % 3 == 0 {
                // Every third keyframe: listed frames, weights and mask weights.
                poses.push(json!({"path":["HumanoidRootPart","LowerTorso","LeftHip"],"position":[1.,2.,3.],
                    "rotation":[0.,-1.,0.,1.,0.,0.,0.,0.,1.],"weight":0.5,"mask_weight":0.25}));
            }
            json!({"time":t,"name":if i % 10 == 0 {"Step"} else {"Keyframe"},"markers":[],"poses":poses,
                "number_poses":[{"path":["Head","FaceControls","JawDrop"],"value":(t / 3.).min(1.),"weight":0.75,
                    "easing_style":i % 6,"easing_direction":Json::Null}]})
        })
        .collect::<Vec<_>>();
    let clip = Clip::compile(&json!({"length":3.,"keyframes":frames})).unwrap();
    let before = clip_readout(&clip);
    clip.touch(10.);
    assert!(!clip.sweep(20., 30.), "in use within the idle time");
    assert!(!clip.is_cold());
    assert!(clip.sweep(50., 30.));
    assert!(clip.is_cold());
    assert_eq!(clip_readout(&clip), before);
    assert!(!clip.is_cold(), "read again: unpacked");
    // Packed and unpacked again, it reads the same again.
    clip.touch(f64::NEG_INFINITY);
    assert!(clip.sweep(0., 30.));
    assert_eq!(clip_readout(&clip), before);
}

/// The key columns give back the keys the clip compiled, rotation included,
/// although they keep only the two columns of it that orthonormalizing reads.
#[test]
fn narrow_keys_keep_the_compiled_rotation() {
    let rotation = [0.8f32 as f64, -0.6f32 as f64, 0.01f32 as f64, 0.6f32 as f64, 0.8f32 as f64, 0., 0., 0.02f32 as f64, 1.];
    let clip = Clip::compile(&json!({"keyframes":[
        {"time":0.,"poses":[{"path":["Root","Arm"],"position":[0.,0.,0.],"rotation":rotation}]},
        {"time":1.,"poses":[{"path":["Root","Arm"],"position":[0.,0.,0.],"rotation":rotation}]}
    ]}))
    .unwrap();
    let poses = clip.poses();
    assert!(matches!(poses.channels[0].keys, Keys::Narrow(_)));
    let expected = orthonormalize(rotation).unwrap();
    assert_eq!(poses.channels[0].key_at_frame(1).unwrap().frame.rotation.map(f64::to_bits), expected.map(f64::to_bits));
}
