//! Outgoing InputAction frames for `Workspace.AuthorityMode = Server` places.
//!
//! In server-authority places the server simulates every character. A client
//! does not send its character's physics; it sends the states of the
//! InputActions under its Player once per simulation step, and the place's
//! PlayerModule (`ControlModule:ProcessInputs` on the server) turns
//! `CharacterContext.MoveAction`/`JumpAction` into `Humanoid:Move`/`Jump`.
//!
//! Layout from the macOS RobloxPlayer, `InputReplicator::sendInputs`
//! (`sub_104DDE9CC`). The replicator feature mask (`Replicator+16120`) is the
//! WebTransport capability mask both sides negotiated (`X-Rbx-Capabilities`);
//! the server reads the packet with the same mask (`sub_104DE1FDC`). Rove
//! offers [`CAMERA_CAPABILITY`] (`+16126&1`, bit 48) besides the bytecode
//! range, and none of the induced-latency byte (`+16124&4`), ControlStates
//! (`+16126&0x40`) or deduplicated frames (`+16127&0x10`):
//!
//! ```text
//! u8 166 | u8 frame_count |
//! [bit 48 negotiated: u8 1 | u8 refs (0) | CFrame camera]
//! frames, newest first:
//!   first frame:  u32 client_step | u32 server_step
//!   later frames: u8 (newer.client_step - client_step) | u8 (newer.server_step - server_step)
//!   then (FixInputReplicatorStaleActions, sub_104DDE6B8):
//!   u8 action_count | action_count x (u32 guid_index | u8 InputActionType | value)
//! ```
//!
//! Values (`sub_104DDE104`): Bool u8, Direction1D f32, Direction2D and
//! ViewportPosition 2 x f32, Direction3D 3 x f32, little endian. Actions at
//! their default state are left out (`InputReplicatorOmitDefaultActions`); the
//! server resets every action missing from a frame (`sub_103791D40`) and
//! repeats the last frame for a step with no input.
//!
//! Steps are the server's 240 Hz world steps. The server keeps one input
//! buffer per player (`sub_103FE9730`/`sub_103FE977C`, at most
//! `AuroraInputSimplerBuffer` 4 x 2 = 8 frames) and applies the frame whose
//! `server_step` its simulation reaches (`sub_1037929CC`, every 4 steps). It
//! drops a frame whose `server_step` it has already passed, one whose
//! `client_step` is not newer than the last it took, and any frame while the
//! buffer is full ("Server: Dropped input from client ... state ..."). A
//! client therefore schedules each frame a round trip ahead of the newest
//! server step it knows ([`ServerStepClock`], [`lead_steps`]). Any unknown
//! action index or action outside the player's InputContexts makes the server
//! drop the whole packet (`sub_104DDF6C8`, "Unknown action").
use serde_json::Value;

pub(crate) const APPLICATION: u8 = 4;
/// `InputReplicator::sendInputs` sends on channel 11 (`peer->send(11, ...)`).
pub(crate) const CHANNEL: u8 = 11;
pub(crate) const WIRE_ID: u32 = 12;
pub(crate) const PACKET_ID: u8 = 166;
/// Frames repeated in every packet so a lost datagram loses no step.
pub(crate) const REDUNDANT_FRAMES: usize = 6;
const MAX_PACKET: usize = 1100;
const MAX_ACTIONS: usize = 64;
/// Negotiated capability bit 48 (`Replicator+16126 & 1`): input packets carry
/// the camera, which the server stores as the Player's camera state
/// (`sub_1047D271C`; `Player:GetCameraState()` on the server). Without it the
/// server's camera stays unset and the PlayerModule cannot turn MoveAction
/// into a world direction (checked live in Crossroads: jumps applied, walking
/// did not).
pub(crate) const CAMERA_CAPABILITY: u64 = 1 << 48;

/// The server's world step (nominally 240 Hz), estimated from the steps it
/// reports (the replicated `server_step` items) and a local monotonic clock.
///
/// A report can only arrive late (network, or a busy receive loop), never
/// early, so each one bounds `server step - rate * local time` from below and
/// the clock keeps the largest bound of the last [`CLOCK_WINDOW_SECS`]. A
/// plain "last step plus time since it arrived" falls behind by however long
/// the report sat in a queue, and frames scheduled from it reach the server
/// after their step. The rate is measured over the last few seconds: a busy
/// server steps slower than 240 Hz, and assuming 240 Hz would schedule frames
/// further and further ahead of it, past its input buffer.
#[derive(Debug)]
pub(crate) struct ServerStepClock {
    origin: std::time::Instant,
    base: Option<u32>,
    /// (local seconds, steps since `base`) of recent reports.
    reports: std::collections::VecDeque<(f64, f64)>,
    /// Reports that arrived more than [`LATE_REPORT_STEPS`] behind the
    /// estimate (a delayed report, or a server that stalled and fell behind
    /// the extrapolation), and the most steps one was behind.
    late_reports: u64,
    max_behind: i32,
}

const LATE_REPORT_STEPS: i32 = 24;

const CLOCK_WINDOW_SECS: f64 = 1.5;
const RATE_WINDOW_SECS: f64 = 8.0;
const STEPS_PER_SECOND: f64 = 240.0;

impl Default for ServerStepClock {
    fn default() -> Self {
        Self { origin: std::time::Instant::now(), base: None, reports: Default::default(), late_reports: 0, max_behind: 0 }
    }
}

impl ServerStepClock {
    pub(crate) fn observe(&mut self, step: u32, at: std::time::Instant) {
        if let Some(clock) = self.snapshot() {
            let behind = clock.estimate(at).wrapping_sub(step) as i32;
            self.max_behind = self.max_behind.max(behind);
            self.late_reports += u64::from(behind > LATE_REPORT_STEPS);
        }
        let base = *self.base.get_or_insert(step);
        let t = at.saturating_duration_since(self.origin).as_secs_f64();
        let steps = f64::from(step.wrapping_sub(base) as i32);
        self.reports.push_back((t, steps));
        while self.reports.len() > 2 && self.reports.front().is_some_and(|(seen, _)| t - seen > RATE_WINDOW_SECS) {
            self.reports.pop_front();
        }
    }

    /// (late reports, most steps behind), see the fields.
    pub(crate) fn lateness(&self) -> (u64, i32) {
        (self.late_reports, self.max_behind)
    }

    fn rate(&self) -> f64 {
        match (self.reports.front(), self.reports.back()) {
            (Some(first), Some(last)) if last.0 - first.0 >= 2.0 => {
                ((last.1 - first.1) / (last.0 - first.0)).clamp(STEPS_PER_SECOND * 0.5, STEPS_PER_SECOND * 1.25)
            }
            _ => STEPS_PER_SECOND,
        }
    }

    /// The current estimate, to be evaluated later (at send time).
    pub(crate) fn snapshot(&self) -> Option<StepClockSnapshot> {
        let base = self.base?;
        let (newest, _) = *self.reports.back()?;
        let rate = self.rate();
        let bound = self
            .reports
            .iter()
            .filter(|(t, _)| newest - t <= CLOCK_WINDOW_SECS)
            .map(|(t, steps)| steps - rate * t)
            .fold(f64::NEG_INFINITY, f64::max);
        Some(StepClockSnapshot { origin: self.origin, base, bound, rate })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StepClockSnapshot {
    origin: std::time::Instant,
    base: u32,
    bound: f64,
    rate: f64,
}

impl StepClockSnapshot {
    /// The server's measured step rate (steps per second).
    pub(crate) fn rate(&self) -> f64 {
        self.rate
    }

    /// The estimated server step at `now`.
    pub(crate) fn estimate(&self, now: std::time::Instant) -> u32 {
        let t = now.saturating_duration_since(self.origin).as_secs_f64();
        self.base.wrapping_add((self.bound + t * self.rate).floor() as i64 as i32 as u32)
    }
}

/// The frames sent so far (newest first), stamped when they are sent.
///
/// A frame's steps are taken at send time: the server drops a frame whose
/// step it has passed, so a frame that waited in a queue must not carry the
/// step of the moment it was made. Two sends within one simulation tick
/// update the newest frame instead of adding one (client steps must increase
/// for the server to take a frame).
#[derive(Debug, Default)]
pub(crate) struct InputSchedule {
    frames: std::collections::VecDeque<InputFrame>,
    lead: u32,
}

impl InputSchedule {
    pub(crate) fn lead(&self) -> u32 {
        self.lead
    }

    /// Record `actions` as the input for the current tick and return the
    /// frames to send, newest first.
    pub(crate) fn stamp(&mut self, actions: Vec<ActionState>, server_now: u32, rtt: std::time::Duration) -> Vec<InputFrame> {
        self.lead = lead_steps(self.lead, rtt);
        let mut client_step = server_now & !3;
        if let Some(newest) = self.frames.front_mut() {
            if (client_step.wrapping_sub(newest.client_step) as i32) <= 0 {
                client_step = newest.client_step;
            }
            if client_step == newest.client_step {
                newest.actions = actions;
                return self.frames.iter().cloned().collect();
            }
        }
        self.frames.push_front(InputFrame { client_step, server_step: client_step.wrapping_add(self.lead), actions });
        self.frames.truncate(REDUNDANT_FRAMES);
        self.frames.iter().cloned().collect()
    }
}

/// Steps of slack on top of the round trip (2 simulation ticks, 33 ms).
const LEAD_MARGIN_STEPS: f64 = 8.0;

/// How many 240 Hz steps ahead of the server's last reported step a frame is
/// scheduled. The server keeps a per-player buffer of frames keyed by the
/// frame's server step and drops any frame whose step it has already passed
/// (`sub_103FE9730`, "Dropped input from client"): a frame must reach it
/// before its step. The reported step is half a round trip old when it
/// arrives and the frame needs another half to get there, so the lead is the
/// round trip plus a margin, in whole simulation ticks (4 steps; the server
/// applies frames on its simulation ticks, `sub_1037929CC`). It moves only
/// when the round trip changes by more than two ticks, so jitter does not
/// reorder steps.
pub(crate) fn lead_steps(current: u32, rtt: std::time::Duration) -> u32 {
    let target = ((rtt.as_secs_f64() * 240.0 + LEAD_MARGIN_STEPS) / 4.0).ceil().clamp(1.0, 120.0) as u32 * 4;
    if current == 0 || target.abs_diff(current) > 8 {
        target
    } else {
        current
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ActionValue {
    Bool(bool),
    Number(f32),
    Vector2([f32; 2]),
    Vector3([f32; 3]),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ActionState {
    pub guid_index: u32,
    /// Enum.InputActionType value (Bool 0, Direction1D 1, Direction2D 2,
    /// Direction3D 3, ViewportPosition 4).
    pub kind: u8,
    pub value: ActionValue,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InputFrame {
    pub client_step: u32,
    pub server_step: u32,
    pub actions: Vec<ActionState>,
}

/// Parse the VM's `input_actions` rows (`{"index","type","value"}`).
pub(crate) fn parse_actions(rows: &Value) -> Vec<ActionState> {
    let Some(rows) = rows.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in rows.iter().take(MAX_ACTIONS) {
        let (Some(index), Some(kind)) = (
            row.get("index").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()),
            row.get("type").and_then(Value::as_u64),
        ) else {
            continue;
        };
        let value = &row["value"];
        let floats = |n: usize| -> Option<Vec<f32>> {
            let items = value.as_array()?;
            (items.len() == n)
                .then(|| items.iter().map(|v| v.as_f64().map(|f| f as f32)).collect::<Option<Vec<_>>>())
                .flatten()
                .filter(|v| v.iter().all(|f| f.is_finite()))
        };
        let value = match kind {
            0 => value.as_bool().map(ActionValue::Bool),
            1 => value.as_f64().map(|v| v as f32).filter(|v| v.is_finite()).map(ActionValue::Number),
            2 | 4 => floats(2).map(|v| ActionValue::Vector2([v[0], v[1]])),
            3 => floats(3).map(|v| ActionValue::Vector3([v[0], v[1], v[2]])),
            _ => None,
        };
        if let Some(value) = value {
            out.push(ActionState { guid_index: index, kind: kind as u8, value });
        }
    }
    out
}

fn write_frame_actions(out: &mut Vec<u8>, actions: &[ActionState]) {
    out.push(actions.len().min(MAX_ACTIONS) as u8);
    for action in actions.iter().take(MAX_ACTIONS) {
        out.extend_from_slice(&action.guid_index.to_le_bytes());
        out.push(action.kind);
        match &action.value {
            ActionValue::Bool(b) => out.push(u8::from(*b)),
            ActionValue::Number(v) => out.extend_from_slice(&v.to_le_bytes()),
            ActionValue::Vector2(v) => v.iter().for_each(|f| out.extend_from_slice(&f.to_le_bytes())),
            ActionValue::Vector3(v) => v.iter().for_each(|f| out.extend_from_slice(&f.to_le_bytes())),
        }
    }
}

/// Encode one packet from frames ordered newest first, with the camera block
/// when [`CAMERA_CAPABILITY`] was negotiated. Older frames that do not fit (a
/// step gap over 255, or the datagram size) are left out, as the native sender
/// stops at its MTU.
pub(crate) fn packet_with_camera(frames: &[InputFrame], camera: Option<&Camera>) -> Option<Vec<u8>> {
    let mut out = packet(frames)?;
    if let Some(camera) = camera {
        let mut block = vec![1u8, 0u8];
        block.extend_from_slice(&encode_cframe(camera.position, &camera.rotation));
        out.splice(2..2, block);
    }
    Some(out)
}

pub(crate) fn packet(frames: &[InputFrame]) -> Option<Vec<u8>> {
    let newest = frames.first()?;
    let mut body = Vec::with_capacity(64);
    body.extend_from_slice(&newest.client_step.to_le_bytes());
    body.extend_from_slice(&newest.server_step.to_le_bytes());
    write_frame_actions(&mut body, &newest.actions);
    let mut count = 1u8;
    for pair in frames.windows(2).take(u8::MAX as usize - 1) {
        let (newer, older) = (&pair[0], &pair[1]);
        let client_delta = newer.client_step.wrapping_sub(older.client_step);
        let server_delta = newer.server_step.wrapping_sub(older.server_step);
        if client_delta == 0 || client_delta > 255 || server_delta > 255 {
            break;
        }
        let mut frame = vec![client_delta as u8, server_delta as u8];
        write_frame_actions(&mut frame, &older.actions);
        if body.len() + frame.len() + 2 > MAX_PACKET {
            break;
        }
        body.extend_from_slice(&frame);
        count += 1;
    }
    let mut out = Vec::with_capacity(body.len() + 2);
    out.push(PACKET_ID);
    out.push(count);
    out.extend_from_slice(&body);
    Some(out)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Camera {
    pub position: [f64; 3],
    /// Row-major rotation matrix.
    pub rotation: [f64; 9],
}

/// Parse a `{"$cframe":{"position","rotation"}}` value.
pub(crate) fn parse_camera(value: &Value) -> Option<Camera> {
    let cframe = value.get("$cframe")?;
    let vector = |key: &str, n: usize| -> Option<Vec<f64>> {
        let items = cframe.get(key)?.as_array()?;
        (items.len() == n).then(|| items.iter().map(Value::as_f64).collect::<Option<Vec<_>>>())?
    };
    let position = vector("position", 3)?;
    let rotation = vector("rotation", 9).unwrap_or_else(|| vec![1., 0., 0., 0., 1., 0., 0., 0., 1.]);
    if !position.iter().chain(rotation.iter()).all(|v| v.is_finite()) {
        return None;
    }
    Some(Camera {
        position: [position[0], position[1], position[2]],
        rotation: rotation.try_into().ok()?,
    })
}

/// Little-endian bit writer (`RBX::Network::BitStream::writeBits`, sub_101635A58).
struct Bits {
    out: Vec<u8>,
    used: u8,
}

impl Bits {
    fn write(&mut self, value: u64, mut count: u32) {
        let mut value = value;
        while count > 0 {
            if self.used == 0 {
                self.out.push(0);
            }
            let take = (8 - u32::from(self.used)).min(count);
            let last = self.out.len() - 1;
            self.out[last] |= ((value & ((1u64 << take) - 1)) as u8) << self.used;
            self.used = ((u32::from(self.used) + take) % 8) as u8;
            value >>= take;
            count -= take;
        }
    }
}

/// Compact CFrame (`sub_10491234C` with scale 10, written by `sub_10455CBEC`):
/// a header byte, the quantized position (`sub_1049136B8`, 6-bit exponent),
/// then the rotation as a quantized axis-angle (none for identity).
pub(crate) fn encode_cframe(position: [f64; 3], rotation: &[f64; 9]) -> Vec<u8> {
    let identity = [1., 0., 0., 0., 1., 0., 0., 0., 1.];
    // The native identity test compares the float matrix exactly.
    let is_identity = rotation.iter().zip(identity.iter()).all(|(a, b)| (*a as f32) == *b as f32);
    let (rotation_mode, rotation_bits) = if is_identity {
        (0u8, 0u64)
    } else {
        // Error per codec times 10 must be <= 0.01: the (14, 26) codec.
        (2u8, rotation_codec().encode(axis_angle(rotation)))
    };
    let max = position.iter().fold(0f64, |m, v| m.max(v.abs()));
    let mut bits = Bits { out: Vec::with_capacity(24), used: 0 };
    if max <= 1.0 / 4096.0 {
        bits.write(u64::from(1 | (rotation_mode << 3)), 8);
    } else {
        let e = ilogb(max);
        let mut v10 = -64i64;
        if v10 <= -2 - e {
            v10 = -2 - e;
        }
        let exponent = if e >= -1 { !v10 } else { 0 };
        let scale = 2f64.powi(-(exponent as i32));
        let width_seed = (exponent as f64 + 6.64385619).ceil() as i64;
        let width: u32 = match width_seed {
            s if s < 12 => 12,
            s if s < 20 => 20,
            s if s < 28 => 28,
            s if s < 36 => 36,
            s if s < 44 => 44,
            _ => 52,
        };
        let half = 2f64.powi(width as i32 - 1);
        let quantize = |v: f64| -> i64 {
            let n = (v * scale).clamp(-1.0, 1.0) * half;
            let rounded = (n + if n < 0.0 { -0.5 } else { 0.5 }) as i64;
            rounded.clamp(-(half as i64), half as i64 - 1)
        };
        let header = (((exponent as u8) >> 3) & 6) | (rotation_mode << 3);
        bits.write(u64::from(header), 8);
        bits.write((exponent as u64) & 0xF, 4);
        for v in position {
            bits.write(quantize(v) as u64 & ((1u64 << width) - 1), width);
        }
    }
    let mut out = bits.out;
    if rotation_mode == 2 {
        out.extend_from_slice(&(rotation_bits as u32).to_le_bytes());
        out.push((rotation_bits >> 32) as u8);
    }
    out
}

fn ilogb(v: f64) -> i64 {
    // v is finite and positive here.
    let bits = v.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i64;
    if exponent == 0 {
        // Subnormal: never reached above 2^-12.
        return -1023;
    }
    exponent - 1023
}

/// Rotation matrix (row major) to axis * angle, the native CFrame axis-angle.
fn axis_angle(r: &[f64; 9]) -> [f64; 3] {
    let trace = r[0] + r[4] + r[8];
    let skew = [r[7] - r[5], r[2] - r[6], r[3] - r[1]];
    let skew_len = (skew[0] * skew[0] + skew[1] * skew[1] + skew[2] * skew[2]).sqrt();
    let angle = skew_len.atan2(trace - 1.0);
    if angle < 1e-6 {
        return [0.0; 3];
    }
    let axis = if angle >= 3.0 {
        // Near pi the skew part vanishes; use the symmetric part.
        let d = [(r[0] + 1.0) / 2.0, (r[4] + 1.0) / 2.0, (r[8] + 1.0) / 2.0];
        let mut a = [d[0].max(0.0).sqrt(), d[1].max(0.0).sqrt(), d[2].max(0.0).sqrt()];
        if r[1] + r[3] < 0.0 && a[0] >= a[1] {
            a[1] = -a[1];
        }
        if r[2] + r[6] < 0.0 && a[0] >= a[2] {
            a[2] = -a[2];
        }
        if a[0] < a[1] && r[5] + r[7] < 0.0 {
            a[2] = -a[2];
        }
        // Keep the sign consistent with the skew part where it is reliable.
        let dot = a[0] * skew[0] + a[1] * skew[1] + a[2] * skew[2];
        if dot < 0.0 {
            a = [-a[0], -a[1], -a[2]];
        }
        a
    } else {
        [skew[0] / skew_len, skew[1] / skew_len, skew[2] / skew_len]
    };
    let len = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
    [axis[0] / len * angle, axis[1] / len * angle, axis[2] / len * angle]
}

/// Ring lattice on the hemisphere (`sub_104912AE0`/`BD8`/`D7C`/`E90`): ring 0
/// is the pole, later rings hold enough points to keep the spacing.
struct Lattice {
    inv_ring_step: f64,
    offsets: Vec<u64>,
}

fn ring_count_points(rings: i64, spacing: f64) -> i64 {
    let step = std::f64::consts::FRAC_PI_2 / (rings - 1) as f64;
    let c = (step * 0.5).cos();
    let s1 = ((step * 0.5 + spacing) * 0.5).sin();
    let s2 = ((spacing - step * 0.5) * 0.5).sin();
    if rings < 2 {
        return 1;
    }
    let k = s2 * (s1 + s1);
    let mut total = 1i64;
    let mut i = 1.0f64;
    while i < rings as f64 {
        let ring_cos = (step * 0.5 + step * i + step * i).cos();
        let per = std::f64::consts::FRAC_PI_2 / (k / (c - ring_cos)).sqrt().asin();
        total += per.ceil() as i64;
        i += 1.0;
    }
    total
}

fn best_rings(spacing: f64) -> (i64, i64) {
    let mut n = (std::f64::consts::FRAC_PI_2 / (spacing * std::f64::consts::SQRT_2)).ceil() as i64 + 1;
    for _ in 0..999 {
        let here = ring_count_points(n, spacing);
        let next = ring_count_points(n + 1, spacing);
        let previous = ring_count_points(n - 1, spacing);
        if previous < here {
            n -= 1;
            continue;
        }
        if here > next {
            n += 1;
            continue;
        }
        return (n, here);
    }
    (n, ring_count_points(n, spacing))
}

fn lattice_for(bits: u32) -> (f64, i64, i64) {
    let target = 1i64 << bits;
    let nf = target as f64;
    let pi = std::f64::consts::PI;
    let mut spacing = pi / (nf * 8.0) + (pi / nf + (pi / (nf * 8.0)) * (pi / (nf * 8.0))).sqrt();
    let (mut rings, mut count) = best_rings(spacing);
    let mut ratio = (count as f64 / nf).sqrt();
    if ratio != 1.0 {
        let mut next_spacing = spacing * ratio;
        let (mut next_rings, mut next_count) = best_rings(spacing * ratio);
        if next_count <= target || count > target {
            loop {
                rings = next_rings;
                spacing = next_spacing;
                if next_count == target {
                    count = target;
                    break;
                }
                count = next_count;
                ratio = (next_count as f64 / nf).sqrt();
                if ratio == 1.0 {
                    break;
                }
                next_spacing *= ratio;
                let (r, c) = best_rings(spacing * ratio);
                next_rings = r;
                next_count = c;
                if next_count <= target || count > target {
                    continue;
                }
                break;
            }
        }
    }
    (spacing, rings, count)
}

impl Lattice {
    fn new(spacing: f64, rings: i64) -> Self {
        let ring_step = std::f64::consts::FRAC_PI_2 / (rings as f64 - 1.0);
        let half = ring_step * 0.5;
        let c = half.cos();
        let s1 = ((spacing + half) * 0.5).sin();
        let s2 = ((spacing - half) * 0.5).sin();
        let k = s2 * (s1 + s1);
        let mut offsets = vec![0u64];
        let mut next = 1u64;
        let mut i = 1.0f64;
        if rings >= 2 {
            while i < rings as f64 {
                offsets.push(next);
                let ring_cos = (half + i * ring_step + i * ring_step).cos();
                let per = std::f64::consts::FRAC_PI_2 / (k / (c - ring_cos)).sqrt().asin();
                next += per.ceil() as u64;
                i += 1.0;
            }
        }
        offsets.push(next);
        Self { inv_ring_step: 1.0 / ring_step, offsets }
    }

    /// `sub_104913038`: unit axis with z >= 0 to a lattice index.
    // Literal pi matches the native encoder (sub_104913374); keep it bit-exact.
    #[allow(clippy::approx_constant)]
    fn encode(&self, axis: [f64; 3]) -> u64 {
        let ring = ((axis[0] * axis[0] + axis[1] * axis[1]).sqrt().atan2(axis[2]) * self.inv_ring_step).round() as u64;
        if ring == 0 {
            return 0;
        }
        let ring = ring as usize;
        if ring + 1 >= self.offsets.len() {
            return 0;
        }
        let start = self.offsets[ring];
        let count = self.offsets[ring + 1] - start;
        let mut at = ((axis[1].atan2(axis[0]) + 3.14159265) * 0.159154943 * count as f64).round() as u64;
        if at == count {
            at = 0;
        }
        at + start
    }
}

/// `sub_104913374(angle_bits, axis_bits)` and its encoder `sub_104913464`.
struct RotationCodec {
    angle_bits: u32,
    axis_bits: u32,
    inv_step: f64,
    lattice: Lattice,
}

impl RotationCodec {
    fn new(angle_bits: u32, axis_param: u32) -> Self {
        let step = 2.0 * std::f64::consts::PI / 2f64.powi(angle_bits as i32);
        let (spacing, rings, count) = lattice_for(axis_param);
        Self {
            angle_bits,
            axis_bits: (count as f64).log2().ceil() as u32,
            inv_step: 1.0 / step,
            lattice: Lattice::new(spacing, rings),
        }
    }

    // Literal pi matches the native encoder (sub_104913464); keep it bit-exact.
    #[allow(clippy::approx_constant)]
    fn encode(&self, rotation: [f64; 3]) -> u64 {
        let mut angle = (rotation[0] * rotation[0] + rotation[1] * rotation[1] + rotation[2] * rotation[2]).sqrt();
        if angle > 3.14159265 {
            angle = 3.14159265;
        }
        if angle == 0.0 {
            return 0;
        }
        let mut axis = [rotation[0] / angle, rotation[1] / angle, rotation[2] / angle];
        if axis[2] < 0.0 {
            axis = [-axis[0], -axis[1], -axis[2]];
            angle = -angle;
        }
        let quantized = (angle * self.inv_step).round() as i64;
        let index = if quantized != 0 { self.lattice.encode(axis) } else { 0 };
        (((quantized as u64) & !(u64::MAX << self.angle_bits)) << self.axis_bits) | index
    }
}

fn rotation_codec() -> &'static RotationCodec {
    static CODEC: std::sync::OnceLock<RotationCodec> = std::sync::OnceLock::new();
    CODEC.get_or_init(|| RotationCodec::new(14, 26))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn frames_match_the_native_input_replicator_layout() {
        let move_action = ActionState {
            guid_index: 0x0102_0304,
            kind: 2,
            value: ActionValue::Vector2([0.0, 1.0]),
        };
        let jump = ActionState { guid_index: 9, kind: 0, value: ActionValue::Bool(true) };
        let frames = vec![
            InputFrame { client_step: 1000, server_step: 5000, actions: vec![move_action.clone(), jump] },
            InputFrame { client_step: 996, server_step: 4996, actions: vec![move_action] },
            InputFrame { client_step: 992, server_step: 4992, actions: vec![] },
        ];
        let bytes = packet(&frames).unwrap();
        let mut expected = vec![166, 3];
        expected.extend_from_slice(&1000u32.to_le_bytes());
        expected.extend_from_slice(&5000u32.to_le_bytes());
        expected.push(2);
        expected.extend_from_slice(&[4, 3, 2, 1, 2]);
        expected.extend_from_slice(&0f32.to_le_bytes());
        expected.extend_from_slice(&1f32.to_le_bytes());
        expected.extend_from_slice(&[9, 0, 0, 0, 0, 1]);
        expected.extend_from_slice(&[4, 4, 1, 4, 3, 2, 1, 2]);
        expected.extend_from_slice(&0f32.to_le_bytes());
        expected.extend_from_slice(&1f32.to_le_bytes());
        expected.extend_from_slice(&[4, 4, 0]);
        assert_eq!(bytes, expected);
    }

    #[test]
    fn gaps_beyond_one_byte_end_the_packet() {
        let frames = vec![
            InputFrame { client_step: 2000, server_step: 2000, actions: vec![] },
            InputFrame { client_step: 1000, server_step: 1000, actions: vec![] },
        ];
        assert_eq!(packet(&frames).unwrap()[1], 1);
        assert!(packet(&[]).is_none());
    }

    #[test]
    fn vm_rows_parse_by_action_type() {
        let rows = json!([
            {"index": 7, "type": 2, "value": [1.0, 0.0]},
            {"index": 8, "type": 0, "value": true},
            {"index": 9, "type": 1, "value": 0.5},
            {"index": 10, "type": 3, "value": [0.0, 0.0, 2.0]},
            {"index": 11, "type": 2, "value": [1.0]},
            {"index": 12, "type": 7, "value": true}
        ]);
        let parsed = parse_actions(&rows);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0], ActionState { guid_index: 7, kind: 2, value: ActionValue::Vector2([1.0, 0.0]) });
        assert_eq!(parsed[1].value, ActionValue::Bool(true));
        assert_eq!(parsed[2].value, ActionValue::Number(0.5));
        assert_eq!(parsed[3].value, ActionValue::Vector3([0.0, 0.0, 2.0]));
    }

    #[test]
    fn camera_block_follows_the_frame_count() {
        let frames = vec![InputFrame { client_step: 8, server_step: 8, actions: vec![] }];
        let identity = Camera { position: [0.0; 3], rotation: [1., 0., 0., 0., 1., 0., 0., 0., 1.] };
        let bytes = packet_with_camera(&frames, Some(&identity)).unwrap();
        // u8 1 (camera present), u8 0 (no instance refs), CFrame header with the
        // zero-position flag and no rotation.
        assert_eq!(&bytes[..5], &[166, 1, 1, 0, 0x01]);
        assert_eq!(&bytes[5..], &packet(&frames).unwrap()[2..]);
        assert_eq!(packet_with_camera(&frames, None), packet(&frames));
    }

    #[test]
    fn cframe_position_uses_the_native_exponent_and_width() {
        // 100 studs: ilogb 6, exponent 7, width ceil(13.64) = 20 bits.
        let bytes = encode_cframe([100.0, -1.0, 0.5], &[1., 0., 0., 0., 1., 0., 0., 0., 1.]);
        assert_eq!(bytes[0], 0); // exponent 7: high bits 0, no rotation
        assert_eq!(bytes.len(), 1 + (4 + 3 * 20) / 8);
        let mut acc: u128 = 0;
        for (i, b) in bytes[1..].iter().enumerate() {
            acc |= (*b as u128) << (8 * i);
        }
        assert_eq!(acc & 0xF, 7);
        let field = |n: u32| -> i64 {
            let raw = ((acc >> (4 + 20 * n)) & 0xF_FFFF) as i64;
            if raw & 0x8_0000 != 0 { raw - 0x10_0000 } else { raw }
        };
        let half = (1i64 << 19) as f64;
        assert_eq!(field(0), (100.0 / 128.0 * half + 0.5) as i64);
        assert_eq!(field(1), (-1.0 / 128.0 * half - 0.5) as i64);
        assert_eq!(field(2), (0.5 / 128.0 * half + 0.5) as i64);
        // Exponents of 16 and more move into header bits 1..2.
        let far = encode_cframe([40000.0, 0.0, 0.0], &[1., 0., 0., 0., 1., 0., 0., 0., 1.]);
        assert_eq!(far[0] & 6, ((16u8 >> 3) & 6));
    }

    #[test]
    fn rotation_codec_is_the_40_bit_entry_and_round_trips() {
        let codec = rotation_codec();
        assert_eq!(codec.angle_bits + codec.axis_bits, 40);
        let ring_step = 1.0 / codec.lattice.inv_ring_step;
        for i in 0..200 {
            let t = i as f64 * 0.731;
            let axis = {
                let v = [t.sin() * 0.8, (t * 1.7).cos(), (t * 0.3).sin().abs() + 0.05];
                let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
                [v[0] / l, v[1] / l, v[2] / l]
            };
            let index = codec.lattice.encode(axis);
            let offsets = &codec.lattice.offsets;
            let ring = offsets.partition_point(|&o| o <= index) - 1;
            let start = offsets[ring];
            let count = offsets[ring + 1] - start;
            let theta = ring as f64 * ring_step;
            let phi = if ring == 0 { 0.0 } else { 6.28318531 / count as f64 * (index - start) as f64 - 3.14159265 };
            let back = [theta.sin() * phi.cos(), theta.sin() * phi.sin(), theta.cos()];
            let dot = axis[0] * back[0] + axis[1] * back[1] + axis[2] * back[2];
            assert!(dot.min(1.0).acos() < 0.002, "axis {axis:?} decoded {back:?}");
        }
    }

    #[test]
    fn axis_angle_matches_rodrigues() {
        // 90 degrees about +Y (CFrame.Angles(0, math.pi/2, 0)), row major.
        let r = [0., 0., 1., 0., 1., 0., -1., 0., 0.];
        let v = axis_angle(&r);
        assert!((v[0]).abs() < 1e-9 && (v[1] - std::f64::consts::FRAC_PI_2).abs() < 1e-9 && v[2].abs() < 1e-9);
    }

    #[test]
    fn step_clock_keeps_the_least_delayed_report_and_follows_the_rate() {
        use std::time::Duration;
        let mut clock = ServerStepClock::default();
        assert!(clock.snapshot().is_none());
        let t0 = clock.origin;
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // On time at 0 s, then a report that sat in a queue for 0.5 s.
        clock.observe(10_000, at(0));
        clock.observe(10_240, at(1500));
        assert_eq!(clock.snapshot().unwrap().estimate(at(2000)), 10_480);
        // A fresher report raises the estimate at once.
        clock.observe(10_600, at(2000));
        assert_eq!(clock.snapshot().unwrap().estimate(at(2000)), 10_600);
        // A server stepping at 180 Hz is followed, not outrun.
        let mut slow = ServerStepClock::default();
        let s0 = slow.origin;
        for i in 0..=60u64 {
            slow.observe(50_000 + (i * 18) as u32, s0 + Duration::from_millis(i * 100));
        }
        let estimate = slow.snapshot().unwrap().estimate(s0 + Duration::from_millis(7000));
        assert!((i64::from(estimate) - 51_260).abs() <= 2, "{estimate}");
    }

    #[test]
    fn lead_covers_the_round_trip_in_whole_ticks_and_ignores_jitter() {
        use std::time::Duration;
        let lead = lead_steps(0, Duration::from_millis(150));
        assert_eq!(lead, 44);
        assert_eq!(lead % 4, 0);
        assert_eq!(lead_steps(lead, Duration::from_millis(160)), 44);
        assert_eq!(lead_steps(lead, Duration::from_millis(300)), 80);
        assert_eq!(lead_steps(0, Duration::ZERO), 8);
    }

    #[test]
    fn schedule_stamps_ticks_and_merges_sends_within_one_tick() {
        use std::time::Duration;
        let rtt = Duration::from_millis(100);
        let jump = |on: bool| if on { vec![ActionState { guid_index: 3, kind: 0, value: ActionValue::Bool(true) }] } else { vec![] };
        let mut schedule = InputSchedule::default();
        let frames = schedule.stamp(jump(false), 1001, rtt);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].client_step, 1000);
        assert_eq!(frames[0].server_step, 1000 + schedule.lead());
        // Same tick: the newest frame takes the new state.
        let frames = schedule.stamp(jump(true), 1003, rtt);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].actions.len(), 1);
        // An estimate that moved back never reuses an older step.
        let frames = schedule.stamp(jump(false), 990, rtt);
        assert_eq!((frames.len(), frames[0].client_step), (1, 1000));
        for step in (1004..1100).step_by(4) {
            schedule.stamp(jump(false), step, rtt);
        }
        let frames = schedule.stamp(jump(true), 1100, rtt);
        assert_eq!(frames.len(), REDUNDANT_FRAMES);
        assert!(frames.windows(2).all(|w| w[0].client_step == w[1].client_step + 4));
    }
}
