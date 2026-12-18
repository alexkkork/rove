//! # rbx-transport
//!
//! A byte-identical reimplementation of Roblox's **`rbx-rtcio`** client
//! transport — the QUIC + HTTP/3 WebTransport stack that replaced RakNet.
//!
//! Modern Roblox servers negotiate a QUIC (ngtcp2) / HTTP-3 (nghttp3) transport
//! with TLS 1.3 Raw Public Keys (RFC 7250) over a custom UDP routing prefix
//! (RUPP). A client that wants to speak that protocol has to reproduce the real
//! client's handshake **exactly** — the server silently drops connections whose
//! ClientHello or QUIC transport parameters fall outside the precise set the
//! genuine client emits. This crate does that, built on [`quinn`]/[`quinn_proto`]
//! for the QUIC state machine with the TLS engine swapped out for OpenSSL 3.5.
//!
//! ## What's here
//!
//! Two independent layers, each usable on its own:
//!
//! * [`tls`] — the handshake. A thin [`quinn_proto::crypto`] backend
//!   ([`RbxClientConfig`] / [`RbxSession`]) over an OpenSSL 3.5 QUIC-TLS shim
//!   (`csrc/rbx_ossl.c`). It makes `quinn` emit a ClientHello and QUIC Initial
//!   that match a real 0.751 client byte for byte — same cipher list, same
//!   extension order, same transport-parameter set — with only the per-connection
//!   randoms (TLS random, X25519 key share, source connection id) differing.
//!   Requires the `rbx-rtcio` feature (on by default).
//!
//! * [`channels`] — the framing. Pure-Rust encode/decode for the bounded
//!   channel protocol layered on top of QUIC: QUIC varints, length-prefixed
//!   reliable frames, control-channel stream opens, unreliable datagrams, and
//!   the RUPP (`0x52555050`) routing prefix. No C, no OpenSSL; always built.
//!
//! ## Usage
//!
//! The handshake backend drops into `quinn` wherever a `rustls` config would go:
//!
//! ```ignore
//! use std::sync::Arc;
//! use rbx_transport::RbxClientConfig;
//!
//! // quinn drives QUIC; RbxClientConfig supplies the byte-identical TLS.
//! let crypto = Arc::new(RbxClientConfig);
//! let client_cfg = quinn::ClientConfig::new(crypto);
//! // endpoint.set_default_client_config(client_cfg);
//! // endpoint.connect(server_addr, server_ip_as_sni)?;
//! ```
//!
//! The channel layer stands alone for parsing/driving the post-handshake wire:
//!
//! ```
//! use rbx_transport::channels::{frame, FrameDecoder};
//!
//! let wire = frame(b"hello").unwrap();           // length-prefix a payload
//! let mut dec = FrameDecoder::new(1 << 20);
//! let msgs = dec.feed(&wire).unwrap();           // reassemble frames
//! assert_eq!(msgs, vec![b"hello".to_vec()]);
//! ```
//!
//! ## Building
//!
//! ```text
//! # needs a C toolchain + OpenSSL 3.5+ static libs
//! RBX_OPENSSL_DIR=/path/to/openssl-3.5-install cargo build
//!
//! # framing only, no C toolchain / OpenSSL:
//! cargo build --no-default-features
//! ```
//!
//! See `README.md` for the full architecture, the reverse-engineered pointer
//! chain into the live client, and the handshake-fidelity notes.

#![allow(clippy::missing_safety_doc)]

pub mod channels;

#[cfg(feature = "rbx-rtcio")]
pub mod tls;

#[cfg(feature = "rbx-rtcio")]
pub use tls::{RbxClientConfig, RbxSession};
