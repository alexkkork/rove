//! Live `scene.*` requests: the live 3D view's scene stream. A viewer
//! subscribes, then pulls RSC1 frames (crate::scene_format): a first snapshot
//! in parts, then deltas from the world's sync log, culled by distance and
//! budgeted; meshes come through `scene.asset` from the session's own asset
//! backend, fetched off the owner thread.
//!
//! Owned by the scene build (features wave C, ~/relcheck/features/wave-c-arch.md
//! section 4.2); this is the scaffold's stub. `run` answers one request on the
//! VM owner thread, `tick` runs every frame (keep it to an early return when
//! nothing is subscribed), `reset` forgets everything when the session's VM ends.
use super::Emit;
use crate::runtime_owner::Runtime;
use serde_json::Value;

/// Whether this build answers `scene.*` requests (reported by `live.status`).
pub const CAPABLE: bool = false;

#[derive(Default)]
pub struct State {}

pub fn run(state: &mut State, vm: &mut Runtime, verb: &str, args: &Value, emit: Emit<'_>) -> Result<Value, String> {
    let _ = (state, vm, args, emit);
    Err(format!("This Rove worker doesn't support scene.{verb} yet; update Rove and relaunch the client"))
}

pub fn tick(state: &mut State, vm: &mut Runtime, emit: Emit<'_>) {
    let _ = (state, vm, emit);
}

pub fn reset(state: &mut State) {
    let _ = state;
}
