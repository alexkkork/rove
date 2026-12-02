//! Collection membership notifications without a second persistent world index.
use super::{
    signals,
    world::{self, WorldRef},
};
use mlua::{Lua, MultiValue};
use serde_json::Value as Json;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Receipt(HashMap<usize, Vec<(String, String, bool)>>);
impl Receipt {
    pub(super) fn publish(&mut self, lua: &Lua, ctx: &WorldRef, index: usize) -> mlua::Result<()> {
        for (id, tag, added) in self.0.remove(&index).unwrap_or_default() {
            fire(lua, ctx, &id, &tag, added)?;
        }
        Ok(())
    }
}
fn fire(lua: &Lua, ctx: &WorldRef, id: &str, tag: &str, added: bool) -> mlua::Result<()> {
    let Some(service) = ctx.borrow().services.get("CollectionService").cloned() else {
        return Ok(());
    };
    let event = format!("tag-{}:{tag}", if added { "added" } else { "removed" });
    if signals::has_receivers(lua, ctx, &service, &event)? {
        signals::fire(
            lua,
            ctx,
            &service,
            &event,
            MultiValue::from_vec(vec![world::instance(lua, ctx, id)?]),
        )?;
    }
    Ok(())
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
fn tags(value: &Json) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Json::as_str)
        .map(str::to_owned)
        .collect()
}
pub(super) fn relevant(action: &Json) -> bool {
    match action["kind"].as_str() {
        Some("create" | "remove" | "destroy" | "set_tags") => true,
        Some("set" | "set_property") => {
            parent_field(action).is_some() || action.get("tag_snapshot").is_some()
        }
        _ => false,
    }
}
#[allow(dead_code)]
pub(super) fn has_changes(actions: &[Json], previous: u64) -> bool {
    actions
        .iter()
        .any(|a| a["sequence"].as_u64().unwrap_or(0) > previous && relevant(a))
}

pub(super) fn destroying(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    let action = serde_json::json!({"kind":"destroy","id":id});
    prepare(ctx, &[action], None).publish(lua, ctx, 0)
}

// Only changed ancestry is overlaid. Walking a received parent uses headers and
// must not materialize property wrappers for every ancestor or sibling.
fn under(ctx: &WorldRef, parents: &HashMap<String, Option<String>>, id: &str, root: &str) -> bool {
    let world = ctx.borrow();
    let mut current = Some(id.to_owned());
    let mut remaining = world
        .nodes
        .len()
        .saturating_add(parents.len())
        .saturating_add(1);
    while let Some(id) = current {
        if id == root {
            return true;
        }
        if remaining == 0 {
            return false;
        }
        remaining -= 1;
        current = parents
            .get(&id)
            .cloned()
            .unwrap_or_else(|| world.nodes.live_parent(&id));
    }
    false
}
fn tagged(ctx: &WorldRef) -> HashMap<String, Vec<String>> {
    // Nonempty tags live in NodeData, so tagged records are already materialized.
    ctx.borrow()
        .nodes
        .materialized_values()
        .filter(|node| {
            !node.destroyed && node.collection_tags_known && !node.collection_tags.is_empty()
        })
        .map(|node| (node.id.clone(), node.collection_tags.clone()))
        .collect()
}
/// Batches that have moved or created at most this many instances answer subtree queries
/// lazily; larger ones build the full tagged-ancestry index.
const LAZY_MAX_TOUCHED: usize = 256;

fn world_tags_of(ctx: &WorldRef, id: &str) -> Vec<String> {
    ctx.borrow()
        .nodes
        .peek(id)
        .filter(|node| !node.destroyed && node.collection_tags_known)
        .map(|node| node.collection_tags.clone())
        .unwrap_or_default()
}

/// Index every tagged instance (world and this batch) under each of its ancestors.
fn build_full(
    ctx: &WorldRef,
    parents: &HashMap<String, Option<String>>,
    overrides: &HashMap<String, Vec<String>>,
    index: &mut Index,
) {
    let world_tagged: Vec<String> = tagged(ctx).into_keys().collect();
    for tagged_id in world_tagged.iter().chain(overrides.keys()) {
        let tags = overrides.get(tagged_id).cloned().unwrap_or_else(|| world_tags_of(ctx, tagged_id));
        if !tags.is_empty() {
            index.add(ctx, parents, tagged_id);
        }
    }
}

/// `id` and every instance that may be a tagged instance under it after this batch's
/// earlier actions: its world subtree, the subtrees of instances the batch moved or created
/// under it, and instances the batch tagged under it. A superset of the tagged instances
/// under `id`; None when the child index cannot walk a subtree (use the full index).
fn lazy_under(
    ctx: &WorldRef,
    parents: &HashMap<String, Option<String>>,
    overrides: &HashMap<String, Vec<String>>,
    id: &str,
) -> Option<HashSet<String>> {
    let mut out = HashSet::new();
    out.insert(id.to_owned());
    let mut roots = vec![id.to_owned()];
    for moved in parents.keys() {
        if moved != id && under(ctx, parents, moved, id) {
            out.insert(moved.clone());
            roots.push(moved.clone());
        }
    }
    for root in &roots {
        // The root may not exist yet (created by this batch): orphans already in the
        // world name it as their parent, and the child index lists them under it.
        let below = super::world::descendants(ctx, root);
        let world = ctx.borrow();
        for candidate in below {
            let tagged = world
                .nodes
                .peek(&candidate)
                .is_some_and(|node| !node.destroyed && node.collection_tags_known && !node.collection_tags.is_empty());
            if tagged {
                out.insert(candidate);
            }
        }
    }
    for touched in overrides.keys() {
        if !out.contains(touched) && under(ctx, parents, touched, id) {
            out.insert(touched.clone());
        }
    }
    Some(out)
}

fn root(ctx: &WorldRef) -> Option<String> {
    ctx.borrow()
        .nodes
        .first_live_of_class("DataModel")
        .map(|node| node.id.clone())
}
/// The ids from `id` up to the top of its ancestry (itself first), with the overlay.
fn chain(ctx: &WorldRef, parents: &HashMap<String, Option<String>>, id: &str) -> Vec<String> {
    let world = ctx.borrow();
    let mut out = Vec::new();
    let mut current = Some(id.to_owned());
    let mut remaining = world.nodes.len().saturating_add(parents.len()).saturating_add(1);
    while let Some(id) = current {
        if remaining == 0 {
            break;
        }
        remaining -= 1;
        current = parents
            .get(&id)
            .cloned()
            .unwrap_or_else(|| world.nodes.live_parent(&id));
        out.push(id);
    }
    out
}

/// Tagged ids indexed by every id on their ancestry: `index[x]` holds (at least) every
/// tagged instance whose ancestry passes through `x`. Extra entries are harmless, since
/// each candidate's membership is checked again.
#[derive(Default)]
struct Index(HashMap<String, Vec<String>>);
impl Index {
    fn add(&mut self, ctx: &WorldRef, parents: &HashMap<String, Option<String>>, tagged: &str) {
        for ancestor in chain(ctx, parents, tagged) {
            self.0.entry(ancestor).or_default().push(tagged.to_owned());
        }
    }
    /// `id` moved: everything indexed under it is now also under its new ancestry.
    fn moved(&mut self, ctx: &WorldRef, parents: &HashMap<String, Option<String>>, id: &str) {
        let below = self.0.get(id).cloned().unwrap_or_default();
        if below.is_empty() {
            return;
        }
        for ancestor in chain(ctx, parents, id).into_iter().skip(1) {
            self.0.entry(ancestor).or_default().extend(below.iter().cloned());
        }
    }
    fn under(&self, id: &str) -> HashSet<String> {
        let mut out: HashSet<String> = self.0.get(id).into_iter().flatten().cloned().collect();
        out.insert(id.to_owned());
        out
    }
}

/// Plan ordered notifications against the old world; publish only after the
/// actual transaction validates. Stale receipts and property-only movement do
/// not enumerate tags, and rejected transactions leave no retained state.
///
/// Membership is updated incrementally: an action can only change the membership of
/// the instance it names and of the tagged instances below it, so only those are
/// checked again. The index of tagged instances by ancestor is built only when an
/// action can move existing instances (a reparent, a removal, or a create that
/// replaces an instance or adopts waiting orphans); creating new instances, most of
/// what a streaming game sends, needs only the instances created in the same batch.
pub(super) fn prepare(ctx: &WorldRef, actions: &[Json], previous: Option<u64>) -> Receipt {
    let fresh = |row: &Json| previous.is_none_or(|seq| row["sequence"].as_u64().unwrap_or(0) > seq);
    let mut receipt = Receipt::default();
    if !ctx.borrow().services.contains_key("CollectionService")
        || !actions.iter().any(|a| fresh(a) && relevant(a))
    {
        return receipt;
    }
    let Some(root) = root(ctx) else {
        return receipt;
    };
    // Tags as the world had them before this batch.
    let world_tags = |id: &str| -> Vec<String> {
        ctx.borrow()
            .nodes
            .peek(id)
            .filter(|node| !node.destroyed && node.collection_tags_known)
            .map(|node| node.collection_tags.clone())
            .unwrap_or_default()
    };
    // Tag changes made by earlier actions of this batch (an empty list: no tags).
    let mut overrides: HashMap<String, Vec<String>> = HashMap::new();
    let tags_of = |overrides: &HashMap<String, Vec<String>>, id: &str| -> Vec<String> {
        overrides.get(id).cloned().unwrap_or_else(|| world_tags(id))
    };
    let mut parents: HashMap<String, Option<String>> = HashMap::new();
    let mut index = Index::default();
    let mut full_index = false;
    // Answering subtree queries from the subtree itself (see `lazy_under`).
    let mut lazy = false;
    // Visible tags per instance before the current action, for instances already
    // touched by this batch; any other instance still has its world state.
    let mut prior: HashMap<String, Vec<String>> = HashMap::new();
    let orphan_parents = ctx.borrow().nodes.orphan_parents();
    for (index_in_batch, action) in actions
        .iter()
        .enumerate()
        .filter(|(_, a)| fresh(a) && relevant(a))
    {
        let id = action["id"]
            .as_str()
            .or_else(|| action["node"]["id"].as_str())
            .unwrap_or_default()
            .to_owned();
        let kind = action["kind"].as_str();
        let reparents = matches!(kind, Some("set" | "set_property")) && parent_field(action).is_some();
        let needs_full = matches!(kind, Some("remove" | "destroy"))
            || reparents
            || (kind == Some("create")
                && (ctx.borrow().nodes.contains_key(&id) || orphan_parents.contains(&id)));
        if needs_full && !full_index && !lazy {
            if parents.len() < LAZY_MAX_TOUCHED {
                lazy = true;
            } else {
                full_index = true;
                build_full(ctx, &parents, &overrides, &mut index);
            }
        }
        if lazy && parents.len() >= LAZY_MAX_TOUCHED {
            lazy = false;
            full_index = true;
            build_full(ctx, &parents, &overrides, &mut index);
        }
        // Tagged instances under `target` after the actions so far.
        let under_set = |index: &mut Index, lazy: &mut bool, full_index: &mut bool,
                             parents: &HashMap<String, Option<String>>,
                             overrides: &HashMap<String, Vec<String>>, target: &str| -> HashSet<String> {
            if *lazy {
                if let Some(set) = lazy_under(ctx, parents, overrides, target) {
                    return set;
                }
                *lazy = false;
                *full_index = true;
                build_full(ctx, parents, overrides, index);
            }
            index.under(target)
        };
        // The visible tags of `candidate` before this action.
        let before_of = |prior: &mut HashMap<String, Vec<String>>, candidate: &str| -> Vec<String> {
            if let Some(tags) = prior.remove(candidate) {
                return tags;
            }
            let tags = world_tags(candidate);
            if tags.is_empty() || candidate == root || !under(ctx, &HashMap::new(), candidate, &root) {
                Vec::new()
            } else {
                tags
            }
        };
        let mut candidates: HashSet<String> = HashSet::new();
        let mut befores: HashMap<String, Vec<String>> = HashMap::new();
        let note = |candidates: &mut HashSet<String>, befores: &mut HashMap<String, Vec<String>>, prior: &mut HashMap<String, Vec<String>>, candidate: String| {
            if !befores.contains_key(&candidate) {
                let before = before_of(prior, &candidate);
                befores.insert(candidate.clone(), before);
            }
            candidates.insert(candidate);
        };
        match kind {
            Some("create") => {
                for candidate in under_set(&mut index, &mut lazy, &mut full_index, &parents, &overrides, &id) {
                    note(&mut candidates, &mut befores, &mut prior, candidate);
                }
                parents.insert(id.clone(), reference(&action["node"]["parent"]));
                let values = if action["node"]["collection_tags_known"].as_bool() == Some(true) {
                    tags(&action["node"]["collection_tags"])
                } else {
                    Vec::new()
                };
                let tagged_now = !values.is_empty();
                overrides.insert(id.clone(), values);
                if tagged_now {
                    index.add(ctx, &parents, &id);
                }
                index.moved(ctx, &parents, &id);
                for candidate in under_set(&mut index, &mut lazy, &mut full_index, &parents, &overrides, &id) {
                    note(&mut candidates, &mut befores, &mut prior, candidate);
                }
            }
            Some("set" | "set_property") => {
                if let Some(parent) = parent_field(action) {
                    for candidate in under_set(&mut index, &mut lazy, &mut full_index, &parents, &overrides, &id) {
                        note(&mut candidates, &mut befores, &mut prior, candidate);
                    }
                    parents.insert(id.clone(), reference(parent));
                    index.moved(ctx, &parents, &id);
                }
                if let Some(snapshot) = action.get("tag_snapshot") {
                    note(&mut candidates, &mut befores, &mut prior, id.clone());
                    let values = if snapshot["collection_tags_known"].as_bool().unwrap_or(true) {
                        tags(&snapshot["collection_tags"])
                    } else {
                        Vec::new()
                    };
                    let tagged_now = !values.is_empty();
                    overrides.insert(id.clone(), values);
                    if tagged_now {
                        index.add(ctx, &parents, &id);
                    }
                }
            }
            Some("set_tags") => {
                note(&mut candidates, &mut befores, &mut prior, id.clone());
                let values = tags(&action["tags"]);
                let tagged_now = !values.is_empty();
                overrides.insert(id.clone(), values);
                if tagged_now {
                    index.add(ctx, &parents, &id);
                }
            }
            Some("remove" | "destroy") => {
                let roots: Vec<String> = if let Some(id) = action["id"].as_str() {
                    vec![id.to_owned()]
                } else {
                    action["ids"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Json::as_str)
                        .map(str::to_owned)
                        .collect()
                };
                for removed in &roots {
                    for candidate in under_set(&mut index, &mut lazy, &mut full_index, &parents, &overrides, removed) {
                        note(&mut candidates, &mut befores, &mut prior, candidate.clone());
                        if !tags_of(&overrides, &candidate).is_empty()
                            && under(ctx, &parents, &candidate, removed)
                        {
                            overrides.insert(candidate, Vec::new());
                        }
                    }
                }
                for removed in roots {
                    parents.insert(removed, None);
                }
            }
            _ => {}
        }
        let mut events = Vec::new();
        for candidate in candidates {
            let tags_now = tags_of(&overrides, &candidate);
            let now: Vec<String> = if !tags_now.is_empty()
                && candidate != root
                && under(ctx, &parents, &candidate, &root)
            {
                tags_now
            } else {
                Vec::new()
            };
            let before = befores.remove(&candidate).unwrap_or_default();
            for tag in &before {
                if !now.contains(tag) {
                    events.push((candidate.clone(), tag.clone(), false));
                }
            }
            for tag in &now {
                if !before.contains(tag) {
                    events.push((candidate.clone(), tag.clone(), true));
                }
            }
            prior.insert(candidate, now);
        }
        events.sort();
        events.dedup();
        if !events.is_empty() {
            receipt.0.insert(index_in_batch, events);
        }
    }
    receipt
}

/// Local parent writes have already committed, but the old parent is supplied
/// by the caller. Moving inside the same DataModel changes no tag membership.
pub(super) fn parent_changed(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    old: Option<String>,
    new: Option<String>,
) -> mlua::Result<()> {
    if old == new || !ctx.borrow().services.contains_key("CollectionService") {
        return Ok(());
    }
    let Some(root) = root(ctx) else { return Ok(()) };
    let mut parents = HashMap::new();
    parents.insert(id.to_owned(), old);
    let was_inside = id != root && under(ctx, &parents, id, &root);
    parents.insert(id.to_owned(), new);
    let now_inside = id != root && under(ctx, &parents, id, &root);
    if was_inside == now_inside {
        return Ok(());
    }
    // The tagged instances under `id`: itself and its subtree. Only `id` moved, so its
    // descendants stay under it. Walking the subtree replaces a pass over every tagged
    // instance in the world on each scripted Parent change into or out of the game.
    let mut selected: Vec<(String, Vec<String>)> = std::iter::once(id.to_owned())
        .chain(super::world::descendants(ctx, id))
        .filter_map(|candidate| {
            let tags = world_tags_of(ctx, &candidate);
            (!tags.is_empty()).then_some((candidate, tags))
        })
        .collect();
    selected.sort_by(|a, b| a.0.cmp(&b.0));
    selected.dedup_by(|a, b| a.0 == b.0);
    for (candidate, tags) in selected {
        for tag in tags {
            fire(lua, ctx, &candidate, &tag, now_inside)?;
        }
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
    fn membership_planning_keeps_unrelated_shared_records_unmaterialized() {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game"}),
            json!({"id":"folder","class_name":"Folder","name":"folder","parent":null}),
            json!({"id":"collection","class_name":"CollectionService","name":"CollectionService","parent":"game"}),
        ];
        for index in 0..1000 {
            nodes.push(json!({"id":format!("p{index}"),"class_name":"Part","name":"part","parent":"folder"}));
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
        let ctx=Rc::new(RefCell::new(world::World::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[],"services":{"CollectionService":"collection"}}),Some(&view)).unwrap()));
        {
            let mut world = ctx.borrow_mut();
            let part = world.nodes.get_mut("p0").unwrap();
            part.collection_tags_known = true;
            part.collection_tags = vec!["watch".into()];
        }
        let count = ctx.borrow().nodes.materialized_count();
        let movement = prepare(
            &ctx,
            &[json!({"kind":"set","sequence":1,"id":"p1","fields":{"Position":[1,2,3]}})],
            Some(0),
        );
        assert!(movement.0.is_empty());
        assert_eq!(ctx.borrow().nodes.materialized_count(), count);
        let receipt = prepare(
            &ctx,
            &[json!({"kind":"set","sequence":1,"id":"folder","fields":{"Parent":{"$ref":"game"}}})],
            Some(0),
        );
        assert_eq!(receipt.0[&0], vec![("p0".into(), "watch".into(), true)]);
        // Only the DataModel header may be materialized by root lookup.
        assert!(ctx.borrow().nodes.materialized_count() <= count + 1);
    }

    // The planner before it was made incremental, kept as the reference.
    fn visible(
        ctx: &WorldRef,
        parents: &HashMap<String, Option<String>>,
        root: &str,
        tags: &HashMap<String, Vec<String>>,
    ) -> HashSet<(String, String)> {
        tags.iter()
            .filter(|(id, _)| id.as_str() != root && under(ctx, parents, id, root))
            .flat_map(|(id, tags)| tags.iter().map(move |tag| (id.clone(), tag.clone())))
            .collect()
    }

    /// Plan ordered notifications against the old world; publish only after the
    /// actual transaction validates. Stale receipts and property-only movement do
    /// not enumerate tags, and rejected transactions leave no retained state.
    fn reference_prepare(ctx: &WorldRef, actions: &[Json], previous: Option<u64>) -> Receipt {
        let fresh = |row: &Json| previous.is_none_or(|seq| row["sequence"].as_u64().unwrap_or(0) > seq);
        let mut receipt = Receipt::default();
        if !ctx.borrow().services.contains_key("CollectionService")
            || !actions.iter().any(|a| fresh(a) && relevant(a))
        {
            return receipt;
        }
        let Some(root) = root(ctx) else {
            return receipt;
        };
        let mut tagged = tagged(ctx);
        let mut parents = HashMap::new();
        let mut prior = visible(ctx, &parents, &root, &tagged);
        for (index, action) in actions
            .iter()
            .enumerate()
            .filter(|(_, a)| fresh(a) && relevant(a))
        {
            let id = action["id"]
                .as_str()
                .or_else(|| action["node"]["id"].as_str())
                .unwrap_or_default();
            match action["kind"].as_str() {
                Some("create") => {
                    parents.insert(id.to_owned(), reference(&action["node"]["parent"]));
                    tagged.remove(id);
                    if action["node"]["collection_tags_known"].as_bool() == Some(true) {
                        let values = tags(&action["node"]["collection_tags"]);
                        if !values.is_empty() {
                            tagged.insert(id.to_owned(), values);
                        }
                    }
                }
                Some("set" | "set_property") => {
                    if let Some(parent) = parent_field(action) {
                        parents.insert(id.to_owned(), reference(parent));
                    }
                    if let Some(snapshot) = action.get("tag_snapshot") {
                        tagged.remove(id);
                        if snapshot["collection_tags_known"].as_bool().unwrap_or(true) {
                            let values = tags(&snapshot["collection_tags"]);
                            if !values.is_empty() {
                                tagged.insert(id.to_owned(), values);
                            }
                        }
                    }
                }
                Some("set_tags") => {
                    tagged.remove(id);
                    let values = tags(&action["tags"]);
                    if !values.is_empty() {
                        tagged.insert(id.to_owned(), values);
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
                            .collect()
                    };
                    tagged.retain(|id, _| !roots.iter().any(|root| under(ctx, &parents, id, root)));
                    for id in roots {
                        parents.insert(id.to_owned(), None);
                    }
                }
                _ => {}
            }
            let next = visible(ctx, &parents, &root, &tagged);
            let mut events: Vec<_> = prior
                .difference(&next)
                .map(|(id, tag)| (id.clone(), tag.clone(), false))
                .chain(
                    next.difference(&prior)
                        .map(|(id, tag)| (id.clone(), tag.clone(), true)),
                )
                .collect();
            events.sort();
            if !events.is_empty() {
                receipt.0.insert(index, events);
            }
            prior = next;
        }
        receipt
    }


    /// The incremental planner fires exactly the events the reference does, for random
    /// worlds (with detached subtrees and orphans waiting for their parent) and random
    /// batches of creates, reparents, removals and tag changes.
    #[test]
    fn incremental_planning_matches_the_full_recomputation() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |bound: usize| -> usize {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        for round in 0..300 {
            let mut nodes = vec![
                json!({"id":"game","class_name":"DataModel","name":"game"}),
                json!({"id":"collection","class_name":"CollectionService","name":"CollectionService","parent":"game"}),
            ];
            let count = 6 + next(30);
            for index in 0..count {
                let parent = match next(10) {
                    0 => json!(null),
                    1 => json!(format!("ghost{}", next(3))),
                    _ if index == 0 => json!("game"),
                    _ => json!(if next(4) == 0 { "game".to_string() } else { format!("n{}", next(index)) }),
                };
                nodes.push(json!({"id":format!("n{index}"),"class_name":"Folder","name":"n","parent":parent}));
            }
            let ctx = Rc::new(RefCell::new(
                world::World::from_snapshot(
                    &json!({"version":1,"sequence":0,"nodes":nodes,"services":{"CollectionService":"collection"}}),
                    None,
                )
                .unwrap(),
            ));
            let tag_names = ["a", "b", "c"];
            {
                let mut world = ctx.borrow_mut();
                for index in 0..count {
                    if next(2) == 0 {
                        let node = world.nodes.get_mut(&format!("n{index}")).unwrap();
                        node.collection_tags_known = true;
                        node.collection_tags = vec![tag_names[next(3)].to_string()];
                        if next(3) == 0 {
                            node.collection_tags.push(tag_names[next(3)].to_string());
                            node.collection_tags.dedup();
                        }
                    }
                }
            }
            let mut ids: Vec<String> = (0..count).map(|i| format!("n{i}")).collect();
            ids.extend((0..3).map(|i| format!("ghost{i}")));
            let mut actions = Vec::new();
            let mut fresh_ids = 0;
            for sequence in 1..=(4 + next(14)) as u64 {
                let target = ids[next(ids.len())].clone();
                let parent_choice = |next: &mut dyn FnMut(usize) -> usize, ids: &[String]| -> serde_json::Value {
                    match next(6) {
                        0 => json!(null),
                        1 => json!({"$ref":"game"}),
                        _ => json!({"$ref": ids[next(ids.len())].clone()}),
                    }
                };
                let random_tags = |next: &mut dyn FnMut(usize) -> usize| -> Vec<String> {
                    (0..next(3)).map(|_| tag_names[next(3)].to_string()).collect()
                };
                let action = match next(6) {
                    0 | 1 => {
                        let id = if next(4) == 0 { target.clone() } else {
                            fresh_ids += 1;
                            let id = format!("new{fresh_ids}");
                            ids.push(id.clone());
                            id
                        };
                        let tags = random_tags(&mut next);
                        let parent = match parent_choice(&mut next, &ids) {
                            serde_json::Value::Null => json!(null),
                            value => value["$ref"].clone(),
                        };
                        json!({"kind":"create","sequence":sequence,"node":{"id":id,"class_name":"Folder","name":"n","parent":parent,
                            "collection_tags_known": next(5) != 0, "collection_tags": tags}})
                    }
                    2 => json!({"kind":"set","sequence":sequence,"id":target,"fields":{"Parent":parent_choice(&mut next, &ids)}}),
                    3 => if next(2) == 0 {
                        json!({"kind":"destroy","sequence":sequence,"id":target})
                    } else {
                        json!({"kind":"remove","sequence":sequence,"ids":[target, ids[next(ids.len())].clone()]})
                    },
                    4 => json!({"kind":"set_tags","sequence":sequence,"id":target,"tags":random_tags(&mut next)}),
                    _ => json!({"kind":"set","sequence":sequence,"id":target,"fields":{},
                        "tag_snapshot":{"collection_tags_known": next(4) != 0, "collection_tags": random_tags(&mut next)}}),
                };
                actions.push(action);
            }
            let expected = reference_prepare(&ctx, &actions, Some(0)).0;
            let actual = prepare(&ctx, &actions, Some(0)).0;
            assert_eq!(actual, expected, "round {round}: {}", serde_json::to_string(&actions).unwrap());
        }
    }
}
