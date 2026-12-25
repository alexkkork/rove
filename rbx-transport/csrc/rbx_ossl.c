/* rbx_ossl.c — see rbx_ossl.h. OpenSSL 3.5 QUIC-TLS + RFC 9001 crypto shim. */
#include "rbx_ossl.h"

#include <openssl/ssl.h>
#include <openssl/evp.h>
#include <openssl/kdf.h>
#include <openssl/core_names.h>
#include <openssl/core_dispatch.h>
#include <openssl/rand.h>
#include <openssl/err.h>
#include <stdio.h>
#include <string.h>
#include <stdlib.h>

/* ===================== RFC 9001 packet protection ===================== */

typedef struct {
    int cipher;           /* RBX_AEAD_* */
    size_t keylen;        /* 16 or 32 */
    size_t taglen;        /* 16 */
    unsigned char key[32];
    unsigned char iv[12];
    unsigned char hp[32];
    const char *aead_name;
    const char *hp_name;  /* header-protection cipher */
} RbxPktKey;

static const EVP_MD *md_for_cipher(int cipher) {
    if (cipher == RBX_AEAD_AES256_GCM) return EVP_sha384();
    return EVP_sha256(); /* AES128_GCM, CHACHA20 */
}

/* HKDF-Extract(salt, ikm) -> prk (md-length). Returns prk length or 0. */
static size_t hkdf_extract(const EVP_MD *md, const unsigned char *salt, size_t salt_len,
                           const unsigned char *ikm, size_t ikm_len, unsigned char *out) {
    EVP_KDF *kdf = EVP_KDF_fetch(NULL, "HKDF", NULL);
    if (!kdf) return 0;
    EVP_KDF_CTX *ctx = EVP_KDF_CTX_new(kdf);
    EVP_KDF_free(kdf);
    if (!ctx) return 0;
    int mode = EVP_KDF_HKDF_MODE_EXTRACT_ONLY;
    OSSL_PARAM params[5], *p = params;
    *p++ = OSSL_PARAM_construct_int(OSSL_KDF_PARAM_MODE, &mode);
    *p++ = OSSL_PARAM_construct_utf8_string(OSSL_KDF_PARAM_DIGEST,
                                            (char *)EVP_MD_get0_name(md), 0);
    *p++ = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_SALT,
                                             (void *)salt, salt_len);
    *p++ = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_KEY,
                                             (void *)ikm, ikm_len);
    *p = OSSL_PARAM_construct_end();
    size_t len = (size_t)EVP_MD_get_size(md);
    int ok = EVP_KDF_derive(ctx, out, len, params) > 0;
    EVP_KDF_CTX_free(ctx);
    return ok ? len : 0;
}

/* HKDF-Expand-Label (TLS 1.3 / RFC 9001). Context is always empty here. */
static int hkdf_expand_label(const EVP_MD *md, const unsigned char *secret, size_t secret_len,
                             const char *label, unsigned char *out, size_t out_len) {
    /* HkdfLabel = uint16 length || (1+6+labellen) "tls13 "+label || uint8 0 */
    unsigned char info[2 + 1 + 255 + 1];
    size_t ll = strlen(label);
    size_t full = 6 + ll; /* "tls13 " + label */
    if (full > 255) return 0;
    size_t n = 0;
    info[n++] = (unsigned char)(out_len >> 8);
    info[n++] = (unsigned char)(out_len & 0xff);
    info[n++] = (unsigned char)full;
    memcpy(info + n, "tls13 ", 6); n += 6;
    memcpy(info + n, label, ll); n += ll;
    info[n++] = 0; /* empty context */

    EVP_KDF *kdf = EVP_KDF_fetch(NULL, "HKDF", NULL);
    if (!kdf) return 0;
    EVP_KDF_CTX *ctx = EVP_KDF_CTX_new(kdf);
    EVP_KDF_free(kdf);
    if (!ctx) return 0;
    int mode = EVP_KDF_HKDF_MODE_EXPAND_ONLY;
    OSSL_PARAM params[5], *p = params;
    *p++ = OSSL_PARAM_construct_int(OSSL_KDF_PARAM_MODE, &mode);
    *p++ = OSSL_PARAM_construct_utf8_string(OSSL_KDF_PARAM_DIGEST,
                                            (char *)EVP_MD_get0_name(md), 0);
    *p++ = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_KEY,
                                             (void *)secret, secret_len);
    *p++ = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_INFO, info, n);
    *p = OSSL_PARAM_construct_end();
    int ok = EVP_KDF_derive(ctx, out, out_len, params) > 0;
    EVP_KDF_CTX_free(ctx);
    return ok;
}

static void pktkey_fill(RbxPktKey *k, int cipher, const unsigned char *secret, size_t secret_len) {
    const EVP_MD *md = md_for_cipher(cipher);
    k->cipher = cipher;
    k->taglen = 16;
    if (cipher == RBX_AEAD_AES128_GCM) { k->keylen = 16; k->aead_name = "AES-128-GCM"; k->hp_name = "AES-128-ECB"; }
    else if (cipher == RBX_AEAD_AES256_GCM) { k->keylen = 32; k->aead_name = "AES-256-GCM"; k->hp_name = "AES-256-ECB"; }
    else { k->keylen = 32; k->aead_name = "ChaCha20-Poly1305"; k->hp_name = "ChaCha20"; }
    hkdf_expand_label(md, secret, secret_len, "quic key", k->key, k->keylen);
    hkdf_expand_label(md, secret, secret_len, "quic iv", k->iv, 12);
    hkdf_expand_label(md, secret, secret_len, "quic hp", k->hp, k->keylen);
}

void *rbx_pktkey_new(int cipher, const uint8_t *secret, size_t secret_len) {
    RbxPktKey *k = calloc(1, sizeof(*k));
    if (!k) return NULL;
    pktkey_fill(k, cipher, secret, secret_len);
    return k;
}

void rbx_pktkey_free(void *key) { free(key); }

static const unsigned char QUIC_V1_SALT[20] = {
    0x38,0x76,0x2c,0xf7,0xf5,0x59,0x34,0xb3,0x4d,0x17,
    0x9a,0xe6,0xa4,0xc8,0x0c,0xad,0xcc,0xbb,0x7f,0x0a
};

void *rbx_initial_key(const uint8_t *dcid, size_t dcid_len, int side, int want_write) {
    unsigned char initial_secret[48];
    const EVP_MD *md = EVP_sha256();
    size_t il = hkdf_extract(md, QUIC_V1_SALT, sizeof(QUIC_V1_SALT), dcid, dcid_len, initial_secret);
    if (!il) return NULL;
    unsigned char client_sec[32], server_sec[32];
    hkdf_expand_label(md, initial_secret, il, "client in", client_sec, 32);
    hkdf_expand_label(md, initial_secret, il, "server in", server_sec, 32);
    /* local write uses our own side's secret; read uses the peer's */
    int use_client = (side == 0) ? want_write : !want_write; /* side 0 = client */
    const unsigned char *sec = use_client ? client_sec : server_sec;
    return rbx_pktkey_new(RBX_AEAD_AES128_GCM, sec, 32);
}

size_t rbx_pktkey_tag_len(void *key) { return ((RbxPktKey *)key)->taglen; }

static void nonce_for_pn(const RbxPktKey *k, uint64_t pn, unsigned char nonce[12]) {
    memcpy(nonce, k->iv, 12);
    for (int i = 0; i < 8; i++)
        nonce[11 - i] ^= (unsigned char)(pn >> (8 * i));
}

int rbx_pktkey_encrypt(void *key, uint64_t pn, uint8_t *buf, size_t buf_len, size_t header_len) {
    RbxPktKey *k = key;
    unsigned char nonce[12];
    nonce_for_pn(k, pn, nonce);
    /* quinn passes buf = [header | plaintext | tag-space]; tag fills the tail */
    if (buf_len < header_len + k->taglen) return -1;
    size_t pt_len = buf_len - header_len - k->taglen;
    EVP_CIPHER *c = EVP_CIPHER_fetch(NULL, k->aead_name, NULL);
    if (!c) return -1;
    EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
    int rc = -1, outl = 0;
    if (!ctx) { EVP_CIPHER_free(c); return -1; }
    if (EVP_EncryptInit_ex2(ctx, c, k->key, nonce, NULL) != 1) goto done;
    if (EVP_EncryptUpdate(ctx, NULL, &outl, buf, (int)header_len) != 1) goto done; /* AAD */
    if (EVP_EncryptUpdate(ctx, buf + header_len, &outl, buf + header_len, (int)pt_len) != 1) goto done;
    int tmp = 0;
    if (EVP_EncryptFinal_ex(ctx, buf + header_len + outl, &tmp) != 1) goto done;
    {
        OSSL_PARAM tp[2];
        tp[0] = OSSL_PARAM_construct_octet_string(OSSL_CIPHER_PARAM_AEAD_TAG,
                                                  buf + header_len + pt_len, k->taglen);
        tp[1] = OSSL_PARAM_construct_end();
        if (EVP_CIPHER_CTX_get_params(ctx, tp) != 1) goto done;
    }
    rc = 0;
done:
    EVP_CIPHER_CTX_free(ctx);
    EVP_CIPHER_free(c);
    return rc;
}

long rbx_pktkey_decrypt(void *key, uint64_t pn, const uint8_t *header, size_t header_len,
                        uint8_t *payload, size_t payload_len) {
    RbxPktKey *k = key;
    if (payload_len < k->taglen) return -1;
    size_t ct_len = payload_len - k->taglen;
    unsigned char nonce[12];
    nonce_for_pn(k, pn, nonce);
    EVP_CIPHER *c = EVP_CIPHER_fetch(NULL, k->aead_name, NULL);
    if (!c) return -1;
    EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
    long rc = -1; int outl = 0;
    if (!ctx) { EVP_CIPHER_free(c); return -1; }
    if (EVP_DecryptInit_ex2(ctx, c, k->key, nonce, NULL) != 1) goto done;
    if (EVP_DecryptUpdate(ctx, NULL, &outl, header, (int)header_len) != 1) goto done;
    if (EVP_DecryptUpdate(ctx, payload, &outl, payload, (int)ct_len) != 1) goto done;
    {
        OSSL_PARAM tp[2];
        tp[0] = OSSL_PARAM_construct_octet_string(OSSL_CIPHER_PARAM_AEAD_TAG,
                                                  payload + ct_len, k->taglen);
        tp[1] = OSSL_PARAM_construct_end();
        if (EVP_CIPHER_CTX_set_params(ctx, tp) != 1) goto done;
    }
    int tmp = 0;
    if (EVP_DecryptFinal_ex(ctx, payload + outl, &tmp) != 1) goto done;
    rc = (long)ct_len;
done:
    EVP_CIPHER_CTX_free(ctx);
    EVP_CIPHER_free(c);
    return rc;
}

/* RFC 9001 §5.8 Retry integrity: AES-128-GCM over the pseudo-packet (as AAD,
 * empty plaintext) with the fixed QUIC v1 key/nonce; compare to the 16-byte tag.
 * Returns 1 if the tag matches, 0 otherwise. */
int rbx_retry_integrity_ok(const uint8_t *pseudo, size_t pseudo_len, const uint8_t *tag16) {
    static const unsigned char key[16] = {0xbe,0x0c,0x69,0x0b,0x9f,0x66,0x57,0x5a,
                                          0x1d,0x76,0x6b,0x54,0xe3,0x68,0xc8,0x4e};
    static const unsigned char nonce[12] = {0x46,0x15,0x99,0xd3,0x5d,0x63,0x2b,0xf2,
                                            0x23,0x98,0x25,0xbb};
    EVP_CIPHER *c = EVP_CIPHER_fetch(NULL, "AES-128-GCM", NULL);
    if (!c) return 0;
    EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
    int rc = 0, outl = 0;
    unsigned char tag[16];
    if (!ctx) { EVP_CIPHER_free(c); return 0; }
    if (EVP_EncryptInit_ex2(ctx, c, key, nonce, NULL) != 1) goto done;
    if (EVP_EncryptUpdate(ctx, NULL, &outl, pseudo, (int)pseudo_len) != 1) goto done;
    if (EVP_EncryptFinal_ex(ctx, NULL, &outl) != 1) goto done;
    {
        OSSL_PARAM tp[2];
        tp[0] = OSSL_PARAM_construct_octet_string(OSSL_CIPHER_PARAM_AEAD_TAG, tag, 16);
        tp[1] = OSSL_PARAM_construct_end();
        if (EVP_CIPHER_CTX_get_params(ctx, tp) != 1) goto done;
    }
    rc = CRYPTO_memcmp(tag, tag16, 16) == 0 ? 1 : 0;
done:
    EVP_CIPHER_CTX_free(ctx);
    EVP_CIPHER_free(c);
    return rc;
}

/* Test aid: expose the derived key/iv/hp so RFC 9001 vectors can be checked. */
void rbx_pktkey_debug_dump(void *key, uint8_t *k, uint8_t *iv, uint8_t *hp, size_t *keylen) {
    RbxPktKey *p = key;
    memcpy(k, p->key, p->keylen);
    memcpy(iv, p->iv, 12);
    memcpy(hp, p->hp, p->keylen);
    *keylen = p->keylen;
}

size_t rbx_key_update(int cipher, const uint8_t *secret, size_t len, uint8_t *out) {
    const EVP_MD *md = md_for_cipher(cipher);
    size_t sl = (size_t)EVP_MD_get_size(md);
    if (len != sl) return 0;
    if (!hkdf_expand_label(md, secret, len, "quic ku", out, sl)) return 0;
    return sl;
}

int rbx_pktkey_hp_mask(void *key, const uint8_t *sample, uint8_t *mask) {
    RbxPktKey *k = key;
    EVP_CIPHER *c = EVP_CIPHER_fetch(NULL, k->hp_name, NULL);
    if (!c) return -1;
    EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
    int rc = -1, outl = 0;
    if (!ctx) { EVP_CIPHER_free(c); return -1; }
    if (k->cipher == RBX_AEAD_CHACHA20_POLY1305) {
        /* ChaCha20: key = hp, iv = 16-byte sample (counter||nonce); encrypt 5 zero bytes */
        unsigned char zeros[5] = {0,0,0,0,0};
        if (EVP_EncryptInit_ex2(ctx, c, k->hp, sample, NULL) != 1) goto done;
        if (EVP_EncryptUpdate(ctx, mask, &outl, zeros, 5) != 1) goto done;
    } else {
        /* AES-ECB: encrypt the 16-byte sample, take first 5 bytes */
        unsigned char out16[32];
        if (EVP_EncryptInit_ex2(ctx, c, k->hp, NULL, NULL) != 1) goto done;
        EVP_CIPHER_CTX_set_padding(ctx, 0);
        if (EVP_EncryptUpdate(ctx, out16, &outl, sample, 16) != 1) goto done;
        memcpy(mask, out16, 5);
    }
    rc = 0;
done:
    EVP_CIPHER_CTX_free(ctx);
    EVP_CIPHER_free(c);
    return rc;
}

/* ===================== TLS 1.3 handshake (OpenSSL QUIC) ===================== */

typedef struct { uint32_t level; unsigned char *data; size_t len; } OutChunk;
typedef struct { uint32_t level; int dir; int cipher; unsigned char sec[48]; size_t len; } SecretItem;

typedef struct {
    SSL_CTX *ctx;
    SSL *ssl;
    uint32_t write_level;
    uint32_t read_level;
    /* outgoing crypto queue */
    OutChunk out[32];
    size_t out_head, out_tail;
    /* incoming crypto FIFO */
    unsigned char *in_buf;
    size_t in_len, in_cap, in_consumed;
    /* yielded secrets queue */
    SecretItem secrets[16];
    size_t sec_head, sec_tail;
    /* peer transport params */
    unsigned char *peer_tp; size_t peer_tp_len;
    /* our own transport params — OpenSSL does NOT copy the buffer passed to
     * SSL_set_quic_tls_transport_params, it keeps the pointer and reads it when
     * the ClientHello is built, so we must own it for the connection lifetime. */
    unsigned char *own_tp;
    /* per-connection copy of custom extension ff02: bytes [26..28] are a
     * per-connection random seed, so this must NOT be shared across concurrent
     * connections (that would send identical seeds from one process). Filled
     * from ext_ff02_template in rbx_ssl_new_ex and read back by ext_add. */
    unsigned char ext_ff02[58];
    int alert;
} RbxConn;

static int cipher_id_of(SSL *ssl) {
    const SSL_CIPHER *c = SSL_get_current_cipher(ssl);
    if (!c) return RBX_AEAD_AES256_GCM;
    switch (SSL_CIPHER_get_protocol_id(c)) {
        case 0x1301: return RBX_AEAD_AES128_GCM;
        case 0x1302: return RBX_AEAD_AES256_GCM;
        case 0x1303: return RBX_AEAD_CHACHA20_POLY1305;
        default: return RBX_AEAD_AES256_GCM;
    }
}

static RbxConn *conn_of(SSL *ssl) { return (RbxConn *)SSL_get_app_data(ssl); }

/* --- QUIC-TLS callbacks --- */
static int cb_crypto_send(SSL *ssl, const unsigned char *buf, size_t buf_len,
                          size_t *consumed, void *arg) {
    (void)arg;
    RbxConn *c = conn_of(ssl);
    if ((c->out_tail + 1) % 32 == c->out_head) { *consumed = 0; return 0; }
    OutChunk *ch = &c->out[c->out_tail];
    ch->data = malloc(buf_len);
    if (!ch->data) { *consumed = 0; return 0; }
    memcpy(ch->data, buf, buf_len);
    ch->len = buf_len;
    ch->level = c->write_level;
    c->out_tail = (c->out_tail + 1) % 32;
    *consumed = buf_len;
    return 1;
}

static int cb_crypto_recv_rcd(SSL *ssl, const unsigned char **buf, size_t *bytes_read, void *arg) {
    (void)arg;
    RbxConn *c = conn_of(ssl);
    size_t avail = c->in_len - c->in_consumed;
    *buf = c->in_buf + c->in_consumed;
    *bytes_read = avail;
    return 1;
}

static int cb_crypto_release_rcd(SSL *ssl, size_t bytes_read, void *arg) {
    (void)arg;
    RbxConn *c = conn_of(ssl);
    c->in_consumed += bytes_read;
    if (c->in_consumed >= c->in_len) { c->in_len = 0; c->in_consumed = 0; }
    return 1;
}

static int cb_yield_secret(SSL *ssl, uint32_t prot_level, int direction,
                           const unsigned char *secret, size_t secret_len, void *arg) {
    (void)arg;
    RbxConn *c = conn_of(ssl);
    if ((c->sec_tail + 1) % 16 == c->sec_head) return 0;
    SecretItem *s = &c->secrets[c->sec_tail];
    s->level = prot_level;
    s->dir = direction;
    s->cipher = cipher_id_of(ssl);
    s->len = secret_len > 48 ? 48 : secret_len;
    memcpy(s->sec, secret, s->len);
    c->sec_tail = (c->sec_tail + 1) % 16;
    if (direction == RBX_DIR_WRITE) c->write_level = prot_level;
    else c->read_level = prot_level;
    return 1;
}

static int cb_got_transport_params(SSL *ssl, const unsigned char *params,
                                   size_t params_len, void *arg) {
    (void)arg;
    RbxConn *c = conn_of(ssl);
    free(c->peer_tp);
    c->peer_tp = malloc(params_len ? params_len : 1);
    if (!c->peer_tp) return 0;
    memcpy(c->peer_tp, params, params_len);
    c->peer_tp_len = params_len;
    return 1;
}

static int cb_alert(SSL *ssl, unsigned char alert_code, void *arg) {
    (void)arg;
    conn_of(ssl)->alert = alert_code;
    return 1;
}

/* custom ClientHello extensions 0xff00 / 0xff02 (match 0.751 exactly) */
/* The client's replication capability mask, a little-endian u64 (here
 * 0x102ddbc750b3189e). It is NOT a device id: the value has every bit the real
 * client's mask builder (sub_102784304) sets unconditionally, and the server
 * answers with its own mask in the same extension (seen live 21 Dec:
 * 0x1a2dd9c750f0188c). The two are ANDed, so random values switch protocol
 * features on and off at random, which is why they broke joins. Rove copies the
 * real client's mask, so it advertises features it may not implement. */
static const unsigned char ext_ff00[8]  = {0x9e,0x18,0xb3,0x50,0xc7,0xdb,0x2d,0x10};
/* Bytes [26..28] are a per-connection value that differs on every real
 * handshake (observed bf f3 18 / 3d bf 3c / 39 6b 0e across captures); it is
 * randomized per connection in rbx_ssl_new rather than baked. This is a
 * read-only TEMPLATE; the live per-connection copy lives in RbxConn.ext_ff02
 * so concurrent connections do not share (and race on) one seed buffer. */
static const unsigned char ext_ff02_template[58] = {
 0x9e,0x18,0xb3,0x50,0xc7,0xdb,0x2d,0x10, 0,0,0,0,0,0,0,0,
 0x01,0x00,0x01,0x00, 0,0,0,0,0,0, 0xbf,0xf3,0x18,0,0,
 0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0};
static int ext_add(SSL *s, unsigned int ext, unsigned int ctx, const unsigned char **out,
                   size_t *outlen, X509 *x, size_t idx, int *al, void *arg) {
    (void)ctx;(void)x;(void)idx;(void)al;(void)arg;
    if (ext == 65280) { *out = ext_ff00; *outlen = sizeof(ext_ff00); return 1; }
    if (ext == 65282) {
        RbxConn *c = conn_of(s);
        /* Serve this connection's own seeded copy; fall back to the template
         * only defensively (app_data is always set before the handshake). */
        *out = c ? c->ext_ff02 : ext_ff02_template;
        *outlen = sizeof(ext_ff02_template);
        return 1;
    }
    return 0;
}
static void ext_free(SSL *s, unsigned int e, unsigned int c, const unsigned char *o, void *a) {
    (void)s;(void)e;(void)c;(void)o;(void)a;
}
/* The server echoes ff00/ff02 back in its EncryptedExtensions (ff02 =
 * RbxTransportPeerClockTlsSeed, the peer's clock seed). Without a parse callback
 * registered for the server-side context, OpenSSL rejects the echo as an
 * unsolicited extension ("bad extension", alert 47). Accept it here. */
static int ext_parse(SSL *s, unsigned int ext, unsigned int ctx, const unsigned char *in,
                     size_t inlen, X509 *x, size_t idx, int *al, void *arg) {
    (void)s;(void)ctx;(void)x;(void)idx;(void)al;(void)arg;
    if (ext == 65280 && getenv("ROVE_RAW_DEBUG")) {
        fprintf(stderr, "[raw] server ff00 (%zu bytes):", inlen);
        for (size_t i = 0; i < inlen && i < 16; i++) fprintf(stderr, " %02x", in[i]);
        fprintf(stderr, "\n");
    }
    return 1; /* accept */
}

static const OSSL_DISPATCH QTLS_CBS[] = {
    { OSSL_FUNC_SSL_QUIC_TLS_CRYPTO_SEND,        (void (*)(void))cb_crypto_send },
    { OSSL_FUNC_SSL_QUIC_TLS_CRYPTO_RECV_RCD,    (void (*)(void))cb_crypto_recv_rcd },
    { OSSL_FUNC_SSL_QUIC_TLS_CRYPTO_RELEASE_RCD, (void (*)(void))cb_crypto_release_rcd },
    { OSSL_FUNC_SSL_QUIC_TLS_YIELD_SECRET,       (void (*)(void))cb_yield_secret },
    { OSSL_FUNC_SSL_QUIC_TLS_GOT_TRANSPORT_PARAMS, (void (*)(void))cb_got_transport_params },
    { OSSL_FUNC_SSL_QUIC_TLS_ALERT,              (void (*)(void))cb_alert },
    { 0, NULL }
};

void *rbx_ssl_new_ex(const char *sni, int alpn_raw) {
    RbxConn *c = calloc(1, sizeof(*c));
    if (!c) return NULL;
    c->write_level = RBX_LEVEL_INITIAL;
    c->read_level = RBX_LEVEL_INITIAL;
    c->ctx = SSL_CTX_new(TLS_method());
    if (!c->ctx) { free(c); return NULL; }
    SSL_CTX_set_min_proto_version(c->ctx, TLS1_3_VERSION);
    SSL_CTX_set_max_proto_version(c->ctx, TLS1_3_VERSION);
    SSL_CTX_set_ciphersuites(c->ctx, "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256");
    SSL_CTX_set1_groups_list(c->ctx, "x25519");
    {
        static const unsigned char sct[] = {2}; /* raw public key */
        SSL_CTX_set1_server_cert_type(c->ctx, sct, sizeof(sct));
    }
    /* Seed this connection's own ff02 copy (not the shared template), so
     * concurrent connections each get an independent per-connection value. */
    memcpy(c->ext_ff02, ext_ff02_template, sizeof(c->ext_ff02));
    RAND_bytes(&c->ext_ff02[26], 3);
    /* Send in ClientHello AND accept the server's echo in EncryptedExtensions
     * (and ServerHello, defensively) via the parse callback. */
    unsigned int ext_ctx = SSL_EXT_CLIENT_HELLO
                         | SSL_EXT_TLS1_3_ENCRYPTED_EXTENSIONS
                         | SSL_EXT_TLS1_3_SERVER_HELLO;
    SSL_CTX_add_custom_ext(c->ctx, 65280, ext_ctx, ext_add, ext_free, NULL, ext_parse, NULL);
    SSL_CTX_add_custom_ext(c->ctx, 65282, ext_ctx, ext_add, ext_free, NULL, ext_parse, NULL);
    /* server cert is pinned by SHA-256 at the quinn layer, not verified here */
    SSL_CTX_set_verify(c->ctx, SSL_VERIFY_NONE, NULL);

    c->ssl = SSL_new(c->ctx);
    if (!c->ssl) { SSL_CTX_free(c->ctx); free(c); return NULL; }
    SSL_set_app_data(c->ssl, c);
    SSL_set_connect_state(c->ssl);
    if (SSL_set_quic_tls_cbs(c->ssl, QTLS_CBS, NULL) != 1) { rbx_ssl_free(c); return NULL; }
    {
        /* ALPN protocol id, XOR-obfuscated (key 0x5a) so the cleartext literal
         * is absent from the binary image; reconstructed on the stack
         * immediately before use and never stored in cleartext.
         *
         * alpn_raw selects the genuine 0.751 client's binding:
         *   0 ("h3")        -> the WebTransport (RtcIoWt) variant: the server
         *                      negotiates HTTP/3 WebTransport, which the
         *                      wtransport stack drives. Used as the fallback.
         *   1 ("rbx-rtcio") -> the raw RtcIoQuic variant (the real client's
         *                      default): the server negotiates the bare RTC/IO
         *                      channel protocol, which quic_mux drives directly
         *                      over QUIC streams+datagrams (no HTTP/3).
         * Either way the TLS ClientHello (cipher list, extension order, key
         * share, transport params) matches the real client byte-for-byte. */
        static const unsigned char enc_h3[2]  = {0x32,0x69};                               /* "h3" ^ 0x5a */
        static const unsigned char enc_rtc[9] = {0x28,0x38,0x22,0x77,0x28,0x2e,0x39,0x33,0x35}; /* "rbx-rtcio" ^ 0x5a */
        const unsigned char *enc = alpn_raw ? enc_rtc : enc_h3;
        size_t enc_len = alpn_raw ? sizeof(enc_rtc) : sizeof(enc_h3);
        unsigned char alpn[1 + sizeof(enc_rtc)];
        size_t ai;
        alpn[0] = (unsigned char)enc_len;
        for (ai = 0; ai < enc_len; ai++) alpn[ai + 1] = (unsigned char)(enc[ai] ^ 0x5a);
        SSL_set_alpn_protos(c->ssl, alpn, (unsigned int)(enc_len + 1));
    }
    if (sni && *sni) SSL_set_tlsext_host_name(c->ssl, sni);
    return c;
}

/* Back-compat: the WebTransport (ALPN "h3") variant. */
void *rbx_ssl_new(const char *sni) {
    return rbx_ssl_new_ex(sni, 0);
}

void rbx_ssl_free(void *conn) {
    RbxConn *c = conn;
    if (!c) return;
    for (size_t i = c->out_head; i != c->out_tail; i = (i + 1) % 32) free(c->out[i].data);
    free(c->in_buf);
    free(c->peer_tp);
    free(c->own_tp);
    if (c->ssl) SSL_free(c->ssl);
    if (c->ctx) SSL_CTX_free(c->ctx);
    free(c);
}

int rbx_set_transport_params(void *conn, const uint8_t *tp, size_t tp_len) {
    RbxConn *c = conn;
    /* Copy into a connection-owned buffer: OpenSSL stores this pointer and
     * dereferences it later (when the ClientHello is serialized), so the
     * caller's buffer must not be freed in the meantime. */
    free(c->own_tp);
    c->own_tp = NULL;
    if (tp_len) {
        c->own_tp = malloc(tp_len);
        if (!c->own_tp) return -1;
        memcpy(c->own_tp, tp, tp_len);
    }
    return SSL_set_quic_tls_transport_params(c->ssl, c->own_tp, tp_len) == 1 ? 0 : -1;
}

int rbx_do_handshake(void *conn) {
    RbxConn *c = conn;
    int r = SSL_do_handshake(c->ssl);
    if (r == 1) return 1;
    int e = SSL_get_error(c->ssl, r);
    if (e == SSL_ERROR_WANT_READ || e == SSL_ERROR_WANT_WRITE) return 0;
#ifdef RBX_DEBUG
    if (getenv("ROVE_RBX_TLS_DEBUG")) {
        fprintf(stderr, "[rbx-rtcio] SSL_do_handshake r=%d SSL_get_error=%d state=%s\n",
                r, e, SSL_state_string_long(c->ssl));
        unsigned long err;
        while ((err = ERR_get_error()) != 0) {
            char b[256];
            ERR_error_string_n(err, b, sizeof(b));
            fprintf(stderr, "[rbx-rtcio]   err: %s\n", b);
        }
    }
#endif
    return -1;
}

size_t rbx_take_outgoing(void *conn, uint32_t *level, uint8_t *buf, size_t cap) {
    RbxConn *c = conn;
    if (c->out_head == c->out_tail) return 0;
    OutChunk *ch = &c->out[c->out_head];
    if (ch->len > cap) return 0;
    memcpy(buf, ch->data, ch->len);
    *level = ch->level;
    size_t n = ch->len;
    free(ch->data);
    ch->data = NULL;
    c->out_head = (c->out_head + 1) % 32;
    return n;
}

int rbx_provide_data(void *conn, uint32_t level, const uint8_t *data, size_t len) {
    (void)level;
    RbxConn *c = conn;
    size_t need = c->in_len + len;
    if (need > c->in_cap) {
        size_t ncap = need * 2 + 256;
        unsigned char *nb = realloc(c->in_buf, ncap);
        if (!nb) return -1;
        c->in_buf = nb; c->in_cap = ncap;
    }
    memcpy(c->in_buf + c->in_len, data, len);
    c->in_len += len;
    return 0;
}

size_t rbx_take_secret(void *conn, uint32_t *level, int *dir, int *cipher,
                       uint8_t *buf, size_t cap) {
    RbxConn *c = conn;
    if (c->sec_head == c->sec_tail) return 0;
    SecretItem *s = &c->secrets[c->sec_head];
    if (s->len > cap) return 0;
    memcpy(buf, s->sec, s->len);
    *level = s->level; *dir = s->dir; *cipher = s->cipher;
    size_t n = s->len;
    c->sec_head = (c->sec_head + 1) % 16;
    return n;
}

size_t rbx_peer_transport_params(void *conn, uint8_t *buf, size_t cap) {
    RbxConn *c = conn;
    if (!c->peer_tp || c->peer_tp_len == 0 || c->peer_tp_len > cap) return 0;
    memcpy(buf, c->peer_tp, c->peer_tp_len);
    return c->peer_tp_len;
}

size_t rbx_alpn(void *conn, uint8_t *buf, size_t cap) {
    RbxConn *c = conn;
    const unsigned char *p = NULL; unsigned int l = 0;
    SSL_get0_alpn_selected(c->ssl, &p, &l);
    if (!p || l == 0 || l > cap) return 0;
    memcpy(buf, p, l);
    return l;
}

int rbx_is_handshaking(void *conn) {
    return SSL_is_init_finished(((RbxConn *)conn)->ssl) ? 0 : 1;
}

int rbx_export_keying_material(void *conn, uint8_t *out, size_t out_len,
                               const char *label, size_t label_len,
                               const uint8_t *context, size_t context_len) {
    RbxConn *c = conn;
    return SSL_export_keying_material(c->ssl, out, out_len, label, label_len,
                                      context, context_len, context ? 1 : 0) == 1 ? 0 : -1;
}

int rbx_alert(void *conn) { return ((RbxConn *)conn)->alert; }
