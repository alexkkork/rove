//! Validate a complete feedback observation before changing values or firing events.
use super::*;
use crate::rust_host::{actors, humanoid_state, signals};
pub(crate) struct Observation<'a> {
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
pub(crate) enum Prepared<'a> {
    Empty,
    Stale,
    Ready(Observation<'a>),
}

pub(crate) fn prepare<'a>(ctx: &WorldRef, feedback: &'a Json) -> mlua::Result<Prepared<'a>> {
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
        return Ok(Prepared::Empty);
    };
    let speed = feedback
        .get("running_speed")
        .map(|value| {
            value
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.)
                .ok_or_else(|| err("physics feedback running_speed must be finite and nonnegative"))
        })
        .transpose()?;
    let raw_state = feedback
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
    let mut raw_transitions = Vec::new();
    if let (Some(rows), Some(_)) = (feedback.get("state_transitions"), raw_state) {
        let rows = rows
            .as_array()
            .filter(|rows| rows.len() <= 64)
            .ok_or_else(|| err("invalid physics state transitions"))?;
        let mut previous = 0;
        for row in rows {
            let sequence = row[0]
                .as_u64()
                .filter(|n| *n > previous)
                .ok_or_else(|| err("physics state transitions must be ordered"))?;
            let value = humanoid_state::decode(&row[1])?;
            previous = sequence;
            raw_transitions.push((sequence, value));
        }
    }
    let raw_motion = feedback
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
            Ok::<_, mlua::Error>((root, json!({"$vector3": velocity})))
        })
        .transpose()?;
    let raw_move_input = feedback
        .get("move_input")
        .map(|value| {
            let input = humanoid_move_observation::decode(value)?;
            let sequence = feedback["move_sequence"]
                .as_u64()
                .ok_or_else(|| err("movement input feedback requires its command sequence"))?;
            Ok::<_, mlua::Error>((input, sequence))
        })
        .transpose()?;
    let mut move_to_finished = Vec::new();
    if let Some(events) = feedback.get("move_to_finished") {
        let events = events
            .as_array()
            .filter(|rows| rows.len() <= 256)
            .ok_or_else(|| err("invalid MoveToFinished feedback"))?;
        let mut previous = 0;
        for event in events {
            let sequence = event["sequence"]
                .as_u64()
                .filter(|n| *n > previous)
                .ok_or_else(|| err("MoveToFinished feedback must be ordered"))?;
            let reached = event["reached"]
                .as_bool()
                .ok_or_else(|| err("MoveToFinished feedback requires a boolean"))?;
            previous = sequence;
            move_to_finished.push((sequence, reached));
        }
    }

    let Some(local_player) = ctx
        .borrow()
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .map(str::to_owned)
    else {
        return Ok(Prepared::Stale);
    };
    let Some(character) = property(ctx, &local_player, "Character")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
    else {
        return Ok(Prepared::Stale);
    };
    if !ctx.borrow().nodes.is_live(&character) {
        return Ok(Prepared::Stale);
    }
    if !ctx.borrow().nodes.is_live(id) {
        return Ok(Prepared::Stale);
    }
    if class(ctx, id)? != "Humanoid" {
        return Err(err("physics feedback Humanoid target is not a Humanoid"));
    }
    if !is_descendant_by_parent(ctx, id, &character) {
        return Ok(Prepared::Stale);
    }
    let motion = match raw_motion {
        Some((root, velocity)) => {
            if !ctx.borrow().nodes.is_live(root) {
                return Ok(Prepared::Stale);
            }
            if !is_basepart(ctx, root) {
                return Err(err("physics motion feedback root is not a BasePart"));
            }
            let primary = property(ctx, &character, "PrimaryPart")
                .ok()
                .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned));
            let char_root = character_velocity::character_root_of_model(ctx, &character);
            let is_named_root =
                ctx.borrow().nodes.header_name(root).as_deref() == Some("HumanoidRootPart");
            let valid = is_descendant_by_parent(ctx, root, &character)
                && (is_named_root
                    || primary.as_deref() == Some(root)
                    || char_root.as_deref() == Some(root));
            if !valid {
                return Ok(Prepared::Stale);
            }
            Some((root, velocity))
        }
        None => None,
    };

    // A seated humanoid stays Seated while the simulation reports it standing
    // or falling in place (Humanoid.Sit is the client's own state).
    let seated = property(ctx, id, "Sit").ok().and_then(|v| v.as_bool()).unwrap_or(false);
    let seat = |state: i32| if seated && matches!(state, 5 | 7 | 8) { 13 } else { state };
    let state = raw_state.map(seat);
    // The simulation's numbered state changes since the last applied one, so a
    // short state (Jumping, Landed) is not lost when feedback frames coalesce.
    let mut path = Vec::new();
    let mut path_cursor = None;
    if let (Some(_), Some(last)) = (feedback.get("state_transitions"), state) {
        let cursor = ctx.borrow().nodes.get(id)
            .and_then(|n| n.local_overrides.get("__HumanoidStateSequence"))
            .and_then(Json::as_u64).unwrap_or(0);
        for (sequence, value) in raw_transitions {
            if sequence > cursor {
                path.push(seat(value));
                path_cursor = Some(sequence);
            }
        }
        if path.last() != Some(&last) {
            path.push(last);
        }
    }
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
    let move_input = raw_move_input.filter(|(_, sequence)| {
        let previous = property(ctx, id, "__HumanoidMoveSequence").ok().and_then(|v| v.as_u64()).unwrap_or(0);
        *sequence >= previous
    });
    Ok(Prepared::Ready(Observation {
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
    // Running fires when the speed changes and, like Roblox, whenever the
    // humanoid enters the Running state (landing at speed 0 after a jump),
    // which is what returns the Animate script from its fall pose.
    let entered_running = entered_running && o.state == Some(8);
    let running_speed = o.speed.filter(|v| Some(*v) != o.old_speed).or_else(|| {
        entered_running.then(|| o.speed.or(o.old_speed).unwrap_or(0.0))
    });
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
pub(crate) fn commit_prepared(
    lua: &Lua,
    ctx: &WorldRef,
    prepared: Prepared<'_>,
) -> mlua::Result<&'static str> {
    let observation = match prepared {
        Prepared::Empty => return Ok("empty"),
        Prepared::Stale => return Ok("stale_character"),
        Prepared::Ready(observation) => observation,
    };
    commit(lua, ctx, &observation)?;
    if actors::has_live_vms(lua) {
        actors::for_each_actor(lua, |_, actor_lua, actor_world, _| {
            if actor_world.borrow().nodes.is_live(observation.id) {
                commit(actor_lua, actor_world, &observation)?;
            }
            Ok(())
        })?;
    }
    Ok("applied")
}

/// Applies only observations validated against the current local character,
/// returning `"applied"`, `"empty"`, or `"stale_character"` (non-fatal mid-respawn mismatch).
pub fn apply_status(lua: &Lua, ctx: &WorldRef, feedback: &Json) -> mlua::Result<&'static str> {
    let prepared = prepare(ctx, feedback)?;
    commit_prepared(lua, ctx, prepared)
}

/// Applies only observations validated against the current local character.
/// Session-level pose application is a separate operation.
pub fn apply(lua: &Lua, ctx: &WorldRef, feedback: &Json) -> mlua::Result<()> {
    apply_status(lua, ctx, feedback).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_with_nodes(nodes: Json) -> (Lua, WorldRef) {
        let lua = Lua::new();
        let world = std::rc::Rc::new(std::cell::RefCell::new(
            world::World::from_snapshot(
                &json!({
                    "version": 1, "sequence": 0, "local_player": "player",
                    "services": {"Workspace": "ws", "Players": "players"},
                    "nodes": nodes
                }),
                None,
            )
            .unwrap(),
        ));
        let sched = std::rc::Rc::new(std::cell::RefCell::new(
            crate::rust_host::scheduler::Scheduler::new(),
        ));
        crate::rust_host::scheduler::install(&lua, &sched).unwrap();
        signals::install(&lua, &world).unwrap();
        world::install(&lua, &world).unwrap();
        crate::rust_host::numeric::install(&lua).unwrap();
        crate::rust_host::enums::install(&lua).unwrap();
        crate::rust_host::cframe::install(&lua).unwrap();
        crate::rust_host::movement::install(&lua, &world).unwrap();
        (lua, world)
    }

    #[test]
    fn stale_humanoid_and_root_are_non_fatal_while_malformed_payloads_still_error() {
        let (lua, world) = runtime_with_nodes(json!([
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "players", "class_name": "Players", "name": "Players", "parent": "game"},
            {"id": "player", "class_name": "Player", "name": "LocalPlayer", "parent": "players",
             "properties": {"Character": {"$ref": "char"}}},
            {"id": "char", "class_name": "Model", "name": "Character", "parent": "ws"},
            {"id": "hum", "class_name": "Humanoid", "name": "Humanoid", "parent": "char",
             "properties": {"WalkSpeed": 16.0}},
            {"id": "torso", "class_name": "Part", "name": "Torso", "parent": "char"},
            {"id": "foreign", "class_name": "Part", "name": "Foreign", "parent": "ws"}
        ]));

        let r6_feedback = json!({
            "humanoid_id": "hum",
            "running_speed": 10.0,
            "motion": {"root_id": "torso", "linear_velocity": [3.0, 0.0, 0.0]}
        });
        assert_eq!(apply_status(&lua, &world, &r6_feedback).unwrap(), "applied");
        assert_eq!(
            world::get_property(&world, "torso", "AssemblyLinearVelocity").unwrap(),
            json!({"$vector3": [3.0, 0.0, 0.0]})
        );

        let foreign_root = json!({
            "humanoid_id": "hum",
            "running_speed": 10.0,
            "motion": {"root_id": "foreign", "linear_velocity": [1.0, 0.0, 0.0]}
        });
        assert_eq!(apply_status(&lua, &world, &foreign_root).unwrap(), "stale_character");

        world.borrow_mut().nodes.get_mut("char").unwrap().destroyed = true;
        assert_eq!(apply_status(&lua, &world, &r6_feedback).unwrap(), "stale_character");
        world.borrow_mut().nodes.get_mut("char").unwrap().destroyed = false;

        world.borrow_mut().nodes.get_mut("hum").unwrap().destroyed = true;
        assert_eq!(apply_status(&lua, &world, &r6_feedback).unwrap(), "stale_character");

        assert!(apply_status(&lua, &world, &json!("not-an-object")).is_err());
        assert!(apply_status(&lua, &world, &json!({"running_speed": 5.0})).is_err());
        assert!(apply_status(
            &lua,
            &world,
            &json!({"humanoid_id": "hum", "running_speed": -1.0})
        )
        .is_err());
        assert!(apply_status(
            &lua,
            &world,
            &json!({"humanoid_id": "hum", "state": {"name": "Jumping", "value": 8}})
        )
        .is_err());
        assert!(apply_status(
            &lua,
            &world,
            &json!({"humanoid_id": "hum", "motion": {"root_id": "torso", "linear_velocity": [2.0e6, 0.0, 0.0]}})
        )
        .is_err());
    }

    #[test]
    fn live_wrong_class_targets_error_and_stale_root_part_falls_back_to_r6_torso() {
        let (lua, world) = runtime_with_nodes(json!([
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "players", "class_name": "Players", "name": "Players", "parent": "game"},
            {"id": "player", "class_name": "Player", "name": "LocalPlayer", "parent": "players",
             "properties": {"Character": {"$ref": "char"}}},
            {"id": "char", "class_name": "Model", "name": "Character", "parent": "ws",
             "properties": {"PrimaryPart": {"$ref": "dead_hrp"}}},
            {"id": "hum", "class_name": "Humanoid", "name": "Humanoid", "parent": "char",
             "properties": {"WalkSpeed": 16.0, "RootPart": {"$ref": "dead_hrp"}}},
            {"id": "dead_hrp", "class_name": "Part", "name": "HumanoidRootPart", "parent": "char"},
            {"id": "torso", "class_name": "Part", "name": "Torso", "parent": "char"}
        ]));

        assert!(apply_status(
            &lua,
            &world,
            &json!({"humanoid_id": "ws", "running_speed": 4.0})
        )
        .is_err());
        assert!(apply_status(
            &lua,
            &world,
            &json!({
                "humanoid_id": "hum",
                "motion": {"root_id": "ws", "linear_velocity": [1.0, 0.0, 0.0]}
            })
        )
        .is_err());

        world.borrow_mut().nodes.get_mut("dead_hrp").unwrap().destroyed = true;
        assert_eq!(
            character_velocity::character_root_of_model(&world, "char").as_deref(),
            Some("torso")
        );
        let fallback_feedback = json!({
            "humanoid_id": "hum",
            "running_speed": 8.0,
            "motion": {"root_id": "torso", "linear_velocity": [2.0, 0.0, 0.0]}
        });
        assert_eq!(apply_status(&lua, &world, &fallback_feedback).unwrap(), "applied");
        assert_eq!(
            world::get_property(&world, "torso", "AssemblyLinearVelocity").unwrap(),
            json!({"$vector3": [2.0, 0.0, 0.0]})
        );
    }
}
