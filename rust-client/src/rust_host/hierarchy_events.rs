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
type Observed<'a> = signals::Listeners<'a>;
fn listens(observed: &Observed<'_>, event: &str, id: &str) -> bool {
    observed.listens(event, id)
}
#[derive(Default)]
pub(super) struct Receipt(HashMap<usize, Vec<Change>>);
impl Receipt {
    // A surviving service can move through the provisional root internally
    // during one atomic replacement. Publish only its committed destination.
    pub(super) fn finish_service_move(&mut self, id: &str, parent: &str) -> bool {
        for change in self.0.values_mut().flatten() {
            if change.id == id && change.fallback {
                change.new = Some(parent.to_owned());
                // A newly received root had no listeners before this batch.
                change.child_added = false;
                change.added_to.clear();
                return true;
            }
        }
        false
    }

    pub(super) fn parent_edits(&self) -> impl Iterator<Item = (usize, &str, Option<&str>)> {
        self.0.iter().flat_map(|(&index, changes)| changes.iter()
            .filter(|change| change.old != change.new)
            .map(move |change| (index, change.id.as_str(), change.old.as_deref())))
    }

    pub(super) fn destroyed_ids(&self) -> impl Iterator<Item = &str> {
        self.0.values().flatten().filter(|change| change.destroy).map(|change| change.id.as_str())
    }

    pub(super) fn removed(&self, index: usize) -> impl Iterator<Item = &str> {
        self.0.get(&index).into_iter().flatten()
            .filter(|change| change.destroy).map(|change| change.id.as_str())
    }
    pub(super) fn publish(
        &mut self,
        lua: &Lua,
        ctx: &WorldRef,
        index: usize,
    ) -> mlua::Result<Vec<String>> {
        let mut destroyed = Vec::new();
        let changes = self.0.remove(&index).unwrap_or_default();
        world::note_hierarchy_changes(changes.len());
        for change in changes {
            change.publish(lua, ctx)?;
            if change.destroy {
                destroyed.push(change.id);
            }
        }
        Ok(destroyed)
    }
}
struct Change {
    fallback: bool,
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
        // What runs from here on sees the moved instance at its new parent.
        super::removal_view::detached(lua);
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
    parents: HashMap<String, (usize, Option<String>)>,
    changed: Vec<String>,
    // Only new edges need indexing. The world's existing child index
    // supplies original siblings, including those moved away and back.
    incoming: HashMap<String, std::collections::BTreeSet<usize>>,
    created: HashSet<String>,
    dead: HashSet<String>,
}
impl<'a> Graph<'a> {
    fn new(world: &'a World) -> Self {
        Self {
            world,
            parents: HashMap::new(),
            changed: Vec::new(),
            incoming: HashMap::new(),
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
            .map(|(_, parent)| parent.clone())
            .unwrap_or_else(|| self.world.nodes.parent(id).flatten())
    }
    fn set_parent(&mut self, id: &str, parent: Option<String>) {
        let rank = if let Some((rank, old)) = self.parents.get_mut(id) {
            if *old == parent { return; }
            if let Some(previous) = old.as_deref() {
                if let Some(children) = self.incoming.get_mut(previous) {
                    children.remove(rank);
                    if children.is_empty() { self.incoming.remove(previous); }
                }
            }
            *old = parent.clone();
            *rank
        } else {
            let rank = self.changed.len();
            self.changed.push(id.to_owned());
            self.parents.insert(id.to_owned(), (rank, parent.clone()));
            rank
        };
        if let Some(parent) = parent {
            if self.world.nodes.live_parent_str(id).as_deref() != Some(parent.as_str()) {
                self.incoming.entry(parent).or_default().insert(rank);
            }
        }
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
            for &rank in self.incoming.get(&id).into_iter().flatten() {
                let child = &self.changed[rank];
                if self.live(child) {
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
        observed: &Observed<'_>,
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
        // The listeners in the moved subtree. Games connect AncestryChanged on thousands
        // of instances, and checking each one's ancestry on every reparent dominated
        // scripted Parent writes; when the subtree is smaller than the listener set, walk
        // it instead (same instances: live ones under `id`; sorted below either way).
        let bound = observed.bound("AncestryChanged");
        let walked = if bound > 64 {
            self.walk_within(id, false, bound)?.map(|nodes| {
                nodes.into_iter().filter(|node| listens(observed, "AncestryChanged", node)).collect::<Vec<_>>()
            })
        } else {
            None
        };
        let mut ancestry = match walked {
            Some(ancestry) => ancestry,
            None => {
                let mut memo = HashMap::new();
                observed
                    .every("AncestryChanged")
                    .iter()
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
            fallback: false,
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
pub(super) fn parent_field(action: &Json) -> Option<&Json> {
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
    prepare_received(lua, ctx, actions, previous, &mut Default::default())
}

/// A snapshot carries final parents, not the intermediate edits. Reuse the
/// normal hierarchy planner, restricting the comparison to changed headers
/// unless this is the first sync or the bounded header log has expired.
pub(super) fn supplement_snapshot(
    lua: &Lua, ctx: &WorldRef, actor: &World, root: &World,
    mark: Option<world::HeaderMark>, namespace: &str, receipt: &mut Receipt, after_rows: usize,
) -> mlua::Result<()> {
    let observed = signals::listeners(lua, ctx);
    if observed.none(NAMES) && observed.none(&["Changed", "property:Parent"]) {
        return Ok(());
    }
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut note = |id: &str| {
        if !seen.contains(id) {
            seen.insert(id.to_owned());
            ids.push(id.to_owned());
        }
        false
    };
    if mark.and_then(|m| root.nodes.header_changes_since(m, &mut note)).is_none() {
        for id in root.header_order().chain(actor.header_order()) {
            if actor.nodes.live_parent_str(id) != root.nodes.live_parent_str(id)
                || actor.nodes.is_live(id) != root.nodes.is_live(id)
            {
                note(id);
            }
        }
    }
    let mut graph = Graph::new(actor);
    // Start at the last reported parent, not the Actor's initial parent.
    // Include journal IDs even if a round trip left the final headers equal.
    let mut indices: Vec<_> = receipt.0.keys().copied().collect();
    indices.sort_unstable();
    for index in indices {
        for change in &receipt.0[&index] {
            // finish_service_move publishes a single move to the adopted
            // root. Don't also synthesize it as a snapshot correction.
            if change.fallback {
                graph.set_parent(&change.id, root.nodes.live_parent(&change.id));
                continue;
            }
            note(&change.id);
            graph.set_parent(&change.id, change.new.clone());
            if change.destroy {
                graph.dead.insert(change.id.clone());
            } else if !graph.live(&change.id) {
                graph.dead.remove(&change.id);
                graph.created.insert(change.id.clone());
            }
        }
    }
    let mut changes = Vec::new();
    let mut removed = Vec::new();
    for id in ids {
        let Some(class) = root.nodes.live_class_name(&id) else {
            if graph.live(&id) && !id.strip_prefix(namespace).is_some_and(|s| s.starts_with(':')) {
                removed.push(id);
            }
            continue;
        };
        if !graph.live(&id) {
            graph.set_parent(&id, None);
            graph.dead.remove(&id);
            graph.created.insert(id.clone());
        } else if actor.nodes.peek(&id).is_some_and(|node|
            node.class_name == class && node.local_overrides.contains_key("Parent")
                && node.local_revision >= root.nodes.local_revision(&id).unwrap_or_default())
        {
            continue;
        }
        let parent = root.nodes.live_parent(&id).filter(|p| root.nodes.is_live(p));
        if let Some(change) = graph.move_node(&observed, &id, parent, false)? {
            changes.push(change);
        }
    }
    // Move surviving children out first, then detach removed trees top-down.
    let gone: HashSet<_> = removed.iter().map(String::as_str).collect();
    for id in &removed {
        if graph.parent(id).is_some_and(|p| gone.contains(p.as_str())) { continue; }
        for child in graph.subtree(id)? {
            if !gone.contains(child.as_str()) { continue; }
            if let Some(change) = graph.move_node(&observed, &child, None, true)? {
                changes.push(change);
            }
            graph.dead.insert(child);
        }
    }
    if !changes.is_empty() { receipt.0.insert(after_rows, changes); }
    Ok(())
}

pub(super) fn prepare_received(
    lua: &Lua,
    ctx: &WorldRef,
    actions: &[Json],
    previous: Option<u64>,
    early: &mut world::EarlyFields,
) -> mlua::Result<Receipt> {
    let fresh = |a: &Json| previous.is_none_or(|seq| a["sequence"].as_u64().unwrap_or(0) > seq);
    let mut receipt = Receipt::default();
    if !actions.iter().any(|a| fresh(a) && relevant(a)) {
        return Ok(receipt);
    }
    let observed = signals::listeners(lua, ctx);
    let world = ctx.borrow();
    let mut graph = Graph::new(&world);
    let mut planner = world::EarlyPlanner::default();
    let track = previous.is_some() && world.tolerate_unknown_sets && actions.iter().any(|a|
        a["kind"] == "create" && (a["node"].get("parent").is_none()
            || matches!(a["node"]["class_name"].as_str(), Some("Player" | "Humanoid"))));
    for (index, action) in actions
        .iter()
        .enumerate()
        .filter(|(_, a)| fresh(a))
    {
        if track { planner.observe(&world, index, action, |id| graph.live(id), early); }
        if !relevant(action) { continue; }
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
                let parent = reference(&action["node"]["parent"]).or_else(|| early.parents.get(&index).cloned());
                if let Some(change) = graph.move_node(&observed, id, parent, false)?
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
                if roots.iter().any(|id| world.nodes.class_name(id) == Some("DataModel"))
                    && graph.live(world::SNAPSHOT_ROOT) && !roots.contains(&world::SNAPSHOT_ROOT)
                {
                    let mut services = world.services.values().filter(|id|
                        world.nodes.server_owned(id) == Some(false) && !roots.contains(&id.as_str())
                        && graph.parent(id).is_some_and(|p| roots.contains(&p.as_str())
                            && world.nodes.class_name(&p) == Some("DataModel"))
                    ).collect::<Vec<_>>();
                    services.sort_unstable();
                    for id in services {
                        if let Some(mut change) = graph.move_node(&observed, id, Some(world::SNAPSHOT_ROOT.into()), false)? {
                            change.fallback = true;
                            changes.push(change);
                        }
                    }
                }
                let top = if roots.len() <= 1 {
                    roots
                } else {
                    let selected: HashSet<_> = roots.iter().copied().collect();
                    roots.into_iter().filter(|id| {
                        !graph.ancestors(graph.parent(id)).iter()
                            .any(|other| other != id && selected.contains(other.as_str()))
                    }).collect()
                };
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
    let observed = signals::listeners(lua, ctx);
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
    fn moved_children_follow_original_siblings_then_first_touch_order() {
        let world = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[
            {"id":"r","class_name":"Folder"},
            {"id":"a","class_name":"Folder","parent":"r"},
            {"id":"b","class_name":"Folder","parent":"r"},
            {"id":"c","class_name":"Folder"},
            {"id":"d","class_name":"Folder"}
        ]}), None).unwrap();
        let mut graph = Graph::new(&world);
        graph.set_parent("c", Some("a".into()));
        graph.set_parent("d", Some("r".into()));
        assert_eq!(graph.subtree("r").unwrap(), ["r","a","c","b","d"]);
        graph.set_parent("a", None);
        graph.set_parent("c", Some("r".into()));
        graph.set_parent("a", Some("r".into()));
        graph.set_parent("d", Some("r".into()));
        assert_eq!(graph.subtree("r").unwrap(), ["r","a","b","c","d"]);
        assert_eq!(graph.post_order("r").unwrap(), ["a","b","c","d","r"]);
    }

    #[test]
    #[ignore = "synthetic wide removal timing"]
    fn bench_wide_removal() {
        let world = World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[]}), None).unwrap();
        let mut graph = Graph::new(&world);
        graph.created.insert("r".into());
        let start = std::time::Instant::now();
        for i in 0..2000 {
            let id = format!("item{i}");
            graph.set_parent(&id, Some("r".into()));
            graph.created.insert(id);
        }
        assert_eq!(graph.subtree("r").unwrap().len(), 2001);
        eprintln!("2000 staged children: {:?}", start.elapsed());
    }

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
