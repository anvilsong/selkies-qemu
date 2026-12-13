// SPDX-License-Identifier: Apache-2.0
//
// sqff.c - SQFF v1 framing, SQSH publisher, LZ4 raw block codec, tile differ.
// Zero external dependencies (libc + POSIX sockets only).

#include "sqff.h"

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

// ===========================================================================
// SQFF header
// ===========================================================================

void sqff_hdr_pack(const sqff_hdr_t *h, uint8_t out[SQFF_HDR_LEN]) {
    out[0] = SQFF_MAGIC0;
    out[1] = SQFF_MAGIC1;
    out[2] = SQFF_MAGIC2;
    out[3] = SQFF_MAGIC3;
    out[4] = SQFF_VERSION;
    out[5] = h->msg_type;
    out[6] = h->console_idx;
    out[7] = h->flags;
    sqff_put_u32le(out + 8, h->width);
    sqff_put_u32le(out + 12, h->height);
    sqff_put_u32le(out + 16, h->stride);
    sqff_put_u32le(out + 20, h->seq);
    sqff_put_u32le(out + 24, h->payload_len);
    sqff_put_u32le(out + 28, h->rect_count);
}

int sqff_hdr_unpack(const uint8_t in[SQFF_HDR_LEN], sqff_hdr_t *h) {
    if (in[0] != SQFF_MAGIC0 || in[1] != SQFF_MAGIC1 || in[2] != SQFF_MAGIC2 || in[3] != SQFF_MAGIC3)
        return -1;
    if (in[4] != SQFF_VERSION) return -2;
    h->version = in[4];
    h->msg_type = in[5];
    h->console_idx = in[6];
    h->flags = in[7];
    h->width = sqff_get_u32le(in + 8);
    h->height = sqff_get_u32le(in + 12);
    h->stride = sqff_get_u32le(in + 16);
    h->seq = sqff_get_u32le(in + 20);
    h->payload_len = sqff_get_u32le(in + 24);
    h->rect_count = sqff_get_u32le(in + 28);
    return 0;
}

sqff_hdr_t sqff_hdr_make(uint8_t msg_type, uint8_t console_idx, uint32_t seq) {
    sqff_hdr_t h;
    memset(&h, 0, sizeof h);
    h.version = SQFF_VERSION;
    h.msg_type = msg_type;
    h.console_idx = console_idx;
    h.seq = seq;
    return h;
}

int sqff_frame_payload_valid(const sqff_hdr_t *h) {
    if (!h || (h->msg_type != SQFF_MSG_FRAME_RAW_BGRA && h->msg_type != SQFF_MSG_FRAME_LZ4_TILES) ||
        !h->width || !h->height || h->width > SQFF_MAX_FRAME_DIMENSION || h->height > SQFF_MAX_FRAME_DIMENSION ||
        h->payload_len > SQFF_MAX_FRAME_PAYLOAD || h->stride < (uint64_t)h->width * 4u)
        return 0;
    if (h->msg_type == SQFF_MSG_FRAME_RAW_BGRA && (uint64_t)h->stride * h->height != h->payload_len) return 0;
    return 1;
}

// ===========================================================================
// Buffer
// ===========================================================================

int sqff_buf_reserve(sqff_buf_t *b, size_t cap) {
    if (b->cap >= cap) return 0;
    size_t ncap = b->cap ? b->cap : 4096;
    while (ncap < cap) {
        if (ncap > SIZE_MAX / 2) {
            ncap = cap;
            break;
        }
        ncap *= 2;
    }
    uint8_t *p = (uint8_t *)realloc(b->data, ncap);
    if (!p) return -1;
    b->data = p;
    b->cap = ncap;
    return 0;
}

void sqff_buf_free(sqff_buf_t *b) {
    free(b->data);
    b->data = NULL;
    b->len = b->cap = 0;
}

uint64_t sqff_fnv1a64(const void *data, size_t len) {
    const uint8_t *p = (const uint8_t *)data;
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < len; i++) {
        h ^= p[i];
        h *= 0x100000001b3ULL;
    }
    return h;
}

// ===========================================================================
// LZ4 raw block codec
//
// Block = sequence of [token][lit-len ext*][literals][offset LE16][match-len ext*],
// the final sequence carries literals only. Rules honoured by the encoder:
//   MINMATCH = 4, last 5 bytes are always literals (LASTLITERALS), the last
//   match must start at least 12 bytes before the end (MFLIMIT), inputs
//   shorter than 13 bytes are emitted as literals only, offsets in 1..65535.
// ===========================================================================

#define LZ4_MINMATCH 4
#define LZ4_LASTLITERALS 5
#define LZ4_MFLIMIT 12
#define LZ4_MAX_OFFSET 65535
#define LZ4_HASH_LOG 13
#define LZ4_HASH_SIZE (1u << LZ4_HASH_LOG)

size_t sqff_lz4_compress_bound(size_t n) { return n + n / 255 + 16; }

static inline uint32_t lz4_read32(const uint8_t *p) {
    uint32_t v;
    memcpy(&v, p, 4);
    return v;
}

static inline uint32_t lz4_hash(uint32_t seq) { return (seq * 2654435761u) >> (32 - LZ4_HASH_LOG); }

// Append a length extension (value already reduced by 15). Returns new op or NULL.
static uint8_t *lz4_put_len(uint8_t *op, const uint8_t *oend, size_t len) {
    while (len >= 255) {
        if (op >= oend) return NULL;
        *op++ = 255;
        len -= 255;
    }
    if (op >= oend) return NULL;
    *op++ = (uint8_t)len;
    return op;
}

// Emit one sequence. match_len == 0 => final literal-only sequence.
static uint8_t *lz4_emit(uint8_t *op, const uint8_t *oend, const uint8_t *lit, size_t lit_len,
                         uint32_t offset, size_t match_len) {
    if (op >= oend) return NULL;
    uint8_t *token = op++;
    uint8_t t = 0;
    if (lit_len >= 15) {
        t = 15u << 4;
        if (!(op = lz4_put_len(op, oend, lit_len - 15))) return NULL;
    } else {
        t = (uint8_t)(lit_len << 4);
    }
    if ((size_t)(oend - op) < lit_len) return NULL;
    memcpy(op, lit, lit_len);
    op += lit_len;
    if (match_len) {
        if (oend - op < 2) return NULL;
        *op++ = (uint8_t)offset;
        *op++ = (uint8_t)(offset >> 8);
        size_t ml = match_len - LZ4_MINMATCH;
        if (ml >= 15) {
            t |= 15;
            if (!(op = lz4_put_len(op, oend, ml - 15))) return NULL;
        } else {
            t |= (uint8_t)ml;
        }
    }
    *token = t;
    return op;
}

int sqff_lz4_compress(const uint8_t *src, size_t src_len, uint8_t *dst, size_t dst_cap) {
    uint8_t *op = dst;
    const uint8_t *oend = dst + dst_cap;
    size_t anchor = 0;
    if (src_len > 0x7E000000u) return -1;

    if (src_len >= LZ4_MFLIMIT + 1) {
        uint32_t table[LZ4_HASH_SIZE];
        // Positions are stored +1 so 0 means "empty".
        memset(table, 0, sizeof table);
        const size_t match_limit = src_len - LZ4_LASTLITERALS;  // match must end <= here
        const size_t mflimit = src_len - LZ4_MFLIMIT;           // match must start <= here
        size_t ip = 0;
        while (ip <= mflimit) {
            uint32_t seq = lz4_read32(src + ip);
            uint32_t h = lz4_hash(seq);
            uint32_t cand = table[h];
            table[h] = (uint32_t)ip + 1;
            if (cand) {
                size_t ref = cand - 1;
                if (ref < ip && ip - ref <= LZ4_MAX_OFFSET && lz4_read32(src + ref) == seq) {
                    // Extend backwards over pending literals.
                    while (ip > anchor && ref > 0 && src[ip - 1] == src[ref - 1]) {
                        ip--;
                        ref--;
                    }
                    size_t len = LZ4_MINMATCH;
                    while (ip + len < match_limit && src[ref + len] == src[ip + len]) len++;
                    op = lz4_emit(op, oend, src + anchor, ip - anchor, (uint32_t)(ip - ref), len);
                    if (!op) return -1;
                    // Seed the table inside the match for better future hits.
                    if (ip + len - 2 <= mflimit)
                        table[lz4_hash(lz4_read32(src + ip + len - 2))] = (uint32_t)(ip + len - 2) + 1;
                    ip += len;
                    anchor = ip;
                    continue;
                }
            }
            ip += 1 + ((ip - anchor) >> 6);  // skip faster through incompressible data
        }
    }
    op = lz4_emit(op, oend, src + anchor, src_len - anchor, 0, 0);
    if (!op) return -1;
    return (int)(op - dst);
}

int sqff_lz4_decompress(const uint8_t *src, size_t src_len, uint8_t *dst, size_t dst_cap) {
    const uint8_t *ip = src;
    const uint8_t *const iend = src + src_len;
    uint8_t *op = dst;
    uint8_t *const oend = dst + dst_cap;
    if (src_len == 0) return -1;

    for (;;) {
        if (ip >= iend) return -1;
        unsigned token = *ip++;
        size_t lit = token >> 4;
        if (lit == 15) {
            unsigned b;
            do {
                if (ip >= iend) return -1;
                b = *ip++;
                lit += b;
                if (lit > dst_cap) return -1;
            } while (b == 255);
        }
        if (lit > (size_t)(iend - ip) || lit > (size_t)(oend - op)) return -1;
        memcpy(op, ip, lit);
        ip += lit;
        op += lit;
        if (ip == iend) break;  // final literal-only sequence

        if (iend - ip < 2) return -1;
        size_t offset = (size_t)ip[0] | ((size_t)ip[1] << 8);
        ip += 2;
        if (offset == 0 || offset > (size_t)(op - dst)) return -1;
        size_t ml = token & 15u;
        if (ml == 15) {
            unsigned b;
            do {
                if (ip >= iend) return -1;
                b = *ip++;
                ml += b;
                if (ml > dst_cap) return -1;
            } while (b == 255);
        }
        ml += LZ4_MINMATCH;
        if (ml > (size_t)(oend - op)) return -1;
        const uint8_t *ref = op - offset;
        if (offset >= ml) {
            memcpy(op, ref, ml);
            op += ml;
        } else {
            for (size_t i = 0; i < ml; i++) *op++ = *ref++;  // overlapping copy
        }
    }
    return (int)(op - dst);
}

// ===========================================================================
// Tile differencer
// ===========================================================================

#define TILE_BYTES (SQFF_TILE_SIZE * SQFF_TILE_SIZE * 4u)

int sqff_tile_encoder_init(sqff_tile_encoder_t *e) {
    memset(e, 0, sizeof *e);
    e->tile_scratch = (uint8_t *)malloc(TILE_BYTES);
    e->lz4_scratch = (uint8_t *)malloc(sqff_lz4_compress_bound(TILE_BYTES));
    if (!e->tile_scratch || !e->lz4_scratch) {
        sqff_tile_encoder_free(e);
        return -1;
    }
    return 0;
}

void sqff_tile_encoder_free(sqff_tile_encoder_t *e) {
    sqff_buf_free(&e->payload);
    free(e->tile_scratch);
    free(e->lz4_scratch);
    e->tile_scratch = e->lz4_scratch = NULL;
}

static int tile_dirty(const uint8_t *cur, const uint8_t *prev, uint32_t stride, uint32_t x, uint32_t y,
                      uint32_t tw, uint32_t th) {
    size_t off = (size_t)y * stride + (size_t)x * 4;
    for (uint32_t r = 0; r < th; r++, off += stride)
        if (memcmp(cur + off, prev + off, (size_t)tw * 4) != 0) return 1;
    return 0;
}

int sqff_diff_encode_tiles(sqff_tile_encoder_t *e, const uint8_t *cur, const uint8_t *prev,
                           uint32_t width, uint32_t height, uint32_t src_stride,
                           uint8_t console_idx, uint32_t seq, int force_keyframe,
                           sqff_hdr_t *hdr) {
    if (!e || !cur || !hdr || width == 0 || height == 0 || width > SQFF_MAX_FRAME_DIMENSION ||
        height > SQFF_MAX_FRAME_DIMENSION || src_stride < width * 4)
        return -1;
    const size_t row = (size_t)width * 4;
    const size_t raw_size = row * height;
    if (raw_size > SQFF_MAX_FRAME_PAYLOAD) return -1;
    const int key = force_keyframe || prev == NULL;
    const size_t tile_bound = sqff_lz4_compress_bound(TILE_BYTES);

    if (sqff_buf_reserve(&e->payload, raw_size + SQFF_TILE_HDR_LEN + tile_bound) != 0) return -1;
    e->payload.len = 0;

    *hdr = sqff_hdr_make(SQFF_MSG_FRAME_LZ4_TILES, console_idx, seq);
    hdr->width = width;
    hdr->height = height;
    hdr->stride = (uint32_t)row;
    hdr->flags = key ? SQFF_FLAG_KEYFRAME : 0;

    int dirty = 0;
    int overflow = 0;
    for (uint32_t ty = 0; ty < height; ty += SQFF_TILE_SIZE) {
        uint32_t th = height - ty < SQFF_TILE_SIZE ? height - ty : SQFF_TILE_SIZE;
        for (uint32_t tx = 0; tx < width; tx += SQFF_TILE_SIZE) {
            uint32_t tw = width - tx < SQFF_TILE_SIZE ? width - tx : SQFF_TILE_SIZE;
            if (!key && !tile_dirty(cur, prev, src_stride, tx, ty, tw, th)) continue;
            dirty++;
            if (overflow) continue;  // still counting dirty tiles for the return value
            // Pack tile tightly.
            const uint8_t *s = cur + (size_t)ty * src_stride + (size_t)tx * 4;
            uint8_t *d = e->tile_scratch;
            for (uint32_t r = 0; r < th; r++, s += src_stride, d += (size_t)tw * 4)
                memcpy(d, s, (size_t)tw * 4);
            size_t tlen = (size_t)tw * th * 4;
            int clen = sqff_lz4_compress(e->tile_scratch, tlen, e->lz4_scratch, tile_bound);
            if (clen < 0) return -1;
            if (e->payload.len + SQFF_TILE_HDR_LEN + (size_t)clen > raw_size) {
                overflow = 1;
                continue;
            }
            uint8_t *p = e->payload.data + e->payload.len;
            sqff_put_u32le(p + 0, tx);
            sqff_put_u32le(p + 4, ty);
            sqff_put_u32le(p + 8, tw);
            sqff_put_u32le(p + 12, th);
            sqff_put_u32le(p + 16, (uint32_t)clen);
            memcpy(p + SQFF_TILE_HDR_LEN, e->lz4_scratch, (size_t)clen);
            e->payload.len += SQFF_TILE_HDR_LEN + (size_t)clen;
            hdr->rect_count++;
        }
    }

    if (overflow) {
        // Compressed tiles larger than a raw frame: send the full raw frame.
        hdr->msg_type = SQFF_MSG_FRAME_RAW_BGRA;
        hdr->flags = SQFF_FLAG_KEYFRAME;
        hdr->rect_count = 0;
        const uint8_t *s = cur;
        uint8_t *d = e->payload.data;
        for (uint32_t r = 0; r < height; r++, s += src_stride, d += row) memcpy(d, s, row);
        e->payload.len = raw_size;
    }
    hdr->payload_len = (uint32_t)e->payload.len;
    return dirty;
}

int sqff_apply_frame(uint8_t *frame, uint32_t width, uint32_t height, uint32_t stride,
                     const sqff_hdr_t *hdr, const uint8_t *payload) {
    if (hdr->width != width || hdr->height != height) return -1;
    const size_t row = (size_t)width * 4;
    if (hdr->msg_type == SQFF_MSG_FRAME_RAW_BGRA) {
        if (hdr->stride < row || (uint64_t)hdr->payload_len != (uint64_t)hdr->stride * height) return -1;
        for (uint32_t r = 0; r < height; r++)
            memcpy(frame + (size_t)r * stride, payload + (size_t)r * hdr->stride, row);
        return 0;
    }
    if (hdr->msg_type != SQFF_MSG_FRAME_LZ4_TILES) return -1;
    size_t pos = 0, len = hdr->payload_len;
    uint8_t *tile = (uint8_t *)malloc(TILE_BYTES);
    if (!tile) return -1;
    int rc = 0;
    for (uint32_t i = 0; i < hdr->rect_count; i++) {
        if (len - pos < SQFF_TILE_HDR_LEN) { rc = -1; break; }
        const uint8_t *p = payload + pos;
        uint32_t x = sqff_get_u32le(p), y = sqff_get_u32le(p + 4);
        uint32_t w = sqff_get_u32le(p + 8), h = sqff_get_u32le(p + 12);
        uint32_t clen = sqff_get_u32le(p + 16);
        pos += SQFF_TILE_HDR_LEN;
        if (w == 0 || h == 0 || w > SQFF_TILE_SIZE || h > SQFF_TILE_SIZE || x >= width || y >= height ||
            w > width - x || h > height - y || clen > len - pos) {
            rc = -1;
            break;
        }
        size_t want = (size_t)w * h * 4;
        int n = sqff_lz4_decompress(payload + pos, clen, tile, want);
        if (n < 0 || (size_t)n != want) { rc = -1; break; }
        for (uint32_t r = 0; r < h; r++)
            memcpy(frame + (size_t)(y + r) * stride + (size_t)x * 4, tile + (size_t)r * w * 4, (size_t)w * 4);
        pos += clen;
    }
    if (rc == 0 && pos != len) rc = -1;
    free(tile);
    return rc;
}

// ===========================================================================
// SQSH publisher
// ===========================================================================

static uint32_t sqsh_page(void) {
    long p = sysconf(_SC_PAGESIZE);
    return p > 0 ? (uint32_t)p : 4096u;
}

uint32_t sqsh_slot_size_for(uint32_t max_w, uint32_t max_h) {
    uint64_t need = (uint64_t)max_w * 4u * max_h;
    uint64_t pg = sqsh_page();
    if (pg < 4096) pg = 4096;
    uint64_t sz = (need + pg - 1) / pg * pg;
    if (sz == 0) sz = pg;
    return sz > 0xFFFFFFFFull ? 0 : (uint32_t)sz;
}

size_t sqsh_region_size_for(uint32_t max_w, uint32_t max_h) {
    uint32_t slot = sqsh_slot_size_for(max_w, max_h);
    uint32_t first = SQSH_SLOT0_OFFSET;
    // Keep slot0 page-aligned on 16 KiB-page hosts too.
    if (sqsh_page() > first) first = sqsh_page();
    return (size_t)first + 2u * (size_t)slot;
}

static inline uint32_t *sqsh_u32(uint8_t *base, size_t off) { return (uint32_t *)(void *)(base + off); }

int sqsh_init(sqsh_t *s, void *base, size_t size, uint32_t max_w, uint32_t max_h, uint32_t console_idx) {
    if (!s || !base) return -1;
    uint32_t slot = sqsh_slot_size_for(max_w, max_h);
    uint32_t first = SQSH_SLOT0_OFFSET;
    if (sqsh_page() > first) first = sqsh_page();
    if (slot == 0 || (size_t)first + 2u * (size_t)slot > size || (uint64_t)first + 2ull * slot > 0xFFFFFFFFull)
        return -1;
    s->base = (uint8_t *)base;
    s->size = size;
    s->slot_size = slot;
    s->slot_off[0] = first;
    s->slot_off[1] = first + slot;
    s->console_idx = console_idx;

    uint8_t *h = s->base;
    memset(h, 0, SQSH_HDR_LEN);
    h[0] = 'S';
    h[1] = 'Q';
    h[2] = 'S';
    h[3] = 'H';
    sqff_put_u32le(h + 4, SQSH_VERSION);
    sqff_put_u32le(h + 16, console_idx);
    sqff_put_u32le(h + 32, 0u);  // pixman_format: 0 => PIXMAN_X8R8G8B8 (BGRA LE)
    sqff_put_u32le(h + 36, s->slot_off[0]);
    sqff_put_u32le(h + 40, s->slot_off[1]);
    sqff_put_u32le(h + 44, slot);
    __atomic_store_n(sqsh_u32(h, 12), 0u, __ATOMIC_RELEASE);  // active_slot
    __atomic_store_n(sqsh_u32(h, 8), 0u, __ATOMIC_RELEASE);   // seq
    return 0;
}

static int sqsh_open_impl(sqsh_t *s, const char *path, uint32_t max_w, uint32_t max_h, uint32_t console_idx,
                          int create) {
    memset(s, 0, sizeof *s);
    s->fd = -1;
    size_t need = sqsh_region_size_for(max_w, max_h);
    int fd = open(path, O_RDWR | O_CLOEXEC | (create ? O_CREAT : 0), 0600);
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) != 0) {
        close(fd);
        return -1;
    }
    if (S_ISREG(st.st_mode) && (size_t)st.st_size < need && ftruncate(fd, (off_t)need) != 0) {
        close(fd);
        return -1;
    }
    void *p = mmap(NULL, need, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) {
        close(fd);
        return -1;
    }
    if (sqsh_init(s, p, need, max_w, max_h, console_idx) != 0) {
        munmap(p, need);
        close(fd);
        return -1;
    }
    s->fd = fd;
    s->mapped = 1;
    return 0;
}

int sqsh_open(sqsh_t *s, const char *path, uint32_t max_w, uint32_t max_h, uint32_t console_idx) {
    return sqsh_open_impl(s, path, max_w, max_h, console_idx, 0);
}

int sqsh_open_create(sqsh_t *s, const char *path, uint32_t max_w, uint32_t max_h, uint32_t console_idx) {
    return sqsh_open_impl(s, path, max_w, max_h, console_idx, 1);
}

void sqsh_close(sqsh_t *s) {
    if (s->mapped && s->base) munmap(s->base, s->size);
    if (s->fd >= 0) close(s->fd);
    memset(s, 0, sizeof *s);
    s->fd = -1;
}

int64_t sqsh_publish(sqsh_t *s, const uint8_t *frame, uint32_t width, uint32_t height, uint32_t src_stride,
                     uint32_t flags) {
    (void)flags;
    if (!s || !s->base || !frame || width == 0 || height == 0 || width > SQFF_MAX_FRAME_DIMENSION ||
        height > SQFF_MAX_FRAME_DIMENSION || src_stride < width * 4)
        return -1;
    const uint32_t stride = width * 4;
    if ((uint64_t)stride * height > SQFF_MAX_FRAME_PAYLOAD || (uint64_t)stride * height > s->slot_size) return -1;
    uint8_t *h = s->base;
    uint32_t active = __atomic_load_n(sqsh_u32(h, 12), __ATOMIC_ACQUIRE) & 1u;
    uint32_t slot = 1u - active;
    uint8_t *dst = s->base + s->slot_off[slot];
    if (src_stride == stride) {
        memcpy(dst, frame, (size_t)stride * height);
    } else {
        for (uint32_t r = 0; r < height; r++)
            memcpy(dst + (size_t)r * stride, frame + (size_t)r * src_stride, stride);
    }
    __atomic_thread_fence(__ATOMIC_RELEASE);
    __atomic_store_n(sqsh_u32(h, 20), width, __ATOMIC_RELAXED);
    __atomic_store_n(sqsh_u32(h, 24), height, __ATOMIC_RELAXED);
    __atomic_store_n(sqsh_u32(h, 28), stride, __ATOMIC_RELAXED);
    __atomic_store_n(sqsh_u32(h, 32), 0u, __ATOMIC_RELAXED);  // PIXMAN_X8R8G8B8
    __atomic_store_n(sqsh_u32(h, 48), 0u, __ATOMIC_RELAXED);  // dirty_x
    __atomic_store_n(sqsh_u32(h, 52), 0u, __ATOMIC_RELAXED);  // dirty_y
    __atomic_store_n(sqsh_u32(h, 56), width, __ATOMIC_RELAXED);
    __atomic_store_n(sqsh_u32(h, 60), height, __ATOMIC_RELAXED);
    __atomic_store_n(sqsh_u32(h, 12), slot, __ATOMIC_RELEASE);
    uint32_t seq = __atomic_add_fetch(sqsh_u32(h, 8), 1u, __ATOMIC_RELEASE);
    return (int64_t)seq;
}

const uint8_t *sqsh_read_active(const void *base, uint32_t *seq, uint32_t *slot, uint32_t *width,
                                uint32_t *height, uint32_t *stride) {
    uint8_t *h = (uint8_t *)(uintptr_t)base;
    if (memcmp(h, "SQSH", 4) != 0 || sqff_get_u32le(h + 4) != SQSH_VERSION) return NULL;
    uint32_t sq = __atomic_load_n(sqsh_u32(h, 8), __ATOMIC_ACQUIRE);
    uint32_t sl = __atomic_load_n(sqsh_u32(h, 12), __ATOMIC_ACQUIRE) & 1u;
    if (seq) *seq = sq;
    if (slot) *slot = sl;
    if (width) *width = __atomic_load_n(sqsh_u32(h, 20), __ATOMIC_RELAXED);
    if (height) *height = __atomic_load_n(sqsh_u32(h, 24), __ATOMIC_RELAXED);
    if (stride) *stride = __atomic_load_n(sqsh_u32(h, 28), __ATOMIC_RELAXED);
    return h + sqff_get_u32le(h + (sl ? 40 : 36));
}

// ===========================================================================
// TCP helpers
// ===========================================================================

void sqff_ignore_sigpipe(void) { signal(SIGPIPE, SIG_IGN); }

int sqff_socket_tune(int fd) {
    int one = 1;
    int rc = setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
#ifdef SO_NOSIGPIPE
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
#endif
    return rc;
}

int sqff_set_nonblocking(int fd, int on) {
    int fl = fcntl(fd, F_GETFL, 0);
    if (fl < 0) return -1;
    fl = on ? (fl | O_NONBLOCK) : (fl & ~O_NONBLOCK);
    return fcntl(fd, F_SETFL, fl);
}

int sqff_tcp_connect(const char *host, uint16_t port, int timeout_ms) {
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    char pbuf[8];
    snprintf(pbuf, sizeof pbuf, "%u", (unsigned)port);
    if (getaddrinfo(host, pbuf, &hints, &res) != 0) return -1;
    int fd = -1;
    for (struct addrinfo *ai = res; ai; ai = ai->ai_next) {
        fd = socket(ai->ai_family, ai->ai_socktype, ai->ai_protocol);
        if (fd < 0) continue;
        sqff_set_nonblocking(fd, 1);
        int rc = connect(fd, ai->ai_addr, ai->ai_addrlen);
        if (rc != 0 && errno == EINPROGRESS) {
            struct pollfd pfd = {.fd = fd, .events = POLLOUT};
            rc = poll(&pfd, 1, timeout_ms) == 1 ? 0 : -1;
            if (rc == 0) {
                int err = 0;
                socklen_t el = sizeof err;
                if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &el) != 0 || err != 0) rc = -1;
            }
        }
        if (rc == 0) {
            sqff_set_nonblocking(fd, 0);
            sqff_socket_tune(fd);
            break;
        }
        close(fd);
        fd = -1;
    }
    freeaddrinfo(res);
    return fd;
}

int sqff_tcp_listen_loopback(uint16_t *port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof sa);
    sa.sin_len = sizeof sa;
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(port ? *port : 0);
    if (bind(fd, (struct sockaddr *)&sa, sizeof sa) != 0 || listen(fd, 4) != 0) {
        close(fd);
        return -1;
    }
    socklen_t sl = sizeof sa;
    if (port && getsockname(fd, (struct sockaddr *)&sa, &sl) == 0) *port = ntohs(sa.sin_port);
    return fd;
}

static int64_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static int wait_fd(int fd, short ev, int64_t deadline) {
    for (;;) {
        int t = -1;
        if (deadline >= 0) {
            int64_t left = deadline - now_ms();
            if (left <= 0) {
                errno = ETIMEDOUT;
                return -1;
            }
            t = (int)left;
        }
        struct pollfd pfd = {.fd = fd, .events = ev};
        int rc = poll(&pfd, 1, t);
        if (rc > 0) return 0;
        if (rc == 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        if (errno != EINTR) return -1;
    }
}

static int write_all_deadline(int fd, const void *buf, size_t len, int64_t deadline, size_t *written) {
    const uint8_t *p = (const uint8_t *)buf;
    while (len) {
        ssize_t n = write(fd, p, len);
        if (n > 0) {
            p += n;
            len -= (size_t)n;
            if (written) *written += (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            if (wait_fd(fd, POLLOUT, deadline) != 0) return -1;
            continue;
        }
        if (n == 0) errno = EIO;
        return -1;
    }
    return 0;
}

int sqff_write_all(int fd, const void *buf, size_t len, int timeout_ms) {
    return write_all_deadline(fd, buf, len, timeout_ms < 0 ? -1 : now_ms() + timeout_ms, NULL);
}

int sqff_read_all(int fd, void *buf, size_t len, int timeout_ms) {
    uint8_t *p = (uint8_t *)buf;
    size_t got = 0;
    int64_t deadline = timeout_ms < 0 ? -1 : now_ms() + timeout_ms;
    while (got < len) {
        ssize_t n = read(fd, p + got, len - got);
        if (n > 0) {
            got += (size_t)n;
            continue;
        }
        if (n == 0) return got == 0 ? 0 : -1;
        if (errno == EINTR) continue;
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            if (wait_fd(fd, POLLIN, deadline) != 0) return -1;
            continue;
        }
        return -1;
    }
    return 1;
}

static int send_msg_nonblocking(int fd, const sqff_hdr_t *hdr, const void *payload, int timeout_ms, int audio) {
    uint8_t h[SQFF_HDR_LEN];
    sqff_hdr_pack(hdr, h);
    if (hdr->payload_len && !payload) {
        errno = EINVAL;
        return -1;
    }
    const int64_t deadline = timeout_ms < 0 ? -1 : now_ms() + timeout_ms;
    struct iovec iov[2] = {{.iov_base = h, .iov_len = SQFF_HDR_LEN},
                           {.iov_base = (void *)(uintptr_t)payload, .iov_len = hdr->payload_len}};
    int cnt = hdr->payload_len ? 2 : 1;
    size_t total = SQFF_HDR_LEN + (size_t)hdr->payload_len;
    size_t done = 0;
    ssize_t n;
    do {
        n = writev(fd, iov, cnt);
    } while (n < 0 && errno == EINTR);
    if (n < 0 && errno != EAGAIN && errno != EWOULDBLOCK) goto fail;
    if (n > 0) done = (size_t)n;
    if (done == total) return 0;
    if (done < SQFF_HDR_LEN) {
        size_t wrote = 0;
        int rc = write_all_deadline(fd, h + done, SQFF_HDR_LEN - done, deadline, &wrote);
        done += wrote;
        if (rc != 0) goto fail;
    }
    size_t pd = done - SQFF_HDR_LEN;
    if (pd < hdr->payload_len) {
        size_t wrote = 0;
        int rc = write_all_deadline(fd, (const uint8_t *)payload + pd, hdr->payload_len - pd, deadline, &wrote);
        done += wrote;
        if (rc != 0) goto fail;
    }
    return 0;

fail:
    if (audio && done == 0 && (errno == ETIMEDOUT || errno == EAGAIN || errno == EWOULDBLOCK)) return 1;
    return -1;
}

static int send_msg_ex(int fd, const sqff_hdr_t *hdr, const void *payload, int timeout_ms, int audio) {
    if (!hdr) {
        errno = EINVAL;
        return -1;
    }
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0) return -1;
    int restore = (flags & O_NONBLOCK) == 0;
    if (restore && fcntl(fd, F_SETFL, flags | O_NONBLOCK) != 0) return -1;
    int rc = send_msg_nonblocking(fd, hdr, payload, timeout_ms, audio);
    int saved_errno = errno;
    if (restore) fcntl(fd, F_SETFL, flags);
    errno = saved_errno;
    return rc;
}

int sqff_send_msg(int fd, const sqff_hdr_t *hdr, const void *payload) {
    return sqff_send_msg_timeout(fd, hdr, payload, SQFF_SEND_TIMEOUT_MS);
}

int sqff_send_msg_timeout(int fd, const sqff_hdr_t *hdr, const void *payload, int timeout_ms) {
    return send_msg_ex(fd, hdr, payload, timeout_ms, 0) == 0 ? 0 : -1;
}

int sqff_send_audio_msg_timeout(int fd, const sqff_hdr_t *hdr, const void *payload, int timeout_ms) {
    if (!hdr || hdr->msg_type != SQFF_MSG_AUDIO_OUT_PCM48K) {
        errno = EINVAL;
        return -1;
    }
    return send_msg_ex(fd, hdr, payload, timeout_ms, 1);
}

int sqff_recv_msg(int fd, sqff_hdr_t *hdr, sqff_buf_t *payload, uint32_t max_payload, int timeout_ms) {
    uint8_t h[SQFF_HDR_LEN];
    int rc = sqff_read_all(fd, h, SQFF_HDR_LEN, timeout_ms);
    if (rc <= 0) return rc;
    if (sqff_hdr_unpack(h, hdr) != 0) return -2;
    if (hdr->payload_len > max_payload) return -2;
    payload->len = 0;
    if (hdr->payload_len) {
        if (sqff_buf_reserve(payload, hdr->payload_len) != 0) return -1;
        if (sqff_read_all(fd, payload->data, hdr->payload_len, timeout_ms < 0 ? -1 : timeout_ms + 30000) != 1)
            return -1;
        payload->len = hdr->payload_len;
    }
    return 1;
}
