//! The local character's Humanoid controller: floor sensing, walking, jumping,
//! climbing and the Humanoid state machine, against a [`CollisionWorld`].
//!
//! The model is Roblox's classic Humanoid:
//! - The root part and the body above it collide (a column of spheres around
//!   the root's vertical axis, up to the head). The legs do not: the Humanoid
//!   holds the root `HipHeight` (R6: the leg length) above the floor it finds with
//!   rays cast down from the root. So any ledge lower than the hip height is
//!   stepped onto, and anything taller stops the body.
//! - A floor counts only if its normal is within `MaxSlopeAngle` of up.
//! - While grounded the root follows the floor up at once (step-up) and down
//!   with gravity as long as the floor stays within [`GROUND_SNAP`] below the
//!   legs (stairs and ramps down keep Running).
//! - Horizontal velocity takes the move direction times WalkSpeed, on the
//!   ground and in the air (Roblox's Humanoid has full air control).
//! - States: Running, Jumping (until the body leaves its floor's range),
//!   Freefall, Landed (the touchdown step, then Running), Climbing (TrussParts),
//!   Seated, PlatformStanding, and states forced from outside (ChangeState,
//!   Dead, ...). Every change is logged in order (`take_transitions`) so none is
//!   lost between the simulation and Lua.
//!
//! The step is deterministic and only reads its inputs, so it can be replayed
//! (prediction/reconcile) from any saved [`Motion`].

use crate::collision_world::{CollisionWorld, Vec3};

pub(crate) const JUMPING: u8 = 3;
pub(crate) const SWIMMING: u8 = 4;
pub(crate) const FREEFALL: u8 = 5;
pub(crate) const LANDED: u8 = 7;
pub(crate) const RUNNING: u8 = 8;
pub(crate) const CLIMBING: u8 = 12;
pub(crate) const SEATED: u8 = 13;
pub(crate) const PLATFORM_STANDING: u8 = 14;

/// How far below the legs a floor still holds a grounded Humanoid (it then
/// follows the floor down instead of entering Freefall).
pub(crate) const GROUND_SNAP: f64 = 1.5;
/// Extra reach of the floor rays for an airborne body (touchdown tolerance).
const LAND_TOLERANCE: f64 = 0.05;
/// Height of the head above the root part's top (R6: Head 1 stud on a
/// 2-stud Torso level with the root; R15's head top is ~1 stud above the root too).
pub(crate) const HEAD_ABOVE_ROOT: f64 = 1.0;
/// Climb speed as a fraction of WalkSpeed (Roblox: 0.7).
pub(crate) const CLIMB_SPEED_FACTOR: f64 = 0.7;
/// Velocity cap, as Rove's stepper had.
pub(crate) const TERMINAL_SPEED: f64 = 512.0;
/// Roblox's default MaxSlopeAngle (degrees).
pub(crate) const DEFAULT_MAX_SLOPE_ANGLE: f64 = 89.0;

/// The character's collision dimensions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Dimensions {
    /// Root part half size (x, y, z), unrotated.
    pub root_half: Vec3,
    /// Distance from the root's bottom to the floor while standing
    /// (HipHeight; R6 adds the leg length).
    pub leg: f64,
}

/// The per-step settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Params {
    pub walk_speed: f64,
    pub gravity: f64,
    /// cos(MaxSlopeAngle): a floor whose normal's Y is below this is too steep.
    pub max_slope_cos: f64,
}

impl Params {
    pub(crate) fn new(walk_speed: f64, gravity: f64, max_slope_angle_degrees: f64) -> Self {
        let angle = if max_slope_angle_degrees.is_finite() { max_slope_angle_degrees.clamp(0.0, 89.9) } else { DEFAULT_MAX_SLOPE_ANGLE };
        Self { walk_speed, gravity, max_slope_cos: angle.to_radians().cos() }
    }
}

/// What drives one step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Input {
    /// Horizontal move direction, length <= 1.
    pub move_dir: Vec3,
    /// Whether the move input may move the body (not Seated / PlatformStand).
    pub may_walk: bool,
    /// A state held from outside (ChangeState, received state, Sit,
    /// PlatformStand, Dead ...). The controller keeps it and only moves the body.
    pub forced: Option<u8>,
    /// A velocity set by a body mover: it replaces walking and gravity.
    pub mover_velocity: Option<Vec3>,
    /// Flying: no gravity.
    pub no_gravity: bool,
    /// Physics state / velocity written by a script: keep the velocity this step.
    pub keep_velocity: bool,
    /// Horizontal facing (unit x, z) of the root, for climbing.
    pub facing: [f64; 2],
    /// A level floor known from elsewhere (server-authority prediction: the
    /// height and x, z where the server last stood the character, and the
    /// half width it covers). It counts like any other floor under the root.
    pub floor_hint: Option<(f64, [f64; 2], f64)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Floor {
    pub height: f64,
    pub normal: Vec3,
    pub collider: u32,
}

/// The controller's own state; `Clone` so a predictor can save and replay it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Motion {
    pub position: Vec3,
    pub velocity: Vec3,
    pub state: u8,
    pub grounded: bool,
    pub floor: Option<Floor>,
    /// Ground contacts (touchdowns and supported steps) in the last call.
    pub contacts: usize,
    transitions: Vec<u8>,
    /// The body is sliding on a surface too steep to stand on: the Humanoid's
    /// walk control does not hold it there.
    sliding: bool,
}

const MAX_TRANSITIONS: usize = 64;

impl Motion {
    pub(crate) fn new(position: Vec3, velocity: Vec3, grounded: bool) -> Self {
        Self {
            position,
            velocity,
            state: if grounded { RUNNING } else { FREEFALL },
            grounded,
            floor: None,
            contacts: 0,
            transitions: Vec::new(),
            sliding: false,
        }
    }

    fn set_state(&mut self, state: u8) {
        if self.state != state {
            self.state = state;
            if self.transitions.len() >= MAX_TRANSITIONS {
                self.transitions.remove(0);
            }
            self.transitions.push(state);
        }
    }

    /// State changes since the last call, oldest first.
    pub(crate) fn take_transitions(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.transitions)
    }

    /// Jump at `speed` if the Humanoid can (standing, landed, climbing, seated,
    /// or settling onto a floor within 2.5 studs after a spawn or a short drop):
    /// the take-off velocity applies at once and the state becomes Jumping.
    pub(crate) fn request_jump(&mut self, world: &CollisionWorld, dims: &Dimensions, params: &Params, speed: f64, scratch: &mut Vec<u32>) -> bool {
        let can = match self.state {
            RUNNING | LANDED | CLIMBING | SEATED | SWIMMING => true,
            FREEFALL => {
                self.velocity[1] <= 0.0
                    && probe_floor(world, self.position, dims, params, dims.leg + 2.5, scratch).is_some()
            }
            _ => false,
        };
        if can {
            self.jump(speed);
        }
        can
    }

    /// Take off at `speed` now (the caller decided the Humanoid may jump).
    pub(crate) fn jump(&mut self, speed: f64) {
        self.velocity[1] = speed;
        self.grounded = false;
        self.floor = None;
        self.set_state(JUMPING);
    }

    /// One fixed step of `dt` seconds.
    pub(crate) fn step(&mut self, world: &CollisionWorld, dims: &Dimensions, params: &Params, input: &Input, dt: f64, scratch: &mut Vec<u32>) {
        if let Some(state) = input.forced {
            self.set_state(state);
        }
        let forced = input.forced.is_some();
        let gravity = if input.no_gravity || input.mover_velocity.is_some() { 0.0 } else { params.gravity };
        let was_grounded = self.grounded;
        let mut v = self.velocity;

        // Floor under the root.
        let rising = v[1] > 1e-6 && !was_grounded;
        let reach = dims.leg + if was_grounded { GROUND_SNAP } else { LAND_TOLERANCE } + (-v[1]).max(0.0) * dt;
        let mut floor = if rising { None } else { probe_floor(world, self.position, dims, params, reach, scratch) };
        if let Some((top, xz, half)) = input.floor_hint.filter(|_| !rising) {
            let bottom = self.position[1] - dims.root_half[1];
            let inside = (self.position[0] - xz[0]).abs() <= half && (self.position[2] - xz[1]).abs() <= half;
            // Under the root (a step up at most) and within the floor rays' reach.
            let reachable = top <= self.position[1] && bottom - dims.leg - top <= reach - dims.leg;
            if top.is_finite() && inside && reachable && floor.is_none_or(|f| top > f.height) {
                floor = Some(Floor { height: top, normal: [0.0, 1.0, 0.0], collider: u32::MAX });
            }
        }
        let bottom = self.position[1] - dims.root_half[1];

        // Climbing: a truss in front of the body, pushed toward.
        let climb = (!forced && input.mover_velocity.is_none())
            .then(|| truss_ahead(world, self.position, dims, input, self.state == CLIMBING, scratch))
            .flatten();

        // Horizontal control.
        if let Some(mv) = input.mover_velocity {
            v = mv;
        } else if !input.keep_velocity && !self.sliding {
            let speed = if input.may_walk { params.walk_speed } else { 0.0 };
            let walk = matches!(self.state, RUNNING | LANDED | JUMPING | FREEFALL | CLIMBING | SWIMMING | SEATED | PLATFORM_STANDING)
                || !forced;
            if walk {
                v[0] = input.move_dir[0] * speed;
                v[2] = input.move_dir[2] * speed;
            }
        }

        let mut grounded = false;
        let mut target_y = None;
        // Vertical speed at the start of an airborne step (exact ballistic move).
        let mut airborne_vy = None;
        if let Some(floor) = floor {
            let gap = bottom - (floor.height + dims.leg);
            // Airborne: touch down when this step's fall reaches the floor.
            let gap = if was_grounded { gap } else { gap + v[1].min(0.0) * dt };
            let limit = if was_grounded { GROUND_SNAP } else { LAND_TOLERANCE };
            if gap <= limit && (was_grounded || v[1] <= 1e-6) {
                grounded = true;
                target_y = Some(floor.height + dims.leg + dims.root_half[1]);
            }
        }

        // Climbing down onto a floor ends the climb.
        let climb = climb.filter(|n| !(grounded && -(input.move_dir[0] * n[0] + input.move_dir[2] * n[2]) <= 0.0));
        if let Some(climb_normal) = climb {
            // Up the truss at 0.7 WalkSpeed while pushing toward it, down while
            // pulling away; it hangs on without input.
            let toward = -(input.move_dir[0] * climb_normal[0] + input.move_dir[2] * climb_normal[2]);
            v[1] = if input.may_walk { toward * params.walk_speed * CLIMB_SPEED_FACTOR } else { 0.0 };
            // It stays on the truss: no motion to or from it, only along it.
            let along = v[0] * climb_normal[0] + v[2] * climb_normal[2];
            v[0] -= along * climb_normal[0];
            v[2] -= along * climb_normal[2];
            if !forced {
                self.set_state(CLIMBING);
            }
            grounded = false;
            target_y = None;
        } else if grounded {
            if input.mover_velocity.is_none() {
                v[1] = 0.0;
                if !forced {
                    if self.state == FREEFALL || self.state == JUMPING {
                        self.set_state(LANDED);
                    } else if self.state != RUNNING {
                        self.set_state(RUNNING);
                    }
                }
            }
        } else {
            airborne_vy = Some(v[1]);
            if !input.keep_velocity || gravity > 0.0 {
                v[1] = (v[1] - gravity * dt).max(-TERMINAL_SPEED);
            }
            if !forced {
                // Jumping lasts until the body rises out of its floor's range
                // (~30 ms at JumpPower 50): real clients' Jumping and Freefall
                // reach the server in the same packet (NDS, 2 Dec 2026: median
                // 1 ms apart, 90% within 74 ms; Crossroads' server: median 18 ms,
                // 90% within 43 ms).
                let leaving = self.state == JUMPING
                    && v[1] > 0.0
                    && probe_floor(world, self.position, dims, params, dims.leg + GROUND_SNAP, scratch).is_some();
                if !leaving {
                    self.set_state(FREEFALL);
                }
            }
        }
        for c in &mut v {
            *c = c.clamp(-TERMINAL_SPEED * 4.0, TERMINAL_SPEED * 4.0);
        }

        // Move.
        let vy_move = airborne_vy.map_or(v[1], |vy0| (vy0 + v[1]) * 0.5);
        let mut p = [self.position[0] + v[0] * dt, self.position[1] + vy_move * dt, self.position[2] + v[2] * dt];
        if let Some(y) = target_y {
            if self.position[1] <= y || !was_grounded {
                // Touchdown, step up or standing: the root sits at hip height.
                // Walking up a ramp it reports the climb rate as its velocity.
                p[1] = y;
                v[1] = if was_grounded {
                    ((y - self.position[1]) / dt).clamp(0.0, params.walk_speed * 2.0)
                } else {
                    0.0
                };
            } else {
                // Above the floor (stairs and ramps down): follow it down with gravity.
                let fall = (self.velocity[1].min(0.0) - params.gravity * dt).max(-TERMINAL_SPEED);
                p[1] = (self.position[1] + fall * dt).max(y);
                v[1] = if p[1] > y { fall } else { 0.0 };
            }
        }
        let (resolved, landed_on_body, steep) = resolve_body(world, p, &mut v, dims, params, grounded, scratch);
        p = resolved;
        self.sliding = steep && !grounded && !landed_on_body && climb.is_none();
        if landed_on_body && !grounded && v[1] <= 0.0 && climb.is_none() {
            // The root itself rests on a walkable surface (a ledge edge the rays miss).
            grounded = true;
            if !forced && (self.state == FREEFALL || self.state == JUMPING) {
                self.set_state(LANDED);
            }
        }
        if grounded && !was_grounded {
            self.contacts += 1;
        }
        self.position = p;
        self.velocity = v;
        self.grounded = grounded;
        self.floor = if grounded { floor } else { None };
    }
}

/// Fixed 240 Hz steps with a bounded catch-up, as Rove's stepper had.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Stepper {
    pub gravity: f64,
    pub step_seconds: f64,
    pub max_catch_up_steps: usize,
    accumulator: f64,
}

pub(crate) struct StepClock {
    pub fixed_steps: usize,
    pub simulated_seconds: f64,
    /// Whole steps discarded beyond the catch-up cap.
    pub dropped_seconds: f64,
}

impl Stepper {
    pub(crate) fn new(gravity: f64) -> Self {
        Self { gravity, step_seconds: 1.0 / 240.0, max_catch_up_steps: 64, accumulator: 0.0 }
    }

    /// Whole steps due after `frame_seconds` more time.
    pub(crate) fn advance(&mut self, frame_seconds: f64) -> StepClock {
        self.accumulator += frame_seconds.max(0.0);
        let available = ((self.accumulator + 1e-12) / self.step_seconds).floor() as usize;
        let fixed_steps = available.min(self.max_catch_up_steps);
        let simulated_seconds = fixed_steps as f64 * self.step_seconds;
        self.accumulator = (self.accumulator - simulated_seconds).max(0.0);
        let mut dropped_seconds = 0.0;
        if self.accumulator + 1e-12 >= self.step_seconds {
            dropped_seconds = ((self.accumulator + 1e-12) / self.step_seconds).floor() * self.step_seconds;
            self.accumulator = (self.accumulator - dropped_seconds).max(0.0);
        }
        StepClock { fixed_steps, simulated_seconds, dropped_seconds }
    }
}

/// Highest walkable floor hit by the rays under the root (centre first, then
/// the footprint's corners for edges), within `reach` below the root's bottom.
pub(crate) fn probe_floor(world: &CollisionWorld, position: Vec3, dims: &Dimensions, params: &Params, reach: f64, scratch: &mut Vec<u32>) -> Option<Floor> {
    let length = dims.root_half[1] + reach.max(0.0);
    let cast = |dx: f64, dz: f64, scratch: &mut Vec<u32>| {
        world
            .raycast([position[0] + dx, position[1], position[2] + dz], [0.0, -1.0, 0.0], length, scratch)
            .filter(|hit| hit.normal[1] >= params.max_slope_cos)
            .map(|hit| Floor { height: hit.position[1], normal: hit.normal, collider: hit.collider })
    };
    if let Some(center) = cast(0.0, 0.0, scratch) {
        return Some(center);
    }
    let (hx, hz) = (dims.root_half[0] * 0.9, dims.root_half[2] * 0.9);
    let mut best: Option<Floor> = None;
    for (dx, dz) in [(hx, hz), (hx, -hz), (-hx, hz), (-hx, -hz)] {
        if let Some(hit) = cast(dx, dz, scratch) {
            if best.is_none_or(|b| hit.height > b.height) {
                best = Some(hit);
            }
        }
    }
    best
}

fn body_radius(dims: &Dimensions) -> f64 {
    ((dims.root_half[0] + dims.root_half[2]) * 0.5).clamp(0.25, 4.0).min(dims.root_half[1].max(0.25))
}

/// Sphere centres along the body (root bottom to head top).
fn body_spheres(p: Vec3, dims: &Dimensions) -> ([f64; 8], usize, f64) {
    let r = body_radius(dims);
    let bottom = p[1] - dims.root_half[1] + r;
    let top = (p[1] + dims.root_half[1] + HEAD_ABOVE_ROOT - r).max(bottom);
    let count = (((top - bottom) / r).ceil() as usize + 1).clamp(1, 8);
    let mut ys = [0.0; 8];
    for (i, y) in ys.iter_mut().enumerate().take(count) {
        *y = if count == 1 { bottom } else { bottom + (top - bottom) * i as f64 / (count - 1) as f64 };
    }
    (ys, count, r)
}

/// Push the body out of the world; removes velocity into each contact.
/// Returns the new position, whether the body rests on a walkable surface and
/// whether it touched one too steep to stand on.
fn resolve_body(world: &CollisionWorld, mut p: Vec3, v: &mut Vec3, dims: &Dimensions, params: &Params, grounded: bool, scratch: &mut Vec<u32>) -> (Vec3, bool, bool) {
    let mut supported = false;
    let mut steep = false;
    for _ in 0..4 {
        let (ys, count, r) = body_spheres(p, dims);
        let mut moved = false;
        for &y in &ys[..count] {
            let center = [p[0], y, p[2]];
            if let Some(contact) = world.sphere_contact(center, r, scratch) {
                let mut n = contact.normal;
                // The root is a flat-bottomed box: a walkable surface right under
                // it holds it up. Edges and steep faces met while walking only stop
                // it (no climbing over a ledge taller than the hip); in the air
                // the body slides off them.
                let walkable = n[1] >= params.max_slope_cos;
                if walkable && n[1] >= 0.7 && y == ys[0] {
                    supported = true;
                } else if !walkable && n[1] >= 0.3 && !grounded {
                    steep = true;
                } else if n[1] > -0.7 && (grounded || n[1].abs() < 0.3) {
                    let h = (n[0] * n[0] + n[2] * n[2]).sqrt();
                    if h > 1e-9 {
                        n = [n[0] / h, 0.0, n[2] / h];
                    }
                }
                let depth = contact.depth.min(r * 2.0) + 1e-6;
                p[0] += n[0] * depth;
                p[1] += n[1] * depth;
                p[2] += n[2] * depth;
                let into = v[0] * n[0] + v[1] * n[1] + v[2] * n[2];
                if into < 0.0 {
                    v[0] -= into * n[0];
                    v[1] -= into * n[1];
                    v[2] -= into * n[2];
                }
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }
    (p, supported, steep)
}

/// Rays up the body in front of it, this far apart (studs).
const LADDER_RAY_SPACING: f64 = 0.25;
/// Gaps between rungs a Humanoid climbs (studs). Real players in Natural
/// Disaster Survival (2 Dec 2026) climbed ladders of 1x1 rungs with 1-stud gaps
/// (and some 2-stud gaps); a single missed ray (0.25) is a seam, not a gap.
pub(crate) const LADDER_MAX_GAP: f64 = 2.0;
const LADDER_MIN_GAP: f64 = 0.3;

/// What is in front of the body, from forward rays from the feet to the head:
/// a TrussPart's normal, the first surface's normal, and the smallest gap
/// (studs) between two hits.
pub(crate) fn ladder_profile(world: &CollisionWorld, p: Vec3, dims: &Dimensions, dir: Vec3, scratch: &mut Vec<u32>) -> (Option<Vec3>, Option<Vec3>, Option<f64>) {
    let reach = body_radius(dims) + 0.75;
    let foot = p[1] - dims.root_half[1] - dims.leg;
    let top = p[1] + dims.root_half[1] + HEAD_ABOVE_ROOT;
    let count = (((top - foot) / LADDER_RAY_SPACING).floor() as usize).clamp(2, 64);
    let mut truss = None;
    let mut surface = None;
    let mut seen_hit = false;
    let mut gap_start: Option<f64> = None;
    let mut min_gap: Option<f64> = None;
    for i in 0..count {
        let y = foot + LADDER_RAY_SPACING * (i as f64 + 0.5);
        let hit = world
            .raycast([p[0], y, p[2]], dir, reach, scratch)
            .filter(|hit| hit.normal[1].abs() < 0.5);
        match hit {
            Some(hit) => {
                if world.collider(hit.collider).climbable {
                    truss.get_or_insert(hit.normal);
                }
                if let Some(start) = gap_start.take() {
                    let gap = y - start;
                    if gap > LADDER_MIN_GAP {
                        min_gap = Some(min_gap.map_or(gap, |g: f64| g.min(gap)));
                    }
                }
                seen_hit = true;
                surface.get_or_insert(hit.normal);
            }
            None => {
                if seen_hit && gap_start.is_none() {
                    gap_start = Some(y);
                }
            }
        }
    }
    (truss, surface, min_gap)
}

/// A climbable surface's normal in front of the body: a TrussPart, or hits
/// separated by short gaps (ladder rungs).
pub(crate) fn ladder_ahead(world: &CollisionWorld, p: Vec3, dims: &Dimensions, dir: Vec3, scratch: &mut Vec<u32>) -> Option<Vec3> {
    let (truss, surface, gap) = ladder_profile(world, p, dims, dir, scratch);
    truss.or(surface.filter(|_| gap.is_some_and(|g| g <= LADDER_MAX_GAP + 1e-9)))
}

/// The outward normal of a climbable surface (a TrussPart, or rungs like a
/// ladder) right in front of the body, when the Humanoid climbs it.
fn truss_ahead(world: &CollisionWorld, p: Vec3, dims: &Dimensions, input: &Input, climbing: bool, scratch: &mut Vec<u32>) -> Option<Vec3> {
    let mv = [input.move_dir[0], 0.0, input.move_dir[2]];
    let len = (mv[0] * mv[0] + mv[2] * mv[2]).sqrt();
    // A climbing Humanoid faces what it climbs; otherwise it must walk into it.
    let dir = if len > 1e-3 && !climbing { [mv[0] / len, 0.0, mv[2] / len] } else { [input.facing[0], 0.0, input.facing[1]] };
    if !dir.iter().all(|v| v.is_finite()) || dir[0] == 0.0 && dir[2] == 0.0 {
        return None;
    }
    if !climbing && len <= 1e-3 {
        return None;
    }
    let normal = ladder_ahead(world, p, dims, dir, scratch)?;
    let toward = -(mv[0] * normal[0] + mv[2] * normal[2]);
    (climbing || toward > 0.2).then_some(normal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collision_world::{Collider, ShapeKind};
    const DEAD: u8 = 15;
    const I: [f64; 9] = [1., 0., 0., 0., 1., 0., 0., 0., 1.];
    const DT: f64 = 1.0 / 240.0;

    fn r15() -> Dimensions {
        Dimensions { root_half: [1.0, 1.0, 0.5], leg: 2.0 }
    }
    fn params() -> Params {
        Params::new(16.0, 196.2, DEFAULT_MAX_SLOPE_ANGLE)
    }
    fn input(dir: Vec3) -> Input {
        Input { move_dir: dir, may_walk: true, forced: None, mover_velocity: None, no_gravity: false, keep_velocity: false, facing: [0.0, -1.0], floor_hint: None }
    }
    fn block(center: Vec3, size: Vec3) -> Collider {
        Collider::new(ShapeKind::Block, center, I, size, false).unwrap()
    }
    fn floor_world(extra: Vec<Collider>) -> CollisionWorld {
        let mut c = vec![block([0.0, -0.5, 0.0], [400.0, 1.0, 400.0])];
        c.extend(extra);
        CollisionWorld::new(c)
    }
    fn run(world: &CollisionWorld, m: &mut Motion, inp: Input, seconds: f64) -> Vec<u8> {
        let mut s = Vec::new();
        let mut states = Vec::new();
        for _ in 0..(seconds / DT).round() as usize {
            m.step(world, &r15(), &params(), &inp, DT, &mut s);
            states.extend(m.take_transitions());
        }
        states
    }

    #[test]
    fn stands_at_hip_height_and_walks_at_walk_speed() {
        let world = floor_world(vec![]);
        let mut m = Motion::new([0.0, 3.0, 0.0], [0.0; 3], true);
        run(&world, &mut m, input([0.0; 3]), 0.2);
        assert!((m.position[1] - 3.0).abs() < 1e-9 && m.grounded && m.state == RUNNING);
        run(&world, &mut m, input([1.0, 0.0, 0.0]), 1.0);
        assert!((m.position[0] - 16.0).abs() < 0.1, "{:?}", m.position);
        assert!((m.position[1] - 3.0).abs() < 1e-9);
    }

    #[test]
    fn jump_reports_jumping_freefall_landed_running_in_order() {
        let world = floor_world(vec![]);
        let mut m = Motion::new([0.0, 3.0, 0.0], [0.0; 3], true);
        let mut s = Vec::new();
        run(&world, &mut m, input([0.0; 3]), 0.1);
        assert!(m.request_jump(&world, &r15(), &params(), 50.0, &mut s));
        let states = run(&world, &mut m, input([0.0; 3]), 1.0);
        assert_eq!(states, vec![JUMPING, FREEFALL, LANDED, RUNNING]);
        // Peak height v^2 / 2g = 6.37 studs; total air time 2v/g = 0.51 s.
        assert!((m.position[1] - 3.0).abs() < 1e-9);
        // No double jump in the air.
        assert!(m.request_jump(&world, &r15(), &params(), 50.0, &mut s));
        run(&world, &mut m, input([0.0; 3]), 0.1);
        assert!(!m.request_jump(&world, &r15(), &params(), 50.0, &mut s));
    }

    #[test]
    fn jumping_lasts_until_the_body_leaves_its_floor() {
        let world = floor_world(vec![]);
        let mut m = Motion::new([0.0, 3.0, 0.0], [0.0; 3], true);
        let mut s = Vec::new();
        assert!(m.request_jump(&world, &r15(), &params(), 50.0, &mut s));
        let mut jumping_steps = 0;
        while m.state == JUMPING {
            m.step(&world, &r15(), &params(), &input([0.0; 3]), DT, &mut s);
            jumping_steps += 1;
        }
        // 1.5 studs of ground snap at ~50 studs/s: about 30 ms (7-8 steps).
        assert!((6..=9).contains(&jumping_steps), "{jumping_steps}");
        assert_eq!(m.take_transitions(), vec![JUMPING, FREEFALL]);
    }

    #[test]
    fn a_body_placed_with_its_feet_in_the_floor_stands_up_onto_it() {
        // Live MM2 (2 Dec 2026): after a PivotTo the received pose left the
        // feet 1e-4 under the lobby floor's top (float rounding), and a round
        // spawn put the root 1.8 studs too low over the map floor; the old
        // top-face stepper skipped such embedded starts and fell forever.
        let world = floor_world(vec![]);
        for sunk in [1e-4, 1.8] {
            let mut m = Motion::new([0.0, 3.0 - sunk, 0.0], [0.0; 3], false);
            run(&world, &mut m, input([0.0; 3]), 0.5);
            assert!(m.grounded && (m.position[1] - 3.0).abs() < 1e-6, "sunk {sunk}: {:?}", m.position);
        }
    }

    #[test]
    fn steps_up_ledges_lower_than_the_hip_and_is_stopped_by_taller_ones() {
        // A 1.5-stud step at x=5 (hip height 2): walked onto.
        let world = floor_world(vec![block([10.0, 0.75, 0.0], [10.0, 1.5, 40.0])]);
        let mut m = Motion::new([0.0, 3.0, 0.0], [0.0; 3], true);
        let states = run(&world, &mut m, input([1.0, 0.0, 0.0]), 0.8);
        assert!(m.position[0] > 10.0 && (m.position[1] - 4.5).abs() < 1e-6, "{:?}", m.position);
        assert!(!states.contains(&FREEFALL));
        // A 3-stud wall: the body stops at it (root radius 0.75 from the face).
        let world = floor_world(vec![block([10.0, 1.5, 0.0], [10.0, 3.0, 40.0])]);
        let mut m = Motion::new([0.0, 3.0, 0.0], [0.0; 3], true);
        run(&world, &mut m, input([1.0, 0.0, 0.0]), 1.0);
        assert!((m.position[0] - 4.25).abs() < 0.01, "{:?}", m.position);
        assert!((m.position[1] - 3.0).abs() < 1e-6);
    }

    #[test]
    fn walks_down_stairs_without_freefall_and_falls_off_tall_ledges() {
        // Stairs: 1-stud steps down every 2 studs.
        let mut steps = vec![];
        for i in 0..5 {
            steps.push(block([i as f64 * 2.0 + 1.0, 5.0 - i as f64 - 0.5 - 4.5, 0.0], [2.0, 10.0, 10.0]));
        }
        let world = CollisionWorld::new(steps);
        let top = 5.0 - 0.5 - 4.5 + 5.0; // top of the first step
        let mut m = Motion::new([1.0, top + 3.0, 0.0], [0.0; 3], true);
        let states = run(&world, &mut m, input([1.0, 0.0, 0.0]), 0.5);
        assert!(!states.contains(&FREEFALL), "{states:?}");
        assert!(m.position[1] < top + 3.0 - 2.0);
        // A 5-stud drop: Freefall, then Landed, Running.
        let world = floor_world(vec![block([0.0, 2.5, 0.0], [10.0, 5.0, 10.0])]);
        let mut m = Motion::new([0.0, 8.0, 0.0], [0.0; 3], true);
        let states = run(&world, &mut m, input([1.0, 0.0, 0.0]), 1.0);
        assert_eq!(states, vec![FREEFALL, LANDED, RUNNING]);
        assert!((m.position[1] - 3.0).abs() < 1e-6);
    }

    #[test]
    fn walks_up_and_down_a_wedge_ramp() {
        // Wedge 20 long, 10 high, rising toward +Z; rotated so it rises toward +X.
        let rot = [0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0];
        let wedge = Collider::new(ShapeKind::Wedge, [10.0, 5.0, 0.0], rot, [10.0, 10.0, 20.0], false).unwrap();
        let world = floor_world(vec![wedge]);
        let mut m = Motion::new([-2.0, 3.0, 0.0], [0.0; 3], true);
        let mut s = Vec::new();
        let mut states = Vec::new();
        for _ in 0..240 {
            m.step(&world, &r15(), &params(), &input([1.0, 0.0, 0.0]), DT, &mut s);
            states.extend(m.take_transitions());
            if m.position[0] > 1.0 && m.position[0] < 19.0 {
                // On the 26.6 degree slope the root keeps hip height above the slope.
                let slope = m.position[0] * 0.5;
                assert!((m.position[1] - (slope + 3.0)).abs() < 0.3, "{:?}", m.position);
            }
        }
        assert!(!states.contains(&FREEFALL), "{states:?}");
        assert!(m.position[0] > 13.5);
        // Too steep with MaxSlopeAngle 20: it can't stand on the ramp.
        let steep = Params::new(16.0, 196.2, 20.0);
        let mut m = Motion::new([10.0, 8.5, 0.0], [0.0; 3], false);
        for _ in 0..120 {
            m.step(&world, &r15(), &steep, &input([0.0; 3]), DT, &mut s);
        }
        assert!(m.position[0] < 9.0, "slides down: {:?}", m.position);
    }

    #[test]
    fn rotated_parts_cylinders_and_balls_are_their_real_shapes() {
        // A 45-degree rotated block: its bounding box would cover (6, 6) but the part doesn't.
        let c = std::f64::consts::FRAC_1_SQRT_2;
        let rot = [c, 0.0, c, 0.0, 1.0, 0.0, -c, 0.0, c];
        let diamond = Collider::new(ShapeKind::Block, [0.0, 2.5, 0.0], rot, [8.0, 5.0, 8.0], false).unwrap();
        let world = floor_world(vec![diamond]);
        let mut m = Motion::new([6.0, 3.0, 6.0], [0.0; 3], true);
        run(&world, &mut m, input([0.0; 3]), 0.2);
        assert!((m.position[1] - 3.0).abs() < 1e-6, "{:?}", m.position);
        // Standing on a lying cylinder's top (radius 2 at y=0, axis X).
        let world = CollisionWorld::new(vec![Collider::new(ShapeKind::Cylinder, [0.0, 0.0, 0.0], I, [20.0, 4.0, 4.0], false).unwrap()]);
        let mut m = Motion::new([0.0, 6.0, 0.0], [0.0; 3], false);
        run(&world, &mut m, input([0.0; 3]), 0.5);
        assert!((m.position[1] - 5.0).abs() < 1e-6 && m.grounded, "{:?}", m.position);
        // A ball doesn't fill its bounding box: past its curve the body falls to the floor.
        let world = floor_world(vec![Collider::new(ShapeKind::Ball, [0.0, 5.0, 0.0], I, [10.0, 10.0, 10.0], false).unwrap()]);
        let mut m = Motion::new([4.5, 13.0, 4.5], [0.0; 3], false);
        run(&world, &mut m, input([0.0; 3]), 2.0);
        assert!((m.position[1] - 3.0).abs() < 1e-6, "{:?}", m.position);
        // On its top it stands.
        let mut m = Motion::new([0.0, 13.5, 0.0], [0.0; 3], false);
        run(&world, &mut m, input([0.0; 3]), 1.0);
        assert!((m.position[1] - 13.0).abs() < 1e-6 && m.grounded, "{:?}", m.position);
    }

    #[test]
    fn climbs_a_truss_and_holds_without_input() {
        let truss = Collider::new(ShapeKind::Block, [0.0, 10.0, -2.0], I, [2.0, 20.0, 2.0], true).unwrap();
        let world = floor_world(vec![truss]);
        let mut m = Motion::new([0.0, 3.0, 0.5], [0.0; 3], true);
        let states = run(&world, &mut m, input([0.0, 0.0, -1.0]), 1.0);
        assert_eq!(states.first(), Some(&CLIMBING));
        // 0.7 * 16 = 11.2 studs per second.
        assert!((m.position[1] - 3.0 - 11.2).abs() < 0.6, "{:?}", m.position);
        // No input: it hangs on the truss; backward input climbs down.
        let y = m.position[1];
        run(&world, &mut m, input([0.0; 3]), 0.5);
        assert!((m.position[1] - y).abs() < 1e-9 && m.state == CLIMBING, "{:?}", m.position);
        run(&world, &mut m, input([0.0, 0.0, 1.0]), 0.5);
        assert!((m.position[1] - (y - 5.6)).abs() < 0.2 && m.state == CLIMBING, "{:?}", m.position);
        assert!((m.position[2] - 0.75).abs() < 0.3, "stays on the truss: {:?}", m.position);
        // At the bottom it stands and walks away.
        let states = run(&world, &mut m, input([0.0, 0.0, 1.0]), 1.0);
        assert!(states.contains(&RUNNING) && m.position[2] > 5.0, "{states:?} {:?}", m.position);
    }

    #[test]
    fn climbs_ladder_rungs_but_not_a_plain_wall() {
        // NDS-style ladder: 3x1x1 rungs every 2 studs, in front of the body (-Z).
        let mut rungs = vec![];
        for i in 0..10 {
            rungs.push(block([0.0, 1.5 + 2.0 * i as f64, -1.75], [3.0, 1.0, 1.0]));
        }
        let world = floor_world(rungs);
        let mut m = Motion::new([0.0, 3.0, 0.0], [0.0; 3], true);
        let states = run(&world, &mut m, input([0.0, 0.0, -1.0]), 1.0);
        assert_eq!(states.first(), Some(&CLIMBING), "{states:?}");
        assert!(m.position[1] > 10.0, "{:?}", m.position);
        // A solid wall of the same size stops the body; it stays Running.
        let world = floor_world(vec![block([0.0, 10.0, -1.75], [3.0, 20.0, 1.0])]);
        let mut m = Motion::new([0.0, 3.0, 0.0], [0.0; 3], true);
        let states = run(&world, &mut m, input([0.0, 0.0, -1.0]), 1.0);
        assert!(states.is_empty() && m.state == RUNNING && (m.position[1] - 3.0).abs() < 1e-9, "{states:?} {:?}", m.position);
    }

    #[test]
    fn seated_and_platform_standing_do_not_walk_and_forced_states_hold() {
        let world = floor_world(vec![]);
        let mut m = Motion::new([0.0, 3.0, 0.0], [0.0; 3], true);
        let mut inp = input([1.0, 0.0, 0.0]);
        inp.may_walk = false;
        inp.forced = Some(SEATED);
        let states = run(&world, &mut m, inp, 0.5);
        assert_eq!(states, vec![SEATED]);
        assert!(m.position[0].abs() < 1e-9);
        let mut inp = input([0.0; 3]);
        inp.forced = Some(DEAD);
        run(&world, &mut m, inp, 0.5);
        assert_eq!(m.state, DEAD);
    }

    #[test]
    fn a_floor_hint_holds_the_body_where_the_world_has_no_floor() {
        let world = CollisionWorld::new(vec![]);
        let mut m = Motion::new([0.0, 3.0, 0.0], [0.0; 3], true);
        let mut inp = input([1.0, 0.0, 0.0]);
        inp.floor_hint = Some((0.0, [0.0, 0.0], 256.0));
        let states = run(&world, &mut m, inp, 0.5);
        assert!(states.is_empty() && (m.position[1] - 3.0).abs() < 1e-9 && m.grounded, "{states:?} {:?}", m.position);
        // Past its edge the body falls.
        let mut inp = input([0.0; 3]);
        inp.floor_hint = Some((0.0, [100.0, 0.0], 10.0));
        run(&world, &mut m, inp, 0.2);
        assert!(m.position[1] < 3.0 && m.state == FREEFALL);
    }

    #[test]
    fn steps_are_deterministic_for_replay() {
        let world = floor_world(vec![block([10.0, 0.75, 0.0], [10.0, 1.5, 40.0])]);
        let mut a = Motion::new([0.0, 3.0, 0.0], [0.0; 3], true);
        run(&world, &mut a, input([1.0, 0.0, 0.0]), 0.3);
        let saved = a.clone();
        run(&world, &mut a, input([0.6, 0.0, 0.8]), 0.4);
        let mut b = saved;
        run(&world, &mut b, input([0.6, 0.0, 0.8]), 0.4);
        assert_eq!(a, b);
    }
}
