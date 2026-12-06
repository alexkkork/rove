//! The weld that holds an equipped Tool in its character's hand.
//!
//! RobloxPlayer's Tool grip builder (`sub_103ED8C90`, Dec 2026), on the client
//! that equips: Handle is the tool's "Handle" child; the hand is the Humanoid's
//! Right Arm (R6) or RightHand (R15); C0 is the character's RightGripAttachment
//! CFrame on R15, else CFrame.new(0, -1, 0) (R15 without one: -0.2) turned so
//! the grip's look points down the arm (`sub_10308A1AC`); C1 is Tool.Grip. It
//! clears the hand's other "RightGrip" welds of that hand and handle (flag
//! FixStaleServerWeldClearOtherToolGrip) and makes a Weld "RightGrip" with
//! Part0 = hand, Part1 = Handle, parented to the hand (`sub_1010CF7E0`). The
//! server's half of the same code waits for that weld to arrive from the
//! client (a ChildAdded watch on the hand, `sub_103EDA0E0`) and makes none of
//! its own, so the client replicates it (live in weird strict dad, 6 Dec 2026:
//! with no weld from Rove, the server's Handle fell out of the world and the
//! tool was destroyed). Unequipping destroys the weld.

use super::*;
use std::{cell::RefCell, collections::HashMap};

const IDENTITY: [f64; 9] = [1., 0., 0., 0., 1., 0., 0., 0., 1.];

/// Hand-grip welds Rove made, by tool.
#[derive(Default)]
pub(super) struct GripState {
    welds: HashMap<(usize, String), String>,
}

fn named_child(ctx: &WorldRef, parent: &str, name: &str) -> Option<String> {
    let children = world::children(ctx, parent);
    let world = ctx.borrow();
    children
        .into_iter()
        .find(|c| world.nodes.is_live(c) && world.nodes.get(c).is_some_and(|n| n.name == name))
}

fn named_descendant(ctx: &WorldRef, root: &str, name: &str, class: &str) -> Option<String> {
    let mut queue = std::collections::VecDeque::from([root.to_owned()]);
    let mut seen = 0usize;
    while let Some(id) = queue.pop_front() {
        for child in world::children(ctx, &id) {
            seen += 1;
            if seen > 100_000 {
                return None;
            }
            let hit = {
                let world = ctx.borrow();
                world.nodes.is_live(&child) && world.nodes.get(&child).is_some_and(|n| n.name == name)
            };
            if hit && world::is_a(ctx, &child, class) {
                return Some(child);
            }
            queue.push_back(child);
        }
    }
    None
}

fn reference(ctx: &WorldRef, id: &str, key: &str) -> Option<String> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
}

fn r15(ctx: &WorldRef, humanoid: &str) -> bool {
    world::get_property(ctx, humanoid, "RigType").ok().is_some_and(|v| {
        v.as_i64().or_else(|| v.get("$enum").and_then(|e| e.get("value")).and_then(Json::as_i64)) == Some(1)
    })
}

/// The hand a tool is held in and the weld's C0 (`sub_10308079C`,
/// `sub_10308A1AC`).
fn hand(ctx: &WorldRef, humanoid: &str, character: &str) -> Option<(String, CFrameValue)> {
    // Look down the arm: right stays +X, up points at Back (+Z).
    const GRIP_ROTATION: [f64; 9] = [1., 0., 0., 0., 0., 1., 0., -1., 0.];
    let r15 = r15(ctx, humanoid);
    let hand = named_child(ctx, character, if r15 { "RightHand" } else { "Right Arm" })
        .filter(|id| world::is_a(ctx, id, "BasePart"))?;
    if r15 {
        if let Some(attachment) = named_descendant(ctx, character, "RightGripAttachment", "Attachment") {
            if let Ok(cf) = world::get_property(ctx, &attachment, "CFrame")
                .and_then(|v| cframe_from_json_lenient(&v))
            {
                return Some((hand, cf));
            }
        }
    }
    let y = if r15 { -0.2 } else { -1. };
    Some((hand, CFrameValue::new([0., y, 0.], GRIP_ROTATION)))
}

fn state(lua: &Lua) -> Option<std::rc::Rc<RefCell<GripState>>> {
    if lua.app_data_ref::<std::rc::Rc<RefCell<GripState>>>().is_none() {
        lua.set_app_data(std::rc::Rc::new(RefCell::new(GripState::default())));
    }
    lua.app_data_ref::<std::rc::Rc<RefCell<GripState>>>().map(|s| s.clone())
}

/// Weld `tool` into the hand of the character `humanoid` belongs to, after the
/// local client equipped it.
pub(super) fn build(lua: &Lua, ctx: &WorldRef, humanoid: &str, tool: &str) -> mlua::Result<()> {
    let Some(character) = ctx.borrow().nodes.live_parent(humanoid) else { return Ok(()) };
    if ctx.borrow().nodes.live_parent(tool).as_deref() != Some(character.as_str()) {
        return Ok(());
    }
    let Some(handle) = named_child(ctx, tool, "Handle").filter(|id| world::is_a(ctx, id, "BasePart")) else {
        return Ok(());
    };
    let Some((hand, c0)) = hand(ctx, humanoid, &character) else { return Ok(()) };
    let c1 = world::get_property(ctx, tool, "Grip")
        .and_then(|v| cframe_from_json_lenient(&v))
        .unwrap_or_else(|_| CFrameValue::new([0.; 3], IDENTITY));
    // The hand's other grips of this handle (or of none) go first.
    for child in world::children(ctx, &hand) {
        let matches = ctx.borrow().nodes.get(&child).is_some_and(|n| n.name == "RightGrip")
            && world::is_a(ctx, &child, "Weld")
            && reference(ctx, &child, "Part0").as_deref() == Some(hand.as_str())
            && reference(ctx, &child, "Part1").is_none_or(|p| p == handle);
        if matches && ctx.borrow().nodes.is_live(&child) {
            forget(lua, ctx, &child);
            world::destroy_instance(lua, ctx, &child)?;
        }
    }
    let weld = world::create_instance(lua, ctx, "Weld", None)?;
    let Some(weld) = world::instance_id(&weld) else { return Ok(()) };
    world::set_property(lua, ctx, &weld, "Name", json!("RightGrip"))?;
    world::set_property(lua, ctx, &weld, "C0", encode_frame(&c0))?;
    world::set_property(lua, ctx, &weld, "C1", encode_frame(&c1))?;
    world::set_property(lua, ctx, &weld, "Part0", json!({"$ref": hand}))?;
    world::set_property(lua, ctx, &weld, "Part1", json!({"$ref": handle}))?;
    world::set_property(lua, ctx, &weld, "Parent", json!({"$ref": hand}))?;
    if let Some(state) = state(lua) {
        let mut state = state.borrow_mut();
        if state.welds.len() >= 4096 {
            state.welds.clear();
        }
        state.welds.insert((world_ptr_key(ctx), tool.to_owned()), weld.clone());
    }
    // The tool's Parent change goes ahead of the weld, so the server has
    // the tool in the character when the weld arrives.
    super::super::client_replication::tool_parent(ctx, tool, &character);
    super::super::client_replication::new_instance(
        ctx,
        &weld,
        "Weld",
        &hand,
        vec![
            ("Name", json!("RightGrip")),
            ("Part0", json!({"$ref": hand})),
            ("Part1", json!({"$ref": handle})),
            ("C0", encode_frame(&c0)),
            ("C1", encode_frame(&c1)),
            ("Enabled", json!(true)),
        ],
    );
    Ok(())
}

fn forget(lua: &Lua, ctx: &WorldRef, weld: &str) {
    if let Some(state) = state(lua) {
        state.borrow_mut().welds.retain(|_, w| w != weld);
    }
    super::super::client_replication::remove_instance(ctx, weld);
}

/// `tool` left the local character: its grip goes with it.
pub(super) fn release(lua: &Lua, ctx: &WorldRef, tool: &str) -> mlua::Result<()> {
    let Some(state) = state(lua) else { return Ok(()) };
    let weld = state.borrow_mut().welds.remove(&(world_ptr_key(ctx), tool.to_owned()));
    if let Some(weld) = weld.filter(|w| ctx.borrow().nodes.is_live(w)) {
        super::super::client_replication::remove_instance(ctx, &weld);
        world::destroy_instance(lua, ctx, &weld)?;
    }
    Ok(())
}
