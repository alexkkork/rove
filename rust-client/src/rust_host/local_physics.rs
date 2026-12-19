//! Bounded in-VM rigid-body, mover, constraint, Humanoid, and touch simulation.
//!
//! Designed for two execution modes:
//! 1. Explicit `Workspace:StepPhysics(dt, parts?)` / `stepphysics(dt, parts?)`,
//!    which steps all unanchored `BasePart`s in `parts` (or the `WorldRoot`).
//! 2. Automatic per-frame stepping inside `frame_phases::step`, with an `O(1)`
//!    zero-allocation fast exit when idle so passive unanchored snapshot parts
//!    stay untouched unless physics motion, movers, Humanoid intents, or
//!    `setphysicsenabled(true)` are active.

use super::super::{
    actors, closures, geometry, humanoid_state, joint_graph, signals, world,
};
use mlua::{Lua, MultiValue, Value};
use serde_json::{json, Value as Json};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap, HashSet},
    rc::{Rc, Weak},
    sync::Arc,
};

#[path = "physics_angular.rs"]
mod physics_angular;
pub(crate) use physics_angular::{AngularDrive, AngularTarget};
#[path = "physics_animation.rs"]
mod animation;
pub(crate) use animation::Spring as AnimationSpring;
#[path = "physics_position.rs"]
mod position;
#[path = "physics_loads.rs"]
mod loads;
#[path = "physics_align.rs"]
mod align;
pub(crate) use align::{OwnedPosition,DistanceDrive,JointStops,ForceFrame};
pub(crate) use physics_socket::Socket;
pub(crate) use physics_winch::Winch;
#[path = "physics_orientation.rs"]
mod orientation;
pub(crate) use orientation::OwnedOrientation;
pub(crate) use physics_angular::{aligned_spin,pair_spin};
#[path = "physics_line.rs"]
mod physics_line;
#[path = "physics_torsion.rs"]
mod torsion;
pub(crate) use torsion::Spring as TorsionSpring;
#[path = "physics_cylinder.rs"]
mod cylinder;
pub(crate) use cylinder::Spin as HingeSpin;
#[path = "physics_slider.rs"]
mod slider;
pub(crate) use slider::Rail;
#[path = "physics_rod.rs"]
mod rod;
#[path = "physics_chain.rs"]
mod chain;
#[path = "physics_winch.rs"]
mod physics_winch;
#[path = "physics_springs.rs"]
mod springs;
#[path = "physics_socket.rs"]
mod physics_socket;
#[path = "physics_pivots.rs"]
mod pivots;
#[path = "physics_joints.rs"]
mod physics_joints;
#[path = "physics_vehicle.rs"]
mod vehicle;
pub(crate) use physics_joints::{legacy_axis,rotate_basis};
use physics_joints::{wake_connected, JointInputs};
#[path = "physics_contact_blocks.rs"]
mod contact_blocks;
#[path = "collision_summaries.rs"]
mod summaries;
#[path = "physics_precise.rs"]
mod precise;
#[path = "physics_round.rs"]
mod round;
#[path = "physics_spin.rs"]
mod spin;
pub(crate) fn owned_compound_patch(a:&geometry::PosedPrimitive,b:&geometry::PosedPrimitive,
    first:Option<&geometry::FixedGeometry>,second:Option<&geometry::FixedGeometry>)
    ->Option<([f64;3],f64,[f64;3],f64)> {
    let (face,depth)=match (first,second) {
        (Some(left),Some(right))=>spin::mesh_pair_contact(a,left,&right.at_pose(b))?,
        (Some(mesh),None)=>spin::moving_mesh_contact(a,mesh,b)?,
        (None,Some(mesh))=>{
            let (mut face,depth)=spin::moving_mesh_contact(b,mesh,a)?;
            face.normal=scale3(face.normal,-1.);
            (face,depth)
        }
        _=>return None,
    };
    Some((face.normal,face.area,face.point,depth))
}

pub(crate) fn owned_mesh_pair_support(a:&geometry::PosedPrimitive,source:&geometry::FixedGeometry,
    target:&geometry::FixedGeometry)->Option<([f64;3],f64,[f64;3])> {
    let (face,depth)=spin::mesh_pair_contact(a,source,target)?;
    (depth<=0.05 && face.area>0.).then_some((face.normal,face.area,face.point))
}

pub(crate) fn owned_mesh_support_patch(a:&geometry::PosedPrimitive,b:&geometry::FixedGeometry)
    -> Option<([f64;3],f64,[f64;3])> {
    let (face,depth)=spin::owned_mesh_contact(a,b)?;
    (depth<=0.05 && face.area>0.).then_some((face.normal,face.area,face.point))
}

pub(crate) fn owned_support_patch(a:&geometry::PosedPrimitive,b:&geometry::PosedPrimitive)
    -> Option<([f64;3],f64,[f64;3])> {
    let (face,depth) = round::member_contact(a,b,[0.;3])?;
    (depth<=0.05 && face.area>0.).then_some((face.normal,face.area,face.point))
}

pub(crate) fn owned_overlap(a:&geometry::PosedPrimitive,b:&geometry::PosedPrimitive)
    -> Option<([f64;3],f64)> {
    let (face,depth) = round::member_contact(a,b,[0.;3])?;
    Some((face.normal,depth))
}

pub(crate) use geometry::assembly_inertia::unit_primitive;
pub(crate) fn inverse_wedge_tensor(tensor:[[f64;3];3],mass:f64) -> Result<[[f64;3];3],&'static str> {
    let mut inverse = [[0.;3];3];
    for (i,row) in inverse.iter_mut().enumerate() {
        let mut axis = [0.;3];
        axis[i] = mass.recip();
        *row = geometry::assembly_inertia::solve(tensor,axis).map_err(|_|"invalid_wedge_inertia")?;
    }
    Ok(inverse)
}
pub(crate) use spin::{owned_pair_hit,owned_pair_impulse,PairImpulse};
pub(crate) use spin::character_sensor_flips;
pub(crate) use spin::{translation_flips,mesh_sensor_overlap,owned_arc_flips};
pub(crate) use spin::{owned_box_flight, owned_box_impact, owned_sensor_crosses, owned_sensor_separates,owned_sensor_overlap};
#[path = "physics_box.rs"]
mod box_contact;
#[path = "physics_poly.rs"]
mod poly;
pub(in crate::rust_host) use poly::visit_faces as visit_poly_faces;
pub(in crate::rust_host) use poly::disc_patch;
#[path = "physics_drum.rs"]
mod drum;
#[path = "physics_compound.rs"]
mod compound;
use contact_blocks::{ContactBlocks, RUN};
#[path = "physics_passive.rs"]
mod physics_passive;
use physics_passive::{PassiveIndex, Passives};

#[path = "physics_pose.rs"]
mod physics_pose;
#[path = "physics_walk.rs"]
mod physics_walk;
#[path = "physics_velocity.rs"]
mod velocity;
pub(crate) use velocity::OwnedLinear;
#[path = "physics_buoyancy_sensor.rs"]
mod buoyancy_sensor;
#[path = "physics_part_sensor.rs"]
mod part_sensor;
#[path = "physics_controller.rs"]
mod controller;
#[path = "physics_water.rs"]
mod physics_water;
#[path = "physics_air.rs"]
mod air;
pub(crate) use air::Air as OwnedAir;

const DEFAULT_GRAVITY: f64 = 196.2;
const DEFAULT_WALK_SPEED: f64 = 16.0;
const DEFAULT_JUMP_POWER: f64 = 50.0;
const DEFAULT_JUMP_HEIGHT: f64 = 7.2;
const MOVE_TO_ARRIVAL_RADIUS: f64 = 1.5;
const MOVE_TO_TIMEOUT_SECONDS: f64 = 8.0;
const MAX_AUTO_DT: f64 = 0.25;
const MAX_SUBSTEP_DT: f64 = 1.0 / 60.0;
// Manual calls run synchronously. Bound both duration and aggregate work
// without silently discarding time or enlarging the integrator's timestep.
const MAX_EXPLICIT_SUBSTEPS: usize = 60 * 60;
const MAX_SIMULATED_ASSEMBLIES: usize = 512;
const MAX_EXPLICIT_PARTS: usize = 4096;
const MAX_EXPLICIT_BODY_STEPS: usize = MAX_SIMULATED_ASSEMBLIES * 120;
const MAX_EXPLICIT_PAIR_WORK: usize = MAX_EXPLICIT_BODY_STEPS * MAX_SIMULATED_ASSEMBLIES;

fn substep_count(dt: f64) -> usize {
    ((dt / MAX_SUBSTEP_DT).ceil() as usize).max(1)
}

// Preserve the old worst-case 512-body, quarter-second pair budget.
// Ordinary frames need fewer passes and can fit more bodies.
fn automatic_capacity(dt: f64) -> usize {
    let work = MAX_SIMULATED_ASSEMBLIES.pow(2) * substep_count(MAX_AUTO_DT);
    (work / substep_count(dt)).isqrt()
}
// Sparse terrain generates additional geometry. Existing map parts must never
// consume that budget or lose collisions because of their creation order.
const MAX_TERRAIN_CELLS: usize = 8_192;
const MAX_ACTIVE_TOUCHES: usize = 4_096;
const MAX_LINEAR_SPEED: f64 = 16_384.0;
const MAX_ANGULAR_SPEED: f64 = 1_024.0;
const TOUCH_MARGIN: f64 = 2.0e-3;
const DEFAULT_FALLEN_PARTS_DESTROY_HEIGHT: f64 = -500.0;
const BOUNCE_VELOCITY_THRESHOLD: f64 = 1.0;

// Classify contacts by the predicted separating speed. A tangential
// velocity can switch the cast algorithm but must not change this cutoff.
#[inline]
pub(crate) fn contact_restitution(approach: f64, elasticity: f64) -> f64 {
    if approach * elasticity > BOUNCE_VELOCITY_THRESHOLD { elasticity } else { 0. }
}
const IDENTITY_ROT: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

const MOVER_CLASSES: &[&str] = &[
    "BodyVelocity",
    "BodyPosition",
    "BodyGyro",
    "BodyForce",
    "BodyThrust",
    "BodyAngularVelocity",
    "LinearVelocity",
    "VectorForce",
    "AlignPosition",
    "AlignOrientation",
    "AngularVelocity",
    "Torque",
];

const MECHANICAL_CONSTRAINT_CLASSES: &[&str] = &[
    "Rotate",
    "RotateP",
    "RotateV",
    "AnimationConstraint",
    "CylindricalConstraint",
    "UniversalConstraint",
    "TorsionSpringConstraint",
    "Plane",
    "PlaneConstraint",
    "BallSocketConstraint",
    "LineForce",
    "SpringConstraint",
    "RopeConstraint",
    "RodConstraint",
    "HingeConstraint",
    "PrismaticConstraint",
];

#[derive(Clone)]
struct LocalPhysicsRef(Rc<RefCell<LocalPhysicsState>>);

#[derive(Clone, Debug)]
struct MoveToGoal {
    sequence: u64,
    point: [f64; 3],
    part_id: Option<String>,
    elapsed: f64,
}

#[derive(Clone, Debug, Default)]
struct HumanoidController {
    move_to: Option<MoveToGoal>,
    // The public walking observation is horizontal. Preserve pitch only
    // in the local controller, for the duration of this Move command.
    swim_y: f64,
    pending_state: Option<i32>,
    grounded: bool,
    initialized: bool,
    sliding: bool,
    grip: Option<[f64; 2]>,
    // Velocity at the most recent point of support, retained in flight.
    floor_velocity: [f64; 3],
    loose_turn: physics_walk::Turn,
    floor_world: Option<Arc<str>>,
    loose_support: Option<Arc<str>>,
    sampled_floor: bool,
    // Compare at published CFrame precision, not solver precision.
    sample_position: [f32; 3],
    sample_clearance: f32,
    sample_slope_cos: f32,
    fixed_support: Option<Arc<str>>,
    support_cursor: (u64, u64),
    last_speed: f64,
}

#[derive(Default)]
struct LocalPhysicsState {
    positions: HashMap<String, position::Record>,
    loads: HashMap<Arc<str>, loads::Reading>,
    workspace_time: f64,
    full_gravity_enabled: bool,
    world_uid: u64,
    initial_scan_done: bool,
    // Active commands may belong to a paused preview or anchored body.
    // Preserve them for a later reparent/unanchor without ticking the map.
    paused_activity: bool,
    idle_sequence: u64,
    idle_topology_revision: u64,
    idle_header_epoch: u64,
    idle_record_epoch: u64,
    idle_node_count: usize,
    // A slack joint may engage at a later sample if the frame length changes.
    idle_support_dt: Option<f64>,
    last_mutations_stamp: (usize, usize),
    last_intent_sequence: u64,
    active_roots: ActiveRoots,
    auto_cursor: usize,
    auto_throttle: Option<f64>,
    // The last support of a sleeping body. CanTouch is independent of
    // collision, so this cannot be inferred from active_touches.
    sleeping: HashMap<String, SleepingBody>,
    sleeping_groups: compound::SleepingGroups,
    sleep_cursor: Option<(u64, u64)>,
    sleep_rules: geometry::GroupRules,
    sleep_destroy_height: Option<f64>,
    sleep_exclusions: ExclusionPairs,
    water: physics_water::Watch,
    wind: air::Watch,
    #[cfg(test)]
    runs: u64,
    active_humanoids: HashMap<String, HumanoidController>,
    local_owned_humanoids: HashSet<String>,
    // A preview WorldModel has its own simulation clock. Stepping it cannot
    // end the Workspace's contacts, or keep the automatic simulation awake.
    active_touches: HashMap<String, ContactSample>,
    /// The last world root scan (see `WorkspaceScan`).
    scan: Option<Rc<WorkspaceScan>>,
    /// Geometry sampled once per step, shared across unchanged frames.
    scene: Option<Rc<Scene>>,
    parts_cursor: Option<(u64, u64)>,
    material_stamp: (u64, bool, bool),
    /// Keep just one copy of each material and custom surface setting.
    surfaces: SurfaceTable,
}

struct SleepingBody {
    support: Box<str>,
    other_supports: Option<Rc<[Arc<str>]>>,
    // Retain the sampled clearance alongside the ID without increasing
    // the size of the sleep record for ordinary parts.
    humanoid: Option<(Box<str>, f32)>,
    bounds: Aabb3,
}

/// Interned `SurfaceProps`, exact (compared bit for bit).
#[derive(Default)]
struct SurfaceTable {
    // An outer step must keep its surface ids valid across a reentrant step
    // from a state-change callback. Clone rows only if the table changes.
    rows: Rc<Vec<SurfaceProps>>,
    index: HashMap<[u64; 6], u32, foldhash::fast::RandomState>,
}

impl SurfaceTable {
    fn intern(&mut self, surface: SurfaceProps) -> Option<SurfaceId> {
        let key = [
            surface.density.to_bits(),
            surface.friction.to_bits(),
            surface.elasticity.to_bits(),
            surface.friction_weight.to_bits(),
            surface.elasticity_weight.to_bits(),
            u64::from(surface.customized),
        ];
        if let Some(&id) = self.index.get(&key) {
            return Some(SurfaceId(id));
        }
        let id = u32::try_from(self.rows.len()).ok()?;
        Rc::make_mut(&mut self.rows).push(surface);
        self.index.insert(key, id);
        Some(SurfaceId(id))
    }
    fn clear(&mut self) {
        if let Some(rows) = Rc::get_mut(&mut self.rows) {
            rows.clear();
        } else {
            self.rows = Rc::default();
        }
        self.index.clear();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct SurfaceId(u32);

/// The slot vector is parallel to WorkspaceScan::parts. Keep the hot sweep
/// data contiguous and in scene order; static sensors use the same bounds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PartSlot {
    Omitted,
    Dynamic(u32),
    Fixed(u32),
    // Terrain edits and extremely large unindexable slots resample safely.
    Resample,
}

// A single word per part, including omitted decorations. The two largest
// values are reserved. Never truncate an index into a different slot.
#[derive(Clone, Copy)]
struct SlotIndex(u32);

impl From<PartSlot> for SlotIndex {
    fn from(slot: PartSlot) -> Self {
        Self(match slot {
            PartSlot::Omitted => u32::MAX,
            PartSlot::Fixed(i) if i < u32::MAX / 2 => i * 2,
            PartSlot::Dynamic(i) if i < u32::MAX / 2 => i * 2 + 1,
            _ => u32::MAX - 1,
        })
    }
}

impl SlotIndex {
    fn unpack(self) -> PartSlot {
        match self.0 {
            u32::MAX => PartSlot::Omitted,
            i if i == u32::MAX - 1 => PartSlot::Resample,
            i if i & 1 == 0 => PartSlot::Fixed(i / 2),
            i => PartSlot::Dynamic(i / 2),
        }
    }
}

#[derive(Default, Clone)]
struct Scene {
    meshes: RefCell<precise::MeshCache>,
    // Sorted scan indices of unanchored members held by a rigid anchor.
    pinned: Vec<usize>,
    topology: Cell<(u64, usize)>,
    slots: Vec<SlotIndex>,
    fixed: Vec<StaticCollider>,
    // One conservative bound per consecutive run of static parts. Scanning
    // runs in order preserves tie-breaking and the original floor indices.
    blocks: Vec<Aabb3>,
    // One sparse mask per block with non-blocking sensors, instead of
    // one full index for each sensor. Update only the affected block.
    triggers: Vec<(u32, u32)>,
    dynamic: Vec<DynamicPart>,
    // Rows allocated only on the first passive touch read. Invalidating a
    // part keeps its row, so alternate activation can't grow the table.
    passive_bounds: RefCell<Rc<PassiveIndex>>,
    sparse: Vec<Arc<str>>,
    terrain_slots: Vec<(Arc<str>, u8, ColliderSurface)>,
}

const FIXED_BLOCK: usize = 32;

impl Scene {
    fn moving_part(&self, set: &RootSet, id: &str) -> Option<&DynamicPart> {
        self.moving_slot(*set.get(id)?)
    }

    fn moving_slot(&self, index: usize) -> Option<&DynamicPart> {
        let PartSlot::Dynamic(i) = self.slots.get(index)?.unpack() else {
            return None;
        };
        self.dynamic.get(i as usize)
    }

    fn trigger(&mut self, i: usize, active: bool) {
        const _: () = assert!(FIXED_BLOCK == u32::BITS as usize);
        let key = (i / FIXED_BLOCK) as u32;
        let bit = 1_u32 << (i % FIXED_BLOCK);
        match self.triggers.binary_search_by_key(&key, |&(block, _)| block) {
            Ok(slot) => {
                let mask = &mut self.triggers[slot].1;
                if active {
                    *mask |= bit;
                } else {
                    *mask &= !bit;
                    if *mask == 0 {
                        self.triggers.remove(slot);
                    }
                }
            }
            Err(slot) if active => self.triggers.insert(slot, (key, bit)),
            _ => {}
        }
    }

    fn visit_triggers(&self, area: Aabb3, mut visit: impl FnMut(&StaticCollider)) {
        for &(block, mut bits) in &self.triggers {
            let block = block as usize;
            if !self.blocks.is_empty() && !self.blocks[block].overlaps(&area, TOUCH_MARGIN) {
                continue;
            }
            while bits != 0 {
                let offset = bits.trailing_zeros() as usize;
                visit(&self.fixed[block * FIXED_BLOCK + offset]);
                bits &= bits - 1;
            }
        }
    }

    fn block_bounds(group: &[StaticCollider]) -> Aabb3 {
        let mut bounds = group[0].bounds;
        for col in &group[1..] {
            for i in 0..3 {
                bounds.min[i] = bounds.min[i].min(col.bounds.min[i]);
                bounds.max[i] = bounds.max[i].max(col.bounds.max[i]);
            }
        }
        bounds
    }

    fn nearby(&self, area: Aabb3) -> impl Iterator<Item = (usize, &StaticCollider)> {
        self.fixed.chunks(FIXED_BLOCK).enumerate()
            .filter(move |(i, _)| self.blocks.is_empty() || self.blocks[*i].overlaps(&area, TOUCH_MARGIN))
            .flat_map(|(i, group)| (i * FIXED_BLOCK..).zip(group))
    }
}

fn fixed_part(
    ctx: &world::WorldRef, scan: &WorkspaceScan, id: &Arc<str>, surfaces: &mut SurfaceTable,
) -> Option<StaticCollider> {
    let can_touch = read_bool(ctx, id, "CanTouch") != Some(false);
    let can_collide = read_bool(ctx, id, "CanCollide") == Some(true);
    if !can_collide && !can_touch {
        return None;
    }
    let (pos, rot) = read_part_frame(ctx, id)?;
    let half = scale3(read_part_size(ctx, id)?, 0.5);
    let bounds = Aabb3::from_center_extents(pos, world_extents(&rot, half));
    let shape = precise::kind(ctx, id, &rot);
    let surface = if can_collide { surfaces.intern(read_surface_props(ctx, id)) } else { None }
        .map(ColliderSurface::Part).unwrap_or(ColliderSurface::Default);
    let character_ancestor = scan.character_ancestor(ctx, id);
    Some(StaticCollider { id: id.clone(), character_ancestor, bounds, surface, can_touch, can_collide, shape })
}

/// Keep only lazy property reads here. Positions for stepped assemblies
/// always come from the solver; passive sensors use the last unchanged pose.
#[derive(Clone, Default)]
struct DynamicPart {
    index: usize,
    velocity: Cell<Option<bool>>,
    aliases: Cell<u8>, // mask + 1; zero until first motion publication
    contact: Cell<u8>, // low nibble: flags. high nibble: primitive kind + 1
    touch: Cell<Option<bool>>,
    touch_row: Cell<u32>, // 1-based, zero until a bound is needed
    // Zero denotes a cold entry. A computed mass is always finite and positive.
    mass: Cell<f64>,
}

impl DynamicPart {
    const SOLID: u8 = 1;
    const TOUCH: u8 = 2;
    const KNOWN: u8 = 4;
    const DEFAULT_SURFACE: u8 = 8;

    /// Part edits invalidate contact alongside mass. Motion alone changes
    /// orientation, never the local primitive kind, so keep its cold lookup
    /// out of the per-frame path. A callback can invalidate the sample.
    fn shape(ctx: &world::WorldRef, id: &str, cache: Option<&Self>) -> u8 {
        let bits = cache.map_or(0, |p| p.contact.get());
        if bits >= 16 {
            return (bits >> 4) - 1;
        }
        let shape = geometry::simulation_shape(&ctx.borrow(), id);
        if let Some(p) = cache {
            debug_assert!(shape < 15);
            p.contact.set(bits | ((shape + 1) << 4));
        }
        shape
    }

    fn contact_flags(ctx: &world::WorldRef, id: &str, cache: Option<&Self>) -> (bool, bool) {
        let bits = cache.map_or(0, |p| p.contact.get());
        if bits & Self::KNOWN != 0 {
            return (bits & Self::SOLID != 0, bits & Self::TOUCH != 0);
        }
        let solid = read_bool(ctx, id, "CanCollide") != Some(false);
        let touch = read_bool(ctx, id, "CanTouch") != Some(false);
        if let Some(p) = cache {
            p.contact.set(bits | Self::KNOWN | u8::from(solid) | (u8::from(touch) << 1));
        }
        (solid, touch)
    }

    fn surface(ctx: &world::WorldRef, id: &str, cache: Option<&Self>) -> SurfaceProps {
        if cache.is_some_and(|p| p.contact.get() & Self::DEFAULT_SURFACE != 0) {
            return SurfaceProps::default();
        }
        let surface = read_surface_props(ctx, id);
        if let Some(p) = cache.filter(|_| !surface.customized) {
            p.contact.set(p.contact.get() | Self::DEFAULT_SURFACE);
        }
        surface
    }

    fn invalidate_motion(&self) {
        self.velocity.set(None);
        self.touch.set(None);
    }

    fn moving(&self, ctx: &world::WorldRef, id: &str) -> bool {
        self.velocity.get().unwrap_or_else(|| {
            let active = part_has_active_local_velocity(ctx, id);
            self.velocity.set(Some(active));
            active
        })
    }

    fn refresh_touch_bounds(&self, ctx: &world::WorldRef, id: &str, rows: &mut Vec<Aabb3>) -> bool {
        let row = self.touch_row.get() as usize;
        let bounds = (read_bool(ctx, id, "CanTouch") != Some(false))
            .then(|| part_world_aabb(ctx, id))
            .flatten();
        let Some(bounds) = bounds else {
            self.touch.set(Some(false));
            return false;
        };
        if row == 0 {
            // Each world is bounded far below u32::MAX nodes.
            let next = u32::try_from(rows.len() + 1).expect("one sensor row per part");
            self.touch_row.set(next);
            rows.push(bounds);
        } else {
            rows[row - 1] = bounds;
        }
        self.touch.set(Some(true));
        true
    }
}

fn pinned_members(ctx: &world::WorldRef, scan: &WorkspaceScan) -> Vec<usize> {
    let mut pinned = Vec::new();
    let Ok(graph) = joint_graph::Graph::build(ctx, joint_graph::Scope::Rigid) else {
        return pinned;
    };
    let mut covered = HashSet::<&str, foldhash::fast::RandomState>::default();
    for id in graph.incident.keys() {
        if !scan.set.contains_key(id.as_str()) || covered.contains(id.as_str())
            || read_bool(ctx, id, "Anchored") != Some(true) {
            continue;
        }
        if let Ok(parts) = graph.connected_ids(id, &mut covered) {
            for part in parts {
                if let Some(&index) = scan.set.get(part) {
                    if index < scan.parts.len() && read_bool(ctx, part, "Anchored") == Some(false) {
                        pinned.push(index);
                    }
                }
            }
        }
    }
    pinned.sort_unstable();
    pinned
}

fn build_scene(ctx: &world::WorldRef, scan: &WorkspaceScan, surfaces: &mut SurfaceTable,
    pinned: Vec<usize>, topology: (u64, usize)) -> Scene {
    surfaces.clear();
    let mut scene = Scene::default();
    scene.topology.set(topology);
    let mut held = pinned.iter().copied().peekable();
    scene.slots.reserve_exact(scan.parts.len());
    // Workspace.Terrain may be synthesized outside receipt order, so
    // collect its slots even when it is absent from scan.parts.
    for tid in ctx.borrow().nodes.class_ids("Terrain") {
        let id: Arc<str> = tid.into();
        geometry::terrain_materials::contact_slots(ctx, &id, |slot, code, physical| {
            let surface = physical.as_ref().and_then(decode_surface_props)
                .and_then(|props| surfaces.intern(props))
                .map(|row| ColliderSurface::Slot(code as u16, row))
                .unwrap_or(ColliderSurface::Terrain(code));
            scene.terrain_slots.push((id.clone(), slot, surface));
        });
    }
    let mut terrain = scan.terrain.iter().copied().peekable();
    for (index, id) in scan.parts.iter().enumerate() {
        let slot = if terrain.next_if_eq(&index).is_some() {
            let can_collide = read_bool(ctx, id, "CanCollide") != Some(false);
            let can_touch = read_bool(ctx, id, "CanTouch") != Some(false);
            if can_collide || can_touch {
                if geometry::terrain_has_sparse_voxels(ctx, id)
                    || geometry::terrain_voxels::water::present(ctx, id) {
                    scene.sparse.push(id.clone());
                }
                let grid = geometry::terrain_snapshot_boxes(ctx,id,MAX_TERRAIN_CELLS,|min,max,mat| {
                    let surface = terrain_surface(&scene.terrain_slots, id, mat, 0);
                    if !can_collide {
                        scene.trigger(scene.fixed.len(), true);
                    }
                    scene.fixed.push(StaticCollider::voxel(id, Aabb3 { min, max }, surface, can_touch, can_collide));
                });
                if !grid && can_collide {
                    if let Some(bounds) = read_terrain_bounds(ctx, id) {
                        scene.fixed.push(StaticCollider::terrain(id, bounds));
                    }
                }
            }
            PartSlot::Resample
        } else {
            let anchored = if held.next_if_eq(&index).is_some() { Some(true) }
                else { read_bool(ctx, id, "Anchored") };
            match anchored {
                Some(false) => {
                    let slot = u32::try_from(scene.dynamic.len())
                        .map(PartSlot::Dynamic).unwrap_or(PartSlot::Resample);
                    scene.dynamic.push(DynamicPart { index, ..Default::default() });
                    slot
                }
                Some(true) => if let Some(part) = fixed_part(ctx, scan, id, surfaces) {
                    let slot = u32::try_from(scene.fixed.len())
                        .map(PartSlot::Fixed).unwrap_or(PartSlot::Resample);
                    if !part.can_collide {
                        scene.trigger(scene.fixed.len(), true);
                    }
                    scene.fixed.push(part);
                    slot
                } else { PartSlot::Omitted },
                None => PartSlot::Omitted,
            }
        };
        scene.slots.push(slot.into());
    }
    scene.fixed.shrink_to_fit();
    if scene.fixed.len() > FIXED_BLOCK {
        scene.blocks = scene.fixed.chunks(FIXED_BLOCK).map(Scene::block_bounds).collect();
    }
    scene.dynamic.shrink_to_fit();
    scene.pinned = pinned;
    scene
}

fn sample_scene(ctx: &world::WorldRef, scan: &WorkspaceScan, st: &mut LocalPhysicsState) -> Rc<Scene> {
    let w = ctx.borrow();
    // A whole MaterialVariant subtree can be reparented without any edits
    // to its members. Initial replication can also enable material defaults.
    let stamp = (w.nodes.header_epoch(), w.snapshot["initial_replication_complete"] == true,
        w.nodes.class_count(&["MaterialVariant"]) != 0);
    let mut rebuild = st.scene.is_none() || st.surfaces.rows.len() > 1024 + scan.parts.len();
    let topology = joint_graph::Graph::topology_mark(ctx);
    let mut pinned = None;
    if let Some(scene) = &st.scene {
        if scene.topology.get() != topology {
            let current = pinned_members(ctx, scan);
            rebuild |= scene.pinned != current;
            scene.topology.set(topology);
            pinned = Some(current);
        }
    }
    if !rebuild {
        let scene = st.scene.as_mut().unwrap();
        let mut material_changed = stamp != st.material_stamp;
        let known = st.parts_cursor.is_some_and(|cursor| w.nodes.physics_changes_with_pose_since(cursor, |id, _| {
            if rebuild { return; }
            let Some(&index) = scan.set.get(id) else {
                rebuild |= w.nodes.class_name(id) == Some("Terrain");
                material_changed |= matches!(
                    w.nodes.class_name(id), Some("MaterialService" | "MaterialVariant") | None
                );
                return;
            };
            let Some(&slot) = scene.slots.get(index) else { return };
            let anchored = if scene.pinned.binary_search(&index).is_ok() { Some(true) }
                else { read_bool(ctx, id, "Anchored") };
            match (slot.unpack(), anchored) {
                // A moving decoration is still absent from both sweeps.
                // Sample its new bounds only when it starts participating.
                (PartSlot::Omitted, Some(true))
                    if read_bool(ctx, id, "CanCollide") != Some(true)
                        && read_bool(ctx, id, "CanTouch") == Some(false) => {}
                (PartSlot::Dynamic(i), Some(false)) => {
                    let i = i as usize;
                    scene.dynamic[i].invalidate_motion();
                    scene.dynamic[i].aliases.set(0);
                    scene.dynamic[i].contact.set(0);
                    scene.dynamic[i].mass.set(0.);
                }
                (PartSlot::Fixed(i), Some(true)) => {
                    let i = i as usize;
                    scene.meshes.borrow_mut().forget(id);
                    if let Some(part) = fixed_part(ctx, scan, &scan.parts[index], &mut st.surfaces) {
                        let scene = Rc::make_mut(scene);
                        if part.can_collide != scene.fixed[i].can_collide {
                            scene.trigger(i, !part.can_collide);
                        }
                        scene.fixed[i] = part;
                        if !scene.blocks.is_empty() {
                            let block = i / FIXED_BLOCK;
                            let start = block * FIXED_BLOCK;
                            let end = (start + FIXED_BLOCK).min(scene.fixed.len());
                            scene.blocks[block] = Scene::block_bounds(&scene.fixed[start..end]);
                        }
                    } else {
                        rebuild = true;
                    }
                }
                _ => rebuild = true,
            }
        }));
        rebuild |= !known;
        if !rebuild && material_changed {
            for part in &scene.dynamic {
                part.mass.set(0.);
                part.contact.set(part.contact.get() & !DynamicPart::DEFAULT_SURFACE);
            }
            // A catalog edit can change an anchored surface without
            // changing the part itself.
            rebuild = stamp.2 || st.material_stamp.2;
        }
    }
    if rebuild {
        let pinned = pinned.unwrap_or_else(|| pinned_members(ctx, scan));
        st.scene = Some(Rc::new(build_scene(ctx, scan, &mut st.surfaces, pinned, topology)));
    }
    st.parts_cursor = Some(w.nodes.sync_cursor());
    st.material_stamp = stamp;
    st.scene.as_ref().unwrap().clone()
}

/// Frames that ran the local simulation, and world root scans they made, for this
/// process (diagnostics: the session's end report).
pub(crate) static LOCAL_SIMULATION_RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) static LOCAL_SIMULATION_SCANS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Map a part to its scan slot. Models are valid ancestor ids but have
/// no slot and use usize::MAX. Other descendants need no entry.
type RootSet = HashMap<Arc<str>, usize, foldhash::fast::RandomState>;
type ActiveRoots = HashSet<String, foldhash::fast::RandomState>;

// A scan-local id, never persisted across hierarchy changes.
type CharacterId = std::num::NonZeroU32;

/// Keep only the records the solver visits, in receipt order within each pass.
/// Physics membership and class information follow the header journal.
/// The endpoint set shares part ids and includes the model ids used to exclude
/// a character's own colliders. Folders and arbitrary values need no entry.
struct WorkspaceScan {
    root: Box<str>,
    world_uid: u64,
    order_epoch: u64,
    stamp: std::cell::Cell<(usize, u64, world::HeaderMark)>,
    // Parents of physics records, including those outside this root. Moving
    // a folder can bring a whole subtree in without changing any part header.
    ancestors: HashSet<Arc<str>, foldhash::fast::RandomState>,
    watch_complete: bool,
    humanoids: Vec<Arc<str>>,
    characters: HashMap<Arc<str>, CharacterId, foldhash::fast::RandomState>,
    controls: Vec<(Arc<str>, &'static str)>,
    parts: Vec<Arc<str>>,
    // Most maps have zero or one Terrain. Avoid a padded flag on every part.
    terrain: Vec<usize>,
    set: RootSet,
}

impl WorkspaceScan {
    fn character_ancestor(&self, ctx: &world::WorldRef, id: &str) -> Option<CharacterId> {
        if self.characters.is_empty() {
            return None;
        }
        let w = ctx.borrow();
        let mut cur = w.nodes.live_parent_str(id)?;
        for _ in 0..w.nodes.len() {
            if cur == self.root.as_ref() {
                break;
            }
            if let Some(&key) = self.characters.get(cur.as_ref()) {
                return Some(key);
            }
            cur = w.nodes.live_parent_str(&cur)?;
        }
        None
    }

    fn current(&self, w: &world::World) -> bool {
        if self.world_uid != w.uid || self.order_epoch != w.order_epoch {
            return false;
        }
        let (len, epoch, mark) = self.stamp.get();
        let now = w.nodes.header_epoch();
        if epoch == now {
            return len == w.order_len();
        }
        if !self.watch_complete || w.order_len() < len {
            return false;
        }
        let changed = w.nodes.header_changes_since(mark, |id| {
            id == self.root.as_ref() || self.ancestors.contains(id)
                || self.set.contains_key(id)
                || w.nodes.class_name(id).is_none_or(|class| !matches!(scan_role(class), ScanRole::Skip))
                || self.humanoids.iter().any(|old| old.as_ref() == id)
                || self.controls.iter().any(|(old, _)| old.as_ref() == id)
        });
        if changed != Some(false) {
            return false;
        }
        self.stamp.set((w.order_len(), now, w.nodes.header_mark()));
        true
    }
}

#[derive(Clone, Copy)]
enum ScanRole {
    Part,
    Terrain,
    Humanoid,
    Model,
    Control(&'static str),
    Skip,
}

// Index both concrete classes, but use the inherited solver for both
// workspace scans and the separate idle constraint wake pass.
fn solver_class(class: &str) -> &str {
    if class == "Plane" { "PlaneConstraint" } else { class }
}

fn scan_role(class: &str) -> ScanRole {
    match class {
        "Humanoid" => ScanRole::Humanoid,
        "ControllerManager" => ScanRole::Control("ControllerManager"),
        "Terrain" => ScanRole::Terrain,
        "Model" => ScanRole::Model,
        "NoCollisionConstraint" => ScanRole::Control("NoCollisionConstraint"),
        _ if world::class_is_a_pub(class, "BasePart") => ScanRole::Part,
        _ => MOVER_CLASSES.iter().chain(MECHANICAL_CONSTRAINT_CLASSES)
            .find(|&&name| name == class).copied().map_or(ScanRole::Skip, |name| ScanRole::Control(solver_class(name))),
    }
}

/// (`LOCAL_SIMULATION_RUNS`, `LOCAL_SIMULATION_SCANS`).
pub(crate) fn simulation_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (LOCAL_SIMULATION_RUNS.load(Relaxed), LOCAL_SIMULATION_SCANS.load(Relaxed))
}

fn workspace_scan(
    ctx: &world::WorldRef,
    state_rc: &Rc<RefCell<LocalPhysicsState>>,
    world_root_id: &str,
) -> Rc<WorkspaceScan> {
    let w = ctx.borrow();
    if let Some(scan) = state_rc.borrow().scan.as_ref().filter(|scan| {
        scan.root.as_ref() == world_root_id && scan.current(&w)
    }) {
        return scan.clone();
    }
    let mut scan = WorkspaceScan {
        root: world_root_id.into(),
        world_uid: w.uid,
        order_epoch: w.order_epoch,
        stamp: std::cell::Cell::new((w.order_len(), w.nodes.header_epoch(), w.nodes.header_mark())),
        ancestors: HashSet::default(),
        watch_complete: true,
        humanoids: Vec::new(),
        characters: HashMap::default(),
        controls: Vec::new(),
        parts: Vec::new(),
        terrain: Vec::new(),
        set: RootSet::default(),
    };
    collect_world_root_descendants(ctx, world_root_id, &mut scan);
    // Lazily created Workspace.Terrain can be absent from receipt order.
    // Index it as a static endpoint just like a received Terrain.
    for id in w.nodes.class_ids("Terrain") {
        if !scan.set.contains_key(id.as_str())
            && w.nodes.live_parent_str(&id).as_deref() == Some(world_root_id)
        {
            let id: Arc<str> = id.into();
            scan.terrain.push(scan.parts.len());
            scan.set.insert(id.clone(), scan.parts.len());
            scan.parts.push(id);
        }
    }
    scan.parts.shrink_to_fit();
    for id in &scan.humanoids {
        let Some(model) = w.nodes.live_parent_str(id) else { continue };
        let Some((key, &usize::MAX)) = scan.set.get_key_value(model.as_ref()) else { continue };
        if let Some(index) = u32::try_from(scan.characters.len() + 1).ok().and_then(CharacterId::new) {
            scan.characters.entry(key.clone()).or_insert(index);
        }
    }
    LOCAL_SIMULATION_SCANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let scan = Rc::new(scan);
    let mut state = state_rc.borrow_mut();
    state.scan = Some(scan.clone());
    state.scene = None;
    scan
}

impl LocalPhysicsState {
    fn ensure_world(&mut self, ctx: &world::WorldRef) {
        let uid = ctx.borrow().uid;
        if self.world_uid == uid {
            return;
        }
        // The bindings normally did this already. A replacement world can
        // occupy the same Rc, so identify it by uid, not address.
        install_world(ctx);
        self.world_uid = uid;
        self.positions.clear();
        self.loads.clear();
        self.workspace_time = 0.;
        self.initial_scan_done = false;
        self.paused_activity = false;
        self.idle_sequence = u64::MAX;
        self.idle_topology_revision = u64::MAX;
        self.idle_header_epoch = u64::MAX;
        self.idle_record_epoch = u64::MAX;
        self.idle_node_count = usize::MAX;
        self.last_mutations_stamp = (0, 0);
        self.last_intent_sequence = 0;
        self.active_roots.clear();
        self.auto_cursor = 0;
        self.auto_throttle = None;
        self.sleeping.clear();
        self.sleeping_groups = compound::SleepingGroups::default();
        self.water = physics_water::Watch::default();
        self.wind = air::Watch::default();
        self.sleep_cursor = None;
        self.sleep_rules = geometry::GroupRules::default();
        self.sleep_destroy_height = None;
        self.sleep_exclusions.clear();
        self.active_humanoids.clear();
        self.local_owned_humanoids.clear();
        self.active_touches.clear();
        self.scan = None;
        self.scene = None;
        self.parts_cursor = None;
        self.material_stamp = (0, false, false);
        self.surfaces.clear();
    }
}

fn err(msg: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(msg.into())
}

pub(crate) fn install(lua: &Lua) -> mlua::Result<()> {
    buoyancy_sensor::init(lua);
    part_sensor::init(lua);
    let state = Rc::new(RefCell::new(LocalPhysicsState::default()));
    lua.set_app_data(LocalPhysicsRef(state.clone()));
    let globals = lua.globals();

    let set_state = state.clone();
    let set_enabled = lua.create_function(move |lua, value: Value| {
        let Value::Boolean(enabled) = value else {
            return Err(err("setphysicsenabled expects a boolean"));
        };
        if let Some(weak) = lua.app_data_ref::<Weak<RefCell<world::World>>>() {
            if let Some(ctx) = weak.upgrade() {
                drop(weak);
                install_world(&ctx);
            }
        }
        let mut guard = set_state.borrow_mut();
        guard.full_gravity_enabled = enabled;
        if enabled {
            guard.idle_node_count = usize::MAX;
        }
        Ok(())
    })?;
    closures::mark_executor_closure(lua, &set_enabled)?;
    globals.set("setphysicsenabled", set_enabled)?;

    let get_state = state;
    let is_enabled =
        lua.create_function(move |_, ()| Ok(get_state.borrow().full_gravity_enabled))?;
    closures::mark_executor_closure(lua, &is_enabled)?;
    globals.set("isphysicsenabled", is_enabled)?;

    let step_fn = lua.create_function(|lua, args: MultiValue| {
        let ctx = lua
            .app_data_ref::<Weak<RefCell<world::World>>>()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| err("stepphysics requires an installed world"))?;
        install_world(&ctx);
        let root = resolve_default_world_root(&ctx, args.get(1))?;
        step_physics_method(lua, &ctx, &root, args)
    })?;
    closures::mark_executor_closure(lua, &step_fn)?;
    globals.set("stepphysics", step_fn)?;

    Ok(())
}

pub(crate) fn install_world(ctx: &world::WorldRef) {
    if !ctx.borrow().method_names.contains("StepPhysics") {
        world::register_method(ctx, "WorldRoot", "StepPhysics", step_physics_method);
        world::register_method(ctx, "BasePart", "BindToCollisionSummaries", summaries::bind);
        buoyancy_sensor::install(ctx);
        part_sensor::install(ctx);
        controller::install(ctx);
        position::install(ctx);
        loads::install(ctx);
        air::install(ctx);
        world::register_class_keyed_getter(ctx, "CylindricalConstraint", "WorldRotationAxis", cylinder::world_axis);
        for (class, key) in [
            ("RopeConstraint", "CurrentDistance"),
            ("RodConstraint", "CurrentDistance"),
            ("SpringConstraint", "CurrentLength"),
            ("PrismaticConstraint", "CurrentPosition"),
            ("CylindricalConstraint", "CurrentPosition"),
            ("CylindricalConstraint", "CurrentAngle"),
            ("HingeConstraint", "CurrentAngle"),
            ("TorsionSpringConstraint", "CurrentAngle"),
        ] {
            world::register_class_keyed_getter(ctx, class, key, constraint_reading);
        }
    }
}

fn resolve_default_world_root(
    ctx: &world::WorldRef,
    parts_arg: Option<&Value>,
) -> mlua::Result<String> {
    if let Some(Value::Table(tbl)) = parts_arg {
        if let Ok(first) = tbl.raw_get::<Value>(1) {
            if let Some(part_id) =
                world::instance_id(&first).filter(|_| world::instance_belongs_to(&first, ctx))
            {
                if let Ok(Some(root)) = joint_graph::container(ctx, &part_id, false) {
                    return Ok(root);
                }
            }
        }
    }
    let ws = {
        let w = ctx.borrow();
        w.services
            .get("Workspace")
            .cloned()
            .filter(|id| w.nodes.is_live(id))
            .or_else(|| w.nodes.first_live_id_of_class("Workspace"))
            .or_else(|| w.nodes.first_live_id_of_class("WorldModel"))
    };
    ws.ok_or_else(|| err("Workspace is unavailable"))
}

fn step_physics_method(
    lua: &Lua,
    ctx: &world::WorldRef,
    root_id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if !ctx.borrow().nodes.is_live(root_id) || !world::is_a(ctx, root_id, "WorldRoot") {
        return Err(err("StepPhysics requires a live WorldRoot"));
    }
    if args.is_empty() || args.len() > 2 {
        return Err(err(
            "StepPhysics expects deltaTime and an optional parts table",
        ));
    }
    let dt = match &args[0] {
        Value::Integer(n) => *n as f64,
        Value::Number(n) => *n,
        _ => return Err(err("StepPhysics expects a finite non-negative number")),
    };
    if !dt.is_finite() || dt < 0.0 {
        return Err(err("StepPhysics expects a finite non-negative number"));
    }
    let filter_parts: Option<HashSet<String>> = match args.get(1) {
        None | Some(Value::Nil) => None,
        Some(Value::Table(tbl)) => {
            let len = tbl.raw_len();
            if len > MAX_EXPLICIT_PARTS {
                return Err(err("StepPhysics parts table exceeds 4096 entries"));
            }
            let mut ids = HashSet::with_capacity(len);
            for i in 1..=len {
                let item: Value = tbl.raw_get(i)?;
                let id = world::instance_id(&item)
                    .filter(|_| world::instance_belongs_to(&item, ctx))
                    .ok_or_else(|| err("StepPhysics parts must be BaseParts in this world"))?;
                if !ctx.borrow().nodes.is_live(&id)
                    || !world::is_a(ctx, &id, "BasePart")
                    || world::is_a(ctx, &id, "Terrain")
                {
                    continue;
                }
                ids.insert(id);
            }
            Some(ids)
        }
        Some(_) => return Err(err("StepPhysics parts must be a table of BaseParts or nil")),
    };

    if dt == 0.0 {
        return Ok(MultiValue::new());
    }
    let steps = substep_count(dt);
    if steps > MAX_EXPLICIT_SUBSTEPS {
        return Err(err("StepPhysics exceeds the 60 second simulation limit"));
    }
    // Trade the unused substeps of a short request for more bodies, while
    // bounding both integration work and worst-case pair comparisons.
    let limit = MAX_EXPLICIT_PARTS.min(MAX_EXPLICIT_BODY_STEPS / steps)
        .min((MAX_EXPLICIT_PAIR_WORK / steps).isqrt());
    let state_ref = ensure_state(lua);
    if filter_parts.as_ref().map_or_else(|| ctx.borrow().nodes.len(), HashSet::len) > limit {
        // Validate before advancing motors or the workspace clock. Each
        // selected unanchored part can start at most one assembly.
        state_ref.borrow_mut().ensure_world(ctx);
        let scan = workspace_scan(ctx, &state_ref, root_id);
        let count = if scan.parts.len() <= limit {
            scan.parts.len()
        } else {
            // Use the same dynamic index as the solver so rigidly anchored
            // members do not consume the budget in either selection mode.
            let scene = sample_scene(ctx, &scan, &mut state_ref.borrow_mut());
            if let Some(parts) = &filter_parts {
                parts.iter().filter(|id| scene.moving_part(&scan.set, id).is_some())
                    .take(limit + 1).count()
            } else {
                scene.dynamic.len()
            }
        };
        if count > limit {
            return Err(err("StepPhysics exceeds the simulation work limit; use shorter steps or fewer parts"));
        }
    }
    // Capture assembly offsets only after newly joined sockets have aligned.
    if ctx.borrow().nodes.class_count(&["RigidConstraint", "Motor", "Motor6D"]) != 0 {
        crate::rust_host::movement::advance_motors(
            lua, ctx, dt, Some(root_id), filter_parts.as_ref(),
        )?;
        crate::rust_host::movement::flush_joint_poses(lua, ctx)?;
    }
    {
        let mut st = state_ref.borrow_mut();
        prepare_commands(ctx, &mut st);
        st.paused_activity = false;
        if ctx.borrow().nodes.class_name(root_id) == Some("Workspace") {
            // A filtered manual step must not acknowledge a support change
            // for a sleeping assembly that it is not going to integrate.
            refresh_sleepers(ctx, &mut st, root_id);
        }
    }
    run_simulation(
        lua,
        ctx,
        &state_ref,
        root_id,
        dt,
        true,
        filter_parts.as_ref(),
    )?;
    controller::publish(lua, ctx, root_id, true)?;
    Ok(MultiValue::new())
}

/// A rigid split can release a stationary local body without a velocity
/// write. Schedule it directly, without emitting a synthetic movement intent.
pub(crate) fn wake_released(lua: &Lua, ctx: &world::WorldRef, root: &str) {
    let Some(state) = lua.app_data_ref::<LocalPhysicsRef>() else { return };
    let Ok(mut st) = state.0.try_borrow_mut() else { return };
    st.ensure_world(ctx);
    st.active_roots.insert(root.to_owned());
    st.paused_activity = false;
}

pub(crate) fn position_goal_changed(lua: &Lua, ctx: &world::WorldRef, id: &str) {
    if let Some(state) = lua.app_data_ref::<LocalPhysicsRef>() {
        let mut st = state.0.borrow_mut();
        if st.world_uid == ctx.borrow().uid {
            if let Some(record) = st.positions.get_mut(id) {
                record.goal = None;
            }
        }
    }
}

fn ensure_state(lua: &Lua) -> Rc<RefCell<LocalPhysicsState>> {
    if let Some(existing) = lua.app_data_ref::<LocalPhysicsRef>() {
        return existing.0.clone();
    }
    let created = Rc::new(RefCell::new(LocalPhysicsState::default()));
    lua.set_app_data(LocalPhysicsRef(created.clone()));
    created
}

/// A load on a sleeping box needs the boxes underneath it, and losing a
/// support wakes the boxes on top. Never traverse through a shared static
/// floor: this should only wake the stack that was disturbed.
fn include_sleeping_stack(sleeping: &HashMap<String, SleepingBody>, wake: &mut HashSet<String>) {
    if wake.is_empty() || sleeping.len() <= 1 {
        return;
    }
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for (id, body) in sleeping {
        for support in body.supports() {
            if sleeping.contains_key(support) {
                children.entry(support).or_default().push(id);
            }
        }
    }
    if children.is_empty() {
        return;
    }
    let mut pending: Vec<&str> = wake.iter().filter_map(|id| {
        sleeping.get_key_value(id).map(|(key, _)| key.as_str())
    }).collect();
    while let Some(id) = pending.pop() {
        for support in sleeping[id].supports() {
            if sleeping.contains_key(support) && !wake.contains(support) {
                wake.insert(support.to_owned());
                pending.push(support);
            }
        }
        for &child in children.get(id).into_iter().flatten() {
            if wake.insert(child.to_owned()) {
                pending.push(child);
            }
        }
    }
}

impl SleepingBody {
    fn humanoid_id(&self) -> Option<&str> {
        self.humanoid.as_ref().map(|(id, _)| id.as_ref())
    }

    fn supports(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.support.as_ref())
            .chain(self.other_supports.iter().flat_map(|ids| ids.iter().map(AsRef::as_ref)))
    }
}

/// Sleeping bodies don't run the solver just to discover that their floor
/// hasn't changed. The node journal also covers engine writes and removals,
/// which aren't necessarily in the script mutation queue.
/// Returns whether existing contacts need rechecking, including contacts
/// against sensors that don't support a body.
fn refresh_sleepers(ctx: &world::WorldRef, state: &mut LocalPhysicsState, workspace: &str) -> bool {
    let contacts = state.active_touches.contains_key(workspace);
    let rewired = state.active_touches.get(workspace)
        .is_some_and(|sample| sample.topology != joint_graph::Graph::topology_mark(ctx));
    if state.sleeping.is_empty() && !contacts {
        return false;
    }
    let w = ctx.borrow();
    let mut changed: HashSet<Arc<str>, foldhash::fast::RandomState> = HashSet::default();
    let same_hierarchy = state.idle_header_epoch == w.nodes.header_epoch()
        || state.scan.as_ref().is_some_and(|scan| {
            scan.root.as_ref() == workspace && scan.stamp.get().1 == state.idle_header_epoch
                && scan.current(&w)
        });
    let mut workspace_changed = false;
    let mut leg_changed = false;
    let mut constraints_changed = false;
    let mut regions = Vec::new();
    let known = state.sleep_cursor.is_some_and(|cursor| {
        w.nodes.physics_changes_since(cursor, |id, bounds| {
            if let Some(bounds) = bounds {
                if in_world_root(&w, id, workspace) {
                    regions.push(Aabb3::voxel_region(bounds));
                }
                return;
            }
            if id == workspace {
                workspace_changed = true;
                return;
            }
            // Ignore GUI, value and other unrelated writes without copying
            // their ids. An unavailable header might mean a removed floor.
            if !changed.contains(id) {
                match w.nodes.class_name(id) {
                    None => { changed.insert(Arc::from(id)); }
                    Some("NoCollisionConstraint") => constraints_changed = true,
                    Some(class) if matches!(class, "Terrain" | "Humanoid") || world::class_is_a_pub(class, "BasePart") => {
                        leg_changed |= w.nodes.header_name(id).as_deref() == Some("Left Leg");
                        if let Some(id) = w.nodes.shared_id(id) {
                            changed.insert(id);
                        }
                    }
                    _ => {}
                }
            }
        })
    });
    state.sleep_cursor = Some(w.nodes.sync_cursor());
    // A disabled, destroyed or reparented constraint may no longer expose
    // either endpoint. Compare effective pairs, not constraint identities:
    // duplicate rules must not wake a stack until the last one goes away.
    if known && (constraints_changed || !same_hierarchy)
        && (!state.sleep_exclusions.is_empty() || w.nodes.class_count(&["NoCollisionConstraint"]) != 0)
    {
        let mut current = ExclusionPairs::new();
        for id in w.nodes.class_ids_unordered(&["NoCollisionConstraint"]) {
            if in_world_root(&w, &id, workspace) {
                add_exclusion(ctx, &id, &mut current);
            }
        }
        let old = &state.sleep_exclusions;
        for id in old.keys().chain(current.keys().filter(|id| !old.contains_key(*id))) {
            if old.get(id) == current.get(id) || read_bool(ctx,id,"Anchored") != Some(false) {
                continue;
            }
            if let Some(key) = w.nodes.shared_id(id) {
                changed.insert(key);
            }
        }
        state.sleep_exclusions = current;
    }
    // Matrix edits can remove support without touching either part. Only
    // invalidate the sleep graph when the rules themselves changed.
    let known = known && (!workspace_changed ||
        state.sleep_rules == CollisionFilter::read(ctx, workspace).rules());
    let mut wake = HashSet::new();
    // A raised or re-enabled cutoff can reach stationary bodies without
    // changing their supports. Include low members of compound assemblies;
    // publication tests each member's center and server ownership exactly.
    if known && workspace_changed {
        let height = read_fallen_parts_destroy_height(ctx,workspace);
        if let Some(y) = height.filter(|y|state.sleep_destroy_height.is_none_or(|old|*y>old)) {
            wake.extend(state.sleeping.iter()
                .filter(|(_,body)|body.bounds.min[1]<=y)
                .map(|(root,_)|root.clone()));
        }
        state.sleep_destroy_height = height;
    }
    state.sleeping_groups.disturb(ctx, &w, &changed, &mut wake, &mut state.active_roots);
    if known && same_hierarchy && changed.is_empty() && wake.is_empty() && regions.is_empty() {
        return rewired;
    }
    // A newly overlapping fixed part need not be an existing contact or
    // support. Check only edited bounds, not every collider in the world.
    let mut nearby = Vec::new();
    let mut terrain_edits = Vec::new();
    if known && !state.sleeping.is_empty() {
        // A welded sensor can be fixed without its own Anchored flag.
        // Preview steps may have replaced the scan, and a new weld can
        // change membership before the scene is sampled again.
        let cached = state.scan.as_ref().zip(state.scene.as_ref()).filter(|(scan, scene)| {
            scan.root.as_ref() == workspace && scene.topology.get() == joint_graph::Graph::topology_mark(ctx)
                && scan.current(&w)
        });
        let graph = std::cell::OnceCell::new();
        let mut covered = HashSet::<&str, foldhash::fast::RandomState>::default();
        let mut pinned = HashSet::<&str, foldhash::fast::RandomState>::default();
        for id in &changed {
            if !w.nodes.is_live(id) || w.nodes.class_name(id) == Some("Humanoid")
                || !in_world_root(&w, id, workspace)
                || (read_bool(ctx, id, "CanCollide") == Some(false)
                    && read_bool(ctx, id, "CanTouch") == Some(false))
            {
                continue;
            }
            if w.nodes.class_name(id) == Some("Terrain") {
                // Terrain's instance bounds are not its occupied volume.
                // A new cell can penetrate a body resting on a part.
                let sparse = geometry::terrain_has_sparse_voxels(ctx, id);
                let grid = geometry::terrain_voxels::snapshot_solids(&w, id);
                if sparse || grid.is_some() {
                    terrain_edits.push((id.as_ref(), sparse, grid));
                }
                continue;
            }
            if read_bool(ctx, id, "Anchored") != Some(true) {
                if let Some((scan, scene)) = cached {
                    if !scan.set.get(id).is_some_and(|i| scene.pinned.binary_search(i).is_ok()) {
                        continue;
                    }
                } else {
                    let Some(g) = graph.get_or_init(|| {
                        joint_graph::Graph::build(ctx, joint_graph::Scope::Rigid).ok()
                    }).as_ref() else { continue };
                    if !covered.contains(id.as_ref()) {
                        if let Ok(parts) = g.connected_ids(id, &mut covered) {
                            if parts.iter().any(|p| read_bool(ctx, p, "Anchored") == Some(true)) {
                                pinned.insert(id);
                                pinned.extend(parts);
                            }
                        }
                    }
                    if !pinned.contains(id.as_ref()) { continue; }
                }
            }
            if let Some(bounds) = part_world_aabb(ctx, id) {
                nearby.push(bounds);
            }
        }
    }
    let mut edits = ContactBlocks::default();
    edits.rebuild(&nearby, |bounds| *bounds);
    let edited = |bounds: Aabb3| regions.iter().any(|r| r.overlaps(&bounds, TOUCH_MARGIN));
    for (root, body) in &state.sleeping {
        if known && !changed.contains(root.as_str()) && !changed.contains(body.support.as_ref())
            && !edited(body.bounds)
            && !body.other_supports.as_ref().is_some_and(|ids| ids.iter().any(|id| changed.contains(id)))
            && body.humanoid.as_ref().is_none_or(|(id, clearance)| {
                !changed.contains(id.as_ref()) && ((same_hierarchy && !leg_changed)
                    || w.nodes.live_parent_str(id).is_some_and(|character| {
                    compute_humanoid_foot_clearance(ctx, id, &character) as f32 == *clearance
                }))
            })
            && !edits.nearby_from(&nearby, body.bounds, 0)
                .any(|(_, bounds)| bounds.overlaps(&body.bounds, TOUCH_MARGIN))
            && !terrain_edits.iter().any(|(id, sparse, grid)| {
                let low = sub3(body.bounds.min, [TOUCH_MARGIN; 3]);
                let high = add3(body.bounds.max, [TOUCH_MARGIN; 3]);
                grid.as_ref().is_some_and(|solid| solid(low, high))
                    || (*sparse && geometry::terrain_voxels::any_solid_cell(
                        ctx, Some(id), low, high, |_, _, _, _| true,
                    ))
            })
            && (same_hierarchy || (in_world_root(&w, root, workspace)
                && in_world_root(&w, &body.support, workspace)))
        {
            continue;
        }
        wake.insert(root.clone());
    }
    if known {
        include_sleeping_stack(&state.sleeping, &mut wake);
    }
    for root in wake {
        let Some(body) = state.sleeping.remove(&root) else { continue };
        state.sleeping_groups.forget(&root);
        if w.nodes.is_live(&root)
            && in_world_root(&w, &root, workspace)
            && read_bool(ctx, &root, "Anchored") == Some(false)
        {
            if let Some((hid, _)) = body.humanoid.filter(|(id, _)| w.nodes.is_live(id)) {
                let ctrl = state.active_humanoids.entry(hid.into_string()).or_default();
                ctrl.floor_world = w.nodes.shared_id(workspace);
                if w.nodes.class_name(&body.support) != Some("Terrain") {
                    ctrl.loose_support = w.nodes.shared_id(&body.support);
                }
            } else {
                state.active_roots.insert(root);
            }
        }
    }
    contacts && (rewired || !known || !same_hierarchy || state.active_touches[workspace].pairs.iter().any(|(a, b)| {
        if changed.contains(a.as_str()) || changed.contains(b.as_str()) { return true; }
        if regions.is_empty() { return false; }
        // An old sensor pair may outlive the moving body that established
        // it. A cut through that pair still needs a TouchEnded pass.
        let part = match (w.nodes.class_name(a), w.nodes.class_name(b)) {
            (Some("Terrain"), _) => b,
            (_, Some("Terrain")) => a,
            _ => return false,
        };
        part_world_aabb(ctx, part).is_none_or(edited)
    }))
}

pub(crate) fn physics_throttling(lua: &Lua, ctx: &world::WorldRef) -> i64 {
    let Some(state) = lua.app_data_ref::<LocalPhysicsRef>() else { return 100 };
    let Ok(st) = state.0.try_borrow() else { return 100 };
    if st.world_uid != ctx.borrow().uid { return 100; }
    (st.auto_throttle.unwrap_or(1.) * 100.).round().clamp(0., 100.) as i64
}

/// Automatic per-frame simulation hook called by `frame_phases::step`.
/// Executes in `O(1)` (`0` heap allocations) when no local physics activity exists.
pub(crate) fn step_auto(lua: &Lua, ctx: &world::WorldRef, elapsed: f64) -> mlua::Result<()> {
    if world::uses_actor_namespace(ctx) || !elapsed.is_finite() || elapsed <= 0.0 {
        return Ok(());
    }
    let Some(state_app) = lua.app_data_ref::<LocalPhysicsRef>() else {
        return Ok(());
    };
    let mut st = state_app.0.borrow_mut();
    st.ensure_world(ctx);
    st.auto_throttle = None;
    let (sequence, topology_rev, node_count, mutations_stamp, intents_max_seq, header_epoch, record_epoch) = {
        let w = ctx.borrow();
        let mut_stamp = w
            .effects
            .get("mutations")
            .and_then(Json::as_array)
            .map_or((0, 0), |rows| (rows.as_ptr() as usize, rows.len()));
        let max_intent = w
            .effects
            .get("movement_intents")
            .and_then(Json::as_array)
            .and_then(|rows| rows.last())
            .and_then(|last| last.get("sequence"))
            .and_then(Json::as_u64)
            .unwrap_or(0);
        (
            w.sequence,
            w.joint_topology_revision,
            w.nodes.len(),
            mut_stamp,
            max_intent,
            w.nodes.header_epoch(),
            w.nodes.epoch(),
        )
    };

    // O(1) zero-allocation fast exit when nothing has changed and nothing is awake.
    if !st.full_gravity_enabled
        && st.initial_scan_done
        && st.water.idle(&ctx.borrow(), st.idle_record_epoch)
        && (!st.wind.present() || st.idle_record_epoch == record_epoch)
        && (st.paused_activity || (st.active_roots.is_empty() && st.active_humanoids.is_empty()))
        && ((!st.paused_activity && st.active_touches.is_empty() && st.sleeping.is_empty())
            || st.idle_record_epoch == record_epoch)
        && st.idle_sequence == sequence
        && st.idle_topology_revision == topology_rev
        && st.idle_header_epoch == header_epoch
        && st.idle_node_count == node_count
        && st.idle_support_dt.is_none_or(|dt| dt == elapsed.clamp(MAX_SUBSTEP_DT, MAX_AUTO_DT))
        && st.last_mutations_stamp == mutations_stamp
        && intents_max_seq <= st.last_intent_sequence
    {
        // Atmospheric sensors still observe evolving gusts in a static
        // workspace. Active frames advance this clock in run_simulation.
        st.workspace_time += elapsed.min(MAX_AUTO_DT);
        return Ok(());
    }

    drop(st);
    let state_rc = state_app.0.clone();
    drop(state_app);
    let workspace_id = {
        let w = ctx.borrow();
        w.services
            .get("Workspace")
            .filter(|id| w.nodes.is_live(id))
            .cloned()
            .or_else(|| w.nodes.first_live_id_of_class("Workspace"))
    };
    let Some(workspace_id) = workspace_id else {
        let mut st = state_rc.borrow_mut();
        st.initial_scan_done = true;
        st.idle_sequence = sequence;
        st.idle_topology_revision = topology_rev;
        st.idle_header_epoch = header_epoch;
        st.idle_record_epoch = record_epoch;
        st.idle_node_count = node_count;
        st.last_mutations_stamp = mutations_stamp;
        st.last_intent_sequence = intents_max_seq;
        return Ok(());
    };

    let live_excluded_char = live_detached_character_root(ctx, &state_rc.borrow());
    physics_water::wake(ctx, &mut state_rc.borrow_mut(), &workspace_id,
        live_excluded_char.as_ref().and_then(|e| e.root_id.as_deref()));
    air::wake(ctx, &mut state_rc.borrow_mut(), &workspace_id,
        live_excluded_char.as_ref().and_then(|e| e.root_id.as_deref()));
    let mut pins = harvest_activity(
        ctx,
        &mut state_rc.borrow_mut(),
        &workspace_id,
        live_excluded_char.as_ref(),
        sequence,
        topology_rev,
        node_count,
        mutations_stamp,
        elapsed.min(MAX_AUTO_DT),
    );

    let should_run = {
        let mut st = state_rc.borrow_mut();
        // Movement queues and the mutation journal can still mention objects
        // destroyed earlier this frame. Prune after harvesting, before deciding
        // whether those ids warrant a full sweep of the map.
        let w = ctx.borrow();
        st.idle_record_epoch = record_epoch;
        let check_contacts = refresh_sleepers(ctx, &mut st, &workspace_id);
        st.active_roots.retain(|id| w.nodes.is_live(id));
        st.active_humanoids.retain(|id, _| w.nodes.is_live(id));
        if st.idle_header_epoch != header_epoch {
            st.idle_header_epoch = header_epoch;
            st.local_owned_humanoids.retain(|id| w.nodes.is_live(id));
            st.active_touches.retain(|root, sample| {
                let pairs = &mut sample.pairs;
                if !w.nodes.is_live(root) {
                    return false;
                }
                pairs.retain(|(a, b)| w.nodes.is_live(a) && w.nodes.is_live(b));
                !pairs.is_empty()
            });
            if st.scan.as_ref().is_some_and(|scan| !scan.current(&w)) {
                st.scan = None;
                st.scene = None;
                st.surfaces.clear();
            }
        }
        let run = st.full_gravity_enabled
            || check_contacts
            || st.active_roots.iter().any(|id| {
                live_excluded_char.as_ref().and_then(|c| c.root_id.as_ref()) != Some(id)
                    && in_world_root(&w, id, &workspace_id)
                    && pins.free(ctx, id)
            })
            || st.active_humanoids.keys().any(|id| {
                live_excluded_char.as_ref().and_then(|c| c.humanoid_id.as_ref()) != Some(id)
                    && in_world_root(&w, id, &workspace_id)
            });
        st.paused_activity = !run && !(st.active_roots.is_empty() && st.active_humanoids.is_empty());
        if !run && (!st.loads.is_empty() || !st.positions.is_empty()) {
            pins.retire_fixed_loads(ctx, &workspace_id, &mut st);
        }
        run
    };
    // Release shared scene/graph handles before updating either cache.
    drop(pins);
    if !should_run {
        state_rc.borrow_mut().workspace_time += elapsed.min(MAX_AUTO_DT);
        return controller::publish(lua, ctx, &workspace_id, false);
    }

    // Fraction of elapsed time advanced per active candidate. Manual steps
    // are independent of wall time and must not replace this measurement.
    state_rc.borrow_mut().auto_throttle = Some(elapsed.min(MAX_AUTO_DT) / elapsed);
    run_simulation(
        lua,
        ctx,
        &state_rc,
        &workspace_id,
        elapsed.min(MAX_AUTO_DT),
        false,
        None,
    )?;
    controller::publish(lua, ctx, &workspace_id, false)
}

/// `LocalPlayer.Character` when the live session's simulator drives it, so local physics
/// leaves it out (see `live_detached_character_root`); `None` otherwise.
pub(super) fn live_driven_character(lua: &Lua, ctx: &world::WorldRef) -> Option<String> {
    let state = lua.app_data_ref::<LocalPhysicsRef>().map(|state| state.0.clone());
    let detached = match state {
        Some(state) => live_detached_character_root(ctx, &state.borrow()),
        None => live_detached_character_root(ctx, &LocalPhysicsState::default()),
    };
    detached.map(|c| c.character_id)
}

#[derive(Clone)]
struct ExcludedLiveCharacter {
    character_id: String,
    humanoid_id: Option<String>,
    root_id: Option<String>,
}

/// Identify `LocalPlayer.Character` when it is driven by detached `LivePhysicsSimulator`
/// (`SharedWorldView` projected character or external `physics_feedback`).
fn live_detached_character_root(
    ctx: &world::WorldRef,
    state: &LocalPhysicsState,
) -> Option<ExcludedLiveCharacter> {
    let local_player = {
        let w = ctx.borrow();
        w.snapshot
            .get("local_player")
            .and_then(Json::as_str)
            .map(str::to_owned)?
    };
    let char_id = world::get_property(ctx, &local_player, "Character")
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))?;
    if !ctx.borrow().nodes.is_live(&char_id) {
        return None;
    }
    let children = world::children(ctx, &char_id);
    let humanoid_id = children
        .iter()
        .find(|id| world::is_a(ctx, id, "Humanoid"))
        .cloned();
    let root_id = resolve_character_root(ctx, &char_id, humanoid_id.as_deref(), Some(&children));

    let is_live_detached = {
        let w = ctx.borrow();
        let projected_char = w.nodes.projected(&char_id).is_some()
            || root_id
                .as_deref()
                .is_some_and(|r| w.nodes.projected(r).is_some());
        let has_external_feedback = humanoid_id.as_deref().is_some_and(|hid| {
            !state.local_owned_humanoids.contains(hid)
                && w.nodes.get(hid).is_some_and(|n| {
                    n.local_overrides.contains_key("__HumanoidStateFeedback")
                        || n.local_overrides.contains_key("__HumanoidRunningFeedback")
                })
        });
        let incomplete_snapshot_root = root_id.as_deref().is_some_and(|r| {
            w.nodes.server_owned(r) == Some(true)
                && (world::get_property_from_world(&w, r, "CFrame").is_err()
                    || world::get_property_from_world(&w, r, "Size").is_err()
                    || world::get_property_from_world(&w, r, "Anchored").is_err())
        });
        // A live session with character physics on predicts this character
        // itself (and sends it to the server): never simulate it here too.
        let session_predicts = crate::session_control::character_physics()
            && root_id.as_deref().is_some_and(|r| w.nodes.server_owned(r) == Some(true));
        projected_char || has_external_feedback || incomplete_snapshot_root || session_predicts
    };

    is_live_detached.then_some(ExcludedLiveCharacter {
        character_id: char_id,
        humanoid_id,
        root_id,
    })
}

fn resolve_character_root(
    ctx: &world::WorldRef,
    char_id: &str,
    humanoid_id: Option<&str>,
    children: Option<&[String]>,
) -> Option<String> {
    if let Some(hid) = humanoid_id {
        if let Ok(rp) = world::get_property(ctx, hid, "RootPart") {
            if let Some(id) = rp.get("$ref").and_then(Json::as_str) {
                if ctx.borrow().nodes.is_live(id) && world::is_a(ctx, id, "BasePart") {
                    return Some(id.to_owned());
                }
            }
        }
    }
    if let Ok(pp) = world::get_property(ctx, char_id, "PrimaryPart") {
        if let Some(id) = pp.get("$ref").and_then(Json::as_str) {
            if ctx.borrow().nodes.is_live(id) && world::is_a(ctx, id, "BasePart") {
                return Some(id.to_owned());
            }
        }
    }
    // Most rigs resolve by reference or one named child. Don't allocate
    // and copy the entire model hierarchy for each character each tick.
    // Fall back to the ordered scan for duplicate names and older rigs.
    let scanned;
    let children = match children {
        Some(children) => children,
        None => {
            if let Some(root) = ctx.borrow().first_child_named(char_id, "HumanoidRootPart") {
                if world::is_a(ctx, &root, "BasePart") {
                    return Some(root);
                }
            }
            scanned = world::children(ctx, char_id);
            &scanned
        }
    };
    for candidate_name in ["HumanoidRootPart", "Torso", "UpperTorso"] {
        if let Some(found) = children.iter().find(|id| {
            ctx.borrow().nodes.name_matches(id, candidate_name) && world::is_a(ctx, id, "BasePart")
        }) {
            return Some(found.clone());
        }
    }
    None
}

// Explicit steps can run before the first automatic frame. Observe the same
// ordered command stream in both paths without consuming it for other readers.
fn prepare_commands(ctx: &world::WorldRef, state: &mut LocalPhysicsState) {
    state.ensure_world(ctx);
    let excluded = live_detached_character_root(ctx, state);
    observe_commands(ctx, state, excluded.as_ref());
}

/// The persistent VM drains effects after Heartbeat, between solver steps.
/// Preserve late movement locally without removing or duplicating reply rows.
pub(crate) fn before_frame_reply(lua: &Lua, ctx: &world::WorldRef) {
    let Some(state) = lua.app_data_ref::<LocalPhysicsRef>() else { return };
    let mut st = state.0.borrow_mut();
    st.ensure_world(ctx);
    let start = st.last_mutations_stamp.1;
    st.last_mutations_stamp = (0, 0);
    let (pending_commands, new_mutations) = {
        let w = ctx.borrow();
        let pending_commands = w.effects.get("movement_intents").and_then(Json::as_array)
            .and_then(|rows| rows.last()).and_then(|row| row["sequence"].as_u64())
            .is_some_and(|seq| seq > st.last_intent_sequence);
        let new_mutations = w.effects.get("mutations").and_then(Json::as_array)
            .is_some_and(|rows| rows.len() > start);
        (pending_commands, new_mutations)
    };
    if !pending_commands && !new_mutations {
        return;
    }
    if pending_commands {
        prepare_commands(ctx, &mut st);
        st.paused_activity = false;
    }
    if new_mutations {
        let w = ctx.borrow();
        let Some(rows) = w.effects.get("mutations").and_then(Json::as_array) else { return };
        for row in rows.iter().skip(start) {
            if !matches!(row.get("property").and_then(Json::as_str),
                Some("AssemblyLinearVelocity" | "AssemblyAngularVelocity" | "Velocity" | "RotVelocity"))
            {
                continue;
            }
            let Some(id) = row.get("id").and_then(Json::as_str) else { continue };
            if !st.active_roots.contains(id) && w.nodes.is_live(id)
                && world::is_a(ctx, id, "BasePart") && part_has_active_local_velocity(ctx, id)
            {
                st.active_roots.insert(id.to_owned());
                st.paused_activity = false;
            }
        }
    }
}

// Standalone NPCs do not send CancelMoveTo. Apply edits in command order:
// stop only a walk, leaving a newer manual Move untouched.
pub(crate) fn cancel_local_walk(lua: &Lua, ctx: &world::WorldRef, id: &str) {
    let Some(state) = lua.app_data_ref::<LocalPhysicsRef>() else { return };
    let mut state = state.0.borrow_mut();
    prepare_commands(ctx, &mut state);
    if let Some(ctrl) = state.active_humanoids.get_mut(id) {
        if ctrl.move_to.take().is_some() {
            ctrl.swim_y = 0.;
            clear_walk_input(ctx, id);
        }
    }
}

fn observe_commands(
    ctx: &world::WorldRef,
    state: &mut LocalPhysicsState,
    excluded: Option<&ExcludedLiveCharacter>,
) {
    let excluded_root = excluded.and_then(|e| e.root_id.as_deref());
    let excluded_hum = excluded.and_then(|e| e.humanoid_id.as_deref());

    let new_intents: Vec<Json> = {
        let w = ctx.borrow();
        let Some(rows) = w.effects.get("movement_intents").and_then(Json::as_array) else { return };
        if rows.last().and_then(|row| row["sequence"].as_u64()).unwrap_or(0) <= state.last_intent_sequence {
            return;
        }
        rows.iter()
            .filter(|row| row["sequence"].as_u64().unwrap_or(0) > state.last_intent_sequence)
            .cloned()
            .collect()
    };
    for intent in &new_intents {
        let seq = intent.get("sequence").and_then(Json::as_u64).unwrap_or(0);
        if seq > state.last_intent_sequence {
            state.last_intent_sequence = seq;
        }
        let Some(kind) = intent.get("kind").and_then(Json::as_str) else {
            continue;
        };
        let Some(inst_id) = intent.get("instance_id").and_then(Json::as_str) else {
            continue;
        };
        let inst_class = ctx.borrow().nodes.class_name(inst_id).map(str::to_owned);
        let target_hum = match inst_class.as_deref() {
            Some("Humanoid") => Some(inst_id.to_owned()),
            Some("Player") => world::get_property(ctx, inst_id, "Character")
                .ok()
                .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
                .and_then(|cid| {
                    world::children(ctx, &cid)
                        .into_iter()
                        .find(|c| world::is_a(ctx, c, "Humanoid"))
                }),
            _ => None,
        };
        if let Some(hid) = target_hum {
            if excluded_hum != Some(hid.as_str()) {
                if kind == "CancelMoveTo"
                    && state.active_humanoids.get(&hid).is_some_and(|c| c.move_to.is_some())
                    // Move writes input immediately. An older queued cancel
                    // must not zero the newer command before its turn.
                    && world::get_property(ctx, &hid, "__HumanoidMoveSequence")
                        .ok().and_then(|v| v.as_u64()).is_none_or(|newest| newest <= seq)
                {
                    clear_walk_input(ctx, &hid);
                }
                apply_humanoid_intent(state, &hid, kind, intent);
            }
        } else if kind == "AssemblyLinearVelocity" && excluded_root != Some(inst_id) {
            state.active_roots.insert(inst_id.to_owned());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn harvest_activity(
    ctx: &world::WorldRef,
    state: &mut LocalPhysicsState,
    workspace_id: &str,
    excluded: Option<&ExcludedLiveCharacter>,
    sequence: u64,
    topology_rev: u64,
    node_count: usize,
    mutations_stamp: (usize, usize),
    dt: f64,
) -> WakePins {
    let excluded_root = excluded.and_then(|e| e.root_id.as_deref());
    let excluded_hum = excluded.and_then(|e| e.humanoid_id.as_deref());
    observe_commands(ctx, state, excluded);

    // 2. Check cached mover/constraint instances (`NodeMap::class_ids_any` is cached!).
    for manager in ctx.borrow().nodes.class_ids_unordered(&["ControllerManager"]) {
        if !controller::local(ctx, &manager) || joint_graph::world_root(ctx, &manager).as_deref() != Some(workspace_id) {
            continue;
        }
        if let Some(part) = read_ref(ctx, &manager, "RootPart").filter(|p|
            excluded_root != Some(p.as_str()) && read_ref(ctx, &manager, "ActiveController").is_some())
        {
            state.active_roots.insert(part);
        }
    }
    let mover_ids = ctx.borrow().nodes.class_ids_unordered(MOVER_CLASSES);
    let constraint_ids = ctx
        .borrow()
        .nodes
        .class_ids_unordered(MECHANICAL_CONSTRAINT_CLASSES);
    state.idle_support_dt = None;
    let mut pins = WakePins::default();
    // current() advances the header cursor. Leave edits for refresh_sleepers
    // to classify before it decides whether resting contacts need a pass.
    if let Some((scan, scene)) = state.scan.as_ref().zip(state.scene.as_ref()).filter(|(scan, scene)| {
        scan.root.as_ref() == workspace_id && scan.stamp.get().1 == ctx.borrow().nodes.header_epoch()
            && scene.topology.get() == joint_graph::Graph::topology_mark(ctx)
            && scan.current(&ctx.borrow())
    }) {
        pins.cached = Some((scan.clone(), scene.clone()));
    }
    for mover_id in mover_ids {
        if let Some(part_id) = active_mover_target_part(ctx, &mover_id, workspace_id, &mut pins) {
            if excluded_root != Some(part_id.as_str()) {
                state.active_roots.insert(part_id);
            }
        }
    }
    for cid in constraint_ids {
        if let Some(parts) = active_mechanical_constraint_parts(ctx, &cid, workspace_id, dt, &mut state.idle_support_dt, &mut pins) {
            for part_id in parts.into_iter().flatten() {
                if excluded_root != Some(part_id.as_str()) {
                    state.active_roots.insert(part_id);
                }
            }
        }
    }

    // 3. Check Humanoids for active local intents (`MoveDirection`, `Jump`).
    let humanoid_ids = ctx.borrow().nodes.class_ids_unordered(&["Humanoid"]);
    for hid in humanoid_ids {
        if excluded_hum == Some(hid.as_str()) || !ctx.borrow().nodes.is_live(&hid) {
            continue;
        }
        if state.active_humanoids.contains_key(&hid) {
            continue;
        }
        if humanoid_has_local_intent(ctx, &hid) {
            state.active_humanoids.entry(hid).or_default();
        }
    }

    // 4. Initial snapshot scan (only for non-projected standalone snapshots) + incremental mutation scan.
    if !state.initial_scan_done {
        state.initial_scan_done = true;
        let has_projected_root = {
            let w = ctx.borrow();
            w.nodes
                .first_live_id_of_class("DataModel")
                .is_some_and(|dm| w.nodes.projected(&dm).is_some())
        };
        if !has_projected_root && node_count <= 4_096 {
            let candidates: Vec<String> = {
                let w = ctx.borrow();
                w.nodes
                    .materialized_values()
                    .filter(|n| !n.destroyed && has_active_local_velocity_on_node(n))
                    .map(|n| n.id.clone())
                    .collect()
            };
            for id in candidates {
                if excluded_root != Some(id.as_str())
                    && world::is_a(ctx, &id, "BasePart")
                    && !world::is_a(ctx, &id, "Terrain")
                {
                    state.active_roots.insert(id);
                }
            }
        }
    }

    if state.last_mutations_stamp != mutations_stamp && mutations_stamp.1 > 0 {
        let w = ctx.borrow();
        if let Some(rows) = w.effects.get("mutations").and_then(Json::as_array) {
            wake_mutated_parts(&w, rows, excluded_root, &mut state.active_roots);
        }
    }

    state.idle_sequence = sequence;
    state.idle_topology_revision = topology_rev;
    state.idle_node_count = node_count;
    state.last_mutations_stamp = mutations_stamp;
    pins
}

fn apply_humanoid_intent(
    state: &mut LocalPhysicsState,
    hid: &str,
    kind: &str,
    intent: &Json,
) {
    let entry = state.active_humanoids.entry(hid.to_owned()).or_default();
    match kind {
        "Move" => entry.swim_y = physics_water::vertical_input(intent),
        "MoveTo" | "CancelMoveTo" => entry.swim_y = 0.,
        _ => {}
    }
    match kind {
        "MoveTo" => {
            if let Some(pt) = parse_vec3_any(intent.get("vector")) {
                let part_id = intent
                    .get("part_id")
                    .and_then(Json::as_str)
                    .map(str::to_owned);
                entry.move_to = Some(MoveToGoal {
                    sequence: intent["sequence"].as_u64().unwrap_or(0),
                    point: pt,
                    part_id,
                    elapsed: 0.0,
                });
            }
        }
        // A zero input from the default controls does not interrupt MoveTo.
        "Move" if parse_vec3_any(intent.get("vector")) == Some([0.; 3]) => {}
        "Move" | "CancelMoveTo" => {
            entry.move_to = None;
        }
        "ChangeState" => {
            if let Some(val) = intent.get("state_value").and_then(Json::as_i64) {
                entry.pending_state = Some(val as i32);
            }
        }
        _ => {}
    }
}

fn humanoid_has_local_intent(ctx: &world::WorldRef, hid: &str) -> bool {
    let w = ctx.borrow();
    let Some(node) = w.nodes.peek(hid) else {
        return false;
    };
    if node
        .local_overrides
        .get("Jump")
        .or_else(|| node.properties.get("Jump"))
        .and_then(Json::as_bool)
        == Some(true)
    {
        return true;
    }
    if node
        .local_overrides
        .get("__HumanoidMoveInput")
        .and_then(|v| parse_vec3_any(Some(v)))
        .is_some_and(|v| v[0] != 0.0 || v[2] != 0.0)
    {
        return true;
    }
    if node
        .local_overrides
        .get("MoveDirection")
        .or_else(|| node.properties.get("MoveDirection"))
        .and_then(|v| parse_vec3_any(Some(v)))
        .is_some_and(|v| v[0] != 0.0 || v[2] != 0.0)
    {
        return true;
    }
    false
}

// A velocity probe should not pin a second JSON copy of every moving
// body's velocities. An invalid override still masks any stored value.
fn wake_mutated_parts(
    w: &world::World,
    rows: &[Json],
    excluded: Option<&str>,
    active: &mut ActiveRoots,
) {
    // A pose journals four fields in sequence, but we examine the final
    // velocity, not the field values in the log. Collapse those runs before
    // any node or set lookup. Keep small frames allocation-free when idle
    // and the large journal's deduplication and live-node filter.
    let large = rows.len() > 512;
    let mut seen = std::collections::HashSet::<&str, foldhash::fast::RandomState>::default();
    let mut last = None;
    w.visit_physics_mutations(rows, |id| {
        if last == Some(id) {
            return;
        }
        last = Some(id);
        if excluded == Some(id) || (large && !seen.insert(id)) {
            return;
        }
        let Some((data, server_owned)) = world::local_part_data(w, id, large) else { return };
        if (!server_owned || data.local_revision != 0) && has_velocity(data, server_owned)
            && !active.contains(id)
        {
            active.insert(id.to_owned());
        }
    });
}

fn has_velocity(data: &world::NodeData, server_owned: bool) -> bool {
    ["AssemblyLinearVelocity", "AssemblyAngularVelocity"].iter().any(|key| {
        let velocity = match data.local_overrides.vector_or_raw(key) {
            Some(Ok(v)) => Some(v),
            Some(Err(value)) => parse_vec3_any(Some(value)),
            None if server_owned => None,
            None => parse_vec3_any(data.properties.get(key)),
        };
        velocity.is_some_and(non_zero_vec3)
    })
}

fn has_active_local_velocity_on_node(node: &world::Node) -> bool {
    if node.server_owned && node.local_revision == 0 {
        return false;
    }
    // This runs over every node of the world on busy frames. A server's node
    // only counts through local overrides, and most have none; a local node
    // needs a velocity, which only parts have.
    if node.server_owned {
        if node.local_overrides.is_empty() {
            return false;
        }
    } else if !world::class_chain(&node.class_name).iter().any(|class| class == "BasePart") {
        return false;
    }
    has_velocity(node, node.server_owned)
}

fn part_has_active_local_velocity(ctx: &world::WorldRef, id: &str) -> bool {
    let w = ctx.borrow();
    if w.nodes.server_owned(id) == Some(true) {
        w.nodes.local_data_matches(id, |data, _| data.local_revision != 0 && has_velocity(data, true))
    } else {
        w.nodes.local_data_matches(id, |data, _| has_velocity(data, false))
    }
}

fn active_mover_target_part(
    ctx: &world::WorldRef,
    mover_id: &str,
    world_root_id: &str,
    pins: &mut WakePins,
) -> Option<String> {
    let (class, server_mover, mover_local_rev) = {
        let w = ctx.borrow();
        if !in_world_root(&w, mover_id, world_root_id) {
            return None;
        }
        (
            w.nodes.class_name(mover_id)?.to_owned(),
            w.nodes.server_owned(mover_id) == Some(true),
            w.nodes.local_revision(mover_id).unwrap_or(0),
        )
    };
    if server_mover && mover_local_rev == 0 {
        return None;
    }
    let part_id = if class.starts_with("Body") {
        let parent = ctx.borrow().nodes.live_parent(mover_id)?;
        if !world::is_a(ctx, &parent, "BasePart") || world::is_a(ctx, &parent, "Terrain") {
            return None;
        }
        parent
    } else {
        if read_bool(ctx, mover_id, "Enabled") == Some(false) {
            return None;
        }
        let att0 = read_ref(ctx, mover_id, "Attachment0")?;
        resolve_attachment_part(ctx, &att0)?
    };
    if joint_graph::container(ctx, &part_id, false).ok().flatten().as_deref() != Some(world_root_id)
    {
        return None;
    }
    if !pins.free(ctx, &part_id) {
        return None;
    }
    build_mover_spec(ctx, mover_id, &class, |part| {
        part == part_id || in_world_root(&ctx.borrow(), part, world_root_id)
    })?;
    Some(part_id)
}

// Wake selection runs before scene sampling. Reuse the solver's pin list
// when possible; after rewiring, visit only queried rigid components.
#[derive(Default)]
struct WakePins {
    vehicles: std::cell::OnceCell<vehicle::Vehicles>,
    cached: Option<(Rc<WorkspaceScan>, Rc<Scene>)>,
    graph: std::cell::OnceCell<Option<Rc<joint_graph::Graph>>>,
    components: HashMap<String, bool, foldhash::fast::RandomState>,
}

impl WakePins {
    // A new rigid link can suppress the entire automatic pass, including
    // the normal reset of last-step readings. Keep reactions on a fixed
    // support when the other endpoint is still a free (sleeping) body.
    fn retire_fixed_loads(&mut self, ctx: &world::WorldRef, root: &str, state: &mut LocalPhysicsState) {
        let w = ctx.borrow();
        state.loads.retain(|id, reading| {
            if !w.nodes.is_live(id) { return false; }
            if reading.root.as_ref() != root { return true; }
            if read_bool(ctx, id, "Enabled") == Some(false) || !reading.matches(ctx, id) {
                return false;
            }
            let first = &reading.first;
            let Some(class) = w.nodes.class_name(id) else { return false };
            if !MECHANICAL_CONSTRAINT_CLASSES.contains(&class) {
                return self.free(ctx, first);
            }
            let Some(second) = &reading.second else { return false };
            first != second && (self.free(ctx, first)
                || (receives_reaction(ctx, id, class) && self.free(ctx, second)))
        });
        state.positions.retain(|id, record| {
            if !w.nodes.is_live(id) || !w.nodes.is_live(&record.part) { return false; }
            if record.force != [0.; 3] && record.root.as_ref() == root
                && (w.nodes.live_parent_str(id).as_deref() != Some(record.part.as_ref())
                    || !in_world_root(&w, id, root) || !self.free(ctx, &record.part))
            {
                record.force = [0.; 3];
            }
            true
        });
    }

    fn free(&mut self, ctx: &world::WorldRef, id: &str) -> bool {
        if read_bool(ctx, id, "Anchored") != Some(false) {
            return false;
        }
        if let Some((scan, scene)) = &self.cached {
            if let Some(index) = scan.set.get(id) {
                return scene.pinned.binary_search(index).is_err();
            }
        }
        let Some(graph) = self.graph.get_or_init(|| {
            joint_graph::Graph::build(ctx, joint_graph::Scope::Rigid).ok()
        }) else { return true };
        if !graph.incident.contains_key(id) {
            return true;
        }
        if let Some(&free) = self.components.get(id) {
            return free;
        }
        let Ok(members) = graph.connected(id, true) else { return true };
        let fixed = members.iter().any(|part| read_bool(ctx, part, "Anchored") == Some(true));
        self.components.insert(id.to_owned(), !fixed);
        self.components.extend(members.into_iter().map(|part| (part, !fixed)));
        !fixed
    }
}

fn receives_reaction(ctx: &world::WorldRef, id: &str, class: &str) -> bool {
    match class {
        "LinearVelocity" => read_bool(ctx, id, "ReactionForceEnabled") != Some(false),
        "LineForce" | "AlignPosition" => read_bool(ctx, id, "ReactionForceEnabled") == Some(true),
        "AngularVelocity" | "AlignOrientation" => read_bool(ctx, id, "ReactionTorqueEnabled") == Some(true),
        "Torque" | "VectorForce" => false,
        _ => true,
    }
}

fn active_mechanical_constraint_parts(
    ctx: &world::WorldRef,
    cid: &str,
    world_root_id: &str,
    dt: f64,
    idle_support_dt: &mut Option<f64>,
    pins: &mut WakePins,
) -> Option<[Option<String>; 2]> {
    let (class, server_owned, local_rev) = {
        let w = ctx.borrow();
        if !in_world_root(&w, cid, world_root_id) {
            return None;
        }
        (
            solver_class(w.nodes.class_name(cid)?).to_owned(),
            w.nodes.server_owned(cid) == Some(true),
            w.nodes.local_revision(cid).unwrap_or(0),
        )
    };
    if server_owned && local_rev == 0 {
        return None;
    }
    if read_bool(ctx, cid, "Enabled") == Some(false) {
        return None;
    }
    // Kinematic links belong to the pose graph. Skip their endpoint
    // traversal entirely when looking for physical loads.
    let drive = if class == "AnimationConstraint" {
        Some(animation::Drive::read(ctx, cid)?)
    } else {
        None
    };
    let legacy = legacy_axis(&class);
    let att0 = read_ref(ctx, cid, if legacy { "Part0" } else { "Attachment0" })?;
    let att1 = read_ref(ctx, cid, if legacy { "Part1" } else { "Attachment1" })?;
    let part0 = if legacy { att0.clone() } else { resolve_attachment_part(ctx, &att0)? };
    let part1 = if legacy { att1.clone() } else { resolve_attachment_part(ctx, &att1)? };
    if part0 == part1 {
        return None;
    }
    if joint_graph::container(ctx, &part0, false).ok().flatten().as_deref() != Some(world_root_id)
        || joint_graph::container(ctx, &part1, false).ok().flatten().as_deref()
            != Some(world_root_id)
    {
        return None;
    }
    let u0 = pins.free(ctx, &part0);
    let u1 = receives_reaction(ctx, cid, &class) && pins.free(ctx, &part1);
    if !u0 && !u1 {
        return None;
    }
    if legacy {
        let ((p,r),(q,s)) = physics_joints::rotate_frames(ctx, cid, &part0, &part1)?;
        let spin = if class == "Rotate" {
            pins.vehicles.get_or_init(|| vehicle::Vehicles::read(ctx, world_root_id))
                .motor(ctx, cid, &part0, &part1)
        } else {
            cylinder::Spin::surface(ctx, cid, &class, &part0, None)
        };
        if len3(sub3(p,q)) <= 1e-4 && !spin.wake(&r,&s) {
            if u0 == u1 { return None; }
            let (base, tip, pivot) = if u0 { (&part1,&part0,q) } else { (&part0,&part1,p) };
            let moving = part_has_active_local_velocity(ctx, base) && {
                let (origin,_) = read_part_frame(ctx, base)?;
                let (v,w) = support_motion(ctx, base, origin, pivot);
                support_point_moves(ctx, base, v, w, dt, idle_support_dt) || spin.spin_load(&r,&s,w)
            };
            if !moving {
                if read_gravity(ctx, world_root_id) == 0. { return None; }
                let arm = sub3(geometry::assembly_center_for_motion(ctx, tip)?, pivot);
                if dot3(col0(&r), [arm[2],0.,-arm[0]]).abs() <= 1e-4 { return None; }
            }
        }
    } else if let Some(drive) = drive {
        let (p, r) = read_attachment_world_frame(ctx, &att0)?;
        let (q, s) = read_attachment_world_frame(ctx, &att1)?;
        // A compliant drive at zero error has no preload. With one end
        // fixed, gravity creates relative motion on the first substep.
        if drive.wants_wake(p, r, q, s) || (u0 != u1 && read_gravity(ctx, world_root_id) > 0.) {
            return Some([u0.then_some(part0), u1.then_some(part1)]);
        }
        if u0 == u1 {
            return None;
        }
        let (support, point, frame) = if u0 { (&part1, q, s) } else { (&part0, p, r) };
        if !part_has_active_local_velocity(ctx, support) {
            return None;
        }
        let (origin, _) = read_part_frame(ctx, support)?;
        let (velocity, angular) = support_motion(ctx, support, origin, point);
        if !drive.support_load(frame, velocity, angular, u0, |speed| {
            support_point_moves(ctx, support, speed, angular, dt, idle_support_dt)
        }) {
            return None;
        }
    } else if class == "LineForce" {
        let line = physics_line::Line::read(ctx, cid)?;
        if !line.wants_wake(ctx, &att0, &att1, || {
            // At coincident points the first sample applies no impulse.
            // Keep the gravity path: waking the receiver can itself move it.
            if read_gravity(ctx, world_root_id) > 0. { return true; }
            *idle_support_dt = Some(dt.max(MAX_SUBSTEP_DT));
            substep_count(dt) > 1
        }) {
            return None;
        }
    } else if !mechanical_constraint_wants_wake(ctx, cid, &class, &att0, &att1)
        && !(u0 != u1 && moving_support_load(ctx, cid, &class,
            if u0 { &part1 } else { &part0 }, [&att0, &att1], u0, dt, idle_support_dt))
        && !(u0 != u1 && matches!(class.as_str(), "HingeConstraint" | "BallSocketConstraint"
                | "UniversalConstraint" | "PrismaticConstraint" | "CylindricalConstraint"
                | "SpringConstraint" | "RopeConstraint" | "RodConstraint" | "PlaneConstraint")
            && read_gravity(ctx, world_root_id) > 0.
            && pivot_gravity_load(ctx, cid, &class, if u0 { &part0 } else { &part1 }, [&att0, &att1], u0)) {
        return None;
    }
    Some([u0.then_some(part0), u1.then_some(part1)])
}

// If translation cancels orbital velocity at this instant, only the latter
// rotates on the next substep.
fn support_point_moves(
    ctx: &world::WorldRef, part: &str, speed: [f64; 3], angular: [f64; 3],
    dt: f64, idle_support_dt: &mut Option<f64>,
) -> bool {
    if non_zero_vec3(speed) { return true; }
    if !non_zero_vec3(angular)
        || !read_vec3_prop(ctx, part, "AssemblyLinearVelocity").is_some_and(non_zero_vec3)
    {
        return false;
    }
    // Virtual supports start at the source pose each frame. A single
    // sample never advances to the point where cancellation breaks.
    *idle_support_dt = Some(dt.max(MAX_SUBSTEP_DT));
    substep_count(dt) > 1
}

// An aligned joint can still transmit motion. Ignore velocity along a
// free axis so an idle slider or a centered bearing can stay asleep.
fn moving_support_load(
    ctx: &world::WorldRef, id: &str, class: &str, part: &str, attachments: [&str; 2], reversed: bool,
    dt: f64, idle_support_dt: &mut Option<f64>,
) -> bool {
    if !matches!(class, "PrismaticConstraint" | "CylindricalConstraint" | "HingeConstraint" | "BallSocketConstraint"
        | "RodConstraint" | "RopeConstraint" | "SpringConstraint" | "PlaneConstraint"
        | "UniversalConstraint" | "TorsionSpringConstraint")
        || !part_has_active_local_velocity(ctx, part)
    {
        return false;
    }
    let [att, other_att] = if reversed { [attachments[1], attachments[0]] } else { attachments };
    let Some((point, frame)) = read_attachment_world_frame(ctx, att) else { return false };
    let Some((origin, _)) = read_part_frame(ctx, part) else { return false };
    let (velocity, angular) = support_motion(ctx, part, origin, point);
    if non_zero_vec3(angular) && matches!(class, "HingeConstraint" | "CylindricalConstraint"
        | "BallSocketConstraint" | "UniversalConstraint" | "TorsionSpringConstraint") {
        let Some((_, other)) = read_attachment_world_frame(ctx, other_att) else { return false };
        let relative = if reversed { angular } else { scale3(angular, -1.) };
        // A free spin at the current sample can meet a cone or twist stop
        // later in the frame. Decode each joint only once for the sweep.
        let mut sweep = |limited: bool, test: &dyn Fn(&[f64; 9], &[f64; 9], bool) -> bool| {
            let steps = if limited {
                *idle_support_dt = Some(dt.max(MAX_SUBSTEP_DT));
                substep_count(dt)
            } else {
                1
            };
            let mut basis = frame;
            for step in 0..steps {
                if step != 0 {
                    advance_support(&mut basis, angular, None, dt / steps as f64);
                }
                let (a, b) = if reversed { (&other, &basis) } else { (&basis, &other) };
                if test(a, b, step != 0) { return true; }
            }
            false
        };
        let loaded = match class {
            "HingeConstraint" | "CylindricalConstraint" => {
                let spin = if class == "HingeConstraint" { cylinder::Spin::hinge(ctx, id) }
                    else { cylinder::Spin::read(ctx, id) };
                sweep(spin.has_stops(), &|a, b, later| {
                    spin.spin_load(a, b, relative) || (later && spin.wake(a, b))
                })
            }
            "TorsionSpringConstraint" => {
                let spring = torsion::Spring::read(ctx, id);
                sweep(true, &|a, b, later| {
                    spring.spin_load(a, b, relative) || (later && spring.wants_wake(a, b))
                })
            }
            _ => {
                let socket = physics_socket::Socket::read(ctx, id, class);
                sweep(socket.has_stops(), &|a, b, later| {
                    socket.spin_load(a, b, relative) || (later && socket.wants_wake(a, b))
                })
            }
        };
        if loaded { return true; }
    }
    match class {
        "PrismaticConstraint" | "CylindricalConstraint" => {
            let Some((tip, other)) = read_attachment_world_frame(ctx, other_att) else { return false };
            let rail = if reversed { other } else { frame };
            let axis = col0(&rail);
            let delta = if reversed { sub3(point, tip) } else { sub3(tip, point) };
            let relative = if reversed { velocity } else {
                scale3(add3(velocity, cross3(angular, delta)), -1.)
            };
            if non_zero_vec3(cross3(axis, relative))
                || (class == "PrismaticConstraint" && non_zero_vec3(angular)) {
                return true;
            }
            // A freely spinning cylinder can roll about an offset socket.
            // Translation may cancel its orbital speed only at the first
            // sample. Check subsequent virtual support poses before sleeping.
            if class == "CylindricalConstraint" && non_zero_vec3(angular) {
                *idle_support_dt = Some(dt.max(MAX_SUBSTEP_DT));
                let steps = substep_count(dt);
                if steps > 1 {
                    let linear = read_vec3_prop(ctx, part, "AssemblyLinearVelocity").unwrap_or_default();
                    let mut basis = frame;
                    let mut speed = velocity;
                    let mut offset = sub3(tip, point);
                    for _ in 1..steps {
                        let travel = advance_support(&mut basis, angular, Some((&mut speed, linear)), dt / steps as f64);
                        offset = sub3(offset, travel);
                        let (normal, motion) = if reversed {
                            (axis, speed)
                        } else {
                            (col0(&basis), add3(speed, cross3(angular, offset)))
                        };
                        if non_zero_vec3(cross3(normal, motion)) || len3(cross3(normal, offset)) > 1e-4 {
                            return true;
                        }
                    }
                }
            }
            let speed = dot3(relative, axis);
            if speed.abs() <= 1e-6 { return false; }
            if read_bool(ctx, id, "LimitsEnabled") == Some(true) {
                let a = read_number(ctx, id, "LowerLimit").unwrap_or(0.);
                let b = read_number(ctx, id, "UpperLimit").unwrap_or(5.);
                // With no transverse motion the coordinate changes at a
                // constant rate. Check the last sampled pose, not the end
                // of the frame, which has not been solved yet.
                *idle_support_dt = Some(dt.max(MAX_SUBSTEP_DT));
                let steps = substep_count(dt);
                let last = dt / steps as f64 * (steps - 1) as f64;
                let stop = slider::Stop::at(dot3(delta, axis) + speed * last, a.min(b), a.max(b));
                if stop.target(speed, 0.).is_some() { return true; }
            }
            match read_enum_val(ctx, id, "ActuatorType") {
                Some(1) => read_number_allow_inf(ctx, id, "MotorMaxForce").unwrap_or(0.) > 0.
                    && read_number_allow_inf(ctx, id, "MotorMaxAcceleration").unwrap_or(f64::INFINITY) > 0.,
                Some(2) => read_number_allow_inf(ctx, id, "ServoMaxForce").unwrap_or(0.) > 0.,
                _ => false,
            }
        }
        "TorsionSpringConstraint" => false,
        "HingeConstraint" | "BallSocketConstraint" | "UniversalConstraint" =>
            support_point_moves(ctx, part, velocity, angular, dt, idle_support_dt),
        _ => {
            let Some((tip, other)) = read_attachment_world_frame(ctx, other_att)
                else { return false };
            let delta = sub3(tip, point);
            let plane = class == "PlaneConstraint";
            // Translation alone cannot change a plane's normal or turn
            // tangential travel into a load, regardless of frame duration.
            if plane && angular == [0.; 3] {
                let normal = if reversed { col0(&other) } else { col0(&frame) };
                return dot3(velocity, normal).abs() > 1e-6;
            }
            let (lo, hi, driven, cones) = if plane {
                (0., 0., false, None)
            } else if class == "SpringConstraint" {
                let (lo, hi) = if read_bool(ctx, id, "LimitsEnabled") == Some(true) {
                    let lo = read_number(ctx, id, "MinLength").unwrap_or(0.).max(0.);
                    let hi = read_number(ctx, id, "MaxLength").unwrap_or(5.).max(lo);
                    (lo, hi)
                } else { (0., f64::INFINITY) };
                let driven = read_number_allow_inf(ctx, id, "MaxForce").unwrap_or(f64::INFINITY) > 0.
                    && (read_number(ctx, id, "Damping").unwrap_or(0.) > 0.
                        || read_number(ctx, id, "Stiffness").unwrap_or(0.) > 0.);
                (lo, hi, driven, None)
            } else {
                let length = read_number(ctx, id, "Length").unwrap_or(5.).max(0.);
                if class == "RodConstraint" {
                    (length, length, true, rod::limits(ctx, id))
                } else {
                    (0., length, physics_winch::Winch::read(ctx, id, length).is_some(), None)
                }
            };
            // Test the same virtual pin samples as the solver without
            // advancing the anchored part or waking a still-slack joint.
            // Single-step frames all sample the same initial pose.
            *idle_support_dt = Some(dt.max(MAX_SUBSTEP_DT));
            let steps = substep_count(dt);
            let h = dt / steps as f64;
            let linear = if steps > 1 && angular != [0.; 3] {
                read_vec3_prop(ctx, part, "AssemblyLinearVelocity").unwrap_or_default()
            } else { velocity };
            let mut offset = delta;
            let mut speed = velocity;
            let mut basis = frame;
            for step in 0..steps {
                if step > 0 {
                    let travel = advance_support(&mut basis, angular, Some((&mut speed, linear)), h);
                    offset = sub3(offset, travel);
                }
                if plane {
                    // Attachment0 owns the plane; only its angular velocity
                    // contributes to the normal speed at the opposite point.
                    let (normal, relative) = if reversed {
                        (col0(&other), speed)
                    } else {
                        (col0(&basis), add3(speed, cross3(angular, offset)))
                    };
                    if dot3(relative, normal).abs() > 1e-6
                        || (step > 0 && dot3(offset, normal).abs() > 1e-4)
                    {
                        return true;
                    }
                    continue;
                }
                let dist = len3(offset);
                let rate = if dist > 1e-6 {
                    -dot3(speed, offset) / dist
                } else if reversed { speed[1] } else { -speed[1] };
                if (hi == 0. && non_zero_vec3(speed))
                    || (step > 0 && (dist < lo - 1e-6 || dist > hi + 1e-6))
                    || (dist <= lo && lo > 0. && rate < -1e-6)
                    || (dist >= hi && rate > 1e-6)
                    || (driven && rate.abs() > 1e-6)
                {
                    return true;
                }
                if let Some(angles) = cones {
                    let fixed = usize::from(reversed);
                    let limits = [angles[fixed], angles[1 - fixed]];
                    let relative = scale3(add3(speed, cross3(angular, offset)), -1.);
                    if (step > 0 && rod::outside(offset, &basis, &other, limits))
                        || rod::cone_rate(offset, &basis, relative, limits[0]).1 > 1e-6
                        || rod::cone_rate(scale3(offset, -1.), &other, speed, limits[1]).1 > 1e-6
                    {
                        return true;
                    }
                }
            }
            false
        }
    }
}

// Remove the components of gravity supported by the distance stops and
// the fixed rod cone. Even a fully supported pivot may have an offset load.
fn distance_gravity_load(
    ctx: &world::WorldRef, id: &str, class: &str, part: &str,
    (base, frame): ([f64; 3], [f64; 9]), (tip, end): ([f64; 3], [f64; 9]), fixed: usize,
) -> bool {
    let delta = sub3(tip, base);
    let distance = len3(delta);
    let (lo, hi) = if class == "SpringConstraint" {
        if read_bool(ctx, id, "LimitsEnabled") != Some(true) { return true; }
        let lo = read_number(ctx, id, "MinLength").unwrap_or(0.).max(0.);
        (lo, read_number(ctx, id, "MaxLength").unwrap_or(5.).max(lo))
    } else {
        let length = read_number(ctx, id, "Length").unwrap_or(5.).max(0.);
        (if class == "RodConstraint" { length } else { 0. }, length)
    };
    let limits = if class == "RodConstraint" && hi > 1e-9 { rod::limits(ctx, id) } else { None };
    if hi > 1e-9 {
        if distance <= 1e-9 { return true; }
        let axis = scale3(delta, distance.recip());
        let radial = -axis[1];
        if lo != hi && ((radial > 1e-6 && distance < hi) || (radial < -1e-6 && distance > lo)) {
            return true;
        }
        let mut tangent = sub3([0., -1., 0.], scale3(axis, radial));
        if let Some(angles) = limits {
            let (normal, speed) = rod::cone_rate(delta, &frame, tangent, angles[fixed]);
            tangent = sub3(tangent, scale3(normal, speed.max(0.)));
        }
        if len3(tangent) > 1e-6 { return true; }
    }
    let Some(center) = geometry::assembly_center_for_motion(ctx, part) else { return false };
    let arm = sub3(center, tip);
    let mut torque = [arm[2], 0., -arm[0]];
    if let Some(angles) = limits {
        let back = scale3(delta, -1.);
        let (normal, speed) = rod::cone_rate(back, &end, cross3(torque, delta), angles[1 - fixed]);
        if speed > 0. {
            let blocked = normalize3(cross3(delta, normal));
            torque = sub3(torque, scale3(blocked, dot3(torque, blocked)));
        }
    }
    len3(torque) > 1e-4
}

// Gravity acts at the assembly center, which may be far from a welded hub.
// Joint stops use the motion of attachment 1 relative to attachment 0.
fn pivot_gravity_load(
    ctx: &world::WorldRef, id: &str, class: &str, part: &str, attachments: [&str; 2], reversed: bool,
) -> bool {
    let Some((p, a)) = read_attachment_world_frame(ctx, attachments[0]) else { return false };
    let Some((q, b)) = read_attachment_world_frame(ctx, attachments[1]) else { return false };
    if class == "PlaneConstraint" {
        let normal = col0(&a);
        // A nonhorizontal plane leaves a downhill component. On a level
        // plane the reaction acts through attachment 1 in either order,
        // not through the arbitrary origin of the plane.
        if normal[0].hypot(normal[2]) > 1e-6 { return true; }
        return geometry::assembly_center_for_motion(ctx, part)
            .is_some_and(|center| len3(cross3(sub3(center, q), normal)) > 1e-4);
    }
    if matches!(class, "SpringConstraint" | "RopeConstraint" | "RodConstraint") {
        let fixed = usize::from(reversed);
        let ends = [(p, a), (q, b)];
        return distance_gravity_load(ctx, id, class, part, ends[fixed], ends[1 - fixed], fixed);
    }
    let cylinder = class == "CylindricalConstraint";
    if cylinder || class == "PrismaticConstraint" {
        let axis = col0(&a);
        let downhill = if reversed { axis[1] } else { -axis[1] };
        if downhill.abs() > 1e-6 {
            if read_bool(ctx, id, "LimitsEnabled") != Some(true) { return true; }
            let lo = read_number(ctx, id, "LowerLimit").unwrap_or(0.);
            let hi = read_number(ctx, id, "UpperLimit").unwrap_or(5.);
            let station = dot3(sub3(q, p), axis);
            let stop = slider::Stop::at(station, lo.min(hi), lo.max(hi));
            if stop.target(downhill, 0.).is_none() { return true; }
        }
        if !cylinder { return false; }
    }
    let Some(center) = geometry::assembly_center_for_motion(ctx, part) else { return false };
    // A cylinder spins through attachment 1, even when the rail itself
    // moves and attachment 0 is several studs away from that pivot.
    let pivot = if reversed && !cylinder { p } else { q };
    let arm = if reversed { sub3(pivot, center) } else { sub3(center, pivot) };
    let torque = [arm[2], 0., -arm[0]];
    if len3(torque) <= 1e-4 { return false; }
    if cylinder || class == "HingeConstraint" {
        let drive = dot3(col0(&b), torque);
        if drive.abs() <= 1e-4 { return false; }
        let spin = if cylinder { cylinder::Spin::read(ctx, id) } else { cylinder::Spin::hinge(ctx, id) };
        return !spin.angular_stop(&a, &b).is_some_and(|stop| stop.blocks(drive));
    }
    physics_socket::Socket::read(ctx, id, class).gravity_load(&a, &b, torque)
}

fn mechanical_constraint_wants_wake(
    ctx: &world::WorldRef,
    id: &str,
    cls: &str,
    att0_id: &str,
    att1_id: &str,
) -> bool {
    if legacy_axis(cls) {
        return physics_joints::rotate_frames(ctx,id,att0_id,att1_id).is_some_and(|((p,r),(q,s))|
            len3(sub3(p,q)) > 1e-4 || cylinder::Spin::surface(ctx,id,cls,att0_id,None).wake(&r,&s));
    }
    if cls == "LineForce" {
        return physics_line::Line::read(ctx, id)
            .is_some_and(|line| line.wants_wake(ctx, att0_id, att1_id, || true));
    }
    let Some((p0, r0)) = read_attachment_world_frame(ctx, att0_id) else {
        return false;
    };
    let Some((p1, r1)) = read_attachment_world_frame(ctx, att1_id) else {
        return false;
    };
    let delta = sub3(p1, p0);
    let dist = len3(delta);
    match cls {
        "AnimationConstraint" => animation::Drive::read(ctx, id)
            .is_some_and(|drive| drive.wants_wake(p0, r0, p1, r1)),
        "TorsionSpringConstraint" => torsion::Spring::read(ctx, id).wants_wake(&r0, &r1),
        "PlaneConstraint" => dot3(delta, col0(&r0)).abs() > 1.0e-4,
        "BallSocketConstraint" | "UniversalConstraint" => dist > 1.0e-4
            || physics_socket::Socket::read(ctx, id, cls).wants_wake(&r0, &r1),
        "SpringConstraint" => {
            let stiffness = read_number(ctx, id, "Stiffness").unwrap_or(0.0).max(0.0);
            let free_len = read_number(ctx, id, "FreeLength").unwrap_or(1.0).max(0.0);
            let max_force = read_number_allow_inf(ctx, id, "MaxForce")
                .unwrap_or(f64::INFINITY)
                .max(0.0);
            let limits = read_bool(ctx, id, "LimitsEnabled").unwrap_or(false);
            let min_len = read_number(ctx, id, "MinLength").unwrap_or(0.0).max(0.0);
            let max_len = read_number(ctx, id, "MaxLength").unwrap_or(5.0).max(min_len);
            (stiffness > 0.0 && max_force > 0.0 && (dist - free_len).abs() > 1.0e-3)
                || (limits && (dist < min_len - 1.0e-3 || dist > max_len + 1.0e-3))
        }
        "RopeConstraint" => {
            let length = read_number(ctx, id, "Length").unwrap_or(5.0).max(0.0);
            dist > length + 1.0e-3 || physics_winch::Winch::read(ctx, id, length)
                .is_some_and(|motor| motor.wants_wake(dist))
        }
        "RodConstraint" => {
            let length = read_number(ctx, id, "Length").unwrap_or(5.0).max(0.0);
            (dist - length).abs() > 1.0e-3
                || rod::limits(ctx, id).is_some_and(|angles| rod::outside(delta, &r0, &r1, angles))
        }
        "HingeConstraint" => dist > 1e-4 || cylinder::Spin::hinge(ctx, id).wake(&r0, &r1),
        "PrismaticConstraint" | "CylindricalConstraint" => {
            if cls == "PrismaticConstraint" && r0.iter().zip(r1).any(|(a,b)| (a-b).abs() > 1e-4) {
                return true;
            }
            if cls == "CylindricalConstraint" && cylinder::Spin::read(ctx, id).wake(&r0, &r1) {
                return true;
            }
            let axis0 = normalize3(col0(&r0));
            let s = dot3(delta, axis0);
            let perp = sub3(delta, scale3(axis0, s));
            if len3(perp) > 1.0e-3 {
                return true;
            }
            let stop = if read_bool(ctx, id, "LimitsEnabled") == Some(true) {
                let a = read_number(ctx, id, "LowerLimit").unwrap_or(0.);
                let b = read_number(ctx, id, "UpperLimit").unwrap_or(5.);
                let (lo, hi) = (a.min(b), a.max(b));
                if s < lo - 1.0e-3 || s > hi + 1.0e-3 {
                    return true;
                }
                slider::Stop::at(s, lo, hi)
            } else {
                slider::Stop::Free
            };
            let act = read_enum_val(ctx, id, "ActuatorType").unwrap_or(0);
            if act == 1 {
                let max_f = read_number_allow_inf(ctx, id, "MotorMaxForce")
                    .unwrap_or(0.0)
                    .max(0.0);
                let vel = read_number(ctx, id, "Velocity").unwrap_or(0.0);
                if max_f > 0.0 && vel.abs() > 1.0e-5 && stop.permits(vel)
                    && read_number_allow_inf(ctx, id, "MotorMaxAcceleration").unwrap_or(f64::INFINITY) > 0.
                {
                    return true;
                }
            } else if act == 2 {
                let max_f = read_number_allow_inf(ctx, id, "ServoMaxForce")
                    .unwrap_or(0.0)
                    .max(0.0);
                let target = read_number(ctx, id, "TargetPosition").unwrap_or(0.0);
                if max_f > 0.0 && (target - s).abs() > 1.0e-3 && stop.permits(target - s)
                    && read_number_allow_inf(ctx, id, "Speed").unwrap_or(0.) > 0.
                    && read_number(ctx, id, "LinearResponsiveness").unwrap_or(18.) > 0.
                {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

// Walk the same ancestry as Attachment.WorldCFrame. A model or camera
// supplies a frame of its own, not a physical link to a part above it.
// Keep the common parent lookup borrowed and bound malformed ancestry.
fn attachment_owner<'a>(
    w: &'a world::World,
    att_id: &str,
    mut visit_parent: impl FnMut(&str),
) -> Option<std::borrow::Cow<'a, str>> {
    let (class, true, Some(mut id)) = w.nodes.ancestry_header(att_id)? else {
        return None;
    };
    if !world::class_is_a_pub(class, "Attachment") {
        return None;
    }
    for _ in 0..w.nodes.len().min(100_000) {
        let (class, true, parent) = w.nodes.ancestry_header(&id)? else {
            return None;
        };
        if world::class_is_a_pub(class, "BasePart") {
            // Terrain can own attachments. The world scan keeps its ID
            // for joint resolution but never creates a dynamic body for it.
            return Some(id);
        }
        if world::class_is_a_pub(class, "Attachment") {
            visit_parent(&id);
        } else if class == "Camera" || world::class_is_a_pub(class, "PVInstance") {
            return None;
        }
        id = parent?;
    }
    None
}

fn resolve_attachment_part(ctx: &world::WorldRef, att_id: &str) -> Option<String> {
    Some(attachment_owner(&ctx.borrow(), att_id, |_| {})?.into_owned())
}

#[derive(Clone, Copy, Debug)]
struct Aabb3 {
    min: [f64; 3],
    max: [f64; 3],
}

impl Aabb3 {
    fn voxel_region([lo, hi]: [[i32; 3]; 2]) -> Self {
        let scale = geometry::terrain_voxels::CELL_SIZE;
        Self {
            min: lo.map(|v| f64::from(v) * scale),
            max: hi.map(|v| (f64::from(v) + 1.) * scale),
        }
    }

    #[inline]
    fn from_center_extents(center: [f64; 3], ext: [f64; 3]) -> Self {
        Self {
            min: [center[0] - ext[0], center[1] - ext[1], center[2] - ext[2]],
            max: [center[0] + ext[0], center[1] + ext[1], center[2] + ext[2]],
        }
    }

    fn swept(mut self, delta: [f64; 3]) -> Self {
        for (i, d) in delta.into_iter().enumerate() {
            self.min[i] += d.min(0.);
            self.max[i] += d.max(0.);
        }
        self
    }

    #[inline]
    fn overlaps(&self, other: &Self, margin: f64) -> bool {
        self.min[0] <= other.max[0] + margin
            && self.max[0] >= other.min[0] - margin
            && self.min[1] <= other.max[1] + margin
            && self.max[1] >= other.min[1] - margin
            && self.min[2] <= other.max[2] + margin
            && self.max[2] >= other.min[2] - margin
    }
}

#[derive(Clone, Copy, Debug)]
struct SurfaceProps {
    density: f64,
    friction: f64,
    elasticity: f64,
    friction_weight: f64,
    elasticity_weight: f64,
    customized: bool,
}

impl Default for SurfaceProps {
    fn default() -> Self {
        Self {
            density: 0.7,
            friction: 0.3,
            elasticity: 0.0,
            friction_weight: 1.0,
            elasticity_weight: 1.0,
            customized: false,
        }
    }
}

#[derive(Clone, Copy)]
enum ColliderSurface {
    Default,
    Part(SurfaceId),
    Terrain(i32),
    Slot(u16, SurfaceId),
}

fn terrain_surface(slots: &[(Arc<str>, u8, ColliderSurface)], id: &str, material: i32, custom: u8) -> ColliderSurface {
    if !slots.is_empty() {
        let index = if custom != 0 { Some(custom) } else { geometry::terrain_materials::slot_for(material) };
        if let Some((_, _, surface)) = slots.iter().find(|(tid, slot, _)| Some(*slot) == index && tid.as_ref() == id) {
            return *surface;
        }
    }
    ColliderSurface::Terrain(material)
}

#[derive(Clone)]
struct StaticCollider {
    shape: u8,
    id: Arc<str>,
    character_ancestor: Option<CharacterId>,
    bounds: Aabb3,
    surface: ColliderSurface,
    can_touch: bool,
    can_collide: bool,
}

impl StaticCollider {
    fn passive(ctx: &world::WorldRef, id: &Arc<str>, bounds: Aabb3) -> Option<Self> {
        let (_, rotation) = read_part_frame(ctx, id)?;
        Some(Self {
            shape: precise::kind(ctx, id, &rotation),
            can_touch: true,
            can_collide: false,
            ..Self::terrain(id, bounds)
        })
    }

    fn terrain(id: &Arc<str>, bounds: Aabb3) -> Self {
        Self { id: id.clone(), character_ancestor: None, bounds, surface: ColliderSurface::Default, shape: 1,
            can_touch: false, can_collide: true }
    }

    fn voxel(id: &Arc<str>, bounds: Aabb3, surface: ColliderSurface, can_touch: bool, can_collide: bool) -> Self {
        Self { surface, can_touch, can_collide, ..Self::terrain(id, bounds) }
    }

    fn surface(&self, rows: &[SurfaceProps]) -> SurfaceProps {
        match self.surface {
            ColliderSurface::Default => SurfaceProps::default(),
            ColliderSurface::Part(id) | ColliderSurface::Slot(_, id) => rows[id.0 as usize],
            ColliderSurface::Terrain(code) => material_surface(code.into()),
        }
    }
}

/// Dynamic terrain cells follow the cached static faces. Adding one cell
/// must not clone all the walls and sensors in the world.
#[derive(Clone, Copy)]
struct Colliders<'a> {
    scene: &'a Scene,
    frozen: Option<&'a Scene>,
    terrain: &'a [StaticCollider],
    terrain_triggers: bool,
}

impl<'a> Colliders<'a> {
    fn nearby(self, area: Aabb3) -> impl Iterator<Item = (usize, &'a StaticCollider)> {
        let offset = self.scene.fixed.len();
        self.scene.nearby(area)
            .chain(self.frozen.into_iter().flat_map(move |s| s.nearby(area))
                .map(move |(i, col)| (offset + i, col)))
            .chain((offset + self.frozen.map_or(0, |s| s.fixed.len())..).zip(self.terrain))
    }

    fn is_empty(self) -> bool {
        self.scene.fixed.is_empty() && self.frozen.is_none() && self.terrain.is_empty()
    }

    fn has_triggers(self) -> bool {
        self.terrain_triggers || !self.scene.triggers.is_empty()
    }

    fn get(self, index: usize) -> &'a StaticCollider {
        if index < self.scene.fixed.len() {
            &self.scene.fixed[index]
        } else {
            let mut i = index - self.scene.fixed.len();
            if let Some(frozen) = self.frozen {
                if let Some(col) = frozen.fixed.get(i) {
                    return col;
                }
                i -= frozen.fixed.len();
            }
            &self.terrain[i]
        }
    }
}

#[derive(Clone)]
enum ConstraintEndpoint {
    Static {
        world_pos: [f64; 3],
        world_rot: [f64; 9],
        velocity: [f64; 3],
        angular: [f64; 3],
    },
    Assembly {
        asm_idx: usize,
        local_pos: [f64; 3],
        local_rot: [f64; 9],
    },
}

#[derive(Clone)]
enum ConstraintKind {
    Animation(Box<animation::Drive>),
    Torsion(torsion::Spring),
    Plane,
    Socket(physics_socket::Socket),
    Line(physics_line::Line),
    Spring {
        stiffness: f64,
        damping: f64,
        free_length: f64,
        max_force: f64,
        limits_enabled: bool,
        min_length: f64,
        max_length: f64,
    },
    Rope {
        length: f64,
        restitution: f64,
        winch: Option<physics_winch::Winch>,
    },
    Rod {
        length: f64,
        limits: Option<[f64; 2]>,
    },
    Hinge(Box<cylinder::Spin>),
    Prismatic {
        spin: Option<Box<cylinder::Spin>>,
        responsiveness: f64,
        actuator_type: i64,
        velocity: f64,
        speed: f64,
        motor_max_force: f64,
        motor_max_accel: f64,
        servo_max_force: f64,
        target_position: f64,
        limits_enabled: bool,
        lower_limit: f64,
        upper_limit: f64,
        restitution: f64,
    },
}

#[derive(Clone)]
struct MechanicalConstraintSpec {
    id: String,
    class: String,
    att0_id: String,
    att1_id: String,
    ep0: ConstraintEndpoint,
    ep1: ConstraintEndpoint,
    kind: ConstraintKind,
}

#[derive(Clone)]
struct TouchCandidate<'a> {
    shape: u8,
    can_collide: bool,
    id: &'a str,
    assembly_idx: u32, // One per assembly; bounded by the world node limit.
    bounds: Aabb3,
}

#[derive(Clone)]
enum MoverSpec {
    BodyVelocity {
        velocity: [f64; 3],
        max_force: [f64; 3],
        p: f64,
    },
    BodyPosition(Box<position::Servo>),
    BodyGyro {
        target_rot: [f64; 9],
        max_torque: [f64; 3],
        p: f64,
        d: f64,
    },
    Force {
        force: [f64;3],
        frame: velocity::Frame,
        location: Option<[f64;3]>,
    },
    BodyAngularVelocity {
        ang_vel: [f64; 3],
        max_torque: [f64; 3],
        p: f64,
    },
    LinearVelocity(velocity::Drive),
    AlignPosition(Box<align::Position>),
    AlignOrientation(Box<orientation::Drive>),
    AngularVelocity(velocity::Drive),
    Torque {
        torque:[f64;3],
        frame: velocity::Frame,
    },
}

// A single free part needs neither a member allocation nor a duplicate
// identity transform. Borrow the existing id and retain the actual size
// for sensors even when the collision box uses its minimum thickness.
#[derive(Clone, Copy)]
struct MemberView<'a> {
    shape: u8,
    id: &'a str,
    rel_pos: &'a [f64; 3],
    rel_rot: &'a [f64; 9],
    half_size: [f64; 3],
    can_touch: bool,
    can_collide: bool,
}

impl SimulatedAssembly {
    fn has_sensor(&self) -> bool {
        self.can_touch && (!self.can_collide || self.members.iter().any(|m| m.can_touch && !m.can_collide))
    }

    fn collision_half(&self) -> [f64; 3] {
        self.half_size.map(|n| n.max(0.05))
    }

    fn parts(&self) -> impl Iterator<Item = MemberView<'_>> {
        let root = self.members.is_empty().then_some(MemberView {
            shape: self.shape,
            id: &self.root_id,
            rel_pos: &[0.; 3],
            rel_rot: &IDENTITY_ROT,
            half_size: self.half_size,
            can_touch: self.can_touch,
            can_collide: self.can_collide,
        });
        root.into_iter()
            .chain(self.members.iter().map(|m| MemberView {
                shape: m.shape,
                id: &m.id,
                rel_pos: &m.rel_pos,
                rel_rot: &m.rel_rot,
                half_size: m.half_size,
                can_touch: m.can_touch,
                can_collide: m.can_collide,
            }))
    }
}

struct MemberInit {
    shape: u8,
    id: Arc<str>,
    rel_pos: [f64; 3],
    rel_rot: [f64; 9],
    half_size: [f64; 3],
    can_touch: bool,
    can_collide: bool,
}

type ExclusionPairs = HashMap<String, HashSet<String>>;

fn add_exclusion(ctx: &world::WorldRef, id: &str, pairs: &mut ExclusionPairs) {
    if read_bool(ctx, id, "Enabled") == Some(false) {
        return;
    }
    let (Some(a), Some(b)) = (read_ref(ctx, id, "Part0"), read_ref(ctx, id, "Part1")) else {
        return;
    };
    if a != b {
        pairs.entry(a.clone()).or_default().insert(b.clone());
        pairs.entry(b).or_default().insert(a);
    }
}

#[derive(Default)]
struct CollisionFilter {
    pairs: ExclusionPairs,
    groups: Option<geometry::PhysicsGroups>,
    filter_touches: bool,
}

#[derive(Clone, Copy)]
struct Excluded<'a> {
    id: &'a str,
    pairs: Option<&'a HashSet<String>>,
    groups: Option<&'a geometry::PhysicsGroups>,
}

impl Excluded<'_> {
    fn contains(self, other: &str) -> bool {
        self.pairs.is_some_and(|p| p.contains(other))
            || self.groups.is_some_and(|g| g.excludes(self.id, other))
    }
}

impl CollisionFilter {
    fn read(ctx: &world::WorldRef, root: &str) -> Self {
        let groups = geometry::PhysicsGroups::read(ctx, root);
        Self {
            filter_touches: groups.is_some() && read_bool(ctx, root, "TouchesUseCollisionGroups") == Some(true),
            groups,
            ..Default::default()
        }
    }

    fn rules(&self) -> geometry::GroupRules {
        geometry::PhysicsGroups::rules(self.groups.as_ref(), self.filter_touches)
    }

    fn is_empty(&self) -> bool {
        self.groups.is_none() && self.pairs.is_empty()
    }

    fn get<'a>(&'a self, id: &'a str) -> Option<Excluded<'a>> {
        let pairs = self.pairs.get(id);
        (pairs.is_some() || self.groups.is_some()).then_some(Excluded {
            id, pairs, groups: self.groups.as_ref(),
        })
    }
}

struct SimulatedAssembly {
    shape: u8,
    local_mesh: Option<Box<precise::MovingMeshes>>,
    inertia: Option<Box<geometry::assembly_inertia::Inertia>>,
    root_id: Arc<str>,
    character_id: Option<CharacterId>,
    humanoid_id: Option<String>,
    step_start: [f64; 3],
    // Vertical speed without support forces at the end of this substep.
    freefall_y: f64,
    arcs: Option<Box<Vec<spin::ArcStep>>>,
    walk_target: bool,
    // Recomputed after angular integration, once per substep rather than
    // twice for each pair. Pair resolution changes position, not rotation.
    step_extents: [f64; 3],
    pos: [f64; 3],
    rot: [f64; 9],
    lin_vel: [f64; 3],
    ang_vel: [f64; 3],
    half_size: [f64; 3],
    foot_clearance: f64,
    mass: f64,
    surface: SurfaceProps,
    can_collide: bool,
    can_touch: bool,
    grounded: bool,
    // Pair separation can reach a sleeper outside the initial velocity sweep.
    shifted_by_contact: bool,
    floor_index: Option<usize>,
    other_supports: Option<Rc<[Arc<str>]>>,
    // Dynamic support assembly and single contact member, if known.
    resting_on: Option<(usize, Option<usize>)>,
    was_grounded: bool,
    humanoid_flying: bool,
    humanoid_physics_state: bool,
    controller_driven: bool,
    humanoid_walk_vel: Option<[f64; 2]>,
    walk: Option<Box<physics_walk::Walk>>,
    horizontal_drive: bool,
    split_gravity: bool,
    joint_count: u8,
    movers: Vec<MoverSpec>,
    members: Vec<MemberInit>,
}

#[allow(clippy::too_many_arguments)]
fn run_simulation(
    lua: &Lua,
    ctx: &world::WorldRef,
    state_rc: &Rc<RefCell<LocalPhysicsState>>,
    world_root_id: &str,
    dt: f64,
    explicit_call: bool,
    filter_parts: Option<&HashSet<String>>,
) -> mlua::Result<()> {
    let gravity = read_gravity(ctx, world_root_id);
    let start_time = if ctx.borrow().nodes.class_name(world_root_id) == Some("Workspace") {
        let mut state = state_rc.borrow_mut();
        let start = state.workspace_time;
        state.workspace_time += dt;
        start
    } else { 0. };
    let full_gravity = explicit_call || state_rc.borrow().full_gravity_enabled;
    let excluded = if explicit_call {
        None
    } else {
        live_detached_character_root(ctx, &state_rc.borrow())
    };
    let excluded_root = excluded.as_ref().and_then(|e| e.root_id.as_deref());
    let excluded_hum = excluded.as_ref().and_then(|e| e.humanoid_id.as_deref());

    // Build rigid connectivity graph (cached by `joint_graph` when topology hasn't changed).
    let graph = joint_graph::Graph::build(ctx, joint_graph::Scope::Rigid)?;

    // Gather descendants of `world_root_id` efficiently.
    let scan = workspace_scan(ctx, state_rc, world_root_id);
    LOCAL_SIMULATION_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    { state_rc.borrow_mut().runs += 1; }
    let root_set = &scan.set;

    // Map Humanoids under `world_root_id` by their resolved character root part.
    let mut humanoid_by_root: HashMap<String, (String, String)> = HashMap::new();
    // Passive rigs use normal part physics, but their sleeping record still
    // watches the Humanoid so enabling evaluation wakes the controller.
    let mut passive_rigs = HashMap::new();
    for id in &scan.humanoids {
        if excluded_hum == Some(&**id) {
            continue;
        }
        let Some(char_id) = ctx.borrow().nodes.live_parent(id) else {
            continue;
        };
        if !world::is_a(ctx, &char_id, "Model") {
            continue;
        }
        let active = full_gravity
            || state_rc.borrow().active_humanoids.contains_key(&**id)
            || humanoid_has_local_intent(ctx, id);
        let water_wake = !active && state_rc.borrow().water.present()
            && ctx.borrow().nodes.server_owned(id) == Some(false);
        if !active && !water_wake {
            continue;
        }
        if let Some(hrp) = resolve_character_root(ctx, &char_id, Some(id), None) {
            if water_wake && !state_rc.borrow().active_roots.contains(&hrp) {
                continue;
            }
            if filter_parts.is_none_or(|f| f.contains(&hrp)) {
                // Without automatic evaluation the rig is an ordinary assembly:
                // no hip clearance, floor sensors, forced collision or drive.
                // A scripted state still produces local events.
                let dead = read_humanoid_state(ctx, id) == 15;
                if dead || !humanoid_state::evaluates(ctx, id) {
                    let mut expired = None;
                    let pending = {
                        let mut st = state_rc.borrow_mut();
                        st.active_roots.insert(hrp.clone());
                        passive_rigs.insert(hrp, id.as_ref());
                        st.active_humanoids.get_mut(&**id).and_then(|ctrl| {
                            expired = advance_move_timeout(ctrl, dt);
                            ctrl.initialized = false;
                            ctrl.sampled_floor = false;
                            ctrl.floor_velocity = [0.; 3];
                            ctrl.loose_support = None;
                            ctrl.grip = None;
                            ctrl.sliding = false;
                            ctrl.last_speed = -1.;
                            ctrl.pending_state.take()
                        })
                    };
                    if let Some(next) = pending.filter(|_| !dead) {
                        emit_humanoid_state_change(lua, ctx, id, next)?;
                    }
                    if let Some(sequence) = expired {
                        crate::rust_host::movement::finish_local_walk(ctx, id, sequence)?;
                        clear_walk_input(ctx, id);
                        signals::fire(lua, ctx, id, "MoveToFinished",
                            MultiValue::from_vec(vec![Value::Boolean(false)]))?;
                    }
                    continue;
                }
                humanoid_by_root.insert(hrp, (id.to_string(), char_id));
            }
        }
    }

    // Index active movers, mechanical constraints, and NoCollisionConstraints.
    let mut movers_by_part: HashMap<String, Vec<MoverSpec>> = HashMap::new();
    let mut controllers = Vec::new();
    let mut drive_count = 0;
    let mut drive_references = 0;
    let mut joints = Vec::new();
    let mut no_collide = CollisionFilter::read(ctx, world_root_id);
    let mut mech_woken_parts = HashSet::<String>::new();
    let mut has_positions = false;
    let mut readings = Vec::new();

    for (id, cls) in &scan.controls {
        let cls = *cls;
        if cls == "ControllerManager" {
            if explicit_call || controller::local(ctx, id) {
                if let Some(drive) = controller::Drive::read(lua, ctx, id)? {
                    if excluded_root != Some(drive.root.as_str()) && root_set.contains_key(drive.root.as_str()) {
                        mech_woken_parts.insert(drive.root.clone());
                        controllers.push(drive);
                    }
                }
            }
            continue;
        }
        // Explicit steps integrate the requested snapshot bodies, including
        // their unedited controls. Automatic steps leave remote controls
        // passive. NoCollisionConstraint filters apply in either mode.
        if !explicit_call && cls != "NoCollisionConstraint" {
            let w = ctx.borrow();
            if w.nodes.server_owned(id) == Some(true) && w.nodes.local_revision(id).unwrap_or(0) == 0 {
                continue;
            }
        }
        if MOVER_CLASSES.contains(&cls) {
            if let Some((target_part, mut spec, sockets)) = build_mover_spec(ctx, id, cls, |p| root_set.contains_key(p)) {
                if !cls.starts_with("Body") {
                    if let Some(frame) = spec.frame_mut() {
                        frame.slot = readings.len();
                        readings.push((loads::Binding {
                            id: id.clone(),
                            first: root_set[target_part.as_str()],
                            second: frame.reference_part().map(|part| root_set[part]),
                            sockets: sockets.map(|att| att.and_then(|a| ctx.borrow().nodes.shared_id(&a))),
                        }, loads::Sample::default()));
                    }
                }
                has_positions |= matches!(spec, MoverSpec::BodyPosition(_));
                drive_count += usize::from(matches!(spec, MoverSpec::BodyVelocity { .. }
                    | MoverSpec::BodyGyro { .. } | MoverSpec::BodyAngularVelocity { .. }
                    | MoverSpec::BodyPosition(_)
                    | MoverSpec::LinearVelocity(_) | MoverSpec::AngularVelocity(_)
                    | MoverSpec::AlignPosition(_) | MoverSpec::AlignOrientation(_)));
                if let Some(drive) = spec.frame() {
                    drive_references += usize::from(drive.has_reference());
                    if let Some(other) = drive.reaction_part() {
                        mech_woken_parts.insert(other.to_owned());
                    }
                }
                movers_by_part.entry(target_part).or_default().push(spec);
            }
        } else if cls == "NoCollisionConstraint" {
            add_exclusion(ctx, id, &mut no_collide.pairs);
        } else if MECHANICAL_CONSTRAINT_CLASSES.contains(&cls) {
            if read_bool(ctx, id, "Enabled") != Some(false) {
                let Some(joint) = JointInputs::read(ctx, id, cls, &scan) else { continue };
                if !full_gravity && mechanical_constraint_wants_wake(
                    ctx, id, cls, &joint.att0, &joint.att1,
                ) {
                    mech_woken_parts.insert(joint.part0.to_owned());
                    if receives_reaction(ctx, id, cls) {
                        mech_woken_parts.insert(joint.part1.to_owned());
                    }
                }
                joints.push(joint);
            }
        }
    }

    let scene = sample_scene(ctx, &scan, &mut state_rc.borrow_mut());
    let sampled_epoch = ctx.borrow().nodes.epoch();
    let mut touch_candidates = Vec::<TouchCandidate>::new();
    let mut unanchored_candidates = Vec::<&str>::new();
    let mut passive_parts = Vec::<&DynamicPart>::new();
    let mut sparse_terrain_ids = scene.sparse.clone();
    let has_contacts = state_rc.borrow().active_touches.contains_key(world_root_id);

    for part in &scene.dynamic {
        let id = scan.parts[part.index].as_ref();
        if excluded_root == Some(id) {
            continue;
        }
        let wants_step = filter_parts.is_none_or(|filter| filter.contains(id))
            && (full_gravity
                || state_rc.borrow().active_roots.contains(id)
                || movers_by_part.contains_key(id)
                || mech_woken_parts.contains(id)
                || humanoid_by_root.contains_key(id)
                || part.moving(ctx, id));
        if wants_step {
            unanchored_candidates.push(id);
        } else {
            passive_parts.push(part);
        }
    }

    if !full_gravity && !joints.is_empty() && !passive_parts.is_empty() {
        wake_connected(ctx, &joints, &scan, &scene, &graph, excluded_root,
            &mut unanchored_candidates, &mut passive_parts);
    }

    let assembly_limit = if explicit_call {
        MAX_EXPLICIT_PARTS
    } else if unanchored_candidates.len() <= MAX_SIMULATED_ASSEMBLIES
        && state_rc.borrow().sleeping.is_empty() {
        MAX_SIMULATED_ASSEMBLIES
    } else {
        automatic_capacity(dt)
    };
    // Resume at the first deferred candidate. Preserve normal world order
    // when all bodies fit, and never let a filtered manual step consume a turn.
    let mut start = 0;
    if !explicit_call {
        let mut state = state_rc.borrow_mut();
        if unanchored_candidates.len() > assembly_limit {
            start = state.auto_cursor % unanchored_candidates.len();
            unanchored_candidates.rotate_left(start);
        }
        state.auto_cursor = 0;
    }
    let active_count = unanchored_candidates.len();

    // Sleeping boxes are still solid. Include nearby ones in the dynamic
    // solve (after the active candidates, to keep their priority). Untouched
    // snapshot parts remain passive, as do bodies omitted by an explicit filter.
    if !explicit_call && !unanchored_candidates.is_empty() && !state_rc.borrow().sleeping.is_empty() {
        let state = state_rc.borrow();
        let paths: Vec<_> = unanchored_candidates.iter().take(assembly_limit)
            .filter_map(|id| {
                // A non-blocking trigger can report overlap without
                // turning a sleeping stack back into a dynamic load.
                let rider = humanoid_by_root.get(*id);
                if rider.is_none() && read_bool(ctx, id, "CanCollide") == Some(false) {
                    return None;
                }
                let mut bounds = part_world_aabb(ctx, id)?;
                // A Humanoid collides through the controller, even when
                // its root itself is non-collidable. Sweeping only the root
                // misses a sleeping support until the feet are below it.
                if let Some((hid, character)) = rider {
                    bounds.min[1] -= compute_humanoid_foot_clearance(ctx, hid, character);
                }
                let mut velocity = read_vec3_prop(ctx, id, "AssemblyLinearVelocity").unwrap_or_default();
                velocity[1] -= gravity * dt;
                for (i, v) in velocity.iter().enumerate() {
                    bounds.min[i] += (v * dt).min(0.);
                    bounds.max[i] += (v * dt).max(0.);
                }
                Some(bounds)
            }).collect();
        let mut hit = HashSet::new();
        for part in &passive_parts {
            let id = scan.parts[part.index].as_ref();
            let Some(body) = state.sleeping.get(id) else { continue };
            if body.humanoid.is_none() && paths.iter().any(|p| p.overlaps(&body.bounds, TOUCH_MARGIN)) {
                hit.insert(id.to_owned());
            }
        }
        include_sleeping_stack(&state.sleeping, &mut hit);
        passive_parts.retain(|part| {
            let id = scan.parts[part.index].as_ref();
            if hit.remove(id) {
                unanchored_candidates.push(id);
                false
            } else {
                true
            }
        });
    }

    // Add nearby solid 4x4x4 sparse Terrain voxels as static colliders when active parts exist.
    if !unanchored_candidates.is_empty() {
        let terrain_candidates: Vec<String> = {
            let w = ctx.borrow();
            w.nodes
                .class_ids("Terrain")
                .into_iter()
                .filter(|tid| {
                    w.nodes.is_live(tid)
                        && w.nodes.live_parent_str(tid).as_deref() == Some(world_root_id)
                })
                .collect()
        };
        for tid in terrain_candidates {
            if !sparse_terrain_ids.iter().any(|id| **id == tid)
                && (read_bool(ctx, &tid, "CanCollide") != Some(false)
                    || read_bool(ctx, &tid, "CanTouch") != Some(false))
                && (geometry::terrain_has_sparse_voxels(ctx, &tid)
                    || geometry::terrain_voxels::water::present(ctx, &tid))
            {
                sparse_terrain_ids.push(tid.into());
            }
        }
    }
    let mut water = physics_water::Water::new(ctx, &sparse_terrain_ids);
    let water_only = water.is_some() && sparse_terrain_ids.len() == 1
        && geometry::terrain_voxels::water::only_water(ctx, &sparse_terrain_ids[0]);
    let sample_solid = !water_only && !sparse_terrain_ids.is_empty();
    let mut terrain = compound::TerrainSweep {
        slots: &scene.terrain_slots,
        terrain: &sparse_terrain_ids, wet: water.is_some(), dt, gravity,
        seen: HashSet::new(), cells: Vec::new(), has_triggers: false,
    };

    // Decide which rigid groups fit before sampling the temporary colliders.
    // A deferred body can have welded children already in passive_parts.
    let mut selected = HashSet::<&str, foldhash::fast::RandomState>::default();
    let mut deferred = HashSet::<&str, foldhash::fast::RandomState>::default();
    if !explicit_call && unanchored_candidates.len() > assembly_limit {
        let mut groups = 0;
        let mut deferred_active = 0;
        let mut resume = None;
        for (rank, &id) in unanchored_candidates.iter().enumerate() {
            if selected.contains(id) {
                continue;
            }
            if groups < assembly_limit {
                if graph.incident.contains_key(id) {
                    let _ = graph.connected_ids(id, &mut selected);
                }
                groups += 1;
                continue;
            }
            if rank < active_count {
                resume.get_or_insert(rank);
                deferred_active += 1;
            }
            if graph.incident.contains_key(id) {
                let _ = graph.connected_ids(id, &mut deferred);
            }
            deferred.insert(id);
            if let Some(part) = scene.moving_part(root_set, id) {
                passive_parts.push(part);
            }
        }
        if let Some(rank) = resume {
            let mut state = state_rc.borrow_mut();
            state.auto_cursor = (start + rank) % active_count;
            state.auto_throttle = Some(state.auto_throttle.unwrap_or(1.)
                * (active_count - deferred_active) as f64 / active_count as f64);
        }
        unanchored_candidates.retain(|id| !deferred.contains(id));
    }

    // Freeze omitted or deferred bodies for this step only. Keep their
    // broad phase separate so the cached scene and its indices stay valid.
    let mut frozen = None;
    if (filter_parts.is_some() || !deferred.is_empty())
        && !passive_parts.is_empty() && !unanchored_candidates.is_empty() {
        if filter_parts.is_some() {
            for &id in &unanchored_candidates {
                if graph.incident.contains_key(id) && !selected.contains(id) {
                    let _ = graph.connected_ids(id, &mut selected);
                }
            }
        }
        let mut state = state_rc.borrow_mut();
        passive_parts.retain(|&part| {
            let id = &scan.parts[part.index];
            if !explicit_call && !deferred.contains(id.as_ref()) {
                return true;
            }
            if selected.contains(id.as_ref()) {
                return false;
            }
            // Nonblocking sensors already have a reusable passive index.
            if !DynamicPart::contact_flags(ctx, id, Some(part)).0 {
                return true;
            }
            if let Some(col) = fixed_part(ctx, &scan, id, &mut state.surfaces) {
                if !col.can_collide {
                    return true;
                }
                if col.shape & precise::MESH != 0 {
                    scene.meshes.borrow_mut().forget(id);
                }
                frozen.get_or_insert_with(Scene::default).fixed.push(col);
            }
            false
        });
        if let Some(frozen) = frozen.as_mut().filter(|s| s.fixed.len() > FIXED_BLOCK) {
            frozen.blocks = frozen.fixed.chunks(FIXED_BLOCK).map(Scene::block_bounds).collect();
        }
    }
    let frozen = frozen.as_ref();
    drop(selected);
    drop(deferred);

    // Group unanchored candidates into rigid welded assemblies.
    let mut nearby = physics_walk::Nearby::default();
    nearby.water = water.as_ref().map(|w| w.terrain);
    let surface_rows = state_rc.borrow().surfaces.rows.clone();
    let mut visited_members = HashSet::<String>::new();
    let mut goal_parts = Vec::new();
    let mut deadlines = Vec::new();
    let mut assemblies = if graph.incident.is_empty() {
        Vec::with_capacity(unanchored_candidates.len().min(assembly_limit))
    } else {
        Vec::new()
    };

    for &cand_id in &unanchored_candidates {
        if visited_members.contains(cand_id) {
            continue;
        }
        if assemblies.len() >= assembly_limit {
            break;
        }
        let mut connected = graph.connected(cand_id, true).unwrap_or_default();
        connected.retain(|m| root_set.contains_key(m.as_str()));
        for m in &connected {
            visited_members.insert(m.clone());
        }
        let count = connected.len() + 1;
        let component = || std::iter::once(cand_id).chain(connected.iter().map(String::as_str));
        // A loose candidate already passed the filter and Anchored check
        // in the current sample. A Humanoid callback may have edited it.
        if (count > 1 || ctx.borrow().nodes.epoch() != sampled_epoch)
            && component()
                .any(|m| excluded_root == Some(m) || read_bool(ctx, m, "Anchored").unwrap_or(true))
        {
            continue;
        }
        if filter_parts.is_some_and(|filter| !component().any(|m| filter.contains(m))) {
            continue;
        }
        let hum_info = component().find_map(|m| {
            humanoid_by_root
                .get(m)
                .map(|(h, c)| (m, h.clone(), c.clone()))
        });
        let chosen;
        let root_part = if let Some((hrp, _, _)) = &hum_info {
            *hrp
        } else if connected.is_empty() {
            cand_id
        } else {
            chosen = choose_assembly_root(ctx, cand_id, &connected);
            chosen.as_str()
        };

        let local = world::local_fields(&ctx.borrow(), root_part).and_then(|f| f.motion_inputs());
        let ((root_pos, root_rot), size, lin_vel, ang_vel) = if let Some(inputs) = local {
            inputs
        } else {
            let Some(frame) = read_part_frame(ctx, root_part) else { continue };
            let Some(size) = read_part_size(ctx, root_part) else { continue };
            (frame, Some(size),
                read_vec3_prop(ctx, root_part, "AssemblyLinearVelocity").unwrap_or([0.; 3]),
                read_vec3_prop(ctx, root_part, "AssemblyAngularVelocity").unwrap_or([0.; 3]))
        };
        let Some(root_size) = size
            .filter(|s| s.iter().all(|c| c.is_finite() && *c >= 0.))
            .or_else(|| read_part_size(ctx, root_part))
        else {
            continue;
        };
        let root_half = [
            (root_size[0] * 0.5).max(0.05),
            (root_size[1] * 0.5).max(0.05),
            (root_size[2] * 0.5).max(0.05),
        ];

        let inv_root = (count > 1).then(|| invert_frame(root_pos, root_rot));
        // A reentrant callback can change inputs after this scene was
        // sampled. Only reuse (or populate) entries for a current sample.
        let current = ctx.borrow().nodes.epoch() == sampled_epoch;
        let (root_id, &slot) = root_set.get_key_value(root_part).expect("root in WorldRoot");
        let root_cache = if current { scene.moving_slot(slot) } else { None };
        let root_surface = DynamicPart::surface(ctx, root_part, root_cache);
        let root_shape = DynamicPart::shape(ctx, root_part, root_cache);
        let mut total_mass = 0.0;
        let need_inertia = count > 1
            || movers_by_part
                .get(root_part)
                .is_some_and(|ms| ms.iter().any(MoverSpec::needs_inertia))
            || (ang_vel != [0.; 3] && root_shape != 0
                && !(root_shape == 1 && root_size[0] == root_size[1] && root_size[1] == root_size[2]
                    && !geometry::assembly_inertia::is_mesh(ctx, root_part)));
        let mut inertia = need_inertia.then(geometry::assembly_inertia::Accumulator::default);
        let mut combined_movers = Vec::new();
        let mut members = if count > 1 {
            Vec::with_capacity(count)
        } else {
            Vec::new()
        };
        let mut root_can_touch = false;
        let mut any_can_collide = false;

        for m in component() {
            let cached = if m == root_part { root_cache }
                else if current { scene.moving_part(root_set, m) }
                else { None };
            let (can_collide, can_touch) = DynamicPart::contact_flags(ctx, m, cached);
            any_can_collide |= can_collide;
            let m_size = if m == root_part {
                root_size
            } else {
                read_part_size(ctx, m).unwrap_or([2.0, 1.0, 2.0])
            };
            let mut part_mass = 0.;
            if m == root_part || read_bool(ctx, m, "Massless") != Some(true) {
                let known = cached.map_or(0., |part| part.mass.get());
                part_mass = if known > 0. {
                    known
                } else {
                    let mass =
                        estimate_part_mass(ctx, m, m_size, (m == root_part).then_some(root_surface));
                    if let Some(part) = cached {
                        part.mass.set(mass);
                    }
                    mass
                };
                total_mass += part_mass;
            }
            let frame = if m == root_part {
                Some((root_pos, root_rot))
            } else {
                read_part_frame(ctx, m)
            };
            if let Some((mp, mr)) = frame {
                if sample_solid && (can_collide || can_touch || (hum_info.is_some() && m == root_part)) {
                    terrain.sample(ctx, mp, mr, m_size, lin_vel);
                }
                let (rel_pos, rel_rot) = match inv_root {
                    Some(inv) if m != root_part => compose_frame(inv.0, inv.1, mp, mr),
                    _ => ([0.; 3], IDENTITY_ROT),
                };
                if part_mass > 0. {
                    if let Some(acc) = &mut inertia {
                        let shape = geometry::part_mass_properties::shape(ctx, m).unwrap_or(1);
                        if acc.add((ctx, m), part_mass, m_size, shape, rel_pos, rel_rot).is_err() {
                            inertia = None;
                        }
                    }
                }
                if let Some(mut ms) = movers_by_part.remove(m) {
                    if m != root_part {
                        for mover in &mut ms {
                            mover.rebase(rel_pos, rel_rot);
                        }
                    }
                    if combined_movers.is_empty() {
                        combined_movers = ms;
                    } else {
                        combined_movers.extend(ms);
                    }
                }
                root_can_touch |= can_touch;
                if count > 1 {
                    members.push(MemberInit {
                        shape: DynamicPart::shape(ctx, m, cached),
                        id: root_set
                            .get_key_value(m)
                            .expect("member in WorldRoot")
                            .0
                            .clone(),
                        rel_pos,
                        rel_rot,
                        half_size: scale3(m_size, 0.5),
                        can_touch,
                        can_collide,
                    });
                }
            }
        }
        let mass = total_mass.max(1.0e-12);

        let mut foot_clearance = 0.0;
        let mut character_id = None;
        let mut humanoid_id = None;
        let mut humanoid_flying = false;
        let mut humanoid_physics_state = false;
        let mut humanoid_walk_vel = None;
        let mut walk = None;
        let mut was_grounded;
        let mut adj_lin_vel = lin_vel;

        if let Some((_, hid, cid)) = hum_info {
            any_can_collide = true;
            foot_clearance = compute_humanoid_foot_clearance(ctx, &hid, &cid);
            let pending_state = state_rc
                .borrow_mut()
                .active_humanoids
                .entry(hid.clone())
                .or_default()
                .pending_state
                .take();
            if let Some(next_st) = pending_state {
                state_rc.borrow_mut().local_owned_humanoids.insert(hid.clone());
                emit_humanoid_state_change(lua, ctx, &hid, next_st)?;
            }
            let cur_state = read_humanoid_state(ctx, &hid);
            humanoid_flying = cur_state == 6;
            humanoid_physics_state = cur_state == 16;
            character_id = scan.characters.get(cid.as_str()).copied();
            let settings = physics_walk::Settings::read(ctx, &hid, cur_state, gravity);
            let walking = matches!(cur_state, 3 | 4 | 5 | 7 | 8 | 12)
                && combined_movers.is_empty()
                && settings.enabled && !settings.stopped;
            let can_swim = walking && water.is_some() && read_humanoid_state_enabled(ctx, &hid, 4);
            let move_finished: Option<(u64, bool)>;
            let jumped;
            {
                let mut st = state_rc.borrow_mut();
                st.local_owned_humanoids.insert(hid.clone());
                let ctrl = st.active_humanoids.entry(hid.clone()).or_default();
                if ctrl.floor_world.as_deref() != Some(world_root_id)
                    || (ctrl.sampled_floor && ctrl.sample_position != root_pos.map(|x| x as f32))
                    || (ctrl.sampled_floor && ctrl.grounded
                        && (ctrl.sample_clearance != foot_clearance as f32
                            || ctrl.sample_slope_cos != settings.params.max_slope_cos as f32))
                {
                    ctrl.floor_world = ctx.borrow().nodes.shared_id(world_root_id);
                    ctrl.initialized = false;
                    ctrl.sampled_floor = false;
                    ctrl.floor_velocity = [0.; 3];
                    ctrl.loose_support = None;
                    ctrl.loose_turn = Default::default();
                    ctrl.grip = None;
                    ctrl.sliding = false;
                }
                let initially_grounded = if !ctrl.initialized || settings.jump {
                    let colliders = Colliders { scene: &scene, frozen, terrain: &terrain.cells, terrain_triggers: terrain.has_triggers };
                    let floor = nearby.standing(ctx, colliders, root_pos, root_half, foot_clearance,
                        character_id, &settings.params, |id| !no_collide.is_empty() && component().any(|m|
                            no_collide.get(m).is_some_and(|ids| ids.contains(id))));
                    // The pair solver runs after takeoff. A platform may have
                    // changed motion, rotated out from under the feet, or
                    // disappeared since the previous pair was solved.
                    let mut loose = None;
                    if let Some(previous) = ctrl.loose_support.as_deref().filter(|_| settings.jump) {
                        if let Some((hit, point)) = floor_probe(ctx, &hid, cid.clone(), root_part, false)? {
                            // A seam can change the supporting member without
                            // changing the rigid assembly carrying the rider.
                            let contact: &str = hit.id.as_ref();
                            let feet = root_pos[1] - root_half[1] - foot_clearance;
                            if point[1] - feet <= 0.25 && (previous == contact
                                || graph.connected_ids(previous, &mut HashSet::default())?.contains(&contact))
                            {
                                loose = Some(support_velocity(ctx, contact, point));
                            }
                        }
                    }
                    if let Some(base) = loose.or(floor) {
                        ctrl.floor_velocity = base;
                    }
                    loose.is_some() || floor.is_some() || (!settings.jump && ctrl.loose_support.as_deref().is_some_and(|id| {
                        // Loose assemblies are solved in pairs, outside the static
                        // floor query. A stale contact must not enable a midair jump.
                        in_world_root(&ctx.borrow(), id, world_root_id)
                            && read_bool(ctx, id, "Anchored") == Some(false)
                            && read_bool(ctx, id, "CanCollide") == Some(true)
                            && !component().any(|m| no_collide.get(m).is_some_and(|ids| ids.contains(id)))
                            && part_world_aabb(ctx, id).is_some_and(|b| {
                                (-0.25..=crate::humanoid_motion::LAND_TOLERANCE)
                                    .contains(&(root_pos[1] - root_half[1] - foot_clearance - b.max[1]))
                                    && [0, 2].into_iter().all(|i| root_pos[i] + root_half[i] > b.min[i]
                                        && root_pos[i] - root_half[i] < b.max[i])
                            })
                    }))
                } else {
                    ctrl.grounded
                };
                if !ctrl.initialized {
                    ctrl.initialized = true;
                    ctrl.grounded = initially_grounded;
                }
                was_grounded = ctrl.grounded;
                let swim_goal = can_swim && ctrl.move_to.is_some() && water.as_ref().is_some_and(|w| {
                    physics_water::deep_enough(cur_state, w.depth(ctx, root_pos, root_half))
                });
                let remaining = ctrl.move_to.as_ref().map_or(dt, |goal|
                    (MOVE_TO_TIMEOUT_SECONDS - goal.elapsed).clamp(0., dt));
                let (walk_vel, jump_v, finished) = prepare_humanoid_controls(
                    ctx,
                    &hid,
                    ctrl,
                    root_pos,
                    gravity,
                    dt,
                    initially_grounded || cur_state == 12,
                    swim_goal,
                    walking && remaining > 0.,
                    &settings,
                );
                humanoid_walk_vel = walk_vel;
                jumped = jump_v.is_some();
                if let Some(jv) = jump_v {
                    // Jump power is relative to the current supporting surface.
                    // A climbing jump without a floor must not reuse an old lift.
                    adj_lin_vel[1] = jv + if initially_grounded { ctrl.floor_velocity[1] } else { 0. };
                    ctrl.grounded = false;
                    was_grounded = false;
                }
                if let Some(vel) = walk_vel.filter(|_| walking) {
                    let state = if jump_v.is_some() { 3 } else { cur_state };
                    let mut gait = physics_walk::Walk::new(
                        settings.params, vel, state, ctrl.sliding && jump_v.is_none(), settings.climbing,
                    );
                    if state == 12 { gait.grip = ctrl.grip; }
                    gait.base = ctrl.floor_velocity;
                    if let Some(goal) = ctrl.move_to.as_ref() {
                        if goal.elapsed >= MOVE_TO_TIMEOUT_SECONDS - 1e-9 {
                            deadlines.push((assemblies.len(), remaining));
                        }
                        gait.goal_swimming = swim_goal;
                        gait.destination = resolve_move_to_goal(ctx, &hid, goal);
                        if let Some(part) = goal.part_id.as_deref().filter(|part|
                            gait.destination.is_some() && read_bool(ctx, part, "Anchored") != Some(true))
                        {
                            if let Some((id, _)) = root_set.get_key_value(part) {
                                goal_parts.push((assemblies.len(), id.as_ref(), goal.point));
                            }
                        }
                    }
                    gait.loose = ctrl.loose_support.is_some() && was_grounded;
                    if gait.loose { gait.turn = ctrl.loose_turn; }
                    gait.rotate = settings.rotate;
                    if can_swim {
                        gait.can_swim = true;
                        gait.swim_y = if settings.jump { 1. } else { ctrl.swim_y };
                    }
                    walk = Some(Box::new(gait));
                }
                move_finished = finished;
            }
            if settings.jump {
                let _ = world::set_engine_property(ctx, &hid, "Jump", json!(false), None);
            }
            if let Some((sequence, reached)) = move_finished {
                crate::rust_host::movement::finish_local_walk(ctx, &hid, sequence)?;
                let _ = world::set_engine_property(
                    ctx,
                    &hid,
                    "MoveDirection",
                    json!({"$vector3": [0.0, 0.0, 0.0]}),
                    None,
                );
                let _ = world::set_engine_property(
                    ctx,
                    &hid,
                    "__HumanoidMoveInput",
                    json!([0.0, 0.0, 0.0]),
                    None,
                );
                signals::fire(
                    lua,
                    ctx,
                    &hid,
                    "MoveToFinished",
                    MultiValue::from_vec(vec![Value::Boolean(reached)]),
                )?;
            }
            if jumped {
                emit_humanoid_state_change(lua, ctx, &hid, 3)?;
            }
            humanoid_id = Some(hid);
        } else {
            // Only humanoid state transitions need a pre-step floor test.
            // Other bodies always resolve grounding in their first sweep.
            was_grounded = false;
        }

        assemblies.push(SimulatedAssembly {
            shape: if humanoid_id.is_some() { 1 } else { root_shape },
            local_mesh: if humanoid_id.is_none() {
                precise::MovingMeshes::collect(ctx, root_part, &members)
            } else { None },
            inertia: inertia.and_then(|acc|acc.finish().ok()).map(Box::new),
            root_id: root_id.clone(),
            character_id,
            humanoid_id,
            step_start: root_pos,
            freefall_y: 0.,
            arcs: None,
            walk_target: false,
            step_extents: root_half,
            pos: root_pos,
            rot: root_rot,
            lin_vel: adj_lin_vel,
            ang_vel,
            half_size: scale3(root_size, 0.5),
            foot_clearance,
            mass,
            surface: root_surface,
            can_collide: any_can_collide,
            can_touch: root_can_touch,
            grounded: was_grounded,
            shifted_by_contact: false,
            floor_index: None,
            other_supports: None,
            resting_on: None,
            was_grounded,
            humanoid_flying,
            humanoid_physics_state,
            controller_driven: false,
            humanoid_walk_vel,
            walk,
            horizontal_drive: false,
            split_gravity: false,
            joint_count: 0,
            movers: combined_movers,
            members,
        });
    }

    // Filtered steps select whole rigid assemblies. Expand fixed
    // components lazily, once for both mechanical joints and drives.
    let mut selected_pins = None;
    let mut support_selected = |part: &str| {
        let Some(filter) = filter_parts.filter(|f| !f.contains(part) && !visited_members.contains(part)) else { return true };
        if !graph.incident.contains_key(part) { return false; }
        let included = selected_pins.get_or_insert_with(|| {
            let mut seen = HashSet::default();
            let mut pins = HashSet::<&str, foldhash::fast::RandomState>::default();
            for id in filter {
                if !root_set.contains_key(id.as_str()) || scene.moving_part(root_set,id).is_some() {
                    continue;
                }
                if let Ok(others) = graph.connected_ids(id,&mut seen) {
                    pins.extend(others);
                }
            }
            pins
        });
        included.contains(part)
    };
    if !state_rc.borrow().loads.is_empty() || !state_rc.borrow().positions.is_empty() {
        let w = ctx.borrow();
        let mut state = state_rc.borrow_mut();
        // A detached control is absent from scan.controls. Retire readings
        // by the world and recipients that actually produced them.
        state.positions.retain(|id, record| {
            if !w.nodes.is_live(id) || !w.nodes.is_live(&record.part) { return false; }
            if record.root.as_ref() == world_root_id && support_selected(&record.part) {
                // Keep the arrival latch when a weld pins the servo.
                record.force = [0.; 3];
            }
            true
        });
        state.loads.retain(|id, reading| {
            if !w.nodes.is_live(id) { return false; }
            if reading.root.as_ref() != world_root_id { return true; }
            if support_selected(&reading.first) { return false; }
            if reading.second.as_deref().is_some_and(&mut support_selected) {
                // A drive cannot run without its primary body, unlike
                // a two-sided mechanical joint.
                if w.nodes.class_name(id).is_some_and(|class| MECHANICAL_CONSTRAINT_CLASSES.contains(&class)) {
                    return false;
                }
                reading.sample.excluded[1] = true;
            }
            true
        });
    }
    if assemblies.is_empty() {
        if !explicit_call {
            // Anchored welded assemblies and characters awaiting a root do
            // not advance. A record or topology edit will retry the command.
            let mut st = state_rc.borrow_mut();
            st.paused_activity = !(st.active_roots.is_empty() && st.active_humanoids.is_empty());
        }
        if !has_contacts {
            return Ok(());
        }
    }

    // A filter limits integration, not which sensors a moving part can
    // touch. Wait for assembly grouping: an unselected welded member may
    // move with its root, and must not also appear at its old pose.
    let moving = assemblies.iter().filter(|asm| asm.can_touch).count();
    touch_candidates.reserve(moving);
    let passive = if moving > 0 {
        PassiveIndex::prepare(&scene, ctx, &scan, &passive_parts, &visited_members)
    } else {
        Passives::default()
    };
    drop(passive_parts);

    // Build mechanical constraint specs bound to simulated assemblies / static endpoints.
    let mut mech_constraints = Vec::<MechanicalConstraintSpec>::new();
    let mut moving_pins = Vec::new();
    let may_substep = dt > MAX_SUBSTEP_DT || !deadlines.is_empty();
    let mut member_lookup = MemberLookup::default();
    if !joints.is_empty() || drive_references > 3 || !goal_parts.is_empty() || !controllers.is_empty() {
        member_lookup.reserve(assemblies.len());
        for (asm_idx, asm) in assemblies.iter().enumerate() {
            for (index, member) in asm.parts().enumerate() {
                let (id, _) = root_set.get_key_value(member.id).expect("member in WorldRoot");
                member_lookup.insert(id.as_ref(), (asm_idx, index));
            }
        }
        let vehicles = std::cell::OnceCell::new();
        let game_time = std::cell::OnceCell::new();
        let clock = || *game_time.get_or_init(|| super::super::services::distributed_time(lua, ctx));
        for joint in joints {
            let parts = [joint.part0, joint.part1];
            if let Some(mut spec) = build_mechanical_constraint_spec(ctx, joint, &member_lookup, &assemblies, &clock) {
                if spec.class == "Rotate" {
                    if let ConstraintKind::Hinge(spin) = &mut spec.kind {
                        **spin = vehicles.get_or_init(|| vehicle::Vehicles::read(ctx, world_root_id))
                            .motor(ctx, &spec.id, parts[0], parts[1]);
                    }
                }
                if may_substep {
                    for (side, ep) in [&spec.ep0, &spec.ep1].into_iter().enumerate() {
                        let ConstraintEndpoint::Static { velocity, angular, .. } = ep else { continue };
                        if *angular == [0.; 3] && *velocity == [0.; 3] { continue; }
                        let linear = if *angular == [0.; 3] { *velocity } else {
                            read_vec3_prop(ctx, parts[side], "AssemblyLinearVelocity").unwrap_or_default()
                        };
                        moving_pins.push((mech_constraints.len(), side, linear));
                    }
                }
                let mut sample = loads::Sample::default();
                for (side,ep) in [&spec.ep0,&spec.ep1].into_iter().enumerate() {
                    if ep.body().is_none() && !support_selected(parts[side]) {
                        sample.excluded[side] = true;
                    }
                }
                readings.push((loads::Binding {
                    id: ctx.borrow().nodes.shared_id(&spec.id).expect("scanned constraint"),
                    first: root_set[parts[0]],
                    second: Some(root_set[parts[1]]),
                    sockets: if legacy_axis(&spec.class) { [None, None] } else {
                        [&spec.att0_id, &spec.att1_id].map(|a| ctx.borrow().nodes.shared_id(a))
                    },
                }, sample));
                mech_constraints.push(spec);
            }
        }
    }
    if drive_references != 0 {
        velocity::bind(ctx, &mut assemblies, &member_lookup, may_substep);
        // A pinned reference has no inverse mass, but still carries a
        // reaction. A filtered-out reference supplies only its motion.
        for body in &mut assemblies {
            for mover in &mut body.movers {
                let Some(frame) = mover.frame() else { continue };
                let Some(part) = frame.reaction_part() else { continue };
                if frame.bound_body().is_some() { continue; }
                let index = root_set[part];
                if scene.pinned.binary_search(&index).is_ok() || read_bool(ctx,part,"Anchored") == Some(true) {
                    if !support_selected(part) { continue; }
                    readings[frame.slot].1.fixed_reaction = true;
                    if let MoverSpec::AlignPosition(d) = mover {
                        d.bind_fixed_arm(ctx,&scan.parts[index]);
                    }
                }
            }
        }
    }
    let mut moving_goals = Vec::with_capacity(goal_parts.len());
    for (walker, part, point) in goal_parts {
        let Some(&(target, index)) = member_lookup.get(part) else { continue };
        let body = &assemblies[target];
        let offset = body.members.get(index).map_or(point, |m|
            add3(m.rel_pos, mul_mat_vec(&m.rel_rot, point)));
        let start = add3(body.pos, mul_mat_vec(&body.rot, offset));
        if let Some(walk) = &mut assemblies[walker].walk {
            walk.destination = None;
            assemblies[target].walk_target = true;
            moving_goals.push((walker, target, offset, start, Vec::new()));
        }
    }
    let mut bound_controllers = Vec::with_capacity(controllers.len());
    for drive in controllers {
        if let Some(&(index, member)) = member_lookup.get(drive.root.as_str()) {
            let body = &mut assemblies[index];
            body.controller_driven = true;
            if drive.active() {
                body.walk = None;
                body.humanoid_walk_vel = None;
            }
            body.ensure_inertia(ctx);
            bound_controllers.push((index, member, drive));
        }
    }
    let controller_lookup = (!bound_controllers.is_empty()).then_some(member_lookup);

    // Only the bound endpoints need angular response. Unrelated boxes
    // should not start allocating tensors just because a joint exists.
    let mut plane_steps = Vec::new();
    let mut pendulums = Vec::new();
    for (index, mc) in mech_constraints.iter().enumerate() {
        // Constraint impulses must not be overwritten by walking input.
        for i in [mc.ep0.body(), mc.ep1.body()].into_iter().flatten() {
            assemblies[i].walk = None;
            assemblies[i].joint_count = assemblies[i].joint_count.saturating_add(1);
        }
        if gravity != 0. && matches!(mc.kind, ConstraintKind::Plane) {
            plane_steps.push(index);
            for i in [mc.ep0.body(), mc.ep1.body()].into_iter().flatten() {
                let body = &mut assemblies[i];
                body.split_gravity = body.movers.is_empty() && body.humanoid_id.is_none()
                    && !body.controller_driven && !body.humanoid_flying;
            }
        }
        let both = match mc.kind {
            ConstraintKind::Animation(_) | ConstraintKind::Prismatic { .. } | ConstraintKind::Rod { .. }
            | ConstraintKind::Hinge(_) => true,
            ConstraintKind::Plane | ConstraintKind::Socket(_) | ConstraintKind::Torsion(_)
            | ConstraintKind::Rope { .. } | ConstraintKind::Spring { .. } => true,
            ConstraintKind::Line(line) if !line.centered => line.reaction,
            _ => continue,
        };
        for i in [mc.ep0.body(), mc.ep1.body().filter(|_| both)]
            .into_iter()
            .flatten()
        {
            assemblies[i].ensure_inertia(ctx);
        }
        if matches!(mc.kind, ConstraintKind::Rod { limits: None, .. }
            | ConstraintKind::Rope { winch: None, .. }) {
            pendulums.push(index);
        }
    }

    // Split gravity only on passive bodies. Motors and other joint
    // solvers need the full gravitational impulse when budgeting forces.
    if !plane_steps.is_empty() {
        for mc in &mech_constraints {
            if matches!(mc.kind, ConstraintKind::Plane) { continue; }
            for i in [mc.ep0.body(), mc.ep1.body()].into_iter().flatten() {
                assemblies[i].split_gravity = false;
            }
        }
    }
    pendulums.retain(|&index| rod::passive(&mech_constraints[index], &assemblies));
    for &index in &pendulums {
        let mc = &mech_constraints[index];
        for i in [mc.ep0.body(), mc.ep1.body()].into_iter().flatten() {
            assemblies[i].split_gravity = true;
        }
    }
    let atmosphere = air::Air::simulation(ctx, world_root_id);
    let colliders = Colliders { scene: &scene, frozen, terrain: &terrain.cells, terrain_triggers: terrain.has_triggers };
    let linked_stops = physics_socket::linked(&mech_constraints, assemblies.len());
    let mut pivots = pivots::System::prepare(&mech_constraints, &linked_stops, assemblies.len());
    if !plane_steps.is_empty() {
        pivots.prepare_planes(&mech_constraints, &mut assemblies, &mut plane_steps);
        plane_steps.retain(|&index| {
            let mc = &mech_constraints[index];
            [mc.ep0.body(), mc.ep1.body()].into_iter().flatten().any(|i| assemblies[i].split_gravity)
        });
    }
    let mut chains = chain::Chains::prepare(&mech_constraints, &linked_stops, &assemblies);
    let mut spring_system = springs::System::prepare(&mech_constraints, assemblies.len());
    let first_joint = readings.len() - mech_constraints.len();
    let (mut drives, mut spins) = velocity::Coupled::prepare(&assemblies, drive_count);
    // Sub-step kinematics, forces, constraints, and static + dynamic collisions.
    let regular_steps = substep_count(dt);
    let regular_h = dt / regular_steps as f64;
    // Split only steps containing an actual deadline. Scaling walk input
    // alone would still count a belt or moving target's post-timeout travel.
    // Keep the common no-deadline path allocation-free and at constant dt.
    const TIME_EPS: f64 = 1e-9;
    let mut boundaries = Vec::new();
    if !deadlines.is_empty() {
        deadlines.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
        for &(_, time) in &deadlines {
            let nearest = (time / regular_h).round() * regular_h;
            if (time - nearest).abs() > TIME_EPS
                && boundaries.last().is_none_or(|&last| time - last > TIME_EPS)
            {
                boundaries.push(time);
            }
        }
        if !boundaries.is_empty() {
            boundaries.extend((1..=regular_steps).map(|i| i as f64 * regular_h));
            boundaries.sort_unstable_by(f64::total_cmp);
        }
    }
    let substeps = regular_steps.max(boundaries.len());
    let mut sensor_scene = (substeps > 1 && bound_controllers.iter().any(|(_, _, d)| d.needs_probe()))
        .then(|| controller::sensor_scene(&assemblies, controller_lookup.as_ref().unwrap()));
    let mut elapsed = 0.;
    let mut pending_deadlines = deadlines.as_slice();
    let mut substep_contacts = BTreeSet::<(String, String)>::new();
    let mut visits = SensorVisits::default();
    let mut blocks = ContactBlocks::default();
    blocks.summaries = summaries::Frame::new(lua, ctx, world_root_id);
    let mut contact_order = Vec::new();
    let has_hulls = !graph.incident.is_empty()
        && assemblies.iter().any(|a| a.can_collide && a.compound());
    if assemblies.len() > 1 {
        contact_order.reserve(assemblies.iter().filter(|a| a.can_collide).count());
        contact_order.extend((0..assemblies.len()).filter(|&i| assemblies[i].can_collide));
    }

    let mut flights = round::Sweep::default();
    let touch_groups = if no_collide.filter_touches { None } else { no_collide.groups.as_ref() };
    let moving_sensor = touch_groups.is_some() || assemblies.iter().any(SimulatedAssembly::has_sensor);
    let trace = moving_sensor || colliders.has_triggers() || !passive.is_empty();
    let walkers = contact_order.iter().any(|&i| assemblies[i].walk.is_some());
    let track_visits = trace && signals::may_observe_touches(lua);
    let mut previous_h = 0.;
    for substep in 0..substeps {
        let (end, h) = if let Some(&end) = boundaries.get(substep) {
            (end, end - elapsed)
        } else {
            ((substep + 1) as f64 * regular_h, regular_h)
        };
        // The part frames used for air loads still describe the start of
        // this substep. Sample gusts at that same instant, as sensors do.
        let air_time = start_time + elapsed;
        elapsed = end;
        blocks.substep = h;
        if let Some(frame) = blocks.summaries.as_deref_mut() {
            frame.time = start_time + elapsed;
            frame.substep = h;
        }
        if drive_references != 0 {
            velocity::refresh_frames(&mut assemblies, previous_h);
        }
        if previous_h > 0. {
            for &(index, side, linear) in &moving_pins {
                let mc = &mut mech_constraints[index];
                let ep = if side == 0 { &mut mc.ep0 } else { &mut mc.ep1 };
                if let ConstraintEndpoint::Static { world_pos, world_rot, velocity, angular } = ep {
                    let travel = advance_support(world_rot, *angular, Some((velocity, linear)), previous_h);
                    *world_pos = add3(*world_pos, travel);
                }
            }
        }
        previous_h = h;
        let (mover_loads, joint_loads) = readings.split_at_mut(first_joint);
        let joint_loads = if substep + 1 == substeps { joint_loads } else { &mut [] };
        for asm in &mut assemblies {
            asm.step_start = asm.pos;
            asm.freefall_y = asm.lin_vel[1] - gravity * h;
            if let Some(path) = &mut asm.arcs { path.clear(); }
            let acceleration = if asm.split_gravity { 0.5 * gravity } else { gravity };
            accumulate_forces(ctx, asm, acceleration, h, mover_loads);
            if let Some(air) = &atmosphere {
                air.apply(ctx, asm, h, air_time);
            }
        }
        if let Some(water) = &mut water {
            water.step(ctx, &mut assemblies, gravity, h);
        }
        if let Some(scene) = sensor_scene.as_mut().filter(|_| substep != 0) {
            let lookup = controller_lookup.as_ref().unwrap();
            controller::Drive::sample_poses(scene, &assemblies);
            for (index, _, drive) in &mut bound_controllers {
                drive.refresh(ctx, world_root_id, *index, &assemblies, lookup, scene)?;
            }
        }
        for (index, member, drive) in &mut bound_controllers {
            if drive.active() {
                let body = &mut assemblies[*index];
                body.walk = None;
                body.humanoid_walk_vel = None;
                drive.apply(body, *member, h, gravity);
            }
        }
        for &(walker, _, _, point, _) in &moving_goals {
            let rider = &mut assemblies[walker];
            let Some(walk) = rider.walk.as_mut().filter(|w| w.outcome.is_none()) else { continue };
            let direction = walk.steer(sub3(point, rider.pos), h);
            // Only the final observation needs to cross into the script world.
            if substep + 1 == substeps && substep > 0 {
                if let Some(hid) = &rider.humanoid_id {
                    world::set_engine_property(ctx, hid, "MoveDirection", json!({"$vector3": direction}), None)?;
                    world::set_engine_property(ctx, hid, "__HumanoidMoveInput", json!(direction), None)?;
                }
            }
        }
        // Implicit springs and dampers need the free velocity for this
        // substep, including gravity, buoyancy, external forces and torque.
        // Keep velocity drives after these loads so they can counter them.
        spring_system.solve(&mech_constraints, &mut assemblies, joint_loads, h);
        let mut coupled = spring_system.indices().peekable();
        for (index, mc) in mech_constraints.iter().enumerate() {
            if coupled.next_if_eq(&index).is_some() {
                continue;
            }
            if !matches!(mc.kind, ConstraintKind::Animation(_) | ConstraintKind::Rope { .. }) {
                loads::solve(joint_loads.get_mut(index).map(|r| &mut r.1), mc, &mut assemblies, h,
                    |b| apply_constraint_actuators(mc, b, h));
            }
        }
        if drive_count != 0 {
            velocity::solve(&mut assemblies, h, mover_loads, &mut drives, &mut spins);
        }
        // Include gravity and other external forces in the pivot and winch
        // solves so a motor holding its target can react in this substep.
        pivots.drive(&mech_constraints, &mut assemblies, joint_loads, h);
        chains.solve(&mech_constraints, &mut assemblies, joint_loads, h, true, &pivots);
        for (index, mc) in mech_constraints.iter().enumerate() {
            if matches!(mc.kind, ConstraintKind::Rope { winch: Some(_), .. }) && (chains.solved(index) || pivots.driven(index)) {
                continue;
            }
            let fixed_cylinder = matches!(mc.kind, ConstraintKind::Prismatic { spin: Some(_), .. })
                && (mc.ep0.body().is_none() || mc.ep1.body().is_none());
            if fixed_cylinder || matches!(mc.kind, ConstraintKind::Animation(_) | ConstraintKind::Hinge(_)
                | ConstraintKind::Rope { winch: Some(_), .. }) {
                loads::solve(joint_loads.get_mut(index).map(|r| &mut r.1), mc, &mut assemblies, h,
                    |b| match &mc.kind {
                        ConstraintKind::Animation(drive) => drive.apply(mc, b, h),
                        ConstraintKind::Rope { winch: Some(motor), .. } => motor.apply(mc, b, h),
                        ConstraintKind::Hinge(spin) => spin.fixed_drive(mc, b, h, None),
                        ConstraintKind::Prismatic { spin: Some(spin), limits_enabled,
                            lower_limit, upper_limit, .. } => {
                            let rail = if *limits_enabled && lower_limit == upper_limit {
                                slider::Stop::Locked
                            } else {
                                slider::Stop::Free
                            };
                            spin.fixed_drive(mc, b, h, Some(rail));
                        }
                        _ => unreachable!(),
                    });
            }
        }
        for &index in &pendulums {
            let mc = &mech_constraints[index];
            loads::solve(joint_loads.get_mut(index).map(|r| &mut r.1), mc, &mut assemblies, h,
                |b| rod::drift(mc, b, h, gravity));
        }
        // Enforce the normal velocity at the initial lever arm before
        // drifting. The final projection uses the rotated plane instead.
        pivots.project_planes(&mech_constraints, &mut assemblies, joint_loads, h, gravity);
        for &index in &plane_steps {
            let mc = &mech_constraints[index];
            loads::solve(joint_loads.get_mut(index).map(|r| &mut r.1), mc, &mut assemblies, h,
                |b| project_plane(mc, b));
        }
        flights.begin();
        for (index, asm) in assemblies.iter_mut().enumerate() {
            clamp_motion(asm);
            // A solid rotating through a walker needs its actual flight,
            // even when CanTouch is off and no sensor requested a trace.
            if walkers && asm.can_collide && asm.humanoid_id.is_none()
                && (asm.compound() || asm.shape != 0) && dot3(asm.ang_vel, asm.ang_vel) > 1e-16 {
                asm.walk_target = true;
            }
            // A sphere's orientation does not affect its swept geometry.
            // Integrate it along each flight instead, as friction may
            // change its spin at any impact within this substep.
            if asm.free_ball() { continue; }
            if (contact_order.len() > 1 || !colliders.is_empty())
                && flights.defer_spin(index, asm) {
                continue;
            }
            if trace || asm.walk_target { spin::record(asm,0.,h,false); }
            integrate_rotation(asm, h);
        }
        if has_hulls {
            blocks.shapes.prepare(&assemblies);
        }
        let sweep = flights.prepare(&assemblies, &contact_order, h);
        for (index, asm) in assemblies.iter_mut().enumerate() {
            if sweep && flights.collect(index, asm) {
                continue;
            }
            integrate_assembly(
                ctx,
                &mut nearby,
                asm,
                index,
                &blocks.shapes,
                blocks.summaries.as_deref_mut(),
                colliders,
                &surface_rows,
                &no_collide,
                h,
                &mut substep_contacts,
                (trace || asm.walk_target).then_some((h,h)),
            );
        }
        if sweep {
            flights.advance(ctx, &mut assemblies, colliders, &surface_rows, &no_collide,
                h, &mut substep_contacts, blocks.summaries.as_deref_mut(), &mut nearby, &mut blocks.shapes, trace);
        }
        if !plane_steps.is_empty() || !pendulums.is_empty() || pivots.has_planes() {
            for asm in &mut assemblies {
                if asm.split_gravity && !asm.grounded {
                    asm.lin_vel[1] -= 0.5 * gravity * h;
                }
            }
        }
        if contact_order.len() > 1 {
            solve_dynamic_collisions(
                ctx, &mut assemblies, &mut contact_order, &no_collide,
                &mut substep_contacts, &mut blocks,
                Some((colliders, &mut nearby)),
            );
        }
        chains.solve(&mech_constraints, &mut assemblies, joint_loads, h, false, &pivots);
        for (index, mc) in mech_constraints.iter().enumerate() {
            // Linked stops still get non-bouncing geometric cleanup below.
            if chains.solved(index) { continue; }
            // A sequential pin would give the first of several redundant
            // supports the entire reaction before the network sees the load.
            if pivots.deferred(index) {
                if let ConstraintKind::Socket(socket) = mc.kind {
                    loads::solve(joint_loads.get_mut(index).map(|r| &mut r.1), mc, &mut assemblies, h,
                        |b| socket.project_angles(mc, b));
                }
                continue;
            }
            loads::solve(joint_loads.get_mut(index).map(|r| &mut r.1), mc, &mut assemblies, h,
                |b| project_mechanical_constraint(mc, b));
        }
        pivots.solve(&mech_constraints, &mut assemblies, joint_loads, h, gravity);
        physics_socket::settle(&mech_constraints, &linked_stops, &mut assemblies, joint_loads, h);
        for ((binding, sample), joint) in joint_loads.iter_mut().zip(&mech_constraints) {
            sample.finish_support(ctx, joint, binding, &scan.parts, elapsed - h);
        }
        for (index, _, drive) in &mut bound_controllers {
            drive.finish_arc(&mut assemblies[*index]);
        }
        // Use both solved poses, independent of assembly writeback order.
        for (walker, target, offset, previous, arc) in &mut moving_goals {
            let body = &assemblies[*target];
            let current = add3(body.pos, mul_mat_vec(&body.rot, *offset));
            spin::goal_breakpoints(body, *offset, *previous, current, h, arc);
            let rider = &mut assemblies[*walker];
            if let Some(walk) = &mut rider.walk {
                if walk.outcome.is_none() {
                    walk.check_moving_goal(sub3(*previous, rider.step_start), sub3(current, rider.pos), arc);
                    walk.moving_point = Some(current);
                }
            }
            *previous = current;
        }
        while let Some((&(index, remaining), rest)) = pending_deadlines.split_first() {
            if remaining > elapsed + TIME_EPS { break; }
            pending_deadlines = rest;
            let body = &mut assemblies[index];
            if let Some(walk) = body.walk.as_mut().filter(|w| w.outcome.is_none()) {
                let reached = walk.destination.or(walk.moving_point).is_some_and(|point| {
                    let mut delta = sub3(point, body.pos);
                    if walk.motion.state != 4 { delta[1] = 0.; }
                    len3(delta) <= MOVE_TO_ARRIVAL_RADIUS
                });
                walk.finish_goal(reached);
            }
        }
        if trace {
            for body in assemblies.iter_mut().filter(|b| spin::traced(b)) {
                spin::waypoint(body,h);
            }
        }
        if has_positions {
            position::observe(&assemblies);
        }
        let swept = if track_visits { &mut visits.current } else { &mut substep_contacts };
        swept_trigger_contacts(
            ctx, &assemblies, colliders, &passive, swept, &mut blocks, h, moving_sensor, touch_groups,
            visits.check_resting, track_visits.then_some(&mut visits.runs),
        );
        if track_visits {
            visits.finish(substep, &mut substep_contacts);
        }
    }

    if !explicit_call && !full_gravity && mech_constraints.is_empty() {
        if let Some(water) = &water {
            water.settle(&mut assemblies);
        }
    }
    let destroy_height = read_fallen_parts_destroy_height(ctx, world_root_id);
    let mut fallen_to_destroy = Vec::<String>::new();

    // Commit updated poses and velocities to the world (and sync live Actor VMs if any).
    let has_actors = actors::has_live_vms(lua);
    let mut actor_sync_rows = if has_actors { Vec::with_capacity(assemblies.len()) } else { Vec::new() };
    let only_motion = ctx.borrow().nodes.epoch() == sampled_epoch;

    if assemblies.first().is_some_and(|a| a.can_touch) {
        touch_candidates.reserve(assemblies.len());
    }
    for (asm_idx, asm) in assemblies.iter().enumerate() {
        for member in asm.parts() {
            let (m_pos, m_rot) = if member.id == asm.root_id.as_ref() {
                (asm.pos, asm.rot)
            } else {
                compose_frame(asm.pos, asm.rot, *member.rel_pos, *member.rel_rot)
            };
            if destroy_height.is_some_and(|dh| m_pos[1] <= dh)
                && ctx.borrow().nodes.server_owned(member.id) != Some(true)
            {
                fallen_to_destroy.push(member.id.to_owned());
                continue;
            }
            let motion = physics_pose::Motion {
                position: m_pos,
                rotation: m_rot,
                linear: asm.lin_vel,
                angular: asm.ang_vel,
            };
            let part = scene.moving_part(root_set, member.id);
            motion.publish(ctx, member.id, part.filter(|_| only_motion))?;
            if let Some(part) = part {
                part.invalidate_motion();
            }
            if has_actors {
                actor_sync_rows.push((member.id, motion));
            }
            if member.can_touch {
                touch_candidates.push(TouchCandidate {
                    shape: precise::oriented(member.shape, &m_rot),
                    can_collide: member.can_collide,
                    id: member.id,
                    assembly_idx: asm_idx as u32,
                    bounds: Aabb3::from_center_extents(
                        m_pos,
                        world_extents(&m_rot, member.half_size),
                    ),
                });
            }
        }
    }

    // No user callbacks during publication. Don't re-read Anchored, surface
    // or mass inputs in response to our own writes. Never skip a mutation
    // from a reentrant Humanoid callback or advance a nested step's cursor.
    if only_motion {
        let mut st = state_rc.borrow_mut();
        if st.scene.as_ref().is_some_and(|current| Rc::ptr_eq(current, &scene)) {
            st.parts_cursor = Some(ctx.borrow().nodes.sync_cursor());
        }
    }

    if !fallen_to_destroy.is_empty() {
        for id in &fallen_to_destroy {
            if ctx.borrow().nodes.is_live(id) {
                world::destroy_instance(lua, ctx, id)?;
            }
        }
        // A whole stack can fall together. Scan contact sets once per batch.
        let fallen: ActiveRoots = fallen_to_destroy.into_iter().collect();
        let mut st = state_rc.borrow_mut();
        for id in &fallen {
            st.active_roots.remove(id);
            st.sleeping.remove(id);
            st.sleeping_groups.forget(id);
        }
        if let Some(contacts) = st.active_touches.get_mut(world_root_id) {
            contacts.pairs.retain(|(a,b)| !fallen.contains(a) && !fallen.contains(b));
        }
        substep_contacts
            .retain(|(a, b)| !fallen.contains(a) && !fallen.contains(b));
    }

    world::refresh_derived_properties(lua)?;
    if has_actors && !actor_sync_rows.is_empty() {
        actors::for_each_actor(lua, |_, actor_lua, actor_world, _| {
            for &(id, motion) in &actor_sync_rows {
                if actor_world.borrow().nodes.is_live(id) {
                    motion.publish(actor_world, id, None)?;
                }
            }
            world::refresh_derived_properties(actor_lua)
        })?;
    }

    let mut constraint_awake_asm = HashSet::<usize>::new();
    for mc in &mech_constraints {
        if ctx.borrow().nodes.is_live(&mc.id)
            && mechanical_constraint_wants_wake(ctx, &mc.id, &mc.class, &mc.att0_id, &mc.att1_id)
        {
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                constraint_awake_asm.insert(asm_idx);
            }
            if !matches!(mc.kind, ConstraintKind::Line(line) if !line.reaction) {
                if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                    constraint_awake_asm.insert(asm_idx);
                }
            }
        }
    }

    // Update Humanoid states, MoveTo arrival post-step, Running speed, and active sleep sets.
    let workspace_step = ctx.borrow().nodes.class_name(world_root_id) == Some("Workspace");
    let mut last_floor = None;
    for (asm_idx, asm) in assemblies.iter().enumerate() {
        if !ctx.borrow().nodes.is_live(&asm.root_id) {
            let mut st = state_rc.borrow_mut();
            for m in asm.parts() {
                st.active_roots.remove(m.id);
            }
            if let Some(ref hid) = asm.humanoid_id {
                st.active_humanoids.remove(hid);
            }
            continue;
        }
        let speed_sq = asm.lin_vel[0] * asm.lin_vel[0]
            + asm.lin_vel[1] * asm.lin_vel[1]
            + asm.lin_vel[2] * asm.lin_vel[2];
        let ang_sq = asm.ang_vel[0] * asm.ang_vel[0]
            + asm.ang_vel[1] * asm.ang_vel[1]
            + asm.ang_vel[2] * asm.ang_vel[2];
        let afloat = water.as_ref().and_then(|w| w.support(asm_idx));
        let awake = !asm.movers.is_empty()
            || asm.controller_driven
            // Opposing contacts in a tight gap can cancel. Only the net
            // displacement can bring a new sleeper into the next sweep.
            || (!explicit_call && asm.shifted_by_contact
                && len3(sub3(asm.pos, asm.step_start)) > 1e-7)
            || constraint_awake_asm.contains(&asm_idx)
            || (!asm.grounded && afloat.is_none())
            || speed_sq > 1.0e-4
            || ang_sq > 1.0e-4;

        if let Some(ref hid) = asm.humanoid_id {
            physics_walk::publish_floor(lua, ctx, hid, asm, colliders, &assemblies, &mut last_floor)?;
            let loose_support = asm.resting_on.map(|(idx, member)| assemblies[idx].support_id(member));
            let fixed_support = asm.floor_index.map(|index| &colliders.get(index).id);
            finalize_humanoid_step(lua, ctx, state_rc, asm, hid, loose_support, fixed_support)?;
        } else {
            let passive = passive_rigs.get(asm.root_id.as_ref()).copied();
            if let Some(hid) = passive {
                physics_walk::publish_material(lua, ctx, hid, geometry::terrain_voxels::MATERIAL_AIR)?;
            }
            let mut st = state_rc.borrow_mut();
            for m in asm.parts() {
                if !awake || m.id != asm.root_id.as_ref() {
                    st.active_roots.remove(m.id);
                }
            }
            if awake && !st.active_roots.contains(asm.root_id.as_ref()) {
                st.active_roots.insert(asm.root_id.to_string());
            }
            if !awake {
                if let Some(hid) = passive {
                    if st.active_humanoids.get(hid).is_some_and(|ctrl| ctrl.move_to.is_none()) {
                        st.active_humanoids.remove(hid);
                    }
                }
            }
        }
        if workspace_step {
            let mut st = state_rc.borrow_mut();
            st.sleeping_groups.forget(&asm.root_id);
            let sleeping = (asm.grounded || afloat.is_some()) && !st.active_roots.contains(asm.root_id.as_ref())
                && asm.humanoid_id.as_ref().is_none_or(|id| !st.active_humanoids.contains_key(id));
            let floor_id = asm.resting_on.map(|(idx, member)| assemblies[idx].support_id(member).as_ref())
                .or_else(|| asm.floor_index.map(|index| colliders.get(index).id.as_ref()))
                .or(afloat);
            if let Some(support) = floor_id.filter(|_| sleeping) {
                let mut other_supports = asm.other_supports.clone();
                if let Some((idx, _)) = asm.resting_on {
                    let root = &assemblies[idx].root_id;
                    let old = other_supports.as_deref().unwrap_or_default();
                    if root.as_ref() != support && !old.contains(root) {
                        other_supports = Some(old.iter().chain(std::iter::once(root)).cloned().collect());
                    }
                }
                let watched = asm.humanoid_id.as_deref()
                    .or_else(|| passive_rigs.get(asm.root_id.as_ref()).copied());
                let mut bounds = Aabb3::from_center_extents(asm.pos, world_extents(&asm.rot, asm.collision_half()));
                bounds.min[1] -= asm.foot_clearance;
                if asm.compound() {
                    st.sleeping_groups.record(asm, &mut bounds, &ctx.borrow(),
                        water.is_some());
                }
                if let Some(old) = st.sleeping.get_mut(asm.root_id.as_ref()).filter(|old| {
                    old.support.as_ref() == support && old.humanoid_id() == watched
                }) {
                    if let Some((_, clearance)) = &mut old.humanoid {
                        *clearance = asm.foot_clearance as f32;
                    }
                    old.bounds = bounds;
                    old.other_supports = other_supports;
                } else {
                    st.sleeping.insert(asm.root_id.to_string(), SleepingBody {
                        support: support.into(),
                        other_supports,
                        humanoid: watched.map(|id| (id.into(), asm.foot_clearance as f32)),
                        bounds,
                    });
                }
            } else {
                st.sleeping.remove(asm.root_id.as_ref());
            }
        }
    }
    // Sample controller contacts before moving exclusions into the sleep
    // cache and before any callback can edit the scene.
    let mut controller_pairs = BTreeSet::new();
    let mut controller_contacts = Vec::new();
    let mut stepped = HashSet::<&str, foldhash::fast::RandomState>::default();
    if let Some(sample) = state_rc.borrow().active_touches.get(world_root_id) {
        stepped.extend(touch_candidates.iter().map(|c| c.id));
        if !sample.controller_contacts.is_empty() {
            for contact in &sample.controller_contacts {
                if !stepped.contains(contact.root.as_ref()) && !stepped.contains(contact.surface.as_ref())
                    && contact.persists(ctx, &scan, colliders, &graph, &no_collide)
                {
                    insert_ordered_pair(&mut controller_pairs, &contact.root, &contact.surface);
                    controller_contacts.push(contact.clone());
                }
            }
        }
    }
    // Both the controller footprint and ordinary part touches need the
    // same final moving-part bounds. Build the index once for both.
    blocks.rebuild(&touch_candidates, |c| c.bounds);
    for rider in &assemblies {
        if rider.walk.is_some() && rider.can_touch && ctx.borrow().nodes.is_live(&rider.root_id) {
            physics_walk::controller_contacts(ctx, colliders, rider, &assemblies, &touch_candidates,
                &blocks, &no_collide, &mut controller_pairs, &mut controller_contacts);
        }
    }
    if workspace_step {
        let mut st = state_rc.borrow_mut();
        let w = ctx.borrow();
        st.sleep_cursor = Some(w.nodes.sync_cursor());
        st.sleep_rules = no_collide.rules();
        st.sleep_destroy_height = destroy_height;
        st.sleep_exclusions = std::mem::take(&mut no_collide.pairs);
        if !explicit_call {
            // The solver's own writeback is already reflected in the contacts.
            // Record this before dispatch so callback edits still wake it.
            st.idle_record_epoch = w.nodes.epoch();
            if only_motion {
                st.water.published(&w);
                st.wind.published(&w);
            }
        }
    }

    // Evaluate `.Touched` and `.TouchEnded` signals for active assemblies & tracked overlaps.
    if !readings.is_empty() || has_positions || !state_rc.borrow().positions.is_empty() {
        let root = ctx.borrow().nodes.shared_id(world_root_id);
        if let Some(root) = root {
            if !readings.is_empty() {
                // Legacy JointInstances have no constraint debug-load API.
                state_rc.borrow_mut().loads.extend(readings.into_iter().enumerate()
                    .filter(|(i, (_, s))| s.applied && (*i < first_joint || !legacy_axis(&mech_constraints[*i-first_joint].class)))
                    .map(|(_, reading)| reading)
                    .map(|(binding, sample)| (binding.id, loads::Reading {
                        root: root.clone(),
                        first: scan.parts[binding.first].clone(),
                        second: binding.second.map(|i| scan.parts[i].clone()),
                        sockets: binding.sockets,
                        sample,
                    })));
            }
            if has_positions || !state_rc.borrow().positions.is_empty() {
                position::publish(lua, ctx, state_rc, &assemblies, &root)?;
            }
        }
    }
    if let Some(frame) = blocks.summaries.take() {
        frame.flush(lua)?;
    }
    process_touch_events(
        lua,
        ctx,
        state_rc,
        world_root_id,
        colliders,
        &passive,
        &assemblies,
        &touch_candidates,
        controller_pairs,
        controller_contacts,
        &stepped,
        &substep_contacts,
        &visits,
        &no_collide,
        root_set,
        &graph,
        &mut blocks,
    )?;

    Ok(())
}

/// Intersect the three time intervals in which two translating boxes
/// overlap. A broad swept box by itself would report diagonal near misses.
fn crosses(start: Aabb3, delta: [f64; 3], other: Aabb3) -> bool {
    let (mut enter, mut leave) = (0.0_f64, 1.0_f64);
    for (axis, speed) in delta.into_iter().enumerate() {
        let low = other.min[axis] - start.max[axis];
        let high = other.max[axis] - start.min[axis];
        if low > speed.max(0.) || high < speed.min(0.) {
            return false;
        }
        if speed != 0. {
            let (a, b) = (low / speed, high / speed);
            enter = enter.max(a.min(b));
            leave = leave.min(a.max(b));
            if enter > leave {
                return false;
            }
        }
    }
    true
}

// Sweep after solving walls, so an unreachable trigger behind a barrier
// cannot fire. These pairs produce events but never a collision impulse.
#[allow(clippy::too_many_arguments)]
fn swept_trigger_contacts(
    ctx: &world::WorldRef,
    bodies: &[SimulatedAssembly],
    colliders: Colliders<'_>,
    passive: &Passives<'_>,
    contacts: &mut BTreeSet<(String, String)>,
    blocks: &mut ContactBlocks,
    h: f64,
    triggers: bool,
    touch_groups: Option<&geometry::PhysicsGroups>,
    check_resting: bool,
    mut runs: Option<&mut HashMap<TouchPair,(usize,bool,bool)>>,
) {
    // Equal translations normally need no sweep. During a multi-step
    // visit they can mean continued contact rather than separation.
    let mut deltas = bodies.iter().filter(|b| b.can_touch).map(|b| sub3(b.pos, b.step_start));
    let relative_motion = triggers && (check_resting || bodies.iter().any(spin::traced)
        || deltas.next().is_some_and(|first| deltas.any(|d| d != first)));
    let scene = colliders.scene;
    if !relative_motion && colliders.is_empty() && passive.is_empty() {
        return;
    }
    let has_solids = relative_motion && bodies.iter().any(|b| b.can_touch && b.can_collide);
    if relative_motion {
        blocks.rebuild(bodies, SimulatedAssembly::swept_bounds);
    }
    for (index, body) in bodies.iter().enumerate() {
        let rotating=spin::traced(body);
        let moved = check_resting || rotating || body.step_start != body.pos;
        if !body.can_touch || (!moved && !relative_motion) {
            continue;
        }
        let delta = sub3(body.pos, body.step_start);
        for member in body.parts().filter(|m| m.can_touch) {
            if member.can_collide && touch_groups.is_none()
                && (!moved || (!colliders.has_triggers() && passive.is_empty())) {
                continue;
            }
            let start = swept_member_bounds(body, member);
            let area=spin::sensor_bounds(body,member).unwrap_or_else(||start.swept(delta));
            if (!member.can_collide || touch_groups.is_some()) && relative_motion {
                // Compare moving triggers in the other body's reference
                // frame. Crossing the same spot at different times is a miss.
                let first = if has_solids && !member.can_collide { 0 } else { index + 1 };
                for (j, other) in blocks.nearby_from(bodies, area, first) {
                    if !other.can_touch || j == index {
                        continue;
                    }
                    // Mixed pairs are initiated by the sensor. For two solids
                    // the solver handles touches unless the matrix blocked it.
                    let targets = other.parts().filter(|m| m.can_touch && if member.can_collide {
                        m.can_collide && touch_groups.is_some_and(|g| g.excludes(member.id,m.id))
                    } else { m.can_collide || j > index });
                    let relative = sub3(delta, sub3(other.pos, other.step_start));
                    if rotating || spin::traced(other) {
                        for target in targets {
                            let bounds=spin::sensor_bounds(other,target).unwrap_or_else(||
                                swept_member_bounds(other,target).swept(sub3(other.pos,other.step_start)));
                            let mut info=(0,false,false);
                            if area.overlaps(&bounds,TOUCH_MARGIN)
                                && spin::sensor_pair(ctx,body,member,other,target,h,runs.as_ref().map(|_|&mut info)) {
                                if let Some(map)=runs.as_deref_mut().filter(|_|info.0>0) {
                                    record_visits(map,contacts,member.id,target.id,info);
                                } else {insert_ordered_pair(contacts,member.id,target.id);}
                            }
                        }
                        continue;
                    }
                    if !check_resting && relative == [0.; 3] {
                        continue;
                    }
                    for target in targets {
                        let bounds = swept_member_bounds(other, target);
                        if !crosses(start, relative, bounds) { continue; }
                        if let Some(map) = runs.as_deref_mut().filter(|_|body.local_mesh.is_some() || other.local_mesh.is_some()) {
                            let a = body.local_geometry(ctx,member.id).map(|(_,m)|m);
                            let b = other.local_geometry(ctx,target.id).map(|(_,m)|m);
                            if record_mesh_visits(map,contacts,member.id,target.id,
                                precise::sensor(body,member),a,precise::sensor(other,target),b,relative) { continue; }
                        }
                        if precise::moving_crossing(ctx,body,member,other,target,relative) {
                            insert_ordered_pair(contacts, &member.id, &target.id);
                        }
                    }
                }
            }
            if !moved {
                continue;
            }
            let mut terrain = TerrainVisits::default();
            let mut test = |col: &StaticCollider, meshes: &RefCell<precise::MeshCache>,
                            contacts: &mut BTreeSet<TouchPair>| {
                if member.can_collide && col.can_collide
                    && !touch_groups.is_some_and(|g|g.excludes(member.id,&col.id)) {
                    return;
                }
                if rotating && col.shape & precise::MESH != 0 {
                    if !col.can_touch || !area.overlaps(&col.bounds,TOUCH_MARGIN) { return; }
                    if let Some(mesh) = precise::MeshCache::lookup(meshes,ctx,col) {
                        if let Some(map)=runs.as_deref_mut() {
                            let post=geometry::PosedPrimitive {position:[0.;3],rotation:IDENTITY_ROT,
                                size:sub3(col.bounds.max,col.bounds.min),shape:1};
                            if let Some(info)=spin::sensor_visits(ctx,body,member,post,Some(&mesh)) {
                                record_visits(map,contacts,member.id,&col.id,info);
                                return;
                            }
                        }
                        if spin::sensor_mesh(body,member,&mesh,None,body.local_geometry(ctx,member.id).map(|(_,m)|m)) {
                            insert_ordered_pair(contacts,member.id,&col.id);
                        }
                        return;
                    }
                }
                if rotating && col.shape & precise::MESH == 0 {
                    if !col.can_touch || !area.overlaps(&col.bounds,TOUCH_MARGIN) {return;}
                    let Some(p)=precise::posed(ctx,&col.id,col.shape,col.bounds) else {return};
                    if let Some(map)=runs.as_deref_mut() {
                        if ctx.borrow().nodes.class_name(&col.id)==Some("Terrain") {
                            if terrain.collect_arc(col,p) { return; }
                        } else if let Some(info)=spin::sensor_visits(ctx,body,member,p,None) {
                            record_visits(map,contacts,member.id,&col.id,info);
                            return;
                        }
                    }
                    if spin::sensor_fixed(ctx,body,member,p) {
                        insert_ordered_pair(contacts,member.id,&col.id);
                    }
                    return;
                }
                if !col.can_touch || !crosses(start, delta, col.bounds) { return; }
                if runs.is_some() && ctx.borrow().nodes.class_name(&col.id)==Some("Terrain") {
                    let part = precise::sensor(body,member);
                    let source = body.local_geometry(ctx,member.id).map(|(_,m)|m);
                    if terrain.collect(ctx,col,part,source,delta) { return; }
                    // Unsupported mesh or exhausted work budget: keep the
                    // per-cell crossing test without guessing repeat counts.
                } else if let Some(map) = runs.as_deref_mut()
                    .filter(|_| body.local_mesh.is_some() || col.shape & precise::MESH != 0) {
                    let source = body.local_geometry(ctx,member.id).map(|(_,m)|m);
                    let fixed = precise::MeshCache::lookup(meshes,ctx,col);
                    // Scene meshes are already posed in world space.
                    let post = if fixed.is_some() {
                        Some(geometry::PosedPrimitive {position:[0.;3],rotation:IDENTITY_ROT,size:[1.;3],shape:1})
                    } else { precise::posed(ctx,&col.id,col.shape,col.bounds) };
                    if post.is_some_and(|p| record_mesh_visits(map,contacts,member.id,&col.id,
                        precise::sensor(body,member),source,p,fixed.as_deref(),delta)) { return; }
                }
                if precise::fixed_crossing(ctx,meshes,body,member.id,precise::sensor(body,member),col,delta) {
                    insert_ordered_pair(contacts, &member.id, &col.id);
                }
            };
            if member.can_collide && touch_groups.is_none() {
                scene.visit_triggers(area, |col| test(col,&scene.meshes,contacts));
                if colliders.terrain_triggers {
                    for col in colliders.terrain.iter().filter(|c| !c.can_collide) {
                        test(col,&scene.meshes,contacts);
                    }
                }
            } else {
                for (_, col) in colliders.nearby(area) {
                    test(col,&scene.meshes,contacts);
                }
            }
            passive.visit(area, |id, bounds| {
                if area.overlaps(&bounds,TOUCH_MARGIN) {
                    if let Some(col) = StaticCollider::passive(ctx,id,bounds) {
                        test(&col,&passive.meshes,contacts);
                    }
                }
                contacts.len() < MAX_ACTIVE_TOUCHES
            });
            if let Some(map) = runs.as_deref_mut() {
                terrain.finish(ctx,body,member,map,contacts);
            }
        }
    }
}

fn swept_member_bounds(body: &SimulatedAssembly, member: MemberView<'_>) -> Aabb3 {
    if body.members.is_empty() && member.half_size == body.collision_half() {
        return Aabb3::from_center_extents(body.step_start, body.step_extents);
    }
    let (pos, rot) = compose_frame(body.step_start, body.rot, *member.rel_pos, *member.rel_rot);
    Aabb3::from_center_extents(pos, world_extents(&rot, member.half_size))
}

// A later collider can shorten a sweep, invalidating all tentative hits
// beyond it. Preserve ties for adjoining faces, including on a bounce that
// ends out of contact. The common single-face case needs no allocation.
#[derive(Default)]
struct SweepContacts<'a> {
    first: Option<(&'a str, &'a str)>,
    ties: Vec<(&'a str, &'a str)>,
}

impl<'a> SweepContacts<'a> {
    fn consider(&mut self, member: &'a str, touch: bool, col: &'a StaticCollider, closer: bool) {
        if closer {
            self.first = None;
            self.ties.clear();
        }
        if touch && col.can_touch {
            if self.first.is_none() {
                self.first = Some((member, &col.id));
            } else if self.ties.len() < MAX_ACTIVE_TOUCHES - 1 {
                self.ties.push((member, &col.id));
            }
        }
    }

    fn finish(self, contacts: &mut BTreeSet<(String, String)>) {
        for (member, id) in self.first.into_iter().chain(self.ties) {
            insert_ordered_pair(contacts, member, id);
        }
    }
}

fn accumulate_forces(_ctx: &world::WorldRef, asm: &mut SimulatedAssembly, gravity: f64, h: f64, readings: &mut loads::Readings) {
    // The walking controller integrates gravity and horizontal speed itself.
    if asm.walk.is_some() {
        return;
    }
    let mut has_horiz_mover = false;

    // 1. Apply Humanoid horizontal controller if present and not overridden by Physics state.
    if let Some([wx, wz]) = asm.humanoid_walk_vel {
        if asm.movers.is_empty() {
            asm.lin_vel[0] = wx;
            asm.lin_vel[2] = wz;
            has_horiz_mover = wx != 0.0 || wz != 0.0;
        }
    }

    // 2. Apply Legacy BodyMovers & Modern Constraints.
    for mover in &asm.movers {
        match mover {
            MoverSpec::BodyVelocity { max_force, .. } => {
                has_horiz_mover |= max_force[0] > 0. || max_force[2] > 0.;
            }
            MoverSpec::BodyPosition(s) => {
                has_horiz_mover |= (s.p > 0. || s.d > 0.) && (s.limits[0] > 0. || s.limits[2] > 0.);
            }
            MoverSpec::Force {
                force,
                frame,
                location,
            } => {
                let force = mul_mat_vec(&frame.basis(&asm.rot), *force);
                let impulse = scale3(force, h);
                let mut torque = [0.; 3];
                has_horiz_mover |= impulse[0] != 0. || impulse[2] != 0.;
                asm.lin_vel = add3(asm.lin_vel, scale3(impulse, 1. / asm.mass));
                if let (Some(point), Some(mass)) = (location, &asm.inertia) {
                    let arm = mul_mat_vec(&asm.rot, sub3(*point, mass.center));
                    torque = cross3(arm, force);
                    asm.ang_vel = add3(asm.ang_vel, asm.spin(cross3(arm, impulse)));
                }
                if let Some((_, sample)) = readings.get_mut(frame.slot) {
                    sample.record(force, torque, false);
                }
            }
            // Velocity drives must see gravity and all other external forces.
            MoverSpec::BodyGyro { .. } | MoverSpec::BodyAngularVelocity { .. } => {}
            MoverSpec::LinearVelocity(_) | MoverSpec::AngularVelocity(_) => {}
            MoverSpec::AlignPosition(_) => has_horiz_mover = true,
            MoverSpec::AlignOrientation(_) => {}
            MoverSpec::Torque { torque, frame } => {
                let world_t = mul_mat_vec(&frame.basis(&asm.rot), *torque);
                readings[frame.slot].1.record([0.; 3], world_t, false);
                asm.ang_vel = add3(asm.ang_vel, asm.spin(scale3(world_t, h)));
            }
        }
    }

    // Gravity is an external force; servos must spend their force budget against it.
    if !asm.humanoid_flying {
        asm.lin_vel[1] -= gravity * h;
    }

    asm.horizontal_drive = has_horiz_mover;
}

fn clamp_motion(asm: &mut SimulatedAssembly) {
    // Clamp velocities to finite physical bounds.
    for v in &mut asm.lin_vel {
        if !v.is_finite() {
            *v = 0.0;
        } else {
            *v = v.clamp(-MAX_LINEAR_SPEED, MAX_LINEAR_SPEED);
        }
    }
    for w in &mut asm.ang_vel {
        if !w.is_finite() {
            *w = 0.0;
        } else {
            *w = w.clamp(-MAX_ANGULAR_SPEED, MAX_ANGULAR_SPEED);
        }
    }
}

fn integrate_rotation(asm: &mut SimulatedAssembly, h: f64) {
    let speed = len3(asm.ang_vel);
    if speed > 1.0e-8 && !asm.integrate_free_spin(h, speed) {
        integrate_fixed_axis(asm, h, speed);
    }
}

fn integrate_fixed_axis(asm: &mut SimulatedAssembly, h: f64, speed: f64) {
    let axis = scale3(asm.ang_vel, 1. / speed);
    let step_rot = axis_angle_matrix(axis, speed * h);
    let before = asm.rot;
    asm.rot = orthonormalize(mul_mat(&step_rot, &asm.rot));
    asm.keep_center(before);
}

#[allow(clippy::too_many_arguments)]
fn integrate_assembly(
    ctx: &world::WorldRef,
    nearby: &mut physics_walk::Nearby,
    asm: &mut SimulatedAssembly,
    index: usize,
    shapes: &compound::Shapes,
    mut summaries: Option<&mut summaries::Frame>,
    colliders: Colliders<'_>,
    surface_rows: &[SurfaceProps],
    no_collide: &CollisionFilter,
    h: f64,
    substep_contacts: &mut BTreeSet<(String, String)>,
    trace_end: Option<(f64,f64)>,
) {
    // 5. Integrate Linear Position with Swept/Resolved Static AABB Collisions (Restitution + Friction).
    let ext = world_extents(&asm.rot, asm.collision_half());
    asm.step_extents = ext;
    asm.floor_index = None;
    asm.other_supports = None;
    asm.resting_on = None;
    if asm.walk.is_some() {
        nearby.advance(ctx, asm, colliders, no_collide, h, substep_contacts, summaries);
        return;
    }
    if !asm.can_collide || colliders.is_empty() {
        if asm.free_ball() {
            if asm.walk_target {
                spin::record(asm, trace_end.map_or(0., |(end, _)| end - h), h, true);
            }
            integrate_rotation(asm, h);
        }
        asm.pos[0] += asm.lin_vel[0] * h;
        asm.pos[1] += asm.lin_vel[1] * h;
        asm.pos[2] += asm.lin_vel[2] * h;
        asm.grounded = false;
        return;
    }

    if asm.humanoid_id.is_none() && round::swept_fixed(asm,h,colliders,surface_rows,shapes.bounds(index,asm)) {
        asm.grounded = false;
        return round::advance(ctx, asm, colliders, surface_rows, no_collide, h, substep_contacts, summaries, trace_end);
    }

    // Resolve each axis in turn so subsequent sweeps use the corrected pose.
    asm.grounded = false;
    // Resolve floor traction first, then sweep the horizontal displacement.
    // Each axis owns the same interval; a rebound consumes only its time
    // to impact. Recast the remainder so a second obstacle cannot be skipped.
    let origin = asm.pos;
    let mut path = spin::AxisPath::default();
    for axis in [1, 0, 2] {
        let mut remaining = h;
        let mut stalled = false;
        for _ in 0..64 {
            let speed = asm.lin_vel[axis];
            let delta = speed * remaining;
            if delta == 0. && axis != 1 { break; }
            let start = asm.pos[axis];
            let (position, hit) = match axis {
                0 => shapes.sweep::<0>(index, asm, colliders, no_collide, delta, substep_contacts, summaries.as_deref_mut(), ctx),
                1 => shapes.sweep::<1>(index, asm, colliders, no_collide, delta, substep_contacts, summaries.as_deref_mut(), ctx),
                _ => shapes.sweep::<2>(index, asm, colliders, no_collide, delta, substep_contacts, summaries.as_deref_mut(), ctx),
            };
            asm.pos[axis] = position;
            let Some(hit) = hit else { break };
            let elapsed = if speed == 0. { 0. } else {
                ((position - start) / speed).clamp(0., remaining)
            };
            if trace_end.is_some() && (asm.can_touch || asm.walk_target) && elapsed > 1e-12 && remaining > elapsed {
                path.hit(axis, h - remaining + elapsed, position);
            }
            let floor = axis == 1 && speed <= 0.;
            if floor {
                asm.floor_index = Some(hit.first.index);
                asm.other_supports = (!hit.ties.is_empty()).then(||
                    hit.ties.iter().map(|p| colliders.get(p.index).id.clone()).collect());
            }
            if !axis_response(ctx, asm, hit, axis, colliders, surface_rows) {
                if floor && asm.lin_vel[axis] == 0. { asm.grounded = true; }
                break;
            }
            if stalled && elapsed <= 1e-9 {
                // Opposing faces leave no room for movement on this axis.
                asm.lin_vel[axis] = 0.;
                break;
            }
            stalled = elapsed <= 1e-9;
            remaining -= elapsed;
            if remaining <= 1e-12 { break; }
        }
    }
    if let Some((end, _)) = trace_end {
        path.record(asm, origin, end, h);
    }
}

// Axis-aligned contacts use the same friction budget as swept contacts:
// tangential slip can change by at most friction times the normal speed change.
fn axis_response(
    ctx: &world::WorldRef,
    body: &mut SimulatedAssembly,
    hit: compound::AxisHit,
    axis: usize,
    colliders: Colliders<'_>,
    surfaces: &[SurfaceProps],
) -> bool {
    let speed = body.lin_vel[axis];
    body.lin_vel[axis] = 0.;
    if body.humanoid_id.is_some() || speed == 0. { return false; }
    if (axis != 1 || speed > 0.) && (body.compound() || body.shape == 1) {
        let mut n = [0.; 3];
        n[axis] = -speed.signum();
        let patches = std::iter::once(&hit.first).chain(&hit.ties);
        body.lin_vel[axis] = speed;
        if round::oriented_box_support(ctx, body, colliders, surfaces, n,
            patches.map(|p| (p.member, p.index, p.area))).is_some()
        {
            return body.lin_vel[axis] * n[axis] > 1e-8;
        }
        body.lin_vel[axis] = 0.;
    }
    if axis == 1 && speed < 0. && body.ang_vel == [0.; 3]
        && (body.compound()
            || (body.shape == 1 && (!hit.ties.is_empty() || body.lin_vel != [0.; 3])
                && hit.first.area < 4. * body.half_size[0] * body.half_size[2]))
        && round::box_support(ctx, body, colliders, surfaces, -speed,
            std::iter::once(&hit.first).chain(&hit.ties).map(|p| (p.member, p.index, p.area))).is_some()
    {
        return body.lin_vel[axis] > 1e-8;
    }

    // Each patch gets a share of the load. Evaluate slip against the same
    // incoming velocity for every patch so opposing belts cancel at a seam.
    let mut weight = 0.;
    let mut response = [0.; 3];
    let mut hit = hit;
    let merged = !hit.ties.is_empty() && hit.first.area > 0. && round::uniform_support(
        ctx, colliders, surfaces, hit.first.member, hit.first.index, hit.first.point,
        hit.ties.iter().map(|p| (p.member, p.index, p.area)),
    );
    if merged {
        for patch in &hit.ties {
            hit.first.area += patch.area;
            let delta = sub3(patch.point, hit.first.point);
            hit.first.point = add3(hit.first.point, scale3(delta, patch.area / hit.first.area));
        }
    }
    let uniform = merged || hit.ties.is_empty();
    let split = !uniform && !body.horizontal_drive;
    let origin = hit.first.point;
    let mut centroid = [0.; 3];
    let mut moment = 0.;
    let mut spread = 0.;
    let mut twist = 0.;
    let extra = if merged { &[][..] } else { hit.ties.as_slice() };
    for patch in std::iter::once(hit.first).chain(extra.iter().copied()) {
        let col = colliders.get(patch.index);
        let material = if body.compound() {
            read_surface_props(ctx, &body.members[patch.member].id)
        } else {
            body.surface
        };
        let (mu, elasticity) = combine_surface_props(material, col.surface(surfaces));
        let motion = summaries::Motion::fixed(ctx, col);
        let surface = motion.at(patch.point);
        // Even a fully covered face can have unequal normal speeds.
        // The centroid alone would cancel a pitching platform's torque.
        if axis == 1 && speed < 0. && hit.ties.is_empty()
            && (motion.angular[0] != 0. || motion.angular[2] != 0.)
            && body.ang_vel == [0.; 3] && !body.compound() && body.shape == 1
            && patch.area >= 4. * body.half_size[0] * body.half_size[2]
            && round::box_support(ctx, body, colliders, surfaces, -speed,
                std::iter::once((patch.member, patch.index, patch.area))).is_some()
        {
            return body.lin_vel[axis] > 1e-8;
        }
        let approach = ((speed - surface[axis]) * speed.signum()).max(0.);
        // A low-restitution floor must not bounce forever on the
        // gravitational velocity accumulated in one integration step.
        let rebound = approach * contact_restitution(approach, elasticity);
        let normal_delta = approach + rebound;
        if uniform && axis == 1 && speed < 0.
            && body.lin_vel == [0.; 3] && body.ang_vel == [0.; 3]
            && !body.horizontal_drive && body.shape == 1 && col.shape == 1
            && !body.compound() && body.rot == IDENTITY_ROT && body.local_mesh.is_none()
            && patch.area > 0. && patch.area < 4. * body.half_size[0] * body.half_size[2]
            && (if rebound == 0. && surface == [0.; 3] && motion.angular == [0.; 3] {
                round::ledge_tip(body, &hit, colliders, normal_delta, mu)
            } else {
                hit.ties.is_empty() && round::box_support(ctx, body, colliders, surfaces,
                    -speed, std::iter::once((patch.member, patch.index, patch.area))).is_some()
            })
        {
            // Only recast a rising center. A descending center can still
            // have a separating contact because of the new rotation.
            return body.lin_vel[axis] > 1e-8;
        }
        let mut change = [0.; 3];
        if mu > 0. && normal_delta > 0. && !body.horizontal_drive {
            let mut slip = sub3(surface, body.lin_vel);
            slip[axis] = 0.;
            let magnitude = len3(slip);
            let budget = mu * normal_delta;
            if magnitude > 1e-9 {
                change = scale3(slip, (budget / magnitude).min(1.));
            }
            if axis == 1 && speed < 0. && surface[axis] == 0. && rebound == 0.
                && (body.pos[axis] - body.step_start[axis]).abs() < 1e-6
                && !split && body.shape == 1 && !body.compound() && body.rot == IDENTITY_ROT
                && body.ang_vel == [0.; 3] && body.local_mesh.is_none()
                && patch.area >= 4. * body.half_size[0] * body.half_size[2] * (1. - 1e-6)
            {
                if let Some((push, lift, tilt)) =
                    round::edge_tip(body.half_size, axis, slip, normal_delta, mu)
                {
                    body.lin_vel = add3(body.lin_vel, push);
                    body.lin_vel[axis] = lift;
                    body.ang_vel = [-tilt[2], 0., tilt[0]];
                    return true;
                }
            }
            let rate = motion.angular[axis] - body.ang_vel[axis];
            if rate.abs() > 1e-8 && patch.area > 0. && magnitude < budget {
                body.ensure_inertia(ctx);
                let mut normal = [0.; 3];
                normal[axis] = 1.;
                let cap = round::twist_limit(patch.area, budget, magnitude)
                    * body.mass * body.spin(normal)[axis];
                twist += patch.area * rate.clamp(-cap, cap);
            }
        }
        // Surface velocity transfers momentum, but the collider geometry
        // stays fixed. Never carry a body through a receding surface.
        change[axis] = -speed.signum() * (normal_delta - speed.abs()).max(0.);
        let area = patch.area.max(1e-12);
        if split {
            // Measure the friction couple separately from the common
            // translation. Equal traction on tiled ground must not twist
            // the body, even when the contact footprint is off-center.
            let mut r = sub3(patch.point, origin);
            r[axis] = 0.;
            centroid = add3(centroid, scale3(r, area));
            moment += area * cross3(r, change)[axis];
            spread += area * dot3(r, r);
        }
        weight += area;
        response = add3(response, scale3(change, area));
    }
    let translation = scale3(response, 1. / weight);
    body.lin_vel = add3(body.lin_vel, translation);
    body.ang_vel[axis] += twist / weight;
    if split {
        let couple = moment - cross3(centroid, translation)[axis];
        if couple.abs() > 1e-10 * weight {
            body.ensure_inertia(ctx);
            let mut normal = [0.; 3];
            normal[axis] = 1.;
            let inverse = body.spin(normal)[axis];
            // Stop at the best-fit relative angular speed if the patch
            // spacing would otherwise reverse the differential slip.
            let variance = spread - dot3(centroid, centroid) / weight;
            let gain = (body.mass * inverse / weight).min(1. / variance.max(1e-20));
            body.ang_vel[axis] += couple * gain;
        }
    }
    body.lin_vel[axis] != 0.
}

#[inline]
fn insert_ordered_pair(set: &mut BTreeSet<(String, String)>, a: &str, b: &str) {
    if set.len() >= MAX_ACTIVE_TOUCHES || a == b {
        return;
    }
    let pair = if a < b {
        (a.to_owned(), b.to_owned())
    } else {
        (b.to_owned(), a.to_owned())
    };
    set.insert(pair);
}

fn assembly_ignores_part(
    asm: &SimulatedAssembly,
    other_id: &str,
    no_collide: &CollisionFilter,
) -> bool {
    if no_collide.is_empty() {
        return false;
    }
    asm.parts().any(|m| no_collide.get(m.id).is_some_and(|s| s.contains(other_id)))
}

fn assemblies_ignore_collision(
    a: &SimulatedAssembly,
    b: &SimulatedAssembly,
    no_collide: &CollisionFilter,
) -> bool {
    if no_collide.is_empty() {
        return false;
    }
    a.parts().any(|ma| {
        no_collide
            .get(ma.id)
            .is_some_and(|set| b.parts().any(|mb| set.contains(mb.id)))
    })
}

fn solve_dynamic_collisions(
    ctx: &world::WorldRef,
    assemblies: &mut [SimulatedAssembly],
    order: &mut [usize],
    no_collide: &CollisionFilter,
    substep_contacts: &mut BTreeSet<(String, String)>,
    blocks: &mut ContactBlocks,
    mut fixed: Option<(Colliders<'_>, &mut physics_walk::Nearby<'_>)>,
) {
    // Resolve supports bottom-up, even when a falling box entered the solver
    // before the sleeping stack. Keep assembly indices stable for constraints.
    if order.len() > 2 {
        order.sort_unstable_by(|&i, &j| assemblies[i].pos[1].total_cmp(&assemblies[j].pos[1])
            .then(i.cmp(&j)));
    }
    let has_hulls = blocks.shapes.present();
    let limits = fixed.as_ref().map(|(c, _)| (*c, no_collide));
    let sweep_heads = blocks.rebuild_solids(order, assemblies);
    // Height order is not impact order. A panel can start spinning on one
    // walker and reach another whose initial straight cast was a miss.
    // Recast after each hit; leave support and resting pairs to the stack pass.
    let mut resolved_walkers = Vec::new();
    if order.len() > 2 && order.iter().any(|&i| assemblies[i].walk.is_some()) {
        // Cache one candidate per walker, not every possible pair. A
        // changed flight can invalidate an old winner or create a new hit.
        let mut walkers = std::mem::take(&mut blocks.walkers);
        walkers.clear();
        for (rank, &r) in order.iter().enumerate() {
            let rider = &assemblies[r];
            if rider.walk.is_some() {
                walkers.push(contact_blocks::WalkerCandidate {
                    since: 0., origin: rider.step_start,
                    rank, path: spin::walker_bounds(rider, blocks.shapes.bounds(r, rider)),
                    dirty: true, next: None, simultaneous: Vec::new(),
                });
            }
        }
        let mut elapsed = 0.;
        let mut impulses = Vec::new();
        let mut changed_paths = Vec::new();
        loop {
            for row in walkers.iter_mut().filter(|row| row.dirty) {
                row.dirty = false;
                row.next = None;
                row.simultaneous.clear();
                let r = order[row.rank];
                let saved = assemblies[r].step_start;
                assemblies[r].step_start = row.origin;
                let rider = &assemblies[r];
                let path = row.path;
                for (deck_rank, &d) in blocks.nearby_from(order, path, 0) {
                    let deck = &assemblies[d];
                    if deck.humanoid_id.is_some()
                        || !spin::walker_bounds(deck, blocks.shapes.bounds(d, deck)).overlaps(&path, 0.)
                        || resolved_walkers.contains(&(d, r))
                        || blocks.shapes.landing(rider, deck, d, no_collide).is_some() {
                        continue;
                    }
                    let Some(hit) = blocks.shapes.body_hit_since(rider, deck, d, no_collide, row.since) else { continue };
                    if hit.time < elapsed || hit.time >= 1. { continue; }
                    if row.next.is_some_and(|(_, old)| (old.time - hit.time).abs() <= 1e-8) {
                        row.simultaneous.push((deck_rank, hit));
                    } else if row.next.is_none_or(|(_, old)| hit.time < old.time) {
                        row.next = Some((deck_rank, hit));
                        row.simultaneous.clear();
                    }
                }
                assemblies[r].step_start = saved;
            }
            let Some((row, deck_rank, hit)) = walkers.iter_mut()
                .filter_map(|row| row.next.map(|(deck, hit)| (row, deck, hit)))
                .min_by(|a, b| a.2.time.total_cmp(&b.2.time)) else { break };
            let rank = row.rank;
            let (r, d) = (order[rank], order[deck_rank]);
            elapsed = hit.time;
            let saved = assemblies[r].step_start;
            assemblies[r].step_start = row.origin;
            let before = assemblies[r].pos;
            let velocity = assemblies[r].lin_vel;
            let mut dp = [0.; 3];
            let mut dv = [0.; 3];
            changed_paths.clear();
            let coupled = if row.simultaneous.is_empty() {
                false
            } else {
                row.simultaneous.push((deck_rank, hit));
                compound::BodyHit::coupled_side_impulses(&row.simultaneous, order, assemblies, r, ctx, &mut impulses)
            };
            let mut obstruction = compound::PushBlock::default();
            if coupled {
                obstruction = compound::BodyHit::blocked_push(&row.simultaneous, &impulses,
                    &mut assemblies[r], limits.map(|(c,f)| (ctx,c,f)), substep_contacts, blocks.substep);
                row.simultaneous.pop();
                for (&(rank2, second), &(impulse, _)) in row.simultaneous.iter().zip(&impulses) {
                    let d2 = order[rank2];
                    let [rider, b] = assemblies.get_disjoint_mut([r,d2]).unwrap();
                    second.resolve(rider, b, r, substep_contacts, limits.map(|(c,f)| (ctx,c,f)),
                        blocks.summaries.as_deref_mut(), blocks.substep, Some((impulse, &obstruction)));
                    dp = add3(dp, sub3(rider.pos, before));
                    dv = add3(dv, sub3(rider.lin_vel, velocity));
                    rider.pos = before;
                    rider.lin_vel = velocity;
                    blocks.shapes.refresh(d2, b);
                    let path = spin::walker_bounds(b, blocks.shapes.bounds(d2, b));
                    blocks.include_path(rank2, path);
                    resolved_walkers.push((d2,r));
                    changed_paths.push((rank2, path));
                }
            }
            let [rider, object] = assemblies.get_disjoint_mut([r,d]).unwrap();
            hit.resolve(rider, object, r, substep_contacts, limits.map(|(c,f)| (ctx,c,f)),
                blocks.summaries.as_deref_mut(), blocks.substep, coupled.then(|| (impulses.last().unwrap().0, &obstruction)));
            rider.pos = add3(rider.pos, dp);
            rider.lin_vel = add3(rider.lin_vel, dv);
            if coupled { obstruction.apply(rider); }
            rider.step_start = saved;
            // Express the outgoing segment in whole-step coordinates so
            // summaries and rotating casts keep their original time base.
            row.origin = sub3(row.origin, scale3(sub3(rider.pos, before), elapsed / (1. - elapsed)));
            row.since = elapsed;
            blocks.shapes.refresh(d, object);
            let changed = spin::walker_bounds(object, blocks.shapes.bounds(d, object));
            // Keep all visited positions in the broad phase, but never
            // include the extrapolated origin of the outgoing segment.
            let mut moved = spin::walker_bounds(rider, blocks.shapes.bounds(r, rider));
            moved.include(row.path);
            blocks.include_path(rank, moved);
            blocks.include_path(deck_rank, changed);
            for row in &mut walkers {
                if row.rank == rank { row.path = moved; }
                let affected = |id, path: Aabb3| row.next.is_some_and(|(old, _)| old == id)
                    || row.simultaneous.iter().any(|&(old, _)| old == id) || row.path.overlaps(&path, 0.);
                row.dirty = row.rank == rank || affected(deck_rank, changed)
                    || changed_paths.iter().any(|&(id, path)| affected(id, path));
            }
            resolved_walkers.push((d,r));
        }
        blocks.walkers = walkers;
        resolved_walkers.sort_unstable();
    }
    for (rank, &first) in order.iter().enumerate() {
        let mut next = rank + 1;
        while next < order.len() {
            if next % RUN == 0 && blocks.misses(next / RUN, {
                let body = &assemblies[first];
                let bounds = blocks.shapes.bounds(first, body);
                if sweep_heads { spin::walker_bounds(body, bounds) } else { bounds }
            }) {
                next += RUN;
                continue;
            }
            let second = order[next];
            next += 1;
            let (i, j) = (first.min(second), first.max(second));
            // Bottom-up order is right for stacks, but a falling rider may
            // have crossed several decks. Never load a surface hidden behind
            // an earlier landing, even if the final pose overlaps it.
            let walker = if assemblies[i].walk.is_some() && assemblies[j].humanoid_id.is_none() {
                Some((i,j))
            } else if assemblies[j].walk.is_some() && assemblies[i].humanoid_id.is_none() {
                Some((j,i))
            } else { None };
            let mut landing = None;
            let mut body_hit = None;
            if let Some((r, d)) = walker {
                if resolved_walkers.binary_search(&(d,r)).is_ok() { continue; }
                let rider = &assemblies[r];
                if let Some(hit) = blocks.shapes.landing(rider, &assemblies[d], d, no_collide) {
                    if hit.time > 1e-7 && order.len() > 2 {
                        let path = rider.contact_bounds().swept(sub3(rider.step_start, rider.pos));
                        let earlier = blocks.nearby_from(order, path, 0).any(|(_, &k)| {
                            k != d && assemblies[k].humanoid_id.is_none()
                                && blocks.shapes.landing(rider, &assemblies[k], k, no_collide)
                                    .is_some_and(|other| other.time + 1e-7 < hit.time)
                        });
                        if earlier { continue; }
                    }
                    landing = Some(if r == i {
                        (rider.contact_bounds(), hit.bounds, 0, hit.member, hit.depth, -1., hit.time)
                    } else {
                        (hit.bounds, rider.contact_bounds(), hit.member, 0, hit.depth, 1., hit.time)
                    });
                } else if let Some(hit) = blocks.shapes.moving_body_hit(rider, &assemblies[d], d, no_collide) {
                    // The root of a welded ceiling can sit above a later
                    // obstruction. Compare member impacts before dispatch.
                    if hit.time > 1e-7 && order.len() > 2 && rider.pos != rider.step_start {
                        let path = blocks.shapes.bounds(r, rider)
                            .swept(sub3(rider.step_start, rider.pos));
                        if blocks.nearby_from(order, path, 0).any(|(_, &k)| {
                            k != d && assemblies[k].humanoid_id.is_none()
                                && blocks.shapes.moving_body_hit(rider, &assemblies[k], k, no_collide)
                                    .is_some_and(|other| other.time + 1e-7 < hit.time)
                        }) { continue; }
                    }
                    body_hit = Some((r, hit));
                }
            }
            let (left, right) = assemblies.split_at_mut(j);
            let a = &mut left[i];
            let b = &mut right[0];

            let linked = (has_hulls && (a.compound() || b.compound()))
                || a.local_mesh.is_some() || b.local_mesh.is_some();
            let (ra, rb) = if first == i { (rank, next - 1) } else { (next - 1, rank) };
            if let Some((r, hit)) = body_hit {
                let room = limits.map(|(cols,filter)| (ctx,cols,filter));
                let frame = blocks.summaries.as_deref_mut();
                if r == i {
                    hit.resolve(a,b,r,substep_contacts,room,frame,blocks.substep,None);
                    blocks.shapes.refresh(j, b);
                } else {
                    hit.resolve(b,a,r,substep_contacts,room,frame,blocks.substep,None);
                    blocks.shapes.refresh(i, a);
                }
                blocks.moved(ra, i, a);
                blocks.moved(rb, j, b);
                continue;
            }
            let (Aabb3 { min: min_a, max: max_a }, Aabb3 { min: min_b, max: max_b }, part_a, part_b) = if let Some((ba,bb,ma,mb,..)) = landing {
                (ba,bb,ma,mb)
            } else if linked {
                let Some(pair) = blocks.shapes.narrow(ctx, i, a, j, b, no_collide, substep_contacts, blocks.summaries.as_deref_mut()) else {
                    continue;
                };
                match pair {
                    compound::Contact::Character(x,y,left,right) => (x,y,left,right),
                    compound::Contact::Members(hit) => {
                        hit.resolve(ctx,a,b,i,j,limits);
                        blocks.moved(ra,i,a);
                        blocks.moved(rb,j,b);
                        continue;
                    }
                }
            } else {
                (a.contact_bounds(), b.contact_bounds(), 0, 0)
            };

            let ox = max_a[0].min(max_b[0]) - min_a[0].max(min_b[0]);
            if ox <= 0.0 {
                continue;
            }
            let oy = max_a[1].min(max_b[1]) - min_a[1].max(min_b[1]);
            if oy <= 0.0 && landing.is_none() {
                continue;
            }
            let oz = max_a[2].min(max_b[2]) - min_a[2].max(min_b[2]);
            if oz <= 0.0 || (!linked && assemblies_ignore_collision(a, b, no_collide)) {
                continue;
            }
            if !linked && round::supported(a,b)
                && a.humanoid_id.is_none() && b.humanoid_id.is_none()
            {
                let contact = round::contact(a,b);
                let Some((face, depth)) = contact else { continue };
                if depth <= 0. { continue; }
                if a.can_touch && b.can_touch {
                    insert_ordered_pair(substep_contacts, &a.root_id, &b.root_id);
                }
                if let Some(frame) = blocks.summaries.as_deref_mut() {
                    frame.pair(&a.root_id, &b.root_id, summaries::Motion::of(a), summaries::Motion::of(b), face);
                }
                round::resolve(ctx, a, b, i, j, face, depth, limits);
                blocks.moved(ra, i, a);
                blocks.moved(rb, j, b);
                continue;
            }
            if !linked && landing.is_none() && !precise::dynamic(a,b) {
                continue;
            }

            if landing.is_some() {
                let (aid, ta) = a.contact_id(part_a);
                let (bid, tb) = b.contact_id(part_b);
                if ta && tb { insert_ordered_pair(substep_contacts, aid, bid); }
            } else if !linked && a.can_touch && b.can_touch {
                insert_ordered_pair(substep_contacts, &a.root_id, &b.root_id);
            }

            let overlaps = [ox, oy, oz];
            let mut axis = 0usize;
            if overlaps[1] < overlaps[axis] {
                axis = 1;
            }
            if overlaps[2] < overlaps[axis] {
                axis = 2;
            }
            if landing.is_some() { axis = 1; }
            let pen = landing.map_or(overlaps[axis], |hit| hit.4);
            let ca = 0.5 * (min_a[axis] + max_a[axis]);
            let cb = 0.5 * (min_b[axis] + max_b[axis]);
            let sign = landing.map_or(if cb >= ca { 1.0 } else { -1.0 }, |hit| hit.5);
            if let Some((ba,bb,ma,mb,_,_,time)) = landing {
                if let Some(frame) = blocks.summaries.as_deref_mut() {
                    // Express B at impact relative to A's final frame;
                    // swept_pair translates both back to the hit instant.
                    let shift = scale3(sub3(sub3(b.step_start,b.pos), sub3(a.step_start,a.pos)), 1.-time);
                    let other = Aabb3 { min: add3(bb.min,shift), max: add3(bb.max,shift) };
                    frame.swept_pair(a,b,a.contact_id(ma).0,b.contact_id(mb).0,time,
                        summaries::Face::between(ba, other, axis, -sign), None);
                }
            } else if !linked {
                if let Some(frame) = blocks.summaries.as_deref_mut() {
                    frame.pair(&a.root_id, &b.root_id, summaries::Motion::of(a), summaries::Motion::of(b),
                        summaries::Face::between(a.contact_bounds(), b.contact_bounds(), axis, -sign));
                }
            }

            // A lower body supported by the floor cannot absorb a downward
            // impulse. Reintroducing that velocity each step keeps both
            // halves of an otherwise stationary stack awake indefinitely.
            let support_a = axis == 1 && sign > 0.0 && a.grounded;
            let support_b = axis == 1 && sign < 0.0 && b.grounded;
            let inv_ma = if support_a { 0. } else { 1.0 / a.mass };
            let inv_mb = if support_b { 0. } else { 1.0 / b.mass };
            let inv_sum = inv_ma + inv_mb;

            if support_a {
                b.pos[1] += pen;
                b.grounded = true;
                b.resting_on = Some((i, Some(part_a)));
            } else if support_b {
                a.pos[1] += pen;
                a.grounded = true;
                a.resting_on = Some((j, Some(part_b)));
            } else {
                a.pos[axis] -= sign * pen * (inv_ma / inv_sum);
                b.pos[axis] += sign * pen * (inv_mb / inv_sum);
            }

            let mut normal = [0.0; 3];
            normal[axis] = sign;
            let rv = sub3(b.lin_vel, a.lin_vel);
            let vn = dot3(rv, normal);
            if vn < 0.0 {
                let (fric, mut elast) = combine_surface_props(
                    a.contact_surface(ctx, part_a), b.contact_surface(ctx, part_b));
                elast = if a.humanoid_id.is_some() || b.humanoid_id.is_some() {
                    0.
                } else {
                    contact_restitution(-vn, elast)
                };
                let j_n = -(1.0 + elast) * vn / inv_sum;
                a.lin_vel[axis] -= sign * j_n * inv_ma;
                b.lin_vel[axis] += sign * j_n * inv_mb;

                if fric > 0.0 {
                    let rv_post = sub3(b.lin_vel, a.lin_vel);
                    let vt = sub3(rv_post, scale3(normal, dot3(rv_post, normal)));
                    let vt_len = len3(vt);
                    if vt_len > 1.0e-6 {
                        let t_dir = scale3(vt, 1.0 / vt_len);
                        let j_t = (vt_len / inv_sum).min(fric * j_n);
                        a.lin_vel = add3(a.lin_vel, scale3(t_dir, j_t * inv_ma));
                        b.lin_vel = sub3(b.lin_vel, scale3(t_dir, j_t * inv_mb));
                    }
                }
            }
            // A driven lift can support a walker without standing on a
            // floor itself. Keep its finite mass in the impulse above;
            // only report support while it resists free fall and the
            // rider is not separating from the deck.
            if axis == 1 && (a.walk.is_some() || b.walk.is_some()) {
                let (rider, deck, index, part, top, inverse) = if sign > 0. {
                    (&mut *b, &mut *a, i, part_a, max_a[1], inv_ma)
                } else {
                    (&mut *a, &mut *b, j, part_b, max_b[1], inv_mb)
                };
                let supported = deck.grounded || (deck.walk.is_none()
                    && deck.lin_vel[1] > deck.freefall_y + 1e-7
                    && rider.lin_vel[1] <= deck.lin_vel[1] + 1e-7);
                if rider.walk.is_some() {
                    let mut drop = pen * (inverse / inv_sum);
                    if let Some((cols, nearby)) = fixed.as_mut() {
                        let blocked = nearby.lift_blocked(ctx, *cols, rider, pen - drop, no_collide, substep_contacts);
                        if blocked > 0. {
                            rider.pos[1] -= blocked;
                            rider.lin_vel[1] = rider.lin_vel[1].min(0.);
                            if !deck.grounded {
                                let room = round::clearance(ctx, deck, [0.,-1.,0.], blocked, *cols, no_collide);
                                deck.pos[1] -= room;
                                deck.lin_vel[1] = deck.lin_vel[1].min(0.);
                                drop += room;
                            }
                        }
                    }
                    if supported {
                        rider.grounded = true;
                        rider.resting_on = Some((index, Some(part)));
                        physics_walk::ride(rider, deck, top - drop);
                    }
                }
            }
            blocks.moved(ra, i, a);
            blocks.moved(rb, j, b);
        }
    }
}

// Keys borrow the scene, not the bodies the solver mutates. A loose body's
// virtual member and the first member of a weld both have index zero.
type MemberLookup<'a> = HashMap<&'a str, (usize, usize), foldhash::fast::RandomState>;

fn build_mechanical_constraint_spec(
    ctx: &world::WorldRef,
    joint: JointInputs<'_>,
    member_lookup: &MemberLookup<'_>,
    bodies: &[SimulatedAssembly],
    clock: &dyn Fn() -> f64,
) -> Option<MechanicalConstraintSpec> {
    let JointInputs { id, cls, att0: att0_id, att1: att1_id, part0, part1 } = joint;
    let legacy = legacy_axis(cls);
    let mut ep0 = resolve_constraint_endpoint(ctx, &att0_id, part0, member_lookup, bodies, legacy.then_some((id,"C0")))?;
    let mut ep1 = resolve_constraint_endpoint(ctx, &att1_id, part1, member_lookup, bodies, legacy.then_some((id,"C1")))?;
    match (&ep0, &ep1) {
        (ConstraintEndpoint::Static { .. }, ConstraintEndpoint::Static { .. }) => return None,
        (
            ConstraintEndpoint::Assembly { asm_idx: a, .. },
            ConstraintEndpoint::Assembly { asm_idx: b, .. },
        ) if a == b => return None,
        _ => {}
    }

    let kind = match cls {
        "AnimationConstraint" => ConstraintKind::Animation(Box::new(animation::Drive::read(ctx, id)?)),
        "TorsionSpringConstraint" => ConstraintKind::Torsion(torsion::Spring::read(ctx, id)),
        "PlaneConstraint" => ConstraintKind::Plane,
        "BallSocketConstraint" | "UniversalConstraint" =>
            ConstraintKind::Socket(physics_socket::Socket::read(ctx, id, cls)),
        "LineForce" => {
            let line = physics_line::Line::read(ctx, id)?;
            if !line.reaction && matches!(ep0, ConstraintEndpoint::Static { .. }) {
                return None;
            }
            if line.centered {
                for (endpoint, part) in [(&mut ep0, part0), (&mut ep1, part1)] {
                    if let ConstraintEndpoint::Static { world_pos, velocity, angular, .. } = endpoint {
                        // The center translates without the orbital velocity
                        // of the welded member or its offset attachment.
                        *world_pos = physics_line::Line::center(ctx, part)?;
                        if ctx.borrow().nodes.class_name(part) != Some("Terrain") {
                            *velocity = read_vec3_prop(ctx, part, "AssemblyLinearVelocity").unwrap_or_default();
                        }
                        *angular = [0.; 3];
                    }
                }
            }
            ConstraintKind::Line(line)
        }
        "SpringConstraint" => {
            let stiffness = read_number(ctx, id, "Stiffness").unwrap_or(0.0).max(0.0);
            let damping = read_number(ctx, id, "Damping").unwrap_or(0.0).max(0.0);
            let free_length = read_number(ctx, id, "FreeLength").unwrap_or(1.0).max(0.0);
            let max_force = read_number_allow_inf(ctx, id, "MaxForce")
                .unwrap_or(f64::INFINITY)
                .max(0.0);
            let limits_enabled = read_bool(ctx, id, "LimitsEnabled").unwrap_or(false);
            let min_length = read_number(ctx, id, "MinLength").unwrap_or(0.0).max(0.0);
            let max_length = read_number(ctx, id, "MaxLength")
                .unwrap_or(5.0)
                .max(min_length);
            ConstraintKind::Spring {
                stiffness,
                damping,
                free_length,
                max_force,
                limits_enabled,
                min_length,
                max_length,
            }
        }
        "RopeConstraint" => {
            let length = read_number(ctx, id, "Length").unwrap_or(5.0).max(0.0);
            let restitution = read_number(ctx, id, "Restitution")
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            ConstraintKind::Rope {
                length,
                restitution,
                winch: physics_winch::Winch::read(ctx, id, length),
            }
        }
        "RodConstraint" => {
            let length = read_number(ctx, id, "Length").unwrap_or(5.0).max(0.0);
            ConstraintKind::Rod { length, limits: rod::limits(ctx, id) }
        }
        "HingeConstraint" => ConstraintKind::Hinge(Box::new(cylinder::Spin::hinge(ctx, id))),
        "Rotate" | "RotateV" | "RotateP" =>
            ConstraintKind::Hinge(Box::new(cylinder::Spin::surface(ctx, id, cls, part0, Some(clock)))),
        "PrismaticConstraint" | "CylindricalConstraint" => {
            let actuator_type = read_enum_val(ctx, id, "ActuatorType").unwrap_or(0);
            let velocity = read_number(ctx, id, "Velocity").unwrap_or(0.0);
            let speed = read_number_allow_inf(ctx, id, "Speed")
                .unwrap_or(0.0)
                .max(0.0);
            let motor_max_force = read_number_allow_inf(ctx, id, "MotorMaxForce")
                .unwrap_or(0.0)
                .max(0.0);
            let motor_max_accel = read_number_allow_inf(ctx, id, "MotorMaxAcceleration")
                .unwrap_or(f64::INFINITY)
                .max(0.0);
            let servo_max_force = read_number_allow_inf(ctx, id, "ServoMaxForce")
                .unwrap_or(0.0)
                .max(0.0);
            let target_position = read_number(ctx, id, "TargetPosition").unwrap_or(0.0);
            let limits_enabled = read_bool(ctx, id, "LimitsEnabled").unwrap_or(false);
            let lower_limit = read_number(ctx, id, "LowerLimit").unwrap_or(0.0);
            let upper_limit = read_number(ctx, id, "UpperLimit").unwrap_or(5.0);
            let restitution = read_number(ctx, id, "Restitution")
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            ConstraintKind::Prismatic {
                spin: (cls == "CylindricalConstraint").then(|| Box::new(cylinder::Spin::read(ctx, id))),
                responsiveness: read_number(ctx, id, "LinearResponsiveness").unwrap_or(18.).max(0.),
                actuator_type,
                velocity,
                speed,
                motor_max_force,
                motor_max_accel,
                servo_max_force,
                target_position,
                limits_enabled,
                lower_limit,
                upper_limit,
                restitution,
            }
        }
        _ => return None,
    };

    Some(MechanicalConstraintSpec {
        id: id.to_owned(),
        class: cls.to_owned(),
        att0_id,
        att1_id,
        ep0,
        ep1,
        kind,
    })
}

fn resolve_constraint_endpoint(
    ctx: &world::WorldRef,
    att_id: &str,
    part_id: &str,
    member_lookup: &MemberLookup<'_>,
    bodies: &[SimulatedAssembly],
    legacy: Option<(&str,&str)>,
) -> Option<ConstraintEndpoint> {
    // JointInputs already resolved both parts. Only walk back up the
    // hierarchy when a nested attachment contributes to the local pose.
    let (att_lp, att_lr) = if let Some((id,key)) = legacy {
        physics_joints::rotate_offset(ctx,id,key)?
    } else if ctx.borrow().nodes.live_parent_str(att_id).as_deref() == Some(part_id) {
        read_constraint_offset(ctx, att_id, true)
    } else {
        attachment_on_body(ctx, &ctx.borrow(), att_id)?.1
    };
    if let Some(&(asm_idx, index)) = member_lookup.get(part_id) {
        let (local_pos, local_rot) = match bodies[asm_idx].members.get(index) {
            Some(m) => compose_frame(m.rel_pos, m.rel_rot, att_lp, att_lr),
            None => (att_lp, att_lr),
        };
        return Some(ConstraintEndpoint::Assembly {
            asm_idx,
            local_pos,
            local_rot,
        });
    }
    let (pp, pr) = read_part_frame(ctx, part_id)?;
    let (world_pos, world_rot) = compose_frame(pp, pr, att_lp, att_lr);
    let (velocity, angular) = support_motion(ctx, part_id, pp, world_pos);
    Some(ConstraintEndpoint::Static { world_pos, world_rot, velocity, angular })
}

fn support_motion(
    ctx: &world::WorldRef,
    part_id: &str,
    pp: [f64; 3],
    world_pos: [f64; 3],
) -> ([f64; 3], [f64; 3]) {
    support_point_motion(ctx, part_id, world_pos, || pp)
}

fn support_point_motion(
    ctx: &world::WorldRef,
    part_id: &str,
    world_pos: [f64; 3],
    fallback_center: impl FnOnce() -> [f64; 3],
) -> ([f64; 3], [f64; 3]) {
    if ctx.borrow().nodes.class_name(part_id) == Some("Terrain") {
        return ([0.; 3], [0.; 3]);
    }
    // Infinite effective mass prevents writes, but a moving anchor or an
    // omitted body still contributes its point speed to relative motion.
    let linear = read_vec3_prop(ctx, part_id, "AssemblyLinearVelocity").unwrap_or_default();
    let angular = read_vec3_prop(ctx, part_id, "AssemblyAngularVelocity").unwrap_or_default();
    let velocity = if angular == [0.; 3] {
        linear
    } else {
        let center = geometry::assembly_center_for_motion(ctx, part_id).unwrap_or_else(fallback_center);
        add3(linear, cross3(angular, sub3(world_pos, center)))
    };
    (velocity, angular)
}

// Advance a virtual support between samples without writing the source
// assembly. Integrate the rotating tangent exactly around its moving COM.
fn advance_support(
    rotation: &mut [f64; 9],
    angular: [f64; 3],
    point: Option<(&mut [f64; 3], [f64; 3])>,
    h: f64,
) -> [f64; 3] {
    let speed = len3(angular);
    if speed <= 1e-8 {
        return point.map_or([0.; 3], |(v, _)| scale3(*v, h));
    }
    let axis = scale3(angular, 1. / speed);
    let turn = axis_angle_matrix(axis, speed * h);
    *rotation = mul_mat(&turn, rotation);
    let Some((velocity, linear)) = point else { return [0.; 3] };
    let tangent = sub3(*velocity, linear);
    let next = mul_mat_vec(&turn, tangent);
    *velocity = add3(linear, next);
    let arc = scale3(cross3(axis, sub3(tangent, next)), 1. / speed);
    add3(scale3(linear, h), arc)
}

fn eval_endpoint(
    ep: &ConstraintEndpoint,
    assemblies: &[SimulatedAssembly],
) -> ([f64; 3], [f64; 9], [f64; 3], [f64; 3], f64, f64) {
    match *ep {
        ConstraintEndpoint::Static {
            world_pos,
            world_rot,
            velocity,
            angular,
        } => (world_pos, world_rot, velocity, angular, 0.0, 0.0),
        ConstraintEndpoint::Assembly {
            asm_idx,
            local_pos,
            local_rot,
        } => {
            let asm = &assemblies[asm_idx];
            let (wp, wr) = compose_frame(asm.pos, asm.rot, local_pos, local_rot);
            let r_arm = sub3(wp, asm.center());
            let wv = add3(asm.lin_vel, cross3(asm.ang_vel, r_arm));
            let inertia = (asm.mass
                * (asm.half_size[0] * asm.half_size[0]
                    + asm.half_size[1] * asm.half_size[1]
                    + asm.half_size[2] * asm.half_size[2])
                / 3.0)
                .max(0.1);
            (wp, wr, wv, asm.ang_vel, 1.0 / asm.mass, 1.0 / inertia)
        }
    }
}

fn apply_constraint_actuators(
    mc: &MechanicalConstraintSpec,
    assemblies: &mut [SimulatedAssembly],
    h: f64,
) {
    if let ConstraintKind::Torsion(spring) = mc.kind {
        spring.apply(mc, assemblies, h);
        return;
    }
    if let ConstraintKind::Socket(socket) = mc.kind {
        socket.damp(mc, assemblies, h);
        return;
    }
    if let ConstraintKind::Line(line) = mc.kind {
        line.apply(mc, assemblies, h);
        return;
    }
    let (p0, r0, v0, _, inv_m0, _) = eval_endpoint(&mc.ep0, assemblies);
    let (p1, r1, v1, _, inv_m1, _) = eval_endpoint(&mc.ep1, assemblies);

    match mc.kind {
        ConstraintKind::Spring {
            stiffness,
            damping,
            free_length,
            max_force,
            ..
        } => {
            if (stiffness <= 0.0 && damping <= 0.0) || max_force <= 0.0 {
                return;
            }
            let delta = sub3(p1, p0);
            let dist = len3(delta);
            let dir = if dist > 1.0e-6 {
                scale3(delta, 1.0 / dist)
            } else {
                [0.0, 1.0, 0.0]
            };
            let rel_v = dot3(sub3(v1, v0), dir);
            // Solve force against the next extension and point velocity.
            // Both lever arms affect effective mass, even on a light spring.
            let inverse = mc.ep0.response(assemblies, p0, dir) + mc.ep1.response(assemblies, p1, dir);
            let drag = damping + stiffness * h;
            let force = -(stiffness * (dist - free_length) + drag * rel_v)
                / (1. + h * drag * inverse);
            if force.is_finite() {
                let impulse = scale3(dir, force.clamp(-max_force, max_force) * h);
                mc.ep0.push(assemblies, p0, scale3(impulse, -1.));
                mc.ep1.push(assemblies, p1, impulse);
            }
        }
        ConstraintKind::Hinge(ref spin) => {
            if mc.ep0.body().is_some() && mc.ep1.body().is_some() {
                spin.drive(mc, assemblies, h, &r0, &r1, p1);
            }
        }
        ConstraintKind::Prismatic {
            ref spin,
            limits_enabled,
            lower_limit,
            upper_limit,
            ..
        } => {
            // Fixed cylinders solve both motors together after gravity.
            let inv_sum = inv_m0 + inv_m1;
            if inv_sum <= 0. || (spin.is_some() && (inv_m0 == 0. || inv_m1 == 0.)) {
                return;
            }
            let locked = limits_enabled && lower_limit == upper_limit;
            let mut axis = normalize3(col0(&r0));
            if axis == [0.0; 3] {
                axis = [1.0, 0.0, 0.0];
            }
            let s = dot3(sub3(p1, p0), axis);
            let vs = dot3(sub3(v1, v0), axis);
            let drive = slider::drive_limits(&mc.kind, s, h).filter(|_| !locked);
            let Some(drive) = drive else {
                if let Some(spin) = spin {
                    spin.drive(mc, assemblies, h, &r0, &r1, p1);
                }
                return;
            };
            if let (Some(i), Some(j)) = (mc.ep0.body(), mc.ep1.body()) {
                if let Ok([a, b]) = assemblies.get_disjoint_mut([i, j]) {
                    let pivot = spin.as_ref().map(|spin| {
                        let axis = col0(&r1);
                        let rate = dot3(axis, sub3(b.ang_vel, a.ang_vel));
                        let pivot = slider::Pivot { point: p1, axis, stop: spin.angular_stop(&r0, &r1) };
                        (pivot, spin.request(rate, h, &r0, &r1))
                    });
                    slider::drive_pair(a, b, axis, p1, pivot, drive);
                }
                return;
            }
            let limit_dv = drive.max_impulse * inv_sum;
            let applied_dv = drive.change(vs).clamp(-limit_dv, limit_dv);
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                assemblies[asm_idx].lin_vel = sub3(
                    assemblies[asm_idx].lin_vel,
                    scale3(axis, applied_dv * (inv_m0 / inv_sum)),
                );
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                assemblies[asm_idx].lin_vel = add3(
                    assemblies[asm_idx].lin_vel,
                    scale3(axis, applied_dv * (inv_m1 / inv_sum)),
                );
            }
        }
        _ => {}
    }
}

fn project_distance_constraint(
    ep0: &ConstraintEndpoint,
    ep1: &ConstraintEndpoint,
    assemblies: &mut [SimulatedAssembly],
    target_len: f64,
    restitution: f64,
    only_when_greater: bool,
    only_when_less: bool,
) -> bool {
    let (p0, _, v0, _, inv_m0, _) = eval_endpoint(ep0, assemblies);
    let (p1, _, v1, _, inv_m1, _) = eval_endpoint(ep1, assemblies);
    let inv_sum = inv_m0 + inv_m1;
    if inv_sum <= 0.0 {
        return false;
    }
    let delta = sub3(p1, p0);
    let dist = len3(delta);
    // At the stop, relative speed can violate the limit even when the
    // position needs no correction. A zero lower bound cannot be crossed.
    if only_when_greater && dist + 1e-12 < target_len {
        return false;
    }
    if only_when_less && (target_len == 0. || dist > target_len) {
        return false;
    }
    let dir = if dist > 1.0e-6 {
        scale3(delta, 1.0 / dist)
    } else {
        [0.0, 1.0, 0.0]
    };
    let err = dist - target_len;
    if let ConstraintEndpoint::Assembly { asm_idx, .. } = *ep0 {
        let corr = scale3(dir, err * (inv_m0 / inv_sum));
        assemblies[asm_idx].pos = add3(assemblies[asm_idx].pos, corr);
        if corr[1] > 1.0e-4 {
            assemblies[asm_idx].grounded = false;
        }
    }
    if let ConstraintEndpoint::Assembly { asm_idx, .. } = *ep1 {
        let corr = scale3(dir, err * (inv_m1 / inv_sum));
        assemblies[asm_idx].pos = sub3(assemblies[asm_idx].pos, corr);
        if -corr[1] > 1.0e-4 {
            assemblies[asm_idx].grounded = false;
        }
    }

    let vn = dot3(sub3(v1, v0), dir);
    let violates_vel = if only_when_greater {
        vn > 0.0
    } else if only_when_less {
        vn < 0.0
    } else {
        true
    };
    if violates_vel {
        let e = if vn.abs() > BOUNCE_VELOCITY_THRESHOLD {
            restitution
        } else {
            0.0
        };
        // Correct the speed at the attachment, not the center of mass.
        let q0 = add3(p0, scale3(dir, err * inv_m0 / inv_sum));
        let q1 = sub3(p1, scale3(dir, err * inv_m1 / inv_sum));
        let inverse = ep0.response(assemblies, q0, dir) + ep1.response(assemblies, q1, dir);
        let impulse = scale3(dir, -(1.0 + e) * vn / inverse);
        ep0.push(assemblies, q0, scale3(impulse, -1.));
        ep1.push(assemblies, q1, impulse);
    }
    err.abs() > 1e-8 || (violates_vel && vn.abs() > 1e-8)
}

fn project_plane(mc: &MechanicalConstraintSpec, bodies: &mut [SimulatedAssembly]) -> bool {
    let (p0, r0, v0, w0, im0, _) = eval_endpoint(&mc.ep0, bodies);
    let (p1, _, v1, _, im1, _) = eval_endpoint(&mc.ep1, bodies);
    let sum = im0 + im1;
    if sum <= 0. {
        return false;
    }
    let normal = col0(&r0);
    let offset = sub3(p1, p0);
    let distance = dot3(offset, normal);
    for (ep, weight) in [(&mc.ep0, im0), (&mc.ep1, -im1)] {
        if let Some(i) = ep.body() {
            let shift = scale3(normal, distance * weight / sum);
            bodies[i].pos = add3(bodies[i].pos, shift);
            if shift[1] > 1e-4 {
                bodies[i].grounded = false;
            }
        }
    }
    // The plane rotates with Attachment0. Evaluate its velocity at the
    // projected Attachment1, and exchange impulses at that same point.
    let speed = dot3(sub3(sub3(v1, v0), cross3(w0, offset)), normal);
    if speed == 0. {
        return distance.abs() > 1e-8;
    }
    let point = sub3(p1, scale3(normal, distance * im1 / sum));
    let response = mc.ep0.response(bodies, point, normal) + mc.ep1.response(bodies, point, normal);
    if response > 0. && speed.is_finite() {
        let impulse = scale3(normal, speed / response);
        mc.ep0.push(bodies, point, impulse);
        mc.ep1.push(bodies, point, scale3(impulse, -1.));
    }
    distance.abs() > 1e-8 || speed.abs() > 1e-8
}

fn project_mechanical_constraint(
    mc: &MechanicalConstraintSpec,
    assemblies: &mut [SimulatedAssembly],
) {
    match mc.kind {
        ConstraintKind::Torsion(spring) => spring.project(mc, assemblies),
        ConstraintKind::Plane => { project_plane(mc, assemblies); }
        ConstraintKind::Socket(socket) => {
            socket.project_angles(mc, assemblies);
            physics_socket::pin(mc, assemblies);
        }
        ConstraintKind::Line(_) | ConstraintKind::Animation(_) => {}
        ConstraintKind::Spring {
            limits_enabled,
            min_length,
            max_length,
            ..
        } => {
            if limits_enabled {
                if max_length == 0. {
                    physics_socket::pin(mc, assemblies);
                    return;
                }
                project_distance_constraint(
                    &mc.ep0,
                    &mc.ep1,
                    assemblies,
                    min_length,
                    0.0,
                    false,
                    true,
                );
                project_distance_constraint(
                    &mc.ep0,
                    &mc.ep1,
                    assemblies,
                    max_length,
                    0.0,
                    true,
                    false,
                );
            }
        }
        ConstraintKind::Rope {
            length,
            restitution,
            ..
        } => {
            if length == 0. {
                physics_socket::pin(mc, assemblies);
                return;
            }
            project_distance_constraint(
                &mc.ep0,
                &mc.ep1,
                assemblies,
                length,
                restitution,
                true,
                false,
            );
        }
        ConstraintKind::Rod { length, limits } => {
            rod::project(mc, assemblies, length, limits);
        }
        ConstraintKind::Hinge(ref spin) => spin.hinge_project(mc, assemblies),
        ConstraintKind::Prismatic {
            ref spin,
            limits_enabled,
            lower_limit,
            upper_limit,
            restitution,
            ..
        } => {
            // 1. Lock relative orientation of slider Attachment1 to rail Attachment0.
            let (start0, r0_init, vel0, spin0, inv_m0, inv_i0) = eval_endpoint(&mc.ep0, assemblies);
            let (start1, r1_init, vel1, spin1, inv_m1, inv_i1) = eval_endpoint(&mc.ep1, assemblies);
            // Both impacts use the same incoming pose and velocities. An
            // angular rebound changes the speed at an offset attachment;
            // that change isn't a second incoming rail impact.
            let simultaneous = spin.as_ref().filter(|_| limits_enabled).and_then(|spin| {
                let axis = col0(&r0_init);
                let station = dot3(sub3(start1, start0), axis);
                let rail = slider::Stop::at(station, lower_limit.min(upper_limit), lower_limit.max(upper_limit));
                if !matches!(rail, slider::Stop::Lower | slider::Stop::Upper) {
                    return None;
                }
                let angular = spin.angular_stop(&r0_init, &r1_init)?;
                let rate = dot3(sub3(spin1, spin0), col0(&r1_init));
                if !angular.blocks(rate) {
                    return None;
                }
                let slide = dot3(sub3(vel1, vel0), axis);
                // A separating rail can become loaded by the twist impulse.
                // It resists penetration but has no incident speed to bounce.
                let target = rail.target(slide, restitution).unwrap_or(0.);
                Some(slider::Impact { rail, slide, rate, target, angular })
            });
            if let Some(spin) = spin {
                spin.project(mc, assemblies);
            } else if inv_i0 > 0. && inv_i1 > 0. {
                slider::align(mc, assemblies);
            } else if inv_i1 > 0.0 && inv_i0 == 0.0 {
                if let ConstraintEndpoint::Assembly {
                    asm_idx,
                    local_rot,
                    ..
                } = mc.ep1
                {
                    assemblies[asm_idx].rot =
                        orthonormalize(mul_mat(&r0_init, &transpose_mat(&local_rot)));
                    assemblies[asm_idx].ang_vel = spin0;
                }
            } else if inv_i0 > 0.0 && inv_i1 == 0.0 {
                if let ConstraintEndpoint::Assembly {
                    asm_idx,
                    local_rot,
                    ..
                } = mc.ep0
                {
                    assemblies[asm_idx].rot =
                        orthonormalize(mul_mat(&r1_init, &transpose_mat(&local_rot)));
                    assemblies[asm_idx].ang_vel = spin1;
                }
            }

            // 2. Project perpendicular position & velocity onto Attachment0 X-axis, plus linear limits.
            let (p0, r0, v0, w0, _, _) = eval_endpoint(&mc.ep0, assemblies);
            let (p1, r1, v1, w1, _, _) = eval_endpoint(&mc.ep1, assemblies);
            let inv_sum = inv_m0 + inv_m1;
            if inv_sum <= 0.0 {
                return;
            }
            let mut axis = normalize3(col0(&r0));
            if axis == [0.0; 3] {
                axis = [1.0, 0.0, 0.0];
            }
            let delta = sub3(p1, p0);
            let s = dot3(delta, axis);
            let perp = sub3(delta, scale3(axis, s));
            let (lo, hi) = (lower_limit.min(upper_limit), lower_limit.max(upper_limit));
            let (station, limit_hit) = if limits_enabled {
                (s.clamp(lo, hi), slider::Stop::at(s, lo, hi))
            } else {
                (s, slider::Stop::Free)
            };
            let total_pos_err = add3(perp, scale3(axis, s - station));

            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                assemblies[asm_idx].pos = add3(
                    assemblies[asm_idx].pos,
                    scale3(total_pos_err, inv_m0 / inv_sum),
                );
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                assemblies[asm_idx].pos = sub3(
                    assemblies[asm_idx].pos,
                    scale3(total_pos_err, inv_m1 / inv_sum),
                );
            }

            if let (Some(i), Some(j)) = (mc.ep0.body(), mc.ep1.body()) {
                if let Ok([a, b]) = assemblies.get_disjoint_mut([i, j]) {
                    let pivot = spin.as_ref().map(|spin| slider::Pivot {
                        point: sub3(p1, scale3(total_pos_err, inv_m1 / inv_sum)),
                        axis: col0(&r1),
                        stop: if matches!(limit_hit, slider::Stop::Lower | slider::Stop::Upper) {
                            spin.angular_stop(&r0, &r1)
                        } else {
                            None
                        },
                    });
                    slider::velocity(a, b, axis, total_pos_err, limit_hit, restitution, pivot, simultaneous);
                    return;
                }
            }
            // The rail carries the slider at its corrected station, not
            // the overshoot distance it had before the end stop.
            let dv = sub3(sub3(v1, v0), cross3(w0, scale3(axis, station)));
            let vs = dot3(dv, axis);
            let mut vel_corr = sub3(dv, scale3(axis, vs));
            let target = simultaneous.map(|hit| {
                let (i, sign) = if let Some(i) = mc.ep1.body() { (i, 1.) }
                    else { (mc.ep0.body().unwrap(), -1.) };
                let body = &mut assemblies[i];
                let twist = col0(&r1);
                let pivot = sub3(p1, scale3(total_pos_err, inv_m1 / inv_sum));
                let tangent = cross3(twist, sub3(body.center(), pivot));
                let rate = dot3(sub3(w1, w0), twist);
                let (target, rebound) = hit.resolve(rate, body.mass, body.mass * dot3(tangent, axis),
                    dot3(twist, body.momentum(twist)) + body.mass * dot3(tangent, tangent));
                body.ang_vel = add3(body.ang_vel, scale3(twist, sign * (rebound - rate)));
                body.lin_vel = add3(body.lin_vel, scale3(tangent, sign * (rebound - rate)));
                target
            });
            if let Some(target) = target.or_else(|| limit_hit.target(vs, restitution)) {
                // A locked rail already uses the full pivot inertia in
                // fixed_drive. Reapplying a slide impact here would undo
                // the angular stop's rebound when the pivot is off-center.
                if let (None, Some(spin), slider::Stop::Lower | slider::Stop::Upper) = (simultaneous, spin, limit_hit) {
                    spin.rail_impact(mc, assemblies, axis, target - vs);
                }
                vel_corr = add3(vel_corr, scale3(axis, vs - target));
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep0 {
                assemblies[asm_idx].lin_vel = add3(
                    assemblies[asm_idx].lin_vel,
                    scale3(vel_corr, inv_m0 / inv_sum),
                );
            }
            if let ConstraintEndpoint::Assembly { asm_idx, .. } = mc.ep1 {
                assemblies[asm_idx].lin_vel = sub3(
                    assemblies[asm_idx].lin_vel,
                    scale3(vel_corr, inv_m1 / inv_sum),
                );
            }
        }
    }
}

// Both endpoints may be anchored or asleep. Read the same attachment poses
// used by the solver without publishing an extra property write per step.
fn constraint_reading(
    _: &Lua, ctx: &world::WorldRef, id: &str, key: &str,
) -> mlua::Result<Option<Value>> {
    let endpoint = |name| {
        let att = read_ref(ctx, id, name)?;
        read_attachment_world_frame(ctx, &att)
    };
    let (Some((p0, r0)), Some((p1, r1))) = (endpoint("Attachment0"), endpoint("Attachment1")) else {
        // Incomplete snapshots may still supply a measurement.
        return Ok(None);
    };
    let value = match key {
        "CurrentLength" | "CurrentDistance" => len3(sub3(p1, p0)),
        "CurrentPosition" => dot3(sub3(p1, p0), normalize3(col0(&r0))),
        "CurrentAngle" => match ctx.borrow().nodes.class_name(id) {
            Some("TorsionSpringConstraint") => torsion::angle(&r0, &r1),
            Some("CylindricalConstraint") => cylinder::current_angle(ctx, id, &r0, &r1),
            Some("HingeConstraint") => hinge_angle_rad(&r0, &r1),
            _ => return Ok(None),
        }.to_degrees(),
        _ => return Ok(None),
    };
    Ok(Some(Value::Number(value)))
}

fn read_fallen_parts_destroy_height(ctx: &world::WorldRef, world_root_id: &str) -> Option<f64> {
    if read_bool(ctx, world_root_id, "FallHeightEnabled") == Some(false) {
        return None;
    }
    if let Ok(v) = world::get_property(ctx, world_root_id, "FallenPartsDestroyHeight") {
        return parse_number_json(&v).filter(|n| !n.is_nan());
    }
    let ws = ctx.borrow().services.get("Workspace").cloned();
    if let Some(ws_id) = ws {
        if let Ok(v) = world::get_property(ctx, &ws_id, "FallenPartsDestroyHeight") {
            return parse_number_json(&v).filter(|n| !n.is_nan());
        }
    }
    Some(DEFAULT_FALLEN_PARTS_DESTROY_HEIGHT)
}

fn decode_surface_props(val: &Json) -> Option<SurfaceProps> {
    if let Some(arr) = val
        .get("$physical_properties")
        .unwrap_or(val)
        .as_array()
        .filter(|a| a.len() >= 3)
    {
        let d = arr[0].as_f64().unwrap_or(0.7).clamp(0.0001, 100.0);
        let f = arr[1].as_f64().unwrap_or(0.3).clamp(0.0, 2.0);
        let e = arr[2].as_f64().unwrap_or(0.0).clamp(0.0, 1.0);
        let fw = arr
            .get(3)
            .and_then(Json::as_f64)
            .unwrap_or(1.0)
            .clamp(0.0, 100.0);
        let ew = arr
            .get(4)
            .and_then(Json::as_f64)
            .unwrap_or(1.0)
            .clamp(0.0, 100.0);
        return Some(SurfaceProps {
            density: d,
            friction: f,
            elasticity: e,
            friction_weight: fw,
            elasticity_weight: ew,
            customized: true,
        });
    }
    None
}

fn material_surface(code: i64) -> SurfaceProps {
    let Some(p) = crate::engine_physical_properties::PhysicalPropertiesValue::from_material(code)
        else { return SurfaceProps::default() };
    let [density, friction, elasticity, friction_weight, elasticity_weight, _] = p.components().map(f64::from);
    SurfaceProps { density, friction, elasticity, friction_weight, elasticity_weight, customized: true }
}

fn read_surface_props(ctx: &world::WorldRef, id: &str) -> SurfaceProps {
    if let Some(surface) = world::get_property(ctx, id, "CustomPhysicalProperties")
        .ok().as_ref().and_then(decode_surface_props) {
        return surface;
    }
    // Resolve authored material defaults, named variants and received
    // effective properties through the same precedence rules as mass.
    let (material, variant, received) = {
        let w = ctx.borrow();
        let Some(node) = w.nodes.get(id) else { return SurfaceProps::default() };
        let field = |key| node.local_overrides.get(key).or_else(|| node.properties.get(key));
        let material = field("Material").and_then(|v| v.get("$enum")?.get("value")?.as_i64());
        let variant = field("MaterialVariant").and_then(Json::as_str).is_some_and(|s| !s.is_empty())
            || w.nodes.class_count(&["MaterialVariant"]) != 0;
        (material, variant, node.server_owned && field("CurrentPhysicalProperties").is_some_and(|v| !v.is_null()))
    };
    use crate::engine_physical_properties::PhysicalPropertiesValue;
    let builtin = |m| PhysicalPropertiesValue::from_material(m).map(|p| p.components().map(f64::from));
    let effective = if variant || received {
        geometry::part_mass_properties::Observation::capture(ctx, id).and_then(|o| o.physical()).ok()
    } else {
        None
    };
    // Only an unspecified surface uses the legacy fallback. Explicit
    // Plastic has real weights and elasticity, just like other materials.
    if !received && material.is_none()
        && (effective.is_none() || effective == builtin(256)) {
        return SurfaceProps::default();
    }
    if let Some([density, friction, elasticity, friction_weight, elasticity_weight, _]) =
        effective.or_else(|| material.and_then(builtin))
    {
        return SurfaceProps { density, friction, elasticity, friction_weight, elasticity_weight, customized: true };
    }
    SurfaceProps::default()
}

pub(crate) fn owned_contact(a: Option<[f64;6]>, b: Option<[f64;6]>) -> (f64,f64) {
    let surface = |[density, friction, elasticity, friction_weight, elasticity_weight, _]: [f64;6]| SurfaceProps {
        density, friction, elasticity, friction_weight, elasticity_weight, customized: true,
    };
    combine_surface_props(a.map(surface).unwrap_or_default(), b.map(surface).unwrap_or_default())
}

#[inline]
fn combine_surface_props(a: SurfaceProps, b: SurfaceProps) -> (f64, f64) {
    let friction = match (a.customized, b.customized) {
        (true, true) => {
            let w = a.friction_weight + b.friction_weight;
            if w > 0. {
                (a.friction * a.friction_weight + b.friction * b.friction_weight) / w
            } else {
                0.5 * (a.friction + b.friction)
            }
        }
        (true, false) => a.friction,
        (false, true) => b.friction,
        (false, false) => 0.3,
    };
    let elasticity = match (a.customized, b.customized) {
        (true, true) => {
            let w = a.elasticity_weight + b.elasticity_weight;
            if w > 0. {
                (a.elasticity * a.elasticity_weight + b.elasticity * b.elasticity_weight) / w
            } else {
                0.5 * (a.elasticity + b.elasticity)
            }
        }
        (true, false) => a.elasticity,
        (false, true) => b.elasticity,
        (false, false) => 0.0,
    };
    (friction.clamp(0.0, 2.0), elasticity.clamp(0.0, 1.0))
}

#[allow(clippy::too_many_arguments)]
fn prepare_humanoid_controls(
    ctx: &world::WorldRef,
    hid: &str,
    ctrl: &mut HumanoidController,
    root_pos: [f64; 3],
    gravity: f64,
    dt: f64,
    grounded: bool,
    swim_goal: bool,
    integrate_deadline: bool,
    settings: &physics_walk::Settings,
) -> (Option<[f64; 2]>, Option<f64>, Option<(u64, bool)>) {
    let walk_speed = settings.params.walk_speed;
    // Sitting or standing on a platform stops the walking controller. It
    // does not freeze gravity, BodyMovers or a free-physics character.
    let controller_stop = settings.enabled.then_some([0.; 2]);
    let mut stride_dt = dt;
    if integrate_deadline {
        if let Some(goal) = ctrl.move_to.as_mut() {
            ctrl.swim_y = 0.;
            stride_dt = dt.min(MOVE_TO_TIMEOUT_SECONDS - goal.elapsed);
            goal.elapsed += dt;
        }
    } else if let Some(sequence) = advance_move_timeout(ctrl, dt) {
        return (controller_stop, None, Some((sequence, false)));
    }
    if !settings.enabled || settings.stopped {
        if ctrl.move_to.is_some() {
            clear_walk_input(ctx, hid);
        }
        return (controller_stop, None, None);
    }

    let mut finished = None;
    let walk_vel;

    if let Some(goal) = ctrl.move_to.as_ref() {
        let world_goal = resolve_move_to_goal(ctx, hid, goal);
        if let Some(target) = world_goal {
            let dx = target[0] - root_pos[0];
            let dz = target[2] - root_pos[2];
            let dy = if swim_goal { target[1] - root_pos[1] } else { 0. };
            let dist = if swim_goal { dx.hypot(dz).hypot(dy) } else { dx.hypot(dz) };
            if dist <= MOVE_TO_ARRIVAL_RADIUS {
                finished = Some((goal.sequence, true));
                ctrl.move_to = None;
                walk_vel = Some([0.0, 0.0]);
            } else {
                let ux = dx / dist;
                let uz = dz / dist;
                let _ = world::set_engine_property(
                    ctx, hid, "MoveDirection", json!({"$vector3": [ux, 0.0, uz]}), None,
                );
                let _ = world::set_engine_property(
                    ctx, hid, "__HumanoidMoveInput", json!([ux, 0.0, uz]), None,
                );
                // This controller is sampled once for the full frame. Limit
                // only a MoveTo's final stride, not free movement or movers.
                let factor = if swim_goal { physics_water::SWIM_SPEED } else { 1. };
                let speed = walk_speed.min(dist / (stride_dt * factor));
                if swim_goal && walk_speed > 0. {
                    ctrl.swim_y = (dy / dist) * (speed / walk_speed);
                }
                walk_vel = Some([ux * speed, uz * speed]);
            }
        } else {
            clear_walk_input(ctx, hid);
            walk_vel = Some([0.0, 0.0]);
        }
    } else {
        let input = read_humanoid_move_input(ctx, hid);
        walk_vel = Some([input[0] * walk_speed, input[2] * walk_speed]);
    }

    let jump_v = if settings.jump && grounded && read_humanoid_state_enabled(ctx, hid, 3) {
        let use_power = read_bool(ctx, hid, "UseJumpPower").unwrap_or(true);
        let speed = if use_power {
            read_number(ctx, hid, "JumpPower")
                .unwrap_or(DEFAULT_JUMP_POWER)
                .clamp(0.0, 10_000.0)
        } else {
            let h_jump = read_number(ctx, hid, "JumpHeight")
                .unwrap_or(DEFAULT_JUMP_HEIGHT)
                .max(0.0);
            (2.0 * gravity * h_jump).sqrt()
        };
        (speed > 0.0).then_some(speed)
    } else {
        None
    };

    (walk_vel, jump_v, finished)
}

fn finalize_humanoid_step(
    lua: &Lua,
    ctx: &world::WorldRef,
    state_rc: &Rc<RefCell<LocalPhysicsState>>,
    asm: &SimulatedAssembly,
    hid: &str,
    loose_support: Option<&Arc<str>>,
    fixed_support: Option<&Arc<str>>,
) -> mlua::Result<()> {
    // Check if character arrived within 1.5 studs during this step's integration!
    let mut arrival = None;
    let swimming = asm.walk.as_ref().is_some_and(|gait| gait.motion.state == 4);
    {
        let mut st = state_rc.borrow_mut();
        if let Some(ctrl) = st.active_humanoids.get_mut(hid) {
            ctrl.grounded = asm.grounded;
            ctrl.sliding = asm.walk.as_ref().is_some_and(|w| w.motion.sliding && !asm.grounded);
            ctrl.grip = asm.walk.as_ref().and_then(|w| w.grip);
            ctrl.loose_support = loose_support.cloned();
            ctrl.loose_turn = asm.walk.as_ref().map(|walk| walk.turn).unwrap_or_default();
            ctrl.sampled_floor = asm.walk.is_some();
            ctrl.sample_position = asm.pos.map(|x| x as f32);
            ctrl.fixed_support = fixed_support.cloned();
            if ctrl.sampled_floor && asm.grounded {
                ctrl.support_cursor = ctx.borrow().nodes.sync_cursor();
            }
            if let Some(walk) = &asm.walk {
                ctrl.sample_clearance = asm.foot_clearance as f32;
                ctrl.sample_slope_cos = walk.params.max_slope_cos as f32;
                ctrl.floor_velocity = walk.base;
            } else if asm.grounded {
                ctrl.floor_velocity = [0.; 3];
            }
            if let Some(ref goal) = ctrl.move_to {
                let result = asm.walk.as_ref().and_then(|w| w.outcome);
                let reached = result.or_else(|| {
                    let target = asm.walk.as_ref().and_then(|w| w.destination.or(w.moving_point))
                        .or_else(|| resolve_move_to_goal(ctx, hid, goal))?;
                    let dist = if swimming {
                        len3(sub3(target, asm.pos))
                    } else {
                        (target[0] - asm.pos[0]).hypot(target[2] - asm.pos[2])
                    };
                    (dist <= MOVE_TO_ARRIVAL_RADIUS).then_some(true)
                });
                if let Some(ok) = reached {
                    arrival = Some((goal.sequence, ok));
                    ctrl.move_to = None;
                    ctrl.swim_y = 0.;
                }
            }
        }
    }

    let arrived_after_step = arrival.is_some();
    if let Some(walk) = asm.walk.as_ref().filter(|w| w.redirected && !arrived_after_step) {
        if let Some(target) = walk.destination {
            let mut delta = sub3(target, asm.pos);
            if !swimming { delta[1] = 0.; }
            let [x, _, z] = scale3(delta, 1. / len3(delta).max(1e-9));
            world::set_engine_property(ctx, hid, "MoveDirection", json!({"$vector3": [x, 0., z]}), None)?;
            world::set_engine_property(ctx, hid, "__HumanoidMoveInput", json!([x, 0., z]), None)?;
        }
    }
    let coasting = asm.walk.as_ref().is_some_and(|w| w.coasting);
    if let Some((sequence, reached)) = arrival {
        crate::rust_host::movement::finish_local_walk(ctx, hid, sequence)?;
        world::set_engine_property(
            ctx,
            hid,
            "MoveDirection",
            json!({"$vector3": [0.0, 0.0, 0.0]}),
            None,
        )?;
        world::set_engine_property(ctx, hid, "__HumanoidMoveInput", json!([0.0, 0.0, 0.0]), None)?;
        // Once a post-arrival substep has run, its resolved velocity already
        // includes transport, gravity and any blocking contacts.
        if !coasting {
            let base = asm.walk.as_ref().map_or([0.; 3], |walk| walk.base);
            world::set_engine_property(
                ctx,
                &asm.root_id,
                "AssemblyLinearVelocity",
                json!({"$vector3": [base[0], if swimming { 0. } else { asm.lin_vel[1] }, base[2]]}),
                None,
            )?;
        }
        signals::fire(
            lua,
            ctx,
            hid,
            "MoveToFinished",
            MultiValue::from_vec(vec![Value::Boolean(reached)]),
        )?;
    }

    let mut cur_state = read_humanoid_state(ctx, hid);
    if !asm.humanoid_flying && !asm.humanoid_physics_state && cur_state != 15
        && read_bool(ctx, hid, "Sit") != Some(true)
        && read_bool(ctx, hid, "PlatformStand") != Some(true)
    {
        // One explicit step can cross a pool, climb and release a ladder,
        // or land and leave a ledge. Preserve intermediate edges; the final
        // state below also accounts for contacts with moving assemblies.
        if let Some((_, prior)) = asm.walk.as_ref().and_then(|w| w.motion.transitions().split_last()) {
            for &(state, speed) in prior {
                if i32::from(state) != cur_state {
                    emit_humanoid_state_change(lua, ctx, hid, i32::from(state))?;
                    cur_state = read_humanoid_state(ctx, hid);
                    if cur_state == i32::from(state) && matches!(state, 4 | 8 | 12) {
                        emit_gait_speed(lua, ctx, state_rc, hid, state, f64::from(speed), true)?;
                    }
                }
            }
        }
        if asm.grounded {
            if matches!(cur_state, 3 | 5) && (!asm.was_grounded
                || asm.walk.as_ref().is_some_and(|w| w.motion.state == 7)) {
                emit_humanoid_state_change(lua, ctx, hid, 7)?;
            }
            let entered_running = cur_state != 8;
            if entered_running {
                emit_humanoid_state_change(lua, ctx, hid, 8)?;
            }
            let horiz_speed = if arrived_after_step && !coasting {
                0.0
            } else {
                let base = asm.walk.as_ref().map_or([0.; 3], |w| w.base);
                (asm.lin_vel[0] - base[0]).hypot(asm.lin_vel[2] - base[2])
            };
            // Re-entering Running at the same speed still ends the fall animation.
            emit_gait_speed(lua, ctx, state_rc, hid, 8, horiz_speed, entered_running)?;
        } else if let Some(walk) = asm.walk.as_ref() {
            if matches!(walk.motion.state, 4 | 5 | 12) && cur_state != walk.motion.state as i32 {
                emit_humanoid_state_change(lua, ctx, hid, walk.motion.state as i32)?;
            }
            if matches!(walk.motion.state, 4 | 12) {
                let speed = if walk.motion.state == 4 {
                    if arrived_after_step { 0. } else { len3(asm.lin_vel) }
                } else {
                    asm.lin_vel[1]
                };
                let entered = cur_state != i32::from(walk.motion.state);
                emit_gait_speed(lua, ctx, state_rc, hid, walk.motion.state, speed, entered)?;
            }
        } else if asm.lin_vel[1] <= 0.0 && cur_state != 5 {
            emit_humanoid_state_change(lua, ctx, hid, 5)?;
        }
    }

    // A stationary swimmer is supported by water. Reuse the sleeping
    // body's change journal; draining the pool wakes the whole controller.
    let treading = swimming && asm.walk.as_ref().is_some_and(|w| w.resting_in_water());
    let keep_awake = {
        let st = state_rc.borrow();
        let has_move_to = st
            .active_humanoids
            .get(hid)
            .is_some_and(|c| c.move_to.is_some());
        has_move_to
            || !(asm.grounded || treading)
            || asm.walk.as_ref().is_some_and(|w| non_zero_vec3(w.base))
            || !asm.movers.is_empty()
            || asm.humanoid_flying
            || (!arrived_after_step
                && (asm.lin_vel[0].abs() > 1.0e-3
                    || asm.lin_vel[1].abs() > 1.0e-3
                    || asm.lin_vel[2].abs() > 1.0e-3))
            || humanoid_has_local_intent(ctx, hid)
    };
    if !keep_awake {
        let mut st = state_rc.borrow_mut();
        st.active_humanoids.remove(hid);
        st.active_roots.remove(asm.root_id.as_ref());
    }

    Ok(())
}

fn emit_gait_speed(
    lua: &Lua,
    ctx: &world::WorldRef,
    state_rc: &Rc<RefCell<LocalPhysicsState>>,
    hid: &str,
    state: u8,
    speed: f64,
    entered: bool,
) -> mlua::Result<()> {
    let event = match state {
        4 => "Swimming",
        8 => "Running",
        12 => "Climbing",
        _ => return Ok(()),
    };
    if !read_humanoid_state_enabled(ctx, hid, i32::from(state)) {
        return Ok(());
    }
    if let Some(ctrl) = state_rc.borrow_mut().active_humanoids.get_mut(hid) {
        if !entered && (speed - ctrl.last_speed).abs() <= 1.0e-3 {
            return Ok(());
        }
        ctrl.last_speed = speed;
    }
    if state == 8 {
        world::set_engine_property(ctx, hid, "__HumanoidRunningFeedback", json!(speed), None)?;
    }
    if signals::has_receivers(lua, ctx, hid, event)? {
        signals::fire(lua, ctx, hid, event, MultiValue::from_vec(vec![Value::Number(speed)]))?;
    }
    Ok(())
}

fn emit_humanoid_state_change(
    lua: &Lua,
    ctx: &world::WorldRef,
    hid: &str,
    next: i32,
) -> mlua::Result<()> {
    if !read_humanoid_state_enabled(ctx, hid, next) {
        return Ok(());
    }
    let old = humanoid_state::observed(ctx, hid)?.or(Some(8));
    world::set_engine_property(ctx, hid, "__HumanoidStateFeedback", json!(next), None)?;
    humanoid_state::emit(lua, ctx, hid, old, next)
}

// Check just the sampled contact. Airborne motion retains the takeoff
// velocity even if a script changes or removes the old platform.
fn stale_floor_sample(st: &LocalPhysicsState, ctx: &world::WorldRef, id: &str, root: &str) -> bool {
    let w = ctx.borrow();
    let (support, cursor, sleeping) = if let Some(ctrl) = st.active_humanoids.get(id).filter(|c| c.sampled_floor) {
        if !ctrl.floor_world.as_deref().is_some_and(|scene| in_world_root(&w, root, scene))
            || read_part_frame(ctx, root).is_none_or(|(p, _)| ctrl.sample_position != p.map(|x| x as f32))
        {
            return true;
        }
        if !ctrl.grounded { return false; }
        let Some(support) = ctrl.loose_support.as_deref().or(ctrl.fixed_support.as_deref()) else { return false };
        (support, ctrl.support_cursor, false)
    } else if let Some(body) = st.sleeping.get(root).filter(|b| b.humanoid_id() == Some(id)) {
        let Some(cursor) = st.sleep_cursor else { return true };
        (body.support.as_ref(), cursor, true)
    } else {
        return false;
    };
    let mut edited = !w.nodes.is_live(support);
    let mut humanoid_changed = false;
    let mut limb_changed = false;
    // Collision rules can remove a contact without moving either part.
    // Skip unrelated motion writes, including the rider's own velocity.
    let known = w.nodes.physics_changes_with_pose_since(cursor, |part, pose_only| {
        if edited { return; }
        humanoid_changed |= part == id;
        if !pose_only && !limb_changed && part != id && part != root && part != support {
            // Also catch a leg renamed in place or moved out of the rig.
            limb_changed = w.nodes.header_name(part).as_deref() == Some("Left Leg")
                || w.nodes.live_parent_str(part).is_some_and(|parent|
                    w.nodes.live_parent_str(id).as_deref() == Some(parent.as_ref()));
        }
        edited = part == support || (part == root && (sleeping || !pose_only))
            || (!pose_only && matches!(w.nodes.class_name(part),
                Some("NoCollisionConstraint" | "Workspace" | "WorldModel") | None));
    });
    if edited || !known { return true; }
    // State feedback and movement commands also write the Humanoid.
    // Only sensor settings should invalidate an otherwise current contact.
    if humanoid_changed || limb_changed {
        let Some(character) = w.nodes.live_parent_str(id) else { return true };
        let clearance = compute_humanoid_foot_clearance(ctx, id, &character) as f32;
        if sleeping {
            return humanoid_changed || st.sleeping.get(root).and_then(|b| b.humanoid.as_ref())
                .is_none_or(|(_, sampled)| *sampled != clearance);
        }
        let Some(ctrl) = st.active_humanoids.get(id).filter(|c| c.sampled_floor) else { return true };
        if ctrl.sample_clearance != clearance { return true; }
        if !humanoid_changed { return false; }
        let angle = read_number(ctx, id, "MaxSlopeAngle")
            .unwrap_or(crate::humanoid_motion::DEFAULT_MAX_SLOPE_ANGLE);
        return ctrl.sample_slope_cos != crate::humanoid_motion::Params::new(0., 0., angle).max_slope_cos as f32;
    }
    false
}

/// For simulated characters, reuse the floor chosen by the solver, even
/// after takeoff. Read current root velocity so writes since the last
/// step take effect immediately. Unsimulated rigs retain their fallback.
pub(crate) fn relative_velocity(lua: &Lua, ctx: &world::WorldRef, id: &str) -> Option<[f64;3]> {
    // No floor sensor means neither a cached conveyor nor a fallback ray
    // should contribute velocity, even before the next simulation step.
    if !humanoid_state::evaluates(ctx, id) {
        let root = world::ref_id(&world::get_property(ctx, id, "RootPart").ok()?);
        return Some(root.and_then(|r| read_vec3_prop(ctx, &r, "AssemblyLinearVelocity")).unwrap_or_default());
    }
    let state = lua.app_data_ref::<LocalPhysicsRef>()?;
    let st = state.0.try_borrow().ok()?;
    if st.world_uid != ctx.borrow().uid || !st.local_owned_humanoids.contains(id) {
        return None;
    }
    let root = world::ref_id(&world::get_property(ctx, id, "RootPart").ok()?);
    let Some(root) = root.filter(|r| ctx.borrow().nodes.is_live(r)) else {
        return Some([0.; 3]);
    };
    if stale_floor_sample(&st, ctx, id, &root) {
        drop(st);
        let character = ctx.borrow().nodes.live_parent(id)?;
        let velocity = read_vec3_prop(ctx, &root, "AssemblyLinearVelocity").unwrap_or_default();
        return probed_relative_velocity(ctx, id, character, &root, velocity, false).ok();
    }
    let base = if let Some(ctrl) = st.active_humanoids.get(id).filter(|c| c.sampled_floor) {
        ctrl.floor_velocity
    } else if st.sleeping.get(&root).is_some_and(|body| {
        body.humanoid_id() == Some(id)
            && st.scan.as_ref().is_some_and(|scan| in_world_root(&ctx.borrow(), &root, &scan.root))
    }) {
        [0.; 3]
    } else {
        return None;
    };
    Some(sub3(read_vec3_prop(ctx, &root, "AssemblyLinearVelocity")?, base))
}

pub(crate) fn primitive_count(lua: &Lua, ctx: &world::WorldRef, workspace: &str) -> i64 {
    let w = ctx.borrow();
    if let Some(state) = lua.app_data_ref::<LocalPhysicsRef>() {
        if let Ok(st) = state.0.try_borrow() {
            if let Some(scan) = st.scan.as_ref().filter(|s| s.root.as_ref() == workspace && s.current(&w)) {
                return scan.parts.len() as i64;
            }
        }
    }
    w.nodes.matching_class_ids(|cls| crate::engine_classes::static_class_is_a(cls, "BasePart"))
        .filter(|id| in_world_root(&w, id, workspace)).count() as i64
}

/// Count parts, not roots. A weld to an anchor immobilizes the entire
/// component; likewise only the solver root has a sleep record.
pub(crate) fn awake_part_count(lua: &Lua, ctx: &world::WorldRef, workspace: &str) -> i64 {
    active_part_count(lua, ctx, workspace, false)
}

pub(crate) fn moving_part_count(lua: &Lua, ctx: &world::WorldRef, workspace: &str) -> i64 {
    active_part_count(lua, ctx, workspace, true)
}

fn active_part_count(lua: &Lua, ctx: &world::WorldRef, workspace: &str, moving_only: bool) -> i64 {
    let graph = joint_graph::Graph::build(ctx, joint_graph::Scope::Rigid).ok();
    let w = ctx.borrow();
    let state = lua.app_data_ref::<LocalPhysicsRef>();
    let state = state.as_ref().and_then(|s| s.0.try_borrow().ok())
        .filter(|s| s.world_uid == w.uid);
    let awake = |id: &str| {
        !state.as_ref().is_some_and(|st| st.sleeping.contains_key(id))
            && matches!(world::get_property_from_world(&w, id, "Anchored"), Ok(Json::Bool(false)))
    };
    // Snapshot velocities matter here even for parts we don't own locally.
    let moving = |id: &str| {
        ["AssemblyLinearVelocity", "AssemblyAngularVelocity"].iter().any(|key|
            read_vec3_prop(ctx, id, key).is_some_and(non_zero_vec3))
    };
    // Reuse a validated solver scan without rebuilding or evicting another
    // WorldRoot's scene just to answer a read-only stats query.
    let scan = state.as_ref().and_then(|s| s.scan.as_ref())
        .filter(|s| s.root.as_ref() == workspace && s.current(&w));
    let member = |id: &str| scan.map_or_else(
        || in_world_root(&w, id, workspace),
        |s| s.set.contains_key(id),
    );
    let mut covered = HashSet::<&str, foldhash::fast::RandomState>::default();
    let mut component_count = |id: &str| {
        if covered.contains(id) {
            return 0;
        }
        if let Some((key, graph)) = graph.as_ref().and_then(|g|
            g.incident.get_key_value(id).map(|(key, _)| (key.as_str(), g))) {
            if let Ok(parts) = graph.connected_ids(key, &mut covered) {
                return if awake(id) && parts.iter().all(|p| member(p) && awake(p))
                    && (!moving_only || moving(id) || parts.iter().any(|p| moving(p))) {
                    1 + parts.len() as i64
                } else { 0 };
            }
        }
        i64::from(awake(id) && (!moving_only || moving(id)))
    };
    if let Some(scan) = scan {
        let mut terrain = scan.terrain.iter().copied().peekable();
        scan.parts.iter().enumerate()
            .filter(|(i, _)| terrain.next_if_eq(i).is_none())
            .map(|(_, id)| component_count(id)).sum()
    } else {
        w.nodes.matching_class_ids(|cls| {
            cls != "Terrain" && crate::engine_classes::static_class_is_a(cls, "BasePart")
        }).filter(|id| member(id)).map(component_count).sum()
    }
}

/// Retained solver storage, excluding temporary substep scratch and shared
/// strings. Reading stats never creates a scene or rebuilds a spatial index.
pub(crate) fn storage_bytes(lua: &Lua, ctx: &world::WorldRef) -> (usize, usize) {
    use std::mem::size_of;
    let Some(state) = lua.app_data_ref::<LocalPhysicsRef>() else { return (0, 0) };
    let Ok(st) = state.0.try_borrow() else { return (0, 0) };
    if st.world_uid != ctx.borrow().uid { return (0, 0); }
    let mut parts = st.positions.capacity() * size_of::<(String, position::Record)>()
        + st.loads.capacity() * size_of::<(Arc<str>, loads::Reading)>()
        + st.sleeping.capacity() * size_of::<(String, SleepingBody)>();
    if let Some(scan) = &st.scan {
        parts += scan.parts.capacity() * size_of::<Arc<str>>()
            + scan.set.capacity() * size_of::<(Arc<str>, usize)>()
            + scan.controls.capacity() * size_of::<(Arc<str>, &str)>();
    }
    let mut collision = st.surfaces.rows.capacity() * size_of::<SurfaceProps>()
        + st.surfaces.index.capacity() * size_of::<([u64; 6], u32)>()
        + st.active_touches.values().map(|s| s.pairs.len() * size_of::<TouchPair>()
            + s.controller_contacts.capacity() * size_of::<physics_walk::ControllerContact>()).sum::<usize>();
    if let Some(scene) = &st.scene {
        parts += scene.dynamic.capacity() * size_of::<DynamicPart>()
            + scene.slots.capacity() * size_of::<SlotIndex>()
            + scene.pinned.capacity() * size_of::<usize>();
        collision += scene.fixed.capacity() * size_of::<StaticCollider>()
            + scene.blocks.capacity() * size_of::<Aabb3>()
            + scene.triggers.capacity() * size_of::<(u32, u32)>()
            + scene.meshes.try_borrow().map_or(0, |m| m.storage_bytes())
            + scene.passive_bounds.try_borrow().map_or(0, |p| p.storage_bytes());
    }
    (parts, collision)
}

/// Each persistent pair is stored once. Contact callbacks can destroy or
/// reparent either part before the next physics step refreshes the set.
pub(crate) fn contact_count(lua: &Lua, ctx: &world::WorldRef, workspace: &str) -> i64 {
    let Some(state) = lua.app_data_ref::<LocalPhysicsRef>() else { return 0 };
    let Ok(st) = state.0.try_borrow() else { return 0 };
    let w = ctx.borrow();
    if st.world_uid != w.uid { return 0; }
    let Some(sample) = st.active_touches.get(workspace) else { return 0 };
    sample.pairs.iter().filter(|(a, b)|
        in_world_root(&w, a, workspace) && in_world_root(&w, b, workspace)
    ).count() as i64
}

/// Snapshot of the most recent solver contacts for a live part. Validate
/// membership again because callbacks can reparent or destroy either end.
pub(crate) fn touching_parts(lua: &Lua, ctx: &world::WorldRef, id: &str) -> Vec<String> {
    let Some(state) = lua.app_data_ref::<LocalPhysicsRef>() else {
        return Vec::new();
    };
    let state = state.0.borrow();
    if state.world_uid != ctx.borrow().uid || !ctx.borrow().nodes.is_live(id) {
        return Vec::new();
    }
    let Some(root) = joint_graph::world_root(ctx, id) else {
        return Vec::new();
    };
    let Some(sample) = state.active_touches.get(&root) else {
        return Vec::new();
    };
    sample.pairs.iter().filter_map(|(a, b)| {
        let other = if a == id { b } else if b == id { a } else { return None };
        (ctx.borrow().nodes.is_live(other)
            && joint_graph::world_root(ctx, other).as_deref() == Some(root.as_str()))
            .then(|| other.clone())
    }).collect()
}

// A filtered step samples sparse voxels only near moving assemblies. Check
// resting pairs against the current grid, not the step's temporary cells.
fn resting_terrain_contact(
    ctx: &world::WorldRef, scene: &Scene, part: &Arc<str>, terrain: &str, root: &str,
    meshes: &RefCell<precise::MeshCache>,
) -> bool {
    if joint_graph::world_root(ctx, terrain).as_deref() != Some(root) {
        return false;
    }
    let Some(bounds) = part_world_aabb(ctx, part) else { return false };
    let pose = precise::stationary(ctx, part);
    // Resolve the mesh before entering the voxel iterator, which may
    // already hold a world borrow. Reuse it across all candidate cells.
    let mesh = precise::resting_mesh(ctx, meshes, part, bounds);
    let overlaps = |bb: Aabb3| {
        bounds.overlaps(&bb, TOUCH_MARGIN) && precise::posed(ctx, terrain, 1, bb)
            .is_none_or(|cell| match &mesh {
                Some(shape) => shape.overlaps(&cell).unwrap_or(true),
                None => pose.is_none_or(|a| precise::crossing(a, cell, [0.; 3])),
            })
    };
    scene.nearby(bounds).any(|(_, c)| c.id.as_ref() == terrain && c.can_touch && overlaps(c.bounds))
        || geometry::terrain_voxels::any_solid_cell(
            ctx, Some(terrain), sub3(bounds.min, [TOUCH_MARGIN; 3]),
            add3(bounds.max, [TOUCH_MARGIN; 3]), |min, max, _, _| overlaps(Aabb3 { min, max }),
        )
}

type TouchPair = (String, String);

#[derive(Default)]
struct TerrainVisits {
    id: Option<Arc<str>>,
    cells: Vec<geometry::PosedPrimitive>,
    overflow: bool,
    intervals: Vec<(f64,f64)>,
    length: Option<f64>,
}

impl TerrainVisits {
    fn collect_arc(&mut self, col:&StaticCollider, cell:geometry::PosedPrimitive) -> bool {
        if self.id.get_or_insert_with(|| col.id.clone()) != &col.id { return false; }
        // Bound per-sample work in dense worlds. Beyond the limit fall
        // back to the original continuous per-cell crossing checks.
        if self.cells.len() >= 128 {
            self.overflow = true;
            return false;
        }
        self.cells.push(cell);
        true
    }

    fn collect(&mut self, ctx: &world::WorldRef, col: &StaticCollider,
        part: geometry::PosedPrimitive, source: Option<&geometry::FixedGeometry>, delta: [f64;3],
    ) -> bool {
        if let Some(id) = &self.id {
            if id != &col.id || self.length.is_none() { return false; }
        } else {
            self.id = Some(col.id.clone());
        }
        let before = self.intervals.len();
        self.length = precise::posed(ctx,&col.id,col.shape,col.bounds).and_then(|post|
            geometry::FixedGeometry::translation_intervals(
                &part,source,add3(part.position,delta),&post,None,&mut self.intervals));
        if self.length.is_none() { self.intervals.truncate(before); }
        self.length.is_some()
    }

    fn finish(mut self, ctx:&world::WorldRef, body:&SimulatedAssembly, part:MemberView<'_>,
        runs: &mut HashMap<TouchPair,(usize,bool,bool)>, contacts: &mut BTreeSet<TouchPair>,
    ) {
        let Some(id) = self.id else { return };
        let member = part.id;
        if !self.cells.is_empty() {
            if !self.overflow {
                if let Some(info) = spin::terrain_visits(ctx,body,part,&self.cells) {
                    record_visits(runs,contacts,member,&id,info);
                    return;
                }
            }
            if self.cells.iter().any(|&cell| spin::sensor_fixed(ctx,body,part,cell)) {
                insert_ordered_pair(contacts,member,&id);
            }
            return;
        }
        if self.intervals.is_empty() { return; }
        if let Some(length) = self.length {
            let info = geometry::FixedGeometry::merged_visits(&mut self.intervals,length);
            record_visits(runs,contacts,member,&id,info);
        } else {
            insert_ordered_pair(contacts,member,&id);
        }
    }
}

struct ContactSample {
    topology: (u64, usize),
    pairs: BTreeSet<TouchPair>,
    controller_contacts: Vec<physics_walk::ControllerContact>,
}

fn record_mesh_visits(
    runs:&mut HashMap<TouchPair,(usize,bool,bool)>, contacts:&mut BTreeSet<TouchPair>,
    a:&str, b:&str, part:geometry::PosedPrimitive, source:Option<&geometry::FixedGeometry>,
    post:geometry::PosedPrimitive, target:Option<&geometry::FixedGeometry>, delta:[f64;3],
) -> bool {
    if source.is_none() && target.is_none() { return false; }
    let Some(info) = geometry::FixedGeometry::translation_visits(
        &part,source,add3(part.position,delta),&post,target) else {return false};
    record_visits(runs,contacts,a,b,info);
    true
}

fn record_visits(runs:&mut HashMap<TouchPair,(usize,bool,bool)>,contacts:&mut BTreeSet<TouchPair>,
    a:&str,b:&str,info:(usize,bool,bool)) {
    if info.0 != 0 && contacts.len() < MAX_ACTIVE_TOUCHES {
        let pair = if a<b {(a.to_owned(),b.to_owned())} else {(b.to_owned(),a.to_owned())};
        contacts.insert(pair.clone());
        runs.insert(pair,info);
    }
}

// A swept hit spanning adjacent substeps is one visit. A later sweep
// after a gap closes and reopens the pair, even if both visits are over
// by the time final contacts are published.
#[derive(Default)]
struct SensorVisits {
    check_resting: bool,
    current: BTreeSet<TouchPair>,
    last: HashMap<TouchPair, (usize,bool)>,
    runs: HashMap<TouchPair, (usize,bool,bool)>,
    repeated: Vec<TouchPair>,
}

impl SensorVisits {
    fn finish(&mut self, step: usize, contacts: &mut BTreeSet<TouchPair>) {
        // Once a substep has no sensor contacts, the next stationary
        // interval cannot extend a visit. Resume the motion-only fast path.
        self.check_resting = !self.current.is_empty();
        for pair in std::mem::take(&mut self.current) {
            let (count,starts,ends) = self.runs.remove(&pair).unwrap_or((1,true,true));
            let mut repeats = count-1;
            if let Some((last,held)) = self.last.get_mut(&pair) {
                repeats += usize::from(step > *last + 1 || !*held || !starts);
                (*last,*held) = (step,ends);
            } else if contacts.len() < MAX_ACTIVE_TOUCHES {
                contacts.insert(pair.clone());
                if repeats == 0 {
                    self.last.insert(pair, (step,ends));
                    continue;
                }
                self.last.insert(pair.clone(), (step,ends));
            }
            self.repeated.extend(std::iter::repeat_n(pair,repeats.min(MAX_ACTIVE_TOUCHES-self.repeated.len())));
        }
    }
}

fn process_touch_events(
    lua: &Lua,
    ctx: &world::WorldRef,
    state_rc: &Rc<RefCell<LocalPhysicsState>>,
    world_root_id: &str,
    colliders: Colliders<'_>,
    passive: &Passives<'_>,
    assemblies: &[SimulatedAssembly],
    candidates: &[TouchCandidate],
    mut new_overlaps: BTreeSet<TouchPair>,
    controller_contacts: Vec<physics_walk::ControllerContact>,
    stepped: &HashSet<&str, foldhash::fast::RandomState>,
    substep_contacts: &BTreeSet<(String, String)>,
    visits: &SensorVisits,
    filter: &CollisionFilter,
    root_set: &RootSet,
    graph: &joint_graph::Graph,
    blocks: &mut ContactBlocks,
) -> mlua::Result<()> {
    // Recheck sleeping pairs. The main pass below already tests every
    // stepped part; don't build a hash map of all the scenery every frame.
    let mut st = state_rc.borrow_mut();
    let topology = colliders.scene.topology.get();
    let sample = st.active_touches.get(world_root_id);
    let rewired = sample.is_some_and(|s| s.topology != topology);
    let existing = sample.map(|s| &s.pairs);
    let mut components = HashMap::<&str, usize, foldhash::fast::RandomState>::default();
    let mut covered = HashSet::<&str, foldhash::fast::RandomState>::default();
    for (a, b) in existing.into_iter().flatten() {
        if !stepped.contains(a.as_str()) && !stepped.contains(b.as_str())
            && read_bool(ctx, a, "CanTouch") != Some(false)
            && read_bool(ctx, b, "CanTouch") != Some(false)
        {
            let terrain_pair = {
                let w = ctx.borrow();
                match (w.nodes.class_name(a), w.nodes.class_name(b)) {
                    (Some("Terrain"), _) => Some((b, a)),
                    (_, Some("Terrain")) => Some((a, b)),
                    _ => None,
                }
            };
            if let Some((part, terrain)) = terrain_pair {
                if root_set.get_key_value(part.as_str()).is_some_and(|(id,_)|
                    resting_terrain_contact(ctx, colliders.scene, id, terrain, world_root_id, &passive.meshes))
                {
                    new_overlaps.insert((a.clone(), b.clone()));
                }
                continue;
            }
            let (Some((left,_)), Some((right,_))) =
                (root_set.get_key_value(a.as_str()), root_set.get_key_value(b.as_str())) else {
                continue;
            };
            // A weld can join two previously touching bodies without moving
            // either. Label only components involved in resting pairs, once
            // per topology change, including indirect and pinned connections.
            if rewired && graph.incident.contains_key(a) && graph.incident.contains_key(b) {
                if !covered.contains(a.as_str()) {
                    let label = components.len();
                    if let Ok(others) = graph.connected_ids(a, &mut covered) {
                        components.insert(a, label);
                        for part in others { components.insert(part, label); }
                    }
                }
                if components.get(a.as_str()).is_some_and(|label| Some(label) == components.get(b.as_str())) {
                    continue;
                }
            }
            if let (Some(ba), Some(bb)) = (part_world_aabb(ctx, a), part_world_aabb(ctx, b)) {
                if ba.overlaps(&bb, TOUCH_MARGIN)
                    && precise::resting_touch(ctx,&passive.meshes,left,ba,right,bb) {
                    new_overlaps.insert((a.clone(), b.clone()));
                }
            }
        }
    }

    // 2. Check stepped assembly members against all touch candidates.
    for (i, ca) in candidates.iter().enumerate() {
        for (_, part) in colliders.nearby(ca.bounds) {
            if new_overlaps.len() >= MAX_ACTIVE_TOUCHES {
                break;
            }
            if part.can_touch && ca.bounds.overlaps(&part.bounds, TOUCH_MARGIN)
                && precise::fixed_touch(ctx,&colliders.scene.meshes,ca,part,&assemblies[ca.assembly_idx as usize]) {
                insert_ordered_pair(&mut new_overlaps, ca.id, &part.id);
            }
        }
        passive.visit(ca.bounds, |id, bounds| {
            if ca.bounds.overlaps(&bounds, TOUCH_MARGIN)
                && StaticCollider::passive(ctx,id,bounds).is_some_and(|col| precise::fixed_touch(
                    ctx,&passive.meshes,ca,&col,&assemblies[ca.assembly_idx as usize])) {
                insert_ordered_pair(&mut new_overlaps, ca.id, id);
            }
            new_overlaps.len() < MAX_ACTIVE_TOUCHES
        });
        for (_, cb) in blocks.nearby_from(candidates, ca.bounds, i + 1) {
            if ca.assembly_idx == cb.assembly_idx {
                continue;
            }
            if new_overlaps.len() >= MAX_ACTIVE_TOUCHES {
                break;
            }
            if ca.bounds.overlaps(&cb.bounds, TOUCH_MARGIN)
                && precise::moving_touch(ctx,assemblies,ca,cb) {
                insert_ordered_pair(&mut new_overlaps, ca.id, cb.id);
            }
        }
    }

    let suppress = |a: &str, b: &str| filter.filter_touches
        && filter.groups.as_ref().is_some_and(|g| g.excludes(a,b));
    if filter.filter_touches {
        new_overlaps.retain(|(a,b)| !suppress(a,b));
    }
    // Check after simulation and property callbacks: a listener can have
    // been installed during this very step. Keep tracking the final pairs
    // for GetTouchingParts and for listeners connected on subsequent frames.
    let (began, ended) = if signals::may_observe_touches(lua) {
        let empty = BTreeSet::new();
        let previous = existing.unwrap_or(&empty);
        let mut began: Vec<(String, String)> = new_overlaps
            .difference(previous)
            .cloned()
            .collect();
        let mut ended: Vec<(String, String)> = previous
            .difference(&new_overlaps)
            .cloned()
            .collect();
        for pair in substep_contacts {
            if !previous.contains(pair) && !new_overlaps.contains(pair) && !suppress(&pair.0,&pair.1) {
                began.push(pair.clone());
                ended.push(pair.clone());
            }
        }
        (began, ended)
    } else {
        (Vec::new(), Vec::new())
    };
    if new_overlaps.is_empty() {
        st.active_touches.remove(world_root_id);
    } else if let Some(slot) = st.active_touches.get_mut(world_root_id) {
        *slot = ContactSample { topology, pairs: new_overlaps, controller_contacts };
    } else {
        st.active_touches.insert(world_root_id.to_owned(), ContactSample { topology, pairs: new_overlaps, controller_contacts });
    }
    drop(st);

    for (a, b) in began {
        fire_pair_touch(lua, ctx, &a, &b, "Touched")?;
    }
    for pair @ (a, b) in &visits.repeated {
        if substep_contacts.contains(pair) && !suppress(a,b) {
            fire_pair_touch(lua, ctx, a, b, "TouchEnded")?;
            fire_pair_touch(lua, ctx, a, b, "Touched")?;
        }
    }
    for (a, b) in ended {
        fire_pair_touch(lua, ctx, &a, &b, "TouchEnded")?;
    }
    Ok(())
}

fn fire_pair_touch(
    lua: &Lua,
    ctx: &world::WorldRef,
    a: &str,
    b: &str,
    signal_name: &str,
) -> mlua::Result<()> {
    let live_a = ctx.borrow().nodes.is_live(a);
    let live_b = ctx.borrow().nodes.is_live(b);
    if !live_a || !live_b {
        return Ok(());
    }
    if signals::has_receivers(lua, ctx, a, signal_name)? {
        let inst_b = world::instance(lua, ctx, b)?;
        signals::fire(lua, ctx, a, signal_name, MultiValue::from_vec(vec![inst_b]))?;
    }
    if ctx.borrow().nodes.is_live(a)
        && ctx.borrow().nodes.is_live(b)
        && signals::has_receivers(lua, ctx, b, signal_name)?
    {
        let inst_a = world::instance(lua, ctx, a)?;
        signals::fire(lua, ctx, b, signal_name, MultiValue::from_vec(vec![inst_a]))?;
    }
    Ok(())
}

// --- Mover & Constraint Parsing ---

fn build_mover_spec(
    ctx: &world::WorldRef,
    id: &str,
    cls: &str,
    in_scope: impl Fn(&str) -> bool,
) -> Option<(String, MoverSpec, [Option<String>; 2])> {
    if cls.starts_with("Body") {
        let part_id = ctx.borrow().nodes.live_parent(id)?;
        if !in_scope(&part_id)
            || !world::is_a(ctx, &part_id, "BasePart")
            || world::is_a(ctx, &part_id, "Terrain")
        {
            return None;
        }
        let spec = match cls {
            "BodyVelocity" => {
                let velocity = read_vec3_prop(ctx, id, "Velocity").unwrap_or([0.0, 2.0, 0.0]);
                let max_force =
                    read_vec3_allow_inf(ctx, id, "MaxForce").unwrap_or([4000.0, 4000.0, 4000.0]);
                if max_force.iter().all(|f| *f <= 0.0) {
                    return None;
                }
                let p = read_number(ctx, id, "P").unwrap_or(1250.);
                if p <= 0. {
                    return None;
                }
                MoverSpec::BodyVelocity {
                    p,
                    velocity,
                    max_force,
                }
            }
            "BodyPosition" => MoverSpec::BodyPosition(Box::new(position::Servo {
                id: id.to_owned(),
                part: ctx.borrow().nodes.shared_id(&part_id)?,
                goal: read_vec3_prop(ctx, id, "Position").unwrap_or([0., 50., 0.]),
                offset: [0.; 3],
                limits: read_vec3_allow_inf(ctx, id, "MaxForce").unwrap_or([4000.; 3]),
                p: read_number(ctx, id, "P").unwrap_or(10000.).max(0.),
                d: read_number(ctx, id, "D").unwrap_or(1250.).max(0.),
                force: Cell::default(),
                arrived: Cell::default(),
            })),
            "BodyGyro" => {
                let (_, target_rot) =
                    read_cframe_prop(ctx, id, "CFrame").unwrap_or(([0.0; 3], IDENTITY_ROT));
                let max_torque = read_vec3_allow_inf(ctx, id, "MaxTorque")
                    .unwrap_or([400_000.0, 0.0, 400_000.0]);
                if max_torque.iter().all(|t| *t <= 0.0) {
                    return None;
                }
                let p = read_number(ctx, id, "P").unwrap_or(3_000.0);
                MoverSpec::BodyGyro {
                    target_rot,
                    max_torque,
                    p: p.max(0.),
                    d: read_number(ctx, id, "D").unwrap_or(500.).max(0.),
                }
            }
            "BodyForce" | "BodyThrust" => {
                let force = read_vec3_prop(ctx, id, "Force").unwrap_or([0.0, 1.0, 0.0]);
                if !non_zero_vec3(force) {
                    return None;
                }
                let thrust = cls == "BodyThrust";
                MoverSpec::Force {
                    force,
                    frame: velocity::Frame::simple(thrust),
                    location: thrust
                        .then(|| read_vec3_prop(ctx, id, "Location").unwrap_or_default()),
                }
            }
            "BodyAngularVelocity" => {
                let ang_vel = read_vec3_prop(ctx, id, "AngularVelocity").unwrap_or([0.0, 2.0, 0.0]);
                let max_torque =
                    read_vec3_allow_inf(ctx, id, "MaxTorque").unwrap_or([4000.0, 4000.0, 4000.0]);
                if max_torque.iter().all(|t| *t <= 0.0) {
                    return None;
                }
                MoverSpec::BodyAngularVelocity {
                    ang_vel,
                    max_torque,
                    p: read_number(ctx, id, "P").unwrap_or(1250.).max(0.),
                }
            }
            _ => return None,
        };
        return Some((part_id, spec, [None, None]));
    }

    if read_bool(ctx, id, "Enabled") == Some(false) {
        return None;
    }
    let att0_id = read_ref(ctx, id, "Attachment0")?;
    let (part0_id, (att0_local_pos, att0_local_rot)) = {
        let w = ctx.borrow();
        let (part, pose) = attachment_on_body(ctx, &w, &att0_id)?;
        (part.into_owned(), pose)
    };
    if !in_scope(&part0_id) {
        return None;
    }
    let att1_id = read_ref(ctx, id, "Attachment1");

    let spec = match cls {
        "LinearVelocity" => MoverSpec::LinearVelocity(velocity::Drive::read(
            ctx,
            id,
            att0_local_rot,
            att1_id.as_deref(),
            &in_scope,
        )?),
        "VectorForce" => {
            let force = read_vec3_prop(ctx, id, "Force")?;
            if !non_zero_vec3(force) {
                return None;
            }
            let relative = read_enum_val(ctx, id, "RelativeTo").unwrap_or(0);
            let frame = velocity::Frame::read(
                ctx,
                id,
                att0_local_rot,
                att1_id.as_deref(),
                &in_scope,
                relative,
                velocity::ReferenceKind::Axes,
            )?;
            let location =
                (read_bool(ctx, id, "ApplyAtCenterOfMass") != Some(true)).then_some(att0_local_pos);
            MoverSpec::Force {
                force,
                frame,
                location,
            }
        }
        "AlignPosition" => MoverSpec::AlignPosition(Box::new(align::Position::read(
            ctx, id, att0_local_pos, att0_local_rot, att1_id.as_deref(), &in_scope,
        )?)),
        "AlignOrientation" => MoverSpec::AlignOrientation(Box::new(orientation::Drive::read(
            ctx, id, att0_local_pos, att0_local_rot, att1_id.as_deref(), &in_scope,
        )?)),
        "AngularVelocity" => MoverSpec::AngularVelocity(velocity::Drive::angular(
            ctx,
            id,
            att0_local_rot,
            att1_id.as_deref(),
            &in_scope,
        )?),
        "Torque" => {
            let torque = read_vec3_prop(ctx, id, "Torque")?;
            if !non_zero_vec3(torque) {
                return None;
            }
            let relative = read_enum_val(ctx, id, "RelativeTo").unwrap_or(0);
            let frame = velocity::Frame::read(
                ctx,
                id,
                att0_local_rot,
                att1_id.as_deref(),
                &in_scope,
                relative,
                velocity::ReferenceKind::Axes,
            )?;
            MoverSpec::Torque { torque, frame }
        }
        _ => return None,
    };

    let reference = if spec.frame().is_some_and(|f| f.has_reference()) { att1_id } else { None };
    Some((part0_id, spec, [Some(att0_id), reference]))
}


// --- World & Geometry Helpers ---

fn collect_world_root_descendants(ctx: &world::WorldRef, world_root_id: &str, scan: &mut WorkspaceScan) {
    let w = ctx.borrow();
    let mut membership: HashMap<&str, bool, foldhash::fast::RandomState> = HashMap::default();
    membership.insert(world_root_id, true);
    let mut roles: HashMap<&str, ScanRole, foldhash::fast::RandomState> = HashMap::default();

    for shared_id in w.header_order_shared_from(0) {
        let id = shared_id.as_ref();
        let Some((class, true, _)) = w.nodes.ancestry_header(id) else { continue };
        let role = *roles.entry(class).or_insert_with(|| scan_role(class));
        if matches!(role, ScanRole::Skip) || id == world_root_id {
            continue;
        }
        let mut chain: [&str; 16] = [""; 16];
        let mut depth = 0usize;
        let mut cur = id;
        let mut in_root = false;
        for _ in 0..=w.nodes.len() {
            if let Some(&known) = membership.get(cur) {
                in_root = known;
                break;
            }
            let Some((class, true, parent)) = w.nodes.ancestry_header(cur) else {
                // An unresolved parent might arrive in a later update.
                scan.watch_complete = false;
                break;
            };
            // A WorldModel can be nested below a Workspace or another
            // WorldModel. Only the nearest WorldRoot owns these bodies.
            if matches!(class, "WorldModel" | "Workspace") {
                membership.insert(cur, false);
                break;
            }
            if cur != id && matches!(*roles.entry(class).or_insert_with(|| scan_role(class)), ScanRole::Skip) {
                if let Some(shared) = w.nodes.shared_id(cur) {
                    scan.ancestors.insert(shared);
                }
            }
            if depth < chain.len() {
                chain[depth] = cur;
                depth += 1;
            }
            let Some(parent_cow) = parent else {
                break;
            };
            match parent_cow {
                std::borrow::Cow::Borrowed(p) => {
                    if p == world_root_id {
                        in_root = true;
                        break;
                    }
                    cur = p;
                }
                std::borrow::Cow::Owned(ref p) => {
                    // Synthesized ancestry cannot be borrowed into membership.
                    // Be conservative if its hierarchy subsequently changes.
                    scan.watch_complete = false;
                    in_root = in_world_root(&w, p, world_root_id);
                    break;
                }
            }
        }
        for cached in &chain[..depth] {
            membership.insert(cached, in_root);
        }
        if !in_root {
            continue;
        }
        let id = shared_id.clone();
        match role {
            ScanRole::Humanoid => scan.humanoids.push(id),
            ScanRole::Control(class) => scan.controls.push((id, class)),
            ScanRole::Part | ScanRole::Terrain => {
                if matches!(role, ScanRole::Terrain) {
                    scan.terrain.push(scan.parts.len());
                }
                scan.set.insert(id.clone(), scan.parts.len());
                scan.parts.push(id);
            }
            ScanRole::Model => { scan.set.insert(id, usize::MAX); }
            ScanRole::Skip => unreachable!(),
        }
    }
}

// Reparenting only journals the moved object's header. Visit its descendants
// as well, falling back to one world scan on large edits or a stale journal.
fn fluid_subtrees_need_scan(
    w: &world::World,
    mark: world::HeaderMark,
    terrain_sensitive: bool,
    mut consider: impl FnMut(&str),
) -> bool {
    let mut remaining = 256;
    w.nodes.header_changes_since(mark, |id| {
        if !w.nodes.is_live(id) {
            return false;
        }
        if remaining == 0 || (terrain_sensitive && w.nodes.class_name(id) == Some("Terrain")) {
            return true;
        }
        remaining -= 1;
        let Some(children) = world::indexed_subtree(w, id, remaining) else {
            return true;
        };
        if children.len() > remaining {
            return true;
        }
        remaining -= children.len();
        for child in children {
            consider(&child);
        }
        false
    }) != Some(false)
}

fn in_world_root(w: &world::World, start: &str, ancestor: &str) -> bool {
    let mut cur = std::borrow::Cow::Borrowed(start);
    for _ in 0..=w.nodes.len() {
        if cur == ancestor {
            return true;
        }
        let Some((class, true, Some(parent))) = w.nodes.ancestry_header(&cur) else {
            return false;
        };
        if matches!(class, "WorldModel" | "Workspace") {
            return false;
        }
        cur = parent;
    }
    false
}

fn choose_assembly_root(ctx: &world::WorldRef, first: &str, members: &[String]) -> String {
    if let Ok(root) = geometry::mass_assembly_root(ctx, members, first) {
        return root;
    }
    // A partial snapshot can lack RootPriority or Massless.
    let mut best_id = first.to_owned();
    let mut best_score = (i64::MIN, -1.0f64);
    for id in std::iter::once(first).chain(members.iter().map(String::as_str)) {
        let prio = read_number(ctx, id, "RootPriority").unwrap_or(0.0) as i64;
        let vol = read_part_size(ctx, id)
            .map(|s| s[0] * s[1] * s[2])
            .unwrap_or(0.0);
        let score = (prio, vol);
        if score > best_score {
            best_score = score;
            best_id = id.to_owned();
        }
    }
    best_id
}

fn estimate_part_mass(ctx: &world::WorldRef, id: &str, size: [f64; 3], surface: Option<SurfaceProps>) -> f64 {
    if let Some(m) = geometry::part_mass_properties::read(ctx, id).ok().filter(|m| *m > 0.0) {
        return m;
    }
    let density = surface.unwrap_or_else(|| read_surface_props(ctx, id)).density;
    (size[0] * size[1] * size[2] * density).max(0.1)
}

pub(crate) fn unsampled_relative_velocity(
    ctx: &world::WorldRef,
    hid: &str,
) -> mlua::Result<[f64; 3]> {
    let Some(character) = ctx.borrow().nodes.live_parent(hid) else {
        return Ok([0.; 3]);
    };
    let Some(part) = read_ref(ctx, hid, "RootPart") else {
        return Ok([0.; 3]);
    };
    let velocity = read_vec3_prop(ctx, &part, "AssemblyLinearVelocity").unwrap_or_default();
    // A constructor default of Air isn't a sampled floor. Use only a
    // published material or an observed airborne state, like the getter.
    let material = ctx.borrow().nodes.with_node(hid, |n| world::node_property(n, "FloorMaterial")).flatten();
    let air = material.as_ref().and_then(|v| {
        v.get("$enum").and_then(|e| e.get("value")).unwrap_or(v).as_i64()
    }) == Some(geometry::terrain_voxels::MATERIAL_AIR.into());
    if air || matches!(humanoid_state::observed(ctx, hid)?, Some(3 | 5 | 6)) {
        return Ok(velocity);
    }
    let published = material.as_ref().is_some_and(|v| !v.is_null());
    probed_relative_velocity(ctx, hid, character, &part, velocity, published)
}

fn probed_relative_velocity(
    ctx: &world::WorldRef, hid: &str, character: String, part: &str, velocity: [f64; 3], published: bool,
) -> mlua::Result<[f64; 3]> {
    let Some((hit, point)) = floor_probe(ctx, hid, character, part, published)? else { return Ok(velocity) };
    Ok(sub3(velocity, support_velocity(ctx, &hit.id, point)))
}

fn support_velocity(ctx: &world::WorldRef, id: &str, point: [f64; 3]) -> [f64; 3] {
    geometry::velocity_at_point(ctx, id, point).unwrap_or_else(|_| {
        // Partial snapshots may lack assembly mass or angular velocity.
        let linear = read_vec3_prop(ctx, id, "AssemblyLinearVelocity").unwrap_or_default();
        let angular = read_vec3_prop(ctx, id, "AssemblyAngularVelocity").unwrap_or_default();
        let center = read_part_frame(ctx, id).map_or(point, |(p, _)| p);
        add3(linear, cross3(angular, sub3(point, center)))
    })
}

fn floor_probe(
    ctx: &world::WorldRef,
    hid: &str,
    character: String,
    part: &str,
    published: bool,
) -> mlua::Result<Option<(geometry::RayPick<i64>, [f64; 3])>> {
    let (Some(scene), Some((origin, _)), Some(size)) = (
        joint_graph::world_root(ctx, part),
        read_part_frame(ctx, part),
        read_part_size(ctx, part),
    ) else {
        return Ok(None);
    };
    use crate::humanoid_motion as motion;
    let half = scale3(size, 0.5);
    let feet = compute_humanoid_foot_clearance(ctx, hid, &character) + half[1];
    // Only a published non-air floor can justify looking farther down
    // for a support while following stairs. New rigs need actual contact.
    let reach = feet + if published { motion::GROUND_SNAP } else { motion::LAND_TOLERANCE };
    let angle = read_number(ctx, hid, "MaxSlopeAngle").unwrap_or(motion::DEFAULT_MAX_SLOPE_ANGLE);
    let slope = motion::Params::new(0., 0., angle).max_slope_cos;
    let mut filter = geometry::sensor_filter(ctx, &scene, part)?;
    filter.exclude_character(character);
    let mut cast = geometry::sensor_rays(ctx, &scene, &filter, reach, None)?;
    let down = [0., -1., 0.];
    let center = cast(origin, down)?.filter(|hit| hit.normal[1] >= slope);
    let mut corner: Option<geometry::RayPick<i64>> = None;
    // Match the controller's center-first probe, including a raised
    // ledge supporting a corner above a lower center hit.
    if center.as_ref().is_none_or(|hit| hit.distance > feet + 1e-6) {
        for (dx, dz) in motion::floor_corners(half) {
            let Some(hit) = cast(add3(origin, [dx, 0., dz]), down)? else { continue };
            if hit.normal[1] < slope || hit.distance < half[1] - motion::CORNER_FLOOR_SLACK {
                continue;
            }
            if center.as_ref().is_some_and(|c| c.id == hit.id || (hit.distance - feet).abs() > 1e-5) {
                continue;
            }
            if corner.as_ref().or(center.as_ref()).is_none_or(|prev| hit.distance < prev.distance) {
                corner = Some(hit);
            }
        }
    }
    Ok(corner.or(center).map(|hit| {
        let point = sub3(origin, [0., hit.distance, 0.]);
        (hit, point)
    }))
}

// A scripted move can precede the next step's state and material updates.
pub(crate) fn relocated_floor_material(lua: &Lua, ctx: &world::WorldRef, hid: &str) -> Option<i32> {
    let state = lua.app_data_ref::<LocalPhysicsRef>()?;
    let st = state.0.try_borrow().ok()?;
    if st.world_uid != ctx.borrow().uid || !st.local_owned_humanoids.contains(hid) {
        return None;
    }
    let part = read_ref(ctx, hid, "RootPart")?;
    if !stale_floor_sample(&st, ctx, hid, &part) {
        return None;
    }
    drop(st);
    unsampled_floor_material(ctx, hid)
}

pub(crate) fn unsampled_floor_material(ctx: &world::WorldRef, hid: &str) -> Option<i32> {
    let character = ctx.borrow().nodes.live_parent(hid)?;
    let part = read_ref(ctx, hid, "RootPart")?;
    let hit = floor_probe(ctx, hid, character, &part, false).ok()?;
    Some(hit.map_or(geometry::terrain_voxels::MATERIAL_AIR, |(hit, _)| hit.material as i32))
}

fn compute_humanoid_foot_clearance(ctx: &world::WorldRef, hid: &str, char_id: &str) -> f64 {
    let w = ctx.borrow();
    let local = w.nodes.peek(hid).filter(|n| n.projected.is_none());
    let field = |key| local.and_then(|n| n.local_overrides.get(key).or_else(|| n.properties.get(key)));
    let hip = field("HipHeight").and_then(parse_number_json).filter(|h| h.is_finite())
        .or_else(|| read_number(ctx, hid, "HipHeight")).unwrap_or(0.).max(0.);
    let rig = field("RigType").and_then(|v| v.get("$enum").and_then(|e| e.get("value")).unwrap_or(v).as_i64())
        .or_else(|| read_enum_val(ctx, hid, "RigType"));
    if rig != Some(0) { return hip; }
    let leg = w.first_child_named(char_id, "Left Leg");
    hip + leg.and_then(|id| read_part_size(ctx, &id)).map_or(0., |size| size[1])
}

// The time limit still applies when the controller cannot walk.
fn advance_move_timeout(ctrl: &mut HumanoidController, dt: f64) -> Option<u64> {
    let goal = ctrl.move_to.as_mut()?;
    ctrl.swim_y = 0.;
    goal.elapsed += dt;
    if goal.elapsed < MOVE_TO_TIMEOUT_SECONDS {
        return None;
    }
    ctrl.move_to.take().map(|goal| goal.sequence)
}

fn clear_walk_input(ctx: &world::WorldRef, hid: &str) {
    let _ = world::set_engine_property(ctx, hid, "MoveDirection", json!({"$vector3":[0.,0.,0.]}), None);
    let _ = world::set_engine_property(ctx, hid, "__HumanoidMoveInput", json!([0.,0.,0.]), None);
}

fn resolve_move_to_goal(ctx: &world::WorldRef, hid: &str, goal: &MoveToGoal) -> Option<[f64; 3]> {
    let Some(ref part_id) = goal.part_id else {
        return Some(goal.point);
    };
    if !ctx.borrow().nodes.is_live(part_id)
        || joint_graph::world_root(ctx, part_id)? != joint_graph::world_root(ctx, hid)?
    {
        return None;
    }
    let (p, r) = read_part_frame(ctx, part_id)?;
    let offset = mul_mat_vec(&r, goal.point);
    Some([p[0] + offset[0], p[1] + offset[1], p[2] + offset[2]])
}

fn read_humanoid_move_input(ctx: &world::WorldRef, hid: &str) -> [f64; 3] {
    if let Some(raw) = world::local_fields(&ctx.borrow(), hid)
        .and_then(|values| parse_vec3_any(values.get("__HumanoidMoveInput")))
    {
        return crate::movement_math::horizontal_input(raw);
    }
    if let Ok(v) = world::get_property(ctx, hid, "__HumanoidMoveInput") {
        if let Some(raw) = parse_vec3_any(Some(&v)) {
            return crate::movement_math::horizontal_input(raw);
        }
    }
    if let Some(dir) = read_vec3_prop(ctx, hid, "MoveDirection") {
        return crate::movement_math::horizontal_input(dir);
    }
    [0.0; 3]
}

fn read_humanoid_state(ctx: &world::WorldRef, hid: &str) -> i32 {
    humanoid_state::observed(ctx, hid)
        .ok()
        .flatten()
        .unwrap_or(8)
}

fn read_humanoid_state_enabled(ctx: &world::WorldRef, hid: &str, state_val: i32) -> bool {
    let other;
    let key = match state_val {
        3 => "__HumanoidStateEnabled_3",
        4 => "__HumanoidStateEnabled_4",
        5 => "__HumanoidStateEnabled_5",
        7 => "__HumanoidStateEnabled_7",
        8 => "__HumanoidStateEnabled_8",
        12 => "__HumanoidStateEnabled_12",
        _ => {
            other = format!("__HumanoidStateEnabled_{state_val}");
            &other
        }
    };
    ctx.borrow()
        .nodes
        .get(hid)
        .and_then(|n| n.local_overrides.get(key))
        .and_then(Json::as_bool)
        .unwrap_or(true)
}

fn read_gravity(ctx: &world::WorldRef, world_root_id: &str) -> f64 {
    if let Some(g) = read_number(ctx, world_root_id, "Gravity") {
        return g.clamp(0.0, 1_000_000.0);
    }
    let ws = ctx.borrow().services.get("Workspace").cloned();
    if let Some(ws) = ws {
        if let Some(g) = read_number(ctx, &ws, "Gravity") {
            return g.clamp(0.0, 1_000_000.0);
        }
    }
    DEFAULT_GRAVITY
}

fn read_terrain_bounds(ctx: &world::WorldRef, id: &str) -> Option<Aabb3> {
    let explicit_size = {
        let w = ctx.borrow();
        w.nodes.get(id).and_then(|n| {
            n.local_overrides
                .get("Size")
                .or_else(|| n.properties.get("Size"))
                .and_then(|v| parse_vec3_any(Some(v)))
        })
    };
    if let Some(size) = explicit_size.filter(|s| s[0] > 0.0 && s[1] > 0.0 && s[2] > 0.0) {
        let (pos, rot) = read_part_frame(ctx, id).unwrap_or(([0.0; 3], IDENTITY_ROT));
        let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
        return Some(Aabb3::from_center_extents(pos, world_extents(&rot, half)));
    }
    if id.starts_with("__terrain__:") || geometry::terrain_has_sparse_voxels(ctx, id) {
        return None;
    }
    Some(Aabb3 {
        min: [-2048.0, -512.0, -2048.0],
        max: [2048.0, 0.0, 2048.0],
    })
}

fn part_world_aabb(ctx: &world::WorldRef, id: &str) -> Option<Aabb3> {
    let (pos, rot) = read_part_frame(ctx, id)?;
    let size = read_part_size(ctx, id)?;
    let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
    Some(Aabb3::from_center_extents(pos, world_extents(&rot, half)))
}

type AttachmentPose = ([f64; 3], [f64; 9]);

fn read_attachment_offset(ctx: &world::WorldRef, id: &str) -> AttachmentPose {
    read_cframe_prop(ctx, id, "CFrame").unwrap_or_else(|| {
        let p = read_vec3_prop(ctx, id, "Position").unwrap_or_default();
        (p, IDENTITY_ROT)
    })
}

fn read_constraint_offset(ctx: &world::WorldRef, id: &str, animated: bool) -> AttachmentPose {
    let rest = read_attachment_offset(ctx, id);
    if animated && ctx.borrow().nodes.class_name(id) == Some("Bone") {
        if let Some((p, r)) = read_cframe_prop(ctx, id, "Transform") {
            return compose_frame(rest.0, rest.1, p, r);
        }
    }
    rest
}

// Bone endpoints use their transformed pose through the whole chain.
// Regular attachments keep their WorldCFrame reference. Do not subtract
// two rounded world positions to recover a small force arm.
fn attachment_on_body<'a>(
    ctx: &world::WorldRef,
    w: &'a world::World,
    att_id: &str,
) -> Option<(std::borrow::Cow<'a, str>, AttachmentPose)> {
    let animated = w.nodes.class_name(att_id) == Some("Bone");
    let mut pose = read_constraint_offset(ctx, att_id, animated);
    let owner = attachment_owner(w, att_id, |parent| {
        let (p, r) = read_constraint_offset(ctx, parent, animated);
        pose = compose_frame(p, r, pose.0, pose.1);
    })?;
    Some((owner, pose))
}

fn read_attachment_world_frame(ctx: &world::WorldRef, att_id: &str) -> Option<AttachmentPose> {
    let w = ctx.borrow();
    let (part_id, (lp, lr)) = attachment_on_body(ctx, &w, att_id)?;
    let (pp, pr) = read_part_frame(ctx, &part_id)?;
    Some(compose_frame(pp, pr, lp, lr))
}

pub(super) fn read_bool(ctx: &world::WorldRef, id: &str, key: &str) -> Option<bool> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| v.as_bool())
        .or_else(|| {
            let w = ctx.borrow();
            if w.nodes.server_owned(id) == Some(true) {
                return None;
            }
            let cls = w.nodes.class_name(id)?.to_owned();
            drop(w);
            world::constructor_default(&cls, key)
                .ok()
                .and_then(|(v, _)| v.as_bool())
        })
}

fn read_number(ctx: &world::WorldRef, id: &str, key: &str) -> Option<f64> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| parse_number_json(&v))
        .filter(|n| n.is_finite())
}

fn read_number_allow_inf(ctx: &world::WorldRef, id: &str, key: &str) -> Option<f64> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| parse_number_json(&v))
        .filter(|n| !n.is_nan())
        .or_else(|| {
            let w = ctx.borrow();
            if w.nodes.server_owned(id) == Some(true) {
                return None;
            }
            let cls = w.nodes.class_name(id)?.to_owned();
            drop(w);
            world::constructor_default(&cls, key)
                .ok()
                .and_then(|(v, _)| parse_number_json(&v))
                .filter(|n| !n.is_nan())
        })
}

fn read_ref(ctx: &world::WorldRef, id: &str, key: &str) -> Option<String> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| v.get("$ref").and_then(Json::as_str).map(str::to_owned))
}

fn read_enum_val(ctx: &world::WorldRef, id: &str, key: &str) -> Option<i64> {
    let v = world::get_property(ctx, id, key).ok().or_else(|| {
        let w = ctx.borrow();
        if w.nodes.server_owned(id) == Some(true) {
            return None;
        }
        let cls = w.nodes.class_name(id)?.to_owned();
        drop(w);
        joint_graph::local_mode_default(&cls, key).or_else(|| {
            world::constructor_default(&cls, key)
                .ok()
                .map(|(val, _)| val)
        })
    })?;
    v.get("$enum")
        .and_then(|e| e.get("value"))
        .or(Some(&v))
        .and_then(Json::as_i64)
}

fn read_vec3_prop(ctx: &world::WorldRef, id: &str, key: &str) -> Option<[f64; 3]> {
    if matches!(key, "AssemblyLinearVelocity" | "AssemblyAngularVelocity" | "Size") {
        if let Some(v) = world::local_fields(&ctx.borrow(), id)
            .and_then(|f| f.packed_vector(key).or_else(|| parse_vec3_any(f.get(key))))
        {
            return Some(v);
        }
    }
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| parse_vec3_any(Some(&v)))
        .or_else(|| {
            let w = ctx.borrow();
            if w.nodes.server_owned(id) == Some(true) {
                return None;
            }
            let cls = w.nodes.class_name(id)?.to_owned();
            drop(w);
            world::constructor_default(&cls, key)
                .ok()
                .and_then(|(v, _)| parse_vec3_any(Some(&v)))
        })
}

fn read_vec3_allow_inf(ctx: &world::WorldRef, id: &str, key: &str) -> Option<[f64; 3]> {
    world::get_property(ctx, id, key)
        .ok()
        .and_then(|v| parse_vec3_inf(Some(&v)))
        .or_else(|| {
            let w = ctx.borrow();
            if w.nodes.server_owned(id) == Some(true) {
                return None;
            }
            let cls = w.nodes.class_name(id)?.to_owned();
            drop(w);
            world::constructor_default(&cls, key)
                .ok()
                .and_then(|(v, _)| parse_vec3_inf(Some(&v)))
        })
}

pub(super) fn read_part_size(ctx: &world::WorldRef, id: &str) -> Option<[f64; 3]> {
    read_vec3_prop(ctx, id, "Size")
        .or_else(|| read_vec3_prop(ctx, id, "size"))
        .filter(|s| s.iter().all(|c| c.is_finite() && *c >= 0.0))
}

pub(super) fn read_part_frame(ctx: &world::WorldRef, id: &str) -> Option<([f64; 3], [f64; 9])> {
    if let Some(cf) = world::local_fields(&ctx.borrow(), id)
        .and_then(|f| f.packed_frame().or_else(|| f.get("CFrame").and_then(parse_cframe_json)))
    {
        return Some(cf);
    }
    if let Some(cf) = read_cframe_prop(ctx, id, "CFrame") {
        return Some(cf);
    }
    if ctx.borrow().nodes.class_name(id) == Some("Terrain") {
        return Some(([0.; 3], IDENTITY_ROT));
    }
    let pos = read_vec3_prop(ctx, id, "Position")?;
    Some((pos, IDENTITY_ROT))
}

fn read_cframe_prop(ctx: &world::WorldRef, id: &str, key: &str) -> Option<([f64; 3], [f64; 9])> {
    let val = world::get_property(ctx, id, key).ok()?;
    parse_cframe_json(&val)
}

fn parse_number_json(v: &Json) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(n);
    }
    if let Some(tag) = v.get("$number").and_then(Json::as_str) {
        return match tag {
            "inf" => Some(f64::INFINITY),
            "-inf" => Some(f64::NEG_INFINITY),
            _ => None,
        };
    }
    None
}

fn parse_vec3_any(v: Option<&Json>) -> Option<[f64; 3]> {
    let v = v?;
    let arr = v.get("$vector3").unwrap_or(v).as_array()?;
    if arr.len() != 3 {
        return None;
    }
    let mut out = [0.0; 3];
    for (dst, item) in out.iter_mut().zip(arr) {
        *dst = parse_number_json(item).filter(|n| n.is_finite())?;
    }
    Some(out)
}

fn parse_vec3_inf(v: Option<&Json>) -> Option<[f64; 3]> {
    let v = v?;
    let arr = v.get("$vector3").unwrap_or(v).as_array()?;
    if arr.len() != 3 {
        return None;
    }
    let mut out = [0.0; 3];
    for (dst, item) in out.iter_mut().zip(arr) {
        *dst = parse_number_json(item).filter(|n| !n.is_nan())?;
    }
    Some(out)
}

fn parse_cframe_json(v: &Json) -> Option<([f64; 3], [f64; 9])> {
    let raw = v.get("$cframe").unwrap_or(v);
    let pos = parse_vec3_any(raw.get("position"))?;
    if let Some(rot_arr) = raw.get("rotation").and_then(Json::as_array) {
        if rot_arr.len() != 9 {
            return None;
        }
        let mut rot = [0.0; 9];
        for (dst, item) in rot.iter_mut().zip(rot_arr) {
            *dst = item.as_f64().filter(|n| n.is_finite())?;
        }
        return Some((pos, rot));
    }
    if let Some(rot_id) = raw.get("rotation_id").and_then(Json::as_u64) {
        if let Ok(id_u8) = u8::try_from(rot_id) {
            if let Some(rot) = orient_id_matrix(id_u8) {
                return Some((pos, rot));
            }
        }
        return Some((pos, IDENTITY_ROT));
    }
    Some((pos, IDENTITY_ROT))
}

fn orient_id_matrix(selector: u8) -> Option<[f64; 9]> {
    if !(1..=36).contains(&selector) {
        return None;
    }
    let code = usize::from(selector - 1);
    let axes: [[f64; 3]; 6] = [
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [-1.0, 0.0, 0.0],
        [0.0, -1.0, 0.0],
        [0.0, 0.0, -1.0],
    ];
    let first = axes[code / 6];
    let second = axes[code % 6];
    if dot3(first, second) != 0.0 {
        return None;
    }
    let third = cross3(first, second);
    Some([
        first[0], second[0], third[0], first[1], second[1], third[1], first[2], second[2],
        third[2],
    ])
}

// --- Linear Algebra & Pose Serialization ---

#[inline]
fn non_zero_vec3(v: [f64; 3]) -> bool {
    v[0].abs() > 1.0e-6 || v[1].abs() > 1.0e-6 || v[2].abs() > 1.0e-6
}

#[inline]
fn add3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn sub3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn scale3(v: [f64; 3], s: f64) -> [f64; 3] {
    [v[0] * s, v[1] * s, v[2] * s]
}

#[inline]
fn len3(v: [f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

#[inline]
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn col0(r: &[f64; 9]) -> [f64; 3] {
    [r[0], r[3], r[6]]
}

#[inline]
fn col1(r: &[f64; 9]) -> [f64; 3] {
    [r[1], r[4], r[7]]
}

#[inline]
fn hinge_angle_rad(r0: &[f64; 9], r1: &[f64; 9]) -> f64 {
    let x0 = normalize3(col0(r0));
    let y0 = normalize3(col1(r0));
    let z0 = cross3(x0, y0);
    let y1 = col1(r1);
    let s = dot3(y1, z0);
    let c = dot3(y1, y0);
    if s.abs() < 1.0e-12 && c.abs() < 1.0e-12 {
        0.0
    } else {
        s.atan2(c)
    }
}

#[inline]
fn wrap_pi(angle: f64) -> f64 {
    if !angle.is_finite() {
        return 0.0;
    }
    let two_pi = std::f64::consts::TAU;
    let mut a = (angle + std::f64::consts::PI).rem_euclid(two_pi) - std::f64::consts::PI;
    if a <= -std::f64::consts::PI {
        a += two_pi;
    }
    a
}

#[inline]
fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn normalize3(v: [f64; 3]) -> [f64; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1.0e-12 && len.is_finite() {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0; 3]
    }
}

#[inline]
fn mul_mat_vec(r: &[f64; 9], v: [f64; 3]) -> [f64; 3] {
    [
        r[0] * v[0] + r[1] * v[1] + r[2] * v[2],
        r[3] * v[0] + r[4] * v[1] + r[5] * v[2],
        r[6] * v[0] + r[7] * v[1] + r[8] * v[2],
    ]
}

#[inline]
fn mul_mat(a: &[f64; 9], b: &[f64; 9]) -> [f64; 9] {
    let mut out = [0.0; 9];
    for i in 0..3 {
        for j in 0..3 {
            out[i * 3 + j] =
                a[i * 3] * b[j] + a[i * 3 + 1] * b[3 + j] + a[i * 3 + 2] * b[6 + j];
        }
    }
    out
}

#[inline]
fn transpose_mat(r: &[f64; 9]) -> [f64; 9] {
    [r[0], r[3], r[6], r[1], r[4], r[7], r[2], r[5], r[8]]
}

#[inline]
fn compose_frame(
    ap: [f64; 3],
    ar: [f64; 9],
    bp: [f64; 3],
    br: [f64; 9],
) -> ([f64; 3], [f64; 9]) {
    let off = mul_mat_vec(&ar, bp);
    (
        [ap[0] + off[0], ap[1] + off[1], ap[2] + off[2]],
        orthonormalize(mul_mat(&ar, &br)),
    )
}

#[inline]
fn invert_frame(p: [f64; 3], r: [f64; 9]) -> ([f64; 3], [f64; 9]) {
    let rt = transpose_mat(&r);
    let neg_p = mul_mat_vec(&rt, [-p[0], -p[1], -p[2]]);
    (neg_p, rt)
}

#[inline]
fn world_extents(r: &[f64; 9], half: [f64; 3]) -> [f64; 3] {
    [
        r[0].abs() * half[0] + r[1].abs() * half[1] + r[2].abs() * half[2],
        r[3].abs() * half[0] + r[4].abs() * half[1] + r[5].abs() * half[2],
        r[6].abs() * half[0] + r[7].abs() * half[1] + r[8].abs() * half[2],
    ]
}

fn orthonormalize(r: [f64; 9]) -> [f64; 9] {
    let mut c0 = normalize3([r[0], r[3], r[6]]);
    if c0 == [0.0; 3] {
        return IDENTITY_ROT;
    }
    let raw_c1 = [r[1], r[4], r[7]];
    let proj = dot3(c0, raw_c1);
    let mut c1 = normalize3([
        raw_c1[0] - proj * c0[0],
        raw_c1[1] - proj * c0[1],
        raw_c1[2] - proj * c0[2],
    ]);
    if c1 == [0.0; 3] {
        let fallback = if c0[0].abs() < 0.9 {
            [1.0, 0.0, 0.0]
        } else {
            [0.0, 1.0, 0.0]
        };
        c1 = normalize3(cross3(c0, fallback));
        if c1 == [0.0; 3] {
            c0 = [1.0, 0.0, 0.0];
            c1 = [0.0, 1.0, 0.0];
        }
    }
    let c2 = cross3(c0, c1);
    [
        c0[0], c1[0], c2[0], c0[1], c1[1], c2[1], c0[2], c1[2], c2[2],
    ]
}

fn axis_angle_matrix(axis: [f64; 3], angle: f64) -> [f64; 9] {
    let (s, c) = angle.sin_cos();
    let t = 1.0 - c;
    let [x, y, z] = axis;
    [
        t * x * x + c,
        t * x * y - s * z,
        t * x * z + s * y,
        t * x * y + s * z,
        t * y * y + c,
        t * y * z - s * x,
        t * x * z - s * y,
        t * y * z + s * x,
        t * z * z + c,
    ]
}


#[cfg(test)]
#[path = "physics_mover_tests.rs"]
mod mover_tests;

#[cfg(test)]
#[path = "physics_walk_tests.rs"]
mod walk_tests;

#[cfg(test)]
#[path = "physics_water_tests.rs"]
mod water_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_host::{frame_phases, scheduler};
    use std::time::{Duration, Instant};

    #[test]
    fn repeated_pose_rows_wake_only_parts_with_current_local_motion() {
        let (_lua, ctx, _sched) = setup_world(vec![
            json!({"id":"moving","class_name":"MeshPart","parent":"ws"}),
            json!({"id":"rotating","class_name":"Part","parent":"ws","server_owned":true}),
            json!({"id":"still","class_name":"Part","parent":"ws"}),
            json!({"id":"remote","class_name":"Part","parent":"ws","server_owned":true,
                "properties":{"AssemblyLinearVelocity":{"$vector3":[8.,0.,0.]}}}),
            json!({"id":"joint","class_name":"Motor6D","parent":"moving"}),
        ]);
        let mut w = ctx.borrow_mut();
        for (id, key, value) in [
            ("moving", "AssemblyLinearVelocity", json!({"$vector3":[1.,0.,0.]})),
            ("rotating", "AssemblyAngularVelocity", json!({"$vector3":[0,1,0]})),
            ("still", "AssemblyLinearVelocity", json!({"$vector3":[0.,0.,0.]})),
            ("joint", "AssemblyLinearVelocity", json!({"$vector3":[1.,2.,3.]})),
        ] {
            let data = w.nodes.data_mut(id).unwrap();
            data.local_overrides.insert(key.into(), value);
            data.local_revision = 1;
        }
        let mut rows = Vec::new();
        for id in ["moving", "still", "moving", "remote", "rotating", "joint", "unknown"] {
            for field in ["CFrame", "Orientation", "Position", "Rotation"] {
                rows.push(json!({"id":id,"property":field}));
            }
        }
        for n in [rows.len(), 512, 513, 4000] {
            rows.resize(n, json!({"id":"still"}));
            let mut active = ActiveRoots::default();
            wake_mutated_parts(&w, &rows, Some("rotating"), &mut active);
            assert_eq!(active.len(), 1);
            assert!(active.contains("moving"));
            wake_mutated_parts(&w, &rows, None, &mut active);
            assert_eq!(active.len(), 2);
            assert!(active.contains("moving") && active.contains("rotating"));
        }
    }

    #[test]
    fn pose_updates_reuse_arrays_and_replace_other_encodings_without_changing_revisions() {
        let (_lua, ctx, _sched) = setup_world(vec![json!({
            "id":"body", "class_name":"Part", "parent":"ws", "name":"Body"
        })]);
        let mut motion = physics_pose::Motion {
            position: [10., 50., 1.],
            rotation: IDENTITY_ROT,
            linear: [4., 5., 6.],
            angular: [0.5, 0., 0.],
        };
        world::set_engine_property(
            &ctx,
            "body",
            "CFrame",
            json!({"$cframe":{
                "position":[1.,2.,3.], "rotation_id": 2
            }}),
            Some(17),
        )
        .unwrap();
        world::set_engine_property(
            &ctx,
            "body",
            "Position",
            json!({"$vector3":[1.,2.,3.], "stale":true}),
            None,
        )
        .unwrap();
        motion.publish(&ctx, "body", None).unwrap();
        let pointers = || {
            let w = ctx.borrow();
            let fields = world::local_fields(&w, "body").unwrap();
            for key in ["Position", "Orientation", "Rotation"] {
                assert!(!fields.contains_key(key), "redundant {key}");
            }
            [
                &fields.get("CFrame").unwrap()["$cframe"]["rotation"],
                &fields.get("CFrame").unwrap()["$cframe"]["position"],
                &fields.get("AssemblyAngularVelocity").unwrap()["$vector3"],
            ]
            .map(|v| v.as_array().unwrap().as_ptr())
        };
        let original = pointers();
        motion.position = [3., 2., 1.];
        motion.rotation = [0., 0., 1., 1., 0., 0., 0., 1., 0.];
        motion.linear = [-5., 0., 1.];
        motion.angular = [1., 2., 3.];
        motion.publish(&ctx, "body", None).unwrap();
        assert_eq!(pointers(), original);
        assert_eq!(
            world::get_property_revision(&ctx, "body", "CFrame"),
            Some(17)
        );
        assert_eq!(
            read_part_frame(&ctx, "body"),
            Some((motion.position, motion.rotation))
        );
        let get = |k| world::get_property(&ctx, "body", k).unwrap();
        assert_eq!(
            get("CFrame"),
            json!({"$cframe":{
                "position":motion.position, "rotation":motion.rotation
            }})
        );
        for (key, vec) in [
            ("Position", motion.position),
            ("Orientation", crate::rust_host::movement::part_euler_angles(motion.rotation, true)),
            ("Rotation", crate::rust_host::movement::part_euler_angles(motion.rotation, false)),
            ("AssemblyLinearVelocity", motion.linear),
            ("AssemblyAngularVelocity", motion.angular),
        ] {
            assert_eq!(get(key), json!({"$vector3": vec}));
            assert_eq!(read_vec3_prop(&ctx, "body", key), Some(vec));
        }
    }

    #[test]
    fn contact_response_tracks_material_defaults_and_live_variant_changes() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local v=Vector3.new
            local wall=Instance.new("Part",workspace)
            wall.Anchored=true
            wall.Size=v(2,20,20)
            wall.Position=v(10,0,0)
            local p=Instance.new("Part",workspace)
            p.Size=v(2,2,2)
            local function bounce(expected)
                p.CFrame=CFrame.new()
                p.AssemblyAngularVelocity=Vector3.zero
                p.AssemblyLinearVelocity=v(40,0,0)
                workspace:StepPhysics(.25,{p})
                assert(math.abs(p.AssemblyLinearVelocity.X+40*expected)<.05,
                    tostring(p.AssemblyLinearVelocity.X).." expected "..tostring(-40*expected))
            end
            wall.Material=Enum.Material.Rubber
            p.Material=Enum.Material.Rubber
            bounce(PhysicalProperties.new(Enum.Material.Rubber).Elasticity)
            local catalog=game:GetService("MaterialService")
            local variant=Instance.new("MaterialVariant")
            variant.Name="Rebound"
            variant.BaseMaterial=Enum.Material.Rubber
            variant.CustomPhysicalProperties=PhysicalProperties.new(1,.1,.2,1,2)
            variant.Parent=catalog
            wall.MaterialVariant="Rebound"
            bounce(.575)
            variant.CustomPhysicalProperties=PhysicalProperties.new(1,.1,.6,1,2)
            bounce(.775)
            variant:Destroy()
            bounce(.95)
            wall.CustomPhysicalProperties=PhysicalProperties.new(1,.1,.05,1,2)
            bounce(.5)
        "#).exec().unwrap();
    }

    #[test]
    fn part_reads_share_exact_surfaces_and_stay_small() {
        let mut table = SurfaceTable::default();
        let plastic = SurfaceProps::default();
        let ice = SurfaceProps { friction: 0.02, ..plastic };
        let a = table.intern(plastic).unwrap();
        let b = table.intern(ice).unwrap();
        assert_ne!(a, b);
        assert_eq!(table.intern(plastic), Some(a));
        // Bit for bit: -0.0 and 0.0 are different surfaces.
        let negative = table.intern(SurfaceProps { elasticity: -0.0, ..plastic }).unwrap();
        assert_ne!(negative, a);
        assert_eq!(table.rows[b.0 as usize].friction, 0.02);
        assert_eq!(table.rows[a.0 as usize].density, plastic.density);
        assert_eq!(table.rows.len(), 3);
        // One shared collider replaces a part read plus two per-frame copies.
        assert_eq!(std::mem::size_of::<SlotIndex>(), 4);
        let last = u32::MAX / 2 - 1;
        for slot in [
            PartSlot::Omitted, PartSlot::Resample, PartSlot::Fixed(0),
            PartSlot::Dynamic(0), PartSlot::Fixed(last), PartSlot::Dynamic(last),
        ] {
            assert_eq!(SlotIndex::from(slot).unpack(), slot);
        }
        for invalid in [PartSlot::Fixed(last + 1), PartSlot::Dynamic(u32::MAX)] {
            assert_eq!(SlotIndex::from(invalid).unpack(), PartSlot::Resample);
        }
        assert!(std::mem::size_of::<DynamicPart>() <= 24);
        assert!(std::mem::size_of::<StaticCollider>() <= 80);
        // A nested step may reset the table without invalidating an outer contact.
        let outer = table.rows.clone();
        table.clear();
        assert!(table.rows.is_empty() && table.index.is_empty());
        assert_eq!(outer[b.0 as usize].friction, 0.02);
        assert_eq!(table.intern(ice), Some(SurfaceId(0)));
    }

    pub(super) fn setup_world(extra_nodes: Vec<Json>) -> (Lua, world::WorldRef, scheduler::SchedulerRef) {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game"}),
            json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{"Gravity":196.2}}),
            json!({"id":"run","class_name":"RunService","name":"RunService","parent":"game"}),
            json!({"id":"players","class_name":"Players","name":"Players","parent":"game"}),
            json!({
                "id":"floor","class_name":"Part","name":"Baseplate","parent":"ws",
                "properties":{
                    "Anchored":true,"CanCollide":true,"CanTouch":true,
                    "Size":{"$vector3":[512.0,4.0,512.0]},
                    "Position":{"$vector3":[0.0,-2.0,0.0]},
                    "CFrame":{"$cframe":{"position":[0.0,-2.0,0.0],"rotation":[1,0,0,0,1,0,0,0,1]}}
                }
            }),
        ];
        nodes.extend(extra_nodes);
        let snapshot = json!({
            "version": 1,
            "sequence": 0,
            "services": {"Workspace": "ws", "RunService": "run", "Players": "players"},
            "nodes": nodes
        });
        let lua = Lua::new();
        let sched = Rc::new(RefCell::new(scheduler::Scheduler::new()));
        scheduler::install(&lua, &sched).unwrap();
        let ctx = Rc::new(RefCell::new(
            world::World::from_snapshot(&snapshot, None).unwrap(),
        ));
        crate::rust_host::install_bindings(&lua, &ctx).unwrap();
        frame_phases::install_world(&ctx);
        (lua, ctx, sched)
    }

    pub(super) fn pump_frames(
        lua: &Lua,
        ctx: &world::WorldRef,
        sched: &scheduler::SchedulerRef,
        n: usize,
        dt: f64,
    ) {
        let started = Instant::now();
        for _ in 0..n {
            let report =
                frame_phases::step(lua, ctx, sched, started, dt, Duration::from_millis(20))
                    .unwrap();
            assert!(report.errors.is_empty(), "frame errors: {:?}", report.errors);
        }
    }

    #[test]
    fn passive_unanchored_parts_stay_stationary_until_physics_enabled_or_stepped() {
        let (lua, ctx, sched) = setup_world(vec![json!({
            "id":"box","class_name":"Part","name":"PassiveBox","parent":"ws",
            "properties":{
                "Anchored":false,"CanCollide":true,"Size":{"$vector3":[2.0,2.0,2.0]},
                "Position":{"$vector3":[0.0,15.0,0.0]},
                "CFrame":{"$cframe":{"position":[0.0,15.0,0.0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                "AssemblyLinearVelocity":{"$vector3":[0.0,0.0,0.0]},
                "AssemblyAngularVelocity":{"$vector3":[0.0,0.0,0.0]}
            }
        })]);

        lua.load(
            r#"
            assert(isexecutorclosure(setphysicsenabled))
            assert(isexecutorclosure(isphysicsenabled))
            assert(isexecutorclosure(stepphysics))
            assert(getrenv().setphysicsenabled == nil)
            assert(getrenv().isphysicsenabled == nil)
            assert(getrenv().stepphysics == nil)
            assert(isphysicsenabled() == false)
        "#,
        )
        .exec()
        .unwrap();

        // Pumping frames without physics enabled leaves passive unanchored parts untouched.
        pump_frames(&lua, &ctx, &sched, 20, 1.0 / 60.0);
        let y_before: f64 = lua.load("return workspace.PassiveBox.Position.Y").eval().unwrap();
        assert!((y_before - 15.0).abs() < 1e-6);

        // Explicit Workspace:StepPhysics steps unanchored parts under Workspace.Gravity and lands on Baseplate.
        lua.load("workspace:StepPhysics(1.0)").exec().unwrap();
        let y_after: f64 = lua.load("return workspace.PassiveBox.Position.Y").eval().unwrap();
        assert!(
            (y_after - 1.0).abs() < 1e-3,
            "expected box of height 2 to rest at Y=1 on Baseplate top Y=0, got {y_after}"
        );

        // Enabling setphysicsenabled(true) makes newly placed unanchored parts fall automatically on frames.
        lua.load(
            r#"
            setphysicsenabled(true)
            assert(isphysicsenabled() == true)
            local p = Instance.new("Part")
            p.Name = "FallingBall"
            p.Anchored = false
            p.Size = Vector3.new(2, 2, 2)
            p.CFrame = CFrame.new(5, 12, 0)
            p.Parent = workspace
        "#,
        )
        .exec()
        .unwrap();
        pump_frames(&lua, &ctx, &sched, 45, 1.0 / 60.0);
        let y_landed: f64 = lua.load("return workspace.FallingBall.Position.Y").eval().unwrap();
        assert!((y_landed - 1.0).abs() < 1e-3, "got {y_landed}");
    }

    #[test]
    fn falling_parts_follow_changes_to_the_static_parts_between_frames() {
        // The scan's per-part reads and the descendant list are kept across frames:
        // a moved floor, a floor that stops colliding and a new platform must all be
        // seen by the next frame.
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(
            r#"
            setphysicsenabled(true)
            local p = Instance.new("Part")
            p.Name = "Box"
            p.Anchored = false
            p.Size = Vector3.new(2, 2, 2)
            p.CFrame = CFrame.new(5, 12, 0)
            p.Parent = workspace
        "#,
        )
        .exec()
        .unwrap();
        let y = |lua: &Lua| -> f64 { lua.load("return workspace.Box.Position.Y").eval().unwrap() };
        pump_frames(&lua, &ctx, &sched, 45, 1.0 / 60.0);
        assert!((y(&lua) - 1.0).abs() < 1e-3, "landed on the Baseplate: {}", y(&lua));
        lua.load("workspace.Baseplate.CFrame = CFrame.new(0, -12, 0)").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 45, 1.0 / 60.0);
        assert!((y(&lua) + 9.0).abs() < 1e-3, "followed the lowered Baseplate: {}", y(&lua));
        lua.load(
            r#"
            local shelf = Instance.new("Part")
            shelf.Name = "Shelf"
            shelf.Anchored = true
            shelf.Size = Vector3.new(20, 2, 20)
            shelf.CFrame = CFrame.new(5, 20, 0)
            shelf.Parent = workspace
            workspace.Box.CFrame = CFrame.new(5, 30, 0)
        "#,
        )
        .exec()
        .unwrap();
        pump_frames(&lua, &ctx, &sched, 45, 1.0 / 60.0);
        assert!((y(&lua) - 22.0).abs() < 1e-3, "landed on the new Shelf: {}", y(&lua));
        lua.load("workspace.Shelf.CanCollide = false").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 60, 1.0 / 60.0);
        assert!((y(&lua) + 9.0).abs() < 1e-3, "fell through the Shelf to the Baseplate: {}", y(&lua));
    }

    #[test]
    fn legacy_body_movers_and_modern_constraints_drive_unanchored_assemblies() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(
            r#"
            -- 1. BodyVelocity + welded follower part
            local root = Instance.new("Part")
            root.Name = "FlyRoot"
            root.Anchored = false
            root.Size = Vector3.new(2, 2, 2)
            root.CFrame = CFrame.new(0, 10, 0)
            root.Parent = workspace

            local wing = Instance.new("Part")
            wing.Name = "FlyWing"
            wing.Anchored = false
            wing.Size = Vector3.new(1, 1, 1)
            wing.CFrame = CFrame.new(3, 10, 0)
            wing.Parent = workspace

            local weld = Instance.new("WeldConstraint")
            weld.Part0 = root
            weld.Part1 = wing
            weld.Parent = root

            local bv = Instance.new("BodyVelocity")
            bv.MaxForce = Vector3.new(math.huge, math.huge, math.huge)
            bv.Velocity = Vector3.new(20, 5, 0)
            bv.Parent = root

            -- 2. BodyPosition + BodyGyro
            local hover = Instance.new("Part")
            hover.Name = "HoverPart"
            hover.Anchored = false
            hover.Size = Vector3.new(2, 2, 2)
            hover.CFrame = CFrame.new(0, 5, 10)
            hover.Parent = workspace

            local bp = Instance.new("BodyPosition")
            bp.MaxForce = Vector3.new(1e6, 1e6, 1e6)
            bp.Position = Vector3.new(10, 20, 10)
            bp.Parent = hover

            local bg = Instance.new("BodyGyro")
            bg.MaxTorque = Vector3.new(4e5, 4e5, 4e5)
            bg.CFrame = CFrame.Angles(0, math.pi / 2, 0)
            bg.Parent = hover

            -- 3. Modern LinearVelocity + AlignPosition
            local mod_vel = Instance.new("Part")
            mod_vel.Name = "ModernVel"
            mod_vel.Anchored = false
            mod_vel.Size = Vector3.new(2, 2, 2)
            mod_vel.CFrame = CFrame.new(0, 10, -10)
            mod_vel.Parent = workspace
            local att0 = Instance.new("Attachment", mod_vel)
            local lv = Instance.new("LinearVelocity")
            lv.Attachment0 = att0
            lv.MaxForce = math.huge
            lv.VectorVelocity = Vector3.new(0, 0, -30)
            lv.Parent = mod_vel

            local mod_align = Instance.new("Part")
            mod_align.Name = "ModernAlign"
            mod_align.Anchored = false
            mod_align.Size = Vector3.new(2, 2, 2)
            mod_align.CFrame = CFrame.new(-10, 5, 0)
            mod_align.Parent = workspace
            local a0 = Instance.new("Attachment", mod_align)
            local ap = Instance.new("AlignPosition")
            ap.Mode = Enum.PositionAlignmentMode.OneAttachment
            ap.Attachment0 = a0
            ap.Responsiveness = 40
            ap.MaxForce = 1e6
            ap.Position = Vector3.new(-10, 25, 0)
            ap.Parent = mod_align
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 30, 1.0 / 60.0);

        lua.load(
            r#"
            -- FlyRoot moved ~10 studs X, ~2.5 studs Y in 0.5s, and welded FlyWing stayed +3 X offset!
            assert(math.abs(workspace.FlyRoot.Position.X - 10.0) < 0.2, tostring(workspace.FlyRoot.Position))
            assert(math.abs(workspace.FlyRoot.Position.Y - 12.5) < 0.2, tostring(workspace.FlyRoot.Position))
            assert(math.abs((workspace.FlyWing.Position.X - workspace.FlyRoot.Position.X) - 3.0) < 1e-3)
            assert(math.abs(workspace.FlyWing.Position.Y - workspace.FlyRoot.Position.Y) < 1e-3)

            -- HoverPart approached (10, 20, 10) and rotated toward +90 deg Y
            assert((workspace.HoverPart.Position - Vector3.new(10, 20, 10)).Magnitude < 1.5, tostring(workspace.HoverPart.Position))
            assert((workspace.HoverPart.CFrame.LookVector - Vector3.new(-1, 0, 0)).Magnitude < 0.15)

            -- ModernVel flew -15 studs along Z without falling
            assert(math.abs(workspace.ModernVel.Position.Z - (-25.0)) < 0.2)
            assert(math.abs(workspace.ModernVel.Position.Y - 10.0) < 0.1)

            -- ModernAlign rose to Y=25
            assert(math.abs(workspace.ModernAlign.Position.Y - 25.0) < 0.5)
        "#,
        )
        .exec()
        .unwrap();
    }

    pub(super) fn hero_world() -> (Lua, world::WorldRef, scheduler::SchedulerRef) {
        setup_world(vec![
            json!({"id":"char","class_name":"Model","name":"Hero","parent":"ws","properties":{"PrimaryPart":{"$ref":"hrp"}}}),
            json!({
                "id":"hum","class_name":"Humanoid","name":"Humanoid","parent":"char",
                "properties":{"Health":100.0,"MaxHealth":100.0,"WalkSpeed":20.0,"JumpPower":50.0,"UseJumpPower":true,"HipHeight":2.0,"HumanoidStateType":8}
            }),
            json!({
                "id":"hrp","class_name":"Part","name":"HumanoidRootPart","parent":"char",
                "properties":{
                    "Anchored":false,"CanCollide":false,"Size":{"$vector3":[2.0,2.0,1.0]},
                    "Position":{"$vector3":[0.0,3.0,0.0]},
                    "CFrame":{"$cframe":{"position":[0.0,3.0,0.0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                    "AssemblyLinearVelocity":{"$vector3":[0.0,0.0,0.0]}
                }
            }),
        ])
    }

    #[test]
    fn nested_character_ignores_its_own_parts_but_not_the_surrounding_map() {
        let (lua, ctx, sched) = hero_world();
        lua.load(r#"
            level = Instance.new("Model", workspace)
            hero = workspace.Hero
            hero.Parent = level
            root = hero.HumanoidRootPart
            local function wall(parent,x)
                local p = Instance.new("Part",parent)
                p.Size = Vector3.new(1,12,10)
                p.Anchored = true
                p.CFrame = CFrame.new(x,5,0)
                return p
            end
            prop = wall(Instance.new("Model",hero),4)
            barrier = wall(level,10)
            hero.Humanoid:Move(Vector3.xAxis)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 45, 1./60.);
        // This 2x2x1 root has the same 0.75 radius as the player
        // controller: stop at the outside face minus that radius.
        lua.load(r#"
            assert(math.abs(root.Position.X - (9.5 - 0.75)) < 0.01, "stopped at "..root.Position.X)
            prop.Parent = level
            prop.CFrame = CFrame.new(14,5,0)
            barrier.Parent = hero
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 24, 1./60.);
        lua.load("assert(math.abs(root.Position.X - (13.5 - 0.75))<0.01, root.Position.X)").exec().unwrap();
    }

    #[test]
    fn standalone_humanoid_walks_moves_to_target_jumps_lands_and_flies() {
        let (lua, ctx, sched) = hero_world();
        lua.load(
            r#"
            arrived = false
            states = {}
            local hum = workspace.Hero.Humanoid
            hum.MoveToFinished:Connect(function(ok) arrived = ok end)
            hum.StateChanged:Connect(function(old, new) table.insert(states, new.Name) end)
            hum:MoveTo(Vector3.new(10, 3, 0))
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 40, 1.0 / 60.0);
        lua.load(
            r#"
            assert(arrived == true, "MoveToFinished(true) should have fired")
            assert((Vector3.new(workspace.Hero.HumanoidRootPart.Position.X, 0, workspace.Hero.HumanoidRootPart.Position.Z) - Vector3.new(10, 0, 0)).Magnitude <= 1.55)
            -- Jump!
            workspace.Hero.Humanoid.Jump = true
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 10, 1.0 / 60.0);
        let peak_y: f64 = lua
            .load("return workspace.Hero.HumanoidRootPart.Position.Y")
            .eval()
            .unwrap();
        assert!(peak_y > 7.0, "expected jump ascent above 7.0, got {peak_y}");

        // Let character fall back down and land on Baseplate (HipHeight=2 + half_y=1 => Y=3.0).
        pump_frames(&lua, &ctx, &sched, 60, 1.0 / 60.0);
        lua.load(
            r#"
            assert(math.abs(workspace.Hero.HumanoidRootPart.Position.Y - 3.0) < 0.05)
            assert(workspace.Hero.Humanoid:GetState() == Enum.HumanoidStateType.Running)
            local joined = table.concat(states, ",")
            assert(string.find(joined, "Jumping") ~= nil and string.find(joined, "Freefall") ~= nil, joined)
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn coarse_frames_do_not_oscillate_across_a_diagonal_walk_target() {
        let (lua, ctx, sched) = hero_world();
        lua.load(r#"
            results = {}
            local h = workspace.Hero.Humanoid
            h.MoveToFinished:Connect(function(ok) table.insert(results, ok) end)
            h:MoveTo(Vector3.new(4.5,3,6))
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 5, 0.25);
        lua.load(r#"
            local root = workspace.Hero.HumanoidRootPart
            assert(#results == 1 and results[1], tostring(root.Position))
            assert((root.Position - Vector3.new(4.5,3,6)).Magnitude < 0.01)
            assert(workspace.Hero.Humanoid.MoveDirection.Magnitude == 0)
        "#).exec().unwrap();
    }

    #[test]
    fn explicit_step_observes_walk_commands_exactly_once_before_auto() {
        let (lua, ctx, sched) = hero_world();
        lua.load(r#"
            results = {}
            local h = workspace.Hero.Humanoid
            local r = workspace.Hero.HumanoidRootPart
            h.MoveToFinished:Connect(function(ok) table.insert(results, ok) end)
            h:MoveTo(Vector3.new(4,3,0))
            workspace:StepPhysics(0.1, {r})
            assert(math.abs(r.Position.X - 2) < 0.01, tostring(r.Position))
            workspace:StepPhysics(0.1, {r})
            assert(math.abs(r.Position.X - 4) < 0.01)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 4, 0.1);
        lua.load("assert(#results == 1 and results[1])").exec().unwrap();
    }

    #[test]
    fn standalone_player_clears_walk_tracking_after_completion_and_cancel() {
        let (lua, ctx, sched) = hero_world();
        ctx.borrow_mut().apply_delta(&json!({"version":1,"delta":true,"sequence":1,"actions":[
            {"kind":"create","sequence":1,"node":{"id":"pl","class_name":"Player","name":"HeroPlayer",
                "parent":"players","properties":{"Character":{"$ref":"char"}}}}
        ]}), None).unwrap();
        ctx.borrow_mut().snapshot["local_player"] = json!("pl");
        lua.load(r#"
            h = workspace.Hero.Humanoid
            r = workspace.Hero.HumanoidRootPart
            h:MoveTo(Vector3.new(4,3,0), workspace.Baseplate)
            workspace:StepPhysics(0.2)
            assert(math.abs(r.Position.X-4)<0.01)
        "#).exec().unwrap();
        assert_eq!(world::get_property(&ctx, "hum", "__HumanoidMoveToActive").unwrap(), Json::Null);
        lua.load("h:MoveTo(Vector3.new(50,3,0))").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 0.1);
        lua.load("last=r.Position.X; h.WalkToPoint=Vector3.zero; h:Move(-Vector3.xAxis)").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 1, 0.1);
        lua.load("assert(r.Position.X < last-1.9 and h.MoveDirection == -Vector3.xAxis)").exec().unwrap();
    }

    #[test]
    fn standalone_destination_edits_stop_pending_and_active_walks_but_not_manual_input() {
        let (lua, ctx, sched) = hero_world();
        lua.load(r#"
            h = workspace.Hero.Humanoid
            r = workspace.Hero.HumanoidRootPart
            h:MoveTo(Vector3.new(50,3,0))
            h.WalkToPoint = Vector3.new(20,3,0)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 0.1);
        lua.load(r#"
            assert(r.Position.X == 0, "queued walk ignored target edit")
            h:MoveTo(Vector3.new(50,3,0))
            h.WalkToPoint = h.WalkToPoint
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 0.1);
        lua.load(r#"
            assert(r.Position.X > 3.9)
            last = r.Position.X
            h.WalkToPart = workspace.Baseplate
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 0.1);
        lua.load(r#"
            assert(r.Position.X == last and h.MoveDirection == Vector3.zero)
            h:Move(Vector3.xAxis)
            h.WalkToPart = nil
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 1, 0.1);
        lua.load("assert(r.Position.X > last + 1.9)").exec().unwrap();
    }

    #[test]
    fn standalone_walk_pauses_for_detached_target_and_resumes_on_return() {
        let (lua, ctx, sched) = hero_world();
        lua.load(r#"
            h = workspace.Hero.Humanoid
            root = workspace.Hero.HumanoidRootPart
            t = Instance.new("Part", workspace)
            t.Anchored, t.CanCollide = true, false
            t.Position = Vector3.new(60, 3, 0)
            finished = {}
            h.MoveToFinished:Connect(function(ok) table.insert(finished, ok) end)
            h:MoveTo(t.Position, t)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 4, 0.05);
        lua.load("x=root.Position.X; assert(x>0);t.Parent=nil").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 4, 0.05);
        lua.load(r#"
            assert(root.Position.X == x, "walk kept steering toward a detached part")
            assert(h.MoveDirection == Vector3.zero and h:GetMoveVelocity() == Vector3.zero)
            assert(#finished == 0)
            t.Position = Vector3.new(-60, 3, 0)
            t.Parent = workspace
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 3, 0.05);
        lua.load("assert(root.Position.X<x);t:Destroy()").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 31, 0.25);
        lua.load("assert(#finished==1 and not finished[1])").exec().unwrap();
    }

    #[test]
    fn standalone_walk_ignores_zero_input_and_times_out_while_seated() {
        let (lua, ctx, sched) = hero_world();
        lua.load(r#"
            h = workspace.Hero.Humanoid
            finished = {}
            h.MoveToFinished:Connect(function(ok) table.insert(finished, ok) end)
            h:MoveTo(Vector3.new(100,3,0))
            h:Move(Vector3.zero)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 1, 0.25);
        lua.load(r#"
            x = workspace.Hero.HumanoidRootPart.Position.X
            assert(x > 0, "zero input canceled walk")
            h.Sit = true
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 30, 0.25);
        lua.load(r#"
            assert(#finished == 0, "finished before timeout")
            assert(workspace.Hero.HumanoidRootPart.Position.X == x, "slid while seated")
            assert(h:GetState() == Enum.HumanoidStateType.Seated)
            assert(h.MoveDirection == Vector3.zero and h:GetMoveVelocity() == Vector3.zero)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 3, 0.25);
        lua.load("assert(#finished==1 and not finished[1])").exec().unwrap();
    }

    #[test]
    fn nested_world_model_does_not_step_or_collide_with_the_workspace() {
        let (lua, _, _) = setup_world(Vec::new());
        lua.load(r#"
            local preview = Instance.new("WorldModel", workspace)
            local group = Instance.new("Folder", preview)
            local function box(parent, x, y, anchored)
                local p = Instance.new("Part", parent)
                p.Anchored = anchored
                p.Size = Vector3.new(2,2,2)
                p.CFrame = CFrame.new(x,y,0)
                return p
            end
            local platform = box(group, 0, 5, true)
            local inner = box(group, 0, 10, false)
            local outer = box(workspace, 0, 10, false)
            workspace:StepPhysics(0.5)
            assert(inner.Position.Y == 10, "workspace moved preview: "..inner.Position.Y)
            assert(math.abs(outer.Position.Y - 1) < 0.05, "landed on preview: "..outer.Position.Y)
            local old = outer.CFrame
            preview:StepPhysics(0.5)
            assert(math.abs(inner.Position.Y - 7) < 0.05, "preview missed platform")
            assert(outer.CFrame == old)
            -- Moving a previously cached platform across a root boundary must be visible.
            platform.Parent = workspace
            outer.CFrame = CFrame.new(0,10,0)
            workspace:StepPhysics(0.5)
            assert(math.abs(outer.Position.Y - 7) < 0.05, "stale world membership")
        "#).exec().unwrap();
    }

    #[test]
    fn primitive_sweeps_reject_empty_sphere_corners_and_hit_real_surface() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            local ball=Instance.new("Part",workspace)
            ball.Anchored=true; ball.Shape=Enum.PartType.Ball
            ball.Size=Vector3.new(10,10,10)
            ball.CFrame=CFrame.new(0,15,0)
            local p=Instance.new("Part",workspace)
            p.Size=Vector3.one; p.CFrame=CFrame.new(4.7,23,4.7)
            p.AssemblyLinearVelocity=Vector3.new(0,-40,0)
            workspace:StepPhysics(.13,{p})
            assert(p.Position.Y<18, "bounding-box corner "..p.Position.Y)
            assert(#p:GetTouchingParts()==0)
            p.CFrame=CFrame.new(3,23,0)
            p.AssemblyLinearVelocity=Vector3.new(0,-40,0)
            workspace:StepPhysics(.08,{p})
            local contactY=15+math.sqrt(25-2.5*2.5)+.5
            assert(math.abs(p.Position.Y-contactY)<.12,"sphere surface "..p.Position.Y)
        "#).exec().unwrap();
    }

    #[test]
    fn changing_shape_after_a_cached_step_updates_touch_and_preserves_flags() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local a=Instance.new("Part",workspace)
            a.Size=Vector3.one*2; a.CFrame=CFrame.new(0,30,0); a.CanCollide=false
            local b=a:Clone(); b.CFrame=CFrame.new(1.8,30,1.8); b.Anchored=true; b.Parent=workspace
            local function check(expected)
                workspace:StepPhysics(.01,{a})
                assert(#a:GetTouchingParts()==expected,tostring(a.Shape))
            end
            check(1);check(1)
            a.Shape=Enum.PartType.Ball
            check(0);check(0)
            a.Shape=Enum.PartType.Block
            check(1)
            a.CanTouch=false
            check(0)
        "#).exec().unwrap();
        assert!(std::mem::size_of::<TouchCandidate>() <= 72);
    }

    #[test]
    fn fast_ball_impacts_follow_time_order_and_respect_exclusions() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function ball(x,y,speed)
                local p=Instance.new("Part",workspace)
                p.Shape=Enum.PartType.Ball
                p.Size=Vector3.one*2
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                p.CFrame=CFrame.new(x,y,0)
                p.AssemblyLinearVelocity=Vector3.xAxis*speed
                return p
            end
            local last=ball(8,20,0)
            local first=ball(0,20,600)
            local mid=ball(4,20,0)
            local left,right=ball(-3,40,420),ball(3,40,-420)
            local u,v=ball(-3,60,420),ball(3,60,-420)
            local ignore=Instance.new("NoCollisionConstraint",workspace)
            ignore.Part0,ignore.Part1=u,v
            local a,b=ball(-3,80,420),ball(3,82.1,-420)
            local wall=Instance.new("Part",workspace)
            wall.Anchored=true
            wall.Size=Vector3.new(2,10,10)
            wall.CFrame=CFrame.new(4,100,0)
            local ricochet,target=ball(0,100,600),ball(-4,100,0)
            workspace:StepPhysics(1/60)
            local function check(p,x,speed)
                assert(math.abs(p.Position.X-x)<.002,tostring(p.Position))
                assert(math.abs(p.AssemblyLinearVelocity.X-speed)<.002,tostring(p.AssemblyLinearVelocity))
            end
            check(first,2,0)
            check(mid,6,0)
            check(last,14,600)
            check(left,-6,-420)
            check(right,6,420)
            check(u,4,420)
            check(v,-4,-420)
            check(a,4,420)
            check(b,-4,-420)
            check(ricochet,-2,0)
            check(target,-8,-600)
        "#).exec().unwrap();
    }

    #[test]
    fn free_ball_reflects_along_ramp_normal_and_finishes_the_step() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local ramp=Instance.new("Part",workspace)
            ramp.Anchored=true
            ramp.Size=Vector3.new(20,2,20)
            ramp.CFrame=CFrame.new(0,20,0)*CFrame.Angles(0,0,math.rad(45))
            local n=ramp.CFrame.UpVector
            local p=Instance.new("Part",workspace)
            p.Shape=Enum.PartType.Ball
            p.Size=Vector3.one*2
            p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
            local impact=ramp.Position+2*n
            p.CFrame=CFrame.new(impact+Vector3.yAxis*.05)
            p.AssemblyLinearVelocity=-Vector3.yAxis*24
            workspace:StepPhysics(1/240)
            assert((p.AssemblyLinearVelocity+Vector3.xAxis*24).Magnitude<.001,tostring(p.AssemblyLinearVelocity))
            assert((p.Position-impact+Vector3.xAxis*.05).Magnitude<.001,tostring(p.Position))
        "#).exec().unwrap();
    }

    #[test]
    fn free_ball_recovers_floor_overlap_without_rewinding_tangent_motion() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local floor=Instance.new("Part",workspace)
            floor.Anchored=true
            floor.Size=Vector3.new(100,2,100)
            floor.CFrame=CFrame.new(0,10,0)
            local p=Instance.new("Part",workspace)
            p.Shape=Enum.PartType.Ball
            p.Size=Vector3.one*2
            p.CustomPhysicalProperties=PhysicalProperties.new(1,0,0)
            p.CFrame=CFrame.new(0,11.9,0)
            p.AssemblyLinearVelocity=Vector3.new(24,-1,0)
            workspace:StepPhysics(1/240)
            assert((p.Position-Vector3.new(.1,12,0)).Magnitude<.001,tostring(p.Position))
        "#).exec().unwrap();
    }

    #[test]
    fn stats_count_motion_and_live_workspace_contact_pairs() {
        let (lua, _ctx, _sched) = setup_world(vec![json!({
            "id":"remote","class_name":"Part","name":"Remote","parent":"ws","server_owned":true,
            "properties":{"Anchored":false,"AssemblyLinearVelocity":{"$vector3":[8.,0.,0.]}}
        })]);
        lua.load(r#"
            local stats = game:GetService("Stats")
            assert(stats.MovingPrimitivesCount == 1, "missing snapshot motion")
            workspace.Remote:Destroy()
            workspace.Gravity = 0
            local function box(parent,x)
                local p = Instance.new("Part",parent)
                p.Size = Vector3.one*2
                p.Position = Vector3.new(x,20,0)
                return p
            end
            local a,b = box(workspace,0), box(workspace,4)
            local weld = Instance.new("WeldConstraint",a)
            weld.Part0, weld.Part1 = a,b
            assert(stats.MovingPrimitivesCount == 0, "still parts")
            a.AssemblyAngularVelocity = Vector3.yAxis
            assert(stats.MovingPrimitivesCount == 2, "rotating assembly")
            a.AssemblyAngularVelocity = Vector3.zero
            a.AssemblyLinearVelocity = Vector3.xAxis
            assert(stats.MovingPrimitivesCount == 2, "moving assembly")
            b.Anchored = true
            assert(stats.MovingPrimitivesCount == 0, "anchored assembly")
            local preview = Instance.new("WorldModel",workspace)
            local x,y = box(preview,0),box(preview,0)
            assert(stats.PrimitivesCount==3, "preview primitives")
            x.CanCollide = false
            y.Anchored = true
            x.AssemblyLinearVelocity = Vector3.xAxis
            preview:StepPhysics(.01,{x})
            assert(#x:GetTouchingParts()==1 and stats.ContactsCount==0, "preview contacts")
            assert(stats.MovingPrimitivesCount==0, "preview movement")
            local sensor = box(workspace,2)
            sensor.Size = Vector3.new(6,1,1)
            sensor.CanCollide = false
            workspace:StepPhysics(.01,{sensor})
            assert(#sensor:GetTouchingParts()==2 and stats.ContactsCount==2, "two contacts")
            assert(stats.PrimitivesCount==4, "workspace primitives")
            sensor.Parent = preview
            assert(stats.ContactsCount==0, "stale contacts")
            assert(stats.PrimitivesCount==3, "stale primitives")
        "#).exec().unwrap();
    }

    #[test]
    fn awake_count_tracks_sleep_wake_and_rigid_anchors() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(r#"
            local function box(x)
                local p = Instance.new("Part",workspace)
                p.Size = Vector3.one*2
                p.Position = Vector3.new(x,3,0)
                p.CustomPhysicalProperties = PhysicalProperties.new(1,.5,0)
                return p
            end
            a,b = box(0),box(3)
            local weld = Instance.new("WeldConstraint",a)
            weld.Part0, weld.Part1 = a,b
            assert(workspace:GetNumAwakeParts()==2)
            b.Anchored = true
            assert(workspace:GetNumAwakeParts()==0, "welded to anchor")
            b.Anchored = false
            local preview = Instance.new("WorldModel",workspace)
            Instance.new("Part",preview)
            assert(workspace:GetNumAwakeParts()==2, "preview leaked into workspace")
            a.AssemblyLinearVelocity = -Vector3.yAxis
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,45,1./60.);
        assert_eq!(ensure_state(&lua).borrow().sleeping.len(),1);
        lua.load(r#"
            assert(workspace:GetNumAwakeParts()==0, "sleeping assembly still counted")
            a.AssemblyLinearVelocity = Vector3.yAxis*40
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        lua.load("assert(workspace:GetNumAwakeParts()==2, 'assembly did not wake')").exec().unwrap();
    }

    #[test]
    fn sleeping_box_watches_both_halves_of_a_split_floor() {
        let (lua,ctx,sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=120
            belts={}
            boxes={}
            for i=1,2 do
                local center=Vector3.yAxis*(i*40)
                for j=1,2 do
                    local belt=Instance.new("Part",workspace)
                    belt.Anchored=true
                    belt.CanTouch=false
                    belt.Size=Vector3.new(20,2,20)
                    belt.Position=center+Vector3.new(if j==1 then -10 else 10,-1,0)
                    if i==j then belts[i]=belt end
                end
                local box=Instance.new("Part",workspace)
                box.Size=Vector3.new(4,2,4)
                box.CustomPhysicalProperties=PhysicalProperties.new(1,.5,0)
                box.Position=center+Vector3.yAxis*3
                box.AssemblyLinearVelocity=-Vector3.yAxis
                boxes[i]=box
            end
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,35,1./60.);
        assert_eq!(ensure_state(&lua).borrow().sleeping.len(),2);
        lua.load("for _,belt in belts do belt.AssemblyLinearVelocity=Vector3.zAxis*10 end").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,1,1./60.);
        lua.load(r#"
            for i,box in boxes do
                assert(math.abs(box.AssemblyLinearVelocity.Z-.5)<.001,i..": "..tostring(box.AssemblyLinearVelocity))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn linked_impact_loops_rebound_across_light_interiors() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i=1,12 do
                local parts,offsets={},{}
                local center=Vector3.yAxis*30*i
                local spacing=if (i-1)%4<2 then 2.25 else 1.875
                local height=if i<=4 then .5 elseif i<=8 then 1 else 3.5
                local width=if i<=8 then 1.5 else 3.5
                for x=-width,width do
                    for z=-height,height do
                        if z==0 and math.abs(x)<1 then continue end
                        local axis=if i%2==0 then Vector3.new(x,0,z) else Vector3.new(z,0,-x)
                        local p=Instance.new("Part",workspace)
                        p.Shape=Enum.PartType.Ball
                        p.Size=Vector3.one*2
                        p.Position=center+axis*spacing
                        p.CustomPhysicalProperties=PhysicalProperties.new(if math.abs(x)==width then 100 else .1,0,.5)
                        p.AssemblyLinearVelocity=axis*(-30)
                        table.insert(parts,p)
                        offsets[p]=axis
                    end
                end
                -- Stop before the next diagonal collision across the hole.
                local dt=if height==1 and spacing<2 then 1/240 else 1/60
                workspace:StepPhysics(dt,parts)
                local finish=2+15*(dt-math.max(0,spacing-2)/30)
                for p,axis in offsets do
                    -- Across the hollow middle there is no opposing ball.
                    -- Frictionless side contacts preserve that component.
                    local free=Vector3.zero
                    if height==1 then
                        local horizontal=if i%2==0 then Vector3.xAxis*axis.X else Vector3.zAxis*axis.Z
                        local vertical=axis-horizontal
                        if vertical.Magnitude==0 then free=horizontal
                        elseif horizontal.Magnitude<1 then free=vertical end
                    end
                    local constrained=axis-free
                    local velocity=constrained*15-free*30
                    local position=center+constrained*finish+free*(spacing-30*dt)
                    assert((p.AssemblyLinearVelocity-velocity).Magnitude<.001,i..": "..tostring(p.AssemblyLinearVelocity))
                    assert((p.Position-position).Magnitude<.001,tostring(p.Position))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn simultaneous_radial_impacts_balance_a_light_center() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local x,y,z=Vector3.xAxis,Vector3.yAxis,Vector3.zAxis
            for i,axes in {{x,-x,z,-z},{x,y,z,-x,-y,-z},{-z,-x,z,x},{z,y,x,-x,-y,-z}} do
                local center=y*30*i
                local start=if i<=2 then 3 else 1.875
                local parts={}
                local function ball(axis,density)
                    local p=Instance.new("Part",workspace)
                    p.Shape=Enum.PartType.Ball
                    p.Size=Vector3.one*2
                    p.Position=center+axis*start
                    p.CustomPhysicalProperties=PhysicalProperties.new(density,.3,.5)
                    p.AssemblyLinearVelocity=axis*(-120)
                    table.insert(parts,p)
                    return p
                end
                for _,axis in axes do ball(axis,100) end
                local hub=ball(Vector3.zero,.1)
                workspace:StepPhysics(1/60,parts)
                assert(hub.AssemblyLinearVelocity.Magnitude<.001,i..": "..tostring(hub.AssemblyLinearVelocity))
                assert((hub.Position-center).Magnitude<.001,tostring(hub.Position))
                local finish=if i<=2 then 2.5 else 3
                for j,axis in axes do
                    local p=parts[j]
                    assert((p.AssemblyLinearVelocity-axis*60).Magnitude<.001,tostring(p.AssemblyLinearVelocity))
                    assert((p.Position-center-axis*finish).Magnitude<.001,tostring(p.Position))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn simultaneous_chains_balance_heavy_ends_in_either_order() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,count in {4,5,9,16,4,5,9,16} do
                local parts={}
                local axis=if i%2==0 then Vector3.zAxis else -Vector3.xAxis
                local spacing=if i<=4 then 2.25 else 1.875
                local center=Vector3.yAxis*30*i
                for k=1,count do
                    local j=if k%2==0 then count+1-k/2 else (k+1)/2
                    local p=Instance.new("Part",workspace)
                    p.Shape=Enum.PartType.Ball
                    p.Size=Vector3.one*2
                    p.Position=center+axis*((j-(count+1)/2)*spacing)
                    p.CustomPhysicalProperties=PhysicalProperties.new(if j==1 or j==count then 100 else .1,0,.5)
                    p.AssemblyLinearVelocity=axis*((count+1)/2-j)*30
                    parts[j]=p
                end
                workspace:StepPhysics(1/60,parts)
                for j,p in parts do
                    local offset=j-(count+1)/2
                    local finish=if i<=4 then 2.125 else 2.25
                    assert((p.AssemblyLinearVelocity-axis*offset*15).Magnitude<.001,i.."/"..j..": "..tostring(p.AssemblyLinearVelocity))
                    assert((p.Position-center-axis*offset*finish).Magnitude<.001,tostring(p.Position))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn light_centers_balance_heavy_simultaneous_impacts() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i=1,8 do
                local start=if i<=4 then 3 else 1.875
                local function body(s,height)
                    local p=Instance.new("Part",workspace)
                    if i%2==0 then p.Shape=Enum.PartType.Ball end
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(s*start,30*i+height,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(if s==0 then .1 else 100,.3,.5)
                    p.AssemblyLinearVelocity=Vector3.xAxis*(-s*120)
                    return p
                end
                local side=if (i-1)%4<2 then 1 else -1
                local a,b,c=body(side,0),body(0,0),body(-side,0)
                local d,e,f=body(-side,10),body(0,10),body(side,10)
                workspace:StepPhysics(1/60,{c,a,b,d,e,f})
                local finish=if i<=4 then 2.5 else 3
                for p,s in {[a]=side,[b]=0,[c]=-side,[d]=-side,[e]=0,[f]=side} do
                    assert(math.abs(p.AssemblyLinearVelocity.X-s*60)<.001,i..": "..tostring(p.AssemblyLinearVelocity))
                    assert(math.abs(p.Position.X-s*finish)<.001,i..": "..tostring(p.Position))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn simultaneous_overlaps_preserve_center_of_mass_and_rebound() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i=1,6 do
                local shape=({Enum.PartType.Block,Enum.PartType.Ball,Enum.PartType.Cylinder})[math.ceil(i/2)]
                local sign=if i%2==0 then -1 else 1
                local function body(s,x)
                    local p=Instance.new("Part",workspace)
                    p.Shape=shape
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(sign*x,30*i,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(if s==0 then 2 else 1,0,.5)
                    p.AssemblyLinearVelocity=Vector3.xAxis*(-sign*s*15)
                    return p
                end
                local a,b,c=body(-1,-1.75),body(0,0),body(1,1.875)
                workspace:StepPhysics(1/60,{a,b,c})
                -- The unequal penetrations put the mass center at +/- 1/32.
                local center=sign/32
                for p,s in {[a]=-1,[b]=0,[c]=1} do
                    assert(math.abs(p.AssemblyLinearVelocity.X-sign*s*7.5)<.001,i..": "..tostring(p.AssemblyLinearVelocity))
                    assert(math.abs(p.Position.X-center-sign*s*2.125)<.001,i..": "..tostring(p.Position))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn short_travel_impacts_rebound_during_the_step() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,shape in {Enum.PartType.Block,Enum.PartType.Ball,Enum.PartType.Cylinder} do
                local function body(s)
                    local p=Instance.new("Part",workspace)
                    p.Shape=shape
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(s*2.125,30*i,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,.5)
                    p.AssemblyLinearVelocity=Vector3.xAxis*(-s*15)
                    return p
                end
                local a,b,c=body(-1),body(0),body(1)
                workspace:StepPhysics(1/60,{a,b,c})
                assert(b.AssemblyLinearVelocity.Magnitude<.001,tostring(b.AssemblyLinearVelocity))
                for p,s in {[a]=-1,[c]=1} do
                    assert(math.abs(p.AssemblyLinearVelocity.X-s*7.5)<.001,tostring(p.AssemblyLinearVelocity))
                    assert(math.abs(p.Position.X-s*2.0625)<.001,tostring(p.Position))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn simultaneous_offset_impacts_turn_box_without_translation() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function part(s)
                local p=Instance.new("Part",workspace)
                if s~=0 then p.Shape=Enum.PartType.Ball end
                p.Size=Vector3.one*2
                p.Position=Vector3.new(s*4,30+s*.5,0)
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,.5)
                p.AssemblyLinearVelocity=Vector3.xAxis*(-s*240)
                return p
            end
            local a,b,c=part(-1),part(0),part(1)
            workspace:StepPhysics(1/100,{b,c,a})
            assert(b.AssemblyLinearVelocity.Magnitude<.001,tostring(b.AssemblyLinearVelocity))
            assert((b.Position-Vector3.yAxis*30).Magnitude<.001,tostring(b.Position))
            -- Two half-stud lever arms act on a cube with I = 2m/3.
            local impulse=360/(1/a:GetMass()+.5/(b:GetMass()*2/3))
            local spin=impulse/(b:GetMass()*2/3)
            assert(math.abs(b.AssemblyAngularVelocity.Z-spin)<.001,tostring(b.AssemblyAngularVelocity))
            assert(math.abs(b.CFrame.RightVector.Y-math.sin(spin/600))<.001,tostring(b.CFrame))
            assert(math.abs(c.AssemblyLinearVelocity.X+spin*.5-120)<.001,tostring(c.AssemblyLinearVelocity))
            -- The turning faces catch both departing balls a second time.
            workspace:StepPhysics(1/150,{a,b,c})
            assert(b.AssemblyLinearVelocity.Magnitude<.001,tostring(b.AssemblyLinearVelocity))
            assert((a.AssemblyLinearVelocity+c.AssemblyLinearVelocity).Magnitude<.001)
            assert(c.AssemblyLinearVelocity.Y>40,tostring(c.AssemblyLinearVelocity))
            -- Run the single-step comparison away from the first trio,
            -- which now acts as fixed scenery during the filtered step.
            local x,y,z=part(-1),part(0),part(1)
            for _,p in {x,y,z} do p.Position += Vector3.zAxis*20 end
            workspace:StepPhysics(1/60,{y,z,x})
            assert(y.AssemblyLinearVelocity.Magnitude<.001,tostring(y.AssemblyLinearVelocity))
            assert((z.AssemblyLinearVelocity-c.AssemblyLinearVelocity).Magnitude<.01,tostring(z.AssemblyLinearVelocity))
        "#).exec().unwrap();
    }

    #[test]
    fn simultaneous_primitive_impacts_use_preimpact_velocities() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i=1,28 do
                local bounce=if i<=4 then .5 else .25
                local spinning=i>8 and i<=12
                local function body(side)
                    local p=Instance.new("Part",workspace)
                    if i<=12 or (i>16 and i<=20 and side~=0) or (i>20 and i<=24 and side==0) then
                        p.Shape=Enum.PartType.Ball
                    elseif i>24 then
                        p.Shape=Enum.PartType.Cylinder
                    end
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(side*4,i*30,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(if side==0 then 2 else 1,1,bounce)
                    p.AssemblyLinearVelocity=Vector3.xAxis*(-side*240)
                    return p
                end
                local side=if i%2==0 then -1 else 1
                local a,b,c=body(side),body(0),body(-side)
                if spinning then b.AssemblyAngularVelocity=Vector3.zAxis*60 end
                workspace:StepPhysics(1/60,if (i-1)%4<2 then {a,b,c} else {c,b,a})
                assert(b.AssemblyLinearVelocity.Magnitude<.001,i..": "..tostring(b.AssemblyLinearVelocity))
                -- Both contacts stick: each unit-radius outer ball picks up
                -- 10 transverse speed and -25 spin, leaving 35 center spin.
                if spinning then assert(math.abs(b.AssemblyAngularVelocity.Z-35)<.001,tostring(b.AssemblyAngularVelocity)) end
                for p,s in {[a]=side,[c]=-side} do
                    if spinning then
                        assert(math.abs(p.AssemblyLinearVelocity.Y-s*10)<.001,tostring(p.AssemblyLinearVelocity))
                        assert(math.abs(p.AssemblyAngularVelocity.Z+25)<.001,tostring(p.AssemblyAngularVelocity))
                    end
                    assert(math.abs(p.AssemblyLinearVelocity.X-s*240*bounce)<.001,tostring(p.AssemblyLinearVelocity))
                    assert(math.abs(p.Position.X-s*(2+2*bounce))<.001,tostring(p.Position))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn trapped_bodies_slide_without_stalling_unrelated_flights() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function part(x)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one
                p.Position=Vector3.new(x,40,0)
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                return p
            end
            for _,x in {-1,1} do
                local wall=part(x)
                wall.Size=Vector3.new(1,10,10)
                wall.Anchored=true
            end
            local trapped,free=part(0),part(30)
            local box=part(0)
            box.Position+=Vector3.yAxis*3
            box.AssemblyLinearVelocity=Vector3.new(-600,0,-120)
            trapped.Shape=Enum.PartType.Ball
            trapped.AssemblyLinearVelocity=Vector3.new(600,0,120)
            free.AssemblyLinearVelocity=Vector3.zAxis*240
            local a,b=part(50),part(54)
            a.Shape=Enum.PartType.Ball
            b.Shape=Enum.PartType.Ball
            a.AssemblyLinearVelocity=Vector3.xAxis*600
            workspace:StepPhysics(1/60,{trapped,free,a,b,box})
            assert((box.Position-Vector3.new(0,43,-2)).Magnitude<.001,tostring(box.Position))
            assert(math.abs(box.AssemblyLinearVelocity.X)<.001,tostring(box.AssemblyLinearVelocity))
            assert(math.abs(trapped.Position.X)<.001,tostring(trapped.Position))
            assert(math.abs(trapped.Position.Z-2)<.001,tostring(trapped.Position))
            assert(math.abs(trapped.AssemblyLinearVelocity.X)<.001,tostring(trapped.AssemblyLinearVelocity))
            assert(math.abs(free.Position.Z-4)<.001,tostring(free.Position))
            assert(math.abs(a.Position.X-53)<.001,tostring(a.Position))
            assert(math.abs(b.Position.X-61)<.001,tostring(b.Position))
            assert(math.abs(b.AssemblyLinearVelocity.X-600)<.001)
        "#).exec().unwrap();
    }

    #[test]
    fn fast_rebounds_use_the_entire_step_and_still_find_late_pairs() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local props=PhysicalProperties.new(1,0,1)
            for i=1,4 do
                local function part(x,z)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one
                    p.Position=Vector3.new(x,i*40,z)
                    p.CustomPhysicalProperties=props
                    return p
                end
                for _,s in {-1,1} do
                    local wall=part(s*1.5,0)
                    wall.Size=Vector3.new(1,10,50)
                    wall.Anchored=true
                end
                local ball=part(0,0)
                ball.Shape=Enum.PartType.Ball
                ball.AssemblyLinearVelocity=Vector3.new(1200,0,600)
                local group={ball}
                local target
                if i>=3 then
                    target=part(0,9)
                    target.Shape=Enum.PartType.Ball
                    table.insert(group,target)
                elseif i==2 then
                    table.insert(group,part(30,0))
                end
                local steps=if i==4 then 40 else 1
                for _=1,steps do workspace:StepPhysics(1/(60*steps),group) end
                if target then
                    assert(target.AssemblyLinearVelocity.Magnitude>100,i..": "..tostring(target.AssemblyLinearVelocity))
                    if i==3 then
                        pos,vel=target.Position,target.AssemblyLinearVelocity
                    else
                        assert((target.Position-pos-40*Vector3.yAxis).Magnitude<.002,tostring(target.Position))
                        assert((target.AssemblyLinearVelocity-vel).Magnitude<.1,tostring(target.AssemblyLinearVelocity))
                    end
                else
                    assert((ball.Position-Vector3.new(0,i*40,10)).Magnitude<.001,i..": "..tostring(ball.Position))
                    assert((ball.AssemblyLinearVelocity-Vector3.new(1200,0,600)).Magnitude<.01)
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn ball_rotation_matches_split_steps_across_two_bounces() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function simulate(y,steps)
                local props=PhysicalProperties.new(1,1,1)
                local p=Instance.new("Part",workspace)
                p.Shape=Enum.PartType.Ball
                p.Size=Vector3.one*2
                p.CustomPhysicalProperties=props
                p.Position=Vector3.yAxis*y
                for _,side in {-1,1} do
                    local wall=Instance.new("Part",workspace)
                    wall.Size=Vector3.new(2,20,20)
                    wall.Position=p.Position+Vector3.xAxis*(side*4)
                    wall.Anchored=true
                    wall.CustomPhysicalProperties=props
                    wall.AssemblyLinearVelocity=if side==1 then Vector3.yAxis*12 else Vector3.zAxis*18
                end
                p.AssemblyLinearVelocity=Vector3.xAxis*480
                p.AssemblyAngularVelocity=Vector3.xAxis*4
                for i=1,steps do workspace:StepPhysics(1/(60*steps),{p}) end
                assert(p.AssemblyLinearVelocity.X>479 and math.abs(p.Position.X)<.001)
                assert(math.abs(p.AssemblyAngularVelocity.Y)>1 and math.abs(p.AssemblyAngularVelocity.Z)>1)
                return p.CFrame
            end
            local one,split=simulate(40,1),simulate(80,8)
            assert((one.RightVector-split.RightVector).Magnitude<.0001)
            assert((one.UpVector-split.UpVector).Magnitude<.0001)
        "#).exec().unwrap();
    }

    #[test]
    fn ball_friction_rotates_only_after_impact() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i=1,6 do
                local function ball(x)
                    local p=Instance.new("Part",workspace)
                    p.Shape=Enum.PartType.Ball
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(x,i*30,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,1,1)
                    return p
                end
                local a,b=ball(0),ball(4)
                b.Anchored=i<=4
                local group={a}
                if i==3 or i==4 then table.insert(group,ball(40)) end
                if not b.Anchored then table.insert(group,b) end
                local start=if i%2==0 then Vector3.new(4,0,20) else Vector3.zero
                a.AssemblyAngularVelocity=start
                a.AssemblyLinearVelocity=Vector3.xAxis*240
                if i%2==1 then b.AssemblyAngularVelocity=Vector3.zAxis*20 end
                local oldB=b.AssemblyAngularVelocity
                workspace:StepPhysics(1/60,group)
                local function turn(w)
                    if w.Magnitude==0 then return CFrame.identity end
                    return CFrame.fromAxisAngle(w.Unit,w.Magnitude/120)
                end
                local function check(p,w)
                    assert((p.AssemblyAngularVelocity-w).Magnitude>1)
                    local expected=turn(p.AssemblyAngularVelocity)*turn(w)
                    assert((p.CFrame.RightVector-expected.RightVector).Magnitude<.0001,
                        i..": "..tostring(p.CFrame.RightVector).." vs "..tostring(expected.RightVector))
                    assert((p.CFrame.UpVector-expected.UpVector).Magnitude<.0001)
                end
                check(a,start)
                if not b.Anchored then check(b,oldB) end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn off_center_wall_hit_spins_for_only_the_remaining_time() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i=1,2 do
                local function part(x,z,width)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.new(width,2,2)
                    p.Position=Vector3.new(x,i*40,z)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    return p
                end
                local post=part(1,5,1)
                post.Anchored=true
                local moving=part(0,0,4)
                moving.AssemblyLinearVelocity=Vector3.zAxis*240
                local group={moving}
                if i==2 then table.insert(group,part(30,0,2)) end
                workspace:StepPhysics(1/60,group)
                local spin=moving.AssemblyAngularVelocity.Y
                assert(math.abs(spin)>1,tostring(spin))
                local expected=CFrame.Angles(0,spin/240,0).RightVector
                assert((moving.CFrame.RightVector-expected).Magnitude<.0001,
                    i..": "..tostring(moving.CFrame.RightVector).." vs "..tostring(expected))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn off_center_hit_rotates_target_during_remaining_flight() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i=1,4 do
                local function part(x,z,width)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.new(width,2,2)
                    p.Position=Vector3.new(x,i*40,z)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    return p
                end
                local target
                if i<=2 then
                    target=part(0,0,4)
                else
                    target=part(-1,0,2)
                    local other=part(1,0,2)
                    local w=Instance.new("WeldConstraint",target)
                    w.Part0=target; w.Part1=other
                end
                local ball=part(1,-4,2)
                ball.Shape=Enum.PartType.Ball
                ball.AssemblyLinearVelocity=Vector3.zAxis*240
                workspace:StepPhysics(1/60,if i%2==1 then {ball,target} else {target,ball})
                local spin=target.AssemblyAngularVelocity.Y
                assert(math.abs(spin)>1,tostring(spin))
                -- The ball crosses the two-stud gap halfway through the step.
                local expected=CFrame.Angles(0,spin/120,0).RightVector
                assert((target.CFrame.RightVector-expected).Magnitude<.0001,
                    i..": "..tostring(target.CFrame.RightVector).." vs "..tostring(expected))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn spinning_mesh_keeps_its_offset_center_stationary() {
        let (lua, _ctx, _sched) = setup_world(vec![json!({
            "id":"offset","name":"Offset","class_name":"MeshPart","parent":"ws",
            "properties":{
                "Size":{"$vector3":[2,2,2]},"InitialSize":{"$vector3":[2,2,2]},
                "UnscaledVolume":8,"UnscaledCofm":{"$vector3":[0.5,0,0]},
                "Anchored":false,"CanCollide":false,"Massless":false,
                "CFrame":{"$cframe":{"position":[0,20,0],"rotation":[1,0,0,0,1,0,0,0,1]}}
            }
        })]);
        lua.load(r#"
            workspace.Gravity=0
            local p=workspace.Offset
            p.AssemblyAngularVelocity=Vector3.yAxis*3
            local center=p.AssemblyCenterOfMass
            assert(math.abs(center.X-.5)<.001)
            workspace:StepPhysics(.5,{p})
            assert(math.abs(p.CFrame.RightVector.Z)>.9,tostring(p.CFrame))
            assert((p.AssemblyCenterOfMass-center).Magnitude<.001,tostring(p.AssemblyCenterOfMass))
        "#).exec().unwrap();
    }

    #[test]
    fn free_asymmetric_spin_conserves_world_momentum_and_energy() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i=1,4 do
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.new(6,2,3)
                p.CFrame=CFrame.new(0,i*30,0)*CFrame.Angles(.3,.2,-.4)
                p.CanCollide=i%2==0
                if i>=3 then
                    local q=Instance.new("Part",workspace)
                    q.Size=Vector3.new(2,4,1)
                    q.CFrame=p.CFrame*CFrame.new(4,1,0)*CFrame.Angles(.2,.4,.1)
                    local w=Instance.new("WeldConstraint",p)
                    w.Part0=p; w.Part1=q
                end
                local initial=Vector3.new(3,5,-2)
                p.AssemblyAngularVelocity=initial
                local L=p:AngularAccelerationToTorque(initial)
                local energy=L:Dot(initial)
                local center=p.AssemblyCenterOfMass
                workspace:StepPhysics(1,{p})
                local v=p.AssemblyAngularVelocity
                local final=p:AngularAccelerationToTorque(v)
                assert((final-L).Magnitude/L.Magnitude<.0001,i..": "..tostring(final).." vs "..tostring(L))
                assert(math.abs(final:Dot(v)/energy-1)<.0001)
                assert((p.AssemblyCenterOfMass-center).Magnitude<.0001)
                assert((v-initial).Magnitude>.01)
            end
        "#).exec().unwrap();
    }

    #[test]
    fn moving_joint_containers_transfers_whole_assembly_motion() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            for i=1,3 do
                local group=Instance.new(if i==1 then "Folder" else "Model",workspace)
                local nested=Instance.new("Folder",group)
                local function cube(x)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(x,20*i,0)
                    return p
                end
                local a,b,c=cube(-2),cube(0),cube(2)
                if i==2 then b.Parent=nested end
                for _,p in {a,c} do
                    local w=Instance.new("WeldConstraint",if i==1 then nested else workspace)
                    w.Part0=b; w.Part1=p
                end
                b.AssemblyLinearVelocity=Vector3.xAxis*3
                b.AssemblyAngularVelocity=Vector3.zAxis*4
                local target=if i==3 then b else group
                target.Parent=nil
                assert(a.AssemblyLinearVelocity==Vector3.new(3,-8,0),i..": "..tostring(a.AssemblyLinearVelocity))
                assert(c.AssemblyLinearVelocity==Vector3.new(3,8,0))
                b.AssemblyLinearVelocity=Vector3.xAxis*9
                target.Parent=workspace
                for _,p in {a,b,c} do
                    assert(p.AssemblyLinearVelocity==Vector3.xAxis*5,i..": "..tostring(p.AssemblyLinearVelocity))
                    assert(math.abs(p.AssemblyAngularVelocity.Z-4)<1e-5)
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn shared_rigid_socket_merges_all_incoming_bodies_once() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            local function cube(x,v)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,40,0)
                p.AssemblyLinearVelocity=Vector3.xAxis*v
                return p
            end
            local a,b,c=cube(-2,3),cube(0,6),cube(2,12)
            local s=Instance.new("Attachment")
            for _,p in {a,c} do
                local t=Instance.new("Attachment",p)
                t.Position=-Vector3.xAxis*p.Position.X
                local w=Instance.new("RigidConstraint",workspace)
                w.Attachment0=s; w.Attachment1=t
            end
            s.Parent=b
            for _,p in {a,b,c} do
                assert(p.AssemblyLinearVelocity==Vector3.xAxis*7,tostring(p.AssemblyLinearVelocity))
            end
            b.AssemblyAngularVelocity=Vector3.zAxis*3
            s.Parent=nil
            assert(a.AssemblyLinearVelocity==Vector3.new(7,-6,0))
            assert(c.AssemblyLinearVelocity==Vector3.new(7,6,0))
            s.Parent=b
            assert(math.abs(b.AssemblyAngularVelocity.Z-3)<1e-5)
        "#).exec().unwrap();
    }

    #[test]
    fn rigid_socket_parent_changes_transfer_motion() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            for i=1,4 do
                local function cube(x)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(x,i*30,0)
                    return p
                end
                local a,b,c=cube(-1),cube(1),cube(-1)
                local s=Instance.new("Attachment",a)
                local t=Instance.new("Attachment",b)
                t.Position=-Vector3.xAxis*2
                local w=Instance.new("RigidConstraint",workspace)
                w.Attachment0=s; w.Attachment1=t
                a.AssemblyAngularVelocity=Vector3.zAxis*4
                a.AssemblyLinearVelocity=Vector3.xAxis*6
                if i==1 then s:Destroy()
                elseif i==2 then s.Parent=nil
                elseif i==3 then s.Parent=c
                else s.Parent=nil; s.Parent=c end
                assert(a.AssemblyLinearVelocity==Vector3.new(6,-4,0),i..": "..tostring(a.AssemblyLinearVelocity))
                if i<=2 then
                    assert(b.AssemblyLinearVelocity==Vector3.new(6,4,0))
                else
                    for _,p in {b,c} do
                        assert(p.AssemblyLinearVelocity==Vector3.new(3,2,0),i..": "..tostring(p.AssemblyLinearVelocity))
                        assert(math.abs(p.AssemblyAngularVelocity.Z-2)<1e-5,tostring(p.AssemblyAngularVelocity))
                    end
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn moving_weld_rewire_matches_release_then_reconnect() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            local function build(y,reverse,loop,spin,direct,socket)
                local function cube(x)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(x,y,0)
                    return p
                end
                local function weld(a,b)
                    local w=Instance.new("WeldConstraint",a)
                    w.Part0=a; w.Part1=b
                    return w
                end
                local a,b,c,d=cube(-2),cube(0),cube(2),cube(4)
                local function attachment(p)
                    local att=Instance.new("Attachment",p)
                    att.Position=Vector3.xAxis*(-p.Position.X)
                    return att
                end
                local first,second=if reverse then b else a,if reverse then a else b
                local w,replacement,key
                if socket then
                    w=Instance.new("RigidConstraint",a)
                    w.Attachment0=attachment(first)
                    w.Attachment1=attachment(second)
                    replacement=attachment(d)
                    key=if reverse then "Attachment1" else "Attachment0"
                else
                    w=weld(first,second)
                    replacement=d
                    key=if reverse then "Part1" else "Part0"
                end
                weld(b,c)
                if loop then weld(a,c) end
                a.AssemblyLinearVelocity=Vector3.new(2,4,6)
                a.AssemblyAngularVelocity=Vector3.zAxis*spin
                d.AssemblyLinearVelocity=Vector3.new(0,-2,1)
                if not direct then w[key]=nil end
                w[key]=replacement
                return {a,b,c,d}
            end
            for i=1,16 do
                local function make(direct)
                    return build(i*40+(if direct then 10 else 0),i%2==0,(i-1)%8>=4,if (i-1)%4<2 then 3 else 0,direct,i>8)
                end
                local expected,actual=make(false),make(true)
                for j,p in actual do
                    for _,key in {"AssemblyLinearVelocity","AssemblyAngularVelocity"} do
                        assert((p[key]-expected[j][key]).Magnitude<1e-5,
                            i.."/"..j.." "..key.." "..tostring(p[key]).." vs "..tostring(expected[j][key]))
                    end
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn welded_merge_weights_incoming_assemblies_not_endpoints() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            local function cube(x)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,50,0)
                return p
            end
            local function weld(a,b)
                local w=Instance.new("WeldConstraint",a)
                w.Part0=a; w.Part1=b
            end
            local a,b,c,d=cube(-2),cube(0),cube(2),cube(4)
            weld(a,b)
            a.AssemblyLinearVelocity=Vector3.xAxis*9
            weld(b,c)
            d.Massless=true
            d.AssemblyLinearVelocity=Vector3.yAxis*30
            weld(c,d)
            for _,p in {a,b,c,d} do
                assert(p.AssemblyLinearVelocity==Vector3.xAxis*6,tostring(p.AssemblyLinearVelocity))
                assert(p.AssemblyAngularVelocity.Magnitude<1e-5)
            end
        "#).exec().unwrap();
    }

    #[test]
    fn joining_moving_bodies_preserves_linear_and_angular_momentum() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            for i=1,4 do
                local function cube(x)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(x,i*20,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,0)
                    return p
                end
                local a,b=cube(-1),cube(1)
                local w=Instance.new("WeldConstraint")
                if i~=3 then w.Parent=a end
                if i==2 then w.Enabled=false end
                if i==4 then w.Part1=b else w.Part0=a end
                a.AssemblyLinearVelocity=Vector3.new(2,-5,0)
                b.AssemblyLinearVelocity=Vector3.new(4,5,0)
                b.AssemblyAngularVelocity=Vector3.zAxis*5
                if i==4 then w.Part0=a else w.Part1=b end
                if i==2 then w.Enabled=true end
                if i==3 then w.Parent=a end
                -- Orbital momentum 80 plus spin 80/3, divided by Izz=80/3.
                for _,p in {a,b} do
                    assert(p.AssemblyLinearVelocity==Vector3.xAxis*3,i..": "..tostring(p.AssemblyLinearVelocity))
                    assert((p.AssemblyAngularVelocity-Vector3.zAxis*4).Magnitude<1e-5,tostring(p.AssemblyAngularVelocity))
                end
                w.Enabled=false
                w.Enabled=true
                assert((a.AssemblyAngularVelocity-Vector3.zAxis*4).Magnitude<1e-5)
            end
        "#).exec().unwrap();
    }

    #[test]
    fn welded_velocity_and_impulses_use_the_whole_local_body() {
        let (lua, _ctx, sched) = setup_world(vec![]);
        lua.load(r#"
            local function cube(x)
                local p=Instance.new("Part",workspace)
                p.Position=Vector3.new(x,50,0)
                p.Size=Vector3.one*2
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,0)
                return p
            end
            local a,b=cube(-1),cube(1)
            b.RootPriority=100
            local weld=Instance.new("WeldConstraint",a)
            weld.Part0=a; weld.Part1=b
            assert(a.AssemblyRootPart==b)
            local seen
            local conn=b:GetPropertyChangedSignal("AssemblyLinearVelocity"):Connect(function()
                seen=a.AssemblyLinearVelocity
            end)
            a.AssemblyLinearVelocity=Vector3.xAxis
            function checkWeld()
                assert(seen==Vector3.xAxis,"listener saw "..tostring(seen))
                conn:Disconnect()
                a.AssemblyAngularVelocity=Vector3.zAxis
                assert(b.AssemblyLinearVelocity==Vector3.xAxis)
                assert(b.AssemblyAngularVelocity==Vector3.zAxis)
                a:ApplyImpulse(Vector3.yAxis*16)
                -- Izz for a 4x2x2 box of mass 16 is 80/3.
                a:ApplyAngularImpulse(Vector3.zAxis*(80/3))
                for _,p in {a,b} do
                    assert(p.AssemblyLinearVelocity==Vector3.new(1,1,0))
                    assert(math.abs(p.AssemblyAngularVelocity.Z-2)<1e-5,tostring(p.AssemblyAngularVelocity))
                end
                local inherited=a:GetVelocityAtPosition(a.Position)
                weld.Enabled=false
                b.AssemblyLinearVelocity=Vector3.zero
                b.AssemblyAngularVelocity=Vector3.zero
                assert((a.AssemblyLinearVelocity-inherited).Magnitude<1e-5)
                assert(math.abs(a.AssemblyAngularVelocity.Z-2)<1e-5)
            end
        "#).exec().unwrap();
        let report = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        lua.load("checkWeld()").exec().unwrap();
    }

    #[test]
    fn deleting_spinning_middle_part_releases_both_sides() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            local function part(x)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,50,0)
                return p
            end
            local a,b,c=part(-2),part(0),part(2)
            for _,side in {a,c} do
                local w=Instance.new("WeldConstraint",workspace)
                w.Part0=b; w.Part1=side
            end
            b.AssemblyAngularVelocity=Vector3.zAxis*3
            b:Destroy()
            assert(a.AssemblyLinearVelocity.Y==-6,tostring(a.AssemblyLinearVelocity))
            assert(c.AssemblyLinearVelocity.Y==6,tostring(c.AssemblyLinearVelocity))
        "#).exec().unwrap();
    }

    #[test]
    fn spinning_weld_split_preserves_each_fragments_point_velocity() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            for i=1,5 do
                local function part(x)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(x,i*20,0)
                    return p
                end
                local function weld(a,b)
                    local w=Instance.new("WeldConstraint",a)
                    w.Part0=a; w.Part1=b
                    return w
                end
                local a,b,c=part(-2),part(0),part(2)
                local cut=weld(a,b)
                weld(b,c)
                local extra=weld(a,c)
                a.AssemblyLinearVelocity=Vector3.new(3,4,5)
                a.AssemblyAngularVelocity=Vector3.new(0,2,3)
                extra:Destroy()
                assert(b.AssemblyLinearVelocity==Vector3.new(3,4,5))
                if i==1 then cut.Enabled=false
                elseif i==2 then cut:Destroy()
                elseif i==3 then cut.Part0=nil
                elseif i==4 then cut.Part1=nil
                else cut.Parent=nil end
                assert(a.AssemblyLinearVelocity==Vector3.new(3,-2,9),i..": "..tostring(a.AssemblyLinearVelocity))
                for _,p in {b,c} do
                    assert(p.AssemblyLinearVelocity==Vector3.new(3,7,3),i..": "..tostring(p.AssemblyLinearVelocity))
                    assert(p.AssemblyAngularVelocity==Vector3.new(0,2,3))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn welded_center_balances_simultaneous_hits_from_two_bodies() {
        let (lua, _world, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            matched={}
            for i=1,8 do
                local function block(x,z,width,bounce)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.new(2,2,width)
                    p.Position=Vector3.new(x,i*30,z)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,bounce)
                    return p
                end
                local a,b=block(0,-1,2,i%2),block(0,1,2,1-i%2)
                local w=Instance.new("WeldConstraint",a)
                w.Part0=a; w.Part1=b
                local start=if i<=4 then 4 else 1.75
                local l,r=block(-start,0,4,0),block(start,0,4,0)
                l.AssemblyLinearVelocity=Vector3.xAxis*240
                r.AssemblyLinearVelocity=-Vector3.xAxis*240
                for k,p in {a,b} do
                    p:BindToCollisionSummaries(function(rows)
                        local seen={}
                        for _,row in rows do seen[row.Part1]=true end
                        matched[2*i+k]=seen[l] and seen[r]
                    end)
                end
                workspace:StepPhysics(1/60,if (i-1)%4<2 then {l,a,r} else {r,b,l})
                assert(a.AssemblyLinearVelocity.Magnitude<.001,tostring(a.AssemblyLinearVelocity))
                assert(a.AssemblyAngularVelocity.Magnitude<.001,tostring(a.AssemblyAngularVelocity))
                assert(math.abs(l.AssemblyLinearVelocity.X+60)<.001,tostring(l.AssemblyLinearVelocity))
                assert(math.abs(r.AssemblyLinearVelocity.X-60)<.001,tostring(r.AssemblyLinearVelocity))
                local finish=if i<=4 then 2.5 else 3
                assert(math.abs(l.Position.X+finish)<.001,tostring(l.Position))
                assert(math.abs(r.Position.X-finish)<.001,tostring(r.Position))
            end
        "#).exec().unwrap();
        let report = scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(report.errors.is_empty());
        lua.load("for i=3,18 do assert(matched[i],i) end").exec().unwrap();
    }

    #[test]
    fn mixed_welded_materials_share_dynamic_bounce() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,speed in {240,240,12,12,240,240,12,12} do
                local center=Vector3.yAxis*(i*40)
                local function block(x,z,width,bounce)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.new(width,2,2)
                    p.Position=center+Vector3.new(x,0,z)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,bounce)
                    return p
                end
                local first=i%2
                local width=if i<=4 then 2 else 1
                local a=block(-2+width/2,0,width,first)
                local b=block(width/2,0,4-width,1-first)
                local weld=Instance.new("WeldConstraint",a)
                weld.Part0=a; weld.Part1=b
                local target=block(0,2+speed/120,4,0)
                a.AssemblyLinearVelocity=Vector3.zAxis*speed
                workspace:StepPhysics(1/60,{a,target})
                local bounce=(if first==1 then width else 4-width)/8
                for part,fraction in {[a]=(1-bounce)/2,[target]=(1+bounce)/2} do
                    local v=part.AssemblyLinearVelocity
                    assert(math.abs(v.Z-speed*fraction)<.01,i..": "..tostring(v))
                    assert(part.AssemblyAngularVelocity.Magnitude<.001)
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn fast_and_spinning_boxes_share_split_surface_impulses() {
        let (lua,_ctx,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i=1,8 do
                local center=Vector3.yAxis*(i*40)
                local spin=if i>4 then 3 else 0
                local mixed=(i-1)%4>=2
                for _,dir in {1,-1} do
                    local side=if i%2==1 then dir else -dir
                    local belt=Instance.new("Part",workspace)
                    belt.Anchored=true
                    belt.Size=Vector3.new(20,2,20)
                    belt.Position=center+Vector3.new(10*side,-1,0)
                    belt.AssemblyLinearVelocity=Vector3.zAxis*(side*100)
                    belt.CustomPhysicalProperties=PhysicalProperties.new(1,.1,if mixed and side>0 then 1 else 0)
                end
                local box=Instance.new("Part",workspace)
                box.Size=Vector3.new(4,2,4)
                box.Position=center+Vector3.yAxis*3
                box.AssemblyLinearVelocity=-Vector3.yAxis*240
                box.AssemblyAngularVelocity=Vector3.yAxis*spin
                workspace:StepPhysics(1/60,{box})
                local v=box.AssemblyLinearVelocity
                assert(math.abs(v.Y-(if mixed then 120 else 0))<.01,i..": "..tostring(v))
                if not mixed then
                    assert(math.abs(v.Z)<.001,i..": "..tostring(v))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn split_belts_apply_a_friction_couple_without_artificial_translation() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=120
            for i,mode in {1,-1,0} do
                local center=Vector3.yAxis*(i*40)
                local props=PhysicalProperties.new(1,.5,0)
                for _,side in {-1,1} do
                    local belt=Instance.new("Part",workspace)
                    belt.Anchored=true
                    belt.CustomPhysicalProperties=props
                    belt.Size=Vector3.new(20,2,20)
                    belt.Position=center+Vector3.new(10*side,-1,0)
                    belt.AssemblyLinearVelocity=Vector3.zAxis*(if mode==0 then 10 else mode*side*10)
                end
                local box=Instance.new("Part",workspace)
                box.Size=Vector3.new(4,2,4)
                box.CustomPhysicalProperties=props
                box.Position=center+Vector3.yAxis
                workspace:StepPhysics(1/60,{box})
                -- Normal impulse/mass = 2; each half supplies .5 at
                -- a one-stud lever. Iyy/mass = (4^2+4^2)/12.
                local expected=Vector3.yAxis*(-mode*3/8)
                assert((box.AssemblyAngularVelocity-expected).Magnitude<.001,tostring(box.AssemblyAngularVelocity))
                local speed=if mode==0 then Vector3.zAxis else Vector3.zero
                assert((box.AssemblyLinearVelocity-speed).Magnitude<.001,tostring(box.AssemblyLinearVelocity))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn split_conveyors_share_traction_by_contact_area() {
        let (lua,_ctx,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=120
            for i,x in {0,0,1,1,-1,-1} do
                local center=Vector3.yAxis*(i*40)
                for _,dir in {1,-1} do
                    local side=if i%2==1 then dir else -dir
                    local belt=Instance.new("Part",workspace)
                    belt.Anchored=true
                    belt.Size=Vector3.new(20,2,20)
                    belt.Position=center+Vector3.new(10*side,-1,0)
                    belt.AssemblyLinearVelocity=Vector3.zAxis*(side*10)
                end
                local box=Instance.new("Part",workspace)
                box.Size=Vector3.new(4,2,4)
                box.CustomPhysicalProperties=PhysicalProperties.new(1,.5,0)
                box.Position=center+Vector3.new(x,1,0)
                workspace:StepPhysics(1/60,{box})
                local v=box.AssemblyLinearVelocity
                assert(math.abs(v.Z-x*.5)<.001,i..": "..tostring(v))
                assert(math.abs(box.Position.Z-x/120)<.001)
            end
        "#).exec().unwrap();
    }

    #[test]
    fn turning_platform_uses_the_contact_point_and_welded_foot_material() {
        let (lua,_ctx,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=120
            local floor=Instance.new("Part",workspace)
            floor.Anchored=true
            floor.Size=Vector3.new(50,2,50)
            floor.Position=Vector3.yAxis*10
            floor.AssemblyAngularVelocity=Vector3.yAxis*2
            for _,x in {-5,5} do
                local function box(y,friction)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(x,y,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,friction,0)
                    return p
                end
                local root=box(14,0)
                root.RootPriority=50
                local foot=box(12,.5)
                local weld=Instance.new("WeldConstraint",root)
                weld.Part0=root;weld.Part1=foot
                workspace:StepPhysics(1/60,{root})
                local v=root.AssemblyLinearVelocity
                assert((v+Vector3.zAxis*x/5).Magnitude<.001,tostring(v))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn conveyors_wake_sleeping_boxes_and_apply_relative_friction() {
        let (lua,ctx,sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=120
            belt=Instance.new("Part",workspace)
            belt.Size=Vector3.new(100,2,100)
            belt.Anchored=true
            belt.CanTouch=false
            belt.Position=Vector3.yAxis*10
            function crate(x,friction)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.CustomPhysicalProperties=PhysicalProperties.new(1,friction,0)
                p.Position=Vector3.new(x,14,0)
                p.AssemblyLinearVelocity=-Vector3.yAxis
                return p
            end
            box=crate(0,.5)
            ice=crate(-10,0)
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,30,1./60.);
        assert_eq!(ensure_state(&lua).borrow().sleeping.len(),2);
        lua.load("belt.AssemblyLinearVelocity=Vector3.new(6,0,8)").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,1,1./60.);
        lua.load(r#"
            local v=box.AssemblyLinearVelocity
            assert((v-Vector3.new(.6,0,.8)).Magnitude<.001,tostring(v))
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,14,1./60.);
        lua.load(r#"
            assert((box.AssemblyLinearVelocity-belt.AssemblyLinearVelocity).Magnitude<.001)
            assert(box.Position.X>.5 and box.Position.Z>.5)
            assert(ice.AssemblyLinearVelocity.Magnitude<.001 and ice.Position.X==-10)
            belt.AssemblyLinearVelocity=Vector3.zero
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,15,1./60.);
        assert_eq!(ensure_state(&lua).borrow().sleeping.len(),2);
    }

    #[test]
    fn free_ball_rolls_with_conveyor_without_losing_speed_to_ground_drag() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=120
            local floor=Instance.new("Part",workspace)
            floor.Anchored=true
            floor.Size=Vector3.new(100,2,100)
            floor.CFrame=CFrame.new(0,10,0)
            floor.AssemblyLinearVelocity=Vector3.xAxis*7
            local p=Instance.new("Part",workspace)
            p.Shape=Enum.PartType.Ball
            p.Size=Vector3.one*2
            p.CustomPhysicalProperties=PhysicalProperties.new(1,1,0)
            p.CFrame=CFrame.new(0,12,0)
            for i=1,10 do workspace:StepPhysics(1/240) end
            assert(math.abs(p.Position.Y-12)<.001)
            assert(p.AssemblyAngularVelocity.Z>0 and p.AssemblyLinearVelocity.X>0)
            local contact=p:GetVelocityAtPosition(p.Position-Vector3.yAxis)
            assert((contact-floor.AssemblyLinearVelocity).Magnitude<.001,tostring(contact))
        "#).exec().unwrap();
    }

    #[test]
    fn tilted_drum_hits_box_rim_without_recapturing_separating_pair() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local b=Instance.new("Part",workspace)
            b.Size=Vector3.new(10,2,10)
            b.CFrame=CFrame.new(0,30,0)
            local a=Instance.new("Part",workspace)
            a.Shape=Enum.PartType.Cylinder
            a.Size=Vector3.new(4,2,2)
            a.CFrame=CFrame.new(0,36,0)*CFrame.Angles(0,0,.35)
            local props=PhysicalProperties.new(1,0,1)
            a.CustomPhysicalProperties,b.CustomPhysicalProperties=props,props
            a.AssemblyLinearVelocity=-Vector3.yAxis*480
            workspace:StepPhysics(1/60)
            assert(a.AssemblyAngularVelocity.Magnitude>1,tostring(a.AssemblyAngularVelocity))
            assert(b.AssemblyLinearVelocity.Y<0)
            local momentum=a.AssemblyLinearVelocity*a.AssemblyMass+b.AssemblyLinearVelocity*b.AssemblyMass
            assert((momentum+Vector3.yAxis*480*a.AssemblyMass).Magnitude<.02)
            a.CFrame=CFrame.new(0,32.75,0)*CFrame.Angles(0,0,.35)
            a.AssemblyAngularVelocity=Vector3.zero
            a.AssemblyLinearVelocity=Vector3.yAxis
            b.CFrame=CFrame.new(0,30,0)
            b.AssemblyAngularVelocity,b.AssemblyLinearVelocity=Vector3.zero,Vector3.zero
            workspace:StepPhysics(1/240)
            assert(math.abs(a.Position.Y-32.75-1/240)<.001,tostring(a.Position))
        "#).exec().unwrap();
    }

    #[test]
    fn cylinder_bounces_straight_across_unevenly_split_tiles() {
        let (lua, _world, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            seamReports={}
            local props=PhysicalProperties.new(1,0,1)
            for i,cap in {true,false,true,false} do
                local origin=Vector3.yAxis*i*40
                for j,x in {-3,3} do
                    local tile=Instance.new("Part",workspace)
                    tile.Size=Vector3.new(6,2,8)
                    tile.Position=origin+Vector3.new(if i>2 then -x else x,-1,0)
                    tile.Anchored=true
                    tile.CustomPhysicalProperties=props
                end
                local p=Instance.new("Part",workspace)
                p.Shape=Enum.PartType.Cylinder
                p.Size=Vector3.new(4,2,2)
                p.CFrame=CFrame.new(origin+Vector3.new(.375,6,0))
                if cap then p.CFrame*=CFrame.Angles(0,0,math.pi/2) end
                p.CustomPhysicalProperties=props
                p.AssemblyLinearVelocity=-Vector3.yAxis*480
                p:BindToCollisionSummaries(function(rows) seamReports[i]=rows end)
                workspace:StepPhysics(1/60,{p})
                assert(p.AssemblyAngularVelocity.Magnitude<.01,i..": "..tostring(p.AssemblyAngularVelocity))
                assert(math.abs(p.AssemblyLinearVelocity.Y-480)<.01,tostring(p.AssemblyLinearVelocity))
                assert(math.abs(p.Position.Y-origin.Y-(if cap then 6 else 4))<.002)
            end
        "#).exec().unwrap();
        let result = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(30));
        assert!(result.errors.is_empty());
        lua.load(r#"
            for i=1,4 do
                local rows=seamReports[i]
                assert(#rows==2 and rows[1].Part1~=rows[2].Part1,tostring(#rows))
                local area=rows[1].Area+rows[2].Area
                assert(math.abs(area-(if i%2==1 then math.pi else 0))<.0001,tostring(area))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn cylinder_box_impulse_tracks_supported_side_and_cap() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,cap in {false,true,true} do
                local box=Instance.new("Part",workspace)
                box.Anchored=i~=3
                box.Size=Vector3.one*6
                box.Position=Vector3.yAxis*i*50
                local drum=Instance.new("Part",workspace)
                drum.Shape=Enum.PartType.Cylinder
                drum.Size=Vector3.new(4,2,2)
                drum.CFrame=CFrame.new(box.Position+Vector3.new(3,9,0))
                if cap then drum.CFrame*=CFrame.Angles(0,0,math.pi/2) end
                local props=PhysicalProperties.new(1,0,1)
                box.CustomPhysicalProperties,drum.CustomPhysicalProperties=props,props
                drum.AssemblyLinearVelocity=-600*Vector3.yAxis
                workspace:StepPhysics(1/60,{drum,box})
                -- Angular impulse divided by linear impulse gives the moment arm.
                local inertia=19/12
                local arm=-drum.AssemblyAngularVelocity.Z*inertia/(600+drum.AssemblyLinearVelocity.Y)
                local expected=if cap then 4/(3*math.pi) else 1
                assert(math.abs(arm-expected)<.01,i..": "..tostring(arm))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn cylinder_overhang_spins_only_when_supported_by_the_ramp() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local n=Vector3.new(0,1,-1).Unit
            for i,x in {0,3,5.25} do
                local ramp=Instance.new("WedgePart",workspace)
                ramp.Anchored=true
                ramp.Size=Vector3.one*6
                ramp.Position=Vector3.yAxis*i*50
                local drum=Instance.new("Part",workspace)
                drum.Shape=Enum.PartType.Cylinder
                drum.Size=Vector3.new(4,2,2)
                drum.Position=ramp.Position+Vector3.xAxis*x+n*6
                local props=PhysicalProperties.new(1,0,1)
                ramp.CustomPhysicalProperties,drum.CustomPhysicalProperties=props,props
                drum.AssemblyLinearVelocity=-600*n
                workspace:StepPhysics(1/60,{drum})
                local spin=drum.AssemblyAngularVelocity.Magnitude
                local speed=drum.AssemblyLinearVelocity:Dot(n)
                if i==1 then assert(spin<.02 and speed>599,tostring(speed))
                elseif i==2 then assert(spin>1 and speed>-599,tostring(spin))
                else assert(spin<.02 and speed < -599,tostring(speed)) end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn opposing_wedge_slopes_rebound_but_empty_corners_clear() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local props=PhysicalProperties.new(1,0,1)
            local n=Vector3.new(0,1,-1).Unit
            for i=1,2 do
                local origin=Vector3.yAxis*i*40
                local a=Instance.new("WedgePart",workspace)
                local b=Instance.new("WedgePart",workspace)
                a.Size,b.Size=Vector3.one*4,Vector3.one*4
                a.CustomPhysicalProperties,b.CustomPhysicalProperties=props,props
                b.Anchored=true
                b.CFrame=CFrame.new(origin)*CFrame.Angles(math.pi,0,0)
                if i==1 then
                    a.Position=origin-6*n
                    a.AssemblyLinearVelocity=720*n
                else
                    -- Bounding boxes cross, but the parallel slopes stay apart.
                    a.Position=origin-n-Vector3.xAxis*6
                    a.AssemblyLinearVelocity=720*Vector3.xAxis
                end
                workspace:StepPhysics(1/60,{a})
                local expected=if i==1 then -6*n else Vector3.xAxis*6-n
                assert((a.Position-origin-expected).Magnitude<.002,tostring(a.Position))
                assert(a.AssemblyAngularVelocity.Magnitude<.02,tostring(a.AssemblyAngularVelocity))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn moving_wedge_faces_bounce_on_anchored_plates_through_mass_center() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,class in {"WedgePart","CornerWedgePart","CornerWedgePart"} do
                local ramp=Instance.new(class,workspace)
                ramp.Size=Vector3.one*4
                ramp.CFrame=CFrame.new(0,i*50,0)*CFrame.Angles(0,.4,0)
                local n=ramp.CFrame:VectorToWorldSpace((if i==1 then Vector3.new(0,1,-1) else Vector3.new(-1,1,0)).Unit)
                local origin=ramp.Position
                local plate=Instance.new("Part",workspace)
                plate.Anchored=true
                plate.Size=if i==1 then Vector3.new(20,20,.5) else Vector3.one*.5
                local center=ramp.AssemblyCenterOfMass
                local face=center-n*(center-origin):Dot(n)
                if i==3 then face+=ramp.CFrame.LookVector*.5 end
                plate.CFrame=CFrame.lookAt(face+n*6.25,face)
                local props=PhysicalProperties.new(1,0,1)
                ramp.CustomPhysicalProperties,plate.CustomPhysicalProperties=props,props
                ramp.AssemblyLinearVelocity=720*n
                workspace:StepPhysics(1/60,{ramp})
                if i==3 then
                    assert(ramp.AssemblyLinearVelocity:Dot(n)<0 and ramp.AssemblyAngularVelocity.Magnitude>1)
                    continue
                end
                assert((ramp.AssemblyLinearVelocity+720*n).Magnitude<.05,i..": "..tostring(ramp.AssemblyLinearVelocity))
                assert((ramp.Position-origin).Magnitude<.002,tostring(ramp.Position))
                assert(ramp.AssemblyAngularVelocity.Magnitude<.02,tostring(ramp.AssemblyAngularVelocity))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn moving_cylinders_hit_wedge_sides_and_caps() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,class in {"WedgePart","CornerWedgePart","WedgePart","CornerWedgePart"} do
                local drum=Instance.new("Part",workspace)
                drum.Shape=Enum.PartType.Cylinder
                drum.Size=Vector3.one*2
                local ramp=Instance.new(class,workspace)
                ramp.Size=Vector3.one*16
                ramp.CFrame=CFrame.new(0,i*50,0)*CFrame.Angles(0,.4,0)
                local n=ramp.CFrame:VectorToWorldSpace((if i%2==1 then Vector3.new(0,1,-1) else Vector3.new(-1,1,0)).Unit)
                local center=ramp.AssemblyCenterOfMass
                local face=center-n*(center-ramp.Position):Dot(n)
                drum.CFrame=CFrame.lookAt(face+n*6,face)
                if i>2 then drum.CFrame*=CFrame.Angles(0,math.pi/2,0) end
                local props=PhysicalProperties.new(1,0,1)
                ramp.CustomPhysicalProperties,drum.CustomPhysicalProperties=props,props
                ramp.AssemblyLinearVelocity,drum.AssemblyLinearVelocity=60*n,-600*n
                workspace:StepPhysics(1/60,{drum,ramp})
                local relative=drum.AssemblyLinearVelocity-ramp.AssemblyLinearVelocity
                assert((relative-660*n).Magnitude<.05,i..": "..tostring(relative))
                assert(math.abs((drum.Position-ramp.Position):Dot(n)-7)<.01)
                assert(drum.AssemblyAngularVelocity.Magnitude<.02,tostring(drum.AssemblyAngularVelocity))
                assert(ramp.AssemblyAngularVelocity.Magnitude<.02)
            end
        "#).exec().unwrap();
    }

    #[test]
    fn boxes_and_wedges_hit_moving_slopes_instead_of_crossing() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,class in {"WedgePart","CornerWedgePart","CornerWedgePart"} do
                local ramp=Instance.new(class,workspace)
                -- The last case overhangs the edge of the triangular face.
                ramp.Size=Vector3.one*(if i==3 then 8 else 16)
                ramp.CFrame=CFrame.new(0,i*50,0)*CFrame.Angles(0,.4,0)
                local n=ramp.CFrame:VectorToWorldSpace((if i==1 then Vector3.new(0,1,-1) else Vector3.new(-1,1,0)).Unit)
                local center=ramp.AssemblyCenterOfMass
                local face=center-n*(center-ramp.Position):Dot(n)
                local block=Instance.new("Part",workspace)
                block.Size=Vector3.one*2
                block.CFrame=CFrame.lookAt(face+n*6,face)
                local props=PhysicalProperties.new(1,0,1)
                ramp.CustomPhysicalProperties,block.CustomPhysicalProperties=props,props
                ramp.AssemblyLinearVelocity,block.AssemblyLinearVelocity=60*n,-600*n
                workspace:StepPhysics(1/60,{ramp,block})
                local relative=block.AssemblyLinearVelocity-ramp.AssemblyLinearVelocity
                if i==3 then
                    assert(relative:Dot(n)>0 and block.AssemblyAngularVelocity.Magnitude>.02)
                    continue
                end
                assert((relative-660*n).Magnitude<.05,tostring(relative))
                assert(math.abs((block.Position-ramp.Position):Dot(n)-7)<.01)
                assert(block.AssemblyAngularVelocity.Magnitude<.02,tostring(block.AssemblyAngularVelocity))
                assert(ramp.AssemblyAngularVelocity.Magnitude<.02)
            end
        "#).exec().unwrap();
    }

    #[test]
    fn moving_wedge_faces_exchange_momentum_and_leave_upper_gap_open() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function ramp(pos)
                local p=Instance.new("WedgePart",workspace)
                p.Size=Vector3.one*6
                p.CFrame=CFrame.new(pos)
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                return p
            end
            local n=Vector3.new(0,1,-1).Unit
            local origin=Vector3.yAxis*40
            local a,b=ramp(origin-5*n),ramp(origin+5*n)
            b.CFrame=b.CFrame*CFrame.Angles(math.pi,0,0)
            a.AssemblyLinearVelocity,b.AssemblyLinearVelocity=n*480,-n*480
            local c=ramp(80*Vector3.yAxis)
            local p=Instance.new("Part",workspace)
            p.Size=Vector3.one
            p.CFrame=CFrame.new(-5,82,-2)
            p.AssemblyLinearVelocity=Vector3.xAxis*600
            workspace:StepPhysics(1/60)
            assert((a.AssemblyLinearVelocity+480*n).Magnitude<.05,tostring(a.AssemblyLinearVelocity))
            assert((b.AssemblyLinearVelocity-480*n).Magnitude<.05)
            assert(math.abs(p.Position.X-5)<.001 and c.AssemblyLinearVelocity.Magnitude==0)
        "#).exec().unwrap();
    }

    #[test]
    fn wedge_empty_half_does_not_block_ball_and_edge_reflects_diagonally() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local wedge=Instance.new("WedgePart",workspace)
            wedge.Size=Vector3.one*6
            wedge.CFrame=CFrame.new(0,30,0)
            local p=Instance.new("Part",workspace)
            p.Shape=Enum.PartType.Ball
            p.Size=Vector3.one*2
            p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
            p.CFrame=CFrame.new(-5,32,-2)
            p.AssemblyLinearVelocity=Vector3.xAxis*600
            workspace:StepPhysics(1/60)
            assert(math.abs(p.Position.X-5)<.001 and wedge.AssemblyLinearVelocity.Magnitude==0)
            wedge.Anchored=true
            local edge=wedge.Position+Vector3.new(0,3,3)
            local n=Vector3.new(0,1,1).Unit
            p.CFrame=CFrame.new(edge+4*n)
            p.AssemblyLinearVelocity=-360*n
            workspace:StepPhysics(1/60)
            assert((p.AssemblyLinearVelocity-360*n).Magnitude<.01,tostring(p.AssemblyLinearVelocity))
            assert((p.Position-edge-4*n).Magnitude<.002)
        "#).exec().unwrap();
    }

    #[test]
    fn fast_balls_hit_moving_wedge_slopes_at_the_center_of_mass() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local props=PhysicalProperties.new(1,0,1)
            for i,class in {"WedgePart","CornerWedgePart"} do
                local wedge=Instance.new(class,workspace)
                wedge.Size=Vector3.one*6
                wedge.CustomPhysicalProperties=props
                wedge.CFrame=CFrame.new(0,40*i,0)*CFrame.Angles(0,.6,0)
                local localN=if i==1 then Vector3.new(0,1,-1) else Vector3.new(-1,1,0)
                local n=wedge.CFrame:VectorToWorldSpace(localN.Unit)
                local center=wedge.AssemblyCenterOfMass
                local plane=center-n*(center-wedge.Position):Dot(n)
                local ball=Instance.new("Part",workspace)
                ball.Shape=Enum.PartType.Ball
                ball.Size=Vector3.one*2
                ball.CustomPhysicalProperties=props
                ball.CFrame=CFrame.new(plane+5*n)
                ball.AssemblyLinearVelocity=-n*600
                wedge.AssemblyLinearVelocity=n*60
                workspace:StepPhysics(1/60,{ball,wedge})
                local relative=ball.AssemblyLinearVelocity-wedge.AssemblyLinearVelocity
                assert((relative-660*n).Magnitude<.05,tostring(relative))
                assert(wedge.AssemblyAngularVelocity.Magnitude<.01,tostring(wedge.AssemblyAngularVelocity))
                assert(math.abs((ball.Position-wedge.Position):Dot(n)-8)<.005)
            end
        "#).exec().unwrap();
    }

    #[test]
    fn moving_drums_hit_box_corners_and_crossed_drums_in_flight() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function make(pos,shape,v)
                local p=Instance.new("Part",workspace)
                p.Shape=shape
                p.Size=Vector3.new(4,2,2)
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                p.CFrame=CFrame.new(pos)
                p.AssemblyLinearVelocity=v
                return p
            end
            local drum,box=Enum.PartType.Cylinder,Enum.PartType.Block
            local n=Vector3.new(0,1,1).Unit
            local origin=Vector3.yAxis*40
            local a=make(origin-4*n,drum,n*480)
            local b=make(origin+4*n,box,-n*480)
            local c=make(Vector3.new(0,80,-4),drum,Vector3.zAxis*480)
            local d=make(Vector3.new(0,80,4),drum,-Vector3.zAxis*480)
            d.CFrame=d.CFrame*CFrame.Angles(0,0,math.pi/2)
            workspace:StepPhysics(1/60)
            assert(math.abs((b.AssemblyLinearVelocity-a.AssemblyLinearVelocity):Dot(n)-960)<.02,tostring(a.AssemblyLinearVelocity))
            assert(a.AssemblyAngularVelocity.Magnitude<.01 and b.AssemblyAngularVelocity.Magnitude<.01)
            assert(math.abs(c.Position.Z+6)<.002 and math.abs(d.Position.Z-6)<.002,tostring(c.Position))
            assert(math.abs(c.AssemblyLinearVelocity.Z+480)<.02)
        "#).exec().unwrap();
    }

    #[test]
    fn parallel_anchored_drum_rebounds_only_on_approach() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function make(pos)
                local p=Instance.new("Part",workspace)
                p.Shape=Enum.PartType.Cylinder
                p.Size=Vector3.new(4,2,2)
                p.Position=pos
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                return p
            end
            for i,offset in {Vector3.new(0,0,-6),Vector3.new(0,2,-6),Vector3.new(0,0,1.99)} do
                local origin=Vector3.yAxis*i*50
                local target=make(origin)
                target.Anchored=true
                local a=make(origin+offset)
                a.AssemblyLinearVelocity=Vector3.zAxis*480
                workspace:StepPhysics(1/60,{a})
                local expected=if i==1 then -480 else 480
                assert(math.abs(a.AssemblyLinearVelocity.Z-expected)<.01,tostring(a.AssemblyLinearVelocity))
                assert(a.AssemblyAngularVelocity.Magnitude<.01)
            end
        "#).exec().unwrap();
    }

    #[test]
    fn unequal_cylinder_caps_apply_impulse_at_lens_centroid() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function drum(pos,r)
                local p=Instance.new("Part",workspace)
                p.Shape=Enum.PartType.Cylinder
                p.Size=Vector3.new(4,2*r,2*r)
                p.Position=pos
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                return p
            end
            for i,fixed in {false,true} do
                local origin=Vector3.yAxis*i*40
                local a=drum(origin-Vector3.xAxis*9,1)
                local b=drum(origin+Vector3.yAxis*2,2)
                b.Anchored=fixed
                a.AssemblyLinearVelocity=Vector3.xAxis*320
                workspace:StepPhysics(1/60,{a,b})
                -- Centroid from integrating the overlap of radii 1 and 2,
                -- centers two studs apart. The interval midpoint is 0.5.
                local arm=a.AssemblyAngularVelocity.Z*(19/12)/(320-a.AssemblyLinearVelocity.X)
                assert(math.abs(arm-.46613876)<.001,i..": "..tostring(arm))
                if not fixed then
                    local other=b.AssemblyAngularVelocity.Z*(28/12)/b.AssemblyLinearVelocity.X
                    assert(math.abs(arm+other-2)<.001,tostring(other))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn cylinder_rolls_on_its_side_and_rebounds_radially() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            local function drum(pos)
                local p=Instance.new("Part",workspace)
                p.Shape=Enum.PartType.Cylinder
                p.Size=Vector3.new(4,2,2)
                p.CFrame=CFrame.new(pos)
                p.CustomPhysicalProperties=PhysicalProperties.new(1,1,0)
                return p
            end
            local p=drum(Vector3.yAxis)
            p.AssemblyLinearVelocity=Vector3.zAxis*9
            for i=1,8 do workspace:StepPhysics(1/120) end
            assert(math.abs(p.AssemblyAngularVelocity.X-6)<.01,tostring(p.AssemblyAngularVelocity))
            assert(p:GetVelocityAtPosition(p.Position-Vector3.yAxis).Magnitude<.001)
            assert(math.abs(p.AssemblyLinearVelocity.Z-6)<.01)
            assert(math.abs(p.Position.Y-1)<.001)
            workspace.Gravity=0
            local n=Vector3.new(0,.6,.8)
            local center=Vector3.yAxis*30
            local a,b=drum(center-4*n),drum(center+4*n)
            local props=PhysicalProperties.new(1,0,1)
            a.CustomPhysicalProperties,b.CustomPhysicalProperties=props,props
            a.AssemblyLinearVelocity,b.AssemblyLinearVelocity=n*480,-n*480
            workspace:StepPhysics(1/60,{a,b})
            assert((a.Position-center+n*6).Magnitude<.002,tostring(a.Position))
            assert((b.AssemblyLinearVelocity-n*480).Magnitude<.01)
        "#).exec().unwrap();
    }

    #[test]
    fn fast_ball_rebounds_on_cylinder_cap_side_and_rim() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local drum=Instance.new("Part",workspace)
            drum.Shape=Enum.PartType.Cylinder
            drum.Size=Vector3.new(4,2,2)
            drum.Anchored=true
            drum.CFrame=CFrame.new(0,30,0)*CFrame.Angles(.2,.4,.7)
            local p=Instance.new("Part",workspace)
            p.Shape=Enum.PartType.Ball
            p.Size=Vector3.one*2
            p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
            local axis=drum.CFrame.RightVector
            local radial=drum.CFrame.UpVector
            for _,case in {{axis*2,axis},{radial,radial},{axis*2+radial,(axis+radial).Unit}} do
                local origin,n=drum.Position+case[1],case[2]
                p.CFrame=CFrame.new(origin+n*4)
                p.AssemblyLinearVelocity=-n*360
                workspace:StepPhysics(1/60,{p})
                assert((p.AssemblyLinearVelocity-n*360).Magnitude<.02,tostring(p.AssemblyLinearVelocity))
                assert((p.Position-origin-n*4).Magnitude<.002,tostring(p.Position))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn fast_box_reflects_on_an_inclined_face_without_spurious_spin() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local ramp=Instance.new("Part",workspace)
            ramp.Anchored=true
            ramp.Size=Vector3.new(30,2,10)
            ramp.CFrame=CFrame.new(0,30,0)*CFrame.Angles(0,0,math.rad(45))
            local n=ramp.CFrame.UpVector
            local p=Instance.new("Part",workspace)
            p.Size=Vector3.one*2
            p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
            local hit=ramp.Position+n*2
            p.CFrame=ramp.CFrame+n*2+Vector3.yAxis*3
            p.AssemblyLinearVelocity=-Vector3.yAxis*360
            workspace:StepPhysics(1/60)
            assert((p.Position-hit+3*Vector3.xAxis).Magnitude<.002,tostring(p.Position))
            assert((p.AssemblyLinearVelocity+360*Vector3.xAxis).Magnitude<.01)
            assert(p.AssemblyAngularVelocity.Magnitude<.01)
        "#).exec().unwrap();
    }

    #[test]
    fn box_uses_remaining_time_after_fixed_impact_and_transfers_rebound() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function box(x,y,rot)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                p.CFrame=CFrame.new(Vector3.yAxis*y+rot.RightVector*x)*rot
                return p
            end
            for i,rot in {CFrame.identity,CFrame.Angles(0,.52,0)} do
                local target=box(-4,i*30,rot)
                local wall=box(4,i*30,rot)
                wall.Size=Vector3.new(2,10,10)
                wall.Anchored=true
                local mover=box(0,i*30,rot)
                local n=rot.RightVector
                mover.AssemblyLinearVelocity=n*600
                workspace:StepPhysics(1/60,{mover,target})
                assert(math.abs(mover.Position:Dot(n)+2)<.002,tostring(mover.Position))
                assert(math.abs(target.Position:Dot(n)+8)<.002,tostring(target.Position))
                assert((target.AssemblyLinearVelocity+n*600).Magnitude<.01)
            end
        "#).exec().unwrap();
    }

    #[test]
    fn fast_boxes_exchange_velocity_in_flight_and_hit_moving_balls() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local rot=CFrame.Angles(0,.57,0)
            local n=rot.RightVector
            local function body(x,y,speed,ball)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                if ball then p.Shape=Enum.PartType.Ball end
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                p.CFrame=CFrame.new(Vector3.yAxis*y+n*x)*rot
                p.AssemblyLinearVelocity=n*speed
                return p
            end
            local a,b=body(-4,20,480),body(4,20,-480)
            local c,d=body(-4,40,480,true),body(4,40,-480)
            local e,f=body(-4,60,480),body(4,62.1,-480)
            local g,h=body(-4,80,480),body(4,80,-480,true)
            local j,k=body(-4,100,480),body(4,100,-480)
            k.CFrame=k.CFrame*CFrame.Angles(.38,0,0)
            workspace:StepPhysics(1/60)
            assert(math.abs(a.Position:Dot(n)+6)<.002,tostring(a.Position))
            assert((b.AssemblyLinearVelocity-n*480).Magnitude<.01)
            assert((a.AssemblyLinearVelocity+n*480).Magnitude<.01)
            assert(c.AssemblyLinearVelocity:Dot(n)<0 and d.AssemblyLinearVelocity:Dot(n)>0)
            assert(g.AssemblyLinearVelocity:Dot(n)<0 and h.AssemblyLinearVelocity:Dot(n)>0)
            assert((j.AssemblyLinearVelocity+n*480).Magnitude<.01,tostring(j.AssemblyLinearVelocity))
            assert((k.AssemblyLinearVelocity-n*480).Magnitude<.01)
            assert(math.abs(e.Position:Dot(n)-4)<.002 and math.abs(f.Position:Dot(n)+4)<.002)
        "#).exec().unwrap();
    }

    #[test]
    fn crossed_box_edges_resolve_without_face_axis_drift() {
        let (lua,_world,sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function beam(cf)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.new(12,1,1)
                p.CFrame=cf
                return p
            end
            local origin=CFrame.new(0,30,0)
            local a=beam(origin*CFrame.Angles(.4,0,0))
            local b=beam((origin+Vector3.yAxis*1.2)*CFrame.Angles(0,math.pi/2,0)*CFrame.Angles(.4,0,0))
            a:BindToCollisionSummaries(function(rows) edge=rows[1] end)
            workspace:StepPhysics(1/240)
            local distance=math.cos(.4)+math.sin(.4)
            assert((b.Position-a.Position-Vector3.yAxis*distance).Magnitude<.001,tostring(b.Position-a.Position))
        "#).exec().unwrap();
        let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(30));
        assert!(result.errors.is_empty());
        lua.load("assert(edge.Area==0 and (edge.Normal+Vector3.yAxis).Magnitude<.001)").exec().unwrap();
    }

    #[test]
    fn rotating_box_contacts_follow_face_normal_area_and_offset() {
        let (lua,_world,sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local rot=CFrame.Angles(0,.63,0)
            n=rot.RightVector
            local function block(pos)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.new(2,4,6)
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                p.CFrame=CFrame.new(pos)*rot
                return p
            end
            local origin=Vector3.new(0,20,0)
            local a,b=block(origin),block(origin+n*2.02)
            a.AssemblyLinearVelocity=n*12
            a:BindToCollisionSummaries(function(rows) impact=rows[1] end)
            local c,d=block(origin*2),block(origin*2+n*2.02+Vector3.yAxis*2)
            c.AssemblyLinearVelocity=n*12
            local e,f=block(origin*3),block(origin*3+n*2.2)
            workspace:StepPhysics(1/240)
            -- Of .05 studs of travel, .02 close the gap and .03 follow the bounce.
            assert((b.Position-a.Position-2.03*n).Magnitude<.001,tostring(b.Position-a.Position))
            assert((a.Position-origin-.02*n).Magnitude<.001)
            assert(a.AssemblyLinearVelocity.Magnitude<.001 and (b.AssemblyLinearVelocity-12*n).Magnitude<.001)
            assert(a.AssemblyAngularVelocity.Magnitude<.001 and b.AssemblyAngularVelocity.Magnitude<.001)
            assert(c.AssemblyAngularVelocity.Magnitude>.1 and d.AssemblyAngularVelocity.Magnitude>.1)
            assert((c.AssemblyLinearVelocity+d.AssemblyLinearVelocity-12*n).Magnitude<.001)
            assert((f.Position-e.Position-2.2*n).Magnitude<.001)
        "#).exec().unwrap();
        let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(30));
        assert!(result.errors.is_empty());
        lua.load("assert((impact.Normal+n).Magnitude<.001 and math.abs(impact.Area-24)<.001)").exec().unwrap();
    }

    #[test]
    fn diagonal_ball_collisions_exchange_normal_momentum_and_generate_spin_from_slip() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function ball(pos, friction)
                local p=Instance.new("Part")
                p.Shape=Enum.PartType.Ball
                p.Size=Vector3.one*2
                p.CustomPhysicalProperties=PhysicalProperties.new(1,friction,1)
                p.CFrame=CFrame.new(pos)
                p.Parent=workspace
                return p
            end
            local origin=Vector3.new(0,20,0)
            local n=Vector3.new(.6,0,.8)
            local a,b=ball(origin,0),ball(origin+n*1.95,0)
            a.AssemblyLinearVelocity=n*12
            local c,d=ball(origin*2,1),ball(origin*2+Vector3.xAxis*1.95,1)
            c.AssemblyLinearVelocity=Vector3.new(10,0,4)
            workspace:StepPhysics(1/240)
            -- Split the initial .05 overlap equally, then advance the struck ball.
            assert((a.Position-origin+.025*n).Magnitude<.001)
            assert((b.Position-a.Position-2.05*n).Magnitude<.001)
            assert(a.AssemblyLinearVelocity.Magnitude<.001)
            assert((b.AssemblyLinearVelocity-n*12).Magnitude<.001)
            assert(c.AssemblyAngularVelocity.Y>0 and d.AssemblyAngularVelocity.Y>0)
            assert((c.AssemblyLinearVelocity+d.AssemblyLinearVelocity-Vector3.new(10,0,4)).Magnitude<.001)
        "#).exec().unwrap();
    }

    #[test]
    fn ball_uses_rotated_box_face_in_either_order() {
        for reverse in [true,false] {
            let (lua,_world,_sched)=setup_world(vec![]);
            lua.globals().set("reverse",reverse).unwrap();
            lua.load(r#"
                workspace.Gravity=0
                local a,b=Instance.new("Part",workspace),Instance.new("Part",workspace)
                if reverse then a,b=b,a end
                a.Shape=Enum.PartType.Ball
                a.Size=Vector3.one*2
                b.Size=Vector3.new(2,4,6)
                b.CFrame=CFrame.new(0,20,0)*CFrame.Angles(0,.6,0)
                local n=b.CFrame.RightVector
                a.CFrame=CFrame.new(b.Position+n*1.8)
                a.AssemblyLinearVelocity=-n*10
                workspace:StepPhysics(1/240)
                assert((a.Position-b.Position-2*n).Magnitude<.001)
                assert(b.AssemblyLinearVelocity:Dot(n)<0)
                assert(b.AssemblyLinearVelocity:Cross(n).Magnitude<.001)
            "#).exec().unwrap();
        }
    }

    #[test]
    fn dynamic_spheres_with_intersecting_aabbs_do_not_touch_outside_their_radii() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            local a=Instance.new("Part",workspace)
            a.Shape=Enum.PartType.Ball;a.Size=Vector3.new(2,2,2);a.CFrame=CFrame.new(0,20,0)
            local b=a:Clone();b.CFrame=CFrame.new(1.7,20,1.7);b.Parent=workspace
            workspace:StepPhysics(.01)
            assert(#a:GetTouchingParts()==0 and a.Position.X==0 and a.Position.Z==0)
            b.CFrame=CFrame.new(1.6,a.Position.Y,0)
            workspace:StepPhysics(.01)
            assert(a.Position.X<-.1)
        "#).exec().unwrap();
    }

    #[test]
    fn collision_listener_wakes_its_local_body_once_without_waking_the_map() {
        let (lua, ctx, sched) = setup_world(vec![json!({
            "id":"remote","class_name":"Part","name":"Remote","parent":"ws","server_owned":true,
            "properties":{"Anchored":false,"Position":{"$vector3":[30.,10.,0.]},
                "Size":{"$vector3":[2.,2.,2.]}}
        })]);
        lua.load(r#"
            local function box(x)
                local p=Instance.new("Part")
                p.Size=Vector3.one*2
                p.CanTouch=false
                p.CFrame=CFrame.new(x,10,0)
                p.Parent=workspace
                return p
            end
            target=box(0)
            other=box(12)
            calls=0
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 3, 1./60.);
        lua.load(r#"
            assert(target.Position.Y==10)
            workspace.Remote:BindToCollisionSummaries(function()error("remote body was adopted")end)
            target:BindToCollisionSummaries(function(batch)
                local face=batch[1]
                assert(face.Part0==target and face.Part1==workspace.Baseplate and face.Area>0)
                calls+=1
            end)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 80, 1./60.);
        lua.load(r#"
            assert(calls>0 and math.abs(target.Position.Y-1)<0.001,tostring(target.Position.Y))
            assert(other.Position.Y==10 and workspace.Remote.Position.Y==10)
            after=calls
        "#).exec().unwrap();
        let state = ensure_state(&lua);
        assert!(state.borrow().active_roots.is_empty());
        let runs = state.borrow().runs;
        pump_frames(&lua, &ctx, &sched, 20, 1./60.);
        assert_eq!(state.borrow().runs, runs);
        lua.load("assert(calls==after)").exec().unwrap();
    }

    #[test]
    fn slow_box_reports_each_axis_at_its_contact_time() {
        let (lua, _ctx, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity = 0
            local v = Vector3.new
            local function block(pos,size,fixed)
                local p = Instance.new("Part",workspace)
                p.Size,p.Position,p.Anchored = size,pos,fixed
                p.CustomPhysicalProperties = PhysicalProperties.new(1,0,0)
                return p
            end
            local origin = v(0,40,0)
            xwall = block(origin+v(2.125,0,0),v(2,20,20),true)
            zwall = block(origin-v(0,0,2.0625),v(20,20,2),true)
            local box = block(origin,v(2,2,2),false)
            box:BindToCollisionSummaries(function(rows) reports=rows end)
            box.AssemblyLinearVelocity = v(12,0,-12)
            workspace:StepPhysics(1/60,{box})
            local second = block(origin+v(0,4,0),v(2,2,2),false)
            second:BindToCollisionSummaries(function(rows) straight=rows end)
            second.AssemblyLinearVelocity = v(12,0,0)
            workspace:StepPhysics(1/60,{second})
        "#).exec().unwrap();
        let poll = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(30));
        assert!(poll.errors.is_empty(), "{:?}", poll.errors);
        lua.load(r#"
            assert(#reports==2,#reports)
            assert(math.abs(reports[1].Time-1/192)<1e-7,reports[1].Time)
            assert(math.abs(reports[2].Time-1/96)<1e-7,reports[2].Time)
            assert(reports[1].Part1==zwall and reports[2].Part1==xwall)
            assert(math.abs(reports[1].Point.X-.0625)<1e-5,tostring(reports[1].Point))
            assert(reports[1].RelativeVelocity==Vector3.new(-12,0,12))
            assert(reports[2].RelativeVelocity==Vector3.new(-12,0,0))
            assert(#straight==1 and math.abs(straight[1].Time-1/60-1/96)<1e-7)
        "#).exec().unwrap();
    }

    #[test]
    fn collision_summary_clock_tracks_wall_then_dynamic_rebound() {
        let (lua, _ctx, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity = 0
            local function ball(x)
                local p = Instance.new("Part",workspace)
                p.Size = Vector3.one
                p.Shape = Enum.PartType.Ball
                p.Position = Vector3.new(x,40,0)
                p.CustomPhysicalProperties = PhysicalProperties.new(1,0,1)
                return p
            end
            wall = ball(2)
            wall.Anchored = true
            wall.Shape = Enum.PartType.Block
            local p = ball(0)
            target = ball(-3)
            p.AssemblyLinearVelocity = Vector3.xAxis*360
            target.AssemblyLinearVelocity = Vector3.xAxis*60
            p:BindToCollisionSummaries(function(rows) trail=rows end)
            workspace:StepPhysics(1/60,{p,target})
        "#).exec().unwrap();
        let poll = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(30));
        assert!(poll.errors.is_empty(), "{:?}", poll.errors);
        lua.load(r#"
            assert(#trail==2,#trail)
            assert(trail[1].Part1==wall and trail[2].Part1==target)
            assert(math.abs(trail[1].Time-1/360)<1e-7,trail[1].Time)
            assert(math.abs(trail[2].Time-4/420)<1e-7,trail[2].Time)
        "#).exec().unwrap();
    }

    #[test]
    fn collision_summaries_keep_repeated_impacts_in_flight_order() {
        let (lua, _ctx, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity = 0
            local function part(x,y)
                local p = Instance.new("Part",workspace)
                p.Size = Vector3.one
                p.Position = Vector3.new(x,y,0)
                p.CustomPhysicalProperties = PhysicalProperties.new(1,0,1)
                return p
            end
            for _,x in {-1.5,1.5} do
                local wall = part(x,40)
                wall.Anchored = true
                wall.Size = Vector3.new(1,20,10)
                if x>0 then wall:BindToCollisionSummaries(function(rows) hits=rows end) end
            end
            local ball = part(0,40)
            ball.Shape = Enum.PartType.Ball
            ball.AssemblyLinearVelocity = Vector3.xAxis*240
            ball:BindToCollisionSummaries(function(rows) trail=rows end)
            workspace:StepPhysics(1/60,{ball})
        "#).exec().unwrap();
        let poll = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(30));
        assert!(poll.errors.is_empty(), "{:?}", poll.errors);
        lua.load(r#"
            assert(#trail==4 and #hits==2, #trail.."/"..#hits)
            for i,row in trail do
                assert(math.abs(row.Time-(i-.5)/240)<1e-7,tostring(row.Time))
                if i%2==1 then assert(row.Time==hits[(i+1)/2].Time) end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn swept_ball_reports_relative_velocity_at_impact_not_launch() {
        let (lua, _world, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity = 0
            local v = Vector3.new
            local belt = Instance.new("Part",workspace)
            belt.Anchored = true
            belt.Size = v(40,2,40)
            belt.Position = v(0,10,0)
            belt.AssemblyLinearVelocity = v(3,0,0)
            local ball = Instance.new("Part",workspace)
            ball.Shape = Enum.PartType.Ball
            ball.Size = v(2,2,2)
            ball.Position = v(0,16,0)
            ball.CustomPhysicalProperties = PhysicalProperties.new(1,0,1)
            ball.AssemblyLinearVelocity = v(0,-300,0)
            ball.AssemblyAngularVelocity = v(0,0,2)
            ball:BindToCollisionSummaries(function(rows) impact = rows[1] end)
            belt:BindToCollisionSummaries(function(rows) reaction = rows[1] end)
            workspace:StepPhysics(1/60,{ball})
        "#).exec().unwrap();
        let result = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(30));
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        lua.load(r#"
            assert((impact.Point-Vector3.new(0,11,0)).Magnitude<.001)
            local relative = impact.RelativeVelocity
            assert((relative-Vector3.new(1,300,0)).Magnitude<.001,tostring(relative))
            assert(reaction.RelativeVelocity == -relative)
        "#).exec().unwrap();
    }

    #[test]
    fn collision_summaries_batch_reciprocal_contacts_ignore_sensors_and_disconnect() {
        let (lua,_world,sched)=setup_world(vec![]);
        lua.load(r#"
            local p=Instance.new("Part")
            assert(not pcall(function()p:BindToCollisionSummaries(function()end)end))
            p.Size=Vector3.new(2,2,2);p.CFrame=CFrame.new(0,1,0);p.CanTouch=false
            p.Parent=workspace
            assert(not pcall(function()p:BindToCollisionSummaries(nil)end))
            local ghost=Instance.new("Part",workspace)
            ghost.CanCollide=false;ghost.Anchored=true;ghost.CFrame=p.CFrame
            x=p; calls={}; local function add(a) table.insert(calls,a) end
            c=p:BindToCollisionSummaries(add)
            d=workspace.Baseplate:BindToCollisionSummaries(add)
            ghost:BindToCollisionSummaries(function()error("sensor produced collision")end)
            workspace:StepPhysics(1/30)
            assert(#calls==0)
        "#).exec().unwrap();
        let poll=||{
            let r=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(30));
            assert!(r.errors.is_empty(),"{:?}",r.errors);
        };
        poll();
        lua.load(r#"
            assert(#calls==2, #calls)
            local a,b=calls[1],calls[2]; if a[1].Part0~=x then a,b=b,a end
            assert(#a==2 and #b==2 and a[1].Time<a[2].Time)
            assert(a[1].Part1==workspace.Baseplate and b[1].Part1==x)
            assert(a[1].Normal==-b[1].Normal and math.abs(a[1].Normal.Y)==1)
            assert(a[1].RelativeVelocity==-b[1].RelativeVelocity and a[1].RelativeVelocity.Y>0)
            assert(a[1].Area==4 and a[1].Point==Vector3.zero)
            workspace:StepPhysics(0.01)
            c:Disconnect();d:Disconnect()
            assert(not c.Connected and not d.Connected)
        "#).exec().unwrap();
        poll();
        lua.load("assert(#calls==2)").exec().unwrap();
    }

    #[test]
    fn manual_and_automatic_steps_share_contacts_across_world_models() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            local preview = Instance.new("WorldModel", workspace)
            local function pair(parent, x)
                local sensor = Instance.new("Part", parent)
                sensor.Anchored = true
                sensor.CanCollide = false
                sensor.Size = Vector3.new(8,8,8)
                sensor.CFrame = CFrame.new(x,10,0)
                local probe = Instance.new("Part", parent)
                probe.Size = Vector3.new(1,1,1)
                probe.CFrame = sensor.CFrame
                local events = {}
                sensor.Touched:Connect(function(p) if p == probe then table.insert(events,"start") end end)
                sensor.TouchEnded:Connect(function(p) if p == probe then table.insert(events,"end") end end)
                return events
            end
            outside = pair(workspace, 10)
            inside = pair(preview, 40)
            workspace:StepPhysics(0.01)
            preview:StepPhysics(0.01)
            workspace:StepPhysics(0.01)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 0.01);
        lua.load(r#"
            assert(table.concat(outside, ",") == "start", "workspace: "..table.concat(outside,","))
            assert(table.concat(inside, ",") == "start", "preview: "..table.concat(inside,","))
        "#).exec().unwrap();
    }

    #[test]
    fn terrain_contacts_are_one_pair_across_cells_and_end_on_clear() {
        for snapshot in [false,true] {
            let nodes=if snapshot {vec![json!({
                "id":"sheet","class_name":"Terrain","name":"Terrain","parent":"ws","server_owned":true,
                "properties":{"CanCollide":true,"CanTouch":true,"CollisionGeometry":{
                    "kind":"voxel_grid","origin":[-4,16,-4],"cell_size":[4,4,8],
                    "dimensions":[2,1,1],"occupancy":[true,true],"materials":[896,1536]
                }}
            })]} else {vec![]};
            let (lua,ctx,sched)=setup_world(nodes);
            lua.globals().set("snapshot",snapshot).unwrap();
            lua.load(r#"
                local t,v=workspace.Terrain,Vector3.new
                if not snapshot then t:FillBlock(CFrame.new(0,18,0),v(8,4,8),Enum.Material.Rock) end
                local p=Instance.new("Part",workspace)
                p.Size=v(2,2,2)
                p.Position=v(0,21,0)
                seen={}
                p.Touched:Connect(function(other) if other==t then table.insert(seen,"begin") end end)
                p.TouchEnded:Connect(function(other) if other==t then table.insert(seen,"end") end end)
                workspace:StepPhysics(.05,{p})
                assert(#p:GetTouchingParts()==1 and p:GetTouchingParts()[1]==t,"missing terrain")
                assert(t:GetTouchingParts()[1]==p,"missing reverse pair")
                local other=Instance.new("Part",workspace)
                other.Position=v(40,35,0)
                workspace:StepPhysics(.05,{other})
                assert(p:GetTouchingParts()[1]==t,"unrelated step dropped contact")
                workspace:StepPhysics(.05,{p})
                p.Position=v(2,21,0)
                workspace:StepPhysics(.05,{p})
                t:Clear()
                workspace:StepPhysics(.05,{other})
                assert(#p:GetTouchingParts()==0,"passive terrain contact survived clear")
                workspace:StepPhysics(.05,{p})
                assert(#p:GetTouchingParts()==0,"stale terrain")
            "#).exec().unwrap();
            pump_frames(&lua,&ctx,&sched,1,1./60.);
            lua.load("assert(table.concat(seen,',')=='begin,end',table.concat(seen,','))").exec().unwrap();
        }
    }

    #[test]
    fn sensor_rotating_terrain_visits_follow_the_arc_across_cells() {
        for (x,y,expected) in [(14,26,"+-"),(6,30,"+-+-"),(26,30,"+-")] {
            let (lua,_ctx,sched)=setup_world(vec![]);
            lua.globals().set("x",x).unwrap();
            lua.globals().set("y",y).unwrap();
            lua.load(r#"
                workspace.Gravity=0
                local t=workspace.Terrain
                t:FillBlock(CFrame.new(14,22,2),Vector3.one*4,Enum.Material.Rock)
                t:FillBlock(CFrame.new(x,y,2),Vector3.one*4,Enum.Material.Rock)
                local beam=Instance.new("Part",workspace)
                beam.CanCollide=false
                beam.Size=Vector3.new(36,.5,.5)
                beam.Position=Vector3.new(2,18,2)
                beam.AssemblyAngularVelocity=Vector3.zAxis*(math.pi/2/.004)
                seen=""
                beam.Touched:Connect(function(o) if o==t then seen..="+" end end)
                beam.TouchEnded:Connect(function(o) if o==t then seen..="-" end end)
                workspace:StepPhysics(.004,{beam})
                assert(not table.find(beam:GetTouchingParts(),t),"beam should clear terrain")
            "#).exec().unwrap();
            let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
            assert!(result.errors.is_empty());
            assert_eq!(lua.globals().get::<String>("seen").unwrap(),expected,"cell={x},{y}");
        }
    }

    #[test]
    fn sensor_terrain_visits_merge_adjacent_cells_but_not_gaps() {
        for (offset,width,expected,dt) in [0.004,0.008,0.016].into_iter().flat_map(|dt|
            [(4,1,"+-",dt),(8,1,"+-+-",dt),(8,5,"+-",dt)]) {
            let (lua,_ctx,sched)=setup_world(vec![]);
            lua.globals().set("dt",dt).unwrap();
            lua.globals().set("offset",offset).unwrap();
            lua.globals().set("width",width).unwrap();
            lua.load(r#"
                workspace.Gravity=0
                local t=workspace.Terrain
                for _,x in {2,2+offset} do
                    t:FillBlock(CFrame.new(x,18,2),Vector3.one*4,Enum.Material.Rock)
                end
                local p=Instance.new("Part",workspace)
                p.CanCollide=false
                p.Size=Vector3.new(width,1,1)
                p.Position=Vector3.new(-4,18,2)
                p.AssemblyLinearVelocity=Vector3.xAxis*(20/dt)
                seen=""
                p.Touched:Connect(function(o) if o==t then seen..="+" end end)
                p.TouchEnded:Connect(function(o) if o==t then seen..="-" end end)
                workspace:StepPhysics(dt,{p})
                assert(#p:GetTouchingParts()==0)
            "#).exec().unwrap();
            let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
            assert!(result.errors.is_empty());
            assert_eq!(lua.globals().get::<String>("seen").unwrap(),expected,"offset={offset} width={width} dt={dt}");
        }
    }

    #[test]
    fn sensor_resting_mesh_terrain_gap_ends_touch() {
        for snapshot in [false,true] {
            let mut nodes=vec![json!({
                "id":"gate","class_name":"UnionOperation","name":"Gate","parent":"ws",
                "properties":{"Anchored":false,"CanCollide":false,"CanTouch":true,
                    "Size":{"$vector3":[24,2,4]},
                    "CFrame":{"$cframe":{"position":[-6,18,2],"rotation":[1,0,0,0,1,0,0,0,1]}},
                    "PhysicalConfigData":{"$bytes_hex":crate::physical_config::tests::platform_hex(1)}}
            })];
            if snapshot {
                nodes.push(json!({
                    "id":"sheet","class_name":"Terrain","name":"Terrain","parent":"ws","server_owned":true,
                    "properties":{"CanCollide":false,"CanTouch":true,"CollisionGeometry":{
                        "kind":"voxel_grid","origin":[0,16,0],"cell_size":[4,4,4],
                        "dimensions":[1,1,1],"occupancy":[true],"materials":[896]
                    }}
                }));
            }
            let (lua,_ctx,sched)=setup_world(nodes);
            lua.globals().set("snapshot",snapshot).unwrap();
            lua.load(r#"
                workspace.Gravity=0
                local t,p=workspace.Terrain,workspace.Gate
                if not snapshot then
                    t:FillBlock(CFrame.new(2,18,2),Vector3.one*4,Enum.Material.Rock)
                end
                seen=""
                p.Touched:Connect(function(o) if o==t then seen..="+" end end)
                p.TouchEnded:Connect(function(o) if o==t then seen..="-" end end)
                workspace:StepPhysics(.01,{p})
                assert(p:GetTouchingParts()[1]==t,"missing terrain")
                local other=Instance.new("Part",workspace)
                other.Position=Vector3.one*50
                other.AssemblyLinearVelocity=Vector3.xAxis
                workspace:StepPhysics(.01,{other})
                assert(p:GetTouchingParts()[1]==t,"lost resting terrain")
                p.Position=Vector3.new(2,18,2)
                workspace:StepPhysics(.01,{other})
                assert(#p:GetTouchingParts()==0,"terrain inside gap")
            "#).exec().unwrap();
            let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
            assert!(result.errors.is_empty());
            assert_eq!(lua.globals().get::<String>("seen").unwrap(),"+-","snapshot={snapshot}");
        }
    }

    #[test]
    fn nonblocking_terrain_reports_crossings_and_resting_contacts() {
        for snapshot in [false, true] {
            let nodes = if snapshot { vec![json!({
                "id":"sheet","class_name":"Terrain","name":"Terrain","parent":"ws","server_owned":true,
                "properties":{"CanCollide":false,"CanTouch":true,"CollisionGeometry":{
                    "kind":"voxel_grid","origin":[0,16,0],"cell_size":[4,4,4],
                    "dimensions":[1,1,1],"occupancy":[true],"materials":[896]
                }}
            })] } else { vec![] };
            let (lua, ctx, sched) = setup_world(nodes);
            lua.globals().set("snapshot", snapshot).unwrap();
            lua.load(r#"
                workspace.Gravity = 0
                local t, v = workspace.Terrain, Vector3.new
                if not snapshot then
                    t:FillBlock(CFrame.new(2,18,2), v(4,4,4), Enum.Material.Rock)
                    t.CanCollide = false
                end
                local p = Instance.new("Part", workspace)
                p.Size = Vector3.one
                p.Position = v(-4,18,2)
                p.AssemblyLinearVelocity = v(160,0,0)
                seen = {}
                p.Touched:Connect(function(o) if o == t then table.insert(seen,"begin") end end)
                p.TouchEnded:Connect(function(o) if o == t then table.insert(seen,"end") end end)
                workspace:StepPhysics(.1, {p})
                assert(p.Position.X > 5 and #p:GetTouchingParts() == 0, "terrain blocked movement")
                p.AssemblyLinearVelocity = Vector3.zero
                p.Position = v(2,18,2)
                workspace:StepPhysics(.01, {p})
                assert(p:GetTouchingParts()[1] == t, "missing trigger contact")
                local other = Instance.new("Part", workspace)
                other.Position = v(50,50,50)
                workspace:StepPhysics(.01, {other})
                assert(p:GetTouchingParts()[1] == t, "lost resting contact")
                t.CanTouch = false
                workspace:StepPhysics(.01, {p})
                assert(#p:GetTouchingParts() == 0, "disabled terrain still touching")
            "#).exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 1, 1./60.);
            lua.load("assert(table.concat(seen,',')=='begin,end,begin,end',table.concat(seen,','))").exec().unwrap();
        }
    }

    #[test]
    fn moving_sensor_crosses_edited_terrain_between_steps() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            workspace.Gravity = 0
            local t, v = workspace.Terrain, Vector3.new
            t:FillBlock(CFrame.new(2,18,2), v(4,4,4), Enum.Material.Rock)
            local sensor = Instance.new("Part", workspace)
            sensor.Size = Vector3.one
            sensor.CanCollide = false
            sensor.Position = v(-4,18,2)
            sensor.AssemblyLinearVelocity = v(160,0,0)
            seen = {}
            sensor.Touched:Connect(function(p) if p == t then table.insert(seen,"begin") end end)
            sensor.TouchEnded:Connect(function(p) if p == t then table.insert(seen,"end") end end)
            workspace:StepPhysics(.1, {sensor})
            assert(sensor.Position.X > 5 and #sensor:GetTouchingParts() == 0)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 1, 1./60.);
        lua.load("assert(table.concat(seen,',')=='begin,end',table.concat(seen,','))").exec().unwrap();
    }

    #[test]
    fn terrain_contacts_respect_touch_flags_and_ignore_liquid() {
        let (lua, _, _sched) = setup_world(Vec::new());
        lua.load(r#"
            local t, v = workspace.Terrain, Vector3.new
            local center, size = CFrame.new(0,18,0), v(8,4,8)
            t:FillBlock(center, size, Enum.Material.Rock)
            local sensor = Instance.new("Part", workspace)
            sensor.CanCollide = false
            sensor.Position = v(0,18,0)
            workspace.Gravity = 0
            local function touches()
                workspace:StepPhysics(.01, {sensor})
                return sensor:GetTouchingParts()[1] == t
            end
            assert(touches(), "noncolliding sensor missed solid")
            t.CanTouch = false
            assert(not touches(), "disabled terrain still touching")
            t.CanTouch = true
            assert(touches(), "terrain touch did not resume")
            sensor.CanTouch = false
            assert(not touches(), "disabled sensor still touching")
            sensor.CanTouch = true
            t:Clear()
            t:FillBlock(center, size, Enum.Material.Water)
            assert(not touches(), "water counted as solid contact")
        "#).exec().unwrap();
    }

    #[test]
    fn a_late_listener_observes_the_end_of_an_unobserved_contact() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            local box = Instance.new("Part", workspace)
            box.Size = Vector3.new(2,2,2)
            box.CFrame = CFrame.new(0,2,0)
            workspace:StepPhysics(0.35)
            local floor = workspace.Baseplate
            assert(box:GetTouchingParts()[1] == floor)
            seen = {}
            box.Touched:Connect(function() table.insert(seen, "begin") end)
            box.TouchEnded:Connect(function(p)
                assert(p == floor)
                table.insert(seen, "end")
            end)
            workspace:StepPhysics(0.01)
            box.CFrame = CFrame.new(0,10,0)
            workspace:StepPhysics(0.01)
            assert(#box:GetTouchingParts() == 0)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 1, 1.0 / 60.0);
        lua.load("assert(table.concat(seen, ',') == 'end', table.concat(seen, ','))").exec().unwrap();
    }

    #[test]
    fn releasing_idle_welds_samples_new_contacts_without_manual_steps() {
        for (fixed, release) in [
            (true, "link.Enabled=false"),
            (false, "link.Enabled=false"),
            (false, "link:Destroy()"),
            (false, "link.Part1=nil"),
            (false, "folder.Parent=nil"),
        ] {
            let (lua, ctx, sched) = setup_world(Vec::new());
            lua.globals().set("fixed",fixed).unwrap();
            lua.load(r#"
                workspace.Gravity = 0
                local function box()
                    local p = Instance.new("Part",workspace)
                    p.Size = Vector3.one*2
                    p.Position = Vector3.new(0,50,0)
                    p.Anchored,p.CanCollide = false,false
                    return p
                end
                a,b = box(),box()
                a.Anchored = fixed
                folder = Instance.new("Folder",workspace)
                link = Instance.new("WeldConstraint",folder)
                link.Part0,link.Part1 = a,b
                backup = Instance.new("WeldConstraint",workspace)
                backup.Part0,backup.Part1 = a,b
                starts = 0
                b.Touched:Connect(function(other) if other==a then starts+=1 end end)
            "#).exec().unwrap();
            pump_frames(&lua,&ctx,&sched,6,1./60.);
            lua.load("backup:Destroy()").exec().unwrap();
            pump_frames(&lua,&ctx,&sched,2,1./60.);
            lua.load("assert(starts==0 and #b:GetTouchingParts()==0)").exec().unwrap();
            lua.load(release).exec().unwrap();
            pump_frames(&lua,&ctx,&sched,2,1./60.);
            lua.load(r#"
                assert(starts==1,"starts "..starts.." fixed "..tostring(fixed))
                assert(b:GetTouchingParts()[1]==a and a:GetTouchingParts()[1]==b)
                assert(a.AssemblyLinearVelocity==Vector3.zero and b.AssemblyLinearVelocity==Vector3.zero)
            "#).exec().unwrap();
        }
    }

    #[test]
    fn filtered_step_retires_contacts_inside_newly_pinned_weld_chains() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            workspace.Gravity = 0
            local function box(x, fixed)
                local p = Instance.new("Part", workspace)
                p.Size = Vector3.one*2
                p.Position = Vector3.new(x,50,0)
                p.Anchored,p.CanCollide = fixed,false
                return p
            end
            anchor,bridge,tip,other,driver = box(0,true),box(6,false),box(0,false),box(0,true),box(20,false)
            ended = 0
            tip.TouchEnded:Connect(function(p) if p==anchor then ended+=1 end end)
            workspace:StepPhysics(1/60,{tip})
            assert(#tip:GetTouchingParts()==2)
            local function weld(a,b)
                local w=Instance.new("WeldConstraint",workspace)
                w.Part0,w.Part1=a,b
                return w
            end
            weld(anchor,bridge)
            link=weld(bridge,tip)
            assert(tip.AssemblyRootPart==anchor)
            workspace:StepPhysics(1/60,{driver})
            local hits=tip:GetTouchingParts()
            assert(#hits==1 and hits[1]==other,"stale internal contact: "..#hits)
            assert(#anchor:GetTouchingParts()==0)
            assert(game:GetService("Stats").ContactsCount==1)
            workspace:StepPhysics(1/60,{driver})
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 1, 1./60.);
        lua.load(r#"
            assert(ended==1,"end events: "..ended)
            link.Enabled=false
            workspace:StepPhysics(1/60,{tip})
            assert(#tip:GetTouchingParts()==2)
            link.Enabled=true
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 1./60.);
        lua.load(r#"
            assert(ended==2,"automatic end events: "..ended)
            assert(#tip:GetTouchingParts()==1 and tip:GetTouchingParts()[1]==other)
        "#).exec().unwrap();
    }

    #[test]
    fn touching_parts_reads_current_pairs_in_both_directions() {
        let (lua, _ctx, _sched) = setup_world(Vec::new());
        lua.load(r#"
            local a = Instance.new("Part", workspace)
            a.Name = "Box"
            a.Size = Vector3.new(2,2,2)
            a.CFrame = CFrame.new(0,2,0)
            local floor = workspace.Baseplate
            assert(#a:GetTouchingParts() == 0)
            workspace:StepPhysics(0.35)
            local contacts = a:GetTouchingParts()
            assert(#contacts == 1 and contacts[1] == floor, "missing floor")
            assert(#floor:GetTouchingParts() == 1 and floor:GetTouchingParts()[1] == a)
            contacts[1] = nil
            assert(#a:GetTouchingParts() == 1, "query must return a copy")
            a.Parent = Instance.new("WorldModel", workspace)
            assert(#floor:GetTouchingParts() == 0 and #a:GetTouchingParts() == 0, "cross-world hit")
            a.Parent = workspace
            a.CFrame = CFrame.new(0,8,0)
            workspace:StepPhysics(0.01)
            assert(#a:GetTouchingParts() == 0 and #floor:GetTouchingParts() == 0)
            workspace:StepPhysics(0.45)
            assert(#floor:GetTouchingParts() == 1)
            a:Destroy()
            assert(#floor:GetTouchingParts() == 0 and #a:GetTouchingParts() == 0)
        "#).exec().unwrap();
    }

    #[test]
    fn restoring_collisions_separates_sleeping_overlaps() {
        for edit in ["rule.Enabled=false", "rule:Destroy()", "rule.Part1=other", "folder.Parent=nil"] {
            let (lua,ctx,sched)=setup_world(Vec::new());
            lua.load(r#"
                local function box(x)
                    local p=Instance.new("Part",workspace)
                    p.CanTouch=false
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(x,4,0)
                    p.AssemblyLinearVelocity=-Vector3.yAxis
                    return p
                end
                a=box(0); b=box(1); other=box(20)
                folder=Instance.new("Folder",workspace)
                rule=Instance.new("NoCollisionConstraint",folder)
                rule.Part0=a;rule.Part1=b
                duplicate=Instance.new("NoCollisionConstraint",folder)
                duplicate.Part0=b;duplicate.Part1=a
            "#).exec().unwrap();
            pump_frames(&lua,&ctx,&sched,40,1./60.);
            assert_eq!(ensure_state(&lua).borrow().sleeping.len(),3);
            let runs=ensure_state(&lua).borrow().runs;
            lua.load("duplicate.Enabled=false").exec().unwrap();
            pump_frames(&lua,&ctx,&sched,2,1./60.);
            assert_eq!(ensure_state(&lua).borrow().runs,runs,"redundant constraint woke sleepers");
            lua.load("assert(math.abs(b.Position.X-a.Position.X-1)<.001)").exec().unwrap();
            lua.load(edit).exec().unwrap();
            pump_frames(&lua,&ctx,&sched,4,1./60.);
            let distance:f64=lua.load("return b.Position.X-a.Position.X").eval().unwrap();
            assert!((distance-2.).abs()<0.001,"{edit}: {distance}");
        }
    }

    #[test]
    fn enabling_no_collision_only_wakes_the_affected_stack() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            shelf=Instance.new("Part",workspace)
            shelf.Anchored=true
            shelf.CanTouch=false
            shelf.Size=Vector3.new(40,2,10)
            shelf.Position=Vector3.yAxis*8
            local function box(x,y)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,y,0)
                p.AssemblyLinearVelocity=-Vector3.yAxis
                return p
            end
            left=box(-8,11)
            top=box(-8,13)
            right=box(8,11)
            rule=Instance.new("NoCollisionConstraint",workspace)
            rule.Part0=shelf;rule.Part1=left;rule.Enabled=false
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,50,1./60.);
        let state=ensure_state(&lua);
        assert_eq!(state.borrow().sleeping.len(),3);
        lua.load("rule.Enabled=true").exec().unwrap();
        refresh_sleepers(&ctx,&mut state.borrow_mut(),"ws");
        assert_eq!(state.borrow().sleeping.len(),1);
        assert_eq!(state.borrow().active_roots.len(),2);
        pump_frames(&lua,&ctx,&sched,40,1./60.);
        lua.load(r#"
            assert(math.abs(left.Position.Y-1)<.01,tostring(left.Position))
            assert(math.abs(top.Position.Y-10)<.01,tostring(top.Position))
            assert(math.abs(right.Position.Y-10)<.01)
            rule.Part1=right
            workspace:StepPhysics(.01,{})
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,40,1./60.);
        lua.load(r#"
            assert(math.abs(right.Position.Y-1)<.01,tostring(right.Position))
            assert(math.abs(top.Position.Y-10)<.01)
            rule.Enabled=false
            rule.Part1=top
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,8,1./60.);
        lua.load("assert(math.abs(top.Position.Y-10)<.01)").exec().unwrap();
    }

    #[test]
    fn anchored_chains_wake_sleepers_on_member_edits_and_new_connections() {
        for (connected, touch, preview) in [
            (true, false, false), (false, false, false), (false, true, false), (true, false, true),
        ] {
            let (lua,ctx,sched) = setup_world(Vec::new());
            lua.globals().set("connected", connected).unwrap();
            lua.globals().set("touch", touch).unwrap();
            lua.globals().set("preview", preview).unwrap();
            lua.load(r#"
                local function box(x,y)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(x,y,0)
                    return p
                end
                local function weld(a,b,enabled)
                    local w=Instance.new("WeldConstraint",workspace)
                    w.Enabled=enabled
                    w.Part0,w.Part1=a,b
                    return w
                end
                anchor=box(30,1)
                anchor.Anchored=true
                bridge=box(20,1)
                sensor=box(0,1)
                sensor.CanCollide,sensor.CanTouch=false,touch
                weld(bridge,sensor,true)
                link=weld(anchor,bridge,connected)
                body=box(0,4)
                body.AssemblyLinearVelocity=-Vector3.yAxis
                hits=0
                body.Touched:Connect(function(p) if p==sensor then hits+=1 end end)
            "#).exec().unwrap();
            pump_frames(&lua,&ctx,&sched,40,1./60.);
            lua.load(r#"
                -- A previously enabled sensor already touched the falling
                -- body. Pinning it must not emit a duplicate event.
                assert(hits==(if touch then 1 else 0))
                if preview then
                    local model=Instance.new("WorldModel",workspace)
                    Instance.new("Part",model)
                    model:StepPhysics(1/60)
                end
                link.Enabled=true
                if not touch then sensor.CanTouch=true end
                assert(sensor.AssemblyRootPart==anchor)
            "#).exec().unwrap();
            pump_frames(&lua,&ctx,&sched,3,1./60.);
            lua.load(r#"
                assert(hits==1,"missed fixed member, connected="..tostring(connected))
                assert(table.find(body:GetTouchingParts(),sensor))
            "#).exec().unwrap();
        }
    }

    #[test]
    fn fixed_edits_reach_offset_touch_only_members_of_sleeping_assemblies() {
        let (lua,ctx,sched) = setup_world(Vec::new());
        lua.load(r#"
            local function part(x,y)
                local p = Instance.new("Part",workspace)
                p.Size = Vector3.one*2
                p.Position = Vector3.new(x,y,0)
                return p
            end
            box = part(0,4)
            probe = part(10,4)
            probe.CanCollide,probe.Massless = false,true
            local weld = Instance.new("WeldConstraint",workspace)
            weld.Part0,weld.Part1 = box,probe
            target = part(30,1)
            target.Anchored = true
            box.AssemblyLinearVelocity = -Vector3.yAxis
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,40,1./60.);
        assert_eq!(ensure_state(&lua).borrow().sleeping.len(),1);
        lua.load("target.Position=probe.Position").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        lua.load(r#"
            assert(table.find(probe:GetTouchingParts(),target))
            assert(not table.find(box:GetTouchingParts(),target))
            assert(math.abs(box.Position.Y-1)<.01)
        "#).exec().unwrap();
    }

    #[test]
    fn sleeping_parts_notice_nearby_sensor_edits_and_ignore_distant_ones() {
        let (lua,ctx,sched) = setup_world(Vec::new());
        world::set_engine_property(&ctx,"ws","CollisionGroups",json!("Default^0^1\\Ghost^1^2"),None).unwrap();
        world::set_engine_property(&ctx,"ws","TouchesUseCollisionGroups",json!(true),None).unwrap();
        lua.load(r#"
            sensor=Instance.new("Part",workspace)
            sensor.Anchored,sensor.CanCollide=true,false
            sensor.CollisionGroup="Ghost"
            sensor.Size=Vector3.one*4
            sensor.Position=Vector3.yAxis
            box=Instance.new("Part",workspace)
            box.Size=Vector3.one*2
            box.Position=Vector3.yAxis*4
            box.AssemblyLinearVelocity=-Vector3.yAxis
            events={}
            sensor.Touched:Connect(function(p) if p==box then table.insert(events,"enter") end end)
            sensor.TouchEnded:Connect(function(p) if p==box then table.insert(events,"exit") end end)
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,40,1./60.);
        let state=ensure_state(&lua);
        assert_eq!(state.borrow().sleeping.len(),1);
        lua.load("assert(#events==0); sensor.CollisionGroup='Default'").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        lua.load("assert(#events==1,'sensor missed group change'); sensor.Position=Vector3.xAxis*20").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        let before=state.borrow().runs;
        lua.load("sensor.Position=Vector3.xAxis*40").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        assert_eq!(state.borrow().runs,before);
        lua.load("sensor.Position=Vector3.yAxis").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        lua.load("assert(table.concat(events,',')=='enter,exit,enter',table.concat(events,','))").exec().unwrap();
    }

    #[test]
    fn sleeping_sensor_pair_reacts_to_touch_filter_changes() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        world::set_engine_property(&ctx,"ws","CollisionGroups",json!("Default^0^1\\Ghost^1^2"),None).unwrap();
        world::set_engine_property(&ctx,"ws","TouchesUseCollisionGroups",json!(false),None).unwrap();
        lua.load(r#"
            local sensor=Instance.new("Part",workspace)
            sensor.Anchored=true
            sensor.CanCollide=false
            sensor.CollisionGroup="Ghost"
            sensor.Size=Vector3.one*4
            sensor.Position=Vector3.yAxis
            local box=Instance.new("Part",workspace)
            box.Size=Vector3.one*2
            box.Position=Vector3.yAxis*4
            box.AssemblyLinearVelocity=-Vector3.yAxis
            events={}
            sensor.Touched:Connect(function(p) if p==box then table.insert(events,"enter") end end)
            sensor.TouchEnded:Connect(function(p) if p==box then table.insert(events,"exit") end end)
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,40,1./60.);
        assert_eq!(ensure_state(&lua).borrow().sleeping.len(),1);
        for enabled in [true,false] {
            world::set_engine_property(&ctx,"ws","TouchesUseCollisionGroups",json!(enabled),None).unwrap();
            pump_frames(&lua,&ctx,&sched,3,1./60.);
        }
        let events:String=lua.load("return table.concat(events,',')").eval().unwrap();
        assert_eq!(events,"enter,exit,enter");
    }

    #[test]
    fn sleeping_parts_recheck_raised_and_reenabled_fall_height() {
        for disabled in [false,true] {
            let (lua,ctx,sched) = setup_world(Vec::new());
            lua.globals().set("disabled",disabled).unwrap();
            lua.load(r#"
                workspace.FallHeightEnabled=not disabled
                workspace.FallenPartsDestroyHeight=if disabled then 2 else -500
                box=Instance.new("Part",workspace)
                box.Size=Vector3.one*2
                box.Position=Vector3.yAxis*4
                box.AssemblyLinearVelocity=-Vector3.yAxis
                shelf=Instance.new("Part",workspace)
                shelf.Anchored=true
                shelf.Size=Vector3.new(6,2,6)
                shelf.Position=Vector3.new(15,8,0)
                high=box:Clone()
                high.Position=Vector3.new(15,14,0)
                high.Parent=workspace
                high.AssemblyLinearVelocity=-Vector3.yAxis
            "#).exec().unwrap();
            pump_frames(&lua,&ctx,&sched,60,1./60.);
            let state=ensure_state(&lua);
            assert_eq!(state.borrow().sleeping.len(),2);
            lua.load(r#"
                assert(box.Parent==workspace and math.abs(box.Position.Y-1)<.01)
                if disabled then workspace.FallHeightEnabled=true
                else workspace.FallenPartsDestroyHeight=2 end
            "#).exec().unwrap();
            pump_frames(&lua,&ctx,&sched,2,1./60.);
            lua.load("assert(not box.Parent and high.Parent==workspace)").exec().unwrap();
            assert_eq!(state.borrow().sleeping.len(),1);
        }
    }

    #[test]
    fn sleeping_support_rechecks_workspace_collision_rules() {
        for matrix_change in [false,true] {
            let (lua, ctx, sched) = setup_world(Vec::new());
            world::set_engine_property(&ctx,"ws","CollisionGroups",
                json!("Default^0^3\\Shelf^1^3\\Ghost^2^4"),None).unwrap();
            lua.load(r#"
                shelf=Instance.new("Part",workspace)
                shelf.Anchored=true
                shelf.CanTouch=false
                shelf.Size=Vector3.new(10,2,10)
                shelf.Position=Vector3.yAxis*8
                shelf.CollisionGroup="Shelf"
                box=Instance.new("Part",workspace)
                box.Size=Vector3.one*2
                box.Position=Vector3.yAxis*14
                box.AssemblyLinearVelocity=-Vector3.yAxis
            "#).exec().unwrap();
            pump_frames(&lua,&ctx,&sched,40,1./60.);
            lua.load("assert(math.abs(box.Position.Y-10)<.01)").exec().unwrap();
            let state=ensure_state(&lua);
            assert_eq!(state.borrow().sleeping.len(),1);
            let runs=state.borrow().runs;
            world::set_engine_property(&ctx,"ws","DistributedGameTime",json!(5.),None).unwrap();
            pump_frames(&lua,&ctx,&sched,2,1./60.);
            assert_eq!(state.borrow().runs,runs);
            if matrix_change {
                world::set_engine_property(&ctx,"ws","CollisionGroups",
                    json!("Default^0^1\\Shelf^1^2\\Ghost^2^4"),None).unwrap();
            } else {
                lua.load("shelf.CollisionGroup='Ghost'").exec().unwrap();
            }
            pump_frames(&lua,&ctx,&sched,40,1./60.);
            lua.load("assert(math.abs(box.Position.Y-1)<.01,tostring(box.Position))").exec().unwrap();
        }
    }

    #[test]
    fn received_visual_changes_keep_sleepers_idle_until_support_changes() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            box=Instance.new("Part",workspace)
            box.Size=Vector3.new(2,2,2)
            box.CFrame=CFrame.new(0,6,0)
            box.AssemblyLinearVelocity=Vector3.new(0,-1,0)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 40, 1./60.);
        let state = ensure_state(&lua);
        assert!(state.borrow().active_roots.is_empty());
        let before = state.borrow().runs;
        let receive = |sequence: u64, fields: Json| {
            ctx.borrow_mut().apply_delta(&json!({
                "version":1,"delta":true,"sequence":sequence,"actions":[
                    {"sequence":sequence,"kind":"set","id":"floor","fields":fields}
                ]
            }), None).unwrap();
            pump_frames(&lua, &ctx, &sched, 3, 1./60.);
        };
        receive(1, json!({"Transparency":0.5,"CastShadow":false}));
        lua.load("assert(workspace.Baseplate.Transparency==0.5)").exec().unwrap();
        // More than a full sync log between physics samples, with no
        // physical changes. Keep revisions visible to ordinary readers.
        for revision in 1..=40_000 {
            world::set_engine_property(&ctx, "floor", "Transparency",
                json!((revision % 2) as f64), Some(revision)).unwrap();
            ctx.borrow().nodes.sync_cursor();
        }
        world::set_engine_property(&ctx, "floor", "Reflectance", json!(0.25), Some(1)).unwrap();
        pump_frames(&lua, &ctx, &sched, 3, 1./60.);
        lua.load("assert(workspace.Baseplate.Reflectance==0.25)").exec().unwrap();
        let after = state.borrow().runs;
        receive(2, json!({"Transparency":0.75,"CanCollide":false}));
        lua.load("assert(box.Position.Y<0.95,box.Position.Y)").exec().unwrap();
        assert_eq!(after, before, "received visual edit woke the resting box");
    }

    #[test]
    fn sleeping_box_tracks_mesh_replacement_but_not_visual_changes() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            local model=Instance.new("Model")
            for _,x in {-4,4} do
                local rail=Instance.new("Part",model)
                rail.Anchored=true
                rail.Size=Vector3.new(4,2,12)
                rail.CFrame=CFrame.new(x,8,0)
            end
            rails=game:GetService("GeometryService"):BakeToMeshAsync(model)
            rails.Parent=nil
            shelf=Instance.new("MeshPart",workspace)
            shelf.Anchored=true
            shelf.CanTouch=false
            shelf.Size=Vector3.new(12,2,12)
            shelf.CFrame=CFrame.new(0,8,0)
            paint=Instance.new("MeshPart")
            paint.TextureID='rbxassetid://456'
            box=Instance.new("Part",workspace)
            box.Size=Vector3.new(2,2,2)
            box.CFrame=CFrame.new(0,14,0)
            box.AssemblyLinearVelocity=Vector3.new(0,-1,0)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 40, 1./60.);
        lua.load("assert(math.abs(box.Position.Y-10)<.01,box.Position.Y)").exec().unwrap();
        let state = ensure_state(&lua);
        assert!(state.borrow().active_roots.is_empty());
        let before = state.borrow().runs;
        lua.load(r#"
            shelf.TextureID='rbxassetid://123'
            shelf.Transparency=0.5
            shelf.Reflectance=0.25
            shelf.CastShadow=false
            assert(shelf.Transparency==0.5 and shelf.TextureID=='rbxassetid://123')
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 5, 1./60.);
        let after = state.borrow().runs;
        lua.load(r#"
            shelf.Color=Color3.new(1,0,0)
            shelf.BrickColor=BrickColor.new("Bright blue")
            assert(shelf.BrickColor==BrickColor.new("Bright blue"))
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 5, 1./60.);
        let colored = state.borrow().runs;
        lua.load("shelf:ApplyMesh(paint); assert(shelf.TextureID==paint.TextureID)").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 5, 1./60.);
        let painted = state.borrow().runs;
        lua.load(r#"
            rails.TextureID='rbxassetid://789'
            shelf:ApplyMesh(rails)
            assert(shelf.TextureID==rails.TextureID)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 40, 1./60.);
        lua.load("assert(math.abs(box.Position.Y-1)<.01,box.Position.Y)").exec().unwrap();
        assert_eq!(after, before, "texture change woke the resting box");
        assert_eq!((colored, painted), (after, after), "color or texture-only ApplyMesh woke the resting box");
    }

    #[test]
    fn sleeping_body_wakes_when_its_support_changes_even_without_touch_events() {
        for can_touch in [true, false] {
            let (lua, ctx, sched) = setup_world(Vec::new());
            lua.globals().set("touch", can_touch).unwrap();
            lua.load(r#"
                shelf = Instance.new("Part", workspace)
                shelf.Anchored = true
                shelf.CanTouch = touch
                shelf.Size = Vector3.new(12,2,12)
                shelf.CFrame = CFrame.new(0,8,0)
                box = Instance.new("Part", workspace)
                box.Size = Vector3.new(2,2,2)
                box.CFrame = CFrame.new(0,14,0)
                box.AssemblyLinearVelocity = Vector3.new(0,-1,0)
            "#).exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 35, 1./60.);
            lua.load("assert(math.abs(box.Position.Y-10)<0.01)").exec().unwrap();
            assert!(ensure_state(&lua).borrow().active_roots.is_empty());
            lua.load("shelf.CanCollide=false; workspace:StepPhysics(0.01,{})").exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 35, 1./60.);
            lua.load("assert(math.abs(box.Position.Y-1)<0.01, 'hovered at '..box.Position.Y)").exec().unwrap();
            lua.load("workspace.Baseplate:Destroy()").exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 8, 1./60.);
            lua.load("assert(box.Position.Y<0)").exec().unwrap();
        }
    }

    #[test]
    fn falling_box_rests_on_a_sleeping_crate_and_follows_its_removal() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            function crate(y)
                local p = Instance.new("Part", workspace)
                p.CanTouch = false
                p.Size = Vector3.new(2,2,2)
                p.CFrame = CFrame.new(0,y,0)
                p.AssemblyLinearVelocity = Vector3.new(0,-1,0)
                return p
            end
            bottom = crate(4)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 35, 1./60.);
        lua.load("assert(math.abs(bottom.Position.Y-1)<0.01); top = crate(7)").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 45, 1./60.);
        lua.load(r#"
            assert(math.abs(top.Position.Y-3)<0.01, "stack collapsed: "..top.Position.Y)
            assert(math.abs(bottom.Position.Y-1)<0.01)
        "#).exec().unwrap();
        let state = ensure_state(&lua);
        let before = state.borrow().runs;
        pump_frames(&lua, &ctx, &sched, 8, 1./60.);
        assert_eq!(state.borrow().runs, before, "resting stack stayed awake");
        lua.load("bottom:Destroy()").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 30, 1./60.);
        lua.load("assert(math.abs(top.Position.Y-1)<0.01)").exec().unwrap();
    }

    #[test]
    fn a_three_crate_stack_sleeps_and_moves_together_when_the_floor_drops() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            crates = {}
            function add()
                local b = Instance.new("Part", workspace)
                b.Size = Vector3.new(2,2,2)
                b.CFrame = CFrame.new(0,9,0)
                b.AssemblyLinearVelocity = Vector3.new(0,-1,0)
                table.insert(crates, b)
            end
            function check(y)
                for index, box in ipairs(crates) do
                    assert(math.abs(box.Position.Y - (y + 2*(index-1))) < 0.01,
                        "box "..index.." at "..box.Position.Y)
                end
            end
        "#).exec().unwrap();
        for _ in 0..3 {
            lua.load("add()").exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 50, 1./60.);
            lua.load("check(1)").exec().unwrap();
        }
        let state = ensure_state(&lua);
        let runs = state.borrow().runs;
        pump_frames(&lua, &ctx, &sched, 5, 1./60.);
        assert_eq!(state.borrow().runs, runs);
        lua.load("workspace.Baseplate.CFrame = CFrame.new(0,-6,0)").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 50, 1./60.);
        lua.load("check(-3)").exec().unwrap();
    }

    #[test]
    fn disturbing_one_stack_keeps_the_other_asleep_on_the_same_floor() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            function tower(x)
                local boxes = {}
                for i = 3, 1, -1 do
                    local b = Instance.new("Part", workspace)
                    b.Size = Vector3.new(2,2,2)
                    b.CFrame = CFrame.new(x,i*2,0)
                    b.AssemblyLinearVelocity = Vector3.new(0,-1,0)
                    boxes[i] = b
                end
                return boxes
            end
            left, right = tower(-8), tower(8)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 40, 1./60.);
        let state = ensure_state(&lua);
        assert_eq!(state.borrow().sleeping.len(), 6);
        lua.load("left[1]:Destroy()").exec().unwrap();
        refresh_sleepers(&ctx, &mut state.borrow_mut(), "ws");
        assert_eq!(state.borrow().sleeping.len(), 3, "woke an unrelated stack");
        assert_eq!(state.borrow().active_roots.len(), 2);
        pump_frames(&lua, &ctx, &sched, 1, 1./60.);
        assert_eq!(state.borrow().sleeping.len(), 3);
        lua.load(r#"
            assert(left[2].Position.Y < 3 and left[3].Position.Y < 5)
            for i, box in ipairs(right) do
                assert(math.abs(box.Position.Y - (i*2-1)) < 0.001)
            end
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 40, 1./60.);
        assert_eq!(state.borrow().sleeping.len(), 5);
        lua.load("assert(math.abs(left[3].Position.Y - 3) < 0.001)").exec().unwrap();
    }

    #[test]
    fn paused_preview_and_anchored_bodies_do_not_spin_the_workspace() {
        let (lua, ctx, _) = setup_world(Vec::new());
        lua.load(r#"
            preview = Instance.new("WorldModel", workspace)
            prop = Instance.new("Part", preview)
            prop.CFrame = CFrame.new(20,40,0)
            prop.AssemblyLinearVelocity = Vector3.new(5,0,0)
            preview:StepPhysics(0.02)
            start = prop.Position
            frozen = Instance.new("Part", workspace)
            frozen.Anchored = true
            frozen.CFrame = CFrame.new(-20,40,0)
            frozen.AssemblyLinearVelocity = Vector3.new(5,0,0)
        "#).exec().unwrap();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        let state = ensure_state(&lua);
        let before = state.borrow().runs;
        for _ in 0..24 {
            step_auto(&lua, &ctx, 1./60.).unwrap();
        }
        assert_eq!(state.borrow().runs, before, "stepped inactive roots");
        lua.load(r#"
            assert(prop.Position == start and frozen.Position.Y == 40)
            frozen.Anchored = false
            prop.Parent = workspace
        "#).exec().unwrap();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        lua.load("assert(prop.Position.Y < start.Y and frozen.Position.Y < 40)").exec().unwrap();
    }

    #[test]
    fn paused_anchored_character_resumes_its_walk_when_released() {
        let (lua, ctx, _) = hero_world();
        lua.load(r#"
            hrp = workspace.Hero.HumanoidRootPart
            hrp.Anchored = true
            workspace.Hero.Humanoid:MoveTo(Vector3.new(30,3,0))
        "#).exec().unwrap();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        let state = ensure_state(&lua);
        let before = state.borrow().runs;
        for _ in 0..24 {
            step_auto(&lua, &ctx, 1./60.).unwrap();
        }
        assert_eq!(state.borrow().runs, before);
        lua.load("assert(hrp.Position.X == 0); hrp.Anchored = false").exec().unwrap();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        lua.load("assert(hrp.Position.X > 0)").exec().unwrap();
    }

    #[test]
    fn animated_values_do_not_wake_resting_contacts() {
        let (lua, ctx, _) = setup_world(Vec::new());
        lua.load(r#"
            score = Instance.new("IntValue", workspace)
            sign = Instance.new("Part", workspace)
            sign.Anchored = true
            sign.CFrame = CFrame.new(45,5,0)
            box = Instance.new("Part", workspace)
            box.Size = Vector3.new(2,2,2)
            box.CFrame = CFrame.new(0,4,0)
            workspace:StepPhysics(0.5)
        "#).exec().unwrap();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        let state = ensure_state(&lua);
        let before = state.borrow().runs;
        for _ in 0..24 {
            lua.load(r#"
                score.Value += 1
                sign.CFrame = CFrame.new(45,5,score.Value)
                local temporary = Instance.new("IntValue", workspace)
                temporary:Destroy()
            "#).exec().unwrap();
            step_auto(&lua, &ctx, 1./60.).unwrap();
        }
        assert_eq!(state.borrow().runs, before, "score changes repeatedly stepped contacts");
        lua.load("assert(box:GetTouchingParts()[1] == workspace.Baseplate)").exec().unwrap();
    }

    #[test]
    fn stationary_contacts_do_not_rescan_the_map_until_something_changes() {
        let (lua, ctx, _) = setup_world(Vec::new());
        lua.load(r#"
            box = Instance.new("Part", workspace)
            box.Size = Vector3.new(2,2,2)
            box.CFrame = CFrame.new(0,4,0)
            workspace:StepPhysics(0.5)
            assert(box:GetTouchingParts()[1] == workspace.Baseplate)
        "#).exec().unwrap();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        let state = ensure_state(&lua);
        let before = state.borrow().runs;
        for _ in 0..24 {
            step_auto(&lua, &ctx, 1./60.).unwrap();
        }
        assert_eq!(state.borrow().runs, before, "idle contacts repeatedly stepped");
        lua.load("box.CanTouch=false").exec().unwrap();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        lua.load("assert(#box:GetTouchingParts()==0)").exec().unwrap();
    }

    #[test]
    fn destroyed_bodies_leave_no_awake_controllers_roots_or_contacts() {
        let (lua, ctx, sched) = hero_world();
        lua.load(r#"
            workspace.Hero.Humanoid:MoveTo(Vector3.new(30,3,0))
            ball = Instance.new("Part", workspace)
            ball.CFrame = CFrame.new(15,20,0)
            ball.AssemblyLinearVelocity = Vector3.new(1,2,3)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 1./60.);
        let state = ensure_state(&lua);
        assert!(!state.borrow().active_roots.is_empty());
        assert!(state.borrow().active_humanoids.contains_key("hum"));
        assert!(state.borrow().local_owned_humanoids.contains("hum"));
        lua.load("workspace.Hero:Destroy(); ball:Destroy()").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 1./60.);
        let state = state.borrow();
        assert!(state.active_roots.is_empty(), "{:?}", state.active_roots);
        assert!(state.active_humanoids.is_empty());
        assert!(state.local_owned_humanoids.is_empty());
        assert!(state.active_touches.is_empty());
        assert!(state.scan.as_ref().is_none_or(|scan| !scan.set.contains_key("hrp")));
    }

    #[test]
    fn sweeps_touch_the_first_barrier_not_one_hidden_behind_it() {
        for direction in ["1,0,0", "-1,0,0", "0,1,0", "0,-1,0", "0,0,1", "0,0,-1"] {
            let (lua, ctx, sched) = setup_world(Vec::new());
            lua.load(format!("dir = Vector3.new({direction})")).exec().unwrap();
            lua.load(r#"
                local start = Vector3.new(0,50,0)
                local function part(name, dist)
                    local p = Instance.new("Part", workspace)
                    p.Name = name
                    p.Anchored = dist > 0
                    p.Size = Vector3.new(2,2,2)
                    p.CFrame = CFrame.new(start + dir * dist)
                    return p
                end
                local far = part("Far", 9)
                local near = part("Near", 4)
                local box = part("Box", 0)
                hits = {}
                box.Touched:Connect(function(other) table.insert(hits, other.Name) end)
                box.AssemblyLinearVelocity = dir * 720
                workspace:StepPhysics(1/60)
                assert((box.Position - start):Dot(dir) <= 2.001)
                box.Anchored = true
            "#).exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 1, 1./60.);
            lua.load(r#"
                assert(#hits == 1 and hits[1] == "Near", tostring(dir) .. ": " .. table.concat(hits,","))
            "#).exec().unwrap();
        }
    }

    #[test]
    fn warm_moving_contacts_respect_solid_touch_and_surface_edits() {
        let (lua, _ctx, _sched) = setup_world(Vec::new());
        lua.load(r#"
            local v = Vector3.new
            workspace.Gravity = 0
            local wall = Instance.new("Part",workspace)
            wall.Anchored = true
            wall.Size = v(2,8,8)
            wall.CFrame = CFrame.new(5,25,0)
            local box = Instance.new("Part",workspace)
            box.Size = v(2,2,2)
            local function launch()
                box.CFrame = CFrame.new(0,25,0)
                box.AssemblyLinearVelocity = v(30,0,0)
                for _ = 1,10 do workspace:StepPhysics(1/60,{box}) end
            end
            launch()
            assert(math.abs(box.Position.X-3)<.01 and box:GetTouchingParts()[1]==wall, "first impact")
            box.CanTouch = false
            workspace:StepPhysics(1/60,{box})
            assert(#box:GetTouchingParts()==0 and math.abs(box.Position.X-3)<.01, "stale touch flag")
            box.CanCollide = false
            launch()
            assert(math.abs(box.Position.X-5)<.01, "stale solid flag")
            box.CanCollide,box.CanTouch = true,true
            box.CustomPhysicalProperties = PhysicalProperties.new(1,0,1)
            launch()
            assert(box.AssemblyLinearVelocity.X < -29, "stale default elasticity")
            box.CustomPhysicalProperties = nil
            launch()
            assert(math.abs(box.Position.X-3)<.01 and box:GetTouchingParts()[1]==wall, "stale custom surface")
        "#).exec().unwrap();
    }

    #[test]
    fn simultaneous_faces_both_receive_transient_touches_during_a_bounce() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            hits = {}
            local spring = PhysicalProperties.new(1,0,1,1,1)
            for _, z in ipairs({-1,1}) do
                local wall = Instance.new("Part", workspace)
                wall.Anchored = true
                wall.Size = Vector3.new(2,10,2)
                wall.CFrame = CFrame.new(5,30,z)
                wall.CustomPhysicalProperties = spring
                wall.Touched:Connect(function() hits[z] = true end)
            end
            local box = Instance.new("Part", workspace)
            box.Size = Vector3.new(2,2,2)
            box.CFrame = CFrame.new(0,30,0)
            box.AssemblyLinearVelocity = Vector3.new(300,0,0)
            box.CustomPhysicalProperties = spring
            workspace:StepPhysics(2/60)
            assert(box.Position.X < 1 and #box:GetTouchingParts() == 0)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 1, 1./60.);
        lua.load("assert(hits[-1] and hits[1])").exec().unwrap();
    }

    #[test]
    fn filtered_steps_collide_with_unselected_bodies_without_moving_them() {
        let (lua, _, _) = setup_world(Vec::new());
        lua.load(r#"
            local v = Vector3.new
            local floor = Instance.new("Part",workspace)
            floor.Size = v(20,2,20)
            floor.Position = v(0,20,0)
            floor.CanTouch = false
            local box = Instance.new("Part",workspace)
            box.Size = v(2,2,2)
            box.Position = v(0,26,0)
            box.CustomPhysicalProperties = PhysicalProperties.new(1,0,0)
            for i=1,5 do workspace:StepPhysics(.1,{box}) end
            assert(math.abs(box.Position.Y-22)<.01,"fell through: "..box.Position.Y)
            assert(floor.Position.Y==20 and not floor.Anchored)
            assert(#box:GetTouchingParts()==0)
            floor.CanTouch = true
            workspace:StepPhysics(.05,{box,box,Instance.new("Folder"),workspace.Terrain})
            assert(box:GetTouchingParts()[1]==floor,"missing floor")
            floor.CanCollide = false
            workspace:StepPhysics(.15,{box})
            assert(box.Position.Y<21,"disabled floor still solid")
            workspace:StepPhysics(.1,{floor})
            assert(floor.Position.Y<20,"selection leaked between steps")
        "#).exec().unwrap();
    }

    #[test]
    fn filtered_step_keeps_touch_with_an_unstepped_part() {
        let (lua, _, _) = setup_world(Vec::new());
        lua.load(r#"
            local sensor = Instance.new("Part", workspace)
            sensor.CFrame = CFrame.new(5,12,3)
            sensor.CanCollide = false
            local box = Instance.new("Part", workspace)
            box.CFrame = sensor.CFrame
            workspace:StepPhysics(0.01, {box})
            assert(box:GetTouchingParts()[1] == sensor, "missed initial contact")
            workspace:StepPhysics(0.01)
            assert(sensor:GetTouchingParts()[1] == box)
            local before = sensor.Position
            workspace:StepPhysics(0.01, {box})
            assert(sensor.Position == before, "sensor moved")
            assert(box:GetTouchingParts()[1] == sensor, "lost existing contact")
            sensor.CFrame = CFrame.new(50,12,3)
            workspace:StepPhysics(0.01, {box})
            assert(#box:GetTouchingParts() == 0)
        "#).exec().unwrap();
    }

    #[test]
    fn passive_sensors_track_resize_touch_flags_and_velocity_edits() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            sensor = Instance.new("Part", workspace)
            sensor.CFrame = CFrame.new(5,15,0)
            sensor.Size = Vector3.new(2,4,4)
            sensor.CanCollide = false
            box = Instance.new("Part", workspace)
            box.Size = Vector3.new(2,2,2)
            box.CFrame = CFrame.new(0,15,0)
            box.AssemblyLinearVelocity = Vector3.new(0,-1,0)
        "#).exec().unwrap();
        let step = || pump_frames(&lua, &ctx, &sched, 1, 1./60.);
        step();
        lua.load(r#"
            assert(#box:GetTouchingParts() == 0)
            sensor.Size = Vector3.new(10,4,4)
        "#).exec().unwrap();
        step();
        lua.load("assert(box:GetTouchingParts()[1] == sensor); sensor.CanTouch=false").exec().unwrap();
        step();
        lua.load("assert(#box:GetTouchingParts() == 0); sensor.CanTouch=true").exec().unwrap();
        step();
        lua.load(r#"
            assert(box:GetTouchingParts()[1] == sensor)
            assert(sensor.Position == Vector3.new(5,15,0))
            sensor.AssemblyLinearVelocity = Vector3.new(180,0,0)
        "#).exec().unwrap();
        step();
        lua.load(r#"
            assert(sensor.Position.X > 7)
            assert(#box:GetTouchingParts() == 0)
        "#).exec().unwrap();
    }

    #[test]
    fn fast_contacts_use_the_resolved_path_and_current_sensor_flags() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            function panel(x,z,label,solid)
                local p = Instance.new("Part",workspace)
                p.Size = Vector3.new(0.25,3,0.25)
                p.Anchored, p.CanCollide = true, solid
                p.CFrame = CFrame.new(x,20,z)
                p.Touched:Connect(function(other)
                    if other == box then table.insert(hits,label) end
                end)
                return p
            end
            hits = {}
            front = panel(3,0,"front",true)
            back = panel(7,0,"back",false)
            wall = panel(5,0,"wall",true)
            wall.CanTouch = false
            middle = panel(5,5,"middle",false)
            offpath = panel(6,1,"offpath",false)
            box = Instance.new("Part",workspace)
            box.Size = Vector3.new(1,1,1)
            box.CFrame = CFrame.new(-10,20,0)
            workspace:StepPhysics(1/60)
            front.CanCollide = false
            box.CFrame = CFrame.new(0,20,0)
            box.AssemblyLinearVelocity = Vector3.new(600,0,0)
            workspace:StepPhysics(1/60)
            assert(box.Position.X > 4 and box.Position.X < 5)
            box.Anchored = true
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 1./60.);
        lua.load(r#"
            assert(table.concat(hits,",") == "front", "blocked hit "..table.concat(hits,","))
            hits = {}
            wall.CFrame = CFrame.new(50,20,0)
            box.Anchored = false
            box.CFrame = CFrame.new(0,20,0)
            box.AssemblyLinearVelocity = Vector3.new(600,0,600)
            workspace:StepPhysics(1/60)
            box.Anchored = true
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 1./60.);
        lua.load("assert(table.concat(hits,',')=='middle', 'diagonal: '..table.concat(hits,','))")
            .exec().unwrap();
    }

    #[test]
    fn trigger_masks_track_block_boundaries_and_edited_sensor_membership() {
        let mut scene = Scene::default();
        for i in 0..8192 {
            let center = if i / FIXED_BLOCK == 1 {
                [0.; 3]
            } else {
                [100.; 3]
            };
            let mut col = StaticCollider::terrain(
                &Arc::from(i.to_string()),
                Aabb3::from_center_extents(center, [1.; 3]),
            );
            col.can_touch = true;
            col.can_collide = false;
            scene.fixed.push(col);
            scene.trigger(i, true);
        }
        scene.blocks = scene
            .fixed
            .chunks(FIXED_BLOCK)
            .map(Scene::block_bounds)
            .collect();
        assert_eq!(scene.triggers.len(), 256);
        let nearby = |scene: &Scene| {
            let mut ids = Vec::new();
            scene.visit_triggers(Aabb3::from_center_extents([0.; 3], [0.1; 3]), |col| {
                ids.push(col.id.parse::<usize>().unwrap());
            });
            ids
        };
        assert_eq!(nearby(&scene), (32..64).collect::<Vec<_>>());
        for i in 32..64 {
            scene.trigger(i, false);
        }
        assert!(nearby(&scene).is_empty());
        assert_eq!(scene.triggers.len(), 255);
        for i in [63, 32, 32, 60] {
            scene.trigger(i, true);
        }
        assert_eq!(nearby(&scene), [32, 60, 63]);
    }

    #[test]
    fn baked_collision_mesh_keeps_gaps_and_invalidates_after_a_move() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            local model=Instance.new("Model")
            for _,x in {-2,2} do
                local a=Instance.new("Part",model)
                a.Anchored=true;a.Size=Vector3.one*2
                a.CFrame=CFrame.new(x,30,0)
            end
            local obstacle=g:BakeToMeshAsync(model)
            obstacle.Parent=workspace
            local function drop(x,expect)
                local p=Instance.new("Part",workspace)
                p.CFrame=CFrame.new(x,35,0);p.Size=Vector3.one
                p.AssemblyLinearVelocity=Vector3.new(0,-600,0)
                workspace:StepPhysics(1/60,{p})
                local y=expect and 31.5 or 25
                assert(math.abs(p.Position.Y-y)<.03,tostring(p.Position))
                assert(#p:GetTouchingParts()==(expect and 1 or 0))
                p:Destroy()
            end
            drop(0,false)
            drop(2,true)
            obstacle.CFrame=CFrame.new(2,30,0)
            drop(0,true)
            drop(2,false)
        "#).exec().unwrap()
    }

    #[test]
    fn inherited_part_shapes_match_primitive_geometry_after_changes() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            local probe=Instance.new("Part",workspace)
            probe.Anchored=true
            probe.Size=Vector3.one*.1
            local filter=RaycastParams.new()
            filter.FilterType=Enum.RaycastFilterType.Exclude
            filter.FilterDescendantsInstances={probe}
            for i,class in {"SpawnLocation","FlagStand","SkateboardPlatform"} do
                local p=Instance.new(class,workspace)
                p.Anchored=true
                p.Size=Vector3.one*4
                p.Position=Vector3.yAxis*(40*i)
                probe.Position=p.Position+Vector3.new(1.8,1.8,-1.8)
                for _,shape in {Enum.PartType.Block,Enum.PartType.Ball,Enum.PartType.Wedge,Enum.PartType.Block} do
                    p.Shape=shape
                    local solid=shape==Enum.PartType.Block
                    local ray=workspace:Raycast(probe.Position+Vector3.xAxis*4,-Vector3.xAxis*8,filter)
                    assert((ray~=nil)==solid,class.." ray "..tostring(shape))
                    local q=p:GetClosestPointOnSurface(probe.Position)
                    assert(((q-probe.Position).Magnitude<.001)==solid,class.." closest")
                    assert((#workspace:GetPartsInPart(probe)>0)==solid,class.." target")
                    assert((#workspace:GetPartsInPart(p)>0)==solid,class.." source")
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn part_shape_wedges_use_the_same_mass_as_wedge_classes() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            local p=Instance.new("Part",workspace)
            p.Size=Vector3.new(3,4,6)
            local boxMass=p:GetMass()
            for i,class in {"WedgePart","CornerWedgePart"} do
                local ref=Instance.new(class,workspace)
                ref.Size=p.Size
                p.Shape=if i==1 then Enum.PartType.Wedge else Enum.PartType.CornerWedge
                assert(math.abs(p:GetMass()-boxMass/(i+1))<.001)
                assert(math.abs(p.AssemblyMass-ref.AssemblyMass)<.001)
                assert((p.CenterOfMass-ref.CenterOfMass).Magnitude<.001)
                assert((p.AssemblyCenterOfMass-ref.AssemblyCenterOfMass).Magnitude<.001)
                local torque=Vector3.new(3,5,7)
                p.AssemblyAngularVelocity=Vector3.zero
                p:ApplyAngularImpulse(torque)
                ref:ApplyAngularImpulse(torque)
                assert((p.AssemblyAngularVelocity-ref.AssemblyAngularVelocity).Magnitude<.001)
            end
            p.Shape=Enum.PartType.Block
            assert(math.abs(p.AssemblyMass-boxMass)<.001)
        "#).exec().unwrap();
    }

    #[test]
    fn mesh_inner_walls_separate_primitive_contacts_without_filling_gaps() {
        let (lua,_ctx,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            for i=1,72 do
                local dynamic=i>36
                local early=if i>54 then Instance.new("Part",workspace) else nil
                local frame=CFrame.new(0,i*40,0)*CFrame.Angles(0,if i%2==0 then .54 else 0,0)
                local model=Instance.new("Model")
                for _,x in {-3,3} do
                    local p=Instance.new("Part",model)
                    p.Anchored=true
                    p.Size=Vector3.new(2,6,6)
                    p.Position=Vector3.new(x,0,0)
                end
                local mesh=g:BakeToMeshAsync(model)
                mesh.Anchored=i<=18
                mesh.CFrame=frame
                mesh.Parent=workspace
                local body=early or Instance.new("Part",workspace)
                body.Shape=({Enum.PartType.Block,Enum.PartType.Wedge,Enum.PartType.Cylinder})[1+math.floor((i-1)/6)%3]
                body.Size=Vector3.one
                local x=({1.65,2.15,.5})[1+math.floor((i-1)/2)%3]
                body.CFrame=frame*CFrame.new(x,0,0)
                body.Anchored=not dynamic and not mesh.Anchored
                local moving=if mesh.Anchored then body else mesh
                local startA,startB=mesh.Position,body.Position
                workspace:StepPhysics(1/60,if dynamic then {mesh,body} else {moving})
                local p=mesh.CFrame:PointToObjectSpace(body.Position)
                assert((p-Vector3.new(math.min(x,1.5),0,0)).Magnitude<.005,i..": "..tostring(p))
                assert(moving.AssemblyLinearVelocity.Magnitude<.001)
                if dynamic then
                    local a,b=mesh.AssemblyMass,body.AssemblyMass
                    local shift=((mesh.Position-startA)*a+(body.Position-startB)*b)/(a+b)
                    assert(shift.Magnitude<.001,i..": center moved "..tostring(shift))
                    assert(body.AssemblyLinearVelocity.Magnitude<.001)
                    workspace:StepPhysics(1/60,{body,mesh})
                    assert((mesh.CFrame:PointToObjectSpace(body.Position)-p).Magnitude<.001,i..": drift")
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn embedded_primitives_exit_along_the_shallow_axis() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i=1,36 do
                local angle=if i<=18 then .51 else 0
                local frame=CFrame.new(0,i*40,0)*CFrame.Angles(0,angle,0)
                local wall=Instance.new("Part",workspace)
                wall.Anchored=true
                wall.Size=Vector3.new(2,8,8)
                wall.CFrame=frame
                local body=Instance.new("Part",workspace)
                local shape=({Enum.PartType.Block,Enum.PartType.Wedge,Enum.PartType.Cylinder})[1+math.floor((i-1)/6)%3]
                body.Shape=shape
                body.Size=Vector3.one
                local smooth=PhysicalProperties.new(1,0,0,1,1)
                body.CustomPhysicalProperties=smooth
                wall.CustomPhysicalProperties=smooth
                local x=if i%2==0 then .85 else 1.35
                body.CFrame=frame*CFrame.new(x,0,0)
                local speed=({0,6,-6})[1+(i-1)%3]
                body.AssemblyLinearVelocity=frame.RightVector*speed
                workspace:StepPhysics(1/60,{body})
                local p=frame:PointToObjectSpace(body.Position)
                assert(p.X>=1.499 and math.abs(p.Y)+math.abs(p.Z)<.005,i..": "..tostring(p))
                if speed>=0 then
                    assert(math.abs(p.X-1.5-speed/60)<.005,i..": "..tostring(p))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn fixed_balls_clear_moving_mesh_and_primitive_walls() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            for i=1,18 do
                local frame=CFrame.new(0,i*40,0)*CFrame.Angles(0,if i<=12 then .47 else 0,0)
                local wall=Instance.new("Part")
                wall.Size=Vector3.new(2,4,4)
                if i<=6 then
                    local model=Instance.new("Model")
                    wall.Anchored=true
                    wall.Parent=model
                    local other=wall:Clone()
                    other.Position=Vector3.new(-6,0,0)
                    other.Parent=model
                    wall=g:BakeToMeshAsync(model)
                    wall.CFrame=frame*CFrame.new(-3,0,0)
                else
                    wall.CFrame=frame
                end
                wall.Anchored=false
                wall.Parent=workspace
                local ball=Instance.new("Part")
                ball.Shape=Enum.PartType.Ball
                ball.Size=Vector3.one
                ball.Anchored=true
                local x=if i%2==0 then -.85 else -1.35
                ball.Position=frame:PointToWorldSpace(Vector3.new(x,0,0))
                ball.Parent=workspace
                local speed=({0,12,-12})[1+(i-1)%3]
                local start=wall.Position
                wall.AssemblyLinearVelocity=frame.RightVector*speed
                workspace:StepPhysics(1/60,{wall})
                local delta=frame:VectorToObjectSpace(wall.Position-start)
                local v=frame:VectorToObjectSpace(wall.AssemblyLinearVelocity)
                assert(delta.X>=1.499+x and math.abs(delta.Y)+math.abs(delta.Z)<.005,i..": "..tostring(delta))
                assert(v.X>-.001,i..": "..tostring(v))
                if speed>=0 then
                    assert(math.abs(v.X-speed)<.001 and math.abs(delta.X-1.5-x-speed/60)<.005,i)
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn embedded_balls_clear_fixed_surfaces_without_losing_outward_speed() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            for i=1,12 do
                local frame=CFrame.new(0,i*40,0)*CFrame.Angles(0,.47,0)
                local wall=Instance.new("Part")
                wall.Size=Vector3.new(2,4,4)
                wall.Anchored=true
                if i<=6 then
                    local model=Instance.new("Model")
                    wall.Parent=model
                    local other=wall:Clone()
                    other.Position=Vector3.new(-6,0,0)
                    other.Parent=model
                    wall=g:BakeToMeshAsync(model)
                    wall.Anchored=true
                    wall.CFrame=frame*CFrame.new(-3,0,0)
                else
                    wall.CFrame=frame
                end
                wall.Parent=workspace
                local ball=Instance.new("Part")
                ball.Shape=Enum.PartType.Ball
                ball.Size=Vector3.one
                ball.Position=frame:PointToWorldSpace(Vector3.new(if i%2==0 then -.85 else -1.35,0,0))
                ball.Parent=workspace
                local speed=({0,-12,12})[1+(i-1)%3]
                ball.AssemblyLinearVelocity=frame.RightVector*speed
                workspace:StepPhysics(1/60,{ball})
                local p=frame:PointToObjectSpace(ball.Position)
                local v=frame:VectorToObjectSpace(ball.AssemblyLinearVelocity)
                assert(p.X<=-1.499 and math.abs(p.Y)+math.abs(p.Z)<.005,i..": "..tostring(p))
                assert(v.X<.001,i..": "..tostring(v))
                if speed<=0 then
                    assert(math.abs(v.X-speed)<.001 and math.abs(p.X+1.5-speed/60)<.005,i)
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn balls_separate_from_inner_mesh_walls_along_the_surface_normal() {
        let (lua, _, _) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            for i=1,8 do
                local center=Vector3.yAxis*(i*40)
                local angle=if i>4 then .63 else 0
                local frame=CFrame.new(center)*CFrame.Angles(0,angle,0)
                local side=if i%2==0 then 1 else -1
                local ball=Instance.new("Part")
                if i%4<2 then ball.Parent=workspace end
                local model=Instance.new("Model")
                for _,x in {-3,3} do
                    local p=Instance.new("Part",model)
                    p.Anchored=true
                    p.Size=Vector3.new(2,4,4)
                    p.CFrame=CFrame.new(x,0,0)
                end
                local mesh=g:BakeToMeshAsync(model)
                mesh.CFrame=frame
                mesh.Anchored=false
                mesh.Parent=workspace
                ball.Shape=Enum.PartType.Ball
                ball.Size=Vector3.one
                local distance=if i%4<2 then 1.65 else 2.15
                ball.Position=frame:PointToWorldSpace(Vector3.new(side*distance,0,0))
                ball.Parent=workspace
                workspace:StepPhysics(1/60,{mesh,ball})
                local p=mesh.CFrame:PointToObjectSpace(ball.Position)
                assert(math.abs(p.X*side-1.5)<.005 and math.abs(p.Y)+math.abs(p.Z)<.005,
                    i..": "..tostring(p))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn rotating_mesh_pairs_only_hit_on_intersecting_arcs() {
        let (lua,_ctx,sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            hits={}
            for i=1,8 do
                local fixed=i<=4
                local sensor=i%4==3 or i%4==0
                local hit=i%2==0
                local center=Vector3.yAxis*(i*40)
                local function tips(radius,angle)
                    local model=Instance.new("Model")
                    for _,sign in {-1,1} do
                        local p=Instance.new("Part",model)
                        p.Anchored=true
                        p.Size=Vector3.one*.5
                        p.Position=center+Vector3.xAxis*radius*sign
                    end
                    local m=g:BakeToMeshAsync(model)
                    m.CFrame=CFrame.new(center)*CFrame.Angles(0,0,angle)
                    m.Parent=workspace
                    return m
                end
                local a=tips(4,0)
                local b=tips(if hit then 4 else 2,math.pi/4)
                a.Anchored=false
                b.Anchored=fixed
                b.CanCollide=not sensor
                a.Touched:Connect(function(p) if p==b then hits[i]=true end end)
                local omega=math.pi*30
                a.AssemblyAngularVelocity=Vector3.zAxis*omega
                if not fixed then b.AssemblyAngularVelocity=-Vector3.zAxis*omega*.5 end
                workspace:StepPhysics(1/60,if fixed then {a} else {a,b})
                if sensor or not hit then
                    assert(math.abs(a.AssemblyAngularVelocity.Z-omega)<.01,i..": false impulse")
                    assert(#a:GetTouchingParts()==0,i..": false endpoint")
                else
                    assert(a.AssemblyAngularVelocity.Z<omega-1,i..": missed hit")
                    if not fixed then assert(b.AssemblyAngularVelocity.Z> -omega*.5+1) end
                end
            end
        "#).exec().unwrap();
        let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(result.errors.is_empty());
        lua.load("for i=1,8 do assert((hits[i]==true)==(i%2==0),tostring(i)) end").exec().unwrap();
    }

    #[test]
    fn moving_mesh_pairs_keep_interleaved_gaps_open() {
        let (lua,_ctx,sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            hits={}
            for i=1,12 do
                local fixed=i<=4 or i==9 or i==10
                local sensor=i%4==3 or i%4==0
                if i>8 then sensor=true end
                local hit=i%2==0
                local function bars(xs,z)
                    local model=Instance.new("Model")
                    for _,x in xs do
                        local p=Instance.new("Part",model)
                        p.Anchored=true
                        p.Size=Vector3.new(1,2,1)
                        p.Position=Vector3.new(x,i*40,z)
                    end
                    local m=g:BakeToMeshAsync(model)
                    m.Parent=workspace
                    return m
                end
                local a=bars({-3,1},0)
                local b=bars(if hit then {-3,1} else {-1,3},5)
                a.Anchored=false
                b.Anchored=fixed
                b.CanCollide=not sensor
                a.Touched:Connect(function(p) if p==b then hits[i]=true end end)
                local speed=(if fixed then 300 else 180)+(if i>8 then 300 else 0)
                a.AssemblyLinearVelocity=Vector3.zAxis*speed
                if not fixed then b.AssemblyLinearVelocity=-Vector3.zAxis*120 end
                workspace:StepPhysics(1/60,if fixed then {a} else {a,b})
                if not hit or sensor then
                    assert(math.abs(a.Position.Z-speed/60)<.001,i..": "..tostring(a.Position))
                    assert(#a:GetTouchingParts()==(if hit and i<=8 then 1 else 0),"touch "..i)
                else
                    assert(a.AssemblyLinearVelocity.Z<speed-1,"miss "..i)
                    if not fixed then assert(b.AssemblyLinearVelocity.Z> -119) end
                end
            end
        "#).exec().unwrap();
        let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(result.errors.is_empty());
        lua.load("for i=1,12 do assert((hits[i]==true)==(i%2==0),tostring(i)) end").exec().unwrap();
    }

    #[test]
    fn moving_solids_exchange_momentum_only_at_mesh_material() {
        let (lua, _ctx, sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            hits={}
            for i,x in {0,4,0,4,0,4,0,4} do
                local center=Vector3.yAxis*(i*40)
                local model=Instance.new("Model")
                for _,dx in {-4,4} do
                    local p=Instance.new("Part",model)
                    p.Anchored=true
                    p.Size=Vector3.new(2,1,1)
                    p.Position=center+Vector3.xAxis*dx
                end
                local post=if i>4 then Instance.new("Part",workspace) else nil
                local mesh=g:BakeToMeshAsync(model)
                mesh.Anchored=false
                mesh.Parent=workspace
                post=post or Instance.new("Part",workspace)
                post.Size=Vector3.one*.5
                local spin=i%4==0 or i%4==3
                local offset=if spin then Vector3.new(1,1,0).Unit*x else Vector3.xAxis*x
                post.Position=center+offset+Vector3.zAxis*(if x==0 then 10 else 5)
                post.Touched:Connect(function(p) if p==mesh then hits[i]=true end end)
                mesh.AssemblyLinearVelocity=Vector3.zAxis*180
                post.AssemblyLinearVelocity=-Vector3.zAxis*420
                if spin then
                    mesh.AssemblyAngularVelocity=Vector3.zAxis*math.pi*30
                    if i>4 then post.AssemblyAngularVelocity=-Vector3.zAxis*30 end
                end
                local function momentum()
                    return mesh.AssemblyMass*mesh.AssemblyLinearVelocity+post.AssemblyMass*post.AssemblyLinearVelocity
                end
                local initial=momentum()
                workspace:StepPhysics(1/60,{post,mesh})
                if x==0 then
                    assert((post.AssemblyLinearVelocity+Vector3.zAxis*420).Magnitude<.01,i..": false impulse")
                    assert((post.Position-center-Vector3.zAxis*3).Magnitude<.001)
                    assert(#post:GetTouchingParts()==0)
                else
                    assert(post.AssemblyLinearVelocity.Z> -419,i..": missed impact")
                    assert(mesh.AssemblyLinearVelocity.Z<179.99,i..": no reaction")
                end
                assert((momentum()-initial).Magnitude<.05,i..": momentum")
            end
        "#).exec().unwrap();
        let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(result.errors.is_empty());
        lua.load("for i=1,8 do assert((hits[i]==true)==(i%2==0),tostring(i)) end").exec().unwrap();
    }

    #[test]
    fn moving_sensors_follow_relative_mesh_paths_and_final_overlaps() {
        let (lua, _ctx, sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            hits={}
            for i,x in {0,4,0,4,1,4,1,4} do
                local center=Vector3.yAxis*(i*40)
                local model=Instance.new("Model")
                for _,dx in {-4,4} do
                    local p=Instance.new("Part",model)
                    p.Anchored=true
                    p.Size=Vector3.new(2,1,1)
                    p.Position=center+Vector3.xAxis*dx
                end
                local mesh=g:BakeToMeshAsync(model)
                mesh.Anchored=false
                mesh.Parent=workspace
                local post=Instance.new("Part",workspace)
                post.Size=Vector3.one*.25
                mesh.CanCollide=i%4<=1
                post.CanCollide=not mesh.CanCollide
                local offset=if i>4 then Vector3.new(1,1,0).Unit*x else Vector3.xAxis*x
                post.Position=center+offset+Vector3.zAxis*5
                post.Touched:Connect(function(p) if p==mesh then hits[i]=true end end)
                mesh.AssemblyLinearVelocity=Vector3.zAxis*180
                post.AssemblyLinearVelocity=-Vector3.zAxis*(if i==3 or i==4 then 120 else 420)
                if i>4 then mesh.AssemblyAngularVelocity=Vector3.zAxis*math.pi*30 end
                workspace:StepPhysics(1/60,{post,mesh})
                assert(#post:GetTouchingParts()==(if i==4 then 1 else 0),"endpoint "..i)
            end
        "#).exec().unwrap();
        let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(result.errors.is_empty());
        lua.load("for i=1,8 do assert((hits[i]==true)==(i%2==0),tostring(i)) end").exec().unwrap();
    }

    #[test]
    fn rotating_mesh_distinguishes_inner_gap_from_swept_solid() {
        let (lua, _ctx, sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            hits={}
            for i,r in {1,4,1,4,1,4,1,4,1,4,1,4} do
                local center=Vector3.yAxis*(i*40)
                local model=Instance.new("Model")
                for _,x in {-4,4} do
                    local p=Instance.new("Part",model)
                    p.Anchored=true
                    p.Size=Vector3.new(2,.5,.5)
                    p.Position=center+Vector3.xAxis*x
                end
                local mesh=g:BakeToMeshAsync(model)
                mesh.Anchored=false
                mesh.Parent=workspace
                local root=mesh
                if i>4 then
                    root=Instance.new("Part",workspace)
                    root.Size=Vector3.one
                    root.Position=center+Vector3.zAxis*3
                    root.RootPriority=100
                    mesh.Massless=true
                    local weld=Instance.new("WeldConstraint",root)
                    weld.Part0=root; weld.Part1=mesh
                end
                local post=Instance.new("Part",workspace)
                post.Anchored=true
                post.CanCollide=i%4==1 or i%4==2
                post.Size=Vector3.one*.25
                local travel=if i>8 then Vector3.zAxis*6 else Vector3.zero
                post.Position=center+Vector3.new(1,1,0).Unit*r+travel*.5
                post.Touched:Connect(function(p) if p==mesh then hits[i]=true end end)
                local omega=Vector3.zAxis*math.pi*30
                root.AssemblyLinearVelocity=travel*60
                root.AssemblyAngularVelocity=omega
                workspace:StepPhysics(1/60,{root})
                if r==1 or not post.CanCollide then
                    assert((root.AssemblyAngularVelocity-omega).Magnitude<.01,i..": false impact")
                    assert((root.AssemblyLinearVelocity-travel*60).Magnitude<.01)
                else
                    assert((root.AssemblyLinearVelocity-travel*60).Magnitude>.1,i..": missed impact")
                end
            end
        "#).exec().unwrap();
        let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(result.errors.is_empty());
        lua.load("for i=1,12 do assert((hits[i]==true)==(i%2==0),tostring(i)) end").exec().unwrap();
    }

    #[test]
    fn welded_mesh_uses_member_pose_and_keeps_sibling_contacts() {
        let (lua,ctx,sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            hits={}
            for i,offset in {0,3,0,0,3} do
                local center=Vector3.yAxis*(i*40)
                local model=Instance.new("Model")
                for _,x in {-3,3} do
                    local tile=Instance.new("Part",model)
                    tile.Anchored=true
                    tile.Size=Vector3.new(2,4,2)
                    tile.Position=center+Vector3.xAxis*x
                end
                local mesh=g:BakeToMeshAsync(model)
                mesh.Anchored=false
                mesh.Massless=true
                mesh.Parent=workspace
                local root=Instance.new("Part",workspace)
                root.Size=Vector3.one*2
                root.CFrame=CFrame.new(center+Vector3.yAxis*8)*CFrame.Angles(0,.7,0)
                root.RootPriority=100
                local weld=Instance.new("WeldConstraint",root)
                weld.Part0=root; weld.Part1=mesh
                local post=Instance.new("Part",workspace)
                post.Anchored=true
                post.CanCollide=i<4
                post.Size=Vector3.one
                post.Position=center+Vector3.new(offset,if i==3 then 8 else 0,5)
                post.Touched:Connect(function(p)
                    if p==mesh or p==root then hits[i]=if p==root then "root" else "mesh" end
                end)
                root.AssemblyLinearVelocity=Vector3.zAxis*300
                workspace:StepPhysics(1/60,{root})
                if i==1 or i>=4 then
                    assert(math.abs(mesh.Position.Z-5)<.001,i..": "..tostring(mesh.Position))
                    if offset==0 then assert(#mesh:GetTouchingParts()==0) end
                else
                    assert(root.AssemblyLinearVelocity.Z<299,"missed welded hit "..i)
                end
            end
        "#).exec().unwrap();
        let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(result.errors.is_empty());
        lua.load("assert(not hits[1] and hits[2]=='mesh' and hits[3]=='root' and not hits[4] and hits[5]=='mesh')").exec().unwrap();
        drop(ctx);
    }

    #[test]
    fn model_move_to_respects_union_openings_in_either_order() {
        let (lua, _, _) = setup_world(vec![json!({
            "id":"union","class_name":"UnionOperation","name":"Union","parent":"ws",
            "properties":{"Anchored":true,"CanCollide":true,
                "Size":{"$vector3":[69.13855743408203,25.416210174560547,58.92287063598633]},
                "CFrame":{"$cframe":{"position":[0,40,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                "PhysicalConfigData":{"$bytes_hex":crate::physical_config::tests::HOUSE_HITBOX}}
        })]);
        lua.load(r#"
            local model=Instance.new("Model",workspace)
            local house=workspace.Union
            local post=Instance.new("Part",model)
            post.Anchored=true
            post.Size=Vector3.one
            model.PrimaryPart=post
            model:MoveTo(Vector3.new(25,31,20))
            assert(post.Position.Y==31,"garage opening blocked")
            model:MoveTo(Vector3.new(25,31,4))
            assert(post.Position.Y>31,"solid wall missed")
            post.Parent=workspace
            house.Parent=model
            model.PrimaryPart=house
            post.Position=Vector3.new(25,31,20)
            model:MoveTo(Vector3.new(0,40,0))
            assert(house.Position.Y==40,"moving garage opening blocked")
            post.Position=Vector3.new(25,31,4)
            model:MoveTo(Vector3.new(0,40,0))
            assert(house.Position.Y>40,"moving wall missed")
        "#).exec().unwrap();
    }

    #[test]
    fn moving_union_passes_over_fixed_parts_in_its_opening() {
        for (z,speed,sensor) in [(20,600,false),(20,60,false),(4,600,false),(20,600,true),(4,600,true)] {
            let (lua,ctx,sched)=setup_world(vec![json!({
                "id":"union","class_name":"UnionOperation","name":"Union","parent":"ws",
                "properties":{"Anchored":false,"CanCollide":true,"CanTouch":true,
                    "Size":{"$vector3":[69.13855743408203,25.416210174560547,58.92287063598633]},
                    "CFrame":{"$cframe":{"position":[0,40,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                    "PhysicalConfigData":{"$bytes_hex":crate::physical_config::tests::HOUSE_HITBOX}}
            })]);
            lua.globals().set("z",z).unwrap();
            lua.globals().set("speed",speed).unwrap();
            lua.globals().set("sensor",sensor).unwrap();
            lua.load(r#"
                workspace.Gravity=0
                local body=workspace.Union
                local post=Instance.new("Part",workspace)
                post.Anchored=true
                post.Size=Vector3.one*2
                post.Position=Vector3.new(if speed==60 then 36 else 40,31,z)
                post.CanCollide=not sensor
                hits=0
                body.Touched:Connect(function(p) if p==post then hits+=1 end end)
                body.AssemblyLinearVelocity=Vector3.xAxis*speed
                workspace:StepPhysics(1/60,{body})
                if z==20 or sensor then
                    assert(math.abs(body.Position.X-speed/60)<.001,tostring(body.Position))
                    if z==20 then assert(#body:GetTouchingParts()==0) end
                else
                    assert(body.AssemblyLinearVelocity.X<speed-1,"missed solid")
                end
            "#).exec().unwrap();
            let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
            assert!(result.errors.is_empty());
            lua.load("assert(hits==(if z==20 then 0 else 1),tostring(hits))").exec().unwrap();
            drop(ctx);
        }
    }

    #[test]
    fn replicated_union_supports_flat_impacts_and_keeps_its_notch_open() {
        let (lua, _world, sched) = setup_world(vec![json!({
            "id":"union","class_name":"UnionOperation","name":"Union","parent":"ws",
            "properties":{"Anchored":true,"CanCollide":true,"CanTouch":true,
                "Size":{"$vector3":[69.13855743408203,25.416210174560547,58.92287063598633]},
                "CFrame":{"$cframe":{"position":[0,40,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                "PhysicalConfigData":{"$bytes_hex":crate::physical_config::tests::HOUSE_HITBOX}}
        })]);
        lua.load(r#"
            workspace.Gravity=0
            local material=PhysicalProperties.new(1,0,1)
            workspace.Union.CustomPhysicalProperties=material
            for i,z in {4,20} do
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(40,31,z)
                p.CustomPhysicalProperties=material
                p.AssemblyLinearVelocity=-Vector3.xAxis*600
                if i==1 then p:BindToCollisionSummaries(function(rows) unionArea=rows[1].Area end) end
                workspace:StepPhysics(1/60,{p})
                local expected=if i==1 then 600 else -600
                assert(math.abs(p.AssemblyLinearVelocity.X-expected)<.1,i..": "..tostring(p.AssemblyLinearVelocity))
                assert(p.AssemblyAngularVelocity.Magnitude<.1,tostring(p.AssemblyAngularVelocity))
            end
        "#).exec().unwrap();
        let result = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
        assert!(result.errors.is_empty());
        lua.load("assert(unionArea and math.abs(unionArea-4)<.001,tostring(unionArea))").exec().unwrap();
    }

    #[test]
    fn tilted_edges_share_mesh_support_across_gaps() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            for i,class in {"Part","WedgePart","Part","WedgePart"} do
                local center=Vector3.yAxis*(i*40)
                local model=Instance.new("Model")
                for _,x in (if i<=2 then {-3,3} else {3,-3}) do
                    local p=Instance.new("Part",model)
                    p.Anchored=true
                    p.Size=Vector3.new(2,12,1)
                    p.Position=center+Vector3.new(x,0,4.5)
                end
                local mesh=g:BakeToMeshAsync(model)
                mesh.Parent=workspace
                mesh.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                local body=Instance.new(class,workspace)
                body.Size=Vector3.new(10,2,2)
                body.CFrame=CFrame.new(center)*CFrame.Angles(-math.pi/4,0,0)
                body.CustomPhysicalProperties=mesh.CustomPhysicalProperties
                body.AssemblyLinearVelocity=Vector3.zAxis*360
                workspace:StepPhysics(1/60,{body})
                local v,w=body.AssemblyLinearVelocity,body.AssemblyAngularVelocity
                assert((v+Vector3.zAxis*360).Magnitude<.1,i..": "..tostring(v))
                assert(w.Magnitude<.1,i..": "..tostring(w))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn cylinder_side_rebounds_across_disconnected_mesh_strips() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            for i,spin in {0,30,0,30} do
                local center=Vector3.yAxis*(i*40)
                local model=Instance.new("Model")
                local function strip(x,width)
                    local p=Instance.new("Part",model)
                    p.Anchored=true
                    p.Size=Vector3.new(width,12,1)
                    p.Position=center+Vector3.new(x,0,4.5)
                end
                if i<=2 then
                    strip(-3,2)
                    strip(3,2)
                else
                    strip(-3,2)
                    strip(10,2)
                end
                local mesh=g:BakeToMeshAsync(model)
                mesh.Parent=workspace
                mesh.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                local roller=Instance.new("Part",workspace)
                roller.Shape=Enum.PartType.Cylinder
                roller.Size=Vector3.new(10,2,2)
                roller.Position=center
                roller.CustomPhysicalProperties=mesh.CustomPhysicalProperties
                roller.AssemblyLinearVelocity=Vector3.zAxis*360
                roller.AssemblyAngularVelocity=Vector3.xAxis*spin
                workspace:StepPhysics(1/60,{roller})
                local v,w=roller.AssemblyLinearVelocity,roller.AssemblyAngularVelocity
                if i<=2 then
                    assert((v+Vector3.zAxis*360).Magnitude<.1,i..": "..tostring(v))
                    assert((w-Vector3.xAxis*spin).Magnitude<.1,tostring(w))
                else
                    assert(w.Y< -10 and v.Z> -350,i..": "..tostring(w))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn triangular_sides_and_cylinder_caps_report_mesh_contact_area() {
        let (lua, _world, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            areas={}
            for i,class in {"WedgePart","CornerWedgePart","Part","Part"} do
                local center=Vector3.yAxis*(i*40)
                local model=Instance.new("Model")
                for _,z in {-5,5} do
                    local tile=Instance.new("Part",model)
                    tile.Anchored=true
                    tile.Size=Vector3.new(1,20,10)
                    tile.Position=center+Vector3.new(4.5,0,z)
                end
                local wall=g:BakeToMeshAsync(model)
                wall.Parent=workspace
                wall.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                local body=Instance.new(class,workspace)
                if i>=3 then body.Shape=Enum.PartType.Cylinder end
                body.CustomPhysicalProperties=wall.CustomPhysicalProperties
                body.Size=Vector3.one*2
                body.Position=center
                body:BindToCollisionSummaries(function(rows) areas[i]=rows[1].Area end)
                body.AssemblyLinearVelocity=Vector3.xAxis*360
                if i==4 then body.AssemblyAngularVelocity=Vector3.xAxis*30 end
                workspace:StepPhysics(1/60,{body})
                local v=body.AssemblyLinearVelocity
                if i==2 then
                    -- The triangular face centroid is offset from the pyramid's mass center.
                    local plain=Instance.new("Part",workspace)
                    plain.Anchored=true
                    plain.Size=Vector3.new(1,20,20)
                    plain.Position=center+Vector3.new(4.5,0,40)
                    plain.CustomPhysicalProperties=wall.CustomPhysicalProperties
                    local control=Instance.new(class,workspace)
                    control.CustomPhysicalProperties=wall.CustomPhysicalProperties
                    control.Size=body.Size
                    control.Position=center+Vector3.zAxis*40
                    control.AssemblyLinearVelocity=Vector3.xAxis*360
                    workspace:StepPhysics(1/60,{control})
                    assert((control.AssemblyLinearVelocity-v).Magnitude<.1,tostring(control.AssemblyLinearVelocity))
                    assert((control.AssemblyAngularVelocity-body.AssemblyAngularVelocity).Magnitude<.1)
                else
                    assert(math.abs(v.X+360)<.1,i..": "..tostring(v))
                end
            end
        "#).exec().unwrap();
        let result = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
        assert!(result.errors.is_empty());
        lua.load(r#"
            for i,expected in {2,2,math.pi,math.pi} do
                assert(areas[i] and math.abs(areas[i]-expected)<.001,i..": "..tostring(areas[i]))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn spinning_box_bounces_at_mesh_patch_centroid_regardless_of_tiling() {
        let (lua, _world, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            areas={}
            for i,tiles in {1,2,3,2} do
                local center=Vector3.yAxis*(i*40)
                local model=Instance.new("Model")
                for j=1,tiles do
                    local tile=Instance.new("Part",model)
                    tile.Anchored=true
                    local width=30/tiles
                    -- Two disconnected patches, separated by a two-stud gap.
                    local gap=if i==4 then 1 else 0
                    tile.Size=Vector3.new(width-gap,30,.25)
                    tile.Position=center+Vector3.new((j-.5)*width-15+gap*(j-1.5),0,2.25)
                end
                local wall=g:BakeToMeshAsync(model)
                wall.Parent=workspace
                wall.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                local beam=Instance.new("Part",workspace)
                beam.CustomPhysicalProperties=wall.CustomPhysicalProperties
                beam.Size=Vector3.new(12,.25,.25)
                beam.Position=center
                beam:BindToCollisionSummaries(function(rows) areas[i]=rows[1].Area end)
                beam.AssemblyLinearVelocity=Vector3.zAxis*240
                local spin=if i==4 then Vector3.zero else Vector3.zAxis*math.pi*30
                beam.AssemblyAngularVelocity=spin
                workspace:StepPhysics(1/60,{beam})
                local w=beam.AssemblyAngularVelocity
                assert(math.abs(beam.AssemblyLinearVelocity.Z+240)<.01,tostring(beam.AssemblyLinearVelocity))
                assert((w-spin).Magnitude<.01,tostring(w))
                assert(math.abs(beam.Position.Z)<.001,tostring(beam.Position))
            end
        "#).exec().unwrap();
        let result = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
        assert!(result.errors.is_empty());
        lua.load(r#"
            for i,expected in {3,3,3,2.5} do
                assert(math.abs(areas[i]-expected)<.001,tostring(areas[i]))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn spinner_keeps_turning_after_bouncing_with_or_without_neighbors() {
        let (lua, _world, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            spinHits={}
            for i,alone in {false,true,false,true} do
                local center=Vector3.new(0,i*40,0)
                local function part(size,offset)
                    local p=Instance.new("Part",workspace)
                    p.Size=size
                    p.Position=center+offset
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    return p
                end
                local tiles=if i<=2 then 1 else 2
                for j=1,tiles do
                    local width=30/tiles
                    local wall=part(Vector3.new(width,30,.25),Vector3.new((j-.5)*width-15,0,2.25))
                    wall.Anchored=true
                end
                local beam=part(Vector3.new(12,.25,.25),Vector3.zero)
                beam:BindToCollisionSummaries(function(rows) spinHits[i]=rows end)
                beam.AssemblyLinearVelocity=Vector3.zAxis*240
                beam.AssemblyAngularVelocity=Vector3.zAxis*math.pi*30
                local bodies={beam}
                if not alone then table.insert(bodies,part(Vector3.one,Vector3.xAxis*30)) end
                workspace:StepPhysics(1/60,bodies)
                assert(math.abs(beam.Position.Z)<.001,tostring(beam.Position))
                assert(math.abs(beam.AssemblyLinearVelocity.Z+240)<.01)
                assert(beam.CFrame.RightVector.Y>.999,tostring(beam.CFrame.RightVector))
            end
        "#).exec().unwrap();
        let result = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
        assert!(result.errors.is_empty());
        lua.load(r#"
            for i=1,4 do
                local rows=spinHits[i]
                assert(#rows==(if i<=2 then 1 else 2),tostring(#rows))
                local area=0
                for _,row in rows do area+=row.Area end
                assert(math.abs(area-3)<.001,tostring(area))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn spinning_beam_orders_wall_and_dynamic_contacts() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,wallZ in {1.25,3.5,3.5} do
                local center=Vector3.new(0,i*40,0)
                local function part(size,offset)
                    local p=Instance.new("Part",workspace)
                    p.Size=size
                    p.Position=center+offset
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    return p
                end
                local wall=part(Vector3.new(40,40,.25),Vector3.zAxis*wallZ)
                wall.Anchored=true
                local beam=part(Vector3.new(12,.25,.25),Vector3.zero)
                -- Span the beam's full thickness so the side impulse does
                -- not tip it out of plane before its flat wall rebound.
                local target=part(Vector3.new(.2,.2,if i==3 then .2 else .8),Vector3.new(3,3,2))
                beam.AssemblyLinearVelocity=Vector3.zAxis*240
                beam.AssemblyAngularVelocity=Vector3.zAxis*math.pi*30
                workspace:StepPhysics(1/60,{beam,target})
                local v=target.AssemblyLinearVelocity
                if i==1 then
                    assert(v.Magnitude<.001,tostring(v))
                else
                    assert(v.X< -1 and v.Y>1,tostring(v))
                end
                if i==3 then
                    local r=beam.CFrame
                    local extent=6*math.abs(r.RightVector.Z)+.125*(math.abs(r.UpVector.Z)+math.abs(r.LookVector.Z))
                    assert(beam.Position.Z+extent<=wallZ-.125+.002,tostring(beam.Position.Z+extent))
                else
                    assert(beam.AssemblyLinearVelocity.Z< -200,tostring(beam.AssemblyLinearVelocity))
                    assert(math.abs(beam.Position.Z-(2*(wallZ-.25)-4))<.01,tostring(beam.Position))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn separating_welded_bar_can_swing_back_into_initial_contact() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local center=Vector3.yAxis*30
            local function part(size,pos)
                local p=Instance.new("Part",workspace)
                p.Size=size
                p.Position=center+pos
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,.5)
                return p
            end
            local bar=part(Vector3.new(8,.5,.5),Vector3.zero)
            local hub=part(Vector3.one*.5,Vector3.zero)
            local weld=Instance.new("WeldConstraint",bar)
            weld.Part0=bar; weld.Part1=hub
            local target=part(Vector3.one*.5,Vector3.new(3,-.49,0))
            target.Shape=Enum.PartType.Ball
            bar.AssemblyAngularVelocity=Vector3.zAxis*(60*math.pi)
            workspace:StepPhysics(1/60,{bar,target})
            assert(target.AssemblyLinearVelocity.Magnitude>100,tostring(target.AssemblyLinearVelocity))
            assert(target.Position.X>3,tostring(target.Position))
        "#).exec().unwrap();
    }

    #[test]
    fn spinning_weld_strikes_dynamic_parts_with_member_filters() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,filtered in {true,false,false,false} do
                local center=Vector3.new(0,i*40,0)
                local function cube(offset)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*.5
                    p.Position=center+offset
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    return p
                end
                local a=cube(-Vector3.xAxis*math.sqrt(18))
                local b=cube(Vector3.xAxis*math.sqrt(18))
                local weld=Instance.new("WeldConstraint",a)
                weld.Part0=a;weld.Part1=b
                local target=cube(Vector3.new(3,3,0))
                local partner
                if i==4 then
                    partner=cube(Vector3.new(3,3,3))
                    local link=Instance.new("WeldConstraint",target)
                    link.Part0=target;link.Part1=partner
                    target.AssemblyAngularVelocity=-Vector3.zAxis*30
                end
                local ignore=Instance.new("NoCollisionConstraint",target)
                ignore.Part0=target;ignore.Part1=if filtered then b else a
                local drift=if i==3 then Vector3.zAxis*120 else Vector3.zero
                target.AssemblyLinearVelocity=drift
                a.AssemblyAngularVelocity=Vector3.zAxis*math.pi*30
                a.AssemblyLinearVelocity=drift
                workspace:StepPhysics(1/60,if i==3 then {target,a} else {a,target})
                local recoil=target.AssemblyLinearVelocity-drift
                if filtered then
                    assert(recoil.Magnitude<.001 and b.Position.Y>center.Y+4)
                else
                    assert(recoil.Magnitude>10,tostring(recoil))
                    local ratio=if partner then 1 else 2
                    assert((recoil+ratio*(a.AssemblyLinearVelocity-drift)).Magnitude<.002)
                    if partner then
                        assert(math.abs((partner.Position-target.Position).Magnitude-3)<.001)
                    end
                end
                assert(math.abs((a.Position-b.Position).Magnitude-2*math.sqrt(18))<.001)
            end
        "#).exec().unwrap();
    }

    #[test]
    fn spinning_dynamic_pair_transfers_momentum_mid_step() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,hit in {true,false,true} do
                local center=Vector3.new(0,i*40,0)
                if i==3 then
                    -- Inside the conservative sweep bounds but outside both actual paths.
                    local wall=Instance.new("Part",workspace)
                    wall.Anchored=true
                    wall.Size=Vector3.new(50,50,.2)
                    wall.Position=center+Vector3.zAxis*9
                end
                local function part(size,pos,v,w)
                    local p=Instance.new("Part",workspace)
                    p.Size=size
                    p.Position=center+pos
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    p.AssemblyLinearVelocity=Vector3.zAxis*v
                    p.AssemblyAngularVelocity=Vector3.zAxis*w
                    return p
                end
                local beam=part(Vector3.new(12,.25,.25),Vector3.zero,120,math.pi*30)
                local box=part(Vector3.one*.5,if hit then Vector3.new(3,3,2) else Vector3.new(0,4,2),-120,-20)
                local function momentum()
                    return beam.AssemblyLinearVelocity*beam.Mass+box.AssemblyLinearVelocity*box.Mass
                end
                local before=momentum()
                workspace:StepPhysics(1/60,{beam,box})
                local v=box.AssemblyLinearVelocity
                if hit then
                    assert((v+Vector3.zAxis*120).Magnitude>10,tostring(v))
                    assert((momentum()-before).Magnitude<.002,tostring(momentum()))
                else
                    assert((v+Vector3.zAxis*120).Magnitude<.001,tostring(v))
                    assert(beam.CFrame.RightVector.Y>.999)
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn translating_spinning_beam_uses_the_pose_at_crossing() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,offset in {Vector3.new(3,3,2),Vector3.new(0,4,2),Vector3.new(3,3,2.22)} do
                local center=Vector3.new(0,i*40,0)
                local post=Instance.new("Part",workspace)
                post.Anchored=true
                post.Size=Vector3.one*.2
                post.Position=center+offset
                local beam=Instance.new("Part",workspace)
                beam.Size=Vector3.new(12,.25,.25)
                beam.Position=center
                post.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                beam.CustomPhysicalProperties=post.CustomPhysicalProperties
                beam.AssemblyAngularVelocity=Vector3.zAxis*(math.pi*30)
                beam.AssemblyLinearVelocity=Vector3.zAxis*240
                workspace:StepPhysics(1/60,{beam})
                local v=beam.AssemblyLinearVelocity
                if i==1 then
                    -- Side hit: no friction, so axial travel is unchanged.
                    assert(v.X>1 and v.Y< -1 and math.abs(v.Z-240)<.001,tostring(v))
                    assert(math.abs(beam.Position.Z-4)<.001,tostring(beam.Position))
                    local remaining=beam.Position.X/v.X
                    assert(remaining>1/120 and remaining<.01, tostring(remaining))
                elseif i==3 then
                    -- Later contact on the leading Z face.
                    assert(v.Z<230 and beam.Position.Z<4,tostring(v))
                    assert(math.abs(beam.Position.Z-(1.995+v.Z*(4-1.995)/240))<.002,tostring(beam.Position))
                else
                    assert((v-Vector3.zAxis*240).Magnitude<.001,tostring(v))
                    assert(math.abs(beam.Position.Z-4)<.001 and beam.CFrame.RightVector.Y>.999)
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn rotating_beam_hits_a_post_between_clear_poses() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,hit in {false,true} do
                local center=Vector3.new(0,i*40,0)
                local post=Instance.new("Part",workspace)
                post.Anchored=true
                post.Size=Vector3.one*.2
                post.Position=center+Vector3.new(3,3,if hit then 0 else .5)
                local beam=Instance.new("Part",workspace)
                beam.Size=Vector3.new(12,.25,.25)
                beam.Position=center
                post.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                beam.CustomPhysicalProperties=post.CustomPhysicalProperties
                local speed=math.pi*30
                beam.AssemblyAngularVelocity=Vector3.zAxis*speed
                workspace:StepPhysics(1/60,{beam})
                local v=beam.AssemblyLinearVelocity
                if hit then
                    assert(v.X>1 and v.Y< -1,tostring(v))
                    assert(beam.AssemblyAngularVelocity.Z<speed*.9)
                else
                    assert(v.Magnitude<.001 and beam.CFrame.RightVector.Y>.999)
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn rotating_weld_checks_the_striking_members_collision_filter() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            for i,filtered in {true,false} do
                local center=Vector3.new(0,i*40,0)
                local post=Instance.new("Part",workspace)
                post.Anchored=true
                post.Size=Vector3.one*.2
                post.Position=center+Vector3.new(3,3,0)
                local function tip(x)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*.5
                    p.Position=center+Vector3.xAxis*x
                    return p
                end
                local a,b=tip(-math.sqrt(18)),tip(math.sqrt(18))
                local weld=Instance.new("WeldConstraint",a)
                weld.Part0=a;weld.Part1=b
                local ignore=Instance.new("NoCollisionConstraint",post)
                ignore.Part0=post;ignore.Part1=if filtered then b else a
                a.AssemblyAngularVelocity=Vector3.zAxis*math.pi*30
                workspace:StepPhysics(1/60,{a})
                local v=a.AssemblyLinearVelocity
                if filtered then
                    assert(v.Magnitude<.001 and b.Position.Y>center.Y+4,tostring(b.Position))
                else
                    assert(v.Magnitude>1,tostring(v))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn slow_welded_parts_slide_along_anchored_slopes() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local props=PhysicalProperties.new(1,0,0)
            for i,class in {"WedgePart","Part"} do
                local ramp=Instance.new(class,workspace)
                ramp.Anchored=true
                ramp.CustomPhysicalProperties=props
                ramp.Size=if i==1 then Vector3.one*20 else Vector3.new(20,2,20)
                ramp.CFrame=CFrame.new(0,i*50,0)*CFrame.Angles(if i==1 then 0 else -math.pi/4,0,0)
                local n=Vector3.new(0,1,-1).Unit
                local center=ramp.Position+n*(if i==1 then 1 else 2)
                local function box(x)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*2
                    p.CustomPhysicalProperties=props
                    local pos=center+Vector3.xAxis*x
                    p.CFrame=CFrame.lookAt(pos,pos-n)
                    return p
                end
                local a,b=box(-2),box(2)
                local weld=Instance.new("WeldConstraint",a)
                weld.Part0=a;weld.Part1=b
                a.AssemblyLinearVelocity=-Vector3.yAxis*12
                workspace:StepPhysics(1/60,{a})
                local tangent=Vector3.new(0,-6,-6)
                assert((a.AssemblyLinearVelocity-tangent).Magnitude<.01,i..": "..tostring(a.AssemblyLinearVelocity))
                assert(((a.Position+b.Position)/2-center-tangent/60).Magnitude<.002)
                assert(a.AssemblyAngularVelocity.Magnitude<.01,tostring(a.AssemblyAngularVelocity))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn slow_welded_contacts_separate_along_the_actual_ramp_normal() {
        let (lua, _world, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            reports={}
            for i,shape in {Enum.PartType.Block,Enum.PartType.Ball,Enum.PartType.Cylinder} do
                local ramp=Instance.new("WedgePart",workspace)
                ramp.Size=Vector3.one*10
                ramp.CFrame=CFrame.new(0,i*50,0)*CFrame.Angles(0,.4,0)
                local n=ramp.CFrame:VectorToWorldSpace(Vector3.new(0,1,-1).Unit)
                local root=Instance.new("Part",workspace)
                root.RootPriority=100
                root.CanCollide=false
                root.Position=ramp.Position+5*n
                local foot=Instance.new("Part",workspace)
                foot.Shape=shape
                foot.Size=Vector3.one*2
                foot.CFrame=CFrame.lookAt(ramp.Position+.9*n,ramp.Position)
                local weld=Instance.new("WeldConstraint",root)
                weld.Part0=root; weld.Part1=foot
                foot:BindToCollisionSummaries(function(rows)
                    reports[i]=rows[1].Part1==ramp and (rows[1].Normal-n).Magnitude<.001
                end)
                workspace:StepPhysics(1/240,{root,ramp})
                assert((foot.Position-ramp.Position-n).Magnitude<.001,i..": "..tostring(foot.Position-ramp.Position))
            end
        "#).exec().unwrap();
        let report=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(report.errors.is_empty());
        lua.load("assert(reports[1] and reports[2] and reports[3])").exec().unwrap();
    }

    #[test]
    fn fast_welded_boxes_follow_anchored_ramp_normal() {
        let (lua, _world, _sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local props=PhysicalProperties.new(1,0,1)
            local ramp=Instance.new("WedgePart",workspace)
            ramp.Anchored=true
            ramp.Size=Vector3.one*20
            ramp.Position=Vector3.yAxis*50
            ramp.CustomPhysicalProperties=props
            local n=Vector3.new(0,1,-1).Unit
            local function box(x)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one
                p.CustomPhysicalProperties=props
                local center=ramp.Position+Vector3.xAxis*x
                p.CFrame=CFrame.lookAt(center+n*6,center)
                return p
            end
            local a,b=box(-2),box(2)
            local weld=Instance.new("WeldConstraint",a)
            weld.Part0=a;weld.Part1=b
            a.AssemblyLinearVelocity=-720*n
            workspace:StepPhysics(1/60,{a})
            assert((a.AssemblyLinearVelocity-720*n).Magnitude<.02,tostring(a.AssemblyLinearVelocity))
            assert(a.AssemblyAngularVelocity.Magnitude<.02,tostring(a.AssemblyAngularVelocity))
            assert(math.abs((a.Position-ramp.Position):Dot(n)-7)<.002,tostring(a.Position))
        "#).exec().unwrap();
    }

    #[test]
    fn welded_impacts_use_the_struck_member_and_remaining_flight_time() {
        let (lua, _world, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            touched={}
            rootHits={}
            for i=1,4 do
                local function part(x,y)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one
                    p.Position=Vector3.new(x,40*i+y,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    return p
                end
                local root,wing=part(-6,2),part(-6,-2)
                root.RootPriority=100
                local weld=Instance.new("WeldConstraint",root)
                weld.Part0=root;weld.Part1=wing
                local wall=part(0,if i==2 or i==4 then -2 else 0)
                wall.Anchored=true
                if i==1 then wall.Size=Vector3.new(1,10,10) end
                wing:BindToCollisionSummaries(function(rows)
                    touched[i]=rows[1].Part1==wall
                end)
                root:BindToCollisionSummaries(function(rows)
                    rootHits[i]=rows[1].Part1==wall
                end)
                root.AssemblyLinearVelocity=720*Vector3.xAxis
                workspace:StepPhysics(if i==4 then 1/90 else 1/60,{root})
                if i==1 then
                    assert(math.abs(root.Position.X+8)<.01,tostring(root.Position))
                    assert(root.AssemblyAngularVelocity.Magnitude<.01)
                elseif i==2 then
                    -- The upper member swings into the post on the return
                    -- arc, reversing the initial clockwise spin.
                    assert(root.AssemblyAngularVelocity.Z>1,tostring(root.AssemblyAngularVelocity))
                elseif i==4 then
                    -- Stop before the second hit to isolate the first impulse.
                    assert(root.AssemblyAngularVelocity.Z< -1,tostring(root.AssemblyAngularVelocity))
                else
                    assert(math.abs(root.Position.X-6)<.01)
                end
            end
        "#).exec().unwrap();
        let report=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(report.errors.is_empty());
        lua.load("assert(touched[1] and touched[2] and not touched[3])").exec().unwrap();
        lua.load("assert(touched[4] and rootHits[2] and not rootHits[4])").exec().unwrap();
    }

    #[test]
    fn welded_pairs_balance_simultaneous_impacts_and_report_both_members() {
        let (lua, _world, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function pair(x)
                local root,wing=Instance.new("Part",workspace),Instance.new("Part",workspace)
                for i,p in {root,wing} do
                    p.Size=Vector3.one
                    p.Position=Vector3.new(x,40+i*3,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                end
                local weld=Instance.new("WeldConstraint",root)
                weld.Part0=root;weld.Part1=wing
                root.AssemblyLinearVelocity=Vector3.xAxis*(-x*240)
                return {root,wing}
            end
            local a,b=pair(-4),pair(4)
            matched={}
            for i,p in a do
                p:BindToCollisionSummaries(function(rows) matched[i]=rows[1].Part1==b[i] end)
            end
            workspace:StepPhysics(1/60)
            for _,p in a do
                assert(p.AssemblyAngularVelocity.Magnitude<.01,tostring(p.AssemblyAngularVelocity))
                assert(math.abs(p.AssemblyLinearVelocity.X+960)<.01)
                assert(math.abs(p.Position.X+13)<.01)
            end
        "#).exec().unwrap();
        let report = scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(report.errors.is_empty());
        lua.load("assert(matched[1] and matched[2])").exec().unwrap();
    }

    #[test]
    fn fast_welded_members_rebound_without_filling_the_gap() {
        let (lua, _world, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            hits={}
            for i,shape in {Enum.PartType.Block,Enum.PartType.Ball,Enum.PartType.Block} do
                local function part(x,y)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one
                    p.Position=Vector3.new(x,40*i+y,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    return p
                end
                local root=part(-4,4)
                root.RootPriority=100
                root.CanCollide=false
                local wing=part(-4,0)
                local weld=Instance.new("WeldConstraint",root)
                weld.Part0=root;weld.Part1=wing
                local target=part(4,if i==3 then 2 else 0)
                target.Shape=shape
                wing:BindToCollisionSummaries(function(rows)
                    hits[i]=rows[1].Part1==target
                end)
                root.AssemblyLinearVelocity=Vector3.xAxis*960
                target.AssemblyLinearVelocity=-Vector3.xAxis*960
                workspace:StepPhysics(1/60,{root,target})
                if i==3 then
                    assert(math.abs(target.Position.X+12)<.01)
                else
                    assert(target.AssemblyLinearVelocity.X>0,tostring(target.AssemblyLinearVelocity))
                    assert(root.AssemblyAngularVelocity.Z< -1,tostring(root.AssemblyAngularVelocity))
                end
            end
        "#).exec().unwrap();
        let report = scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(report.errors.is_empty());
        lua.load("assert(hits[1] and hits[2] and not hits[3])").exec().unwrap();
    }

    #[test]
    fn welded_follower_can_pass_a_curved_corner_but_stops_at_the_center() {
        let (lua,_world,_sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local ball=Instance.new("Part",workspace)
            ball.Anchored=true;ball.Shape=Enum.PartType.Ball
            ball.Size=Vector3.one*6;ball.CFrame=CFrame.new(0,30,0)
            for i=1,2 do
                local root=Instance.new("Part",workspace)
                root.RootPriority=100;root.CFrame=CFrame.new(-5,40+i*10,0)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*0.4
                p.CFrame=CFrame.new(-5,30+2.8*(i-1),2.8*(i-1))
                local weld=Instance.new("WeldConstraint")
                weld.Part0=root; weld.Part1=p; weld.Parent=root
                root.AssemblyLinearVelocity=Vector3.new(600,0,0)
                workspace:StepPhysics(1/60,{root})
                assert(math.abs(p.Position.X-root.Position.X)<0.01)
                if i==1 then
                    assert(math.abs(p.Position.X+3.2)<0.05,tostring(p.Position))
                else
                    assert(p.Position.X>4.99,tostring(p.Position))
                end
                root:Destroy();p:Destroy()
            end
        "#).exec().unwrap()
    }

    #[test]
    fn fast_sensors_ignore_the_empty_corners_of_curved_parts() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local ball=Instance.new("Part",workspace)
            ball.Anchored=true;ball.Shape=Enum.PartType.Ball
            ball.Size=Vector3.one*6;ball.CFrame=CFrame.new(0,30,0)
            hits={}
            for i=1,2 do
                local p=Instance.new("Part",workspace)
                p.CanCollide=false;p.Size=Vector3.one*0.4
                p.CFrame=CFrame.new(-5,30+2.8*(i-1),2.8*(i-1))
                p.AssemblyLinearVelocity=Vector3.new(600,0,0)
                p.Touched:Connect(function(target)
                    if target==ball then table.insert(hits,i) end
                end)
            end
            workspace:StepPhysics(1/60)
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        lua.load("assert(table.concat(hits,',')=='1',table.concat(hits,','))").exec().unwrap();
    }

    #[test]
    fn group_masks_filter_fixed_dynamic_and_sensor_contacts() {
        for filtered in [true,false] {
        let (lua, ctx, sched) = setup_world(Vec::new());
        world::set_engine_property(&ctx,"ws","CollisionGroups",json!("Default^0^1\\Ghost^1^2"),None).unwrap();
        world::set_engine_property(&ctx,"ws","TouchesUseCollisionGroups",json!(filtered),None).unwrap();
        lua.load(r#"
            workspace.Gravity=0
            hits={}
            for i=1,4 do
                local function cube(x)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one
                    p.Position=Vector3.new(x,40*i,0)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    return p
                end
                local a,b=cube(-4),cube(0)
                a.CollisionGroup="Ghost"
                if i==4 then b.CollisionGroup="Ghost" end
                b.Anchored=i~=2
                b.CanCollide=i~=3
                a.Touched:Connect(function(other) if other==b then table.insert(hits,i) end end)
                a.AssemblyLinearVelocity=Vector3.xAxis*480
                workspace:StepPhysics(1/60,if i==2 then {a,b} else {a})
                if i==4 then
                    assert(a.AssemblyLinearVelocity.X< -470)
                else
                    assert(math.abs(a.Position.X-4)<.01,i..": "..tostring(a.Position))
                end
                a.AssemblyLinearVelocity=Vector3.zero
            end
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        let expected=if filtered {"4"} else {"1,2,3,4"};
        let result:String=lua.load("table.sort(hits) return table.concat(hits,',')").eval().unwrap();
        assert_eq!(result,expected);
        }
    }

    #[test]
    fn tumbling_sensor_follows_free_rotation_not_initial_spin_axis() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            workspace.Gravity=0
            local spin=Vector3.new(90,0,90)
            local function body(y)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.new(8,1,1)
                p.Position=Vector3.yAxis*y
                p.CanCollide=false
                p.AssemblyAngularVelocity=spin
                return p
            end
            local probe=body(80)
            workspace:StepPhysics(1/120,{probe})
            probe.AssemblyAngularVelocity=Vector3.zero
            local root=body(40)
            local function marker(offset)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*.4
                p.Position=root.Position+offset
                p.Anchored=true
                return p
            end
            local tip=marker(Vector3.xAxis*6)
            tip.Anchored=false
            tip.Massless=true
            tip.CanCollide=false
            local link=Instance.new("WeldConstraint",root)
            link.Part0=root;link.Part1=tip
            expected=marker(probe.CFrame.RightVector*6)
            local wrong=marker(CFrame.fromAxisAngle(spin.Unit,spin.Magnitude/120).RightVector*6)
            hits={}
            tip.Touched:Connect(function(p) table.insert(hits,p) end)
            workspace:StepPhysics(1/60,{root})
            root.AssemblyAngularVelocity=Vector3.zero
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        lua.load("assert(#hits==1 and hits[1]==expected,tostring(#hits))").exec().unwrap();
    }

    #[test]
    fn rotating_weld_sensor_reports_arc_contacts_without_self_touches() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            workspace.Gravity=0
            local function cube(x,y)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*.5
                p.Position=Vector3.new(x,40+y,0)
                return p
            end
            local root=cube(0,0)
            local sensor=cube(math.sqrt(18),0)
            sensor.CanCollide=false
            sensor.Massless=true
            local link=Instance.new("WeldConstraint",root)
            link.Part0=root;link.Part1=sensor
            local onArc=cube(3,3)
            onArc.Anchored=true
            local onChord=cube(2,2)
            onChord.Anchored=true
            hits={}
            sensor.Touched:Connect(function(p) table.insert(hits,p) end)
            expected=onArc
            root.AssemblyAngularVelocity=Vector3.zAxis*math.pi*30
            workspace:StepPhysics(1/60,{root})
            assert(sensor.Position.Y>44 and math.abs(sensor.Position.X)<.001)
            root.AssemblyAngularVelocity=Vector3.zero
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        lua.load("assert(#hits==1 and hits[1]==expected,tostring(#hits))").exec().unwrap();
    }

    #[test]
    fn welded_sensor_crosses_solids_without_stopping_its_root() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            workspace.Gravity=0
            hits={}
            for i,reverse in {false,true} do
                local function cube(x,y)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*.5
                    p.Position=Vector3.new(x,40*i+y,0)
                    return p
                end
                local root=cube(-6,0)
                root.CanTouch=false
                local sensor=cube(-6,5)
                sensor.CanCollide=false
                sensor.Massless=true
                local link=Instance.new("WeldConstraint",root)
                link.Part0=root;link.Part1=sensor
                local wall=cube(-3,5)
                wall.Anchored=true
                local moving=cube(2,5)
                moving.AssemblyLinearVelocity=-Vector3.xAxis*120
                local silent=cube(4,5)
                silent.Anchored=true
                silent.CanTouch=false
                hits[i]={}
                sensor.Touched:Connect(function(p)
                    table.insert(hits[i],if p==wall then "wall" elseif p==moving then "moving" else "unexpected")
                end)
                root.AssemblyLinearVelocity=Vector3.xAxis*720
                workspace:StepPhysics(1/60,if reverse then {moving,root} else {root,moving})
                assert(math.abs(root.Position.X-6)<.001 and math.abs(sensor.Position.X-6)<.001)
                assert(math.abs(moving.AssemblyLinearVelocity.X+120)<.001)
                root.AssemblyLinearVelocity=Vector3.zero
                moving.AssemblyLinearVelocity=Vector3.zero
            end
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        lua.load(r#"
            for i,list in hits do
                table.sort(list)
                assert(table.concat(list,",")=="moving,wall",i..": "..table.concat(list,","))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn stopping_inside_a_sensor_then_moving_again_is_one_visit() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function ball(x,speed)
                local p=Instance.new("Part",workspace)
                p.Shape=Enum.PartType.Ball
                p.Size=Vector3.one
                p.Position=Vector3.new(x,40,0)
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                p.AssemblyLinearVelocity=Vector3.xAxis*speed
                return p
            end
            local box=ball(-3,60)
            local target=ball(1,0)
            local follower=ball(-8,60)
            local gate=Instance.new("Part",workspace)
            gate.Anchored=true
            gate.CanCollide=false
            gate.Size=Vector3.one*2
            gate.Position=Vector3.yAxis*40
            events={}
            gate.Touched:Connect(function(p) if p==box then table.insert(events,"in") end end)
            gate.TouchEnded:Connect(function(p) if p==box then table.insert(events,"out") end end)
            workspace:StepPhysics(.2,{box,target,follower})
            assert(box.Position.X>3,tostring(box.Position))
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,1,1./60.);
        lua.load("assert(table.concat(events,',')=='in,out',table.concat(events,','))").exec().unwrap();
    }

    #[test]
    fn sensor_reentry_after_a_clear_substep_emits_both_visits() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local function part(x)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*.5
                p.Position=Vector3.new(x,40,0)
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                return p
            end
            local box,gate,wall=part(0),part(2),part(6.5)
            local region=part(3)
            region.Anchored,region.CanCollide=true,false
            region.Size=Vector3.new(10,2,2)
            continuous={}
            region.Touched:Connect(function(p) if p==box then table.insert(continuous,"in") end end)
            region.TouchEnded:Connect(function(p) if p==box then table.insert(continuous,"out") end end)
            wall.Anchored=true
            gate.Anchored=true
            gate.CanCollide=false
            events={}
            gate.Touched:Connect(function(p) if p==box then table.insert(events,"in") end end)
            gate.TouchEnded:Connect(function(p) if p==box then table.insert(events,"out") end end)
            box.AssemblyLinearVelocity=Vector3.xAxis*60
            workspace:StepPhysics(.2,{box})
            for _,other in gate:GetTouchingParts() do assert(other~=box) end
            assert(table.find(region:GetTouchingParts(),box))
            box.AssemblyLinearVelocity=Vector3.zero
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,1,1./60.);
        lua.load("assert(table.concat(events,',')=='in,out,in,out',table.concat(events,','))").exec().unwrap();
        lua.load("assert(table.concat(continuous,',')=='in',table.concat(continuous,','))").exec().unwrap();
    }

    #[test]
    fn short_axis_rebounds_touch_only_sensors_on_the_actual_path() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            hits={}
            local function block(x,size)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*size
                p.Position=Vector3.new(x,40,0)
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                return p
            end
            local wall=block(2.125,2)
            wall.Anchored=true
            local box=block(0,2)
            for i,x in {1.08,1.18} do
                local sensor=block(x,.05)
                sensor.Anchored=true
                sensor.CanCollide=false
                sensor.Touched:Connect(function(p) if p==box then table.insert(hits,i) end end)
            end
            box.AssemblyLinearVelocity=Vector3.xAxis*15
            workspace:StepPhysics(1/60,{box})
            assert(math.abs(box.Position.X)<.001,tostring(box.Position))
            box.AssemblyLinearVelocity=Vector3.zero
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 1./60.);
        lua.load("assert(table.concat(hits,',')=='1','hits: '..table.concat(hits,','))").exec().unwrap();
    }

    #[test]
    fn straight_rebounds_touch_only_sensors_on_the_timed_path() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            workspace.Gravity=0
            hits={}
            visits={}
            for i,shape in {Enum.PartType.Ball,Enum.PartType.Block,Enum.PartType.Ball} do
                local function part(x,z)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*.25
                    p.Position=Vector3.new(x,i*40,z)
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    return p
                end
                local wall=part(4.25,0)
                wall.Size=Vector3.new(.25,12,12)
                wall.Anchored=true
                local body=part(0,0)
                body.Shape=shape
                body.AssemblyLinearVelocity=Vector3.xAxis*480
                local bodies={body}
                if i==3 then
                    -- A second simulated solid splits the step at the wall hit.
                    table.insert(bodies,part(30,0))
                end
                hits[i]={}
                visits[i]=""
                for j,z in {0,-2,-4,-6,0} do
                    local sensor=part(if j==5 then 5 else 2,z)
                    sensor.CanCollide=false
                    if z==0 then sensor.Anchored=true else
                        sensor.AssemblyLinearVelocity=Vector3.zAxis*480
                        table.insert(bodies,sensor)
                    end
                    sensor.Touched:Connect(function(p) if p==body then table.insert(hits[i],j) end end)
                    if j==1 then
                        sensor.Touched:Connect(function(p) if p==body then visits[i]..="+" end end)
                        sensor.TouchEnded:Connect(function(p) if p==body then visits[i]..="-" end end)
                    end
                end
                workspace:StepPhysics(1/60,bodies)
                assert(math.abs(body.Position.X)<.001,tostring(body.Position))
                body.AssemblyLinearVelocity=Vector3.zero
            end
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 1./60.);
        lua.load(r#"
            for i,list in hits do
                table.sort(list)
                -- The stationary sensor at x=2 is crossed outbound and on return.
                assert(visits[i]=="+-+-",i..": "..visits[i])
                assert(table.concat(list,",")=="1,1,2,4",i..": "..table.concat(list,","))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn spinning_beam_handles_initial_mesh_contact_in_both_directions() {
        let (lua,_,_)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            local reference
            for i,initial in {-.375,-3,-.375,.375} do
                local center=Vector3.yAxis*(40*i)
                local model=Instance.new("Model")
                for _,offset in {Vector3.new(3,initial,0),Vector3.new(3,3,if i==2 or i==3 then 0 else 3)} do
                    local p=Instance.new("Part",model)
                    p.Anchored=true
                    p.Size=Vector3.one*.5
                    p.Position=center+offset
                end
                local mesh=g:BakeToMeshAsync(model)
                mesh.Parent=workspace
                local beam=Instance.new("Part",workspace)
                beam.Size=Vector3.new(12,.25,.25)
                beam.Position=center
                local omega=math.pi*30
                beam.AssemblyAngularVelocity=Vector3.zAxis*omega
                workspace:StepPhysics(1/60,{beam})
                local v=beam.AssemblyLinearVelocity
                if i==1 then
                    assert(v.Magnitude<.01,"separating contact pushed beam")
                elseif i==2 then
                    assert(v.X>1 and v.Y< -1,"unexpected reference hit: "..tostring(v))
                    reference=v
                elseif i==3 then
                    assert((v-reference).Magnitude<.1,"later hit: "..tostring(v).." vs "..tostring(reference))
                else
                    assert(v.Y< -1 and beam.Position.Y<center.Y-.1,"missed initial hit: "..tostring(v))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn rotating_beam_strikes_baked_solid_but_passes_through_its_gap() {
        let (lua,ctx,sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            hits={}
            local g=game:GetService("GeometryService")
            for i,z in {0,-1} do
                local center=Vector3.yAxis*(40*i)
                local model=Instance.new("Model")
                for _,dz in {0,2} do
                    local p=Instance.new("Part",model)
                    p.Anchored=true
                    p.Size=Vector3.one*.4
                    p.Position=center+Vector3.new(3,3,z+dz)
                end
                local mesh=g:BakeToMeshAsync(model)
                mesh.Parent=workspace
                local beam=Instance.new("Part",workspace)
                beam.Size=Vector3.new(12,.25,.25)
                beam.Position=center
                mesh.Touched:Connect(function(p) if p==beam then table.insert(hits,i) end end)
                local omega=math.pi*30
                beam.AssemblyAngularVelocity=Vector3.zAxis*omega
                workspace:StepPhysics(1/60,{beam})
                if i==1 then
                    assert(beam.AssemblyAngularVelocity.Z<omega*.9,"missed angular impact")
                    assert(beam.AssemblyLinearVelocity.Magnitude>1,"no impulse")
                else
                    assert(math.abs(beam.AssemblyAngularVelocity.Z-omega)<.01,"blocked gap")
                    assert(beam.AssemblyLinearVelocity.Magnitude<.01)
                end
                beam.AssemblyLinearVelocity=Vector3.zero
                beam.AssemblyAngularVelocity=Vector3.zero
            end
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        lua.load("assert(#hits==1 and hits[1]==1,table.concat(hits,','))").exec().unwrap();
    }

    #[test]
    fn baked_sensors_follow_rotation_and_rebound_paths() {
        let (lua,ctx,sched)=setup_world(vec![]);
        lua.load(r#"
            workspace.Gravity=0
            local g=game:GetService("GeometryService")
            hits={}
            rebound=""
            for i,spin in {true,false} do
                local center=Vector3.yAxis*(40*i)
                local function part(size,offset,parent)
                    local p=Instance.new("Part",parent)
                    p.Size=size
                    p.Position=center+offset
                    p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                    return p
                end
                local body=part(if spin then Vector3.new(12,.25,.25) else Vector3.one*.25,Vector3.zero,workspace)
                if spin then
                    body.AssemblyAngularVelocity=Vector3.zAxis*math.pi*30
                else
                    part(Vector3.new(.25,12,12),Vector3.xAxis*4.25,workspace).Anchored=true
                    body.AssemblyLinearVelocity=Vector3.xAxis*480
                end
                -- The third mesh straddles the path but has a gap at z=0.
                for j,offset in (if spin then {Vector3.new(3,3,0),Vector3.new(3,-3,0),Vector3.new(3,3,-1)}
                    else {Vector3.xAxis*2,Vector3.xAxis*5,Vector3.new(2,0,-1)}) do
                    local model=Instance.new("Model")
                    for _,z in {0,2} do
                        part(Vector3.one*.2,offset+Vector3.zAxis*z,model).Anchored=true
                    end
                    local mesh=g:BakeToMeshAsync(model)
                    mesh.CanCollide=false
                    mesh.Parent=workspace
                    mesh.Touched:Connect(function(p) if p==body then table.insert(hits,10*i+j) end end)
                    if not spin and j==1 then
                        mesh.Touched:Connect(function(p) if p==body then rebound..="+" end end)
                        mesh.TouchEnded:Connect(function(p) if p==body then rebound..="-" end end)
                    end
                end
                workspace:StepPhysics(1/60,{body})
                body.AssemblyLinearVelocity=Vector3.zero
                body.AssemblyAngularVelocity=Vector3.zero
            end
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 1./60.);
        lua.load(r#"
            table.sort(hits)
            assert(rebound=="+-+-",rebound)
            assert(table.concat(hits,",")=="11,21,21",table.concat(hits,","))
        "#).exec().unwrap();
    }

    #[test]
    fn spinning_rebound_traces_both_segments_and_stops_at_wall() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            workspace.Gravity=0
            local function part(size,pos)
                local p=Instance.new("Part",workspace)
                p.Size=size
                p.Position=Vector3.yAxis*40+pos
                p.CustomPhysicalProperties=PhysicalProperties.new(1,0,1)
                return p
            end
            local beam=part(Vector3.new(12,.25,.25),Vector3.zero)
            beam.AssemblyLinearVelocity=Vector3.zAxis*240
            beam.AssemblyAngularVelocity=Vector3.zAxis*math.pi*30
            local wall=part(Vector3.new(20,20,.25),Vector3.zAxis*2.25)
            wall.Anchored=true
            hits={}
            for i,z in {1,1,3} do
                local t=if i==1 then math.pi/8 else 3*math.pi/8
                local trigger=part(Vector3.one*.2,Vector3.new(4*math.cos(t),4*math.sin(t),z))
                trigger.Anchored=true
                trigger.CanCollide=false
                trigger.Touched:Connect(function(p) if p==beam then table.insert(hits,i) end end)
            end
            workspace:StepPhysics(1/60,{beam})
            beam.AssemblyLinearVelocity=Vector3.zero
            beam.AssemblyAngularVelocity=Vector3.zero
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 1./60.);
        lua.load("table.sort(hits) assert(table.concat(hits,',')=='1,2',table.concat(hits,','))").exec().unwrap();
    }

    #[test]
    fn rotating_parts_report_only_triggers_on_the_actual_arc() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            workspace.Gravity=0
            hits={}
            for i,solid in {true,false} do
                local center=Vector3.yAxis*(40*i)
                local function part(offset)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*.2
                    p.Position=center+offset
                    p.CanCollide=false
                    return p
                end
                local beam=part(Vector3.zero)
                beam.Size=Vector3.new(12,.25,.25)
                beam.CanCollide=solid
                beam.AssemblyAngularVelocity=Vector3.zAxis*math.pi*30
                local fixed=part(Vector3.new(3,3,0))
                fixed.Anchored=true
                local ontime=part(Vector3.new(3,3,-2))
                ontime.AssemblyLinearVelocity=Vector3.zAxis*240
                local late=part(Vector3.new(3,3,-3.5))
                late.AssemblyLinearVelocity=Vector3.zAxis*240
                local miss=part(Vector3.new(-3,3,0))
                miss.Anchored=true
                hits[i]={}
                beam.Touched:Connect(function(p)
                    local name=if p==fixed then "fixed" elseif p==ontime then "moving" else "miss"
                    table.insert(hits[i],name)
                end)
                workspace:StepPhysics(1/60,{beam,ontime,late})
                beam.AssemblyAngularVelocity=Vector3.zero
            end
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 2, 1./60.);
        lua.load(r#"
            for i,list in hits do
                table.sort(list)
                assert(table.concat(list,",")=="fixed,moving",i..": "..table.concat(list,","))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn sensor_reports_repeated_rotating_beam_passes_in_one_lua_step() {
        for fixed in [true,false] {
            let (lua,_ctx,sched)=setup_world(Vec::new());
            lua.globals().set("fixed",fixed).unwrap();
            lua.load(r#"
                workspace.Gravity=0
                local beam=Instance.new("Part",workspace)
                beam.CanCollide=false
                beam.Position=Vector3.yAxis*40
                beam.Size=Vector3.new(12,.1,.1)
                local probe=Instance.new("Part",workspace)
                probe.Anchored=fixed
                probe.Size=Vector3.one*.1
                probe.Position=beam.Position+Vector3.new(4,1,0)
                if not fixed then probe.AssemblyLinearVelocity=Vector3.yAxis end
                events={}
                beam.Touched:Connect(function(p) if p==probe then table.insert(events,"+") end end)
                beam.TouchEnded:Connect(function(p) if p==probe then table.insert(events,"-") end end)
                beam.AssemblyAngularVelocity=Vector3.zAxis*950
                workspace:StepPhysics(.004,if fixed then {beam} else {beam,probe})
                assert(#beam:GetTouchingParts()==0)
            "#).exec().unwrap();
            let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
            assert!(result.errors.is_empty());
            let events:String=lua.load("return table.concat(events)").eval().unwrap();
            assert_eq!(events,"+-+-","fixed={fixed}");
        }
    }

    #[test]
    fn sensor_passive_mesh_gap_clears_resting_contacts() {
        let (lua,_ctx,sched)=setup_world(vec![json!({
            "id":"gate","class_name":"UnionOperation","name":"Gate","parent":"ws",
            "properties":{"Anchored":false,"CanCollide":false,"CanTouch":true,
                "Size":{"$vector3":[24,2,4]},
                "CFrame":{"$cframe":{"position":[0,40,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                "PhysicalConfigData":{"$bytes_hex":crate::physical_config::tests::platform_hex(1)}}
        })]);
        lua.load(r#"
            workspace.Gravity=0
            local gate=workspace.Gate
            local p=Instance.new("Part",workspace)
            p.Size=Vector3.one*.5
            p.CanCollide=false
            events={}
            p.Touched:Connect(function(x) if x==gate then table.insert(events,"+") end end)
            p.TouchEnded:Connect(function(x) if x==gate then table.insert(events,"-") end end)
            for _,x in {0,8} do
                p.Position=Vector3.new(x,40,-4)
                p.AssemblyLinearVelocity=Vector3.zAxis*240
                workspace:StepPhysics(1/60,{p})
                assert(#p:GetTouchingParts()==(if x==0 then 0 else 1),"x="..x)
            end
            gate.Position=Vector3.new(8,40,0)
            local other=Instance.new("Part",workspace)
            other.AssemblyLinearVelocity=Vector3.xAxis
            workspace:StepPhysics(1/60,{other})
            assert(#p:GetTouchingParts()==0,"resting in gap")
        "#).exec().unwrap();
        let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(result.errors.is_empty());
        let events:String=lua.load("return table.concat(events)").eval().unwrap();
        assert_eq!(events,"+-");
    }

    #[test]
    fn sensor_reopens_existing_touch_after_crossing_gap() {
        let (lua,_ctx,sched)=setup_world(vec![json!({
            "id":"gate","class_name":"UnionOperation","name":"Gate","parent":"ws",
            "properties":{"Anchored":false,"CanCollide":false,"CanTouch":true,
                "Size":{"$vector3":[2.4,2,2]},
                "CFrame":{"$cframe":{"position":[0,40,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                "PhysicalConfigData":{"$bytes_hex":crate::physical_config::tests::platform_hex(1)}}
        })]);
        lua.load(r#"
            workspace.Gravity=0
            local gate=workspace.Gate
            local p=Instance.new("Part",workspace)
            p.Size=Vector3.one*.1
            p.Position=Vector3.new(-.8,40,0)
            seen=""
            p.Touched:Connect(function(o) if o==gate then seen..="+" end end)
            p.TouchEnded:Connect(function(o) if o==gate then seen..="-" end end)
            for _,speed in {0,400,-400,0} do
                p.AssemblyLinearVelocity=Vector3.xAxis*speed
                workspace:StepPhysics(.004,{p})
                assert(p:GetTouchingParts()[1]==gate)
            end
        "#).exec().unwrap();
        let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
        assert!(result.errors.is_empty());
        assert_eq!(lua.globals().get::<String>("seen").unwrap(),"+-+-+");
    }

    #[test]
    fn sensor_reports_each_disconnected_hull_pass_within_and_between_steps() {
        for (fixed,passive,dt,width) in [(true,false),(false,false),(false,true)].into_iter()
            .flat_map(|(f,p)| [(f,p,0.004,0.1),(f,p,0.008,0.1),(f,p,0.008,1.)]) {
            let (lua,_ctx,sched)=setup_world(vec![json!({
                "id":"gate","class_name":"UnionOperation","name":"Gate","parent":"ws",
                "properties":{"Anchored":fixed,"CanCollide":false,"CanTouch":true,
                    "Size":{"$vector3":[2.4,2,2]},
                    "CFrame":{"$cframe":{"position":[0,40,0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                    "PhysicalConfigData":{"$bytes_hex":crate::physical_config::tests::platform_hex(1)}}
            })]);
            lua.globals().set("dt",dt).unwrap();
            lua.globals().set("width",width).unwrap();
            lua.globals().set("passive",passive).unwrap();
            lua.load(r#"
                workspace.Gravity=0
                local gate=workspace.Gate
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*width
                p.Position=Vector3.new(-2,40,0)
                p.AssemblyLinearVelocity=Vector3.xAxis*(4/dt)
                if not gate.Anchored and not passive then gate.AssemblyLinearVelocity=-Vector3.xAxis end
                events={}
                p.Touched:Connect(function(x) if x==gate then table.insert(events,"+") end end)
                p.TouchEnded:Connect(function(x) if x==gate then table.insert(events,"-") end end)
                workspace:StepPhysics(dt,if gate.Anchored or passive then {p} else {p,gate})
                assert(#p:GetTouchingParts()==0)
            "#).exec().unwrap();
            let result=scheduler::step(&lua,&sched,Instant::now(),Duration::from_millis(50));
            assert!(result.errors.is_empty());
            let events:String=lua.load("return table.concat(events)").eval().unwrap();
            assert_eq!(events,if width>0.8 {"+-"} else {"+-+-"},"fixed={fixed} passive={passive} dt={dt} width={width}");
        }
    }

    #[test]
    fn fast_triggers_overlap_only_if_both_arrive_at_the_same_time() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            function moving(x,z,vx,vz)
                local p = Instance.new("Part", workspace)
                p.Size = Vector3.new(1,1,1)
                p.CanCollide = false
                p.CFrame = CFrame.new(x,50,z)
                p.AssemblyLinearVelocity = Vector3.new(vx,0,vz)
                return p
            end
            box = moving(-5,0,600,0)
            ontime = moving(0,-5,0,600)
            late = moving(0,-9,0,600)
            hits = {}
            box.Touched:Connect(function(p) table.insert(hits,p) end)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 3, 1./60.);
        lua.load("assert(#hits == 1 and hits[1] == ontime, 'hits: '..#hits)").exec().unwrap();
    }

    #[test]
    fn fast_trigger_crossing_a_resting_box_reports_one_transient_contact() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            box = Instance.new("Part", workspace)
            box.CFrame = CFrame.new(0,6,0)
            box.Size = Vector3.new(2,2,2)
            box.AssemblyLinearVelocity = Vector3.new(0,-1,0)
            events = {}
            box.Touched:Connect(function(p)
                if p == trigger then table.insert(events,"enter") end
            end)
            box.TouchEnded:Connect(function(p)
                if p == trigger then table.insert(events,"exit") end
            end)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 40, 1./60.);
        lua.load(r#"
            trigger = Instance.new("Part", workspace)
            trigger.Size = Vector3.new(1,1,1)
            trigger.CanCollide = false
            trigger.CFrame = CFrame.new(-5,1,0)
            trigger.AssemblyLinearVelocity = Vector3.new(600,0,0)
        "#).exec().unwrap();
        let state = ensure_state(&lua);
        let sleeping = state.borrow().sleeping.len();
        pump_frames(&lua, &ctx, &sched, 3, 1./60.);
        assert_eq!(state.borrow().sleeping.len(), sleeping);
        lua.load(r#"
            assert(trigger.Position.X > 10)
            assert(math.abs(box.Position.Y-1)<0.001)
            assert(#box:GetTouchingParts()==1)
            assert(table.concat(events,",")=="enter,exit", "events: "..table.concat(events,","))
        "#).exec().unwrap();
    }

    #[test]
    fn touched_and_touch_ended_signals_fire_on_collision_and_separation() {
        let (lua, ctx, sched) = setup_world(vec![json!({
            "id":"sensor","class_name":"Part","name":"Sensor","parent":"ws",
            "properties":{
                "Anchored":true,"CanCollide":false,"CanTouch":true,"Size":{"$vector3":[4.0,4.0,4.0]},
                "Position":{"$vector3":[10.0,4.0,0.0]},
                "CFrame":{"$cframe":{"position":[10.0,4.0,0.0],"rotation":[1,0,0,0,1,0,0,0,1]}}
            }
        })]);

        lua.load(
            r#"
            touched_names = {}
            ended_names = {}
            workspace.Sensor.Touched:Connect(function(other)
                table.insert(touched_names, other.Name)
            end)
            workspace.Sensor.TouchEnded:Connect(function(other)
                table.insert(ended_names, other.Name)
            end)

            local probe = Instance.new("Part")
            probe.Name = "Probe"
            probe.Anchored = false
            probe.Size = Vector3.new(2, 2, 2)
            probe.CFrame = CFrame.new(0, 4, 0)
            probe.Parent = workspace

            local bv = Instance.new("BodyVelocity")
            bv.MaxForce = Vector3.new(1e6, 1e6, 1e6)
            bv.Velocity = Vector3.new(30, 0, 0)
            bv.Parent = probe
        "#,
        )
        .exec()
        .unwrap();

        // At 30 studs/s: enters Sensor [8..12] around 0.25s and exits past X=13 by 0.6s.
        pump_frames(&lua, &ctx, &sched, 20, 1.0 / 60.0);
        lua.load("assert(#touched_names == 1 and touched_names[1] == 'Probe' and #ended_names == 0)")
            .exec()
            .unwrap();

        pump_frames(&lua, &ctx, &sched, 25, 1.0 / 60.0);
        lua.load("assert(#touched_names == 1 and #ended_names == 1 and ended_names[1] == 'Probe')")
            .exec()
            .unwrap();
    }

    #[test]
    fn dead_rigs_ignore_pending_flight_and_fall_without_character_drive() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(r#"
            local function rig(x)
                local m=Instance.new("Model",workspace)
                local root=Instance.new("Part",m)
                root.Name="HumanoidRootPart"
                root.Size=Vector3.new(2,2,1)
                root.CFrame=CFrame.new(x,12,0)
                m.PrimaryPart=root
                local h=Instance.new("Humanoid",m)
                h.BreakJointsOnDeath=false
                h:ChangeState(Enum.HumanoidStateType.Flying)
                return h,root
            end
            h,a=rig(0)
            k,b=rig(10)
            deaths=0
            h.Died:Connect(function() deaths+=1 end)
            h:ChangeState(Enum.HumanoidStateType.Dead)
            h:ChangeState(Enum.HumanoidStateType.Dead)
            k.Health=0
            for _,hum in {h,k} do
                hum:Move(Vector3.new(0,0,1))
                hum.Jump=true
            end
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,35,1./60.);
        lua.load(r#"
            assert(h.Health==0 and deaths==1,"scripted death")
            for _,hum in {h,k} do
                assert(hum:GetState()==Enum.HumanoidStateType.Dead,"stale flight")
                hum.Sit=true
                assert(hum:GetState()==Enum.HumanoidStateType.Dead,"seated after death")
            end
            for _,p in {a,b} do
                assert(p.Position.Y<1.1 and math.abs(p.Position.Z)<0.01,"passive body "..tostring(p.Position))
            end
        "#).exec().unwrap();
    }

    #[test]
    fn flying_humanoid_hover_two_attachment_constraints_filtered_step_and_fast_idle() {
        let (lua, ctx, sched) = setup_world(vec![
            json!({"id":"terrain","class_name":"Terrain","name":"Terrain","parent":"ws","properties":{}}),
            json!({"id":"char","class_name":"Model","name":"Flyer","parent":"ws","properties":{"PrimaryPart":{"$ref":"hrp"}}}),
            json!({"id":"hum","class_name":"Humanoid","name":"Humanoid","parent":"char","properties":{"Health":100.0,"MaxHealth":100.0,"WalkSpeed":24.0,"HumanoidStateType":8}}),
            json!({
                "id":"hrp","class_name":"Part","name":"HumanoidRootPart","parent":"char",
                "properties":{
                    "Anchored":false,"CanCollide":false,"Size":{"$vector3":[2.0,2.0,1.0]},
                    "Position":{"$vector3":[0.0,20.0,0.0]},
                    "CFrame":{"$cframe":{"position":[0.0,20.0,0.0],"rotation":[1,0,0,0,1,0,0,0,1]}},
                    "AssemblyLinearVelocity":{"$vector3":[0.0,0.0,0.0]}
                }
            }),
        ]);

        // 1. Flying state suppresses gravity while Move drives horizontal velocity!
        lua.load(
            r#"
            local hum = workspace.Flyer.Humanoid
            hum:ChangeState(Enum.HumanoidStateType.Flying)
            hum:Move(Vector3.new(0, 0, 1))
        "#,
        )
        .exec()
        .unwrap();
        pump_frames(&lua, &ctx, &sched, 30, 1.0 / 60.0);
        lua.load(
            r#"
            assert(workspace.Flyer.Humanoid:GetState() == Enum.HumanoidStateType.Flying)
            assert(math.abs(workspace.Flyer.HumanoidRootPart.Position.Y - 20.0) < 1e-4)
            assert(math.abs(workspace.Flyer.HumanoidRootPart.Position.Z - 12.0) < 0.25)
        "#,
        )
        .exec()
        .unwrap();

        // 2. TwoAttachment AlignPosition + AlignOrientation + VectorForce + stepphysics(dt, {onlyOne})
        lua.load(
            r#"
            local goal = Instance.new("Part")
            goal.Anchored = true
            goal.CanCollide = false
            goal.CFrame = CFrame.new(30, 15, 0) * CFrame.Angles(0, 0, math.pi / 4)
            goal.Parent = workspace
            local att1 = Instance.new("Attachment", goal)

            local follower = Instance.new("Part")
            follower.Name = "Follower"
            follower.Anchored = false
            follower.Size = Vector3.new(2, 2, 2)
            follower.CFrame = CFrame.new(20, 15, 0)
            follower.Parent = workspace
            local att0 = Instance.new("Attachment", follower)

            local ap = Instance.new("AlignPosition")
            ap.Attachment0 = att0
            ap.Attachment1 = att1
            ap.Responsiveness = 50
            ap.MaxForce = 1e6
            ap.Parent = follower

            local ao = Instance.new("AlignOrientation")
            ao.Attachment0 = att0
            ao.Attachment1 = att1
            ao.Responsiveness = 50
            ao.MaxTorque = 1e6
            ao.Parent = follower

            local a = Instance.new("Part")
            a.Name = "OnlyStepped"
            a.Anchored = false
            a.Size = Vector3.new(2, 2, 2)
            a.CFrame = CFrame.new(-20, 10, 0)
            a.Parent = workspace

            local b = Instance.new("Part")
            b.Name = "UntouchedOther"
            b.Anchored = false
            b.Size = Vector3.new(2, 2, 2)
            b.CFrame = CFrame.new(-30, 10, 0)
            b.Parent = workspace

            stepphysics(0.5, {a})
            assert(a.Position.Y < 5.0)
            assert(math.abs(b.Position.Y - 10.0) < 1e-6)
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 30, 1.0 / 60.0);
        lua.load(
            r#"
            assert((workspace.Follower.Position - Vector3.new(30, 15, 0)).Magnitude < 0.5)
            assert(math.abs(workspace.Follower.CFrame.UpVector.X - (-math.sqrt(0.5))) < 0.15)
        "#,
        )
        .exec()
        .unwrap();

        // 2b. VectorForce + BodyThrust + Line LinearVelocity + direct AssemblyLinearVelocity
        lua.load(
            r#"
            local vf_part = Instance.new("Part")
            vf_part.Name = "ForcePart"
            vf_part.Anchored = false
            vf_part.CanCollide = false
            vf_part.Size = Vector3.new(2, 2, 2)
            vf_part.CFrame = CFrame.new(0, 50, 50)
            vf_part.Parent = workspace
            local vf_att = Instance.new("Attachment", vf_part)
            local vf = Instance.new("VectorForce")
            vf.Attachment0 = vf_att
            vf.RelativeTo = Enum.ActuatorRelativeTo.World
            vf.Force = Vector3.new(500, 2000, 0)
            vf.Parent = vf_part

            local line_part = Instance.new("Part")
            line_part.Name = "LinePart"
            line_part.Anchored = false
            line_part.CanCollide = false
            line_part.Size = Vector3.new(2, 2, 2)
            line_part.CFrame = CFrame.new(0, 40, -50)
            line_part.Parent = workspace
            local l_att = Instance.new("Attachment", line_part)
            local llv = Instance.new("LinearVelocity")
            llv.Attachment0 = l_att
            llv.VelocityConstraintMode = Enum.VelocityConstraintMode.Line
            llv.LineDirection = Vector3.new(0, 1, 0)
            llv.LineVelocity = 12
            llv.MaxForce = 1e6
            llv.Parent = line_part

            local impulse_part = Instance.new("Part")
            impulse_part.Name = "ImpulsePart"
            impulse_part.Anchored = false
            impulse_part.Size = Vector3.new(2, 2, 2)
            impulse_part.CFrame = CFrame.new(50, 10, 0)
            impulse_part.AssemblyLinearVelocity = Vector3.new(15, 0, 0)
            impulse_part.AssemblyAngularVelocity = Vector3.new(0, 4, 0)
            impulse_part.Parent = workspace
        "#,
        )
        .exec()
        .unwrap();
        pump_frames(&lua, &ctx, &sched, 30, 1.0 / 60.0);
        lua.load(
            r#"
            assert(workspace.ForcePart.Position.X > 5.0 and workspace.ForcePart.Position.Y > 52.0)
            assert(math.abs(workspace.LinePart.Position.Y - 46.0) < 0.25)
            assert(workspace.ImpulsePart.Position.X > 55.0 and workspace.ImpulsePart.Position.Y < 8.0)
        "#,
        )
        .exec()
        .unwrap();

        // 3. Fast O(1) exit benchmark on an idle world with 500 passive parts.
        let mut passive = Vec::with_capacity(500);
        for i in 0..500 {
            passive.push(json!({
                "id": format!("p{i}"),
                "class_name": "Part",
                "name": format!("P{i}"),
                "parent": "ws",
                "properties": {
                    "Anchored": false,
                    "Size": {"$vector3": [2.0, 2.0, 2.0]},
                    "CFrame": {"$cframe": {"position": [i as f64, 10.0, 0.0], "rotation": [1,0,0,0,1,0,0,0,1]}}
                }
            }));
        }
        let (idle_lua, idle_ctx, _) = setup_world(passive);
        // Prime initial scan once, then time 1,000 idle step_auto calls.
        step_auto(&idle_lua, &idle_ctx, 1.0 / 60.0).unwrap();
        let t0 = Instant::now();
        for _ in 0..1_000 {
            step_auto(&idle_lua, &idle_ctx, 1.0 / 60.0).unwrap();
        }
        let per_call = t0.elapsed().as_secs_f64() / 1_000.0;
        assert!(
            per_call < 5.0e-6,
            "expected < 5 µs idle step_auto, got {:.3} µs",
            per_call * 1.0e6
        );
    }

    #[test]
    fn spring_rope_and_rod_constraints_enforce_forces_limits_and_lengths() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(
            r#"
            workspace.Gravity = 0

            -- 1. SpringConstraint pulls stretched part to FreeLength with damping + LimitsEnabled
            local s_anchor = Instance.new("Part", workspace)
            s_anchor.Name = "SpringAnchor"
            s_anchor.Anchored = true
            s_anchor.CanCollide = false
            s_anchor.CFrame = CFrame.new(0, 20, 0)
            local sa0 = Instance.new("Attachment", s_anchor)

            local s_bob = Instance.new("Part", workspace)
            s_bob.Name = "SpringBob"
            s_bob.Anchored = false
            s_bob.CanCollide = false
            s_bob.Size = Vector3.new(2, 2, 2)
            s_bob.CFrame = CFrame.new(12, 20, 0)
            local sa1 = Instance.new("Attachment", s_bob)

            local spring = Instance.new("SpringConstraint", s_bob)
            spring.Attachment0 = sa0
            spring.Attachment1 = sa1
            spring.FreeLength = 4
            spring.Stiffness = 400
            spring.Damping = 45
            spring.MaxForce = 1e6
            spring.LimitsEnabled = true
            spring.MinLength = 2
            spring.MaxLength = 9

            -- 2. RopeConstraint allows slack < Length, clamps > Length with Restitution bounce
            local rope_anchor = Instance.new("Part", workspace)
            rope_anchor.Anchored = true
            rope_anchor.CanCollide = false
            rope_anchor.CFrame = CFrame.new(0, 40, 20)
            local ra0 = Instance.new("Attachment", rope_anchor)

            local rope_bob = Instance.new("Part", workspace)
            rope_bob.Name = "RopeBob"
            rope_bob.Anchored = false
            rope_bob.CanCollide = false
            rope_bob.Size = Vector3.new(2, 2, 2)
            rope_bob.CFrame = CFrame.new(0, 32, 20) -- dist = 8 > Length 5
            rope_bob.AssemblyLinearVelocity = Vector3.new(0, -20, 0)
            local ra1 = Instance.new("Attachment", rope_bob)

            local rope = Instance.new("RopeConstraint", rope_bob)
            rope.Attachment0 = ra0
            rope.Attachment1 = ra1
            rope.Length = 5
            rope.Restitution = 0.5

            -- 3. RodConstraint enforces exact Length whether stretched or compressed
            local rod_a = Instance.new("Part", workspace)
            rod_a.Name = "RodA"
            rod_a.Anchored = false
            rod_a.CanCollide = false
            rod_a.Size = Vector3.new(2, 2, 2)
            rod_a.CFrame = CFrame.new(0, 20, -20)
            local rda0 = Instance.new("Attachment", rod_a)

            local rod_b = Instance.new("Part", workspace)
            rod_b.Name = "RodB"
            rod_b.Anchored = false
            rod_b.CanCollide = false
            rod_b.Size = Vector3.new(2, 2, 2)
            rod_b.CFrame = CFrame.new(2, 20, -20) -- compressed to 2 < Length 6
            local rda1 = Instance.new("Attachment", rod_b)

            local rod = Instance.new("RodConstraint", rod_a)
            rod.Attachment0 = rda0
            rod.Attachment1 = rda1
            rod.Length = 6
        "#,
        )
        .exec()
        .unwrap();

        // First frame immediately clamps Spring MaxLength (9), Rope Length (5) with bounce (+10 Y), and Rod Length (6)!
        pump_frames(&lua, &ctx, &sched, 1, 1.0 / 60.0);
        lua.load(
            r#"
            assert(workspace.SpringBob.Position.X <= 9.01, tostring(workspace.SpringBob.Position))
            local rope_dist = (workspace.RopeBob.Position - Vector3.new(0, 40, 20)).Magnitude
            assert(math.abs(rope_dist - 5.0) < 1e-3, tostring(rope_dist))
            assert(workspace.RopeBob.AssemblyLinearVelocity.Y > 8.0, tostring(workspace.RopeBob.AssemblyLinearVelocity))
            local rod_dist = (workspace.RodB.Position - workspace.RodA.Position).Magnitude
            assert(math.abs(rod_dist - 6.0) < 1e-3, tostring(rod_dist))
        "#,
        )
        .exec()
        .unwrap();

        // Pump 90 more frames: damped Spring settles cleanly at FreeLength = 4.0!
        pump_frames(&lua, &ctx, &sched, 90, 1.0 / 60.0);
        lua.load(
            r#"
            assert(math.abs(workspace.SpringBob.Position.X - 4.0) < 0.05, tostring(workspace.SpringBob.Position))
            assert(math.abs(workspace.SpringBob.SpringConstraint.CurrentLength - 4.0) < 0.05)
            local rod_dist = (workspace.RodB.Position - workspace.RodA.Position).Magnitude
            assert(math.abs(rod_dist - 6.0) < 1e-3)
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn hinge_and_prismatic_constraints_drive_motors_servos_and_limits() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(
            r#"
            -- 1. HingeConstraint Motor + Servo + Limits
            local post = Instance.new("Part", workspace)
            post.Anchored = true
            post.CanCollide = false
            post.CFrame = CFrame.new(0, 25, 0)
            local ha0 = Instance.new("Attachment", post)

            local wheel = Instance.new("Part", workspace)
            wheel.Name = "Wheel"
            wheel.Anchored = false
            wheel.CanCollide = false
            wheel.Size = Vector3.new(2, 4, 4)
            wheel.CFrame = CFrame.new(0, 25, 0)
            local ha1 = Instance.new("Attachment", wheel)

            local hinge = Instance.new("HingeConstraint", post)
            hinge.Attachment0 = ha0
            hinge.Attachment1 = ha1
            hinge.ActuatorType = Enum.ActuatorType.Motor
            hinge.MotorMaxTorque = 1e6
            hinge.AngularVelocity = 4.0

            -- 2. PrismaticConstraint Servo + Limits along +X
            local rail = Instance.new("Part", workspace)
            rail.Anchored = true
            rail.CanCollide = false
            rail.CFrame = CFrame.new(0, 15, 25)
            local pa0 = Instance.new("Attachment", rail)

            local carriage = Instance.new("Part", workspace)
            carriage.Name = "Carriage"
            carriage.Anchored = false
            carriage.CanCollide = false
            carriage.Size = Vector3.new(2, 2, 2)
            carriage.CFrame = CFrame.new(0, 15, 25)
            local pa1 = Instance.new("Attachment", carriage)

            local prism = Instance.new("PrismaticConstraint", rail)
            prism.Name = "Slider"
            prism.Attachment0 = pa0
            prism.Attachment1 = pa1
            prism.ActuatorType = Enum.ActuatorType.Servo
            prism.ServoMaxForce = 1e6
            prism.Speed = 25
            prism.TargetPosition = 8
            prism.LimitsEnabled = true
            prism.LowerLimit = -2
            prism.UpperLimit = 6
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 35, 1.0 / 60.0);
        lua.load(
            r#"
            -- Wheel stayed pinned at (0, 25, 0) against gravity and spun around X!
            assert((workspace.Wheel.Position - Vector3.new(0, 25, 0)).Magnitude < 1e-3)
            assert(math.abs(workspace.Wheel.AssemblyAngularVelocity.X - 4.0) < 0.05)

            -- Carriage slid along +X without sagging in Y/Z and stopped at UpperLimit = 6!
            assert(math.abs(workspace.Carriage.Position.X - 6.0) < 0.05, tostring(workspace.Carriage.Position))
            assert(math.abs(workspace.Carriage.Position.Y - 15.0) < 1e-3)
            assert(math.abs(workspace.Carriage.Position.Z - 25.0) < 1e-3)

            -- Switch Hinge to Servo with TargetAngle = 60 clamped by UpperAngle = 45, and Prismatic to Motor (-10)
            local hinge = workspace:FindFirstChildWhichIsA("HingeConstraint", true)
            hinge.ActuatorType = Enum.ActuatorType.Servo
            hinge.ServoMaxTorque = 1e6
            hinge.AngularSpeed = 20
            hinge.LimitsEnabled = true
            hinge.LowerAngle = -30
            hinge.UpperAngle = 45
            hinge.TargetAngle = 60

            local slider = workspace:FindFirstChild("Slider", true)
            slider.ActuatorType = Enum.ActuatorType.Motor
            slider.MotorMaxForce = 1e6
            slider.Velocity = -20
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 45, 1.0 / 60.0);
        lua.load(
            r#"
            local hinge = workspace:FindFirstChildWhichIsA("HingeConstraint", true)
            assert(math.abs(hinge.CurrentAngle - 45.0) < 1.0, tostring(hinge.CurrentAngle))
            assert(math.abs(workspace.Carriage.Position.X - (-2.0)) < 0.05, tostring(workspace.Carriage.Position))
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn custom_physical_properties_bounce_friction_dynamic_collisions_no_collision_and_void_height() {
        let (lua, ctx, sched) = setup_world(vec![json!({
            "id": "server_void_part",
            "class_name": "Part",
            "name": "ServerVoidPart",
            "parent": "ws",
            "server_owned": true,
            "properties": {
                "Anchored": false,
                "CanCollide": false,
                "Size": {"$vector3": [2.0, 2.0, 2.0]},
                "CFrame": {"$cframe": {"position": [0.0, -600.0, 0.0], "rotation": [1,0,0,0,1,0,0,0,1]}}
            }
        })]);

        lua.load(
            r#"
            setphysicsenabled(true)
            workspace.FallenPartsDestroyHeight = -50

            -- 1. Bouncy ball (Elasticity = 0.9) vs dull ball (Elasticity = 0.0) dropped from Y = 11
            local bouncy = Instance.new("Part", workspace)
            bouncy.Name = "BouncyBall"
            bouncy.Anchored = false
            bouncy.Size = Vector3.new(2, 2, 2)
            bouncy.CFrame = CFrame.new(-20, 11, 0)
            bouncy.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.3, 0.9)

            -- 2. Ice slider (Friction = 0.0) vs Rubber slider (Friction = 2.0) on Baseplate (Y = 1)
            local ice = Instance.new("Part", workspace)
            ice.Name = "IceBlock"
            ice.Anchored = false
            ice.Size = Vector3.new(2, 2, 2)
            ice.CFrame = CFrame.new(0, 1, -30)
            ice.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.0, 0.0)
            ice.AssemblyLinearVelocity = Vector3.new(20, 0, 0)

            local rubber = Instance.new("Part", workspace)
            rubber.Name = "RubberBlock"
            rubber.Anchored = false
            rubber.Size = Vector3.new(2, 2, 2)
            rubber.CFrame = CFrame.new(0, 1, -40)
            rubber.CustomPhysicalProperties = PhysicalProperties.new(1.0, 2.0, 0.0)
            rubber.AssemblyLinearVelocity = Vector3.new(20, 0, 0)

            -- 3. Dynamic Part-vs-Part elastic collision (CueBall -> TargetBall) + Touched signal
            dyn_touches = 0
            local cue = Instance.new("Part", workspace)
            cue.Name = "CueBall"
            cue.Anchored = false
            cue.Size = Vector3.new(2, 2, 2)
            cue.CFrame = CFrame.new(-5, 1, 30)
            cue.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.0, 1.0)
            cue.AssemblyLinearVelocity = Vector3.new(24, 0, 0)
            cue.Touched:Connect(function(other)
                if other.Name == "TargetBall" then dyn_touches += 1 end
            end)

            local target = Instance.new("Part", workspace)
            target.Name = "TargetBall"
            target.Anchored = false
            target.Size = Vector3.new(2, 2, 2)
            target.CFrame = CFrame.new(2, 1, 30)
            target.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.0, 1.0)

            -- 4. NoCollisionConstraint lets GhostA pass straight through GhostB
            local ga = Instance.new("Part", workspace)
            ga.Name = "GhostA"
            ga.Anchored = false
            ga.Size = Vector3.new(2, 2, 2)
            ga.CFrame = CFrame.new(-5, 1, 45)
            ga.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.0, 0.0)
            ga.AssemblyLinearVelocity = Vector3.new(30, 0, 0)

            local gb = Instance.new("Part", workspace)
            gb.Name = "GhostB"
            gb.Anchored = false
            gb.Size = Vector3.new(2, 2, 2)
            gb.CFrame = CFrame.new(2, 1, 45)
            gb.CustomPhysicalProperties = PhysicalProperties.new(1.0, 0.0, 0.0)

            local ncc = Instance.new("NoCollisionConstraint", ga)
            ncc.Part0 = ga
            ncc.Part1 = gb

            -- 5. Debris spawned off Baseplate falls below FallenPartsDestroyHeight (-50) and gets destroyed!
            local debris = Instance.new("Part", workspace)
            debris.Name = "VoidDebris"
            debris.Anchored = false
            debris.CanCollide = false
            debris.CFrame = CFrame.new(400, -40, 400)
            debris.AssemblyLinearVelocity = Vector3.new(0, -40, 0)
        "#,
        )
        .exec()
        .unwrap();

        // After 28 frames (~0.467s), BouncyBall hit Baseplate around 0.32s and rebounded high above Y = 5!
        pump_frames(&lua, &ctx, &sched, 28, 1.0 / 60.0);
        lua.load(
            r#"
            assert(workspace.BouncyBall.Position.Y > 5.0, "expected bounce > 5, got " .. tostring(workspace.BouncyBall.Position.Y))
            assert(workspace.IceBlock.Position.X > 8.5, tostring(workspace.IceBlock.Position.X))
            assert(workspace.RubberBlock.Position.X < 1.0 and math.abs(workspace.RubberBlock.AssemblyLinearVelocity.X) < 1e-3)
            assert(dyn_touches >= 1, "expected CueBall.Touched to fire on TargetBall")
            assert(workspace.TargetBall.Position.X > 5.0, tostring(workspace.TargetBall.Position.X))
            -- GhostA passed clean through GhostB at X = 2 without moving GhostB!
            assert(workspace.GhostA.Position.X > 7.0, tostring(workspace.GhostA.Position.X))
            assert(math.abs(workspace.GhostB.Position.X - 2.0) < 1e-3, tostring(workspace.GhostB.Position.X))
            -- VoidDebris fell below -50 and was destroyed, while server_owned ServerVoidPart stayed untouched!
            assert(workspace:FindFirstChild("VoidDebris") == nil)
            assert(workspace:FindFirstChild("ServerVoidPart") ~= nil)
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn frame_reply_does_not_consume_new_motion_before_the_next_step() {
        let (lua, ctx, _) = hero_world();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        lua.load(r#"
            local box = Instance.new("Part", workspace)
            box.Name = "Falling"
            box.CFrame = CFrame.new(20,15,0)
            box.AssemblyLinearVelocity = Vector3.new(0,-2,0)
            workspace.Hero.Humanoid:MoveTo(Vector3.new(30,3,0))
        "#).exec().unwrap();
        before_frame_reply(&lua, &ctx);
        let reply = std::mem::take(&mut ctx.borrow_mut().effects);
        assert!(!reply["movement_intents"].as_array().unwrap().is_empty());
        assert!(!reply["mutations"].as_array().unwrap().is_empty());
        step_auto(&lua, &ctx, 1./60.).unwrap();
        lua.load(r#"
            assert(workspace.Falling.Position.Y < 15, "lost velocity")
            assert(workspace.Hero.HumanoidRootPart.Position.X > 0, "lost walk")
        "#).exec().unwrap();
    }

    #[test]
    fn ordinary_gameplay_fixture_runs_to_completion_on_heartbeat() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        let script = lua.load(include_str!("../../tests/fixtures/offline-gameplay-regressions.luau"))
            .set_name("offline-gameplay-regressions")
            .into_function().unwrap();
        lua.globals().set("test_scene", script).unwrap();
        lua.load("task.spawn(function() completed_checksum = test_scene() end)").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 222, 1./60.);
        lua.load("assert(completed_checksum == 8037)").exec().unwrap();
    }

    #[test]
    fn static_scene_tracks_edits_without_rebuilding_for_moving_parts() {
        let (lua, _, _) = setup_world(Vec::new());
        lua.load(r#"
            box = Instance.new("Part", workspace)
            box.CFrame = CFrame.new(10,20,0)
            workspace:StepPhysics(1/60)
        "#).exec().unwrap();
        let state = ensure_state(&lua);
        let sample = || state.borrow().scene.clone().unwrap();
        let first = sample();
        lua.load("workspace:StepPhysics(1/60)").exec().unwrap();
        assert!(Rc::ptr_eq(&first, &sample()));
        lua.load(r#"
            workspace.Baseplate.Color = Color3.new(1,0,0)
            workspace.Baseplate.Transparency = 0.25
            workspace:StepPhysics(1/60)
        "#).exec().unwrap();
        assert!(Rc::ptr_eq(&first, &sample()), "resampled a painted floor during active physics");
        let before = first.fixed[0].bounds.max[1];
        lua.load(r#"
            workspace.Baseplate.CFrame = CFrame.new(0,-12,0)
            workspace.Baseplate.Transparency = 0.5
            workspace:StepPhysics(1/60)
        "#).exec().unwrap();
        assert_eq!(first.fixed[0].bounds.max[1], before, "outer step was mutated");
        assert_eq!(sample().fixed[0].bounds.max[1], -10.);
        lua.load("box.Anchored = true; workspace:StepPhysics(1/60)").exec().unwrap();
        assert_eq!(sample().fixed.len(), 2);
        assert!(sample().dynamic.is_empty());
        lua.load("box.Anchored = false; workspace:StepPhysics(1/60)").exec().unwrap();
        assert_eq!(sample().dynamic.len(), 1);
        assert_eq!(sample().fixed.len(), 1);
    }

    #[test]
    fn decorative_edits_reuse_scenery_but_a_solid_platform_stops_the_fall() {
        let (lua, ctx, _) = setup_world(Vec::new());
        lua.load(r#"
            prop = Instance.new("Part", workspace)
            prop.Anchored = true
            prop.Size = Vector3.new(10,2,10)
            prop.CanCollide, prop.CanTouch = false, false
            box = Instance.new("Part", workspace)
            box.CFrame = CFrame.new(0,18,0)
            box.Size = Vector3.new(2,2,2)
            box.AssemblyLinearVelocity = Vector3.new(0,-1,0)
        "#).exec().unwrap();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        let state = ensure_state(&lua);
        let scene = state.borrow().scene.clone().unwrap();
        assert_eq!(scene.fixed.len(), 1);
        lua.load("prop.CFrame = CFrame.new(0,9,0)").exec().unwrap();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        assert!(Rc::ptr_eq(&scene, state.borrow().scene.as_ref().unwrap()),
            "rebuilt scenery for an animated decoration");
        lua.load("prop.CanCollide = true").exec().unwrap();
        for _ in 0..40 {
            step_auto(&lua, &ctx, 1./60.).unwrap();
        }
        lua.load("assert(math.abs(box.Position.Y - 11) < 0.01)").exec().unwrap();
        assert_eq!(state.borrow().scene.as_ref().unwrap().fixed.len(), 2);
    }

    #[test]
    fn temporary_values_reuse_scenery_but_a_container_move_changes_membership() {
        let (lua, ctx, _) = setup_world(Vec::new());
        lua.load(r#"
            folder = Instance.new("Folder")
            shelf = Instance.new("Part", folder)
            shelf.Anchored = true
            shelf.CFrame = CFrame.new(0,12,0)
            shelf.Size = Vector3.new(20,2,20)
            box = Instance.new("Part", workspace)
            box.Size = Vector3.new(2,2,2)
            box.CFrame = CFrame.new(0,18,0)
            box.AssemblyLinearVelocity = Vector3.new(0,-2,0)
        "#).exec().unwrap();
        step_auto(&lua, &ctx, 1./60.).unwrap();
        let state = ensure_state(&lua);
        let scene = state.borrow().scene.clone().unwrap();
        for _ in 0..6 {
            lua.load("local v = Instance.new('IntValue', workspace); v:Destroy()").exec().unwrap();
            step_auto(&lua, &ctx, 1./60.).unwrap();
            assert!(Rc::ptr_eq(&scene, state.borrow().scene.as_ref().unwrap()), "reread scenery for a score");
        }
        lua.load("folder.Parent = workspace").exec().unwrap();
        for _ in 0..30 {
            step_auto(&lua, &ctx, 1./60.).unwrap();
        }
        lua.load("assert(math.abs(box.Position.Y-14)<0.01)").exec().unwrap();
        lua.load("folder.Parent = nil").exec().unwrap();
        for _ in 0..40 {
            step_auto(&lua, &ctx, 1./60.).unwrap();
        }
        lua.load("assert(math.abs(box.Position.Y-1)<0.01)").exec().unwrap();
    }

    #[test]
    fn scan_ignores_values_but_follows_parts_through_reparented_folders() {
        let (lua, ctx, _) = setup_world(Vec::new());
        let state = ensure_state(&lua);
        lua.load(r#"
            group = Instance.new("Folder", workspace)
            preview = Instance.new("WorldModel", workspace)
            for i=1,256 do Instance.new("NumberValue", group) end
            body = Instance.new("Part", group)
            Instance.new("BodyForce", body)
        "#).exec().unwrap();
        let scan = workspace_scan(&ctx, &state, "ws");
        assert_eq!(scan.parts.len(), 2);
        assert_eq!(scan.controls.len(), 1);
        assert_eq!(scan.set.len(), 2);
        assert!(Rc::ptr_eq(&scan, &workspace_scan(&ctx, &state, "ws")));
        lua.load("group.Parent=preview").exec().unwrap();
        let moved = workspace_scan(&ctx, &state, "ws");
        assert_eq!(moved.parts.len(), 1);
        assert!(moved.controls.is_empty());
        lua.load("group.Parent=workspace").exec().unwrap();
        let back = workspace_scan(&ctx, &state, "ws");
        assert_eq!(back.parts.len(), 2);
        assert_eq!(back.controls.len(), 1);
    }

    /// Developer timing probe: run by name with --ignored --nocapture.
    /// Construction and the cold scene scan are outside the timed samples.
    #[test]
    #[ignore = "manual timing probe for large, mostly static scenes"]
    fn profile_mixed_scene_steps() {
        let mut nodes = Vec::with_capacity(24_576);
        for i in 0..8192 {
            let id = format!("scenery{i}");
            nodes.push(json!({
                "id":id,"class_name":"Part","name":"Scenery","parent":"ws",
                "properties":{"Anchored":true,"CanCollide":true,"CanTouch":true,
                    "Size":{"$vector3":[2,2,2]},
                    "CFrame":{"$cframe":{"position":[-1000-i,0,0],"rotation":IDENTITY_ROT}}}
            }));
            for class in ["StringValue", "NumberValue"] {
                nodes.push(json!({"id":format!("{class}{i}"),"class_name":class,"parent":id}));
            }
        }
        let (lua, _ctx, _sched) = setup_world(nodes);
        lua.load(r#"
            probe = Instance.new("Part", workspace)
            probe.Size = Vector3.new(2,2,2)
            probe.CFrame = CFrame.new(0,12,0)
            workspace:StepPhysics(0.5)
        "#).exec().unwrap();
        let step: mlua::Function = lua.load(r#"
            return function()
                for i = 1, 30 do workspace:StepPhysics(1/60) end
                assert(math.abs(probe.Position.Y-1)<0.01)
                assert(probe:GetTouchingParts()[1]==workspace.Baseplate)
            end
        "#).eval().unwrap();
        let mut samples = [0u128; 5];
        for sample in &mut samples {
            let start = Instant::now();
            step.call::<()>(()).unwrap();
            *sample = start.elapsed().as_micros();
        }
        samples.sort_unstable();
        eprintln!("mixed scene: {samples:?} us/30 steps; median {} us/step", samples[2]/30);
    }

    #[test]
    fn scenery_blocks_follow_a_late_floor_into_and_out_of_the_room() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            for i=1,96 do
                local p = Instance.new("Part", workspace)
                p.Size = Vector3.new(16,2,16)
                p.Anchored = true
                p.CFrame = CFrame.new(1000+i*20,10,0)
                if i == 65 then platform = p end
            end
            box = Instance.new("Part",workspace)
            box.Size = Vector3.new(2,2,2)
            box.CFrame = CFrame.new(0,20,0)
            box.AssemblyLinearVelocity = Vector3.new(0,-1,0)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 1, 1./60.);
        let state = ensure_state(&lua);
        let nearby = || {
            let st = state.borrow();
            let scene = st.scene.as_ref().unwrap();
            let region = Aabb3::from_center_extents([0., 10., 0.], [1.;3]);
            let count = scene.nearby(region).count();
            assert!(count < scene.fixed.len());
            count
        };
        let before = nearby();
        lua.load("platform.CFrame = CFrame.new(0,10,0)").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 45, 1./60.);
        assert_eq!(nearby(), before + FIXED_BLOCK);
        lua.load(r#"
            assert(math.abs(box.Position.Y - 12)<0.01)
            assert(box:GetTouchingParts()[1] == platform)
            platform.CFrame = CFrame.new(3000,10,0)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 45, 1./60.);
        assert_eq!(nearby(), before);
        lua.load(r#"
            assert(math.abs(box.Position.Y - 1)<0.01)
            assert(box:GetTouchingParts()[1] == workspace.Baseplate)
        "#).exec().unwrap();
    }

    #[test]
    fn late_floor_wall_and_voxels_survive_large_scenery() {
        // Plenty of collidable scenery is loaded before the player's room.
        // None of these platforms is anywhere near the moving parts.
        let scenery = (0..8_192)
            .map(|i| json!({
                "id":format!("scenery{i}"),"class_name":"Part","name":"Scenery","parent":"ws",
                "properties":{
                    "Anchored":true,"CanCollide":true,"CanTouch":true,
                    "Size":{"$vector3":[2,2,2]},
                    "CFrame":{"$cframe":{"position":[-1000 - i,0,0],"rotation":IDENTITY_ROT}}
                }
            }))
            .collect();
        let (lua, _ctx, _sched) = setup_world(scenery);
        lua.load(r#"
            local function part(name, anchored, x, y, z, width, height, depth)
                local p = Instance.new("Part")
                p.Name, p.Anchored = name, anchored
                p.Size = Vector3.new(width, height, depth)
                p.CFrame = CFrame.new(x, y, z)
                p.Parent = workspace
                return p
            end
            local floor = part("LateFloor", true, 4000, 19, 0, 40, 2, 20)
            local wall = part("LateWall", true, 4010, 25, 0, 2, 10, 20)
            local probe = part("Probe", false, 4000, 26, 0, 2, 2, 2)
            local crate = part("Crate", false, 4050, 28, 0, 2, 2, 2)
            workspace.Terrain:FillBlock(CFrame.new(4050, 22, 0), Vector3.new(16, 4, 16), Enum.Material.Grass)
            workspace:StepPhysics(0.4)
            assert(math.abs(probe.Position.Y - 21) < 0.05, "floor: "..tostring(probe.Position))
            assert(math.abs(crate.Position.Y - 25) < 0.05, "terrain: "..tostring(crate.Position))
            workspace.Gravity = 0
            probe.AssemblyLinearVelocity = Vector3.new(60, 0, 0)
            workspace:StepPhysics(0.2)
            assert(math.abs(probe.Position.X - 4008) < 0.05, "wall: "..tostring(probe.Position))
            wall.CanCollide = false
            probe.AssemblyLinearVelocity = Vector3.new(60, 0, 0)
            workspace:StepPhysics(0.1)
            assert(probe.Position.X > 4012, "disabled wall: "..tostring(probe.Position))
            workspace.Gravity = 196.2
            floor:Destroy()
            workspace.Terrain:Clear()
            workspace:StepPhysics(0.3)
            assert(probe.Position.Y < 20 and crate.Position.Y < 24, "removed floors still collide")
        "#).exec().unwrap();
    }

    #[test]
    fn host_grid_changes_wake_only_overlapping_sleepers_on_parts() {
        let grid = |solid| json!({
            "kind":"voxel_grid","origin":[-7,0,-2],"cell_size":[5,3,4],
            "dimensions":[4,1,1],"occupancy":[true,false,solid,true],
            "materials":[1792,896,896,2048]
        });
        let (lua,ctx,sched) = setup_world(vec![json!({
            "id":"land","name":"Terrain","class_name":"Terrain","parent":"ws","server_owned":true,
            "properties":{"CanCollide":true,"CanTouch":true,"CollisionGeometry":grid(false)}
        })]);
        lua.load(r#"
            function box(x)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,4,0)
                p.AssemblyLinearVelocity=-Vector3.yAxis
                return p
            end
            hit,air,empty,outside=box(2.5),box(-5),box(-1),box(-15)
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,40,1./60.);
        let st=ensure_state(&lua);
        assert_eq!(st.borrow().sleeping.len(),4);
        world::set_engine_property(&ctx,"land","CollisionGeometry",grid(true),None).unwrap();
        refresh_sleepers(&ctx,&mut st.borrow_mut(),"ws");
        assert_eq!(st.borrow().sleeping.len(),3);
        pump_frames(&lua,&ctx,&sched,3,1./60.);
        lua.load(r#"
            assert(math.abs(hit.Position.X-2)<.01,tostring(hit.Position))
            assert(table.find(hit:GetTouchingParts(),workspace.Terrain))
        "#).exec().unwrap();
        world::set_engine_property(&ctx,"land","CollisionGeometry",grid(false),None).unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        lua.load("assert(not table.find(hit:GetTouchingParts(),workspace.Terrain))").exec().unwrap();
        assert_eq!(st.borrow().sleeping.len(),4);
        // Exercise the automatic path with no direct refresh. Shift the
        // grid left by half a stud and use the common material instead.
        let mut shifted = grid(true);
        shifted["origin"] = json!([-7.5,0,-2]);
        shifted["occupancy"] = json!([false,false,true,false]);
        shifted.as_object_mut().unwrap().remove("materials");
        shifted["material"] = json!({"$enum":{"type":"Material","value":896}});
        world::set_engine_property(&ctx,"land","CollisionGeometry",shifted,None).unwrap();
        pump_frames(&lua,&ctx,&sched,3,1./60.);
        lua.load(r#"
            assert(math.abs(hit.Position.X-1.5)<.01,tostring(hit.Position))
            assert(math.abs(empty.Position.X+1)<.01)
            assert(table.find(hit:GetTouchingParts(),workspace.Terrain))
        "#).exec().unwrap();
    }

    #[test]
    fn separation_uses_available_wall_clearance_and_respects_filters() {
        let (lua, _, _) = setup_world(Vec::new());
        lua.load(r#"
            workspace.Gravity=0
            local function box(x)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,20,0)
                return p
            end
            local a,b,wall=box(0),box(1.5),box(3.625)
            wall.Anchored=true
            workspace:StepPhysics(1/240)
            local function check(x,y)
                local ax,bx=a.Position.X,b.Position.X
                assert(math.abs(ax-x)<.001 and math.abs(bx-y)<.001,ax..", "..bx)
            end
            check(-.375,1.625)
            local filter=Instance.new("NoCollisionConstraint",workspace)
            filter.Part0=b
            filter.Part1=wall
            a.Position=Vector3.new(0,20,0)
            b.Position=Vector3.new(1.5,20,0)
            workspace:StepPhysics(1/240)
            check(-.25,1.75)
        "#).exec().unwrap();
    }

    #[test]
    fn grounded_stack_respects_a_low_ceiling_and_expands_when_lifted() {
        for reverse in [false, true] {
            let (lua, ctx, sched) = setup_world(Vec::new());
            lua.globals().set("reverse", reverse).unwrap();
            lua.load(r#"
                local function box(y, fixed)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(0,y,0)
                    p.Anchored=fixed
                    p.CanTouch=false
                    if not fixed then p.AssemblyLinearVelocity=-Vector3.yAxis end
                    return p
                end
                roof=box(4.75,true)
                if reverse then
                    upper,lower=box(2.5,false),box(1,false)
                else
                    lower,upper=box(1,false),box(2.5,false)
                end
                function check(y)
                    assert(math.abs(lower.Position.Y-1)<.001,tostring(lower.Position))
                    assert(math.abs(upper.Position.Y-y)<.001,tostring(upper.Position))
                end
            "#).exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 5, 1./60.);
            lua.load("check(2.75)").exec().unwrap();
            assert_eq!(ensure_state(&lua).borrow().sleeping.len(), 2);
            lua.load("roof.Position=Vector3.new(0,10,0)").exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 5, 1./60.);
            lua.load("check(3)").exec().unwrap();
            assert_eq!(ensure_state(&lua).borrow().sleeping.len(), 2);
        }
    }

    #[test]
    fn cancelling_corrections_in_a_confined_row_allow_sleep() {
        let (lua, ctx, sched) = setup_world(Vec::new());
        lua.load(r#"
            local function box(x, anchored)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,1,0)
                p.Anchored=anchored
                if not anchored then p.AssemblyLinearVelocity=-Vector3.yAxis end
                return p
            end
            box(-4,true)
            wall=box(3.5,true)
            wall.CanTouch=false
            a,b,c=box(-2,false),box(0,false),box(1.5,false)
        "#).exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 20, 1./60.);
        lua.load(r#"
            assert(a.Position.X>=-2.001 and c.Position.X<=1.501)
            assert(a.Position.X<b.Position.X and b.Position.X<c.Position.X)
        "#).exec().unwrap();
        assert_eq!(ensure_state(&lua).borrow().sleeping.len(), 3);
        lua.load("wall:Destroy()").exec().unwrap();
        pump_frames(&lua, &ctx, &sched, 30, 1./60.);
        lua.load(r#"
            assert(math.abs(a.Position.X+2)<.001,tostring(a.Position))
            assert(math.abs(b.Position.X)<.001,tostring(b.Position))
            assert(math.abs(c.Position.X-2)<.001,tostring(c.Position))
        "#).exec().unwrap();
        assert_eq!(ensure_state(&lua).borrow().sleeping.len(), 3);
    }

    #[test]
    fn crowded_terrain_displaces_touching_neighbors() {
        check_terrain_row(2, 3);
    }

    #[test]
    fn terrain_push_propagates_along_a_sleeping_row() {
        check_terrain_row(5, 90);
    }

    fn check_terrain_row(count: usize, frames: usize) {
        for reverse in [false, true] {
            let grid = |solid| json!({
                "kind":"voxel_grid","origin":[2.5,0,-2],"cell_size":[5,3,4],
                "dimensions":[1,1,1],"occupancy":[solid],"materials":[896]
            });
            let (lua, ctx, sched) = setup_world(vec![json!({
                "id":"land","name":"Terrain","class_name":"Terrain","parent":"ws","server_owned":true,
                "properties":{"CanCollide":true,"CanTouch":true,"CollisionGeometry":grid(false)}
            })]);
            lua.globals().set("reverse", reverse).unwrap();
            lua.globals().set("count", count).unwrap();
            lua.load(r#"
                local function box(x)
                    local p=Instance.new("Part",workspace)
                    p.Size=Vector3.one*2
                    p.Position=Vector3.new(x,4,0)
                    p.AssemblyLinearVelocity=-Vector3.yAxis
                    return p
                end
                row={}
                for i=1,count do
                    local j=if reverse then count+1-i else i
                    row[j]=box(4-2*j)
                end
            "#).exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 40, 1./60.);
            assert_eq!(ensure_state(&lua).borrow().sleeping.len(), count);
            world::set_engine_property(&ctx, "land", "CollisionGeometry", grid(true), None).unwrap();
            pump_frames(&lua, &ctx, &sched, frames, 1./60.);
            lua.load(r#"
                local xs={}
                for i,p in row do xs[i]=p.Position.X end
                for i,x in xs do
                    assert(math.abs(x-(3.5-2*i))<.001,table.concat(xs,", "))
                end
            "#).exec().unwrap();
            assert_eq!(ensure_state(&lua).borrow().sleeping.len(), count);
        }
    }

    #[test]
    fn distant_voxel_writes_leave_terrain_sleepers_idle() {
        let (lua,ctx,sched) = setup_world(Vec::new());
        lua.load(r#"
            t=workspace.Terrain
            function cell(x,mat)
                t:FillBlock(CFrame.new(x,22,2),Vector3.one*4,mat)
            end
            function box(x)
                cell(x,Enum.Material.Rock)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,28,2)
                p.AssemblyLinearVelocity=-Vector3.yAxis
                return p
            end
            a,b=box(2),box(22)
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,40,1./60.);
        let state=ensure_state(&lua);
        assert_eq!(state.borrow().sleeping.len(),2);
        let before=state.borrow().runs;
        lua.load("cell(82,Enum.Material.Rock); cell(86,Enum.Material.Grass)").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,3,1./60.);
        assert_eq!(state.borrow().runs,before,"distant terrain edit");
        lua.load("cell(2,Enum.Material.Air); cell(6,Enum.Material.Rock)").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        assert_eq!(state.borrow().sleeping.len(),1);
        lua.load(r#"
            assert(a.Position.Y<25 and math.abs(b.Position.Y-25)<.01)
            assert(table.find(b:GetTouchingParts(),t))
            assert(not table.find(a:GetTouchingParts(),t))
        "#).exec().unwrap();
    }

    #[test]
    fn filtered_step_preserves_solid_terrain_wake_without_touch_events() {
        let (lua,ctx,sched) = setup_world(Vec::new());
        lua.load(r#"
            t=workspace.Terrain
            local function box(x)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,4,2)
                p.CanTouch=false
                p.AssemblyLinearVelocity=-Vector3.yAxis
                return p
            end
            a,b=box(3.5),box(-12)
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,40,1./60.);
        let state=ensure_state(&lua);
        assert_eq!(state.borrow().sleeping.len(),2);
        lua.load(r#"
            t:FillBlock(CFrame.new(6,2,2),Vector3.one*4,Enum.Material.Rock)
            workspace:StepPhysics(1/60,{})
            assert(math.abs(a.Position.X-3.5)<.01)
        "#).exec().unwrap();
        assert_eq!(state.borrow().sleeping.len(),1);
        assert_eq!(state.borrow().active_roots.len(),1);
        pump_frames(&lua,&ctx,&sched,3,1./60.);
        lua.load(r#"
            assert(math.abs(a.Position.X-3)<.01,"embedded box "..tostring(a.Position))
            assert(#a:GetTouchingParts()==0)
        "#).exec().unwrap();
    }

    #[test]
    fn new_terrain_wakes_only_nearby_sleepers_on_nonterrain_supports() {
        let (lua,ctx,sched) = setup_world(Vec::new());
        lua.load(r#"
            t=workspace.Terrain
            function box(x)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,4,2)
                p.AssemblyLinearVelocity=-Vector3.yAxis
                return p
            end
            nearBox,farBox=box(3.5),box(-12)
            touches=0
            nearBox.Touched:Connect(function(p) if p==t then touches+=1 end end)
        "#).exec().unwrap();
        pump_frames(&lua,&ctx,&sched,40,1./60.);
        let state=ensure_state(&lua);
        assert_eq!(state.borrow().sleeping.len(),2);
        let before=state.borrow().runs;
        lua.load("t:FillBlock(CFrame.new(42,2,2),Vector3.one*4,Enum.Material.Rock)").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,2,1./60.);
        assert_eq!(state.borrow().runs,before,"distant edit woke sleepers");
        lua.load("t:FillBlock(CFrame.new(6,2,2),Vector3.one*4,Enum.Material.Rock)").exec().unwrap();
        pump_frames(&lua,&ctx,&sched,3,1./60.);
        lua.load(r#"
            assert(math.abs(nearBox.Position.X-3)<.01,"embedded box "..tostring(nearBox.Position))
            assert(touches==1,"terrain contacts "..touches)
            assert(math.abs(farBox.Position.X+12)<.01)
        "#).exec().unwrap();
    }

    #[test]
    fn sleeping_boxes_drop_on_terrain_removal_without_a_velocity_kick() {
        for edit in ["workspace.Terrain:Clear()",
            "workspace.Terrain:FillBlock(CFrame.new(0,22,0), Vector3.new(16,4,16), Enum.Material.Air)"] {
            let (lua, ctx, sched) = setup_world(Vec::new());
            lua.load(r#"
                workspace.Terrain:FillBlock(CFrame.new(0,22,0), Vector3.new(16,4,16), Enum.Material.Grass)
                box = Instance.new("Part", workspace)
                box.Size = Vector3.new(2,2,2)
                box.CFrame = CFrame.new(0,28,0)
                box.CanTouch = false
                box.AssemblyLinearVelocity = Vector3.new(0,-5,0)
            "#).exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 30, 1./60.);
            lua.load("assert(math.abs(box.Position.Y - 25) < 0.01)").exec().unwrap();
            let state = ensure_state(&lua);
            let before = state.borrow().runs;
            pump_frames(&lua, &ctx, &sched, 8, 1./60.);
            assert_eq!(state.borrow().runs, before, "terrain support did not sleep");
            lua.load(edit).exec().unwrap();
            pump_frames(&lua, &ctx, &sched, 40, 1./60.);
            lua.load("assert(math.abs(box.Position.Y - 1) < 0.01, 'hovering at '..box.Position.Y)").exec().unwrap();
        }
    }

    #[test]
    fn snapshot_cut_splits_large_cells_and_keeps_their_neighbors() {
        let (lua, _ctx, _sched) = setup_world(vec![json!({
            "id":"grid","class_name":"Terrain","name":"Terrain","parent":"ws","server_owned":true,
            "properties":{"CanCollide":true,"CollisionGeometry":{
                "kind":"voxel_grid","origin":[-10,16,0],"cell_size":[12,4,4],
                "dimensions":[2,1,1],"occupancy":[true,true],"materials":[896,2048]
            }}
        })]);
        lua.load(r#"
            local t,v,m=workspace.Terrain,Vector3.new,Enum.Material
            local function hit(x) return workspace:Raycast(v(x,28,2),v(0,-16,0)) end
            t:FillBlock(CFrame.new(-2,18,2),v(4,4,4),m.Air)
            assert(not hit(-2) and hit(-6).Material==m.Rock)
            assert(hit(1).Material==m.Rock and hit(3).Material==m.Water)
            t:FillBlock(CFrame.new(2,18,2),v(4,4,4),m.Air)
            assert(not hit(1) and not hit(3) and hit(6).Material==m.Water)
        "#).exec().unwrap();
    }

    #[test]
    fn pasted_air_cuts_snapshot_floor_for_queries_and_physics() {
        let (lua, _ctx, _sched) = setup_world(vec![json!({
            "id":"grid","class_name":"Terrain","name":"Terrain","parent":"ws","server_owned":true,
            "properties":{"CanCollide":true,"CollisionGeometry":{
                "kind":"voxel_grid","origin":[-8,16,0],"cell_size":[2,4,4],
                "dimensions":[8,1,1],"occupancy":vec![true;8],"material":896
            }}
        })]);
        lua.load(r#"
            local t,v,vi=workspace.Terrain,Vector3.new,Vector3int16.new
            local empty=t:CopyRegion(Region3int16.new(vi(0,10,0),vi(1,11,1)))
            local function hit(x) return workspace:Raycast(v(x,28,2),v(0,-16,0)) end
            t:PasteRegion(empty,vi(-1,4,0),false)
            assert(hit(-2) and t:CountCells()==4)
            local p=Instance.new("Part",workspace)
            p.Size=Vector3.one*2
            p.Position=v(-2,24,2)
            workspace:StepPhysics(.3,{p})
            assert(math.abs(p.Position.Y-21)<.02)
            t:PasteRegion(empty,vi(-1,4,0),true)
            assert(t:CountCells()==3,"paste did not cut the snapshot")
            local only=RaycastParams.new()
            only.FilterType=Enum.RaycastFilterType.Include
            only.FilterDescendantsInstances={t}
            assert(not workspace:Raycast(v(-2,28,2),v(0,-16,0),only) and hit(-6) and hit(2),"raycast after cut")
            workspace:StepPhysics(.3,{p})
            assert(p.Position.Y<16,"stale floor")
            p:Destroy()
            t:FillBlock(CFrame.new(2,18,2),v(4,4,4),Enum.Material.Air)
            assert(t:CountCells()==2 and not hit(2),"air fill")
            t:FillRegion(Region3.new(v(4,16,0),v(8,20,4)),4,Enum.Material.Water)
            local params=RaycastParams.new()
            params.IgnoreWater=true
            assert(not workspace:Raycast(v(6,28,2),v(0,-16,0),params),"buried rock")
        "#).exec().unwrap();
    }

    #[test]
    fn custom_terrain_slot_contacts_follow_variant_edits_and_reset() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            local t,v,m=workspace.Terrain,Vector3.new,Enum.Material
            workspace.Gravity=100
            local service=game:GetService("MaterialService")
            local variant=Instance.new("MaterialVariant")
            variant.BaseMaterial=m.Rock
            variant.Name="Polished"
            variant.CustomPhysicalProperties=PhysicalProperties.new(1,0,0)
            variant.Parent=service
            t:SetMaterialSlot(45,m.Rock,"Polished",Color3.new())
            local r=Region3.new(v(0,16,0),v(4,20,4))
            t:WriteVoxelChannels(r,4,{SolidMaterialIndex={{{45}}},SolidOccupancy={{{1}}}})
            local function slide(expected)
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one
                p.Position=v(1,20.5,2)
                p.AssemblyLinearVelocity=v(10,0,0)
                workspace:StepPhysics(.1,{p})
                assert(math.abs(p.AssemblyLinearVelocity.X-expected)<.05,
                    tostring(p.AssemblyLinearVelocity.X).." expected "..expected)
                p:Destroy()
            end
            slide(10)
            variant.CustomPhysicalProperties=PhysicalProperties.new(1,.8,0)
            slide(2)
            variant:Destroy()
            slide(5)
            local other=Instance.new("MaterialVariant")
            other.BaseMaterial=m.Rock
            other.Name="Polished"
            other.CustomPhysicalProperties=PhysicalProperties.new(1,0,0)
            other.Parent=service
            slide(5)
            t:SetMaterialSlot(45,m.Ice,"",Color3.new())
            slide(9.8)
            t:ResetMaterialSlot(45)
            slide(10-10*PhysicalProperties.new(m.Grass).Friction)
            assert(t:ReadVoxelChannels(r,4,{"SolidMaterialIndex"}).SolidMaterialIndex[1][1][1]==45)
        "#).exec().unwrap();
    }

    #[test]
    fn snapshot_and_edited_terrain_use_the_same_material_friction() {
        let (lua, _ctx, _sched) = setup_world(vec![json!({
            "id":"ice_sheet","class_name":"Terrain","name":"Terrain","parent":"ws","server_owned":true,
            "properties":{"CanCollide":true,"CollisionGeometry":{
                "kind":"voxel_grid","origin":[-16,16,-16],"cell_size":[64,4,8],
                "dimensions":[1,1,2],"occupancy":[true,true],"materials":[1536,896]
            }}
        })]);
        lua.load(r#"
            local v,cf,m=Vector3.new,CFrame.new,Enum.Material
            workspace.Gravity=100
            local t=workspace.Terrain
            t:FillBlock(cf(16,18,4),v(64,4,8),m.Ice)
            t:FillBlock(cf(16,18,12),v(64,4,8),m.Rock)
            local function slide()
                local parts={}
                for i,z in {-12,-4,4,12} do
                    local p=Instance.new("Part",workspace)
                    p.Size=v(2,2,2)
                    p.CFrame=cf(0,21,z)
                    p.AssemblyLinearVelocity=v(24,0,0)
                    parts[i]=p
                end
                workspace:StepPhysics(.3,parts)
                local speeds={}
                for i,p in parts do
                    assert(math.abs(p.Position.Y-21)<.02,"lost floor")
                    speeds[i]=p.AssemblyLinearVelocity.X
                    p:Destroy()
                end
                return speeds
            end
            local s=slide()
            assert(s[1]>s[2]+5 and s[3]>s[4]+5,table.concat(s,","))
            assert(math.abs(s[1]-s[3])<.01 and math.abs(s[2]-s[4])<.01)
            t:ReplaceMaterial(Region3.new(v(-16,16,-16),v(48,20,16)),4,m.Ice,m.Rock)
            local updated=slide()
            for _,speed in updated do assert(math.abs(speed-s[2])<.01,"stale material") end
        "#).exec().unwrap();
    }

    #[test]
    fn snapshot_terrain_supports_parts_without_covering_water_or_holes() {
        let mut occupied = Vec::new();
        let mut materials = Vec::new();
        for x in 0..128 {
            for _ in 0..96 {
                occupied.push(!(58..70).contains(&x));
                materials.push(if (80..92).contains(&x) { 2048 } else { 1280 });
            }
        }
        let (lua, _ctx, _sched) = setup_world(vec![json!({
            "id":"grid","class_name":"Terrain","name":"Terrain","parent":"ws","server_owned":true,
            "properties":{"CanCollide":true,"CollisionGeometry":{
                "kind":"voxel_grid","origin":[-64,18,-24],"cell_size":[1,2,0.5],
                "dimensions":[128,1,96],"occupancy":occupied,"materials":materials
            }}
        })]);
        lua.load(r#"
            workspace.Gravity=100
            local bodies={}
            for i,x in {-20,0,22,40} do
                local p=Instance.new("Part",workspace)
                p.Size=Vector3.one*2
                p.Position=Vector3.new(x,28,0)
                p.CustomPhysicalProperties=PhysicalProperties.new(10,0,0,100,100)
                bodies[i]=p
            end
            workspace:StepPhysics(.65,bodies)
            for i,p in bodies do
                if i==1 or i==4 then
                    assert(math.abs(p.Position.Y-21)<.02,i..": "..tostring(p.Position))
                else
                    assert(p.Position.Y<18,i..": "..tostring(p.Position))
                end
            end
        "#).exec().unwrap();
    }

    #[test]
    fn terrain_navigation_memory_tracks_edits_routes_and_destruction() {
        let (lua, _ctx, _sched) = setup_world(vec![]);
        lua.load(r#"
            local stats = game:GetService("Stats")
            local function mb(tag) return stats:GetMemoryUsageMbForTag(tag) end
            local terrain, nav = mb("TerrainVoxels"), mb("Navigation")
            local t = workspace.Terrain
            t:FillBlock(CFrame.new(0,20,0), Vector3.new(32,8,32), Enum.Material.Rock)
            assert(mb("TerrainVoxels") > terrain and mb("Navigation") == nav)
            t:Clear()
            assert(mb("TerrainVoxels") == terrain)
            local service = game:GetService("PathfindingService")
            local path = service:CreatePath({Costs={Grass=3}})
            local costs = mb("Navigation")
            assert(costs > nav)
            path:ComputeAsync(Vector3.new(0,2,0), Vector3.new(80,2,0))
            assert(#path:GetWaypoints() > 1 and mb("Navigation") > costs)
            local folder = Instance.new("Folder")
            path.Parent = folder
            assert(folder:FindFirstChild("Path") == path and #folder:GetChildren() == 1)
            folder:Destroy()
            assert(path.Parent == nil)
            assert(mb("Navigation") == nav)
        "#).exec().unwrap();
    }

    #[test]
    fn falling_parts_land_on_sparse_terrain_fill_block_and_drop_when_cleared() {
        let (lua, ctx, sched) = setup_world(vec![]);
        lua.load(
            r#"
            setphysicsenabled(true)
            workspace.Terrain:FillBlock(CFrame.new(0, 22, 0), Vector3.new(16, 4, 16), Enum.Material.Grass)
            local cratePart = Instance.new("Part", workspace)
            cratePart.Name = "TerrainCrate"
            cratePart.Anchored = false
            cratePart.Size = Vector3.new(2, 2, 2)
            cratePart.CFrame = CFrame.new(0, 28, 0)
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 30, 1.0 / 60.0);
        lua.load(
            r#"
            -- Top of FillBlock is Y = 24, so a 2x2x2 part rests at Y = 25!
            assert(math.abs(workspace.TerrainCrate.Position.Y - 25.0) < 0.05, tostring(workspace.TerrainCrate.Position.Y))
            workspace.Terrain:Clear()
            workspace.TerrainCrate.AssemblyLinearVelocity = Vector3.new(0, -5, 0)
        "#,
        )
        .exec()
        .unwrap();

        pump_frames(&lua, &ctx, &sched, 25, 1.0 / 60.0);
        lua.load(
            r#"
            assert(workspace.TerrainCrate.Position.Y < 20.0, tostring(workspace.TerrainCrate.Position.Y))
        "#,
        )
        .exec()
        .unwrap();
    }
}
