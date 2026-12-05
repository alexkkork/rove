//! Seats on a client. `Seat.Occupant` and `Humanoid.SeatPart` are not
//! replicated: the server seats a Humanoid (a touch of its character on the
//! seat, or `Seat:Sit`), creates the `SeatWeld` (a Weld in the seat, Part0 the
//! seat, Part1 the occupant's root) and fires `RemoteCreateSeatWeld` on the
//! seat to every client; leaving destroys the weld and fires
//! `RemoteDestroySeatWeld`. A Roblox client then sets Occupant and SeatPart
//! itself, and the occupant's Humanoid goes to (or leaves) Seated.
use super::{humanoid_state, signals, world, world::WorldRef};
use mlua::{Lua, MultiValue, Value};
use serde_json::{json, Value as Json};

const SEAT_WELD: &str = "SeatWeld";

fn reference(value: Option<Json>) -> Option<String> {
    value?.get("$ref")?.as_str().map(str::to_owned)
}

/// The Humanoid whose root the seat's SeatWeld holds, and that root.
fn welded_humanoid(ctx: &WorldRef, seat: &str) -> Option<String> {
    let weld = world::children(ctx, seat).into_iter().find(|child| {
        world::is_a(ctx, child, "Weld")
            && ctx.borrow().nodes.name_matches(child, SEAT_WELD)
            && reference(world::get_property(ctx, child, "Part0").ok()).as_deref() == Some(seat)
    })?;
    let root = reference(world::get_property(ctx, &weld, "Part1").ok())?;
    let model = ctx.borrow().nodes.live_parent(&root)?;
    world::children(ctx, &model)
        .into_iter()
        .find(|child| world::is_a(ctx, child, "Humanoid"))
}

fn local_humanoid(ctx: &WorldRef, humanoid: &str) -> bool {
    let player = ctx
        .borrow()
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .map(str::to_owned);
    let Some(player) = player else { return false };
    let character = reference(world::get_property(ctx, &player, "Character").ok());
    character.is_some() && ctx.borrow().nodes.live_parent(humanoid) == character
}

fn set(lua: &Lua, ctx: &WorldRef, id: &str, key: &str, value: Json) -> mlua::Result<()> {
    let before = world::get_property(ctx, id, key).ok();
    world::set_engine_property(ctx, id, key, value.clone(), None)?;
    if before.as_ref() != Some(&value) {
        world::emit_property_changed(lua, ctx, id, key)?;
    }
    Ok(())
}

/// `RemoteCreateSeatWeld` / `RemoteDestroySeatWeld` received on `seat`.
pub(super) fn receive(lua: &Lua, ctx: &WorldRef, seat: &str, created: bool) -> mlua::Result<()> {
    let previous = reference(world::get_property(ctx, seat, "Occupant").ok());
    let occupant = if created { welded_humanoid(ctx, seat) } else { None };
    if created && occupant.is_none() {
        // The weld this event names has not arrived (or already left).
        return Ok(());
    }
    if let Some(old) = previous.as_deref().filter(|old| occupant.as_deref() != Some(*old)) {
        leave(lua, ctx, seat, old)?;
    }
    let Some(humanoid) = occupant else {
        set(lua, ctx, seat, "Occupant", Json::Null)?;
        return Ok(());
    };
    set(lua, ctx, seat, "Occupant", json!({"$ref": humanoid}))?;
    set(lua, ctx, &humanoid, "SeatPart", json!({"$ref": seat}))?;
    if local_humanoid(ctx, &humanoid) {
        let old = humanoid_state::observed(ctx, &humanoid)?;
        if old != Some(13) {
            world::set_engine_property(ctx, &humanoid, "__HumanoidStateFeedback", json!(13), None)?;
            humanoid_state::emit(lua, ctx, &humanoid, old.or(Some(8)), 13)?;
        }
    } else {
        let seat_value = world::instance(lua, ctx, seat)?;
        signals::fire(lua, ctx, &humanoid, "Seated", MultiValue::from_vec(vec![Value::Boolean(true), seat_value]))?;
    }
    Ok(())
}

fn leave(lua: &Lua, ctx: &WorldRef, seat: &str, humanoid: &str) -> mlua::Result<()> {
    if !ctx.borrow().nodes.is_live(humanoid) {
        return Ok(());
    }
    if reference(world::get_property(ctx, humanoid, "SeatPart").ok()).as_deref() == Some(seat) {
        if local_humanoid(ctx, humanoid) && humanoid_state::observed(ctx, humanoid)? == Some(13) {
            // Seated(false, nil) and the state the Humanoid stands up in.
            set(lua, ctx, humanoid, "SeatPart", Json::Null)?;
            world::set_engine_property(ctx, humanoid, "__HumanoidStateFeedback", json!(8), None)?;
            humanoid_state::emit(lua, ctx, humanoid, Some(13), 8)?;
        } else {
            set(lua, ctx, humanoid, "SeatPart", Json::Null)?;
            signals::fire(lua, ctx, humanoid, "Seated", MultiValue::from_vec(vec![Value::Boolean(false), Value::Nil]))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{cframe, enums, numeric, scheduler, signals as sig, world as w, world::World};
    use mlua::Lua;
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};

    fn runtime() -> (Lua, w::WorldRef) {
        let snapshot = json!({
            "version": 1, "sequence": 1, "local_player": "lp",
            "services": {"Workspace": "ws", "Players": "players"},
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "game"},
                {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
                {"id": "players", "class_name": "Players", "name": "Players", "parent": "game"},
                {"id": "lp", "class_name": "Player", "name": "Me", "parent": "players", "properties": {"Character": {"$ref": "char"}}},
                {"id": "char", "class_name": "Model", "name": "Me", "parent": "ws"},
                {"id": "hum", "class_name": "Humanoid", "name": "Humanoid", "parent": "char", "properties": {"Sit": true}},
                {"id": "root", "class_name": "Part", "name": "HumanoidRootPart", "parent": "char"},
                {"id": "car", "class_name": "Model", "name": "Car", "parent": "ws"},
                {"id": "seat", "class_name": "VehicleSeat", "name": "VehicleSeat", "parent": "car", "properties": {"Disabled": false}},
                {"id": "weld", "class_name": "Weld", "name": "SeatWeld", "parent": "seat", "properties": {
                    "Part0": {"$ref": "seat"}, "Part1": {"$ref": "root"}, "Enabled": true}}
            ]
        });
        let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        scheduler::install(&lua, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
        sig::install(&lua, &world).unwrap();
        w::install(&lua, &world).unwrap();
        numeric::install(&lua).unwrap();
        enums::install(&lua).unwrap();
        cframe::install(&lua).unwrap();
        super::super::movement::install(&lua, &world).unwrap();
        (lua, world)
    }

    #[test]
    fn the_server_seat_weld_sets_occupant_seat_part_and_seated_then_leaving_clears_them() {
        let (lua, world) = runtime();
        lua.load(r#"
            local hum = workspace.Me.Humanoid
            local seat = workspace.Car.VehicleSeat
            _G.events = {}
            hum.Seated:Connect(function(active, part) table.insert(_G.events, ("Seated %s %s"):format(tostring(active), tostring(part))) end)
            hum.StateChanged:Connect(function(old, new) table.insert(_G.events, ("State %s %s"):format(old.Name, new.Name)) end)
            seat:GetPropertyChangedSignal("Occupant"):Connect(function() table.insert(_G.events, "Occupant " .. tostring(seat.Occupant)) end)
        "#).exec().unwrap();
        super::receive(&lua, &world, "seat", true).unwrap();
        let seated: (String, String, String) = lua.load(r#"
            local hum = workspace.Me.Humanoid
            return tostring(workspace.Car.VehicleSeat.Occupant), tostring(hum.SeatPart), hum:GetState().Name
        "#).eval().unwrap();
        assert_eq!(seated, ("Humanoid".into(), "VehicleSeat".into(), "Seated".into()));
        // The server destroys the weld, then fires RemoteDestroySeatWeld.
        w::set_engine_property(&world, "weld", "Parent", json!(null), None).unwrap();
        super::receive(&lua, &world, "seat", false).unwrap();
        let left: (bool, bool, String, String) = lua.load(r#"
            local hum = workspace.Me.Humanoid
            return workspace.Car.VehicleSeat.Occupant == nil, hum.SeatPart == nil, hum:GetState().Name, table.concat(_G.events, "|")
        "#).eval().unwrap();
        assert!(left.0 && left.1, "{left:?}");
        assert_eq!(left.2, "Running");
    }
}
