//! `Animator.OnCombinedUpdate`: how animation tracks travel between clients in
//! games that are not server-authoritative (Workspace.AuthorityMode is not
//! Server).
//!
//! A Roblox client that plays, stops or adjusts a track on its own
//! character's Animator raises this RemoteEvent on the Animator with nine
//! arguments (ContentId, bool playing, float fade, float weight, float speed,
//! float timePosition, AnimationPriority, bool looped, int flags). The server
//! relays the update to the other clients (it merges a frame's updates per
//! track, so other clients also see combined flags such as 5 or 21) and sends
//! newcomers the current state with flags 25. Flag bits: 1 play/stop,
//! 2 weight, 4 speed, 8 time position, 16 priority, 64 looped.
//!
//! What each call sends was read from the macOS RobloxPlayer (AnimationTrack
//! Play/Stop/AdjustWeight/AdjustSpeed/TimePosition/Priority/Looped setters,
//! which all call one sender, `sub_102EA2AE8`), and the relayed form was
//! checked against real clients' updates received in live servers (2 Dec 2026).
//! Server-authoritative games replicate tracks through the Animator slot
//! properties instead (see `sync_replicated_tracks`), and the client sends
//! nothing there.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use mlua::{Lua, MultiValue, Value};
use serde_json::{json, Value as Json};

use super::{
    animator_is_local_character, animator_load, track_userdata, world, TrackHandle, TrackState,
    WorldRef, REPLICATED_TRACK_PREFIX,
};

pub(super) const EVENT: &str = "OnCombinedUpdate";
/// The received schema's argument types for the event (ContentId, bool, four
/// floats, enum, bool, int). Anything else means the protocol changed: send
/// nothing rather than a guess.
const SIGNATURE: [u64; 9] = [33, 9, 11, 11, 11, 11, 7, 9, 10];
pub(super) const FLAG_PLAYING: i64 = 1;
pub(super) const FLAG_WEIGHT: i64 = 2;
pub(super) const FLAG_SPEED: i64 = 4;
pub(super) const FLAG_TIME_POSITION: i64 = 8;
pub(super) const FLAG_PRIORITY: i64 = 16;
pub(super) const FLAG_LOOPED: i64 = 64;
/// The priority field when the script never set one (the engine's initial
/// track priority, AnimationPriority.Core).
const UNSET_PRIORITY: i32 = 1000;
/// Shared with the other client-to-server reflected events of one tick.
const QUEUE_ROWS: usize = 64;
const MAX_TRACKS_PER_ANIMATOR: usize = 32;
const MAX_RECEIVED_TRACKS: usize = 512;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CombinedUpdate {
    pub playing: bool,
    pub fade: f64,
    pub weight: f64,
    pub speed: f64,
    pub time_position: f64,
    pub priority: i32,
    pub looped: bool,
    pub flags: i64,
}

/// The priority the engine keeps on the track itself: what a script set, or
/// the initial Core (1000) when it set none.
fn raw_priority(t: &TrackState) -> i32 {
    if t.priority_override {
        t.priority
    } else {
        UNSET_PRIORITY
    }
}

/// The engine's own Looped field: what a script set, false otherwise (the
/// asset's loop flag is not part of it).
fn raw_looped(t: &TrackState) -> bool {
    t.loop_override && t.looped
}

fn fade_remaining(t: &TrackState) -> f64 {
    if t.weight == t.target_weight {
        0.
    } else {
        (t.fade_duration - t.fade_elapsed).max(0.)
    }
}

impl CombinedUpdate {
    /// The fields every setter sends besides the one it changes.
    fn state(t: &TrackState, flags: i64) -> Self {
        Self {
            playing: true,
            fade: fade_remaining(t),
            weight: t.target_weight,
            speed: t.speed,
            time_position: t.position,
            priority: UNSET_PRIORITY,
            looped: raw_looped(t),
            flags,
        }
    }

    /// Play(fade, weight, speed): the Play arguments, time position 0, and the
    /// script-set priority/looped with their flags.
    pub fn play(t: &TrackState, fade: f64, weight: f64, speed: f64) -> Self {
        let mut flags = FLAG_PLAYING;
        if t.priority_override {
            flags |= FLAG_PRIORITY;
        }
        if t.loop_override {
            flags |= FLAG_LOOPED;
        }
        Self {
            playing: true,
            fade,
            weight,
            speed,
            time_position: 0.,
            priority: raw_priority(t),
            looped: raw_looped(t),
            flags,
        }
    }

    /// Stop(fade), sent with the state after stopping (target weight 0).
    pub fn stop(t: &TrackState, fade: f64) -> Self {
        Self {
            playing: false,
            fade,
            time_position: 0.,
            ..Self::state(t, FLAG_PLAYING)
        }
    }

    pub fn weight(t: &TrackState, weight: f64, fade: f64) -> Self {
        Self { fade, weight, ..Self::state(t, FLAG_WEIGHT) }
    }

    pub fn speed(t: &TrackState, speed: f64) -> Self {
        Self { speed, ..Self::state(t, FLAG_SPEED) }
    }

    pub fn time_position(t: &TrackState, value: f64) -> Self {
        Self { time_position: value, ..Self::state(t, FLAG_TIME_POSITION) }
    }

    pub fn priority(t: &TrackState, priority: i32) -> Self {
        Self { priority, ..Self::state(t, FLAG_PRIORITY) }
    }

    pub fn looped(t: &TrackState, looped: bool) -> Self {
        Self { priority: raw_priority(t), looped, ..Self::state(t, FLAG_LOOPED) }
    }

    pub fn arguments(&self, content: &str) -> Vec<Json> {
        vec![
            json!(content),
            json!(self.playing),
            json!(self.fade),
            json!(self.weight),
            json!(self.speed),
            json!(self.time_position),
            json!(self.priority),
            json!(self.looped),
            json!(self.flags),
        ]
    }
}

fn server_authority(ctx: &WorldRef) -> bool {
    let workspace = ctx
        .borrow()
        .nodes
        .class_ids("Workspace")
        .into_iter()
        .find(|id| ctx.borrow().nodes.is_live(id));
    let Some(workspace) = workspace else { return false };
    let Some(mode) = world::stored_property(ctx, &workspace, "AuthorityMode") else {
        return false;
    };
    let mode = mode
        .as_i64()
        .or_else(|| mode.get("$enum").and_then(|e| e.get("value")).and_then(Json::as_i64));
    // Enum.AuthorityMode.Server
    mode == Some(0)
}

fn signature_matches(ctx: &WorldRef) -> bool {
    let world = ctx.borrow();
    world.snapshot["class_event_signatures"]["Animator"][EVENT]
        .as_array()
        .is_some_and(|types| types.iter().map(Json::as_u64).eq(SIGNATURE.iter().map(|n| Some(*n))))
}

fn content_id(ctx: &WorldRef, t: &TrackState) -> String {
    world::get_property(ctx, &t.animation, "AnimationId")
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| t.reference.clone())
}

/// Queue the update for the server when `t` is a script-played track on the
/// local character's Animator in a live, non-server-authoritative game.
pub(super) fn send(t: &TrackState, update: CombinedUpdate) -> mlua::Result<()> {
    let ctx = &t.world;
    if t.id.starts_with(REPLICATED_TRACK_PREFIX) || !signature_matches(ctx) {
        return Ok(());
    }
    if !animator_is_local_character(ctx, &t.animator) || server_authority(ctx) {
        return Ok(());
    }
    let content = content_id(ctx, t);
    if content.is_empty() || content.len() > 1024 {
        return Ok(());
    }
    let queued = ctx
        .borrow()
        .effects
        .get("remote_server_events")
        .and_then(Json::as_array)
        .map_or(0, Vec::len);
    // A script that floods track calls in one tick loses the excess updates
    // rather than its session or its Animate script.
    if queued >= QUEUE_ROWS {
        return Ok(());
    }
    world::emit(
        ctx,
        "remote_server_events",
        json!({"node":t.animator,"event":EVENT,"argument_types":SIGNATURE,
            "arguments":update.arguments(&content),"best_effort":true}),
    );
    Ok(())
}

#[derive(Default)]
struct Received {
    tracks: HashMap<(String, String), Rc<RefCell<TrackState>>>,
    next_id: u64,
}

fn number(value: &Json) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}

fn parse(args: &[Json]) -> Option<(String, CombinedUpdate)> {
    if args.len() != 9 {
        return None;
    }
    let content = args[0].as_str()?.to_owned();
    let priority = args[6]
        .as_i64()
        .or_else(|| args[6].get("$enum").and_then(|e| e.get("value")).and_then(Json::as_i64))
        .and_then(|n| i32::try_from(n).ok())?;
    Some((
        content,
        CombinedUpdate {
            playing: args[1].as_bool()?,
            fade: number(&args[2])?.clamp(0., 1e6),
            weight: number(&args[3])?.clamp(0., 1e6),
            speed: number(&args[4])?.clamp(-1e6, 1e6),
            time_position: number(&args[5])?.clamp(0., 1e6),
            priority,
            looped: args[7].as_bool()?,
            flags: args[8].as_i64()?,
        },
    ))
}

fn received_track(
    lua: &Lua,
    ctx: &WorldRef,
    animator: &str,
    content: &str,
) -> mlua::Result<Option<Rc<RefCell<TrackState>>>> {
    if lua.app_data_ref::<Received>().is_none() {
        lua.set_app_data(Received::default());
    }
    let key = (animator.to_owned(), content.to_owned());
    {
        let mut state = lua.app_data_mut::<Received>().expect("received tracks");
        if let Some(track) = state.tracks.get(&key) {
            return Ok(Some(track.clone()));
        }
        if state.tracks.len() >= MAX_RECEIVED_TRACKS {
            let world = ctx.borrow();
            state.tracks.retain(|(animator, _), _| world.nodes.is_live(animator));
        }
        let per_animator = state.tracks.keys().filter(|(a, _)| a == animator).count();
        if state.tracks.len() >= MAX_RECEIVED_TRACKS || per_animator >= MAX_TRACKS_PER_ANIMATOR {
            return Ok(None);
        }
    }
    let animation = world::create_instance(lua, ctx, "Animation", None)?;
    let Some(animation_id) = world::instance_id(&animation) else { return Ok(None) };
    world::set_property(lua, ctx, &animation_id, "AnimationId", json!(content))?;
    let loaded = match animator_load(lua, ctx, animator, MultiValue::from_vec(vec![animation])) {
        Ok(v) => v,
        // An Animator outside the DataModel, or the track limit.
        Err(_) => return Ok(None),
    };
    let Some(Value::UserData(ud)) = loaded.into_iter().next() else { return Ok(None) };
    let track = ud.borrow::<TrackHandle>()?.state.clone();
    let mut state = lua.app_data_mut::<Received>().expect("received tracks");
    state.next_id += 1;
    track.borrow_mut().id = format!("{REPLICATED_TRACK_PREFIX}c{}", state.next_id);
    state.tracks.insert(key, track.clone());
    Ok(Some(track))
}

/// Mirror another client's relayed update onto its character's Animator.
pub(super) fn receive(lua: &Lua, ctx: &WorldRef, animator: &str, args: &[Json]) -> mlua::Result<()> {
    if crate::net_inspector::ignores(crate::net_inspector::Ignore::OtherAnimation) {
        crate::net_inspector::note_ignored(1);
        return Ok(());
    }
    let Some((content, u)) = parse(args) else { return Ok(()) };
    if content.is_empty() || content.len() > 1024 || animator_is_local_character(ctx, animator) {
        return Ok(());
    }
    let Some(track) = received_track(lua, ctx, animator, &content)? else { return Ok(()) };
    {
        let mut t = track.borrow_mut();
        if u.flags & FLAG_PRIORITY != 0 {
            t.priority = u.priority;
            t.priority_override = true;
        }
        if u.flags & FLAG_LOOPED != 0 {
            t.looped = u.looped;
            t.loop_override = true;
        }
    }
    use mlua::ObjectLike as _;
    let ud = track_userdata(lua, &track)?;
    if u.flags & FLAG_PLAYING != 0 {
        if u.playing {
            ud.call_method::<()>("Play", (u.fade, u.weight, u.speed))?;
        } else {
            ud.call_method::<()>("Stop", u.fade)?;
        }
    }
    if !track.borrow().playing {
        return Ok(());
    }
    if u.flags & FLAG_WEIGHT != 0 {
        ud.call_method::<()>("AdjustWeight", (u.weight, u.fade))?;
    }
    if u.flags & FLAG_SPEED != 0 {
        ud.call_method::<()>("AdjustSpeed", u.speed)?;
    }
    if u.flags & FLAG_TIME_POSITION != 0 {
        let mut t = track.borrow_mut();
        t.position = t.length.map_or(u.time_position, |length| {
            if t.looped && length > 0. {
                u.time_position % length
            } else {
                u.time_position.min(length)
            }
        });
        t.start_pending = false;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::super::install_bindings;
    use super::*;

    fn world(authority: Option<i64>, signature: bool) -> (Lua, WorldRef) {
        let mut workspace = json!({"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"});
        if let Some(mode) = authority {
            workspace["properties"] = json!({"AuthorityMode":{"$enum":{"type":"AuthorityMode","value":mode}}});
        }
        let mut snapshot = json!({
            "version": 1,
            "sequence": 0,
            "local_player": "player",
            "services": {"Workspace": "workspace", "Players": "players"},
            "nodes": [
                {"id":"game","class_name":"DataModel","name":"game"},
                workspace,
                {"id":"players","class_name":"Players","name":"Players","parent":"game"},
                {"id":"player","class_name":"Player","name":"Mover","parent":"players",
                 "properties":{"Character":{"$ref":"char"}}},
                {"id":"char","class_name":"Model","name":"Mover","parent":"workspace"},
                {"id":"hum","class_name":"Humanoid","name":"Humanoid","parent":"char"},
                {"id":"animator","class_name":"Animator","name":"Animator","parent":"hum"},
                {"id":"other","class_name":"Model","name":"Other","parent":"workspace"},
                {"id":"other_hum","class_name":"Humanoid","name":"Humanoid","parent":"other"},
                {"id":"other_animator","class_name":"Animator","name":"Animator","parent":"other_hum"},
                {"id":"walk","class_name":"Animation","name":"WalkAnim","parent":"workspace",
                 "properties":{"AnimationId":"http://www.roblox.com/asset/?id=913402848"}}
            ]
        });
        if signature {
            snapshot["class_event_signatures"] = json!({"Animator":{"OnCombinedUpdate":SIGNATURE}});
        }
        let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        install_bindings(&lua, &ctx).unwrap();
        (lua, ctx)
    }

    fn sent(ctx: &WorldRef) -> Vec<Json> {
        ctx.borrow()
            .effects
            .get("remote_server_events")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default()
    }

    fn args(row: &Json) -> Json {
        assert_eq!(row["node"], "animator");
        assert_eq!(row["event"], EVENT);
        assert_eq!(row["argument_types"], json!(SIGNATURE));
        assert_eq!(row["best_effort"], true);
        row["arguments"].clone()
    }

    const WALK: &str = "http://www.roblox.com/asset/?id=913402848";

    #[test]
    fn local_character_track_calls_send_roblox_combined_updates() {
        let (lua, ctx) = world(Some(1), true);
        lua.load(
            "local a = workspace.Mover.Humanoid.Animator
             t = a:LoadAnimation(workspace.WalkAnim)
             t:Play(0.2, 0.5, 1.5)
             t:AdjustSpeed(1.5) -- unchanged: nothing sent
             t:AdjustSpeed(2)
             t:AdjustWeight(0.5) -- unchanged target: nothing sent
             t:AdjustWeight(0.8, 0.3)
             t.TimePosition = 0.25
             t.Priority = Enum.AnimationPriority.Movement
             t.Looped = false -- first explicit assignment is sent
             t.Looped = false
             t:Play()
             t:Stop(0.4)
             t:Stop() -- not playing: nothing sent",
        )
        .exec()
        .unwrap();
        let rows = sent(&ctx);
        let got: Vec<Json> = rows.iter().map(args).collect();
        assert_eq!(got.len(), 8, "{got:#?}");
        assert_eq!(got[0], json!([WALK, true, 0.2, 0.5, 1.5, 0.0, 1000, false, 1]));
        assert_eq!(got[1][8], 4);
        assert_eq!(got[1][4], 2.0);
        assert_eq!(got[1][6], 1000);
        assert_eq!(got[2][8], 2);
        assert_eq!(got[2][2], 0.3);
        assert_eq!(got[2][3], 0.8);
        assert_eq!(got[3][8], 8);
        assert_eq!(got[3][5], 0.25);
        assert_eq!(got[4][8], 16);
        assert_eq!(got[4][6], 1);
        assert_eq!(got[5][8], 64);
        assert_eq!(got[5][6], 1);
        assert_eq!(got[5][7], false);
        // Play after a script set priority and looped carries both flags.
        assert_eq!(got[6], json!([WALK, true, 0.1, 1.0, 1.0, 0.0, 1, false, 1 | 16 | 64]));
        assert_eq!(got[7][1], false);
        assert_eq!(got[7][2], 0.4);
        assert_eq!(got[7][3], 0.0);
        assert_eq!(got[7][5], 0.0);
        assert_eq!(got[7][6], 1000);
        assert_eq!(got[7][8], 1);
    }

    #[test]
    fn nothing_is_sent_for_other_characters_server_authority_or_unknown_schema() {
        let script = "t = workspace.Other.Humanoid.Animator:LoadAnimation(workspace.WalkAnim) t:Play()";
        let (lua, ctx) = world(None, true);
        lua.load(script).exec().unwrap();
        assert!(sent(&ctx).is_empty());
        let own = "t = workspace.Mover.Humanoid.Animator:LoadAnimation(workspace.WalkAnim) t:Play()";
        // Workspace.AuthorityMode = Server: tracks replicate through Animator slots.
        let (lua, ctx) = world(Some(0), true);
        lua.load(own).exec().unwrap();
        assert!(sent(&ctx).is_empty());
        // No received signature (offline snapshot) or a different one.
        let (lua, ctx) = world(None, false);
        lua.load(own).exec().unwrap();
        assert!(sent(&ctx).is_empty());
        // AuthorityMode not received at all: the default (Automatic) path sends.
        let (lua, ctx) = world(None, true);
        lua.load(own).exec().unwrap();
        assert_eq!(sent(&ctx).len(), 1);
    }

    #[test]
    fn relayed_updates_play_on_other_characters_and_are_not_echoed() {
        let (lua, ctx) = world(Some(1), true);
        // A newcomer's sync (flags 25: playing, time position, priority).
        receive(&lua, &ctx, "other_animator",
            &[json!(WALK), json!(true), json!(0.0), json!(1.0), json!(1.2), json!(0.5), json!(1), json!(true), json!(25)])
            .unwrap();
        let playing: String = lua
            .load("local out = {} for _, t in workspace.Other.Humanoid.Animator:GetPlayingAnimationTracks() do
                     table.insert(out, t.Animation.AnimationId .. ' ' .. t.Speed .. ' ' .. t.Priority.Name .. ' ' .. tostring(t.IsPlaying)) end
                   return table.concat(out, ',')")
            .eval()
            .unwrap();
        assert_eq!(playing, format!("{WALK} 1.2 Movement true"));
        // The server merges a frame's updates: speed + stop in one event.
        receive(&lua, &ctx, "other_animator",
            &[json!(WALK), json!(false), json!(0.0), json!(0.0), json!(0.3), json!(0.0), json!(1000), json!(false), json!(5)])
            .unwrap();
        let count: i64 = lua
            .load("return #workspace.Other.Humanoid.Animator:GetPlayingAnimationTracks()")
            .eval()
            .unwrap();
        assert_eq!(count, 0);
        // Mirrored tracks never go back to the server; malformed rows are ignored.
        receive(&lua, &ctx, "other_animator", &[json!(WALK)]).unwrap();
        receive(&lua, &ctx, "animator",
            &[json!(WALK), json!(true), json!(0.0), json!(1.0), json!(1.0), json!(0.0), json!(1000), json!(false), json!(1)])
            .unwrap();
        assert!(sent(&ctx).is_empty());
        let own: i64 = lua
            .load("return #workspace.Mover.Humanoid.Animator:GetPlayingAnimationTracks()")
            .eval()
            .unwrap();
        assert_eq!(own, 0);
    }
}
