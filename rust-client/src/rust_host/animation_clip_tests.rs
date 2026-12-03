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
    let (f, w) = clip.channels[0].sample(1.).unwrap();
    assert_eq!(f.position, [2., 0., 0.]);
    assert_eq!(w, 1.);
    assert!(f.rotation[0].abs() < 1e-9 && (f.rotation[3] - 1.).abs() < 1e-9);
    assert!(clip.keyframe_json(0).unwrap().get("poses").is_none());
    assert_eq!(clip.channels[0].sample(-1.).unwrap().0.position, [0.; 3]);
    assert_eq!(
        clip.channels[0].sample(3.).unwrap().0.position,
        [4., 0., 0.]
    );
}

#[test]
fn dense_body_clip_uses_compact_channels_without_retaining_pose_json() {
    let frames=(0..210).map(|time|json!({"time":time as f64/30.0,"name":"Frame","markers":[],
        "poses":(0..100).map(|channel|json!({"path":["Root",format!("Joint{channel}")],"position":[time as f64,0.,0.],
            "rotation":[1.,0.,0.,0.,1.,0.,0.,0.,1.]})).collect::<Vec<_>>()})).collect::<Vec<_>>();
    let clip = Clip::compile(&json!({"keyframes":frames})).unwrap();
    assert_eq!(clip.channels.len(), 100);
    assert_eq!(clip.channels[0].key_count(), 210);
    assert!((clip.channels[0].sample(1.5).unwrap().0.position[0] - 45.).abs() < 1e-6);
    assert!((0..clip.keyframes().len()).all(|i| clip.keyframe_json(i).unwrap().get("poses").is_none()));
}
#[test]
fn constant_keys_hold_until_the_next_key() {
    let mut value = input();
    value["keyframes"][0]["poses"][0]["easing_style"] = json!(1);
    let clip = Clip::compile(&value).unwrap();
    assert_eq!(clip.channels[0].sample(1.99).unwrap().0.position, [0.; 3]);
    assert_eq!(
        clip.channels[0].sample(2.).unwrap().0.position,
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
    assert_eq!(clip.numbers.len(), 1);
    assert_eq!(clip.numbers[0].sample(1.).unwrap(), (0.625, 0.5));
    assert_eq!(clip.numbers[0].sample(3.).unwrap(), (1., 1.));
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
        assert_eq!(a.channels.len(), b.channels.len());
        assert_eq!(a.numbers.len(), b.numbers.len());
        for (x, y) in a.channels.iter().zip(&b.channels) {
            assert_eq!(x.path, y.path);
            assert_eq!(x.key_count(), y.key_count());
            for step in 0..=40 {
                let (fx, wx) = x.sample(step as f64 * 0.05 - 0.1).unwrap();
                let (fy, wy) = y.sample(step as f64 * 0.05 - 0.1).unwrap();
                assert_eq!((fx.position, fx.rotation, wx), (fy.position, fy.rotation, wy));
            }
        }
        for (x, y) in a.numbers.iter().zip(&b.numbers) {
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
