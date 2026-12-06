//! Validate a complete feedback observation before changing values or firing events.
use super::*;
use crate::rust_host::{actors, humanoid_state, signals};
struct Observation<'a> {
    id: &'a str,
    speed: Option<f64>,
    old_speed: Option<f64>,
    state: Option<i32>,
    old_state: Option<i32>,
    /// State changes not yet applied, oldest first, ending in `state`.
    path: Vec<i32>,
    path_cursor: Option<u64>,
    motion: Option<(&'a str, Json)>,
    move_input: Option<([f64; 3], u64)>,
    move_to_finished: Vec<(u64, bool)>,
}
fn prepare<'a>(ctx: &WorldRef, feedback: &'a Json) -> mlua::Result<Option<Observation<'a>>> {
    if !feedback.is_object() {
        return Err(err("physics feedback must be an object"));
    }
    let Some(id) = feedback.get("humanoid_id").and_then(Json::as_str) else {
        if ["running_speed", "state", "motion", "move_to_finished", "move_input", "move_sequence"]
            .iter()
            .any(|key| feedback.get(key).is_some())
        {
            return Err(err("physics observations require a Humanoid ID"));
        }
        return Ok(None);
    };
    let local_player = ctx
        .borrow()
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .map(str::to_owned)
        .ok_or_else(|| err("local player is unavailable for physics feedback"))?;
    let character = property(ctx, &local_player, "Character")?
        .get("$ref")
        .and_then(Json::as_str)
        .map(str::to_owned)
        .ok_or_else(|| err("local character is unavailable for physics feedback"))?;
    if !ctx.borrow().nodes.is_live(id)
        || class(ctx, id)? != "Humanoid"
        || !is_descendant_by_parent(ctx, id, &character)
    {
        return Err(err(
            "physics feedback Humanoid is not the current local character",
        ));
    }
    let speed = feedback
        .get("running_speed")
        .map(|value| {
            value
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.)
                .ok_or_else(|| err("physics feedback running_speed must be finite and nonnegative"))
        })
        .transpose()?;
    let state = feedback
        .get("state")
        .map(|value| {
            let number = humanoid_state::decode(&value["value"])?;
            let name = HUMANOID_STATES
                .iter()
                .find(|(_, v)| *v == number)
                .unwrap()
                .0;
            if value["name"] != name {
                return Err(err("physics feedback state name/value mismatch"));
            }
            Ok(number)
        })
        .transpose()?;
    // A seated humanoid stays Seated while the simulation reports it standing
    // or falling in place (Humanoid.Sit is the client's own state).
    let seated = property(ctx, id, "Sit").ok().and_then(|v| v.as_bool()).unwrap_or(false);
    // Not sitting and on no seat: a Seated frame is one the simulation made
    // before the seat weld's removal reached it (a game ejecting the player).
    let stale_seated = !seated
        && property(ctx, id, "SeatPart").ok().is_none_or(|v| v.is_null());
    // (A sitting Humanoid does not climb either: walking into a chair at a
    // table edge, the controller can take the edge for a ladder.)
    let seat = |state: i32| if seated && matches!(state, 5 | 7 | 8 | 12) { 13 } else { state };
    let state = state.map(|s| if stale_seated && s == 13 { 8 } else { s });
    let raw_state = state;
    let state = state.map(seat);
    // The simulation's numbered state changes since the last applied one, so a
    // short state (Jumping, Landed) is not lost when feedback frames coalesce.
    let mut path = Vec::new();
    let mut path_cursor = None;
    // A jump gets it up: the states after one are its own (Sit ends with it).
    let mut jumped = false;
    if let (Some(rows), Some(last)) = (feedback.get("state_transitions"), state) {
        let rows = rows.as_array().filter(|rows| rows.len() <= 64)
            .ok_or_else(|| err("invalid physics state transitions"))?;
        let cursor = ctx.borrow().nodes.get(id)
            .and_then(|n| n.local_overrides.get("__HumanoidStateSequence"))
            .and_then(Json::as_u64).unwrap_or(0);
        let mut previous = 0;
        for row in rows {
            let sequence = row[0].as_u64().filter(|n| *n > previous)
                .ok_or_else(|| err("physics state transitions must be ordered"))?;
            let value = humanoid_state::decode(&row[1])?;
            let value = if stale_seated && value == 13 { 8 } else { value };
            previous = sequence;
            if sequence > cursor {
                jumped |= value == 3;
                path.push(if jumped { value } else { seat(value) });
                path_cursor = Some(sequence);
            }
        }
        let last = if jumped { raw_state.unwrap_or(last) } else { last };
        if path.last() != Some(&last) {
            path.push(last);
        }
    }
    let state = if jumped { raw_state } else { state };
    let old_state = if state.is_some() {
        humanoid_state::observed(ctx, id)?
    } else {
        None
    };
    let old_speed = ctx
        .borrow()
        .nodes
        .get(id)
        .and_then(|n| n.local_overrides.get("__HumanoidRunningFeedback"))
        .and_then(Json::as_f64);
    let motion = feedback
        .get("motion")
        .map(|motion| {
            let root = motion
                .get("root_id")
                .and_then(Json::as_str)
                .ok_or_else(|| err("invalid physics motion feedback"))?;
            let velocity = motion
                .get("linear_velocity")
                .and_then(Json::as_array)
                .filter(|v| {
                    v.len() == 3
                        && v.iter().all(|n| {
                            n.as_f64()
                                .is_some_and(|x| x.is_finite() && x.abs() <= 1.0e6)
                        })
                })
                .ok_or_else(|| err("physics feedback velocity must be finite and bounded"))?;
            let primary = property(ctx, &character, "PrimaryPart")
                .ok()
                .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
            let valid = ctx.borrow().nodes.get(root).is_some_and(|n| {
                !n.destroyed
                    && n.parent.as_deref() == Some(character.as_str())
                    && (n.name == "HumanoidRootPart" || primary.as_deref() == Some(root))
            });
            // The simulation can still name a root the game has just removed or
            // destroyed (fallen below FallenPartsDestroyHeight, or a respawn the
            // VM applied first): its velocity has nowhere to go, like a Roblox
            // client's, and the rest of the observation still applies.
            if !is_basepart(ctx, root) || !valid {
                return Ok(None);
            }
            Ok::<_, mlua::Error>(Some((root, json!({"$vector3":velocity}))))
        })
        .transpose()?
        .flatten();
    let move_input = feedback.get("move_input").map(|value| {
        let input = humanoid_move_observation::decode(value)?;
        let sequence = feedback["move_sequence"].as_u64()
            .ok_or_else(|| err("movement input feedback requires its command sequence"))?;
        Ok::<_, mlua::Error>((input, sequence))
    }).transpose()?.filter(|(_, sequence)| {
        let previous = property(ctx, id, "__HumanoidMoveSequence").ok().and_then(|v| v.as_u64()).unwrap_or(0);
        *sequence >= previous
    });
    let mut move_to_finished = Vec::new();
    if let Some(events) = feedback.get("move_to_finished") {
        let events = events.as_array().filter(|rows| rows.len() <= 256)
            .ok_or_else(|| err("invalid MoveToFinished feedback"))?;
        let mut previous = 0;
        for event in events {
            let sequence = event["sequence"].as_u64().filter(|n| *n > previous)
                .ok_or_else(|| err("MoveToFinished feedback must be ordered"))?;
            let reached = event["reached"].as_bool()
                .ok_or_else(|| err("MoveToFinished feedback requires a boolean"))?;
            previous = sequence;
            move_to_finished.push((sequence, reached));
        }
    }
    Ok(Some(Observation {
        id,
        speed,
        old_speed,
        state,
        old_state,
        path,
        path_cursor,
        motion,
        move_input,
        move_to_finished,
    }))
}
fn commit(lua: &Lua, ctx: &WorldRef, o: &Observation<'_>) -> mlua::Result<()> {
    if let Some(speed) = o.speed {
        world::set_engine_property(ctx, o.id, "__HumanoidRunningFeedback", json!(speed), None)?;
    }
    if let Some(state) = o.state {
        world::set_engine_property(ctx, o.id, "__HumanoidStateFeedback", json!(state), None)?;
    }
    if let Some(cursor) = o.path_cursor {
        world::set_engine_property(ctx, o.id, "__HumanoidStateSequence", json!(cursor), None)?;
    }
    if let Some((root, velocity)) = &o.motion {
        if ctx.borrow().nodes.is_live(root) {
            world::set_engine_property(
                ctx,
                root,
                "AssemblyLinearVelocity",
                velocity.clone(),
                None,
            )?;
        }
    }
    if let Some((input, sequence)) = o.move_input { humanoid_move_observation::apply(lua, ctx, o.id, input, sequence)?; }
    // Roblox order: the state change (StateChanged, FreeFalling(false) ...)
    // first, then Running, so the Animate script ends on idle/walk after a
    // landing instead of re-entering its fall pose.
    // Every state change in order (StateChanged and NetworkHumanoidState each).
    let mut previous = o.old_state;
    let mut took_off = false;
    let mut entered_running = false;
    let path: &[i32] = if o.path.is_empty() { o.state.as_slice() } else { &o.path };
    for &state in path {
        if previous != Some(state) {
            took_off |= state == 3;
            entered_running = state == 8 && previous.is_some_and(|old| old != 13);
        }
        world::set_engine_property(ctx, o.id, "__HumanoidStateFeedback", json!(state), None)?;
        humanoid_state::emit(lua, ctx, o.id, previous, state)?;
        previous = Some(state);
    }
    // The jump consumes Jump: Roblox clears it when the humanoid takes off (a
    // script's `Jump = true` jumps once; the PlayerModule sets it again each
    // frame the key is held), and the client replicates the false as well.
    if took_off
        && property(ctx, o.id, "Jump").ok().and_then(|v| v.as_bool()) == Some(true)
    {
        world::set_property(lua, ctx, o.id, "Jump", json!(false))?;
        crate::rust_host::client_replication::jump(ctx, o.id, false);
    }
    // Jumping ends a sit (Roblox: the Seated state jumps out, Sit = false).
    if took_off {
        crate::rust_host::movement::end_sit(lua, ctx, o.id)?;
    }
    // Running fires when the speed changes and, like Roblox, whenever the
    // humanoid enters the Running state (landing at speed 0 after a jump),
    // which is what returns the Animate script from its fall pose.
    let entered_running = entered_running && o.state == Some(8);
    // A seated Humanoid does not run: its speed dropping to 0 as the seat
    // takes it fires no Running (which would turn the Animate script's sit
    // pose back to idle).
    let running_speed = o.speed.filter(|v| Some(*v) != o.old_speed).or_else(|| {
        entered_running.then(|| o.speed.or(o.old_speed).unwrap_or(0.0))
    }).filter(|_| o.state != Some(13));
    if let Some(speed) = running_speed {
        signals::fire(
            lua,
            ctx,
            o.id,
            "Running",
            MultiValue::from_vec(vec![Value::Number(speed)]),
        )?;
    }
    for &(sequence, reached) in &o.move_to_finished {
        let cursor = ctx.borrow().nodes.get(o.id)
            .and_then(|node| node.local_overrides.get("__HumanoidMoveToFeedback"))
            .and_then(Json::as_u64).unwrap_or(0);
        if sequence > cursor {
            world::set_engine_property(ctx, o.id, "__HumanoidMoveToFeedback", json!(sequence), None)?;
            humanoid_move_observation::end_move_to(ctx, o.id)?;
            signals::fire(lua, ctx, o.id, "MoveToFinished",
                MultiValue::from_vec(vec![Value::Boolean(reached)]))?;
        }
    }
    Ok(())
}
/// Applies only observations validated against the current local character.
/// Session-level pose application is a separate operation.
pub fn apply(lua: &Lua, ctx: &WorldRef, feedback: &Json) -> mlua::Result<()> {
    let Some(observation) = prepare(ctx, feedback)? else {
        return Ok(());
    };
    commit(lua, ctx, &observation)?;
    crate::rust_host::seats::local_feedback(lua, ctx, observation.id, feedback.get("seat_contacts"))?;
    if actors::has_live_vms(lua) {
        actors::for_each_actor(lua, |_, actor_lua, actor_world, _| {
            if actor_world.borrow().nodes.is_live(observation.id) {
                commit(actor_lua, actor_world, &observation)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}
