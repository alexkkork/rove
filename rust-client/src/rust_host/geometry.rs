//! Bounded local spatial queries over the projected Instance world.
//!
//! Primitive, decoded mesh and voxel queries share the current world catalog.
//! Shape sweeps and occupied-volume queries live in part_queries.
use super::{
    cframe::CFrameValue,
    misc_values::{self, QueryConfig, QueryIds},
    values,
    world::{self, WorldRef},
};

#[path = "geometry_part_queries.rs"]
mod part_queries;
#[path = "surface_joints.rs"]
pub(super) mod surface_joints;
pub(crate) use part_queries::FixedGeometry;
pub(super) use part_queries::{checked_triangle, parts_within};
#[path = "apply_mesh.rs"]
pub(super) mod apply_mesh;
#[path = "terrain_materials.rs"]
pub(crate) mod terrain_materials;
#[path = "assembly_inertia.rs"]
pub(super) mod assembly_inertia;
#[path = "part_velocity.rs"]
mod part_velocity;
#[path = "explosion.rs"]
pub(super) mod explosion;
pub(crate) use part_velocity::{current_motion_or_zero, JoinMotion, ParentMotion, SplitMotion};
pub(crate) use part_velocity::velocity_at_point;
pub(super) use part_velocity::motion_vector;
#[path = "part_grounded.rs"]
mod part_grounded;
#[path = "part_mass_properties.rs"]
pub(crate) mod part_mass_properties;
#[path = "part_mass_events.rs"]
pub(crate) mod mass_events;
#[path = "part_derived_members.rs"]
mod part_derived_members;
#[cfg(test)]
#[path = "geometry_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "geometry_simplex_tests.rs"]
mod simplex_tests;
use mlua::{Lua, MultiValue, UserData, UserDataFields, UserDataMethods, Value, Vector};
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    hash::BuildHasher,
    rc::{Rc, Weak},
};

// Compared with the whole world's instance count: large games have well over
// 100k instances, and the per-query work limits still bound each query.
const MAX_CANDIDATES: usize = 4_000_000;
pub(super) const MAX_DISTANCE: f64 = 15_000.0;

// A legacy query passes a temporary array, whereas RaycastParams owns a
// reusable list. Never allocate a shared wrapper or sort a one-shot list.
enum FilterIds {
    Local(Vec<String>),
    Shared(QueryIds),
}
impl From<Vec<String>> for FilterIds {
    fn from(ids: Vec<String>) -> Self {
        Self::Local(ids)
    }
}
impl FilterIds {
    fn push(&mut self, id: String) {
        match self {
            Self::Local(ids) => ids.push(id),
            Self::Shared(ids) => ids.push(id),
        }
    }
}

struct Filter {
    exclude: FilterIds,
    include: FilterIds,
    include_active: bool,
    legacy: FilterIds,
    legacy_include: bool,
    respect_collide: bool,
    brute_force: bool,
    ignore_water: bool,
    collision_group: std::borrow::Cow<'static, str>,
    margin: f64,
    size_gradient: f64,
}
impl Default for Filter {
    fn default() -> Self {
        Self {
            exclude: FilterIds::Local(Vec::new()),
            include: FilterIds::Local(Vec::new()),
            include_active: false,
            legacy: FilterIds::Local(Vec::new()),
            legacy_include: false,
            respect_collide: false,
            brute_force: false,
            ignore_water: false,
            collision_group: "Default".into(),
            margin: 0.,
            size_gradient: 0.,
        }
    }
}
struct Hit {
    world: Weak<RefCell<world::World>>,
    id: String,
    position: [f32; 3],
    normal: [f32; 3],
    distance: f64,
    material: i64,
}

fn err(s: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(s.into())
}
// Share the parameter snapshot until the next list edit.
fn query_filter(config: QueryConfig<QueryIds>) -> (Filter, usize, f64) {
    let filter = Filter {
        exclude: FilterIds::Shared(config.exclude.unwrap_or_default()),
        include_active: config.include.is_some(),
        include: FilterIds::Shared(config.include.unwrap_or_default()),
        legacy: FilterIds::Shared(config.legacy),
        legacy_include: config.filter_type == 1,
        respect_collide: config.respect,
        brute_force: config.brute,
        ignore_water: config.ignore_water,
        collision_group: config.group.into(),
        margin: config.margin,
        size_gradient: config.size_gradient,
    };
    (filter, config.max_parts as usize, config.tolerance)
}
/// The material a hit reports when the part's Material was never received:
/// Roblox's default, Plastic (a missing value used to fail the whole raycast).
fn plastic_material() -> Json {
    json!({"$enum":{"type":"Material","name":"Plastic","value":256}})
}
/// A Vector3 argument as given, NaN and infinity included: Roblox's spatial
/// queries answer those (usually with nil) instead of erroring.
fn read_vec_any(v: &Value) -> mlua::Result<[f64; 3]> {
    match v {
        Value::Vector(v) => Ok([v.x() as f64, v.y() as f64, v.z() as f64]),
        _ => Err(err("Vector3 expected")),
    }
}
fn finite3(v: &[f64; 3]) -> bool {
    v.iter().all(|x| x.is_finite())
}
fn read_vec(v: &Value) -> mlua::Result<[f64; 3]> {
    match v {
        Value::Vector(v) => {
            let a = [v.x() as f64, v.y() as f64, v.z() as f64];
            if a.iter().all(|x| x.is_finite()) {
                Ok(a)
            } else {
                Err(err("Raycast requires finite vectors"))
            }
        }
        _ => Err(err("Vector3 expected")),
    }
}
impl UserData for Hit {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "RaycastResult");
        f.add_field_method_get("Instance", |lua, h| {
            let ctx = h
                .world
                .upgrade()
                .ok_or_else(|| err("world has been released"))?;
            world::instance(lua, &ctx, &h.id)
        });
        f.add_field_method_get("Position", |_, h| {
            Ok(Vector::new(h.position[0], h.position[1], h.position[2]))
        });
        f.add_field_method_get("Normal", |_, h| {
            Ok(Vector::new(h.normal[0], h.normal[1], h.normal[2]))
        });
        f.add_field_method_get("Distance", |_, h| Ok(h.distance));
        f.add_field_method_get("Material", |lua, h| material_item(lua, h.material));
    }
    fn add_methods<M: UserDataMethods<Self>>(_m: &mut M) {}
}

fn point(v: &Json) -> mlua::Result<[f64; 3]> {
    let a = v
        .get("$vector3")
        .and_then(Json::as_array)
        .filter(|a| a.len() == 3)
        .ok_or_else(|| err("ray query part Size is unavailable"))?;
    let mut x = [0.; 3];
    for i in 0..3 {
        x[i] = a[i]
            .as_f64()
            .ok_or_else(|| err("ray query geometry must be numeric"))?;
        // Roblox keeps every part dimension at 0.001 studs or more, so a zero
        // or broken size is a sliver here too rather than failing the whole
        // query (one such part made every raycast near it error in Brookhaven).
        if !x[i].is_finite() || x[i] > f32::MAX as f64 {
            x[i] = 0.001;
        }
        x[i] = x[i].max(0.001);
    }
    Ok(x)
}
const IDENTITY_ROT: [f64; 9] = [1., 0., 0., 0., 1., 0., 0., 0., 1.];

#[inline]
fn validate_rotation(rot: &[f64; 9]) -> mlua::Result<bool> {
    if *rot == IDENTITY_ROT {
        return Ok(true);
    }
    if !rot.iter().all(|x| x.is_finite()) {
        return Err(err("ray query needs a rigid part rotation"));
    }
    for a in 0..3 {
        for b in a..3 {
            let d = rot[a] * rot[b] + rot[3 + a] * rot[3 + b] + rot[6 + a] * rot[6 + b];
            let target = if a == b { 1. } else { 0. };
            if (d - target).abs() > 1e-4 {
                return Err(err("ray query needs a rigid part rotation"));
            }
        }
    }
    let det = rot[0] * (rot[4] * rot[8] - rot[5] * rot[7])
        - rot[1] * (rot[3] * rot[8] - rot[5] * rot[6])
        + rot[2] * (rot[3] * rot[7] - rot[4] * rot[6]);
    if (det - 1.).abs() > 1e-4 {
        return Err(err("ray query needs a right-handed part rotation"));
    }
    Ok(false)
}

#[inline]
fn parse_frame_inner(inner: &Json) -> mlua::Result<([f64; 3], [f64; 9], bool)> {
    let p = inner
        .get("position")
        .and_then(Json::as_array)
        .filter(|p| p.len() == 3)
        .ok_or_else(|| err("ray query part CFrame is unavailable"))?;
    let mut pos = [0.; 3];
    for i in 0..3 {
        pos[i] = p[i].as_f64().ok_or_else(|| err("invalid CFrame"))?;
        if !pos[i].is_finite() {
            return Err(err("ray query needs a rigid part rotation"));
        }
    }
    // A received CFrame may name its rotation instead of listing it: a
    // rotation id (one of the 24 axis-aligned rotations; 2 is the identity)
    // or a packed quaternion. A part turned 90 degrees arrives that way, and
    // reading it as unrotated put the part's box across the wrong axis.
    let Some(value) = inner.get("rotation").filter(|value| value.is_array()) else {
        let rot = inner.as_object().and_then(super::cframe::compact_or_position_only)
            .ok_or_else(|| err("ray query needs a rigid part rotation"))?;
        let is_identity = validate_rotation(&rot)?;
        return Ok((pos, rot, is_identity));
    };
    let r = value
        .as_array()
        .filter(|r| r.len() == 9)
        .ok_or_else(|| err("ray query needs a rigid part rotation"))?;
    let mut rot = [0.; 9];
    for i in 0..9 {
        rot[i] = r[i].as_f64().ok_or_else(|| err("invalid CFrame"))?;
    }
    let is_identity = validate_rotation(&rot)?;
    Ok((pos, rot, is_identity))
}

pub(super) use crate::movement_math::orthonormal_rotation;
fn read_frame(v: &Json) -> mlua::Result<CFrameValue> {
    let inner = v
        .get("$cframe")
        .ok_or_else(|| err("ray query part CFrame is unavailable"))?;
    let (pos, rot, _) = parse_frame_inner(inner)?;
    Ok(CFrameValue::new(pos, orthonormal_rotation(rot)))
}
fn mul_t(r: [f64; 9], v: [f64; 3]) -> [f64; 3] {
    [
        r[0] * v[0] + r[3] * v[1] + r[6] * v[2],
        r[1] * v[0] + r[4] * v[1] + r[7] * v[2],
        r[2] * v[0] + r[5] * v[1] + r[8] * v[2],
    ]
}
// Normalizing a segment and reconstructing its intersection distance can
// round a hit a few ulps past the endpoint. Never extend the returned ray.
#[inline]
pub(super) fn segment_distance(t: f64, limit: f64) -> Option<f64> {
    if !t.is_finite() || t < 0. || t - limit > 16. * f64::EPSILON * limit {
        None
    } else {
        Some(t.min(limit))
    }
}

fn ray_triangle(
    o: [f64; 3], d: [f64; 3], a: [f64; 3], b: [f64; 3], c: [f64; 3], limit: f64,
) -> Option<(f64, [f64; 3])> {
    triangle_hit::<false>(o,d,a,b,c,limit)
}

fn triangle_hit<const HALF_OPEN: bool>(
    o: [f64; 3],
    d: [f64; 3],
    a: [f64; 3],
    b: [f64; 3],
    c: [f64; 3],
    limit: f64,
) -> Option<(f64, [f64; 3])> {
    let sub = |x: [f64; 3], y: [f64; 3]| [x[0] - y[0], x[1] - y[1], x[2] - y[2]];
    let cross = |x: [f64; 3], y: [f64; 3]| {
        [
            x[1] * y[2] - x[2] * y[1],
            x[2] * y[0] - x[0] * y[2],
            x[0] * y[1] - x[1] * y[0],
        ]
    };
    let dot = |x: [f64; 3], y: [f64; 3]| x[0] * y[0] + x[1] * y[1] + x[2] * y[2];
    // Project along the ray's dominant axis. Each edge test then depends
    // only on its two endpoints, so adjacent triangles agree at a seam.
    let mut z = if d[0].abs() > d[1].abs() { 0 } else { 1 };
    if d[2].abs() > d[z].abs() { z = 2; }
    if d[z] == 0. { return None; }
    let x = (z + 1) % 3;
    let y = (z + 2) % 3;
    let sx = d[x] / d[z];
    let sy = d[y] / d[z];
    let project = |point| {
        let p = sub(point, o);
        [p[x] - sx*p[z], p[y] - sy*p[z], p[z]]
    };
    let [u, v, w] = [a, b, c].map(project);
    let edge = |p: [f64; 3], q: [f64; 3]| p[0]*q[1] - p[1]*q[0];
    let (wa, wb, wc) = (edge(v, w), edge(w, u), edge(u, v));
    if (wa < 0. || wb < 0. || wc < 0.) && (wa > 0. || wb > 0. || wc > 0.) {
        return None;
    }
    let det = wa + wb + wc;
    if det == 0. { return None; }
    if HALF_OPEN {
        // Give an edge to just one projected triangle per sheet. Normalize
        // orientation first so reversing a face cannot change ownership.
        let owns = |p: [f64;3], q: [f64;3]| {
            (p[1] < q[1] || (p[1] == q[1] && p[0] < q[0])) == (det > 0.)
        };
        if (wa == 0. && !owns(v,w)) || (wb == 0. && !owns(w,u))
            || (wc == 0. && !owns(u,v)) { return None; }
    }
    let t = (wa*u[2] + wb*v[2] + wc*w[2]) / (det*d[z]);
    let t = segment_distance(t, limit)?;
    let mut n = cross(sub(b, a), sub(c, a));
    if dot(n, d) == 0. { return None; }
    let len = n[0].hypot(n[1]).hypot(n[2]);
    if !len.is_finite() || len == 0. {
        return None;
    }
    for x in &mut n {
        *x /= len
    }
    if dot(n, d) > 0. {
        for x in &mut n {
            *x = -*x
        }
    }
    Some((t, n))
}
fn original_property(ctx: &WorldRef, id: &str, key: &str) -> Option<Json> {
    let world = ctx.borrow();
    if let Some(v) = world.nodes.get(id).and_then(|n| n.properties.get(key)) {
        return Some(v.clone());
    }
    world
        .snapshot
        .get("nodes")
        .and_then(Json::as_array)?
        .iter()
        .find(|record| record.get("id").and_then(Json::as_str) == Some(id))
        .and_then(|record| record.get("properties"))
        .and_then(|properties| properties.get(key))
        .cloned()
}
fn decode_mesh_points(vertices: &[Json]) -> mlua::Result<Vec<[f64; 3]>> {
    let mut points = Vec::with_capacity(vertices.len());
    for vertex in vertices {
        let a = vertex
            .as_array()
            .filter(|a| a.len() == 3)
            .ok_or_else(|| err("ray query requires three geometry components"))?;
        let mut p = [0.; 3];
        for i in 0..3 {
            p[i] = a[i]
                .as_f64()
                .ok_or_else(|| err("ray query geometry must be numeric"))?;
            if !p[i].is_finite() || p[i].abs() > f32::MAX as f64 {
                return Err(err("ray query geometry must fit finite Vector3"));
            }
        }
        points.push(p)
    }
    Ok(points)
}

// Recover part-space vertices directly from the receipt. Never pass them
// through the current world position when applying a different pose.
pub(super) fn mesh_local_points(
    ctx: &WorldRef, id: &str, vertices: &[Json], local_scaled: bool,
    current: &CFrameValue, size: [f64; 3],
) -> mlua::Result<Vec<[f64; 3]>> {
    let (mut points, scale) = mesh_source_points(ctx, id, vertices, local_scaled, current, size, size)?;
    for p in &mut points {
        for i in 0..3 {
            p[i] *= scale[i];
            if !p[i].is_finite() || p[i].abs() > f32::MAX as f64 {
                return Err(err("decoded mesh vertex exceeds finite Vector3 range"));
            }
        }
    }
    Ok(points)
}

// Keep the received geometry separate from the requested scale so topology
// checks don't depend on a transient part size or a flattened cast override.
fn mesh_source_points(
    ctx: &WorldRef, id: &str, vertices: &[Json], local_scaled: bool,
    current: &CFrameValue, current_size: [f64; 3], requested_size: [f64; 3],
) -> mlua::Result<(Vec<[f64; 3]>, [f64; 3])> {
    let mut points = decode_mesh_points(vertices)?;
    let mut scale = requested_size;
    if !local_scaled {
        let w = ctx.borrow();
        let n = w.nodes.get(id)
            .ok_or_else(|| err("instance is not in this world"))?;
        let before = if n.local_overrides.contains_key("CFrame") {
            read_frame(
                &original_property(ctx, id, "CFrame")
                    .ok_or_else(|| err("decoded geometry source pose is unavailable"))?,
            )?
        } else {
            current.clone()
        };
        for p in &mut points {
            *p = mul_t(before.rotation, sub3(*p, before.position));
        }
        let old = if n.local_overrides.contains_key("Size") {
            point(&original_property(ctx, id, "Size")
                .ok_or_else(|| err("decoded geometry source Size is unavailable"))?)?
        } else {
            current_size
        };
        for i in 0..3 {
            if old[i] <= 0. {
                return Err(err("decoded geometry source Size is invalid"));
            }
            scale[i] /= old[i];
        }
    }
    Ok((points, scale))
}

// Untouched received meshes already use world space. For edited or
// normalized meshes, keep coordinates local until a consumer needs
// world points: translating short edges can destroy their collinearity.
fn mesh_query_points(ctx: &WorldRef, id: &str, vertices: &[Json], local_scaled: bool)
    -> mlua::Result<(Vec<[f64; 3]>, Option<CFrameValue>)> {
    let resized = {
        let w = ctx.borrow();
        let n = w.nodes.get(id).ok_or_else(|| err("instance is not in this world"))?;
        let resized = n.local_overrides.contains_key("Size");
        if !local_scaled && !resized && !n.local_overrides.contains_key("CFrame") {
            return Ok((decode_mesh_points(vertices)?, None));
        }
        resized
    };
    let after = read_frame(&world::get_property(ctx, id, "CFrame")?)?;
    let size = if local_scaled || resized {
        point(&world::get_property(ctx, id, "Size")?)?
    } else { [1.; 3] };
    let points = mesh_local_points(ctx, id, vertices, local_scaled, &after, size)?;
    Ok((points, Some(after)))
}

pub(super) fn mesh_world_points(ctx: &WorldRef, id: &str, vertices: &[Json], local_scaled: bool) -> mlua::Result<Vec<[f64; 3]>> {
    let (mut points, pose) = mesh_query_points(ctx, id, vertices, local_scaled)?;
    let Some(after) = pose else { return Ok(points) };
    for p in &mut points {
        let local = *p;
        for i in 0..3 {
            p[i] = after.position[i]
                + after.rotation[i * 3] * local[0]
                + after.rotation[i * 3 + 1] * local[1]
                + after.rotation[i * 3 + 2] * local[2];
            if !p[i].is_finite() || p[i].abs() > f32::MAX as f64 {
                return Err(err("decoded mesh vertex exceeds finite Vector3 range"));
            }
        }
    }
    Ok(points)
}
/// Rays from inside a closed collision mesh skip its exit faces, like the
/// primitive `leaves_part` rule: Roblox reports only surfaces a ray enters.
/// Entry/exit is decided by odd/even shell parity, so it does not depend on
/// triangle winding. Open meshes are surfaces and stay double-sided. Terrain
/// passes `front_faces_only = false` and keeps its previous behaviour.
fn ray_mesh(
    ctx: &WorldRef,
    id: &str,
    data: &Json,
    o: [f64; 3],
    d: [f64; 3],
    limit: f64,
    front_faces_only: bool,
    blocked_origin: Option<&mut bool>,
    work: &mut usize,
) -> mlua::Result<Option<(f64, [f64; 3])>> {
    let vertices = data
        .get("vertices")
        .and_then(Json::as_array)
        .filter(|v| !v.is_empty() && v.len() <= 65536)
        .ok_or_else(|| err("decoded collision mesh size is invalid"))?;
    let triangles = data
        .get("triangles")
        .and_then(Json::as_array)
        .filter(|v| !v.is_empty() && v.len() <= 131072)
        .ok_or_else(|| err("decoded collision mesh size is invalid"))?;
    *work = (*work).saturating_add(vertices.len() + triangles.len());
    if *work > 1_000_000 {
        return Err(err("ray query geometry work limit exceeded"));
    }
    let (points, pose) = mesh_query_points(ctx, id, vertices, data["local_scaled"] == true)?;
    let (o, d) = match &pose {
        Some(frame) => (mul_t(frame.rotation, sub3(o, frame.position)), mul_t(frame.rotation, d)),
        None => (o, d),
    };
    let hit = ray_mesh_points(&points, triangles, o, d, limit, front_faces_only, blocked_origin, work)?;
    Ok(match (pose, hit) {
        (Some(frame), Some((distance, normal))) => {
            let r = frame.rotation;
            let world = std::array::from_fn(|i| {
                r[3*i] * normal[0] + r[3*i+1] * normal[1] + r[3*i+2] * normal[2]
            });
            Some((distance, world))
        }
        (_, hit) => hit,
    })
}

// Two touching solids contribute an exit and an entry at the same
// distance. Neither is a boundary of the combined volume.
fn retain_mesh_crossings<T: Copy>(hits: &mut Vec<T>, distance: impl Fn(T) -> f64) {
    let mut kept = 0;
    let mut i = 0;
    while i < hits.len() {
        let start = i;
        let t = distance(hits[i]);
        i += 1;
        while i < hits.len() && (distance(hits[i])-t).abs() <= 1e-9*t.abs().max(1.) { i += 1; }
        if (i-start)%2 == 1 {
            hits[kept] = hits[start];
            kept += 1;
        }
    }
    hits.truncate(kept);
}

fn ray_mesh_points(
    points: &[[f64; 3]], triangles: &[Json], o: [f64; 3], d: [f64; 3],
    limit: f64, front_faces_only: bool, blocked_origin: Option<&mut bool>, work: &mut usize,
) -> mlua::Result<Option<(f64, [f64; 3])>> {
    let mut tris = Vec::with_capacity(triangles.len());
    for triangle in triangles {
        let indices = part_queries::checked_triangle(points, triangle, [1.; 3])?;
        tris.push(indices.map(|i| points[i]));
    }
    let nearest = |tris: &[[[f64; 3]; 3]]| {
        let mut best = None;
        for t in tris {
            if let Some(hit) = ray_triangle(
                o,
                d,
                t[0],
                t[1],
                t[2],
                best.map(|h: (f64, [f64; 3])| h.0).unwrap_or(limit),
            ) {
                best = Some(hit)
            }
        }
        best
    };
    if !front_faces_only && blocked_origin.is_none() {
        return Ok(nearest(&tris));
    }
    let (closed,welded) = mesh_closure(&tris);
    if !closed {
        return Ok(nearest(&tris));
    }
    // A corner probe must start in free space, even when its ray is
    // too short to reach the exit face. Open sheets enclose no volume.
    if let Some(blocked) = blocked_origin {
        let within_bounds = (0..3).all(|i| points.iter().any(|p| p[i] <= o[i])
            && points.iter().any(|p| p[i] >= o[i]));
        if within_bounds && mesh_contains(&tris, o, work)? {
            *blocked = true;
            return Ok(None);
        }
    }
    if !front_faces_only { return Ok(nearest(&tris)); }
    // Every crossing along the whole ray, nearest first; an edge or vertex
    // shared by several triangles counts once.
    let mut hits: Vec<(f64, [f64; 3])> = tris
        .iter()
        .filter_map(|t| if welded {
            triangle_hit::<true>(o,d,t[0],t[1],t[2],f64::MAX)
        } else { ray_triangle(o, d, t[0], t[1], t[2], f64::MAX) })
        .collect();
    if !hits.iter().any(|h| segment_distance(h.0, limit).is_some()) {
        return Ok(None);
    }
    hits.sort_by(|a, b| a.0.total_cmp(&b.0));
    if welded {
        retain_mesh_crossings(&mut hits, |h| h.0);
        if hits.is_empty() { return Ok(None); }
    } else {
        hits.dedup_by(|a, b| (a.0 - b.0).abs() <= 1e-9 * a.0.abs().max(b.0.abs()).max(1.));
    }
    let d_len = d[0].hypot(d[1]).hypot(d[2]);
    let at = |t: f64| [o[0] + d[0] * t, o[1] + d[1] * t, o[2] + d[2] * t];
    // Is the stretch just after the first crossing inside the solid? Probe it
    // directly rather than trusting the ray's own parity, which a grazed
    // silhouette edge can miscount.
    let inside_after_first = if hits.len() >= 2 {
        mesh_contains(&tris, at((hits[0].0 + hits[1].0) * 0.5), work)?
    } else if hits[0].0 * d_len > 1e-7 {
        !mesh_contains(&tris, o, work)?
    } else {
        false // Starts on the surface and leaves through it.
    };
    for (k, (t, normal)) in hits.into_iter().enumerate() {
        let Some(distance) = segment_distance(t, limit) else { break };
        if inside_after_first == (k % 2 == 0) {
            return Ok(Some((distance, normal)));
        }
    }
    Ok(None)
}
type MeshPointKey = [u64; 3];
type MeshEdges = std::collections::HashMap<(MeshPointKey, MeshPointKey), usize>;

// A split edge and the chain opposite it have even endpoint parity
// along their shared line. Unlike signed mass integration, ray and
// overlap queries must also accept inconsistent triangle winding.
fn closed_edges(edges: &MeshEdges) -> bool {
    paired_edges(edges, false)
}

fn paired_edges(edges: &MeshEdges, allow_welds: bool) -> bool {
    let mut odd = std::collections::HashSet::new();
    for (&(a, b), &count) in edges {
        match count {
            2 => continue,
            1 => {}
            _ if allow_welds && count % 2 == 0 => continue,
            _ if allow_welds => {}
            _ => return false,
        }
        let delta = sub3(b.map(f64::from_bits), a.map(f64::from_bits));
        let length = length3(delta);
        if !length.is_finite() || length == 0. { return false; }
        // Keep exact vertex keys. Quantize only the unoriented direction
        // to tolerate roundoff after posing a subdivided edge.
        let mut axis = delta.map(|x| (x / length * 1e12).round() as i64);
        if axis < [0; 3] { axis = axis.map(|x| -x); }
        for endpoint in [a, b] {
            let event = (endpoint, axis);
            if !odd.remove(&event) { odd.insert(event); }
        }
    }
    odd.is_empty()
}

#[cfg(test)]
fn mesh_is_closed(tris: &[[[f64; 3]; 3]]) -> bool {
    mesh_closure(tris).0
}
fn mesh_closure(tris: &[[[f64; 3]; 3]]) -> (bool,bool) {
    let key = |v: [f64; 3]| v.map(|x| if x == 0. { 0 } else { x.to_bits() });
    let mut edges: std::collections::HashMap<([u64; 3], [u64; 3]), usize> =
        std::collections::HashMap::with_capacity(tris.len() * 3 / 2);
    for t in tris {
        for i in 0..3 {
            let a = key(t[i]);
            let b = key(t[(i + 1) % 3]);
            *edges.entry(if a < b { (a, b) } else { (b, a) }).or_default() += 1;
        }
    }
    (paired_edges(&edges, true), edges.values().any(|&n| n>2))
}
/// Odd/even containment along three skewed axes, majority vote (as in
/// geometry_part_queries), so an axis that grazes an edge is outvoted.
fn mesh_contains(tris: &[[[f64; 3]; 3]], p: [f64; 3], work: &mut usize) -> mlua::Result<bool> {
    *work = (*work).saturating_add(tris.len() * 3);
    if *work > 1_000_000 {
        return Err(err("ray query geometry work limit exceeded"));
    }
    let mut inside = 0;
    for axis in [[1., 0.371, 0.529], [0.193, 1., 0.617], [0.419, 0.283, 1.]] {
        let hits = tris
            .iter()
            .filter(|t| triangle_hit::<true>(p, axis, t[0], t[1], t[2], f64::MAX).is_some())
            .count();
        inside += usize::from(hits % 2 == 1);
    }
    Ok(inside >= 2)
}
#[cfg(test)]
fn cast_voxels<M>(
    data: &Json,
    direction: [f64; 3],
    limit: f64,
    moving: M,
    ignore_water: bool,
    work: &mut usize,
) -> mlua::Result<Option<(ConvexHit, Option<Json>)>>
where
    M: Fn([f64; 3]) -> [f64; 3],
{
    let identity = [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
    let cells = voxel_grid_cells(data, ignore_water, None, work)?;
    let mut best: Option<(ConvexHit, Option<Json>)> = None;
    for cell in cells {
        let (center, half, material) = cell?;
        let material = material.map(|m| json!({"$enum":{"type":"Material","value":m}}));
        let hit = cast_convex(
            direction,
            best.as_ref().map_or(limit, |(hit, _)| hit.distance),
            &moving,
            |axis| add3(center, box_support(identity, half, axis)),
            work,
        )?;
        if let Some(hit) = hit {
            if hit.distance > 0.
                && best
                    .as_ref()
                    .is_none_or(|(old, _)| hit.distance < old.distance)
            {
                best = Some((hit, material));
            }
        }
    }
    Ok(best)
}
fn material_item(lua: &Lua, number: i64) -> mlua::Result<mlua::AnyUserData> {
    let code = i32::try_from(number).map_err(|_| err("unknown $enum value"))?;
    super::enums::enum_item_by_value(lua, "Material", code)?
        .ok_or_else(|| err("unknown $enum value"))
}

fn material_value(v: &Json) -> mlua::Result<i64> {
    let n = v
        .get("$enum")
        .and_then(|e| e.get("value"))
        .or_else(|| Some(v))
        .and_then(Json::as_i64)
        .ok_or_else(|| err("ray query has invalid material"))?;
    if n < 0 {
        return Err(err("ray query has invalid material"));
    }
    Ok(n)
}
#[cfg(test)]
fn ray_voxel_grid(
    data: &Json, o: [f64; 3], d: [f64; 3], limit: f64, ignore_water: bool, work: &mut usize,
) -> mlua::Result<Option<(f64, [f64; 3], Json)>> {
    ray_snapshot_with_edits(data, o, d, limit, ignore_water, work, |_, _| 0)
}

fn ray_snapshot_with_edits(
    data: &Json,
    o: [f64; 3],
    d: [f64; 3],
    limit: f64,
    ignore_water: bool,
    work: &mut usize,
    edited_class: impl Fn([f64; 3], [f64; 3]) -> u8,
) -> mlua::Result<Option<(f64, [f64; 3], Json)>> {
    let grid = snapshot_grid(data)?;
    let indices = ray_indices(&grid, o, d, limit);
    let SnapshotGrid { origin: base, cell_size: cell, shape, occupancy, materials } = grid;
    let common = data.get("material");
    let frame = CFrameValue::new([0.; 3], IDENTITY_ROT);
    let half = cell.map(|v| v * 0.5);
    let class_at = |c: [i64; 3]| -> u8 {
        if (0..3).any(|k| c[k] < 0 || c[k] >= shape[k] as i64) {
            return 0;
        }
        let i = c[0] as usize * shape[1] * shape[2] + c[1] as usize * shape[2] + c[2] as usize;
        if occupancy[i].as_bool() != Some(true) {
            return 0;
        }
        let mat = materials
            .and_then(|a| a.get(i))
            .or(common)
            .and_then(|v| material_value(v).ok());
        match mat {
            Some(1792) => 0,
            Some(2048) if ignore_water => 0,
            Some(2048) => 1,
            _ => 2,
        }
    };
    let mut cur_limit = limit;
    let mut ray_aabb = WorldAabb::from_ray(o, d, cur_limit);
    let mut best: Option<(f64, [f64; 3], Json)> = None;
    let mut best_index = usize::MAX;
    for (enter, i) in indices {
        if enter > cur_limit + 1e-9 { break; }
        *work = work.saturating_add(1);
        if *work > 1_000_000 {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let occupied = occupancy[i]
            .as_bool()
            .ok_or_else(|| err("voxel occupancy must be boolean"))?;
        if !occupied {
            continue;
        }
        let raw = materials.and_then(|a| a.get(i)).or(common);
        if ignore_water && raw.is_none() {
            return Err(err("terrain material data is unavailable for IgnoreWater"));
        }
        let mat = raw.map(material_value).transpose()?;
        if mat == Some(1792) || (ignore_water && mat == Some(2048)) {
            continue;
        }
        let xyz = [
            i / (shape[1] * shape[2]),
            (i / shape[2]) % shape[1],
            i % shape[2],
        ];
        let center = [
            base[0] + cell[0] * (xyz[0] as f64 + 0.5),
            base[1] + cell[1] * (xyz[1] as f64 + 0.5),
            base[2] + cell[2] * (xyz[2] as f64 + 0.5),
        ];
        if !ray_aabb.overlaps_center_extents(center, half) {
            continue;
        }
        let pose = CFrameValue::new(center, frame.rotation);
        if let Some((t, n)) = ray_box(o, d, &pose, half, cur_limit) {
            // Same rule as the sparse Terrain grid: skip the exit face of the
            // cell the ray starts in and faces shared with an equal or denser cell.
            let here = class_at([xyz[0] as i64, xyz[1] as i64, xyz[2] as i64]);
            let from = [
                xyz[0] as i64 + n[0].round() as i64,
                xyz[1] as i64 + n[1].round() as i64,
                xyz[2] as i64 + n[2].round() as i64,
            ];
            if dot3(n, d) < 0.
                && class_at(from) < here
                && best.as_ref().is_none_or(|h| t < h.0 || (t == h.0 && i < best_index))
                && edited_class(add3(o, scale3(d, t)), n) < here
            {
                best_index = i;
                let material = match raw {
                    Some(raw) if raw.get("$enum").is_some() => raw.clone(),
                    Some(_) => json!({"$enum":{"type":"Material","value":mat.unwrap()}}),
                    None => plastic_material(),
                };
                cur_limit = t;
                ray_aabb = WorldAabb::from_ray(o, d, cur_limit);
                best = Some((t, n, material));
            }
        }
    }
    Ok(best)
}
// Avoid deep-copying the occupancy and material arrays per query.
// Projected nodes may still require the ordinary property decoder.
pub(super) fn terrain_geometry<'a>(w: &'a world::World, id: &str) -> mlua::Result<std::borrow::Cow<'a, Json>> {
    use std::borrow::Cow;
    if !w.nodes.is_materialized(id) {
        return w.nodes.projected(id)
            .and_then(|p| p.raw().property("CollisionGeometry"))
            .map(Cow::Owned)
            .ok_or_else(|| err("Terrain collision geometry is unavailable"));
    }
    if let Some(data) = w.nodes.get(id).and_then(|n| {
        n.local_overrides.get("CollisionGeometry").or_else(|| n.properties.get("CollisionGeometry"))
    }) {
        if matches!(data.get("kind").and_then(Json::as_str), Some("voxel_grid" | "triangle_mesh")) {
            return Ok(Cow::Borrowed(data));
        }
    }
    world::get_property_from_world(w, id, "CollisionGeometry").map(Cow::Owned)
}

struct SnapshotGrid<'a> {
    origin: [f64;3],
    cell_size: [f64;3],
    shape: [usize;3],
    occupancy: &'a Vec<Json>,
    materials: Option<&'a Vec<Json>>,
}

fn snapshot_grid(data: &Json) -> mlua::Result<SnapshotGrid<'_>> {
    let vector = |key: &str| -> mlua::Result<[f64; 3]> {
        let values = data
            .get(key)
            .and_then(Json::as_array)
            .filter(|values| values.len() == 3)
            .ok_or_else(|| err("ray query requires three geometry components"))?;
        let mut output = [0.; 3];
        for i in 0..3 {
            output[i] = values[i]
                .as_f64()
                .ok_or_else(|| err("ray query geometry must be numeric"))?;
            if !output[i].is_finite() || output[i].abs() > f32::MAX as f64 {
                return Err(err("ray query geometry must fit finite Vector3"));
            }
        }
        Ok(output)
    };
    let origin = vector("origin")?;
    let cell_size = vector("cell_size")?;
    if cell_size.iter().any(|value| *value <= 0.) {
        return Err(err("voxel dimensions are invalid"));
    }
    let dimensions = data
        .get("dimensions")
        .and_then(Json::as_array)
        .filter(|values| values.len() == 3)
        .ok_or_else(|| err("voxel grid shape is invalid"))?;
    let mut shape = [0usize; 3];
    let mut count = 1usize;
    for i in 0..3 {
        shape[i] = dimensions[i]
            .as_u64()
            .filter(|value| *value > 0 && *value <= 1_000_000)
            .ok_or_else(|| err("voxel dimensions are invalid"))? as usize;
        count = count
            .checked_mul(shape[i])
            .filter(|value| *value <= 1_000_000)
            .ok_or_else(|| err("voxel count limit exceeded"))?;
    }
    let occupancy = data
        .get("occupancy")
        .and_then(Json::as_array)
        .filter(|values| values.len() == count)
        .ok_or_else(|| err("voxel occupancy length differs from dimensions"))?;
    let materials = data.get("materials").and_then(Json::as_array);
    if materials.is_some_and(|values| values.len() != count) {
        return Err(err("voxel material count differs from dimensions"));
    }
    Ok(SnapshotGrid { origin, cell_size, shape, occupancy, materials })
}

pub(super) fn terrain_snapshot_colliders(
    ctx: &WorldRef, id: &str, limit: usize,
    mut emit: impl FnMut([f64;3], [f64;3], i32, Option<FixedGeometry>),
) -> bool {
    let world = ctx.borrow();
    let Ok(data) = terrain_geometry(&world, id) else { return false };
    if data["kind"] == "triangle_mesh" {
        if skip_terrain_mesh(&data, true) { return true; }
        let Some(mesh) = FixedGeometry::from_terrain(ctx, id, &data) else { return false };
        let (min, max) = mesh.translated_bounds([0.;3]);
        let material = data.get("material").and_then(|v| material_value(v).ok())
            .and_then(|v| i32::try_from(v).ok()).unwrap_or(256);
        emit(min, max, material, Some(mesh));
        return true;
    }
    collect_terrain_grid(&data, limit, None, |mat| (mat != terrain_voxels::MATERIAL_WATER).then_some(mat),
        |min,max,mat| emit(min,max,mat,None))
}

// Prediction receives world vertices directly, or normalized vertices
// with a part pose and scale. Water and solid surfaces share this transform.
fn received_terrain_points(
    data: &Json, pose: Option<([f64;3],[f64;9],[f64;3])>,
) -> Option<Vec<[f64;3]>> {
    let vertices = data["vertices"].as_array().filter(|v| v.len() <= 65_536)?;
    let mut points = decode_mesh_points(vertices).ok()?;
    if data["local_scaled"] == true {
        let (origin,rotation,size) = pose?;
        for point in &mut points {
            let local = [0,1,2].map(|i| point[i]*size[i]);
            *point = [0,1,2].map(|i| origin[i]+(0..3).map(|j| rotation[3*i+j]*local[j]).sum::<f64>());
            if point.iter().any(|x| !x.is_finite() || x.abs()>f32::MAX as f64) { return None; }
        }
    }
    Some(points)
}

pub(crate) fn received_water_shell(
    data: &Json, pose: Option<([f64;3],[f64;9],[f64;3])>,
) -> Option<FixedGeometry> {
    let points = received_terrain_points(data, pose)?;
    FixedGeometry::from_received_points(points,data)
}

pub(crate) fn received_terrain_faces(
    data: &Json, pose: Option<([f64;3],[f64;9],[f64;3])>,
    mut emit: impl FnMut([[f64;3];3]) -> Option<()>,
) -> Option<()> {
    if skip_terrain_mesh(data,true) { return Some(()); }
    let triangles = data["triangles"].as_array().filter(|v| v.len() <= 131_072)?;
    let points = received_terrain_points(data, pose)?;
    // Opposite winding and cyclic permutations describe the same
    // double-sided walk surface. Avoid a hash allocation on small meshes.
    let mut seen = std::collections::HashSet::<[u32;3],foldhash::fast::RandomState>::default();
    for face in triangles {
        let ids = part_queries::checked_triangle(&points,face,[1.;3]).ok()?;
        if triangles.len() > 1024 {
            let mut key = ids.map(|i| i as u32);
            key.sort_unstable();
            if !seen.insert(key) { continue; }
        }
        emit(ids.map(|i| points[i]))?;
    }
    Some(())
}

// Preserve material lookup separately so alternating materials cannot
// exhaust the solid collider budget.
#[derive(Debug)]
pub(crate) struct FloorGrid {
    pub range: std::ops::Range<usize>,
    origin: [f64;3],
    pitch: [f64;3],
    shape: [usize;3],
    codes: Vec<u16>,
}

impl FloorGrid {
    pub(crate) fn read(data: &Json, range: std::ops::Range<usize>, window: Option<([f64;3],f64)>) -> Option<Self> {
        let g = snapshot_grid(data).ok()?;
        let ranges = walk_ranges(&g, window);
        let shape = ranges.each_ref().map(|axis| axis.len());
        if shape.contains(&0) { return None; }
        let origin = [0,1,2].map(|i| g.origin[i] + ranges[i].start as f64 * g.cell_size[i]);
        let code = |raw: &Json| material_value(raw).ok().and_then(|n| u16::try_from(n).ok());
        let common = data.get("material").and_then(code).unwrap_or(256);
        // Keep a single code until a second solid material actually occurs.
        // Empty and liquid cells never supply a floor contact.
        let mut codes = Vec::new();
        let mut first = None;
        if let Some(values) = g.materials {
            let [xs,ys,zs] = ranges;
            let count = shape.iter().product();
            for (x_offset,x) in xs.enumerate() {
                for (y_offset,y) in ys.clone().enumerate() {
                    let src = (x*g.shape[1]+y)*g.shape[2];
                    let dst = (x_offset*shape[1]+y_offset)*shape[2];
                    for (z_offset,z) in zs.clone().enumerate() {
                        if g.occupancy[src+z].as_bool() != Some(true) { continue; }
                        let mat = code(&values[src+z]).unwrap_or(common);
                        if matches!(i32::from(mat), terrain_voxels::MATERIAL_AIR | terrain_voxels::MATERIAL_WATER) {
                            continue;
                        }
                        let base = *first.get_or_insert(mat);
                        if mat != base {
                            if codes.is_empty() { codes.resize(count, base); }
                            codes[dst+z_offset] = mat;
                        }
                    }
                }
            }
        }
        if codes.is_empty() {
            let base = first.unwrap_or(common);
            if base == 256 { return None; }
            codes = vec![base];
        }
        Some(Self { range, origin, pitch:g.cell_size, shape, codes })
    }

    pub(crate) fn at(&self, point: [f64;3], lo: [f64;3], hi: [f64;3]) -> u16 {
        if self.codes.len() == 1 { return self.codes[0]; }
        let [x,y,z] = [0,1,2].map(|i| {
            // An inclusive edge hit must stay inside the supporting run.
            // Use its top cell even if the controller snapped to the face.
            let coord = |value: f64| (value-self.origin[i])/self.pitch[i];
            let last = coord(hi[i]).round()-1.;
            let index = if i == 1 { last } else {
                coord(point[i]).floor().max(coord(lo[i]).round()).min(last)
            };
            (index as usize).min(self.shape[i]-1)
        });
        self.codes[(x*self.shape[1]+y)*self.shape[2]+z]
    }
}

pub(crate) fn terrain_physics_grid(
    data: &Json, limit: usize, emit: impl FnMut([f64;3], [f64;3], i32),
) -> bool {
    collect_terrain_grid(data, limit, None, Some, emit)
}

pub(crate) fn terrain_walk_grid(
    data: &Json, limit: usize, window: Option<([f64;3],f64)>,
    emit: impl FnMut([f64;3], [f64;3], bool),
) -> bool {
    collect_terrain_grid(data, limit, window, |mat| Some(mat == terrain_voxels::MATERIAL_WATER), emit)
}

fn walk_ranges(grid: &SnapshotGrid<'_>, window: Option<([f64;3],f64)>) -> [std::ops::Range<usize>;3] {
    query_ranges(grid, window.map(|(p,r)| WorldAabb {
        low:p.map(|x| x-r), high:p.map(|x| x+r),
    }))
}

fn collect_terrain_grid<T: Copy + Ord>(
    data: &Json, limit: usize, window: Option<([f64;3],f64)>,
    group: impl Fn(i32) -> Option<T>, emit: impl FnMut([f64;3], [f64;3], T),
) -> bool {
    if data["kind"] != "voxel_grid" { return false; }
    let Ok(grid) = snapshot_grid(data) else { return false };
    let ranges = walk_ranges(&grid, window);
    let SnapshotGrid { origin, cell_size, shape, occupancy, materials } = grid;
    let common = data.get("material").and_then(|v| material_value(v).ok()).unwrap_or(256);
    super::terrain_runs::collect_grid(ranges, origin, cell_size,
        |x,y,z| {
            let i = (x*shape[1]+y)*shape[2]+z;
            if occupancy[i].as_bool() != Some(true) { return None; }
            let mat = materials.and_then(|v|material_value(&v[i]).ok()).unwrap_or(common);
            let mat = i32::try_from(mat).unwrap_or(256);
            if mat == terrain_voxels::MATERIAL_AIR { None } else { group(mat) }
        }, limit, emit).is_some()
}

// Closed bounds: a cast exactly on a grid plane can touch either neighbor.
fn query_ranges(g: &SnapshotGrid<'_>, bounds: Option<WorldAabb>) -> [std::ops::Range<usize>; 3] {
    let shape = g.shape;
    std::array::from_fn(|i| {
        let Some(b) = bounds else { return 0..shape[i] };
        let index = |v: f64| (v - g.origin[i]) / g.cell_size[i];
        let first = (index(b.low[i]).ceil() - 1.) as usize;
        let end = (index(b.high[i]).floor() + 1.) as usize;
        first.min(shape[i])..end.min(shape[i])
    })
}

fn ray_indices(g: &SnapshotGrid<'_>, o: [f64;3], d: [f64;3], limit: f64)
    -> impl Iterator<Item=(f64,usize)>
{
    sweep_indices(g, o, d, limit, [0.; 3], WorldAabb::from_ray(o,d,limit))
}

// Walk the fastest grid axis. Expand slab entry/exit by the moving
// body's radius along that axis, then expand the two transverse spans.
// Each cell belongs to one slab even if it spans many travel intervals.
fn sweep_indices(g: &SnapshotGrid<'_>, o: [f64;3], d: [f64;3], limit: f64,
    extent: [f64;3], bounds: WorldAabb) -> impl Iterator<Item=(f64,usize)>
{
    let ranges = query_ranges(g, Some(bounds));
    let shape = g.shape;
    let base = g.origin;
    let pitch = g.cell_size;
    let speed = |i:usize| d[i].abs()/pitch[i];
    let a = (0..3).max_by(|&i,&j| speed(i).total_cmp(&speed(j))).unwrap();
    let b = (a+1)%3;
    let c = (a+2)%3;
    let strides = [shape[1]*shape[2],shape[2],1];
    let count = if ranges.iter().any(|r|r.is_empty()) || d[a]==0. {0} else {ranges[a].len()};
    (0..count).flat_map(move |step| {
        let k = if d[a]>0. {ranges[a].start+step} else {ranges[a].end-1-step};
        let plane = |n:usize| (base[a]+pitch[a]*n as f64-o[a])/d[a];
        let (p,q) = (plane(k),plane(k+1));
        let pad = extent[a] / d[a].abs();
        let enter = (p.min(q) - pad).max(0.);
        let exit = (p.max(q) + pad).min(limit);
        let span = |i:usize| {
            let cell = |t:f64| (d[i].mul_add(t,o[i])-base[i])/pitch[i];
            let (u,v) = (cell(enter),cell(exit));
            let radius = extent[i] / pitch[i] + 1e-9;
            let first = ((u.min(v)-radius).ceil()-1.) as usize;
            let end = ((u.max(v)+radius).floor()+1.) as usize;
            first.max(ranges[i].start)..end.min(ranges[i].end)
        };
        let cs = span(c);
        span(b).flat_map(move |j| {
            let row = k*strides[a]+j*strides[b];
            cs.clone().map(move |l| (enter,row+l*strides[c]))
        })
    })
}

fn query_indices(g: &SnapshotGrid<'_>, bounds: Option<WorldAabb>, work: &mut usize)
    -> mlua::Result<impl Iterator<Item = usize>>
{
    let shape = g.shape;
    let [xs,ys,zs] = query_ranges(g,bounds);
    let count = xs.len() * ys.len() * zs.len();
    *work = work.saturating_add(count);
    if *work > 1_000_000 {
        return Err(err("ray query geometry work limit exceeded"));
    }
    let rows = if count == 0 { 0..0 } else { xs };
    Ok(rows.flat_map(move |x| {
        let zs = zs.clone();
        ys.clone().flat_map(move |y| {
            let start = (x * shape[1] + y) * shape[2];
            zs.clone().map(move |z| start + z)
        })
    }))
}

fn voxel_grid_cells<'a>(
    data: &'a Json,
    ignore_water: bool,
    bounds: Option<WorldAabb>,
    work: &mut usize,
) -> mlua::Result<impl Iterator<Item = mlua::Result<([f64; 3], [f64; 3], Option<i64>)>> + 'a> {
    let grid = snapshot_grid(data)?;
    let indices = query_indices(&grid, bounds, work)?;
    let cell = voxel_reader(grid, data.get("material"), ignore_water);
    Ok(indices.filter_map(cell))
}

fn voxel_reader<'a>(grid: SnapshotGrid<'a>, common: Option<&'a Json>, ignore_water: bool)
    -> impl Fn(usize) -> Option<mlua::Result<([f64;3], [f64;3], Option<i64>)>> + 'a
{
    let SnapshotGrid { origin, cell_size, shape, occupancy, materials } = grid;
    let half = cell_size.map(|v| v * 0.5);
    move |index| {
        match occupancy[index].as_bool() {
            Some(false) => return None,
            None => return Some(Err(err("voxel occupancy must be boolean"))),
            Some(true) => {}
        }
        let raw = materials.and_then(|values| values.get(index)).or(common);
        let material = match raw.map(material_value).transpose() {
            Err(e) => return Some(Err(e)),
            Ok(None) if ignore_water => return Some(Err(err("terrain material data is unavailable for IgnoreWater"))),
            Ok(Some(1792)) => return None,
            Ok(Some(2048)) if ignore_water => return None,
            Ok(m) => m,
        };
        let xyz = [index / (shape[1] * shape[2]), (index / shape[2]) % shape[1], index % shape[2]];
        let center = std::array::from_fn(|i| origin[i] + cell_size[i] * (xyz[i] as f64 + 0.5));
        Some(Ok((center, half, material)))
    }
}
fn ray_box(
    origin: [f64; 3],
    direction: [f64; 3],
    frame: &CFrameValue,
    half: [f64; 3],
    limit: f64,
) -> Option<(f64, [f64; 3])> {
    let delta = [
        origin[0] - frame.position[0],
        origin[1] - frame.position[1],
        origin[2] - frame.position[2],
    ];
    let o = mul_t(frame.rotation, delta);
    let d = mul_t(frame.rotation, direction);
    let mut near = f64::NEG_INFINITY;
    let mut far = f64::INFINITY;
    let mut en = [0.; 3];
    let mut ex = [0.; 3];
    for i in 0..3 {
        if d[i] == 0. {
            if o[i] < -half[i] || o[i] > half[i] {
                return None;
            }
            continue;
        }
        let mut a = (-half[i] - o[i]) / d[i];
        let mut b = (half[i] - o[i]) / d[i];
        let mut na = [0.; 3];
        let mut nb = [0.; 3];
        na[i] = -1.;
        nb[i] = 1.;
        if a > b {
            std::mem::swap(&mut a, &mut b);
            std::mem::swap(&mut na, &mut nb)
        }
        if a > near {
            near = a;
            en = na
        }
        if b < far {
            far = b;
            ex = nb
        }
        if near > far && segment_distance(near, far).is_none() {
            return None;
        }
    }
    let (t, n) = if near >= 0. { (near, en) } else { (far, ex) };
    let t = segment_distance(t, limit)?;
    let world_n = [
        frame.rotation[0] * n[0] + frame.rotation[1] * n[1] + frame.rotation[2] * n[2],
        frame.rotation[3] * n[0] + frame.rotation[4] * n[1] + frame.rotation[5] * n[2],
        frame.rotation[6] * n[0] + frame.rotation[7] * n[1] + frame.rotation[8] * n[2],
    ];
    Some((t, world_n))
}
/// A part hit whose normal points along the ray is the far face of a part the
/// ray started inside. Roblox (checked) skips the part a ray starts in, so
/// workspace:Raycast must not report that exit face.
fn leaves_part(local_normal: [f64; 3], local_direction: [f64; 3]) -> bool {
    local_normal[0] * local_direction[0]
        + local_normal[1] * local_direction[1]
        + local_normal[2] * local_direction[2]
        > 0.
}
/// Physical radii for exact queries. Bounds-only APIs still use the full Size.
#[inline]
pub(super) fn collision_half(half: [f64; 3], shape: i64) -> [f64; 3] {
    match shape {
        0 => [half[0].min(half[1]).min(half[2]); 3],
        2 => {
            let r = half[1].min(half[2]);
            [half[0], r, r]
        }
        _ => half,
    }
}

// Intersect the open barrel and the two outward half-ellipsoids. Both
// roots matter when the ray starts inside or crosses a cap's hidden half.
pub(crate) fn ray_capsule(o: [f64; 3], d: [f64; 3], half: [f64; 3], limit: f64) -> Option<(f64, [f64; 3])> {
    let (cap, span) = part_mass_properties::capsule_dimensions(scale3(half, 2.));
    let radii = [half[0], cap, half[2]];
    if span == 0. {
        return ray_primitive(o, d, radii, 0, limit);
    }
    let mut best = None;
    let mut end = limit;
    for side in [0., -1., 1.] {
        let y = side * span;
        let mut p = [o[0] / radii[0], (o[1] - y) / cap, o[2] / radii[2]];
        let mut v = [d[0] / radii[0], d[1] / cap, d[2] / radii[2]];
        if side == 0. {
            p[1] = 0.;
            v[1] = 0.;
        }
        let a = dot3(v, v);
        let b = dot3(p, v);
        let offset = [
            p[1]*v[2] - p[2]*v[1],
            p[2]*v[0] - p[0]*v[2],
            p[0]*v[1] - p[1]*v[0],
        ];
        let disc = a - dot3(offset, offset);
        if a == 0. || disc < 0. { continue; }
        let root = disc.sqrt();
        for distance in [(-b - root) / a, (-b + root) / a] {
            let Some(t) = segment_distance(distance, end) else { continue };
            let height = o[1] + d[1] * t;
            if (side == 0. && height.abs() > span) || (side != 0. && side * height < span) {
                continue;
            }
            let n = std::array::from_fn(|i| (p[i] + v[i] * t) / radii[i]);
            let len = length3(n);
            if len > 0. {
                best = Some((t, scale3(n, 1. / len)));
                end = t;
                break;
            }
        }
    }
    best
}

pub(super) fn ray_primitive(
    o: [f64; 3],
    d: [f64; 3],
    half: [f64; 3],
    shape: i64,
    limit: f64,
) -> Option<(f64, [f64; 3])> {
    if shape == 5 {
        return ray_capsule(o, d, half, limit);
    }
    if shape == 1 {
        return ray_box(
            o,
            d,
            &CFrameValue::new([0.; 3], [1., 0., 0., 0., 1., 0., 0., 0., 1.]),
            half,
            limit,
        );
    }
    if shape == 0 || shape == 2 {
        let first = if shape == 2 { 1 } else { 0 };
        let mut p = [0.; 3];
        let mut v = [0.; 3];
        for i in first..3 {
            p[i] = o[i] / half[i];
            v[i] = d[i] / half[i];
        }
        let a = dot3(v, v);
        let b = dot3(p, v);
        let mut best: Option<(f64, [f64; 3])> = None;
        let mut add = |t: f64, n: [f64; 3]| {
            let Some(t) = segment_distance(t, limit) else { return };
            if best.as_ref().is_none_or(|(old, _)| t < *old) {
                let length = n[0].hypot(n[1]).hypot(n[2]);
                if length > 0. {
                    best = Some((t, [n[0] / length, n[1] / length, n[2] / length]))
                }
            }
        };
        // In scaled unit space, |p x v| measures the perpendicular
        // offset times speed, without subtracting two huge squares.
        let offset = [
            p[1] * v[2] - p[2] * v[1],
            p[2] * v[0] - p[0] * v[2],
            p[0] * v[1] - p[1] * v[0],
        ];
        let disc = a - dot3(offset, offset);
        if a > 0. && disc >= 0. {
            let root = disc.sqrt();
            for t in [(-b - root) / a, (-b + root) / a] {
                if shape != 2 || (o[0] + t * d[0]).abs() <= half[0] {
                    let mut n = [0.; 3];
                    for i in first..3 {
                        n[i] = (o[i] + t * d[i]) / (half[i] * half[i])
                    }
                    add(t, n)
                }
            }
        }
        if shape == 2 && d[0] != 0. {
            for sign in [-1., 1.] {
                let t = (sign * half[0] - o[0]) / d[0];
                let y = (o[1] + t * d[1]) / half[1];
                let z = (o[2] + t * d[2]) / half[2];
                if y * y + z * z <= 1. {
                    add(t, [sign, 0., 0.])
                }
            }
        }
        return best;
    }
    let mut planes = [([0.; 3], 0.); 8];
    planes[0] = ([1., 0., 0.], half[0]);
    planes[1] = ([-1., 0., 0.], half[0]);
    planes[2] = ([0., 1., 0.], half[1]);
    planes[3] = ([0., -1., 0.], half[1]);
    planes[4] = ([0., 0., 1.], half[2]);
    planes[5] = ([0., 0., -1.], half[2]);
    let plane_len = if shape == 3 {
        planes[6] = ([0., 1. / half[1], -1. / half[2]], 0.);
        7
    } else if shape == 4 {
        planes[6] = ([-1. / half[0], 1. / half[1], 0.], 0.);
        planes[7] = ([0., 1. / half[1], 1. / half[2]], 0.);
        8
    } else {
        return None;
    };
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let (mut near, mut far) = (f64::NEG_INFINITY, f64::INFINITY);
    let (mut entry, mut exit) = ([0.; 3], [0.; 3]);
    for &(n, e) in &planes[..plane_len] {
        let den = dot(n, d);
        let gap = e - dot(n, o);
        if den == 0. {
            if gap < 0. {
                return None;
            }
            continue;
        }
        let t = gap / den;
        if den < 0. {
            if t > near {
                near = t;
                entry = n
            }
        } else if t < far {
            far = t;
            exit = n
        }
        // At a shared edge the entering and leaving planes can round
        // the same crossing in opposite directions.
        if near > far && segment_distance(near, far).is_none() {
            return None;
        }
    }
    let (t, n) = if near >= 0. {
        (near, entry)
    } else {
        (far, exit)
    };
    let t = segment_distance(t, limit)?;
    let l = n[0].hypot(n[1]).hypot(n[2]);
    if l == 0. {
        None
    } else {
        Some((t, [n[0] / l, n[1] / l, n[2] / l]))
    }
}
pub(super) fn closest_primitive(point: [f64; 3], half: [f64; 3], shape: i64) -> mlua::Result<[f64; 3]> {
    if shape == 5 {
        let (cap, span) = part_mass_properties::capsule_dimensions(scale3(half, 2.));
        let center = [0., point[1].clamp(-span, span), 0.];
        let local = sub3(point, center);
        let nearest = closest_primitive(local, [half[0], cap, half[2]], 0)?;
        return Ok(if local == nearest { point } else { add3(nearest, center) });
    }
    if shape == 1 {
        return Ok([
            point[0].clamp(-half[0], half[0]),
            point[1].clamp(-half[1], half[1]),
            point[2].clamp(-half[2], half[2]),
        ]);
    }
    if shape == 0 || shape == 2 {
        let first = if shape == 2 { 1 } else { 0 };
        let mut out = point;
        if shape == 2 {
            out[0] = point[0].clamp(-half[0], half[0])
        }
        // Physical balls and cylinder cross-sections are round. Project
        // directly; only nonuniform helper inputs need the ellipse solver.
        let radius = half[first];
        if half[first..].iter().all(|&h| h == radius) {
            let length = point[first..].iter().fold(0.0_f64, |len, &x| len.hypot(x));
            if length > radius {
                let scale = radius / length;
                for x in &mut out[first..] {
                    *x *= scale;
                }
            }
            return Ok(out);
        }
        let norm = |lambda: f64| {
            let mut sum = 0.;
            for i in first..3 {
                let q = point[i] * half[i] / (half[i] * half[i] + lambda);
                sum += q * q
            }
            sum
        };
        if norm(0.) <= 1. {
            return Ok(out);
        }
        let mut low = 0.;
        let mut high: f64 = 0.;
        for i in first..3 {
            high = high.hypot(point[i] * half[i])
        }
        for _ in 0..256 {
            let mid = (low + high) * 0.5;
            if mid == low || mid == high {
                break;
            }
            if norm(mid) > 1. {
                low = mid
            } else {
                high = mid
            }
        }
        for i in first..3 {
            let sq = half[i] * half[i];
            out[i] = point[i] * sq / (sq + high)
        }
        return Ok(out);
    }
    if shape != 3 && shape != 4 {
        return Err(err("unknown primitive shape"));
    }
    let (normal, gap) = wedge_distance(point, half, shape);
    if gap <= 0. {
        return Ok(point);
    }
    Ok(sub3(point, scale3(normal, gap)))
}

/// Outward normal and signed distance in wedge-local coordinates.
pub(super) fn wedge_distance(point: [f64; 3], half: [f64; 3], shape: i64) -> ([f64; 3], f64) {
    let mut planes_buf = [([0.; 3], 0.); 8];
    planes_buf[0] = ([1., 0., 0.], half[0]);
    planes_buf[1] = ([-1., 0., 0.], half[0]);
    planes_buf[2] = ([0., 1., 0.], half[1]);
    planes_buf[3] = ([0., -1., 0.], half[1]);
    planes_buf[4] = ([0., 0., 1.], half[2]);
    planes_buf[5] = ([0., 0., -1.], half[2]);
    let plane_len = if shape == 3 {
        planes_buf[6] = ([0., 1. / half[1], -1. / half[2]], 0.);
        7
    } else {
        planes_buf[6] = ([-1. / half[0], 1. / half[1], 0.], 0.);
        planes_buf[7] = ([0., 1. / half[1], 1. / half[2]], 0.);
        8
    };
    let planes = &mut planes_buf[..plane_len];
    for (n, d) in &mut *planes {
        let l = n[0].hypot(n[1]).hypot(n[2]);
        for v in n {
            *v /= l
        }
        *d /= l
    }
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let inside = |p: [f64; 3]| planes.iter().all(|(n, d)| dot(*n, p) <= *d + 1e-12);
    let mut closest = ([0.; 3], f64::NEG_INFINITY);
    for &(n, d) in planes.iter() {
        let gap = dot(n, point) - d;
        if gap > closest.1 {
            closest = (n, gap);
        }
    }
    // A point projecting onto the nearest face needs no edge/vertex search.
    if closest.1 <= 1e-12 || inside(sub3(point, scale3(closest.0, closest.1))) {
        return closest;
    }
    let mut best = None;
    let mut best_d = f64::INFINITY;
    let mut admit = |p: [f64; 3]| {
        if inside(p) {
            let d =
                (p[0] - point[0]).powi(2) + (p[1] - point[1]).powi(2) + (p[2] - point[2]).powi(2);
            if d < best_d {
                best_d = d;
                best = Some(p)
            }
        }
    };
    for i in 0..planes.len() {
        let (a, da) = planes[i];
        let gap = dot(a, point) - da;
        let face = [
            point[0] - gap * a[0],
            point[1] - gap * a[1],
            point[2] - gap * a[2],
        ];
        admit(face);
        for j in i + 1..planes.len() {
            let (b, db) = planes[j];
            let line = [
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ];
            let len = dot(line, line);
            if len == 0. {
                continue;
            }
            let u = [
                b[1] * line[2] - b[2] * line[1],
                b[2] * line[0] - b[0] * line[2],
                b[0] * line[1] - b[1] * line[0],
            ];
            let v = [
                line[1] * a[2] - line[2] * a[1],
                line[2] * a[0] - line[0] * a[2],
                line[0] * a[1] - line[1] * a[0],
            ];
            let origin = [
                (da * u[0] + db * v[0]) / len,
                (da * u[1] + db * v[1]) / len,
                (da * u[2] + db * v[2]) / len,
            ];
            let along = dot(
                [
                    point[0] - origin[0],
                    point[1] - origin[1],
                    point[2] - origin[2],
                ],
                line,
            ) / len;
            let edge = [
                origin[0] + along * line[0],
                origin[1] + along * line[1],
                origin[2] + along * line[2],
            ];
            admit(edge);
            for k in j + 1..planes.len() {
                let (c, dc) = planes[k];
                let den = dot(c, line);
                if den == 0. {
                    continue;
                }
                let t = (dc - dot(c, origin)) / den;
                admit([
                    origin[0] + t * line[0],
                    origin[1] + t * line[1],
                    origin[2] + t * line[2],
                ])
            }
        }
    }
    let Some(projected) = best else { return closest; };
    let gap = best_d.sqrt();
    (scale3(sub3(point, projected), 1. / gap), gap)
}
#[derive(Clone, Copy)]
pub(super) struct WorldAabb {
    low: [f64; 3],
    high: [f64; 3],
}

impl WorldAabb {
    #[inline]
    fn from_ray(origin: [f64; 3], unit_dir: [f64; 3], limit: f64) -> Self {
        let end = [
            origin[0] + unit_dir[0] * limit,
            origin[1] + unit_dir[1] * limit,
            origin[2] + unit_dir[2] * limit,
        ];
        Self {
            low: [
                origin[0].min(end[0]),
                origin[1].min(end[1]),
                origin[2].min(end[2]),
            ],
            high: [
                origin[0].max(end[0]),
                origin[1].max(end[1]),
                origin[2].max(end[2]),
            ],
        }
    }

    #[inline]
    fn overlaps_center_extents(self, pos: [f64; 3], ext: [f64; 3]) -> bool {
        pos[0] + ext[0] >= self.low[0]
            && pos[0] - ext[0] <= self.high[0]
            && pos[1] + ext[1] >= self.low[1]
            && pos[1] - ext[1] <= self.high[1]
            && pos[2] + ext[2] >= self.low[2]
            && pos[2] - ext[2] <= self.high[2]
    }
}

#[inline]
fn obb_world_extents(rot: &[f64; 9], half: [f64; 3], is_identity: bool) -> [f64; 3] {
    if is_identity {
        return half;
    }
    [
        rot[0].abs() * half[0] + rot[1].abs() * half[1] + rot[2].abs() * half[2],
        rot[3].abs() * half[0] + rot[4].abs() * half[1] + rot[5].abs() * half[2],
        rot[6].abs() * half[0] + rot[7].abs() * half[1] + rot[8].abs() * half[2],
    ]
}

#[inline]
fn ray_overlaps_center_extents(
    origin: [f64; 3],
    unit_dir: [f64; 3],
    inv_dir: [f64; 3],
    pos: [f64; 3],
    ext: [f64; 3],
    limit: f64,
) -> bool {
    const PAD: f64 = 1e-7;
    let mut t_min = 0.0f64;
    let mut t_max = limit + PAD;
    for i in 0..3 {
        let lo = pos[i] - ext[i] - PAD;
        let hi = pos[i] + ext[i] + PAD;
        if unit_dir[i] == 0.0 {
            if origin[i] < lo || origin[i] > hi {
                return false;
            }
        } else {
            let t1 = (lo - origin[i]) * inv_dir[i];
            let t2 = (hi - origin[i]) * inv_dir[i];
            t_min = t_min.max(t1.min(t2));
            t_max = t_max.min(t1.max(t2));
            if t_min > t_max {
                return false;
            }
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PartClass {
    NotPart,
    Terrain,
    Primitive(i64),
    Part,
    TriangleMesh,
}

#[inline]
fn part_class_info(class_name: &str) -> PartClass {
    match class_name {
        class if crate::collision_world::ShapeKind::has_shape(class) => PartClass::Part,
        "WedgePart" => PartClass::Primitive(3),
        "CornerWedgePart" => PartClass::Primitive(4),
        "VehicleSeat" | "TrussPart" => PartClass::Primitive(1),
        "MeshPart" | "UnionOperation" | "PartOperation" | "NegateOperation"
        | "IntersectOperation" | "TriangleMeshPart" => PartClass::TriangleMesh,
        "Terrain" => PartClass::Terrain,
        "Model" | "Folder" | "Attachment" | "WeldConstraint" | "Weld" | "Motor6D" | "Motor"
        | "Snap" | "ManualWeld" | "Script" | "LocalScript" | "ModuleScript" | "Humanoid"
        | "Player" | "Camera" | "Frame" | "TextLabel" | "TextButton" | "TextBox"
        | "ImageLabel" | "ImageButton" | "ScrollingFrame" | "UIStroke" | "UICorner"
        | "UIListLayout" | "UIPadding" | "UIScale" | "UIGradient" | "UIAspectRatioConstraint"
        | "ScreenGui" | "BillboardGui" | "SurfaceGui" | "Decal" | "Texture" | "Sound"
        | "ParticleEmitter" | "Beam" | "Trail" | "PointLight" | "SpotLight" | "SurfaceLight"
        | "Animation" | "Animator" | "AnimationTrack" | "BoolValue" | "NumberValue"
        | "IntValue" | "StringValue" | "ObjectValue" | "Vector3Value" | "CFrameValue"
        | "Color3Value" | "BrickColorValue" | "RayValue" | "RemoteEvent" | "RemoteFunction"
        | "BindableEvent" | "BindableFunction" | "Accessory" | "Tool" | "Shirt" | "Pants"
        | "BodyColors" | "SpecialMesh" | "BlockMesh" | "CylinderMesh" | "SurfaceAppearance"
        | "Highlight" | "ProximityPrompt" | "ClickDetector" | "Configuration" | "DataModel"
        | "Workspace" | "WorldModel" | "ReplicatedStorage" | "Players" | "StarterGui" => {
            PartClass::NotPart
        }
        _ => {
            let chain = world::class_chain(class_name);
            if chain.iter().any(|c| c == "Terrain") {
                PartClass::Terrain
            } else if chain.iter().any(|c| c == "TriangleMeshPart") {
                PartClass::TriangleMesh
            } else if chain.iter().any(|c| c == "Part") {
                PartClass::Part
            } else if chain.iter().any(|c| c == "BasePart") {
                PartClass::Primitive(1)
            } else {
                PartClass::NotPart
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShapeMode {
    Ignore,
    Lenient,
    Strict,
}

#[derive(Clone, Copy)]
pub(super) struct PartPose {
    pos: [f64; 3],
    rot: [f64; 9],
    is_identity: bool,
    size: [f64; 3],
    ext: [f64; 3],
    shape: i64,
}

impl PartPose {
    #[inline]
    fn cframe(&self) -> CFrameValue {
        CFrameValue::new(self.pos, self.rot)
    }

    #[inline]
    fn half(&self) -> [f64; 3] {
        [self.size[0] * 0.5, self.size[1] * 0.5, self.size[2] * 0.5]
    }
}

pub(super) enum FastCull {
    Culled,
    Candidate(PartPose),
    Fallback,
}

/// Raycasts used to read every part's size and frame out of its record on
/// every ray (games cast hundreds a second: camera occlusion, ground checks).
/// This keeps each live part's ray-independent broad-phase data and refreshes
/// only the parts the node map reports as changed since the last ray.
///
/// Memory: one compact row per part (~110 bytes, plus 80 for a rotation that
/// is not exactly the identity). The index holds row numbers hashed by the
/// row's own id, so ids are stored once; class names are read from the node
/// map when a ray needs them.
#[derive(Default)]
pub(crate) struct RayCache {
    ready: bool,
    epoch: u64,
    groups: Option<Box<WorkspaceGroups>>,
    hasher: foldhash::fast::RandomState,
    index: hashbrown::HashTable<u32>,
    parts: Vec<CachedPart>,
    window: Option<Box<RayWindow>>,
}

// Consecutive camera, ground and pointer rays often occupy one small
// region. Retain row numbers in original order, not hits or filters. The
// backing table may swap rows on removal; mirror the swap in the window.
#[derive(Default)]
struct RayWindow {
    region: Option<WorldAabb>,
    populated: bool,
    strict: bool,
    rows: Vec<u32>,
}

impl RayWindow {
    const MIN_PARTS: usize = 512;
    const MAX_ROWS: usize = 512;

    fn includes(&self, part: &CachedPart) -> bool {
        Self::includes_in(part, self.region.unwrap(), self.strict)
    }

    fn includes_in(part: &CachedPart, region: WorldAabb, strict: bool) -> bool {
        // Non-default groups can require a slow-path check before culling.
        part.flags & (PREP_POSE | PREP_DEFAULT_GROUP) != (PREP_POSE | PREP_DEFAULT_GROUP)
            || (strict && (part.strict_shape < 0 || part.part_class() == PartClass::TriangleMesh
                || part.pos.iter().any(|v| v.abs() > f32::MAX as f64)))
            || region.overlaps_center_extents(part.pos, part.ext)
    }

    fn can_patch(&mut self, old_len: usize) -> bool {
        if !self.populated || self.region.is_none() { return false; }
        // Check the pre-edit limit: even appending a distant part can
        // raise the cap and make a formerly truncated list look complete.
        if self.rows.len() >= Self::MAX_ROWS.min(old_len / 2) {
            self.region = None;
            return false;
        }
        true
    }

    fn swap_remove(&mut self, old_len: usize, index: usize) {
        if !self.can_patch(old_len) { return; }
        let last = (old_len - 1) as u32;
        let included = self.rows.last() == Some(&last);
        if included { self.rows.pop(); }
        if index as u32 != last {
            self.set_membership(index as u32, included);
        }
    }

    fn set_membership(&mut self, row: u32, included: bool) {
        match (included, self.rows.binary_search(&row)) {
            (true, Err(at)) => self.rows.insert(at, row),
            (false, Ok(at)) => { self.rows.remove(at); }
            _ => {}
        }
    }

    fn select(&mut self, parts: &[CachedPart], query: WorldAabb, strict: bool) -> bool {
        if !self.region.is_some_and(|b| (0..3).all(|i| {
            b.low[i] <= query.low[i] && query.high[i] <= b.high[i]
        })) {
            // Don't pay for a second broad-phase walk on isolated rays.
            self.region = Some(WorldAabb {
                low: query.low.map(|v| v - 64.),
                high: query.high.map(|v| v + 64.),
            });
            self.populated = false;
            return false;
        }
        // Strict casts must still inspect distant malformed shapes and
        // meshes. A strict window is safe for rays, not vice versa.
        if !self.populated || (strict && !self.strict) {
            self.populated = true;
            self.strict = strict;
            self.rows.clear();
            let limit = Self::MAX_ROWS.min(parts.len() / 2);
            let wide = self.region.unwrap();
            let mut narrowed = false;
            for (row, part) in parts.iter().enumerate() {
                if self.includes(part) {
                    self.rows.push(row as u32);
                    if self.rows.len() == limit {
                        // Crowding in the padding alone shouldn't force full scans.
                        // Stay inside the old bounds so no earlier row needs revisiting.
                        if !narrowed {
                            let tight = WorldAabb {
                                low: std::array::from_fn(|i| wide.low[i].max(query.low[i] - 8.)),
                                high: std::array::from_fn(|i| wide.high[i].min(query.high[i] + 8.)),
                            };
                            self.rows.retain(|&r| Self::includes_in(&parts[r as usize], tight, strict));
                            self.region = Some(tight);
                            narrowed = true;
                        }
                        if self.rows.len() == limit {
                            // Keep the wider fallback area to avoid rebuilding on jitter.
                            self.region = Some(wide);
                            break;
                        }
                    }
                }
            }
        }
        self.rows.len() < Self::MAX_ROWS.min(parts.len() / 2)
    }
}

struct CachedPart {
    id: Box<str>,
    pos: [f64; 3],
    ext: [f64; 3],
    size: [f64; 3],
    /// None when the rotation is exactly the identity, bit for bit.
    rot: Option<Box<[f64; 9]>>,
    shape: i64,
    /// The shape `ShapeMode::Strict` reads (0..=5), or -1 when it reads none.
    strict_shape: i8,
    class: u8,
    flags: u8,
    // Fits in row padding. Only fallback candidates populate it.
    geometry_ready: std::cell::OnceCell<bool>,
}

/// The row has a pose (otherwise it always takes the exact, slow path).
const PREP_POSE: u8 = 1;
const PREP_IDENTITY: u8 = 2;
const PREP_HAS_SHAPE: u8 = 4;
const PREP_DEFAULT_GROUP: u8 = 8;
// Stubs and materialized mesh parts use different group/shape readers.
// Recheck shape on the first write that turns a stub into an overlay.
const PREP_LOCAL: u8 = 16;
// Only local, non-projected parts whose CanCollide is not false. Like
// group and shape, this cannot change in a pose-only update.
const PREP_SOLID: u8 = 32;

const CLASS_TERRAIN: u8 = 0;
const CLASS_PART: u8 = 1;
const CLASS_TRIANGLE_MESH: u8 = 2;
const CLASS_NOT_PART: u8 = 3;
/// `PartClass::Primitive(kind)` is stored as `CLASS_PRIMITIVE + kind`.
const CLASS_PRIMITIVE: u8 = 8;

fn encode_part_class(class: PartClass) -> u8 {
    match class {
        PartClass::Terrain => CLASS_TERRAIN,
        PartClass::Part => CLASS_PART,
        PartClass::TriangleMesh => CLASS_TRIANGLE_MESH,
        PartClass::NotPart => CLASS_NOT_PART,
        // `part_class_info` only makes kinds 1, 3 and 4.
        PartClass::Primitive(kind) => CLASS_PRIMITIVE + u8::try_from(kind).expect("primitive kind"),
    }
}

fn decode_part_class(code: u8) -> PartClass {
    match code {
        CLASS_TERRAIN => PartClass::Terrain,
        CLASS_PART => PartClass::Part,
        CLASS_TRIANGLE_MESH => PartClass::TriangleMesh,
        CLASS_NOT_PART => PartClass::NotPart,
        kind => PartClass::Primitive(i64::from(kind - CLASS_PRIMITIVE)),
    }
}

impl CachedPart {
    fn prepared(id: &str, class: PartClass, prep: RayPrep) -> Self {
        let mut part = Self {
            id: id.into(), pos: [0.; 3], ext: [0.; 3], size: [0.; 3],
            rot: None, shape: 0, strict_shape: -1, class: 0, flags: 0,
            geometry_ready: Default::default(),
        };
        part.store(class, prep);
        part
    }

    #[inline]
    fn part_class(&self) -> PartClass {
        decode_part_class(self.class)
    }

    #[inline]
    fn rotation(&self) -> [f64; 9] {
        self.rot.as_deref().copied().unwrap_or(IDENTITY_ROT)
    }

    /// Write `prep` into this row, reusing its rotation box.
    fn store(&mut self, class: PartClass, prep: RayPrep) {
        self.geometry_ready.take();
        self.class = encode_part_class(class);
        match prep {
            RayPrep::Fallback => {
                self.flags = 0;
                self.rot = None;
            }
            RayPrep::Pose { pos, rot, is_identity, size, ext, shape, strict_shape, default_group, local, solid } => {
                self.size = size;
                self.shape = shape.unwrap_or(0);
                self.strict_shape = strict_shape.and_then(|n| i8::try_from(n).ok()).unwrap_or(-1);
                self.flags = PREP_POSE
                    | if local { PREP_LOCAL } else { 0 }
                    | if solid { PREP_SOLID } else { 0 }
                    | if shape.is_some() { PREP_HAS_SHAPE } else { 0 }
                    | if default_group { PREP_DEFAULT_GROUP } else { 0 };
                self.store_pose(pos, rot, is_identity, ext);
            }
        }
    }

    fn store_pose(&mut self, pos: [f64; 3], rot: [f64; 9], is_identity: bool, ext: [f64; 3]) {
        self.pos = pos;
        self.ext = ext;
        self.flags = (self.flags & !PREP_IDENTITY) | if is_identity { PREP_IDENTITY } else { 0 };
        if rot.map(f64::to_bits) == IDENTITY_ROT.map(f64::to_bits) {
            self.rot = None;
        } else if let Some(stored) = self.rot.as_deref_mut() {
            *stored = rot;
        } else {
            self.rot = Some(Box::new(rot));
        }
    }

    /// A committed local pose cannot change the part's size, collision
    /// geometry, group or shape. Missing or invalid poses take the full path.
    fn move_to_local_pose(&mut self, w: &world::World) -> bool {
        if self.flags & PREP_LOCAL == 0 {
            return false;
        }
        let Some((pos, rot)) = world::local_fields(w, &self.id).and_then(|f| f.packed_frame()) else {
            return false;
        };
        let Ok(is_identity) = validate_rotation(&rot) else { return false };
        let ext = obb_world_extents(&rot, self.size.map(|s| s * 0.5), is_identity);
        self.store_pose(pos, rot, is_identity, ext);
        true
    }

    /// A pose write (a received motion or joint pose) cannot change a part's
    /// size, shape, group or collision geometry either: re-read only its
    /// pose. Anything unexpected takes the full path.
    fn move_to_received_pose(&mut self, w: &world::World) -> bool {
        let local = w.nodes.is_materialized(&self.id);
        if self.flags & PREP_POSE == 0 || (self.flags & PREP_LOCAL != 0) != local {
            return false;
        }
        let Some(class_name) = w.nodes.live_class_name(&self.id) else { return false };
        // The same readers as prepare_bounds, without the shape, group and
        // collision reads a pose cannot change.
        let parsed = if !local {
            w.nodes.projected(&self.id).and_then(|proj| {
                let server_owned = w.nodes.server_owned(&self.id).unwrap_or(true);
                read_projected_size_and_frame(w, proj, class_name, server_owned)
            })
        } else if w.nodes.projected(&self.id).is_none() {
            w.nodes.peek(&self.id).and_then(|node| read_node_size_and_frame(w, node, class_name))
        } else {
            w.nodes.with_node(&self.id, |node| read_node_size_and_frame(w, node, class_name)).flatten()
        };
        let Some((size, pos, rot, is_identity)) = spatial_pose(w, &self.id, parsed) else { return false };
        if size.map(f64::to_bits) != self.size.map(f64::to_bits) {
            return false;
        }
        let ext = obb_world_extents(&rot, size.map(|s| s * 0.5), is_identity);
        self.store_pose(pos, rot, is_identity, ext);
        true
    }
}

#[derive(Clone, Copy)]
enum RayPrep {
    /// Needs the exact (slow) path: terrain, meshes with collision geometry,
    /// or a pose that couldn't be read.
    Fallback,
    Pose {
        pos: [f64; 3],
        rot: [f64; 9],
        is_identity: bool,
        size: [f64; 3],
        ext: [f64; 3],
        shape: Option<i64>,
        strict_shape: Option<i64>,
        default_group: bool,
        local: bool,
        solid: bool,
    },
}

impl RayCache {
    // Camera, path and contact queries ignore ray collision groups and CanQuery. Share only
    // the conservative bounds and keep unprepared meshes and terrain.
    pub(super) fn spatial_rows(
        world: &world::World, low: [f64; 3], high: [f64; 3],
    ) -> (std::cell::Ref<'_, Self>, bool) {
        Self::refresh(world);
        let windowed = Self::select_window(world, WorldAabb { low, high }, false);
        (world.ray_cache.borrow(), windowed)
    }

    pub(super) fn spatial_candidates(
        &self, windowed: bool, low: [f64; 3], high: [f64; 3],
    ) -> impl Iterator<Item = &str> {
        self.blast_candidates(windowed, WorldAabb { low, high }).map(|row| row.id.as_ref())
    }

    /// The parts in a box, from the broad phase's own rows (centre, size,
    /// rotation; no property reads), for the app's map (live_world.rs). A row
    /// without a prepared pose (a detailed mesh, an incomplete part) comes as
    /// `None` for the caller to read itself. `visit` answers false to stop.
    pub(super) fn part_boxes(world: &world::World, low: [f64; 3], high: [f64; 3],
        mut visit: impl FnMut(&str, Option<([f64; 3], [f64; 3], [f64; 9])>) -> bool) {
        let (cache, windowed) = Self::spatial_rows(world, low, high);
        for row in cache.blast_candidates(windowed, WorldAabb { low, high }) {
            if row.class == CLASS_TERRAIN {
                continue;
            }
            let pose = (row.flags & PREP_POSE != 0)
                .then(|| (row.pos, row.size, row.rot.as_deref().copied().unwrap_or(IDENTITY_ROT)));
            if !visit(&row.id, pose) {
                break;
            }
        }
    }

    /// Borrow the engine's existing broad phase for repeated navigation
    /// queries. Rows without a reliable box (terrain, detailed meshes and
    /// incomplete parts) stay in the candidate list for full validation.
    pub(super) fn navigation_rows(world: &world::World) -> std::cell::Ref<'_, Self> {
        Self::refresh(world);
        world.ray_cache.borrow()
    }

    /// Conservative bounds only: touch listeners need not be queryable
    /// or collidable. Missing or unprepared poses require a full check.
    pub(super) fn may_touch_bounds(&self, id: &str, low: [f64; 3], high: [f64; 3]) -> bool {
        let Some(index) = self.find(id) else { return true };
        let part = &self.parts[index];
        part.flags & PREP_POSE == 0 ||
            (WorldAabb { low, high }).overlaps_center_extents(part.pos, part.ext)
    }

    fn blast_candidates(&self, windowed: bool, bounds: WorldAabb) -> impl Iterator<Item = &CachedPart> {
        // Include non-queryable parts and preserve the fallback for meshes.
        self.candidates(windowed).filter(move |row| {
            row.flags & PREP_POSE == 0 || bounds.overlaps_center_extents(row.pos, row.ext)
        })
    }

    // Keep the cursor in full-cache coordinates: a second batch can
    // acquire a window even if the first batch used the full list.
    pub(super) fn spatial_from(
        &self, windowed: bool, start: usize, low: [f64; 3], high: [f64; 3],
    ) -> impl Iterator<Item = (usize, &str)> {
        let bounds = WorldAabb { low, high };
        let rows = windowed.then(|| self.window.as_ref().unwrap().rows.as_slice());
        let first = rows.map_or(start, |r| r.partition_point(|&i| (i as usize) < start));
        (first..rows.map_or(self.parts.len(), |r| r.len())).filter_map(move |offset| {
            let index = rows.map_or(offset, |r| r[offset] as usize);
            let part = &self.parts[index];
            (part.flags & PREP_POSE == 0 || bounds.overlaps_center_extents(part.pos, part.ext))
                .then_some((index,part.id.as_ref()))
        })
    }

    fn prep(world: &world::World, id: &str) -> Option<(PartClass, RayPrep)> {
        Self::prepare_bounds(world, id, false)
    }

    fn prepare_bounds(world: &world::World, id: &str, include_mesh: bool) -> Option<(PartClass, RayPrep)> {
        let class_name = world.nodes.live_class_name(id)?;
        let part_class = part_class_info(class_name);
        let fallback = Some((part_class, RayPrep::Fallback));
        match part_class {
            PartClass::NotPart => return None,
            PartClass::Terrain => return fallback,
            // Rays use the mesh's box unless it has real collision geometry.
            PartClass::TriangleMesh if !include_mesh && has_collision_geometry_fast(world, id) => return fallback,
            _ => {}
        }
        let local = world.nodes.is_materialized(id);
        let mut solid = false;
        let mut default_group = false;
        let parsed = if !local {
            default_group = part_has_default_group_fast(world, id);
            world.nodes.projected(id).and_then(|proj| {
                let server_owned = world.nodes.server_owned(id).unwrap_or(true);
                read_projected_size_and_frame(world, proj, class_name, server_owned)
            })
        } else if world.nodes.projected(id).is_none() {
            world.nodes.peek(id).and_then(|node| {
                default_group = node_has_default_group(node);
                solid = node.local_overrides.get("CanCollide")
                    .or_else(|| node.properties.get("CanCollide"))
                    .and_then(Json::as_bool) != Some(false)
                    && node.local_overrides.get("__AvatarCollider") != Some(&Json::Bool(true));
                read_node_size_and_frame(world, node, class_name)
            })
        } else {
            world.nodes.with_node(id, |node| read_node_size_and_frame(world, node, class_name)).flatten()
        };
        let Some((size, pos, rot, is_identity)) = spatial_pose(world, id, parsed) else {
            return fallback;
        };
        let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
        let ext = obb_world_extents(&rot, half, is_identity);
        Some((
            part_class,
            RayPrep::Pose {
                pos,
                rot,
                is_identity,
                size,
                ext,
                shape: read_part_shape_fast(world, id, part_class, ShapeMode::Lenient),
                strict_shape: read_part_shape_fast(world, id, part_class, ShapeMode::Strict),
                default_group,
                local,
                solid,
            },
        ))
    }

    fn find(&self, id: &str) -> Option<usize> {
        let parts = &self.parts;
        self.index
            .find(self.hasher.hash_one(id), |&i| &*parts[i as usize].id == id)
            .map(|&i| i as usize)
    }

    fn update_window(&mut self, index: usize) {
        if let Some(window) = self.window.as_deref_mut() {
            if window.can_patch(self.parts.len()) {
                window.set_membership(index as u32, window.includes(&self.parts[index]));
            }
        }
    }

    fn set(&mut self, world: &world::World, id: &str) {
        match (Self::prep(world, id), self.find(id)) {
            (Some((part_class, prep)), Some(i)) => {
                self.parts[i].store(part_class, prep);
                self.update_window(i);
            }
            (Some((part_class, prep)), None) => {
                let Ok(row) = u32::try_from(self.parts.len()) else { return };
                let part = CachedPart::prepared(id, part_class, prep);
                if let Some(window) = self.window.as_deref_mut() {
                    if window.can_patch(self.parts.len()) && window.includes(&part) {
                        window.rows.push(row);
                    }
                }
                self.parts.push(part);
                let (parts, hasher) = (&self.parts, &self.hasher);
                self.index.insert_unique(hasher.hash_one(id), row, |&i| hasher.hash_one(&*parts[i as usize].id));
            }
            (None, Some(i)) => {
                if let Some(window) = self.window.as_deref_mut() {
                    window.swap_remove(self.parts.len(), i);
                }
                let hasher = &self.hasher;
                if let Ok(entry) = self.index.find_entry(hasher.hash_one(id), |&row| row as usize == i) {
                    entry.remove();
                }
                self.parts.swap_remove(i);
                if let Some(moved) = self.parts.get(i) {
                    let from = self.parts.len() as u32;
                    if let Some(row) = self.index.find_mut(hasher.hash_one(&*moved.id), |&row| row == from) {
                        *row = i as u32;
                    }
                }
            }
            (None, None) => {}
        }
    }

    /// Bring the cache up to date with the world.
    fn refresh(world: &world::World) {
        let mut cache = world.ray_cache.borrow_mut();
        let epoch = world.nodes.epoch();
        if cache.ready && cache.epoch == epoch {
            return;
        }
        match world.nodes.take_changes() {
            Some(changed) if cache.ready => {
                // Each id once, read as it is now: a general edit anywhere in
                // the log outranks its poses. Animated parts are posed every
                // frame, many times between two raycasts.
                let mut general = std::collections::HashMap::<&str, bool, foldhash::fast::RandomState>::default();
                let mut order = Vec::new();
                for (id, pose) in changed.iter() {
                    match general.entry(id) {
                        std::collections::hash_map::Entry::Occupied(mut seen) => *seen.get_mut() |= !pose,
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(!pose);
                            order.push(id);
                        }
                    }
                }
                for id in order {
                    if !general[id] {
                        // The cache contains every part, including those
                        // with fallback geometry. Pose-only changes cannot
                        // turn a joint or attachment into a part.
                        let Some(i) = cache.find(id) else { continue };
                        let row = &mut cache.parts[i];
                        if row.move_to_local_pose(world) || row.move_to_received_pose(world) {
                            cache.update_window(i);
                            continue;
                        }
                    }
                    cache.set(world, id);
                }
            }
            _ => {
                cache.window = None;
                cache.index.clear();
                cache.parts.clear();
                for id in world.nodes.ids() {
                    cache.set(world, id);
                }
                cache.parts.shrink_to_fit();
                let mut index = std::mem::take(&mut cache.index);
                let (parts, hasher) = (&cache.parts, &cache.hasher);
                index.shrink_to_fit(|&i| hasher.hash_one(&*parts[i as usize].id));
                cache.index = index;
            }
        }
        cache.ready = true;
        cache.epoch = epoch;
        if cache.parts.len() < RayWindow::MIN_PARTS {
            cache.window = None;
        }
    }

    fn select_window(world: &world::World, bounds: WorldAabb, strict: bool) -> bool {
        if world.nodes.len() < RayWindow::MIN_PARTS { return false; }
        let mut cache = world.ray_cache.borrow_mut();
        let RayCache { parts, window, .. } = &mut *cache;
        parts.len() >= RayWindow::MIN_PARTS && parts.len() <= u32::MAX as usize
            && window.get_or_insert_with(Default::default).select(parts, bounds, strict)
    }

    // Bounds queries ignore Shape. Mesh rows with collision geometry do
    // not store a ray pose, so recover their box via the original reader.
    fn bounds_cull(
        world: &world::World, row: &CachedPart, bounds: WorldAabb,
        check_default_group: bool, force_fallback: bool,
    ) -> FastCull {
        if force_fallback {
            return FastCull::Fallback;
        }
        if row.flags & PREP_POSE == 0 {
            let Some(class) = world.nodes.class_name(&row.id) else { return FastCull::Culled };
            return fast_cull_part(world, &row.id, class, row.part_class(), bounds,
                ShapeMode::Ignore, true, true, false, check_default_group);
        }
        if check_default_group && row.flags & PREP_DEFAULT_GROUP == 0 {
            return FastCull::Fallback;
        }
        if !bounds.overlaps_center_extents(row.pos, row.ext) {
            return FastCull::Culled;
        }
        FastCull::Candidate(PartPose {
            pos: row.pos, rot: row.rotation(), is_identity: row.flags & PREP_IDENTITY != 0,
            size: row.size, ext: row.ext, shape: 1,
        })
    }

    fn candidates(&self, windowed: bool) -> impl Iterator<Item = &CachedPart> {
        let rows = windowed.then(|| self.window.as_ref().unwrap().rows.as_slice());
        let count = rows.map_or(self.parts.len(), |r| r.len());
        (0..count).map(move |i| &self.parts[rows.map_or(i, |r| r[i] as usize)])
    }

    /// The same answer `fast_cull_part(world, id, class_name, part_class, query_aabb,
    /// ShapeMode::Strict, false, false, true, check_default_group)` gives (the
    /// GetPartsInPart, ArePartsTouchingOthers and shapecast form), from the rows a
    /// `refresh` from `world` just brought up to date.
    fn strict_cull(
        part: &CachedPart,
        query_aabb: WorldAabb,
        check_default_group: bool,
    ) -> FastCull {
        #[cfg(test)]
        STRICT_VISITS.with(|v| v.set(v.get()+1));
        let part_class = part.part_class();
        match part_class {
            PartClass::NotPart => return FastCull::Culled,
            PartClass::Terrain | PartClass::TriangleMesh => return FastCull::Fallback,
            _ => {}
        }
        if check_default_group && part.flags & PREP_DEFAULT_GROUP == 0 {
            return FastCull::Fallback;
        }
        if part.flags & PREP_POSE == 0 || part.pos.iter().any(|v| v.abs() > f32::MAX as f64) {
            return FastCull::Fallback;
        }
        if !query_aabb.overlaps_center_extents(part.pos, part.ext) {
            if part_class == PartClass::Part && part.strict_shape < 0 {
                return FastCull::Fallback;
            }
            return FastCull::Culled;
        }
        if part.strict_shape < 0 {
            return FastCull::Fallback;
        }
        FastCull::Candidate(PartPose {
            pos: part.pos,
            rot: part.rotation(),
            is_identity: part.flags & PREP_IDENTITY != 0,
            size: part.size,
            ext: part.ext,
            shape: i64::from(part.strict_shape),
        })
    }

    /// The same answer `fast_cull_part` gives for a ray query, from cache.
    #[inline]
    fn cull(part: &CachedPart, query_aabb: WorldAabb, check_default_group: bool) -> FastCull {
        if part.flags & PREP_POSE == 0 {
            return FastCull::Fallback;
        }
        if check_default_group && part.flags & PREP_DEFAULT_GROUP == 0 {
            return FastCull::Fallback;
        }
        if !query_aabb.overlaps_center_extents(part.pos, part.ext) {
            return FastCull::Culled;
        }
        if part.flags & PREP_HAS_SHAPE == 0 {
            return FastCull::Fallback;
        }
        FastCull::Candidate(PartPose {
            pos: part.pos,
            rot: part.rotation(),
            is_identity: part.flags & PREP_IDENTITY != 0,
            size: part.size,
            ext: part.ext,
            shape: part.shape,
        })
    }
}

#[cfg(test)]
thread_local! {
    static STRICT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[inline]
fn parse_size_ref(v: &Json) -> Option<[f64; 3]> {
    let a = v.get("$vector3")?.as_array()?;
    if a.len() != 3 {
        return None;
    }
    let mut x = [0.; 3];
    for i in 0..3 {
        let val = a[i].as_f64()?;
        if !val.is_finite() || val <= 0. || val > f32::MAX as f64 {
            return None;
        }
        x[i] = val;
    }
    Some(x)
}

#[test]
fn query_frames_distinguish_absent_and_invalid_rotations() {
    let position = json!({"position":[1,2,3]});
    assert_eq!(parse_frame_inner(&position).unwrap().1, IDENTITY_ROT);
    assert_eq!(parse_frame_ref(&position, true).unwrap().1, IDENTITY_ROT);
    for mut raw in [json!({"rotation_id":1}), json!({"rotation_id":99}),
                    json!({"rotation":"bad"}), json!({"rotation_id":0,"packed_rotation":"zz"})] {
        raw["position"] = json!([1,2,3]);
        assert!(parse_frame_inner(&raw).is_err());
        assert!(parse_frame_ref(&json!({"$cframe":raw}), false).is_none());
    }
}

#[inline]
fn parse_frame_ref(v: &Json, allow_untagged: bool) -> Option<([f64; 3], [f64; 9], bool)> {
    let inner = match v.get("$cframe") {
        Some(inner) => inner,
        None if allow_untagged => v,
        None => return None,
    };
    let p = inner.get("position")?.as_array()?;
    if p.len() != 3 {
        return None;
    }
    let mut pos = [0.; 3];
    for i in 0..3 {
        let val = p[i].as_f64()?;
        if !val.is_finite() {
            return None;
        }
        pos[i] = val;
    }
    // A rotation id or packed quaternion instead of nine numbers (see
    // `parse_frame_inner`).
    let Some(rot_val) = inner.get("rotation").filter(|value| value.is_array()) else {
        let rot = super::cframe::compact_or_position_only(inner.as_object()?)?;
        let is_identity = validate_rotation(&rot).ok()?;
        return Some((pos, rot, is_identity));
    };
    let r = rot_val.as_array()?;
    if r.len() != 9 {
        return None;
    }
    let mut rot = [0.; 9];
    for i in 0..9 {
        rot[i] = r[i].as_f64()?;
    }
    let is_identity = validate_rotation(&rot).ok()?;
    Some((pos, rot, is_identity))
}

fn constructor_part_defaults(class_name: &str) -> (Option<[f64; 3]>, Option<([f64; 3], [f64; 9], bool)>) {
    use std::sync::{Mutex, OnceLock};
    type CacheMap = std::collections::HashMap<Box<str>, (Option<[f64; 3]>, Option<([f64; 3], [f64; 9], bool)>)>;
    static CACHE: OnceLock<Mutex<CacheMap>> = OnceLock::new();
    let mutex = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Ok(guard) = mutex.lock() {
        if let Some(&cached) = guard.get(class_name) {
            return cached;
        }
    }
    let size = world::constructor_default(class_name, "Size")
        .ok()
        .and_then(|(v, _)| parse_size_ref(&v));
    let frame = world::constructor_default(class_name, "CFrame")
        .ok()
        .and_then(|(v, _)| parse_frame_ref(&v, false));
    if let Ok(mut guard) = mutex.lock() {
        if guard.len() < 128 {
            guard.insert(class_name.into(), (size, frame));
        }
    }
    (size, frame)
}

#[inline]
fn received_joint_field<'a>(node: &'a world::Node, key: &str) -> Option<&'a Json> {
    node.data
        .as_deref()?
        .properties
        .get("__RoveJointReceivedPose")?
        .get("fields")?
        .get(key)
}

#[inline]
fn parse_shape_json(v: &Json, mode: ShapeMode) -> Option<i64> {
    match mode {
        ShapeMode::Ignore => Some(1),
        ShapeMode::Lenient => Some(super::world_aliases::received_part_type(v).unwrap_or(1)),
        ShapeMode::Strict => super::world_aliases::received_part_type(v),
    }
}

type SpatialPose = ([f64; 3], [f64; 3], [f64; 9], bool);

// Correct the bounds before culling: the exact query never sees candidates
// discarded by a stale box. Keep packed reads for ordinary full poses.
pub(super) fn spatial_pose(w: &world::World, id: &str, parsed: Option<SpatialPose>) -> Option<SpatialPose> {
    let size = match parsed {
        Some((size, _, _, _)) => {
            if pose_components(w, id, true) == (false, false) {
                return parsed;
            }
            size
        }
        // A streamed part can have separate position and Euler fields
        // before its first complete frame. Don't replace an invalid frame.
        None => {
            if world::get_property_from_world(w, id, "CFrame").is_ok() { return None; }
            parse_size_ref(&world::get_property_from_world(w, id, "Size").ok()?)?
        }
    };
    let frame = current_part_frame(w, id, true).ok()?;
    Some((size, frame.position, frame.rotation, frame.rotation == IDENTITY_ROT))
}

fn read_projected_size_and_frame(
    world: &world::World,
    proj: &crate::engine_world_projection::ProjectedNode,
    class_name: &str,
    server_owned: bool,
) -> Option<([f64; 3], [f64; 3], [f64; 9], bool)> {
    projected_pose_with_overrides(world, proj, class_name, server_owned, None, None)
}

// A local field can complete a streamed pose. Do not require the snapshot
// to also contain the field already supplied by the overlay.
pub(super) fn projected_pose_with_overrides(
    world: &world::World,
    proj: &crate::engine_world_projection::ProjectedNode,
    class_name: &str,
    server_owned: bool,
    size_override: Option<[f64; 3]>,
    frame_override: Option<([f64; 3], [f64; 9], bool)>,
) -> Option<([f64; 3], [f64; 3], [f64; 9], bool)> {
    let raw = proj.raw();
    let mut complete_cached: Option<bool> = None;
    let mut is_complete = || {
        *complete_cached.get_or_insert_with(|| {
            raw.record_field("received_creation_complete") == Some(Json::Bool(true))
        })
    };

    let check_size = |s: [f64; 3]| -> Option<[f64; 3]> {
        s.iter()
            .all(|&v| v.is_finite() && v > 0. && v <= f32::MAX as f64)
            .then_some(s)
    };

    let size = if let Some(size) = size_override {
        size
    } else if let Some(key) = proj.size_key().ok()? {
        raw.property_vec3(key).and_then(check_size)?
    } else if class_name == "Terrain" {
        [2048., 512., 2048.]
    } else {
        let complete = is_complete();
        if complete {
            constructor_part_defaults(class_name)
                .0
                .unwrap_or([4., 1., 2.])
        } else if world.tolerate_unknown_sets || !server_owned {
            [4., 1., 2.]
        } else {
            return None;
        }
    };

    let (pos, rot, is_identity) = if let Some(frame) = frame_override {
        frame
    } else if !raw.has_property("ReplicationPV") {
        if raw.has_property("CFrame") {
            if let Some((pos, opt_rot)) = proj.property_cframe("CFrame") {
                if !pos.iter().all(|x| x.is_finite()) {
                    return None;
                }
                match opt_rot {
                    // The packed read leaves a rotation id or packed
                    // quaternion undecoded: read the CFrame itself.
                    None => parse_frame_ref(&proj.property("CFrame").ok().flatten()?, false)?,
                    Some(r) => {
                        let is_id = validate_rotation(&r).ok()?;
                        (pos, r, is_id)
                    }
                }
            } else {
                let norm = proj.property("CFrame").ok().flatten()?;
                parse_frame_ref(&norm, false)?
            }
        } else if class_name == "Terrain" {
            ([0.; 3], IDENTITY_ROT, true)
        } else {
            let complete = is_complete();
            if complete {
                constructor_part_defaults(class_name)
                    .1
                    .unwrap_or(([0.; 3], IDENTITY_ROT, true))
            } else if world.tolerate_unknown_sets || !server_owned {
                ([0.; 3], IDENTITY_ROT, true)
            } else {
                return None;
            }
        }
    } else if let Some((pos, rot)) = proj.projected_cframe() {
        (pos, rot, validate_rotation(&rot).ok()?)
    } else if let Some(norm) = proj.property("CFrame").ok().flatten() {
        parse_frame_ref(&norm, false)?
    } else if class_name == "Terrain"
        || is_complete()
        || world.tolerate_unknown_sets
        || !server_owned
    {
        ([0.; 3], IDENTITY_ROT, true)
    } else {
        return None;
    };

    Some((size, pos, rot, is_identity))
}

fn read_node_size_and_frame(
    world: &world::World,
    node: &world::Node,
    class_name: &str,
) -> Option<([f64; 3], [f64; 3], [f64; 9], bool)> {
    // The source order is identical for both encodings. Avoid expanding
    // local transforms just because a ray query visits a large map.
    let fields = &node.local_overrides;
    let local_size = fields.packed_vector("Size").map(|size| {
        size.iter().all(|v| *v > 0. && *v <= f32::MAX as f64).then_some(size)
    }).or_else(|| {
        fields.get("Size").or_else(|| received_joint_field(node, "Size"))
            .or_else(|| world::queued_spatial_field(node, "Size"))
            .map(parse_size_ref)
    });
    let local_cf = fields.packed_frame().map(|(pos, rot)| {
        validate_rotation(&rot).ok().map(|identity| (pos, rot, identity))
    }).or_else(|| {
        fields.get("CFrame").or_else(|| received_joint_field(node, "CFrame"))
            .or_else(|| world::queued_spatial_field(node, "CFrame"))
            .map(|v| parse_frame_ref(v, false))
    });
    if let Some(proj) = &node.projected {
        return projected_pose_with_overrides(
            world, proj, class_name, node.server_owned,
            match local_size { Some(size) => Some(size?), None => None },
            match local_cf { Some(frame) => Some(frame?), None => None },
        );
    }

    let defaults = !node.server_owned || node.received_creation_complete || world.tolerate_unknown_sets;
    let size = if let Some(size) = local_size {
        size?
    } else if let Some(size) = node.properties.packed_vector("Size") {
        size.iter().all(|v| *v > 0. && *v <= f32::MAX as f64).then_some(size)?
    } else if let Some(v) = node.properties.get("Size") {
        parse_size_ref(v)?
    } else if class_name == "Terrain" {
        [2048., 512., 2048.]
    } else if defaults {
        [4., 1., 2.]
    } else {
        return None;
    };
    let (pos, rot, is_identity) = if let Some(frame) = local_cf {
        frame?
    } else if let Some((pos, rot)) = node.properties.packed_frame() {
        (pos, rot, validate_rotation(&rot).ok()?)
    } else if let Some(v) = node.properties.get("CFrame") {
        parse_frame_ref(v, false)?
    } else if class_name == "Terrain" || defaults {
        ([0.; 3], IDENTITY_ROT, true)
    } else {
        return None;
    };

    Some((size, pos, rot, is_identity))
}

fn read_part_shape_fast(
    world: &world::World,
    id: &str,
    part_class: PartClass,
    mode: ShapeMode,
) -> Option<i64> {
    if mode == ShapeMode::Ignore {
        return Some(1);
    }
    match part_class {
        PartClass::Primitive(kind) => Some(kind),
        PartClass::TriangleMesh | PartClass::Terrain => Some(1),
        PartClass::NotPart => None,
        PartClass::Part => {
            if !world.nodes.is_materialized(id) {
                let proj = world.nodes.projected(id)?;
                let raw = proj.raw();
                let key = crate::physics_properties::latest_key(raw, "Shape", "shape");
                if !raw.has_property(key) { return Some(1); }
                if let Some(n) = raw.property_i64(key) {
                    return match mode {
                        ShapeMode::Ignore => Some(1),
                        ShapeMode::Lenient => Some(if (0..=5).contains(&n) { n } else { 1 }),
                        ShapeMode::Strict => (0..=5).contains(&n).then_some(n),
                    };
                }
                let v = raw.property(key)?;
                return parse_shape_json(&v, mode);
            }
            if world.nodes.projected(id).is_none() {
                let node = world.nodes.peek(id)?;
                let Some(v) = node
                    .local_overrides
                    .get("Shape")
                    .or_else(|| received_joint_field(node, "Shape"))
                    .or_else(|| {
                        let key = if world::newer_wire(node, "Shape", "shape") { "shape" } else { "Shape" };
                        node.properties.get(key)
                    })
                else {
                    return Some(1);
                };
                if let Some(n) = v.as_i64() {
                    return match mode {
                        ShapeMode::Ignore => Some(1),
                        ShapeMode::Lenient => Some(if (0..=5).contains(&n) { n } else { 1 }),
                        ShapeMode::Strict => (0..=5).contains(&n).then_some(n),
                    };
                }
                return parse_shape_json(v, mode);
            }
            match world::get_property_from_world(world, id, "Shape") {
                Ok(v) => parse_shape_json(&v, mode),
                Err(_) => Some(1),
            }
        }
    }
}

pub(super) fn fixed_mesh(world: &world::World, id: &str) -> bool {
    part_class_info(world.nodes.class_name(id).unwrap_or_default()) == PartClass::TriangleMesh
}

pub(super) fn preserve_clone_mesh(ctx: &WorldRef, source: &str, geometry: &mut Json) {
    if geometry["kind"] == "triangle_mesh" && geometry["local_scaled"] != true
        && fixed_mesh(&ctx.borrow(), source)
    {
        // Preserve material and other receipt fields. If the receipt is
        // malformed, leave it untouched for the query to diagnose as usual.
        let _ = apply_mesh::local_geometry(ctx, source, source, geometry);
    }
}

pub(super) fn simulation_shape(world: &world::World, id: &str) -> u8 {
    let class = part_class_info(world.nodes.class_name(id).unwrap_or_default());
    read_part_shape_fast(world, id, class, ShapeMode::Lenient).unwrap_or(1) as u8
}

pub(super) fn moving_mesh(world: &world::World, id: &str) -> bool {
    fixed_mesh(world,id) && (has_collision_geometry_fast(world,id)
        || has_physical_config(world,id))
}

fn has_physical_config(world: &world::World, id: &str) -> bool {
    if !world.nodes.is_materialized(id) {
        return world.nodes.projected(id)
            .is_some_and(|p| p.raw().has_property("PhysicalConfigData"));
    }
    if world.nodes.projected(id).is_none() {
        return world.nodes.peek(id).is_some_and(|node| {
            node.local_overrides.get("PhysicalConfigData")
                .or_else(|| node.properties.get("PhysicalConfigData"))
                .is_some_and(|v| !v.is_null())
        });
    }
    world::get_property_from_world(world,id,"PhysicalConfigData").is_ok_and(|v| !v.is_null())
}

fn has_collision_geometry_fast(world: &world::World, id: &str) -> bool {
    if !world.nodes.is_materialized(id) {
        return world
            .nodes
            .projected(id)
            .is_some_and(|proj| proj.raw().has_property("CollisionGeometry"));
    }
    if world.nodes.projected(id).is_none() {
        return world.nodes.peek(id).is_some_and(|node| {
            node.local_overrides.get("CollisionGeometry")
                .or_else(|| node.properties.get("CollisionGeometry"))
                .is_some_and(|v| !v.is_null())
        });
    }
    world::get_property_from_world(world, id, "CollisionGeometry").is_ok()
}

fn part_has_default_group_fast(world: &world::World, id: &str) -> bool {
    if !world.nodes.is_materialized(id) {
        let Some(proj) = world.nodes.projected(id) else {
            return true;
        };
        let raw = proj.raw();
        if raw.has_property("CollisionGroupId") && raw.property("CollisionGroupId").and_then(|v| v.as_u64()) != Some(0) {
            return false;
        }
        if raw.has_property("CollisionGroup") && crate::physics_properties::latest_key(
            raw,"CollisionGroup","CollisionGroupReplicate") == "CollisionGroup" {
            return raw
                .property_cow_str("CollisionGroup")
                .is_some_and(|s| s.as_ref() == "Default");
        }
        if raw.has_property("CollisionGroupReplicate") {
            return raw
                .property_cow_str("CollisionGroupReplicate")
                .is_some_and(|s| s.len() == 1 || s.as_ref() == "\0Default");
        }
        return true;
    }
    if world.nodes.projected(id).is_none() {
        let Some(node) = world.nodes.peek(id) else {
            return true;
        };
        return node_has_default_group(node);
    }
    false
}

fn node_has_default_group(node: &world::Node) -> bool {
    if node.properties.get("CollisionGroupId").is_some_and(|v| v.as_u64() != Some(0)) {
        return false;
    }
    if world::newer_group_wire(node) { return false; }
    if let Some(v) = node
        .local_overrides
        .get("CollisionGroup")
        .or_else(|| node.properties.get("CollisionGroup"))
    {
        return v.as_str() == Some("Default");
    }
    !node.properties.contains_key("CollisionGroupReplicate")
}

#[allow(clippy::too_many_arguments)]
fn fast_cull_part(
    world: &world::World,
    id: &str,
    class_name: &str,
    part_class: PartClass,
    query_aabb: WorldAabb,
    shape_mode: ShapeMode,
    allow_mesh_obb: bool,
    allow_ray_mesh_fallback_obb: bool,
    require_f32_pos: bool,
    check_default_group: bool,
) -> FastCull {
    match part_class {
        PartClass::NotPart => return FastCull::Culled,
        PartClass::Terrain => return FastCull::Fallback,
        PartClass::TriangleMesh if !allow_mesh_obb => {
            if !allow_ray_mesh_fallback_obb || has_collision_geometry_fast(world, id) {
                return FastCull::Fallback;
            }
        }
        _ => {}
    }

    if check_default_group && !part_has_default_group_fast(world, id) {
        return FastCull::Fallback;
    }

    let parsed = if !world.nodes.is_materialized(id) {
        world.nodes.projected(id).and_then(|proj| {
            let server_owned = world.nodes.server_owned(id).unwrap_or(true);
            read_projected_size_and_frame(world, proj, class_name, server_owned)
        })
    } else if world.nodes.projected(id).is_none() {
        world
            .nodes
            .peek(id)
            .and_then(|node| read_node_size_and_frame(world, node, class_name))
    } else {
        world
            .nodes
            .with_node(id, |node| read_node_size_and_frame(world, node, class_name))
            .flatten()
    };

    let Some((size, pos, rot, is_identity)) = spatial_pose(world, id, parsed) else {
        return FastCull::Fallback;
    };

    if require_f32_pos && pos.iter().any(|v| v.abs() > f32::MAX as f64) {
        return FastCull::Fallback;
    }

    let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
    let ext = obb_world_extents(&rot, half, is_identity);

    if !query_aabb.overlaps_center_extents(pos, ext) {
        // In strict mode (Shapecast/GetPartsInPart), validate Shape on Part only if
        // present on materialized nodes; valid parts cull in 6 float comparisons.
        if shape_mode == ShapeMode::Strict && part_class == PartClass::Part {
            if read_part_shape_fast(world, id, part_class, shape_mode).is_none() {
                return FastCull::Fallback;
            }
        }
        return FastCull::Culled;
    }

    let Some(shape) = read_part_shape_fast(world, id, part_class, shape_mode) else {
        return FastCull::Fallback;
    };

    FastCull::Candidate(PartPose {
        pos,
        rot,
        is_identity,
        size,
        ext,
        shape,
    })
}

enum IdSet<'a> {
    Empty,
    Small(&'a [String]),
    Indexed(&'a QueryIds),
    Large(std::collections::HashSet<&'a str>),
}

impl<'a> IdSet<'a> {
    fn new(source: &'a FilterIds) -> Self {
        let ids: &[String] = match source {
            FilterIds::Local(ids) => ids,
            FilterIds::Shared(ids) if (9..=u16::MAX as usize).contains(&ids.len()) => {
                return Self::Indexed(ids);
            }
            FilterIds::Shared(ids) => ids,
        };
        if ids.is_empty() {
            Self::Empty
        } else if ids.len() <= 8 {
            Self::Small(ids)
        } else {
            Self::Large(ids.iter().map(String::as_str).collect())
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    #[inline]
    fn contains(&self, id: &str) -> bool {
        match self {
            Self::Empty => false,
            Self::Small(slice) => slice.iter().any(|x| x == id),
            Self::Indexed(ids) => ids.contains_id(id),
            Self::Large(set) => set.contains(id),
        }
    }
}

struct CompiledFilter<'a> {
    require_clear_origin: bool,
    exact_exclude: bool,
    exclude: IdSet<'a>,
    include: IdSet<'a>,
    include_active: bool,
    legacy: IdSet<'a>,
    legacy_include: bool,
    has_instance_filters: bool,
    impossible: bool,
    respect_collide: bool,
    brute_force: bool,
    ignore_water: bool,
    collision_group: &'a str,
    groups: Option<&'a GroupTable>,
    default_mask: u32,
    query_id: u8,
    query_mask: u32,
    needs_default_group_check: bool,
}

impl<'a> CompiledFilter<'a> {
    fn new(f: &'a Filter, groups: Option<&'a GroupTable>) -> mlua::Result<Self> {
        let exclude = IdSet::new(&f.exclude);
        let include = IdSet::new(&f.include);
        let legacy = IdSet::new(&f.legacy);
        let has_instance_filters = !exclude.is_empty()
            || f.include_active
            || !legacy.is_empty()
            || f.legacy_include;
        let impossible =
            (f.include_active && include.is_empty()) || (f.legacy_include && legacy.is_empty());

        let (default_mask, query_id, query_mask, needs_default_group_check) =
            if !f.brute_force {
                if let Some(table) = groups {
                    let default = table
                        .rows
                        .iter()
                        .find(|r| r.id == 0)
                        .ok_or_else(|| err("collision group data lacks Default"))?;
                    let query = table
                        .rows
                        .iter()
                        .find(|r| r.name == f.collision_group.as_ref())
                        .unwrap_or(default);
                    let needs_check = !table.complete;
                    (default.mask, query.id, query.mask, needs_check)
                } else {
                    (u32::MAX, 0, u32::MAX, true)
                }
            } else {
                (u32::MAX, 0, u32::MAX, false)
            };

        Ok(Self {
            exact_exclude: false,
            require_clear_origin: false,
            exclude,
            include,
            include_active: f.include_active,
            legacy,
            legacy_include: f.legacy_include,
            has_instance_filters,
            impossible,
            respect_collide: f.respect_collide,
            brute_force: f.brute_force,
            ignore_water: f.ignore_water,
            collision_group: f.collision_group.as_ref(),
            groups,
            default_mask,
            query_id,
            query_mask,
            needs_default_group_check,
        })
    }

    #[inline]
    fn blocks_fast_cull(&self) -> bool {
        !self.brute_force
            && self.needs_default_group_check
            && self.collision_group != "Default"
    }
}

/// `root` is implicitly known. A query that misses, or hits only direct
/// children, needs neither a membership allocation nor any owned ids.
fn in_root_fast(
    world: &world::World,
    id: &str,
    root: &str,
    known: &mut std::collections::HashMap<String, bool>,
    work: &mut usize,
) -> mlua::Result<bool> {
    let mut cur = id;
    let mut path = [""; 16];
    let mut depth = 0;
    let mut deep = None;
    let answer = loop {
        if cur == root {
            break true;
        }
        if let Some(&answer) = known.get(cur) {
            break answer;
        }
        *work = work.saturating_add(1);
        if *work > 1_000_000 {
            return Err(err("spatial query geometry work limit exceeded"));
        }
        // Parent ids are borrowed from the same immutable world throughout
        // this walk. Deep hierarchies switch to a set for cycle detection.
        let fresh = if depth < path.len() {
            let fresh = !path[..depth].contains(&cur);
            path[depth] = cur;
            depth += 1;
            fresh
        } else {
            deep.get_or_insert_with(|| std::collections::HashSet::from(path)).insert(cur)
        };
        if !fresh {
            return Err(err("spatial query ancestry cycle"));
        }
        let Some((class, true, Some(parent))) = world.nodes.ancestry_ref(cur) else {
            break false;
        };
        if matches!(class, "Workspace" | "WorldModel") {
            break false;
        }
        cur = parent;
    };
    // Membership can outlive the world borrow (ArePartsTouchingOthers),
    // so own just the distinct ancestor keys, never each candidate part.
    if let Some(seen) = deep {
        for key in seen {
            if key != id {
                known.insert(key.to_owned(), answer);
            }
        }
    } else {
        for key in path[..depth].iter().skip(1) {
            known.insert((*key).to_owned(), answer);
        }
    }
    Ok(answer)
}

/// For a ray through siblings just below the root, the first known
/// ancestor fits in one borrowed slot. Move it to the full map before
/// following any other path, preserving the work limit and cycle checks.
fn in_ray_root<'w>(
    world: &'w world::World,
    id: &str,
    root: &str,
    first: &mut Option<&'w str>,
    known: &mut std::collections::HashMap<String, bool>,
    work: &mut usize,
) -> mlua::Result<bool> {
    if known.is_empty() && *work <= 999_998 {
        if id == root || *first == Some(id) {
            return Ok(true);
        }
        if let Some((class, true, Some(parent))) = world.nodes.ancestry_ref(id) {
            if !matches!(class, "Workspace" | "WorldModel") {
                if parent == root || *first == Some(parent) {
                    *work += 1;
                    return Ok(true);
                }
                if first.is_none() && parent != id {
                    if let Some((class, true, Some(grandparent))) = world.nodes.ancestry_ref(parent) {
                        if grandparent == root && !matches!(class, "Workspace" | "WorldModel") {
                            *work += 2;
                            *first = Some(parent);
                            return Ok(true);
                        }
                    }
                }
            }
        }
    }
    if let Some(ancestor) = first.take() {
        known.insert(ancestor.to_owned(), true);
    }
    in_root_fast(world, id, root, known, work)
}

// Leaves can independently satisfy either include list. Keep the last
// parent's result and the inherited result above it separate, so changing
// branches cannot leak one folder's exclusions into its siblings.
#[derive(Default, Clone, Copy)]
struct FilterMatches {
    excluded: bool,
    included: bool,
    legacy: bool,
}

impl FilterMatches {
    fn visit(&mut self, node: &str, cf: &CompiledFilter<'_>) -> bool {
        if !cf.exact_exclude && cf.exclude.contains(node) {
            self.excluded = true;
            return true;
        }
        if cf.legacy.contains(node) {
            if !cf.legacy_include {
                self.excluded = true;
                return true;
            }
            self.legacy = true;
        }
        if cf.include_active && cf.include.contains(node) { self.included = true; }
        (cf.exact_exclude || cf.exclude.is_empty())
            && (!cf.include_active || self.included)
            && (cf.legacy.is_empty() || self.legacy)
    }
}

#[derive(Default)]
struct FilterPath<'w> {
    parent: Option<&'w str>,
    local: FilterMatches,
    above: Option<(&'w str, FilterMatches)>,
}

fn instance_passes_ancestor_filters<'w>(
    world: &'w world::World,
    id: &str,
    cf: &CompiledFilter<'_>,
    path: &mut FilterPath<'w>,
) -> bool {
    if cf.exclude.contains(id) { return false; }
    let included = !cf.include_active || cf.include.contains(id);
    let legacy = cf.legacy.contains(id);
    if legacy && !cf.legacy_include { return false; }
    if included && (cf.exact_exclude || cf.exclude.is_empty())
        && (cf.legacy.is_empty() || (legacy && cf.legacy_include)) {
        return true;
    }
    let parent = world.nodes.ancestry_ref(id).and_then(|(_, _, p)| p);
    if path.parent != parent {
        path.parent = parent;
        path.local = FilterMatches::default();
        if let Some(folder) = parent.filter(|node| !path.local.visit(node, cf)) {
            if let Some((_, _, Some(start))) = world.nodes.ancestry_ref(folder) {
                let inherited = match path.above {
                    Some((key, matches)) if key == start => matches,
                    _ => {
                        let mut matches = FilterMatches::default();
                        let mut node = start;
                        for _ in 0..world.nodes.len() {
                            if matches.visit(node, cf) { break; }
                            let Some((_, _, Some(next))) = world.nodes.ancestry_ref(node) else { break };
                            node = next;
                        }
                        path.above = Some((start, matches));
                        matches
                    }
                };
                path.local.excluded |= inherited.excluded;
                path.local.included |= inherited.included;
                path.local.legacy |= inherited.legacy;
            }
        }
    }
    !path.local.excluded && (included || path.local.included)
        && ((legacy || path.local.legacy) == cf.legacy_include)
}

fn read_bool_prop_fast(world: &world::World, id: &str, key: &str) -> Option<bool> {
    if !world.nodes.is_materialized(id) {
        let proj = world.nodes.projected(id)?;
        let raw = proj.raw();
        if let Some(b) = raw.property_bool(key) {
            return Some(b);
        }
        if !raw.has_property(key)
            && raw.record_field("received_creation_complete") == Some(Json::Bool(true))
        {
            return Some(true);
        }
        return None;
    }
    if world.nodes.projected(id).is_none() {
        let node = world.nodes.peek(id)?;
        return node
            .local_overrides
            .get(key)
            .or_else(|| node.properties.get(key))
            .and_then(Json::as_bool);
    }
    world::get_property_from_world(world, id, key)
        .ok()
        .and_then(|v| v.as_bool())
}

fn projected_group_name(raw: std::borrow::Cow<'_, str>) -> Option<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;
    // Strip the one-byte group ID only when the remaining name is valid UTF-8.
    if !raw.is_char_boundary(1) {
        return None;
    }
    if raw.len() == 1 || &raw[1..] == "Default" {
        return Some(Cow::Borrowed("Default"));
    }
    Some(match raw {
        Cow::Borrowed(s) => Cow::Borrowed(&s[1..]),
        Cow::Owned(mut s) => {
            s.remove(0);
            Cow::Owned(s)
        }
    })
}

fn read_collision_group_cow<'w>(
    world: &'w world::World,
    id: &str,
    class_name: &str,
    table: &'w GroupTable,
) -> std::borrow::Cow<'w, str> {
    if let Some(number) = world::received_group_id(world, id) {
        return std::borrow::Cow::Borrowed(numeric_group_name(table, number));
    }
    if !world.nodes.is_materialized(id) {
        let Some(proj) = world.nodes.projected(id) else {
            return std::borrow::Cow::Borrowed("Default");
        };
        let raw = proj.raw();
        if let Some(s) = raw.property_cow_str("CollisionGroup").filter(|_|
            crate::physics_properties::latest_key(raw,"CollisionGroup","CollisionGroupReplicate") == "CollisionGroup") {
            return if s.as_ref() == "Default" {
                std::borrow::Cow::Borrowed("Default")
            } else {
                s
            };
        }
        if raw.has_property("CollisionGroupReplicate") {
            if let Some(name) = raw.property_cow_str("CollisionGroupReplicate")
                .and_then(projected_group_name)
            {
                return name;
            }
            if let Some(v) = raw.property("CollisionGroupReplicate") {
                if let Ok(Some(decoded)) =
                    super::world_aliases::from_wire(class_name, "CollisionGroupReplicate", &v)
                {
                    if let Some(s) = decoded.as_str() {
                        return if s == "Default" {
                            std::borrow::Cow::Borrowed("Default")
                        } else {
                            std::borrow::Cow::Owned(s.to_owned())
                        };
                    }
                }
            }
        }
        return std::borrow::Cow::Borrowed("Default");
    }
    if world.nodes.projected(id).is_none() {
        let Some(node) = world.nodes.peek(id) else {
            return std::borrow::Cow::Borrowed("Default");
        };
        if let Some(v) = node
            .local_overrides
            .get("CollisionGroup")
            .or_else(|| node.properties.get("CollisionGroup"))
            .filter(|_| !world::newer_group_wire(node))
        {
            if let Some(s) = v.as_str() {
                return std::borrow::Cow::Borrowed(s);
            }
        }
        if let Some(v) = node.properties.get("CollisionGroupReplicate") {
            if let Ok(Some(decoded)) =
                super::world_aliases::from_wire(class_name, "CollisionGroupReplicate", v)
            {
                if let Some(s) = decoded.as_str() {
                    return if s == "Default" {
                        std::borrow::Cow::Borrowed("Default")
                    } else {
                        std::borrow::Cow::Owned(s.to_owned())
                    };
                }
            }
        }
        return std::borrow::Cow::Borrowed("Default");
    }
    world::get_property_from_world(world, id, "CollisionGroup")
        .ok()
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .map(std::borrow::Cow::Owned)
        .unwrap_or(std::borrow::Cow::Borrowed("Default"))
}

fn filtered_in_world<'w>(
    world: &'w world::World,
    id: &str,
    class_name: &str,
    cf: &CompiledFilter<'_>,
    path: &mut FilterPath<'w>,
) -> mlua::Result<bool> {
    if cf.impossible {
        return Ok(false);
    }
    if cf.has_instance_filters && !instance_passes_ancestor_filters(world, id, cf, path) {
        return Ok(false);
    }
    if cf.brute_force {
        return Ok(true);
    }
    let can_collide = read_bool_prop_fast(world, id, "CanCollide");
    if cf.respect_collide {
        if can_collide == Some(false) {
            return Ok(false);
        }
    } else if (can_collide == Some(false)
        || world::local_fields(world, id).is_some_and(|fields| fields.get("__AvatarCollider") == Some(&Json::Bool(true))))
        && read_bool_prop_fast(world, id, "CanQuery") == Some(false) {
        return Ok(false);
    }

    let owned_table;
    let (table, default_mask, query_id, query_mask) = if let Some(t) = cf.groups {
        (t, cf.default_mask, cf.query_id, cf.query_mask)
    } else {
        owned_table = group_table_in_world(world, id)?;
        let d = owned_table
            .rows
            .iter()
            .find(|r| r.id == 0)
            .ok_or_else(|| err("collision group data lacks Default"))?;
        let q = owned_table
            .rows
            .iter()
            .find(|r| r.name == cf.collision_group)
            .unwrap_or(d);
        (&owned_table, d.mask, q.id, q.mask)
    };

    let part_group = read_collision_group_cow(world, id, class_name, table);
    // Without the server's collision group matrix, unknown groups behave
    // like Default (everything collides) rather than failing the query: the
    // camera's Popper raycasts against character parts in custom groups.

    let (part_id, part_mask) = if part_group.as_ref() == "Default" {
        (0u8, default_mask)
    } else {
        table
            .rows
            .iter()
            .find(|r| r.name == part_group.as_ref())
            .map(|r| (r.id, r.mask))
            .unwrap_or((0u8, default_mask))
    };

    if part_mask & (1u32 << query_id) == 0 || query_mask & (1u32 << part_id) == 0 {
        return Ok(false);
    }
    Ok(true)
}

#[inline]
fn single_return(value: Value) -> MultiValue {
    let mut mv = MultiValue::new();
    mv.push_back(value);
    mv
}

/// March a single ray against candidate parts in `root`. Shared by
/// `Workspace:Raycast`, `FindPartOnRay*`, and the local mouse/VirtualUser pick.
pub(crate) struct RayPick<M = i64> {
    pub distance: f64,
    pub id: String,
    pub normal: [f64; 3],
    pub material: M,
}

// Collision fidelity changes the test shape, not the hit material. Avoid
// cloning a decoded triangle array just to read its material field.
pub(super) fn part_hit_material(world: &world::World, id: &str) -> mlua::Result<i64> {
    let local = world::local_data(world, id);
    if let Some(value) = local.and_then(|n| n.local_overrides.get("Material")) {
        return material_value(value);
    }
    if world.nodes.class_name(id).is_some_and(|c| part_class_info(c) == PartClass::TriangleMesh) {
        let stored = local.and_then(|n| n.local_overrides.get("CollisionGeometry")
            .or_else(|| n.properties.get("CollisionGeometry")));
        if let Some(data) = stored {
            if let Some(value) = data.get("material") {
                return material_value(value);
            }
        } else if let Ok(data) = world::get_property_from_world(world, id, "CollisionGeometry") {
            if let Some(value) = data.get("material") {
                return material_value(value);
            }
        }
    }
    material_value(&world::get_property_from_world(world, id, "Material")?)
}

impl RayPick<Option<Json>> {
    fn resolve(self, world: &world::World) -> RayPick {
        let material = self.material_number(world);
        RayPick { id: self.id, distance: self.distance, normal: self.normal, material }
    }

    // Keep only the cast-time material code. A script's local
    // Material override is the authoritative value even on received parts.
    fn material_number(&self, world: &world::World) -> i64 {
        if let Some(v) = self.material.as_ref() {
            return material_value(v).unwrap_or(256);
        }
        part_hit_material(world, &self.id).unwrap_or(256)
    }
}

#[allow(clippy::too_many_arguments)]
fn cast_ray_in_world(
    ctx: &WorldRef,
    world: &world::World,
    root: &str,
    origin: [f64; 3],
    direction: [f64; 3],
    length: f64,
    filter: &Filter,
    groups: Option<&GroupTable>,
    work: &mut usize,
) -> mlua::Result<Option<RayPick<Option<Json>>>> {
    let cf = CompiledFilter::new(filter, groups)?;
    match cast_ray_selected(ctx, world, root, origin, direction, length, &cf, work, |row| query_geometry_available(world, row))? {
        RayScan::Clear(hit) => Ok(hit),
        RayScan::Blocked => Ok(None),
    }
}

// A miss can still be filled by a moving body. A blocked footprint
// origin invalidates the entire ray, regardless of candidate order.
enum RayScan {
    Clear(Option<RayPick<Option<Json>>>),
    Blocked,
}

#[allow(clippy::too_many_arguments)]
fn cast_ray_selected(
    ctx: &WorldRef, world: &world::World, root: &str, origin: [f64; 3],
    direction: [f64; 3], length: f64, cf: &CompiledFilter<'_>, work: &mut usize,
    accept: impl Fn(&CachedPart) -> bool,
) -> mlua::Result<RayScan> {
    if cf.impossible {
        return Ok(RayScan::Clear(None));
    }
    RayCache::refresh(world);
    let use_window = !cf.blocks_fast_cull()
        && RayCache::select_window(world, WorldAabb::from_ray(origin, direction, length), false);
    let cache = world.ray_cache.borrow();
    if use_window {
        let rows = &cache.window.as_ref().unwrap().rows;
        let candidates = rows.iter().map(|&i| &cache.parts[i as usize]);
        cast_ray_rows(ctx, world, root, origin, direction, length, cf, work, candidates.filter(|p| accept(p)))
    } else {
        cast_ray_rows(ctx, world, root, origin, direction, length, cf, work, cache.parts.iter().filter(|p| accept(p)))
    }
}

pub(super) fn terrain_mesh_material(world: &world::World, id: &str, data: &Json) -> mlua::Result<i64> {
    let raw = data.get("material").ok_or_else(|| err("Terrain hit material is unavailable"))?;
    let code = material_value(raw)?;
    Ok(terrain_materials::QuerySlots::read(world, id).snapshot_code(code))
}

// Filter only the received mesh. Sparse edits on the same Terrain may
// contain solid surfaces, and voxel snapshots have per-cell materials.
pub(super) fn skip_terrain_mesh(data: &Json, ignore_water: bool) -> bool {
    if data.get("kind").and_then(Json::as_str) != Some("triangle_mesh") {
        return false;
    }
    match data.get("material").and_then(|v| material_value(v).ok()) {
        Some(1792) => true,
        Some(2048) => ignore_water,
        _ => false,
    }
}

// Resolve projected collision data once per batch, not once per cast point.
pub(super) fn camera_terrain<'a>(
    ctx: &'a WorldRef, world: &'a world::World, id: &'a str, origin: [f64; 3],
    count: usize, work: &mut usize,
) -> mlua::Result<Option<impl Fn([f64; 3], f64, &mut usize) -> mlua::Result<Option<f64>> + 'a>> {
    let data = terrain_geometry(world, id).ok().filter(|data| !skip_terrain_mesh(data, true));
    if data.is_none() && !terrain_voxels::terrain_has_sparse_voxels(ctx, id) {
        return Ok(None);
    }
    let mesh = data.as_deref().filter(|d| count > 1 && d["kind"] == "triangle_mesh")
        .map(|d| FixedGeometry::terrain_rays(ctx, id, d, origin, count, work)).transpose()?;
    Ok(Some(move |direction, limit, work: &mut usize| {
        let snapshot = if mesh.is_some() { None } else { data.as_deref() };
        let distance = ray_terrain(ctx, world, id, snapshot, origin, direction, limit, true, None, work)?
            .map(|(distance, _, _)| distance);
        if let Some(trace) = &mesh {
            return Ok(trace(direction, distance.unwrap_or(limit), work)?.or(distance));
        }
        Ok(distance)
    }))
}

#[allow(clippy::too_many_arguments)]
fn ray_terrain(
    ctx: &WorldRef,
    world: &world::World,
    id: &str,
    data: Option<&Json>,
    origin: [f64; 3],
    direction: [f64; 3],
    cur_limit: f64,
    ignore_water: bool,
    blocked_origin: Option<&mut bool>,
    work: &mut usize,
) -> mlua::Result<Option<(f64, [f64; 3], Json)>> {
    let sparse_hit = terrain_voxels::raycast_terrain_grid(
        ctx,
        id,
        origin,
        direction,
        cur_limit,
        ignore_water,
        work,
    )?;
    let snap_limit = sparse_hit.as_ref().map_or(cur_limit, |(t, _, _)| *t);
    let snap_hit = match data.filter(|d| !skip_terrain_mesh(d, ignore_water)) {
        Some(data) => match data.get("kind").and_then(Json::as_str) {
            Some("voxel_grid") => ray_snapshot_with_edits(
                data,
                origin,
                direction,
                snap_limit,
                ignore_water,
                work,
                |point, normal| terrain_voxels::edited_ray_class(
                    ctx, id, point, normal, ignore_water,
                ),
            )?.map(|(t, n, mat)| {
                let code = mat["$enum"]["value"].as_i64().unwrap_or(256);
                let resolved = terrain_materials::QuerySlots::read(world, id).snapshot_code(code);
                let material = if resolved == code { mat } else {
                    json!({"$enum":{"type":"Material","value":resolved}})
                };
                (t, n, material)
            }),
            Some("triangle_mesh") => {
                let edited_water = data.get("material").and_then(|v| material_value(v).ok()) == Some(2048)
                    && (data.get("__DrainedWaterCells").is_some() || terrain_has_sparse_voxels(ctx,id));
                let shell = edited_water.then(|| terrain_voxels::water::edited_shell(ctx,id)).flatten();
                let hit = if let Some(shell) = shell {
                    shell.ray(ctx,id,origin,direction,snap_limit,blocked_origin,work)?
                } else {
                    ray_mesh(ctx, id, data, origin, direction, snap_limit, false, blocked_origin, work)?
                };
                hit.map(|(t, n)| {
                    let material = terrain_mesh_material(world, id, data)
                        .map(|code| json!({"$enum":{"type":"Material","value":code}}))
                        .unwrap_or(Json::Null);
                    (t, n, material)
                })
            }
            _ => {
                return Err(err(
                    "ray query Terrain collision geometry is unavailable",
                ))
            }
        },
        None => None,
    };
    Ok(match (sparse_hit, snap_hit) {
        (Some(a), Some(b)) => Some(if b.0 < a.0 { b } else { a }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    })
}

#[allow(clippy::too_many_arguments)]
fn cast_ray_rows<'a>(
    ctx: &WorldRef,
    world: &world::World,
    root: &str,
    origin: [f64; 3],
    direction: [f64; 3],
    length: f64,
    cf: &CompiledFilter<'_>,
    work: &mut usize,
    parts: impl Iterator<Item = &'a CachedPart>,
) -> mlua::Result<RayScan> {
    let check_default_group = cf.needs_default_group_check;
    let force_fallback_for_group = cf.blocks_fast_cull();

    let inv_dir = [
        if direction[0] != 0.0 { 1.0 / direction[0] } else { 0.0 },
        if direction[1] != 0.0 { 1.0 / direction[1] } else { 0.0 },
        if direction[2] != 0.0 { 1.0 / direction[2] } else { 0.0 },
    ];
    let mut cur_limit = length;
    let mut ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);

    let mut membership = std::collections::HashMap::new();
    let mut first_parent = None;
    let mut root_work = 0usize;
    let mut path = FilterPath::default();

    // Most hits use the part's own material. Resolve it only for the
    // winner; terrain cells and mesh overrides keep their exact values.
    type Hit<'a> = (f64, &'a str, [f64; 3], Option<Json>);
    let mut best: Option<Hit<'_>> = None;
    let default_passes = cf.brute_force || (cf.groups.is_some()
        && cf.default_mask & (1u32 << cf.query_id) != 0 && cf.query_mask & 1 != 0);
    let better = |distance: f64, id: &str, best: &Option<Hit<'_>>| -> bool {
        match best {
            None => true,
            Some((d, best_id, ..)) => distance < *d || (distance == *d && id < *best_id),
        }
    };

    let cast_hulls = |id: &'a str, limit: &mut f64, bounds: &mut WorldAabb,
                      result: &mut Option<Hit<'a>>, budget: &mut usize| -> mlua::Result<bool> {
        let mut blocked = false;
        let hit = FixedGeometry::ray_hull(ctx, id, origin, direction, *limit, budget,
            cf.require_clear_origin.then_some(&mut blocked))?;
        if let Some((distance, normal)) = hit.filter(|(d, _)| better(*d, id, result)) {
            *limit = distance;
            *bounds = WorldAabb::from_ray(origin, direction, distance);
            *result = Some((distance, id, normal, None));
        }
        Ok(blocked)
    };

    for part in parts {
        let id: &str = &part.id;
        if id == root {
            continue;
        }
        let part_class = part.part_class();

        let cull = if force_fallback_for_group {
            FastCull::Fallback
        } else {
            RayCache::cull(part, ray_aabb, check_default_group)
        };
        // The cache was refreshed from this world just above: every row is live.
        let class_name = || world.nodes.class_name(id).unwrap_or_default();

        match cull {
            FastCull::Culled => continue,
            FastCull::Candidate(pose) => {
                if !ray_overlaps_center_extents(
                    origin,
                    direction,
                    inv_dir,
                    pose.pos,
                    pose.ext,
                    cur_limit,
                ) {
                    continue;
                }
                if !in_ray_root(world, id, root, &mut first_parent, &mut membership, &mut root_work)? {
                    continue;
                }
                // A solid in Default already passes both CanCollide
                // modes. Instance filters still depend on current parents.
                let common = PREP_SOLID | PREP_DEFAULT_GROUP;
                if default_passes && part.flags & common == common {
                    if cf.has_instance_filters && !instance_passes_ancestor_filters(world, id, cf, &mut path) {
                        continue;
                    }
                } else if !filtered_in_world(world, id, class_name(), cf, &mut path)? {
                    continue;
                }
                // Replicated hulls fit the cached bounds. Decode only after
                // the ray and instance filters have accepted this candidate.
                if part_class == PartClass::TriangleMesh && has_physical_config(world,id) {
                    if cast_hulls(id, &mut cur_limit, &mut ray_aabb, &mut best, work)? { return Ok(RayScan::Blocked); }
                    continue;
                }
                let delta = [
                    origin[0] - pose.pos[0],
                    origin[1] - pose.pos[1],
                    origin[2] - pose.pos[2],
                ];
                let (local_o, local_d) = if pose.is_identity {
                    (delta, direction)
                } else {
                    (mul_t(pose.rot, delta), mul_t(pose.rot, direction))
                };
                if cf.require_clear_origin && contains_probe(origin, pose.pos, pose.rot, pose.half(), pose.shape) {
                    return Ok(RayScan::Blocked);
                }
                let Some((distance, local_normal)) =
                    ray_primitive(local_o, local_d, collision_half(pose.half(), pose.shape), pose.shape, cur_limit)
                else {
                    continue;
                };
                if leaves_part(local_normal, local_d) {
                    continue;
                }
                if better(distance, id, &best) {
                    let normal = if pose.is_identity {
                        local_normal
                    } else {
                        [
                            pose.rot[0] * local_normal[0]
                                + pose.rot[1] * local_normal[1]
                                + pose.rot[2] * local_normal[2],
                            pose.rot[3] * local_normal[0]
                                + pose.rot[4] * local_normal[1]
                                + pose.rot[5] * local_normal[2],
                            pose.rot[6] * local_normal[0]
                                + pose.rot[7] * local_normal[1]
                                + pose.rot[8] * local_normal[2],
                        ]
                    };
                    cur_limit = distance;
                    ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);
                    best = Some((distance, id, normal, None));
                }
            }
            FastCull::Fallback => {
                if !in_ray_root(world, id, root, &mut first_parent, &mut membership, &mut root_work)? {
                    continue;
                }
                if !filtered_in_world(world, id, class_name(), cf, &mut path)? {
                    continue;
                }
                if part_class == PartClass::Terrain {
                    if cf.require_clear_origin && terrain_voxels::solid_at(ctx, world, id, origin) {
                        return Ok(RayScan::Blocked);
                    }
                    let mut blocked = false;
                    let hit = ray_terrain(
                        ctx, world, id, terrain_geometry(world, id).ok().as_deref(),
                        origin, direction, cur_limit, cf.ignore_water,
                        cf.require_clear_origin.then_some(&mut blocked), work,
                    )?;
                    if blocked { return Ok(RayScan::Blocked); }
                    if let Some((distance, normal, material)) = hit {
                        if better(distance, id, &best) {
                            let material = if material.is_null() { plastic_material() } else { material };
                            cur_limit = distance;
                            ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);
                            best = Some((distance, id, normal, Some(material)));
                        }
                    }
                    continue;
                }

                let size = point(&world::get_property_from_world(world, id, "Size")?)?;
                let Some(frame) = query_frame(world, id) else { continue };
                let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
                if part_class == PartClass::TriangleMesh {
                    let fidelity = FixedGeometry::ray_fidelity(ctx, id);
                    // Explicit boxes and missing geometry share the ordinary
                    // oriented primitive path below.
                    if fidelity != Some(2) {
                        if let Ok(data) = world::get_property_from_world(world, id, "CollisionGeometry") {
                            let mut blocked = false;
                            let check = cf.require_clear_origin.then_some(&mut blocked);
                            let hit = if fidelity == Some(1) {
                                FixedGeometry::ray_hull(ctx, id, origin, direction, cur_limit, work, check)?
                            } else {
                                ray_mesh(ctx, id, &data, origin, direction, cur_limit, true, check, work)?
                            };
                            if blocked { return Ok(RayScan::Blocked); }
                            if let Some((distance, normal)) = hit.filter(|(d, _)| better(*d, id, &best)) {
                                cur_limit = distance;
                                ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);
                                let material = world::local_fields(world, id)
                                    .and_then(|fields| fields.get("Material"))
                                    .or_else(|| data.get("material")).cloned();
                                best = Some((distance, id, normal, material));
                            }
                            continue;
                        }
                    }
                }

                let ext = obb_world_extents(&frame.rotation, half, false);
                if !ray_aabb.overlaps_center_extents(frame.position, ext) {
                    continue;
                }
                if part_class == PartClass::TriangleMesh && has_physical_config(world,id) {
                    if cast_hulls(id, &mut cur_limit, &mut ray_aabb, &mut best, work)? { return Ok(RayScan::Blocked); }
                    continue;
                }
                let delta = [
                    origin[0] - frame.position[0],
                    origin[1] - frame.position[1],
                    origin[2] - frame.position[2],
                ];
                let local_o = mul_t(frame.rotation, delta);
                let local_d = mul_t(frame.rotation, direction);
                let shape = read_part_shape_fast(world, id, part_class, ShapeMode::Lenient)
                    .unwrap_or(1);
                if cf.require_clear_origin && contains_probe(origin, frame.position, frame.rotation, half, shape) {
                    return Ok(RayScan::Blocked);
                }
                let Some((distance, local_normal)) =
                    ray_primitive(local_o, local_d, collision_half(half, shape), shape, cur_limit)
                else {
                    continue;
                };
                if leaves_part(local_normal, local_d) {
                    continue;
                }
                if better(distance, id, &best) {
                    let normal = [
                        frame.rotation[0] * local_normal[0]
                            + frame.rotation[1] * local_normal[1]
                            + frame.rotation[2] * local_normal[2],
                        frame.rotation[3] * local_normal[0]
                            + frame.rotation[4] * local_normal[1]
                            + frame.rotation[5] * local_normal[2],
                        frame.rotation[6] * local_normal[0]
                            + frame.rotation[7] * local_normal[1]
                            + frame.rotation[8] * local_normal[2],
                    ];
                    cur_limit = distance;
                    ray_aabb = WorldAabb::from_ray(origin, direction, cur_limit);
                    best = Some((distance, id, normal, None));
                }
            }
        }
    }

    Ok(RayScan::Clear(best.map(|(distance, id, normal, material)| RayPick {
        distance,
        id: id.to_owned(),
        normal,
        material,
    })))
}

fn raycast(lua: &Lua, ctx: &WorldRef, root: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let arg_len = args.len();
    if !(2..=3).contains(&arg_len) {
        return Err(err(
            "Raycast expects origin, direction and optional RaycastParams",
        ));
    }
    let mut iter = args.into_iter();
    let arg0 = iter.next().unwrap();
    let arg1 = iter.next().unwrap();
    let arg2 = iter.next();

    // Roblox (checked on a server): a NaN or infinite origin or direction
    // gives nil, and a ray longer than 15000 studs is cut there (a hit at
    // 13988 studs is reported, one at 15988 is not) with no error.
    let origin = read_vec_any(&arg0)?;
    let mut direction = read_vec_any(&arg1)?;
    if !finite3(&origin) || !finite3(&direction) {
        return Ok(single_return(Value::Nil));
    }
    let full_length = direction[0].hypot(direction[1]).hypot(direction[2]);
    if full_length == 0. || !full_length.is_finite() {
        return Ok(single_return(Value::Nil));
    }
    let filter = if let Some(value) = arg2.as_ref().filter(|v| !matches!(v, Value::Nil)) {
        if !misc_values::query_params_belongs_to(value, ctx) {
            return Err(err("RaycastParams belongs to another world"));
        }
        let config =
            misc_values::spatial_config(value).ok_or_else(|| err("RaycastParams expected"))?;
        if config.overlap {
            return Err(err("RaycastParams expected"));
        }
        query_filter(config).0
    } else {
        Filter::default()
    };
    let length = full_length.min(MAX_DISTANCE);
    if filter.margin != 0. {
        part_queries::validate_root(ctx, root, "Raycast")?;
        // A ray has no intrinsic size for SizeGradient to scale.
        let radius = filter.margin;
        let filter = Filter { margin: 0., size_gradient: 0., ..filter };
        // Reuse the sphere geometry, but clip displacement using the ray limit.
        let displacement = scale3(direction, length / full_length);
        return part_queries::sweep_sphere(lua, ctx, root, origin, radius, displacement, length, filter);
    }
    for x in &mut direction {
        *x /= full_length
    }
    let best = {
        let world = ctx.borrow();
        part_queries::validate_root_in_world(&world, root, "Raycast")?;
        if world.nodes.len() > MAX_CANDIDATES {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let groups = if filter.brute_force {
            None
        } else {
            Some(query_groups(&world, root)?)
        };
        let mut work = 0usize;
        cast_ray_in_world(
            ctx,
            &world,
            root,
            origin,
            direction,
            length,
            &filter,
            groups.as_deref(),
            &mut work,
        )?.map(|pick| pick.resolve(&world))
    };

    let value = if let Some(RayPick {
        distance,
        id,
        normal,
        material,
    }) = best
    {
        let p = [
            origin[0] + direction[0] * distance,
            origin[1] + direction[1] * distance,
            origin[2] + direction[2] * distance,
        ];
        if !p
            .iter()
            .all(|x| x.is_finite() && x.abs() <= f32::MAX as f64)
        {
            return Err(err("ray position exceeds finite Vector3 range"));
        }
        Value::UserData(lua.create_userdata(Hit {
            world: Rc::downgrade(ctx),
            id,
            position: [p[0] as f32, p[1] as f32, p[2] as f32],
            normal: [normal[0] as f32, normal[1] as f32, normal[2] as f32],
            distance,
            material,
        })?)
    } else {
        Value::Nil
    };
    Ok(single_return(value))
}

pub(crate) struct SensorPose<'a> {
    pub id: &'a str,
    pub owner: usize,
    pub member: usize,
    pub pos: [f64; 3],
    pub rot: [f64; 9],
    pub radius: f64,
}

#[derive(Default)]
pub(crate) struct SensorScene<'a> {
    pub poses: Vec<SensorPose<'a>>,
    pub displaced: std::collections::HashSet<&'a str, foldhash::fast::RandomState>,
    ladder_meshes: RefCell<LadderMeshes>,
}

// One scene spans the controller substeps of one solve. Only local geometry
// is stable across those probes; poses and face intersections change.
#[derive(Default)]
struct LadderMeshes {
    entries: std::collections::HashMap<Box<str>, Option<Rc<FixedGeometry>>>,
    bytes: usize,
}

#[cfg(test)]
thread_local! {
    pub(crate) static LADDER_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl SensorScene<'_> {
    fn ladder_mesh(&self, ctx: &WorldRef, id: &str) -> Option<Rc<FixedGeometry>> {
        const LIMIT: usize = 1024 * 1024;
        let mut cache = self.ladder_meshes.borrow_mut();
        if let Some(entry) = cache.entries.get(id) {
            return entry.clone();
        }
        #[cfg(test)]
        LADDER_DECODES.with(|n| n.set(n.get()+1));
        let mut mesh = FixedGeometry::local(ctx,id);
        if cache.entries.len() >= 64 { return mesh.map(Rc::new); }
        let remaining = LIMIT - cache.bytes;
        if let Some(mesh) = &mut mesh {
            if mesh.contact_piece_count() > 64 { mesh.index_triangles(remaining); }
        }
        let bytes = mesh.as_ref().map_or(0, FixedGeometry::cache_reservation);
        let mesh = mesh.map(Rc::new);
        if bytes <= remaining {
            cache.entries.insert(id.into(), mesh.clone());
            cache.bytes += bytes;
        }
        mesh
    }
}

// Owned only for the duration of a probe or a single controller solve.
// No graph membership or collision masks survive edits between frames.
pub(crate) struct SensorFilter {
    filter: Filter,
    groups: Rc<GroupTable>,
}

pub(crate) fn sensor_exclusions(ctx: &WorldRef, root: &str, part: &str) -> mlua::Result<Vec<String>> {
    let mut exclude = super::joint_graph::Graph::build(ctx, super::joint_graph::Scope::Rigid)?
        .connected(part, true)?;
    exclude.push(part.to_owned());
    let w = ctx.borrow();
    if w.nodes.class_count(&["NoCollisionConstraint"]) != 0 {
        // Only the original assembly participates in pair checks. Exclusions
        // are not transitive through a second NoCollisionConstraint.
        let members: std::collections::HashSet<_> = exclude.iter().map(String::as_str).collect();
        let mut blocked = Vec::new();
        let mut membership = std::collections::HashMap::new();
        let mut work = 0;
        for id in w.nodes.matching_class_ids(|c| c == "NoCollisionConstraint") {
            if !in_root_fast(&w, id, root, &mut membership, &mut work)? {
                continue;
            }
            let read = |key| world::get_property_from_world(&w, id, key).ok();
            if read("Enabled").and_then(|v| v.as_bool()) == Some(false) {
                continue;
            }
            let endpoint = |key| read(key).as_ref().and_then(world::ref_id);
            if let (Some(a), Some(b)) = (endpoint("Part0"), endpoint("Part1")) {
                let other = match (members.contains(a.as_str()), members.contains(b.as_str())) {
                    (true, false) => b,
                    (false, true) => a,
                    _ => continue,
                };
                if w.nodes.is_live(&other) {
                    blocked.push(other);
                }
            }
        }
        exclude.extend(blocked);
    }
    Ok(exclude)
}

pub(crate) fn sensor_filter(ctx: &WorldRef, root: &str, part: &str) -> mlua::Result<SensorFilter> {
    let exclude = sensor_exclusions(ctx, root, part)?;
    let world = ctx.borrow();
    let groups = query_groups(&world, root)?;
    let group = read_collision_group_cow(&world, part, world.nodes.class_name(part).unwrap_or("Part"), &groups);
    let filter = Filter {
        exclude: if exclude.len() > 8 {
            FilterIds::Shared(exclude.into())
        } else {
            exclude.into()
        },
        ignore_water: true,
        respect_collide: true,
        collision_group: if group == "Default" { "Default".into() } else { group.into_owned().into() },
        ..Filter::default()
    };
    Ok(SensorFilter { filter, groups })
}

impl SensorFilter {
    // Rule out remaining contacts with one conservative query over the foot.
    // Unknown bounds (including terrain) still require individual rays.
    pub(crate) fn may_have_floor(
        &self, ctx: &WorldRef, low: [f64;3], high: [f64;3],
        moving: Option<(&SensorScene<'_>,usize)>,
    ) -> bool {
        if self.filter.collision_group != "Default" { return true; }
        let bounds = WorldAabb { low, high };
        if let Some((scene,owner)) = moving {
            if scene.poses.iter().any(|p| p.owner != owner
                && bounds.overlaps_center_extents(p.pos,[p.radius;3])) {
                return true;
            }
        }
        let world = ctx.borrow();
        // A split mesh may not have cast a center ray. Refresh before
        // selecting its footprint; this is an epoch check on a warm cache.
        RayCache::refresh(&world);
        let windowed = RayCache::select_window(&world,bounds,false);
        let cache = world.ray_cache.borrow();
        let mut candidates = cache.candidates(windowed);
        candidates.any(|row| {
            if row.flags & PREP_POSE != 0 && !bounds.overlaps_center_extents(row.pos,row.ext) {
                return false;
            }
            if moving.is_some_and(|(scene,_)| scene.displaced.contains(row.id.as_ref())) {
                return false;
            }
            match &self.filter.exclude {
                FilterIds::Local(ids) => !ids.iter().any(|id| id == row.id.as_ref()),
                FilterIds::Shared(ids) => !ids.contains_id(&row.id),
            }
        })
    }

    pub(crate) fn exclude_character(&mut self, character: String) {
        self.filter.legacy.push(character);
    }
}

// Footprint corners can reach into walls beyond the character capsule.
// Match the controller's containment test after ray and collision filtering.
fn contains_probe(origin: [f64; 3], center: [f64; 3], rotation: [f64; 9], half: [f64; 3], shape: i64) -> bool {
    if shape == 5 {
        let p = mul_t(rotation, sub3(origin, center));
        let (cap, span) = part_mass_properties::capsule_dimensions(scale3(half, 2.));
        let q = [p[0]/half[0], (p[1].abs()-span).max(0.)/cap, p[2]/half[2]];
        return dot3(q, q) <= 1.;
    }
    use crate::collision_world::{Collider, ShapeKind};
    Collider::from_half(ShapeKind::of("Part", Some(shape)), center, rotation, half, false).contains(origin)
}

// Intersect each triangle with the vertical plane of the scan. In that
// plane the coordinates are ray distance and starting height, even when
// the sensor looks uphill. Only keep the segment within the ray's reach.
fn ladder_face_cuts(face: [[f64;3];3], origin: [f64;3], dir: [f64;3], reach: f64,
    cut: &mut impl FnMut(f64) -> bool) -> bool {
    let horizontal = dir[0]*dir[0] + dir[2]*dir[2];
    if horizontal < 1e-16 { return true; }
    let points = face.map(|p| {
        let x = p[0]-origin[0];
        let z = p[2]-origin[2];
        let t = (x*dir[0]+z*dir[2])/horizontal;
        [x*dir[2]-z*dir[0], t, p[1]-t*dir[1]]
    });
    let mut first = None;
    for i in 0..3 {
        let a = points[i];
        let b = points[(i+1)%3];
        if (a[0] < 0.) == (b[0] < 0.) { continue; }
        let u = a[0]/(a[0]-b[0]);
        let t = a[1]+u*(b[1]-a[1]);
        let y = a[2]+u*(b[2]-a[2]);
        if let Some((t0,y0)) = first {
            if (t < 0. && t0 < 0.) || (t > reach && t0 > reach) { return true; }
            if t == t0 { return cut(y0) && cut(y); }
            let height = |d: f64| y0+(y-y0)*((d.clamp(0.,reach)-t0)/(t-t0));
            return cut(height(t0)) && cut(height(t));
        }
        first = Some((t,y));
    }
    true
}

/// Split ladder scans at nearby part boundaries. The caller's
/// regular grid still samples curved surfaces and gaps inside mesh bounds.
/// Also report whether a truss could intersect this scan. If the boundary
/// budget runs out, unseen candidates can still include a truss.
/// Return zero cuts when no eligible geometry can intersect the scan.
pub(crate) fn ladder_cuts(
    ctx: &WorldRef, root: &str, query: &SensorFilter, origin: [f64; 3], dir: [f64; 3], reach: f64,
    moving: Option<(&SensorScene<'_>, usize)>, cuts: &mut [f64], mut n: usize,
) -> mlua::Result<(usize, bool)> {
    let world = ctx.borrow();
    let mut cf = CompiledFilter::new(&query.filter, Some(&query.groups))?;
    cf.exact_exclude = true;
    let mut membership = std::collections::HashMap::new();
    let mut first_parent = None;
    let mut root_work = 0;
    let mut path = FilterPath::default();
    let any_truss = world.nodes.class_count(&["TrussPart"]) != 0;
    RayCache::refresh(&world);
    let mut bounds = WorldAabb::from_ray(origin, dir, reach);
    bounds.high[1] += cuts[n-1] - origin[1];
    let window = RayCache::select_window(&world, bounds, false);
    let cache = world.ray_cache.borrow();
    let mut nearby = false;
    // Some collision group queries bypass the spatial window during casts.
    // Keep their regular samples even if the window has no candidates.
    let mut needs_samples = cf.blocks_fast_cull();
    let mut add = |row: &CachedPart, pos: [f64;3], rot: [f64;9], ext: [f64;3], displaced: bool| -> mlua::Result<bool> {
        if !query_geometry_available(&world, row) { return Ok(true); }
        if row.flags & PREP_POSE != 0 && (!bounds.overlaps_center_extents(pos, ext)
            || !crate::humanoid_motion::ladder_strip_overlaps(origin, dir, pos, ext))
        {
            return Ok(true);
        }
        let class = world.nodes.class_name(&row.id).unwrap_or_default();
        if !in_ray_root(&world, &row.id, root, &mut first_parent, &mut membership, &mut root_work)?
            || !filtered_in_world(&world, &row.id, class, &cf, &mut path)? {
            return Ok(true);
        }
        needs_samples = true;
        nearby |= class == "TrussPart";
        if row.part_class() == PartClass::TriangleMesh && moving_mesh(&world, &row.id) {
            let (pos,rot) = if displaced || row.flags & PREP_POSE != 0 {
                (pos,rot)
            } else {
                let Some(frame) = query_frame(&world, &row.id) else { return Ok(true) };
                let half = scale3(point(&world::get_property_from_world(&world,&row.id,"Size")?)?,0.5);
                if !bounds.overlaps_center_extents(frame.position, obb_world_extents(&frame.rotation,half,false)) {
                    return Ok(true);
                }
                (frame.position,frame.rotation)
            };
            let single;
            let shared;
            let mesh = if let Some((scene,_)) = moving {
                shared = scene.ladder_mesh(ctx, &row.id);
                shared.as_deref()
            } else {
                single = FixedGeometry::local(ctx, &row.id);
                single.as_ref()
            };
            if let Some(mesh) = mesh {
                let mut room = true;
                let transform = |v: [f64;3]| std::array::from_fn(|i|
                    pos[i]+rot[i*3]*v[0]+rot[i*3+1]*v[1]+rot[i*3+2]*v[2]);
                let center = scale3(add3(bounds.low,bounds.high),0.5);
                let half = scale3(sub3(bounds.high,bounds.low),0.5);
                let local = mul_t(rot,sub3(center,pos));
                let extent = std::array::from_fn(|i|
                    rot[i].abs()*half[0]+rot[3+i].abs()*half[1]+rot[6+i].abs()*half[2]);
                if mesh.walk_faces(sub3(local,extent),add3(local,extent),1e-7, |face| {
                    if room {
                        room = ladder_face_cuts(face.map(transform),origin,dir,reach,
                            &mut |y| crate::humanoid_motion::insert_ladder_cut(cuts,&mut n,y));
                    }
                }) { return Ok(room); }
            }
        }
        if row.flags & PREP_POSE == 0 {
            return Ok(true);
        }
        let mut cut = |y| crate::humanoid_motion::insert_ladder_cut(cuts, &mut n, y);
        if matches!(row.shape,3|4) {
            use crate::collision_world::{Collider, ShapeKind};
            let wedge = Collider::from_half(ShapeKind::of("Part",Some(row.shape)),
                pos,rot,scale3(row.size,0.5),false);
            return Ok(wedge.wedge_scan(origin,dir,reach,cut));
        }
        if row.shape == 0 {
            return Ok(crate::humanoid_motion::ball_rung(
                origin,dir,reach,pos,scale3(row.size,0.5),cut));
        }
        if row.shape == 5 {
            return Ok(crate::humanoid_motion::capsule_rung(
                origin,dir,reach,pos,rot,scale3(row.size,0.5),cut));
        }
        if row.shape == 2 {
            if let Some(mut edges) = crate::humanoid_motion::cylinder_rung(
                origin,dir,reach,pos,rot,scale3(row.size,0.5))
            {
                return Ok(edges.all(cut));
            }
        }
        Ok(if dir[1] != 0. || rot[3].abs().max(rot[5].abs()) > 1e-7 {
            crate::humanoid_motion::rung_faces(origin, dir, reach, pos, rot, scale3(row.size, 0.5))
                .flatten().all(cut)
        } else {
            cut(pos[1]-ext[1]) && cut(pos[1]+ext[1])
        })
    };
    if let Some((scene, owner)) = moving {
        for pose in &scene.poses {
            if pose.owner == owner { continue; }
            if !bounds.overlaps_center_extents(pose.pos, [pose.radius;3]) { continue; }
            let Some(i) = cache.find(pose.id) else { continue };
            let row = &cache.parts[i];
            if !add(row, pose.pos, pose.rot, obb_world_extents(&pose.rot, scale3(row.size, 0.5), false), true)? {
                return Ok((n, any_truss));
            }
        }
    }
    for row in cache.candidates(window) {
        if moving.is_some_and(|(s,_)| s.displaced.contains(row.id.as_ref())) {
            continue;
        }
        if !add(row, row.pos, row.rotation(), row.ext, false)? { return Ok((n, any_truss)); }
    }
    Ok((if needs_samples { n } else { 0 }, nearby))
}

// A streamed part can enter the hierarchy before its spatial fields arrive.
// Skip these candidates until the next update. Keep terrain, validated fast poses,
// and present-but-malformed fields on their normal paths.
fn query_geometry_available(world: &world::World, row: &CachedPart) -> bool {
    row.flags & PREP_POSE != 0 || row.part_class() == PartClass::Terrain
        || *row.geometry_ready.get_or_init(|| {
            ["Size", "CFrame"].iter().all(|key| {
                world::get_property_from_world(world, &row.id, key).is_ok()
            })
        })
}

/// Share the compiled filter and geometry budget across a sensor's full
/// footprint or vertical ladder scan.
pub(crate) fn sensor_rays<'a>(
    ctx: &'a WorldRef, root: &'a str, query: &'a SensorFilter, length: f64,
    moving: Option<(&'a SensorScene<'a>, usize)>,
) -> mlua::Result<impl FnMut([f64; 3], [f64; 3], bool) -> mlua::Result<Option<RayPick<i64>>> + 'a> {
    let world = ctx.borrow();
    let mut cf = CompiledFilter::new(&query.filter, Some(&query.groups))?;
    // Assembly membership and collision pairs name individual parts.
    // Only a character exclusion should extend to descendants.
    cf.exact_exclude = true;
    let mut work = 0;
    Ok(move |origin, direction, corner| {
        cf.require_clear_origin = corner;
        let RayScan::Clear(mut hit) = cast_ray_selected(ctx, &world, root, origin, direction, length.min(MAX_DISTANCE),
            &cf, &mut work, |p| moving.is_none_or(|(scene, _)| !scene.displaced.contains(p.id.as_ref()))
                && query_geometry_available(&world, p))?
        else { return Ok(None) };
        if let Some((scene, owner)) = moving.filter(|_| !cf.impossible) {
            // Map the ray into each moving part's original frame. This keeps
            // mesh, wedge, group and material tests identical to a world ray.
            let cache = world.ray_cache.borrow();
            let bounds = WorldAabb::from_ray(origin, direction, length.min(MAX_DISTANCE));
            for pose in &scene.poses {
                if pose.owner == owner { continue; }
                if !bounds.overlaps_center_extents(pose.pos, [pose.radius; 3]) { continue; }
                let Some(i) = cache.find(pose.id) else { continue };
                let row = &cache.parts[i];
                if !query_geometry_available(&world, row) { continue; }
                let rotate = |r: [f64; 9], v: [f64; 3]| {
                    std::array::from_fn(|j| r[j*3]*v[0]+r[j*3+1]*v[1]+r[j*3+2]*v[2])
                };
                // Detailed meshes use fallback rows. Their pose fields can
                // be empty or left over from before a geometry change.
                let (old_pos, old_rot) = if row.flags & PREP_POSE != 0 {
                    (row.pos, row.rotation())
                } else {
                    let Some(frame) = query_frame(&world, pose.id) else { continue };
                    (frame.position, frame.rotation)
                };
                let into_old = |v| rotate(old_rot, mul_t(pose.rot, v));
                let start = add3(old_pos, into_old(sub3(origin, pose.pos)));
                let limit = hit.as_ref().map_or(length.min(MAX_DISTANCE), |h| h.distance);
                let RayScan::Clear(candidate) = cast_ray_rows(ctx, &world, root, start,
                    into_old(direction), limit, &cf, &mut work, std::iter::once(row))?
                else { return Ok(None) };
                if let Some(mut candidate) = candidate {
                    if hit.as_ref().is_none_or(|h| candidate.distance < h.distance
                        || (candidate.distance == h.distance && candidate.id < h.id)) {
                        candidate.normal = rotate(pose.rot, mul_t(old_rot, candidate.normal));
                        hit = Some(candidate);
                    }
                }
            }
        }
        Ok(hit.map(|h| h.resolve(&world)))
    })
}

/// Pick the nearest part along a world ray without needing a Luau VM. Used by
/// the local pointer/mouse pipeline. Returns `None` when nothing is hit.
pub(crate) fn pick_ray(
    ctx: &WorldRef,
    root: &str,
    origin: [f64; 3],
    direction: [f64; 3],
    length: f64,
    exclude: &[String],
) -> mlua::Result<Option<RayPick<()>>> {
    if length <= 0. || length > MAX_DISTANCE {
        return Ok(None);
    }
    let mut unit = direction;
    let len = unit[0].hypot(unit[1]).hypot(unit[2]);
    if len == 0. || !len.is_finite() {
        return Ok(None);
    }
    for v in &mut unit {
        *v /= len;
    }
    let filter = Filter {
        exclude: exclude.to_vec().into(),
        ..Filter::default()
    };
    let world = ctx.borrow();
    if world.nodes.len() > MAX_CANDIDATES {
        return Err(err("ray query geometry work limit exceeded"));
    }
    let groups = query_groups(&world, root).ok();
    let mut work = 0usize;
    cast_ray_in_world(
        ctx,
        &world,
        root,
        origin,
        unit,
        length,
        &filter,
        groups.as_deref(),
        &mut work,
    ).map(|pick| pick.map(|p| RayPick {
        id: p.id, normal: p.normal, distance: p.distance, material: (),
    }))
}

/// Legacy `FindPartOnRay*` family. Returns hit part, position, normal and
/// material in the historic multi-return shape, using the real raycast.
fn legacy_ray(
    lua: &Lua,
    ctx: &WorldRef,
    root: &str,
    args: MultiValue,
    mode: &str,
) -> mlua::Result<MultiValue> {
    part_queries::validate_root(ctx, root, "legacy ray")?;
    let parse_instance_table = |v: &Value| -> mlua::Result<Vec<String>> {
        let Value::Table(list) = v else {
            return Err(err("legacy ray filter requires an array of Instances"));
        };
        let mut out = Vec::new();
        for i in 1..=4097 {
            let item: Value = list.raw_get(i)?;
            if matches!(item, Value::Nil) {
                break;
            }
            if i > 4096 {
                return Err(err("legacy ray filter limit exceeded"));
            }
            let id = world::instance_id_in(&item, ctx)
                .ok_or_else(|| err("legacy ray filter belongs to another world"))?;
            out.push(id);
        }
        Ok(out)
    };
    let is_whitelist = matches!(mode, "FindPartOnRayWithWhitelist" | "FindPartOnRayWithWhiteList");
    let is_ignore_list = mode == "FindPartOnRayWithIgnoreList";
    let (origin, direction, mut filter) = match args.front() {
        Some(Value::UserData(ud)) => {
            let ray = *ud.borrow::<super::misc_values::Ray>()?;
            let origin = ray.origin.map(f64::from);
            let direction = ray.direction.map(f64::from);
            let mut filter = Filter::default();
            if is_whitelist {
                let list = args
                    .get(1)
                    .ok_or_else(|| err("FindPartOnRayWithWhitelist requires a filter table"))?;
                filter.include = parse_instance_table(list)?.into();
                filter.include_active = true;
                if let Some(Value::Boolean(v)) = args.get(2) {
                    filter.ignore_water = *v;
                }
            } else if is_ignore_list {
                let list = args
                    .get(1)
                    .ok_or_else(|| err("FindPartOnRayWithIgnoreList requires a filter table"))?;
                filter.exclude = parse_instance_table(list)?.into();
                if let Some(Value::Boolean(v)) = args.get(3) {
                    filter.ignore_water = *v;
                }
            } else {
                if let Some(v) = args.get(1).filter(|v| !matches!(v, Value::Nil)) {
                    if let Value::Table(_) = v {
                        filter.exclude = parse_instance_table(v)?.into();
                    } else {
                        let id = world::instance_id_in(v, ctx)
                            .ok_or_else(|| err("ignored Instance belongs to another world"))?;
                        filter.exclude.push(id);
                    }
                }
                if let Some(Value::Boolean(v)) = args.get(3) {
                    filter.ignore_water = *v;
                }
            }
            (origin, direction, filter)
        }
        Some(a) => {
            let origin = read_vec(a)?;
            let Some(b) = args.get(1) else {
                return Err(err("legacy ray requires a direction"));
            };
            let direction = read_vec(b)?;
            (origin, direction, Filter::default())
        }
        None => return Err(err("legacy ray requires a Ray")),
    };
    let length = direction[0].hypot(direction[1]).hypot(direction[2]);
    // A miss returns nil, the ray's end, a zero normal and Air, as Roblox does: scripts
    // use the end point whether or not something was hit.
    let miss = |lua: &Lua, end: [f64; 3]| -> mlua::Result<MultiValue> {
        let air = super::enums::enum_item(lua, "Material", "Air")?;
        Ok(MultiValue::from_vec(vec![
            Value::Nil,
            Value::Vector(Vector::new(end[0] as f32, end[1] as f32, end[2] as f32)),
            Value::Vector(Vector::new(0.0, 0.0, 0.0)),
            Value::UserData(air),
        ]))
    };
    let end = [origin[0] + direction[0], origin[1] + direction[1], origin[2] + direction[2]];
    if length == 0. || !length.is_finite() {
        return if end.iter().all(|v| v.is_finite()) { miss(lua, end) } else { Ok(single_return(Value::Nil)) };
    }
    // Roblox (checked on a server): a longer legacy ray is no error. It finds
    // hits within its first 15000 studs only, and a miss still reports the
    // ray's full end (a 40000-stud miss ends 40000 studs out).
    let unit = [
        direction[0] / length,
        direction[1] / length,
        direction[2] / length,
    ];
    let length = length.min(MAX_DISTANCE);
    let pick = {
        let world = ctx.borrow();
        if world.nodes.len() > MAX_CANDIDATES {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let mut work = 0usize;
        let groups = query_groups(&world, root).ok();
        let mut pick = cast_ray_in_world(
            ctx,
            &world,
            root,
            origin,
            unit,
            length,
            &filter,
            groups.as_deref(),
            &mut work,
        )?;
        if filter.ignore_water {
            while let Some(found) = pick.as_ref() {
                let water = world::get_property_from_world(&world, &found.id, "Material")
                    .ok()
                    .is_some_and(|v| {
                        v.get("$enum").and_then(|v| v.get("name")).and_then(Json::as_str) == Some("Water")
                            || v.get("$enum").and_then(|v| v.get("value")).and_then(Json::as_i64) == Some(2048)
                    });
                if !water {
                    break;
                }
                filter.exclude.push(found.id.clone());
                pick = cast_ray_in_world(
                    ctx,
                    &world,
                    root,
                    origin,
                    unit,
                    length,
                    &filter,
                    groups.as_deref(),
                    &mut work,
                )?;
            }
        }
        pick.map(|p| {
            let number = p.material_number(&world);
            (p, number)
        })
    };
    let Some((found, number)) = pick else {
        return miss(lua, end);
    };
    let position = [
        origin[0] + unit[0] * found.distance,
        origin[1] + unit[1] * found.distance,
        origin[2] + unit[2] * found.distance,
    ];
    // Same canonical object as the value codec, without constructing
    // and decoding a temporary JSON enum on every hit.
    let material = material_item(lua, number)?;
    Ok(MultiValue::from_vec(vec![
        world::instance(lua, ctx, &found.id)?,
        Value::Vector(Vector::new(
            position[0] as f32,
            position[1] as f32,
            position[2] as f32,
        )),
        Value::Vector(Vector::new(
            found.normal[0] as f32,
            found.normal[1] as f32,
            found.normal[2] as f32,
        )),
        Value::UserData(material),
    ]))
}

fn find_part_on_ray(l: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    legacy_ray(l, c, i, a, "FindPartOnRay")
}
fn find_part_on_ray_with_ignore_list(
    l: &Lua,
    c: &WorldRef,
    i: &str,
    a: MultiValue,
) -> mlua::Result<MultiValue> {
    legacy_ray(l, c, i, a, "FindPartOnRayWithIgnoreList")
}
fn find_part_on_ray_with_whitelist(
    l: &Lua,
    c: &WorldRef,
    i: &str,
    a: MultiValue,
) -> mlua::Result<MultiValue> {
    legacy_ray(l, c, i, a, "FindPartOnRayWithWhitelist")
}
fn find_part_on_ray_lower(l: &Lua, c: &WorldRef, i: &str, a: MultiValue) -> mlua::Result<MultiValue> {
    legacy_ray(l, c, i, a, "findPartOnRay")
}
fn axes(c: &CFrameValue) -> [[f64; 3]; 3] {
    [
        [c.rotation[0], c.rotation[3], c.rotation[6]],
        [c.rotation[1], c.rotation[4], c.rotation[7]],
        [c.rotation[2], c.rotation[5], c.rotation[8]],
    ]
}
fn axes_rot(rot: &[f64; 9]) -> [[f64; 3]; 3] {
    [
        [rot[0], rot[3], rot[6]],
        [rot[1], rot[4], rot[7]],
        [rot[2], rot[5], rot[8]],
    ]
}
fn boxes_overlap_with_axes(
    a_pos: [f64; 3],
    aa: [[f64; 3]; 3],
    ah: [f64; 3],
    b_pos: [f64; 3],
    bb: [[f64; 3]; 3],
    bh: [f64; 3],
) -> bool {
    let delta = [
        b_pos[0] - a_pos[0],
        b_pos[1] - a_pos[1],
        b_pos[2] - a_pos[2],
    ];
    let dot = |x: [f64; 3], y: [f64; 3]| x[0] * y[0] + x[1] * y[1] + x[2] * y[2];
    let separated = |axis: [f64; 3]| {
        let ra = ah[0] * dot(axis, aa[0]).abs()
            + ah[1] * dot(axis, aa[1]).abs()
            + ah[2] * dot(axis, aa[2]).abs();
        let rb = bh[0] * dot(axis, bb[0]).abs()
            + bh[1] * dot(axis, bb[1]).abs()
            + bh[2] * dot(axis, bb[2]).abs();
        dot(axis, delta).abs() > ra + rb
    };
    for axis in aa {
        if separated(axis) {
            return false;
        }
    }
    for axis in bb {
        if separated(axis) {
            return false;
        }
    }
    for x in aa {
        for y in bb {
            let c = [
                x[1] * y[2] - x[2] * y[1],
                x[2] * y[0] - x[0] * y[2],
                x[0] * y[1] - x[1] * y[0],
            ];
            if separated(c) {
                return false;
            }
        }
    }
    true
}
fn boxes_overlap(a: &CFrameValue, ah: [f64; 3], b: &CFrameValue, bh: [f64; 3]) -> bool {
    boxes_overlap_with_axes(a.position, axes(a), ah, b.position, axes(b), bh)
}
#[cfg(test)]
fn sweep_box_box(
    moving: &CFrameValue,
    mh: [f64; 3],
    direction: [f64; 3],
    limit: f64,
    target: &CFrameValue,
    th: [f64; 3],
) -> Option<(f64, [f64; 3], [f64; 3])> {
    let ma = axes(moving);
    let ta = axes(target);
    let delta = [
        moving.position[0] - target.position[0],
        moving.position[1] - target.position[1],
        moving.position[2] - target.position[2],
    ];
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let mut axes = Vec::with_capacity(15);
    axes.extend(ma);
    axes.extend(ta);
    for a in ma {
        for b in ta {
            axes.push([
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ])
        }
    }
    let (mut enter, mut exit) = (f64::NEG_INFINITY, f64::INFINITY);
    let mut normal = [0.; 3];
    for mut axis in axes {
        let mag = axis[0].hypot(axis[1]).hypot(axis[2]);
        if mag < 1e-10 {
            continue;
        }
        for x in &mut axis {
            *x /= mag
        }
        let r1 = (0..3).map(|i| mh[i] * dot(axis, ma[i]).abs()).sum::<f64>();
        let r2 = (0..3).map(|i| th[i] * dot(axis, ta[i]).abs()).sum::<f64>();
        let radius = r1 + r2;
        let c = dot(delta, axis);
        let v = dot(direction, axis);
        if v == 0. {
            if c.abs() > radius {
                return None;
            }
            continue;
        }
        let t1 = (-radius - c) / v;
        let t2 = (radius - c) / v;
        let lo = t1.min(t2);
        let hi = t1.max(t2);
        if lo > enter {
            enter = lo;
            normal = if v > 0. {
                [-axis[0], -axis[1], -axis[2]]
            } else {
                axis
            }
        }
        exit = exit.min(hi);
        if enter > exit {
            return None;
        }
    }
    if enter <= 0. || enter > limit || !enter.is_finite() {
        return None;
    }
    let mut point = target.position;
    for i in 0..3 {
        let sign = if dot(ta[i], normal) >= 0. { 1. } else { -1. };
        for k in 0..3 {
            point[k] += ta[i][k] * th[i] * sign
        }
    }
    Some((enter, normal, point))
}
#[derive(Clone, Copy, Default)]
struct CastVertex {
    delta: [f64; 3],
    target: [f64; 3],
}
#[derive(Clone, Copy)]
struct CastSimplex {
    vertices: [CastVertex; 4],
    count: usize,
}
#[derive(Clone, Copy)]
struct CastWitness {
    delta: [f64; 3],
    target: [f64; 3],
    distance: f64,
}
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn sub3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn add3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn scale3(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn length3(a: [f64; 3]) -> f64 {
    a[0].hypot(a[1]).hypot(a[2])
}
/// Whether `length3(a)` is surely more than `limit`, told from the squared
/// length where that is certain: `length3` and the square round within a
/// few units in the last place, and the margin here is millions of them, so
/// this never says "longer" of a length that `length3` reads as `limit` or
/// less. Outside ordinary magnitudes (where squares underflow or overflow)
/// it says nothing. The two `hypot`s of each `length3` were most of what a
/// distance query cost (a fifth of Jailbreak's frame, its cars and debris
/// cast against the town).
fn surely_longer(a: [f64; 3], limit: f64) -> bool {
    (1e-100..=1e100).contains(&limit) && dot3(a, a) > limit * limit * (1. + 1e-9)
}
/// Whether `length3(a)` is surely less than `limit` (see `surely_longer`).
fn surely_shorter(a: [f64; 3], limit: f64) -> bool {
    (1e-100..=1e100).contains(&limit) && dot3(a, a) * (1. + 1e-9) < limit * limit
}
fn cast_weights(simplex: &CastSimplex, indices: &[usize]) -> Option<[f64; 4]> {
    let count = indices.len();
    let origin = simplex.vertices[indices[0]].delta;
    let mut basis = [[0.; 3]; 3];
    let mut upper = [[0.; 3]; 3];
    let mut rhs = [0.; 3];
    let mut weights = [0.; 4];
    for col in 0..count.saturating_sub(1) {
        let edge = sub3(simplex.vertices[indices[col + 1]].delta, origin);
        let mut residual = edge;
        for row in 0..col {
            upper[row][col] = dot3(basis[row], residual);
            residual = sub3(residual, scale3(basis[row], upper[row][col]))
        }
        upper[col][col] = length3(residual);
        // The edge's own length matters only when the residual is nearly none.
        if !surely_shorter(edge, upper[col][col] * 1e14) && upper[col][col] <= length3(edge) * 1e-14 {
            return None;
        }
        basis[col] = scale3(residual, 1. / upper[col][col]);
        rhs[col] = -dot3(basis[col], origin)
    }
    weights[0] = 1.;
    for row in (0..count.saturating_sub(1)).rev() {
        let mut value = rhs[row];
        for col in row + 1..count.saturating_sub(1) {
            value -= upper[row][col] * weights[col + 1]
        }
        weights[row + 1] = value / upper[row][row];
        weights[0] -= weights[row + 1]
    }
    if weights[..count].iter().any(|w| *w < -1e-12) {
        return None;
    }
    let mut total = 0.;
    for w in &mut weights[..count] {
        *w = w.max(0.);
        total += *w;
    }
    if total == 0. {
        return None;
    }
    for w in &mut weights[..count] {
        *w /= total
    }
    Some(weights)
}
fn reduce_simplex(simplex: &mut CastSimplex) -> CastWitness {
    let mut best = CastWitness {
        delta: [0.; 3],
        target: [0.; 3],
        distance: f64::INFINITY,
    };
    let original = *simplex;
    let mut reduced = CastSimplex {
        vertices: [CastVertex::default(); 4],
        count: 0,
    };
    for mask in 1..(1 << original.count) {
        let mut ids_buf = [0usize; 4];
        let mut id_len = 0usize;
        for i in 0..original.count {
            if mask & (1 << i) != 0 {
                ids_buf[id_len] = i;
                id_len += 1;
            }
        }
        let ids = &ids_buf[..id_len];
        let Some(weights) = cast_weights(&original, ids) else {
            continue;
        };
        let mut delta = [0.; 3];
        for (i, id) in ids.iter().enumerate() {
            delta = add3(delta, scale3(original.vertices[*id].delta, weights[i]));
        }
        // Most subsets lie farther out than the best one so far.
        if surely_longer(delta, best.distance) {
            continue;
        }
        let distance = length3(delta);
        if distance >= best.distance {
            continue;
        }
        let mut target = [0.; 3];
        for (i, id) in ids.iter().enumerate() {
            target = add3(target, scale3(original.vertices[*id].target, weights[i]))
        }
        best = CastWitness {
            delta,
            target,
            distance,
        };
        reduced.count = 0;
        for (i, id) in ids.iter().enumerate() {
            if weights[i] > 0. {
                reduced.vertices[reduced.count] = original.vertices[*id];
                reduced.count += 1
            }
        }
    }
    *simplex = reduced;
    best
}
fn cast_distance<S: Fn([f64; 3]) -> CastVertex>(
    support: S,
    work: &mut usize,
) -> mlua::Result<CastWitness> {
    let mut s = CastSimplex {
        vertices: [CastVertex::default(); 4],
        count: 1,
    };
    s.vertices[0] = support([1., 0., 0.]);
    let mut best: Option<CastWitness> = None;
    for _ in 0..96 {
        *work = (*work).saturating_add(16);
        if *work > 1_000_000 {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let closest = reduce_simplex(&mut s);
        if closest.distance <= 1e-8 {
            return Ok(closest);
        }
        if best.as_ref().is_none_or(|b| closest.distance < b.distance) {
            best = Some(CastWitness { ..closest });
        }
        let normal = scale3(closest.delta, 1. / closest.distance);
        let next = support(scale3(normal, -1.));
        let gap = dot3(next.delta, normal);
        if closest.distance - gap <= 1e-10 * closest.distance.max(1.) {
            return Ok(closest);
        }
        // A support point already in the simplex means no further progress is
        // possible; with a different libm's rounding (Windows CI) the strict gap
        // test above could otherwise cycle until the iteration limit.
        let repeated = s.vertices[..s.count]
            .iter()
            .any(|v| length3(sub3(v.delta, next.delta)) <= 1e-12 * closest.distance.max(1.));
        if repeated || s.count == 4 {
            return Ok(closest);
        }
        s.vertices[s.count] = next;
        s.count += 1
    }
    // Out of iterations: the closest witness seen is an upper bound within
    // rounding of the true distance, which is what the caller needs.
    best.ok_or_else(|| err("convex cast distance did not converge"))
}
struct ConvexHit {
    distance: f64,
    point: [f64; 3],
    normal: [f64; 3],
}
fn cast_convex<M, T>(
    direction: [f64; 3],
    limit: f64,
    moving: M,
    target: T,
    work: &mut usize,
) -> mlua::Result<Option<ConvexHit>>
where
    M: Fn([f64; 3]) -> [f64; 3],
    T: Fn([f64; 3]) -> [f64; 3],
{
    let (mut travel, mut previous) = (0., [0.; 3]);
    for _ in 0..96 {
        let support = |axis: [f64; 3]| {
            let target_point = target(scale3(axis, -1.));
            let moving_point = add3(moving(axis), scale3(direction, travel));
            CastVertex {
                delta: sub3(moving_point, target_point),
                target: target_point,
            }
        };
        let closest = cast_distance(support, work)?;
        if closest.distance <= 1e-8 {
            return Ok(Some(ConvexHit {
                distance: travel,
                point: closest.target,
                normal: previous,
            }));
        }
        let normal = scale3(closest.delta, 1. / closest.distance);
        let closing = -dot3(normal, direction);
        if closing <= 0. {
            return Ok(None);
        }
        let gap = dot3(support(scale3(normal, -1.)).delta, normal);
        // Near a curved edge the simplex witness can retain a tiny
        // residual after the support plane stops separating the bodies.
        // As in part sweeps, require both bounds before accepting contact.
        if gap <= 0. && closest.distance <= part_queries::STALL_CONTACT_EPS {
            return Ok(Some(ConvexHit {
                distance: travel,
                point: closest.target,
                normal: if travel > 0. { previous } else { normal },
            }));
        }
        if travel == limit {
            return Ok(None);
        }
        let estimated = travel + gap / closing;
        if estimated - limit > 1e-10 * limit.max(1.) {
            return Ok(None);
        }
        let next = estimated.min(limit);
        if next <= travel {
            return Err(err("convex cast could not advance"));
        }
        travel = next;
        previous = normal
    }
    Err(err("convex cast contact did not converge"))
}
#[cfg(test)]
fn box_support(axes: [[f64; 3]; 3], half: [f64; 3], axis: [f64; 3]) -> [f64; 3] {
    let mut p = [0.; 3];
    for i in 0..3 {
        p = add3(
            p,
            scale3(
                axes[i],
                if dot3(axes[i], axis) >= 0. {
                    half[i]
                } else {
                    -half[i]
                },
            ),
        )
    }
    p
}
fn primitive_support(half: [f64; 3], shape: i64, axis: [f64; 3]) -> [f64; 3] {
    if shape == 5 {
        let (cap, span) = part_mass_properties::capsule_dimensions(scale3(half, 2.));
        let mut support = primitive_support([half[0], cap, half[2]], 0, axis);
        // A perpendicular direction supports the entire barrel. Its midpoint
        // avoids a spurious angular impulse in a centered side impact.
        if axis[1] != 0. { support[1] += span.copysign(axis[1]); }
        return support;
    }
    if shape == 1 {
        return [
            if axis[0] >= 0. { half[0] } else { -half[0] },
            if axis[1] >= 0. { half[1] } else { -half[1] },
            if axis[2] >= 0. { half[2] } else { -half[2] },
        ];
    }
    if shape == 0 || shape == 2 {
        let first = if shape == 2 { 1 } else { 0 };
        let mut denom: f64 = 0.;
        for i in first..3 {
            denom = denom.hypot(half[i] * axis[i])
        }
        let mut p = [0.; 3];
        for i in 0..3 {
            if i < first {
                p[i] = if axis[i] >= 0. { half[i] } else { -half[i] }
            } else {
                p[i] = if denom > 0. {
                    half[i] * (half[i] * axis[i] / denom)
                } else {
                    0.
                }
            }
        }
        return p;
    }
    let mut low = [
        if axis[0] >= 0. { half[0] } else { -half[0] },
        -half[1],
        if axis[2] >= 0. { half[2] } else { -half[2] },
    ];
    let mut high = low;
    high[1] = half[1];
    if shape == 3 {
        high[2] = half[2]
    } else {
        high[0] = half[0];
        high[2] = -half[2]
    }
    if dot3(high, axis) > dot3(low, axis) {
        low = high
    }
    low
}
fn primitive_world_support(
    frame: &CFrameValue,
    half: [f64; 3],
    shape: i64,
    axis: [f64; 3],
) -> [f64; 3] {
    let local = primitive_support(half, shape, mul_t(frame.rotation, axis));
    add3(
        frame.position,
        [
            frame.rotation[0] * local[0]
                + frame.rotation[1] * local[1]
                + frame.rotation[2] * local[2],
            frame.rotation[3] * local[0]
                + frame.rotation[4] * local[1]
                + frame.rotation[5] * local[2],
            frame.rotation[6] * local[0]
                + frame.rotation[7] * local[1]
                + frame.rotation[8] * local[2],
        ],
    )
}
/// One posed primitive solid: Enum.PartType numbering (Ball 0, Block 1,
/// Cylinder 2, Wedge 3, CornerWedge 4) and the part's full Size. `rotation`
/// is row-major local-to-world, as received CFrames are.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PosedPrimitive {
    pub position: [f64; 3],
    pub rotation: [f64; 9],
    pub size: [f64; 3],
    pub shape: i64,
}

// Sweep the ball center against the ramp expanded by its radius. The
// boundary consists of translated faces, round edges and vertex spheres.
// The expanded ramp is convex, so the extreme hits bound one interval.
pub(super) fn sphere_ramp_heights(
    [x,y,z]: [f64;3], radius: f64, r: [f64;9], [w,h,d]: [f64;3], corner: bool,
) -> Option<(f64,f64)> {
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    let mut hit = |t: f64| {
        let lift = t-y;
        low = low.min(lift);
        high = high.max(lift);
    };
    // Intersect each offset plane, then check that its contact point
    // lies on the finite face. All half-space normals point outwards.
    let planes = [
        ([1.,0.,0.],w), ([-1.,0.,0.],w), ([0.,-1.,0.],h),
        ([0.,0.,if corner { -1. } else { 1. }],d),
        ([0.,d,if corner { h } else { -h }],0.), ([-h,w,0.],0.),
    ];
    let planes = &planes[..if corner { 6 } else { 5 }];
    let dot = |u: [f64;3], v: [f64;3]| u[0]*v[0]+u[1]*v[1]+u[2]*v[2];
    let base = [0,1,2].map(|i| x*r[i]+z*r[i+6]);
    let up = [r[3],r[4],r[5]];
    for &(n,offset) in planes {
        let len = dot(n,n).sqrt();
        let speed = dot(n,up);
        let gap = offset + radius*len - dot(n,base);
        if speed.abs() <= 1e-12*len {
            if gap <= 1e-10*len { return None; }
            continue;
        }
        let t = gap/speed;
        let point = std::array::from_fn(|i| base[i]+up[i]*t-n[i]*radius/len);
        if planes.iter().all(|&(m,k)| dot(m,point) <= k+1e-9) { hit(t); }
    }
    let vertices = [
        [-w,-h,-d],[w,-h,-d],[w,-h,d],[-w,-h,d],
        if corner { [w,h,-d] } else { [-w,h,d] },[w,h,d],
    ].map(|p| [0,1,2].map(|i| dot(p,[r[3*i],r[3*i+1],r[3*i+2]])));
    for &[vx,vy,vz] in &vertices[..if corner { 5 } else { 6 }] {
        let slack = radius*radius - (x-vx).powi(2) - (z-vz).powi(2);
        if slack > 0. {
            hit(vy-slack.sqrt());
            hit(vy+slack.sqrt());
        }
    }
    let edges: &[(usize,usize)] = if corner {
        &[(0,1),(1,2),(2,3),(3,0),(0,4),(1,4),(2,4),(3,4)]
    } else {
        &[(0,1),(1,2),(2,3),(3,0),(0,4),(1,5),(2,5),(3,4),(4,5)]
    };
    for &(i,j) in edges {
        let [ax,ay,az] = vertices[i];
        let [bx,by,bz] = vertices[j];
        let (dx,dy,dz) = (bx-ax,by-ay,bz-az);
        let length = dx.hypot(dz);
        if length < 1e-12 { continue; } // vertical: endpoints suffice
        let along = ((x-ax)*dx+(z-az)*dz)/length;
        let across = ((x-ax)*dz-(z-az)*dx)/length;
        let slack = radius*radius-across*across;
        if slack <= 0. { continue; }
        let span = slack.sqrt()*length.hypot(dy)/length;
        let mid = along*dy/length;
        for t in [mid-span,mid+span] {
            let projection = along*length+t*dy;
            if projection >= 0. && projection <= length*length+dy*dy {
                hit(ay+t);
            }
        }
    }
    (high > 0. && high > low+1e-8).then_some((low,high))
}

// The sphere center must stay one radius from the finite cylinder. For
// vertical and horizontal axes, either the radial or axial gap is constant
// throughout the lift, including at the circular rim.
pub(super) fn sphere_cylinder_heights(
    [x,y,z]: [f64;3], radius: f64, r: [f64;9], size: [f64;3],
) -> Option<(f64,f64)> {
    let half = size[0];
    let side = size[1].min(size[2]);
    // CFrame.Angles rounds the quarter turn to single precision.
    let epsilon = f32::EPSILON as f64;
    let norm = r[0].hypot(r[6]);
    let span = if norm <= epsilon {
        let gap = (x.hypot(z) - side).max(0.);
        if gap >= radius { return None; }
        half + ((radius - gap) * (radius + gap)).sqrt()
    } else if r[3].abs() <= epsilon {
        let gap = ((x * r[0] + z * r[6]).abs() / norm - half).max(0.);
        if gap >= radius { return None; }
        let reach = side + ((radius - gap) * (radius + gap)).sqrt();
        let across = (x * r[6] - z * r[0]).abs() / norm;
        if across >= reach { return None; }
        ((reach - across) * (reach + across)).sqrt()
    } else {
        // In the vertical plane of the axis, rotate (along, height)
        // into axial and radial coordinates. The perpendicular horizontal
        // component stays constant. Squared distance to this convex solid
        // has a monotone derivative, even across cap/side transitions.
        let length = norm.hypot(r[3]);
        let (cos, sin) = (norm / length, r[3] / length);
        let along = (x * r[0] + z * r[6]) / norm;
        let across = (x * r[6] - z * r[0]) / norm;
        // Intersect the expanded infinite cylinder and cap slab first.
        // Only the rounded rim can shorten this interval.
        let reach = side + radius;
        if across.abs() >= reach { return None; }
        let width = ((reach - across) * (reach + across)).sqrt();
        let base = sin * along;
        let cap = -(cos * along) / sin;
        let span = (half + radius) / sin.abs();
        let low = ((base - width) / cos).max(cap - span);
        let high = ((base + width) / cos).min(cap + span);
        if high <= low || high <= y { return None; }
        let at_rim = |h: f64| {
            let radial = cos * h - base;
            (cos * along + sin * h).abs() > half &&
                across * across + radial * radial > side * side
        };
        let (trim_low, trim_high) = (at_rim(low), at_rim(high));
        if !trim_low && !trim_high { return Some((low - y, high - y)); }
        let distance = |height: f64| {
            let axial = cos * along + sin * height;
            let radial = cos * height - sin * along;
            let rho = (across * across + radial * radial).sqrt();
            let end_gap = axial - axial.clamp(-half, half);
            let side_gap = (rho - side).max(0.);
            let slope = if side_gap > 0. { radial * (side_gap / rho) } else { 0. };
            (end_gap * end_gap + side_gap * side_gap, sin * end_gap + cos * slope)
        };
        fn bisect(mut lo: f64, mut hi: f64, left: impl Fn(f64) -> bool) -> f64 {
            for _ in 0..48 {
                let mid = (lo + hi) * 0.5;
                if hi - lo < 1e-10 { break; }
                if left(mid) { lo = mid; } else { hi = mid; }
            }
            (lo + hi) * 0.5
        }
        let limit = radius * radius;
        let closest = if !trim_low { low } else if !trim_high { high } else {
            let h = bisect(low, high, |h| distance(h).1 < 0.);
            if distance(h).0 >= limit { return None; }
            h
        };
        let low = if trim_low { bisect(low, closest, |h| distance(h).0 >= limit) } else { low };
        let high = if trim_high { bisect(closest, high, |h| distance(h).0 < limit) } else { high };
        return (high > y).then_some((low - y, high - y));
    };
    (span > y).then_some((-span - y, span - y))
}

// In box coordinates each face crossing changes which components
// contribute to the squared distance. Solve the quadratic on each
// segment. Placement allows grazing; physics and sensors count it.
pub(super) fn sphere_box_interval(
    p: [f64;3], v: [f64;3], half: [f64;3], radius: f64,
    min: f64, max: f64, touch: bool,
) -> Option<(f64,f64)> {
    let mut cuts = [min; 8];
    cuts[1] = max;
    let mut count = 2;
    for i in 0..3 {
        if v[i] == 0. { continue; }
        for face in [-half[i], half[i]] {
            let t = (face - p[i]) / v[i];
            if t > min && t < max {
                cuts[count] = t;
                count += 1;
            }
        }
    }
    cuts[..count].sort_unstable_by(f64::total_cmp);
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    for pair in cuts[..count].windows(2) {
        let (mut start, mut end) = (pair[0], pair[1]);
        if start >= end { continue; }
        let mid = (start + end) * 0.5;
        let mut speed2 = 0.;
        let mut dot = 0.;
        let mut gap = [0.; 3];
        let mut slope = [0.; 3];
        for i in 0..3 {
            let q = p[i] + v[i] * mid;
            if q.abs() > half[i] {
                gap[i] = q - half[i].copysign(q);
                slope[i] = v[i];
                speed2 += v[i] * v[i];
                dot += gap[i] * v[i];
            }
        }
        let offset = if speed2 > 0. { -dot / speed2 } else { 0. };
        let distance2 = (0..3).map(|i| (gap[i] + slope[i] * offset).powi(2)).sum::<f64>();
        let slack = radius * radius - distance2;
        if slack < 0. || (!touch && slack == 0.) { continue; }
        if speed2 > 0. {
            let span = (slack / speed2).sqrt();
            start = start.max(mid + offset - span);
            end = end.min(mid + offset + span);
        }
        if start < end || (touch && start == end) {
            low = low.min(start);
            high = high.max(end);
        }
    }
    (low <= high).then_some((low,high))
}

// Intersect the line of relative motion with the combined-radius ball.
// Use the perpendicular offset rather than subtracting squared travel
// distances: a long sweep may only graze the surface.
pub(super) fn ball_pair_hit(
    start: [f64;3], radius: f64, direction: [f64;3], limit: f64,
) -> Option<(f64,[f64;3],f64)> {
    let separation = length3(start);
    if separation <= radius {
        let normal = if separation > 1e-10 {
            scale3(start, separation.recip())
        } else {
            scale3(direction,-1.)
        };
        return Some((0.,normal,radius-separation));
    }
    let along = -dot3(start,direction);
    if along <= 0. || along > limit + radius { return None; }
    let offset = add3(start,scale3(direction,along));
    let side = length3(offset);
    if side > radius { return None; }
    let chord = ((radius-side)*(radius+side)).sqrt();
    let distance = (along-chord).max(0.);
    if distance > limit + 1e-10 { return None; }
    let normal = scale3(sub3(offset,scale3(direction,chord)),radius.recip());
    Some((distance.min(limit),normal,0.))
}

impl PosedPrimitive {
    fn translation_hit(&self, other: &Self, direction: [f64;3], limit: f64)
        -> mlua::Result<Option<ConvexHit>>
    {
        if self.shape == 0 && other.shape == 0 {
            let radius = other.support_half()[0];
            let start = sub3(self.position,other.position);
            return Ok(ball_pair_hit(start,self.support_half()[0]+radius,direction,limit)
                .map(|(distance,normal,_)| ConvexHit {
                    distance,normal,point:add3(other.position,scale3(normal,radius)),
                }));
        }
        if matches!((self.shape,other.shape), (0,1) | (1,0)) {
            let (ball,block,sign) = if self.shape == 0 { (self,other,1.) } else { (other,self,-1.) };
            let radius = ball.support_half()[0];
            let half = block.support_half();
            let r = block.rotation;
            let p = mul_t(r,sub3(ball.position,block.position));
            let v = mul_t(r,scale3(direction,sign));
            // A root computed from the offset can round a few ulps
            // past an exactly coincident endpoint. Keep the returned
            // contact within the caller's segment.
            let Some((distance,_)) = sphere_box_interval(p,v,half,radius,0.,limit+1e-10,true) else {
                return Ok(None);
            };
            let distance = distance.min(limit);
            let q = add3(p,scale3(v,distance));
            let gap = [0,1,2].map(|i| q[i]-q[i].clamp(-half[i],half[i]));
            let len = length3(gap);
            if distance > 0. && len > 0. {
                let normal = [0,1,2].map(|i| sign*dot3(gap,[r[3*i],r[3*i+1],r[3*i+2]])/len);
                let center = if sign > 0. { add3(ball.position,scale3(direction,distance)) } else { ball.position };
                let point = sub3(center,scale3(normal,sign*radius));
                return Ok(Some(ConvexHit { distance,point,normal }));
            }
            // Preserve the generic witness for initially overlapping bodies.
        }
        let a = self.support_half();
        let b = other.support_half();
        cast_convex(direction,limit,
            |v| self.world_support(a,v), |v| other.world_support(b,v), &mut 0)
    }

    /// Lower bound for angular conservative advancement. The closest simplex
    /// distance is an upper bound; project the full shapes onto its normal.
    pub(super) fn separating_plane(&self, other: &Self) -> Option<(f64,[f64;3])> {
        let a = self.support_half();
        let b = other.support_half();
        if self.shape == 0 && other.shape == 0 {
            let delta = sub3(self.position, other.position);
            let distance = length3(delta);
            let gap = distance - (a[0] + b[0]);
            return Some(if gap <= 1e-8 { (0.,[0.;3]) } else {
                (gap,scale3(delta,distance.recip()))
            });
        }
        let support = |axis| {
            let target = other.world_support(b, scale3(axis, -1.));
            CastVertex { delta: sub3(self.world_support(a, axis), target), target }
        };
        let closest = cast_distance(support, &mut 0).ok()?;
        if closest.distance <= 1e-8 { return Some((0.,[0.;3])); }
        let n = scale3(closest.delta, 1. / closest.distance);
        Some((dot3(support(scale3(n, -1.)).delta, n).max(0.),n))
    }

    pub(super) fn refine_box_gap(&self, other:&Self, mut plane:(f64,[f64;3])) -> (f64,[f64;3]) {
        // A near-zero witness can tilt enough to lose the entire gap on
        // a wide face. Reproject onto the actual box axes, retaining only
        // verified lower bounds (never the simplex's upper distance).
        if plane.0 < 1e-6 && plane.1 != [0.;3] {
            for part in [self,other] {
                if part.shape != 1 { continue; }
                let r = part.rotation;
                for i in 0..3 {
                    let axis = [r[i],r[i+3],r[i+6]];
                    let alignment = dot3(axis,plane.1);
                    if alignment.abs() < 0.999999 { continue; }
                    let n = scale3(axis,alignment.signum()/length3(axis));
                    let a = self.world_support(self.support_half(),scale3(n,-1.));
                    let b = other.world_support(other.support_half(),n);
                    let gap = dot3(sub3(a,b),n);
                    if gap > plane.0 { plane = (gap,n); }
                }
            }
        }
        plane
    }

    /// Swept sensor tests use the complete relative translation, not the
    /// per-axis path used to resolve solid collisions.
    pub(super) fn crosses(&self, other: &Self, delta: [f64; 3]) -> Option<bool> {
        let distance = length3(delta);
        if distance < 1e-9 {
            return primitives_overlap(self, other);
        }
        self.translation_hit(other,scale3(delta, 1. / distance), distance + 1e-7)
            .ok().map(|hit| hit.is_some())
    }

    /// Translation only. A miss and a nonconverging cast have different
    /// meanings to the stepper: only the latter needs a conservative fallback.
    pub(crate) fn sweep_against(&self, other: &Self, axis: usize, delta: f64)
        -> mlua::Result<Option<(f64,[f64;3],[f64;3])>>
    {
        let mut direction = [0.; 3];
        direction[axis] = if delta > 0. { 1. } else { -1. };
        let hit = self.sweep_direction(other, direction, delta.abs())?;
        Ok(hit.map(|(d,p,n)| (direction[axis]*d,p,n)))
    }

    pub(super) fn sweep_direction(&self, other: &Self, direction: [f64;3], distance: f64)
        -> mlua::Result<Option<(f64,[f64;3],[f64;3])>>
    {
        let hit = self.translation_hit(other,direction,distance+1e-6)?;
        Ok(hit.map(|hit| (hit.distance,hit.point,hit.normal)))
    }

    /// The half extents `primitive_support` expects: a Ball is a sphere of
    /// radius min(Size)/2, a Cylinder has its axis along local X with radius
    /// min(Size.Y, Size.Z)/2 (checked with GetPartsInPart on a real server,
    /// 3 Dec 2026, ~/luraph-agents/touch/overlap.lua).
    fn support_half(&self) -> [f64; 3] {
        collision_half(self.size.map(|v| v / 2.), self.shape)
    }

    pub(super) fn world_support(&self, half: [f64; 3], axis: [f64; 3]) -> [f64; 3] {
        let r = &self.rotation;
        let local = primitive_support(half, self.shape, mul_t(*r, axis));
        add3(
            self.position,
            [
                r[0] * local[0] + r[1] * local[1] + r[2] * local[2],
                r[3] * local[0] + r[4] * local[1] + r[5] * local[2],
                r[6] * local[0] + r[7] * local[1] + r[8] * local[2],
            ],
        )
    }
}

/// Whether two posed primitives share any volume (GJK distance on their
/// Minkowski difference). Faces that only touch count as overlapping: the
/// solids are closed sets. `None` for non-finite input or a solver that ran
/// out of work.
pub(crate) fn primitives_overlap(a: &PosedPrimitive, b: &PosedPrimitive) -> Option<bool> {
    let finite = |p: &PosedPrimitive| {
        p.position.iter().chain(&p.rotation).chain(&p.size).all(|v| v.is_finite())
            // Box support is well-defined even for a planar, linear or
            // point sensor. Keep other shapes strictly volumetric.
            && p.size.iter().all(|v| *v > 0. || (p.shape == 1 && *v == 0.))
            && (0..=5).contains(&p.shape)
    };
    if !finite(a) || !finite(b) {
        return None;
    }
    let (ha, hb) = (a.support_half(), b.support_half());
    // Bounding spheres first: most listener pairs are far apart.
    let reach = length3(ha) + length3(hb);
    if a.shape == 0 && b.shape == 0 {
        return Some(length3(sub3(a.position,b.position)) <= ha[0]+hb[0]+1e-7*reach.max(1.));
    }
    if length3(sub3(a.position, b.position)) > reach {
        return Some(false);
    }
    let support = |axis: [f64; 3]| {
        let target = b.world_support(hb, scale3(axis, -1.));
        CastVertex {
            delta: sub3(a.world_support(ha, axis), target),
            target,
        }
    };
    let mut work = 0usize;
    let closest = cast_distance(support, &mut work).ok()?;
    Some(closest.distance <= 1e-7 * reach.max(1.))
}

/// Whether a convex point set (world space; a decoded collision hull) shares
/// volume with a posed primitive, like `primitives_overlap`.
pub(crate) fn hull_overlaps_primitive(points: &[[f64; 3]], b: &PosedPrimitive) -> Option<bool> {
    if points.is_empty()
        || !points.iter().flatten().all(|v| v.is_finite())
        || !b.position.iter().chain(&b.rotation).chain(&b.size).all(|v| v.is_finite())
        || b.size.iter().any(|v| *v <= 0.)
        || !(0..=5).contains(&b.shape)
    {
        return None;
    }
    let hb = b.support_half();
    let mut center = [0.; 3];
    for p in points {
        center = add3(center, *p);
    }
    center = scale3(center, 1. / points.len() as f64);
    let radius = points.iter().map(|p| length3(sub3(*p, center))).fold(0., f64::max);
    let reach = radius + length3(hb);
    if length3(sub3(center, b.position)) > reach {
        return Some(false);
    }
    let support = |axis: [f64; 3]| {
        let a = *points
            .iter()
            .max_by(|p, q| dot3(**p, axis).total_cmp(&dot3(**q, axis)))
            .expect("points are not empty");
        let target = b.world_support(hb, scale3(axis, -1.));
        CastVertex { delta: sub3(a, target), target }
    };
    let mut work = 0usize;
    let closest = cast_distance(support, &mut work).ok()?;
    Some(closest.distance <= 1e-7 * reach.max(1.))
}

fn sphere_box(center: [f64; 3], radius: f64, frame: &CFrameValue, half: [f64; 3]) -> bool {
    let d = [
        center[0] - frame.position[0],
        center[1] - frame.position[1],
        center[2] - frame.position[2],
    ];
    let local = mul_t(frame.rotation, d);
    let mut dist = 0.;
    for i in 0..3 {
        let gap = (local[i].abs() - half[i]).max(0.);
        dist += gap * gap
    }
    dist <= radius * radius
}
fn sphere_box_rot(
    center: [f64; 3],
    radius_sq: f64,
    pos: [f64; 3],
    rot: &[f64; 9],
    is_identity: bool,
    half: [f64; 3],
) -> bool {
    let d = [center[0] - pos[0], center[1] - pos[1], center[2] - pos[2]];
    let local = if is_identity { d } else { mul_t(*rot, d) };
    let mut dist = 0.;
    for i in 0..3 {
        let gap = (local[i].abs() - half[i]).max(0.);
        dist += gap * gap;
    }
    dist <= radius_sq
}

// Cache order changes after swap-removals. Keep the smallest IDs, not
// the first rows visited, and still validate every candidate.
struct OverlapHits<'a> {
    ids: Vec<&'a str>,
    limit: usize,
}

impl<'a> OverlapHits<'a> {
    fn new(limit: usize) -> Self {
        Self { ids: Vec::new(), limit }
    }

    fn push(&mut self, id: &'a str) {
        if self.limit == 1 && !self.ids.is_empty() {
            self.ids[0] = self.ids[0].min(id);
            return;
        }
        self.ids.push(id);
        if self.limit > 0 && self.ids.len() / 2 >= self.limit {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.limit > 0 && self.ids.len() > self.limit {
            self.ids.select_nth_unstable(self.limit);
            self.ids.truncate(self.limit);
        }
    }

    fn finish(mut self) -> Vec<String> {
        self.trim();
        self.ids.sort_unstable();
        self.ids.into_iter().map(str::to_owned).collect()
    }
}

fn overlap_query(
    lua: &Lua,
    ctx: &WorldRef,
    root: &str,
    method: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let arg_len = args.len();
    if !(2..=3).contains(&arg_len) {
        return Err(err(
            "overlap query expects shape arguments and optional OverlapParams",
        ));
    }
    let mut iter = args.into_iter();
    let arg0 = iter.next().unwrap();
    let arg1 = iter.next().unwrap();
    let arg2 = iter.next();

    part_queries::validate_root(ctx, root, "overlap query")?;
    let (shape, half, radius) = if method == "GetPartBoundsInBox" {
        let cf = match &arg0 {
            Value::UserData(u) => super::cframe::userdata_value(u)?,
            _ => return Err(err("CFrame expected")),
        };
        // Preserve the overlap API's size and matrix rules, but validate
        // partial frames just as Blockcast does instead of using the
        // identity placeholder stored in the userdata.
        let cf = if cf.rotation_known {
            cf
        } else {
            part_queries::finite_cframe_arg(lua, &arg0)?
        };
        // Roblox (checked): a negative or NaN size is no error; the query
        // still finds what contains the box's centre.
        let size = read_vec_any(&arg1)?.map(|x| if x.is_finite() { x.abs() } else { 0. });
        (cf, [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5], None)
    } else {
        let center = read_vec(&arg0)?;
        let r = match arg1 {
            Value::Number(n) => n,
            Value::Integer(n) => n as f64,
            _ => return Err(err("radius requires a number")),
        };
        // Roblox (checked): a negative or NaN radius behaves like 0.
        let r = if r.is_finite() && r > 0. { r } else { 0. };
        (
            CFrameValue::new(center, IDENTITY_ROT),
            [0.; 3],
            Some(r),
        )
    };
    let (f, max_parts, tolerance) =
        if let Some(value) = arg2.as_ref().filter(|v| !matches!(v, Value::Nil)) {
            if !misc_values::query_params_belongs_to(value, ctx) {
                return Err(err("OverlapParams belongs to another world"));
            }
            let c = misc_values::spatial_config(value).ok_or_else(|| err("OverlapParams expected"))?;
            if !c.overlap {
                return Err(err("OverlapParams expected"));
            }
            query_filter(c)
        } else {
            (Filter::default(), 0, 0.)
        };

    let out_ids: Vec<String> = {
        let world = ctx.borrow();
        if world.nodes.len() > MAX_CANDIDATES {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let groups = if f.brute_force {
            None
        } else {
            Some(query_groups(&world, root)?)
        };
        let cf_filter = CompiledFilter::new(&f, groups.as_deref())?;
        if cf_filter.impossible {
            Vec::new()
        } else {
            let check_default_group = cf_filter.needs_default_group_check;
            let force_fallback_for_group = cf_filter.blocks_fast_cull();
            let mut membership = std::collections::HashMap::new();
            let mut root_work = 0usize;
            let mut path = FilterPath::default();
            let mut matched = OverlapHits::new(max_parts);

            RayCache::refresh(&world);
            let cache;
            if let Some(r) = radius {
                let eff_r = r + tolerance;
                let eff_r_sq = eff_r * eff_r;
                let center = shape.position;
                let query_aabb = WorldAabb {
                    low: [center[0] - eff_r, center[1] - eff_r, center[2] - eff_r],
                    high: [center[0] + eff_r, center[1] + eff_r, center[2] + eff_r],
                };
                let windowed = !force_fallback_for_group
                    && RayCache::select_window(&world, query_aabb, false);
                cache = world.ray_cache.borrow();
                for row in cache.candidates(windowed) {
                    let id = row.id.as_ref();
                    if id == root || !query_geometry_available(&world, row) { continue; }
                    let cull = RayCache::bounds_cull(
                        &world, row, query_aabb, check_default_group, force_fallback_for_group,
                    );
                    if matches!(cull, FastCull::Culled) { continue; }
                    let Some(class_name) = world.nodes.class_name(id) else { continue };
                    let part_class = row.part_class();
                    match cull {
                        FastCull::Culled => continue,
                        FastCull::Candidate(pose) => {
                            if !in_root_fast(&world, id, root, &mut membership, &mut root_work)? {
                                continue;
                            }
                            if !filtered_in_world(&world, id, class_name, &cf_filter, &mut path)? {
                                continue;
                            }
                            if sphere_box_rot(
                                center,
                                eff_r_sq,
                                pose.pos,
                                &pose.rot,
                                pose.is_identity,
                                pose.half(),
                            ) {
                                matched.push(id);
                            }
                        }
                        FastCull::Fallback => {
                            if !in_root_fast(&world, id, root, &mut membership, &mut root_work)?
                                || !filtered_in_world(&world, id, class_name, &cf_filter, &mut path)?
                            {
                                continue;
                            }
                            if part_class == PartClass::Terrain {
                                if terrain_voxels::terrain_overlaps_sphere(
                                    ctx,
                                    &world,
                                    id,
                                    center,
                                    eff_r,
                                    query_aabb,
                                )? {
                                    matched.push(id);
                                }
                                continue;
                            }
                            let s = point(&world::get_property_from_world(&world, id, "Size")?)?;
                            let Some(part_cf) = query_frame(&world, id) else { continue };
                            if sphere_box(
                                center,
                                eff_r,
                                &part_cf,
                                [s[0] * 0.5, s[1] * 0.5, s[2] * 0.5],
                            ) {
                                matched.push(id);
                            }
                        }
                    }
                }
            } else {
                let ah = [
                    half[0] + tolerance,
                    half[1] + tolerance,
                    half[2] + tolerance,
                ];
                let shape_is_identity = shape.rotation == IDENTITY_ROT;
                let query_ext = obb_world_extents(&shape.rotation, ah, shape_is_identity);
                let query_aabb = WorldAabb {
                    low: [
                        shape.position[0] - query_ext[0],
                        shape.position[1] - query_ext[1],
                        shape.position[2] - query_ext[2],
                    ],
                    high: [
                        shape.position[0] + query_ext[0],
                        shape.position[1] + query_ext[1],
                        shape.position[2] + query_ext[2],
                    ],
                };
                let shape_axes = axes(&shape);
                let windowed = !force_fallback_for_group
                    && RayCache::select_window(&world, query_aabb, false);
                cache = world.ray_cache.borrow();
                for row in cache.candidates(windowed) {
                    let id = row.id.as_ref();
                    if id == root || !query_geometry_available(&world, row) { continue; }
                    let cull = RayCache::bounds_cull(
                        &world, row, query_aabb, check_default_group, force_fallback_for_group,
                    );
                    if matches!(cull, FastCull::Culled) { continue; }
                    let Some(class_name) = world.nodes.class_name(id) else { continue };
                    let part_class = row.part_class();
                    match cull {
                        FastCull::Culled => continue,
                        FastCull::Candidate(pose) => {
                            if !in_root_fast(&world, id, root, &mut membership, &mut root_work)? {
                                continue;
                            }
                            if !filtered_in_world(&world, id, class_name, &cf_filter, &mut path)? {
                                continue;
                            }
                            let bh = pose.half();
                            let overlaps = if shape_is_identity && pose.is_identity {
                                (pose.pos[0] - shape.position[0]).abs() <= ah[0] + bh[0]
                                    && (pose.pos[1] - shape.position[1]).abs() <= ah[1] + bh[1]
                                    && (pose.pos[2] - shape.position[2]).abs() <= ah[2] + bh[2]
                            } else {
                                boxes_overlap_with_axes(
                                    shape.position,
                                    shape_axes,
                                    ah,
                                    pose.pos,
                                    axes_rot(&pose.rot),
                                    bh,
                                )
                            };
                            if overlaps {
                                matched.push(id);
                            }
                        }
                        FastCull::Fallback => {
                            if !in_root_fast(&world, id, root, &mut membership, &mut root_work)?
                                || !filtered_in_world(&world, id, class_name, &cf_filter, &mut path)?
                            {
                                continue;
                            }
                            if part_class == PartClass::Terrain {
                                if terrain_voxels::terrain_overlaps_box(
                                    ctx,
                                    &world,
                                    id,
                                    &shape,
                                    ah,
                                    shape_is_identity,
                                    shape_axes,
                                    query_aabb,
                                )? {
                                    matched.push(id);
                                }
                                continue;
                            }
                            let s = point(&world::get_property_from_world(&world, id, "Size")?)?;
                            let Some(part_cf) = query_frame(&world, id) else { continue };
                            if boxes_overlap(
                                &shape,
                                ah,
                                &part_cf,
                                [s[0] * 0.5, s[1] * 0.5, s[2] * 0.5],
                            ) {
                                matched.push(id);
                            }
                        }
                    }
                }
            }

            matched.finish()
        }
    };

    let t = lua.create_table_with_capacity(out_ids.len(), 0)?;
    for (i, id) in out_ids.iter().enumerate() {
        t.raw_set(i + 1, world::instance(lua, ctx, id)?)?
    }
    Ok(single_return(Value::Table(t)))
}

fn region_query(
    lua: &Lua,
    ctx: &WorldRef,
    root: &str,
    method: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let args: Vec<Value> = args.into_iter().collect();
    let empty = method.starts_with("IsRegion3Empty");
    let white = method == "FindPartsInRegion3WithWhiteList";
    let list = white || method.ends_with("WithIgnoreList") || method.ends_with("WithWhiteList");
    let min_args = if list { 2 } else { 1 };
    let max_args = if empty { 2 } else { 3 };
    if args.len() < min_args || args.len() > max_args {
        return Err(err(
            "region query expects Region3, filter, and optional maxParts for result lists",
        ));
    }
    let minmax = args
        .first()
        .and_then(misc_values::region3_bounds)
        .ok_or_else(|| match args.first() {
            // Roblox's casts (checked: FindPartsInRegion3(nil)).
            None | Some(Value::Nil) => err("Argument 1 missing or nil"),
            Some(_) => err("Unable to cast value to Region3"),
        })?;
    let (mut low, mut high) = minmax;
    if !low.iter().chain(high.iter()).all(|v| v.is_finite()) || (0..3).any(|i| low[i] > high[i]) {
        return Err(err("region query requires finite ordered bounds"));
    }
    if empty {
        for i in 0..3 {
            low[i] = (low[i] / 4.).floor() * 4.;
            high[i] = (high[i] / 4.).ceil() * 4.;
        }
    }
    part_queries::validate_root(ctx, root, "region query")?;
    let mut f = Filter::default();
    if list {
        let t = match args.get(1) {
            Some(Value::Table(t)) => t,
            _ => return Err(err("legacy query filter requires an array of Instances")),
        };
        let mut ids = Vec::new();
        for i in 1..=4097 {
            let v: Value = t.raw_get(i)?;
            if matches!(v, Value::Nil) {
                break;
            }
            if i > 4096 {
                return Err(err("legacy query filter limit exceeded"));
            }
            let id = world::instance_id_in(&v, ctx)
                .ok_or_else(|| err("legacy query filter belongs to another world"))?;
            ids.push(id)
        }
        if white {
            f.include = ids.into();
            f.include_active = true
        } else {
            f.exclude = ids.into()
        }
    } else if let Some(v) = args.get(1).filter(|v| !matches!(v, Value::Nil)) {
        let id = world::instance_id_in(v, ctx).ok_or_else(|| {
            if world::instance_id(v).is_some() {
                err("ignored Instance belongs to another world")
            } else {
                err("ignoreDescendantsInstance requires an Instance or nil")
            }
        })?;
        if !ctx.borrow().nodes.contains_key(&id) {
            return Err(err("ignored Instance belongs to another world"));
        }
        f.exclude.push(id)
    }
    let mut limit = if empty { 1 } else { 20 };
    let mut no_results = false;
    if !empty {
        if let Some(v) = args.get(2) {
            let n = match v {
                Value::Number(n) => *n,
                Value::Integer(i) => *i as f64,
                _ => return Err(err("maxParts requires a number")),
            };
            if n == f64::INFINITY {
                limit = 0
            } else {
                if !n.is_finite() || n < 0. || n > i32::MAX as f64 || n.fract() != 0. {
                    return Err(err(
                        "maxParts requires a nonnegative integer or positive infinity",
                    ));
                }
                limit = n as usize;
                no_results = limit == 0
            }
        }
    }

    let query_aabb = WorldAabb { low, high };
    let hits: Vec<String> = {
        let world = ctx.borrow();
        if world.nodes.len() > MAX_CANDIDATES {
            return Err(err("ray query geometry work limit exceeded"));
        }
        let groups = if f.brute_force {
            None
        } else {
            Some(query_groups(&world, root)?)
        };
        let cf_filter = CompiledFilter::new(&f, groups.as_deref())?;
        if no_results || cf_filter.impossible {
            Vec::new()
        } else {
            let check_default_group = cf_filter.needs_default_group_check;
            let force_fallback_for_group = cf_filter.blocks_fast_cull();
            let mut membership = std::collections::HashMap::new();
            let mut root_work = 0usize;
            let mut path = FilterPath::default();
            let mut matched = OverlapHits::new(limit);

            RayCache::refresh(&world);
            let windowed = !force_fallback_for_group
                && RayCache::select_window(&world, query_aabb, false);
            let cache = world.ray_cache.borrow();
            for row in cache.candidates(windowed) {
                let id = row.id.as_ref();
                if id == root || !query_geometry_available(&world, row) { continue; }
                let cull = RayCache::bounds_cull(
                    &world, row, query_aabb, check_default_group, force_fallback_for_group,
                );
                if matches!(cull, FastCull::Culled) { continue; }
                let Some(class_name) = world.nodes.class_name(id) else { continue };
                let part_class = row.part_class();
                match cull {
                    FastCull::Culled => continue,
                    FastCull::Candidate(_) => {
                        // `fast_cull_part` already proved `pos +- ext` overlaps `[low, high]`.
                        if !in_root_fast(&world, id, root, &mut membership, &mut root_work)? {
                            continue;
                        }
                        if !filtered_in_world(&world, id, class_name, &cf_filter, &mut path)? {
                            continue;
                        }
                        matched.push(id);
                        if empty {
                            break;
                        }
                    }
                    FastCull::Fallback => {
                        if !in_root_fast(&world, id, root, &mut membership, &mut root_work)?
                            || !filtered_in_world(&world, id, class_name, &cf_filter, &mut path)?
                        {
                            continue;
                        }
                        if part_class == PartClass::Terrain {
                            if terrain_voxels::terrain_overlaps_aabb(ctx, &world, id, query_aabb)? {
                                matched.push(id);
                                if empty {
                                    break;
                                }
                            }
                            continue;
                        }
                        let s = point(&world::get_property_from_world(&world, id, "Size")?)?;
                        let Some(cf) = query_frame(&world, id) else { continue };
                        let ext = obb_world_extents(
                            &cf.rotation,
                            [s[0] * 0.5, s[1] * 0.5, s[2] * 0.5],
                            false,
                        );
                        if query_aabb.overlaps_center_extents(cf.position, ext) {
                            matched.push(id);
                            if empty {
                                break;
                            }
                        }
                    }
                }
            }
            matched.finish()
        }
    };

    if empty {
        return Ok(single_return(Value::Boolean(hits.is_empty())));
    }
    let t = lua.create_table_with_capacity(hits.len(), 0)?;
    for (i, id) in hits.iter().enumerate() {
        t.raw_set(i + 1, world::instance(lua, ctx, id)?)?
    }
    Ok(single_return(Value::Table(t)))
}
fn reg_find(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "FindPartsInRegion3", args)
}
fn reg_find_lower(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "findPartsInRegion3", args)
}
fn reg_ignore(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "FindPartsInRegion3WithIgnoreList", args)
}
fn reg_white(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "FindPartsInRegion3WithWhiteList", args)
}
fn reg_empty(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "IsRegion3Empty", args)
}
fn reg_empty_ignore(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    region_query(lua, ctx, id, "IsRegion3EmptyWithIgnoreList", args)
}
fn closest_point(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let args: Vec<Value> = args.into_iter().collect();
    if args.len() != 1 {
        return Err(err("GetClosestPointOnSurface expects one Vector3"));
    }
    let p = read_vec(&args[0])?;
    let result = nearest_part_point(ctx,id,p)?;
    Ok(MultiValue::from_vec(vec![Value::Vector(Vector::new(
        result[0] as f32, result[1] as f32, result[2] as f32,
    ))]))
}

fn nearest_part_point(ctx:&WorldRef,id:&str,p:[f64;3])->mlua::Result<[f64;3]> {
    if !world::is_a(ctx, id, "BasePart") {
        return Err(err("GetClosestPointOnSurface requires a BasePart"));
    }
    let (part_class, projected) = {
        let world = ctx.borrow();
        let class = world.nodes.class_name(id).unwrap_or_default();
        let kind = part_class_info(class);
        let projected = if matches!(kind, PartClass::Primitive(_) | PartClass::Part)
            && !world.nodes.is_materialized(id)
        {
            world.nodes.projected(id).and_then(|proj| {
                read_projected_size_and_frame(&world, proj, class, world.nodes.server_owned(id).unwrap_or(true))
            })
        } else {
            None
        };
        (kind, projected)
    };
    if part_class == PartClass::Terrain {
        if let Some(hit) = terrain_voxels::closest_solid_point(ctx, id, p)? {
            return Ok(hit);
        }
    }
    if part_class == PartClass::TriangleMesh {
        if let Some(hit) = FixedGeometry::closest_point(ctx,id,p)? {
            return Ok(hit);
        }
    }
    let shape = read_part_shape_fast(&ctx.borrow(), id, part_class, ShapeMode::Strict)
        .ok_or_else(|| err("unsupported primitive Shape"))?;
    let projected = projected.and_then(|pose| spatial_pose(&ctx.borrow(), id, Some(pose)));
    let (size, frame) = if let Some((size, pos, rot, _)) = projected {
        (size, CFrameValue::new(pos, orthonormal_rotation(rot)))
    } else {
        (point(&world::get_property(ctx, id, "Size")?)?,
         current_part_frame(&ctx.borrow(), id, true)?)
    };
    let d = [
        p[0] - frame.position[0],
        p[1] - frame.position[1],
        p[2] - frame.position[2],
    ];
    let local = mul_t(frame.rotation, d);
    let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
    let closest = closest_primitive(local, collision_half(half, shape), shape)?;
    let outside = closest != local;
    let result = if !outside {
        p
    } else {
        [
            frame.rotation[0] * closest[0]
                + frame.rotation[1] * closest[1]
                + frame.rotation[2] * closest[2]
                + frame.position[0],
            frame.rotation[3] * closest[0]
                + frame.rotation[4] * closest[1]
                + frame.rotation[5] * closest[2]
                + frame.position[1],
            frame.rotation[6] * closest[0]
                + frame.rotation[7] * closest[1]
                + frame.rotation[8] * closest[2]
                + frame.position[2],
        ]
    };
    Ok(result)
}

fn get_mass(_lua: &Lua, ctx: &WorldRef, id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![Value::Number(script_mass(ctx, id)?)]))
}

/// The Mass a script reads (BasePart.Mass and GetMass), as float32 like
/// Roblox (checked) reports masses. A part whose mass its assembly sheds (see
/// `sheds_mass`) reads 0 while another part is the root of its assembly in a
/// WorldRoot; it keeps its own mass as its assembly's root (a lone part, or
/// every part massless) and outside a WorldRoot. Read on a real 0.751 client,
/// 23 Dec 2026: a massless 1x1x1 Part or VehicleSeat welded to a free or an
/// anchored 2x2x2 part reads Mass and GetMass 0 at once, a lone or unwelded
/// one (or one whose weld is disabled or gone) 0.7, the root of an
/// all-massless pair 5.6, and the same pair in ReplicatedStorage or parented
/// to nil 0.7.
pub(crate) fn script_mass(ctx: &WorldRef, id: &str) -> mlua::Result<f64> {
    if shed_off_root(ctx, id) {
        return Ok(0.);
    }
    Ok(part_mass_properties::script_read(ctx, id)? as f32 as f64)
}

fn shed_off_root(ctx: &WorldRef, id: &str) -> bool {
    if ctx.borrow().nodes.class_name(id) == Some("Terrain") || !sheds_mass(ctx, id).unwrap_or(false) {
        return false;
    }
    super::joint_graph::Graph::build(ctx, super::joint_graph::Scope::Rigid)
        .and_then(|graph| graph.root(ctx, id))
        .is_ok_and(|root| root.is_some_and(|root| root != id))
}

/// Whether a part's assembly leaves its mass out: a Massless part, or any part
/// of an Accoutrement (an Accessory or a Hat), whose Massless still reads
/// false. Read on a real 0.751 client in Work at a Pizza Place, 23 Dec 2026:
/// the hair Handle a character wears reads Massless false, Mass 0, and the
/// character's AssemblyMass is the sum of its body parts alone (8.911); so do
/// a script's Accessory or Hat welded to the head, in the character, in
/// Workspace or in a plain Model, a second part inside that Accessory, and an
/// Accessory welded to a free part with no Humanoid about, while a plain part
/// welded to the character adds its 0.7 and a lone Accessory keeps its mass.
pub(crate) fn sheds_mass(ctx: &WorldRef, id: &str) -> mlua::Result<bool> {
    let massless = world::get_property(ctx, id, "Massless")?
        .as_bool()
        .ok_or_else(|| err("assembly Massless state is unavailable"))?;
    Ok(massless || in_accoutrement(ctx, id))
}

fn in_accoutrement(ctx: &WorldRef, id: &str) -> bool {
    let w = ctx.borrow();
    let mut cursor = w.nodes.parent(id).flatten();
    for _ in 0..256 {
        let Some(parent) = cursor else { return false };
        match w.nodes.class_name(&parent) {
            Some(class) if world::class_is_a(class, "Accoutrement") => return true,
            Some(class) if world::class_is_a(class, "WorldRoot") || class == "DataModel" => return false,
            None => return false,
            _ => {}
        }
        cursor = w.nodes.parent(&parent).flatten();
    }
    false
}
// Centroid-only changes affect point velocity, but must not expire Mass.
fn mesh_center_inputs_current(ctx: &WorldRef, id: &str, revision: u64) -> bool {
    !ctx.borrow().nodes.class_name(id).is_some_and(part_mass_properties::is_triangle_mesh)
        || ["InitialSize", "UnscaledVolume", "UnscaledCofm", "PhysicalConfigData", "CollisionFidelity"].iter()
            .all(|key| world::get_property_revision(ctx, id, key).unwrap_or(0) <= revision)
}

fn mass_center_report_current(ctx: &WorldRef, id: &str) -> bool {
    let received = {
        let w = ctx.borrow();
        w.nodes.server_owned(id) == Some(true)
            && !world::local_fields(&w, id).is_some_and(|fields|
                ["Size", "Shape", "InitialSize", "UnscaledVolume", "UnscaledCofm", "PhysicalConfigData", "CollisionFidelity"]
                    .iter().any(|key| fields.contains_key(*key)))
    };
    let revision = world::get_property_revision(ctx, id, "CenterOfMass").unwrap_or(0);
    received && ["Size", "Shape"].iter()
        .all(|key| world::get_property_revision(ctx, id, key).unwrap_or(0) <= revision)
        && mesh_center_inputs_current(ctx, id, revision)
}

pub(super) fn mass_assembly_members(ctx: &WorldRef, id: &str) -> mlua::Result<Vec<String>> {
    // Roblox (real 0.751): a destroyed part is an assembly of its own.
    if !ctx.borrow().nodes.is_live(id) {
        return Ok(Vec::new());
    }
    super::joint_graph::Graph::build(ctx, super::joint_graph::Scope::Rigid)?.connected(id, true)
}

/// A part's assembly motion when nothing holds a value for it: a received
/// part the server sent no motion for, a clone of one, a part made here and
/// never moved. A real 0.751 client always answers: the part moves with its
/// assembly's root, and a part nothing has moved is at rest (0, 0, 0).
pub(crate) fn unreported_motion(ctx: &WorldRef, id: &str, key: &str) -> Option<Json> {
    if !matches!(key, "AssemblyLinearVelocity" | "AssemblyAngularVelocity")
        || !world::is_a(ctx, id, "BasePart")
    {
        return None;
    }
    // The report of the assembly's root, when that is another part. Called at
    // most once a read: ranking the root reads every member of the assembly.
    // An anchored root can still prescribe conveyor motion. Read its reported
    // speed without moving the geometry or caching it on the pad, so nothing
    // goes stale once a weld is detached.
    let root_motion = || {
        let members = mass_assembly_members(ctx, id).ok().filter(|members| !members.is_empty())?;
        let root = mass_assembly_root(ctx, &members, id).ok().filter(|root| root != id)?;
        world::get_property_from_world(&ctx.borrow(), &root, key).ok()
    };
    // Initial snapshots and newly streamed members may have no motion row
    // until the next physics packet: a received member the server moves reads
    // its root's report first.
    let received = {
        let world = ctx.borrow();
        world.nodes.server_owned(id) == Some(true) && !world.simulates_locally(id)
    };
    if received {
        if let Some(value) = root_motion() {
            return Some(value);
        }
    }
    // A received legacy report (or a clone's copy of one) is the same motion.
    let legacy = if key == "AssemblyLinearVelocity" { "Velocity" } else { "RotVelocity" };
    if let Ok(value) = world::get_property_from_world(&ctx.borrow(), id, legacy) {
        return Some(value);
    }
    if !received {
        if let Some(value) = root_motion() {
            return Some(value);
        }
    }
    Some(json!({"$vector3":[0.0, 0.0, 0.0]}))
}

pub(crate) type RootScore = (bool, bool, i64, f64);

/// What a part's own properties give its `root_score`: Anchored, Massless,
/// RootPriority and the largest face of its Size, as read and checked there.
/// Only a write to the part itself changes them; its name, class and the
/// Accoutrement it may sit in are read again for each score
/// (`root_score_with`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RankInputs {
    anchored: bool,
    massless: bool,
    priority: i64,
    area: f64,
}

/// The ranking is local to one part. Membership and world-order tie
/// breaking are deliberately evaluated against the current assembly.
pub(crate) fn root_score(ctx: &WorldRef, candidate: &str) -> mlua::Result<RootScore> {
    root_score_with(ctx, candidate, rank_inputs(ctx, candidate)?)
}

pub(crate) fn rank_inputs(ctx: &WorldRef, candidate: &str) -> mlua::Result<RankInputs> {
    let anchored = world::get_property(ctx, candidate, "Anchored")?
        .as_bool()
        .ok_or_else(|| err("assembly root Anchored is unavailable"))?;
    let massless = world::get_property(ctx, candidate, "Massless")?
        .as_bool()
        .ok_or_else(|| err("assembly root Massless is unavailable"))?;
    let raw_priority = world::get_property(ctx, candidate, "RootPriority")?
        .as_f64()
        .ok_or_else(|| err("assembly RootPriority is unavailable"))?;
    if !raw_priority.is_finite()
        || raw_priority.fract() != 0.
        || !(-127.0..=127.0).contains(&raw_priority)
    {
        return Err(err("invalid assembly RootPriority"));
    }
    let priority = raw_priority as i64;
    let size = point(&world::get_property(ctx, candidate, "Size")?)?;
    if size.iter().any(|value| *value <= 0.) {
        return Err(err("assembly root Size must be positive"));
    }
    let area = (size[0] * size[1])
        .max(size[1] * size[2])
        .max(size[0] * size[2]);
    Ok(RankInputs { anchored, massless, priority, area })
}

/// `root_score` from the part's `RankInputs`.
pub(crate) fn root_score_with(ctx: &WorldRef, candidate: &str, inputs: RankInputs) -> mlua::Result<RootScore> {
    let RankInputs { anchored, massless, priority, mut area } = inputs;
    // A part of an Accoutrement sheds its mass like a Massless one, and is
    // passed over for root the same way: a real 0.751 client roots a 4-stud
    // Accessory Handle welded to a 1-stud part on the small part, where the
    // Handle reads Mass 0 (Work at a Pizza Place, 23 Dec 2026).
    let massless = massless || in_accoutrement(ctx, candidate);
    let w = ctx.borrow();
    let name = w.nodes.header_name(candidate)
        .ok_or_else(|| err("assembly root part is unavailable"))?;
    let multiplier = if w.nodes.class_name(candidate) == Some("VehicleSeat") || world::is_a(ctx, candidate, "Seat") {
        20.
    } else if name == "HumanoidRootPart" {
        10.
    } else if name == "Torso" {
        5.
    } else {
        1.
    };
    area = (area * 50.).floor() * multiplier;
    if !area.is_finite() {
        return Err(err("assembly root sort size exceeds finite range"));
    }
    Ok((anchored, !massless, priority, area))
}

pub(crate) fn mass_assembly_root(ctx: &WorldRef, members: &[impl AsRef<str>], id: &str) -> mlua::Result<String> {
    mass_assembly_root_ranked(ctx, members, id, |part| root_score(ctx, part))
}

/// `mass_assembly_root` with each part's `root_score` from `rank`.
pub(crate) fn mass_assembly_root_ranked(
    ctx: &WorldRef,
    members: &[impl AsRef<str>],
    id: &str,
    rank: impl FnMut(&str) -> mlua::Result<RootScore>,
) -> mlua::Result<String> {
    choose_root(ctx, members, id, rank).or_else(|error| {
        // Partial snapshots may lack tie-breakers such as priority or size.
        // Only resolve a winner if the higher-ranking fields prove it.
        let mut winner = None;
        let mut tied = false;
        for part in members.iter().map(AsRef::as_ref).chain(std::iter::once(id)) {
            let anchored = part_mass_properties::anchored(ctx, part)?;
            let massive = !sheds_mass(ctx, part)?;
            let rank = (anchored, massive);
            match winner {
                Some((best, _)) if rank < best => {}
                Some((best, _)) if rank == best => tied = true,
                _ => {
                    winner = Some((rank, part));
                    tied = false;
                }
            }
        }
        winner.filter(|_| !tied).map(|(_, part)| part.to_owned()).ok_or(error)
    })
}

pub(crate) fn choose_root(
    ctx: &WorldRef,
    members: &[impl AsRef<str>],
    id: &str,
    mut rank: impl FnMut(&str) -> mlua::Result<RootScore>,
) -> mlua::Result<String> {
    if members.is_empty() {
        return Ok(id.to_owned());
    }
    let mut best: Option<(RootScore, &str)> = None;
    let mut selected = std::collections::HashSet::new();
    for candidate in members.iter().map(AsRef::as_ref).chain(std::iter::once(id)) {
        let score = rank(candidate)?;
        match best {
            None => best = Some((score, candidate)),
            Some((old, _)) if score > old => {
                best = Some((score, candidate));
                selected.clear();
            }
            Some((old, first)) if score == old && candidate != first => {
                if selected.is_empty() {
                    selected.insert(first);
                }
                selected.insert(candidate);
            }
            _ => {}
        }
    }
    // A tie goes to the newest instance: on a real 0.751 client (24 Dec 2026)
    // the part created last roots equal welded parts, whatever their names,
    // places, parents, joint order or the order they were parented in (the
    // middle part of a chain when it was made last; the last of two clones).
    // One winner needs no order; several are looked up in the world order
    // without copying it (a copy of every id per call was most of the cost of
    // posing joints in a big place).
    if selected.is_empty() {
        return Ok(best.unwrap().1.to_owned());
    }
    world::last_ordered_id_in(ctx, &selected).ok_or_else(|| err("assembly root is unavailable"))
}

fn mass_local_center(ctx: &WorldRef, id: &str) -> mlua::Result<[f64; 3]> {
    if mass_center_report_current(ctx, id) {
        if let Ok(value) = world::get_property(ctx, id, "CenterOfMass") {
            if !value.is_null() { return part_velocity::motion_vector(&value, "CenterOfMass"); }
        }
    }
    if let Some(center) = part_mass_properties::mesh_center(ctx, id) {
        return Ok(center);
    }
    let shape = part_mass_properties::shape(ctx, id)?;
    // A symmetric primitive's centroid is independent of its dimensions.
    if matches!(shape, 0..=2 | 5) {
        return Ok([0.; 3]);
    }
    let size = part_mass_properties::size(ctx, id)?;
    match shape {
        3 => Ok([0., -size[1] / 6., size[2] / 6.]),
        4 => Ok([size[0] / 8., -size[1] / 4., -size[2] / 8.]),
        _ => Err(err("unknown primitive shape")),
    }
}

/// A candidate part's frame for an exact query test, or None when it can't
/// be read or isn't finite. A real client's queries never fail because of a
/// part's state; a part whose joint gave it a NaN frame (a NaN
/// Motor6D.Transform does: real 0.751 client, 24 Dec 2026, probe nan3) is
/// simply not where anything can meet it.
pub(super) fn query_frame(w: &world::World, id: &str) -> Option<CFrameValue> {
    current_part_frame(w, id, true)
        .ok()
        .filter(|f| f.position.iter().chain(f.rotation.iter()).all(|v| v.is_finite()))
}

fn mass_frame(ctx: &WorldRef, id: &str, need_rotation: bool) -> mlua::Result<CFrameValue> {
    current_part_frame(&ctx.borrow(), id, need_rotation)
}

pub(super) fn pose_components(w: &world::World, id: &str, need_rotation: bool) -> (bool, bool) {
    let data = world::local_data(w, id);
    let projected = w.nodes.projected(id);
    let newer = |key| super::movement::independent_part_alias(data, projected, key);
    (newer("Position"), need_rotation && (newer("Orientation") || newer("Rotation")))
}

pub(super) fn current_part_frame(w: &world::World, id: &str, need_rotation: bool) -> mlua::Result<CFrameValue> {
    let base = world::get_property_from_world(w, id, "CFrame");
    let mut frame = match &base {
        Ok(value) => {
            let mut frame = read_frame(value)?;
            // Use the same component precedence as the part property reader.
            // Keep a full matrix intact unless newer angles actually arrived.
            let (position, angles) = pose_components(w, id, need_rotation);
            if position {
                frame.position = part_velocity::motion_vector(
                    &world::get_property_from_world(w, id, "Position")?, "Position")?;
            }
            if !angles { return Ok(frame); }
            frame
        }
        Err(_) => {
            let position = world::get_property_from_world(w, id, "Position")?;
            let position = part_velocity::motion_vector(&position, "Position")?;
            CFrameValue::new(position, [1.,0.,0.,0.,1.,0.,0.,0.,1.])
        }
    };
    // A centroid at the origin is independent of the part's orientation.
    if !need_rotation {
        return Ok(frame);
    }
    // Partial observations may carry Euler angles instead of a matrix.
    // Orientation uses YXZ, Rotation uses XYZ. Prefer the newest report.
    let revision = |key| world::property_revision_in(w, id, key).unwrap_or(0);
    let mut keys = ["Orientation", "Rotation"];
    if revision(keys[1]) > revision(keys[0]) {
        keys.swap(0, 1);
    }
    for key in keys {
        let Ok(value) = world::get_property_from_world(w, id, key) else { continue };
        if value.is_null() { continue; }
        frame.rotation = part_angle_rotation(&value, key)?;
        return Ok(frame);
    }
    base.map(|_| frame)
}

pub(super) fn part_angle_rotation(value: &Json, key: &str) -> mlua::Result<[f64; 9]> {
    let [x,y,z] = part_velocity::motion_vector(value, key)?.map(f64::to_radians);
    let rotation = super::cframe::euler(x, y, z, key == "Orientation")?.rotation;
    Ok(orthonormal_rotation(rotation))
}

fn mass_relative_center(ctx: &WorldRef, id: &str, origin:[f64;3]) -> mlua::Result<[f64; 3]> {
    let local = mass_local_center(ctx, id)?;
    let frame = mass_frame(ctx, id, local != [0.; 3])?;
    Ok([
        (frame.position[0]-origin[0])
            + frame.rotation[0] * local[0]
            + frame.rotation[1] * local[1]
            + frame.rotation[2] * local[2],
        (frame.position[1]-origin[1])
            + frame.rotation[3] * local[0]
            + frame.rotation[4] * local[1]
            + frame.rotation[5] * local[2],
        (frame.position[2]-origin[2])
            + frame.rotation[6] * local[0]
            + frame.rotation[7] * local[1]
            + frame.rotation[8] * local[2],
    ])
}

fn mass_assembly_authored(ctx: &WorldRef, id: &str, members: &[String], center: bool) -> bool {
    let parts = || members.iter().map(String::as_str).chain(std::iter::once(id));
    let world = ctx.borrow();
    if parts().any(|part| {
        world.nodes.server_owned(part) == Some(false)
            || world::local_fields(&world, part).is_some_and(|fields| {
                [
                    "Size",
                    "Shape",
                    "InitialSize",
                    "UnscaledVolume",
                    "Material",
                    "MaterialVariant",
                    "CustomPhysicalProperties",
                    "Massless",
                    "Anchored",
                    "RootPriority",
                    "Name",
                ]
                .iter()
                .any(|key| fields.contains_key(*key))
                || (center && ["CFrame", "UnscaledCofm", "PhysicalConfigData", "CollisionFidelity"]
                    .iter().any(|key| fields.contains_key(*key)))
            })
    }) {
        return true;
    }
    let has_parent_change = |start: &str, world: &std::cell::Ref<world::World>| {
        let mut current = std::borrow::Cow::Borrowed(start);
        for _ in 0..=world.nodes.len() {
            if world::local_fields(world, &current).is_some_and(|fields| fields.contains_key("Parent")) {
                return true;
            }
            let Some(parent) = world.nodes.parent_str(&current).flatten() else {
                return false;
            };
            current = parent;
        }
        true // cyclic ancestry
    };
    if parts().any(|part| has_parent_change(part, &world)) {
        return true;
    }
    // Reuse the graph's candidate list rather than expanding every received
    // joint or scanning unrelated world records on each mass/velocity read.
    let component = std::cell::OnceCell::new();
    for joint in super::joint_graph::candidate_ids(&world, super::joint_graph::Scope::Rigid).iter() {
        let Some(class) = world.nodes.class_name(joint) else { continue };
        let socket = super::joint_graph::socket_joint(class);
        let destroyed = !world.nodes.is_live(joint);
        if destroyed && world.assembly_history.received_removed(joint) { continue; }
        let data = world::local_data(&world, joint);
        let touched = world.nodes.server_owned(joint) == Some(false)
            || destroyed
            || ["Part0", "Part1", "Attachment0", "Attachment1", "IsKinematic", "Enabled", "Parent"]
                .iter()
                .any(|key| data.is_some_and(|node| node.local_overrides.contains_key(*key)))
            || has_parent_change(joint, &world);
        if !touched && !socket {
            continue;
        }
        let hits = |target: &str| target == id || (!members.is_empty() && component
                    .get_or_init(|| members.iter().map(String::as_str).collect::<std::collections::HashSet<_>>())
                    .contains(target));
        let mut affected = false;
        let mut moved = false;
        for key in if socket { ["Attachment0", "Attachment1"] } else { ["Part0", "Part1"] } {
            // Check both current local endpoints and the received endpoints.
            // Retargeting a joint also invalidates the assembly it detached from.
            let received = world.nodes.projected(joint)
                .and_then(|p| p.property(key).ok().flatten())
                .or_else(|| data?.properties.get(key).cloned());
            for value in [data.and_then(|node| node.local_overrides.get(key)), received.as_ref()].into_iter().flatten() {
                let Some(target) = value["$ref"].as_str() else { continue };
                if socket {
                    moved |= has_parent_change(target, &world);
                    affected |= super::joint_graph::attachment_part(&world, target.to_owned(), |_| {})
                        .ok().flatten().is_some_and(|part| hits(&part));
                } else if hits(target) {
                    return true;
                }
            }
        }
        if affected && (touched || moved) { return true; }
    }
    false
}

fn mass_assembly_report_current(ctx: &WorldRef, id: &str, members: &[String], key: &str) -> mlua::Result<bool> {
    let revision = world::get_property_revision(ctx, id, key).unwrap_or(0);
    if !ctx.borrow().assembly_history.current(id, revision) { return Ok(false); }
    for part in members.iter().map(String::as_str).chain(std::iter::once(id)) {
        if !part_mass_properties::assembly_inputs_current(ctx, part, revision)? {
            return Ok(false);
        }
        if ["Anchored", "Massless", "RootPriority", "Name"].iter()
            .any(|field| world::get_property_revision(ctx, part, field).unwrap_or(0) > revision) {
            return Ok(false);
        }
        if key == "AssemblyCenterOfMass" && (!mesh_center_inputs_current(ctx, part, revision)
            || ["CenterOfMass", "CFrame", "Position", "Orientation", "Rotation", "ReplicationPV"].iter()
                .any(|field| world::get_property_revision(ctx, part, field).unwrap_or(0) > revision)) {
            return Ok(false);
        }
    }
    Ok(true)
}
fn validate_assembly_report(value: Json, center: bool) -> mlua::Result<Json> {
    if center {
        part_velocity::motion_vector(&value, "AssemblyCenterOfMass")?;
    } else if value != json!({"$number":"inf"}) && !value.as_f64()
        .is_some_and(|n| n.is_finite() && n >= 0. && n <= f32::MAX as f64) {
        return Err(err("received AssemblyMass must be finite and nonnegative or positive infinity"));
    }
    Ok(value)
}

/// Center minus pivot, preserving local offsets even when both positions
/// would round to the same world coordinate.
pub(super) fn center_from_pivot(ctx: &WorldRef, id: &str, pivot: [f64; 3]) -> Option<[f64; 3]> {
    let members = mass_assembly_members(ctx, id).ok()?;
    assembly_relative_center(ctx, id, &members, pivot).ok()
}

pub(crate) fn assembly_center_for_motion(ctx: &WorldRef, id: &str) -> Option<[f64;3]> {
    let members = mass_assembly_members(ctx, id).ok()?;
    assembly_center_for_members(ctx, id, &members)
}

pub(crate) fn assembly_center_for_members(ctx: &WorldRef, id: &str, members: &[String]) -> Option<[f64;3]> {
    let center = mass_value_for_members(ctx, id, "AssemblyCenterOfMass", members).ok()?;
    part_velocity::motion_vector(&center, "AssemblyCenterOfMass").ok()
}

// Unanchored assemblies only need a ranked root when every part is massless.
fn for_each_mass_contributor(
    ctx: &WorldRef,
    id: &str,
    members: &[String],
    known_root: Option<&str>,
    mut visit: impl FnMut(&str) -> mlua::Result<()>,
) -> mlua::Result<()> {
    if members.is_empty() {
        return visit(id);
    }
    let mut contributed = false;
    for part in members.iter().map(String::as_str).chain(std::iter::once(id)) {
        if Some(part) != known_root && sheds_mass(ctx, part)? {
            continue;
        }
        visit(part)?;
        contributed = true;
    }
    if !contributed {
        visit(&mass_assembly_root(ctx, members, id)?)?;
    }
    Ok(())
}

fn mass_assembly_value(ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Json> {
    let members = mass_assembly_members(ctx, id)?;
    mass_value_for_members(ctx, id, key, &members)
}

pub(super) fn query_mass(
    ctx: &WorldRef, id: &str, key: &str, work: &mut usize,
) -> mlua::Result<Json> {
    if key == "Mass" {
        return Ok(json!(script_mass(ctx, id)?));
    }
    let members = mass_assembly_members(ctx, id)?;
    *work = work.saturating_add(members.len());
    mass_value_for_members(ctx, id, key, &members)
}

pub(super) fn mass_value_for_members(
    ctx: &WorldRef, id: &str, key: &str, members: &[String],
) -> mlua::Result<Json> {
    if key=="AssemblyCenterOfMass" {
        return Ok(json!({"$vector3":assembly_relative_center(ctx,id,members,[0.;3])?}));
    }
    if let Some(value) = current_mass_report(ctx,id,key,members,false)? {
        return Ok(value);
    }
    // Anchoring only grounds a part inside a WorldRoot: an anchored part in
    // ReplicatedStorage reads its own mass (Part 0.7, TrussPart 317.14, read on
    // a real 0.751 client, 23 Dec 2026), while an anchored Workspace part reads inf.
    let simulated = ctx.borrow().nodes.class_name(id) == Some("Terrain")
        || super::joint_graph::world_root(ctx, id).is_some();
    for part in members.iter().map(String::as_str).chain(std::iter::once(id)) {
        if simulated && part_mass_properties::anchored(ctx, part)? {
            return Ok(json!({"$number":"inf"}));
        }
    }
    let mut total = 0.;
    let mut total32 = 0f32;
    for_each_mass_contributor(ctx,id,members,None,|part| {
        let mass = part_mass_properties::read(ctx,part)?;
        total += mass;
        total32 += mass as f32;
        Ok(())
    })?;
    if !total.is_finite() || total <= 0. || total > f32::MAX as f64 || !total32.is_finite() {
        return Err(err("assembly mass exceeds finite range"));
    }
    Ok(json!(total32 as f64))
}

// Compute point minus center without rounding a small local centroid into
// a large world coordinate. Keep the usual report and root precedence.
fn assembly_lever_arm(ctx:&WorldRef, id:&str, members:&[String], point:[f64;3]) -> mlua::Result<[f64;3]> {
    Ok(assembly_relative_center(ctx,id,members,point)?.map(|v| -v))
}

fn current_mass_report(
    ctx: &WorldRef, id: &str, key: &str, members: &[String], is_center:bool,
) -> mlua::Result<Option<Json>> {
    if let Ok(value) = world::get_property(ctx, id, key) {
        if !value.is_null() && !mass_assembly_authored(ctx, id, members, is_center)
            && mass_assembly_report_current(ctx, id, members, key)? {
            return validate_assembly_report(value, is_center).map(Some);
        }
    }
    Ok(None)
}

fn assembly_relative_center(ctx:&WorldRef,id:&str,members:&[String],origin:[f64;3]) -> mlua::Result<[f64;3]> {
    let key = "AssemblyCenterOfMass";
    if let Some(value) = current_mass_report(ctx,id,key,members,true)? {
        return Ok(sub3(part_velocity::motion_vector(&value,key)?,origin));
    }
    // No mass weighting or root choice is needed for a single rigid part.
    if members.is_empty() {
        return mass_relative_center(ctx,id,origin);
    }
    // Roblox (real 0.751): an anchored assembly's center is mass-weighted
    // too (an anchored 2x3x4 part welded to a 1x1x1 part 2 studs above it
    // reads 0.08 studs above the anchored part's center). The anchored part
    // is the root, and a root keeps its mass even when Massless: two welded
    // 2-stud cubes 4 studs apart read their midpoint with the anchored one
    // Massless, and the anchored one's center with the other Massless.
    let mut anchored_root = None;
    for part in members.iter().map(String::as_str).chain(std::iter::once(id)) {
        if part_mass_properties::anchored(ctx, part)? {
            anchored_root = Some(part);
            break;
        }
    }
    match (weighted_center(ctx, id, members, anchored_root, origin), anchored_root) {
        // A received member whose mass is not known yet (a partial snapshot)
        // leaves an anchored assembly centered on its anchored root.
        (Err(_), Some(root)) => mass_relative_center(ctx, root, origin),
        (center, _) => center,
    }
}

fn weighted_center(
    ctx: &WorldRef, id: &str, members: &[String], root: Option<&str>, origin: [f64; 3],
) -> mlua::Result<[f64; 3]> {
    let mut total = 0.;
    let mut weighted = [0.; 3];
    for_each_mass_contributor(ctx, id, members, root, |part| {
        let mass = part_mass_properties::read(ctx, part)?;
        total += mass;
        let center = mass_relative_center(ctx, part, origin)?;
        for axis in 0..3 {
            weighted[axis] += mass * center[axis];
        }
        Ok(())
    })?;
    if !total.is_finite() || total <= 0. || total > f32::MAX as f64 {
        return Err(err("assembly mass exceeds finite range"));
    }
    for (value,offset) in weighted.iter_mut().zip(origin) {
        *value /= total;
        if !value.is_finite() || (*value+offset).abs() > f32::MAX as f64 {
            return Err(err("assembly center exceeds finite range"));
        }
    }
    Ok(weighted)
}
fn mass_getter(lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Option<Value>> {
    if !world::is_a(ctx, id, "BasePart") {
        return Ok(None);
    }
    if key == "AssemblyMass" || key == "AssemblyCenterOfMass" {
        return Ok(Some(values::from_json(
            lua,
            &mass_assembly_value(ctx, id, key)?,
        )?));
    }
    if key == "CenterOfMass" {
        let local = mass_local_center(ctx, id)?;
        return Ok(Some(Value::Vector(Vector::new(local[0] as f32, local[1] as f32, local[2] as f32))));
    }
    if key == "CurrentPhysicalProperties" {
        return Ok(Some(values::from_json(lua,&part_mass_properties::effective(ctx,id)?)?));
    }
    if key == "Mass" {
        return Ok(Some(Value::Number(script_mass(ctx, id)?)));
    }
    Ok(None)
}

#[derive(Clone, PartialEq)]
pub(super) struct GroupRow {
    pub(super) id: u8,
    pub(super) mask: u32,
    pub(super) name: String,
}
#[derive(Clone, PartialEq)]
pub(super) struct GroupTable {
    pub(super) rows: Vec<GroupRow>,
    pub(super) complete: bool,
}

// Direct API queries use an all-ones fallback for missing names, not the
// mutable mask of the registered group named "Default".
pub(super) fn named_groups_collidable(rows: &[GroupRow], first: &str, second: &str) -> bool {
    let row = |name: &str| rows.iter().find(|r| r.name == name);
    match (row(first), row(second)) {
        (Some(a), Some(b)) => a.mask & (1 << b.id) != 0 && b.mask & (1 << a.id) != 0,
        _ => true,
    }
}

impl GroupTable {
    pub(super) fn collidable(&self, first: &str, second: &str) -> bool {
        // The decoder requires Default and sorts by numeric ID.
        let row = |name: &str| self.rows.iter().find(|r| r.name == name).unwrap_or(&self.rows[0]);
        let (a, b) = (row(first), row(second));
        a.mask & (1 << b.id) != 0 && b.mask & (1 << a.id) != 0
    }
}

struct WorkspaceGroups {
    id: Box<str>,
    physics_service: Option<Box<str>>,
    epoch: u64,
    workspace_revision: u64,
    sequence: u64,
    tolerate_unknown_sets: bool,
    table: Rc<GroupTable>,
}

/// Repeated spatial queries share only a successful Workspace lookup. Node
/// epochs include local writes, sequence covers receipts, and the service
/// id distinguishes remaps. A WorldModel may have its own group matrix.
pub(super) fn query_groups(world: &world::World, root: &str) -> mlua::Result<Rc<GroupTable>> {
    let physics_service = world.services.get("PhysicsService").map(String::as_str);
    if world.services.get("Workspace").map(String::as_str) != Some(root) || root.len() > 128
        || physics_service.is_some_and(|id| id.len() > 128)
    {
        return group_table_in_world(world, root).map(Rc::new);
    }
    let epoch = world.nodes.epoch();
    if let Some(last) = world.ray_cache.borrow().groups.as_deref() {
        if last.epoch == epoch
            && last.workspace_revision == world.snapshot.workspace_revision
            && last.sequence == world.sequence
            && last.id.as_ref() == root
            && last.physics_service.as_deref() == physics_service
            && last.tolerate_unknown_sets == world.tolerate_unknown_sets
        {
            return Ok(Rc::clone(&last.table));
        }
    }
    let table = Rc::new(group_table_in_world(world, root)?);
    // Legacy group names have no fixed width. Never retain an oversized row.
    if table.rows.iter().map(|row| row.name.len()).sum::<usize>() <= 4096 {
        world.ray_cache.borrow_mut().groups = Some(Box::new(WorkspaceGroups {
            id: root.into(),
            physics_service: physics_service.map(Into::into),
            epoch,
            workspace_revision: world.snapshot.workspace_revision,
            sequence: world.sequence,
            tolerate_unknown_sets: world.tolerate_unknown_sets,
            table: Rc::clone(&table),
        }));
    }
    Ok(table)
}

fn next_collision_byte(bytes: &[u8], p: &mut usize) -> mlua::Result<u8> {
    let v = *bytes
        .get(*p)
        .ok_or_else(|| err("truncated CollisionGroupData"))?;
    *p += 1;
    Ok(v)
}
fn group_table(ctx: &WorldRef, root: &str) -> mlua::Result<GroupTable> {
    group_table_in_world(&ctx.borrow(), root)
}

pub(super) fn prefers_text_groups(world: &world::World, target: &str) -> bool {
    let data = world::local_data(world, target);
    let binary = "CollisionGroupData";
    let text = "CollisionGroups";
    let local = |key| data.is_some_and(|d| d.local_overrides.contains_key(key));
    if local(binary) || local(text) {
        !local(binary)
    } else if let Some(p) = world.nodes.projected(target) {
        crate::physics_properties::latest_key(p.raw(), binary, text) == text
    } else {
        data.is_some_and(|d| d.revisions.get(text) > d.revisions.get(binary))
    }
}

pub(super) fn group_table_in_world(world: &world::World, root: &str) -> mlua::Result<GroupTable> {
    let mut candidate = Some(root.to_owned());
    let mut resolved = None;
    let mut remaining = world.nodes.len();
    while let Some(id) = candidate {
        if remaining == 0 { break; }
        remaining -= 1;
        if world.nodes.class_name(&id).is_some_and(|c| {
            c == "Workspace"
                || c == "WorldModel"
                || world::class_chain(c)
                    .iter()
                    .any(|base| base == "Workspace" || base == "WorldModel")
        }) {
            resolved = Some(id);
            break;
        }
        candidate = world.nodes.parent(&id).flatten();
    }
    let workspace_id = world.services.get("Workspace").cloned();
    let root = resolved.unwrap_or_else(|| workspace_id.clone().unwrap_or_else(|| root.to_owned()));
    // A WorldModel owns a separate matrix even when parented to Workspace.
    // Opting in switches the lookup source, never the model's stored rows.
    let model = world.nodes.class_name(&root) == Some("WorldModel");
    let independent = model
        && !matches!(
            world::get_property_from_world(world, &root, "UseWorkspaceCollisionGroups"),
            Ok(Json::Bool(true))
        );
    let source = if model && !independent {
        workspace_id.as_deref()
    } else {
        Some(root.as_str())
    };
    groups_from_source(world, source, independent)
}

// Saving a model must read its own rows even when queries inherit Workspace.
pub(super) fn stored_model_groups(world: &world::World, id: &str) -> mlua::Result<GroupTable> {
    groups_from_source(world, Some(id), true)
}

fn groups_from_source(
    world: &world::World,
    source: Option<&str>,
    independent: bool,
) -> mlua::Result<GroupTable> {
    let read_group_prop = |target: &str| {
        if prefers_text_groups(world, target) {
            return world::get_property_from_world(world,target,"CollisionGroups").ok().map(|v| (v,true));
        }
        if let Ok(v) = world::get_property_from_world(world, target, "CollisionGroupData") {
            Some((v, false))
        } else if let Ok(v) = world::get_property_from_world(world, target, "CollisionGroups") {
            Some((v, true))
        } else {
            None
        }
    };
    let (raw, legacy) = if let Some(found) = source.and_then(read_group_prop)
        .or_else(|| {
            if independent { return None; }
            // A streamed service may precede its entry in the service map.
            let id = world.services.get("PhysicsService")
                .filter(|id| world.nodes.is_live(id) && world.nodes.class_name(id) == Some("PhysicsService"))
                .cloned().or_else(|| world.nodes.first_live_id_of_class("PhysicsService"))?;
            read_group_prop(&id)
        })
        .map(|(value, legacy)| (std::borrow::Cow::Owned(value), legacy))
        // Resolve both received encodings before either host encoding. A
        // supplied binary matrix must never mask a received legacy matrix.
        .or_else(|| {
            if independent {
                return None;
            }
            let settings = world.snapshot.get("client_api")?.get("workspaceSettings")?;
            if let Some(data) = settings.get("CollisionGroupData").filter(|v| !v.is_null()) {
                return Some((std::borrow::Cow::Borrowed(data), false));
            }
            settings.get("CollisionGroups").filter(|v| !v.is_null())
                .map(|v| (std::borrow::Cow::Borrowed(v), true))
        })
    {
        found
    } else {
        return Ok(GroupTable {
            rows: vec![GroupRow {
                id: 0,
                mask: u32::MAX,
                name: "Default".into(),
            }],
            complete: independent,
        });
    };
    decode_group_table(&raw, legacy)
}

pub(super) fn decode_group_table(raw: &Json, legacy: bool) -> mlua::Result<GroupTable> {
    let bytes = if legacy {
        Vec::new()
    } else if let Some(data) = raw.as_str() {
        if data.len() > 4096 {
            return Err(err("collision group data exceeds limit"));
        }
        data.as_bytes().to_vec()
    } else {
        let hex = raw
            .get("$bytes_hex")
            .and_then(Json::as_str)
            .ok_or_else(|| err("CollisionGroupData requires bytes"))?;
        if hex.len() % 2 != 0 || hex.len() > 8192 {
            return Err(err("invalid CollisionGroupData bytes"));
        }
        hex.as_bytes()
            .chunks_exact(2)
            .map(|c| {
                u8::from_str_radix(std::str::from_utf8(c).unwrap_or(""), 16)
                    .map_err(|_| err("invalid CollisionGroupData hex"))
            })
            .collect::<mlua::Result<Vec<_>>>()?
    };
    let mut rows = Vec::new();
    if legacy {
        let s = raw.as_str().ok_or_else(|| err("legacy CollisionGroups requires a string"))?;
        if s.is_empty() {
            rows.push(GroupRow {
                id: 0,
                mask: u32::MAX,
                name: "Default".into(),
            })
        } else {
            for row in s.split('\\') {
                if rows.len() == 32 {
                    return Err(err("invalid collision group count"));
                }
                let mut x = row.split('^');
                let name = x.next().unwrap_or("");
                let id = x
                    .next()
                    .ok_or_else(|| err("malformed legacy CollisionGroups"))?
                    .parse::<u8>()
                    .map_err(|_| err("invalid collision group id"))?;
                let mask = x
                    .next()
                    .ok_or_else(|| err("malformed legacy CollisionGroups"))?
                    .parse::<i64>()
                    .map_err(|_| err("invalid collision mask"))?;
                if x.next().is_some()
                    || id >= 32
                    || mask < i32::MIN as i64
                    || mask > u32::MAX as i64
                {
                    return Err(err("invalid legacy CollisionGroups"));
                }
                rows.push(GroupRow {
                    id,
                    mask: mask as u32,
                    name: name.into(),
                })
            }
        }
    } else if bytes.is_empty() {
        rows.push(GroupRow {
            id: 0,
            mask: u32::MAX,
            name: "Default".into(),
        })
    } else {
        let mut p = 0;
        if next_collision_byte(&bytes, &mut p)? != 1 {
            return Err(err("unsupported CollisionGroupData version"));
        }
        let n = next_collision_byte(&bytes, &mut p)? as usize;
        if n == 0 || n > 32 {
            return Err(err("invalid collision group count"));
        }
        for _ in 0..n {
            let id = next_collision_byte(&bytes, &mut p)?;
            if next_collision_byte(&bytes, &mut p)? != 4 {
                return Err(err("unsupported collision mask width"));
            }
            let mut mask = 0u32;
            for shift in (0..32).step_by(8) {
                mask |= (next_collision_byte(&bytes, &mut p)? as u32) << shift
            }
            let len = next_collision_byte(&bytes, &mut p)? as usize;
            let end = p + len;
            if end > bytes.len() {
                return Err(err("truncated collision group name"));
            }
            let name = std::str::from_utf8(&bytes[p..end])
                .map_err(|_| err("collision group name must be UTF-8"))?
                .to_owned();
            p = end;
            rows.push(GroupRow { id, mask, name })
        }
        if p != bytes.len() {
            return Err(err("trailing CollisionGroupData bytes"));
        }
    }
    let mut ids = 0u32;
    let mut names = std::collections::HashSet::new();
    for r in &rows {
        if r.id >= 32
            || ids & (1 << r.id) != 0
            || !names.insert(r.name.as_str())
            || (r.id == 0) != (r.name == "Default")
        {
            return Err(err("duplicate or out-of-range collision group ID/name"));
        }
        ids |= 1 << r.id
    }
    if ids & 1 == 0 {
        return Err(err("collision group data lacks Default"));
    }
    rows.sort_by_key(|r| r.id);
    Ok(GroupTable {
        rows,
        complete: true,
    })
}
// Share the spatial-query decoder and cache. Do not expand excluded groups
// into a quadratic list of part pairs, or scan untouched map geometry.
pub(super) struct PhysicsGroups {
    ctx: WorldRef,
    table: Rc<GroupTable>,
    /// Each part's group row, read once per step: contact filtering asks
    /// for the same parts many times (a tenth of Brookhaven's VM time
    /// went to re-reading CollisionGroup strings).
    rows: RefCell<std::collections::HashMap<Box<str>, u8, foldhash::fast::RandomState>>,
}

// Retain only immutable rows in the sleep tracker, never the world itself.
#[derive(Default, PartialEq)]
pub(super) struct GroupRules(Option<Rc<GroupTable>>, bool);

impl PhysicsGroups {
    pub(super) fn rules(groups: Option<&Self>, filter_touches: bool) -> GroupRules {
        GroupRules(groups.map(|g| g.table.clone()), filter_touches)
    }

    pub(super) fn read(ctx: &WorldRef, root: &str) -> Option<Self> {
        let table = query_groups(&ctx.borrow(), root).ok()?;
        let used = table.rows.iter().fold(0u32, |bits, r| bits | (1 << r.id));
        if table.rows.iter().all(|r| r.mask & used == used) {
            return None;
        }
        Some(Self { ctx: ctx.clone(), table, rows: RefCell::default() })
    }

    fn row(&self, w: &world::World, id: &str) -> &GroupRow {
        let cached = self.rows.borrow().get(id).copied();
        let index = cached.unwrap_or_else(|| {
            let name = read_collision_group_cow(w, id, w.nodes.class_name(id).unwrap_or("Part"), &self.table);
            // Unknown names use Default, the first row (see collidable).
            let index = self.table.rows.iter().position(|r| r.name == name.as_ref()).unwrap_or(0) as u8;
            self.rows.borrow_mut().insert(id.into(), index);
            index
        });
        &self.table.rows[index as usize]
    }

    pub(super) fn excludes(&self, a: &str, b: &str) -> bool {
        let w = self.ctx.borrow();
        let (a, b) = (self.row(&w, a), self.row(&w, b));
        !(a.mask & (1 << b.id) != 0 && b.mask & (1 << a.id) != 0)
    }
}

fn can_collide_with(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let v = args
        .into_iter()
        .next()
        .ok_or_else(|| err("CanCollideWith requires another BasePart"))?;
    if !world::instance_belongs_to(&v, ctx) {
        return Err(err("CanCollideWith requires two live BaseParts"));
    }
    let other = world::instance_id(&v).unwrap();
    if !world::is_a(ctx, id, "BasePart") || !world::is_a(ctx, &other, "BasePart") {
        return Err(err("CanCollideWith requires two live BaseParts"));
    }
    let a = world::get_property(ctx, id, "CanCollide")?
        .as_bool()
        .ok_or_else(|| err("part CanCollide is unavailable"))?;
    let b = world::get_property(ctx, &other, "CanCollide")?
        .as_bool()
        .ok_or_else(|| err("part CanCollide is unavailable"))?;
    if !a || !b {
        return Ok(MultiValue::from_vec(vec![Value::Boolean(false)]));
    }
    let group = |id: &str| {
        world::get_property(ctx, id, "CollisionGroup")
            .ok()
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| "Default".into())
    };
    let g1 = group(id);
    let g2 = group(&other);
    let t = group_table(ctx, id)?;
    // An incomplete matrix treats unknown groups as Default (see above).
    Ok(MultiValue::from_vec(vec![Value::Boolean(t.collidable(&g1,&g2))]))
}
pub(super) fn numeric_group_name(table: &GroupTable, number: u8) -> &str {
    if number == 0 { return "Default"; }
    table.rows.iter().find(|row| row.id == number)
        .map_or("Default", |row| row.name.as_str())
}

pub(super) fn received_group_name(world: &world::World, id: &str, number: u8) -> String {
    if number == 0 { return "Default".into(); }
    group_table_in_world(world, id)
        .map_or_else(|_| "Default".into(), |table| numeric_group_name(&table, number).into())
}

pub(super) fn group_name_for_id(ctx: &WorldRef, id: &str, number: i64) -> mlua::Result<Option<String>> {
    if number == 0 { return Ok(Some("Default".into())); }
    Ok(group_table(ctx,id)?.rows.into_iter()
        .find(|row| i64::from(row.id) == number).map(|row| row.name))
}

fn collision_group_id_getter(
    _lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
) -> mlua::Result<Option<Value>> {
    if key != "CollisionGroupId" || !world::is_a(ctx, id, "BasePart") {
        return Ok(None);
    }
    Ok(Some(Value::Integer(current_group_id(ctx, id)?)))
}

pub(super) fn current_group_id(ctx: &WorldRef, id: &str) -> mlua::Result<i64> {
    let key = "CollisionGroupId";
    // Studio retains explicitly assigned IDs even without a named row.
    if let Some(number) = ctx.borrow().nodes.get(id).and_then(|n| {
        if let Some(value) = n.local_overrides.get(key) { return value.as_i64(); }
        // Local clones flatten overrides into their property layer. Zero is
        // the constructor default, not an explicit override of a named group.
        if n.server_owned || n.local_overrides.contains_key("CollisionGroup") { return None; }
        n.properties.get(key)?.as_i64().filter(|id| *id != 0)
    }) {
        return Ok(number);
    }
    let name = world::get_property(ctx, id, "CollisionGroup")
        .ok()
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "Default".into());
    group_id_for_name(ctx, id, &name)
}

pub(super) fn group_id_for_name(ctx: &WorldRef, id: &str, name: &str) -> mlua::Result<i64> {
    if name == "Default" { return Ok(0); }
    let t = group_table(ctx, id)?;
    Ok(group_id_in_table(&t, name))
}

pub(super) fn group_id_in_table(t: &GroupTable, name: &str) -> i64 {
    if name == "Default" { return 0; }
    // Without the place's group definitions a named group has no id, the same answer as
    // for a name the definitions do not list. A property read never fails on one part
    // and succeeds on the next.
    if !t.complete {
        return -1;
    }
    t.rows.iter().find(|r| r.name == name).map_or(-1, |r| i64::from(r.id))
}
fn no_collision_constraints(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    _args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !world::is_a(ctx, id, "BasePart") {
        return Err(err("GetNoCollisionConstraints requires a BasePart"));
    }
    let w = ctx.borrow();
    let root = super::joint_graph::world_root(ctx, id);
    let mut found = match root.as_deref() {
        Some(root) => super::joint_graph::registered_exclusions(&w, root, id, None)
            .map(str::to_owned).collect::<Vec<_>>(),
        None => Vec::new(),
    };
    drop(w);
    found.sort_unstable();
    let t = lua.create_table_with_capacity(found.len(), 0)?;
    for (i, id) in found.iter().enumerate() {
        t.raw_set(i + 1, world::instance(lua, ctx, id)?)?
    }
    Ok(single_return(Value::Table(t)))
}

fn collision_api(
    lua: &Lua,
    ctx: &WorldRef,
    receiver: &str,
    method: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let vals: Vec<Value> = args.into_iter().collect();
    let is_service = ctx
        .borrow()
        .nodes
        .get(receiver)
        .is_some_and(|n| n.class_name == "PhysicsService");
    // 0.751 (sub_100785544 and its siblings): each deprecated PhysicsService
    // method logs its warning the first time it is called (a flag per method
    // on the service), before doing anything else.
    if is_service {
        let deprecated = match method {
            "GetCollisionGroups" => Some("GetCollisionGroups is deprecated, please use GetRegisteredCollisionGroups instead."),
            "CollisionGroupContainsPart" => Some("CollisionGroupContainsPart is deprecated, please use BasePart.CollisionGroup instead."),
            "SetPartCollisionGroup" => Some("SetPartCollisionGroup is deprecated, please use BasePart.CollisionGroup instead."),
            "GetCollisionGroupId" => Some("GetCollisionGroupId is deprecated."),
            "GetCollisionGroupName" => Some("GetCollisionGroupName is deprecated."),
            "CreateCollisionGroup" => Some("CreateCollisionGroup is deprecated, please use RegisterCollisionGroup instead."),
            "RemoveCollisionGroup" => Some("RemoveCollisionGroup is deprecated, please use UnregisterCollisionGroup instead."),
            _ => None,
        };
        if let Some(text) = deprecated {
            let key = format!("Rove.DeprecatedCollisionWarned.{method}");
            if !lua.named_registry_value::<bool>(&key).unwrap_or(false) {
                lua.set_named_registry_value(&key, true)?;
                super::source_helpers::engine_warning(
                    lua,
                    ctx,
                    &format!("{text} More info: https://devforum.roblox.com/t/updates-to-collision-groups/1990215"),
                )?;
            }
        }
    }
    let root = if is_service {
        ctx.borrow()
            .services
            .get("Workspace")
            .cloned()
            .ok_or_else(|| err("Workspace collision state is unavailable"))?
    } else {
        receiver.to_owned()
    };
    if !is_service && !world::is_a(ctx, &root, "WorldRoot") {
        return Err(err(
            "collision group method requires a live WorldRoot or PhysicsService",
        ));
    }
    if matches!(
        method,
        "RegisterCollisionGroup"
            | "CreateCollisionGroup"
            | "UnregisterCollisionGroup"
            | "RemoveCollisionGroup"
            | "RenameCollisionGroup"
            | "CollisionGroupSetCollidable"
    ) {
        // 0.751: a running client refuses every definition change, on
        // PhysicsService (sub_1007850DC) and on a WorldRoot (sub_1007CA9E4).
        // The two deprecated forms check the name first (sub_100785414).
        if is_service && matches!(method, "CreateCollisionGroup" | "RemoveCollisionGroup") {
            let name = match vals.first() {
                Some(value @ (Value::String(_) | Value::Integer(_) | Value::Number(_))) => lua
                    .coerce_string(value.clone())?
                    .and_then(|s| s.to_str().ok().map(|s| s.to_string()))
                    .unwrap_or_default(),
                _ => return Err(err("Argument 1 missing or nil")),
            };
            if name.is_empty() {
                return Err(err("Collision group requires a valid name."));
            }
            if name == "Default" {
                return Err(err("Can not use/change the Default collision group."));
            }
            if name.len() > 100 {
                return Err(err("Collision group name length cannot exceed 100 chars"));
            }
        }
        return Err(err("This API can only be used on the server!"));
    }
    if method == "GetMaxCollisionGroups" {
        return Ok(MultiValue::from_vec(vec![Value::Integer(32)]));
    }
    let t = group_table(ctx, &root)?;
    let name = |i: usize| -> mlua::Result<String> {
        match vals.get(i) {
            Some(Value::String(s)) => s
                .to_str()
                .map(|s| s.to_string())
                .map_err(|_| err("invalid collision group name")),
            _ => Err(err("collision group name requires a string")),
        }
    };
    let out = match method {
        "GetRegisteredCollisionGroups" | "GetCollisionGroups" => {
            if !t.complete {
                return Err(err("collision group definitions are unavailable"));
            }
            let arr = lua.create_table_with_capacity(t.rows.len(), 0)?;
            for (i, r) in t.rows.iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", r.name.clone())?;
                row.set(
                    "mask",
                    if r.mask & 0x80000000 != 0 {
                        r.mask as i64 - 0x1_0000_0000i64
                    } else {
                        r.mask as i64
                    },
                )?;
                if method == "GetCollisionGroups" {
                    row.set("id", r.id)?
                }
                arr.raw_set(i + 1, row)?
            }
            Value::Table(arr)
        }
        "CollisionGroupsAreCollidable" => {
            let a = name(0)?;
            let b = name(1)?;
            Value::Boolean(named_groups_collidable(&t.rows, &a, &b))
        }
        "IsCollisionGroupRegistered" | "GetCollisionGroupId" => {
            let n = name(0)?;
            if method == "GetCollisionGroupId" && n != "Default" && !t.complete {
                return Err(err("collision group definitions are unavailable"));
            }
            let r = t.rows.iter().find(|r| r.name == n);
            if method == "IsCollisionGroupRegistered" {
                Value::Boolean(r.is_some())
            } else {
                Value::Integer(
                    r.ok_or_else(|| err("collision group is not registered"))?
                        .id as i64,
                )
            }
        }
        "GetCollisionGroupName" => {
            let n = match vals.first() {
                Some(Value::Integer(i)) if (0..32).contains(i) => *i as u8,
                _ => return Err(err("collision group ID must be from 0 to 31")),
            };
            if n != 0 && !t.complete {
                return Err(err("collision group definitions are unavailable"));
            }
            Value::String(
                lua.create_string(
                    t.rows
                        .iter()
                        .find(|r| r.id == n)
                        .map(|r| r.name.as_str())
                        .unwrap_or(""),
                )?,
            )
        }
        "CollisionGroupContainsPart" | "SetPartCollisionGroup" => {
            let setter = method == "SetPartCollisionGroup";
            let (part, n) = if setter {
                (vals.first().ok_or_else(|| err("part expected"))?, name(1)?)
            } else {
                (vals.get(1).ok_or_else(|| err("part expected"))?, name(0)?)
            };
            if !world::instance_belongs_to(part, ctx) {
                return Err(err("collision membership requires a live BasePart"));
            }
            let id = world::instance_id(part).unwrap();
            if !world::is_a(ctx, &id, "BasePart") {
                return Err(err("collision membership requires a live BasePart"));
            }
            if n != "Default" && !t.complete {
                return Err(err("collision group definitions are unavailable"));
            }
            if !t.rows.iter().any(|r| r.name == n) {
                return Err(err("collision group is not registered"));
            }
            if setter {
                world::set_property(lua, ctx, &id, "CollisionGroup", Json::String(n.into()))?;
                Value::Nil
            } else {
                let actual = world::get_property(ctx, &id, "CollisionGroup")
                    .ok()
                    .and_then(|v| v.as_str().map(ToOwned::to_owned))
                    .unwrap_or_else(|| "Default".into());
                Value::Boolean(actual == n)
            }
        }
        _ => return Err(err(format!("unknown collision group method {method}"))),
    };
    Ok(MultiValue::from_vec(if matches!(out, Value::Nil) {
        vec![]
    } else {
        vec![out]
    }))
}

macro_rules! group_methods {($(($fn:ident,$method:literal)),* $(,)?)=>{$(fn $fn(lua:&Lua,ctx:&WorldRef,id:&str,args:MultiValue)->mlua::Result<MultiValue>{collision_api(lua,ctx,id,$method,args)})*}}
group_methods!(
    (g_max, "GetMaxCollisionGroups"),
    (g_registered, "GetRegisteredCollisionGroups"),
    (g_collidable, "CollisionGroupsAreCollidable"),
    (g_is_registered, "IsCollisionGroupRegistered"),
    (g_get_id, "GetCollisionGroupId"),
    (g_get_name, "GetCollisionGroupName"),
    (g_get_groups, "GetCollisionGroups"),
    (g_contains, "CollisionGroupContainsPart"),
    (g_set_part, "SetPartCollisionGroup"),
    (g_register, "RegisterCollisionGroup"),
    (g_create, "CreateCollisionGroup"),
    (g_unregister, "UnregisterCollisionGroup"),
    (g_remove, "RemoveCollisionGroup"),
    (g_rename, "RenameCollisionGroup"),
    (g_set_collidable, "CollisionGroupSetCollidable")
);

#[path = "fluid_surface.rs"]
pub(super) mod fluid_surface;

pub(crate) mod terrain_voxels {
    use super::*;
    use std::collections::HashMap;
    mod channels;
    mod legacy;
    mod regions;
    mod snapshot;
    pub(crate) mod water;

    pub(crate) const CELL_SIZE: f64 = 4.0;
    const HALF_CELL: f64 = 2.0;
    const MAX_TERRAIN_CELLS: usize = 65_536;
    const MAX_READ_WRITE_CELLS: usize = 32_768;
    const MAX_EDIT_SCAN_CELLS: i64 = 262_144;
    pub(crate) const MATERIAL_AIR: i32 = 1792;
    pub(crate) const MATERIAL_WATER: i32 = 2048;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Voxel {
        // Material and occupancy are the legacy ReadVoxels / physics view.
        // A water-only cell stores Water here. Mixed cells additionally
        // carry liquid, and custom slots read as Grass in the legacy view.
        pub material: i32,
        pub occupancy: u8,
        liquid: u8,
        custom_slot: u8,
    }

    const _: () = assert!(std::mem::size_of::<Voxel>() == 8);

    impl Voxel {
        fn new(material: i32, occupancy: u8) -> Self {
            Self { material, occupancy, liquid: 0, custom_slot: 0 }
        }

        fn replaced(self, from: i32, to: i32) -> Option<Self> {
            if from == MATERIAL_WATER && self.material != MATERIAL_WATER {
                if self.liquid == 0 { return None; }
                let mut next = Self { liquid: 0, ..self };
                if to != MATERIAL_AIR {
                    // Only one solid slot fits in a cell. As for snapshot
                    // reads, retain the larger contributor, preferring the
                    // existing solid (including its custom slot) on ties.
                    let added = self.liquid.min(255 - self.occupancy);
                    next.occupancy += added;
                    if added > self.occupancy {
                        next.material = to;
                        next.custom_slot = 0;
                    }
                }
                return Some(next);
            }
            if self.custom_slot != 0 || self.material != from { return None; }
            Some(match to {
                MATERIAL_AIR if self.liquid > 0 => Self::new(MATERIAL_WATER, self.liquid),
                MATERIAL_AIR => Self::new(MATERIAL_AIR, 0),
                MATERIAL_WATER => Self::new(MATERIAL_WATER, self.occupancy.saturating_add(self.liquid)),
                _ => Self { material: to, ..self },
            })
        }

        fn query_material(self, slots: &terrain_materials::QuerySlots, layer: i32) -> i32 {
            if layer == MATERIAL_WATER { layer } else { slots.resolve(layer, self.custom_slot) }
        }

        fn solid_height(self) -> f64 {
            if matches!(self.material, MATERIAL_WATER | MATERIAL_AIR) { 0. }
            else { f64::from(self.occupancy) * (CELL_SIZE / 255.) }
        }

        fn layers(self, ignore_water: bool) -> impl Iterator<Item = (f64, f64, i32)> {
            let height = self.solid_height();
            let solid = (height > 0.).then_some((0., height, self.material));
            let liquid = if ignore_water { None } else {
                water::layer(self).map(|(lo, hi)| (lo, hi, MATERIAL_WATER))
            };
            [solid, liquid].into_iter().flatten()
        }
    }

    fn slab(cell: [i32; 3], lo: f64, hi: f64) -> ([f64; 3], [f64; 3]) {
        let [x,y,z] = cell.map(|n| f64::from(n) * CELL_SIZE);
        ([x + HALF_CELL, y + (lo + hi) * 0.5, z + HALF_CELL],
         [HALF_CELL, (hi - lo) * 0.5, HALF_CELL])
    }

    #[derive(Default)]
    pub(crate) struct TerrainGrid {
        edited: EditPatches,
        cells: HashMap<[i32; 3], Voxel>,
        cuts: Option<snapshot::Cuts>,
        water: water::Counts,
        bounds_min: [i32; 3],
        bounds_max: [i32; 3],
        bounds_dirty: bool,
    }

    impl TerrainGrid {
        #[inline]
        fn is_empty(&self) -> bool {
            self.cells.is_empty()
        }

        #[inline]
        fn len(&self) -> usize {
            self.cells.len()
        }

        fn clear(&mut self) {
            self.cells.clear();
            self.water = water::Counts::default();
            self.cells.shrink_to(0);
            self.bounds_min = [0; 3];
            self.bounds_max = [0; 3];
            self.bounds_dirty = false;
        }

        fn set_voxel(&mut self, cell: [i32; 3], material: i32, occupancy: u8) -> mlua::Result<()> {
            self.set_cell(cell, Voxel::new(material, occupancy))
        }

        fn set_cell(&mut self, cell: [i32; 3], voxel: Voxel) -> mlua::Result<()> {
            // An absent sparse cell can still be solid in the snapshot.
            // Only skip an empty write when no snapshot cut is needed.
            let old = self.cells.get(&cell).copied();
            let empty = voxel.material == MATERIAL_AIR || voxel.occupancy == 0;
            if old == Some(voxel) || (old.is_none() && self.cuts.is_none() && empty) {
                return Ok(());
            }
            if !empty && old.is_none() && self.cells.len() >= MAX_TERRAIN_CELLS {
                return Err(err("Terrain sparse voxel cell limit (65536) exceeded"));
            }
            self.edited.add(cell);
            if let Some(cuts) = &mut self.cuts {
                cuts.record(cell);
                if let Some(undo) = &mut cuts.undo {
                    if old.is_some() || !empty {
                        undo.push((cell, old));
                    }
                }
            }
            if empty {
                if let Some(old) = self.cells.remove(&cell) {
                    self.water.change(cell, Some(old), None);
                    if self.cells.is_empty() {
                        self.bounds_min = [0; 3];
                        self.bounds_max = [0; 3];
                        self.bounds_dirty = false;
                    } else if (0..3)
                        .any(|i| cell[i] == self.bounds_min[i] || cell[i] == self.bounds_max[i])
                    {
                        self.bounds_dirty = true;
                    }
                }
                return Ok(());
            }
            let was_empty = self.cells.is_empty();
            if let Some(existing) = self.cells.get_mut(&cell) {
                self.water.change(cell, Some(*existing), Some(voxel));
                *existing = voxel;
                return Ok(());
            }
            self.water.change(cell, None, Some(voxel));
            self.cells.insert(cell, voxel);
            if was_empty {
                self.bounds_min = cell;
                self.bounds_max = cell;
                self.bounds_dirty = false;
            } else if !self.bounds_dirty {
                for i in 0..3 {
                    self.bounds_min[i] = self.bounds_min[i].min(cell[i]);
                    self.bounds_max[i] = self.bounds_max[i].max(cell[i]);
                }
            }
            Ok(())
        }

        fn refresh_bounds_if_dirty(&mut self) {
            if !self.bounds_dirty {
                return;
            }
            self.bounds_dirty = false;
            let mut iter = self.cells.keys();
            let Some(&first) = iter.next() else {
                self.bounds_min = [0; 3];
                self.bounds_max = [0; 3];
                return;
            };
            let mut lo = first;
            let mut hi = first;
            for &c in iter {
                for i in 0..3 {
                    lo[i] = lo[i].min(c[i]);
                    hi[i] = hi[i].max(c[i]);
                }
            }
            self.bounds_min = lo;
            self.bounds_max = hi;
        }
    }

    struct TerrainWorldEntry {
        world: Weak<RefCell<world::World>>,
        // A worker can install a different scene into the same Rc.
        uid: u64,
        grids: HashMap<String, TerrainGrid>,
    }

    thread_local! {
        static TERRAIN_STORE: RefCell<HashMap<usize, TerrainWorldEntry>> =
            RefCell::new(HashMap::new());
    }

    #[derive(Default)]
    struct VoxelStorage {
        bytes: usize,
        seen: std::collections::HashSet<*const Json>,
        first: Option<*const Json>,
    }

    impl VoxelStorage {
        fn measure(&mut self, class: &str, data: &world::NodeData) {
            let region = class == "TerrainRegion";
            let key = if region { regions::DATA } else { "CollisionGeometry" };
            // A cut keeps the original and an edited copy. Cloned regions
            // may instead point to the same immutable payload.
            for value in [data.properties.resident_raw(key), data.local_overrides.get(key)]
                .into_iter().flatten()
            {
                // Most scenes have one grid and no region copies.
                if let Some(first) = self.first {
                    if std::ptr::eq(first, value) || !self.seen.insert(value) { continue; }
                } else {
                    self.first = Some(value);
                }
                if region {
                    if let Json::String(encoded) = value {
                        self.bytes += encoded.capacity();
                    }
                } else if value.get("kind").and_then(Json::as_str) == Some("voxel_grid") {
                    for field in ["occupancy", "materials"] {
                        if let Some(Json::Array(values)) = value.get(field) {
                            self.bytes += values.capacity() * std::mem::size_of::<Json>();
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn storage_bytes(ctx: &WorldRef) -> usize {
        let mut storage = VoxelStorage::default();
        ctx.borrow().nodes.visit_resident_data(
            &["Terrain", "TerrainRegion"], &mut storage, VoxelStorage::measure,
        );
        storage.bytes + TERRAIN_STORE.with(|store| {
            let guard = store.borrow();
            let Some(entry) = guard.get(&(Rc::as_ptr(ctx) as usize)) else { return 0 };
            if entry.uid != ctx.borrow().uid || !std::ptr::eq(entry.world.as_ptr(), Rc::as_ptr(ctx)) {
                return 0;
            }
            entry.grids.capacity() * std::mem::size_of::<(String, TerrainGrid)>()
                + entry.grids.iter().map(|(id, grid)| {
                    id.capacity() + grid.cells.capacity() * std::mem::size_of::<([i32; 3], Voxel)>()
                }).sum::<usize>()
        })
    }

    #[cfg(test)]
    pub(crate) fn debug_store_world_count() -> usize {
        TERRAIN_STORE.with(|store| store.borrow().len())
    }

    fn with_grid<R>(
        ctx: &WorldRef,
        terrain_id: &str,
        f: impl FnOnce(Option<&TerrainGrid>) -> R,
    ) -> R {
        let key = Rc::as_ptr(ctx) as usize;
        TERRAIN_STORE.with(|store| {
            let guard = store.borrow();
            let Some(entry) = guard.get(&key) else {
                return f(None);
            };
            if entry.uid != ctx.borrow().uid
                || entry.world.strong_count() == 0 || !std::ptr::eq(entry.world.as_ptr(), Rc::as_ptr(ctx))
            {
                return f(None);
            }
            f(entry.grids.get(terrain_id).filter(|g| !g.is_empty()))
        })
    }

    fn mutate_grid<R>(
        ctx: &WorldRef,
        terrain_id: &str,
        create_if_missing: bool,
        f: impl FnOnce(&mut TerrainGrid) -> mlua::Result<R>,
    ) -> mlua::Result<Option<R>> {
        let cuts = snapshot::Cuts::new(ctx, terrain_id);
        let create_if_missing = create_if_missing || cuts.is_some();
        let key = Rc::as_ptr(ctx) as usize;
        TERRAIN_STORE.with(|store| {
            let mut guard = store.borrow_mut();
            let valid_existing = guard.get(&key).is_some_and(|entry| {
                entry.uid == ctx.borrow().uid
                    && entry.world.strong_count() > 0 && std::ptr::eq(entry.world.as_ptr(), Rc::as_ptr(ctx))
            });
            if !valid_existing {
                guard.remove(&key);
                if !create_if_missing {
                    if guard.is_empty() {
                        guard.shrink_to(0);
                    }
                    return Ok(None);
                }
                guard.retain(|_, entry| entry.world.strong_count() > 0);
                guard.insert(
                    key,
                    TerrainWorldEntry {
                        world: Rc::downgrade(ctx),
                        uid: ctx.borrow().uid,
                        grids: HashMap::new(),
                    },
                );
            }
            let entry = guard.get_mut(&key).unwrap();
            if !create_if_missing && !entry.grids.contains_key(terrain_id) {
                if entry.grids.is_empty() {
                    guard.remove(&key);
                    if guard.is_empty() {
                        guard.shrink_to(0);
                    }
                }
                return Ok(None);
            }
            let grid = entry.grids.entry(terrain_id.to_owned()).or_default();
            grid.cuts = cuts;
            let initially_empty = grid.is_empty();
            let res = f(grid);
            let patches = std::mem::take(&mut grid.edited);
            let mut edited = patches.boxes[..patches.len].first().copied();
            let had_cell_edits = edited.is_some();
            let mut rollback_error = None;
            if let Some(mut cuts) = grid.cuts.take() {
                let undo = cuts.undo.as_mut().map(std::mem::take);
                if let Err(error) = cuts.apply(ctx, terrain_id, &mut edited) {
                    // The snapshot has not been changed. Undo the sparse
                    // side in reverse order, including water and bounds.
                    for (cell, old) in undo.unwrap_or_default().into_iter().rev() {
                        grid.set_cell(cell, old.unwrap_or_else(|| Voxel::new(MATERIAL_AIR, 0)))?;
                    }
                    grid.edited.len = 0;
                    rollback_error = Some(error);
                }
            }
            let cleared = !initially_empty && grid.is_empty();
            if grid.is_empty() {
                grid.clear();
                entry.grids.remove(terrain_id);
                entry.grids.shrink_to_fit();
            } else {
                grid.refresh_bounds_if_dirty();
                if grid.cells.capacity() > grid.cells.len().saturating_mul(4).max(64) {
                    grid.cells.shrink_to_fit();
                }
            }
            if entry.grids.is_empty() {
                guard.remove(&key);
                if guard.is_empty() {
                    guard.shrink_to(0);
                }
            }
            // A complete rollback changed neither the snapshot nor its
            // sparse overlay. Keep the collision cache and sleepers valid.
            if let Some(error) = rollback_error { return Err(error); }
            // Also notify on a partially completed edit. A failed bulk
            // write may already have changed the cells under a body.
            if let Some(bounds) = edited {
                ctx.borrow_mut().nodes.note_terrain_region(terrain_id, bounds);
            } else if cleared && !had_cell_edits {
                ctx.borrow_mut().nodes.note_terrain_edit(terrain_id);
            }
            patches.publish(ctx, terrain_id);
            res.map(Some)
        })
    }

    pub(crate) fn terrain_has_sparse_voxels(ctx: &WorldRef, terrain_id: &str) -> bool {
        with_grid(ctx, terrain_id, |g| g.is_some())
    }

    #[inline]
    fn aabb_cell_bounds(query_min: [f64; 3], query_max: [f64; 3]) -> Option<([i32; 3], [i32; 3])> {
        let mut lo = [0i32; 3];
        let mut hi = [0i32; 3];
        for i in 0..3 {
            if !query_min[i].is_finite() || !query_max[i].is_finite() || query_min[i] > query_max[i]
            {
                return None;
            }
            let (c0, c1) = if query_max[i] - query_min[i] <= 2e-9 {
                let c = (query_min[i] / CELL_SIZE).floor();
                (c, c)
            } else {
                (
                    ((query_min[i] + 1e-9) / CELL_SIZE).floor(),
                    ((query_max[i] - 1e-9) / CELL_SIZE).floor(),
                )
            };
            lo[i] = c0.clamp(i32::MIN as f64 + 1.0, i32::MAX as f64 - 1.0) as i32;
            hi[i] = c1.clamp(i32::MIN as f64 + 1.0, i32::MAX as f64 - 1.0) as i32;
            if lo[i] > hi[i] {
                return None;
            }
        }
        Some((lo, hi))
    }

    fn for_each_cell_in_grid_aabb(
        grid: &TerrainGrid,
        query_min: [f64; 3],
        query_max: [f64; 3],
        mut visit: impl FnMut([i32; 3], Voxel) -> bool,
    ) {
        let Some((mut lo, mut hi)) = aabb_cell_bounds(query_min, query_max) else {
            return;
        };
        for i in 0..3 {
            lo[i] = lo[i].max(grid.bounds_min[i]);
            hi[i] = hi[i].min(grid.bounds_max[i]);
            if lo[i] > hi[i] {
                return;
            }
        }
        let nx = (hi[0] as i64 - lo[0] as i64 + 1) as u128;
        let ny = (hi[1] as i64 - lo[1] as i64 + 1) as u128;
        let nz = (hi[2] as i64 - lo[2] as i64 + 1) as u128;
        let range_vol = nx.saturating_mul(ny).saturating_mul(nz);
        if range_vol <= grid.len() as u128 {
            for cx in lo[0]..=hi[0] {
                for cy in lo[1]..=hi[1] {
                    for cz in lo[2]..=hi[2] {
                        let cell = [cx, cy, cz];
                        if let Some(&v) = grid.cells.get(&cell) {
                            if !visit(cell, v) {
                                return;
                            }
                        }
                    }
                }
            }
        } else {
            for (&cell, &v) in &grid.cells {
                if cell[0] >= lo[0]
                    && cell[0] <= hi[0]
                    && cell[1] >= lo[1]
                    && cell[1] <= hi[1]
                    && cell[2] >= lo[2]
                    && cell[2] <= hi[2]
                    && !visit(cell, v)
                {
                    return;
                }
            }
        }
    }

    /// Visit occupied cells directly in the query box. Navigation uses the
    /// same grid as collision queries but can also traverse water at a cost.
    pub(crate) fn visit_navigation_cells(
        ctx: &WorldRef,
        terrain_id: &str,
        min: [f64; 3],
        max: [f64; 3],
        mut visit: impl FnMut([i32; 3], i32, u8, u8),
    ) {
        with_grid(ctx, terrain_id, |grid| {
            if let Some(grid) = grid {
                let slots = terrain_materials::QuerySlots::read(&ctx.borrow(), terrain_id);
                for_each_cell_in_grid_aabb(grid, min, max, |cell, voxel| {
                    for (lo, hi, material) in voxel.layers(false) {
                        let height = |v: f64| (v * 255. / CELL_SIZE).round() as u8;
                        visit(cell, voxel.query_material(&slots, material), height(lo), height(hi));
                    }
                    true
                });
            }
        });
    }

    /// Return world-space bounds and material of solid (non-Air, non-Water)
    /// `4x4x4`-stud `Terrain` cells overlapping `[query_min, query_max]`, up to `limit`.
    pub(crate) fn terrain_solid_aabb_near(
        ctx: &WorldRef,
        terrain_id: Option<&str>,
        query_min: [f64; 3],
        query_max: [f64; 3],
        limit: usize,
    ) -> Vec<([f64; 3], [f64; 3], i32, u8)> {
        if limit == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        any_solid_cell(ctx, terrain_id, query_min, query_max, |min, max, material, slot| {
            out.push((min, max, material, slot));
            out.len() >= limit
        });
        out
    }

    // Borrow the received grid once for a batch of sleeping-body probes.
    // Local sparse edits use a different cell size and are checked separately.
    pub(crate) fn snapshot_solids<'a>(
        w: &'a world::World, id: &str,
    ) -> Option<impl Fn([f64; 3], [f64; 3]) -> bool + 'a> {
        let grid = snapshot::Snapshot::read(w, id)?;
        Some(move |low, high| grid.any_solid(low, high))
    }

    pub(crate) fn touches_solid(
        ctx: &WorldRef, id: &str, low: [f64;3], high: [f64;3],
        mut hit: impl FnMut([f64;3], [f64;3]) -> bool,
    ) -> bool {
        any_solid_cell(ctx, Some(id), low, high, |a,b,_,_| hit(a,b))
            || snapshot::Snapshot::read(&ctx.borrow(), id)
                .is_some_and(|grid| grid.any_solid_where(low, high, hit))
    }

    pub(crate) fn any_solid_cell(
        ctx: &WorldRef,
        terrain_id: Option<&str>,
        query_min: [f64; 3],
        query_max: [f64; 3],
        mut matches: impl FnMut([f64; 3], [f64; 3], i32, u8) -> bool,
    ) -> bool {
        let key = Rc::as_ptr(ctx) as usize;
        TERRAIN_STORE.with(|store| {
            let guard = store.borrow();
            let Some(entry) = guard.get(&key) else {
                return false;
            };
            if entry.uid != ctx.borrow().uid
                || entry.world.strong_count() == 0 || !std::ptr::eq(entry.world.as_ptr(), Rc::as_ptr(ctx))
            {
                return false;
            }
            let collect_from = |grid: &TerrainGrid| -> bool {
                if grid.water.only_water(grid.len()) {
                    return false;
                }
                let mut found = false;
                for_each_cell_in_grid_aabb(grid, query_min, query_max, |cell, voxel| {
                    if voxel.occupancy > 0
                        && voxel.material != MATERIAL_AIR
                        && voxel.material != MATERIAL_WATER
                    {
                        let min = [
                            cell[0] as f64 * CELL_SIZE,
                            cell[1] as f64 * CELL_SIZE,
                            cell[2] as f64 * CELL_SIZE,
                        ];
                        let max = [min[0] + CELL_SIZE, min[1] + voxel.solid_height(), min[2] + CELL_SIZE];
                        if max[1] < query_min[1] { return true; }
                        if matches(min, max, voxel.material, voxel.custom_slot) {
                            found = true;
                            return false;
                        }
                    }
                    true
                });
                found
            };
            if let Some(tid) = terrain_id {
                entry.grids.get(tid).is_some_and(collect_from)
            } else {
                entry.grids.values().any(collect_from)
            }
        })
    }

    pub(super) fn terrain_cells_in_aabb(
        ctx: &WorldRef,
        terrain_id: &str,
        query_min: [f64; 3],
        query_max: [f64; 3],
        ignore_water: bool,
        work: &mut usize,
    ) -> mlua::Result<Vec<([f64; 3], f64, i32)>> {
        let mut cells = Vec::new();
        with_grid(ctx, terrain_id, |opt_grid| {
            let Some(grid) = opt_grid else {
                return;
            };
            let pad_min = [query_min[0] - 1e-6, query_min[1] - 1e-6, query_min[2] - 1e-6];
            let pad_max = [query_max[0] + 1e-6, query_max[1] + 1e-6, query_max[2] + 1e-6];
            let slots = terrain_materials::QuerySlots::read(&ctx.borrow(), terrain_id);
            for_each_cell_in_grid_aabb(grid, pad_min, pad_max, |cell, voxel| {
                for (lo, hi, material) in voxel.layers(ignore_water) {
                    let (center, half) = slab(cell, lo, hi);
                    cells.push((center, half[1], voxel.query_material(&slots, material)));
                }
                true
            });
        });
        *work = (*work).saturating_add(cells.len());
        if *work > 1_000_000 {
            return Err(err("spatial query geometry work limit exceeded"));
        }
        Ok(cells)
    }

    pub(super) fn closest_solid_point(
        ctx: &WorldRef, id: &str, point: [f64; 3],
    ) -> mlua::Result<Option<[f64; 3]>> {
        let w = ctx.borrow();
        let mut best = None;
        let mut distance = f64::INFINITY;
        // A local query usually finds ground within a cell or two. Its
        // distance then bounds the exact search, even across grid types.
        let mut search = |radius: f64| {
            touches_solid(ctx, id, point.map(|x| x - radius), point.map(|x| x + radius), |low, high| {
                let q = std::array::from_fn(|i| point[i].clamp(low[i], high[i]));
                let d = sub3(point, q);
                let squared = dot3(d, d);
                if squared < distance || (squared == distance && Some(q) < best) {
                    distance = squared;
                    best = Some(q);
                }
                squared == 0.
            });
            distance.sqrt()
        };
        let radius = 2. * CELL_SIZE;
        let bound = search(radius);
        if bound > radius {
            search(if bound.is_finite() { bound + 1e-6 } else { f64::from(f32::MAX) * 2. });
        }
        if distance == 0. { return Ok(best); }
        if let Ok(data) = terrain_geometry(&w, id) {
            if data["kind"] == "triangle_mesh" && !skip_terrain_mesh(&data, true) {
                if let Some(mesh) = FixedGeometry::from_terrain(ctx, id, &data) {
                    let q = mesh.closest_solid_point(point, &mut 0)?;
                    let d = sub3(point, q);
                    if dot3(d, d) < distance { return Ok(Some(q)); }
                }
            }
        }
        Ok(best)
    }

    pub(super) fn terrain_overlaps_sphere(
        ctx: &WorldRef,
        world: &world::World,
        terrain_id: &str,
        center: [f64; 3],
        eff_r: f64,
        query_aabb: WorldAabb,
    ) -> mlua::Result<bool> {
        let eff_r_sq = eff_r * eff_r;
        let hit_sparse = with_grid(ctx, terrain_id, |opt_grid| {
            let Some(grid) = opt_grid else {
                return false;
            };
            let mut found = false;
            let pad_min = [
                query_aabb.low[0] - 1e-6,
                query_aabb.low[1] - 1e-6,
                query_aabb.low[2] - 1e-6,
            ];
            let pad_max = [
                query_aabb.high[0] + 1e-6,
                query_aabb.high[1] + 1e-6,
                query_aabb.high[2] + 1e-6,
            ];
            for_each_cell_in_grid_aabb(grid, pad_min, pad_max, |cell, voxel| {
                if voxel.occupancy > 0
                    && voxel.material != MATERIAL_AIR
                    && voxel.material != MATERIAL_WATER
                {
                    let (c, half) = slab(cell, 0., voxel.solid_height());
                    if sphere_box_rot(center, eff_r_sq, c, &IDENTITY_ROT, true, half) {
                        found = true;
                        return false;
                    }
                }
                true
            });
            found
        });
        if hit_sparse {
            return Ok(true);
        }
        if let Ok(data) = terrain_geometry(world, terrain_id) {
            if data["kind"] == "triangle_mesh" {
                return part_queries::terrain_mesh_overlap(
                    ctx, terrain_id, &data, CFrameValue::new(center, IDENTITY_ROT), [eff_r; 3], 0,
                );
            }
            if data.get("kind").and_then(Json::as_str) == Some("voxel_grid") {
                let mut work = 0usize;
                for cell in voxel_grid_cells(&data, true, Some(query_aabb), &mut work)? {
                    let (c, half, _) = cell?;
                    if sphere_box_rot(center, eff_r_sq, c, &IDENTITY_ROT, true, half) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn terrain_overlaps_box(
        ctx: &WorldRef,
        world: &world::World,
        terrain_id: &str,
        shape: &CFrameValue,
        ah: [f64; 3],
        shape_is_identity: bool,
        shape_axes: [[f64; 3]; 3],
        query_aabb: WorldAabb,
    ) -> mlua::Result<bool> {
        let id_axes = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let hit_sparse = with_grid(ctx, terrain_id, |opt_grid| {
            let Some(grid) = opt_grid else {
                return false;
            };
            let mut found = false;
            let pad_min = [
                query_aabb.low[0] - 1e-6,
                query_aabb.low[1] - 1e-6,
                query_aabb.low[2] - 1e-6,
            ];
            let pad_max = [
                query_aabb.high[0] + 1e-6,
                query_aabb.high[1] + 1e-6,
                query_aabb.high[2] + 1e-6,
            ];
            for_each_cell_in_grid_aabb(grid, pad_min, pad_max, |cell, voxel| {
                if voxel.occupancy > 0
                    && voxel.material != MATERIAL_AIR
                    && voxel.material != MATERIAL_WATER
                {
                    let (c, half) = slab(cell, 0., voxel.solid_height());
                    let overlaps = if shape_is_identity {
                        (c[0] - shape.position[0]).abs() <= ah[0] + HALF_CELL
                            && (c[1] - shape.position[1]).abs() <= ah[1] + half[1]
                            && (c[2] - shape.position[2]).abs() <= ah[2] + HALF_CELL
                    } else {
                        boxes_overlap_with_axes(
                            shape.position,
                            shape_axes,
                            ah,
                            c,
                            id_axes,
                            half,
                        )
                    };
                    if overlaps {
                        found = true;
                        return false;
                    }
                }
                true
            });
            found
        });
        if hit_sparse {
            return Ok(true);
        }
        if let Ok(data) = terrain_geometry(world, terrain_id) {
            if data["kind"] == "triangle_mesh" {
                return part_queries::terrain_mesh_overlap(ctx, terrain_id, &data, shape.clone(), ah, 1);
            }
            if data.get("kind").and_then(Json::as_str) == Some("voxel_grid") {
                let mut work = 0usize;
                for cell in voxel_grid_cells(&data, true, Some(query_aabb), &mut work)? {
                    let (c, half, _) = cell?;
                    let overlaps = if shape_is_identity {
                        (c[0] - shape.position[0]).abs() <= ah[0] + half[0]
                            && (c[1] - shape.position[1]).abs() <= ah[1] + half[1]
                            && (c[2] - shape.position[2]).abs() <= ah[2] + half[2]
                    } else {
                        boxes_overlap_with_axes(shape.position, shape_axes, ah, c, id_axes, half)
                    };
                    if overlaps {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    pub(super) fn terrain_overlaps_aabb(
        ctx: &WorldRef,
        world: &world::World,
        terrain_id: &str,
        query_aabb: WorldAabb,
    ) -> mlua::Result<bool> {
        if !terrain_solid_aabb_near(ctx, Some(terrain_id), query_aabb.low, query_aabb.high, 1)
            .is_empty()
        {
            return Ok(true);
        }
        if let Ok(data) = terrain_geometry(world, terrain_id) {
            if data["kind"] == "triangle_mesh" {
                let center = scale3(add3(query_aabb.low, query_aabb.high), 0.5);
                let half = scale3(sub3(query_aabb.high, query_aabb.low), 0.5);
                return part_queries::terrain_mesh_overlap(
                    ctx, terrain_id, &data, CFrameValue::new(center, IDENTITY_ROT), half, 1,
                );
            }
            if data.get("kind").and_then(Json::as_str) == Some("voxel_grid") {
                let mut work = 0usize;
                for cell in voxel_grid_cells(&data, true, Some(query_aabb), &mut work)? {
                    let (c, half, _) = cell?;
                    if query_aabb.overlaps_center_extents(c, half) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// How a voxel takes part in a ray test: 0 empty (air, or water under
    /// IgnoreWater), 1 water, 2 solid. Roblox tests rays against the terrain
    /// surface one-sided, so a ray that starts inside water or solid terrain
    /// does not hit the surface it leaves; a voxel face is a surface only where
    /// the ray comes from a voxel of a lower class.
    fn terrain_ray_class(voxel: Option<&Voxel>, height: f64, ignore_water: bool) -> u8 {
        let Some(v) = voxel else { return 0 };
        if v.solid_height() > 0. && height <= v.solid_height() { return 2; }
        if !ignore_water && water::layer(*v).is_some_and(|(lo,hi)| height >= lo && height <= hi) {
            return 1;
        }
        0
    }

    // Select the cell immediately outside the entry face, even when the
    // received and edited terrain grids have different pitches. Snap only
    // roundoff at the face; an arbitrary stud offset can skip thin layers.
    fn outside_index(coord: f64, normal: f64) -> f64 {
        let edge = coord.round();
        if normal != 0. && (coord-edge).abs() <= 1e-9 {
            if normal < 0. { edge - 1. } else { edge }
        } else {
            coord.floor()
        }
    }

    // A zero normal chooses the cell containing the probe, not its
    // neighbor across a ray entry face. Water does not occlude feet.
    pub(super) fn solid_at(ctx: &WorldRef, world: &world::World, id: &str, point: [f64; 3]) -> bool {
        edited_ray_class(ctx, id, point, [0.; 3], true) == 2
            || snapshot::Snapshot::read(world, id)
                .is_some_and(|s| s.outside_class(point, [0.; 3], true) == 2)
    }

    pub(super) fn edited_ray_class(
        ctx: &WorldRef, id: &str, point: [f64; 3], normal: [f64; 3], ignore_water: bool,
    ) -> u8 {
        with_grid(ctx, id, |grid| {
            let Some(grid) = grid else { return 0 };
            let cell = std::array::from_fn(|i| outside_index(point[i]/CELL_SIZE, normal[i]) as i32);
            // Select the outward side of a partial solid or liquid layer.
            // The smallest representable layer is four studs / 255.
            let height = (point[1] - f64::from(cell[1])*CELL_SIZE + normal[1]*1e-9)
                .clamp(0., CELL_SIZE);
            terrain_ray_class(grid.cells.get(&cell), height, ignore_water)
        })
    }

    pub(super) fn sweep_surface<'a>(
        ctx: &'a WorldRef, world: &'a world::World, id: &'a str, ignore_water: bool,
    ) -> impl Fn(&ConvexHit, [f64;3], [f64;3], bool) -> bool + 'a {
        let received = snapshot::Snapshot::read(world, id);
        let edited = terrain_has_sparse_voxels(ctx, id);
        move |hit, center, half, water| {
            // Snap the contact witness to its supporting faces. An edge
            // contact can point out of two faces at once; sample the
            // corresponding outside quadrant, not an arbitrary neighbor.
            let mut point = hit.point;
            let mut normal = [0.; 3];
            for i in 0..3 {
                if hit.normal[i].abs() <= 1e-8 { continue; }
                let sign = hit.normal[i].signum();
                let face = center[i] + sign * half[i];
                if (point[i] - face).abs() <= 1e-6 {
                    point[i] = face;
                    normal[i] = sign;
                }
            }
            if normal == [0.; 3] { return true; }
            let here = if water { 1 } else { 2 };
            if edited && edited_ray_class(ctx, id, point, normal, ignore_water) >= here {
                return false;
            }
            received.as_ref().is_none_or(|s| s.outside_class(point, normal, ignore_water) < here)
        }
    }

    /// 3D Amanatides-Woo DDA voxel raycast over the sparse `4x4x4`-stud `TerrainGrid`.
    pub(super) fn raycast_terrain_grid(
        ctx: &WorldRef,
        terrain_id: &str,
        origin: [f64; 3],
        direction: [f64; 3],
        limit: f64,
        ignore_water: bool,
        work: &mut usize,
    ) -> mlua::Result<Option<(f64, [f64; 3], Json)>> {
        with_grid(ctx, terrain_id, |opt_grid| {
            let Some(grid) = opt_grid else {
                return Ok(None);
            };
            let grid_low = [
                grid.bounds_min[0] as f64 * CELL_SIZE,
                grid.bounds_min[1] as f64 * CELL_SIZE,
                grid.bounds_min[2] as f64 * CELL_SIZE,
            ];
            let grid_high = [
                (grid.bounds_max[0] as i64 + 1) as f64 * CELL_SIZE,
                (grid.bounds_max[1] as i64 + 1) as f64 * CELL_SIZE,
                (grid.bounds_max[2] as i64 + 1) as f64 * CELL_SIZE,
            ];

            let mut t_min = 0.0_f64;
            let mut t_max = limit;
            for i in 0..3 {
                if direction[i].abs() < 1e-15 {
                    if origin[i] < grid_low[i] - 1e-9 || origin[i] > grid_high[i] + 1e-9 {
                        return Ok(None);
                    }
                } else {
                    let inv = 1.0 / direction[i];
                    let mut t1 = (grid_low[i] - origin[i]) * inv;
                    let mut t2 = (grid_high[i] - origin[i]) * inv;
                    if t1 > t2 {
                        std::mem::swap(&mut t1, &mut t2);
                    }
                    t_min = t_min.max(t1);
                    t_max = t_max.min(t2);
                    if t_min > t_max + 1e-9 {
                        return Ok(None);
                    }
                }
            }

            let t_start = t_min.max(0.0);
            let start_pos = [
                origin[0] + direction[0] * t_start,
                origin[1] + direction[1] * t_start,
                origin[2] + direction[2] * t_start,
            ];

            let mut cur = [0i32; 3];
            let mut step = [0i32; 3];
            let mut t_max_axis = [f64::INFINITY; 3];
            let mut t_delta = [f64::INFINITY; 3];
            for i in 0..3 {
                let raw = (start_pos[i] / CELL_SIZE).floor() as i64;
                cur[i] = raw.clamp(grid.bounds_min[i] as i64, grid.bounds_max[i] as i64) as i32;
                if direction[i] > 1e-15 {
                    step[i] = 1;
                    let next_bound = (cur[i] as i64 + 1) as f64 * CELL_SIZE;
                    t_max_axis[i] = ((next_bound - origin[i]) / direction[i]).max(t_start);
                    t_delta[i] = CELL_SIZE / direction[i];
                } else if direction[i] < -1e-15 {
                    step[i] = -1;
                    let next_bound = cur[i] as f64 * CELL_SIZE;
                    t_max_axis[i] = ((next_bound - origin[i]) / direction[i]).max(t_start);
                    t_delta[i] = -CELL_SIZE / direction[i];
                }
            }

            let mut best: Option<(f64, [f64; 3], i32)> = None;
            let mut cur_t_enter = t_start;
            loop {
                *work = (*work).saturating_add(1);
                if *work > 1_000_000 {
                    return Err(err("ray query geometry work limit exceeded"));
                }
                if cur_t_enter > limit + 1e-9
                    || best.is_some_and(|(bt, _, _)| cur_t_enter > bt + 1e-9)
                {
                    break;
                }
                for (lo, hi, material) in grid.cells.get(&cur).into_iter().flat_map(|v| v.layers(ignore_water)) {
                    let here = if material == MATERIAL_WATER { 1 } else { 2 };
                    let (center, half) = slab(cur, lo, hi);
                    let cur_lim = best.map_or(limit, |(bt, _, _)| bt);
                    if let Some((t, n)) = ray_box(
                        origin,
                        direction,
                        &CFrameValue::new(center, IDENTITY_ROT),
                        half,
                        cur_lim,
                    ) {
                        // Only a surface the ray enters from outside counts: not
                        // the exit face of the voxel the origin is in, and not a
                        // face shared with a voxel of the same or a denser kind.
                        let from = [
                            cur[0] + n[0].round() as i32,
                            cur[1] + n[1].round() as i32,
                            cur[2] + n[2].round() as i32,
                        ];
                        let outside = if n[1] > 0. && hi < CELL_SIZE {
                            // Upper face inside this cell: either air or
                            // liquid lies above the solid, never another solid.
                            0
                        } else if n[1] < 0. && lo > 0. {
                            2 // lower face of liquid against its solid base
                        } else {
                            let height = (origin[1] + direction[1] * t - f64::from(from[1]) * CELL_SIZE)
                                .clamp(0., CELL_SIZE);
                            terrain_ray_class(grid.cells.get(&from), height, ignore_water)
                        };
                        if dot3(n, direction) < 0.
                            && outside < here
                            && best.is_none_or(|(bt, _, _)| t < bt)
                        {
                            let w = ctx.borrow();
                            if snapshot::Snapshot::read(&w, terrain_id).is_some_and(|source| {
                                source.outside_class(add3(origin, scale3(direction, t)), n, ignore_water) >= here
                            }) {
                                continue;
                            }
                            let slots = terrain_materials::QuerySlots::read(&w, terrain_id);
                            best = Some((t, n, grid.cells[&cur].query_material(&slots, material)));
                        }
                    }
                }

                let axis = if t_max_axis[0] <= t_max_axis[1] && t_max_axis[0] <= t_max_axis[2] {
                    0
                } else if t_max_axis[1] <= t_max_axis[2] {
                    1
                } else {
                    2
                };
                if !t_max_axis[axis].is_finite() {
                    break;
                }
                cur_t_enter = t_max_axis[axis];
                cur[axis] = match cur[axis].checked_add(step[axis]) {
                    Some(next) => next,
                    None => break,
                };
                t_max_axis[axis] += t_delta[axis];
                if cur[axis] < grid.bounds_min[axis] || cur[axis] > grid.bounds_max[axis] {
                    break;
                }
            }

            Ok(best.map(|(t, n, mat)| {
                (
                    t,
                    n,
                    json!({"$enum": {"type": "Material", "value": mat}}),
                )
            }))
        })
    }

    fn ensure_terrain_receiver(ctx: &WorldRef, id: &str) -> mlua::Result<()> {
        if !world::is_a(ctx, id, "Terrain") {
            return Err(err("Terrain expected"));
        }
        Ok(())
    }

    fn read_vec3_arg(v: &Value, label: &str) -> mlua::Result<[f64; 3]> {
        let Value::Vector(vec) = v else {
            return Err(err(format!("{label} expects a Vector3")));
        };
        let out = [vec.x() as f64, vec.y() as f64, vec.z() as f64];
        if !out.iter().all(|x| x.is_finite()) {
            return Err(err(format!("{label} requires finite coordinates")));
        }
        Ok(out)
    }

    fn read_num_arg(v: &Value, label: &str) -> mlua::Result<f64> {
        let n = match v {
            Value::Number(n) => *n,
            Value::Integer(n) => *n as f64,
            _ => return Err(err(format!("{label} expects a number"))),
        };
        if !n.is_finite() {
            return Err(err(format!("{label} requires a finite number")));
        }
        Ok(n)
    }

    fn read_material_arg(v: &Value, label: &str) -> mlua::Result<i32> {
        let Value::UserData(ud) = v else {
            return Err(err(format!("{label} expects an Enum.Material")));
        };
        if !super::super::enums::enum_item_matches(ud, "Material")? {
            return Err(err(format!("{label} expects an Enum.Material")));
        }
        super::super::enums::enum_item_value(ud)
    }

    fn check_resolution_four(v: &Value, label: &str) -> mlua::Result<()> {
        let res = read_num_arg(v, "resolution")?;
        if (res - CELL_SIZE).abs() > 0.0 {
            return Err(err(format!("{label} resolution must be 4")));
        }
        Ok(())
    }

    fn world_to_cell_coords(p: [f64; 3]) -> mlua::Result<[i32; 3]> {
        let mut out = [0i32; 3];
        for i in 0..3 {
            let c = (p[i] / CELL_SIZE).floor();
            if !(-1_000_000_000.0..=1_000_000_000.0).contains(&c) {
                return Err(err("Terrain cell coordinate out of range"));
            }
            out[i] = c as i32;
        }
        Ok(out)
    }

    fn world_to_cell_prefer(
        ctx: &WorldRef,
        terrain_id: &str,
        pos: [f64; 3],
        prefer_solid: bool,
    ) -> mlua::Result<[i32; 3]> {
        let base = world_to_cell_coords(pos)?;
        Ok(with_grid(ctx, terrain_id, |opt_grid| {
            let w = ctx.borrow();
            let read = water::reader(ctx, &w, terrain_id, opt_grid);
            let matches_pref = |c: [i32; 3]| {
                let voxel = read(c);
                if prefer_solid {
                    voxel.is_some_and(|v| v.material != MATERIAL_WATER)
                } else {
                    voxel.is_none()
                }
            };
            if matches_pref(base) {
                return base;
            }
            // Check neighboring boundary cells when `pos` lies on or within 0.25 studs
            // of one or more `4.0`-stud grid planes, preferring face neighbors first.
            const BOUNDARY_STUDS: f64 = 0.25;
            let mut axis_nudge: [Option<(i32, f64)>; 3] = [None; 3];
            for i in 0..3 {
                let u = pos[i] / CELL_SIZE;
                let frac = u - u.floor();
                let dist_lo = frac * CELL_SIZE;
                let dist_hi = (1.0 - frac) * CELL_SIZE;
                if dist_lo <= BOUNDARY_STUDS {
                    axis_nudge[i] = Some((-1, dist_lo));
                } else if dist_hi <= BOUNDARY_STUDS {
                    axis_nudge[i] = Some((1, dist_hi));
                }
            }
            let mut candidates = [(base, 0usize, 0.0_f64); 7];
            let mut count = 0;
            for mask in 1u8..8u8 {
                let mut cell = base;
                let mut axes_changed = 0usize;
                let mut dist_sq = 0.0_f64;
                let mut ok = true;
                for i in 0..3 {
                    if mask & (1 << i) != 0 {
                        if let Some((delta, dist)) = axis_nudge[i] {
                            cell[i] = cell[i].saturating_add(delta);
                            axes_changed += 1;
                            dist_sq += dist * dist;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    candidates[count] = (cell, axes_changed, dist_sq);
                    count += 1;
                }
            }
            candidates[..count].sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.total_cmp(&b.2)));
            for &(cand, _, _) in &candidates[..count] {
                if matches_pref(cand) {
                    return cand;
                }
            }
            base
        }))
    }

    fn world_to_cell(_lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 1 {
            return Err(err("WorldToCell expects one Vector3"));
        }
        let p = read_vec3_arg(args.front().unwrap(), "WorldToCell")?;
        let c = world_to_cell_coords(p)?;
        Ok(single_return(Value::Vector(Vector::new(
            c[0] as f32,
            c[1] as f32,
            c[2] as f32,
        ))))
    }

    fn world_to_cell_prefer_solid(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 1 {
            return Err(err("WorldToCellPreferSolid expects one Vector3"));
        }
        let p = read_vec3_arg(args.front().unwrap(), "WorldToCellPreferSolid")?;
        let c = world_to_cell_prefer(ctx, id, p, true)?;
        Ok(single_return(Value::Vector(Vector::new(
            c[0] as f32,
            c[1] as f32,
            c[2] as f32,
        ))))
    }

    fn world_to_cell_prefer_empty(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 1 {
            return Err(err("WorldToCellPreferEmpty expects one Vector3"));
        }
        let p = read_vec3_arg(args.front().unwrap(), "WorldToCellPreferEmpty")?;
        let c = world_to_cell_prefer(ctx, id, p, false)?;
        Ok(single_return(Value::Vector(Vector::new(
            c[0] as f32,
            c[1] as f32,
            c[2] as f32,
        ))))
    }

    fn cell_to_world(_lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("CellToWorld expects x, y, z numbers"));
        }
        let mut iter = args.into_iter();
        let x = read_num_arg(&iter.next().unwrap(), "x")?.trunc();
        let y = read_num_arg(&iter.next().unwrap(), "y")?.trunc();
        let z = read_num_arg(&iter.next().unwrap(), "z")?.trunc();
        Ok(single_return(Value::Vector(Vector::new(
            (x * CELL_SIZE) as f32,
            (y * CELL_SIZE) as f32,
            (z * CELL_SIZE) as f32,
        ))))
    }

    // The old block-terrain wedging engine was removed. Its two entry
    // points still validate arguments, but never change smooth voxels.
    fn autowedge_cell(_: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        for (index, name) in ["x", "y", "z"].into_iter().enumerate() {
            let arg = args.get(index).ok_or_else(|| err("AutowedgeCell expects x, y, z"))?;
            read_num_arg(arg, name)?;
        }
        Ok(single_return(Value::Boolean(true)))
    }

    fn autowedge_cells(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        use crate::rust_host::{arg_cast, numeric::RegionI};
        arg_cast::check_userdata::<RegionI>(lua, &args, 0, "AutowedgeCells", "Region3int16")?;
        Ok(MultiValue::new())
    }

    fn cell_center_to_world(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("CellCenterToWorld expects x, y, z numbers"));
        }
        let mut iter = args.into_iter();
        let x = read_num_arg(&iter.next().unwrap(), "x")?.trunc();
        let y = read_num_arg(&iter.next().unwrap(), "y")?.trunc();
        let z = read_num_arg(&iter.next().unwrap(), "z")?.trunc();
        Ok(single_return(Value::Vector(Vector::new(
            (x * CELL_SIZE + HALF_CELL) as f32,
            (y * CELL_SIZE + HALF_CELL) as f32,
            (z * CELL_SIZE + HALF_CELL) as f32,
        ))))
    }

    fn checked_scan_bounds(world_min: [f64; 3], world_max: [f64; 3]) -> mlua::Result<Option<([i32; 3], [i32; 3])>> {
        let mut lo = [0i32; 3];
        let mut hi = [0i32; 3];
        for i in 0..3 {
            if world_max[i] <= world_min[i] + 1e-9 {
                return Ok(None);
            }
            let c0 = ((world_min[i] + 1e-6) / CELL_SIZE).floor();
            let c1 = ((world_max[i] - 1e-6) / CELL_SIZE).floor();
            if !(-1_000_000_000.0..=1_000_000_000.0).contains(&c0)
                || !(-1_000_000_000.0..=1_000_000_000.0).contains(&c1)
            {
                return Err(err("Terrain fill bounds exceed supported coordinate range"));
            }
            lo[i] = c0 as i32;
            hi[i] = (c1 as i32).max(lo[i]);
        }
        let nx = hi[0] as i64 - lo[0] as i64 + 1;
        let ny = hi[1] as i64 - lo[1] as i64 + 1;
        let nz = hi[2] as i64 - lo[2] as i64 + 1;
        let vol = nx
            .checked_mul(ny)
            .and_then(|v| v.checked_mul(nz))
            .ok_or_else(|| err("Terrain fill volume exceeds limit"))?;
        if vol > MAX_EDIT_SCAN_CELLS {
            return Err(err("Terrain fill volume exceeds 262144-cell edit limit"));
        }
        Ok(Some((lo, hi)))
    }

    #[derive(Clone, Copy)]
    enum Coverage {
        Full,
        Slab { bottom: f64, top: f64, area: f64 },
        Shape { brush: water::Brush, fraction: f64 },
    }

    impl Coverage {
        // Fraction of the voxel covered between two heights in cell-local studs.
        fn between(&self, lo: f64, hi: f64) -> f64 {
            if hi <= lo { return 0.; }
            let overlap = |a: f64, b: f64| (hi.min(b) - lo.max(a)).max(0.);
            match *self {
                Self::Full => (hi-lo)/CELL_SIZE,
                Self::Slab {bottom,top,area} => overlap(bottom,top)*area/64.,
                Self::Shape { fraction, .. } if lo == 0. && hi == CELL_SIZE => fraction,
                Self::Shape { brush, .. } => brush.between(lo,hi),
            }
        }

        fn paint(self, old: Voxel, mat: i32, occ: u8) -> Voxel {
            if occ == 255 {
                return Voxel::new(mat, if mat == MATERIAL_AIR { 0 } else { 255 });
            }
            let solid = old.solid_height();
            let liquid = water::layer(old).map_or(0., |(a,b)| b-a);
            let retain = |lo,hi| ((hi-lo)/CELL_SIZE-self.between(lo,hi)).max(0.);
            let mut s = retain(0.,solid);
            let mut l = retain(solid,solid+liquid);
            // Round once, after combining the retained and painted volumes.
            let covered = self.between(0.,CELL_SIZE);
            let added = if covered>0. {covered} else {f64::from(occ)/255.};
            let mut result = old;
            if mat == MATERIAL_WATER {
                l += added;
            } else if mat != MATERIAL_AIR {
                s += added;
                result.material = mat;
                result.custom_slot = 0;
            }
            let s = (s*255.).round() as u8;
            let l = (l*255.).round() as u8;
            if s == 0 {
                return Voxel::new(if l==0 { MATERIAL_AIR } else { MATERIAL_WATER },l);
            }
            result.occupancy=s;
            result.liquid=l.min(255-s);
            result
        }
    }

    // Removing material from received terrain can leave a partial cell
    // requiring sparse storage. At capacity commit removals first, regardless
    // of whether the shape scanner encountered the new cells first.
    fn cut_checked(
        ctx: &WorldRef, id: &str, lo: [i32;3], hi: [i32;3],
        visit: impl FnOnce(&mut dyn FnMut([i32;3], &dyn Fn(Voxel) -> Voxel) -> mlua::Result<()>) -> mlua::Result<()>,
    ) -> mlua::Result<()> {
        snapshot::check_work(ctx, id, lo, hi.map(|v| v+1))?;
        let volume = (0..3).map(|i| (hi[i]-lo[i]+1) as usize).product::<usize>();
        let stage = water::mesh_present(ctx,id) || with_grid(ctx,id,|grid| {
            volume > MAX_TERRAIN_CELLS - grid.map_or(0,TerrainGrid::len)
                && snapshot::Snapshot::read(&ctx.borrow(),id).is_some()
        });
        if stage {
            let mut edits = Vec::new();
            with_grid(ctx,id,|grid| {
                let w = ctx.borrow();
                let read = water::reader(ctx,&w,id,grid);
                visit(&mut |cell,cut| {
                    if let Some(old) = read(cell) {
                        let next = cut(old);
                        if old != next { edits.push((cell,next)); }
                    }
                    Ok(())
                })
            })?;
            if edits.is_empty() {return Ok(())}
            return channels::commit_edits(ctx,id,edits.iter().copied());
        }
        mutate_grid(ctx,id,false,|grid| {
            let w = ctx.borrow();
            let source = snapshot::Snapshot::read(&w,id);
            visit(&mut |cell,cut| {
                if let Some(old) = snapshot::lookup(Some(grid),source.as_ref(),cell) {
                    let next = cut(old);
                    if old != next { grid.set_cell(cell,next)?; }
                }
                Ok(())
            })
        })?;
        Ok(())
    }

    // Shape scans visit each cell once. When the bounding box might exceed
    // capacity, count only actual insertions before changing any cell or
    // cutting the received grid. A second scan avoids a full edit buffer.
    fn fill_checked(
        ctx: &WorldRef, id: &str, mat: i32, lo: [i32;3], hi: [i32;3],
        visit: impl Fn(&mut dyn FnMut([i32;3],u8,Coverage) -> mlua::Result<()>) -> mlua::Result<()>,
    ) -> mlua::Result<()> {
        if mat == MATERIAL_AIR {
            return cut_checked(ctx,id,lo,hi,|emit| {
                visit(&mut |cell,occ,coverage| emit(cell,&|old| coverage.paint(old,mat,occ)))
            });
        }
        if water::mesh_present(ctx,id) {
            // Use the same staged commit as cuts. Do not run expensive
            // geometric brush coverage twice or convert untouched pools.
            let mut edits = Vec::new();
            with_grid(ctx,id,|grid| {
                let w = ctx.borrow();
                let read = water::reader(ctx,&w,id,grid);
                visit(&mut |cell,occ,coverage| {
                    let old = read(cell).unwrap_or_else(|| Voxel::new(MATERIAL_AIR,0));
                    let next = coverage.paint(old,mat,occ);
                    if next != old {
                        if edits.len() == MAX_TERRAIN_CELLS {
                            return Err(err("Terrain sparse voxel cell limit (65536) exceeded"));
                        }
                        edits.push((cell,next));
                    }
                    Ok(())
                })
            })?;
            return channels::commit_edits(ctx,id,edits.iter().copied());
        }
        snapshot::check_work(ctx, id, lo, hi.map(|v| v+1))?;
        {
            let volume = (0..3).map(|i| (hi[i]-lo[i]+1) as usize).product::<usize>();
            with_grid(ctx,id,|grid| {
                let mut free = MAX_TERRAIN_CELLS - grid.map_or(0,TerrainGrid::len);
                if volume <= free {return Ok(())}
                let w = ctx.borrow();
                let source = snapshot::Snapshot::read(&w,id);
                visit(&mut |cell,occ,coverage| {
                    if grid.is_some_and(|g|g.cells.contains_key(&cell)) {return Ok(())}
                    if occ != 255 || source.is_some() {
                        let old = snapshot::lookup(None,source.as_ref(),cell)
                            .unwrap_or_else(||Voxel::new(MATERIAL_AIR,0));
                        let next = coverage.paint(old,mat,occ);
                        if next==old || next.occupancy==0 {return Ok(())}
                    }
                    free = free.checked_sub(1).ok_or_else(||err("Terrain sparse voxel cell limit (65536) exceeded"))?;
                    Ok(())
                })
            })?;
        }
        mutate_grid(ctx,id,true,|grid| {
            let w = ctx.borrow();
            let source = snapshot::Snapshot::read(&w,id);
            visit(&mut |cell,occ,coverage| {
                if occ==255 && source.is_none() {return grid.set_voxel(cell,mat,255)}
                let old = snapshot::lookup(Some(grid),source.as_ref(),cell)
                    .unwrap_or_else(||Voxel::new(MATERIAL_AIR,0));
                let next = coverage.paint(old,mat,occ);
                if next==old {return Ok(())}
                grid.set_cell(cell,next)
            })
        })?;
        Ok(())
    }

    pub(super) fn crater(ctx:&WorldRef,id:&str,center:[f64;3],radius:f64)->mlua::Result<()> {
        let Some((lo,hi))=checked_scan_bounds(center.map(|x|x-radius),center.map(|x|x+radius))? else {return Ok(())};
        cut_checked(ctx,id,lo,hi,|emit|{
            for x in lo[0]..=hi[0] {
                for y in lo[1]..=hi[1] {
                    for z in lo[2]..=hi[2] {
                        let cell = [x, y, z];
                        let p = sub3(center, cell.map(|i| f64::from(i) * CELL_SIZE));
                        let distance_sq: f64 = p.into_iter()
                            .map(|c| (c - c.clamp(0., CELL_SIZE)).powi(2)).sum();
                        if distance_sq >= radius * radius { continue; }
                        emit(cell, &|v| {
                            // A crater cuts the solid layer only. Preserve both
                            // the liquid channel and any surviving custom solid.
                            let height = v.solid_height();
                            if height == 0. { return v; }
                            let ball = water::Brush::new(0, p, &IDENTITY_ROT, [radius; 3]);
                            let cut = ball.between(0., height);
                            let occupancy = (f64::from(v.occupancy) - cut * 255.).round() as u8;
                            if occupancy > 0 { return Voxel { occupancy, ..v }; }
                            let material = if v.liquid == 0 { MATERIAL_AIR } else { MATERIAL_WATER };
                            Voxel::new(material, v.liquid)
                        })?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    fn fill_shape(
        ctx: &WorldRef, id: &str, mat: i32, shape: u8,
        center: [f64; 3], rotation: [f64; 9], half: [f64; 3],
    ) -> mlua::Result<MultiValue> {
        let aligned = rotation == IDENTITY_ROT;
        let ext = obb_world_extents(&rotation, half, aligned);
        let min = sub3(center, ext);
        let max = add3(center, ext);
        let Some((lo, hi)) = checked_scan_bounds(min, max)? else {
            return Ok(MultiValue::new());
        };
        fill_checked(ctx, id, mat, lo, hi, |emit| {
            for x in lo[0]..=hi[0] {
                for y in lo[1]..=hi[1] {
                    for z in lo[2]..=hi[2] {
                        let cell = [x, y, z];
                        let low = cell.map(|i| f64::from(i) * CELL_SIZE);
                        let coverage = if shape == 1 && aligned {
                            let span = |i: usize| (max[i].min(low[i]+CELL_SIZE)-min[i].max(low[i])).max(0.);
                            Coverage::Slab {
                                bottom: min[1]-low[1], top: max[1]-low[1],
                                area: span(0)*span(2),
                            }
                        } else {
                            let brush = water::Brush::new(shape, sub3(center, low), &rotation, half);
                            Coverage::Shape { brush, fraction: brush.between(0., CELL_SIZE) }
                        };
                        let occ = (coverage.between(0., CELL_SIZE)*255.).round() as u8;
                        if occ != 0 {
                            emit(cell, occ, coverage)?;
                        }
                    }
                }
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn fill_block(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("FillBlock expects cframe, size, and material"));
        }
        let mut iter = args.into_iter();
        let cf = part_queries::finite_cframe_arg(lua, &iter.next().unwrap())?;
        let size = read_vec3_arg(&iter.next().unwrap(), "size")?;
        let mat = read_material_arg(&iter.next().unwrap(), "FillBlock")?;
        if size.iter().any(|&v| v < 0.0) {
            return Err(err("FillBlock size must be non-negative"));
        }
        if size.iter().any(|&v| v == 0.0) {
            return Ok(MultiValue::new());
        }
        fill_shape(ctx, id, mat, 1, cf.position, orthonormal_rotation(cf.rotation), size.map(|s| s * 0.5))
    }

    fn fill_ball(_lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("FillBall expects center, radius, and material"));
        }
        let mut iter = args.into_iter();
        let center = read_vec3_arg(&iter.next().unwrap(), "center")?;
        let radius = read_num_arg(&iter.next().unwrap(), "radius")?;
        let mat = read_material_arg(&iter.next().unwrap(), "FillBall")?;
        if radius < 0.0 {
            return Err(err("FillBall radius must be non-negative"));
        }
        if radius == 0.0 {
            return Ok(MultiValue::new());
        }
        fill_shape(ctx, id, mat, 0, center, IDENTITY_ROT, [radius; 3])
    }

    fn fill_cylinder(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 4 {
            return Err(err("FillCylinder expects cframe, height, radius, and material"));
        }
        let mut iter = args.into_iter();
        let cf = part_queries::finite_cframe_arg(lua, &iter.next().unwrap())?;
        let height = read_num_arg(&iter.next().unwrap(), "height")?;
        let radius = read_num_arg(&iter.next().unwrap(), "radius")?;
        let mat = read_material_arg(&iter.next().unwrap(), "FillCylinder")?;
        if height < 0.0 || radius < 0.0 {
            return Err(err("FillCylinder height and radius must be non-negative"));
        }
        if height == 0.0 || radius == 0.0 {
            return Ok(MultiValue::new());
        }
        fill_shape(ctx, id, mat, 2, cf.position, orthonormal_rotation(cf.rotation), [radius, height * 0.5, radius])
    }

    fn fill_wedge(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("FillWedge expects cframe, size, and material"));
        }
        let mut iter = args.into_iter();
        let cf = part_queries::finite_cframe_arg(lua, &iter.next().unwrap())?;
        let size = read_vec3_arg(&iter.next().unwrap(), "size")?;
        let mat = read_material_arg(&iter.next().unwrap(), "FillWedge")?;
        if size.iter().any(|&v| v < 0.0) {
            return Err(err("FillWedge size must be non-negative"));
        }
        if size.iter().any(|&v| v == 0.0) {
            return Ok(MultiValue::new());
        }
        fill_shape(ctx, id, mat, 3, cf.position, orthonormal_rotation(cf.rotation), size.map(|s| s * 0.5))
    }

    fn parse_region_cells(
        v: &Value,
        label: &str,
        require_nonempty: bool,
        max_cells: usize,
    ) -> mlua::Result<([i32; 3], [usize; 3])> {
        let (low, high) = misc_values::region3_bounds(v)
            .ok_or_else(|| err(format!("{label} expects a Region3")))?;
        if !low.iter().chain(high.iter()).all(|x| x.is_finite())
            || (0..3).any(|i| low[i] > high[i])
        {
            return Err(err(format!("{label} requires finite ordered Region3 bounds")));
        }
        let mut c_min = [0i32; 3];
        let mut dims = [0usize; 3];
        for i in 0..3 {
            let c0 = low[i] / CELL_SIZE;
            let c1 = high[i] / CELL_SIZE;
            if c0.fract() != 0.0 || c1.fract() != 0.0 {
                return Err(err(format!("{label} Region3 must be aligned to the voxel grid")));
            }
            if !(-1_000_000_000.0..=1_000_000_000.0).contains(&c0)
                || !(-1_000_000_000.0..=1_000_000_000.0).contains(&c1)
            {
                return Err(err(format!("{label} Region3 exceeds cell coordinate limits")));
            }
            let lo = c0 as i32;
            let hi = c1 as i32;
            c_min[i] = lo;
            dims[i] = (hi - lo).max(0) as usize;
        }
        if require_nonempty && dims.contains(&0) {
            return Err(err(format!(
                "{label} Region3 must have positive volume"
            )));
        }
        let total = dims[0]
            .checked_mul(dims[1])
            .and_then(|n| n.checked_mul(dims[2]))
            .ok_or_else(|| err(format!("{label} Region3 exceeds voxel count limit")))?;
        if total > max_cells {
            return Err(err(format!(
                "{label} Region3 exceeds maximum volume of {max_cells} cells"
            )));
        }
        Ok((c_min, dims))
    }

    fn fill_region(_lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 3 {
            return Err(err("FillRegion expects region, resolution, and material"));
        }
        let mut iter = args.into_iter();
        let reg_val = iter.next().unwrap();
        let res_val = iter.next().unwrap();
        let mat = read_material_arg(&iter.next().unwrap(), "FillRegion")?;
        check_resolution_four(&res_val, "FillRegion")?;
        let (c_min, dims) =
            parse_region_cells(&reg_val, "FillRegion", false, MAX_EDIT_SCAN_CELLS as usize)?;
        if dims.contains(&0) {
            return Ok(MultiValue::new());
        }
        fill_cells(ctx, id, mat, c_min, dims)
    }

    fn fill_cells(ctx: &WorldRef, id: &str, mat: i32, c_min: [i32;3], dims: [usize;3]) -> mlua::Result<MultiValue> {
        let hi = std::array::from_fn(|i| c_min[i] + dims[i] as i32 - 1);
        fill_checked(ctx, id, mat, c_min, hi, |emit| {
            for ix in 0..dims[0] {
                for iy in 0..dims[1] {
                    for iz in 0..dims[2] {
                        let cell = [
                            c_min[0] + ix as i32,
                            c_min[1] + iy as i32,
                            c_min[2] + iz as i32,
                        ];
                        emit(cell, 255,Coverage::Full)?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn replace_material(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 4 {
            return Err(err(
                "ReplaceMaterial expects region, resolution, sourceMaterial, and targetMaterial",
            ));
        }
        let mut iter = args.into_iter();
        let reg_val = iter.next().unwrap();
        let res_val = iter.next().unwrap();
        let src_mat = read_material_arg(&iter.next().unwrap(), "sourceMaterial")?;
        let dst_mat = read_material_arg(&iter.next().unwrap(), "targetMaterial")?;
        check_resolution_four(&res_val, "ReplaceMaterial")?;
        let (c_min, dims) =
            parse_region_cells(&reg_val, "ReplaceMaterial", false, MAX_EDIT_SCAN_CELLS as usize)?;
        if dims.contains(&0) || src_mat == dst_mat {
            return Ok(MultiValue::new());
        }
        let c_max_excl = [
            c_min[0] + dims[0] as i32,
            c_min[1] + dims[1] as i32,
            c_min[2] + dims[2] as i32,
        ];
        if src_mat == MATERIAL_AIR {
            if water::mesh_present(ctx,id) {
                let mut edits = Vec::new();
                with_grid(ctx,id,|grid| -> mlua::Result<()> {
                    let w = ctx.borrow();
                    let read = water::reader(ctx,&w,id,grid);
                    let free = MAX_TERRAIN_CELLS - grid.map_or(0,TerrainGrid::len);
                    for x in c_min[0]..c_max_excl[0] {
                        for y in c_min[1]..c_max_excl[1] {
                            for z in c_min[2]..c_max_excl[2] {
                                if read([x,y,z]).is_some() { continue; }
                                if edits.len() == free {
                                    return Err(err("Terrain sparse voxel cell limit (65536) exceeded"));
                                }
                                edits.push(([x,y,z],Voxel::new(dst_mat,255)));
                            }
                        }
                    }
                    Ok(())
                })?;
                channels::commit_edits(ctx,id,edits.iter().copied())?;
                return Ok(MultiValue::new());
            }
            snapshot::check_work(ctx, id, c_min, c_max_excl)?;
            // Existing received solids do not consume a sparse slot when
            // replacing air. Count holes against the merged view.
            with_grid(ctx,id,|grid| {
                let free = MAX_TERRAIN_CELLS - grid.map_or(0,TerrainGrid::len);
                if dims.iter().product::<usize>() <= free {return Ok(())}
                let w=ctx.borrow();
                let source=snapshot::Snapshot::read(&w,id);
                let mut needed=0;
                for x in c_min[0]..c_max_excl[0] {
                    for y in c_min[1]..c_max_excl[1] {
                        for z in c_min[2]..c_max_excl[2] {
                            if snapshot::lookup(grid, source.as_ref(), [x,y,z]).is_none() {
                                needed+=1;
                                if needed>free {return Err(err("Terrain sparse voxel cell limit (65536) exceeded"))}
                            }
                        }
                    }
                }
                Ok(())
            })?;
        } else {
            return edit_occupied(ctx, id, c_min, c_max_excl,
                |code| code == src_mat, dst_mat, |v| v.replaced(src_mat, dst_mat));
        }
        mutate_grid(ctx, id, true, |grid| {
            let w = ctx.borrow();
            let source = snapshot::Snapshot::read(&w, id);
            for ix in 0..dims[0] {
                for iy in 0..dims[1] {
                    for iz in 0..dims[2] {
                        let cell = [
                            c_min[0] + ix as i32,
                            c_min[1] + iy as i32,
                            c_min[2] + iz as i32,
                        ];
                        if snapshot::lookup(Some(grid), source.as_ref(), cell).is_none() {
                            grid.set_voxel(cell, dst_mat, 255)?;
                        }
                    }
                }
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    // Track disconnected voxel edits without allocating per cell.
    // At capacity widen an existing box: extra wakes are safe, lost edits aren't.
    #[derive(Default)]
    struct EditPatches {
        boxes: [[[i32; 3]; 2]; 8],
        len: usize,
    }

    impl EditPatches {
        // When a new island is distant, combine two closer existing
        // patches and reuse the freed slot. Compare axis gaps in u64 so
        // opposite signed coordinates cannot overflow the distance.
        fn compact(&mut self, cell: [i32; 3]) -> usize {
            let gap = |a: [[i32; 3]; 2], b: [[i32; 3]; 2]| -> u64 {
                (0..3).map(|i| {
                    let left = a[0][i].max(b[0][i]);
                    let right = a[1][i].min(b[1][i]);
                    u64::from(left.abs_diff(right.min(left)))
                }).sum()
            };
            let mut best = u64::MAX;
            let mut pair = (0, self.len);
            for i in 0..self.len {
                let distance = gap(self.boxes[i], [cell; 2]);
                if distance < best {
                    best = distance;
                    pair = (i, self.len);
                }
            }
            // Each disconnected cell is at least two indices away.
            if best > 2 {
                'pairs: for i in 0..self.len {
                    for j in i + 1..self.len {
                        let distance = gap(self.boxes[i], self.boxes[j]);
                        if distance < best {
                            best = distance;
                            pair = (i, j);
                            if best <= 2 { break 'pairs; }
                        }
                    }
                }
            }
            let (i, j) = pair;
            if j == self.len { return i; }
            for axis in 0..3 {
                self.boxes[i][0][axis] = self.boxes[i][0][axis].min(self.boxes[j][0][axis]);
                self.boxes[i][1][axis] = self.boxes[i][1][axis].max(self.boxes[j][1][axis]);
            }
            self.boxes[j] = [cell; 2];
            j
        }

        fn add(&mut self, cell: [i32; 3]) {
            let slot = self.boxes[..self.len].iter().position(|[lo, hi]| {
                (0..3).all(|i| cell[i] >= lo[i].saturating_sub(1)
                    && cell[i] <= hi[i].saturating_add(1))
            });
            if slot.is_none() && self.len < self.boxes.len() {
                self.boxes[self.len] = [cell; 2];
                self.len += 1;
                return;
            }
            let index = slot.unwrap_or_else(|| self.compact(cell));
            let [lo, hi] = &mut self.boxes[index];
            for i in 0..3 {
                lo[i] = lo[i].min(cell[i]);
                hi[i] = hi[i].max(cell[i]);
            }
        }

        fn publish(&self, ctx: &WorldRef, id: &str) {
            if self.len < 2 { return; }
            let mut w = ctx.borrow_mut();
            for &bounds in &self.boxes[1..self.len] {
                w.nodes.note_terrain_region(id, bounds);
            }
        }
    }

    #[test]
    fn terrain_edit_patch_compaction_preserves_every_changed_cell() {
        let mut patches = EditPatches::default();
        let cells = (0i32..512).map(|i| [
            i.wrapping_mul(1_000_003), i.wrapping_mul(101_101_101), -i * 3,
        ]).chain([[i32::MIN; 3], [i32::MAX; 3]]);
        for cell in cells.clone() { patches.add(cell); }
        assert_eq!(patches.len, 8);
        for cell in cells {
            assert!(patches.boxes.iter().any(|[lo, hi]| {
                (0..3).all(|i| (lo[i]..=hi[i]).contains(&cell[i]))
            }), "lost edit {cell:?}");
        }
    }

    // Edit native received layers in place; converting them into sparse
    // four-stud averages would move surviving layers and consume edit slots.
    fn edit_occupied(
        ctx: &WorldRef, id: &str, c_min: [i32;3], c_max_excl: [i32;3],
        matches: impl Fn(i32) -> bool, target: i32, transform: impl Fn(Voxel) -> Option<Voxel>,
    ) -> mlua::Result<MultiValue> {
        if water::mesh_present(ctx,id) {
            if matches(MATERIAL_WATER) && water::mesh_overlaps(ctx,id,c_min,c_max_excl) {
                water::prepare_edit(ctx,id,std::iter::empty())?;
                if water::mesh_present(ctx,id) {
                    // The lake is too large to expand. Stage just the cells
                    // being replaced, including any previous sparse edits.
                    let mut edits = Vec::new();
                    with_grid(ctx,id,|grid| {
                        let mut stage = |pos, old| {
                            if let Some(next) = transform(old) {
                                if next != old { edits.push((pos,next)); }
                            }
                            Ok(())
                        };
                        water::visit_pools(ctx,id,grid,c_min,c_max_excl,&mut stage)?;
                        if let Some(grid) = grid {
                            for (&pos,&v) in &grid.cells {
                                if (0..3).all(|i| pos[i]>=c_min[i] && pos[i]<c_max_excl[i]) {
                                    stage(pos,v)?;
                                }
                            }
                        }
                        Ok::<_,mlua::Error>(())
                    })?;
                    channels::commit_edits(ctx,id,edits.iter().copied())?;
                    return Ok(MultiValue::new());
                }
            } else if !terrain_has_sparse_voxels(ctx,id) {
                return Ok(MultiValue::new());
            }
        }
        if let Some(cuts) = snapshot::Cuts::new(ctx, id) {
            cuts.replace(ctx, id, c_min, c_max_excl, matches, target)?;
        }
        let volume = (0..3).map(|i| (c_max_excl[i] - c_min[i]) as usize).product::<usize>();
        mutate_grid(ctx, id, false, |grid| {
            let before = grid.len();
            let mut replace = |cell: [i32; 3], voxel: &mut Voxel, water: &mut water::Counts| {
                let Some(next) = transform(*voxel) else { return true };
                if next == *voxel { return true; }
                grid.edited.add(cell);
                water.change(cell, Some(*voxel), (next.occupancy != 0).then_some(next));
                if next.occupancy == 0 {
                    return false;
                }
                *voxel = next;
                true
            };
            if volume <= before {
                for x in c_min[0]..c_max_excl[0] {
                    for y in c_min[1]..c_max_excl[1] {
                        for z in c_min[2]..c_max_excl[2] {
                            let pos = [x, y, z];
                            if let Some(v) = grid.cells.get_mut(&pos) {
                                if !replace(pos, v, &mut grid.water) {
                                    grid.cells.remove(&pos);
                                    grid.bounds_dirty = true;
                                }
                            }
                        }
                    }
                }
            } else {
                grid.cells.retain(|cell, v| {
                    (0..3).any(|i| cell[i] < c_min[i] || cell[i] >= c_max_excl[i])
                        || replace(*cell, v, &mut grid.water)
                });
                grid.bounds_dirty |= grid.len() != before;
            }
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn read_voxels(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 2 {
            return Err(err("ReadVoxels expects region and resolution"));
        }
        let mut iter = args.into_iter();
        let reg_val = iter.next().unwrap();
        let res_val = iter.next().unwrap();
        check_resolution_four(&res_val, "ReadVoxels")?;
        let (c_min, dims) =
            parse_region_cells(&reg_val, "ReadVoxels", true, MAX_READ_WRITE_CELLS)?;
        snapshot::check_work(ctx, id, c_min, std::array::from_fn(|i| c_min[i]+dims[i] as i32))?;
        let (nx, ny, nz) = (dims[0], dims[1], dims[2]);

        let air_val = Value::UserData(super::super::enums::enum_item(lua, "Material", "Air")?);
        let mut mat_cache: Vec<(i32, Value)> = vec![(MATERIAL_AIR, air_val.clone())];

        let size_vec = Vector::new(nx as f32, ny as f32, nz as f32);
        let materials = lua.create_table_with_capacity(nx, 1)?;
        let occupancies = lua.create_table_with_capacity(nx, 1)?;
        materials.raw_set("Size", Value::Vector(size_vec))?;
        occupancies.raw_set("Size", Value::Vector(size_vec))?;

        with_grid(ctx, id, |opt_grid| -> mlua::Result<()> {
            let w=ctx.borrow();
            let read = water::reader(ctx, &w, id, opt_grid);
            for ix in 0..nx {
                let mat_x = lua.create_table_with_capacity(ny, 0)?;
                let occ_x = lua.create_table_with_capacity(ny, 0)?;
                for iy in 0..ny {
                    let mat_xy = lua.create_table_with_capacity(nz, 0)?;
                    let occ_xy = lua.create_table_with_capacity(nz, 0)?;
                    for iz in 0..nz {
                        let cell = [
                            c_min[0] + ix as i32,
                            c_min[1] + iy as i32,
                            c_min[2] + iz as i32,
                        ];
                        if let Some(v) = read(cell) {
                            let mv = if let Some((_, cached)) =
                                mat_cache.iter().find(|(code, _)| *code == v.material)
                            {
                                cached.clone()
                            } else {
                                let decoded = values::from_json(
                                    lua,
                                    &json!({"$enum": {"type": "Material", "value": v.material}}),
                                )?;
                                mat_cache.push((v.material, decoded.clone()));
                                decoded
                            };
                            mat_xy.raw_set(iz + 1, mv)?;
                            occ_xy.raw_set(iz + 1, f64::from(v.occupancy) / 255.0)?;
                        } else {
                            mat_xy.raw_set(iz + 1, air_val.clone())?;
                            occ_xy.raw_set(iz + 1, 0.0_f64)?;
                        }
                    }
                    mat_x.raw_set(iy + 1, mat_xy)?;
                    occ_x.raw_set(iy + 1, occ_xy)?;
                }
                materials.raw_set(ix + 1, mat_x)?;
                occupancies.raw_set(ix + 1, occ_x)?;
            }
            Ok(())
        })?;

        Ok(MultiValue::from_vec(vec![
            Value::Table(materials),
            Value::Table(occupancies),
        ]))
    }

    fn write_voxels(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if args.len() != 4 {
            return Err(err(
                "WriteVoxels expects region, resolution, materials, and occupancies",
            ));
        }
        let mut iter = args.into_iter();
        let reg_val = iter.next().unwrap();
        let res_val = iter.next().unwrap();
        let mats_val = iter.next().unwrap();
        let occs_val = iter.next().unwrap();
        check_resolution_four(&res_val, "WriteVoxels")?;
        let (c_min, dims) =
            parse_region_cells(&reg_val, "WriteVoxels", true, MAX_READ_WRITE_CELLS)?;
        snapshot::check_work(ctx, id, c_min, std::array::from_fn(|i| c_min[i]+dims[i] as i32))?;
        let (nx, ny, nz) = (dims[0], dims[1], dims[2]);
        let Value::Table(mats_tbl) = mats_val else {
            return Err(err("WriteVoxels materials must be a 3D table"));
        };
        let Value::Table(occs_tbl) = occs_val else {
            return Err(err("WriteVoxels occupancies must be a 3D table"));
        };

        // Compare complete voxels, including any liquid and custom slot
        // that a legacy write would discard. Stage only actual changes.
        let mut parsed = Vec::new();
        with_grid(ctx, id, |grid| -> mlua::Result<()> {
            let w = ctx.borrow();
            let read = water::reader(ctx, &w, id, grid);
            for ix in 0..nx {
                let Value::Table(mx) = mats_tbl.raw_get::<Value>(ix + 1)? else {
                    return Err(err("WriteVoxels materials dimension mismatch"));
                };
                let Value::Table(ox) = occs_tbl.raw_get::<Value>(ix + 1)? else {
                    return Err(err("WriteVoxels occupancies dimension mismatch"));
                };
                for iy in 0..ny {
                    let Value::Table(mxy) = mx.raw_get::<Value>(iy + 1)? else {
                        return Err(err("WriteVoxels materials dimension mismatch"));
                    };
                    let Value::Table(oxy) = ox.raw_get::<Value>(iy + 1)? else {
                        return Err(err("WriteVoxels occupancies dimension mismatch"));
                    };
                    for iz in 0..nz {
                        let mv: Value = mxy.raw_get(iz + 1)?;
                        let ov: Value = oxy.raw_get(iz + 1)?;
                        let mat = read_material_arg(&mv, "WriteVoxels material")?;
                        let occ_f = read_num_arg(&ov, "WriteVoxels occupancy")?.clamp(0.0, 1.0);
                        let occ = if mat == MATERIAL_AIR {
                            0
                        } else {
                            (occ_f * 255.0).round() as u8
                        };
                        let pos = [c_min[0]+ix as i32, c_min[1]+iy as i32, c_min[2]+iz as i32];
                        let next = Voxel::new(mat, occ);
                        let changed = match read(pos) {
                            Some(old) => old != next,
                            None => occ != 0,
                        };
                        if changed { parsed.push((pos, next)); }
                    }
                }
            }
            Ok(())
        })?;
        if !parsed.is_empty() {
            channels::commit_edits(ctx, id, parsed.iter().copied())?;
        }
        Ok(MultiValue::new())
    }

    fn clear_voxels(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if !args.is_empty() {
            return Err(err("Clear expects no arguments"));
        }
        if snapshot::Snapshot::read(&ctx.borrow(), id).is_some()
            || terrain_geometry(&ctx.borrow(), id).is_ok_and(|data| data["kind"] == "triangle_mesh") {
            // Mask the received geometry locally. Keep an explicit empty
            // grid so physics cannot fall back to the terrain's Size box.
            world::set_engine_property(ctx, id, "CollisionGeometry", json!({
                "kind":"voxel_grid","origin":[0,0,0],"cell_size":[4,4,4],
                "dimensions":[1,1,1],"occupancy":[false]
            }), None)?;
            ctx.borrow_mut().nodes.note_terrain_edit(id);
        }
        mutate_grid(ctx, id, false, |grid| {
            grid.clear();
            Ok(())
        })?;
        Ok(MultiValue::new())
    }

    fn count_cells(
        _lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        args: MultiValue,
    ) -> mlua::Result<MultiValue> {
        ensure_terrain_receiver(ctx, id)?;
        if !args.is_empty() {
            return Err(err("CountCells expects no arguments"));
        }
        let count = with_grid(ctx, id, |grid| -> mlua::Result<usize> {
            let mut count = grid.map_or(0usize, TerrainGrid::len);
            snapshot::visit_unedited(ctx, id, grid, [i32::MIN; 3], [i32::MAX; 3], |_, _| {
                count += 1;
                Ok(())
            })?;
            Ok(count)
        })?;
        Ok(single_return(Value::Integer(count as i64)))
    }

    fn terrain_workspace_getter(
        lua: &Lua,
        ctx: &WorldRef,
        id: &str,
        key: &str,
    ) -> mlua::Result<Option<Value>> {
        if key != "Terrain" || !world::is_a(ctx, id, "Workspace") {
            return Ok(None);
        }
        let existing = {
            let w = ctx.borrow();
            w.nodes
                .class_ids("Terrain")
                .into_iter()
                .find(|tid| {
                    w.nodes.is_live(tid) && w.nodes.live_parent_str(tid).as_deref() == Some(id)
                })
                .or_else(|| {
                    world::get_property_from_world(&w, id, "Terrain")
                        .ok()
                        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
                        .filter(|tid| w.nodes.is_live(tid))
                })
        };
        if let Some(tid) = existing {
            return world::instance(lua, ctx, &tid).map(Some);
        }
        let terrain_id = format!("__terrain__:{id}");
        {
            let mut w = ctx.borrow_mut();
            if !w.nodes.is_live(id) {
                return Err(err("Workspace is destroyed"));
            }
            if !w.nodes.is_live(&terrain_id) {
                let mut props = serde_json::Map::new();
                props.insert("Anchored".into(), json!(true));
                props.insert("CanCollide".into(), json!(true));
                props.insert("CanQuery".into(), json!(true));
                props.insert("CanTouch".into(), json!(true));
                props.insert(
                    "Material".into(),
                    json!({"$enum": {"type": "Material", "name": "Plastic", "value": 256}}),
                );
                let node = world::Node {
                    id: terrain_id.clone(),
                    class_name: "Terrain".into(),
                    name: "Terrain".into(),
                    parent: Some(id.to_owned()),
                    destroyed: false,
                    parent_locked: false,
                    server_owned: true,
                    received_creation_complete: true,
                    attributes_known: true,
                    collection_tags_known: true,
                    projected: None,
                    data: world::NodeData {
                        properties: props.into(),
                        local_overrides: Default::default(),
                        attributes: serde_json::Map::new().into(),
                        revisions: Default::default(),
                        local_revision: 0,
                        collection_tags: Vec::new(),
                    }
                    .pack(),
                };
                w.nodes.insert(terrain_id.clone(), node);
            }
        }
        world::instance(lua, ctx, &terrain_id).map(Some)
    }

    pub(super) fn install(ctx: &WorldRef) {
        terrain_materials::install(ctx);
        world::register_keyed_getter(ctx, "Terrain", terrain_workspace_getter);
        world::register_keyed_setter(ctx, "Terrain", |_, ctx, id, _, _| {
            if world::is_a(ctx, id, "Workspace") {
                return Err(err("Terrain is read-only"));
            }
            Ok(false)
        });
        for (name, method) in [
            ("WorldToCell", world_to_cell as world::Method),
            ("WorldToCellPreferSolid", world_to_cell_prefer_solid),
            ("WorldToCellPreferEmpty", world_to_cell_prefer_empty),
            ("CellToWorld", cell_to_world),
            ("CellCornerToWorld", cell_to_world),
            ("AutowedgeCell", autowedge_cell),
            ("AutowedgeCells", autowedge_cells),
            ("GetCell", legacy::get),
            ("GetWaterCell", legacy::get_water),
            ("SetCell", legacy::set),
            ("SetCells", legacy::set_region),
            ("SetWaterCell", legacy::set_water),
            ("CellCenterToWorld", cell_center_to_world),
            ("CopyRegion", regions::copy),
            ("PasteRegion", regions::paste),
            ("FillBlock", fill_block),
            ("FillBall", fill_ball),
            ("FillCylinder", fill_cylinder),
            ("FillWedge", fill_wedge),
            ("FillRegion", fill_region),
            ("ReplaceMaterial", replace_material),
            ("ReadVoxelChannels", channels::read),
            ("ClearVoxelsAsync_beta", channels::clear),
            ("ReadVoxelsAsync_beta", channels::operations::read),
            ("WriteVoxelsAsync_beta", channels::operations::write),
            ("ModifyVoxelsAsync_beta", channels::operations::modify),
            ("IterateVoxelsAsync_beta", channels::operations::iterate),
            ("WriteVoxelChannels", channels::write),
            ("ReadVoxels", read_voxels),
            ("WriteVoxels", write_voxels),
            ("Clear", clear_voxels),
            ("CountCells", count_cells),
        ] {
            world::register_method(ctx, "Terrain", name, method);
        }
    }
}

#[allow(unused_imports)]
pub(crate) use terrain_voxels::{terrain_has_sparse_voxels, terrain_solid_aabb_near};

pub fn install(_lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    world::register_method(ctx, "MeshPart", "ApplyMesh", apply_mesh::apply);
    part_queries::install(ctx);
    part_velocity::install(ctx);
    assembly_inertia::install(ctx);
    part_grounded::install(ctx);
    part_derived_members::install(ctx);
    terrain_voxels::install(ctx);
    for root in ["WorldRoot", "Workspace", "WorldModel"] {
        world::register_method(ctx, root, "Raycast", raycast);
        world::register_method(ctx, root, "GetPartBoundsInBox", |lua, ctx, id, args| {
            overlap_query(lua, ctx, id, "GetPartBoundsInBox", args)
        });
        world::register_method(ctx, root, "GetPartBoundsInRadius", |lua, ctx, id, args| {
            overlap_query(lua, ctx, id, "GetPartBoundsInRadius", args)
        });
        for (name, method) in [
            ("FindPartOnRay", find_part_on_ray as world::Method),
            ("findPartOnRay", find_part_on_ray_lower),
            ("FindPartOnRayWithIgnoreList", find_part_on_ray_with_ignore_list),
            ("FindPartOnRayWithWhitelist", find_part_on_ray_with_whitelist),
            ("FindPartOnRayWithWhiteList", find_part_on_ray_with_whitelist),
            ("FindPartsInRegion3", reg_find as world::Method),
            ("findPartsInRegion3", reg_find_lower as world::Method),
            (
                "FindPartsInRegion3WithIgnoreList",
                reg_ignore as world::Method,
            ),
            (
                "FindPartsInRegion3WithWhiteList",
                reg_white as world::Method,
            ),
            ("IsRegion3Empty", reg_empty as world::Method),
            (
                "IsRegion3EmptyWithIgnoreList",
                reg_empty_ignore as world::Method,
            ),
        ] {
            world::register_method(ctx, root, name, method);
        }
    }
    for class in [
        "BasePart",
        "Part",
        "MeshPart",
        "WedgePart",
        "CornerWedgePart",
        "TrussPart",
        "UnionOperation",
        "Seat",
        "VehicleSeat",
        "SpawnLocation",
        "Terrain",
    ] {
        world::register_method(ctx, class, "GetClosestPointOnSurface", closest_point);
        world::register_method(ctx, class, "GetMass", get_mass);
    }
    world::register_keyed_getter(ctx, "Mass", mass_getter);
    world::register_keyed_getter(ctx, "CurrentPhysicalProperties", mass_getter);
    world::register_keyed_setter(ctx, "CurrentPhysicalProperties", |_,ctx,id,_,_| {
        if world::is_a(ctx,id,"BasePart") { return Err(err("CurrentPhysicalProperties is read-only")); }
        Ok(false)
    });
    world::register_keyed_setter(ctx, "CustomPhysicalProperties", |lua,ctx,id,key,value| {
        if !world::is_a(ctx,id,"BasePart") && !world::is_a(ctx,id,"MaterialVariant") { return Ok(false); }
        if !matches!(value,Value::Nil) && !matches!(&value, Value::UserData(ud)
            if ud.is::<crate::engine_physical_properties::PhysicalPropertiesValue>()) {
            return Err(err("CustomPhysicalProperties requires PhysicalProperties or nil"));
        }
        world::set_property(lua,ctx,id,key,values::to_json(lua,&value)?)?;
        Ok(true)
    });
    world::register_keyed_getter(ctx, "CenterOfMass", mass_getter);
    world::register_keyed_getter(ctx, "AssemblyMass", mass_getter);
    world::register_keyed_getter(ctx, "AssemblyCenterOfMass", mass_getter);
    for key in ["Mass", "CenterOfMass", "AssemblyMass", "AssemblyCenterOfMass"] {
        world::register_keyed_setter(ctx, key, |_,ctx,id,key,_| {
            if world::is_a(ctx,id,"BasePart") { return Err(err(format!("{key} is read-only"))); }
            Ok(false)
        });
    }
    world::register_keyed_getter(ctx, "CollisionGroupId", collision_group_id_getter);
    for class in [
        "BasePart",
        "Part",
        "MeshPart",
        "WedgePart",
        "CornerWedgePart",
        "TrussPart",
        "UnionOperation",
        "Seat",
        "VehicleSeat",
        "SpawnLocation",
    ] {
        world::register_method(ctx, class, "CanCollideWith", can_collide_with);
        world::register_method(
            ctx,
            class,
            "GetNoCollisionConstraints",
            no_collision_constraints,
        );
    }
    for root in ["Workspace", "WorldModel"] {
        for (name, method) in [
            ("GetMaxCollisionGroups", g_max as world::Method),
            ("GetRegisteredCollisionGroups", g_registered),
            ("CollisionGroupsAreCollidable", g_collidable),
            ("IsCollisionGroupRegistered", g_is_registered),
            ("RegisterCollisionGroup", g_register),
            ("UnregisterCollisionGroup", g_unregister),
            ("RenameCollisionGroup", g_rename),
            ("CollisionGroupSetCollidable", g_set_collidable),
        ] {
            world::register_method(ctx, root, name, method)
        }
    }
    for (name, method) in [
        ("GetMaxCollisionGroups", g_max as world::Method),
        ("GetCollisionGroups", g_get_groups),
        ("GetCollisionGroupId", g_get_id),
        ("GetCollisionGroupName", g_get_name),
        ("CollisionGroupContainsPart", g_contains),
        ("SetPartCollisionGroup", g_set_part),
        ("CreateCollisionGroup", g_create),
        ("RemoveCollisionGroup", g_remove),
    ] {
        world::register_method(ctx, "PhysicsService", name, method)
    }
    Ok(())
}

#[cfg(test)]
mod spatial_broadphase_tests {
    use super::world::{World, WorldRef};
    use crate::{
        engine_world_projection::ProjectionContext,
        engine_world_view::SharedWorldView,
        rust_host::install_bindings,
    };
    use rove_client_core::{
        schema::{ClassDesc, PropertyDesc, Schema},
        world::WorldStore,
    };
    use serde_json::json;
    use std::{cell::RefCell, collections::HashMap, rc::Rc};

    fn test_schema() -> Schema {
        Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![
                ClassDesc {
                    id: 0,
                    name: "DataModel".into(),
                    properties: vec![],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 1,
                    name: "Workspace".into(),
                    properties: vec![],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 2,
                    name: "Part".into(),
                    properties: vec![0, 1],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
            ],
            properties: vec![
                PropertyDesc {
                    id: 0,
                    class: 2,
                    name: "CFrame".into(),
                    type_id: 27,
                    enum_id: None,
                    lr_type: None,
                },
                PropertyDesc {
                    id: 1,
                    class: 2,
                    name: "Size".into(),
                    type_id: 22,
                    enum_id: None,
                    lr_type: None,
                },
            ],
            events: vec![],
            strings: vec![String::new()],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 2,
            decoded_bytes: 0,
        }
    }

    #[test]
    fn spatial_queries_cull_shared_parts_without_materializing_nodes() -> mlua::Result<()> {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game","parent":null}),
            json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{
                "CollisionGroups":"Default^0^1\\Ghost^1^2"
            }}),
            json!({"id":"folder","class_name":"Folder","name":"MapParts","parent":"ws"}),
        ];
        // 2,500 untouched projected parts scattered far from the origin, plus
        // two target parts near x = 8 and x = 14 along +X.
        for i in 0..2500 {
            let x = 200.0 + (i % 50) as f64 * 10.0;
            let z = 200.0 + (i / 50) as f64 * 10.0;
            nodes.push(json!({
                "id": format!("far_{i:04}"),
                "class_name": "Part",
                "name": "FarPart",
                "parent": "folder",
                "properties": {
                    "CFrame": {"position": [x, 0.0, z], "rotation_id": 2},
                    "Size": {"$vector3": [2.0, 2.0, 2.0]},
                    "Material": {"$enum": {"type": "Material", "value": 256}},
                    "CanCollide": true,
                    "CanQuery": true
                }
            }));
        }
        nodes.push(json!({
            "id": "near_a",
            "class_name": "Part",
            "name": "NearA",
            "parent": "folder",
            "properties": {
                "CFrame": {"position": [8.0, 0.0, 0.0], "rotation_id": 2},
                "Size": {"$vector3": [2.0, 4.0, 4.0]},
                "Material": {"$enum": {"type": "Material", "value": 256}},
                "CanCollide": true,
                "CanQuery": true
            }
        }));
        nodes.push(json!({
            "id": "near_b",
            "class_name": "Part",
            "name": "NearB",
            "parent": "folder",
            "properties": {
                "CFrame": {"position": [14.0, 0.0, 0.0], "rotation_id": 2},
                "Size": {"$vector3": [2.0, 4.0, 4.0]},
                "Material": {"$enum": {"type": "Material", "value": 1088}},
                "CanCollide": true,
                "CanQuery": true
            }
        }));

        let store = WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":nodes})).unwrap();
        let context = ProjectionContext::new(&test_schema(), HashMap::new()).unwrap();
        let view = SharedWorldView::projected(store.view(), context);
        let world: WorldRef = Rc::new(RefCell::new(
            World::from_snapshot(
                &json!({"version":1,"sequence":1,"services":{"Workspace":"ws"},"nodes":[]}),
                Some(&view),
            )
            .unwrap(),
        ));
        let lua = mlua::Lua::new();
        install_bindings(&lua, &world)?;

        let materialized_before = world.borrow().nodes.materialized_count();
        // A client starts with its engine services and the objects its CoreScripts put in
        // CoreGui (core_gui_objects::OBJECTS); none of the 2,500 shared parts may join them.
        assert!(
            materialized_before
                < 32 + crate::rust_host::world::REAL_CLIENT_SERVICES.len()
                    + 1
                    + crate::rust_host::core_gui_objects::OBJECTS.len(),
            "2,500+ shared projected parts must start unmaterialized (got {materialized_before})"
        );

        let ok: bool = lua
            .load(
                r#"
                local r = workspace:Raycast(Vector3.zero, Vector3.new(100, 0, 0))
                assert(r ~= nil and r.Instance.Name == "NearA" and math.abs(r.Distance - 7.0) < 1e-6)
                assert(r.Instance:GetClosestPointOnSurface(Vector3.zero) == Vector3.new(7, 0, 0))
                assert(r.Instance:GetClosestPointOnSurface(Vector3.new(8, 1, 0)) == Vector3.new(8, 1, 0))

                local b = workspace:Blockcast(CFrame.identity, Vector3.new(2, 2, 2), Vector3.new(100, 0, 0))
                assert(b ~= nil and b.Instance.Name == "NearA" and math.abs(b.Distance - 6.0) < 1e-6)

                local s = workspace:Spherecast(Vector3.zero, 1.0, Vector3.new(100, 0, 0))
                assert(s ~= nil and s.Instance.Name == "NearA" and math.abs(s.Distance - 6.0) < 1e-6)

                local inBox = workspace:GetPartBoundsInBox(CFrame.new(11, 0, 0), Vector3.new(10, 4, 4))
                assert(#inBox == 2)

                local inRad = workspace:GetPartBoundsInRadius(Vector3.new(8, 0, 0), 2.5)
                assert(#inRad == 1 and inRad[1].Name == "NearA")

                local reg = Region3.new(Vector3.new(6, -3, -3), Vector3.new(10, 3, 3))
                assert(#workspace:FindPartsInRegion3(reg) == 1)
                assert(workspace:IsRegion3Empty(reg) == false)
                assert(workspace:IsRegion3Empty(Region3.new(Vector3.new(-50, -50, -50), Vector3.new(-40, -40, -40))) == true)
                return true
            "#,
            )
            .eval()?;
        assert!(ok);

        // Neither the 2,500 culled parts nor the 2 hit projected parts should
        // be permanently expanded into resident Node wrappers!
        for i in 0..2500 {
            let expected = [199. + (i % 50) as f64 * 10., 0., 199. + (i / 50) as f64 * 10.];
            assert_eq!(super::nearest_part_point(&world, &format!("far_{i:04}"), [0.; 3])?, expected);
        }
        assert_eq!(
            world.borrow().nodes.materialized_count(),
            materialized_before,
            "spatial queries must not materialize untouched shared world records"
        );
        let bounds = super::WorldAabb { low: [-20.; 3], high: [20.; 3] };
        let candidates = || {
            let w = world.borrow();
            super::RayCache::refresh(&w);
            let windowed = super::RayCache::select_window(&w, bounds, false);
            let cache = w.ray_cache.borrow();
            let mut ids = cache.blast_candidates(windowed, bounds)
                .map(|row| row.id.to_string()).collect::<Vec<_>>();
            ids.sort();
            (cache.candidates(windowed).count(), ids)
        };
        candidates();
        let (visited, ids) = candidates();
        assert_eq!(ids, ["near_a", "near_b"]);
        assert!(visited < 32, "visited {visited} rows in a warm blast window");
        let far = super::world::instance(&lua, &world, "far_0000")?;
        lua.globals().set("moved", far)?;
        lua.load("moved.CFrame = CFrame.new(4, 0, 0)").exec()?;
        assert_eq!(candidates().1, ["far_0000", "near_a", "near_b"]);
        Ok(())
    }

    #[test]
    fn large_filter_sets_and_all_five_shapes_preserve_exact_hits() -> mlua::Result<()> {
        let (lua, _world) = super::tests_helper_spatial_world();
        let ok: bool = lua
            .load(
                r#"
                local excluded = {}
                for i = 1, 16 do
                    local decoy = Instance.new("Part", workspace)
                    decoy.Anchored = true
                    decoy.Size = Vector3.new(2, 4, 4)
                    decoy.CFrame = CFrame.new(2 + i * 0.5, 0, 0)
                    table.insert(excluded, decoy)
                end

                -- Test all 5 primitive shapes behind the 16-entry (>8 HashSet) exclusion wall
                local shapes = {
                    Enum.PartType.Ball,
                    Enum.PartType.Block,
                    Enum.PartType.Cylinder,
                    Enum.PartType.Wedge,
                    Enum.PartType.CornerWedge,
                }
                local params = RaycastParams.new()
                params.FilterType = Enum.RaycastFilterType.Exclude
                params.FilterDescendantsInstances = excluded

                local overlapParams = OverlapParams.new()
                overlapParams.FilterType = Enum.RaycastFilterType.Exclude
                overlapParams.FilterDescendantsInstances = excluded

                local probe = Instance.new("Part", workspace)
                probe.Anchored = true
                probe.Size = Vector3.new(2, 2, 2)
                probe.CFrame = CFrame.new(20, 0, 0)
                table.insert(excluded, probe)
                params.FilterDescendantsInstances = excluded
                overlapParams.FilterDescendantsInstances = excluded

                for _, sh in ipairs(shapes) do
                    local target = Instance.new("Part", workspace)
                    target.Anchored = true
                    target.Shape = sh
                    target.Size = Vector3.new(4, 4, 4)
                    target.CFrame = CFrame.new(20, -1, 0) * CFrame.Angles(0, math.pi / 6, 0)

                    local r = workspace:Raycast(Vector3.new(0, -1, 0), Vector3.new(30, 0, 0), params)
                    assert(r ~= nil and r.Instance == target)
                    assert(math.abs(r.Normal.Magnitude - 1.0) < 1e-4)

                    local b = workspace:Blockcast(CFrame.new(0, -1, 0), Vector3.new(1, 1, 1), Vector3.new(30, 0, 0), params)
                    assert(b ~= nil and b.Instance == target)

                    local s = workspace:Spherecast(Vector3.new(0, -1, 0), 0.5, Vector3.new(30, 0, 0), params)
                    assert(s ~= nil and s.Instance == target)

                    probe.CFrame = CFrame.new(20, -1, 0)
                    local parts = workspace:GetPartsInPart(probe, overlapParams)
                    assert(#parts == 1 and parts[1] == target)

                    target:Destroy()
                end
                return true
            "#,
            )
            .eval()?;
        assert!(ok);
        Ok(())
    }
}

#[cfg(test)]
fn tests_helper_spatial_world() -> (mlua::Lua, WorldRef) {
    let snapshot = serde_json::json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "ws"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game", "parent": null},
            {"id": "ws", "class_name": "Workspace", "name": "Workspace", "parent": "game", "server_owned": true, "properties": {}}
        ]
    });
    let world: WorldRef = std::rc::Rc::new(std::cell::RefCell::new(
        world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = mlua::Lua::new();
    super::install_bindings(&lua, &world).unwrap();
    (lua, world)
}
