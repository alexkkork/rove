//! Saving every script of a save-game session off the VM thread: bytecode
//! files are written and decompiled on a few background threads, and the
//! sources are kept for the place file.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, LazyLock, Mutex},
    thread,
};

const THREADS: usize = 6;

pub struct Job {
    /// The instance's world id (the place file's Source goes on it).
    pub id: String,
    /// File name without extension (already made safe by the caller).
    pub file: String,
    pub bytecode: Vec<u8>,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Job>,
    total: usize,
    done: usize,
    decompiled: usize,
    failed: HashMap<String, usize>,
    sources: HashMap<String, String>,
    running: usize,
}

static STATE: LazyLock<Arc<Mutex<State>>> = LazyLock::new(Default::default);

pub fn reset() {
    let mut state = STATE.lock().unwrap();
    *state = State { running: state.running, ..State::default() };
}

/// Queue scripts; files go under `scripts/bytecode` and `scripts/decompiled`.
pub fn queue(jobs: Vec<Job>) {
    let Some(dir) = super::dir() else { return };
    let mut state = STATE.lock().unwrap();
    state.total += jobs.len();
    state.queue.extend(jobs);
    while state.running < THREADS && state.running < state.queue.len() {
        state.running += 1;
        let dir = dir.clone();
        thread::spawn(move || loop {
            let job = {
                let mut state = STATE.lock().unwrap();
                match state.queue.pop_front() {
                    Some(job) => job,
                    None => {
                        state.running -= 1;
                        return;
                    }
                }
            };
            let _ = std::fs::write(dir.join("scripts/bytecode").join(format!("{}.luac", job.file)), &job.bytecode);
            let result = crate::decompiler::decompile_bytecode(&job.bytecode);
            if let Ok(source) = &result {
                let _ = std::fs::write(dir.join("scripts/decompiled").join(format!("{}.luau", job.file)), source);
            }
            let mut state = STATE.lock().unwrap();
            state.done += 1;
            match result {
                Ok(source) => {
                    state.decompiled += 1;
                    state.sources.insert(job.id, source);
                }
                Err(error) => {
                    let reason: String = error.chars().take(80).collect();
                    *state.failed.entry(reason).or_default() += 1;
                }
            }
        });
    }
}

/// (done, total, decompiled, failure reasons with counts).
pub fn status() -> (usize, usize, usize, HashMap<String, usize>) {
    let state = STATE.lock().unwrap();
    (state.done, state.total, state.decompiled, state.failed.clone())
}

/// Decompiled sources by instance id (kept for a later call too).
pub fn sources() -> HashMap<String, String> {
    STATE.lock().unwrap().sources.clone()
}
