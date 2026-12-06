use super::*;
#[path = "joint_pose_runtime_tests.rs"]
mod joint_pose_tests;
#[path = "actor_animation_loading_tests.rs"]
mod animation_loading_tests;

fn setup() -> (Lua, WorldRef, SharedTableRegistry) {
    let snapshot = json!({
        "version":1,"sequence":0,
        "services":{"Workspace":"workspace","RunService":"run"},
        "nodes":[
            {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{}},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}},
            {"id":"run","class_name":"RunService","name":"RunService","parent":"game","properties":{}},
            {"id":"worker","class_name":"Actor","name":"worker","parent":"workspace","properties":{}},
            {"id":"other","class_name":"Actor","name":"other","parent":"workspace","properties":{}}
        ]
    });
    let world = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    scheduler::install(&lua, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
    super::super::install_bindings(&lua, &world).unwrap();
    let pool = SharedTableRegistry::default();
    shared_tables::install(&lua, &world, pool.clone()).unwrap();
    install(&lua, &world, pool.clone()).unwrap();
    (lua, world, pool)
}

fn advance(lua: &Lua, world: &WorldRef, pool: &SharedTableRegistry) -> Json {
    step(lua, world, pool, Duration::from_millis(30)).unwrap()
}

#[test]
fn catalog_source_below_actor_causes_automatic_vm_startup() {
    let snapshot = json!({
        "version":1,"sequence":0,
        "services":{"Workspace":"workspace"},
        "script_sources":{"reader":{"source":"script:SetAttribute('Started',true); task.wait(60)"}},
        "nodes":[
            {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{}},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":null,"properties":{}},
            {"id":"actor","class_name":"Actor","name":"Actor","parent":"workspace","properties":{}},
            {"id":"reader","class_name":"LocalScript","name":"Reader","parent":"actor","properties":{"Enabled":true,"Disabled":false}}
        ]
    });
    let world = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    assert!(actor_has_runnable_source(&world, "actor"));
    let root = Lua::new();
    let scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&root, &scheduler).unwrap();
    super::super::install_bindings(&root, &world).unwrap();
    let pool = SharedTableRegistry::default();
    shared_tables::install(&root, &world, pool.clone()).unwrap();
    install(&root, &world, pool.clone()).unwrap();
    let statuses = step(&root, &world, &pool, Duration::from_millis(30)).unwrap();
    let actor = statuses
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["actor_id"] == "actor")
        .unwrap();
    assert_eq!(actor["vm_instantiated"], true, "{actor}");
    let started: bool = root
        .load("workspace.Actor.Reader:GetAttribute('Started')")
        .eval()
        .unwrap();
    assert!(started, "{actor}");
    let visible_from_root: bool = root
        .load("table.find(getrunningscripts(), workspace.Actor.Reader) ~= nil")
        .eval()
        .unwrap();
    assert!(!visible_from_root, "Actor scripts belong to their own global state");
    let visible_from_actor = super::with_actor(&root, "actor", |actor_lua, _, _| {
        actor_lua
            .load("table.find(getrunningscripts(), workspace.Actor.Reader) ~= nil")
            .eval::<bool>()
    })
    .unwrap()
    .unwrap();
    assert!(visible_from_actor, "the Actor VM should report its running script");
}

#[test]
fn actor_message_copies_arguments_between_isolated_vms() {
    let (root, world, pool) = setup();
    assert_eq!(actor_id(&root), None);
    start_source(
        &root,
        &world,
        &pool,
        "worker",
        "=worker-script",
        "local actor=workspace:FindFirstChild('worker')\nactor:BindToMessage('copy',function(number, payload) print(number,payload.label,payload.nested[1],payload.nested[2]) end)",
        Duration::from_secs(1),
    )
    .unwrap();
    let ready = advance(&root, &world, &pool);
    assert_eq!(ready.as_array().unwrap().len(), 2);

    root.load(
        "workspace:FindFirstChild('worker'):SendMessage('copy',42,{label='ok',nested={11,12}})",
    )
    .exec()
    .unwrap();
    let result = advance(&root, &world, &pool);
    let actor = result
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["actor_id"] == "worker")
        .unwrap();
    assert_eq!(actor["actor_id"], "worker");
    assert!(
        // print joins values with spaces, as on Roblox (checked).
        actor["output"].as_str().unwrap().contains("42 ok 11 12"),
        "{actor}"
    );
    assert_eq!(actor["vm_instantiated"], true);
    assert_eq!(diagnostics(&root).unwrap()["queued_messages"], 0);
}

#[test]
fn actor_vms_are_isolated_and_only_created_for_runnable_actors() {
    let (root, world, pool) = setup();
    let first = advance(&root, &world, &pool);
    assert_eq!(first.as_array().unwrap().len(), 2);
    assert_eq!(diagnostics(&root).unwrap()["actor_count"], 2);
    assert_eq!(diagnostics(&root).unwrap()["vm_count"], 0);
    assert_eq!(first[0]["state"], "dormant");
    start_source(
        &root,
        &world,
        &pool,
        "worker",
        "=isolated",
        "_G.actor_only='yes'",
        Duration::from_secs(1),
    )
    .unwrap();
    advance(&root, &world, &pool);
    let root_value: Value = root.globals().get("actor_only").unwrap();
    assert!(matches!(root_value, Value::Nil));
    assert_eq!(actor_id(&root), None);
}

#[test]
fn actor_status_reports_its_vm_generation_and_real_integrity_counters() {
    let (root, world, pool) = setup();
    start_source(
        &root,
        &world,
        &pool,
        "worker",
        "=generation-check",
        "return true",
        Duration::from_secs(1),
    )
    .unwrap();
    let status = advance(&root, &world, &pool);
    let actor = status
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["actor_id"] == "worker")
        .unwrap();
    assert_eq!(actor["runtime_instance_generation"], 1);
    assert_eq!(actor["runtime_thread_integrity"]["version"], 1);
    assert!(
        actor["runtime_thread_integrity"]["checks"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(actor["runtime_protected_integrity"]["version"], 1);
}

#[test]
fn messages_accept_functions_reject_cycles_and_parallel_binding() {
    let (root, world, pool) = setup();
    ensure_actor(&root, &world, &pool, "worker").unwrap();
    let function_result: bool = root
        .load("local a=workspace:FindFirstChild('worker'); local ok=pcall(function() a:SendMessage('x',function() end) end); return ok")
        .eval()
        .unwrap();
    // Roblox (checked): a function argument is accepted (it can't cross VMs
    // and arrives as nil); only cyclic tables are refused.
    assert!(function_result);
    let cycle_result: bool = root
        .load("local a=workspace:FindFirstChild('worker'); local t={}; t.self=t; local ok=pcall(function() a:SendMessage('x',t) end); return ok")
        .eval()
        .unwrap();
    assert!(!cycle_result);
    let actor = runtime_ref(&root).unwrap().borrow().actors["worker"].clone();
    let parallel: bool = actor
        .borrow()
        .lua
        .load("local a=workspace:FindFirstChild('worker'); local ok=pcall(function() a:BindToMessageParallel('x',function() end) end); return ok")
        .eval()
        .unwrap();
    assert!(!parallel);
}

#[test]
fn actor_bind_rejects_binding_another_actor() {
    let (root, world, pool) = setup();
    ensure_actor(&root, &world, &pool, "worker").unwrap();
    let actor = runtime_ref(&root).unwrap().borrow().actors["worker"].clone();
    let result: bool = actor
        .borrow()
        .lua
        .load("local a=workspace:FindFirstChild('other'); local ok=pcall(function() a:BindToMessage('x',function() end) end); return ok")
        .eval()
        .unwrap();
    assert!(!result);
}

#[test]
fn queue_is_bounded_and_unbound_messages_wait_then_expire() {
    let (root, world, pool) = setup();
    root.load("workspace:FindFirstChild('worker'):SendMessage('nobody',1)")
        .exec()
        .unwrap();
    advance(&root, &world, &pool);
    assert_eq!(diagnostics(&root).unwrap()["queued_messages"], 1);
    for _ in 0..121 {
        advance(&root, &world, &pool);
    }
    let last = advance(&root, &world, &pool);
    assert_eq!(last.as_array().unwrap().len(), 2);
    assert_eq!(diagnostics(&root).unwrap()["queued_messages"], 0);
    assert_eq!(diagnostics(&root).unwrap()["dropped_messages"], 1);
    assert_eq!(dropped_messages(&root).unwrap(), 1);
}

#[test]
fn existing_actor_receives_a_late_catalog_after_ordinary_world_updates() {
    let (lua, world, pool) = setup();
    start_source(&lua, &world, &pool, "worker", "catalog-fixture", "return true", Duration::from_millis(30)).unwrap();
    advance(&lua, &world, &pool);
    world::apply_delta_with_lua(&lua, &world, &json!({"version":1,"delta":true,"sequence":1,
        "actions":[{"kind":"create","sequence":1,"node":{"id":"late","class_name":"LocalScript",
            "name":"late","parent":"worker","attributes_known":true,"attributes":{},"properties":{"Enabled":true,"Disabled":false}}}]}), None).unwrap();
    advance(&lua, &world, &pool);
    assert_eq!(lua.load("return workspace.worker.late:GetAttribute('Ran')").eval::<Value>().unwrap(), Value::Nil);
    world::apply_delta_with_lua(&lua, &world, &json!({"version":1,"delta":true,"sequence":2,"actions":[],
        "script_sources":{"late":{"source":"script:SetAttribute('Ran',42)"}}}), None).unwrap();
    advance(&lua, &world, &pool);
    assert_eq!(lua.load("return workspace.worker.late:GetAttribute('Ran')").eval::<i64>().unwrap(), 42);
    world::apply_delta_with_lua(&lua, &world, &json!({"version":1,"delta":true,"sequence":3,
        "actions":[{"kind":"set","sequence":3,"id":"late","fields":{"Name":"renamed"}}]}), None).unwrap();
    advance(&lua, &world, &pool);
    assert_eq!(lua.load("return workspace.worker.renamed:GetAttribute('Ran')").eval::<i64>().unwrap(), 42);
}

#[test]
fn getconnections_exposes_real_foreign_actor_records_with_generation_fencing() {
    let (root, world, pool) = setup();
    ensure_actor(&root, &world, &pool, "worker").unwrap();
    // A script's connection in the Actor VM (engine-owned listeners are not listed).
    let connect_in_actor = |actor_lua: &Lua, actor_world: &WorldRef| -> mlua::Result<()> {
        let signal = signals::signal(actor_lua, actor_world, "worker", "Event")?;
        actor_lua.globals().set("actor_event", signal)?;
        actor_lua.load("actor_connection = actor_event:Connect(function() end)").exec()
    };
    with_actor(&root, "worker", |actor_lua, actor_world, _| connect_in_actor(actor_lua, actor_world)).unwrap().unwrap();
    with_actor(&root, "worker", |actor_lua, actor_world, _| {
        signals::connect_native(actor_lua, actor_world, "worker", "Event", "native-test")?;
        // An engine-owned Luau listener in the Actor (like its log history) stays unlisted.
        let callback = actor_lua.load("return function() end").eval::<Function>()?;
        signals::connect_owned(actor_lua, actor_world, "worker", "Event", callback, "engine", false)?;
        Ok(())
    }).unwrap().unwrap();
    let signal = signals::signal(&root, &world, "worker", "Event").unwrap();
    root.globals().set("foreign_event", signal).unwrap();
    root.load(r#"
        foreign_rows=getconnections(foreign_event)
        assert(#foreign_rows==2)
        assert(foreign_rows[2].ForeignState and not foreign_rows[2].LuaConnection)
        assert(foreign_rows[2].Function==nil and foreign_rows[2].Thread==nil)
        foreign_connection=foreign_rows[1]
        assert(foreign_connection.ForeignState==true)
        assert(foreign_connection.LuaConnection==true)
        assert(foreign_connection.Function==nil and foreign_connection.Thread==nil)
        assert(foreign_connection.Connected and foreign_connection.Enabled)
        foreign_connection:Disable()
        assert(not foreign_connection.Enabled and foreign_connection.Connected)
        foreign_connection:Enable()
        assert(foreign_connection.Enabled)
    "#).exec().unwrap();
    assert_eq!(root.load("return foreign_connection.Connected").eval::<bool>().unwrap(), true);
    // Removing the owning Actor VM makes the proxy stale; it cannot bind to a
    // later VM that reuses the same Actor ID.
    world.borrow_mut().nodes.get_mut("worker").unwrap().destroyed = true;
    let _ = step(&root, &world, &pool, Duration::from_millis(1)).unwrap();
    root.load("assert(not foreign_connection.Connected); foreign_connection:Enable(); foreign_connection:Disconnect()")
        .exec().unwrap();
    world.borrow_mut().nodes.get_mut("worker").unwrap().destroyed = false;
    ensure_actor(&root, &world, &pool, "worker").unwrap();
    with_actor(&root, "worker", |actor_lua, actor_world, _| connect_in_actor(actor_lua, actor_world)).unwrap().unwrap();
    root.load(r#"
        assert(not foreign_connection.Connected)
        assert(not foreign_rows[2].Connected)
        local rows = getconnections(foreign_event)
        -- the new VM only has the new callback; both old records are gone.
        assert(#rows == 1 and rows[1].Connected and rows[1].ForeignState)
        assert(rows[1].LuaConnection and rows[1].Enabled)
        foreign_connection:Disable()
        foreign_connection:Disconnect()
        assert(rows[1].Connected and rows[1].Enabled)
        rows[1]:Disconnect()
        assert(not rows[1].Connected and #getconnections(foreign_event) == 0)
    "#).exec().unwrap();
}

#[test]
fn projected_client_script_below_actor_is_detected_without_materializing_ancestors() {
    use crate::{
        engine_world_projection::ProjectionContext,
        engine_world_view::SharedWorldView,
    };
    use rove_client_core::{schema::Schema, world::WorldStore};

    let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
    store
        .apply_delta(&json!({"version":1,"delta":true,"sequence":5,"actions":[
            {"kind":"create","sequence":1,"node":{"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"received_creation_complete":true}},
            {"kind":"create","sequence":2,"node":{"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"received_creation_complete":true}},
            {"kind":"create","sequence":3,"node":{"id":"container","class_name":"Folder","name":"Container","parent":"workspace","properties":{},"received_creation_complete":true}},
            {"kind":"create","sequence":4,"node":{"id":"1:actor","class_name":"Actor","name":"WorkerActor","parent":"container","properties":{},"received_creation_complete":true}},
            {"kind":"create","sequence":5,"node":{"id":"1:script","class_name":"Script","name":"ClientRunner","parent":"1:actor",
                "properties":{"RunContext":2,"Enabled":true,"Source":{"$bytes_hex":"72657475726e2031"}},
                "received_creation_complete":true}}
        ]}))
        .unwrap();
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
    let snapshot = json!({"version":1,"sequence":5,"services":{"Workspace":"workspace"},"nodes":[]});
    let world = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, Some(&view)).unwrap(),
    ));
    assert!(
        world.borrow().nodes.peek("container").is_none(),
        "ancestor Folder starts as a compact projected stub"
    );
    assert!(actor_has_runnable_source(&world, "1:actor"));
    assert!(
        world.borrow().nodes.peek("container").is_none(),
        "scanning Actor runnable scripts must not materialize ancestor stubs"
    );
}

#[test]
fn getactors_returns_live_actors_and_keeps_projected_stubs_unmaterialized() {
    use crate::{
        engine_world_projection::ProjectionContext,
        engine_world_view::SharedWorldView,
    };
    use rove_client_core::{schema::Schema, world::WorldStore};

    let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]})).unwrap();
    store
        .apply_delta(&json!({"version":1,"delta":true,"sequence":5,"actions":[
            {"kind":"create","sequence":1,"node":{"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"received_creation_complete":true}},
            {"kind":"create","sequence":2,"node":{"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"received_creation_complete":true}},
            {"kind":"create","sequence":3,"node":{"id":"bystander","class_name":"Part","name":"Bystander","parent":"workspace","properties":{"Anchored":true},"received_creation_complete":true}},
            {"kind":"create","sequence":4,"node":{"id":"a1","class_name":"Actor","name":"AlphaActor","parent":"workspace","properties":{},"received_creation_complete":true}},
            {"kind":"create","sequence":5,"node":{"id":"a2","class_name":"Actor","name":"BetaActor","parent":"workspace","properties":{},"received_creation_complete":true}}
        ]}))
        .unwrap();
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
    let snapshot = json!({"version":1,"sequence":5,"services":{"Workspace":"workspace"},"nodes":[]});
    let world = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, Some(&view)).unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &world).unwrap();

    assert!(world.borrow().nodes.peek("bystander").is_none());
    assert!(world.borrow().nodes.peek("a1").is_none());

    lua.load(
        r#"
        local list = getactors()
        assert(type(list) == "table" and #list == 2)
        local names = { list[1].Name, list[2].Name }
        table.sort(names)
        assert(names[1] == "AlphaActor" and names[2] == "BetaActor")
    "#,
    )
    .exec()
    .unwrap();

    assert!(
        world.borrow().nodes.peek("bystander").is_none(),
        "getactors() must leave unrelated projected Part stubs unmaterialized"
    );

    // Dynamically created and destroyed Actors update getactors() immediately.
    lua.load(
        r#"
        local extra = Instance.new("Actor")
        extra.Name = "GammaActor"
        extra.Parent = workspace
        assert(#getactors() == 3)
        extra:Destroy()
        assert(#getactors() == 2)
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn run_on_actor_works_in_standalone_bindings_and_session_with_world_sync_and_isolation() {
    // 1. Standalone install_bindings setup (without calling actors::install upfront!)
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": { "Workspace": "workspace" },
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game", "parent": null, "properties": {}},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {}}
        ]
    });
    let world = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &world).unwrap();

    lua.load(
        r#"
        _G.root_only = "stay_in_root"
        local actor = Instance.new("Actor")
        actor.Name = "DynWorker"
        actor.Parent = workspace

        local target_part = Instance.new("Part")
        target_part.Name = "SharedTarget"
        target_part.Parent = workspace

        local sum = run_on_actor(actor, [[
            local part, label, a, hole, b = ...
            assert(_G.root_only == nil, "root _G must not leak into Actor VM")
            _G.actor_secret = "isolated_in_actor"
            assert(isparallel() == false)
            task.desynchronize()
            assert(isparallel() == true)
            task.synchronize()
            assert(isparallel() == false)
            assert(hole == nil)
            part:SetAttribute("ActorLabel", label)
            local child = Instance.new("Part")
            child.Name = "SpawnedByActor"
            child.Parent = workspace.DynWorker
            return a + b
        ]], target_part, "synced-ok", 19, nil, 23)

        assert(sum == 42)
        assert(_G.actor_secret == nil, "Actor _G must not leak into root VM")
        assert(target_part:GetAttribute("ActorLabel") == "synced-ok")
        assert(actor:FindFirstChild("SpawnedByActor") ~= nil)

        -- Subsequent root mutations sync into the existing Actor VM before the next run_on_actor
        local second_part = Instance.new("Part")
        second_part.Name = "LateRootPart"
        second_part.Parent = workspace
        run_on_actor(actor, [[
            assert(_G.actor_secret == "isolated_in_actor")
            assert(workspace:FindFirstChild("LateRootPart") ~= nil)
            workspace.LateRootPart.Name = "RenamedInActor"
        ]])
        assert(second_part.Name == "RenamedInActor")

        -- Validation: non-Actor, syntax error, runtime error, and destroyed Actor all fail cleanly
        assert(not pcall(run_on_actor, target_part, "return 1"))
        local syn_ok, syn_err = pcall(run_on_actor, actor, "if then bad syntax")
        assert(not syn_ok and type(syn_err) == "string")
        local rt_ok, rt_err = pcall(run_on_actor, actor, "error('actor_runtime_boom')")
        assert(not rt_ok and string.find(tostring(rt_err), "actor_runtime_boom", 1, true) ~= nil)

        actor:Destroy()
        assert(not pcall(run_on_actor, actor, "return 1"))
    "#,
    )
    .exec()
    .unwrap();

    // 2. Full Session::new() execution test
    let mut session = super::super::session::Session::new();
    let init = session
        .request_value_with_world(&json!({"op": "init", "snapshot": snapshot}), None)
        .unwrap();
    assert_eq!(init["ok"], true);
    let exec = session
        .request_value_with_world(
            &json!({
                "op": "execute",
                "timeout_ms": 250,
                "source": r#"
                    local a = Instance.new("Actor")
                    a.Name = "SessionActor"
                    a.Parent = workspace
                    local id, ch = create_comm_channel()
                    local reply = nil
                    ch.Event:Connect(function(v) reply = v end)
                    run_on_actor(a, [[
                        local ch_id = ...
                        task.desynchronize()
                        local p = isparallel()
                        task.synchronize()
                        get_comm_channel(ch_id):Fire(p and "parallel-ok" or "bad")
                    ]], id)
                    task.wait()
                    return #getactors(), reply
                "#,
                "resume_across_frames": true
            }),
            None,
        )
        .unwrap();
    assert_eq!(exec["ok"], true, "{exec}");
    let mut completed = exec["completed"].as_bool() == Some(true);
    let mut final_resp = exec;
    for _ in 0..5 {
        if completed {
            break;
        }
        final_resp = session
            .request_value_with_world(&json!({"op": "poll", "timeout_ms": 50}), None)
            .unwrap();
        if let Some(row) = final_resp["completed_jobs"]
            .as_array()
            .and_then(|rows| rows.first())
        {
            final_resp = row.clone();
            completed = true;
        }
    }
    assert!(completed, "{final_resp}");
    assert_eq!(final_resp["values"][0].as_f64(), Some(1.0), "{final_resp}");
    assert_eq!(final_resp["values"][1], json!("parallel-ok"));
}

#[test]
fn comm_channels_deliver_events_and_wake_waiters_across_root_and_actor_vms() {
    let (root, world, pool) = setup();
    let root_sched = root.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let initial_mutations = world.borrow().effects.get("mutations").cloned();

    root.load(
        r#"
        local id1, ch1 = create_comm_channel()
        local id2, ch2 = create_comm_channel()
        assert(id1 == 1 and id2 == 2)
        assert(typeof(ch1) == "Instance" and ch1:IsA("BindableEvent"))
        assert(get_comm_channel(id1) == ch1)
        assert(get_comm_channel(999) == nil)
        assert(get_comm_channel(0) == nil)
        assert(get_comm_channel(-5) == nil)
        assert(not pcall(get_comm_channel, "not-a-number"))

        root_received = {}
        ch1.Event:Connect(function(origin, payload, hole, tail)
            table.insert(root_received, {
                origin = origin,
                tag = payload and payload.tag or "none",
                hole_is_nil = (hole == nil),
                tail = tail,
            })
        end)

        -- Attach worker and other Actor VMs to ch1; worker replies on ch2 when pinged on ch1
        run_on_actor(workspace.worker, [[
            local c1_id, c2_be = ...
            local c1 = get_comm_channel(c1_id)
            assert(typeof(c2_be) == "Instance" and c2_be:IsA("BindableEvent"))
            c1.Event:Connect(function(origin, payload, hole, tail)
                if origin == "from-root" then
                    workspace.worker:SetAttribute("SawTail", tail)
                    assert(hole == nil)
                    c2_be:Fire("worker-ack", payload.count + 10)
                end
            end)
        ]], id1, ch2)

        run_on_actor(workspace.other, [[
            local c1_id = ...
            get_comm_channel(c1_id).Event:Connect(function(origin, payload)
                if origin == "from-root" then
                    workspace.other:SetAttribute("Count", payload.count * 2)
                end
            end)
        ]], id1)

        -- Park a root waiter on ch2.Event:Wait(), then fire ch1 from root!
        wait_result = nil
        task.spawn(function()
            local label, total = ch2.Event:Wait()
            wait_result = label .. ":" .. tostring(total)
        end)
    "#,
    )
    .exec()
    .unwrap();

    // Creating/attaching comm channels without world edits does not pollute world mutations.
    assert_eq!(world.borrow().effects.get("mutations"), initial_mutations.as_ref());

    // Step root once so the spawned waiter parks on ch2.Event:Wait()
    scheduler::step(&root, &root_sched, Instant::now(), Duration::from_millis(20));

    // Fire ch1 in root: delivers to root, worker, and other; worker fires ch2 back, waking wait_result!
    root.load(r#"get_comm_channel(1):Fire("from-root", { tag = "alpha", count = 5 }, nil, "end")"#)
        .exec()
        .unwrap();
    scheduler::step(&root, &root_sched, Instant::now(), Duration::from_millis(20));

    let checks: (String, i64, String, usize, String, bool, String) = root
        .load(
            r#"
            return workspace.worker:GetAttribute("SawTail"),
                workspace.other:GetAttribute("Count"),
                wait_result,
                #root_received,
                root_received[1].tag,
                root_received[1].hole_is_nil,
                root_received[1].tail
        "#,
        )
        .eval()
        .unwrap();
    assert_eq!(
        checks,
        ("end".into(), 10, "worker-ack:15".into(), 1, "alpha".into(), true, "end".into())
    );

    // Delayed fire from inside an Actor VM wakes a root waiter during actors::step
    root.load(
        r#"
        delayed_got = nil
        task.spawn(function()
            delayed_got = get_comm_channel(2).Event:Wait()
        end)
        run_on_actor(workspace.worker, [[
            task.delay(0.005, function()
                get_comm_channel(2):Fire("delayed-from-actor")
            end)
        ]])
    "#,
    )
    .exec()
    .unwrap();
    scheduler::step(&root, &root_sched, Instant::now(), Duration::from_millis(20));
    std::thread::sleep(Duration::from_millis(10));
    advance(&root, &world, &pool);
    scheduler::step(&root, &root_sched, Instant::now(), Duration::from_millis(20));
    assert_eq!(
        root.load("return delayed_got").eval::<String>().unwrap(),
        "delayed-from-actor"
    );

    // Bounded channel cap (256 total channels; 2 already allocated above)
    root.load(
        r#"
        for _ = 3, 256 do
            local id, ch = create_comm_channel()
            assert(type(id) == "number" and ch ~= nil)
        end
        assert(not pcall(create_comm_channel))
    "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn parallel_and_actor_executor_globals_are_marked_and_excluded_from_getrenv_and_filtergc() {
    let (lua, _world, _pool) = setup();
    let ok: bool = lua
        .load(
            r#"
            local names = {
                "isparallel",
                "getactors",
                "run_on_actor",
                "create_comm_channel",
                "get_comm_channel",
            }
            local renv = getrenv()
            for _, name in ipairs(names) do
                local fn_val = getgenv()[name]
                assert(type(fn_val) == "function", "missing global: " .. name)
                assert(iscclosure(fn_val), "expected C closure: " .. name)
                assert(isexecutorclosure(fn_val), "expected executor closure: " .. name)
                assert(checkclosure(fn_val), "checkclosure false: " .. name)
                assert(isourclosure(fn_val), "isourclosure false: " .. name)
                assert(renv[name] == nil, "leaked into getrenv(): " .. name)
            end

            assert(type(renv.task.desynchronize) == "function")
            assert(type(renv.task.synchronize) == "function")
            assert(not isexecutorclosure(task.desynchronize))
            assert(not isexecutorclosure(task.synchronize))

            for _, candidate in ipairs(filtergc("function")) do
                assert(not isexecutorclosure(candidate))
                assert(candidate ~= isparallel and candidate ~= getactors)
                assert(candidate ~= run_on_actor and candidate ~= create_comm_channel)
                assert(candidate ~= get_comm_channel)
            end
            return true
        "#,
        )
        .eval()
        .unwrap();
    assert!(ok);
}

/// Myriad's firesignal actor cases: an executor `firesignal` in the root VM also runs the
/// :Once/:Wait connections an Actor VM made to the same BindableEvent, each in its own
/// thread, with copied arguments (new table, Instance resolved in the Actor, nil kept).
#[test]
fn firesignal_from_root_runs_actor_vm_connections() {
    let (root, world, pool) = setup();
    let root_sched = root.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    root.load(
        r##"
        event = Instance.new("BindableEvent")
        event.Name = "MYRIAD_FIRESIGNAL"
        truss = Instance.new("TrussPart", event)
        truss.Name = string.char(200, 255, 65, 1)
        -- Roblox (checked) reads a Name back byte for byte, UTF-8 or not.
        assert(truss.Name == string.char(200, 255, 65, 1) and tostring(truss) == truss.Name)
        event.Parent = workspace
        shared_table = {}
        run_on_actor(workspace.worker, [[
            local event = workspace:WaitForChild("MYRIAD_FIRESIGNAL")
            local function report(kind, ...)
                local n = select("#", ...)
                local text, part, hole, tbl = ...
                local result
                if typeof(part) ~= "Instance" or text ~= part.Name or text ~= string.char(200, 255, 65, 1) then
                    result = "ERROR_" .. kind .. "2"
                elseif type(tbl) ~= "table" or tbl.mark ~= 7 then
                    result = "ERROR_" .. kind .. "3"
                elseif n ~= 4 or hole ~= nil then
                    result = "ERROR_" .. kind .. "4"
                elseif debug.info(3, "f") then
                    result = "ERROR_" .. kind .. "5"
                else
                    result = "OK"
                end
                local value = Instance.new("StringValue")
                value.Name = kind
                value.Value = result
                value.Parent = part
            end
            event.Event:Once(function(...) report("O", ...) end)
            task.spawn(function() report("W", event.Event:Wait()) end)
        ]])
    "##,
    )
    .exec()
    .unwrap();
    advance(&root, &world, &pool);
    root.load(r#"firesignal(event.Event, truss.Name, truss, nil, {mark = 7})"#)
        .exec()
        .unwrap();
    for _ in 0..3 {
        advance(&root, &world, &pool);
        scheduler::step(&root, &root_sched, Instant::now(), Duration::from_millis(20));
    }
    let (once, wait): (String, String) = root
        .load(r#"return truss:FindFirstChild("O").Value, truss:FindFirstChild("W").Value"#)
        .eval()
        .unwrap();
    assert_eq!((once.as_str(), wait.as_str()), ("OK", "OK"));
}

/// Run with `--ignored --nocapture`: heap per Actor VM and per-step cost of
/// keeping Actor VMs in sync with a busy root world.
#[test]
#[ignore]
fn bench_actor_vm_memory_and_sync() {
    let parts = std::env::var("BENCH_PARTS").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000usize);
    let actors = std::env::var("BENCH_ACTORS").ok().and_then(|v| v.parse().ok()).unwrap_or(16usize);
    let mut nodes = vec![
        json!({"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{}}),
        json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}}),
        json!({"id":"run","class_name":"RunService","name":"RunService","parent":"game","properties":{}}),
    ];
    for i in 0..parts {
        let parent = if i % 10 == 0 { "ws".to_owned() } else { format!("p{}", i - i % 10) };
        nodes.push(json!({"id":format!("p{i}"),"class_name":"Part","name":format!("Part{i}"),
            "parent":parent,"properties":{"Anchored":true,"Transparency":0.0}}));
    }
    let mut sources = serde_json::Map::new();
    for a in 0..actors {
        nodes.push(json!({"id":format!("a{a}"),"class_name":"Actor","name":format!("Actor{a}"),"parent":"ws","properties":{}}));
        nodes.push(json!({"id":format!("s{a}"),"class_name":"LocalScript","name":"Worker","parent":format!("a{a}"),
            "properties":{"Enabled":true,"Disabled":false}}));
        sources.insert(format!("s{a}"), json!({"source":format!(
            "local part = workspace:FindFirstChild('Part{}')\nlocal n = 0\npart.Changed:Connect(function() n += 1 end)\n\
             game:GetService('RunService').Heartbeat:ConnectParallel(function() local x = part.Transparency end)\n\
             while true do task.wait(0.05) end", a * 10)}));
    }
    // Event signature metadata like a live snapshot's (one table per class).
    let mut signatures = serde_json::Map::new();
    for c in 0..900 {
        let mut events = serde_json::Map::new();
        for e in 0..12 {
            events.insert(format!("Event{e}"), json!([1, 2, 3]));
        }
        signatures.insert(format!("Class{c}"), Json::Object(events));
    }
    let snapshot = json!({"version":1,"sequence":1,"services":{"Workspace":"ws","RunService":"run"},
        "class_event_signatures":signatures,"script_sources":sources,"nodes":nodes});
    let world = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    drop(snapshot);
    let lua = Lua::new();
    scheduler::install(&lua, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
    super::super::install_bindings(&lua, &world).unwrap();
    let pool = SharedTableRegistry::default();
    shared_tables::install(&lua, &world, pool.clone()).unwrap();
    install(&lua, &world, pool.clone()).unwrap();
    // Instances root's own scripts made (GUIs, effects, client-built maps).
    let local_parts = std::env::var("BENCH_LOCAL_PARTS").ok().and_then(|v| v.parse().ok()).unwrap_or(0usize);
    if local_parts > 0 {
        lua.load(format!(
            "for i = 1, {local_parts} do local p = Instance.new('Part'); p.Name = 'L' .. i; p.Anchored = true; \
             p:SetAttribute('Hp', i); p.Parent = workspace end"
        ))
        .exec()
        .unwrap();
    }
    // A session hands root's journal to the host after every pump.
    world.borrow_mut().effects.clear();
    let heap = crate::memory_diagnostics::thread_heap_used_bytes;
    let before = heap();
    let started = std::time::Instant::now();
    step(&lua, &world, &pool, Duration::from_millis(200)).unwrap();
    let first_step = started.elapsed();
    let after = heap();
    let vms = runtime_ref(&lua).unwrap().borrow().actors.len();
    let lua_used: usize = runtime_ref(&lua).unwrap().borrow().actors.values().map(|vm| vm.borrow().lua.used_memory()).sum();
    eprintln!(
        "actor VMs: {vms} for {parts} parts: heap +{:.2} MB ({:.0} KB per VM, Lua {:.0} KB per VM), first step {:.1} ms",
        (after as f64 - before as f64) / 1e6,
        (after as f64 - before as f64) / 1e3 / vms.max(1) as f64,
        lua_used as f64 / 1e3 / vms.max(1) as f64,
        first_step.as_secs_f64() * 1e3
    );
    let steps = 60;
    let mut sync = Duration::ZERO;
    let mut sequence = world.borrow().sequence;
    for s in 0..steps {
        let mut actions = Vec::new();
        for k in 0..200 {
            sequence += 1;
            let id = format!("p{}", (s * 211 + k * 13) % parts);
            actions.push(json!({"kind":"set","sequence":sequence,"id":id,"property":"Transparency","value":(k as f64) / 1000.0 + s as f64}));
        }
        world
            .borrow_mut()
            .apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":actions}), None)
            .unwrap();
        world.borrow_mut().effects.clear();
        let rows: Vec<&Json> = actions.iter().collect();
        let t = std::time::Instant::now();
        step_with_received(&lua, &world, &pool, Duration::from_millis(50), &rows).unwrap();
        sync += t.elapsed();
    }
    let steady = heap();
    eprintln!(
        "{steps} steps with 200 received sets each: {:.2} ms per step; heap after +{:.2} MB over before",
        sync.as_secs_f64() * 1e3 / steps as f64,
        (steady as f64 - before as f64) / 1e6
    );
}

#[test]
fn actors_see_every_commit_of_their_peers_in_order() {
    // Two Actors each write their own part every frame and listen to the other's.
    // A peer's commits reach a VM before its next turn (batched per step): each
    // commit still fires one event there, none is lost and values never go back.
    let (lua, world, pool) = setup();
    lua.load(
        r#"
        for _, name in {"PA", "PB"} do
            local p = Instance.new("Part"); p.Name = name; p.Parent = workspace
        end
        local source = [[
            local mine, theirs = ...
            local seen, backwards, last = 0, 0, 0
            theirs:GetAttributeChangedSignal("N"):Connect(function()
                seen += 1
                local value = theirs:GetAttribute("N")
                if value < last then backwards += 1 end
                last = value
            end)
            local n = 0
            game:GetService("RunService").Heartbeat:Connect(function()
                n += 1
                mine:SetAttribute("N", n)
                mine:SetAttribute("Seen", seen)
                mine:SetAttribute("Last", last)
                mine:SetAttribute("Backwards", backwards)
            end)
        ]]
        run_on_actor(workspace.worker, source, workspace.PA, workspace.PB)
        run_on_actor(workspace.other, source, workspace.PB, workspace.PA)
        "#,
    )
    .exec()
    .unwrap();
    for _ in 0..6 {
        advance(&lua, &world, &pool);
        // A session hands root's journal to the host after every pump.
        world.borrow_mut().effects.clear();
    }
    let (n_a, n_b, seen_a, seen_b, last_a, last_b, backwards): (i64, i64, i64, i64, i64, i64, i64) = lua
        .load(
            r#"local a, b = workspace.PA, workspace.PB
            return a:GetAttribute("N"), b:GetAttribute("N"), a:GetAttribute("Seen"), b:GetAttribute("Seen"),
                a:GetAttribute("Last"), b:GetAttribute("Last"), a:GetAttribute("Backwards") + b:GetAttribute("Backwards")"#,
        )
        .eval()
        .unwrap();
    assert_eq!((n_a, n_b), (6, 6), "both Actors ran every frame");
    assert_eq!(backwards, 0, "a peer's value went back");
    // When a VM last ran it had one event per peer commit made before its turn and
    // the newest value: the peer's last write is at most one turn behind.
    assert!(seen_a >= n_b - 1 && seen_b >= n_a - 1, "events {seen_a}/{n_b} and {seen_b}/{n_a}");
    assert!(last_a == seen_a && last_b == seen_b, "values {last_a}/{seen_a} and {last_b}/{seen_b}");
}

/// Run with `--ignored --nocapture`: where one Actor VM's heap goes, stage by
/// stage, in a world of root-script-made parts.
#[test]
#[ignore]
fn bench_actor_vm_memory_stages() {
    let parts = std::env::var("BENCH_LOCAL_PARTS").ok().and_then(|v| v.parse().ok()).unwrap_or(15_000usize);
    let (lua, world, _pool) = setup();
    lua.load(format!(
        "for i = 1, {parts} do local m = Instance.new('Model'); m.Name = 'M' .. i; local p = Instance.new('Part'); \
         p.Name = 'P'; p.Anchored = true; p:SetAttribute('Hp', i); p.Parent = m; m.Parent = workspace end"
    ))
    .exec()
    .unwrap();
    let heap = crate::memory_diagnostics::thread_heap_used_bytes;
    let mut last = heap();
    let mut stage = |label: &str| {
        let now = heap();
        eprintln!("  {label}: {:+.2} MB", (now as f64 - last as f64) / 1e6);
        last = now;
    };
    stage("start");
    let fork = Rc::new(RefCell::new(world.borrow().fork_for_actor("worker")));
    stage("fork_for_actor");
    let actor_lua = Lua::new();
    let scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&actor_lua, &scheduler).unwrap();
    super::super::install_bindings(&actor_lua, &fork).unwrap();
    stage("Lua VM + bindings");
    super::super::actor_shadow::sync_peer(&actor_lua, &fork, &world, &[]).unwrap();
    stage("first sync");
    actor_lua.load("local n = 0 for _, m in workspace:GetChildren() do n += #m:GetChildren() end").exec().unwrap();
    stage("script walks the world");
    actor_lua.load("for _, d in workspace:GetDescendants() do local _ = d.Name end").exec().unwrap();
    stage("script reads every Name");
    world.borrow_mut().effects.clear();
    lua.load("for i = 1, 200 do workspace['M' .. i].P.Transparency = 0.5 end").exec().unwrap();
    let journal = world.borrow().effects.get("mutations").and_then(Json::as_array).cloned().unwrap_or_default();
    super::super::actor_shadow::sync_peer(&actor_lua, &fork, &world, &journal).unwrap();
    stage("root writes 200 parts, sync");
    eprintln!("  Lua heap {:.2} MB, fork nodes {}", actor_lua.used_memory() as f64 / 1e6, fork.borrow().nodes.len());
}
