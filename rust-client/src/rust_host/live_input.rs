//! Native `live_input_<verb>` requests (see live.rs). Owned by the world-input
//! build (features wave A); this is the scaffold's stub.
use super::world::WorldRef;
use mlua::Lua;
use serde_json::Value as Json;

pub fn request(lua: &Lua, world: &WorldRef, verb: &str, command: &Json) -> Result<Json, String> {
    let _ = (lua, world, command);
    Err(format!("unsupported live request: input_{verb}"))
}
