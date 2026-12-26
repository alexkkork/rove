//! Remote values a Roblox client carries in both directions: NaN and the
//! infinities, alone, inside tables and as datatype components.
//! Roblox's wire holds a number's IEEE bits, so `math.huge` and `0/0` go
//! through unchanged (create.roblox.com/docs/scripting/events/remote, and
//! servers are told to sanitise NaN from clients for this reason).
use super::{
    scheduler::{self, Scheduler},
    world::{World, WorldRef},
};
use mlua::Lua;
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

fn session() -> (Lua, WorldRef, scheduler::SchedulerRef) {
    let snapshot = json!({"version":1,"sequence":1,"local_player":"player",
        "services":{"Workspace":"ws","ReplicatedStorage":"rs","Players":"players"},
        "nodes":[
        {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true},
        {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{"Gravity":196.2},"server_owned":true},
        {"id":"rs","class_name":"ReplicatedStorage","name":"ReplicatedStorage","parent":"game","properties":{},"server_owned":true},
        {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{},"server_owned":true},
        {"id":"player","class_name":"Player","name":"Tester","parent":"players","properties":{"UserId":1},"server_owned":true},
        {"id":"spart","class_name":"Part","name":"ServerPart","parent":"ws","properties":{},"server_owned":true},
        {"id":"event","class_name":"RemoteEvent","name":"Event","parent":"rs","properties":{},"server_owned":true},
        {"id":"function","class_name":"RemoteFunction","name":"Function","parent":"rs","properties":{},"server_owned":true}
    ]});
    let world: WorldRef = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &sched).unwrap();
    super::install_bindings(&lua, &world).unwrap();
    (lua, world, sched)
}

fn step(lua: &Lua, sched: &scheduler::SchedulerRef) {
    let report = scheduler::step(lua, sched, Instant::now(), Duration::from_millis(50));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

fn event(sequence: u64, arguments: Json) -> Json {
    json!({"sequence":sequence,"kind":"event","id":"event","name":"OnClientEvent","arguments":arguments})
}

fn nan() -> Json {
    json!({"$number":"nan"})
}
fn inf() -> Json {
    json!({"$number":"inf"})
}
fn ninf() -> Json {
    json!({"$number":"-inf"})
}

/// `value` with every NaN spelled `{"$number":"nan"}`: a sent NaN keeps its
/// exact bits (`{"$nan":"<hex>"}`), whose sign depends on how it was made.
fn canon(value: &Json) -> Json {
    match value {
        Json::Object(map) if map.len() == 1 && map.contains_key("$nan") => nan(),
        Json::Object(map) => Json::Object(map.iter().map(|(k, v)| (k.clone(), canon(v))).collect()),
        Json::Array(items) => Json::Array(items.iter().map(canon).collect()),
        other => other.clone(),
    }
}

const ASSERT_HELPERS: &str = "local function isnan(x) return type(x) == 'number' and x ~= x end\n";

#[test]
fn server_events_deliver_nan_and_infinities_as_numbers() {
    // Dead Rails' ReplicaService sends tables holding math.huge; Rove dropped
    // the whole event ("unsupported remote value ... $number"), so every
    // later update named a replica the client never got.
    let (lua, world, sched) = session();
    lua.load("got = {}; game.ReplicatedStorage.Event.OnClientEvent:Connect(function(tag, v) got[tag] = v end)")
        .exec()
        .unwrap();
    let delta = json!({"version":1,"delta":true,"sequence":14,"actions":[
        event(2, json!(["inf", inf()])),
        event(3, json!(["ninf", ninf()])),
        event(4, json!(["nan", nan()])),
        event(5, json!(["nested", {"$remote_map":[["data",{"$remote_map":[["MaxStamina", inf()],["Name","x"]]}]]}])),
        event(6, json!(["array", {"$remote_array":[1, ninf(), nan()]}])),
        event(7, json!(["v3", {"$vector3":[nan(), inf(), 0.5]}])),
        event(8, json!(["cf", {"$cframe":{"position":[nan(), 2, ninf()],"rotation":[1,0,0,0,1,0,0,0,1]}}])),
        event(9, json!(["c3", {"$color3":[nan(), 0, inf()]}])),
        event(10, json!(["v2", {"$vector2":[inf(), 1]}])),
        event(11, json!(["u2", {"$udim2":[{"$udim":[inf(), 3]},{"$udim":[nan(), -4]}]}])),
        event(12, json!(["range", {"$number_range":[0, inf()]}])),
        // As a server event arrives from the wire: typed, a CFrame by its
        // rotation id, a Ray of tagged Vector3s.
        event(13, json!(["cf_wire", {"$remote_variant":{"type":27,"value":
            {"position":[nan(), 2, ninf()],"rotation_id":2,"packed_rotation":null}}}])),
        event(14, json!(["ray", {"$remote_variant":{"type":15,"value":
            {"$ray":[{"$vector3":[0, nan(), 0]},{"$vector3":[inf(), 1, 0]}]}}}])),
    ]});
    let report = super::remotes::process_delta_events(&lua, &world, &delta, 1).unwrap();
    assert_eq!((report.received, report.rejected_payloads), (13, 0));
    step(&lua, &sched);
    lua.load(format!("{ASSERT_HELPERS}{}", r#"
        assert(got.inf == math.huge and got.ninf == -math.huge and isnan(got.nan))
        assert(got.nested.data.MaxStamina == math.huge and got.nested.data.Name == "x")
        assert(got.array[1] == 1 and got.array[2] == -math.huge and isnan(got.array[3]))
        assert(typeof(got.v3) == "Vector3" and isnan(got.v3.X) and got.v3.Y == math.huge and got.v3.Z == 0.5)
        assert(typeof(got.cf) == "CFrame" and isnan(got.cf.X) and got.cf.Y == 2 and got.cf.Z == -math.huge)
        assert(typeof(got.c3) == "Color3" and isnan(got.c3.R) and got.c3.G == 0 and got.c3.B == math.huge)
        assert(typeof(got.v2) == "Vector2" and got.v2.X == math.huge and got.v2.Y == 1)
        assert(typeof(got.u2) == "UDim2" and got.u2.X.Scale == math.huge and got.u2.X.Offset == 3)
        assert(isnan(got.u2.Y.Scale) and got.u2.Y.Offset == -4)
        assert(typeof(got.range) == "NumberRange" and got.range.Min == 0 and got.range.Max == math.huge)
        local w = got.cf_wire
        assert(typeof(w) == "CFrame" and isnan(w.X) and w.Y == 2 and w.Z == -math.huge and w.LookVector.Z == -1)
        assert(typeof(got.ray) == "Ray" and isnan(got.ray.Origin.Y) and got.ray.Direction.X == math.huge)
    "#))
    .exec()
    .unwrap();
}

#[test]
fn nonfinite_values_pass_both_ways_through_remote_functions() {
    let (lua, world, sched) = session();
    lua.load(r#"
        result = nil
        task.spawn(function() result = table.pack(game.ReplicatedStorage.Function:InvokeServer(math.huge)) end)
        game.ReplicatedStorage.Function.OnClientInvoke = function(v)
            asked = v
            return -math.huge, 0/0, {speed = math.huge}, Vector3.new(0, 0/0, 0)
        end
    "#)
    .exec()
    .unwrap();
    step(&lua, &sched);
    let queued = super::remotes::drain_outbound(&world);
    assert_eq!(queued["remote_server_calls"][0]["arguments"], json!([inf()]));
    let resumed = super::remotes::complete_server_results(
        &lua,
        &world,
        &[json!({"node":"function","request_id":1,"ok":true,"values":[ninf(), {"$remote_map":[["x", nan()]]}]})],
    )
    .unwrap();
    assert_eq!(resumed, 1);
    super::remotes::queue_client_invocation(&lua, &world, "function", 5, json!([ninf()])).unwrap();
    super::remotes::dispatch_client_invocations(&lua, &world).unwrap();
    step(&lua, &sched);
    step(&lua, &sched);
    lua.load(format!(
        "{ASSERT_HELPERS}assert(result.n == 2 and result[1] == -math.huge and isnan(result[2].x)); assert(asked == -math.huge)"
    ))
    .exec()
    .unwrap();
    let replies = super::remotes::collect_client_invocations(&lua, &world, &sched).unwrap();
    assert_eq!(
        replies.iter().map(canon).collect::<Vec<_>>(),
        vec![json!({"node":"function","request_id":5,"ok":true,"values":[
            ninf(), nan(), {"$remote_map":[["speed", inf()]]}, {"$vector3":[0.0, nan(), 0.0]}
        ]})]
    );
}

#[test]
fn fire_server_sends_nan_and_infinities_alone_in_tables_and_in_datatypes() {
    let (lua, world, _) = session();
    lua.load(r#"
        local e = game.ReplicatedStorage.Event
        e:FireServer(0/0, math.huge, -math.huge, {speed = math.huge}, {math.huge, 0/0})
        e:FireServer(Vector3.new(0/0, 0, 0), Vector3.zero.Unit, CFrame.new(0/0, 0, 0), Color3.new(0/0, 0, 0))
        e:FireServer(Vector2.new(math.huge, 0), UDim2.new(math.huge, 0, 0/0, 5), NumberRange.new(0, math.huge))
        e:FireServer(Rect.new(-math.huge, 1, math.huge, 2), UDim.new(-math.huge, 2), 2^53 + 2, -0)
    "#)
    .exec()
    .unwrap();
    let events = super::remotes::drain_outbound(&world)["remote_server_events"].clone();
    let arguments: Vec<Json> = events
        .as_array()
        .unwrap()
        .iter()
        .map(|row| canon(&row["arguments"]))
        .collect();
    assert_eq!(
        arguments[0],
        json!([nan(), inf(), ninf(), {"$remote_map":[["speed", inf()]]}, {"$remote_array":[inf(), nan()]}])
    );
    assert_eq!(
        arguments[1],
        json!([
            {"$vector3":[nan(), 0.0, 0.0]},
            {"$vector3":[nan(), nan(), nan()]},
            {"$cframe":{"position":[nan(), 0.0, 0.0],"rotation":[1.0,0.0,0.0,0.0,1.0,0.0,0.0,0.0,1.0]}},
            {"$color3":[nan(), 0.0, 0.0]}
        ])
    );
    assert_eq!(
        arguments[2],
        json!([
            {"$vector2":[inf(), 0.0]},
            {"$udim2":[{"$udim":[inf(), 0]},{"$udim":[nan(), 5]}]},
            {"$number_range":[0.0, inf()]}
        ])
    );
    assert_eq!(arguments[3][0], json!({"$rect":[{"$vector2":[ninf(), 1.0]},{"$vector2":[inf(), 2.0]}]}));
    assert_eq!(arguments[3][1], json!({"$udim":[ninf(), 2]}));
    assert_eq!(arguments[3][2].as_f64(), Some(9_007_199_254_740_994.0));
}
