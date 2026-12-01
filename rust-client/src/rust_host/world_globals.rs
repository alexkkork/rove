//! Root selection is stable across property-only receipts. Keep just its ID,
//! not a copied world or a strong reference that outlives the VM's world.
use super::{instance, World, WorldRef};
use mlua::{Lua, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::{Rc, Weak},
};

struct Root {
    owner: Weak<RefCell<World>>,
    id: Option<String>,
    sequence: u64,
    nodes: usize,
}
#[derive(Default)]
struct Roots(HashMap<usize, Root>);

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
            world
                .nodes
                .get(id)
                .is_none_or(|n| n.destroyed || n.class_name != "DataModel")
        }) {
            return None;
        }
        Some(root.id.clone())
    });
    // The real DataModel stays the answer while it is live: finding it again by
    // scanning every instance after each received batch was a full scan per batch.
    let still_game = |id: &str| {
        id != "__world_snapshot_datamodel__"
            && world.nodes.class_name(id) == Some("DataModel")
            && world.nodes.get(id).is_some_and(|n| !n.destroyed)
    };
    let cached = cached.or_else(|| {
        let roots = lua.app_data_ref::<Roots>()?;
        let root = roots.0.get(&key)?;
        let same_owner = root.owner.upgrade().is_some_and(|owner| Rc::ptr_eq(&owner, ctx));
        let id = root.id.as_deref().filter(|id| same_owner && still_game(id))?;
        Some(Some(id.to_owned()))
    });
    let game = cached.unwrap_or_else(|| {
        // The node map keeps the DataModel ids current; prefer a real one over the
        // snapshot root, then the earliest received.
        let mut ids = world.nodes.class_ids_unordered(&["DataModel"]);
        ids.retain(|id| world.nodes.is_live(id));
        let (real, snapshot): (Vec<String>, Vec<String>) =
            ids.into_iter().partition(|id| id.as_str() != "__world_snapshot_datamodel__");
        match real.len() {
            0 => snapshot.into_iter().next(),
            1 => real.into_iter().next(),
            // Rare: several real DataModels; keep the earliest received, as before.
            _ => world
                .node_order
                .iter()
                .find(|id| real.iter().any(|real| real.as_str() == id.as_ref()))
                .map(|id| id.to_string()),
        }
    });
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
    globals.set(
        "game",
        match &game {
            Some(id) => instance(lua, ctx, id)?,
            None => Value::Nil,
        },
    )?;
    globals.set(
        "workspace",
        match workspace {
            Some(id) => instance(lua, ctx, &id)?,
            None => Value::Nil,
        },
    )?;
    Ok(game)
}
