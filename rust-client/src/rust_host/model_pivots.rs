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
        Ok(Self {
            p: cf.position,
            r: roblox_orthonormalize(cf.rotation),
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
        // Roblox composes pivots (CFrame * PivotOffset, PivotTo's moves) in
        // float32 like the CFrame `*` operator: GetPivot matches it bit for bit.
        Self::from_cf(&super::super::cframe::compose_roblox(&self.value(), &b.value()))
    }
    fn inv(self) -> Self {
        let cf = inverse(&self.value());
        Self {
            p: cf.position,
            r: cf.rotation,
        }
    }
    fn relative_to(self, origin: [f64; 3]) -> Self {
        Self { p: std::array::from_fn(|i| self.p[i] - origin[i]), ..self }
    }

    // Subtract the source anchor before float32 composition. Otherwise a
    // large inverse translation can erase the spacing between nearby parts.
    fn move_from(self, source: Self) -> mlua::Result<impl Fn(Frame) -> mlua::Result<Frame>> {
        let delta = self.mul(Frame { p: [0.; 3], ..source }.inv())?;
        Ok(move |member: Frame| {
            let relative = member.relative_to(source.p);
            let mut pose = super::super::cframe::compose_roblox(&delta.value(), &relative.value());
            for (i, out) in pose.position.iter_mut().enumerate() {
                // A distant target can cancel the rotated offset, exposing
                // coordinates lost even before the float32 composition.
                if out.is_finite() && delta.p[i].abs() <= out.abs() * 1024. {
                    continue;
                }
                let mut sum = delta.p[i];
                let mut tail = 0.;
                for j in 0..3 {
                    let r = delta.r[3 * i + j];
                    for x in [member.p[j], -source.p[j]] {
                        let term = r * x;
                        let next = sum + term;
                        tail += if sum.abs() >= term.abs() {
                            (sum - next) + term
                        } else {
                            (term - next) + sum
                        };
                        tail += r.mul_add(x, -term);
                        sum = next;
                    }
                }
                *out = (sum + tail) as f32 as f64;
            }
            Self::from_cf(&pose)
        })
    }

    // Cache the inverse basis, not an inverse translation rounded in world space.
    fn to_local(self) -> impl Fn(Frame) -> mlua::Result<Frame> {
        let basis = Frame { p: [0.; 3], ..self }.inv();
        move |member: Frame| basis.mul(member.relative_to(self.p))
    }
}
// Keep the original representation for unchanged frames (including mirrored
// script poses). Only synthesize a frame for split BasePart observations.
pub(super) fn pose_property(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Json> {
    let raw = world::get_property(ctx, id, key);
    if key == "CFrame" && world::is_a(ctx, id, "BasePart") {
        use crate::rust_host::geometry;
        let w = ctx.borrow();
        if raw.is_err() || geometry::pose_components(&w, id, true) != (false, false) {
            match geometry::current_part_frame(&w, id, true) {
                Ok(cf) => return Ok(encode_frame(&cf)),
                Err(_) if raw.is_err() => {}
                Err(error) => return Err(error),
            }
        }
    }
    // A part still arriving has no CFrame, Size or PivotOffset here yet. A script reads
    // its default for each (a real client never fails the read), and so do GetPivot,
    // GetBoundingBox, GetExtentsSize and WorldPivot instead of failing the whole model.
    // A move still refuses such a part: it must not write a made-up pose over the one
    // that is still to arrive (a weld partner's included).
    match raw {
        Err(error) if world::unavailable_in_snapshot(&error) && measuring() => {
            world::effective_property(ctx, id, key)
        }
        other => other,
    }
}

thread_local! {
    /// How many pivot or bounds reads (GetPivot, GetBoundingBox, GetExtentsSize,
    /// WorldPivot) are running on this thread: only they measure a part still arriving
    /// by what a script reads for it (see `pose_property`).
    static MEASURING: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}
fn measuring() -> bool {
    MEASURING.with(|depth| depth.get() > 0)
}
/// Held for the length of a pivot or bounds read, however it returns.
struct Measuring;
impl Measuring {
    fn enter() -> Self {
        MEASURING.with(|depth| depth.set(depth.get() + 1));
        Measuring
    }
}
impl Drop for Measuring {
    fn drop(&mut self) {
        MEASURING.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

fn frame(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Frame> {
    Frame::decode_shorthand(&pose_property(ctx, id, key)?)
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
/// The pivot a server sent for a model, as WorldPivotData: WorldPivot is
/// NotReplicated and replicates under that OptionalCFrame name, nil while the
/// model has no pivot of its own (then it is derived from its parts).
fn received_pivot(ctx: &WorldRef, id: &str) -> Option<Frame> {
    let value = {
        let w = ctx.borrow();
        let (set, held) = world::stored_parts(&w, id, "WorldPivotData");
        set.or(held)?
    };
    if value.is_null() {
        return None;
    }
    Frame::decode_shorthand(&value).ok()
}
/// Whether a script (or this client) set the model's WorldPivot here.
fn pivot_set_here(ctx: &WorldRef, id: &str) -> bool {
    ctx.borrow().nodes.peek(id).is_some_and(|n| n.local_overrides.contains_key("WorldPivot"))
}
/// The pivot stored on the model itself (set by a script or received), if any.
fn stored_pivot(ctx: &WorldRef, id: &str) -> Option<Frame> {
    if !pivot_set_here(ctx, id) {
        if let Some(pivot) = received_pivot(ctx, id) {
            return Some(pivot);
        }
    }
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
    if !w.nodes.is_live(id) {
        return Ok(None);
    }
    drop(w);
    if !world::is_a(ctx, id, "BasePart") {
        return Err(err("PrimaryPart must be a BasePart"));
    }
    Ok(Some(id.into()))
}
fn automatic(ctx: &WorldRef, id: &str) -> bool {
    if received_pivot(ctx, id).is_some() {
        return false;
    }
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
/// The first child of a Tool named Handle, when that is a BasePart. A Tool
/// with no PrimaryPart pivots on it (GetPivot, PivotTo and the bounding box
/// orientation follow it), though its WorldPivot does not. Read on a real
/// 0.751 client in Work at a Pizza Place, 23 Dec 2026: a Tool holding a 1x1x1
/// Handle and a larger part reads GetPivot as the Handle's CFrame times its
/// PivotOffset, a PrimaryPart wins over the Handle, and a Handle that is a
/// Model, or a part named Handle inside a Folder, is not used.
fn tool_handle(ctx: &WorldRef, id: &str) -> Option<String> {
    if !world::is_a(ctx, id, "Tool") || !ctx.borrow().nodes.is_live(id) {
        return None;
    }
    let handle = ctx.borrow().first_child_named(id, "Handle")?;
    world::is_a(ctx, &handle, "BasePart").then_some(handle)
}

/// The descendants of `root` in depth-first child order.
fn depth_first(ctx: &WorldRef, root: &str, limit: usize) -> Vec<String> {
    let w = ctx.borrow();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<String> = w.children_of(root).into_iter().rev().collect();
    while let Some(id) = stack.pop() {
        if out.len() >= limit {
            break;
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        stack.extend(w.children_of(&id).into_iter().rev());
        out.push(id);
    }
    out
}

/// The ground a part's world bounding box covers: its extent along X times
/// its extent along Z, in float32.
fn footprint(part: &Frame, size: [f64; 3]) -> f32 {
    let extent = |row: usize| (0..3).map(|col| part.r[row * 3 + col].abs() as f32 * size[col] as f32).sum::<f32>();
    extent(0) * extent(2)
}

fn part_size(value: &Json) -> Option<[f64; 3]> {
    let size = value.get("$vector3")?.as_array().filter(|v| v.len() == 3)?;
    let mut out = [0.; 3];
    for (slot, v) in out.iter_mut().zip(size) {
        *slot = v.as_f64().filter(|v| v.is_finite() && *v >= 0.)?;
    }
    Some(out)
}

/// The axes a model's derived pivot takes while it has none of its own (no
/// WorldPivotData, none set here): its PrimaryPart's orientation, else that of
/// the BasePart below it (at any depth) whose world bounding box covers the
/// most ground, the first of equals in depth-first child order; the world
/// axes for a model with no parts. Read on a real 0.751 client in Work at a
/// Pizza Place, 23 Dec 2026, from models of two or three parts in different
/// orientations (a WorldModel too): the part with the larger X-by-Z extent
/// wins whatever its volume, face area, mass,
/// name (HumanoidRootPart), class (VehicleSeat) or shape, and whether or not
/// it is the assembly root; a part's PivotOffset does not turn the axes.
fn derived_axes(ctx: &WorldRef, id: &str, ids: &[String]) -> mlua::Result<Frame> {
    if let Some(part) = primary(ctx, id)? {
        return Ok(Frame { p: [0.; 3], ..frame(ctx, &part, "CFrame")? });
    }
    let mut best: Option<(f32, Frame)> = None;
    let mut tied = false;
    for part in ids {
        if part == id || !world::is_a(ctx, part, "BasePart") {
            continue;
        }
        let (Ok(cf), Ok(size)) = (pose_property(ctx, part, "CFrame"), pose_property(ctx, part, "Size")) else {
            continue;
        };
        let (Ok(cf), Some(size)) = (Frame::decode_shorthand(&cf), part_size(&size)) else {
            continue;
        };
        let area = footprint(&cf, size);
        if area.is_nan() {
            continue;
        }
        match best {
            Some((top, top_frame)) if area == top => tied |= top_frame.r != cf.r,
            Some((top, _)) if area < top => {}
            _ => {
                best = Some((area, cf));
                tied = false;
            }
        }
    }
    let Some((top, mut chosen)) = best else {
        return Ok(Frame::identity());
    };
    if tied {
        // Equal ground in different orientations: the first in depth-first
        // child order (GetDescendants order) wins.
        let listed: HashSet<&str> = ids.iter().map(String::as_str).collect();
        for part in depth_first(ctx, id, MAX_NODES) {
            if !listed.contains(part.as_str()) || !world::is_a(ctx, &part, "BasePart") {
                continue;
            }
            let (Ok(cf), Ok(size)) = (pose_property(ctx, &part, "CFrame"), pose_property(ctx, &part, "Size")) else {
                continue;
            };
            if let (Ok(cf), Some(size)) = (Frame::decode_shorthand(&cf), part_size(&size)) {
                if footprint(&cf, size) == top {
                    chosen = cf;
                    break;
                }
            }
        }
    }
    Ok(Frame { p: [0.; 3], ..chosen })
}

/// A model's derived pivot: the center of its parts' bounds in its derived
/// axes. Read on a real 0.751 client in Work at a Pizza Place, 23 Dec 2026:
/// WorldPivot, GetPivot and GetBoundingBox agree on it for a model with no
/// PrimaryPart and no pivot of its own, it follows its parts as they move,
/// and with a PrimaryPart WorldPivot keeps it (in that part's axes) while
/// GetPivot is the part's own pivot.
fn derived_pivot(ctx: &WorldRef, id: &str, ids: &[String], tolerate_missing_size: bool) -> mlua::Result<Frame> {
    let axes = derived_axes(ctx, id, ids)?;
    Ok(bounds_impl(ctx, ids, axes, tolerate_missing_size)?.0)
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
    bounds_with(ctx, ids, axes, tolerate_missing_size, |id, key| pose_property(ctx, id, key))
}

fn bounds_with(
    ctx: &WorldRef,
    ids: &[String],
    axes: Frame,
    tolerate_missing_size: bool,
    read: impl Fn(&str, &str) -> mlua::Result<Json>,
) -> mlua::Result<(Frame, [f64; 3])> {
    let mut low = [f64::INFINITY; 3];
    let mut high = [f64::NEG_INFINITY; 3];
    // Measure relative to the first part, not the pivot or world origin:
    // either can be far enough away to erase small offsets during rotation.
    let mut origin = None;
    let orientation = Frame { p: [0.; 3], ..axes };
    let inv = orientation.inv();
    for id in ids {
        let terrain = world::is_a(ctx, id, "Terrain");
        if !terrain && !world::is_a(ctx, id, "BasePart") {
            continue;
        }
        let part = if terrain { Frame::identity() } else { Frame::decode_shorthand(&read(id, "CFrame")?)? };
        let part = part.relative_to(*origin.get_or_insert(part.p));
        let cf = if orientation == Frame::identity() {
            part
        } else {
            Frame::from_cf(&compose(&inv.value(), &part.value()))?
        };
        let half = match read(id, "Size") {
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
                } else if tolerate_missing_size && !terrain {
                    [0.; 3]
                } else {
                    return Err(err("model bounds require complete part Size"));
                }
            }
            Err(_) if tolerate_missing_size && !terrain => [0.; 3],
            Err(e) => return Err(e),
        };
        for row in 0..3 {
            let extent = (0..3)
                .map(|col| cf.r[row * 3 + col].abs() * half[col])
                .sum::<f64>();
            low[row] = low[row].min(cf.p[row] - extent);
            high[row] = high[row].max(cf.p[row] + extent);
        }
    }
    let Some(anchor) = origin else {
        return Ok((axes, [0.; 3]));
    };
    let size = std::array::from_fn(|i| high[i] - low[i]);
    if size.iter().any(|v| !v.is_finite() || *v > f32::MAX as f64) {
        return Err(err("model bounds exceed finite Vector3 range"));
    }
    let offset: [f64; 3] = std::array::from_fn(|i| low[i] / 2. + high[i] / 2.);
    let mut center = orientation;
    center.p = std::array::from_fn(|i| {
        anchor[i] + (0..3).map(|j| orientation.r[i * 3 + j] * offset[j]).sum::<f64>()
    });
    Ok((Frame::from_cf(&center.value())?, size))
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
        if !pivot_set_here(ctx, id) {
            // The WorldPivotData the server sent is the WorldPivot, even where
            // a PrimaryPart (which GetPivot follows) has moved on: a real 0.751
            // client's own character, PrimaryPart HumanoidRootPart, reads the
            // pivot it spawned at, 16 studs from where it walked to (Work at a
            // Pizza Place, 23 Dec 2026).
            if let Some(pivot) = received_pivot(ctx, id) {
                return Ok(pivot);
            }
        }
        let w = ctx.borrow();
        let n = w.nodes.get(id).ok_or_else(|| err("model is unavailable"))?;
        let known = n.local_overrides.contains_key("WorldPivot")
            || n.properties.contains_key("WorldPivot")
            || n.projected
                .as_ref()
                .is_some_and(|p| p.property("WorldPivot").ok().flatten().is_some());
        if !known {
            // Streaming models often omit WorldPivot and PrimaryPart. With a
            // PrimaryPart the pivot is derived in its axes; otherwise use the
            // character root parts (HumanoidRootPart / Torso / UpperTorso) or
            // the derived pivot of the parts.
            drop(w);
            let has_primary = primary(ctx, id)?.is_some();
            if !has_primary {
                if let Some(char_root) = character_velocity::character_root_of_model(ctx, id) {
                    return frame(ctx, &char_root, "CFrame");
                }
            }
            let owned;
            let ids = match ids {
                Some(ids) => ids,
                None => {
                    owned = descendants(ctx, id)?;
                    &owned
                }
            };
            if has_primary {
                return derived_pivot(ctx, id, ids, true);
            }
            for root_name in ["HumanoidRootPart", "Torso", "UpperTorso"] {
                if let Some(root) = ids.iter().find(|d| {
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
            if ids.iter().any(|d| {
                d.as_str() != id
                    && (world::is_a(ctx, d, "BasePart") || world::is_a(ctx, d, "Terrain"))
            }) {
                return derived_pivot(ctx, id, ids, true);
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
    derived_pivot(ctx, id, ids, has_humanoid)
}
fn pivot(ctx: &WorldRef, id: &str, ids: Option<&[String]>) -> mlua::Result<Frame> {
    readable(ctx, id)?;
    if model(ctx, id) && !ctx.borrow().nodes.is_live(id) {
        return world_pivot(ctx, id, None);
    }
    if model(ctx, id) {
        if let Some(part) = primary(ctx, id)?.or_else(|| tool_handle(ctx, id)) {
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
    // Each automatic model's parts at any depth (through folders and nested
    // parts and models), found by walking every listed part's ancestors.
    let mut members: HashMap<&str, Vec<String>> = auto.iter().map(|id| (*id, Vec::new())).collect();
    {
        let listed: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let w = ctx.borrow();
        for id in ids {
            if !world::is_a(ctx, id, "BasePart") {
                continue;
            }
            let mut cursor = w.nodes.parent(id).flatten();
            while let Some(parent) = cursor.filter(|parent| listed.contains(parent.as_str()) && parent != id) {
                if let Some(parts) = members.get_mut(parent.as_str()) {
                    parts.push(id.clone());
                }
                if parent == ids[0] {
                    break;
                }
                cursor = w.nodes.parent(&parent).flatten();
            }
        }
    }
    let mut result = HashMap::new();
    for (model_id, parts) in members {
        result.insert(model_id.to_owned(), derived_pivot(ctx, model_id, &parts, true)?);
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
    // The hierarchy determines the pivot and bounds, but a pose change
    // carries the entire rigid component, even across model boundaries.
    if out.iter().any(|r| r.kind == Kind::Part) {
        use crate::rust_host::joint_graph::{Graph, Scope};
        let graph = Graph::build(ctx, Scope::Rigid)?;
        if !graph.incident.is_empty() {
            let mut covered = HashSet::default();
            let mut connected = Vec::new();
            let mut extra = Vec::new();
            // Only incident parts can appear in a connected walk. Avoid
            // indexing every loose part in a large scenery model.
            let seeds = out.iter().filter(|r| {
                r.kind == Kind::Part && graph.incident.contains_key(&r.id)
            });
            let members: HashSet<_> = seeds.clone()
                .map(|r| r.id.as_str()).collect();
            for record in seeds {
                graph.connected_into(&record.id, &mut covered, &mut connected)?;
                for &part in &connected {
                    if members.contains(part) { continue; }
                    if ids.len() + extra.len() >= MAX_NODES {
                        return Err(err("model movement node limit exceeded"));
                    }
                    extra.push(Record {
                        id: part.to_owned(),
                        parent: ctx.borrow().nodes.parent(part).flatten(),
                        kind: Kind::Part,
                        frame: frame(ctx, part, "CFrame")?,
                    });
                }
            }
            out.extend(extra);
        }
    }
    Ok(out)
}
// Physics feedback can replace frames without advancing the script revision.
// Keep a fixed-size digest rather than duplicating every pose in the journal.
fn pose_digest(records: &[Record], source: Option<Frame>) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    // PivotTo uses the composed pivot, which can change independently
    // of the world frames (e.g. a primary part's PivotOffset).
    if let Some(source) = source {
        for n in source.p.into_iter().chain(source.r) {
            hash.update(n.to_le_bytes());
        }
    }
    for record in records {
        hash.update((record.id.len() as u64).to_le_bytes());
        hash.update(record.id.as_bytes());
        for n in record.frame.p.into_iter().chain(record.frame.r) {
            hash.update(n.to_le_bytes());
        }
    }
    format!("{:x}", hash.finalize())
}

fn actor_pose_digest(ctx: &WorldRef, records: &[Record], source: Option<Frame>) -> Option<String> {
    world::uses_actor_namespace(ctx).then(|| pose_digest(records, source))
}

pub(crate) fn move_members_match(
    ctx: &WorldRef, root: &str, operation: world::ModelMove, writes: &[world::PoseWrite], digest: &str,
) -> bool {
    use world::ModelMove;
    // A direct WorldPivot assignment changes only the pivot. Its source
    // can be automatic, so compare the effective frame, not the raw field.
    if matches!(operation, ModelMove::SetWorldPivot) {
        return writes.len() == 1 && writes[0].id == root
            && writes[0].fields.contains_key("WorldPivot")
            && pose_digest(&[], world_pivot(ctx, root, None).ok()) == digest;
    }
    let Ok(ids) = descendants(ctx, root) else { return false };
    if let ModelMove::Primary(ref anchor) = operation {
        if !ids.contains(anchor) || !matches!(primary(ctx, root), Ok(Some(id)) if &id == anchor) {
            return false;
        }
    }
    let legacy = matches!(operation, ModelMove::Primary(_) | ModelMove::Translate);
    let Ok(mut current) = records(ctx, &ids, legacy) else { return false };
    if current.len() != writes.len() { return false; }
    let source = if matches!(operation, ModelMove::Pivot) {
        let Ok(frame) = pivot(ctx, root, Some(&ids)) else { return false };
        Some(frame)
    } else {
        None
    };
    if pose_digest(&current, source) != digest { return false; }
    if let ModelMove::MoveTo(position) = operation {
        // MoveTo also depends on obstacles outside the model. Recompute
        // placement without publishing any fields or movement intents.
        let Ok(Some(anchor)) = move_to::move_root(ctx, root, &ids) else { return false };
        if move_to::place(ctx, root, &ids, &anchor, position, &mut current).is_err() {
            return false;
        }
        return current.iter().zip(writes).all(|(record, write)| {
            let key = if record.kind == Kind::Model { "WorldPivot" } else { "CFrame" };
            record.id == write.id && write.fields.get(key) == Some(&record.frame.json())
        });
    }
    let mut expected: HashSet<_> = writes.iter().map(|w| w.id.as_str()).collect();
    current.iter().all(|r| expected.remove(r.id.as_str()))
}

// Keep the worker's actual output fences even if replay rejects the batch
// or the root solver writes a different subset of the model.
fn batch_results(ctx: &WorldRef, writes: &[world::PoseWrite]) -> Json {
    let mut stamp = ctx.borrow().local_revision_stamp();
    let mut results = serde_json::Map::new();
    for write in writes {
        for _ in &write.fields {
            stamp = stamp.wrapping_add(1).max(1);
        }
        results.insert(write.id.clone(), json!(stamp));
    }
    Json::Object(results)
}

fn reconcile_batch(
    ctx: &WorldRef, actor: &WorldRef, writes: &[world::PoseWrite], results: &Json,
    revisions: &mut HashMap<(String, u64), u64>,
) {
    let root = ctx.borrow();
    let mut worker = actor.borrow_mut();
    for write in writes {
        let Some(stamp) = results[&write.id].as_u64() else { continue };
        let Some(actual) = root.nodes.local_revision(&write.id) else { continue };
        if actual != stamp {
            revisions.insert((write.id.clone(), stamp), actual);
        }
        let id = write.id.as_str();
        if worker.nodes.local_revision(id) != Some(stamp) { continue; }
        // Only the worker's final write can be shared. Check all overrides,
        // not just this batch, so unrelated worker edits are never discarded.
        if worker.nodes.has_overlay(id) && root.nodes.has_overlay(id)
            && world::local_data(&worker, id).zip(world::local_data(&root, id))
                .is_some_and(|(a, b)| a.local_overrides.keys().all(|key|
                    b.local_overrides.same_value(key, &a.local_overrides)))
        {
            worker.nodes.adopt_entry(id, &root.nodes);
        } else if actual != stamp {
            if let Some(data) = worker.nodes.data_mut(id) { data.local_revision = actual; }
        }
    }
}

struct PivotBaseline {
    pivot: Frame,
    frames: Vec<Frame>,
}
struct Cache {
    world: Weak<RefCell<world::World>>,
    id: String,
    pivot: Frame,
    expected: Vec<Record>,
    baseline: Rc<PivotBaseline>,
}
impl Cache {
    fn bytes(&self) -> usize {
        self.id.capacity()
            + self.expected.capacity() * std::mem::size_of::<Record>()
            + std::mem::size_of::<PivotBaseline>()
            + self.baseline.frames.capacity() * std::mem::size_of::<Frame>()
            + self
                .expected
                .iter()
                .map(|v| v.id.capacity() + v.parent.as_ref().map_or(0, String::capacity))
                .sum::<usize>()
    }
}
#[derive(Default)]
struct Caches(VecDeque<Cache>);
fn cached_baseline(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    source: Frame,
    current: &[Record],
) -> Option<Rc<PivotBaseline>> {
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
    let result = (c.pivot == source && c.expected == current).then(|| c.baseline.clone());
    caches.0.push_back(c);
    result
}
fn save_cache(lua: &Lua, cache: Cache) {
    let bytes = cache.bytes();
    if bytes > MAX_CACHE_BYTES && lua.app_data_ref::<RefCell<Caches>>().is_none() {
        return;
    }
    if lua.app_data_ref::<RefCell<Caches>>().is_none() {
        lua.set_app_data(RefCell::new(Caches::default()));
    }
    let stored = lua.app_data_ref::<RefCell<Caches>>().unwrap();
    let mut stored = stored.borrow_mut();
    stored
        .0
        .retain(|c| !(c.id == cache.id && Weak::ptr_eq(&c.world, &cache.world)));
    // An oversized pose is still a valid move. Drop only its stale entry;
    // evicting unrelated models cannot make this one fit.
    if bytes > MAX_CACHE_BYTES {
        return;
    }
    while stored.0.len() >= 64
        || stored.0.iter().map(Cache::bytes).sum::<usize>() + bytes > MAX_CACHE_BYTES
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
/// Audio and visual sources follow the animated skeleton even through ordinary
/// attachments. Keep script-visible WorldCFrame in its rest space.
pub(crate) fn animated_spatial_frame(ctx: &WorldRef, id: &str) -> Option<CFrameValue> {
    if world::is_a(ctx, id, "Attachment") {
        if !ctx.borrow().nodes.is_live(id) {
            return None;
        }
        return attachments::animated_frame(ctx, id, |node| {
            frame(ctx, node, "Transform").ok().map(Frame::value)
        });
    }
    spatial_frame(ctx, id)
}

/// World-space pose for spatial objects. A part's PivotOffset moves its
/// editing pivot, not the point where an emitter parented to it is located.
pub(crate) fn spatial_frame(ctx: &WorldRef, id: &str) -> Option<CFrameValue> {
    if !ctx.borrow().nodes.is_live(id) || world::is_a(ctx, id, "WorldRoot") {
        return None;
    }
    if world::is_a(ctx, id, "Attachment")
        || ctx.borrow().nodes.live_class_name(id) == Some("NavigationGenerator")
    {
        let raw = attachments::value(ctx, id, "WorldCFrame").ok()?;
        return Frame::decode(&raw).ok().map(Frame::value);
    }
    if world::is_a(ctx, id, "BasePart") || world::is_a(ctx, id, "Camera") {
        return frame(ctx, id, "CFrame").ok().map(Frame::value);
    }
    if model(ctx, id) {
        return pivot(ctx, id, None).ok().map(Frame::value);
    }
    None
}
fn drag_reference_frame(lua: &Lua, ctx: &WorldRef, id: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    let reference = world::get_property(ctx, id, "ReferenceInstance")
        .ok()
        .and_then(|v| world::ref_id(&v))
        .filter(|node| ctx.borrow().nodes.is_live(node));
    let reference = match reference {
        Some(node) if world::is_a(ctx, &node, "Attachment") => {
            Frame::decode(&attachments::value(ctx, &node, "WorldCFrame")?)?
        }
        Some(node) if world::is_a(ctx, &node, "PVInstance") => pivot(ctx, &node, None)?,
        _ => {
            let parent = ctx.borrow().nodes.parent(id).flatten();
            match parent {
                Some(node) if model(ctx, &node) || world::is_a(ctx, &node, "BasePart") => {
                    pivot(ctx, &node, None)?
                }
                _ => Frame::identity(),
            }
        }
    };
    Ok(MultiValue::from_vec(vec![Value::UserData(
        crate::rust_host::cframe::new_userdata(lua, reference.value().to_f32())?,
    )]))
}

/// WorldPivot and PivotOffset keep NaN and infinite parts as written, which
/// `Frame` refuses (real 0.751 client, 24 Dec 2026, probes nan4-nan6):
/// GetPivot then reads the NaN they imply, and PivotTo sends the parts where
/// a bad frame sends them.
fn stored_non_finite(ctx: &WorldRef, id: &str, key: &str) -> Option<CFrameValue> {
    let cf = raw_cframe(&world::get_property(ctx, id, key).ok()?)?;
    (!finite_f32_frame(&cf)).then_some(cf)
}
fn offset_pivot(ctx: &WorldRef, part: &str) -> Option<CFrameValue> {
    let offset = stored_non_finite(ctx, part, "PivotOffset")?;
    Some(raw_mul(&frame(ctx, part, "CFrame").ok()?.value(), &offset))
}
/// The pivot of `id` when a stored WorldPivot or PivotOffset makes it NaN.
fn non_finite_pivot(ctx: &WorldRef, id: &str) -> Option<CFrameValue> {
    if !model(ctx, id) {
        return offset_pivot(ctx, id);
    }
    match primary(ctx, id).ok().flatten() {
        Some(part) => offset_pivot(ctx, &part),
        None => stored_non_finite(ctx, id, "WorldPivot"),
    }
}

fn get_pivot(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let _measuring = Measuring::enter();
    if !args.is_empty() {
        return Err(err("GetPivot expects no arguments"));
    }
    if let Some(cf) = non_finite_pivot(ctx, id) {
        return Ok(MultiValue::from_vec(vec![Value::UserData(
            crate::rust_host::cframe::new_userdata(lua, cf.to_f32())?,
        )]));
    }
    Ok(MultiValue::from_vec(vec![Value::UserData(
        crate::rust_host::cframe::new_userdata(lua, settled_read(ctx, id, pivot(ctx, id, None))?.value().to_f32())?,
    )]))
}
fn get_bounds(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
    size_only: bool,
) -> mlua::Result<MultiValue> {
    let _measuring = Measuring::enter();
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
            vec![Value::UserData(crate::rust_host::cframe::new_userdata(lua, cf.value().to_f32())?), size]
        }));
    }
    let ids = descendants(ctx, id)?;
    // The box takes the axes of the model's pivot. A local automatic pivot is
    // the center of these same bounds in its derived axes: avoid measuring
    // the whole subtree twice to find that center.
    let axes = if ctx.borrow().nodes.server_owned(id) == Some(false)
        && automatic(ctx, id) && primary(ctx, id)?.is_none() && tool_handle(ctx, id).is_none()
    {
        derived_axes(ctx, id, &ids)?
    } else {
        pivot(ctx, id, Some(&ids))?
    };
    let (cf, size) = bounds(ctx, &ids, axes)?;
    let size = Value::Vector(Vector::new(size[0] as f32, size[1] as f32, size[2] as f32));
    Ok(MultiValue::from_vec(if size_only {
        vec![size]
    } else {
        vec![Value::UserData(crate::rust_host::cframe::new_userdata(lua, cf.value().to_f32())?), size]
    }))
}
/// A model moved to a bad frame (one with NaN, infinite or overflowing
/// components) by PivotTo, MoveTo, TranslateBy or SetPrimaryPartCFrame. A
/// real 0.751 client raises nothing and puts the root of each assembly among
/// the model's parts at `fallen_frame()`, the rest of each assembly following
/// (24 Dec 2026, probes nan2-nan6 in Work at a Pizza Place: a Weld's other
/// part ends 4 studs along at (4, -1000000, 0); two loose parts both land at
/// (0, -1000000, 0)).
fn fall_model(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    use crate::rust_host::joint_graph::{Graph, Scope};
    let parts: Vec<String> = descendants(ctx, id)?
        .into_iter()
        .filter(|part| world::is_a(ctx, part, "BasePart"))
        .collect();
    let graph = Graph::build(ctx, Scope::Rigid)?;
    let mut roots: Vec<String> = Vec::new();
    for part in &parts {
        let root = graph.root(ctx, part)?.unwrap_or_else(|| part.clone());
        if parts.contains(&root) && !roots.contains(&root) {
            roots.push(root);
        }
    }
    for root in roots {
        apply_part_transform(lua, ctx, &root, "CFrame", fallen_frame())?;
    }
    Ok(())
}

/// PivotTo with a bad frame. A model's assemblies fall (`fall_model`); a
/// part that roots its assembly, or has none, goes to `fallen_frame()` with
/// its assembly following, as a CFrame write sends it; another part of an
/// assembly sends the root to (0, -3.40282347e+38, 0) instead, read on a
/// real 0.751 client on 24 Dec 2026 (probe nan5, P2; its partner followed 4
/// studs along).
fn fall_pivot(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<MultiValue> {
    if !ctx.borrow().nodes.is_live(id) {
        return Ok(MultiValue::new());
    }
    if model(ctx, id) {
        fall_model(lua, ctx, id)?;
    } else if world::is_a(ctx, id, "BasePart") {
        if roots_own_assembly(ctx, id)? {
            apply_part_transform(lua, ctx, id, "CFrame", fallen_frame())?;
        } else {
            use crate::rust_host::joint_graph::{Graph, Scope};
            if let Some(root) = Graph::build(ctx, Scope::Rigid)?.root(ctx, id)? {
                let lowest = CFrameValue::new([0., -(f32::MAX as f64), 0.], IDENTITY_ROTATION);
                apply_part_transform(lua, ctx, &root, "CFrame", lowest)?;
            }
        }
    }
    Ok(MultiValue::new())
}

fn pivot_to(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    if args.len() != 1 || !movable(ctx, id) {
        return Err(err("PivotTo expects a PVInstance and one CFrame"));
    }
    let target = cframe_arg(&args[0])?;
    // A model keeps the target as its WorldPivot either way, a bad one too
    // (probe nan4, A9: WorldPivot reads NAN, 0, 0 after PivotTo of one).
    let bad_target = target.rotation_known && !finite_f32_frame(&target);
    if bad_target || non_finite_pivot(ctx, id).is_some() {
        fall_pivot(lua, ctx, id)?;
        if model(ctx, id) && ctx.borrow().nodes.is_live(id) {
            world::set_property(lua, ctx, id, "WorldPivot", raw_frame_json(&target))?;
        }
        return Ok(MultiValue::new());
    }
    let target = Frame::from_cf(&target)?;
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
    let digest = actor_pose_digest(ctx, &current, Some(source));
    // Cache original world poses. Even f64 offsets can lose small part
    // coordinates when the pivot is arbitrarily far from the geometry.
    let baseline = cached_baseline(lua, ctx, id, source, &current).unwrap_or_else(|| {
        Rc::new(PivotBaseline {
            pivot: source,
            frames: current.iter().map(|r| r.frame).collect(),
        })
    });
    let mut next = current;
    if target.r == baseline.pivot.r {
        let shift = target.relative_to(baseline.pivot.p).p;
        // TwoDiff: retain the low bits of target - source. A small target
        // otherwise vanishes when the part and source are both far away.
        let residual: [f64; 3] = std::array::from_fn(|i| {
            let source = target.p[i] - shift[i];
            (target.p[i] - (shift[i] + source)) + (source - baseline.pivot.p[i])
        });
        for (record, original) in next.iter_mut().zip(&baseline.frames) {
            let mut moved = *original;
            moved.p = std::array::from_fn(|i| (original.p[i] + shift[i]) + residual[i]);
            record.frame = Frame::from_cf(&moved.value())?;
        }
    } else {
        let relocate = target.move_from(baseline.pivot)?;
        for (record, original) in next.iter_mut().zip(&baseline.frames) {
            record.frame = relocate(*original)?;
        }
    }
    // A model's WorldPivot is left exactly at the target, whatever it pivots
    // on. Read on a real 0.751 client in Work at a Pizza Place, 23 Dec 2026:
    // after PivotTo, a Tool that pivots on its Handle and a Model with a
    // PrimaryPart, with or without a WorldPivot set beforehand, read their
    // WorldPivot equal to the target, as a model with neither does.
    if model(ctx, id) {
        if let Some(r) = next.iter_mut().find(|r| r.id == id) {
            r.frame = target;
        }
    }
    let intent = prepare_character_pivot(lua, ctx, id, &next)?;
    let changes = world::apply_model_pose(ctx, writes(&next), id, digest, world::ModelMove::Pivot)?;
    if let Some(intent) = intent {
        queue_intent(lua, ctx, intent)?;
    }
    // Read the effective post-move pivot: primary offsets may add a last-bit
    // rounding difference, which must not invalidate an otherwise stable cache.
    if model(ctx, id) {
        save_cache(lua, Cache {
            world: Rc::downgrade(ctx),
            id: id.into(),
            pivot: pivot(ctx, id, None)?,
            expected: next,
            baseline,
        });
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
    let mut target = Frame::identity();
    let mut source = Frame::identity();
    let mut exact = None;
    if primary_mode {
        let primary = primary(ctx, id)?.ok_or_else(|| err("Model:SetPrimaryPartCFrame() failed because no PrimaryPart has been set, or the PrimaryPart no longer exists. Please set Model.PrimaryPart before using this."))?;
        if !ids.contains(&primary) {
            return Err(err("PrimaryPart must be inside the model"));
        }
        let cf = cframe_arg(&args[0])?;
        if cf.rotation_known && !finite_f32_frame(&cf) {
            fall_model(lua, ctx, id)?;
            return Ok(MultiValue::new());
        }
        target = Frame::from_cf(&cf)?;
        source = frame(ctx, &primary, "CFrame")?;
        exact = Some(primary);
    } else {
        // Any float32 offset; a NaN or infinite one drops the model's
        // assemblies (real 0.751 client, 24 Dec 2026, probes nan4 and nan6).
        target.p = raw_vector(&args[0], "TranslateBy")?;
        if target.p.iter().any(|v| !v.is_finite()) {
            fall_model(lua, ctx, id)?;
            return Ok(MultiValue::new());
        }
    }
    let relocate = target.move_from(source)?;
    let mut next = records(ctx, &ids, true)?;
    let digest = actor_pose_digest(ctx, &next, None);
    for r in &mut next {
        r.frame = if exact.as_ref() == Some(&r.id) {
            target
        } else {
            relocate(r.frame)?
        };
    }
    let intent = if primary_mode {
        prepare_character_pivot(lua, ctx, id, &next)?
    } else {
        None
    };
    let operation = exact.map_or(world::ModelMove::Translate, world::ModelMove::Primary);
    let changes = world::apply_model_pose(ctx, writes(&next), id, digest, operation)?;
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
    let _measuring = Measuring::enter();
    readable(ctx, id)?;
    if let Some(cf) = stored_non_finite(ctx, id, "WorldPivot") {
        return Ok(Some(Value::UserData(crate::rust_host::cframe::new_userdata(lua, cf.to_f32())?)));
    }
    Ok(Some(Value::UserData(
        crate::rust_host::cframe::new_userdata(lua, settled_read(ctx, id, world_pivot(ctx, id, None))?.value().to_f32())?,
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
    let cf = cframe_arg(&value)?;
    if cf.rotation_known && !finite_f32_frame(&cf) {
        world::set_property(lua, ctx, id, "WorldPivot", raw_frame_json(&cf))?;
        return Ok(true);
    }
    let value = Frame::from_cf(&cf)?;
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
    let digest = actor_pose_digest(ctx, &[], before);
    let mut changes = world::apply_model_pose(
        ctx, writes(&[record]), id, digest, world::ModelMove::SetWorldPivot,
    )?;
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
    let cf = cframe_arg(&value)?;
    if cf.rotation_known && !finite_f32_frame(&cf) {
        world::set_property(lua, ctx, id, "PivotOffset", raw_frame_json(&cf))?;
        return Ok(true);
    }
    let value = Frame::from_cf(&cf)?;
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
    let relocate = target_frame.move_from(old_root)?;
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
            relocate(part_cf)?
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
    let changes = world::apply_pose_batch(ctx, batch_writes, false)?;
    world::pose_events(lua, ctx, changes)
}

pub(super) fn install(ctx: &WorldRef) {
    move_to::install(ctx);
    scaling::install(ctx);
    bulk_move::install(ctx);
    attachments::install(ctx);
    world::register_method(ctx, "DragDetector", "GetReferenceFrame", drag_reference_frame);
    world::register_method(ctx, "PVInstance", "GetPivot", get_pivot);
    // GetOrigin is the legacy alias of GetPivot.
    world::register_method(ctx, "PVInstance", "GetOrigin", get_pivot);
    world::register_method(ctx, "PVInstance", "PivotTo", pivot_to);
    // Retained for legacy scripts: both are documented no-ops, even if
    // the model has been rotated between calls.
    for method in ["SetIdentityOrientation", "ResetOrientationToIdentity"] {
        world::register_method(ctx, "Model", method, |_, _, _, _| Ok(MultiValue::new()));
    }
    for class in ["Model", "Terrain"] {
        world::register_method(ctx, class, "GetBoundingBox", |lua, ctx, id, args| {
            get_bounds(lua, ctx, id, args, false)
        });
        world::register_method(ctx, class, "GetExtentsSize", |lua, ctx, id, args| {
            get_bounds(lua, ctx, id, args, true)
        });
    }
    // The deprecated GetModelCFrame answers GetBoundingBox's CFrame alone
    // (real 0.751 client, 24 Dec 2026: one value, for live, unparented,
    // destroyed and empty models).
    world::register_method(ctx, "Model", "GetModelCFrame", |lua, ctx, id, args| {
        let mut values = get_bounds(lua, ctx, id, args, false)?.into_vec();
        values.truncate(1);
        Ok(MultiValue::from_vec(values))
    });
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
                crate::rust_host::cframe::new_userdata(lua, frame(ctx, &part, "CFrame")?.value().to_f32())?,
            )]))
        },
    );
    world::register_getter(ctx, "WorldPivot", get_world_pivot);
    world::register_getter(ctx, "PrimaryPart", get_primary_part);
    world::register_setter(ctx, "WorldPivot", set_world_pivot);
    world::register_setter(ctx, "PivotOffset", set_offset);
}
