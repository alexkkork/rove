//! predict our character locally from snapshots we actually received.
//! this only changes a detached prediction. it does not edit the received world
//! or send packets, and a prediction is not proof the server accepted anything.
//! collision and the Humanoid state machine are `humanoid_motion` over `collision_world`.

use std::{collections::HashMap, fmt, hash::{Hash, Hasher}, sync::Arc};

use crate::{
    collision_world::{Collider, CollisionWorld, ShapeKind},
    humanoid_motion,
    physics_properties as received,
    session_integrity::{PhysicsIntegrityCheck, SessionIntegrity},
};
use rove_client_core::{
    physics::{Aabb, BodyState, PhysicsError},
    session::SessionRecord,
    world::{ReadOnlyNode, WorldView},
};

const MAX_DELTA_SECONDS: f64 = 0.25;
pub(crate) const MAX_WALK_SPEED: f64 = 10_000.0;
pub(crate) const MAX_LOCAL_GRAVITY: f64 = 1_000_000.0;
#[path = "prediction_gravity.rs"]
mod prediction_gravity;
#[path = "prediction_move_target.rs"]
mod prediction_move_target;
#[path = "prediction_facing.rs"]
mod prediction_facing;
#[path = "prediction_rewind.rs"]
mod prediction_rewind;
const DEFAULT_WORLD_BOUNDS: [f32; 6] = [-1.0e6, -1.0e6, -1.0e6, 1.0e6, 1.0e6, 1.0e6];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceSource {
    ServerReplication,
    VerifiedConstructorDefault,
    LocalDefault,
    LocalPrediction,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceivedFlag {
    pub value: bool,
    pub source: EvidenceSource,
}

/// Identifies one binding of the local player, Character, root part and world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnBinding {
    pub world_generation: u64,
    pub user_id: u64,
    pub character_id: u64,
    pub root_part_id: u64,
}

/// The evidence required before local prediction may advance.
///
/// The caller must build this from received state. A local default or guessed
/// owner value cannot satisfy the gate.
/// NetworkOwnerV3 value reserved for the server.
#[allow(dead_code)]
const SERVER_NETWORK_OWNER: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnCharacterEvidence {
    pub binding: OwnBinding,
    pub own_player_confirmed: bool,
    pub character_model_confirmed: bool,
    pub humanoid_confirmed: bool,
    pub root_part_confirmed: bool,
    pub root_in_workspace_confirmed: bool,
    pub assembly_root_confirmed: bool,
    pub streaming_region_confirmed: bool,
    pub anchored: Option<ReceivedFlag>,
    pub network_owner_scope: Option<u64>,
    /// Session-local network id of the server (owner of Terrain).
    pub server_owner_id: Option<u64>,
    pub client_scope: Option<u64>,
    pub ownership_granted: Option<ReceivedFlag>,
    pub server_authority_mode: Option<ReceivedFlag>,
}

impl OwnCharacterEvidence {
    fn eligible(self) -> bool {
        self.own_player_confirmed
            && self.character_model_confirmed
            && self.humanoid_confirmed
            && self.root_part_confirmed
            && self.root_in_workspace_confirmed
            && self.assembly_root_confirmed
            && self.streaming_region_confirmed
            && matches!(
                self.anchored,
                Some(ReceivedFlag {
                    value: false,
                    source: EvidenceSource::ServerReplication
                        | EvidenceSource::VerifiedConstructorDefault
                })
            )
            && matches!(
                self.ownership_granted,
                Some(ReceivedFlag {
                    value: true,
                    source: EvidenceSource::ServerReplication
                })
            )
            && self.network_owner_scope.is_some_and(|owner| match self.server_owner_id {
                // Live worlds expose the server's id via Terrain: any other
                // owner is a client, and one of them is us.
                Some(server) => owner != server,
                // Without that hint (fixtures) fall back to the scope id.
                None => Some(owner) == self.client_scope,
            })
    }

    /// `Workspace.AuthorityMode = Server`: the server simulates the character
    /// from the replicated InputActions. The client still predicts it
    /// (`prediction_rewind`), but its physics are not sent.
    pub fn server_authority(self) -> bool {
        matches!(
            self.server_authority_mode,
            Some(ReceivedFlag { value: true, source: EvidenceSource::ServerReplication })
        )
    }
}

fn authority_mode_is_server(value: &serde_json::Value) -> Option<bool> {
    if let Some(name) = value.as_str() {
        return Some(name == "Server");
    }
    if let Some(number) = value.as_i64() {
        return Some(number == 0);
    }
    let item = value.get("$enum")?;
    item.get("value")
        .and_then(serde_json::Value::as_i64)
        .map(|n| n == 0)
        .or_else(|| item.get("name").and_then(serde_json::Value::as_str).map(|n| n == "Server"))
}

/// Physics values and collision geometry detached from the received world.
#[derive(Clone, Debug, PartialEq)]
pub struct ReceivedPhysicsSnapshot {
    pub evidence: OwnCharacterEvidence,
    pub revision: u64,
    pub received_at_monotonic: f64,
    pub body: BodyState,
    pub gravity: f64,
    pub walk_speed: f64,
    pub surfaces: Vec<Aabb>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MovementIntent {
    /// World-space input; Y is ignored and X/Z strength is capped at one.
    pub direction: [f64; 3],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PredictionFrame {
    pub binding: OwnBinding,
    pub based_on_received_revision: u64,
    pub position: [f64; 3],
    pub rotation: [f64; 9],
    pub velocity: [f64; 3],
    pub grounded: bool,
    pub fixed_steps: usize,
    pub simulated_seconds: f64,
    pub dropped_seconds: f64,
    pub ground_contacts: usize,
    /// Always false: only a new received snapshot can establish server state.
    pub server_acceptance_confirmed: bool,
    /// This tick applied a script's CFrame write: the pose is new even with no step.
    pub pivoted: bool,
    /// The Humanoid state (HumanoidStateType value) the frame reports.
    pub humanoid_state: u8,
    /// A one-step state (Jumping, Landed) the Humanoid passed through since the
    /// previous frame; the sent frame reports it so the server sees it too.
    pub passed_state: Option<u8>,
}

impl PredictionFrame {
    /// The state byte for the sent physics frame.
    pub fn wire_humanoid_state(&self) -> u8 {
        self.passed_state.unwrap_or(self.humanoid_state)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LivePhysicsError {
    MissingOrUntrustedAuthorityEvidence,
    Invalidated,
    InvalidSnapshot,
    StaleSnapshot,
    BindingChanged,
    InvalidTime,
    InvalidIntent,
    InvalidWalkSpeed,
    InvalidPhysics,
}

impl fmt::Display for LivePhysicsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingOrUntrustedAuthorityEvidence => {
                "received own-character authority evidence is incomplete"
            }
            Self::Invalidated => "prediction binding has been invalidated and must be reseeded",
            Self::InvalidSnapshot => "received physics snapshot contains invalid values",
            Self::StaleSnapshot => "received physics snapshot revision or time is stale",
            Self::BindingChanged => "own-character binding changed; prediction must be reseeded",
            Self::InvalidTime => "monotonic frame time or delta is invalid",
            Self::InvalidIntent => "movement intent must be finite and bounded",
            Self::InvalidWalkSpeed => "received walk speed is outside supported bounds",
            Self::InvalidPhysics => "local physics step failed",
        })
    }
}

impl std::error::Error for LivePhysicsError {}

#[derive(Clone, Debug)]
struct PhysicsJobStatistics {
    smoothing: f64,
    world_bounds: [f32; 6],
    last_completion: Option<f64>,
    completed_jobs: u64,
    samples: u64,
    last_interval: Option<f64>,
    mean_interval: Option<f64>,
    variance: f64,
}

impl Default for PhysicsJobStatistics {
    fn default() -> Self {
        Self {
            smoothing: 0.05,
            world_bounds: DEFAULT_WORLD_BOUNDS,
            last_completion: None,
            completed_jobs: 0,
            samples: 0,
            last_interval: None,
            mean_interval: None,
            variance: 0.0,
        }
    }
}

impl PhysicsJobStatistics {
    fn completed(&mut self, now: f64, integrity: Option<&SessionIntegrity>) {
        if let Some(integrity) = integrity {
            integrity.observe_physics_comparison(
                PhysicsIntegrityCheck::Smoothing,
                (0.049..=0.051).contains(&self.smoothing),
            );
            integrity.observe_physics_comparison(
                PhysicsIntegrityCheck::WorldBounds,
                native_world_bounds_match(self.world_bounds),
            );
        }
        if let Some(last) = self.last_completion {
            let interval = now - last;
            let mean = self.mean_interval.map_or(interval, |mean| {
                self.smoothing * interval + (1.0 - self.smoothing) * mean
            });
            self.variance =
                (interval - mean).powi(2) * self.smoothing + (1.0 - self.smoothing) * self.variance;
            self.mean_interval = Some(mean);
            self.last_interval = Some(interval);
            self.samples = self.samples.saturating_add(1);
        }
        self.last_completion = Some(now);
        self.completed_jobs = self.completed_jobs.saturating_add(1);
    }

    fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "source":"local_physics_job_completions",
            "completed_jobs":self.completed_jobs,
            "interval_samples":self.samples,
            "smoothing_coefficient":self.smoothing,
            "world_bounds":self.world_bounds,
            "last_interval_seconds":self.last_interval,
            "mean_interval_seconds":self.mean_interval,
            "interval_variance_seconds_squared":self.variance
        })
    }
}

fn native_world_bounds_match(bounds: [f32; 6]) -> bool {
    bounds[0] <= -950_000.0
        && bounds[1] <= -960_000.0
        && bounds[2] <= -970_000.0
        && bounds[3] >= 960_000.0
        && bounds[4] >= 970_000.0
}

#[derive(Clone, Debug)]
struct PhysicsJobScheduler {
    configured_interval_enabled: bool,
    configured_interval_seconds: f64,
    deadline_us: Option<u64>,
    last_clock_us: Option<u64>,
    admitted_jobs: u64,
    skipped_intervals: u64,
}

/// How often the local character's movement is predicted and sent to the server, per
/// second. 60 by default: a Roblox client sends its character once per frame at 60 FPS
/// (PhysicsSenderS2 runs in the per-frame "Allocate Bandwidth and Run Senders" job and
/// skips a mechanism with no new frame). `ROVE_PHYSICS_HZ` overrides it, clamped to 30..=240.
pub(crate) fn physics_hz() -> f64 {
    std::env::var("ROVE_PHYSICS_HZ")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|hz| hz.is_finite())
        .map_or(60.0, |hz| hz.clamp(30.0, 240.0))
}

impl Default for PhysicsJobScheduler {
    fn default() -> Self {
        Self {
            configured_interval_enabled: true,
            configured_interval_seconds: 1.0 / physics_hz(),
            deadline_us: None,
            last_clock_us: None,
            admitted_jobs: 0,
            skipped_intervals: 0,
        }
    }
}

impl PhysicsJobScheduler {
    fn admit(
        &mut self,
        now: f64,
        integrity: Option<&SessionIntegrity>,
    ) -> Result<bool, LivePhysicsError> {
        if !now.is_finite() || !(0.0..2.0f64.powi(44)).contains(&now) {
            return Err(LivePhysicsError::InvalidTime);
        }
        let now_us = (now * 1_000_000.0) as u64;
        if self.last_clock_us.is_some_and(|last| now_us < last) {
            return Err(LivePhysicsError::InvalidTime);
        }
        self.last_clock_us = Some(now_us);
        let deadline = *self.deadline_us.get_or_insert(now_us);
        let interval = if self.configured_interval_enabled {
            self.configured_interval_seconds
        } else {
            1.0 / 240.0
        };
        let interval_us = interval * 1_000_000.0;
        // Callers poll about once per interval with timer jitter; a poll that lands just
        // before the deadline would otherwise lose the whole interval. Up to 15% (at most
        // 2.5 ms) early is admitted; the deadline still advances by whole intervals, so
        // the average rate is unchanged.
        let tolerance_us = (interval_us * 0.15).min(2_500.0) as u64;
        if now_us + tolerance_us < deadline {
            return Ok(false);
        }
        let missed = (now_us.saturating_sub(deadline) as f64 / interval_us) as u64;
        self.deadline_us = Some(deadline + (interval_us * (missed + 1) as f64) as u64);
        self.skipped_intervals = self.skipped_intervals.saturating_add(missed);
        self.admitted_jobs = self.admitted_jobs.saturating_add(1);
        if let Some(integrity) = integrity {
            integrity.observe_physics_comparison(
                PhysicsIntegrityCheck::Scheduler,
                self.configured_interval_enabled,
            );
        }
        Ok(true)
    }

    fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "source":"local_realtime_physics_job_scheduler",
            "configured_interval_enabled":self.configured_interval_enabled,
            "configured_interval_seconds":self.configured_interval_seconds,
            "effective_interval_seconds":if self.configured_interval_enabled {self.configured_interval_seconds} else {1.0/240.0},
            "admitted_jobs":self.admitted_jobs,
            "skipped_intervals":self.skipped_intervals
        })
    }
}

#[cfg(test)]
const NEARBY_COLLIDER_THRESHOLD: usize = 32;
/// Humanoid state changes each feedback repeats (more than fit between two VM frames).
const STATE_LOG_LEN: usize = 16;
/// Half the width of the level floor `step_once` keeps under the server's
/// last ground pose: wider than any distance walked within one reconcile.
const FLOOR_HALF_EXTENT: f64 = 256.0;
/// How long a server-authority jump request waits for the ground (0.5 s).
const JUMP_HOLD_TICKS: u32 = 30;
/// A body this little below the server's floor, not falling fast, stands on
/// it (a pose taken from the server can sit a hair under the floor's top,
/// and the ground sweep only catches surfaces from above).
const FLOOR_SNAP: f64 = 0.25;

/// Predicts the received local character in memory; no transport is attached.
#[derive(Clone, Debug)]
pub struct LivePhysicsSimulator {
    binding: OwnBinding,
    received_revision: u64,
    received_at_monotonic: f64,
    state: BodyState,
    rotation: [f64; 9],
    facing: prediction_facing::Facing,
    free_motion: bool,
    flying: bool,
    active_state: Option<u8>,
    mover_velocity: Option<[f64; 3]>,
    state_enabled: u32,
    velocity_pending: bool,
    gravity: f64,
    walk_speed: f64,
    /// Collision geometry (oriented primitive shapes in a spatial grid).
    surfaces: Arc<CollisionWorld>,
    /// The Humanoid controller's state machine and floor contact.
    motion: humanoid_motion::Motion,
    /// Hip height below the root (HipHeight; R6 adds its leg length).
    leg_height: f64,
    max_slope_angle: f64,
    scratch: Vec<u32>,
    stepper: humanoid_motion::Stepper,
    integrity: Option<SessionIntegrity>,
    job_statistics: PhysicsJobStatistics,
    job_scheduler: PhysicsJobScheduler,
    last_call_at: Option<f64>,
    last_frame_at: Option<f64>,
    invalidated: bool,
}

impl LivePhysicsSimulator {
    /// Construct from an actual received own-character snapshot.
    pub fn from_received(snapshot: ReceivedPhysicsSnapshot) -> Result<Self, LivePhysicsError> {
        validate_snapshot_parts(
            &snapshot.body,
            snapshot.received_at_monotonic,
            snapshot.gravity,
            snapshot.walk_speed,
            snapshot.surfaces.len(),
        )?;
        let surfaces = Arc::new(CollisionWorld::from_aabbs(&snapshot.surfaces));
        Self::from_received_arc(
            snapshot.evidence,
            snapshot.revision,
            snapshot.received_at_monotonic,
            snapshot.body,
            snapshot.gravity,
            snapshot.walk_speed,
            surfaces,
        )
    }

    fn from_received_arc(
        evidence: OwnCharacterEvidence,
        revision: u64,
        received_at_monotonic: f64,
        body: BodyState,
        gravity: f64,
        walk_speed: f64,
        surfaces: Arc<CollisionWorld>,
    ) -> Result<Self, LivePhysicsError> {
        validate_snapshot_parts(
            &body,
            received_at_monotonic,
            gravity,
            walk_speed,
            surfaces.len(),
        )?;
        if !evidence.eligible() {
            return Err(LivePhysicsError::MissingOrUntrustedAuthorityEvidence);
        }
        let stepper = humanoid_motion::Stepper::new(gravity);
        let motion = humanoid_motion::Motion::new(body.center, body.velocity, body.grounded);
        Ok(Self {
            binding: evidence.binding,
            received_revision: revision,
            received_at_monotonic,
            state: body,
            rotation: crate::physics_sender::IDENTITY,
            facing: prediction_facing::Facing::default(),
            free_motion: false,
            flying: false,
            active_state: None,
            mover_velocity: None,
            state_enabled: u32::MAX,
            velocity_pending: false,
            gravity,
            walk_speed,
            surfaces,
            motion,
            leg_height: 0.0,
            max_slope_angle: humanoid_motion::DEFAULT_MAX_SLOPE_ANGLE,
            scratch: Vec::new(),
            stepper,
            integrity: None,
            job_statistics: PhysicsJobStatistics::default(),
            job_scheduler: PhysicsJobScheduler::default(),
            last_call_at: None,
            last_frame_at: None,
            invalidated: false,
        })
    }

    pub fn set_integrity(&mut self, observer: SessionIntegrity) {
        self.integrity = Some(observer);
    }

    fn set_surfaces(&mut self, surfaces: Arc<CollisionWorld>) {
        if !Arc::ptr_eq(&self.surfaces, &surfaces) {
            self.surfaces = surfaces;
        }
    }

    /// The Humanoid's leg zone (HipHeight, plus the leg length for R6) and MaxSlopeAngle.
    fn set_humanoid_shape(&mut self, leg_height: f64, max_slope_angle: f64) {
        if leg_height.is_finite() && (0.0..=1_000.0).contains(&leg_height) {
            self.leg_height = leg_height.min(self.state.half_size[1] * 2.0);
        }
        if max_slope_angle.is_finite() {
            self.max_slope_angle = max_slope_angle;
        }
    }

    fn dimensions(&self) -> humanoid_motion::Dimensions {
        let leg = self.leg_height.min((self.state.half_size[1] - 1e-3).max(0.0));
        humanoid_motion::Dimensions {
            root_half: [self.state.half_size[0], self.state.half_size[1] - leg, self.state.half_size[2]],
            leg,
        }
    }

    /// The controller's input for one step: the move direction and the
    /// Humanoid settings and states that shape it.
    fn motion_input(&self, direction: [f64; 3], floor_hint: Option<(f64, [f64; 2], f64)>) -> humanoid_motion::Input {
        // A state held from outside: Lua/ChangeState (active_state), Sit, PlatformStand.
        let forced = self.active_state.filter(|state| *state != humanoid_motion::JUMPING).or_else(|| {
            if self.facing.sit {
                Some(humanoid_motion::SEATED)
            } else if self.facing.platform_stand {
                Some(humanoid_motion::PLATFORM_STANDING)
            } else {
                None
            }
        });
        let facing = {
            let (x, z) = (-self.rotation[2], -self.rotation[8]);
            let l = x.hypot(z);
            if l > 1e-9 { [x / l, z / l] } else { [0.0, -1.0] }
        };
        humanoid_motion::Input {
            move_dir: crate::movement_math::horizontal_input(direction),
            may_walk: self.facing.may_walk(self.active_state),
            forced,
            mover_velocity: self.mover_velocity,
            no_gravity: self.flying,
            keep_velocity: self.free_motion || self.velocity_pending,
            facing,
            floor_hint,
        }
    }

    fn motion_params(&self) -> humanoid_motion::Params {
        humanoid_motion::Params::new(self.walk_speed, self.stepper.gravity, self.max_slope_angle)
    }

    /// The Humanoid state the controller is in.
    pub(crate) fn humanoid_state(&self) -> u8 {
        self.motion.state
    }

    /// The controller's state changes since the last call, oldest first.
    pub(crate) fn take_state_transitions(&mut self) -> Vec<u8> {
        self.motion.take_transitions()
    }

    /// Reconcile only a newer received pose with the same own-character binding.
    /// Callers must recreate the simulator after a player/Character/root/world change.
    pub fn reconcile_received(
        &mut self,
        snapshot: ReceivedPhysicsSnapshot,
    ) -> Result<(), LivePhysicsError> {
        validate_snapshot_parts(
            &snapshot.body,
            snapshot.received_at_monotonic,
            snapshot.gravity,
            snapshot.walk_speed,
            snapshot.surfaces.len(),
        )?;
        let surfaces = Arc::new(CollisionWorld::from_aabbs(&snapshot.surfaces));
        self.reconcile_received_arc(
            snapshot.evidence,
            snapshot.revision,
            snapshot.received_at_monotonic,
            snapshot.body,
            snapshot.gravity,
            snapshot.walk_speed,
            surfaces,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn reconcile_received_arc(
        &mut self,
        evidence: OwnCharacterEvidence,
        revision: u64,
        received_at_monotonic: f64,
        body: BodyState,
        gravity: f64,
        walk_speed: f64,
        surfaces: Arc<CollisionWorld>,
    ) -> Result<(), LivePhysicsError> {
        validate_snapshot_parts(
            &body,
            received_at_monotonic,
            gravity,
            walk_speed,
            surfaces.len(),
        )?;
        if !evidence.eligible() {
            self.invalidated = true;
            self.mover_velocity = None;
            return Err(LivePhysicsError::MissingOrUntrustedAuthorityEvidence);
        }
        if evidence.binding != self.binding {
            self.invalidated = true;
            self.mover_velocity = None;
            return Err(LivePhysicsError::BindingChanged);
        }
        if revision <= self.received_revision
            || received_at_monotonic < self.received_at_monotonic
        {
            return Err(LivePhysicsError::StaleSnapshot);
        }
        self.received_revision = revision;
        self.received_at_monotonic = received_at_monotonic;
        self.state = body;
        self.velocity_pending = false;
        self.gravity = gravity;
        self.walk_speed = walk_speed;
        self.set_surfaces(surfaces);
        self.stepper = humanoid_motion::Stepper::new(gravity);
        self.sync_motion_from_body();
        self.last_call_at = None;
        self.last_frame_at = None;
        Ok(())
    }

    /// Advance a bounded local prediction using elapsed monotonic time.
    pub fn advance(
        &mut self,
        now_monotonic: f64,
        intent: MovementIntent,
    ) -> Result<PredictionFrame, LivePhysicsError> {
        self.advance_with_policy(now_monotonic, intent, false)
    }

    fn advance_with_policy(
        &mut self,
        now_monotonic: f64,
        intent: MovementIntent,
        cap_late_frame: bool,
    ) -> Result<PredictionFrame, LivePhysicsError> {
        if self.invalidated {
            return Err(LivePhysicsError::Invalidated);
        }
        if !now_monotonic.is_finite()
            || now_monotonic < self.received_at_monotonic
            || self.last_call_at.is_some_and(|last| now_monotonic <= last)
        {
            return Err(LivePhysicsError::InvalidTime);
        }
        let delta = self.last_frame_at.map_or(0.0, |last| now_monotonic - last);
        if delta > MAX_DELTA_SECONDS && !cap_late_frame {
            return Err(LivePhysicsError::InvalidTime);
        }
        let capped_delta = delta.min(MAX_DELTA_SECONDS);
        if !intent
            .direction
            .iter()
            .all(|v| v.is_finite() && v.abs() < 1.0e9)
        {
            return Err(LivePhysicsError::InvalidIntent);
        }
        let admitted = self
            .job_scheduler
            .admit(now_monotonic, self.integrity.as_ref())?;
        if !admitted {
            self.last_call_at = Some(now_monotonic);
            return Ok(self.current_frame());
        }
        if let Some(integrity) = self.integrity.as_ref() {
            integrity.observe_physics_comparison(
                PhysicsIntegrityCheck::Gravity,
                self.stepper.gravity == self.gravity,
            );
        }
        let input = self.motion_input(intent.direction, None);
        let clock = self.stepper.advance(capped_delta);
        let dims = self.dimensions();
        let params = self.motion_params();
        self.sync_motion_from_body();
        self.motion.contacts = 0;
        for _ in 0..clock.fixed_steps {
            self.motion.step(&self.surfaces, &dims, &params, &input, self.stepper.step_seconds, &mut self.scratch);
        }
        if self.flying {
            self.motion.grounded = false;
        }
        self.state.center = self.motion.position;
        self.state.velocity = self.motion.velocity;
        self.state.grounded = self.motion.grounded;
        let report = rove_client_core::physics::StepReport {
            fixed_steps: clock.fixed_steps,
            simulated_seconds: clock.simulated_seconds,
            dropped_seconds: clock.dropped_seconds,
            contacts: self.motion.contacts,
        };
        // AutoRotate: the Humanoid turns its root toward the move direction.
        self.rotation = self.facing.turn(self.rotation, intent.direction, capped_delta,
            self.active_state.or(Some(self.motion.state)), self.free_motion);
        if report.fixed_steps > 0 { self.velocity_pending=false; }
        self.job_statistics
            .completed(now_monotonic, self.integrity.as_ref());
        self.last_call_at = Some(now_monotonic);
        self.last_frame_at = Some(now_monotonic);
        let mut frame = self.current_frame();
        frame.fixed_steps = report.fixed_steps;
        frame.simulated_seconds = report.simulated_seconds;
        frame.dropped_seconds = report.dropped_seconds + delta - capped_delta;
        frame.ground_contacts = report.contacts;
        Ok(frame)
    }

    /// One fixed simulation step (1/240 s) of server-authority prediction
    /// (`prediction_rewind`), driven by a step's input instead of wall time.
    ///
    /// `jump` is the jump speed when the step's input asks for a jump; it
    /// takes effect only on the ground, as a Humanoid's Jump does. `floor` is
    /// the height and position where the server last stood the character:
    /// it counts as a floor for the controller (`Input::floor_hint`), so the
    /// prediction stays on the ground the server reported where Rove's
    /// colliders have none (meshes, terrain) or where the server's controller
    /// stands higher (Crossroads: 0.4-0.5 studs). Returns true when the step
    /// jumped.
    fn step_once(
        &mut self,
        direction: [f64; 3],
        jump: Option<f64>,
        floor: Option<(f64, [f64; 2])>,
    ) -> Result<bool, LivePhysicsError> {
        if self.invalidated {
            return Err(LivePhysicsError::Invalidated);
        }
        if !direction.iter().all(|v| v.is_finite() && v.abs() < 1.0e9) {
            return Err(LivePhysicsError::InvalidIntent);
        }
        let dt = self.stepper.step_seconds;
        self.sync_motion_from_body();
        let mut jumped = false;
        if let Some(speed) = jump.filter(|s| s.is_finite() && *s > 0.0 && *s <= 100_000.0) {
            if self.state.grounded
                && self.state.velocity[1] <= 0.0
                && !self.free_motion
                && self.mover_velocity.is_none()
                && self.facing.may_walk(self.active_state)
            {
                self.motion.jump(speed);
                jumped = true;
            }
        }
        let floor = floor.filter(|(top, xz)| top.is_finite() && xz.iter().all(|v| v.is_finite()));
        if let Some((top, _)) = floor {
            // A pose taken from the server can sit a hair under its floor's top.
            let foot = self.motion.position[1] - self.state.half_size[1];
            if !self.motion.grounded
                && !jumped
                && (-4.0..=0.0).contains(&self.motion.velocity[1])
                && (top - FLOOR_SNAP..top).contains(&foot)
            {
                self.motion.position[1] = top + self.state.half_size[1];
                self.motion.velocity[1] = 0.0;
                self.motion.grounded = true;
            }
        }
        let input = self.motion_input(direction, floor.map(|(top, xz)| (top, xz, FLOOR_HALF_EXTENT)));
        let dims = self.dimensions();
        let params = self.motion_params();
        self.motion.step(&self.surfaces, &dims, &params, &input, dt, &mut self.scratch);
        self.state.center = self.motion.position;
        self.state.velocity = self.motion.velocity;
        self.state.grounded = self.motion.grounded && !self.flying;
        self.rotation = self.facing.turn(self.rotation, direction, dt,
            self.active_state.or(Some(self.motion.state)), self.free_motion);
        self.velocity_pending = false;
        Ok(jumped)
    }

    pub fn apply_jump(&mut self, speed: f64) -> Result<bool, LivePhysicsError> {
        if self.invalidated {
            return Err(LivePhysicsError::Invalidated);
        }
        if !speed.is_finite() || speed <= 0.0 || speed > 100_000.0 {
            return Err(LivePhysicsError::InvalidIntent);
        }
        self.sync_motion_from_body();
        let dims = self.dimensions();
        let params = self.motion_params();
        let jumped = self.motion.request_jump(&self.surfaces, &dims, &params, speed, &mut self.scratch);
        if jumped {
            self.state.velocity[1] = speed;
            self.state.grounded = false;
        }
        Ok(jumped)
    }

    /// The controller follows writes to the body (received poses, velocity
    /// writes, pivots) before it steps.
    fn sync_motion_from_body(&mut self) {
        self.motion.position = self.state.center;
        self.motion.velocity = self.state.velocity;
        self.motion.grounded = self.state.grounded;
    }

    /// Move only the detached, already-authorized local root. A later received
    /// correction still wins. Preserve velocity, as a pivot is a transform edit.
    fn apply_pivot(&mut self, position: [f64; 3], rotation: [f64; 9], now: f64) -> Result<(), LivePhysicsError> {
        if self.invalidated { return Err(LivePhysicsError::Invalidated); }
        if position.iter().any(|v|!v.is_finite() || v.abs()>=1e9)
            || !crate::physics_sender::validate_rotation(rotation)
            || !now.is_finite() || now<0.
            || self.last_call_at.is_some_and(|last|now<last)
        { return Err(LivePhysicsError::InvalidIntent); }
        self.state.center=position;
        self.state.grounded=false;
        self.rotation=rotation;
        self.stepper=humanoid_motion::Stepper::new(self.gravity);
        self.sync_motion_from_body();
        self.last_frame_at=Some(now);
        Ok(())
    }

    fn current_frame(&self) -> PredictionFrame {
        PredictionFrame {
            binding: self.binding,
            based_on_received_revision: self.received_revision,
            position: self.state.center,
            rotation: self.rotation,
            velocity: self.state.velocity,
            grounded: self.state.grounded,
            fixed_steps: 0,
            pivoted: false,
            simulated_seconds: 0.0,
            dropped_seconds: 0.0,
            ground_contacts: 0,
            server_acceptance_confirmed: false,
            humanoid_state: self.motion.state,
            passed_state: None,
        }
    }

    pub fn job_report(&self) -> serde_json::Value {
        serde_json::json!({
            "job_statistics":self.job_statistics.report(),
            "job_scheduler":self.job_scheduler.report()
        })
    }

    pub fn received_revision(&self) -> u64 {
        self.received_revision
    }

    pub fn binding(&self) -> OwnBinding {
        self.binding
    }

    pub fn position(&self) -> [f64; 3] {
        self.state.center
    }

    pub fn mover_velocity(&self) -> Option<[f64; 3]> {
        self.mover_velocity
    }

    pub fn set_mover_velocity(
        &mut self,
        velocity: Option<[f64; 3]>,
    ) -> Result<(), LivePhysicsError> {
        if self.invalidated {
            return Err(LivePhysicsError::Invalidated);
        }
        if let Some(v) = velocity {
            if v.iter().any(|c| !c.is_finite() || c.abs() > 1.0e6) {
                return Err(LivePhysicsError::InvalidIntent);
            }
            self.state.velocity = v;
            if v[1] > 0.0 {
                self.state.grounded = false;
            }
            self.sync_motion_from_body();
        }
        self.mover_velocity = velocity;
        Ok(())
    }

    fn apply_humanoid_state(&mut self, state: u64) {
        self.flying = state == 6;
        self.free_motion = matches!(state, 6 | 16);
        self.active_state = match state {
            0 | 1 | 4 | 6 | 12 | 13 | 14 | 15 | 16 | 18 => Some(state as u8),
            _ => None,
        };
        if self.flying {
            self.state.grounded = false;
            if self.state.velocity[1] < 0.0
                && !self.velocity_pending
                && self.mover_velocity.is_none()
            {
                self.state.velocity[1] = 0.0;
            }
        }
    }
}

struct StackInstanceKey {
    buf: [u8; 24],
    len: u8,
}

impl StackInstanceKey {
    fn new(key: u64) -> Self {
        use std::io::Write as _;
        let mut buf = [0u8; 24];
        let mut cursor = &mut buf[..];
        let _ = write!(cursor, "{}:{}", key >> 32, key as u32);
        let len = (24 - cursor.len()) as u8;
        Self { buf, len }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len as usize]).expect("ascii instance key")
    }
}

fn hash_class_parents(parents: &HashMap<String, String>) -> u64 {
    let mut sum = parents.len() as u64;
    for (child, parent) in parents {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        child.hash(&mut h);
        parent.hash(&mut h);
        sum = sum.wrapping_add(h.finish().rotate_left(7));
    }
    sum
}

fn received_reference(value: Option<serde_json::Value>) -> Option<String> {
    value?.get("$ref")?.as_str().map(str::to_owned)
}

fn received_vector_ref(value: Option<&serde_json::Value>) -> Option<[f64; 3]> {
    let value = value?;
    let values = value.get("$vector3").unwrap_or(value).as_array()?;
    if values.len() != 3 {
        return None;
    }
    let mut result = [0.0; 3];
    for (output, value) in result.iter_mut().zip(values) {
        *output = value.as_f64().filter(|value| value.is_finite())?;
    }
    Some(result)
}

fn received_vector(value: Option<serde_json::Value>) -> Option<[f64; 3]> {
    received_vector_ref(value.as_ref())
}

fn received_instance_key(id: &str) -> Option<u64> {
    let (scope, index) = id.split_once(':')?;
    Some((scope.parse::<u64>().ok()? << 32) | index.parse::<u64>().ok()?)
}

fn extract_frame_value(v: serde_json::Value) -> Option<serde_json::Value> {
    let has_pos = received_vector_ref(v.get("$cframe").unwrap_or(&v).get("position")).is_some();
    if !has_pos {
        return None;
    }
    Some(match v {
        serde_json::Value::Object(mut map) => map
            .remove("$cframe")
            .unwrap_or(serde_json::Value::Object(map)),
        other => other,
    })
}

fn read_node_cframe(node: &ReadOnlyNode) -> Option<([f64; 3], Option<[f64; 9]>)> {
    let frame = extract_frame_value(node.property("CFrame")?)?;
    let position = received_vector_ref(frame.get("position"))?;
    let rotation = parse_frame_rotation_for_character(&frame);
    Some((position, rotation))
}

fn read_node_assembly_linear_velocity(node: &ReadOnlyNode) -> Option<[f64; 3]> {
    node.property_vec3("AssemblyLinearVelocity")
        .filter(|v| v.iter().all(|n| n.is_finite()))
        .or_else(|| received_vector(node.property("AssemblyLinearVelocity")))
}

fn read_node_frame_source(node: &ReadOnlyNode) -> Option<(serde_json::Value, bool)> {
    let cf = node.property("CFrame");
    let pv = node.property("ReplicationPV");
    match (cf, pv) {
        (Some(cf), None) => extract_frame_value(cf).map(|v| (v, true)),
        (None, Some(pv)) => extract_frame_value(pv).map(|v| (v, false)),
        (None, None) => None,
        (Some(cf), Some(pv)) => {
            let rev = |key| node.metadata_u64("property_revisions", key).unwrap_or(0);
            if rev("CFrame") > rev("ReplicationPV") {
                extract_frame_value(cf)
                    .map(|v| (v, true))
                    .or_else(|| extract_frame_value(pv).map(|v| (v, false)))
            } else {
                extract_frame_value(pv)
                    .map(|v| (v, false))
                    .or_else(|| extract_frame_value(cf).map(|v| (v, true)))
            }
        }
    }
}

fn read_node_frame(node: &ReadOnlyNode) -> Option<serde_json::Value> {
    read_node_frame_source(node).map(|(frame, _)| frame)
}

fn read_node_bool_with_default(view: &WorldView, node: &ReadOnlyNode, key: &str) -> Option<bool> {
    if node.has_property(key) {
        return node.property_bool(key);
    }
    received::property(view, node.id(), key).and_then(|v| v.as_bool())
}

fn read_node_vec3_with_default(
    view: &WorldView,
    node: &ReadOnlyNode,
    key: &str,
) -> Option<[f64; 3]> {
    if let Some(v) = node.property_vec3(key).filter(|v| v.iter().all(|n| n.is_finite())) {
        return Some(v);
    }
    if node.has_property(key) {
        return received_vector(node.property(key));
    }
    if let Some(v) = node.property_vec3("size").filter(|v| v.iter().all(|n| n.is_finite())) {
        return Some(v);
    }
    if node.has_property("size") {
        return received_vector(node.property("size"));
    }
    received_vector(received::property(view, node.id(), key))
}

fn read_node_owner_id(node: &ReadOnlyNode) -> Option<u64> {
    node.property_f64("NetworkOwnerV3")
        .filter(|v| v.is_finite() && *v >= 0.0 && v.fract() == 0.0)
        .map(|v| v as u64)
}

fn humanoid_state_name(state: u64) -> Option<&'static str> {
    match state {
        0 => Some("FallingDown"),
        1 => Some("Ragdoll"),
        2 => Some("GettingUp"),
        3 => Some("Jumping"),
        4 => Some("Swimming"),
        5 => Some("Freefall"),
        6 => Some("Flying"),
        7 => Some("Landed"),
        8 => Some("Running"),
        10 => Some("RunningNoPhysics"),
        11 => Some("StrafingNoPhysics"),
        12 => Some("Climbing"),
        13 => Some("Seated"),
        14 => Some("PlatformStanding"),
        15 => Some("Dead"),
        16 => Some("Physics"),
        18 => Some("None"),
        _ => None,
    }
}

const ORIENT_AXES: [[f64; 3]; 6] = [
    [1.0, 0.0, 0.0],
    [0.0, 1.0, 0.0],
    [0.0, 0.0, 1.0],
    [-1.0, 0.0, 0.0],
    [0.0, -1.0, 0.0],
    [0.0, 0.0, -1.0],
];

fn basis_pair_matrix(code: usize) -> Option<[f64; 9]> {
    if code >= 36 {
        return None;
    }
    let first = ORIENT_AXES[code / 6];
    let second = ORIENT_AXES[code % 6];
    let dot = first[0] * second[0] + first[1] * second[1] + first[2] * second[2];
    if dot != 0.0 {
        return None;
    }
    let cross = [
        first[1] * second[2] - first[2] * second[1],
        first[2] * second[0] - first[0] * second[2],
        first[0] * second[1] - first[1] * second[0],
    ];
    Some([
        first[0], second[0], cross[0],
        first[1], second[1], cross[1],
        first[2], second[2], cross[2],
    ])
}

/// Decode Roblox CFrame `rotation_id` selector (`1..=36`, where `2` is identity).
fn cframe_selector_matrix(selector: u64) -> Option<[f64; 9]> {
    if !(1..=36).contains(&selector) {
        return None;
    }
    basis_pair_matrix((selector - 1) as usize)
}

/// Decode Roblox ReplicationPV compact rotation selector (`1..=24`, where `1` is identity).
fn pv_selector_matrix(selector: u64) -> Option<[f64; 9]> {
    const PAIRS: [usize; 25] = [
        0, 1, 2, 4, 5, 6, 8, 9, 11, 12, 13, 15, 16, 19, 20, 22, 23, 24, 26, 27, 29, 30, 31, 33,
        34,
    ];
    if !(1..=24).contains(&selector) {
        return None;
    }
    basis_pair_matrix(PAIRS[selector as usize])
}

pub(crate) fn unpack_hex_quaternion_matrix(hex_str: &str) -> Option<[f64; 9]> {
    if hex_str.len() != 12 {
        return None;
    }
    let mut bytes = [0u8; 6];
    for (i, slot) in bytes.iter_mut().enumerate() {
        *slot = u8::from_str_radix(hex_str.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    let first = u32::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let second = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
    let omitted = (second >> 30) as usize;
    let packed = [first & 0x7fff, (second >> 15) & 0x7fff, second & 0x7fff];
    let components = [[1usize, 2, 3], [0, 2, 3], [0, 1, 3], [0, 1, 2]][omitted];
    let mut q = [0.0f64; 4];
    for (index, raw) in components.into_iter().zip(packed) {
        let signed = if raw & 0x4000 != 0 {
            (raw as i32) - 0x8000
        } else {
            raw as i32
        };
        q[index] = (f64::from(signed) / 16383.0) * std::f64::consts::FRAC_1_SQRT_2;
    }
    q[omitted] = (1.0 - q.iter().map(|v| v * v).sum::<f64>()).max(0.0).sqrt();
    let norm = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    if !norm.is_finite() || norm <= 0.0 {
        return None;
    }
    for v in &mut q {
        *v /= norm;
    }
    let [x, y, z, w] = q;
    let matrix = [
        1.0 - 2.0 * (y * y + z * z),
        2.0 * (x * y - z * w),
        2.0 * (x * z + y * w),
        2.0 * (x * y + z * w),
        1.0 - 2.0 * (x * x + z * z),
        2.0 * (y * z - x * w),
        2.0 * (x * z - y * w),
        2.0 * (y * z + x * w),
        1.0 - 2.0 * (x * x + y * y),
    ];
    crate::physics_sender::validate_rotation(matrix).then_some(matrix)
}

pub(crate) fn parse_frame_rotation(frame: &serde_json::Value) -> Option<[f64; 9]> {
    if let Some(rot) = frame.get("rotation") {
        if let Some(r) = rot.as_array() {
            if r.len() != 9 {
                return None;
            }
            let mut matrix = [0.0; 9];
            for (to, from) in matrix.iter_mut().zip(r) {
                *to = from.as_f64()?;
            }
            return crate::physics_sender::validate_rotation(matrix).then_some(matrix);
        }
        if let Some(selector) = rot.as_u64() {
            return pv_selector_matrix(selector);
        }
        if let Some(hex_str) = rot.as_str() {
            return unpack_hex_quaternion_matrix(hex_str);
        }
        return None;
    }
    let selector = frame.get("rotation_id")?.as_u64()?;
    if selector == 0 {
        return frame
            .get("packed_rotation")
            .and_then(serde_json::Value::as_str)
            .and_then(unpack_hex_quaternion_matrix);
    }
    cframe_selector_matrix(selector)
}

fn parse_frame_rotation_for_character(frame: &serde_json::Value) -> Option<[f64; 9]> {
    parse_frame_rotation(frame)
}

fn is_character_root_class(class: Option<&str>, parents: &HashMap<String, String>) -> bool {
    let Some(mut cur) = class else {
        return false;
    };
    if matches!(cur, "Part" | "BasePart" | "MeshPart") {
        return true;
    }
    for _ in 0..64 {
        if cur == "BasePart" {
            return true;
        }
        let Some(parent) = parents.get(cur) else {
            return false;
        };
        cur = parent;
    }
    false
}

#[derive(Clone, Debug)]
struct ResolvedSnapshotParts {
    evidence: OwnCharacterEvidence,
    revision: u64,
    body: BodyState,
    gravity: f64,
    walk_speed: f64,
    surfaces: Arc<CollisionWorld>,
    /// HipHeight (+ R6 leg length): how far the root stands above its floor.
    leg_height: f64,
    max_slope_angle: f64,
    root_id: String,
    workspace_id: String,
    received_rotation: Option<[f64; 9]>,
    /// The received root position as sent (`body.center` may be lifted out
    /// of a collider the body starts inside).
    received_center: [f64; 3],
    walk_speed_revision: u64,
    pose_revision: u64,
    cframe_won: bool,
}

/// Build a detached prediction snapshot only from properties in this received view.
pub fn received_snapshot(
    view: &WorldView,
    class_parents: &HashMap<String, String>,
    player_id: &str,
    user_id: u64,
    client_scope: u64,
    streaming_region_confirmed: bool,
    now_monotonic: f64,
) -> Option<ReceivedPhysicsSnapshot> {
    let parts = resolve_snapshot_parts(
        view,
        class_parents,
        player_id,
        user_id,
        client_scope,
        streaming_region_confirmed,
        None,
        None,
        |character, root, _, _, _| {
            let (surfaces, server_owner_id) =
                received_surfaces_excluding_and_terrain(view, class_parents, Some(character), Some(root), None);
            (Arc::new(CollisionWorld::new(surfaces)), server_owner_id)
        },
    )?;
    Some(ReceivedPhysicsSnapshot {
        evidence: parts.evidence,
        revision: parts.revision,
        received_at_monotonic: now_monotonic,
        body: parts.body,
        gravity: parts.gravity,
        walk_speed: parts.walk_speed,
        surfaces: parts.surfaces.aabbs().to_vec(),
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_snapshot_parts(
    view: &WorldView,
    class_parents: &HashMap<String, String>,
    player_id: &str,
    user_id: u64,
    client_scope: u64,
    streaming_region_confirmed: bool,
    humanoid_hint: Option<&str>,
    character_children: Option<&[String]>,
    resolve_colliders: impl FnOnce(&str, &str, [f64; 3], Option<[f64; 9]>, bool) -> (Arc<CollisionWorld>, Option<u64>),
) -> Option<ResolvedSnapshotParts> {
    if view.class_name(player_id) != Some("Player")
        || view
            .get_property(player_id, "UserId")
            .and_then(|value| value.as_f64())
            != Some(user_id as f64)
    {
        return None;
    }
    let character = received_reference(view.get_property(player_id, "Character"))?;
    if view.class_name(&character) != Some("Model") {
        return None;
    }
    let mut humanoid = humanoid_hint
        .filter(|id| {
            view.class_name(id) == Some("Humanoid") && view.parent(id) == Some(character.as_str())
        })
        .map(str::to_owned);
    if humanoid.is_none() {
        if let Some(children) = character_children {
            for id in children {
                if view.class_name(id) == Some("Humanoid")
                    && view.parent(id) == Some(character.as_str())
                {
                    humanoid = Some(id.clone());
                }
            }
        } else {
            view.for_each_node(|node| {
                if node.class_name() == "Humanoid"
                    && view.parent(node.id()) == Some(character.as_str())
                {
                    humanoid = Some(node.id().to_owned());
                }
            });
        }
    }
    let humanoid = humanoid?;
    let valid_root = |id: &str| {
        is_character_root_class(view.class_name(id), class_parents)
            && view.parent(id) == Some(character.as_str())
    };
    let primary = received_reference(view.get_property(&character, "PrimaryPart"));
    let mut root = received_reference(view.get_property(&humanoid, "RootPart"))
        .filter(|id| valid_root(id))
        .or_else(|| primary.clone().filter(|id| valid_root(id)));
    if root.is_none() {
        for candidate_name in ["HumanoidRootPart", "Torso", "UpperTorso"] {
            if root.is_some() {
                break;
            }
            if let Some(children) = character_children {
                for id in children {
                    if valid_root(id) && received::name_is(view, id, candidate_name) {
                        root = Some(id.clone());
                        break;
                    }
                }
            } else {
                view.for_each_node(|node| {
                    if root.is_none()
                        && view.parent(node.id()) == Some(character.as_str())
                        && is_character_root_class(Some(node.class_name()), class_parents)
                        && received::name_is(view, node.id(), candidate_name)
                    {
                        root = Some(node.id().to_owned());
                    }
                });
            }
        }
    }
    let root = root?;
    let root_node = view.read_only_node(&root)?;
    let (frame, cframe_won) = read_node_frame_source(&root_node)?;
    let position = received_vector_ref(frame.get("position"))?;
    let received_rotation = parse_frame_rotation_for_character(&frame);
    let mut half_size = read_node_vec3_with_default(view, &root_node, "Size")?.map(|v| v / 2.0);
    let mut leg_height = 0.0;
    let humanoid_node = view.read_only_node(&humanoid)?;
    if let Some(hip) = if humanoid_node.has_property("HipHeight") {
        humanoid_node.property_f64("HipHeight")
    } else {
        received::property(view, &humanoid, "HipHeight").and_then(|v| v.as_f64())
    }
    .filter(|v| v.is_finite() && *v >= 0.)
    {
        let rig = humanoid_node
            .property("RigType")
            .or_else(|| received::property(view, &humanoid, "RigType"))
            .and_then(|v| v.as_u64().or_else(|| v["$enum"]["value"].as_u64()));
        let mut r6_leg = None;
        if rig == Some(0) {
            let mut visit = |id: &str| {
                if view.parent(id) == Some(character.as_str())
                    && received::name_is(view, id, "Left Leg")
                {
                    r6_leg = received_vector(
                        view.get_property(id, "Size")
                            .or_else(|| view.get_property(id, "size")),
                    )
                    .map(|v| v[1]);
                }
            };
            if let Some(children) = character_children {
                for id in children {
                    visit(id);
                }
            } else {
                view.for_each_node(|node| visit(node.id()));
            }
        }
        if rig == Some(1) || r6_leg.is_some() {
            half_size[1] += hip + r6_leg.unwrap_or(0.);
            // The legs below the root don't collide; the Humanoid stands this far up.
            leg_height = hip + r6_leg.unwrap_or(0.);
        }
    }
    let velocity = read_node_assembly_linear_velocity(&root_node)
        .or_else(|| received_vector_ref(frame.get("decoded_velocities")?.get(0)))
        .unwrap_or([0.0; 3]);
    let workspace = received_workspace_id(view, &root)?.to_owned();
    let gravity =
        received::property(view, &workspace, "Gravity").and_then(|value| value.as_f64())?;
    let walk_speed = if humanoid_node.has_property("WalkSpeed") {
        humanoid_node.property_f64("WalkSpeed")?
    } else {
        received::property(view, &humanoid, "WalkSpeed").and_then(|value| value.as_f64())?
    };
    let walk_speed_revision = humanoid_node
        .metadata_u64("property_revisions", "WalkSpeed")
        .unwrap_or(0);
    let max_slope_angle = if humanoid_node.has_property("MaxSlopeAngle") {
        humanoid_node.property_f64("MaxSlopeAngle")
    } else {
        received::property(view, &humanoid, "MaxSlopeAngle").and_then(|v| v.as_f64())
    }
    .filter(|v| v.is_finite())
    .unwrap_or(humanoid_motion::DEFAULT_MAX_SLOPE_ANGLE);
    let network_owner_scope = read_node_owner_id(&root_node);
    // Workspace.AuthorityMode (Enum.AuthorityMode.Server = 0): the server
    // simulates every character from the players' InputActions
    // (input_sender) and ignores client physics frames, so the own character
    // follows the received pose.
    // (There is no replicated "ServerAuthorityMode" property.)
    let server_authority = view
        .get_property(&workspace, "AuthorityMode")
        .and_then(|value| authority_mode_is_server(&value))
        .map(|value| ReceivedFlag {
            value,
            source: EvidenceSource::ServerReplication,
        });
    let explicit_anchored = root_node.property("Anchored");
    let anchored = explicit_anchored
        .as_ref()
        .and_then(|v| v.as_bool())
        .map(|value| ReceivedFlag {
            value,
            source: EvidenceSource::ServerReplication,
        })
        .or_else(|| {
            if explicit_anchored.is_some() {
                return None;
            }
            received::property(view, &root, "Anchored")
                .and_then(|value| value.as_bool())
                .map(|value| ReceivedFlag {
                    value,
                    source: EvidenceSource::VerifiedConstructorDefault,
                })
        });
    let reliable_pose_revision = root_node
        .metadata_u64("property_revisions", "CFrame")
        .unwrap_or(0)
        .max(root_node.created_sequence().unwrap_or(0));
    let pose_revision = if server_authority.is_some_and(|flag| flag.value) {
        reliable_pose_revision
    } else {
        reliable_pose_revision.max(
            root_node
                .metadata_u64("property_revisions", "ReplicationPV")
                .unwrap_or(0),
        )
    };
    let character_key = received_instance_key(&character)?;
    let root_part_key = received_instance_key(&root)?;
    let (surfaces, server_owner_id) = resolve_colliders(
        &character,
        &root,
        position,
        received_rotation,
        server_authority.is_some_and(|flag| flag.value),
    );
    // A root that starts inside geometry (spawn inside terrain) is lifted onto
    // that collider's top so the controller starts supported instead of sinking.
    let received_center = position;
    let mut position = position;
    let mut scratch = Vec::new();
    let dims = humanoid_motion::Dimensions {
        root_half: [half_size[0], (half_size[1] - leg_height).max(1e-3), half_size[2]],
        leg: leg_height.min(half_size[1] - 1e-3).max(0.0),
    };
    let mut embedded = false;
    surfaces.query(position, position, &mut scratch);
    let containing = scratch.iter().copied().find(|i| surfaces.collider(*i).contains(position));
    if let Some(index) = containing {
        let collider = *surfaces.collider(index);
        let above = [position[0], collider.maximum[1] + 1.0, position[2]];
        if let Some((distance, _)) = collider.raycast(above, [0.0, -1.0, 0.0], collider.maximum[1] - collider.minimum[1] + 2.0) {
            let top = above[1] - distance + dims.leg + dims.root_half[1];
            if position[1] < top {
                position[1] = top;
            }
            embedded = true;
        }
    }
    // Standing on (or just above) a walkable floor.
    let params = humanoid_motion::Params::new(walk_speed, gravity, max_slope_angle);
    let grounded = embedded
        || humanoid_motion::probe_floor(&surfaces, position, &dims, &params, dims.leg + 0.35, &mut scratch)
            .is_some_and(|floor| position[1] - dims.root_half[1] - dims.leg - floor.height >= -0.35);
    let raw_assembly = root_node.property("AssemblyRootPart");
    let assembly = received_reference(raw_assembly.clone());
    let raw_physics_rep = root_node.property("PhysicsRepRootPart");
    let physics_rep = received_reference(raw_physics_rep.clone());
    Some(ResolvedSnapshotParts {
        evidence: OwnCharacterEvidence {
            binding: OwnBinding {
                world_generation: client_scope,
                user_id,
                character_id: character_key,
                root_part_id: root_part_key,
            },
            own_player_confirmed: true,
            character_model_confirmed: true,
            humanoid_confirmed: true,
            root_part_confirmed: true,
            root_in_workspace_confirmed: true,
            assembly_root_confirmed: assembly.as_deref() == Some(root.as_str())
                || (raw_assembly.is_none()
                    && (raw_physics_rep.is_none()
                        || physics_rep.as_deref() == Some(root.as_str()))),
            streaming_region_confirmed,
            anchored,
            network_owner_scope,
            server_owner_id,
            client_scope: Some(client_scope),
            ownership_granted: Some(ReceivedFlag {
                value: network_owner_scope.is_some_and(|owner| match server_owner_id {
                    Some(server) => owner != server,
                    None => Some(owner) == Some(client_scope),
                }),
                source: EvidenceSource::ServerReplication,
            }),
            server_authority_mode: server_authority,
        },
        revision: view.sequence(),
        body: BodyState {
            center: position,
            velocity,
            half_size,
            grounded,
        },
        gravity,
        walk_speed,
        surfaces,
        leg_height: dims.leg,
        max_slope_angle,
        root_id: root,
        workspace_id: workspace,
        received_rotation,
        received_center,
        walk_speed_revision,
        pose_revision,
        cframe_won,
    })
}

/// `is_descendant_of` for many instances in one pass over an unchanged view. `known` holds,
/// for nodes already passed, how many parent steps lie between them and `ancestor` (None:
/// their chain ends without it), so instances that share a model stop at the first known
/// ancestor and still get exactly the plain walk's answer, 64-step bound included. A walk
/// cut off by the bound learns nothing about the nodes it passed and records nothing.
fn is_descendant_memo<'v>(
    view: &'v WorldView,
    id: &str,
    ancestor: &str,
    known: &mut HashMap<&'v str, Option<usize>, foldhash::fast::RandomState>,
) -> bool {
    const BOUND: usize = 64;
    if id == ancestor {
        return true;
    }
    let mut path: Vec<&'v str> = Vec::new();
    let mut current = view.parent(id);
    // Parent steps from `id` to `ancestor`, once resolved.
    let mut resolved = None;
    for step in 1..=BOUND {
        let Some(parent) = current else {
            resolved = Some(None);
            break;
        };
        if parent == ancestor {
            resolved = Some(Some(step));
            break;
        }
        if let Some(&found) = known.get(parent) {
            resolved = Some(found.map(|rest| step + rest));
            break;
        }
        path.push(parent);
        current = view.parent(parent);
    }
    let Some(distance) = resolved else { return false };
    for (index, parent) in path.into_iter().enumerate() {
        // path[index] is index + 1 steps above `id`.
        known.insert(parent, distance.map(|d| d - (index + 1)));
    }
    distance.is_some_and(|d| d <= BOUND)
}

#[cfg(test)]
fn is_descendant_of(view: &WorldView, id: &str, ancestor: &str) -> bool {
    if id == ancestor {
        return true;
    }
    let mut current = view.parent(id);
    for _ in 0..64 {
        let Some(parent) = current else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        current = view.parent(parent);
    }
    false
}

#[allow(dead_code)]
fn received_surfaces(view: &WorldView, parents: &HashMap<String, String>) -> Vec<Collider> {
    received_surfaces_excluding(view, parents, None, None)
}

fn received_surfaces_excluding(
    view: &WorldView,
    parents: &HashMap<String, String>,
    exclude_character: Option<&str>,
    exclude_root: Option<&str>,
) -> Vec<Collider> {
    received_surfaces_excluding_and_terrain(view, parents, exclude_character, exclude_root, None).0
}

/// `terrain_floor_top`: where to put ground for a Terrain whose extent was
/// not replicated. Rove does not decode terrain voxels, so without a value
/// (no terrain data received) Terrain adds no collider at all.
/// Per-part collider results from the last build, keyed by node id and valid
/// while the node keeps the same immutable record. Rebuilding colliders used
/// to decode every part's Anchored/CanCollide/CFrame/Size on each world
/// change (every packet); now only changed parts are decoded again.
#[derive(Default)]
pub(crate) struct ColliderMemo {
    /// id -> (record the result came from, collider, build stamp)
    parts: HashMap<Arc<str>, (rove_client_core::world::ReadOnlyNode, Option<(Collider, bool)>, u32), foldhash::fast::RandomState>,
    class_is_part: HashMap<Box<str>, bool, foldhash::fast::RandomState>,
    stamp: u32,
}

impl std::fmt::Debug for ColliderMemo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColliderMemo").field("parts", &self.parts.len()).finish()
    }
}

fn is_base_part_class<'a>(parents: &'a HashMap<String, String>, mut class: &'a str) -> bool {
    for _ in 0..64 {
        if class == "BasePart" {
            return true;
        }
        let Some(parent) = parents.get(class) else {
            return false;
        };
        class = parent;
    }
    false
}

/// The collider a collidable part contributes, from its own record: its real
/// primitive shape (Block, Wedge, CornerWedge, Cylinder, Ball) at its CFrame.
/// Mesh and union parts use their oriented bounding box. The flag is Anchored.
fn part_collider(view: &WorldView, node: &rove_client_core::world::ReadOnlyNode) -> Option<(Collider, bool)> {
    if read_node_bool_with_default(view, node, "CanCollide") != Some(true) {
        return None;
    }
    let anchored = read_node_bool_with_default(view, node, "Anchored") == Some(true);
    let frame = read_node_frame(node)?;
    let rotation = parse_frame_rotation(&frame)?;
    let position = received_vector_ref(frame.get("position"))?;
    let size = read_node_vec3_with_default(view, node, "Size")?;
    let class = node.class_name();
    let part_type = (class == "Part")
        .then(|| {
            let value = node.property("Shape").or_else(|| node.property("shape"))
                .or_else(|| received::property(view, node.id(), "Shape"))?;
            value.as_i64().or_else(|| value["$enum"].as_i64()).or_else(|| value["$enum"]["value"].as_i64())
        })
        .flatten();
    Collider::new(ShapeKind::of(class, part_type), position, rotation, size, class == "TrussPart")
        .map(|collider| (collider, anchored))
}

fn received_surfaces_excluding_and_terrain(
    view: &WorldView,
    parents: &HashMap<String, String>,
    exclude_character: Option<&str>,
    exclude_root: Option<&str>,
    terrain_floor_top: Option<f64>,
) -> (Vec<Collider>, Option<u64>) {
    received_surfaces_memo(view, parents, exclude_character, exclude_root, terrain_floor_top, &mut ColliderMemo::default())
}

fn received_surfaces_memo(
    view: &WorldView,
    parents: &HashMap<String, String>,
    exclude_character: Option<&str>,
    exclude_root: Option<&str>,
    terrain_floor_top: Option<f64>,
    memo: &mut ColliderMemo,
) -> (Vec<Collider>, Option<u64>) {
    let mut surfaces = Vec::new();
    let mut terrain_owner = None;
    memo.stamp = memo.stamp.wrapping_add(1);
    let stamp = memo.stamp;
    let parts = &mut memo.parts;
    let class_is_part = &mut memo.class_is_part;
    let mut in_character_known = HashMap::with_hasher(foldhash::fast::RandomState::default());
    // Only parts in the Workspace collide (not ReplicatedStorage, Lighting, ...).
    let workspace = exclude_root.and_then(|root| received_workspace_id(view, root));
    let mut in_workspace_known = HashMap::with_hasher(foldhash::fast::RandomState::default());
    // Unanchored parts collide too (Natural Disaster Survival's maps are mostly
    // unanchored), except those of characters: a Model holding a Humanoid.
    let mut humanoid_models = std::collections::HashSet::<Arc<str>, foldhash::fast::RandomState>::default();
    let mut unanchored: Vec<(Collider, Arc<str>)> = Vec::new();
    view.for_each_node(|node| {
        if node.class_name() == "Humanoid" {
            if let rove_client_core::world::ReadOnlyField::Value(parent) = node.parent() {
                humanoid_models.insert(Arc::from(parent));
            }
            return;
        }
        // The server's session-local network id: Terrain is always server-owned.
        if node.class_name() == "Terrain" {
            if terrain_owner.is_none() {
                terrain_owner = read_node_owner_id(&node);
            }
            if exclude_root.is_some_and(|root| node.id() == root) {
                return;
            }
            // Terrain is not a BasePart. With a replicated extent, model it as
            // one unrotated box. Otherwise the old 2048x512x2048 guess put a
            // floor at y=256 on every place (bodies hovered there, e.g. 68
            // studs above Natural Disaster Survival's tower), so only add a
            // floor when terrain data arrived, at the height given.
            if surfaces.len() < 65_536 {
                let size = received_vector(
                    node.property("Size")
                        .or_else(|| received::property(view, node.id(), "Size")),
                );
                let bounds = match (size, terrain_floor_top) {
                    (Some(size), _) => Aabb::new(
                        std::array::from_fn(|i| -size[i] / 2.),
                        std::array::from_fn(|i| size[i] / 2.),
                    )
                    .ok(),
                    (None, Some(top)) if top.is_finite() => {
                        Aabb::new([-16_384., top - 512., -16_384.], [16_384., top, 16_384.]).ok()
                    }
                    (None, _) => None,
                };
                if let Some(bounds) = bounds.and_then(Collider::from_aabb) {
                    surfaces.push(bounds);
                }
            }
            return;
        }
        if exclude_root.is_some_and(|root| node.id() == root) {
            return;
        }
        let class = node.class_name();
        let is_part = match class_is_part.get(class) {
            Some(&known) => known,
            None => {
                let known = is_base_part_class(parents, class);
                class_is_part.insert(class.into(), known);
                known
            }
        };
        if !is_part {
            return;
        }
        let collider = match parts.get_mut(node.id()) {
            Some(entry) => {
                if !entry.0.same_record(&node) {
                    entry.1 = part_collider(view, &node);
                    entry.0 = node.clone();
                }
                entry.2 = stamp;
                entry.1
            }
            None => {
                let collider = part_collider(view, &node);
                parts.insert(node.shared_id(), (node.clone(), collider, stamp));
                collider
            }
        };
        if let Some((bounds, anchored)) = collider {
            // Membership in the character can change through an ancestor, so
            // it is checked on every build (only for colliders).
            let in_character = exclude_character.is_some_and(|char_id| {
                matches!(node.parent(), rove_client_core::world::ReadOnlyField::Value(p) if p == char_id)
                    || is_descendant_memo(view, node.id(), char_id, &mut in_character_known)
            });
            let in_workspace = workspace.is_none_or(|ws| is_descendant_memo(view, node.id(), ws, &mut in_workspace_known));
            if !in_character && in_workspace && surfaces.len() + unanchored.len() < 65_536 {
                if anchored {
                    surfaces.push(bounds);
                } else {
                    unanchored.push((bounds, node.shared_id()));
                }
            }
        }
    });
    for (bounds, id) in unanchored {
        let mut current = view.parent(&id);
        let mut character = false;
        for _ in 0..16 {
            let Some(parent) = current else { break };
            if humanoid_models.contains(parent) {
                character = true;
                break;
            }
            current = view.parent(parent);
        }
        if !character {
            surfaces.push(bounds);
        }
    }
    // Parts that are gone (or no longer parts) were not visited this build.
    memo.parts.retain(|_, entry| entry.2 == stamp);
    (surfaces, terrain_owner)
}

fn received_workspace_id<'a>(view: &'a WorldView, root: &str) -> Option<&'a str> {
    let mut current = view.parent(root);
    for _ in 0..64 {
        let id = current?;
        if view.class_name(id) == Some("Workspace") { return Some(id); }
        current = view.parent(id);
    }
    None
}

pub fn received_humanoid_id(view: &WorldView, player_id: &str) -> Option<String> {
    let character = received_reference(view.get_property(player_id, "Character"))?;
    let mut result = None;
    view.for_each_node(|node| {
        if node.class_name() == "Humanoid" && view.parent(node.id()) == Some(character.as_str()) {
            result = Some(node.id().to_owned());
        }
    });
    result
}

pub(crate) fn camera_relative_direction(
    direction: [f64; 3],
    camera: Option<&serde_json::Value>,
) -> Option<[f64; 3]> {
    let rotation = camera?.get("rotation")?.as_array()?;
    if rotation.len() != 9 {
        return None;
    }
    let mut matrix = [0.0; 9];
    for (output, value) in matrix.iter_mut().zip(rotation) {
        *output = value.as_f64().filter(|value| value.is_finite())?;
    }
    for row in 0..3 {
        let values = &matrix[row * 3..row * 3 + 3];
        let length = values.iter().map(|value| value * value).sum::<f64>();
        if (length - 1.0).abs() > 0.001 {
            return None;
        }
        for other in 0..row {
            let dot = (0..3)
                .map(|column| matrix[row * 3 + column] * matrix[other * 3 + column])
                .sum::<f64>();
            if dot.abs() > 0.001 {
                return None;
            }
        }
    }
    let determinant = matrix[0] * (matrix[4] * matrix[8] - matrix[5] * matrix[7])
        - matrix[1] * (matrix[3] * matrix[8] - matrix[5] * matrix[6])
        + matrix[2] * (matrix[3] * matrix[7] - matrix[4] * matrix[6]);
    if (determinant - 1.0).abs() > 0.001 {
        return None;
    }
    // Use the camera's horizontal heading, not a foreshortened projection:
    // pitch must not turn a full stick input into a partial one. At a vertical
    // look direction, its right axis supplies a stable horizontal heading.
    let (mut cosine, mut sine) = (matrix[8], matrix[2]);
    let mut length = cosine.hypot(sine);
    if length < 1e-8 {
        (cosine, sine) = (matrix[0], -matrix[6]);
        length = cosine.hypot(sine);
    }
    if length < 1e-8 { return None; }
    cosine /= length;
    sine /= length;
    let input = crate::movement_math::horizontal_input(direction);
    Some([cosine * input[0] + sine * input[2], 0.0,
        cosine * input[2] - sine * input[0]])
}

fn jump_speed(settings: &serde_json::Value, gravity: f64) -> Option<f64> {
    let settings = settings.as_object()?;
    let boolean = |name, default| {
        settings
            .get(name)
            .map(serde_json::Value::as_bool)
            .unwrap_or(Some(default))
    };
    if boolean("PlatformStand", false)? || boolean("Sit", false)? {
        return None;
    }
    let number = |name, default| {
        settings
            .get(name)
            .map(serde_json::Value::as_f64)
            .unwrap_or(Some(default))
            .filter(|value| value.is_finite())
    };
    if number("Health", 100.0)? <= 0.0 {
        return None;
    }
    let use_power = boolean("UseJumpPower", true)?;
    let strength = if use_power {
        number("JumpPower", 50.0)?
    } else {
        number("JumpHeight", 7.2)?
    };
    if strength < 0.0 || (use_power && strength > 1000.0) {
        return None;
    }
    let speed = if use_power {
        strength
    } else {
        (2.0 * gravity * strength).sqrt()
    };
    speed.is_finite().then_some(speed)
}

#[derive(Clone, Debug)]
struct MoveToState {
    target: [f64; 3],
    part: Option<String>,
    local: Option<prediction_move_target::TargetPose>,
    started_at: f64,
    sequence: u64,
}

impl MoveToState {
    fn resolve(&self, view: &WorldView, parents: &HashMap<String, String>, workspace: &str) -> Option<[f64; 3]> {
        let Some(part) = self.part.as_deref() else { return Some(self.target); };
        if let Some(local) = self.local.as_ref().filter(|pose| !pose.received) {
            return (view.class_name(part).is_none() && local.workspace.as_deref()==Some(workspace))
                .then(|| local.resolve(self.target)).flatten();
        }
        let mut class = view.class_name(part)?;
        for _ in 0..64 {
            if class == "BasePart" { break; }
            class = parents.get(class)?;
        }
        if class != "BasePart" || received_workspace_id(view, part) != Some(workspace) {
            return None;
        }
        if let Some(local) = self.local.as_ref().filter(|pose| !pose.stale(view,part)) {
            return (local.workspace.as_deref()==Some(workspace))
                .then(|| local.resolve(self.target)).flatten();
        }
        let frame = received::frame(view, part)?;
        let position = received_vector_ref(frame.get("position"))?;
        let rotation = parse_frame_rotation(&frame)?;
        let goal = std::array::from_fn(|i| position[i]
            + (0..3).map(|j| rotation[i * 3 + j] * self.target[j]).sum::<f64>());
        goal.iter().all(|v| v.is_finite() && v.abs() < 1e9).then_some(goal)
    }
}

#[derive(Clone, Debug)]
struct CachedColliderSet {
    world_generation: u64,
    world_sequence: u64,
    world_node_count: usize,
    class_parents_hash: u64,
    character_id: u64,
    root_part_id: u64,
    received_center: [f64; 3],
    player_shared_id: Arc<str>,
    surfaces: Arc<CollisionWorld>,
    server_owner_id: Option<u64>,
    built_at: f64,
}

/// How long colliders may be reused while only properties changed (same instance count).
/// Surfaces are anchored, collidable parts, which rarely move; parts arriving or leaving
/// change the count and rebuild at once. A full rebuild scans every received instance,
/// and a busy game sends ~70 batches a second.
const COLLIDER_REUSE_SECONDS: f64 = 0.2;
/// The least time between rebuilds when instances arrive or leave: a streaming game
/// changes the instance count in nearly every batch.
const COLLIDER_REBUILD_MIN_SECONDS: f64 = 0.05;

#[derive(Clone, Debug)]
struct CachedWorldState {
    world_generation: u64,
    world_sequence: u64,
    world_node_count: usize,
    class_parents_hash: u64,
    user_id: u64,
    player_id: Box<str>,
    player_shared_id: Arc<str>,
    character_id: Option<Box<str>>,
    humanoid_id: Option<Box<str>>,
    received_pose_revision: u64,
    terrain_voxels_received: bool,
    colliders_throttled: bool,
    snapshot_computed: bool,
    snapshot: Option<ResolvedSnapshotParts>,
}

#[derive(Debug)]
pub struct LocalPrediction {
    /// Set by the session when the server sent terrain cluster data.
    pub terrain_voxels_received: bool,
    /// Fallback terrain floor per `(character_id, root_part_id)`: just under
    /// where the server placed it (never above the old y=256 guess), refreshed
    /// on received teleports or root changes.
    terrain_floor: Option<(String, String, f64, [f64; 3])>,
    collider_memo: ColliderMemo,
    simulator: Option<LivePhysicsSimulator>,
    intent: MovementIntent,
    cursor: u64,
    frame: Option<PredictionFrame>,
    rejected_intents: u64,
    accepted_pivots: u64,
    camera_relative_intents: u64,
    received_state_dirty: bool,
    accepted_velocities: u64,
    accepted_state_changes: u64,
    accepted_walk_speed_writes: u64,
    walk_speed_override: Option<f64>,
    last_received_walk_speed: Option<(f64, u64)>,
    gravity_setting: prediction_gravity::GravitySetting,
    accepted_jumps: u64,
    /// The controller's Humanoid state changes, numbered, newest last. Each
    /// feedback carries the recent ones so Lua and the server see every state
    /// in order even when feedback frames are coalesced.
    state_log: std::collections::VecDeque<(u64, u8)>,
    state_sequence: u64,
    rejected_jumps: u64,
    move_to: Option<MoveToState>,
    completed_move_to: u64,
    expired_move_to: u64,
    move_to_result: Option<(u64, bool)>,
    facing: prediction_facing::Facing,
    humanoid: Option<String>,
    last_received_pose: Option<([f64; 3], Option<[f64; 9]>, u64)>,
    last_received_velocity: Option<([f64; 3], u64)>,
    received_velocity_revision: u64,
    received_pose_revision: u64,
    received_reliable_pose_revision: u64,
    observed_world_revision: u64,
    character_children: crate::character_children::CharacterChildren,
    geometry: Arc<CollisionWorld>,
    cached_colliders: Option<CachedColliderSet>,
    cached_world: Option<CachedWorldState>,
    collider_builds: u64,
    fixed_steps: u64,
    simulated_seconds: f64,
    dropped_seconds: f64,
    ground_contacts: u64,
    last_reason: &'static str,
    /// Server-authority prediction (`prediction_rewind`).
    rewind: prediction_rewind::Rewind,
    server_authority: bool,
    /// Set by the session each tick in server-authority places: the server
    /// step the input frame of this tick is for, and the tick's id.
    pub input_target: Option<(u32, u64)>,
    /// Set by the session before each ISR record: the packet's server step.
    pub isr_step: Option<u32>,
    received_pose_step: Option<Option<u32>>,
    received_reliable_pose: bool,
    /// A Jump request (speed, ticks left): like Humanoid.Jump it stays
    /// until the character jumps, for at most `JUMP_HOLD_TICKS`.
    jump_hold: Option<(f64, u32)>,
    last_tick_at: Option<f64>,
}

impl Default for LocalPrediction {
    fn default() -> Self {
        Self {
            terrain_voxels_received: false,
            terrain_floor: None,
            collider_memo: ColliderMemo::default(),
            simulator: None,
            intent: MovementIntent {
                direction: [0.0; 3],
            },
            cursor: 0,
            frame: None,
            rejected_intents: 0,
            accepted_pivots: 0,
            camera_relative_intents: 0,
            received_state_dirty: true,
            accepted_velocities: 0,
            accepted_state_changes: 0,
            accepted_walk_speed_writes: 0,
            walk_speed_override: None,
            last_received_walk_speed: None,
            gravity_setting: prediction_gravity::GravitySetting::default(),
            accepted_jumps: 0,
            state_log: std::collections::VecDeque::new(),
            state_sequence: 0,
            rejected_jumps: 0,
            move_to: None,
            completed_move_to: 0,
            expired_move_to: 0,
            move_to_result: None,
            facing: prediction_facing::Facing::default(),
            humanoid: None,
            last_received_pose: None,
            last_received_velocity: None,
            received_velocity_revision: 0,
            received_pose_revision: 0,
            received_reliable_pose_revision: 0,
            observed_world_revision: 0,
            character_children: crate::character_children::CharacterChildren::default(),
            geometry: Arc::new(CollisionWorld::default()),
            cached_colliders: None,
            cached_world: None,
            collider_builds: 0,
            fixed_steps: 0,
            simulated_seconds: 0.,
            dropped_seconds: 0.,
            ground_contacts: 0,
            last_reason: "waiting_for_received_character",
            rewind: prediction_rewind::Rewind::default(),
            server_authority: false,
            input_target: None,
            isr_step: None,
            received_pose_step: None,
            received_reliable_pose: false,
            jump_hold: None,
            last_tick_at: None,
        }
    }
}

impl LocalPrediction {
    /// A repeated server pose is still a correction. Watch committed receipts
    /// for this root without expanding shared payloads or treating unrelated
    /// world updates as corrections to our local prediction.
    pub fn observe_replication(&mut self, record: &SessionRecord) {
        self.character_children.observe(record.world_sequence, record.world_delta.lifecycle_actions());
        let Some(simulator) = self.simulator.as_ref() else {
            return;
        };
        let root_key = StackInstanceKey::new(simulator.binding().root_part_id);
        let root_key = root_key.as_str();
        let Some(actions) = record.world_delta.lifecycle_actions() else {
            return;
        };
        let fresh = |action: &serde_json::Value| action["sequence"].as_u64()
            .unwrap_or(record.world_sequence)>self.observed_world_revision;
        if actions.iter().any(|action| fresh(action) && action["id"].as_str()==self.humanoid.as_deref()
            && action["fields"].get("HumanoidStateType").is_some()) {
            self.received_state_dirty=true;
        }
        let mut changed = false;
        let mut reliable_cframe = false;
        for action in actions {
            if !fresh(action) || action["id"].as_str() != Some(root_key) {
                continue;
            }
            match action["kind"].as_str() {
                Some("create") => {
                    changed = true;
                    if record.packet_kind != 161 {
                        reliable_cframe = true;
                    }
                }
                Some("remove") => {
                    changed = true;
                }
                Some("set") => {
                    let has_cframe = action["fields"].get("CFrame").is_some();
                    let has_pv = action["fields"].get("ReplicationPV").is_some();
                    if has_cframe || has_pv {
                        changed = true;
                        if record.packet_kind != 161 && has_cframe {
                            reliable_cframe = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if actions.iter().any(|action| fresh(action) && action["id"].as_str()==Some(root_key)
            && action["fields"].get("AssemblyLinearVelocity").is_some()) {
            self.received_velocity_revision=self.received_velocity_revision.max(record.world_sequence);
        }
        self.observed_world_revision=self.observed_world_revision.max(record.world_sequence);
        if changed {
            self.received_pose_revision = self.received_pose_revision.max(record.world_sequence);
            if reliable_cframe {
                self.received_reliable_pose = true;
                self.received_reliable_pose_revision =
                    self.received_reliable_pose_revision.max(record.world_sequence);
            }
            // ISR poses carry the server step they are for; a pose from
            // ordinary replication (spawn, teleport) has none.
            self.received_pose_step = Some(if record.packet_kind == 161 { self.isr_step } else { None });
        }
    }

    pub fn advance(
        &mut self,
        view: &WorldView,
        class_parents: &HashMap<String, String>,
        player_id: &str,
        user_id: u64,
        client_scope: u64,
        streaming_region_confirmed: bool,
        intents: &[serde_json::Value],
        now_monotonic: f64,
    ) -> Result<Option<PredictionFrame>, LivePhysicsError> {
        if intents.len() > crate::movement_queue::BATCH_LIMIT {
            return Err(LivePhysicsError::InvalidIntent);
        }
        // Consume ordering even before a character exists; only global settings
        // survive that interval, never delayed motion for an unowned character.
        let mut cursor = self.cursor;
        for intent in intents {
            cursor = intent["sequence"].as_u64().filter(|sequence| *sequence > cursor)
                .ok_or(LivePhysicsError::InvalidIntent)?;
        }
        self.cursor = cursor;
        let can_cache = view.overlay_len() == 0;
        let player_shared_id = can_cache
            .then(|| view.read_only_node(player_id).map(|n| n.shared_id()))
            .flatten();
        let parents_hash = if player_shared_id.is_some() {
            hash_class_parents(class_parents)
        } else {
            0
        };
        let world_node_count = view.node_count();
        let world_cache_hit = player_shared_id.as_ref().is_some_and(|shared| {
            self.cached_world.as_ref().is_some_and(|cached| {
                cached.world_generation == client_scope
                    && cached.world_sequence == view.sequence()
                    && cached.world_node_count == world_node_count
                    && cached.class_parents_hash == parents_hash
                    && cached.user_id == user_id
                    && cached.player_id.as_ref() == player_id
                    && cached.received_pose_revision == self.received_pose_revision
                    && cached.terrain_voxels_received == self.terrain_voxels_received
                    && !self.received_reliable_pose
                    && Arc::ptr_eq(&cached.player_shared_id, shared)
            })
        });
        if !world_cache_hit {
            let character = received_reference(view.get_property(player_id, "Character"));
            let humanoid = self
                .humanoid
                .as_deref()
                .filter(|id| {
                    view.class_name(id) == Some("Humanoid")
                        && character
                            .as_deref()
                            .is_some_and(|character| view.parent(id) == Some(character))
                })
                .map(str::to_owned)
                .or_else(|| received_humanoid_id(view, player_id));
            if let Some(shared) = player_shared_id.clone() {
                self.cached_world = Some(CachedWorldState {
                    world_generation: client_scope,
                    world_sequence: view.sequence(),
                    world_node_count,
                    class_parents_hash: parents_hash,
                    user_id,
                    player_id: player_id.into(),
                    player_shared_id: shared,
                    character_id: character.map(String::into_boxed_str),
                    humanoid_id: humanoid.map(String::into_boxed_str),
                    received_pose_revision: self.received_pose_revision,
                    terrain_voxels_received: self.terrain_voxels_received,
                    colliders_throttled: false,
                    snapshot_computed: false,
                    snapshot: None,
                });
            } else {
                self.cached_world = None;
            }
        }
        let (character, humanoid) = if let Some(cached) = self.cached_world.as_ref() {
            (
                cached.character_id.as_deref().map(str::to_owned),
                cached.humanoid_id.as_deref().map(str::to_owned),
            )
        } else {
            let character = received_reference(view.get_property(player_id, "Character"));
            let humanoid = self
                .humanoid
                .as_deref()
                .filter(|id| {
                    view.class_name(id) == Some("Humanoid")
                        && character
                            .as_deref()
                            .is_some_and(|character| view.parent(id) == Some(character))
                })
                .map(str::to_owned)
                .or_else(|| received_humanoid_id(view, player_id));
            (character, humanoid)
        };
        let Some(humanoid) = humanoid else {
            self.move_to_result = None;
            self.simulator = None;
            self.frame = None;
            self.last_received_pose = None;
            self.last_received_velocity = None;
            self.received_pose_revision = 0;
            self.received_reliable_pose_revision = 0;
            if let Some(cached) = self.cached_world.as_mut() {
                cached.received_pose_revision = 0;
            }
            self.received_velocity_revision = 0;
            self.received_reliable_pose = false;
            self.intent = MovementIntent { direction: [0.; 3] };
            self.move_to = None;
            self.received_state_dirty = true;
            self.humanoid = None;
            self.last_reason = "waiting_for_received_character";
            self.accept_gravity_without_body(view, intents, client_scope)?;
            return Ok(None);
        };
        if self.simulator.as_ref().is_some_and(|s| {
            let expected = StackInstanceKey::new(s.binding().character_id);
            character.as_deref() != Some(expected.as_str())
        }) {
            self.intent = MovementIntent { direction: [0.; 3] };
            self.move_to = None;
            self.move_to_result = None;
        }
        if self.humanoid.as_deref() != Some(humanoid.as_str()) {
            self.move_to_result = None;
            self.facing = prediction_facing::Facing::default();
            self.walk_speed_override = None;
            self.last_received_walk_speed = None;
            self.humanoid = Some(humanoid.clone());
        }
        self.observed_world_revision = view.sequence();
        let mut pending_pivots = Vec::new();
        let mut controls = Vec::new();
        for intent in intents {
            let sequence = intent["sequence"].as_u64().unwrap();
            let kind = intent.get("kind").and_then(serde_json::Value::as_str);
            // Isolated received parts have their own authority-checked sender.
            if matches!(kind,Some("OwnedPartCFrame"|"OwnedPartStop")) { continue; }
            if kind == Some("Gravity") {
                controls.push(intent);
                continue;
            }
            if kind == Some("Facing") {
                if intent["instance_id"].as_str() != Some(humanoid.as_str())
                    || intent["player_id"].as_str() != Some(player_id)
                    || intent["character_id"].as_str() != character.as_deref() {
                    self.rejected_intents += 1;
                    continue;
                }
                self.facing = prediction_facing::Facing::parse(&intent["facing"])?;
                continue;
            }
            if kind == Some("CancelMoveTo") {
                if intent["instance_id"].as_str() != Some(humanoid.as_str())
                    || intent["player_id"].as_str() != Some(player_id)
                    || intent["character_id"].as_str() != character.as_deref()
                    || !matches!(intent["property"].as_str(), Some("WalkToPoint" | "WalkToPart")) {
                    self.rejected_intents += 1;
                    continue;
                }
                if self.move_to.take().is_some() {
                    self.intent = MovementIntent { direction: [0.; 3] };
                }
                continue;
            }
            if kind == Some("MoveToTarget") {
                if let Some(target) = self.move_to.as_mut().filter(|target|
                    intent["instance_id"].as_str()==Some(humanoid.as_str())
                    && intent["request_sequence"].as_u64()==Some(target.sequence)
                    && intent["part_id"].as_str()==target.part.as_deref()) {
                    target.local = prediction_move_target::TargetPose::parse(intent, view)?;
                }
                continue;
            }
            if kind == Some("PivotTo") {
                if intent["instance_id"].as_str()!=character.as_deref()
                    || intent["player_id"].as_str()!=Some(player_id)
                { self.rejected_intents+=1; continue; }
                let frame=&intent["cframe"]["$cframe"];
                let position=received_vector_ref(frame.get("position")).ok_or(LivePhysicsError::InvalidIntent)?;
                let rotation=frame["rotation"].as_array().filter(|v|v.len()==9).ok_or(LivePhysicsError::InvalidIntent)?;
                let mut matrix=[0.;9];
                for (to,from) in matrix.iter_mut().zip(rotation) { *to=from.as_f64().ok_or(LivePhysicsError::InvalidIntent)?; }
                if !crate::physics_sender::validate_rotation(matrix) || position.iter().any(|v|v.abs()>=1e9) {
                    return Err(LivePhysicsError::InvalidIntent);
                }
                let observed = match intent.get("received_sequence") {
                    None => None,
                    Some(value) => Some(value.as_u64().ok_or(LivePhysicsError::InvalidIntent)?),
                };
                let root=intent["root_id"].as_str().ok_or(LivePhysicsError::InvalidIntent)?.to_owned();
                pending_pivots.push((root,position,matrix,sequence,observed));
                continue;
            }
            if kind == Some("AssemblyLinearVelocity") {
                let valid = intent["player_id"].as_str()==Some(player_id)
                    && intent["character_id"].as_str()==character.as_deref()
                    && intent["instance_id"]==intent["root_id"];
                if !valid { self.rejected_intents+=1; continue; }
                let velocity=received_vector_ref(intent.get("vector")).ok_or(LivePhysicsError::InvalidIntent)?;
                if velocity.iter().any(|v|v.abs()>1e6) { return Err(LivePhysicsError::InvalidIntent); }
                controls.push(intent);
                continue;
            }
            if kind == Some("BodyMoverVelocity") {
                let valid = intent["player_id"].as_str() == Some(player_id)
                    && intent["character_id"].as_str() == character.as_deref()
                    && intent["root_id"].as_str().is_some_and(|id| !id.is_empty());
                if !valid {
                    self.rejected_intents += 1;
                    continue;
                }
                let raw = intent
                    .get("velocity")
                    .or_else(|| intent.get("vector"))
                    .ok_or(LivePhysicsError::InvalidIntent)?;
                if !raw.is_null() {
                    let v = received_vector_ref(Some(raw)).ok_or(LivePhysicsError::InvalidIntent)?;
                    if v.iter().any(|c| c.abs() > 1e6) {
                        return Err(LivePhysicsError::InvalidIntent);
                    }
                }
                controls.push(intent);
                continue;
            }
            if kind == Some("WalkSpeed") {
                let valid = intent["instance_id"].as_str() == Some(humanoid.as_str())
                    && intent["player_id"].as_str() == Some(player_id)
                    && intent["character_id"].as_str() == character.as_deref();
                if !valid { self.rejected_intents += 1; continue; }
                intent["value"].as_f64().filter(|v| v.is_finite() && (0.0..=MAX_WALK_SPEED).contains(v))
                    .ok_or(LivePhysicsError::InvalidIntent)?;
                intent["received_sequence"].as_u64().ok_or(LivePhysicsError::InvalidIntent)?;
                controls.push(intent);
                continue;
            }
            if kind != Some("Move") && kind != Some("Jump") && kind != Some("MoveTo")
                && kind != Some("ChangeState") && kind != Some("SetStateEnabled") {
                continue;
            }
            let receiver = intent
                .get("instance_id")
                .and_then(serde_json::Value::as_str)
                .ok_or(LivePhysicsError::InvalidIntent)?;
            if receiver != humanoid && receiver != player_id {
                self.rejected_intents = self.rejected_intents.saturating_add(1);
                continue;
            }
            if matches!(kind,Some("Jump" | "ChangeState" | "SetStateEnabled")) {
                if receiver != humanoid { self.rejected_intents+=1; continue; }
                controls.push(intent);
                continue;
            }
            if kind == Some("MoveTo") {
                let part = match intent.get("part_id") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(value) => Some(value.as_str().filter(|id| !id.is_empty() && id.len() <= 1024)
                        .ok_or(LivePhysicsError::InvalidIntent)?.to_owned()),
                };
                self.move_to = Some(MoveToState {
                    target: received_vector_ref(intent.get("vector"))
                        .ok_or(LivePhysicsError::InvalidIntent)?,
                    part,
                    local: None,
                    started_at: now_monotonic,
                    sequence,
                });
                self.intent = MovementIntent {
                    direction: [0.0; 3],
                };
                continue;
            }
            // The VM attaches the Humanoid's facing settings to each Move, so the
            // per-frame ControlModule Move keeps shift lock and AutoRotate current.
            if let Some(facing) = intent.get("facing") {
                if facing["humanoid_id"].as_str() == Some(humanoid.as_str()) {
                    self.facing = prediction_facing::Facing::parse(facing)?;
                }
            }
            let relative_to_camera = intent
                .get("relative_to_camera")
                .and_then(serde_json::Value::as_bool)
                .ok_or(LivePhysicsError::InvalidIntent)?;
            let direction = received_vector_ref(intent.get("vector"))
                .ok_or(LivePhysicsError::InvalidIntent)?;
            // The default ControlModule calls Move(zero) every frame while
            // there is no input. As in Roblox, only real movement input
            // cancels a MoveTo; a zero Move leaves it walking.
            if self.move_to.is_some() && direction.iter().all(|v| *v == 0.0) {
                continue;
            }
            self.move_to = None;
            let direction = if relative_to_camera {
                camera_relative_direction(direction, intent.get("camera"))
                    .ok_or(LivePhysicsError::InvalidIntent)?
            } else {
                direction
            };
            self.camera_relative_intents = self
                .camera_relative_intents
                .saturating_add(u64::from(relative_to_camera));
            self.intent = MovementIntent { direction };
        }
        let char_children = character
            .as_deref()
            .and_then(|id| self.character_children.get(view, id));
        let collider_throttle_expired = self.cached_colliders.as_ref().is_none_or(|entry| {
            let age = now_monotonic - entry.built_at;
            !((0.0..COLLIDER_REUSE_SECONDS).contains(&age)
                && (entry.world_node_count == world_node_count
                    || (0.0..COLLIDER_REBUILD_MIN_SECONDS).contains(&age)))
        });
        let cached_ready = self.cached_world.as_ref().is_some_and(|cached| {
            cached.snapshot_computed && (!cached.colliders_throttled || !collider_throttle_expired)
        });
        let resolved = if cached_ready {
            self.cached_world
                .as_ref()
                .and_then(|cached| cached.snapshot.clone())
        } else {
            let cached_colliders = &mut self.cached_colliders;
            let collider_builds = &mut self.collider_builds;
            let terrain_voxels_received = self.terrain_voxels_received;
            let terrain_floor = &mut self.terrain_floor;
            let collider_memo = &mut self.collider_memo;
            let last_received_pose = self.last_received_pose;
            let received_pose_revision = self.received_pose_revision;
            let mut colliders_throttled = false;
            let computed = resolve_snapshot_parts(
                view,
                class_parents,
                player_id,
                user_id,
                client_scope,
                streaming_region_confirmed,
                Some(&humanoid),
                char_children,
                |char_str, root_str, received_center, received_rotation, is_server_authority| {
                    let char_key = received_instance_key(char_str).unwrap_or(u64::MAX);
                    let root_key = received_instance_key(root_str).unwrap_or(u64::MAX);
                    let terrain_floor_stale = terrain_voxels_received
                        && terrain_floor.as_ref().is_none_or(
                            |(owner_char, owner_root, _, origin_center)| {
                                owner_char != char_str
                                    || owner_root != root_str
                                    || (last_received_pose.is_none()
                                        && *origin_center != received_center)
                            },
                        );
                    let pose_changed = terrain_floor_stale
                        || match last_received_pose {
                            None => cached_colliders.as_ref().is_none_or(|entry| {
                                entry.character_id != char_key
                                    || entry.root_part_id != root_key
                                    || entry.received_center != received_center
                            }),
                            Some((prev_center, prev_rot, prev_rev)) => {
                                !is_server_authority
                                    && (prev_center, prev_rot, prev_rev)
                                        != (received_center, received_rotation, received_pose_revision)
                            }
                        };
                    if !pose_changed {
                        if let Some(shared) = player_shared_id.as_ref() {
                            if let Some(entry) = cached_colliders.as_ref().filter(|entry| {
                                let age = now_monotonic - entry.built_at;
                                entry.world_generation == client_scope
                                    && (entry.world_sequence == view.sequence()
                                        || ((0.0..COLLIDER_REUSE_SECONDS).contains(&age)
                                            && (entry.world_node_count == world_node_count
                                                || (0.0..COLLIDER_REBUILD_MIN_SECONDS).contains(&age))))
                                    && entry.class_parents_hash == parents_hash
                                    && entry.character_id == char_key
                                    && entry.root_part_id == root_key
                                    && Arc::ptr_eq(&entry.player_shared_id, shared)
                            }) {
                                if entry.world_sequence != view.sequence() {
                                    colliders_throttled = true;
                                }
                                return (Arc::clone(&entry.surfaces), entry.server_owner_id);
                            }
                        }
                    }
                    let terrain_top = terrain_voxels_received
                        .then(|| {
                            if !pose_changed {
                                if let Some((owner_char, owner_root, top, _)) =
                                    terrain_floor.as_ref()
                                {
                                    if owner_char == char_str && owner_root == root_str {
                                        return Some(*top);
                                    }
                                }
                            }
                            let top = (received_center[1] - 3.5).min(256.);
                            *terrain_floor = Some((
                                char_str.to_owned(),
                                root_str.to_owned(),
                                top,
                                received_center,
                            ));
                            Some(top)
                        })
                        .flatten();
                    let (vec_surfaces, server_owner_id) = received_surfaces_memo(
                        view,
                        class_parents,
                        Some(char_str),
                        Some(root_str),
                        terrain_top,
                        collider_memo,
                    );
                    *collider_builds = collider_builds.saturating_add(1);
                    let surfaces = Arc::new(CollisionWorld::new(vec_surfaces));
                    if let Some(shared) = player_shared_id.clone() {
                        *cached_colliders = Some(CachedColliderSet {
                            world_generation: client_scope,
                            world_sequence: view.sequence(),
                            world_node_count,
                            class_parents_hash: parents_hash,
                            character_id: char_key,
                            root_part_id: root_key,
                            received_center,
                            player_shared_id: shared,
                            surfaces: Arc::clone(&surfaces),
                            server_owner_id,
                            built_at: now_monotonic,
                        });
                    } else {
                        *cached_colliders = None;
                    }
                    (surfaces, server_owner_id)
                },
            );
            if let Some(cached) = self.cached_world.as_mut() {
                cached.colliders_throttled = colliders_throttled;
                cached.snapshot_computed = true;
                cached.snapshot = computed.clone();
            }
            computed
        };
        let Some(mut snapshot) = resolved else {
            self.simulator = None;
            self.frame = None;
            self.last_received_pose = None;
            self.last_received_velocity = None;
            self.received_pose_revision = 0;
            self.received_reliable_pose_revision = 0;
            if let Some(cached) = self.cached_world.as_mut() {
                cached.received_pose_revision = 0;
            }
            self.received_velocity_revision = 0;
            self.received_reliable_pose = false;
            self.intent = MovementIntent { direction: [0.; 3] };
            self.move_to = None;
            self.received_state_dirty = true;
            self.last_reason = "waiting_for_received_physics_properties";
            self.accept_gravity_without_body(view, intents, client_scope)?;
            return Ok(None);
        };
        snapshot.evidence.streaming_region_confirmed = streaming_region_confirmed;
        if !Arc::ptr_eq(&self.geometry, &snapshot.surfaces) {
            self.geometry = Arc::clone(&snapshot.surfaces);
        }
        if !snapshot.evidence.eligible() {
            let had_pose = self.last_received_pose.take().is_some();
            self.simulator = None;
            self.frame = None;
            self.last_received_velocity = None;
            self.received_pose_revision = 0;
            self.received_reliable_pose_revision = 0;
            if let Some(cached) = self.cached_world.as_mut() {
                cached.received_pose_revision = 0;
                if had_pose {
                    cached.snapshot_computed = false;
                    cached.snapshot = None;
                }
            }
            self.received_velocity_revision = 0;
            self.received_reliable_pose = false;
            self.intent = MovementIntent { direction: [0.; 3] };
            self.move_to = None;
            self.received_state_dirty = true;
            self.last_reason = if snapshot.evidence.anchored.is_none() {
                "anchored_unknown"
            } else if snapshot.evidence.anchored.is_some_and(|v| v.value) {
                "anchored"
            } else if !snapshot
                .evidence
                .ownership_granted
                .is_some_and(|flag| flag.value)
            {
                "not_owned_by_this_session"
            } else if !snapshot.evidence.assembly_root_confirmed {
                "assembly_root_unknown"
            } else if !streaming_region_confirmed {
                "waiting_for_streaming_region"
            } else {
                "received_authority_incomplete"
            };
            self.accept_gravity_without_body(view, intents, client_scope)?;
            return Ok(None);
        }
        let root_key = snapshot.root_id.as_str();
        let workspace = snapshot.workspace_id.as_str();
        let local_gravity = self.gravity_setting.effective(view, workspace, client_scope);
        let received_rotation = snapshot.received_rotation;
        let mut received_pose = (snapshot.received_center, received_rotation, self.received_pose_revision);
        let mut received_velocity = (snapshot.body.velocity, self.received_velocity_revision);
        let walk_speed_revision = snapshot.walk_speed_revision;
        let received_walk_speed = (snapshot.walk_speed, walk_speed_revision);
        if self.last_received_walk_speed != Some(received_walk_speed)
            || self.simulator.as_ref().is_none_or(|s| s.binding() != snapshot.evidence.binding)
        {
            self.walk_speed_override = None;
        }
        self.last_received_walk_speed = Some(received_walk_speed);
        let reset_rotation = self.last_received_pose != Some(received_pose)
            || self.simulator.as_ref().is_none_or(|s| s.binding() != snapshot.evidence.binding);
        let server_authority = snapshot.evidence.server_authority();
        if server_authority != self.server_authority {
            self.rewind.reset();
            self.server_authority = server_authority;
        }
        // Server authority: a received pose is the server's state at its
        // step, reconciled by `rewind` instead of replacing the prediction.
        let received_reliable_pose = std::mem::take(&mut self.received_reliable_pose);
        let mut server_pose = None;
        let mut reliable_server_pose = false;
        let mut created_simulator = false;
        match self.simulator.as_mut() {
            Some(simulator) if server_authority && simulator.binding() == snapshot.evidence.binding => {
                if self.last_received_pose != Some(received_pose)
                    && snapshot.revision > simulator.received_revision()
                {
                    let isr_step = self.received_pose_step.take().flatten();
                    let reliable_cframe = (received_reliable_pose
                        && !snapshot.cframe_won
                        && self.rewind.accepts_replication_pose())
                    .then(|| {
                        view.read_only_node(root_key).and_then(|node| {
                            read_node_cframe(&node).map(|(center, rotation)| {
                                (
                                    center,
                                    rotation,
                                    read_node_assembly_linear_velocity(&node).unwrap_or([0.0; 3]),
                                )
                            })
                        })
                    })
                    .flatten();
                    let (pose, reliable) = if received_reliable_pose && snapshot.cframe_won {
                        (
                            prediction_rewind::ServerPose {
                                step: None,
                                center: snapshot.received_center,
                                velocity: snapshot.body.velocity,
                                rotation: received_rotation,
                            },
                            true,
                        )
                    } else if let Some((center, rotation, velocity)) = reliable_cframe {
                        (
                            prediction_rewind::ServerPose {
                                step: None,
                                center,
                                velocity,
                                rotation,
                            },
                            true,
                        )
                    } else {
                        (
                            prediction_rewind::ServerPose {
                                step: isr_step,
                                center: snapshot.received_center,
                                velocity: snapshot.body.velocity,
                                rotation: received_rotation,
                            },
                            false,
                        )
                    };
                    server_pose = Some(pose);
                    reliable_server_pose = reliable;
                    simulator.received_revision = snapshot.revision;
                }
                simulator.gravity = snapshot.gravity;
                simulator.stepper.gravity = snapshot.gravity;
                simulator.walk_speed = snapshot.walk_speed;
                simulator.set_surfaces(Arc::clone(&snapshot.surfaces));
                simulator.state.half_size = snapshot.body.half_size;
            }
            Some(simulator) if simulator.binding() == snapshot.evidence.binding => {
                if self.last_received_pose != Some(received_pose)
                    && snapshot.revision > simulator.received_revision()
                {
                    simulator.reconcile_received_arc(
                        snapshot.evidence,
                        snapshot.revision,
                        now_monotonic,
                        snapshot.body,
                        snapshot.gravity,
                        snapshot.walk_speed,
                        Arc::clone(&snapshot.surfaces),
                    )?;
                } else {
                    // An unrelated world update is not a correction to this root.
                    simulator.gravity = snapshot.gravity;
                    simulator.stepper.gravity = snapshot.gravity;
                    simulator.walk_speed = snapshot.walk_speed;
                    simulator.set_surfaces(Arc::clone(&snapshot.surfaces));
                    simulator.state.half_size = snapshot.body.half_size;
                    if self.last_received_velocity != Some(received_velocity) {
                        // A velocity-only receipt must not teleport the body to
                        // the last separately received position.
                        simulator.state.velocity = snapshot.body.velocity;
                        simulator.velocity_pending = true;
                        if simulator.state.velocity[1] > 0. {
                            simulator.state.grounded = false;
                        }
                    }
                }
            }
            _ => {
                self.simulator = Some(LivePhysicsSimulator::from_received_arc(
                    snapshot.evidence,
                    snapshot.revision,
                    now_monotonic,
                    snapshot.body,
                    snapshot.gravity,
                    snapshot.walk_speed,
                    Arc::clone(&snapshot.surfaces),
                )?);
                self.received_state_dirty = true;
                self.received_pose_revision = 0;
                self.received_reliable_pose_revision = 0;
                if let Some(cached) = self.cached_world.as_mut() {
                    cached.received_pose_revision = 0;
                }
                self.received_velocity_revision = 0;
                received_pose.2 = 0;
                received_velocity.1 = 0;
                self.rewind.reset();
                self.received_pose_step = None;
                created_simulator = true;
                if server_authority {
                    server_pose = Some(prediction_rewind::ServerPose {
                        step: None,
                        center: snapshot.received_center,
                        velocity: snapshot.body.velocity,
                        rotation: received_rotation,
                    });
                    reliable_server_pose = true;
                }
            }
        }
        self.last_received_pose = Some(received_pose);
        self.last_received_velocity = Some(received_velocity);
        let simulator = self.simulator.as_mut().unwrap();
        simulator.set_humanoid_shape(snapshot.leg_height, snapshot.max_slope_angle);
        if let Some(speed) = self.walk_speed_override { simulator.walk_speed = speed; }
        if let Some(gravity) = local_gravity {
            simulator.gravity = gravity;
            simulator.stepper.gravity = gravity;
        }
        if reset_rotation && !server_authority { if let Some(rotation)=received_rotation { simulator.rotation=rotation; } }
        let effective_pose_revision = if server_authority {
            snapshot
                .pose_revision
                .max(self.received_reliable_pose_revision)
        } else {
            snapshot
                .pose_revision
                .max(self.received_pose_revision)
        };
        let mut pivoted = false;
        let mut chosen_pivot = None;
        for (root, position, rotation, sequence, observed) in pending_pivots {
            let stale = observed
                .is_some_and(|seq| seq < effective_pose_revision || seq > view.sequence());
            if root == root_key && !stale {
                chosen_pivot = Some((position, rotation, sequence));
            } else {
                self.rejected_intents += 1;
            }
        }
        if let Some((position, rotation, sequence)) = chosen_pivot {
            simulator.apply_pivot(position, rotation, now_monotonic)?;
            self.accepted_pivots += 1;
            pivoted = true;
            // A later MoveTo in the same batch belongs to the new pose.
            if self.move_to.as_ref().is_some_and(|target| target.sequence < sequence) {
                self.move_to = None;
                self.intent = MovementIntent { direction: [0.; 3] };
            }
        }
        if self.received_state_dirty {
            let value = view.get_property(&humanoid, "HumanoidStateType");
            let state = value
                .as_ref()
                .and_then(|v| v.as_i64().or_else(|| v["$enum"]["value"].as_i64()));
            if let Some(code) = state.and_then(|s| u64::try_from(s).ok()) {
                simulator.apply_humanoid_state(code);
            } else {
                simulator.free_motion = false;
                simulator.flying = false;
                simulator.active_state = None;
            }
            self.received_state_dirty = false;
        }
        for control in controls {
            match control["kind"].as_str() {
                Some("Gravity") => {
                    match self.gravity_setting.apply(view, control, client_scope, Some(workspace))? {
                        Some(gravity) => {
                            simulator.gravity = gravity;
                            simulator.stepper.gravity = gravity;
                        }
                        None => self.rejected_intents += 1,
                    }
                }
                Some("WalkSpeed") => {
                    let observed = control["received_sequence"].as_u64().unwrap();
                    if observed < walk_speed_revision || observed > view.sequence() {
                        self.rejected_intents += 1;
                        continue;
                    }
                    let speed = control["value"].as_f64().unwrap();
                    simulator.walk_speed = speed;
                    self.walk_speed_override = Some(speed);
                    self.accepted_walk_speed_writes += 1;
                }
                Some("AssemblyLinearVelocity") => {
                    if control["root_id"].as_str()!=Some(root_key) { self.rejected_intents+=1;continue; }
                    simulator.state.velocity=received_vector_ref(control.get("vector")).ok_or(LivePhysicsError::InvalidIntent)?;
                    simulator.velocity_pending=true;
                    if simulator.state.velocity[1]>0. {simulator.state.grounded=false;}
                    self.accepted_velocities+=1;
                }
                Some("BodyMoverVelocity") => {
                    if control["root_id"].as_str() != Some(root_key) {
                        self.rejected_intents += 1;
                        continue;
                    }
                    let raw = control
                        .get("velocity")
                        .or_else(|| control.get("vector"))
                        .ok_or(LivePhysicsError::InvalidIntent)?;
                    if raw.is_null() {
                        let had_mover = simulator.mover_velocity.is_some();
                        simulator.set_mover_velocity(None)?;
                        if had_mover && !simulator.free_motion && !simulator.velocity_pending {
                            let h = crate::movement_math::horizontal_input(self.intent.direction);
                            simulator.state.velocity[0] = h[0] * simulator.walk_speed;
                            simulator.state.velocity[2] = h[2] * simulator.walk_speed;
                            if simulator.state.velocity[1] > 0.0 {
                                simulator.state.velocity[1] = 0.0;
                            }
                        }
                    } else {
                        let v =
                            received_vector_ref(Some(raw)).ok_or(LivePhysicsError::InvalidIntent)?;
                        simulator.set_mover_velocity(Some(v))?;
                    }
                    self.accepted_velocities += 1;
                }
                Some("ChangeState" | "SetStateEnabled") => {
                    let state = control["state_value"]
                        .as_u64()
                        .filter(|v| *v <= 18)
                        .ok_or(LivePhysicsError::InvalidIntent)?;
                    let name = humanoid_state_name(state).ok_or(LivePhysicsError::InvalidIntent)?;
                    if control["state"].as_str() != Some(name) {
                        return Err(LivePhysicsError::InvalidIntent);
                    }
                    let mask = 1u32 << state;
                    if control["kind"] == "SetStateEnabled" {
                        let enabled = control["enabled"]
                            .as_bool()
                            .ok_or(LivePhysicsError::InvalidIntent)?;
                        if enabled {
                            simulator.state_enabled |= mask;
                        } else {
                            simulator.state_enabled &= !mask;
                        }
                    } else if simulator.state_enabled & mask != 0 {
                        simulator.apply_humanoid_state(state);
                        if state == 3
                            && simulator.mover_velocity.is_none()
                            && simulator.state.velocity[1] <= 0.0
                        {
                            let _ = simulator.apply_jump(50.0);
                        }
                        self.accepted_state_changes += 1;
                    } else {
                        self.rejected_intents += 1;
                    }
                }
                Some("Jump") => {
                    let empty=serde_json::json!({});
                    let settings=control.get("jump_settings").unwrap_or(&empty);
                    let accepted=match jump_speed(settings,simulator.gravity) {
                        // Server authority: the jump is part of this tick's
                        // input and happens at its step (`rewind`).
                        Some(speed) if speed>0. && !simulator.free_motion && server_authority => {
                            self.jump_hold=Some((speed, JUMP_HOLD_TICKS)); true
                        }
                        Some(speed) if speed>0. && !simulator.free_motion => simulator.apply_jump(speed)?,
                        _=>false,
                    };
                    if accepted {self.accepted_jumps+=1;} else {
                        self.rejected_jumps+=1;
                    }
                }
                _=>unreachable!(),
            }
        }
        simulator.facing = self.facing;
        if let Some(target) = self.move_to.as_ref() {
            let sequence = target.sequence;
            if now_monotonic - target.started_at >= 8.0 {
                self.move_to = None;
                self.intent = MovementIntent {
                    direction: [0.0; 3],
                };
                self.expired_move_to = self.expired_move_to.saturating_add(1);
                self.move_to_result = Some((sequence, false));
            } else if let Some(goal) = target.resolve(view, class_parents, workspace) {
                let position = simulator.position();
                let direction = [
                    goal[0] - position[0],
                    0.0,
                    goal[2] - position[2],
                ];
                if direction[0].hypot(direction[2]) <= 1.0 {
                    self.move_to = None;
                    self.intent = MovementIntent {
                        direction: [0.0; 3],
                    };
                    self.completed_move_to = self.completed_move_to.saturating_add(1);
                    self.move_to_result = Some((sequence, true));
                } else {
                    self.intent = MovementIntent { direction };
                }
            } else {
                // A streamed-out target has no observed goal. Stop steering until
                // its pose returns or the original MoveTo deadline expires.
                self.intent = MovementIntent { direction: [0.; 3] };
            }
        }
        let mut frame = if server_authority {
            let tick_seconds = self.last_tick_at.map_or(0.0, |last| now_monotonic - last);
            self.last_tick_at = Some(now_monotonic);
            let jump = self.jump_hold.map(|(speed, _)| speed);
            let mut on_teleport = |confirmed_center: [f64; 3], sim: &mut LivePhysicsSimulator| {
                let terrain_top = self.terrain_voxels_received.then(|| {
                    let top = (confirmed_center[1] - 3.5).min(256.);
                    if let Some(character_id) = character.as_deref() {
                        self.terrain_floor = Some((
                            character_id.to_owned(),
                            snapshot.root_id.clone(),
                            top,
                            confirmed_center,
                        ));
                    }
                    top
                });
                let (vec_surfaces, server_owner_id) = received_surfaces_memo(
                    view,
                    class_parents,
                    character.as_deref(),
                    Some(snapshot.root_id.as_str()),
                    terrain_top,
                    &mut self.collider_memo,
                );
                self.collider_builds = self.collider_builds.saturating_add(1);
                let surfaces = Arc::new(CollisionWorld::new(vec_surfaces));
                if let Some(shared) = player_shared_id.clone() {
                    let char_key = character
                        .as_deref()
                        .and_then(received_instance_key)
                        .unwrap_or(u64::MAX);
                    let root_key_id =
                        received_instance_key(snapshot.root_id.as_str()).unwrap_or(u64::MAX);
                    self.cached_colliders = Some(CachedColliderSet {
                        world_generation: client_scope,
                        world_sequence: view.sequence(),
                        world_node_count,
                        class_parents_hash: parents_hash,
                        character_id: char_key,
                        root_part_id: root_key_id,
                        received_center: confirmed_center,
                        player_shared_id: shared,
                        surfaces: Arc::clone(&surfaces),
                        server_owner_id,
                        built_at: now_monotonic,
                    });
                } else {
                    self.cached_colliders = None;
                }
                self.geometry = Arc::clone(&surfaces);
                self.cached_world = None;
                sim.set_surfaces(surfaces);
            };
            match self.input_target {
                Some((target, tick)) => {
                    self.rewind.record_input(tick, target, prediction_rewind::StepInput {
                        direction: self.intent.direction,
                        jump,
                    });
                    let steps = self.rewind.advance_with_context(
                        simulator,
                        target,
                        server_pose,
                        tick_seconds,
                        created_simulator,
                        reliable_server_pose,
                        &mut on_teleport,
                    )?;
                    self.jump_hold = match self.jump_hold {
                        _ if self.rewind.jumped => None,
                        Some((speed, ticks)) if ticks > 1 => Some((speed, ticks - 1)),
                        _ => None,
                    };
                    let mut frame = simulator.current_frame();
                    let offset = self.rewind.visual_offset();
                    for (axis, value) in frame.position.iter_mut().enumerate() {
                        *value += offset[axis];
                    }
                    frame.fixed_steps = steps;
                    frame.simulated_seconds = steps as f64 * simulator.stepper.step_seconds;
                    frame
                }
                None => {
                    // No server step yet (no input is sent before one): show
                    // the server's pose, refreshing terrain/colliders if a
                    // reliable teleport or jump arrives during early startup.
                    if let Some(pose) = server_pose {
                        if pose.is_valid() {
                            let before = simulator.state.center;
                            let dx = before[0] - pose.center[0];
                            let dy = before[1] - pose.center[1];
                            let dz = before[2] - pose.center[2];
                            let jumped = (dx * dx + dy * dy + dz * dz).sqrt()
                                > prediction_rewind::SUSPECT_DISTANCE;
                            simulator.state.center = pose.center;
                            simulator.state.velocity = pose.velocity;
                            if let Some(rotation) = pose.rotation {
                                simulator.rotation = rotation;
                            }
                            if !created_simulator && (reliable_server_pose || jumped) {
                                simulator.state.grounded = false;
                                on_teleport(pose.center, simulator);
                            }
                        } else {
                            self.rewind.reject_pose();
                        }
                    }
                    simulator.current_frame()
                }
            }
        } else {
            simulator.advance_with_policy(now_monotonic, self.intent, true)?
        };
        frame.pivoted = pivoted;
        self.fixed_steps = self.fixed_steps.saturating_add(frame.fixed_steps as u64);
        self.simulated_seconds += frame.simulated_seconds;
        self.dropped_seconds += frame.dropped_seconds;
        self.ground_contacts = self
            .ground_contacts
            .saturating_add(frame.ground_contacts as u64);
        self.last_reason = "active";
        let mut transitions = simulator.take_state_transitions();
        if server_authority {
            // Reconciles replay steps, and their state changes, again and again:
            // report the presented timeline instead (a jump this tick, a
            // landing, the current state).
            let now = simulator.humanoid_state();
            let mut last = self.state_log.back().map(|(_, state)| *state);
            transitions.clear();
            if self.rewind.jumped && !matches!(last, Some(humanoid_motion::JUMPING | humanoid_motion::FREEFALL)) {
                transitions.push(humanoid_motion::JUMPING);
                last = Some(humanoid_motion::JUMPING);
            }
            if last != Some(now) {
                if now == humanoid_motion::RUNNING
                    && matches!(last, Some(humanoid_motion::FREEFALL | humanoid_motion::JUMPING))
                {
                    transitions.push(humanoid_motion::LANDED);
                }
                transitions.push(now);
            }
        }
        frame.humanoid_state = simulator.humanoid_state();
        frame.passed_state = transitions.iter().rev().copied()
            .find(|state| matches!(*state, humanoid_motion::JUMPING | humanoid_motion::LANDED))
            .filter(|state| *state != frame.humanoid_state);
        for state in transitions {
            self.state_sequence += 1;
            if self.state_log.len() >= STATE_LOG_LEN {
                self.state_log.pop_front();
            }
            self.state_log.push_back((self.state_sequence, state));
        }
        self.frame = Some(frame);
        Ok(self.frame)
    }

    fn accept_gravity_without_body(&mut self, view: &WorldView,
        intents: &[serde_json::Value], scope: u64) -> Result<(), LivePhysicsError> {
        for intent in intents.iter().filter(|intent| intent["kind"] == "Gravity") {
            if self.gravity_setting.apply(view, intent, scope, None)?.is_none() {
                self.rejected_intents += 1;
            }
        }
        Ok(())
    }

    pub fn feedback(&self) -> Option<serde_json::Value> {
        let frame = self.frame?;
        let humanoid = self.humanoid.as_ref()?;
        let root = format!(
            "{}:{}",
            frame.binding.root_part_id >> 32,
            frame.binding.root_part_id as u32
        );
        let code = self.simulator.as_ref().map_or(humanoid_motion::RUNNING, |s| s.humanoid_state());
        let (state_name, state_val) = (
            humanoid_state_name(u64::from(code)).unwrap_or("Running"),
            i32::from(code),
        );
        let mut feedback = serde_json::json!({
            "humanoid_id":humanoid,
            "state":{"name":state_name,"value":state_val},
            "state_transitions":self.state_log.iter().map(|(sequence, state)| serde_json::json!([sequence, state])).collect::<Vec<_>>(),
            "running_speed":frame.velocity[0].hypot(frame.velocity[2]),
            "move_input":crate::movement_math::horizontal_input(self.intent.direction),
            "move_sequence":self.cursor,
            "motion":{"root_id":root,"linear_velocity":frame.velocity},
            "engine_poses":{
                "character_id":format!("{}:{}",frame.binding.character_id >> 32,frame.binding.character_id as u32),
                "root_id":root,"frames":[{"id":root,"cframe":{"$cframe":{
                    "position":frame.position,"rotation":frame.rotation}}}]
            }
        });
        if self.server_authority {
            // Received server poses of this root are older than the
            // prediction: the VM keeps showing the predicted pose.
            feedback["hold_pose"] = serde_json::json!(true);
        }
        if let Some((sequence, reached)) = self.move_to_result {
            feedback["move_to_result"] = serde_json::json!({"sequence":sequence,"reached":reached});
        }
        Some(feedback)
    }

    /// The newest predicted root pose, sent or not.
    pub fn last_frame(&self) -> Option<&PredictionFrame> {
        self.frame.as_ref()
    }

    /// The own character is in a `Workspace.AuthorityMode = Server` place:
    /// its prediction is local only (the server simulates it from input).
    pub fn server_authority(&self) -> bool {
        self.server_authority
    }

    /// The send loop stamped tick `tick`'s input frame for server step `step`.
    pub fn input_stamped(&mut self, tick: u64, step: u32) {
        self.rewind.restamp(tick, step);
    }

    pub fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "server_authority":self.server_authority,
            "rewind":self.rewind.report(),
            "active":self.simulator.is_some(),
            "status":self.last_reason,
            "fixed_steps":self.fixed_steps,
            "simulated_seconds":self.simulated_seconds,
            "dropped_seconds":self.dropped_seconds,
            "ground_contacts":self.ground_contacts,
            "ground_collider_count":self.geometry.len(),
            "character_header_scans":self.character_children.scans(),
            "collision_model":"oriented_primitive_shapes_humanoid_controller",
            "humanoid_state":self.simulator.as_ref().map(|s| s.humanoid_state()),
            "state_transitions":self.state_sequence,
            "server_acceptance_confirmed":false,
            "movement_cursor":self.cursor,
            "rejected_intents":self.rejected_intents,
            "accepted_pivots":self.accepted_pivots,
            "accepted_velocity_writes":self.accepted_velocities,
            "accepted_state_changes":self.accepted_state_changes,
            "accepted_walk_speed_writes":self.accepted_walk_speed_writes,
            "accepted_gravity_writes":self.gravity_setting.accepted,
            "gravity":self.simulator.as_ref().map(|s|s.gravity),
            "walk_speed":self.simulator.as_ref().map(|s|s.walk_speed),
            "physics_state":self.simulator.as_ref().is_some_and(|s|s.free_motion),
            "flying_state":self.simulator.as_ref().is_some_and(|s|s.flying),
            "mover_velocity":self.simulator.as_ref().and_then(|s|s.mover_velocity),
            "camera_relative_intents":self.camera_relative_intents,
            "accepted_jumps":self.accepted_jumps,
            "rejected_jumps":self.rejected_jumps,
            "completed_move_to":self.completed_move_to,
            "expired_move_to":self.expired_move_to,
            "move_to":self.move_to.as_ref().map(|target| serde_json::json!({
                "target":target.target,"part_id":target.part,"sequence":target.sequence,"started_at":target.started_at
            })),
            "frame":self.frame.map(|frame| serde_json::json!({
                "position":frame.position,"rotation":frame.rotation,"velocity":frame.velocity,"grounded":frame.grounded,
                "based_on_received_revision":frame.based_on_received_revision,
                "server_acceptance_confirmed":frame.server_acceptance_confirmed
            }))
        })
    }
}

fn validate_snapshot_parts(
    body: &BodyState,
    received_at_monotonic: f64,
    gravity: f64,
    walk_speed: f64,
    surfaces_len: usize,
) -> Result<(), LivePhysicsError> {
    body.validate().map_err(map_physics_error)?;
    if !received_at_monotonic.is_finite()
        || received_at_monotonic < 0.0
        || !gravity.is_finite()
        || gravity < 0.0
        || !walk_speed.is_finite()
        || !(0.0..=MAX_WALK_SPEED).contains(&walk_speed)
        || surfaces_len > 65_536
    {
        return Err(
            if !walk_speed.is_finite() || !(0.0..=MAX_WALK_SPEED).contains(&walk_speed) {
                LivePhysicsError::InvalidWalkSpeed
            } else {
                LivePhysicsError::InvalidSnapshot
            },
        );
    }
    Ok(())
}

fn map_physics_error(_: PhysicsError) -> LivePhysicsError {
    LivePhysicsError::InvalidPhysics
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memo_never_caches_a_walk_cut_off_by_the_bound() {
        // A character with an 80-deep chain under it, and a sibling model outside it.
        let mut nodes = vec![
            serde_json::json!({"id":"ws","class_name":"Workspace","parent":null,"properties":{}}),
            serde_json::json!({"id":"char","class_name":"Model","parent":"ws","properties":{}}),
            serde_json::json!({"id":"other","class_name":"Model","parent":"ws","properties":{}}),
            serde_json::json!({"id":"o1","class_name":"Part","parent":"other","properties":{}}),
        ];
        for depth in 1..=80 {
            let parent = if depth == 1 { "char".to_owned() } else { format!("d{}", depth - 1) };
            nodes.push(serde_json::json!({"id":format!("d{depth}"),"class_name":"Folder","parent":parent,"properties":{}}));
        }
        let world = rove_client_core::world::WorldStore::from_snapshot(
            &serde_json::json!({"version":1,"sequence":1,"nodes":nodes}),
        )
        .unwrap();
        let view = world.view();
        let ids: Vec<String> = (1..=80).rev().map(|d| format!("d{d}"))
            .chain(["o1", "other", "char", "ws", "missing"].map(String::from)).collect();
        let mut known = HashMap::with_hasher(foldhash::fast::RandomState::default());
        // Deepest first: the cut-off walks must not poison the shallower nodes they pass.
        for id in &ids {
            assert_eq!(
                is_descendant_memo(&view, id, "char", &mut known),
                is_descendant_of(&view, id, "char"),
                "{id}"
            );
        }
        for id in ids.iter().rev() {
            assert_eq!(is_descendant_memo(&view, id, "char", &mut known), is_descendant_of(&view, id, "char"), "{id} again");
        }
    }

    fn received_world(owner: f64) -> rove_client_core::world::WorldStore {
        rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
            "version":1,"sequence":10,"nodes":[
                {"id":"1:1","class_name":"Players","parent":null,"properties":{}},
                {"id":"1:2","class_name":"Player","parent":"1:1","properties":{
                    "UserId":42,"Character":{"$ref":"1:3"}}},
                {"id":"1:3","class_name":"Model","parent":"1:4","properties":{}},
                {"id":"1:4","class_name":"Workspace","parent":null,"properties":{"Gravity":196.2}},
                {"id":"1:5","class_name":"Humanoid","parent":"1:3","properties":{"WalkSpeed":16.0}},
                {"id":"1:6","class_name":"Part","name":"HumanoidRootPart","parent":"1:3","properties":{
                    "CFrame":{"$cframe":{"position":[0,2,0]}},"Size":{"$vector3":[2,4,2]},
                    "Anchored":false,"NetworkOwnerV3":owner,"AssemblyRootPart":{"$ref":"1:6"}}},
                {"id":"1:7","class_name":"SpawnLocation","parent":"1:4","properties":{
                    "Anchored":true,"CanCollide":true,"Size":{"$vector3":[20,1,20]},
                    "CFrame":{"position":[0,-0.5,0],"rotation_id":2}}}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn jump_and_landing_states_reach_the_sent_frames_and_feedback_in_order() {
        let world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();
        let jump = [serde_json::json!({"sequence":1,"kind":"Jump","instance_id":"1:5",
            "jump_settings":{"JumpPower":50}})];
        prediction.advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0).unwrap();
        let mut wire = Vec::new();
        for tick in 1..=90 {
            let now = 1.0 + tick as f64 / 60.0;
            let intents: &[serde_json::Value] = if tick == 20 { &jump } else { &[] };
            let frame = prediction.advance(&world.view(), &parents, "1:2", 42, 7, true, intents, now).unwrap().unwrap();
            if wire.last() != Some(&frame.wire_humanoid_state()) {
                wire.push(frame.wire_humanoid_state());
            }
        }
        // Standing, then the jump: Jumping and Landed each last one 240 Hz step, yet
        // the sent frames report both, in order.
        assert_eq!(wire, vec![8, 3, 5, 7, 8]);
        let feedback = prediction.feedback().unwrap();
        let states: Vec<u64> = feedback["state_transitions"].as_array().unwrap().iter()
            .map(|row| row[1].as_u64().unwrap()).collect();
        assert_eq!(states, vec![3, 5, 7, 8]);
        assert_eq!(feedback["state"]["value"], 8);
    }

    #[test]
    fn workspace_authority_mode_server_is_enum_value_zero() {
        // Enum.AuthorityMode: Server = 0, Automatic = 1 (API dump). There is no
        // replicated "ServerAuthorityMode" property.
        let enum_item = |value: i64, name: &str| serde_json::json!({"$enum":{"enum":"AuthorityMode","value":value,"name":name}});
        assert_eq!(authority_mode_is_server(&enum_item(0, "Server")), Some(true));
        assert_eq!(authority_mode_is_server(&enum_item(1, "Automatic")), Some(false));
        assert_eq!(authority_mode_is_server(&serde_json::json!(0)), Some(true));
        assert_eq!(authority_mode_is_server(&serde_json::json!("Automatic")), Some(false));
        assert_eq!(authority_mode_is_server(&serde_json::json!(true)), None);
        let mut evidence = evidence();
        assert!(evidence.eligible());
        evidence.server_authority_mode = Some(ReceivedFlag { value: true, source: EvidenceSource::ServerReplication });
        // Server authority: the client still predicts its character (and
        // reconciles with the server's poses) but sends no physics.
        assert!(evidence.eligible());
        assert!(evidence.server_authority());
    }

    #[test]
    fn predicted_root_turns_like_a_humanoid_and_feedback_matches_the_sent_frame() {
        let world = received_world(7.0);
        let view = world.view();
        let mut prediction = LocalPrediction::default();
        let mut sequence = 0u64;
        let mut now = 1.0;
        let mut run = |prediction: &mut LocalPrediction, intents: Vec<serde_json::Value>, seconds: f64| {
            let mut intents = intents;
            let mut frame = None;
            for step in 0..(seconds * 120.0).round() as usize {
                let batch: Vec<_> = if step == 0 { std::mem::take(&mut intents) } else { Vec::new() };
                let batch: Vec<_> = batch.into_iter().map(|mut intent| {
                    sequence += 1;
                    intent["sequence"] = serde_json::json!(sequence);
                    intent
                }).collect();
                frame = prediction.advance(&view, &test_parents(), "1:2", 42, 7, true, &batch, now).unwrap();
                now += 1.0 / 120.0;
            }
            frame.unwrap()
        };
        let yaw = |frame: &PredictionFrame| prediction_facing::yaw_of(frame.rotation).unwrap().to_degrees();
        let facing = |extra: serde_json::Value| {
            let mut value = serde_json::json!({"humanoid_id":"1:5","auto_rotate":true,"sit":false,"platform_stand":false,"state":8,"camera":null});
            for (key, item) in extra.as_object().unwrap() { value[key] = item.clone(); }
            value
        };
        let walk = |vector: [f64; 3], extra: serde_json::Value| serde_json::json!({"kind":"Move","instance_id":"1:5",
            "vector":vector,"relative_to_camera":false,"facing":facing(extra)});
        // Walking +X from facing -Z turns toward yaw -90, fast but not at once.
        let first = run(&mut prediction, vec![walk([1., 0., 0.], serde_json::json!({}))], 0.1);
        assert!((-70.0..-30.0).contains(&yaw(&first)), "{}", yaw(&first));
        let settled = run(&mut prediction, vec![], 0.9);
        assert!((yaw(&settled) + 90.0).abs() < 0.1, "{}", yaw(&settled));
        // What Lua sees in HumanoidRootPart.CFrame is the frame that is sent.
        let feedback = prediction.feedback().unwrap();
        let pose = &feedback["engine_poses"]["frames"][0]["cframe"]["$cframe"]["rotation"];
        assert_eq!(pose, &serde_json::json!(settled.rotation));
        assert_eq!(prediction.report()["frame"]["rotation"], serde_json::json!(settled.rotation));
        // The sent root frame carries that rotation: packed, and decoded the way Rove
        // decodes other clients' frames, it is the same turned orientation.
        let packed = crate::physics_sender::encode_rotation(settled.rotation).unwrap();
        let payload = crate::physics_sender::encode_root_frame_with_rotation(settled.binding.root_part_id,
            1, 1, settled.position, settled.rotation, settled.velocity, settled.grounded).unwrap();
        assert!(payload.windows(6).any(|w| w == packed));
        let hex: String = packed.iter().map(|b| format!("{b:02x}")).collect();
        let decoded = unpack_hex_quaternion_matrix(&hex).unwrap();
        for (a, b) in decoded.iter().zip(settled.rotation) { assert!((a - b).abs() < 1e-3, "{decoded:?}"); }
        // Standing still keeps the facing.
        let idle = run(&mut prediction, vec![walk([0.; 3], serde_json::json!({}))], 0.5);
        assert!((yaw(&idle) + 90.0).abs() < 0.1);
        // AutoRotate off: walking does not turn the root.
        let off = run(&mut prediction, vec![walk([-1., 0., 0.], serde_json::json!({"auto_rotate":false}))], 0.5);
        assert!((yaw(&off) + 90.0).abs() < 0.1 && off.position[0] < settled.position[0]);
        // Turning it back on through a Facing write resumes the turn (short way round).
        let on = run(&mut prediction, vec![serde_json::json!({"kind":"Facing","instance_id":"1:5","player_id":"1:2",
            "character_id":"1:3","facing":facing(serde_json::json!({}))})], 1.0);
        assert!((yaw(&on).abs() - 90.0).abs() < 0.1, "{}", yaw(&on));
        // Seated and PlatformStand Humanoids do not turn, and do not walk either
        // (an observer saw a seated Rove character walk at WalkSpeed 16).
        let before_sit = run(&mut prediction, vec![], 0.2);
        let seated = run(&mut prediction, vec![walk([0., 0., 1.], serde_json::json!({"sit":true,"state":13}))], 0.3);
        assert!((yaw(&seated) - 90.0).abs() < 0.1);
        let moved = |a: &PredictionFrame, b: &PredictionFrame| (a.position[0] - b.position[0]).hypot(a.position[2] - b.position[2]);
        assert!(moved(&seated, &before_sit) < 0.05, "seated moved {}", moved(&seated, &before_sit));
        let standing = run(&mut prediction, vec![walk([0., 0., 1.], serde_json::json!({"platform_stand":true}))], 0.3);
        assert!((yaw(&standing) - 90.0).abs() < 0.1);
        assert!(moved(&standing, &seated) < 0.05, "platform-standing moved {}", moved(&standing, &seated));
        // Standing up again walks at once.
        let walking = run(&mut prediction, vec![walk([0., 0., 1.], serde_json::json!({"auto_rotate":false}))], 0.3);
        assert!(moved(&walking, &standing) > 3.0, "walked only {}", moved(&walking, &standing));
        // Shift lock (RotationType CameraRelative): face the camera at once, even idle.
        let camera = [0., 0., -1., 0., 1., 0., 1., 0., 0.]; // CFrame.Angles(0, -pi/2, 0): looking along +X
        let locked = run(&mut prediction, vec![walk([0.; 3], serde_json::json!({"camera":camera}))], 1.0 / 120.0);
        let expected = prediction_facing::yaw_of(camera).unwrap().to_degrees();
        assert!((yaw(&locked) - expected).abs() < 1e-6, "{} {}", yaw(&locked), expected);
        // A foreign Facing target is rejected.
        let before = prediction.report()["rejected_intents"].as_u64().unwrap();
        run(&mut prediction, vec![serde_json::json!({"kind":"Facing","instance_id":"1:9","player_id":"1:2",
            "character_id":"1:3","facing":facing(serde_json::json!({"auto_rotate":false}))})], 1.0 / 120.0);
        assert_eq!(prediction.report()["rejected_intents"].as_u64().unwrap(), before + 1);
    }

    #[test]
    fn move_to_turns_the_root_toward_its_target() {
        let world = received_world(7.0);
        let view = world.view();
        let mut prediction = LocalPrediction::default();
        let mut now = 1.0;
        let intent = serde_json::json!({"sequence":1,"kind":"MoveTo","instance_id":"1:5","vector":[0,0,30]});
        let mut frame = prediction.advance(&view, &test_parents(), "1:2", 42, 7, true, &[intent], now).unwrap();
        for _ in 0..75 {
            now += 1.0 / 120.0;
            frame = prediction.advance(&view, &test_parents(), "1:2", 42, 7, true, &[], now).unwrap();
        }
        // Target is +Z: yaw 180, reached by turning (0.62 s closes all but ~1.3 degrees).
        let frame = frame.unwrap();
        assert!(frame.position[2] > 5.0);
        let yaw = prediction_facing::yaw_of(frame.rotation).unwrap().to_degrees();
        assert!(yaw.abs() > 177.5, "{yaw}");
    }

    fn test_parents() -> HashMap<String, String> {
        HashMap::from([
            ("Part".into(), "BasePart".into()),
            ("SpawnLocation".into(), "Part".into()),
        ])
    }

    #[test]
    fn relative_move_to_requires_a_valid_received_part_pose_in_the_same_workspace() {
        let mut world = received_world(7.);
        let mut target = MoveToState { target: [2., 3., 4.], part: Some("1:7".into()), local: None, started_at: 1., sequence: 1 };
        assert_eq!(target.resolve(&world.view(), &test_parents(), "1:4"), Some([2., 2.5, 4.]));
        assert_eq!(target.resolve(&world.view(), &test_parents(), "other"), None);
        target.part = Some("1:3".into());
        assert_eq!(target.resolve(&world.view(), &test_parents(), "1:4"), None);
        target.part = Some("1:7".into());
        world.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":11,"actions":[
            {"kind":"set","sequence":11,"id":"1:7","fields":{"CFrame":{"position":[0,0,0],"rotation":[0,0,0,0,0,0,0,0,0]}}}
        ]})).unwrap();
        assert_eq!(target.resolve(&world.view(), &test_parents(), "1:4"), None);
        world.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":12,"actions":[
            {"kind":"remove","sequence":12,"id":"1:7"}
        ]})).unwrap();
        assert_eq!(target.resolve(&world.view(), &test_parents(), "1:4"), None);
    }

    #[test]
    fn unrelated_world_updates_do_not_reset_local_motion() {
        let world = received_world(7.0);
        let mut prediction = LocalPrediction::default();
        let intent = serde_json::json!({"sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[1,0,0],"relative_to_camera":false});
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[intent],
                1.0,
            )
            .unwrap();
        let mut source = world.to_snapshot();
        source["sequence"] = serde_json::json!(11);
        let updated = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let first = prediction
            .advance(
                &updated.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.05,
            )
            .unwrap()
            .unwrap();
        assert!(first.position[0] > 0.6);
        source["sequence"] = serde_json::json!(12);
        let updated = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let second = prediction
            .advance(
                &updated.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.10,
            )
            .unwrap()
            .unwrap();
        assert!(second.position[0] > first.position[0] + 0.6);
        assert!(prediction.report()["fixed_steps"].as_u64().unwrap() > 0);
        // Losing ownership must immediately stop producing frames.
        assert!(prediction
            .advance(
                &received_world(8.).view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.12
            )
            .unwrap()
            .is_none());
    }

    #[test]
    fn streamed_raw_properties_use_verified_defaults_without_modifying_the_world() {
        let mut source = received_world(7.).to_snapshot();
        for node in source["nodes"].as_array_mut().unwrap() {
            match node["id"].as_str().unwrap() {
                "1:3" => node["properties"]["PrimaryPart"] = serde_json::json!({"$ref":"1:6"}),
                "1:4" => {
                    node["top_container_flags"] = serde_json::json!([true, false]);
                }
                "1:5" => {
                    node["received_creation_complete"] = serde_json::json!(true);
                }
                "1:6" => {
                    node["received_creation_complete"] = serde_json::json!(true);
                    node.as_object_mut().unwrap().remove("name");
                    node["properties"]["Name"] =
                        serde_json::json!({"$bytes_hex":"48756d616e6f6964526f6f7450617274"});
                    let properties = node["properties"].as_object_mut().unwrap();
                    properties.remove("Anchored");
                    properties.remove("AssemblyRootPart");
                    let size = properties.remove("Size").unwrap();
                    properties.insert("size".into(), size);
                    properties.remove("CFrame");
                    properties.insert(
                        "ReplicationPV".into(),
                        serde_json::json!({"position":[0,5,0],"rotation":1}),
                    );
                }
                _ => {}
            }
        }
        let world = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let before = world.to_snapshot();
        let snapshot =
            received_snapshot(&world.view(), &test_parents(), "1:2", 42, 7, true, 1.).unwrap();
        assert!(snapshot.evidence.eligible());
        assert_eq!(
            snapshot.evidence.anchored.unwrap().source,
            EvidenceSource::VerifiedConstructorDefault
        );
        assert_eq!(snapshot.body.center, [0., 5., 0.]);
        assert!(snapshot.gravity > 190.);
        assert_eq!(world.to_snapshot(), before);
        // Workspace resolves its pinned default Gravity (196.2) even without
        // explicit Gravity or top_container_flags.
        let mut default_ws = source.clone();
        for node in default_ws["nodes"].as_array_mut().unwrap() {
            if node["id"] == "1:4" {
                node.as_object_mut().unwrap().remove("top_container_flags");
                node["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("Gravity");
            }
        }
        let default_ws = rove_client_core::world::WorldStore::from_snapshot(&default_ws).unwrap();
        let ws_snapshot =
            received_snapshot(&default_ws.view(), &test_parents(), "1:2", 42, 7, true, 1.)
                .unwrap();
        assert!((ws_snapshot.gravity - 196.2).abs() < 1e-9);

        // Incomplete creation on non-Workspace instances still withholds defaults.
        let mut unknown = source.clone();
        for node in unknown["nodes"].as_array_mut().unwrap() {
            if node["id"] == "1:5" {
                node.as_object_mut()
                    .unwrap()
                    .remove("received_creation_complete");
                node["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("WalkSpeed");
            }
        }
        let unknown = rove_client_core::world::WorldStore::from_snapshot(&unknown).unwrap();
        assert!(
            received_snapshot(&unknown.view(), &test_parents(), "1:2", 42, 7, true, 1.).is_none()
        );
    }

    #[test]
    fn live_hitch_caps_simulation_and_counts_dropped_time() {
        let world = received_world(7.);
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &[], 1.)
            .unwrap();
        let frame = prediction
            .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &[], 3.)
            .unwrap()
            .unwrap();
        assert!(frame.simulated_seconds <= 0.25 + 1e-9);
        assert!(frame.dropped_seconds >= 1.75);
    }

    #[test]
    fn received_character_snapshot_drives_detached_prediction() {
        let world = received_world(7.0);
        let snapshot =
            received_snapshot(&world.view(), &test_parents(), "1:2", 42, 7, true, 1.0).unwrap();
        assert!(snapshot.evidence.assembly_root_confirmed);
        assert!(snapshot.body.grounded);
        assert_eq!(snapshot.body.half_size, [1.0, 2.0, 1.0]);
        assert_eq!(
            snapshot.surfaces,
            vec![Aabb::new([-10.0, -1.0, -10.0], [10.0, 0.0, 10.0]).unwrap()]
        );
        let mut simulator = LivePhysicsSimulator::from_received(snapshot).unwrap();
        simulator
            .advance(
                1.0,
                MovementIntent {
                    direction: [0.0; 3],
                },
            )
            .unwrap();
        let frame = simulator
            .advance(
                1.02,
                MovementIntent {
                    direction: [3.0, 0.0, 0.0],
                },
            )
            .unwrap();
        assert!(frame.position[0] > 0.0);
        assert!(!frame.server_acceptance_confirmed);

        let wrong_owner = received_world(8.0);
        let snapshot = received_snapshot(
            &wrong_owner.view(),
            &test_parents(),
            "1:2",
            42,
            7,
            true,
            1.0,
        )
        .unwrap();
        assert_eq!(
            LivePhysicsSimulator::from_received(snapshot).unwrap_err(),
            LivePhysicsError::MissingOrUntrustedAuthorityEvidence
        );
    }

    #[test]
    fn ordered_move_records_drive_only_the_received_humanoid() {
        let world = received_world(7.0);
        let mut prediction = LocalPrediction::default();
        let intents = [serde_json::json!({"sequence":1,"kind":"Move",
            "instance_id":"1:5","vector":[3,0,0],"relative_to_camera":false})];
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &intents,
                1.0,
            )
            .unwrap();
        let frame = prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.02,
            )
            .unwrap()
            .unwrap();
        assert!(frame.position[0] > 0.0);
        assert_eq!(prediction.report()["movement_cursor"], 1);

        let player_move = [serde_json::json!({"sequence":2,"kind":"Move",
            "instance_id":"1:2","vector":[0,0,-1],"relative_to_camera":false})];
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &player_move,
                1.04,
            )
            .unwrap();
        assert_eq!(prediction.report()["movement_cursor"], 2);
        assert_eq!(prediction.report()["rejected_intents"], 0);

        let rejected = [serde_json::json!({"sequence":3,"kind":"Move",
            "instance_id":"other","vector":[3,0,0],"relative_to_camera":false})];
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &rejected,
                1.06,
            )
            .unwrap();
        assert_eq!(prediction.report()["rejected_intents"], 1);
        assert!(prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &rejected,
                1.08
            )
            .is_err());
    }

    #[test]
    fn camera_pitch_and_vertical_fallback_preserve_partial_input_strength() {
        let half = 0.5_f64;
        let vertical = (3.0_f64).sqrt() / 2.0;
        for rotation in [
            [0., vertical, half, 0., half, -vertical, -1., 0., 0.],
            [0., 1., 0., 0., 0., -1., -1., 0., 0.],
        ] {
            let camera = serde_json::json!({"rotation":rotation});
            let output = camera_relative_direction([0., 500., -0.25], Some(&camera)).unwrap();
            assert!((output[0] + 0.25).abs() < 1e-12);
            assert_eq!(output[1], 0.);
            assert!(output[2].abs() < 1e-12);
            let diagonal = camera_relative_direction([3., 0., -4.], Some(&camera)).unwrap();
            assert!((diagonal[0].hypot(diagonal[2]) - 1.).abs() < 1e-12);
        }
    }

    #[test]
    fn camera_relative_move_uses_captured_horizontal_orientation() {
        let world = received_world(7.0);
        let mut prediction = LocalPrediction::default();
        let intent = serde_json::json!({"sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[1,0,-1],"relative_to_camera":true,"camera":{
                "rotation":[1,0,0,0,1,0,0,0,1]}});
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[intent],
                1.0,
            )
            .unwrap();
        let frame = prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.02,
            )
            .unwrap()
            .unwrap();
        assert!(frame.position[0] > 0.0 && frame.position[2] < 0.0);
        assert_eq!(prediction.report()["camera_relative_intents"], 1);

        let mut rotated = LocalPrediction::default();
        let intent = serde_json::json!({"sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[0,0,-1],"relative_to_camera":true,"camera":{
                "rotation":[0,0,1,0,1,0,-1,0,0]}});
        rotated
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[intent],
                1.0,
            )
            .unwrap();
        let frame = rotated
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.02,
            )
            .unwrap()
            .unwrap();
        assert!(frame.position[0] < 0.0 && frame.position[2].abs() < 1e-9);

        let invalid = serde_json::json!({"sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[1,0,0],"relative_to_camera":true,"camera":{"rotation":vec![0;9]}});
        assert_eq!(
            LocalPrediction::default()
                .advance(
                    &world.view(),
                    &test_parents(),
                    "1:2",
                    42,
                    7,
                    true,
                    &[invalid],
                    1.0
                )
                .unwrap_err(),
            LivePhysicsError::InvalidIntent
        );
    }

    #[test]
    fn jumps_require_ground_and_use_native_strength_modes() {
        let mut snapshot = snapshot();
        snapshot.body.grounded = true;
        let mut simulator = LivePhysicsSimulator::from_received(snapshot).unwrap();
        assert_eq!(simulator.apply_jump(50.0), Ok(true));
        simulator.advance(1.0, idle()).unwrap();
        let frame = simulator.advance(1.02, idle()).unwrap();
        assert!(frame.position[1] > 1.0 && frame.velocity[1] > 0.0);
        assert_eq!(simulator.apply_jump(50.0), Ok(false));

        let height = serde_json::json!({"UseJumpPower":false,"JumpHeight":2.0});
        assert!((jump_speed(&height, 10.0).unwrap() - 40.0f64.sqrt()).abs() < 1e-12);
        assert!(jump_speed(&serde_json::json!({"Health":0}), 10.0).is_none());
        assert!(jump_speed(&serde_json::json!({"JumpPower":1001}), 10.0).is_none());

        let world = received_world(7.0);
        let jump = [
            serde_json::json!({"sequence":1,"kind":"Jump","instance_id":"1:5",
            "jump_settings":{"JumpPower":50}}),
        ];
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &jump,
                1.0,
            )
            .unwrap();
        assert_eq!(prediction.report()["accepted_jumps"], 1);
        assert_eq!(prediction.report()["rejected_jumps"], 0);
    }

    #[test]
    fn move_to_tracks_targets_arrival_and_move_cancellation() {
        let world = received_world(7.0);
        let target = [
            serde_json::json!({"sequence":1,"kind":"MoveTo","instance_id":"1:5",
            "vector":[2,0,0],"relative_to_camera":false}),
        ];
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &target,
                1.0,
            )
            .unwrap();
        let frame = prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.02,
            )
            .unwrap()
            .unwrap();
        assert!(frame.position[0] > 0.0);
        assert_eq!(prediction.report()["move_to"]["sequence"], 1);

        // The default controls send Move(zero) every frame: MoveTo keeps going.
        let idle = [
            serde_json::json!({"sequence":2,"kind":"Move","instance_id":"1:5",
            "vector":[0,0,0],"relative_to_camera":false}),
        ];
        prediction
            .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &idle, 1.03)
            .unwrap();
        assert_eq!(prediction.report()["move_to"]["sequence"], 1);

        // Real movement input cancels it.
        let cancel = [
            serde_json::json!({"sequence":3,"kind":"Move","instance_id":"1:5",
            "vector":[0,0,1],"relative_to_camera":false}),
        ];
        let frame = prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &cancel,
                1.04,
            )
            .unwrap()
            .unwrap();
        assert!(prediction.report()["move_to"].is_null());
        assert_eq!(frame.velocity[0], 0.0);
        assert!(frame.velocity[2] > 0.0);

        let mut reached = LocalPrediction::default();
        let near = [
            serde_json::json!({"sequence":1,"kind":"MoveTo","instance_id":"1:5",
            "vector":[0.5,0,0],"relative_to_camera":false}),
        ];
        reached
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &near,
                1.0,
            )
            .unwrap();
        assert_eq!(reached.report()["completed_move_to"], 1);
        assert!(reached.report()["move_to"].is_null());
    }

    fn evidence() -> OwnCharacterEvidence {
        OwnCharacterEvidence {
            binding: OwnBinding {
                world_generation: 7,
                user_id: 42,
                character_id: 100,
                root_part_id: 101,
            },
            own_player_confirmed: true,
            character_model_confirmed: true,
            humanoid_confirmed: true,
            root_part_confirmed: true,
            root_in_workspace_confirmed: true,
            assembly_root_confirmed: true,
            streaming_region_confirmed: true,
            anchored: Some(ReceivedFlag {
                value: false,
                source: EvidenceSource::ServerReplication,
            }),
            network_owner_scope: Some(9),
            server_owner_id: Some(1),
            client_scope: Some(9),
            ownership_granted: Some(ReceivedFlag {
                value: true,
                source: EvidenceSource::ServerReplication,
            }),
            server_authority_mode: Some(ReceivedFlag {
                value: false,
                source: EvidenceSource::ServerReplication,
            }),
        }
    }

    fn snapshot() -> ReceivedPhysicsSnapshot {
        ReceivedPhysicsSnapshot {
            evidence: evidence(),
            revision: 10,
            received_at_monotonic: 1.0,
            body: BodyState {
                center: [0.0, 1.0, 0.0],
                velocity: [0.0; 3],
                half_size: [0.5; 3],
                grounded: false,
            },
            gravity: 196.2,
            walk_speed: 10.0,
            surfaces: vec![Aabb::new([-10.0, -1.0, -10.0], [10.0, 0.0, 10.0]).unwrap()],
        }
    }

    fn idle() -> MovementIntent {
        MovementIntent {
            direction: [0.0; 3],
        }
    }

    #[test]
    fn rejects_unconfirmed_or_non_server_ownership_and_readiness() {
        let mut no_owner = snapshot();
        no_owner.evidence.ownership_granted = None;
        assert_eq!(
            LivePhysicsSimulator::from_received(no_owner).unwrap_err(),
            LivePhysicsError::MissingOrUntrustedAuthorityEvidence
        );

        let mut guessed_owner = snapshot();
        guessed_owner.evidence.ownership_granted = Some(ReceivedFlag {
            value: true,
            source: EvidenceSource::LocalDefault,
        });
        assert_eq!(
            LivePhysicsSimulator::from_received(guessed_owner).unwrap_err(),
            LivePhysicsError::MissingOrUntrustedAuthorityEvidence
        );

        let mut unready = snapshot();
        unready.evidence.humanoid_confirmed = false;
        assert_eq!(
            LivePhysicsSimulator::from_received(unready).unwrap_err(),
            LivePhysicsError::MissingOrUntrustedAuthorityEvidence
        );

        let mut anchored = snapshot();
        anchored.evidence.anchored = Some(ReceivedFlag {
            value: true,
            source: EvidenceSource::ServerReplication,
        });
        assert_eq!(
            LivePhysicsSimulator::from_received(anchored).unwrap_err(),
            LivePhysicsError::MissingOrUntrustedAuthorityEvidence
        );
    }

    #[test]
    fn reconciles_newer_received_snapshot_for_same_character() {
        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        let mut received = snapshot();
        received.revision = 11;
        received.received_at_monotonic = 1.1;
        received.body.center = [3.0, 2.0, 4.0];
        received.body.velocity = [1.0, 2.0, 3.0];
        simulator.reconcile_received(received).unwrap();
        assert_eq!(simulator.received_revision(), 11);
        let frame = simulator.advance(1.1, idle()).unwrap();
        assert_eq!(frame.position, [3.0, 2.0, 4.0]);
        assert_eq!(frame.velocity[1], 2.0);
        assert_eq!(frame.based_on_received_revision, 11);
        assert!(!frame.server_acceptance_confirmed);
    }

    #[test]
    fn gravity_falls_onto_received_floor() {
        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        simulator.advance(1.0, idle()).unwrap();
        let frame = simulator.advance(1.1, idle()).unwrap();
        assert!(frame.fixed_steps > 0);
        assert!(frame.ground_contacts > 0);
        assert!(frame.grounded);
        assert!((frame.position[1] - 0.5).abs() < 1.0e-6);
        assert_eq!(frame.velocity[1], 0.0);
    }

    fn server_pose(step: u32, center: [f64; 3], vy: f64) -> prediction_rewind::ServerPose {
        prediction_rewind::ServerPose { step: Some(step), center, velocity: [0.0, vy, 0.0], rotation: None }
    }

    #[test]
    fn server_authority_prediction_moves_and_jumps_at_once() {
        use prediction_rewind::{Rewind, StepInput};
        let mut body = snapshot();
        body.body.center = [0.0, 0.5, 0.0];
        body.body.grounded = true;
        let mut sim = LivePhysicsSimulator::from_received(body).unwrap();
        let mut rewind = Rewind::default();
        rewind.record_input(1, 1000, StepInput::default());
        rewind.advance(&mut sim, 1000, Some(server_pose(960, [0.0, 0.5, 0.0], 0.0)), 0.0, |_, _| {}).unwrap();
        // Walk +X: the predicted character moves in the same tick.
        rewind.record_input(2, 1004, StepInput { direction: [1.0, 0.0, 0.0], jump: None });
        assert_eq!(rewind.advance(&mut sim, 1004, None, 1.0 / 60.0, |_, _| {}).unwrap(), 4);
        assert!((sim.state.center[0] - 1.0 * 10.0 / 240.0).abs() < 1e-9, "{:?}", sim.state.center);
        // Jump: up at once, before any server pose shows it.
        rewind.record_input(3, 1008, StepInput { direction: [1.0, 0.0, 0.0], jump: Some(50.0) });
        rewind.advance(&mut sim, 1008, None, 1.0 / 60.0, |_, _| {}).unwrap();
        assert!(rewind.jumping && sim.state.velocity[1] > 0.0 && sim.state.center[1] > 0.5);
    }

    #[test]
    fn server_authority_reconcile_resets_to_the_server_step_and_replays_inputs() {
        use prediction_rewind::{Rewind, StepInput};
        let mut body = snapshot();
        body.body.center = [0.0, 0.5, 0.0];
        body.body.grounded = true;
        let mut sim = LivePhysicsSimulator::from_received(body).unwrap();
        let mut rewind = Rewind::default();
        let walk = StepInput { direction: [1.0, 0.0, 0.0], jump: None };
        rewind.record_input(1, 100, walk);
        rewind.advance(&mut sim, 100, Some(server_pose(60, [0.0, 0.5, 0.0], 0.0)), 0.0, |_, _| {}).unwrap();
        for tick in 2..=10u64 {
            rewind.record_input(tick, 100 + 4 * (tick as u32 - 1), walk);
            rewind.advance(&mut sim, 100 + 4 * (tick as u32 - 1), None, 1.0 / 60.0, |_, _| {}).unwrap();
        }
        // 36 steps of walking at 10 studs/s from x = 0.
        let speed = 10.0 / 240.0;
        assert!((sim.state.center[0] - 36.0 * speed).abs() < 1e-9);
        // The server agrees at step 120 (x = 20 steps of walking): no change.
        rewind.advance(&mut sim, 136, Some(server_pose(120, [20.0 * speed, 0.5, 0.0], 0.0)), 1.0 / 60.0, |_, _| {}).unwrap();
        assert!((sim.state.center[0] - 36.0 * speed).abs() < 1e-9);
        // The server was blocked: at step 124 it is 2 studs behind. The
        // prediction restarts there and replays the 12 later steps.
        rewind.advance(&mut sim, 136, Some(server_pose(124, [24.0 * speed - 2.0, 0.5, 0.0], 0.0)), 0.0, |_, _| {}).unwrap();
        assert!((sim.state.center[0] - (36.0 * speed - 2.0)).abs() < 1e-9, "{:?}", sim.state.center);
        // The shown pose eases toward it instead of jumping 2 studs.
        assert!((rewind.visual_offset()[0] - 2.0).abs() < 1e-9);
        rewind.advance(&mut sim, 140, None, 0.1, |_, _| {}).unwrap();
        assert!(rewind.visual_offset()[0].abs() < 0.3);
    }

    #[test]
    fn server_authority_idle_body_stays_grounded_through_reconciles() {
        use prediction_rewind::{Rewind, StepInput};
        let mut body = snapshot();
        body.surfaces = vec![Aabb::new([-50.0, -1.0, -50.0], [50.0, 0.4, 50.0]).unwrap()];
        body.body.center = [0.0, 3.0, 0.0];
        body.body.grounded = true;
        let mut sim = LivePhysicsSimulator::from_received(body).unwrap();
        let mut rewind = Rewind::default();
        rewind.record_input(1, 100, StepInput::default());
        rewind.advance(&mut sim, 100, Some(server_pose(50, [0.0, 3.0, 0.0], 0.0)), 0.0, |_, _| {}).unwrap();
        let mut target = 100;
        for tick in 0..200u32 {
            target += 4;
            // Server poses with the small vertical jitter seen live.
            let vy = [0.0, 0.1, -0.4, 0.1][(tick % 4) as usize];
            let pose = (tick % 2 == 0).then(|| server_pose(target - 44, [0.0, 3.0, 0.0], vy));
            rewind.advance(&mut sim, target, pose, 1.0 / 60.0, |_, _| {}).unwrap();
            assert!(sim.state.grounded && (sim.state.center[1] - 3.0).abs() < 1e-9, "tick {tick}: {:?}", sim.state);
        }
    }

    #[test]
    fn server_authority_stops_at_a_wall_the_server_stopped_at() {
        use prediction_rewind::{Rewind, StepInput};
        let mut body = snapshot();
        body.body.center = [0.0, 0.5, 0.0];
        body.body.grounded = true;
        let mut sim = LivePhysicsSimulator::from_received(body).unwrap();
        let mut rewind = Rewind::default();
        let walk = StepInput { direction: [1.0, 0.0, 0.0], jump: None };
        rewind.record_input(1, 100, walk);
        rewind.advance(&mut sim, 100, Some(server_pose(56, [0.0, 0.5, 0.0], 0.0)), 0.0, |_, _| {}).unwrap();
        // The server walks 0.5 studs and is stopped at x = 0.5 (a wall Rove
        // has no collider for); its poses lag the prediction by 40 steps.
        let speed = 10.0 / 240.0;
        let mut target = 100;
        for _ in 0..60 {
            target += 4;
            let step = target - 40;
            let x = ((step as f64 - 100.0) * speed).clamp(0.0, 0.5);
            rewind.advance(&mut sim, target, Some(server_pose(step, [x, 0.5, 0.0], 0.0)), 1.0 / 60.0, |_, _| {}).unwrap();
        }
        assert!((sim.state.center[0] - 0.5).abs() < 1e-6, "{:?}", sim.state.center);
        // Walking back is not blocked.
        rewind.record_input(2, target, StepInput { direction: [-1.0, 0.0, 0.0], jump: None });
        rewind.advance(&mut sim, target + 24, None, 1.0 / 60.0, |_, _| {}).unwrap();
        assert!(sim.state.center[0] < 0.5 - 20.0 * speed);
    }

    #[test]
    fn server_authority_keeps_the_ground_the_server_stood_on() {
        use prediction_rewind::{Rewind, StepInput};
        // No collider under the character at all (a mesh Rove cannot see):
        // the server's two grounded poses at y = 3 make that height a floor,
        // so the prediction walks on instead of falling.
        let mut body = snapshot();
        body.surfaces = vec![Aabb::new([100.0, -1.0, 100.0], [101.0, 0.0, 101.0]).unwrap()];
        body.body.center = [0.0, 3.0, 0.0];
        let mut sim = LivePhysicsSimulator::from_received(body).unwrap();
        let mut rewind = Rewind::default();
        let walk = StepInput { direction: [1.0, 0.0, 0.0], jump: None };
        rewind.record_input(1, 100, walk);
        rewind.advance(&mut sim, 100, Some(server_pose(56, [0.0, 3.0, 0.0], 0.0)), 0.0, |_, _| {}).unwrap();
        rewind.advance(&mut sim, 104, Some(server_pose(60, [0.0, 3.0, 0.0], 0.0)), 0.0, |_, _| {}).unwrap();
        for target in (108..400).step_by(4) {
            rewind.advance(&mut sim, target, None, 1.0 / 60.0, |_, _| {}).unwrap();
        }
        assert!((sim.state.center[1] - 3.0).abs() < 1e-9 && sim.state.grounded, "{:?}", sim.state);
        // A jump lands back on that floor.
        rewind.record_input(2, 400, StepInput { direction: [1.0, 0.0, 0.0], jump: Some(50.0) });
        rewind.advance(&mut sim, 404, None, 1.0 / 60.0, |_, _| {}).unwrap();
        assert!(sim.state.center[1] > 3.0);
        rewind.record_input(3, 408, walk);
        for target in (408..800).step_by(4) {
            rewind.advance(&mut sim, target, None, 1.0 / 60.0, |_, _| {}).unwrap();
        }
        assert!((sim.state.center[1] - 3.0).abs() < 1e-9 && sim.state.grounded && !rewind.jumping);
    }

    #[test]
    fn movement_intent_is_normalized_and_rejects_invalid_bounds() {
        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        simulator.advance(1.0, idle()).unwrap();
        let frame = simulator
            .advance(
                1.1,
                MovementIntent {
                    direction: [3.0, 900.0, 4.0],
                },
            )
            .unwrap();
        assert!((frame.velocity[0] - 6.0).abs() < 1.0e-9);
        assert!((frame.velocity[2] - 8.0).abs() < 1.0e-9);
        assert_eq!(frame.velocity[1], 0.0);

        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        simulator.advance(1.0, idle()).unwrap();
        assert_eq!(
            simulator.advance(
                1.1,
                MovementIntent {
                    direction: [f64::NAN, 0.0, 0.0],
                }
            ),
            Err(LivePhysicsError::InvalidIntent)
        );

        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        simulator.advance(1.0, idle()).unwrap();
        assert_eq!(
            simulator.advance(1.3, idle()),
            Err(LivePhysicsError::InvalidTime)
        );
    }

    #[test]
    fn respawn_or_session_change_invalidates_old_prediction() {
        let changes: [fn(&mut OwnBinding); 3] = [
            |binding: &mut OwnBinding| binding.character_id += 1,
            |binding: &mut OwnBinding| binding.root_part_id += 1,
            |binding: &mut OwnBinding| binding.world_generation += 1,
        ];
        for change in changes {
            let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
            let mut received = snapshot();
            received.revision += 1;
            received.received_at_monotonic += 0.1;
            change(&mut received.evidence.binding);
            assert_eq!(
                simulator.reconcile_received(received),
                Err(LivePhysicsError::BindingChanged)
            );
            assert_eq!(
                simulator.advance(1.1, idle()),
                Err(LivePhysicsError::Invalidated)
            );
        }

        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        let mut lost_ownership = snapshot();
        lost_ownership.revision += 1;
        lost_ownership.received_at_monotonic += 0.1;
        lost_ownership.evidence.ownership_granted = Some(ReceivedFlag {
            value: false,
            source: EvidenceSource::ServerReplication,
        });
        assert_eq!(
            simulator.reconcile_received(lost_ownership),
            Err(LivePhysicsError::MissingOrUntrustedAuthorityEvidence)
        );
        assert_eq!(
            simulator.advance(1.1, idle()),
            Err(LivePhysicsError::Invalidated)
        );
    }

    #[test]
    fn scheduler_skips_early_calls_and_checks_only_completed_jobs() {
        let integrity = SessionIntegrity::new();
        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        simulator.set_integrity(integrity.clone());
        simulator.advance(1.0, idle()).unwrap();
        let skipped = simulator.advance(1.005, idle()).unwrap();
        assert_eq!(skipped.fixed_steps, 0);
        assert_eq!(skipped.simulated_seconds, 0.0);
        assert_eq!(simulator.job_report()["job_scheduler"]["admitted_jobs"], 1);
        assert_eq!(
            simulator.job_report()["job_statistics"]["completed_jobs"],
            1
        );
        assert_eq!(
            integrity.report()["physics_comparison_checks"]["physics_gravity_consistency"],
            1
        );

        simulator.advance(1.02, idle()).unwrap();
        assert_eq!(simulator.job_report()["job_scheduler"]["admitted_jobs"], 2);
        assert_eq!(
            simulator.job_report()["job_statistics"]["completed_jobs"],
            2
        );
        assert_eq!(integrity.wire_status(), Ok(0));
        for producer in [
            "physics_interval_smoothing",
            "physics_gravity_consistency",
            "physics_scheduler_mode",
            "physics_world_bounds",
        ] {
            assert_eq!(integrity.report()["physics_comparison_checks"][producer], 2);
        }
    }

    #[test]
    fn physics_configuration_mismatches_are_sticky_and_not_repaired() {
        let integrity = SessionIntegrity::new();
        let mut gravity = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        gravity.set_integrity(integrity.clone());
        gravity.stepper.gravity = 25.0;
        gravity.advance(1.0, idle()).unwrap();
        assert_eq!(gravity.stepper.gravity, 25.0);
        assert_eq!(integrity.wire_status(), Ok(0x80));
        gravity.stepper.gravity = gravity.gravity;
        gravity.advance(1.1, idle()).unwrap();
        assert_eq!(integrity.wire_status(), Ok(0x80));

        let integrity = SessionIntegrity::new();
        let mut smoothing = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        smoothing.set_integrity(integrity.clone());
        smoothing.job_statistics.smoothing = 0.2;
        smoothing.advance(1.0, idle()).unwrap();
        assert_eq!(smoothing.job_statistics.smoothing, 0.2);
        assert_eq!(integrity.wire_status(), Ok(0x80));

        let integrity = SessionIntegrity::new();
        let mut bounds = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        bounds.set_integrity(integrity.clone());
        bounds.job_statistics.world_bounds[0] = 0.0;
        bounds.advance(1.0, idle()).unwrap();
        assert_eq!(integrity.wire_status(), Ok(0x80));

        let integrity = SessionIntegrity::new();
        let mut scheduler = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        scheduler.set_integrity(integrity.clone());
        scheduler.job_scheduler.configured_interval_enabled = false;
        scheduler.advance(1.0, idle()).unwrap();
        assert!(!scheduler.job_scheduler.configured_interval_enabled);
        assert_eq!(integrity.wire_status(), Ok(0x20_0000));
    }

    #[test]
    fn job_statistics_use_native_average_recurrence_and_first_sample_rule() {
        let mut statistics = PhysicsJobStatistics::default();
        assert_eq!(statistics.report()["interval_samples"], 0);
        for now in [1.0, 1.1, 1.3, 1.6] {
            statistics.completed(now, None);
        }
        let report = statistics.report();
        assert_eq!(report["completed_jobs"], 4);
        assert_eq!(report["interval_samples"], 3);
        assert!((report["last_interval_seconds"].as_f64().unwrap() - 0.3).abs() < 1.0e-12);
        assert!((report["mean_interval_seconds"].as_f64().unwrap() - 0.11475).abs() < 1.0e-12);
        assert!(
            (report["interval_variance_seconds_squared"]
                .as_f64()
                .unwrap()
                - 0.002144565625)
                .abs()
                < 1.0e-12
        );
    }

    #[test]
    fn collider_memo_matches_a_fresh_build_after_moves_toggles_and_removals() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        let mut memo = ColliderMemo::default();
        let check = |world: &rove_client_core::world::WorldStore, memo: &mut ColliderMemo| {
            let view = world.view();
            let cached = received_surfaces_memo(&view, &parents, Some("1:3"), Some("1:6"), None, memo).0;
            let fresh = received_surfaces_excluding_and_terrain(&view, &parents, Some("1:3"), Some("1:6"), None).0;
            assert_eq!(format!("{cached:?}"), format!("{fresh:?}"));
            cached
        };
        let first = check(&world, &mut memo);
        assert!(!first.is_empty());
        world.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":11,"actions":[
            {"kind":"set","sequence":11,"id":"1:7","fields":{"CFrame":{"position":[5,-3,1],"rotation_id":1}}}
        ]})).unwrap();
        let moved = check(&world, &mut memo);
        assert_ne!(format!("{first:?}"), format!("{moved:?}"));
        world.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":12,"actions":[
            {"kind":"set","sequence":12,"id":"1:7","fields":{"CanCollide":false}}
        ]})).unwrap();
        check(&world, &mut memo);
        world.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":13,"actions":[
            {"kind":"set","sequence":13,"id":"1:7","fields":{"CanCollide":true}}
        ]})).unwrap();
        check(&world, &mut memo);
        world.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":14,"actions":[
            {"kind":"remove","sequence":14,"id":"1:7"}
        ]})).unwrap();
        check(&world, &mut memo);
    }

    #[test]
    fn terrain_without_extent_or_voxels_adds_no_floor_at_256() {
        // Natural Disaster Survival: an empty Terrain (no Size, no cluster
        // data). The old 2048x512x2048 guess floated bodies at y=259.44.
        let mut source = received_world(7.0).to_snapshot();
        source["nodes"].as_array_mut().unwrap().push(serde_json::json!({
            "id":"1:99","class_name":"Terrain","parent":"1:4",
            "properties":{"NetworkOwnerV3":1}
        }));
        let world = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let view = world.view();
        let parents = test_parents();
        let none = received_surfaces_excluding_and_terrain(&view, &parents, None, None, None).0;
        assert!(none.iter().all(|b| b.maximum[1] < 200.), "{none:?}");
        let floor = received_surfaces_excluding_and_terrain(&view, &parents, None, None, Some(4.0)).0;
        assert!(floor.iter().any(|b| b.maximum[1] == 4.0));
    }

    #[test]
    fn cached_colliders_match_fresh_snapshots_and_reuse_arc_across_60hz_substeps() {
        let mut source = received_world(7.0).to_snapshot();
        {
            let nodes = source["nodes"].as_array_mut().unwrap();
            nodes.push(serde_json::json!({
                "id":"1:99",
                "class_name":"Terrain",
                "parent":"1:4",
                "properties":{"Size":{"$vector3":[4096,64,4096]},"NetworkOwnerV3":1}
            }));
            for idx in 0..80_u32 {
                let x = (idx as f64) * 18.0 - 200.0;
                let z = ((idx % 8) as f64) * 18.0 - 60.0;
                nodes.push(serde_json::json!({
                    "id":format!("1:{}", 200 + idx),
                    "class_name":"Part",
                    "parent":"1:4",
                    "properties":{
                        "Anchored":true,
                        "CanCollide":true,
                        "Size":{"$vector3":[16,2,16]},
                        "CFrame":{"position":[x,-1.0,z],"rotation_id":2}
                    }
                }));
            }
        }
        let world = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let view = world.view();
        let parents = test_parents();
        let uncached_initial = received_snapshot(&view, &parents, "1:2", 42, 7, true, 1.0).unwrap();
        assert!(uncached_initial.surfaces.len() > NEARBY_COLLIDER_THRESHOLD);
        let mut uncached_sim = LivePhysicsSimulator::from_received(uncached_initial).unwrap();

        let mut prediction = LocalPrediction::default();
        let move_intent = [serde_json::json!({
            "sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[1,0,0.25],"relative_to_camera":false
        })];
        let first_cached = prediction
            .advance(&view, &parents, "1:2", 42, 7, true, &move_intent, 1.0)
            .unwrap()
            .unwrap();
        let first_ref = uncached_sim
            .advance_with_policy(
                1.0,
                MovementIntent {
                    direction: [1.0, 0.0, 0.25],
                },
                true,
            )
            .unwrap();
        assert_eq!(first_cached.position, first_ref.position);
        let cached_sim = prediction.simulator.as_ref().unwrap();
        uncached_sim.set_humanoid_shape(cached_sim.leg_height, cached_sim.max_slope_angle);
        assert_eq!(prediction.collider_builds, 1);
        let initial_arc = Arc::clone(&prediction.geometry);
        assert!(Arc::ptr_eq(
            &initial_arc,
            &prediction.simulator.as_ref().unwrap().surfaces
        ));

        // Step across >120 60Hz ticks (crossing grid cells) with unchanged world sequence:
        // the cached geometry gives exactly the uncached simulator's motion.
        for tick in 1..=120_u32 {
            let now = 1.0 + (tick as f64) / 60.0;
            let cached_frame = prediction
                .advance(&view, &parents, "1:2", 42, 7, true, &[], now)
                .unwrap()
                .unwrap();
            let reference = uncached_sim
                .advance_with_policy(now, MovementIntent { direction: [1.0, 0.0, 0.25] }, true)
                .unwrap();
            assert_eq!(cached_frame.position, reference.position);
            assert_eq!(cached_frame.velocity, reference.velocity);
            assert_eq!(cached_frame.grounded, reference.grounded);
            assert_eq!(cached_frame.fixed_steps, reference.fixed_steps);
            assert_eq!(cached_frame.ground_contacts, reference.ground_contacts);
        }
        assert_eq!(prediction.collider_builds, 1);
        assert!(Arc::ptr_eq(
            &initial_arc,
            &prediction.simulator.as_ref().unwrap().surfaces
        ));
    }

    #[test]
    fn collider_cache_invalidates_on_world_sequence_binding_and_overlay_changes() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();
        let move_intent = [serde_json::json!({
            "sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[1,0,0],"relative_to_camera":false
        })];
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &move_intent, 1.0)
            .unwrap();
        assert_eq!(prediction.collider_builds, 1);
        assert_eq!(prediction.report()["ground_collider_count"], 1);

        // Multiple 60Hz ticks at the same world sequence do not rebuild colliders.
        for tick in 1..=5_u32 {
            prediction
                .advance(
                    &world.view(),
                    &parents,
                    "1:2",
                    42,
                    7,
                    true,
                    &[],
                    1.0 + (tick as f64) / 60.0,
                )
                .unwrap();
        }
        assert_eq!(prediction.collider_builds, 1);

        // Advancing world sequence (< 0.5s later) immediately invalidates & rebuilds colliders.
        world
            .apply_delta(&serde_json::json!({
                "version":1,"delta":true,"sequence":11,"actions":[
                    {"kind":"create","sequence":11,"node":{
                        "id":"1:88","class_name":"Part","parent":"1:4",
                        "properties":{
                            "Anchored":true,"CanCollide":true,
                            "Size":{"$vector3":[40,1,40]},
                            "CFrame":{"position":[25,-0.5,0],"rotation_id":2}
                        }
                    }}
                ]
            }))
            .unwrap();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.12)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 2);
        assert_eq!(prediction.report()["ground_collider_count"], 2);

        // Changing client_scope (world_generation) invalidates cached colliders immediately.
        let mut world_gen_8 = received_world(8.0);
        let _ = prediction
            .advance(&world_gen_8.view(), &parents, "1:2", 42, 8, true, &[], 1.15)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 3);
        assert_eq!(prediction.report()["ground_collider_count"], 1);

        // Mutating a WorldView overlay without changing sequence bypasses the base world cache.
        let mut overlay = world_gen_8.view();
        overlay
            .set_property("1:6", "NetworkOwnerV3", serde_json::json!(99))
            .unwrap();
        assert!(prediction
            .advance(&overlay, &parents, "1:2", 42, 8, true, &[], 1.18)
            .unwrap()
            .is_none());

        // Removing the floor collider on sequence advance updates collider count to 0.
        world_gen_8
            .apply_delta(&serde_json::json!({
                "version":1,"delta":true,"sequence":11,"actions":[
                    {"kind":"remove","sequence":11,"id":"1:7"}
                ]
            }))
            .unwrap();
        prediction
            .advance(&world_gen_8.view(), &parents, "1:2", 42, 8, true, &[], 1.20)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.report()["ground_collider_count"], 0);
    }

    #[test]
    fn decodes_all_24_axis_aligned_orientations_and_supports_rotated_floors() {
        let mut valid_selectors = Vec::new();
        for selector in 1..=36_u64 {
            if let Some(matrix) = cframe_selector_matrix(selector) {
                assert!(crate::physics_sender::validate_rotation(matrix));
                valid_selectors.push(selector);
            }
        }
        assert_eq!(valid_selectors.len(), 24);
        assert_eq!(cframe_selector_matrix(2), Some(crate::physics_sender::IDENTITY));
        for pv_sel in 1..=24_u64 {
            let matrix = pv_selector_matrix(pv_sel).unwrap();
            assert!(crate::physics_sender::validate_rotation(matrix));
        }
        assert_eq!(pv_selector_matrix(1), Some(crate::physics_sender::IDENTITY));

        // SpawnLocation of local Size [1, 40, 20] rotated 90 deg about Z (`rotation_id: 7`,
        // first=+Y, second=+X, cross=-Z) becomes a flat horizontal floor of world extent [40, 1, 20]!
        let mut source = received_world(7.0).to_snapshot();
        for node in source["nodes"].as_array_mut().unwrap() {
            if node["id"] == "1:6" {
                node["properties"]["CFrame"] =
                    serde_json::json!({"position":[0,4,0],"rotation_id":17});
            }
            if node["id"] == "1:7" {
                node["properties"]["Size"] = serde_json::json!({"$vector3":[1,40,20]});
                node["properties"]["CFrame"] =
                    serde_json::json!({"position":[0,-0.5,0],"rotation_id":7});
            }
        }
        let world = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let snap = received_snapshot(&world.view(), &test_parents(), "1:2", 42, 7, true, 1.0)
            .expect("rotated SpawnLocation snapshot");
        assert_eq!(
            snap.surfaces,
            vec![Aabb::new([-20.0, -1.0, -10.0], [20.0, 0.0, 10.0]).unwrap()]
        );

        let mut prediction = LocalPrediction::default();
        let first = prediction
            .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(first.rotation, cframe_selector_matrix(17).unwrap());
        let settled = prediction
            .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &[], 1.25)
            .unwrap()
            .unwrap();
        assert!(settled.grounded);
        assert!((settled.position[1] - 2.0).abs() < 1e-5);

        // MoveToState::resolve also decodes non-identity rotation_id on target BaseParts.
        let rel = MoveToState {
            target: [1.0, 2.0, 3.0],
            part: Some("1:7".into()),
            local: None,
            started_at: 1.0,
            sequence: 1,
        };
        let rot7 = cframe_selector_matrix(7).unwrap();
        let expected_goal: [f64; 3] = std::array::from_fn(|i| {
            [0.0, -0.5, 0.0][i]
                + (0..3)
                    .map(|j| rot7[i * 3 + j] * [1.0, 2.0, 3.0][j])
                    .sum::<f64>()
        });
        assert_eq!(
            rel.resolve(&world.view(), &test_parents(), "1:4"),
            Some(expected_goal)
        );
    }

    #[test]
    fn r6_torso_and_upper_torso_fallback_resolve_without_humanoid_root_part() {
        for root_name in ["Torso", "UpperTorso"] {
            let world = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
                "version":1,"sequence":5,"nodes":[
                    {"id":"1:1","class_name":"Players","parent":null,"properties":{}},
                    {"id":"1:2","class_name":"Player","parent":"1:1","properties":{
                        "UserId":42,"Character":{"$ref":"1:3"}}},
                    {"id":"1:3","class_name":"Model","parent":"1:4","properties":{}},
                    {"id":"1:4","class_name":"Workspace","parent":null,"properties":{}},
                    {"id":"1:5","class_name":"Humanoid","parent":"1:3","received_creation_complete":true,"properties":{}},
                    {"id":"1:6","class_name":"Part","name":root_name,"parent":"1:3","received_creation_complete":true,"properties":{
                        "CFrame":{"position":[0,3,0],"rotation_id":2},
                        "Size":{"$vector3":[2,2,1]},
                        "NetworkOwnerV3":7}},
                    {"id":"1:8","class_name":"Part","name":"Left Leg","parent":"1:3","received_creation_complete":true,"properties":{
                        "Size":{"$vector3":[1,2,1]}}},
                    {"id":"1:7","class_name":"SpawnLocation","parent":"1:4","received_creation_complete":true,"properties":{
                        "Anchored":true,"Size":{"$vector3":[20,1,20]},
                        "CFrame":{"position":[0,-0.5,0],"rotation_id":2}}}
                ]
            }))
            .unwrap();
            let mut prediction = LocalPrediction::default();
            let frame = prediction
                .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &[], 1.0)
                .unwrap()
                .expect(root_name);
            assert_eq!(frame.binding.root_part_id, (1u64 << 32) | 6);
            assert!(frame.grounded);
            assert!((prediction.report()["gravity"].as_f64().unwrap() - 196.2).abs() < 1e-9);
        }
    }

    #[test]
    fn full_humanoid_states_flying_zero_gravity_and_body_mover_velocity_work() {
        let world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();

        // Exercise SetStateEnabled & ChangeState across the full HumanoidStateType set.
        let mut seq = 0u64;
        for (val, name) in [
            (0, "FallingDown"),
            (1, "Ragdoll"),
            (2, "GettingUp"),
            (3, "Jumping"),
            (4, "Swimming"),
            (5, "Freefall"),
            (7, "Landed"),
            (10, "RunningNoPhysics"),
            (11, "StrafingNoPhysics"),
            (12, "Climbing"),
            (13, "Seated"),
            (14, "PlatformStanding"),
            (15, "Dead"),
            (18, "None"),
            (8, "Running"),
        ] {
            seq += 1;
            let enable = serde_json::json!({
                "sequence":seq,"kind":"SetStateEnabled","instance_id":"1:5",
                "state":name,"state_value":val,"enabled":true
            });
            seq += 1;
            let change = serde_json::json!({
                "sequence":seq,"kind":"ChangeState","instance_id":"1:5",
                "state":name,"state_value":val
            });
            prediction
                .advance(&world.view(), &parents, "1:2", 42, 7, true, &[enable, change], 1.0 + (seq as f64) * 0.001)
                .unwrap();
        }
        assert_eq!(prediction.report()["accepted_state_changes"], 15);
        assert_eq!(prediction.report()["rejected_intents"], 0);

        // Flying (6) suppresses gravity pull and reports Flying state feedback.
        let mut fly_pred = LocalPrediction::default();
        let fly_intents = [
            serde_json::json!({
                "sequence":1,"kind":"ChangeState","instance_id":"1:5",
                "state":"Flying","state_value":6
            }),
            serde_json::json!({
                "sequence":2,"kind":"AssemblyLinearVelocity","instance_id":"1:6",
                "root_id":"1:6","player_id":"1:2","character_id":"1:3",
                "vector":[10.0,20.0,-4.0]
            }),
        ];
        fly_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &fly_intents, 1.0)
            .unwrap()
            .unwrap();
        let flying_frame = fly_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.1)
            .unwrap()
            .unwrap();
        assert!((flying_frame.position[0] - 1.0).abs() < 1e-5);
        assert!((flying_frame.position[1] - 4.0).abs() < 1e-5);
        assert!((flying_frame.position[2] + 0.4).abs() < 1e-5);
        assert_eq!(flying_frame.velocity, [10.0, 20.0, -4.0]);
        assert_eq!(fly_pred.feedback().unwrap()["state"]["name"], "Flying");
        assert_eq!(fly_pred.feedback().unwrap()["state"]["value"], 6);

        // Hovering in Flying with zero velocity maintains altitude with zero gravity sag.
        let stop_vel = [serde_json::json!({
            "sequence":3,"kind":"AssemblyLinearVelocity","instance_id":"1:6",
            "root_id":"1:6","player_id":"1:2","character_id":"1:3",
            "vector":[0.0,0.0,0.0]
        })];
        let hover1 = fly_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &stop_vel, 1.2)
            .unwrap()
            .unwrap();
        let hover2 = fly_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.35)
            .unwrap()
            .unwrap();
        assert!((hover2.position[1] - hover1.position[1]).abs() < 1e-9);

        // Sustained BodyMoverVelocity overrides velocity & suppresses gravity until cleared (null).
        let mut mover_pred = LocalPrediction::default();
        let mover_on = [serde_json::json!({
            "sequence":1,"kind":"BodyMoverVelocity",
            "root_id":"1:6","player_id":"1:2","character_id":"1:3",
            "velocity":[12.0,30.0,0.0]
        })];
        mover_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &mover_on, 1.0)
            .unwrap()
            .unwrap();
        let m1 = mover_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.1)
            .unwrap()
            .unwrap();
        let m2 = mover_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.2)
            .unwrap()
            .unwrap();
        assert!((m1.position[1] - 5.0).abs() < 1e-5);
        assert!((m2.position[1] - 8.0).abs() < 1e-5);
        assert_eq!(m2.velocity, [12.0, 30.0, 0.0]);

        // Clearing BodyMoverVelocity with null restores gravity pull immediately.
        let mover_off = [serde_json::json!({
            "sequence":2,"kind":"BodyMoverVelocity",
            "root_id":"1:6","player_id":"1:2","character_id":"1:3",
            "velocity":null
        })];
        mover_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &mover_off, 1.22)
            .unwrap()
            .unwrap();
        let falling = mover_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.32)
            .unwrap()
            .unwrap();
        assert!(falling.velocity[1] < -10.0);
        assert!(mover_pred.report()["mover_velocity"].is_null());
    }

    #[test]
    fn map_destroy_at_old_embedded_spawn_does_not_snap_character_back() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 11,
                "actions": [{
                    "sequence": 11, "kind": "create", "id": "1:8",
                    "node": {
                        "id": "1:8", "class_name": "Part", "parent": "1:4",
                        "properties": {
                            "Anchored": true, "CanCollide": true,
                            "Size": {"$vector3": [10, 3, 10]},
                            "CFrame": {"position": [0, 1.5, 0], "rotation_id": 2}
                        }
                    }
                }]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        let move_right = [serde_json::json!({
            "sequence": 1, "kind": "Move", "instance_id": "1:5",
            "vector": [1.0, 0.0, 0.0], "relative_to_camera": false
        })];
        let mut last = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &move_right, 1.0 + 1.0 / 60.0)
            .unwrap()
            .unwrap();
        for tick in 2..=60 {
            last = prediction
                .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0 + tick as f64 / 60.0)
                .unwrap()
                .unwrap();
        }
        assert!(last.position[0] > 8.0, "expected walked position > 8, got {:?}", last.position);

        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 12,
                "actions": [{"sequence": 12, "kind": "remove", "id": "1:8"}]
            }))
            .unwrap();
        let after_destroy = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 2.3)
            .unwrap()
            .unwrap();
        assert!(
            after_destroy.position[0] > 8.0,
            "destroying map collider at old received spawn must not snap character back to spawn; got {:?}",
            after_destroy.position
        );
    }

    #[test]
    fn terrain_floor_refreshes_on_received_teleport_from_high_lobby_to_low_map() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 12,
                "actions": [
                    {
                        "sequence": 11, "kind": "create", "id": "1:10",
                        "node": {
                            "id": "1:10", "class_name": "Terrain", "parent": "1:4",
                            "properties": {"NetworkOwnerV3": 1}
                        }
                    },
                    {
                        "sequence": 12, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [0.0, 100.0, 0.0]}}}
                    }
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction.terrain_voxels_received = true;
        let lobby = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert!(lobby.position[1] >= 98.0, "lobby={:?}", lobby.position);

        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": [{
                    "sequence": 13, "kind": "set", "id": "1:6",
                    "fields": {"CFrame": {"$cframe": {"position": [50.0, 10.0, 0.0]}}}
                }]
            }))
            .unwrap();
        let map_frame = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.02)
            .unwrap()
            .unwrap();
        assert!(
            map_frame.position[1] < 20.0,
            "stale lobby terrain_floor must not launch character into sky after low-Y teleport; got {:?}",
            map_frame.position
        );
    }

    #[test]
    fn teleport_bypasses_collider_throttle_and_cached_world_unpins_throttled_colliders() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 1);

        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 12,
                "actions": [
                    {
                        "sequence": 11, "kind": "create", "id": "1:8",
                        "node": {
                            "id": "1:8", "class_name": "Part", "parent": "1:4",
                            "properties": {
                                "Anchored": true, "CanCollide": true,
                                "Size": {"$vector3": [20, 1, 20]},
                                "CFrame": {"position": [100, 9.5, 0], "rotation_id": 2}
                            }
                        }
                    },
                    {
                        "sequence": 12, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [100.0, 12.0, 0.0]}}}
                    }
                ]
            }))
            .unwrap();
        let mut frame = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.01)
            .unwrap()
            .unwrap();
        assert_eq!(
            prediction.collider_builds,
            2,
            "received teleport must bypass collider rebuild throttle immediately"
        );
        for tick in 1..=30 {
            frame = prediction
                .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.01 + tick as f64 / 60.0)
                .unwrap()
                .unwrap();
        }
        assert!(
            frame.position[1] >= 11.5,
            "character must land on newly spawned map floor after immediate teleport rebuild; got {:?}",
            frame.position
        );

        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": [{
                    "sequence": 13, "kind": "create", "id": "1:9",
                    "node": {
                        "id": "1:9", "class_name": "Part", "parent": "1:4",
                        "properties": {
                            "Anchored": true, "CanCollide": true,
                            "Size": {"$vector3": [10, 1, 10]},
                            "CFrame": {"position": [200, 0, 0], "rotation_id": 2}
                        }
                    }
                }]
            }))
            .unwrap();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 2.0)
            .unwrap()
            .unwrap();
        let builds_at_2_0 = prediction.collider_builds;
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 14,
                "actions": [{
                    "sequence": 14, "kind": "create", "id": "1:10",
                    "node": {
                        "id": "1:10", "class_name": "Part", "parent": "1:4",
                        "properties": {
                            "Anchored": true, "CanCollide": true,
                            "Size": {"$vector3": [10, 1, 10]},
                            "CFrame": {"position": [220, 0, 0], "rotation_id": 2}
                        }
                    }
                }]
            }))
            .unwrap();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 2.01)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, builds_at_2_0);
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 2.15)
            .unwrap()
            .unwrap();
        assert_eq!(
            prediction.collider_builds,
            builds_at_2_0 + 1,
            "CachedWorldState must not pin a time-throttled CollisionWorld after the throttle expires"
        );
    }

    #[test]
    fn stale_pivot_cannot_overwrite_newer_server_teleport_across_five_teleports() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();

        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        for i in 1..=5u64 {
            let seq = 10 + i;
            let target_x = (i * 100) as f64;
            world
                .apply_delta(&serde_json::json!({
                    "version": 1, "delta": true, "sequence": seq,
                    "actions": [{
                        "sequence": seq, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [target_x, 20.0, 0.0]}}}
                    }]
                }))
                .unwrap();
            let stale_pivot = [serde_json::json!({
                "sequence": i,
                "kind": "PivotTo",
                "instance_id": "1:3",
                "player_id": "1:2",
                "root_id": "1:6",
                "received_sequence": seq - 1,
                "cframe": {"$cframe": {"position": [-999.0, 20.0, 0.0], "rotation": identity}}
            })];
            let frame = prediction
                .advance(&world.view(), &parents, "1:2", 42, 7, true, &stale_pivot, 1.0 + i as f64)
                .unwrap()
                .unwrap();
            assert!(
                (frame.position[0] - target_x).abs() < 1e-3,
                "teleport #{i}: stale PivotTo overwrote newer server teleport; got {:?}",
                frame.position
            );
            assert_eq!(prediction.report()["rejected_intents"], i);
        }

        let fresh_pivot = [serde_json::json!({
            "sequence": 6,
            "kind": "PivotTo",
            "instance_id": "1:3",
            "player_id": "1:2",
            "root_id": "1:6",
            "received_sequence": 15,
            "cframe": {"$cframe": {"position": [525.0, 20.0, 0.0], "rotation": identity}}
        })];
        let frame = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &fresh_pivot, 7.0)
            .unwrap()
            .unwrap();
        assert!((frame.position[0] - 525.0).abs() < 1e-3, "got {:?}", frame.position);
        assert_eq!(prediction.report()["accepted_pivots"], 1);
    }

    #[test]
    fn pivot_after_unrelated_world_delta_is_accepted() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();

        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 100,
                "actions": [{
                    "sequence": 100, "kind": "set", "id": "1:6",
                    "fields": {"CFrame": {"$cframe": {"position": [100.0, 20.0, 0.0]}}}
                }]
            }))
            .unwrap();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 101,
                "actions": [{
                    "sequence": 101, "kind": "set", "id": "1:7",
                    "fields": {"Name": "UnrelatedDelta"}
                }]
            }))
            .unwrap();
        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let pivot = [serde_json::json!({
            "sequence": 1,
            "kind": "PivotTo",
            "instance_id": "1:3",
            "player_id": "1:2",
            "root_id": "1:6",
            "received_sequence": 100,
            "cframe": {"$cframe": {"position": [140.0, 20.0, 0.0], "rotation": identity}}
        })];
        let frame = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &pivot, 1.05)
            .unwrap()
            .unwrap();
        assert!(
            (frame.position[0] - 140.0).abs() < 1e-3,
            "unrelated global delta 101 must not reject PivotTo stamped at teleport sequence 100; got {:?}",
            frame.position
        );
        assert_eq!(prediction.report()["accepted_pivots"], 1);
    }

    #[test]
    fn anchored_ineligible_ticks_reuse_cached_colliders_without_60hz_rebuild() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 11,
                "actions": [{
                    "sequence": 11, "kind": "set", "id": "1:6",
                    "fields": {"Anchored": true}
                }]
            }))
            .unwrap();
        assert!(prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .is_none());
        let builds_after_anchor = prediction.collider_builds;
        assert_eq!(builds_after_anchor, 1);

        for i in 1..=5u64 {
            world
                .apply_delta(&serde_json::json!({
                    "version": 1, "delta": true, "sequence": 11 + i,
                    "actions": [{
                        "sequence": 11 + i, "kind": "set", "id": "1:7",
                        "fields": {"Name": format!("Unrelated{i}")}
                    }]
                }))
                .unwrap();
            assert!(prediction
                .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0 + i as f64 * 0.016)
                .unwrap()
                .is_none());
        }
        assert_eq!(
            prediction.collider_builds, builds_after_anchor,
            "Anchored ticks at the same received pose must reuse CachedColliderSet within reuse window"
        );
    }

    fn make_session_record(packet_kind: u8, world_sequence: u64, actions: serde_json::Value) -> SessionRecord {
        SessionRecord {
            packet_kind,
            world_sequence,
            world_delta: rove_client_core::session::SessionDelta::from(serde_json::json!({
                "version": 1,
                "delta": true,
                "sequence": world_sequence,
                "actions": actions,
            })),
            events: Vec::new(),
            pings: Vec::new(),
            tags: Vec::new(),
            regions: Vec::new(),
            metadata: Vec::new(),
            property_changes: Vec::new(),
        }
    }

    #[test]
    fn reliable_cframe_followed_by_isr_in_same_tick_preserves_reliable_marker() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": [
                    {"sequence": 11, "kind": "set", "id": "1:4", "fields": {"AuthorityMode": 0}},
                    {
                        "sequence": 12, "kind": "create", "id": "1:10",
                        "node": {
                            "id": "1:10", "class_name": "Terrain", "parent": "1:4",
                            "properties": {"NetworkOwnerV3": 1}
                        }
                    },
                    {
                        "sequence": 13, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [0.0, 100.0, 0.0]}}}
                    }
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction.terrain_voxels_received = true;
        prediction.input_target = Some((100, 1));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 1);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(96.5));

        let reliable_actions = serde_json::json!([{
            "sequence": 14, "kind": "set", "id": "1:6",
            "fields": {"CFrame": {"$cframe": {"position": [60.0, 12.0, 0.0]}}}
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 14,
                "actions": reliable_actions
            }))
            .unwrap();
        prediction.observe_replication(&make_session_record(131, 14, reliable_actions));
        assert!(prediction.received_reliable_pose);

        // A valid ID_ISR ReplicationPV at the old Lobby arriving in the same tick
        // after a reliable CFrame teleport while ISR is quiet must not discard the
        // reliable CFrame teleport or leak stale decoded_velocities into ServerPose.
        let isr_actions = serde_json::json!([{
            "sequence": 15, "kind": "set", "id": "1:6",
            "fields": {"ReplicationPV": {
                "$cframe": {"position": [0.0, 100.0, 0.0]},
                "decoded_velocities": [[0.0, -5000.0, 0.0]]
            }}
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 15,
                "actions": isr_actions
            }))
            .unwrap();
        prediction.isr_step = Some(100);
        prediction.observe_replication(&make_session_record(161, 15, isr_actions));
        assert!(prediction.received_reliable_pose);

        prediction.input_target = Some((104, 2));
        let frame = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.016)
            .unwrap()
            .unwrap();
        assert!(!prediction.received_reliable_pose);
        assert!(
            (frame.position[0] - 60.0).abs() < 1e-3 && frame.position[1] < 20.0,
            "reliable CFrame teleport should win over same-tick stale ISR while ISR is quiet; got {:?}",
            frame.position
        );
        assert!(
            frame.velocity[1].abs() < 50.0,
            "reliable CFrame rescue must not inherit stale ReplicationPV decoded_velocities; got {:?}",
            frame.velocity
        );
        assert_eq!(prediction.collider_builds, 2);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(8.5));
    }

    #[test]
    fn unconfirmed_server_authority_isr_outlier_does_not_overwrite_terrain_floor_or_rebuild_colliders() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": [
                    {"sequence": 11, "kind": "set", "id": "1:4", "fields": {"AuthorityMode": 0}},
                    {
                        "sequence": 12, "kind": "create", "id": "1:10",
                        "node": {
                            "id": "1:10", "class_name": "Terrain", "parent": "1:4",
                            "properties": {"NetworkOwnerV3": 1}
                        }
                    },
                    {
                        "sequence": 13, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [0.0, 10.0, 0.0]}}}
                    }
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction.terrain_voxels_received = true;
        prediction.input_target = Some((100, 1));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 1);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(6.5));

        let outlier_actions = serde_json::json!([{
            "sequence": 14, "kind": "set", "id": "1:6",
            "fields": {"ReplicationPV": {"$cframe": {"position": [0.0, 200.0, 0.0]}}}
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 14,
                "actions": outlier_actions
            }))
            .unwrap();
        prediction.isr_step = Some(100);
        prediction.observe_replication(&make_session_record(161, 14, outlier_actions));
        prediction.input_target = Some((104, 2));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.016)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 1);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(6.5));

        // 4 confirming ISR poses at a new destination adopt the teleport, refresh
        // terrain_floor, and rebuild colliders before simulation on the confirmation tick.
        let mut seq = 14u64;
        let mut target_step = 104u32;
        for i in 0..4u32 {
            seq += 1;
            let actions = serde_json::json!([{
                "sequence": seq, "kind": "set", "id": "1:6",
                "fields": {"ReplicationPV": {"$cframe": {"position": [120.0, 40.0, 0.0]}}}
            }]);
            world
                .apply_delta(&serde_json::json!({
                    "version": 1, "delta": true, "sequence": seq,
                    "actions": actions
                }))
                .unwrap();
            prediction.isr_step = Some(target_step);
            prediction.observe_replication(&make_session_record(161, seq, actions));
            target_step = target_step.wrapping_add(4);
            prediction.input_target = Some((target_step, u64::from(i) + 3));
            prediction
                .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.032 + f64::from(i) * 0.016)
                .unwrap()
                .unwrap();
        }
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(36.5));
        assert_eq!(prediction.collider_builds, 2);
        assert!(prediction.cached_colliders.is_some());

        target_step = target_step.wrapping_add(4);
        prediction.input_target = Some((target_step, 7));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.12)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 2);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(36.5));
    }

    #[test]
    fn anchored_toggle_refreshes_terrain_floor_and_non_cframe_replication_does_not_mark_reliable() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": [
                    {"sequence": 11, "kind": "set", "id": "1:4", "fields": {"AuthorityMode": 0}},
                    {
                        "sequence": 12, "kind": "create", "id": "1:10",
                        "node": {
                            "id": "1:10", "class_name": "Terrain", "parent": "1:4",
                            "properties": {"NetworkOwnerV3": 1}
                        }
                    },
                    {
                        "sequence": 13, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [0.0, 100.0, 0.0]}}}
                    }
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction.terrain_voxels_received = true;
        prediction.input_target = Some((100, 1));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(96.5));

        let pv_only_131 = serde_json::json!([{
            "sequence": 14, "kind": "set", "id": "1:6",
            "fields": {"ReplicationPV": {"$cframe": {"position": [0.0, 100.0, 0.0]}}}
        }]);
        prediction.observe_replication(&make_session_record(131, 14, pv_only_131));
        assert!(!prediction.received_reliable_pose);
        let rm_131 = serde_json::json!([{"sequence": 15, "kind": "remove", "id": "1:6"}]);
        prediction.observe_replication(&make_session_record(131, 15, rm_131));
        assert!(!prediction.received_reliable_pose);

        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 17,
                "actions": [
                    {"sequence": 16, "kind": "set", "id": "1:6", "fields": {"Anchored": true}},
                    {"sequence": 17, "kind": "set", "id": "1:6", "fields": {"CFrame": {"$cframe": {"position": [0.0, 10.0, 0.0]}}}}
                ]
            }))
            .unwrap();
        assert!(prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.02)
            .unwrap()
            .is_none());
        assert_eq!(prediction.cached_world.as_ref().unwrap().received_pose_revision, 0);

        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 18,
                "actions": [{"sequence": 18, "kind": "set", "id": "1:6", "fields": {"Anchored": false}}]
            }))
            .unwrap();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.04)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(6.5));
        assert_eq!(prediction.cached_world.as_ref().unwrap().received_pose_revision, 0);
    }

    #[test]
    fn confirmed_high_to_low_isr_teleport_refreshes_floor_and_colliders_before_simulation() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": [
                    {"sequence": 11, "kind": "set", "id": "1:4", "fields": {"AuthorityMode": 0}},
                    {
                        "sequence": 12, "kind": "create", "id": "1:10",
                        "node": {
                            "id": "1:10", "class_name": "Terrain", "parent": "1:4",
                            "properties": {"NetworkOwnerV3": 1}
                        }
                    },
                    {
                        "sequence": 13, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [0.0, 100.0, 0.0]}}}
                    }
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction.terrain_voxels_received = true;
        prediction.input_target = Some((100, 1));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 1);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(96.5));

        let mut seq = 13u64;
        let mut target_step = 100u32;
        let mut tick = 1u64;
        let mut last_frame = None;
        for i in 0..4u32 {
            seq += 1;
            let actions = serde_json::json!([{
                "sequence": seq, "kind": "set", "id": "1:6",
                "fields": {"ReplicationPV": {"$cframe": {"position": [200.0, 10.0, 0.0]}}}
            }]);
            world
                .apply_delta(&serde_json::json!({
                    "version": 1, "delta": true, "sequence": seq,
                    "actions": actions
                }))
                .unwrap();
            prediction.isr_step = Some(target_step);
            prediction.observe_replication(&make_session_record(161, seq, actions));
            target_step = target_step.wrapping_add(4);
            tick += 1;
            prediction.input_target = Some((target_step, tick));
            last_frame = prediction
                .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.016 + f64::from(i) * 0.016)
                .unwrap();
        }
        let frame = last_frame.unwrap();
        assert!(
            frame.position[1] < 20.0,
            "high->low confirmed ISR teleport must not step against stale y=96.5 terrain_floor on confirmation tick; got {:?}",
            frame.position
        );
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(6.5));
        assert_eq!(prediction.collider_builds, 2);
    }

    #[test]
    fn ignored_reliable_cframe_during_active_isr_does_not_overwrite_terrain_floor_or_rebuild_colliders() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": [
                    {"sequence": 11, "kind": "set", "id": "1:4", "fields": {"AuthorityMode": 0}},
                    {
                        "sequence": 12, "kind": "create", "id": "1:10",
                        "node": {
                            "id": "1:10", "class_name": "Terrain", "parent": "1:4",
                            "properties": {"NetworkOwnerV3": 1}
                        }
                    },
                    {
                        "sequence": 13, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [0.0, 10.0, 0.0]}}}
                    }
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction.terrain_voxels_received = true;
        prediction.input_target = Some((100, 1));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 1);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(6.5));

        // Establish active ISR flow at y = 10.0 so ticks_since_isr < 30.
        let isr_actions = serde_json::json!([{
            "sequence": 14, "kind": "set", "id": "1:6",
            "fields": {"ReplicationPV": {"$cframe": {"position": [0.0, 10.0, 0.0]}}}
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 14,
                "actions": isr_actions
            }))
            .unwrap();
        prediction.isr_step = Some(100);
        prediction.observe_replication(&make_session_record(161, 14, isr_actions));
        prediction.input_target = Some((104, 2));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.016)
            .unwrap()
            .unwrap();

        // A reliable 131 CFrame at y = 100.0 while ISR is actively flowing is ignored by Rewind
        // and must NOT speculatively overwrite terrain_floor or rebuild colliders.
        let ignored_cframe = serde_json::json!([{
            "sequence": 15, "kind": "set", "id": "1:6",
            "fields": {"CFrame": {"$cframe": {"position": [0.0, 100.0, 0.0]}}}
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 15,
                "actions": ignored_cframe
            }))
            .unwrap();
        prediction.observe_replication(&make_session_record(131, 15, ignored_cframe));
        prediction.input_target = Some((108, 3));
        let frame = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.032)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(6.5));
        assert_eq!(prediction.collider_builds, 1);
        assert!(
            frame.position[1] < 20.0,
            "ignored 131 CFrame during active ISR must keep character near y=10; got {:?}",
            frame.position
        );
    }

    #[test]
    fn early_startup_teleport_without_input_target_and_first_step_none_refresh_terrain_floor() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": [
                    {"sequence": 11, "kind": "set", "id": "1:4", "fields": {"AuthorityMode": 0}},
                    {
                        "sequence": 12, "kind": "create", "id": "1:10",
                        "node": {
                            "id": "1:10", "class_name": "Terrain", "parent": "1:4",
                            "properties": {"NetworkOwnerV3": 1}
                        }
                    },
                    {
                        "sequence": 13, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [0.0, 100.0, 0.0]}}}
                    }
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction.terrain_voxels_received = true;
        // Tick 1 with input_target == None spawns at High Lobby (y=100).
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 1);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(96.5));

        // Tick 2: still input_target == None, reliable teleport arrives for Low Map (y=10).
        let map_tp = serde_json::json!([{
            "sequence": 14, "kind": "set", "id": "1:6",
            "fields": {"CFrame": {"$cframe": {"position": [40.0, 10.0, 0.0]}}}
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 14,
                "actions": map_tp
            }))
            .unwrap();
        prediction.observe_replication(&make_session_record(131, 14, map_tp));
        let frame = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.016)
            .unwrap()
            .unwrap();
        assert!((frame.position[1] - 10.0).abs() < 1e-3);
        assert_eq!(prediction.collider_builds, 2);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(6.5));

        // Tick 3: first tick where input_target transitions from None -> Some(...) concurrently
        // with another teleport back up to y=50 must trigger on_teleport inside Rewind::advance.
        let high_tp = serde_json::json!([{
            "sequence": 15, "kind": "set", "id": "1:6",
            "fields": {"CFrame": {"$cframe": {"position": [80.0, 50.0, 0.0]}}}
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 15,
                "actions": high_tp
            }))
            .unwrap();
        prediction.observe_replication(&make_session_record(131, 15, high_tp));
        prediction.input_target = Some((100, 1));
        let frame3 = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.032)
            .unwrap()
            .unwrap();
        assert!((frame3.position[1] - 50.0).abs() < 1e-3);
        assert_eq!(prediction.collider_builds, 3);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(46.5));
    }

    #[test]
    fn early_startup_unstepped_isr_jitter_avoids_collider_rebuild_and_transition_short_teleport_rebuilds() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": [
                    {"sequence": 11, "kind": "set", "id": "1:4", "fields": {"AuthorityMode": 0}},
                    {
                        "sequence": 12, "kind": "create", "id": "1:10",
                        "node": {
                            "id": "1:10", "class_name": "Terrain", "parent": "1:4",
                            "properties": {"NetworkOwnerV3": 1}
                        }
                    },
                    {
                        "sequence": 13, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [0.0, 100.0, 0.0]}}}
                    }
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction.terrain_voxels_received = true;
        // Tick 1 with input_target == None spawns at y=100.
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 1);
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, y, _)| *y), Some(96.5));

        // Three un-stepped 161 ISR packets (isr_step == None, small jitter) must NOT trigger
        // on_teleport or rebuild colliders on every tick.
        for i in 1..=3u64 {
            let seq = 13 + i;
            let actions = serde_json::json!([{
                "sequence": seq, "kind": "set", "id": "1:6",
                "fields": {"ReplicationPV": {"$cframe": {"position": [0.05 * i as f64, 100.0, 0.0]}}}
            }]);
            world
                .apply_delta(&serde_json::json!({
                    "version": 1, "delta": true, "sequence": seq,
                    "actions": actions
                }))
                .unwrap();
            prediction.isr_step = None;
            prediction.observe_replication(&make_session_record(161, seq, actions));
            prediction
                .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0 + 0.016 * i as f64)
                .unwrap()
                .unwrap();
            assert_eq!(prediction.collider_builds, 1);
        }

        // Next tick: input_target transitions None -> Some concurrently with a short (3.0-stud)
        // reliable 131 CFrame teleport; must trigger on_teleport and refresh terrain_floor.
        let short_tp = serde_json::json!([{
            "sequence": 17, "kind": "set", "id": "1:6",
            "fields": {"CFrame": {"$cframe": {"position": [3.0, 100.0, 0.0]}}}
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 17,
                "actions": short_tp
            }))
            .unwrap();
        prediction.observe_replication(&make_session_record(131, 17, short_tp));
        prediction.input_target = Some((100, 1));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.064)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 2);
        assert_eq!(
            prediction.terrain_floor.as_ref().map(|(_, _, _, origin)| *origin),
            Some([3.0, 100.0, 0.0])
        );
    }

    #[test]
    fn input_target_none_rejects_excessive_server_velocity() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": [
                    {"sequence": 11, "kind": "set", "id": "1:4", "fields": {"AuthorityMode": 0}},
                    {
                        "sequence": 13, "kind": "set", "id": "1:6",
                        "fields": {"CFrame": {"$cframe": {"position": [0.0, 10.0, 0.0]}}}
                    }
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();

        let bad_isr = serde_json::json!([{
            "sequence": 14, "kind": "set", "id": "1:6",
            "fields": {
                "ReplicationPV": {
                    "$cframe": {"position": [100.0, 100.0, 0.0]},
                    "decoded_velocities": [[0.0, -5000.0, 0.0]]
                },
                "AssemblyLinearVelocity": {"$vector3": [0.0, -5000.0, 0.0]}
            }
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 14,
                "actions": bad_isr
            }))
            .unwrap();
        prediction.isr_step = None;
        prediction.observe_replication(&make_session_record(161, 14, bad_isr));
        let frame = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.016)
            .unwrap()
            .unwrap();
        assert!((frame.position[0]).abs() < 1e-3);
        assert!((frame.position[1] - 10.0).abs() < 1e-3);
        assert_eq!(prediction.rewind.report()["rejected_poses"], 1);
    }

    #[test]
    fn same_batch_fresh_pivot_then_stale_pivot_applies_fresh_and_rejects_only_stale() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();

        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 15,
                "actions": [{
                    "sequence": 15, "kind": "set", "id": "1:6",
                    "fields": {"CFrame": {"$cframe": {"position": [100.0, 20.0, 0.0]}}}
                }]
            }))
            .unwrap();

        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let batch = [
            serde_json::json!({
                "sequence": 1,
                "kind": "PivotTo",
                "instance_id": "1:3",
                "player_id": "1:2",
                "root_id": "1:6",
                "received_sequence": 15,
                "cframe": {"$cframe": {"position": [250.0, 20.0, 0.0], "rotation": identity}}
            }),
            serde_json::json!({
                "sequence": 2,
                "kind": "PivotTo",
                "instance_id": "1:3",
                "player_id": "1:2",
                "root_id": "1:6",
                "received_sequence": 14,
                "cframe": {"$cframe": {"position": [-999.0, 20.0, 0.0], "rotation": identity}}
            }),
        ];
        let frame = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &batch, 1.05)
            .unwrap()
            .unwrap();
        assert!(
            (frame.position[0] - 250.0).abs() < 1e-3,
            "fresh PivotTo must apply even when followed by a stale PivotTo in the same batch; got {:?}",
            frame.position
        );
        assert_eq!(prediction.report()["accepted_pivots"], 1);
        assert_eq!(prediction.report()["rejected_intents"], 1);
    }

    #[test]
    fn rebind_resets_received_pose_revision_so_new_character_pivot_is_accepted() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();

        let respawn_actions = serde_json::json!([
            {
                "sequence": 52, "kind": "create", "id": "1:20",
                "node": {"id": "1:20", "class_name": "Model", "parent": "1:4", "properties": {"PrimaryPart": {"$ref": "1:22"}}}
            },
            {
                "sequence": 53, "kind": "create", "id": "1:21",
                "node": {"id": "1:21", "class_name": "Humanoid", "parent": "1:20", "properties": {"WalkSpeed": 16.0}}
            },
            {
                "sequence": 54, "kind": "create", "id": "1:22",
                "node": {
                    "id": "1:22", "class_name": "Part", "name": "HumanoidRootPart", "parent": "1:20",
                    "properties": {
                        "CFrame": {"$cframe": {"position": [10.0, 20.0, 0.0]}},
                        "Size": {"$vector3": [2.0, 4.0, 2.0]},
                        "Anchored": false,
                        "NetworkOwnerV3": 7,
                        "AssemblyRootPart": {"$ref": "1:22"}
                    }
                }
            },
            {"sequence": 55, "kind": "set", "id": "1:2", "fields": {"Character": {"$ref": "1:20"}}}
        ]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 55,
                "actions": respawn_actions
            }))
            .unwrap();
        prediction.observe_replication(&make_session_record(131, 55, respawn_actions));

        let old_root_remove = serde_json::json!([
            {"sequence": 56, "kind": "remove", "id": "1:6"}
        ]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 56,
                "actions": old_root_remove
            }))
            .unwrap();
        prediction.observe_replication(&make_session_record(131, 56, old_root_remove));
        assert_eq!(prediction.received_pose_revision, 56);

        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let pivot = [serde_json::json!({
            "sequence": 1,
            "kind": "PivotTo",
            "instance_id": "1:20",
            "player_id": "1:2",
            "root_id": "1:22",
            "received_sequence": 55,
            "cframe": {"$cframe": {"position": [80.0, 20.0, 0.0], "rotation": identity}}
        })];
        let frame = prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &pivot, 1.05)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.received_pose_revision, 0);
        assert_eq!(prediction.received_velocity_revision, 0);
        assert!(
            (frame.position[0] - 80.0).abs() < 1e-3,
            "rebind must clear old root1 pose revision so char2 PivotTo at seq 55 is accepted; got {:?}",
            frame.position
        );
        assert_eq!(prediction.report()["accepted_pivots"], 1);
        assert_eq!(prediction.report()["rejected_intents"], 0);
    }

    #[test]
    fn server_authority_routine_isr_does_not_reject_script_pivot_to() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 11,
                "actions": [
                    {"sequence": 11, "kind": "set", "id": "1:4", "fields": {"AuthorityMode": 0}}
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();

        // A routine 161 ReplicationPV packet commits at sequence 20 after a
        // script observed the world at sequence 11 and queued PivotTo.
        let isr_actions = serde_json::json!([{
            "sequence": 20, "kind": "set", "id": "1:6",
            "fields": {
                "ReplicationPV": {
                    "position": [0.1, 10.0, 0.0],
                    "velocity": [0.0, 0.0, 0.0],
                    "orientation": [0.0, 0.0, 0.0, 1.0]
                }
            }
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 20,
                "actions": isr_actions
            }))
            .unwrap();
        prediction.observe_replication(&make_session_record(161, 20, isr_actions));

        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let pivot = [serde_json::json!({
            "sequence": 1,
            "kind": "PivotTo",
            "instance_id": "1:3",
            "player_id": "1:2",
            "root_id": "1:6",
            "received_sequence": 11,
            "cframe": {"$cframe": {"position": [80.0, 20.0, 0.0], "rotation": identity}}
        })];
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &pivot, 1.016)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.report()["accepted_pivots"], 1);
        assert_eq!(prediction.report()["rejected_intents"], 0);
    }

    #[test]
    fn world_cache_invalidates_on_terrain_arrival_and_eligibility_bounce() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 12,
                "actions": [
                    {"sequence": 11, "kind": "set", "id": "1:4", "fields": {"AuthorityMode": 0}},
                    {"sequence": 12, "kind": "set", "id": "1:6", "fields": {"CFrame": {"$cframe": {"position": [0.0, 100.0, 0.0]}}}}
                ]
            }))
            .unwrap();
        let mut prediction = LocalPrediction::default();
        prediction.input_target = Some((100, 1));
        // Tick 1: cached_world populated before terrain voxels arrive.
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert!(prediction.terrain_floor.is_none());

        // Cluster packet arrives without advancing world_sequence: world_cache_hit must miss
        // and build terrain_floor at 100.0 - 3.5 = 96.5.
        prediction.terrain_voxels_received = true;
        prediction.input_target = Some((101, 2));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.016)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, top, _)| *top), Some(96.5));

        // Teleport to y=10 while streaming_region_confirmed temporarily drops false -> true
        // at the same world_sequence: terrain_floor must refresh to 10.0 - 3.5 = 6.5.
        let teleport_actions = serde_json::json!([{
            "sequence": 13, "kind": "set", "id": "1:6",
            "fields": {
                "CFrame": {"$cframe": {"position": [0.0, 10.0, 0.0]}}
            }
        }]);
        world
            .apply_delta(&serde_json::json!({
                "version": 1, "delta": true, "sequence": 13,
                "actions": teleport_actions
            }))
            .unwrap();
        prediction.input_target = Some((102, 3));
        assert!(prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, false, &[], 1.032)
            .unwrap()
            .is_none());
        prediction.input_target = Some((103, 4));
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.048)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.terrain_floor.as_ref().map(|(_, _, top, _)| *top), Some(6.5));
    }
}
