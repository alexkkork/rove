//! Touched and TouchEnded between the local player's character and the parts
//! scripts listen on, while the live session's simulator drives the character.
//!
//! Local physics leaves such a character out (it neither steps nor touch-tests
//! it), so a LocalScript's `part.Touched` never fired when the player's own
//! character met the part: walking into it, or a script moving an anchored part
//! onto the standing character. A real client finds these contacts in its own
//! simulation of its character, whatever moved. sUNC's getconnections test does
//! the latter: it moves the anchored "I AM SUNC_0" part onto the idle character
//! and waits for its Touched connection to run.
//!
//! Only parts with a local Touched or TouchEnded connection are tested, against
//! each part of the character (oriented boxes of Size), once a frame.

use super::super::{signals, world};
use super::local_physics;
use mlua::{Lua, MultiValue};
use std::collections::BTreeSet;
use std::rc::Rc;

/// Listener parts tested a frame; beyond this the rest wait for a later frame.
const MAX_LISTENERS: usize = 2_048;
/// Contact pairs kept at once.
const MAX_PAIRS: usize = 1_024;
/// Faces that meet count as touching, as Roblox's contact tolerance does.
const CONTACT_MARGIN: f64 = 1.0e-3;

/// The (listener part, character part) pairs touching after the last frame.
#[derive(Default)]
struct ActiveContacts {
    world: usize,
    pairs: BTreeSet<(String, String)>,
}

#[derive(Clone, Copy)]
struct Box3 {
    center: [f64; 3],
    axes: [[f64; 3]; 3],
    half: [f64; 3],
    extents: [f64; 3],
}

impl Box3 {
    fn of(ctx: &world::WorldRef, id: &str) -> Option<Self> {
        let (center, r) = local_physics::read_part_frame(ctx, id)?;
        let size = local_physics::read_part_size(ctx, id)?;
        let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
        let axes = [[r[0], r[3], r[6]], [r[1], r[4], r[7]], [r[2], r[5], r[8]]];
        let extents = [
            r[0].abs() * half[0] + r[1].abs() * half[1] + r[2].abs() * half[2],
            r[3].abs() * half[0] + r[4].abs() * half[1] + r[5].abs() * half[2],
            r[6].abs() * half[0] + r[7].abs() * half[1] + r[8].abs() * half[2],
        ];
        (center.iter().chain(&half).all(|v| v.is_finite())).then_some(Self { center, axes, half, extents })
    }

    fn bounds_overlap(&self, min: [f64; 3], max: [f64; 3]) -> bool {
        (0..3).all(|i| {
            self.center[i] - self.extents[i] <= max[i] + CONTACT_MARGIN
                && self.center[i] + self.extents[i] >= min[i] - CONTACT_MARGIN
        })
    }

    /// Separating-axis test of two oriented boxes.
    fn overlaps(&self, other: &Self) -> bool {
        if !other.bounds_overlap(
            std::array::from_fn(|i| self.center[i] - self.extents[i]),
            std::array::from_fn(|i| self.center[i] + self.extents[i]),
        ) {
            return false;
        }
        let dot = |x: [f64; 3], y: [f64; 3]| x[0] * y[0] + x[1] * y[1] + x[2] * y[2];
        let delta: [f64; 3] = std::array::from_fn(|i| other.center[i] - self.center[i]);
        let separated = |axis: [f64; 3]| {
            let length = dot(axis, axis).sqrt();
            if length < 1.0e-9 {
                return false;
            }
            let ra: f64 = (0..3).map(|k| self.half[k] * dot(axis, self.axes[k]).abs()).sum();
            let rb: f64 = (0..3).map(|k| other.half[k] * dot(axis, other.axes[k]).abs()).sum();
            dot(axis, delta).abs() > ra + rb + CONTACT_MARGIN * length
        };
        for axis in self.axes.iter().chain(other.axes.iter()) {
            if separated(*axis) {
                return false;
            }
        }
        for x in self.axes {
            for y in other.axes {
                let cross = [
                    x[1] * y[2] - x[2] * y[1],
                    x[2] * y[0] - x[0] * y[2],
                    x[0] * y[1] - x[1] * y[0],
                ];
                if separated(cross) {
                    return false;
                }
            }
        }
        true
    }
}

/// A MeshPart or union touches with the hulls in its PhysicalConfigData when
/// they decode (as the touches the server gets, `owned_part_scene`), else its
/// box. `hulls` caches the listener's hulls in world space across its parts.
fn within_hulls(
    ctx: &world::WorldRef,
    listener: &str,
    shape: &Box3,
    part: &Box3,
    hulls: &mut Option<Option<Vec<Vec<[f64; 3]>>>>,
) -> bool {
    let world_hulls = hulls.get_or_insert_with(|| {
        if !world::is_a(ctx, listener, "TriangleMeshPart") {
            return None;
        }
        let data = world::get_property(ctx, listener, "PhysicalConfigData").ok()?;
        let decoded = crate::physical_config::hulls(&data)?;
        let size = shape.half.map(|h| h * 2.);
        Some(
            decoded
                .scaled_to(size)
                .into_iter()
                .map(|hull| {
                    hull.into_iter()
                        .map(|p| {
                            std::array::from_fn(|i| {
                                shape.center[i]
                                    + shape.axes[0][i] * p[0]
                                    + shape.axes[1][i] * p[1]
                                    + shape.axes[2][i] * p[2]
                            })
                        })
                        .collect()
                })
                .collect(),
        )
    });
    let Some(world_hulls) = world_hulls else { return true };
    let rotation = [
        part.axes[0][0], part.axes[1][0], part.axes[2][0],
        part.axes[0][1], part.axes[1][1], part.axes[2][1],
        part.axes[0][2], part.axes[1][2], part.axes[2][2],
    ];
    let posed = crate::rust_host::geometry::PosedPrimitive {
        position: part.center,
        rotation,
        size: part.half.map(|h| h * 2.),
        shape: 1,
    };
    world_hulls
        .iter()
        .any(|hull| crate::rust_host::geometry::hull_overlaps_primitive(hull, &posed) == Some(true))
}

fn can_touch(ctx: &world::WorldRef, id: &str) -> bool {
    world::is_a(ctx, id, "BasePart")
        && !world::is_a(ctx, id, "Terrain")
        && local_physics::read_bool(ctx, id, "CanTouch") != Some(false)
}

fn in_workspace(ctx: &world::WorldRef, id: &str, workspace: &str) -> bool {
    let world = ctx.borrow();
    let mut current = world.nodes.live_parent(id);
    for _ in 0..512 {
        match current {
            Some(parent) if parent == workspace => return true,
            Some(parent) => current = world.nodes.live_parent(&parent),
            None => return false,
        }
    }
    false
}

fn store(lua: &Lua, world: usize, pairs: BTreeSet<(String, String)>) {
    lua.set_app_data(ActiveContacts { world, pairs });
}

/// Run once a frame after local physics.
pub(super) fn step(lua: &Lua, ctx: &world::WorldRef) -> mlua::Result<()> {
    if world::uses_actor_namespace(ctx) {
        return Ok(());
    }
    let world_key = Rc::as_ptr(ctx) as usize;
    let previous = lua
        .remove_app_data::<ActiveContacts>()
        .filter(|active| active.world == world_key)
        .map(|active| active.pairs)
        .unwrap_or_default();
    let Some(character) = local_physics::live_driven_character(lua, ctx) else {
        // No character (or local physics owns it): contacts end silently, as on a respawn.
        return Ok(());
    };
    let observed = signals::observed_ids(lua, ctx, &["Touched", "TouchEnded"]);
    if observed.is_empty() && previous.is_empty() {
        return Ok(());
    }
    let workspace = ctx.borrow().services.get("Workspace").cloned();
    let Some(workspace) = workspace else {
        return Ok(());
    };
    let parts: Vec<(String, Box3)> = world::descendants(ctx, &character)
        .into_iter()
        .filter(|id| can_touch(ctx, id))
        .filter_map(|id| Box3::of(ctx, &id).map(|shape| (id, shape)))
        .collect();
    let mut current = BTreeSet::new();
    if !parts.is_empty() {
        let mut min = [f64::INFINITY; 3];
        let mut max = [f64::NEG_INFINITY; 3];
        for (_, shape) in &parts {
            for i in 0..3 {
                min[i] = min[i].min(shape.center[i] - shape.extents[i]);
                max[i] = max[i].max(shape.center[i] + shape.extents[i]);
            }
        }
        let listeners: BTreeSet<&String> = observed.values().flatten().collect();
        for listener in listeners.into_iter().take(MAX_LISTENERS) {
            if parts.iter().any(|(id, _)| id == listener)
                || !ctx.borrow().nodes.is_live(listener)
                || !can_touch(ctx, listener)
                || !in_workspace(ctx, listener, &workspace)
            {
                continue;
            }
            let Some(shape) = Box3::of(ctx, listener) else { continue };
            if !shape.bounds_overlap(min, max) {
                continue;
            }
            let mut hulls = None;
            for (part, part_shape) in &parts {
                if current.len() < MAX_PAIRS
                    && shape.overlaps(part_shape)
                    && within_hulls(ctx, listener, &shape, part_shape, &mut hulls)
                {
                    current.insert((listener.clone(), part.clone()));
                }
            }
        }
    }
    let began: Vec<_> = current.difference(&previous).cloned().collect();
    let ended: Vec<_> = previous.difference(&current).cloned().collect();
    store(lua, world_key, current);
    for (listener, part) in began {
        fire_pair(lua, ctx, &listener, &part, "Touched")?;
    }
    for (listener, part) in ended {
        fire_pair(lua, ctx, &listener, &part, "TouchEnded")?;
    }
    Ok(())
}

/// Each part's signal gets the other part, as a physical contact gives them.
fn fire_pair(lua: &Lua, ctx: &world::WorldRef, a: &str, b: &str, name: &str) -> mlua::Result<()> {
    for (target, other) in [(a, b), (b, a)] {
        let live = {
            let world = ctx.borrow();
            world.nodes.is_live(target) && world.nodes.is_live(other)
        };
        if live && signals::has_receivers(lua, ctx, target, name)? {
            let other = world::instance(lua, ctx, other)?;
            signals::fire(lua, ctx, target, name, MultiValue::from_vec(vec![other]))?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "character_touch_tests.rs"]
mod tests;
