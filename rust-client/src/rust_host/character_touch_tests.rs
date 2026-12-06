use super::*;
use crate::rust_host::{frame_phases, scheduler};
use serde_json::{json, Value as Json};
use std::cell::RefCell;
use std::time::{Duration, Instant};

fn part(id: &str, name: &str, parent: &str, anchored: bool, size: [f64; 3], pos: [f64; 3]) -> Json {
    json!({
        "id": id, "class_name": "Part", "name": name, "parent": parent,
        "properties": {
            "Anchored": anchored, "CanCollide": !anchored, "CanTouch": true,
            "Size": {"$vector3": size},
            "Position": {"$vector3": pos},
            "CFrame": {"$cframe": {"position": pos, "rotation": [1, 0, 0, 0, 1, 0, 0, 0, 1]}}
        }
    })
}

/// A world whose local character is driven by the live session's simulator (its Humanoid
/// carries the simulator's state feedback), standing still at the origin, and an anchored,
/// non-colliding part far away.
fn setup(live_driven: bool) -> (Lua, world::WorldRef, scheduler::SchedulerRef) {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "local_player": "lp",
        "services": {"Workspace": "ws", "RunService": "run", "Players": "players"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {"Gravity": 196.2}},
            {"id": "run", "class_name": "RunService", "name": "RunService", "parent": "game"},
            {"id": "players", "class_name": "Players", "name": "Players", "parent": "game"},
            {"id": "lp", "class_name": "Player", "name": "Tester", "parent": "players", "properties": {"Character": {"$ref": "char"}}},
            {"id": "char", "class_name": "Model", "name": "Tester", "parent": "ws", "properties": {"PrimaryPart": {"$ref": "hrp"}}},
            {"id": "hum", "class_name": "Humanoid", "name": "Humanoid", "parent": "char", "properties": {"Health": 100.0, "MaxHealth": 100.0, "RootPart": {"$ref": "hrp"}}},
            part("hrp", "HumanoidRootPart", "char", false, [2.0, 2.0, 1.0], [0.0, 3.0, 0.0]),
            part("torso", "Torso", "char", false, [2.0, 2.0, 1.0], [0.0, 3.0, 0.0]),
            part("head", "Head", "char", false, [2.0, 1.0, 1.0], [0.0, 4.5, 0.0]),
            part("sensor", "Sensor", "ws", true, [4.0, 1.0, 2.0], [-84.0, 211.0, -544.0]),
            {"id": "store", "class_name": "Folder", "name": "Store", "parent": "game"},
            part("stored", "Stored", "store", true, [4.0, 4.0, 4.0], [0.0, 3.0, 0.0])
        ]
    });
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&lua, &sched).unwrap();
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    crate::rust_host::install_bindings(&lua, &ctx).unwrap();
    frame_phases::install_world(&ctx);
    if live_driven {
        world::set_engine_property(&ctx, "hum", "__HumanoidStateFeedback", json!(8), None).unwrap();
    }
    (lua, ctx, sched)
}

fn pump(lua: &Lua, ctx: &world::WorldRef, sched: &scheduler::SchedulerRef, frames: usize) {
    let started = Instant::now();
    for _ in 0..frames {
        let report =
            frame_phases::step(lua, ctx, sched, started, 1.0 / 60.0, Duration::from_millis(20)).unwrap();
        assert!(report.errors.is_empty(), "frame errors: {:?}", report.errors);
    }
}

fn eval<T: mlua::FromLuaMulti>(lua: &Lua, code: &str) -> T {
    lua.load(code).eval().unwrap()
}

#[test]
fn an_anchored_part_moved_onto_the_standing_live_character_fires_touched_once_then_touch_ended() {
    let (lua, ctx, sched) = setup(true);
    lua.load(
        r#"
        touched, ended = {}, {}
        local sensor = workspace.Sensor
        sensor.Touched:Connect(function(other) table.insert(touched, other.Name) end)
        sensor.TouchEnded:Connect(function(other) table.insert(ended, other.Name) end)
        workspace.Tester.Head.Touched:Connect(function(other) table.insert(touched, "head:" .. other.Name) end)
    "#,
    )
    .exec()
    .unwrap();
    pump(&lua, &ctx, &sched, 3);
    assert_eq!(eval::<usize>(&lua, "return #touched"), 0, "nothing touches the far part");

    // sUNC's getconnections test: the part is put on the character, 2 studs above the root.
    lua.load("workspace.Sensor.CFrame = workspace.Tester.HumanoidRootPart.CFrame * CFrame.new(0, 2, 0.5)")
        .exec()
        .unwrap();
    pump(&lua, &ctx, &sched, 1);
    let names: String = eval(&lua, "table.sort(touched) return table.concat(touched, ',')");
    // The 4x1x2 part spans y 4.5..5.5: it meets the head (4..5), not the root or torso (2..4).
    assert_eq!(names, "Head,head:Sensor");
    pump(&lua, &ctx, &sched, 5);
    assert_eq!(eval::<usize>(&lua, "return #touched"), 2, "a lasting contact fires once");
    assert_eq!(eval::<usize>(&lua, "return #ended"), 0);

    lua.load("workspace.Sensor.CFrame = CFrame.new(-84, 211, -544)").exec().unwrap();
    pump(&lua, &ctx, &sched, 1);
    let ended: String = eval(&lua, "table.sort(ended) return table.concat(ended, ',')");
    assert_eq!(ended, "Head");
}

#[test]
fn a_disabled_connection_is_skipped_and_runs_again_once_enabled() {
    let (lua, ctx, sched) = setup(true);
    lua.load(
        r#"
        game_hits, own_hits = 0, 0
        local sensor = workspace.Sensor
        sensor.Touched:Connect(function() game_hits += 1 end)
        local conn = getconnections(sensor.Touched)[1]
        conn:Disable()
        own = sensor.Touched:Connect(function() own_hits += 1 end)
        sensor.CFrame = workspace.Tester.HumanoidRootPart.CFrame
    "#,
    )
    .exec()
    .unwrap();
    pump(&lua, &ctx, &sched, 2);
    // At the root's frame the part meets the root and the torso, not the head above them.
    assert_eq!(eval::<(i64, i64)>(&lua, "return game_hits, own_hits"), (0, 2));
    lua.load(
        r#"
        local sensor = workspace.Sensor
        for _, c in getconnections(sensor.Touched) do c:Enable() end
        own:Disconnect()
        sensor.CFrame = CFrame.new(-84, 211, -544)
    "#,
    )
    .exec()
    .unwrap();
    pump(&lua, &ctx, &sched, 1);
    lua.load("workspace.Sensor.CFrame = workspace.Tester.HumanoidRootPart.CFrame").exec().unwrap();
    pump(&lua, &ctx, &sched, 2);
    assert_eq!(eval::<(i64, i64)>(&lua, "return game_hits, own_hits"), (2, 2));
}

#[test]
fn parts_outside_workspace_and_no_touch_parts_never_touch() {
    let (lua, ctx, sched) = setup(true);
    lua.load(
        r#"
        hits = 0
        game.Store.Stored.Touched:Connect(function() hits += 1 end)
        local sensor = workspace.Sensor
        sensor.CanTouch = false
        sensor.Touched:Connect(function() hits += 1 end)
        sensor.CFrame = workspace.Tester.HumanoidRootPart.CFrame
    "#,
    )
    .exec()
    .unwrap();
    pump(&lua, &ctx, &sched, 2);
    assert_eq!(eval::<i64>(&lua, "return hits"), 0);
}

#[test]
fn a_character_local_physics_steps_is_left_to_local_physics() {
    // Without the live simulator's feedback the character belongs to local physics,
    // which tests its touches itself; this pass must not report them a second time.
    let (lua, ctx, sched) = setup(false);
    assert!(local_physics::live_driven_character(&lua, &ctx).is_none());
    lua.load(
        r#"
        hits = 0
        workspace.Sensor.Touched:Connect(function() hits += 1 end)
        workspace.Sensor.CFrame = workspace.Tester.HumanoidRootPart.CFrame
    "#,
    )
    .exec()
    .unwrap();
    pump(&lua, &ctx, &sched, 2);
    assert_eq!(eval::<i64>(&lua, "return hits"), 0);
}

#[test]
fn oriented_boxes_separate_on_a_diagonal_gap_their_bounds_miss() {
    let rotated = |angle: f64, center: [f64; 3]| {
        let (s, c) = angle.sin_cos();
        let r = [c, 0.0, s, 0.0, 1.0, 0.0, -s, 0.0, c];
        let half = [2.0, 0.5, 0.5];
        Box3 {
            center,
            axes: [[r[0], r[3], r[6]], [r[1], r[4], r[7]], [r[2], r[5], r[8]]],
            half,
            extents: [
                r[0].abs() * half[0] + r[1].abs() * half[1] + r[2].abs() * half[2],
                r[3].abs() * half[0] + r[4].abs() * half[1] + r[5].abs() * half[2],
                r[6].abs() * half[0] + r[7].abs() * half[1] + r[8].abs() * half[2],
            ],
        }
    };
    let quarter = std::f64::consts::FRAC_PI_4;
    let a = rotated(quarter, [0.0, 0.0, 0.0]);
    // Parallel bars 1.6 studs apart across their 1-stud thickness (along local Z,
    // world (sin, 0, cos)): their bounds overlap, the boxes don't.
    let b = rotated(quarter, [1.6 * quarter.sin(), 0.0, 1.6 * quarter.cos()]);
    assert!(a.bounds_overlap(
        std::array::from_fn(|i| b.center[i] - b.extents[i]),
        std::array::from_fn(|i| b.center[i] + b.extents[i]),
    ));
    assert!(!a.overlaps(&b));
    let c = rotated(quarter, [0.9 * quarter.sin(), 0.0, 0.9 * quarter.cos()]);
    assert!(a.overlaps(&c));
}

#[test]
fn a_union_touches_the_character_with_its_replicated_hulls() {
    // weird strict dad's house hitbox: standing in the garage (inside the
    // union's box, outside its hulls) is no touch; inside the house is.
    let (lua, ctx, sched) = setup(true);
    lua.load(
        r#"
        touched = {}
        local u = Instance.new("UnionOperation")
        u.Name = "HouseHitbox"
        u.Anchored = true
        u.CanCollide = false
        u.Size = Vector3.new(69.13855743408203, 25.416210174560547, 58.92287063598633)
        -- The character's root (0, 3, 0) sits at (30.9, -9.7, 15.5) in the union: the garage.
        u.CFrame = CFrame.new(-30.9, 12.7, -15.5)
        u.Parent = workspace
        u.Touched:Connect(function(other) table.insert(touched, other.Name) end)
    "#,
    )
    .exec()
    .unwrap();
    let union = world::children(&ctx, "ws")
        .into_iter()
        .find(|id| ctx.borrow().nodes.get(id).is_some_and(|n| n.name == "HouseHitbox"))
        .unwrap();
    world::set_engine_property(
        &ctx,
        &union,
        "PhysicalConfigData",
        json!({"$bytes_hex": crate::physical_config::tests::HOUSE_HITBOX}),
        None,
    )
    .unwrap();
    pump(&lua, &ctx, &sched, 2);
    assert_eq!(eval::<usize>(&lua, "return #touched"), 0, "the garage is outside the hulls");
    // Into the house: the root at (25, -9, 4) in the union.
    lua.load("workspace.HouseHitbox.CFrame = CFrame.new(-25, 12, -4)").exec().unwrap();
    pump(&lua, &ctx, &sched, 1);
    assert!(eval::<usize>(&lua, "return #touched") > 0, "inside a hull");
}
