//! Native requests of the app's live control (rust-client live_ops, features
//! wave A): `{"op":"live_<group>_<verb>", ...}` through `Runtime::call`.
//! They read or change the world directly, without a script step; a group
//! that needs scripts to react (input, chat sends) uses the ordinary
//! `update`/`execute` operations instead, which run the frame's scripts.
use super::world::WorldRef;
use mlua::Lua;
use serde_json::Value as Json;

pub fn request(lua: &Lua, world: &WorldRef, name: &str, command: &Json) -> Result<Json, String> {
    if let Some(verb) = name.strip_prefix("world_") {
        return super::live_world::request(lua, world, verb, command);
    }
    if let Some(verb) = name.strip_prefix("input_") {
        return super::live_input::request(lua, world, verb, command);
    }
    if let Some(verb) = name.strip_prefix("chat_") {
        return super::live_chat::request(lua, world, verb, command);
    }
    // Features wave C: the explorer (C1) and the 3D view's scene stream (C2).
    if let Some(verb) = name.strip_prefix("explore_") {
        return super::live_explore::request(lua, world, verb, command);
    }
    if let Some(verb) = name.strip_prefix("scene_") {
        return super::live_scene::request(lua, world, verb, command);
    }
    Err(format!("unsupported live request: {name}"))
}
