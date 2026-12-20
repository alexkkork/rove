//! Byte-identical Roblox 0.751 `rbx-rtcio` TLS for quinn.
//!
//! quinn drives the QUIC state machine; this module replaces only the TLS
//! engine with OpenSSL 3.5 (via the `csrc/rbx_ossl.c` shim) so the emitted
//! ClientHello and QUIC Initial match a genuine 0.751 client byte for byte.
//! It implements the same `quinn_proto::crypto` traits the rustls backend
//! does, so it drops into `quinn::ClientConfig::new`.
//!
//! Enabled by the `rbx-rtcio` feature (requires OpenSSL 3.5+ statics).

use std::os::raw::{c_char, c_int, c_void};
use std::sync::Arc;

use bytes::BytesMut;
use quinn_proto::{
    ConnectError, ConnectionId, Side, TransportError,
    crypto::{
        self, ExportKeyingMaterialError, HeaderKey, KeyPair, Keys,
    },
    transport_parameters::TransportParameters,
};

// Protection levels (match OSSL_RECORD_PROTECTION_LEVEL_*).
const LEVEL_INITIAL: u32 = 0;
const LEVEL_HANDSHAKE: u32 = 2;
const LEVEL_APPLICATION: u32 = 3;
const DIR_READ: c_int = 0;
const DIR_WRITE: c_int = 1;

#[allow(non_camel_case_types)]
extern "C" {
    fn rbx_ssl_new_ex(sni: *const c_char, alpn_raw: c_int) -> *mut c_void;
    fn rbx_ssl_free(conn: *mut c_void);
    fn rbx_set_transport_params(conn: *mut c_void, tp: *const u8, tp_len: usize) -> c_int;
    fn rbx_do_handshake(conn: *mut c_void) -> c_int;
    fn rbx_take_outgoing(conn: *mut c_void, level: *mut u32, buf: *mut u8, cap: usize) -> usize;
    fn rbx_provide_data(conn: *mut c_void, level: u32, data: *const u8, len: usize) -> c_int;
    fn rbx_take_secret(
        conn: *mut c_void,
        level: *mut u32,
        dir: *mut c_int,
        cipher: *mut c_int,
        buf: *mut u8,
        cap: usize,
    ) -> usize;
    fn rbx_peer_transport_params(conn: *mut c_void, buf: *mut u8, cap: usize) -> usize;
    fn rbx_is_handshaking(conn: *mut c_void) -> c_int;
    fn rbx_export_keying_material(
        conn: *mut c_void,
        out: *mut u8,
        out_len: usize,
        label: *const c_char,
        label_len: usize,
        context: *const u8,
        context_len: usize,
    ) -> c_int;
    fn rbx_alert(conn: *mut c_void) -> c_int;

    fn rbx_pktkey_new(cipher: c_int, secret: *const u8, secret_len: usize) -> *mut c_void;
    fn rbx_pktkey_free(key: *mut c_void);
    fn rbx_initial_key(dcid: *const u8, dcid_len: usize, side: c_int, want_write: c_int)
        -> *mut c_void;
    fn rbx_pktkey_encrypt(
        key: *mut c_void,
        pn: u64,
        buf: *mut u8,
        buf_len: usize,
        header_len: usize,
    ) -> c_int;
    fn rbx_pktkey_decrypt(
        key: *mut c_void,
        pn: u64,
        header: *const u8,
        header_len: usize,
        payload: *mut u8,
        payload_len: usize,
    ) -> i64;
    fn rbx_pktkey_hp_mask(key: *mut c_void, sample: *const u8, mask: *mut u8) -> c_int;
    fn rbx_key_update(cipher: c_int, secret: *const u8, len: usize, out: *mut u8) -> usize;
    fn rbx_retry_integrity_ok(pseudo: *const u8, pseudo_len: usize, tag16: *const u8) -> c_int;
}

const TAG_LEN: usize = 16;
const SAMPLE_SIZE: usize = 16;

// ---- QUIC transport-parameter (RFC 9000 §18) varint TLV helpers ----
// All ids and lengths used here are < 64, so each is a single-byte varint.
fn write_tp_param(out: &mut Vec<u8>, id: u8, value: &[u8]) {
    debug_assert!(id < 0x40 && value.len() < 0x40);
    out.push(id);
    out.push(value.len() as u8);
    out.extend_from_slice(value);
}

/// Build the QUIC transport parameters a genuine Roblox 0.751 client sends, in
/// the real client's exact parameter order and values. Only our own SCID (0x0f)
/// is dynamic; everything else is fixed. On the raw RtcIoQuic binding
/// (`raw_rtcio = true`, the real client's default + Rove's shipping default) the
/// `initial_max_streams_bidi` (0x08) param is omitted — the raw channel protocol
/// opens no QUIC bidi streams, so advertising it would be a fingerprint tell;
/// the HTTP/3 WebTransport binding (`false`) needs it or replication stalls.
fn build_rbx_transport_params(scid: &[u8], raw_rtcio: bool) -> Vec<u8> {
    let mut tp = Vec::new();
    write_tp_param(&mut tp, 0x0f, scid); // initial_source_connection_id (our SCID)
    write_tp_param(&mut tp, 0x05, &[0x81, 0xe8, 0x48, 0x00]); // max_stream_data_bidi_local = 32000000
    write_tp_param(&mut tp, 0x06, &[0x81, 0xe8, 0x48, 0x00]); // max_stream_data_bidi_remote
    write_tp_param(&mut tp, 0x07, &[0x81, 0xe8, 0x48, 0x00]); // max_stream_data_uni
    write_tp_param(&mut tp, 0x04, &[0x8d, 0x5a, 0x1f, 0x10]); // initial_max_data = 224002320
    write_tp_param(&mut tp, 0x09, &[0x44, 0x00]); // initial_max_streams_uni = 1024
    if !raw_rtcio {
        write_tp_param(&mut tp, 0x08, &[0x44, 0x00]); // initial_max_streams_bidi = 1024 (WT only)
    }
    write_tp_param(&mut tp, 0x01, &[0x80, 0x00, 0x4e, 0x20]); // max_idle_timeout = 20000ms
    write_tp_param(&mut tp, 0x0e, &[0x08]); // active_connection_id_limit = 8
    write_tp_param(&mut tp, 0x20, &[0x80, 0x00, 0xff, 0xff]); // max_datagram_frame_size = 65535
    write_tp_param(&mut tp, 0x11, &[0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01]); // Roblox custom
    tp
}

/// Read a QUIC varint at `*i`, advancing past it. Returns None on truncation.
fn read_varint(buf: &[u8], i: &mut usize) -> Option<u64> {
    let first = *buf.get(*i)?;
    let len = 1usize << (first >> 6);
    if *i + len > buf.len() {
        return None;
    }
    let mut v = (first & 0x3f) as u64;
    for k in 1..len {
        v = (v << 8) | buf[*i + k] as u64;
    }
    *i += len;
    Some(v)
}

/// Extract the value of transport parameter `id` from a serialized TP sequence.
fn extract_tp_param(buf: &[u8], id: u64) -> Option<Vec<u8>> {
    let mut i = 0;
    while i < buf.len() {
        let pid = read_varint(buf, &mut i)?;
        let len = read_varint(buf, &mut i)? as usize;
        if i + len > buf.len() {
            return None;
        }
        if pid == id {
            return Some(buf[i..i + len].to_vec());
        }
        i += len;
    }
    None
}

// ---- directional key handle shared by the packet + header key ----

struct PktKeyHandle(*mut c_void);
impl Drop for PktKeyHandle {
    fn drop(&mut self) {
        unsafe { rbx_pktkey_free(self.0) }
    }
}
// The handle only holds immutable derived key material; encrypt/decrypt create
// fresh per-call cipher contexts, so sharing across threads is sound.
unsafe impl Send for PktKeyHandle {}
unsafe impl Sync for PktKeyHandle {}

struct RbxPacketKey {
    handle: Arc<PktKeyHandle>,
    cipher: c_int,
}
struct RbxHeaderKey {
    handle: Arc<PktKeyHandle>,
}

impl crypto::PacketKey for RbxPacketKey {
    fn encrypt(&self, packet: u64, buf: &mut [u8], header_len: usize) {
        let len = buf.len();
        unsafe { rbx_pktkey_encrypt(self.handle.0, packet, buf.as_mut_ptr(), len, header_len) };
    }
    fn decrypt(
        &self,
        packet: u64,
        header: &[u8],
        payload: &mut BytesMut,
    ) -> Result<(), crypto::CryptoError> {
        let plen = payload.len();
        let n = unsafe {
            rbx_pktkey_decrypt(
                self.handle.0,
                packet,
                header.as_ptr(),
                header.len(),
                payload.as_mut_ptr(),
                plen,
            )
        };
        if n < 0 {
            return Err(crypto::CryptoError);
        }
        payload.truncate(n as usize);
        Ok(())
    }
    fn tag_len(&self) -> usize {
        TAG_LEN
    }
    fn confidentiality_limit(&self) -> u64 {
        // RFC 9001 §6.6
        match self.cipher {
            3 => u64::MAX,     // ChaCha20-Poly1305
            _ => 1 << 23,      // AES-GCM
        }
    }
    fn integrity_limit(&self) -> u64 {
        match self.cipher {
            3 => 1 << 36,      // ChaCha20-Poly1305
            _ => 1 << 52,      // AES-GCM
        }
    }
}

impl HeaderKey for RbxHeaderKey {
    fn decrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let mut mask = [0u8; 5];
        let sample_off = pn_offset + 4;
        if sample_off + SAMPLE_SIZE > packet.len() {
            return;
        }
        unsafe {
            rbx_pktkey_hp_mask(
                self.handle.0,
                packet[sample_off..].as_ptr(),
                mask.as_mut_ptr(),
            )
        };
        let long = packet[0] & 0x80 != 0;
        packet[0] ^= mask[0] & if long { 0x0f } else { 0x1f };
        let pn_len = (packet[0] & 0x03) as usize + 1;
        for i in 0..pn_len {
            packet[pn_offset + i] ^= mask[1 + i];
        }
    }
    fn encrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let mut mask = [0u8; 5];
        let sample_off = pn_offset + 4;
        if sample_off + SAMPLE_SIZE > packet.len() {
            return;
        }
        unsafe {
            rbx_pktkey_hp_mask(
                self.handle.0,
                packet[sample_off..].as_ptr(),
                mask.as_mut_ptr(),
            )
        };
        let long = packet[0] & 0x80 != 0;
        let pn_len = (packet[0] & 0x03) as usize + 1;
        packet[0] ^= mask[0] & if long { 0x0f } else { 0x1f };
        for i in 0..pn_len {
            packet[pn_offset + i] ^= mask[1 + i];
        }
    }
    fn sample_size(&self) -> usize {
        SAMPLE_SIZE
    }
}

fn keys_from_pair(
    local: *mut c_void,
    local_cipher: c_int,
    remote: *mut c_void,
    remote_cipher: c_int,
) -> Keys {
    let la = Arc::new(PktKeyHandle(local));
    let ra = Arc::new(PktKeyHandle(remote));
    Keys {
        header: KeyPair {
            local: Box::new(RbxHeaderKey { handle: la.clone() }),
            remote: Box::new(RbxHeaderKey { handle: ra.clone() }),
        },
        packet: KeyPair {
            local: Box::new(RbxPacketKey {
                handle: la,
                cipher: local_cipher,
            }),
            remote: Box::new(RbxPacketKey {
                handle: ra,
                cipher: remote_cipher,
            }),
        },
    }
}

// ---- the session ----

struct Secret {
    cipher: c_int,
    bytes: Vec<u8>,
}

pub struct RbxSession {
    conn: *mut c_void,
    side: Side,
    emit_level: u32,
    got_handshake_data: bool,
    hs_local: Option<Secret>,
    hs_remote: Option<Secret>,
    hs_returned: bool,
    app_local: Option<Secret>,
    app_remote: Option<Secret>,
    app_returned: bool,
    // current 1-RTT secrets, advanced on key update
    ku_local: Option<Secret>,
    ku_remote: Option<Secret>,
}

// quinn's Connection is driven by a single task at a time; the OpenSSL SSL is
// never touched concurrently. This matches the contract every quinn crypto
// backend relies on.
unsafe impl Send for RbxSession {}
unsafe impl Sync for RbxSession {}

impl Drop for RbxSession {
    fn drop(&mut self) {
        unsafe { rbx_ssl_free(self.conn) }
    }
}

impl RbxSession {
    fn drain_secrets(&mut self) {
        loop {
            let mut level = 0u32;
            let mut dir = 0i32;
            let mut cipher = 0i32;
            let mut buf = [0u8; 48];
            let n = unsafe {
                rbx_take_secret(
                    self.conn,
                    &mut level,
                    &mut dir,
                    &mut cipher,
                    buf.as_mut_ptr(),
                    buf.len(),
                )
            };
            if n == 0 {
                break;
            }
            let s = Secret {
                cipher,
                bytes: buf[..n].to_vec(),
            };
            match (level, dir) {
                (LEVEL_HANDSHAKE, DIR_WRITE) => self.hs_local = Some(s),
                (LEVEL_HANDSHAKE, DIR_READ) => self.hs_remote = Some(s),
                (LEVEL_APPLICATION, DIR_WRITE) => {
                    self.ku_local = Some(Secret {
                        cipher: s.cipher,
                        bytes: s.bytes.clone(),
                    });
                    self.app_local = Some(s);
                }
                (LEVEL_APPLICATION, DIR_READ) => {
                    self.ku_remote = Some(Secret {
                        cipher: s.cipher,
                        bytes: s.bytes.clone(),
                    });
                    self.app_remote = Some(s);
                }
                _ => {}
            }
        }
    }

    fn make_level_keys(local: &Secret, remote: &Secret) -> Keys {
        let lk = unsafe { rbx_pktkey_new(local.cipher, local.bytes.as_ptr(), local.bytes.len()) };
        let rk =
            unsafe { rbx_pktkey_new(remote.cipher, remote.bytes.as_ptr(), remote.bytes.len()) };
        keys_from_pair(lk, local.cipher, rk, remote.cipher)
    }
}

impl crypto::Session for RbxSession {
    fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
        let s = if side == Side::Client { 0 } else { 1 };
        let local = unsafe { rbx_initial_key(dst_cid.as_ref().as_ptr(), dst_cid.len(), s, 1) };
        let remote = unsafe { rbx_initial_key(dst_cid.as_ref().as_ptr(), dst_cid.len(), s, 0) };
        keys_from_pair(local, 1, remote, 1)
    }

    fn handshake_data(&self) -> Option<Box<dyn std::any::Any>> {
        // Not consumed on the raw rbx-rtcio path (no WebTransport/ALPN downcast).
        None
    }

    fn peer_identity(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn crypto::PacketKey>)> {
        None
    }

    fn early_data_accepted(&self) -> Option<bool> {
        Some(false)
    }

    fn is_handshaking(&self) -> bool {
        unsafe { rbx_is_handshaking(self.conn) != 0 }
    }

    fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
        if unsafe { rbx_provide_data(self.conn, self.emit_level, buf.as_ptr(), buf.len()) } != 0 {
            return Err(TransportError {
                code: quinn_proto::TransportErrorCode::INTERNAL_ERROR,
                frame: None,
                reason: "provide_data failed".into(),
            });
        }
        if unsafe { rbx_do_handshake(self.conn) } < 0 {
            let alert = unsafe { rbx_alert(self.conn) } as u8;
            return Err(TransportError {
                code: quinn_proto::TransportErrorCode::crypto(alert),
                frame: None,
                reason: "handshake error".into(),
            });
        }
        self.drain_secrets();
        if !self.got_handshake_data && !self.is_handshaking() {
            self.got_handshake_data = true;
            return Ok(true);
        }
        Ok(false)
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        let mut buf = [0u8; 1024];
        let n = unsafe { rbx_peer_transport_params(self.conn, buf.as_mut_ptr(), buf.len()) };
        if n == 0 {
            return Ok(None);
        }
        match TransportParameters::read(self.side, &mut std::io::Cursor::new(&buf[..n])) {
            Ok(p) => Ok(Some(p)),
            Err(e) => Err(e.into()),
        }
    }

    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        // Make progress and collect any secrets/output OpenSSL produced.
        let _ = unsafe { rbx_do_handshake(self.conn) };
        self.drain_secrets();

        // Append outgoing CRYPTO belonging to the level quinn is currently at.
        let mut scratch = [0u8; 4096];
        loop {
            let mut level = 0u32;
            let n = unsafe {
                rbx_take_outgoing(self.conn, &mut level, scratch.as_mut_ptr(), scratch.len())
            };
            if n == 0 {
                break;
            }
            if level == self.emit_level {
                buf.extend_from_slice(&scratch[..n]);
            } else {
                // Future-level data: push it back by stashing until we advance.
                self.stash_outgoing(level, &scratch[..n]);
            }
        }
        self.flush_stash(buf);

        // Advance across one encryption-level boundary per return, matching
        // quinn's Initial -> Handshake -> Data progression.
        if self.emit_level == LEVEL_INITIAL && !self.hs_returned {
            if let (Some(l), Some(r)) = (self.hs_local.as_ref(), self.hs_remote.as_ref()) {
                let keys = Self::make_level_keys(l, r);
                self.hs_returned = true;
                self.emit_level = LEVEL_HANDSHAKE;
                return Some(keys);
            }
        }
        if self.emit_level == LEVEL_HANDSHAKE && !self.app_returned {
            if let (Some(l), Some(r)) = (self.app_local.as_ref(), self.app_remote.as_ref()) {
                let keys = Self::make_level_keys(l, r);
                self.app_returned = true;
                self.emit_level = LEVEL_APPLICATION;
                return Some(keys);
            }
        }
        None
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn crypto::PacketKey>>> {
        let (l, r) = (self.ku_local.as_ref()?, self.ku_remote.as_ref()?);
        let mut lb = vec![0u8; 48];
        let mut rb = vec![0u8; 48];
        let ln = unsafe { rbx_key_update(l.cipher, l.bytes.as_ptr(), l.bytes.len(), lb.as_mut_ptr()) };
        let rn = unsafe { rbx_key_update(r.cipher, r.bytes.as_ptr(), r.bytes.len(), rb.as_mut_ptr()) };
        if ln == 0 || rn == 0 {
            return None;
        }
        lb.truncate(ln);
        rb.truncate(rn);
        let lk = unsafe { rbx_pktkey_new(l.cipher, lb.as_ptr(), lb.len()) };
        let rk = unsafe { rbx_pktkey_new(r.cipher, rb.as_ptr(), rb.len()) };
        let lc = l.cipher;
        let rc = r.cipher;
        self.ku_local = Some(Secret { cipher: lc, bytes: lb });
        self.ku_remote = Some(Secret { cipher: rc, bytes: rb });
        Some(KeyPair {
            local: Box::new(RbxPacketKey {
                handle: Arc::new(PktKeyHandle(lk)),
                cipher: lc,
            }),
            remote: Box::new(RbxPacketKey {
                handle: Arc::new(PktKeyHandle(rk)),
                cipher: rc,
            }),
        })
    }

    fn is_valid_retry(&self, orig_dst_cid: &ConnectionId, header: &[u8], payload: &[u8]) -> bool {
        // RFC 9001 §5.8: verify the Retry Integrity Tag (last 16 bytes of the
        // payload) over the pseudo-packet = odcid_len || odcid || header ||
        // retry_token. Roblox's allocated backend DOES issue a Retry.
        let tag_start = match payload.len().checked_sub(16) {
            Some(x) => x,
            None => return false,
        };
        let mut pseudo = Vec::with_capacity(1 + orig_dst_cid.len() + header.len() + tag_start);
        pseudo.push(orig_dst_cid.len() as u8);
        pseudo.extend_from_slice(orig_dst_cid);
        pseudo.extend_from_slice(header);
        pseudo.extend_from_slice(&payload[..tag_start]);
        unsafe {
            rbx_retry_integrity_ok(pseudo.as_ptr(), pseudo.len(), payload[tag_start..].as_ptr()) == 1
        }
    }

    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        let rc = unsafe {
            rbx_export_keying_material(
                self.conn,
                output.as_mut_ptr(),
                output.len(),
                label.as_ptr() as *const c_char,
                label.len(),
                context.as_ptr(),
                context.len(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(ExportKeyingMaterialError)
        }
    }
}

impl RbxSession {
    // Simple stash for CRYPTO emitted ahead of quinn's current level (rare).
    fn stash_outgoing(&mut self, level: u32, data: &[u8]) {
        STASH.with(|s| s.borrow_mut().push((self.conn as usize, level, data.to_vec())));
    }
    fn flush_stash(&mut self, buf: &mut Vec<u8>) {
        STASH.with(|s| {
            let mut v = s.borrow_mut();
            let key = self.conn as usize;
            let level = self.emit_level;
            let mut i = 0;
            while i < v.len() {
                if v[i].0 == key && v[i].1 == level {
                    let (_, _, d) = v.remove(i);
                    buf.extend_from_slice(&d);
                } else {
                    i += 1;
                }
            }
        });
    }
}

thread_local! {
    static STASH: std::cell::RefCell<Vec<(usize, u32, Vec<u8>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

// ---- client config ----

pub struct RbxClientConfig {
    /// When true, offer ALPN "rbx-rtcio" (the raw RtcIoQuic binding driven by
    /// `quic_mux`) and omit the `initial_max_streams_bidi` transport param (the
    /// real raw client opens no QUIC bidi streams). When false, offer ALPN "h3"
    /// and advertise bidi streams for the HTTP/3 WebTransport binding.
    pub raw_rtcio: bool,
}

impl RbxClientConfig {
    /// WebTransport (ALPN "h3") variant — the default/fallback binding.
    pub fn webtransport() -> Self {
        Self { raw_rtcio: false }
    }
    /// Raw RtcIoQuic (ALPN "rbx-rtcio") variant — the real client's default.
    pub fn raw() -> Self {
        Self { raw_rtcio: true }
    }
}

impl Default for RbxClientConfig {
    fn default() -> Self {
        Self::webtransport()
    }
}

impl crypto::ClientConfig for RbxClientConfig {
    fn start_session(
        self: Arc<Self>,
        _version: u32,
        server_name: &str,
        params: &TransportParameters,
    ) -> Result<Box<dyn crypto::Session>, ConnectError> {
        let sni = std::ffi::CString::new(server_name)
            .map_err(|_| ConnectError::InvalidServerName(server_name.into()))?;
        let conn = unsafe { rbx_ssl_new_ex(sni.as_ptr(), self.raw_rtcio as c_int) };
        if conn.is_null() {
            return Err(ConnectError::EndpointStopping);
        }
        // quinn's TransportParameters::write emits a GREASE parameter plus
        // several params (0x03 max_udp_payload, 0x08 max_streams_bidi) the real
        // 0.751 client never sends, and Roblox's rbx-rtcio server rejects any
        // transport parameters outside its exact expected set (silent drop).
        // Reproduce the real client's TP byte-for-byte: only our own SCID (0x0f)
        // is dynamic, so lift it out of quinn's output and rebuild a clean set.
        let mut quinn_tp = Vec::new();
        params.write(&mut quinn_tp);
        let scid = extract_tp_param(&quinn_tp, 0x0f).unwrap_or_default();
        let tp = build_rbx_transport_params(&scid, self.raw_rtcio);
        #[cfg(debug_assertions)]
        if std::env::var_os("ROVE_RBX_TP_DEBUG").is_some() {
            eprintln!("[rbx-rtcio] sent transport_params ({} bytes): {}", tp.len(),
                tp.iter().map(|b| format!("{b:02x}")).collect::<String>());
        }
        if unsafe { rbx_set_transport_params(conn, tp.as_ptr(), tp.len()) } != 0 {
            unsafe { rbx_ssl_free(conn) };
            return Err(ConnectError::EndpointStopping);
        }
        Ok(Box::new(RbxSession {
            conn,
            side: Side::Client,
            emit_level: LEVEL_INITIAL,
            got_handshake_data: false,
            hs_local: None,
            hs_remote: None,
            hs_returned: false,
            app_local: None,
            app_remote: None,
            app_returned: false,
            ku_local: None,
            ku_remote: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" {
        fn rbx_pktkey_debug_dump(
            key: *mut c_void,
            k: *mut u8,
            iv: *mut u8,
            hp: *mut u8,
            keylen: *mut usize,
        );
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn dump(key: *mut c_void) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut k = [0u8; 32];
        let mut iv = [0u8; 12];
        let mut hp = [0u8; 32];
        let mut kl = 0usize;
        unsafe { rbx_pktkey_debug_dump(key, k.as_mut_ptr(), iv.as_mut_ptr(), hp.as_mut_ptr(), &mut kl) };
        (k[..kl].to_vec(), iv.to_vec(), hp[..kl].to_vec())
    }

    // RFC 9001 Appendix A.1/A.2 — client Initial key schedule for
    // DCID 0x8394c8f03e515708.
    #[test]
    fn rfc9001_client_initial_keys() {
        let dcid = hex("8394c8f03e515708");
        let key = unsafe { rbx_initial_key(dcid.as_ptr(), dcid.len(), 0, 1) };
        assert!(!key.is_null());
        let (k, iv, hp) = dump(key);
        assert_eq!(k, hex("1f369613dd76d5467730efcbe3b1a22d"), "quic key");
        assert_eq!(iv, hex("fa044b2f42a3fd3b46fb255c"), "quic iv");
        assert_eq!(hp, hex("9f50449e04a0e810283a1e9933adedd2"), "quic hp");
        unsafe { rbx_pktkey_free(key) };
    }

    // RFC 9001 A.1 — direct key schedule from the client_initial_secret.
    #[test]
    fn rfc9001_from_client_initial_secret() {
        let secret = hex("c00cf151ca5be075ed0ebfb5c80323c42d6b7db67881289af4008f1f6c357aea");
        let key = unsafe { rbx_pktkey_new(1, secret.as_ptr(), secret.len()) };
        let (k, iv, hp) = dump(key);
        assert_eq!(k, hex("1f369613dd76d5467730efcbe3b1a22d"));
        assert_eq!(iv, hex("fa044b2f42a3fd3b46fb255c"));
        assert_eq!(hp, hex("9f50449e04a0e810283a1e9933adedd2"));
        unsafe { rbx_pktkey_free(key) };
    }

    // RFC 9001 A.2 — AES header-protection mask for the client Initial.
    #[test]
    fn rfc9001_header_protection_mask() {
        let secret = hex("c00cf151ca5be075ed0ebfb5c80323c42d6b7db67881289af4008f1f6c357aea");
        let key = unsafe { rbx_pktkey_new(1, secret.as_ptr(), secret.len()) };
        let sample = hex("d1b1c98dd7689fb8ec11d242b123dc9b");
        let mut mask = [0u8; 5];
        let rc = unsafe { rbx_pktkey_hp_mask(key, sample.as_ptr(), mask.as_mut_ptr()) };
        assert_eq!(rc, 0);
        assert_eq!(mask.to_vec(), hex("437b9aec36"));
        unsafe { rbx_pktkey_free(key) };
    }

    // The ClientHello this shim emits must match a genuine Roblox 0.751 client
    // byte for byte, except (a) the two fields that MUST differ per connection
    // (the 32-byte TLS random and the 32-byte x25519 key_share, plus the 3-byte
    // ff02 clock seed), and (b) one deliberate protocol choice: we advertise
    // ALPN "h3" rather than the raw client's "rbx-rtcio". That is the real
    // client's WebTransport (RtcIoWt) variant — the post-handshake layer this
    // stack actually drives is HTTP/3 WebTransport, and ALPN "rbx-rtcio" would
    // make the server negotiate the bare RTC/IO channel protocol we do not
    // implement, so the H3 layer then fails mid-handshake. Everything else —
    // cipher list, extension order and contents, transport params — stays the
    // genuine client's fingerprint. The captured vector below is the raw
    // variant; we splice its ALPN to "h3" and compare against that, so the test
    // still guards every other byte while documenting the one intentional delta.
    #[test]
    fn clienthello_matches_real_client() {
        let sni = std::ffi::CString::new("128.116.63.33").unwrap();
        let conn = unsafe { rbx_ssl_new_ex(sni.as_ptr(), 0) };
        assert!(!conn.is_null());
        let tp = hex("0f1413f52fe4dd463b0d6d0fbb54e920656d5e5b5a8b\
050481e84800060481e84800070481e8480004048d5a1f1009024400010480004e20\
0e010820048000ffff11080000000100000001");
        assert_eq!(unsafe { rbx_set_transport_params(conn, tp.as_ptr(), tp.len()) }, 0);
        assert!(unsafe { rbx_do_handshake(conn) } >= 0);
        let mut ch = Vec::new();
        loop {
            let mut level = 0u32;
            let mut buf = [0u8; 4096];
            let n = unsafe { rbx_take_outgoing(conn, &mut level, buf.as_mut_ptr(), buf.len()) };
            if n == 0 {
                break;
            }
            assert_eq!(level, LEVEL_INITIAL, "ClientHello must be at Initial level");
            ch.extend_from_slice(&buf[..n]);
        }
        unsafe { rbx_ssl_free(conn) };

        let real = hex("0100017303037938390e8e67d300793786a5bb39797144b7abb187b5deb0f8b8759a7edd014f0000041302130301000146ff0000089e18b350c7db2d10ff02003a9e18b350c7db2d10000000000000000001000100000000000000bff31800000000000000000000000000000000000000000000000000000000000039004b0f1413f52fe4dd463b0d6d0fbb54e920656d5e5b5a8b050481e84800060481e84800070481e8480004048d5a1f1009024400010480004e200e010820048000ffff1108000000010000000100000012001000000d3132382e3131362e36332e3333000b000403000102000a00040002001d002300000010000c000a097262782d727463696f0016000000170000001400020102000d002a002809050906090404030503060308070808081a081b081c0809080a080b080408050806040105010601002b0003020304002d00020101003300260024001d0020358a9f8b9c4d06101fbca2791506affaa24939e98829d7e26775e3157794b67e");

        // Splice the captured raw-variant ALPN ("rbx-rtcio") to our "h3" so the
        // byte-for-byte comparison tolerates exactly that one deliberate delta.
        // ALPN ext for a single proto P: 00 10 | len | listlen | plen | P.
        //   raw: 00 10 00 0c 00 0a 09 "rbx-rtcio"  (ext payload 12 bytes)
        //   h3 : 00 10 00 05 00 03 02 "h3"         (ext payload  5 bytes)  -> 7 bytes shorter
        let mut expected = real.clone();
        let raw_alpn: [u8; 7] = [0x00, 0x10, 0x00, 0x0c, 0x00, 0x0a, 0x09];
        let h3_alpn: [u8; 9] = [0x00, 0x10, 0x00, 0x05, 0x00, 0x03, 0x02, 0x68, 0x33];
        let pos = expected
            .windows(raw_alpn.len())
            .position(|w| w == raw_alpn)
            .expect("raw ALPN extension present in captured ClientHello");
        expected.splice(pos..pos + 16, h3_alpn.iter().copied()); // 16 = 7 header + 9 "rbx-rtcio"
        // Fix the two length prefixes the splice shortened by 7 bytes:
        // handshake-message length (3-byte BE at [1..4]) and the extensions
        // block length (2-byte BE at [47..49] for this no-session-id, 2-cipher
        // ClientHello). Guard the layout assumption before editing the offset.
        assert_eq!(expected[38], 0x00, "captured ClientHello has no legacy session id");
        let hlen = ((expected[1] as usize) << 16 | (expected[2] as usize) << 8 | expected[3] as usize) - 7;
        expected[1] = (hlen >> 16) as u8;
        expected[2] = (hlen >> 8) as u8;
        expected[3] = hlen as u8;
        let elen = ((expected[47] as usize) << 8 | expected[48] as usize) - 7;
        expected[47] = (elen >> 8) as u8;
        expected[48] = elen as u8;

        // Our emitted ClientHello must now carry the h3 ALPN.
        assert!(
            ch.windows(h3_alpn.len()).any(|w| w == h3_alpn),
            "emitted ClientHello must advertise ALPN h3 for the WebTransport path"
        );
        assert_eq!(ch.len(), expected.len(), "ClientHello length differs");
        let (mut a, mut b) = (ch.clone(), expected.clone());
        for i in 6..38 {
            a[i] = 0;
            b[i] = 0;
        } // TLS random
        // x25519 key_share is the final extension; mask its trailing 32-byte key.
        let n = a.len();
        for i in n - 32..n {
            a[i] = 0;
            b[i] = 0;
        }
        // The ff02 (65282) extension carries a 3-byte time-derived seed at
        // payload offset 26 that is ephemeral per connection in the real client
        // too (RbxTransportPeerClockTlsSeed), so mask it like the other
        // per-connection fields. Locate the extension by its type+length header.
        if let Some(pos) = b.windows(4).position(|w| w == [0xff, 0x02, 0x00, 0x3a]) {
            let seed = pos + 4 + 26; // past ext type(2) + length(2), into payload[26]
            for i in seed..seed + 3 {
                a[i] = 0;
                b[i] = 0;
            }
        }
        assert_eq!(
            a, b,
            "ClientHello differs outside the per-connection fields and the deliberate h3 ALPN"
        );
    }

    // The raw RtcIoQuic variant (ALPN "rbx-rtcio", alpn_raw=1) is the real
    // client's default binding and Rove's shipping default (tls.rs: the live
    // caller passes `self.raw_rtcio as c_int`). Unlike the h3 test above, the
    // captured vector IS the raw variant, so this guards the emitted ClientHello
    // byte-for-byte with NO ALPN splice — the exact bytes that go on the wire on
    // the default path must equal a genuine 0.751 client's, outside the three
    // per-connection fields (TLS random, x25519 key_share, ff02 clock seed).
    #[test]
    fn clienthello_raw_variant_matches_real_client() {
        let sni = std::ffi::CString::new("128.116.63.33").unwrap();
        let conn = unsafe { rbx_ssl_new_ex(sni.as_ptr(), 1) };
        assert!(!conn.is_null());
        let tp = hex("0f1413f52fe4dd463b0d6d0fbb54e920656d5e5b5a8b\
050481e84800060481e84800070481e8480004048d5a1f1009024400010480004e20\
0e010820048000ffff11080000000100000001");
        assert_eq!(unsafe { rbx_set_transport_params(conn, tp.as_ptr(), tp.len()) }, 0);
        assert!(unsafe { rbx_do_handshake(conn) } >= 0);
        let mut ch = Vec::new();
        loop {
            let mut level = 0u32;
            let mut buf = [0u8; 4096];
            let n = unsafe { rbx_take_outgoing(conn, &mut level, buf.as_mut_ptr(), buf.len()) };
            if n == 0 {
                break;
            }
            assert_eq!(level, LEVEL_INITIAL, "ClientHello must be at Initial level");
            ch.extend_from_slice(&buf[..n]);
        }
        unsafe { rbx_ssl_free(conn) };

        // Same captured genuine-0.751 raw-variant ClientHello as the h3 test,
        // used here WITHOUT the ALPN splice.
        let real = hex("0100017303037938390e8e67d300793786a5bb39797144b7abb187b5deb0f8b8759a7edd014f0000041302130301000146ff0000089e18b350c7db2d10ff02003a9e18b350c7db2d10000000000000000001000100000000000000bff31800000000000000000000000000000000000000000000000000000000000039004b0f1413f52fe4dd463b0d6d0fbb54e920656d5e5b5a8b050481e84800060481e84800070481e8480004048d5a1f1009024400010480004e200e010820048000ffff1108000000010000000100000012001000000d3132382e3131362e36332e3333000b000403000102000a00040002001d002300000010000c000a097262782d727463696f0016000000170000001400020102000d002a002809050906090404030503060308070808081a081b081c0809080a080b080408050806040105010601002b0003020304002d00020101003300260024001d0020358a9f8b9c4d06101fbca2791506affaa24939e98829d7e26775e3157794b67e");

        assert!(
            ch.windows(16)
                .any(|w| w == [0x00, 0x10, 0x00, 0x0c, 0x00, 0x0a, 0x09, 0x72, 0x62, 0x78, 0x2d, 0x72, 0x74, 0x63, 0x69, 0x6f]),
            "raw-variant ClientHello must advertise ALPN rbx-rtcio"
        );
        assert_eq!(ch.len(), real.len(), "raw ClientHello length differs from capture");
        let (mut a, mut b) = (ch.clone(), real.clone());
        // TLS random (bytes 6..38).
        for i in 6..38 {
            a[i] = 0;
            b[i] = 0;
        }
        // x25519 key_share: final 32 bytes.
        let n = a.len();
        for i in n - 32..n {
            a[i] = 0;
            b[i] = 0;
        }
        // ff02 (65282) 3-byte clock seed at payload offset 26.
        if let Some(pos) = b.windows(4).position(|w| w == [0xff, 0x02, 0x00, 0x3a]) {
            let seed = pos + 4 + 26;
            for i in seed..seed + 3 {
                a[i] = 0;
                b[i] = 0;
            }
        }
        assert_eq!(
            a, b,
            "raw-variant (shipping default) ClientHello differs from genuine 0.751 outside per-connection fields"
        );
    }

    // The transport parameters `start_session` generates (raw binding) must equal
    // a genuine 0.751 client's byte-for-byte; only the SCID (0x0f) is dynamic.
    // This guards the generation logic directly — the ClientHello tests above
    // inject a fixed TP via rbx_set_transport_params and never exercise it.
    #[test]
    fn generated_transport_params_match_real_client() {
        // SCID from the captured raw-variant ClientHello's 0x0f param (20 bytes).
        let scid = hex("13f52fe4dd463b0d6d0fbb54e920656d5e5b5a8b");
        // The full captured raw-variant TP (same vector the ClientHello tests inject).
        let captured = hex("0f1413f52fe4dd463b0d6d0fbb54e920656d5e5b5a8b\
050481e84800060481e84800070481e8480004048d5a1f1009024400010480004e20\
0e010820048000ffff11080000000100000001");
        let raw = build_rbx_transport_params(&scid, true);
        assert_eq!(
            raw, captured,
            "generated raw-binding transport params differ from genuine 0.751"
        );
        // The WebTransport binding is identical plus the 0x08 bidi-streams param,
        // inserted after 0x09 (initial_max_streams_uni).
        let wt = build_rbx_transport_params(&scid, false);
        assert_eq!(wt.len(), raw.len() + 4, "WT binding adds exactly the 0x08 param (4 bytes)");
        let bidi: [u8; 4] = [0x08, 0x02, 0x44, 0x00];
        assert!(
            wt.windows(4).any(|w| w == bidi),
            "WT binding must advertise initial_max_streams_bidi (0x08)"
        );
        assert!(
            !raw.windows(2).any(|w| w[0] == 0x08 && w == [0x08, 0x02]),
            "raw binding must NOT advertise 0x08 (fingerprint tell)"
        );
    }

    // RFC 9001 Appendix A.4 — Retry integrity tag known-answer.
    #[test]
    fn rfc9001_retry_integrity() {
        // pseudo = odcid_len || odcid || retry-without-tag(header+token)
        let odcid = hex("8394c8f03e515708");
        let header = hex("ff000000010008f067a5502a4262b574"); // first byte..SCID
        let token = hex("6f6b656e"); // "token"
        let tag = hex("04a265ba2eff4d829058fb3f0f2496ba");
        let mut pseudo = Vec::new();
        pseudo.push(odcid.len() as u8);
        pseudo.extend_from_slice(&odcid);
        pseudo.extend_from_slice(&header);
        pseudo.extend_from_slice(&token);
        let ok = unsafe { rbx_retry_integrity_ok(pseudo.as_ptr(), pseudo.len(), tag.as_ptr()) };
        assert_eq!(ok, 1, "RFC 9001 retry integrity tag must verify");
        // a corrupted tag must fail
        let mut bad = tag.clone();
        bad[0] ^= 1;
        let ok2 = unsafe { rbx_retry_integrity_ok(pseudo.as_ptr(), pseudo.len(), bad.as_ptr()) };
        assert_eq!(ok2, 0);
    }

    // AEAD seal/open round-trip with a packet-number nonce (self-consistency).
    #[test]
    fn aead_roundtrip() {
        let secret = hex("c00cf151ca5be075ed0ebfb5c80323c42d6b7db67881289af4008f1f6c357aea");
        let key = unsafe { rbx_pktkey_new(1, secret.as_ptr(), secret.len()) };
        let header = [0xc3u8, 0, 0, 0, 1, 8, 1, 2, 3, 4, 5, 6, 7, 8];
        let plaintext = b"rove rbx-rtcio payload";
        // buf = header | plaintext | tag-space
        let mut buf = Vec::new();
        buf.extend_from_slice(&header);
        buf.extend_from_slice(plaintext);
        buf.extend_from_slice(&[0u8; TAG_LEN]);
        let blen = buf.len();
        let rc = unsafe { rbx_pktkey_encrypt(key, 42, buf.as_mut_ptr(), blen, header.len()) };
        assert_eq!(rc, 0);
        assert_ne!(&buf[header.len()..header.len() + plaintext.len()], &plaintext[..]);
        // decrypt the payload region (ciphertext|tag)
        let mut payload = BytesMut::from(&buf[header.len()..]);
        let plen = payload.len();
        let n = unsafe {
            rbx_pktkey_decrypt(key, 42, header.as_ptr(), header.len(), payload.as_mut_ptr(), plen)
        };
        assert!(n > 0);
        payload.truncate(n as usize);
        assert_eq!(&payload[..], &plaintext[..]);
        unsafe { rbx_pktkey_free(key) };
    }
}
