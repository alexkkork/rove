//! Native `live_explore_<verb>` requests (see live.rs): the explorer's reads of
//! the world. Owned by the explorer build (features wave C); this is the
//! scaffold's stub.
use super::world::WorldRef;
use mlua::Lua;
use serde_json::Value as Json;

pub fn request(lua: &Lua, world: &WorldRef, verb: &str, command: &Json) -> Result<Json, String> {
    let _ = (lua, world, command);
    Err(format!("unsupported live request: explore_{verb}"))
}
