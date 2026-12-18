# rbx-transport

A byte-identical, open reimplementation of Roblox's **`rbx-rtcio`** client
transport — the QUIC / HTTP-3 WebTransport stack that replaced RakNet.

Built on [`quinn`](https://github.com/quinn-rs/quinn) for the QUIC state machine,
with the TLS engine swapped out for **OpenSSL 3.5** so the handshake it emits
matches a genuine Roblox client *to the byte*.

```text
rbx-transport
├── src/tls.rs        quinn crypto backend  →  byte-identical TLS 1.3 handshake   (feature: rbx-rtcio)
├── csrc/rbx_ossl.c   OpenSSL 3.5 QUIC-TLS shim (ClientHello shaping + RFC 9001)  (feature: rbx-rtcio)
└── src/channels.rs   pure-Rust channel / RUPP framing                            (always built)
```

## Why this exists

A modern Roblox server negotiates QUIC (ngtcp2) + HTTP/3 (nghttp3) with TLS 1.3
**Raw Public Keys** (RFC 7250), optional `X25519MLKEM768` key exchange, and a
custom UDP routing prefix (**RUPP**, magic `0x52555050`). The server is strict:
a ClientHello whose cipher list, extension order, or QUIC transport-parameter
set differs from the real client's — even by one unexpected parameter — is
**silently dropped**. Off-the-shelf QUIC stacks (quinn + rustls, quiche, …) all
produce a recognizably different handshake and never get past the Initial.

So the goal here is not "a QUIC client that works," it's "a QUIC client whose
first flight is indistinguishable from the real one." Everything in `src/tls.rs`
and `csrc/rbx_ossl.c` exists to make the handshake *exact*.

## Architecture

### 1. The handshake — `tls.rs` + `csrc/rbx_ossl.c`

quinn is perfectly happy to drive QUIC as long as something implements its
[`quinn_proto::crypto`](https://docs.rs/quinn-proto) traits. The default backend
is rustls; this crate provides a different one:

| quinn trait            | this crate            | backing                                   |
| ---------------------- | --------------------- | ----------------------------------------- |
| `crypto::ClientConfig` | `RbxClientConfig`     | configures the SSL + rebuilds the TP set  |
| `crypto::Session`      | `RbxSession`          | drives the OpenSSL 3.5 QUIC-TLS callbacks |
| `crypto::PacketKey`    | `RbxPacketKey`        | RFC 9001 AEAD (AES-128/256-GCM, ChaCha20) |
| `crypto::HeaderKey`    | `RbxHeaderKey`        | RFC 9001 header protection                |

OpenSSL **3.5** is the first release with the native QUIC-TLS callback API
(`SSL_set_quic_tls_cbs`), which is what lets a TLS 1.3 stack feed QUIC its
handshake records and traffic secrets without a bespoke record layer. The C shim
(`csrc/rbx_ossl.c`, ~590 lines) is kept thin and off the Rust/bindgen path; it
owns exactly two concerns:

1. **ClientHello shaping** — the SSL is configured to emit the exact 0.751
   cipher suites, groups, signature algorithms, ALPN, and extension ordering,
   with TLS 1.3 Raw Public Keys for both client and server certificates.
2. **RFC 9001 packet protection** — key derivation (`hkdf-expand-label` with the
   `quic key` / `quic iv` / `quic hp` labels), AEAD, and header-protection masks,
   so the Rust `PacketKey` / `HeaderKey` are thin wrappers over proven code.

`RbxClientConfig::start_session` also rebuilds the QUIC **transport parameters**
from scratch rather than trusting quinn's encoder — quinn emits a GREASE
parameter plus a few params (`0x03` max_udp_payload, `0x08` max_streams_bidi) the
real client never sends. Only the client's own source connection id (`0x0f`) is
dynamic; everything else is pinned to the genuine client's values:

| ID     | Parameter                      | Value         |
| ------ | ------------------------------ | ------------- |
| `0x0f` | initial_source_connection_id   | *(per conn)*  |
| `0x05` | initial_max_stream_data_bidi_local  | 32 000 000  |
| `0x06` | initial_max_stream_data_bidi_remote | 32 000 000  |
| `0x07` | initial_max_stream_data_uni    | 32 000 000    |
| `0x04` | initial_max_data               | 224 002 320   |
| `0x09` | initial_max_streams_uni        | 1024          |
| `0x01` | max_idle_timeout               | 20 000 ms     |
| `0x0e` | active_connection_id_limit     | 8             |

The test `clienthello_matches_real_client` asserts the emitted ClientHello is
equal to a captured genuine-client ClientHello, except the two fields that *must*
differ per connection (the 32-byte TLS random and the X25519 key share).

### 2. The framing — `channels.rs`

Once the QUIC connection is up, Roblox layers a bounded channel protocol on top.
`channels.rs` is pure Rust (no C, no OpenSSL — always built) and handles the wire
format only:

- **QUIC varints** (RFC 9000 §16) — the top two bits of the first byte give the width.
- **Reliable frames** — length-prefixed payloads on numbered streams, with a
  `FrameDecoder` that reassembles across packet boundaries and bounds memory.
- **Control channel** (`0x6374_726c` = `"ctrl"`) stream-open records.
- **Unreliable datagrams** with network-endian headers.
- **RUPP** (`0x52555050`) routing-prefix parsing, preserving unknown TLV fields.

## Usage

The handshake backend drops into quinn wherever a rustls config would go:

```rust,ignore
use std::sync::Arc;
use rbx_transport::RbxClientConfig;

// quinn drives QUIC; RbxClientConfig supplies the byte-identical TLS.
let crypto = Arc::new(RbxClientConfig);
let client_cfg = quinn::ClientConfig::new(crypto);

// endpoint.set_default_client_config(client_cfg);
// Roblox uses the server IP (not a hostname) as the TLS SNI.
// endpoint.connect(server_addr, &server_ip.to_string())?;
```

The channel layer stands on its own for parsing/driving the post-handshake wire:

```rust
use rbx_transport::channels::{frame, FrameDecoder};

let wire = frame(b"hello").unwrap();      // length-prefix a payload
let mut dec = FrameDecoder::new(1 << 20);
assert_eq!(dec.feed(&wire).unwrap(), vec![b"hello".to_vec()]);
```

## Building

The `rbx-rtcio` feature (on by default) needs a **C toolchain** and
**OpenSSL 3.5+ static libraries** (`libssl.a` + `libcrypto.a`, built with the
QUIC-TLS API — `Configure ... no-shared`). Point the build at the install root:

```sh
RBX_OPENSSL_DIR=/path/to/openssl-3.5-install cargo build
RBX_OPENSSL_DIR=/path/to/openssl-3.5-install cargo test   # includes the byte-identity test
```

Environment knobs (see `build.rs`):

| Variable               | Purpose                                                        |
| ---------------------- | -------------------------------------------------------------- |
| `RBX_OPENSSL_DIR`      | OpenSSL 3.5 static install root (has `lib/` + `include/`).     |
| `RBX_OPENSSL_LIBS`     | Override archive base names, e.g. `ssl,crypto` or `libssl,libcrypto` (MSVC). |
| `RBX_SHIM_PREBUILT_DIR`| Use a prebuilt `librbx_ossl.a` instead of compiling the C.     |

To build just the pure-Rust framing with no C toolchain or OpenSSL:

```sh
cargo build --no-default-features
```

Linux is the primary target; the per-OS link flags in `build.rs` cover
Windows (MSVC), macOS/iOS, and Android as well.

## Protocol reference

The real client's transport is reached, structurally, as:

```text
NetworkClient → ClientReplicator → RbxTransportConnection
  → RtcAppConnection → RtcIoClientConnection
    → QuicMultiplexedConnection / QuicClientConnection
      → ClientConnCtx → ngtcp2_conn → OpenSSL (RFC 9001 1-RTT key material)
```

The exact per-build offsets along that chain (and much more Roblox internals
reverse-engineering) live at **<https://offsets.rove.wtf>**. This crate is the
*client* side — it implements the protocol rather than reading it out of a
running client — so the numbers aren't needed to use it; they're there if you
want to diff this implementation against a live client.

## License

Rove License — see [`../LICENSE`](../LICENSE).
