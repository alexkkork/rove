//! Own-character prediction in `Workspace.AuthorityMode = Server` places.
//!
//! The server simulates every character from the input frames its players
//! send (`input_sender`): a frame stamped for server step S applies from step
//! S until the next frame. A Roblox client does not wait for the result. It
//! predicts its character from the same inputs, keeps the inputs and the
//! predicted states by step, and on each authoritative pose for step N
//! "resets to the server's authoritative state and resimulates" from N with
//! the inputs it buffered for the steps after N (Roblox, Server Authority).
//!
//! [`Rewind`] does that with Rove's character simulation
//! (`LivePhysicsSimulator::step_once`, one 240 Hz step per server step):
//! - the predicted present is the step the newest input frame is stamped for
//!   (server step estimate + the send lead), so a key press moves the local
//!   character at once, a round trip before the server's pose shows it;
//! - inputs are keyed by the step the send loop actually stamped them with
//!   ([`Rewind::restamp`]), the same step the server applies them at;
//! - a server pose (ISR packet timestamp = server step) is compared with the
//!   predicted state at that step; past a small tolerance the state is reset
//!   to the server's and the buffered steps are replayed;
//! - vertical state follows the server: its pose and velocity are taken as
//!   they come, and where the server stood the character on the ground, that
//!   height stays a floor for the prediction (Rove's colliders are axis
//!   aligned boxes and miss or misplace many surfaces), so a collider gap
//!   cannot make the prediction fall while the server walks on;
//! - the corrected pose is what scripts read; the visible change of a small
//!   correction is spread over a few frames ([`Rewind::visual_offset`]).
use std::collections::VecDeque;

use super::{LivePhysicsError, LivePhysicsSimulator};

/// Predicted states kept: 3 s of 240 Hz steps, longer than any round trip
/// plus send lead the input sender uses (at most 120 steps).
const HISTORY_STEPS: usize = 720;
const MAX_INPUTS: usize = 512;
/// The most steps simulated in one tick; a larger gap (a stalled loop)
/// moves the predicted step forward without simulating the missed steps.
const MAX_CATCH_UP: u32 = 120;
/// A server pose this close to the prediction for its step is a match.
pub(super) const POSITION_TOLERANCE: f64 = 0.15;
/// A larger difference in vertical speed is a mismatch (a jump or a landing
/// the prediction did not have).
const VERTICAL_SPEED_TOLERANCE: f64 = 4.0;
/// Corrections larger than this are shown at once (a teleport, a respawn).
const SMOOTH_LIMIT: f64 = 6.0;
/// Time constant of the visual correction.
const SMOOTH_SECONDS: f64 = 0.05;
/// Vertical speed under which two server poses at the same height are a
/// character standing on the ground (at a jump's apex the speed changes by
/// gravity * 4 steps, over 3 studs/s, between two poses).
const GROUND_SPEED: f64 = 1.0;
const GROUND_HEIGHT: f64 = 0.05;
/// A pose this close to the floor and slower than this vertically is on it.
const FLOOR_SNAP: f64 = 0.2;
const SETTLE_SPEED: f64 = 4.0;
/// Steps around a pose's step searched for the predicted state it matches:
/// live ISR labels were off by whole simulation ticks (4 steps), up to 4.
const MATCH_WINDOW: usize = 16;
/// Farther from the prediction than this, a pose needs confirmation.
const SUSPECT_DISTANCE: f64 = 6.0;
/// Poses in a row, each consistent with the last, that confirm a jump.
const CONFIRMATIONS: usize = 4;
/// Speed (studs/s) that consecutive confirming poses may imply.
const CONFIRM_SPEED: f64 = 150.0;
/// Faster than this (studs/s) a pose is not a character's.
const MAX_SERVER_SPEED: f64 = 2000.0;
/// Steps an input must have been held before the server's response to it
/// counts as steady (walking starts within a few steps).
const BLOCK_STEADY_STEPS: i32 = 24;
/// Ticks without an ISR pose after which a pose from ordinary replication
/// is used (0.5 s at 60 Hz).
const ISR_QUIET_TICKS: u32 = 30;

fn ahead(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct StepInput {
    /// World-space move direction (the Humanoid:Move the ControlModule makes
    /// from MoveAction and the camera).
    pub direction: [f64; 3],
    /// Jump speed while the input asks for a jump.
    pub jump: Option<f64>,
}

#[derive(Clone, Copy, Debug)]
struct Predicted {
    step: u32,
    body: rove_client_core::physics::BodyState,
    rotation: [f64; 9],
}

/// An authoritative pose of the own character from the server.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ServerPose {
    /// The server step it is for (the ISR packet timestamp); None for a pose
    /// from ordinary replication (a teleport or spawn), applied at once.
    pub step: Option<u32>,
    pub center: [f64; 3],
    pub velocity: [f64; 3],
    pub rotation: Option<[f64; 9]>,
}

#[derive(Debug, Default)]
pub(super) struct Rewind {
    step: Option<u32>,
    /// (first server step, tick, input, stamped by the send loop), by step.
    inputs: VecDeque<(u32, u64, StepInput, bool)>,
    history: VecDeque<Predicted>,
    /// Ground height and position of the server's last grounded pose.
    floor: Option<(f64, [f64; 2])>,
    /// (step, center, vertical speed) of the last server pose.
    last_server: Option<(u32, [f64; 3], f64)>,
    pub jumping: bool,
    /// The last `advance` simulated a jump in its new steps.
    pub jumped: bool,
    visual_offset: [f64; 3],
    // Report.
    server_poses: u64,
    matched: u64,
    corrections: u64,
    hard_resets: u64,
    stale_poses: u64,
    replayed_steps: u64,
    predicted_steps: u64,
    skipped_steps: u64,
    last_error: f64,
    max_error: f64,
    /// Predicted step minus the step of the last server pose.
    last_lag: i32,
    /// Along the predicted walking velocity, how many steps the server's
    /// pose is ahead of the prediction for its step (sum, samples): zero
    /// when the poses' steps and the input steps line up.
    step_offset: (f64, u64),
    /// The latest reconciles: (server step, predicted step, error, server
    /// center, predicted center, server vy, grounded, corrected).
    trace: VecDeque<serde_json::Value>,
    /// Far-off poses waiting for confirmation (step, center).
    candidates: Vec<(u32, [f64; 3])>,
    /// The character's first received pose.
    spawn: Option<[f64; 3]>,
    /// Accepted server positions of the last seconds (step, center).
    seen: VecDeque<(u32, [f64; 3])>,
    rejected_poses: u64,
    /// Steps where a move input started, as stamped, and steps where the
    /// server's pose started moving: how late the server applies input.
    input_starts: VecDeque<u32>,
    server_starts: VecDeque<u32>,
    server_moving: bool,
    /// A direction the server does not let the character walk, and a point
    /// on the stopping plane (`observe_block`).
    block: Option<([f64; 2], [f64; 3])>,
    blocks: u64,
    block_votes: u32,
    /// Ticks since the last ISR pose (one with a step).
    ticks_since_isr: u32,
    replication_poses_ignored: u64,
}

const TRACE_LEN: usize = 64;
/// Distinct accepted server positions kept to recognise a stale one.
const SEEN_POSES: usize = 600;

impl Rewind {
    /// Forget all history (new character or binding).
    pub fn reset(&mut self) {
        let keep = (
            self.server_poses, self.matched, self.corrections, self.hard_resets, self.stale_poses,
            self.replayed_steps, self.predicted_steps, self.skipped_steps, self.max_error, self.step_offset,
        );
        let rejected = self.rejected_poses;
        let trace = std::mem::take(&mut self.trace);
        *self = Self::default();
        (
            self.server_poses, self.matched, self.corrections, self.hard_resets, self.stale_poses,
            self.replayed_steps, self.predicted_steps, self.skipped_steps, self.max_error, self.step_offset,
        ) = keep;
        self.trace = trace;
        self.rejected_poses = rejected;
        self.ticks_since_isr = ISR_QUIET_TICKS;
    }

    /// The input of tick `tick`, provisionally for `step` (the send loop
    /// stamps the real step later, [`Self::restamp`]).
    pub fn record_input(&mut self, tick: u64, step: u32, input: StepInput) {
        let mut step = step;
        if let Some(last) = self.inputs.back_mut() {
            if last.1 == tick || (!last.3 && ahead(step, last.0) <= 0) {
                // Same tick, or an unsent tick for no newer step: the newer
                // input replaces it (the sender updates its newest frame the
                // same way); a jump request stays.
                last.1 = tick;
                last.2 = StepInput { jump: input.jump.or(last.2.jump), ..input };
                return;
            }
            if ahead(step, last.0) < 0 {
                step = last.0;
            }
        }
        self.inputs.push_back((step, tick, input, false));
        while self.inputs.len() > MAX_INPUTS {
            self.inputs.pop_front();
        }
    }

    /// The send loop stamped tick `tick`'s frame for server step `step`.
    pub fn restamp(&mut self, tick: u64, step: u32) {
        let Some(index) = self.inputs.iter().position(|entry| entry.1 == tick) else {
            return;
        };
        let moving = |input: &StepInput| input.direction[0].hypot(input.direction[2]) > 1e-6;
        if moving(&self.inputs[index].2) && (index == 0 || !moving(&self.inputs[index - 1].2)) {
            self.input_starts.push_back(step);
            if self.input_starts.len() > 16 {
                self.input_starts.pop_front();
            }
        }
        if self.inputs[index].0 == step && self.inputs[index].3 {
            return;
        }
        self.inputs[index].0 = step;
        self.inputs[index].3 = true;
        // Keep the order by step, then tick: of two ticks stamped for one
        // step the later one is what the server got (the sender replaced
        // its frame), and `input_at` finds it first. A tick not stamped yet
        // sorts before stamped ones of its step (it will move on when it is
        // stamped), and none is dropped.
        let base = self.inputs[0].0;
        self.inputs.make_contiguous().sort_by_key(|entry| (ahead(entry.0, base), entry.3, entry.1));
    }

    fn input_at(&self, step: u32) -> StepInput {
        self.inputs
            .iter()
            .rev()
            .find(|entry| ahead(step, entry.0) >= 0)
            .map(|entry| entry.2)
            .unwrap_or_default()
    }

    fn snapshot(&self, step: u32, simulator: &LivePhysicsSimulator) -> Predicted {
        Predicted { step, body: simulator.state, rotation: simulator.rotation }
    }

    fn push_history(&mut self, predicted: Predicted) {
        self.history.push_back(predicted);
        while self.history.len() > HISTORY_STEPS {
            self.history.pop_front();
        }
        // Inputs before the oldest kept step are needed only for that step.
        if let Some(oldest) = self.history.front().map(|p| p.step) {
            while self.inputs.len() > 1 && ahead(oldest, self.inputs[1].0) >= 0 {
                self.inputs.pop_front();
            }
        }
    }

    /// Simulate one step with its input; true when it jumped.
    fn simulate(&mut self, simulator: &mut LivePhysicsSimulator, step: u32) -> Result<bool, LivePhysicsError> {
        let input = self.input_at(step);
        let jumped = simulator.step_once(input.direction, input.jump, self.floor)?;
        self.apply_block(simulator, &input);
        if jumped {
            self.jumping = true;
        }
        if simulator.state.grounded && simulator.state.velocity[1] <= 0.0 {
            self.jumping = false;
        }
        self.push_history(self.snapshot(step, simulator));
        Ok(jumped)
    }

    /// Whether the server stood the character on the ground at this pose:
    /// no vertical speed, at the height of its previous pose.
    fn server_grounded(&self, step: u32, pose: &ServerPose) -> bool {
        pose.velocity[1].abs() < GROUND_SPEED
            && self.last_server.is_some_and(|(last_step, center, vy)| {
                let gap = ahead(step, last_step);
                (1..=240).contains(&gap)
                    && vy.abs() < GROUND_SPEED
                    && (center[1] - pose.center[1]).abs() < GROUND_HEIGHT
            })
    }

    /// Notice a wall: Rove's colliders only hold the character up, so the
    /// prediction walks through walls the server stops it at. When the
    /// server, walking on the ground with the same input for a while,
    /// covers under a quarter of the distance the input asks for, the
    /// prediction stops at the plane through the server's pose across that
    /// direction until the input turns or the server moves on.
    fn observe_block(&mut self, step: u32, pose: &ServerPose, grounded: bool, walk_speed: f64) {
        let Some((last_step, last_center, _)) = self.last_server else { return };
        let steps = ahead(step, last_step);
        if !(2..=60).contains(&steps) {
            return;
        }
        let input = self.input_at(step);
        let want = crate::movement_math::horizontal_input(input.direction);
        let want_speed = want[0].hypot(want[2]) * walk_speed;
        let held = self.inputs.iter().rev().find(|entry| ahead(step, entry.0) >= 0)
            .is_some_and(|entry| ahead(step, entry.0) >= BLOCK_STEADY_STEPS);
        if want_speed < 4.0 {
            self.block = None;
            self.block_votes = 0;
            return;
        }
        let dir = [want[0] / want[0].hypot(want[2]), want[2] / want[0].hypot(want[2])];
        let got = ((pose.center[0] - last_center[0]) * dir[0] + (pose.center[2] - last_center[2]) * dir[1])
            / (f64::from(steps as u32) / 240.0);
        if grounded && held && got < 0.25 * want_speed {
            // Two poses in a row: one repeated pose is not a wall.
            self.block_votes += 1;
            if self.block_votes >= 2 {
                if self.block.is_none() {
                    self.blocks += 1;
                }
                self.block = Some((dir, pose.center));
            }
        } else {
            self.block_votes = 0;
            if got > 0.6 * want_speed {
                self.block = None;
            }
        }
    }

    /// Keep the body behind a wall the server stopped it at.
    fn apply_block(&mut self, simulator: &mut LivePhysicsSimulator, input: &StepInput) {
        let Some((dir, point)) = self.block else { return };
        let want = crate::movement_math::horizontal_input(input.direction);
        let length = want[0].hypot(want[2]);
        if length < 1e-6 || (want[0] * dir[0] + want[2] * dir[1]) / length < 0.7 {
            return;
        }
        let state = &mut simulator.state;
        let over = (state.center[0] - point[0]) * dir[0] + (state.center[2] - point[2]) * dir[1];
        if over > 0.0 {
            state.center[0] -= over * dir[0];
            state.center[2] -= over * dir[1];
        }
        let into = state.velocity[0] * dir[0] + state.velocity[2] * dir[1];
        if into > 0.0 {
            state.velocity[0] -= into * dir[0];
            state.velocity[2] -= into * dir[1];
        }
    }

    /// A pose resting on the server's floor: a settling body bounces by a
    /// few studs/s (seen live after landings), which is not a fall.
    fn on_floor(&self, pose: &ServerPose, half_height: f64) -> bool {
        self.floor.is_some_and(|(top, _)| {
            (pose.center[1] - half_height - top).abs() < FLOOR_SNAP && pose.velocity[1].abs() < SETTLE_SPEED
        })
    }

    /// Put the simulator in the server's state.
    fn adopt(&mut self, simulator: &mut LivePhysicsSimulator, pose: &ServerPose, grounded: bool, fallback_rotation: [f64; 9]) {
        simulator.state.center = pose.center;
        simulator.state.velocity = pose.velocity;
        simulator.state.grounded = grounded;
        if grounded {
            simulator.state.velocity[1] = 0.0;
        }
        simulator.velocity_pending = false;
        simulator.rotation = pose.rotation.unwrap_or(fallback_rotation);
        self.jumping = !grounded && pose.velocity[1] > 0.0;
    }

    fn trace_pose(&mut self, kind: &str, step: u32, current: u32, pose: &ServerPose, error: f64) {
        let r = |v: [f64; 3]| v.map(|x| (x * 100.0).round() / 100.0);
        self.trace.push_back(serde_json::json!([kind, step, current, (error * 1000.0).round() / 1000.0, r(pose.center)]));
        if self.trace.len() > TRACE_LEN {
            self.trace.pop_front();
        }
    }

    fn correct_view(&mut self, before: [f64; 3], after: [f64; 3]) {
        let shown = [0, 1, 2].map(|i| before[i] + self.visual_offset[i]);
        let offset = [0, 1, 2].map(|i| shown[i] - after[i]);
        let size = (offset[0] * offset[0] + offset[1] * offset[1] + offset[2] * offset[2]).sqrt();
        self.visual_offset = if size.is_finite() && size <= SMOOTH_LIMIT { offset } else { [0.0; 3] };
    }

    /// Reconcile with one server pose.
    fn reconcile(&mut self, simulator: &mut LivePhysicsSimulator, pose: ServerPose) -> Result<(), LivePhysicsError> {
        self.server_poses += 1;
        let before = simulator.state.center;
        let finite = pose.center.iter().chain(pose.velocity.iter()).all(|v| v.is_finite());
        if !finite || pose.velocity.iter().any(|v| v.abs() > MAX_SERVER_SPEED) {
            // Not a character pose (a misdecoded record).
            self.rejected_poses += 1;
            return Ok(());
        }
        let Some(server_step) = pose.step else {
            if self.ticks_since_isr < ISR_QUIET_TICKS {
                // While ISR poses flow they are the server's state. Live,
                // ordinary replication also sent other root CFrames (4.5
                // studs lower in Crossroads) between them; following both
                // made the character bounce.
                self.replication_poses_ignored += 1;
                return Ok(());
            }
            // A pose from ordinary replication (spawn, teleport) has no step:
            // it holds from now on.
            let rotation = simulator.rotation;
            self.adopt(simulator, &pose, false, rotation);
            self.history.clear();
            self.floor = None;
            self.last_server = None;
            self.candidates.clear();
            self.spawn = Some(pose.center);
            self.hard_resets += 1;
            if let Some(step) = self.step {
                self.push_history(self.snapshot(step, simulator));
            }
            self.correct_view(before, simulator.state.center);
            return Ok(());
        };
        self.ticks_since_isr = 0;
        if self.last_server.is_some_and(|(last, ..)| ahead(server_step, last) <= 0) {
            // Older than a pose already used (reordered datagram).
            self.stale_poses += 1;
            return Ok(());
        }
        let Some(current) = self.step else {
            return Ok(());
        };
        let index = self.history.iter().rposition(|p| p.step == server_step);
        let Some(index) = index else {
            if ahead(server_step, current) > 0 || self.history.is_empty() {
                // The server is ahead of the prediction (a lead shorter than
                // the round trip): take its state as the present.
                let grounded = self.server_grounded(server_step, &pose);
                self.last_server = Some((server_step, pose.center, pose.velocity[1]));
                let rotation = simulator.rotation;
                self.adopt(simulator, &pose, grounded, rotation);
                self.history.clear();
                self.step = Some(server_step);
                self.push_history(self.snapshot(server_step, simulator));
                self.hard_resets += 1;
                self.correct_view(before, simulator.state.center);
            } else {
                // Older than the kept predictions (the first round trip of
                // a character): still the server's ground.
                self.stale_poses += 1;
                if self.server_grounded(server_step, &pose) {
                    let foot = pose.center[1] - simulator.state.half_size[1];
                    self.floor = Some((foot, [pose.center[0], pose.center[2]]));
                }
                self.last_server = Some((server_step, pose.center, pose.velocity[1]));
            }
            return Ok(());
        };
        self.last_lag = ahead(current, server_step);
        let distance = |a: [f64; 3], b: [f64; 3]| {
            ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
        };
        // The pose's step label is only accurate to a few simulation ticks:
        // the best match near it counts.
        let (mut best, mut error) = (index, distance(pose.center, self.history[index].body.center));
        let low = index.saturating_sub(MATCH_WINDOW);
        let high = (index + MATCH_WINDOW).min(self.history.len() - 1);
        for i in low..=high {
            let e = distance(pose.center, self.history[i].body.center);
            if e < error {
                (best, error) = (i, e);
            }
        }
        let predicted = self.history[best];
        // A pose far from the prediction is taken only once later poses
        // confirm it (a teleport or a push), never a lone outlier or the
        // spawn pose coming back (both seen live from ISR decoding).
        if error > SUSPECT_DISTANCE {
            // Misdecoded ISR records come out near the world origin.
            let origin = pose.center.iter().all(|v| v.abs() < 2.0);
            let is_spawn = origin
                || self.spawn.is_some_and(|spawn| distance(spawn, pose.center) < 1e-3)
                || self.seen.iter().any(|(step, center)| {
                    ahead(server_step, *step) > 120 && distance(*center, pose.center) < 1e-3
                });
            if is_spawn {
                self.trace_pose("old", server_step, current, &pose, error);
            }
            let consistent = self.candidates.last().is_some_and(|(step, center)| {
                let seconds = f64::from(ahead(server_step, *step).max(0) as u32) / 240.0;
                distance(*center, pose.center) <= 2.0 + seconds * CONFIRM_SPEED
            });
            if !consistent {
                self.candidates.clear();
            }
            self.candidates.push((server_step, pose.center));
            if is_spawn || self.candidates.len() < CONFIRMATIONS {
                if !is_spawn {
                    self.trace_pose("suspect", server_step, current, &pose, error);
                }
                self.rejected_poses += 1;
                return Ok(());
            }
        }
        self.candidates.clear();
        if let Some((last_step, last_center, _)) = self.last_server {
            let steps = f64::from(ahead(server_step, last_step).max(1) as u32);
            let speed = (pose.center[0] - last_center[0]).hypot(pose.center[2] - last_center[2]) / steps * 240.0;
            let was = self.server_moving;
            self.server_moving = speed > 2.0;
            if self.server_moving && !was {
                self.server_starts.push_back(server_step);
                if self.server_starts.len() > 16 {
                    self.server_starts.pop_front();
                }
            }
        }
        if self.seen.back().is_none_or(|(_, center)| distance(*center, pose.center) > 0.01) {
            self.seen.push_back((server_step, pose.center));
            while self.seen.len() > SEEN_POSES {
                self.seen.pop_front();
            }
        }
        let settled = !self.server_grounded(server_step, &pose) && self.on_floor(&pose, simulator.state.half_size[1]);
        let grounded = settled || self.server_grounded(server_step, &pose);
        self.observe_block(server_step, &pose, grounded, simulator.walk_speed);
        self.last_server = Some((server_step, pose.center, pose.velocity[1]));
        let mut pose = pose;
        match self.floor {
            // Settling on the floor: put it on the floor's top.
            Some((top, _)) if settled => pose.center[1] = top + simulator.state.half_size[1],
            _ if grounded => {
                let foot = pose.center[1] - simulator.state.half_size[1];
                self.floor = Some((foot, [pose.center[0], pose.center[2]]));
            }
            _ => {}
        }
        self.last_error = error;
        let d = [0, 1, 2].map(|i| pose.center[i] - self.history[index].body.center[i]);
        let v = self.history[index].body.velocity;
        let speed2 = v[0] * v[0] + v[2] * v[2];
        if speed2 > 16.0 && error < 8.0 {
            let along = (d[0] * v[0] + d[2] * v[2]) / speed2 * 240.0;
            if along.is_finite() {
                self.step_offset.0 += along;
                self.step_offset.1 += 1;
            }
        }
        if error.is_finite() {
            self.max_error = self.max_error.max(error);
        }
        let vertical_mismatch = (pose.velocity[1] - predicted.body.velocity[1]).abs() > VERTICAL_SPEED_TOLERANCE
            || (grounded && !predicted.body.grounded);
        let r = |v: [f64; 3]| v.map(|x| (x * 100.0).round() / 100.0);
        self.trace.push_back(serde_json::json!([server_step, current, best as i64 - index as i64, (error * 1000.0).round() / 1000.0,
            r(pose.center), r(predicted.body.center), (pose.velocity[1] * 10.0).round() / 10.0, grounded,
            error > POSITION_TOLERANCE || vertical_mismatch, predicted.body.grounded, (predicted.body.velocity[1] * 10.0).round() / 10.0,
            self.floor.map(|f| (f.0 * 100.0).round() / 100.0)]));
        if self.trace.len() > TRACE_LEN {
            self.trace.pop_front();
        }
        if error <= POSITION_TOLERANCE && !vertical_mismatch {
            self.matched += 1;
            return Ok(());
        }
        // Reset to the server's state at its step and replay the inputs of
        // every later step.
        self.corrections += 1;
        // At the pose's own step: resetting at the matched step instead
        // would feed the label error back into every later comparison.
        let step_at = server_step;
        let rotation = self.history[index].rotation;
        self.adopt(simulator, &pose, grounded, rotation);
        self.history.truncate(index);
        self.push_history(self.snapshot(step_at, simulator));
        let mut step = step_at;
        while ahead(current, step) > 0 {
            step = step.wrapping_add(1);
            self.simulate(simulator, step)?;
            self.replayed_steps += 1;
        }
        self.correct_view(before, simulator.state.center);
        Ok(())
    }

    /// Advance the prediction to `target` (the step the newest input frame is
    /// for), reconciling with `server` first. `tick_seconds` is the wall time
    /// since the last tick (visual smoothing only).
    pub fn advance(
        &mut self,
        simulator: &mut LivePhysicsSimulator,
        target: u32,
        server: Option<ServerPose>,
        tick_seconds: f64,
    ) -> Result<usize, LivePhysicsError> {
        if self.step.is_none() {
            // First tick for this character: start from its received pose.
            if let Some(pose) = server.as_ref() {
                self.spawn = Some(pose.center);
                if pose.velocity[1].abs() < GROUND_SPEED && simulator.state.grounded {
                    let foot = pose.center[1] - simulator.state.half_size[1];
                    self.floor = Some((foot, [pose.center[0], pose.center[2]]));
                }
                let rotation = simulator.rotation;
                self.adopt(simulator, pose, simulator.state.grounded, rotation);
                if let Some(step) = pose.step {
                    self.last_server = Some((step, pose.center, pose.velocity[1]));
                }
            }
            self.step = Some(target);
            self.push_history(self.snapshot(target, simulator));
            return Ok(0);
        }
        self.ticks_since_isr = self.ticks_since_isr.saturating_add(1);
        if let Some(pose) = server {
            self.reconcile(simulator, pose)?;
        }
        let mut current = self.step.unwrap();
        let gap = ahead(target, current);
        if gap > MAX_CATCH_UP as i32 {
            let skip = target.wrapping_sub(MAX_CATCH_UP);
            self.skipped_steps += u64::from(skip.wrapping_sub(current));
            current = skip;
            self.history.clear();
            self.push_history(self.snapshot(current, simulator));
        }
        let mut stepped = 0;
        self.jumped = false;
        while ahead(target, current) > 0 {
            current = current.wrapping_add(1);
            self.jumped |= self.simulate(simulator, current)?;
            stepped += 1;
        }
        self.predicted_steps += stepped as u64;
        self.step = Some(current);
        let decay = if tick_seconds.is_finite() && tick_seconds > 0.0 {
            (-tick_seconds / SMOOTH_SECONDS).exp()
        } else {
            1.0
        };
        self.visual_offset = self.visual_offset.map(|v| if (v * decay).abs() < 1e-4 { 0.0 } else { v * decay });
        Ok(stepped)
    }

    /// Added to the predicted pose for display while a correction settles.
    pub fn visual_offset(&self) -> [f64; 3] {
        self.visual_offset
    }

    pub fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "step":self.step,
            "server_poses":self.server_poses,
            "matched":self.matched,
            "corrections":self.corrections,
            "hard_resets":self.hard_resets,
            "stale_poses":self.stale_poses,
            "rejected_poses":self.rejected_poses,
            "replication_poses_ignored":self.replication_poses_ignored,
            "walls":self.blocks,
            "input_move_starts":self.input_starts,
            "server_move_starts":self.server_starts,
            "predicted_steps":self.predicted_steps,
            "replayed_steps":self.replayed_steps,
            "skipped_steps":self.skipped_steps,
            "last_error":self.last_error,
            "max_error":self.max_error,
            "last_lag_steps":self.last_lag,
            "walking_step_offset":(self.step_offset.1 > 0).then(|| self.step_offset.0 / self.step_offset.1 as f64),
            "walking_step_offset_samples":self.step_offset.1,
            "floor":self.floor.map(|f| f.0),
            "inputs":self.inputs.len(),
            "history":self.history.len(),
            "trace":self.trace,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_follow_their_stamped_steps() {
        let mut rewind = Rewind::default();
        let walk = StepInput { direction: [1.0, 0.0, 0.0], jump: None };
        let stop = StepInput::default();
        rewind.record_input(1, 100, stop);
        rewind.record_input(2, 104, walk);
        rewind.record_input(3, 108, stop);
        assert_eq!(rewind.input_at(103), stop);
        assert_eq!(rewind.input_at(104), walk);
        assert_eq!(rewind.input_at(107), walk);
        // The send loop stamped tick 2 a tick later than predicted.
        rewind.restamp(2, 108);
        rewind.restamp(3, 112);
        assert_eq!(rewind.input_at(107), stop);
        assert_eq!(rewind.input_at(108), walk);
        assert_eq!(rewind.input_at(112), stop);
        // Two ticks stamped for one step: the later one is what was sent.
        rewind.restamp(3, 108);
        assert_eq!(rewind.input_at(108), stop);
        assert_eq!(rewind.input_at(104), stop);
        // The same tick recorded again replaces its input.
        rewind.record_input(4, 116, walk);
        rewind.record_input(4, 116, stop);
        assert_eq!(rewind.input_at(200), stop);
    }
}
