use super::*;
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use std::{cell::RefCell, rc::Rc};

fn test_world() -> WorldRef {
    let snapshot = json!({"version":1,"sequence":0,"nodes":[{"id":"part","class_name":"Part","properties":{"Transparency":0.0}}]});
    Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ))
}

fn local_tween(ctx: &WorldRef, info: TweenInfo) -> Rc<RefCell<TweenState>> {
    Rc::new(RefCell::new(TweenState {
        destroyed: false,
        name: None,
        archivable: true,
        tags: Default::default(),
        attributes: None,
        id: "tween-test".into(),
        target: Some("part".into()),
        world: ctx.clone(),
        goals: vec![("Transparency".into(), json!(1.0))],
        starts: vec![json!(0.0)],
        info,
        elapsed: 0.,
        clock_error: 0.,
        state: 2,
        last: 0.,
        last_error: None,
        cancel_on_play: false,
        retired: std::rc::Weak::new(),
    }))
}

fn install_test_signals(lua: &Lua, ctx: &WorldRef) {
    // Property writes emit Changed/property signals even when the test has no
    // listeners. Install the real signal hub so those engine notifications
    // don't make `step` cancel an otherwise valid tween.
    super::super::signals::install(lua, ctx).unwrap();
    // Tween Completed carries the engine PlaybackState enum item.
    super::super::enums::install(lua).unwrap();
}

fn assert_tween_state(state: &Rc<RefCell<TweenState>>, expected: i32) {
    let tween = state.borrow();
    assert_eq!(
        tween.state, expected,
        "tween state mismatch at elapsed {} (last error: {:?})",
        tween.elapsed, tween.last_error
    );
    assert!(
        tween.last_error.is_none(),
        "tween failed at elapsed {}: {:?}",
        tween.elapsed,
        tween.last_error
    );
}

#[test]
fn ease_modes_hit_endpoints_and_midpoints() {
    for style in 0..=10 {
        assert_eq!(ease(style, 0, 0.), 0.);
        assert_eq!(ease(style, 1, 1.), 1.);
        assert!(ease(style, 2, 0.5).is_finite());
    }
    assert_eq!(ease(0, 0, 0.25), 0.25);
    assert_eq!(ease(3, 0, 0.5), 0.25);
    assert_eq!(ease(3, 1, 0.5), 0.75);
}

#[test]
fn deterministic_step_interpolates_then_completes() {
    let lua = Lua::new();
    let ctx = test_world();
    install_test_signals(&lua, &ctx);
    let state = local_tween(
        &ctx,
        TweenInfo {
            time: 2.,
            style: 0,
            direction: 0,
            repeats: 0,
            reverses: false,
            delay: 0.,
        },
    );
    ensure_store(&lua).tweens.push(state.clone());
    step(&lua, &ctx, 0.5).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.25)
    );
    step(&lua, &ctx, 1.5).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(1.0)
    );
    assert_tween_state(&state, 4);
}

#[test]
fn delay_and_pause_do_not_consume_tween_time() {
    let lua = Lua::new();
    let ctx = test_world();
    install_test_signals(&lua, &ctx);
    let state = local_tween(
        &ctx,
        TweenInfo {
            time: 1.,
            style: 0,
            direction: 0,
            repeats: 0,
            reverses: false,
            delay: 0.5,
        },
    );
    state.borrow_mut().state = 1;
    ensure_store(&lua).tweens.push(state.clone());
    step(&lua, &ctx, 0.25).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.0)
    );
    step(&lua, &ctx, 0.5).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.25)
    );
    state.borrow_mut().state = 3;
    step(&lua, &ctx, 1.).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.25)
    );
}

#[test]
fn repeat_delay_holds_completed_leg_even_when_frame_skips_boundary() {
    for reverse in [false, true] {
        let lua = Lua::new();
        let ctx = test_world();
        install_test_signals(&lua, &ctx);
        let state = local_tween(&ctx, TweenInfo {
            time: 1., style: 0, direction: 0, repeats: 2, reverses: reverse, delay: 0.5,
        });
        ensure_store(&lua).tweens.push(state.clone());
        let value = || world::get_property(&ctx, "part", "Transparency").unwrap();
        step(&lua, &ctx, 1.).unwrap();
        assert_eq!(value(), json!(0.5));
        let cycle = if reverse { 2.5 } else { 1.5 };
        step(&lua, &ctx, cycle - 0.75).unwrap();
        assert_tween_state(&state, 1);
        assert_eq!(value(), json!(if reverse { 0. } else { 1. }));
        step(&lua, &ctx, cycle).unwrap();
        assert_tween_state(&state, 1);
        assert_eq!(value(), json!(if reverse { 0. } else { 1. }));
        step(&lua, &ctx, 0.5).unwrap();
        assert_eq!(value(), json!(0.25));
        assert_tween_state(&state, 2);
    }
}

#[test]
fn tween_decimal_frames_finish_on_time_and_replay_from_current_value() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    lua.load(r#"
        v = Instance.new("NumberValue", workspace)
        tw = game:GetService("TweenService"):Create(v, TweenInfo.new(1, Enum.EasingStyle.Linear), {Value=10})
        tw:Play()
    "#).exec()?;
    for _ in 0..10 {
        step(&lua, &ctx, 0.1)?;
    }
    lua.load(r#"
        assert(tw.PlaybackState == Enum.PlaybackState.Completed and v.Value == 10)
        v.Value = 4
        tw:Play()
    "#).exec()?;
    step(&lua, &ctx, 0.5)?;
    lua.load("assert(v.Value == 7)").exec()
}

/// A tween goal named by a deprecated alias moves the alias's twin, which is
/// the value both names read (a Frame's Transparency is its
/// BackgroundTransparency, read on a real 0.751 client, 23 Dec 2026).
#[test]
fn tween_goal_on_a_deprecated_alias_moves_its_twin() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    lua.load(r#"
        f = Instance.new("Frame", workspace)
        tw = game:GetService("TweenService"):Create(f, TweenInfo.new(1, Enum.EasingStyle.Linear), {Transparency=1})
        tw:Play()
    "#).exec()?;
    step(&lua, &ctx, 0.5)?;
    lua.load(r#"
        assert(math.abs(f.BackgroundTransparency - 0.5) < 1e-6, tostring(f.BackgroundTransparency))
        assert(f.Transparency == f.BackgroundTransparency)
    "#).exec()?;
    for _ in 0..6 {
        step(&lua, &ctx, 0.1)?;
    }
    lua.load("assert(f.BackgroundTransparency == 1 and f.Transparency == 1)").exec()
}

#[test]
fn tween_subframe_boundaries_and_pause_preserve_elapsed_time() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    lua.load(r#"
        function run(duration)
            local v = Instance.new("NumberValue", workspace)
            local info = TweenInfo.new(duration, Enum.EasingStyle.Linear)
            local tween = game:GetService("TweenService"):Create(v, info, {Value=1})
            tween:Play()
            return tween, v
        end
        short, v = run(1/128)
        normal, n = run(1)
    "#).exec()?;
    step(&lua, &ctx, 1./128.)?;
    lua.load(r#"
        assert(short.PlaybackState == Enum.PlaybackState.Completed and v.Value == 1)
        normal:Pause()
    "#).exec()?;
    step(&lua, &ctx, 2.)?;
    lua.load("normal:Play()").exec()?;
    step(&lua, &ctx, 127./128.)?;
    lua.load("assert(normal.PlaybackState == Enum.PlaybackState.Completed and n.Value == 1)").exec()
}

#[test]
fn reverse_repeat_returns_to_start_on_final_cycle() {
    let lua = Lua::new();
    let ctx = test_world();
    install_test_signals(&lua, &ctx);
    let state = local_tween(
        &ctx,
        TweenInfo {
            time: 1.,
            style: 0,
            direction: 0,
            repeats: 1,
            reverses: true,
            delay: 0.,
        },
    );
    ensure_store(&lua).tweens.push(state.clone());
    step(&lua, &ctx, 1.).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(1.)
    );
    step(&lua, &ctx, 1.).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.)
    );
    assert_tween_state(&state, 2);
    step(&lua, &ctx, 2.).unwrap();
    assert_eq!(
        world::get_property(&ctx, "part", "Transparency").unwrap(),
        json!(0.)
    );
    assert_tween_state(&state, 4);
}

#[test]
fn invalid_elapsed_is_rejected() {
    let lua = Lua::new();
    let ctx = test_world();
    assert!(step(&lua, &ctx, f64::NAN).is_err());
    assert!(step(&lua, &ctx, -0.1).is_err());
}

#[test]
fn workspace_wave_metadata_yields_deterministic_local_duration() {
    let bytes = workspace_tone();
    assert_eq!(audio_duration(&bytes), Some(1.0));
    assert_eq!(audio_duration(b"RIFFbad"), None);
    let result = queue_audio_decode(&bytes)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert_eq!(result, Some(1.0));
}

fn workspace_tone() -> Vec<u8> {
    let data_bytes = 16_000u32;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&8_000u32.to_le_bytes());
    bytes.extend_from_slice(&16_000u32.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_bytes.to_le_bytes());
    bytes.resize(bytes.len() + data_bytes as usize, 0);
    bytes
}

#[test]
fn workspace_sound_status_tracks_file_replacement() -> mlua::Result<()> {
    use super::super::source_helpers::{install_audio_fixture, rewrite_audio_fixture};
    let (lua, ctx) = animation_content_test_world("", "");
    install_audio_fixture(&lua, workspace_tone());
    lua.load(r#"
        cp=game:GetService("ContentProvider")
        uri="rbxasset://workspace/tone.wav"
        states=Enum.AssetFetchStatus
        function loadClip()
            local s=Instance.new("Sound",workspace)
            s.SoundId=uri
            s:Play()
            return s
        end
        original=loadClip()
    "#).exec()?;
    let finish = || -> mlua::Result<()> {
        for _ in 0..300 {
            step(&lua,&ctx,0.)?;
            if lua.load("return cp.RequestQueueSize==0").eval::<bool>()? { return Ok(()); }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("workspace decode did not settle")
    };
    finish()?;
    rewrite_audio_fixture(&lua, "other.wav", vec![0]);
    lua.load("assert(cp:GetAssetFetchStatus(uri)==states.Success)").exec()?;
    rewrite_audio_fixture(&lua, "tone.wav", vec![0]);
    lua.load(r#"
        assert(cp:GetAssetFetchStatus(uri)==states.None)
        broken=loadClip()
        assert(cp:GetAssetFetchStatus(uri)==states.Loading)
    "#).exec()?;
    finish()?;
    lua.load(r#"
        assert(cp:GetAssetFetchStatus(uri)==states.Failure and not broken.Playing)
        assert(original.Playing and original.TimeLength==1)
    "#).exec()?;
    rewrite_audio_fixture(&lua, "tone.wav", workspace_tone());
    lua.load("assert(cp:GetAssetFetchStatus(uri)==states.None); fixed=loadClip()").exec()?;
    finish()?;
    lua.load("assert(fixed.Playing and cp:GetAssetFetchStatus(uri)==states.Success)").exec()
}

#[test]
fn workspace_sound_waits_for_decoder_capacity() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    super::super::source_helpers::install_audio_fixture(&lua, workspace_tone());
    lua.set_app_data(BusyDecoder);
    lua.load(r#"
        cp=game:GetService("ContentProvider")
        uri="rbxasset://workspace/tone.wav"
        clips={}
        for i=1,20 do
            local s=Instance.new("Sound",workspace)
            s.SoundId=uri
            s:Play()
            clips[i]=s
        end
        clips[2]:Stop()
        clips[3].SoundId=""
        clips[4]:Destroy()
    "#).exec()?;
    step(&lua, &ctx, 1.)?;
    {
        let store = ensure_store(&lua);
        let job = store.sounds[0].pending.as_ref().unwrap();
        assert_eq!(Rc::strong_count(job), 18, "one job shared by all remaining consumers");
    }
    lua.load(r#"
        assert(cp.RequestQueueSize==1)
        assert(cp:GetAssetFetchStatus(uri)==Enum.AssetFetchStatus.Loading)
        assert(not clips[1].Playing and clips[1].TimePosition==0)
    "#).exec()?;
    lua.remove_app_data::<BusyDecoder>();
    for _ in 0..300 {
        step(&lua, &ctx, 0.)?;
        if lua.load("return cp.RequestQueueSize==0").eval::<bool>()? { break; }
        thread::sleep(Duration::from_millis(2));
    }
    step(&lua, &ctx, 0.25)?;
    lua.load(r#"
        assert(cp.RequestQueueSize==0)
        assert(cp:GetAssetFetchStatus(uri)==Enum.AssetFetchStatus.Success)
        assert(clips[1].Playing and clips[1].TimePosition==.25)
        assert(clips[2].IsLoaded and not clips[2].Playing)
        assert(not clips[3].IsLoaded and not clips[3].Playing)
        for i=5,20 do assert(clips[i].Playing and clips[i].TimeLength==1) end
    "#).exec()
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_mp3_custom_asset_advances_sound_position() {
    let lua = Lua::new();
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    super::super::install_bindings(&lua, &ctx).unwrap();
    let bytes = include_bytes!("fixtures/test-tone.mp3");
    let writefile: mlua::Function = lua.globals().get("writefile").unwrap();
    writefile
        .call::<()>(
            ("tone.mp3", lua.create_string(bytes.as_slice()).unwrap()),
        )
        .unwrap();
    lua.load(
        "sound=Instance.new('Sound');sound.Parent=workspace;sound.SoundId=getcustomasset('tone.mp3');sound:Play()",
    )
    .exec()
    .unwrap();

    // Audio metadata is decoded on a worker thread. Pump real playback frames
    // until it reports the duration and advances the playing timeline. The
    // budget is generous because parallel test load can starve the worker.
    for _ in 0..1200 {
        step(&lua, &ctx, 0.01).unwrap();
        let (loaded, position): (bool, f64) = lua
            .load("return sound.IsLoaded,sound.TimePosition")
            .eval()
            .unwrap();
        if loaded && position > 0.0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("local MP3 did not load and advance after the playback budget");
}

fn animation_content_test_world(animation_id: &str, animation_content: &str) -> (Lua, WorldRef) {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "animation", "class_name": "Animation", "name": "IncomingAnimation", "parent": "workspace",
             "properties": {"AnimationId": animation_id, "AnimationContent": animation_content}}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    super::super::install_bindings(&lua, &ctx).unwrap();
    lua.load(
        "rig=Instance.new('Model',workspace);controller=Instance.new('AnimationController',rig);animator=Instance.new('Animator',controller)",
    )
    .exec()
    .unwrap();
    (lua, ctx)
}

/// The two texts a real 0.751 client has for an animation that did not load (from the
/// binary): the id it asked for, with no spaces around its digits, or the id it could
/// not read.
#[test]
fn animation_load_warnings_use_the_real_clients_texts() {
    assert_eq!(
        animation_load_warning("rbxassetid://78189450544322 ", "animation_asset_http_403"),
        "Failed to load animation with sanitized ID rbxassetid://78189450544322: animation_asset_http_403"
    );
    assert_eq!(
        animation_load_warning("rbxassetid://12a", "invalid_animation_reference"),
        "Invalid animation id 'rbxassetid://12a': invalid_animation_reference"
    );
    assert_eq!(
        animation_load_warning("hash://rove-1f", "animation asset request limit exceeded"),
        "Failed to load animation with sanitized ID hash://rove-1f: animation asset request limit exceeded"
    );
}

#[test]
fn animation_failure_and_natural_end_cancel_unfinished_weight_ramps() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("rbxassetid://12345", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        function run(id)
            local anim = Instance.new("Animation")
            anim.AnimationId = id
            local track = animator:LoadAnimation(anim)
            local events = {}
            track.Stopped:Connect(function() table.insert(events, "stop") end)
            track.Ended:Connect(function() table.insert(events, "end") end)
            track:Play(0)
            track:AdjustWeight(.25, 4)
            return {track, events}
        end
        failed = run("rbxassetid://12345")
        fading = run("rbxassetid://12345")
        fading[1]:Stop(5)
        short = run("rbxassetid://67890")
        function settled(pair)
            local t = pair[1]
            assert(not t.IsPlaying and t.WeightCurrent == 0 and t.WeightTarget == 0,
                tostring(t.WeightCurrent) .. "/" .. tostring(t.WeightTarget))
        end
    "#).exec()?;
    step(&lua, &ctx, 0.25)?;
    complete_animation_requests(&lua, &json!([
        {"reference":"rbxassetid://12345","error":"unavailable"},
        {"reference":"rbxassetid://67890","clip":{
            "version":1,"kind":"KeyframeSequence","length":0.5,"looped":false,"priority":null,
            "keyframes":[{"time":0.0,"name":"Keyframe","markers":[]}]}}
    ]))?;
    lua.load("settled(failed); settled(fading); assert(short[1].IsPlaying)").exec()?;
    step(&lua, &ctx, 0.5)?;
    lua.load("settled(short)").exec()?;
    step(&lua, &ctx, 0.5)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        for _, pair in {failed, fading, short} do
            settled(pair)
            assert(table.concat(pair[2], ",") == "stop,end", table.concat(pair[2], ","))
        end
        assert(#animator:GetPlayingAnimationTracks() == 0)
    "#).exec()
}

#[test]
fn track_property_notifications_follow_load_play_fade_and_end() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("rbxassetid://12345", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    let pump = || super::super::scheduler::step(
        &lua, &scheduler, Instant::now(), Duration::from_millis(50)
    );
    lua.load(r#"
        t = animator:LoadAnimation(workspace.IncomingAnimation)
        assert(not pcall(function() t:GetPropertyChangedSignal("Stopped") end))
        counts, specific = {}, {}
        t.Changed:Connect(function(k) counts[k] = (counts[k] or 0) + 1 end)
        for _, k in {"IsPlaying","Looped","Priority","Length","Speed","TimePosition","WeightTarget","WeightCurrent","Name"} do
            t:GetPropertyChangedSignal(k):Connect(function(...)
                assert(select('#', ...) == 0)
                specific[k] = (specific[k] or 0) + 1
            end)
        end
        function expect(k, n)
            assert(counts[k] == n and specific[k] == n, k .. ":" .. tostring(counts[k]) .. "/" .. tostring(specific[k]))
        end
        t.Name = "Clip"
        t.Name = "Clip"
        t:Play(.5, 1, 2)
        t:AdjustSpeed(2)
    "#).exec()?;
    complete_animation_requests(&lua, &json!([{"reference":"rbxassetid://12345","clip":{
        "version":1,"kind":"KeyframeSequence","length":1.0,"looped":true,"priority":null,
        "keyframes":[{"time":0.0,"name":"Keyframe","markers":[]}]}}]))?;
    pump();
    lua.load(r#"
        expect("Name",1); expect("Length",1); expect("Looped",1)
        expect("IsPlaying",1); expect("WeightTarget",1); expect("Speed",1)
        t.Looped = false
        t.Looped = false
        t.Priority = Enum.AnimationPriority.Action
        t.Priority = Enum.AnimationPriority.Action
    "#).exec()?;
    step(&lua, &ctx, 0.25)?;
    pump();
    lua.load(r#"
        expect("TimePosition",1); expect("WeightCurrent",1)
        expect("Looped",2); expect("Priority",1)
        t.TimePosition = .75
        t:AdjustWeight(.25,0)
    "#).exec()?;
    pump();
    lua.load("expect('WeightTarget',2); expect('WeightCurrent',2); expect('TimePosition',2)").exec()?;
    step(&lua, &ctx, 0.25)?;
    pump();
    lua.load(r#"
        expect("IsPlaying",2); expect("TimePosition",3)
        expect("WeightTarget",3); expect("WeightCurrent",3)
        t:Play(0)
        t:Stop(.5)
    "#).exec()?;
    step(&lua, &ctx, 0.5)?;
    pump();
    lua.load("expect('IsPlaying',4); expect('WeightCurrent',5); expect('WeightTarget',5)").exec()
}

#[test]
fn animation_players_publish_one_loading_transition_per_shared_clip() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        provider = game:GetService("ContentProvider")
        states = Enum.AssetFetchStatus
        good, bad = "rbxassetid://101", "rbxassetid://102"
        received = {}
        for _, uri in {good, bad} do
            local events = {}
            received[uri] = events
            provider:GetAssetFetchStatusChangedSignal(uri):Connect(function(status)
                table.insert(events, status)
            end)
            for i=1,2 do
                local p = Instance.new("AnimationPlayer", workspace)
                p.AnimationContent = Content.fromUri(uri)
                if i==2 then p:Play() end
            end
        end
    "#).exec()?;
    step(&lua, &ctx, 0.1)?;
    step(&lua, &ctx, 0.1)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        assert(provider.RequestQueueSize==2)
        for uri, events in received do
            assert(provider:GetAssetFetchStatus(uri)==states.Loading)
            assert(#events==1 and events[1]==states.Loading, "loading events: "..#events)
        end
    "#).exec()?;
    let clip = json!({"version":1,"kind":"KeyframeSequence","length":1.0,
        "looped":false,"priority":null,"keyframes":[{"time":0.0,"name":"Start","markers":[]}]});
    complete_animation_requests(&lua, &json!([
        {"reference":"rbxassetid://101","clip":clip},
        {"reference":"rbxassetid://102","error":"unavailable"}
    ]))?;
    step(&lua, &ctx, 0.1)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        assert(provider.RequestQueueSize==0)
        assert(#received[good]==2 and received[good][2]==states.Success)
        assert(#received[bad]==2 and received[bad][2]==states.Failure)
    "#).exec()
}

#[test]
fn full_animation_cache_stops_unqueued_playback_but_keeps_admitted_sources() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("rbxassetid://42", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        local seq = Instance.new("KeyframeSequence")
        Instance.new("Keyframe",seq).Time = 1
        cached = game:GetService("AnimationClipProvider"):RegisterAnimationClip(seq)
    "#).exec()?;
    ensure_store(&lua).animation_requested.extend((1..4096).map(|n| format!("pending{n}")));
    lua.load(r#"
        blocked = animator:LoadAnimation(workspace.IncomingAnimation)
        blocked:Play()
        p = Instance.new("AnimationPlayer", workspace)
        p.AnimationContent = Content.fromAssetId(42)
        stops = 0
        p.Stopped:Connect(function() stops += 1 end)
        p:Play()
    "#).exec()?;
    for _ in 0..3 {
        step(&lua, &ctx, 0.1)?;
        super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    }
    lua.load(r#"
        assert(not blocked.IsPlaying, "track waiting without a queued request")
        assert(not p.IsPlaying and stops == 1, "player retried an impossible request")
        p.AnimationContent = Content.fromUri(cached)
        p:Play()
        local a = Instance.new("Animation")
        a.AnimationId = cached
        good = animator:LoadAnimation(a)
        good:Play()
    "#).exec()?;
    step(&lua, &ctx, 0.25)?;
    lua.load("assert(good.IsPlaying and p.IsPlaying and p.TimePosition == 0.25)").exec()?;
    assert!(!ctx.borrow().effects.contains_key("animation_requests"));
    Ok(())
}

#[test]
fn completed_animations_leave_the_pending_index_but_stay_deduplicated() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    for i in 0..128 {
        assert!(request_animation(&mut ensure_store(&lua), &ctx, &format!("asset{i}")));
    }
    let count = || lua.load("return game:GetService('ContentProvider').RequestQueueSize").eval::<usize>();
    assert_eq!(count()?, 128);
    for start in (0..128).step_by(32) {
        let rows = (start..start+32).map(|i| json!({
            "reference":format!("asset{i}"), "error":"unavailable"
        })).collect::<Vec<_>>();
        complete_animation_requests(&lua, &Json::Array(rows))?;
        assert_eq!(count()?, 128-start-32);
    }
    let mut store = ensure_store(&lua);
    assert!(store.animation_requested.is_empty());
    assert_eq!(store.animation_errors.len(), 128);
    assert!(!request_animation(&mut store, &ctx, "asset42"));
    Ok(())
}

#[test]
fn preload_batch_spills_to_next_frame_without_reissuing_clips() -> mlua::Result<()> {
    let (lua,ctx) = animation_content_test_world("", "");
    let limit = crate::animation_queue::MAX_REQUESTS;
    for i in 0..limit + 2 {
        assert!(request_animation(&mut ensure_store(&lua), &ctx, &format!("rbxassetid://{}", i+1)));
    }
    let take = || ctx.borrow_mut().effects.remove("animation_requests").unwrap_or_else(||json!([]));
    assert_eq!(take().as_array().unwrap().len(),limit);
    let last = format!("rbxassetid://{}", limit + 2);
    assert!(!request_animation(&mut ensure_store(&lua), &ctx, &last));
    assert!(matches!(content_status::get(&lua,&ctx,&last), content_status::Status::Loading));
    complete_animation_requests(&lua, &json!([{
        "reference":format!("rbxassetid://{}",limit+1),"error":"unavailable"
    }]))?;
    step(&lua, &ctx, 0.01)?;
    assert_eq!(take(),json!([{"reference":last}]));
    step(&lua, &ctx, 0.01)?;
    assert_eq!(take(),json!([]));
    Ok(())
}

#[test]
fn preload_discovers_inherited_and_content_only_dependencies() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    lua.load(r#"
        local folder = Instance.new("Folder")
        local scroll = Instance.new("ScrollingFrame", folder)
        scroll.TopImageContent = Content.fromUri("rbxassetid://21")
        scroll.MidImage = "rbxassetid://22"
        scroll.BottomImage = scroll.TopImage
        local texture = Instance.new("Texture", folder)
        texture.TextureContent = Content.fromUri("rbxassetid://23")
        local player = Instance.new("AnimationPlayer", folder)
        player.AutoPlay = false
        player.AnimationContent = Content.fromUri("rbxassetid://24")
        local provider = game:GetService("ContentProvider")
        provider:Preload(folder)
        for _,n in {21,22,23} do
            assert(provider:GetAssetFetchStatus("rbxassetid://"..n) == Enum.AssetFetchStatus.Failure, tostring(n))
        end
        assert(provider:GetAssetFetchStatus("rbxassetid://24") == Enum.AssetFetchStatus.Loading)
        assert(not player.IsPlaying)
    "#).exec()?;
    assert_eq!(ctx.borrow().effects["animation_requests"],json!([{"reference":"rbxassetid://24"}]));
    Ok(())
}

#[test]
fn unrelated_image_refresh_preserves_live_clips_and_player_time() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    let mut patch = json!({"animatedImages":{"42":{"Frames":["A","B"],
        "Clips":{"Idle":[{"FrameName":"A","Duration":1}]},
        "FrameImages":{"A":"rbxassetid://101","B":"rbxassetid://102"}}}});
    ctx.borrow_mut().snapshot.patch_client_data(patch.as_object().unwrap().clone());
    lua.load(r#"
        provider=game:GetService("AnimationClipProvider")
        p=Instance.new("AnimationPlayer",workspace)
        image=Content.fromAssetId(42)
        p.AnimationContent=image
        provider:AddAnimatedImageClipAsync(image,"Walk",{{FrameName="B",Duration=2}})
        p:SetParameter("Clip","Walk")
        cp=game:GetService("ContentProvider")
        cp:Preload(p)
        assert(cp:GetAssetFetchStatus(image.Uri)==Enum.AssetFetchStatus.Success)
        p:Play()
    "#).exec()?;
    step(&lua, &ctx, 0.25)?;
    for other in ["C", "D"] {
        patch["animatedImages"]["43"] = json!({"Frames":[other]});
        ctx.borrow_mut().snapshot.patch_client_data(patch.as_object().unwrap().clone());
        lua.load("assert(cp:GetAssetFetchStatus(image.Uri)==Enum.AssetFetchStatus.Success,'lost preload')").exec()?;
        step(&lua, &ctx, 0.25)?;
        lua.load(r#"
            assert(p:GetParameter("Clip")=="Walk","lost override")
            assert(table.concat(provider:GetAnimatedImageClipsAsync(image),",")=="Idle,Walk")
        "#).exec()?;
    }
    lua.load("assert(p.IsPlaying and p.TimePosition==0.75, tostring(p.TimePosition))").exec()?;
    patch["animatedImages"]["42"]["FrameImages"]["B"] = json!("rbxassetid://103");
    ctx.borrow_mut().snapshot.patch_client_data(patch.as_object().unwrap().clone());
    lua.load(r#"
        assert(cp:GetAssetFetchStatus(image.Uri)==Enum.AssetFetchStatus.None)
        cp:Preload(p)
        assert(cp:GetAssetFetchStatus(image.Uri)==Enum.AssetFetchStatus.Success)
        assert(p:GetParameter("Clip")=="Idle")
    "#).exec()
}

#[test]
fn removed_image_stops_and_recovers_without_skeletal_requests() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    let pump = || {
        let report = super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(100));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    };
    let images = json!({"42":{"Frames":["A"],"Clips":{"Idle":[{"FrameName":"A","Duration":1}]},
        "FrameImages":{"A":"rbxassetid://101"}}});
    ctx.borrow_mut().snapshot["client_api"] = json!({"animatedImages":images});
    lua.load(r#"
        cp=game:GetService("ContentProvider")
        p=Instance.new("AnimationPlayer",workspace)
        p.AnimationContent=Content.fromAssetId(42)
        cp:Preload(p)
        p:Play()
    "#).exec()?;
    step(&lua, &ctx, 0.25)?;
    assert_eq!(ctx.borrow().animated_frames.len(), 1);
    lua.load(r#"
        stops,ends=0,0
        p.Stopped:Connect(function() stops+=1 end)
        p.Ended:Connect(function() ends+=1 end)
        task.spawn(function()
            p.Stopped:Wait()
            woke=not p.IsPlaying and p.TimePosition==0
        end)
    "#).exec()?;
    pump();
    for replacement in [Json::Null, json!({"42":false}), json!({})] {
        ctx.borrow_mut().snapshot["client_api"]["animatedImages"] = replacement;
        lua.load("cp:Preload(p); p:Play()").exec()?;
        step(&lua, &ctx, 0.25)?;
        assert!(!ctx.borrow().effects.contains_key("animation_requests"));
        assert!(ctx.borrow().animated_frames.is_empty());
        pump();
        lua.load(r#"
            assert(woke and stops==1 and ends==0, "missing or repeated stop")
            assert(not p.IsPlaying and p.TimePosition==0)
            assert(cp:GetAssetFetchStatus(p.AnimationContent.Uri)==Enum.AssetFetchStatus.Failure)
        "#).exec()?;
    }
    ctx.borrow_mut().snapshot["client_api"]["animatedImages"] = images;
    lua.load("cp:Preload(p); p:Play()").exec()?;
    step(&lua, &ctx, 0.25)?;
    assert_eq!(ctx.borrow().animated_frames.len(), 1);
    lua.load(r#"
        assert(p.IsPlaying and p.TimePosition==0.25)
        assert(cp:GetAssetFetchStatus(p.AnimationContent.Uri)==Enum.AssetFetchStatus.Success)
        p.AnimationContent=Content.fromAssetId(99)
        p:Play()
    "#).exec()?;
    step(&lua, &ctx, 0.25)?;
    assert_eq!(ctx.borrow().effects["animation_requests"], json!([{"reference":"rbxassetid://99"}]));
    Ok(())
}

#[test]
fn preload_animated_images_resolves_frame_assets_and_refreshes_metadata() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    ctx.borrow_mut().snapshot["client_api"] = json!({
        "animatedImages":{
            "42":{"Frames":["A","B"],"Clips":{"Idle":[{"FrameName":"A","Duration":1}]},
                  "FrameImages":{"A":"rbxassetid://101","B":"rbxassetid://101"}},
            "43":{"Frames":["A"],"Clips":{"Walk":[{"FrameName":"missing","Duration":1}]}}
        },
        "imageAssets":{"101":{"Width":1,"Height":1,"RgbaBase64":"AAAA/w=="}}
    });
    lua.load(r#"
        cp=game:GetService("ContentProvider")
        states=Enum.AssetFetchStatus
        p=Instance.new("AnimationPlayer",workspace)
        p.AutoPlay=false
        p.AnimationContent=Content.fromAssetId(42)
        local bad=Instance.new("AnimationPlayer",workspace)
        bad.AutoPlay=false
        bad.AnimationContent=Content.fromAssetId(43)
        seen={}
        cp:PreloadAsync({p.AnimationContent.Uri,p,bad},function(uri,status)
            seen[uri]=(seen[uri] or 0)+1
        end)
    "#).exec()?;
    assert!(!ctx.borrow().effects.contains_key("animation_requests"));
    lua.load(r#"
        for _,n in {42,43,101} do
            local uri="rbxassetid://"..n
            assert(seen[uri]==1,uri)
            assert(cp:GetAssetFetchStatus(uri)==(if n==43 then states.Failure else states.Success))
        end
        assert(not p.IsPlaying and cp.RequestQueueSize==0)
        p:SetParameter("Clip","Idle")
        p:Play()
    "#).exec()?;
    step(&lua, &ctx, 0.25)?;
    let patch = json!({"animatedImages":{"42":{"Frames":["C"],"Clips":{"New":[{"FrameName":"C","Duration":0.5}]},
        "FrameImages":{"C":"rbxassetid://102"}}}});
    ctx.borrow_mut().snapshot.patch_client_data(patch.as_object().unwrap().clone());
    lua.load(r#"
        assert(cp:GetAssetFetchStatus(p.AnimationContent.Uri)==states.None)
        cp:Preload(p)
        assert(cp:GetAssetFetchStatus("rbxassetid://102")==states.Failure)
        assert(cp:GetAssetFetchStatus("rbxassetid://101")==states.Success)
        assert(p:GetParameter("Clip")=="New")
    "#).exec()?;
    step(&lua, &ctx, 0.75)?;
    lua.load("assert(p.IsPlaying and p.TimePosition==0.25)").exec()
}

#[test]
fn preload_documents_match_readable_text_and_reject_unrelated_assets() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    ctx.borrow_mut().snapshot["client_api"] = json!({
        "textDocuments":{"42":"Hello 🌍","43":"","44":42,"45":false,"46":"raw URI"},
        "imageAssets":{"47":{"Width":1,"Height":1,"RgbaBase64":"AAAA/w=="}}
    });
    lua.load(r#"
        local provider = game:GetService("ContentProvider")
        local states = Enum.AssetFetchStatus
        local folder = Instance.new("Folder")
        local good = "rbxassetid://42"
        local empty = "https://www.roblox.com/asset/?id=0043"
        local raw = "rbxassetid://46"
        local expected = {[good]=states.Success,[empty]=states.Success,[raw]=states.Success}
        for _,uri in {good,empty,"rbxassetid://44","rbxassetid://45","rbxassetid://47",
                      "rbxassetid://48","https://example.invalid/?id=42","rbxassetid://+42"} do
            local doc = Instance.new("TextDocument", folder)
            doc.TextContent = Content.fromUri(uri)
        end
        local seen = {}
        provider:PreloadAsync({good,folder,raw},function(uri,status)
            seen[uri] = (seen[uri] or 0)+1
        end)
        for _,doc in folder:GetChildren() do
            local uri = doc.TextContent.Uri
            assert(seen[uri] == 1, uri)
            assert(provider:GetAssetFetchStatus(uri) == (expected[uri] or states.Failure), uri)
        end
        assert(seen[raw] == 1 and provider:GetAssetFetchStatus(raw) == states.Success)
    "#).exec()
}

#[test]
fn preload_images_validate_host_pixels_and_share_cached_status() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    ctx.borrow_mut().snapshot["client_api"] = json!({"imageAssets":{
        "101":{"Width":1,"Height":1,"RgbaBase64":"AAAA/w=="},
        "102":{"Width":2,"Height":2,"RgbaBase64":"AAAA/w=="}
    }});
    lua.load(r#"
        local provider = game:GetService("ContentProvider")
        local states = Enum.AssetFetchStatus
        local image = Instance.new("ImageLabel")
        image.Image = "rbxassetid://101"
        local good, bad = image.Image, "rbxassetid://102"
        local calls = 0
        provider:PreloadAsync({good, image, bad},function(uri,state)
            calls += 1
            assert(provider:GetAssetFetchStatus(uri) == state)
            assert(state == (if uri == good then states.Success else states.Failure), uri..":"..state.Name)
        end)
        assert(calls == 2)
        assert(provider:GetAssetFetchStatus(good) == states.Success)
        assert(provider:GetAssetFetchStatus(bad) == states.Failure)
        assert(not pcall(provider.PreloadAsync, workspace, {}))
        assert(not pcall(provider.PreloadAsync, provider, {}, 5))
        assert(provider.RequestQueueSize == 0)
    "#).exec()
}

#[test]
fn preload_status_tracks_host_topics_across_actor_sync() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let mut host = ctx.borrow().snapshot.clone();
    host["client_api"] = json!({
        "textDocuments":{"42":"Ready"},
        "imageAssets":{"43":{"Width":1,"Height":1,"RgbaBase64":"AAAA/w=="}}
    });
    ctx.borrow_mut().snapshot.sync_from(&host);
    lua.load(r#"
        provider = game:GetService("ContentProvider")
        states = Enum.AssetFetchStatus
        doc = Instance.new("TextDocument")
        doc.TextContent = Content.fromAssetId(42)
        image = Instance.new("ImageLabel")
        image.Image = "rbxassetid://43"
        function check(state)
            assert(provider:GetAssetFetchStatus(doc.TextContent.Uri) == state, state.Name)
            assert(provider:GetAssetFetchStatus(image.Image) == states.Success, "image evicted")
        end
        provider:PreloadAsync({doc,image})
        check(states.Success)
    "#).exec()?;
    for (patch, script) in [
        (json!({"sensors":{},"video":{}}), "check(states.Success)"),
        (json!({"textDocuments":null}), "check(states.None); provider:Preload(doc); check(states.Failure)"),
        (json!({"textDocuments":{"42":""}}), "check(states.None); provider:Preload(doc); check(states.Success)"),
    ] {
        host.patch_client_data(patch.as_object().unwrap().clone());
        ctx.borrow_mut().snapshot.sync_from(&host);
        lua.load(script).exec()?;
    }
    host.invalidate_media();
    ctx.borrow_mut().snapshot.sync_from(&host);
    lua.load(r#"
        assert(provider:GetAssetFetchStatus(doc.TextContent.Uri) == states.None)
        assert(provider:GetAssetFetchStatus(image.Image) == states.None)
    "#).exec()
}

#[test]
fn preload_cache_rollover_preserves_batch_results_and_recent_statuses() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    {
        let mut store = ensure_store(&lua);
        for id in 1..=4096 {
            let key: Rc<str> = format!("rbxassetid://{id}").into();
            store.preload_order.push_back(key.clone());
            store.preloaded.insert(key, content_status::Cached {
                status: content_status::Status::Success,
                sound_decode_failed: false,
                kind: world::world_snapshot_meta::AssetKind::Independent,
                revision: 0,
            });
        }
    }
    lua.load(r#"
        local provider = game:GetService("ContentProvider")
        local states = Enum.AssetFetchStatus
        local oldest, recent, missing = "rbxassetid://1", "rbxassetid://4096", "rbxassetid://4097"
        local results = {}
        provider:PreloadAsync({oldest,missing},function(uri,state) results[uri] = state end)
        assert(results[oldest] == states.Success and results[missing] == states.Failure)
        assert(provider:GetAssetFetchStatus(oldest) == states.None)
        assert(provider:GetAssetFetchStatus(recent) == states.Success)
        provider:Preload(missing)
        assert(provider:GetAssetFetchStatus("rbxassetid://2") == states.Success)
    "#).exec()?;
    let store = ensure_store(&lua);
    assert_eq!(store.preload_order.len(), 4096);
    assert_eq!(store.preloaded.len(), 4096);
    Ok(())
}

#[test]
fn preloaded_images_and_meshes_take_asset_deliverys_answer_without_a_warning() -> mlua::Result<()> {
    struct Delivery;
    impl crate::animation_assets::AnimationBackend for Delivery {
        fn load(&self, _: &str) -> Result<serde_json::Value, crate::animation_assets::AssetError> {
            Err(crate::animation_assets::AssetError::LocalUnavailable)
        }
        fn checks_delivery(&self) -> bool {
            true
        }
        fn deliverable(&self, references: &[String]) -> Vec<Option<bool>> {
            references.iter().map(|r| Some(!r.ends_with("404"))).collect()
        }
    }
    let (lua, _ctx) = animation_content_test_world("", "");
    let backend: std::sync::Arc<dyn crate::animation_assets::AnimationBackend> = std::sync::Arc::new(Delivery);
    lua.set_app_data(backend);
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        local provider = game:GetService("ContentProvider")
        local image = Instance.new("Decal")
        image.Texture = "rbxassetid://5152571106"
        local mesh = Instance.new("SpecialMesh")
        mesh.MeshId = "rbxassetid://404"
        results, done, warned = {}, false, 0
        game:GetService("LogService").MessageOut:Connect(function(text)
            if string.find(text, "preload", 1, true) then warned += 1 end
        end)
        task.spawn(function()
            provider:PreloadAsync({image, mesh}, function(uri, status) results[uri] = status end)
            done = true
        end)
    "#).exec()?;
    for _ in 0..200 {
        let report = super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        if lua.load("return done").eval::<bool>()? {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    lua.load(r#"
        local states = Enum.AssetFetchStatus
        assert(done)
        assert(results["rbxassetid://5152571106"] == states.Success, tostring(results["rbxassetid://5152571106"]))
        assert(results["rbxassetid://404"] == states.Failure)
        assert(game:GetService("ContentProvider"):GetAssetFetchStatus("rbxassetid://5152571106") == states.Success)
        assert(warned == 0)
    "#).exec()
}

#[test]
fn idle_preloads_skip_status_scans_and_wake_independent_batches() -> mlua::Result<()> {
    let (lua, _ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        local provider = game:GetService("ContentProvider")
        local shared = Instance.new("Animation")
        shared.AnimationId = "rbxassetid://101"
        local extra = Instance.new("Animation")
        extra.AnimationId = "rbxassetid://102"
        calls, done = 0, 0
        for _, batch in {{shared}, {shared, extra}} do
            task.spawn(function()
                provider:PreloadAsync(batch, function() calls += 1 end)
                done += 1
            end)
        end
    "#).exec()?;
    let pump = || {
        let report = super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(100));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    };
    pump();
    let idle = || {
        ensure_store(&lua).status_queries.set(0);
        for _ in 0..8 { pump(); }
        assert_eq!(ensure_store(&lua).status_queries.get(), 0);
    };
    idle();
    lua.load("assert(calls == 0 and done == 0)").exec()?;
    complete_animation_requests(&lua, &json!([{"reference":"rbxassetid://101","error":"timeout"}]))?;
    pump();
    lua.load("assert(calls == 2 and done == 1)").exec()?;
    idle();
    complete_animation_requests(&lua, &json!([{"reference":"rbxassetid://102","error":"unavailable"}]))?;
    pump();
    lua.load("assert(calls == 3 and done == 2)").exec()
}

#[test]
fn preload_batch_waits_for_shared_assets_and_reports_terminal_states() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("rbxassetid://12345", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        provider = game:GetService("ContentProvider")
        states = Enum.AssetFetchStatus
        results = {}
        local folder = Instance.new("Folder")
        for _,n in {98,99} do
            local a = Instance.new("Animation",folder)
            a.AnimationId = "rbxassetid://"..n
        end
        local image = Instance.new("ImageLabel",folder)
        image.Image = "rbxassetid://101"
        Instance.new("SurfaceAppearance",folder)
        task.spawn(function()
            provider:PreloadAsync({folder,workspace.IncomingAnimation,"rbxassetid://12345"},function(uri,state)
                assert(not results[uri])
                results[uri] = state
            end)
            finished = true
        end)
    "#).exec()?;
    let pump = || {
        let report = super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(100));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    };
    pump();
    lua.load("assert(not finished and provider.RequestQueueSize == 3)").exec()?;
    complete_animation_requests(&lua, &json!([
        {"reference":"rbxassetid://98","error":"unavailable"},
        {"reference":"rbxassetid://99","error":"timeout"}
    ]))?;
    pump();
    lua.load("assert(not finished and provider.RequestQueueSize == 1)").exec()?;
    complete_animation_requests(&lua, &json!([{"reference":"rbxassetid://12345","clip":{
        "version":1,"kind":"KeyframeSequence","length":1.0,"looped":false,"priority":null,
        "keyframes":[{"time":0.0,"name":"Keyframe","markers":[]}]}}]))?;
    for _ in 0..3 { pump(); }
    lua.load(r#"
        assert(finished and provider.RequestQueueSize == 0)
        assert(results["rbxassetid://98"] == states.Failure)
        assert(results["rbxassetid://99"] == states.TimedOut)
        assert(results["rbxassetid://101"] == states.Failure)
        assert(results["rbxassetid://12345"] == states.Success)
        assert(#animator:GetPlayingAnimationTracks() == 0)
    "#).exec()
}

#[test]
fn content_status_observes_real_transitions_without_requesting_assets() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("rbxassetid://12345", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        provider = game:GetService("ContentProvider")
        states = Enum.AssetFetchStatus
        ref = "rbxassetid://12345"
        failed = {}
        received = {}
        assert(provider:GetAssetFetchStatus(ref) == states.None)
        assert(provider:GetAssetFetchStatus("") == states.None)
        assert(provider.RequestQueueSize == 0)
        local signal = provider:GetAssetFetchStatusChangedSignal(ref)
        assert(typeof(signal) == "RBXScriptSignal")
        signal:Connect(function(status) table.insert(received, status) end)
        provider.AssetFetchFailed:Connect(function(asset) table.insert(failed, asset) end)
    "#).exec()?;
    assert!(ctx.borrow().effects.get("animation_requests").is_none());
    lua.load(r#"
        animator:LoadAnimation(workspace.IncomingAnimation)
        animator:LoadAnimation(workspace.IncomingAnimation)
        assert(provider.RequestQueueSize == 1)
        assert(provider:GetAssetFetchStatus(ref) == states.Loading)
        for _, id in {"rbxassetid://98", "rbxassetid://99"} do
            local a = Instance.new("Animation")
            a.AnimationId = id
            animator:LoadAnimation(a)
            assert(provider:GetAssetFetchStatus(id) == states.Loading)
        end
        assert(provider.RequestQueueSize == 3)
    "#).exec()?;
    assert_eq!(ctx.borrow().effects["animation_requests"].as_array().unwrap().len(), 3);
    let clip = json!({"version":1, "kind":"KeyframeSequence", "length":1.0,
        "looped":false, "priority":null, "keyframes":[{"time":0.0,"name":"Keyframe","markers":[]}]});
    complete_animation_requests(&lua, &json!([
        {"reference":"rbxassetid://12345","clip":clip},
        {"reference":"rbxassetid://98","error":"unavailable"},
        {"reference":"rbxassetid://99","error":"timeout"}
    ]))?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        assert(provider:GetAssetFetchStatus(ref) == states.Success)
        assert(provider:GetAssetFetchStatus("rbxassetid://98") == states.Failure)
        assert(provider:GetAssetFetchStatus("rbxassetid://99") == states.TimedOut)
        assert(provider.RequestQueueSize == 0)
        assert(#received == 2 and received[1] == states.Loading and received[2] == states.Success)
        assert(#failed == 2 and failed[1] == "rbxassetid://98" and failed[2] == "rbxassetid://99")
    "#).exec()
}

#[test]
fn sound_asset_aliases_clear_paused_state_and_cancel_old_decoder() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    let value: Value = lua.load(r#"
        s = Instance.new("Sound", workspace)
        s.SoundId = "rbxasset://workspace/old.mp3"
        return s
    "#).eval()?;
    let id = world::instance_id(&value).unwrap();
    let index = sound_state(&lua, &ctx, &id)?;
    let queue = || {
        let (tx, rx) = mpsc::channel();
        let mut store = ensure_store(&lua);
        store.sounds[index].attempted = true;
        store.sounds[index].pending = Some(WorkspaceDecode::new(0, Ok(rx)));
        tx
    };
    let pump = || super::super::scheduler::step(
        &lua, &scheduler, Instant::now(), Duration::from_millis(50)
    );
    queue().send(Some(4.)).unwrap();
    lua.load("s:Play()").exec()?;
    step(&lua, &ctx, 0.5)?;
    pump();
    lua.load(r#"
        s:Pause()
        counts = {SoundId=0, AudioContent=0, IsLoaded=0, TimeLength=0, TimePosition=0, Playing=0}
        for key in counts do
            s:GetPropertyChangedSignal(key):Connect(function() counts[key] += 1 end)
        end
        s.SoundId = s.SoundId
        s.AudioContent = s.AudioContent
        assert(s.IsLoaded and s.TimeLength == 4 and s.TimePosition == .5)
        s.AudioContent = Content.fromUri("rbxasset://workspace/new.mp3")
        assert(s.SoundId == "rbxasset://workspace/new.mp3")
        assert(not s.IsLoaded and s.TimeLength == 0 and s.TimePosition == 0)
    "#).exec()?;
    pump();
    for key in ["TimePosition", "TimeLength"] {
        assert_eq!(world::get_property(&ctx, &id, key)?.as_f64(), Some(0.));
    }
    assert_eq!(world::get_property(&ctx, &id, "IsLoaded")?, json!(false));
    let old = queue();
    lua.load(r#"
        for key, n in counts do assert(n == (key == "Playing" and 0 or 1), key .. ":" .. n) end
        s:Play()
        s.SoundId = "rbxassetid://123"
        assert(s.AudioContent == Content.fromUri(s.SoundId))
    "#).exec()?;
    assert!(old.send(Some(5.)).is_err());
    pump();
    lua.load("assert(counts.SoundId == 2 and counts.AudioContent == 2 and not s.Playing)").exec()
}

#[test]
fn sound_deferred_play_obeys_latest_intent_and_decoder_failure() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        starts, changes, loads = {}, {}, 0
        function make(name)
            local s = Instance.new("Sound", workspace)
            s.SoundId = "rbxasset://workspace/" .. name .. ".mp3"
            s.Played:Connect(function() table.insert(starts, name .. ":play") end)
            s.Resumed:Connect(function() table.insert(starts, name .. ":resume") end)
            s.Loaded:Connect(function() loads += 1 end)
            s:GetPropertyChangedSignal("Playing"):Connect(function()
                table.insert(changes, name)
            end)
            return s
        end
        cancel, keep, failed, restart = make("cancel"), make("keep"), make("failed"), make("restart")
    "#).exec()?;
    let mut decoders = Vec::new();
    for name in ["cancel", "keep", "failed", "restart"] {
        let value: Value = lua.globals().get(name)?;
        let index = sound_state(&lua, &ctx, &world::instance_id(&value).unwrap())?;
        let (tx, rx) = mpsc::channel();
        let mut store = ensure_store(&lua);
        store.sounds[index].attempted = true;
        store.sounds[index].pending = Some(WorkspaceDecode::new(0, Ok(rx)));
        decoders.push(tx);
    }
    lua.load(r#"
        cancel:Play()
        cancel.Playing = false
        keep:Play()
        keep.Playing = true
        failed.Playing = true
        restart.Playing = true
        restart:Stop()
        restart.Playing = true
    "#).exec()?;
    for (i, tx) in decoders.into_iter().enumerate() {
        tx.send((i != 2).then_some(1.)).unwrap();
    }
    step(&lua, &ctx, 0.25)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        assert(cancel.IsLoaded and not cancel.Playing and cancel.TimePosition == 0)
        assert(keep.Playing and keep.TimePosition == .25)
        assert(not failed.IsLoaded and not failed.Playing)
        failed:Play()
        failed:Resume()
        assert(not failed.Playing)
        assert(restart.Playing and restart.TimePosition == .25)
        assert(loads == 3 and table.concat(starts, ",") == "keep:play,restart:resume")
        assert(table.concat(changes, ",") == "keep,restart", table.concat(changes, ","))
    "#).exec()
}

#[test]
fn workspace_sound_results_survive_voice_reclamation() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    lua.load(r#"
        provider = game:GetService("ContentProvider")
        states = Enum.AssetFetchStatus
        held = {}
        for i=1,512 do
            local s = Instance.new("Sound", workspace)
            s.SoundId = "rbxasset://workspace/clip" .. i .. ".wav"
            held[i] = s
            s:Play()
        end
    "#).exec()?;
    {
        let mut store = ensure_store(&lua);
        assert_eq!(store.sounds.len(), 512);
        for (i, sound) in store.sounds.iter_mut().enumerate() {
            let (tx, rx) = mpsc::channel();
            sound.pending = Some(WorkspaceDecode::new(0, Ok(rx)));
            tx.send((i % 2 == 0).then_some(0.5)).unwrap();
        }
    }
    step(&lua, &ctx, 1.)?;
    lua.load(r#"
        local nextClip = Instance.new("Sound", workspace)
        nextClip:Play()
        assert(nextClip.Playing)
        nextClip:Stop()
        assert(provider:GetAssetFetchStatus(held[1].SoundId) == states.Success)
        assert(provider:GetAssetFetchStatus(held[2].SoundId) == states.Failure)
        assert(held[1].IsLoaded and held[1].TimeLength == .5)
        held[2]:Play()
        assert(not held[2].Playing)
        held[1]:Play()
    "#).exec()?;
    step(&lua, &ctx, 0.25)?;
    lua.load("assert(held[1].TimePosition == .25 and held[1].Playing)").exec()?;
    assert_eq!(ensure_store(&lua).sounds.len(), 1);
    Ok(())
}

#[test]
fn content_status_shares_audio_result_across_sounds() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        provider = game:GetService("ContentProvider")
        states = Enum.AssetFetchStatus
        ref = "rbxasset://workspace/test-tone.mp3"
        received = {}
        provider:GetAssetFetchStatusChangedSignal(ref):Connect(function(state)
            table.insert(received, state)
        end)
        for _, name in {"first", "second"} do
            local sound = Instance.new("Sound", workspace)
            sound.Name = name
            sound.SoundId = ref
        end
    "#).exec()?;
    // Feed the two decoder channels in different frames, without file IO.
    let mut senders = Vec::new();
    for name in ["first", "second"] {
        let value: Value = lua.load(format!("return workspace.{name}")).eval()?;
        let index = sound_state(&lua, &ctx, &world::instance_id(&value).unwrap())?;
        let (tx, rx) = mpsc::channel();
        ensure_store(&lua).sounds[index].pending = Some(WorkspaceDecode::new(0, Ok(rx)));
        senders.push(tx);
    }
    lua.load("assert(provider.RequestQueueSize == 1)").exec()?;
    senders[0].send(None).unwrap();
    step(&lua, &ctx, 0.01)?;
    lua.load("assert(provider:GetAssetFetchStatus(ref) == states.Loading)").exec()?;
    lua.load("assert(provider.RequestQueueSize == 1)").exec()?;
    senders[1].send(Some(0.5)).unwrap();
    step(&lua, &ctx, 0.01)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        assert(provider:GetAssetFetchStatus(ref) == states.Success)
        assert(#received == 1 and received[1] == states.Success)
        assert(provider.RequestQueueSize == 0)
    "#).exec()
}

#[test]
fn animation_load_uses_received_content_when_legacy_id_is_empty() {
    let (lua, ctx) = animation_content_test_world("", "rbxassetid://12345");
    lua.load("track=animator:LoadAnimation(workspace.IncomingAnimation)")
        .exec()
        .unwrap();
    let requests = ctx.borrow().effects["animation_requests"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["reference"], "rbxassetid://12345");
}

#[test]
fn animation_tag_tracks_shared_clip_and_live_tracks() {
    let (lua, _ctx) = animation_content_test_world("", "");
    let bytes = || lua.load("return stats():GetMemoryUsageMbForTag('Animation') * 1048576")
        .eval::<usize>().unwrap();
    let baseline = bytes();
    lua.load("t=animator:LoadAnimation(workspace.IncomingAnimation)").exec().unwrap();
    let track = bytes();
    assert!(track > baseline);
    let clip = Rc::new(animation_clip::Clip::compile(&json!({
        "length":1., "rig_data":[{"name":"a".repeat(4096)}],
        "keyframes":[{"time":0.,"poses":[]}]
    })).unwrap());
    ensure_store(&lua).animation_clips.insert("one".into(), clip.clone());
    let single = bytes();
    assert!(single >= track + 4096);
    ensure_store(&lua).animation_clips.insert("two".into(), clip);
    assert!(bytes() - single < 4096);
}

#[test]
fn animation_load_accepts_an_empty_reference_as_an_empty_track() {
    let (lua, ctx) = animation_content_test_world("", "");
    let reference: String = lua
        .load("return animator:LoadAnimation(workspace.IncomingAnimation).Animation.AnimationId")
        .eval()
        .unwrap();
    assert_eq!(reference, "");
    // An empty reference needs no asset request.
    assert!(ctx.borrow().effects.get("animation_requests").is_none());
}

#[test]
fn animation_player_controls_advance_registered_clips() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        local seq=Instance.new("KeyframeSequence")
        for i=0,1 do
            local k=Instance.new("Keyframe",seq)
            k.Time=i
            Instance.new("Pose",k).Name="Root"
        end
        local uri=game:GetService("AnimationClipProvider"):RegisterAnimationClip(seq)
        p=Instance.new("AnimationPlayer",workspace)
        p.AnimationContent=Content.fromUri(uri)
        p.AutoPlay=false
        events={}
        p.Stopped:Connect(function() table.insert(events,"stop") end)
        p.Ended:Connect(function() table.insert(events,"end") end)
        p.Speed=2
        p:Play()
        assert(p.IsPlaying)
    "#).exec()?;
    step(&lua,&ctx,0.25)?;
    lua.load("assert(p.TimePosition==.5,tostring(p.TimePosition)); p:Pause()").exec()?;
    step(&lua,&ctx,0.3)?;
    lua.load("assert(not p.IsPlaying and p.TimePosition==.5); p:Play()").exec()?;
    step(&lua,&ctx,0.375)?;
    lua.load("assert(p.TimePosition==.25); p.Speed=-1").exec()?;
    step(&lua,&ctx,0.5)?;
    lua.load("assert(p.TimePosition==.75); p.Loop=false").exec()?;
    step(&lua,&ctx,1.)?;
    lua.load("assert(not p.IsPlaying and p.TimePosition==0); p.Speed=1; p:Play()").exec()?;
    step(&lua,&ctx,0.25)?;
    lua.load("assert(p.TimePosition==.25); p:Stop(); p:Stop(); assert(not p.IsPlaying and p.TimePosition==0)").exec()?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load("assert(table.concat(events,',')=='end,stop',table.concat(events,',')); p:Play()").exec()?;
    step(&lua,&ctx,1.)?;
    lua.load("assert(not p.IsPlaying and p.TimePosition==1); p:Play()").exec()?;
    step(&lua,&ctx,0.125)?;
    lua.load("assert(p.IsPlaying and p.TimePosition==.125); p:Destroy()").exec()?;
    assert!(ensure_store(&lua).players.is_empty());
    Ok(())
}

#[test]
fn animation_player_parameters_are_typed_isolated_and_released() -> mlua::Result<()> {
    let (lua, _) = animation_content_test_world("", "");
    lua.load(r#"
        local p = Instance.new("AnimationPlayer", workspace)
        local q = Instance.new("AnimationPlayer", workspace)
        p:SetAttribute("Speed", 4)
        for _, v in {false, 0, "Run", Vector3.new(1,2,3), CFrame.new(4,5,6), Enum.Material.Wood} do
            p:SetParameter("Speed", v)
            assert(p:GetParameter("Speed") == v and q:GetParameter("Speed") == nil)
        end
        assert(p:GetAttribute("Speed") == 4)
        assert(not pcall(function() p:SetParameter("Speed", workspace) end))
        assert(p:GetParameter("Speed") == Enum.Material.Wood)
        p:SetParameter("Speed", nil)
        assert(p:GetParameter("Speed") == nil)
        q:SetParameter("Weight", 0/0)
        assert(q:GetParameter("Weight") == 0)
        q:Destroy()
    "#).exec()?;
    assert!(ensure_store(&lua).player_parameters.is_empty());
    Ok(())
}

#[test]
fn tween_clone_is_detached_and_has_independent_properties_and_signals() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        target = Instance.new("NumberValue", workspace)
        original = game:GetService("TweenService"):Create(target, TweenInfo.new(.25), {Value=12})
        original.Name = "Slide"
        original:AddTag("Motion")
        original:SetAttribute("Rank", 1)
        original:Play()
        local clone = original:Clone()
        assert(clone ~= original and clone:IsA("Tween") and clone.Name == "Slide")
        assert(clone.Instance == nil and clone.Parent == nil and original.Instance == target)
        assert(clone:HasTag("Motion") and clone:GetAttribute("Rank") == 1)
        clone:RemoveTag("Motion")
        clone:SetAttribute("Rank", 2)
        clone.Name = "Other"
        assert(original:HasTag("Motion") and original:GetAttribute("Rank") == 1)
        assert(original.Name == "Slide")
        destroyed = 0
        original.Destroying:Connect(function() destroyed += 100 end)
        clone.Destroying:Connect(function() destroyed += 1 end)
        clone:Play()
        clone:Destroy()
        original.Archivable = false
        assert(original:Clone() == nil)
        assert(original.PlaybackState == Enum.PlaybackState.Playing)
    "#).exec()?;
    step(&lua, &ctx, 0.5)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load("assert(target.Value == 12 and destroyed == 1)").exec()
}

#[test]
fn playback_instance_properties_notify_once_and_survive_handle_recreation() -> mlua::Result<()> {
    let (lua, _ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        tween = game:GetService("TweenService"):Create(workspace, TweenInfo.new(), {})
        local track = animator:LoadAnimation(workspace.IncomingAnimation)
        assert(tween.Name == "Tween" and track.Name == "IncomingAnimation")
        counts = {}
        for i, obj in {tween, track} do
            assert(obj.Archivable)
            local log = {Name = 0, Archivable = 0, specific = 0}
            counts[i] = log
            obj.Changed:Connect(function(key)
                if log[key] then log[key] += 1 end
            end)
            for _, key in {"Name", "Archivable"} do
                obj:GetPropertyChangedSignal(key):Connect(function()
                    log.specific += 1
                end)
            end
            for n = 1, 2 do
                obj.Name = "Renamed"..i
                obj.Archivable = false
            end
            assert(tostring(obj) == obj.Name and obj:GetFullName() == obj.Name)
        end
        track:Play(0)
    "#).exec()?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.gc_collect()?;
    lua.gc_collect()?;
    lua.load(r#"
        for _, log in counts do
            assert(log.Name == 1 and log.Archivable == 1 and log.specific == 2)
        end
        local track = animator:GetPlayingAnimationTracks()[1]
        assert(track.Name == "Renamed2" and not track.Archivable)
        assert(not tween.Archivable and tween.ClassName == "Tween")
        tween.Name = "Tween"
        assert(tween:GetFullName() == "Tween" and tostring(tween) == "Tween")
    "#).exec()
}

#[test]
fn playback_tags_are_local_and_shared_with_collection_service() -> mlua::Result<()> {
    let (lua, _ctx) = animation_content_test_world("", "");
    lua.load(r#"
        local cs = game:GetService("CollectionService")
        tween = game:GetService("TweenService"):Create(workspace, TweenInfo.new(), {})
        assert(not pcall(cs.AddTag, cs, {}, "Playback"))
        assert(not pcall(cs.GetTags, cs, "not an instance"))
        local track = animator:LoadAnimation(workspace.IncomingAnimation)
        for _, obj in {tween, track} do
            assert(#obj:GetTags() == 0 and not cs:HasTag(obj, "Playback"))
            obj:AddTag("Playback")
            obj:AddTag("Playback")
            cs:AddTag(obj, "Other")
            assert(obj:HasTag("Other") and cs:HasTag(obj, "Playback"))
            assert(#cs:GetTagged("Playback") == 0)
            local copy = cs:GetTags(obj)
            assert(#copy == 2)
            table.clear(copy)
            assert(#obj:GetTags() == 2)
            cs:RemoveTag(obj, "Other")
            obj:RemoveTag("Other")
            assert(not obj:HasTag("Other"))
            assert(not pcall(obj.AddTag, obj, nil))
            assert(not pcall(obj.AddTag, obj, "bad\0tag"))
            assert(not cs:HasTag(obj, nil))
        end
        tween:RemoveTag("Playback")
        assert(not cs:HasTag(tween, "Playback") and track:HasTag("Playback"))
        track:Play(0)
    "#).exec()?;
    lua.gc_collect()?;
    lua.gc_collect()?;
    lua.load(r#"
        local t = animator:GetPlayingAnimationTracks()[1]
        assert(t:HasTag("Playback") and #t:GetTags() == 1)
    "#).exec()
}

#[test]
fn playback_attributes_survive_handle_gc_and_notify_only_on_change() -> mlua::Result<()> {
    let (lua, _ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        events = {}
        function exercise(obj, prefix)
            obj.AttributeChanged:Connect(function(name)
                table.insert(events, prefix .. name)
            end)
            obj:GetAttributeChangedSignal("Tint"):Connect(function(...)
                assert(select('#', ...) == 0)
                table.insert(events, prefix .. "specific")
            end)
            assert(next(obj:GetAttributes()) == nil)
            assert(not pcall(obj.SetAttribute, obj, "bad name", true))
            assert(not pcall(obj.SetAttribute, obj, "RBXHidden", true))
            assert(not pcall(obj.SetAttribute, obj, "bad", {}))
            obj:SetAttribute("Tint", Color3.new(1, 0, 0))
            obj:SetAttribute("Tint", Color3.new(1, 0, 0))
            local copy = obj:GetAttributes()
            copy.Tint = false
            assert(obj:GetAttribute("Tint") == Color3.new(1, 0, 0))
            obj:SetAttribute("Tint", nil)
            obj:SetAttribute("Tint", nil)
            obj:SetAttribute("Saved", 42)
        end
        tween = game:GetService("TweenService"):Create(workspace, TweenInfo.new(), {})
        exercise(tween, "tw")
        local track = animator:LoadAnimation(workspace.IncomingAnimation)
        exercise(track, "tr")
        track:Play(0)
    "#).exec()?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.gc_collect()?;
    lua.gc_collect()?;
    lua.load(r#"
        assert(animator:GetPlayingAnimationTracks()[1]:GetAttribute("Saved") == 42)
        assert(tween:GetAttribute("Saved") == 42)
        assert(table.concat(events, ",") ==
            "twTint,twspecific,twTint,twspecific,twSaved,trTint,trspecific,trTint,trspecific,trSaved",
            table.concat(events, ","))
    "#).exec()
}

#[test]
fn animation_track_parameters_are_per_track_and_independent_from_attributes() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    lua.load(
        r#"
        local first = animator:LoadAnimation(workspace.IncomingAnimation)
        local other = animator:LoadAnimation(workspace.IncomingAnimation)
        assert(first:GetParameter("Speed") == nil and next(first:GetParameterDefaults()) == nil)
        first:SetAttribute("Speed", 11)
        first:SetParameter("Speed", 6.5)
        first:SetParameter("Run", false)
        first:SetParameter("State", "Running")
        first:SetParameter("Input", Vector3.new(1, 2, 3))
        assert(first:GetParameter("Speed") == 6.5 and first:GetAttribute("Speed") == 11)
        assert(first:GetParameter("Run") == false and first:GetParameter("State") == "Running")
        assert(first:GetParameter("Input") == Vector3.new(1, 2, 3))
        assert(other:GetParameter("Speed") == nil and next(first:GetParameterDefaults()) == nil)
        first:Play(0)
        local active = animator:GetPlayingAnimationTracks()[1]
        assert(active:GetParameter("Speed") == 6.5)
        active:SetParameter("Speed", 9)
        assert(first:GetParameter("Speed") == 9)
        first:Stop(0)
        for _, n in {0/0, math.huge, -math.huge} do
            first:SetParameter("Speed", n)
            assert(first:GetParameter("Speed") == 0)
        end
        assert(not pcall(function() first:SetParameter() end))
        assert(not pcall(function() first:GetParameter() end))
    "#,
    )
    .exec()?;
    let messages = super::super::source_helpers::drain_console(&lua);
    assert_eq!(messages.iter().filter(|(kind, line)| kind == "warn" && line.contains("Speed")).count(), 3);
    assert!(ctx.borrow().effects.get("animation_requests").is_none());
    Ok(())
}

#[test]
fn animation_track_default_speed_and_weight_restore_after_adjustment() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    lua.load(
        r#"
        track = animator:LoadAnimation(workspace.IncomingAnimation)
        track:Play(0,0.2,0.5)
        track:AdjustSpeed()
        track:AdjustWeight()
        assert(track.Speed == 1 and track.WeightTarget == 1)
        assert(math.abs(track.WeightCurrent - 0.2) < 1e-5)
    "#,
    )
    .exec()?;
    step(&lua, &ctx, 0.05)?;
    lua.load(
        r#"
        assert(math.abs(track.WeightCurrent - 0.6) < 1e-5)
        track:AdjustSpeed(-2)
        track:AdjustWeight(0.4,0)
        assert(track.Speed == -2 and math.abs(track.WeightCurrent - 0.4) < 1e-5)
        track:AdjustWeight(nil, 0)
        assert(track.WeightCurrent == 1)
    "#,
    )
    .exec()
}

#[test]
fn local_graph_registration_snapshots_typed_parameter_defaults() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    lua.load(
        r#"
        local graph = Instance.new("AnimationGraphDefinition")
        graph.Loop = true
        graph.Priority = Enum.AnimationPriority.Action2
        graph:SetAttribute("Speed", 8)
        graph:SetAttribute("Stand", false)
        graph:SetAttribute("Direction", Vector3.xAxis)
        local provider = game:GetService("AnimationClipProvider")
        local a = Instance.new("Animation")
        a.AnimationId = provider:RegisterAnimationClip(graph)
        assert(game:GetService("ContentProvider"):GetAssetFetchStatus(a.AnimationId) == Enum.AssetFetchStatus.Success)
        graph.Loop = false
        graph.Priority = Enum.AnimationPriority.Idle
        graph:SetAttribute("Speed", 16)
        local b = Instance.new("Animation")
        b.AnimationId = provider:RegisterActiveAnimationClip(graph)
        local first = animator:LoadAnimation(a)
        assert(first.Looped and first.Priority == Enum.AnimationPriority.Action2)
        local other = animator:LoadAnimation(b)
        assert(not other.Looped and other.Priority == Enum.AnimationPriority.Idle)
        local defaults = first:GetParameterDefaults()
        assert(defaults.Speed == 8 and defaults.Stand == false and defaults.Direction == Vector3.xAxis)
        defaults.Speed = 0
        assert(first:GetParameter("Speed") == nil)
        first:SetParameter("Speed", 2)
        assert(first:GetParameterDefaults().Speed == 8 and first:GetParameter("Speed") == 2)
        assert(animator:LoadAnimation(b):GetParameterDefaults().Speed == 16)
        assert(not pcall(function() game:GetService("KeyframeSequenceProvider"):RegisterKeyframeSequence(graph) end))
    "#,
    )
    .exec()?;
    assert!(ctx.borrow().effects.get("animation_requests").is_none());
    Ok(())
}

#[test]
fn plain_clip_loop_boundaries_and_large_clock_steps() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("rbxassetid://12345", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        function newTrack(speed)
            local t = animator:LoadAnimation(workspace.IncomingAnimation)
            t:Play(0, 1, speed)
            return t
        end
        forward = newTrack(1)
        reverse = newTrack(-1)
        function watch(track)
            local events = {}
            track:GetMarkerReachedSignal("hit"):Connect(function(v) table.insert(events, v) end)
            track.DidLoop:Connect(function() table.insert(events, "loop") end)
            return events
        end
        f, r = watch(forward), watch(reverse)
    "#).exec()?;
    complete_animation_requests(&lua, &json!([{"reference":"rbxassetid://12345","clip":{
        "version":1,"kind":"KeyframeSequence","length":1.0,"looped":true,"priority":null,
        "keyframes":[
            {"time":0.0,"name":"Keyframe","markers":[{"name":"hit","value":"a"}]},
            {"time":1.0,"name":"Keyframe","markers":[{"name":"hit","value":"b"}]}
        ]}}]))?;
    lua.load("reverse.TimePosition = 1").exec()?;
    step(&lua, &ctx, 2.)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        assert(table.concat(f, ",") == "a,b,loop,a,b,loop,a", table.concat(f, ","))
        assert(table.concat(r, ",") == "a,loop,b,a,loop,b", table.concat(r, ","))
    "#).exec()?;
    step(&lua, &ctx, 0.125)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        assert(#f == 7 and #r == 6)
        forward:Destroy()
        reverse:Destroy()
        fast = newTrack(1000)
        back = newTrack(-1000)
        back.TimePosition = 1
        observed = newTrack(1000)
        positions = 0
        observed:GetPropertyChangedSignal("TimePosition"):Connect(function() positions += 1 end)
        observed.Stopped:Connect(function() positions = -100 end)
        counted = newTrack(-300)
        counted.TimePosition = 1
        count = 0
        counted.DidLoop:Connect(function() count += 1 end)
        extreme = newTrack(100000)
        extreme:GetMarkerReachedSignal("hit"):Once(function(v) firstHit = v end)
        once = newTrack(1000)
        once.Looped = false
        hits = watch(once)
    "#).exec()?;
    step(&lua, &ctx, 1.00025)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        assert(fast.IsPlaying and math.abs(fast.TimePosition - .25) < .00001)
        assert(back.IsPlaying and math.abs(back.TimePosition - .75) < .00001)
        assert(observed.IsPlaying and observed.TimePosition == fast.TimePosition and positions == 1)
        assert(counted.IsPlaying and math.abs(counted.TimePosition - .925) < .00001)
        assert(count == 300, tostring(count))
        assert(extreme.IsPlaying and firstHit == "a")
        assert(math.abs(extreme.TimePosition) < .00001 or math.abs(extreme.TimePosition - 1) < .00001)
        assert(not once.IsPlaying and once.TimePosition == 1 and table.concat(hits, ",") == "a,b")
    "#).exec()
}

#[test]
fn unrelated_markers_do_not_starve_repeated_subscriptions() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("rbxassetid://12345", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        track = animator:LoadAnimation(workspace.IncomingAnimation)
        track:Play(0, 1, 500)
        hits = {}
        track:GetMarkerReachedSignal("hit"):Connect(function(v) table.insert(hits, v) end)
    "#).exec()?;
    let mut markers = vec![json!({"name":"noise","value":"x"}); 256];
    markers[1] = json!({"name":"hit","value":"A"});
    markers[255] = json!({"name":"hit","value":"B"});
    complete_animation_requests(&lua, &json!([{"reference":"rbxassetid://12345","clip":{
        "version":1,"kind":"KeyframeSequence","length":1.0,"looped":true,"priority":null,
        "keyframes":[{"time":0.5,"name":"Keyframe","markers":markers}]
    }}]))?;
    step(&lua, &ctx, 1.)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_secs(1));
    lua.load(r#"
        assert(table.concat(hits) == string.rep("AB", 500), #hits)
        track:GetMarkerReachedSignal("noise"):Once(function(v) fresh = v end)
    "#).exec()?;
    step(&lua, &ctx, 0.0015)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_secs(1));
    lua.load("assert(fresh == 'x' and #hits == 1002)").exec()
}

#[test]
fn silent_pose_frames_do_not_starve_marker_or_keyframe_listeners() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("rbxassetid://12345", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        track = animator:LoadAnimation(workspace.IncomingAnimation)
        track:Play(0, 1, 500)
        hits, names = 0, 0
        track:GetMarkerReachedSignal("hit"):Connect(function(v) hits += 1 end)
        track.KeyframeReached:Connect(function(v) names += 1 end)
    "#).exec()?;
    let mut frames = (0..256).map(|i| json!({
        "time":i as f64 / 256., "name":"Keyframe", "markers":[]
    })).collect::<Vec<_>>();
    frames[40]["name"] = json!("Footstep");
    frames[192]["markers"] = json!([{"name":"hit","value":"x"}]);
    complete_animation_requests(&lua, &json!([{"reference":"rbxassetid://12345","clip":{
        "version":1,"kind":"KeyframeSequence","length":1.0,"looped":true,"priority":null,
        "keyframes":frames
    }}]))?;
    step(&lua, &ctx, 1.)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_secs(1));
    lua.load("assert(hits == 500 and names == 500, hits .. '/' .. names)").exec()
}

#[test]
fn sparse_event_index_preserves_reverse_ties_and_boundary_exclusion() {
    let rows = (0..12).map(|i| json!({
        "time": i / 4,
        "name": if i == 4 || i == 6 { "Step" } else { "Keyframe" },
        "markers": if i == 5 || i == 8 { json!([{"name":"hit","value":"x"}]) } else { json!([]) }
    })).collect::<Vec<_>>();
    let clip = animation_clip::Clip::compile(&json!({"length":2.,"keyframes":rows})).unwrap();
    assert_eq!(clip.event_indices().unwrap(), &[4, 5, 6, 8]);
    for (from, to, forward, include, expected) in [
        (2., 1., false, true, vec![8, 6, 5, 4]),
        (2., 1., false, false, vec![6, 5, 4]),
        (1., 2., true, false, vec![8]),
        (1., 1., true, true, vec![4, 5, 6]),
        (1., 1., false, false, vec![]),
    ] {
        let actual = crossed_frames(&clip, from, to, forward, include)
            .map(|frame| clip.keyframes().iter().position(|f| std::ptr::eq(f, frame)).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }
}

#[test]
fn keyframe_ranges_match_linear_crossings_in_both_directions() {
    let rows: Vec<_> = [0., 0., 0.5, 1., 1., 2., 2.].into_iter().enumerate()
        .map(|(i,time)| json!({"name":i.to_string(),"time":time,"poses":[]}))
        .collect();
    let clip = animation_clip::Clip::compile(&json!({"length":2.,"keyframes":rows})).unwrap();
    let frames = clip.keyframes();
    for from in [0., 0.25, 0.5, 1., 1.5, 2.] {
        for to in [0., 0.25, 0.5, 1., 1.5, 2.] {
            for forward in [true, false] {
                for start in [true, false] {
                    let mut expected: Vec<_> = frames.iter().filter(|f| {
                        let initial = start && f.time == from;
                        if forward { (initial || f.time > from) && f.time <= to }
                        else { (initial || f.time < from) && f.time >= to }
                    }).map(|f| &f.name).collect();
                    if !forward { expected.reverse(); }
                    let actual: Vec<_> = crossed_frames(&clip, from, to, forward, start)
                        .map(|f| &f.name).collect();
                    assert_eq!(actual, expected, "{from} -> {to}, forward={forward}, start={start}");
                }
            }
        }
    }
}

#[test]
fn animation_response_drives_keyframe_and_marker_signals() {
    let (lua, ctx) = animation_content_test_world("rbxassetid://test", "");
    let animator = world::instance_id(&lua.globals().get::<Value>("animator").unwrap()).unwrap();
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler).unwrap();
    let reached = Rc::new(Cell::new(false));
    let marker = reached.clone();
    let callback = lua
        .create_function(move |_, value: String| {
            if value == "left" {
                marker.set(true)
            }
            Ok(())
        })
        .unwrap();
    super::super::signals::connect_owned(
        &lua,
        &ctx,
        "track-test",
        "marker:step",
        callback,
        "test",
        false,
    )
    .unwrap();
    let reference = "rbxassetid://test";
    ensure_store(&lua)
        .animation_requested
        .insert(reference.into());
    let clip = json!({"version":1,"kind":"KeyframeSequence","length":2.0,"looped":false,"priority":null,"keyframes":[
        {"time":0.0,"name":"Keyframe","markers":[]},
        {"time":1.0,"name":"Footstep","markers":[{"name":"step","value":"left"}]}
    ]});
    complete_animation_requests(&lua, &json!([{"reference":reference,"clip":clip}])).unwrap();
    let track = Rc::new(RefCell::new(TrackState {
        archivable: true,
        tags: Default::default(),
        destroyed: false,
        retired: false,
        attributes: None,
        emote: false,
        id: "track-test".into(),
        parameters: None,
        targets: None,
        name: "Animation".into(),
        world: ctx.clone(),
        animator,
        animation: "animation".into(),
        reference: reference.into(),
        graph_source: None,
        position: 0.,
        length: Some(2.),
        playing: true,
        active: true,
        looped: false,
        speed: 1.,
        weight: 1.,
        fade_from: 1.,
        target_weight: 1.,
        fade_elapsed: 0.,
        fade_duration: 0.,
        start_pending: true,
        wrapped: false,
        priority: 1000,
        priority_override: false,
        loop_override: false,
    }));
    ensure_store(&lua).tracks.push(track);
    step(&lua, &ctx, 1.25).unwrap();
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    assert!(reached.get());
    assert_eq!(track_position(&lua), 1.25);
}

fn track_position(lua: &Lua) -> f64 {
    lua.app_data_ref::<Store>().unwrap().tracks[0]
        .borrow()
        .position
}

#[test]
fn tween_service_get_value_evaluates_real_curves_and_validates_inputs() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    super::super::install_bindings(&lua, &ctx).unwrap();

    lua.load(
        r#"
        local ts = game:GetService("TweenService")
        assert(ts:GetValue(0, Enum.EasingStyle.Linear, Enum.EasingDirection.In) == 0)
        assert(ts:GetValue(1, Enum.EasingStyle.Linear, Enum.EasingDirection.Out) == 1)
        assert(ts:GetValue(0.25, Enum.EasingStyle.Linear, Enum.EasingDirection.InOut) == 0.25)
        assert(ts:GetValue(0.5, Enum.EasingStyle.Quad, Enum.EasingDirection.In) == 0.25)
        assert(ts:GetValue(0.5, Enum.EasingStyle.Quad, Enum.EasingDirection.Out) == 0.75)
        assert(ts:GetValue(0.5, Enum.EasingStyle.Cubic, Enum.EasingDirection.In) == 0.125)
        assert(ts:GetValue(0.5, Enum.EasingStyle.Quart, Enum.EasingDirection.In) == 0.0625)
        assert(ts:GetValue(0.5, Enum.EasingStyle.Quint, Enum.EasingDirection.In) == 0.03125)
        -- Back In overshoots negative before rising to 1
        assert(ts:GetValue(0.25, Enum.EasingStyle.Back, Enum.EasingDirection.In) < 0)

        for _, style in ipairs(Enum.EasingStyle:GetEnumItems()) do
            -- Roblox (checked): Bezier and Spring are not GetValue styles.
            if style == Enum.EasingStyle.Bezier or style == Enum.EasingStyle.Spring then
                assert(select(2, pcall(ts.GetValue, ts, 0.5, style, Enum.EasingDirection.In)):find("does not support", 1, true))
                continue
            end
            for _, dir in ipairs(Enum.EasingDirection:GetEnumItems()) do
                local v0 = ts:GetValue(0, style, dir)
                local vm = ts:GetValue(0.5, style, dir)
                local v1 = ts:GetValue(1, style, dir)
                assert(v0 == 0 and v1 == 1 and vm == vm and math.abs(vm) < 10)
            end
        end

        assert(ts:GetValue(0/0, Enum.EasingStyle.Linear, Enum.EasingDirection.In) ~= ts:GetValue(0/0, Enum.EasingStyle.Linear, Enum.EasingDirection.In)) -- NaN (checked)
        assert(ts:GetValue(math.huge, Enum.EasingStyle.Linear, Enum.EasingDirection.In) == 1) -- clamped (checked)
        assert(pcall(function() ts:GetValue("0.5", Enum.EasingStyle.Linear, Enum.EasingDirection.In) end)) -- checked: 0.5
        assert(not pcall(function() ts:GetValue(0.5, Enum.Material.Plastic, Enum.EasingDirection.In) end))
        assert(not pcall(function() ts:GetValue(0.5, Enum.EasingStyle.Linear, Enum.Material.Plastic) end))
        assert(select(2, pcall(function() ts:GetValue(0.5, Enum.EasingStyle.Linear) end)) == "Argument 3 missing or nil")
        assert(ts:GetValue(0.5, Enum.EasingStyle.Linear, Enum.EasingDirection.In, 99) == 0.5) -- extra ignored (checked)
        assert(not pcall(function() ts.GetValue(workspace, 0.5, Enum.EasingStyle.Linear, Enum.EasingDirection.In) end))
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn snapshot_sounds_beyond_512_all_play_together() -> mlua::Result<()> {
    let mut nodes = vec![
        json!({"id":"game","class_name":"DataModel","name":"game"}),
        json!({"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"}),
    ];
    for i in 0..513 {
        let name = format!("clip{i:03}");
        nodes.push(json!({"id":name,"class_name":"Sound","name":name,"parent":"workspace",
            "properties":{"Playing":true,"TimeLength":0.5,"SoundId":"rbxassetid://901"}}));
    }
    let snapshot = json!({"version":1,"sequence":0,"services":{"Workspace":"workspace"},"nodes":nodes});
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    super::super::install_bindings(&lua, &ctx)?;
    // No local voice cap: the 513th replicated Sound starts with the rest
    // instead of waiting for an earlier clip to end.
    step(&lua, &ctx, 0.25)?;
    lua.load("assert(workspace.clip000.TimePosition == .25 and workspace.clip512.TimePosition == .25)").exec()?;
    step(&lua, &ctx, 0.25)?;
    lua.load("assert(not workspace.clip000.Playing and not workspace.clip512.Playing)").exec()
}

#[test]
fn stopped_sounds_release_slots_without_destroying_instances() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    lua.load(r#"
        held = {}
        paused = Instance.new("Sound", workspace)
        paused:Play()
        paused.TimePosition = 1.5
        paused:Pause()
        for i = 1, 600 do
            local s = Instance.new("Sound", workspace)
            s.SoundId = "rbxassetid://" .. i
            s.Volume = .25
            s:Play()
            s:Stop()
            held[i] = s
        end
    "#).exec()?;
    step(&lua, &ctx, 0.1)?;
    assert_eq!(ensure_store(&lua).sounds.len(), 1);
    lua.load(r#"
        assert(paused.TimePosition == 1.5)
        paused:Resume()
        assert(held[1].SoundId == "rbxassetid://1" and held[1].Volume == .25)
        assert(not held[600].Playing and held[600].TimePosition == 0)
        held[1]:Play()
    "#).exec()?;
    step(&lua, &ctx, 0.25)?;
    lua.load("assert(held[1].TimePosition == .25 and paused.TimePosition == 1.75)").exec()
}

#[test]
fn snapshot_sounds_advance_before_first_script_read() -> mlua::Result<()> {
    let snapshot = json!({
        "version": 1, "sequence": 0, "services": {"Workspace":"workspace"},
        "nodes": [
            {"id":"game","class_name":"DataModel","name":"game"},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"},
            {"id":"idle","class_name":"Sound","name":"Idle","parent":"workspace"},
            {"id":"short","class_name":"Sound","name":"Short","parent":"workspace",
             "properties":{"Playing":true,"TimeLength":0.25,"SoundId":"rbxassetid://901"}},
            {"id":"music","class_name":"Sound","name":"Music","parent":"workspace",
             "properties":{"Playing":true,"TimeLength":2.0,"SoundId":"rbxassetid://902",
                "Looped":true,"TimePosition":1.75,"PlaybackSpeed":2.0}}
        ]
    });
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched)?;
    super::super::install_bindings(&lua, &ctx)?;
    step(&lua, &ctx, 0.25)?;
    // The short clip has ended; only the looping track needs a clock.
    assert_eq!(ensure_store(&lua).sounds.len(), 1);
    lua.load(r#"
        assert(not workspace.Short.Playing and workspace.Short.TimePosition == 0)
        assert(workspace.Music.Playing and workspace.Music.TimePosition == .25)
        copy = workspace.Music:Clone()
        copy.Parent = workspace
    "#).exec()?;
    step(&lua, &ctx, 0.25)?;
    lua.load(r#"
        assert(not workspace.Short.Playing)
        assert(workspace.Music.TimePosition == .75)
        assert(copy.Playing and copy.TimePosition == .75, tostring(copy.TimePosition))
    "#).exec()
}

#[test]
fn sound_regions_play_intro_loop_and_release_to_trimmed_end() {
    let snapshot = json!({
        "version": 1, "sequence": 0, "services": {"Workspace":"workspace"},
        "nodes": [
            {"id":"game","class_name":"DataModel","name":"game"},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"},
            {"id":"clip","class_name":"Sound","name":"Clip","parent":"workspace",
             "properties":{"TimeLength": 4.0, "SoundId":"rbxassetid://9001"}},
            {"id":"preset","class_name":"Sound","name":"Preset","parent":"workspace",
             "properties":{"TimeLength": 4.0, "SoundId":"rbxassetid://9002",
                "PlaybackRegionsEnabled":true, "PlaybackRegion":{"$number_range":[1,5]},
                "Looped":true, "LoopRegion":{"$number_range":[0,2]}}}
        ]
    });
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();
    lua.load(r#"
        s = workspace.Clip
        preset = workspace.Preset
        preset:Play()
        assert(preset.TimePosition == 1)
        assert(not pcall(function() s.LoopRegion = 1 end))
        s.PlaybackRegionsEnabled = 1
        assert(s.PlaybackRegionsEnabled == true)
        s.PlaybackRegionsEnabled = false
        s.PlaybackRegion = NumberRange.new(.5, 3)
        s.LoopRegion = NumberRange.new(1, 2)
        s.Looped = true
        s:Play()
        assert(s.TimePosition == 0)
        s.PlaybackRegionsEnabled = true
        s:Play()
        assert(s.TimePosition == .5)
        s.DidLoop:Connect(function(_, n) loops = n end)
        s.Ended:Connect(function() ended = true end)
    "#).exec().unwrap();
    step(&lua, &ctx, 2.75).unwrap();
    lua.load("assert(preset.TimePosition == 1.75); preset:Stop()").exec().unwrap();
    let pump = || assert!(super::super::scheduler::step(
        &lua, &sched, Instant::now(), Duration::from_millis(50)
    ).errors.is_empty());
    pump();
    lua.load("assert(s.TimePosition == 1.25 and loops == 2); s:Pause()").exec().unwrap();
    step(&lua, &ctx, 1.).unwrap();
    lua.load("s:Resume(); assert(s.TimePosition == 1.25); s.Looped = false").exec().unwrap();
    step(&lua, &ctx, 1.75).unwrap();
    pump();
    lua.load(r#"
        assert(ended and not s.IsPlaying and s.TimePosition == 0)
        s.PlaybackRegion = NumberRange.new(1, 2)
        s.LoopRegion = NumberRange.new(1.5)
        s.Looped = true
        s:Play()
        assert(s.TimePosition == 1)
    "#).exec().unwrap();
    step(&lua, &ctx, 1.25).unwrap();
    lua.load("assert(s.TimePosition == 1.25); s.PlaybackRegionsEnabled = false").exec().unwrap();
    step(&lua, &ctx, 1.).unwrap();
    lua.load("assert(s.TimePosition == 2.25)").exec().unwrap();
}

#[test]
fn sound_session_playback_advances_time_and_fires_all_lifecycle_signals() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "timed_sound", "class_name": "Sound", "name": "TimedSound", "parent": "workspace",
             "properties": {"SoundId": "rbxassetid://9001", "TimeLength": 1.0, "Volume": 0.5, "PlaybackSpeed": 1.0, "Looped": true}}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();

    // 1. Session-timed Sound created via Instance.new (unknown asset duration)
    lua.load(
        r#"
        s = Instance.new("Sound", workspace)
        s.SoundId = "rbxassetid://4242"
        assert(s.IsPlaying == false and s.Playing == false and s.IsPaused == true)
        assert(s.Volume == 0.5 and s.PlaybackSpeed == 1.0 and s.Looped == false and s.TimeLength == 0)

        -- Read-only guards and writable bounds
        assert(not pcall(function() s.IsPlaying = true end))
        assert(not pcall(function() s.IsPaused = false end))
        assert(not pcall(function() s.TimeLength = 5 end))
        assert(not pcall(function() s.IsLoaded = true end))
        s.Volume = -0.1; assert(s.Volume == 0, "Volume clamps at 0")
        s.Volume = 10.1; assert(s.Volume == 10, "Volume clamps at 10")
        s.PlaybackSpeed = -1; assert(s.PlaybackSpeed == 0, "PlaybackSpeed clamps at 0")
        s.TimePosition = -1; assert(s.TimePosition == 0, "TimePosition clamps at 0")

        s.Volume = 0.75
        s.PlaybackSpeed = 2.0
        s.TimePosition = 0.25
        assert(math.abs(s.Volume - 0.75) < 1e-6 and s.PlaybackSpeed == 2.0 and s.TimePosition == 0.25)

        events = {}
        s.Played:Connect(function(id) table.insert(events, "played:" .. id) end)
        s.Paused:Connect(function(id) table.insert(events, "paused:" .. id) end)
        s.Resumed:Connect(function(id) table.insert(events, "resumed:" .. id) end)
        s.Stopped:Connect(function(id) table.insert(events, "stopped:" .. id) end)

        s:Play()
        assert(s.IsPlaying == true and s.Playing == true and s.IsPaused == false)
        assert(s.TimePosition == 0.25)
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 0.5).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    lua.load(
        r#"
        -- Advanced 0.5s * 2.0x speed = +1.0s -> 1.25s
        assert(math.abs(s.TimePosition - 1.25) < 1e-6)
        s:Pause()
        assert(s.IsPlaying == false and s.Playing == false and s.IsPaused == true)
    "#,
    )
    .exec()
    .unwrap();

    // Paused sound does not advance
    step(&lua, &ctx, 1.0).unwrap();
    lua.load(
        r#"
        assert(math.abs(s.TimePosition - 1.25) < 1e-6)
        s:Resume()
        assert(s.IsPlaying == true and s.Playing == true and s.IsPaused == false)
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 0.25).unwrap();
    lua.load(
        r#"
        assert(math.abs(s.TimePosition - 1.75) < 1e-6)
        s:Stop()
        assert(s.IsPlaying == false and s.Playing == false and s.IsPaused == true and s.TimePosition == 0)
    "#,
    )
    .exec()
    .unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    let log: String = lua.load("return table.concat(events, ',')").eval().unwrap();
    assert_eq!(
        log,
        "played:rbxassetid://4242,paused:rbxassetid://4242,resumed:rbxassetid://4242,stopped:rbxassetid://4242"
    );

    // 2. Finite-duration Sound fires DidLoop when Looped=true and Ended when Looped=false
    lua.load(
        r#"
        t = workspace.TimedSound
        assert(t.TimeLength == 1.0 and t.Looped == true)
        timed_events = {}
        t.Played:Connect(function(id) table.insert(timed_events, "played:" .. id) end)
        t.DidLoop:Connect(function(id, count) table.insert(timed_events, "loop:" .. id .. ":" .. tostring(count)) end)
        t.Ended:Connect(function(id) table.insert(timed_events, "ended:" .. id) end)
        t:Play()
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 1.25).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    lua.load(
        r#"
        assert(t.IsPlaying == true and math.abs(t.TimePosition - 0.25) < 1e-6)
        t.Looped = false
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 0.8).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    lua.load(
        r#"
        assert(t.IsPlaying == false and t.Playing == false and t.IsPaused == true and t.TimePosition == 0)
    "#,
    )
    .exec()
    .unwrap();
    let timed_log: String = lua
        .load("return table.concat(timed_events, ',')")
        .eval()
        .unwrap();
    assert_eq!(
        timed_log,
        "played:rbxassetid://9001,loop:rbxassetid://9001:1,ended:rbxassetid://9001"
    );
}

#[test]
fn tween_service_interpolates_udim_udim2_rect_vectors_color3_and_bool_but_not_number_range() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {
                "id": "holder",
                "class_name": "Part",
                "name": "Holder",
                "parent": "workspace",
                "properties": {
                    "Transparency": 0.0,
                    "Anchored": false,
                    "Position": {"$vector3": [2.0, 4.0, 6.0]},
                    "Color": {"$color3": [0.2, 0.4, 0.8]},
                    "Grid2": {"$vector2int16": [0, -5]},
                    "Grid3": {"$vector3int16": [10, 0, -3]}
                }
            }
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();

    lua.load(
        r#"
        ts = game:GetService("TweenService")
        info = TweenInfo.new(1.0, Enum.EasingStyle.Linear, Enum.EasingDirection.In)

        corner = Instance.new("UICorner", workspace)
        corner.CornerRadius = UDim.new(0.1, 0)

        frame = Instance.new("Frame", workspace)
        frame.Size = UDim2.new(0.0, 10, 0.2, -5)
        frame.AnchorPoint = Vector2.new(0.0, 0.2)

        img = Instance.new("ImageLabel", workspace)
        img.SliceCenter = Rect.new(0, 10, 20, 50)

        emitter = Instance.new("ParticleEmitter", workspace)
        emitter.Lifetime = NumberRange.new(1, 4)

        holder = workspace.Holder

        t_corner = ts:Create(corner, info, { CornerRadius = UDim.new(0.9, 3) })
        t_frame = ts:Create(frame, info, {
            Size = UDim2.new(1.0, 21, 0.8, 6),
            AnchorPoint = Vector2.new(1.0, 0.8),
        })
        t_rect = ts:Create(img, info, { SliceCenter = Rect.new(10, 30, 60, 90) })
        -- Roblox (checked) does not tween NumberRange.
        assert(select(2, pcall(ts.Create, ts, emitter, info, { Lifetime = NumberRange.new(3, 10) })) ==
            "TweenService:Create property named 'Lifetime' on object 'ParticleEmitter' is not a data type that can be tweened")
        t_holder = ts:Create(holder, info, {
            Transparency = 0.8,
            Anchored = true,
            Position = Vector3.new(10, 12, 14),
            Color = Color3.new(0.6, 0.8, 0.0),
            Grid2 = Vector2int16.new(3, 5),
            Grid3 = Vector3int16.new(20, 3, 4),
        })

        t_corner:Play()
        t_frame:Play()
        t_rect:Play()
        t_holder:Play()
    "#,
    )
    .exec()
    .unwrap();

    // Midpoint (alpha = 0.5): UDim.Offset rounds (1.5 -> 2, 15.5 -> 16, 0.5 -> 1).
    step(&lua, &ctx, 0.5).unwrap();
    lua.load(
        r#"
        assert(math.abs(corner.CornerRadius.Scale - 0.5) < 1e-6)
        assert(corner.CornerRadius.Offset == 2)

        assert(math.abs(frame.Size.X.Scale - 0.5) < 1e-6 and frame.Size.X.Offset == 16)
        assert(math.abs(frame.Size.Y.Scale - 0.5) < 1e-6 and frame.Size.Y.Offset == 1)
        assert(math.abs(frame.AnchorPoint.X - 0.5) < 1e-6 and math.abs(frame.AnchorPoint.Y - 0.5) < 1e-6)

        assert(img.SliceCenter == Rect.new(5, 20, 40, 70))
        assert(emitter.Lifetime == NumberRange.new(1, 4))

        assert(math.abs(holder.Transparency - 0.4) < 1e-6)
        assert(holder.Anchored == true)
        assert((holder.Position - Vector3.new(6, 8, 10)).Magnitude < 1e-5)
        assert(math.abs(holder.Color.R - 0.4) < 1e-6)
        assert(math.abs(holder.Color.G - 0.6) < 1e-6)
        assert(math.abs(holder.Color.B - 0.4) < 1e-6)
    "#,
    )
    .exec()
    .unwrap();
    assert_eq!(
        world::get_property(&ctx, "holder", "Grid2").unwrap(),
        json!({"$vector2int16": [2, 0]})
    );
    assert_eq!(
        world::get_property(&ctx, "holder", "Grid3").unwrap(),
        json!({"$vector3int16": [15, 2, 1]})
    );

    // Endpoint (alpha = 1.0): all tweens hit exact goals and complete.
    step(&lua, &ctx, 0.5).unwrap();
    lua.load(
        r#"
        assert(corner.CornerRadius == UDim.new(0.9, 3))
        assert(frame.Size == UDim2.new(1.0, 21, 0.8, 6))
        assert(frame.AnchorPoint == Vector2.new(1.0, 0.8))
        assert(img.SliceCenter == Rect.new(10, 30, 60, 90))
        assert(math.abs(holder.Transparency - 0.8) < 1e-9)
        assert(holder.Anchored == true)
        assert(holder.Position == Vector3.new(10, 12, 14))
        assert(holder.Color == Color3.new(0.6, 0.8, 0.0))
        assert(t_corner.PlaybackState == Enum.PlaybackState.Completed)
        assert(t_frame.PlaybackState == Enum.PlaybackState.Completed)
        assert(t_rect.PlaybackState == Enum.PlaybackState.Completed)
        assert(t_holder.PlaybackState == Enum.PlaybackState.Completed)
    "#,
    )
    .exec()
    .unwrap();
    assert_eq!(
        world::get_property(&ctx, "holder", "Grid2").unwrap(),
        json!({"$vector2int16": [3, 5]})
    );
    assert_eq!(
        world::get_property(&ctx, "holder", "Grid3").unwrap(),
        json!({"$vector3int16": [20, 3, 4]})
    );

    // Overshoot safety: Back Out on a collapsing Rect never violates min <= max.
    lua.load(
        r#"
        img.SliceCenter = Rect.new(0, 0, 100, 100)
        back_info = TweenInfo.new(1.0, Enum.EasingStyle.Back, Enum.EasingDirection.Out)
        t_back_rect = ts:Create(img, back_info, { SliceCenter = Rect.new(50, 50, 50, 50) })
        t_back_rect:Play()
    "#,
    )
    .exec()
    .unwrap();
    for _ in 0..8 {
        step(&lua, &ctx, 0.125).unwrap();
        lua.load(
            "assert(img.SliceCenter.Width >= 0)",
        )
        .exec()
        .unwrap();
    }
    lua.load(
        r#"
        assert(t_back_rect.PlaybackState == Enum.PlaybackState.Completed)
        assert(img.SliceCenter == Rect.new(50, 50, 50, 50))
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn tween_service_cframe_slerps_shortest_path_and_near_parallel_orthonormal_rotations() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {
                "id": "part_a",
                "class_name": "Part",
                "name": "PartA",
                "parent": "workspace",
                "properties": {
                    "CFrame": {"$cframe": {"position": [0.0, 2.0, 4.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}}
                }
            },
            {
                "id": "part_b",
                "class_name": "Part",
                "name": "PartB",
                "parent": "workspace",
                "properties": {
                    "CFrame": {"$cframe": {"position": [0.0, 0.0, 0.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}}
                }
            },
            {
                "id": "part_c",
                "class_name": "Part",
                "name": "PartC",
                "parent": "workspace",
                "properties": {
                    "CFrame": {"$cframe": {"position": [1.0, 2.0, 3.0], "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]}}
                }
            }
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    super::super::install_bindings(&lua, &ctx).unwrap();

    lua.load(
        r#"
        local ts = game:GetService("TweenService")
        local info = TweenInfo.new(1.0, Enum.EasingStyle.Linear, Enum.EasingDirection.In)

        -- 1. Standard 90-degree Y rotation + translation
        goal_a = CFrame.new(10, 6, -4) * CFrame.Angles(0, math.pi / 2, 0)
        tween_a = ts:Create(workspace.PartA, info, { CFrame = goal_a })
        tween_a:Play()

        -- 2. Negative-dot quaternion representation of -90 deg Y (3*pi/2 yaw has cos(3*pi/4) < 0):
        -- shortest-path SLERP must rotate through -45 deg at alpha=0.5, NOT +135 deg!
        goal_b = CFrame.Angles(0, 3 * math.pi / 2, 0)
        tween_b = ts:Create(workspace.PartB, info, { CFrame = goal_b })
        tween_b:Play()

        -- 3. Near-parallel tiny rotation (1e-10 rad) linear fallback + orthonormalization
        goal_c = CFrame.new(5, 6, 7) * CFrame.fromAxisAngle(Vector3.new(0, 1, 0), 1e-10)
        tween_c = ts:Create(workspace.PartC, info, { CFrame = goal_c })
        tween_c:Play()
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 0.5).unwrap();
    lua.load(
        r#"
        local expected_mid_a = CFrame.new(5, 4, 0) * CFrame.Angles(0, math.pi / 4, 0)
        assert(workspace.PartA.CFrame:FuzzyEq(expected_mid_a, 1e-5))

        local expected_mid_b = CFrame.Angles(0, -math.pi / 4, 0)
        assert(workspace.PartB.CFrame:FuzzyEq(expected_mid_b, 1e-5))

        local cf_c = workspace.PartC.CFrame
        assert((cf_c.Position - Vector3.new(3, 4, 5)).Magnitude < 1e-5)
        local rx, ry, rz = cf_c.RightVector, cf_c.UpVector, cf_c.ZVector
        assert(math.abs(rx.Magnitude - 1) < 1e-6)
        assert(math.abs(ry.Magnitude - 1) < 1e-6)
        assert(math.abs(rz.Magnitude - 1) < 1e-6)
        assert(math.abs(rx:Dot(ry)) < 1e-6 and math.abs(ry:Dot(rz)) < 1e-6 and math.abs(rx:Dot(rz)) < 1e-6)
    "#,
    )
    .exec()
    .unwrap();

    step(&lua, &ctx, 0.5).unwrap();
    lua.load(
        r#"
        assert(workspace.PartA.CFrame:FuzzyEq(goal_a, 1e-5))
        assert(workspace.PartB.CFrame:FuzzyEq(goal_b, 1e-5))
        assert(workspace.PartC.CFrame:FuzzyEq(goal_c, 1e-5))
        assert(tween_a.PlaybackState == Enum.PlaybackState.Completed)
        assert(tween_b.PlaybackState == Enum.PlaybackState.Completed)
        assert(tween_c.PlaybackState == Enum.PlaybackState.Completed)
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn tween_state_signals_cover_delay_pause_conflict_and_replay() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    let pump = || super::super::scheduler::step(
        &lua, &scheduler, Instant::now(), Duration::from_millis(50)
    );
    lua.load(r#"
        ts = game:GetService("TweenService")
        obj = Instance.new("NumberValue", workspace)
        info = TweenInfo.new(.5, Enum.EasingStyle.Linear, Enum.EasingDirection.In, 0, false, .25)
        t = ts:Create(obj, info, {Value = 10})
        assert(not pcall(function() t:GetPropertyChangedSignal("Completed") end))
        log = {}
        t.Changed:Connect(function(key) table.insert(log, key) end)
        t:GetPropertyChangedSignal("PlaybackState"):Connect(function(...)
            table.insert(log, t.PlaybackState.Name .. select('#', ...))
        end)
        t.Completed:Connect(function(st) table.insert(log, "done:" .. st.Name) end)
        function check(state, terminal)
            local want = "PlaybackState," .. state .. "0"
            if terminal then want ..= ",done:" .. state end
            assert(table.concat(log, ",") == want, table.concat(log, ",") .. " vs " .. want)
            table.clear(log)
        end
        t:Play()
        t:Play()
        t:Pause()
    "#).exec()?;
    pump();
    lua.load("check('Delayed')").exec()?;
    step(&lua, &ctx, 0.25)?;
    pump();
    lua.load("check('Playing'); t:Pause(); t:Pause()").exec()?;
    pump();
    lua.load("check('Paused'); t:Play()").exec()?;
    pump();
    lua.load("check('Playing'); other = ts:Create(obj, info, {Value = 5}); other:Play()").exec()?;
    pump();
    lua.load("check('Cancelled', true); t:Play()").exec()?;
    pump();
    lua.load("check('Delayed')").exec()?;
    step(&lua, &ctx, 0.25)?;
    pump();
    lua.load("check('Playing')").exec()?;
    step(&lua, &ctx, 0.5)?;
    pump();
    lua.load("check('Completed', true)").exec()
}

#[test]
fn tweens_update_running_sound_and_audio_player_settings() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    lua.load(r#"
        ts = game:GetService("TweenService")
        info = TweenInfo.new(1, Enum.EasingStyle.Linear, Enum.EasingDirection.In)
        s = Instance.new("Sound", workspace)
        s.SoundId = "rbxassetid://123"
        s.Volume = 1
        s:Play()
        p = Instance.new("AudioPlayer", workspace)
        p.Volume = 1
        p.PlaybackSpeed = 1
        fade = ts:Create(s, info, {Volume = 0, PlaybackSpeed = 3})
        fade:Play()
        mix = ts:Create(p, info, {Volume = 0, PlaybackSpeed = 3})
        mix:Play()
    "#).exec()?;
    step(&lua, &ctx, 0.5)?;
    lua.load(r#"
        assert(s.Volume == .5 and s.PlaybackSpeed == 2, "stale Sound settings")
        assert(s.TimePosition == 1, "clock did not use tweened speed")
        assert(p.Volume == .5 and p.PlaybackSpeed == 2, "stale AudioPlayer settings")
    "#).exec()?;
    step(&lua, &ctx, 0.5)?;
    lua.load(r#"
        assert(fade.PlaybackState == Enum.PlaybackState.Completed)
        assert(mix.PlaybackState == Enum.PlaybackState.Completed)
        assert(s.Volume == 0 and s.PlaybackSpeed == 3 and s.TimePosition == 2.5)
        assert(p.Volume == 0 and p.PlaybackSpeed == 3)
    "#).exec()
}

#[test]
fn tween_lifecycle_play_pause_cancel_conflict_and_completed_signal_states() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "part", "class_name": "Part", "name": "Part", "parent": "workspace", "properties": {"Transparency": 0.0}}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();

    lua.load(
        r#"
        ts = game:GetService("TweenService")
        info = TweenInfo.new(1.0, Enum.EasingStyle.Linear, Enum.EasingDirection.In)
        states = {}

        t1 = ts:Create(workspace.Part, info, { Transparency = 1.0 })
        assert(t1.PlaybackState == Enum.PlaybackState.Begin)
        t1.Completed:Connect(function(st)
            table.insert(states, "t1:" .. st.Name)
        end)

        t1:Play()
        assert(t1.PlaybackState == Enum.PlaybackState.Playing)
    "#,
    )
    .exec()
    .unwrap();

    // Advance halfway, Pause, ensure paused time does not advance, then Resume via Play and Complete.
    step(&lua, &ctx, 0.5).unwrap();
    lua.load(
        r#"
        assert(math.abs(workspace.Part.Transparency - 0.5) < 1e-6)
        t1:Pause()
        assert(t1.PlaybackState == Enum.PlaybackState.Paused)
    "#,
    )
    .exec()
    .unwrap();
    step(&lua, &ctx, 1.0).unwrap();
    lua.load(
        r#"
        assert(math.abs(workspace.Part.Transparency - 0.5) < 1e-6)
        t1:Play()
        assert(t1.PlaybackState == Enum.PlaybackState.Playing)
    "#,
    )
    .exec()
    .unwrap();
    step(&lua, &ctx, 0.5).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    lua.load(
        r#"
        assert(math.abs(workspace.Part.Transparency - 1.0) < 1e-6)
        assert(t1.PlaybackState == Enum.PlaybackState.Completed)

        -- Re-playing the same Tween handle after Completed restarts from current property value!
        workspace.Part.Transparency = 0.0
        t1:Play()
        assert(t1.PlaybackState == Enum.PlaybackState.Playing)
    "#,
    )
    .exec()
    .unwrap();

    // Explicit Cancel midway preserves current interpolated value and emits PlaybackState.Cancelled.
    step(&lua, &ctx, 0.25).unwrap();
    lua.load(
        r#"
        assert(math.abs(workspace.Part.Transparency - 0.25) < 1e-6)
        t1:Cancel()
        assert(t1.PlaybackState == Enum.PlaybackState.Cancelled)
    "#,
    )
    .exec()
    .unwrap();
    step(&lua, &ctx, 1.0).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());
    lua.load(
        r#"
        assert(math.abs(workspace.Part.Transparency - 0.25) < 1e-6)

        -- Conflicting tween on same property cancels active t1 automatically!
        t1:Play()
        t2 = ts:Create(workspace.Part, info, { Transparency = 0.75 })
        t2.Completed:Connect(function(st)
            table.insert(states, "t2:" .. st.Name)
        end)
        t2:Play()
        assert(t1.PlaybackState == Enum.PlaybackState.Cancelled)
        assert(t2.PlaybackState == Enum.PlaybackState.Playing)
    "#,
    )
    .exec()
    .unwrap();
    step(&lua, &ctx, 1.0).unwrap();
    assert!(super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50))
        .errors
        .is_empty());

    let log: String = lua.load("return table.concat(states, ',')").eval().unwrap();
    assert_eq!(
        log,
        "t1:Completed,t1:Cancelled,t1:Cancelled,t2:Completed"
    );
}

#[test]
fn playback_keeps_projected_stubs_lazy_and_reclaims_completed_tweens_and_destroyed_sounds() {
    use crate::{engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView};
    use rove_client_core::{schema::Schema, world::WorldStore};

    let mut nodes = vec![
        json!({"id": "game", "class_name": "DataModel", "name": "game"}),
        json!({"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"}),
        json!({"id": "tween_service", "class_name": "TweenService", "name": "TweenService", "parent": "game"}),
        json!({"id": "rig_outer", "class_name": "Model", "name": "Outer", "parent": "workspace"}),
        json!({"id": "rig_inner", "class_name": "Model", "name": "Inner", "parent": "rig_outer"}),
        json!({"id": "rig_ctrl", "class_name": "AnimationController", "name": "Controller", "parent": "rig_inner"}),
        json!({"id": "rig_anim", "class_name": "Animator", "name": "Animator", "parent": "rig_ctrl"}),
        json!({"id": "anim_asset", "class_name": "Animation", "name": "Idle", "parent": "workspace", "properties": {"AnimationId": ""}}),
        json!({"id": "part", "class_name": "Part", "name": "Part", "parent": "workspace", "properties": {"Transparency": 0.0}}),
    ];
    for i in 0..600 {
        nodes.push(json!({
            "id": format!("bg_sound_{i}"),
            "class_name": "Sound",
            "name": format!("BgSound{i}"),
            "parent": "workspace",
            "properties": {"SoundId": "rbxassetid://100", "Playing": false, "Volume": 0.5}
        }));
    }
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace", "TweenService": "tween_service"},
        "nodes": nodes
    });
    let store = WorldStore::from_snapshot(&snapshot).unwrap();
    let schema = Schema {
        version: 3,
        flags: 0,
        enums: vec![],
        classes: vec![],
        properties: vec![],
        events: vec![],
        strings: vec![],
        names: vec![],
        lr_types: vec![],
        parent_property_id: 0,
        decoded_bytes: 0,
    };
    let view = SharedWorldView::projected(
        store.view(),
        ProjectionContext::new(&schema, HashMap::new()).unwrap(),
    );
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(
            &json!({"version": 1, "sequence": 0, "services": {"Workspace": "workspace", "TweenService": "tween_service"}, "nodes": []}),
            Some(&view),
        )
        .unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();

    // 1. TweenService:GetValue and Animator hierarchy validation must not materialize stubs.
    assert!(ctx.borrow().nodes.peek("tween_service").is_none());
    assert!(ctx.borrow().nodes.peek("rig_outer").is_none());
    assert!(ctx.borrow().nodes.peek("rig_inner").is_none());
    assert!(ctx.borrow().nodes.peek("rig_ctrl").is_none());
    assert!(ctx.borrow().nodes.peek("rig_anim").is_none());

    lua.load(
        r#"
        local ts = game:GetService("TweenService")
        assert(ts:GetValue(0.5, Enum.EasingStyle.Quad, Enum.EasingDirection.In) == 0.25)
        local animator = workspace.Outer.Inner.Controller.Animator
        local track = animator:LoadAnimation(workspace.Idle)
        assert(track.IsPlaying == false)
    "#,
    )
    .exec()
    .unwrap();

    assert!(
        ctx.borrow().nodes.peek("tween_service").is_none(),
        "TweenService stub should stay unmaterialized"
    );
    assert!(
        ctx.borrow().nodes.peek("rig_outer").is_none()
            && ctx.borrow().nodes.peek("rig_inner").is_none()
            && ctx.borrow().nodes.peek("rig_ctrl").is_none()
            && ctx.borrow().nodes.peek("rig_anim").is_none(),
        "Animator hierarchy walk should not materialize ancestor stubs"
    );

    lua.load(
        r#"
        local provider = game:GetService("AnimationClipProvider")
        local seq = Instance.new("KeyframeSequence")
        for i = 0, 1 do
            local key = Instance.new("Keyframe", seq)
            key.Time = i
            Instance.new("Pose", key).Name = "Root"
        end
        assert(provider:RegisterActiveAnimationClip(seq))
    "#,
    )
    .exec()
    .unwrap();
    assert!(
        (0..600).all(|i| ctx.borrow().nodes.peek(&format!("bg_sound_{i}")).is_none()),
        "registering a local clip should not load unrelated Sounds"
    );

    // 2. Inspecting 600 untouched Sounds does not allocate SoundState entries or hit the 512 limit.
    step(&lua, &ctx, 0.01).unwrap();
    assert!(ctx.borrow().nodes.peek("bg_sound_0").is_none());
    lua.load(
        r#"
        for i = 0, 599 do
            local s = workspace["BgSound" .. i]
            assert(s.IsPlaying == false and s.IsPaused == true and s.Volume == 0.5)
        end
    "#,
    )
    .exec()
    .unwrap();
    assert_eq!(lua.app_data_ref::<Store>().unwrap().sounds.len(), 0);

    // 3. Creating & completing 400 tweens with Completed listeners reclaims
    // both Store::tweens capacity and SignalHub connection records.
    let baseline_connections = super::super::signals::diagnostics(&lua)
        .unwrap()
        .active_connections;
    for batch in 0..4 {
        lua.load(&format!(
            r#"
            do
                local ts = game:GetService("TweenService")
                local info = TweenInfo.new(0.05, Enum.EasingStyle.Linear, Enum.EasingDirection.In)
                for i = 1, 100 do
                    local tw = ts:Create(workspace.Part, info, {{ Transparency = {} }})
                    tw.Completed:Connect(function() end)
                    tw:Play()
                end
            end
        "#,
            (batch + 1) as f64 * 0.2
        ))
        .exec()
        .unwrap();
        // Conflicting tweens on the same property auto-cancel earlier ones; final one completes on step.
        step(&lua, &ctx, 0.1).unwrap();
        let _ = super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
        lua.gc_collect().unwrap();
        step(&lua, &ctx, 0.1).unwrap();
    }
    {
        let st = lua.app_data_ref::<Store>().unwrap();
        assert_eq!(st.tweens.len(), 0);
        assert!(st.tweens.capacity() <= 8, "tweens capacity did not shrink: {}", st.tweens.capacity());
    }
    assert_eq!(
        super::super::signals::diagnostics(&lua)
            .unwrap()
            .active_connections,
        baseline_connections
    );

    // 4. Playing, stopping, and destroying 600 temporary Sounds (> 512 limit) reclaims Store::sounds.
    for _ in 0..3 {
        lua.load(
            r#"
            do
                local batch = {}
                for i = 1, 200 do
                    local s = Instance.new("Sound", workspace)
                    s.SoundId = "rbxassetid://777"
                    s:Play()
                    batch[i] = s
                end
                for i = 1, 200 do
                    batch[i]:Stop()
                    batch[i]:Destroy()
                end
            end
        "#,
        )
        .exec()
        .unwrap();
        step(&lua, &ctx, 0.05).unwrap();
        let _ = super::super::scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
    }
    {
        let st = lua.app_data_ref::<Store>().unwrap();
        assert_eq!(st.sounds.len(), 0);
        assert!(st.sounds.capacity() <= 8, "sounds capacity did not shrink: {}", st.sounds.capacity());
    }
}

// Roblox's RbxCharacterSounds keeps writing to sounds after the character
// that owned them was destroyed. Roblox allows it (only Parent is locked) and
// the sound stays silent; Rove used to throw "Sound is destroyed" here.
#[test]
fn destroyed_sound_accepts_property_writes_and_stays_silent() {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"}
        ]
    });
    let ctx = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();
    lua.load(
        r#"
        local s = Instance.new("Sound", workspace)
        s.SoundId = "rbxassetid://4242"
        s:Destroy()

        s.Playing = true
        s.Volume = 0.3
        s.PlaybackSpeed = 1.5
        s.TimePosition = 0.5
        s.Looped = true
        s.SoundId = "rbxassetid://777"
        s:Play()
        s:Resume()
        s:Pause()
        s:Stop()

        assert(math.abs(s.Volume - 0.3) < 1e-6, "Volume kept")
        assert(s.PlaybackSpeed == 1.5, "PlaybackSpeed kept")
        assert(s.Looped == true, "Looped kept")
        assert(s.SoundId == "rbxassetid://777", "SoundId kept")
        assert(s.IsPlaying == false, "a destroyed sound never plays")
        assert(not pcall(function() s.Parent = workspace end), "Parent stays locked")
        s.Volume = 11; assert(s.Volume == 10, "bounds still apply")
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
#[ignore = "manual tween creation and idle frame benchmark"]
fn measure_idle_tweens() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let start = Instant::now();
    lua.load(r#"
        local service = game:GetService("TweenService")
        local info = TweenInfo.new(1)
        local target = Instance.new("NumberValue", workspace)
        kept = {}
        for i = 1, 5000 do
            kept[i] = service:Create(target, info, {Value = i})
        end
    "#).exec()?;
    let creation = start.elapsed();
    step(&lua, &ctx, 0.01)?;
    let start = Instant::now();
    for _ in 0..100 { step(&lua, &ctx, 0.01)?; }
    eprintln!("5000 idle tweens: create={creation:?}, frame={:?}, slots={}",
        start.elapsed() / 100, ensure_store(&lua).tweens.capacity());
    lua.load("assert(#kept == 5000 and kept[5000].PlaybackState == Enum.PlaybackState.Begin)").exec()
}

#[test]
fn tween_service_has_no_live_tween_cap() {
    // Roblox (checked on a live server): 3,000 playing repeat-forever tweens plus 5,000
    // more created on one part raise no error. MM2's CoinVisualizer hit Rove's old
    // "Tween instance budget exceeded" (256) during a round.
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "part", "class_name": "Part", "name": "Part", "parent": "workspace", "properties": {"Transparency": 0.0}}
        ]
    });
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();
    lua.load(
        r#"
        local ts = game:GetService("TweenService")
        kept = {}
        for i = 1, 400 do
            local p = Instance.new("Part")
            p.Parent = workspace
            local tw = ts:Create(p, TweenInfo.new(1, Enum.EasingStyle.Linear, Enum.EasingDirection.InOut, -1, true), { Transparency = 1 })
            tw:Play()
            kept[i] = tw
        end
        for i = 1, 400 do
            kept[#kept + 1] = ts:Create(workspace.Part, TweenInfo.new(5), { Transparency = 0.5 })
        end
        assert(kept[1].PlaybackState == Enum.PlaybackState.Playing)
        assert(kept[800].PlaybackState == Enum.PlaybackState.Begin)
    "#,
    )
    .exec()
    .unwrap();
    let active = || lua.app_data_ref::<Store>().unwrap().tweens.len();
    assert_eq!(active(), 400);
    lua.load("assert(#kept == 800); kept[800]:Play(); kept[800]:Play()").exec().unwrap();
    assert_eq!(active(), 401);
    lua.load("kept[800]:Pause()").exec().unwrap();
    assert_eq!(active(), 400);
    lua.load("kept[800]:Play()").exec().unwrap();
    assert_eq!(active(), 401);
    lua.load("kept[799]:Play(); assert(kept[800].PlaybackState == Enum.PlaybackState.Cancelled)").exec().unwrap();
    assert_eq!(active(), 401);
}

#[test]
fn elastic_easing_matches_roblox() {
    // TweenService:GetValue on a Roblox server (Elastic).
    let close = |a: f64, b: f64| (a - b).abs() < 1e-6;
    assert!(close(super::ease(7, 0, 0.01), 0.00021224813826847821));
    assert!(close(super::ease(7, 0, 0.48), -0.010014715604484081));
    assert!(close(super::ease(7, 0, 1.0 / 13.0), 0.0016644148854538798));
    assert!(close(super::ease(7, 0, 11.0 / 13.0), -0.34425237774848938));
    // A crossing is exactly zero, not float noise.
    assert_eq!(super::ease(7, 0, 4.0 / 13.0), 0.0);
}

#[test]
fn tween_goals_follow_roblox_scalar_and_enum_rules() {
    // Roblox (checked): a number goal steps an enum through its items by
    // value, a number for a bool (or a bool for a number) makes a tween that
    // Play cancels unchanged, and the goal checks use Roblox's messages.
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"}
        ]
    });
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();
    lua.load(
        r#"
        ts = game:GetService("TweenService")
        info = TweenInfo.new(1, Enum.EasingStyle.Linear)
        part = Instance.new("Part", workspace)
        part.Material = Enum.Material.Plastic
        t_material = ts:Create(part, info, { Material = 288 })
        t_anchored = ts:Create(part, info, { Anchored = 1 })
        t_material:Play()
        t_anchored:Play()
        assert(t_anchored.PlaybackState == Enum.PlaybackState.Cancelled)
        local function message(goals)
            return select(2, pcall(ts.Create, ts, part, info, goals))
        end
        assert(message({ Foo = 1 }) == "TweenService:Create no property named 'Foo' for object 'Part'")
        assert(message({ Name = "x" }) ==
            "TweenService:Create property named 'Name' on object 'Part' is not a data type that can be tweened")
        assert(message({ Size = 5 }) ==
            "TweenService:Create property named 'Size' cannot be tweened due to type mismatch (property is a 'Vector3', but given type is 'double')")
        assert(message({ AssemblyMass = 1 }) ==
            "TweenService:Create property named 'AssemblyMass' on object 'Part' is read only")
        assert(message({ 1 }) == "Unable to cast Array to Dictionary")
        assert(select(2, pcall(ts.Create, ts, nil, info, { Transparency = 1 })) ==
            "TweenService:Create failed because Instance is null")
        assert(ts:Create(nil, info, {}).Instance == nil)
    "#,
    )
    .exec()
    .unwrap();
    step(&lua, &ctx, 0.6).unwrap();
    lua.load("assert(part.Material == Enum.Material.SmoothPlastic and part.Anchored == false)")
        .exec()
        .unwrap();
    step(&lua, &ctx, 0.5).unwrap();
    lua.load("assert(part.Material == Enum.Material.Neon)").exec().unwrap();
}

#[test]
fn replicated_track_animations_are_released_with_their_slot() {
    // Another player's Animator replicates its tracks as slot properties; the
    // client makes an Animation to load each. A slot that changes asset or an
    // Animator that goes away used to leave that Animation parentless and
    // alive for the rest of the session (hundreds a minute in a full server).
    let playing = json!({"anim_track_play_state":{"playing":true,"playback_speed":1.0}});
    let snapshot = json!({
        "version": 1, "sequence": 0, "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "other", "class_name": "Model", "name": "Other", "parent": "workspace"},
            {"id": "ctrl", "class_name": "AnimationController", "name": "AnimationController", "parent": "other"},
            {"id": "anim", "class_name": "Animator", "name": "Animator", "parent": "ctrl",
             "properties": {"AnimationId0": 111, "AnimTrackPlayState0": playing,
                            "AnimationId1": 333, "AnimTrackPlayState1": playing}}
        ]
    });
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    super::super::install_bindings(&lua, &ctx).unwrap();
    let parentless = |ctx: &WorldRef| {
        let world = ctx.borrow();
        world.nodes.class_ids("Animation").into_iter()
            .filter(|id| world.nodes.is_live(id) && world.nodes.live_parent(id).is_none())
            .count()
    };
    step(&lua, &ctx, 0.2).unwrap();
    assert_eq!(parentless(&ctx), 2);
    ctx.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":1,"actions":[
        {"kind":"set","sequence":1,"id":"anim","property":"AnimationId0","value":222}]}), None).unwrap();
    step(&lua, &ctx, 0.2).unwrap();
    assert_eq!(parentless(&ctx), 2, "the replaced asset's Animation is released");
    lua.gc_collect().unwrap();
    lua.gc_collect().unwrap();
    step(&lua, &ctx, 0.).unwrap();
    assert_eq!(ensure_store(&lua).tracks.len(), 2, "old track retained by live Animator");
    ctx.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":2,"actions":[
        {"kind":"destroy","sequence":2,"id":"other"}]}), None).unwrap();
    step(&lua, &ctx, 0.2).unwrap();
    assert_eq!(parentless(&ctx), 0, "an Animator that left releases its slots' Animations");
    lua.gc_collect().unwrap();
    lua.gc_collect().unwrap();
    step(&lua, &ctx, 0.).unwrap();
    assert!(ensure_store(&lua).tracks.is_empty());
}

#[test]
fn debris_releases_long_playback_timers_on_early_destruction() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let next = || ctx.borrow().debris.next_deadline(Instant::now());
    lua.load(r#"
        debris = game:GetService("Debris")
        weak = setmetatable({}, {__mode="v"})
        local tween = game:GetService("TweenService"):Create(workspace, TweenInfo.new(), {})
        weak[1] = tween
        debris:AddItem(tween, 600)
        debris:AddItem(tween, 900)
        track = animator:LoadAnimation(workspace.IncomingAnimation)
        debris:AddItem(track, 1800)
    "#).exec()?;
    let first = next().unwrap();
    lua.load("weak[1]:Destroy()").exec()?;
    assert!(next().unwrap() > first, "old tween timer still scheduled");
    lua.gc_collect()?;
    lua.gc_collect()?;
    lua.load("assert(weak[1] == nil); debris:AddItem(track, 0)").exec()?;
    super::super::services::tick(&lua, &ctx)?;
    assert!(next().is_none(), "later track timer survived early expiry");
    // Destroying the Animator does not end its tracks (real 0.751 client,
    // 24 Dec 2026): Debris keeps the track's timer until the track goes.
    lua.load(r#"
        other = animator:LoadAnimation(workspace.IncomingAnimation)
        debris:AddItem(other, 300)
        rig:Destroy()
    "#).exec()?;
    step(&lua, &ctx, 0.01)?;
    assert!(next().is_some(), "a removed animator ended a held track");
    lua.load("other:Destroy()").exec()?;
    assert!(next().is_none(), "a destroyed track kept its scheduled timer");
    Ok(())
}

#[test]
fn debris_playback_expiry_keeps_handles_and_destroys_each_object_once() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        local debris = game:GetService("Debris")
        local tween = game:GetService("TweenService"):Create(workspace, TweenInfo.new(), {})
        local track = animator:LoadAnimation(workspace.IncomingAnimation)
        track:Play(0)
        gone = 0
        for _, obj in {tween, track} do
            obj.Destroying:Connect(function() gone += 1 end)
            debris:AddItem(obj, 0)
            debris:AddItem(obj, 0)
        end
        assert(gone == 0 and track.IsPlaying)
    "#).exec()?;
    lua.gc_collect()?;
    super::super::services::tick(&lua, &ctx)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load("assert(gone == 2 and #animator:GetPlayingAnimationTracks() == 0)").exec()
}

#[test]
fn debris_vm_exit_releases_only_its_own_playback_deadlines() -> mlua::Result<()> {
    let (lua, root) = animation_content_test_world("", "");
    let next = || root.borrow().debris.next_deadline(Instant::now());
    lua.load(r#"
        local t = game:GetService("TweenService"):Create(workspace, TweenInfo.new(), {})
        function schedule() game:GetService("Debris"):AddItem(t, 900) end
        game:GetService("Debris")
    "#).exec()?;
    let guard = lua.app_data_ref::<Store>().unwrap();
    lua.load("schedule()").exec()?;
    drop(guard);
    let root_deadline = next().unwrap();
    let actor = Rc::new(RefCell::new(root.borrow().fork_for_actor("worker")));
    let peer = Lua::new();
    super::super::install_bindings(&peer, &actor)?;
    peer.load(r#"
        local t = game:GetService("TweenService"):Create(workspace, TweenInfo.new(), {})
        local debris = game:GetService("Debris")
        debris:AddItem(workspace.IncomingAnimation, 600)
        debris:AddItem(t, 300)
        debris:AddItem(t, 100)
    "#).exec()?;
    let first = next().unwrap();
    drop(peer);
    let shared = next().unwrap();
    assert!(shared > first && shared < root_deadline, "stale playback or missing world timer");
    lua.load("workspace.IncomingAnimation:Destroy()").exec()?;
    assert_eq!(next(), Some(root_deadline));
    Ok(())
}

#[test]
fn debris_playback_uses_actor_vm_and_ignores_closed_actors() -> mlua::Result<()> {
    let (lua, root) = animation_content_test_world("", "");
    for close in [true, false] {
        let actor = Rc::new(RefCell::new(root.borrow().fork_for_actor("worker")));
        let peer = Lua::new();
        super::super::install_bindings(&peer, &actor)?;
        let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
        super::super::scheduler::install(&peer, &scheduler)?;
        peer.load(r#"
            local tween = game:GetService("TweenService"):Create(workspace, TweenInfo.new(), {})
            tween.Destroying:Connect(function() delivered = true end)
            game:GetService("Debris"):AddItem(tween, 0)
        "#).exec()?;
        if close {
            let weak = peer.weak();
            drop(peer);
            assert!(weak.try_upgrade().is_none());
            super::super::services::tick(&lua, &root)?;
        } else {
            super::super::services::tick(&lua, &root)?;
            super::super::scheduler::step(&peer, &scheduler, Instant::now(), Duration::from_millis(50));
            peer.load("assert(delivered)").exec()?;
        }
    }
    Ok(())
}

#[test]
fn playback_destroying_disconnects_once_and_preserves_tween_playback() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        local target = Instance.new("NumberValue", workspace)
        local tween = game:GetService("TweenService"):Create(target, TweenInfo.new(.1), {Value = 5})
        local track = animator:LoadAnimation(workspace.IncomingAnimation)
        counts = {0, 0}
        ended, stopped, completed = 0, 0, 0
        track.Ended:Connect(function() ended += 1 end)
        track.Stopped:Connect(function() stopped += 1 end)
        track:Play(0)
        track:Stop(1)
        tween.Completed:Connect(function() completed += 1 end)
        for i, obj in {tween, track} do
            local c = obj.Destroying:Connect(function(...)
                assert(select('#', ...) == 0)
                counts[i] += 1
            end)
            local changed = obj.Changed:Connect(function() end)
            obj:Destroy()
            obj:Destroy()
            assert(not c.Connected and not changed.Connected)
        end
        tween:Play()
        number = target
    "#).exec()?;
    step(&lua, &ctx, 0.2)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        assert(counts[1] == 1 and counts[2] == 1)
        assert(ended == 1 and stopped == 1)
        assert(number.Value == 5 and completed == 0)
    "#).exec()
}

#[test]
fn destroying_tracks_releases_slots_and_listeners_but_stop_keeps_lookup() -> mlua::Result<()> {
    let (lua, ctx) = animation_content_test_world("rbxassetid://12345", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    let connections = || super::super::signals::diagnostics(&lua).unwrap().active_connections;
    let baseline = connections();
    lua.load(r#"
        anim = workspace.IncomingAnimation
        first = animator:LoadAnimation(anim)
        second = animator:LoadAnimation(anim)
        first:Play(0)
        first:Stop(.5)
        assert(animator:GetTrackByAnimationId(anim.AnimationId) == first)
        c = first.Changed:Connect(function() end)
        d = first:GetMarkerReachedSignal("Start"):Connect(function() end)
        first:Destroy()
        first:Destroy()
        assert(not c.Connected and not d.Connected, "destroy left track listeners connected")
        assert(animator:GetTrackByAnimationId(anim.AnimationId) == second)
        assert(#animator:GetPlayingAnimationTracks() == 0)
        second:Destroy()
        assert(animator:GetTrackByAnimationId(anim.AnimationId) == nil)
        for i=1,100 do
            local track = animator:LoadAnimation(anim)
            track.Ended:Connect(function() end)
            track:Destroy()
        end
    "#).exec()?;
    step(&lua, &ctx, 0.1)?;
    assert_eq!(ensure_store(&lua).tracks.len(), 0);
    assert_eq!(connections(), baseline);
    Ok(())
}

#[test]
fn removed_animator_leaves_held_tracks_playing_unstepped() -> mlua::Result<()> {
    // Real 0.751 client (24 Dec 2026): destroying the Animator neither stops
    // nor steps its tracks. A playing track keeps IsPlaying with its
    // TimePosition where it was, nothing ends or loops, and a script can
    // still play it (its weight stays 0) and stop it.
    let (lua, ctx) = animation_content_test_world("rbxassetid://12345", "");
    let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &scheduler)?;
    lua.load(r#"
        anim = workspace.IncomingAnimation
        loop = animator:LoadAnimation(anim)
        fading = animator:LoadAnimation(anim)
        idle = animator:LoadAnimation(anim)
        loop.Looped = true
        loop:Play(0)
        fading:Play(0)
        fading:Stop(10)
        stops, ends, wraps = 0, 0, 0
        loop.Stopped:Connect(function() stops += 1 end)
        fading.Stopped:Connect(function() stops += 1 end)
        loop.Ended:Connect(function() ends += 1 end)
        fading.Ended:Connect(function() ends += 1 end)
        conn = loop.DidLoop:Connect(function() wraps += 1 end)
        idleConn = idle.Changed:Connect(function() end)
    "#).exec()?;
    complete_animation_requests(&lua, &json!([{"reference":"rbxassetid://12345","clip":{
        "version":1,"kind":"KeyframeSequence","length":1.0,"looped":true,"priority":null,
        "keyframes":[{"time":0.0,"name":"Keyframe","markers":[]}]}}]))?;
    step(&lua, &ctx, 0.25)?;
    lua.load("rig:Destroy()").exec()?;
    step(&lua, &ctx, 2.)?;
    step(&lua, &ctx, 2.)?;
    super::super::scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    lua.load(r#"
        assert(loop.IsPlaying and loop.TimePosition == .25 and wraps == 0)
        assert(not fading.IsPlaying)
        assert(stops == 0 and ends == 0, tostring(stops) .. "/" .. tostring(ends))
        assert(conn.Connected and idleConn.Connected)
        idle:Play(0)
        assert(idle.IsPlaying and idle.WeightTarget == 1 and idle.WeightCurrent == 0)
        loop:Stop(0)
        assert(not loop.IsPlaying and loop.WeightTarget == 0)
        assert(anim.Parent == workspace)
    "#).exec()?;
    assert_eq!(ensure_store(&lua).tracks.len(), 3, "held tracks stay");
    lua.load("loop, fading, idle, conn, idleConn = nil, nil, nil, nil, nil").exec()?;
    lua.gc_collect()?;
    lua.gc_collect()?;
    step(&lua, &ctx, 0.1)?;
    assert!(ensure_store(&lua).tracks.is_empty(), "released tracks of a removed animator stay");
    Ok(())
}

#[test]
fn tracks_of_a_forgotten_animator_are_pruned() {
    // A destroyed Animator that nothing references is forgotten (its record
    // goes); its tracks must still be dropped, as for a destroyed one.
    let (lua, ctx) = animation_content_test_world("rbxassetid://12345", "");
    lua.load("local t = animator:LoadAnimation(workspace.IncomingAnimation) rig:Destroy() rig, controller, animator = nil, nil, nil")
        .exec()
        .unwrap();
    lua.gc_collect().unwrap();
    lua.gc_collect().unwrap();
    let destroyed = ctx.borrow().nodes.destroyed_ids();
    assert!(ctx.borrow_mut().forget_destroyed(&destroyed) >= 3);
    step(&lua, &ctx, 0.1).unwrap();
    assert_eq!(ensure_store(&lua).tracks.len(), 0);
}

#[test]
fn tweens_accept_non_finite_goals_and_end_on_them() {
    let snapshot = serde_json::json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"}
        ]
    });
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
    super::super::scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();
    lua.load(r#"
        local p = Instance.new("Part", workspace)
        local nan = 0/0
        local t = game:GetService("TweenService"):Create(p, TweenInfo.new(0), {CFrame = CFrame.new(nan, nan, nan), Transparency = nan})
        assert(typeof(t) == "Instance")
        t:Play()
        target = p
    "#).exec().unwrap();
    step(&lua, &ctx, 0.1).unwrap();
    let _ = &sched;
    lua.load(r#"
        local x = target.CFrame.X
        assert(x ~= x, "the part ends on the NaN goal: " .. tostring(x))
        assert(target.Transparency ~= target.Transparency)
    "#).exec().unwrap();
}
