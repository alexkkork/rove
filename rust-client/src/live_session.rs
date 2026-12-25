//! Rust-owned live transport, authenticated-program dispatch and received world.
//!
//! Received scripts run through the session catalog. Optional own-character physics
//! runs on the world owner and hands its newest frame to the network owner.
//! Ping delivery and the available per-session observations are connected;
//! incomplete integrity coverage blocks replies. Reports distinguish this receiver
//! from a complete playable client.
use crate::{
    allocation::IssuedJoinAllocation,
    live_physics::{LocalPrediction, PredictionFrame},
    live_ping::{self, PingClock, PingWriter, SessionPingTelemetry},
    live_runtime::{LiveRuntime, RuntimeConfig},
    physics_sender,
    ping_responder::{decode_ping_packet, PingItem, PingResponder},
    program_check::{ProgramAuth, PublicTrust},
    session_integrity::SessionIntegrity,
};
use rove_client_core::{
    channels::{control_open, parse_control_open, CONTROL_CHANNEL, MAX_FRAME},
    journal::ReaderId,
    memory::{current_process_rss_bytes, peak_process_rss_bytes},
    property_acknowledgments::{PreparedPropertyAcks, PropertyAcknowledgments},
    replication_out::{
        contact_batch, replication_focus, request_character, streaming_ready, MarkerQueue,
        MarkerReadiness, StreamingEvidence,
    },
    rpc::{
        encode_reflected_signal, ClientReply, ReflectedSignal, RemoteResult, RpcOutboundKind,
        RpcSession, RpcTransport, ServerCall, ServerEvent,
    },
    session::{IngestOutcome, SessionCore, SessionRecord},
    timing::{SessionWireClock, TimeSyncProbe},
    transport::game::{GameConnection, GameReliableSender},
    transport::TransportError,
    wire::Reader,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};

const QUEUE_BYTES: usize = 8 * 1024 * 1024;
/// How long a closing session keeps reading frames the server sent before it
/// closed (its kick or disconnect reason).
const LATE_FRAME_WAIT: Duration = Duration::from_millis(500);
/// Longest idle wait of the world owner between checks for queued script RPCs.
const IDLE_RECEIVE_WAIT: Duration = Duration::from_millis(4);
const MAX_STREAMS: usize = 256;
const MAX_CHANNELS: usize = 64;
const BYTECODE_RANGE_CAPABILITY: u64 = 0x10_0000;
/// How long ISR packet delays are compared to place their steps.
const ISR_OFFSET_WINDOW: Duration = Duration::from_secs(3);

use crate::live_physics::physics_hz;

#[derive(Default)]
struct PhysicsOutput {
    latest: Option<(PredictionFrame, Instant)>,
    /// Own-character contact packets (reliable channel 7), in tick order.
    /// Never coalesced: each carries begin/end history.
    contacts: Vec<Vec<u8>>,
    produced: u64,
    coalesced: u64,
    /// (tick, server step) of input frames as the send loop stamped them,
    /// for the server-authority prediction's input history.
    input_stamps: Vec<(u64, u32)>,
    /// The send lead (steps) of the newest stamped input frame.
    input_lead: u32,
}

pub(crate) fn live_transport_allocation(
    issued: &IssuedJoinAllocation,
) -> Result<rove_client_core::transport::IssuedAllocation, String> {
    let mut allocation = crate::connection_probe::transport_allocation(issued)?;
    // Capabilities are a local offer, not an issued credential. The allocation
    // probe defaults to zero; this owner actually sends/handles the 13..14
    // bytecode range and must offer that implemented capability explicitly.
    allocation.capabilities = BYTECODE_RANGE_CAPABILITY | crate::input_sender::CAMERA_CAPABILITY;
    allocation.validate().map_err(|error| error.to_string())?;
    Ok(allocation)
}

struct Incoming {
    application: u8,
    channel: u32,
    payload: Vec<u8>,
    received_clock_word: u32,
    _budget: OwnedSemaphorePermit,
}
#[derive(Debug, Eq, PartialEq)]
struct EncodedRpcPacket {
    channel: u8,
    kind: RpcOutboundKind,
    payload: Vec<u8>,
    /// What the network inspector and the hold queue count it as.
    category: crate::net_inspector::Category,
    /// The inspector's summary, made only while its log is on.
    summary: Option<String>,
}

enum Effect {
    Pings {
        items: Vec<PingItem>,
        received_clock_word: u32,
        _budget: OwnedSemaphorePermit,
    },
    Reply {
        payload: Vec<u8>,
        program: bool,
        _budget: OwnedSemaphorePermit,
    },
    PropertyAck {
        prepared: PreparedPropertyAcks,
        _budget: OwnedSemaphorePermit,
    },
    StreamingReady {
        payload: Vec<u8>,
        _budget: OwnedSemaphorePermit,
    },
    Focus {
        payload: Vec<u8>,
    },
    RpcOutbound {
        callback_outcomes: (u64, u64, Option<String>),
        pending_report: Value,
        payloads: Vec<EncodedRpcPacket>,
        _budget: OwnedSemaphorePermit,
    },
    OwnedParts {
        records: Vec<Vec<u8>>,
        remote_step: Option<u32>,
        step: u32,
        contacts: Vec<Vec<u8>>,
        prepared_at: Instant,
        /// Records were encoded as AdaptivePV (not legacy PV) this tick.
        adaptive: bool,
        _budget: OwnedSemaphorePermit,
    },
    /// This tick's InputAction states and camera (server-authority places);
    /// the send loop stamps them with steps and encodes them with the
    /// negotiated capabilities.
    Input {
        actions: Vec<crate::input_sender::ActionState>,
        camera: Option<crate::input_sender::Camera>,
        clock: crate::input_sender::StepClockSnapshot,
        /// The world thread's id of this tick's input (`input_packets_built`).
        tick: u64,
    },
    Failed(&'static str),
}

/// An outgoing message the packet controls hold back (`net_inspector`),
/// complete with the sequence number it was given, so releasing it sends the
/// same bytes it would have sent then.
#[derive(Debug, PartialEq, Eq)]
enum HeldOut {
    Reliable { application: u8, channel: u32, payload: Vec<u8> },
    Datagram { wire: u32, sequence: u64, payload: Vec<u8> },
    /// Owned-part ISR, registered for delivery receipts when it is sent.
    Tracked { wire: u32, sequence: u64, payload: Vec<u8>, step: u32 },
    /// An unreliable remote event, sent through the ping writer's channel.
    Unreliable { payload: Vec<u8> },
}

impl HeldOut {
    fn size(&self) -> usize {
        match self {
            Self::Reliable { payload, .. }
            | Self::Datagram { payload, .. }
            | Self::Tracked { payload, .. }
            | Self::Unreliable { payload } => payload.len(),
        }
    }
    fn reliable(&self) -> bool {
        matches!(self, Self::Reliable { .. })
    }
}

// Application payload bytes only: the transport's per-connection UDP
// counters cannot attribute shared overhead to a particular subsystem.
#[derive(Default)]
struct PhysicsTraffic {
    received: u64,
    sent: u64,
    meter: crate::live_runtime::DataRateMeter,
}

impl PhysicsTraffic {
    fn receive(&mut self, app: u8, payload: &[u8]) {
        if app == 4 && matches!(crate::net_inspector::payload_id(payload), 133 | 134 | 189 | 231) {
            self.received = self.received.saturating_add(payload.len() as u64);
        }
    }

    fn sent(&mut self, bytes: usize) {
        self.sent = self.sent.saturating_add(bytes as u64);
    }

    fn publish(&mut self, now: Instant, runtime: &crate::live_runtime::SessionRtt) {
        if let Some((rx, tx)) = self.meter.sample(now, self.received, self.sent) {
            runtime.observe_physics_rates(rx, tx);
        }
    }
}

impl HeldOut {
    fn physics_bytes(&self) -> usize {
        match self {
            Self::Reliable { application: 4, channel: 7, .. }
            | Self::Datagram { wire: physics_sender::WIRE_ID, .. }
            | Self::Tracked { wire: crate::isr_sender::WIRE_ID, .. } => self.size(),
            _ => 0,
        }
    }
}

/// Diagnostic (rbx send parity): a real 0.751 client replicates its owned
/// character root as a `0xa1` ISR record on ch5 — the same channel/opcode as its
/// other owned parts — and NEVER sends anything on ch6. Rove instead sends the
/// root as a `0x1b` frame on ch6 (`physics_sender`), a steady detection tell.
/// When `ROVE_PHYSICS_A1` is set, Rove routes the owned root through the ISR
/// (`0xa1`/ch5) path and suppresses the `0x1b`/ch6 send, matching the real
/// client's physics-channel fingerprint.
///
/// OFF by default — and must STAY off as currently implemented. Live validation
/// (21 Dec, place 1818, two fresh accounts) showed this mode reliably **breaks the
/// connection**: the server resets the reliable channel ~1.6-2.25s in
/// (`reliable-frame-read-failed`, application 4 / channel 1, `stream_read_failed`),
/// while the unflagged `0x1b`/ch6 path runs clean for the full session. The ISR
/// reroute of the owned root (`a1_root_frames` was still 0 at the reset, so the
/// first owned-root ISR record the mode produces is already rejected) is malformed
/// against the server's expectations. Per the project rule, a rejected/malformed
/// record is a LOUDER tell than the `0x1b`/ch6 channel mismatch it tries to fix, so
/// the legacy path is kept. Reaching real ch5 `0xa1` parity needs the correct
/// owned-root ReplicationPV encoding (the root is NOT a plain ISR part), not this
/// injection — a separate RE task.
///
/// Humanoid state is NOT lost by this mode either way: the real client replicates
/// it as a reliable ch1 `0x82` property-change (`NetworkHumanoidState`), which Rove
/// already sends via `client-core/src/client_properties.rs` — independent of the
/// physics PV packet.
fn physics_a1_mode() -> bool {
    static MODE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| std::env::var_os("ROVE_PHYSICS_A1").is_some())
}

/// Replicate the LocalPlayer's `ChararacterRegionId` on ch5 0xa1 exactly as a
/// real 0.751 client does (a real client sends this every ISR tick on a
/// StreamingEnabled world; Rove was otherwise silent on ch5 self-reports).
/// Default-on after live validation (place 1818: 1362 records, all acked, 0
/// lost, 30s clean; baseline without it sends 0). `ROVE_NO_PLAYER_ISR` disables.
fn player_isr_mode() -> bool {
    static MODE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| std::env::var_os("ROVE_NO_PLAYER_ISR").is_none())
}

async fn send_held(
    item: HeldOut,
    sender: &GameReliableSender,
    connection: &GameConnection,
    delivery: &rove_client_core::transport::delivery::DatagramDelivery,
    ping_writer: &mut PingWriter,
    traffic: &mut PhysicsTraffic,
) -> Result<(), &'static str> {
    let bytes = item.physics_bytes();
    match item {
        HeldOut::Reliable { application, channel, payload } => sender
            .send(application, channel, &payload)
            .await
            .map_err(|_| "held-message-send-failed"),
        HeldOut::Datagram { wire, sequence, payload } => {
            connection.send_unreliable(wire, sequence, &payload).map_err(|_| "held-datagram-send-failed")
        }
        HeldOut::Tracked { wire, sequence, payload, step } => {
            connection.send_tracked(delivery, wire, sequence, &payload, step)
        }
        HeldOut::Unreliable { payload } => ping_writer.send_unreliable(sender, connection, &payload).await,
    }?;
    traffic.sent(bytes);
    Ok(())
}

/// What the send loop does with one controllable outgoing message: drop it
/// (frozen or blocked; before it gets a sequence number), queue it behind
/// a hold, or send it now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plan {
    Block,
    Hold,
    Send,
}

fn outbound_plan(
    category: crate::net_inspector::Category,
    queue: &crate::net_inspector::HoldQueue<HeldOut>,
) -> Plan {
    if crate::net_inspector::blocks(category) {
        Plan::Block
    } else if crate::net_inspector::must_hold(category, queue) {
        Plan::Hold
    } else {
        Plan::Send
    }
}

/// Queue a held message; anything the queue's limits push out goes back to
/// the caller to send now (see `HoldQueue::push`).
fn hold_message(queue: &mut crate::net_inspector::HoldQueue<HeldOut>, item: HeldOut) -> Vec<HeldOut> {
    let size = item.size();
    let reliable = item.reliable();
    let (release, dropped) = queue.push(Instant::now(), size, reliable, item);
    crate::net_inspector::note_held(1);
    crate::net_inspector::note_dropped(dropped.len() as u64);
    crate::net_inspector::set_hold_queue(queue.len(), queue.bytes());
    release
}

/// Record one outgoing message in the network inspector.
fn record_out(
    payload: &[u8],
    category: crate::net_inspector::Category,
    action: Option<crate::net_inspector::Action>,
    summary: impl FnOnce() -> String,
) {
    crate::net_inspector::packet(
        crate::net_inspector::Dir::Out,
        crate::net_inspector::payload_id(payload),
        category,
        payload.len(),
        action,
        || (summary(), Vec::new()),
    );
}

#[derive(Debug)]
struct SimulationStepClock {
    last_ms: Option<u32>,
    fractional_units: f64,
    step: u32,
    completed_intervals: u64,
}
impl SimulationStepClock {
    fn new() -> Self {
        Self {
            last_ms: None,
            fractional_units: 0.0,
            step: 0,
            completed_intervals: 0,
        }
    }
    fn advance(&mut self, now_ms: u32) -> Result<(), &'static str> {
        let Some(last) = self.last_ms else {
            self.last_ms = Some(now_ms);
            return Ok(());
        };
        let delta = now_ms
            .checked_sub(last)
            .ok_or("simulation-clock-regressed")?;
        let total = self.fractional_units + f64::from(delta) * 0.240;
        let whole = total.floor();
        self.fractional_units = total - whole;
        self.step = self.step.wrapping_add(whole as u32);
        self.completed_intervals = self.completed_intervals.saturating_add(1);
        self.last_ms = Some(now_ms);
        Ok(())
    }
    fn report(&self) -> Value {
        json!({"source":"completed_local_simulation_intervals","step":self.step,
            "units_per_second":240,"completed_intervals":self.completed_intervals,
            "native_scheduler_parity_verified":false})
    }
}

/// The real 0.751 client's ch1 reliable replication heartbeat: `0xd0 0x62`
/// followed by the current 240Hz replication clock as a 5-byte little-endian
/// integer (`seq` = low byte, `step` = the next 4 bytes). RE-confirmed from a
/// real-client capture: `[seq][step]` is one monotonic u40 counter at 240Hz.
fn replication_heartbeat_payload(clock: u64) -> [u8; 7] {
    let mut p = [0xd0u8, 0x62, 0, 0, 0, 0, 0];
    let c = clock & 0xFF_FF_FF_FF; // u32 step, then the end-of-items zero
    p[2..7].copy_from_slice(&c.to_le_bytes()[..5]);
    p
}

/// The captured item encoders in this file are written with the shuffled ids of
/// the real client's captured connection. The server sends Rove raw ids (`0x83`
/// plus the item kind, observed live 21 Dec), so outgoing items must use them
/// too. Packet `0xd0` is `0x83`; item `0x62` is kind 35 (server step) and `0x01`
/// is kind 5 (ping), from the 0.751 client's tables at 0x10614188C/0x10614198C.
fn raw_item_ids(mut payload: Vec<u8>) -> Vec<u8> {
    if let [packet @ 0xd0, item, ..] = payload.as_mut_slice() {
        let kind = match *item {
            0x62 => 35,
            0x01 => 5,
            _ => return payload,
        };
        *packet = 0x83;
        *item = kind;
    }
    payload
}

/// The real 0.751 client's ch10 reliable "f7" keepalive — the rbx-rtcio
/// fixed-236-byte cover-traffic keepalive a real client sends ~every 6s. RE 21
/// Dec (capture hooks-1797837454401, place 1818): the framing/XOR/padding are
/// the rbx-rtcio obfuscation layer (NOT the RakNet DatagramHeaderFormat — that
/// is the main game channel); reconstruction is byte-exact against the capture.
/// Layout (236 bytes):
///   [0xf7][8B token][0xbd][0xff 0xff][2B seq BE][28B region ^ ks][194B rand pad]
/// where `ks = [token[3],token[0],token[1],token[2]]` (period 4) obfuscates ONLY
/// the 28-byte region. `token` is a fresh per-packet random nonce (the server
/// decodes the region with it); `seq` is a 16-bit value the server echoes back
/// verbatim; the region is self-contained filler (7x 0x80000000 with g0's low
/// byte a nonce, plus slow high-bit counters in g1/g2/g6); the 194-byte pad is
/// CSPRNG cover traffic the server ignores. Confirmed: this reproduces the real
/// send#0..#5 byte-for-byte.
/// The three ch10 keepalive opcodes the real 0.751 client interleaves into the
/// keepalive stream (ground truth: f7 ~77%, af ~12%, ad ~10%). All are the same
/// 236-byte rbx-rtcio cover-traffic keepalive family with the identical
/// token-derived keystream `[t3,t0,t1,t2]` over the 28-byte region; they differ
/// only in header layout and the region's fixed filler word (f7=0x80000000,
/// af=0x40000000, ad=0x20000000). Sending only f7 (the previous behaviour) never
/// emits the af/ad variants, which a detector could flag. RE-cracked + verified
/// byte-exact against all 59 captured samples (big capture hooks-1797859645422).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ch10Op {
    F7,
    Af,
    Ad,
}

/// Build one 236-byte ch10 keepalive. `token`/`pad` are fresh per-packet nonces;
/// `seq` (raw 2 bytes, as sent) and `region` (28-byte plaintext) are replayed
/// byte-exact from the ground-truth capture. Header layout per opcode:
///   f7: `[f7][token:8][bd][ff ff][seq:2]`
///   af: `[af 7b][token:8][ff ff][seq:2]`
///   ad: `[ad f6][ff ff][seq:2][token:8]`
/// The 28-byte region (XOR the keystream) sits at `[14..42]` and the 194-byte
/// CSPRNG pad at `[42..236]` for all three. The server decodes the region with
/// the token and ignores the pad.
fn ch10_build(op: Ch10Op, token: [u8; 8], seq: [u8; 2], region: &[u8; 28], pad: &[u8; 194]) -> [u8; 236] {
    let mut p = [0u8; 236];
    match op {
        Ch10Op::F7 => {
            p[0] = 0xf7;
            p[1..9].copy_from_slice(&token);
            p[9] = 0xbd;
            p[10] = 0xff;
            p[11] = 0xff;
            p[12..14].copy_from_slice(&seq);
        }
        Ch10Op::Af => {
            p[0] = 0xaf;
            p[1] = 0x7b;
            p[2..10].copy_from_slice(&token);
            p[10] = 0xff;
            p[11] = 0xff;
            p[12..14].copy_from_slice(&seq);
        }
        Ch10Op::Ad => {
            p[0] = 0xad;
            p[1] = 0xf6;
            p[2] = 0xff;
            p[3] = 0xff;
            p[4..6].copy_from_slice(&seq);
            p[6..14].copy_from_slice(&token);
        }
    }
    let ks = [token[3], token[0], token[1], token[2]];
    for i in 0..28 {
        p[14 + i] = region[i] ^ ks[i % 4];
    }
    p[42..236].copy_from_slice(pad);
    p
}

/// Backwards-compatible f7-only builder (the unit test and the schedule use the
/// general `ch10_build`). `seq` is the big-endian 16-bit value as sent.
#[cfg(test)]
fn ch10_keepalive_payload(token: [u8; 8], seq: u16, region: &[u8; 28], pad: &[u8; 194]) -> [u8; 236] {
    ch10_build(Ch10Op::F7, token, seq.to_be_bytes(), region, pad)
}

/// Ground-truth keepalives as `(raw 2-byte seq, plaintext 28-byte region)`,
/// replayed with a fresh random token + pad per send so Rove emits byte-exact
/// real-client keepalive content rather than nothing (f7) or only one opcode.
/// The region is self-contained filler; the server decodes it with the token.
/// RE-validated byte-exact.
const CH10_F7: [([u8; 2], [u8; 28]); 6] = [
    ([0xdf,0xff], [0x5c,0,0,0x80, 0,0,0,0x80, 0,0,0,0x80, 0,0,0,0x80, 0,0,0,0x80, 0,0,0,0x80, 0,0,0,0x80]),
    ([0xbf,0xff], [0x9e,0,0,0xc0, 0,0,0,0xa0, 0,0,0,0x90, 0,0,0,0x80, 0,0,0,0x80, 0,0,0,0xa0, 0x01,0,0,0x10]),
    ([0x7f,0xff], [0x48,0,0,0x40, 0,0,0,0xe0, 0,0,0,0xb0, 0,0,0,0x80, 0,0,0,0x80, 0,0,0,0xa0, 0x01,0,0,0x15]),
    ([0x3f,0xff], [0xcf,0,0,0xc0, 0x01,0,0,0x20, 0,0,0,0xd0, 0,0,0,0x80, 0,0,0,0x80, 0,0,0,0xa0, 0x01,0,0,0x23]),
    ([0x1f,0xff], [0xaa,0,0,0, 0x01,0,0,0x40, 0,0,0,0xe0, 0,0,0,0x80, 0,0,0,0x80, 0,0,0,0xa0, 0x01,0,0,0x23]),
    ([0xff,0xfe], [0x1c,0,0,0x40, 0x01,0,0,0x60, 0,0,0,0xf0, 0,0,0,0x80, 0,0,0,0x80, 0,0,0,0xa0, 0x01,0,0,0x23]),
];

const CH10_AF: [([u8; 2], [u8; 28]); 7] = [
    ([0xcf,0xff], [0xa9,0x00,0x00,0x00,0x00,0x00,0x00,0x60,0x00,0x00,0x00,0x50,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x7a,0x01,0x00,0x00,0xde]),
    ([0x4f,0xff], [0x37,0x00,0x00,0x00,0x01,0x00,0x00,0xe0,0x00,0x00,0x00,0x10,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x75,0x01,0x00,0x00,0xe0]),
    ([0xcf,0xfe], [0x87,0x00,0x00,0x00,0x02,0x00,0x00,0x60,0x01,0x00,0x00,0xd0,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x75,0x01,0x00,0x00,0xe0]),
    ([0x4f,0xfe], [0x0b,0x00,0x00,0x00,0x03,0x00,0x00,0xe0,0x01,0x00,0x00,0x90,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x75,0x01,0x00,0x00,0xe0]),
    ([0x4f,0xfd], [0xc8,0x00,0x00,0x00,0x05,0x00,0x00,0xe0,0x02,0x00,0x00,0x10,0x01,0x00,0x00,0x40,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x75,0x01,0x00,0x80,0xe3]),
    ([0xcf,0xfc], [0x03,0x00,0x00,0x00,0x06,0x00,0x00,0x60,0x03,0x00,0x00,0xd0,0x01,0x00,0x00,0x40,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x75,0x01,0x00,0x00,0xdf]),
    ([0x4f,0xfc], [0xa8,0x00,0x00,0x00,0x07,0x00,0x00,0xe0,0x03,0x00,0x00,0x90,0x01,0x00,0x00,0x40,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x75,0x01,0x00,0x00,0xdf]),
];

const CH10_AD: [([u8; 2], [u8; 28]); 6] = [
    ([0xd7,0xff], [0xd6,0x00,0x00,0x60,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x30,0x00,0x00,0x00,0x20,0x00,0x00,0x00,0x20,0x00,0x00,0x00,0xbd,0x00,0x00,0x80,0x6f]),
    ([0x87,0xff], [0x51,0x00,0x00,0xc0,0x00,0x00,0x00,0x50,0x00,0x00,0x00,0x18,0x00,0x00,0x00,0x20,0x00,0x00,0x00,0x20,0x00,0x00,0x80,0xba,0x00,0x00,0x00,0x70]),
    ([0x37,0xff], [0x39,0x00,0x00,0xa0,0x01,0x00,0x00,0xe0,0x00,0x00,0x00,0x40,0x00,0x00,0x00,0x20,0x00,0x00,0x00,0x20,0x00,0x00,0x80,0xba,0x00,0x00,0x00,0x70]),
    ([0xe7,0xfe], [0x25,0x00,0x00,0x00,0x02,0x00,0x00,0x30,0x01,0x00,0x00,0xa8,0x00,0x00,0x00,0x20,0x00,0x00,0x00,0x20,0x00,0x00,0x80,0xba,0x00,0x00,0x40,0x70]),
    ([0x97,0xfe], [0xd9,0x00,0x00,0xe0,0x02,0x00,0x00,0x40,0x01,0x00,0x00,0x90,0x00,0x00,0x00,0x20,0x00,0x00,0x00,0x20,0x00,0x00,0x80,0xba,0x00,0x00,0xc0,0x71]),
    ([0x47,0xfe], [0x15,0x00,0x00,0x40,0x03,0x00,0x00,0x90,0x01,0x00,0x00,0xf8,0x00,0x00,0x00,0x20,0x00,0x00,0x00,0x20,0x00,0x00,0x80,0xba,0x00,0x00,0x80,0xef]),
];

/// Opcode interleave matching the observed ~46:7:6 ratio (≈7:1:1 per cycle):
/// mostly f7 with an occasional af and ad, as the real client sends them.
const CH10_SCHEDULE: [Ch10Op; 9] = [
    Ch10Op::F7, Ch10Op::F7, Ch10Op::Af, Ch10Op::F7, Ch10Op::Ad,
    Ch10Op::F7, Ch10Op::F7, Ch10Op::F7, Ch10Op::F7,
];

/// SplitMix64 fill for the ch10 keepalive's per-packet token nonce and cover
/// padding. Not crypto-grade, but the server uses the token only to decode the
/// region and ignores the pad, so high-entropy filler is sufficient.
fn ch10_rand_fill(state: &mut u64, out: &mut [u8]) {
    for chunk in out.chunks_mut(8) {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let b = z.to_le_bytes();
        for (i, c) in chunk.iter_mut().enumerate() {
            *c = b[i];
        }
    }
}

/// The real 0.751 client's ch3 reliable **client-telemetry** record (static RE +
/// byte-exact ground-truth 21 Dec, capture hooks-1797837454401, place 1818).
/// Despite sharing the `0xd0` reliable-replication data-packet id, this is NOT a
/// physics/CFrame record — it is a periodic client-stats block the replicator
/// attaches to the reliable stream (~every 505ms, ~2/s, always-on). IDA chain:
/// item fill `sub_104FDF740`, encoder `sub_104FDFA00` (ClientReplicator
/// telemetry-item serialize, item vtable `off_106D59568` slot 8); the trailing
/// f32 is `task_vm_info.phys_footprint / 2^20` — the process's physical memory
/// footprint in MiB (the "converging" value an earlier sweep mistook for a
/// clock-offset estimator was just memory climbing during asset stream-in and
/// plateauing once the place finished loading).
///
/// Wire layout (45 bytes), byte-exact against the real capture
/// (`d00116f20700000000 0000f20700001383704235275242257b17420000 0000ffffffff01f5070000 8f93974400`):
/// ```text
///  0      0xd0 0x01 0x16    header: reliable-repl data id / subtype 1 / item type 22
///  3..7   A   (u32 LE ms)   ms clock = floor(monotonic_seconds * 1000)
///  7..11  00 00 00 00       high dword of the 8-byte item id (always 0)
/// 11..15  A   (u32 LE ms)   same clock, resampled as the item send time (A == A2)
/// 15..19  f32 AverageFPS    ~60 for a healthy client (ramps from join, settles ~60)
/// 19..23  f32 frame stat    ~60
/// 23..27  f32 frame stat    ~60
/// 27..31  00 00 00 00       reserved
/// 31..35  u32 flags         OR of debug/feature DFInt/FFlag globals (0xffffffff observed)
/// 35      0x01              bool (item+92)
/// 36..40  B   (u32 LE ms)   a second ms sample taken at flush (B ~= A + 3)
/// 40..44  f32 memory MiB    phys_footprint / 2^20
/// 44      0x00              trailing byte
/// ```
fn ch3_telemetry_payload(
    a_ms: u32,
    b_ms: u32,
    fps: [f32; 3],
    flags: u32,
    flag_bool: u8,
    mem_mib: f32,
) -> [u8; 45] {
    let mut p = [0u8; 45];
    p[0] = 0xd0;
    p[1] = 0x01;
    p[2] = 0x16;
    p[3..7].copy_from_slice(&a_ms.to_le_bytes());
    // [7..11] stays zero: the high dword of the u64 item id.
    p[11..15].copy_from_slice(&a_ms.to_le_bytes());
    p[15..19].copy_from_slice(&fps[0].to_le_bytes());
    p[19..23].copy_from_slice(&fps[1].to_le_bytes());
    p[23..27].copy_from_slice(&fps[2].to_le_bytes());
    // [27..31] stays zero.
    p[31..35].copy_from_slice(&flags.to_le_bytes());
    p[35] = flag_bool;
    p[36..40].copy_from_slice(&b_ms.to_le_bytes());
    p[40..44].copy_from_slice(&mem_mib.to_le_bytes());
    // [44] stays zero.
    p
}

/// The second ch3 reliable client-stats record a real 0.751 client emits
/// (`0xd0 0xe5 0x01`, 49 bytes, ~510ms), a sibling of the `0xd0 0x01 0x16`
/// telemetry item (same ClientReplicator type-5 family; wire tag `0xe5` is the
/// drain-assigned framing byte, flag `0x01` sets bit0 so the X-triple is
/// present). Layout confirmed against the real deserializer `sub_104FDFE18`
/// and byte-for-byte against the ground-truth capture:
///   [0..3]  `d0 e5 01`            opcode / item tag / flag (bit0 = X-triple present)
///   [3..11] u64 item id           monotonic ms in the low dword, high dword 0
///   [11..15] +48                  a second sample of the same ms clock (==id, ±1)
///   [15..19]/[19..23]/[23..27]    X1/X2/X3: three near-equal subsystem elapsed-ms
///                                 clocks (Heartbeat/Physics/Render; real records
///                                 show them equal as often as a few ms apart)
///   [27..43] +68/+72/+76/+96      zero
///   [43..47] +100                 a small per-record u32 (0 in the capture)
///   [47] count (+104)             0x01 on ch3, 0x00 on the paired ch1 copy
///   [48]                          trailing zero
fn ch3_stats_e501_payload(
    id_ms: u32,
    x1_ms: u32,
    x2_ms: u32,
    x3_ms: u32,
    field_100: u32,
    count: u8,
) -> [u8; 49] {
    let mut p = [0u8; 49];
    p[0] = 0xd0;
    p[1] = 0xe5;
    p[2] = 0x01;
    p[3..7].copy_from_slice(&id_ms.to_le_bytes());
    // [7..11] stays zero: the high dword of the u64 item id.
    p[11..15].copy_from_slice(&id_ms.to_le_bytes());
    p[15..19].copy_from_slice(&x1_ms.to_le_bytes());
    p[19..23].copy_from_slice(&x2_ms.to_le_bytes());
    p[23..27].copy_from_slice(&x3_ms.to_le_bytes());
    // [27..43] stays zero (+68/+72/+76/+96).
    p[43..47].copy_from_slice(&field_100.to_le_bytes());
    p[47] = count;
    // [48] stays zero.
    p
}

/// Sim steps the published replication clock must advance before the next ch1
/// heartbeat fires. Median step-delta in the 16,740-heartbeat ground-truth
/// capture; see the emitter for why the cadence is step-coupled, not timed.
const HEARTBEAT_STEP_INTERVAL: u64 = 20;
/// Wall-clock backstop: if the sim has not advanced `HEARTBEAT_STEP_INTERVAL`
/// steps within this window (a stalled or paused simulation) emit anyway, so a
/// quiet session never drifts toward the 20s QUIC idle timeout. Normal play
/// advances 20 steps (~83ms at 240Hz) long before this, so the step path, not
/// the backstop, drives cadence whenever the sim is running.
const HEARTBEAT_BACKSTOP: Duration = Duration::from_millis(2000);

/// Whether a ch1 heartbeat is due: the published replication step has advanced
/// at least `HEARTBEAT_STEP_INTERVAL` since the last send, or the wall-clock
/// backstop has elapsed. Pure so the cadence decision is unit-testable apart
/// from the async send loop. Uses wrapping subtraction so a u40 clock wrap is
/// still treated as forward progress.
fn heartbeat_due(step: u64, last_sent_step: u64, backstop_elapsed: bool) -> bool {
    backstop_elapsed || step.wrapping_sub(last_sent_step) >= HEARTBEAT_STEP_INTERVAL
}

/// Experimental cadence model (ROVE_HEARTBEAT_JITTER): the step-coupled emitter
/// on a steady headless sim produces near-constant spacing (measured stdev
/// ~22ms) whereas the real client's inter-heartbeat gaps have mean ~92ms /
/// stdev ~50ms (CV ~0.54) with a ~9% secondary mode at 150-250ms (skipped
/// beats) and a sub-20ms burst mode (catch-up beats).
///
/// GROUND TRUTH (21 Dec, 13,091-gap real-client capture hooks-1797716587447):
/// the real gaps are **IID** — lag-1 autocorrelation measured at -0.009 (lags
/// 2/3/5 also ≈0), and a stall is NOT followed by a catch-up burst more often
/// than baseline (P(burst|prev stall)=8.3% vs 10.0% baseline). An earlier
/// version of this model used a regime machine that forced a burst after every
/// stall (`burst_left`); that injects a negative autocorrelation the real
/// client does not have — i.e. the "memory" was itself a tell. This model
/// therefore draws every interval INDEPENDENTLY from the marginal mixture (no
/// cross-interval state), matching both the real marginal histogram AND its
/// flat autocorrelation. Deterministic xorshift PRNG, no deps.
struct HeartbeatCadenceModel {
    rng: u64,
}

impl HeartbeatCadenceModel {
    fn new(seed: u64) -> Self {
        Self { rng: seed | 1 }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    /// Uniform in [0,1).
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Milliseconds until the next heartbeat, drawn IID from the real marginal
    /// mixture. The model shape (mean ~90ms, stdev ~43ms) is slightly tighter
    /// than the real source (mean ~92ms, stdev ~50ms); the async send loop fires
    /// each heartbeat at the first iteration after the deadline, adding a small
    /// right-skewed latency on top. No cross-call state ⇒ successive gaps are
    /// independent (flat autocorrelation), matching the measured real client.
    fn next_interval_ms(&mut self) -> f64 {
        let r = self.unit();
        if r < 0.045 {
            // Sub-20ms catch-up burst mode (~4.5%), drawn INDEPENDENTLY — the
            // real gaps are IID (lag-1 acf ~0), so bursts are not coupled to a
            // preceding stall; they occur at their marginal rate.
            5.0 + self.unit() * 14.0
        } else if r < 0.056 {
            // Long-tail stall (~1.1%, rarely ~1s+).
            let s = self.unit();
            if s < 0.9 { 235.0 + s * 140.0 } else { 380.0 + self.unit() * 450.0 }
        } else if r < 0.146 {
            // Skipped-beat secondary mode (~9%), 148-238ms.
            148.0 + self.unit() * 90.0
        } else if r < 0.201 {
            // 100-150ms shoulder (~5.5%).
            100.0 + self.unit() * 48.0
        } else if r < 0.224 {
            // minor 20-60ms band (~2.3%).
            20.0 + self.unit() * 40.0
        } else {
            // Dominant mode (~77.6%): triangular around ~79ms, span ~57-101ms.
            57.0 + (self.unit() + self.unit()) * 0.5 * 44.0
        }
    }
}

#[derive(Default)]
struct PingCounts {
    requests: u64,
    responses: u64,
    unsupported: u64,
}
impl PingCounts {
    fn observe(&mut self, kind: u8, flags: u8) {
        if kind == 6 || flags & 1 != 0 {
            self.responses += 1;
        } else {
            self.requests += 1;
            if flags != 0 {
                self.unsupported += 1;
            }
        }
    }
    fn from_packet(payload: &[u8]) -> Result<Self, &'static str> {
        let parse = || -> Result<Self, rove_client_core::wire::WireError> {
            let mut reader = Reader::new(payload);
            if reader.u8()? != 131 {
                return Err(rove_client_core::wire::WireError::new("not ping data"));
            }
            let mut counts = Self::default();
            for _ in 0..=64 {
                let kind = reader.u8()?;
                if kind == 0 {
                    reader.finish()?;
                    return Ok(counts);
                }
                if !matches!(kind, 5 | 6) || counts.requests + counts.responses >= 64 {
                    return Err(rove_client_core::wire::WireError::new(
                        "invalid ping kind or count",
                    ));
                }
                let flags = reader.u8()?;
                if flags & !0x1f != 0 {
                    return Err(rove_client_core::wire::WireError::new("invalid ping flags"));
                }
                reader.u64()?;
                reader.u32()?;
                if flags & 1 != 0 {
                    for _ in 0..6 {
                        reader.u32()?;
                    }
                } else if flags & 2 != 0 {
                    for _ in 0..3 {
                        let stat = reader.f32()?;
                        if !stat.is_finite() {
                            return Err(rove_client_core::wire::WireError::new(
                                "non-finite ping client stat",
                            ));
                        }
                    }
                }
                reader.u32()?;
                reader.u32()?;
                if reader.u8()? > 1 {
                    return Err(rove_client_core::wire::WireError::new(
                        "invalid ping channel",
                    ));
                }
                if flags & 4 != 0 {
                    reader.u32()?;
                }
                if flags & 0x10 != 0 {
                    let extra_f32 = reader.f32()?;
                    if !extra_f32.is_finite() {
                        return Err(rove_client_core::wire::WireError::new(
                            "non-finite ping extra float",
                        ));
                    }
                }
                if flags & 0x08 != 0 {
                    let tracer_marker = reader.u8()?;
                    if tracer_marker > 1 {
                        return Err(rove_client_core::wire::WireError::new(
                            "invalid ping tracer marker",
                        ));
                    }
                    if tracer_marker == 1 && reader.remaining() >= 4 {
                        let pos = reader.position();
                        let raw_len = u32::from_le_bytes(
                            reader.slice()[pos..pos + 4]
                                .try_into()
                                .expect("4-byte tracer length"),
                        ) as usize;
                        let _ = reader.take(raw_len.min(reader.remaining()))?;
                    }
                }
                counts.observe(kind, flags);
            }
            Err(rove_client_core::wire::WireError::new("unterminated pings"))
        };
        parse().map_err(|_| "ping-packet-rejected")
    }
}

/// The sole owner of this session's received world. An optional VM consumer
/// receives one initial globals snapshot followed by bounded ordered deltas.
use crate::stage_timing::StageTiming;

const MAX_PHYSICS_PACKET_ROOTS: usize = 256;
const MAX_RECEIVED_TOUCH_TRANSITIONS: usize = 256;
const MAX_TRACKED_REMOTE_PHYSICS_ROOTS: usize = 64;
const MAX_DIRTY_REMOTE_PHYSICS_POSES: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DecodedPhysicsRoot {
    pub guid: (u32, u32),
    pub humanoid_state: u8,
    pub isolated: bool,
    pub position: [f64; 3],
    pub rotation: [f64; 9],
    pub linear_velocity: [f64; 3],
    pub angular_velocity: [f64; 3],
    pub world_space: bool,
    pub reference_guid: Option<(u32, u32)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DecodedPhysicsPacket {
    pub roots: Vec<DecodedPhysicsRoot>,
    pub stopped_at_complex_subtree: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
struct RemotePhysicsPose {
    position: [f64; 3],
    linear_velocity: [f64; 3],
    angular_velocity: [f64; 3],
    humanoid_state: u8,
    isolated: bool,
    world_space: bool,
    remote_timestamp_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DecodedTouchTransition {
    pub first: (u32, u32),
    pub second: (u32, u32),
    pub state: u8,
}

fn read_wire_guid(reader: &mut Reader<'_>) -> Result<Option<(u32, u32)>, &'static str> {
    let scope = reader.varuint(32).map_err(|_| "invalid-guid-scope")? as u32;
    if scope == 0 {
        return Ok(None);
    }
    if scope == u32::MAX {
        return Err("invalid-guid-scope");
    }
    let index = reader.u32().map_err(|_| "truncated-guid-index")?;
    Ok(Some((scope, index)))
}

fn decode_compact_position(reader: &mut Reader<'_>) -> Result<[f64; 3], &'static str> {
    let header = reader.u8().map_err(|_| "truncated-physics-position")?;
    let exponent = i32::from(header >> 3);
    let width: u32 = if exponent <= 4 {
        10
    } else if exponent <= 10 {
        16
    } else {
        21
    };
    let (ux, uy, uz) = match width {
        10 => {
            let word = reader.u32().map_err(|_| "truncated-physics-position")?;
            ((word >> 20) & 0x3ff, (word >> 10) & 0x3ff, word & 0x3ff)
        }
        16 => {
            let x = u32::from(reader.u16().map_err(|_| "truncated-physics-position")?);
            let y = u32::from(reader.u16().map_err(|_| "truncated-physics-position")?);
            let z = u32::from(reader.u16().map_err(|_| "truncated-physics-position")?);
            (x, y, z)
        }
        21 => {
            let w0 = reader.u32().map_err(|_| "truncated-physics-position")?;
            let w1 = reader.u32().map_err(|_| "truncated-physics-position")?;
            let x = (w0 >> 11) & 0x1f_ffff;
            let y = ((w0 & 0x7ff) << 10) | ((w1 >> 21) & 0x3ff);
            let z = w1 & 0x1f_ffff;
            (x, y, z)
        }
        _ => unreachable!(),
    };
    let scale = f64::from((1_u32 << width) - 1);
    let divisor = (2.0_f64).powi(exponent);
    let unpack = |raw: u32, negative: bool| -> f64 {
        let signed = if negative {
            (raw as i32) - (1_i32 << width)
        } else {
            raw as i32
        };
        (f64::from(signed) / scale) * divisor
    };
    let out = [
        unpack(ux, (header & 4) != 0),
        unpack(uy, (header & 2) != 0),
        unpack(uz, (header & 1) != 0),
    ];
    if !out.iter().all(|v| v.is_finite()) {
        return Err("invalid-physics-position");
    }
    Ok(out)
}

fn decode_compact_velocity(reader: &mut Reader<'_>) -> Result<[f64; 3], &'static str> {
    let header = reader.u8().map_err(|_| "truncated-physics-velocity")?;
    if header == 0 {
        return Ok([0.0, 0.0, 0.0]);
    }
    let body = reader.u32().map_err(|_| "truncated-physics-velocity")?;
    let exponent = i32::from(header >> 4) - 1;
    let divisor = (2.0_f64).powi(exponent);
    let sign_extend_12 = |raw: u32| -> i32 { ((raw << 20) as i32) >> 20 };
    let ux = (body >> 20) & 0xfff;
    let uy = (body >> 8) & 0xfff;
    let uz = (((body & 0xff) << 4) | u32::from(header & 0x0f)) & 0xfff;
    let out = [
        (f64::from(sign_extend_12(ux)) / 2047.0) * divisor,
        (f64::from(sign_extend_12(uy)) / 2047.0) * divisor,
        (f64::from(sign_extend_12(uz)) / 2047.0) * divisor,
    ];
    if !out.iter().all(|v| v.is_finite()) {
        return Err("invalid-physics-velocity");
    }
    Ok(out)
}

fn decode_compact_rotation(reader: &mut Reader<'_>) -> Result<[f64; 9], &'static str> {
    let low = reader.u16().map_err(|_| "truncated-physics-rotation")?;
    let high = reader.u32().map_err(|_| "truncated-physics-rotation")?;
    let omitted = ((high >> 30) & 0x3) as usize;
    let packed = [
        u32::from(low) & 0x7fff,
        (high >> 15) & 0x7fff,
        high & 0x7fff,
    ];
    let sign_extend_15 = |raw: u32| -> i32 { ((raw << 17) as i32) >> 17 };
    let mut q = [0.0_f64; 4];
    let mut next = 0usize;
    let mut sum_sq = 0.0_f64;
    for (index, slot) in q.iter_mut().enumerate() {
        if index == omitted {
            continue;
        }
        let component = (f64::from(sign_extend_15(packed[next])) / 16383.0) * 0.70710677_f64;
        *slot = component;
        sum_sq += component * component;
        next += 1;
    }
    q[omitted] = (1.0 - sum_sq).max(0.0).sqrt();
    let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if !norm.is_finite() || norm <= 0.0 {
        return Err("invalid-physics-rotation");
    }
    let [x, y, z, w] = q.map(|v| v / norm);
    Ok([
        1.0 - 2.0 * (y * y + z * z),
        2.0 * (x * y - z * w),
        2.0 * (x * z + y * w),
        2.0 * (x * y + z * w),
        1.0 - 2.0 * (x * x + z * z),
        2.0 * (y * z - x * w),
        2.0 * (x * z - y * w),
        2.0 * (y * z + x * w),
        1.0 - 2.0 * (x * x + y * y),
    ])
}

pub(crate) fn decode_received_physics_packet(
    payload: &[u8],
) -> Result<DecodedPhysicsPacket, &'static str> {
    if payload.len() > MAX_FRAME {
        return Err("physics-packet-too-large");
    }
    let mut reader = Reader::new(payload);
    if !matches!(
        reader.u8().map_err(|_| "empty-physics-packet")?,
        0x85 | 0xe7
    ) {
        return Err("invalid-physics-packet-id");
    }
    let mut roots = Vec::new();
    for _ in 0..MAX_PHYSICS_PACKET_ROOTS {
        let guid = match read_wire_guid(&mut reader) {
            Ok(Some(guid)) => guid,
            Ok(None) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: false,
                });
            }
            Err(err) if roots.is_empty() => return Err(err),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let header = match reader.take(5) {
            Ok(bytes) => bytes,
            Err(_) if roots.is_empty() => return Err("truncated-physics-root-header"),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let [cached_flag, has_current, humanoid_state, motor_count, rot_mode] =
            [header[0], header[1], header[2], header[3], header[4]];
        if cached_flag != 0 || has_current != 1 || motor_count != 0 || rot_mode > 1 {
            return Ok(DecodedPhysicsPacket {
                roots,
                stopped_at_complex_subtree: true,
            });
        }
        let position = match decode_compact_position(&mut reader) {
            Ok(pos) => pos,
            Err(err) if roots.is_empty() => return Err(err),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let rotation = if rot_mode == 0 {
            match decode_compact_rotation(&mut reader) {
                Ok(rot) => rot,
                Err(err) if roots.is_empty() => return Err(err),
                Err(_) => {
                    return Ok(DecodedPhysicsPacket {
                        roots,
                        stopped_at_complex_subtree: true,
                    });
                }
            }
        } else {
            physics_sender::IDENTITY
        };
        let linear_velocity = match decode_compact_velocity(&mut reader) {
            Ok(vel) => vel,
            Err(err) if roots.is_empty() => return Err(err),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let angular_velocity = match decode_compact_velocity(&mut reader) {
            Ok(vel) => vel,
            Err(err) if roots.is_empty() => return Err(err),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let world_ref = match read_wire_guid(&mut reader) {
            Ok(reference) => reference,
            Err(err) if roots.is_empty() => return Err(err),
            Err(_) => {
                return Ok(DecodedPhysicsPacket {
                    roots,
                    stopped_at_complex_subtree: true,
                });
            }
        };
        let isolated = (humanoid_state & 0x20) != 0;
        roots.push(DecodedPhysicsRoot {
            guid,
            humanoid_state,
            isolated,
            position,
            rotation,
            linear_velocity,
            angular_velocity,
            world_space: world_ref.is_none(),
            reference_guid: world_ref,
        });
        if !isolated {
            match read_wire_guid(&mut reader) {
                Ok(None) => {}
                Ok(Some(_)) | Err(_) => {
                    return Ok(DecodedPhysicsPacket {
                        roots,
                        stopped_at_complex_subtree: true,
                    });
                }
            }
        }
    }
    let stopped_at_complex_subtree = !matches!(read_wire_guid(&mut reader), Ok(None));
    Ok(DecodedPhysicsPacket {
        roots,
        stopped_at_complex_subtree,
    })
}

pub(crate) fn decode_received_touches_packet(
    payload: &[u8],
) -> Result<Vec<DecodedTouchTransition>, &'static str> {
    if payload.len() > MAX_FRAME {
        return Err("touch-packet-too-large");
    }
    let mut reader = Reader::new(payload);
    if !matches!(reader.u8().map_err(|_| "empty-touch-packet")?, 134 | 189) {
        return Err("invalid-touch-packet-id");
    }
    let mut transitions = Vec::new();
    for _ in 0..=MAX_RECEIVED_TOUCH_TRANSITIONS {
        let Some(first) = read_wire_guid(&mut reader)? else {
            reader.finish().map_err(|_| "trailing-touch-packet-bytes")?;
            return Ok(transitions);
        };
        let second = read_wire_guid(&mut reader)?.ok_or("null-second-touch-participant")?;
        if first == second {
            return Err("identical-touch-participants");
        }
        let state = reader.u8().map_err(|_| "truncated-touch-state")?;
        if state > 4 {
            return Err("invalid-touch-state");
        }
        if transitions.len() >= MAX_RECEIVED_TOUCH_TRANSITIONS {
            return Err("touch-transition-batch-limit");
        }
        transitions.push(DecodedTouchTransition {
            first,
            second,
            state,
        });
    }
    Err("unterminated-touch-packet")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DecodedClusterPacket {
    pub terrain_guid: (u32, u32),
    pub streaming_sub_id: Option<u8>,
    pub streaming_extra: Option<i32>,
    pub compressed_len: u32,
    pub uncompressed_len: u32,
}

pub(crate) fn decode_received_cluster_packet(
    payload: &[u8],
) -> Result<DecodedClusterPacket, &'static str> {
    if payload.len() > MAX_FRAME {
        return Err("cluster-packet-too-large");
    }
    let mut reader = Reader::new(payload);
    if reader.u8().map_err(|_| "empty-cluster-packet")? != 141 {
        return Err("invalid-cluster-packet-id");
    }
    let terrain_guid = read_wire_guid(&mut reader)?.ok_or("null-cluster-terrain-guid")?;
    let rem = &payload[reader.position()..];
    let check_compressed_stream = |buf: &[u8]| -> Option<(u32, u32)> {
        if buf.len() < 8 {
            return None;
        }
        let comp_len = u32::from_le_bytes(buf[..4].try_into().ok()?);
        let raw_len = u32::from_le_bytes(buf[4..8].try_into().ok()?);
        if (comp_len as usize) > MAX_FRAME
            || (raw_len as usize) > 16 * 1024 * 1024
            || 8 + (comp_len as usize) != buf.len()
        {
            return None;
        }
        Some((comp_len, raw_len))
    };
    let has_zstd_magic =
        |buf: &[u8]| -> bool { buf.len() >= 12 && buf[8..12] == [0x28, 0xb5, 0x2f, 0xfd] };
    let non_streaming = check_compressed_stream(rem);
    let streaming_short = rem
        .first()
        .copied()
        .filter(|&sub| sub < 5)
        .and_then(|sub| check_compressed_stream(&rem[1..]).map(|lens| (sub, None, lens)));
    let streaming_ext = (rem.first() == Some(&5) && rem.len() >= 13)
        .then(|| {
            let extra = i32::from_le_bytes(rem[1..5].try_into().expect("4-byte cluster extra"));
            check_compressed_stream(&rem[5..]).map(|lens| (5u8, Some(extra), lens))
        })
        .flatten();

    if let Some((comp_len, raw_len)) = non_streaming {
        let prefer_streaming =
            (streaming_short.is_some() && !has_zstd_magic(rem) && has_zstd_magic(&rem[1..]))
                || (streaming_ext.is_some() && !has_zstd_magic(rem) && has_zstd_magic(&rem[5..]));
        if !prefer_streaming {
            return Ok(DecodedClusterPacket {
                terrain_guid,
                streaming_sub_id: None,
                streaming_extra: None,
                compressed_len: comp_len,
                uncompressed_len: raw_len,
            });
        }
    }
    if let Some((sub, extra, (comp_len, raw_len))) = streaming_short.or(streaming_ext) {
        return Ok(DecodedClusterPacket {
            terrain_guid,
            streaming_sub_id: Some(sub),
            streaming_extra: extra,
            compressed_len: comp_len,
            uncompressed_len: raw_len,
        });
    }
    Err("invalid-cluster-bitstream-framing")
}

fn parse_u32_bounded_utf8(reader: &mut Reader<'_>) -> Result<Option<String>, &'static str> {
    let len = reader.u32().map_err(|_| "truncated-kick-string-len")? as usize;
    if len > 65_536 {
        return Err("kick-string-too-large");
    }
    let bytes = reader.take(len).map_err(|_| "truncated-kick-string")?;
    let text = std::str::from_utf8(bytes).map_err(|_| "invalid-kick-string-utf8")?;
    if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(text.chars().take(512).collect()))
    }
}

fn parse_bounded_disconnect_reason(rest: &[u8]) -> Result<Option<String>, &'static str> {
    if rest.is_empty() {
        return Ok(None);
    }
    if rest.len() > 65_536 {
        return Err("disconnect-reason-too-large");
    }
    let cap_text = |bytes: &[u8]| -> Result<Option<String>, &'static str> {
        let text = std::str::from_utf8(bytes).map_err(|_| "invalid-disconnect-reason-utf8")?;
        if text.is_empty() {
            Ok(None)
        } else {
            Ok(Some(text.chars().take(512).collect()))
        }
    };
    {
        let mut r = Reader::new(rest);
        if let Ok(len) = r.count(4096) {
            if r.remaining() == len {
                return cap_text(r.take(len).map_err(|_| "truncated-disconnect-reason")?);
            }
        }
    }
    if rest.len() >= 4 {
        let len = u32::from_le_bytes(rest[..4].try_into().expect("4-byte len")) as usize;
        if len <= 4096 && 4 + len == rest.len() {
            return cap_text(&rest[4..4 + len]);
        }
    }
    if rest.len() >= 2 {
        let len = u16::from_le_bytes(rest[..2].try_into().expect("2-byte len")) as usize;
        if len <= 4096 && 2 + len == rest.len() {
            return cap_text(&rest[2..2 + len]);
        }
    }
    {
        let mut r = Reader::new(rest);
        if let Ok(len) = r.count(4096) {
            if len > 0 && len <= r.remaining() {
                if let Ok(bytes) = r.take(len) {
                    if let Ok(parsed) = cap_text(bytes) {
                        return Ok(parsed);
                    }
                }
            }
        }
    }
    if rest.len() >= 4 {
        let len = u32::from_le_bytes(rest[..4].try_into().expect("4-byte len")) as usize;
        if (1..=4096).contains(&len) && 4 + len <= rest.len() {
            if let Ok(parsed) = cap_text(&rest[4..4 + len]) {
                return Ok(parsed);
            }
        }
    }
    if rest.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    Err("invalid-disconnect-reason-string")
}

pub(crate) fn decode_disconnect_packet(payload: &[u8]) -> Result<Value, &'static str> {
    if payload.len() > MAX_FRAME {
        return Err("disconnect-packet-too-large");
    }
    let kind = *payload.first().ok_or("empty-disconnect-packet")?;
    match kind {
        21 | 22 | 142 => {
            let (kind_name, default_code) = match kind {
                21 => ("disconnection_notification", None),
                22 => ("connection_lost", None),
                142 => ("protocol_mismatch", Some(259i32)),
                _ => unreachable!(),
            };
            if payload.len() == 1 {
                return Ok(json!({
                    "packet_id": kind,
                    "kind": kind_name,
                    "reason_code": default_code,
                    "reason": Value::Null,
                }));
            }
            if payload.len() < 5 {
                return Err("truncated-disconnect-reason-code");
            }
            let reason_code =
                i32::from_le_bytes(payload[1..5].try_into().expect("4-byte reason code"));
            let reason = parse_bounded_disconnect_reason(&payload[5..])?;
            Ok(json!({
                "packet_id": kind,
                "kind": kind_name,
                "reason_code": reason_code,
                "reason": reason,
            }))
        }
        152 | 250 => {
            if payload.len() == 1 {
                return Ok(json!({
                    "packet_id": kind,
                    "kind": "server_kick",
                    "reason_code": 267,
                    "reason": Value::Null,
                    "extra": Value::Null,
                }));
            }
            let mut r = Reader::new(&payload[1..]);
            if let Ok(message) = parse_u32_bounded_utf8(&mut r) {
                if r.remaining() == 0 {
                    return Ok(json!({
                        "packet_id": kind,
                        "kind": "server_kick",
                        "reason_code": 267,
                        "reason": message,
                        "extra": Value::Null,
                    }));
                }
                if let Ok(extra) = parse_u32_bounded_utf8(&mut r) {
                    if r.remaining() == 0 {
                        return Ok(json!({
                            "packet_id": kind,
                            "kind": "server_kick",
                            "reason_code": 267,
                            "reason": message,
                            "extra": extra,
                        }));
                    }
                }
            }
            Err("invalid-server-kick-packet")
        }
        _ => Err("invalid-disconnect-packet-id"),
    }
}

fn decode_protocol_sync_packet(payload: &[u8]) -> Result<Vec<(String, String)>, &'static str> {
    if let Ok(entries) = crate::login::feature_configuration(payload) {
        return Ok(entries);
    }
    if payload.len() < 4 || payload.len() > MAX_FRAME || payload[0] != 0x93 || payload[1] > 1 {
        return Err("feature-configuration-rejected");
    }
    let count = u16::from_le_bytes([payload[2], payload[3]]) as usize;
    let mut r = Reader::new(&payload[4..]);
    let mut entries = Vec::with_capacity(count.min(payload.len() / 4));
    for _ in 0..count {
        let key_len = r.u16().map_err(|_| "feature-configuration-rejected")? as usize;
        let key_bytes = r
            .take(key_len)
            .map_err(|_| "feature-configuration-rejected")?;
        let key = std::str::from_utf8(key_bytes).map_err(|_| "feature-configuration-rejected")?;
        let val_len = r.u16().map_err(|_| "feature-configuration-rejected")? as usize;
        let val_bytes = r
            .take(val_len)
            .map_err(|_| "feature-configuration-rejected")?;
        let val = std::str::from_utf8(val_bytes).map_err(|_| "feature-configuration-rejected")?;
        entries.push((key.to_owned(), val.to_owned()));
    }
    r.finish().map_err(|_| "feature-configuration-rejected")?;
    Ok(entries)
}

fn auxiliary_packet_name(kind: u8) -> Option<&'static str> {
    match kind {
        14 => Some("raknet_ping_probe_a"),
        15 => Some("raknet_ping_probe_b"),
        16 => Some("connection_request_accepted"),
        130 => Some("legacy_0x82"),
        135 => Some("chat_all"),
        136 => Some("chat_team"),
        137 => Some("legacy_0x89"),
        139 => Some("chat_game"),
        140 => Some("chat_whisper"),
        144 => Some("submit_ticket"),
        145 => Some("legacy_0x91"),
        154 => Some("microprofiler_dump"),
        155 => Some("challenge"),
        162..=164 | 203..=205 => Some("channel_control"),
        165 => Some("large_replicator"),
        166 | 191 => Some("aurora_input"),
        181 => Some("shuffled_data"),
        207 => Some("challenge_shuffled"),
        _ => None,
    }
}

struct ReceivedWorld {
    stage_timings: BTreeMap<&'static str, StageTiming>,
    milestones: crate::stage_timing::Milestones,
    attribute_receipts: crate::attribute_receipts::AttributeReceipts,
    archivable_receipts: crate::attribute_receipts::ArchivableReceipts,
    core: SessionCore,
    reader: ReaderId,
    acknowledged: u64,
    initial_tag: bool,
    world_and_player_seen: bool,
    markers: MarkerQueue,
    pings: PingCounts,
    validated_pings: Vec<PingItem>,
    player_ids: BTreeSet<String>,
    user_id: u64,
    events: u64,
    regions: u64,
    region_records: ReceivedRegions,
    streaming: crate::streaming_state::StreamingState,
    pending_capacity: Option<Vec<u8>>,
    property_changes: u64,
    skip_decode_errors: bool,
    /// Why skipped world packets were rejected (bounded), for the session report.
    rejected_packet_reasons: BTreeMap<String, u64>,
    metadata: u64,
    property_acks: PropertyAcknowledgments,
    client_property_versions: rove_client_core::client_properties::ClientPropertyVersions,
    client_properties_sent: u64,
    /// Instances this client made and replicated (a tool's RightGrip), by
    /// local id: their GUIDs in the client's scope.
    client_instances: HashMap<String, String>,
    client_instance_next: u32,
    client_instances_sent: u64,
    client_instance_failures: u64,
    last_client_instance_failure: Option<String>,
    simulation_clock: SimulationStepClock,
    /// Shared 240Hz replication step, published to the send loop so it can emit
    /// the ch1 reliable replication heartbeat (`0xd0 0x62` + the clock as u40-le)
    /// with the same clock the rest of the session uses.
    replication_step: Arc<AtomicU64>,
    streaming_ready_sent: bool,
    ready_streaming_resume: Option<Vec<u8>>,
    pending_focus: Option<Vec<u8>>,
    pending_character_request: Option<Vec<u8>>,
    focus_id: u32,
    own_focus_center: Option<[f32; 3]>,
    last_focus_center: Option<[f32; 3]>,
    rpc: Option<RpcSession>,
    announced_players: Option<rove_client_core::rpc::AnnouncedPlayers>,
    rpc_class_parents: HashMap<String, String>,
    ready_rpc_outbound: Vec<EncodedRpcPacket>,
    remote_server_results_received: u64,
    remote_client_callback_successes: u64,
    remote_client_callback_errors: u64,
    last_client_callback_error: Option<String>,
    remote_server_errors_received: u64,
    remote_receive_error: Option<String>,
    /// Whether the LocalPlayer's CameraViewportSize ISR self-report has been
    /// sent this session (a headless client reports it once, not per tick).
    player_viewport_sent: bool,
    /// Whether the own Humanoid's NetworkHumanoidState ISR self-report has been
    /// sent (constant 0x0f=15 for a ControllerManager-driven char; the real
    /// client re-sends on state change but the wire value never varies).
    player_humanoid_state_sent: bool,
    prediction: LocalPrediction,
    own_character_children: crate::character_children::CharacterChildren,
    /// The own character's touch parts between physics ticks (see `CharacterPartsCache`).
    character_parts_cache: crate::character_contacts::CharacterPartsCache,
    touch_requests_rejected: u64,
    last_touch_request_rejection: Option<&'static str>,
    /// The server's session-local network id (Terrain's NetworkOwnerV3).
    server_network_owner: Option<u64>,
    owned_parts: crate::owned_part_poses::OwnedPartPoses,
    ready_owned_parts: Vec<(u64, Vec<u8>, u32)>,
    /// When the owned parts' poses may next be sent (send_sleep::PHYSICS_SEND_HZ).
    owned_parts_send_rate: crate::send_sleep::SendRate,
    /// Which owned parts are still awake (sent) or asleep, by part id.
    owned_parts_sleep: HashMap<u64, crate::send_sleep::SendSleep>,
    /// Parts a script wrote since the last send opportunity.
    owned_parts_written: std::collections::HashSet<u64>,
    ready_physics_contacts: Vec<Vec<u8>>,
    /// Own-character contact packets, sent after the physics frame of their tick.
    ready_character_contacts: Vec<Vec<u8>>,
    character_contacts_dropped: u64,
    owned_part_clock: SimulationStepClock,
    prediction_started: Instant,
    /// The server's world step, from the replicated `server_step` items
    /// (server-authority input frames are scheduled from it).
    input_clock: crate::input_sender::ServerStepClock,
    input_packets_built: u64,
    /// ISR packet step minus the step clock's estimate when it arrived:
    /// (count, min, max, last). A report is late, never early, so this is
    /// at most zero when both name the same server step.
    isr_step_vs_clock: (u64, i32, i32, i32),
    /// (arrival, ISR timestamp - step clock) of recent ISR packets.
    isr_step_gaps: std::collections::VecDeque<(Instant, i32)>,
    physics_enabled: bool,
    physics_error: Option<&'static str>,
    last_physics_warning: Option<&'static str>,
    physics_warnings: u64,
    engine: Option<LiveRuntime>,
    engine_error: Option<String>,
    server_feature_count: Option<usize>,
    received_timestamped_packets: u64,
    last_remote_physics_timestamp_ms: Option<u64>,
    last_remote_timestamp_secondary: Option<u64>,
    malformed_aux_packets: u64,
    received_physics_packets: u64,
    received_physics_roots: u64,
    received_physics_complex_subtrees: u64,
    received_physics_remote_world_roots: u64,
    received_physics_own_root_ignored: u64,
    remote_physics_poses: BTreeMap<String, RemotePhysicsPose>,
    dirty_remote_physics_poses: BTreeMap<String, crate::live_runtime::RemotePhysicsPoseUpdate>,
    remote_physics_poses_forwarded: u64,
    received_touch_packets: u64,
    /// Server-to-client events by `Class.Event` (bounded), for diagnostics.
    received_events: BTreeMap<String, u64>,
    /// The place the server's last `Player.OnTeleport(RequestedFromServer, ..)`
    /// for the local player named, and the teleport it then asked for.
    teleport_place: Option<u64>,
    teleport_requested: Option<Value>,
    received_touch_transitions: u64,
    received_cluster_packets: u64,
    received_cluster_bytes: u64,
    received_cluster_uncompressed_bytes: u64,
    placeid_verified: Option<bool>,
    last_isr_timestamp_step: Option<u32>,
    isr_timestamp_items_received: u64,
    destroy_instance_batches_received: u64,
    destroyed_instances_received: u64,
    stream_pin_items_received: u64,
    disconnect_notification: Option<Value>,
    time_sync_frames_received: u64,
    control_frames_received: u64,
    handled_auxiliary_packets: BTreeMap<&'static str, u64>,
    unhandled_game_packets: BTreeMap<u8, u64>,
    /// What the network inspector shows for the packet being handled.
    net_note: Option<NetNote>,
}
impl ReceivedWorld {
    fn new(user_id: u64) -> Result<Self, &'static str> {
        let core =
            SessionCore::with_limits(8, 32 * 1024 * 1024).map_err(|_| "world-init-failed")?;
        Self::with_core(core, user_id)
    }
    fn with_property_acks(
        user_id: u64,
        property_acks: PropertyAcknowledgments,
        replication_step: Arc<AtomicU64>,
    ) -> Result<Self, &'static str> {
        let mut world = Self::new(user_id)?;
        world.property_acks = property_acks;
        world.replication_step = replication_step;
        world.owned_parts.python_submitted_model =
            std::env::var("ROVE_OWNED_PART_MODEL").ok().as_deref() == Some("python-submitted");
        Ok(world)
    }
    fn with_core(mut core: SessionCore, user_id: u64) -> Result<Self, &'static str> {
        let reader = core.retain(0).map_err(|_| "world-reader-init-failed")?;
        Ok(Self {
            stage_timings: BTreeMap::new(),
            milestones: Default::default(),
            attribute_receipts: Default::default(),
            archivable_receipts: Default::default(),
            core,
            reader,
            acknowledged: 0,
            initial_tag: false,
            world_and_player_seen: false,
            markers: MarkerQueue::new(),
            pings: PingCounts::default(),
            validated_pings: Vec::new(),
            player_ids: BTreeSet::new(),
            user_id,
            events: 0,
            regions: 0,
            region_records: ReceivedRegions::default(),
            streaming: crate::streaming_state::StreamingState::new(
                crate::streaming_state::StreamProfile::from_env(),
            ),
            pending_capacity: None,
            property_changes: 0,
            skip_decode_errors: false,
            rejected_packet_reasons: BTreeMap::new(),
            metadata: 0,
            property_acks: PropertyAcknowledgments::new(),
            client_property_versions: Default::default(),
            client_properties_sent: 0,
            client_instances: HashMap::new(),
            client_instance_next: 0,
            client_instances_sent: 0,
            client_instance_failures: 0,
            last_client_instance_failure: None,
            simulation_clock: SimulationStepClock::new(),
            replication_step: Arc::new(AtomicU64::new(0)),
            streaming_ready_sent: false,
            ready_streaming_resume: None,
            pending_focus: None,
            pending_character_request: None,
            focus_id: 0,
            own_focus_center: None,
            last_focus_center: None,
            rpc: None,
            announced_players: None,
            rpc_class_parents: HashMap::new(),
            ready_rpc_outbound: Vec::new(),
            remote_server_results_received: 0,
            remote_client_callback_successes: 0,
            remote_client_callback_errors: 0,
            last_client_callback_error: None,
            remote_server_errors_received: 0,
            remote_receive_error: None,
            player_viewport_sent: false,
            player_humanoid_state_sent: false,
            prediction: LocalPrediction::default(),
            own_character_children: crate::character_children::CharacterChildren::default(),
            character_parts_cache: Default::default(),
            touch_requests_rejected: 0,
            last_touch_request_rejection: None,
            server_network_owner: None,
            owned_parts: crate::owned_part_poses::OwnedPartPoses::default(),
            ready_owned_parts: Vec::new(),
            owned_parts_send_rate: Default::default(),
            owned_parts_sleep: HashMap::new(),
            owned_parts_written: std::collections::HashSet::new(),
            ready_physics_contacts: Vec::new(),
            ready_character_contacts: Vec::new(),
            character_contacts_dropped: 0,
            owned_part_clock: SimulationStepClock::new(),
            prediction_started: Instant::now(),
            input_clock: Default::default(),
            input_packets_built: 0,
            isr_step_vs_clock: (0, i32::MAX, i32::MIN, 0),
            isr_step_gaps: Default::default(),
            physics_enabled: false,
            physics_error: None,
            last_physics_warning: None,
            physics_warnings: 0,
            engine: None,
            engine_error: None,
            server_feature_count: None,
            received_timestamped_packets: 0,
            last_remote_physics_timestamp_ms: None,
            last_remote_timestamp_secondary: None,
            malformed_aux_packets: 0,
            received_physics_packets: 0,
            received_physics_roots: 0,
            received_physics_complex_subtrees: 0,
            received_physics_remote_world_roots: 0,
            received_physics_own_root_ignored: 0,
            remote_physics_poses: BTreeMap::new(),
            dirty_remote_physics_poses: BTreeMap::new(),
            remote_physics_poses_forwarded: 0,
            received_touch_packets: 0,
            received_events: BTreeMap::new(),
            teleport_place: None,
            teleport_requested: None,
            received_touch_transitions: 0,
            received_cluster_packets: 0,
            received_cluster_bytes: 0,
            received_cluster_uncompressed_bytes: 0,
            placeid_verified: None,
            last_isr_timestamp_step: None,
            isr_timestamp_items_received: 0,
            destroy_instance_batches_received: 0,
            destroyed_instances_received: 0,
            stream_pin_items_received: 0,
            disconnect_notification: None,
            time_sync_frames_received: 0,
            control_frames_received: 0,
            handled_auxiliary_packets: BTreeMap::new(),
            unhandled_game_packets: BTreeMap::new(),
            net_note: None,
        })
    }
    #[allow(dead_code)]
    fn ingest(&mut self, payload: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
        let now = self.simulation_clock.last_ms.unwrap_or(0);
        self.ingest_at(payload, now)
    }
    #[allow(dead_code)]
    fn ingest_received(&mut self, message: &Incoming) -> Result<Vec<Vec<u8>>, &'static str> {
        self.ingest_received_payload(&message.payload)
    }
    fn publish_load_progress(&self, dashboard: &crate::dashboard::DashboardControl) {
        dashboard.update(json!({"load_progress": {
            "schema_received": self.core.schema_installed(),
            "globals_received": self.core.scope().is_some(),
            "initial_world_tag_received": self.initial_tag,
            "world_packets_committed": self.core.committed_packets(),
            "world_packets_rejected": self.core.rejected_packets(),
            "world_nodes": self.core.world_view().map_or(0, |view| view.node_count()),
        }}));
    }
    fn ingest_received_payload(&mut self, payload: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
        // Receive timestamps describe separate network queues, not the order
        // in which this world owner processes them. Python samples its local
        // simulation clock for property ACKs; preserve receive time for pings.
        let local_clock_word = self.prediction_started.elapsed().as_millis() as u32;
        self.ingest_at(payload, local_clock_word)
    }
    fn route_packet(
        &mut self,
        application: u8,
        channel: u32,
        payload: &[u8],
    ) -> Result<Vec<Vec<u8>>, &'static str> {
        let kind = *payload.first().ok_or("empty-game-packet")?;
        match application {
            0 => {
                self.control_frames_received = self.control_frames_received.saturating_add(1);
                *self
                    .handled_auxiliary_packets
                    .entry("app0_control")
                    .or_default() += 1;
                Ok(vec![])
            }
            6 => {
                self.time_sync_frames_received = self.time_sync_frames_received.saturating_add(1);
                *self
                    .handled_auxiliary_packets
                    .entry("app6_time_sync")
                    .or_default() += 1;
                Ok(vec![])
            }
            4 => {
                if kind == 0x1b {
                    if payload.len() < 18 {
                        self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
                        return Ok(vec![]);
                    }
                    let remote_ts_ms =
                        u64::from_le_bytes(payload[1..9].try_into().expect("8-byte timestamp"));
                    let standard_inner = payload[17];
                    let is_known_inner = |id: u8| {
                        matches!(
                            id,
                            129 | 131 | 132 | 133 | 134 | 141 | 151 | 161 | 176 | 181 | 189 | 231
                        )
                    };
                    if standard_inner == 0x1b {
                        self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
                        return Ok(vec![]);
                    }
                    if !is_known_inner(standard_inner)
                        && matches!(payload[9], 133 | 231 | 134 | 189)
                    {
                        let secondary = u64::from_le_bytes(
                            payload[10..18]
                                .try_into()
                                .expect("8-byte swapped secondary"),
                        );
                        let mut swapped_inner = Vec::with_capacity(1 + payload.len() - 18);
                        swapped_inner.push(payload[9]);
                        swapped_inner.extend_from_slice(&payload[18..]);
                        self.received_timestamped_packets =
                            self.received_timestamped_packets.saturating_add(1);
                        self.last_remote_physics_timestamp_ms = Some(remote_ts_ms);
                        self.last_remote_timestamp_secondary = Some(secondary);
                        return self.route_app4_inner(channel, &swapped_inner, Some(remote_ts_ms));
                    }
                    let secondary =
                        u64::from_le_bytes(payload[9..17].try_into().expect("8-byte secondary"));
                    self.received_timestamped_packets =
                        self.received_timestamped_packets.saturating_add(1);
                    self.last_remote_physics_timestamp_ms = Some(remote_ts_ms);
                    self.last_remote_timestamp_secondary = Some(secondary);
                    return self.route_app4_inner(channel, &payload[17..], Some(remote_ts_ms));
                }
                self.route_app4_inner(channel, payload, None)
            }
            _ => {
                *self.unhandled_game_packets.entry(kind).or_default() += 1;
                Ok(vec![])
            }
        }
    }
    fn route_app4_inner(
        &mut self,
        channel: u32,
        payload: &[u8],
        remote_ts_ms: Option<u64>,
    ) -> Result<Vec<Vec<u8>>, &'static str> {
        let kind = *payload.first().ok_or("empty-game-packet")?;
        match (channel, kind) {
            (_, 147) => {
                let config = decode_protocol_sync_packet(payload)?;
                let legacy_pv = config
                    .iter()
                    .rev()
                    .find(|(name, _)| name == "DebugAdaptivePVCompressor")
                    .is_some_and(|(_, value)| value.eq_ignore_ascii_case("false") || value == "0");
                self.core.set_instance_state_legacy_pv(legacy_pv);
                self.server_feature_count = Some(config.len());
                Ok(vec![])
            }
            (_, 132 | 176) => {
                let normalized: Option<[u8; 5]> = (payload.len() == 5)
                    .then(|| [132, payload[1], payload[2], payload[3], payload[4]]);
                if self.core.scope().is_some() {
                    let Some(marker_payload) = normalized.as_ref() else {
                        return Err("marker-rejected");
                    };
                    self.marker(marker_payload)
                } else {
                    if normalized.as_ref().is_none_or(|buf| {
                        rove_client_core::replication_out::marker_reply(buf).is_err()
                    }) {
                        self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
                    } else {
                        *self
                            .handled_auxiliary_packets
                            .entry("marker_before_globals")
                            .or_default() += 1;
                    }
                    Ok(vec![])
                }
            }
            (3, 131) if self.core.scope().is_none() => {
                let counts = PingCounts::from_packet(payload)?;
                match decode_ping_packet(payload) {
                    Ok(items) => self.validated_pings.extend(items),
                    Err(crate::ping_responder::PingCodecError::InvalidFlags(_)) => {}
                    Err(_) => return Err("ping-packet-rejected"),
                }
                self.pings.requests += counts.requests;
                self.pings.responses += counts.responses;
                self.pings.unsupported += counts.unsupported;
                Ok(vec![])
            }
            (_, 129 | 151 | 131 | 161) => self.ingest_received_payload(payload),
            (_, 133 | 231) => {
                // Other players' and the server's part poses: skipped when
                // ignored (nothing here is acknowledged or answered).
                if crate::net_inspector::ignores(crate::net_inspector::Ignore::OtherPhysics) {
                    crate::net_inspector::note_ignored(1);
                    let mut note = NetNote::new(crate::net_inspector::Category::Physics, || {
                        ("Physics/movement update (ignored)".into(), Vec::new())
                    });
                    note.action = Some(crate::net_inspector::Action::Ignored);
                    self.net_note = Some(note);
                    return Ok(vec![]);
                }
                self.observe_physics_packet(payload, remote_ts_ms);
                Ok(vec![])
            }
            (_, 134 | 189) => {
                self.observe_touches_packet(payload);
                Ok(vec![])
            }
            (_, 21 | 22 | 142 | 152 | 250) => {
                self.observe_disconnect_packet(payload);
                Ok(vec![])
            }
            (_, 146) => {
                self.observe_placeid_verification_packet(payload);
                Ok(vec![])
            }
            (_, 141) => {
                self.observe_cluster_packet(payload);
                Ok(vec![])
            }
            (_, kind) if auxiliary_packet_name(kind).is_some() => {
                let name = auxiliary_packet_name(kind).expect("checked above");
                let invalid_len = payload.len() > MAX_FRAME
                    || (matches!(kind, 14 | 15) && payload.len() != 5)
                    || (kind == 165 && payload.len() < 2);
                if invalid_len {
                    self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
                } else {
                    *self.handled_auxiliary_packets.entry(name).or_default() += 1;
                }
                Ok(vec![])
            }
            (_, kind) => {
                *self.unhandled_game_packets.entry(kind).or_default() += 1;
                Ok(vec![])
            }
        }
    }
    fn flush_remote_physics_poses(&mut self) {
        if self.dirty_remote_physics_poses.is_empty() {
            return;
        }
        let Some(engine) = self.engine.as_mut() else {
            self.dirty_remote_physics_poses.clear();
            return;
        };
        let batch: Vec<_> = std::mem::take(&mut self.dirty_remote_physics_poses)
            .into_values()
            .collect();
        let count = batch.len() as u64;
        if engine.queue_remote_physics_poses(batch).is_ok() {
            self.remote_physics_poses_forwarded =
                self.remote_physics_poses_forwarded.saturating_add(count);
        }
    }
    fn observe_physics_packet(&mut self, payload: &[u8], remote_ts_ms: Option<u64>) {
        let Ok(decoded) = decode_received_physics_packet(payload) else {
            self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
            return;
        };
        self.received_physics_packets = self.received_physics_packets.saturating_add(1);
        self.received_physics_roots = self
            .received_physics_roots
            .saturating_add(decoded.roots.len() as u64);
        if decoded.stopped_at_complex_subtree {
            self.received_physics_complex_subtrees =
                self.received_physics_complex_subtrees.saturating_add(1);
        }
        let Some(view) = self.core.world_view() else {
            return;
        };
        self.net_note = Some(NetNote::new(crate::net_inspector::Category::Physics, || {
            let resolve = |id: &str| view.contains(id).then(|| crate::net_inspector::instance_path(&view, id));
            let items: Vec<String> = decoded.roots.iter().take(crate::net_inspector::MAX_ITEMS).map(|root| {
                let id = format!("{}:{}", root.guid.0, root.guid.1);
                let position = crate::net_inspector::format_value(&json!({"$vector3": root.position}), &resolve, false);
                format!("{} at {position}", resolve(&id).unwrap_or_else(|| format!("<{id}>")))
            }).collect();
            let n = decoded.roots.len();
            (format!("Physics/movement update ({n} part{})", if n == 1 { "" } else { "s" }), if n > 1 { items } else { Vec::new() })
        }));
        let local_scope = self.core.scope();
        let parents_ref = (!self.rpc_class_parents.is_empty()).then_some(&self.rpc_class_parents);
        let (own_char, own_root) = self
            .local_player()
            .ok()
            .flatten()
            .and_then(|player_id| locate_character(&view, &player_id))
            .map(|char_id| {
                let kids = self.own_character_children.get(&view, &char_id);
                let root_id = locate_character_root(&view, &char_id, kids, parents_ref);
                (Some(char_id), root_id)
            })
            .unwrap_or((None, None));
        for root in decoded.roots {
            let node_id = format!("{}:{}", root.guid.0, root.guid.1);
            if view.class_name(&node_id).is_none() {
                continue;
            }
            let is_own_character_part = own_root.as_deref() == Some(node_id.as_str())
                || own_char
                    .as_deref()
                    .is_some_and(|c| is_descendant_of_view(&view, &node_id, c));
            let is_locally_owned = local_scope.is_some_and(|scope| {
                view.get_property(&node_id, "NetworkOwnerV3")
                    .and_then(|v| v.as_f64())
                    == Some(scope as f64)
            });
            if is_own_character_part || is_locally_owned {
                self.received_physics_own_root_ignored =
                    self.received_physics_own_root_ignored.saturating_add(1);
                continue;
            }
            self.received_physics_remote_world_roots =
                self.received_physics_remote_world_roots.saturating_add(1);
            let pose = RemotePhysicsPose {
                position: root.position,
                linear_velocity: root.linear_velocity,
                angular_velocity: root.angular_velocity,
                humanoid_state: root.humanoid_state,
                isolated: root.isolated,
                world_space: root.world_space,
                remote_timestamp_ms: remote_ts_ms,
            };
            if let Some(existing) = self.remote_physics_poses.get_mut(&node_id) {
                *existing = pose;
            } else if self.remote_physics_poses.len() < MAX_TRACKED_REMOTE_PHYSICS_ROOTS {
                self.remote_physics_poses.insert(node_id.clone(), pose);
            }
            if self.engine.is_some() {
                let update = crate::live_runtime::RemotePhysicsPoseUpdate {
                    id: node_id.clone(),
                    position: root.position,
                    rotation: root.rotation,
                    linear_velocity: root.linear_velocity,
                    angular_velocity: root.angular_velocity,
                    reference_id: root
                        .reference_guid
                        .map(|(scope, index)| format!("{scope}:{index}")),
                };
                if let Some(existing) = self.dirty_remote_physics_poses.get_mut(&node_id) {
                    *existing = update;
                } else if self.dirty_remote_physics_poses.len() < MAX_DIRTY_REMOTE_PHYSICS_POSES {
                    self.dirty_remote_physics_poses.insert(node_id, update);
                }
            }
        }
        drop(view);
        self.flush_remote_physics_poses();
    }
    fn observe_touches_packet(&mut self, payload: &[u8]) {
        match decode_received_touches_packet(payload) {
            Ok(transitions) => {
                self.received_touch_packets = self.received_touch_packets.saturating_add(1);
                self.received_touch_transitions = self
                    .received_touch_transitions
                    .saturating_add(transitions.len() as u64);
            }
            Err(_) => {
                self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
            }
        }
    }
    fn observe_cluster_packet(&mut self, payload: &[u8]) {
        match decode_received_cluster_packet(payload) {
            Ok(cluster) => {
                crate::save_game::terrain::observe_cluster(payload);
                self.owned_parts.receive_water(payload);
                self.received_cluster_packets = self.received_cluster_packets.saturating_add(1);
                self.received_cluster_bytes = self
                    .received_cluster_bytes
                    .saturating_add(payload.len() as u64);
                self.received_cluster_uncompressed_bytes = self
                    .received_cluster_uncompressed_bytes
                    .saturating_add(u64::from(cluster.uncompressed_len));
                *self.handled_auxiliary_packets.entry("cluster").or_default() += 1;
            }
            Err(_) => {
                self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
            }
        }
    }
    fn observe_placeid_verification_packet(&mut self, payload: &[u8]) {
        if payload.len() != 2 || payload[0] != 146 || payload[1] > 1 {
            self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
            return;
        }
        let verified = payload[1] != 0;
        self.placeid_verified = Some(verified);
        *self
            .handled_auxiliary_packets
            .entry("placeid_verification")
            .or_default() += 1;
        if !verified {
            self.disconnect_notification = Some(json!({
                "packet_id": 146,
                "kind": "placeid_verification_failed",
                "reason_code": 263,
                "reason": Value::Null,
            }));
        }
    }
    fn observe_disconnect_packet(&mut self, payload: &[u8]) {
        let kind = payload.first().copied().unwrap_or(0);
        let (name, default_code) = match kind {
            21 => ("disconnection_notification", None),
            22 => ("connection_lost", None),
            142 => ("protocol_mismatch", Some(259i32)),
            152 | 250 => ("server_kick", Some(267i32)),
            _ => ("disconnect_reason", None),
        };
        *self.handled_auxiliary_packets.entry(name).or_default() += 1;
        match decode_disconnect_packet(payload) {
            Ok(notification) => {
                self.disconnect_notification = Some(notification);
            }
            Err(_) => {
                self.malformed_aux_packets = self.malformed_aux_packets.saturating_add(1);
                let reason_code = default_code.or_else(|| {
                    (payload.len() >= 5)
                        .then(|| i32::from_le_bytes(payload[1..5].try_into().expect("4-byte code")))
                });
                self.disconnect_notification = Some(json!({
                    "packet_id": kind,
                    "kind": name,
                    "reason_code": reason_code,
                    "reason": Value::Null,
                }));
            }
        }
    }
    fn ingest_at(
        &mut self,
        payload: &[u8],
        local_clock_word: u32,
    ) -> Result<Vec<Vec<u8>>, &'static str> {
        self.ready_streaming_resume = None;
        self.ready_rpc_outbound.clear();
        let stage = Instant::now();
        if let Some(engine) = self.engine.as_ref() {
            engine
                .wait_for_update_capacity()
                .map_err(|_| "engine-update-owner-stopped")?;
        }
        self.stage_timings
            .entry("vm_capacity")
            .or_default()
            .observe(stage);
        let stage = Instant::now();
        let previous = self.engine.as_ref().and_then(|_| self.core.world_view());
        // The inspector names removed instances from the world before this packet.
        let before = (crate::net_inspector::log_on() && payload.first() == Some(&131))
            .then(|| previous.clone().or_else(|| self.core.world_view()))
            .flatten();
        if payload.first() == Some(&161) {
            let step = payload.get(1..5).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            self.net_note = Some(NetNote::new(crate::net_inspector::Category::Physics, || {
                (format!("Instance state (server physics) step {}", step.unwrap_or(0)), Vec::new())
            }));
        }
        let accepted = if payload.first() == Some(&161) {
            // The ISR packet's timestamp is the server step its poses are for.
            let label = payload
                .get(1..5)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            self.prediction.isr_step = None;
            if let (Some(step), Some(clock)) = (label, self.input_clock.snapshot()) {
                let now = Instant::now();
                let gap = step.wrapping_sub(clock.estimate(now)) as i32;
                let entry = &mut self.isr_step_vs_clock;
                *entry = (entry.0 + 1, entry.1.min(gap), entry.2.max(gap), gap);
                // In some servers the ISR timestamps run a constant 150-200
                // steps behind the steps the server reports (`server_step`)
                // and applies input frames at; in others they agree. The
                // least delayed packet of the last seconds names the offset.
                let window = &mut self.isr_step_gaps;
                window.push_back((now, gap));
                while window.len() > 1
                    && window
                        .front()
                        .is_some_and(|(at, _)| now.duration_since(*at) > ISR_OFFSET_WINDOW)
                {
                    window.pop_front();
                }
                let offset = window.iter().map(|(_, gap)| *gap).max().unwrap_or(0);
                self.prediction.isr_step = Some(step.wrapping_sub(offset as u32));
            }
            let Some(accepted) = self.core.ingest_instance_state(payload).map_err(|_e| {
                if let Ok(dir) = std::env::var("ROVE_DUMP_BAD_PACKETS") {
                    static ISR_SEQ: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let n = ISR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let _ = std::fs::write(
                        std::path::Path::new(&dir).join(format!("isr-{}.bin", n)),
                        payload,
                    );
                }
                "instance-state-commit-failed"
            })?
            else {
                if let Ok(dir) = std::env::var("ROVE_DUMP_BAD_PACKETS") {
                    static ISR_N: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let n = ISR_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if n < 40 {
                        let _ = std::fs::write(
                            std::path::Path::new(&dir).join(format!("isr-{}.bin", n)),
                            payload,
                        );
                    }
                }
                return Ok(vec![]);
            };
            accepted
        } else {
            if let Ok(dir) = std::env::var("ROVE_DUMP_OK_PACKETS") {
                static DUMP_OK_SEQ: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let n = DUMP_OK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let path = std::path::Path::new(&dir).join(format!("ok-{}.bin", n));
                let _ = std::fs::write(&path, payload);
            }
            match self.core.ingest(payload) {
                Ok(accepted) => accepted,
                Err(e) if self.skip_decode_errors => {
                    note_rejected_packet(
                        &mut self.rejected_packet_reasons,
                        payload,
                        &e.to_string(),
                    );
                    if let Ok(dir) = std::env::var("ROVE_DUMP_BAD_PACKETS") {
                        static DUMP_SEQ: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let n = DUMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let path = std::path::Path::new(&dir).join(format!("bad-{}.bin", n));
                        let _ = std::fs::write(&path, payload);
                        eprintln!(
                            "packet dumped: {} ({} bytes): {e}",
                            path.display(),
                            payload.len()
                        );
                    }
                    return Ok(vec![]);
                }
                Err(_) if self.skip_decode_errors => {
                    return Ok(vec![]);
                }
                Err(_) => return Err("world-packet-rejected"),
            }
        };
        self.stage_timings
            .entry("decode_commit")
            .or_default()
            .observe(stage);
        let stage = Instant::now();
        let sequence = match accepted {
            IngestOutcome::SchemaInstalled { .. } => {
                self.milestones.mark("schema");
                return Ok(vec![]);
            }
            IngestOutcome::GlobalsCommitted {
                packet_sequence, ..
            } => {
                self.milestones.mark("globals");
                let view = self.core.world_view().ok_or("world-view-unavailable")?;
                let scope = self.core.scope().ok_or("remote-session-scope-missing")?;
                self.announced_players =
                    rove_client_core::rpc::AnnouncedPlayers::from_globals(scope, &view)
                        .map_err(|_| "global-players-service-invalid")?;
                packet_sequence
            }
            IngestOutcome::ReplicationCommitted {
                packet_sequence, ..
            } => {
                self.milestones.mark("first_replication");
                packet_sequence
            }
        };
        let entries = self
            .core
            .read_after(self.reader, self.acknowledged, 1)
            .map_err(|_| "world-receipt-unavailable")?;
        let entry = entries
            .first()
            .filter(|entry| entry.sequence == sequence)
            .ok_or("world-receipt-order-invalid")?;
        self.observe(&entry.value)?;
        if crate::save_game::enabled() {
            crate::save_game::log_replication(
                sequence,
                payload.first().copied().unwrap_or(0),
                entry.value.world_delta.lifecycle_actions().unwrap_or(&[]),
                &entry.value.events,
            );
        }
        let mut note = inbound_note(&entry.value, &self.core, before.as_ref());
        if payload.first() == Some(&161) {
            // Instance state: the server's physics for the parts it simulates.
            note.category = crate::net_inspector::Category::Physics;
            if let Some((headline, items)) = note.text.as_mut() {
                let step = payload.get(1..5).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                let parts = entry.value.world_delta.lifecycle_actions().map_or(0, |a| a.len());
                if items.is_empty() && parts == 1 {
                    items.push(headline.clone());
                }
                *headline = format!("Server physics state, step {step} ({parts} part{})", if parts == 1 { "" } else { "s" });
            }
        }
        self.net_note = Some(note);
        self.simulation_clock.advance(local_clock_word)?;
        // Publish the current 240Hz step for the send loop's reliable heartbeat.
        self.replication_step
            .store(u64::from(self.simulation_clock.step), Ordering::Relaxed);
        let schema = self.core.schema().ok_or("world-schema-unavailable")?;
        let view = self.core.world_view().ok_or("world-view-unavailable")?;
        self.property_acks
            .observe(
                schema,
                &view,
                &entry.value.property_changes,
                self.simulation_clock.step,
            )
            .map_err(|_| "property-acknowledgement-rejected")?;
        self.client_property_versions
            .observe(schema, &view, &entry.value.property_changes);
        self.ready_streaming_resume = self.prepare_streaming_resume()?;
        self.stage_timings
            .entry("receipt_observers")
            .or_default()
            .observe(stage);
        let stage = Instant::now();
        // Track the overlap, not two independent milestones: a player
        // removed before tag 13 never joined the completed world. Reuse
        // the VM's lookup and stop looking up receive-only joins once seen.
        if let Some(engine) = self.engine.as_mut() {
            let local_player = local_player_id(&view, &self.player_ids, self.user_id, self.announced_players.as_ref())?;
            self.world_and_player_seen |= self.initial_tag && local_player.is_some();
            if let Err(error) = engine.observe(
                &self.core,
                previous,
                &entry.value,
                self.initial_tag,
                local_player,
            ) {
                // A skipped upstream packet can leave the engine referencing
                // a node it never saw. Keep the session alive; the world is
                // already committed and acknowledgements stay valid.
                self.engine_error = Some(error);
            }
            self.flush_remote_physics_poses();
        } else if self.initial_tag && !self.world_and_player_seen {
            self.world_and_player_seen = local_player_id(
                &view, &self.player_ids, self.user_id, self.announced_players.as_ref(),
            )?.is_some();
        }
        self.stage_timings
            .entry("vm_enqueue")
            .or_default()
            .observe(stage);
        let stage = Instant::now();
        self.process_remote(&entry.value)?;
        self.stage_timings
            .entry("remote_dispatch")
            .or_default()
            .observe(stage);
        // Acknowledgement releases the canonical receipt only after the
        // optional VM mailbox owns its normalized ordered update.
        self.core
            .acknowledge(self.reader, sequence)
            .map_err(|_| "world-receipt-ack-failed")?;
        self.acknowledged = sequence;
        // Session consumers and VM delivery have completed successfully.
        drop(entries);
        crate::memory_maintenance::between_batches();
        Ok(self.flush_markers())
    }
    fn process_remote(&mut self, record: &SessionRecord) -> Result<(), &'static str> {
        if self.rpc.is_none() {
            let Some(player) = self.local_player()? else {
                return Ok(());
            };
            let scope = self.core.scope().ok_or("remote-session-scope-missing")?;
            self.core.set_remote_success_variants_preserved(true);
            let mut rpc =
                RpcSession::new(scope, self.user_id, parse_instance_guid(&player)?, 0x100000)
                    .map_err(|_| "remote-session-init-failed")?;
            if let Some(proof) = self.announced_players.clone() {
                rpc.retain_announced_players(proof)
                    .map_err(|_| "global-players-service-invalid")?;
            }
            self.rpc = Some(rpc);
        }
        let active = match self.engine.as_mut() {
            Some(engine) => engine
                .active_remote_server_requests()
                .map_err(|_| "remote-state-unavailable")?,
            None => std::collections::HashSet::new(),
        };
        let scope = self.core.scope().ok_or("remote-session-scope-missing")?;
        let schema = self.core.schema().ok_or("world-schema-unavailable")?;
        let view = self.core.world_view().ok_or("world-view-unavailable")?;
        let rpc = self.rpc.as_mut().ok_or("remote-session-missing")?;
        let results = rpc
            .observe_record(scope, schema, &view, record, &active)
            .map_err(|error| {
                self.remote_receive_error = Some(error.to_string());
                "remote-request-rejected"
            })?;
        self.remote_server_results_received += results.len() as u64;
        self.remote_server_errors_received +=
            results.iter().filter(|result| !result.ok).count() as u64;
        if crate::net_inspector::spy_on() {
            let resolve = |id: &str| view.contains(id).then(|| crate::net_inspector::instance_path(&view, id));
            for result in &results {
                let args = if result.ok {
                    result.values.iter().flatten()
                        .map(|v| crate::net_inspector::format_value(v, &resolve, true)).collect()
                } else {
                    vec![result.error.clone().unwrap_or_else(|| "RemoteFunction failed".into())]
                };
                crate::net_inspector::remote_call(crate::net_inspector::RemoteCall {
                    dir: crate::net_inspector::Dir::In,
                    kind: if result.ok { "Return" } else { "Error" },
                    class: "RemoteFunction".into(),
                    path: crate::net_inspector::instance_path(&view, &result.node),
                    args,
                    script: None,
                    request_id: Some(result.request_id),
                    blocked: false,
                });
            }
        }
        if let Some(engine) = self.engine.as_mut() {
            engine
                .queue_remote_server_results(
                    results.into_iter().map(remote_result_to_value).collect(),
                )
                .map_err(|_| "remote-result-queue-rejected")?;
        }
        self.flush_rpc_outbound()
    }

    /// The InputAction states to replicate this simulation tick (only in
    /// `Workspace.AuthorityMode = Server` places, once the server has
    /// reported a step); the send loop stamps them with steps.
    fn next_input(
        &mut self,
    ) -> Option<(
        Vec<crate::input_sender::ActionState>,
        Option<crate::input_sender::Camera>,
        crate::input_sender::StepClockSnapshot,
    )> {
        use crate::input_sender::{parse_actions, parse_camera};
        let state = self.engine.as_ref()?.latest_input_actions()?;
        if self.local_player().ok().flatten().is_none() {
            return None;
        }
        let clock = self.input_clock.snapshot()?;
        self.input_packets_built += 1;
        Some((
            parse_actions(&state["actions"]),
            parse_camera(&state["camera"]),
            clock,
        ))
    }

    fn advance_prediction(&mut self) -> Result<Option<PredictionFrame>, &'static str> {
        // Session still handshaking (before schema, globals scope, or initial world):
        // return cleanly without draining movement intents or bricking physics_error.
        if self.core.scope().is_none()
            || self.core.schema().is_none()
            || self.core.world_view().is_none()
        {
            return Ok(None);
        }
        let player = match self.local_player() {
            Ok(Some(player)) => {
                self.milestones.mark("local_player");
                player
            }
            Ok(None) => return Ok(None),
            Err(reason) => {
                self.last_physics_warning = Some(reason);
                self.physics_warnings = self.physics_warnings.saturating_add(1);
                return Ok(None);
            }
        };
        let intents = match self.engine.as_mut() {
            Some(engine) => engine
                .take_movement_intents()
                .map_err(|_| "movement-state-unavailable")?,
            None => Vec::new(),
        };
        let Some(scope) = self.core.scope() else {
            return Ok(None);
        };
        if self.rpc_class_parents.is_empty() {
            let parents = crate::runtime_sources::load_class_parents(
                Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap(),
            )
            .map_err(|_| "physics-class-metadata-unavailable")?;
            self.rpc_class_parents =
                serde_json::from_value(parents).map_err(|_| "remote-class-metadata-invalid")?;
        }
        let Some(view) = self.core.world_view() else {
            return Ok(None);
        };
        // Character/ownership checks below use cached own bindings. Avoid a
        // whole-world Humanoid search on every physics tick.
        self.owned_parts.observe(&intents);
        let now_ms = self.prediction_started.elapsed().as_millis() as u32;
        if self.owned_part_clock.advance(now_ms).is_err() {
            self.owned_part_clock.last_ms = Some(now_ms);
        }
        self.ready_owned_parts.clear();
        let Some(schema) = self.core.schema() else {
            return Ok(None);
        };
        let stage = Instant::now();
        // NetworkOwnerV3 is a session-local network id, not the Guid scope:
        // the server's is Terrain's owner and this client's is the one its own
        // character root carries once the server grants it (NDS 2 Dec 2026:
        // own root 129/130, Terrain 2, other players' roots 3). Comparing
        // owners with the scope rejected every owned part as
        // "ownership_not_current". u64::MAX (no id yet) matches no owner.
        let local_owner = local_network_owner(
            &view,
            &player,
            &mut self.own_character_children,
            &self.rpc_class_parents,
            &mut self.server_network_owner,
        )
        .unwrap_or(u64::MAX);
        self.owned_parts.legacy_pv_confirmed = self.core.instance_state_legacy_pv_confirmed();
        // Build frames whenever either PV format is sendable; the encoding
        // (legacy vs AdaptivePV) is chosen per record below.
        let legacy_pv_sendable = self.core.instance_state_legacy_pv_sendable();
        let pv_sendable =
            legacy_pv_sendable || self.core.instance_state_adaptive_pv_sendable();
        let simulated = self.owned_parts.advance(
            &view,
            &self.rpc_class_parents,
            local_owner,
            pv_sendable,
            self.prediction_started.elapsed().as_secs_f64(),
        );
        self.stage_timings
            .entry("owned_prediction")
            .or_default()
            .observe(stage);
        self.ready_physics_contacts = simulated.contacts;
        // A Roblox client's PhysicsSenderS2 sends at DFIntS2PhysicsSenderRate
        // (15 per second in the live client settings): a part moved every
        // frame reaches the server every 4 or 5 frames, with its pose at send
        // time, and a part that stopped changing goes to sleep (send_sleep).
        // The simulation still steps every tick; only the send waits.
        let now = self.prediction_started.elapsed().as_secs_f64();
        self.owned_parts_written.extend(simulated.written.iter().copied());
        // Hoist the send-rate poll and the present-set so ROVE_PHYSICS_A1 can
        // inject the owned root alongside the other parts below. When the flag is
        // off, the rate is polled exactly as before (only when there are parts),
        // so shipped cadence is unchanged.
        let present: std::collections::HashSet<u64> =
            simulated.parts.iter().map(|p| p.id).collect();
        let rate_ready = if simulated.parts.is_empty() {
            physics_a1_mode() && self.owned_parts_send_rate.ready(now)
        } else {
            self.owned_parts_send_rate.ready(now)
        };
        let mut parts = if simulated.parts.is_empty() {
            self.owned_parts_sleep.clear();
            Vec::new()
        } else if !rate_ready {
            Vec::new()
        } else {
            let written = std::mem::take(&mut self.owned_parts_written);
            self.owned_parts_sleep.retain(|id, _| present.contains(id));
            let sleep = &mut self.owned_parts_sleep;
            simulated.parts.into_iter().filter(|part| {
                sleep.entry(part.id).or_default().due(crate::send_sleep::Pose {
                    position: part.position, rotation: part.rotation,
                    linear: part.linear, angular: part.angular,
                }, written.contains(&part.id))
            }).collect()
        };
        // ROVE_PHYSICS_A1: replicate the owned character root through the ISR
        // (0xa1/ch5) path the real client uses, UNLESS it is already a simulated
        // owned part (then it already rides ch5 and must not be double-sent). The
        // matching 0x1b/ch6 send is suppressed in the send loop under this flag.
        if physics_a1_mode() && rate_ready && local_owner != u64::MAX {
            if let Some(frame) = self.prediction.last_frame().copied() {
                let rid = frame.binding.root_part_id;
                if !present.contains(&rid) {
                    parts.push(crate::owned_part_poses::PartFrame {
                        id: rid,
                        position: frame.position,
                        rotation: frame.rotation,
                        linear: frame.velocity,
                        angular: [0.0; 3],
                    });
                }
            }
        }
        let send_adaptive = !legacy_pv_sendable;
        for part in parts {
            match crate::isr_sender::record(schema, &view, &part, send_adaptive) {
                Ok(record) => {
                    self.ready_owned_parts
                        .push((part.id, record, self.owned_part_clock.step));
                }
                Err(reason) => {
                    self.owned_parts.reject(reason);
                    continue;
                }
            }
        }
        let own_root_pose = locate_character(&view, &player)
            .and_then(|char_id| {
                self.milestones.mark("character_located");
                let kids = self.own_character_children.get(&view, &char_id);
                locate_character_root(&view, &char_id, kids, Some(&self.rpc_class_parents))
            })
            .and_then(|root| root_position(&view, &root).map(|position| (root, position)));
        // Replicate the LocalPlayer's ChararacterRegionId on ch5/0xa1 like a
        // real client: region = floor(characterPosition/64) per axis (real
        // client sub_10509C76C) on a StreamingEnabled world. A malformed record
        // is never queued; a lookup failure simply skips this tick.
        // (ROVE_NO_PLAYER_ISR disables.)
        if player_isr_mode() {
            // CameraViewportSize (Vec2): the client window viewport. A real
            // client sends it on resize; a headless client reports it once, with
            // the value a real MacPlayer client of this build reported (matching
            // Rove's advertised MacPlayer user-agent). Not gated by streaming.
            if !self.player_viewport_sent {
                if let Ok(record) = crate::isr_sender::player_viewport_record(schema, &view, &player, [1000.0, 600.0]) {
                    let pid = player
                        .split_once(':')
                        .and_then(|(s, i)| Some((s.parse::<u32>().ok()?, i.parse::<u32>().ok()?)))
                        .map(|(s, i)| ((s as u64) << 32) | i as u64)
                        .unwrap_or(0);
                    self.ready_owned_parts.push((pid, record, self.owned_part_clock.step));
                    self.player_viewport_sent = true;
                }
            }
            if let Some((root, position)) = own_root_pose.as_ref() {
                let streaming_on = {
                    let mut id: &str = root;
                    let mut enabled = false;
                    for _ in 0..128 {
                        if view.class_name(id) == Some("Workspace") {
                            enabled = view.get_property(id, "StreamingEnabled")
                                == Some(serde_json::Value::Bool(true));
                            break;
                        }
                        match view.parent(id) {
                            Some(parent) => id = parent,
                            None => break,
                        }
                    }
                    enabled
                };
                // Only the StreamingEnabled path is live-validated: send the
                // real region there. On a non-streaming world the real client's
                // wire behaviour (sentinel vs silence) is unconfirmed, so send
                // nothing rather than risk a new divergence.
                if streaming_on {
                    let region = [
                        (position[0] / 64.0).floor() as f32,
                        (position[1] / 64.0).floor() as f32,
                        (position[2] / 64.0).floor() as f32,
                    ];
                    if let Ok(record) = crate::isr_sender::player_region_record(schema, &view, &player, region) {
                        let pid = player
                            .split_once(':')
                            .and_then(|(s, i)| Some((s.parse::<u32>().ok()?, i.parse::<u32>().ok()?)))
                            .map(|(s, i)| ((s as u64) << 32) | i as u64)
                            .unwrap_or(0);
                        self.ready_owned_parts.push((pid, record, self.owned_part_clock.step));
                    }
                }
                // NetworkHumanoidState (enum, ch5/0xa1): the own Humanoid's
                // network state. For a modern ControllerManager-driven character
                // the real client emits a CONSTANT 0x0f=15 (RE sub_10316C434
                // default; capture: 13/13 records = 0x0f), NOT the live
                // HumanoidStateType. Re-sent on state change, but the value never
                // varies, so a headless client reports it once. Not streaming-gated.
                if !self.player_humanoid_state_sent {
                    let character = view.parent(root);
                    let humanoid = character.and_then(|character| {
                        view.child_nodes(character)
                            .into_iter()
                            .find(|node| node.class_name() == "Humanoid")
                            .map(|node| node.id().to_owned())
                    });
                    if let Some(humanoid) = humanoid {
                        if let Ok(record) =
                            crate::isr_sender::humanoid_network_state_record(schema, &view, &humanoid, 0x0f)
                        {
                            let hid = humanoid
                                .split_once(':')
                                .and_then(|(s, i)| Some((s.parse::<u32>().ok()?, i.parse::<u32>().ok()?)))
                                .map(|(s, i)| ((s as u64) << 32) | i as u64)
                                .unwrap_or(0);
                            self.ready_owned_parts.push((hid, record, self.owned_part_clock.step));
                            self.player_humanoid_state_sent = true;
                        }
                    }
                }
            }
        }
        let region_received = own_root_pose
            .as_ref()
            .map(|(root, _position)| {
                // A received root pose is sufficient evidence to simulate
                // locally; region coverage is advisory (servers often stream
                // regions that do not contain the spawn cell yet).
                crate::received_world_ready::can_simulate(&view, root, true, self.initial_tag)
            })
            .unwrap_or(false);
        // Aim the streaming focus at our own character once its root pose is
        // known. Otherwise the focus only echoes the last streamed region
        // center (below), which on a StreamingEnabled place may never cover the
        // spawn cell — the server then streams the character back out and it
        // never fully materializes (the `no_character` reset loop).
        if let Some((_, position)) = &own_root_pose {
            let center = [position[0] as f32, position[1] as f32, position[2] as f32];
            self.own_focus_center = Some(center);
            // Proactively focus the streamer on the character as soon as its
            // root pose is known, and again when it crosses into a new ~64-stud
            // region. Without this the focus is only sent after the server
            // streams a region (below), but the server streams nothing until it
            // has a focus near the character — the spawn deadlock that leaves
            // the character un-streamed (`no_character` reset loop).
            let moved = self
                .last_focus_center
                .map_or(true, |prev| (0..3).any(|i| (prev[i] - center[i]).abs() >= 64.0));
            if moved {
                self.focus_id = self.focus_id.wrapping_add(1);
                if let Ok(packet) = replication_focus(self.focus_id, center, 512.0, 4000) {
                    self.pending_focus = Some(packet);
                    self.last_focus_center = Some(center);
                }
            }
        }
        let stage = Instant::now();
        self.prediction.terrain_voxels_received = self.received_cluster_packets > 0;
        let frame = match self.prediction.advance_with_water(
            self.owned_parts.water_grid(),
            &view,
            &self.rpc_class_parents,
            &player,
            self.user_id,
            scope,
            region_received,
            &intents,
            self.prediction_started.elapsed().as_secs_f64(),
        ) {
            Ok(frame) => frame,
            Err(_) => {
                // Reset transient invalid/stale simulator state instead of
                // permanently disabling character physics for the session.
                self.prediction = LocalPrediction::default();
                self.last_physics_warning = Some("local-prediction-failed");
                self.physics_warnings = self.physics_warnings.saturating_add(1);
                return Err("local-prediction-failed");
            }
        };
        self.stage_timings
            .entry("character_prediction")
            .or_default()
            .observe(stage);
        let stage = Instant::now();
        self.prepare_character_contacts(&view, &player, local_owner, frame.is_some());
        self.stage_timings
            .entry("character_contacts")
            .or_default()
            .observe(stage);
        if frame.as_ref().is_some_and(|f| f.fixed_steps > 0) {
            self.milestones.mark("first_character_frame");
        }
        if let (Some(engine), Some(mut feedback)) = (self.engine.as_mut(), self.prediction.feedback()) {
            // The seats the character touches now: the VM's seats ask the
            // server to seat it, as a Roblox client's Seat does on its touch.
            let seats = self.owned_parts.seat_contacts(&view);
            if !seats.is_empty() {
                feedback["seat_contacts"] = json!(seats);
            }
            engine
                .queue_physics_feedback(view.sequence(), feedback)
                .map_err(|_| "physics-feedback-queue-failed")?;
        }
        Ok(frame)
    }

    /// Touches between the own character's parts and anchored touch
    /// listeners, reported like a real client reports contacts for the parts
    /// it simulates. Only while this client simulates the character: it owns
    /// the root and the place is not server-authority (there the server
    /// simulates, and detects, the character's touches itself).
    fn prepare_character_contacts(
        &mut self,
        view: &rove_client_core::world::WorldView,
        player: &str,
        local_owner: u64,
        advanced: bool,
    ) {
        let guid = |id: u64| format!("{}:{}", id >> 32, id as u32);
        let posed = (local_owner != u64::MAX && !self.prediction.server_authority())
            .then(|| self.prediction.last_frame().copied())
            .flatten()
            .and_then(|frame| {
                let root = guid(frame.binding.root_part_id);
                let character = guid(frame.binding.character_id);
                // The binding is for this player's current character.
                (locate_character(view, player).as_deref() == Some(character.as_str())
                    && network_owner_id(view, &root) == Some(local_owner))
                .then_some(())?;
                let workspace = crate::owned_part_scene::workspace(view, &root)?;
                let parts = self.character_parts_cache.character_parts(
                    view,
                    &self.rpc_class_parents,
                    &character,
                    &root,
                    (frame.position, frame.rotation),
                );
                Some((workspace, parts))
            });
        let (workspace, parts) = posed.unwrap_or_else(|| (Arc::from(""), Vec::new()));
        for packet in
            self.owned_parts
                .character_contacts(view, &self.rpc_class_parents, &workspace, &parts,
                    if advanced { self.prediction.contact_path() } else { &[] },
                    self.prediction_started.elapsed().as_secs_f64())
        {
            if self.ready_character_contacts.len() < 1024 {
                self.ready_character_contacts.push(packet);
            } else {
                self.character_contacts_dropped += 1;
            }
        }
    }

    fn prepare_property_acks(&mut self) -> Result<Option<PreparedPropertyAcks>, &'static str> {
        let Some(view) = self.core.world_view() else {
            return Ok(None);
        };
        self.property_acks
            .prepare(&view)
            .map_err(|_| "property-acknowledgement-prepare-failed")
    }

    fn flush_rpc_outbound(&mut self) -> Result<(), &'static str> {
        use crate::net_inspector::{self as net, Category, Dir, RemoteCall};
        if self.rpc.is_none() {
            return Ok(());
        }
        let scope = self.core.scope().ok_or("remote-session-scope-missing")?;
        // The own root's network owner, which touch requests need: found on the
        // first touch of this flush (it walks the character), not on every flush.
        let mut local_owner: Option<Option<u64>> = None;
        let schema = self.core.schema().ok_or("world-schema-unavailable")?;
        let view = self.core.world_view().ok_or("world-view-unavailable")?;
        let rpc = self.rpc.as_mut().ok_or("remote-session-missing")?;
        // The network inspector: the spy and the log format text only while
        // they are on; blocks are checked for every request (two atomic loads).
        let spy = net::spy_on();
        let log = net::log_on();
        let path_of = |id: &str| net::instance_path(&view, id);
        let resolve = |id: &str| view.contains(id).then(|| net::instance_path(&view, id));
        let args_text = |values: &[Value]| -> Vec<String> {
            values.iter().map(|v| net::format_value(v, &resolve, true)).collect()
        };
        let script_of = |event: &Value| match event.get("script") {
            Some(Value::String(id)) => Some(if view.contains(id) { path_of(id) } else { "a script Rove made".to_owned() }),
            Some(Value::Null) => Some("executor".to_owned()),
            _ => None,
        };
        // Summaries of the requests this flush queues into the RPC session;
        // they become the summary of the packets drained below.
        let mut queued_notes: Vec<String> = Vec::new();
        let mut queued_chat = 0usize;
        let mut queued_requests = 0usize;
        if let Some(engine) = self.engine.as_mut() {
            for reply in engine.take_remote_client_replies() {
                // Never blocked: the server keeps InvokeClient calls pending
                // until they are answered.
                rpc.queue_client_reply(scope, client_reply_from_value(&reply)?)
                    .map_err(|_| "remote-reply-rejected")?;
                if reply["ok"] == true {
                    self.remote_client_callback_successes += 1;
                } else {
                    self.remote_client_callback_errors += 1;
                    self.last_client_callback_error = reply["error"]
                        .as_str()
                        .map(|s| s.chars().take(256).collect());
                }
                if spy {
                    if let Some(node) = reply["node"].as_str() {
                        let args = match reply["values"].as_array() {
                            Some(values) if reply["ok"] == true => args_text(values),
                            _ => vec![format!("error: {}", reply["error"].as_str().unwrap_or("?"))],
                        };
                        net::remote_call(RemoteCall {
                            dir: Dir::Out, kind: "Reply", class: "RemoteFunction".into(), path: path_of(node), args,
                            script: None, request_id: reply["request_id"].as_u64(), blocked: false,
                        });
                    }
                }
            }
            let mut contacts = Vec::new();
            for event in engine.take_remote_server_events() {
                if (event.get("event").is_some() || event.get("touch").is_some())
                    && self.rpc_class_parents.is_empty()
                {
                    self.rpc_class_parents = serde_json::from_value(engine.class_parents().clone())
                        .map_err(|_| "remote-class-metadata-invalid")?;
                }
                if let Some(touch) = event.get("touch") {
                    if net::blocks(Category::Touches) {
                        net::note_blocked(1);
                        continue;
                    }
                    // A touch the server wouldn't accept from this client is
                    // dropped (and counted), never a reason to end the session.
                    let local_owner = *local_owner.get_or_insert_with(|| {
                        local_player_id(&view, &self.player_ids, self.user_id, self.announced_players.as_ref()).ok().flatten().and_then(|player| {
                            local_network_owner(
                                &view,
                                &player,
                                &mut self.own_character_children,
                                &self.rpc_class_parents,
                                &mut self.server_network_owner,
                            )
                        })
                    });
                    match touch_request(touch, &view, scope, local_owner, &self.rpc_class_parents) {
                        Ok(contact) => contacts.push(contact),
                        Err(reason) => {
                            self.touch_requests_rejected += 1;
                            self.last_touch_request_rejection = Some(reason);
                        }
                    }
                } else if let Some(local) = event.get("new_instance").and_then(Value::as_str) {
                    // An instance the client makes and replicates itself (a
                    // tool's RightGrip): a GUID in this client's scope.
                    let Ok(client_scope) = u32::try_from(scope) else { continue };
                    self.client_instance_next = self.client_instance_next.wrapping_add(1).max(1);
                    let guid = format!("{client_scope}:{}", self.client_instance_next);
                    let properties: Vec<(String, Value)> = event["properties"]
                        .as_array()
                        .map(|rows| {
                            rows.iter()
                                .filter_map(|row| Some((row[0].as_str()?.to_owned(), row[1].clone())))
                                .collect()
                        })
                        .unwrap_or_default();
                    let class = event["class"].as_str().unwrap_or("");
                    let parent = event["parent"]["$ref"].as_str().unwrap_or("");
                    let encoded = rove_client_core::client_properties::encode_new_instance(
                        schema, &view, &guid, class, &properties, parent,
                    );
                    match encoded {
                        Ok(payload) => {
                            if self.client_instances.len() >= 4096 {
                                self.client_instances.clear();
                            }
                            self.client_instances.insert(local.to_owned(), guid.clone());
                            self.client_instances_sent += 1;
                            let summary = log.then(|| format!("New {class} {guid} in {}", path_of(parent)));
                            self.ready_rpc_outbound.push(EncodedRpcPacket {
                                channel: 1,
                                kind: RpcOutboundKind::ServerEvent,
                                payload,
                                category: Category::Replication,
                                summary,
                            });
                        }
                        Err(error) => {
                            self.client_instance_failures += 1;
                            self.last_client_instance_failure = Some(format!("{class}: {error}"));
                        }
                    }
                } else if let Some(local) = event.get("remove_instance").and_then(Value::as_str) {
                    let Some(guid) = self.client_instances.remove(local) else { continue };
                    if let Ok(payload) = rove_client_core::client_properties::encode_removal(&guid) {
                        let summary = log.then(|| format!("Removed {guid}"));
                        self.ready_rpc_outbound.push(EncodedRpcPacket {
                            channel: 1,
                            kind: RpcOutboundKind::ServerEvent,
                            payload,
                            category: Category::Replication,
                            summary,
                        });
                    }
                } else if let Some(property) = event.get("property").and_then(Value::as_str) {
                    // The local Humanoid's own client-replicated properties. One
                    // whose Humanoid already left, or that this server's schema
                    // lacks, is dropped like the engine would.
                    let Some(node) = event.get("node").and_then(Value::as_str) else { continue };
                    // Part of the character's movement: frozen or blocked
                    // with it (before its version is taken, so the next one
                    // sent still follows the last one the server saw).
                    if net::blocks(Category::Movement) {
                        net::note_blocked(1);
                        continue;
                    }
                    let version = self.client_property_versions.take(node, property);
                    let Ok(payload) = rove_client_core::client_properties::encode_change(
                        schema,
                        &view,
                        node,
                        property,
                        &event["value"],
                        version,
                    ) else {
                        continue;
                    };
                    self.client_properties_sent += 1;
                    let summary = log.then(|| format!("Property {}.{property} ← {}", path_of(node),
                        net::format_value(&event["value"], &resolve, false)));
                    self.ready_rpc_outbound.push(EncodedRpcPacket {
                        channel: 1,
                        kind: RpcOutboundKind::ServerEvent,
                        payload,
                        category: Category::Movement,
                        summary,
                    });
                } else if event.get("event").is_some() {
                    let signal = reflected_signal_from_value(&event)?;
                    let category = reflected_signal_category(&view, &signal.node, &signal.name);
                    if net::blocks(category) {
                        net::note_blocked(1);
                        continue;
                    }
                    let encoded =
                        encode_reflected_signal(schema, &view, &signal, &self.rpc_class_parents);
                    // Engine-raised updates (animation tracks) whose Instance left
                    // the world before the flush are dropped, as the engine would.
                    let payload = match encoded {
                        Err(_) if event["best_effort"] == true => continue,
                        other => other.map_err(|_| "remote-signal-encode-failed")?,
                    };
                    let summary = log.then(|| {
                        let args = args_text(&signal.arguments).join(", ");
                        format!("Event {}.{} fired: {{{args}}}", path_of(&signal.node), signal.name)
                    });
                    self.ready_rpc_outbound.push(EncodedRpcPacket {
                        channel: 1,
                        kind: RpcOutboundKind::ServerEvent,
                        payload,
                        category,
                        summary,
                    });
                } else {
                    // FireServer on a RemoteEvent or UnreliableRemoteEvent.
                    let node = event["node"].as_str().unwrap_or("");
                    let needs_path = spy || log || net::remote_blocks_set();
                    let path = if needs_path { path_of(node) } else { String::new() };
                    let category = if is_chat_remote(&path) { Category::Chat } else { Category::Remotes };
                    let blocked = net::blocks(category) || net::remote_blocked(&path);
                    let arguments = event["arguments"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    if spy {
                        net::remote_call(RemoteCall {
                            dir: Dir::Out, kind: "FireServer",
                            class: view.class_name(node).unwrap_or("RemoteEvent").to_owned(),
                            path: path.clone(), args: args_text(arguments), script: script_of(&event),
                            request_id: None, blocked,
                        });
                    }
                    if blocked {
                        net::note_blocked(1);
                        continue;
                    }
                    let server_event = match server_event_from_value(&event, &view) {
                        Ok(server_event) => server_event,
                        // The server removed the RemoteEvent after the script
                        // fired it. A real client had already sent it, and the
                        // server drops an event for a removed receiver: drop
                        // it here and keep the session.
                        Err("remote-event-class-invalid") => {
                            rpc.note_dropped();
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    rpc.queue_server_event(scope, server_event)
                        .map_err(|_| "remote-event-rejected")?;
                    queued_requests += 1;
                    queued_chat += usize::from(category == Category::Chat);
                    if log {
                        queued_notes.push(format!("RemoteEvent {path} fired: {{{}}}", args_text(arguments).join(", ")));
                    }
                }
            }
            if !contacts.is_empty() {
                let payload =
                    contact_batch(&contacts).map_err(|_| "touch-request-encode-failed")?;
                let summary = log.then(|| format!("Touch requests ({})", contacts.len()));
                self.ready_rpc_outbound.push(EncodedRpcPacket {
                    channel: 7,
                    kind: RpcOutboundKind::TouchContact,
                    payload,
                    category: Category::Touches,
                    summary,
                });
            }
            let active = engine
                .active_remote_server_requests()
                .map_err(|_| "remote-state-unavailable")?;
            let mut refused = Vec::new();
            for call in engine
                .take_remote_server_calls()
                .map_err(|_| "remote-state-unavailable")?
            {
                let request_id = call["request_id"].as_u64();
                if request_id.is_some_and(|id| active.contains(&id)) {
                    let node = call["node"].as_str().unwrap_or("");
                    let needs_path = spy || log || net::remote_blocks_set();
                    let path = if needs_path { path_of(node) } else { String::new() };
                    let blocked = net::blocks(Category::Remotes) || net::remote_blocked(&path);
                    let arguments = call["arguments"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    if spy {
                        net::remote_call(RemoteCall {
                            dir: Dir::Out, kind: "InvokeServer", class: "RemoteFunction".into(),
                            path: path.clone(), args: args_text(arguments), script: script_of(&call),
                            request_id, blocked,
                        });
                    }
                    if blocked {
                        // Finish the call now with an error rather than leave
                        // its script waiting for an answer that can't come.
                        net::note_blocked(1);
                        refused.push(json!({"node": node, "request_id": request_id, "ok": false,
                            "error": "InvokeServer was blocked by Rove's network controls"}));
                        continue;
                    }
                    rpc.queue_server_call(scope, server_call_from_value(&call)?)
                        .map_err(|_| "remote-call-rejected")?;
                    queued_requests += 1;
                    if log {
                        queued_notes.push(format!("RemoteFunction {path} invoked: {{{}}}", args_text(arguments).join(", ")));
                    }
                }
            }
            if !refused.is_empty() {
                engine
                    .queue_remote_server_results(refused)
                    .map_err(|_| "remote-result-queue-rejected")?;
            }
        }
        let mut transport = EncodedRpcOutbound::default();
        rpc.drain_outbound(
            scope,
            schema,
            &view,
            self.core.world_sequence().unwrap_or(0),
            &mut transport,
            16,
        )
        .map_err(|error| {
            eprintln!("remote outbound encode failed: {error}");
            "remote-reply-encode-failed"
        })?;
        let dropped = rpc.take_dropped_results();
        if !dropped.is_empty() {
            if let Some(engine) = self.engine.as_mut() {
                engine
                    .queue_remote_server_results(dropped.into_iter().map(remote_result_to_value).collect())
                    .map_err(|_| "remote-result-queue-rejected")?;
            }
        }
        // Requests and replies drained together: all chat if only chat was queued.
        if queued_requests > 0 && queued_chat == queued_requests {
            for packet in &mut transport.payloads {
                if packet.kind == RpcOutboundKind::ServerEvent {
                    packet.category = Category::Chat;
                }
            }
        }
        if log && !queued_notes.is_empty() {
            if let Some(first) = transport
                .payloads
                .iter_mut()
                .find(|p| matches!(p.kind, RpcOutboundKind::ServerEvent | RpcOutboundKind::ServerCall))
            {
                first.summary = Some(net::headline(&queued_notes, queued_notes.len()));
            }
        }
        self.ready_rpc_outbound.append(&mut transport.payloads);
        Ok(())
    }
    fn observe(&mut self, record: &SessionRecord) -> Result<(), &'static str> {
        if record.pings.len() > crate::ping_responder::MAX_PING_ITEMS {
            return Err("committed-ping-batch-limit");
        }
        let mut pings = Vec::with_capacity(record.pings.len());
        for ping in &record.pings {
            let kind = ping["kind"]
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .filter(|k| matches!(*k, 5 | 6))
                .ok_or("invalid-committed-ping")?;
            let flags = ping["flags"]
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .filter(|f| *f <= 0x1f)
                .ok_or("invalid-committed-ping")?;
            if flags & !5 == 0 {
                pings.push(PingItem::from_record(ping).map_err(|_| "invalid-committed-ping")?);
            } else {
                let timestamp = ping["timestamp"].as_u64().ok_or("invalid-committed-ping")?;
                let first_word = ping["first_word"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or("invalid-committed-ping")?;
                let trailer = ping["trailer_words"]
                    .as_array()
                    .filter(|a| a.len() == 2)
                    .ok_or("invalid-committed-ping")?;
                let t0 = trailer[0]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or("invalid-committed-ping")?;
                let t1 = trailer[1]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or("invalid-committed-ping")?;
                let unreliable = ping["unreliable"]
                    .as_bool()
                    .ok_or("invalid-committed-ping")?;
                let synthetic = if kind == 6 || flags & 1 != 0 {
                    json!({
                        "kind": 6,
                        "flags": 0,
                        "timestamp": timestamp,
                        "first_word": first_word,
                        "reply_words": [],
                        "trailer_words": [t0, t1],
                        "unreliable": unreliable,
                        "extra_word": Value::Null,
                    })
                } else {
                    json!({
                        "kind": 5,
                        "flags": 4,
                        "timestamp": timestamp,
                        "first_word": first_word,
                        "reply_words": [],
                        "trailer_words": [t0, t1],
                        "unreliable": unreliable,
                        "extra_word": 0u32,
                    })
                };
                pings
                    .push(PingItem::from_record(&synthetic).map_err(|_| "invalid-committed-ping")?);
            }
        }
        // Tag 12: ReplicatedFirst has finished replicating (it arrives long
        // before 13, the end of the initial world).
        if record.tags.contains(&12) {
            self.milestones.mark("replicated_first_tag");
        }
        if !self.initial_tag && record.tags.contains(&13) {
            self.initial_tag = true;
            self.milestones.mark("initial_world_tag");
        }
        for ping in &record.pings {
            self.pings.observe(
                ping["kind"].as_u64().ok_or("invalid-committed-ping")? as u8,
                ping["flags"].as_u64().ok_or("invalid-committed-ping")? as u8,
            );
        }
        if let Some(actions) = record.world_delta.lifecycle_actions() {
            for action in actions {
                self.attribute_receipts.observe(action);
                if let Some(id) = action["id"].as_str() {
                    match action["kind"].as_str() {
                        Some("create") if action["node"]["class_name"] == "Player" => {
                            if self.player_ids.len() >= 1024 && !self.player_ids.contains(id) {
                                return Err("player-index-limit");
                            }
                            self.player_ids.insert(id.to_owned());
                        }
                        Some("remove") => {
                            self.player_ids.remove(id);
                            self.remote_physics_poses.remove(id);
                            self.dirty_remote_physics_poses.remove(id);
                        }
                        _ => {}
                    }
                }
            }
        }
        let mut pinned_regions: Vec<Value> = Vec::new();
        for meta in &record.metadata {
            match meta.get("kind").and_then(Value::as_str) {
                Some("guid_batch") => {
                    self.destroy_instance_batches_received =
                        self.destroy_instance_batches_received.saturating_add(1);
                    let destroyed = meta
                        .get("keys")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len) as u64;
                    self.destroyed_instances_received =
                        self.destroyed_instances_received.saturating_add(destroyed);
                }
                Some("server_step") => {
                    if let Some(step_i64) = meta.get("value").and_then(Value::as_i64) {
                        let step = (step_i64 as i32) as u32;
                        self.isr_timestamp_items_received =
                            self.isr_timestamp_items_received.saturating_add(1);
                        if self
                            .last_isr_timestamp_step
                            .is_none_or(|prev| (step.wrapping_sub(prev) as i32) > 0)
                        {
                            self.last_isr_timestamp_step = Some(step);
                        }
                        self.input_clock.observe(step, Instant::now());
                    }
                }
                Some("stream_pin") => {
                    self.stream_pin_items_received =
                        self.stream_pin_items_received.saturating_add(1);
                    if let Some(regions) = meta.get("regions").and_then(Value::as_array) {
                        pinned_regions.extend(regions.iter().cloned());
                    }
                }
                _ => {}
            }
        }
        let new_region_count = record.regions.len().saturating_add(pinned_regions.len());
        let had_regions = self.regions;
        for region in record.regions.iter().chain(&pinned_regions) {
            self.region_records.observe(region);
        }
        self.streaming.observe(record.regions.iter().chain(&pinned_regions));
        if let Some(packet) = self
            .streaming
            .capacity_update(Instant::now(), || rove_client_core::memory::current_process_rss_bytes().ok())
        {
            self.pending_capacity = Some(packet);
        }
        if self.region_records.len() > 100_000 {
            return Err("streaming-region-history-limit");
        }
        self.events += record.events.len() as u64;
        self.regions += new_region_count as u64;
        self.property_changes += record.property_changes.len() as u64;
        self.metadata += record.metadata.len() as u64;
        // Without a focus the streamer has no idea what to send, so the
        // spawn region never materializes. Echo the latest region center
        // back with a generous radius until the character arrives.
        if new_region_count != 0 || (had_regions == 0 && self.regions != 0) {
            // Prefer our own character's position so the server keeps its
            // region streamed in; fall back to the last streamed region center
            // (64-stud cell indices -> world studs) before the character pose
            // is known.
            let center = self.own_focus_center.or_else(|| {
                self.region_records.last_coordinate().map(|cell| {
                    let to_f32 = |index: usize| (cell[index] * 64.0 + 32.0) as f32;
                    [to_f32(0), to_f32(1), to_f32(2)]
                })
            });
            if let Some(center) = center {
                self.focus_id = self.focus_id.wrapping_add(1);
                if let Ok(packet) = replication_focus(self.focus_id, center, 512.0, 4000) {
                    self.pending_focus = Some(packet);
                    self.last_focus_center = Some(center);
                }
            }
        }
        for change in &record.property_changes {
            let Some(id) = change["id"].as_str() else {
                continue;
            };
            let Some(index) = change["property_index"].as_u64() else {
                continue;
            };
            let Some(property) = self
                .core
                .schema()
                .and_then(|schema| schema.properties.get(index as usize))
            else {
                continue;
            };
            if matches!(property.name.as_str(), "Archivable" | "archivable") {
                let value = self
                    .core
                    .world_view()
                    .and_then(|view| view.get_property(id, &property.name));
                self.archivable_receipts
                    .observe(id, record.world_sequence, value.as_ref());
            }
        }
        self.validated_pings.extend(pings);
        self.own_character_children
            .observe(record.world_sequence, record.world_delta.lifecycle_actions());
        if !record.events.is_empty() {
            let view = self.core.world_view();
            let local_player = self.local_player().ok().flatten();
            for event in &record.events {
                let id = event["key"].as_str().unwrap_or_default();
                let name = event["name"].as_str().unwrap_or_default();
                // A server-initiated teleport of this client (TeleportState
                // RequestedFromServer = 0). The server fires these on every
                // player; only the local player's are ours.
                if local_player.as_deref() == Some(id) && event["arguments"][0].as_u64() == Some(0) {
                    if name == "OnTeleport" {
                        self.teleport_place = event["arguments"][1].as_u64().filter(|p| *p > 0);
                    } else if name == "OnTeleportInternal" && !crate::session_control::teleport_pending() {
                        if let Some(request) = crate::session_control::TeleportRequest::from_info(
                            self.teleport_place.unwrap_or(0), &event["arguments"][1])
                        {
                            self.teleport_requested = Some(request.summary());
                            crate::session_control::request_teleport(request);
                        }
                    }
                }
                let class = view.as_ref().and_then(|v| v.class_name(id)).unwrap_or("?");
                let key = format!("{class}.{name}");
                if self.received_events.len() < 64 || self.received_events.contains_key(&key) {
                    *self.received_events.entry(key.clone()).or_default() += 1;
                }
            }
        }
        self.prediction.observe_replication(record);
        self.owned_parts.observe_replication(record);
        Ok(())
    }
    fn marker(&mut self, payload: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
        if self.core.scope().is_none() {
            return Err("marker-before-globals");
        }
        self.markers.add(payload).map_err(|_| "marker-rejected")?;
        Ok(self.flush_markers())
    }
    fn flush_markers(&mut self) -> Vec<Vec<u8>> {
        self.markers.drain(MarkerReadiness {
            client_scope_received: self.core.scope().is_some(),
            initial_world_tag_received: self.initial_tag,
        })
    }
    fn spawn_evidence(&self) -> Result<SpawnEvidence, &'static str> {
        let player_id = match self.local_player() {
            Ok(Some(player_id)) => player_id,
            Ok(None) | Err("ambiguous-session-player") => return Ok(SpawnEvidence::default()),
            Err(error) => return Err(error),
        };
        let schema = self.core.schema().ok_or("world-schema-unavailable")?;
        let view = self.core.world_view().ok_or("world-view-unavailable")?;
        Ok(evaluate_spawn_evidence(
            schema,
            &view,
            player_id,
            &self.region_records,
        ))
    }

    #[allow(dead_code)]
    fn pending_sets_count(&self) -> usize {
        0
    }

    fn prepare_streaming_resume(&mut self) -> Result<Option<Vec<u8>>, &'static str> {
        if self.streaming_ready_sent {
            return Ok(None);
        }
        let evidence = self.spawn_evidence()?;
        // Streaming servers deliver the character only after the client
        // acknowledges the spawn region, so the handshake must not wait for
        // the character itself (chicken-and-egg on streaming places). Any
        // received region proves streaming has begun; a resolved character
        // (including the name fallback) proves it too, because some servers
        // never publish regions before the ack.
        let region_known = evidence.spawn_region_received
            || self.regions > 0
            || evidence.player_spawned
            || evidence.character_resolved;
        if !region_known {
            return Ok(None);
        }
        let Some(player) = evidence.player_id else {
            return Ok(None);
        };
        let property = evidence
            .pause_property_id
            .ok_or("gameplay-pause-property-unavailable")?;
        let payload = streaming_ready(
            parse_instance_guid(&player)?,
            property,
            9,
            StreamingEvidence {
                player_spawned: evidence.player_spawned,
                spawn_region_received: region_known,
            },
        )
        .map_err(|_| "streaming-resume-encode-failed")?;
        self.streaming_ready_sent = true;
        // Opt-in: some servers re-send the character on this request and
        // stall spawning, so it stays off unless explicitly enabled.
        if std::env::var_os("ROVE_SEND_CHAR_REQUEST").is_some() {
            if let Ok(request) = request_character(parse_instance_guid(&player)?) {
                self.pending_character_request = Some(request);
            }
        }
        Ok(Some(payload))
    }

    fn summary(&self) -> Value {
        crate::memory_diagnostics::heap("world_before_summary");
        if std::env::var_os("ROVE_MEMORY_DIAGNOSTICS").is_some() {
            eprintln!("MEMORY_DIAG_CORE {}", self.core.storage_profile());
        }
        let view = self.core.world_view();
        let own = self.local_player().ok().flatten();
        let own_in_players = view
            .as_ref()
            .zip(own.as_deref())
            .is_some_and(|(world, id)| {
                world.parent(id).and_then(|parent| world.class_name(parent)) == Some("Players")
            });
        let character_received = view
            .as_ref()
            .zip(own.as_deref())
            .is_some_and(|(world, id)| {
                world
                    .get_property(id, "Character")
                    .and_then(|v| v["$ref"].as_str().map(str::to_owned))
                    .is_some_and(|character| world.class_name(&character) == Some("Model"))
            });
        let evidence = self.spawn_evidence().unwrap_or_default();
        let gameplay_paused = view
            .as_ref()
            .zip(own.as_deref())
            .and_then(|(world, id)| world.get_property(id, "GameplayPaused"));
        let mut report = json!({"schema_received":self.core.schema_installed(), "globals_received":self.core.scope().is_some(),
            "world_stage_timings":self.stage_timings,
            "initial_world_tag_received":self.initial_tag, "world_packets_committed":self.core.committed_packets(),
            "world_packets_rejected":self.core.rejected_packets(), "world_nodes":view.map_or(0,|v|v.node_count()),
            "property_storage":rove_client_core::property_storage::statistics(),
            "journal_records_retained":self.core.journal_stats().records,
            "own_player_parented_to_players":own_in_players,"own_character_model_received":character_received,
            "spawn_evidence_complete":evidence.player_spawned && evidence.spawn_region_received,
            "player_spawned":evidence.player_spawned,
            "spawn_region_received":evidence.spawn_region_received,
            "streaming_ready_sent":self.streaming_ready_sent,
            "server_gameplay_paused":gameplay_paused,
            "application_ping_requests_received":self.pings.requests,
            "application_ping_responses_received":self.pings.responses,
            "application_ping_requests_unsupported":self.pings.unsupported,
            "application_ping_replies_sent":0,
            "application_ping_missing_providers":["rust_session_integrity"],
            "replication_markers_pending":self.markers.len(),
            "property_acknowledgments":self.property_acks.report(),
            "simulation_clock":self.simulation_clock.report(),
            "received_property_changes":self.property_changes,
            "instance_state_replication":self.core.instance_state_report(),
            "local_prediction":self.prediction.report(),
            "owned_part_physics":self.owned_parts.report(),
            "owned_part_clock":self.owned_part_clock.report(),
            "physics_enabled":self.physics_enabled,
            "physics_error":self.physics_error,
            "remote_server_results_received":self.remote_server_results_received,
            "remote_server_errors_received":self.remote_server_errors_received,
            "remote_receive_error":self.remote_receive_error,
            "announced_players_service":self.announced_players.is_some(),
            "remote_rpc_pending":self.rpc.as_ref().map_or(0,RpcSession::pending_len),
            "unconsumed_receipts":{"remote_events":self.events,"streaming_regions":self.regions,
                "property_acknowledgements":self.property_acks.report()["pending"],"metadata":self.metadata}});
        report["world_and_player_seen"] = json!(self.world_and_player_seen);
        report["streaming"] = self.streaming.report();
        report["character_contacts_dropped"] = json!(self.character_contacts_dropped);
        // The own root as received: which part, its owner and pose fields.
        if let (Ok(Some(player)), Some(view)) = (self.local_player(), self.core.world_view()) {
            let character = locate_character(&view, &player);
            let root = character.as_deref().and_then(|c| locate_character_root(&view, c, None, None));
            report["own_root"] = json!(root.as_deref().and_then(|root| view.read_only_node(root)).map(|node| json!({
                "id": node.id(), "class": node.class_name(), "owner": node.property_f64("NetworkOwnerV3"),
                "cframe": node.property("CFrame").map(|v| v.to_string().chars().take(200).collect::<String>()),
                "cframe_rev": node.metadata_u64("property_revisions", "CFrame"),
                "pv": node.property("ReplicationPV").map(|v| v.to_string().chars().take(200).collect::<String>()),
                "pv_rev": node.metadata_u64("property_revisions", "ReplicationPV"),
                "anchored": node.property("Anchored"), "character": character,
            })));
        }
        report["input_packets_built"] = json!(self.input_packets_built);
        report["input_server_step_rate"] =
            json!(self.input_clock.snapshot().map(|clock| clock.rate()));
        let (count, low, high, last) = self.isr_step_vs_clock;
        report["isr_step_vs_clock"] = json!({"count":count,"min":(count>0).then_some(low),"max":(count>0).then_some(high),"last":last});
        report["isr_step_offset"] = json!(self.isr_step_gaps.iter().map(|(_, gap)| *gap).max());
        let (late, behind) = self.input_clock.lateness();
        report["input_clock_late_reports"] = json!({"count":late,"max_steps_behind":behind});
        report["last_physics_warning"] = json!(self.last_physics_warning);
        report["client_property_changes_sent"] = json!(self.client_properties_sent);
        report["client_instances_sent"] = json!(self.client_instances_sent);
        report["client_instance_failures"] = json!(self.client_instance_failures);
        report["remote_messages_dropped"] = json!(self.rpc.as_ref().map_or(0, RpcSession::dropped_messages));
        report["last_client_instance_failure"] = json!(self.last_client_instance_failure);
        report["physics_warnings"] = json!(self.physics_warnings);
        report["remote_client_callback_successes"] = json!(self.remote_client_callback_successes);
        report["remote_client_callback_errors"] = json!(self.remote_client_callback_errors);
        report["last_client_callback_error"] = json!(self.last_client_callback_error);
        report["remote_rpc_pending_details"] = self
            .rpc
            .as_ref()
            .map(RpcSession::pending_report)
            .unwrap_or(Value::Null);
        report["attribute_receipts"] = self.attribute_receipts.report();
        report["archivable_receipts"] = self.archivable_receipts.report();
        report["server_feature_count"] = json!(self.server_feature_count);
        report["received_timestamped_packets"] = json!(self.received_timestamped_packets);
        report["last_remote_physics_timestamp_ms"] = json!(self.last_remote_physics_timestamp_ms);
        report["malformed_aux_packets"] = json!(self.malformed_aux_packets);
        report["received_physics_packets"] = json!(self.received_physics_packets);
        report["received_physics_roots"] = json!(self.received_physics_roots);
        report["received_physics"] = json!({
            "packets": self.received_physics_packets,
            "roots_decoded": self.received_physics_roots,
            "complex_subtrees_skipped": self.received_physics_complex_subtrees,
            "remote_world_roots_observed": self.received_physics_remote_world_roots,
            "own_root_frames_ignored": self.received_physics_own_root_ignored,
            "last_remote_timestamp_ms": self.last_remote_physics_timestamp_ms,
            "last_remote_timestamp_secondary": self.last_remote_timestamp_secondary,
            "tracked_remote_roots": self.remote_physics_poses.len(),
            "remote_poses_forwarded_to_vm": self.remote_physics_poses_forwarded,
            "latest_remote_roots": self.remote_physics_poses,
        });
        report["join_milestones_unix_ms"] = json!(self.milestones);
        report["world_packet_reject_reasons"] = json!(self.rejected_packet_reasons);
        report["received_touch_packets"] = json!(self.received_touch_packets);
        report["received_events"] = json!(self.received_events);
        report["teleport_requested"] = json!(self.teleport_requested);
        report["received_touch_transitions"] = json!(self.received_touch_transitions);
        report["touch_requests_rejected"] = json!(self.touch_requests_rejected);
        report["last_touch_request_rejection"] = json!(self.last_touch_request_rejection);
        report["received_cluster_packets"] = json!(self.received_cluster_packets);
        report["received_cluster_bytes"] = json!(self.received_cluster_bytes);
        report["received_cluster_uncompressed_bytes"] =
            json!(self.received_cluster_uncompressed_bytes);
        report["placeid_verified"] = json!(self.placeid_verified);
        report["isr_timestamp_items_received"] = json!(self.isr_timestamp_items_received);
        report["last_isr_timestamp_step"] = json!(self.last_isr_timestamp_step);
        report["destroy_instance_batches_received"] = json!(self.destroy_instance_batches_received);
        report["destroyed_instances_received"] = json!(self.destroyed_instances_received);
        report["stream_pin_items_received"] = json!(self.stream_pin_items_received);
        report["server_disconnect_notification"] = json!(self.disconnect_notification);
        report["handled_auxiliary_packets"] = json!(self.handled_auxiliary_packets);
        report["unhandled_game_packets"] = json!(self.unhandled_game_packets);
        report
    }
    fn local_player(&self) -> Result<Option<String>, &'static str> {
        let Some(world) = self.core.world_view() else {
            return Ok(None);
        };
        local_player_id(&world, &self.player_ids, self.user_id, self.announced_players.as_ref())
    }
    fn finish_engine(&mut self) -> Option<Value> {
        self.engine.take().map(|engine| {
            let mut report = engine.finish();
            if let Some(error) = self.engine_error.take() {
                report["ok"] = json!(false);
                report["ingest_error"] = json!(error);
            }
            report
        })
    }
}

#[derive(Default)]
struct EncodedRpcOutbound {
    payloads: Vec<EncodedRpcPacket>,
}
impl RpcTransport for EncodedRpcOutbound {
    fn send(&mut self, channel: u8, payload: &[u8]) -> Result<(), String> {
        self.send_with_kind(channel, payload, RpcOutboundKind::ClientReply)
    }

    fn send_with_kind(
        &mut self,
        channel: u8,
        payload: &[u8],
        kind: RpcOutboundKind,
    ) -> Result<(), String> {
        let category = match kind {
            RpcOutboundKind::TouchContact => crate::net_inspector::Category::Touches,
            _ => crate::net_inspector::Category::Remotes,
        };
        self.payloads.push(EncodedRpcPacket {
            channel,
            kind,
            payload: payload.to_vec(),
            category,
            summary: None,
        });
        Ok(())
    }
}

fn server_call_from_value(value: &Value) -> Result<ServerCall, &'static str> {
    let node = value["node"]
        .as_str()
        .ok_or("remote-call-node-invalid")?
        .to_owned();
    let request_id = value["request_id"]
        .as_u64()
        .filter(|id| *id > 0 && *id < (1u64 << 63))
        .ok_or("remote-call-id-invalid")?;
    let arguments = value["arguments"]
        .as_array()
        .cloned()
        .ok_or("remote-call-arguments-invalid")?;
    Ok(ServerCall {
        node,
        request_id,
        arguments,
    })
}

fn remote_result_to_value(result: RemoteResult) -> Value {
    let mut value = json!({"node":result.node,"request_id":result.request_id,"ok":result.ok});
    if result.ok {
        value["values"] = json!(result.values.unwrap_or_default());
    } else {
        value["error"] = json!(result
            .error
            .unwrap_or_else(|| "RemoteFunction failed".into()));
    }
    value
}

fn class_is_a(
    view: &rove_client_core::world::WorldView,
    node: &str,
    target: &str,
    parents: &HashMap<String, String>,
) -> bool {
    let mut class = view.class_name(node);
    for _ in 0..64 {
        let Some(current) = class else {
            return false;
        };
        if current == target {
            return true;
        }
        class = parents.get(current).map(String::as_str);
    }
    false
}

fn touch_request(
    value: &Value,
    view: &rove_client_core::world::WorldView,
    scope: u64,
    local_owner: Option<u64>,
    parents: &HashMap<String, String>,
) -> Result<((u32, u32), (u32, u32), bool), &'static str> {
    let object = value
        .as_object()
        .filter(|object| object.len() == 3)
        .ok_or("touch-request-invalid")?;
    let first = object["first"].as_str().ok_or("touch-first-invalid")?;
    let second = object["second"].as_str().ok_or("touch-second-invalid")?;
    let began = object["began"].as_bool().ok_or("touch-state-invalid")?;
    if first == second
        || !class_is_a(view, first, "BasePart", parents)
        || !class_is_a(view, second, "BasePart", parents)
    {
        return Err("touch-requires-distinct-base-parts");
    }
    // NetworkOwnerV3 is the session-local network id the server gave this
    // client (the own character root carries it), not the Guid scope; accept
    // either, so firetouchinterest works on the own character.
    let owned = [first, second].into_iter().any(|id| {
        let owner = view
            .get_property(id, "NetworkOwnerV3")
            .and_then(|value| value.as_f64());
        owner == Some(scope as f64) || local_owner.is_some_and(|o| owner == Some(o as f64))
    });
    if !owned {
        return Err("touch-requires-received-ownership");
    }
    Ok((
        parse_instance_guid(first)?,
        parse_instance_guid(second)?,
        began,
    ))
}

fn reflected_signal_from_value(value: &Value) -> Result<ReflectedSignal, &'static str> {
    let node = value["node"]
        .as_str()
        .ok_or("remote-signal-node-invalid")?
        .to_owned();
    let name = value["event"]
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or("remote-signal-name-invalid")?
        .to_owned();
    let argument_types = value["argument_types"]
        .as_array()
        .ok_or("remote-signal-types-invalid")?
        .iter()
        .map(|kind| {
            kind.as_u64()
                .and_then(|kind| u8::try_from(kind).ok())
                .ok_or("remote-signal-type-invalid")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let arguments = value["arguments"]
        .as_array()
        .cloned()
        .ok_or("remote-signal-arguments-invalid")?;
    if argument_types.len() != arguments.len() {
        return Err("remote-signature-length-mismatch");
    }
    Ok(ReflectedSignal {
        node,
        name,
        argument_types,
        arguments,
    })
}

/// What the network inspector and controls count a reflected client event
/// as: Animator track updates are animation, chat services' signals are
/// chat, the rest (tools, purchases, GUI input) is never blocked.
fn reflected_signal_category(
    view: &rove_client_core::world::WorldView,
    node: &str,
    event: &str,
) -> crate::net_inspector::Category {
    use crate::net_inspector::Category;
    match view.class_name(node) {
        _ if event == "OnCombinedUpdate" => Category::Animation,
        Some("Animator") => Category::Animation,
        Some("Chat" | "TextChatService" | "TextChannel" | "TextSource" | "TextChatCommand") => Category::Chat,
        _ => Category::Other,
    }
}

/// The legacy chat's send remote (DefaultChatSystemChatEvents.SayMessageRequest).
fn is_chat_remote(path: &str) -> bool {
    path.ends_with(".SayMessageRequest")
}

fn server_event_from_value(
    value: &Value,
    view: &rove_client_core::world::WorldView,
) -> Result<ServerEvent, &'static str> {
    let node = value["node"]
        .as_str()
        .ok_or("remote-event-node-invalid")?
        .to_owned();
    let unreliable = match view.class_name(&node) {
        Some("RemoteEvent") => false,
        Some("UnreliableRemoteEvent") => true,
        _ => return Err("remote-event-class-invalid"),
    };
    let arguments = value["arguments"]
        .as_array()
        .cloned()
        .ok_or("remote-event-arguments-invalid")?;
    Ok(ServerEvent {
        node,
        arguments,
        unreliable,
    })
}

fn client_reply_from_value(value: &Value) -> Result<ClientReply, &'static str> {
    let node = value["node"]
        .as_str()
        .ok_or("remote-reply-node-invalid")?
        .to_owned();
    let request_id = value["request_id"]
        .as_i64()
        .and_then(|id| i32::try_from(id).ok())
        .ok_or("remote-reply-id-invalid")?;
    let ok = value["ok"].as_bool().ok_or("remote-reply-status-invalid")?;
    let values = value["values"].as_array().cloned().unwrap_or_default();
    let error = value["error"].as_str().map(str::to_owned);
    if ok && value["values"].as_array().is_none() {
        return Err("remote-reply-values-invalid");
    }
    Ok(ClientReply {
        node,
        request_id,
        ok,
        values,
        error,
    })
}

#[derive(Debug, Default)]
struct SpawnEvidence {
    player_spawned: bool,
    spawn_region_received: bool,
    /// A character model for this player exists, even if it is not yet parented
    /// or fully described (streaming servers create it before the ack).
    character_resolved: bool,
    player_id: Option<String>,
    pause_property_id: Option<u16>,
}

fn is_descendant_of_view(
    view: &rove_client_core::world::WorldView,
    node_id: &str,
    ancestor_id: &str,
) -> bool {
    let mut current = view.parent(node_id);
    for _ in 0..64 {
        let Some(parent) = current else {
            return false;
        };
        if parent == ancestor_id {
            return true;
        }
        current = view.parent(parent);
    }
    false
}

fn is_character_basepart(
    view: &rove_client_core::world::WorldView,
    node_id: &str,
    parents: Option<&HashMap<String, String>>,
) -> bool {
    if let Some(parents) = parents.filter(|p| !p.is_empty()) {
        return view.class_name(node_id) != Some("Terrain")
            && class_is_a(view, node_id, "BasePart", parents);
    }
    matches!(
        view.class_name(node_id),
        Some(
            "Part"
                | "MeshPart"
                | "WedgePart"
                | "CornerWedgePart"
                | "TrussPart"
                | "SpawnLocation"
                | "UnionOperation"
                | "PartOperation"
                | "Seat"
                | "VehicleSeat"
                | "SkateboardPlatform"
        )
    )
}

/// Resolve a character's physical root part via:
/// `Humanoid.RootPart` -> `Character.PrimaryPart` -> child `"HumanoidRootPart"` -> child `"Torso"` (or `"UpperTorso"`).
fn locate_character_root(
    view: &rove_client_core::world::WorldView,
    character_id: &str,
    cached_children: Option<&[String]>,
    parents: Option<&HashMap<String, String>>,
) -> Option<String> {
    let valid_part = |candidate: &str| {
        view.parent(candidate) == Some(character_id)
            && is_character_basepart(view, candidate, parents)
    };
    let mut humanoid_id: Option<String> = None;
    let mut child_hrp: Option<String> = None;
    let mut child_torso: Option<String> = None;
    let mut child_upper_torso: Option<String> = None;

    let mut inspect_child = |id: &str| {
        if humanoid_id.is_none() && view.class_name(id) == Some("Humanoid") {
            humanoid_id = Some(id.to_owned());
        } else if is_character_basepart(view, id, parents) {
            if child_hrp.is_none()
                && crate::physics_properties::name_is(view, id, "HumanoidRootPart")
            {
                child_hrp = Some(id.to_owned());
            } else if child_torso.is_none() && crate::physics_properties::name_is(view, id, "Torso")
            {
                child_torso = Some(id.to_owned());
            } else if child_upper_torso.is_none()
                && crate::physics_properties::name_is(view, id, "UpperTorso")
            {
                child_upper_torso = Some(id.to_owned());
            }
        }
    };

    if let Some(children) = cached_children {
        for id in children {
            inspect_child(id);
        }
    } else {
        for node in view.child_nodes(character_id) {
            inspect_child(node.id());
        }
    }

    if let Some(hum) = humanoid_id.as_deref() {
        if let Some(root) = view
            .get_property(hum, "RootPart")
            .and_then(|v| v["$ref"].as_str().map(str::to_owned))
            .filter(|id| valid_part(id))
        {
            return Some(root);
        }
    }
    // The HumanoidRootPart before Model.PrimaryPart, as in `live_physics`: a
    // PrimaryPart set to another part (the Head, in weird strict dad's lobby)
    // is not the part the server hands this client.
    if child_hrp.is_some() {
        return child_hrp;
    }
    if let Some(primary) = view
        .get_property(character_id, "PrimaryPart")
        .and_then(|v| v["$ref"].as_str().map(str::to_owned))
        .filter(|id| valid_part(id))
    {
        return Some(primary);
    }
    child_torso.or(child_upper_torso)
}

/// Resolve the local player's character, falling back to a Workspace model
/// whose name matches the player when the reference has not arrived yet.
/// This client's session-local network id: the owner the server gave its own
/// character root, unless that is the server itself (Terrain's owner).
/// The session's own Player among the known player ids (by UserId).
fn local_player_id<'a>(
    world: &rove_client_core::world::WorldView,
    player_ids: impl IntoIterator<Item = &'a String>,
    user_id: u64,
    announced: Option<&rove_client_core::rpc::AnnouncedPlayers>,
) -> Result<Option<String>, &'static str> {
    let mut matches = player_ids.into_iter().filter(|id| {
        world.class_name(id) == Some("Player")
            && world.get_property(id, "UserId").and_then(|v| v.as_f64()) == Some(user_id as f64)
    });
    let result = matches.next().cloned();
    if matches.next().is_some() {
        return Err("ambiguous-session-player");
    }
    // UserId and Parent can arrive in separate receipts. Keep the
    // candidate indexed but defer VM readiness and RPC initialization
    // until it belongs to Players. Check ambiguity before filtering;
    // an already-bound RPC session still validates every receipt.
    Ok(result.filter(|id| {
        world.parent(id).is_some_and(|parent| {
            rove_client_core::rpc::AnnouncedPlayers::accepts_parent(announced, world, parent)
        })
    }))
}

fn local_network_owner(
    view: &rove_client_core::world::WorldView,
    player: &str,
    children: &mut crate::character_children::CharacterChildren,
    parents: &HashMap<String, String>,
    server_owner: &mut Option<u64>,
) -> Option<u64> {
    let character = locate_character(view, player)?;
    let kids = children.get(view, &character);
    let root = locate_character_root(view, &character, kids, Some(parents))?;
    let owner = network_owner_id(view, &root)?;
    if server_owner.is_none() {
        let workspace = view.parent(&character)?;
        *server_owner = view
            .child_nodes(workspace)
            .into_iter()
            .find(|node| node.class_name() == "Terrain")
            .and_then(|terrain| network_owner_id(view, terrain.id()));
    }
    (server_owner.is_some() && Some(owner) != *server_owner).then_some(owner)
}

fn network_owner_id(view: &rove_client_core::world::WorldView, id: &str) -> Option<u64> {
    view.read_only_node(id)?
        .property_f64("NetworkOwnerV3")
        .filter(|v| v.is_finite() && *v >= 0.0 && v.fract() == 0.0 && *v <= u32::MAX as f64)
        .map(|v| v as u64)
}

fn locate_character(view: &rove_client_core::world::WorldView, player_id: &str) -> Option<String> {
    if let Some(id) = view
        .get_property(player_id, "Character")
        .and_then(|value| value["$ref"].as_str().map(str::to_owned))
    {
        return Some(id);
    }
    let name = view
        .get_property(player_id, "Name")
        .and_then(|value| value.as_str().map(str::to_owned))?;
    // A character is a Model named after the player directly under Workspace: look
    // only at Workspace's children through the child index. This ran every physics
    // tick and every batch until the character arrived, and a world scan per call was
    // most of the receive thread's time while joining a big game.
    let is_character = |node: &rove_client_core::world::ReadOnlyNode| {
        node.class_name() == "Model"
            && matches!(node.name(), rove_client_core::world::ReadOnlyField::Value(n) if n == name)
    };
    // The DataModel is the parent of the player's Players service.
    if let Some(game) = view
        .parent(player_id)
        .and_then(|players| view.parent(players))
    {
        let mut workspaces = 0;
        let mut matches = Vec::new();
        for child in view.child_nodes(game) {
            if child.class_name() == "Workspace" {
                workspaces += 1;
                matches.extend(
                    view.child_nodes(child.id())
                        .into_iter()
                        .filter(|node| is_character(node))
                        .map(|node| node.id().to_owned()),
                );
            }
        }
        // Children come in world order, so the first match is the one a scan finds.
        if workspaces == 1 {
            return matches.into_iter().next();
        }
    }
    // An unusual tree: the first in world order, by a scan.
    let mut found = None;
    view.for_each_node(|node| {
        if found.is_none()
            && node.class_name() == "Model"
            && matches!(node.name(), rove_client_core::world::ReadOnlyField::Value(n) if n == name)
            && matches!(
                node.parent(),
                rove_client_core::world::ReadOnlyField::Value(parent)
                    if view.class_name(parent) == Some("Workspace")
            )
        {
            found = Some(node.id().to_owned());
        }
    });
    found
}

/// What the session keeps of the streamed regions it received: every
/// distinct cell, the largest radius announced around each center, and the
/// newest cell (for the streaming focus). It used to keep each region record
/// as JSON, duplicates included, which grew with every streaming packet and
/// ended the session at 100,000 records.
#[derive(Debug, Default)]
struct ReceivedRegions {
    cells: std::collections::HashSet<[i64; 3]>,
    radii: HashMap<[i64; 3], i64>,
    last: Option<[f64; 3]>,
}

impl ReceivedRegions {
    fn observe(&mut self, region: &Value) {
        let Some(values) = region["coordinate"].as_array() else {
            return;
        };
        self.last = (values.len() == 3)
            .then(|| [0, 1, 2].map(|axis| values[axis].as_f64().unwrap_or(0.0)));
        if values.len() != 3 {
            return;
        }
        let Some(cell) = (|| Some([values[0].as_i64()?, values[1].as_i64()?, values[2].as_i64()?]))()
        else {
            return;
        };
        self.cells.insert(cell);
        // Only a radius of at least one can cover a cell.
        if let Some(radius) = region["radius"].as_i64().filter(|radius| *radius >= 1) {
            let kept = self.radii.entry(cell).or_insert(radius);
            *kept = (*kept).max(radius);
        }
    }

    #[cfg(test)]
    fn from_records(records: &[Value]) -> Self {
        let mut regions = Self::default();
        for record in records {
            regions.observe(record);
        }
        regions
    }

    fn len(&self) -> usize {
        self.cells.len() + self.radii.len()
    }

    fn last_coordinate(&self) -> Option<[f64; 3]> {
        self.last
    }

    /// The position's cell was received and lies inside an announced radius.
    fn contains(&self, position: [f64; 3]) -> bool {
        let coordinate = position.map(|value| (value / 64.0).floor() as i64);
        self.cells.contains(&coordinate)
            && self.radii.iter().any(|(center, radius)| {
                (0..3)
                    .map(|axis| (center[axis] - coordinate[axis]).abs())
                    .max()
                    .unwrap_or(i64::MAX)
                    < *radius
            })
    }
}

fn evaluate_spawn_evidence(
    schema: &rove_client_core::schema::Schema,
    view: &rove_client_core::world::WorldView,
    player_id: String,
    regions: &ReceivedRegions,
) -> SpawnEvidence {
    let pause_property_id = schema
        .classes
        .iter()
        .find(|class| class.name == "Player")
        .and_then(|class| {
            schema.properties.iter().find(|property| {
                property.name == "GameplayPaused" && class.properties.contains(&property.id)
            })
        })
        .and_then(|property| u16::try_from(property.id).ok());
    let mut evidence = SpawnEvidence {
        player_id: Some(player_id.clone()),
        pause_property_id,
        ..SpawnEvidence::default()
    };
    if view.class_name(&player_id) != Some("Player") {
        trace_gate(&format!("player-class={:?}", view.class_name(&player_id)));
        return evidence;
    }
    let character_id = match locate_character(view, &player_id) {
        Some(id) => {
            evidence.character_resolved = true;
            id
        }
        // `locate_character` already ran this search (the same Model-under-Workspace
        // match) and found nothing.
        None => {
            trace_gate("no-character-property");
            return evidence;
        }
    };

    if view.class_name(&character_id) != Some("Model") {
        trace_gate(&format!("char-class={:?}", view.class_name(&character_id)));
        return evidence;
    }
    let parent_class = view
        .parent(&character_id)
        .and_then(|parent| view.class_name(parent));
    if parent_class != Some("Workspace") {
        trace_gate(&format!("char-parent={parent_class:?}"));
        return evidence;
    }
    // The character's children from the child index, in world order (this runs on every
    // batch once the character exists; it was a scan of every record).
    let kids: Vec<String> = view
        .child_nodes(&character_id)
        .into_iter()
        .map(|node| node.id().to_owned())
        .collect();
    // The last Humanoid child in world order, as the scan picked.
    let humanoid = kids
        .iter()
        .rev()
        .find(|id| view.class_name(id) == Some("Humanoid"))
        .cloned();
    let Some(humanoid_id) = humanoid else {
        trace_gate("no-humanoid");
        return evidence;
    };
    if view
        .get_property(&humanoid_id, "Health")
        .is_some_and(|health| {
            !health
                .as_f64()
                .is_some_and(|value| value.is_finite() && value > 0.0)
        })
    {
        return evidence;
    }
    let Some(root_id) = locate_character_root(view, &character_id, Some(&kids), None) else {
        trace_gate("no-primary-part");
        return evidence;
    };
    let Some(position) = root_position(view, &root_id) else {
        trace_gate("no-root-position");
        return evidence;
    };
    evidence.spawn_region_received = regions.contains(position);
    evidence.player_spawned = true;
    evidence
}

fn trace_gate(message: &str) {
    if std::env::var_os("ROVE_SPAWN_TRACE").is_some() {
        eprintln!("SPAWN-GATE {message}");
    }
}

fn root_position(view: &rove_client_core::world::WorldView, root: &str) -> Option<[f64; 3]> {
    for key in ["ReplicationPV", "CFrame"] {
        let Some(value) = view.get_property(root, key) else {
            continue;
        };
        let Some(position) = value
            .get("$cframe")
            .and_then(|frame| frame.get("position"))
            .or_else(|| value.get("position"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        if position.len() != 3 {
            return None;
        }
        let mut out = [0.0; 3];
        for (destination, value) in out.iter_mut().zip(position) {
            *destination = value.as_f64().filter(|number| number.is_finite())?;
        }
        return Some(out);
    }
    None
}

fn parse_instance_guid(id: &str) -> Result<(u32, u32), &'static str> {
    let (scope, index) = id.split_once(':').ok_or("spawn-player-guid-invalid")?;
    let scope = scope
        .parse::<u32>()
        .map_err(|_| "spawn-player-guid-invalid")?;
    let index = index
        .parse::<u32>()
        .map_err(|_| "spawn-player-guid-invalid")?;
    if scope == 0 {
        return Err("spawn-player-guid-invalid");
    }
    Ok((scope, index))
}

fn emit_rpc_outbound(
    world: &mut ReceivedWorld,
    outgoing: &mpsc::UnboundedSender<Effect>,
    reply_budget: &Arc<Semaphore>,
) -> Result<(), &'static str> {
    if let Some(requests) = world.engine.as_ref().map(LiveRuntime::stream_requests).filter(|q| q.active()) {
        if let Some(payload) = requests.service(
            Instant::now(), world.streaming.has_regions(), world.streaming.memory_low(),
            |position| world.region_records.contains(position),
        ) {
            outgoing.send(Effect::Focus { payload }).map_err(|_| "session-stopped-before-send")?;
        }
    }
    if world.ready_rpc_outbound.is_empty() {
        return Ok(());
    }
    let permit = reply_budget
        .clone()
        .try_acquire_owned()
        .map_err(|_| "reply-queue-limit")?;
    outgoing
        .send(Effect::RpcOutbound {
            callback_outcomes: (
                world.remote_client_callback_successes,
                world.remote_client_callback_errors,
                world.last_client_callback_error.clone(),
            ),
            pending_report: world
                .rpc
                .as_ref()
                .map(RpcSession::pending_report)
                .unwrap_or(Value::Null),
            payloads: std::mem::take(&mut world.ready_rpc_outbound),
            _budget: permit,
        })
        .map_err(|_| "session-stopped-before-send")
}

/// When the next physics tick is due after one that took `spent` and ended at
/// `now`: on cadence (`due`) normally; while messages wait, no sooner than
/// `spent` from now, so a slow tick leaves them at least half the thread.
fn physics_next_due(due: Instant, now: Instant, spent: Duration, messages_waiting: bool) -> Instant {
    if messages_waiting { due.max(now + spent) } else { due }
}

#[cfg(test)]
mod physics_due_tests {
    use super::*;
    #[test]
    fn a_slow_physics_tick_leaves_waiting_messages_as_long_again() {
        let now = Instant::now();
        let interval = Duration::from_micros(16_667);
        // On cadence (a 1 ms tick): unchanged, messages or not.
        let due = now + interval;
        assert_eq!(physics_next_due(due, now, Duration::from_millis(1), true), due);
        // A 40 ms tick on a starved machine left the next one already due.
        let late = now - Duration::from_millis(20);
        assert_eq!(physics_next_due(late, now, Duration::from_millis(40), true), now + Duration::from_millis(40));
        // Nothing waiting: the next tick runs at once.
        assert_eq!(physics_next_due(late, now, Duration::from_millis(40), false), late);
    }
}

fn emit_property_acks(
    world: &mut ReceivedWorld,
    outgoing: &mpsc::UnboundedSender<Effect>,
    reply_budget: &Arc<Semaphore>,
) -> Result<(), &'static str> {
    let Some(prepared) = world.prepare_property_acks()? else {
        return Ok(());
    };
    let permit = reply_budget
        .clone()
        .try_acquire_owned()
        .map_err(|_| "reply-queue-limit")?;
    outgoing
        .send(Effect::PropertyAck {
            prepared,
            _budget: permit,
        })
        .map_err(|_| "session-stopped-before-send")
}

fn worker(
    mut auth: ProgramAuth,
    user_id: u64,
    mut incoming: mpsc::Receiver<Incoming>,
    outgoing: mpsc::UnboundedSender<Effect>,
    stop: Arc<AtomicBool>,
    engine: Option<LiveRuntime>,
    property_acks: PropertyAcknowledgments,
    physics_enabled: bool,
    physics_output: Arc<Mutex<PhysicsOutput>>,
    replication_step: Arc<AtomicU64>,
) -> Value {
    // Avoid a cycle where the network waits for the input queue while this
    // worker waits for that same network to drain replies. Permits bound the
    // nonblocking output queue; saturation fails explicitly.
    let reply_budget = Arc::new(Semaphore::new(128));
    // This blocking task's runtime (its owner thread drives the timers); none
    // when the worker is driven directly, which then polls every millisecond.
    let receive_handle = tokio::runtime::Handle::try_current().ok();
    // The live receiver tolerates partially-decodable ISR packets.
    std::env::set_var("ROVE_LENIENT_ISR", "1");
    let mut world = match ReceivedWorld::with_property_acks(user_id, property_acks, replication_step) {
        Ok(mut world) => {
            world.skip_decode_errors = true;
            world
        }
        Err(error) => {
            let _ = outgoing.send(Effect::Failed(error));
            return json!({"ok":false,"error":error});
        }
    };
    world.milestones.mark("worker_started");
    let mut loading = engine.as_ref().and_then(LiveRuntime::loading_control);
    let mut next_progress = Instant::now();
    world.engine = engine;
    world.physics_enabled = physics_enabled;
    let mut next_physics = Instant::now();
    let physics_interval = Duration::from_secs_f64(1.0 / physics_hz());
    let mut program_requests = 0u64;
    let mut discarded = 0u64;
    let mut failure = None;
    // A received message that would wait on a busy VM mailbox. It is held (in
    // order) while the loop keeps producing character frames, instead of blocking
    // the physics cadence for as long as the VM takes to drain.
    let mut held: Option<Incoming> = None;
    loop {
        // A busy receiver may never reach the idle branch. Once the VM
        // exits, don't let later packet errors hide its failure. Only
        // inspect the existing backlog; new traffic cannot extend shutdown.
        if !stop.load(Ordering::Acquire) && world.engine.as_ref().is_some_and(LiveRuntime::owner_stopped) {
            let error = "engine-update-owner-stopped";
            failure = Some(error);
            let _ = outgoing.send(Effect::Failed(error));
            let queued = incoming.len();
            for message in held.take().into_iter().chain((0..queued).map_while(|_| incoming.try_recv().ok())) {
                discarded += 1;
                if world.disconnect_notification.is_none() {
                    if let Some(payload) = disconnect_frame(&message) {
                        world.observe_disconnect_packet(payload);
                    }
                }
            }
            break;
        }
        // Sample independently of successful commits: a rejected first
        // world packet must be visible even when no VM delta can be sent.
        if let Some(control) = &loading {
            if control.ready() {
                loading = None;
            } else if Instant::now() >= next_progress {
                world.publish_load_progress(control);
                next_progress = Instant::now() + Duration::from_millis(500);
            }
        }
        if physics_enabled && !stop.load(Ordering::Acquire) && Instant::now() >= next_physics {
            let physics_started = Instant::now();
            // A fixed cadence (not "now + interval"), so the rate holds despite the idle
            // sleep's granularity; after a stall it restarts from now instead of bursting.
            next_physics += physics_interval;
            if next_physics + physics_interval * 3 < Instant::now() {
                next_physics = Instant::now() + physics_interval;
            }
            // Server authority: the prediction runs at the step this tick's
            // input frame will be stamped for, with the steps the send loop
            // gave earlier frames.
            let lead = match physics_output.lock() {
                Ok(mut output) => {
                    for (tick, step) in std::mem::take(&mut output.input_stamps) {
                        world.prediction.input_stamped(tick, step);
                    }
                    output.input_lead
                }
                Err(_) => 0,
            };
            world.prediction.input_target =
                world
                    .input_clock
                    .snapshot()
                    .filter(|_| lead > 0)
                    .map(|clock| {
                        (
                            (clock.estimate(Instant::now()) & !3).wrapping_add(lead),
                            world.input_packets_built + 1,
                        )
                    });
            let stage = Instant::now();
            let frame = if world.physics_error.is_none() {
                match world.advance_prediction() {
                    // A tick that moved the character to a script's CFrame is sent even
                    // though the pivot reset the step clock (no fixed step this tick).
                    // In server-authority places the server simulates the
                    // character from the input frames: nothing is sent.
                    Ok(frame) => frame
                        .filter(|frame| frame.fixed_steps > 0 || frame.pivoted)
                        .filter(|_| !world.prediction.server_authority()),
                    Err(warning) => {
                        world.last_physics_warning = Some(warning);
                        world.physics_warnings = world.physics_warnings.saturating_add(1);
                        world.prediction = LocalPrediction::default();
                        None
                    }
                }
            } else {
                None
            };
            world
                .stage_timings
                .entry("prediction")
                .or_default()
                .observe(stage);
            // Python updates the estimator on every available local physics tick,
            // even when there are no authored records to send. An ACK must not
            // wait until the next scripted teleport to update the offset.
            if world.owned_part_clock.last_ms.is_some() {
                let isr_pkt_step = world.core.instance_state_report()["last_packet_timestamp"]
                    .as_u64()
                    .map(|s| s as u32);
                let remote_step = match (isr_pkt_step, world.last_isr_timestamp_step) {
                    (Some(a), Some(b)) => Some(if (b.wrapping_sub(a) as i32) > 0 { b } else { a }),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let result = (|| {
                    let permit = reply_budget
                        .clone()
                        .try_acquire_owned()
                        .map_err(|_| "owned-physics-output-queue-full")?;
                    outgoing
                        .send(Effect::OwnedParts {
                            records: world
                                .ready_owned_parts
                                .drain(..)
                                .map(|(_, record, _)| record)
                                .collect(),
                            step: world.owned_part_clock.step,
                            remote_step,
                            contacts: std::mem::take(&mut world.ready_physics_contacts),
                            prepared_at: Instant::now(),
                            adaptive: !world.core.instance_state_legacy_pv_sendable(),
                            _budget: permit,
                        })
                        .map_err(|_| "session-stopped-before-physics-send")
                })();
                if let Err(error) = result {
                    failure = Some(error);
                    let _ = outgoing.send(Effect::Failed(error));
                    break;
                }
            }
            if let Ok(mut output) = physics_output.lock() {
                if let Some(mut frame) = frame {
                    // A one-step Humanoid state not yet sent stays on the newer frame.
                    if frame.passed_state.is_none() {
                        frame.passed_state = output
                            .latest
                            .as_ref()
                            .and_then(|(old, _)| old.passed_state)
                            .filter(|state| *state != frame.humanoid_state);
                    }
                    output.coalesced += u64::from(output.latest.is_some());
                    output.produced += 1;
                    output.latest = Some((frame, Instant::now()));
                } else {
                    output.latest = None;
                }
                if output.contacts.len() < 1024 {
                    output.contacts.append(&mut world.ready_character_contacts);
                } else {
                    world.character_contacts_dropped += world.ready_character_contacts.len() as u64;
                    world.ready_character_contacts.clear();
                }
            } else {
                world.physics_error = Some("physics-output-unavailable");
            }
            // InputAction frames exist only in server-authority places
            // (Workspace.AuthorityMode = Server): there the server simulates the
            // character from input and the client sends no physics. In a
            // client-authority place (e.g. Crossroads) the client owns its
            // physics (OwnedParts, which is itself gated to !server_authority)
            // and must send NO input — an unexpected input datagram makes the
            // server reject the reliable channel and reset it
            // (DisconnectReceivePacketStreamError, reason 261), dropping the join
            // within ~0.5 s. This path fires only with both a script VM (builds
            // input actions) and physics (runs this tick), which is why input
            // alone or physics alone never tripped it. Also require streaming-ready
            // so input starts only once the player is in control of the character.
            if world.streaming_ready_sent && world.prediction.server_authority() {
                if let Some((actions, camera, clock)) = world.next_input() {
                    let tick = world.input_packets_built;
                    let _ = outgoing.send(Effect::Input {
                        actions,
                        camera,
                        clock,
                        tick,
                    });
                }
            }
            let spent = physics_started.elapsed();
            crate::receive_lag::note_worker_physics(spent);
            // A tick that ran past the next one's due time (a starved machine:
            // collider rebuilds and contacts take tens of ms of wall time) gives
            // received messages at least as long again before the next tick.
            // Otherwise a tick was always due and the loop turned one message
            // into an update per tick, so the VM waited on this thread and the
            // client fell seconds behind the server. Ticks that keep their
            // cadence are unaffected; the prediction steps by elapsed time.
            next_physics = physics_next_due(next_physics, Instant::now(), spent, held.is_some() || !incoming.is_empty());
        }
        let next = match held.take() {
            Some(message) => Ok(message),
            None => incoming.try_recv(),
        };
        let age = next.as_ref().ok().and_then(|message| crate::receive_lag::note_worker_word(message.received_clock_word));
        if let Some(engine) = world.engine.as_ref() {
            // A drain on the VM may wait a moment for this message's update,
            // and the rest of its budget when the message is already late.
            engine.note_receive_age(age.unwrap_or(0));
            engine.note_receive_backlog(next.is_ok());
        }
        let message = match next {
            Ok(message) => message,
            Err(mpsc::error::TryRecvError::Empty) => {
                let result = if stop.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    world
                        .flush_rpc_outbound()
                        .and_then(|_| emit_rpc_outbound(&mut world, &outgoing, &reply_budget))
                        .and_then(|_| emit_property_acks(&mut world, &outgoing, &reply_budget))
                };
                if let Err(error) = result {
                    failure = Some(error);
                    let _ = outgoing.send(Effect::Failed(error));
                    break;
                }
                // Sleep until a message arrives, the next physics tick is due, or
                // (for script RPCs queued meanwhile) a few milliseconds pass,
                // instead of waking every millisecond to look.
                let mut wait = IDLE_RECEIVE_WAIT;
                if physics_enabled {
                    wait = wait.min(next_physics.saturating_duration_since(Instant::now()));
                }
                match receive_handle.as_ref().filter(|_| !wait.is_zero()) {
                    Some(handle) => {
                        match handle.block_on(tokio::time::timeout(wait, incoming.recv())) {
                            Ok(Some(message)) => held = Some(message),
                            Ok(None) => break,
                            Err(_) => {}
                        }
                    }
                    None if wait.is_zero() => {}
                    None => std::thread::sleep(Duration::from_millis(1)),
                }
                continue;
            }
            Err(mpsc::error::TryRecvError::Disconnected) => break,
        };
        if stop.load(Ordering::Acquire) {
            discarded += 1;
            // Still keep why the server ended the session.
            if world.disconnect_notification.is_none() {
                if let Some(payload) = disconnect_frame(&message) {
                    world.observe_disconnect_packet(payload);
                }
            }
            continue;
        }
        if physics_enabled
            && world
                .engine
                .as_ref()
                .is_some_and(|engine| engine.update_would_wait())
        {
            if let Err(error) = emit_property_acks(&mut world, &outgoing, &reply_budget) {
                failure = Some(error);
                let _ = outgoing.send(Effect::Failed(error));
                break;
            }
            held = Some(message);
            let held_started = Instant::now();
            std::thread::sleep(Duration::from_millis(1));
            crate::receive_lag::note_worker_held(held_started.elapsed());
            continue;
        }
        let message_started = Instant::now();
        let result = (|| -> Result<(), &'static str> {
            let payload = &message.payload;
            let kind = payload.first().copied().ok_or("empty-game-packet")?;
            let mut program = false;
            world.net_note = None;
            let replies = match (message.application, message.channel, kind) {
                (4, 1, 155) => {
                    program_requests += 1;
                    program = true;
                    vec![auth
                        .handle(payload)
                        .map_err(|_| "signed-program-rejected")?]
                }
                _ => world.route_packet(message.application, message.channel, payload)?,
            };
            {
                let id = crate::net_inspector::payload_id(payload);
                let note = world.net_note.take();
                let category = note.as_ref().map_or_else(|| inbound_category(message.application, id), |n| n.category);
                let action = note.as_ref().and_then(|n| n.action);
                crate::net_inspector::packet(crate::net_inspector::Dir::In, id, category, payload.len(), action, || {
                    note.and_then(|n| n.text)
                        .unwrap_or_else(|| (inbound_summary(message.application, message.channel, id), Vec::new()))
                });
            }
            if !world.validated_pings.is_empty() {
                let permit = reply_budget
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "reply-queue-limit")?;
                outgoing
                    .send(Effect::Pings {
                        items: std::mem::take(&mut world.validated_pings),
                        received_clock_word: message.received_clock_word,
                        _budget: permit,
                    })
                    .map_err(|_| "session-stopped-before-send")?;
            }
            for payload in replies {
                let permit = reply_budget
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "reply-queue-limit")?;
                outgoing
                    .send(Effect::Reply {
                        payload,
                        program,
                        _budget: permit,
                    })
                    .map_err(|_| "session-stopped-before-send")?;
            }
            emit_property_acks(&mut world, &outgoing, &reply_budget)?;
            if let Some(payload) = world.ready_streaming_resume.take() {
                let permit = reply_budget
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "reply-queue-limit")?;
                outgoing
                    .send(Effect::StreamingReady {
                        payload,
                        _budget: permit,
                    })
                    .map_err(|_| "session-stopped-before-send")?;
            }
            if let Some(payload) = world.pending_character_request.take() {
                outgoing
                    .send(Effect::Focus { payload })
                    .map_err(|_| "session-stopped-before-send")?;
            }
            if let Some(payload) = world.pending_capacity.take() {
                outgoing
                    .send(Effect::Focus { payload })
                    .map_err(|_| "session-stopped-before-send")?;
            }
            if std::env::var_os("ROVE_SEND_FOCUS").is_some() {
                if let Some(payload) = world.pending_focus.take() {
                    outgoing
                        .send(Effect::Focus { payload })
                        .map_err(|_| "session-stopped-before-send")?;
                }
            }
            emit_rpc_outbound(&mut world, &outgoing, &reply_budget)?;
            Ok(())
        })();
        crate::receive_lag::note_worker_message(message_started.elapsed());
        if let Err(error) = result {
            failure = Some(error);
            let _ = outgoing.send(Effect::Failed(error));
            break;
        }
    }
    let mut report = world.summary();
    let engine = world.finish_engine();
    report["ok"] = json!(failure.is_none() && engine.as_ref().is_none_or(|r| r["ok"] == true));
    report["engine_vm_connected"] =
        json!(engine.as_ref().is_some_and(|r| r["initialized"] == true));
    report["authored_scripts_submitted"] = json!(u64::from(
        engine
            .as_ref()
            .is_some_and(|r| r["source_submitted"] == true)
    ));
    report["engine_runtime"] = json!(engine);
    report["error"] = json!(failure);
    report["client_environment_challenges_received"] = json!(program_requests);
    report["client_environment_auth"] = auth.summary();
    // The version the User-Agent claimed, the build Rove supports and, when
    // Roblox's live version differs from it, the same warning the app shows.
    let version = crate::client_version::current_version();
    report["client_version"] = crate::supported_version::client_version_report(
        &version,
        &crate::client_version::user_agent(),
        crate::client_version::fetched_version().as_deref(),
    );
    report["asset_encryption"] = serde_json::json!({
        "key_seeded": crate::asset_crypto::has_any_key(),
        "registered_assets": crate::asset_crypto::encrypted_assets().len(),
        "decrypt_failures": crate::asset_crypto::failures().len(),
    });
    report["packets_discarded_after_stop"] = json!(discarded);
    report
}

/// What the network inspector shows for one received packet: its category
/// (always) and, while the log is on, its summary and item lines.
struct NetNote {
    category: crate::net_inspector::Category,
    action: Option<crate::net_inspector::Action>,
    text: Option<(String, Vec<String>)>,
}

impl NetNote {
    fn new(category: crate::net_inspector::Category, describe: impl FnOnce() -> (String, Vec<String>)) -> Self {
        Self { category, action: None, text: crate::net_inspector::log_on().then(describe) }
    }
}

/// The category a received message has when nothing more is known.
fn inbound_category(application: u8, id: u8) -> crate::net_inspector::Category {
    use crate::net_inspector::Category;
    if application != 4 {
        return Category::Connection;
    }
    match id {
        129 | 130 | 131 | 141 | 147 | 151 | 165 | 181 => Category::Replication,
        133 | 161 | 231 => Category::Physics,
        134 | 189 => Category::Touches,
        135..=140 => Category::Chat,
        14..=16 | 21 | 22 | 27 | 132 | 142..=146 | 152 | 155 | 162..=164 | 176 | 203..=207 | 250 => Category::Connection,
        _ => Category::Other,
    }
}

fn inbound_summary(application: u8, channel: u32, id: u8) -> String {
    match (application, id) {
        (0, _) => "Channel control".into(),
        (6, _) => format!("Time sync (channel {channel})"),
        (_, 129) => "Globals: top-level services and this client's scope".into(),
        (_, 147) => "Server feature flags".into(),
        (_, 151) => "Network schema".into(),
        (_, 141) => "Terrain cluster".into(),
        (_, 132 | 176) => "Replication marker".into(),
        (_, 134 | 189) => "Touch transitions".into(),
        (_, 146) => "Place ID verification".into(),
        (_, 155) => "Signed program challenge".into(),
        (_, 21 | 22 | 142 | 152 | 250) => "Disconnect or kick".into(),
        (_, 133 | 231) => "Physics/movement update".into(),
        (_, id) => crate::net_inspector::packet_name(id).into(),
    }
}

/// The inspector's note and the spy's calls for one committed replication
/// packet. Counts and category cost a few length checks; text is only made
/// while the log or the spy is on.
fn inbound_note(
    record: &SessionRecord,
    core: &SessionCore,
    before: Option<&rove_client_core::world::WorldView>,
) -> NetNote {
    use crate::net_inspector::{self as net, Category, Dir, RemoteCall};
    let actions = record.world_delta.lifecycle_actions().unwrap_or(&[]);
    let changes = actions.iter().filter(|a| a["kind"] != "event").count();
    let events = &record.events;
    let is_remote = |name: &str| {
        matches!(name, "OnClientEvent" | "RemoteOnInvokeClient" | "RemoteOnInvokeSuccess" | "RemoteOnInvokeError")
    };
    let mut category = if changes == 0 && !events.is_empty() {
        if events.iter().all(|e| e["name"].as_str().is_some_and(is_remote)) {
            Category::Remotes
        } else if events.iter().all(|e| e["name"] == "OnCombinedUpdate") {
            Category::Animation
        } else {
            Category::Replication
        }
    } else if changes == 0 && events.is_empty() && !record.pings.is_empty() {
        Category::Connection
    } else {
        Category::Replication
    };
    // A packet of only animation-slot property sets (other players' tracks).
    if changes > 0 && events.is_empty() && changes <= 64 && actions.iter().all(|a| {
        a["kind"] == "set"
            && a["fields"].as_object().is_some_and(|f| f.keys().all(|k| k.starts_with("AnimationId") || k.starts_with("AnimTrack")))
    }) {
        category = Category::Animation;
    }
    let log = net::log_on();
    let spy = net::spy_on();
    if !log && !spy {
        return NetNote { category, action: None, text: None };
    }
    let Some(view) = core.world_view() else {
        return NetNote { category, action: None, text: None };
    };
    let resolve = |id: &str| view.contains(id).then(|| net::instance_path(&view, id));
    let path_of = |id: &str| {
        if view.contains(id) {
            net::instance_path(&view, id)
        } else if let Some(old) = before.filter(|b| b.contains(id)) {
            net::instance_path(old, id)
        } else {
            format!("<{id}>")
        }
    };
    let args = |values: &[Value]| -> Vec<String> { values.iter().map(|v| net::format_value(v, &resolve, true)).collect() };
    let mut items: Vec<String> = Vec::new();
    let mut total = 0usize;
    for event in events {
        let key = event["key"].as_str().unwrap_or("");
        let name = event["name"].as_str().unwrap_or("?");
        let arguments = event["arguments"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let class = view.class_name(key).unwrap_or("RemoteEvent");
        total += 1;
        match name {
            "OnClientEvent" => {
                let path = path_of(key);
                let shown = args(arguments);
                if spy {
                    net::remote_call(RemoteCall { dir: Dir::In, kind: "OnClientEvent", class: class.to_owned(),
                        path: path.clone(), args: shown.clone(), script: None, request_id: None, blocked: false });
                }
                if log && items.len() < net::MAX_ITEMS {
                    items.push(format!("{class} {path} fired: {{{}}}", shown.join(", ")));
                }
            }
            "RemoteOnInvokeClient" => {
                let path = path_of(key);
                let request = arguments.first().and_then(Value::as_u64);
                let tuple = arguments.get(1).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
                let shown = args(tuple);
                if spy {
                    net::remote_call(RemoteCall { dir: Dir::In, kind: "OnClientInvoke", class: "RemoteFunction".into(),
                        path: path.clone(), args: shown.clone(), script: None, request_id: request, blocked: false });
                }
                if log && items.len() < net::MAX_ITEMS {
                    items.push(format!("RemoteFunction {path} invoked by the server: {{{}}}", shown.join(", ")));
                }
            }
            "RemoteOnInvokeSuccess" | "RemoteOnInvokeError" if log && items.len() < net::MAX_ITEMS => {
                let verb = if name == "RemoteOnInvokeSuccess" { "returned" } else { "failed" };
                let tuple = arguments.get(1).map(|v| match v.as_array() {
                    Some(values) => args(values).join(", "),
                    None => net::format_value(v, &resolve, false),
                }).unwrap_or_default();
                items.push(format!("RemoteFunction {} {verb}: {{{tuple}}}", path_of(key)));
            }
            _ if log && items.len() < net::MAX_ITEMS => {
                items.push(format!("Event {}.{name}: {{{}}}", path_of(key), args(arguments).join(", ")));
            }
            _ => {}
        }
    }
    if log {
        for action in actions {
            let kind = action["kind"].as_str().unwrap_or("");
            if kind == "event" {
                continue;
            }
            total += 1;
            if items.len() >= net::MAX_ITEMS {
                continue;
            }
            let id = action["id"].as_str().or_else(|| action["node"]["id"].as_str()).unwrap_or("");
            match kind {
                "create" => {
                    let class = action["node"]["class_name"].as_str().unwrap_or("Instance");
                    items.push(format!("Instance added {} ({class})", path_of(id)));
                }
                "remove" => items.push(format!("Instance removed {}", path_of(id))),
                "set" => {
                    let Some(fields) = action["fields"].as_object() else { continue };
                    let path = path_of(id);
                    for (property, value) in fields.iter().take(2) {
                        let shown = match property.as_str() {
                            "Parent" => value.get("$ref").and_then(Value::as_str).map_or_else(|| "nil".into(), &path_of),
                            _ => net::format_value(value, &resolve, false),
                        };
                        items.push(format!("Property {path}.{property} ← {shown}"));
                    }
                }
                other => items.push(format!("{other} {}", path_of(id))),
            }
        }
        for tag in &record.tags {
            total += 1;
            items.push(match tag {
                12 => "ReplicatedFirst finished replicating".into(),
                13 => "Initial world complete (join data done)".into(),
                tag => format!("Replication tag {tag}"),
            });
        }
        if !record.regions.is_empty() {
            total += 1;
            items.push(format!("Streaming regions ({})", record.regions.len()));
        }
        if !record.pings.is_empty() {
            total += 1;
            items.push(format!("Ping ({})", record.pings.len()));
        }
        if total == 0 && !record.metadata.is_empty() {
            total += 1;
            let kinds: Vec<&str> = record.metadata.iter().filter_map(|m| m["kind"].as_str()).take(4).collect();
            items.push(format!("Replication metadata: {}", kinds.join(", ")));
        }
    }
    let text = log.then(|| {
        let headline = if total == 0 {
            "Replication (empty)".to_owned()
        } else {
            net::headline(&items, total)
        };
        let detail = if items.len() > 1 || total > items.len() { items } else { Vec::new() };
        (headline, detail)
    });
    NetNote { category, action: None, text }
}

/// A frame carrying the server's disconnect reason (kick, disconnection
/// notification, protocol mismatch).
fn disconnect_frame(message: &Incoming) -> Option<&[u8]> {
    (message.application == 4
        && message.channel != CONTROL_CHANNEL
        && matches!(message.payload.first(), Some(21 | 22 | 142 | 152 | 250)))
    .then_some(&message.payload[..])
}

// At shutdown, stop producers before draining the remaining buffered frames.
// Otherwise a busy reader can keep replenishing the queue past the deadline.
fn drain_final_frames(rx: &mut mpsc::Receiver<Incoming>, reason: &mut Option<Incoming>) {
    rx.close();
    while let Ok(message) = rx.try_recv() {
        if reason.is_none() && disconnect_frame(&message).is_some() {
            *reason = Some(message);
        }
    }
}

/// Reserve memory before pulling a datagram. This future can wait for budget
/// inside select without stalling clock/reply branches or growing an extra queue.
async fn receive_budgeted_datagram(
    connection: &GameConnection,
    budget: &Arc<Semaphore>,
    clock: PingClock,
) -> Result<
    (
        rove_client_core::transport::session::UnreliablePacket,
        u32,
        OwnedSemaphorePermit,
    ),
    &'static str,
> {
    const MAX_PAYLOAD: u32 = 65_536;
    let permit = budget
        .clone()
        .acquire_many_owned(MAX_PAYLOAD)
        .await
        .map_err(|_| "incoming-queue-closed")?;
    let packet = connection.receive_unreliable()
        .await
        .map_err(|_| "datagram-read-failed")?;
    if packet.payload.len() > MAX_PAYLOAD as usize {
        return Err("incoming-datagram-too-large");
    }
    Ok((packet, clock.word(), permit))
}

async fn enqueue(
    tx: &mpsc::Sender<Incoming>,
    budget: &Arc<Semaphore>,
    application: u8,
    channel: u32,
    payload: Vec<u8>,
    clock: PingClock,
) -> Result<(), &'static str> {
    let received_clock_word = clock.word();
    if payload.len() > MAX_FRAME {
        return Err("incoming-frame-too-large");
    }
    let permit = budget
        .clone()
        .acquire_many_owned(payload.len() as u32)
        .await
        .map_err(|_| "incoming-queue-closed")?;
    tx.send(Incoming {
        application,
        channel,
        payload,
        received_clock_word,
        _budget: permit,
    })
    .await
    .map_err(|_| "world-owner-stopped")
}

fn start_receivers(
    connection: &GameConnection,
    tx: mpsc::Sender<Incoming>,
    budget: Arc<Semaphore>,
    failure: Arc<Mutex<Option<Value>>>,
    clock: PingClock,
) -> JoinSet<Result<(), &'static str>> {
    let mut tasks = JoinSet::new();
    let connection = connection.clone();
    tasks.spawn(async move {
        let mut readers=JoinSet::new();
        let mut total=0;
        let result=async {
            // Keep the in-progress accept/header read alive when another
            // receiver finishes; dropping that future could discard a header.
            let mut accepting=Box::pin(connection.accept_reliable());
            loop {
                tokio::select! {
                    accepted=&mut accepting => {
                        let mut receiver=accepted.map_err(|_| "reliable-channel-accept-failed")?;
                        accepting=Box::pin(connection.accept_reliable());
                        total += 1;
                        if total > MAX_STREAMS { return Err("reliable-channel-limit"); }
                        let tx=tx.clone(); let budget=budget.clone(); let failure=failure.clone();
                        readers.spawn(async move {
                            while let Some(payload)=receiver.next().await.map_err(|error| {
                                if let Ok(mut value)=failure.lock() {
                                    if value.is_none() { *value=Some(receive_failure_metadata(receiver.application(),receiver.channel(),&error)); }
                                }
                                "reliable-frame-read-failed"
                            })? {
                                enqueue(&tx,&budget,receiver.application(),receiver.channel(),payload,clock).await?;
                            }
                            Ok::<_, &'static str>(())
                        });
                    }
                    completed=readers.join_next(), if !readers.is_empty() => {
                        completed.ok_or("receiver-task-missing")?.map_err(|_| "receiver-task-failed")??;
                    }
                }
            }
        }.await;
        // When the connection is gone, the other channels can still hold the
        // server's last frames (a game's Kick message precedes its close).
        // Reads return that buffered data before failing, so let them finish.
        if result.is_err() && connection.quic_connection().close_reason().is_some() {
            let _ = tokio::time::timeout(LATE_FRAME_WAIT, async {
                while readers.join_next().await.is_some() {}
            }).await;
        }
        readers.abort_all(); while readers.join_next().await.is_some() {}
        result
    });
    tasks
}

fn handshake_failure(cause: TransportError, elapsed: std::time::Duration) -> Value {
    use TransportError::*;
    let (stage, retry) = match cause {
        SessionStatus(status) => ("connection_rejected", matches!(status, 404 | 408 | 500..=599)),
        SessionRejected => ("connection_rejected", false),
        HandshakeTimeout | HandshakePeerClosed => ("connection_interrupted", true),
        InvalidCertificatePins | InvalidCertificateTime | InvalidCertificatePolicy => ("connection_certificate", false),
        _ => ("connection_failed", false),
    };
    let mut report = json!({
        "ok":false, "stage":stage, "connect_retryable":retry,
        "elapsed_seconds":elapsed.as_secs_f64(), "join_ready_seen":false,
        "game_authentication_attempted":false, "player_spawned":false,
        "error":format!("Game connection failed before replication: {cause}.")
    });
    if let SessionStatus(status) = cause {
        report["connect_http_status"] = json!(status);
        report["error"] = json!(format!("Game connection rejected (HTTP {status}) before replication."));
    }
    report
}

fn receive_failure_metadata(application: u8, channel: u32, error: &TransportError) -> Value {
    let (kind, code) = match error {
        TransportError::StreamReset { code } => ("peer_stream_reset", Some(*code)),
        TransportError::StreamNotConnected => ("stream_not_connected", None),
        TransportError::StreamProtocolError => ("stream_protocol_error", None),
        TransportError::Routing(_) => ("stream_framing_rejected", None),
        _ => ("stream_read_failed", None),
    };
    json!({"application":application,"channel":channel,"kind":kind,"code":code})
}

/// Run a bounded Rust receive session using only this fresh HTTPS allocation.
/// This is deliberately separate from the older Python script console.
/// Pick up encryption material from the issued join payload. `RandomSeed1/2`
/// (inside SessionId) are 32-byte AES-256 seeds; if present they become the
/// session default so registered assets decrypt without extra calls.
fn seed_asset_keys(issued: &IssuedJoinAllocation) {
    use base64::Engine;
    let mut seeds: Vec<Vec<u8>> = Vec::new();
    let decode = |text: &str| -> Option<Vec<u8>> {
        let trimmed = text.trim().trim_end_matches('=');
        if trimmed.is_empty() {
            return None;
        }
        // Re-pad to a multiple of four; the engine rejects short padding.
        let mut padded = trimmed.to_owned();
        while padded.len() % 4 != 0 {
            padded.push('=');
        }
        base64::engine::general_purpose::STANDARD
            .decode(padded.as_bytes())
            .ok()
    };
    let mut take = |text: &str| {
        if let Some(raw) = decode(text) {
            if matches!(raw.len(), 16 | 24 | 32 | 64) && !seeds.contains(&raw) {
                seeds.push(raw);
            }
        }
    };
    if let Some(obj) = issued.game_join_fields.as_object() {
        if let Some(seed) = obj.get("RandomSeed1").and_then(serde_json::Value::as_str) {
            take(seed);
        }
        if let Some(session) = obj.get("SessionId").and_then(serde_json::Value::as_str) {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(session) {
                if let Some(seed) = parsed
                    .get("RandomSeed2")
                    .and_then(serde_json::Value::as_str)
                {
                    take(seed);
                }
            }
        }
    }
    if std::env::var_os("ROVE_DUMP_JOIN").is_some() {
        eprintln!("SEED_COUNT {}", seeds.len());
    }
    for seed in seeds {
        let hex: String = seed.iter().map(|byte| format!("{byte:02x}")).collect();
        match crate::asset_crypto::register_default(&hex) {
            Ok(()) => {}
            Err(error) => {
                if std::env::var_os("ROVE_DUMP_JOIN").is_some() {
                    eprintln!("SEED_REJECT {}", error.code());
                }
            }
        }
    }
}

pub fn run(issued: &IssuedJoinAllocation, seconds: u64) -> Result<Value, String> {
    run_with_runtime(issued, seconds, None)
}

pub fn run_with_runtime(
    issued: &IssuedJoinAllocation,
    seconds: u64,
    config: Option<RuntimeConfig>,
) -> Result<Value, String> {
    run_with_options(issued, seconds, config, false)
}

/// Longest a session may run: 30 days. Clients that should stay until the
/// user leaves use this, and auto-rejoin takes over if it is ever reached.
pub const MAX_SESSION_SECONDS: u64 = 30 * 24 * 60 * 60;

pub fn run_with_options(
    issued: &IssuedJoinAllocation,
    seconds: u64,
    config: Option<RuntimeConfig>,
    physics_enabled: bool,
) -> Result<Value, String> {
    if !(1..=MAX_SESSION_SECONDS).contains(&seconds) {
        return Err(format!("session duration must be 1..{MAX_SESSION_SECONDS} seconds").into());
    }
    // A session with an engine loads the pinned PlayerScripts from Rove's data
    // folder. Without that folder, or with only part of it, the engine would
    // stop right after joining with a bare "No such file or directory"; say
    // what is wrong, where it was looked for and how to fix it, before
    // anything connects.
    if config.is_some() {
        crate::runtime_sources::require_engine_data()?;
    }
    if std::env::var_os("ROVE_DUMP_JOIN").is_some() {
        let mut keys: Vec<&String> = issued
            .game_join_fields
            .as_object()
            .map(|o| o.keys().collect())
            .unwrap_or_default();
        keys.sort();
        eprintln!("JOIN_KEYS {}", serde_json::json!(keys));
    }
    // A teleport left over from an earlier session in this process is stale.
    let _ = crate::session_control::take_teleport();
    crate::session_control::set_character_physics(physics_enabled);
    // Seed any encryption material the join carried before the first fetch.
    seed_asset_keys(issued);
    // game:HttpGet sends the join's session headers, as a real client does.
    let session_place = crate::session_control::configure_session(
        Some(issued.session_id()), issued.game_id.as_deref(), Some((issued.place_id, &issued.game_join_fields)),
    )?;
    let allocation = live_transport_allocation(issued)?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let trust = PublicTrust::from_files(
        &root.join("inputs/bytecode-signature-v1-public.bin"),
        &root.join("inputs/bytecode-signature-v1-public.json"),
    )
    .map_err(|e| e.to_string())?;
    let integrity = SessionIntegrity::new();
    let dashboard = config.as_ref().and_then(|config| config.dashboard.clone());
    let mut auth = ProgramAuth::for_allocation(issued, trust).map_err(|e| e.to_string())?;
    auth.set_integrity(integrity.clone());
    // Encoding and credential validation occur before the socket opens.
    let packets = issued
        .game_login_packets(Some((13, 14)))
        .map_err(|e| e.to_string())?;
    if crate::save_game::enabled() {
        // A save's packet log keeps these only as zeroed bytes, and never any
        // ticket or session value anywhere else.
        for packet in &packets {
            crate::save_game::redact_exact(packet);
        }
        for secret in issued.secret_values() {
            crate::save_game::add_secret(secret.as_bytes());
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "transport-runtime-unavailable")?;
    runtime.block_on(async {
        let started=Instant::now();
        let delivery=Arc::new(rove_client_core::transport::delivery::DatagramDelivery::default());
        let mut isr_clock=crate::isr_clock::IsrClock::default();
        // Select the transport binding (ROVE_TRANSPORT): the raw rbx-rtcio
        // quic_mux path, or the HTTP/3 WebTransport path (default/fallback).
        // Both yield one `GameConnection` the session body is written against.
        let handshake=tokio::time::timeout(Duration::from_secs(20), async {
            // rove-client-core is always built with the rbx-rtcio feature (see
            // rust-client Cargo.toml), so the raw path is unconditionally
            // available; ROVE_TRANSPORT=rbx-rtcio-raw selects it at runtime.
            if rove_client_core::transport::transport_mode()
                == rove_client_core::transport::TransportMode::RbxRtcioRaw
            {
                let (e, c, s) = rove_client_core::transport::connect_rbx_rtcio_raw(
                    &allocation,
                    Some(delivery.clone()),
                )
                .await?;
                return Ok::<_, TransportError>((e, GameConnection::Raw(c), s));
            }
            let (e, c, s) = rove_client_core::transport::connect_webtransport_with_delivery(
                &allocation,
                Some(delivery.clone()),
            )
            .await?;
            Ok((e, GameConnection::Wt(c), s))
        }).await
            .unwrap_or(Err(TransportError::HandshakeTimeout));
        let (endpoint,connection,socket) = match handshake {
            Ok(connected) => connected,
            Err(cause) => return Ok(handshake_failure(cause, started.elapsed())),
        };
        let caps=connection.capability_negotiation().ok_or("capability-negotiation-missing")?;
        if caps.negotiated() & BYTECODE_RANGE_CAPABILITY == 0 {
            connection.close(0u32.into(),b"bytecode range unsupported");
            endpoint.close(0u32.into(),b"bytecode range unsupported");
            return Err("bytecode-range-negotiation-unavailable".into());
        }
        // This code policy is only enabled after the issued server's pinned
        // transport handshake and bytecode-range negotiation succeeded.
    let engine = config
        .map(|mut config| {
            config.pinned_session_code = true;
            config.bind_teleport_scope(issued.user_id, session_place.map_or(0, |(_, universe)| universe));
            let mut engine = LiveRuntime::new_with_integrity(
                config,
                issued.game_id.clone().ok_or("issued-job-id-missing")?,
                integrity.clone(),
            )?;
            engine.set_roblox_locale(issued.game_join_fields.get("RobloxLocale").and_then(serde_json::Value::as_str));
            engine.set_session_player(issued.user_id, &issued.game_join_fields);
            engine.session_place = session_place.map(|ids|
                crate::live_runtime::session_place_metadata(ids, &issued.game_join_fields));
            if let Some(id) = issued.private_server_routing_id() {
                engine.set_private_server(id, issued.private_server_owner_id.unwrap_or(0));
            }
            Ok::<_, String>(engine)
        })
        .transpose()?;
        let runtime_rtt = engine.as_ref().map(LiveRuntime::session_rtt);
        let teleport_tx = engine.as_ref().map(|runtime| runtime.teleport_failures.clone());
        let negotiated=caps.negotiated();
        let server_capabilities=caps.server_advertised();
        let accepted_at=Instant::now();
        let ping_clock=PingClock::new(accepted_at);
        crate::receive_lag::set_origin(accepted_at);
        let mut ping_telemetry=SessionPingTelemetry::new(ping_clock,negotiated,integrity.clone());
        let mut ping_responder=PingResponder::new(128).map_err(|_| "ping-queue-init-failed")?;
        let mut ping_writer=PingWriter::default();
        let sender=connection.reliable_sender();
        let (network_tx,mut network_rx)=mpsc::channel(32);
        let budget=Arc::new(Semaphore::new(QUEUE_BYTES));
        let receive_failure=Arc::new(Mutex::new(None));
        let mut readers=start_receivers(&connection,network_tx.clone(),budget.clone(),receive_failure.clone(),ping_clock);
        let (world_tx,world_rx)=mpsc::channel(32);
        // One held incoming frame bounds backpressure without blocking replies.
        let mut pending_world:Option<Incoming>=None;
        let (effect_tx,mut effects)=mpsc::unbounded_channel();
        let stop=Arc::new(AtomicBool::new(false));
        let worker_stop=stop.clone(); let user_id=issued.user_id;
        let property_acks=PropertyAcknowledgments::new();
        let worker_property_acks=property_acks.clone();
        let physics_output=Arc::new(Mutex::new(PhysicsOutput::default()));
        let worker_physics_output=physics_output.clone();
        // Shared 240Hz replication step for the send loop's reliable heartbeat.
        let replication_step=Arc::new(AtomicU64::new(0));
        let worker_replication_step=replication_step.clone();
        let owner=tokio::task::spawn_blocking(move || worker(auth,user_id,world_rx,effect_tx,worker_stop,engine,worker_property_acks,physics_enabled,worker_physics_output,worker_replication_step));
        let mut clock=SessionWireClock::new();
        let mut sync=TimeSyncProbe::default();
        let mut time_sync_channel_frames=BTreeMap::<u32,u64>::new();
        let mut channels=BTreeMap::new();
        let mut close=None; let mut application_close=None;
        let mut received=0u64; let mut sent_programs=0u64; let mut sent_markers=0u64;
        let mut streaming_ready_sent=0u64;
        let mut remote_client_replies_sent=0u64;
        let mut callback_outcomes=(0u64,0u64,None::<String>);
        let mut pending_rpc_report=Value::Null;
        let mut remote_server_events_sent=0u64;
        let mut unreliable_remote_server_events_sent=0u64;
        let mut remote_server_calls_sent=0u64;
        let mut script_contacts_sent=0u64;
        let mut login_sent=0; let mut unknown_datagrams=0u64; let mut fragmented_datagrams=0u64;
        let mut reassembled_datagrams=0u64;
        let mut datagram_reassembler=crate::datagram_reassembly::DatagramReassembler::new();
        let mut unreliable_packets_received=0u64;
        let mut unreliable_channels_received=BTreeMap::<String,u64>::new();
        let mut last_received=accepted_at; let mut duration_reached=false;
        let mut user_left=false;
        let mut teleporting=false;
        let mut teleport_failures: Vec<String>=Vec::new();
        let mut kicked: Option<String>=None;
        // A remote call Roblox's replicator refuses to write ends the session
        // as on Roblox (`session_control::request_send_error`).
        let mut send_error: Option<String>=None;
        let mut dashboard_at=Instant::now();
        let mut data_rates=crate::live_runtime::DataRateMeter::default();
        let mut physics_traffic=PhysicsTraffic::default();
        let mut transport_ping_at=Instant::now();
        // Diagnostic (sUNC): a real client emits its own kind-5 ping every
        // ~0.5 s on 4:1 and 4:3; Rove normally only answers server pings.
        // OFF unless ROVE_CLIENT_PING is set, so shipped behaviour is unchanged.
        let client_ping_enabled=std::env::var_os("ROVE_CLIENT_PING").is_some();
        let mut client_ping_at=Instant::now();
        let mut client_pings_sent=0u64;
        // Diagnostic (rbx send parity): a real 0.751 client continuously emits a
        // 7-byte reliable replication heartbeat on ch1 (`0xd0 0x62` + the 240Hz
        // replication clock as a u40-le), ~every 20 steps, even when idle. Rove's
        // reliable sends are otherwise event-driven, so without this Rove sends
        // ZERO ch1 heartbeats while a real client sends ~10-30/s — an absent-
        // heartbeat tell. Default-ON after live validation (21 Dec, place 1818,
        // pool p1316: 379 heartbeats over 35s, connection clean for the full
        // session, no reliable-frame-read-failed reset, player spawned, owned-
        // part physics 2016 acked / 0 lost). `ROVE_NO_HEARTBEAT` disables it.
        //
        // The emission is SIM-STEP-coupled, not a fixed wall-clock timer. A
        // ground-truth capture of 16,740 real heartbeats (place 11938746175,
        // 1530s) shows the payload clock advances a median of 20 sim steps
        // between sends (71 distinct step-deltas), giving a median 82ms gap at
        // 240Hz but with the real client's natural variance (stdev ~58ms, tail
        // to ~3s) as the sim rate moves. A fixed 82ms timer would emit a
        // suspiciously regular ~82ms with none of that variance — itself a
        // detectable regularity — so we fire when the published replication
        // step has advanced >= HEARTBEAT_STEP_INTERVAL, which makes the cadence
        // track the sim and keeps the payload clock self-consistent with it. A
        // wall-clock backstop still emits if the sim stalls, so a quiet session
        // never drifts toward the 20s idle timeout.
        // This is replication item 35 (server step), sent with raw ids: see
        // raw_item_ids. The shuffled `0xd0 0x62` form cited above was never shown
        // to be parsed. In raw form the server does parse client items (it drops
        // the session on a malformed one) and accepted 331 of these in 30s.
        // `ROVE_NO_HEARTBEAT` disables it.
        let heartbeat_enabled=std::env::var_os("ROVE_NO_HEARTBEAT").is_none();
        let mut heartbeat_at=Instant::now()+HEARTBEAT_BACKSTOP;
        let mut last_heartbeat_step=replication_step.load(Ordering::Relaxed);
        let mut reliable_heartbeats_sent=0u64;
        // Diagnostic (rbx send parity): a real 0.751 client emits a ch3 reliable
        // client-telemetry record (`0xd0 0x01 0x16` + A/B ms clocks, three ~60 FPS
        // stats, flags, and the process memory footprint in MiB) ~every 505ms,
        // always-on. Rove never sends on ch3, so its absence is a steady tell.
        // Validated live (21 Dec: 90s join on place 1818, 177 records sent as the
        // real client's ch1+ch3 pair, server accepted, clean close). ON by default
        // to close the missing-client-telemetry tell; opt out with
        // ROVE_NO_CH3_TELEMETRY disables it. This is a ping request: with raw ids
        // the server answered 115 of 118 (21 Dec); the shuffled form got none.
        let telemetry_enabled=std::env::var_os("ROVE_NO_CH3_TELEMETRY").is_none();
        let telemetry_interval=Duration::from_millis(505);
        let mut telemetry_at=Instant::now()+telemetry_interval;
        let mut telemetry_sent=0u64;
        // The second always-on ch3 client-stats record the real client pairs with
        // the telemetry item (`0xd0 0xe5 0x01`, 49B, ~510ms). Validated live the
        // same way (21 Dec: 174 sent over 90s, server accepted). ON by default;
        // OFF by default; opt in with ROVE_CH3_E501. Shuffled ping framing
        // (`0xd0`), which does not belong on a connection using raw ids.
        let e501_enabled=std::env::var_os("ROVE_CH3_E501").is_some();
        let e501_interval=Duration::from_millis(510);
        let mut e501_at=Instant::now()+e501_interval;
        let mut e501_sent=0u64;
        // Experimental ch10 replay, OFF unless ROVE_CH10_KEEPALIVE is set. Do not
        // enable by default: ch10 is a ping/ack exchange, not free-standing cover
        // traffic. Every real client packet carries the next value of a counter
        // (1, 2, 3, ... about every 6s) and the server echoes it back 130-310ms
        // later (captures hooks-1797837454401 and hooks-1797859645422). This
        // replay sends captured counters repeated and out of order, which no real
        // client does. A clean session does not validate it. It needs a live
        // counter and measured body fields first.
        let ch10_enabled=std::env::var_os("ROVE_CH10_KEEPALIVE").is_some();
        let ch10_interval=Duration::from_millis(6000);
        let mut ch10_at=Instant::now()+ch10_interval;
        let mut ch10_idx=0usize;
        let mut ch10_sent=0u64;
        let mut ch10_rng=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64).unwrap_or(0x9E37_79B9_7F4A_7C15);
        // Experimental cadence model: when ROVE_HEARTBEAT_JITTER is also set,
        // emission is driven wall-clock by the model (to match the real variance)
        // instead of the deterministic step threshold. Seeded from the clock so
        // runs differ. The payload still carries the live replication step.
        let mut heartbeat_model=std::env::var_os("ROVE_HEARTBEAT_JITTER").map(|_| {
            let seed=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64).unwrap_or(0x9E3779B97F4A7C15);
            HeartbeatCadenceModel::new(seed)
        });
        let mut heartbeat_jitter_at=Instant::now()
            +heartbeat_model.as_mut().map(|m| Duration::from_secs_f64(m.next_interval_ms()/1000.0))
                .unwrap_or(HEARTBEAT_BACKSTOP);
        // Cadence self-measurement: compare the emitted distribution against the
        // real client's known shape (median ~82ms, stdev ~58ms, step-delta mode
        // 20 across many values) without needing a simultaneous capture.
        let mut last_heartbeat_at: Option<Instant>=None;
        let mut hb_dt_buckets=[0u64;9];
        let mut hb_dt_sum=0f64;
        let mut hb_dt_sumsq=0f64;
        let mut hb_dt_n=0u64;
        let mut hb_step_deltas: std::collections::HashMap<u64,u64>=std::collections::HashMap::new();
        let mut ram_budget=crate::memory_budget::GrowingMemoryBudget::default();
        let mut ram_sample_at=Instant::now();
        let mut sync_sequence=0;
        let mut physics_sequence=0u64;
        let mut character_send_rate=crate::send_sleep::SendRate::default();
        let mut character_sleep=crate::send_sleep::SendSleep::default();
        let mut character_sent_state:Option<u8>=None;
        let mut physics_sleeping_frames=0u64;
        let mut physics_announced=false;
        let mut input_announced=false;
        let mut input_sequence=0u64;
        let mut input_packets_sent=0u64;
        let mut input_schedule=crate::input_sender::InputSchedule::default();
        let mut input_last_steps:Option<(u32,u32,f64)>=None;
        let mut physics_send_attempts=0u64;
        let mut physics_send_returns=0u64;
        // ROVE_PHYSICS_A1: owned-root frames routed to the ISR (0xa1/ch5) path
        // instead of the legacy 0x1b/ch6 send (see physics_a1_mode()).
        let mut physics_a1_root_frames=0u64;
        let mut owned_part_records_sent=0u64;
        let mut owned_part_pv_adaptive=false;
        let mut owned_part_announced=false;
        let send_owned_parts=std::env::var_os("ROVE_SEND_OWNED_PARTS").is_some();
        let mut owned_part_packets_sent=0u64;
        let mut physics_contacts_sent=0u64;
        let mut character_contacts_sent=0u64;
        let mut physics_stale_frames=0u64;
        // Outgoing messages the packet controls hold back (net_inspector).
        let mut held_out=crate::net_inspector::HoldQueue::<HeldOut>::default();
        let session_result=async {
            crate::net_inspector::session_connected();
            clock.initialize_replicator().map_err(|_| "wire-clock-init-failed")?;
            for app in [0,4,6] { sender.send(app,CONTROL_CHANNEL,&[0,0]).await.map_err(|_| "control-open-failed")?; }
            sender.open(6,1).await.map_err(|_| "clock-channel-open-failed")?;
            for (channel,wire) in [(2,2),(3,4)] {
                sender.send(6,CONTROL_CHANNEL,&control_open(6,channel,wire).map_err(|_| "clock-channel-invalid")?).await.map_err(|_| "clock-channel-send-failed")?;
            }
            sync.start(&clock).map_err(|_| "clock-probe-start-failed")?;
            for packet in packets {
                sender.send(4,1,&packet).await.map_err(|_| "login-send-failed")?; login_sent+=1;
                record_out(&packet,crate::net_inspector::Category::Connection,None,|| format!("Login packet {login_sent}"));
            }
            let deadline=tokio::time::sleep_until((accepted_at+Duration::from_secs(seconds)).into()); tokio::pin!(deadline);
            // The tick also sends the newest character frame, so with physics on it runs
            // about twice per frame interval (frames are produced at `physics_hz`).
            let tick_period=if physics_enabled {Duration::from_secs_f64((0.5/physics_hz()).max(0.002))} else {Duration::from_millis(20)};
            let mut tick=tokio::time::interval(tick_period); tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                // Service all ready sources fairly. Python drains received
                // traffic before the next tick; prioritizing continuously-ready
                // effects/reliable frames here can starve game datagrams.
                tokio::select! {
                    _=&mut deadline => { duration_reached=true; return Ok::<_, &'static str>(()); }
                    meta=connection.closed() => { close=Some(meta); return Ok(()); }
                    _=tick.tick() => {
                        if Instant::now()>=ram_sample_at {
                            ram_sample_at=Instant::now()+Duration::from_millis(250);
                            ram_budget.sample_process();
                            crate::net_inspector::tick();
                        }
                        // Held traffic that is due (all of it once the hold ends),
                        // oldest first, before anything new this tick.
                        if !held_out.is_empty() {
                            let due=held_out.due(Instant::now(),crate::net_inspector::hold_policy());
                            if !due.is_empty() {
                                let count=due.len() as u64;
                                for item in due { send_held(item,&sender,&connection,&delivery,&mut ping_writer,&mut physics_traffic).await?; }
                                crate::net_inspector::note_released(count);
                                crate::net_inspector::set_hold_queue(held_out.len(),held_out.bytes());
                            }
                        }
                        if let Some(message)=crate::session_control::take_kick() { kicked=Some(message); user_left=true; return Ok(()); }
                        if let Some(message)=crate::session_control::take_send_error() { send_error=Some(message); user_left=true; return Ok(()); }
                        // The game server teleports this client: the caller joins
                        // the destination (`session_control::take_teleport`).
                        if crate::session_control::teleport_pending() {
                            // Stay in this server while the destination's join is
                            // being requested, as a Roblox client does (bounded),
                            // and keep playing here when it is refused.
                            // Reserve before taking a refusal; never block the network tick
                            // or discard a failure while the VM is catching up.
                            let permit = teleport_tx.as_ref().map(|tx| tx.try_reserve());
                            let full = cfg!(feature = "rust-host")
                                && matches!(permit, Some(Err(mpsc::error::TrySendError::Full(_))));
                            match crate::session_control::teleport_step_with_capacity(!full) {
                                crate::session_control::TeleportStep::Leave => { teleporting=true; return Ok(()); }
                                crate::session_control::TeleportStep::Stay(failure) => {
                                    if let Some(control) = &dashboard {
                                        control.emit(json!({"kind":"notice","message":failure.message}));
                                    }
                                    if teleport_failures.len()<8 { teleport_failures.push(failure.message.clone()); }
                                    if let Some(Ok(permit)) = permit {
                                        permit.send(failure);
                                    }
                                }
                                crate::session_control::TeleportStep::Wait => {}
                            }
                        }
                        if let Some(runtime)=&runtime_rtt {
                            let stats=connection.quic_connection().stats();
                            let now=Instant::now();
                            physics_traffic.publish(now,runtime);
                            if let Some((receive,send))=data_rates.sample(now,stats.udp_rx.bytes,stats.udp_tx.bytes) {
                                runtime.observe_data_rates(receive,send);
                            }
                            // On this transport a Roblox client takes its ping
                            // (Player:GetNetworkPing, Data Ping) from the
                            // connection's RTT every 0.5 s; the time-sync echo
                            // is rarely answered.
                            if Instant::now()>=transport_ping_at {
                                transport_ping_at=Instant::now()+Duration::from_millis(500);
                                runtime.observe(connection.rtt().as_secs_f64()*1000.0);
                            }
                        }
                        if let Some(dashboard)=dashboard.as_ref() {
                            if dashboard.leave_requested() { user_left=true; return Ok(()); }
                            if Instant::now()>=dashboard_at {
                                dashboard_at=Instant::now()+Duration::from_millis(250);
                                let pings=ping_responder.diagnostics();
                                let receive_lag=crate::receive_lag::take();
                                dashboard.update(json!({"phase":"connected","connected_seconds":accepted_at.elapsed().as_secs_f64(),
                                    "rtt_ms":connection.rtt().as_secs_f64()*1000.0,"messages_received":received,
                                    "ping_requests":pings.requests_received,"ping_replies":pings.replies_sent,
                                    "ping_pending":ping_responder.pending(),"physics_frames_sent":physics_send_returns,
                                    "owned_part_records_sent":owned_part_records_sent,"owned_part_packets_sent":owned_part_packets_sent,
                                    "physics_contact_packets_sent":physics_contacts_sent,"remote_client_replies_sent":remote_client_replies_sent,
                                    "remote_client_callback_successes":callback_outcomes.0,"remote_client_callback_errors":callback_outcomes.1,
                                    "last_client_callback_error":callback_outcomes.2,
                                    "remote_rpc_pending_details":pending_rpc_report,
                                    "unreliable_packets_received":unreliable_packets_received,
                                    "quic_datagram_frames_received":connection.quic_connection().stats().frame_rx.datagram,
                                    "isr_clock_observations":isr_clock.report()["remote_observations"],
                                    "last_packet_age_seconds":last_received.elapsed().as_secs_f64(),
                                    "receive_lag_ms":receive_lag.0,"vm_queue_lag_ms":receive_lag.1,
                                    "worker_busy_ms":crate::receive_lag::take_worker()}));
                            }
                        }
                        ping_writer.flush(&mut ping_responder,&mut ping_telemetry,&sender,&connection).await?;
                        if client_ping_enabled && Instant::now()>=client_ping_at {
                            client_ping_at=Instant::now()+Duration::from_millis(500);
                            ping_writer.send_client_ping(&sender,&connection,live_ping::ClientPingFields{
                                clock_word:ping_clock.word(),
                            }).await?;
                            client_pings_sent+=1;
                        }
                        if heartbeat_enabled {
                            let step=replication_step.load(Ordering::Relaxed);
                            let now=Instant::now();
                            let due=if heartbeat_model.is_some() {
                                now>=heartbeat_jitter_at
                            } else {
                                heartbeat_due(step,last_heartbeat_step,now>=heartbeat_at)
                            };
                            if due {
                                if let Some(model)=heartbeat_model.as_mut() {
                                    heartbeat_jitter_at=now+Duration::from_secs_f64(model.next_interval_ms()/1000.0);
                                }
                                let step_delta=step.wrapping_sub(last_heartbeat_step);
                                if let Some(prev)=last_heartbeat_at {
                                    let dt_ms=now.duration_since(prev).as_secs_f64()*1000.0;
                                    hb_dt_n+=1; hb_dt_sum+=dt_ms; hb_dt_sumsq+=dt_ms*dt_ms;
                                    let edges=[20.0,40.0,60.0,80.0,100.0,150.0,250.0,500.0];
                                    let mut bi=edges.len();
                                    for (i,e) in edges.iter().enumerate() { if dt_ms<=*e { bi=i; break; } }
                                    hb_dt_buckets[bi]+=1;
                                    *hb_step_deltas.entry(step_delta).or_insert(0)+=1;
                                }
                                last_heartbeat_at=Some(now);
                                last_heartbeat_step=step;
                                heartbeat_at=now+HEARTBEAT_BACKSTOP;
                                let payload=raw_item_ids(replication_heartbeat_payload(step).to_vec());
                                sender.send(4,1,&payload).await.map_err(|_| "heartbeat-send-failed")?;
                                reliable_heartbeats_sent+=1;
                            }
                        }
                        if ch10_enabled {
                            let now=Instant::now();
                            if now>=ch10_at {
                                ch10_at=now+ch10_interval;
                                let op=CH10_SCHEDULE[ch10_idx%CH10_SCHEDULE.len()];
                                let (seq,region)=match op {
                                    Ch10Op::F7 => &CH10_F7[ch10_idx%CH10_F7.len()],
                                    Ch10Op::Af => &CH10_AF[ch10_idx%CH10_AF.len()],
                                    Ch10Op::Ad => &CH10_AD[ch10_idx%CH10_AD.len()],
                                };
                                ch10_idx+=1;
                                let mut token=[0u8;8]; ch10_rand_fill(&mut ch10_rng,&mut token);
                                let mut pad=[0u8;194]; ch10_rand_fill(&mut ch10_rng,&mut pad);
                                let payload=ch10_build(op,token,*seq,region,&pad);
                                sender.send(4,10,&payload).await.map_err(|_| "ch10-keepalive-send-failed")?;
                                ch10_sent+=1;
                            }
                        }
                        if telemetry_enabled {
                            let now=Instant::now();
                            if now>=telemetry_at {
                                telemetry_at=now+telemetry_interval;
                                // A/B are a monotonic ms clock (real client:
                                // floor(monotonic_seconds*1000)); B is a second
                                // sample taken a few ms later at flush.
                                let a_ms=accepted_at.elapsed().as_millis() as u32;
                                // The real f32 is the process physical-memory
                                // footprint in MiB; report Rove's own RSS.
                                let mem_mib=current_process_rss_bytes()
                                    .map(|b| (b as f64/(1024.0*1024.0)) as f32)
                                    .unwrap_or(0.0);
                                // A healthy client reports ~60 across all three
                                // frame-rate stats; flags/bool match the observed
                                // real record (0xffffffff / 1).
                                // The real client emits this record as a near-
                                // simultaneous ch1+ch3 pair. The ch3 copy carries
                                // the NetworkTracer bool (byte@35=1); the ch1 copy
                                // lacks that connection capability (byte@35=0).
                                // Both unbundled, which the real client also does
                                // (25/102 ch1 copies are the bare 45B item).
                                let ch3_payload=ch3_telemetry_payload(
                                    a_ms, a_ms.wrapping_add(3),
                                    [60.0,60.0,60.0], 0xffff_ffff, 1, mem_mib,
                                );
                                let ch1_payload=ch3_telemetry_payload(
                                    a_ms, a_ms.wrapping_add(3),
                                    [60.0,60.0,60.0], 0xffff_ffff, 0, mem_mib,
                                );
                                // This is a ping request (kind 5). Byte 35 is its route: 0 goes
                                // reliably on ch1, 1 goes unreliably on ch3.
                                let ch1_payload=raw_item_ids(ch1_payload.to_vec());
                                let ch3_payload=raw_item_ids(ch3_payload.to_vec());
                                sender.send(4,1,&ch1_payload).await.map_err(|_| "telemetry-send-failed")?;
                                ping_writer.send_unreliable(&sender,&connection,&ch3_payload).await?;
                                telemetry_sent+=1;
                            }
                        }
                        if e501_enabled {
                            let now=Instant::now();
                            if now>=e501_at {
                                e501_at=now+e501_interval;
                                // All ms fields ride the same monotonic session
                                // clock. The real client's id runs on process
                                // uptime (larger than the session clock) while the
                                // X-triple is session-elapsed; a headless launch-
                                // and-join collapses those epochs, so a single
                                // clock is faithful here. X1==X2==X3 matches the
                                // frequent equal-valued real records.
                                let ms=accepted_at.elapsed().as_millis() as u32;
                                // Same ch1+ch3 pairing as the telemetry record: the
                                // count byte@47 is the per-connection NetworkTracer
                                // capability (1 on ch3, 0 on ch1).
                                let ch3_payload=ch3_stats_e501_payload(ms, ms, ms, ms, 0, 0x01);
                                let ch1_payload=ch3_stats_e501_payload(ms, ms, ms, ms, 0, 0x00);
                                sender.send(4,1,&ch1_payload).await.map_err(|_| "ch3-e501-send-failed")?;
                                sender.send(4,3,&ch3_payload).await.map_err(|_| "ch3-e501-send-failed")?;
                                e501_sent+=1;
                            }
                        }
                        let (physics_frame,character_contacts) = {
                            let mut output=physics_output.lock().map_err(|_| "physics-output-unavailable")?;
                            // The character goes out at the PhysicsSenderS2 rate too: a
                            // real client walking (Sober, observer place, 8 Dec 2026)
                            // updated the server's view of its root every 4-6 server
                            // frames. Frames stepped in between are coalesced into the
                            // newest one, which keeps a one-step Humanoid state.
                            let due=output.latest.is_some() && character_send_rate.ready(accepted_at.elapsed().as_secs_f64());
                            let mut frame=if due {output.latest.take()} else {None};
                            // A still character sleeps like any assembly: a few sends
                            // after it stops, then nothing until it moves (a real
                            // client's idle character sends nothing).
                            if let Some((f,_))=frame.as_ref() {
                                let woken=f.pivoted || f.passed_state.is_some()
                                    || character_sent_state!=Some(f.humanoid_state);
                                if !character_sleep.due(crate::send_sleep::Pose{position:f.position,rotation:f.rotation,
                                    linear:f.velocity,angular:[0.;3]},woken) {
                                    frame=None;
                                    physics_sleeping_frames+=1;
                                } else {
                                    character_sent_state=Some(f.humanoid_state);
                                }
                            }
                            (frame,std::mem::take(&mut output.contacts))
                        };
                        if let Some((frame,produced_at))=physics_frame {
                            if produced_at.elapsed()>Duration::from_millis(250) {
                                physics_stale_frames+=1;
                            } else if outbound_plan(crate::net_inspector::Category::Movement,&held_out)==Plan::Block {
                                // Frozen or blocked: the local simulation goes on, but
                                // no frame is encoded, so no sequence number is used.
                                crate::net_inspector::note_blocked(1);
                                crate::net_inspector::packet(crate::net_inspector::Dir::Out,133,crate::net_inspector::Category::Movement,0,
                                    Some(crate::net_inspector::Action::Blocked),|| (format!("Character movement update at {} (not sent)",
                                        crate::net_inspector::format_value(&json!({"$vector3":frame.position}),&|_| None,false)),Vec::new()));
                            } else if physics_a1_mode() {
                                // ROVE_PHYSICS_A1: the owned root is replicated on
                                // the ISR (0xa1/ch5) path instead, matching the real
                                // client; suppress the 0x1b/ch6 send entirely.
                                physics_a1_root_frames+=1;
                            } else {
                                physics_sequence=physics_sequence.checked_add(1).ok_or("physics-sequence-overflow")?;
                                let payload=physics_sender::encode_root_frame_with_state(frame.binding.root_part_id,
                                    // Stamped with the frame's own time, as Roblox does, so
                                    // tick-loop jitter does not shift the pose in time.
                                    clock.physics_milliseconds_ago(u64::try_from(produced_at.elapsed().as_nanos()).unwrap_or(u64::MAX))
                                        .map_err(|_| "physics-clock-unavailable")?,
                                    physics_sequence,frame.position,frame.rotation,frame.velocity,frame.wire_humanoid_state())?;
                                if !physics_announced {
                                    let announcement=control_open(physics_sender::APPLICATION,physics_sender::CHANNEL,physics_sender::WIRE_ID)
                                        .map_err(|_| "physics-channel-invalid")?;
                                    sender.send(physics_sender::APPLICATION,CONTROL_CHANNEL,&announcement).await
                                        .map_err(|_| "physics-channel-announcement-failed")?;
                                    physics_announced=true;
                                }
                                physics_send_attempts+=1;
                                let category=crate::net_inspector::Category::Movement;
                                let held=outbound_plan(category,&held_out)==Plan::Hold;
                                record_out(&payload,category,held.then_some(crate::net_inspector::Action::Held),|| format!("Character movement update at {}",
                                    crate::net_inspector::format_value(&json!({"$vector3":frame.position}),&|_| None,false)));
                                if held {
                                    for item in hold_message(&mut held_out,HeldOut::Datagram{wire:physics_sender::WIRE_ID,sequence:physics_sequence,payload}) {
                                        send_held(item,&sender,&connection,&delivery,&mut ping_writer,&mut physics_traffic).await?;
                                    }
                                } else {
                                    connection.send_unreliable(physics_sender::WIRE_ID,physics_sequence,&payload)
                                        .map_err(|_| "physics-send-failed")?;
                                    physics_traffic.sent(payload.len());
                                }
                                physics_send_returns+=1;
                            }
                        }
                        // After the frame that put the character there, as the
                        // real client orders a step's pose before its contacts.
                        for payload in character_contacts {
                            let category=crate::net_inspector::Category::Movement;
                            let plan=outbound_plan(category,&held_out);
                            if plan==Plan::Block {
                                crate::net_inspector::note_blocked(1);
                                record_out(&payload,category,Some(crate::net_inspector::Action::Blocked),|| "Character touch transitions (not sent)".into());
                                continue;
                            }
                            let held=plan==Plan::Hold;
                            record_out(&payload,category,held.then_some(crate::net_inspector::Action::Held),|| "Character touch transitions".into());
                            if held {
                                for item in hold_message(&mut held_out,HeldOut::Reliable{application:4,channel:7,payload}) {
                                    send_held(item,&sender,&connection,&delivery,&mut ping_writer,&mut physics_traffic).await?;
                                }
                            } else {
                                sender.send(4,7,&payload).await.map_err(|_|"character-contact-send-failed")?;
                            }
                            character_contacts_sent+=1;
                        }
                        if let Some(packet)=sync.due(&clock).map_err(|_| "time-sync-clock-failed")? {
                            sync_sequence+=1;
                            connection.send_unreliable(4,sync_sequence,&packet).map_err(|_| "time-sync-send-failed")?;
                            crate::net_inspector::packet(crate::net_inspector::Dir::Out,crate::net_inspector::payload_id(&packet),
                                crate::net_inspector::Category::Connection,packet.len(),None,|| ("Time sync probe".into(),Vec::new()));
                        }
                    }
                    result=readers.join_next(), if !readers.is_empty() => {
                        result.ok_or("reader-task-missing")?.map_err(|_| "reader-task-failed")??;
                    }
                    effect=effects.recv() => match effect.ok_or("world-owner-stopped")? {
                        Effect::Failed(error) => return Err(error),
                        Effect::Pings {items,received_clock_word,..} => {
                            ping_responder.receive_validated_items(&items,received_clock_word,&mut ping_telemetry);
                            ping_writer.flush(&mut ping_responder,&mut ping_telemetry,&sender,&connection).await?;
                        }
                        Effect::Reply { payload,program,.. } => {
                            sender.send(4,1,&payload).await.map_err(|_| "application-reply-send-failed")?;
                            record_out(&payload,crate::net_inspector::Category::Connection,None,|| if program {"Signed program reply".into()} else {"Replication marker reply".into()});
                            if program {sent_programs+=1;} else {sent_markers+=1;}
                        }
                        Effect::PropertyAck { prepared,.. } => {
                            let written=sender.send(4,1,prepared.payload()).await.is_ok();
                            record_out(prepared.payload(),crate::net_inspector::Category::Replication,None,|| "Property acknowledgement".into());
                            property_acks.commit(prepared.id(),written).map_err(|_| "property-acknowledgement-accounting-invalid")?;
                            if !written {return Err("property-acknowledgement-send-failed");}
                        }
                        Effect::Input { actions, camera, clock, tick } => {
                            // A camera-bearing input packet makes the 0.751 server reset the
                            // reliable channel (reason 261) and the join dies within ~0.5 s.
                            // The CFrame encoding itself is NOT the problem: encode_cframe is
                            // byte-exact vs the client (every function — position quantizer,
                            // header, rotation lattice, axis-angle, encode wrapper — verified
                            // against the decompiled 0.751 binary), and a position-only
                            // (identity-rotation) camera is rejected just the same. The real
                            // client (InputReplicator::sendInputs) writes the camera block only
                            // when a per-Replicator runtime flag is set (Replicator+16126 bit0,
                            // populated from the join handshake), which is NOT equivalent to the
                            // negotiated capability bit 48; the server therefore isn't expecting
                            // a camera block from us and parses the `1` marker as frame data.
                            // Camera-less input is accepted and flows normally (verified: 1777
                            // packets over 30 s), so default to omitting the camera. Server-
                            // authority walking needs the camera to resolve MoveAction into a
                            // world direction; re-enabling it (ROVE_INPUT_CAMERA) needs the
                            // server-side camera-enable handshake pinned from a decrypted
                            // real-client capture (blocked on a keylog hook on the real client).
                            let camera=camera.filter(|_| negotiated & crate::input_sender::CAMERA_CAPABILITY != 0 && std::env::var_os("ROVE_INPUT_CAMERA").is_some());
                            let frames=input_schedule.stamp(actions,clock.estimate(Instant::now()),connection.rtt());
                            if let Some(f)=frames.first() {
                                input_last_steps=Some((f.client_step,f.server_step,connection.rtt().as_secs_f64()*1000.0));
                                if let Ok(mut output)=physics_output.lock() {
                                    if output.input_stamps.len()<1024 { output.input_stamps.push((tick,f.server_step)); }
                                    output.input_lead=input_schedule.lead();
                                }
                            }
                            if let Some(payload)=crate::input_sender::packet_with_camera(&frames,camera.as_ref()) {
                            if !input_announced {
                                let announcement=control_open(crate::input_sender::APPLICATION,crate::input_sender::CHANNEL,crate::input_sender::WIRE_ID)
                                    .map_err(|_| "input-channel-invalid")?;
                                sender.send(crate::input_sender::APPLICATION,CONTROL_CHANNEL,&announcement).await
                                    .map_err(|_| "input-channel-announcement-failed")?;
                                input_announced=true;
                            }
                            let category=crate::net_inspector::Category::Movement;
                            let plan=outbound_plan(category,&held_out);
                            if plan==Plan::Block {
                                // Stamped like every tick (the prediction's input history
                                // stays whole); only the send is skipped, before a
                                // sequence number is used.
                                crate::net_inspector::note_blocked(1);
                                record_out(&payload,category,Some(crate::net_inspector::Action::Blocked),|| "Input frame (not sent)".into());
                            } else {
                                input_sequence=input_sequence.checked_add(1).ok_or("input-sequence-overflow")?;
                                let held=plan==Plan::Hold;
                                record_out(&payload,category,held.then_some(crate::net_inspector::Action::Held),|| format!("Input frame ({} frames)",frames.len()));
                                if held {
                                    for item in hold_message(&mut held_out,HeldOut::Datagram{wire:crate::input_sender::WIRE_ID,sequence:input_sequence,payload}) {
                                        send_held(item,&sender,&connection,&delivery,&mut ping_writer,&mut physics_traffic).await?;
                                    }
                                } else {
                                    connection.send_unreliable(crate::input_sender::WIRE_ID,input_sequence,&payload)
                                        .map_err(|_| "input-send-failed")?;
                                }
                                input_packets_sent+=1;
                            }
                            }
                        }
                        Effect::Focus { payload } => {
                            sender.send(4,1,&payload).await.map_err(|_| "focus-send-failed")?;
                            record_out(&payload,crate::net_inspector::Category::Replication,None,|| match payload.get(1) {
                                Some(28) => "Streaming capacity".into(),
                                Some(25) => "Stream prefetch".into(),
                                Some(14) => "Region removal".into(),
                                _ => "Replication focus".into(),
                            });
                        }
                        Effect::StreamingReady { payload,.. } => {
                            sender.send(4,1,&payload).await.map_err(|_| "streaming-resume-send-failed")?;
                            record_out(&payload,crate::net_inspector::Category::Replication,None,|| "Streaming resume".into());
                            streaming_ready_sent+=1;
                        }
                        Effect::OwnedParts {records,step,remote_step,contacts,prepared_at,adaptive,..} => {
                            if !records.is_empty() { owned_part_pv_adaptive=adaptive; }
                            for outcome in delivery.drain() {
                                match outcome {
                                    rove_client_core::transport::delivery::Delivery::Acknowledged(step)=>isr_clock.acknowledged(step),
                                    rove_client_core::transport::delivery::Delivery::Lost(_)=>isr_clock.lost(),
                                }
                            }
                            if let Some(remote_step)=remote_step {isr_clock.observe_remote(remote_step);}
                            let offset=isr_clock.update(step)?;
                            // Keep physical poses and their contact transitions in
                            // one ordered bounded effect. Dropping/coalescing only
                            // one side would lose or invent begin/end history.
                            if (!records.is_empty() || !contacts.is_empty())
                                && prepared_at.elapsed()>Duration::from_millis(250) {return Err("owned-physics-output-stale");}
                            // Enable uploads now that the ISR wire format
                            // decodes cleanly; the server acks motion via
                            // received_property_changes / position updates.
                            let _ = send_owned_parts;
                            let category=crate::net_inspector::Category::Physics;
                            let blocked=crate::net_inspector::blocks(category);
                            if blocked && (!records.is_empty() || !contacts.is_empty()) {
                                crate::net_inspector::note_blocked(1);
                                crate::net_inspector::packet(crate::net_inspector::Dir::Out,161,category,0,Some(crate::net_inspector::Action::Blocked),
                                    || (format!("Owned-part physics ({} parts, not sent)",records.len()),Vec::new()));
                            }
                            for batch in records.chunks(8).filter(|_| !blocked) {
                                let payload=crate::isr_sender::packet_with_offset(step,batch,offset)?;
                                if !owned_part_announced {
                                    let announcement=control_open(crate::isr_sender::APPLICATION,crate::isr_sender::CHANNEL,crate::isr_sender::WIRE_ID)
                                        .map_err(|_| "isr-channel-invalid")?;
                                    sender.send(crate::isr_sender::APPLICATION,CONTROL_CHANNEL,&announcement).await
                                        .map_err(|_| "isr-channel-announcement-failed")?;
                                    owned_part_announced=true;
                                }
                                let sequence=owned_part_packets_sent.checked_add(1).ok_or("isr-sequence-overflow")?;
                                let held=crate::net_inspector::must_hold(category,&held_out);
                                record_out(&payload,category,held.then_some(crate::net_inspector::Action::Held),|| format!("Owned-part physics ({} parts)",batch.len()));
                                if held {
                                    for item in hold_message(&mut held_out,HeldOut::Tracked{wire:crate::isr_sender::WIRE_ID,sequence,payload,step}) {
                                        send_held(item,&sender,&connection,&delivery,&mut ping_writer,&mut physics_traffic).await?;
                                    }
                                } else {
                                    connection.send_tracked(&delivery,
                                        crate::isr_sender::WIRE_ID,sequence,&payload,step)?;
                                    physics_traffic.sent(payload.len());
                                }
                                owned_part_packets_sent=sequence;owned_part_records_sent+=batch.len() as u64;
                            }
                            for payload in contacts.into_iter().filter(|_| !blocked) {
                                let held=crate::net_inspector::must_hold(category,&held_out);
                                record_out(&payload,category,held.then_some(crate::net_inspector::Action::Held),|| "Owned-part touch transitions".into());
                                if held {
                                    for item in hold_message(&mut held_out,HeldOut::Reliable{application:4,channel:7,payload}) {
                                        send_held(item,&sender,&connection,&delivery,&mut ping_writer,&mut physics_traffic).await?;
                                    }
                                } else {
                                    sender.send(4,7,&payload).await.map_err(|_|"physics-contact-send-failed")?;
                                    physics_traffic.sent(payload.len());
                                }
                                physics_contacts_sent+=1;
                            }
                        }
                        Effect::RpcOutbound { payloads,callback_outcomes:outcomes,pending_report,.. } => {
                            callback_outcomes=outcomes;
                            pending_rpc_report=pending_report;
                            for packet in payloads {
                                // Blocks were applied on the world thread before these
                                // were encoded; here they can only be held.
                                let held=crate::net_inspector::must_hold(packet.category,&held_out);
                                {
                                    let kind=packet.kind; let category=packet.category; let summary=packet.summary.clone();
                                    record_out(&packet.payload,category,held.then_some(crate::net_inspector::Action::Held),|| summary.unwrap_or_else(|| match kind {
                                        RpcOutboundKind::ClientReply => "RemoteFunction reply".into(),
                                        RpcOutboundKind::ServerEvent => "Client event".into(),
                                        RpcOutboundKind::ServerCall => "RemoteFunction call".into(),
                                        RpcOutboundKind::TouchContact => "Touch requests".into(),
                                    }));
                                }
                                let item=match packet.channel {
                                    1 | 7 => HeldOut::Reliable{application:4,channel:u32::from(packet.channel),payload:packet.payload},
                                    3 => HeldOut::Unreliable{payload:packet.payload},
                                    _ => return Err("remote-rpc-channel-invalid"),
                                };
                                if held {
                                    for item in hold_message(&mut held_out,item) {
                                        send_held(item,&sender,&connection,&delivery,&mut ping_writer,&mut physics_traffic).await?;
                                    }
                                } else {
                                    let bytes=item.physics_bytes();
                                    match item {
                                        HeldOut::Reliable{channel,payload,..} => sender.send(4,channel,&payload).await.map_err(|_| "remote-rpc-send-failed")?,
                                        HeldOut::Unreliable{payload} => ping_writer.send_unreliable(&sender,&connection,&payload).await?,
                                        _ => return Err("remote-rpc-channel-invalid"),
                                    }
                                    physics_traffic.sent(bytes);
                                }
                                match packet.kind {
                                    RpcOutboundKind::ClientReply => remote_client_replies_sent+=1,
                                    RpcOutboundKind::ServerEvent => {
                                        remote_server_events_sent+=1;
                                        unreliable_remote_server_events_sent+=u64::from(packet.channel==3);
                                    }
                                    RpcOutboundKind::ServerCall => remote_server_calls_sent+=1,
                                    RpcOutboundKind::TouchContact => script_contacts_sent+=1,
                                }
                            }
                        }
                    },
                    permit=world_tx.reserve(), if pending_world.is_some() => {
                        permit.map_err(|_| "world-owner-stopped")?.send(pending_world.take().unwrap());
                    }
                    message=network_rx.recv(), if pending_world.is_none() => {
                        let message=message.ok_or("network-receiver-stopped")?;
                        if message.channel!=CONTROL_CHANNEL {
                            physics_traffic.receive(message.application,&message.payload);
                        }
                        ping_telemetry.observe_packet(message.application,&message.payload);
                        if message.application==4 && message.payload.first()==Some(&0x1b) && message.payload.len()>=18 {
                            ping_telemetry.observe_packet(4,&message.payload[17..]);
                        }
                        received+=1;last_received=Instant::now();
                        if message.channel==CONTROL_CHANNEL || matches!(message.application,0|6) {
                            let (app,channel)=(message.application,message.channel);
                            crate::net_inspector::packet(crate::net_inspector::Dir::In,crate::net_inspector::payload_id(&message.payload),
                                crate::net_inspector::Category::Connection,message.payload.len(),None,
                                || (if channel==CONTROL_CHANNEL {"Channel control".into()} else {inbound_summary(app,channel,0)},Vec::new()));
                        }
                        if message.channel==CONTROL_CHANNEL {
                            if message.payload.first()==Some(&2) {
                                let (app,channel,wire)=parse_control_open(&message.payload).map_err(|_| "channel-announcement-rejected")?;
                                if channels.len()>=MAX_CHANNELS && !channels.contains_key(&wire) {return Err("unreliable-channel-limit");}
                                if channels.get(&wire).is_some_and(|existing| *existing!=(app,u32::from(channel))) {return Err("unreliable-channel-reassigned");}
                                channels.insert(wire,(app,u32::from(channel)));
                            } else if let Some(reason)=parse_application_close(&message.payload,message.application) {
                                application_close=Some(reason);return Ok(());
                            }
                        } else if message.application==6 {
                            *time_sync_channel_frames.entry(message.channel).or_default()+=1;
                            if matches!(message.channel,1..=3)
                                && sync.receive(&message.payload,&clock,true).map_err(|_| "time-sync-receive-failed")?
                            {
                                if let (Some(runtime),Some(rtt))=(&runtime_rtt,sync.latest_rtt_ms()) { runtime.observe(rtt); }
                            }
                        } else if message.application==0 {
                            if let Some(reason)=parse_application_close(&message.payload,0) {
                                application_close=Some(reason);return Ok(());
                            }
                        } else {
                            pending_world=Some(message);
                        }
                    }
                    datagram=receive_budgeted_datagram(&connection,&budget,ping_clock), if pending_world.is_none() => {
                        let (datagram,received_clock_word,permit)=datagram?;
                        unreliable_packets_received+=1;
                        // A fragmented message is split across several datagrams that share a
                        // (wire_id, sequence) and carry the whole length in `total`. Buffer the
                        // fragments and only route the message once every byte has arrived,
                        // instead of dropping the unreliable stream's fragmented portion.
                        let (wire_id,payload)=if datagram.complete {
                            (datagram.wire_id,datagram.payload)
                        } else {
                            fragmented_datagrams+=1;
                            match datagram_reassembler.push(datagram.wire_id,datagram.sequence,datagram.total,datagram.offset,&datagram.payload) {
                                Some(full)=>{reassembled_datagrams+=1;(datagram.wire_id,full)}
                                None=>continue,
                            }
                        };
                        let Some(&(app,channel))=channels.get(&wire_id) else {unknown_datagrams+=1;continue;};
                        *unreliable_channels_received.entry(format!("{app}:{channel}")).or_default()+=1;
                        ping_telemetry.observe_packet(app,&payload);
                        physics_traffic.receive(app,&payload);
                        if app==4 && payload.first()==Some(&0x1b) && payload.len()>=18 {
                            ping_telemetry.observe_packet(4,&payload[17..]);
                        }
                        received+=1;last_received=Instant::now();
                        if matches!(app,0|6) {
                            crate::net_inspector::packet(crate::net_inspector::Dir::In,crate::net_inspector::payload_id(&payload),
                                crate::net_inspector::Category::Connection,payload.len(),None,
                                || (inbound_summary(app,channel,0),Vec::new()));
                        }
                        if app==6 {
                            *time_sync_channel_frames.entry(channel).or_default()+=1;
                            if matches!(channel,1..=3)
                                && sync.receive(&payload,&clock,true).map_err(|_| "time-sync-receive-failed")?
                            {
                                if let (Some(runtime),Some(rtt))=(&runtime_rtt,sync.latest_rtt_ms()) { runtime.observe(rtt); }
                            }
                        } else if app==0 {
                            continue;
                        } else {
                            pending_world=Some(Incoming {application:app,channel,payload,
                                received_clock_word,_budget:permit});
                        }
                    }

                }
            }
        }.await;
        crate::net_inspector::session_ended();
        let connected_seconds=accepted_at.elapsed().as_secs_f64();
        // A stream read can wake just before the connection-close future.
        // Capture that actual reason before our own shutdown masks it.
        if session_result.is_err() && close.is_none() {
            close=connection.current_close_metadata();
            if close.is_none() {
                if let Ok(meta)=tokio::time::timeout(Duration::from_millis(100),connection.closed()).await {
                    close=Some(connection.current_close_metadata().unwrap_or(meta));
                }
            }
        }
        // Freeze the observation before our own close wakes reliable readers.
        // Shutdown-induced NotConnected is not a peer failure.
        let observed_receive_failure=receive_failure.lock().ok().and_then(|value|value.clone());
        // When the server ends the session, its reason (a game's Kick message)
        // can still be queued here or buffered in another channel's stream.
        let mut late_disconnect=pending_world.take().filter(|m| disconnect_frame(m).is_some());
        drop(network_tx);
        let server_ended=session_result.is_err() || close.is_some() || application_close.is_some();
        if server_ended && late_disconnect.is_none() {
            let _=tokio::time::timeout(LATE_FRAME_WAIT+Duration::from_millis(100),async {
                while let Some(message)=network_rx.recv().await {
                    if disconnect_frame(&message).is_some() {
                        late_disconnect=Some(message);
                        break;
                    }
                }
            }).await;
        }
        crate::memory_diagnostics::heap("transport_before_stop");
        stop.store(true,Ordering::Release);
        connection.close(0u32.into(),b"rust session complete"); endpoint.close(0u32.into(),b"rust session complete");
        readers.abort_all(); while readers.join_next().await.is_some() {}
        drain_final_frames(&mut network_rx, &mut late_disconnect);
        drop(network_rx); drop(world_tx);
        let mut report=owner.await.map_err(|_| "world-owner-join-failed")?;
        if report["server_disconnect_notification"].is_null() {
            if let Some(notification)=late_disconnect.as_ref().and_then(|m| decode_disconnect_packet(&m.payload).ok()) {
                report["server_disconnect_notification"]=notification;
            }
        }
        // A worker can finish validating its last frame while shutdown starts.
        // Account for those requests without sending after the socket is closed.
        while let Ok(effect)=effects.try_recv() {
            if let Effect::Pings {items,received_clock_word,..}=effect {
                ping_responder.receive_validated_items(&items,received_clock_word,&mut ping_telemetry);
            }
        }
        let committed_ping_requests=report["application_ping_requests_received"].clone();
        live_ping::append_report(&mut report,&ping_responder,&ping_telemetry);
        report["property_acknowledgments"]=property_acks.report();
        report["application_ping_requests_committed_by_world"]=committed_ping_requests;
        report["application_ping_accounting_complete"]=json!(
            report["application_ping_accounting_complete"]==true &&
            report["application_ping_requests_received"]==report["application_ping_requests_committed_by_world"]
        );
        let _=tokio::time::timeout(Duration::from_millis(500),endpoint.wait_idle()).await;
        let stats=socket.stats();
        let completed=(duration_reached || user_left || teleporting) && session_result.is_ok() && report["ok"]==true;
        report["ok"]=json!(completed);
        if let Err(error)=session_result {
            report["transport_error"]=json!(error);
            if report["error"].is_null() { report["error"]=json!(error); }
        }
        report["runtime"]=json!("rust_live_received_world"); report["live_game_session"]=json!(true);
        report["python_processes"]=json!(0);report["game_scripts_executed"]=json!(0);
        report["full_client_implemented"]=json!(false);
        report["game_authentication_attempted"]=json!(login_sent>0);report["login_packets_sent"]=json!(login_sent);
        report["client_environment_responses_sent"]=json!(sent_programs);report["replication_markers_acknowledged"]=json!(sent_markers);
        report["streaming_ready_sent"]=json!(streaming_ready_sent);
        report["remote_client_replies_sent"]=json!(remote_client_replies_sent);
        report["remote_server_events_sent"]=json!(remote_server_events_sent);
        report["unreliable_remote_server_events_sent"]=json!(unreliable_remote_server_events_sent);
        report["remote_server_calls_sent"]=json!(remote_server_calls_sent);
        report["script_contacts_sent"]=json!(script_contacts_sent);
        report["physics_contact_packets_sent"]=json!(physics_contacts_sent);
        report["character_contact_packets_sent"]=json!(character_contacts_sent);
        let mut physics=report["local_prediction"].clone();
        physics["enabled"]=json!(physics_enabled);
        physics["error"]=report["physics_error"].clone();
        physics["last_warning"]=report["last_physics_warning"].clone();
        physics["warnings"]=report["physics_warnings"].clone();
        physics["network_send_attempt_count"]=json!(physics_send_attempts);
        physics["client_send_return_count"]=json!(physics_send_returns);
        report["input_packets_sent"]=json!(input_packets_sent);
        report["reliable_heartbeats_sent"]=json!(reliable_heartbeats_sent);
        report["ch3_telemetry_sent"]=json!(telemetry_sent);
        report["ch3_e501_sent"]=json!(e501_sent);
        report["ch10_keepalives_sent"]=json!(ch10_sent);
        if hb_dt_n>0 {
            let mean=hb_dt_sum/(hb_dt_n as f64);
            let stdev=((hb_dt_sumsq/(hb_dt_n as f64))-mean*mean).max(0.0).sqrt();
            let mut step_hist: Vec<(u64,u64)>=hb_step_deltas.into_iter().collect();
            step_hist.sort_by_key(|(_,c)| std::cmp::Reverse(*c));
            report["reliable_heartbeat_cadence"]=json!({
                "samples": hb_dt_n,
                "dt_mean_ms": mean,
                "dt_stdev_ms": stdev,
                "dt_buckets_le": {"20":hb_dt_buckets[0],"40":hb_dt_buckets[1],"60":hb_dt_buckets[2],
                    "80":hb_dt_buckets[3],"100":hb_dt_buckets[4],"150":hb_dt_buckets[5],
                    "250":hb_dt_buckets[6],"500":hb_dt_buckets[7],"inf":hb_dt_buckets[8]},
                "step_delta_distinct": step_hist.len(),
                "step_delta_top": step_hist.iter().take(8).map(|(k,v)| json!([k,v])).collect::<Vec<_>>(),
            });
        }
        report["client_pings_sent"]=json!(client_pings_sent);
        report["client_ping_enabled"]=json!(client_ping_enabled);
        report["input_lead_steps"]=json!(input_schedule.lead());
        report["input_last_steps"]=json!(input_last_steps);
        physics["stale_frames_dropped"]=json!(physics_stale_frames);
        physics["sleeping_frames_skipped"]=json!(physics_sleeping_frames);
        physics["application"]=json!(physics_sender::APPLICATION);
        physics["channel"]=json!(physics_sender::CHANNEL);
        physics["rotation_mode"]=json!("identity_selector");
        // Physics-channel parity mode: the real client sends the owned root as
        // 0xa1 on ch5 (never ch6); ROVE_PHYSICS_A1 matches that.
        physics["physics_mode"]=json!(if physics_a1_mode() { "a1_ch5" } else { "legacy_1b_ch6" });
        physics["a1_root_frames"]=json!(physics_a1_root_frames);
        if let Ok(output)=physics_output.lock() {
            physics["frames_produced"]=json!(output.produced);
            physics["frames_coalesced"]=json!(output.coalesced);
        }
        report["character_physics"]=physics;
        report["owned_part_physics"]["records_sent"]=json!(owned_part_records_sent);
        report["owned_part_physics"]["wire_format"]=json!(
            if owned_part_pv_adaptive { "isr_adaptive_pv" } else { "isr_legacy_pv" }
        );
        report["owned_part_physics"]["application"]=json!(crate::isr_sender::APPLICATION);
        report["owned_part_physics"]["channel"]=json!(crate::isr_sender::CHANNEL);
        report["owned_part_physics"]["clock"]=report["owned_part_clock"].clone();
        report["owned_part_physics"]["remote_clock_offset"]=json!(isr_clock.offset);
        report["owned_part_physics"]["clock_estimator"]=isr_clock.report();
        report["owned_part_physics"]["delivery"]=delivery.report();
        report["owned_part_physics"]["packets_sent"]=json!(owned_part_packets_sent);
        report["owned_part_physics"]["stale_records_dropped"]=json!(0);
        if physics_output.lock().is_ok() {
            report["owned_part_physics"]["queue_policy"]=json!("bounded_ordered_physical_batches");
        }
        report["stage"]=json!(if user_left {"user_left"} else if teleporting {"teleport_requested"} else if completed {"receive_duration_complete"} else {"receive_session_ended"});
        report["stopped_by_user"]=json!(user_left && kicked.is_none() && send_error.is_none());
        if let Some(message)=&kicked {
            report["stage"]=json!("kicked_by_script");
            report["kick_message"]=json!(format!("You were kicked from this experience: {message}"));
        }
        if let Some(message)=&send_error {
            report["stage"]=json!("send_packet_error");
            report["client_disconnect"]=json!({"reason_code":262,"reason":"DisconnectSendPacketError","sender":"SendData","message":message});
        }
        report["stayed_open_for_requested_duration"]=json!(duration_reached);
        if !teleport_failures.is_empty() { report["teleports_refused"]=json!(teleport_failures); }
        report["requested_seconds"]=json!(seconds); report["connected_seconds"]=json!(connected_seconds);
        report["elapsed_seconds"]=json!(started.elapsed().as_secs_f64());report["application_messages_received"]=json!(received);
        report["last_application_message_age_seconds"]=json!(last_received.elapsed().as_secs_f64());
        report["close_kind"]=json!(close.map(|c|c.0));report["close_code"]=json!(close.and_then(|c|c.1));report["application_close"]=json!(application_close);
        report["receive_failure"]=observed_receive_failure.unwrap_or(Value::Null);
        report["transport_driver_notes"]=json!(rove_client_core::transport::take_driver_notes());
        let mut time_sync_report=sync.public_report();
        time_sync_report["channel_frames_received"]=json!(time_sync_channel_frames);
        report["time_sync"]=time_sync_report; report["negotiated_capabilities"]=json!(format!("{negotiated:016x}"));
        report["server_capabilities"]=json!(format!("{server_capabilities:016x}"));
        report["udp_datagrams_sent"]=json!(stats.datagrams_sent);report["udp_datagrams_received"]=json!(stats.datagrams_received);
        report["unreliable_packets_received"]=json!(unreliable_packets_received);
        report["quic_datagram_frames_received"]=json!(connection.quic_connection().stats().frame_rx.datagram);
        report["unreliable_channels_received"]=json!(unreliable_channels_received);
        report["unreliable_channel_mappings"]=json!(channels);
        report["unknown_datagrams"]=json!(unknown_datagrams);report["fragmented_datagrams"]=json!(fragmented_datagrams);
        report["reassembled_datagrams"]=json!(reassembled_datagrams);
        report["peak_kernel_resident_bytes"]=json!(peak_process_rss_bytes().ok());report["resident_end_bytes"]=json!(current_process_rss_bytes().ok());
        if let Some(peak)=report["peak_kernel_resident_bytes"].as_u64() { ram_budget.observe(peak); }
        report["ram_budget_bytes"]=json!(ram_budget.limit_bytes());
        report["ram_buffer_bytes"]=json!(ram_budget.buffer_bytes());
        report["ram_budget_scope"]=json!("client_process");
        report["ram_budget_is_soft"]=json!(true);
        Ok(report)
    })
}

fn parse_application_close(payload: &[u8], application: u8) -> Option<Value> {
    if payload.len() < 10 || payload[0] != 1 || payload[1] < 8 {
        return None;
    }
    Some(
        json!({"application":application,"reason_class":u32::from_be_bytes(payload[2..6].try_into().ok()?),
        "reason_code":u32::from_be_bytes(payload[6..10].try_into().ok()?)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_handshakes_preserve_boundary_and_retry_policy() {
        use TransportError::*;
        for (cause, retry) in [(SessionStatus(403), false), (SessionStatus(503), true),
            (HandshakeTimeout, true), (HandshakePeerClosed, true), (SessionRejected, false),
            (InvalidCertificatePins, false), (InvalidServerCapabilities, false)] {
            let report = handshake_failure(cause, std::time::Duration::from_secs(1));
            assert_eq!(report["connect_retryable"], retry);
            for flag in ["ok","player_spawned","game_authentication_attempted","join_ready_seen"] {
                assert_eq!(report[flag], false);
            }
            assert!(report["error"].as_str().unwrap().contains("before replication"));
        }
    }
    #[test]
    fn physics_traffic_measures_only_physics_payloads() {
        let mut meter = PhysicsTraffic::default();
        let start = Instant::now();
        assert_eq!(meter.meter.sample(start, 0, 0), None);
        meter.receive(4, &[133; 500]);
        meter.receive(4, &[134; 100]);
        let mut wrapped = [0; 400];
        wrapped[0] = 27;
        wrapped[17] = 231;
        meter.receive(4, &wrapped);
        meter.receive(6, &wrapped);
        meter.receive(4, &[129; 1024]);
        let packets = [
            HeldOut::Datagram { wire: physics_sender::WIRE_ID, sequence: 1, payload: vec![0; 200] },
            HeldOut::Tracked { wire: crate::isr_sender::WIRE_ID, sequence: 2, step: 1, payload: vec![0; 250] },
            HeldOut::Reliable { application: 4, channel: 7, payload: vec![0; 50] },
            HeldOut::Datagram { wire: crate::input_sender::WIRE_ID, sequence: 1, payload: vec![0; 100] },
            HeldOut::Unreliable { payload: vec![0; 100] },
        ];
        assert_eq!(meter.sent, 0);
        for item in packets {
            meter.sent(item.physics_bytes());
        }
        assert_eq!(meter.meter.sample(start + Duration::from_secs(1), meter.received, meter.sent), Some((1., 0.5)));
        assert_eq!(meter.meter.sample(start + Duration::from_secs(2), meter.received, meter.sent), Some((0.5, 0.25)));
    }

    fn owned_world() -> ReceivedWorld {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![ClassDesc {
                id: 0,
                name: "Part".into(),
                properties: vec![0],
                events: vec![],
                isr_properties: vec![],
                unknown_u16: 0,
            }],
            properties: vec![PropertyDesc {
                id: 0,
                class: 0,
                name: "Transparency".into(),
                type_id: 11,
                enum_id: None,
                lr_type: None,
            }],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 1,
            decoded_bytes: 0,
        };
        ReceivedWorld::with_core(SessionCore::with_schema(schema, 8, 65536).unwrap(), 42).unwrap()
    }
    #[test]
    fn live_owner_keeps_received_properties_and_releases_consumed_receipts() {
        let mut state = owned_world();
        state.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        let mut create = vec![131, 2, 1];
        create.extend(7u32.to_le_bytes());
        create.extend(0u16.to_le_bytes());
        create.push(0);
        create.extend(0.25f32.to_le_bytes());
        create.extend([255, 255, 0, 0]);
        state.ingest(&create).unwrap();
        assert_eq!(
            state
                .core
                .world_view()
                .unwrap()
                .get_property("1:7", "Transparency"),
            Some(json!(0.25))
        );
        assert_eq!(state.core.journal_stats().records, 0);
        state.ingest(&[131, 1, 1, 7, 0, 0, 0, 0]).unwrap();
        assert_eq!(state.core.world_view().unwrap().node_count(), 0);
        assert_eq!(state.summary()["player_spawned"], false);
    }
    #[test]
    fn marker_replies_wait_for_valid_committed_initial_world_tag() {
        let mut state = owned_world();
        assert!(state.marker(&[132, 1, 2, 3, 4]).is_err());
        state.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        assert!(state.marker(&[132, 1, 2, 3, 4]).unwrap().is_empty());
        let tag = [131, 16, 13, 0, 0, 0, 0];
        assert!(state.ingest(&tag[..6]).is_err());
        assert!(!state.initial_tag);
        assert_eq!(state.markers.len(), 1);
        assert_eq!(
            state.ingest(&tag).unwrap(),
            vec![vec![131, 4, 1, 2, 3, 4, 0]]
        );
        assert_eq!(state.markers.len(), 0);
    }
    #[test]
    fn ping_counts_validate_the_entire_packet_without_manufacturing_replies() {
        let mut payload = vec![131, 5, 0];
        payload.extend([0; 20]);
        payload.extend([0, 0]);
        let counts = PingCounts::from_packet(&payload).unwrap();
        assert_eq!(counts.requests, 1);
        assert_eq!(counts.responses, 0);
        for end in 0..payload.len() {
            assert!(PingCounts::from_packet(&payload[..end]).is_err());
        }
        payload.push(9);
        assert!(PingCounts::from_packet(&payload).is_err());
        let mut state = ReceivedWorld::new(42).unwrap();
        state.pings = counts;
        assert_eq!(state.summary()["application_ping_replies_sent"], 0);
        assert_eq!(
            state.summary()["application_ping_missing_providers"],
            json!(["rust_session_integrity"])
        );
    }
    #[test]
    fn close_report_contains_only_numeric_reason_fields() {
        let mut payload = vec![1, 8];
        payload.extend(12u32.to_be_bytes());
        payload.extend(34u32.to_be_bytes());
        payload.extend(b"private peer reason");
        let result = parse_application_close(&payload, 4).unwrap();
        assert_eq!(
            result,
            json!({"application":4,"reason_class":12,"reason_code":34})
        );
        for end in 0..10 {
            assert!(parse_application_close(&payload[..end], 4).is_none());
        }
    }
    #[test]
    fn receive_failure_report_retains_channel_and_numeric_reset_code() {
        let report = receive_failure_metadata(4, 3, &TransportError::StreamReset { code: 17 });
        assert_eq!(
            report,
            json!({"application":4,"channel":3,"kind":"peer_stream_reset","code":17})
        );
        assert_eq!(
            receive_failure_metadata(6, 1, &TransportError::StreamNotConnected)["kind"],
            "stream_not_connected"
        );
    }
    #[test]
    fn invalid_session_options_fail_before_credentials_or_network() {
        let issued = crate::allocation::test_issued_allocation();
        assert!(run(&issued, 0).is_err());
        assert!(run(&issued, 3601).is_err());
    }

    #[test]
    fn live_owner_offers_implemented_range_without_changing_issued_credentials() {
        let issued = crate::allocation::test_issued_allocation();
        let transport = live_transport_allocation(&issued).unwrap();
        assert_eq!(
            transport.capabilities,
            BYTECODE_RANGE_CAPABILITY | crate::input_sender::CAMERA_CAPABILITY
        );
        assert_eq!(issued.capabilities, 0);
        assert_eq!(Some(transport.endpoint), issued.endpoint);
        assert_eq!(Some(transport.backend), issued.backend);
        assert_eq!(Some(&transport.token), issued.token());
        assert_eq!(transport.certificate_sha256, issued.certificate_sha256);
    }

    #[test]
    fn timestamped_physics_decodes_root_frames_isolated_parts_and_remote_world_poses() {
        let cases: Value =
            serde_json::from_str(include_str!("../tests/fixtures/physics-root-frames.json"))
                .unwrap();
        for case in cases.as_array().unwrap() {
            let hex = case["hex"].as_str().unwrap();
            let raw: Vec<u8> = hex
                .as_bytes()
                .chunks_exact(2)
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect();
            let mut state = owned_world();
            state.route_packet(4, 6, &raw).unwrap();
            assert_eq!(state.received_timestamped_packets, 1);
            assert_eq!(
                state.last_remote_physics_timestamp_ms,
                Some(case["timestamp_ms"].as_u64().unwrap())
            );
            assert_eq!(state.received_physics_packets, 1);
            assert_eq!(state.received_physics_roots, 1);
            let decoded = decode_received_physics_packet(&raw[17..]).unwrap();
            assert!(!decoded.stopped_at_complex_subtree);
            assert_eq!(decoded.roots.len(), 1);
            let root = &decoded.roots[0];
            let expected_root = case["root"].as_u64().unwrap();
            assert_eq!(
                root.guid,
                ((expected_root >> 32) as u32, expected_root as u32)
            );
            for axis in 0..3 {
                assert!(
                    (root.position[axis] - case["position"][axis].as_f64().unwrap()).abs() < 0.05
                );
                assert!(
                    (root.linear_velocity[axis] - case["velocity"][axis].as_f64().unwrap()).abs()
                        < 0.05
                );
            }
        }

        // Rotated character root + multi-part isolated batch + complex multi-motor truncation.
        let angle = std::f64::consts::FRAC_PI_3;
        let rotation = [
            angle.cos(),
            0.0,
            angle.sin(),
            0.0,
            1.0,
            0.0,
            -angle.sin(),
            0.0,
            angle.cos(),
        ];
        let rotated_wire = physics_sender::encode_root_frame_with_rotation(
            (1u64 << 32) | 9,
            777_000,
            4,
            [12.5, 64.0, -32.25],
            rotation,
            [4.0, 0.0, -8.0],
            true,
        )
        .unwrap();
        let rotated = decode_received_physics_packet(&rotated_wire[17..]).unwrap();
        assert_eq!(rotated.roots.len(), 1);
        assert_eq!(rotated.roots[0].humanoid_state, 8);
        assert!(!rotated.roots[0].isolated);
        for i in 0..9 {
            assert!((rotated.roots[0].rotation[i] - rotation[i]).abs() < 0.002);
        }

        let batch = vec![
            crate::owned_part_poses::PartFrame {
                id: (1u64 << 32) | 7,
                position: [10.0, 20.0, 30.0],
                rotation,
                linear: [1.0, -2.0, 0.5],
                angular: [0.0, 3.0, 0.0],
            },
            crate::owned_part_poses::PartFrame {
                id: (2u64 << 32) | 11,
                position: [-256.0, 4.0, 512.0],
                rotation: physics_sender::IDENTITY,
                linear: [0.0, 0.0, 0.0],
                angular: [0.0, 0.0, 0.0],
            },
        ];
        let mut batch_wire = physics_sender::encode_owned_parts(888_123, 9, &batch).unwrap();
        // Replace final 0 root-terminator with a multi-motor root followed by arbitrary motor bits:
        batch_wire.pop();
        batch_wire.extend_from_slice(&[1, 99, 0, 0, 0, 0, 1, 8, 5, 0xde, 0xad, 0xbe, 0xef]);

        let mut world = owned_world();
        world.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        let mut create = vec![131, 2, 1];
        create.extend(7u32.to_le_bytes());
        create.extend(0u16.to_le_bytes());
        create.push(0);
        create.extend(0.5f32.to_le_bytes());
        create.extend([255, 255, 0, 0]);
        world.ingest(&create).unwrap();

        world.route_packet(4, 2, &batch_wire).unwrap();
        world.route_packet(4, 2, &[0x1b, 1, 2, 3]).unwrap();
        world.route_packet(4, 6, &[0x85, 1, 2]).unwrap();
        let summary = world.summary();
        assert_eq!(summary["received_timestamped_packets"], 1);
        assert_eq!(summary["last_remote_physics_timestamp_ms"], 888_123);
        assert_eq!(summary["received_physics_packets"], 1);
        assert_eq!(summary["received_physics_roots"], 2);
        assert_eq!(summary["received_physics"]["complex_subtrees_skipped"], 1);
        assert_eq!(
            summary["received_physics"]["remote_world_roots_observed"],
            1
        );
        assert_eq!(summary["received_physics"]["tracked_remote_roots"], 1);
        assert_eq!(
            summary["received_physics"]["latest_remote_roots"]["1:7"]["remote_timestamp_ms"],
            888_123
        );
        assert_eq!(summary["malformed_aux_packets"], 2);
        assert_eq!(summary["unhandled_game_packets"], json!({}));
    }

    #[test]
    fn touch_transition_batches_decode_bare_and_timestamp_wrapped_frames() {
        let mut world = owned_world();
        // Server->client touches use id 134|189 (decode_received_touches_packet);
        // the client->server send id is 233 (contact_batch). These are receive
        // inputs, so re-stamp the leading id to the received-touch id 134.
        let mut bare = contact_batch(&[((1, 7), (1, 8), true), ((1, 9), (2, 3), false)]).unwrap();
        bare[0] = 134;
        let mut compound = rove_client_core::replication_out::contact_step_batch(&[
            ((1, 7), (1, 8), true),
            ((1, 7), (1, 8), false),
        ])
        .unwrap();
        compound[0] = 134;
        let mut wrapped = vec![0x1b];
        wrapped.extend_from_slice(&45_678u64.to_le_bytes());
        wrapped.extend_from_slice(&2u64.to_le_bytes());
        wrapped.extend_from_slice(&compound);

        world.route_packet(4, 7, &bare).unwrap();
        world.route_packet(4, 7, &wrapped).unwrap();
        // Malformed touch packets: duplicate participant and invalid state > 4.
        world
            .route_packet(4, 7, &[134, 1, 7, 0, 0, 0, 1, 7, 0, 0, 0, 0, 0])
            .unwrap();
        world
            .route_packet(4, 7, &[134, 1, 7, 0, 0, 0, 1, 8, 0, 0, 0, 9, 0])
            .unwrap();

        let summary = world.summary();
        assert_eq!(summary["received_touch_packets"], 2);
        assert_eq!(summary["received_touch_transitions"], 3);
        assert_eq!(summary["received_timestamped_packets"], 1);
        assert_eq!(summary["last_remote_physics_timestamp_ms"], 45_678);
        assert_eq!(summary["malformed_aux_packets"], 2);
        assert_eq!(summary["unhandled_game_packets"], json!({}));
    }

    #[test]
    fn disconnect_and_cluster_packets_record_structured_telemetry() {
        let mut world = owned_world();
        world.route_packet(4, 1, &[21]).unwrap();
        assert_eq!(
            world.summary()["server_disconnect_notification"],
            json!({
                "packet_id": 21,
                "kind": "disconnection_notification",
                "reason_code": null,
                "reason": null,
            })
        );

        world.route_packet(4, 1, &[22]).unwrap();
        assert_eq!(
            world.summary()["server_disconnect_notification"],
            json!({
                "packet_id": 22,
                "kind": "connection_lost",
                "reason_code": null,
                "reason": null,
            })
        );

        world.route_packet(4, 1, &[142]).unwrap();
        assert_eq!(
            world.summary()["server_disconnect_notification"],
            json!({
                "packet_id": 142,
                "kind": "protocol_mismatch",
                "reason_code": 259,
                "reason": null,
            })
        );

        world.route_packet(4, 1, &[146, 0]).unwrap();
        assert_eq!(world.summary()["placeid_verified"], false);
        assert_eq!(
            world.summary()["server_disconnect_notification"],
            json!({
                "packet_id": 146,
                "kind": "placeid_verification_failed",
                "reason_code": 263,
                "reason": null,
            })
        );

        let mut kick = vec![152];
        let msg = b"Kicked by moderator";
        let extra = br#"{"moderator":"auto"}"#;
        kick.extend_from_slice(&(msg.len() as u32).to_le_bytes());
        kick.extend_from_slice(msg);
        kick.extend_from_slice(&(extra.len() as u32).to_le_bytes());
        kick.extend_from_slice(extra);
        world.route_packet(4, 1, &kick).unwrap();

        // ID_CLUSTER (141 / 0x8D): non-streaming and streaming (sub_id=5) Terrain voxel packets.
        let zstd_stub = [0x28u8, 0xb5, 0x2f, 0xfd, 0x00, 0x00, 0x01, 0x00, 0x00];
        let mut cluster_std = vec![141, 1];
        cluster_std.extend_from_slice(&10u32.to_le_bytes());
        cluster_std.extend_from_slice(&(zstd_stub.len() as u32).to_le_bytes());
        cluster_std.extend_from_slice(&512u32.to_le_bytes());
        cluster_std.extend_from_slice(&zstd_stub);

        let mut cluster_stream = vec![141, 1];
        cluster_stream.extend_from_slice(&10u32.to_le_bytes());
        cluster_stream.push(5); // streaming sub_id == 5
        cluster_stream.extend_from_slice(&(-7i32).to_le_bytes());
        cluster_stream.extend_from_slice(&(zstd_stub.len() as u32).to_le_bytes());
        cluster_stream.extend_from_slice(&1024u32.to_le_bytes());
        cluster_stream.extend_from_slice(&zstd_stub);

        world.route_packet(4, 1, &cluster_std).unwrap();
        world.route_packet(4, 2, &cluster_stream).unwrap();

        let summary = world.summary();
        assert_eq!(
            summary["server_disconnect_notification"],
            json!({
                "packet_id": 152,
                "kind": "server_kick",
                "reason_code": 267,
                "reason": "Kicked by moderator",
                "extra": r#"{"moderator":"auto"}"#,
            })
        );
        assert_eq!(summary["received_cluster_packets"], 2);
        assert_eq!(
            summary["received_cluster_bytes"],
            (cluster_std.len() + cluster_stream.len()) as u64
        );
        assert_eq!(summary["received_cluster_uncompressed_bytes"], 1536);
        assert_eq!(summary["handled_auxiliary_packets"]["cluster"], 2);
        assert_eq!(
            summary["handled_auxiliary_packets"]["disconnection_notification"],
            1
        );
        assert_eq!(summary["handled_auxiliary_packets"]["connection_lost"], 1);
        assert_eq!(summary["handled_auxiliary_packets"]["protocol_mismatch"], 1);
        assert_eq!(
            summary["handled_auxiliary_packets"]["placeid_verification"],
            1
        );
        assert_eq!(summary["handled_auxiliary_packets"]["server_kick"], 1);
        assert_eq!(summary["unhandled_game_packets"], json!({}));
    }

    #[test]
    fn destroy_instance_isr_timestamp_and_stream_pin_items_update_session_state() {
        let mut world = owned_world();
        world.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        for id in [7u32, 8u32] {
            let mut create = vec![131, 2, 1];
            create.extend_from_slice(&id.to_le_bytes());
            create.extend_from_slice(&0u16.to_le_bytes());
            create.extend_from_slice(&[255, 255, 0, 0]);
            world.ingest(&create).unwrap();
        }
        assert_eq!(world.core.world_view().unwrap().node_count(), 2);

        // Item 35 (ISRTimestampItem), Item 37 (StreamPinDataItem with count=0 + region + pin),
        // and Item 27 (DestroyInstanceItem batch removing 1:7 and 1:8).
        let mut pkt = vec![131];
        pkt.push(35);
        pkt.extend_from_slice(&4200i32.to_le_bytes());
        pkt.push(37);
        pkt.extend_from_slice(&0u32.to_le_bytes()); // 0 inline instances
        pkt.extend_from_slice(&[0x00, 0x00, 2, 3, (-4i8) as u8]); // absolute i8 region (2, 3, -4)
        pkt.push(1);
        pkt.extend_from_slice(&7u32.to_le_bytes());
        pkt.extend_from_slice(&99i32.to_le_bytes());
        pkt.push(1); // pinned = true
        pkt.push(27);
        pkt.extend_from_slice(&2u32.to_le_bytes());
        pkt.push(1);
        pkt.extend_from_slice(&7u32.to_le_bytes());
        pkt.push(1);
        pkt.extend_from_slice(&8u32.to_le_bytes());
        pkt.push(0); // End Item

        world.ingest(&pkt).unwrap();
        assert_eq!(world.core.world_view().unwrap().node_count(), 0);
        let summary = world.summary();
        assert_eq!(summary["isr_timestamp_items_received"], 1);
        assert_eq!(summary["last_isr_timestamp_step"], 4200);
        assert_eq!(summary["stream_pin_items_received"], 1);
        assert_eq!(summary["unconsumed_receipts"]["streaming_regions"], 1);
        assert_eq!(summary["destroy_instance_batches_received"], 1);
        assert_eq!(summary["destroyed_instances_received"], 2);
        assert!(world.pending_focus.is_some());
    }

    #[test]
    fn idle_worker_detects_vm_failure_without_another_world_packet() {
        failed_vm_worker(false);
    }

    #[test]
    fn final_drain_closes_input_and_retains_only_first_disconnect() {
        let (tx, mut rx) = mpsc::channel(4);
        let budget = Arc::new(Semaphore::new(4));
        let frame = |kind| Incoming {
            application: 4, channel: 1, payload: vec![kind], received_clock_word: 0,
            _budget: budget.clone().try_acquire_owned().unwrap(),
        };
        for kind in [129, 152, 21, 129] {
            tx.try_send(frame(kind)).unwrap();
        }
        let mut reason = None;
        drain_final_frames(&mut rx, &mut reason);
        assert!(tx.is_closed());
        assert!(rx.is_empty());
        assert_eq!(budget.available_permits(), 3);
        assert_eq!(reason.unwrap().payload, [152]);
        assert_eq!(budget.available_permits(), 4);
    }

    #[test]
    fn busy_worker_reports_vm_failure_and_preserves_queued_disconnect() {
        failed_vm_worker(true);
    }

    fn failed_vm_worker(backlog: bool) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let trust = PublicTrust::from_files(
            &root.join("inputs/bytecode-signature-v1-public.bin"),
            &root.join("inputs/bytecode-signature-v1-public.json"),
        ).unwrap();
        let mut issued = crate::allocation::test_issued_allocation();
        issued.game_id = Some("00000000-0000-0000-0000-000000000001".into());
        let auth = ProgramAuth::for_allocation(&issued, trust).unwrap();
        let engine = LiveRuntime::new(crate::live_runtime::RuntimeConfig::owned_fixture(""), "idle".into()).unwrap();
        engine.submit_invalid_delta();
        let (tx, rx) = mpsc::channel(8);
        if backlog {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !engine.owner_stopped() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(engine.owner_stopped());
            let budget = Arc::new(Semaphore::new(2));
            // The invalid message must not mask the VM failure, and the
            // disconnect queued behind it must still reach the report.
            for payload in [vec![], vec![152, 3, 0, 0, 0, b'b', b'y', b'e']] {
                tx.try_send(Incoming {
                    application: 4, channel: 1, payload, received_clock_word: 1,
                    _budget: budget.clone().try_acquire_owned().unwrap(),
                }).unwrap();
            }
        }
        let (effect_tx, mut effects) = mpsc::unbounded_channel();
        let task = std::thread::spawn(move || worker(
            auth, issued.user_id, rx, effect_tx, Arc::new(AtomicBool::new(false)),
            Some(engine), PropertyAcknowledgments::new(), false,
            Arc::new(Mutex::new(PhysicsOutput::default())),
            Arc::new(AtomicU64::new(0)),
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !task.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let stopped = task.is_finished();
        drop(tx);
        let report = task.join().unwrap();
        assert!(stopped, "worker waited for more packets after VM exit");
        assert!(matches!(effects.try_recv(), Ok(Effect::Failed("engine-update-owner-stopped"))));
        assert_eq!(report["engine_runtime"]["error"], "VM delta sequence missing");
        if backlog {
            assert_eq!(report["server_disconnect_notification"]["reason"], "bye");
            assert_eq!(report["packets_discarded_after_stop"], 2);
        }
    }

    #[test]
    fn worker_keeps_the_kick_reason_queued_behind_a_session_stop() {
        // Elected Admin kicks a too-new account about 1 s after joining: the
        // kick (152) and the session close race, and the close can stop the
        // session while the kick still waits in the world queue.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let trust = PublicTrust::from_files(
            &root.join("inputs/bytecode-signature-v1-public.bin"),
            &root.join("inputs/bytecode-signature-v1-public.json"),
        )
        .unwrap();
        let mut issued = crate::allocation::test_issued_allocation();
        issued.game_id = Some("00000000-0000-0000-0000-000000000001".into());
        let auth = ProgramAuth::for_allocation(&issued, trust).unwrap();
        let (tx, rx) = mpsc::channel(8);
        let (effect_tx, _effect_rx) = mpsc::unbounded_channel();
        let budget = Arc::new(Semaphore::new(8));
        let push = |application: u8, channel: u32, payload: Vec<u8>| {
            let permit = budget.clone().try_acquire_owned().unwrap();
            tx.try_send(Incoming {
                application,
                channel,
                payload,
                received_clock_word: 1,
                _budget: permit,
            })
            .unwrap();
        };
        let message = "Your account must be a week old to play.";
        let mut kick = vec![152];
        kick.extend_from_slice(&(message.len() as u32).to_le_bytes());
        kick.extend_from_slice(message.as_bytes());
        push(4, 1, vec![131, 0]);
        push(4, CONTROL_CHANNEL, vec![152, 0, 0, 0, 0]);
        push(4, 1, kick.clone());
        drop(tx);
        let report = worker(
            auth,
            issued.user_id,
            rx,
            effect_tx,
            Arc::new(AtomicBool::new(true)),
            None,
            PropertyAcknowledgments::new(),
            false,
            Arc::new(Mutex::new(PhysicsOutput::default())),
            Arc::new(AtomicU64::new(0)),
        );
        assert_eq!(report["packets_discarded_after_stop"], 3, "{report}");
        assert_eq!(
            report["server_disconnect_notification"]["kind"],
            "server_kick"
        );
        assert_eq!(report["server_disconnect_notification"]["reason"], message);
        assert_eq!(report["server_disconnect_notification"]["reason_code"], 267);

        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let queued = Incoming {
            application: 4,
            channel: 1,
            payload: kick,
            received_clock_word: 1,
            _budget: permit,
        };
        assert!(disconnect_frame(&queued).is_some());
        for (application, channel) in [(6, 1), (0, 1), (4, CONTROL_CHANNEL)] {
            let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
            let other = Incoming {
                application,
                channel,
                payload: vec![152],
                received_clock_word: 1,
                _budget: permit,
            };
            assert!(disconnect_frame(&other).is_none());
        }
    }

    #[test]
    fn worker_routes_all_known_game_and_clock_packets_without_unhandled_leaks() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let trust = PublicTrust::from_files(
            &root.join("inputs/bytecode-signature-v1-public.bin"),
            &root.join("inputs/bytecode-signature-v1-public.json"),
        )
        .unwrap();
        let mut issued = crate::allocation::test_issued_allocation();
        issued.game_id = Some("00000000-0000-0000-0000-000000000001".into());
        let auth = ProgramAuth::for_allocation(&issued, trust).unwrap();
        let (tx, rx) = mpsc::channel(64);
        let (effect_tx, _effect_rx) = mpsc::unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let budget = Arc::new(Semaphore::new(65_536));
        let push = |application: u8, channel: u32, payload: Vec<u8>| {
            let permit = budget.clone().try_acquire_owned().unwrap();
            tx.try_send(Incoming {
                application,
                channel,
                payload,
                received_clock_word: 10,
                _budget: permit,
            })
            .unwrap();
        };

        // Feature config (with case-insensitive DebugAdaptivePVCompressor="False"), pre-globals marker
        // (both 132 and shuffled 176), extended IDA ping (flags=0x10), physics (133 & 231),
        // touches (134 & 189), cluster (141), PlaceId verification (146), kick (152 & 250),
        // every IDA-verified App 4 auxiliary ID, and App 6 (ch 1|2|3) + App 0 frames.
        let mut feature_cfg = vec![0x93, 1, 1, 0];
        let flag_name = b"DebugAdaptivePVCompressor";
        feature_cfg.extend_from_slice(&(flag_name.len() as u16).to_le_bytes());
        feature_cfg.extend_from_slice(flag_name);
        feature_cfg.extend_from_slice(&5u16.to_le_bytes());
        feature_cfg.extend_from_slice(b"False");
        push(4, 1, feature_cfg);
        push(4, 2, vec![132, 1, 2, 3, 4]);
        push(4, 2, vec![176, 5, 6, 7, 8]);
        let mut ping = vec![131, 5, 0x10];
        ping.extend_from_slice(&[0; 21]);
        ping.extend_from_slice(&1.5f32.to_le_bytes());
        ping.push(0);
        push(4, 3, ping);
        push(
            4,
            6,
            physics_sender::encode_root_frame((1u64 << 32) | 5, 500, 1, [0.0; 3], [0.0; 3], true)
                .unwrap(),
        );
        push(4, 2, vec![133, 0]);
        push(4, 2, vec![231, 0]);
        let mut touch_in = contact_batch(&[((1, 2), (1, 3), true)]).unwrap();
        touch_in[0] = 134;
        push(4, 7, touch_in);
        let mut alt_touch = contact_batch(&[((1, 4), (1, 5), false)]).unwrap();
        alt_touch[0] = 189;
        push(4, 7, alt_touch);
        push(4, 1, vec![14, 1, 2, 3, 4]);
        push(4, 1, vec![15, 5, 6, 7, 8]);
        push(4, 1, vec![16]);
        push(4, 1, vec![21]);
        push(4, 1, vec![146, 1]);
        let mut cluster = vec![141, 1];
        cluster.extend_from_slice(&9u32.to_le_bytes());
        cluster.extend_from_slice(&4u32.to_le_bytes());
        cluster.extend_from_slice(&64u32.to_le_bytes());
        cluster.extend_from_slice(&[0x28, 0xb5, 0x2f, 0xfd]);
        push(4, 1, cluster.clone());
        let mut kick = vec![250];
        kick.extend_from_slice(&6u32.to_le_bytes());
        kick.extend_from_slice(b"Closed");
        kick.extend_from_slice(&0u32.to_le_bytes());
        push(4, 1, kick);
        for kind in [
            130u8, 135, 136, 137, 139, 140, 144, 145, 154, 162, 163, 164, 165, 166, 181, 191, 203,
            204, 205, 207,
        ] {
            push(4, 1, vec![kind, 0]);
        }
        push(6, 1, vec![3; 25]);
        push(6, 2, vec![3; 25]);
        push(6, 3, vec![3; 33]);
        push(0, 0, vec![0, 0]);
        drop(tx);

        let report = worker(
            auth,
            issued.user_id,
            rx,
            effect_tx,
            stop,
            None,
            PropertyAcknowledgments::new(),
            false,
            Arc::new(Mutex::new(PhysicsOutput::default())),
            Arc::new(AtomicU64::new(0)),
        );
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["unhandled_game_packets"], json!({}), "{report}");
        assert_eq!(report["malformed_aux_packets"], 0, "{report}");
        assert_eq!(report["server_feature_count"], 1);
        assert_eq!(
            report["instance_state_replication"]["legacy_pv_enabled"],
            true
        );
        assert_eq!(report["placeid_verified"], true);
        assert_eq!(report["received_timestamped_packets"], 1);
        assert_eq!(report["received_physics_packets"], 3);
        assert_eq!(report["received_physics_roots"], 1);
        assert_eq!(report["received_touch_packets"], 2);
        assert_eq!(report["received_touch_transitions"], 2);
        assert_eq!(report["received_cluster_packets"], 1);
        assert_eq!(report["received_cluster_bytes"], cluster.len() as u64);
        assert_eq!(report["server_disconnect_notification"]["reason"], "Closed");
        assert_eq!(report["handled_auxiliary_packets"]["app6_time_sync"], 3);
        assert_eq!(report["handled_auxiliary_packets"]["app0_control"], 1);

        // Verify genuinely unknown App 4 packet IDs still surface in unhandled_game_packets.
        let mut unknown_check = owned_world();
        unknown_check.route_packet(4, 1, &[254, 1, 2]).unwrap();
        assert_eq!(
            unknown_check.summary()["unhandled_game_packets"],
            json!({"254": 1})
        );
    }
}
#[cfg(test)]
mod runtime_tests {
    use super::*;
    fn engine_world() -> ReceivedWorld {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let classes = [
            ("Workspace", vec![]),
            ("Players", vec![]),
            ("Player", vec![0]),
            ("Part", vec![1]),
        ]
        .into_iter()
        .enumerate()
        .map(|(id, (name, properties))| ClassDesc {
            id,
            name: name.into(),
            properties,
            events: vec![],
            isr_properties: vec![],
            unknown_u16: 0,
        })
        .collect();
        let properties = vec![
            PropertyDesc {
                id: 0,
                class: 2,
                name: "UserId".into(),
                type_id: 12,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 1,
                class: 3,
                name: "Transparency".into(),
                type_id: 11,
                enum_id: None,
                lr_type: None,
            },
        ];
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes,
            properties,
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 2,
            decoded_bytes: 0,
        };
        ReceivedWorld::with_core(SessionCore::with_schema(schema, 8, 65536).unwrap(), 42).unwrap()
    }
    fn spawn_schema() -> rove_client_core::schema::Schema {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let classes = [
            ("Players", vec![]),
            ("Player", vec![0, 1, 2]),
            ("Workspace", vec![]),
            ("Model", vec![3]),
            ("Humanoid", vec![4]),
            ("Part", vec![5]),
        ]
        .into_iter()
        .enumerate()
        .map(|(id, (name, properties))| ClassDesc {
            id,
            name: name.into(),
            properties,
            events: vec![],
            isr_properties: vec![],
            unknown_u16: 0,
        })
        .collect();
        let properties = [
            (0, 2, "UserId", 12),
            (1, 2, "Character", 12),
            (2, 2, "GameplayPaused", 9),
            (3, 3, "PrimaryPart", 12),
            (4, 4, "Health", 11),
            (5, 5, "CFrame", 27),
        ]
        .into_iter()
        .map(|(id, class, name, type_id)| PropertyDesc {
            id,
            class,
            name: name.into(),
            type_id,
            enum_id: None,
            lr_type: None,
        })
        .collect();
        Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes,
            properties,
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 6,
            decoded_bytes: 0,
        }
    }

    fn spawn_snapshot() -> Value {
        json!({"version":1,"sequence":0,"nodes":[
            {"id":"1:1","class_name":"Players","parent":null,"properties":{}},
            {"id":"1:2","class_name":"Player","parent":"1:1","properties":{"UserId":42,"Character":{"$ref":"1:3"},"GameplayPaused":true}},
            {"id":"1:3","class_name":"Model","parent":"1:4","properties":{"PrimaryPart":{"$ref":"1:6"}}},
            {"id":"1:4","class_name":"Workspace","parent":null,"properties":{}},
            {"id":"1:5","class_name":"Humanoid","parent":"1:3","properties":{"Health":100}},
            {"id":"1:6","class_name":"Part","name":"HumanoidRootPart","parent":"1:3","properties":{"CFrame":{"position":[64,128,-64]}}}
        ]})
    }

    /// The region check as it was over the full list of region records.
    fn old_region_contains(position: [f64; 3], regions: &[Value]) -> bool {
        let coordinate = position.map(|value| (value / 64.0).floor() as i64);
        let matches = |values: &Vec<Value>| {
            values.len() == 3
                && values.iter().zip(coordinate).all(|(value, expected)| value.as_i64() == Some(expected))
        };
        regions.iter().any(|region| region["coordinate"].as_array().is_some_and(matches))
            && regions.iter().any(|region| {
                let Some(radius) = region["radius"].as_i64() else { return false };
                let Some(center) = region["coordinate"].as_array() else { return false };
                radius >= 1
                    && center.len() == 3
                    && (0..3)
                        .map(|axis| center[axis].as_i64().map_or(i64::MAX, |v| (v - coordinate[axis]).abs()))
                        .max()
                        .unwrap_or(i64::MAX)
                        < radius
            })
    }

    #[test]
    fn received_regions_keep_one_entry_per_cell_and_answer_like_the_record_list() {
        let mut records = Vec::new();
        let mut state = 7u64;
        let mut next = |modulo: u64| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((state >> 33) % modulo) as i64
        };
        for _ in 0..4000 {
            let cell = [next(9) - 4, next(5) - 2, next(9) - 4];
            records.push(match next(4) {
                0 => json!({"flags": 4}),
                1 => json!({"coordinate": cell, "radius": next(4) - 1, "version": 1}),
                _ => json!({"flags": 8, "coordinate": cell}),
            });
        }
        let regions = ReceivedRegions::from_records(&records);
        assert!(regions.len() <= 2 * 9 * 5 * 9, "one entry per cell, not per record");
        for x in -6..6 {
            for y in -4..4 {
                for z in -6..6 {
                    let position = [x as f64 * 64.0 + 3.5, y as f64 * 64.0 - 0.25, z as f64 * 64.0];
                    assert_eq!(regions.contains(position), old_region_contains(position, &records), "{position:?}");
                }
            }
        }
        // The focus follows the newest record that had a coordinate.
        let last = records.iter().rev().find_map(|r| r["coordinate"].as_array()).unwrap();
        let expected = [0, 1, 2].map(|axis| last[axis].as_f64().unwrap());
        assert_eq!(regions.last_coordinate(), Some(expected));
        let mut regions = regions;
        regions.observe(&json!({"flags": 4}));
        assert_eq!(regions.last_coordinate(), Some(expected));
        // Repeats of a known cell cost nothing.
        let before = regions.len();
        for _ in 0..10_000 {
            regions.observe(&json!({"flags": 8, "coordinate": [0, 0, 0]}));
        }
        assert!(regions.len() <= before + 1);
    }

    #[test]
    fn spawn_and_region_evidence_gate_the_native_resume_packet() {
        let schema = spawn_schema();
        let world = rove_client_core::world::WorldStore::from_snapshot(&spawn_snapshot()).unwrap();
        let regions =
            ReceivedRegions::from_records(&[json!({"coordinate":[1,2,-1],"radius":1,"version":1})]);
        let evidence = evaluate_spawn_evidence(&schema, &world.view(), "1:2".into(), &regions);
        assert!(evidence.player_spawned);
        assert!(evidence.spawn_region_received);
        assert_eq!(evidence.pause_property_id, Some(2));
        let packet = streaming_ready(
            (1, 2),
            2,
            9,
            StreamingEvidence {
                player_spawned: evidence.player_spawned,
                spawn_region_received: evidence.spawn_region_received,
            },
        )
        .unwrap();
        assert_eq!(packet, [131, 3, 1, 2, 0, 0, 0, 2, 0, 0, 0, 0]);

        let uncovered = evaluate_spawn_evidence(&schema, &world.view(), "1:2".into(), &ReceivedRegions::default());
        assert!(uncovered.player_spawned);
        assert!(!uncovered.spawn_region_received);
        assert!(streaming_ready(
            (1, 2),
            2,
            9,
            StreamingEvidence {
                player_spawned: uncovered.player_spawned,
                spawn_region_received: uncovered.spawn_region_received,
            },
        )
        .is_err());

        let mut missing_humanoid = spawn_snapshot();
        missing_humanoid["nodes"]
            .as_array_mut()
            .unwrap()
            .retain(|node| node["id"] != "1:5");
        let world = rove_client_core::world::WorldStore::from_snapshot(&missing_humanoid).unwrap();
        let evidence = evaluate_spawn_evidence(&schema, &world.view(), "1:2".into(), &regions);
        assert!(!evidence.player_spawned);
    }

    fn fixture_globals() -> Vec<u8> {
        let mut packet = vec![129, 0, 0, 0, 0, 0, 0, 0, 1, 2];
        for (id, class) in [(1u32, 0u16), (2, 1)] {
            packet.push(1);
            packet.extend(id.to_le_bytes());
            packet.extend(class.to_le_bytes());
            packet.extend([0, 0]);
        }
        packet
    }
    fn fixture_create(id: u32, class: u16, property: &[u8], parent: u32) -> Vec<u8> {
        let mut packet = vec![131, 2, 1];
        packet.extend(id.to_le_bytes());
        packet.extend(class.to_le_bytes());
        packet.push(0);
        packet.extend(property);
        packet.extend([255, 255]);
        packet.push(1);
        packet.extend(parent.to_le_bytes());
        packet.push(0);
        packet
    }
    fn ack_world() -> ReceivedWorld {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![ClassDesc {
                id: 0,
                name: "Part".into(),
                properties: vec![0],
                events: vec![],
                isr_properties: vec![],
                unknown_u16: 0,
            }],
            properties: vec![PropertyDesc {
                id: 0,
                class: 0,
                name: "CFrame".into(),
                type_id: 27,
                enum_id: None,
                lr_type: None,
            }],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 1,
            decoded_bytes: 0,
        };
        ReceivedWorld::with_core(SessionCore::with_schema(schema, 8, 65536).unwrap(), 42).unwrap()
    }

    fn cframe_set(id: u32, reset: bool) -> Vec<u8> {
        let mut packet = vec![131, 3, 1];
        packet.extend(id.to_le_bytes());
        packet.extend(0u16.to_le_bytes());
        packet.push(u8::from(reset));
        packet.extend(1.0f32.to_le_bytes());
        packet.extend(2.0f32.to_le_bytes());
        packet.extend(3.0f32.to_le_bytes());
        packet.push(2);
        packet.push(0);
        packet
    }

    #[test]
    fn received_instance_state_uses_live_world_receipts_without_property_acks() {
        let mut schema = ack_world().core.schema().unwrap().clone();
        schema.classes[0].properties.clear();
        schema.classes[0].isr_properties = vec![0];
        schema.properties[0].name = "ReplicationPV".into();
        schema.properties[0].type_id = 57;
        let core = SessionCore::with_schema(schema, 8, 65536).unwrap();
        let mut world = ReceivedWorld::with_core(core, 42).unwrap();
        world.core.set_instance_state_legacy_pv(true);
        world.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        let mut create = vec![131, 2, 1];
        create.extend(7u32.to_le_bytes());
        create.extend([0, 0, 255, 255, 0, 0]);
        world.ingest(&create).unwrap();
        let mut packet = vec![161];
        packet.extend(100u32.to_le_bytes());
        packet.extend(1u32.to_le_bytes());
        packet.extend(0i32.to_le_bytes());
        packet.extend([1, 0, 0, 0, 1]);
        packet.extend(7u32.to_le_bytes());
        packet.extend([0, 0, 1, 0]);
        packet.extend(1u64.to_le_bytes());
        packet.extend([1, 0, 0xe1]);
        let before = world.core.world_sequence().unwrap();
        assert!(world.ingest_at(&packet, 200).unwrap().is_empty());
        assert_eq!(world.core.world_sequence(), Some(before + 1));
        assert_eq!(world.core.instance_state_report()["records_applied"], 1);
        assert!(world.prepare_property_acks().unwrap().is_none());
        assert_eq!(
            world
                .core
                .world_view()
                .unwrap()
                .get_property("1:7", "ReplicationPV")
                .unwrap()["position"],
            json!([0., 0., 0.])
        );
        packet.pop();
        assert!(world.ingest_at(&packet, 300).unwrap().is_empty());
        assert_eq!(world.core.world_sequence(), Some(before + 1));
        assert_eq!(world.core.instance_state_report()["packets_rejected"], 1);
    }

    #[test]
    fn cframe_receipts_prepare_and_commit_native_acknowledgements() {
        let mut world = ack_world();
        world.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        let mut create = vec![131, 2, 1];
        create.extend(7u32.to_le_bytes());
        create.extend(0u16.to_le_bytes());
        create.push(0);
        create.extend(1.0f32.to_le_bytes());
        create.extend(2.0f32.to_le_bytes());
        create.extend(3.0f32.to_le_bytes());
        create.push(2);
        create.extend([255, 255, 0, 0]);
        world.ingest(&create).unwrap();
        assert!(world.prepare_property_acks().unwrap().is_none());

        world.ingest_at(&cframe_set(7, false), 100).unwrap();
        let first = world.prepare_property_acks().unwrap().unwrap();
        assert_eq!(
            first.payload(),
            rove_client_core::property_acknowledgments::encode_property_ack((1, 7), 0, 1, 24)
                .unwrap()
                .as_slice()
        );
        world.property_acks.commit(first.id(), true).unwrap();

        world.ingest_at(&cframe_set(7, false), 200).unwrap();
        let second = world.prepare_property_acks().unwrap().unwrap();
        assert_eq!(
            second.payload(),
            rove_client_core::property_acknowledgments::encode_property_ack((1, 7), 0, 2, 48)
                .unwrap()
                .as_slice()
        );
        world.property_acks.commit(second.id(), true).unwrap();
        assert_eq!(world.property_acks.report()["replies_sent"], 2);
        assert_eq!(world.property_acks.report()["pending"], 0);
        assert_eq!(world.simulation_clock.step, 48);

        // Independent network channels may arrive in the reverse timestamp
        // order. Their actual local processing clock still advances normally.
        world.prediction_started = Instant::now() - Duration::from_millis(300);
        for received_clock_word in [u32::MAX, 1] {
            let message = Incoming {
                application: 4,
                channel: 1,
                payload: cframe_set(7, false),
                received_clock_word,
                _budget: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
            };
            world.ingest_received(&message).unwrap();
            let ack = world.prepare_property_acks().unwrap().unwrap();
            world.property_acks.commit(ack.id(), true).unwrap();
        }
        assert_eq!(world.property_acks.report()["replies_sent"], 4);
        assert!(world.simulation_clock.step >= 72 && world.simulation_clock.step < 1000);
    }

    #[test]
    fn worker_drains_queued_property_acks_after_commit_without_new_packets() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let trust = PublicTrust::from_files(
            &root.join("inputs/bytecode-signature-v1-public.bin"),
            &root.join("inputs/bytecode-signature-v1-public.json"),
        )
        .unwrap();
        let mut issued = crate::allocation::test_issued_allocation();
        issued.game_id = Some("00000000-0000-0000-0000-000000000001".into());
        let auth = ProgramAuth::for_allocation(&issued, trust).unwrap();

        let mut raw_schema = vec![3];
        raw_schema.extend_from_slice(&0u64.to_le_bytes());
        raw_schema.extend_from_slice(&[0, 1, 1, 0, 4]);
        raw_schema.extend_from_slice(b"Part");
        raw_schema.extend_from_slice(&[1, 6]);
        raw_schema.extend_from_slice(b"CFrame");
        raw_schema.extend_from_slice(&[27, 0, 0, 0]);
        let compressed = zstd::bulk::compress(&raw_schema, 1).unwrap();
        let mut schema_packet = vec![151];
        schema_packet.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        schema_packet.extend_from_slice(&(raw_schema.len() as u32).to_le_bytes());
        schema_packet.extend_from_slice(&compressed);

        let mut create = vec![131, 2, 1];
        create.extend(7u32.to_le_bytes());
        create.extend(0u16.to_le_bytes());
        create.push(0);
        create.extend(1.0f32.to_le_bytes());
        create.extend(2.0f32.to_le_bytes());
        create.extend(3.0f32.to_le_bytes());
        create.push(2);
        create.extend([255, 255, 0, 0]);

        let (tx, rx) = mpsc::channel(16);
        let (effect_tx, mut effect_rx) = mpsc::unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let property_acks = PropertyAcknowledgments::new();
        let worker_acks = property_acks.clone();
        let worker_stop = stop.clone();
        let user_id = issued.user_id;
        let handle = std::thread::spawn(move || {
            worker(
                auth,
                user_id,
                rx,
                effect_tx,
                worker_stop,
                None,
                worker_acks,
                false,
                Arc::new(Mutex::new(PhysicsOutput::default())),
                Arc::new(AtomicU64::new(0)),
            )
        });

        let budget = Arc::new(Semaphore::new(16));
        let push = |payload: Vec<u8>, clock: u32| {
            let permit = budget.clone().try_acquire_owned().unwrap();
            tx.blocking_send(Incoming {
                application: 4,
                channel: 1,
                payload,
                received_clock_word: clock,
                _budget: permit,
            })
            .unwrap();
        };

        push(schema_packet, 10);
        push(vec![129, 0, 0, 0, 0, 0, 0, 0, 1, 0], 20);
        push(create, 30);
        push(cframe_set(7, true), 100);
        push(cframe_set(7, false), 200);

        let wait_for_ack = |effect_rx: &mut mpsc::UnboundedReceiver<Effect>| {
            let deadline = Instant::now() + Duration::from_millis(250);
            while Instant::now() < deadline {
                match effect_rx.try_recv() {
                    Ok(Effect::PropertyAck { prepared, .. }) => return Some(prepared),
                    Ok(_) => continue,
                    Err(mpsc::error::TryRecvError::Empty) => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => return None,
                }
            }
            None
        };

        let first = wait_for_ack(&mut effect_rx).expect("first property ack should be emitted");
        let wait_queued = Instant::now() + Duration::from_millis(250);
        while property_acks.report()["received_cframe_changes"] != 2 && Instant::now() < wait_queued
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(property_acks.report()["received_cframe_changes"], 2);
        assert_eq!(property_acks.report()["pending"], 1);

        property_acks.commit(first.id(), true).unwrap();

        let second = wait_for_ack(&mut effect_rx);
        stop.store(true, Ordering::Release);
        drop(tx);
        let report = handle.join().unwrap();
        assert_eq!(report["ok"], true, "{report}");

        let second = second.expect(
            "queued property ack must drain on worker idle tick after commit(id, true) without new packets",
        );
        property_acks.commit(second.id(), true).unwrap();
        assert_eq!(property_acks.report()["replies_sent"], 2);
        assert_eq!(property_acks.report()["pending"], 0);
    }

    /// The remote fixture's world: Players, a Player (user 42), a
    /// RemoteFunction, a RemoteEvent, an UnreliableRemoteEvent, a
    /// ProximityPrompt and two Parts, with `source` running as the client.
    fn remote_fixture_world(source: &str) -> ReceivedWorld {
        let mut world = ReceivedWorld::with_core(
            SessionCore::with_schema(remote_fixture_schema(), 8, 65536).unwrap(),
            42,
        )
        .unwrap();
        world.engine = Some(
            LiveRuntime::new(RuntimeConfig::owned_fixture(source), "net-controls-test".into()).unwrap(),
        );
        world.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        world.ingest(&fixture_create(2, 1, &42f64.to_le_bytes(), 1)).unwrap();
        for (id, class) in [(3u8, 2u8), (4, 3), (5, 4), (6, 5)] {
            world.ingest(&[131, 2, 1, id, 0, 0, 0, class, 0, 255, 255, 1, 1, 0, 0, 0, 0]).unwrap();
        }
        world.ingest(&fixture_create(7, 6, &1f64.to_le_bytes(), 1)).unwrap();
        world.ingest(&fixture_create(8, 6, &1f64.to_le_bytes(), 1)).unwrap();
        world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();
        world
    }

    /// The server calls the client's RemoteFunction (InvokeClient) with `x`.
    fn invoke_client(world: &mut ReceivedWorld, request: u8, x: f64) {
        let mut packet = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, request, 1, 12];
        packet.extend(x.to_le_bytes());
        packet.push(0);
        world.ingest(&packet).unwrap();
    }

    fn flush_until(world: &mut ReceivedWorld, done: impl Fn(&ReceivedWorld) -> bool) {
        for _ in 0..200 {
            world.flush_rpc_outbound().unwrap();
            if done(world) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("the fixture did not produce the expected traffic");
    }

    #[test]
    fn blocked_remote_calls_never_reach_the_rpc_session_and_replies_still_go() {
        use crate::net_inspector as net;
        net::reset_for_test();
        net::handle("set", &json!({"spy": true, "log": true})).unwrap();
        net::handle("control", &json!({"block": {"remotes": true, "touches": true}})).unwrap();
        let mut world = remote_fixture_world(
            "local p=game:GetService('Players'); local r=p:FindFirstChildWhichIsA('RemoteFunction'); \
             task.spawn(function() shared.res=table.pack(pcall(function() return r:InvokeServer(5) end)) end); \
             r.OnClientInvoke=function(x) task.wait(.005); if x==42 then local v=shared.res; if v then return v[1],v[2] end; return 'pending' end; if x==7 then p:FindFirstChildWhichIsA('RemoteEvent'):FireServer('again') end; return x+1 end; \
             p:FindFirstChildWhichIsA('RemoteEvent'):FireServer('hello',2); p:FindFirstChildWhichIsA('UnreliableRemoteEvent'):FireServer(true); \
             local parts={}; for _,c in p:GetChildren() do if c:IsA('Part') then table.insert(parts,c) end end; firetouchinterest(parts[1],parts[2],false); \
             return true",
        );
        // The server's InvokeClient is answered even though remotes are blocked.
        invoke_client(&mut world, 82, 2.0);
        flush_until(&mut world, |w| w.ready_rpc_outbound.iter().any(|p| p.kind == RpcOutboundKind::ClientReply));
        for _ in 0..20 {
            world.flush_rpc_outbound().unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        let kinds: Vec<_> = world.ready_rpc_outbound.iter().map(|p| p.kind).collect();
        assert!(!kinds.contains(&RpcOutboundKind::ServerCall), "{kinds:?}");
        assert!(!kinds.contains(&RpcOutboundKind::TouchContact), "{kinds:?}");
        assert!(
            !world.ready_rpc_outbound.iter().any(|p| p.kind == RpcOutboundKind::ServerEvent && matches!(p.payload.get(3), Some(4 | 5))),
            "blocked FireServer calls must not be encoded"
        );
        // The blocked InvokeServer never entered the RPC session, and its
        // script got an error at once instead of waiting forever.
        assert_eq!(world.rpc.as_ref().unwrap().pending_len(), 0);
        world.ready_rpc_outbound.clear();
        invoke_client(&mut world, 86, 42.0);
        flush_until(&mut world, |w| w.ready_rpc_outbound.iter().any(|p| p.kind == RpcOutboundKind::ClientReply));
        let reply = world.ready_rpc_outbound.iter().find(|p| p.kind == RpcOutboundKind::ClientReply).unwrap();
        let text = String::from_utf8_lossy(&reply.payload);
        assert!(text.contains("blocked by Rove's network controls"), "{text}");
        // The spy saw every call, marked blocked, and the server's calls.
        let spy = net::handle("spy", &json!({})).unwrap();
        let calls = spy["calls"].as_array().unwrap();
        let find = |kind: &str| calls.iter().filter(|c| c["kind"] == kind).collect::<Vec<_>>();
        assert_eq!(find("FireServer").len(), 2);
        assert!(find("FireServer").iter().all(|c| c["blocked"] == true && c["dir"] == "out"));
        assert_eq!(find("FireServer")[0]["args"], json!(["\"hello\"", "2"]));
        assert_eq!(find("FireServer")[0]["script"], "executor");
        assert_eq!(find("InvokeServer")[0]["blocked"], true);
        assert_eq!(find("InvokeServer")[0]["args"], json!(["5"]));
        assert!(find("OnClientInvoke").len() >= 2);
        assert!(find("Reply").len() >= 2);
        let controls = net::controls();
        assert!(controls["counters"]["blocked"].as_u64().unwrap() >= 4, "{controls}");

        // Unblocked, the same calls go out again.
        net::handle("control", &json!({"reset": true})).unwrap();
        world.ready_rpc_outbound.clear();
        net::handle("set", &json!({"log": true})).unwrap();
        invoke_client(&mut world, 90, 7.0);
        flush_until(&mut world, |w| w.ready_rpc_outbound.iter().any(|p| p.kind == RpcOutboundKind::ServerEvent && p.payload.get(3) == Some(&4)));
        let sent = world.ready_rpc_outbound.iter().find(|p| p.payload.get(3) == Some(&4)).unwrap();
        assert_eq!(sent.category, net::Category::Remotes);
        assert!(sent.summary.as_deref().is_some_and(|s| s.starts_with("RemoteEvent ") && s.contains("\"again\"")), "{:?}", sent.summary);
        net::reset_for_test();
    }

    #[test]
    fn freeze_and_hold_keep_movement_sequences_contiguous_and_connection_traffic_flowing() {
        use crate::net_inspector as net;
        net::reset_for_test();
        let mut queue = net::HoldQueue::<HeldOut>::default();
        let mut wire = Vec::new();
        let mut keepalive = 0;
        let mut sequence = 0u64;
        let mut frozen_sends = 0;
        for tick in 0..240u32 {
            match tick {
                40 => { net::handle("control", &json!({"freeze": true})).unwrap(); }
                80 => { net::handle("control", &json!({"freeze": false})).unwrap(); }
                120 => { net::handle("control", &json!({"hold_seconds": 0.06})).unwrap(); }
                170 => { net::handle("control", &json!({"delay_ms": 15})).unwrap(); }
                200 => { net::handle("control", &json!({"delay_ms": 0})).unwrap(); }
                _ => {}
            }
            // The send loop's order: what is due first, then this tick's traffic.
            if !queue.is_empty() {
                wire.extend(queue.due(Instant::now(), net::hold_policy()));
            }
            // Keepalive, acks and login are never blocked or held.
            for category in [net::Category::Connection, net::Category::Replication] {
                assert_eq!(outbound_plan(category, &queue), Plan::Send);
            }
            keepalive += 1;
            match outbound_plan(net::Category::Movement, &queue) {
                Plan::Block => {}
                plan => {
                    if (40..80).contains(&tick) {
                        frozen_sends += 1;
                    }
                    sequence += 1;
                    let item = HeldOut::Datagram { wire: physics_sender::WIRE_ID, sequence, payload: sequence.to_le_bytes().to_vec() };
                    if plan == Plan::Hold {
                        wire.extend(hold_message(&mut queue, item));
                    } else {
                        wire.push(item);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        net::handle("control", &json!({"reset": true})).unwrap();
        wire.extend(queue.due(Instant::now(), net::hold_policy()));
        assert!(queue.is_empty());
        assert_eq!(frozen_sends, 0, "nothing moves while frozen");
        assert_eq!(keepalive, 240);
        // Every frame that was given a sequence number went out once, in order.
        let sent: Vec<u64> = wire.iter().map(|item| match item {
            HeldOut::Datagram { sequence, payload, .. } => {
                assert_eq!(payload, &sequence.to_le_bytes().to_vec());
                *sequence
            }
            other => panic!("{other:?}"),
        }).collect();
        assert_eq!(sent, (1..=sequence).collect::<Vec<_>>());
        assert_eq!(sequence, 240 - 40);
        let counters = net::controls()["counters"].clone();
        assert!(counters["held"].as_u64().unwrap() > 20, "{counters}");
        assert_eq!(counters["dropped"], 0);
        net::reset_for_test();
    }

    #[test]
    fn inbound_notes_name_instances_and_categories() {
        use crate::net_inspector as net;
        net::reset_for_test();
        let mut world = ack_world();
        world.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        let create = |id: u32| {
            let mut create = vec![131, 2, 1];
            create.extend(id.to_le_bytes());
            create.extend(0u16.to_le_bytes());
            create.push(0);
            create.extend(1.0f32.to_le_bytes());
            create.extend(2.0f32.to_le_bytes());
            create.extend(3.0f32.to_le_bytes());
            create.push(2);
            create.extend([255, 255, 0, 0]);
            create
        };
        world.net_note = None;
        world.ingest(&create(30)).unwrap();
        let note = world.net_note.take().unwrap();
        assert_eq!(note.category, net::Category::Replication);
        assert!(note.text.is_none(), "no text while the log is off");
        net::handle("set", &json!({"log": true})).unwrap();
        world.ingest(&create(31)).unwrap();
        let (headline, _) = world.net_note.take().unwrap().text.unwrap();
        assert!(headline.starts_with("Instance added ") && headline.ends_with("(Part)"), "{headline}");
        world.ingest(&cframe_set(31, false)).unwrap();
        let (headline, _) = world.net_note.take().unwrap().text.unwrap();
        assert!(headline.starts_with("Property ") && headline.contains(".CFrame ← CFrame("), "{headline}");
        assert_eq!(inbound_category(4, 133), net::Category::Physics);
        assert_eq!(inbound_category(4, 155), net::Category::Connection);
        assert_eq!(inbound_category(6, 0), net::Category::Connection);
        // Ignoring other players' physics skips the work, not the packet.
        net::handle("control", &json!({"ignore": {"other_physics": true}})).unwrap();
        world.net_note = None;
        assert_eq!(world.route_packet(4, 2, &[133, 0]).unwrap(), Vec::<Vec<u8>>::new());
        let note = world.net_note.take().unwrap();
        assert_eq!(note.action, Some(net::Action::Ignored));
        assert_eq!(world.received_physics_packets, 0);
        net::reset_for_test();
    }

    fn remote_fixture_schema() -> rove_client_core::schema::Schema {
        use rove_client_core::schema::{ClassDesc, EventArgument, EventDesc, PropertyDesc, Schema};
        let argument = |type_id| EventArgument {
            type_id,
            enum_id: 0,
        };
        Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![
                ClassDesc {
                    id: 0,
                    name: "Players".into(),
                    properties: vec![],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 1,
                    name: "Player".into(),
                    properties: vec![0],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 2,
                    name: "RemoteFunction".into(),
                    properties: vec![],
                    events: vec![0, 1, 2, 5],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 3,
                    name: "RemoteEvent".into(),
                    properties: vec![],
                    events: vec![3],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 4,
                    name: "UnreliableRemoteEvent".into(),
                    properties: vec![],
                    events: vec![4],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 5,
                    name: "ProximityPrompt".into(),
                    properties: vec![],
                    events: vec![6, 7],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
                ClassDesc {
                    id: 6,
                    name: "Part".into(),
                    properties: vec![1],
                    events: vec![],
                    isr_properties: vec![],
                    unknown_u16: 0,
                },
            ],
            properties: vec![
                PropertyDesc {
                    id: 0,
                    class: 1,
                    name: "UserId".into(),
                    type_id: 12,
                    enum_id: None,
                    lr_type: None,
                },
                PropertyDesc {
                    id: 1,
                    class: 6,
                    name: "NetworkOwnerV3".into(),
                    type_id: 12,
                    enum_id: None,
                    lr_type: None,
                },
            ],
            events: vec![
                EventDesc {
                    id: 0,
                    class: 2,
                    name: "RemoteOnInvokeClient".into(),
                    arguments: vec![argument(10), argument(29)],
                },
                EventDesc {
                    id: 1,
                    class: 2,
                    name: "RemoteOnInvokeSuccess".into(),
                    arguments: vec![argument(10), argument(29)],
                },
                EventDesc {
                    id: 2,
                    class: 2,
                    name: "RemoteOnInvokeError".into(),
                    arguments: vec![argument(10), argument(2)],
                },
                EventDesc {
                    id: 3,
                    class: 3,
                    name: "OnRemoteServerEvent".into(),
                    arguments: vec![argument(29)],
                },
                EventDesc {
                    id: 4,
                    class: 4,
                    name: "OnRemoteServerEvent".into(),
                    arguments: vec![argument(29)],
                },
                EventDesc {
                    id: 5,
                    class: 2,
                    name: "RemoteOnInvokeServer".into(),
                    arguments: vec![argument(10), argument(28), argument(29)],
                },
                EventDesc {
                    id: 6,
                    class: 5,
                    name: "TriggeredActionReplicated".into(),
                    arguments: vec![argument(69)],
                },
                EventDesc {
                    id: 7,
                    class: 5,
                    name: "TriggerEndedActionReplicated".into(),
                    arguments: vec![argument(69)],
                },
            ],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 1,
            decoded_bytes: 0,
        }
    }

    #[test]
    fn remote_callback_reply_is_encoded_after_an_idle_poll() {
        let schema = remote_fixture_schema();
        let mut world =
            ReceivedWorld::with_core(SessionCore::with_schema(schema, 8, 65536).unwrap(), 42)
                .unwrap();
        world.engine = Some(
            LiveRuntime::new(
                RuntimeConfig::owned_fixture(
                    "local p=game:GetService('Players'); local r=p:FindFirstChildWhichIsA('RemoteFunction'); task.spawn(function() shared.serverResult=table.pack(pcall(function() return r:InvokeServer(5) end)) end); r.OnClientInvoke=function(x,frame) task.wait(.005); if x==45 then local v=shared.serverError; if v then return v[1],v[2] end; return false,'pending' end; if x==44 then task.spawn(function() shared.serverError=table.pack(pcall(function() return r:InvokeServer('fail') end)) end); return 'started' end; if x==43 then return frame end; if x==42 then local v=shared.serverResult; if v then return v[1],v[2],v[3],v[4] end; return false,'pending' end; if x==0 then error('expected failure') end; return x+1 end; p:FindFirstChildWhichIsA('RemoteEvent'):FireServer('hello',2); p:FindFirstChildWhichIsA('UnreliableRemoteEvent'):FireServer(true); fireproximityprompt(p:FindFirstChildWhichIsA('ProximityPrompt')); local parts={}; for _,child in p:GetChildren() do if child:IsA('Part') then table.insert(parts,child) end end; firetouchinterest(parts[1],parts[2],false); firetouchinterest(parts[1],parts[2],true); return true",
                ),
                "remote-reply-test".into(),
            )
            .unwrap(),
        );
        world
            .ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        world
            .ingest(&fixture_create(2, 1, &42f64.to_le_bytes(), 1))
            .unwrap();
        world
            .ingest(&[131, 2, 1, 3, 0, 0, 0, 2, 0, 255, 255, 1, 1, 0, 0, 0, 0])
            .unwrap();
        world
            .ingest(&[131, 2, 1, 4, 0, 0, 0, 3, 0, 255, 255, 1, 1, 0, 0, 0, 0])
            .unwrap();
        world
            .ingest(&[131, 2, 1, 5, 0, 0, 0, 4, 0, 255, 255, 1, 1, 0, 0, 0, 0])
            .unwrap();
        world
            .ingest(&[131, 2, 1, 6, 0, 0, 0, 5, 0, 255, 255, 1, 1, 0, 0, 0, 0])
            .unwrap();
        world
            .ingest(&fixture_create(7, 6, &1f64.to_le_bytes(), 1))
            .unwrap();
        world
            .ingest(&fixture_create(8, 6, &1f64.to_le_bytes(), 1))
            .unwrap();
        world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();

        let mut request = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 82, 1, 12];
        request.extend(2f64.to_le_bytes());
        request.push(0);
        world.ingest(&request).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if world
                .ready_rpc_outbound
                .iter()
                .any(|packet| packet.kind == RpcOutboundKind::ClientReply)
                && world
                    .ready_rpc_outbound
                    .iter()
                    .any(|packet| packet.kind == RpcOutboundKind::ServerCall)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 1, 0, 82, 1, 12];
        expected.extend(3f64.to_le_bytes());
        expected.push(0);
        let replies = world
            .ready_rpc_outbound
            .iter()
            .filter(|packet| packet.kind == RpcOutboundKind::ClientReply)
            .collect::<Vec<_>>();
        assert_eq!(
            replies,
            vec![&EncodedRpcPacket {
                channel: 1,
                kind: RpcOutboundKind::ClientReply,
                payload: expected,
                category: crate::net_inspector::Category::Remotes,
                summary: None,
            }]
        );
        let reliable = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| {
                packet.kind == RpcOutboundKind::ServerEvent
                    && packet.channel == 1
                    && packet.payload.get(3) == Some(&4)
            })
            .unwrap();
        let mut expected = vec![131, 7, 1, 4, 0, 0, 0, 3, 0, 2, 2, 5];
        expected.extend(b"hello");
        expected.push(12);
        expected.extend(2f64.to_le_bytes());
        expected.push(0);
        assert_eq!(reliable.payload, expected);
        let unreliable = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| packet.kind == RpcOutboundKind::ServerEvent && packet.channel == 3)
            .unwrap();
        assert_eq!(
            unreliable.payload,
            vec![131, 7, 1, 5, 0, 0, 0, 4, 0, 1, 9, 1, 0]
        );
        let reflected = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| {
                packet.kind == RpcOutboundKind::ServerEvent && packet.payload.get(3) == Some(&6)
            })
            .unwrap();
        assert_eq!(
            reflected.payload,
            vec![131, 7, 1, 6, 0, 0, 0, 6, 0, 1, 2, 0, 0, 0, 0]
        );
        // The trigger is followed by its end, as a real client's release.
        assert!(world.ready_rpc_outbound.iter().any(|packet| {
            packet.kind == RpcOutboundKind::ServerEvent && packet.payload.get(7) == Some(&7)
        }));
        let touch = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| packet.kind == RpcOutboundKind::TouchContact)
            .unwrap();
        assert_eq!(touch.channel, 7);
        assert_eq!(
            touch.payload,
            vec![134, 1, 7, 0, 0, 0, 1, 8, 0, 0, 0, 0, 1, 7, 0, 0, 0, 1, 8, 0, 0, 0, 3, 0]
        );
        let call = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| packet.kind == RpcOutboundKind::ServerCall)
            .unwrap();
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 5, 0, 2, 1, 2, 0, 0, 0, 1, 12];
        expected.extend(5f64.to_le_bytes());
        expected.push(0);
        assert_eq!(call.payload, expected);
        assert_eq!(world.ready_rpc_outbound.len(), 7);
        assert_eq!(world.rpc.as_ref().unwrap().pending_len(), 1);
        world.flush_rpc_outbound().unwrap();
        assert_eq!(world.ready_rpc_outbound.len(), 7);

        world.ready_rpc_outbound.clear();
        let mut response = vec![131, 7, 1, 3, 0, 0, 0, 1, 0, 2, 3, 2, 6];
        response.extend(b"server");
        response.extend([30, 1, 12]);
        response.extend(7f64.to_le_bytes());
        response.extend([0, 0]);
        world.ingest(&response).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if world
                .engine
                .as_mut()
                .unwrap()
                .active_remote_server_requests()
                .unwrap()
                .is_empty()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(world
            .engine
            .as_mut()
            .unwrap()
            .active_remote_server_requests()
            .unwrap()
            .is_empty());

        let mut query = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 86, 1, 12];
        query.extend(42f64.to_le_bytes());
        query.push(0);
        world.ingest(&query).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if !world.ready_rpc_outbound.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 1, 0, 86, 4, 9, 1, 2, 6];
        expected.extend(b"server");
        expected.extend([30, 1, 12]);
        expected.extend(7f64.to_le_bytes());
        expected.extend([0, 0]);
        assert_eq!(
            world.ready_rpc_outbound,
            vec![EncodedRpcPacket {
                channel: 1,
                kind: RpcOutboundKind::ClientReply,
                payload: expected,
                category: crate::net_inspector::Category::Remotes,
                summary: None,
            }]
        );
        assert_eq!(world.rpc.as_ref().unwrap().pending_len(), 0);

        world.ready_rpc_outbound.clear();
        let mut start_error = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 88, 1, 12];
        start_error.extend(44f64.to_le_bytes());
        start_error.push(0);
        world.ingest(&start_error).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if world
                .ready_rpc_outbound
                .iter()
                .any(|packet| packet.kind == RpcOutboundKind::ClientReply)
                && world
                    .ready_rpc_outbound
                    .iter()
                    .any(|packet| packet.kind == RpcOutboundKind::ServerCall)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let call = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| packet.kind == RpcOutboundKind::ServerCall)
            .unwrap();
        assert_eq!(
            call.payload,
            vec![131, 7, 1, 3, 0, 0, 0, 5, 0, 4, 1, 2, 0, 0, 0, 1, 2, 4, b'f', b'a', b'i', b'l', 0]
        );
        let reply = world
            .ready_rpc_outbound
            .iter()
            .find(|packet| packet.kind == RpcOutboundKind::ClientReply)
            .unwrap();
        assert_eq!(
            reply.payload,
            vec![
                131, 7, 1, 3, 0, 0, 0, 1, 0, 88, 1, 2, 7, b's', b't', b'a', b'r', b't', b'e', b'd',
                0
            ]
        );

        world.ready_rpc_outbound.clear();
        world
            .ingest(&[131, 7, 1, 3, 0, 0, 0, 1, 0, 2, 0, 0])
            .unwrap();
        assert!(world.ready_rpc_outbound.is_empty());
        assert_eq!(world.summary()["remote_server_results_received"], 1);

        let mut server_error = vec![131, 7, 1, 3, 0, 0, 0, 2, 0, 4, 6];
        server_error.extend(b"denied");
        server_error.push(0);
        world.ingest(&server_error).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if world
                .engine
                .as_mut()
                .unwrap()
                .active_remote_server_requests()
                .unwrap()
                .is_empty()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(world
            .engine
            .as_mut()
            .unwrap()
            .active_remote_server_requests()
            .unwrap()
            .is_empty());

        let mut query_error = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 90, 1, 12];
        query_error.extend(45f64.to_le_bytes());
        query_error.push(0);
        world.ingest(&query_error).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if !world.ready_rpc_outbound.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 1, 0, 90, 2, 9, 0, 2, 6];
        expected.extend(b"denied");
        expected.push(0);
        assert_eq!(
            world.ready_rpc_outbound,
            vec![EncodedRpcPacket {
                channel: 1,
                kind: RpcOutboundKind::ClientReply,
                payload: expected,
                category: crate::net_inspector::Category::Remotes,
                summary: None,
            }]
        );
        assert_eq!(world.summary()["remote_server_results_received"], 2);
        assert_eq!(world.summary()["remote_server_errors_received"], 1);
        assert_eq!(world.rpc.as_ref().unwrap().pending_len(), 0);

        world.ready_rpc_outbound.clear();
        let mut request = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 13, 1, 12];
        request.extend(0f64.to_le_bytes());
        request.push(0);
        world.ingest(&request).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if !world.ready_rpc_outbound.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        // Executed code is named after its `script` (a nil-parented LocalScript).
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 2, 0, 13, 31];
        expected.extend(b"LocalScript:1: expected failure");
        expected.push(0);
        assert_eq!(
            world.ready_rpc_outbound,
            vec![EncodedRpcPacket {
                channel: 1,
                kind: RpcOutboundKind::ClientReply,
                payload: expected,
                category: crate::net_inspector::Category::Remotes,
                summary: None,
            }]
        );
        assert_eq!(world.rpc.as_ref().unwrap().pending_len(), 0);

        world.ready_rpc_outbound.clear();
        let mut request = vec![131, 7, 1, 3, 0, 0, 0, 0, 0, 88, 2, 12];
        request.extend(43f64.to_le_bytes());
        request.push(27);
        for component in [1f32, 2.0, 3.0] {
            request.extend(component.to_le_bytes());
        }
        request.extend([17, 0]);
        world.ingest(&request).unwrap();
        for _ in 0..100 {
            world.flush_rpc_outbound().unwrap();
            if !world.ready_rpc_outbound.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut expected = vec![131, 7, 1, 3, 0, 0, 0, 1, 0, 88, 1, 27];
        for component in [1f32, 2.0, 3.0] {
            expected.extend(component.to_le_bytes());
        }
        expected.extend([17, 0]);
        assert_eq!(
            world.ready_rpc_outbound,
            vec![EncodedRpcPacket {
                channel: 1,
                kind: RpcOutboundKind::ClientReply,
                payload: expected,
                category: crate::net_inspector::Category::Remotes,
                summary: None,
            }]
        );
        let report = world.finish_engine().unwrap();
        assert_eq!(report["ok"], true, "{report}");
    }

    #[test]
    fn dashboard_load_progress_counts_rejections_before_first_commit() {
        let dashboard = crate::dashboard::DashboardControl::new();
        let mut world = engine_world();
        world.skip_decode_errors = true;
        world.ingest(&[129]).unwrap();
        world.publish_load_progress(&dashboard);
        let before = dashboard.telemetry();
        let p = &before["load_progress"];
        assert_eq!(p["schema_received"], true);
        assert_eq!(p["globals_received"], false);
        assert_eq!(p["world_packets_rejected"], 1);
        assert_eq!(p["world_packets_committed"], 0);
        world.ingest(&fixture_globals()).unwrap();
        world.publish_load_progress(&dashboard);
        let after = dashboard.telemetry();
        let p = &after["load_progress"];
        assert_eq!(p["globals_received"], true);
        assert_eq!(p["world_packets_committed"], 1);
        assert_eq!(p["world_nodes"], 2);
        assert_eq!(p["initial_world_tag_received"], false);
    }

    #[test]
    fn late_user_id_waits_for_the_announced_players_service() {
        let mut world = engine_world();
        world.ingest(&fixture_globals()).unwrap();
        assert!(world.announced_players.is_some());
        world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();
        world.ingest(&fixture_create(4, 1, &[], 1)).unwrap();
        world.ingest(&fixture_create(3, 2, &0f64.to_le_bytes(), 4)).unwrap();
        let mut user_id = vec![131, 3, 1, 3, 0, 0, 0, 0, 0, 0];
        user_id.extend(42f64.to_le_bytes());
        user_id.push(0);
        world.ingest(&user_id).unwrap();
        assert_eq!(world.local_player().unwrap(), None);
        assert!(!world.world_and_player_seen);
        assert!(world.rpc.is_none());
        world.ingest(&[131, 3, 1, 3, 0, 0, 0, 2, 0, 0, 1, 2, 0, 0, 0, 0]).unwrap();
        assert_eq!(world.local_player().unwrap().as_deref(), Some("1:3"));
        assert!(world.world_and_player_seen);
        assert!(world.rpc.is_some());
    }

    #[test]
    fn player_outside_players_cannot_satisfy_join_or_hide_duplicate_identity() {
        let mut world = engine_world();
        world.ingest(&fixture_globals()).unwrap();
        world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();
        world.ingest(&fixture_create(3, 2, &42f64.to_le_bytes(), 1)).unwrap();
        assert_eq!(world.local_player().unwrap(), None);
        assert!(world.rpc.is_none());
        assert!(!world.world_and_player_seen);
        let duplicate = fixture_create(4, 2, &42f64.to_le_bytes(), 2);
        assert_eq!(world.ingest(&duplicate).unwrap_err(), "ambiguous-session-player");
        assert!(world.rpc.is_none());
        assert!(!world.world_and_player_seen);
    }

    #[test]
    fn delayed_player_parent_defers_join_until_players_binding() {
        for interactive in [false, true] {
            let mut world = engine_world();
            let dashboard = crate::dashboard::DashboardControl::new();
            if interactive {
                let config = RuntimeConfig::interactive(32, dashboard.clone()).unwrap();
                world.engine = Some(LiveRuntime::new(config, "fixture".into()).unwrap());
            }
            world.ingest(&fixture_globals()).unwrap();
            world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();
            let mut player = fixture_create(3, 2, &42f64.to_le_bytes(), 2);
            // Replace the last parent GUID and terminator with nil and terminator.
            player.truncate(player.len() - 6);
            player.extend([0, 0]);
            world.ingest(&player).unwrap();
            assert_eq!(world.local_player().unwrap(), None);
            assert!(world.rpc.is_none());
            assert!(!world.world_and_player_seen);
            if interactive {
                assert_eq!(dashboard.telemetry()["load_stage"], "local_player");
                assert!(!dashboard.ready());
            }
            // Parent arrives separately, without another UserId or load tag.
            world.ingest(&[131, 3, 1, 3, 0, 0, 0, 2, 0, 0, 1, 2, 0, 0, 0, 0]).unwrap();
            assert_eq!(world.local_player().unwrap().as_deref(), Some("1:3"));
            assert!(world.rpc.is_some());
            assert!(world.world_and_player_seen);
            if interactive {
                let deadline = Instant::now() + Duration::from_secs(3);
                while !dashboard.ready() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(dashboard.ready());
                let report = world.finish_engine().unwrap();
                assert_eq!(report["ok"], true, "{report}");
                assert_eq!(report["local_player_bound"], true);
            }
        }
    }

    #[test]
    fn receive_only_join_requires_world_and_player_to_overlap() {
        for player_first in [false, true] {
            let mut world = engine_world();
            assert!(world.engine.is_none());
            world.ingest(&fixture_globals()).unwrap();
            let player = fixture_create(3, 2, &42f64.to_le_bytes(), 2);
            let tag = [131, 16, 13, 0, 0, 0, 0];
            let remove = [131, 1, 1, 3, 0, 0, 0, 0];
            world.ingest(if player_first { &player } else { &tag }).unwrap();
            assert_eq!(world.summary()["world_and_player_seen"], false);
            world.ingest(if player_first { &tag } else { &player }).unwrap();
            assert_eq!(world.summary()["world_and_player_seen"], true);
            // Losing the issued player remains a terminal RPC identity
            // failure, but must not erase evidence of the earlier join.
            assert_eq!(world.ingest(&remove).unwrap_err(), "remote-request-rejected");
            assert_eq!(world.local_player().unwrap(), None);
            assert_eq!(world.summary()["world_and_player_seen"], true);
        }
    }

    #[test]
    fn dashboard_tracks_both_world_and_player_arrival_orders() {
        let dashboard = crate::dashboard::DashboardControl::new();
        for player_first in [false, true] {
            let mut world = engine_world();
            let config = RuntimeConfig::interactive(32, dashboard.clone()).unwrap();
            world.engine = Some(LiveRuntime::new(config, "fixture".into()).unwrap());
            assert_eq!(dashboard.telemetry()["load_stage"], "globals");
            world.ingest(&fixture_globals()).unwrap();
            assert_eq!(dashboard.telemetry()["load_stage"], "world");
            let player = fixture_create(3, 2, &42f64.to_le_bytes(), 2);
            let tag = [131, 16, 13, 0, 0, 0, 0];
            world.ingest(if player_first { &player } else { &tag }).unwrap();
            assert_eq!(dashboard.telemetry()["load_stage"], if player_first { "world" } else { "local_player" });
            assert!(!dashboard.ready());
            world.ingest(if player_first { &tag } else { &player }).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !dashboard.ready() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(dashboard.ready());
            assert_eq!(dashboard.telemetry()["load_stage"], "ready");
            let report = world.finish_engine().unwrap();
            assert_eq!(report["ok"], true);
            assert_eq!(report["dashboard_ready_seen"], true);
            assert_eq!(report["local_player_bound"], true);
            assert_eq!(report["initial_replication_complete"], true);
            assert!(!dashboard.ready());
        }
    }

    #[test]
    fn live_world_drives_one_persistent_vm_with_late_local_player_and_ordered_events() {
        let mut world = engine_world();
        let source = r#"
            assert(game:IsLoaded())
            local player=game:GetService('Players').LocalPlayer
            assert(player and player.UserId==42)
            local part=workspace.ChildAdded:Wait()
            assert(part:IsA('Part') and part.Transparency==0.25)
            local localPart=Instance.new('Part'); localPart.Parent=workspace
            assert(localPart:IsDescendantOf(game)); localPart:Destroy()
            return player.UserId,part.Transparency,localPart.Parent==nil
        "#;
        world.engine = Some(
            LiveRuntime::new(
                RuntimeConfig::owned_fixture(source),
                "owned-test-session".into(),
            )
            .unwrap(),
        );
        world.ingest(&fixture_globals()).unwrap();
        world
            .ingest(&fixture_create(3, 2, &42f64.to_le_bytes(), 2))
            .unwrap();
        assert_eq!(world.local_player().unwrap().as_deref(), Some("1:3"));
        world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();
        world
            .ingest(&fixture_create(4, 3, &0.25f32.to_le_bytes(), 1))
            .unwrap();
        let report = world.finish_engine().unwrap();
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["snapshot_initializations"], 1);
        assert_eq!(report["unapplied_queue_records"], 0);
        assert_eq!(report["source_completed_successfully"], true, "{report}");
        assert_eq!(report["script_result"]["values"], json!([42.0, 0.25, true]));
        assert_eq!(world.core.journal_stats().records, 0);
        assert_eq!(world.core.world_view().unwrap().node_count(), 4);
    }
    #[test]
    fn session_player_resolution_is_unique_and_uses_received_identity() {
        let mut world = engine_world();
        world.ingest(&fixture_globals()).unwrap();
        world
            .ingest(&fixture_create(3, 2, &41f64.to_le_bytes(), 2))
            .unwrap();
        assert_eq!(world.local_player().unwrap(), None);
        world
            .ingest(&fixture_create(4, 2, &42f64.to_le_bytes(), 2))
            .unwrap();
        assert_eq!(world.local_player().unwrap().as_deref(), Some("1:4"));
        world
            .ingest(&fixture_create(5, 2, &42f64.to_le_bytes(), 2))
            .unwrap();
        assert_eq!(
            world.local_player().unwrap_err(),
            "ambiguous-session-player"
        );
    }

    #[test]
    fn authored_script_errors_do_not_stop_the_live_world_consumer() {
        for source in ["error('owned script failure')", "local = syntax_error"] {
            let mut world = engine_world();
            world.engine = Some(
                LiveRuntime::new(RuntimeConfig::owned_fixture(source), "owned-session".into())
                    .unwrap(),
            );
            world.ingest(&fixture_globals()).unwrap();
            world
                .ingest(&fixture_create(3, 2, &42f64.to_le_bytes(), 2))
                .unwrap();
            world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();
            world
                .ingest(&fixture_create(4, 3, &0.25f32.to_le_bytes(), 1))
                .unwrap();
            let report = world.finish_engine().unwrap();
            assert_eq!(report["ok"], true, "{report}");
            assert_eq!(report["script_result"]["ok"], false, "{report}");
            assert_eq!(report["source_completed_successfully"], false);
            assert_eq!(report["updates_applied"], 4);
            assert_eq!(report["last_applied_sequence"], 4);
            assert_eq!(report["unapplied_queue_records"], 0);
        }
    }

    #[test]
    fn local_network_owner_is_the_id_the_server_gave_the_own_root() {
        // NetworkOwnerV3 is a session-local id (live NDS 2 Dec 2026: own root
        // 129, Terrain 2, other players' roots 3), never the Guid scope.
        let world = |root_owner: u64| {
            rove_client_core::world::WorldStore::from_snapshot(&json!({
                "version": 1, "sequence": 1,
                "nodes": [
                    {"id": "1:1", "class_name": "Workspace", "parent": null, "properties": {}},
                    {"id": "1:9", "class_name": "Terrain", "parent": "1:1", "properties": {"NetworkOwnerV3": 2}},
                    {"id": "1:5", "class_name": "Player", "name": "Mover", "parent": null,
                     "properties": {"Character": {"$ref": "1:2"}}},
                    {"id": "1:2", "class_name": "Model", "name": "Mover", "parent": "1:1", "properties": {}},
                    {"id": "1:3", "class_name": "Humanoid", "parent": "1:2", "properties": {}},
                    {"id": "1:4", "class_name": "Part", "name": "HumanoidRootPart", "parent": "1:2",
                     "properties": {"NetworkOwnerV3": root_owner}}
                ]
            }))
            .unwrap()
        };
        let parents = HashMap::from([("Part".to_owned(), "BasePart".to_owned())]);
        let mut children = crate::character_children::CharacterChildren::default();
        let mut server = None;
        let owned = world(129);
        assert_eq!(
            local_network_owner(&owned.view(), "1:5", &mut children, &parents, &mut server),
            Some(129)
        );
        assert_eq!(server, Some(2));
        // Still server-owned (spawn, anchored): no id of ours yet.
        let mut children = crate::character_children::CharacterChildren::default();
        let unowned = world(2);
        assert_eq!(
            local_network_owner(&unowned.view(), "1:5", &mut children, &parents, &mut server),
            None
        );
    }

    #[test]
    fn locate_character_root_resolves_humanoid_rootpart_primarypart_hrp_child_and_r6_torso() {
        let base = |char_props: Value, hum_props: Value, root_name: &str| {
            rove_client_core::world::WorldStore::from_snapshot(&json!({
                "version": 1,
                "sequence": 1,
                "nodes": [
                    {"id": "1:1", "class_name": "Workspace", "parent": null, "properties": {}},
                    {"id": "1:2", "class_name": "Model", "parent": "1:1", "properties": char_props},
                    {"id": "1:3", "class_name": "Humanoid", "parent": "1:2", "properties": hum_props},
                    {"id": "1:4", "class_name": "Part", "name": root_name, "parent": "1:2", "properties": {
                        "CFrame": {"position": [10.0, 5.0, -2.0]}
                    }}
                ]
            }))
            .unwrap()
        };

        // 1. Humanoid.RootPart wins even when Character.PrimaryPart is unset and name is custom:
        let s1 = base(
            json!({}),
            json!({"RootPart": {"$ref": "1:4"}}),
            "CustomRoot",
        );
        assert_eq!(
            locate_character_root(&s1.view(), "1:2", None, None).as_deref(),
            Some("1:4")
        );

        // 2. Character.PrimaryPart resolves when Humanoid.RootPart is unset:
        let s2 = base(json!({"PrimaryPart": {"$ref": "1:4"}}), json!({}), "Root");
        assert_eq!(
            locate_character_root(&s2.view(), "1:2", None, None).as_deref(),
            Some("1:4")
        );

        // 3. Streamed R15 child "HumanoidRootPart" resolves when both refs are unset:
        let s3 = base(json!({}), json!({}), "HumanoidRootPart");
        assert_eq!(
            locate_character_root(&s3.view(), "1:2", None, None).as_deref(),
            Some("1:4")
        );

        // 4. Classic R6 child "Torso" resolves when PrimaryPart and HRP are absent:
        let s4 = base(json!({}), json!({}), "Torso");
        assert_eq!(
            locate_character_root(&s4.view(), "1:2", None, None).as_deref(),
            Some("1:4")
        );
    }

    #[test]
    fn pre_ready_prediction_and_owned_part_isr_errors_do_not_brick_physics() {
        // Uninitialized session (no schema, no globals, no world_view): returns Ok(None) cleanly.
        let mut unready = ReceivedWorld::new(42).unwrap();
        unready.physics_enabled = true;
        assert_eq!(unready.advance_prediction().unwrap(), None);
        assert_eq!(unready.physics_error, None);

        // Session with globals + player, plus an unencodable OwnedPartCFrame intent
        // (schema has Part without ISR ReplicationPV): owned part is rejected, character
        // prediction continues, and physics_error stays None!
        let mut world = engine_world();
        world.physics_enabled = true;
        world.ingest(&fixture_globals()).unwrap();
        assert_eq!(world.advance_prediction().unwrap(), None);
        world
            .ingest(&fixture_create(3, 2, &42f64.to_le_bytes(), 2))
            .unwrap();
        assert_eq!(world.advance_prediction().unwrap(), None);
        assert_eq!(world.physics_error, None);
    }

    #[cfg(feature = "rust-host")]
    #[test]
    fn live_physics_packet_forwards_remote_player_pose_into_luau_vm() {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let classes = [
            ("Workspace", vec![]),
            ("Players", vec![]),
            ("Player", vec![0, 1]),
            ("Model", vec![2]),
            ("Part", vec![3, 4]),
        ]
        .into_iter()
        .enumerate()
        .map(|(id, (name, properties))| ClassDesc {
            id,
            name: name.into(),
            properties,
            events: vec![],
            isr_properties: vec![],
            unknown_u16: 0,
        })
        .collect();
        let properties = vec![
            PropertyDesc {
                id: 0,
                class: 2,
                name: "UserId".into(),
                type_id: 12,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 1,
                class: 2,
                name: "Character".into(),
                type_id: 28,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 2,
                class: 3,
                name: "PrimaryPart".into(),
                type_id: 28,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 3,
                class: 4,
                name: "Name".into(),
                type_id: 2,
                enum_id: None,
                lr_type: None,
            },
            PropertyDesc {
                id: 4,
                class: 4,
                name: "Anchored".into(),
                type_id: 9,
                enum_id: None,
                lr_type: None,
            },
        ];
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes,
            properties,
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 5,
            decoded_bytes: 0,
        };

        let source = r#"
            local Players = game:GetService("Players")
            local targetRoot
            for _ = 1, 80 do
                for _, p in ipairs(Players:GetChildren()) do
                    if p ~= Players.LocalPlayer and p.Character then
                        local hrp = p.Character:FindFirstChild("HumanoidRootPart")
                        if hrp and math.abs(hrp.Position.X - 64) < 1 then
                            targetRoot = hrp
                            break
                        end
                    end
                end
                if targetRoot then break end
                task.wait(0.01)
            end
            assert(targetRoot ~= nil, "remote ID_PHYSICS pose never reached Luau VM")
            return math.round(targetRoot.Position.X), math.round(targetRoot.Position.Z)
        "#;

        let mut world =
            ReceivedWorld::with_core(SessionCore::with_schema(schema, 16, 131_072).unwrap(), 42)
                .unwrap();
        world.engine = Some(
            LiveRuntime::new(
                RuntimeConfig::owned_fixture(source),
                "remote-pose-e2e".into(),
            )
            .unwrap(),
        );

        // Globals: 1:1 Workspace, 1:2 Players
        world.ingest(&fixture_globals()).unwrap();

        // Create LocalPlayer (1:3, UserId=42)
        let mut p_local = vec![131, 2, 1];
        p_local.extend(3u32.to_le_bytes());
        p_local.extend(2u16.to_le_bytes());
        p_local.push(0);
        p_local.extend(42f64.to_le_bytes());
        p_local.push(1);
        p_local.push(0); // Character = null
        p_local.extend([255, 255, 1]);
        p_local.extend(2u32.to_le_bytes());
        p_local.push(0);
        world.ingest(&p_local).unwrap();

        // Create Remote Character Model (1:11, PrimaryPart = 1:12) and HRP (1:12) + Remote Player (1:10, UserId=99)
        let mut hrp = vec![131, 2, 1];
        hrp.extend(12u32.to_le_bytes());
        hrp.extend(4u16.to_le_bytes());
        hrp.push(0); // prop 0 of Part = Name ("HumanoidRootPart")
        let hrp_name = b"HumanoidRootPart";
        hrp.push(hrp_name.len() as u8);
        hrp.extend_from_slice(hrp_name);
        hrp.push(1); // prop 1 of Part = Anchored (false)
        hrp.push(0);
        hrp.extend([255, 255, 1]);
        hrp.extend(11u32.to_le_bytes()); // parent = 1:11 (created next or create model first)
        hrp.push(0);

        let mut model = vec![131, 2, 1];
        model.extend(11u32.to_le_bytes());
        model.extend(3u16.to_le_bytes());
        model.push(0); // PrimaryPart = 1:12
        model.push(1);
        model.extend(12u32.to_le_bytes());
        model.extend([255, 255, 1]);
        model.extend(1u32.to_le_bytes()); // parent = 1:1 Workspace
        model.push(0);

        let mut p_remote = vec![131, 2, 1];
        p_remote.extend(10u32.to_le_bytes());
        p_remote.extend(2u16.to_le_bytes());
        p_remote.push(0);
        p_remote.extend(99f64.to_le_bytes());
        p_remote.push(1); // Character = 1:11
        p_remote.push(1);
        p_remote.extend(11u32.to_le_bytes());
        p_remote.extend([255, 255, 1]);
        p_remote.extend(2u32.to_le_bytes()); // parent = 1:2 Players
        p_remote.push(0);

        world.ingest(&model).unwrap();
        world.ingest(&hrp).unwrap();
        world.ingest(&p_remote).unwrap();
        world.ingest(&[131, 16, 13, 0, 0, 0, 0]).unwrap();

        // Route a real timestamp-wrapped ID_PHYSICS (0x1b + 133) frame for 1:12 at (64, 12, -32):
        let wire = physics_sender::encode_root_frame(
            (1u64 << 32) | 12,
            500_000,
            1,
            [64.0, 12.0, -32.0],
            [12.0, 0.0, -4.0],
            true,
        )
        .unwrap();
        for _ in 0..25 {
            world.route_packet(4, 6, &wire).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }

        let summary = world.summary();
        assert!(
            summary["received_physics"]["remote_poses_forwarded_to_vm"]
                .as_u64()
                .unwrap()
                >= 1
        );
        let report = world.finish_engine().unwrap();
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["source_completed_successfully"], true, "{report}");
        assert_eq!(report["script_result"]["values"], json!([64.0, -32.0]));
    }
}

#[allow(dead_code)]
fn physics_payload_bytes(application: u8, payload: &[u8]) -> Option<u64> {
    if application != 4 {
        return None;
    }
    let physics = match payload.first()? {
        0x1b if payload.len() >= 18 => {
            matches!(payload[17], 133 | 231) || matches!(payload[9], 133 | 231)
        }
        kind => matches!(kind, 133 | 231),
    };
    physics.then_some(payload.len() as u64)
}

/// Counts a skipped world packet under its packet kind and decode error, so a session
/// report says why replication was lost (bounded: long messages are cut, and past 32
/// distinct reasons the rest are counted under "other").
fn note_rejected_packet(reasons: &mut BTreeMap<String, u64>, payload: &[u8], error: &str) {
    const MAX_REASONS: usize = 32;
    let mut reason = format!("{}: {}", payload.first().copied().unwrap_or(0), error);
    if reason.len() > 160 {
        let mut cut = 160;
        while !reason.is_char_boundary(cut) {
            cut -= 1;
        }
        reason.truncate(cut);
    }
    if !reasons.contains_key(&reason) && reasons.len() >= MAX_REASONS {
        reason = "other".to_owned();
    }
    *reasons.entry(reason).or_default() += 1;
}

#[cfg(test)]
mod rejected_packet_reason_tests {
    use super::*;

    #[test]
    fn physics_payload_accounting_recognizes_plain_and_timestamped_packets() {
        assert_eq!(physics_payload_bytes(4, &[133, 1, 2]), Some(3));
        assert_eq!(physics_payload_bytes(4, &[231, 1]), Some(2));
        assert_eq!(physics_payload_bytes(4, &[131, 1]), None);
        assert_eq!(physics_payload_bytes(6, &[133]), None);
        let mut timestamped = vec![0x1b];
        timestamped.extend_from_slice(&[0; 16]);
        timestamped.push(133);
        assert_eq!(physics_payload_bytes(4, &timestamped), Some(18));
        let mut swapped = vec![0x1b, 0, 0, 0, 0, 0, 0, 0, 0, 231];
        swapped.extend_from_slice(&[0; 8]);
        assert_eq!(physics_payload_bytes(4, &swapped), Some(18));
    }

    #[test]
    fn reasons_are_counted_cut_and_bounded() {
        let mut reasons = BTreeMap::new();
        note_rejected_packet(&mut reasons, &[131, 1], "invalid packet: x");
        note_rejected_packet(&mut reasons, &[131, 2], "invalid packet: x");
        assert_eq!(reasons.get("131: invalid packet: x"), Some(&2));
        note_rejected_packet(&mut reasons, &[131], &"é".repeat(200));
        assert!(reasons.keys().all(|key| key.len() <= 160));
        for n in 0..40 {
            note_rejected_packet(&mut reasons, &[131], &format!("reason {n}"));
        }
        assert_eq!(reasons.len(), 33);
        assert_eq!(reasons.get("other"), Some(&10));
    }

    #[test]
    fn replication_heartbeat_packs_clock_as_u40_le() {
        // seq = clock low byte, step = next 4 bytes little-endian; one u40 counter.
        assert_eq!(replication_heartbeat_payload(186), [0xd0, 0x62, 0xba, 0, 0, 0, 0]);
        // clock 0x102: seq wraps to 0x02 and step ticks to 1 (the real 0->1 carry).
        assert_eq!(replication_heartbeat_payload(0x102), [0xd0, 0x62, 0x02, 0x01, 0, 0, 0]);
        // The step is a u32; the last byte is always the end-of-items zero.
        assert_eq!(
            replication_heartbeat_payload(0xAB_CD_EF_12_34),
            [0xd0, 0x62, 0x34, 0x12, 0xEF, 0xCD, 0]
        );
        assert_eq!(
            replication_heartbeat_payload(0xFF_00_00_00_00_00 | 0x99),
            [0xd0, 0x62, 0x99, 0, 0, 0, 0]
        );
    }

    #[test]
    fn captured_items_are_sent_with_raw_ids_the_replication_decoder_accepts() {
        let step = raw_item_ids(replication_heartbeat_payload(0x0102_0304).to_vec());
        assert_eq!(step, [0x83, 35, 4, 3, 2, 1, 0]);
        let ping = raw_item_ids(ch3_telemetry_payload(1, 2, [60.0; 3], 0, 0, 1.0).to_vec());
        assert_eq!(&ping[..3], &[0x83, 5, 0x16]);
        // Anything already raw, or an item without a known kind, is left alone.
        assert_eq!(raw_item_ids(vec![0x83, 35, 0]), [0x83, 35, 0]);
        assert_eq!(raw_item_ids(vec![0xd0, 0xbb, 0]), [0xd0, 0xbb, 0]);
    }

    #[test]
    fn ch10_keepalive_payload_is_byte_exact_against_real_client() {
        // Real send#0 (capture hooks-1797837454401, place 1818): the full
        // 42-byte header+region is byte-exact from the token, seq, and the
        // plaintext region; the 194-byte pad is random cover traffic. The
        // period-4 token keystream obfuscates only the 28-byte region.
        let token = [0x91u8, 0xb6, 0xb3, 0xb3, 0x23, 0x6d, 0x67, 0x66];
        let (seq, region) = &CH10_F7[0];
        let pad = [0u8; 194];
        let p = ch10_keepalive_payload(token, u16::from_be_bytes(*seq), region, &pad);
        let expected_head = [
            0xf7, 0x91, 0xb6, 0xb3, 0xb3, 0x23, 0x6d, 0x67, 0x66, 0xbd, 0xff, 0xff, 0xdf, 0xff,
            0xef, 0x91, 0xb6, 0x33, 0xb3, 0x91, 0xb6, 0x33, 0xb3, 0x91, 0xb6, 0x33, 0xb3, 0x91,
            0xb6, 0x33, 0xb3, 0x91, 0xb6, 0x33, 0xb3, 0x91, 0xb6, 0x33, 0xb3, 0x91, 0xb6, 0x33,
        ];
        assert_eq!(&p[..42], &expected_head[..], "ch10 f7 keepalive header+region not byte-exact");
        assert_eq!(p.len(), 236);
    }

    #[test]
    fn ch10_af_ad_keepalives_are_byte_exact_against_real_client() {
        // Real af/ad keepalive sample#0 (big capture hooks-1797859645422, place
        // 1818): the 42-byte header+region is reproduced byte-exact from the real
        // token + the replayed seq/region in CH10_AF[0]/CH10_AD[0]. The af and ad
        // opcodes share the f7 token keystream but differ in header layout and the
        // region filler word (af=0x40000000, ad=0x20000000).
        let pad = [0u8; 194];

        // af: tag [af 7b], token at [2..10], ffff, seq, region^ks.
        let af_token = [0xd1u8, 0xf2, 0x53, 0x30, 0x44, 0xcb, 0x4f, 0xc0];
        let (af_seq, af_region) = &CH10_AF[0];
        let af = ch10_build(Ch10Op::Af, af_token, *af_seq, af_region, &pad);
        let af_head = [
            0xaf, 0x7b, 0xd1, 0xf2, 0x53, 0x30, 0x44, 0xcb, 0x4f, 0xc0, 0xff, 0xff, 0xcf, 0xff,
            0x99, 0xd1, 0xf2, 0x53, 0x30, 0xd1, 0xf2, 0x33, 0x30, 0xd1, 0xf2, 0x03, 0x30, 0xd1,
            0xf2, 0x13, 0x30, 0xd1, 0xf2, 0x13, 0x30, 0xd1, 0xf2, 0x29, 0x31, 0xd1, 0xf2, 0x8d,
        ];
        assert_eq!(&af[..42], &af_head[..], "ch10 af keepalive header+region not byte-exact");

        // ad: tag [ad f6], ffff, seq, token at [6..14], region^ks.
        let ad_token = [0x82u8, 0x33, 0xe7, 0x65, 0x13, 0x9c, 0x39, 0x2e];
        let (ad_seq, ad_region) = &CH10_AD[0];
        let ad = ch10_build(Ch10Op::Ad, ad_token, *ad_seq, ad_region, &pad);
        let ad_head = [
            0xad, 0xf6, 0xff, 0xff, 0xd7, 0xff, 0x82, 0x33, 0xe7, 0x65, 0x13, 0x9c, 0x39, 0x2e,
            0xb3, 0x82, 0x33, 0x87, 0x65, 0x82, 0x33, 0xe7, 0x65, 0x82, 0x33, 0xd7, 0x65, 0x82,
            0x33, 0xc7, 0x65, 0x82, 0x33, 0xc7, 0x65, 0x82, 0x33, 0x5a, 0x65, 0x82, 0xb3, 0x88,
        ];
        assert_eq!(&ad[..42], &ad_head[..], "ch10 ad keepalive header+region not byte-exact");
        assert_eq!(ad.len(), 236);
    }

    #[test]
    fn ch3_telemetry_payload_is_byte_exact_against_real_client() {
        // The first ch3 telemetry record of a real 0.751 join (capture
        // hooks-1797837454401, place 1818): A=2034ms, B=2037ms, FPS≈60.13/52.54/
        // 37.87, flags all-set, bool 1, memory 1212.61 MiB. Floats are passed as
        // their exact wire bit patterns so the assertion is byte-for-byte.
        let real: [u8; 45] = [
            0xd0, 0x01, 0x16, 0xf2, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xf2, 0x07, 0x00,
            0x00, 0x13, 0x83, 0x70, 0x42, 0x35, 0x27, 0x52, 0x42, 0x25, 0x7b, 0x17, 0x42, 0x00,
            0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x01, 0xf5, 0x07, 0x00, 0x00, 0x8f, 0x93,
            0x97, 0x44, 0x00,
        ];
        let p = ch3_telemetry_payload(
            2034,
            2037,
            [
                f32::from_le_bytes([0x13, 0x83, 0x70, 0x42]),
                f32::from_le_bytes([0x35, 0x27, 0x52, 0x42]),
                f32::from_le_bytes([0x25, 0x7b, 0x17, 0x42]),
            ],
            0xffff_ffff,
            1,
            f32::from_le_bytes([0x8f, 0x93, 0x97, 0x44]),
        );
        assert_eq!(p, real);
        // Structural invariants independent of the specific capture.
        assert_eq!(&p[0..3], &[0xd0, 0x01, 0x16]);
        assert_eq!(&p[3..7], &p[11..15]); // A appears twice, identical
        assert_eq!(&p[7..11], &[0, 0, 0, 0]); // item-id high dword
        assert_eq!(&p[27..31], &[0, 0, 0, 0]); // reserved
        assert_eq!(p[44], 0); // trailing byte
    }

    #[test]
    fn ch3_stats_e501_payload_is_byte_exact_against_real_client() {
        // The first 49-byte ch3 `d0 e5 01` record of the same real 0.751 join
        // (capture hooks-1797837454401, place 1818): id/+48 = 4711175 ms, the
        // X-triple = 2651/2668/2673, +100 = 0, count byte = 0x01 (ch3 copy).
        let real: [u8; 49] = [
            0xd0, 0xe5, 0x01, 0x07, 0xe3, 0x47, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0xe3, 0x47,
            0x00, 0x5b, 0x0a, 0x00, 0x00, 0x6c, 0x0a, 0x00, 0x00, 0x71, 0x0a, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
        ];
        let p = ch3_stats_e501_payload(4711175, 2651, 2668, 2673, 0, 0x01);
        assert_eq!(p, real);
        // Structural invariants independent of the specific capture.
        assert_eq!(&p[0..3], &[0xd0, 0xe5, 0x01]);
        assert_eq!(&p[3..7], &p[11..15]); // id appears twice (id low == +48)
        assert_eq!(&p[7..11], &[0, 0, 0, 0]); // item-id high dword
        assert_eq!(&p[27..47], &[0u8; 20]); // +68/+72/+76/+96/+100 all zero here
        assert_eq!(p[48], 0); // trailing byte
        // The paired ch1 copy is identical but for the count byte.
        let ch1 = ch3_stats_e501_payload(4711175, 2651, 2668, 2673, 0, 0x00);
        assert_eq!(ch1[47], 0x00);
        assert_eq!(&ch1[0..47], &p[0..47]);
    }

    #[test]
    fn heartbeat_fires_on_step_advance_not_wall_clock() {
        // Not due until the sim advances a full interval: this is what makes the
        // cadence track the sim (median 82ms at 240Hz) instead of a fixed timer.
        assert!(!heartbeat_due(10, 10, false));
        assert!(!heartbeat_due(10 + HEARTBEAT_STEP_INTERVAL - 1, 10, false));
        assert!(heartbeat_due(10 + HEARTBEAT_STEP_INTERVAL, 10, false));
        assert!(heartbeat_due(10 + HEARTBEAT_STEP_INTERVAL + 5, 10, false));
        // Backstop forces a send even if the sim has not advanced (stalled sim),
        // so a quiet session cannot drift into the idle timeout.
        assert!(heartbeat_due(10, 10, true));
        // Large advances (sim bursts, matching the capture's step-deltas up to
        // 136) are always due.
        assert!(heartbeat_due(10 + 136, 10, false));
    }

    #[test]
    fn jitter_model_reproduces_real_cadence_distribution() {
        // The jitter cadence model (ROVE_HEARTBEAT_JITTER) must reproduce the
        // real client's inter-heartbeat distribution — otherwise the emitter's
        // low variance (measured stdev ~22ms) is itself a passive tell. Ground
        // truth from the 13,091-gap capture hooks-1797716587447: mean ~92ms,
        // stdev ~50ms (CV 0.54), median ~82ms, with a sub-20ms burst mode and
        // ~9% at 150-250ms, and crucially an IID structure (lag-1 acf -0.009).
        let mut m = HeartbeatCadenceModel::new(0x1234_5678_9abc_def0);
        let n = 60_000usize;
        let xs: Vec<f64> = (0..n).map(|_| m.next_interval_ms()).collect();
        let mean = xs.iter().sum::<f64>() / n as f64;
        let var = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n as f64;
        let stdev = var.sqrt();
        let frac = |lo: f64, hi: f64| {
            xs.iter().filter(|&&x| x > lo && x <= hi).count() as f64 / n as f64 * 100.0
        };
        // Bands within a few points of real; stdev far above the regular
        // step-coupled emitter's ~22ms and near the real ~50ms. The model-only
        // shape is slightly tighter than real (mean ~90ms, stdev ~43ms); the
        // send loop adds a small right-skewed latency on top live. These bounds
        // validate the model in isolation, not the live-convolved result.
        assert!((mean - 90.0).abs() < 10.0, "mean {mean} off model target 90");
        assert!(stdev > 36.0 && stdev < 52.0, "stdev {stdev} not near model target 43");
        assert!(frac(0.0, 20.0) > 2.0 && frac(0.0, 20.0) < 7.0, "burst mode {}", frac(0.0, 20.0));
        assert!(frac(60.0, 100.0) > 70.0 && frac(60.0, 100.0) < 88.0, "dominant {}", frac(60.0, 100.0));
        assert!(frac(150.0, 250.0) > 4.0 && frac(150.0, 250.0) < 12.0, "skip mode {}", frac(150.0, 250.0));
        // GROUND-TRUTH MATCH: the real client's inter-heartbeat gaps are IID
        // (measured lag-1 autocorrelation -0.009). This model draws every
        // interval independently, so its autocorrelation must be ~0 — a regime
        // machine that coupled bursts to preceding stalls would show a negative
        // lag-1 acf that the real client does not have (itself a tell).
        let gmean = mean;
        let denom: f64 = xs.iter().map(|x| (x - gmean).powi(2)).sum();
        let acf = |k: usize| -> f64 {
            let num: f64 = (0..n - k).map(|i| (xs[i] - gmean) * (xs[i + k] - gmean)).sum();
            num / denom
        };
        assert!(acf(1).abs() < 0.03, "lag-1 autocorrelation {} should be ~0 (real -0.009)", acf(1));
        assert!(acf(2).abs() < 0.03, "lag-2 autocorrelation {} should be ~0", acf(2));
    }
}



