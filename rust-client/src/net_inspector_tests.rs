use super::*;
use serde_json::json;

fn no_refs(_: &str) -> Option<String> {
    None
}

#[test]
fn counters_run_always_but_the_log_formats_nothing_until_it_is_on() {
    reset_for_test();
    let mut described = 0;
    packet(Dir::In, 131, Category::Replication, 100, None, || {
        described += 1;
        ("x".into(), vec![])
    });
    assert_eq!(described, 0, "the summary must not be made while the log is off");
    let stats = handle("stats", &json!({})).unwrap();
    assert_eq!(stats["totals"]["in"]["packets"], 1);
    assert_eq!(stats["totals"]["in"]["bytes"], 100);
    assert_eq!(stats["types"][0]["name"], "ID_DATA");
    assert_eq!(stats["log_size"], 0);
    assert_eq!(handle("log", &json!({})).unwrap()["packets"], json!([]));

    handle("set", &json!({"log": true})).unwrap();
    packet(Dir::Out, 133, Category::Movement, 40, Some(Action::Held), || ("moved".into(), vec![]));
    packet(Dir::In, 131, Category::Remotes, 60, None, || {
        ("RemoteEvent ReplicatedStorage.Buy fired: {1}".into(), vec!["a".into(), "b".into()])
    });
    let log = handle("log", &json!({})).unwrap();
    let rows = log["packets"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["dir"], "out");
    assert_eq!(rows[0]["name"], "ID_PHYSICS");
    assert_eq!(rows[0]["action"], "held");
    assert_eq!(rows[1]["items"], json!(["a", "b"]));
    assert!(rows[0]["seq"].as_u64() < rows[1]["seq"].as_u64());
    // after/limit, direction, category and text filters
    let after = rows[0]["seq"].as_u64().unwrap();
    assert_eq!(handle("log", &json!({"after": after})).unwrap()["packets"].as_array().unwrap().len(), 1);
    assert_eq!(handle("log", &json!({"dir": "out"})).unwrap()["packets"].as_array().unwrap().len(), 1);
    assert_eq!(handle("log", &json!({"category": "remotes"})).unwrap()["packets"].as_array().unwrap().len(), 1);
    assert_eq!(handle("log", &json!({"text": "replicatedstorage"})).unwrap()["packets"].as_array().unwrap().len(), 1);
    assert_eq!(handle("log", &json!({"text": "id_physics"})).unwrap()["packets"].as_array().unwrap().len(), 1);
    assert_eq!(handle("log", &json!({"limit": 1})).unwrap()["packets"][0]["summary"], rows[1]["summary"]);
    assert!(handle("log", &json!({"category": "nope"})).is_err());
    assert!(handle("log", &json!({"dir": "sideways"})).is_err());
    // clear empties the rings, not the counters
    let cleared = handle("clear", &json!({})).unwrap();
    assert_eq!(cleared["log_size"], 0);
    assert_eq!(cleared["totals"]["out"]["packets"], 1);
    assert!(handle("bogus", &json!({})).is_err());
    reset_for_test();
}

#[test]
fn the_log_is_bounded_by_entries_and_bytes() {
    reset_for_test();
    handle("set", &json!({"log": true})).unwrap();
    for i in 0..(LOG_CAPACITY + 250) {
        packet(Dir::In, 131, Category::Replication, 10, None, || (format!("packet {i}"), vec![]));
    }
    let stats = stats();
    assert_eq!(stats["log_size"], LOG_CAPACITY);
    let log = handle("log", &json!({"limit": 1})).unwrap();
    assert_eq!(log["packets"][0]["summary"], format!("packet {}", LOG_CAPACITY + 249));
    // Huge summaries are clipped and the byte cap holds.
    for _ in 0..200 {
        packet(Dir::In, 131, Category::Replication, 10, None, || {
            ("x".repeat(100_000), vec!["y".repeat(100_000); 40])
        });
    }
    let s = state();
    assert!(s.log.bytes <= LOG_BYTES);
    let last = &s.log.items.back().unwrap().1;
    assert!(last.summary.len() <= MAX_SUMMARY + 4);
    assert_eq!(last.items.len(), MAX_ITEMS);
    drop(s);
    reset_for_test();
}

#[test]
fn the_spy_records_only_while_on_and_filters_by_text() {
    reset_for_test();
    let call = |path: &str| RemoteCall {
        dir: Dir::Out,
        kind: "FireServer",
        class: "RemoteEvent".into(),
        path: path.into(),
        args: vec!["1".into(), "\"Sword\"".into()],
        script: Some("Players.LocalPlayer.PlayerScripts.Shop".into()),
        request_id: None,
        blocked: false,
        ..Default::default()
    };
    remote_call(call("ReplicatedStorage.Events.Buy"));
    assert_eq!(handle("spy", &json!({})).unwrap()["calls"], json!([]));
    handle("set", &json!({"spy": true})).unwrap();
    remote_call(call("ReplicatedStorage.Events.Buy"));
    remote_call(call("ReplicatedStorage.Events.Sell"));
    let spy = handle("spy", &json!({})).unwrap();
    assert_eq!(spy["enabled"], true);
    assert_eq!(spy["calls"].as_array().unwrap().len(), 2);
    assert_eq!(spy["calls"][0]["args"], json!(["1", "\"Sword\""]));
    assert_eq!(spy["calls"][0]["script"], "Players.LocalPlayer.PlayerScripts.Shop");
    assert_eq!(handle("spy", &json!({"text": "sell"})).unwrap()["calls"].as_array().unwrap().len(), 1);
    assert_eq!(handle("spy", &json!({"text": "sword"})).unwrap()["calls"].as_array().unwrap().len(), 2);
    let last = spy["seq"].as_u64().unwrap();
    // Off holds nothing: the calls kept so far are released, later ones are not recorded.
    handle("set", &json!({"spy": false})).unwrap();
    remote_call(call("ReplicatedStorage.Events.Buy"));
    assert_eq!(handle("spy", &json!({})).unwrap()["calls"].as_array().unwrap().len(), 0);
    {
        let s = state();
        assert_eq!((s.spy.items.capacity(), s.spy.bytes), (0, 0));
    }
    // Sequence numbers go on, so a reader's `after` stays valid.
    handle("set", &json!({"spy": true})).unwrap();
    remote_call(call("ReplicatedStorage.Events.Buy"));
    assert_eq!(handle("spy", &json!({})).unwrap()["calls"][0]["seq"].as_u64(), Some(last + 1));
    reset_for_test();
}

#[test]
fn switching_the_log_off_or_clearing_releases_its_memory() {
    reset_for_test();
    handle("set", &json!({"log": true})).unwrap();
    for i in 0..500 {
        packet(Dir::In, 131, Category::Replication, 10, None, || (format!("packet {i}"), vec!["item".into()]));
    }
    assert!(stats()["memory_bytes"].as_u64().unwrap() > 0);
    handle("clear", &json!({})).unwrap();
    assert_eq!(state().log.items.capacity(), 0);
    packet(Dir::In, 131, Category::Replication, 10, None, || ("again".into(), vec![]));
    assert_eq!(stats()["log_size"], 1);
    let stats = handle("set", &json!({"log": false})).unwrap();
    assert_eq!((stats["log_size"].as_u64(), stats["memory_bytes"].as_u64()), (Some(0), Some(0)));
    assert_eq!(state().log.items.capacity(), 0);
    let mut described = false;
    packet(Dir::In, 131, Category::Replication, 10, None, || {
        described = true;
        ("off".into(), vec![])
    });
    assert!(!described);
    assert_eq!(state().log.items.capacity(), 0);
    reset_for_test();
}

#[test]
fn an_emptied_hold_queue_gives_its_storage_back() {
    let mut queue = HoldQueue::default();
    let now = Instant::now();
    for i in 0..1000u32 {
        let _ = queue.push(now, 10, false, i);
    }
    assert!(queue.capacity() >= 1000);
    assert_eq!(queue.due(now, None).len(), 1000);
    assert_eq!(queue.capacity(), 0);
    for i in 0..1000u32 {
        let _ = queue.push(now, 10, true, i);
    }
    assert_eq!(queue.drain_all().len(), 1000);
    assert_eq!(queue.capacity(), 0);
}

#[test]
fn values_format_as_luau_and_compact_text() {
    let refs = |id: &str| (id == "1:5").then(|| "Workspace.Map[\"Spawn Point\"]".to_owned());
    let v = json!({"$vector3": [1.0, 2.5, -3.0]});
    assert_eq!(format_value(&v, &no_refs, false), "(1, 2.5, -3)");
    assert_eq!(format_value(&v, &no_refs, true), "Vector3.new(1, 2.5, -3)");
    let args = json!([{"$remote_variant": {"type": 12, "value": 1}}, {"$remote_variant": {"type": 2, "value": "Sword"}}]);
    assert_eq!(format_value(&args, &no_refs, true), "{1, \"Sword\"}");
    assert_eq!(
        format_value(&json!({"$remote_map": [["Coins", 5], ["a b", true]]}), &no_refs, true),
        "{Coins = 5, [\"a b\"] = true}"
    );
    assert_eq!(format_value(&json!({"$remote_array": [1, 2]}), &no_refs, true), "{1, 2}");
    assert_eq!(format_value(&json!({"$ref": "1:5"}), &refs, false), "Workspace.Map[\"Spawn Point\"]");
    assert_eq!(format_value(&json!({"$ref": "1:5"}), &refs, true), "workspace.Map[\"Spawn Point\"]");
    assert_eq!(format_value(&json!({"$ref": "9:9"}), &refs, false), "<9:9>");
    let cf = json!({"$cframe": {"position": [1, 2, 3], "rotation": [1, 0, 0, 0, 1, 0, 0, 0, 1]}});
    assert_eq!(format_value(&cf, &no_refs, true), "CFrame.new(1, 2, 3)");
    assert_eq!(format_value(&cf, &no_refs, false), "CFrame(1, 2, 3)");
    let untagged = json!({"position": [1, 2, 3], "rotation_id": 2, "packed_rotation": null});
    assert_eq!(format_value(&untagged, &no_refs, false), "CFrame(1, 2, 3)");
    assert_eq!(
        format_value(&json!({"$enum": {"type": "Material", "value": 256}}), &no_refs, true),
        "Enum.Material.Plastic"
    );
    assert_eq!(format_value(&json!("a\"b\n"), &no_refs, true), "\"a\\\"b\\n\"");
    assert_eq!(format_value(&json!(null), &no_refs, true), "nil");
    assert_eq!(format_value(&json!(0.1 + 0.2), &no_refs, true), "0.3");
    assert_eq!(format_value(&json!({"$number": "inf"}), &no_refs, true), "math.huge");
    // A datatype's components that aren't finite (a FireServer may send them).
    assert_eq!(
        format_value(&json!({"$vector3": [{"$nan": "ffc00000"}, {"$number": "-inf"}, 2.0]}), &no_refs, true),
        "Vector3.new(0/0, -math.huge, 2)"
    );
    assert_eq!(format_value(&json!({"$nan": "7ff8000000000001"}), &no_refs, false), "0/0");
    assert_eq!(format_value(&json!({"x": 1, "a b": 2}), &no_refs, true), "{[\"a b\"] = 2, x = 1}");
    let long: Vec<i32> = (0..20).collect();
    assert_eq!(format_value(&json!(long), &no_refs, true), "{0, 1, 2, 3, 4, 5, 6, 7, … 12 more}");
    // Deep nesting stops.
    let mut deep = json!(1);
    for _ in 0..20 {
        deep = json!([deep]);
    }
    assert!(format_value(&deep, &no_refs, true).contains('…'));
    assert!(format_value(&json!("x".repeat(5000)), &no_refs, true).len() < 200);
}

#[test]
fn paths_normalize_and_become_luau() {
    assert_eq!(normalize_path("ReplicatedStorage.Events.Buy").unwrap(), "ReplicatedStorage.Events.Buy");
    assert_eq!(normalize_path("game.ReplicatedStorage.Events.Buy").unwrap(), "ReplicatedStorage.Events.Buy");
    assert_eq!(
        normalize_path("game:GetService(\"ReplicatedStorage\").Events[\"Buy Item\"]").unwrap(),
        "ReplicatedStorage.Events[\"Buy Item\"]"
    );
    assert_eq!(normalize_path("workspace.Map.Remote").unwrap(), "Workspace.Map.Remote");
    assert!(normalize_path("").is_err());
    assert!(normalize_path("A[\"unclosed").is_err());
    assert_eq!(luau_path("ReplicatedStorage.Events[\"Buy Item\"]"), "game:GetService(\"ReplicatedStorage\").Events[\"Buy Item\"]");
    assert_eq!(luau_path("Workspace.Part"), "workspace.Part");
    assert!(path_within("ReplicatedStorage.Events.Buy", "ReplicatedStorage.Events"));
    assert!(path_within("ReplicatedStorage.Events[\"x y\"]", "ReplicatedStorage.Events"));
    assert!(path_within("ReplicatedStorage.Events", "ReplicatedStorage.Events"));
    assert!(!path_within("ReplicatedStorage.EventsOld.Buy", "ReplicatedStorage.Events"));
    assert_eq!(payload_id(&[131, 1]), 131);
    let mut stamped = vec![27u8];
    stamped.extend([0; 16]);
    stamped.push(133);
    assert_eq!(payload_id(&stamped), 133);
    assert_eq!(packet_name(161), "ID_INSTANCE_STATE");
}

#[test]
fn controls_never_touch_the_connections_own_traffic() {
    reset_for_test();
    let all: serde_json::Map<String, Value> = CONTROLLABLE.iter().map(|c| (c.as_str().to_owned(), json!(true))).collect();
    handle("control", &json!({"freeze": true, "block": all, "hold_seconds": 30, "delay_ms": 500,
        "block_remote": "game:GetService('ReplicatedStorage').Events"})).unwrap();
    let mut queue = HoldQueue::<u32>::default();
    queue.push(Instant::now(), 10, true, 1);
    for c in CATEGORIES {
        if c.is_controllable() {
            assert!(blocks(c), "{c:?} should be blocked");
            assert!(must_hold(c, &queue));
        } else {
            // keepalive, pings, acks, login, time sync, markers, focus
            assert!(!blocks(c), "{c:?} must never be blocked");
            assert!(!must_hold(c, &queue), "{c:?} must never be held");
        }
    }
    assert!(remote_blocked("ReplicatedStorage.Events.Buy"));
    assert!(!remote_blocked("ReplicatedStorage.Other"));
    let controls = controls();
    assert_eq!(controls["freeze"], true);
    assert_eq!(controls["block"]["remotes"], true);
    assert_eq!(controls["block_remotes"], json!(["ReplicatedStorage.Events"]));
    assert_eq!(controls["hold"]["delay_ms"], 500);
    assert!(controls["hold"]["remaining_ms"].as_u64().unwrap() > 29_000);
    // A bad field changes nothing, a good one only itself.
    assert!(handle("control", &json!({"block": {"connection": true}})).is_err());
    assert!(handle("control", &json!({"block": {"movement": false}, "ignore": {"keepalive": true}})).is_err());
    assert!(blocks(Category::Movement));
    assert!(handle("control", &json!({"hold_seconds": 1000})).is_err());
    assert!(handle("control", &json!({"delay_ms": -5})).is_err());
    handle("control", &json!({"freeze": false, "block": {"movement": false}})).unwrap();
    assert!(!blocks(Category::Movement));
    assert!(blocks(Category::Physics));
    handle("control", &json!({"unblock_remote": "ReplicatedStorage.Events"})).unwrap();
    assert!(!remote_blocked("ReplicatedStorage.Events.Buy"));
    // freeze only stops movement
    handle("control", &json!({"reset": true})).unwrap();
    handle("control", &json!({"freeze": true})).unwrap();
    assert!(blocks(Category::Movement));
    assert!(!blocks(Category::Physics) && !blocks(Category::Remotes));
    handle("control", &json!({"reset": true})).unwrap();
    for c in CATEGORIES {
        assert!(!blocks(c));
    }
    assert_eq!(hold_policy(), None);
    reset_for_test();
}

#[test]
fn ignore_switches_and_reset() {
    reset_for_test();
    assert!(!ignores(Ignore::OtherPhysics));
    handle("control", &json!({"ignore": {"other_physics": true}})).unwrap();
    assert!(ignores(Ignore::OtherPhysics));
    assert!(!ignores(Ignore::OtherAnimation));
    let c = handle("control", &json!({"ignore": {"other_animation": true}})).unwrap();
    assert_eq!(c["ignore"], json!({"other_physics": true, "other_animation": true}));
    handle("control", &json!({"reset": true})).unwrap();
    assert!(!ignores(Ignore::OtherPhysics) && !ignores(Ignore::OtherAnimation));
    reset_for_test();
}

#[test]
fn the_hold_queue_releases_in_order_and_follows_policy_changes() {
    let t0 = Instant::now();
    let mut q = HoldQueue::<u32>::default();
    for i in 0..5 {
        q.push(t0 + Duration::from_millis(i * 10), 100, i % 2 == 0, i as u32);
    }
    assert_eq!(q.len(), 5);
    assert_eq!(q.bytes(), 500);
    let delay = Some(HoldPolicy { until: None, delay: Duration::from_millis(100) });
    assert!(q.due(t0 + Duration::from_millis(50), delay).is_empty());
    assert_eq!(q.due(t0 + Duration::from_millis(125), delay), vec![0, 1, 2]);
    // A hold "until" keeps everything until it passes.
    let until = Some(HoldPolicy { until: Some(t0 + Duration::from_secs(5)), delay: Duration::ZERO });
    assert!(q.due(t0 + Duration::from_secs(1), until).is_empty());
    // The policy ends: everything left goes, in order.
    assert_eq!(q.due(t0 + Duration::from_secs(1), None), vec![3, 4]);
    assert!(q.is_empty());
    assert_eq!(q.bytes(), 0);
    // Submission times never go back, so order holds even with a skewed clock.
    q.push(t0 + Duration::from_secs(2), 1, true, 10);
    q.push(t0, 1, true, 11);
    assert_eq!(q.due(t0 + Duration::from_secs(2), Some(HoldPolicy { until: None, delay: Duration::ZERO })), vec![10, 11]);
}

#[test]
fn a_full_hold_queue_drops_old_datagrams_first_and_never_reliable_messages() {
    let t0 = Instant::now();
    let mut q = HoldQueue::<usize>::default();
    let mut dropped = Vec::new();
    for i in 0..HOLD_MAX_PACKETS + 10 {
        let (release, lost) = q.push(t0, 10, i % 3 == 0, i);
        assert!(release.is_empty());
        dropped.extend(lost);
    }
    assert_eq!(q.len(), HOLD_MAX_PACKETS);
    assert_eq!(dropped.len(), 10);
    assert!(dropped.iter().all(|i| i % 3 != 0), "only unreliable datagrams are dropped");
    // Only reliable messages over the limit: everything is released at once.
    let mut r = HoldQueue::<usize>::default();
    let mut released = Vec::new();
    for i in 0..HOLD_MAX_PACKETS + 1 {
        let (release, lost) = r.push(t0, 1, true, i);
        assert!(lost.is_empty());
        released.extend(release);
    }
    assert_eq!(released.len(), HOLD_MAX_PACKETS + 1);
    assert!(released.windows(2).all(|w| w[0] + 1 == w[1]));
    assert!(r.is_empty());
}

#[test]
fn a_timed_hold_ends_by_itself() {
    reset_for_test();
    handle("control", &json!({"hold_seconds": 0.05})).unwrap();
    assert!(hold_policy().is_some());
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(hold_policy(), None);
    assert_eq!(controls()["hold"]["active"], false);
    handle("control", &json!({"delay_ms": 250})).unwrap();
    assert_eq!(hold_policy().unwrap().delay, Duration::from_millis(250));
    handle("control", &json!({"delay_ms": 0})).unwrap();
    assert_eq!(hold_policy(), None);
    reset_for_test();
}

#[test]
fn rates_come_from_samples() {
    reset_for_test();
    tick();
    packet(Dir::In, 131, Category::Replication, 1000, None, || (String::new(), vec![]));
    std::thread::sleep(Duration::from_millis(220));
    tick();
    let rates = stats()["rates"].clone();
    assert!(rates["in_pps"].as_f64().unwrap() > 0.0);
    assert!(rates["in_bps"].as_f64().unwrap() > 1000.0);
    reset_for_test();
}

fn received(nodes: serde_json::Value) -> rove_client_core::world::WorldStore {
    rove_client_core::world::WorldStore::from_snapshot(&json!({"version": 1, "sequence": 1, "nodes": nodes})).unwrap()
}

fn spy_world() -> rove_client_core::world::WorldStore {
    received(json!([
        {"id": "rs", "class_name": "ReplicatedStorage", "name": "ReplicatedStorage", "parent": "dm"},
        {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "dm"},
        {"id": "events", "class_name": "Folder", "name": "Events", "parent": "rs"},
        {"id": "buy", "class_name": "RemoteEvent", "name": "Buy", "parent": "events"},
        {"id": "buy2", "class_name": "RemoteEvent", "name": "Buy", "parent": "events"},
        {"id": "changed", "class_name": "RemoteEvent", "name": "Changed", "parent": "events"},
        {"id": "ask", "class_name": "RemoteFunction", "name": "Ask", "parent": "events"},
        {"id": "door", "class_name": "Part", "name": "Door", "parent": "ws"},
        {"id": "loose", "class_name": "Part", "name": "Loose", "parent": null},
    ]))
}

#[test]
fn outgoing_calls_carry_a_replay_and_typed_arguments_and_incoming_ones_say_why_not() {
    reset_for_test();
    let store = spy_world();
    let view = store.view();
    handle("set", &json!({"spy": true})).unwrap();
    let arguments = vec![json!("Sword"), json!(3), json!({"$ref": "door"}), json!({"$remote_map": [["count", 2]]})];
    remote_call(RemoteCall {
        dir: Dir::Out, kind: "FireServer", class: "RemoteEvent".into(), path: "ReplicatedStorage.Events.Buy".into(),
        args: vec!["\"Sword\"".into()], ..Default::default()
    }.replay(&view, "buy", &arguments));
    remote_call(RemoteCall {
        dir: Dir::In, kind: "OnClientEvent", class: "RemoteEvent".into(), path: "ReplicatedStorage.Events.Buy".into(),
        ..Default::default()
    }.incoming(&[json!("ok")]));
    remote_call(RemoteCall {
        dir: Dir::Out, kind: "Reply", class: "RemoteFunction".into(), path: "ReplicatedStorage.Events.Ask".into(),
        ..Default::default()
    }.incoming(&[]));
    remote_call(RemoteCall {
        dir: Dir::Out, kind: "FireServer", class: "RemoteEvent".into(), path: "ReplicatedStorage.Events.Buy".into(),
        blocked: true, ..Default::default()
    }.replay(&view, "buy", &[]));
    let calls = handle("spy", &json!({})).unwrap()["calls"].clone();
    assert_eq!(calls[0]["replayable"], true);
    assert!(calls[0].get("why").is_none());
    assert_eq!(calls[0]["args_json"], json!(arguments));
    assert_eq!(calls[1]["replayable"], false);
    assert_eq!(calls[1]["why"], "The server sent this call; only calls this client makes can be replayed");
    assert_eq!(calls[1]["args_json"], json!(["ok"]));
    assert_eq!(calls[2]["why"], "This is the client's answer to the server's own call");
    assert_eq!((calls[3]["replayable"].clone(), calls[3]["why"].clone()), (json!(false), json!("Rove's network controls blocked this call")));
    // spy_get gives the row and its Luau; `luau` stays out of the polled rows.
    assert!(calls[0].get("luau").is_none());
    let seq = calls[0]["seq"].as_u64().unwrap();
    let got = handle("spy_get", &json!({"seq": seq})).unwrap();
    assert_eq!(got["call"]["seq"], seq);
    assert_eq!(
        got["luau"],
        "local r = game:GetService(\"ReplicatedStorage\").Events.Buy\nr:FireServer(\"Sword\", 3, workspace.Door, {count = 2})\n"
    );
    assert_eq!(handle("spy_get", &json!({"seq": seq + 1}))
        .unwrap()["luau"], serde_json::Value::Null);
    assert!(handle("spy_get", &json!({"seq": 999_999})).unwrap_err().contains("no longer"));
    assert!(handle("spy_get", &json!({})).is_err());
    reset_for_test();
}

#[test]
fn replay_paths_find_the_very_remote_past_twins_and_member_names() {
    reset_for_test();
    let store = spy_world();
    let view = store.view();
    let tree = ViewTree(&view);
    assert_eq!(luau_of(&tree, "buy", false).unwrap(), "game:GetService(\"ReplicatedStorage\").Events.Buy");
    assert_eq!(
        luau_of(&tree, "buy2", false).unwrap(),
        "(function(p, n, k) for _, c in p:GetChildren() do if c.Name == n then k -= 1 if k == 0 then return c end end end end)(game:GetService(\"ReplicatedStorage\").Events, \"Buy\", 2)"
    );
    assert_eq!(luau_of(&tree, "changed", false).unwrap(), "game:GetService(\"ReplicatedStorage\").Events:FindFirstChild(\"Changed\")");
    assert_eq!(luau_of(&tree, "ws", false).unwrap(), "workspace");
    assert_eq!(luau_of(&tree, "loose", false), Err(PathError::Nil));
    assert_eq!(luau_of(&tree, "nowhere", false), Err(PathError::Gone));
    assert!(luau_of(&tree, "loose", true).unwrap().starts_with("(function() for _, i in getnilinstances()"));
    let invoke = replay_source(&tree, "InvokeServer", "ask", &[json!(true)]).unwrap();
    assert_eq!(invoke, "local r = game:GetService(\"ReplicatedStorage\").Events.Ask\nprint(r:InvokeServer(true))\n");
    assert_eq!(replay_source(&tree, "OnClientEvent", "ask", &[]).unwrap_err(), NOT_REPLAYABLE_INCOMING);
    reset_for_test();
}

#[test]
fn replay_paths_count_twins_by_the_names_replicated_instances_hold_as_properties() {
    // A real server's instances mostly carry their name as the Name property
    // (Crossroads: ReplicatedStorage.DefaultChatSystemChatEvents among five
    // Folders, GetInitDataRequest among three RemoteFunctions). Their places
    // among same-named siblings are counted by that name, not by their class.
    reset_for_test();
    forget_ranks();
    let store = received(json!([
        {"id": "rs", "class_name": "ReplicatedStorage", "parent": "dm", "properties": {"Name": "ReplicatedStorage"}},
        {"id": "f1", "class_name": "Folder", "parent": "rs", "properties": {"Name": "Assets"}},
        {"id": "f2", "class_name": "Folder", "parent": "rs", "properties": {"Name": "Shared"}},
        {"id": "f3", "class_name": "Folder", "parent": "rs", "properties": {"Name": "Shared"}},
        {"id": "chat", "class_name": "Folder", "parent": "rs", "properties": {"Name": "DefaultChatSystemChatEvents"}},
        {"id": "f5", "class_name": "Folder", "parent": "rs", "properties": {"Name": "Remotes"}},
        {"id": "say", "class_name": "RemoteEvent", "parent": "chat", "properties": {"Name": "SayMessageRequest"}},
        {"id": "get", "class_name": "RemoteFunction", "parent": "chat", "properties": {"Name": "GetInitDataRequest"}},
        {"id": "mute", "class_name": "RemoteFunction", "parent": "chat", "properties": {"Name": "MutePlayerRequest"}},
        {"id": "unmute", "class_name": "RemoteFunction", "parent": "chat", "properties": {"Name": "UnMutePlayerRequest"}},
        {"id": "plain", "class_name": "Folder", "parent": "rs"},
    ]));
    let view = store.view();
    let tree = ViewTree(&view);
    assert_eq!(
        luau_of(&tree, "get", false).unwrap(),
        "game:GetService(\"ReplicatedStorage\").DefaultChatSystemChatEvents.GetInitDataRequest"
    );
    assert_eq!(
        replay_source(&tree, "InvokeServer", "get", &[]).unwrap(),
        "local r = game:GetService(\"ReplicatedStorage\").DefaultChatSystemChatEvents.GetInitDataRequest\nprint(r:InvokeServer())\n"
    );
    // Real twins still get their place, by name.
    assert_eq!(luau_of(&tree, "f2", false).unwrap(), "game:GetService(\"ReplicatedStorage\").Shared");
    assert_eq!(
        luau_of(&tree, "f3", false).unwrap(),
        "(function(p, n, k) for _, c in p:GetChildren() do if c.Name == n then k -= 1 if k == 0 then return c end end end end)(game:GetService(\"ReplicatedStorage\"), \"Shared\", 2)"
    );
    // An instance never renamed is named after its class.
    assert_eq!(luau_of(&tree, "plain", false).unwrap(), "game:GetService(\"ReplicatedStorage\").Folder");
    forget_ranks();
    reset_for_test();
}

#[test]
fn replays_write_nan_bits_faces_waypoints_and_nil_slots_back_exactly() {
    let store = spy_world();
    let view = store.view();
    let tree = ViewTree(&view);
    let replay = |arguments: Vec<serde_json::Value>| replay_source(&tree, "FireServer", "buy", &arguments);
    let call = |body: &str| format!("local r = game:GetService(\"ReplicatedStorage\").Events.Buy\nr:FireServer({body})\n");
    // A NaN keeps its bits; an infinity is math.huge.
    assert_eq!(
        replay(vec![json!({"$nan": "7ff8000000000001"}), json!({"$number": "-inf"})]).unwrap(),
        call("buffer.readf64(buffer.fromstring(\"\\001\\000\\000\\000\\000\\000\\248\\127\"), 0), -math.huge")
    );
    assert_eq!(
        replay(vec![json!({"$vector3": [{"$nan": "ffc00000"}, 1.5, {"$number": "inf"}]})]).unwrap(),
        call("Vector3.new(buffer.readf32(buffer.fromstring(\"\\000\\000\\192\\255\"), 0), 1.5, math.huge)")
    );
    // A Font with Font.fromEnum's face is made by Font.fromEnum; one with
    // another face can't be made again.
    assert_eq!(
        replay(vec![json!({"$font": {"family": "rbxasset://fonts/families/SourceSansPro.json", "weight": 400, "style": 0,
            "cached_face_id": "rbxasset://fonts/SourceSansPro-Regular.ttf"}})]).unwrap(),
        call("Font.fromEnum(Enum.Font.SourceSans)")
    );
    assert_eq!(
        replay(vec![json!({"$font": {"family": "rbxasset://fonts/families/SourceSansPro.json", "weight": 400, "style": 0,
            "cached_face_id": "rbxassetid://1234"}})]).unwrap_err(),
        "One of its arguments (a Font) can't be written back as Luau"
    );
    assert_eq!(
        replay(vec![json!({"$font": {"family": "rbxasset://fonts/families/Arial.json", "weight": 700, "style": 1}})]).unwrap(),
        call("Font.new(\"rbxasset://fonts/families/Arial.json\", Enum.FontWeight:FromValue(700), Enum.FontStyle:FromValue(1))")
    );
    // A PathWaypoint, its label from the VM's hex.
    assert_eq!(
        replay(vec![json!({"$path_waypoint": {"position": [1.0, 2.0, 3.0], "action": 1, "label_hex": "6a756d70"}})]).unwrap(),
        call("PathWaypoint.new(Vector3.new(1, 2, 3), Enum.PathWaypointAction.Jump, \"jump\")")
    );
    // PhysicalProperties' empty value is the one PhysicalProperties.new(nil) gives.
    assert_eq!(replay(vec![json!({"$physical_properties": [0, 0, 0, 0, 0, 0]})]).unwrap(), call("PhysicalProperties.new(nil)"));
    // A function, thread or proxy went out as nil: where `nil` would drop the
    // slot (a dictionary's value, a list's end) a function stands in for it.
    assert_eq!(
        replay(vec![json!({"$remote_map": [["f", null]]}), json!({"$remote_array": [1, null, 3, null]}), json!(null)]).unwrap(),
        call("{f = function() end}, {1, nil, 3, function() end}, nil")
    );
}

#[test]
fn enum_items_show_their_names_and_unknown_values_stay_findable() {
    assert_eq!(format_value(&json!({"$enum": {"type": "KeyCode", "value": 101, "name": "E"}}), &no_refs, false), "Enum.KeyCode.E");
    assert_eq!(format_value(&json!({"$enum": {"type": "Material", "value": 99_999}}), &no_refs, true), "Enum.Material:FromValue(99999)");
    assert_eq!(format_value(&json!({"$enum": {"type": "Material", "value": 99_999}}), &no_refs, false), "Enum.Material[99999]");
}

#[test]
fn exact_luau_writes_strings_and_numbers_byte_for_byte() {
    assert_eq!(lua_string(b"plain"), "\"plain\"");
    assert_eq!(lua_string(b"q\"b\\n\nt\tr\r"), "\"q\\\"b\\\\n\\nt\\tr\\r\"");
    // Three digits, so a following digit can't join the escape.
    assert_eq!(lua_string(b"\x01" as &[u8]).as_str(), "\"\\001\"");
    assert_eq!(lua_string(b"\x012"), "\"\\0012\"");
    assert_eq!(lua_string(b"\x00\x7f"), "\"\\000\\127\"");
    assert_eq!(lua_string("é✓".as_bytes()), "\"é✓\"");
    assert_eq!(lua_string(&[0xff, b'a', 0xc3]), "\"\\255a\\195\"");
    for n in [0.1, 1.0 / 3.0, 2f64.powi(53), -(2f64.powi(60)), 1e300, 5e-324, 123456.789, -0.5, 1e16, 9.999e15, 1e-5, 9e-6] {
        let text = lua_number(n);
        assert_eq!(text.parse::<f64>().unwrap(), n, "{n} -> {text}");
    }
    assert_eq!(lua_number(-0.0), "-0");
    assert_eq!((lua_number(f64::NAN).as_str(), lua_number(f64::INFINITY).as_str()), ("0/0", "math.huge"));
    // Float32 components keep their short form only when it reads back the same.
    assert_eq!(lua_float(0.1f32 as f64), "0.1");
    assert_eq!(lua_float(0.1), "0.1");
    assert_eq!(lua_float(1.0 / 3.0), lua_number(1.0 / 3.0));
    assert!(is_lua_name("Buy") && !is_lua_name("end") && !is_lua_name("two words") && !is_lua_name("continue"));
}

#[test]
fn the_ignore_list_keeps_chatty_remotes_out_and_counts_them() {
    reset_for_test();
    handle("set", &json!({"spy": true})).unwrap();
    let call = |path: &str| RemoteCall { dir: Dir::Out, kind: "FireServer", path: path.into(), ..Default::default() };
    let stats = handle("set", &json!({"spy_ignore": ["game:GetService(\"ReplicatedStorage\").Mouse", "workspace.Effects"]})).unwrap();
    assert_eq!(stats["spy_ignore"], json!(["ReplicatedStorage.Mouse", "Workspace.Effects"]));
    assert!(!spy_wants("ReplicatedStorage.Mouse"));
    assert!(!spy_wants("Workspace.Effects.Spark"), "a folder covers what is in it");
    assert!(spy_wants("ReplicatedStorage.MouseClick"));
    remote_call(call("ReplicatedStorage.Mouse"));
    remote_call(call("Workspace.Effects[\"Big Bang\"]"));
    remote_call(call("ReplicatedStorage.Buy"));
    let spy = handle("spy", &json!({})).unwrap();
    assert_eq!(spy["calls"].as_array().unwrap().len(), 1);
    assert_eq!(stats_now()["spy_ignored"], 2);
    // The list is the whole current set: sending a shorter one replaces it.
    handle("set", &json!({"spy_ignore": []})).unwrap();
    assert!(spy_wants("ReplicatedStorage.Mouse"));
    let too_many: Vec<String> = (0..=MAX_SPY_IGNORES).map(|i| format!("ReplicatedStorage.R{i}")).collect();
    assert!(handle("set", &json!({"spy_ignore": too_many})).is_err());
    assert!(handle("set", &json!({"spy_ignore": ["ReplicatedStorage.A", ""]})).is_err());
    assert_eq!(stats_now()["spy_ignore"], json!([]), "a bad list changes nothing");
    assert!(handle("set", &json!({"spy_ignore": "x"})).is_err());
    reset_for_test();
}

fn stats_now() -> serde_json::Value {
    handle("stats", &json!({})).unwrap()
}

#[test]
fn replay_sources_and_typed_arguments_count_in_the_ring_and_stay_bounded() {
    reset_for_test();
    handle("set", &json!({"spy": true})).unwrap();
    let store = spy_world();
    let view = store.view();
    let big = json!("y".repeat(15_000));
    for _ in 0..400 {
        remote_call(RemoteCall { dir: Dir::Out, kind: "FireServer", path: "ReplicatedStorage.Events.Buy".into(), ..Default::default() }
            .replay(&view, "buy", std::slice::from_ref(&big)));
    }
    let s = state();
    assert!(s.spy.bytes <= SPY_BYTES);
    // Each call holds ~15 KB of Luau and ~15 KB of typed arguments.
    assert!(s.spy.items.len() < 80, "{}", s.spy.items.len());
    let last = &s.spy.items.back().unwrap().1;
    assert!(last.call.luau.as_ref().unwrap().len() > 15_000);
    assert!(last.typed_bytes > 15_000 && last.typed_bytes <= MAX_ARGS_JSON);
    drop(s);
    // Typed arguments over 16 KiB are left out; the replay still works up to 64 KiB.
    let bigger = json!("z".repeat(20_000));
    remote_call(RemoteCall { dir: Dir::Out, kind: "FireServer", path: "ReplicatedStorage.Events.Buy".into(), ..Default::default() }
        .replay(&view, "buy", std::slice::from_ref(&bigger)));
    let rows = handle("spy", &json!({"limit": 1})).unwrap()["calls"].clone();
    assert!(rows[0].get("args_json").is_none());
    assert_eq!(rows[0]["replayable"], true);
    reset_for_test();
}
