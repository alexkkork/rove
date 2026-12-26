use super::super::scheduler;
use super::*;
use mlua::AnyUserData;
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

#[path = "actor_silent_physics_tests.rs"]
mod silent_physics_tests;
#[path = "attachment_actor_tests.rs"]
mod attachment_tests;
#[path = "bulk_move_actor_tests.rs"]
mod bulk_move_tests;
#[path = "joint_pose_actor_tests.rs"]
mod joint_pose_tests;
#[path = "model_scaling_actor_tests.rs"]
mod model_scaling_tests;

fn setup_worlds() -> (Lua, WorldRef, Lua, WorldRef) {
    let snapshot = json!({
        "version":1,"sequence":0,
        "services":{"Workspace":"workspace","CollectionService":"collection"},
        "nodes":[
            {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{}},
            {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}},
            {"id":"collection","class_name":"CollectionService","name":"CollectionService","parent":"game","properties":{}},
            {"id":"worker","class_name":"Actor","name":"worker","parent":"workspace","properties":{}},
            {"id":"part","class_name":"Part","name":"Part","parent":"workspace","properties":{"Anchored":false},"attributes":{},"attributes_known":true,"collection_tags":[],"collection_tags_known":true}
        ]
    });
    let root_world = Rc::new(RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let root_lua = Lua::new();
    let root_scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&root_lua, &root_scheduler).unwrap();
    super::super::install_bindings(&root_lua, &root_world).unwrap();

    let actor_world = Rc::new(RefCell::new(root_world.borrow().fork_for_actor("worker")));
    let actor_lua = Lua::new();
    let actor_scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&actor_lua, &actor_scheduler).unwrap();
    super::super::install_bindings(&actor_lua, &actor_world).unwrap();
    (root_lua, root_world, actor_lua, actor_world)
}

fn actor_journal(actor_world: &WorldRef) -> Vec<Json> {
    actor_world
        .borrow()
        .effects
        .get("mutations")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default()
}

#[test]
fn actor_journal_limit_counts_escaped_bytes_before_applying_any_row() {
    let (lua, root, actor_lua, actor) = setup_worlds();
    let before = mutation_rows(&root);
    actor_lua
        .load("workspace.Part.Anchored = true; workspace.Part.Transparency = 0.5")
        .exec()
        .unwrap();
    let mut rows = actor_journal(&actor);
    assert_eq!(rows.len(), 2);
    rows[1]["padding"] = json!("🙂\n\"\\");
    let extra = MAX_JOURNAL_BYTES - serde_json::to_vec(&rows).unwrap().len();
    rows[1]["padding"] = json!(format!("🙂\n\"\\{}", "x".repeat(extra + 1)));
    let err = merge_actor_journal(&lua, &root, &actor, "worker", &rows).unwrap_err();
    assert!(err.to_string().contains("1 MiB limit"));
    assert_eq!(mutation_rows(&root), before);
    lua.load("assert(not workspace.Part.Anchored)").exec().unwrap();
    if let Json::String(padding) = &mut rows[1]["padding"] {
        padding.pop();
    }
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &rows).unwrap();
    assert_eq!(report.applied, 2);
    lua.load("assert(workspace.Part.Transparency == 0.5 and workspace.Part.Anchored)")
        .exec()
        .unwrap();
}

#[test]
fn actor_apply_mesh_replays_read_only_fields_atomically_and_rejects_stale_inputs() {
    let (lua, root, worker, actor) = setup_worlds();
    lua.load(r#"
        src = Instance.new("MeshPart", workspace)
        src.Name = "SourceMesh"
        src.TextureID = "rbxassetid://123"
        dst = Instance.new("MeshPart", workspace)
        dst.Name = "TargetMesh"
        seen = {}
        dst:GetPropertyChangedSignal("MeshId"):Connect(function()
            table.insert(seen, dst.TextureID)
        end)
    "#).exec().unwrap();
    let src = world::instance_id(&lua.globals().get::<Value>("src").unwrap()).unwrap();
    let dst = world::instance_id(&lua.globals().get::<Value>("dst").unwrap()).unwrap();
    world::commit_mesh(&root, &src, [
        ("MeshId".into(), json!("rbxassetid://456")),
        ("MeshSize".into(), json!({"$vector3":[3,4,5]})),
        ("UnscaledVolume".into(), json!(60)),
    ].into_iter().collect()).unwrap();
    actor.borrow_mut().sync_actor_fork(&root.borrow());
    worker.load("workspace.TargetMesh:ApplyMesh(workspace.SourceMesh); workspace.TargetMesh.Anchored = true")
        .exec().unwrap();
    lua.load("workspace.Part.Anchored = true").exec().unwrap();
    let cursor = mutation_rows(&root);
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
    assert!(report.conflicts.is_empty());
    assert!(root.borrow().effects["mutations"].as_array().unwrap()[cursor..]
        .iter().all(|row| row["actor_origin"] == "worker" && row["kind"] == "set"));
    assert_eq!(world::stored_property(&root, &dst, "UnscaledVolume"), Some(json!(60)));
    let scheduler = lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(30));
    lua.load(r#"
        assert(dst.Anchored and dst.MeshSize == Vector3.new(3,4,5))
        assert(#seen == 1 and seen[1] == "rbxassetid://123")
        src.TextureID = "rbxassetid://789"
    "#).exec().unwrap();
    actor.borrow_mut().effects.remove("mutations");
    actor.borrow_mut().sync_actor_fork(&root.borrow());
    worker.load("workspace.TargetMesh:ApplyMesh(workspace.SourceMesh); workspace.TargetMesh.Anchored = false")
        .exec().unwrap();
    lua.load("src.TextureID = 'rbxassetid://999'").exec().unwrap();
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
    assert_eq!(report.applied, 0);
    assert_eq!(report.conflicts.len(), 2);
    lua.load("assert(dst.Anchored and dst.TextureID == 'rbxassetid://123')").exec().unwrap();
    worker.load("assert(workspace.TargetMesh.Anchored and workspace.TargetMesh.TextureID == 'rbxassetid://123')")
        .exec().unwrap();
}

#[test]
fn actor_substitute_geometry_replays_a_solid_and_rejects_changed_input() {
    let (lua, root, worker, actor) = setup_worlds();
    lua.load(r#"
        local a = Instance.new("Part")
        a.Size = Vector3.new(2,2,2)
        local b = a:Clone()
        b.Position = Vector3.new(1,0,0)
        gs = game:GetService("GeometryService")
        source = gs:UnionAsync(a, {b})[1]
        source.Name = "SourceSolid"
        source.Parent = workspace
        target = Instance.new("UnionOperation", workspace)
        target.Name = "TargetSolid"
        target.Size = Vector3.new(4,5,6)
        target.Position = Vector3.new(12,0,0)
    "#).exec().unwrap();
    let src = world::instance_id(&lua.globals().get::<Value>("source").unwrap()).unwrap();
    let dst = world::instance_id(&lua.globals().get::<Value>("target").unwrap()).unwrap();
    actor.borrow_mut().sync_actor_fork(&root.borrow());
    let observe = r#"
        local solid = workspace.TargetSolid
        counts = {}
        changed = 0
        solid:GetPropertyChangedSignal("TriangleCount"):Connect(function()
            table.insert(counts, solid.TriangleCount)
        end)
        solid.Changed:Connect(function(key)
            if key == "TriangleCount" then changed += 1 end
        end)
    "#;
    lua.load(observe).exec().unwrap();
    worker.load(observe).exec().unwrap();
    let edit = r#"
        workspace.TargetSolid:SubstituteGeometry(workspace.SourceSolid)
        workspace.TargetSolid:SubstituteGeometry(workspace.SourceSolid)
        workspace.TargetSolid.Anchored = true
    "#;
    worker.load(edit).exec().unwrap();
    let journal = actor_journal(&actor);
    let cursor = mutation_rows(&root);
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
    assert!(report.conflicts.is_empty());
    assert_eq!(report.applied, 2);
    assert!(root.borrow().effects["mutations"].as_array().unwrap()[cursor..]
        .iter().all(|row| row["kind"] == "set" && row["actor_origin"] == "worker"));
    let geometry = world::stored_property(&root, &src, "CollisionGeometry").unwrap();
    assert_eq!(world::stored_property(&root, &dst, "CollisionGeometry"), Some(geometry));
    for vm in [&lua, &worker] {
        let sched = vm.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
        scheduler::step(vm, &sched, Instant::now(), Duration::from_millis(30));
        vm.load("assert(#counts == 1 and counts[1] == workspace.SourceSolid.TriangleCount and changed == 1)")
            .exec().unwrap();
    }
    let before = mutation_rows(&root);
    lua.load("target:SubstituteGeometry(source)").exec().unwrap();
    assert_eq!(mutation_rows(&root), before);
    lua.load(r#"
        assert(target.Anchored and target.Position == Vector3.new(12,0,0))
        assert(target.TriangleCount > 0 and target.TriangleCount == source.TriangleCount)
        assert(gs:BakeToMeshAsync(target).Size == Vector3.new(4,5,6))
        assert(not pcall(target.SubstituteGeometry, target, Instance.new("UnionOperation")))
        assert(target.TriangleCount == source.TriangleCount)
        target:Destroy()
        target = Instance.new("UnionOperation", workspace)
        target.Name = "TargetSolid"
    "#).exec().unwrap();
    actor.borrow_mut().effects.remove("mutations");
    actor.borrow_mut().sync_actor_fork(&root.borrow());
    worker.load(edit).exec().unwrap();
    lua.load("source:Destroy()").exec().unwrap();
    let cursor = mutation_rows(&root);
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
    assert_eq!(report.applied, 0);
    assert_eq!(report.conflicts.len(), 2);
    assert_eq!(mutation_rows(&root), cursor);
    worker.load("assert(not workspace.TargetSolid.Anchored)").exec().unwrap();
}

fn actor_instance(lua: &Lua, world: &WorldRef, id: &str) -> AnyUserData {
    match world::instance(lua, world, id).unwrap() {
        Value::UserData(value) => value,
        _ => panic!("expected Instance userdata"),
    }
}

fn prepare_pivot_model(root_lua: &Lua, root: &WorldRef, actor: &WorldRef) {
    root_lua
        .load(
            r#"
        local m=Instance.new("Model",workspace);m.Name="Mover"
        local a=Instance.new("Part",m);a.Name="A";a.CFrame=CFrame.new(-2,0,0)
        local b=Instance.new("Part",m);b.Name="B";b.CFrame=CFrame.new(2,0,0)
        m.WorldPivot=CFrame.new()
    "#,
        )
        .exec()
        .unwrap();
    actor.borrow_mut().sync_actor_fork(&root.borrow());
    root.borrow_mut().effects.clear();
    actor.borrow_mut().effects.clear();
}

#[test]
fn mixed_actor_moves_and_scales_keep_revision_dependencies() {
    for first in [
        "m:PivotTo(CFrame.new(10,0,0))",
        "workspace:BulkMoveTo({m.A,m.B},{CFrame.new(8,0,0),CFrame.new(12,0,0)})",
        "m:ScaleTo(3)",
    ] {
        let (lua, root, worker, actor) = setup_worlds();
        prepare_pivot_model(&lua, &root, &actor);
        worker.load(format!(r#"
            local m=workspace.Mover
            {first}
            m:ScaleTo(2)
            m:ScaleTo(1)
            m:PivotTo(CFrame.new(20,0,0))
            m.B.Transparency=.25
        "#)).exec().unwrap();
        lua.load("workspace.Part.Anchored=true").exec().unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert!(report.conflicts.is_empty(), "{first}: {:?}", report.conflicts);
        assert_eq!(report.applied, 5);
        for vm in [&lua, &worker] {
            vm.load(r#"
                local m=workspace.Mover
                assert(m:GetScale()==1 and m:GetPivot().X==20)
                assert(m.B.Position.X-m.A.Position.X==4 and m.B.Transparency==.25)
            "#).exec().unwrap();
        }
    }
}

#[test]
fn actor_pose_sequence_survives_unrelated_root_revision_advances() {
    let (lua, root, worker, actor) = setup_worlds();
    prepare_pivot_model(&lua, &root, &actor);
    worker.load(r#"
        local m=workspace.Mover
        m:PivotTo(CFrame.new(10,0,0))
        m:PivotTo(CFrame.new(20,0,0))
        m.A.Transparency=.5
    "#).exec().unwrap();
    lua.load("workspace.Part.Anchored=true").exec().unwrap();
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    assert_eq!(report.applied, 3);
    for vm in [&lua, &worker] {
        vm.load(r#"
            local m=workspace.Mover
            assert(m:GetPivot().X==20 and m.A.Position.X==18 and m.B.Position.X==22)
            assert(m.A.Transparency==.5 and workspace.Part.Anchored)
        "#).exec().unwrap();
    }
}

#[test]
fn actor_model_pivots_merge_as_atomic_batches_with_matching_revision_fences() {
    let (root_lua, root, actor_lua, actor) = setup_worlds();
    prepare_pivot_model(&root_lua, &root, &actor);
    actor_lua
        .load(
            r#"
        workspace.Mover:PivotTo(CFrame.new(10,0,0))
        workspace.Mover:PivotTo(CFrame.new(20,0,0))
    "#,
        )
        .exec()
        .unwrap();
    let journal = actor_journal(&actor);
    assert_eq!(journal.len(), 2);
    assert!(journal.iter().all(|row| row["kind"] == "pose_batch"));
    let report = merge_actor_journal(&root_lua, &root, &actor, "worker", &journal).unwrap();
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    assert_eq!(report.applied, 2);
    root_lua
        .load(
            r#"
        local m=workspace.Mover
        assert(m.A.Position.X==18 and m.B.Position.X==22 and m:GetPivot().X==20)
    "#,
        )
        .exec()
        .unwrap();
    assert!(root.borrow().effects["mutations"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["kind"] == "set"
            && row["actor_origin"] == "worker"
            && row["_pivot_cframe_only"] == true));
}

#[test]
fn queued_move_to_rechecks_obstacle_lift_without_rejecting_unrelated_motion() {
    for (start, end, stale) in [(30, 10, true), (10, 30, true), (30, 40, false), (10, 10, false)] {
        let (lua, root, worker, actor) = setup_worlds();
        prepare_pivot_model(&lua, &root, &actor);
        lua.load(format!(r#"
            local m=workspace.Mover
            m.PrimaryPart=m.A
            m.A.Size=Vector3.new(2,2,2)
            obstacle=Instance.new("Part",workspace)
            obstacle.Anchored=true
            obstacle.Size=Vector3.new(2,2,2)
            obstacle.CFrame=CFrame.new({start},0,0)
        "#)).exec().unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        worker.load("workspace.Mover:MoveTo(Vector3.new(10,0,0))").exec().unwrap();
        lua.load(format!("obstacle.CFrame=CFrame.new({end},0,0)")).exec().unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.conflicts.len(), usize::from(stale), "{start} -> {end}");
        let x = if stale { -2 } else { 10 };
        let y = if !stale && end == 10 { 2 } else { 0 };
        lua.load(format!(r#"
            local m=workspace.Mover
            assert((m.A.Position-Vector3.new({x},{y},0)).Magnitude<.01,tostring(m.A.Position))
            assert((m.B.Position-m.A.Position)==Vector3.new(4,0,0))
        "#)).exec().unwrap();
    }
}

#[test]
fn queued_primary_moves_recheck_the_anchor_but_translation_does_not_depend_on_it() {
    for (command, change, stale, expected) in [
        ("m:SetPrimaryPartCFrame(CFrame.new(10,0,0))", true, true, -2),
        ("m:SetPrimaryPartCFrame(CFrame.new(10,0,0))", false, false, 10),
        ("m:TranslateBy(Vector3.new(10,0,0))", true, false, 8),
    ] {
        let (lua, root, worker, actor) = setup_worlds();
        prepare_pivot_model(&lua, &root, &actor);
        lua.load("workspace.Mover.PrimaryPart=workspace.Mover.A").exec().unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        worker.load(format!("local m=workspace.Mover; {command}")).exec().unwrap();
        if change {
            let id = |name: &str| root.borrow().nodes.values().find(|n| n.name == name).unwrap().id.clone();
            world::set_engine_property(&root, &id("Mover"), "PrimaryPart", json!({"$ref": id("B")}), None).unwrap();
            lua.load("assert(workspace.Mover.PrimaryPart==workspace.Mover.B)").exec().unwrap();
        }
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.conflicts.len(), usize::from(stale), "{command}");
        lua.load(format!(r#"
            local m=workspace.Mover
            assert(m.A.Position.X=={expected} and m.B.Position.X=={expected}+4)
        "#)).exec().unwrap();
    }
}

#[test]
fn queued_pivots_check_the_effective_source_but_not_unrelated_offsets() {
    for (receiver, edited, stale) in [
        ("workspace.Mover", "A", true),
        ("workspace.Mover.A", "A", true),
        ("workspace.Mover", "B", false),
    ] {
        let (lua, root, worker, actor) = setup_worlds();
        prepare_pivot_model(&lua, &root, &actor);
        lua.load("workspace.Mover.PrimaryPart=workspace.Mover.A").exec().unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        worker.load(format!("{receiver}:PivotTo(CFrame.new(10,0,0))")).exec().unwrap();
        let id = root.borrow().nodes.values().find(|n| n.name == edited).unwrap().id.clone();
        world::set_engine_property(
            &root, &id, "PivotOffset",
            json!({"$cframe":{"position":[3,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}), None,
        ).unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.conflicts.len(), usize::from(stale), "{receiver} / {edited}");
        let x = if stale { -2 } else { 10 };
        lua.load(format!(r#"
            local m=workspace.Mover
            assert(m.A.Position.X=={x} and m.B.Position.X=={x}+4)
            assert(m.{edited}.PivotOffset.X==3)
        "#)).exec().unwrap();
    }
}

#[test]
fn worker_pivot_inputs_replay_in_order_and_reject_deleted_primary_targets() {
    let (lua, root, worker, actor) = setup_worlds();
    prepare_pivot_model(&lua, &root, &actor);
    worker.load(r#"
        local m=workspace.Mover
        m.A.PivotOffset=CFrame.new(1,0,0)
        m.A.PivotOffset=CFrame.new(2,0,0)
        m.PrimaryPart=m.A
        m.PrimaryPart=m.B
    "#).exec().unwrap();
    lua.load("workspace.Mover.B:Destroy()").exec().unwrap();
    let journal = actor_journal(&actor);
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
    assert_eq!(report.applied, 3);
    assert_eq!(report.first_conflict, Some(3));
    for vm in [&lua, &worker] {
        vm.load("local m=workspace.Mover; assert(m.PrimaryPart==m.A and m.A.PivotOffset.X==2)").exec().unwrap();
    }
    let mut status = json!({"actor_id":"worker","mutations":journal});
    strip_internal_fields(&mut status);
    assert!(status["mutations"].as_array().unwrap().iter().all(|row| row.get("_base_physics_input").is_none()));
}

#[test]
fn worker_ground_sensor_range_cannot_reactivate_a_lost_floor() {
    let (lua, root, worker, actor) = setup_worlds();
    lua.load(r#"
        local floor=Instance.new("Part",workspace)
        floor.Anchored=true
        floor.Size=Vector3.new(20,1,20)
        floor.Position=Vector3.new(0,49.5,0)
        local p=Instance.new("Part",workspace)
        p.Position=Vector3.new(0,53,0)
        local m=Instance.new("ControllerManager",workspace)
        m.RootPart=p
        g=Instance.new("GroundController",m)
        g.GroundOffset=3
        s=Instance.new("ControllerPartSensor",p)
        s.SearchDistance=5
        m.GroundSensor=s
        m.ActiveController=g
        assert(g.Active)
    "#).exec().unwrap();
    let id = world::instance_id(&lua.globals().get::<Value>("s").unwrap()).unwrap();
    actor.borrow_mut().sync_actor_fork(&root.borrow());
    worker.globals().set("sensor", actor_instance(&worker, &actor, &id)).unwrap();
    worker.load("sensor.SearchDistance=8").exec().unwrap();
    world::set_engine_property(&root, &id, "SearchDistance", json!(1), None).unwrap();
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
    assert_eq!(report.conflicts.len(), 1);
    lua.load("assert(not g.Active)").exec().unwrap();
    worker.load("assert(sensor.SearchDistance==1)").exec().unwrap();
    // The partial part becomes the closest support once both fields arrive.
    root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":1,"actions":[
        {"kind":"set","sequence":1,"id":"part","fields":{
            "Size":{"$vector3":[10,1,10]},"CanCollide":true,"Shape":1}}
    ]}), None).unwrap();
    lua.load("assert(not g.Active)").exec().unwrap();
    root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":2,"actions":[
        {"kind":"set","sequence":2,"id":"part","property":"CFrame",
         "value":{"$cframe":{"position":[0,51.75,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}
    ]}), None).unwrap();
    lua.load("assert(g.Active and s.SensedPart==workspace.Part)").exec().unwrap();
    lua.load("assert(s.SensedMaterial==Enum.Material.Plastic)").exec().unwrap();
    root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":3,"actions":[
        {"kind":"set","sequence":3,"id":"part","property":"Material","value":512}
    ]}), None).unwrap();
    lua.load("assert(g.Active and s.SensedMaterial==Enum.Material.Wood)").exec().unwrap();
}

#[test]
fn worker_controller_edits_respect_newer_motion_inputs() {
    for (target, key, edit, value, speed) in [
        ("m", "MovingDirection", "-Vector3.xAxis", json!({"$vector3":[1,0,0]}), 12.0),
        ("a", "MoveSpeedFactor", "0", json!(0.5), 6.0),
        ("a", "MoveMaxForce", "0", json!(20000), 12.0),
    ] {
        let (lua, root, worker, actor) = setup_worlds();
        lua.load(r#"
            workspace.Gravity=0
            p=Instance.new("Part",workspace)
            p.Position=Vector3.yAxis*100
            m=Instance.new("ControllerManager",workspace)
            m.RootPart=p
            m.BaseMoveSpeed=12
            m.MovingDirection=Vector3.xAxis
            a=Instance.new("AirController",m)
            a.MoveMaxForce=10000
            m.ActiveController=a
        "#).exec().unwrap();
        if key == "MovingDirection" {
            lua.load("m.MovingDirection=Vector3.zero").exec().unwrap();
        }
        let id = world::instance_id(&lua.globals().get::<Value>(target).unwrap()).unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        worker.globals().set("target", actor_instance(&worker, &actor, &id)).unwrap();
        worker.load(format!("target.{key}={edit}")).exec().unwrap();
        world::set_engine_property(&root, &id, key, value, None).unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.applied, 0, "{key}");
        assert_eq!(report.conflicts.len(), 1);
        lua.load(format!(r#"
            workspace:StepPhysics(.05,{{p}})
            assert(math.abs(p.AssemblyLinearVelocity.X-{speed})<.01,tostring(p.AssemblyLinearVelocity))
        "#)).exec().unwrap();
    }
}

#[test]
fn worker_constraint_settings_check_only_the_edited_input() {
    for change in ["Length", "Enabled", "Thickness"] {
        let (lua, root, worker, actor) = setup_worlds();
        lua.load(r#"
            rod=Instance.new("RodConstraint",workspace)
            rod.Length=4
            rod.Enabled=true
        "#).exec().unwrap();
        let id = world::instance_id(&lua.globals().get::<Value>("rod").unwrap()).unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        let edit = if change == "Enabled" { "Enabled=false" } else { "Length=8" };
        worker.load(format!("workspace.RodConstraint.{edit}")).exec().unwrap();
        let value = match change {
            "Enabled" => json!(false),
            "Length" => json!(12),
            _ => json!(0.5),
        };
        world::set_engine_property(&root, &id, change, value.clone(), None).unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.applied, usize::from(change == "Thickness"), "{change}");
        assert_eq!(report.conflicts.len(), usize::from(change != "Thickness"));
        for ctx in [&root, &actor] {
            assert_eq!(world::get_property(ctx, &id, change).unwrap(), value);
            if change == "Thickness" {
                assert_eq!(world::get_property(ctx, &id, "Length").unwrap().as_f64(), Some(8.0));
            }
        }
    }
}

#[test]
fn unrelated_host_wind_does_not_cancel_worker_gravity() {
    let (lua, root, worker, actor) = setup_worlds();
    worker.load("workspace.Gravity=42").exec().unwrap();
    root.borrow_mut().snapshot.patch_client_data(
        [("workspaceSettings".to_owned(), json!({"GlobalWind":[80,0,0]}))].into_iter().collect()
    );
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
    assert_eq!(report.applied, 1);
    for vm in [&lua, &worker] {
        vm.load("assert(workspace.Gravity==42 and workspace.GlobalWind.X==80)").exec().unwrap();
    }
}

#[test]
fn worker_environment_edits_respect_newer_host_settings_in_simulation() {
    for wind in [false, true] {
        let (lua, root, worker, actor) = setup_worlds();
        lua.load(r#"
            box=Instance.new("Part",workspace)
            box.Position=Vector3.new(0,100,0)
            box.CanCollide=false
        "#).exec().unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        let (edit, settings, check, motion) = if wind {
            ("workspace.GlobalWind=Vector3.new(-100,0,0)",
             json!({"FluidForces":"Experimental","GlobalWind":[100,0,0],"AirDensity":0.1,"Gravity":0}),
             "assert(workspace.GlobalWind.X==100)", "assert(box.AssemblyLinearVelocity.X>0)")
        } else {
            ("workspace.Gravity=0", json!({"Gravity":60}),
             "assert(workspace.Gravity==60)", "assert(math.abs(box.AssemblyLinearVelocity.Y+3)<.01)")
        };
        worker.load(edit).exec().unwrap();
        root.borrow_mut().snapshot.patch_client_data(
            [("workspaceSettings".to_owned(), settings)].into_iter().collect()
        );
        lua.load(check).exec().unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.applied, 0, "{edit}");
        assert_eq!(report.conflicts.len(), 1);
        for vm in [&lua, &worker] {
            vm.load(check).exec().unwrap();
        }
        lua.load("workspace:StepPhysics(.05,{box})").exec().unwrap();
        lua.load(motion).exec().unwrap();
    }
}

#[test]
fn worker_force_edits_cannot_reverse_newer_engine_acceleration() {
    for class in ["VectorForce", "BodyForce"] {
        let (lua, root, worker, actor) = setup_worlds();
        lua.load(format!(r#"
            workspace.Gravity=0
            local p=Instance.new("Part",workspace)
            p.Name="Driven"
            p.Position=Vector3.new(0,100,0)
            p.CanCollide=false
            f=Instance.new("{class}",p)
            if f:IsA("VectorForce") then
                f.Attachment0=Instance.new("Attachment",p)
                f.RelativeTo=Enum.ActuatorRelativeTo.World
            end
            f.Force=Vector3.zero
        "#)).exec().unwrap();
        let id = world::instance_id(&lua.globals().get::<Value>("f").unwrap()).unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        worker.load(format!("workspace.Driven.{class}.Force=Vector3.new(-100,0,0)")).exec().unwrap();
        world::set_engine_property(&root, &id, "Force", json!({"$vector3":[100,0,0]}), None).unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.applied, 0, "{class}");
        assert_eq!(report.conflicts.len(), 1);
        worker.load(format!("assert(workspace.Driven.{class}.Force.X==100)")).exec().unwrap();
        lua.load(r#"
            local p=workspace.Driven
            workspace:StepPhysics(.05,{p})
            assert(p.AssemblyLinearVelocity.X>0,tostring(p.AssemblyLinearVelocity))
        "#).exec().unwrap();
    }
}

#[test]
fn worker_material_edits_preserve_replicated_mass() {
    for (target, edit, update, density) in [
        ("part", "p.CustomPhysicalProperties=PhysicalProperties.new(3,.3,.5)",
            json!({"CustomPhysicalProperties":{"$physical_properties":[2,0.5,0.25,1,1,0]}}), 2.0),
        ("part", "p.MaterialVariant='Other'", json!({"MaterialVariantSerialized":"Dense"}), 2.0),
        ("part", "p.Material=Enum.Material.Metal", json!({"Material":{"$enum":{"type":"Material","value":512}}}), 0.35),
        ("dense", "p.CustomPhysicalProperties=PhysicalProperties.new(3,.3,.5)",
            json!({"CustomPhysicalProperties":{"$physical_properties":[4,0.5,0.25,1,1,0]}}), 4.0),
    ] {
        let (lua, root, worker, actor) = setup_worlds();
        root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":3,"actions":[
            {"kind":"create","sequence":1,"node":{"id":"ms","class_name":"MaterialService","name":"MaterialService","parent":"game","properties":{}}},
            {"kind":"create","sequence":2,"node":{"id":"dense","class_name":"MaterialVariant","name":"Dense","parent":"ms",
                "properties":{"BaseMaterial":{"$enum":{"type":"Material","value":256}},
                    "CustomPhysicalProperties":{"$physical_properties":[2,0.5,0.25,1,1,0]}}}},
            {"kind":"set","sequence":3,"id":"part","fields":{"Shape":1,"Size":{"$vector3":[2,2,2]},
                "Material":{"$enum":{"type":"Material","value":256}},
                "MaterialVariant":if target == "dense" { "Dense" } else { "" },"CustomPhysicalProperties":null}}
        ]}), None).unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        worker.globals().set("p", actor_instance(&worker, &actor, target)).unwrap();
        worker.load(edit).exec().unwrap();
        root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":4,"actions":[
            {"kind":"set","sequence":4,"id":target,"fields":update}
        ]}), None).unwrap();
        let check = format!("local m=workspace.Part:GetMass(); assert(math.abs(m-8*{density})<.001,tostring(m))");
        lua.load(&check).exec().unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.applied, 0, "{edit}");
        assert_eq!(report.conflicts.len(), 1);
        for vm in [&lua, &worker] {
            vm.load(&check).exec().unwrap();
        }
    }
}

#[test]
fn worker_geometry_checks_effective_replicated_part_fields() {
    for (key, initial, wire, newer, edit, expected) in [
        ("Size", json!({"$vector3":[2,2,2]}), "Size", json!({"$vector3":[6,2,2]}),
            "Vector3.new(3,3,3)", "p.Size.X==6"),
        ("Shape", json!(1), "shape", json!(0), "Enum.PartType.Cylinder", "p.Shape==Enum.PartType.Ball"),
        ("CollisionGroup", json!("Default"), "CollisionGroupReplicate", json!("\u{1}Ghost"),
            "'Players'", "p.CollisionGroup=='Ghost'"),
    ] {
        let (lua, root, worker, actor) = setup_worlds();
        let receive = |seq: u64, property: &str, value: &Json| {
            root.borrow_mut().apply_delta(&json!({
                "version":1,"delta":true,"sequence":seq,"actions":[
                    {"kind":"set","sequence":seq,"id":"part","property":property,"value":value}
                ]
            }), None).unwrap();
        };
        receive(1, key, &initial);
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        worker.load(format!("workspace.Part.{key}={edit}")).exec().unwrap();
        receive(2, wire, &newer);
        let check = format!("local p=workspace.Part; assert({expected}, '{key}')");
        lua.load(&check).exec().unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.applied, 0, "{key}");
        assert_eq!(report.conflicts.len(), 1, "{key}");
        for vm in [&lua, &worker] {
            vm.load(&check).exec().unwrap();
        }
    }
}

#[test]
fn replicated_physics_changes_preempt_worker_toggles_without_blocking_unrelated_edits() {
    for (key, initial, changed) in [
        ("Anchored", json!(false), json!(true)),
        ("CanCollide", json!(true), json!(false)),
        ("CanTouch", json!(true), json!(false)),
        ("CanQuery", json!(true), json!(false)),
        ("Massless", json!(false), json!(true)),
        ("RootPriority", json!(0), json!(12)),
    ] {
        let (lua, root, worker, actor) = setup_worlds();
        let receive = |seq: u64, value: &Json| {
            root.borrow_mut().apply_delta(&json!({
                "version":1,"delta":true,"sequence":seq,"actions":[
                    {"kind":"set","sequence":seq,"id":"part","property":key,"value":value}
                ]
            }), None).unwrap();
        };
        receive(1, &initial);
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        worker.load(format!(r#"
            local p=workspace.Part
            p.{key}={changed}
            p.{key}={initial}
            workspace:SetAttribute("Done",true)
        "#)).exec().unwrap();
        receive(2, &changed);
        let journal = actor_journal(&actor);
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
        assert_eq!(report.applied, 1, "{key}: {report:?}");
        assert_eq!(report.conflicts.len(), 2, "{key}");
        for ctx in [&root, &actor] {
            assert_eq!(world::get_property(ctx, "part", key).unwrap(), changed, "{key}");
        }
        lua.load("assert(workspace:GetAttribute('Done'))").exec().unwrap();
    }
}

#[test]
fn direct_worker_pivot_inputs_preserve_newer_engine_assignments() {
    for offset in [true, false] {
        let (lua, root, worker, actor) = setup_worlds();
        prepare_pivot_model(&lua, &root, &actor);
        let id = |name: &str| root.borrow().nodes.values().find(|n| n.name == name).unwrap().id.clone();
        let check = if offset {
            worker.load("workspace.Mover.A.PivotOffset=CFrame.new(5,0,0)").exec().unwrap();
            world::set_engine_property(&root, &id("A"), "PivotOffset",
                json!({"$cframe":{"position":[3,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}), None).unwrap();
            "assert(workspace.Mover.A.PivotOffset.X==3)"
        } else {
            worker.load("workspace.Mover.PrimaryPart=workspace.Mover.A").exec().unwrap();
            world::set_engine_property(&root, &id("Mover"), "PrimaryPart", json!({"$ref":id("B")}), None).unwrap();
            "assert(workspace.Mover.PrimaryPart==workspace.Mover.B)"
        };
        lua.load(check).exec().unwrap();
        let journal = actor_journal(&actor);
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
        assert_eq!(report.applied, 0, "{journal:?}");
        assert_eq!(report.conflicts.len(), 1);
        for vm in [&lua, &worker] {
            vm.load(check).exec().unwrap();
        }
    }
}

#[test]
fn direct_worker_pivot_keeps_unrelated_part_motion() {
    let (lua, root, worker, actor) = setup_worlds();
    prepare_pivot_model(&lua, &root, &actor);
    worker.load("workspace.Mover.WorldPivot=CFrame.new(10,0,0)").exec().unwrap();
    lua.load("workspace.Mover.A.Position=Vector3.new(7,0,0)").exec().unwrap();
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
    assert_eq!(report.applied, 1);
    for vm in [&lua, &worker] {
        vm.load("assert(workspace.Mover.WorldPivot.X==10 and workspace.Mover.A.Position.X==7)").exec().unwrap();
    }
}

#[test]
fn worker_world_pivot_write_respects_newer_engine_pivot() {
    let (lua, root, worker, actor) = setup_worlds();
    prepare_pivot_model(&lua, &root, &actor);
    worker.load("workspace.Mover.WorldPivot=CFrame.new(10,0,0)").exec().unwrap();
    let id = root.borrow().nodes.values().find(|n| n.name == "Mover").unwrap().id.clone();
    world::set_engine_property(
        &root, &id, "WorldPivot",
        json!({"$cframe":{"position":[99,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}), None,
    ).unwrap();
    lua.load("assert(workspace.Mover.WorldPivot.X==99)").exec().unwrap();
    let journal = actor_journal(&actor);
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
    assert_eq!(report.applied, 0);
    assert_eq!(report.conflicts.len(), 1);
    for vm in [&lua, &worker] {
        vm.load("assert(workspace.Mover.WorldPivot.X==99)").exec().unwrap();
    }
}

#[test]
fn worker_position_write_cannot_restore_an_outdated_rotation() {
    let (lua, root, worker, actor) = setup_worlds();
    prepare_pivot_model(&lua, &root, &actor);
    worker.load("workspace.Mover.A.Position=Vector3.new(10,0,0)").exec().unwrap();
    let id = root.borrow().nodes.values().find(|n| n.name == "A").unwrap().id.clone();
    world::set_engine_property(
        &root, &id, "CFrame",
        json!({"$cframe":{"position":[-2,0,0],"rotation":[0,-1,0,1,0,0,0,0,1]}}), None,
    ).unwrap();
    let journal = actor_journal(&actor);
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
    assert_eq!(report.applied, 0, "{journal:?}");
    assert_eq!(report.conflicts.len(), 1);
    for vm in [&lua, &worker] {
        vm.load("assert(workspace.Mover.A.CFrame.RightVector.Y==1)").exec().unwrap();
    }
}

#[test]
fn queued_model_moves_reject_newer_engine_poses_without_revision_changes() {
    for command in [
        "workspace.Mover:PivotTo(CFrame.new(10,0,0))",
        "workspace.Mover:TranslateBy(Vector3.new(10,0,0))",
        "workspace.Mover:MoveTo(Vector3.new(10,0,0))",
    ] {
        let (lua, root, worker, actor) = setup_worlds();
        prepare_pivot_model(&lua, &root, &actor);
        worker.load(command).exec().unwrap();
        let id = root.borrow().nodes.values().find(|n| n.name == "A").unwrap().id.clone();
        world::set_engine_property(
            &root, &id, "CFrame",
            json!({"$cframe":{"position":[99,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}), None,
        ).unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.applied, 0, "{command}");
        assert_eq!(report.conflicts.len(), 1);
        lua.load(r#"
            local m=workspace.Mover
            assert(m:GetPivot().X==0 and m.A.CFrame.X==99 and m.B.CFrame.X==2)
        "#).exec().unwrap();
    }
}

#[test]
fn actor_pivot_rechecks_connected_parts_before_moving_anything() {
    for (initial, change) in [(true, true), (false, true), (true, false)] {
        let (lua, root, worker, actor) = setup_worlds();
        prepare_pivot_model(&lua, &root, &actor);
        lua.load(format!(r#"
            local m=workspace.Mover
            local p=Instance.new("Part",workspace)
            p.Name="Follower"
            p.CFrame=CFrame.new(6,0,0)
            link=Instance.new("WeldConstraint",m.A)
            link.Enabled={initial}
            link.Part0,link.Part1=m.A,p
        "#)).exec().unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        worker.load("workspace.Mover:PivotTo(CFrame.new(10,0,0))").exec().unwrap();
        if change {
            lua.load("link.Enabled=not link.Enabled").exec().unwrap();
        }
        let journal = actor_journal(&actor);
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
        assert_eq!(report.conflicts.len(), usize::from(change));
        let dx = if change { 0 } else { 10 };
        lua.load(format!(r#"
            local m=workspace.Mover
            assert(m:GetPivot().X=={dx} and m.A.Position.X=={dx}-2 and m.B.Position.X=={dx}+2)
            assert(workspace.Follower.Position.X=={dx}+6)
        "#)).exec().unwrap();
    }
}

#[test]
fn stale_actor_pivot_rejects_the_entire_batch_without_moving_other_parts() {
    let (root_lua, root, actor_lua, actor) = setup_worlds();
    prepare_pivot_model(&root_lua, &root, &actor);
    actor_lua
        .load("workspace.Mover:PivotTo(CFrame.new(10,0,0))")
        .exec()
        .unwrap();
    root_lua
        .load("workspace.Mover.A.CFrame=CFrame.new(99,0,0)")
        .exec()
        .unwrap();
    let journal = actor_journal(&actor);
    let report = merge_actor_journal(&root_lua, &root, &actor, "worker", &journal).unwrap();
    assert_eq!(report.applied, 0);
    assert_eq!(report.conflicts.len(), 1);
    for vm in [&root_lua, &actor_lua] {
        vm.load(r#"
            local m=workspace.Mover
            assert(m.A.Position.X==99 and m.B.Position.X==2 and m:GetPivot().X==0)
        "#).exec().unwrap();
    }
}

#[test]
fn actor_properties_attributes_and_tags_merge_through_root_setters() {
    let (root_lua, root_world, actor_lua, actor_world) = setup_worlds();
    let part = actor_instance(&actor_lua, &actor_world, "part");
    part.set("Anchored", true).unwrap();
    part.call_method::<()>("SetAttribute", ("ActorMark", 73))
        .unwrap();
    let collection = actor_instance(&actor_lua, &actor_world, "collection");
    let target = actor_instance(&actor_lua, &actor_world, "part");
    collection
        .call_method::<()>("AddTag", (target, "actor-tag"))
        .unwrap();
    let journal = actor_journal(&actor_world);

    let report =
        merge_actor_journal(&root_lua, &root_world, &actor_world, "worker", &journal).unwrap();
    assert_eq!(report.applied, 3);
    assert!(report.conflicts.is_empty());
    assert_eq!(
        world::get_property(&root_world, "part", "Anchored").unwrap(),
        json!(true)
    );
    let root_part = actor_instance(&root_lua, &root_world, "part");
    assert_eq!(
        root_part
            .call_method::<i64>("GetAttribute", "ActorMark")
            .unwrap(),
        73
    );
    assert_eq!(
        root_world.borrow().nodes["part"].collection_tags,
        ["actor-tag"]
    );
    assert!(
        root_world.borrow().effects["mutations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["actor_origin"] == "worker")
            .count()
            >= 3
    );
}

#[test]
fn actor_create_is_adopted_only_with_its_reserved_instance_id() {
    let (root_lua, root_world, actor_lua, actor_world) = setup_worlds();
    let created =
        world::create_instance(&actor_lua, &actor_world, "Folder", Some("workspace")).unwrap();
    let id = world::instance_id(&created).unwrap();
    assert!(id.starts_with("local:actor:776f726b6572:"));
    let journal = actor_journal(&actor_world);
    let report =
        merge_actor_journal(&root_lua, &root_world, &actor_world, "worker", &journal).unwrap();
    assert_eq!(report.applied, 2);
    assert!(root_world.borrow().nodes.contains_key(&id));
    assert_eq!(
        root_world.borrow().nodes[&id].parent.as_deref(),
        Some("workspace")
    );

    let fabricated = json!({"kind":"create","node":{
        "id":"local:actor:6f74686572:1","class_name":"Folder","name":"fake",
        "parent":"workspace","properties":{},"server_owned":false
    }});
    assert!(merge_actor_journal(
        &root_lua,
        &root_world,
        &actor_world,
        "worker",
        &[fabricated]
    )
    .is_err());
}

#[test]
fn stale_actor_property_write_is_rejected_and_local_override_is_cleared() {
    let (root_lua, root_world, actor_lua, actor_world) = setup_worlds();
    let part = actor_instance(&actor_lua, &actor_world, "part");
    part.set("Anchored", true).unwrap();
    let journal = actor_journal(&actor_world);
    world::set_property(&root_lua, &root_world, "part", "Anchored", json!(false)).unwrap();
    let report =
        merge_actor_journal(&root_lua, &root_world, &actor_world, "worker", &journal).unwrap();
    assert_eq!(report.applied, 0);
    assert_eq!(report.conflicts, ["set:part.Anchored"]);
    assert_eq!(
        world::get_property(&root_world, "part", "Anchored").unwrap(),
        json!(false)
    );
    assert_eq!(
        world::get_property(&actor_world, "part", "Anchored").unwrap(),
        json!(false)
    );
}

#[test]
fn committed_actor_property_change_fires_in_peer_vm() {
    let (root_lua, root_world, actor_lua, actor_world) = setup_worlds();
    let peer_world = Rc::new(RefCell::new(root_world.borrow().fork_for_actor("peer")));
    let peer_lua = Lua::new();
    let peer_scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&peer_lua, &peer_scheduler).unwrap();
    super::super::install_bindings(&peer_lua, &peer_world).unwrap();
    let peer_part = world::instance(&peer_lua, &peer_world, "part").unwrap();
    peer_lua.globals().set("peer_part", peer_part).unwrap();
    peer_lua
        .load("seen=false; peer_part:GetPropertyChangedSignal('Anchored'):Connect(function() seen=true end)")
        .exec()
        .unwrap();

    let part = actor_instance(&actor_lua, &actor_world, "part");
    part.set("Anchored", true).unwrap();
    let journal = actor_journal(&actor_world);
    merge_actor_journal(&root_lua, &root_world, &actor_world, "worker", &journal).unwrap();
    sync_peer(&peer_lua, &peer_world, &root_world, &journal).unwrap();
    scheduler::step(
        &peer_lua,
        &peer_scheduler,
        Instant::now(),
        Duration::from_millis(30),
    );
    assert!(peer_lua.globals().get::<bool>("seen").unwrap());
}

#[test]
fn actor_refresh_fires_received_property_changes_only_where_listened() {
    let (root_lua, root_world, actor_lua, actor_world) = setup_worlds();
    root_world
        .borrow_mut()
        .apply_delta(
            &json!({"version":1,"delta":true,"sequence":1,"actions":[
                {"kind":"create","sequence":1,"node":{"id":"other","class_name":"Part","name":"Other",
                 "parent":"workspace","properties":{"Transparency":0.0}}}]}),
            None,
        )
        .unwrap();
    sync_peer(&actor_lua, &actor_world, &root_world, &[]).unwrap();
    let part = actor_instance(&actor_lua, &actor_world, "part");
    actor_lua.globals().set("part", part).unwrap();
    actor_lua
        .load("changed={}; part.Changed:Connect(function(k) table.insert(changed,k) end)\n\
               t=0; part:GetPropertyChangedSignal('Transparency'):Connect(function() t+=1 end)")
        .exec()
        .unwrap();
    let rows = vec![
        json!({"kind":"set","sequence":2,"id":"part","property":"Transparency","value":0.5}),
        json!({"kind":"set","sequence":3,"id":"other","property":"Transparency","value":0.25}),
        json!({"kind":"set","sequence":4,"id":"part","fields":{"Transparency":0.5,"Name":"Renamed"}}),
    ];
    root_world
        .borrow_mut()
        .apply_delta(&json!({"version":1,"delta":true,"sequence":4,"actions":rows.clone()}), None)
        .unwrap();
    // Only the listened instance's rows are planned.
    let listened = super::super::signals::ids_with_receivers(&actor_lua, &actor_world);
    let receipt = super::super::property_events::prepare_for_actor(&actor_lua, &actor_world, &rows, &listened);
    assert_eq!(receipt.rows(), 2, "rows 0 and 2 (part), not row 1 (other)");
    drop(receipt);
    sync_peer(&actor_lua, &actor_world, &root_world, &rows).unwrap();
    let scheduler = actor_lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    scheduler::step(&actor_lua, &scheduler, Instant::now(), Duration::from_millis(30));
    let changed: Vec<String> = actor_lua.load("return changed").eval().unwrap();
    assert_eq!(changed, ["Transparency", "Name"]);
    assert_eq!(actor_lua.load("return t").eval::<i64>().unwrap(), 1);
    assert_eq!(world::get_property(&actor_world, "other", "Transparency").unwrap(), json!(0.25));
    let _ = root_lua;
}

#[test]
fn status_strips_batch_revisions_without_changing_pose_payloads() {
    let rows = json!([
        {"kind":"bulk_move","_batch_results":{"p":8},"_base_local_revisions":{"p":4}},
        {"kind":"pose_batch","writes":[{"id":"p","_base_local_revision":8,
            "_result_local_revision":10,"fields":{"Position":{"$vector3":[1,2,3]}}}]}
    ]);
    let mut status = json!({"actor_id":"worker","mutations":rows,"world_effects":{"mutations":rows}});
    strip_internal_fields(&mut status);
    for path in ["/mutations", "/world_effects/mutations"] {
        let public = status.pointer(path).unwrap();
        assert_eq!(public[0], json!({"kind":"bulk_move","actor_origin":"worker"}));
        assert_eq!(public[1]["writes"][0], json!({"id":"p","fields":{"Position":{"$vector3":[1,2,3]}}}));
    }
}

#[test]
fn status_strips_internal_fences_but_keeps_actor_origin() {
    let mut status = json!({"actor_id":"worker","mutations":[{
        "kind":"set","_base_local_revision":4,"_result_local_revision":5
    }],"world_effects":{"mutations":[{
        "kind":"set","_base_local_revision":4,"_result_local_revision":5
    }]}});
    strip_internal_fields(&mut status);
    assert_eq!(status["mutations"][0]["actor_origin"], "worker");
    assert_eq!(
        status["world_effects"]["mutations"][0]["actor_origin"],
        "worker"
    );
    assert!(status["mutations"][0].get("_base_local_revision").is_none());
    assert!(status["mutations"][0].get("_result_local_revision").is_none());
    assert!(status["world_effects"]["mutations"][0].get("_result_local_revision").is_none());
    assert!(status["world_effects"]["mutations"][0]
        .get("_base_local_revision")
        .is_none());
}

#[test]
fn sequential_actor_writes_survive_independent_revision_counters() {
    let (root_lua,root,actor_lua,actor)=setup_worlds();
    root.borrow_mut().effects.clear(); actor.borrow_mut().effects.clear();
    // Fork-local work can consume revision numbers without a root mutation.
    for _ in 0..100 { world::bump_local_revision(&actor,"workspace").unwrap(); }
    actor_lua.load(r#"
        local p=workspace.Part
        p:SetAttribute('Destroyed',true)
        p:SetAttribute('Released',true)
        p.Anchored=true
        p:AddTag('watch')
        p:RemoveTag('watch')
        p:SetAttribute('Done',true)
    "#).exec().unwrap();
    let journal=actor_journal(&actor);
    let report=merge_actor_journal(&root_lua,&root,&actor,"worker",&journal).unwrap();
    assert!(report.conflicts.is_empty(),"{:?}",report.conflicts);
    assert_eq!(report.applied,6);
    root_lua.load("local p=workspace.Part; assert(p:GetAttribute('Destroyed') and p:GetAttribute('Released') and p:GetAttribute('Done') and p.Anchored and not p:HasTag('watch'))").exec().unwrap();
    actor.borrow_mut().effects.clear();
    actor_lua.load("workspace.Part:SetAttribute('NextFrame',true); workspace.Part.Anchored=false").exec().unwrap();
    let report=merge_actor_journal(&root_lua,&root,&actor,"worker",&actor_journal(&actor)).unwrap();
    assert!(report.conflicts.is_empty(),"{:?}",report.conflicts);
    assert_eq!(report.applied,2);
    root_lua.load("assert(workspace.Part:GetAttribute('NextFrame') and not workspace.Part.Anchored)").exec().unwrap();
}

#[test]
fn rejected_scale_and_bulk_moves_fence_all_follow_up_writes() {
    for operation in [
        "m:ScaleTo(amount)",
        "workspace:BulkMoveTo({m.A,m.B},{CFrame.new(-amount,0,0),CFrame.new(amount,0,0)})",
    ] {
        let (lua, root, worker, actor) = setup_worlds();
        prepare_pivot_model(&lua, &root, &actor);
        worker.load(format!(r#"
            local m,amount=workspace.Mover,4
            {operation}
            m.A.Transparency=.25
            m.B.Transparency=.5
            workspace.Part.Anchored=true
        "#)).exec().unwrap();
        lua.load(format!("local m,amount=workspace.Mover,6; {operation}")).exec().unwrap();
        let journal = actor_journal(&actor);
        for write in &journal[1..3] {
            let id = write["id"].as_str().unwrap();
            assert_eq!(root.borrow().nodes.local_revision(id), write["_base_local_revision"].as_u64());
        }
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
        assert_eq!(report.applied, 1, "{operation}: {report:?}");
        assert_eq!(report.conflicts.len(), 3);
        for vm in [&lua, &worker] {
            vm.load(r#"
                local m=workspace.Mover
                assert(m.A.Transparency==0 and m.B.Transparency==0)
                assert(workspace.Part.Anchored)
            "#).exec().unwrap();
        }
    }
}

#[test]
fn rejected_pivot_cannot_authorize_a_later_property_write() {
    let (lua, root, worker, actor) = setup_worlds();
    prepare_pivot_model(&lua, &root, &actor);
    worker.load(r#"
        workspace.Mover:PivotTo(CFrame.new(10,0,0))
        workspace.Mover.A.Transparency=.5
    "#).exec().unwrap();
    lua.load("workspace.Mover:PivotTo(CFrame.new(30,0,0))").exec().unwrap();
    let journal = actor_journal(&actor);
    let id = journal[1]["id"].as_str().unwrap();
    assert_eq!(root.borrow().nodes.local_revision(id), journal[1]["_base_local_revision"].as_u64());
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
    assert_eq!(report.applied, 0);
    assert_eq!(report.conflicts.len(), 2);
    for vm in [&lua, &worker] {
        vm.load(r#"
            local m=workspace.Mover
            assert(m:GetPivot().X==30 and m.A.Position.X==28 and m.A.Transparency==0)
        "#).exec().unwrap();
    }
}

#[test]
fn matching_revision_numbers_do_not_resurrect_rejected_worker_edits() {
    let (lua, root, worker, actor) = setup_worlds();
    worker.load(r#"
        local p=workspace.Part
        p:SetAttribute("Value",1)
        p:SetAttribute("Value",2)
        p.Anchored=true
        workspace.Name="Independent"
    "#).exec().unwrap();
    lua.load("workspace.Part:SetAttribute('Value',99)").exec().unwrap();
    let journal = actor_journal(&actor);
    assert_eq!(journal[1]["_base_local_revision"].as_u64(), root.borrow().nodes.local_revision("part"));
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
    assert_eq!(report.applied, 1, "{report:?}");
    assert_eq!(report.conflicts.len(), 3);
    for vm in [&lua, &worker] {
        vm.load(r#"
            assert(workspace.Part:GetAttribute("Value")==99)
            assert(not workspace.Part.Anchored and workspace.Name=="Independent")
        "#).exec().unwrap();
    }
}

#[test]
fn revision_translation_does_not_accept_a_stale_actor_write_chain() {
    let (root_lua,root,actor_lua,actor)=setup_worlds();
    root.borrow_mut().effects.clear(); actor.borrow_mut().effects.clear();
    for _ in 0..100 { world::bump_local_revision(&actor,"workspace").unwrap(); }
    actor_lua.load("workspace.Part:SetAttribute('Value',1); workspace.Part:SetAttribute('Value',2)").exec().unwrap();
    root_lua.load("workspace.Part:SetAttribute('Value',99)").exec().unwrap();
    let report=merge_actor_journal(&root_lua,&root,&actor,"worker",&actor_journal(&actor)).unwrap();
    assert_eq!(report.applied,0);
    assert_eq!(report.conflicts.len(),2);
    assert_eq!(root_lua.load("return workspace.Part:GetAttribute('Value')").eval::<i64>().unwrap(),99);
}

#[test]
fn replicated_reparent_preempts_queued_detach_move_and_destroy() {
    for edit in ["p.Parent=nil", "p.Parent=workspace.worker", "p:Destroy()"] {
        let (lua, root, worker, actor) = setup_worlds();
        worker.load(format!("local p=workspace.Part; {edit}")).exec().unwrap();
        root.borrow_mut().apply_delta(&json!({
            "version":1,"delta":true,"sequence":2,"actions":[
                {"kind":"create","sequence":1,"node":{"id":"new","class_name":"Folder",
                 "name":"New","parent":"workspace","properties":{}}},
                {"kind":"set","sequence":2,"id":"part","property":"Parent","value":{"$ref":"new"}}
            ]
        }), None).unwrap();
        let journal = actor_journal(&actor);
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
        assert_eq!(report.applied, 0, "{edit}");
        assert_eq!(report.conflicts.len(), 1);
        for vm in [&lua, &worker] {
            vm.load("assert(workspace.New.Part)").exec().unwrap();
        }
        assert_eq!(journal[0]["_base_parent"], "workspace");
        let mut status = json!({"actor_id":"worker","mutations":journal});
        strip_internal_fields(&mut status);
        assert!(status["mutations"][0].get("_base_parent").is_none());
    }
}

#[test]
fn actor_constructor_keeps_new_instance_unparented_when_destination_disappears() {
    let (lua, root, worker, actor) = setup_worlds();
    worker.load("fresh=Instance.new('Folder',workspace.Part)").exec().unwrap();
    let journal = actor_journal(&actor);
    let id = journal[0]["node"]["id"].as_str().unwrap();
    lua.load("workspace.Part:Destroy()").exec().unwrap();
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &journal).unwrap();
    assert_eq!(report.applied, 1);
    assert_eq!(report.first_conflict, Some(1));
    assert!(root.borrow().nodes[id].parent.is_none());
    worker.load("assert(fresh.Parent == nil)").exec().unwrap();
}

#[test]
fn actor_parent_conflicts_do_not_abort_unrelated_writes() {
    for change in ["workspace.Dest:Destroy()", "workspace.Dest.Parent=workspace.Part"] {
        let (lua, root, worker, actor) = setup_worlds();
        lua.load("Instance.new('Folder',workspace).Name='Dest'").exec().unwrap();
        actor.borrow_mut().sync_actor_fork(&root.borrow());
        worker.load(r#"
            workspace.Part.Parent=workspace.Dest
            workspace.Dest.Part.Name='Stale'
            workspace:SetAttribute('Done',true)
        "#).exec().unwrap();
        lua.load(change).exec().unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.applied, 1);
        assert_eq!(report.conflicts.len(), 2);
        assert_eq!(report.first_conflict, Some(0));
        for vm in [&lua, &worker] {
            vm.load("assert(workspace.Part and workspace:GetAttribute('Done'))").exec().unwrap();
        }
    }
}

#[test]
fn actor_destroy_cannot_follow_a_replicated_child_out_of_its_subtree() {
    let (lua, root, worker, actor) = setup_worlds();
    root.borrow_mut().apply_delta(&json!({
        "version":1,"delta":true,"sequence":1,"actions":[
            {"kind":"create","sequence":1,"node":{"id":"child","class_name":"Folder",
             "name":"Child","parent":"part","properties":{}}}
        ]
    }), None).unwrap();
    actor.borrow_mut().sync_actor_fork(&root.borrow());
    worker.load("assert(workspace.Part.Child); workspace.Part:Destroy()").exec().unwrap();
    root.borrow_mut().apply_delta(&json!({
        "version":1,"delta":true,"sequence":2,"actions":[
            {"kind":"set","sequence":2,"id":"child","property":"Parent","value":{"$ref":"workspace"}}
        ]
    }), None).unwrap();
    lua.load("assert(workspace.Child)").exec().unwrap();
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
    assert_eq!(report.applied, 0);
    assert_eq!(report.conflicts.len(), 1);
    for vm in [&lua, &worker] {
        vm.load("assert(workspace.Part and workspace.Child)").exec().unwrap();
    }
}

#[test]
fn actor_destroy_checks_new_descendants_but_allows_unrelated_additions() {
    for (parent, conflict) in [("workspace.Mover.A", true), ("workspace", false)] {
        let (lua, root, worker, actor) = setup_worlds();
        prepare_pivot_model(&lua, &root, &actor);
        worker.load("workspace.Mover:Destroy()").exec().unwrap();
        lua.load(format!("Instance.new('Folder', {parent}).Name='NewChild'")).exec().unwrap();
        let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
        assert_eq!(report.applied, usize::from(!conflict));
        assert_eq!(report.conflicts.len(), usize::from(conflict));
        for vm in [&lua, &worker] {
            if conflict {
                vm.load("assert(workspace.Mover.A.NewChild and workspace.Mover.B)").exec().unwrap();
            } else {
                vm.load("assert(workspace.NewChild and not workspace:FindFirstChild('Mover'))").exec().unwrap();
            }
        }
    }
}

#[test]
fn actor_created_then_destroyed_instances_replay_their_tagged_lifetime() {
    let (root_lua,root,actor_lua,actor)=setup_worlds();
    root.borrow_mut().effects.clear(); actor.borrow_mut().effects.clear();
    root_lua.load(r#"
        events={}; local cs=game:GetService('CollectionService')
        cs:GetInstanceAddedSignal('ephemeral'):Connect(function(item) table.insert(events,'+'..item.Name) end)
        cs:GetInstanceRemovedSignal('ephemeral'):Connect(function(item) table.insert(events,'-'..item.Name) end)
    "#).exec().unwrap();
    actor_lua.load(r#"
        local folder=Instance.new('Folder',workspace); folder.Name='Transient'
        local item=Instance.new('Part',folder); item.Name='Tagged'; item:AddTag('ephemeral')
        folder:Destroy()
    "#).exec().unwrap();
    let journal=actor_journal(&actor);
    let report=merge_actor_journal(&root_lua,&root,&actor,"worker",&journal).unwrap();
    assert_eq!(report.applied,journal.len());
    assert!(report.conflicts.is_empty(),"{:?}",report.conflicts);
    root_lua.load("assert(workspace:FindFirstChild('Transient')==nil and #game:GetService('CollectionService'):GetTagged('ephemeral')==0)").exec().unwrap();
    let sched=root_lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let step=scheduler::step(&root_lua,&sched,Instant::now(),Duration::from_millis(100));
    assert!(step.errors.is_empty(),"{:?}",step.errors);
    assert_eq!(root_lua.load("return table.concat(events,',')").eval::<String>().unwrap(),"+Tagged,-Tagged");
}

#[test]
fn destroyed_actor_sources_require_a_matching_later_destroy_fence() {
    let (root_lua,root,actor_lua,actor)=setup_worlds();
    root.borrow_mut().effects.clear(); actor.borrow_mut().effects.clear();
    actor_lua.load("local p=Instance.new('Part',workspace); p:Destroy()").exec().unwrap();
    let mut journal=actor_journal(&actor);
    journal.retain(|row|row["kind"]!="destroy");
    let error=merge_actor_journal(&root_lua,&root,&actor,"worker",&journal).unwrap_err();
    assert!(error.to_string().contains("destroyed node"),"{error}");
    assert!(!root.borrow().nodes.ids().any(|id|id.starts_with("local:actor:")));
}

#[test]
fn actor_movement_uses_committed_prefix_before_a_later_conflict() {
    let (root_lua,root,actor_lua,actor)=setup_worlds();
    root_lua.load("local p=Instance.new('Part',workspace);p.Name='Other'").exec().unwrap();
    actor.borrow_mut().sync_actor_fork(&root.borrow());
    root.borrow_mut().effects.clear();actor.borrow_mut().effects.clear();
    actor_lua.load("workspace.Part.Anchored=true;workspace.Other.Anchored=true").exec().unwrap();
    let journal=actor_journal(&actor);assert_eq!(journal.len(),2);
    root_lua.load("workspace.Other.Name='ChangedByRoot'").exec().unwrap();
    let trace=merge_actor_journal_traced(&root_lua,&root,&actor,"worker",&journal,true).unwrap();
    assert_eq!(trace.first_conflict,Some(1));assert_eq!(trace.mutation_cursors.len(),3);
    let status=json!({"movement_intents":[
        {"sequence":1,"mutation_cursor":1,"kind":"Move","instance_id":"hum","vector":[1,0,0],"relative_to_camera":false},
        {"sequence":2,"mutation_cursor":2,"kind":"Move","instance_id":"hum","vector":[2,0,0],"relative_to_camera":false}
    ]});
    let report=super::super::actor_movement::forward(&root_lua,&root,"worker",&status,&trace);
    assert_eq!(report["forwarded"],1);assert_eq!(report["rejected"],1);
    let w=root.borrow();let rows=w.effects["movement_intents"].as_array().unwrap();
    assert_eq!(rows.len(),1);assert_eq!(rows[0]["mutation_cursor"],trace.mutation_cursors[1]);
    assert_eq!(rows[0]["actor_origin"],"worker");assert_eq!(rows[0]["vector"],json!([1,0,0]));
}
#[test]
fn failed_actor_merge_restores_root_intent_emission_and_rejects_captured_commands() {
    let (root_lua,root,_actor_lua,actor)=setup_worlds();
    assert!(merge_actor_journal_traced(&root_lua,&root,&actor,"worker",&[json!({"kind":"invalid"})],true).is_err());
    let trace=MergeReport{mutation_cursors:vec![0],..Default::default()};
    let status=json!({"shadow_merge_error":"bad journal","movement_intents":[{"sequence":1,"mutation_cursor":0,"kind":"Move"}]});
    let report=super::super::actor_movement::forward(&root_lua,&root,"worker",&status,&trace);
    assert_eq!(report["forwarded"],0);assert_eq!(report["rejected"],1);
    root_lua.load("local h=Instance.new('Humanoid',workspace);h:Move(Vector3.new(1,0,0))").exec().unwrap();
    assert_eq!(root.borrow().effects["movement_intents"].as_array().unwrap().len(),1);
}

#[test]
fn actor_live_collections_follow_each_root_sync_without_a_frame() {
    let (lua, root, alua, actor) = setup_worlds();
    alua.load(r#"
        events=""
        local c=game:GetService("CollectionService"):CreateCollection("Part[Anchored=true]",workspace)
        function c.OnAdded(p) events ..= "+" .. p.Name end
        function c.OnRemoved(p) events ..= "-" .. p.Name end
    "#).exec().unwrap();
    for (value, replay) in [(true, true), (true, true), (false, true), (true, false), (false, false)] {
        root.borrow_mut().effects.clear();
        lua.load(format!("workspace.Part.Anchored={value}")).exec().unwrap();
        let rows = if replay { actor_journal(&root) } else { Vec::new() };
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &rows).unwrap();
        assert_eq!(alua.load("return workspace.Part.Anchored").eval::<bool>().unwrap(), value);
    }
    assert_eq!(alua.globals().get::<String>("events").unwrap(), "+Part-Part+Part-Part");
}

#[test]
fn actor_partial_attribute_updates_compare_the_last_reported_value() {
    let (lua, root, alua, actor) = setup_worlds();
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
    alua.load(r#"
        seen = 0
        workspace.Part:GetAttributeChangedSignal("Score"):Connect(function() seen += 1 end)
    "#).exec().unwrap();
    let queue = alua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    for (writes, reported, expected) in [
        ("1, 2, 3", 2, 3),
        ("4, 3", 1, 5),
        ("5, 6", 2, 7),
        ("7, false", 1, 9),
    ] {
        root.borrow_mut().effects.clear();
        lua.load(format!(r#"
            for _, value in {{{writes}}} do
                workspace.Part:SetAttribute("Score", value or nil)
            end
        "#)).exec().unwrap();
        let rows = actor_journal(&root);
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &rows[..reported]).unwrap();
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
        let step = scheduler::step(&alua, &queue, Instant::now(), Duration::from_secs(1));
        assert!(step.errors.is_empty(), "{:?}", step.errors);
        assert_eq!(alua.globals().get::<i32>("seen").unwrap(), expected, "{writes}");
    }
}

#[test]
fn actor_partial_hierarchy_journal_finishes_from_last_reported_parent() {
    let (_, root, alua, actor) = setup_worlds();
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
    alua.load(r#"
        local p = workspace.Part
        events, parents = "", 0
        p.AncestryChanged:Connect(function(child, parent)
            assert(child == p)
            events ..= parent and parent.Name or "-"
        end)
        p:GetPropertyChangedSignal("Parent"):Connect(function() parents += 1 end)
    "#).exec().unwrap();
    let queue = alua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let move_to = |seq, id| json!({"kind":"set","sequence":seq,"id":"part","fields":{"Parent":{"$ref":id}}});
    for (rows, count, expected, parents) in [
        (vec![move_to(1,"worker"), move_to(2,"workspace")], 1, "workerWorkspace", 2),
        (vec![move_to(3,"worker")], 1, "workerWorkspaceworker", 3),
        (vec![json!({"kind":"set","sequence":4,"id":"part","fields":{"Anchored":true}}),
            move_to(5,"workspace")], 1, "workerWorkspaceworkerWorkspace", 4),
    ] {
        root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,
            "sequence":rows.last().unwrap()["sequence"],"actions":rows}),None).unwrap();
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &rows[..count]).unwrap();
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
        let step = scheduler::step(&alua, &queue, Instant::now(), Duration::from_secs(1));
        assert!(step.errors.is_empty(), "{:?}", step.errors);
        assert_eq!(alua.globals().get::<String>("events").unwrap(), expected);
        assert_eq!(alua.globals().get::<i32>("parents").unwrap(), parents);
    }
}

#[test]
fn actor_partial_tag_journal_reconciles_final_membership_in_order() {
    let (_, root, alua, actor) = setup_worlds();
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
    alua.load(r#"
        local cs = game:GetService("CollectionService")
        events = ""
        for _, key in {"A", "B"} do
            cs:GetInstanceAddedSignal(key):Connect(function(p)
                assert(p == workspace.Part)
                events ..= "+" .. key
            end)
            cs:GetInstanceRemovedSignal(key):Connect(function(p)
                assert(p == workspace.Part)
                events ..= "-" .. key
            end)
        end
    "#).exec().unwrap();
    let queue = alua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let tags = |seq, values: &[&str]| json!({"kind":"set_tags","sequence":seq,"id":"part","tags":values});
    for (rows, count, expected) in [
        (vec![tags(1,&["A"]), tags(2,&["A","B"])], 1, "+A+B"),
        (vec![tags(3,&["B"]), tags(4,&["A","B"]), tags(5,&[])], 2, "+A+B-A+A-A-B"),
        (vec![tags(6,&["A"]), tags(7,&[])], 2, "+A+B-A+A-A-B+A-A"),
    ] {
        root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,
            "sequence":rows.last().unwrap()["sequence"],"actions":rows}),None).unwrap();
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &rows[..count]).unwrap();
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
        let step = scheduler::step(&alua, &queue, Instant::now(), Duration::from_secs(1));
        assert!(step.errors.is_empty(), "{:?}", step.errors);
        assert_eq!(alua.globals().get::<String>("events").unwrap(), expected);
    }
}

/// A reparent root's journal does not carry still takes the tagged instances
/// below it out of (and back into) an Actor's CollectionService view, and the
/// refresh checks only the tagged instances under what changed: any header
/// change on either side (every new instance in a streaming game) used to make
/// it read every tagged instance before and after the merge.
#[test]
fn actor_tag_view_follows_unjournaled_reparents_without_reading_every_tag() {
    let (_, root, alua, actor) = setup_worlds();
    root.borrow_mut().apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":3,"actions":[
        {"kind":"create","sequence":1,"node":{"id":"box","class_name":"Folder","name":"Box","parent":"workspace"}},
        {"kind":"create","sequence":2,"node":{"id":"inner","class_name":"Part","name":"Inner","parent":"box",
            "collection_tags":["T"],"collection_tags_known":true}},
        {"kind":"create","sequence":3,"node":{"id":"other","class_name":"Part","name":"Other","parent":"workspace",
            "collection_tags":["T"],"collection_tags_known":true}}
    ]}), None).unwrap();
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
    alua.load(r#"
        local cs = game:GetService("CollectionService")
        assert(#cs:GetTagged("T") == 2)
        events = ""
        cs:GetInstanceAddedSignal("T"):Connect(function(p) events ..= "+" .. p.Name end)
        cs:GetInstanceRemovedSignal("T"):Connect(function(p) events ..= "-" .. p.Name end)
    "#).exec().unwrap();
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
    let queue = alua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let full = || super::super::collection_events::TAG_SNAPSHOT_FULL.with(std::cell::Cell::get);
    let scoped = || super::super::collection_events::TAG_SNAPSHOT_SCANS.with(std::cell::Cell::get);
    let (full_before, scoped_before) = (full(), scoped());
    for (sequence, parent, expected) in [
        (4u64, serde_json::Value::Null, "-Inner"),
        (6, serde_json::json!({"$ref":"workspace"}), "-Inner+Inner"),
    ] {
        root.borrow_mut().apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":sequence + 1,"actions":[
            {"kind":"set_property","sequence":sequence,"id":"box","key":"Parent","value":parent},
            {"kind":"create","sequence":sequence + 1,"node":{"id":format!("n{sequence}"),"class_name":"Part",
                "name":"New","parent":"workspace"}}
        ]}), None).unwrap();
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
        let step = scheduler::step(&alua, &queue, Instant::now(), Duration::from_secs(1));
        assert!(step.errors.is_empty(), "{:?}", step.errors);
        assert_eq!(alua.globals().get::<String>("events").unwrap(), expected);
    }
    assert_eq!(full(), full_before, "a refresh read every tagged instance");
    assert_eq!(scoped() - scoped_before, 2, "refreshes after a header change");
}

/// Random reparents (of tagged parts and of the folders above them), removals,
/// creations and tag writes in root, most of them not journaled: after each
/// refresh, the set an Actor keeps from CollectionService's added and removed
/// signals must equal the tagged instances a walk of its DataModel finds.
#[test]
fn actor_tag_signals_follow_random_unjournaled_hierarchy_changes() {
    use std::collections::{HashMap, HashSet};
    for seed in 1..=2u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let (_, root, alua, actor) = setup_worlds();
        let mut sequence = 0u64;
        let mut actions = Vec::new();
        // What the test sent: each instance's parent (None: nil) and the removed ones.
        let mut parent_of: HashMap<String, Option<String>> = HashMap::new();
        let mut dead: HashSet<String> = HashSet::new();
        let folders: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
        for (i, folder) in folders.iter().enumerate() {
            sequence += 1;
            // f0..f4 under workspace, f5..f9 under an earlier folder: no cycles.
            let parent = if i < 5 { "workspace".to_owned() } else { folders[i - 5].clone() };
            actions.push(json!({"kind":"create","sequence":sequence,"node":{"id":folder,"class_name":"Folder",
                "name":folder,"parent":parent}}));
            parent_of.insert(folder.clone(), Some(parent));
        }
        let mut parts: Vec<String> = Vec::new();
        for i in 0..60 {
            sequence += 1;
            let id = format!("p{i}");
            let tags: Vec<&str> = match i % 4 { 0 => vec!["T"], 1 => vec!["U"], 2 => vec!["T", "U"], _ => vec![] };
            actions.push(json!({"kind":"create","sequence":sequence,"node":{"id":id,"class_name":"Part","name":id,
                "parent":folders[i % 10],"collection_tags":tags,"collection_tags_known":true}}));
            parent_of.insert(id.clone(), Some(folders[i % 10].clone()));
            parts.push(id);
        }
        root.borrow_mut()
            .apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":actions}), None)
            .unwrap();
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
        alua.load(r#"
            local cs = game:GetService("CollectionService")
            view = {T = {}, U = {}}
            for _, tag in {"T", "U"} do
                for _, p in cs:GetTagged(tag) do view[tag][p] = true end
                cs:GetInstanceAddedSignal(tag):Connect(function(p) view[tag][p] = true end)
                cs:GetInstanceRemovedSignal(tag):Connect(function(p) view[tag][p] = nil end)
            end
            function check()
                local all = game:GetDescendants()
                for _, tag in {"T", "U"} do
                    local want = {}
                    for _, d in all do
                        if cs:HasTag(d, tag) then want[d] = true end
                    end
                    for p in view[tag] do
                        if not want[p] then return "extra " .. tag .. " " .. p.Name end
                    end
                    for p in want do
                        if not view[tag][p] then return "missing " .. tag .. " " .. p.Name end
                    end
                end
                return "ok"
            end
        "#).exec().unwrap();
        let queue = alua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
        let mut created = 0;
        let mut log: Vec<String> = Vec::new();
        for round in 0..120 {
            let mut rows = Vec::new();
            for _ in 0..(1 + next() % 6) {
                let live_folders: Vec<String> = folders.iter().filter(|f| !dead.contains(*f)).cloned().collect();
                let live_parts: Vec<String> = parts.iter().filter(|p| !dead.contains(*p)).cloned().collect();
                let r = next() % 100;
                let pick = |v: &Vec<String>, n: u64| v[(n % v.len() as u64) as usize].clone();
                sequence += 1;
                let row = if r < 25 && !live_folders.is_empty() {
                    // Move a folder: under workspace, under nothing, or back under its folder.
                    let folder = pick(&live_folders, next());
                    let index: usize = folder[1..].parse().unwrap();
                    let parent = match next() % 3 {
                        0 => None,
                        2 if index >= 5 && !dead.contains(&folders[index - 5]) => Some(folders[index - 5].clone()),
                        _ => Some("workspace".to_owned()),
                    };
                    parent_of.insert(folder.clone(), parent.clone());
                    json!({"kind":"set","sequence":sequence,"id":folder,
                        "fields":{"Parent":parent.map_or(json!(null), |p| json!({"$ref":p}))}})
                } else if r < 50 && !live_parts.is_empty() {
                    let part = pick(&live_parts, next());
                    let parent = if next() % 5 == 0 || live_folders.is_empty() { None } else { Some(pick(&live_folders, next())) };
                    parent_of.insert(part.clone(), parent.clone());
                    json!({"kind":"set","sequence":sequence,"id":part,
                        "fields":{"Parent":parent.map_or(json!(null), |p| json!({"$ref":p}))}})
                } else if r < 65 && !live_parts.is_empty() {
                    let part = pick(&live_parts, next());
                    let tags: Vec<&str> = match next() % 4 { 0 => vec!["T"], 1 => vec!["U"], 2 => vec!["T", "U"], _ => vec![] };
                    json!({"kind":"set_tags","sequence":sequence,"id":part,"tags":tags})
                } else if r < 74 && (live_parts.len() > 5 || live_folders.len() > 3) {
                    // A removal takes the instance and everything below it.
                    let target = if r < 72 && live_parts.len() > 5 { pick(&live_parts, next()) } else { pick(&live_folders, next()) };
                    let mut gone = vec![target.clone()];
                    let mut k = 0;
                    while k < gone.len() {
                        let up = gone[k].clone();
                        for (child, parent) in &parent_of {
                            if parent.as_deref() == Some(up.as_str()) && !dead.contains(child) && !gone.contains(child) {
                                gone.push(child.clone());
                            }
                        }
                        k += 1;
                    }
                    dead.extend(gone);
                    json!({"kind":"remove","sequence":sequence,"id":target})
                } else if !live_folders.is_empty() {
                    created += 1;
                    let id = format!("n{created}");
                    let tags: Vec<&str> = match next() % 3 { 0 => vec!["T"], 1 => vec!["U"], _ => vec![] };
                    let parent = pick(&live_folders, next());
                    parent_of.insert(id.clone(), Some(parent.clone()));
                    parts.push(id.clone());
                    json!({"kind":"create","sequence":sequence,"node":{"id":id,"class_name":"Part","name":id,
                        "parent":parent,"collection_tags":tags,"collection_tags_known":true}})
                } else {
                    continue;
                };
                rows.push(row);
            }
            if rows.is_empty() {
                continue;
            }
            log.extend(rows.iter().map(|row| row.to_string()));
            // Twice a run, a burst of unrelated instances moves root's header log past
            // the last refresh's mark (the refresh then compares every tagged instance);
            // the next round removes them again.
            if round == 30 || round == 75 {
                sequence += 1;
                rows.push(json!({"kind":"create","sequence":sequence,"node":{"id":format!("bulk{round}"),
                    "class_name":"Folder","name":"Bulk","parent":"workspace"}}));
                for k in 0..9_000 {
                    sequence += 1;
                    rows.push(json!({"kind":"create","sequence":sequence,"node":{"id":format!("x{round}_{k}"),
                        "class_name":"Part","name":"X","parent":format!("bulk{round}")}}));
                }
            } else if round == 31 || round == 76 {
                sequence += 1;
                rows.push(json!({"kind":"remove","sequence":sequence,"id":format!("bulk{}", round - 1)}));
            }
            root.borrow_mut()
                .apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":rows.clone()}), None)
                .unwrap();
            let journaled = match next() % 3 { 0 => rows.len(), 1 => (next() % rows.len() as u64) as usize, _ => 0 };
            world::sync_actor_fork_with_lua(&alua, &actor, &root, &rows[..journaled]).unwrap();
            if next() % 2 == 0 {
                world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
            }
            let step = scheduler::step(&alua, &queue, Instant::now(), Duration::from_secs(1));
            assert!(step.errors.is_empty(), "{:?}", step.errors);
            let verdict: String = alua.load("return check()").eval().unwrap();
            if verdict != "ok" {
                let tail = log.len().saturating_sub(40);
                panic!("seed {seed} round {round} (journaled {journaled} of {}): {verdict}\nlast rows:\n{}",
                    rows.len(), log[tail..].join("\n"));
            }
        }
    }
}

#[test]
fn actor_property_journal_keeps_unrelated_snapshot_changes_and_touch_teardown() {
    let (lua, root, alua, actor) = setup_worlds();
    lua.load("workspace.Part.CanTouch = true").exec().unwrap();
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
    alua.load(r#"
        local p = workspace.Part
        touch = p.Touched:Connect(function() end)
        events = {}
        p.Changed:Connect(function(key) table.insert(events,key) end)
    "#).exec().unwrap();
    lua.load("workspace.Part.CanTouch=false; workspace.Part.Anchored=true").exec().unwrap();
    root.borrow_mut().effects.clear();
    lua.load("workspace.Part.Transparency=0.25; workspace.Part.Transparency=0.5").exec().unwrap();
    let rows = actor_journal(&root);
    assert_eq!(rows.len(), 2);
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &rows).unwrap();
    alua.load("assert(not workspace.Part.CanTouch and touch.Connected, 'listener dropped')").exec().unwrap();
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
    let queue = alua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let step = scheduler::step(&alua, &queue, Instant::now(), Duration::from_secs(1));
    assert!(step.errors.is_empty(), "{:?}", step.errors);
    let events: String = alua.load("return table.concat(events, ',')").eval().unwrap();
    assert_eq!(events, "Transparency,Transparency,Anchored,CanTouch");
}

#[test]
fn actor_merges_snapshot_attributes_with_partial_journals_once() {
    for mixed in [false, true] {
        let (lua, root, alua, actor) = setup_worlds();
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
        alua.load(r#"
            events = ""
            local p = workspace.Part
            p.AttributeChanged:Connect(function(key) events ..= key end)
            p:GetAttributeChangedSignal("Score"):Connect(function() events ..= "!" end)
        "#).exec().unwrap();
        root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":1,"actions":[
            {"sequence":1,"kind":"set","id":"part","fields":{},"attribute_snapshot":{
                "attributes_known":true,"attributes":{"Score":7}}}
        ]}), None).unwrap();
        root.borrow_mut().effects.clear();
        lua.load("local p=workspace.Part; p:SetAttribute('A',1); p:SetAttribute('A',2)").exec().unwrap();
        if mixed { lua.load("workspace.Part.Anchored=true").exec().unwrap(); }
        let rows = actor_journal(&root);
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &rows).unwrap();
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
        let queue = alua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
        let step = scheduler::step(&alua, &queue, Instant::now(), Duration::from_secs(1));
        assert!(step.errors.is_empty(), "{:?}", step.errors);
        assert_eq!(alua.globals().get::<String>("events").unwrap(), "AAScore!", "mixed={mixed}");
    }
}

#[test]
fn actor_attribute_journal_preserves_other_snapshot_notifications() {
    let (lua, root, alua, actor) = setup_worlds();
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
    alua.load(r#"
        events = {}
        local p = workspace.Part
        local function note(s) table.insert(events, s) end
        p.AttributeChanged:Connect(note)
        p:GetPropertyChangedSignal("Anchored"):Connect(function() note("anchored") end)
        p.AncestryChanged:Connect(function() note("parent") end)
        game:GetService("CollectionService"):GetInstanceAddedSignal("watch"):Connect(function() note("tag") end)
    "#).exec().unwrap();
    root.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":2,"actions":[
        {"sequence":1,"kind":"set","id":"part","fields":{"Anchored":true,"Parent":{"$ref":"worker"}}},
        {"sequence":2,"kind":"set_tags","id":"part","tags":["watch"]}
    ]}), None).unwrap();
    root.borrow_mut().effects.clear();
    lua.load("local p=workspace.worker.Part; p:SetAttribute('A',1); p:SetAttribute('A',nil)").exec().unwrap();
    let rows = actor_journal(&root);
    assert_eq!(rows.len(), 2);
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &rows).unwrap();
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &[]).unwrap();
    let queue = alua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let step = scheduler::step(&alua, &queue, Instant::now(), Duration::from_secs(1));
    assert!(step.errors.is_empty(), "{:?}", step.errors);
    let events: String = alua.load("table.sort(events); return table.concat(events, ',')").eval().unwrap();
    assert_eq!(events, "A,A,anchored,parent,tag");
}

#[test]
fn actor_attribute_batch_keeps_intermediate_changes_in_write_order() {
    let (lua, root, alua, actor) = setup_worlds();
    root.borrow_mut().effects.clear();
    alua.load(r#"
        events = ""
        workspace.Part.AttributeChanged:Connect(function(key) events ..= key end)
    "#).exec().unwrap();
    lua.load(r#"
        local p = workspace.Part
        p:SetAttribute("Z", 1)
        workspace:SetAttribute("Quiet", true)
        p:SetAttribute("A", 2)
        p:SetAttribute("Z", nil)
        p:SetAttribute("B", 3)
    "#).exec().unwrap();
    let rows = actor_journal(&root);
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|row| row["kind"] == "attribute"));
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &rows).unwrap();
    let queue = alua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let step = scheduler::step(&alua, &queue, Instant::now(), Duration::from_secs(1));
    assert!(step.errors.is_empty(), "{:?}", step.errors);
    assert_eq!(alua.globals().get::<String>("events").unwrap(), "ZAZB");
    alua.load("assert(workspace:GetAttribute('Quiet') and workspace.Part:GetAttribute('Z') == nil)").exec().unwrap();
}

#[test]
fn actor_attribute_collection_tracks_unobserved_parts() {
    let (lua, root, alua, actor) = setup_worlds();
    alua.load(r#"
        events = ""
        local c = game:GetService("CollectionService"):CreateCollection("Part[$Score>=3]", workspace)
        function c.OnAdded(p) events ..= "+" .. p.Name end
        function c.OnRemoved(p) events ..= "-" .. p.Name end
    "#).exec().unwrap();
    for (score, expected) in [(1,""), (3,"+Part"), (4,"+Part"), (2,"+Part-Part")] {
        root.borrow_mut().effects.clear();
        lua.load(format!("workspace.Part:SetAttribute('Score', {score})")).exec().unwrap();
        world::sync_actor_fork_with_lua(&alua, &actor, &root, &actor_journal(&root)).unwrap();
        assert_eq!(alua.globals().get::<String>("events").unwrap(), expected);
    }
}

#[test]
fn actor_attributes_follow_root_attribute_changes() {
    let (lua, root, alua, actor) = setup_worlds();
    lua.load(r#"workspace.Part:SetAttribute("Coins", 5)"#).exec().unwrap();
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &actor_journal(&root)).unwrap();
    root.borrow_mut().effects.clear();
    alua.load(
        r#"
        assert(workspace.Part:GetAttribute("Coins") == 5)
        assert(workspace.Part:FindFirstChild("$AttributeCoins") == nil, "an attribute is no child")
    "#,
    )
    .exec()
    .unwrap();
    lua.load(r#"workspace.Part:SetAttribute("Coins", 9)"#).exec().unwrap();
    let journal = actor_journal(&root);
    assert!(!journal.is_empty());
    world::sync_actor_fork_with_lua(&alua, &actor, &root, &journal).unwrap();
    alua.load(
        r#"
        assert(workspace.Part:GetAttribute("Coins") == 9)
        assert(workspace.Part:FindFirstChild("$AttributeCoins") == nil)
    "#,
    )
    .exec()
    .unwrap();
}

// A service an Actor's script makes first carries the engine's own Name
// ("Instance" on PathfindingService, "Script Context") and Archivable (false on
// SpawnerService), and its create record merges into the root world as is.
#[test]
fn actor_made_service_with_an_engine_name_merges_into_the_root() {
    let (lua, root, worker, actor) = setup_worlds();
    lua.load("assert(game:FindService('PathfindingService') == nil)").exec().unwrap();
    worker.load("assert(game:GetService('PathfindingService').Name == 'Instance')").exec().unwrap();
    let report = merge_actor_journal(&lua, &root, &actor, "worker", &actor_journal(&actor)).unwrap();
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    lua.load("assert(game:FindService('PathfindingService').Name == 'Instance')").exec().unwrap();
}
