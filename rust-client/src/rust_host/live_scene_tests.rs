//! The scene stream against fixture worlds: snapshots in parts, deltas from
//! the logs, culling, budgets, characters, meshes and the exactly-once
//! acknowledgements (rust_host::live_scene).
use super::live_scene::{asset_id, Focus, Include, Settings, Tracker, View};
use super::world::{World, WorldRef};
use crate::scene_format::{self as format, part_flags, MeshKind, Record, Scene, Shape};
use mlua::Lua;
use serde_json::json;
use std::{cell::RefCell, rc::Rc, time::Duration};

fn setup_with(extra: Vec<serde_json::Value>) -> (Lua, WorldRef) {
    let lua = Lua::new();
    let mut nodes = vec![
        json!({"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{}}),
        json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}}),
        json!({"id":"ps","class_name":"Players","name":"Players","parent":"game","properties":{}}),
        json!({"id":"player","class_name":"Player","name":"tester","parent":"ps","properties":{"DisplayName":"Tester"}}),
        json!({"id":"light","class_name":"Lighting","name":"Lighting","parent":"game","properties":{"ClockTime":14,"Brightness":3}}),
        json!({"id":"rs","class_name":"ReplicatedStorage","name":"ReplicatedStorage","parent":"game","properties":{}}),
    ];
    nodes.extend(extra);
    let world = Rc::new(RefCell::new(
        World::from_snapshot(
            &json!({
                "version":1,"sequence":1,
                "services":{"Workspace":"ws","Players":"ps","Lighting":"light","ReplicatedStorage":"rs"},
                "local_player":"player",
                "nodes": nodes,
            }),
            None,
        )
        .unwrap(),
    ));
    super::install_bindings(&lua, &world).unwrap();
    (lua, world)
}

fn setup() -> (Lua, WorldRef) {
    setup_with(Vec::new())
}

fn run(lua: &Lua, source: &str) {
    lua.load(source).exec().unwrap();
}

fn settings(focus: Focus, radius: f32) -> Settings {
    Settings { radius, max_parts: 6000, focus, include: Include::default() }
}

/// A viewer: pulls, applies each frame to a `Scene` and acknowledges it.
struct Viewer {
    tracker: Tracker,
    view: View,
    scene: Scene,
    ack: u64,
    generation: u32,
}

impl Viewer {
    fn new(settings: Settings) -> Self {
        Viewer { tracker: Tracker::new(), view: View::new(settings), scene: Scene::new(), ack: 0, generation: 1 }
    }

    /// One pull with `max_bytes`; the frame is applied and acknowledged.
    fn pull_with(&mut self, world: &WorldRef, max_bytes: usize) -> (format::Frame, super::live_scene::Built) {
        self.tracker.refresh(world, Duration::from_secs(5));
        let built = self.view.pull(&mut self.tracker, world, self.ack, max_bytes, self.generation, Duration::from_secs(5));
        let frame = format::decode(&built.bytes).unwrap();
        self.scene.apply(&frame);
        self.ack = built.cursor;
        (frame, built)
    }

    fn pull(&mut self, world: &WorldRef) -> format::Frame {
        self.pull_with(world, 1 << 20).0
    }

    /// Pulls until the worker has nothing more for now.
    fn settle(&mut self, world: &WorldRef) -> usize {
        for n in 1..=200 {
            let (frame, _) = self.pull_with(world, 1 << 20);
            if !frame.more() {
                return n;
            }
        }
        panic!("the stream never settled");
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.scene.parts.values().map(|p| p.name.clone()).collect();
        names.sort_by_key(|n| (n.len(), n.clone()));
        names
    }

    fn part(&self, name: &str) -> &format::ScenePart {
        self.scene.parts.values().find(|p| p.name == name).unwrap_or_else(|| panic!("{name} is not in view"))
    }
}

fn part_records(frame: &format::Frame) -> Vec<&Record> {
    frame
        .records
        .iter()
        .filter(|r| matches!(r, Record::PartNew { .. } | Record::PartPose { .. } | Record::PartLook { .. } | Record::PartMesh { .. } | Record::PartDel { .. }))
        .collect()
}

const ROW: &str = r#"
    for i = 1, 50 do
        local p = Instance.new("Part")
        p.Name = "P" .. i
        p.Anchored = true
        p.Position = Vector3.new(i * 10, 0, 0)
        p.Parent = workspace
    end
"#;

#[test]
fn the_first_frame_holds_the_parts_within_the_radius_and_the_lighting() {
    let (lua, world) = setup();
    run(&lua, ROW);
    let mut viewer = Viewer::new(settings(Focus::Point([0.0; 3]), 100.0));
    let frame = viewer.pull(&world);
    assert!(frame.reset(), "a new view starts with RESET");
    viewer.settle(&world);
    // Default parts are 4x1.2x2 (bounding radius 2.32): P10 at 100 studs is in, P11 at 110 is not.
    assert_eq!(viewer.names(), (1..=10).map(|i| format!("P{i}")).collect::<Vec<_>>());
    let p3 = viewer.part("P3");
    assert_eq!(p3.pose.position, [30.0, 0.0, 0.0]);
    assert_eq!(p3.look.shape, Shape::Block);
    assert_eq!(p3.look.size, [4.0, 1.2, 2.0]);
    assert_ne!(p3.look.flags & part_flags::ANCHORED, 0);
    assert_eq!(viewer.scene.lighting.clock_time, 14.0);
    assert_eq!(viewer.scene.lighting.brightness, 3.0);
    assert_eq!(viewer.scene.focus, Some(([0.0; 3], 100.0)));
    // Its instance is the world's id (the explorer's).
    assert!(world.borrow().nodes.is_live(&p3.instance));
}

#[test]
fn moves_recolours_and_removals_send_only_what_changed() {
    let (lua, world) = setup();
    run(&lua, ROW);
    let mut viewer = Viewer::new(settings(Focus::Point([0.0; 3]), 100.0));
    viewer.settle(&world);
    let quiet = viewer.pull(&world);
    assert!(part_records(&quiet).is_empty(), "nothing changed: {:?}", quiet.records);

    run(&lua, "workspace.P1.Position = Vector3.new(10, 5, 0)");
    let moved = viewer.pull(&world);
    let records = part_records(&moved);
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(matches!(records[0], Record::PartPose { .. }));
    assert_eq!(viewer.part("P1").pose.position, [10.0, 5.0, 0.0]);

    run(&lua, "workspace.P2.Color = Color3.new(1, 0, 0)");
    let recoloured = viewer.pull(&world);
    let records = part_records(&recoloured);
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(matches!(records[0], Record::PartLook { .. }));
    assert_eq!(viewer.part("P2").look.color, [255, 0, 0]);

    run(&lua, "workspace.P3:Destroy()");
    let removed = viewer.pull(&world);
    let records = part_records(&removed);
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(matches!(records[0], Record::PartDel { .. }));
    assert!(!viewer.names().contains(&"P3".to_owned()));

    run(&lua, "workspace.P4.Name = 'Renamed'");
    viewer.pull(&world);
    assert!(viewer.names().contains(&"Renamed".to_owned()), "a rename sends the part anew");

    run(&lua, "local p = Instance.new('Part'); p.Name = 'New'; p.Position = Vector3.new(0, 3, 0); p.Parent = workspace");
    viewer.settle(&world);
    assert_eq!(viewer.part("New").pose.position, [0.0, 3.0, 0.0]);
}

#[test]
fn a_lost_reply_is_sent_again_and_a_wrong_ack_starts_over() {
    let (lua, world) = setup();
    run(&lua, ROW);
    let mut viewer = Viewer::new(settings(Focus::Point([0.0; 3]), 100.0));
    viewer.settle(&world);
    run(&lua, "workspace.P1.Position = Vector3.new(10, 7, 0)");
    // A pull whose reply never arrives: the viewer applies nothing.
    viewer.tracker.refresh(&world, Duration::from_secs(5));
    let lost = viewer.view.pull(&mut viewer.tracker, &world, viewer.ack, 1 << 20, 1, Duration::from_secs(5));
    assert!(part_records(&format::decode(&lost.bytes).unwrap()).len() == 1);
    // It pulls again with the same ack: the same change comes again.
    let again = viewer.pull(&world);
    assert_eq!(part_records(&again).len(), 1, "{:?}", again.records);
    assert!(!again.reset());
    assert_eq!(viewer.part("P1").pose.position, [10.0, 7.0, 0.0]);
    // Then nothing is repeated.
    assert!(part_records(&viewer.pull(&world)).is_empty());

    // An ack the worker never sent: everything again, from RESET.
    viewer.ack = 9999;
    viewer.scene = Scene::new();
    let restarted = viewer.pull(&world);
    assert!(restarted.reset());
    viewer.settle(&world);
    assert_eq!(viewer.names().len(), 10);
}

#[test]
fn parts_leave_beyond_a_tenth_past_the_radius() {
    let (lua, world) = setup();
    run(&lua, "local p = Instance.new('Part'); p.Name = 'Edge'; p.Position = Vector3.new(95, 0, 0); p.Parent = workspace");
    let mut viewer = Viewer::new(settings(Focus::Point([0.0; 3]), 100.0));
    viewer.settle(&world);
    assert_eq!(viewer.names(), vec!["Edge"]);
    // 107 - 2.32 = 104.7: outside the radius, inside 110, so it stays.
    run(&lua, "workspace.Edge.Position = Vector3.new(107, 0, 0)");
    viewer.pull(&world);
    assert_eq!(viewer.names(), vec!["Edge"]);
    run(&lua, "workspace.Edge.Position = Vector3.new(115, 0, 0)");
    viewer.pull(&world);
    assert!(viewer.names().is_empty());
    // Coming back, it enters only within the radius.
    run(&lua, "workspace.Edge.Position = Vector3.new(105, 0, 0)");
    viewer.pull(&world);
    assert!(viewer.names().is_empty());
    run(&lua, "workspace.Edge.Position = Vector3.new(90, 0, 0)");
    viewer.pull(&world);
    assert_eq!(viewer.names(), vec!["Edge"]);
}

#[test]
fn a_big_snapshot_comes_in_parts_within_the_byte_budget() {
    let (lua, world) = setup();
    run(&lua, "for i = 1, 400 do local p = Instance.new('Part'); p.Name = 'Q' .. i; p.Position = Vector3.new(i % 20, math.floor(i / 20), 0); p.Parent = workspace end");
    let mut viewer = Viewer::new(settings(Focus::Point([0.0; 3]), 200.0));
    let mut pulls = 0;
    loop {
        pulls += 1;
        let (frame, built) = viewer.pull_with(&world, 16 * 1024);
        assert!(built.bytes.len() <= 16 * 1024);
        if !frame.more() {
            break;
        }
        assert!(pulls < 50);
    }
    assert!(pulls >= 2, "400 parts don't fit 16 KiB");
    assert_eq!(viewer.scene.parts.len(), 400);
}

#[test]
fn big_parts_are_culled_by_their_box_not_their_sphere() {
    let (lua, world) = setup();
    run(&lua, "local p = Instance.new('Part'); p.Name = 'Baseplate'; p.Size = Vector3.new(2048, 20, 2048); p.Position = Vector3.new(0, -10, 0); p.Parent = workspace");
    let mut near = Viewer::new(settings(Focus::Point([1100.0, 0.0, 0.0]), 100.0));
    near.settle(&world);
    assert_eq!(near.names(), vec!["Baseplate"], "76 studs from its edge");
    let mut far = Viewer::new(settings(Focus::Point([1200.0, 0.0, 0.0]), 100.0));
    far.settle(&world);
    assert!(far.names().is_empty(), "176 studs from its edge, though inside its bounding sphere");
}

#[test]
fn only_the_nearest_max_parts_are_sent() {
    let (lua, world) = setup();
    run(&lua, "for i = 1, 600 do local p = Instance.new('Part'); p.Name = 'R' .. i; p.Size = Vector3.new(1,1,1); p.Position = Vector3.new(i * 0.25, 0, 0); p.Parent = workspace end");
    let mut viewer = Viewer::new(Settings { radius: 400.0, max_parts: 500, focus: Focus::Point([0.0; 3]), include: Include::default() });
    viewer.settle(&world);
    let (_, built) = viewer.pull_with(&world, 1 << 20);
    assert_eq!(viewer.scene.parts.len(), 500);
    assert_eq!(built.stats.over_budget, 100);
    assert_eq!(built.stats.in_view, 500);
    assert!(viewer.names().contains(&"R1".to_owned()) && !viewer.names().contains(&"R600".to_owned()));
}

#[test]
fn hidden_parts_are_left_out_unless_they_belong_to_a_character() {
    let (lua, world) = setup();
    run(&lua, r#"
        local zone = Instance.new("Part"); zone.Name = "Zone"; zone.Transparency = 1; zone.Parent = workspace
        local m = Instance.new("Model"); m.Name = "Npc"
        local h = Instance.new("Humanoid"); h.Parent = m
        local root = Instance.new("Part"); root.Name = "HumanoidRootPart"; root.Transparency = 1; root.Position = Vector3.new(5, 3, 0); root.Parent = m
        m.Parent = workspace
    "#);
    let mut viewer = Viewer::new(settings(Focus::Point([0.0; 3]), 100.0));
    viewer.settle(&world);
    assert_eq!(viewer.names(), vec!["HumanoidRootPart"]);
    run(&lua, "workspace.Zone.Transparency = 0.5");
    viewer.settle(&world);
    assert!(viewer.names().contains(&"Zone".to_owned()));
}

#[test]
fn characters_come_whole_with_their_records_out_to_four_times_the_radius() {
    let (lua, world) = setup();
    run(&lua, r#"
        local function character(name, x)
            local m = Instance.new("Model"); m.Name = name
            local h = Instance.new("Humanoid"); h.Parent = m
            for _, part in ipairs({"HumanoidRootPart", "Head", "Torso"}) do
                local p = Instance.new("Part"); p.Name = part; p.Position = Vector3.new(x, 3, 0); p.Parent = m
            end
            m.Parent = workspace
            return m, h
        end
        local me = character("tester", 0)
        game.Players.LocalPlayer.Character = me
        local bob, bobHumanoid = character("Bob", 300)
        bobHumanoid.Health = 40
        character("FarAway", 900)
    "#);
    let mut viewer = Viewer::new(settings(Focus::Character, 100.0));
    viewer.settle(&world);
    let chars: Vec<_> = viewer.scene.characters.values().collect();
    assert_eq!(chars.len(), 2, "{chars:?}");
    let me = viewer.scene.local_character().expect("the local character");
    assert_eq!(me.name, "tester");
    assert_eq!(me.display_name, "Tester");
    let bob = chars.iter().find(|c| c.name == "Bob").unwrap();
    assert!(!bob.local);
    assert_eq!(bob.health, 40.0);
    // Root and head are the parts' stream ids; every part names its character.
    let root = &viewer.scene.parts[&bob.root];
    assert_eq!((root.name.as_str(), root.group), ("HumanoidRootPart", bob.id));
    assert_eq!(viewer.scene.parts[&bob.head].name, "Head");
    assert_eq!(viewer.scene.parts.values().filter(|p| p.group == bob.id).count(), 3);
    assert!(viewer.scene.parts.values().filter(|p| p.group == bob.id).all(|p| p.look.flags & part_flags::CHARACTER != 0));
    assert!(viewer.scene.parts.values().filter(|p| p.group == me.id).all(|p| p.look.flags & part_flags::LOCAL_CHARACTER != 0));
    // The focus followed the local character's root.
    assert_eq!(viewer.scene.focus.unwrap().0, [0.0, 3.0, 0.0]);

    // Health changes are sent; a character that leaves goes with its parts.
    run(&lua, "workspace.Bob.Humanoid.Health = 10");
    viewer.pull(&world);
    let bob = viewer.scene.characters.values().find(|c| c.name == "Bob").unwrap();
    assert_eq!(bob.health, 10.0);
    run(&lua, "workspace.Bob:Destroy()");
    viewer.settle(&world);
    assert_eq!(viewer.scene.characters.len(), 1);
    assert_eq!(viewer.scene.parts.len(), 3);
}

#[test]
fn containers_moving_in_and_out_of_workspace_take_their_parts() {
    let (lua, world) = setup();
    run(&lua, r#"
        local folder = Instance.new("Folder"); folder.Name = "Map"
        for i = 1, 5 do local p = Instance.new("Part"); p.Name = "M" .. i; p.Position = Vector3.new(i, 0, 0); p.Parent = folder end
        folder.Parent = game.ReplicatedStorage
        _G.map = folder
    "#);
    let mut viewer = Viewer::new(settings(Focus::Point([0.0; 3]), 100.0));
    viewer.settle(&world);
    assert!(viewer.names().is_empty());
    run(&lua, "_G.map.Parent = workspace");
    viewer.settle(&world);
    assert_eq!(viewer.names().len(), 5);
    run(&lua, "_G.map.Parent = game.ReplicatedStorage");
    viewer.settle(&world);
    assert!(viewer.names().is_empty());
}

#[test]
fn meshes_name_their_asset_and_kind() {
    let (lua, world) = setup_with(vec![
        json!({"id":"mp","class_name":"MeshPart","name":"Statue","parent":"ws","properties":{
            "MeshId":"rbxassetid://12345","TextureID":"http://www.roblox.com/asset/?id=678",
            "Size":{"$vector3":[4,8,2]},"MeshSize":{"$vector3":[2,4,1]},
            "CFrame":{"$cframe":{"position":[0,4,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}}),
    ]);
    run(&lua, r#"
        local p = Instance.new("Part"); p.Name = "Hat"; p.Position = Vector3.new(0, 1, 0)
        local m = Instance.new("SpecialMesh"); m.MeshType = Enum.MeshType.FileMesh; m.Scale = Vector3.new(2, 2, 2); m.Parent = p
        p.Parent = workspace
        local b = Instance.new("Part"); b.Name = "Boxed"; b.Position = Vector3.new(0, 2, 0)
        Instance.new("BlockMesh", b).Scale = Vector3.new(1, 0.5, 1)
        b.Parent = workspace
    "#);
    let mut viewer = Viewer::new(settings(Focus::Point([0.0; 3]), 100.0));
    viewer.settle(&world);
    let statue = viewer.part("Statue");
    assert_eq!(statue.look.shape, Shape::Mesh);
    let mesh = statue.mesh.expect("a MeshPart's mesh");
    assert_eq!((mesh.kind, mesh.mesh, mesh.texture, mesh.scale), (MeshKind::MeshPart, 12345, 678, [2.0, 2.0, 2.0]));
    let hat = viewer.part("Hat").mesh.expect("a SpecialMesh");
    assert_eq!((hat.kind, hat.mesh_type, hat.scale), (MeshKind::SpecialMesh, 5, [2.0, 2.0, 2.0]));
    let boxed = viewer.part("Boxed").mesh.expect("a BlockMesh");
    assert_eq!((boxed.kind, boxed.scale), (MeshKind::BlockMesh, [1.0, 0.5, 1.0]));
    assert!(viewer.view.meshes.contains(&12345), "the view remembers the meshes it sent");
    // A scale change is a new PartMesh; removing the mesh sends the part anew.
    run(&lua, "workspace.Hat.Mesh.Scale = Vector3.new(3, 3, 3)");
    viewer.pull(&world);
    assert_eq!(viewer.part("Hat").mesh.unwrap().scale, [3.0, 3.0, 3.0]);
    run(&lua, "workspace.Boxed.Mesh:Destroy()");
    viewer.settle(&world);
    assert!(viewer.part("Boxed").mesh.is_none());
}

#[test]
fn include_leaves_groups_out() {
    let (lua, world) = setup();
    run(&lua, ROW);
    let mut viewer = Viewer::new(Settings {
        radius: 100.0,
        max_parts: 6000,
        focus: Focus::Point([0.0; 3]),
        include: Include { parts: false, characters: true, lighting: false, camera: false },
    });
    let frame = viewer.pull(&world);
    assert!(part_records(&frame).is_empty());
    assert!(!frame.records.iter().any(|r| matches!(r, Record::Lighting(_) | Record::Sky(_) | Record::Atmosphere(_))));
}

#[test]
fn a_restart_starts_the_viewer_over() {
    let (lua, world) = setup();
    run(&lua, ROW);
    let mut viewer = Viewer::new(settings(Focus::Point([0.0; 3]), 100.0));
    viewer.settle(&world);
    viewer.view.restart();
    viewer.generation = 2;
    let frame = viewer.pull(&world);
    assert!(frame.reset() && frame.generation == 2);
    viewer.settle(&world);
    assert_eq!(viewer.names().len(), 10);
}

#[test]
fn asset_ids_come_from_every_address_form() {
    assert_eq!(asset_id("rbxassetid://123"), 123);
    assert_eq!(asset_id(" rbxassetid://4567?x=1"), 4567);
    assert_eq!(asset_id("http://www.roblox.com/asset/?id=89"), 89);
    assert_eq!(asset_id("https://assetdelivery.roblox.com/v1/asset?id=77&version=2"), 77);
    assert_eq!(asset_id("990"), 990);
    assert_eq!(asset_id("rbxasset://fonts/torso.mesh"), 0);
    assert_eq!(asset_id(""), 0);
    assert_eq!(asset_id("12a"), 0);
    assert_eq!(asset_id("rbxassetid://99999999999999999999999"), 0);
}

/// 6000 parts in view and 40 characters walking: how long a pull of the
/// deltas takes on the owner thread (debug builds are several times slower
/// than the worker's release build; the live test measures that).
#[test]
fn deltas_of_a_busy_scene_stay_cheap() {
    let (lua, world) = setup();
    run(&lua, r#"
        for i = 1, 6000 do
            local p = Instance.new("Part"); p.Anchored = true
            p.Position = Vector3.new((i % 80) * 3, 0, math.floor(i / 80) * 3)
            p.Parent = workspace
        end
        _G.walkers = {}
        for c = 1, 40 do
            local m = Instance.new("Model"); m.Name = "W" .. c
            Instance.new("Humanoid", m)
            for _, name in ipairs({"HumanoidRootPart", "Head", "UpperTorso", "LowerTorso", "LeftFoot", "RightFoot"}) do
                local p = Instance.new("Part"); p.Name = name; p.Position = Vector3.new(c * 4, 3, 10); p.Parent = m
            end
            m.Parent = workspace
            table.insert(_G.walkers, m)
        end
    "#);
    let mut viewer = Viewer::new(settings(Focus::Point([120.0, 0.0, 110.0]), 400.0));
    let first = std::time::Instant::now();
    viewer.settle(&world);
    let snapshot_ms = first.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(viewer.scene.parts.len(), 6000 + 240);
    assert_eq!(viewer.scene.characters.len(), 40);
    let mut worst = 0.0f64;
    let mut total = 0.0f64;
    for step in 1..=10 {
        run(&lua, &format!("for _, m in ipairs(_G.walkers) do for _, p in ipairs(m:GetChildren()) do if p:IsA('BasePart') then p.Position = p.Position + Vector3.new(0.5, 0, {step} * 0.1) end end end"));
        let start = std::time::Instant::now();
        let (frame, _) = viewer.pull_with(&world, 1 << 20);
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        worst = worst.max(ms);
        total += ms;
        let poses = frame.records.iter().filter(|r| matches!(r, Record::PartPose { .. })).count();
        assert_eq!(poses, 240, "only the walkers moved");
    }
    eprintln!("scene stream: snapshot of 6240 parts {snapshot_ms:.1} ms; deltas of 240 moving parts avg {:.2} ms, worst {worst:.2} ms (debug build)", total / 10.0);
    assert!(worst < 250.0, "a delta pull took {worst} ms");
}

/// On a loaded machine a pull's time budget can be gone before it sends
/// anything (the refresh and the culling took it). Every pull still sends
/// some new parts and handles some changes, so the view fills in, and
/// changes left for later don't ask for a pull at once (a busy scene would
/// otherwise ask on every pull, each costing the game its budget again).
#[test]
fn a_view_fills_in_and_keeps_up_when_the_time_budget_is_gone() {
    let (lua, world) = setup();
    run(&lua, r#"
        _G.movers = {}
        for i = 1, 3000 do
            local p = Instance.new("Part"); p.Name = "S" .. i; p.Anchored = true
            p.Position = Vector3.new((i % 60) * 4, 0, math.floor(i / 60) * 4)
            p.Parent = workspace
            if i <= 1500 then table.insert(_G.movers, p) end
        end
    "#);
    let mut viewer = Viewer::new(settings(Focus::Point([120.0, 0.0, 100.0]), 2048.0));
    let none = Duration::ZERO;
    let mut pulls = 0;
    loop {
        viewer.tracker.refresh(&world, Duration::from_secs(5));
        let built = viewer.view.pull(&mut viewer.tracker, &world, viewer.ack, 1 << 20, viewer.generation, none);
        let frame = format::decode(&built.bytes).unwrap();
        let before = viewer.scene.parts.len();
        viewer.scene.apply(&frame);
        viewer.ack = built.cursor;
        pulls += 1;
        if !frame.more() {
            break;
        }
        assert!(viewer.scene.parts.len() > before, "pull {pulls} sent no new part with the budget gone");
        assert!(pulls < 40, "the view never filled in");
    }
    assert_eq!(viewer.scene.parts.len(), 3000);
    assert!(pulls >= 3000 / 256, "{pulls} pulls");
    // 1500 parts move between pulls: each pull handles at least 256 of them and
    // doesn't ask for the next pull at once; in a few pulls every pose is current.
    for step in 1..=4 {
        run(&lua, &format!("for _, p in ipairs(_G.movers) do p.Position = p.Position + Vector3.new(0, {step}, 0) end"));
        viewer.tracker.refresh(&world, Duration::from_secs(5));
        let built = viewer.view.pull(&mut viewer.tracker, &world, viewer.ack, 1 << 20, viewer.generation, none);
        let frame = format::decode(&built.bytes).unwrap();
        viewer.scene.apply(&frame);
        viewer.ack = built.cursor;
        let poses = frame.records.iter().filter(|r| matches!(r, Record::PartPose { .. })).count();
        assert!(poses >= 256, "step {step}: {poses} poses");
        assert!(!frame.more(), "step {step}: left-over changes asked for a pull at once");
    }
    for _ in 0..8 {
        viewer.tracker.refresh(&world, Duration::from_secs(5));
        let built = viewer.view.pull(&mut viewer.tracker, &world, viewer.ack, 1 << 20, viewer.generation, none);
        viewer.scene.apply(&format::decode(&built.bytes).unwrap());
        viewer.ack = built.cursor;
    }
    let lifted = viewer.scene.parts.values().filter(|p| (p.pose.position[1] - 10.0).abs() < 0.01).count();
    assert_eq!(lifted, 1500, "every mover shows its last position");
}
