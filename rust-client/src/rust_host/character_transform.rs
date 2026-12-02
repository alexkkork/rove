//! Send an explicit local-root transform through the existing pivot command.
use super::*;

pub(super) fn prepare(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    frame: &CFrameValue,
) -> mlua::Result<Option<Json>> {
    let normalized = normalized_frame(frame);
    let target_frame = normalized.as_ref().unwrap_or(frame);
    let Some((player, character)) = character_velocity::binding(ctx, id) else {
        let Some(intent) = owned_part_transform::prepare(ctx, id, target_frame)? else {
            return Ok(None);
        };
        // A received part's pose supersedes the one queued before it (the
        // sender keeps only the latest per part), and a full queue drops it:
        // the local move stands and no script sees an error (a real client
        // never fails a CFrame write over its send queue).
        supersede_owned_part_pose(lua, ctx, id);
        return Ok(validate_intent_queue(lua, ctx).is_ok().then_some(intent));
    };
    prepare_bound(lua, ctx, id, target_frame, player, character).map(Some)
}

fn supersede_owned_part_pose(lua: &Lua, ctx: &WorldRef, id: &str) {
    if replaying_intents(lua) {
        return;
    }
    let mut world = ctx.borrow_mut();
    if let Some(rows) = world.effects.get_mut("movement_intents").and_then(Json::as_array_mut) {
        if let Some(index) = rows
            .iter()
            .rposition(|row| row["kind"] == "OwnedPartCFrame" && row["instance_id"] == id)
        {
            rows.remove(index);
        }
    }
}

pub(super) fn prepare_batch(
    lua: &Lua,
    ctx: &WorldRef,
    writes: &[world::PoseWrite],
) -> mlua::Result<Vec<Json>> {
    let mut intents = Vec::new();
    for write in writes {
        // Joint rebasing also writes C0/C1 offsets, which are not part poses.
        let Some(value) = write.fields.get("CFrame") else {
            continue;
        };
        let frame = cframe_from_json_lenient(value)?;
        if let Some(intent) = prepare(lua, ctx, &write.id, &frame)? {
            intents.push(intent);
        }
    }
    if !intents.is_empty() && !replaying_intents(lua) {
        let counter = lua
            .app_data_ref::<IntentSequence>()
            .ok_or_else(|| err("movement intent sequence is not installed"))?;
        let existing = ctx
            .borrow()
            .effects
            .get("movement_intents")
            .and_then(Json::as_array)
            .map_or(0, Vec::len);
        // Received parts' poses that don't fit are dropped, as above.
        let room = counter.1.get().saturating_sub(existing);
        if intents.len() > room {
            let mut owned_over = intents.len() - room;
            intents.retain(|intent| {
                if owned_over > 0 && intent["kind"] == "OwnedPartCFrame" {
                    owned_over -= 1;
                    return false;
                }
                true
            });
        }
        if existing.saturating_add(intents.len()) > counter.1.get()
            || counter.0.get().checked_add(intents.len() as u64).is_none()
        {
            return Err(err("local movement intent batch exceeds queue capacity"));
        }
    }
    Ok(intents)
}

fn normalized_frame(frame: &CFrameValue) -> Option<CFrameValue> {
    if !frame.rotation_known {
        return None;
    }
    // Roblox accepts any rotation here without an error (checked on a live
    // server): a scaled or degenerate one becomes the identity. A mirrored one
    // can't be sent as a physics quaternion, so its X axis is flipped back.
    let mut r = frame.rotation;
    if r.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let det = r[0] * (r[4] * r[8] - r[5] * r[7]) - r[1] * (r[3] * r[8] - r[5] * r[6])
        + r[2] * (r[3] * r[7] - r[4] * r[6]);
    if det < 0. {
        for row in 0..3 {
            r[row * 3] = -r[row * 3];
        }
    }
    let rot = orthonormalize_rotation(r).unwrap_or([1., 0., 0., 0., 1., 0., 0., 0., 1.]);
    Some(CFrameValue::new(frame.position, rot))
}

fn prepare_bound(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    frame: &CFrameValue,
    player: String,
    character: String,
) -> mlua::Result<Json> {
    if !frame.rotation_known
        || frame.position.iter().any(|v| !v.is_finite() || v.abs() >= 1e9)
        || !crate::physics_sender::validate_rotation(frame.rotation)
    {
        return Err(err(
            "character root transform requires a finite supported position and valid rotation",
        ));
    }
    validate_intent_queue(lua, ctx)?;
    Ok(json!({
        "kind": "PivotTo",
        "instance_id": character,
        "player_id": player,
        "root_id": id,
        "cframe": encode_frame(frame),
    }))
}
