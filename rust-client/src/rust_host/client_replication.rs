//! The local character Humanoid's client-replicated properties.
//!
//! A Roblox client sends the server its own Humanoid's move direction
//! (`MoveDirectionInternal`, server-side `Humanoid.MoveDirection`), state
//! (`NetworkHumanoidState`), Jump (`JumpReplicate`) and Sit as property
//! changes; the server relays them to the other clients. Real players'
//! Humanoids showed all of them in NDS (2 Dec 2026): a unit (or zero)
//! horizontal move direction each time it changes, every state transition
//! (Running 8, Freefall 5, Jumping 3, Landed 7, Climbing 12, Dead 15) and Jump
//! true/false. Rove queues the same values here, at most one pending row per
//! property (a frame's changes collapse to the newest value, as the client's
//! replicator sends the current value of a dirty property); the live session
//! encodes them (`client_properties`).

use super::world::{self, WorldRef};
use serde_json::{json, Value as Json};

const QUEUE: &str = "remote_server_events";
/// Shared with the other client-to-server rows of one tick.
const QUEUE_ROWS: usize = 64;

fn local_humanoid(ctx: &WorldRef, id: &str) -> bool {
    if !world::is_a(ctx, id, "Humanoid") {
        return false;
    }
    let player = ctx.borrow().snapshot.get("local_player").and_then(Json::as_str).map(str::to_owned);
    let Some(player) = player else { return false };
    let character = world::get_property(ctx, &player, "Character")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
    let Some(character) = character else { return false };
    let world = ctx.borrow();
    let mut current = world.nodes.live_parent(id);
    let mut hops = 0;
    while let Some(parent) = current {
        if parent == character {
            return true;
        }
        hops += 1;
        if hops > 10_000 {
            return false;
        }
        current = world.nodes.live_parent(&parent);
    }
    false
}

/// Server-authoritative games (received Workspace.AuthorityMode Server, e.g.
/// Crossroads) simulate the character on the server from the players'
/// InputActions (input_sender); the server's property filter
/// (`sub_10501F460`) refuses these Humanoid properties (category 2) from
/// clients there, and the Humanoid fields other clients receive as
/// instance-state records are the server's own simulation (live 2 Dec 2026:
/// MoveDirectionInternal (0, 0, -1) relayed for Rove while W was held). So
/// Rove sends none of them.
fn server_authority(ctx: &WorldRef) -> bool {
    let world = ctx.borrow();
    let Some(workspace) = world.nodes.class_ids("Workspace").into_iter().find(|id| world.nodes.is_live(id)) else {
        return false;
    };
    drop(world);
    let Some(mode) = world::stored_property(ctx, &workspace, "AuthorityMode") else { return false };
    let mode = mode.as_i64().or_else(|| mode.get("$enum").and_then(|e| e.get("value")).and_then(Json::as_i64));
    mode == Some(0)
}

fn queue(ctx: &WorldRef, humanoid: &str, property: &str, value: Json) {
    if !local_humanoid(ctx, humanoid) || server_authority(ctx) {
        return;
    }
    let mut world = ctx.borrow_mut();
    let rows = world.effects.entry(QUEUE).or_insert_with(|| Json::Array(vec![]));
    let Json::Array(rows) = rows else { return };
    // Every Humanoid state change is sent, in order (a frame can pass through
    // a short state such as Jumping or Landed); other properties send only
    // their newest value.
    let keep_each = property == "NetworkHumanoidState";
    if let Some(row) = rows
        .iter_mut()
        .rev()
        .find(|row| row["property"] == property && row["node"] == humanoid)
    {
        if !keep_each || row["value"] == value {
            row["value"] = value;
            return;
        }
    }
    if rows.len() >= QUEUE_ROWS {
        return;
    }
    rows.push(json!({"node":humanoid,"property":property,"value":value,"best_effort":true}));
}

/// Humanoid.MoveDirection of the local character changed.
pub(super) fn move_direction(ctx: &WorldRef, humanoid: &str, direction: &Json) {
    queue(ctx, humanoid, "MoveDirectionInternal", direction.clone());
}

/// The local character's Humanoid entered `state` (HumanoidStateType value).
pub(super) fn state(ctx: &WorldRef, humanoid: &str, state: i32) {
    queue(ctx, humanoid, "NetworkHumanoidState", json!(state));
}

/// Humanoid.Jump of the local character changed.
pub(super) fn jump(ctx: &WorldRef, humanoid: &str, jump: bool) {
    queue(ctx, humanoid, "JumpReplicate", json!(jump));
}

/// Humanoid.Sit of the local character changed.
pub(super) fn sit(ctx: &WorldRef, humanoid: &str, sit: bool) {
    queue(ctx, humanoid, "Sit", json!(sit));
}

/// The local player moved its own (received) tool between its Backpack and
/// character; the client replicates the Parent change. RobloxPlayer's
/// Humanoid:EquipTool (`sub_10307F11C`) has no server-authority branch, so this
/// is sent in AuthorityMode Server places too; there the server's parent
/// filter (`sub_10501FB98`) refuses client Parent changes (live Crossroads
/// 2 Dec 2026: not relayed; the same change is relayed in client-authority
/// Sword Fighting Tournament).
pub(super) fn tool_parent(ctx: &WorldRef, tool: &str, parent: &str) {
    if !ctx.borrow().nodes.get(tool).is_some_and(|t| t.server_owned) {
        return;
    }
    let owned = in_local_character(ctx, tool) || {
        let player = ctx.borrow().snapshot.get("local_player").and_then(Json::as_str).map(str::to_owned);
        let world = ctx.borrow();
        let backpack = world.nodes.live_parent(tool);
        backpack.is_some_and(|b| {
            world.nodes.get(&b).is_some_and(|n| n.class_name == "Backpack")
                && world.nodes.live_parent(&b) == player
        })
    };
    if !owned {
        return;
    }
    let mut world = ctx.borrow_mut();
    let rows = world.effects.entry(QUEUE).or_insert_with(|| Json::Array(vec![]));
    let Json::Array(rows) = rows else { return };
    if let Some(row) = rows.iter_mut().find(|row| row["property"] == "Parent" && row["node"] == tool) {
        row["value"] = json!({"$ref":parent});
        return;
    }
    if rows.len() < QUEUE_ROWS {
        rows.push(json!({"node":tool,"property":"Parent","value":{"$ref":parent},"best_effort":true}));
    }
}

/// An instance the local client made that Roblox's client replicates to the
/// server: the RightGrip weld of a tool it equipped (`tool_grip`). Its
/// references must be received instances; the live session gives it a GUID
/// in the client's scope and sends it as a New Instance item.
pub(super) fn new_instance(
    ctx: &WorldRef,
    node: &str,
    class: &str,
    parent: &str,
    properties: Vec<(&str, Json)>,
) {
    let received = |id: &str| ctx.borrow().nodes.get(id).is_some_and(|n| n.server_owned);
    let refs_received = properties.iter().all(|(_, v)| {
        v.get("$ref").and_then(Json::as_str).is_none_or(received)
    });
    if !received(parent) || !refs_received {
        return;
    }
    let mut world = ctx.borrow_mut();
    let rows = world.effects.entry(QUEUE).or_insert_with(|| Json::Array(vec![]));
    let Json::Array(rows) = rows else { return };
    if rows.len() >= QUEUE_ROWS {
        return;
    }
    let properties: Vec<Json> = properties.into_iter().map(|(k, v)| json!([k, v])).collect();
    rows.push(json!({"new_instance":node,"class":class,"parent":{"$ref":parent},
        "properties":properties,"best_effort":true}));
}

/// The local client destroyed an instance it replicated with `new_instance`.
pub(super) fn remove_instance(ctx: &WorldRef, node: &str) {
    let mut world = ctx.borrow_mut();
    let rows = world.effects.entry(QUEUE).or_insert_with(|| Json::Array(vec![]));
    let Json::Array(rows) = rows else { return };
    // Made and destroyed within one frame: neither is sent.
    if let Some(at) = rows.iter().position(|row| row["new_instance"] == node) {
        rows.remove(at);
        return;
    }
    if rows.len() < QUEUE_ROWS {
        rows.push(json!({"remove_instance":node,"best_effort":true}));
    }
}

/// The received schema's argument types of `class.event`, if it has one.
fn signature(ctx: &WorldRef, class: &str, event: &str) -> Option<Vec<Json>> {
    ctx.borrow().snapshot["class_event_signatures"][class][event].as_array().cloned()
}

fn in_local_character(ctx: &WorldRef, id: &str) -> bool {
    let player = ctx.borrow().snapshot.get("local_player").and_then(Json::as_str).map(str::to_owned);
    let Some(player) = player else { return false };
    let Some(character) = world::get_property(ctx, &player, "Character")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
    else {
        return false;
    };
    let world = ctx.borrow();
    let mut current = world.nodes.live_parent(id);
    let mut hops = 0;
    while let Some(parent) = current {
        if parent == character {
            return true;
        }
        hops += 1;
        if hops > 10_000 {
            return false;
        }
        current = world.nodes.live_parent(&parent);
    }
    false
}

fn event(ctx: &WorldRef, node: &str, event: &str, types: Vec<Json>, args: Vec<Json>) -> bool {
    let mut world = ctx.borrow_mut();
    let rows = world.effects.entry(QUEUE).or_insert_with(|| Json::Array(vec![]));
    let Json::Array(rows) = rows else { return false };
    if rows.len() >= QUEUE_ROWS {
        return false;
    }
    rows.push(json!({"node":node,"event":event,"argument_types":types,"arguments":args,"best_effort":true}));
    true
}

/// Tool.Activated / Tool.Deactivated fired on the client: Roblox replicates
/// the event itself to the server (the client's replicable-event table,
/// `sub_105023798`, lists Tool Activated and Deactivated), where server
/// scripts' Tool.Activated handlers run. Only for a tool the local character
/// holds.
pub(super) fn tool_event(ctx: &WorldRef, tool: &str, name: &str) {
    if !in_local_character(ctx, tool) {
        return;
    }
    if signature(ctx, "Tool", name).is_some_and(|types| types.is_empty()) {
        event(ctx, tool, name, vec![], vec![]);
    }
}

/// Humanoid:EquipTool on the client for a tool lying in the Workspace does not
/// move the tool itself: it raises `Humanoid.ServerEquipTool(tool)` and the
/// server picks it up (RobloxPlayer `sub_10307F11C`). Returns whether the
/// request was queued.
pub(super) fn server_equip_tool(ctx: &WorldRef, humanoid: &str, tool: &str) -> bool {
    if !local_humanoid(ctx, humanoid) {
        return false;
    }
    let Some(types) = signature(ctx, "Humanoid", "ServerEquipTool") else { return false };
    if types.len() != 1 || !matches!(types[0].as_u64(), Some(28 | 69)) {
        return false;
    }
    event(ctx, humanoid, "ServerEquipTool", types, vec![json!({"$ref":tool})])
}

#[cfg(test)]
mod tests {
    use super::super::install_bindings;
    use super::*;
    use mlua::Lua;
    use std::{cell::RefCell, rc::Rc};

    fn world() -> (Lua, WorldRef) {
        world_with(Json::Null)
    }

    fn world_with(signatures: Json) -> (Lua, WorldRef) {
        let mut snapshot = json!({
            "version": 1,
            "sequence": 0,
            "local_player": "player",
            "services": {"Workspace": "workspace", "Players": "players"},
            "nodes": [
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"},
                {"id":"players","class_name":"Players","name":"Players","parent":"game"},
                {"id":"player","class_name":"Player","name":"Mover","parent":"players",
                 "properties":{"Character":{"$ref":"char"}}},
                {"id":"char","class_name":"Model","name":"Mover","parent":"workspace"},
                {"id":"hum","class_name":"Humanoid","name":"Humanoid","parent":"char"},
                {"id":"other","class_name":"Model","name":"Other","parent":"workspace"},
                {"id":"other_hum","class_name":"Humanoid","name":"Humanoid","parent":"other"},
                {"id":"backpack","class_name":"Backpack","name":"Backpack","parent":"player"},
                {"id":"sword","class_name":"Tool","name":"Sword","parent":"backpack"},
                {"id":"held","class_name":"Tool","name":"Held","parent":"char"},
                {"id":"dropped","class_name":"Tool","name":"Dropped","parent":"workspace"}
            ]
        });
        if !signatures.is_null() {
            snapshot["class_event_signatures"] = signatures;
        }
        let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        install_bindings(&lua, &ctx).unwrap();
        (lua, ctx)
    }

    fn rows(ctx: &WorldRef) -> Vec<Json> {
        let rows = ctx.borrow().effects.get(QUEUE).and_then(Json::as_array).cloned().unwrap_or_default();
        rows.into_iter().filter(|row| row.get("property").is_some()).collect()
    }

    #[test]
    fn local_humanoid_changes_queue_one_row_per_property_but_every_state() {
        let (_lua, ctx) = world();
        move_direction(&ctx, "hum", &json!({"$vector3":[1.0,0.0,0.0]}));
        state(&ctx, "hum", 3);
        move_direction(&ctx, "hum", &json!({"$vector3":[0.0,0.0,-1.0]}));
        state(&ctx, "hum", 5);
        jump(&ctx, "hum", true);
        sit(&ctx, "hum", true);
        // Another player's Humanoid is never sent.
        state(&ctx, "other_hum", 8);
        state(&ctx, "hum", 5);
        let queued = rows(&ctx);
        assert_eq!(queued.len(), 5);
        assert_eq!(queued[0], json!({"node":"hum","property":"MoveDirectionInternal","value":{"$vector3":[0.0,0.0,-1.0]},"best_effort":true}));
        // Jumping then Freefall within one tick: both reach the server, in order.
        assert_eq!(queued[1]["property"], "NetworkHumanoidState");
        assert_eq!(queued[1]["value"], 3);
        assert_eq!(queued[2]["property"], "NetworkHumanoidState");
        assert_eq!(queued[2]["value"], 5);
        assert_eq!(queued[3]["property"], "JumpReplicate");
        assert_eq!(queued[3]["value"], true);
        assert_eq!(queued[4]["property"], "Sit");
    }

    #[test]
    fn script_writes_and_moves_reach_the_queue() {
        let (lua, ctx) = world();
        lua.load(
            "local h = workspace.Mover.Humanoid
             h:Move(Vector3.new(3, 0, 4))
             h.Sit = true
             workspace.Other.Humanoid.Sit = true",
        )
        .exec()
        .unwrap();
        let queued = rows(&ctx);
        let find = |p: &str| queued.iter().find(|r| r["property"] == p).cloned();
        let direction = find("MoveDirectionInternal").expect("move direction sent");
        let v = direction["value"]["$vector3"].as_array().unwrap();
        assert!((v[0].as_f64().unwrap() - 0.6).abs() < 1e-9 && (v[2].as_f64().unwrap() - 0.8).abs() < 1e-9);
        assert_eq!(find("Sit").unwrap()["value"], true);
        // Sitting is a state change (Seated, 13).
        assert_eq!(find("NetworkHumanoidState").unwrap()["value"], 13);
        assert!(queued.iter().all(|r| r["node"] == "hum"));
    }

    fn events(ctx: &WorldRef) -> Vec<Json> {
        let rows = ctx.borrow().effects.get(QUEUE).and_then(Json::as_array).cloned().unwrap_or_default();
        rows.into_iter().filter(|row| row.get("event").is_some()).collect()
    }

    #[test]
    fn server_authoritative_games_get_no_humanoid_property_changes() {
        let (lua, ctx) = world();
        let workspace = "workspace";
        world::set_engine_property(&ctx, workspace, "AuthorityMode", json!({"$enum":{"type":"AuthorityMode","value":0}}), None).unwrap();
        lua.load("local h = workspace.Mover.Humanoid h:Move(Vector3.new(1,0,0)) h.Sit = true h:EquipTool(game.Players.Mover.Backpack.Sword)").exec().unwrap();
        let queued = rows(&ctx);
        assert!(queued.iter().all(|r| r["node"] != "hum"), "{queued:?}");
        // The client's equip itself has no server-authority branch
        // (sub_10307F11C): the Backpack tool moves locally and its Parent
        // change is sent as in any game (the server decides).
        assert!(queued.iter().any(|r| r["node"] == "sword" && r["property"] == "Parent"), "{queued:?}");
    }

    #[test]
    fn tool_activation_and_backpack_equip_go_to_the_server() {
        let (lua, ctx) = world_with(json!({
            "Tool":{"Activated":[],"Deactivated":[]},
            "Humanoid":{"ServerEquipTool":[28]}
        }));
        lua.load(
            "local h = workspace.Mover.Humanoid
             local held = workspace.Mover.Held
             held:Activate()
             held:Deactivate()
             game.Players.Mover.Backpack.Sword:Activate() -- not held: local only
             h:EquipTool(workspace.Dropped)
             stillInWorkspace = workspace:FindFirstChild('Dropped') ~= nil
             h:EquipTool(game.Players.Mover.Backpack.Sword)
             h:UnequipTools()",
        )
        .exec()
        .unwrap();
        // The server picks up a Workspace tool; the client does not move it.
        assert!(lua.globals().get::<bool>("stillInWorkspace").unwrap());
        let sent = events(&ctx);
        assert_eq!(sent.len(), 3, "{sent:?}");
        assert_eq!(sent[0], json!({"node":"held","event":"Activated","argument_types":[],"arguments":[],"best_effort":true}));
        assert_eq!(sent[1]["event"], "Deactivated");
        assert_eq!(sent[2], json!({"node":"hum","event":"ServerEquipTool","argument_types":[28],"arguments":[{"$ref":"dropped"}],"best_effort":true}));
        // Backpack tools move on the client and the Parent change replicates:
        // equipping Sword puts Held back, then UnequipTools stores Sword.
        let parents: Vec<Json> = rows(&ctx).into_iter().filter(|r| r["property"] == "Parent").collect();
        assert_eq!(parents.len(), 2, "{parents:?}");
        assert_eq!(parents[0], json!({"node":"held","property":"Parent","value":{"$ref":"backpack"},"best_effort":true}));
        assert_eq!(parents[1], json!({"node":"sword","property":"Parent","value":{"$ref":"backpack"},"best_effort":true}));
    }

    #[test]
    fn an_equipped_tool_is_welded_into_the_hand_and_the_weld_goes_to_the_server() {
        // R6: RightGrip in the Right Arm, C0 = (0,-1,0) looking down the arm,
        // C1 = Tool.Grip (RobloxPlayer sub_103ED8C90 / sub_10308A1AC). The
        // Handle (a union with a WeldConstraint-attached part, like weird
        // strict dad's Raw Noodle) follows the hand.
        let frame = |p: [f64; 3]| json!({"$cframe":{"position":p,"rotation":[1,0,0,0,1,0,0,0,1]}});
        let snapshot = json!({
            "version": 1, "sequence": 0, "local_player": "player",
            "services": {"Workspace": "workspace", "Players": "players"},
            "nodes": [
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game","server_owned":true},
                {"id":"players","class_name":"Players","name":"Players","parent":"game","server_owned":true},
                {"id":"player","class_name":"Player","name":"Mover","parent":"players","server_owned":true,"received_creation_complete":true,
                 "properties":{"Character":{"$ref":"char"}}},
                {"id":"char","class_name":"Model","name":"Mover","parent":"workspace","server_owned":true},
                {"id":"hum","class_name":"Humanoid","name":"Humanoid","parent":"char","server_owned":true,"received_creation_complete":true,
                 "properties":{"RigType":{"$enum":{"type":"HumanoidRigType","value":0}}}},
                {"id":"arm","class_name":"Part","name":"Right Arm","parent":"char","server_owned":true,"received_creation_complete":true,
                 "properties":{"Anchored":false,"Size":{"$vector3":[1,2,1]},"CFrame":frame([1.5,3.,0.])}},
                {"id":"backpack","class_name":"Backpack","name":"Backpack","parent":"player","server_owned":true},
                {"id":"tool","class_name":"Tool","name":"Raw Noodle","parent":"backpack","server_owned":true,"received_creation_complete":true,
                 "properties":{"Grip":frame([0.,0.,0.5])}},
                {"id":"handle","class_name":"UnionOperation","name":"Handle","parent":"tool","server_owned":true,"received_creation_complete":true,
                 "properties":{"Anchored":false,"Size":{"$vector3":[1,1,1]},"CFrame":frame([40.,0.,0.])}},
                {"id":"lid","class_name":"Part","name":"Lid","parent":"tool","server_owned":true,"received_creation_complete":true,
                 "properties":{"Anchored":false,"Size":{"$vector3":[1,0.2,1]},"CFrame":frame([40.,0.6,0.])}},
                {"id":"wc","class_name":"WeldConstraint","name":"WeldConstraint","parent":"handle","server_owned":true,"received_creation_complete":true,
                 "properties":{"Enabled":true,"Part0":{"$ref":"handle"},"Part1":{"$ref":"lid"}}}
            ]
        });
        let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        install_bindings(&lua, &ctx).unwrap();
        lua.load(
            r#"
            local char = workspace.Mover
            local tool = game.Players.Mover.Backpack["Raw Noodle"]
            char.Humanoid:EquipTool(tool)
            local arm = char["Right Arm"]
            local grip = arm:FindFirstChild("RightGrip")
            assert(grip and grip:IsA("Weld"), "RightGrip made")
            assert(grip.Part0 == arm and grip.Part1 == tool.Handle)
            assert(grip.C0 == CFrame.new(0, -1, 0, 1, 0, 0, 0, 0, 1, 0, -1, 0), tostring(grip.C0))
            assert(grip.C1 == tool.Grip)
            "#,
        )
        .exec()
        .unwrap();
        // Joint offsets settle in the frame's joint flush.
        super::super::movement::flush_joint_poses(&lua, &ctx).unwrap();
        lua.load(
            r#"
            local char = workspace.Mover
            local tool = char["Raw Noodle"]
            local arm = char["Right Arm"]
            local grip = arm.RightGrip
            assert((arm.Position - Vector3.new(1.5, 3, 0)).Magnitude < 1e-3, "the arm stays")
            local want = arm.CFrame * grip.C0 * grip.C1:Inverse()
            assert((tool.Handle.Position - want.Position).Magnitude < 1e-3, tostring(tool.Handle.Position))
            -- The WeldConstraint keeps the lid where it sat on the handle.
            assert((tool.Lid.Position - want:PointToWorldSpace(Vector3.new(0, 0.6, 0))).Magnitude < 1e-3, tostring(tool.Lid.Position))
            "#,
        )
        .exec()
        .unwrap();
        let queue = ctx.borrow().effects.get(QUEUE).and_then(Json::as_array).cloned().unwrap_or_default();
        let made: Vec<&Json> = queue.iter().filter(|r| r.get("new_instance").is_some()).collect();
        assert_eq!(made.len(), 1, "{queue:?}");
        // The tool's Parent change is queued ahead of its weld, once.
        let parent_at = queue.iter().position(|r| r["node"] == "tool" && r["property"] == "Parent");
        let weld_at = queue.iter().position(|r| r.get("new_instance").is_some());
        assert!(parent_at.is_some() && parent_at < weld_at, "{queue:?}");
        assert_eq!(queue.iter().filter(|r| r["property"] == "Parent" && r["node"] == "tool").count(), 1);
        assert_eq!(made[0]["class"], "Weld");
        assert_eq!(made[0]["parent"], json!({"$ref":"arm"}));
        let props = made[0]["properties"].as_array().unwrap();
        assert!(props.contains(&json!(["Part1", {"$ref":"handle"}])), "{props:?}");
        // Unequipping removes the weld; one made and removed before it was
        // sent is never sent at all.
        lua.load("workspace.Mover.Humanoid:UnequipTools() assert(workspace.Mover['Right Arm']:FindFirstChild('RightGrip') == nil)")
            .exec()
            .unwrap();
        let queue = ctx.borrow().effects.get(QUEUE).and_then(Json::as_array).cloned().unwrap_or_default();
        assert!(queue.iter().all(|r| r.get("new_instance").is_none() && r.get("remove_instance").is_none()), "{queue:?}");
        // A weld already sent is removed with its own row.
        lua.load("workspace.Mover.Humanoid:EquipTool(game.Players.Mover.Backpack['Raw Noodle'])").exec().unwrap();
        let weld = ctx.borrow_mut().effects.remove(QUEUE).and_then(|q| {
            q.as_array()?.iter().find_map(|r| r["new_instance"].as_str().map(str::to_owned))
        });
        let weld = weld.expect("weld queued again");
        lua.load("workspace.Mover.Humanoid:UnequipTools()").exec().unwrap();
        let queue = ctx.borrow().effects.get(QUEUE).and_then(Json::as_array).cloned().unwrap_or_default();
        assert!(queue.iter().any(|r| r["remove_instance"] == weld.as_str()), "{queue:?}");
    }

    #[test]
    fn without_the_received_signatures_tools_stay_local() {
        let (lua, ctx) = world();
        lua.load(
            "local h = workspace.Mover.Humanoid
             workspace.Mover.Held:Activate()
             h:EquipTool(game.Players.Mover.Backpack.Sword)
             equipped = workspace.Mover:FindFirstChild('Sword') ~= nil",
        )
        .exec()
        .unwrap();
        assert!(lua.globals().get::<bool>("equipped").unwrap());
        assert!(events(&ctx).is_empty());
        // The equip itself still replicates its Parent changes (Sword in,
        // Held back to the Backpack).
        assert_eq!(rows(&ctx).iter().filter(|r| r["property"] == "Parent").count(), 2);
    }

    #[test]
    fn another_players_move_direction_is_its_replicated_move_direction_internal() {
        // RobloxPlayer reads Humanoid.MoveDirection and MoveDirectionInternal
        // from the same field (sub_1004E9A44 / sub_1004E9A4C), so a client sees
        // the direction another player's client (or, under server authority,
        // the server) replicated. Live Crossroads/NDS 2 Dec 2026: Rove's
        // observer received MoveDirectionInternal (0, 0, -1) but read zero.
        let snapshot = json!({
            "version": 1, "sequence": 0, "local_player": "player",
            "services": {"Workspace": "workspace", "Players": "players"},
            "nodes": [
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"workspace","class_name":"Workspace","name":"Workspace","parent":"game"},
                {"id":"players","class_name":"Players","name":"Players","parent":"game"},
                {"id":"player","class_name":"Player","name":"Mover","parent":"players"},
                {"id":"other","class_name":"Model","name":"Other","parent":"workspace"},
                {"id":"other_hum","class_name":"Humanoid","name":"Humanoid","parent":"other",
                 "properties":{"MoveDirectionInternal":{"$vector3":[0.0,0.0,-1.0]}}}
            ]
        });
        let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        install_bindings(&lua, &ctx).unwrap();
        let ok: bool = lua.load("return workspace.Other.Humanoid.MoveDirection == Vector3.new(0, 0, -1)").eval().unwrap();
        assert!(ok);
    }
}
