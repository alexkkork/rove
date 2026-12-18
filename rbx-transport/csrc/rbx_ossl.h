/* rbx_ossl.h — OpenSSL 3.5 QUIC-TLS shim for byte-identical Roblox 0.751
 * rbx-rtcio handshakes, driven by quinn's crypto::Session.
 *
 * Two concerns live here, both kept out of Rust/bindgen:
 *   1. TLS 1.3 handshake configured to emit the exact 0.751 ClientHello,
 *      exposed through OpenSSL 3.5's native QUIC-TLS callback API.
 *   2. RFC 9001 QUIC packet protection (key derivation, AEAD, header
 *      protection) so quinn's PacketKey/HeaderKey can be thin wrappers.
 *
 * All functions are C-ABI and take/return plain integers and byte buffers.
 */
#ifndef RBX_OSSL_H
#define RBX_OSSL_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Protection levels, matching OSSL_RECORD_PROTECTION_LEVEL_*. */
#define RBX_LEVEL_INITIAL     0
#define RBX_LEVEL_EARLY       1
#define RBX_LEVEL_HANDSHAKE   2
#define RBX_LEVEL_APPLICATION 3

/* Direction for yielded secrets. */
#define RBX_DIR_READ  0
#define RBX_DIR_WRITE 1

/* Cipher ids (TLS 1.3). */
#define RBX_AEAD_AES128_GCM        1
#define RBX_AEAD_AES256_GCM        2
#define RBX_AEAD_CHACHA20_POLY1305 3

/* ---- TLS handshake (one per connection) ---- */

/* Create a configured client SSL for the given SNI (server IP string).
 * Returns an opaque handle or NULL on failure. */
void *rbx_ssl_new(const char *sni);
void rbx_ssl_free(void *conn);

/* Set the (already-encoded) QUIC transport parameters extension payload. */
int rbx_set_transport_params(void *conn, const uint8_t *tp, size_t tp_len);

/* Drive the handshake. Returns: 1 = finished, 0 = want more data,
 * negative = fatal error. Call after providing data and at start. */
int rbx_do_handshake(void *conn);

/* Pop the next buffered outgoing CRYPTO chunk. Writes its protection level
 * into *level. Returns bytes written (0 if none pending, i.e. drained). */
size_t rbx_take_outgoing(void *conn, uint32_t *level, uint8_t *buf, size_t cap);

/* Provide received CRYPTO plaintext at a protection level. */
int rbx_provide_data(void *conn, uint32_t level, const uint8_t *data, size_t len);

/* Pop a yielded traffic secret. On success returns secret length and fills
 * *level, *dir, *cipher. Returns 0 when none pending. */
size_t rbx_take_secret(void *conn, uint32_t *level, int *dir, int *cipher,
                       uint8_t *buf, size_t cap);

/* Peer transport parameters once received: bytes written, 0 if not yet. */
size_t rbx_peer_transport_params(void *conn, uint8_t *buf, size_t cap);

/* Negotiated ALPN: bytes written, 0 if none. */
size_t rbx_alpn(void *conn, uint8_t *buf, size_t cap);

/* 1 while still handshaking. */
int rbx_is_handshaking(void *conn);

/* RFC 5705 / QUIC exporter. 0 on success, negative on error. */
int rbx_export_keying_material(void *conn, uint8_t *out, size_t out_len,
                               const char *label, size_t label_len,
                               const uint8_t *context, size_t context_len);

/* Pending TLS alert code (0 if none). */
int rbx_alert(void *conn);

/* ---- QUIC packet protection (RFC 9001), independent of the SSL ---- */

/* Build a directional packet key from a traffic secret + cipher id.
 * Returns an opaque handle or NULL. */
void *rbx_pktkey_new(int cipher, const uint8_t *secret, size_t secret_len);
void rbx_pktkey_free(void *key);

/* Build the client/server Initial key for `dst_cid` (RFC 9001 §5.2).
 * `is_client_write` selects the "client in" vs "server in" secret for the
 * local write direction depending on `side` (0 = client, 1 = server).
 * `want_write` selects which directional key to return. */
void *rbx_initial_key(const uint8_t *dcid, size_t dcid_len, int side, int want_write);

size_t rbx_pktkey_tag_len(void *key);

/* AEAD-seal in place (quinn contract): `buf` holds
 * [header(header_len) | plaintext | tag-space(tag_len)]; the plaintext region
 * becomes ciphertext and the AEAD tag fills the trailing tag_len bytes. */
int rbx_pktkey_encrypt(void *key, uint64_t pn, uint8_t *buf, size_t buf_len,
                       size_t header_len);

/* AEAD-open in place: `header` is AAD; `payload` is ciphertext+tag, shrunk to
 * plaintext on success. Returns new plaintext length, or negative on failure. */
long rbx_pktkey_decrypt(void *key, uint64_t pn, const uint8_t *header,
                        size_t header_len, uint8_t *payload, size_t payload_len);

/* Header-protection mask: fills mask[0..5] from a 16-byte sample. */
int rbx_pktkey_hp_mask(void *key, const uint8_t *sample, uint8_t *mask);

/* Derive the next-generation 1-RTT secret ("quic ku"). Writes the new secret
 * to `out` (hash length) and returns its length, or 0 on error. */
size_t rbx_key_update(int cipher, const uint8_t *secret, size_t len, uint8_t *out);

/* RFC 9001 §5.8 Retry integrity check over the pseudo-packet; 1 if tag matches. */
int rbx_retry_integrity_ok(const uint8_t *pseudo, size_t pseudo_len, const uint8_t *tag16);

/* Test aid: dump the derived key/iv/hp for RFC 9001 known-answer checks. */
void rbx_pktkey_debug_dump(void *key, uint8_t *k, uint8_t *iv, uint8_t *hp, size_t *keylen);

#ifdef __cplusplus
}
#endif
#endif /* RBX_OSSL_H */
