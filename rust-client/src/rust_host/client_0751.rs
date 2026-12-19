// Diagnostic / self-test harness: several helpers and record fields here are
// scaffolding that isn't wired into the normal client path.
#![allow(dead_code)]

use super::{
    pathfinding::{self, AgentParameters, NavigationWaypoint},
    values,
    world::{self, WorldRef},
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use mlua::{Function, Lua, MultiValue, ObjectLike, Value};
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Default)]
struct State {
    place_settings: BTreeMap<String, bool>,
    hit_touch_mode: Option<i32>,
    plugin_settings: BTreeMap<String, Json>,
    navigation_configs: BTreeSet<String>,
    followers: BTreeMap<String, Follower>,
    tests: BTreeMap<String, Json>,
    suites: BTreeMap<String, TestSuiteState>,
    test_cases: BTreeMap<String, TestCaseState>,
    active_test: Option<String>,
    last_run: Vec<String>,
    runners: BTreeMap<String, Json>,
    previews: BTreeMap<i32, PreviewState>,
    next_preview: i32,
    next_platform_request: u64,
    platform_serializations: BTreeMap<u64, PendingSerialization>,
    platform_requests: BTreeMap<u64, PendingPlatform>,
    screenshots: BTreeMap<i64, ScreenshotRequest>,
    next_screenshot: i64,
}

struct PreviewState {
    instance_id: String,
    meshes: Json,
    bake: Option<super::wrap_preview::PublishSkinning>,
    loaded: Option<(crate::render_assets::DecodedMesh, crate::render_assets::DecodedMesh)>,
    deformed: Option<crate::render_assets::DecodedMesh>,
    pending: Option<PreviewMeshLoad>,
    load_error: Option<String>,
}

struct PreviewMeshLoad {
    receiver: std::sync::mpsc::Receiver<Result<(crate::render_assets::DecodedMesh, crate::render_assets::DecodedMesh), String>>,
    deadline: Instant,
}

struct ScreenshotRequest {
    additional_info: String,
    dispatched_at: Option<Instant>,
}

#[derive(Clone)]
struct Follower {
    agent: AgentParameters,
    allowed: BTreeSet<String>,
    costs: BTreeMap<String, f64>,
    destination: Option<[f64; 3]>,
    arrival_radius: f64,
    position: Option<[f64; 3]>,
    waypoints: Vec<NavigationWaypoint>,
    index: usize,
    auto_generate: bool,
}

impl Default for Follower {
    fn default() -> Self {
        Self {
            agent: AgentParameters::default(),
            allowed: BTreeSet::new(),
            costs: BTreeMap::new(),
            destination: None,
            arrival_radius: 0.0,
            position: None,
            waypoints: Vec::new(),
            index: 0,
            auto_generate: true,
        }
    }
}

struct PendingSerialization {
    thread: mlua::Thread,
    job: mlua::Thread,
    account: std::sync::Arc<std::sync::Mutex<crate::allocation::RobloxSession>>,
    request: Option<crate::platform_content::PlatformContentRequest>,
    path: String,
    deadline: Instant,
}

struct PendingPlatform {
    thread: mlua::Thread,
    receiver: std::sync::mpsc::Receiver<Result<String, String>>,
    deadline: Instant,
}

#[derive(Clone)]
struct TestSuiteState {
    name: String,
    timeout_sec: f64,
    tests: Vec<String>,
    tags: Vec<String>,
}

#[derive(Clone)]
struct TestCaseState {
    instance_id: String,
    result_instance_id: Option<String>,
    suite_name: String,
    test_name: String,
    callback: Function,
    timeout_sec: f64,
    tags: Vec<String>,
    status: String,
    failures: Vec<Json>,
    passed_checks: i64,
    failed_checks: i64,
    skip_reason: String,
    uncaught_error: String,
    duration: f64,
}

fn state(lua: &Lua) -> mlua::AppDataRef<'_, Rc<RefCell<State>>> {
    if let Some(state) = lua.app_data_ref::<Rc<RefCell<State>>>() {
        return state;
    }
    let state = Rc::new(RefCell::new(State::default()));
    lua.set_app_data(state.clone());
    lua.app_data_ref::<Rc<RefCell<State>>>()
        .expect("state was installed")
}

fn expect_class(ctx: &WorldRef, id: &str, class: &str, method: &str) -> mlua::Result<()> {
    if ctx.borrow().nodes.class_name(id) == Some(class) {
        Ok(())
    } else {
        Err(mlua::Error::RuntimeError(format!(
            "{method} requires {class}"
        )))
    }
}

fn one_string(args: &MultiValue, method: &str) -> mlua::Result<String> {
    match args.front() {
        Some(Value::String(value)) => Ok(value.to_str()?.to_owned()),
        _ => Err(mlua::Error::RuntimeError(format!(
            "{method} expects one string argument"
        ))),
    }
}

fn one_bool(args: &MultiValue, method: &str) -> mlua::Result<bool> {
    match args.front() {
        Some(Value::Boolean(value)) => Ok(*value),
        _ => Err(mlua::Error::RuntimeError(format!(
            "{method} expects one boolean argument"
        ))),
    }
}

fn enum_value(lua: &Lua, kind: &str, name: &str, _value: i32) -> mlua::Result<Value> {
    super::enums::enum_item(lua, kind, name).map(Value::UserData)
}

fn enum_number(item: &Value) -> Option<i32> {
    match item {
        Value::UserData(item) => match item.get::<Value>("Value").ok()? {
            Value::Integer(value) => Some(value as i32),
            Value::Number(value) => Some(value as i32),
            _ => None,
        },
        Value::Integer(value) => Some(*value as i32),
        Value::Number(value) => Some(*value as i32),
        _ => None,
    }
}

fn vec3(lua: &Lua, value: &Value) -> mlua::Result<[f64; 3]> {
    let encoded = values::to_json(lua, value)?;
    let components = encoded["$vector3"]
        .as_array()
        .filter(|values| values.len() == 3)
        .cloned()
        .unwrap_or_default();
    let mut out = [0.0; 3];
    for (index, component) in components.iter().enumerate() {
        out[index] = component
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or_else(|| mlua::Error::RuntimeError("expected a finite Vector3".into()))?;
    }
    Ok(out)
}

fn lua_vec3(lua: &Lua, value: [f64; 3]) -> mlua::Result<Value> {
    values::from_json(lua, &json!({"$vector3": value}))
}

fn json_vec3(encoded: &Json) -> mlua::Result<[f64; 3]> {
    let components = encoded["$vector3"]
        .as_array()
        .filter(|values| values.len() == 3)
        .cloned()
        .unwrap_or_default();
    let mut out = [0.0; 3];
    for (index, component) in components.iter().enumerate() {
        out[index] = component
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or_else(|| mlua::Error::RuntimeError("expected a finite Vector3".into()))?;
    }
    Ok(out)
}

fn descendants(ctx: &WorldRef, root: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(id) = pending.pop() {
        result.push(id.clone());
        pending.extend(world::children(ctx, &id));
    }
    result
}

fn account_availability(
    lua: &Lua,
    _: &WorldRef,
    _: &str,
    _: MultiValue,
) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![enum_value(
        lua,
        "AccountLinkAvailability",
        "Available",
        0,
    )?]))
}

fn prompt_account_link(
    lua: &Lua,
    _: &WorldRef,
    _: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let url = one_string(&args, "PromptAccountLinkAsync")?;
    let valid = url::Url::parse(&url).ok().is_some_and(|url| {
        url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("authorize.roblox.com" | "apis.roblox.com")
            )
            && url.username().is_empty()
            && !url.path().is_empty()
    });
    let result = if valid {
        "ExternalFlowStarted"
    } else {
        "Failed"
    };
    Ok(MultiValue::from_vec(vec![enum_value(
        lua,
        "PromptAccountLinkResult",
        result,
        if valid { 0 } else { 5 },
    )?]))
}

fn set_use_2022_materials(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    expect_class(ctx, id, "MaterialService", "SetUse2022Materials")?;
    let enabled = one_bool(&args, "SetUse2022Materials")?;
    world::set_property(lua, ctx, id, "Use2022Materials", json!(enabled))?;
    Ok(MultiValue::new())
}

const FACS_FIELDS: &[&str] = &[
    "ChinRaiser",
    "ChinRaiserUpperLip",
    "Corrugator",
    "EyesLookDown",
    "EyesLookLeft",
    "EyesLookRight",
    "EyesLookUp",
    "FlatPucker",
    "Funneler",
    "JawDrop",
    "JawLeft",
    "JawRight",
    "LeftBrowLowerer",
    "LeftCheekPuff",
    "LeftCheekRaiser",
    "LeftDimpler",
    "LeftEyeClosed",
    "LeftEyeUpperLidRaiser",
    "LeftInnerBrowRaiser",
    "LeftLipCornerDown",
    "LeftLipCornerPuller",
    "LeftLipStretcher",
    "LeftLowerLipDepressor",
    "LeftNoseWrinkler",
    "LeftOuterBrowRaiser",
    "LeftUpperLipRaiser",
    "LipPresser",
    "LipsTogether",
    "LowerLipSuck",
    "MouthLeft",
    "MouthRight",
    "Pucker",
    "RightBrowLowerer",
    "RightCheekPuff",
    "RightCheekRaiser",
    "RightDimpler",
    "RightEyeClosed",
    "RightEyeUpperLidRaiser",
    "RightInnerBrowRaiser",
    "RightLipCornerDown",
    "RightLipCornerPuller",
    "RightLipStretcher",
    "RightLowerLipDepressor",
    "RightNoseWrinkler",
    "RightOuterBrowRaiser",
    "RightUpperLipRaiser",
    "TongueDown",
    "TongueOut",
    "TongueUp",
    "UpperLipSuck",
];

fn get_static_facial_pose(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    _: MultiValue,
) -> mlua::Result<MultiValue> {
    expect_class(ctx, id, "FaceControls", "GetStaticFacialPose")?;
    Ok(MultiValue::from_vec(vec![world::clone_instance(
        lua, ctx, id,
    )?]))
}

fn set_static_facial_pose(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    expect_class(ctx, id, "FaceControls", "SetStaticFacialPose")?;
    let pose = args.front().and_then(world::instance_id).ok_or_else(|| {
        mlua::Error::RuntimeError("SetStaticFacialPose expects a FaceControls instance".into())
    })?;
    expect_class(ctx, &pose, "FaceControls", "SetStaticFacialPose")?;
    for field in FACS_FIELDS {
        let value = world::stored_property(ctx, &pose, field).unwrap_or(json!(0.0));
        world::set_property(lua, ctx, id, field, value)?;
    }
    Ok(MultiValue::new())
}

fn vip_server_numeric_id(
    _: &Lua,
    ctx: &WorldRef,
    _: &str,
    _: MultiValue,
) -> mlua::Result<MultiValue> {
    let world = ctx.borrow();
    let id = world
        .snapshot
        .get("private_server")
        .and_then(|server| {
            server.get("numeric_id").and_then(Json::as_i64).or_else(|| {
                server
                    .get("id")
                    .and_then(Json::as_str)
                    .and_then(|id| id.parse::<i64>().ok())
            })
        })
        .unwrap_or(0);
    Ok(MultiValue::from_vec(vec![Value::Integer(id)]))
}

fn set_switch_to_game_held(
    lua: &Lua,
    _: &WorldRef,
    _: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let held = one_bool(&args, "SetSwitchToGameHeld")?;
    state(lua)
        .borrow_mut()
        .place_settings
        .insert("SwitchToGameHeld".into(), held);
    Ok(MultiValue::new())
}

fn slim_eligibility_problems(
    lua: &Lua,
    ctx: &WorldRef,
    _: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let model = args.front().and_then(world::instance_id).ok_or_else(|| {
        mlua::Error::RuntimeError("GetSlimEligibilityProblems expects a Model".into())
    })?;
    expect_class(ctx, &model, "Model", "GetSlimEligibilityProblems")?;
    let mut problems = Vec::new();
    let descendants = descendants(ctx, &model);
    if descendants
        .iter()
        .any(|id| ctx.borrow().nodes.class_name(id) == Some("Humanoid"))
    {
        problems.push(enum_value(
            lua,
            "SlimEligibilityProblemType",
            "HasHumanoid",
            2,
        )?);
    }
    if descendants.iter().any(|id| {
        world::get_property(ctx, id, "Anchored")
            .ok()
            .and_then(|v| v.as_bool())
            == Some(false)
    }) {
        problems.push(enum_value(
            lua,
            "SlimEligibilityProblemType",
            "PartNotAnchored",
            1,
        )?);
    }
    if descendants.iter().any(|id| {
        ctx.borrow().nodes.class_name(id) == Some("MeshPart")
            && world::get_property(ctx, id, "MeshId")
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default()
                .is_empty()
    }) {
        problems.push(enum_value(
            lua,
            "SlimEligibilityProblemType",
            "CsgMissingAssetId",
            3,
        )?);
    }
    if world::get_property(ctx, &model, "SlimEnabled")
        .ok()
        .and_then(|value| value.as_bool())
        == Some(true)
    {
        problems.push(enum_value(
            lua,
            "SlimEligibilityProblemType",
            "AncestorIsSlimEnabled",
            4,
        )?);
    }
    let array = lua.create_table()?;
    for (index, problem) in problems.into_iter().enumerate() {
        array.set(index + 1, problem)?;
    }
    Ok(MultiValue::from_vec(vec![Value::Table(array)]))
}

fn plugin_get_setting(
    lua: &Lua,
    _: &WorldRef,
    _: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let key = one_string(&args, "GetSettingAsync")?;
    let value = state(lua)
        .borrow()
        .plugin_settings
        .get(&key)
        .cloned()
        .unwrap_or(Json::Null);
    Ok(MultiValue::from_vec(vec![values::from_json(lua, &value)?]))
}

fn plugin_set_setting(
    lua: &Lua,
    _: &WorldRef,
    _: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let key = one_string(&args, "SetSettingAsync")?;
    let value = args
        .get(1)
        .map(|value| values::to_json(lua, value))
        .transpose()?
        .unwrap_or(Json::Null);
    state(lua).borrow_mut().plugin_settings.insert(key, value);
    Ok(MultiValue::new())
}

fn place_setting_get(
    lua: &Lua,
    _: &WorldRef,
    _: &str,
    method: &str,
    _: MultiValue,
) -> mlua::Result<MultiValue> {
    let enabled = state(lua)
        .borrow()
        .place_settings
        .get(method)
        .cloned()
        .unwrap_or(true);
    Ok(MultiValue::from_vec(vec![Value::Boolean(enabled)]))
}

fn place_setting_set(
    lua: &Lua,
    _: &WorldRef,
    _: &str,
    method: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let enabled = one_bool(&args, method)?;
    state(lua)
        .borrow_mut()
        .place_settings
        .insert(method.into(), enabled);
    Ok(MultiValue::new())
}

fn hit_touch_get(lua: &Lua, _: &WorldRef, _: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    let mode = state(lua).borrow().hit_touch_mode.unwrap_or(0);
    let name = match mode {
        1 => "UseCollider",
        2 => "UseHitbox",
        _ => "UseParts",
    };
    Ok(MultiValue::from_vec(vec![enum_value(
        lua,
        "AvatarSettingsHitAndTouchDetectionMode",
        name,
        mode,
    )?]))
}

fn hit_touch_set(lua: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let mode = args
        .front()
        .and_then(enum_number)
        .filter(|mode| (0..=2).contains(mode))
        .ok_or_else(|| {
            mlua::Error::RuntimeError(
                "SetHitAndTouchDetectionMode expects an AvatarSettingsHitAndTouchDetectionMode"
                    .into(),
            )
        })?;
    state(lua).borrow_mut().hit_touch_mode = Some(mode);
    Ok(MultiValue::new())
}

fn navigation_add(
    lua: &Lua,
    ctx: &WorldRef,
    _: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let configuration = args.front().and_then(world::instance_id).ok_or_else(|| {
        mlua::Error::RuntimeError(
            "AddNavigationMeshConfiguration expects a NavigationMeshConfiguration".into(),
        )
    })?;
    expect_class(
        ctx,
        &configuration,
        "NavigationMeshConfiguration",
        "AddNavigationMeshConfiguration",
    )?;
    state(lua)
        .borrow_mut()
        .navigation_configs
        .insert(configuration);
    Ok(MultiValue::new())
}

fn navigation_remove(
    lua: &Lua,
    _: &WorldRef,
    _: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let configuration = args.front().and_then(world::instance_id).ok_or_else(|| {
        mlua::Error::RuntimeError(
            "RemoveNavigationMeshConfiguration expects a NavigationMeshConfiguration".into(),
        )
    })?;
    state(lua)
        .borrow_mut()
        .navigation_configs
        .remove(&configuration);
    Ok(MultiValue::new())
}

fn create_path_follower(lua: &Lua, ctx: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let options = args.front().cloned();
    let agent = pathfinding::navigation_parameters(options.clone())?;
    let auto_generate = match options {
        Some(Value::Table(table)) => table.get::<Option<bool>>("AutoGenerateNavigation")?.unwrap_or(true),
        _ => true,
    };
    let instance = world::create_internal_instance(lua, ctx, "NavigationPathFollower", None)?;
    let id = world::instance_id(&instance).ok_or_else(|| mlua::Error::RuntimeError("path follower creation failed".into()))?;
    world::set_property(lua, ctx, &id, "AutoGenerateNavigation", Json::Bool(auto_generate))?;
    state(lua).borrow_mut().followers.insert(id.clone(), Follower { agent, auto_generate, ..Follower::default() });
    follower_status(lua, ctx, &id, 0)?;
    Ok(MultiValue::from_vec(vec![instance]))
}

fn follower_allow_all(lua: &Lua, _: &WorldRef, id: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    let state = state(lua);
    let mut state = state.borrow_mut();
    let follower = state.followers.entry(id.into()).or_default();
    follower.allowed = ["Walk", "Jump", "Climb", "Swim"].into_iter().map(str::to_owned).collect();
    pathfinding::navigation_allowed(&mut follower.agent, &follower.allowed);
    Ok(MultiValue::new())
}

fn follower_set_allowed(
    lua: &Lua,
    _: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let table = args
        .front()
        .and_then(|value| value.as_table())
        .ok_or_else(|| {
            mlua::Error::RuntimeError("SetAllowedTraversalTypes expects an array".into())
        })?;
    let mut allowed = BTreeSet::new();
    for value in table.sequence_values::<Value>() {
        allowed.insert(
            values::to_json(lua, &value?)?
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
    }
    let state = state(lua);
    let mut state = state.borrow_mut();
    let follower = state.followers.entry(id.into()).or_default();
    pathfinding::navigation_allowed(&mut follower.agent, &allowed);
    follower.allowed = allowed;
    Ok(MultiValue::new())
}

fn follower_set_costs(
    lua: &Lua,
    _: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let table = args
        .front()
        .and_then(|value| value.as_table())
        .ok_or_else(|| mlua::Error::RuntimeError("SetCosts expects a dictionary".into()))?;
    let mut costs = BTreeMap::new();
    for pair in table.pairs::<String, f64>() {
        let (key, value) = pair?;
        if value.is_finite() && value > 0.0 {
            costs.insert(key, value);
        }
    }
    let state = state(lua);
    let mut state = state.borrow_mut();
    let follower = state.followers.entry(id.into()).or_default();
    pathfinding::navigation_costs(&mut follower.agent, costs.clone());
    follower.costs = costs;
    Ok(MultiValue::new())
}

fn follower_status(lua: &Lua, ctx: &WorldRef, id: &str, status: i32) -> mlua::Result<()> {
    let (name, value) = match status {
        1 => ("Waiting", 1),
        2 => ("TraversingPath", 2),
        3 => ("TraversingLink", 3),
        4 => ("Arrived", 4),
        5 => ("Failed", 5),
        _ => ("Ready", 0),
    };
    let encoded = values::to_json(
        lua,
        &enum_value(lua, "NavigationPathFollowerStatus", name, value)?,
    )?;
    world::set_property(lua, ctx, id, "Status", encoded)
}

fn follower_set_destination(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let destination = args
        .front()
        .ok_or_else(|| mlua::Error::RuntimeError("SetDestination expects a Vector3".into()))
        .and_then(|value| vec3(lua, value))?;
    let arrival_radius = match args.get(1) {
        Some(Value::Integer(value)) if *value >= 0 => *value as f64,
        Some(Value::Number(value)) if value.is_finite() && *value >= 0.0 => *value,
        None | Some(Value::Nil) => 0.0,
        _ => return Err(mlua::Error::RuntimeError("arrivalRadius must be a nonnegative number".into())),
    };
    let state = state(lua);
    let mut state = state.borrow_mut();
    let follower = state.followers.entry(id.into()).or_default();
    follower.destination = Some(destination);
    follower.arrival_radius = arrival_radius;
    follower.waypoints.clear();
    follower.position = None;
    follower.index = 0;
    drop(state);
    follower_status(lua, ctx, id, 1)?;
    Ok(MultiValue::new())
}

fn follower_update(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let position = args.front().ok_or_else(|| mlua::Error::RuntimeError("Update expects a Vector3".into())).and_then(|value| vec3(lua, value))?;
    let state = state(lua);
    let (agent, destination, compute) = {
        let mut state = state.borrow_mut();
        let follower = state.followers.entry(id.into()).or_default();
        follower.position = Some(position);
        (
            follower.agent.clone(),
            follower.destination,
            follower.auto_generate && follower.destination.is_some() && follower.waypoints.is_empty(),
        )
    };
    let computed = compute.then(|| navigation_result(ctx, &agent, position, destination.unwrap()));
    let status = {
        let mut state = state.borrow_mut();
        let follower = state.followers.entry(id.into()).or_default();
        if let Some((path_status, waypoints)) = computed {
            if path_status == "Success" && !waypoints.is_empty() {
                follower.waypoints = waypoints;
                follower.index = usize::from(follower.waypoints.len() > 1);
            } else {
                follower.waypoints.clear();
                follower.index = 0;
            }
        }
        if follower.destination.is_none() {
            0
        } else if follower.waypoints.is_empty() {
            if follower.auto_generate { 5 } else { 1 }
        } else {
            let final_distance = follower.destination.map(|destination| distance(position, destination)).unwrap_or(f64::INFINITY);
            if final_distance <= follower.arrival_radius || follower.index >= follower.waypoints.len() {
                4
            } else {
                2
            }
        }
    };
    follower_status(lua, ctx, id, status)?;
    Ok(MultiValue::new())
}

fn distance(a: [f64; 3], b: [f64; 3]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn navigation_result(
    ctx: &WorldRef,
    agent: &AgentParameters,
    start: [f64; 3],
    finish: [f64; 3],
) -> (String, Vec<NavigationWaypoint>) {
    pathfinding::navigation_compute(ctx, agent, start, finish)
}

fn follower_next_position(
    lua: &Lua,
    _: &WorldRef,
    id: &str,
    _: MultiValue,
) -> mlua::Result<MultiValue> {
    let state = state(lua);
    let state = state.borrow();
    let Some(follower) = state.followers.get(id) else {
        return Ok(MultiValue::from_vec(vec![Value::Nil]));
    };
    let Some(waypoint) = follower.waypoints.get(follower.index) else {
        return Ok(MultiValue::from_vec(vec![Value::Nil]));
    };
    Ok(MultiValue::from_vec(vec![lua_vec3(lua, waypoint.position)?]))
}

fn follower_next_waypoint(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    _: MultiValue,
) -> mlua::Result<MultiValue> {
    let state = state(lua);
    let (waypoint, status) = {
        let mut state = state.borrow_mut();
        let Some(follower) = state.followers.get_mut(id) else {
            return Ok(MultiValue::from_vec(vec![Value::Nil]));
        };
        let Some(waypoint) = follower.waypoints.get(follower.index).cloned() else {
            return Ok(MultiValue::from_vec(vec![Value::Nil]));
        };
        follower.index = follower.index.saturating_add(1).min(follower.waypoints.len());
        (waypoint, if follower.index >= follower.waypoints.len() { 4 } else { 2 })
    };
    follower_status(lua, ctx, id, status)?;
    Ok(MultiValue::from_vec(vec![follower_waypoint_value(lua, &waypoint)?]))
}

fn follower_waypoint_value(lua: &Lua, waypoint: &NavigationWaypoint) -> mlua::Result<Value> {
    let table = lua.create_table()?;
    table.set("position", lua_vec3(lua, waypoint.position)?)?;
    table.set("action", enum_value(lua, "PathWaypointAction", &waypoint.action, if waypoint.action == "Jump" { 1 } else { 0 })?)?;
    table.set("label", waypoint.label.as_str())?;
    Ok(Value::Table(table))
}

fn follower_previous_waypoint(
    lua: &Lua,
    _: &WorldRef,
    id: &str,
    _: MultiValue,
) -> mlua::Result<MultiValue> {
    let state = state(lua);
    let waypoint = {
        let mut state = state.borrow_mut();
        let Some(follower) = state.followers.get_mut(id) else {
            return Ok(MultiValue::from_vec(vec![Value::Nil]));
        };
        if follower.index == 0 {
            return Ok(MultiValue::from_vec(vec![Value::Nil]));
        }
        follower.index -= 1;
        follower.waypoints.get(follower.index).cloned()
    };
    let Some(waypoint) = waypoint else {
        return Ok(MultiValue::from_vec(vec![Value::Nil]));
    };
    Ok(MultiValue::from_vec(vec![follower_waypoint_value(lua, &waypoint)?]))
}

fn follower_enter_link(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    _: MultiValue,
) -> mlua::Result<MultiValue> {
    let linked = state(lua).borrow().followers.get(id).is_some_and(|follower| {
        follower.waypoints.get(follower.index).is_some_and(|waypoint| waypoint.action == "Jump")
    });
    if linked {
        follower_status(lua, ctx, id, 3)?;
    }
    Ok(MultiValue::from_vec(vec![Value::Boolean(linked)]))
}

fn follower_exit_link(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    _: MultiValue,
) -> mlua::Result<MultiValue> {
    follower_status(lua, ctx, id, 2)?;
    Ok(MultiValue::new())
}

fn follower_reset(lua: &Lua, ctx: &WorldRef, id: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    let state = state(lua);
    let mut state = state.borrow_mut();
    if let Some(follower) = state.followers.get_mut(id) {
        follower.destination = None;
        follower.position = None;
        follower.waypoints.clear();
        follower.index = 0;
    }
    drop(state);
    follower_status(lua, ctx, id, 0)?;
    Ok(MultiValue::new())
}

fn register_runner(lua: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let name = one_string(&args, "RegisterRunner")?;
    let runner = args
        .get(1)
        .and_then(|value| value.as_table())
        .ok_or_else(|| {
            mlua::Error::RuntimeError("RegisterRunner expects a runner dictionary".into())
        })?;
    let runner = values::to_json(lua, &Value::Table(runner.clone()))?;
    state(lua).borrow_mut().runners.insert(name, runner);
    Ok(MultiValue::new())
}

fn test_timeout(options: Option<&mlua::Table>) -> mlua::Result<f64> {
    let seconds = options.map(|table| table.get::<Option<f64>>("TimeoutSec")).transpose()?.flatten().unwrap_or(10.0);
    if seconds.is_finite() && seconds > 0.0 && seconds <= 60.0 {
        Ok(seconds)
    } else {
        Err(mlua::Error::RuntimeError("TimeoutSec must be in (0, 60]".into()))
    }
}

fn test_tags(options: Option<&mlua::Table>) -> mlua::Result<Vec<String>> {
    options.map(|table| table.get::<Option<Vec<String>>>("Tags")).transpose()?.flatten().map_or(Ok(Vec::new()), |tags| {
        if tags.len() <= 64 && tags.iter().all(|tag| tag.len() <= 128) {
            Ok(tags)
        } else {
            Err(mlua::Error::RuntimeError("test tags exceed their bounds".into()))
        }
    })
}

fn new_test_suite(lua: &Lua, ctx: &WorldRef, name: String, timeout_sec: f64, tags: Vec<String>) -> mlua::Result<Value> {
    let instance = world::create_internal_instance(lua, ctx, "TestSuite", None)?;
    let id = world::instance_id(&instance).ok_or_else(|| mlua::Error::RuntimeError("suite creation failed".into()))?;
    world::set_property(lua, ctx, &id, "SuiteName", Json::String(name.clone()))?;
    world::set_property(lua, ctx, &id, "TimeoutSec", Json::from(timeout_sec))?;
    state(lua).borrow_mut().suites.insert(id.clone(), TestSuiteState { name, timeout_sec, tests: Vec::new(), tags });
    Ok(instance)
}

fn register_suite(lua: &Lua, ctx: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let name = one_string(&args, "RegisterSuite")?;
    let options = args.get(1).and_then(|value| value.as_table());
    let instance = new_test_suite(lua, ctx, name, test_timeout(options)?, test_tags(options)?)?;
    Ok(MultiValue::from_vec(vec![instance]))
}

fn register_test_case(
    lua: &Lua,
    ctx: &WorldRef,
    suite_id: Option<&str>,
    args: &MultiValue,
) -> mlua::Result<MultiValue> {
    let name = args.front().and_then(|value| value.as_string()).map(|value| value.to_str().map(|text| text.to_owned())).transpose()?
        .ok_or_else(|| mlua::Error::RuntimeError("RegisterTest expects a test name".into()))?;
    let callback = args.get(1).and_then(|value| value.as_function()).cloned()
        .ok_or_else(|| mlua::Error::RuntimeError("RegisterTest expects a callback".into()))?;
    let options = args.get(2).and_then(|value| value.as_table());
    let timeout_override = options.map(|table| table.get::<Option<f64>>("TimeoutSec")).transpose()?.flatten();
    let tags = test_tags(options)?;
    let requested_suite = options.and_then(|table| table.get::<Option<String>>("SuiteName").ok()).flatten();
    let suite_instance = if let Some(id) = suite_id {
        world::instance(lua, ctx, id)?
    } else if let Some(suite) = options.and_then(|table| table.get::<Option<Value>>("Suite").ok()).flatten() {
        suite
    } else {
        let state = state(lua);
        let existing = state.borrow().suites.iter().find(|(_, suite)| Some(&suite.name) == requested_suite.as_ref()).map(|(id, _)| id.clone());
        if let Some(id) = existing.or_else(|| requested_suite.is_none().then(|| state.borrow().suites.keys().next().cloned()).flatten()) {
            world::instance(lua, ctx, &id)?
        } else {
            new_test_suite(lua, ctx, requested_suite.unwrap_or_else(|| "Default".into()), if timeout_override.is_some() { test_timeout(options)? } else { 10.0 }, Vec::new())?
        }
    };
    let suite_instance_id = world::instance_id(&suite_instance).ok_or_else(|| mlua::Error::RuntimeError("RegisterTest requires a TestSuite".into()))?;
    let suite = state(lua).borrow().suites.get(&suite_instance_id).cloned()
        .ok_or_else(|| mlua::Error::RuntimeError("RegisterTest requires a registered TestSuite".into()))?;
    let timeout_sec = if timeout_override.is_some() { test_timeout(options)? } else { suite.timeout_sec };
    let mut test_id = format!("{}/{}", suite.name, name);
    let mut suffix = 2;
    while state(lua).borrow().test_cases.contains_key(&test_id) {
        test_id = format!("{}/{name}#{suffix}", suite.name);
        suffix += 1;
    }
    let instance = world::create_internal_instance(lua, ctx, "TestCase", None)?;
    let instance_id = world::instance_id(&instance).ok_or_else(|| mlua::Error::RuntimeError("test case creation failed".into()))?;
    for (key, value) in [
        ("SuiteName", Json::String(suite.name.clone())),
        ("TestName", Json::String(name.clone())),
        ("TestId", Json::String(test_id.clone())),
        ("TimeoutSec", Json::from(timeout_sec)),
    ] {
        world::set_property(lua, ctx, &instance_id, key, value)?;
    }
    let case = TestCaseState {
        instance_id: instance_id.clone(), result_instance_id: None, suite_name: suite.name, test_name: name,
        callback, timeout_sec, tags, status: "Pass".into(), failures: Vec::new(), passed_checks: 0,
        failed_checks: 0, skip_reason: String::new(), uncaught_error: String::new(), duration: 0.0,
    };
    let state = state(lua);
    let mut state = state.borrow_mut();
    state.test_cases.insert(test_id.clone(), case);
    state.suites.get_mut(&suite_instance_id).expect("registered suite").tests.push(test_id);
    Ok(MultiValue::from_vec(vec![instance]))
}

fn register_test_service(lua: &Lua, ctx: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    register_test_case(lua, ctx, None, &args)
}

fn register_test_suite(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    register_test_case(lua, ctx, Some(id), &args)
}

fn test_case_assert(lua: &Lua, _: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let condition = args.front().and_then(|value| value.as_boolean()).unwrap_or(false);
    let description = args.get(1).and_then(|value| value.as_string()).map(|value| value.to_str().map(|text| text.to_owned())).transpose()?.unwrap_or_else(|| "assertion failed".into());
    let state = state(lua);
    let mut state = state.borrow_mut();
    let case = state.test_cases.values_mut().find(|case| case.instance_id == id).ok_or_else(|| mlua::Error::RuntimeError("unknown TestCase".into()))?;
    if condition {
        case.passed_checks += 1;
    } else {
        case.failed_checks += 1;
        case.status = "Fail".into();
        case.failures.push(json!({"message":description,"matcher":"Assert","line":args.get(2).and_then(|value| value.as_integer()).unwrap_or(0)}));
    }
    Ok(MultiValue::new())
}

fn test_case_message(_: &Lua, ctx: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let message = args.front().and_then(|value| value.as_string()).map(|value| value.to_str().map(|text| text.to_owned())).transpose()?.unwrap_or_default();
    let mut world = ctx.borrow_mut();
    let output = world.effects.entry("test_output").or_insert_with(|| Json::Array(Vec::new()));
    output.as_array_mut().expect("test output array").push(Json::String(message));
    Ok(MultiValue::new())
}

fn test_case_tags(lua: &Lua, _: &WorldRef, id: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    let state = state(lua);
    let state = state.borrow();
    let tags = state.suites.get(id).map(|suite| suite.tags.clone())
        .or_else(|| state.test_cases.values().find(|case| case.instance_id == id).map(|case| case.tags.clone()))
        .or_else(|| state.test_cases.values().find(|case| case.result_instance_id.as_deref() == Some(id)).map(|case| case.tags.clone()))
        .unwrap_or_default();
    Ok(MultiValue::from_vec(vec![values::from_json(lua, &Json::from(tags))?]))
}

fn test_result_failures(lua: &Lua, _: &WorldRef, id: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    let failures = state(lua).borrow().test_cases.values().find(|case| case.result_instance_id.as_deref() == Some(id)).map(|case| case.failures.clone()).unwrap_or_default();
    Ok(MultiValue::from_vec(vec![values::from_json(lua, &Json::Array(failures))?]))
}

fn test_run_get_tests(lua: &Lua, ctx: &WorldRef, _: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    let result_ids = state(lua).borrow().last_run.clone();
    let results = lua.create_table_with_capacity(result_ids.len(), 0)?;
    for (index, id) in result_ids.into_iter().enumerate() {
        results.set(index + 1, world::instance(lua, ctx, &id)?)?;
    }
    Ok(MultiValue::from_vec(vec![Value::Table(results)]))
}

fn run_tests(lua: &Lua, ctx: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let filter = args.front().and_then(|value| value.as_table());
    let suite_filter = filter.and_then(|table| table.get::<Option<String>>("SuiteName").ok()).flatten();
    let test_filter = filter.and_then(|table| table.get::<Option<String>>("TestName").ok()).flatten();
    let case_ids = state(lua).borrow().test_cases.iter().filter(|(_, case)| {
        suite_filter.as_ref().is_none_or(|name| &case.suite_name == name)
            && test_filter.as_ref().is_none_or(|name| &case.test_name == name)
    }).map(|(id, _)| id.clone()).collect::<Vec<_>>();
    let started = Instant::now();
    let mut passed = 0;
    let mut failed = 0;
    let mut skipped = 0;
    let mut timed_out = 0;
    let mut result_ids = Vec::new();
    for test_id in case_ids {
        let case = state(lua).borrow().test_cases.get(&test_id).cloned().expect("registered test case");
        let result = world::create_internal_instance(lua, ctx, "TestResult", None)?;
        let result_id = world::instance_id(&result).ok_or_else(|| mlua::Error::RuntimeError("test result creation failed".into()))?;
        result_ids.push(result_id.clone());
        {
            let state = state(lua);
            let mut state = state.borrow_mut();
            state.active_test = Some(test_id.clone());
            let case = state.test_cases.get_mut(&test_id).expect("registered test case");
            case.result_instance_id = Some(result_id.clone());
            case.status = "Pass".into();
            case.failures.clear();
            case.passed_checks = 0;
            case.failed_checks = 0;
            case.uncaught_error.clear();
            case.skip_reason.clear();
        }
        let case_started = Instant::now();
        let outcome = super::scheduler::callback_with_timeout(
            lua,
            case.callback,
            MultiValue::from_vec(vec![world::instance(lua, ctx, &case.instance_id)?]),
            Duration::from_secs_f64(case.timeout_sec),
        );
        let elapsed = case_started.elapsed().as_secs_f64();
        let case = {
            let state = state(lua);
            let mut state = state.borrow_mut();
            state.active_test = None;
            let case = state.test_cases.get_mut(&test_id).expect("registered test case");
            case.duration = elapsed;
            match outcome {
                Ok(super::scheduler::TaskOutcome::Completed(_)) => {}
                Ok(super::scheduler::TaskOutcome::TimedOut(message)) => {
                    case.status = "TimedOut".into();
                    case.uncaught_error = message;
                }
                Ok(super::scheduler::TaskOutcome::Cancelled) => case.status = "Cancelled".into(),
                Ok(super::scheduler::TaskOutcome::Yielded(_)) => {}
                Ok(super::scheduler::TaskOutcome::Error(message)) | Err(mlua::Error::RuntimeError(message)) => {
                    case.status = "Fail".into();
                    case.uncaught_error = message;
                }
                Err(error) => {
                    case.status = "Fail".into();
                    case.uncaught_error = error.to_string();
                }
            }
            case.clone()
        };
        match case.status.as_str() {
            "Pass" => passed += 1,
            "Skipped" => skipped += 1,
            "TimedOut" => timed_out += 1,
            _ => failed += 1,
        }
        let status = values::to_json(lua, &enum_value(lua, "TestCaseStatus", &case.status, 0)?)?;
        for (key, value) in [
            ("SuiteName", Json::String(case.suite_name.clone())),
            ("TestName", Json::String(case.test_name.clone())),
            ("TestId", Json::String(test_id.clone())),
            ("Duration", Json::from(case.duration)),
            ("FailedChecks", Json::from(case.failed_checks)),
            ("PassedChecks", Json::from(case.passed_checks)),
            ("SkipReason", Json::String(case.skip_reason.clone())),
            ("UncaughtError", Json::String(case.uncaught_error.clone())),
            ("Status", status),
        ] {
            world::set_property(lua, ctx, &result_id, key, value)?;
        }
    }
    let total = result_ids.len() as i64;
    let status = if total == 0 { "NoTests" } else if failed + timed_out > 0 { "Fail" } else { "Pass" };
    let run = world::create_internal_instance(lua, ctx, "TestRunResult", None)?;
    let run_id = world::instance_id(&run).ok_or_else(|| mlua::Error::RuntimeError("test run creation failed".into()))?;
    for (key, value) in [
        ("Duration", Json::from(started.elapsed().as_secs_f64())),
        ("Failed", Json::from(failed)),
        ("Passed", Json::from(passed)),
        ("Skipped", Json::from(skipped)),
        ("TimedOut", Json::from(timed_out)),
        ("Total", Json::from(total)),
        ("Cancelled", Json::from(0)),
        ("Unsupported", Json::from(0)),
        ("Summary", Json::String(format!("{passed} passed, {failed} failed, {timed_out} timed out, {skipped} skipped"))),
        ("Status", values::to_json(lua, &enum_value(lua, "TestRunStatus", status, 0)?)?),
    ] {
        world::set_property(lua, ctx, &run_id, key, value)?;
    }
    state(lua).borrow_mut().last_run = result_ids;
    Ok(MultiValue::from_vec(vec![run]))
}

fn declare_test(lua: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let test = args
        .front()
        .and_then(|value| value.as_table())
        .ok_or_else(|| mlua::Error::RuntimeError("DeclareTest expects a test dictionary".into()))?;
    let test = values::to_json(lua, &Value::Table(test.clone()))?;
    let id = test
        .get("name")
        .and_then(Json::as_str)
        .unwrap_or("test")
        .to_owned();
    state(lua).borrow_mut().tests.insert(id.clone(), test);
    Ok(MultiValue::from_vec(vec![Value::String(
        lua.create_string(id)?,
    )]))
}

fn discovery_is_open(lua: &Lua, _: &WorldRef, _: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    let open = !state(lua).borrow().tests.is_empty();
    Ok(MultiValue::from_vec(vec![Value::Boolean(open)]))
}

fn discovery_report_error(
    lua: &Lua,
    _: &WorldRef,
    _: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let source = args
        .front()
        .and_then(world::instance_id)
        .unwrap_or_default();
    let message = args
        .get(1)
        .and_then(|value| value.as_string())
        .map(|value| {
            value
                .to_str()
                .map(|text| text.to_owned())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let id = format!("{source}:{message}");
    state(lua).borrow_mut().tests.insert(
        id.clone(),
        json!({"name":id,"status":"Failed","error":message}),
    );
    Ok(MultiValue::from_vec(vec![Value::String(
        lua.create_string(id)?,
    )]))
}

fn tests_get(lua: &Lua, _: &WorldRef, _: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    let state = state(lua);
    let array = lua.create_table()?;
    for (index, test) in state.borrow().tests.values().enumerate() {
        array.set(index + 1, values::from_json(lua, test)?)?;
    }
    Ok(MultiValue::from_vec(vec![Value::Table(array)]))
}

fn tests_result(lua: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let id = one_string(&args, "ReportResult")?;
    let result = args
        .get(1)
        .and_then(|value| value.as_table())
        .ok_or_else(|| {
            mlua::Error::RuntimeError("ReportResult expects a result dictionary".into())
        })?;
    let result = values::to_json(lua, &Value::Table(result.clone()))?;
    state(lua).borrow_mut().tests.insert(id, result);
    Ok(MultiValue::new())
}

fn tests_started(lua: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let id = one_string(&args, "ReportStarted")?;
    state(lua)
        .borrow_mut()
        .tests
        .insert(id.clone(), json!({"name":id,"status":"Running"}));
    Ok(MultiValue::new())
}

fn preview_meshes(_lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Json> {
    Ok(json!({
        "cage": world::get_property(ctx, id, "CageMeshContent")?,
        "reference": world::get_property(ctx, id, "ReferenceMeshContent")?,
        "hsr": world::get_property(ctx, id, "HSRContent")?,
        "bake": world::get_property(ctx, id, "HSRData")?,
    }))
}

fn preview_token(args: &MultiValue, method: &str) -> mlua::Result<i32> {
    args.front()
        .and_then(|value| match value {
            Value::Integer(value) => Some(*value as i32),
            Value::Number(value) => Some(*value as i32),
            _ => None,
        })
        .ok_or_else(|| mlua::Error::RuntimeError(format!("{method} expects a preview token")))
}

fn preview_begin(lua: &Lua, ctx: &WorldRef, id: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    expect_class(ctx, id, "WrapLayer", "BeginReferenceFaceBindingPreview")?;
    let meshes = preview_meshes(lua, ctx, id)?;
    let hsr = world::get_property(ctx, id, "HSRData")?;
    let bake = super::wrap_preview::binary_value(&hsr)
        .and_then(|bytes| super::wrap_preview::parse_publish_skinning(&bytes));
    let state = state(lua);
    let mut state = state.borrow_mut();
    state.previews.retain(|_, preview| preview.instance_id != id);
    state.next_preview = if state.next_preview == i32::MAX { 1 } else { state.next_preview + 1 };
    let token = state.next_preview;
    state.previews.insert(token, PreviewState { instance_id: id.to_owned(), meshes, bake, loaded: None, deformed: None, pending: None, load_error: None });
    Ok(MultiValue::from_vec(vec![Value::Integer(token.into())]))
}

fn preview_cancel(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    expect_class(ctx, id, "WrapLayer", "CancelReferenceFaceBindingPreview")?;
    let token = preview_token(&args, "CancelReferenceFaceBindingPreview")?;
    let state = state(lua);
    let mut state = state.borrow_mut();
    let cancelled = state.previews.get(&token).is_some_and(|preview| preview.instance_id == id)
        && state.previews.remove(&token).is_some();
    Ok(MultiValue::from_vec(vec![Value::Boolean(cancelled)]))
}

fn preview_reference(value: &Json, kind: &str) -> mlua::Result<String> {
    if let Some(reference) = value.as_str().filter(|reference| !reference.is_empty()) {
        return Ok(reference.to_owned());
    }
    let content = value.get("$content").and_then(Json::as_object)
        .filter(|content| content.get("source_type").and_then(Json::as_i64) == Some(1));
    let hex = content.and_then(|content| content.get("uri_hex")).and_then(Json::as_str)
        .ok_or_else(|| mlua::Error::RuntimeError(format!("WrapLayer requires a nonempty {kind} mesh")))?;
    if hex.len() % 2 != 0 {
        return Err(mlua::Error::RuntimeError(format!("WrapLayer {kind} mesh URI is invalid")));
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks_exact(2) {
        let pair = std::str::from_utf8(pair).map_err(mlua::Error::external)?;
        bytes.push(u8::from_str_radix(pair, 16).map_err(mlua::Error::external)?);
    }
    let reference = String::from_utf8(bytes).map_err(mlua::Error::external)?;
    if reference.is_empty() {
        return Err(mlua::Error::RuntimeError(format!("WrapLayer requires a nonempty {kind} mesh")));
    }
    Ok(reference)
}

pub(crate) fn preview_asset_token(value: Option<&Json>) -> Option<i32> {
    let token = value?.as_str()?.strip_prefix("rbxtemp://wrap-preview/")?;
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    token.parse().ok()
}

pub(crate) fn preview_asset(lua: &Lua, value: &Json) -> Option<Json> {
    let token = preview_asset_token(Some(value))?;
    state(lua).borrow().previews.get(&token)?.deformed.as_ref().map(|mesh| mesh.mesh_value())
}

fn preview_batch(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    expect_class(ctx, id, "WrapLayer", "PreviewReferenceFaceBindingBatch")?;
    let token = preview_token(&args, "PreviewReferenceFaceBindingBatch")?;
    let operations = args
        .get(1)
        .and_then(|value| value.as_table())
        .ok_or_else(|| mlua::Error::RuntimeError("PreviewReferenceFaceBindingBatch expects an operations array".into()))?;
    let valid_index = |value: Value| match value {
        Value::Integer(value) if (0..=u32::MAX as i64).contains(&value) => Some(value as u32),
        Value::Number(value) if value.is_finite() && value.fract() == 0.0 && (0.0..=u32::MAX as f64).contains(&value) => Some(value as u32),
        _ => None,
    };
    let mut parsed = Vec::new();
    let mut operation_count = 0usize;
    let mut vertex_count = 0usize;
    for (index, operation) in operations.sequence_values::<mlua::Table>().enumerate() {
        let operation = operation?;
        operation_count += 1;
        if operation_count > 4096 {
            return Err(mlua::Error::RuntimeError("PreviewReferenceFaceBindingBatch exceeds the operation limit".into()));
        }
        let vertices = operation.get::<mlua::Table>("VertexIndices")
            .map_err(|_| mlua::Error::RuntimeError(format!("operations[{}].VertexIndices must be an array", index + 1)))?;
        let mut operation_vertices = Vec::new();
        for vertex in vertices.sequence_values::<Value>() {
            let vertex = vertex?;
            let Some(vertex) = valid_index(vertex) else {
                return Err(mlua::Error::RuntimeError(format!("operations[{}].VertexIndices contains an invalid vertex", index + 1)));
            };
            operation_vertices.push(vertex);
        }
        vertex_count = vertex_count.checked_add(operation_vertices.len())
            .filter(|count| *count <= 1_000_000)
            .ok_or_else(|| mlua::Error::RuntimeError("PreviewReferenceFaceBindingBatch exceeds the vertex limit".into()))?;
        let Some(face) = valid_index(operation.get::<Value>("ReferenceFaceIndex")?) else {
            return Err(mlua::Error::RuntimeError(format!("operations[{}].ReferenceFaceIndex must be a nonnegative integer", index + 1)));
        };
        let weight = match operation.get::<Value>("Weight")? {
            Value::Integer(value) => value as f32,
            Value::Number(value) if value.is_finite() => value as f32,
            _ => return Err(mlua::Error::RuntimeError(format!("operations[{}].Weight must be finite", index + 1))),
        };
        parsed.push(super::wrap_preview::ReferenceOperation { vertices: operation_vertices, face, weight });
    }
    if operation_count == 0 {
        return Err(mlua::Error::RuntimeError("WrapLayer:PreviewReferenceFaceBindingBatch needs at least one operation".into()));
    }
    let meshes = preview_meshes(lua, ctx, id)?;
    let state = state(lua);
    let mut state = state.borrow_mut();
    let Some(preview) = state.previews.get_mut(&token).filter(|preview| preview.instance_id == id) else {
        return Err(mlua::Error::RuntimeError("WrapLayer:PreviewReferenceFaceBindingBatch was given a token that is not the open preview's".into()));
    };
    if preview.meshes != meshes {
        return Err(mlua::Error::RuntimeError("WrapLayer:PreviewReferenceFaceBindingBatch found the layer's meshes changed while it loaded them".into()));
    }
    if preview.bake.is_none() {
        return Err(mlua::Error::RuntimeError("WrapLayer:PreviewReferenceFaceBindingBatch found no publish-time skinning bake in the layer's HSR data".into()));
    }
    if let Some(error) = &preview.load_error {
        return Err(mlua::Error::RuntimeError(format!("WrapLayer:PreviewReferenceFaceBindingBatch {error}")));
    }
    if preview.loaded.is_some() {
        let (cage, reference) = preview.loaded.as_ref().expect("loaded preview meshes");
        let bake = preview.bake.as_mut().expect("validated preview bake");
        let deformed = super::wrap_preview::apply_operations(cage, reference, bake, &parsed)
            .map_err(|error| mlua::Error::RuntimeError(format!("WrapLayer:PreviewReferenceFaceBindingBatch {error}")))?;
        preview.deformed = Some(deformed);
        let parent = ctx.borrow().nodes.parent(id).flatten()
            .filter(|parent| ctx.borrow().nodes.class_name(parent) == Some("MeshPart"));
        if let Some(parent) = parent {
            world::set_property(lua, ctx, &parent, "MeshContent", Json::String(format!("rbxtemp://wrap-preview/{token}")))?;
        }
        return Ok(MultiValue::from_vec(vec![Value::Boolean(true)]));
    }
    if preview.pending.is_some() {
        return Ok(MultiValue::from_vec(vec![Value::Boolean(false)]));
    }
    let cage = preview_reference(&preview.meshes["cage"], "render")?;
    let reference = preview_reference(&preview.meshes["reference"], "reference")?;
    let backend = lua.app_data_ref::<std::sync::Arc<dyn crate::animation_assets::AnimationBackend>>()
        .ok_or_else(|| mlua::Error::RuntimeError("WrapLayer asset backend is unavailable".into()))?.clone();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new().name("wrap-preview-meshes".into()).spawn(move || {
        let result = (|| {
            let cage_bytes = backend.platform_mesh_bytes(&cage).map_err(|error| format!("could not load the render mesh: {error}"))?;
            let cage = crate::render_assets::decode_mesh(&cage_bytes).map_err(|error| format!("could not decode the render mesh: {error}"))?;
            let reference_bytes = backend.platform_mesh_bytes(&reference).map_err(|error| format!("could not load the reference mesh: {error}"))?;
            let reference = crate::render_assets::decode_mesh(&reference_bytes).map_err(|error| format!("could not decode the reference mesh: {error}"))?;
            Ok((cage, reference))
        })();
        let _ = sender.send(result);
    }).map_err(mlua::Error::external)?;
    preview.pending = Some(PreviewMeshLoad { receiver, deadline: Instant::now() + Duration::from_secs(30) });
    Ok(MultiValue::from_vec(vec![Value::Boolean(false)]))
}

fn export_gltf(lua: &Lua, ctx: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let instances = args
        .front()
        .and_then(|value| value.as_table())
        .ok_or_else(|| {
            mlua::Error::RuntimeError("Content export requires a nonempty instance array".into())
        })?;
    let format = args.get(1).and_then(enum_number).unwrap_or(0);
    if format != 0 {
        return Err(mlua::Error::RuntimeError(
            "This build supports only Enum.ContentExportFormat.Gltf".into(),
        ));
    }
    let mut parts = Vec::new();
    for instance in instances.sequence_values::<Value>() {
        let instance = instance?;
        let id = world::instance_id(&instance).ok_or_else(|| {
            mlua::Error::RuntimeError(
                "Content export instances must belong to the current DataModel".into(),
            )
        })?;
        if world::is_a(ctx, &id, "BasePart") {
            let size = json_vec3(&world::get_property(ctx, &id, "Size")?)?;
            let position = json_vec3(&world::get_property(ctx, &id, "Position")?)?;
            let name = world::get_property(ctx, &id, "Name")?
                .as_str()
                .unwrap_or("Part")
                .to_owned();
            parts.push((name, size, position));
        }
    }
    if parts.is_empty() {
        return Err(mlua::Error::RuntimeError(
            "Content export requires a nonempty instance array".into(),
        ));
    }
    let mut positions = Vec::new();
    let mut indices = Vec::new();
    let cube = [
        [-0.5, -0.5, -0.5],
        [0.5, -0.5, -0.5],
        [0.5, 0.5, -0.5],
        [-0.5, 0.5, -0.5],
        [-0.5, -0.5, 0.5],
        [0.5, -0.5, 0.5],
        [0.5, 0.5, 0.5],
        [-0.5, 0.5, 0.5],
    ];
    let triangles = [
        0, 1, 2, 0, 2, 3, 4, 6, 5, 4, 7, 6, 0, 4, 5, 0, 5, 1, 1, 5, 6, 1, 6, 2, 2, 6, 7, 2, 7, 3,
        3, 7, 4, 3, 4, 0,
    ];
    for (_, _size, _) in &parts {
        let base = positions.len() as u16;
        positions.extend_from_slice(&cube);
        indices.extend_from_slice(&triangles.map(|index| base + index));
    }
    let mut bytes = Vec::new();
    for position in positions
        .iter()
        .flat_map(|position| position.map(|component| component as f32))
    {
        bytes.extend_from_slice(&position.to_le_bytes());
    }
    for index in &indices {
        bytes.extend_from_slice(&index.to_le_bytes());
    }
    let nodes = parts
        .iter()
        .enumerate()
        .map(|(index, (name, size, position))| {
            json!({
                "name": name,
                "mesh": index,
                "scale": size,
                "translation": position,
            })
        })
        .collect::<Vec<_>>();
    let meshes = parts
        .iter()
        .map(|_| json!({"primitives":[{"attributes":{"POSITION":0},"indices":1,"mode":4}]}))
        .collect::<Vec<_>>();
    let document = json!({
        "asset": {"version":"2.0","generator":"Rove"},
        "scene": 0,
        "scenes": [{"nodes":(0..parts.len()).collect::<Vec<_>>() }],
        "nodes": nodes,
        "meshes": meshes,
        "buffers": [{"byteLength":bytes.len(),"uri":format!("data:application/octet-stream;base64,{}", STANDARD.encode(&bytes))}],
        "bufferViews": [
            {"buffer":0,"byteOffset":0,"byteLength":positions.len()*12,"target":34962},
            {"buffer":0,"byteOffset":positions.len()*12,"byteLength":indices.len()*2,"target":34963}
        ],
        "accessors": [
            {"bufferView":0,"componentType":5126,"count":positions.len(),"type":"VEC3"},
            {"bufferView":1,"componentType":5123,"count":indices.len(),"type":"SCALAR"}
        ]
    });
    let bytes = serde_json::to_vec(&document).map_err(mlua::Error::external)?;
    let result = lua.create_table()?;
    result.set("format", enum_value(lua, "ContentExportFormat", "Gltf", 0)?)?;
    result.set("buffer", Value::Buffer(lua.create_buffer(bytes)?))?;
    Ok(MultiValue::from_vec(vec![Value::Table(result)]))
}

fn model_serializer(lua: &Lua, object: Value, path: &str) -> mlua::Result<(Function, MultiValue)> {
    let save: Function = lua.globals().get("synsaveinstance")?;
    let options = lua.create_table()?;
    options.set("FilePath", path)?;
    options.set("Binary", true)?;
    options.set("ReadMe", false)?;
    options.set("Decompile", false)?;
    options.set("ShowStatus", false)?;
    Ok((save, MultiValue::from_vec(vec![object, Value::Table(options)])))
}

fn asset_id_uri(text: &str) -> Option<u64> {
    text.strip_prefix("rbxassetid://")?.parse::<u64>().ok().filter(|id| *id > 0)
}

fn update_target_id(lua: &Lua, value: &Value) -> mlua::Result<Option<u64>> {
    let text = match value {
        Value::String(text) => text.to_str()?.to_string(),
        _ => {
            let encoded = values::to_json(lua, value)?;
            let content = encoded.get("$content").and_then(Json::as_object)
                .filter(|content| content.get("source_type").and_then(Json::as_i64) == Some(1));
            let hex = content.and_then(|content| content.get("uri_hex")).and_then(Json::as_str)
                .ok_or_else(|| mlua::Error::RuntimeError("option 'UpdateTarget' must be a Content that holds an rbxassetid URI".into()))?;
            let mut bytes = Vec::new();
            for pair in hex.as_bytes().chunks_exact(2) {
                let pair = std::str::from_utf8(pair).map_err(mlua::Error::external)?;
                bytes.push(u8::from_str_radix(pair, 16).map_err(mlua::Error::external)?);
            }
            String::from_utf8(bytes).map_err(mlua::Error::external)?
        }
    };
    asset_id_uri(&text).ok_or_else(|| mlua::Error::RuntimeError("option 'UpdateTarget' must name a positive asset ID".into())).map(Some)
}

fn create_platform_content(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if ctx.borrow().nodes.class_name(id) != Some("AssetService") {
        return Err(mlua::Error::RuntimeError("CreatePlatformContentAsync requires AssetService".into()));
    }
    let object = args.front().cloned().unwrap_or(Value::Nil);
    let object_id = world::instance_id(&object).ok_or_else(|| mlua::Error::RuntimeError("object must be an Instance".into()))?;
    let asset_type = args.get(1).and_then(enum_number).ok_or_else(|| mlua::Error::RuntimeError("assetType must be Enum.AssetType".into()))?;
    if !matches!(asset_type, 1 | 3 | 4 | 10 | 24 | 38) {
        return Err(mlua::Error::RuntimeError("only Decal, Sound, SpecialMesh, Model, Package, and Place objects have an encoder".into()));
    }
    let options = args.get(2).and_then(|value| value.as_table()).cloned();
    if let Some(table) = &options {
        for pair in table.clone().pairs::<String, Value>() {
            let (key, _) = pair?;
            if !matches!(key.as_str(), "Name" | "Description" | "CreatorType" | "CreatorId" | "IsPackage" | "UpdateTarget") {
                return Err(mlua::Error::RuntimeError(format!("unknown platform content option: {key}")));
            }
        }
    }
    let update_target = match options.as_ref().map(|table| table.get::<Option<Value>>("UpdateTarget")).transpose()?.flatten() {
        Some(value) => update_target_id(lua, &value)?,
        None => None,
    };
    let creator_type = match options.as_ref().map(|table| table.get::<Option<Value>>("CreatorType")).transpose()?.flatten() {
        Some(value) => enum_number(&value).ok_or_else(|| mlua::Error::RuntimeError("option 'CreatorType' expects Enum.AssetCreatorType".into()))?,
        None => 0,
    };
    let creator_id = options.as_ref().map(|table| table.get::<Option<u64>>("CreatorId")).transpose()?.flatten().filter(|id| *id > 0)
        .ok_or_else(|| mlua::Error::RuntimeError("option 'CreatorId' expects a positive integer".into()))?;
    if !matches!(creator_type, 0 | 1) {
        return Err(mlua::Error::RuntimeError("option 'CreatorType' must be User or Group".into()));
    }
    let is_package = options.as_ref().map(|table| table.get::<Option<bool>>("IsPackage")).transpose()?.flatten().unwrap_or(false);
    if is_package && asset_type != 10 {
        return Err(mlua::Error::RuntimeError("option 'IsPackage' applies only to Model assets".into()));
    }
    let name = options.as_ref().map(|table| table.get::<Option<String>>("Name")).transpose()?.flatten()
        .or_else(|| ctx.borrow().nodes.header_name(&object_id).map(|name| name.to_string()))
        .filter(|name| !name.is_empty() && name.len() <= 1024)
        .ok_or_else(|| mlua::Error::RuntimeError("option 'Name' can't be empty".into()))?;
    let description = options.as_ref().map(|table| table.get::<Option<String>>("Description")).transpose()?.flatten()
        .unwrap_or_else(|| "Created with CreatePlatformContentAsync".into());
    let account = lua.app_data_ref::<std::sync::Arc<std::sync::Mutex<crate::allocation::RobloxSession>>>()
        .ok_or_else(|| mlua::Error::RuntimeError("CreatePlatformContentAsync requires an authenticated session".into()))?.clone();
    let request_id = {
        let state = state(lua);
        let mut state = state.borrow_mut();
        state.next_platform_request = state.next_platform_request.wrapping_add(1).max(1);
        state.next_platform_request
    };
    let additional_parameters = match asset_type {
        4 => Some(json!({"DirectUploadMesh":"true"})),
        10 => Some(json!({"PublishAsPackage":if is_package { "true" } else { "false" }})),
        _ => None,
    };
    let request = crate::platform_content::PlatformContentRequest {
        asset_type: asset_type.into(), name, description, creator_type: creator_type.into(), creator_id, bytes: Vec::new(), additional_parameters, update_target,
    };
    if matches!(asset_type, 1 | 3 | 4) {
        let (required_class, property) = match asset_type {
            1 => ("Decal", "Texture"),
            3 => ("Sound", "SoundId"),
            4 => ("SpecialMesh", "MeshId"),
            _ => unreachable!(),
        };
        if ctx.borrow().nodes.class_name(&object_id) != Some(required_class) {
            return Err(mlua::Error::RuntimeError(format!("{required_class} object and valid content are required")));
        }
        let reference = world::get_property(ctx, &object_id, property)?;
        let reference = reference.as_str().ok_or_else(|| mlua::Error::RuntimeError(format!("{property} must be an asset URI")))?.to_owned();
        let backend = lua.app_data_ref::<std::sync::Arc<dyn crate::animation_assets::AnimationBackend>>()
            .ok_or_else(|| mlua::Error::RuntimeError("asset backend is unavailable".into()))?.clone();
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let thread = lua.current_thread();
        super::scheduler::park(lua, &thread)?;
        std::thread::Builder::new().name("roblox-platform-content".into()).spawn(move || {
            let result = match asset_type {
                1 => backend.platform_image_bytes(&reference),
                3 => backend.platform_audio_bytes(&reference),
                4 => backend.platform_mesh_bytes(&reference),
                _ => unreachable!(),
            }.map_err(|error| error.to_string())
                .and_then(|bytes| {
                    let mut session = account.lock().map_err(|_| "asset session is unavailable".to_owned())?;
                    let mut request = request;
                    request.bytes = bytes;
                    crate::platform_content::create_platform_content(&mut session, request)
                        .map_err(|error| error.to_string())
                });
            let _ = sender.send(result);
        }).map_err(mlua::Error::external)?;
        state(lua).borrow_mut().platform_requests.insert(request_id, PendingPlatform {
            thread, receiver, deadline: Instant::now() + Duration::from_secs(30),
        });
        return Ok(MultiValue::from_vec(vec![Value::Integer(request_id as i64)]));
    }
    let (worker, args) = model_serializer(lua, object, &format!("platform-upload-{request_id}.rbxm"))?;
    let job = super::scheduler::enqueue_with_policy(lua, worker, args, super::scheduler::TaskPolicy::default())?;
    let thread = lua.current_thread();
    super::scheduler::park(lua, &thread)?;
    state(lua).borrow_mut().platform_serializations.insert(request_id, PendingSerialization {
        thread, job, account, request: Some(request), path: format!("platform-upload-{request_id}.rbxm"), deadline: Instant::now() + Duration::from_secs(30),
    });
    Ok(MultiValue::from_vec(vec![Value::Integer(request_id as i64)]))
}

fn platform_content_getter(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    if ctx.borrow().nodes.class_name(id) != Some("AssetService") {
        return Ok(None);
    }
    let weak = Rc::downgrade(ctx);
    let id = id.to_owned();
    let begin = lua.create_function(move |lua, mut args: MultiValue| {
        let ctx = weak.upgrade().ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
        let _receiver = args.pop_front();
        create_platform_content(lua, &ctx, &id, args)
    })?;
    Ok(Some(Value::Function(super::closures::register_then_yield(lua, begin, "CreatePlatformContentAsync")?)))
}

fn pump_previews(state: &Rc<RefCell<State>>) {
    let now = Instant::now();
    for preview in state.borrow_mut().previews.values_mut() {
        let outcome = match &preview.pending {
            Some(pending) => match pending.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Empty) if pending.deadline > now => None,
                Err(std::sync::mpsc::TryRecvError::Empty) => Some(Err("mesh loading timed out".into())),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("mesh loading worker stopped".into())),
            },
            None => None,
        };
        let Some(outcome) = outcome else { continue };
        preview.pending = None;
        match outcome {
            Ok(meshes) => preview.loaded = Some(meshes),
            Err(error) => preview.load_error = Some(error),
        }
    }
}

pub(super) fn tick(lua: &Lua, _: &WorldRef) -> mlua::Result<()> {
    let Some(state) = lua.app_data_ref::<Rc<RefCell<State>>>() else {
        return Ok(());
    };
    pump_previews(&state);
    if state.borrow().platform_serializations.is_empty() && state.borrow().platform_requests.is_empty() {
        return Ok(());
    }
    let now = Instant::now();
    let scheduler = lua.app_data_ref::<super::scheduler::SchedulerRef>().map(|scheduler| scheduler.clone())
        .ok_or_else(|| mlua::Error::RuntimeError("platform upload scheduler is unavailable".into()))?;
    let serialized = {
        let mut state = state.borrow_mut();
        let mut completed = Vec::new();
        for (id, pending) in state.platform_serializations.iter_mut() {
            let outcome = super::scheduler::take_outcome(&scheduler, &pending.job);
            match outcome {
                Some(super::scheduler::TaskOutcome::Yielded(_)) | None if pending.deadline > now => {}
                Some(outcome) => completed.push((*id, Some(outcome))),
                None => completed.push((*id, Some(super::scheduler::TaskOutcome::TimedOut("instance serialization timed out".into())))),
            }
        }
        completed
    };
    for (id, outcome) in serialized {
        let mut pending = state.borrow_mut().platform_serializations.remove(&id).expect("completed serialization");
        match outcome {
            Some(super::scheduler::TaskOutcome::Completed(_)) => {
                let read: Function = lua.globals().get("readfile")?;
                let delete: Function = lua.globals().get("delfile")?;
                let bytes = read.call::<mlua::LuaString>(pending.path.as_str())?;
                delete.call::<()>(pending.path.as_str())?;
                if !bytes.as_bytes().starts_with(b"<roblox!") {
                    return Err(mlua::Error::RuntimeError("instance serializer did not produce binary RBXM".into()));
                }
                let mut request = pending.request.take().expect("platform request");
                request.bytes = bytes.as_bytes().to_vec();
                let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                let account = pending.account.clone();
                let thread = pending.thread.clone();
                std::thread::Builder::new().name("roblox-platform-content".into()).spawn(move || {
                    let result = account.lock().map_err(|_| "asset session is unavailable".to_owned())
                        .and_then(|mut session| crate::platform_content::create_platform_content(&mut session, request).map_err(|error| error.to_string()));
                    let _ = sender.send(result);
                }).map_err(mlua::Error::external)?;
                state.borrow_mut().platform_requests.insert(id, PendingPlatform {
                    thread, receiver, deadline: Instant::now() + Duration::from_secs(30),
                });
            }
            Some(outcome) => {
                let error = match outcome {
                    super::scheduler::TaskOutcome::Error(error) | super::scheduler::TaskOutcome::TimedOut(error) => error,
                    super::scheduler::TaskOutcome::Cancelled => "instance serialization was cancelled".into(),
                    _ => "instance serialization did not finish".into(),
                };
                super::scheduler::resume(lua, pending.thread, MultiValue::from_vec(vec![Value::Nil, Value::String(lua.create_string(error)?)]))?;
            }
            None => unreachable!(),
        }
    }
    let now = Instant::now();
    let completed = {
        let mut state = state.borrow_mut();
        let mut completed = Vec::new();
        for (id, pending) in state.platform_requests.iter_mut() {
            let outcome = match pending.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Empty) if pending.deadline > now => None,
                Err(std::sync::mpsc::TryRecvError::Empty) => Some(Err("asset creation timed out".into())),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("asset creation worker stopped".into())),
            };
            if let Some(outcome) = outcome {
                completed.push((*id, outcome));
            }
        }
        completed
    };
    for (id, outcome) in completed {
        let pending = state.borrow_mut().platform_requests.remove(&id).expect("completed platform request");
        let values = match outcome {
            Ok(uri) => {
                let uri_hex: String = uri.bytes().map(|byte| format!("{byte:02x}")).collect();
                MultiValue::from_vec(vec![values::from_json(lua, &json!({"$content":{"source_type":1,"uri_hex":uri_hex}}))?])
            }
            Err(error) => MultiValue::from_vec(vec![Value::Nil, Value::String(lua.create_string(error)?)]),
        };
        super::scheduler::resume(lua, pending.thread, values)?;
    }
    Ok(())
}

fn screenshot_type(lua: &Lua) -> mlua::Result<Value> {
    enum_value(lua, "CaptureType", "Screenshot", 1)
}

pub(crate) fn save_screenshot_id(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    expect_class(ctx, id, "CaptureService", "SaveScreenshotCaptureWithId")?;
    let additional_info = match args.front() {
        None | Some(Value::Nil) => String::new(),
        Some(Value::String(value)) => value.to_str()?.to_owned(),
        _ => return Err(mlua::Error::RuntimeError("SaveScreenshotCaptureWithId expects an optional string".into())),
    };
    if additional_info.len() > 4096 {
        return Err(mlua::Error::RuntimeError("additionalInfo exceeds 4096 bytes".into()));
    }
    let state = state(lua);
    let mut state = state.borrow_mut();
    if state.screenshots.len() >= 16 {
        return Err(mlua::Error::RuntimeError("too many screenshot captures are pending".into()));
    }
    let capture_id = state.next_screenshot.checked_add(1)
        .ok_or_else(|| mlua::Error::RuntimeError("screenshot capture ID space exhausted".into()))?;
    state.next_screenshot = capture_id;
    state.screenshots.insert(capture_id, ScreenshotRequest { additional_info, dispatched_at: None });
    drop(state);
    super::signals::fire(lua, ctx, id, "CaptureBegan", MultiValue::from_vec(vec![screenshot_type(lua)?]))?;
    Ok(MultiValue::from_vec(vec![Value::Integer(capture_id)]))
}

pub(crate) fn take_screenshot_requests(lua: &Lua) -> Result<Vec<Json>, String> {
    let state = state(lua);
    let mut state = state.borrow_mut();
    let now = Instant::now();
    let mut requests = Vec::new();
    for (id, request) in state.screenshots.iter_mut() {
        if request.dispatched_at.is_some_and(|at| now.duration_since(at) < Duration::from_secs(30)) {
            continue;
        }
        request.dispatched_at = Some(now);
        requests.push(json!({"id":id}));
    }
    Ok(requests)
}

pub(crate) fn complete_screenshot(lua: &Lua, ctx: &WorldRef, payload: &Json) -> Result<Json, String> {
    let id = payload.get("id").and_then(Json::as_i64)
        .filter(|id| *id > 0)
        .ok_or("Invalid screenshot capture ID")?;
    let request = state(lua).borrow_mut().screenshots.remove(&id)
        .ok_or("Screenshot capture ID is unknown or already completed")?;
    let service = ctx.borrow().services.get("CaptureService").cloned()
        .ok_or("CaptureService is unavailable")?;
    let result = (|| {
        if let Some(error) = payload.get("error") {
            return Err(error.as_str().filter(|error| !error.is_empty())
                .ok_or("Invalid screenshot capture error")?.to_owned());
        }
        let encoded = payload.get("data").and_then(Json::as_str)
            .ok_or("Screenshot capture needs PNG data")?;
        let bytes = STANDARD.decode(encoded).map_err(|_| "Screenshot capture data is not base64".to_owned())?;
        if bytes.len() > 12 * 1024 * 1024 || bytes.len() < 33 {
            return Err("Screenshot capture exceeds the PNG size limit".into());
        }
        let (mime, width, height) = crate::render_assets::image_info(&bytes)
            .map_err(|_| "Screenshot capture is not a valid PNG".to_owned())?;
        if mime != "image/png"
            || !width.is_some_and(|width| (1..=8192).contains(&width))
            || !height.is_some_and(|height| (1..=8192).contains(&height))
        {
            return Err("Screenshot capture dimensions are invalid".into());
        }
        let path = format!("Screenshots/{id}.png");
        let makefolder: Function = lua.globals().get("makefolder").map_err(|error| error.to_string())?;
        makefolder.call::<()>("Screenshots").map_err(|error| error.to_string())?;
        let writefile: Function = lua.globals().get("writefile").map_err(|error| error.to_string())?;
        let data = lua.create_string(&bytes).map_err(|error| error.to_string())?;
        writefile.call::<()>((path.clone(), data)).map_err(|error| error.to_string())?;
        let info = values::from_json(lua, &json!({"contentId":path,"filePath":path,"type":"Screenshot"}))
            .map_err(|error| error.to_string())?;
        let Value::Table(info) = info else { return Err("Screenshot metadata could not be created".into()); };
        info.set("type", screenshot_type(lua).map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
        super::signals::fire(lua, ctx, &service, "CaptureSaved", MultiValue::from_vec(vec![Value::Table(info)]))
            .map_err(|error| error.to_string())?;
        super::signals::fire(lua, ctx, &service, "UserCaptureSaved", MultiValue::from_vec(vec![Value::String(lua.create_string(&path).map_err(|error| error.to_string())?)]))
            .map_err(|error| error.to_string())?;
        Ok(json!({"ok":true,"id":id,"contentId":path,"filePath":path,"additionalInfo":request.additional_info}))
    })();
    let ended = super::signals::fire(lua, ctx, &service, "CaptureEnded", MultiValue::from_vec(vec![
        screenshot_type(lua).map_err(|error| error.to_string())?,
    ])).map_err(|error| error.to_string());
    match (result, ended) {
        (Ok(result), Ok(())) => Ok(result),
        (Err(error), _) => Err(error),
        (_, Err(error)) => Err(error),
    }
}

pub fn install(_lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    world::register_method(
        ctx,
        "AuthService",
        "CanPromptAccountLinkAsync",
        account_availability,
    );
    world::register_method(
        ctx,
        "AuthService",
        "PromptAccountLinkAsync",
        prompt_account_link,
    );
    world::register_method(
        ctx,
        "MaterialService",
        "SetUse2022Materials",
        set_use_2022_materials,
    );
    world::register_method(
        ctx,
        "FaceControls",
        "GetStaticFacialPose",
        get_static_facial_pose,
    );
    world::register_method(
        ctx,
        "FaceControls",
        "SetStaticFacialPose",
        set_static_facial_pose,
    );
    world::register_method(
        ctx,
        "DataModel",
        "GetVipServerNumericId",
        vip_server_numeric_id,
    );
    world::register_method(
        ctx,
        "DeferredAssetManagerService",
        "SetSwitchToGameHeld",
        set_switch_to_game_held,
    );
    world::register_method(
        ctx,
        "ModelInfoService",
        "GetSlimEligibilityProblems",
        slim_eligibility_problems,
    );
    world::register_method(ctx, "Plugin", "GetSettingAsync", plugin_get_setting);
    world::register_method(ctx, "Plugin", "SetSettingAsync", plugin_set_setting);
    world::register_method(
        ctx,
        "PlaceSettings",
        "GetHitAndTouchDetectionMode",
        hit_touch_get,
    );
    world::register_method(
        ctx,
        "PlaceSettings",
        "SetHitAndTouchDetectionMode",
        hit_touch_set,
    );
    world::register_method(
        ctx,
        "NavigationGenerator",
        "AddNavigationMeshConfiguration",
        navigation_add,
    );
    world::register_method(
        ctx,
        "NavigationGenerator",
        "RemoveNavigationMeshConfiguration",
        navigation_remove,
    );
    world::register_method(ctx, "NavigationService", "CreatePathFollower", create_path_follower);
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "AllowAllTraversalTypes",
        follower_allow_all,
    );
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "SetAllowedTraversalTypes",
        follower_set_allowed,
    );
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "SetCosts",
        follower_set_costs,
    );
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "SetDestination",
        follower_set_destination,
    );
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "Update",
        follower_update,
    );
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "GetNextPosition",
        follower_next_position,
    );
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "GetNextWaypoint",
        follower_next_waypoint,
    );
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "GetPreviousWaypoint",
        follower_previous_waypoint,
    );
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "EnterLink",
        follower_enter_link,
    );
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "ExitLink",
        follower_exit_link,
    );
    world::register_method(
        ctx,
        "NavigationPathFollower",
        "Reset",
        follower_reset,
    );
    world::register_method(ctx, "TestService", "RegisterRunner", register_runner);
    // TestService registration and execution share the engine's per-service registry.
    world::register_method(ctx, "TestSuite", "RegisterTest", register_test_suite);
    world::register_method(ctx, "TestCase", "Assert", test_case_assert);
    world::register_method(ctx, "TestCase", "AssertLegacy", test_case_assert);
    world::register_method(ctx, "TestCase", "Check", test_case_assert);
    world::register_method(ctx, "TestCase", "Require", test_case_assert);
    world::register_method(ctx, "TestCase", "RequireLegacy", test_case_assert);
    world::register_method(ctx, "TestCase", "Message", test_case_message);
    world::register_method(ctx, "TestCase", "EndTest", test_case_message);
    world::register_method(ctx, "TestCase", "GetTestTags", test_case_tags);
    world::register_method(ctx, "TestSuite", "GetTestTags", test_case_tags);
    world::register_method(ctx, "TestResult", "GetFailures", test_result_failures);
    world::register_method(ctx, "TestResult", "GetTestTags", test_case_tags);
    world::register_method(ctx, "TestRunResult", "GetTests", test_run_get_tests);
    world::register_method(ctx, "TestDiscovery", "DeclareTest", declare_test);
    world::register_method(ctx, "TestDiscovery", "IsOpen", discovery_is_open);
    world::register_method(ctx, "TestDiscovery", "ReportError", discovery_report_error);
    world::register_method(ctx, "TestRunRequest", "GetTests", tests_get);
    world::register_method(ctx, "TestRunRequest", "ReportResult", tests_result);
    world::register_method(ctx, "TestRunRequest", "ReportStarted", tests_started);
    world::register_method(
        ctx,
        "WrapLayer",
        "BeginReferenceFaceBindingPreview",
        preview_begin,
    );
    world::register_method(
        ctx,
        "WrapLayer",
        "CancelReferenceFaceBindingPreview",
        preview_cancel,
    );
    world::register_method(
        ctx,
        "WrapLayer",
        "PreviewReferenceFaceBindingBatch",
        preview_batch,
    );
    world::register_method(
        ctx,
        "SerializationService",
        "ExportContentToBufferAsync",
        export_gltf,
    );
    world::register_getter(ctx, "CreatePlatformContentAsync", platform_content_getter);
    world::register_method(
        ctx,
        "CaptureService",
        "SaveScreenshotCaptureWithId",
        save_screenshot_id,
    );
    for (get, set) in [
        ("GetEnableClimbing", "SetEnableClimbing"),
        ("GetEnableCrouching", "SetEnableCrouching"),
        ("GetEnableFallingDown", "SetEnableFallingDown"),
        ("GetEnableGettingUp", "SetEnableGettingUp"),
        ("GetEnableJumping", "SetEnableJumping"),
        ("GetEnableRunning", "SetEnableRunning"),
        ("GetEnableSitting", "SetEnableSitting"),
        ("GetEnableSprinting", "SetEnableSprinting"),
        ("GetEnableSwimming", "SetEnableSwimming"),
        ("GetEnableTurning", "SetEnableTurning"),
    ] {
        let method = get.trim_start_matches("GetEnable");
        world::register_method_closure(ctx, "PlaceSettings", get, move |lua, ctx, id, args| {
            place_setting_get(lua, ctx, id, method, args)
        });
        world::register_method_closure(ctx, "PlaceSettings", set, move |lua, ctx, id, args| {
            place_setting_set(lua, ctx, id, method, args)
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn setup() -> (Lua, WorldRef) {
        let snapshot = json!({"version":1,"sequence":1,"local_player":"player","services":{
            "Workspace":"workspace","Players":"players","AuthService":"auth","MaterialService":"materials","FaceControls":"face","CaptureService":"capture",
            "NavigationPathFollower":"follower","PlaceSettings":"places","WrapLayer":"wrap",
            "TestService":"tests","TestDiscovery":"discovery","TestRunRequest":"request",
            "SerializationService":"serialization","ModelInfoService":"models","Plugin":"plugin",
            "DeferredAssetManagerService":"deferred"
        },"nodes":[
            {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{}},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}},
            {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{}},
            {"id":"player","class_name":"Player","name":"Player","parent":"players","properties":{"Character":{"$ref":"character"}}},
            {"id":"character","class_name":"Model","name":"Character","parent":"player","properties":{}},
            {"id":"part","class_name":"MeshPart","name":"Part","parent":"workspace","properties":{"Size":{"$vector3":[2,4,6]},"Position":{"$vector3":[1,2,3]},"MeshContent":{"$content":{"source_type":0}}}},
            {"id":"decal","class_name":"Decal","name":"Decal","parent":"workspace","properties":{"Texture":"rbxassetid://7"}},
            {"id":"sound","class_name":"Sound","name":"Sound","parent":"workspace","properties":{"SoundId":"rbxassetid://8"}},
            {"id":"special_mesh","class_name":"SpecialMesh","name":"SpecialMesh","parent":"part","properties":{"MeshId":"rbxassetid://9"}},
            {"id":"face","class_name":"FaceControls","name":"FaceControls","parent":"workspace","properties":{}},
            {"id":"face2","class_name":"FaceControls","name":"FaceControls2","parent":"workspace","properties":{"JawDrop":0.75}},
            {"id":"follower","class_name":"NavigationPathFollower","name":"Follower","parent":"workspace","properties":{}},
            {"id":"places","class_name":"PlaceSettings","name":"PlaceSettings","parent":"workspace","properties":{}},
            {"id":"wrap","class_name":"WrapLayer","name":"WrapLayer","parent":"part","properties":{"CageMeshContent":{"$content":{"source_type":0}},"ReferenceMeshContent":{"$content":{"source_type":0}},"HSRContent":{"$content":{"source_type":0}},"HSRData":""}},
            {"id":"capture","class_name":"CaptureService","name":"CaptureService","parent":"workspace","properties":{}},
            {"id":"tests","class_name":"TestService","name":"TestService","parent":"workspace","properties":{}},
            {"id":"discovery","class_name":"TestDiscovery","name":"TestDiscovery","parent":"workspace","properties":{}},
            {"id":"request","class_name":"TestRunRequest","name":"TestRunRequest","parent":"workspace","properties":{}},
            {"id":"serialization","class_name":"SerializationService","name":"SerializationService","parent":"workspace","properties":{}},
            {"id":"models","class_name":"ModelInfoService","name":"ModelInfoService","parent":"workspace","properties":{}},
            {"id":"plugin","class_name":"Plugin","name":"Plugin","parent":"workspace","properties":{}},
            {"id":"deferred","class_name":"DeferredAssetManagerService","name":"DeferredAssetManagerService","parent":"workspace","properties":{}},
            {"id":"auth","class_name":"AuthService","name":"AuthService","parent":"workspace","properties":{}},
            {"id":"materials","class_name":"MaterialService","name":"MaterialService","parent":"workspace","properties":{}},
            {"id":"model","class_name":"Model","name":"Model","parent":"workspace","properties":{}},
            {"id":"humanoid","class_name":"Humanoid","name":"Humanoid","parent":"model","properties":{}},
            {"id":"mesh","class_name":"MeshPart","name":"Mesh","parent":"model","properties":{"Anchored":false}}
        ]});
        let world = Rc::new(RefCell::new(
            world::World::from_snapshot(&snapshot, None).unwrap(),
        ));
        let lua = Lua::new();
        super::super::install_bindings(&lua, &world).unwrap();
        (lua, world)
    }

    #[test]
    fn account_material_facs_and_slim_state_are_real() {
        let (lua, _) = setup();
        lua.load(r#"
            local auth = game:GetService("AuthService")
            local availability = auth:CanPromptAccountLinkAsync()
            assert(availability.Name == "Available" and availability.Value == 0)
            local started = auth:PromptAccountLinkAsync("https://authorize.roblox.com/oauth/authorize")
            assert(started.Name == "ExternalFlowStarted" and started.Value == 0)
            local failed = auth:PromptAccountLinkAsync("https://example.com/not-roblox")
            assert(failed.Name == "Failed" and failed.Value == 5)
        "#).exec().unwrap();
        lua.load(
            r#"
            local materials = game:GetService("MaterialService")
            materials:SetUse2022Materials(true)
            assert(materials.Use2022Materials == true)
            materials:SetUse2022Materials(false)
            assert(materials.Use2022Materials == false)
            local controls = game:GetService("FaceControls")
            controls:SetStaticFacialPose(workspace.FaceControls2)
            assert(controls.JawDrop == 0.75)
            local pose = controls:GetStaticFacialPose()
            assert(pose:IsA("FaceControls") and pose.JawDrop == 0.75)
        "#,
        )
        .exec()
        .unwrap();
        lua.load(r#"
            local problems = game:GetService("ModelInfoService"):GetSlimEligibilityProblems(workspace.Model)
            local names = {}
            for _, problem in ipairs(problems) do names[problem.Name] = true end
            assert(names.HasHumanoid and names.PartNotAnchored and names.CsgMissingAssetId)
        "#).exec().unwrap();
    }

    #[test]
    fn navigation_place_settings_plugin_and_tests_maintain_state() {
        let (lua, _) = setup();
        lua.load(r#"
            local floor = Instance.new("Part")
            floor.Anchored = true
            floor.Size = Vector3.new(100, 2, 100)
            floor.Position = Vector3.new(0, -1, 0)
            floor.Parent = workspace
            local navigation = game:GetService("NavigationService")
            assert(not pcall(Instance.new, "NavigationPathFollower"))
            local projected = navigation:ProjectToNavMesh(Vector3.new(-10, 5, 0))
            assert(projected and math.abs(projected.Y) < 0.01)
            local result = navigation:FindPathAsync(Vector3.new(-10, 2, 0), Vector3.new(-6, 2, 0), { WaypointSpacing = math.huge })
            assert(result.status == Enum.PathStatus.Success and #result.waypoints == 2)
            assert(result.waypoints[1].position and result.waypoints[1].action and result.waypoints[1].label ~= nil)
            local follower = navigation:CreatePathFollower({ AgentRadius = 2, AgentHeight = 5 })
            assert(follower:IsA("NavigationPathFollower"))
            follower:AllowAllTraversalTypes()
            follower:SetCosts({ Walk = 1.5, Jump = 2 })
            follower:SetDestination(Vector3.new(-6, 0, 0), 0.1)
            assert(follower.Status.Name == "Waiting")
            follower:Update(Vector3.new(-10, 2, 0))
            assert(follower.Status.Name == "TraversingPath", follower.Status.Name)
            assert(follower:GetNextPosition() ~= nil)
            local waypoint = follower:GetNextWaypoint()
            assert(type(waypoint) == "table" and waypoint.position and waypoint.action.Name == "Walk")
            assert(type(follower:GetPreviousWaypoint()) == "table")
            for _ = 1, 32 do if follower:GetNextWaypoint() == nil then break end end
            follower:Update(Vector3.new(-6, 0, 0))
            assert(follower.Status.Name == "Arrived", follower.Status.Name)
            local other = navigation:CreatePathFollower()
            other:SetDestination(Vector3.new(6, 0, 0))
            assert(other.Status.Name == "Waiting" and other:GetNextPosition() == nil)
            follower:Reset()
            assert(follower.Status.Name == "Ready")
            local places = game:GetService("PlaceSettings")
            places:SetEnableJumping(false)
            assert(places:GetEnableJumping() == false)
            places:SetEnableJumping(true)
            assert(places:GetEnableJumping() == true)
            places:SetHitAndTouchDetectionMode(Enum.AvatarSettingsHitAndTouchDetectionMode.UseHitbox)
            assert(places:GetHitAndTouchDetectionMode().Name == "UseHitbox")
            local plugin = game:GetService("Plugin")
            plugin:SetSettingAsync("answer", 42)
            assert(plugin:GetSettingAsync("answer") == 42)
            game:GetService("TestService"):RegisterRunner("suite", { name = "suite" })
            local id = game:GetService("TestDiscovery"):DeclareTest({ name = "alpha" })
            assert(id == "alpha" and game:GetService("TestDiscovery"):IsOpen())
            game:GetService("TestRunRequest"):ReportStarted(id)
            game:GetService("TestRunRequest"):ReportResult(id, { name = id, status = "Passed" })
            assert(#game:GetService("TestRunRequest"):GetTests() >= 1)
        "#).exec().unwrap();
    }

    #[test]
    fn test_suites_execute_callbacks_and_report_real_results() {
        let (lua, _) = setup();
        let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
        super::super::scheduler::install(&lua, &scheduler).unwrap();
        lua.load(r#"
            local service = game:GetService("TestService")
            local suite = service:RegisterSuite("suite", { TimeoutSec = 2, Tags = { "fast" } })
            assert(suite.SuiteName == "suite" and suite:GetTestTags()[1] == "fast")
            suite:RegisterTest("pass", function(case)
                case:Assert(true, "passes")
            end, { Tags = { "unit" } })
            suite:RegisterTest("failure", function(case)
                case:Assert(false, "expected failure")
            end)
            suite:RegisterTest("error", function()
                error("uncaught boom")
            end)
            suite:RegisterTest("yield", function(case)
                task.wait(0.01)
                case:Check(true, "resumed")
            end)
            suite:RegisterTest("timeout", function()
                task.wait(3)
            end, { TimeoutSec = 0.05 })
            local run = service:RunTestsAsync()
            assert(run.Total == 5 and run.Passed == 2 and run.Failed == 2 and run.TimedOut == 1, run.Summary)
            assert(run.Status == Enum.TestRunStatus.Fail)
            local results = run:GetTests()
            assert(#results == 5)
            local failure, yielded, timed
            for _, result in ipairs(results) do
                if result.TestName == "failure" then failure = result end
                if result.TestName == "yield" then yielded = result end
                if result.TestName == "timeout" then timed = result end
            end
            assert(failure.Status == Enum.TestCaseStatus.Fail)
            assert(#failure:GetFailures() == 1 and failure:GetFailures()[1].message == "expected failure")
            assert(yielded.Status == Enum.TestCaseStatus.Pass and yielded.PassedChecks == 1)
            assert(timed.Status == Enum.TestCaseStatus.TimedOut)
            local one = service:RunTestsAsync({ SuiteName = "suite", TestName = "pass" })
            assert(one.Total == 1 and one.Passed == 1 and one.Status == Enum.TestRunStatus.Pass)
        "#).exec().unwrap();
    }

    struct TestImageBackend;

    impl crate::animation_assets::AnimationBackend for TestImageBackend {
        fn load(&self, _: &str) -> Result<Json, crate::animation_assets::AssetError> {
            Err(crate::animation_assets::AssetError::LocalUnavailable)
        }

        fn platform_image_bytes(&self, reference: &str) -> Result<Vec<u8>, crate::animation_assets::AssetError> {
            assert_eq!(reference, "rbxassetid://7");
            Ok(base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==").unwrap())
        }

        fn platform_audio_bytes(&self, reference: &str) -> Result<Vec<u8>, crate::animation_assets::AssetError> {
            assert_eq!(reference, "rbxassetid://8");
            Ok(b"OggS\0\x02\0\0\0\0\0\0\0\0\x01\x02\x03\x04\x05\x06\x07\x08\0\0\0\0\x01\x03\x02\x01\x00OpusHead".to_vec())
        }

        fn platform_mesh_bytes(&self, reference: &str) -> Result<Vec<u8>, crate::animation_assets::AssetError> {
            assert_eq!(reference, "rbxassetid://9");
            Ok(b"version 1.00\n0\n0\n0\n".to_vec())
        }
    }

    struct TestPreviewBackend;

    impl crate::animation_assets::AnimationBackend for TestPreviewBackend {
        fn load(&self, _: &str) -> Result<Json, crate::animation_assets::AssetError> {
            Err(crate::animation_assets::AssetError::LocalUnavailable)
        }

        fn platform_mesh_bytes(&self, reference: &str) -> Result<Vec<u8>, crate::animation_assets::AssetError> {
            assert_eq!(reference, "rbxassetid://9");
            Ok(b"version 1.01\n1\n[0,0,0][0,0,1][0,0,0][1,0,0][0,0,1][1,0,0][0,1,0][0,0,1][0,1,1]".to_vec())
        }
    }

    #[test]
    fn wrap_preview_loads_meshes_off_the_vm_thread() {
        let (lua, world) = setup();
        let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
        super::super::scheduler::install(&lua, &scheduler).unwrap();
        let backend: std::sync::Arc<dyn crate::animation_assets::AnimationBackend> = std::sync::Arc::new(TestPreviewBackend);
        lua.set_app_data(backend);
        let bake = super::super::wrap_preview::tests::fixture();
        world::set_property(&lua, &world, "wrap", "HSRData", Json::String(String::from_utf8(bake).unwrap())).unwrap();
        lua.load(r#"
            wrap = game:GetService("WrapLayer")
            wrap.CageMeshId = "rbxassetid://9"
            wrap.ReferenceMeshId = "rbxassetid://9"
            token = wrap:BeginReferenceFaceBindingPreview()
            pending = wrap:PreviewReferenceFaceBindingBatch(token, { { VertexIndices = { 0 }, ReferenceFaceIndex = 0, Weight = 1 } })
            assert(pending == false)
        "#).exec().unwrap();
        let token = lua.load("return token").eval::<i32>().unwrap();
        for _ in 0..1000 {
            tick(&lua, &world).unwrap();
            if state(&lua).borrow().previews.get(&token).is_some_and(|preview| preview.loaded.is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let app = state(&lua);
        let preview_state = app.borrow();
        let preview = preview_state.previews.get(&token).unwrap();
        let Some((cage, reference)) = &preview.loaded else {
            panic!("mesh load did not complete: {:?}", preview.load_error);
        };
        assert_eq!(cage.positions.len(), 9);
        assert_eq!(reference.indices.as_ref(), &[0, 1, 2]);
        drop(preview_state);
        assert!(lua.load("return wrap:PreviewReferenceFaceBindingBatch(token, { { VertexIndices = { 0 }, ReferenceFaceIndex = 0, Weight = 1 } })").eval::<bool>().unwrap());
        let app = state(&lua);
        let preview_state = app.borrow();
        let record = &preview_state.previews.get(&token).unwrap().bake.as_ref().unwrap().bindings[0];
        assert_eq!(&record[6..8], &[255, 0]);
        assert_eq!(record[9], 2);
        let deformed = preview_state.previews.get(&token).unwrap().deformed.as_ref().unwrap();
        assert_eq!(&deformed.positions[..3], &[0.0, 0.0, 0.0]);
        assert_eq!(&deformed.positions[3..6], &[1.0, 0.0, 0.0]);
        let uri = format!("rbxtemp://wrap-preview/{token}");
        assert_eq!(world::get_property(&world, "part", "MeshContent").unwrap().as_str(), Some(uri.as_str()));
        let asset = preview_asset(&lua, &Json::String(uri)).unwrap();
        assert_eq!(asset["positions"][0], json!(0.0));
        assert_eq!(asset["positions"][3], json!(1.0));
    }

    #[test]
    fn decal_upload_uses_real_png_bytes() {
        let (lua, world) = setup();
        let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
        super::super::scheduler::install(&lua, &scheduler).unwrap();
        let backend: std::sync::Arc<dyn crate::animation_assets::AnimationBackend> = std::sync::Arc::new(TestImageBackend);
        lua.set_app_data(backend);
        let (session, mock) = crate::allocation::tests::mock_session(vec![
            crate::allocation::tests::wire(200, None, false, r#"{"assetId":456}"#),
        ]);
        lua.set_app_data(std::sync::Arc::new(std::sync::Mutex::new(session)));
        lua.load(r#"
            resume_ok, resume_error = coroutine.resume(coroutine.create(function()
                result, upload_error = game:GetService("AssetService"):CreatePlatformContentAsync(
                    workspace.Decal,
                    Enum.AssetType.Image,
                    { CreatorType = Enum.AssetCreatorType.User, CreatorId = 42 }
                )
            end))
        "#).exec().unwrap();
        for _ in 0..1000 {
            tick(&lua, &world).unwrap();
            super::super::services::tick(&lua, &world).unwrap();
            super::super::host_io_bindings::pump(&lua).unwrap();
            super::super::frame_phases::step(&lua, &world, &scheduler, Instant::now(), 0.01, Duration::from_millis(20)).unwrap();
            if lua.load("return result ~= nil").eval::<bool>().unwrap() { break; }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(lua.load("return result.Uri").eval::<String>().unwrap(), "rbxassetid://456");
        let (_, method, path, _, body) = crate::allocation::tests::captured_request(&mock, 0);
        assert_eq!(method, "POST");
        assert_eq!(path, "/assets/user-auth/v1/assets");
        let body = body.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("\"assetType\":\"Image\""));
        assert!(text.contains("Content-Type: image/png"));
        assert!(body.windows(8).any(|window| window == b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn platform_content_uploads_sound_and_special_mesh_real_bytes() {
        let (lua, world) = setup();
        let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
        super::super::scheduler::install(&lua, &scheduler).unwrap();
        let backend: std::sync::Arc<dyn crate::animation_assets::AnimationBackend> = std::sync::Arc::new(TestImageBackend);
        lua.set_app_data(backend);
        let (session, mock) = crate::allocation::tests::mock_session(vec![
            crate::allocation::tests::wire(200, None, false, r#"{"assetId":457}"#),
            crate::allocation::tests::wire(200, None, false, r#"{"assetId":458}"#),
        ]);
        lua.set_app_data(std::sync::Arc::new(std::sync::Mutex::new(session)));
        lua.load(r#"
            function start_upload(upload_index)
                result = nil
                upload_error = nil
                resume_ok, resume_error = coroutine.resume(coroutine.create(function()
                    if upload_index == 0 then
                        result, upload_error = game:GetService("AssetService"):CreatePlatformContentAsync(
                            workspace.Sound,
                            Enum.AssetType.Audio,
                            { CreatorType = Enum.AssetCreatorType.User, CreatorId = 42 }
                        )
                    else
                        result, upload_error = game:GetService("AssetService"):CreatePlatformContentAsync(
                            workspace.Part.SpecialMesh,
                            Enum.AssetType.Mesh,
                            { CreatorType = Enum.AssetCreatorType.User, CreatorId = 42 }
                        )
                    end
                end))
            end
        "#).exec().unwrap();
        for upload_index in 0..2 {
            lua.globals().set("upload_index", upload_index).unwrap();
            lua.load("start_upload(upload_index)").exec().unwrap();
            for _ in 0..1000 {
                tick(&lua, &world).unwrap();
                super::super::services::tick(&lua, &world).unwrap();
                super::super::host_io_bindings::pump(&lua).unwrap();
                super::super::frame_phases::step(&lua, &world, &scheduler, Instant::now(), 0.01, Duration::from_millis(20)).unwrap();
                if lua.load("return result ~= nil").eval::<bool>().unwrap() { break; }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(lua.load("return resume_ok").eval::<bool>().unwrap());
            assert_eq!(lua.load("return upload_error").eval::<Option<String>>().unwrap(), None);
            assert_eq!(lua.load("return result.Uri").eval::<String>().unwrap(), format!("rbxassetid://{}", 457 + upload_index));
            let (_, method, path, _, body) = crate::allocation::tests::captured_request(&mock, upload_index as usize);
            assert_eq!(method, "POST");
            assert_eq!(path, "/assets/user-auth/v1/assets");
            let body = body.unwrap();
            let text = String::from_utf8_lossy(&body);
            if upload_index == 0 {
                let audio = b"OggS\0\x02\0\0\0\0\0\0\0\0\x01\x02\x03\x04\x05\x06\x07\x08\0\0\0\0\x01\x03\x02\x01\x00OpusHead";
                assert!(text.contains("\"assetType\":\"Audio\""));
                assert!(text.contains("Content-Type: audio/ogg"));
                assert!(body.windows(audio.len()).any(|window| window == audio));
            } else {
                let mesh = b"version 1.00\n0\n0\n0\n";
                assert!(text.contains("\"assetType\":\"Mesh\""));
                assert!(text.contains("Content-Type: model/x-file-mesh-data"));
                assert!(text.contains("\"DirectUploadMesh\":\"true\""));
                assert!(body.windows(mesh.len()).any(|window| window == mesh));
            }
        }
    }

    #[test]
    fn platform_content_serializes_uploads_and_returns_real_content() {
        let (lua, world) = setup();
        let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
        super::super::scheduler::install(&lua, &scheduler).unwrap();
        let (session, mock) = crate::allocation::tests::mock_session(vec![
            crate::allocation::tests::wire(200, None, false, r#"{"assetId":123}"#),
            crate::allocation::tests::wire(200, None, false, r#"{"assetId":123}"#),
        ]);
        lua.set_app_data(std::sync::Arc::new(std::sync::Mutex::new(session)));
        lua.load(r#"
            resume_ok, resume_error = coroutine.resume(coroutine.create(function()
                result, upload_error = game:GetService("AssetService"):CreatePlatformContentAsync(
                    workspace.Model,
                    Enum.AssetType.Model,
                    { CreatorType = Enum.AssetCreatorType.User, CreatorId = 42, IsPackage = true }
                )
            end))
        "#).exec().unwrap();
        let mut task_errors = Vec::new();
        for _ in 0..1000 {
            tick(&lua, &world).unwrap();
            super::super::services::tick(&lua, &world).unwrap();
            super::super::host_io_bindings::pump(&lua).unwrap();
            let report = super::super::frame_phases::step(&lua, &world, &scheduler, Instant::now(), 0.01, Duration::from_millis(20)).unwrap();
            task_errors.extend(report.errors);
            if lua.load("return result ~= nil").eval::<bool>().unwrap() { break; }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(task_errors.is_empty(), "{task_errors:?}");
        assert!(lua.load("return resume_ok").eval::<bool>().unwrap());
        let error = lua.load("return upload_error").eval::<Option<String>>().unwrap();
        assert_eq!(error, None);
        assert_eq!(lua.load("return result.Uri").eval::<String>().unwrap(), "rbxassetid://123");
        let (host, method, path, headers, body) = crate::allocation::tests::captured_request(&mock, 0);
        assert_eq!(host, "apis.roblox.com");
        assert_eq!(method, "POST");
        assert_eq!(path, "/assets/user-auth/v1/assets");
        assert!(headers.iter().any(|(key, value)| key == "Content-Type" && value == "multipart/form-data; boundary=-------PublishServiceCreateAsset"));
        let body = body.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("\"assetType\":\"Model\""));
        assert!(text.contains("\"userId\":42"));
        assert!(text.contains("\"PublishAsPackage\":\"true\""));
        assert!(text.contains("<roblox!"));
        lua.load(r#"
            result = nil
            resume_ok, resume_error = coroutine.resume(coroutine.create(function()
                result, upload_error = game:GetService("AssetService"):CreatePlatformContentAsync(
                    workspace.Model,
                    Enum.AssetType.Model,
                    { CreatorType = Enum.AssetCreatorType.User, CreatorId = 42, UpdateTarget = "rbxassetid://123" }
                )
            end))
        "#).exec().unwrap();
        for _ in 0..1000 {
            tick(&lua, &world).unwrap();
            super::super::services::tick(&lua, &world).unwrap();
            super::super::host_io_bindings::pump(&lua).unwrap();
            super::super::frame_phases::step(&lua, &world, &scheduler, Instant::now(), 0.01, Duration::from_millis(20)).unwrap();
            if lua.load("return result ~= nil").eval::<bool>().unwrap() { break; }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(lua.load("return result.Uri").eval::<String>().unwrap(), "rbxassetid://123");
        let (_, method, path, _, body) = crate::allocation::tests::captured_request(&mock, 1);
        assert_eq!(method, "PUT");
        assert_eq!(path, "/assets/user-auth/v1/assets/123");
        let body = body.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("\"assetId\":123"));
        assert!(text.contains("<roblox!"));
    }

    #[test]
    fn screenshot_capture_round_trip_writes_png_and_fires_events() {
        let (lua, world) = setup();
        let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
        super::super::scheduler::install(&lua, &scheduler).unwrap();
        lua.load(r#"
            local service = game:GetService("CaptureService")
            began, ended = 0, 0
            service.CaptureBegan:Connect(function(capture_type)
                assert(capture_type == Enum.CaptureType.Screenshot)
                began += 1
            end)
            service.CaptureEnded:Connect(function(capture_type)
                assert(capture_type == Enum.CaptureType.Screenshot)
                ended += 1
            end)
            service.CaptureSaved:Connect(function(info) saved = info end)
            service.UserCaptureSaved:Connect(function(content_id) user_content_id = content_id end)
            capture_id = service:SaveScreenshotCaptureWithId("renderer probe")
            assert(capture_id > 0)
        "#).exec().unwrap();
        let capture_id = lua.load("return capture_id").eval::<i64>().unwrap();
        let requests = take_screenshot_requests(&lua).unwrap();
        assert_eq!(requests, vec![json!({"id":capture_id})]);
        assert!(take_screenshot_requests(&lua).unwrap().is_empty());
        let png = base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==").unwrap();
        let result = complete_screenshot(&lua, &world, &json!({"id":capture_id,"data":STANDARD.encode(&png)})).unwrap();
        assert_eq!(result["contentId"], json!(format!("Screenshots/{capture_id}.png")));
        assert_eq!(result["additionalInfo"], json!("renderer probe"));
        for _ in 0..5 {
            super::super::frame_phases::step(&lua, &world, &scheduler, Instant::now(), 0.01, Duration::from_millis(20)).unwrap();
        }
        lua.load(r#"
            assert(began == 1 and ended == 1)
            assert(saved.contentId == "Screenshots/" .. capture_id .. ".png")
            assert(saved.filePath == saved.contentId and saved.type == Enum.CaptureType.Screenshot)
            assert(user_content_id == saved.contentId)
            local bytes = readfile(saved.filePath)
            assert(string.sub(bytes, 1, 8) == string.char(137, 80, 78, 71, 13, 10, 26, 10))
        "#).exec().unwrap();
        assert_eq!(lua.load("return #readfile(saved.filePath)").eval::<usize>().unwrap(), png.len());
        assert!(take_screenshot_requests(&lua).unwrap().is_empty());
        assert!(complete_screenshot(&lua, &world, &json!({"id":capture_id,"data":STANDARD.encode(&png)})).is_err());
        lua.load("failed_capture_id = game:GetService('CaptureService'):SaveScreenshotCaptureWithId()").exec().unwrap();
        let failed_id = lua.load("return failed_capture_id").eval::<i64>().unwrap();
        assert_eq!(take_screenshot_requests(&lua).unwrap(), vec![json!({"id":failed_id})]);
        let error = complete_screenshot(&lua, &world, &json!({"id":failed_id,"error":"renderer unavailable"})).unwrap_err();
        assert_eq!(error, "renderer unavailable");
        for _ in 0..5 {
            super::super::frame_phases::step(&lua, &world, &scheduler, Instant::now(), 0.01, Duration::from_millis(20)).unwrap();
        }
        assert_eq!(lua.load("return ended").eval::<i64>().unwrap(), 2);
        assert!(!lua.load(format!("return isfile('Screenshots/{failed_id}.png')")).eval::<bool>().unwrap());
    }

    #[test]
    fn export_and_preview_produce_real_data() {
        let (lua, _) = setup();
        lua.load(r#"
            local result = game:GetService("SerializationService"):ExportContentToBufferAsync({ workspace.Part }, Enum.ContentExportFormat.Gltf)
            assert(result.format == Enum.ContentExportFormat.Gltf)
            local text = buffer.tostring(result.buffer)
            assert(text:find('"asset"', 1, true) and text:find('"bufferViews"', 1, true))
            assert(text:find('"POSITION"', 1, true) and text:find("data:application/octet-stream;base64,", 1, true))
            assert(not pcall(function()
                return game:GetService("SerializationService"):ExportContentToBufferAsync({ workspace.Part }, Enum.ContentExportFormat.Obj)
            end))
            local wrap = game:GetService("WrapLayer")
            local token = wrap:BeginReferenceFaceBindingPreview()
            assert(token > 0)
            local preview_ok, preview_error = pcall(function()
                return wrap:PreviewReferenceFaceBindingBatch(token, { { VertexIndices = { 0 }, ReferenceFaceIndex = 0, Weight = 1 } })
            end)
            assert(not preview_ok and preview_error:find("publish-time skinning bake", 1, true), tostring(preview_error))
            assert(not pcall(function()
                return wrap:PreviewReferenceFaceBindingBatch(token, {})
            end))
            assert(not pcall(function()
                return wrap:PreviewReferenceFaceBindingBatch(token + 1, { { VertexIndices = { 0 }, ReferenceFaceIndex = 0, Weight = 1 } })
            end))
            assert(not pcall(function()
                return wrap:PreviewReferenceFaceBindingBatch(token, { { VertexIndices = { -1 }, ReferenceFaceIndex = 0, Weight = 1 } })
            end))
            wrap.CageMeshId = "rbxassetid://1"
            local changed_ok, changed_error = pcall(function()
                return wrap:PreviewReferenceFaceBindingBatch(token, { { VertexIndices = { 0 }, ReferenceFaceIndex = 0, Weight = 1 } })
            end)
            assert(not changed_ok and changed_error:find("meshes changed", 1, true), tostring(changed_error))
            assert(wrap:CancelReferenceFaceBindingPreview(token))
            assert(not wrap:CancelReferenceFaceBindingPreview(token))
        "#).exec().unwrap();
    }
}
