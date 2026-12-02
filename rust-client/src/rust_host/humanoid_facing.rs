//! Hand the local Humanoid's facing settings to the character predictor, which turns
//! the root like a Roblox Humanoid (see `prediction_facing.rs`).
use super::*;

/// What can change in the facing context on a write.
#[derive(Clone, Copy, Default)]
pub(crate) struct Override {
    pub auto_rotate: Option<bool>,
    pub sit: Option<bool>,
    pub platform_stand: Option<bool>,
    pub camera_relative: Option<bool>,
}

/// `(player, character)` when `humanoid` belongs to the local player's Character.
fn local_target(ctx: &WorldRef, humanoid: &str) -> Option<(String, String)> {
    let player = ctx.borrow().snapshot["local_player"].as_str().map(str::to_owned)?;
    let character = property(ctx, &player, "Character").ok()?["$ref"].as_str()?.to_owned();
    (world::is_a(ctx, humanoid, "Humanoid")
        && ctx.borrow().nodes.parent(humanoid).flatten().as_deref() == Some(&character))
        .then_some((player, character))
}

/// The Humanoid a Humanoid or Player `Move` receiver steers.
pub(super) fn move_humanoid(ctx: &WorldRef, receiver: &str) -> Option<String> {
    if world::is_a(ctx, receiver, "Humanoid") {
        return Some(receiver.to_owned());
    }
    let character = property(ctx, receiver, "Character").ok()?["$ref"].as_str()?.to_owned();
    world::children(ctx, &character).into_iter().find(|id| world::is_a(ctx, id, "Humanoid"))
}

fn flag(ctx: &WorldRef, id: &str, key: &str, default: bool) -> bool {
    property(ctx, id, key).ok().and_then(|v| v.as_bool()).unwrap_or(default)
}

fn camera_relative(ctx: &WorldRef) -> bool {
    let settings = ctx.borrow().services.get("UserGameSettings").cloned();
    let Some(settings) = settings else { return false };
    let value = ctx.borrow().nodes.get(&settings).and_then(|node| {
        node.local_overrides.get("RotationType").or_else(|| node.properties.get("RotationType")).cloned()
    });
    value.is_some_and(|v| {
        let body = v.get("$enum").unwrap_or(&v);
        body.get("value").and_then(Json::as_u64) == Some(1) || body.get("name").and_then(Json::as_str) == Some("CameraRelative")
    })
}

fn camera_rotation(ctx: &WorldRef) -> Option<Json> {
    let workspace = ctx.borrow().services.get("Workspace").cloned()?;
    let camera = property(ctx, &workspace, "CurrentCamera").ok()?["$ref"].as_str()?.to_owned();
    let frame = property(ctx, &camera, "CFrame").ok()?;
    let rotation = frame.get("$cframe").unwrap_or(&frame).get("rotation")?.clone();
    rotation.as_array().is_some_and(|v| v.len() == 9).then_some(rotation)
}

/// AutoRotate, Sit, PlatformStand, the VM's Humanoid state and, under RotationType
/// CameraRelative, the camera rotation the root should face.
pub(super) fn context(ctx: &WorldRef, humanoid: &str, change: Override) -> Json {
    let state = super::super::humanoid_state::observed(ctx, humanoid).ok().flatten();
    let camera = change
        .camera_relative
        .unwrap_or_else(|| camera_relative(ctx))
        .then(|| camera_rotation(ctx))
        .flatten();
    json!({
        "humanoid_id": humanoid,
        "auto_rotate": change.auto_rotate.unwrap_or_else(|| flag(ctx, humanoid, "AutoRotate", true)),
        "sit": change.sit.unwrap_or_else(|| flag(ctx, humanoid, "Sit", false)),
        "platform_stand": change.platform_stand.unwrap_or_else(|| flag(ctx, humanoid, "PlatformStand", false)),
        "state": state,
        "camera": camera,
    })
}

/// Queue the local Humanoid's new facing context. A full queue is not an error for the
/// property write: the next `Move` carries the context again.
pub(super) fn queue(lua: &Lua, ctx: &WorldRef, humanoid: &str, change: Override) -> mlua::Result<()> {
    let Some((player, character)) = local_target(ctx, humanoid) else { return Ok(()) };
    if validate_intent_queue(lua, ctx).is_err() {
        return Ok(());
    }
    let facing = context(ctx, humanoid, change);
    queue_intent(lua, ctx, json!({
        "kind":"Facing","instance_id":humanoid,"player_id":player,"character_id":character,"facing":facing
    }))
}

/// Queue for the local character's Humanoid, if there is one (camera settings writes).
pub(crate) fn queue_local(lua: &Lua, ctx: &WorldRef, change: Override) -> mlua::Result<()> {
    let Some(player) = ctx.borrow().snapshot["local_player"].as_str().map(str::to_owned) else { return Ok(()) };
    match move_humanoid(ctx, &player) {
        Some(humanoid) => queue(lua, ctx, &humanoid, change),
        None => Ok(()),
    }
}

/// `Humanoid.AutoRotate` writes: the generic path stores the value and fires Changed.
pub(super) fn set_auto_rotate(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    if let Value::Boolean(value) = value {
        if world::is_a(ctx, id, "Humanoid") {
            queue(lua, ctx, id, Override { auto_rotate: Some(value), ..Override::default() })?;
        }
    }
    Ok(false)
}
