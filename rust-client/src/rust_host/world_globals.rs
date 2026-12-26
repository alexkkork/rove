//! Root selection is stable across property-only receipts. Keep just its ID,
//! not a copied world or a strong reference that outlives the VM's world.
use super::{instance, World, WorldRef};
use mlua::{Lua, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::{Rc, Weak},
};

pub(in crate::rust_host) const SNAPSHOT_ROOT: &str = "__world_snapshot_datamodel__";

struct Root {
    owner: Weak<RefCell<World>>,
    id: Option<String>,
    sequence: u64,
    nodes: usize,
}
#[derive(Default)]
struct Roots(HashMap<usize, Root>);

/// Set once the shared Instance metatable has been locked (see refresh).
struct InstanceMetatableLocked;

// An Actor can receive a whole replacement snapshot without a create/remove
// journal. A live non-provisional root remains preferred across such merges.
pub(super) fn root_changed(lua: &Lua, ctx: &WorldRef) -> bool {
    let Some(roots) = lua.app_data_ref::<Roots>() else { return true };
    let Some(root) = roots.0.get(&(Rc::as_ptr(ctx) as usize)) else { return true };
    let world = ctx.borrow();
    match root.id.as_deref() {
        Some(id) if !world.nodes.is_live(id) || world.nodes.class_name(id) != Some("DataModel") => true,
        Some(SNAPSHOT_ROOT) => world.nodes.class_count(&["DataModel"]) > 1
            && world.nodes.live_class_ids("DataModel").len() > 1,
        None => !world.nodes.live_class_ids("DataModel").is_empty(),
        Some(_) => false,
    }
}

pub(in crate::rust_host) fn preferred_game(world: &World) -> Option<String> {
    if world.nodes.class_count(&["DataModel"]) <= 1 {
        return world.nodes.first_live_id_of_class("DataModel");
    }
    let ids = world.nodes.live_class_ids("DataModel");
    let mut real = ids.iter().copied().filter(|id| *id != SNAPSHOT_ROOT);
    let Some(first) = real.next() else {
        return ids.first().map(|id| (*id).to_owned());
    };
    if real.next().is_none() {
        return Some(first.to_owned());
    }
    world.node_order.iter()
        .find(|id| id.as_ref() != SNAPSHOT_ROOT && ids.contains(&id.as_ref()))
        .map(|id| id.to_string())
}

pub(super) fn refresh(
    lua: &Lua,
    ctx: &WorldRef,
    previous: Option<u64>,
    structural: bool,
) -> mlua::Result<Option<String>> {
    let key = Rc::as_ptr(ctx) as usize;
    let world = ctx.borrow();
    let cached = lua.app_data_ref::<Roots>().and_then(|roots| {
        let root = roots.0.get(&key)?;
        if structural
            || previous != Some(root.sequence)
            || root.nodes != world.nodes.len()
            || !root
                .owner
                .upgrade()
                .is_some_and(|owner| Rc::ptr_eq(&owner, ctx))
        {
            return None;
        }
        if root.id.as_ref().is_some_and(|id| {
            !world.nodes.is_live(id) || world.nodes.class_name(id) != Some("DataModel")
        }) {
            return None;
        }
        Some(root.id.clone())
    });
    // The real DataModel stays the answer while it is live: finding it again by
    // scanning every instance after each received batch was a full scan per batch.
    let still_game = |id: &str| {
        id != SNAPSHOT_ROOT
            && world.nodes.class_name(id) == Some("DataModel")
            && world.nodes.is_live(id)
    };
    let cached = cached.or_else(|| {
        let roots = lua.app_data_ref::<Roots>()?;
        let root = roots.0.get(&key)?;
        let same_owner = root.owner.upgrade().is_some_and(|owner| Rc::ptr_eq(&owner, ctx));
        let id = root.id.as_deref().filter(|id| same_owner && still_game(id))?;
        Some(Some(id.to_owned()))
    });
    let game = cached.unwrap_or_else(|| preferred_game(&world));
    let workspace = world.services.get("Workspace").cloned();
    let root = Root {
        owner: Rc::downgrade(ctx),
        id: game.clone(),
        sequence: world.sequence,
        nodes: world.nodes.len(),
    };
    drop(world);
    if lua.app_data_ref::<Roots>().is_none() {
        lua.set_app_data(Roots::default());
    }
    {
        let mut roots = lua.app_data_mut::<Roots>().unwrap();
        roots.0.retain(|_, root| root.owner.strong_count() > 0);
        roots.0.insert(key, root);
    }
    let globals = lua.globals();
    let game_value = match &game {
        Some(id) => instance(lua, ctx, id)?,
        None => Value::Nil,
    };
    // Once a real DataModel exists, lock the shared Instance metatable so
    // getmetatable(game) matches Roblox. Runs once: every Instance handle
    // shares the metatable, and the DataModel can arrive after install.
    if matches!(game_value, Value::UserData(_)) && lua.app_data_ref::<InstanceMetatableLocked>().is_none() {
        super::lock_instance_metatable(lua, &game_value)?;
        lua.set_app_data(InstanceMetatableLocked);
    }
    let workspace_value = match workspace {
        Some(id) => instance(lua, ctx, &id)?,
        None => Value::Nil,
    };
    // Roblox's deprecated spellings Game and Workspace are the same objects,
    // and follow them when the DataModel or Workspace arrives late (the
    // engine table reads all four through its __index until scripts start).
    globals.set("Game", game_value.clone())?;
    globals.set("game", game_value)?;
    globals.set("Workspace", workspace_value.clone())?;
    globals.set("workspace", workspace_value)?;
    Ok(game)
}
