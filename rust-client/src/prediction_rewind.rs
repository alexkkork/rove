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
pub(crate) const SUSPECT_DISTANCE: f64 = 6.0;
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

impl ServerPose {
    pub(crate) fn is_valid(&self) -> bool {
        self.center
            .iter()
            .chain(self.velocity.iter())
            .all(|v| v.is_finite())
            && self.velocity.iter().all(|v| v.abs() <= MAX_SERVER_SPEED)
    }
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

    pub(crate) fn reject_pose(&mut self) {
        self.rejected_poses += 1;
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
    fn reconcile(
        &mut self,
        simulator: &mut LivePhysicsSimulator,
        pose: ServerPose,
        mut on_teleport: impl FnMut([f64; 3], &mut LivePhysicsSimulator),
    ) -> Result<(), LivePhysicsError> {
        self.server_poses += 1;
        let before = simulator.state.center;
        if !pose.is_valid() {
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
            on_teleport(pose.center, simulator);
            self.history.clear();
            self.floor = None;
            self.block = None;
            self.block_votes = 0;
            self.last_server = None;
            self.server_moving = false;
            self.candidates.clear();
            self.hard_resets += 1;
            if let Some(step) = self.step {
                self.push_history(self.snapshot(step, simulator));
            }
            self.correct_view(before, simulator.state.center);
            return Ok(());
        };
        if self.last_server.is_some_and(|(last, ..)| ahead(server_step, last) <= 0)
            || self.candidates.last().is_some_and(|(step, _)| ahead(server_step, *step) <= 0)
        {
            // Older than a pose already used or a newer teleport candidate (reordered datagram).
            self.stale_poses += 1;
            return Ok(());
        }
        let Some(current) = self.step else {
            return Ok(());
        };
        let distance = |a: [f64; 3], b: [f64; 3]| {
            ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
        };
        let index = self.history.iter().rposition(|p| p.step == server_step);
        let Some(index) = index else {
            if ahead(server_step, current) > 0 || self.history.is_empty() {
                self.ticks_since_isr = 0;
                // The server is ahead of the prediction (a lead shorter than
                // the round trip): take its state as the present.
                let prev = self.last_server.map_or(before, |(_, prev, _)| prev);
                let jumped = distance(prev, pose.center) > SUSPECT_DISTANCE;
                self.candidates.clear();
                if jumped {
                    self.last_server = None;
                    self.server_moving = false;
                    self.floor = None;
                    self.block = None;
                    self.block_votes = 0;
                }
                let grounded = self.server_grounded(server_step, &pose);
                if grounded {
                    let foot = pose.center[1] - simulator.state.half_size[1];
                    self.floor = Some((foot, [pose.center[0], pose.center[2]]));
                }
                self.last_server = Some((server_step, pose.center, pose.velocity[1]));
                let rotation = simulator.rotation;
                self.adopt(simulator, &pose, grounded, rotation);
                if jumped {
                    on_teleport(pose.center, simulator);
                }
                self.history.clear();
                self.step = Some(server_step);
                self.push_history(self.snapshot(server_step, simulator));
                self.hard_resets += 1;
                self.correct_view(before, simulator.state.center);
            } else {
                // Older than the kept predictions (the first round trip of
                // a character): still the server's ground, unless far from the
                // current body (a stale pre-teleport pose after a reset).
                if distance(before, pose.center) > SUSPECT_DISTANCE {
                    self.stale_poses += 1;
                    return Ok(());
                }
                self.ticks_since_isr = 0;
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
        // A pose far from the prediction is taken only once CONFIRMATIONS
        // consistent server poses arrive (filtering lone misdecoded outliers
        // while allowing real teleports back to spawn, seen areas, or origin).
        let mut confirmed_teleport = false;
        if error > SUSPECT_DISTANCE {
            let consistent = self.candidates.last().is_some_and(|(step, center)| {
                let seconds = f64::from(ahead(server_step, *step).max(0) as u32) / 240.0;
                distance(*center, pose.center) <= 2.0 + seconds * CONFIRM_SPEED
            });
            if !consistent {
                self.candidates.clear();
            }
            self.candidates.push((server_step, pose.center));
            if self.candidates.len() < CONFIRMATIONS {
                self.trace_pose("suspect", server_step, current, &pose, error);
                self.rejected_poses += 1;
                return Ok(());
            }
            confirmed_teleport = true;
        }
        self.candidates.clear();
        self.ticks_since_isr = 0;
        if confirmed_teleport {
            self.floor = None;
            self.block = None;
            self.block_votes = 0;
            self.last_server = None;
            self.server_moving = false;
        }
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
        if !confirmed_teleport && speed2 > 16.0 && error < 8.0 {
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
        if confirmed_teleport {
            on_teleport(pose.center, simulator);
            self.history.clear();
        } else {
            self.history.truncate(index);
        }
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

    /// Whether the next `advance` tick will accept an ordinary-replication
    /// (`step: None`) pose because ISR has been quiet long enough.
    pub fn accepts_replication_pose(&self) -> bool {
        self.ticks_since_isr.saturating_add(1) >= ISR_QUIET_TICKS
    }

    /// Advance the prediction to `target` (the step the newest input frame is
    /// for), reconciling with `server` first. `tick_seconds` is the wall time
    /// since the last tick (visual smoothing only).
    #[cfg(test)]
    pub fn advance(
        &mut self,
        simulator: &mut LivePhysicsSimulator,
        target: u32,
        server: Option<ServerPose>,
        tick_seconds: f64,
        on_teleport: impl FnMut([f64; 3], &mut LivePhysicsSimulator),
    ) -> Result<usize, LivePhysicsError> {
        self.advance_with_context(
            simulator,
            target,
            server,
            tick_seconds,
            false,
            false,
            on_teleport,
        )
    }

    pub(crate) fn advance_with_context(
        &mut self,
        simulator: &mut LivePhysicsSimulator,
        target: u32,
        server: Option<ServerPose>,
        tick_seconds: f64,
        created_simulator: bool,
        reliable_server_pose: bool,
        mut on_teleport: impl FnMut([f64; 3], &mut LivePhysicsSimulator),
    ) -> Result<usize, LivePhysicsError> {
        if self.step.is_none() {
            // First tick for this character: start from its received pose.
            if let Some(pose) = server.as_ref() {
                if !pose.is_valid() {
                    self.rejected_poses += 1;
                    self.step = Some(target);
                    self.push_history(self.snapshot(target, simulator));
                    return Ok(0);
                }
                let dx = simulator.state.center[0] - pose.center[0];
                let dy = simulator.state.center[1] - pose.center[1];
                let dz = simulator.state.center[2] - pose.center[2];
                let jumped = (dx * dx + dy * dy + dz * dz).sqrt() > SUSPECT_DISTANCE;
                let teleport = !created_simulator && (reliable_server_pose || jumped);
                let grounded = if teleport { false } else { simulator.state.grounded };
                if pose.velocity[1].abs() < GROUND_SPEED && grounded {
                    let foot = pose.center[1] - simulator.state.half_size[1];
                    self.floor = Some((foot, [pose.center[0], pose.center[2]]));
                } else if teleport {
                    self.floor = None;
                }
                let rotation = simulator.rotation;
                self.adopt(simulator, pose, grounded, rotation);
                if teleport {
                    on_teleport(pose.center, simulator);
                }
                if let Some(step) = pose.step {
                    self.ticks_since_isr = 0;
                    self.last_server = Some((step, pose.center, pose.velocity[1]));
                }
            }
            self.step = Some(target);
            self.push_history(self.snapshot(target, simulator));
            return Ok(0);
        }
        self.ticks_since_isr = self.ticks_since_isr.saturating_add(1);
        if let Some(pose) = server {
            self.reconcile(simulator, pose, on_teleport)?;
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

    fn test_simulator(center: [f64; 3]) -> LivePhysicsSimulator {
        use crate::collision_world::CollisionWorld;
        use rove_client_core::physics::BodyState;
        use std::sync::Arc;
        let evidence = super::super::OwnCharacterEvidence {
            binding: super::super::OwnBinding {
                world_generation: 7,
                user_id: 42,
                character_id: 3,
                root_part_id: 6,
            },
            own_player_confirmed: true,
            character_model_confirmed: true,
            humanoid_confirmed: true,
            root_part_confirmed: true,
            root_in_workspace_confirmed: true,
            assembly_root_confirmed: true,
            streaming_region_confirmed: true,
            anchored: Some(super::super::ReceivedFlag {
                value: false,
                source: super::super::EvidenceSource::ServerReplication,
            }),
            network_owner_scope: Some(7),
            server_owner_id: Some(1),
            client_scope: Some(7),
            ownership_granted: Some(super::super::ReceivedFlag {
                value: true,
                source: super::super::EvidenceSource::ServerReplication,
            }),
            server_authority_mode: Some(super::super::ReceivedFlag {
                value: true,
                source: super::super::EvidenceSource::ServerReplication,
            }),
        };
        LivePhysicsSimulator::from_received_arc(
            evidence,
            1,
            0.0,
            BodyState {
                center,
                velocity: [0.0; 3],
                half_size: [1.0, 2.0, 1.0],
                grounded: true,
            },
            196.2,
            16.0,
            Arc::new(CollisionWorld::default()),
        )
        .unwrap()
    }

    fn dist(a: [f64; 3], b: [f64; 3]) -> f64 {
        ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    }

    #[test]
    fn confirmed_teleports_work_across_five_round_trips_including_spawn_seen_and_origin() {
        let lobby = [10.0, 5.0, 10.0];
        let map1 = [100.0, 5.0, 0.0];
        let origin_pad = [0.0, 1.0, 0.0];
        let map2 = [-200.0, 20.0, 50.0];
        let mut sim = test_simulator(lobby);
        let mut rewind = Rewind::default();
        let mut step = 100u32;

        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: Some(step), center: lobby, velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();

        let hold_at = |rewind: &mut Rewind, sim: &mut LivePhysicsSimulator, step: &mut u32, center: [f64; 3], ticks: u32| {
            for _ in 0..ticks {
                *step = step.wrapping_add(4);
                let pose = ServerPose { step: Some(step.wrapping_sub(4)), center, velocity: [0.0; 3], rotation: None };
                rewind.advance(sim, *step, Some(pose), 1.0 / 60.0, |_, _| {}).unwrap();
            }
        };

        hold_at(&mut rewind, &mut sim, &mut step, lobby, 40);
        let rejected_before = rewind.rejected_poses;
        step = step.wrapping_add(4);
        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: Some(step.wrapping_sub(4)), center: [500.0, 5.0, 0.0], velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(rewind.rejected_poses, rejected_before + 1);
        assert!(dist(sim.state.center, lobby) < 1.0);

        for (index, target) in [map1, lobby, origin_pad, map1, map2].into_iter().enumerate() {
            for _ in 0..CONFIRMATIONS {
                step = step.wrapping_add(4);
                let pose = ServerPose {
                    step: Some(step.wrapping_sub(4)),
                    center: target,
                    velocity: [0.0; 3],
                    rotation: None,
                };
                rewind.advance(&mut sim, step, Some(pose), 1.0 / 60.0, |_, _| {}).unwrap();
            }
            assert!(
                dist(sim.state.center, target) < 2.0,
                "teleport #{} to {:?} was not adopted; sim at {:?} (rejected={}, candidates={})",
                index + 1,
                target,
                sim.state.center,
                rewind.rejected_poses,
                rewind.candidates.len()
            );
            assert!(rewind.candidates.is_empty());
            hold_at(&mut rewind, &mut sim, &mut step, target, 40);
        }
    }

    #[test]
    fn confirmed_teleport_and_hard_reset_clear_stale_floor_and_wall_block() {
        let lobby = [0.0, 100.0, 0.0];
        let mut sim = test_simulator(lobby);
        let mut rewind = Rewind::default();
        let mut step = 100u32;
        let walk_x = StepInput { direction: [1.0, 0.0, 0.0], jump: None };

        rewind.record_input(1, step, walk_x);
        rewind.restamp(1, step);
        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: Some(step), center: lobby, velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();

        for _ in 0..12 {
            step = step.wrapping_add(4);
            let pose = ServerPose { step: Some(step.wrapping_sub(4)), center: lobby, velocity: [0.0; 3], rotation: None };
            rewind.advance(&mut sim, step, Some(pose), 1.0 / 60.0, |_, _| {}).unwrap();
        }
        assert!(rewind.floor.is_some(), "expected Lobby floor to be established");
        assert!(rewind.block.is_some(), "expected Lobby wall block to be established");

        let map_pos = [200.0, 10.0, 0.0];
        let mut adopted = Vec::new();
        for _ in 0..CONFIRMATIONS {
            step = step.wrapping_add(4);
            let pose = ServerPose {
                step: Some(step.wrapping_sub(4)),
                center: map_pos,
                velocity: [0.0, -5.0, 0.0],
                rotation: None,
            };
            rewind.advance(&mut sim, step, Some(pose), 1.0 / 60.0, |c, _| adopted.push(c)).unwrap();
        }
        assert_eq!(adopted, vec![map_pos]);
        assert!(rewind.floor.is_none(), "Lobby floor leaked across confirmed teleport: {:?}", rewind.floor);
        assert!(rewind.block.is_none(), "Lobby wall block leaked across confirmed teleport: {:?}", rewind.block);
        assert_eq!(rewind.block_votes, 0);

        for _ in 0..12 {
            step = step.wrapping_add(4);
            let pose = ServerPose { step: Some(step.wrapping_sub(4)), center: map_pos, velocity: [0.0; 3], rotation: None };
            rewind.advance(&mut sim, step, Some(pose), 1.0 / 60.0, |_, _| {}).unwrap();
        }
        assert!(rewind.floor.is_some());
        assert!(rewind.block.is_some());

        for _ in 0..ISR_QUIET_TICKS {
            step = step.wrapping_add(4);
            rewind.advance(&mut sim, step, None, 1.0 / 60.0, |_, _| {}).unwrap();
        }
        step = step.wrapping_add(4);
        let mut step_none_adopted = None;
        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: None, center: [300.0, 20.0, 0.0], velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |c, _| step_none_adopted = Some(c),
            )
            .unwrap();
        assert_eq!(step_none_adopted, Some([300.0, 20.0, 0.0]));
        assert!(rewind.floor.is_none());
        assert!(rewind.block.is_none(), "wall block survived step:None teleport");
        assert_eq!(rewind.block_votes, 0);

        let pos3 = [300.0, 20.0, 0.0];
        for _ in 0..12 {
            step = step.wrapping_add(4);
            let pose = ServerPose { step: Some(step.wrapping_sub(4)), center: pos3, velocity: [0.0; 3], rotation: None };
            rewind.advance(&mut sim, step, Some(pose), 1.0 / 60.0, |_, _| {}).unwrap();
        }
        assert!(rewind.floor.is_some());
        assert!(rewind.block.is_some());

        let ahead_step = step.wrapping_add(40);
        let mut ahead_adopted = None;
        rewind
            .advance(
                &mut sim,
                ahead_step,
                Some(ServerPose { step: Some(ahead_step), center: [400.0, 5.0, 0.0], velocity: [0.0, -5.0, 0.0], rotation: None }),
                1.0 / 60.0,
                |c, _| ahead_adopted = Some(c),
            )
            .unwrap();
        assert_eq!(ahead_adopted, Some([400.0, 5.0, 0.0]));
        assert!(rewind.floor.is_none(), "floor survived server-ahead jump");
        assert!(rewind.block.is_none(), "wall block survived server-ahead jump");
        assert_eq!(rewind.block_votes, 0);
    }

    #[test]
    fn rejected_isr_outliers_do_not_suppress_ordinary_replication_teleports() {
        let start = [10.0, 5.0, 10.0];
        let mut sim = test_simulator(start);
        let mut rewind = Rewind::default();
        let mut step = 100u32;

        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: Some(step), center: start, velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();

        for i in 0..ISR_QUIET_TICKS {
            step = step.wrapping_add(4);
            let outlier = if i % 2 == 0 { [900.0, 5.0, 0.0] } else { [-900.0, 5.0, 0.0] };
            rewind
                .advance(
                    &mut sim,
                    step,
                    Some(ServerPose { step: Some(step.wrapping_sub(4)), center: outlier, velocity: [0.0; 3], rotation: None }),
                    1.0 / 60.0,
                    |_, _| {},
                )
                .unwrap();
        }

        let target = [50.0, 10.0, 0.0];
        step = step.wrapping_add(4);
        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: None, center: target, velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();
        assert!(
            dist(sim.state.center, target) < 2.0,
            "rejected ISR outliers suppressed step:None replication teleport; sim at {:?}",
            sim.state.center
        );
    }

    #[test]
    fn residual_lobby_pose_within_match_window_after_confirmed_teleport_cannot_snap_back() {
        let lobby = [0.0, 50.0, 0.0];
        let map_pos = [200.0, 10.0, 0.0];
        let mut sim = test_simulator(lobby);
        let mut rewind = Rewind::default();
        let mut step = 100u32;

        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: Some(step), center: lobby, velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();
        for _ in 0..20 {
            step = step.wrapping_add(4);
            let pose = ServerPose { step: Some(step.wrapping_sub(4)), center: lobby, velocity: [0.0; 3], rotation: None };
            rewind.advance(&mut sim, step, Some(pose), 1.0 / 60.0, |_, _| {}).unwrap();
        }

        let mut adopted = None;
        for _ in 0..CONFIRMATIONS {
            step = step.wrapping_add(4);
            let pose = ServerPose { step: Some(step.wrapping_sub(4)), center: map_pos, velocity: [0.0; 3], rotation: None };
            rewind.advance(&mut sim, step, Some(pose), 1.0 / 60.0, |c, _| adopted = Some(c)).unwrap();
        }
        assert_eq!(adopted, Some(map_pos));
        assert!(dist(sim.state.center, map_pos) < 2.0);
        assert!(!rewind.server_moving);

        // One residual Lobby ISR pose arriving right after the confirmed teleport
        // must NOT match pre-teleport Lobby history via MATCH_WINDOW and snap back.
        step = step.wrapping_add(4);
        let rejected_before = rewind.rejected_poses;
        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: Some(step.wrapping_sub(4)), center: lobby, velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(rewind.rejected_poses, rejected_before + 1);
        assert!(
            dist(sim.state.center, map_pos) < 2.0,
            "residual Lobby pose snapped character back after confirmed teleport: {:?}",
            sim.state.center
        );
    }

    #[test]
    fn duplicate_and_reordered_server_steps_cannot_confirm_teleport() {
        let lobby = [0.0, 10.0, 0.0];
        let outlier = [500.0, 10.0, 0.0];
        let mut sim = test_simulator(lobby);
        let mut rewind = Rewind::default();
        let mut step = 100u32;

        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: Some(step), center: lobby, velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();
        for _ in 0..10 {
            step = step.wrapping_add(4);
            let pose = ServerPose { step: Some(step.wrapping_sub(4)), center: lobby, velocity: [0.0; 3], rotation: None };
            rewind.advance(&mut sim, step, Some(pose), 1.0 / 60.0, |_, _| {}).unwrap();
        }

        let dup_step = step;
        for _ in 0..(CONFIRMATIONS + 2) {
            step = step.wrapping_add(4);
            let pose = ServerPose { step: Some(dup_step), center: outlier, velocity: [0.0; 3], rotation: None };
            rewind.advance(&mut sim, step, Some(pose), 1.0 / 60.0, |_, _| {}).unwrap();
        }
        assert!(
            dist(sim.state.center, lobby) < 2.0,
            "duplicate server_step packets must not confirm teleport; sim at {:?}",
            sim.state.center
        );
        assert_eq!(rewind.candidates.len(), 1);
        assert!(rewind.stale_poses >= (CONFIRMATIONS + 1) as u64);

        // An out-of-order older packet during a valid streak must be ignored without clearing the streak.
        let s1 = dup_step.wrapping_add(4);
        let s2 = dup_step.wrapping_add(8);
        let s3 = dup_step.wrapping_add(12);
        step = step.wrapping_add(4);
        rewind
            .advance(&mut sim, step, Some(ServerPose { step: Some(s1), center: outlier, velocity: [0.0; 3], rotation: None }), 1.0 / 60.0, |_, _| {})
            .unwrap();
        assert_eq!(rewind.candidates.len(), 2);
        step = step.wrapping_add(4);
        rewind
            .advance(&mut sim, step, Some(ServerPose { step: Some(dup_step), center: outlier, velocity: [0.0; 3], rotation: None }), 1.0 / 60.0, |_, _| {})
            .unwrap();
        assert_eq!(rewind.candidates.len(), 2);
        step = step.wrapping_add(4);
        rewind
            .advance(&mut sim, step, Some(ServerPose { step: Some(s2), center: outlier, velocity: [0.0; 3], rotation: None }), 1.0 / 60.0, |_, _| {})
            .unwrap();
        assert_eq!(rewind.candidates.len(), 3);
        step = step.wrapping_add(4);
        rewind
            .advance(&mut sim, step, Some(ServerPose { step: Some(s3), center: outlier, velocity: [0.0; 3], rotation: None }), 1.0 / 60.0, |_, _| {})
            .unwrap();
        assert!(dist(sim.state.center, outlier) < 2.0);
        assert!(rewind.candidates.is_empty());
    }

    #[test]
    fn out_of_order_lobby_isr_older_than_candidates_does_not_wipe_confirmation_streak() {
        let lobby = [0.0, 10.0, 0.0];
        let map_pos = [200.0, 10.0, 0.0];
        let mut sim = test_simulator(lobby);
        let mut rewind = Rewind::default();
        let mut step = 100u32;

        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: Some(step), center: lobby, velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();
        for _ in 0..10 {
            step = step.wrapping_add(4);
            let pose = ServerPose { step: Some(step.wrapping_sub(4)), center: lobby, velocity: [0.0; 3], rotation: None };
            rewind.advance(&mut sim, step, Some(pose), 1.0 / 60.0, |_, _| {}).unwrap();
        }

        // Advance history ahead so s_old_lobby < s_map1 < s_map2 are all in history.
        let s_old_lobby = step;
        let s_map1 = step.wrapping_add(4);
        let s_map2 = step.wrapping_add(8);
        let s_map3 = step.wrapping_add(12);
        let s_map4 = step.wrapping_add(16);
        for _ in 0..6 {
            step = step.wrapping_add(4);
            rewind.advance(&mut sim, step, None, 1.0 / 60.0, |_, _| {}).unwrap();
        }

        step = step.wrapping_add(4);
        rewind
            .advance(&mut sim, step, Some(ServerPose { step: Some(s_map1), center: map_pos, velocity: [0.0; 3], rotation: None }), 1.0 / 60.0, |_, _| {})
            .unwrap();
        step = step.wrapping_add(4);
        rewind
            .advance(&mut sim, step, Some(ServerPose { step: Some(s_map2), center: map_pos, velocity: [0.0; 3], rotation: None }), 1.0 / 60.0, |_, _| {})
            .unwrap();
        assert_eq!(rewind.candidates.len(), 2);

        // Out-of-order pre-teleport Lobby packet matching Lobby prediction must be treated as stale
        // instead of clearing the newer Map teleport candidates.
        let stale_before = rewind.stale_poses;
        step = step.wrapping_add(4);
        rewind
            .advance(&mut sim, step, Some(ServerPose { step: Some(s_old_lobby), center: lobby, velocity: [0.0; 3], rotation: None }), 1.0 / 60.0, |_, _| {})
            .unwrap();
        assert_eq!(rewind.stale_poses, stale_before + 1);
        assert_eq!(rewind.candidates.len(), 2);

        let mut adopted = None;
        for s in [s_map3, s_map4] {
            step = step.wrapping_add(4);
            rewind
                .advance(&mut sim, step, Some(ServerPose { step: Some(s), center: map_pos, velocity: [0.0; 3], rotation: None }), 1.0 / 60.0, |c, _| adopted = Some(c))
                .unwrap();
        }
        assert_eq!(adopted, Some(map_pos));
        assert!(dist(sim.state.center, map_pos) < 2.0);
        assert!(rewind.candidates.is_empty());
    }

    #[test]
    fn older_than_history_far_isr_after_step_none_teleport_cannot_resurrect_lobby_floor() {
        let lobby = [0.0, 100.0, 0.0];
        let map_pos = [300.0, 10.0, 0.0];
        let mut sim = test_simulator(lobby);
        let mut rewind = Rewind::default();
        let mut step = 100u32;

        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: Some(step), center: lobby, velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();
        for _ in 0..ISR_QUIET_TICKS {
            step = step.wrapping_add(4);
            rewind.advance(&mut sim, step, None, 1.0 / 60.0, |_, _| {}).unwrap();
        }

        step = step.wrapping_add(4);
        let teleport_step = step;
        let mut adopted = None;
        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: None, center: map_pos, velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |c, _| adopted = Some(c),
            )
            .unwrap();
        assert_eq!(adopted, Some(map_pos));
        assert!(rewind.floor.is_none());
        assert!(rewind.last_server.is_none());

        // Two older-than-history Lobby ISR poses arriving right after the step:None teleport
        // must NOT resurrect the Lobby floor or reset ticks_since_isr / last_server.
        let quiet_before = rewind.ticks_since_isr;
        for offset in [12u32, 8u32] {
            step = step.wrapping_add(4);
            let stale_lobby = ServerPose {
                step: Some(teleport_step.wrapping_sub(offset)),
                center: lobby,
                velocity: [0.0; 3],
                rotation: None,
            };
            rewind.advance(&mut sim, step, Some(stale_lobby), 1.0 / 60.0, |_, _| {}).unwrap();
        }
        assert!(rewind.floor.is_none(), "stale older-than-history Lobby poses resurrected floor: {:?}", rewind.floor);
        assert!(rewind.last_server.is_none(), "stale older-than-history Lobby poses polluted last_server");
        assert!(rewind.ticks_since_isr > quiet_before);
        assert!(rewind.stale_poses >= 2);
    }

    #[test]
    fn non_jumped_server_ahead_hard_reset_clears_candidates_and_initial_step_none_jump_fires_on_teleport() {
        let lobby = [0.0, 100.0, 0.0];
        let map_pos = [50.0, 10.0, 0.0];

        // 1. Initial advance (step == None) transitioning across a >SUSPECT_DISTANCE jump must invoke
        //    on_teleport and clear grounded rather than inheriting stale Lobby grounded state.
        let mut sim = test_simulator(lobby);
        sim.state.grounded = true;
        let mut rewind = Rewind::default();
        let mut teleported = None;
        rewind
            .advance(
                &mut sim,
                100,
                Some(ServerPose {
                    step: None,
                    center: map_pos,
                    velocity: [0.0; 3],
                    rotation: None,
                }),
                1.0 / 60.0,
                |c, _| teleported = Some(c),
            )
            .unwrap();
        assert_eq!(teleported, Some(map_pos));
        assert!(!sim.state.grounded);
        assert!(rewind.floor.is_none());

        // 2. Non-jumped server-ahead hard reset clears any earlier unconfirmed candidates.
        // Push one outlier candidate at [500, 10, 0] for an existing step 100 in history.
        rewind
            .advance(
                &mut sim,
                102,
                Some(ServerPose {
                    step: Some(100),
                    center: [500.0, 10.0, 0.0],
                    velocity: [0.0; 3],
                    rotation: None,
                }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(rewind.candidates.len(), 1);

        // Now a valid server-ahead pose arrives near map_pos (jumped == false, step 110 > current 102).
        rewind
            .advance(
                &mut sim,
                102,
                Some(ServerPose {
                    step: Some(110),
                    center: [map_pos[0] + 1.0, map_pos[1], map_pos[2]],
                    velocity: [0.0; 3],
                    rotation: None,
                }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();
        assert!(
            rewind.candidates.is_empty(),
            "non-jumped server-ahead hard reset must clear stale outlier candidates"
        );
    }

    #[test]
    fn step_none_validates_pose_and_respects_created_simulator_and_resets_isr_quiet_ticks() {
        let origin = [0.0, 10.0, 0.0];

        // 1. Bogus excessive server velocity on initial step.is_none() is rejected.
        let mut sim = test_simulator(origin);
        let mut rewind = Rewind::default();
        let mut teleported = false;
        rewind
            .advance_with_context(
                &mut sim,
                100,
                Some(ServerPose {
                    step: Some(100),
                    center: [50.0, 100.0, 0.0],
                    velocity: [0.0, -5000.0, 0.0],
                    rotation: None,
                }),
                1.0 / 60.0,
                false,
                false,
                |_, _| teleported = true,
            )
            .unwrap();
        assert_eq!(rewind.rejected_poses, 1);
        assert!(!teleported);
        assert_eq!(sim.state.center, origin);

        // 2. created_simulator == true does not treat an embedded lift (> SUSPECT_DISTANCE)
        //    as a teleport or clear spawn groundedness.
        let mut sim = test_simulator([0.0, 18.0, 0.0]);
        sim.state.grounded = true;
        let mut rewind = Rewind::default();
        let mut teleported = false;
        rewind
            .advance_with_context(
                &mut sim,
                100,
                Some(ServerPose {
                    step: None,
                    center: origin,
                    velocity: [0.0; 3],
                    rotation: None,
                }),
                1.0 / 60.0,
                true,
                true,
                |_, _| teleported = true,
            )
            .unwrap();
        assert!(!teleported);
        assert!(sim.state.grounded);

        // 3. !created_simulator with a short (<= 6.0 stud) reliable teleport triggers on_teleport
        //    and clears grounded/floor even when jumped == false.
        let mut sim = test_simulator(origin);
        sim.state.grounded = true;
        let mut rewind = Rewind::default();
        rewind.floor = Some((6.5, [0.0, 0.0]));
        let mut adopted = None;
        let short_tp = [3.0, 10.0, 0.0];
        rewind
            .advance_with_context(
                &mut sim,
                100,
                Some(ServerPose {
                    step: None,
                    center: short_tp,
                    velocity: [0.0; 3],
                    rotation: None,
                }),
                1.0 / 60.0,
                false,
                true,
                |c, _| adopted = Some(c),
            )
            .unwrap();
        assert_eq!(adopted, Some(short_tp));
        assert!(!sim.state.grounded);
        assert!(rewind.floor.is_none());

        // 4. After Rewind::reset(), an initial step:Some pose resets ticks_since_isr = 0 so
        //    an immediate step:None pose on tick 2 is ignored rather than slipping through.
        let mut sim = test_simulator(origin);
        let mut rewind = Rewind::default();
        rewind.reset();
        rewind
            .advance_with_context(
                &mut sim,
                100,
                Some(ServerPose {
                    step: Some(100),
                    center: origin,
                    velocity: [0.0; 3],
                    rotation: None,
                }),
                1.0 / 60.0,
                true,
                false,
                |_, _| {},
            )
            .unwrap();
        rewind
            .advance_with_context(
                &mut sim,
                101,
                Some(ServerPose {
                    step: None,
                    center: [0.0, 4.0, 0.0],
                    velocity: [0.0; 3],
                    rotation: None,
                }),
                1.0 / 60.0,
                false,
                true,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(rewind.replication_poses_ignored, 1);
    }

    #[test]
    fn confirmed_teleport_between_six_and_eight_studs_skips_walking_step_offset() {
        let mut sim = test_simulator([0.0, 10.0, 0.0]);
        let mut rewind = Rewind::default();
        let mut step = 100u32;
        rewind.record_input(1, step, StepInput { direction: [1.0, 0.0, 0.0], jump: None });
        rewind
            .advance(
                &mut sim,
                step,
                Some(ServerPose { step: Some(step), center: [0.0, 10.0, 0.0], velocity: [0.0; 3], rotation: None }),
                1.0 / 60.0,
                |_, _| {},
            )
            .unwrap();
        for tick in 2..=8 {
            step = step.wrapping_add(4);
            rewind.record_input(tick, step, StepInput { direction: [1.0, 0.0, 0.0], jump: None });
            rewind.advance(&mut sim, step, None, 1.0 / 60.0, |_, _| {}).unwrap();
        }
        // Confirm a teleport 7.5 studs away (> SUSPECT_DISTANCE=6.0 even across MATCH_WINDOW, < 8.0) while walking fast.
        let samples_before = rewind.step_offset.1;
        let mut teleports = 0usize;
        let base_step = step.wrapping_sub(12);
        for i in 0..CONFIRMATIONS as u32 {
            let s = base_step.wrapping_add(i);
            let target_idx = rewind.history.iter().position(|p| p.step == s);
            let base = if let Some(idx) = target_idx {
                rewind.history[idx].body.center
            } else {
                sim.state.center
            };
            step = step.wrapping_add(4);
            rewind.record_input(10 + u64::from(i), step, StepInput { direction: [1.0, 0.0, 0.0], jump: None });
            rewind
                .advance(
                    &mut sim,
                    step,
                    Some(ServerPose {
                        step: Some(s),
                        center: [base[0] + 7.5, base[1], base[2]],
                        velocity: [0.0; 3],
                        rotation: None,
                    }),
                    1.0 / 60.0,
                    |_, _| {
                        teleports += 1;
                    },
                )
                .unwrap();
        }
        assert_eq!(teleports, 1, "teleport must confirm before checking step_offset");
        assert_eq!(rewind.corrections, 1);
        assert_eq!(rewind.step_offset.1, samples_before);
    }
}
