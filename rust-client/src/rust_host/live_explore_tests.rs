//! The explorer's reads on fixture worlds, and the remote spy's replay
//! sources checked against the engine itself: a value fired once and its
//! replay fired again must put the same arguments on the wire.
use super::*;
use crate::live_ops::{self, LiveOps};
use crate::rust_host::scheduler::{self, Scheduler};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Instant;

fn snapshot(extra: Vec<Json>) -> Json {
    let mut nodes = vec![
        json!({"id":"game","class_name":"DataModel","name":"game","parent":null,"server_owned":true}),
        // Received in another order than Studio shows them.
        json!({"id":"rs","class_name":"ReplicatedStorage","name":"ReplicatedStorage","parent":"game","server_owned":true}),
        json!({"id":"run","class_name":"RunService","name":"Run Service","parent":"game","server_owned":false}),
        json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","server_owned":true}),
        json!({"id":"http","class_name":"HttpService","name":"HttpService","parent":"game","server_owned":false}),
        json!({"id":"players","class_name":"Players","name":"Players","parent":"game","server_owned":true}),
        json!({"id":"light","class_name":"Lighting","name":"Lighting","parent":"game","server_owned":true}),
        json!({"id":"map","class_name":"Model","name":"Map","parent":"ws","server_owned":true}),
        json!({"id":"spawn","class_name":"SpawnLocation","name":"Spawn Point","parent":"map","server_owned":true,
            "properties":{"Size":{"$vector3":[4.0,1.0,4.0]},"Anchored":true,"Transparency":0.25},
            "attributes":{"Team":"Red","Level":3},"collection_tags":["Spawn","Checkpoint"]}),
        json!({"id":"part1","class_name":"Part","name":"Part","parent":"ws","server_owned":true}),
        json!({"id":"part2","class_name":"Part","name":"Part","parent":"ws","server_owned":true}),
        json!({"id":"named","class_name":"Folder","name":"Name","parent":"ws","server_owned":true}),
        json!({"id":"remotes","class_name":"Folder","name":"Remotes","parent":"rs","server_owned":true}),
        json!({"id":"ping","class_name":"RemoteEvent","name":"Ping","parent":"remotes","server_owned":true}),
        json!({"id":"getdata","class_name":"RemoteFunction","name":"GetData","parent":"remotes","server_owned":true}),
        json!({"id":"spaced","class_name":"UnreliableRemoteEvent","name":"Move Me","parent":"remotes","server_owned":true}),
        json!({"id":"client","class_name":"LocalScript","name":"Client","parent":"rs","server_owned":true}),
        json!({"id":"loose","class_name":"Folder","name":"Loose","parent":null,"server_owned":true}),
        json!({"id":"inner","class_name":"Part","name":"Inner","parent":"loose","server_owned":true}),
        json!({"id":"made","class_name":"Folder","name":"Made Here","parent":"ws","server_owned":false}),
    ];
    nodes.extend(extra);
    json!({"version":1,"sequence":1,"local_player":null,
        "services":{"Workspace":"ws","ReplicatedStorage":"rs","Players":"players","Lighting":"light","RunService":"run","HttpService":"http"},
        "nodes":nodes})
}

fn world_of(snapshot: &Json) -> WorldRef {
    Rc::new(RefCell::new(World::from_snapshot(snapshot, None).unwrap()))
}

fn fixture() -> WorldRef {
    world_of(&snapshot(Vec::new()))
}

fn ask(world: &WorldRef, verb: &str, args: Json) -> Json {
    read(world, verb, &args).unwrap_or_else(|e| panic!("explore.{verb} {args}: {e}"))
}

fn ids(rows: &Json) -> Vec<String> {
    rows.as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn roots_list_services_in_studio_order_then_by_name_and_the_nil_folder() {
    let world = fixture();
    let roots = ask(&world, "roots", json!({}));
    assert_eq!(roots["game"], "game");
    assert_eq!(ids(&roots["nodes"]), ["ws", "players", "light", "rs", "http", "run", NIL_ID]);
    let ws = &roots["nodes"][0];
    assert_eq!((ws["name"].as_str(), ws["class"].as_str(), ws["children"].as_u64()), (Some("Workspace"), Some("Workspace"), Some(5)));
    assert_eq!((ws["attrs"].clone(), ws["tags"].clone(), ws["local"].clone()), (json!(false), json!(false), json!(false)));
    assert_eq!(roots["nodes"][5]["local"], true, "RunService is the client's own");
    let nil = roots["nodes"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(nil, json!({"id":"nil","name":"Nil instances","class":"Folder","children":1,"attrs":false,"tags":false,"local":false,"virtual":true}));
    // Only the root of an unparented subtree is a nil instance.
    assert_eq!(ids(&ask(&world, "children", json!({"id": NIL_ID}))["nodes"]), ["loose"]);
}

#[test]
fn children_page_and_sort_a_ten_thousand_child_folder() {
    let mut extra = vec![json!({"id":"big","class_name":"Folder","name":"Big","parent":"ws","server_owned":true})];
    for i in 0..10_000 {
        let class = if i % 3 == 0 { "Part" } else { "Folder" };
        extra.push(json!({"id": format!("c{i}"), "class_name": class, "name": format!("item {:05}", 9_999 - i), "parent": "big", "server_owned": true}));
    }
    let world = world_of(&snapshot(extra));
    let started = Instant::now();
    let page = ask(&world, "children", json!({"id":"big"}));
    let first_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!((page["total"].as_u64(), page["offset"].as_u64()), (Some(10_000), Some(0)));
    assert_eq!(page["nodes"].as_array().unwrap().len(), 200, "the default page");
    assert_eq!(page["nodes"][0]["id"], "c0");
    let started = Instant::now();
    let last = ask(&world, "children", json!({"id":"big","offset":9_900,"limit":500}));
    let paged_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(last["nodes"].as_array().unwrap().len(), 100);
    assert_eq!(last["nodes"][99]["id"], "c9999");
    assert_eq!(ask(&world, "children", json!({"id":"big","limit":9999}))["nodes"].as_array().unwrap().len(), PAGE_MAX);
    assert_eq!(ask(&world, "children", json!({"id":"big","offset":20_000}))["nodes"], json!([]));
    // By name: "item 00000" is the last child received.
    let started = Instant::now();
    let by_name = ask(&world, "children", json!({"id":"big","sort":"name","limit":2}));
    let sorted_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(ids(&by_name["nodes"]), ["c9999", "c9998"]);
    // By class: Folders first (F < P), each by name.
    let by_class = ask(&world, "children", json!({"id":"big","sort":"class","limit":1}));
    assert_eq!(by_class["nodes"][0]["class"], "Folder");
    assert_eq!(ask(&world, "children", json!({"id":"big","sort":"class","offset":6_666,"limit":1}))["nodes"][0]["class"], "Part");
    assert!(read(&world, "children", &json!({"id":"big","sort":"size"})).is_err());
    eprintln!("explore.children over 10 000 children: first page {first_ms:.2} ms, last page {paged_ms:.2} ms, by name {sorted_ms:.2} ms");
}

#[test]
fn a_node_lists_what_the_world_holds_with_attributes_tags_path_and_luau() {
    let world = fixture();
    let node = ask(&world, "node", json!({"id":"spawn"}))["node"].clone();
    assert_eq!((node["name"].as_str(), node["class"].as_str(), node["parent"].as_str()), (Some("Spawn Point"), Some("SpawnLocation"), Some("map")));
    assert_eq!(node["path"], "Workspace.Map[\"Spawn Point\"]");
    assert_eq!(node["luau"], "workspace.Map:FindFirstChild(\"Spawn Point\")");
    let properties = node["properties"].as_array().unwrap();
    let names: Vec<&str> = properties.iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(&names[..3], ["Name", "ClassName", "Parent"]);
    let find = |name: &str| properties.iter().find(|p| p["name"] == name).unwrap_or_else(|| panic!("{name} in {names:?}")).clone();
    assert_eq!(find("Parent")["value"], "Workspace.Map");
    assert_eq!(find("Parent")["raw"], json!({"$ref":"map"}));
    let size = find("Size");
    assert_eq!((size["type"].as_str(), size["value"].as_str()), (Some("Vector3"), Some("(4, 1, 4)")));
    assert_eq!(size["raw"]["$vector3"][0].as_f64(), Some(4.0));
    assert_eq!(find("Anchored")["value"], "true");
    assert_eq!(find("Transparency")["type"], "number");
    assert!(names.iter().all(|n| !n.starts_with("__")));
    assert_eq!(node["attributes"], json!([
        {"name":"Level","type":"number","value":"3","raw":3},
        {"name":"Team","type":"string","value":"\"Red\"","raw":"Red"},
    ]));
    assert_eq!(node["tags"], json!(["Spawn", "Checkpoint"]));
    assert_eq!(ask(&world, "roots", json!({}))["nodes"][0]["children"], 5);
    let row = ask(&world, "children", json!({"id":"map"}))["nodes"][0].clone();
    assert_eq!((row["attrs"].clone(), row["tags"].clone()), (json!(true), json!(true)));
    // A small value cap leaves the raw value out, never the row.
    let capped = ask(&world, "node", json!({"id":"spawn","max_value":100}))["node"]["properties"].clone();
    assert!(capped.as_array().unwrap().iter().any(|p| p["name"] == "Size"));
    // Scripts show their code as compiled, not as bytes.
    let script = ask(&world, "node", json!({"id":"client"}))["node"].clone();
    assert_eq!(script["script"]["kind"], "LocalScript");
    assert_eq!(script["script"]["enabled"], true);
    if let Some(source) = script["properties"].as_array().unwrap().iter().find(|p| p["name"] == "Source") {
        assert_eq!(source["value"], "(compiled script; use decompile)");
    }
    // The nil folder and an instance outside the game.
    assert_eq!(ask(&world, "node", json!({"id":"nil"}))["node"]["children"], 1);
    let inner = ask(&world, "node", json!({"id":"inner"}))["node"].clone();
    assert_eq!(inner["path"], "Loose.Inner");
    assert_eq!(
        inner["luau"],
        "(function() for _, i in getnilinstances() do if i.Name == \"Loose\" and i.ClassName == \"Folder\" then return i end end end)().Inner"
    );
    assert_eq!(ask(&world, "node", json!({"id":"game"}))["node"]["luau"], "game");
    assert_eq!(ask(&world, "node", json!({"id":"made"}))["node"]["local"], true);
}

#[test]
fn luau_finds_the_very_instance_past_twins_and_member_names() {
    let world = fixture();
    let w = world.borrow();
    assert_eq!(luau_of(&w, "part1"), "workspace.Part");
    assert_eq!(
        luau_of(&w, "part2"),
        "(function(p, n, k) for _, c in p:GetChildren() do if c.Name == n then k -= 1 if k == 0 then return c end end end end)(workspace, \"Part\", 2)"
    );
    // `workspace.Name` is the Workspace's name, not this child.
    assert_eq!(luau_of(&w, "named"), "workspace:FindFirstChild(\"Name\")");
    assert_eq!(luau_of(&w, "ping"), "game:GetService(\"ReplicatedStorage\").Remotes.Ping");
    assert_eq!(luau_of(&w, "spaced"), "game:GetService(\"ReplicatedStorage\").Remotes:FindFirstChild(\"Move Me\")");
    assert_eq!(luau_of(&w, "run"), "game:GetService(\"RunService\")");
    assert_eq!(luau_of(&w, "gone"), "nil");
    assert_eq!(path_of(&w, "spaced"), "ReplicatedStorage.Remotes[\"Move Me\"]");
}

#[test]
fn search_finds_by_name_class_tag_and_attribute_within_a_root() {
    let world = fixture();
    let by_name = ask(&world, "search", json!({"query":"part"}));
    assert_eq!(ids(&by_name["nodes"]), ["part1", "part2"]);
    // IsA: a SpawnLocation is a Part; Inner is outside the game.
    assert_eq!(ids(&ask(&world, "search", json!({"class":"Part"}))["nodes"]), ["spawn", "part1", "part2"]);
    assert_eq!(by_name["nodes"][0]["path"], "Workspace.Part");
    assert_eq!(by_name["cursor"], Json::Null);
    assert_eq!(ids(&ask(&world, "search", json!({"class":"BaseRemoteEvent"}))["nodes"]), ["ping", "spaced"]);
    assert_eq!(ids(&ask(&world, "search", json!({"class":"RemoteEvent"}))["nodes"]), ["ping"]);
    assert_eq!(ids(&ask(&world, "search", json!({"tag":"Spawn"}))["nodes"]), ["spawn"]);
    assert_eq!(ids(&ask(&world, "search", json!({"attribute":"Team"}))["nodes"]), ["spawn"]);
    assert_eq!(ids(&ask(&world, "search", json!({"query":"SPAWN","class":"BasePart"}))["nodes"]), ["spawn"]);
    assert_eq!(ids(&ask(&world, "search", json!({"query":"in","root":"nil"}))["nodes"]), ["inner"]);
    assert_eq!(ids(&ask(&world, "search", json!({"query":"ping","root":"rs"}))["nodes"]), ["ping"]);
    assert_eq!(ask(&world, "search", json!({"query":"ping","root":"ws"}))["nodes"], json!([]));
    assert!(read(&world, "search", &json!({})).unwrap_err().contains("Search by"));
    assert!(read(&world, "search", &json!({"query":"x","root":"gone"})).unwrap_err() == GONE);
    assert!(read(&world, "search", &json!({"query": "x".repeat(101)})).is_err());
}

#[test]
fn search_resumes_from_its_cursor_and_stops_at_twenty_thousand_instances() {
    let mut extra = Vec::new();
    for i in 0..45_000 {
        let name = if i % 10_000 == 7 { format!("Needle {i}") } else { format!("Hay {i}") };
        extra.push(json!({"id": format!("h{i}"), "class_name": "Part", "name": name, "parent": "ws", "server_owned": true}));
    }
    let world = world_of(&snapshot(extra));
    let mut found = Vec::new();
    let mut cursor = Json::Null;
    let mut calls = 0;
    let mut scanned = 0;
    let mut worst_ms: f64 = 0.0;
    loop {
        let started = Instant::now();
        let page = ask(&world, "search", json!({"query":"needle","cursor":cursor}));
        worst_ms = worst_ms.max(started.elapsed().as_secs_f64() * 1000.0);
        calls += 1;
        assert!(page["scanned"].as_u64().unwrap() <= SEARCH_SCAN as u64);
        scanned += page["scanned"].as_u64().unwrap();
        found.extend(ids(&page["nodes"]));
        cursor = page["cursor"].clone();
        if cursor.is_null() {
            break;
        }
        assert!(calls < 60);
    }
    assert_eq!(found, ["h7", "h10007", "h20007", "h30007", "h40007"]);
    // A scan covers at most 20 000 instances, so 45 000 take at least three;
    // a slow or busy machine also stops a scan at its 8 ms budget, which
    // takes more. Either way each resumes where the last stopped.
    assert!(calls >= 3, "45 000 instances need at least three scans of 20 000 ({calls})");
    assert!(scanned >= 45_000, "the scans covered {scanned} instances");
    // A full page stops early with a cursor at the next instance.
    let one = ask(&world, "search", json!({"query":"needle","limit":1}));
    assert_eq!(ids(&one["nodes"]), ["h7"]);
    let rest = ask(&world, "search", json!({"query":"needle","limit":1,"cursor":one["cursor"]}));
    assert_eq!(ids(&rest["nodes"]), ["h10007"]);
    eprintln!("explore.search: slowest call over 20 000 instances {worst_ms:.2} ms");
}

#[test]
fn resolve_reads_paths_the_way_people_write_them() {
    let world = fixture();
    for (path, id) in [
        ("workspace.Map[\"Spawn Point\"]", "spawn"),
        ("Workspace.Map['Spawn Point']", "spawn"),
        ("game:GetService(\"ReplicatedStorage\").Remotes.Ping", "ping"),
        ("game.ReplicatedStorage.Remotes[\"Move Me\"]", "spaced"),
        ("ReplicatedStorage.Remotes", "remotes"),
        ("game", "game"),
    ] {
        assert_eq!(ask(&world, "resolve", json!({"path": path}))["id"], id, "{path}");
    }
    assert_eq!(ask(&world, "resolve", json!({"path":"workspace.Map"}))["path"], "Workspace.Map");
    let missing = read(&world, "resolve", &json!({"path":"workspace.Map.Door"})).unwrap_err();
    assert_eq!(missing, "There's nothing called Door in Workspace.Map");
    assert!(read(&world, "resolve", &json!({"path":""})).is_err());
}

#[test]
fn changes_move_with_the_tree_not_with_property_writes() {
    let world = fixture();
    let first = ask(&world, "changes", json!({}));
    let revision = first["revision"].as_u64().unwrap();
    assert!(revision < (1 << 53));
    assert_eq!(ask(&world, "changes", json!({"since": revision}))["changed"], false);
    world.borrow_mut().nodes.data_mut("spawn").unwrap().properties.insert("Transparency".into(), json!(0.5));
    assert_eq!(ask(&world, "changes", json!({"since": revision}))["changed"], false, "a property write");
    world.borrow_mut().nodes.get_mut("spawn").unwrap().name = "Renamed".into();
    assert_eq!(ask(&world, "changes", json!({"since": revision}))["changed"], true, "a rename");
}

#[test]
fn stale_ids_and_old_generations_are_refused_with_why() {
    let world = fixture();
    assert_eq!(read(&world, "node", &json!({"id":"gone"})).unwrap_err(), GONE);
    assert_eq!(read(&world, "children", &json!({"id":"gone"})).unwrap_err(), GONE);
    world.borrow_mut().nodes.get_mut("spawn").unwrap().destroyed = true;
    assert_eq!(read(&world, "node", &json!({"id":"spawn"})).unwrap_err(), GONE);
    assert!(read(&world, "node", &json!({})).is_err());
    assert!(read(&world, "teleport", &json!({})).is_err());
}

fn collector() -> (Arc<LiveOps>, Arc<Mutex<Vec<Json>>>) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let out = lines.clone();
    let live = LiveOps::new(Box::new(move |line| out.lock().unwrap().push(serde_json::from_slice(line).unwrap())));
    (live, lines)
}

#[test]
fn the_live_group_answers_on_the_owner_thread_with_its_generation() {
    let fixture = serde_json::from_str(include_str!("../../../tools/fixtures/rust-rewrite/compact/snapshot.json")).unwrap();
    let mut vm = crate::runtime_owner::Runtime::new(fixture, 32).unwrap();
    let (live, lines) = collector();
    // Only the replies: other groups push their own events between them
    // (the world group's roster on the first frame).
    let replies = |lines: &Mutex<Vec<Json>>| -> Vec<Json> {
        lines.lock().unwrap().iter().filter(|l| l["kind"] == "live_reply").cloned().collect()
    };
    live.submit(json!({"op":"live","id":1,"action":"live.status"}), || true);
    live.submit(json!({"op":"live","id":2,"action":"explore.roots","args":{}}), || true);
    live.poll(&mut vm, true);
    let generation = live_ops::explore::generation();
    {
        let lines = replies(&lines);
        assert_eq!(lines[0]["data"]["explore"], json!(live_ops::explore::CAPABLE));
        assert_eq!(lines[1]["ok"], true, "{}", lines[1]);
        assert_eq!(lines[1]["data"]["gen"], generation);
        assert!(lines[1]["data"]["nodes"].as_array().unwrap().iter().any(|n| n["id"] == NIL_ID));
    }
    // Ids from before a teleport are refused once the session moved on.
    live.end_session();
    assert_eq!(live_ops::explore::generation(), generation + 1);
    live.submit(json!({"op":"live","id":3,"action":"explore.children","args":{"id":"x","gen":generation}}), || true);
    live.poll(&mut vm, true);
    // The scaffold's Runtime::call route answers inside the VM's result envelope.
    let reply = vm.call(json!({"op":"live_explore_roots"})).unwrap();
    assert_eq!((reply["ok"].clone(), reply["values"].clone()), (json!(true), json!([])));
    assert!(reply["data"]["nodes"].is_array());
    live.set_presence_only(true);
    live.submit(json!({"op":"live","id":4,"action":"explore.roots","args":{}}), || true);
    let lines = replies(&lines);
    assert_eq!(lines[2]["error"], "The client moved to another server; reload the explorer");
    assert!(lines[3]["error"].as_str().unwrap().contains("AFK mode"), "{}", lines[3]);
}

// ---------- replays, against the engine ----------

fn vm(snapshot: &Json) -> (Lua, WorldRef) {
    let world = world_of(snapshot);
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    lua.set_app_data(sched.clone());
    scheduler::install(&lua, &sched).unwrap();
    crate::rust_host::install_bindings(&lua, &world).unwrap();
    (lua, world)
}

/// The world as the session's received view holds it: the server's
/// instances without the DataModel.
fn received_view(snapshot: &Json) -> rove_client_core::world::WorldStore {
    let nodes: Vec<Json> = snapshot["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["class_name"] != "DataModel" && n["server_owned"] == true)
        .cloned()
        .collect();
    rove_client_core::world::WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":nodes})).unwrap()
}

/// Dictionary entries in a fixed order: a table's iteration order is not
/// part of what it holds.
fn canonical(value: &Json) -> Json {
    match value {
        Json::Object(map) if map.len() == 1 && map.contains_key("$remote_map") => {
            let mut entries: Vec<Json> = map["$remote_map"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| json!([entry[0].clone(), canonical(&entry[1])]))
                .collect();
            entries.sort_by_key(|entry| entry[0].to_string());
            json!({"$remote_map": entries})
        }
        Json::Object(map) => Json::Object(map.iter().map(|(k, v)| (k.clone(), canonical(v))).collect()),
        Json::Array(items) => Json::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

fn fired(world: &WorldRef) -> Vec<Json> {
    let events = crate::rust_host::remotes::drain_outbound(world);
    events["remote_server_events"].as_array().cloned().unwrap_or_default()
}

#[test]
fn replays_send_exactly_what_the_game_sent_for_every_value_type() {
    crate::net_inspector::forget_ranks();
    let snapshot = snapshot(Vec::new());
    let (lua, world) = vm(&snapshot);
    let store = received_view(&snapshot);
    let view = store.view();
    let cases = [
        "nil, true, false",
        "0, -0, 1, -1, 0.1, 1/3, 2^53, -2^60, 1e300, 5e-324, 123456.789e-30",
        "'', 'plain', 'quote \" back \\\\ nl \\n tab \\t cr \\r', 'nul \\0 then 1', '\\1\\0012', 'é ✓ 漢字', '\\255\\254 not utf8'",
        "{}, {1, 2, 3}, {a = 1, ['two words'] = 2, ['end'] = 3, [''] = 4}, {{1, {2, {3}}}, {x = {y = {z = 'deep'}}}}",
        "Vector3.new(1, 2, 3), Vector3.new(0.1, -2.5, 1e-3), Vector2.new(0.5, 7), Vector3.new(16777217, -3.4e38, 1e-40)",
        "CFrame.new(1, 2, 3), CFrame.new(1, 2, 3) * CFrame.Angles(0.3, 1.2, -0.7), CFrame.lookAt(Vector3.new(0, 5, 0), Vector3.new(10, 0, 3))",
        "Color3.new(0.2, 0.4, 0.6), Color3.fromRGB(255, 128, 1), BrickColor.new('Bright red'), BrickColor.new(1001)",
        "UDim.new(0.5, 10), UDim2.new(1, -20, 0.25, 4), UDim2.fromScale(0.3, 0.7)",
        "Enum.KeyCode.E, Enum.Material.Neon, Enum.HumanoidStateType.Jumping",
        "NumberRange.new(1, 5), Rect.new(1, 2, 3, 4), DateTime.fromUnixTimestampMillis(1766700000123)",
        "buffer.fromstring('\\0\\1binary\\255')",
        "workspace.Map['Spawn Point'], workspace.Part, game:GetService('Workspace'):GetChildren()[2], workspace.Name, game.ReplicatedStorage.Remotes['Move Me']",
        "{part = workspace.Map, list = {workspace.Part, 'x'}}, game:GetService('ReplicatedStorage')",
    ];
    for case in cases {
        lua.load(format!("game:GetService('ReplicatedStorage').Remotes.Ping:FireServer({case})"))
            .exec()
            .unwrap_or_else(|e| panic!("{case}: {e}"));
        let first = fired(&world);
        assert_eq!(first.len(), 1, "{case}");
        let arguments = first[0]["arguments"].as_array().unwrap().clone();
        let call = crate::net_inspector::RemoteCall { kind: "FireServer", ..Default::default() }.replay(&view, "ping", &arguments);
        let source = call.luau.unwrap_or_else(|| panic!("{case}: not replayable: {:?}", call.why));
        lua.load(source.as_str()).exec().unwrap_or_else(|e| panic!("{case}: replay failed: {e}\n{source}"));
        let again = fired(&world);
        assert_eq!(again.len(), 1, "{case}");
        assert_eq!(canonical(&again[0]), canonical(&first[0]), "{case}: the replay sent something else\n{source}");
        assert_eq!(call.args_json.as_ref(), Some(&arguments));
    }
}

#[test]
fn replays_say_why_when_they_cannot_be_exact() {
    crate::net_inspector::forget_ranks();
    let snapshot = snapshot(Vec::new());
    let (lua, world) = vm(&snapshot);
    let store = received_view(&snapshot);
    let view = store.view();
    let replay = |arguments: Vec<Json>| {
        crate::net_inspector::RemoteCall { kind: "FireServer", ..Default::default() }.replay(&view, "ping", &arguments)
    };
    let gone = replay(vec![json!({"$ref": "not-here"})]);
    assert_eq!((gone.luau.is_none(), gone.why.as_deref()), (true, Some("An instance in its arguments is no longer in the game")));
    let outside = replay(vec![json!({"$ref": "inner"})]);
    assert_eq!(outside.why.as_deref(), Some("An instance in its arguments isn't in the game (its parent is nil)"));
    let odd = replay(vec![json!({"$cell_id": {"is_nil": true, "location": [0, 0, 0]}})]);
    assert_eq!(odd.why.as_deref(), Some("One of its arguments (a CellId) can't be written back as Luau"));
    let big = replay(vec![json!("x".repeat(70_000))]);
    assert_eq!(big.why.as_deref(), Some("This call is too large to replay (over 64 KiB as Luau)"));
    let lost = crate::net_inspector::RemoteCall { kind: "FireServer", ..Default::default() }.replay(&view, "not-here", &[]);
    assert_eq!(lost.why.as_deref(), Some("The remote is no longer in the game"));
    // An InvokeServer replay prints what the server returns.
    let invoke = crate::net_inspector::RemoteCall { kind: "InvokeServer", ..Default::default() }.replay(&view, "getdata", &[json!(1)]);
    assert_eq!(invoke.luau.as_deref(), Some("local r = game:GetService(\"ReplicatedStorage\").Remotes.GetData\nprint(r:InvokeServer(1))\n"));
    let _ = (lua, world);
}

#[test]
fn an_unreliable_remote_with_a_spaced_name_replays_through_find_first_child() {
    crate::net_inspector::forget_ranks();
    let snapshot = snapshot(Vec::new());
    let (lua, world) = vm(&snapshot);
    let store = received_view(&snapshot);
    let view = store.view();
    lua.load("game:GetService('ReplicatedStorage').Remotes['Move Me']:FireServer(Vector3.new(1, 2, 3), 0.25)").exec().unwrap();
    let first = fired(&world);
    let arguments = first[0]["arguments"].as_array().unwrap().clone();
    let call = crate::net_inspector::RemoteCall { kind: "FireServer", ..Default::default() }.replay(&view, "spaced", &arguments);
    let source = call.luau.unwrap();
    assert_eq!(source, "local r = game:GetService(\"ReplicatedStorage\").Remotes:FindFirstChild(\"Move Me\")\nr:FireServer(Vector3.new(1, 2, 3), 0.25)\n");
    lua.load(source.as_str()).exec().unwrap();
    assert_eq!(fired(&world), first);
}

#[test]
fn every_datatype_constructor_reads_back_the_same_value() {
    let (lua, world) = vm(&snapshot(Vec::new()));
    let w = world.borrow();
    let tree = WorldTree(&w);
    let encode = |source: &str| -> Json {
        let value: mlua::Value = lua.load(source).eval().unwrap_or_else(|e| panic!("{source}: {e}"));
        crate::rust_host::values::to_json(&lua, &value).unwrap_or_else(|e| panic!("{source}: {e}"))
    };
    for source in [
        "Vector3.new(0.1, -2.5, 1e-3)", "Vector2.new(0.5, 7)", "Vector3int16.new(-32768, 0, 32767)", "Vector2int16.new(5, -6)",
        "Region3int16.new(Vector3int16.new(-1, 2, -3), Vector3int16.new(4, 5, 6))",
        "CFrame.new(1, 2, 3) * CFrame.Angles(0.3, 1.2, -0.7)", "CFrame.fromMatrix(Vector3.new(1, 2, 3), Vector3.new(0, 0, 1), Vector3.new(0, 1, 0))",
        "Color3.fromRGB(255, 128, 1)", "BrickColor.new('Really black')", "UDim.new(0.125, -7)", "UDim2.new(1, -20, 0.25, 4)",
        "Enum.UserInputType.MouseButton1", "NumberRange.new(-1, 1.5)",
        "NumberSequence.new({NumberSequenceKeypoint.new(0, 1), NumberSequenceKeypoint.new(0.5, 0.2, 0.1), NumberSequenceKeypoint.new(1, 0)})",
        "NumberSequenceKeypoint.new(0.25, 3, 0.5)", "ColorSequenceKeypoint.new(0.5, Color3.new(0.1, 0.2, 0.3))",
        "ColorSequence.new({ColorSequenceKeypoint.new(0, Color3.new(1, 0, 0)), ColorSequenceKeypoint.new(1, Color3.new(0, 0, 1))})",
        "Rect.new(1, 2, 3, 4.5)", "Region3.new(Vector3.new(-1, -2, -3), Vector3.new(4, 5, 6))", "Ray.new(Vector3.new(1, 2, 3), Vector3.new(0, -10, 0))",
        "Font.new('rbxasset://fonts/families/GothamSSm.json', Enum.FontWeight.Bold, Enum.FontStyle.Italic)",
        "Faces.new(Enum.NormalId.Top, Enum.NormalId.Front, Enum.NormalId.Left)", "Axes.new(Enum.Axis.X, Enum.Axis.Z)",
        "TweenInfo.new(2, Enum.EasingStyle.Quad, Enum.EasingDirection.Out, 3, true, 0.5)",
        "PhysicalProperties.new(0.7, 0.3, 0.5, 1, 1)", "PhysicalProperties.new(2, 0.4, 0.2, 3, 4, 0.6)",
        "DateTime.fromUnixTimestampMillis(1766700000123)", "buffer.fromstring('\\0\\1binary\\255')",
        "'\\255\\254 not utf8'", "0.1 + 0.2", "-0", "1e300",
    ] {
        let first = encode(source);
        let written = crate::net_inspector::exact_luau(&first, &tree).unwrap_or_else(|e| panic!("{source} -> {first}: {e}"));
        let again = encode(&written);
        assert_eq!(again, first, "{source} was written as {written}");
    }
}

#[test]
fn the_nil_list_is_kept_until_a_change_touches_it() {
    let world = fixture();
    let (first, counting) = nil_ids(&world.borrow());
    assert!(!counting, "a small world is looked through in one go");
    assert_eq!(*first, vec!["loose".to_owned()]);
    // Nothing changed: the same list. A rename elsewhere keeps its contents.
    assert!(Rc::ptr_eq(&first, &nil_ids(&world.borrow()).0));
    world.borrow_mut().nodes.get_mut("spawn").unwrap().name = "Renamed".into();
    assert_eq!(*nil_ids(&world.borrow()).0, vec!["loose".to_owned()]);
    // Parenting an instance to nil adds it; giving a nil instance a parent removes it.
    world.borrow_mut().nodes.get_mut("part2").unwrap().parent = None;
    assert_eq!(*nil_ids(&world.borrow()).0, vec!["loose".to_owned(), "part2".to_owned()]);
    world.borrow_mut().nodes.get_mut("loose").unwrap().parent = Some("ws".into());
    assert_eq!(*nil_ids(&world.borrow()).0, vec!["part2".to_owned()]);
    // Pages of many rows count children in one pass and agree with the child index.
    let w = world.borrow();
    let ids: Vec<String> = w.children_of("ws");
    let mut many: Vec<&str> = ids.iter().map(String::as_str).collect();
    while many.len() <= 40 {
        many.extend(ids.iter().map(String::as_str));
    }
    for counts in [child_counts(&w, &many), counted_in_one_pass(&w, &many)] {
        for id in &ids {
            assert_eq!(counts[id], w.children_of(id).len(), "{id}");
        }
    }
}

#[test]
fn a_big_world_is_looked_through_for_nil_instances_a_slice_at_a_time() {
    // 120 000 instances, 3 000 of them outside the game: no request spends
    // more than its slice on the look, `counting` says it isn't done, and the
    // finished list is exact, with what changed during the look applied.
    let mut extra = Vec::new();
    for i in 0..117_000u32 {
        extra.push(json!({"id": format!("w{i}"), "class_name": "Part", "name": format!("P{i}"), "parent": "ws", "server_owned": true}));
        if i % 39 == 0 {
            extra.push(json!({"id": format!("n{i}"), "class_name": "Part", "name": format!("N{i}"), "parent": null, "server_owned": false}));
        }
    }
    let world = world_of(&snapshot(extra));
    let expected = 1 + 117_000usize.div_ceil(39);
    let mut calls = 0;
    let mut slowest = 0.0f64;
    let mut changed_during = false;
    let roots = loop {
        let started = Instant::now();
        let roots = ask(&world, "roots", json!({}));
        slowest = slowest.max(started.elapsed().as_secs_f64() * 1000.0);
        calls += 1;
        let nil = roots["nodes"].as_array().unwrap().last().unwrap().clone();
        if nil.get("counting").is_none() {
            break roots;
        }
        assert!(nil["children"].as_u64().unwrap() <= expected as u64);
        if !changed_during {
            // A change in the middle of the look: one more instance outside the game.
            world.borrow_mut().nodes.get_mut("part1").unwrap().parent = None;
            changed_during = true;
        }
        assert!(calls < 10_000, "the look never finished");
    };
    let nil = roots["nodes"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(nil["children"].as_u64(), Some(expected as u64 + 1), "{nil}");
    let all = ask(&world, "children", json!({"id": "nil", "limit": 500, "offset": expected - 3}));
    assert!(all.get("counting").is_none());
    assert_eq!(all["total"].as_u64(), Some(expected as u64 + 1));
    assert!(ids(&all["nodes"]).contains(&"part1".to_owned()), "the change made during the look is in the list");
    eprintln!("nil look over 120 000 instances: {calls} roots calls, slowest {slowest:.1} ms (debug build)");
    // Workspace's own count came from the child index.
    assert_eq!(roots["nodes"][0]["children"].as_u64(), Some(5 + 117_000 - 1));
}
