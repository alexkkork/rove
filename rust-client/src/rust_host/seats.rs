//! Seats on a client. `Seat.Occupant` and `Humanoid.SeatPart` are not
//! replicated: the server seats a Humanoid (a touch of its character on the
//! seat, or `Seat:Sit`), creates the `SeatWeld` (a Weld in the seat, Part0 the
//! seat, Part1 the occupant's root) and fires `RemoteCreateSeatWeld` on the
//! seat to every client; leaving destroys the weld and fires
//! `RemoteDestroySeatWeld`. A Roblox client then sets Occupant and SeatPart
//! itself, and the occupant's Humanoid goes to (or leaves) Seated.
//!
//! The seat derives its occupant from the SeatWeld itself, as Roblox does
//! (checked on a server: a script-made Weld named SeatWeld in a seat sets
//! Occupant, SeatPart and Sit; setting its Part1 later seats; destroying it
//! clears Occupant; the Humanoid is the one of the welded part's character,
//! limb or root). So a seat occupied before this client joined (its weld
//! arrived with the world, no event) has its Occupant too.
use super::{humanoid_state, signals, world, world::WorldRef};
use mlua::{Lua, MultiValue, Value};
use serde_json::{json, Value as Json};
use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

const SEAT_WELD: &str = "SeatWeld";

fn reference(value: Option<Json>) -> Option<String> {
    value?.get("$ref")?.as_str().map(str::to_owned)
}

fn is_seat(ctx: &WorldRef, id: &str) -> bool {
    matches!(ctx.borrow().nodes.class_name(id), Some("Seat" | "VehicleSeat"))
}

/// The Humanoid of the character `part` belongs to (its model, or the
/// model above an accessory).
fn humanoid_of(ctx: &WorldRef, part: &str) -> Option<String> {
    let mut model = ctx.borrow().nodes.live_parent(part);
    for _ in 0..2 {
        let current = model?;
        if let Some(humanoid) = world::children(ctx, &current)
            .into_iter()
            .find(|child| world::is_a(ctx, child, "Humanoid"))
        {
            return Some(humanoid);
        }
        model = ctx.borrow().nodes.live_parent(&current);
    }
    None
}

/// The Humanoid the seat's SeatWeld holds: the character of the weld's part
/// that is not the seat.
fn welded_humanoid(ctx: &WorldRef, seat: &str) -> Option<String> {
    world::children(ctx, seat).into_iter().find_map(|child| {
        if !world::is_a(ctx, &child, "Weld") || !ctx.borrow().nodes.name_matches(&child, SEAT_WELD) {
            return None;
        }
        let part0 = reference(world::get_property(ctx, &child, "Part0").ok());
        let part1 = reference(world::get_property(ctx, &child, "Part1").ok());
        let other = match (part0.as_deref(), part1) {
            (Some(p0), other) if p0 == seat => other,
            (Some(p0), Some(p1)) if p1 == seat => Some(p0.to_owned()),
            _ => None,
        }?;
        humanoid_of(ctx, &other)
    })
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

/// Whether `humanoid` is the local player's character's.
pub(super) fn is_local_humanoid(ctx: &WorldRef, humanoid: &str) -> bool {
    local_humanoid(ctx, humanoid)
}

fn set(lua: &Lua, ctx: &WorldRef, id: &str, key: &str, value: Json) -> mlua::Result<()> {
    let before = world::get_property(ctx, id, key).ok();
    world::set_engine_property(ctx, id, key, value.clone(), None)?;
    if before.as_ref() != Some(&value) {
        world::emit_property_changed(lua, ctx, id, key)?;
    }
    Ok(())
}

/// Seats with an occupant (seat -> Humanoid), per world, so a seat removed
/// with its vehicle (no weld row of its own) still lets its occupant go.
#[derive(Default)]
struct Occupied(HashMap<usize, HashMap<String, String>>);

fn occupied(lua: &Lua, ctx: &WorldRef, seat: &str, humanoid: Option<&str>) {
    let key = std::rc::Rc::as_ptr(ctx) as usize;
    let mut map = lua.remove_app_data::<Occupied>().unwrap_or_default();
    let seats = map.0.entry(key).or_default();
    match humanoid {
        Some(humanoid) => {
            seats.insert(seat.to_owned(), humanoid.to_owned());
        }
        None => {
            seats.remove(seat);
            if seats.is_empty() {
                map.0.remove(&key);
            }
        }
    }
    lua.set_app_data(map);
}

fn recorded_occupant(lua: &Lua, ctx: &WorldRef, seat: &str) -> Option<String> {
    let key = std::rc::Rc::as_ptr(ctx) as usize;
    lua.app_data_ref::<Occupied>()?.0.get(&key)?.get(seat).cloned()
}

/// `RemoteCreateSeatWeld` / `RemoteDestroySeatWeld` received on `seat`: the
/// occupant follows the seat's SeatWeld (a create whose weld has not arrived
/// yet seats when the weld does).
pub(super) fn receive(lua: &Lua, ctx: &WorldRef, seat: &str, _created: bool) -> mlua::Result<()> {
    sync(lua, ctx, seat)
}

/// Make Occupant, SeatPart and the occupant's Seated follow the seat's
/// current SeatWeld.
pub(super) fn sync(lua: &Lua, ctx: &WorldRef, seat: &str) -> mlua::Result<()> {
    let live = ctx.borrow().nodes.is_live(seat);
    let previous = if live {
        reference(world::get_property(ctx, seat, "Occupant").ok())
    } else {
        recorded_occupant(lua, ctx, seat)
    };
    let occupant = if live { welded_humanoid(ctx, seat) } else { None };
    if previous == occupant {
        return Ok(());
    }
    if let Some(old) = previous.as_deref() {
        leave(lua, ctx, seat, old)?;
    }
    occupied(lua, ctx, seat, occupant.as_deref());
    let Some(humanoid) = occupant else {
        if live {
            set(lua, ctx, seat, "Occupant", Json::Null)?;
        }
        return Ok(());
    };
    set(lua, ctx, seat, "Occupant", json!({"$ref": humanoid}))?;
    set(lua, ctx, &humanoid, "SeatPart", json!({"$ref": seat}))?;
    if local_humanoid(ctx, &humanoid) {
        super::movement::set_sit(lua, ctx, &humanoid, true)?;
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
    if local_humanoid(ctx, humanoid) {
        with_seating(lua, ctx, |s| {
            if s.left.len() >= 256 {
                s.left.retain(|_, at| at.elapsed() < RESEAT_DELAY);
            }
            s.left.insert(seat.to_owned(), Instant::now());
        });
    }
    if reference(world::get_property(ctx, humanoid, "SeatPart").ok()).as_deref() == Some(seat) {
        if local_humanoid(ctx, humanoid) && humanoid_state::observed(ctx, humanoid)? == Some(13) {
            // Seated(false, nil) and the state the Humanoid stands up in;
            // without its weld it is no longer sitting.
            set(lua, ctx, humanoid, "SeatPart", Json::Null)?;
            super::movement::end_sit(lua, ctx, humanoid)?;
            world::set_engine_property(ctx, humanoid, "__HumanoidStateFeedback", json!(8), None)?;
            humanoid_state::emit(lua, ctx, humanoid, Some(13), 8)?;
        } else if local_humanoid(ctx, humanoid) {
            // It already got up (jumped out): Seated(false) came with that.
            set(lua, ctx, humanoid, "SeatPart", Json::Null)?;
        } else {
            set(lua, ctx, humanoid, "SeatPart", Json::Null)?;
            signals::fire(lua, ctx, humanoid, "Seated", MultiValue::from_vec(vec![Value::Boolean(false), Value::Nil]))?;
        }
    }
    Ok(())
}

/// The local character's seat contacts and requests (main VM only).
#[derive(Default)]
struct LocalSeating {
    world: usize,
    touching: BTreeSet<String>,
    /// When this client last asked each seat to seat it (Roblox: once per 2 s).
    asked: HashMap<String, Instant>,
    /// When the local Humanoid last left each seat (Roblox: 3 s before it
    /// seats the same Humanoid again on a touch).
    left: HashMap<String, Instant>,
    /// The seat this client asked to let it go (once per occupancy).
    leaving: Option<String>,
}

const ASK_INTERVAL: Duration = Duration::from_secs(2);
const RESEAT_DELAY: Duration = Duration::from_secs(3);
const SEATED: i32 = 13;
const DEAD: i32 = 15;

fn with_seating<R>(lua: &Lua, ctx: &WorldRef, f: impl FnOnce(&mut LocalSeating) -> R) -> R {
    let key = std::rc::Rc::as_ptr(ctx) as usize;
    let mut seating = lua
        .remove_app_data::<LocalSeating>()
        .filter(|s| s.world == key)
        .unwrap_or_else(|| LocalSeating { world: key, ..Default::default() });
    let result = f(&mut seating);
    lua.set_app_data(seating);
    result
}

fn has_seat_weld(ctx: &WorldRef, seat: &str) -> bool {
    world::children(ctx, seat).into_iter().any(|child| {
        world::is_a(ctx, &child, "Weld") && ctx.borrow().nodes.name_matches(&child, SEAT_WELD)
    })
}

fn flag(ctx: &WorldRef, id: &str, key: &str) -> Option<bool> {
    world::get_property(ctx, id, key).ok().and_then(|v| v.as_bool())
}

/// A seat the local character just began touching, as a Roblox client's
/// Seat hears it (its local Touched): when the seat is enabled and free, the
/// Humanoid is alive, not sitting, may sit (Seated enabled) and did not just
/// leave this seat, the client fires `RemoteCreateSeatWeld(humanoid)` to the
/// server, at most once per 2 s per seat; the server makes the SeatWeld.
/// (RobloxPlayer: the Seat's touch handler and its client branch, which fires
/// the event only for the local player's own character.)
fn touched(lua: &Lua, ctx: &WorldRef, seat: &str, humanoid: &str) -> mlua::Result<bool> {
    let class = match ctx.borrow().nodes.class_name(seat) {
        Some(class @ ("Seat" | "VehicleSeat")) => class.to_owned(),
        _ => return Ok(false),
    };
    if !ctx.borrow().nodes.is_live(seat)
        || !ctx.borrow().nodes.is_live(humanoid)
        || !local_humanoid(ctx, humanoid)
        || flag(ctx, seat, "Disabled") == Some(true)
        || has_seat_weld(ctx, seat)
        || flag(ctx, humanoid, "Sit") == Some(true)
        || flag(ctx, humanoid, &format!("__HumanoidStateEnabled_{SEATED}")) == Some(false)
        || humanoid_state::observed(ctx, humanoid)? == Some(DEAD)
    {
        return Ok(false);
    }
    let now = Instant::now();
    let allowed = with_seating(lua, ctx, |s| {
        let recent = |at: Option<&Instant>, gap| at.is_some_and(|at| now.duration_since(*at) < gap);
        if recent(s.left.get(seat), RESEAT_DELAY) || recent(s.asked.get(seat), ASK_INTERVAL) {
            return false;
        }
        if s.asked.len() >= 256 {
            s.asked.retain(|_, at| now.duration_since(*at) < ASK_INTERVAL);
        }
        s.asked.insert(seat.to_owned(), now);
        true
    });
    if !allowed {
        return Ok(false);
    }
    let value = world::instance(lua, ctx, humanoid)?;
    send(lua, ctx, seat, &class, "RemoteCreateSeatWeld", vec![value]);
    Ok(true)
}

/// The local Humanoid's seating, once a physics frame: seats it began
/// touching ask the server to seat it, and a seated Humanoid told to jump
/// asks its seat to let it go (`RemoteDestroySeatWeld`; the server destroys
/// the SeatWeld, which stands it up).
pub(super) fn local_feedback(lua: &Lua, ctx: &WorldRef, humanoid: &str, contacts: Option<&Json>) -> mlua::Result<()> {
    let current: BTreeSet<String> = contacts
        .and_then(Json::as_array)
        .map(|rows| rows.iter().take(64).filter_map(Json::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let began: Vec<String> = with_seating(lua, ctx, |s| {
        let began = current.difference(&s.touching).cloned().collect();
        s.touching = current.clone();
        began
    });
    for seat in began {
        touched(lua, ctx, &seat, humanoid)?;
    }
    let seat = reference(world::get_property(ctx, humanoid, "SeatPart").ok());
    let occupied = seat.as_ref().filter(|seat| {
        ctx.borrow().nodes.is_live(seat)
            && reference(world::get_property(ctx, seat, "Occupant").ok()).as_deref() == Some(humanoid)
    });
    let Some(seat) = occupied else {
        with_seating(lua, ctx, |s| s.leaving = None);
        return Ok(());
    };
    if flag(ctx, humanoid, "Jump") != Some(true)
        || with_seating(lua, ctx, |s| s.leaving.as_deref() == Some(seat.as_str()))
    {
        return Ok(());
    }
    let class = ctx.borrow().nodes.class_name(seat).unwrap_or_default().to_owned();
    with_seating(lua, ctx, |s| s.leaving = Some(seat.clone()));
    // The jump ends the sit on the client (Sit replicates; the server's
    // weld removal does not clear it), then the seat lets go of it.
    super::movement::end_sit(lua, ctx, humanoid)?;
    send(lua, ctx, seat, &class, "RemoteDestroySeatWeld", Vec::new());
    Ok(())
}

/// Queue a seat's event for the server; a refusal (no signature from this
/// server, a full queue) is a diagnostic, never a reason to stop the frame.
fn send(lua: &Lua, ctx: &WorldRef, seat: &str, class: &str, event: &str, args: Vec<Value>) {
    if let Err(error) = super::reflected_signals::queue_typed(lua, ctx, seat, class, event, args) {
        super::remotes::record_remote_diagnostic(lua, &format!("{class}.{event}: {error}"));
    }
}

/// Every seat of a world the session starts with follows its SeatWeld (a
/// seat occupied before the snapshot was taken).
pub(super) fn sync_all(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let mut seats = ctx.borrow().nodes.class_ids_unordered(&["Seat", "VehicleSeat"]);
    seats.sort();
    for seat in seats {
        if ctx.borrow().nodes.is_live(&seat) {
            sync(lua, ctx, &seat)?;
        }
    }
    Ok(())
}

fn action_id(action: &Json) -> Option<&str> {
    action["id"].as_str().or_else(|| action["node"]["id"].as_str())
}

/// Whether a set action changes one of `keys`.
fn sets_any(action: &Json, keys: &[&str]) -> bool {
    if let Some(key) = action.get("property").or_else(|| action.get("key")).and_then(Json::as_str) {
        return keys.contains(&key);
    }
    action["fields"].as_object().is_some_and(|fields| keys.iter().any(|key| fields.contains_key(*key)))
}

fn weld_seat(ctx: &WorldRef, weld: &str) -> Option<String> {
    let parent = {
        let world = ctx.borrow();
        if !matches!(world.nodes.class_name(weld), Some("Weld")) {
            return None;
        }
        world.nodes.live_parent(weld)?
    };
    is_seat(ctx, &parent).then_some(parent)
}

/// Before a received delta applies: the seats whose SeatWeld it may move or
/// remove (their old parent is gone afterwards).
pub(super) fn prepare(ctx: &WorldRef, actions: &[Json], previous: u64) -> Vec<String> {
    let mut seats = Vec::new();
    for action in actions {
        if action["sequence"].as_u64().unwrap_or(0) <= previous {
            continue;
        }
        match action["kind"].as_str() {
            Some("remove" | "destroy") => {
                let ids = action["ids"].as_array().into_iter().flatten().filter_map(Json::as_str);
                for id in action["id"].as_str().into_iter().chain(ids) {
                    seats.extend(weld_seat(ctx, id));
                }
            }
            Some("set" | "set_property") if sets_any(action, &["Parent"]) => {
                seats.extend(action_id(action).and_then(|id| weld_seat(ctx, id)));
            }
            _ => {}
        }
    }
    seats
}

/// After a received delta applied: seats whose SeatWeld arrived, moved, left
/// or was re-pointed, and occupied seats that are gone, follow their weld.
pub(super) fn after_delta(
    lua: &Lua,
    ctx: &WorldRef,
    actions: &[Json],
    previous: u64,
    mut seats: Vec<String>,
) -> mlua::Result<()> {
    let mut removals = false;
    for action in actions {
        if action["sequence"].as_u64().unwrap_or(0) <= previous {
            continue;
        }
        match action["kind"].as_str() {
            Some("create") => {
                if action["node"]["class_name"].as_str() == Some("Weld") {
                    seats.extend(action_id(action).and_then(|id| weld_seat(ctx, id)));
                }
            }
            Some("set" | "set_property") if sets_any(action, &["Parent", "Part0", "Part1", "Name"]) => {
                seats.extend(action_id(action).and_then(|id| weld_seat(ctx, id)));
            }
            Some("remove" | "destroy") => removals = true,
            _ => {}
        }
    }
    if removals {
        let key = std::rc::Rc::as_ptr(ctx) as usize;
        if let Some(map) = lua.app_data_ref::<Occupied>() {
            if let Some(set) = map.0.get(&key) {
                let world = ctx.borrow();
                seats.extend(set.keys().filter(|seat| !world.nodes.is_live(seat)).cloned());
            }
        }
    }
    if seats.is_empty() {
        return Ok(());
    }
    seats.sort();
    seats.dedup();
    for seat in seats {
        sync(lua, ctx, &seat)?;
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
        // Without its weld the Humanoid is no longer sitting (a game that
        // ejects a player by destroying the weld), so it does not sit back
        // down in mid-air; the client sends Sit false.
        let sit: bool = lua.load("return workspace.Me.Humanoid.Sit").eval().unwrap();
        assert!(!sit);
        let sent = world.borrow().effects.get("remote_server_events").cloned().unwrap_or_default();
        assert!(sent.as_array().is_some_and(|rows| rows.iter().any(|r| r["property"] == "Sit" && r["value"] == false)), "{sent}");
    }

    fn live_world(seat_weld: bool) -> (Lua, w::WorldRef) {
        let mut nodes = vec![
            json!({"id": "game", "class_name": "DataModel", "name": "game"}),
            json!({"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game"}),
            json!({"id": "players", "class_name": "Players", "name": "Players", "parent": "game"}),
            json!({"id": "lp", "class_name": "Player", "name": "Me", "parent": "players", "properties": {"Character": {"$ref": "char"}}}),
            json!({"id": "char", "class_name": "Model", "name": "Me", "parent": "ws"}),
            json!({"id": "hum", "class_name": "Humanoid", "name": "Humanoid", "parent": "char", "properties": {"Sit": false, "Jump": false}}),
            json!({"id": "root", "class_name": "Part", "name": "HumanoidRootPart", "parent": "char"}),
            json!({"id": "dad", "class_name": "Model", "name": "Dad", "parent": "ws"}),
            json!({"id": "dadhum", "class_name": "Humanoid", "name": "Humanoid", "parent": "dad", "properties": {"Sit": true}}),
            json!({"id": "dadroot", "class_name": "Part", "name": "HumanoidRootPart", "parent": "dad"}),
            json!({"id": "chair", "class_name": "Seat", "name": "Seat", "parent": "ws", "properties": {"Disabled": false, "Occupant": null}}),
            json!({"id": "bench", "class_name": "Seat", "name": "Bench", "parent": "ws", "properties": {"Disabled": true, "Occupant": null}}),
        ];
        if seat_weld {
            // The dad sat down before this client joined: his SeatWeld is
            // part of the world, no RemoteCreateSeatWeld comes.
            nodes.push(json!({"id": "dadweld", "class_name": "Weld", "name": "SeatWeld", "parent": "chair", "properties": {
                "Part0": {"$ref": "chair"}, "Part1": {"$ref": "dadroot"}, "Enabled": true}}));
        }
        let snapshot = json!({
            "version": 1, "sequence": 1, "local_player": "lp",
            "services": {"Workspace": "ws", "Players": "players"},
            "class_event_signatures": {"Seat": {"RemoteCreateSeatWeld": [28], "RemoteDestroySeatWeld": []}},
            "nodes": nodes,
        });
        let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        scheduler::install(&lua, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
        crate::rust_host::install_bindings(&lua, &world).unwrap();
        (lua, world)
    }

    fn sent(world: &w::WorldRef) -> Vec<(String, String, serde_json::Value)> {
        world.borrow_mut().effects.remove("remote_server_events")
            .and_then(|rows| rows.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|row| row.get("event").is_some())
            .map(|row| (row["node"].as_str().unwrap().to_owned(), row["event"].as_str().unwrap().to_owned(), row["arguments"].clone()))
            .collect()
    }

    fn delta(lua: &Lua, world: &w::WorldRef, sequence: u64, actions: serde_json::Value) {
        w::apply_delta_with_lua(lua, world, &json!({"version": 1, "delta": true, "sequence": sequence, "actions": actions}), None).unwrap();
    }

    #[test]
    fn a_seat_weld_present_at_join_sets_the_occupant_and_its_removal_clears_it() {
        let (lua, world) = live_world(true);
        super::sync_all(&lua, &world).unwrap();
        let occupant: (String, String) = lua.load("return tostring(workspace.Seat.Occupant and workspace.Seat.Occupant.Parent), tostring(workspace.Dad.Humanoid.SeatPart)").eval().unwrap();
        assert_eq!(occupant, ("Dad".into(), "Seat".into()));
        // The server destroys the weld (the dad stood up): no event needed.
        delta(&lua, &world, 2, json!([{"kind": "destroy", "sequence": 2, "id": "dadweld"}]));
        let after: (bool, bool) = lua.load(r#"
            return workspace.Seat.Occupant == nil, workspace.Dad.Humanoid.SeatPart == nil
        "#).eval().unwrap();
        assert_eq!(after, (true, true));
    }

    #[test]
    fn a_seat_removed_with_its_occupant_lets_the_occupant_go() {
        let (lua, world) = live_world(true);
        super::sync_all(&lua, &world).unwrap();
        delta(&lua, &world, 2, json!([{"kind": "destroy", "sequence": 2, "id": "chair"}]));
        assert!(lua.load("return workspace.Dad.Humanoid.SeatPart == nil").eval::<bool>().unwrap());
    }

    #[test]
    fn a_seat_weld_received_later_seats_like_roblox() {
        // A SeatWeld whose Part1 arrives later seats then (Roblox server: a
        // script-made SeatWeld seats; setting its Part1 afterwards seats).
        let (lua, world) = live_world(false);
        super::sync_all(&lua, &world).unwrap();
        delta(&lua, &world, 2, json!([{"kind": "create", "sequence": 2, "node": {"id": "w2", "class_name": "Weld", "name": "SeatWeld", "parent": "chair",
            "properties": {"Part0": {"$ref": "chair"}, "Enabled": true}}}]));
        assert!(lua.load("return workspace.Seat.Occupant == nil").eval::<bool>().unwrap());
        delta(&lua, &world, 3, json!([{"kind": "set", "sequence": 3, "id": "w2", "property": "Part1", "value": {"$ref": "dadroot"}}]));
        let occupant: String = lua.load("return workspace.Seat.Occupant.Parent.Name").eval().unwrap();
        assert_eq!(occupant, "Dad");
    }

    #[test]
    fn touching_a_free_seat_asks_the_server_to_seat_the_local_humanoid_once() {
        let (lua, world) = live_world(false);
        let contacts = json!(["chair", "bench"]);
        super::local_feedback(&lua, &world, "hum", Some(&contacts)).unwrap();
        // Only the enabled seat; the Humanoid itself is the argument.
        assert_eq!(sent(&world), vec![("chair".into(), "RemoteCreateSeatWeld".into(), json!([{"$ref": "hum"}]))]);
        // Still touching: no new touch, nothing sent.
        super::local_feedback(&lua, &world, "hum", Some(&contacts)).unwrap();
        // Touching again within 2 s: the seat waits.
        super::local_feedback(&lua, &world, "hum", None).unwrap();
        super::local_feedback(&lua, &world, "hum", Some(&contacts)).unwrap();
        assert!(sent(&world).is_empty());
        // A seat with a SeatWeld is taken; a sitting or dead Humanoid asks nothing.
        let (lua, world) = live_world(true);
        super::sync_all(&lua, &world).unwrap();
        super::local_feedback(&lua, &world, "hum", Some(&json!(["chair"]))).unwrap();
        assert!(sent(&world).is_empty());
        let (lua, world) = live_world(false);
        w::set_engine_property(&world, "hum", "Sit", json!(true), None).unwrap();
        super::local_feedback(&lua, &world, "hum", Some(&json!(["chair"]))).unwrap();
        assert!(sent(&world).is_empty());
        let (lua, world) = live_world(false);
        w::set_engine_property(&world, "hum", "__HumanoidStateEnabled_13", json!(false), None).unwrap();
        super::local_feedback(&lua, &world, "hum", Some(&json!(["chair"]))).unwrap();
        assert!(sent(&world).is_empty());
    }

    #[test]
    fn the_server_seat_weld_seats_the_local_humanoid_and_a_jump_asks_to_leave() {
        let (lua, world) = live_world(false);
        super::local_feedback(&lua, &world, "hum", Some(&json!(["chair"]))).unwrap();
        assert_eq!(sent(&world).len(), 1);
        // The server seats us: SeatWeld (Part1 our root) and Sit.
        delta(&lua, &world, 3, json!([
            {"kind": "create", "sequence": 2, "node": {"id": "w3", "class_name": "Weld", "name": "SeatWeld", "parent": "chair",
                "properties": {"Part0": {"$ref": "chair"}, "Part1": {"$ref": "root"}, "Enabled": true}}},
            {"kind": "set", "sequence": 3, "id": "hum", "property": "Sit", "value": true}]));
        let seated: (String, String) = lua.load("local h = workspace.Me.Humanoid return h:GetState().Name, tostring(h.SeatPart)").eval().unwrap();
        assert_eq!(seated, ("Seated".into(), "Seat".into()));
        // Jump while seated: Sit ends on the client and the seat is asked to let go, once.
        lua.load("workspace.Me.Humanoid.Jump = true").exec().unwrap();
        let _ = world.borrow_mut().effects.remove("mutations");
        super::local_feedback(&lua, &world, "hum", Some(&json!(["chair"]))).unwrap();
        super::local_feedback(&lua, &world, "hum", Some(&json!(["chair"]))).unwrap();
        assert_eq!(sent(&world), vec![("chair".into(), "RemoteDestroySeatWeld".into(), json!([]))]);
        assert_eq!(w::get_property(&world, "hum", "Sit").unwrap(), json!(false));
        // The server destroys the weld: the Humanoid stands up.
        delta(&lua, &world, 4, json!([{"kind": "destroy", "sequence": 4, "id": "w3"}]));
        let stood: (String, bool) = lua.load("local h = workspace.Me.Humanoid return h:GetState().Name, h.SeatPart == nil").eval().unwrap();
        assert_eq!(stood, ("Running".into(), true));
        // Touching the seat right after leaving it does not seat again (3 s).
        super::local_feedback(&lua, &world, "hum", None).unwrap();
        super::local_feedback(&lua, &world, "hum", Some(&json!(["chair"]))).unwrap();
        assert!(sent(&world).is_empty());
    }
}
