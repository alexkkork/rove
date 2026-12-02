//! Where the predicted character faces, as a Roblox Humanoid turns its root.
//!
//! Measured on live Roblox clients (other players' replicated root frames, 2 Dec 2026):
//! with AutoRotate on, the root's yaw closes on the move direction exponentially at
//! about 8 per second (the gap shrinks to 1/e in ~0.125 s, a 90 degree turn is 90%
//! done in ~0.29 s), with no rate cap seen up to 120 degree gaps. It turns in the air
//! too, keeps its facing when there is no move input, and does not turn with
//! AutoRotate off. With UserGameSettings.RotationType CameraRelative (shift lock and
//! first person, which the PlayerModule pairs with MouseBehavior LockCenter) the root
//! follows the camera's heading rigidly, also while standing still.
use super::LivePhysicsError;
use serde_json::Value;

/// Exponential turn gain toward the move direction, per second.
pub(crate) const TURN_RATE: f64 = 8.0;

/// The Lua-side Humanoid settings that decide whether and where the root turns.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Facing {
    pub auto_rotate: bool,
    pub sit: bool,
    pub platform_stand: bool,
    /// The Humanoid state Rove's Lua reports, when it has one.
    pub state: Option<u8>,
    /// Horizontal camera heading `[x, z]` (unit), only while RotationType is CameraRelative.
    pub camera_heading: Option<[f64; 2]>,
}

impl Default for Facing {
    fn default() -> Self {
        Self { auto_rotate: true, sit: false, platform_stand: false, state: None, camera_heading: None }
    }
}

/// States in which a Humanoid does not steer its own facing: FallingDown, Ragdoll,
/// GettingUp, Flying, Climbing, Seated, PlatformStanding, Dead, Physics and None.
pub(crate) fn state_blocks_turning(state: u8) -> bool {
    matches!(state, 0 | 1 | 2 | 6 | 12 | 13 | 14 | 15 | 16 | 18)
}

impl Facing {
    /// Parse the `facing` object the VM attaches to Move and Facing intents.
    pub(crate) fn parse(value: &Value) -> Result<Self, LivePhysicsError> {
        let flag = |key: &str, default: bool| match value.get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(v) => v.as_bool().ok_or(LivePhysicsError::InvalidIntent),
        };
        let state = match value.get("state") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().filter(|s| *s <= 18).ok_or(LivePhysicsError::InvalidIntent)? as u8),
        };
        let camera_heading = match value.get("camera") {
            None | Some(Value::Null) => None,
            Some(camera) => {
                let rotation = camera.as_array().filter(|v| v.len() == 9).ok_or(LivePhysicsError::InvalidIntent)?;
                let mut matrix = [0.0; 9];
                for (to, from) in matrix.iter_mut().zip(rotation) {
                    *to = from.as_f64().filter(|v| v.is_finite()).ok_or(LivePhysicsError::InvalidIntent)?;
                }
                heading_of(matrix)
            }
        };
        Ok(Self {
            auto_rotate: flag("auto_rotate", true)?,
            sit: flag("sit", false)?,
            platform_stand: flag("platform_stand", false)?,
            state,
            camera_heading,
        })
    }

    /// Whether the Humanoid walks under its move input. A seated (Sit, Seated) or
    /// PlatformStand (PlatformStanding) Humanoid has no walk control on Roblox: the
    /// input still sets MoveDirection, but the character does not move with it.
    pub(crate) fn may_walk(&self, simulated_state: Option<u8>) -> bool {
        !self.sit
            && !self.platform_stand
            && !self.state.is_some_and(|state| matches!(state, 13 | 14))
            && !simulated_state.is_some_and(|state| matches!(state, 13 | 14))
    }

    fn may_turn(&self, simulated_state: Option<u8>, free_motion: bool) -> bool {
        self.auto_rotate
            && !self.sit
            && !self.platform_stand
            && !free_motion
            && !self.state.is_some_and(state_blocks_turning)
            && !simulated_state.is_some_and(state_blocks_turning)
    }

    /// The root rotation after `seconds` of Humanoid turning toward `move_direction`.
    pub(crate) fn turn(
        &self,
        rotation: [f64; 9],
        move_direction: [f64; 3],
        seconds: f64,
        simulated_state: Option<u8>,
        free_motion: bool,
    ) -> [f64; 9] {
        if !self.may_turn(simulated_state, free_motion) {
            return rotation;
        }
        if let Some([x, z]) = self.camera_heading {
            return rotate_to(rotation, (-x).atan2(-z), 1.0);
        }
        let length = move_direction[0].hypot(move_direction[2]);
        if !(length > 1e-6) || !(seconds > 0.0) {
            return rotation;
        }
        let target = (-move_direction[0]).atan2(-move_direction[2]);
        rotate_to(rotation, target, 1.0 - (-TURN_RATE * seconds).exp())
    }
}

/// Horizontal look heading `[x, z]` of a rotation matrix (row-major, CFrame order).
fn heading_of(m: [f64; 9]) -> Option<[f64; 2]> {
    let (x, z) = (-m[2], -m[8]);
    let length = x.hypot(z);
    (length > 1e-6).then(|| [x / length, z / length])
}

/// Yaw (CFrame.Angles Y) of a rotation's look vector; None when it looks straight up/down.
pub(crate) fn yaw_of(m: [f64; 9]) -> Option<f64> {
    heading_of(m).map(|[x, z]| (-x).atan2(-z))
}

/// Turn `rotation` about world Y by `fraction` of its yaw gap to `target`, keeping any tilt.
fn rotate_to(rotation: [f64; 9], target: f64, fraction: f64) -> [f64; 9] {
    let Some(current) = yaw_of(rotation) else { return rotation };
    let mut gap = (target - current).rem_euclid(std::f64::consts::TAU);
    if gap > std::f64::consts::PI {
        gap -= std::f64::consts::TAU;
    }
    let angle = gap * fraction.clamp(0.0, 1.0);
    if angle == 0.0 {
        return rotation;
    }
    let (s, c) = angle.sin_cos();
    // Ry(angle) * rotation, Ry = [[c,0,s],[0,1,0],[-s,0,c]].
    let mut out = rotation;
    for column in 0..3 {
        let (top, bottom) = (rotation[column], rotation[6 + column]);
        out[column] = c * top + s * bottom;
        out[6 + column] = -s * top + c * bottom;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const IDENTITY: [f64; 9] = [1., 0., 0., 0., 1., 0., 0., 0., 1.];

    fn yaw_deg(m: [f64; 9]) -> f64 {
        yaw_of(m).unwrap().to_degrees()
    }

    fn walk(facing: &Facing, mut rotation: [f64; 9], direction: [f64; 3], seconds: f64) -> [f64; 9] {
        // 120 Hz frames, like the live predictor.
        let steps = (seconds * 120.0).round() as usize;
        for _ in 0..steps {
            rotation = facing.turn(rotation, direction, 1.0 / 120.0, None, false);
        }
        rotation
    }

    #[test]
    fn turns_toward_the_move_direction_at_the_measured_rate() {
        let facing = Facing::default();
        // Walking +X from facing -Z: a 90 degree gap to yaw -90.
        let after = walk(&facing, IDENTITY, [1., 0., 0.], 0.125);
        // One time constant closes 1 - 1/e of the gap.
        assert!((yaw_deg(after) + 90.0 * (1.0 - (-1.0f64).exp())).abs() < 0.5, "{}", yaw_deg(after));
        let settled = walk(&facing, IDENTITY, [1., 0., 0.], 1.0);
        assert!((yaw_deg(settled) + 90.0).abs() < 0.05);
        // Frame rate does not change the turn.
        let mut coarse = IDENTITY;
        for _ in 0..8 { coarse = facing.turn(coarse, [1., 0., 0.], 1.0 / 64.0, None, false); }
        assert!((yaw_deg(coarse) - yaw_deg(walk(&facing, IDENTITY, [1., 0., 0.], 0.125))).abs() < 0.01);
        // The result stays an orthonormal, upright rotation.
        assert!(crate::physics_sender::validate_rotation(settled));
        assert!((settled[4] - 1.0).abs() < 1e-9);
    }

    #[test]
    fn takes_the_short_way_round_and_keeps_facing_when_idle() {
        let facing = Facing::default();
        let start = rotate_to(IDENTITY, 170f64.to_radians(), 1.0);
        // Target yaw -170: 20 degrees through 180, not 340 the other way.
        let target = [(170f64).to_radians().sin(), 0., -(170f64).to_radians().cos()];
        assert!((yaw_deg(rotate_to(IDENTITY, (-target[0]).atan2(-target[2]), 1.0)) + 170.0).abs() < 1e-9);
        let after = walk(&facing, start, target, 0.05);
        let y = yaw_deg(after);
        assert!(y > 170.0 || y < -170.0, "{y}");
        // No input: no turn.
        assert_eq!(facing.turn(start, [0.; 3], 0.5, None, false), start);
    }

    #[test]
    fn does_not_turn_when_disabled_or_in_passive_states() {
        let off = Facing { auto_rotate: false, ..Facing::default() };
        assert_eq!(walk(&off, IDENTITY, [1., 0., 0.], 0.5), IDENTITY);
        for facing in [Facing { sit: true, ..Facing::default() }, Facing { platform_stand: true, ..Facing::default() },
            Facing { state: Some(13), ..Facing::default() }] {
            assert_eq!(walk(&facing, IDENTITY, [1., 0., 0.], 0.5), IDENTITY);
        }
        for state in [0u8, 1, 13, 14, 15, 16] {
            assert_eq!(Facing::default().turn(IDENTITY, [1., 0., 0.], 0.5, Some(state), false), IDENTITY);
        }
        assert_eq!(Facing::default().turn(IDENTITY, [1., 0., 0.], 0.5, None, true), IDENTITY);
        // Swimming, jumping and falling still turn.
        for state in [3u8, 4, 5, 8] {
            assert_ne!(Facing::default().turn(IDENTITY, [1., 0., 0.], 0.1, Some(state), false), IDENTITY);
        }
    }

    #[test]
    fn camera_relative_faces_the_camera_heading_at_once_even_when_idle() {
        // Camera looking along +X, pitched down: heading yaw -90.
        let (s, c) = (0.5f64, 0.75f64.sqrt());
        let look = [1.0 * c, -s, 0.0];
        // Columns: right = (0,0,1), up = right x back..., build from look.
        let back = [-look[0], -look[1], -look[2]];
        let right = [0.0, 0.0, 1.0];
        let up = [back[1] * right[2] - back[2] * right[1], back[2] * right[0] - back[0] * right[2], back[0] * right[1] - back[1] * right[0]];
        let up = [-up[0], -up[1], -up[2]];
        let camera = [right[0], up[0], back[0], right[1], up[1], back[1], right[2], up[2], back[2]];
        let facing = Facing::parse(&json!({"auto_rotate":true,"camera":camera})).unwrap();
        let after = facing.turn(IDENTITY, [0.; 3], 1.0 / 120.0, None, false);
        assert!((yaw_deg(after) + 90.0).abs() < 1e-6, "{}", yaw_deg(after));
        // AutoRotate off wins over the camera.
        let off = Facing::parse(&json!({"auto_rotate":false,"camera":camera})).unwrap();
        assert_eq!(off.turn(IDENTITY, [0.; 3], 0.1, None, false), IDENTITY);
    }

    #[test]
    fn parse_rejects_malformed_context() {
        assert_eq!(Facing::parse(&json!({})).unwrap(), Facing::default());
        assert!(Facing::parse(&json!({"auto_rotate":1})).is_err());
        assert!(Facing::parse(&json!({"state":40})).is_err());
        assert!(Facing::parse(&json!({"camera":[1,0,0]})).is_err());
    }
}
