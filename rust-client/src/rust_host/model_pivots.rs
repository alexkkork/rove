//! Model bounds, explicit/automatic pivots and drift-resistant local movement.
use super::*;
use mlua::Vector;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    rc::{Rc, Weak},
};

const MARKER: &str = "__RoveWorldPivotSet";
/// One model's descendants; the whole world may be far larger (big games have
/// several hundred thousand instances), so that isn't the limit.
const MAX_NODES: usize = 500_000;
const MAX_WORLD_NODES: usize = 4_000_000;
const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;
#[path = "character_pivot_intents.rs"]
mod character_pivot_intents;
#[path = "model_move_to.rs"]
mod move_to;

#[path = "attachment_transforms.rs"]
pub(crate) mod attachments;
#[path = "bulk_move.rs"]
pub(crate) mod bulk_move;
#[path = "joint_poses.rs"]
pub(crate) mod joint_poses;
#[path = "model_scaling.rs"]
pub(crate) mod scaling;

// Keep cached transforms as numbers, not JSON copies of the received scene.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Frame {
    p: [f64; 3],
    r: [f64; 9],
}
impl Frame {
    fn identity() -> Self {
        Self {
            p: [0.; 3],
            r: [1., 0., 0., 0., 1., 0., 0., 0., 1.],
        }
    }
    fn from_cf(cf: &CFrameValue) -> mlua::Result<Self> {
        if !cf.rotation_known
            || cf
                .position
                .iter()
                .any(|v| !v.is_finite() || v.abs() > f32::MAX as f64)
            || cf.rotation.iter().any(|v| !v.is_finite())
        {
            return Err(err("pivot requires a finite, complete CFrame"));
        }
        // Roblox never refuses a pivot's rotation: a mirrored (left-handed)
        // orthonormal rotation is kept as given, and a scaled or degenerate one
        // is replaced (a zero or scaled matrix becomes the identity), checked
        // against a live server on 2 Dec 2026.
        let r = cf.rotation;
        let ortho = orthonormalize_rotation(r).unwrap_or_else(|| {
            let orthonormal = (0..3).all(|i| {
                (0..3).all(|j| {
                    let dot = (0..3).map(|k| r[k * 3 + i] * r[k * 3 + j]).sum::<f64>();
                    (dot - if i == j { 1. } else { 0. }).abs() <= 2e-3
                })
            });
            if orthonormal {
                r
            } else {
                Self::identity().r
            }
        });
        Ok(Self {
            p: cf.position,
            r: ortho,
        })
    }
    fn decode(v: &Json) -> mlua::Result<Self> {
        Self::from_cf(&cframe_from_json(v)?)
    }
    fn decode_shorthand(v: &Json) -> mlua::Result<Self> {
        Self::from_cf(&cframe_from_json_lenient(v)?)
    }
    fn value(self) -> CFrameValue {
        CFrameValue::new(self.p, self.r)
    }
    fn json(self) -> Json {
        encode_frame(&self.value())
    }
    /// A frame the character physics can send: Roblox keeps a mirrored CFrame a
    /// script set, but a physics frame carries a quaternion, so a mirrored
    /// rotation goes out with its X axis flipped back.
    pub(super) fn sendable_json(self) -> Json {
        let r = self.r;
        let det = r[0] * (r[4] * r[8] - r[5] * r[7]) - r[1] * (r[3] * r[8] - r[5] * r[6])
            + r[2] * (r[3] * r[7] - r[4] * r[6]);
        if det >= 0. {
            return self.json();
        }
        let mut fixed = self;
        for row in 0..3 {
            fixed.r[row * 3] = -fixed.r[row * 3];
        }
        fixed.json()
    }
    fn mul(self, b: Self) -> mlua::Result<Self> {
        Self::from_cf(&compose(&self.value(), &b.value()))
    }
    fn inv(self) -> Self {
        let cf = inverse(&self.value());
        Self {
            p: cf.position,
            r: cf.rotation,
        }
    }
}
fn frame(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Frame> {
    Frame::decode_shorthand(&world::get_property(ctx, id, key)?)
}
fn live(ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    // Header-only check: do not expand a shared received record into a wrapper.
    if !ctx.borrow().nodes.is_live(id) {
        return Err(err("pivot receiver is unavailable or destroyed"));
    }
    Ok(())
}
/// Roblox (checked on a server): PivotTo and WorldPivot writes on a destroyed
/// Model or part succeed; nothing is left to move, the instance just keeps the
/// new pivot (GetPivot reads it back). Blox Fruits pivots models it has
/// already destroyed. Returns whether the write was handled here.
fn store_detached_pivot(ctx: &WorldRef, id: &str, target: Frame) -> mlua::Result<bool> {
    {
        let world = ctx.borrow();
        if world.nodes.is_live(id) || !world.nodes.contains_key(id) {
            return Ok(false);
        }
    }
    let key = if model(ctx, id) { "WorldPivot" } else { "CFrame" };
    if key == "CFrame" {
        // Position, Orientation and Rotation follow the new CFrame (Roblox: a
        // destroyed part's Position reads the pivot it was moved to).
        if let Some(node) = ctx.borrow_mut().nodes.get_mut(id) {
            super::clear_received_part_overrides(node, "CFrame");
        }
    }
    world::set_engine_property(ctx, id, key, target.json(), None)?;
    Ok(true)
}
/// Reads (WorldPivot, GetPivot) work on an instance a script still holds after it was
/// destroyed, as in Roblox, which answers with the last value; only writes need a live
/// instance. A save script reading a model the game destroys mid-save otherwise fails.
/// Roblox (checked on a server): a destroyed model's PrimaryPart reads nil. The
/// stored reference stays for `destroyed_primary`.
fn get_primary_part(_: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    let world = ctx.borrow();
    let destroyed_model = !world.nodes.is_live(id)
        && world.nodes.contains_key(id)
        && world.nodes.class_name(id).is_some_and(|class| world::class_chain(class).iter().any(|c| c == "Model"));
    Ok(destroyed_model.then_some(Value::Nil))
}
/// The part a destroyed model's PrimaryPart pointed at, if its record is still known.
fn destroyed_primary(ctx: &WorldRef, id: &str) -> Option<String> {
    let value = world::get_property(ctx, id, "PrimaryPart").ok()?;
    let part = value.get("$ref")?.as_str()?.to_owned();
    ctx.borrow().nodes.contains_key(&part).then_some(part)
}
fn readable(ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    if !ctx.borrow().nodes.contains_key(id) {
        return Err(err("pivot receiver is unavailable or destroyed"));
    }
    Ok(())
}
/// The pivot stored on the model itself (set by a script or received), if any.
fn stored_pivot(ctx: &WorldRef, id: &str) -> Option<Frame> {
    let known = {
        let w = ctx.borrow();
        let n = w.nodes.get(id)?;
        n.local_overrides.contains_key("WorldPivot")
            || n.properties.contains_key("WorldPivot")
            || n.projected
                .as_ref()
                .is_some_and(|p| p.property("WorldPivot").ok().flatten().is_some())
    };
    if !known {
        return None;
    }
    frame(ctx, id, "WorldPivot").ok()
}
fn model(ctx: &WorldRef, id: &str) -> bool {
    world::is_a(ctx, id, "Model") || world::is_a(ctx, id, "Terrain")
}
fn movable(ctx: &WorldRef, id: &str) -> bool {
    model(ctx, id) || world::is_a(ctx, id, "BasePart") || world::is_a(ctx, id, "Camera")
}

/// Prepare a `PivotTo` movement intent for `LocalPlayer.Character`, including R6 / custom
/// characters (`Torso` / `UpperTorso` fallback when `HumanoidRootPart` & `PrimaryPart` are absent).
fn prepare_character_pivot(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    next: &[Record],
) -> mlua::Result<Option<Json>> {
    if let Some(intent) = character_pivot_intents::prepare(lua, ctx, id, next)? {
        return Ok(Some(intent));
    }
    if world::is_a(ctx, id, "BasePart") {
        return Ok(None);
    }
    let Some((player, character, root)) = character_velocity::local_root(ctx) else {
        return Ok(None);
    };
    if character != id {
        return Ok(None);
    }
    let Some(record) = next.iter().find(|r| r.id == root && r.kind == Kind::Part) else {
        return Ok(None);
    };
    if record.frame.p.iter().any(|v| v.abs() >= 1e9) {
        return Err(err("character pivot exceeds supported physics coordinates"));
    }
    validate_intent_queue(lua, ctx)?;
    Ok(Some(json!({
        "kind": "PivotTo",
        "instance_id": id,
        "player_id": player,
        "root_id": root,
        "cframe": record.frame.sendable_json(),
    })))
}

// One adjacency table per operation avoids scanning the whole catalog for each
// descendant. Only IDs, not cloned Node/property records, are retained here.
fn descendants(ctx: &WorldRef, root: &str) -> mlua::Result<Vec<String>> {
    live(ctx, root)?;
    let w = ctx.borrow();
    if w.nodes.len() > MAX_WORLD_NODES {
        return Err(err("model traversal node limit exceeded"));
    }
    // The subtree from the shared child index, then the same breadth-first order (each
    // node's children sorted by id) as the world-wide child map below. Building that map
    // on every GetPivot/PivotTo/GetBoundingBox was O(world) per call.
    if let Some(below) = world::indexed_subtree(&w, root, MAX_NODES) {
        if 1 + below.len() > MAX_NODES {
            return Err(err("model traversal node limit exceeded"));
        }
        let parent_of = |id: &str| w.nodes.parent(id).flatten();
        // Root inside its own subtree (an ancestry cycle) is an error, as in the walk below.
        if parent_of(root).is_some_and(|parent| parent == root || below.contains(&parent)) {
            return Err(err("model ancestry cycle"));
        }
        let mut children: HashMap<String, Vec<&str>> = HashMap::new();
        for id in &below {
            if let Some(parent) = parent_of(id) {
                children.entry(parent).or_default().push(id.as_str());
            }
        }
        for list in children.values_mut() {
            list.sort_unstable();
        }
        let mut out = Vec::with_capacity(below.len() + 1);
        let mut pending = VecDeque::from([root]);
        while let Some(id) = pending.pop_front() {
            out.push(id.to_owned());
            if let Some(list) = children.get(id) {
                pending.extend(list.iter().copied());
            }
        }
        return Ok(out);
    }
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for (id, n) in w.nodes.iter() {
        if !n.destroyed {
            if let Some(parent) = n.parent.as_deref() {
                children.entry(parent).or_default().push(id.as_str());
            }
        }
    }
    for list in children.values_mut() {
        list.sort_unstable();
    }
    let mut out = Vec::new();
    let mut pending = VecDeque::from([root]);
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop_front() {
        if !seen.insert(id) {
            return Err(err("model ancestry cycle"));
        }
        out.push(id.to_owned());
        if out.len() > MAX_NODES {
            return Err(err("model traversal node limit exceeded"));
        }
        if let Some(list) = children.get(id) {
            pending.extend(list.iter().copied());
        }
    }
    Ok(out)
}
fn primary(ctx: &WorldRef, id: &str) -> mlua::Result<Option<String>> {
    // Workspace/WorldModel have no PrimaryPart property at all; treat the
    // missing property as "none" so bounds fall back to descendant geometry
    // instead of faulting (Workspace:GetBoundingBox() is common).
    let value = match world::get_property(ctx, id, "PrimaryPart") {
        Ok(value) => value,
        Err(_) if world::is_a(ctx, id, "Workspace") || world::is_a(ctx, id, "WorldModel") => {
            return Ok(None)
        }
        Err(_) if world::is_a(ctx, id, "Model") => return Ok(None),
        Err(_) if world::is_a(ctx, id, "Terrain") => return Ok(None),
        Err(error) => return Err(error),
    };
    if value.is_null() {
        return Ok(None);
    }
    let id = value
        .get("$ref")
        .and_then(Json::as_str)
        .ok_or_else(|| err("invalid PrimaryPart reference"))?;
    let w = ctx.borrow();
    // A reference can arrive before its target while streaming; fall back to
    // descendant bounds rather than failing the pivot query.
    let Some(n) = w.nodes.get(id) else {
        return Ok(None);
    };
    if n.destroyed {
        return Ok(None);
    }
    drop(w);
    if !world::is_a(ctx, id, "BasePart") {
        return Err(err("PrimaryPart must be a BasePart"));
    }
    Ok(Some(id.into()))
}
fn automatic(ctx: &WorldRef, id: &str) -> bool {
    let w = ctx.borrow();
    let Some(n) = w.nodes.get(id) else {
        return false;
    };
    if n.local_overrides.contains_key("WorldPivot")
        || n.local_overrides
            .get(MARKER)
            .or_else(|| n.properties.get(MARKER))
            .and_then(Json::as_bool)
            == Some(true)
    {
        return false;
    }
    if n.server_owned {
        return n.projected.as_ref().is_some_and(|p| {
            p.origin("WorldPivot")
                .ok()
                .flatten()
                .and_then(|v| v.as_str().map(str::to_owned))
                .as_deref()
                == Some("class_default")
        });
    }
    // Newly constructed models carry an identity constructor property. Cloned
    // explicit identities retain MARKER through the ordinary clone journal.
    n.properties
        .get("WorldPivot")
        .is_none_or(|v| Frame::decode_shorthand(v).is_ok_and(|f| f == Frame::identity()))
}
fn bounds(ctx: &WorldRef, ids: &[String], axes: Frame) -> mlua::Result<(Frame, [f64; 3])> {
    bounds_impl(ctx, ids, axes, false)
}
fn bounds_impl(
    ctx: &WorldRef,
    ids: &[String],
    axes: Frame,
    tolerate_missing_size: bool,
) -> mlua::Result<(Frame, [f64; 3])> {
    let mut low = [f64::INFINITY; 3];
    let mut high = [f64::NEG_INFINITY; 3];
    let mut any = false;
    let inv = axes.inv();
    for id in ids {
        // Terrain counts as one huge unrotated box for bounds purposes.
        if world::is_a(ctx, id, "Terrain") {
            let size = world::get_property(ctx, id, "Size")?;
            let size = size
                .get("$vector3")
                .and_then(Json::as_array)
                .filter(|v| v.len() == 3)
                .ok_or_else(|| err("Terrain bounds require Size"))?;
            for row in 0..3 {
                let half = size[row].as_f64().unwrap_or(0.) / 2.;
                low[row] = low[row].min(-half);
                high[row] = high[row].max(half);
            }
            any = true;
            continue;
        }
        if !world::is_a(ctx, id, "BasePart") {
            continue;
        }
        let cf = inv.mul(frame(ctx, id, "CFrame")?)?;
        let half = match world::get_property(ctx, id, "Size") {
            Ok(value) => {
                if let Some(size) = value
                    .get("$vector3")
                    .and_then(Json::as_array)
                    .filter(|v| v.len() == 3)
                {
                    let mut half = [0.; 3];
                    for i in 0..3 {
                        half[i] = size[i]
                            .as_f64()
                            .filter(|v| v.is_finite() && *v >= 0. && *v <= f32::MAX as f64)
                            .ok_or_else(|| err("invalid model bounds Size"))?
                            / 2.;
                    }
                    half
                } else if tolerate_missing_size {
                    [0.; 3]
                } else {
                    return Err(err("model bounds require complete part Size"));
                }
            }
            Err(_) if tolerate_missing_size => [0.; 3],
            Err(e) => return Err(e),
        };
        for row in 0..3 {
            let extent = (0..3)
                .map(|col| cf.r[row * 3 + col].abs() * half[col])
                .sum::<f64>();
            low[row] = low[row].min(cf.p[row] - extent);
            high[row] = high[row].max(cf.p[row] + extent);
        }
        any = true;
    }
    if !any {
        return Ok((axes, [0.; 3]));
    }
    let size = std::array::from_fn(|i| high[i] - low[i]);
    if size.iter().any(|v| !v.is_finite() || *v > f32::MAX as f64) {
        return Err(err("model bounds exceed finite Vector3 range"));
    }
    let mut center = Frame::identity();
    center.p = std::array::from_fn(|i| low[i] / 2. + high[i] / 2.);
    Ok((axes.mul(center)?, size))
}
fn world_pivot(ctx: &WorldRef, id: &str, ids: Option<&[String]>) -> mlua::Result<Frame> {
    // A destroyed model keeps answering reads (Roblox returns its last pivot); its parts
    // are gone with it, so there are no bounds to measure: use the stored pivot, else the origin.
    if !ctx.borrow().nodes.is_live(id) {
        readable(ctx, id)?;
        // Roblox (checked on a server): destroying a model clears its PrimaryPart
        // and keeps that part's pivot as the WorldPivot; a pivot set after that wins.
        let set_after = ctx
            .borrow()
            .nodes
            .peek(id)
            .is_some_and(|n| n.local_overrides.contains_key("WorldPivot"));
        if !set_after {
            if let Some(part) = destroyed_primary(ctx, id) {
                if let (Ok(cf), Ok(offset)) = (frame(ctx, &part, "CFrame"), frame(ctx, &part, "PivotOffset")) {
                    if let Ok(pivot) = cf.mul(offset) {
                        return Ok(pivot);
                    }
                }
            }
        }
        return Ok(stored_pivot(ctx, id).unwrap_or_else(Frame::identity));
    }
    if !automatic(ctx, id) {
        let w = ctx.borrow();
        let n = w.nodes.get(id).ok_or_else(|| err("model is unavailable"))?;
        let known = n.local_overrides.contains_key("WorldPivot")
            || n.properties.contains_key("WorldPivot")
            || n.projected
                .as_ref()
                .is_some_and(|p| p.property("WorldPivot").ok().flatten().is_some());
        if !known {
            // Streaming models often omit WorldPivot and PrimaryPart. Use
            // the PrimaryPart when present, otherwise character root parts
            // (HumanoidRootPart / Torso / UpperTorso) or geometric bounds.
            drop(w);
            if let Some(part) = primary(ctx, id)? {
                return frame(ctx, &part, "CFrame");
            }
            if let Some(char_root) = character_velocity::character_root_of_model(ctx, id) {
                return frame(ctx, &char_root, "CFrame");
            }
            let owned = descendants(ctx, id)?;
            for root_name in ["HumanoidRootPart", "Torso", "UpperTorso"] {
                if let Some(root) = owned.iter().find(|d| {
                    d.as_str() != id
                        && world::is_a(ctx, d, "BasePart")
                        && ctx
                            .borrow()
                            .nodes
                            .header_name(d)
                            .is_some_and(|n| n.as_ref() == root_name)
                }) {
                    return frame(ctx, root, "CFrame");
                }
            }
            if owned.iter().any(|d| {
                d.as_str() != id
                    && (world::is_a(ctx, d, "BasePart") || world::is_a(ctx, d, "Terrain"))
            }) {
                return Ok(bounds_impl(ctx, &owned, Frame::identity(), true)?.0);
            }
            // A model with no parts and no pivot data (every character's Humanoid.Status)
            // answers its default WorldPivot, the origin, as on Roblox (checked: an empty
            // Model's GetPivot is 0,0,0 and it follows its parent's PivotTo). Failing here
            // made Character:PivotTo error for every standard character.
            return Ok(Frame::identity());
        }
        drop(w);
        return frame(ctx, id, "WorldPivot");
    }
    if let Some(char_root) = character_velocity::character_root_of_model(ctx, id) {
        if ctx.borrow().nodes.get(id).is_some_and(|n| n.server_owned) {
            return frame(ctx, &char_root, "CFrame");
        }
    }
    let owned;
    let ids = if let Some(ids) = ids {
        ids
    } else {
        owned = descendants(ctx, id)?;
        &owned
    };
    let has_humanoid = ids.iter().any(|d| world::is_a(ctx, d, "Humanoid"));
    Ok(bounds_impl(ctx, ids, Frame::identity(), has_humanoid)?.0)
}
fn pivot(ctx: &WorldRef, id: &str, ids: Option<&[String]>) -> mlua::Result<Frame> {
    readable(ctx, id)?;
    if model(ctx, id) && !ctx.borrow().nodes.is_live(id) {
        return world_pivot(ctx, id, None);
    }
    if model(ctx, id) {
        if let Some(part) = primary(ctx, id)? {
            return frame(ctx, &part, "CFrame")?.mul(frame(ctx, &part, "PivotOffset")?);
        }
        return world_pivot(ctx, id, ids);
    }
    if world::is_a(ctx, id, "BasePart") {
        return frame(ctx, id, "CFrame")?.mul(frame(ctx, id, "PivotOffset")?);
    }
    if world::is_a(ctx, id, "Camera") {
        return frame(ctx, id, "CFrame");
    }
    Err(err("pivot method requires a PVInstance"))
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Part,
    Model,
    Camera,
}
#[derive(Clone, PartialEq)]
struct Record {
    id: String,
    parent: Option<String>,
    kind: Kind,
    frame: Frame,
}
fn automatic_frames(ctx: &WorldRef, ids: &[String]) -> mlua::Result<HashMap<String, Frame>> {
    let auto: HashSet<&str> = ids
        .iter()
        .filter(|id| model(ctx, id) && automatic(ctx, id))
        .map(String::as_str)
        .collect();
    if auto.is_empty() {
        return Ok(HashMap::new());
    }
    let w = ctx.borrow();
    let mut boxes: HashMap<&str, ([f64; 3], [f64; 3])> = HashMap::new();
    let mut result = HashMap::new();
    // Breadth-first input reversed visits children before their parents. Fold
    // world-axis bounds once, including folders and nested parts/models.
    for id in ids.iter().rev() {
        let mut bound = boxes.remove(id.as_str());
        let merge = |a: &mut Option<([f64; 3], [f64; 3])>, b: ([f64; 3], [f64; 3])| {
            if let Some(a) = a {
                for i in 0..3 {
                    a.0[i] = a.0[i].min(b.0[i]);
                    a.1[i] = a.1[i].max(b.1[i]);
                }
            } else {
                *a = Some(b);
            }
        };
        if world::is_a(ctx, id, "BasePart") {
            let (cf, size) = bounds_impl(ctx, std::slice::from_ref(id), Frame::identity(), true)?;
            merge(
                &mut bound,
                (
                    std::array::from_fn(|i| cf.p[i] - size[i] / 2.),
                    std::array::from_fn(|i| cf.p[i] + size[i] / 2.),
                ),
            );
        }
        if auto.contains(id.as_str()) {
            let mut frame = Frame::identity();
            if let Some((low, high)) = bound {
                frame.p = std::array::from_fn(|i| low[i] / 2. + high[i] / 2.);
            }
            result.insert(id.clone(), Frame::from_cf(&frame.value())?);
        }
        if let (Some(bound), Some(parent)) =
            (bound, w.nodes.get(id).and_then(|n| n.parent.as_deref()))
        {
            let mut combined = boxes.remove(parent);
            merge(&mut combined, bound);
            boxes.insert(parent, combined.unwrap());
        }
    }
    Ok(result)
}
fn records(ctx: &WorldRef, ids: &[String], legacy: bool) -> mlua::Result<Vec<Record>> {
    let auto = if legacy {
        HashMap::new()
    } else {
        automatic_frames(ctx, ids)?
    };
    let mut out = Vec::new();
    for id in ids {
        let (kind, pose) = if model(ctx, id) {
            if legacy && automatic(ctx, id) {
                continue;
            }
            // A dormant, unreceived WorldPivot cannot be invented just because
            // the model has a known PrimaryPart. Its parts still move normally.
            match auto
                .get(id)
                .copied()
                .map(Ok)
                .unwrap_or_else(|| world_pivot(ctx, id, None))
            {
                Ok(f) => (Kind::Model, f),
                Err(e) => {
                    if primary(ctx, id)?.is_some()
                        || character_velocity::character_root_of_model(ctx, id).is_some()
                    {
                        continue;
                    } else {
                        return Err(e);
                    }
                }
            }
        } else if world::is_a(ctx, id, "BasePart") {
            (Kind::Part, frame(ctx, id, "CFrame")?)
        } else if !legacy && world::is_a(ctx, id, "Camera") {
            (Kind::Camera, frame(ctx, id, "CFrame")?)
        } else {
            continue;
        };
        let parent = ctx.borrow().nodes.get(id).and_then(|n| n.parent.clone());
        out.push(Record {
            id: id.clone(),
            parent,
            kind,
            frame: pose,
        });
    }
    Ok(out)
}
struct Cache {
    world: Weak<RefCell<world::World>>,
    id: String,
    pivot: Frame,
    expected: Vec<Record>,
    offsets: Vec<Frame>,
}
impl Cache {
    fn bytes(&self) -> usize {
        self.id.capacity()
            + self.expected.capacity() * std::mem::size_of::<Record>()
            + self.offsets.capacity() * std::mem::size_of::<Frame>()
            + self
                .expected
                .iter()
                .map(|v| v.id.capacity() + v.parent.as_ref().map_or(0, String::capacity))
                .sum::<usize>()
    }
}
#[derive(Default)]
struct Caches(VecDeque<Cache>);
fn cached_offsets(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    source: Frame,
    current: &[Record],
) -> Option<Vec<Frame>> {
    let caches = lua.app_data_ref::<RefCell<Caches>>()?;
    let mut caches = caches.borrow_mut();
    caches.0.retain(|c| {
        c.world
            .upgrade()
            .is_some_and(|w| w.borrow().nodes.get(&c.id).is_some_and(|n| !n.destroyed))
    });
    let index = caches
        .0
        .iter()
        .position(|c| c.id == id && c.world.upgrade().is_some_and(|w| Rc::ptr_eq(&w, ctx)))?;
    let c = caches.0.remove(index)?;
    let result = (c.pivot == source && c.expected == current).then(|| c.offsets.clone());
    caches.0.push_back(c);
    result
}
fn save_cache(lua: &Lua, cache: Cache) {
    if lua.app_data_ref::<RefCell<Caches>>().is_none() {
        lua.set_app_data(RefCell::new(Caches::default()));
    }
    let stored = lua.app_data_ref::<RefCell<Caches>>().unwrap();
    let mut stored = stored.borrow_mut();
    stored
        .0
        .retain(|c| !(c.id == cache.id && Weak::ptr_eq(&c.world, &cache.world)));
    while stored.0.len() >= 64
        || stored.0.iter().map(Cache::bytes).sum::<usize>() + cache.bytes() > MAX_CACHE_BYTES
    {
        stored.0.pop_front();
    }
    stored.0.push_back(cache);
}
fn writes(records: &[Record]) -> Vec<world::PoseWrite> {
    records
        .iter()
        .map(|record| {
            let fields = match record.kind {
                Kind::Part => part_fields(&record.frame.value())
                    .into_iter()
                    .map(|(k, v)| (k.into(), v))
                    .collect(),
                Kind::Camera => [
                    ("CFrame".into(), record.frame.json()),
                    ("CoordinateFrame".into(), record.frame.json()),
                ]
                .into_iter()
                .collect(),
                Kind::Model => [
                    ("WorldPivot".into(), record.frame.json()),
                    (MARKER.into(), json!(true)),
                ]
                .into_iter()
                .collect(),
            };
            world::PoseWrite {
                id: record.id.clone(),
                fields,
            }
        })
        .collect()
}
fn get_pivot(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    if !args.is_empty() {
        return Err(err("GetPivot expects no arguments"));
    }
    Ok(MultiValue::from_vec(vec![Value::UserData(
        lua.create_userdata(settled_read(ctx, id, pivot(ctx, id, None))?.value().to_f32())?,
    )]))
}
fn get_bounds(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    size_only: bool,
) -> mlua::Result<MultiValue> {
    if !model(ctx, id) || !args.is_empty() {
        return Err(err("model bounds expect a Model and no arguments"));
    }
    // Roblox (checked on a server): a destroyed model has nothing to measure;
    // its bounding box is its pivot with a zero size.
    if !ctx.borrow().nodes.is_live(id) {
        readable(ctx, id)?;
        let cf = settled_read(ctx, id, world_pivot(ctx, id, None))?;
        let size = Value::Vector(Vector::new(0., 0., 0.));
        return Ok(MultiValue::from_vec(if size_only {
            vec![size]
        } else {
            vec![Value::UserData(lua.create_userdata(cf.value().to_f32())?), size]
        }));
    }
    let ids = descendants(ctx, id)?;
    let axes = pivot(ctx, id, Some(&ids))?;
    let (cf, size) = bounds(ctx, &ids, axes)?;
    let size = Value::Vector(Vector::new(size[0] as f32, size[1] as f32, size[2] as f32));
    Ok(MultiValue::from_vec(if size_only {
        vec![size]
    } else {
        vec![Value::UserData(lua.create_userdata(cf.value().to_f32())?), size]
    }))
}
fn pivot_to(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    if args.len() != 1 || !movable(ctx, id) {
        return Err(err("PivotTo expects a PVInstance and one CFrame"));
    }
    let target = Frame::from_cf(&cframe_arg(&args[0])?)?;
    if store_detached_pivot(ctx, id, target)? {
        return Ok(MultiValue::new());
    }
    let ids = descendants(ctx, id)?;
    let primary = if model(ctx, id) {
        primary(ctx, id)?
    } else {
        None
    };
    if primary.as_ref().is_some_and(|part| !ids.contains(part)) {
        return Err(err("PivotTo requires PrimaryPart inside the model"));
    }
    let source = pivot(ctx, id, Some(&ids))?;
    let current = records(ctx, &ids, false)?;
    let offsets = if let Some(cached) = cached_offsets(lua, ctx, id, source, &current) {
        cached
    } else {
        current
            .iter()
            .map(|r| source.inv().mul(r.frame))
            .collect::<mlua::Result<Vec<_>>>()?
    };
    let mut next = current;
    for (record, offset) in next.iter_mut().zip(&offsets) {
        record.frame = target.mul(*offset)?;
    }
    // Preserve the requested pivot exactly for an unprimaried model.
    if model(ctx, id) && primary.is_none() {
        if let Some(r) = next.iter_mut().find(|r| r.id == id) {
            r.frame = target;
        }
    }
    let cache = Cache {
        world: Rc::downgrade(ctx),
        id: id.into(),
        pivot: target,
        expected: next.clone(),
        offsets,
    };
    if cache.bytes() > MAX_CACHE_BYTES {
        return Err(err("model pivot cache budget exceeded"));
    }
    let intent = prepare_character_pivot(lua, ctx, id, &next)?;
    let changes = world::apply_pose_batch(ctx, &writes(&next), true)?;
    if let Some(intent) = intent {
        queue_intent(lua, ctx, intent)?;
    }
    // Read the effective post-move pivot: primary offsets may add a last-bit
    // rounding difference, which must not invalidate an otherwise stable cache.
    let cache = Cache {
        pivot: pivot(ctx, id, None)?,
        ..cache
    };
    if model(ctx, id) {
        save_cache(lua, cache);
    }
    world::pose_events(lua, ctx, changes)?;
    Ok(MultiValue::new())
}
fn legacy_move(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    primary_mode: bool,
) -> mlua::Result<MultiValue> {
    if args.len() != 1 || !model(ctx, id) {
        return Err(err("model transform expects one argument"));
    }
    // Roblox (checked): on a destroyed model MoveTo does nothing, and
    // SetPrimaryPartCFrame fails for want of a PrimaryPart.
    if !ctx.borrow().nodes.is_live(id) && ctx.borrow().nodes.contains_key(id) {
        if primary_mode {
            return Err(err("Model:SetPrimaryPartCFrame() failed because no PrimaryPart has been set, or the PrimaryPart no longer exists. Please set Model.PrimaryPart before using this."));
        }
        return Ok(MultiValue::new());
    }
    let ids = descendants(ctx, id)?;
    let mut delta = Frame::identity();
    let mut exact = None;
    if primary_mode {
        let primary = primary(ctx, id)?.ok_or_else(|| err("model has no PrimaryPart"))?;
        if !ids.contains(&primary) {
            return Err(err("PrimaryPart must be inside the model"));
        }
        let target = Frame::from_cf(&cframe_arg(&args[0])?)?;
        delta = target.mul(frame(ctx, &primary, "CFrame")?.inv())?;
        exact = Some((primary, target));
    } else {
        delta.p = vector(&args[0], "TranslateBy")?;
    }
    let mut next = records(ctx, &ids, true)?;
    for r in &mut next {
        r.frame = if let Some((_, f)) = exact.as_ref().filter(|(id, _)| id == &r.id) {
            *f
        } else {
            delta.mul(r.frame)?
        };
    }
    let intent = if primary_mode {
        prepare_character_pivot(lua, ctx, id, &next)?
    } else {
        None
    };
    let changes = world::apply_pose_batch(ctx, &writes(&next), false)?;
    if let Some(intent) = intent {
        queue_intent(lua, ctx, intent)?;
    }
    world::pose_events(lua, ctx, changes)?;
    Ok(MultiValue::new())
}
fn get_world_pivot(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    if !model(ctx, id) {
        return Ok(None);
    }
    readable(ctx, id)?;
    Ok(Some(Value::UserData(
        lua.create_userdata(settled_read(ctx, id, world_pivot(ctx, id, None))?.value().to_f32())?,
    )))
}
/// A read on an instance the game has since destroyed answers with the origin when its
/// pivot can no longer be worked out (its parts went with it); Roblox never fails the read.
fn settled_read(ctx: &WorldRef, id: &str, read: mlua::Result<Frame>) -> mlua::Result<Frame> {
    match read {
        Err(_) if !ctx.borrow().nodes.is_live(id) => Ok(Frame::identity()),
        other => other,
    }
}
fn set_world_pivot(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    if !model(ctx, id) {
        return Ok(false);
    }
    let value = Frame::from_cf(&cframe_arg(&value)?)?;
    if store_detached_pivot(ctx, id, value)? {
        return Ok(true);
    }
    let before = world_pivot(ctx, id, None).ok();
    let record = Record {
        id: id.into(),
        parent: None,
        kind: Kind::Model,
        frame: value,
    };
    let mut changes = world::apply_pose_batch(ctx, &writes(&[record]), false)?;
    if before.is_some_and(|v| v != value) && !changes.iter().any(|(_, key)| key == "WorldPivot") {
        changes.push((id.into(), "WorldPivot".into()));
    }
    world::pose_events(lua, ctx, changes)?;
    Ok(true)
}
fn set_offset(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    if !world::is_a(ctx, id, "BasePart") {
        return Ok(false);
    }
    let value = Frame::from_cf(&cframe_arg(&value)?)?;
    world::set_property(lua, ctx, id, "PivotOffset", value.json())?;
    Ok(true)
}

/// Move all descendant parts of a model by `delta` relative to `anchor_id = target`
/// (used when teleporting a remote streamed character whose joints are not materialized).
pub(super) fn move_model_parts_with_root(
    lua: &Lua,
    ctx: &WorldRef,
    model_id: &str,
    anchor_id: &str,
    target: &CFrameValue,
) -> mlua::Result<()> {
    let target_frame = Frame::from_cf(target)?;
    let old_root = frame(ctx, anchor_id, "CFrame")?;
    let delta = target_frame.mul(old_root.inv())?;
    let ids = descendants(ctx, model_id)?;
    let mut batch_writes = Vec::new();
    for part_id in &ids {
        if !world::is_a(ctx, part_id, "BasePart") {
            continue;
        }
        let next_frame = if part_id == anchor_id {
            target_frame
        } else {
            let Ok(part_cf) = frame(ctx, part_id, "CFrame") else {
                continue;
            };
            delta.mul(part_cf)?
        };
        let fields = part_fields(&next_frame.value())
            .into_iter()
            .map(|(k, v)| (k.into(), v))
            .collect();
        batch_writes.push(world::PoseWrite {
            id: part_id.clone(),
            fields,
        });
    }
    let changes = world::apply_pose_batch(ctx, &batch_writes, false)?;
    world::pose_events(lua, ctx, changes)
}

pub(super) fn install(ctx: &WorldRef) {
    move_to::install(ctx);
    scaling::install(ctx);
    bulk_move::install(ctx);
    attachments::install(ctx);
    world::register_method(ctx, "PVInstance", "GetPivot", get_pivot);
    // GetOrigin is the legacy alias of GetPivot.
    world::register_method(ctx, "PVInstance", "GetOrigin", get_pivot);
    world::register_method(ctx, "PVInstance", "PivotTo", pivot_to);
    for class in ["Model", "Terrain"] {
        world::register_method(ctx, class, "GetBoundingBox", |lua, ctx, id, args| {
            get_bounds(lua, ctx, id, args, false)
        });
        world::register_method(ctx, class, "GetExtentsSize", |lua, ctx, id, args| {
            get_bounds(lua, ctx, id, args, true)
        });
    }
    world::register_method(ctx, "Model", "TranslateBy", |lua, ctx, id, args| {
        legacy_move(lua, ctx, id, args, false)
    });
    world::register_method(
        ctx,
        "Model",
        "SetPrimaryPartCFrame",
        |lua, ctx, id, args| legacy_move(lua, ctx, id, args, true),
    );
    world::register_method(
        ctx,
        "Model",
        "GetPrimaryPartCFrame",
        |lua, ctx, id, args| {
            const NO_PRIMARY: &str = "Model:GetPrimaryPartCFrame() failed because no PrimaryPart has been set, or the PrimaryPart no longer exists. Please set Model.PrimaryPart before using this.";
            // Roblox (checked): a destroyed model has no PrimaryPart any more.
            if !ctx.borrow().nodes.is_live(id) {
                readable(ctx, id)?;
                return Err(err(NO_PRIMARY));
            }
            if !args.is_empty() {
                return Err(err("GetPrimaryPartCFrame expects no arguments"));
            }
            let part = primary(ctx, id)?.ok_or_else(|| err(NO_PRIMARY))?;
            Ok(MultiValue::from_vec(vec![Value::UserData(
                lua.create_userdata(frame(ctx, &part, "CFrame")?.value().to_f32())?,
            )]))
        },
    );
    world::register_getter(ctx, "WorldPivot", get_world_pivot);
    world::register_getter(ctx, "PrimaryPart", get_primary_part);
    world::register_setter(ctx, "WorldPivot", set_world_pivot);
    world::register_setter(ctx, "PivotOffset", set_offset);
}
