//! Ordered hierarchy notifications planned from headers before a transaction.
use super::{
    signals,
    world::{self, World, WorldRef},
};
use mlua::{Lua, MultiValue, Value};
use serde_json::Value as Json;
use std::collections::{HashMap, HashSet};

const NAMES: &[&str] = &[
    "ChildAdded",
    "ChildRemoved",
    "DescendantAdded",
    "DescendantRemoving",
    "AncestryChanged",
    "Destroying",
];
type Observed = HashMap<String, HashSet<String>>;
fn listens(observed: &Observed, event: &str, id: &str) -> bool {
    observed.get(event).is_some_and(|ids| ids.contains(id))
}
#[derive(Default)]
pub(super) struct Receipt(HashMap<usize, Vec<Change>>);
impl Receipt {
    pub(super) fn publish(
        &mut self,
        lua: &Lua,
        ctx: &WorldRef,
        index: usize,
    ) -> mlua::Result<Vec<String>> {
        let mut destroyed = Vec::new();
        for change in self.0.remove(&index).unwrap_or_default() {
            change.publish(lua, ctx)?;
            if change.destroy {
                destroyed.push(change.id);
            }
        }
        Ok(destroyed)
    }
}
struct Change {
    id: String,
    old: Option<String>,
    new: Option<String>,
    removed_from: Vec<String>,
    added_to: Vec<String>,
    descendants: Vec<String>,
    ancestry: Vec<String>,
    child_removed: bool,
    child_added: bool,
    destroy: bool,
    destroying: bool,
}
fn fire(
    lua: &Lua,
    ctx: &WorldRef,
    source: &str,
    event: &str,
    ids: &[Option<&str>],
) -> mlua::Result<()> {
    // Most of these events have no listener: don't make Instance handles for
    // arguments nothing will receive (every descendant times every ancestor).
    if !signals::has_receivers(lua, ctx, source, event)? {
        return Ok(());
    }
    let mut args = MultiValue::new();
    for id in ids {
        args.push_back(match id {
            Some(id) => world::instance(lua, ctx, id)?,
            None => Value::Nil,
        });
    }
    signals::fire(lua, ctx, source, event, args)?;
    Ok(())
}
impl Change {
    fn publish(&self, lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
        if self.destroying {
            fire(lua, ctx, &self.id, "Destroying", &[])?;
        }
        if self.old == self.new {
            return Ok(());
        }
        for id in &self.descendants {
            for ancestor in &self.removed_from {
                fire(lua, ctx, ancestor, "DescendantRemoving", &[Some(id)])?;
            }
        }
        if self.child_removed {
            fire(
                lua,
                ctx,
                self.old.as_deref().unwrap(),
                "ChildRemoved",
                &[Some(&self.id)],
            )?;
        }
        // Roblox (checked on a server): DescendantAdded, then ChildAdded,
        // then AncestryChanged, then the Parent property change.
        for id in &self.descendants {
            for ancestor in &self.added_to {
                fire(lua, ctx, ancestor, "DescendantAdded", &[Some(id)])?;
            }
        }
        if self.child_added {
            fire(
                lua,
                ctx,
                self.new.as_deref().unwrap(),
                "ChildAdded",
                &[Some(&self.id)],
            )?;
        }
        for receiver in &self.ancestry {
            fire(
                lua,
                ctx,
                receiver,
                "AncestryChanged",
                &[Some(&self.id), self.new.as_deref()],
            )?;
        }
        world::emit_property_changed_direct(lua, ctx, &self.id, "Parent")?;
        Ok(())
    }
}
struct Graph<'a> {
    world: &'a World,
    parents: HashMap<String, Option<String>>,
    changed: Vec<String>,
    created: HashSet<String>,
    dead: HashSet<String>,
}
impl<'a> Graph<'a> {
    fn new(world: &'a World) -> Self {
        Self {
            world,
            parents: HashMap::new(),
            changed: Vec::new(),
            created: HashSet::new(),
            dead: HashSet::new(),
        }
    }
    fn live(&self, id: &str) -> bool {
        !self.dead.contains(id) && (self.created.contains(id) || self.world.nodes.is_live(id))
    }
    fn parent(&self, id: &str) -> Option<String> {
        self.parents
            .get(id)
            .cloned()
            .unwrap_or_else(|| self.world.nodes.parent(id).flatten())
    }
    fn set_parent(&mut self, id: &str, parent: Option<String>) {
        if !self.parents.contains_key(id) {
            self.changed.push(id.to_owned());
        }
        self.parents.insert(id.to_owned(), parent);
    }
    fn ancestors(&self, start: Option<String>) -> Vec<String> {
        let mut current = start;
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        while let Some(id) = current {
            if !seen.insert(id.clone())
                || (!self.created.contains(&id) && self.world.nodes.class_name(&id).is_none())
            {
                break;
            }
            current = self.parent(&id);
            result.push(id);
        }
        result
    }
    fn under(&self, id: &str, root: &str) -> bool {
        self.under_memo(id, root, &mut HashMap::new())
    }
    /// `under`, sharing walks between calls: `memo` holds, for instances already passed,
    /// whether `root` is on their ancestor chain (themselves included). The stop rules are
    /// `ancestors`'s: an instance that does not exist, or a cycle, ends the chain.
    fn under_memo(&self, id: &str, root: &str, memo: &mut HashMap<String, bool>) -> bool {
        if id == root {
            return true;
        }
        let mut path: Vec<String> = Vec::new();
        let mut current = self.parent(id);
        let mut answer = false;
        while let Some(node) = current {
            if !self.created.contains(&node) && self.world.nodes.class_name(&node).is_none() {
                break;
            }
            if node == root {
                answer = true;
                break;
            }
            if let Some(&known) = memo.get(&node) {
                answer = known;
                break;
            }
            // A cycle that never reaches `root` ends here (`ancestors` stops on a repeat).
            if path.len() > 4096 && path.contains(&node) {
                break;
            }
            current = self.parent(&node);
            path.push(node);
        }
        for node in path {
            memo.insert(node, answer);
        }
        answer
    }
    fn subtree(&mut self, root: &str) -> mlua::Result<Vec<String>> {
        self.walk(root, false)
    }
    /// Children before their parent, siblings in order (a post-order walk).
    fn post_order(&mut self, root: &str) -> mlua::Result<Vec<String>> {
        let mut order = self.walk(root, true)?;
        order.reverse();
        Ok(order)
    }
    fn walk(&mut self, root: &str, last_child_first: bool) -> mlua::Result<Vec<String>> {
        self.walk_within(root, last_child_first, 100_000)?.ok_or_else(|| {
            mlua::Error::RuntimeError("hierarchy subtree limit exceeded".into())
        })
    }
    /// `walk`, or None once it passes `limit` instances.
    fn walk_within(
        &mut self,
        root: &str,
        last_child_first: bool,
        limit: usize,
    ) -> mlua::Result<Option<Vec<String>>> {
        let mut pending = vec![root.to_owned()];
        let mut selected = Vec::new();
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            if !self.live(&id) || !seen.insert(id.clone()) {
                continue;
            }
            // Same receipt-ordered live children as grouping the whole world
            // by `live_parent`, but answered by the node map's child index
            // instead of being rebuilt for every Destroy/reparent.
            let mut children = self
                .world
                .live_children(&id)
                .into_iter()
                .filter(|child| {
                    self.live(child) && self.parent(child).as_deref() == Some(id.as_str())
                })
                .collect::<Vec<_>>();
            for child in &self.changed {
                if self.live(child)
                    && self.parent(child).as_deref() == Some(id.as_str())
                    && !children.contains(child)
                {
                    children.push(child.clone());
                }
            }
            if last_child_first {
                pending.extend(children);
            } else {
                pending.extend(children.into_iter().rev());
            }
            selected.push(id);
            if selected.len() > limit {
                return Ok(None);
            }
        }
        Ok(Some(selected))
    }
    fn move_node(
        &mut self,
        observed: &Observed,
        id: &str,
        new: Option<String>,
        destroy: bool,
    ) -> mlua::Result<Option<Change>> {
        if !self.live(id) {
            return Ok(None);
        }
        let old = self.parent(id);
        if old == new && !destroy {
            return Ok(None);
        }
        let old_chain = self.ancestors(old.clone());
        let new_chain = self.ancestors(new.clone());
        let removed_from = old_chain
            .iter()
            .filter(|id| !new_chain.contains(id) && listens(observed, "DescendantRemoving", id))
            .cloned()
            .collect::<Vec<_>>();
        let added_to = new_chain
            .iter()
            .filter(|id| !old_chain.contains(id) && listens(observed, "DescendantAdded", id))
            .cloned()
            .collect::<Vec<_>>();
        let descendants = if removed_from.is_empty() && added_to.is_empty() {
            Vec::new()
        } else {
            self.subtree(id)?
        };
        let listeners = observed.get("AncestryChanged");
        // The listeners in the moved subtree. Games connect AncestryChanged on thousands
        // of instances, and checking each one's ancestry on every reparent dominated
        // scripted Parent writes; when the subtree is smaller than the listener set, walk
        // it instead (same instances: live ones under `id`; sorted below either way).
        let walked = match listeners {
            Some(set) if set.len() > 64 => self
                .walk_within(id, false, set.len())?
                .map(|nodes| nodes.into_iter().filter(|node| set.contains(node)).collect::<Vec<_>>()),
            _ => None,
        };
        let mut ancestry = match walked {
            Some(ancestry) => ancestry,
            None => {
                let mut memo = HashMap::new();
                listeners
                    .into_iter()
                    .flatten()
                    .filter(|candidate| self.live(candidate) && self.under_memo(candidate, id, &mut memo))
                    .cloned()
                    .collect::<Vec<_>>()
            }
        };
        // Roblox (checked) fires AncestryChanged children first, then the
        // moved instance: t s1 s2 c for c{s1{t}, s2}.
        if ancestry.len() > 1 {
            let order = self.post_order(id)?;
            let rank: HashMap<&str, usize> =
                order.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
            ancestry.sort_by_key(|id| rank.get(id.as_str()).copied().unwrap_or(usize::MAX));
        }
        let change = Change {
            id: id.to_owned(),
            child_removed: old
                .as_deref()
                .is_some_and(|id| listens(observed, "ChildRemoved", id)),
            child_added: new
                .as_deref()
                .is_some_and(|id| listens(observed, "ChildAdded", id)),
            old,
            new: new.clone(),
            removed_from,
            added_to,
            descendants,
            ancestry,
            destroy,
            destroying: destroy && listens(observed, "Destroying", id),
        };
        self.set_parent(id, new);
        Ok(Some(change))
    }
}
fn reference(value: &Json) -> Option<String> {
    value
        .as_str()
        .or_else(|| value.get("$ref").and_then(Json::as_str))
        .map(str::to_owned)
}
fn parent_field(action: &Json) -> Option<&Json> {
    if action
        .get("property")
        .or_else(|| action.get("key"))
        .and_then(Json::as_str)
        == Some("Parent")
    {
        action.get("value")
    } else {
        action.get("fields").and_then(|fields| fields.get("Parent"))
    }
}
fn relevant(action: &Json) -> bool {
    match action["kind"].as_str() {
        Some("create" | "destroy" | "remove") => true,
        Some("set" | "set_property") => parent_field(action).is_some(),
        _ => false,
    }
}
pub(super) fn prepare(
    lua: &Lua,
    ctx: &WorldRef,
    actions: &[Json],
    previous: Option<u64>,
) -> mlua::Result<Receipt> {
    let fresh = |a: &Json| previous.is_none_or(|seq| a["sequence"].as_u64().unwrap_or(0) > seq);
    let mut receipt = Receipt::default();
    if !actions.iter().any(|a| fresh(a) && relevant(a)) {
        return Ok(receipt);
    }
    let observed = signals::observed_ids(lua, ctx, NAMES);
    let world = ctx.borrow();
    let mut graph = Graph::new(&world);
    for (index, action) in actions
        .iter()
        .enumerate()
        .filter(|(_, a)| fresh(a) && relevant(a))
    {
        let id = action["id"]
            .as_str()
            .or_else(|| action["node"]["id"].as_str())
            .unwrap_or_default();
        let mut changes = Vec::new();
        match action["kind"].as_str() {
            Some("create") => {
                if !graph.live(id) {
                    graph.set_parent(id, None);
                }
                graph.created.insert(id.to_owned());
                graph.dead.remove(id);
                if let Some(change) =
                    graph.move_node(&observed, id, reference(&action["node"]["parent"]), false)?
                {
                    changes.push(change);
                }
            }
            Some("set" | "set_property") => {
                if let Some(value) = parent_field(action) {
                    if let Some(change) = graph.move_node(&observed, id, reference(value), false)? {
                        changes.push(change);
                    }
                }
            }
            Some("remove" | "destroy") => {
                let roots = if let Some(id) = action["id"].as_str() {
                    vec![id]
                } else {
                    action["ids"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Json::as_str)
                        .collect::<Vec<_>>()
                };
                let top = roots
                    .iter()
                    .copied()
                    .filter(|id| {
                        !roots
                            .iter()
                            .any(|other| id != other && graph.under(id, other))
                    })
                    .collect::<Vec<_>>();
                for root in top {
                    for id in graph.subtree(root)? {
                        if let Some(change) = graph.move_node(&observed, &id, None, true)? {
                            changes.push(change);
                        }
                        graph.dead.insert(id);
                    }
                }
            }
            _ => {}
        }
        if !changes.is_empty() {
            receipt.0.insert(index, changes);
        }
    }
    Ok(receipt)
}
pub(super) fn local_parent(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    old: Option<String>,
    new: Option<String>,
) -> mlua::Result<()> {
    if old == new {
        return Ok(());
    }
    let observed = signals::observed_ids(lua, ctx, NAMES);
    let change = {
        let world = ctx.borrow();
        let mut graph = Graph::new(&world);
        graph.set_parent(id, old);
        graph.move_node(&observed, id, new, false)?
    };
    if let Some(change) = change {
        change.publish(lua, ctx)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView};
    use rove_client_core::{schema::Schema, world::WorldStore};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};
    #[test]
    fn hierarchy_planning_keeps_received_property_wrappers_lazy() {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game"}),
            json!({"id":"folder","class_name":"Folder","name":"folder"}),
        ];
        for i in 0..1000 {
            nodes.push(
                json!({"id":format!("p{i}"),"class_name":"Part","name":"part","parent":"folder"}),
            );
        }
        let store =
            WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":nodes})).unwrap();
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![],
            properties: vec![],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 0,
            decoded_bytes: 0,
        };
        let view = SharedWorldView::projected(
            store.view(),
            ProjectionContext::new(&schema, HashMap::new()).unwrap(),
        );
        let ctx = Rc::new(RefCell::new(
            World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}), Some(&view))
                .unwrap(),
        ));
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(super::super::scheduler::Scheduler::new()));
        super::super::scheduler::install(&lua, &scheduler).unwrap();
        world::install(&lua, &ctx).unwrap();
        lua.load("game.DescendantAdded:Connect(function() end)")
            .exec()
            .unwrap();
        let before = ctx.borrow().nodes.materialized_count();
        let movement = prepare(
            &lua,
            &ctx,
            &[json!({"kind":"set","sequence":1,"id":"p0","fields":{"Position":[1,2,3]}})],
            Some(0),
        )
        .unwrap();
        assert!(movement.0.is_empty());
        assert_eq!(ctx.borrow().nodes.materialized_count(), before);
        let hierarchy = prepare(
            &lua,
            &ctx,
            &[json!({"kind":"set","sequence":1,"id":"folder","fields":{"Parent":{"$ref":"game"}}})],
            Some(0),
        )
        .unwrap();
        assert_eq!(hierarchy.0[&0][0].descendants.len(), 1001);
        assert_eq!(ctx.borrow().nodes.materialized_count(), before);
    }
}
