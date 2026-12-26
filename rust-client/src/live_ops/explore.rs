//! Live `explore.*` requests: the game explorer (Dex-like tree, properties,
//! attributes, tags, search, decompile) read straight from the client's own
//! world, never by running Luau.
//!
//! Owned by the explorer build (features wave C, ~/relcheck/features/wave-c-arch.md
//! section 4.1); this is the scaffold's stub. `run` answers one request on the
//! VM owner thread, `tick` runs every frame (keep it to an early return when
//! nothing is pending), `reset` forgets everything when the session's VM ends.
use super::Emit;
use crate::runtime_owner::Runtime;
use serde_json::Value;

/// Whether this build answers `explore.*` requests (reported by `live.status`).
pub const CAPABLE: bool = false;

#[derive(Default)]
pub struct State {}

pub fn run(state: &mut State, vm: &mut Runtime, verb: &str, args: &Value, emit: Emit<'_>) -> Result<Value, String> {
    let _ = (state, vm, args, emit);
    Err(format!("This Rove worker doesn't support explore.{verb} yet; update Rove and relaunch the client"))
}

pub fn tick(state: &mut State, vm: &mut Runtime, emit: Emit<'_>) {
    let _ = (state, vm, emit);
}

pub fn reset(state: &mut State) {
    let _ = state;
}
