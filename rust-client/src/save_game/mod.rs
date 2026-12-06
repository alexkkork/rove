//! "Save game" sessions: join a game, record everything the client receives
//! and sends, save the place it can see, then package it all as one zip.
//!
//! One worker process runs one session, so this state is process-wide (like
//! `net_inspector`). Nothing here runs or allocates unless `start` was called.
//!
//! Layout of the save folder (`start(dir)`), packaged by `package::finish`:
//! - `packets/packets.bin`: every application message on the game connection,
//!   both directions, after QUIC/TLS decryption (format in `packets/FORMAT.txt`).
//! - `logs/replication.jsonl`: the decoded replication stream, one line per
//!   received world packet (instances created/changed/removed, events with
//!   their arguments), and `logs/remotes.jsonl` for this client's own remote calls.
//! - `meta/join.json`: place, job id, place version and server, no secrets.
//! - `place.rbxlx` (written by the Luau side), converted to `place.rbxl`.
//! - `scripts/`: bytecode and decompiled source per script; `assets/`.
//!
//! Secrets never reach the files: the login packets (which carry the join
//! tickets) are recorded with their bytes zeroed, and any registered secret
//! (cookie, tickets, session ids) found in any other message is overwritten.
pub mod package;
pub mod scripts;
pub mod terrain;

use rove_client_core::transport::capture::{self, Direction, Message};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// The packet log stops growing past this (it notes the truncation).
pub const MAX_PACKET_BYTES: u64 = 3 * 1024 * 1024 * 1024;
/// The replication log stops growing past this.
pub const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const PACKET_MAGIC: &[u8; 8] = b"ROVEPKT1";
/// Bytes before each record's payload (see FORMAT.txt).
pub const RECORD_HEADER: usize = 36;

static ON: AtomicBool = AtomicBool::new(false);
static STATE: LazyLock<Mutex<Option<State>>> = LazyLock::new(|| Mutex::new(None));
static PROGRESS: LazyLock<Mutex<Progress>> = LazyLock::new(|| Mutex::new(Progress::default()));
static PACKETS_SEEN: AtomicU64 = AtomicU64::new(0);
static CREATES: AtomicU64 = AtomicU64::new(0);
static LAST_CREATE_MS: AtomicU64 = AtomicU64::new(0);

struct State {
    dir: PathBuf,
    started: Instant,
    started_unix_ms: u64,
    packets: Arc<PacketWriter>,
    replication: Option<BufWriter<File>>,
    replication_bytes: u64,
    remotes: Option<BufWriter<File>>,
    result: Option<Value>,
}

#[derive(Default)]
struct Progress {
    current: Option<Value>,
    changed: bool,
}

pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Where this session's save is being written.
pub fn dir() -> Option<PathBuf> {
    STATE.lock().ok()?.as_ref().map(|s| s.dir.clone())
}

fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Milliseconds since the save session started.
pub fn elapsed_ms() -> f64 {
    STATE
        .lock()
        .ok()
        .and_then(|s| s.as_ref().map(|s| s.started.elapsed().as_secs_f64() * 1000.0))
        .unwrap_or(0.0)
}

/// Begin a save session writing into `dir` (created). Installs the packet
/// observer; call `stop` when the session ends.
pub fn start(dir: &Path) -> std::io::Result<()> {
    for sub in ["packets", "logs", "meta", "scripts/bytecode", "scripts/decompiled", "assets"] {
        fs::create_dir_all(dir.join(sub))?;
    }
    let started = Instant::now();
    let started_unix_ms = now_unix_ms();
    let packets = Arc::new(PacketWriter::create(&dir.join("packets/packets.bin"), started, started_unix_ms)?);
    fs::write(dir.join("packets/FORMAT.txt"), FORMAT_TXT)?;
    fs::write(dir.join("packets/read_packets.py"), READER_PY)?;
    let replication = Some(BufWriter::with_capacity(256 * 1024, File::create(dir.join("logs/replication.jsonl"))?));
    let remotes = Some(BufWriter::new(File::create(dir.join("logs/remotes.jsonl"))?));
    *STATE.lock().unwrap() = Some(State {
        dir: dir.to_owned(),
        started,
        started_unix_ms,
        packets: packets.clone(),
        replication,
        replication_bytes: 0,
        remotes,
        result: None,
    });
    *PROGRESS.lock().unwrap() = Progress::default();
    terrain::reset(true);
    scripts::reset();
    PACKETS_SEEN.store(0, Ordering::Relaxed);
    CREATES.store(0, Ordering::Relaxed);
    LAST_CREATE_MS.store(0, Ordering::Relaxed);
    capture::set_sink(Some(packets));
    ON.store(true, Ordering::Release);
    Ok(())
}

/// Stop recording and flush every log. The folder stays for packaging.
pub fn stop() -> Option<Value> {
    capture::set_sink(None);
    ON.store(false, Ordering::Release);
    let mut guard = STATE.lock().ok()?;
    let state = guard.as_mut()?;
    let packets = state.packets.finish();
    for writer in [state.replication.as_mut(), state.remotes.as_mut()].into_iter().flatten() {
        let _ = writer.flush();
    }
    state.replication = None;
    state.remotes = None;
    Some(json!({
        "packets": packets,
        "replication_log_bytes": state.replication_bytes,
        "started_unix_ms": state.started_unix_ms,
        "seconds": state.started.elapsed().as_secs_f64(),
    }))
}

/// Forget the session (after packaging).
pub fn clear() {
    if let Ok(mut state) = STATE.lock() {
        *state = None;
    }
    terrain::reset(false);
}

/// Register a secret that must never be written: every occurrence in any
/// recorded message is overwritten with `*`.
pub fn add_secret(secret: &[u8]) {
    if secret.len() < 8 {
        return;
    }
    if let Ok(state) = STATE.lock() {
        if let Some(state) = state.as_ref() {
            state.packets.add_secret(secret);
        }
    }
}

/// Messages to record with every byte after the packet id zeroed (the login
/// packets, which carry the join tickets).
pub fn redact_exact(payload: &[u8]) {
    if let Ok(state) = STATE.lock() {
        if let Some(state) = state.as_ref() {
            state.packets.redact_exact(payload);
        }
    }
}

/// Write a JSON file under the save folder (`meta/join.json`, ...).
pub fn write_json(relative: &str, value: &Value) {
    if let Some(dir) = dir() {
        let path = dir.join(relative);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(path, serde_json::to_vec_pretty(value).unwrap_or_default());
    }
}

/// One decoded world packet: its lifecycle actions and events.
pub fn log_replication(sequence: u64, packet_id: u8, actions: &[Value], events: &[Value]) {
    if !enabled() || (actions.is_empty() && events.is_empty()) {
        return;
    }
    let creates = actions.iter().filter(|a| a.get("kind").and_then(Value::as_str) == Some("create")).count() as u64;
    let Ok(mut guard) = STATE.lock() else { return };
    let Some(state) = guard.as_mut() else { return };
    if creates > 0 {
        CREATES.fetch_add(creates, Ordering::Relaxed);
        LAST_CREATE_MS.store(state.started.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
    if state.replication_bytes > MAX_LOG_BYTES {
        return;
    }
    let t = state.started.elapsed().as_secs_f64() * 1000.0;
    let line = json!({"t_ms": (t * 1000.0).round() / 1000.0, "seq": sequence, "packet": packet_id, "actions": actions, "events": events});
    if let Some(writer) = state.replication.as_mut() {
        if let Ok(bytes) = serde_json::to_vec(&line) {
            state.replication_bytes += bytes.len() as u64 + 1;
            let _ = writer.write_all(&bytes);
            let _ = writer.write_all(b"\n");
        }
    }
}

/// One remote call this client sent (FireServer / InvokeServer).
pub fn log_remote(entry: Value) {
    if !enabled() {
        return;
    }
    let Ok(mut guard) = STATE.lock() else { return };
    let Some(state) = guard.as_mut() else { return };
    let t = state.started.elapsed().as_secs_f64() * 1000.0;
    let mut entry = entry;
    entry["t_ms"] = json!((t * 1000.0).round() / 1000.0);
    if let Some(writer) = state.remotes.as_mut() {
        if let Ok(bytes) = serde_json::to_vec(&entry) {
            let _ = writer.write_all(&bytes);
            let _ = writer.write_all(b"\n");
        }
    }
}

/// Report progress to the app: `stage` is one of joining, loading, streaming,
/// saving, scripts, assets, packaging, done, failed.
pub fn set_progress(stage: &str, message: &str, extra: Value) {
    let mut value = json!({"stage": stage, "message": message});
    if let (Some(target), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        for (key, item) in extra {
            target.insert(key.clone(), item.clone());
        }
    }
    if let Ok(mut progress) = PROGRESS.lock() {
        progress.current = Some(value);
        progress.changed = true;
    }
}

/// The newest progress, once per change.
pub fn take_progress() -> Option<Value> {
    let mut progress = PROGRESS.lock().ok()?;
    if !progress.changed {
        return None;
    }
    progress.changed = false;
    progress.current.clone()
}

/// The Luau side finished the place file; the session can leave.
pub fn mark_saved(result: Value) {
    if let Ok(mut guard) = STATE.lock() {
        if let Some(state) = guard.as_mut() {
            state.result = Some(result);
        }
    }
}

pub fn saved() -> Option<Value> {
    STATE.lock().ok()?.as_ref()?.result.clone()
}

/// Instances the server created so far, and when the last arrived (ms
/// since the start).
pub fn creates() -> (u64, u64) {
    (CREATES.load(Ordering::Relaxed), LAST_CREATE_MS.load(Ordering::Relaxed))
}

/// Messages recorded so far (both directions).
pub fn packets_seen() -> u64 {
    PACKETS_SEEN.load(Ordering::Relaxed)
}

struct PacketWriter {
    started: Instant,
    inner: Mutex<PacketInner>,
}

struct PacketInner {
    out: Option<BufWriter<File>>,
    bytes: u64,
    records: [u64; 2],
    payload_bytes: [u64; 2],
    truncated: bool,
    redacted: u64,
    secrets: Vec<Vec<u8>>,
    exact: HashSet<Vec<u8>>,
}

impl PacketWriter {
    fn create(path: &Path, started: Instant, started_unix_ms: u64) -> std::io::Result<Self> {
        let mut out = BufWriter::with_capacity(1024 * 1024, File::create(path)?);
        let header = serde_json::to_vec(&json!({
            "format": 1,
            "started_unix_ms": started_unix_ms,
            "client": "Rove",
            "record_header_bytes": RECORD_HEADER,
        }))
        .unwrap_or_default();
        out.write_all(PACKET_MAGIC)?;
        out.write_all(&(header.len() as u32).to_le_bytes())?;
        out.write_all(&header)?;
        Ok(Self {
            started,
            inner: Mutex::new(PacketInner {
                out: Some(out),
                bytes: (12 + header.len()) as u64,
                records: [0; 2],
                payload_bytes: [0; 2],
                truncated: false,
                redacted: 0,
                secrets: Vec::new(),
                exact: HashSet::new(),
            }),
        })
    }
    fn add_secret(&self, secret: &[u8]) {
        if let Ok(mut inner) = self.inner.lock() {
            if !inner.secrets.iter().any(|s| s == secret) && inner.secrets.len() < 64 {
                inner.secrets.push(secret.to_vec());
            }
        }
    }
    fn redact_exact(&self, payload: &[u8]) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.exact.insert(payload.to_vec());
        }
    }
    fn finish(&self) -> Value {
        let Ok(mut inner) = self.inner.lock() else { return Value::Null };
        if let Some(mut out) = inner.out.take() {
            let _ = out.flush();
        }
        json!({
            "received": inner.records[0],
            "sent": inner.records[1],
            "received_payload_bytes": inner.payload_bytes[0],
            "sent_payload_bytes": inner.payload_bytes[1],
            "file_bytes": inner.bytes,
            "truncated": inner.truncated,
            "redacted_messages": inner.redacted,
        })
    }
}

/// Overwrite every occurrence of each secret in `data`; true if any was found.
pub(crate) fn scrub(data: &mut [u8], secrets: &[Vec<u8>]) -> bool {
    let mut hit = false;
    for secret in secrets {
        if secret.is_empty() || secret.len() > data.len() {
            continue;
        }
        let mut at = 0;
        while at + secret.len() <= data.len() {
            if data[at..at + secret.len()] == secret[..] {
                data[at..at + secret.len()].fill(b'*');
                at += secret.len();
                hit = true;
            } else {
                at += 1;
            }
        }
    }
    hit
}

impl capture::Sink for PacketWriter {
    fn record(&self, direction: Direction, message: Message<'_>) {
        let t_us = self.started.elapsed().as_micros() as u64;
        let (kind, application, channel, sequence, offset, total, payload) = match message {
            Message::Reliable { application, channel, payload } => (0u8, application, channel, 0u64, 0u32, payload.len() as u32, payload),
            Message::Datagram { wire_id, sequence, total, offset, payload } => {
                (1u8, 255u8, wire_id, sequence, offset as u32, total as u32, payload)
            }
        };
        let dir = match direction {
            Direction::Received => 0u8,
            Direction::Sent => 1u8,
        };
        PACKETS_SEEN.fetch_add(1, Ordering::Relaxed);
        let Ok(mut inner) = self.inner.lock() else { return };
        let inner = &mut *inner;
        if inner.out.is_none() {
            return;
        }
        if inner.bytes + (RECORD_HEADER + payload.len()) as u64 > MAX_PACKET_BYTES {
            inner.truncated = true;
            return;
        }
        let mut flags = 0u8;
        let mut data = payload.to_vec();
        if dir == 1 && inner.exact.contains(payload) {
            // Login packet: keep its id byte and length only.
            let keep = data.len().min(1);
            data[keep..].fill(0);
            flags |= 1;
        } else if !inner.secrets.is_empty() && scrub(&mut data, &inner.secrets) {
            flags |= 2;
        }
        if flags != 0 {
            inner.redacted += 1;
        }
        let mut header = [0u8; RECORD_HEADER];
        header[0] = dir;
        header[1] = kind;
        header[2] = flags;
        header[3] = application;
        header[4..8].copy_from_slice(&channel.to_le_bytes());
        header[8..16].copy_from_slice(&t_us.to_le_bytes());
        header[16..24].copy_from_slice(&sequence.to_le_bytes());
        header[24..28].copy_from_slice(&offset.to_le_bytes());
        header[28..32].copy_from_slice(&total.to_le_bytes());
        header[32..36].copy_from_slice(&(data.len() as u32).to_le_bytes());
        let out = inner.out.as_mut().unwrap();
        if out.write_all(&header).and_then(|_| out.write_all(&data)).is_err() {
            inner.out = None;
            return;
        }
        inner.bytes += (RECORD_HEADER + data.len()) as u64;
        inner.records[dir as usize] += 1;
        inner.payload_bytes[dir as usize] += data.len() as u64;
    }
}

pub const FORMAT_TXT: &str = r#"Rove packet capture (packets.bin), format 1
============================================

Every application message on the game connection, in the order this client
saw them, both directions, after QUIC/TLS decryption. "Reliable" messages are
whole messages from a reliable channel stream (one length-framed message
each, frame header removed). "Datagram" records are unreliable application
datagrams (possibly a fragment of a larger message).

All integers are little endian.

File header
  8 bytes   magic "ROVEPKT1"
  u32       length N of the JSON header
  N bytes   JSON: {"format":1,"started_unix_ms":...,"client":"Rove","record_header_bytes":36}

Then records until the end of the file, each a 36-byte header and a payload:
  u8   direction    0 = received from the server, 1 = sent by this client
  u8   kind         0 = reliable channel message, 1 = unreliable datagram
  u8   flags        bit 0: login packet, every byte after the first zeroed
                    bit 1: a secret (cookie, ticket, session id) was overwritten with '*'
  u8   application  reliable: the application id (0 control, 4 game, 6 time sync)
                    datagram: 255 (the wire id below maps to application/channel
                    through the channel control messages, application 0/4/6 channel 0x7fffffff)
  u32  channel      reliable: channel id; datagram: wire id
  u64  time_us      microseconds since the capture started (started_unix_ms)
  u64  sequence     datagram sequence number (0 for reliable)
  u32  offset       datagram fragment offset (0 for reliable)
  u32  total        datagram total message length (reliable: payload length)
  u32  length       payload length L
  L    payload      the message bytes; the first byte is Roblox's packet id
                    (application 4: 0x83 = 131 replication, 0x8D = 141 terrain
                    cluster, 0x85 = 133 physics, 0x1B = timestamped wrapper, ...)

read_packets.py prints the records as JSON lines:
  python3 read_packets.py packets.bin > packets.jsonl
"#;

pub const READER_PY: &str = r#"#!/usr/bin/env python3
"""Print a Rove packet capture (packets.bin, see FORMAT.txt) as JSON lines."""
import base64, json, struct, sys

def records(path):
    with open(path, "rb") as f:
        if f.read(8) != b"ROVEPKT1":
            raise SystemExit("not a Rove packet capture")
        (n,) = struct.unpack("<I", f.read(4))
        yield {"header": json.loads(f.read(n))}
        while True:
            head = f.read(36)
            if len(head) < 36:
                return
            d, k, flags, app, ch, t, seq, off, total, length = struct.unpack("<BBBBIQQIII", head)
            data = f.read(length)
            yield {
                "dir": "in" if d == 0 else "out",
                "kind": "reliable" if k == 0 else "datagram",
                "app": None if app == 255 else app,
                ("channel" if k == 0 else "wire"): ch,
                "t_ms": t / 1000.0,
                "seq": seq, "offset": off, "total": total,
                "id": data[0] if data else None,
                "len": length,
                "redacted": bool(flags & 3),
                "data_b64": base64.b64encode(data).decode(),
            }

if __name__ == "__main__":
    for row in records(sys.argv[1] if len(sys.argv) > 1 else "packets.bin"):
        print(json.dumps(row))
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_overwrites_every_occurrence() {
        let mut data = b"xxSECRETVALUEyySECRETVALUE".to_vec();
        assert!(scrub(&mut data, &[b"SECRETVALUE".to_vec()]));
        assert_eq!(&data, b"xx***********yy***********");
        assert!(!scrub(&mut data, &[b"absent!!".to_vec()]));
    }
}

/// The Luau script a save-game session runs once the game has loaded.
pub const DRIVER_SOURCE: &str = include_str!("driver.luau");
