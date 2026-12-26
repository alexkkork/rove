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
#[cfg(test)]
fn tagged(ctx: &WorldRef) -> HashMap<String, Vec<String>> {
    // Include shared records even before their first local edit.
    ctx.borrow().nodes.live_local_tags().into_iter().collect()
}
#[cfg(test)]
thread_local! {
    /// Answer subtree queries from the full index, the way the walk fails over.
    static FULL_INDEX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn world_tags_of(ctx: &WorldRef, id: &str) -> Vec<String> {
    let w = ctx.borrow();
    if !w.nodes.is_live(id) { return Vec::new(); }
    w.nodes.tags_of(id).unwrap_or_default()
}

/// Index every tagged instance (world and this batch) under each of its ancestors.
fn build_full(
    ctx: &WorldRef,
    parents: &HashMap<String, Option<String>>,
    overrides: &HashMap<String, Vec<String>>,
    index: &mut Index,
) {
    // The live tagged instances, the ones `world_tags_of` gives tags. Read
    // once: copying every one's tags into a map and reading them again was
    // half of this index in a game with tens of thousands (Brookhaven).
    let mut world_tagged = Vec::new();
    ctx.borrow().nodes.visit_live_tags(|id, _| world_tagged.push(id.to_owned()));
    for tagged_id in &world_tagged {
        if overrides.get(tagged_id).is_none_or(|tags| !tags.is_empty()) {
            index.add(ctx, parents, tagged_id);
        }
    }
    for (tagged_id, tags) in overrides {
        if !tags.is_empty() {
            index.add(ctx, parents, tagged_id);
        }
    }
}

/// `id` and every instance that may be a tagged instance under it after this batch's
/// earlier actions: the instances the batch moved or created under it, and every
/// instance tagged, or retagged by the batch, in the world subtrees of those and of
/// `id`. A superset of the tagged instances under `id`; None would send the batch
/// to the full index.
///
/// The walk follows the batch's edges by parent (`kids`) and the world's child
/// index, pruned where the batch moved an instance away: a few lookups for a new
/// instance, where checking every instance the batch had placed so far made a
/// large streaming batch quadratic.
fn lazy_under(
    ctx: &WorldRef,
    parents: &HashMap<String, Option<String>>,
    kids: &HashMap<String, Vec<String>>,
    overrides: &HashMap<String, Vec<String>>,
    id: &str,
) -> Option<HashSet<String>> {
    let world = ctx.borrow();
    let mut out = HashSet::new();
    out.insert(id.to_owned());
    let mut roots = vec![id.to_owned()];
    let mut walked = HashSet::new();
    walked.insert(id.to_owned());
    while let Some(root) = roots.pop() {
        // Instances the batch placed keep their place in the world index;
        // they are reached through `kids` from wherever they are now.
        let below = world::world_descendants_except(&world, &root, |child| parents.contains_key(child));
        for node in std::iter::once(&root).chain(below.iter()) {
            if node != &root && (overrides.contains_key(node)
                || world.nodes.tags_of(node).is_some_and(|tags| !tags.is_empty()))
            {
                out.insert(node.clone());
            }
            for child in kids.get(node).into_iter().flatten() {
                if parents.get(child).is_some_and(|parent| parent.as_ref() == Some(node))
                    && walked.insert(child.clone())
                {
                    out.insert(child.clone());
                    roots.push(child.clone());
                }
            }
        }
    }
    Some(out)
}

/// Give `id` the parent `parent` for the rest of the batch, in both directions.
fn place(
    parents: &mut HashMap<String, Option<String>>,
    kids: &mut HashMap<String, Vec<String>>,
    id: String,
    parent: Option<String>,
) {
    if let Some(parent) = &parent {
        kids.entry(parent.clone()).or_default().push(id.clone());
    }
    parents.insert(id, parent);
}

fn root(ctx: &WorldRef) -> Option<String> {
    world::preferred_game(&ctx.borrow())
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
struct Index(HashMap<String, Vec<std::rc::Rc<str>>, foldhash::fast::RandomState>);
impl Index {
    // Walks the ancestry borrowed, and shares one id per tagged instance:
    // a full index of a large game (Brookhaven) allocated a key and a copy
    // of the id at every level for every tagged instance, on each batch.
    fn add(&mut self, ctx: &WorldRef, parents: &HashMap<String, Option<String>>, tagged: &str) {
        let shared: std::rc::Rc<str> = tagged.into();
        let world = ctx.borrow();
        let mut remaining = world.nodes.len().saturating_add(parents.len()).saturating_add(1);
        let mut current = Some(std::borrow::Cow::Borrowed(tagged));
        while let Some(id) = current {
            if remaining == 0 {
                break;
            }
            remaining -= 1;
            match self.0.get_mut(id.as_ref()) {
                Some(below) => below.push(shared.clone()),
                None => { self.0.insert(id.to_string(), vec![shared.clone()]); }
            }
            current = match parents.get(id.as_ref()) {
                Some(parent) => parent.as_deref().map(std::borrow::Cow::Borrowed),
                None => world.nodes.live_parent_str(&id),
            };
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
        let mut out: HashSet<String> = self.0.get(id).into_iter().flatten().map(|id| id.to_string()).collect();
        out.insert(id.to_owned());
        out
    }
}

/// An Actor snapshot exposes only final membership. Parent overrides
/// can make that differ from root, so compare the fork before and after sync.
pub(super) struct Snapshot {
    candidates: Option<HashSet<String>>,
    before: HashSet<(String, String)>,
}

#[cfg(test)]
thread_local! {
    /// Tag snapshots that checked the tagged instances below changed ones.
    pub(super) static TAG_SNAPSHOT_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Tag snapshots that read every tagged instance (before and after).
    pub(super) static TAG_SNAPSHOT_FULL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether `start` is live and its live parents lead to `game`. Each answer is kept for
/// every instance the walk passed: the tagged instances of a map share most of their
/// ancestors, and a full scan walked the same folders once per tagged instance.
fn reaches_game<'w>(
    w: &'w world::World,
    game: &str,
    known: &mut HashMap<&'w str, bool, foldhash::fast::RandomState>,
    path: &mut Vec<&'w str>,
    start: &'w str,
) -> bool {
    path.clear();
    let mut current = start;
    let mut answer = false;
    for _ in 0..w.nodes.len() {
        if let Some(&seen) = known.get(current) {
            answer = seen;
            break;
        }
        path.push(current);
        let Some((_, true, Some(parent))) = w.nodes.ancestry_ref(current) else { break };
        if parent == game {
            answer = true;
            break;
        }
        current = parent;
    }
    for &node in path.iter() {
        known.insert(node, answer);
    }
    answer
}

fn visible_tags(w: &world::World, candidates: Option<&HashSet<String>>) -> HashSet<(String, String)> {
    let mut result = HashSet::new();
    let Some(game) = world::preferred_game(w) else { return result };
    let mut known = HashMap::default();
    let mut path = Vec::new();
    let mut visit = |id: &str, tags: &[String]| {
        if tags.is_empty() || id == game { return; }
        let Some((_, true, Some(parent))) = w.nodes.ancestry_ref(id) else { return };
        if parent == game || reaches_game(w, &game, &mut known, &mut path, parent) {
            result.extend(tags.iter().map(|tag| (id.to_owned(), tag.clone())));
        }
    };
    if let Some(ids) = candidates {
        for id in ids {
            if let Some(tags) = w.nodes.tags_of(id) { visit(id, &tags); }
        }
    } else {
        w.nodes.visit_live_tags(visit);
    }
    result
}

/// Whether `start` or one of its parents (live or not) is in `changed`, with
/// the answers kept for every instance the walk passed, as in `reaches_game`.
fn reaches_changed<'w>(
    w: &'w world::World,
    changed: &HashSet<String>,
    known: &mut HashMap<&'w str, bool, foldhash::fast::RandomState>,
    path: &mut Vec<&'w str>,
    start: &'w str,
) -> bool {
    path.clear();
    let mut current = start;
    let mut answer = false;
    for _ in 0..w.nodes.len() {
        if let Some(&seen) = known.get(current) {
            answer = seen;
            break;
        }
        path.push(current);
        if changed.contains(current) {
            answer = true;
            break;
        }
        let Some((_, _, Some(parent))) = w.nodes.ancestry_ref(current) else { break };
        current = parent;
    }
    for &node in path.iter() {
        known.insert(node, answer);
    }
    answer
}

/// Adds to `ids` the tagged instances of `w` at or below an instance in `changed`:
/// a reparent, a removal or a parent that arrives changes whether the tags below
/// it are in the DataModel without writing those instances.
fn tagged_at_or_below(w: &world::World, changed: &HashSet<String>, ids: &mut HashSet<String>) {
    if changed.is_empty() {
        return;
    }
    let mut known = HashMap::default();
    let mut path = Vec::new();
    w.nodes.visit_live_tagged_ids(|id| {
        if ids.contains(id) {
            return;
        }
        let below = changed.contains(id)
            || w.nodes.ancestry_ref(id).and_then(|(_, _, parent)| parent)
                .is_some_and(|parent| reaches_changed(w, changed, &mut known, &mut path, parent));
        if below {
            ids.insert(id.to_owned());
        }
    });
}

impl Snapshot {
    /// `moved`: the instances whose header changed on either side since `cursors`
    /// were taken (`World::sync_actor_fork` keeps both header logs' marks).
    pub(super) fn capture(
        actor: &world::World, root: &world::World,
        cursors: Option<(world::SyncCursor, world::SyncCursor)>,
        moved: HashSet<String>,
    ) -> Option<Self> {
        // Only general writes can change a tag: skip pose and visual churn. Whether
        // a tagged instance is in the DataModel changes only with a header at or
        // above it, so the tagged instances below a moved one are checked too
        // (in the fork before the merge, and in root, where a parent that arrived
        // takes back the orphans the fork had detached). Reading every tagged
        // instance before and after is left for log expiry.
        let candidates = cursors.and_then(|(own, source)| {
            let mut ids = HashSet::new();
            let mut note = |id: &str| {
                if !ids.contains(id) && (actor.nodes.may_have_attributes_or_tags(id)
                    || root.nodes.may_have_attributes_or_tags(id)) {
                    ids.insert(id.to_owned());
                }
            };
            if !(actor.nodes.general_changes_since(own, &mut note)
                && root.nodes.general_changes_since(source, &mut note))
            {
                return None;
            }
            if !moved.is_empty() {
                if world::preferred_game(actor) != world::preferred_game(root) {
                    return None;
                }
                #[cfg(test)]
                TAG_SNAPSHOT_SCANS.with(|scans| scans.set(scans.get() + 1));
                tagged_at_or_below(actor, &moved, &mut ids);
                tagged_at_or_below(root, &moved, &mut ids);
            }
            Some(ids)
        });
        if candidates.as_ref().is_some_and(HashSet::is_empty) { return None; }
        #[cfg(test)]
        if candidates.is_none() {
            TAG_SNAPSHOT_FULL.with(|full| full.set(full.get() + 1));
        }
        let before = visible_tags(actor, candidates.as_ref());
        Some(Self { candidates, before })
    }

    pub(super) fn supplement(mut self, actor: &world::World, receipt: &mut Receipt, after_rows: usize) {
        // Reconstruct what listeners will see after the ordered edits. A tag
        // can be added and removed several times before the final snapshot.
        if !receipt.0.is_empty() {
            let mut indices: Vec<_> = receipt.0.keys().copied().collect();
            indices.sort_unstable();
            for index in indices {
                for (id, tag, added) in &receipt.0[&index] {
                    if self.candidates.as_ref().is_some_and(|ids| !ids.contains(id)) { continue; }
                    let pair = (id.clone(), tag.clone());
                    if *added {
                        self.before.insert(pair);
                    } else {
                        self.before.remove(&pair);
                    }
                }
            }
        }
        let after = visible_tags(actor, self.candidates.as_ref());
        let mut changes: Vec<_> = self.before.symmetric_difference(&after)
            .map(|pair| (pair.0.clone(), pair.1.clone(), after.contains(pair))).collect();
        changes.sort_unstable();
        if !changes.is_empty() { receipt.0.insert(after_rows, changes); }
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
    prepare_shared(ctx, actions, previous, None, &HashMap::new())
}

pub(super) fn prepare_shared(
    ctx: &WorldRef,
    actions: &[Json],
    previous: Option<u64>,
    shared: Option<&crate::engine_world_view::SharedProjectedWorldView>,
    early: &HashMap<usize, String>,
) -> Receipt {
    prepare_received(ctx, actions, previous, shared, early, &Default::default())
}

pub(super) fn prepare_received(
    ctx: &WorldRef, actions: &[Json], previous: Option<u64>,
    shared: Option<&crate::engine_world_view::SharedProjectedWorldView>,
    early: &HashMap<usize, String>, hierarchy: &super::hierarchy_events::Receipt,
) -> Receipt {
    let fresh = |row: &Json| previous.is_none_or(|seq| row["sequence"].as_u64().unwrap_or(0) > seq);
    let mut receipt = Receipt::default();
    if !ctx.borrow().services.contains_key("CollectionService")
        || !actions.iter().any(|a| fresh(a) && relevant(a))
    {
        return receipt;
    }
    let Some(original_root) = root(ctx) else {
        return receipt;
    };
    let mut root = original_root.as_str();
    // Tags as the world had them before this batch.
    let world_tags = |id: &str| world_tags_of(ctx, id);
    // Tag changes made by earlier actions of this batch (an empty list: no tags).
    let mut overrides: HashMap<String, Vec<String>> = HashMap::new();
    let tags_of = |overrides: &HashMap<String, Vec<String>>, id: &str| -> Vec<String> {
        overrides.get(id).cloned().unwrap_or_else(|| world_tags(id))
    };
    let mut parents: HashMap<String, Option<String>> = HashMap::new();
    // The same edges by parent, for walking the batch's subtrees down.
    let mut kids: HashMap<String, Vec<String>> = HashMap::new();
    let mut index = Index::default();
    let mut full_index = false;
    // Answering subtree queries from the subtree itself (see `lazy_under`).
    let mut lazy = false;
    // Visible tags per instance before the current action, for instances already
    // touched by this batch; any other instance still has its world state.
    let mut prior: HashMap<String, Vec<String>> = HashMap::new();
    let orphan_parents = ctx.borrow().nodes.orphan_parents();
    let tolerate = previous.is_some() && ctx.borrow().tolerate_unknown_sets;
    let mut pending_tags = HashMap::new();
    let mut existence = HashMap::new();
    // A shared view reflects the end of the batch. Never announce a later
    // tag edit at creation time. Build this index only for projected tags.
    let mut last_write = None;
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
        // A pending parent is applied at creation. Publishing a tag before
        // that point would pass nil to the added-signal callback.
        if tolerate && matches!(kind, Some("set" | "set_property" | "set_tags"))
            && !existence.get(id.as_str()).copied().unwrap_or_else(|| ctx.borrow().nodes.is_live(&id))
        {
            let key = action["id"].as_str().unwrap_or_default();
            if kind == Some("set_tags") {
                pending_tags.insert(key, Some(tags(&action["tags"])));
            } else if let Some(snapshot) = action.get("tag_snapshot") {
                pending_tags.insert(key, snapshot["collection_tags_known"].as_bool().unwrap_or(true)
                    .then(|| tags(&snapshot["collection_tags"])));
            }
            continue;
        }
        let reparents = matches!(kind, Some("set" | "set_property")) && parent_field(action).is_some();
        let replaces_root = kind == Some("create") && root == world::SNAPSHOT_ROOT
            && action["node"]["class_name"] == "DataModel" && id != root;
        let needs_full = replaces_root || matches!(kind, Some("remove" | "destroy"))
            || reparents
            || (kind == Some("create")
                && (ctx.borrow().nodes.contains_key(&id) || orphan_parents.contains(&id)));
        if needs_full && !full_index && !lazy {
            #[cfg(test)]
            if FULL_INDEX.with(std::cell::Cell::get) {
                full_index = true;
                build_full(ctx, &parents, &overrides, &mut index);
            }
            lazy = !full_index;
        }
        // Tagged instances under `target` after the actions so far.
        let under_set = |index: &mut Index, lazy: &mut bool, full_index: &mut bool,
                             parents: &HashMap<String, Option<String>>,
                             kids: &HashMap<String, Vec<String>>,
                             overrides: &HashMap<String, Vec<String>>, target: &str| -> HashSet<String> {
            if *lazy {
                if let Some(set) = lazy_under(ctx, parents, kids, overrides, target) {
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
            if tags.is_empty() || candidate == original_root || !under(ctx, &HashMap::new(), candidate, &original_root) {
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
                if replaces_root {
                    // The old and new trees can both contain tagged descendants,
                    // including orphans waiting on this root from a prior batch.
                    for candidate in under_set(&mut index, &mut lazy, &mut full_index, &parents, &kids, &overrides, root) {
                        note(&mut candidates, &mut befores, &mut prior, candidate);
                    }
                    root = action["node"]["id"].as_str().unwrap_or(root);
                    let w = ctx.borrow();
                    for service in w.services.values() {
                        if w.nodes.server_owned(service) == Some(false)
                            && w.nodes.live_parent_str(service).as_deref() == Some(world::SNAPSHOT_ROOT)
                            && !parents.contains_key(service)
                        {
                            place(&mut parents, &mut kids, service.clone(), Some(root.to_owned()));
                        }
                    }
                }
                for candidate in under_set(&mut index, &mut lazy, &mut full_index, &parents, &kids, &overrides, &id) {
                    note(&mut candidates, &mut befores, &mut prior, candidate);
                }
                let parent = reference(&action["node"]["parent"])
                    .or_else(|| early.get(&index_in_batch).cloned());
                place(&mut parents, &mut kids, id.clone(), parent);
                let record = &action["node"];
                let earlier = if tolerate {
                    existence.insert(record["id"].as_str().unwrap_or_default(), true);
                    let pending = pending_tags.remove(id.as_str());
                    let saved = ctx.borrow().queued_tags(&id).map(tags);
                    if saved.is_some() {
                        pending_tags.insert(record["id"].as_str().unwrap_or_default(), None);
                    }
                    pending.unwrap_or(saved)
                } else { None };
                let values = if record["collection_tags_known"].as_bool() == Some(false) {
                    Vec::new()
                } else if record["collection_tags_origin"] == "constructor_default" {
                    earlier.unwrap_or_default()
                } else if tolerate && record.get("collection_tags").is_none() && earlier.is_some()
                    && !shared.and_then(|view| view.lookup_node(&id)).is_some_and(|p|
                        p.raw().record_field("collection_tags_known") == Some(Json::Bool(true)))
                {
                    earlier.unwrap()
                } else if record.get("collection_tags").is_none() && shared.is_some() {
                    let projected = shared.and_then(|view| view.lookup_node(&id));
                    let values = world::create_tags(record, projected.as_ref());
                    if values.is_empty() {
                        values
                    } else {
                        let writes = last_write.get_or_insert_with(|| {
                            let mut writes = HashMap::new();
                            for (i, row) in actions.iter().enumerate().filter(|(_, a)| fresh(a)) {
                                let target = match row["kind"].as_str() {
                                    Some("create") => row["node"]["id"].as_str(),
                                    Some("set_tags") => row["id"].as_str(),
                                    Some("set" | "set_property") if row.get("tag_snapshot").is_some() => row["id"].as_str(),
                                    _ => None,
                                };
                                if let Some(target) = target {
                                    writes.insert(target, i);
                                }
                            }
                            writes
                        });
                        if writes.get(id.as_str()) == Some(&index_in_batch) { values } else { Vec::new() }
                    }
                } else if world::create_tags_known(record, shared.and_then(|v| v.lookup_node(&id)).as_ref()) {
                    tags(&record["collection_tags"])
                } else {
                    Vec::new()
                };
                let tagged_now = !values.is_empty();
                overrides.insert(id.clone(), values);
                if tagged_now {
                    index.add(ctx, &parents, &id);
                }
                index.moved(ctx, &parents, &id);
                for candidate in under_set(&mut index, &mut lazy, &mut full_index, &parents, &kids, &overrides, &id) {
                    note(&mut candidates, &mut befores, &mut prior, candidate);
                }
            }
            Some("set" | "set_property") => {
                if let Some(parent) = parent_field(action) {
                    for candidate in under_set(&mut index, &mut lazy, &mut full_index, &parents, &kids, &overrides, &id) {
                        note(&mut candidates, &mut befores, &mut prior, candidate);
                    }
                    place(&mut parents, &mut kids, id.clone(), reference(parent));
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
                if root != world::SNAPSHOT_ROOT && roots.iter().any(|id| id == root)
                    && !roots.iter().any(|id| id == world::SNAPSHOT_ROOT)
                    && ctx.borrow().nodes.is_live(world::SNAPSHOT_ROOT)
                {
                    root = world::SNAPSHOT_ROOT;
                    for target in [original_root.as_str(), root] {
                        for candidate in under_set(&mut index, &mut lazy, &mut full_index, &parents, &kids, &overrides, target) {
                            note(&mut candidates, &mut befores, &mut prior, candidate);
                        }
                    }
                    let w = ctx.borrow();
                    for id in w.services.values() {
                        if w.nodes.server_owned(id) == Some(false) && !roots.contains(id)
                            && parents.get(id).cloned().unwrap_or_else(|| w.nodes.live_parent(id))
                                .is_some_and(|parent| roots.contains(&parent))
                        {
                            place(&mut parents, &mut kids, id.clone(), Some(root.to_owned()));
                        }
                    }
                }
                for removed in &roots {
                    for candidate in under_set(&mut index, &mut lazy, &mut full_index, &parents, &kids, &overrides, removed) {
                        note(&mut candidates, &mut befores, &mut prior, candidate.clone());
                        if !tags_of(&overrides, &candidate).is_empty()
                            && under(ctx, &parents, &candidate, removed)
                        {
                            overrides.insert(candidate, Vec::new());
                        }
                    }
                }
                if tolerate {
                    for removed in action["id"].as_str().into_iter()
                        .chain(action["ids"].as_array().into_iter().flatten().filter_map(Json::as_str))
                        .chain(hierarchy.removed(index_in_batch))
                    {
                        pending_tags.insert(removed, None);
                        existence.insert(removed, false);
                    }
                }
                for removed in roots {
                    place(&mut parents, &mut kids, removed, None);
                }
            }
            _ => {}
        }
        let mut events = Vec::new();
        for candidate in candidates {
            let tags_now = tags_of(&overrides, &candidate);
            let now: Vec<String> = if !tags_now.is_empty()
                && candidate != root
                && under(ctx, &parents, &candidate, root)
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
#[path = "collection_full_index_tests.rs"]
mod full_index_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView};
    use rove_client_core::{schema::Schema, world::WorldStore};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn received_root_admits_tagged_children_in_either_order() {
        for child_first in [false, true] {
            let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&json!({
                "version":1,"sequence":0,"services":{"CollectionService":"collection"},
                "nodes":[{"id":"collection","class_name":"CollectionService","name":"CollectionService"}]
            }), None).unwrap()));
            let game = json!({"id":"real","class_name":"DataModel","name":"received"});
            let part = json!({"id":"p","class_name":"Part","name":"part","parent":"real",
                "collection_tags_known":true,"collection_tags":["watch"]});
            let nodes = if child_first { [part, game] } else { [game, part] };
            let actions = nodes.into_iter().enumerate().map(|(i,node)|
                json!({"kind":"create","sequence":i+1,"node":node})).collect::<Vec<_>>();
            let receipt = prepare(&ctx, &actions, Some(0));
            assert_eq!(receipt.0, HashMap::from([(1, vec![("p".into(),"watch".into(),true)])]));
        }
    }

    #[test]
    fn root_replacement_excludes_old_tags_but_keeps_local_service_children() {
        let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&json!({
            "version":1,"sequence":0,"services":{"CollectionService":"collection"},
            "nodes":[
                {"id":"collection","class_name":"CollectionService","name":"CollectionService","server_owned":false},
                {"id":"kept","class_name":"Folder","name":"kept","parent":"collection",
                    "collection_tags_known":true,"collection_tags":["watch"]},
                {"id":"old","class_name":"Folder","name":"old","parent":world::SNAPSHOT_ROOT,
                    "collection_tags_known":true,"collection_tags":["watch"]}
            ]
        }), None).unwrap()));
        let actions = [json!({"kind":"create","sequence":1,"node":{
            "id":"real","class_name":"DataModel","name":"received"}})];
        let receipt = prepare(&ctx, &actions, Some(0));
        assert_eq!(receipt.0, HashMap::from([(0, vec![("old".into(),"watch".into(),false)])]));
    }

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
    pub(super) fn reference_prepare(ctx: &WorldRef, actions: &[Json], previous: Option<u64>) -> Receipt {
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
    /// batches of creates, reparents, removals and tag changes, whether subtree queries
    /// walk the batch or read the full index.
    #[test]
    fn incremental_planning_matches_the_full_recomputation() {
        random_batches_match_the_reference(0x2545_f491_4f6c_dd1d, 300, (6, 30), (4, 14), 6);
    }

    /// The same for streaming-sized batches, mostly new instances under each other
    /// and under the world, past the size at which the planner once switched to the
    /// full index.
    #[test]
    fn large_batches_plan_the_same_events_as_the_reference() {
        random_batches_match_the_reference(0xd1b5_4a32_d192_ed03, 10, (20, 60), (260, 400), 12);
    }

    fn random_batches_match_the_reference(
        mut seed: u64, rounds: usize, world_size: (usize, usize), batch: (usize, usize), kinds: usize,
    ) {
        let mut next = |bound: usize| -> usize {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        for round in 0..rounds {
            let mut nodes = vec![
                json!({"id":"game","class_name":"DataModel","name":"game"}),
                json!({"id":"collection","class_name":"CollectionService","name":"CollectionService","parent":"game"}),
            ];
            let count = world_size.0 + next(world_size.1);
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
            for sequence in 1..=(batch.0 + next(batch.1)) as u64 {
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
                // Kinds past the six below are creates.
                let action = match next(kinds) {
                    2 => json!({"kind":"set","sequence":sequence,"id":target,"fields":{"Parent":parent_choice(&mut next, &ids)}}),
                    3 => if next(2) == 0 {
                        json!({"kind":"destroy","sequence":sequence,"id":target})
                    } else {
                        json!({"kind":"remove","sequence":sequence,"ids":[target, ids[next(ids.len())].clone()]})
                    },
                    4 => json!({"kind":"set_tags","sequence":sequence,"id":target,"tags":random_tags(&mut next)}),
                    5 => json!({"kind":"set","sequence":sequence,"id":target,"fields":{},
                        "tag_snapshot":{"collection_tags_known": next(4) != 0, "collection_tags": random_tags(&mut next)}}),
                    _ => {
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
                };
                actions.push(action);
            }
            let expected = reference_prepare(&ctx, &actions, Some(0)).0;
            let actual = prepare(&ctx, &actions, Some(0)).0;
            assert_eq!(actual, expected, "round {round}: {}", serde_json::to_string(&actions).unwrap());
            FULL_INDEX.with(|full| full.set(true));
            let full = prepare(&ctx, &actions, Some(0)).0;
            FULL_INDEX.with(|full| full.set(false));
            assert_eq!(full, expected, "round {round}, full index: {}", serde_json::to_string(&actions).unwrap());
        }
    }
}
