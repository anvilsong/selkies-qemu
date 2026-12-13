// SPDX-License-Identifier: Apache-2.0
//
// sqff.h - SQFF v1 TCP wire framing, SQSH ivshmem double-buffer publisher,
// pure-C LZ4 raw block codec and 64x64 dirty-tile differencer.
//
// Wire contract (all integers little-endian):
//
//   SQFF v1 header, 32 bytes:
//     0  magic[4] "SQFF"     4  version (=1)   5  msg_type
//     6  console_idx         7  flags (bit0 = keyframe, bit1 = uncompressed tiles)
//     8  width   12 height   16 stride   20 seq   24 payload_len   28 rect_count
//
//   SQSH v1 shared-memory header, 64 bytes (matches src/fastframe.rs SqshHeader):
//     0  magic[4] "SQSH"  4 version(=1)  8 seq  12 active_slot  16 console_idx
//     20 width  24 height  28 stride  32 pixman_format (0 = PIXMAN_X8R8G8B8)
//     36 slot0_offset  40 slot1_offset  44 slot_size
//     48 dirty_x  52 dirty_y  56 dirty_w  60 dirty_h

#ifndef SELKIES_SQFF_H
#define SELKIES_SQFF_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#if !defined(__BYTE_ORDER__) || (__BYTE_ORDER__ != __ORDER_LITTLE_ENDIAN__)
#error "selkies-mac-agent assumes a little-endian host (x86_64 / arm64)"
#endif

// ---------------------------------------------------------------------------
// SQFF v1 framing
// ---------------------------------------------------------------------------

#define SQFF_MAGIC0 'S'
#define SQFF_MAGIC1 'Q'
#define SQFF_MAGIC2 'F'
#define SQFF_MAGIC3 'F'
#define SQFF_VERSION 1u
#define SQFF_HDR_LEN 32u
#define SQFF_TILE_HDR_LEN 20u
#define SQFF_TILE_SIZE 64u
#define SQFF_MAX_FRAME_DIMENSION 8192u
#define SQFF_MAX_FRAME_PAYLOAD (64u * 1024u * 1024u)
#define SQFF_MAX_AUDIO_PAYLOAD (1u * 1024u * 1024u)
#define SQFF_SEND_TIMEOUT_MS 2000

#define SQFF_FLAG_KEYFRAME 0x01u
#define SQFF_FLAG_UNCOMPRESSED_TILES 0x02u

enum sqff_msg_type {
    SQFF_MSG_FRAME_RAW_BGRA = 1,
    SQFF_MSG_FRAME_LZ4_TILES = 2,
    SQFF_MSG_CLIPBOARD_TEXT = 3,
    SQFF_MSG_CLIPBOARD_PNG = 4,
    SQFF_MSG_AUDIO_OUT_PCM48K = 5,
    SQFF_MSG_AUDIO_IN_PCM48K = 6,
    SQFF_MSG_RESIZE_CMD = 7,
    SQFF_MSG_HEARTBEAT = 8,
};

typedef struct sqff_hdr {
    uint8_t version;
    uint8_t msg_type;
    uint8_t console_idx;
    uint8_t flags;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t seq;
    uint32_t payload_len;
    uint32_t rect_count;
} sqff_hdr_t;

// Serialize to exactly 32 little-endian bytes (magic + version filled in).
void sqff_hdr_pack(const sqff_hdr_t *h, uint8_t out[SQFF_HDR_LEN]);
// Parse 32 bytes. Returns 0 on success, -1 on bad magic, -2 on bad version.
int sqff_hdr_unpack(const uint8_t in[SQFF_HDR_LEN], sqff_hdr_t *h);
// Convenience initializer (version = 1, everything else zero except args).
sqff_hdr_t sqff_hdr_make(uint8_t msg_type, uint8_t console_idx, uint32_t seq);
// Validate outbound video dimensions and payload against the host protocol caps.
int sqff_frame_payload_valid(const sqff_hdr_t *hdr);

static inline void sqff_put_u32le(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
    p[2] = (uint8_t)(v >> 16);
    p[3] = (uint8_t)(v >> 24);
}
static inline uint32_t sqff_get_u32le(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

// ---------------------------------------------------------------------------
// Growable byte buffer
// ---------------------------------------------------------------------------

typedef struct sqff_buf {
    uint8_t *data;
    size_t len;
    size_t cap;
} sqff_buf_t;

int sqff_buf_reserve(sqff_buf_t *b, size_t cap);  // 0 ok, -1 OOM
void sqff_buf_free(sqff_buf_t *b);

// ---------------------------------------------------------------------------
// Pure-C LZ4 raw block codec (official block format, no frame header)
// ---------------------------------------------------------------------------

size_t sqff_lz4_compress_bound(size_t src_len);
// Returns compressed size (>= 1) or -1 if dst_cap is too small.
int sqff_lz4_compress(const uint8_t *src, size_t src_len, uint8_t *dst, size_t dst_cap);
// Returns decompressed size or -1 on malformed input / dst overflow. Never
// reads outside [src, src+src_len) nor writes outside [dst, dst+dst_cap).
int sqff_lz4_decompress(const uint8_t *src, size_t src_len, uint8_t *dst, size_t dst_cap);

// ---------------------------------------------------------------------------
// 64x64 dirty-tile differencer
// ---------------------------------------------------------------------------

typedef struct sqff_tile_encoder {
    sqff_buf_t payload;   // encoded message payload (tiles or raw frame)
    uint8_t *tile_scratch;  // 64*64*4 tightly packed BGRA
    uint8_t *lz4_scratch;   // lz4 bound of one tile
} sqff_tile_encoder_t;

int sqff_tile_encoder_init(sqff_tile_encoder_t *e);
void sqff_tile_encoder_free(sqff_tile_encoder_t *e);

// Compare `cur` against `prev` (both BGRA, `width`x`height`, row pitch
// `src_stride`; `prev` may be NULL => every tile dirty, keyframe) and fill
// `*hdr` + `e->payload` with either a FrameLz4Tiles (msg_type 2) message or,
// when the compressed tiles would exceed the raw size, a FrameRawBGRA
// (msg_type 1) message. Header stride is always width*4 (tightly packed).
// Returns number of dirty tiles (0 => frames identical, nothing to send),
// or -1 on error.
int sqff_diff_encode_tiles(sqff_tile_encoder_t *e, const uint8_t *cur, const uint8_t *prev,
                           uint32_t width, uint32_t height, uint32_t src_stride,
                           uint8_t console_idx, uint32_t seq, int force_keyframe,
                           sqff_hdr_t *hdr);

// Reference decoder: apply a msg_type 1 or 2 payload to `frame`
// (width*height BGRA, row pitch `stride`). Returns 0 or -1 on malformed input.
int sqff_apply_frame(uint8_t *frame, uint32_t width, uint32_t height, uint32_t stride,
                     const sqff_hdr_t *hdr, const uint8_t *payload);

// ---------------------------------------------------------------------------
// SQSH ivshmem-plain double-buffered publisher
// ---------------------------------------------------------------------------

#define SQSH_HDR_LEN 64u
#define SQSH_VERSION 1u
#define SQSH_SLOT0_OFFSET 4096u

typedef struct sqsh {
    uint8_t *base;
    size_t size;
    uint32_t slot_size;
    uint32_t slot_off[2];
    uint32_t console_idx;
    int fd;      // >= 0 when opened via sqsh_open
    int mapped;  // 1 when base was mmap'ed by sqsh_open
} sqsh_t;

// Page-aligned slot size for a max frame of w x h BGRA.
uint32_t sqsh_slot_size_for(uint32_t max_w, uint32_t max_h);
// Total region size required (header page + 2 slots).
size_t sqsh_region_size_for(uint32_t max_w, uint32_t max_h);
// Initialize header inside an existing mapping of `size` bytes.
int sqsh_init(sqsh_t *s, void *base, size_t size, uint32_t max_w, uint32_t max_h, uint32_t console_idx);
// Open an existing path without creating it. Regular files are grown if needed.
int sqsh_open(sqsh_t *s, const char *path, uint32_t max_w, uint32_t max_h, uint32_t console_idx);
// Create a missing regular file when requested by the self-test fixture.
int sqsh_open_create(sqsh_t *s, const char *path, uint32_t max_w, uint32_t max_h, uint32_t console_idx);
void sqsh_close(sqsh_t *s);
// Copy frame into inactive slot, fence, update dims, flip active_slot, bump seq.
// Returns new seq or -1 if the frame does not fit in a slot.
int64_t sqsh_publish(sqsh_t *s, const uint8_t *frame, uint32_t width, uint32_t height,
                     uint32_t src_stride, uint32_t flags);
// Reader helper (used by tests): returns pointer to active slot + dims.
const uint8_t *sqsh_read_active(const void *base, uint32_t *seq, uint32_t *slot,
                                uint32_t *width, uint32_t *height, uint32_t *stride);

// ---------------------------------------------------------------------------
// TCP framed I/O
// ---------------------------------------------------------------------------

void sqff_ignore_sigpipe(void);
int sqff_socket_tune(int fd);  // TCP_NODELAY + SO_NOSIGPIPE (best effort)
int sqff_tcp_connect(const char *host, uint16_t port, int timeout_ms);
// Listen on the loopback interface (INADDR_LOOPBACK). *port 0 => ephemeral.
int sqff_tcp_listen_loopback(uint16_t *port);
int sqff_set_nonblocking(int fd, int on);

// Write all bytes, polling when the fd is non-blocking. 0 ok, -1 error.
int sqff_write_all(int fd, const void *buf, size_t len, int timeout_ms);
// Read exactly len bytes. 1 ok, 0 clean EOF before any byte, -1 error/timeout.
int sqff_read_all(int fd, void *buf, size_t len, int timeout_ms);

// Send header (+ payload of hdr->payload_len bytes). 0 ok, -1 error.
int sqff_send_msg(int fd, const sqff_hdr_t *hdr, const void *payload);
int sqff_send_msg_timeout(int fd, const sqff_hdr_t *hdr, const void *payload, int timeout_ms);
// Audio sends distinguish a pre-header timeout (1, safe to drop) from a hard
// error or partial-frame timeout (-1, connection framing is no longer safe).
int sqff_send_audio_msg_timeout(int fd, const sqff_hdr_t *hdr, const void *payload, int timeout_ms);
// Receive one message; payload is stored in `payload` (grown as needed,
// rejected if > max_payload). 1 ok, 0 EOF, -1 error, -2 protocol error.
int sqff_recv_msg(int fd, sqff_hdr_t *hdr, sqff_buf_t *payload, uint32_t max_payload, int timeout_ms);

// Generic message sink so capture/clipboard modules stay transport-agnostic.
typedef int (*sqff_sink_fn)(void *ctx, sqff_hdr_t *hdr, const void *payload);
typedef struct sqff_sink {
    sqff_sink_fn fn;
    void *ctx;
} sqff_sink_t;

// 64-bit FNV-1a (used for clipboard echo suppression).
uint64_t sqff_fnv1a64(const void *data, size_t len);

#ifdef __cplusplus
}
#endif

#endif  // SELKIES_SQFF_H
