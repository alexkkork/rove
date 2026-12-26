//! Live `world.*` requests: the world view behind the minimap: snapshots of your character, the other players and the map, and the stream of them while subscribed.
//!
//! Owned by the world-input build (features wave A); this is the scaffold's stub.
//! `run` answers one request on the VM owner thread, `tick` runs every
//! frame (keep it to an early return when nothing is subscribed), `reset`
//! forgets everything when the session's VM ends.
use super::Emit;
use crate::runtime_owner::Runtime;
use serde_json::Value;

/// Whether this build answers `world.*` requests (reported by `live.status`).
pub const CAPABLE: bool = false;

#[derive(Default)]
pub struct State {}

pub fn run(state: &mut State, vm: &mut Runtime, verb: &str, args: &Value, emit: Emit<'_>) -> Result<Value, String> {
    let _ = (state, vm, args, emit);
    Err(format!("This Rove worker doesn't support world.{verb} yet; update Rove and relaunch the client"))
}

pub fn tick(state: &mut State, vm: &mut Runtime, emit: Emit<'_>) {
    let _ = (state, vm, emit);
}

pub fn reset(state: &mut State) {
    let _ = state;
}
