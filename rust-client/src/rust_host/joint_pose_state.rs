//! Keep registration baselines per VM and applied motor targets on affected nodes.
use super::*;

pub(super) const MOTOR: &str = "__RoveMotorPoseState";
pub(super) const RECEIVED: &str = "__RoveJointReceivedPose";
#[derive(Default)]
pub(super) struct State {
    pub active: HashMap<String, (String, String)>,
    pub pending: HashSet<String>,
    pub dirty: bool,
}
struct Entry {
    world: Weak<RefCell<world::World>>,
    state: Rc<RefCell<State>>,
}
#[derive(Clone, Default)]
struct Registry(Rc<RefCell<HashMap<usize, Entry>>>);

pub(super) fn state(lua: &Lua, ctx: &WorldRef) -> mlua::Result<Rc<RefCell<State>>> {
    let registry = if let Some(r) = lua.app_data_ref::<Registry>() {
        r.clone()
    } else {
        let r = Registry::default();
        lua.set_app_data(r.clone());
        r
    };
    let token = Rc::as_ptr(ctx) as usize;
    if let Some(entry) = registry.0.borrow().get(&token) {
        if entry.world.upgrade().is_some_and(|w| Rc::ptr_eq(&w, ctx)) {
            return Ok(entry.state.clone());
        }
    }
    registry
        .0
        .borrow_mut()
        .retain(|_, v| v.world.strong_count() > 0);
    if registry.0.borrow().len() >= 32 {
        return Err(err("joint pose world limit exceeded"));
    }
    let graph = Graph::build(ctx, Scope::Rigid)?;
    let mut value = State::default();
    for e in &graph.edges {
        if e.active && e.class != "WeldConstraint" {
            value
                .active
                .insert(e.id.clone(), (e.a.clone().unwrap(), e.b.clone().unwrap()));
        }
        if motor_state(ctx, &e.id).is_some_and(|v| v["pending"] == true) {
            value.pending.insert(e.id.clone());
        }
    }
    let value = Rc::new(RefCell::new(value));
    registry.0.borrow_mut().insert(
        token,
        Entry {
            world: Rc::downgrade(ctx),
            state: value.clone(),
        },
    );
    Ok(value)
}
pub(super) fn motor_state(ctx: &WorldRef, id: &str) -> Option<Json> {
    // Read without expanding: this runs for every joint when the joint
    // graph is first built, and untouched received joints have no state.
    ctx.borrow()
        .nodes
        .with_node(id, |n| n.properties.get(MOTOR).cloned())
        .flatten()
}

/// One field of a joint's motor state, copying only that field.
pub(super) fn motor_field(ctx: &WorldRef, id: &str, field: &str) -> Option<Json> {
    ctx.borrow()
        .nodes
        .with_node(id, |n| n.properties.get(MOTOR).and_then(|v| v.get(field)).cloned())
        .flatten()
}

pub(crate) fn remember_received_motor(
    node: &mut world::Node,
    fields: &serde_json::Map<String, Json>,
    sequence: u64,
) {
    if node.class_name == "Motor6D" && fields.contains_key("Transform") {
        let applied = node
            .properties
            .get(MOTOR)
            .and_then(|v| v.get("applied"))
            .cloned()
            .or_else(|| world::node_property(node, "Transform"))
            .unwrap_or(Json::Null);
        node.properties.insert(
            MOTOR.into(),
            json!({"applied":applied,"pending":true,"source":sequence}),
        );
    }
    if fields.keys().any(|k| {
        matches!(
            k.as_str(),
            "CFrame" | "Position" | "Orientation" | "Rotation"
        )
    }) {
        node.properties.remove(RECEIVED);
    }
}
pub(crate) fn received_property(node: &world::Node, key: &str) -> Option<Json> {
    received_property_ref(node, key).cloned()
}

pub(crate) fn received_property_ref<'a>(node: &'a world::Node, key: &str) -> Option<&'a Json> {
    node.properties.get(RECEIVED)?.get("fields")?.get(key)
}
pub(crate) fn received_revision(node: &world::Node, key: &str) -> Option<u64> {
    received_property(node, key)?;
    node.properties.get(RECEIVED)?["sequence"].as_u64()
}
pub(crate) fn preserve_received(
    node: &world::Node,
    properties: &mut serde_json::Map<String, Json>,
) {
    if let Some(fields) = node
        .properties
        .get(RECEIVED)
        .and_then(|v| v["fields"].as_object())
    {
        for (key, value) in fields {
            if !node.local_overrides.contains_key(key) {
                properties.insert(key.clone(), value.clone());
            }
        }
    }
    properties.remove(RECEIVED);
}
pub(crate) fn changed(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<()> {
    if !matches!(
        key,
        "Parent" | "Anchored" | "Enabled" | "Part0" | "Part1" | "Transform"
    ) {
        return Ok(());
    }
    let s = state(lua, ctx)?;
    let mut s = s.borrow_mut();
    if key == "Transform" {
        if motor_field(ctx, id, "pending") == Some(Json::Bool(true)) {
            s.pending.insert(id.into());
        }
    } else if key == "Parent" {
        if s.active.is_empty() {
            s.dirty = true;
            return Ok(());
        }
        // Joints moved with this subtree: walk up from each active joint and
        // its parts (a handful) instead of collecting every descendant,
        // which rebuilt a child index on each reparent.
        // Joints in one model share their ancestors, so each walk records its answer for
        // every instance it passed and later walks stop at the first known one.
        let world = ctx.borrow();
        // A leaf-class subtree (GUI, effects, values...) holds no joint and no part, so
        // no active joint moved with it. UI reparents are frequent, and each one walked
        // the ancestry of every active joint.
        if crate::rust_host::joint_graph::leaf_instance(&world, id) {
            drop(world);
            s.dirty = true;
            return Ok(());
        }
        // A subtree smaller than the active joints is cheaper to list (from the shared
        // child index) than walking up from every joint and part; a destroyed instance is
        // in neither list once `activations` runs, so the outcome is the same.
        let limit = s.active.len().saturating_mul(3);
        if let Some(nodes) = crate::rust_host::world::indexed_subtree(&world, id, limit)
            .filter(|nodes| nodes.len() <= limit)
        {
            let mut moved: HashSet<&str> = nodes.iter().map(String::as_str).collect();
            moved.insert(id);
            s.active.retain(|joint, (a, b)| {
                !moved.contains(joint.as_str()) && !moved.contains(a.as_str()) && !moved.contains(b.as_str())
            });
            drop(world);
            s.dirty = true;
            return Ok(());
        }
        let mut known: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        let mut in_subtree = |node: &str| {
            if node == id {
                return true;
            }
            if let Some(&answer) = known.get(node) {
                return answer;
            }
            let mut path = Vec::new();
            let mut current = Some(node.to_owned());
            let mut answer = false;
            for _ in 0..256 {
                match current {
                    Some(ref n) if n == id => {
                        answer = true;
                        break;
                    }
                    Some(n) => {
                        if let Some(&seen) = known.get(&n) {
                            answer = seen;
                            break;
                        }
                        current = world.nodes.parent(&n).flatten();
                        path.push(n);
                    }
                    None => break,
                }
            }
            for n in path {
                known.insert(n, answer);
            }
            answer
        };
        s.active.retain(|joint, (a, b)| !in_subtree(joint) && !in_subtree(a) && !in_subtree(b));
        drop(world);
        s.dirty = true;
    } else if key == "Anchored" && world::is_a(ctx, id, "BasePart") {
        s.dirty = true;
    } else if crate::rust_host::joint_graph::is_joint(ctx, id) {
        s.active.remove(id);
        s.dirty = true;
    }
    Ok(())
}
pub(super) fn activations(s: &mut State, graph: &Graph) -> HashSet<String> {
    // Usually nothing changed (this runs every frame an animated joint moved, over every
    // edge of a big world): compare first, and only rebuild the map, with its copies of
    // every id, when some active edge differs or went away.
    let mut pending = HashSet::new();
    let mut ids = std::collections::HashSet::<&str, foldhash::fast::RandomState>::with_capacity_and_hasher(
        s.active.len(),
        Default::default(),
    );
    for edge in &graph.edges {
        if edge.active && edge.class != "WeldConstraint" {
            let same = s.active.get(&edge.id).is_some_and(|(a, b)| {
                edge.a.as_ref() == Some(a) && edge.b.as_ref() == Some(b)
            });
            if !same {
                pending.insert(edge.id.clone());
            }
            ids.insert(&edge.id);
        }
    }
    if pending.is_empty() && ids.len() == s.active.len() {
        s.dirty = false;
        return pending;
    }
    pending.clear();
    let mut active = HashMap::new();
    for edge in &graph.edges {
        if edge.active && edge.class != "WeldConstraint" {
            let pair = (edge.a.clone().unwrap(), edge.b.clone().unwrap());
            if s.active.get(&edge.id) != Some(&pair) {
                pending.insert(edge.id.clone());
            }
            active.insert(edge.id.clone(), pair);
        }
    }
    s.active = active;
    s.dirty = false;
    pending
}
pub(super) fn finish(
    ctx: &WorldRef,
    state: &Rc<RefCell<State>>,
    ids: &HashSet<String>,
    success: bool,
) {
    let mut w = ctx.borrow_mut();
    let mut state = state.borrow_mut();
    for id in ids {
        state.pending.remove(id);
        if let Some(node) = w.nodes.get_mut(id) {
            if success {
                node.properties.remove(MOTOR);
            } else if let Some(value) = node.properties.get_mut(MOTOR) {
                value["pending"] = json!(false);
            }
        }
    }
}
