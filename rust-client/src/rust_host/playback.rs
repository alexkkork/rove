//! Deterministic, local playback state for Tween, AnimationTrack, and Sound.
//!
//! This module never fetches assets or claims server acknowledgement.
//! Animation uses the established `animation_requests` / `animation_intents`
//! shapes. Sound resolves workspace bytes and session-provided audio assets.

use std::collections::{HashMap, HashSet};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        mpsc::{self, Receiver},
        Mutex, OnceLock,
    },
    thread,
};

use mlua::{
    AnyUserData, Lua, MetaMethod, MultiValue, UserData, UserDataFields, UserDataMethods, Value,
};
use serde_json::{json, Value as Json};

use super::{
    values,
    world::{self, WorldRef},
};

const TWEEN_GOAL_LIMIT: usize = 32;

#[path = "animation_clip.rs"]
mod animation_clip;
#[path = "animation_poses.rs"]
mod animation_poses;
pub(crate) use animation_poses::prepare_pose_scale;
#[path = "rig_description.rs"]
mod rig_description;
#[path = "finger_controls.rs"]
pub(super) mod finger_controls;
#[path = "animation_registration.rs"]
mod animation_registration;
#[path = "content_status.rs"]
pub(super) mod content_status;
#[path = "content_preload.rs"]
pub(super) mod content_preload;
#[path = "sound_loading.rs"]
pub(super) mod sound_loading;
#[path = "animation_parameters.rs"]
mod animation_parameters;
mod animation_player;
#[path = "animation_fetch.rs"]
mod animation_fetch;
#[path = "animation_evaluation.rs"]
mod animation_evaluation;
#[path = "modern_audio.rs"]
mod modern_audio;
pub(super) use modern_audio::forget as forget_recording;
pub(super) use modern_audio::speech_clip;
#[path = "animation_tree.rs"]
mod animation_tree;
#[path = "animation_replication.rs"]
mod animation_replication;
use animation_replication::CombinedUpdate;

/// Another client's track update relayed by the server (`Animator.OnCombinedUpdate`).
pub(crate) fn receive_combined_update(
    lua: &Lua,
    ctx: &WorldRef,
    animator: &str,
    args: &[Json],
) -> mlua::Result<()> {
    animation_replication::receive(lua, ctx, animator, args)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TweenInfo {
    pub(crate) time: f64,
    pub(crate) style: i32,
    pub(crate) direction: i32,
    pub(crate) repeats: i32,
    pub(crate) reverses: bool,
    pub(crate) delay: f64,
}

impl UserData for TweenInfo {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "TweenInfo");
        fields.add_field_method_get("Time", |_, s| Ok(s.time));
        fields.add_field_method_get("EasingStyle", |lua, s| {
            enum_value(lua, "EasingStyle", s.style)
        });
        fields.add_field_method_get("EasingDirection", |lua, s| {
            enum_value(lua, "EasingDirection", s.direction)
        });
        fields.add_field_method_get("RepeatCount", |_, s| Ok(s.repeats));
        fields.add_field_method_get("Reverses", |_, s| Ok(s.reverses));
        fields.add_field_method_get("DelayTime", |_, s| Ok(s.delay));
    }
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::ToString, |_, s, ()| {
            Ok(super::sequences::tween_info_text(&super::sequences::TweenInfo {
                time: s.time,
                style: s.style,
                direction: s.direction,
                repeats: s.repeats,
                reverses: s.reverses,
                delay: s.delay,
            }))
        });
        methods.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            if let Ok(other) = b.borrow::<Self>() {
                return Ok(a == &*other);
            }
            if let Ok(other) = b.borrow::<super::sequences::TweenInfo>() {
                return Ok(a.time == other.time
                    && a.style == other.style
                    && a.direction == other.direction
                    && a.repeats == other.repeats
                    && a.reverses == other.reverses
                    && a.delay == other.delay);
            }
            Ok(false)
        });
        methods.add_meta_method(MetaMethod::NewIndex, |_, _, _: (Value, Value)| {
            Err::<(), mlua::Error>(err("TweenInfo values are immutable"))
        });
    }
}

fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}
fn enum_value(lua: &Lua, kind: &str, id: i32) -> mlua::Result<AnyUserData> {
    let name = match (kind, id) {
        ("EasingStyle", 0) => "Linear",
        ("EasingStyle", 1) => "Sine",
        ("EasingStyle", 2) => "Back",
        ("EasingStyle", 3) => "Quad",
        ("EasingStyle", 4) => "Quart",
        ("EasingStyle", 5) => "Quint",
        ("EasingStyle", 6) => "Bounce",
        ("EasingStyle", 7) => "Elastic",
        ("EasingStyle", 8) => "Exponential",
        ("EasingStyle", 9) => "Circular",
        ("EasingStyle", _) => "Cubic",
        ("PlaybackState", 0) => "Begin",
        ("PlaybackState", 1) => "Delayed",
        ("PlaybackState", 2) => "Playing",
        ("PlaybackState", 3) => "Paused",
        ("PlaybackState", 4) => "Completed",
        ("PlaybackState", _) => "Cancelled",
        ("EasingDirection", 0) => "In",
        ("EasingDirection", 1) => "Out",
        _ => "InOut",
    };
    super::enums::enum_item(lua, kind, name)
}
fn enum_id(value: &Value, kind: &str, names: &[&str]) -> mlua::Result<i32> {
    let Value::UserData(item) = value else {
        return Err(err(format!("Enum.{kind} expected")));
    };
    if !super::enums::enum_item_matches(item, kind)? {
        return Err(err(format!("Enum.{kind} expected")));
    }
    let name = super::enums::enum_item_name(item)?;
    names
        .iter()
        .position(|item| *item == name)
        .map(|n| n as i32)
        .ok_or_else(|| err(format!("Enum.{kind} expected")))
}
fn tween_info_new(lua: &Lua, args: MultiValue) -> mlua::Result<AnyUserData> {
    // Argument rules are shared with the standalone TweenInfo (Roblox-checked).
    let info = super::sequences::parse_tween_info(&args.into_vec())?;
    lua.create_userdata(TweenInfo {
        time: info.time,
        style: info.style,
        direction: info.direction,
        repeats: info.repeats,
        reverses: info.reverses,
        delay: info.delay,
    })
}

type RetiredSignals = Rc<RefCell<Vec<(std::rc::Weak<RefCell<world::World>>, String)>>>;

#[derive(Clone)]
struct TweenState {
    destroyed: bool,
    name: Option<Rc<str>>,
    archivable: bool,
    tags: PlaybackTags,
    attributes: PlaybackAttributes,
    id: String,
    target: Option<String>,
    world: WorldRef,
    goals: Vec<(String, Json)>,
    // Parallel to immutable goals; only the goals need property names.
    starts: Vec<Json>,
    info: TweenInfo,
    elapsed: f64,
    clock_error: f64,
    state: i32,
    last: f64,
    last_error: Option<String>,
    /// A goal gave a number for a bool property or a bool for a number:
    /// Roblox (checked) creates the tween, and Play cancels it unchanged.
    cancel_on_play: bool,
    retired: std::rc::Weak<RefCell<Vec<(std::rc::Weak<RefCell<world::World>>, String)>>>,
}
impl Drop for TweenState {
    fn drop(&mut self) {
        if !self.id.is_empty() {
            if let Some(retired) = self.retired.upgrade() {
                if let Ok(mut queue) = retired.try_borrow_mut() {
                    queue.push((Rc::downgrade(&self.world), std::mem::take(&mut self.id)));
                }
            }
        }
    }
}
#[derive(Default)]
struct Store {
    clock: f64,
    mixer: Option<Box<modern_audio::Mixer>>,
    tweens: Vec<Rc<RefCell<TweenState>>>,
    sounds: Vec<SoundState>,
    /// Sound id -> its entry in `sounds`, so a lookup is not a scan over
    /// every tracked Sound. Every entry's id is present; when two worlds
    /// share an id the slot names one of them and `find_sound` falls back.
    sound_index: HashMap<String, usize>,
    decode_tick: u64,
    sound_scan: Option<(usize, u64)>,
    tracks: Vec<Rc<RefCell<TrackState>>>,
    retired_signals: RetiredSignals,
    // Only outstanding requests. Completed keys live in exactly one result map.
    animation_requested: HashSet<String>,
    #[cfg(test)]
    status_queries: std::cell::Cell<usize>,
    deferred_animations: std::collections::VecDeque<String>,
    preloaded: HashMap<Rc<str>, content_status::Cached>,
    preload_order: std::collections::VecDeque<Rc<str>>,
    /// Images and meshes asked of Roblox's asset delivery by a preload:
    /// unset while the answer is outstanding.
    delivery_checks: HashMap<Rc<str>, std::sync::Arc<std::sync::OnceLock<bool>>>,
    animation_errors: HashMap<String, String>,
    animation_clips: HashMap<String, Rc<animation_clip::Clip>>,
    local_curves: HashMap<String, Rc<crate::rust_host::curves::CurvePreview>>,
    local_graphs: HashMap<String, Rc<animation_parameters::LocalGraph>>,
    player_parameters: HashMap<String, mlua::Table>,
    players: HashMap<String, animation_player::Player>,
    animation_poses: animation_poses::State,
    evaluation_callbacks: Vec<String>,
    animation_clip_bytes: usize,
    last_clip_sweep: f64,
    next_animation_intent: u64,
    next_tween_id: u64,
}

pub(super) fn sound_bytes(lua: &Lua) -> usize {
    let store = lua.app_data_ref::<Store>();
    let mut bytes = modern_audio::storage_bytes(lua, store.as_ref().and_then(|s| s.mixer.as_deref()))
        + sound_loading::storage_bytes(lua);
    if let Some(store) = store {
        bytes += store.sounds.capacity() * std::mem::size_of::<SoundState>();
        for sound in &store.sounds {
            bytes += sound.id.capacity() + sound.asset.capacity()
                + sound.meter.as_deref().map_or(0, std::mem::size_of_val)
                + sound.regions.as_deref().map_or(0, std::mem::size_of_val);
        }
    }
    bytes
}

pub(super) fn animation_bytes(lua: &Lua) -> usize {
    use std::mem::size_of;
    let Some(store) = lua.app_data_ref::<Store>() else { return 0 };
    let mut clips = std::collections::HashSet::new();
    let mut rigs = std::collections::HashSet::new();
    let mut bytes = store.animation_clips.capacity() * size_of::<(String, Rc<animation_clip::Clip>)>()
        + store.tracks.capacity() * size_of::<Rc<RefCell<TrackState>>>();
    for name in store.local_curves.keys() {
        bytes += name.capacity();
    }
    for (name, clip) in &store.animation_clips {
        bytes += name.capacity();
        if clips.insert(Rc::as_ptr(clip)) {
            bytes += clip.storage_bytes(&mut rigs);
            bytes += clip.curves.as_ref().map_or(0, |tree| tree.bytes);
        }
    }
    for track in &store.tracks {
        bytes += size_of::<RefCell<TrackState>>();
        if let Ok(t) = track.try_borrow() {
            bytes += t.id.capacity() + t.name.capacity() + t.animator.capacity()
                + t.animation.capacity() + t.reference.capacity();
        }
    }
    bytes
}

fn shrink_vec<T>(vec: &mut Vec<T>) {
    let len = vec.len();
    let cap = vec.capacity();
    if len == 0 {
        if cap > 8 {
            vec.shrink_to_fit();
        }
    } else if cap > 16 && len * 4 <= cap {
        vec.shrink_to(len * 2);
    }
}

fn prune_tweens(tweens: &mut Vec<Rc<RefCell<TweenState>>>) {
    tweens.retain(|entry| {
        let Ok(s) = entry.try_borrow() else {
            return true;
        };
        matches!(s.state, 1 | 2)
    });
    shrink_vec(tweens);
}

fn drain_retired_signals(lua: &Lua) {
    let pending = {
        let Some(store) = lua.app_data_ref::<Store>() else {
            return;
        };
        let Ok(mut queue) = store.retired_signals.try_borrow_mut() else {
            return;
        };
        if queue.is_empty() {
            return;
        }
        let items = std::mem::take(&mut *queue);
        items
    };
    if lua.app_data_ref::<super::signals::SignalHubRef>().is_none() {
        return;
    }
    for (weak_world, id) in pending {
        if let Some(world) = weak_world.upgrade() {
            let _ = super::signals::cleanup_instance(lua, &world, &id);
        }
    }
}

#[derive(Clone)]
struct TweenHandle {
    state: Rc<RefCell<TweenState>>,
}
type PlaybackAttributes = Option<Rc<HashMap<String, Json>>>;

// Playback objects have no DataModel parent. Their tags belong to the
// underlying playback state, never to the target or the world tag index.
#[derive(Clone, Default)]
struct PlaybackTags(Option<Rc<Vec<String>>>);

impl PlaybackTags {
    fn call(&mut self, lua: &Lua, method: &str, tag: String) -> mlua::Result<MultiValue> {
        let tags = self.0.as_deref().map_or(&[][..], Vec::as_slice);
        let mut out = MultiValue::new();
        if method == "GetTags" {
            out.push_back(Value::Table(lua.create_sequence_from(tags.iter().map(String::as_str))?));
            return Ok(out);
        }
        let index = tags.binary_search(&tag);
        match (method, index) {
            ("HasTag", _) => out.push_back(Value::Boolean(index.is_ok())),
            ("AddTag", Err(i)) => {
                if tags.len() >= 256 { return Err(err("instance tag limit exceeded")); }
                Rc::make_mut(self.0.get_or_insert_with(Default::default)).insert(i, tag);
            }
            ("RemoveTag", Ok(i)) => {
                if tags.len() == 1 {
                    self.0 = None;
                } else {
                    Rc::make_mut(self.0.as_mut().unwrap()).remove(i);
                }
            }
            _ => {}
        }
        Ok(out)
    }
}

pub(super) fn is_playback_instance(ud: &AnyUserData) -> bool {
    ud.is::<TweenHandle>() || ud.is::<TrackHandle>()
}

pub(super) fn collection_tags(
    lua: &Lua, ctx: &WorldRef, method: &str, args: &[Value],
) -> mlua::Result<Option<MultiValue>> {
    let Some(Value::UserData(target)) = args.first() else { return Ok(None) };
    if !is_playback_instance(target) { return Ok(None); }
    macro_rules! dispatch {
        ($handle:ty) => {
            if let Ok(handle) = target.borrow::<$handle>() {
                if !Rc::ptr_eq(ctx, &handle.state.borrow().world) { return Ok(None); }
                let value = args.get(1).unwrap_or(&Value::Nil);
                if method == "HasTag" && value.is_nil() {
                    return Ok(Some(MultiValue::from_vec(vec![Value::Boolean(false)])));
                }
                if method == "GetTags" && args.len() != 1 {
                    return Err(err("GetTags expects one Instance"));
                }
                if method != "GetTags" && args.len() != 2 {
                    return Err(err(format!("{method} expects an Instance and tag")));
                }
                if matches!(method, "AddTag" | "RemoveTag") {
                    world::require_serial(lua, ctx, method)?;
                }
                let tag = if method == "GetTags" { String::new() } else {
                    super::services::tag_arg(lua, value, 2, 3)?
                };
                return handle.state.borrow_mut().tags.call(lua, method, tag).map(Some);
            }
        };
    }
    dispatch!(TweenHandle);
    dispatch!(TrackHandle);
    Ok(None)
}

macro_rules! playback_archivable {
    ($fields:ident) => {
        $fields.add_field_method_get("Destroying", |lua, this| {
            let state = this.state.borrow();
            super::signals::signal(lua, &state.world, &state.id, "Destroying")
        });
        $fields.add_field_method_get("Archivable", |_, this| Ok(this.state.borrow().archivable));
        $fields.add_field_method_set("Archivable", |lua, this, value: bool| {
            let (ctx, id) = {
                let mut state = this.state.borrow_mut();
                world::require_serial(lua, &state.world, "Archivable")?;
                if state.archivable == value { return Ok(()); }
                state.archivable = value;
                (state.world.clone(), state.id.clone())
            };
            world::emit_named_change(lua, &ctx, &id, "Archivable", "property:Archivable")
        });
    };
}

macro_rules! playback_attribute_methods {
    ($m:ident) => {
        for method in ["AddTag", "RemoveTag", "HasTag", "GetTags"] {
            $m.add_method(method, move |lua, this, value: Value| {
                if matches!(method, "AddTag" | "RemoveTag") {
                    world::require_serial(lua, &this.state.borrow().world, method)?;
                }
                let tag = if method == "GetTags" { String::new() } else {
                    super::services::tag_arg(lua, &value, 1, 1)?
                };
                this.state.borrow_mut().tags.call(lua, method, tag)
            });
        }
        $m.add_method("GetAttributeChangedSignal", |lua, this, key: String| {
            let s = this.state.borrow();
            super::signals::signal(lua, &s.world, &s.id, &format!("attribute:{key}"))
        });
        $m.add_method("GetAttribute", |lua, this, key: String| {
            let s = this.state.borrow();
            match s.attributes.as_ref().and_then(|a| a.get(&key)) {
                Some(v) => world::value_from_json(lua, &s.world, v),
                None => Ok(Value::Nil),
            }
        });
        $m.add_method("GetAttributes", |lua, this, ()| {
            let s = this.state.borrow();
            let out = lua.create_table()?;
            if let Some(attrs) = &s.attributes {
                for (key, v) in attrs.iter() {
                    out.raw_set(key.as_str(), world::value_from_json(lua, &s.world, v)?)?;
                }
            }
            Ok(out)
        });
        $m.add_method("SetAttribute", |lua, this, (key, value): (String, Value)| {
            world::require_serial(lua, &this.state.borrow().world, "SetAttribute")?;
            let Some((value, json)) = world::checked_attribute(lua, &key, value)? else {
                return Ok(());
            };
            let mut s = this.state.borrow_mut();
            let attrs = s.attributes.as_deref();
            let old = attrs.and_then(|a| a.get(&key));
            let next = (!value.is_nil()).then_some(&json);
            crate::engine_attributes::validate_local_write(
                &key, next, old.is_some(), true, attrs.map_or(0, HashMap::len),
            ).map_err(|e| err(e.to_string()))?;
            match (old, next) {
                (None, None) => return Ok(()),
                (Some(a), Some(b)) if super::property_events::property_equal("Value", a, b) => return Ok(()),
                (_, Some(_)) => {
                    Rc::make_mut(s.attributes.get_or_insert_with(Default::default)).insert(key.clone(), json);
                }
                (Some(_), None) => {
                    let attrs = Rc::make_mut(s.attributes.as_mut().unwrap());
                    attrs.remove(&key);
                    if attrs.is_empty() { s.attributes = None; }
                }
            }
            let (ctx, id) = (s.world.clone(), s.id.clone());
            drop(s);
            world::fire_attribute_changed(lua, &ctx, &id, &key)
        });
    };
}

impl TweenHandle {
    fn destroy(&self, lua: &Lua) -> mlua::Result<()> {
        let (world, id) = {
            let mut state = self.state.borrow_mut();
            world::require_serial(lua, &state.world, "Destroy")?;
            if state.destroyed { return Ok(()); }
            state.destroyed = true;
            (state.world.clone(), state.id.clone())
        };
        world.borrow().debris.forget_playback(lua, Rc::as_ptr(&self.state) as usize);
        let fired = playback_event(lua, &world, &id, "Destroying", vec![]);
        super::signals::cleanup_instance(lua, &world, &id)?;
        fired
    }

    fn name(&self) -> String {
        self.state.borrow().name.as_deref().unwrap_or("Tween").to_owned()
    }
}

impl UserData for TweenHandle {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        // Roblox (checked): typeof(tween) is "Instance" and tostring(tween) is
        // "Tween"; cleanup libraries (Trove/Maid) key off typeof == "Instance".
        f.add_meta_field("__type", "Instance");
        f.add_field_method_get("PlaybackState", |lua, this| {
            enum_value(lua, "PlaybackState", this.state.borrow().state)
        });
        f.add_field_method_get("AttributeChanged", |lua, this| {
            let s = this.state.borrow();
            super::signals::signal(lua, &s.world, &s.id, "AttributeChanged")
        });
        f.add_field_method_get("Completed", |lua, this| {
            let s = this.state.borrow();
            super::signals::signal(lua, &s.world, &s.id, "Completed")
        });
        f.add_field_method_get("Changed", |lua, this| {
            let s = this.state.borrow();
            super::signals::signal(lua, &s.world, &s.id, "Changed")
        });
        // A Roblox Tween is an Instance (Tween < TweenBase < Instance): scripts
        // read these and call Destroy/IsA on it (Steal An Egg: tween:Destroy()).
        f.add_field_method_get("ClassName", |_, _| Ok("Tween"));
        f.add_field_method_get("Name", |_, this| Ok(this.name()));
        f.add_field_method_set("Name", |lua, this, name: String| {
            let (ctx, id) = {
                let mut state = this.state.borrow_mut();
                world::require_serial(lua, &state.world, "Name")?;
                if state.name.as_deref().unwrap_or("Tween") == name { return Ok(()); }
                state.name = (name != "Tween").then(|| Rc::from(name));
                (state.world.clone(), state.id.clone())
            };
            world::emit_named_change(lua, &ctx, &id, "Name", "property:Name")
        });
        f.add_field_method_get("Parent", |_, _| Ok(Value::Nil));
        playback_archivable!(f);
        f.add_field_method_get("Instance", |lua, this| {
            let s = this.state.borrow();
            if let Some(target) = s.target.as_deref().filter(|id| s.world.borrow().nodes.is_live(id)) {
                world::instance(lua, &s.world, target)
            } else {
                Ok(Value::Nil)
            }
        });
        f.add_field_method_get("TweenInfo", |lua, this| {
            let info = this.state.borrow().info.clone();
            lua.create_userdata(info).map(Value::UserData)
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        playback_attribute_methods!(m);
        m.add_method("Clone", |lua, this, ()| {
            let source = this.state.borrow();
            world::require_serial(lua, &source.world, "Clone")?;
            if !source.archivable { return Ok(Value::Nil); }
            // The target and goals are constructor bindings, not ordinary
            // Instance properties. A clone starts detached with its own
            // signal identity and no active playback or Debris deadline.
            let mut store = ensure_store(lua);
            let id = store.next_tween_key();
            let state = Rc::new(RefCell::new(TweenState {
                id,
                world: source.world.clone(),
                name: source.name.clone(),
                attributes: source.attributes.clone(),
                tags: source.tags.clone(),
                info: source.info.clone(),
                archivable: true,
                destroyed: false,
                target: None,
                goals: Vec::new(),
                starts: Vec::new(),
                elapsed: 0.,
                state: 0,
                clock_error: 0.,
                last: 0.,
                last_error: None,
                cancel_on_play: false,
                retired: Rc::downgrade(&store.retired_signals),
            }));
            drop(store);
            drop(source);
            lua.create_userdata(TweenHandle { state }).map(Value::UserData)
        });
        m.add_method("GetPropertyChangedSignal", |lua, this, key: String| {
            if super::reflection::property("Tween", &key).is_none() {
                return Err(err(format!("{key} is not a valid property name.")));
            }
            let s = this.state.borrow();
            super::signals::signal(lua, &s.world, &s.id, &format!("property:{key}"))
        });
        m.add_method("Play", |lua, this, ()| super::immediate_signals::api_call(lua, || {
            if this.state.borrow().cancel_on_play {
                let mut s = this.state.borrow_mut();
                if s.state != 5 {
                    set_tween_state(lua, &mut s, 5)?;
                }
                return Ok(());
            }
            let mut s = this.state.borrow_mut();
            if matches!(s.state, 1 | 2) {
                return Ok(());
            }
            let Some(target) = &s.target else { return Ok(()) };
            // Validate before displacing a running tween. Resume keeps its original starts.
            if s.state != 3 {
                let mut starts = Vec::with_capacity(s.goals.len());
                for (key, goal) in &s.goals {
                    // A property the server left out holds its default, which is
                    // where the tween starts (as a script's read of it says).
                    let start = full_cframe(world::effective_property(&s.world, target, key)?);
                    if !compatible(&start, goal) {
                        return Err(err("Tween target property changed type"));
                    }
                    starts.push(start);
                }
                s.starts = starts;
                s.elapsed = 0.;
                s.clock_error = 0.;
                s.last = 0.;
                s.last_error = None;
            }
            {
                let mut store = lua
                    .app_data_mut::<Store>()
                    .ok_or_else(|| err("Tween playback store is unavailable"))?;
                let mut cancelled = false;
                for prior in &store.tweens {
                    if Rc::ptr_eq(prior, &this.state) {
                        continue;
                    }
                    let mut previous = prior.borrow_mut();
                    if previous.target == s.target
                        && (previous.state == 1 || previous.state == 2)
                        && previous
                            .goals
                            .iter()
                            .any(|(key, _)| s.goals.iter().any(|(goal, _)| goal == key))
                    {
                        previous.elapsed = 0.;
                        previous.last = 0.;
                        previous.starts = Vec::new();
                        set_tween_state(lua, &mut previous, 5)?;
                        cancelled = true;
                    }
                }
                if cancelled {
                    prune_tweens(&mut store.tweens);
                }
                if !store.tweens.iter().any(|t| Rc::ptr_eq(t, &this.state)) {
                    store.tweens.push(this.state.clone());
                }
            }
            drain_retired_signals(lua);
            let state = if s.elapsed < s.info.delay { 1 } else { 2 };
            set_tween_state(lua, &mut s, state)
        }));
        // Roblox (checked): Destroy on a tween doesn't stop it; a later Play
        // still runs. Retire listeners independently of the playback clock.
        m.add_meta_method(MetaMethod::ToString, |_, this, ()| Ok(this.name()));
        m.add_method("Destroy", |lua, this, ()| this.destroy(lua));
        m.add_method("IsA", |_, _, class: String| {
            Ok(matches!(class.as_str(), "Tween" | "TweenBase" | "Instance"))
        });
        m.add_method("GetFullName", |_, this, ()| Ok(this.name()));
        m.add_method("IsDescendantOf", |_, _, _: Value| Ok(false));
        m.add_method("FindFirstChild", |_, _, _: MultiValue| Ok(Value::Nil));
        m.add_method("GetChildren", |lua, _, ()| lua.create_table());
        m.add_method("Pause", |lua, this, ()| super::immediate_signals::api_call(lua, || {
            let mut s = this.state.borrow_mut();
            if s.state == 2 {
                set_tween_state(lua, &mut s, 3)?;
                drop(s);
                if let Some(mut store) = lua.app_data_mut::<Store>() {
                    prune_tweens(&mut store.tweens);
                }
            }
            Ok(())
        }));
        m.add_method("Cancel", |lua, this, ()| super::immediate_signals::api_call(lua, || {
            let cancelled = {
                let mut s = this.state.borrow_mut();
                if s.state != 0 && s.state != 5 {
                    s.elapsed = 0.;
                    s.last = 0.;
                    s.starts = Vec::new();
                    set_tween_state(lua, &mut s, 5)?;
                    true
                } else {
                    false
                }
            };
            if cancelled {
                if let Some(mut store) = lua.app_data_mut::<Store>() {
                    prune_tweens(&mut store.tweens);
                }
                drain_retired_signals(lua);
            }
            Ok(())
        }));
    }
}
fn set_tween_state(lua: &Lua, s: &mut TweenState, state: i32) -> mlua::Result<()> {
    if s.state == state {
        return Ok(());
    }
    s.state = state;
    if lua.app_data_ref::<super::signals::SignalHubRef>().is_none() {
        return Ok(());
    }
    world::emit_named_change(lua, &s.world, &s.id, "PlaybackState", "property:PlaybackState")?;
    if !matches!(state, 4 | 5) || !super::signals::has_signal_key(lua, &s.world, &s.id, "Completed") {
        return Ok(());
    }
    super::signals::fire(
        lua,
        &s.world,
        &s.id,
        "Completed",
        MultiValue::from_vec(vec![Value::UserData(enum_value(
            lua,
            "PlaybackState",
            state,
        )?)]),
    )
}
fn tween_service_receiver(ctx: &WorldRef, id: &str, method: &str) -> mlua::Result<()> {
    let world = ctx.borrow();
    if !world.nodes.is_live(id) || world.nodes.class_name(id) != Some("TweenService") {
        return Err(err(format!("TweenService:{method} requires a live TweenService")));
    }
    Ok(())
}
fn extract_tween_info(value: &Value) -> mlua::Result<TweenInfo> {
    let Value::UserData(u) = value else {
        return Err(err("TweenInfo expected"));
    };
    if let Ok(info) = u.borrow::<TweenInfo>() {
        // TweenInfo.new keeps NaN, negative and infinite times (as Roblox
        // does); the tween clock treats them as instant / very long.
        let mut info = info.clone();
        let sane = |v: f64| if v.is_nan() || v < 0. { 0. } else { v.min(1e9) };
        info.time = sane(info.time);
        info.delay = sane(info.delay);
        return Ok(info);
    }
    if let Ok(seq_info) = u.borrow::<super::sequences::TweenInfo>() {
        if !seq_info.time.is_finite()
            || seq_info.time < 0.
            || seq_info.time > 86400.
            || !seq_info.delay.is_finite()
            || seq_info.delay < 0.
            || seq_info.delay > 86400.
        {
            return Err(err(
                "TweenInfo time and delay must be finite and within 86400 seconds",
            ));
        }
        if seq_info.repeats < -1 {
            return Err(err("TweenInfo.RepeatCount must be an integer >= -1"));
        }
        return Ok(TweenInfo {
            time: seq_info.time,
            style: seq_info.style,
            direction: seq_info.direction,
            repeats: seq_info.repeats,
            reverses: seq_info.reverses,
            delay: seq_info.delay,
        });
    }
    Err(err("TweenInfo expected"))
}
/// Roblox (checked) takes a number for an enum item's value (Material = 288
/// tweens to Neon): the goal becomes that item.
fn scalar_goal(start: &Json, goal: Json) -> Json {
    match (start, &goal) {
        (Json::Object(map), Json::Number(n)) => {
            let Some(kind) = map.get("$enum").and_then(|e| e.get("type")).and_then(Json::as_str) else {
                return goal;
            };
            let Some(value) = n.as_f64().map(|n| n as i32) else {
                return goal;
            };
            super::enums::catalog_name(kind, i64::from(value))
                .map(|name| json!({"$enum": {"type": kind, "name": name, "value": value}}))
                .unwrap_or(goal)
        }
        _ => goal,
    }
}

fn tween_create(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    tween_service_receiver(ctx, id, "Create")?;
    let a = args.into_vec();
    if a.len() != 3 {
        return Err(err(
            "TweenService:Create expects instance, TweenInfo, and goals",
        ));
    }
    let info = extract_tween_info(&a[1])?;
    let Value::Table(goals) = &a[2] else {
        return Err(err("Tween goals must be a table"));
    };
    // Roblox (checked): a goals table with array items is refused by the
    // Dictionary cast.
    if goals.raw_len() > 0 {
        return Err(err("Unable to cast Array to Dictionary"));
    }
    // Roblox (checked): a nil Instance makes a Tween that plays without
    // effect, unless there are goals to set.
    let target = if a[0].is_nil() {
        if goals.clone().pairs::<Value, Value>().next().is_some() {
            return Err(err("TweenService:Create failed because Instance is null"));
        }
        String::new()
    } else {
        let target =
            world::instance_id(&a[0]).ok_or_else(|| err("Unable to cast value to Object"))?;
        // Roblox (checked) creates and plays a tween on a destroyed or unparented
        // Instance without error; it just changes a detached object.
        if !world::instance_belongs_to(&a[0], ctx) || !ctx.borrow().nodes.contains_key(&target) {
            return Err(err("Unable to cast value to Object"));
        }
        target
    };
    let class_name = ctx.borrow().nodes.class_name(&target).unwrap_or_default().to_owned();
    let mut values = Vec::new();
    let mut cancel_on_play = false;
    for pair in goals.clone().pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Value::String(key) = key else {
            return Err(err("Unable to cast Array to Dictionary"));
        };
        let key = key.to_str()?.to_string();
        if key.is_empty() || key.len() > 128 || values.len() >= TWEEN_GOAL_LIMIT {
            return Err(err("Tween goals exceed property limits"));
        }
        let given = match &value {
            Value::Number(_) | Value::Integer(_) => "double".to_owned(),
            Value::Boolean(_) => "bool".to_owned(),
            _ => match world::luau_typeof(lua, &value).as_str() {
                "CFrame" => "CoordinateFrame".to_owned(),
                "EnumItem" => "token".to_owned(),
                other => other.to_owned(),
            },
        };
        let mut known = false;
        if let Some(message) = super::reflection::tween_goal_error(&class_name, &key, &given, &mut known) {
            return Err(err(message));
        }
        if !known && world::get_property(ctx, &target, &key).is_err() {
            return Err(err(format!(
                "TweenService:Create no property named '{key}' for object '{class_name}'"
            )));
        }
        // A deprecated alias (a Frame's Transparency) moves its current twin,
        // the value both names read.
        let key = super::reflection::script_alias_of(&class_name, &key).map_or(key, str::to_owned);
        // Received CFrames (properties and attributes) can carry a compact
        // rotation id or packed quaternion; tween between full matrices.
        let goal = full_cframe(values::to_json(lua, &value)?);
        // The value a script reads, so a property the server never sent because it
        // holds its default (Lighting.FogEnd, ColorShift_Bottom, ExposureCompensation)
        // starts from that default instead of failing the Create.
        let start = full_cframe(world::effective_property(ctx, &target, &key)?);
        let goal = scalar_goal(&start, goal);
        if matches!((&start, &goal), (Json::Bool(_), Json::Number(_)) | (Json::Number(_), Json::Bool(_))) {
            cancel_on_play = true;
            continue;
        }
        if !compatible(&start, &goal) {
            let shown = |v: &serde_json::Value| v.to_string().chars().take(160).collect::<String>();
            return Err(err(format!(
                "Tween goal for {key} must match an existing supported property (current {}, goal {})",
                shown(&start),
                shown(&goal)
            )));
        }
        values.push((key, goal));
    }
    // Roblox (checked) makes a Tween with no goals; playing it changes nothing.
    let state = {
        let mut store = ensure_store(lua);
        // Lua handles own idle tweens. Only Play adds a clock reference.
        let tween_id = store.next_tween_key();
        let retired = Rc::downgrade(&store.retired_signals);
        Rc::new(RefCell::new(TweenState {
            destroyed: false,
            name: None,
            archivable: true,
            tags: Default::default(),
            attributes: None,
            id: tween_id,
            target: Some(target),
            world: ctx.clone(),
            goals: values,
            starts: Vec::new(),
            info,
            elapsed: 0.,
            state: 0,
            clock_error: 0.,
            last: 0.,
            last_error: None,
            cancel_on_play,
            retired,
        }))
    };
    drain_retired_signals(lua);
    Ok(MultiValue::from_vec(vec![Value::UserData(
        lua.create_userdata(TweenHandle { state })?,
    )]))
}
impl Store {
    fn next_tween_key(&mut self) -> String {
        self.next_tween_id = self.next_tween_id.wrapping_add(1).max(1);
        format!("local-tween-{}", self.next_tween_id)
    }
}

fn tween_get_value(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    tween_service_receiver(ctx, id, "GetValue")?;
    let a = args.into_vec();
    if a.len() < 3 {
        return Err(err(
            "TweenService:GetValue expects alpha, EasingStyle and EasingDirection",
        ));
    }
    // Roblox (checked): alpha is clamped, so math.huge gives 1, and NaN
    // passes through.
    let alpha = match a[0] {
        Value::Number(n) => n,
        Value::Integer(n) => n as f64,
        _ => return Err(err("number expected")),
    };
    // Roblox (checked): the two newer styles have their own message.
    if let Value::UserData(item) = &a[1] {
        if super::enums::enum_item_matches(item, "EasingStyle")?
            && matches!(super::enums::enum_item_value(item)?, 11 | 12)
        {
            return Err(err(
                "TweenService:GetValue does not support Enum.EasingStyle.Spring or Enum.EasingStyle.Bezier",
            ));
        }
    }
    let style = enum_id(
        &a[1],
        "EasingStyle",
        &[
            "Linear",
            "Sine",
            "Back",
            "Quad",
            "Quart",
            "Quint",
            "Bounce",
            "Elastic",
            "Exponential",
            "Circular",
            "Cubic",
        ],
    )?;
    let direction = enum_id(&a[2], "EasingDirection", &["In", "Out", "InOut"])?;
    Ok(MultiValue::from_vec(vec![Value::Number(ease(
        style, direction, alpha,
    ))]))
}
const MAX_UDIM_SCALE: f64 = 1.0e9;

fn parse_f64_n<const N: usize>(v: &Json) -> Option<[f64; N]> {
    let items = v.as_array()?;
    if items.len() != N {
        return None;
    }
    let mut out = [0.0; N];
    for (i, item) in items.iter().enumerate() {
        let n = item.as_f64()?;
        if !n.is_finite() {
            return None;
        }
        out[i] = n;
    }
    Some(out)
}
fn parse_f32_n<const N: usize>(v: &Json) -> Option<[f64; N]> {
    let out = parse_f64_n::<N>(v)?;
    if out
        .iter()
        .any(|n| n.abs() > f32::MAX as f64 || !(*n as f32).is_finite())
    {
        return None;
    }
    Some(out)
}
fn parse_i16_n<const N: usize>(v: &Json) -> Option<[i16; N]> {
    let items = v.as_array()?;
    if items.len() != N {
        return None;
    }
    let mut out = [0i16; N];
    for (i, item) in items.iter().enumerate() {
        let n = if let Some(int) = item.as_i64() {
            i16::try_from(int).ok()?
        } else {
            let f = item.as_f64()?;
            if !f.is_finite() || f.fract() != 0.0 || f < i16::MIN as f64 || f > i16::MAX as f64 {
                return None;
            }
            f as i16
        };
        out[i] = n;
    }
    Some(out)
}
fn parse_udim_payload(v: &Json) -> Option<(f64, i32)> {
    let [scale, offset] = parse_f64_n::<2>(v)?;
    if scale.abs() > MAX_UDIM_SCALE || offset.abs() > i32::MAX as f64 {
        return None;
    }
    Some((scale, offset.trunc() as i32))
}
fn parse_udim2_payload(v: &Json) -> Option<((f64, i32), (f64, i32))> {
    let pair = v.as_array().filter(|a| a.len() == 2)?;
    let x = parse_udim_payload(pair[0].as_object().filter(|o| o.len() == 1)?.get("$udim")?)?;
    let y = parse_udim_payload(pair[1].as_object().filter(|o| o.len() == 1)?.get("$udim")?)?;
    Some((x, y))
}
fn parse_rect_payload(v: &Json) -> Option<[f64; 4]> {
    let pair = v.as_array().filter(|a| a.len() == 2)?;
    let [x0, y0] =
        parse_f32_n::<2>(pair[0].as_object().filter(|o| o.len() == 1)?.get("$vector2")?)?;
    let [x1, y1] =
        parse_f32_n::<2>(pair[1].as_object().filter(|o| o.len() == 1)?.get("$vector2")?)?;
    Some([x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)])
}
fn parse_number_range_payload(v: &Json) -> Option<[f64; 2]> {
    let [min, max] = parse_f32_n::<2>(v)?;
    if (min as f32) > (max as f32) {
        return None;
    }
    Some([min, max])
}
pub(super) fn full_cframe(value: Json) -> Json {
    let Some(frame) = value
        .get("$cframe")
        .filter(|f| f.get("rotation").and_then(Json::as_array).is_none())
    else {
        return value;
    };
    match (crate::live_physics::parse_frame_rotation(frame), frame.get("position")) {
        (Some(rotation), Some(position)) => {
            serde_json::json!({"$cframe": {"position": position, "rotation": rotation}})
        }
        _ => value,
    }
}
fn parse_cframe_payload(v: &Json) -> Option<([f64; 3], [f64; 9])> {
    let obj = v.as_object()?;
    let pos = parse_f64_n::<3>(obj.get("position")?)?;
    let rot = parse_f64_n::<9>(obj.get("rotation")?)?;
    super::cframe::matrix_quat(rot).ok()?;
    Some((pos, rot))
}
fn numeric_tree_match(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Number(x), Json::Number(y)) => {
            x.as_f64().is_some_and(f64::is_finite) && y.as_f64().is_some_and(f64::is_finite)
        }
        (Json::Array(x), Json::Array(y)) => {
            !x.is_empty()
                && x.len() <= 12
                && x.len() == y.len()
                && x.iter().zip(y).all(|(ax, by)| numeric_tree_match(ax, by))
        }
        _ => false,
    }
}
/// A NaN or infinite number, as values::to_json writes one ({"$number":"nan"}).
fn is_nonfinite_tag(v: &Json) -> bool {
    v.as_object().is_some_and(|o| o.len() == 1 && o.contains_key("$number"))
}
fn has_nonfinite(v: &Json) -> bool {
    match v {
        Json::Array(items) => items.iter().any(has_nonfinite),
        Json::Object(o) => is_nonfinite_tag(v) || o.values().any(has_nonfinite),
        _ => false,
    }
}
/// Same type and layout, counting a non-finite number as a number.
fn same_shape(a: &Json, b: &Json) -> bool {
    let number = |v: &Json| v.is_number() || is_nonfinite_tag(v);
    match (a, b) {
        _ if number(a) || number(b) => number(a) && number(b),
        (Json::Array(x), Json::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same_shape(p, q)),
        (Json::Object(x), Json::Object(y)) => x.len() == y.len()
            && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same_shape(v, w))),
        (Json::Bool(_), Json::Bool(_)) | (Json::String(_), Json::String(_)) => true,
        _ => false,
    }
}

/// What a real 0.751 client warns when a track's animation did not load, in its two
/// texts (from the binary): "Invalid animation id '%s': %s" for an id it cannot read,
/// else "Failed to load animation with sanitized ID %s: %s" with the id as it asked
/// for it (`rbxassetid://N`, with no spaces around the digits).
pub(super) fn animation_load_warning(reference: &str, failure: &str) -> String {
    use crate::animation_assets::{AssetError, Reference};
    if failure == AssetError::InvalidReference.code() || failure == AssetError::InvalidPath.code() {
        return format!("Invalid animation id '{reference}': {failure}");
    }
    let id = Reference::parse(reference).map_or_else(|_| reference.to_owned(), |parsed| parsed.canonical());
    format!("Failed to load animation with sanitized ID {id}: {failure}")
}

pub(super) fn compatible(a: &Json, b: &Json) -> bool {
    // Roblox does no finite check on goals: a NaN CFrame (Arsenal computes
    // one) tweens like any other and the property ends NaN.
    if has_nonfinite(a) || has_nonfinite(b) {
        return same_shape(a, b);
    }
    match (a, b) {
        (Json::Number(x), Json::Number(y)) => {
            x.as_f64().is_some_and(f64::is_finite) && y.as_f64().is_some_and(f64::is_finite)
        }
        (Json::Bool(_), Json::Bool(_)) => true,
        (Json::Array(x), Json::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(ax, by)| numeric_tree_match(ax, by))
        }
        (Json::Object(x), Json::Object(y)) => {
            if x.len() != 1 || y.len() != 1 {
                return false;
            }
            let Some((tag, av)) = x.iter().next() else {
                return false;
            };
            let Some(bv) = y.get(tag) else { return false };
            match tag.as_str() {
                "$udim" => parse_udim_payload(av).is_some() && parse_udim_payload(bv).is_some(),
                "$udim2" => parse_udim2_payload(av).is_some() && parse_udim2_payload(bv).is_some(),
                "$rect" => parse_rect_payload(av).is_some() && parse_rect_payload(bv).is_some(),
                "$number_range" => {
                    parse_number_range_payload(av).is_some()
                        && parse_number_range_payload(bv).is_some()
                }
                "$vector2" => parse_f64_n::<2>(av).is_some() && parse_f64_n::<2>(bv).is_some(),
                "$vector3" => parse_f32_n::<3>(av).is_some() && parse_f32_n::<3>(bv).is_some(),
                "$vector2int16" => parse_i16_n::<2>(av).is_some() && parse_i16_n::<2>(bv).is_some(),
                "$vector3int16" => parse_i16_n::<3>(av).is_some() && parse_i16_n::<3>(bv).is_some(),
                "$color3" => parse_f64_n::<3>(av).is_some() && parse_f64_n::<3>(bv).is_some(),
                "$cframe" => {
                    parse_cframe_payload(av).is_some() && parse_cframe_payload(bv).is_some()
                }
                // An enum property takes its new item at the end (Roblox, checked:
                // Material = 288 ends as Neon).
                "$enum" => av.get("type").is_some() && av.get("type") == bv.get("type"),
                _ => false,
            }
        }
        _ => false,
    }
}
/// The enum item a tween from `a` to `b` has reached at `t`: the last item
/// value passed on the way.
fn lerp_enum(a: &Json, b: &Json, t: f64) -> Option<Json> {
    let kind = a.get("type")?.as_str()?;
    let (from, to) = (a.get("value")?.as_i64()?, b.get("value")?.as_i64()?);
    if t >= 1. {
        return Some(b.clone());
    }
    let at = lerp_f64(from as f64, to as f64, t.max(0.));
    let items = super::enums::catalog_iter(kind)?;
    let (low, high) = (from.min(to), from.max(to));
    let passed = items.filter(|(_, v)| (low..=high).contains(&(*v as i64)));
    let (name, value) = if to >= from {
        passed.filter(|(_, v)| *v as f64 <= at).max_by_key(|(_, v)| *v)?
    } else {
        passed.filter(|(_, v)| *v as f64 >= at).min_by_key(|(_, v)| *v)?
    };
    Some(json!({"type": kind, "name": name, "value": value}))
}
/// Sound.Volume keeps 0..10 and never raises: games lerp it with frame time
/// and overshoot below 0 on a long frame (Arsenal's menu music does).
fn clamp_volume(n: f64) -> f64 {
    let n = n as f32 as f64;
    if n.is_nan() { 0.0 } else { n.clamp(0.0, 10.0) }
}
fn lerp_f64(a: f64, b: f64, t: f64) -> f64 {
    if t == 0.0 {
        return a;
    }
    if t == 1.0 {
        return b;
    }
    let diff = b - a;
    let raw = if diff.is_finite() {
        a + diff * t
    } else {
        a * (1.0 - t) + b * t
    };
    if raw.is_nan() {
        if t >= 1.0 { b } else { a }
    } else {
        raw.clamp(-f64::MAX, f64::MAX)
    }
}
fn lerp_f32(a: f64, b: f64, t: f64) -> f32 {
    lerp_f64(a, b, t).clamp(-(f32::MAX as f64), f32::MAX as f64) as f32
}
fn lerp_i16(a: i16, b: i16, t: f64) -> i16 {
    if t == 0.0 {
        a
    } else if t == 1.0 {
        b
    } else {
        (a as f64 + (b as f64 - a as f64) * t)
            .round()
            .clamp(i16::MIN as f64, i16::MAX as f64) as i16
    }
}
fn lerp_udim((s0, o0): (f64, i32), (s1, o1): (f64, i32), t: f64) -> Json {
    let scale = lerp_f64(s0, s1, t).clamp(-MAX_UDIM_SCALE, MAX_UDIM_SCALE);
    let offset = if t == 0.0 {
        o0
    } else if t == 1.0 {
        o1
    } else {
        (o0 as f64 + (o1 as f64 - o0 as f64) * t)
            .round()
            .clamp(i32::MIN as f64, i32::MAX as f64) as i32
    };
    json!({"$udim": [scale, offset]})
}
fn interpolate(a: &Json, b: &Json, t: f64) -> Json {
    match (a, b) {
        (Json::Number(x), Json::Number(y)) => {
            json!(lerp_f64(x.as_f64().unwrap_or(0.), y.as_f64().unwrap_or(0.), t))
        }
        (Json::Bool(x), Json::Bool(y)) => {
            json!(((*x as i32 as f64) + ((*y as i32 - *x as i32) as f64) * t.clamp(0.0, 1.0)) != 0.)
        }
        (Json::Array(x), Json::Array(y)) => {
            Json::Array(x.iter().zip(y).map(|(ax, by)| interpolate(ax, by, t)).collect())
        }
        _ => {
            if t >= 1. {
                b.clone()
            } else {
                a.clone()
            }
        }
    }
}
pub(super) fn tween_value(_lua: &Lua, a: &Json, b: &Json, t: f64) -> mlua::Result<Json> {
    sample_value(a, b, t)
}

pub(super) fn sample_value(a: &Json, b: &Json, t: f64) -> mlua::Result<Json> {
    if !t.is_finite() {
        return Err(err("Tween alpha must be finite"));
    }
    // a + (b - a) * t with a non-finite part is non-finite for every t > 0.
    if has_nonfinite(a) || has_nonfinite(b) {
        return Ok(if t > 0.0 { b.clone() } else { a.clone() });
    }
    if let (Json::Object(x), Json::Object(y)) = (a, b) {
        if x.len() == 1 && y.len() == 1 {
            if let Some((tag, av)) = x.iter().next() {
                if let Some(bv) = y.get(tag) {
                    return match tag.as_str() {
                        "$udim" => {
                            let (Some(u0), Some(u1)) =
                                (parse_udim_payload(av), parse_udim_payload(bv))
                            else {
                                return Err(err("invalid UDim tween value"));
                            };
                            Ok(lerp_udim(u0, u1, t))
                        }
                        "$udim2" => {
                            let (Some((x0, y0)), Some((x1, y1))) =
                                (parse_udim2_payload(av), parse_udim2_payload(bv))
                            else {
                                return Err(err("invalid UDim2 tween value"));
                            };
                            Ok(json!({"$udim2": [lerp_udim(x0, x1, t), lerp_udim(y0, y1, t)]}))
                        }
                        "$rect" => {
                            let (Some(r0), Some(r1)) =
                                (parse_rect_payload(av), parse_rect_payload(bv))
                            else {
                                return Err(err("invalid Rect tween value"));
                            };
                            let ax = lerp_f32(r0[0], r1[0], t);
                            let ay = lerp_f32(r0[1], r1[1], t);
                            let bx = lerp_f32(r0[2], r1[2], t);
                            let by = lerp_f32(r0[3], r1[3], t);
                            Ok(json!({
                                "$rect": [
                                    {"$vector2": [ax.min(bx), ay.min(by)]},
                                    {"$vector2": [ax.max(bx), ay.max(by)]}
                                ]
                            }))
                        }
                        "$number_range" => {
                            let (Some([min0, max0]), Some([min1, max1])) =
                                (parse_number_range_payload(av), parse_number_range_payload(bv))
                            else {
                                return Err(err("invalid NumberRange tween value"));
                            };
                            let lo = lerp_f32(min0, min1, t);
                            let hi = lerp_f32(max0, max1, t);
                            Ok(json!({"$number_range": [lo.min(hi), lo.max(hi)]}))
                        }
                        "$vector2" => {
                            let (Some(v0), Some(v1)) = (parse_f64_n::<2>(av), parse_f64_n::<2>(bv))
                            else {
                                return Err(err("invalid Vector2 tween value"));
                            };
                            Ok(json!({
                                "$vector2": [lerp_f64(v0[0], v1[0], t), lerp_f64(v0[1], v1[1], t)]
                            }))
                        }
                        "$vector3" => {
                            let (Some(v0), Some(v1)) = (parse_f32_n::<3>(av), parse_f32_n::<3>(bv))
                            else {
                                return Err(err("invalid Vector3 tween value"));
                            };
                            Ok(json!({
                                "$vector3": [
                                    lerp_f32(v0[0], v1[0], t) as f64,
                                    lerp_f32(v0[1], v1[1], t) as f64,
                                    lerp_f32(v0[2], v1[2], t) as f64
                                ]
                            }))
                        }
                        "$vector2int16" => {
                            let (Some(v0), Some(v1)) = (parse_i16_n::<2>(av), parse_i16_n::<2>(bv))
                            else {
                                return Err(err("invalid Vector2int16 tween value"));
                            };
                            Ok(json!({
                                "$vector2int16": [lerp_i16(v0[0], v1[0], t), lerp_i16(v0[1], v1[1], t)]
                            }))
                        }
                        "$vector3int16" => {
                            let (Some(v0), Some(v1)) = (parse_i16_n::<3>(av), parse_i16_n::<3>(bv))
                            else {
                                return Err(err("invalid Vector3int16 tween value"));
                            };
                            Ok(json!({
                                "$vector3int16": [
                                    lerp_i16(v0[0], v1[0], t),
                                    lerp_i16(v0[1], v1[1], t),
                                    lerp_i16(v0[2], v1[2], t)
                                ]
                            }))
                        }
                        "$color3" => {
                            let (Some(c0), Some(c1)) = (parse_f64_n::<3>(av), parse_f64_n::<3>(bv))
                            else {
                                return Err(err("invalid Color3 tween value"));
                            };
                            Ok(json!({
                                "$color3": [
                                    lerp_f64(c0[0], c1[0], t),
                                    lerp_f64(c0[1], c1[1], t),
                                    lerp_f64(c0[2], c1[2], t)
                                ]
                            }))
                        }
                        "$cframe" => {
                            let (Some((p0, r0)), Some((p1, r1))) =
                                (parse_cframe_payload(av), parse_cframe_payload(bv))
                            else {
                                return Err(err("invalid CFrame tween value"));
                            };
                            let pos = [
                                lerp_f64(p0[0], p1[0], t),
                                lerp_f64(p0[1], p1[1], t),
                                lerp_f64(p0[2], p1[2], t),
                            ];
                            let rot = super::cframe::slerp(r0, r1, t)?;
                            Ok(json!({"$cframe": {"position": pos, "rotation": rot}}))
                        }
                        // Roblox (checked) steps an enum property through
                        // the items between start and goal by value
                        // (Plastic 256, SmoothPlastic 272, Neon 288).
                        "$enum" => Ok(lerp_enum(av, bv, t).map_or_else(
                            || if t >= 1. { b.clone() } else { a.clone() },
                            |item| json!({ "$enum": item }),
                        )),
                        _ => Err(err("unsupported tween value type")),
                    };
                }
            }
        }
    }
    Ok(interpolate(a, b, t))
}

pub(super) fn ease(style: i32, direction: i32, x: f64) -> f64 {
    fn inside(s: i32, x: f64) -> f64 {
        let pi = std::f64::consts::PI;
        match s {
            0 => x,
            1 => 1. - (x * pi / 2.).cos(),
            2 => x * x * (2.70158 * x - 1.70158),
            3 => x * x,
            4 => x.powi(4),
            5 => x.powi(5),
            6 => 1. - bounce(1. - x),
            7 => {
                if x == 0. || x == 1. {
                    x
                } else {
                    // Roblox's elastic (checked on a server): period 4/13,
                    // phase 1/13. sin(k*pi) is exactly zero, so the curve's
                    // crossings return 0 rather than float noise.
                    let phase = (x - 1. - 1. / 13.) * 6.5;
                    if phase == phase.round() {
                        0.
                    } else {
                        -(2f64.powf(10. * x - 10.)) * (phase * pi).sin()
                    }
                }
            }
            8 => {
                if x == 0. {
                    0.
                } else {
                    2f64.powf(10. * x - 10.)
                }
            }
            9 => 1. - (1. - x * x).sqrt(),
            _ => x.powi(3),
        }
    }
    fn bounce(mut x: f64) -> f64 {
        if x < 1. / 2.75 {
            7.5625 * x * x
        } else if x < 2. / 2.75 {
            x -= 1.5 / 2.75;
            7.5625 * x * x + 0.75
        } else if x < 2.5 / 2.75 {
            x -= 2.25 / 2.75;
            7.5625 * x * x + 0.9375
        } else {
            x -= 2.625 / 2.75;
            7.5625 * x * x + 0.984375
        }
    }
    let x = x.clamp(0., 1.);
    if x == 0. || x == 1. {
        return x;
    }
    match direction {
        0 => inside(style, x),
        1 => 1. - inside(style, 1. - x),
        _ => {
            if x < 0.5 {
                inside(style, x * 2.) * 0.5
            } else {
                1. - inside(style, (1. - x) * 2.) * 0.5
            }
        }
    }
}

fn world_key(ctx: &WorldRef) -> usize {
    Rc::as_ptr(ctx) as usize
}

fn playback_bounds(play: [f64; 2], repeat: [f64; 2], len: f64) -> ([f64; 2], [f64; 2]) {
    let mut playback = play.map(|v| v.clamp(0., len));
    if playback[0] >= playback[1] {
        playback = [0., len];
    }
    let mut repeat = repeat.map(|v| v.clamp(playback[0], playback[1]));
    if repeat[1] <= repeat[0] {
        repeat = playback;
    }
    (playback, repeat)
}

struct SoundRegions {
    play: [f64; 2],
    repeat: [f64; 2],
}

impl SoundRegions {
    fn read(ctx: &WorldRef, id: &str) -> Box<Self> {
        Box::new(Self {
            play: modern_audio::region(ctx, id, "PlaybackRegion"),
            repeat: modern_audio::region(ctx, id, "LoopRegion"),
        })
    }
}

impl SoundState {
    fn replace_asset(&mut self, asset: String) {
        self.meter = None;
        self.asset = asset;
        self.position = 0.;
        self.requested_position = 0.;
        self.duration = None;
        self.loaded = false;
        self.attempted = false;
        self.decode_failed = false;
        self.playing = false;
        self.loops = 0;
        self.mixer_pending = false;
        self.pending = None;
        self.pending_action = None;
    }

    fn bounds(&self) -> ([f64; 2], [f64; 2]) {
        let len = self.duration.unwrap_or(86400.).max(0.);
        match &self.regions {
            Some(r) => playback_bounds(r.play, r.repeat, len),
            None => ([0., len], [0., len]),
        }
    }
}

enum PendingSoundStart {
    Play,
    Resume,
}

struct SoundState {
    meter: Option<Box<modern_audio::SoundMeter>>,
    regions: Option<Box<SoundRegions>>,
    world_key: usize,
    world: std::rc::Weak<RefCell<world::World>>,
    id: String,
    asset: String,
    attempted: bool,
    decode_failed: bool,
    position: f64,
    requested_position: f64,
    duration: Option<f64>,
    playing: bool,
    loaded: bool,
    looped: bool,
    speed: f64,
    volume: f64,
    loops: u64,
    pending: Option<Rc<RefCell<WorkspaceDecode>>>,
    mixer_pending: bool,
    pending_action: Option<PendingSoundStart>,
}
#[derive(Clone)]
struct TrackState {
    archivable: bool,
    tags: PlaybackTags,
    destroyed: bool,
    retired: bool,
    attributes: PlaybackAttributes,
    emote: bool,
    id: String,
    parameters: Option<Rc<mlua::Table>>,
    targets: Option<Rc<HashMap<String, Rc<str>>>>,
    name: String,
    world: WorldRef,
    animator: String,
    animation: String,
    reference: String,
    graph_source: Option<Rc<animation_parameters::GraphSource>>,
    position: f64,
    length: Option<f64>,
    playing: bool,
    active: bool,
    looped: bool,
    speed: f64,
    weight: f64,
    fade_from: f64,
    target_weight: f64,
    fade_elapsed: f64,
    fade_duration: f64,
    start_pending: bool,
    wrapped: bool,
    priority: i32,
    priority_override: bool,
    loop_override: bool,
}

// Only capture public scalar values; never clone a track or its assets for
// change detection. Compare the final result, not intermediate loop segments.
struct TrackProperties {
    playing: bool,
    looped: bool,
    priority: i32,
    length: f64,
    position: f64,
    speed: f64,
    weight: f64,
    target: f64,
}

impl TrackProperties {
    fn read(t: &TrackState) -> Self {
        Self {
            playing: t.playing, looped: t.looped, priority: t.priority,
            length: t.length.unwrap_or(0.), position: t.position,
            speed: t.speed, weight: t.weight, target: t.target_weight,
        }
    }

    fn emit(self, lua: &Lua, t: &TrackState) -> mlua::Result<()> {
        macro_rules! changed {
            ($old:expr, $new:expr, $name:literal) => {
                if $old != $new {
                    world::emit_named_change(lua, &t.world, &t.id, $name, concat!("property:", $name))?;
                }
            };
        }
        changed!(self.playing, t.playing, "IsPlaying");
        changed!(self.looped, t.looped, "Looped");
        changed!(self.priority, t.priority, "Priority");
        changed!(self.length, t.length.unwrap_or(0.), "Length");
        changed!(self.position, t.position, "TimePosition");
        changed!(self.speed, t.speed, "Speed");
        changed!(self.weight, t.weight, "WeightCurrent");
        changed!(self.target, t.target_weight, "WeightTarget");
        Ok(())
    }
}

impl TrackState {
    // Once an animation can no longer influence a pose, an unfinished fade
    // must not restore its weight on a later frame. Stop(fade) may already
    // have emitted Stopped, while Ended is still outstanding.
    fn finish(&mut self, lua: &Lua) -> mlua::Result<()> {
        let (playing, active) = (self.playing, self.active);
        self.playing = false;
        self.active = false;
        self.weight = 0.;
        self.target_weight = 0.;
        self.fade_from = 0.;
        self.fade_elapsed = 0.;
        self.fade_duration = 0.;
        if playing {
            playback_event(lua, &self.world, &self.id, "Stopped", vec![])?;
        }
        if active {
            playback_event(lua, &self.world, &self.id, "Ended", vec![])?;
        }
        Ok(())
    }

    fn timeline(&self) -> &str {
        self.graph_source.as_ref().map_or(&self.reference, |source| &source.id)
    }

    fn clip_ids(&self) -> impl Iterator<Item = &str> {
        let blend = self.graph_source.as_ref().and_then(|g| g.blend.as_ref());
        std::iter::once(self.timeline()).chain(
            blend.into_iter().flat_map(|b| b.stops.iter().skip(1).map(|(_, id, _)| id.as_str()))
        )
    }
}

fn prune_sounds(sounds: &mut Vec<SoundState>) {
    sounds.retain(|s| {
        if s.id.is_empty() {
            return false;
        }
        let Some(world) = s.world.upgrade() else {
            return false;
        };
        if let Ok(state) = world.try_borrow() {
            if !state.nodes.is_live(&s.id) {
                return false;
            }
        }
        // The instance holds settings and duration; the URI cache holds
        // decoder status. Only transport state needs a voice.
        if !s.playing
            && !s.mixer_pending
            && s.pending.is_none()
            && s.pending_action.is_none()
            && s.position == 0.
            && s.requested_position == 0.
            && s.loops == 0
        {
            return false;
        }
        true
    });
    shrink_vec(sounds);
}

fn prune_tracks(store: &mut Store) {
    store.tracks.retain(|track| {
        let Ok(t) = track.try_borrow() else {
            return true;
        };
        if t.id.is_empty() {
            return false;
        }
        // Engine-created emotes release their Animation during the step,
        // after the playback store borrow has been dropped. A track whose
        // Animator is gone lives on only while a script holds it.
        let orphan = t.world.try_borrow().is_ok_and(|w| !w.nodes.is_live(&t.animator));
        if !t.destroyed && (Rc::strong_count(track) > 1 || (!orphan && (t.emote || t.playing || t.active))) {
            return true;
        }
        // A released server slot no longer owns the track. Let its fade
        // finish and respect surviving script handles before retiring it.
        if t.destroyed || t.retired || t.world.try_borrow().is_ok_and(|w| !w.nodes.is_live(&t.animator)) {
            store.retired_signals.borrow_mut().push((Rc::downgrade(&t.world), t.id.clone()));
            return false;
        }
        true
    });
    shrink_vec(&mut store.tracks);
}

fn discover_playing_sounds(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let stamp = (world_key(ctx), ctx.borrow().nodes.sound_arrivals);
    if ensure_store(lua).sound_scan.replace(stamp) == Some(stamp) {
        return Ok(());
    }
    let mut ids = {
        let world = ctx.borrow();
        world.nodes.class_ids_unordered(&["Sound"]).into_iter().filter(|id| {
            world.nodes.is_live(id)
                && matches!(world::get_property_from_world(&world, id, "Playing"), Ok(Json::Bool(true)))
        }).collect::<Vec<_>>()
    };
    // Every playing Sound gets transport state, however many there are: a
    // real client never refuses a Sound for count.
    ids.sort_unstable();
    for id in ids {
        let index = sound_state(lua, ctx, &id)?;
        if !ensure_store(lua).sounds[index].attempted {
            sound_load(lua, ctx, &id, index)?;
        }
    }
    Ok(())
}

impl Store {
    /// The entry for Sound `id` in world `wk`, if it has one.
    fn find_sound(&self, wk: usize, id: &str) -> Option<usize> {
        let index = *self.sound_index.get(id)?;
        if self.sounds.get(index).is_some_and(|s| s.world_key == wk && s.id == id) {
            return Some(index);
        }
        // Another world's Sound holds the slot, or the entry was released
        // this step: scan.
        self.sounds.iter().position(|s| s.world_key == wk && s.id == id)
    }
    fn prune_sounds(&mut self) {
        let before = self.sounds.len();
        prune_sounds(&mut self.sounds);
        if self.sounds.len() != before {
            let mut index = HashMap::with_capacity(self.sounds.len());
            for (i, s) in self.sounds.iter().enumerate() {
                index.entry(s.id.clone()).or_insert(i);
            }
            self.sound_index = index;
        }
    }
}

fn sound_state(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<usize> {
    let wk = world_key(ctx);
    if let Some(index) = ensure_store(lua).find_sound(wk, id) {
        return Ok(index);
    }
    Ok(new_sound_state(lua, ctx, id))
}

/// Appends transport state for a Sound with no entry yet. There is no count
/// limit: entries exist only for live Sounds with transport state (see
/// `prune_sounds`), and decoded audio is cached per URI, not per Sound.
fn new_sound_state(lua: &Lua, ctx: &WorldRef, id: &str) -> usize {
    let wk = world_key(ctx);
    let mut store = ensure_store(lua);
    let asset = world::get_property(ctx, id, "SoundId")
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let position = world::get_property(ctx, id, "TimePosition")
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .map(|n| n.clamp(0., 86400.))
        .unwrap_or(0.);
    let speed = world::get_property(ctx, id, "PlaybackSpeed")
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .map(|n| n.clamp(0., 1000.))
        .unwrap_or(1.);
    let volume = world::get_property(ctx, id, "Volume")
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .map(|n| n.clamp(0., 10.))
        .unwrap_or(0.5);
    let looped = world::get_property(ctx, id, "Looped")
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let playing = world::get_property(ctx, id, "Playing")
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let duration = world::get_property(ctx, id, "TimeLength")
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n > 0. && *n <= 86400.);
    let loaded = duration.is_some()
        || world::get_property(ctx, id, "IsLoaded")
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    // Decoder failures live in the bounded URI cache, not in a voice per
    // instance. Explicit asset reassignment clears this via replace_asset.
    let failed = !loaded && store.preloaded.get(asset.as_str()).is_some_and(|entry| {
        entry.sound_decode_failed && entry.revision == content_status::fetch_revision(lua, ctx, entry.kind, &asset)
    });
    store.sounds.push(SoundState {
        meter: None,
        regions: (world::get_property(ctx, id, "PlaybackRegionsEnabled").ok() == Some(json!(true)))
            .then(|| SoundRegions::read(ctx, id)),
        world_key: wk,
        world: Rc::downgrade(ctx),
        id: id.into(),
        asset,
        attempted: failed,
        decode_failed: failed,
        position,
        requested_position: position,
        duration,
        playing,
        loaded,
        looped,
        speed,
        volume,
        loops: 0,
        mixer_pending: false,
        pending: None,
        pending_action: None,
    });
    let index = store.sounds.len() - 1;
    // Keep a slot that names another world's live entry for this id.
    let held = store.sound_index.get(id)
        .is_some_and(|&i| i != index && store.sounds.get(i).is_some_and(|s| s.id == id));
    if !held {
        store.sound_index.insert(id.to_owned(), index);
    }
    index
}
fn audio_duration(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 12 || bytes.len() > 100 * 1024 * 1024 {
        return None;
    }
    // The old macOS host used AudioToolbox rather than trusting container
    // headers: it checked the stream, converted a short PCM sample, and only
    // then exposed duration. Keep that behavior for local workspace assets.
    #[cfg(target_os = "macos")]
    {
        // AudioToolbox is unavailable in some sandboxed processes; fall back
        // to header/frame parsing when it cannot open the stream.
        if let Some(duration) = audio_duration_audio_toolbox(bytes) {
            return Some(duration);
        }
    }
    {
        if &bytes[..4] == b"RIFF" && bytes.get(8..12) == Some(b"WAVE") {
            let mut at = 12usize;
            let (mut rate, mut block, mut data, mut encoding) = (0u32, 0u32, 0u64, 0u16);
            while at.checked_add(8)? <= bytes.len() {
                let size = u32::from_le_bytes(bytes.get(at + 4..at + 8)?.try_into().ok()?) as usize;
                let end = at.checked_add(8)?.checked_add(size)?;
                if end > bytes.len() {
                    return None;
                }
                match &bytes[at..at + 4] {
                    b"fmt " if size >= 16 => {
                        encoding = u16::from_le_bytes(bytes.get(at + 8..at + 10)?.try_into().ok()?);
                        rate = u32::from_le_bytes(bytes.get(at + 12..at + 16)?.try_into().ok()?);
                        block =
                            u16::from_le_bytes(bytes.get(at + 20..at + 22)?.try_into().ok()?) as u32
                    }
                    b"data" => data = size as u64,
                    _ => {}
                }
                at = end + (size & 1);
                if rate > 0 && block > 0 && data > 0 && (encoding == 1 || encoding == 3) {
                    let d = data as f64 / (rate as f64 * block as f64);
                    return (d.is_finite() && d > 0. && d <= 86400.).then_some(d);
                }
            }
        }
        // Frame-count MP3 duration estimate (MPEG 1/2/2.5 Layer III), which is
        // enough for headless timeline advancement and does not decode samples.
        let mut at = if bytes.starts_with(b"ID3") && bytes.len() >= 10 {
            10 + (((bytes[6] & 0x7f) as usize) << 21)
                + (((bytes[7] & 0x7f) as usize) << 14)
                + (((bytes[8] & 0x7f) as usize) << 7)
                + (bytes[9] & 0x7f) as usize
        } else {
            0
        };
        let mut frames = 0usize;
        let mut rate = 0usize;
        while at + 4 <= bytes.len() {
            let h = u32::from_be_bytes(bytes[at..at + 4].try_into().ok()?);
            if h >> 21 != 0x7ff {
                at += 1;
                continue;
            }
            let ver = (h >> 19) & 3;
            let layer = (h >> 17) & 3;
            let bi = ((h >> 12) & 15) as usize;
            let si = ((h >> 10) & 3) as usize;
            if ver == 1 || layer != 1 || bi == 0 || bi == 15 || si == 3 {
                at += 1;
                continue;
            }
            let rates = [44100usize, 48000, 32000];
            let base = rates[si];
            let current = match ver {
                3 => base,
                2 => base / 2,
                _ => base / 4,
            };
            let table = if ver == 3 {
                [
                    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
                ]
            } else {
                [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160]
            };
            let length = (if ver == 3 { 144 } else { 72 }) * table[bi] * 1000 / current
                + ((h >> 9) & 1) as usize;
            if length < 4 || at + length > bytes.len() {
                break;
            }
            rate = current;
            frames += 1;
            at += length;
        }
        if frames > 0 && rate > 0 {
            let d = frames as f64 * (if rate >= 32000 { 1152. } else { 576. }) / rate as f64;
            (d.is_finite() && d > 0. && d <= 86400.).then_some(d)
        } else {
            None
        }
    }
}

#[cfg(target_os = "macos")]
fn audio_duration_audio_toolbox(bytes: &[u8]) -> Option<f64> {
    use std::{ffi::c_void, mem::size_of, ptr};

    type Status = i32;
    type AudioFile = *mut c_void;
    type ExtFile = *mut c_void;
    type ReadProc = unsafe extern "C" fn(*mut c_void, i64, u32, *mut c_void, *mut u32) -> Status;
    type GetSizeProc = unsafe extern "C" fn(*mut c_void) -> i64;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct StreamDescription {
        sample_rate: f64,
        format_id: u32,
        format_flags: u32,
        bytes_per_packet: u32,
        frames_per_packet: u32,
        bytes_per_frame: u32,
        channels_per_frame: u32,
        bits_per_channel: u32,
        reserved: u32,
    }
    #[repr(C)]
    struct AudioBuffer {
        channels: u32,
        byte_size: u32,
        data: *mut c_void,
    }
    #[repr(C)]
    struct AudioBufferList {
        count: u32,
        buffers: [AudioBuffer; 1],
    }
    #[repr(C)]
    struct View {
        data: *const u8,
        len: usize,
    }

    unsafe extern "C" fn read_bytes(
        context: *mut c_void,
        offset: i64,
        requested: u32,
        output: *mut c_void,
        actual: *mut u32,
    ) -> Status {
        if context.is_null() || actual.is_null() || offset < 0 {
            return -50; // paramErr
        }
        let view = &*(context.cast::<View>());
        let start = offset as usize;
        if start > view.len {
            *actual = 0;
            return -38; // kAudioFilePositionError
        }
        let count = (view.len - start).min(requested as usize);
        if count > 0 {
            if output.is_null() {
                return -50;
            }
            ptr::copy_nonoverlapping(view.data.add(start), output.cast::<u8>(), count);
        }
        *actual = count as u32;
        0
    }
    unsafe extern "C" fn byte_count(context: *mut c_void) -> i64 {
        if context.is_null() {
            0
        } else {
            (*(context.cast::<View>())).len as i64
        }
    }

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        fn AudioFileOpenWithCallbacks(
            client: *mut c_void,
            read: ReadProc,
            write: Option<
                unsafe extern "C" fn(*mut c_void, i64, u32, *const c_void, *mut u32) -> Status,
            >,
            get_size: GetSizeProc,
            set_size: Option<unsafe extern "C" fn(*mut c_void, i64) -> Status>,
            type_hint: u32,
            out_file: *mut AudioFile,
        ) -> Status;
        fn AudioFileClose(file: AudioFile) -> Status;
        fn AudioFileGetProperty(
            file: AudioFile,
            property: u32,
            size: *mut u32,
            data: *mut c_void,
        ) -> Status;
        fn ExtAudioFileWrapAudioFileID(
            file: AudioFile,
            for_writing: u8,
            out: *mut ExtFile,
        ) -> Status;
        fn ExtAudioFileDispose(file: ExtFile) -> Status;
        fn ExtAudioFileGetProperty(
            file: ExtFile,
            property: u32,
            size: *mut u32,
            data: *mut c_void,
        ) -> Status;
        fn ExtAudioFileSetProperty(
            file: ExtFile,
            property: u32,
            size: u32,
            data: *mut c_void,
        ) -> Status;
        fn ExtAudioFileRead(
            file: ExtFile,
            frames: *mut u32,
            buffers: *mut AudioBufferList,
        ) -> Status;
    }

    const fn fourcc(s: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*s)
    }
    let mut view = View {
        data: bytes.as_ptr(),
        len: bytes.len(),
    };
    let context = (&mut view as *mut View).cast::<c_void>();
    let mut file: AudioFile = ptr::null_mut();
    let opened = unsafe {
        AudioFileOpenWithCallbacks(context, read_bytes, None, byte_count, None, 0, &mut file)
    };
    if opened != 0 || file.is_null() {
        return None;
    }
    let mut extended: ExtFile = ptr::null_mut();
    let result = unsafe {
        let mut format = StreamDescription::default();
        let mut size = size_of::<StreamDescription>() as u32;
        if AudioFileGetProperty(
            file,
            fourcc(b"dfmt"),
            &mut size,
            (&mut format as *mut StreamDescription).cast(),
        ) != 0
            || !format.sample_rate.is_finite()
            || format.sample_rate <= 0.0
            || format.channels_per_frame == 0
            || format.channels_per_frame > 32
            || ExtAudioFileWrapAudioFileID(file, 0, &mut extended) != 0
            || extended.is_null()
        {
            None
        } else {
            let mut frames: i64 = 0;
            size = size_of::<i64>() as u32;
            if ExtAudioFileGetProperty(
                extended,
                fourcc(b"#frm"),
                &mut size,
                (&mut frames as *mut i64).cast(),
            ) != 0
                || frames <= 0
            {
                None
            } else {
                let mut pcm = StreamDescription::default();
                pcm.sample_rate = format.sample_rate;
                pcm.format_id = fourcc(b"lpcm");
                pcm.format_flags = 1 | 8; // float | packed; native endian is zero on Apple Silicon/Intel macOS
                pcm.channels_per_frame = format.channels_per_frame;
                pcm.bits_per_channel = 32;
                pcm.frames_per_packet = 1;
                pcm.bytes_per_frame = 4 * pcm.channels_per_frame;
                pcm.bytes_per_packet = pcm.bytes_per_frame;
                if ExtAudioFileSetProperty(
                    extended,
                    fourcc(b"cfmt"),
                    size_of::<StreamDescription>() as u32,
                    (&mut pcm as *mut StreamDescription).cast(),
                ) != 0
                {
                    None
                } else {
                    // The legacy host decodes only a short sample to verify the asset;
                    // it does not emit audible output.
                    let mut sample = vec![0.0f32; 128 * pcm.channels_per_frame as usize];
                    let mut list = AudioBufferList {
                        count: 1,
                        buffers: [AudioBuffer {
                            channels: pcm.channels_per_frame,
                            byte_size: (sample.len() * size_of::<f32>()) as u32,
                            data: sample.as_mut_ptr().cast(),
                        }],
                    };
                    let mut requested = 128u32;
                    if ExtAudioFileRead(extended, &mut requested, &mut list) != 0 || requested == 0
                    {
                        None
                    } else {
                        let duration = frames as f64 / format.sample_rate;
                        (duration.is_finite() && duration > 0.0 && duration <= 86400.0)
                            .then_some(duration)
                    }
                }
            }
        }
    };
    unsafe {
        if !extended.is_null() {
            ExtAudioFileDispose(extended);
        }
        AudioFileClose(file);
    }
    result
}
#[derive(Debug)]
enum DecodeError { Busy, Unavailable }

#[cfg(test)]
struct BusyDecoder;

struct WorkspaceDecode {
    revision: u64,
    last_poll: Option<u64>,
    state: Result<Receiver<Option<f64>>, DecodeError>,
    result: Option<Option<f64>>,
}

impl WorkspaceDecode {
    fn new(revision: u64, state: Result<Receiver<Option<f64>>, DecodeError>) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self { revision, last_poll: None, state, result: None }))
    }

    fn poll(&mut self, lua: &Lua, uri: &str, tick: u64) -> Result<Option<f64>, mpsc::TryRecvError> {
        if let Some(result) = self.result { return Ok(result); }
        if self.last_poll == Some(tick) { return Err(mpsc::TryRecvError::Empty); }
        self.last_poll = Some(tick);
        if matches!(self.state, Err(DecodeError::Busy)) {
            self.revision = super::source_helpers::workspace_revision(lua, uri);
            self.state = workspace_decode(lua, uri).unwrap_or(Err(DecodeError::Unavailable));
        }
        let result = match &self.state {
            Err(DecodeError::Busy) => return Err(mpsc::TryRecvError::Empty),
            Err(DecodeError::Unavailable) => None,
            Ok(rx) => match rx.try_recv() {
                Ok(value) => value,
                Err(mpsc::TryRecvError::Disconnected) => None,
                Err(e) => return Err(e),
            }
        };
        self.result = Some(result);
        Ok(result)
    }
}

fn workspace_decode(lua: &Lua, uri: &str) -> Option<Result<Receiver<Option<f64>>, DecodeError>> {
    #[cfg(test)]
    if lua.app_data_ref::<BusyDecoder>().is_some() { return Some(Err(DecodeError::Busy)); }
    super::source_helpers::with_workspace_asset(lua, uri, queue_audio_decode)
}

fn queue_audio_decode(bytes: &[u8]) -> Result<Receiver<Option<f64>>, DecodeError> {
    const MAX_COUNT: usize = 16;
    const MAX_BYTES: usize = 128 * 1024 * 1024;
    static QUEUE: OnceLock<Mutex<(usize, usize)>> = OnceLock::new();
    let len = bytes.len();
    if len < 12 || len > 100 * 1024 * 1024 {
        return Err(DecodeError::Unavailable);
    }
    let counter = QUEUE.get_or_init(|| Mutex::new((0, 0)));
    {
        let mut state = counter.lock().map_err(|_| DecodeError::Unavailable)?;
        if state.0 >= MAX_COUNT || len > MAX_BYTES.saturating_sub(state.1) {
            return Err(DecodeError::Busy);
        }
        state.0 += 1;
        state.1 += len;
    }
    let (send, receive) = mpsc::channel();
    let counter_ref = counter;
    // Copy only after admission: queued voices retain just their URI.
    let bytes = bytes.to_vec();
    let task = thread::Builder::new()
        .name("rove-audio-metadata".into())
        .spawn(move || {
            let duration = audio_duration(&bytes);
            if let Ok(mut state) = counter_ref.lock() {
                state.0 = state.0.saturating_sub(1);
                state.1 = state.1.saturating_sub(len);
            }
            let _ = send.send(duration);
        });
    if task.is_err() {
        if let Ok(mut state) = counter.lock() {
            state.0 = state.0.saturating_sub(1);
            state.1 = state.1.saturating_sub(len);
        }
        return Err(DecodeError::Unavailable);
    }
    Ok(receive)
}
fn sync_sound_feedback(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    playing: Option<bool>,
    position: Option<f64>,
) -> mlua::Result<()> {
    // A destroyed Sound still reads back what Play or Stop made of it.
    if !ctx.borrow().nodes.contains_key(id) {
        return Ok(());
    }
    let has_hub = lua.app_data_ref::<super::signals::SignalHubRef>().is_some();
    if let Some(playing) = playing {
        let _ = world::set_engine_property(ctx, id, "Playing", json!(playing), None);
        let _ = world::set_engine_property(ctx, id, "IsPlaying", json!(playing), None);
        let _ = world::set_engine_property(ctx, id, "IsPaused", json!(!playing), None);
        if has_hub {
            for key in ["Playing", "IsPlaying", "IsPaused"] {
                world::emit_property_changed(lua, ctx, id, key)?;
            }
        }
    }
    if let Some(position) = position {
        let _ = world::set_engine_property(ctx, id, "TimePosition", json!(position), None);
        if has_hub {
            world::emit_property_changed(lua, ctx, id, "TimePosition")?;
        }
    }
    Ok(())
}

fn sound_load(lua: &Lua, ctx: &WorldRef, id: &str, index: usize) -> mlua::Result<bool> {
    let uri = world::get_property(ctx, id, "SoundId")
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    {
        let mut store = ensure_store(lua);
        let s = &mut store.sounds[index];
        if s.asset != uri {
            let pending = s.mixer_pending || s.meter.is_some();
            s.replace_asset(uri.clone());
            if pending {
                if let Some(m) = &mut store.mixer { m.prune = true; }
            }
        }
        let s = &mut store.sounds[index];
        if s.attempted && sound_loading::peek(lua, ctx, id, &uri).is_none() {
            return Ok(s.loaded);
        }
    }
    // A Sound in the DataModel loads on its own (sound_loading); a script
    // waiting on it only moves its fetch ahead.
    if sound_loading::peek(lua, ctx, id, &uri).is_some() {
        if sound_loading::peek(lua, ctx, id, &uri).flatten().is_none() {
            sound_loading::demand(lua, ctx, id, false)?;
        }
        let length = sound_loading::peek(lua, ctx, id, &uri).flatten();
        let mut store = ensure_store(lua);
        let s = &mut store.sounds[index];
        s.attempted = true;
        s.decode_failed = false;
        s.loaded = length.is_some();
        s.duration = length;
        return Ok(length.is_some());
    }
    {
        let mut store = ensure_store(lua);
        let s = &mut store.sounds[index];
        if s.attempted {
            return Ok(s.loaded);
        }
        s.attempted = true;
        if s.loaded && s.duration.is_some() {
            return Ok(true);
        }
    }
    if !uri.starts_with("rbxasset://workspace/") {
        if super::engine_methods::asset_uri_id(&uri).is_some()
            && lua.app_data_ref::<std::sync::Arc<dyn crate::animation_assets::AnimationBackend>>().is_some()
        {
            let previous = content_status::get(lua, ctx, &uri);
            let mut store = ensure_store(lua);
            store.mixer.get_or_insert_with(Default::default).request_sound(lua, &uri);
            store.sounds[index].mixer_pending = true;
            drop(store);
            if previous == content_status::Status::None {
                content_status::publish(lua, ctx, &uri, content_status::Status::Loading)?;
            }
        }
        return Ok(false);
    }
    let revision = super::source_helpers::workspace_revision(lua, &uri);
    let existing = ensure_store(lua).sounds.iter()
        .filter(|s| s.world_key == world_key(ctx) && s.asset == uri)
        .filter_map(|s| s.pending.as_ref())
        .find(|job| job.borrow().revision == revision)
        .cloned();
    if let Some(job) = existing {
        ensure_store(lua).sounds[index].pending = Some(job);
        return Ok(false);
    }
    let Some(result) = workspace_decode(lua, &uri) else {
        return Ok(false);
    };
    let previous = content_status::get(lua, ctx, &uri);
    ensure_store(lua).sounds[index].pending = Some(WorkspaceDecode::new(revision, result));
    if matches!(previous, content_status::Status::None | content_status::Status::Failure) {
        content_status::publish(lua, ctx, &uri, content_status::Status::Loading)?;
    }
    Ok(false)
}
fn sound_play(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    sound_action(lua, ctx, id, args, "Play")
}
fn sound_pause(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    sound_action(lua, ctx, id, args, "Pause")
}
fn sound_resume(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    sound_action(lua, ctx, id, args, "Resume")
}
fn sound_stop(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    sound_action(lua, ctx, id, args, "Stop")
}
fn sound_action(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    action: &str,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "Sound") {
        return Err(err("live Sound required"));
    }
    // Extra arguments are ignored, as for any Roblox method.
    let _ = args;
    // A destroyed Sound plays, pauses, resumes and stops like one that was
    // never parented: Play and Resume read Playing and IsPlaying true at once
    // (real 0.751 client, 24 Dec 2026). Outside the DataModel nothing is heard.
    let index = sound_state(lua, ctx, id)?;
    if action == "Play" || action == "Resume" {
        let _ = sound_load(lua, ctx, id, index)?;
        if ensure_store(lua).sounds[index].decode_failed {
            return Ok(MultiValue::new());
        }
    }
    let (fire_signal, asset, playing_update, pos_update) = {
        let mut store = ensure_store(lua);
        let Store { sounds, mixer, .. } = &mut *store;
        let sound = &mut sounds[index];
        let prev_playing = sound.playing;
        let prev_pos = sound.position;
        let signal = match action {
            "Play" => {
                sound.position = sound.requested_position;
                sound.requested_position = 0.;
                sound.loops = 0;
                if !sound.loaded && (sound.pending.is_some() || sound.mixer_pending) {
                    sound.playing = false;
                    sound.pending_action = Some(PendingSoundStart::Play);
                    None
                } else {
                    sound.pending_action = None;
                    sound.playing = true;
                    Some("Played")
                }
            }
            "Resume" => {
                if !sound.loaded && (sound.pending.is_some() || sound.mixer_pending) {
                    sound.playing = false;
                    sound.pending_action = Some(PendingSoundStart::Resume);
                    None
                } else {
                    sound.pending_action = None;
                    sound.playing = true;
                    Some("Resumed")
                }
            }
            "Pause" => {
                sound.playing = false;
                sound.pending_action = None;
                Some("Paused")
            }
            _ => {
                sound.playing = false;
                if sound.meter.take().is_some() {
                    if let Some(m) = mixer { m.prune = true; }
                }
                sound.position = 0.;
                sound.requested_position = 0.;
                sound.loops = 0;
                sound.pending_action = None;
                Some("Stopped")
            }
        };
        if matches!(action, "Play" | "Resume") && sound.regions.is_some() {
            let ([start, end], _) = sound.bounds();
            if sound.position < start || sound.position >= end {
                sound.position = start;
            }
        }
        let playing_update = (sound.playing != prev_playing).then_some(sound.playing);
        let pos_update = ((sound.position - prev_pos).abs() > f64::EPSILON).then_some(sound.position);
        (signal, sound.asset.clone(), playing_update, pos_update)
    };
    sync_sound_feedback(lua, ctx, id, playing_update, pos_update)?;
    // Roblox's client plays a Sound outside the DataModel without Played.
    let unheard = action == "Play"
        && sound_loading::enabled(lua, ctx)
        && !world::in_data_model(&ctx.borrow(), id);
    if let Some(signal) = fire_signal.filter(|_| !unheard) {
        playback_event(
            lua,
            ctx,
            id,
            signal,
            vec![Value::String(lua.create_string(&asset)?)],
        )?;
    }
    Ok(MultiValue::new())
}
fn sound_getter(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Option<Value>> {
    if !world::is_a(ctx, id, "Sound") {
        return Ok(None);
    }
    if matches!(
        key,
        "Loaded" | "Played" | "Paused" | "Resumed" | "Stopped" | "Ended" | "DidLoop"
    ) {
        return Ok(Some(super::signals::signal(lua, ctx, id, key)?));
    }
    if matches!(key, "IsLoaded" | "TimeLength") {
        if let Some(length) = sound_loading::loaded(lua, ctx, id)? {
            return Ok(Some(match key {
                "IsLoaded" => Value::Boolean(length.is_some()),
                _ => Value::Number(length.unwrap_or(0.)),
            }));
        }
    }
    let wk = world_key(ctx);
    let existing = lua
        .app_data_ref::<Store>()
        .and_then(|store| store.find_sound(wk, id));
    if existing.is_none() {
        let is_workspace_asset = world::get_property(ctx, id, "SoundId")
            .ok()
            .and_then(|v| v.as_str().map(|s| s.starts_with("rbxasset://workspace/")))
            .unwrap_or(false);
        let load_metadata = matches!(key, "IsLoaded" | "TimeLength")
            && lua.app_data_ref::<std::sync::Arc<dyn crate::animation_assets::AnimationBackend>>().is_some()
            && world::get_property(ctx, id, "SoundId").ok()
                .is_some_and(|v| v.as_str().and_then(super::engine_methods::asset_uri_id).is_some());
        if !is_workspace_asset && !load_metadata {
            let playing = world::get_property(ctx, id, "Playing")
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let duration = world::get_property(ctx, id, "TimeLength")
                .ok()
                .and_then(|v| v.as_f64())
                .filter(|n| n.is_finite() && *n > 0. && *n <= 86400.);
            return match key {
                "SoundId" => {
                    let asset = world::get_property(ctx, id, "SoundId")
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    Ok(Some(Value::String(lua.create_string(&asset)?)))
                }
                "IsLoaded" => {
                    let loaded = duration.is_some()
                        || world::get_property(ctx, id, "IsLoaded")
                            .ok()
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                    Ok(Some(Value::Boolean(loaded)))
                }
                "IsPlaying" | "Playing" | "isPlaying" => Ok(Some(Value::Boolean(playing))),
                "IsPaused" => Ok(Some(Value::Boolean(!playing))),
                "TimeLength" => Ok(Some(Value::Number(duration.unwrap_or(0.)))),
                "PlaybackLoudness" => Ok(Some(Value::Number(0.))),
                "TimePosition" => {
                    let pos = world::get_property(ctx, id, "TimePosition")
                        .ok()
                        .and_then(|v| v.as_f64())
                        .filter(|n| n.is_finite())
                        .map(|n| n.clamp(0., 86400.))
                        .unwrap_or(0.);
                    Ok(Some(Value::Number(pos)))
                }
                "PlaybackSpeed" => {
                    let speed = world::get_property(ctx, id, "PlaybackSpeed")
                        .ok()
                        .and_then(|v| v.as_f64())
                        .filter(|n| n.is_finite())
                        .map(|n| n.clamp(0., 1000.))
                        .unwrap_or(1.);
                    Ok(Some(Value::Number(speed)))
                }
                "Volume" => {
                    let volume = world::get_property(ctx, id, "Volume")
                        .ok()
                        .and_then(|v| v.as_f64())
                        .filter(|n| n.is_finite())
                        .map(|n| n.clamp(0., 10.))
                        .unwrap_or(0.5);
                    Ok(Some(Value::Number(volume)))
                }
                "Looped" => {
                    let looped = world::get_property(ctx, id, "Looped")
                        .ok()
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    Ok(Some(Value::Boolean(looped)))
                }
                _ => Ok(None),
            };
        }
    }
    let index = match existing {
        Some(idx) => idx,
        None => sound_state(lua, ctx, id)?,
    };
    let _ = sound_load(lua, ctx, id, index)?;
    let mut store = ensure_store(lua);
    if key == "PlaybackLoudness" {
        let Store { sounds, mixer, clock, .. } = &mut *store;
        let s = &mut sounds[index];
        let level = if s.playing && s.speed > 0. && !s.asset.is_empty() && ctx.borrow().nodes.is_live(id) {
            let (play, repeat) = s.bounds();
            s.meter.get_or_insert_with(Default::default)
                .read(lua, mixer.get_or_insert_with(Default::default), *clock,
                    &s.asset, s.position, play, repeat, s.loops)
        } else { 0. };
        return Ok(Some(Value::Number(level)));
    }
    let s = &store.sounds[index];
    match key {
        "SoundId" => Ok(Some(Value::String(lua.create_string(&s.asset)?))),
        "IsLoaded" => Ok(Some(Value::Boolean(s.loaded))),
        "IsPlaying" | "Playing" | "isPlaying" => Ok(Some(Value::Boolean(s.playing))),
        "IsPaused" => Ok(Some(Value::Boolean(!s.playing))),
        "TimeLength" => Ok(Some(Value::Number(s.duration.unwrap_or(0.)))),
        "TimePosition" => Ok(Some(Value::Number(s.position))),
        "PlaybackSpeed" => Ok(Some(Value::Number(s.speed))),
        "Volume" => Ok(Some(Value::Number(s.volume))),
        "Looped" => Ok(Some(Value::Boolean(s.looped))),
        _ => Ok(None),
    }
}
macro_rules! sound_getter_adapter {
    ($fn_name:ident,$property:literal) => {
        fn $fn_name(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
            sound_getter(lua, ctx, id, $property)
        }
    };
}
sound_getter_adapter!(get_sound_id, "SoundId");
sound_getter_adapter!(get_sound_is_loaded, "IsLoaded");
sound_getter_adapter!(get_sound_is_playing, "IsPlaying");
sound_getter_adapter!(get_sound_playing, "Playing");
sound_getter_adapter!(get_sound_time_length, "TimeLength");
sound_getter_adapter!(get_sound_time_position, "TimePosition");
sound_getter_adapter!(get_sound_speed, "PlaybackSpeed");
sound_getter_adapter!(get_sound_volume, "Volume");
sound_getter_adapter!(get_sound_loudness, "PlaybackLoudness");
sound_getter_adapter!(get_sound_looped, "Looped");
sound_getter_adapter!(get_sound_is_paused, "IsPaused");
sound_getter_adapter!(get_sound_is_playing_legacy, "isPlaying");
sound_getter_adapter!(get_sound_loaded_signal, "Loaded");
sound_getter_adapter!(get_sound_played_signal, "Played");
sound_getter_adapter!(get_sound_paused_signal, "Paused");
sound_getter_adapter!(get_sound_resumed_signal, "Resumed");
sound_getter_adapter!(get_sound_stopped_signal, "Stopped");
sound_getter_adapter!(get_sound_ended_signal, "Ended");
sound_getter_adapter!(get_sound_loop_signal, "DidLoop");

const SOUND_LOAD_SIGNALS: [&str; 3] = ["Loaded", "property:IsLoaded", "property:TimeLength"];

pub(super) fn watch_sound_load(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<()> {
    if SOUND_LOAD_SIGNALS.contains(&key) && world::is_a(ctx, id, "Sound") {
        load_observed_sound(lua, ctx, id)?;
    }
    Ok(())
}

fn load_observed_sound(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    if ctx.borrow().nodes.is_live(id)
        && world::get_property(ctx, id, "SoundId").ok()
            .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    {
        let index = sound_state(lua, ctx, id)?;
        sound_load(lua, ctx, id, index)?;
    }
    Ok(())
}

fn set_sound_asset(
    lua: &Lua, ctx: &WorldRef, id: &str, key: &str, value: Value,
) -> mlua::Result<bool> {
    use super::reflection::{as_address, as_content};
    let raw = if key == "SoundId" {
        checked_sound_value(key, &value)?
    } else {
        let raw = values::to_json(lua, &value)?;
        if raw.get("$content").is_none() {
            return Err(err("Expected Content"));
        }
        raw
    };
    let address = as_address(raw.clone());
    let uri = address.as_str().ok_or_else(|| err("invalid SoundId"))?;
    if uri.len() > 16384 || uri.contains('\0') {
        return Err(err("invalid SoundId"));
    }
    let old = world::get_property(ctx, id, "AudioContent")
        .map(as_content)
        .unwrap_or_else(|_| as_content(world::get_property(ctx, id, "SoundId").unwrap_or_default()));
    let changed = old != as_content(raw.clone());
    let live = ctx.borrow().nodes.is_live(id);
    let index = if live {
        Some(sound_state(lua, ctx, id)?)
    } else {
        let wk = world_key(ctx);
        ensure_store(lua).find_sound(wk, id)
    };
    let mut playing = false;
    let mut moved = false;
    let mut loaded = false;
    let mut timed = false;
    // Assets sound_loading tracks unload from the SoundId write itself.
    let tracked = |asset: &str| sound_loading::enabled(lua, ctx) && !asset.starts_with("rbxasset://workspace/");
    if let Some(index) = index {
        let mut store = ensure_store(lua);
        let s = &mut store.sounds[index];
        if !changed && s.asset == uri && !s.decode_failed {
            return Ok(true);
        }
        playing = s.playing;
        moved = s.position != 0.;
        loaded = s.loaded && !tracked(&s.asset);
        timed = s.duration.is_some() && !tracked(&s.asset);
        let pending = s.mixer_pending || s.meter.is_some();
        s.replace_asset(uri.to_owned());
        if pending {
            if let Some(m) = &mut store.mixer { m.prune = true; }
        }
    }
    if live && loaded {
        world::set_engine_property(ctx, id, "IsLoaded", json!(false), None)?;
    }
    if live && timed {
        world::set_engine_property(ctx, id, "TimeLength", json!(0.), None)?;
    }
    world::set_property(lua, ctx, id, key, raw)?;
    if live {
        sync_sound_feedback(lua, ctx, id, playing.then_some(false), moved.then_some(0.))?;
        if loaded {
            world::emit_property_changed(lua, ctx, id, "IsLoaded")?;
        }
        if timed {
            world::emit_property_changed(lua, ctx, id, "TimeLength")?;
        }
        if key == "AudioContent" && as_address(old) != address {
            world::emit_property_changed_direct(lua, ctx, id, "SoundId")?;
        } else if key == "SoundId" && changed {
            world::emit_property_changed_direct(lua, ctx, id, "AudioContent")?;
        }
        // A waiter can be registered before the script supplies the asset.
        for signal in SOUND_LOAD_SIGNALS {
            if super::signals::has_receivers(lua, ctx, id, signal)? {
                load_observed_sound(lua, ctx, id)?;
                break;
            }
        }
    }
    Ok(true)
}

fn sound_setter(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Value,
) -> mlua::Result<bool> {
    if world::is_a(ctx, id, "Sound")
        && matches!(
            key,
            "IsLoaded" | "TimeLength" | "IsPlaying" | "isPlaying" | "IsPaused" | "PlaybackLoudness"
        )
    {
        return Err(err(format!("Unable to assign property {key}. Property is read only")));
    }
    if !world::is_a(ctx, id, "Sound")
        || !matches!(
            key,
            "SoundId" | "AudioContent" | "TimePosition" | "PlaybackSpeed" | "Volume" | "Playing" | "Looped"
        )
    {
        return Ok(false);
    }
    if matches!(key, "SoundId" | "AudioContent") {
        return set_sound_asset(lua, ctx, id, key, value);
    }
    if !ctx.borrow().nodes.is_live(id) {
        // Roblox lets scripts keep writing to a destroyed Sound (only Parent
        // is locked); it just never plays again. RbxCharacterSounds relies on
        // this when a character is removed. Check the value like a live
        // sound would, store it, and leave playback alone.
        let checked = checked_sound_value(key, &value)?;
        let wk = world_key(ctx);
        {
            let mut store = ensure_store(lua);
            if let Some(s) = store.find_sound(wk, id).map(|i| &mut store.sounds[i]) {
                // Keep what the getters read in step with the write, but
                // never (re)start playback.
                match key {
                    "Volume" => s.volume = checked.as_f64().unwrap_or(s.volume),
                    "PlaybackSpeed" => s.speed = checked.as_f64().unwrap_or(s.speed),
                    "Looped" => s.looped = checked.as_bool().unwrap_or(s.looped),
                    "TimePosition" => {
                        s.position = checked.as_f64().unwrap_or(s.position);
                        s.requested_position = s.position;
                    }
                    _ => {}
                }
            }
        }
        world::set_property(lua, ctx, id, key, checked)?;
        return Ok(true);
    }
    let index = sound_state(lua, ctx, id)?;
    let was_playing;
    {
        let mut store = ensure_store(lua);
        let s = &mut store.sounds[index];
        // A pending start is already requested, but is not audible yet.
        // Repeated true writes must preserve Play vs Resume; false cancels either.
        was_playing = s.playing || (key == "Playing" && s.pending_action.is_some());
        match key {
            "TimePosition" => {
                let n = clamp_time_position(sound_number(&value)?);
                s.position = n;
                s.requested_position = n;
            }
            "PlaybackSpeed" => {
                s.speed = clamp_playback_speed(sound_number(&value)?);
            }
            "Volume" => {
                s.volume = clamp_volume(sound_number(&value)?);
            }
            "Playing" => {
                let Value::Boolean(v) = &value else {
                    return Err(err("Playing must be boolean"));
                };
                let _ = *v;
            }
            "Looped" => {
                let Value::Boolean(v) = &value else {
                    return Err(err("Looped must be boolean"));
                };
                s.looped = *v;
            }
            _ => unreachable!(),
        }
    }
    if key == "Playing" {
        let play = matches!(&value, Value::Boolean(true));
        if play != was_playing {
            let _ = sound_action(
                lua,
                ctx,
                id,
                MultiValue::new(),
                if play { "Resume" } else { "Pause" },
            )?;
        }
        // Only sync_sound_feedback publishes actual playback transitions.
        // Storing the request here would notify listeners before decoding.
        return Ok(true);
    }
    // Store the clamped number the getters read, not the raw write.
    let j = checked_sound_value(key, &value)?;
    world::set_property(lua, ctx, id, key, j)?;
    Ok(true)
}
/// A Sound takes any number for TimePosition: the engine clamps it rather
/// than failing the write (NaN reads back 0).
fn clamp_time_position(n: f64) -> f64 {
    if n.is_nan() { 0. } else { n.clamp(0., 86400.) }
}
/// PlaybackSpeed stores as a float and is clamped into the playable range,
/// never rejected (NaN reads back 0).
fn clamp_playback_speed(n: f64) -> f64 {
    let n = n as f32 as f64;
    if n.is_nan() { 0. } else { n.clamp(0., 1000.) }
}
/// The same type and range rules a live Sound applies to a write.
fn checked_sound_value(key: &str, value: &Value) -> mlua::Result<Json> {
    Ok(match key {
        "SoundId" => {
            let Value::String(v) = value else {
                return Err(err("SoundId must be a string"));
            };
            if v.as_bytes().contains(&0) {
                return Err(err("SoundId must not contain NUL"));
            }
            if v.as_bytes().len() > 16384 {
                return Err(err("SoundId is too long"));
            }
            json!(v.to_str()?.to_string())
        }
        "TimePosition" => json!(clamp_time_position(sound_number(value)?)),
        "PlaybackSpeed" => json!(clamp_playback_speed(sound_number(value)?)),
        "Volume" => json!(clamp_volume(sound_number(value)?)),
        "Playing" | "Looped" => {
            let Value::Boolean(v) = value else {
                return Err(err(if key == "Playing" { "Playing must be boolean" } else { "Looped must be boolean" }));
            };
            json!(*v)
        }
        _ => return Err(err("not a writable Sound property")),
    })
}
macro_rules! sound_setter_adapter {
    ($fn_name:ident,$property:literal) => {
        fn $fn_name(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
            sound_setter(lua, ctx, id, $property, value)
        }
    };
}
sound_setter_adapter!(set_sound_id, "SoundId");
sound_setter_adapter!(set_sound_content, "AudioContent");
sound_setter_adapter!(set_sound_time_position, "TimePosition");
sound_setter_adapter!(set_sound_speed, "PlaybackSpeed");
sound_setter_adapter!(set_sound_volume, "Volume");
sound_setter_adapter!(set_sound_playing, "Playing");
sound_setter_adapter!(set_sound_looped, "Looped");
fn set_sound_region(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Value,
) -> mlua::Result<bool> {
    if !world::is_a(ctx, id, "Sound") {
        return Ok(false);
    }
    let raw = values::to_json(lua, &value)?;
    let wk = world_key(ctx);
    {
        let mut store = ensure_store(lua);
        let sound = store.find_sound(wk, id).map(|i| &mut store.sounds[i]);
        if key == "PlaybackRegionsEnabled" {
            let enabled = raw.as_bool().ok_or_else(|| err("expected boolean"))?;
            if let Some(s) = sound {
                s.regions = enabled.then(|| SoundRegions::read(ctx, id));
            }
        } else {
            let range = parse_number_range_payload(&raw["$number_range"])
                .ok_or_else(|| err("expected NumberRange"))?;
            if let Some(r) = sound.and_then(|s| s.regions.as_mut()) {
                if key == "PlaybackRegion" {
                    r.play = range;
                } else {
                    r.repeat = range;
                }
            }
        }
    }
    world::set_property(lua, ctx, id, key, raw)?;
    Ok(true)
}

fn set_sound_readonly(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    value: Value,
) -> mlua::Result<bool> {
    sound_setter(lua, ctx, id, key, value)
}
fn number_value(value: &Value) -> mlua::Result<f64> {
    let n = match value {
        Value::Number(n) => *n,
        Value::Integer(n) => *n as f64,
        _ => return Err(err("number expected")),
    };
    if !n.is_finite() {
        return Err(err("finite number expected"));
    }
    Ok(n)
}

/// `n` within `min..=max` as the real client bounds an audio property: by the
/// float32 bounds (AudioCompressor.Attack's 0.0001 is 9.99999975e-05 there).
pub(super) fn f32_bounded(n: f64, min: f64, max: f64) -> f64 {
    n.clamp(min as f32 as f64, max as f32 as f64)
}

/// A number written to a Sound property. Unlike `number_value`, infinities
/// and NaN are accepted: each Sound property clamps them, as Roblox does.
fn sound_number(value: &Value) -> mlua::Result<f64> {
    match value {
        Value::Number(n) => Ok(*n),
        Value::Integer(n) => Ok(*n as f64),
        _ => Err(err("number expected")),
    }
}

fn animator_is_local_character(ctx: &WorldRef, animator: &str) -> bool {
    let player = ctx
        .borrow()
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .map(str::to_owned);
    let Some(player) = player else { return false };
    let Ok(character) = world::get_property(ctx, &player, "Character") else {
        return false;
    };
    let Some(character) = character.get("$ref").and_then(Json::as_str) else {
        return false;
    };
    let mut current = Some(animator.to_owned());
    let mut guard = 0;
    while let Some(id) = current {
        if id == character {
            return true;
        }
        current = ctx.borrow().nodes.parent(&id).flatten();
        guard += 1;
        if guard > 100_000 {
            break;
        }
    }
    false
}
fn queue_animation_intent(
    lua: &Lua,
    track: &TrackState,
    kind: &str,
    parameters: Json,
) -> mlua::Result<()> {
    let ctx = &track.world;
    // Server-played tracks mirrored from the Animator's replicated state are
    // the server's own: echoing them back would make the server play them twice.
    if track.id.starts_with(REPLICATED_TRACK_PREFIX) {
        return Ok(());
    }
    if !animator_is_local_character(ctx, &track.animator) {
        return Ok(());
    }
    let (sequence, count) = {
        let mut store = ensure_store(lua);
        let sequence = store.next_animation_intent.max(1);
        store.next_animation_intent = sequence.wrapping_add(1).max(1);
        let count = ctx
            .borrow()
            .effects
            .get("animation_intents")
            .and_then(Json::as_array)
            .map_or(0, Vec::len);
        (sequence, count)
    };
    if count >= 1024 {
        return Err(err("animation intent limit exceeded"));
    }
    let state = json!({"playing":track.playing,"priority":track.priority,"looped":track.looped,"time_position":track.position,"speed":track.speed,"weight_current":track.weight,"weight_target":track.target_weight});
    let mut params = parameters;
    if let Some(obj) = params.as_object_mut() {
        obj.insert("effective_state".into(), state);
    }
    world::emit(
        ctx,
        "animation_intents",
        json!({"sequence":sequence,"track_id":track.id,"animator_id":track.animator,"animation_reference":track.reference,"kind":kind,"parameters":params}),
    );
    Ok(())
}
fn playback_event(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    args: Vec<Value>,
) -> mlua::Result<()> {
    super::signals::fire(lua, ctx, id, key, MultiValue::from_vec(args))
}
// Input order is validated at clip load. Equal-time markers must stay
// together, even on the first tick after a loop or direction change.
fn crossed_frames(
    clip: &animation_clip::Clip,
    from: f64,
    to: f64,
    forward: bool,
    include_start: bool,
) -> impl Iterator<Item = &animation_clip::KeyframeMeta> {
    let frames = clip.keyframes();
    let (lo, hi) = if forward {
        let lo = frames.partition_point(|f| f.time < from || (!include_start && f.time == from));
        (lo, lo + frames[lo..].partition_point(|f| f.time <= to))
    } else {
        let hi = frames.partition_point(|f| f.time < from || (include_start && f.time == from));
        (frames[..hi].partition_point(|f| f.time < to), hi)
    };
    let index = clip.event_indices();
    let (lo, hi) = index.map_or((lo, hi), |ids| {
        (ids.partition_point(|&id| (id as usize) < lo), ids.partition_point(|&id| (id as usize) < hi))
    });
    (lo..hi).filter_map(move |i| {
        let pos = if forward { i } else { hi - 1 - (i - lo) };
        match index {
            Some(ids) => Some(&frames[ids[pos] as usize]),
            None => frames[pos].emits_event().then_some(&frames[pos]),
        }
    })
}

fn timeline_length(clip: &animation_clip::Clip, source: Option<&animation_parameters::GraphSource>) -> Option<f64> {
    let full = clip.get("length")?.as_f64()?;
    Some(source.map_or(full, |g| g.window.duration(full)))
}

#[derive(Default)]
struct TimelineWork {
    used: usize,
    // Clips stay borrowed for the duration of advance_tracks. Marker
    // subscriptions are track-specific, so never reuse across tracks.
    matches: HashMap<*const animation_clip::KeyframeMeta, Vec<usize>>,
}

fn fire_animation_frames(
    lua: &Lua,
    ctx: &WorldRef,
    t: &TrackState,
    timeline: &animation_clip::Clip,
    clips: &HashMap<String, Rc<animation_clip::Clip>>,
    length: f64,
    from: f64,
    to: f64,
    forward: bool,
    include_start: bool,
    work: &mut TimelineWork,
) -> mlua::Result<()> {
    let Some(graph) = &t.graph_source else {
        for frame in crossed_frames(timeline, from, to, forward, include_start) {
            fire_animation_frame(lua, ctx, t, frame, work)?;
        }
        return Ok(());
    };
    let mut fire_input = |clip: &animation_clip::Clip, window: animation_parameters::ClipWindow| -> mlua::Result<()> {
        visit_graph_input(t,graph,clip,window,length,from,to,forward,include_start,false,
            |_,frame| fire_animation_frame(lua,ctx,t,frame,work))
    };
    if let Some(blend) = &graph.blend {
        // Only the dominant input emits events. Prefer the lower stop on ties.
        let [first, second, third] = blend.samples(t.parameters.as_deref());
        if blend.overlay || blend.selects() || blend.layers.is_some() {
            // The layers have independent rates and loop points. Merge on
            // elapsed parent seconds, preserving base-first ties.
            let mut pending = Vec::new();
            let mut silent_until = 0;
            let layers = blend.layers.iter().flat_map(|layers| layers.iter().zip(&blend.stops))
                .enumerate().filter_map(|(i,(layer,(_,id,w)))| {
                    if i < silent_until { return None; }
                    let mut group = layer.group.as_deref();
                    while let Some((size,op)) = group {
                        if !op.audible(t.parameters.as_deref()) {
                            silent_until = i + size;
                            return None;
                        }
                        group = op.group.as_deref();
                    }
                    layer.audible(t.parameters.as_deref()).then_some((id.as_str(),1.,*w))
                });
            for (index,(id, weight, window)) in [first, second].into_iter().chain(layers).enumerate() {
                let audible = if let Some(shot) = window.shot {
                    blend.shot_events(shot).0
                } else { weight != 0. || (blend.overlay && blend.arithmetic) || (blend.selects() && !id.is_empty()) };
                if audible {
                    if let Some(clip) = clips.get(id) {
                        let nested = blend.nested_event(window,0.);
                        let include = if blend.selects() { index==0 && blend.selection_started() }
                            else { nested.map_or(include_start,|e| e.0) };
                        visit_graph_input(t,graph,clip,window,length,from,to,forward,include,
                            (index == 0 && blend.pending_selection()) || nested.is_some_and(|e| e.2),
                            |at,frame| {
                                if !blend.selection_audible(index,at) { return Ok(()); }
                                if blend.nested_event(window,at).is_some_and(|e| !e.1) { return Ok(()); }
                                if pending.len() + work.used >= 100_000 {
                                    work.used = 100_001;
                                    return Err(err("animation timeline event budget exceeded"));
                                }
                                pending.push((at,frame));
                                Ok(())
                            })?;
                    }
                }
            }
            pending.sort_by(|a,b| a.0.total_cmp(&b.0));
            for (_,frame) in pending { fire_animation_frame(lua,ctx,t,frame,work)?; }
            return Ok(());
        }
        let strongest = if second.1 > first.1 { second } else { first };
        let (id, _, window) = if third.1 > strongest.1 { third } else { strongest };
        let Some(clip) = clips.get(id) else { return Ok(()) };
        fire_input(clip,window)
    } else { fire_input(timeline,graph.window) }
}

const MAX_EVENT_WRAPS: usize = 1024;

fn visit_graph_input<'a>(
    t: &TrackState, graph: &animation_parameters::GraphSource,
    clip: &'a animation_clip::Clip, window: animation_parameters::ClipWindow,
    length: f64, from: f64, to: f64, forward: bool, include_start: bool,
    handing_off: bool,
    mut visit: impl FnMut(f64,&'a animation_clip::KeyframeMeta) -> mlua::Result<()>,
) -> mlua::Result<()> {
    let Some(full) = clip["length"].as_f64() else { return Ok(()) };
    let duration = window.duration(full);
    if duration <= 0. { return Ok(()); }
    let include_start = graph.include_input_start(window, include_start);
    let mut traversed = 0.;
    let rate = graph.child_rate(window).abs();
    let mut emit = |a: f64, b: f64, include: bool| -> mlua::Result<()> {
        let mut segment = |start:f64, end:f64, include| -> mlua::Result<()> {
            let x = window.time(start, full);
            let y = window.time(end, full);
            for frame in crossed_frames(clip, x, y, y >= x, include) {
                let distance = (frame.time-x).abs()/window.speed;
                let at = if rate > 0. { (traversed + distance)/rate } else { 0. };
                if window.shot.is_some_and(|shot| !graph.blend.as_ref().is_some_and(|b| b.shot_audible_at(shot,at))) {
                    continue;
                }
                visit(at,frame)?;
            }
            traversed += (end-start).abs();
            Ok(())
        };
        // Split only at an interior turn. The arriving leg owns its endpoint.
        let turn = duration * 0.5;
        if window.ping_pong() && a.min(b) < turn && a.max(b) > turn {
            segment(a, turn, include)?;
            segment(turn, b, false)
        } else {
            segment(a, b, include)
        }
    };
    if window.once() {
        let a = graph.elapsed(window, from, length, duration);
        let b = graph.elapsed(window, to, length, duration);
        if a.min(b) > duration || a.max(b) < 0. { return Ok(()); }
        let include = if let Some(shot) = window.shot {
            graph.blend.as_ref().is_some_and(|v| v.shot_events(shot).1)
        } else { include_start && (!t.wrapped || graph.independent()) };
        return emit(a.clamp(0.,duration), b.clamp(0.,duration), include);
    }
    let include_start = include_start && !(window.ping_pong() && t.wrapped && !graph.independent());
    if graph.independent() {
        let rate = graph.child_rate(window);
        let forward = forward != (rate < 0.);
        let mut start = graph.sample_time(window, from, length, duration);
        if !forward && start == 0. { start = duration; }
        let mut remaining = ((to - from) * rate).abs();
        if !remaining.is_finite() {
            return Ok(());
        }
        let mut include = include_start;
        let mut wraps = 0;
        loop {
            // Deliver the chronological prefix, including the incoming seam.
            // The graph clock advances independently through any skipped tail.
            if wraps == MAX_EVENT_WRAPS && remaining >= duration {
                return emit(start, start, include);
            }
            let distance = if forward { duration - start } else { start };
            let limit = if forward { duration } else { 0. };
            // A selector splits in parent seconds, then this visitor converts
            // back to clip seconds. Roundoff can put the handoff just short
            // of the endpoint or just inside a nonexistent next cycle.
            if handing_off && remaining > 0. {
                let scale = duration.max(from.abs() * rate.abs()).max(to.abs() * rate.abs());
                if scale.is_finite() && (remaining - distance).abs() <= 8. * f64::EPSILON * scale {
                    return emit(start, limit, include);
                }
            }
            let end = if remaining >= distance { limit }
                else if forward { start + remaining } else { start - remaining };
            emit(start, end, include)?;
            if remaining < distance { return Ok(()); }
            remaining -= distance;
            wraps += 1;
            start = if forward { 0. } else { duration };
            include = !window.ping_pong();
        }
    }
    let local = |time| if duration == length { time } else { time / length * duration };
    emit(local(from), local(to), include_start)
}

fn fire_animation_frame(
    lua: &Lua, ctx: &WorldRef, t: &TrackState,
    frame: &animation_clip::KeyframeMeta, work: &mut TimelineWork,
) -> mlua::Result<()> {
    {
        work.used += 1;
        if work.used > 100_000 {
            return Err(err("animation timeline event budget exceeded"));
        }
        if let Some(name) = frame.name.as_deref() {
            if name != "Keyframe" && super::signals::has_signal_key(lua, ctx, &t.id, "KeyframeReached") {
                playback_event(
                    lua,
                    ctx,
                    &t.id,
                    "KeyframeReached",
                    vec![Value::String(lua.create_string(name)?)],
                )?;
            }
        }
        let markers = frame.markers();
        if !markers.is_empty() && super::signals::timeline_interest(lua, ctx, &t.id).markers {
            let mut key = String::from("marker:");
            // Charge the first scan in full. On subsequent loops skip unrelated
            // markers, but recheck matches because Once listeners can disappear.
            let cached = work.matches.get(&std::ptr::from_ref(frame));
            let mut matched = Vec::new();
            let remember = cached.is_none() && markers.len() >= 8;
            for i in 0..cached.map_or(markers.len(), Vec::len) {
                let index = cached.map_or(i, |ids| ids[i]);
                let marker = &markers[index];
                work.used += 1;
                if work.used > 100_000 {
                    return Err(err("animation timeline event budget exceeded"));
                }
                if let (Some(name), Some(value)) = (
                    marker.get("name").and_then(Json::as_str),
                    marker.get("value").and_then(Json::as_str),
                ) {
                    key.truncate("marker:".len());
                    key.push_str(name);
                    if !super::signals::has_signal_key(lua, ctx, &t.id, &key) { continue; }
                    if remember { matched.push(index); }
                    playback_event(
                        lua,
                        ctx,
                        &t.id,
                        &key,
                        vec![Value::String(lua.create_string(value)?)],
                    )?;
                }
            }
            if remember {
                work.matches.insert(std::ptr::from_ref(frame), matched);
            }
        }
    }
    Ok(())
}

#[derive(Clone)]
struct TrackHandle {
    state: Rc<RefCell<TrackState>>,
}
/// The one userdata for a track: Roblox hands out the same AnimationTrack
/// object from LoadAnimation, GetPlayingAnimationTracks and AnimationPlayed,
/// so `track == other` holds. Kept in a weak-valued registry table keyed by
/// the track's address.
fn track_userdata(lua: &Lua, state: &Rc<RefCell<TrackState>>) -> mlua::Result<AnyUserData> {
    const KEY: &str = "Rove.AnimationTrackHandles";
    let cache: mlua::Table = match lua.named_registry_value::<Option<mlua::Table>>(KEY)? {
        Some(t) => t,
        None => {
            let t = lua.create_table()?;
            let meta = lua.create_table()?;
            meta.raw_set("__mode", "v")?;
            t.set_metatable(Some(meta))?;
            lua.set_named_registry_value(KEY, &t)?;
            t
        }
    };
    let key = mlua::LightUserData(Rc::as_ptr(state) as *mut std::ffi::c_void);
    if let Some(ud) = cache.raw_get::<Option<AnyUserData>>(key)? {
        if ud.borrow::<TrackHandle>().is_ok_and(|h| Rc::ptr_eq(&h.state, state)) {
            return Ok(ud);
        }
    }
    let ud = lua.create_userdata(TrackHandle { state: state.clone() })?;
    cache.raw_set(key, &ud)?;
    Ok(ud)
}
fn stop_track(lua: &Lua, s: &TrackHandle, fade: Option<f64>) -> mlua::Result<()> {
    let mut t = s.state.borrow_mut();
    let fade = fade.unwrap_or(0.1);
    if !fade.is_finite() || fade < 0. || fade > 1e6 {
        return Err(err("fade must be finite and nonnegative"));
    }
    if !t.playing {
        return Ok(());
    }
    let was_playing = t.playing;
    let before = TrackProperties::read(&t);
    t.playing = false;
    // Nothing steps a track whose Animator is in no WorldRoot, so after Stop
    // it is still among GetPlayingAnimationTracks and it does not end: Stop(0)
    // fires Stopped but not Ended (see stepped).
    let steps = stepped(&t);
    t.active = was_playing && (fade > 0. || !steps);
    t.fade_from = t.weight;
    t.target_weight = 0.;
    t.fade_duration = fade;
    t.fade_elapsed = 0.;
    if t.fade_duration == 0. {
        t.weight = 0.;
    }
    before.emit(lua, &t)?;
    let snapshot = t.clone();
    drop(t);
    if was_playing {
        queue_animation_intent(lua, &snapshot, "Stop", json!({"fade_time":fade}))?;
        animation_replication::send(&snapshot, CombinedUpdate::stop(&snapshot, fade))?;
        playback_event(lua, &snapshot.world, &snapshot.id, "Stopped", vec![])?;
    }
    if was_playing && fade == 0. && steps {
        playback_event(lua, &snapshot.world, &snapshot.id, "Ended", vec![])?;
    }
    Ok(())
}

pub(super) fn playback_key(target: &AnyUserData, ctx: Option<&WorldRef>) -> Option<usize> {
    if let Ok(handle) = target.borrow::<TweenHandle>() {
        let s = handle.state.borrow();
        return (!s.destroyed && ctx.is_none_or(|w| Rc::ptr_eq(w, &s.world)))
            .then_some(Rc::as_ptr(&handle.state) as usize);
    }
    if let Ok(handle) = target.borrow::<TrackHandle>() {
        let s = handle.state.borrow();
        return (!s.destroyed && ctx.is_none_or(|w| Rc::ptr_eq(w, &s.world)))
            .then_some(Rc::as_ptr(&handle.state) as usize);
    }
    None
}

pub(super) fn destroy_playback(lua: &Lua, target: &AnyUserData) -> mlua::Result<()> {
    if let Ok(handle) = target.borrow::<TweenHandle>() {
        return handle.destroy(lua);
    }
    let handle = target.borrow::<TrackHandle>()?;
    destroy_track(lua, &handle, ())
}

fn destroy_track(lua: &Lua, handle: &TrackHandle, (): ()) -> mlua::Result<()> {
    world::require_serial(lua, &handle.state.borrow().world, "Destroy")?;
    if handle.state.borrow().destroyed {
        return Ok(());
    }
    stop_track(lua, handle, Some(0.))?;
    let (ctx, id, emote) = {
        let mut t = handle.state.borrow_mut();
        t.destroyed = true;
        // Stop(fade) already fired Stopped but still owes Ended.
        t.finish(lua)?;
        (t.world.clone(), t.id.clone(), t.emote)
    };
    {
        let mut store = ensure_store(lua);
        store.tracks.retain(|track| !Rc::ptr_eq(track, &handle.state));
        shrink_vec(&mut store.tracks);
    }
    ctx.borrow().debris.forget_playback(lua, Rc::as_ptr(&handle.state) as usize);
    let fired = playback_event(lua, &ctx, &id, "Destroying", vec![]);
    super::signals::cleanup_instance(lua, &ctx, &id)?;
    if emote {
        release_replicated_animation(lua, &handle.state)?;
    }
    fired
}

impl UserData for TrackHandle {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        // AnimationTrack is an Instance in Roblox: typeof says "Instance".
        f.add_field_method_get("AttributeChanged", |lua, this| {
            let s = this.state.borrow();
            super::signals::signal(lua, &s.world, &s.id, "AttributeChanged")
        });
        f.add_meta_field("__type", "Instance");
        f.add_field_method_get("Name", |_, s| Ok(s.state.borrow().name.clone()));
        f.add_field_method_get("Changed", |lua, s| {
            let t = s.state.borrow();
            super::signals::signal(lua, &t.world, &t.id, "Changed")
        });
        f.add_field_method_set("Name", |lua, s, name: String| {
            let mut t = s.state.borrow_mut();
            world::require_serial(lua, &t.world, "Name")?;
            if t.name != name {
                t.name = name;
                let (ctx, id) = (t.world.clone(), t.id.clone());
                drop(t);
                world::emit_named_change(lua, &ctx, &id, "Name", "property:Name")?;
            }
            Ok(())
        });
        f.add_field_method_get("ClassName", |_, _| Ok("AnimationTrack"));
        f.add_field_method_get("Parent", |_, _| Ok(Value::Nil));
        playback_archivable!(f);
        f.add_field_method_get("IsPlaying", |_, s| Ok(s.state.borrow().playing));
        f.add_field_method_get("TimePosition", |_, s| Ok(s.state.borrow().position));
        f.add_field_method_get("Length", |_, s| Ok(s.state.borrow().length.unwrap_or(0.)));
        f.add_field_method_get("Speed", |_, s| Ok(s.state.borrow().speed));
        f.add_field_method_get("WeightCurrent", |_, s| Ok(s.state.borrow().weight));
        f.add_field_method_get("WeightTarget", |_, s| Ok(s.state.borrow().target_weight));
        f.add_field_method_get("Priority", |lua, s| {
            let priority = s.state.borrow().priority;
            let name = match priority {
                0 => "Idle",
                1 => "Movement",
                2 => "Action",
                3 => "Action2",
                4 => "Action3",
                5 => "Action4",
                _ => "Core",
            };
            super::enums::enum_item(lua, "AnimationPriority", name)
        });
        f.add_field_method_set("Priority", |lua, s, value: AnyUserData| {
            if !super::enums::enum_item_matches(&value, "AnimationPriority")? {
                return Err(err("Priority requires Enum.AnimationPriority"));
            }
            let n = super::enums::enum_item_value(&value)?;
            if !(0..=5).contains(&n) && n != 1000 {
                return Err(err("invalid AnimationPriority"));
            }
            let mut t = s.state.borrow_mut();
            let changed = t.priority != n;
            t.priority = n;
            t.priority_override = true;
            let snapshot = t.clone();
            drop(t);
            queue_animation_intent(lua, &snapshot, "Priority", json!({"priority":n}))?;
            if changed {
                world::emit_named_change(lua, &snapshot.world, &snapshot.id, "Priority", "property:Priority")?;
                animation_replication::send(&snapshot, CombinedUpdate::priority(&snapshot, n))?;
            }
            Ok(())
        });
        f.add_field_method_get("Looped", |_, s| Ok(s.state.borrow().looped));
        f.add_field_method_set("Looped", |lua, s, value: bool| {
            let mut t = s.state.borrow_mut();
            // Roblox sends the first explicit assignment even when it matches.
            let value_changed = t.looped != value;
            let changed = !t.loop_override || value_changed;
            t.looped = value;
            t.loop_override = true;
            let snapshot = t.clone();
            drop(t);
            queue_animation_intent(lua, &snapshot, "Looped", json!({"looped":value}))?;
            if value_changed {
                world::emit_named_change(lua, &snapshot.world, &snapshot.id, "Looped", "property:Looped")?;
            }
            if changed {
                animation_replication::send(&snapshot, CombinedUpdate::looped(&snapshot, value))?;
            }
            Ok(())
        });
        f.add_field_method_set("TimePosition", |lua, s, value: f64| {
            if !value.is_finite() || value < 0. || value > 1e6 {
                return Err(err("TimePosition must be a finite nonnegative number"));
            }
            let mut t = s.state.borrow_mut();
            if !t.playing {
                return Err(err("TimePosition requires a playing track"));
            }
            let before = t.position;
            t.position = t.length.map_or(value, |length| value.min(length));
            if let Some(g) = &t.graph_source {
                g.reset_clock();
                g.prepare_clock(0., t.parameters.as_deref());
            }
            t.start_pending = false;
            let snapshot = t.clone();
            drop(t);
            queue_animation_intent(
                lua,
                &snapshot,
                "TimePosition",
                json!({"position":snapshot.position}),
            )?;
            if snapshot.position != before {
                world::emit_named_change(lua, &snapshot.world, &snapshot.id, "TimePosition", "property:TimePosition")?;
                animation_replication::send(&snapshot, CombinedUpdate::time_position(&snapshot, value))?;
            }
            Ok(())
        });
        f.add_field_method_get("Animation", |lua, s| {
            world::instance(lua, &s.state.borrow().world, &s.state.borrow().animation)
        });
        f.add_field_method_get("Stopped", |lua, s| {
            let t = s.state.borrow();
            super::signals::signal(lua, &t.world, &t.id, "Stopped")
        });
        f.add_field_method_get("Ended", |lua, s| {
            let t = s.state.borrow();
            super::signals::signal(lua, &t.world, &t.id, "Ended")
        });
        f.add_field_method_get("DidLoop", |lua, s| {
            let t = s.state.borrow();
            super::signals::signal(lua, &t.world, &t.id, "DidLoop")
        });
        f.add_field_method_get("KeyframeReached", |lua, s| {
            let t = s.state.borrow();
            super::signals::signal(lua, &t.world, &t.id, "KeyframeReached")
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        animation_parameters::add_methods(m);
        animation_poses::targets::add_methods(m);
        m.add_method("GetPropertyChangedSignal", |lua, s, key: String| {
            if super::reflection::property("AnimationTrack", &key).is_none() {
                return Err(err(format!("{key} is not a valid property name.")));
            }
            let t = s.state.borrow();
            super::signals::signal(lua, &t.world, &t.id, &format!("property:{key}"))
        });
        m.add_method(
            "Play",
            |lua, s, (fade, weight, speed): (Option<f64>, Option<f64>, Option<f64>)| super::immediate_signals::api_call(lua, || {
                let mut t = s.state.borrow_mut();
                if t.destroyed {
                    return Ok(());
                }
                // Like Roblox, a track whose asset failed to load does not
                // throw on Play: it warns once and stays stopped, so a single
                // bad asset can't kill the character's Animate script.
                let failure = lua
                    .app_data_ref::<Store>()
                    .and_then(|store| {
                        if !store.can_queue(t.clip_ids()) {
                            return Some("animation asset request limit exceeded".to_owned());
                        }
                        if store.animation_errors.is_empty() { return None; }
                        t.clip_ids().find_map(|id| store.animation_errors.get(id).cloned())
                    });
                if let Some(failure) = failure {
                    let world = t.world.clone();
                    let reference = t.reference.clone();
                    drop(t);
                    super::source_helpers::engine_warning(
                        lua,
                        &world,
                        &animation_load_warning(&reference, &failure),
                    )?;
                    return Ok(());
                }
                let fade = fade.unwrap_or(0.1);
                let weight = weight.unwrap_or(1.);
                let speed = speed.unwrap_or(1.);
                if !fade.is_finite()
                    || !weight.is_finite()
                    || !speed.is_finite()
                    || fade < 0.
                    || weight < 0.
                    || fade > 1e6
                    || weight > 1e6
                    || speed.abs() > 1e6
                {
                    return Err(err("animation playback arguments are out of range"));
                }
                let before = TrackProperties::read(&t);
                t.playing = true;
                t.active = true;
                t.position = 0.;
                if let Some(g) = &t.graph_source {
                    g.reset_clock();
                }
                t.start_pending = true;
                t.wrapped = false;
                t.weight = 0.;
                t.fade_from = t.weight;
                t.target_weight = weight;
                t.fade_duration = fade;
                t.fade_elapsed = 0.;
                t.speed = speed;
                // A track whose Animator is in no WorldRoot plays without
                // being stepped: IsPlaying and WeightTarget read what Play
                // set, WeightCurrent and TimePosition stay put (see stepped).
                // Nothing about one whose Animator is destroyed goes anywhere.
                if t.fade_duration == 0. && stepped(&t) {
                    t.weight = t.target_weight;
                }
                before.emit(lua, &t)?;
                if !t.world.borrow().nodes.is_live(&t.animator) {
                    return Ok(());
                }
                let snapshot = t.clone();
                drop(t);
                queue_animation_intent(
                    lua,
                    &snapshot,
                    "Play",
                    json!({"fade_time":fade,"weight":weight,"speed":speed}),
                )?;
                animation_replication::send(
                    &snapshot,
                    CombinedUpdate::play(&snapshot, fade, weight, speed),
                )?;
                let track_value = Value::UserData(track_userdata(lua, &s.state)?);
                playback_event(
                    lua,
                    &snapshot.world,
                    &snapshot.animator,
                    "AnimationPlayed",
                    vec![track_value.clone()],
                )?;
                let parent = snapshot
                    .world
                    .borrow()
                    .nodes
                    .parent(&snapshot.animator)
                    .flatten();
                if let Some(parent) = parent {
                    playback_event(
                        lua,
                        &snapshot.world,
                        &parent,
                        "AnimationPlayed",
                        vec![track_value],
                    )?;
                }
                Ok(())
            }),
        );
        // AnimationTrack is an Instance: Animate destroys the tracks it
        // replaces. Destroying stops the track at once.
        m.add_method("Destroy", destroy_track);
        m.add_method("Stop", |lua, s, fade: Option<f64>| super::immediate_signals::api_call(lua, || stop_track(lua, s, fade)));
        // The Instance side of AnimationTrack. A track has no parent and no
        // children; attributes survive replacement of its weakly cached handle.
        m.add_meta_method(MetaMethod::ToString, |_, s, ()| Ok(s.state.borrow().name.clone()));
        m.add_method("IsA", |_, _, class: String| {
            Ok(matches!(class.as_str(), "AnimationTrack" | "Instance"))
        });
        for name in [
            "FindFirstChild",
            "FindFirstChildOfClass",
            "FindFirstChildWhichIsA",
            "FindFirstAncestor",
            "FindFirstAncestorOfClass",
            "FindFirstAncestorWhichIsA",
            "FindFirstDescendant",
        ] {
            m.add_method(name, |_, _, _: MultiValue| Ok(Value::Nil));
        }
        m.add_method("GetChildren", |lua, _, ()| lua.create_table());
        m.add_method("GetDescendants", |lua, _, ()| lua.create_table());
        m.add_method("GetFullName", |_, s, ()| Ok(s.state.borrow().name.clone()));
        m.add_method("IsDescendantOf", |_, _, _: MultiValue| Ok(false));
        m.add_method("IsAncestorOf", |_, _, _: MultiValue| Ok(false));
        m.add_method("ClearAllChildren", |_, _, ()| Ok(()));
        playback_attribute_methods!(m);
        m.add_method("AdjustSpeed", |lua, s, speed: Option<f64>| super::immediate_signals::api_call(lua, || {
            let speed = speed.unwrap_or(1.);
            if !speed.is_finite() || speed.abs() > 1e6 {
                return Err(err("animation speed is out of range"));
            }
            let mut t = s.state.borrow_mut();
            let changed = t.speed != speed;
            t.speed = speed;
            let snapshot = t.clone();
            drop(t);
            queue_animation_intent(lua, &snapshot, "AdjustSpeed", json!({"speed":speed}))?;
            if changed {
                world::emit_named_change(lua, &snapshot.world, &snapshot.id, "Speed", "property:Speed")?;
                animation_replication::send(&snapshot, CombinedUpdate::speed(&snapshot, speed))?;
            }
            Ok(())
        }));
        m.add_method(
            "AdjustWeight",
            |lua, s, (weight, fade): (Option<f64>, Option<f64>)| super::immediate_signals::api_call(lua, || {
                let weight = weight.unwrap_or(1.);
                if !weight.is_finite() || weight < 0. || weight > 1e6 {
                    return Err(err("animation weight must be finite and nonnegative"));
                }
                let fade = fade.unwrap_or(0.1);
                if !fade.is_finite() || fade < 0. || fade > 1e6 {
                    return Err(err("fade must be finite and nonnegative"));
                }
                let mut t = s.state.borrow_mut();
                if !t.playing {
                    return Ok(());
                }
                let changed = t.target_weight != weight;
                let before = TrackProperties::read(&t);
                t.fade_from = t.weight;
                t.target_weight = weight;
                t.fade_duration = fade;
                t.fade_elapsed = 0.;
                if t.fade_duration == 0. && stepped(&t) {
                    t.weight = t.target_weight;
                }
                before.emit(lua, &t)?;
                if !t.world.borrow().nodes.is_live(&t.animator) {
                    return Ok(());
                }
                let snapshot = t.clone();
                drop(t);
                queue_animation_intent(
                    lua,
                    &snapshot,
                    "AdjustWeight",
                    json!({"weight":weight,"fade_time":fade}),
                )?;
                if changed {
                    animation_replication::send(
                        &snapshot,
                        CombinedUpdate::weight(&snapshot, weight, fade),
                    )?;
                }
                Ok(())
            }),
        );
        m.add_method("GetMarkerReachedSignal", |lua, s, name: String| {
            if name.len() > 1024 {
                return Err(err("marker name too long"));
            }
            let t = s.state.borrow();
            super::signals::signal(lua, &t.world, &t.id, &format!("marker:{name}"))
        });
        // Roblox's message for a name the animation lacks (real 0.751 client,
        // 24 Dec 2026).
        const NO_KEYFRAME: &str = "Could not find a keyframe by that name!";
        m.add_method("GetTimeOfKeyframe", |lua, s, name: String| {
            let t = s.state.borrow();
            let store = lua
                .app_data_ref::<Store>()
                .ok_or_else(|| err("animation store is unavailable"))?;
            let clip = store
                .animation_clips
                .get(t.timeline())
                // Until its clip has loaded a track has no animation format
                // (real 0.751 client, 24 Dec 2026: an asset that does not load).
                .ok_or_else(|| err("Invalid operation for this animation format."))?;
            if let Some(g) = &t.graph_source {
                let full = clip["length"].as_f64().unwrap_or_default();
                return clip.keyframes().iter().filter(|f| f.name.as_deref() == Some(name.as_str()))
                    .filter_map(|f| g.window.position(f.time, full)).min_by(f64::total_cmp)
                    .ok_or_else(|| err(NO_KEYFRAME));
            }
            clip.keyframes()
                .iter()
                .find(|f| f.name.as_deref() == Some(name.as_str()))
                .map(|f| f.time)
                .ok_or_else(|| err(NO_KEYFRAME))
        });
    }
}
const MAX_ANIMATION_REFERENCES: usize = 4096;

impl Store {
    fn can_queue<'a>(&self, sources: impl Iterator<Item = &'a str>) -> bool {
        let room = MAX_ANIMATION_REFERENCES.saturating_sub(self.animation_count());
        if sources.size_hint().1.is_some_and(|n| n <= room) {
            return true;
        }
        let mut needed = HashSet::new();
        for id in sources {
            if !id.is_empty() && !self.knows_animation(id) && needed.insert(id) && needed.len() > room {
                return false;
            }
        }
        true
    }

    fn animation_count(&self) -> usize {
        self.animation_requested.len() + self.animation_clips.len()
            + self.animation_errors.len() + self.local_graphs.len()
    }

    fn knows_animation(&self, reference: &str) -> bool {
        self.animation_requested.contains(reference)
            || self.animation_clips.contains_key(reference)
            || self.animation_errors.contains_key(reference)
            || self.local_graphs.contains_key(reference)
    }
}

fn request_animation(store: &mut Store, ctx: &WorldRef, reference: &str) -> bool {
    if store.knows_animation(reference) { return false; }
    // Roblox has no cap on animations loading at once (Brookhaven preloads
    // hundreds): the bounds here only protect memory, and a request that does
    // not fit is left for a later call rather than failing the script.
    if store.animation_count() >= MAX_ANIMATION_REFERENCES { return false; }
    store.animation_requested.insert(reference.to_owned());
    if !store.deferred_animations.is_empty() || animation_slots(ctx) == 0 {
        store.deferred_animations.push_back(reference.to_owned());
    } else {
        world::emit(ctx, "animation_requests", json!({"reference":reference}));
    }
    true
}

fn animation_slots(ctx: &WorldRef) -> usize {
    let count = ctx.borrow().effects.get("animation_requests").and_then(Json::as_array).map_or(0, Vec::len);
    crate::animation_queue::MAX_REQUESTS.saturating_sub(count)
}

fn flush_deferred_animations(store: &mut Store, ctx: &WorldRef) {
    if store.deferred_animations.is_empty() { return; }
    let mut slots = animation_slots(ctx);
    while slots > 0 {
        let Some(reference) = store.deferred_animations.pop_front() else { break };
        if !store.animation_requested.contains(&reference) {
            continue;
        }
        world::emit(ctx, "animation_requests", json!({"reference":reference}));
        slots -= 1;
    }
}

fn animation_content_reference(ctx: &WorldRef, animation: &str) -> mlua::Result<String> {
    // AnimationContent is the current replicated storage; AnimationId is the
    // public legacy ContentId the engine always reports. Lightweight sessions
    // can omit the content store, so the numeric asset id gives a usable
    // reference instead of failing the whole load.
    if let Ok(value) = world::get_property(ctx, animation, "AnimationContent") {
        if let Some(text) = value
            .as_str()
            .filter(|value| !value.is_empty() && value.len() <= 512)
        {
            return Ok(text.to_owned());
        }
    }
    if let Ok(value) = world::get_property(ctx, animation, "AnimationId") {
        if let Some(text) = value
            .as_str()
            .filter(|value| value.len() <= 512)
        {
            return Ok(text.to_owned());
        }
    }
    // An Animation with no asset still loads as an empty track in the engine
    // (Animate sets up all of its slots that way before ids replicate).
    Ok(String::new())
}

pub(super) fn emote_ready(lua: &Lua, ctx: &WorldRef, uri: &str) -> mlua::Result<Option<bool>> {
    use content_status::Status;
    // A failed or abandoned preload must not leave a track or an unparented
    // Animation behind. Create both only once a real clip has arrived.
    if request_animation(&mut ensure_store(lua), ctx, uri) {
        content_status::publish(lua, ctx, uri, Status::Loading)?;
    }
    Ok(match content_status::get(lua, ctx, uri) {
        Status::Success => Some(true),
        Status::Loading => None,
        _ => Some(false),
    })
}

pub(super) fn emote_track(
    lua: &Lua, ctx: &WorldRef, h: &str, name: &str, uri: &str,
) -> mlua::Result<Value> {
    let animator = animator_for(lua, ctx, h, true)?;
    let existing = ensure_store(lua).tracks.iter().find(|row| {
        let t = row.borrow();
        t.emote && t.animator == animator && t.reference == uri && t.name == name
            && ctx.borrow().nodes.is_live(&t.animation)
    }).cloned();
    if let Some(track) = existing {
        return Ok(Value::UserData(track_userdata(lua, &track)?));
    }
    let animation = world::create_initialized_instance(lua, ctx, "Animation", None,
        Some((name, serde_json::Map::from_iter([("AnimationId".into(), json!(uri))]))), None)?;
    let id = world::instance_id(&animation).ok_or_else(|| err("invalid Animation"))?;
    let values = animator_load(lua, ctx, &animator, MultiValue::from_vec(vec![animation]));
    match values {
        Ok(mut values) => {
            let handle = values.pop_front().ok_or_else(|| err("missing AnimationTrack"))?;
            if let Value::UserData(ud) = &handle {
                ud.borrow::<TrackHandle>()?.state.borrow_mut().emote = true;
            }
            Ok(handle)
        }
        Err(e) => {
            world::destroy_instance(lua,ctx,&id)?;
            Err(e)
        }
    }
}

fn animator_load(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    // Roblox's message (checked) for nil, a missing argument or any other Instance.
    const NOT_ANIMATION: &str = "LoadAnimation requires an Animation object";
    let Some(first) = args.front() else {
        return Err(err(NOT_ANIMATION));
    };
    let animation = world::instance_id(first)
        .filter(|_| world::instance_belongs_to(first, ctx))
        .ok_or_else(|| err(NOT_ANIMATION))?;
    if !world::is_a(ctx, &animation, "Animation") {
        return Err(err(NOT_ANIMATION));
    }
    // A real 0.751 client loads a track on an Animator, Humanoid or
    // AnimationController anywhere: destroyed, under a parentless model or
    // with no parent at all (24 Dec 2026). LoadAnimation on a destroyed
    // Humanoid gives it a new Animator. Outside the DataModel it only
    // checks that the Animation has an asset id.
    let mut current = Some(id.to_owned());
    let mut in_game = false;
    let mut guard = 0;
    while let Some(node) = current {
        if ctx.borrow().nodes.class_name(&node) == Some("DataModel") {
            in_game = true;
            break;
        }
        current = ctx.borrow().nodes.parent(&node).flatten();
        guard += 1;
        if guard > 100_000 {
            break;
        }
    }
    let reference = animation_content_reference(ctx, &animation)?;
    // An unparented Animator loading an Animation without an asset id
    // reports the empty id (read on a real 0.751 client, 23 Dec 2026). The
    // real client refuses it in Workspace too (24 Dec 2026), but in the
    // DataModel Rove keeps loading an empty track: Animate can read an
    // Animation here before its id has arrived (see 404c17f1).
    if !in_game && reference.is_empty() {
        return Err(err("LoadAnimation requires the asset id to not be empty"));
    }
    let animator = animator_for(lua, ctx, id, true)?;
    let mut store = ensure_store(lua);
    prune_tracks(&mut store);
    // Roblox puts no limit on loading tracks (300 on one Animator load without a
    // warning on a live server, 2 Dec 2026); its 256 cap is on tracks playing at
    // once. This only bounds memory against a runaway loop.
    if store.tracks.len() >= MAX_LOADED_TRACKS {
        return Err(err("animation track limit exceeded"));
    }
    let graph = store.local_graphs.get(&reference).cloned();
    // Graphs share source timelines, not their track settings.
    // Keep the graph reference for parameter defaults and provider fetches.
    let graph_source = if let Some(g) = graph.as_ref().filter(|g| !g.nodes.is_empty()) {
        let source = g.source().ok_or_else(|| err("unsupported animation graph output"))?;
        if source.blend.as_ref().is_some_and(|blend| blend.stops.iter().any(|(_,id,_)|
            id.len() > 512 || store.local_graphs.contains_key(id))) {
            return Err(err("invalid animation blend clip source"));
        }
        if source.id.len() > 512 || store.local_graphs.contains_key(&source.id) {
            return Err(err("invalid animation graph clip source"));
        }
        Some(Rc::new(source))
    } else { None };
    let timeline = graph_source.as_ref().map_or(&reference, |source| &source.id);
    let clip = store.animation_clips.get(timeline).cloned();
    let blend = graph_source.as_ref().and_then(|g| g.blend.as_ref());
    let fits = blend.is_none_or(|b| store.can_queue(std::iter::once(timeline.as_str())
        .chain(b.stops.iter().skip(1).map(|(_, id, _)| id.as_str()))));
    let requested = fits && !timeline.is_empty() && request_animation(&mut store, ctx, timeline);
    let mut requested_inputs = Vec::new();
    if let Some(blend) = blend.filter(|_| fits) {
        for (_, id, _) in blend.stops.iter().skip(1) {
            if request_animation(&mut store, ctx, id) { requested_inputs.push(id); }
        }
    }
    // A counter, not the live count: ids must stay unique after pruning,
    // since a track's signals are keyed by its id.
    static NEXT_TRACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let track_id = format!(
        "local-track-{}",
        NEXT_TRACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let name = ctx.borrow().nodes.peek(&animation).map(|n| n.name.to_string()).unwrap_or_else(|| "Animation".into());
    let state = Rc::new(RefCell::new(TrackState {
        archivable: true,
        tags: Default::default(),
        destroyed: false,
        retired: false,
        attributes: None,
        emote: false,
        id: track_id,
        parameters: None,
        targets: None,
        name,
        world: ctx.clone(),
        animator,
        animation,
        reference: reference.clone(),
        graph_source: graph_source.clone(),
        position: 0.,
        length: clip
            .as_ref()
            .and_then(|clip| timeline_length(clip, graph_source.as_deref())),
        playing: false,
        active: false,
        looped: clip
            .as_ref()
            .filter(|_| graph.is_none())
            .and_then(|clip| clip.get("looped").and_then(Json::as_bool))
            .or_else(|| graph.as_ref()?.properties.get("Loop")?.as_bool())
            .unwrap_or(false),
        speed: 1.,
        weight: 0.,
        fade_from: 0.,
        target_weight: 0.,
        fade_elapsed: 0.,
        fade_duration: 0.,
        start_pending: false,
        wrapped: false,
        priority: clip
            .as_ref()
            .filter(|_| graph.is_none())
            .and_then(|clip| {
                clip.get("priority")
                    .and_then(Json::as_i64)
                    .and_then(|n| i32::try_from(n).ok())
            })
            .or_else(|| {
                let priority = graph.as_ref()?.properties.get("Priority")?;
                i32::try_from(priority["$enum"]["value"].as_i64()?).ok()
            })
            .unwrap_or(1000),
        priority_override: false,
        loop_override: false,
    }));
    store.tracks.push(state.clone());
    drop(store);
    if requested {
        content_status::publish(lua, ctx, timeline, content_status::Status::Loading)?;
    }
    for input in requested_inputs {
        content_status::publish(lua, ctx, input, content_status::Status::Loading)?;
    }
    Ok(MultiValue::from_vec(vec![Value::UserData(track_userdata(lua, &state)?)]))
}
fn animator_for(lua: &Lua, ctx: &WorldRef, id: &str, create: bool) -> mlua::Result<String> {
    if world::is_a(ctx, id, "Animator") {
        return Ok(id.into());
    }
    if !world::is_a(ctx, id, "Humanoid") && !world::is_a(ctx, id, "AnimationController") {
        return Err(err("Animator, Humanoid or AnimationController required"));
    }
    for child in world::children(ctx, id) {
        if world::is_a(ctx, &child, "Animator") && ctx.borrow().nodes.is_live(&child) {
            return Ok(child);
        }
    }
    if !create {
        return Err(err("Animator is unavailable"));
    }
    let value = world::create_instance(lua, ctx, "Animator", Some(id))?;
    world::instance_id(&value).ok_or_else(|| err("failed to create Animator"))
}
fn animator_playing(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    _args: MultiValue,
) -> mlua::Result<MultiValue> {
    let animator = animator_for(lua, ctx, id, false).ok();
    let store = ensure_store(lua);
    let table = lua.create_table()?;
    let mut i = 1;
    for track in &store.tracks {
        let t = track.borrow();
        if animator.as_deref() == Some(t.animator.as_str()) && t.active {
            table.raw_set(
                i,
                Value::UserData(track_userdata(lua, track)?),
            )?;
            i += 1;
        }
    }
    Ok(MultiValue::from_vec(vec![Value::Table(table)]))
}
fn animator_find_track(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let Some(Value::String(reference)) = args.into_vec().first().cloned() else {
        return Ok(MultiValue::from_vec(vec![Value::Nil]));
    };
    let reference = reference.to_str()?.to_string();
    let animator = animator_for(lua, ctx, id, false).ok();
    let store = ensure_store(lua);
    for track in &store.tracks {
        let t = track.borrow();
        if !t.retired && animator.as_deref() == Some(t.animator.as_str()) && t.reference == reference {
            return Ok(MultiValue::from_vec(vec![Value::UserData(track_userdata(lua, track)?)]));
        }
    }
    Ok(MultiValue::from_vec(vec![Value::Nil]))
}
fn animation_played_getter(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    if world::is_a(ctx, id, "Animator")
        || world::is_a(ctx, id, "Humanoid")
        || world::is_a(ctx, id, "AnimationController")
    {
        Ok(Some(super::signals::signal(
            lua,
            ctx,
            id,
            "AnimationPlayed",
        )?))
    } else {
        Ok(None)
    }
}

/// Apply locally supplied, already-authorized animation timeline data. This
/// mirrors the bounded native response shape and performs no asset fetch.
pub fn complete_animation_requests(lua: &Lua, responses: &Json) -> mlua::Result<()> {
    let entries = responses
        .as_array()
        .ok_or_else(|| err("animation response batch must be an array"))?;
    complete_animation_entries(lua, entries, false, false)
}

/// Route loader results independently. One unsupported asset must not abort a frame.
pub fn complete_loaded_animation_requests(lua: &Lua, responses: &Json) -> mlua::Result<()> {
    let rows = responses.as_array().filter(|r| r.len() <= 32)
        .ok_or_else(|| err("invalid loaded animation batch"))?;
    for response in rows {
        if let Some(actor) = response.get("actor_id") {
            let actor = actor.as_str().filter(|s| s.len() <= 512).ok_or_else(|| err("invalid animation actor"))?;
            let generation = response["runtime_instance_generation"].as_u64().filter(|v| *v > 0)
                .ok_or_else(|| err("invalid animation actor generation"))?;
            super::actors::with_actor_generation(lua, actor, generation, |actor_lua| complete_loaded_one(actor_lua, response))?;
        } else {
            complete_loaded_one(lua, response)?;
        }
    }
    Ok(())
}

fn complete_loaded_one(lua: &Lua, response: &Json) -> mlua::Result<()> {
    let reference = response["reference"].as_str().filter(|s| !s.is_empty() && s.len() <= 512)
        .ok_or_else(|| err("invalid loaded animation reference"))?;
    let ctx = {
        let Some(store) = lua.app_data_ref::<Store>() else { return Ok(()); };
        // A caller may have supplied a manual response while the worker was loading.
        if !store.animation_requested.contains(reference) || store.animation_clips.contains_key(reference) || store.animation_errors.contains_key(reference) {
            return Ok(());
        }
        store.tracks.first().map(|t| t.borrow().world.clone())
            .or_else(|| lua.app_data_ref::<std::rc::Weak<RefCell<world::World>>>().and_then(|w| w.upgrade()))
    };
    let failure = match complete_animation_entries(lua, std::slice::from_ref(response), true, false) {
        Ok(()) => response.get("error").and_then(Json::as_str),
        Err(_) => {
            complete_animation_entries(lua, &[json!({"reference":reference,"error":"animation_clip_rejected"})], true, false)?;
            Some("animation_clip_rejected")
        }
    };
    if let (Some(ctx), Some(failure)) = (ctx, failure) {
        world::emit(&ctx, "animation_load_errors", json!({"reference":reference,"error":failure}));
    }
    Ok(())
}

/// Seconds of playback clock between looks for clips nobody plays.
const CLIP_SWEEP_SECONDS: f64 = 5.;
/// A clip no active track has sampled for this long keeps its channels packed
/// until it is read again (`Clip::sweep`).
const CLIP_IDLE_SECONDS: f64 = 30.;

/// Packs the channels of clips no active track has played for a while: an
/// idle client keeps a few in use (idle, walk) of the dozens its characters
/// loaded. Values read back are the same, so playback does not change.
fn sweep_clips(store: &mut Store) {
    let now = store.clock;
    for track in &store.tracks {
        let Ok(t) = track.try_borrow() else { continue };
        if t.active || t.playing {
            if let Some(clip) = store.animation_clips.get(t.timeline()) {
                clip.touch(now);
            }
        }
    }
    // ROVE_ANIMATION_IDLE_SECONDS: a shorter idle time (0: every frame), to
    // check that packing changes nothing.
    static IDLE: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();
    let idle = *IDLE.get_or_init(|| {
        std::env::var("ROVE_ANIMATION_IDLE_SECONDS").ok()?.parse().ok().filter(|v: &f64| *v >= 0.)
    });
    if now - store.last_clip_sweep < idle.map_or(CLIP_SWEEP_SECONDS, |v| v.min(CLIP_SWEEP_SECONDS)) {
        return;
    }
    store.last_clip_sweep = now;
    for clip in store.animation_clips.values() {
        // Held elsewhere (a KeyframeSequence being built from it): in use.
        if Rc::strong_count(clip) > 1 {
            clip.touch(now);
            continue;
        }
        clip.sweep(now, idle.unwrap_or(CLIP_IDLE_SECONDS));
    }
}

/// Bytes of loaded animation clips one VM may hold.
const ANIMATION_CLIP_BUDGET: usize = 128 * 1024 * 1024;

/// `loaded`: the entries come from this runtime's loader, whose clips keep
/// their pose rows packed.
fn complete_animation_entries(lua: &Lua, entries: &[Json], loaded: bool, registered: bool) -> mlua::Result<()> {
    if entries.len() > 32 {
        return Err(err("animation response batch exceeds 32 entries"));
    }
    let mut validated = Vec::with_capacity(entries.len());
    let mut seen = HashSet::new();
    let mut total = 0usize;
    {
        let store = lua
            .app_data_ref::<Store>()
            .ok_or_else(|| err("animation store is unavailable"))?;
        for response in entries {
            let reference = response
                .get("reference")
                .and_then(Json::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 512)
                .ok_or_else(|| err("invalid animation response reference"))?
                .to_owned();
            if !store.animation_requested.contains(&reference)
                || !seen.insert(reference.clone())
                || store.animation_clips.contains_key(&reference)
                || store.animation_errors.contains_key(&reference)
            {
                return Err(err("unexpected or duplicate animation response"));
            }
            if let Some(failure) = response.get("error") {
                if !failure.as_str().is_some_and(|s| s.len() <= 128) {
                    return Err(err("invalid animation error response"));
                }
                validated.push((reference, None, failure.as_str().unwrap().to_owned()));
                continue;
            }
            let clip = response
                .get("clip")
                .ok_or_else(|| err("animation response clip is missing"))?;
            let length = clip
                .get("length")
                .and_then(Json::as_f64)
                .ok_or_else(|| err("animation clip length is missing"))?;
            if clip.get("version").and_then(Json::as_u64) != Some(1)
                || clip.get("kind").and_then(Json::as_str) != Some("KeyframeSequence")
                || !length.is_finite()
                || length < 0.
                || length > 86400.
                || clip.get("looped").and_then(Json::as_bool).is_none()
            {
                return Err(err("invalid animation clip header"));
            }
            if let Some(priority) = clip.get("priority").filter(|v| !v.is_null()) {
                let n = priority
                    .as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| err("invalid animation priority"))?;
                if !(0..=5).contains(&n) && n != 1000 {
                    return Err(err("invalid animation priority"));
                }
            }
            let frames = clip
                .get("keyframes")
                .and_then(Json::as_array)
                .filter(|f| f.len() <= 20_000)
                .ok_or_else(|| err("invalid animation keyframes"))?;
            let mut last = -1.;
            let mut markers = 0usize;
            for frame in frames {
                let at = frame
                    .get("time")
                    .and_then(Json::as_f64)
                    .ok_or_else(|| err("invalid animation keyframe time"))?;
                let name = frame
                    .get("name")
                    .and_then(Json::as_str)
                    .ok_or_else(|| err("invalid animation keyframe name"))?;
                if !at.is_finite() || at < last || at < 0. || at > length || name.len() > 1024 {
                    return Err(err("animation keyframe is out of bounds"));
                }
                last = at;
                let ms = frame
                    .get("markers")
                    .and_then(Json::as_array)
                    .ok_or_else(|| err("invalid animation markers"))?;
                for marker in ms {
                    markers += 1;
                    if markers > 20_000
                        || !marker
                            .get("name")
                            .and_then(Json::as_str)
                            .is_some_and(|n| n.len() <= 1024)
                        || !marker
                            .get("value")
                            .and_then(Json::as_str)
                            .is_some_and(|v| v.len() <= 4096)
                    {
                        return Err(err("animation marker exceeds limits"));
                    }
                }
            }
            // Counted, not built: a large clip's text was another full copy at load.
            total = total.saturating_add(crate::animation_assets::plain_json_len(clip, loaded));
            // Counted as clip JSON, well above the compiled size: the default
            // Animate script alone loads 28 animations (about 20 MB of JSON).
            if total > ANIMATION_CLIP_BUDGET.saturating_sub(store.animation_clip_bytes) {
                return Err(err("animation timeline cache limit exceeded"));
            }
            let mut compiled = if registered && !store.local_curves.contains_key(&reference) {
                animation_clip::Clip::compile_preview(clip, loaded, true)?
            } else {
                animation_clip::Clip::compile_loaded(clip, loaded)?
            };
            compiled.local_attributes = registered;
            compiled.curves = store.local_curves.get(&reference).cloned();
            if loaded && clip.get(animation_codec::CURVE_TREE).is_some_and(Json::is_array) {
                let imported = {
                    let poses = compiled.poses();
                    crate::rust_host::curves::CurvePreview::imported(clip,
                        poses.channels.iter().map(|c|c.path.clone()),
                        poses.numbers.iter().map(|c|c.path.iter().map(ToString::to_string).collect()))
                };
                if let Some(tree) = imported.filter(|tree|tree.bytes <= ANIMATION_CLIP_BUDGET
                    .saturating_sub(store.animation_clip_bytes).saturating_sub(total)) {
                    total += tree.bytes;
                    compiled.curves = Some(Rc::new(tree));
                }
            }
            validated.push((
                reference,
                Some(Rc::new(compiled)),
                String::new(),
            ));
        }
    }
    let ctx = lua.app_data_ref::<std::rc::Weak<RefCell<world::World>>>()
        .and_then(|world| world.upgrade())
        .or_else(|| lua.app_data_ref::<Store>()?.tracks.first().map(|t| t.borrow().world.clone()));
    let mut store = ensure_store(lua);
    let mut failed_inputs = false;
    for (reference, clip, failure) in validated {
        store.animation_requested.remove(&reference);
        if let Some(clip) = clip {
            for track in &store.tracks {
                let mut t = track.borrow_mut();
                if t.timeline() == reference {
                    let before = TrackProperties::read(&t);
                    t.length = timeline_length(&clip, t.graph_source.as_deref());
                    if !t.loop_override && t.graph_source.is_none() {
                        t.looped = clip.get("looped").and_then(Json::as_bool).unwrap_or(false);
                    }
                    if !t.priority_override && t.graph_source.is_none() {
                        t.priority = clip
                            .get("priority")
                            .and_then(Json::as_i64)
                            .and_then(|n| i32::try_from(n).ok())
                            .unwrap_or(t.priority);
                    }
                    t.position = t.position.min(t.length.unwrap_or(t.position));
                    before.emit(lua, &t)?;
                }
            }
            store.animation_clips.insert(reference, clip);
        } else {
            failed_inputs = true;
            store.animation_errors.insert(reference.clone(), failure);
            for track in &store.tracks {
                let mut t = track.borrow_mut();
                if (t.playing || t.active) && t.clip_ids().any(|id| id == reference) {
                    let before = TrackProperties::read(&t);
                    t.finish(lua)?;
                    before.emit(lua, &t)?;
                }
            }
        }
    }
    // Charge the original bytes, including poses now stored as compact channels.
    store.animation_clip_bytes += total;
    drop(store);
    if failed_inputs {
        if let Some(ctx) = &ctx { animation_player::failed_inputs(lua, ctx)?; }
    }
    if let Some(ctx) = ctx.filter(|ctx| ctx.borrow().services.contains_key("ContentProvider")) {
        // Preserve batch order and deliver only after every response has been validated.
        for entry in entries {
            if let Some(reference) = entry.get("reference").and_then(Json::as_str) {
                let state = content_status::get(lua, &ctx, reference);
                content_status::publish(lua, &ctx, reference, state)?;
            }
        }
    }
    Ok(())
}

pub(super) fn forget_player(lua: &Lua, id: &str) {
    if let Some(mut store) = lua.app_data_mut::<Store>() {
        store.player_parameters.remove(id);
        store.players.remove(id);
    }
}

fn ensure_store(lua: &Lua) -> mlua::AppDataRefMut<'_, Store> {
    if lua.app_data_ref::<Store>().is_none() {
        lua.set_app_data(Store::default());
        if lua.app_data_ref::<sound_loading::Loads>().is_none() {
            lua.set_app_data(sound_loading::Loads::default());
        }
    }
    lua.app_data_mut::<Store>()
        .expect("playback store installed")
}

/// VideoFrame:Play and :Pause set Playing (Roblox, checked: with or without
/// a Video and a parent; Changed fires only when the value changes).
/// The shared media timeline handles both method and property changes.
fn video_set_playing(lua: &Lua, ctx: &WorldRef, id: &str, playing: bool) -> mlua::Result<MultiValue> {
    if !ctx.borrow().nodes.is_live(id) {
        return Ok(MultiValue::new());
    }
    let current = world::get_property(ctx, id, "Playing").ok().and_then(|value| value.as_bool());
    if current != Some(playing) {
        world::set_engine_property(ctx, id, "Playing", json!(playing), None)?;
        if lua.app_data_ref::<super::signals::SignalHubRef>().is_some() {
            world::emit_property_changed(lua, ctx, id, "Playing")?;
        }
    }
    Ok(MultiValue::new())
}
fn video_play(lua: &Lua, ctx: &WorldRef, id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    video_set_playing(lua, ctx, id, true)
}
fn video_pause(lua: &Lua, ctx: &WorldRef, id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    video_set_playing(lua, ctx, id, false)
}

pub fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    if matches!(lua.globals().get::<Value>("Enum")?, Value::Nil) {
        super::enums::install(lua)?;
    }
    let ti = lua.create_table()?;
    ti.set("new", lua.create_function(tween_info_new)?)?;
    lua.globals().set("TweenInfo", ti)?;
    super::signals::install(lua, ctx)?;
    // The loader's hooks run inside world edits (a Parent or SoundId write,
    // Destroy, a received batch). Installing its state there would replace
    // the app data container while a caller may hold a borrow of it.
    if lua.app_data_ref::<sound_loading::Loads>().is_none() {
        lua.set_app_data(sound_loading::Loads::default());
    }
    animation_poses::ik::install(ctx);
    modern_audio::install(ctx);
    world::register_method(ctx, "Animator", "ApplyJointVelocities", animation_poses::velocities::apply);
    rig_description::install(ctx);
    finger_controls::install(ctx);
    world::register_method(ctx, "TweenService", "Create", tween_create);
    world::register_method(ctx, "TweenService", "GetValue", tween_get_value);
    world::register_method(ctx, "TweenService", "SmoothDamp", super::smooth_damp::smooth_damp);
    for (name, method) in [
        ("Play", sound_play as world::Method),
        ("Pause", sound_pause),
        ("Resume", sound_resume),
        ("Stop", sound_stop),
        ("play", sound_play),
        ("pause", sound_pause),
        ("stop", sound_stop),
    ] {
        world::register_method(ctx, "Sound", name, method);
    }
    world::register_method(ctx, "VideoFrame", "Play", video_play);
    world::register_method(ctx, "VideoFrame", "Pause", video_pause);
    for (key, getter) in [
        ("SoundId", get_sound_id as world::Getter),
        ("IsLoaded", get_sound_is_loaded),
        ("IsPlaying", get_sound_is_playing),
        ("Playing", get_sound_playing),
        ("TimeLength", get_sound_time_length),
        ("TimePosition", get_sound_time_position),
        ("PlaybackSpeed", get_sound_speed),
        // Pitch is PlaybackSpeed's deprecated name, one field on Roblox.
        ("Pitch", get_sound_speed),
        ("Volume", get_sound_volume),
        ("PlaybackLoudness", get_sound_loudness),
        ("Looped", get_sound_looped),
        ("IsPaused", get_sound_is_paused),
        ("isPlaying", get_sound_is_playing_legacy),
        ("Loaded", get_sound_loaded_signal),
        ("Played", get_sound_played_signal),
        ("Paused", get_sound_paused_signal),
        ("Resumed", get_sound_resumed_signal),
        ("Stopped", get_sound_stopped_signal),
        ("Ended", get_sound_ended_signal),
        ("DidLoop", get_sound_loop_signal),
    ] {
        world::register_getter(ctx, key, getter);
    }
    for (key, setter) in [
        ("SoundId", set_sound_id as world::Setter),
        ("AudioContent", set_sound_content),
        ("TimePosition", set_sound_time_position),
        ("PlaybackSpeed", set_sound_speed),
        ("Pitch", set_sound_speed),
        ("Volume", set_sound_volume),
        ("Playing", set_sound_playing),
        ("Looped", set_sound_looped),
    ] {
        world::register_setter(ctx, key, setter);
    }
    for key in ["PlaybackRegionsEnabled", "PlaybackRegion", "LoopRegion"] {
        world::register_keyed_setter(ctx, key, set_sound_region);
    }
    for key in ["IsLoaded", "TimeLength", "IsPlaying", "isPlaying", "IsPaused", "PlaybackLoudness"] {
        world::register_keyed_setter(ctx, key, set_sound_readonly);
    }
    for class in ["Animator", "Humanoid", "AnimationController"] {
        world::register_method(ctx, class, "LoadAnimation", animator_load);
        world::register_method(ctx, class, "GetPlayingAnimationTracks", animator_playing);
        world::register_method(ctx, class, "GetTrackByAnimationId", animator_find_track);
    }
    world::register_getter(ctx, "AnimationPlayed", animation_played_getter);
    animation_registration::install(ctx);
    animation_parameters::install(ctx);
    animation_player::install(ctx);
    animation_fetch::install(ctx);
    animation_evaluation::install(ctx);
    ensure_store(lua);
    Ok(())
}

/// Advance local engine timelines by a deterministic host-frame delta.
/// (cache hits, rebuilds) of playing Animators' rigs so far in this process.
/// For memory diagnostics: every loaded clip by reference.
pub fn clip_diagnostics(lua: &Lua) -> Json {
    let Some(store) = lua.app_data_ref::<Store>() else { return Json::Null };
    let mut rows: Vec<Json> = store
        .animation_clips
        .iter()
        .map(|(reference, clip)| {
            let (cold, encoded, packed, keyframes, timeline) = clip.diagnostics();
            json!([reference, cold, encoded, packed, keyframes, timeline, Rc::strong_count(clip), clip.channel_diagnostics()])
        })
        .collect();
    rows.sort_by(|a, b| b[2].as_u64().cmp(&a[2].as_u64()));
    json!({"clips": rows, "tracks": store.tracks.len(), "requested": store.animation_count()})
}

pub fn animation_rig_cache_stats() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (animation_poses::RIG_CACHE_HITS.load(Relaxed), animation_poses::RIG_BUILDS.load(Relaxed))
}

pub fn step(lua: &Lua, ctx: &WorldRef, elapsed: f64) -> mlua::Result<()> {
    if !elapsed.is_finite() || elapsed < 0. || elapsed > 86400. {
        return Err(err(
            "playback elapsed must be finite and between 0 and 86400 seconds",
        ));
    }
    sync_replicated_tracks(lua, ctx, elapsed)?;
    sound_loading::step(lua, ctx)?;
    discover_playing_sounds(lua, ctx)?;
    animation_player::step(lua, ctx, elapsed)?;
    let audio_status = modern_audio::prepare(lua, elapsed);
    modern_audio::streams::prepare(lua, ctx);
    modern_audio::record(lua, ctx, elapsed)?;
    modern_audio::streams::step(lua, ctx, elapsed)?;
    super::engine_methods::step(lua,ctx,elapsed)?;
    super::camera::step_interpolations(lua, ctx, elapsed)?;
    let mut store = ensure_store(lua);
    flush_deferred_animations(&mut store, ctx);
    if store.mixer.is_some() {
        drop(store);
        modern_audio::step(lua, ctx, elapsed, audio_status)?;
        store = ensure_store(lua);
    }
    store.clock += elapsed;
    // A property setter can access the playback store (Sound, AudioPlayer).
    // Release it for the tween pass, keeping the list available for conflicts.
    let tween_count = store.tweens.len();
    drop(store);
    for index in 0..tween_count {
        let Some(state) = ensure_store(lua).tweens.get(index).cloned() else { break };
        let mut s = state.borrow_mut();
        if !Rc::ptr_eq(&s.world, ctx) {
            continue;
        }
        if s.state != 1 && s.state != 2 {
            continue;
        }
        // Coalesce sub-frame property writes, but never defer a delay,
        // reversal or cycle boundary. Pause preserves the unapplied delta.
        s.last += elapsed;
        let d = s.info.time;
        let travel = d * if s.info.reverses { 2. } else { 1. };
        let cycle = s.info.delay + travel;
        let previous_phase = if s.elapsed < cycle {
            s.elapsed
        } else if cycle > 0. {
            s.elapsed % cycle
        } else {
            0.
        };
        let cycle_start = s.elapsed - previous_phase;
        // Compensated addition keeps decimal frame intervals from pushing
        // completion one frame late. Only commit the correction on a write.
        let delta = s.last - s.clock_error;
        let next = s.elapsed + delta;
        if s.last < 1. / 60. {
            let boundary = if previous_phase < s.info.delay {
                s.info.delay
            } else if s.info.reverses && previous_phase < s.info.delay + d {
                s.info.delay + d
            } else {
                cycle
            };
            if next < cycle_start + boundary {
                continue;
            }
        }
        let crossed_cycle = next >= cycle_start + cycle;
        s.clock_error = (next - s.elapsed) - delta;
        s.elapsed = next;
        s.last = 0.;
        let done = s.info.repeats >= 0
            && (cycle == 0. || s.elapsed >= cycle * (s.info.repeats as f64 + 1.));
        let phase = if !crossed_cycle {
            next - cycle_start
        } else if cycle > 0. {
            next % cycle
        } else {
            0.
        };
        let delayed = !done && phase < s.info.delay;
        set_tween_state(lua, &mut s, if delayed { 1 } else { 2 })?;
        // Entering a repeat delay must commit the previous endpoint even
        // if the last sampled frame was midway through interpolation.
        if delayed && !crossed_cycle {
            continue;
        }
        let progress = (phase - s.info.delay).max(0.);
        let alpha = if done || delayed || d == 0. {
            if s.info.reverses {
                0.
            } else {
                1.
            }
        } else if s.info.reverses && progress > d {
            2. - progress / d
        } else {
            progress / d
        };
        let alpha = if done || delayed {
            alpha
        } else {
            ease(s.info.style, s.info.direction, alpha)
        };
        let applied = (|| -> mlua::Result<()> {
            // These classes cache transport separately from world properties.
            // Use normal instance assignment for them, preserving validation
            // and mixer invalidation without changing spatial tween semantics.
            let Some(target) = s.target.as_deref() else { return Ok(()) };
            let audio = matches!(ctx.borrow().nodes.class_name(target), Some("Sound" | "AudioPlayer"));
            for ((key, goal), start) in s.goals.iter().zip(&s.starts) {
                let v = tween_value(lua, start, goal, alpha)?;
                if world::effective_property(ctx, target, key).is_ok_and(|old| old == v) {
                    continue;
                }
                let value = values::from_json(lua, &v)?;
                if audio {
                    use mlua::ObjectLike;
                    let Value::UserData(instance) = world::instance(lua, ctx, target)? else {
                        return Err(err("Tween audio target unavailable"));
                    };
                    instance.set(key.as_str(), value)?;
                } else {
                    world::set_property(lua, ctx, target, key, values::to_json(lua, &value)?)?;
                }
            }
            Ok(())
        })();
        if let Err(error) = applied {
            s.last_error = Some(error.to_string());
            s.starts = Vec::new();
            set_tween_state(lua, &mut s, 5)?;
            continue;
        }
        if done {
            s.starts = Vec::new();
            set_tween_state(lua, &mut s, 4)?;
        }
    }
    // A Sound that sound_loading tracks plays from 0 once it is loaded: a
    // playing Sound whose asset is still loading (or failed) keeps
    // TimePosition 0, as on Roblox's client.
    let gated = sound_loading::enabled(lua, ctx);
    let mut store = ensure_store(lua);
    let wk = world_key(ctx);
    let mut sound_events: Vec<(String, &'static str, Vec<Value>, Option<bool>, Option<f64>, Option<f64>)> =
        Vec::new();
    let mut decoded_assets = Vec::new();
    store.decode_tick = store.decode_tick.wrapping_add(1);
    let tick = store.decode_tick;
    let Store { sounds, mixer, preloaded, preload_order, .. } = &mut *store;
    for sound in sounds {
        if sound.world_key != wk {
            continue;
        }
        if !ctx.borrow().nodes.is_live(&sound.id) {
            if sound.mixer_pending || sound.meter.is_some() {
                if let Some(m) = mixer.as_mut() { m.prune = true; }
            }
            sound.id = String::new();
            sound.asset = String::new();
            sound.regions = None;
            sound.pending = None;
            sound.pending_action = None;
            continue;
        }
        let shared = sound.mixer_pending;
        let decoded = if shared {
            Some(mixer.as_ref().map_or(Ok(None), |m| m.sound_duration(&sound.asset)))
        } else {
            sound.pending.as_ref().map(|job| job.borrow_mut().poll(lua, &sound.asset, tick))
        };
        if shared && !matches!(decoded, Some(Err(mpsc::TryRecvError::Empty))) {
            if let Some(m) = mixer.as_mut() { m.prune = true; }
            use world::world_snapshot_meta::AssetKind;
            let kind = AssetKind::Independent;
            let status = if matches!(decoded, Some(Ok(Some(_)))) {
                content_status::Status::Success
            } else { content_status::Status::Failure };
            content_preload::cache_result(preloaded, preload_order, &sound.asset, content_status::Cached {
                status, kind, revision: content_status::revision(ctx, kind, &sound.asset),
                sound_decode_failed: status == content_status::Status::Failure,
            });
        }
        // An old clip can finish playing after a rewrite, but its result
        // must not overwrite the replacement file's fetch status.
        if !shared && matches!(decoded, Some(Ok(_))) && sound.pending.as_ref().is_some_and(|job|
            job.borrow().revision == super::source_helpers::workspace_revision(lua, &sound.asset))
        {
            decoded_assets.push((sound.asset.clone(), matches!(decoded, Some(Ok(Some(_))))));
        }
        let mut waiting_decode = false;
        match decoded {
            Some(Ok(Some(duration))) => {
                sound.mixer_pending = false;
                sound.pending = None;
                sound.loaded = true;
                sound.duration = Some(duration);
                sound_events.push((
                    sound.id.clone(),
                    "Loaded",
                    vec![Value::String(lua.create_string(&sound.asset)?)],
                    None,
                    None,
                    Some(duration),
                ));
                if let Some(action) = sound.pending_action.take() {
                    sound.playing = true;
                    sound_events.push((
                        sound.id.clone(),
                        match action {
                            PendingSoundStart::Play => "Played",
                            PendingSoundStart::Resume => "Resumed",
                        },
                        vec![Value::String(lua.create_string(&sound.asset)?)],
                        Some(true),
                        None,
                        None,
                    ));
                }
            }
            Some(Ok(None)) | Some(Err(mpsc::TryRecvError::Disconnected)) => {
                sound.mixer_pending = false;
                sound.pending = None;
                sound.loaded = false;
                sound.decode_failed = true;
                sound.pending_action = None;
                if sound.playing {
                    sound.playing = false;
                    sound_events.push((sound.id.clone(), "", Vec::new(), Some(false), None, None));
                }
            }
            Some(Err(mpsc::TryRecvError::Empty)) => {
                waiting_decode = true;
            }
            None => {}
        }
        if gated && !sound.asset.starts_with("rbxasset://workspace/") {
            let length = sound_loading::peek(lua, ctx, &sound.id, &sound.asset).flatten();
            sound.loaded = length.is_some();
            sound.duration = length;
            waiting_decode |= length.is_none();
        }
        if waiting_decode || !sound.playing {
            continue;
        }
        if elapsed <= 0. || sound.speed <= 0. {
            continue;
        }
        let prev_pos = sound.position;
        let ([start, end], [lo, hi]) = sound.bounds();
        let from = sound.position.max(start);
        sound.position = (from + elapsed * sound.speed).min(86400. * 1024.);
        if sound.duration.is_some() || sound.regions.is_some() {
            if end <= start {
                sound.loops = 0;
                sound.position = 0.;
                sound.requested_position = 0.;
                sound.playing = false;
                if sound.meter.take().is_some() {
                    if let Some(m) = mixer.as_mut() { m.prune = true; }
                }
                sound_events.push((
                    sound.id.clone(),
                    "Ended",
                    vec![Value::String(lua.create_string(&sound.asset)?)],
                    Some(false),
                    Some(0.),
                    None,
                ));
                continue;
            }
            let boundary = if sound.looped && from < hi { hi } else { end };
            if sound.position >= boundary {
                if sound.looped {
                    let overflow = sound.position - boundary;
                    let count = ((overflow / (hi - lo)).floor() as u64).saturating_add(1);
                    sound.loops = sound.loops.saturating_add(count);
                    sound.position = lo + overflow.rem_euclid(hi - lo);
                    sound_events.push((
                        sound.id.clone(),
                        "DidLoop",
                        vec![
                            Value::String(lua.create_string(&sound.asset)?),
                            Value::Integer(sound.loops.min(i64::MAX as u64) as i64),
                        ],
                        None,
                        Some(sound.position),
                        None,
                    ));
                } else {
                    sound.loops = 0;
                    sound.position = 0.;
                    sound.requested_position = 0.;
                    sound.playing = false;
                    if sound.meter.take().is_some() {
                        if let Some(m) = mixer.as_mut() { m.prune = true; }
                    }
                    sound_events.push((
                        sound.id.clone(),
                        "Ended",
                        vec![Value::String(lua.create_string(&sound.asset)?)],
                        Some(false),
                        Some(0.),
                        None,
                    ));
                }
            } else if (sound.position - prev_pos).abs() > f64::EPSILON {
                sound_events.push((
                    sound.id.clone(),
                    "",
                    Vec::new(),
                    None,
                    Some(sound.position),
                    None,
                ));
            }
        } else {
            sound.position = sound.position.min(86400.);
            if (sound.position - prev_pos).abs() > f64::EPSILON {
                sound_events.push((
                    sound.id.clone(),
                    "",
                    Vec::new(),
                    None,
                    Some(sound.position),
                    None,
                ));
            }
        }
    }
    let ended_emotes = advance_tracks(lua, ctx, &store, elapsed, None)?;
    // Missing local asset bytes remain unloaded; known clips run their actual
    // keyframe/marker timelines and audio advances only when duration is known.
    prune_tweens(&mut store.tweens);
    let audio_notices = content_status::cache_decoded(lua, &mut store, ctx, decoded_assets);
    store.prune_sounds();
    prune_tracks(&mut store);
    sweep_clips(&mut store);
    drop(store);
    for track in ended_emotes {
        release_replicated_animation(lua, &track)?;
    }
    drain_retired_signals(lua);
    for (uri, status) in audio_notices {
        content_status::publish(lua, ctx, &uri, status)?;
    }
    for (sound_id, event_name, args, playing_update, pos_update, loaded_duration) in sound_events {
        if let Some(duration) = loaded_duration {
            let _ = world::set_engine_property(ctx, &sound_id, "IsLoaded", json!(true), None);
            let _ = world::set_engine_property(ctx, &sound_id, "TimeLength", json!(duration), None);
            if lua.app_data_ref::<super::signals::SignalHubRef>().is_some() {
                world::emit_property_changed(lua, ctx, &sound_id, "IsLoaded")?;
                world::emit_property_changed(lua, ctx, &sound_id, "TimeLength")?;
            }
        }
        sync_sound_feedback(lua, ctx, &sound_id, playing_update, pos_update)?;
        if !event_name.is_empty() {
            playback_event(lua, ctx, &sound_id, event_name, args)?;
        }
    }
    animation_poses::step(lua, ctx)?;
    animation_evaluation::callbacks(lua,ctx,None,elapsed)?;
    animation_fetch::step(lua)?;
    Ok(())
}

// Bound event replay independently of elapsed time. A long frame must not
// terminate an animation just because a script subscribed to its markers.
fn advance_plain_clip(
    lua: &Lua, t: &mut TrackState, clip: &animation_clip::Clip, length: f64,
    delta: f64, forward: bool, watched: bool, work: &mut TimelineWork,
) -> mlua::Result<()> {
    let distance = if forward { length - t.position } else { t.position };
    let crossed = delta >= distance;
    let restart = if forward { 0. } else { length };
    let limit = if forward { length } else { 0. };
    let end = if !crossed {
        t.position + if forward { delta } else { -delta }
    } else if t.looped {
        let offset = (delta - distance).rem_euclid(length);
        if forward { offset } else { length - offset }
    } else {
        limit
    };
    if watched {
        let interest = super::signals::timeline_interest(lua, &t.world, &t.id);
        let wraps = if crossed && t.looped {
            (((delta - distance) / length).floor() as usize).saturating_add(1)
        } else {
            0
        };
        if interest.frames || (interest.loops && wraps > 0) {
            let mut from = t.position;
            let mut include = t.start_pending;
            // Preserve chronological order and the incoming boundary marker.
            for segment in 0..=wraps.min(MAX_EVENT_WRAPS) {
                if work.used >= 100_000 { break; }
                if interest.frames {
                    let to = if segment == wraps { end } else { limit };
                    for frame in crossed_frames(clip, from, to, forward, include) {
                        if work.used >= 100_000 { break; }
                        if let Err(e) = fire_animation_frame(lua, &t.world, t, frame, work) {
                            if work.used <= 100_000 { return Err(e); }
                            break;
                        }
                    }
                }
                if segment == wraps || segment == MAX_EVENT_WRAPS || work.used >= 100_000 { break; }
                if interest.loops {
                    work.used += 1;
                    playback_event(lua, &t.world, &t.id, "DidLoop", vec![])?;
                }
                from = restart;
                include = true;
            }
        }
    }
    t.position = end;
    t.start_pending = false;
    if crossed {
        if t.looped {
            t.wrapped = true;
        } else {
            t.finish(lua)?;
        }
    }
    Ok(())
}

/// Only an Animator in a WorldRoot that runs steps its tracks: in Workspace
/// (a WorldModel or a SurfaceGui's ViewportFrame there included) or in a
/// WorldModel in the DataModel, as in ReplicatedStorage or a ViewportFrame.
/// On one that is destroyed, under a model with no parent, in a WorldModel
/// with no parent, in ReplicatedStorage, Lighting or a ViewportFrame without
/// a WorldModel, Play, AdjustWeight and Stop set what they set and nothing
/// advances: WeightCurrent and TimePosition stay put, a stopped track stays
/// listed and does not end (real 0.751 client, 24 Dec 2026; a track moved
/// there while it plays freezes, and goes on once back in Workspace).
fn stepped(t: &TrackState) -> bool {
    super::instance_place::in_running_world(&t.world, &t.animator)
}

fn advance_tracks(
    lua: &Lua, ctx: &WorldRef, store: &Store, elapsed: f64, only: Option<&str>,
) -> mlua::Result<Vec<Rc<RefCell<TrackState>>>> {
    let clips = &store.animation_clips;
    let mut animation_work = TimelineWork::default();
    let mut ended_emotes = Vec::new();
    for track in &store.tracks {
        let mut t = track.borrow_mut();
        if only.is_some_and(|id| id != t.animator) {
            continue;
        }
        let watched = (t.playing || t.active || t.emote)
            && !super::signals::none_keyed(lua, &t.world, std::iter::once(t.id.as_str()));
        animation_work.matches.clear();
        let before = watched.then(|| TrackProperties::read(&t));
        macro_rules! finish_track {
            () => {
                if let Some(before) = before {
                    before.emit(lua, &t)?;
                }
                continue
            };
        }
        // The animator can leave its WorldRoot between frames, even while a
        // clip is loading or paused at speed zero. Do not advance its clock:
        // a script's track keeps what it was doing, unstepped (see stepped).
        // An engine emote ends with its Animator.
        if !stepped(&t) {
            if t.emote && !t.world.borrow().nodes.is_live(&t.animator) {
                t.destroyed = true;
                t.world.borrow().debris.forget_playback(lua, Rc::as_ptr(track) as usize);
                t.finish(lua)?;
                playback_event(lua, &t.world, &t.id, "Destroying", vec![])?;
                t.emote = false;
                ended_emotes.push(track.clone());
            }
            finish_track!();
        }
        if t.fade_duration > 0. && t.fade_elapsed < t.fade_duration {
            t.fade_elapsed = (t.fade_elapsed + elapsed).min(t.fade_duration);
            let a = t.fade_elapsed / t.fade_duration;
            t.weight = t.fade_from + (t.target_weight - t.fade_from) * a;
        }
        if !t.playing {
            if t.active && t.fade_elapsed >= t.fade_duration {
                t.finish(lua)?;
            }
            finish_track!();
        }
        let rate = t.speed * t.graph_source.as_ref().map_or(1., |source| {
            source.prepare_clock(t.position, t.parameters.as_deref());
            source.rate(t.parameters.as_deref(), clips)
        });
        if rate == 0. {
            finish_track!();
        }
        let Some(clip) = clips.get(t.timeline()) else {
            finish_track!();
        };
        let Some(length) = timeline_length(clip, t.graph_source.as_deref())
            .filter(|n| n.is_finite())
        else {
            finish_track!();
        };
        t.length = Some(length);
        if length <= 0. {
            t.finish(lua)?;
            finish_track!();
        }
        let mut remaining = elapsed * rate.abs();
        let forward = rate > 0.;
        if t.graph_source.is_none() && remaining.is_finite() {
            advance_plain_clip(lua, &mut t, clip, length, remaining, forward, watched, &mut animation_work)?;
            finish_track!();
        }
        // The graph stays active until stopped, even after its only input
        // has stopped advancing. Do not synthesize extra root loop events.
        let once = t.graph_source.as_ref().is_some_and(|g| g.single_once());
        if once {
            let distance = if forward { length - t.position } else { t.position };
            if distance <= 0. { finish_track!(); }
            remaining = remaining.min(distance);
        }
        let skippable = t.graph_source.as_ref().is_some_and(|g| g.can_skip_cycles());
        if !remaining.is_finite() || (!skippable && remaining / length > 256.) {
            t.finish(lua)?;
            finish_track!();
        }
        let interest = super::signals::timeline_interest(lua, &t.world, &t.id);
        let mut segments = 0;
        while t.playing {
            segments += 1;
            if segments > 1024 && !skippable {
                t.finish(lua)?;
                break;
            }
            let distance = if forward {
                length - t.position
            } else {
                t.position
            };
            let mut amount = remaining.min(distance.max(0.));
            if let Some(g)=&t.graph_source {
                amount = g.step_nodes(t.position,if forward {amount} else {-amount},t.parameters.as_deref(),clips).abs();
            }
            let end = t.position + if forward { amount } else { -amount };
            if interest.frames && segments <= 1024 && animation_work.used < 100_000 {
                let result = fire_animation_frames(
                    lua, ctx, &t, clip, clips, length, t.position, end, forward,
                    t.start_pending, &mut animation_work,
                );
                // As for plain clips, exhausting the shared event budget
                // must not stop this graph or any subsequent track.
                if result.is_err() && animation_work.used <= 100_000 {
                    t.finish(lua)?;
                    break;
                }
            }
            t.start_pending = false;
            t.position = end;
            remaining -= amount;
            // At an exact boundary, run a zero-time segment to start the
            // incoming input now, before the pose is sampled for this frame.
            let pending = t.graph_source.as_ref().is_some_and(|g| g.pending_selection());
            if amount < distance {
                if remaining > 0. || pending { continue; }
                break;
            }
            if once {
                t.position = if forward { length } else { 0. };
                break;
            }
            if !t.looped {
                t.position = if forward { length } else { 0. };
                t.finish(lua)?;
                break;
            }
            if interest.loops {
                playback_event(lua, ctx, &t.id, "DidLoop", vec![])?;
            }
            t.position = if forward { 0. } else { length };
            t.wrapped = true;
            if let Some(g) = &t.graph_source {
                g.offset.set(g.offset.get() + if forward { length } else { -length });
                // At a restart boundary, whole cycles leave the local pose
                // unchanged. Keep elapsed time for independent child clocks.
                let silent = !interest.loops && (!interest.frames || animation_work.used >= 100_000);
                if skippable && remaining >= length && (silent || segments >= 1024) {
                    let tail = remaining.rem_euclid(length);
                    let skipped = remaining - tail;
                    g.offset.set(g.offset.get() + if forward { skipped } else { -skipped });
                    remaining = tail;
                }
                t.start_pending = !g.independent();
            } else {
                t.start_pending = true;
            }
            if remaining <= 0. && !pending {
                // Synced inputs restart with the root. Deliver their incoming
                // boundary now, after DidLoop, even with no time left. Never
                // save it for a listener that connects on a later tick.
                if t.start_pending && interest.frames && segments < 1024 && animation_work.used < 100_000 {
                    continue;
                }
                t.start_pending = false;
                break;
            }
        }
        if let Some(before) = before {
            before.emit(lua, &t)?;
        }
    }
    Ok(ended_emotes)
}

#[cfg(test)]
#[path = "playback_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "sound_count_tests.rs"]
mod sound_count_tests;


// ---------------------------------------------------------------------------
// Server-played animation tracks.
//
// When a server Script plays an animation, Roblox replicates the track to the
// clients as Animator properties: `AnimationId<n>` (the asset id, -1 for a
// free slot), `AnimTrackPlayState<n>`, `AnimTrackWeight<n>` and
// `AnimTrackMetadata<n>`. A Roblox client turns each slot into an
// AnimationTrack that plays on the rig and is listed by
// GetPlayingAnimationTracks. Rove mirrors them the same way.

const REPLICATED_TRACK_PREFIX: &str = "replicated-track-";
const MAX_LOADED_TRACKS: usize = 16_384;
const REPLICATED_SYNC_INTERVAL: f64 = 0.1;
const REPLICATED_MAX_SLOTS: u32 = 32;
const REPLICATED_MAX_ANIMATORS: usize = 128;

struct ReplicatedSlot {
    asset: i64,
    track: Rc<RefCell<TrackState>>,
    playing: bool,
    speed: f64,
    weight: f64,
}

#[derive(Default)]
struct ReplicatedTracks {
    since_sync: f64,
    next_id: u64,
    slots: HashMap<(String, u32), ReplicatedSlot>,
}

fn replicated_field<'a>(value: &'a Option<Json>, outer: &str) -> Option<&'a Json> {
    value.as_ref().and_then(|v| v.get(outer))
}

fn sync_replicated_tracks(lua: &Lua, ctx: &WorldRef, elapsed: f64) -> mlua::Result<()> {
    {
        if lua.app_data_ref::<ReplicatedTracks>().is_none() {
            lua.set_app_data(ReplicatedTracks::default());
        }
        let mut state = lua.app_data_mut::<ReplicatedTracks>().expect("replicated tracks");
        state.since_sync += elapsed;
        if state.since_sync < REPLICATED_SYNC_INTERVAL {
            return Ok(());
        }
        state.since_sync = 0.;
    }
    let animators: Vec<String> = {
        let world = ctx.borrow();
        world
            .nodes
            .class_ids("Animator")
            .into_iter()
            .filter(|id| world.nodes.is_live(id))
            .take(REPLICATED_MAX_ANIMATORS)
            .collect()
    };
    let mut seen: HashSet<(String, u32)> = HashSet::new();
    // The network controls can skip other players' tracks (a performance
    // option); their slots then read as freed, so playing ones stop.
    let ignore_others = crate::net_inspector::ignores(crate::net_inspector::Ignore::OtherAnimation);
    for animator in &animators {
        if ignore_others && !animator_is_local_character(ctx, animator) {
            continue;
        }
        for slot in 0..REPLICATED_MAX_SLOTS {
            let Some(asset) = world::stored_property(ctx, animator, &format!("AnimationId{slot}")) else {
                // Slots are filled from 0 upwards; a missing one ends the list.
                break;
            };
            let asset = asset.as_i64().or_else(|| asset.as_f64().map(|f| f as i64)).unwrap_or(-1);
            if asset <= 0 {
                continue;
            }
            let play = world::stored_property(ctx, animator, &format!("AnimTrackPlayState{slot}"));
            let weight = world::stored_property(ctx, animator, &format!("AnimTrackWeight{slot}"));
            let meta = world::stored_property(ctx, animator, &format!("AnimTrackMetadata{slot}"));
            let play = replicated_field(&play, "anim_track_play_state");
            let weight = replicated_field(&weight, "anim_track_weight");
            let meta = replicated_field(&meta, "anim_track_metadata");
            let playing = play.and_then(|p| p.get("playing")).and_then(Json::as_bool).unwrap_or(false);
            let speed = play.and_then(|p| p.get("playback_speed")).and_then(Json::as_f64).unwrap_or(1.);
            let target = weight.and_then(|w| w.get("weight_target")).and_then(Json::as_f64).unwrap_or(1.);
            let fade = weight.and_then(|w| w.get("weighted_fade_time")).and_then(Json::as_f64).unwrap_or(0.);
            let looped = meta.and_then(|m| m.get("looped")).and_then(Json::as_bool);
            let priority = meta.and_then(|m| m.get("priority")).and_then(Json::as_i64);
            let key = (animator.clone(), slot);
            seen.insert(key.clone());
            sync_slot(lua, ctx, key, asset, playing, speed, target, fade, looped, priority)?;
        }
    }
    // Slots the server freed (or whose Animator went away) stop their track.
    let stale: Vec<ReplicatedSlot> = {
        let mut state = lua.app_data_mut::<ReplicatedTracks>().expect("replicated tracks");
        let keys: Vec<(String, u32)> = state.slots.keys().filter(|k| !seen.contains(*k)).cloned().collect();
        keys.into_iter().filter_map(|k| state.slots.remove(&k)).collect()
    };
    for slot in stale {
        if slot.playing {
            let handle = TrackHandle { state: slot.track.clone() };
            stop_track(lua, &handle, Some(0.1))?;
        }
        release_replicated_animation(lua, &slot.track)?;
    }
    Ok(())
}

/// The Animation this client made to load a replicated track is the engine's,
/// not the game's: once the server frees the slot, or the Animator is gone,
/// destroy it, so the session's destroyed-instance sweep can drop it when no
/// script holds it (on Roblox it is collected then). Each slot used to leave
/// one parentless Animation behind for good: hundreds a minute in a full
/// server, as characters respawn and change animations.
fn release_replicated_animation(lua: &Lua, track: &Rc<RefCell<TrackState>>) -> mlua::Result<()> {
    let (world, animation) = {
        let mut track = track.borrow_mut();
        track.retired = true;
        (track.world.clone(), track.animation.clone())
    };
    let unparented = world.borrow().nodes.live_parent(&animation).is_none()
        && world.borrow().nodes.class_name(&animation) == Some("Animation");
    if unparented {
        world::destroy_instance(lua, &world, &animation)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sync_slot(
    lua: &Lua,
    ctx: &WorldRef,
    key: (String, u32),
    asset: i64,
    playing: bool,
    speed: f64,
    weight: f64,
    fade: f64,
    looped: Option<bool>,
    priority: Option<i64>,
) -> mlua::Result<()> {
    let existing = {
        let state = lua.app_data_ref::<ReplicatedTracks>().expect("replicated tracks");
        state.slots.get(&key).map(|s| (s.asset, s.track.clone(), s.playing, s.speed, s.weight))
    };
    let (track, was_playing, old_speed, old_weight) = match existing {
        Some((old_asset, track, was_playing, old_speed, old_weight))
            if old_asset == asset && !track.borrow().destroyed => {
            (track, was_playing, old_speed, old_weight)
        }
        other => {
            // A new asset in this slot: the old track (if any) is done.
            if let Some((_, old, was_playing, _, _)) = other {
                if was_playing {
                    stop_track(lua, &TrackHandle { state: old.clone() }, Some(0.1))?;
                }
                release_replicated_animation(lua, &old)?;
            }
            let animation = world::create_instance(lua, ctx, "Animation", None)?;
            let Some(animation_id) = world::instance_id(&animation) else {
                return Ok(());
            };
            world::set_property(lua, ctx, &animation_id, "AnimationId", json!(format!("rbxassetid://{asset}")))?;
            let loaded = match animator_load(lua, ctx, &key.0, MultiValue::from_vec(vec![animation])) {
                Ok(v) => v,
                // An Animator outside the DataModel, or the track limit: skip
                // this slot until the next sync.
                Err(_) => return Ok(()),
            };
            let Some(Value::UserData(ud)) = loaded.into_iter().next() else {
                return Ok(());
            };
            let track = ud.borrow::<TrackHandle>()?.state.clone();
            let next = {
                let mut state = lua.app_data_mut::<ReplicatedTracks>().expect("replicated tracks");
                state.next_id += 1;
                state.next_id
            };
            track.borrow_mut().id = format!("{REPLICATED_TRACK_PREFIX}{next}");
            (track, false, f64::NAN, f64::NAN)
        }
    };
    {
        let mut t = track.borrow_mut();
        let before = TrackProperties::read(&t);
        if let Some(looped) = looped {
            t.looped = looped;
            t.loop_override = true;
        }
        if let Some(priority) = priority.and_then(|p| i32::try_from(p).ok()) {
            t.priority = priority;
            t.priority_override = true;
        }
        before.emit(lua, &t)?;
    }
    use mlua::ObjectLike as _;
    let handle = Value::UserData(track_userdata(lua, &track)?);
    let Value::UserData(ud) = &handle else { unreachable!() };
    if playing && !was_playing {
        ud.call_method::<()>("Play", (fade.max(0.), weight, speed))?;
    } else if !playing && was_playing {
        ud.call_method::<()>("Stop", fade.max(0.))?;
    } else if playing {
        if old_speed != speed {
            ud.call_method::<()>("AdjustSpeed", speed)?;
        }
        if old_weight != weight {
            ud.call_method::<()>("AdjustWeight", (weight, fade.max(0.)))?;
        }
    }
    let mut state = lua.app_data_mut::<ReplicatedTracks>().expect("replicated tracks");
    state.slots.insert(key, ReplicatedSlot { asset, track, playing, speed, weight });
    Ok(())
}
