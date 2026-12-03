//! Provides actual normalized bytecode for the asynchronous local decompiler.
//! The generated source is returned as text and never executed implicitly.

use super::world::WorldRef;
use mlua::{Lua, Value};
use std::rc::Rc;

fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

pub(super) fn install(lua: &Lua, world: &WorldRef) -> mlua::Result<()> {
    let prefetch_world = Rc::downgrade(world);
    let world = Rc::downgrade(world);
    let globals = lua.globals();

    let script_bytecode = lua.create_function(move |lua, value: Value| {
        let world = world
            .upgrade()
            .ok_or_else(|| error("runtime world is unavailable"))?;
        let bytes = super::script_bytes::bytes(lua, &world, value, true)?;
        lua.create_string(bytes)
    })?;
    super::closures::mark_executor_closure(lua, &script_bytecode)?;
    globals.set("__rove_script_bytecode", script_bytecode)?;

    // Source already decompiled for this bytecode, or nil. Never waits.
    let decompile_cached = lua.create_function(|lua, bytecode: mlua::LuaString| {
        match crate::decompiler::cached_source(&bytecode.as_bytes()) {
            Some(source) => Ok(Value::String(lua.create_string(source)?)),
            None => Ok(Value::Nil),
        }
    })?;
    super::closures::mark_executor_closure(lua, &decompile_cached)?;
    globals.set("__rove_decompile_cached", decompile_cached)?;

    // Start decompiling these scripts on background threads; returns how many were queued.
    // A script whose bytecode cannot be read is skipped.
    let decompile_prefetch = lua.create_function(move |lua, scripts: mlua::Table| {
        let world = prefetch_world
            .upgrade()
            .ok_or_else(|| error("runtime world is unavailable"))?;
        let mut bytecodes = Vec::new();
        for script in scripts.sequence_values::<Value>() {
            if let Ok(bytes) = super::script_bytes::bytes(lua, &world, script?, true) {
                bytecodes.push(bytes.to_vec());
            }
        }
        Ok(crate::decompiler::prefetch(bytecodes))
    })?;
    super::closures::mark_executor_closure(lua, &decompile_prefetch)?;
    globals.set("__rove_decompile_prefetch", decompile_prefetch)?;
    Ok(())
}
