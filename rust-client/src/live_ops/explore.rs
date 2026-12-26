//! Live `explore.*` requests: the game explorer (Dex-like tree, properties,
//! attributes, tags, search, decompile) read straight from the client's own
//! world, never by running Luau (features wave C, C1;
//! ~/relcheck/features/wave-c-arch.md section 4.1).
//!
//! Verbs: `roots`, `children {id, offset?, limit?, sort?}`, `node {id,
//! max_value?}`, `search {query?, class?, tag?, attribute?, root?, limit?,
//! cursor?}`, `resolve {path}`, `changes {since}` (rust_host/live_explore.rs
//! reads the world for them) and `decompile {id}`. Every answer carries
//! `gen`, the session generation: a teleport starts a new one, and a request
//! that names an older `gen` is refused, so ids from the last server never
//! reach the next.
//!
//! The reads run here on the VM owner thread, between frames, borrowing the
//! world immutably. Decompiling runs the decompiler on its own thread: the
//! first `decompile` answers `{pending: true, retry_ms}` and a later one the
//! source (the server's RPC waits for it), one script at a time.
use super::Emit;
use crate::runtime_owner::Runtime;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Whether this build answers `explore.*` requests (reported by `live.status`).
pub const CAPABLE: bool = cfg!(feature = "rust-host");

const MOVED: &str = "The client moved to another server; reload the explorer";
/// Longest decompiled source an answer carries (the rest is cut).
pub const DECOMPILE_MAX: usize = 256 * 1024;
const DECOMPILE_RETRY_MS: u64 = 250;
/// A decompile still running after this is given up on (the decompiler
/// stops itself after 10 s).
const DECOMPILE_STUCK: Duration = Duration::from_secs(30);

/// The session generation: process-wide (not in `State`, which `reset`
/// rebuilds), so no id from before a teleport can match after it.
static GENERATION: AtomicU32 = AtomicU32::new(1);

pub fn generation() -> u32 {
    GENERATION.load(Ordering::Acquire)
}

#[derive(Default)]
pub struct State {
    decompile: Option<Decompile>,
}

/// The one decompile running on its own thread.
struct Decompile {
    id: String,
    started: Instant,
    result: Arc<Mutex<Option<Result<String, String>>>>,
}

pub fn run(state: &mut State, vm: &mut Runtime, verb: &str, args: &Value, emit: Emit<'_>) -> Result<Value, String> {
    let _ = emit;
    let generation = generation();
    if let Some(asked) = args.get("gen").filter(|gen| !gen.is_null()) {
        if asked.as_u64() != Some(u64::from(generation)) {
            return Err(MOVED.into());
        }
    }
    let started = Instant::now();
    let mut data = match verb {
        "roots" | "children" | "node" | "search" | "resolve" | "changes" => read(vm, verb, args)?,
        "decompile" => decompile(state, vm, args)?,
        _ => return Err(format!("This Rove worker doesn't support explore.{verb} yet; update Rove and relaunch the client")),
    };
    data["gen"] = json!(generation);
    // The owner thread's time for this answer (the frame waited this long).
    data["took_ms"] = json!((started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0);
    Ok(data)
}

pub fn tick(state: &mut State, vm: &mut Runtime, emit: Emit<'_>) {
    let _ = (state, emit);
    // An unfinished look for nil instances (a big world is looked through a
    // slice at a time) gets a little of every frame.
    #[cfg(feature = "rust-host")]
    if crate::rust_host::live_explore::nil_scan_pending() {
        let _ = vm.with_host_world(|_, world| {
            crate::rust_host::live_explore::tick(world);
            Ok(())
        });
    }
    #[cfg(not(feature = "rust-host"))]
    let _ = vm;
}

pub fn reset(state: &mut State) {
    *state = State::default();
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

#[cfg(feature = "rust-host")]
fn read(vm: &mut Runtime, verb: &str, args: &Value) -> Result<Value, String> {
    vm.with_host_world(|_, world| crate::rust_host::live_explore::read(world, verb, args))?
        .ok_or_else(|| super::WAITING.to_owned())
}

#[cfg(not(feature = "rust-host"))]
fn read(vm: &mut Runtime, verb: &str, args: &Value) -> Result<Value, String> {
    let _ = (vm, args);
    Err(format!("This Rove worker doesn't support explore.{verb}"))
}

/// `{source, bytes, truncated}`: at most `DECOMPILE_MAX` bytes of source.
fn shaped(source: String) -> Value {
    let bytes = source.len();
    let mut source = source;
    let truncated = bytes > DECOMPILE_MAX;
    if truncated {
        let mut cut = DECOMPILE_MAX;
        while !source.is_char_boundary(cut) {
            cut -= 1;
        }
        source.truncate(cut);
    }
    json!({"source": source, "bytes": bytes, "truncated": truncated})
}

fn pending() -> Value {
    json!({"pending": true, "retry_ms": DECOMPILE_RETRY_MS})
}

fn decompile(state: &mut State, vm: &mut Runtime, args: &Value) -> Result<Value, String> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .ok_or("Name the script by its id")?;
    if let Some((same, finished, stuck)) = state.decompile.as_ref().map(|job| {
        let finished = job.result.lock().unwrap_or_else(|p| p.into_inner()).take();
        (job.id == id, finished, job.started.elapsed() > DECOMPILE_STUCK)
    }) {
        match (same, finished) {
            (true, Some(result)) => {
                state.decompile = None;
                return result.map(shaped);
            }
            (true, None) if !stuck => return Ok(pending()),
            (false, None) if !stuck => {
                return Err("Rove is decompiling another script; try again in a moment".into());
            }
            // Another script's finished (or a stuck) run: its result is
            // dropped (the decompiler keeps it for a later ask).
            _ => state.decompile = None,
        }
    }
    start_decompile(state, vm, id)
}

#[cfg(feature = "rust-host")]
fn start_decompile(state: &mut State, vm: &mut Runtime, id: &str) -> Result<Value, String> {
    use crate::rust_host::live_explore::{script_code, ScriptCode};
    let code = vm
        .with_host_world(|lua, world| script_code(lua, world, id))?
        .ok_or_else(|| super::WAITING.to_owned())?;
    let bytecode = match code {
        ScriptCode::Source(text) => return Ok(shaped(text)),
        ScriptCode::Bytecode(bytes) => bytes,
    };
    // A script decompiled before (by this or by the executor's decompile).
    if let Some(source) = crate::decompiler::cached_source(&bytecode) {
        return Ok(shaped(source));
    }
    let slot = Arc::new(Mutex::new(None));
    let out = slot.clone();
    std::thread::Builder::new()
        .name("rove-explore-decompile".into())
        .spawn(move || {
            let result = crate::decompiler::decompile_bytecode(&bytecode);
            *out.lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
        })
        .map_err(|_| "Rove couldn't start the decompiler".to_owned())?;
    state.decompile = Some(Decompile { id: id.to_owned(), started: Instant::now(), result: slot });
    Ok(pending())
}

#[cfg(not(feature = "rust-host"))]
fn start_decompile(state: &mut State, vm: &mut Runtime, id: &str) -> Result<Value, String> {
    let _ = (state, vm, id);
    Err("This Rove worker doesn't support explore.decompile".into())
}
