//! Deterministic, local playback state for Tween, AnimationTrack, and Sound.
//!
//! This module never fetches assets or claims server acknowledgement.
//! Animation uses the established `animation_requests` / `animation_intents`
//! shapes. Sound resolves only VM-registered workspace bytes.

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
#[path = "animation_registration.rs"]
mod animation_registration;
#[path = "animation_fetch.rs"]
mod animation_fetch;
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
    id: String,
    target: String,
    world: WorldRef,
    goals: Vec<(String, Json)>,
    starts: Vec<(String, Json)>,
    info: TweenInfo,
    elapsed: f64,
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
    tweens: Vec<Rc<RefCell<TweenState>>>,
    sounds: Vec<SoundState>,
    tracks: Vec<Rc<RefCell<TrackState>>>,
    retired_signals: RetiredSignals,
    animation_requested: HashSet<String>,
    animation_errors: HashMap<String, String>,
    animation_clips: HashMap<String, Rc<animation_clip::Clip>>,
    animation_poses: animation_poses::State,
    animation_clip_bytes: usize,
    last_clip_sweep: f64,
    next_animation_intent: u64,
    next_tween_id: u64,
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
        match s.state {
            1 | 2 => true,
            4 | 5 => false,
            _ => Rc::strong_count(entry) > 1,
        }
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
impl UserData for TweenHandle {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        // Roblox (checked): typeof(tween) is "Instance" and tostring(tween) is
        // "Tween"; cleanup libraries (Trove/Maid) key off typeof == "Instance".
        f.add_meta_field("__type", "Instance");
        f.add_field_method_get("PlaybackState", |lua, this| {
            enum_value(lua, "PlaybackState", this.state.borrow().state)
        });
        f.add_field_method_get("Completed", |lua, this| {
            let s = this.state.borrow();
            super::signals::signal(lua, &s.world, &s.id, "Completed")
        });
        // A Roblox Tween is an Instance (Tween < TweenBase < Instance): scripts
        // read these and call Destroy/IsA on it (Steal An Egg: tween:Destroy()).
        f.add_field_method_get("ClassName", |_, _| Ok("Tween"));
        f.add_field_method_get("Name", |_, _| Ok("Tween"));
        f.add_field_method_get("Parent", |_, _| Ok(Value::Nil));
        f.add_field_method_get("Archivable", |_, _| Ok(true));
        f.add_field_method_get("Instance", |lua, this| {
            let s = this.state.borrow();
            if s.world.borrow().nodes.is_live(&s.target) {
                world::instance(lua, &s.world, &s.target)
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
        m.add_method("Play", |lua, this, ()| {
            if this.state.borrow().cancel_on_play {
                let mut s = this.state.borrow_mut();
                if s.state != 5 {
                    s.state = 5;
                    notify(lua, &mut s, 5)?;
                }
                return Ok(());
            }
            let (id, target, goals) = {
                let s = this.state.borrow();
                if s.state == 1 || s.state == 2 {
                    return Ok(());
                }
                (s.id.clone(), s.target.clone(), s.goals.clone())
            };
            {
                let mut store = lua
                    .app_data_mut::<Store>()
                    .ok_or_else(|| err("Tween playback store is unavailable"))?;
                for prior in &store.tweens {
                    let mut previous = prior.borrow_mut();
                    if previous.id != id
                        && previous.target == target
                        && (previous.state == 1 || previous.state == 2)
                        && previous
                            .goals
                            .iter()
                            .any(|(key, _)| goals.iter().any(|(goal, _)| goal == key))
                    {
                        previous.elapsed = 0.;
                        previous.last = 0.;
                        previous.starts = Vec::new();
                        previous.state = 5;
                        notify(lua, &mut previous, 5)?;
                    }
                }
                prune_tweens(&mut store.tweens);
                if !store.tweens.iter().any(|t| Rc::ptr_eq(t, &this.state)) {
                    store.tweens.push(this.state.clone());
                }
            }
            drain_retired_signals(lua);
            let mut s = this.state.borrow_mut();
            if s.state != 3 {
                s.elapsed = 0.;
                s.last_error = None;
                let mut starts = Vec::with_capacity(s.goals.len());
                for (key, goal) in &s.goals {
                    let start = full_cframe(world::get_property(&s.world, &s.target, key)?);
                    if !compatible(&start, goal) {
                        return Err(err("Tween target property changed type"));
                    }
                    starts.push((key.clone(), start));
                }
                s.starts = starts;
            }
            s.last = 0.;
            s.state = if s.elapsed < s.info.delay { 1 } else { 2 };
            Ok(())
        });
        // Roblox (checked): Destroy on a tween doesn't stop it; a later Play
        // still runs. It only locks the (already nil) Parent.
        m.add_meta_method(MetaMethod::ToString, |_, _, ()| Ok("Tween"));
        m.add_method("Destroy", |_, _, ()| Ok(()));
        m.add_method("IsA", |_, _, class: String| {
            Ok(matches!(class.as_str(), "Tween" | "TweenBase" | "Instance"))
        });
        m.add_method("GetFullName", |_, _, ()| Ok("Tween"));
        m.add_method("IsDescendantOf", |_, _, _: Value| Ok(false));
        m.add_method("FindFirstChild", |_, _, _: MultiValue| Ok(Value::Nil));
        m.add_method("GetChildren", |lua, _, ()| lua.create_table());
        m.add_method("Pause", |_, this, ()| {
            let mut s = this.state.borrow_mut();
            if s.state == 2 {
                s.state = 3;
                s.last = 0.;
            }
            Ok(())
        });
        m.add_method("Cancel", |lua, this, ()| {
            let cancelled = {
                let mut s = this.state.borrow_mut();
                if s.state != 0 && s.state != 5 {
                    s.elapsed = 0.;
                    s.last = 0.;
                    s.starts = Vec::new();
                    s.state = 5;
                    notify(lua, &mut s, 5)?;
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
        });
    }
}
fn notify(lua: &Lua, s: &mut TweenState, state: i32) -> mlua::Result<()> {
    if lua.app_data_ref::<super::signals::SignalHubRef>().is_none() {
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
            super::enums::catalog_items(kind)
                .and_then(|items| items.into_iter().find(|(_, v)| *v == value))
                .map(|(name, value)| json!({"$enum": {"type": kind, "name": name, "value": value}}))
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
        // Received CFrames (properties and attributes) can carry a compact
        // rotation id or packed quaternion; tween between full matrices.
        let goal = full_cframe(values::to_json(lua, &value)?);
        let start = full_cframe(world::get_property(ctx, &target, &key)?);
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
        prune_tweens(&mut store.tweens);
        // Roblox has no cap on live tweens (checked: 3,000 playing plus 5,000
        // created on one server, no error), so neither does Rove.
        store.next_tween_id = store.next_tween_id.wrapping_add(1).max(1);
        let tween_id = format!("local-tween-{}", store.next_tween_id);
        let retired = Rc::downgrade(&store.retired_signals);
        let state = Rc::new(RefCell::new(TweenState {
            id: tween_id,
            target,
            world: ctx.clone(),
            goals: values,
            starts: Vec::new(),
            info,
            elapsed: 0.,
            state: 0,
            last: 0.,
            last_error: None,
            cancel_on_play,
            retired,
        }));
        store.tweens.push(state.clone());
        state
    };
    drain_retired_signals(lua);
    Ok(MultiValue::from_vec(vec![Value::UserData(
        lua.create_userdata(TweenHandle { state })?,
    )]))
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
fn full_cframe(value: Json) -> Json {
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
fn compatible(a: &Json, b: &Json) -> bool {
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
    let items = super::enums::catalog_items(kind)?;
    let (low, high) = (from.min(to), from.max(to));
    let passed = items.into_iter().filter(|(_, v)| (low..=high).contains(&(*v as i64)));
    let (name, value) = if to >= from {
        passed.filter(|(_, v)| *v as f64 <= at).max_by_key(|(_, v)| *v)?
    } else {
        passed.filter(|(_, v)| *v as f64 >= at).min_by_key(|(_, v)| *v)?
    };
    Some(json!({"type": kind, "name": name, "value": value}))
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
fn tween_value(_lua: &Lua, a: &Json, b: &Json, t: f64) -> mlua::Result<Json> {
    if !t.is_finite() {
        return Err(err("Tween alpha must be finite"));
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

fn ease(style: i32, direction: i32, x: f64) -> f64 {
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

struct SoundState {
    world_key: usize,
    world: std::rc::Weak<RefCell<world::World>>,
    id: String,
    asset: String,
    attempted: bool,
    position: f64,
    requested_position: f64,
    duration: Option<f64>,
    playing: bool,
    loaded: bool,
    looped: bool,
    speed: f64,
    volume: f64,
    loops: u64,
    pending: Option<Receiver<Option<f64>>>,
    pending_action: Option<String>,
}
#[derive(Clone)]
struct TrackState {
    id: String,
    name: String,
    world: WorldRef,
    animator: String,
    animation: String,
    reference: String,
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
    priority: i32,
    priority_override: bool,
    loop_override: bool,
}

fn prune_sounds(sounds: &mut Vec<SoundState>, reclaim_idle: bool) {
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
        if reclaim_idle
            && !s.playing
            && s.pending.is_none()
            && s.pending_action.is_none()
            && s.position == 0.
            && s.requested_position == 0.
            && !s.attempted
        {
            return false;
        }
        true
    });
    shrink_vec(sounds);
}

fn prune_tracks(tracks: &mut Vec<Rc<RefCell<TrackState>>>) {
    tracks.retain(|track| {
        let Ok(t) = track.try_borrow() else {
            return true;
        };
        if t.id.is_empty() {
            return false;
        }
        if t.playing || t.active || Rc::strong_count(track) > 1 {
            return true;
        }
        if let Ok(world) = t.world.try_borrow() {
            if world.nodes.contains_key(&t.animator) && !world.nodes.is_live(&t.animator) {
                return false;
            }
        }
        true
    });
    shrink_vec(tracks);
}

fn sound_state(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<usize> {
    let wk = world_key(ctx);
    let mut store = ensure_store(lua);
    if let Some(index) = store
        .sounds
        .iter()
        .position(|s| s.world_key == wk && s.id == id)
    {
        return Ok(index);
    }
    if store.sounds.len() >= 512 {
        prune_sounds(&mut store.sounds, false);
    }
    if store.sounds.len() >= 512 {
        prune_sounds(&mut store.sounds, true);
    }
    if store.sounds.len() >= 512 {
        return Err(err("local sound limit exceeded"));
    }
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
    store.sounds.push(SoundState {
        world_key: wk,
        world: Rc::downgrade(ctx),
        id: id.into(),
        asset,
        attempted: false,
        position,
        requested_position: position,
        duration,
        playing,
        loaded,
        looped,
        speed,
        volume,
        loops: 0,
        pending: None,
        pending_action: None,
    });
    let index = store.sounds.len() - 1;
    Ok(index)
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
fn queue_audio_decode(bytes: Vec<u8>) -> Option<Receiver<Option<f64>>> {
    const MAX_COUNT: usize = 16;
    const MAX_BYTES: usize = 128 * 1024 * 1024;
    static QUEUE: OnceLock<Mutex<(usize, usize)>> = OnceLock::new();
    let len = bytes.len();
    if len < 12 || len > 100 * 1024 * 1024 {
        return None;
    }
    let counter = QUEUE.get_or_init(|| Mutex::new((0, 0)));
    {
        let mut state = counter.lock().ok()?;
        if state.0 >= MAX_COUNT || len > MAX_BYTES.saturating_sub(state.1) {
            return None;
        }
        state.0 += 1;
        state.1 += len;
    }
    let (send, receive) = mpsc::channel();
    let counter_ref = counter;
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
        return None;
    }
    Some(receive)
}
fn sync_sound_feedback(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    playing: Option<bool>,
    position: Option<f64>,
) -> mlua::Result<()> {
    if !ctx.borrow().nodes.is_live(id) {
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
            let (wk, weak_world, looped, speed, volume) =
                (s.world_key, s.world.clone(), s.looped, s.speed, s.volume);
            *s = SoundState {
                world_key: wk,
                world: weak_world,
                id: id.into(),
                asset: uri.clone(),
                attempted: false,
                position: 0.,
                requested_position: 0.,
                duration: None,
                playing: false,
                loaded: false,
                looped,
                speed,
                volume,
                loops: 0,
                pending: None,
                pending_action: None,
            };
        }
        if s.attempted {
            return Ok(s.loaded);
        }
        s.attempted = true;
        if s.loaded && s.duration.is_some() {
            return Ok(true);
        }
    }
    if !uri.starts_with("rbxasset://workspace/") {
        return Ok(false);
    }
    let Some(bytes) = super::source_helpers::resolve_workspace_asset(lua, &uri) else {
        return Ok(false);
    };
    let Some(pending) = queue_audio_decode(bytes) else {
        return Ok(false);
    };
    ensure_store(lua).sounds[index].pending = Some(pending);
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
    if !args.is_empty() {
        return Err(err(format!("{action} takes no arguments")));
    }
    // Play/Pause/Resume/Stop on a destroyed Sound do nothing in Roblox.
    if !ctx.borrow().nodes.is_live(id) {
        return Ok(MultiValue::new());
    }
    let index = sound_state(lua, ctx, id)?;
    if action == "Play" || action == "Resume" {
        let _ = sound_load(lua, ctx, id, index)?;
    }
    let (fire_signal, asset, playing_update, pos_update) = {
        let mut store = ensure_store(lua);
        let sound = &mut store.sounds[index];
        let prev_playing = sound.playing;
        let prev_pos = sound.position;
        let signal = match action {
            "Play" => {
                sound.position = sound.requested_position;
                sound.requested_position = 0.;
                sound.loops = 0;
                if !sound.loaded && sound.pending.is_some() {
                    sound.playing = false;
                    sound.pending_action = Some("Play".to_owned());
                    None
                } else {
                    sound.pending_action = None;
                    sound.playing = true;
                    Some("Played")
                }
            }
            "Resume" => {
                if !sound.loaded && sound.pending.is_some() {
                    sound.playing = false;
                    sound.pending_action = Some("Resume".to_owned());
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
                sound.position = 0.;
                sound.requested_position = 0.;
                sound.loops = 0;
                sound.pending_action = None;
                Some("Stopped")
            }
        };
        let playing_update = (sound.playing != prev_playing).then_some(sound.playing);
        let pos_update = ((sound.position - prev_pos).abs() > f64::EPSILON).then_some(sound.position);
        (signal, sound.asset.clone(), playing_update, pos_update)
    };
    sync_sound_feedback(lua, ctx, id, playing_update, pos_update)?;
    if let Some(signal) = fire_signal {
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
    let wk = world_key(ctx);
    let existing = lua
        .app_data_ref::<Store>()
        .and_then(|store| store.sounds.iter().position(|s| s.world_key == wk && s.id == id));
    if existing.is_none() {
        let is_workspace_asset = world::get_property(ctx, id, "SoundId")
            .ok()
            .and_then(|v| v.as_str().map(|s| s.starts_with("rbxasset://workspace/")))
            .unwrap_or(false);
        if !is_workspace_asset {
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
    let store = ensure_store(lua);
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
            "IsLoaded" | "TimeLength" | "IsPlaying" | "isPlaying" | "IsPaused"
        )
    {
        return Err(err("Sound playback property is read-only"));
    }
    if !world::is_a(ctx, id, "Sound")
        || !matches!(
            key,
            "SoundId" | "TimePosition" | "PlaybackSpeed" | "Volume" | "Playing" | "Looped"
        )
    {
        return Ok(false);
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
            if let Some(s) = store.sounds.iter_mut().find(|s| s.world_key == wk && s.id == id) {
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
                    "SoundId" => {
                        s.asset = checked.as_str().unwrap_or_default().to_owned();
                        s.position = 0.;
                        s.requested_position = 0.;
                        s.duration = None;
                        s.loaded = false;
                        s.attempted = false;
                        s.playing = false;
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
        was_playing = s.playing;
        match key {
            "SoundId" => {
                let new = match &value {
                    Value::String(v) => {
                        if v.as_bytes().contains(&0) {
                            return Err(err("SoundId must not contain NUL"));
                        }
                        v.to_str()?.to_string()
                    }
                    _ => return Err(err("SoundId must be a string")),
                };
                if new.len() > 16384 {
                    return Err(err("SoundId is too long"));
                }
                s.position = 0.;
                s.requested_position = 0.;
                s.duration = None;
                s.loaded = false;
                s.asset = new.clone();
                s.attempted = false;
                s.playing = false;
                s.loops = 0;
                s.pending = None;
                s.pending_action = None;
                drop(store);
                world::set_property(lua, ctx, id, key, json!(new))?;
                if was_playing {
                    sync_sound_feedback(lua, ctx, id, Some(false), Some(0.))?;
                }
                return Ok(true);
            }
            "TimePosition" => {
                let n = number_value(&value)?;
                if !(0.0..=86400.0).contains(&n) {
                    return Err(err("TimePosition must be between 0 and 86400 seconds"));
                }
                s.position = n;
                s.requested_position = n;
            }
            "PlaybackSpeed" => {
                let n = number_value(&value)? as f32 as f64;
                if !n.is_finite() || !(0.0..=1000.0).contains(&n) {
                    return Err(err("PlaybackSpeed must be finite and between 0 and 1000"));
                }
                s.speed = n;
            }
            "Volume" => {
                let n = number_value(&value)? as f32 as f64;
                if !n.is_finite() || !(0.0..=10.0).contains(&n) {
                    return Err(err("Volume must be finite and between 0 and 10"));
                }
                s.volume = n;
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
        let j = values::to_json(lua, &value)?;
        world::set_property(lua, ctx, id, key, j)?;
        return Ok(true);
    }
    let j = values::to_json(lua, &value)?;
    world::set_property(lua, ctx, id, key, j)?;
    Ok(true)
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
        "TimePosition" => {
            let n = number_value(value)?;
            if !(0.0..=86400.0).contains(&n) {
                return Err(err("TimePosition must be between 0 and 86400 seconds"));
            }
            json!(n)
        }
        "PlaybackSpeed" => {
            let n = number_value(value)? as f32 as f64;
            if !n.is_finite() || !(0.0..=1000.0).contains(&n) {
                return Err(err("PlaybackSpeed must be finite and between 0 and 1000"));
            }
            json!(n)
        }
        "Volume" => {
            let n = number_value(value)? as f32 as f64;
            if !n.is_finite() || !(0.0..=10.0).contains(&n) {
                return Err(err("Volume must be finite and between 0 and 10"));
            }
            json!(n)
        }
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
sound_setter_adapter!(set_sound_time_position, "TimePosition");
sound_setter_adapter!(set_sound_speed, "PlaybackSpeed");
sound_setter_adapter!(set_sound_volume, "Volume");
sound_setter_adapter!(set_sound_playing, "Playing");
sound_setter_adapter!(set_sound_looped, "Looped");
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
fn fire_animation_frames(
    lua: &Lua,
    ctx: &WorldRef,
    t: &TrackState,
    clip: &animation_clip::Clip,
    from: f64,
    to: f64,
    forward: bool,
    include_start: bool,
    work: &mut usize,
) -> mlua::Result<()> {
    let frames = clip.keyframes();
    let ordered: Box<dyn Iterator<Item = &animation_clip::KeyframeMeta> + '_> = if forward {
        Box::new(frames.iter())
    } else {
        Box::new(frames.iter().rev())
    };
    for frame in ordered {
        let at = frame.time;
        let crossed = if forward {
            (at > from || (include_start && at == from)) && at <= to
        } else {
            (at < from || (include_start && at == from)) && at >= to
        };
        if !crossed {
            continue;
        }
        *work += 1;
        if *work > 100_000 {
            return Err(err("animation timeline event budget exceeded"));
        }
        if let Some(name) = frame.name.as_deref() {
            if name != "Keyframe" {
                playback_event(
                    lua,
                    ctx,
                    &t.id,
                    "KeyframeReached",
                    vec![Value::String(lua.create_string(name)?)],
                )?;
            }
        }
        {
            for marker in frame.markers() {
                *work += 1;
                if *work > 100_000 {
                    return Err(err("animation timeline event budget exceeded"));
                }
                if let (Some(name), Some(value)) = (
                    marker.get("name").and_then(Json::as_str),
                    marker.get("value").and_then(Json::as_str),
                ) {
                    playback_event(
                        lua,
                        ctx,
                        &t.id,
                        &format!("marker:{name}"),
                        vec![Value::String(lua.create_string(value)?)],
                    )?;
                }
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
fn track_attributes(lua: &Lua, ud: &AnyUserData) -> mlua::Result<mlua::Table> {
    if let Some(t) = ud.named_user_value::<Option<mlua::Table>>("attributes")? {
        return Ok(t);
    }
    let t = lua.create_table()?;
    ud.set_named_user_value("attributes", &t)?;
    Ok(t)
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
    t.playing = false;
    t.active = was_playing && fade > 0.;
    t.fade_from = t.weight;
    t.target_weight = 0.;
    t.fade_duration = fade;
    t.fade_elapsed = 0.;
    if t.fade_duration == 0. {
        t.weight = 0.;
    }
    let snapshot = t.clone();
    drop(t);
    if was_playing {
        queue_animation_intent(lua, &snapshot, "Stop", json!({"fade_time":fade}))?;
        animation_replication::send(&snapshot, CombinedUpdate::stop(&snapshot, fade))?;
        playback_event(lua, &snapshot.world, &snapshot.id, "Stopped", vec![])?;
    }
    if was_playing && fade == 0. {
        playback_event(lua, &snapshot.world, &snapshot.id, "Ended", vec![])?;
    }
    Ok(())
}

impl UserData for TrackHandle {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        // AnimationTrack is an Instance in Roblox: typeof says "Instance".
        f.add_meta_field("__type", "Instance");
        f.add_field_method_get("Name", |_, s| Ok(s.state.borrow().name.clone()));
        f.add_field_method_set("Name", |_, s, name: String| {
            s.state.borrow_mut().name = name;
            Ok(())
        });
        f.add_field_method_get("ClassName", |_, _| Ok("AnimationTrack"));
        f.add_field_method_get("Parent", |_, _| Ok(Value::Nil));
        f.add_field_method_get("Archivable", |_, _| Ok(true));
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
                animation_replication::send(&snapshot, CombinedUpdate::priority(&snapshot, n))?;
            }
            Ok(())
        });
        f.add_field_method_get("Looped", |_, s| Ok(s.state.borrow().looped));
        f.add_field_method_set("Looped", |lua, s, value: bool| {
            let mut t = s.state.borrow_mut();
            // Roblox sends the first explicit assignment even when it matches.
            let changed = !t.loop_override || t.looped != value;
            t.looped = value;
            t.loop_override = true;
            let snapshot = t.clone();
            drop(t);
            queue_animation_intent(lua, &snapshot, "Looped", json!({"looped":value}))?;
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
        m.add_method(
            "Play",
            |lua, s, (fade, weight, speed): (Option<f64>, Option<f64>, Option<f64>)| {
                let mut t = s.state.borrow_mut();
                // Like Roblox, a track whose asset failed to load does not
                // throw on Play: it warns once and stays stopped, so a single
                // bad asset can't kill the character's Animate script.
                let failure = lua
                    .app_data_ref::<Store>()
                    .and_then(|store| store.animation_errors.get(&t.reference).cloned());
                if let Some(failure) = failure {
                    let world = t.world.clone();
                    let reference = t.reference.clone();
                    drop(t);
                    super::source_helpers::engine_warning(
                        lua,
                        &world,
                        &format!("Failed to load animation with sanitized ID {reference}: {failure}"),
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
                t.playing = true;
                t.active = true;
                t.position = 0.;
                t.start_pending = true;
                t.weight = 0.;
                t.fade_from = t.weight;
                t.target_weight = weight;
                t.fade_duration = fade;
                t.fade_elapsed = 0.;
                t.speed = speed;
                if t.fade_duration == 0. {
                    t.weight = t.target_weight;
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
            },
        );
        // AnimationTrack is an Instance: Animate destroys the tracks it
        // replaces. Destroying stops the track at once.
        m.add_method("Destroy", |lua, s, ()| stop_track(lua, s, Some(0.)));
        m.add_method("Stop", |lua, s, fade: Option<f64>| stop_track(lua, s, fade));
        // The Instance side of AnimationTrack. A track has no parent and no
        // children; attributes live on the (cached, unique) userdata itself.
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
        m.add_method("GetTags", |lua, _, ()| lua.create_table());
        m.add_method("HasTag", |_, _, _: MultiValue| Ok(false));
        m.add_method("GetFullName", |_, s, ()| Ok(s.state.borrow().name.clone()));
        m.add_method("IsDescendantOf", |_, _, _: MultiValue| Ok(false));
        m.add_method("IsAncestorOf", |_, _, _: MultiValue| Ok(false));
        m.add_method("ClearAllChildren", |_, _, ()| Ok(()));
        m.add_method("Destroy", |lua, s, ()| stop_track(lua, s, Some(0.)));
        m.add_function("GetAttribute", |lua, (ud, key): (AnyUserData, String)| {
            track_attributes(lua, &ud)?.raw_get::<Value>(key)
        });
        m.add_function("SetAttribute", |lua, (ud, key, value): (AnyUserData, String, Value)| {
            track_attributes(lua, &ud)?.raw_set(key, value)
        });
        m.add_function("GetAttributes", |lua, ud: AnyUserData| {
            let out = lua.create_table()?;
            for pair in track_attributes(lua, &ud)?.pairs::<Value, Value>() {
                let (k, v) = pair?;
                out.raw_set(k, v)?;
            }
            Ok(out)
        });
        m.add_method("AdjustSpeed", |lua, s, speed: f64| {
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
                animation_replication::send(&snapshot, CombinedUpdate::speed(&snapshot, speed))?;
            }
            Ok(())
        });
        m.add_method(
            "AdjustWeight",
            |lua, s, (weight, fade): (f64, Option<f64>)| {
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
                t.fade_from = t.weight;
                t.target_weight = weight;
                t.fade_duration = fade;
                t.fade_elapsed = 0.;
                if t.fade_duration == 0. {
                    t.weight = t.target_weight;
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
            },
        );
        m.add_method("GetMarkerReachedSignal", |lua, s, name: String| {
            if name.len() > 1024 {
                return Err(err("marker name too long"));
            }
            let t = s.state.borrow();
            super::signals::signal(lua, &t.world, &t.id, &format!("marker:{name}"))
        });
        m.add_method("GetTimeOfKeyframe", |lua, s, name: String| {
            let t = s.state.borrow();
            let store = lua
                .app_data_ref::<Store>()
                .ok_or_else(|| err("animation store is unavailable"))?;
            let clip = store
                .animation_clips
                .get(&t.reference)
                .ok_or_else(|| err("animation is not loaded"))?;
            clip.keyframes()
                .iter()
                .find(|f| f.name.as_deref() == Some(name.as_str()))
                .map(|f| f.time)
                .ok_or_else(|| err("keyframe not found"))
        });
    }
}
fn request_animation(store: &mut Store, ctx: &WorldRef, reference: &str) -> mlua::Result<()> {
    if store.animation_requested.contains(reference) { return Ok(()); }
    // Roblox has no cap on animations loading at once (Brookhaven preloads
    // hundreds): the bounds here only protect memory, and a request that does
    // not fit is left for a later call rather than failing the script.
    if store.animation_requested.len() >= 4096 { return Ok(()); }
    if ctx.borrow().effects.get("animation_requests").and_then(Json::as_array).map_or(0, Vec::len) >= 1024 {
        return Ok(());
    }
    store.animation_requested.insert(reference.to_owned());
    world::emit(ctx, "animation_requests", json!({"reference":reference}));
    Ok(())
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
    // Roblox only requires the Animator to be in the DataModel (Animate
    // preloads animations before the character is parented to Workspace).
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
    if !in_game {
        return Err(err("LoadAnimation requires the Animator object to be a descendant of the game object"));
    }
    let animator = animator_for(lua, ctx, id, true)?;
    let reference = animation_content_reference(ctx, &animation)?;
    let mut store = ensure_store(lua);
    prune_tracks(&mut store.tracks);
    // Roblox puts no limit on loading tracks (300 on one Animator load without a
    // warning on a live server, 2 Dec 2026); its 256 cap is on tracks playing at
    // once. This only bounds memory against a runaway loop.
    if store.tracks.len() >= MAX_LOADED_TRACKS {
        return Err(err("animation track limit exceeded"));
    }
    let clip = store.animation_clips.get(&reference).cloned();
    if !reference.is_empty() {
        request_animation(&mut store, ctx, &reference)?;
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
        id: track_id,
        name,
        world: ctx.clone(),
        animator,
        animation,
        reference: reference.clone(),
        position: 0.,
        length: clip
            .as_ref()
            .and_then(|clip| clip.get("length").and_then(Json::as_f64)),
        playing: false,
        active: false,
        looped: clip
            .as_ref()
            .and_then(|clip| clip.get("looped").and_then(Json::as_bool))
            .unwrap_or(false),
        speed: 1.,
        weight: 0.,
        fade_from: 0.,
        target_weight: 0.,
        fade_elapsed: 0.,
        fade_duration: 0.,
        start_pending: false,
        priority: clip
            .as_ref()
            .and_then(|clip| {
                clip.get("priority")
                    .and_then(Json::as_i64)
                    .and_then(|n| i32::try_from(n).ok())
            })
            .unwrap_or(1000),
        priority_override: false,
        loop_override: false,
    }));
    store.tracks.push(state.clone());
    drop(store);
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
        if animator.as_deref() == Some(t.animator.as_str()) && t.reference == reference {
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
    complete_animation_entries(lua, entries, false)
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
    let failure = match complete_animation_entries(lua, std::slice::from_ref(response), true) {
        Ok(()) => response.get("error").and_then(Json::as_str),
        Err(_) => {
            complete_animation_entries(lua, &[json!({"reference":reference,"error":"animation_clip_rejected"})], true)?;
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
            if let Some(clip) = store.animation_clips.get(&t.reference) {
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
fn complete_animation_entries(lua: &Lua, entries: &[Json], loaded: bool) -> mlua::Result<()> {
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
            validated.push((
                reference,
                Some(Rc::new(animation_clip::Clip::compile_loaded(clip, loaded)?)),
                String::new(),
            ));
        }
    }
    let ctx = lua.app_data_ref::<Store>().and_then(|store| {
        store
            .tracks
            .first()
            .map(|track| track.borrow().world.clone())
    });
    let mut store = ensure_store(lua);
    for (reference, clip, failure) in validated {
        if let Some(clip) = clip {
            for track in &store.tracks {
                let mut t = track.borrow_mut();
                if t.reference == reference {
                    t.length = clip.get("length").and_then(Json::as_f64);
                    if !t.loop_override {
                        t.looped = clip.get("looped").and_then(Json::as_bool).unwrap_or(false);
                    }
                    if !t.priority_override {
                        t.priority = clip
                            .get("priority")
                            .and_then(Json::as_i64)
                            .and_then(|n| i32::try_from(n).ok())
                            .unwrap_or(t.priority);
                    }
                    t.position = t.position.min(t.length.unwrap_or(t.position));
                }
            }
            store.animation_clips.insert(reference, clip);
        } else {
            store.animation_errors.insert(reference.clone(), failure);
            for track in &store.tracks {
                let mut t = track.borrow_mut();
                if t.reference == reference {
                    if t.playing {
                        t.playing = false;
                        t.active = false;
                        if let Some(ctx) = &ctx {
                            playback_event(lua, ctx, &t.id, "Stopped", vec![])?;
                        }
                    }
                }
            }
        }
    }
    // Charge the original bytes, including poses now stored as compact channels.
    store.animation_clip_bytes += total;
    Ok(())
}

fn ensure_store(lua: &Lua) -> mlua::AppDataRefMut<'_, Store> {
    if lua.app_data_ref::<Store>().is_none() {
        lua.set_app_data(Store::default());
    }
    lua.app_data_mut::<Store>()
        .expect("playback store installed")
}

/// VideoFrame:Play and :Pause set Playing (Roblox, checked: with or without
/// a Video and a parent; Changed fires only when the value changes). Rove
/// decodes no video, so TimePosition stays where it is and Played/Paused,
/// which Roblox fires once a video has loaded, do not fire.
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
        ("Volume", get_sound_volume),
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
        ("TimePosition", set_sound_time_position),
        ("PlaybackSpeed", set_sound_speed),
        ("Volume", set_sound_volume),
        ("Playing", set_sound_playing),
        ("Looped", set_sound_looped),
    ] {
        world::register_setter(ctx, key, setter);
    }
    for key in ["IsLoaded", "TimeLength", "IsPlaying", "isPlaying", "IsPaused"] {
        world::register_keyed_setter(ctx, key, set_sound_readonly);
    }
    for class in ["Animator", "Humanoid", "AnimationController"] {
        world::register_method(ctx, class, "LoadAnimation", animator_load);
        world::register_method(ctx, class, "GetPlayingAnimationTracks", animator_playing);
        world::register_method(ctx, class, "GetTrackByAnimationId", animator_find_track);
    }
    world::register_getter(ctx, "AnimationPlayed", animation_played_getter);
    animation_registration::install(ctx);
    animation_fetch::install(ctx);
    ensure_store(lua);
    Ok(())
}

/// Advance local engine timelines by a deterministic host-frame delta.
/// (cache hits, rebuilds) of playing Animators' rigs so far in this process.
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
    let mut store = ensure_store(lua);
    store.clock += elapsed;
    for state in &store.tweens {
        let mut s = state.borrow_mut();
        if s.state != 1 && s.state != 2 {
            continue;
        }
        // This host-frame delta is already bounded by the native frame pump;
        // retain sub-frame time until a full 1/60 second can be applied.
        s.last += elapsed;
        if s.last < 1. / 60. {
            continue;
        }
        s.elapsed += std::mem::take(&mut s.last);
        let d = s.info.time;
        let travel = d * if s.info.reverses { 2. } else { 1. };
        let cycle = s.info.delay + travel;
        let done = s.info.repeats >= 0
            && (cycle == 0. || s.elapsed >= cycle * (s.info.repeats as f64 + 1.));
        if !done && cycle > 0. && s.elapsed % cycle < s.info.delay {
            s.state = 1;
            continue;
        }
        s.state = 2;
        let phase = if cycle > 0. { s.elapsed % cycle } else { 0. };
        let progress = (phase - s.info.delay).max(0.);
        let alpha = if done {
            if s.info.reverses {
                0.
            } else {
                1.
            }
        } else if d == 0. {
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
        let alpha = if done {
            alpha
        } else {
            ease(s.info.style, s.info.direction, alpha)
        };
        let applied = (|| -> mlua::Result<()> {
            for ((key, goal), (_, start)) in s.goals.iter().zip(&s.starts) {
                let v = tween_value(lua, start, goal, alpha)?;
                if world::get_property(ctx, &s.target, key).is_ok_and(|old| old == v) {
                    continue;
                }
                let value = values::from_json(lua, &v)?;
                world::set_property(lua, ctx, &s.target, key, values::to_json(lua, &value)?)?;
            }
            Ok(())
        })();
        if let Err(error) = applied {
            s.last_error = Some(error.to_string());
            s.starts = Vec::new();
            s.state = 5;
            notify(lua, &mut s, 5)?;
            continue;
        }
        if done {
            s.starts = Vec::new();
            s.state = 4;
            notify(lua, &mut s, 4)?;
        }
    }
    let wk = world_key(ctx);
    let mut sound_events: Vec<(String, &'static str, Vec<Value>, Option<bool>, Option<f64>, Option<f64>)> =
        Vec::new();
    for sound in &mut store.sounds {
        if sound.world_key != wk {
            continue;
        }
        if !ctx.borrow().nodes.is_live(&sound.id) {
            sound.id = String::new();
            sound.asset = String::new();
            sound.pending = None;
            sound.pending_action = None;
            continue;
        }
        let decoded = sound.pending.as_ref().map(|rx| rx.try_recv());
        let mut waiting_decode = false;
        match decoded {
            Some(Ok(Some(duration))) => {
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
                        if action == "Play" { "Played" } else { "Resumed" },
                        vec![Value::String(lua.create_string(&sound.asset)?)],
                        Some(true),
                        None,
                        None,
                    ));
                }
            }
            Some(Ok(None)) | Some(Err(mpsc::TryRecvError::Disconnected)) => {
                sound.pending = None;
                sound.loaded = false;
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
        if waiting_decode || !sound.playing {
            continue;
        }
        if elapsed <= 0. || sound.speed <= 0. {
            continue;
        }
        let prev_pos = sound.position;
        sound.position = (sound.position + elapsed * sound.speed).min(86400. * 1024.);
        if let Some(duration) = sound.duration {
            if duration <= 0. {
                sound.position = 0.;
                sound.requested_position = 0.;
                sound.playing = false;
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
            if sound.position >= duration {
                if sound.looped {
                    let count = (sound.position / duration).floor().max(1.) as u64;
                    sound.loops = sound.loops.saturating_add(count);
                    sound.position %= duration;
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
                    sound.position = 0.;
                    sound.requested_position = 0.;
                    sound.playing = false;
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
    let clips = &store.animation_clips;
    let mut animation_work = 0usize;
    for track in &store.tracks {
        let mut t = track.borrow_mut();
        if t.fade_duration > 0. {
            t.fade_elapsed = (t.fade_elapsed + elapsed).min(t.fade_duration);
            let a = t.fade_elapsed / t.fade_duration;
            t.weight = t.fade_from + (t.target_weight - t.fade_from) * a;
        }
        if !t.playing {
            if t.active && t.fade_elapsed >= t.fade_duration {
                t.active = false;
                t.weight = 0.;
                playback_event(lua, ctx, &t.id, "Ended", vec![])?;
            }
            continue;
        }
        if t.speed == 0. {
            continue;
        }
        let Some(clip) = clips.get(&t.reference) else {
            continue;
        };
        let Some(length) = clip
            .get("length")
            .and_then(Json::as_f64)
            .filter(|n| n.is_finite())
        else {
            continue;
        };
        t.length = Some(length);
        if length <= 0. {
            t.playing = false;
            t.active = false;
            playback_event(lua, ctx, &t.id, "Stopped", vec![])?;
            playback_event(lua, ctx, &t.id, "Ended", vec![])?;
            continue;
        }
        let mut remaining = elapsed * t.speed.abs();
        let forward = t.speed > 0.;
        if !remaining.is_finite() || remaining / length > 256. {
            t.playing = false;
            t.active = false;
            t.weight = 0.;
            t.target_weight = 0.;
            playback_event(lua, ctx, &t.id, "Stopped", vec![])?;
            playback_event(lua, ctx, &t.id, "Ended", vec![])?;
            continue;
        }
        while t.playing {
            let distance = if forward {
                length - t.position
            } else {
                t.position
            };
            let amount = remaining.min(distance.max(0.));
            let end = t.position + if forward { amount } else { -amount };
            if fire_animation_frames(
                lua,
                ctx,
                &t,
                clip,
                t.position,
                end,
                forward,
                t.start_pending,
                &mut animation_work,
            )
            .is_err()
            {
                t.playing = false;
                t.active = false;
                t.weight = 0.;
                t.target_weight = 0.;
                playback_event(lua, ctx, &t.id, "Stopped", vec![])?;
                playback_event(lua, ctx, &t.id, "Ended", vec![])?;
                break;
            }
            t.start_pending = false;
            t.position = end;
            remaining -= amount;
            if amount < distance {
                break;
            }
            if !t.looped {
                t.playing = false;
                t.active = false;
                t.position = if forward { length } else { 0. };
                t.weight = 0.;
                t.target_weight = 0.;
                playback_event(lua, ctx, &t.id, "Stopped", vec![])?;
                playback_event(lua, ctx, &t.id, "Ended", vec![])?;
                break;
            }
            playback_event(lua, ctx, &t.id, "DidLoop", vec![])?;
            t.position = if forward { 0. } else { length };
            t.start_pending = true;
            if remaining <= 0. {
                break;
            }
        }
    }
    // Missing local asset bytes remain unloaded; known clips run their actual
    // keyframe/marker timelines and audio advances only when duration is known.
    prune_tweens(&mut store.tweens);
    prune_sounds(&mut store.sounds, false);
    prune_tracks(&mut store.tracks);
    sweep_clips(&mut store);
    drop(store);
    drain_retired_signals(lua);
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
    animation_fetch::step(lua)?;
    Ok(())
}

#[cfg(test)]
#[path = "playback_tests.rs"]
mod tests;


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
        Some((old_asset, track, was_playing, old_speed, old_weight)) if old_asset == asset => {
            (track, was_playing, old_speed, old_weight)
        }
        other => {
            // A new asset in this slot: the old track (if any) is done.
            if let Some((_, old, was_playing, _, _)) = other {
                if was_playing {
                    stop_track(lua, &TrackHandle { state: old }, Some(0.1))?;
                }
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
        if let Some(looped) = looped {
            t.looped = looped;
            t.loop_override = true;
        }
        if let Some(priority) = priority.and_then(|p| i32::try_from(p).ok()) {
            t.priority = priority;
            t.priority_override = true;
        }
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
