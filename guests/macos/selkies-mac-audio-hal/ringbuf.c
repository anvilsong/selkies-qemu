// SPDX-License-Identifier: Apache-2.0
//
// ringbuf.c - lock-free SPSC int16 stereo ring buffer (see ringbuf.h).

#include "ringbuf.h"

#include <stdlib.h>
#include <string.h>

int sk_ring_init(sk_ring_t *rb, uint32_t cap_frames) {
    memset(rb, 0, sizeof *rb);
    if (cap_frames < 2 || (cap_frames & (cap_frames - 1)) != 0) return -1;
    rb->buf = (int16_t *)calloc((size_t)cap_frames * SK_RING_CHANNELS, sizeof(int16_t));
    if (!rb->buf) return -1;
    rb->cap_frames = cap_frames;
    rb->mask = cap_frames - 1;
    atomic_init(&rb->w, 0);
    atomic_init(&rb->r, 0);
    atomic_init(&rb->overrun_frames, 0);
    atomic_init(&rb->underrun_frames, 0);
    return 0;
}

void sk_ring_free(sk_ring_t *rb) {
    free(rb->buf);
    rb->buf = NULL;
    rb->cap_frames = rb->mask = 0;
}

// Copy n frames into the ring starting at absolute frame index `pos`.
static void ring_put(sk_ring_t *rb, uint64_t pos, const int16_t *src, size_t n) {
    size_t idx = (size_t)(pos & rb->mask);
    size_t first = rb->cap_frames - idx;
    if (first > n) first = n;
    memcpy(rb->buf + idx * SK_RING_CHANNELS, src, first * SK_RING_CHANNELS * sizeof(int16_t));
    if (n > first) memcpy(rb->buf, src + first * SK_RING_CHANNELS, (n - first) * SK_RING_CHANNELS * sizeof(int16_t));
}

static void ring_get(const sk_ring_t *rb, uint64_t pos, int16_t *dst, size_t n) {
    size_t idx = (size_t)(pos & rb->mask);
    size_t first = rb->cap_frames - idx;
    if (first > n) first = n;
    memcpy(dst, rb->buf + idx * SK_RING_CHANNELS, first * SK_RING_CHANNELS * sizeof(int16_t));
    if (n > first) memcpy(dst + first * SK_RING_CHANNELS, rb->buf, (n - first) * SK_RING_CHANNELS * sizeof(int16_t));
}

size_t sk_ring_write(sk_ring_t *rb, const int16_t *frames, size_t n) {
    if (!rb->buf || n == 0) return 0;
    const uint64_t cap = rb->cap_frames;
    if (n > cap) {  // keep only the newest `cap` frames
        atomic_fetch_add_explicit(&rb->overrun_frames, n - cap, memory_order_relaxed);
        frames += (n - cap) * SK_RING_CHANNELS;
        n = (size_t)cap;
    }
    const uint64_t w = atomic_load_explicit(&rb->w, memory_order_relaxed);  // producer-owned
    uint64_t r = atomic_load_explicit(&rb->r, memory_order_acquire);
    // Drop-oldest: advance r so that [w, w+n) does not overwrite unread data.
    while (w + n - r > cap) {
        uint64_t want = w + n - cap;
        if (atomic_compare_exchange_weak_explicit(&rb->r, &r, want, memory_order_acq_rel, memory_order_acquire)) {
            atomic_fetch_add_explicit(&rb->overrun_frames, want - r, memory_order_relaxed);
            break;
        }
        // r reloaded by the failed CAS (consumer may have freed space); re-check.
    }
    ring_put(rb, w, frames, n);
    atomic_store_explicit(&rb->w, w + n, memory_order_release);
    return n;
}

size_t sk_ring_read(sk_ring_t *rb, int16_t *out, size_t n) {
    if (!rb->buf) {
        memset(out, 0, n * SK_RING_CHANNELS * sizeof(int16_t));
        return 0;
    }
    size_t got = 0;
    unsigned attempt = 0;
    for (; attempt < 8; attempt++) {
        uint64_t r = atomic_load_explicit(&rb->r, memory_order_acquire);
        uint64_t w = atomic_load_explicit(&rb->w, memory_order_acquire);
        uint64_t avail = w - r;
        if (avail > rb->cap_frames) continue;  // producer mid drop-oldest; reload
        got = avail < n ? (size_t)avail : n;
        if (got) ring_get(rb, r, out, got);
        // Validate: if the producer advanced r (dropped what we copied), retry.
        uint64_t expect = r;
        if (atomic_compare_exchange_strong_explicit(&rb->r, &expect, r + got, memory_order_acq_rel,
                                                    memory_order_acquire))
            break;
    }
    if (attempt == 8) got = 0;
    if (got < n) {
        memset(out + got * SK_RING_CHANNELS, 0, (n - got) * SK_RING_CHANNELS * sizeof(int16_t));
        atomic_fetch_add_explicit(&rb->underrun_frames, n - got, memory_order_relaxed);
    }
    return got;
}

size_t sk_ring_available(sk_ring_t *rb) {
    uint64_t r = atomic_load_explicit(&rb->r, memory_order_acquire);
    uint64_t w = atomic_load_explicit(&rb->w, memory_order_acquire);
    uint64_t a = w - r;
    return a > rb->cap_frames ? rb->cap_frames : (size_t)a;
}

void sk_ring_trim(sk_ring_t *rb, size_t keep) {
    uint64_t r = atomic_load_explicit(&rb->r, memory_order_acquire);
    for (;;) {
        uint64_t w = atomic_load_explicit(&rb->w, memory_order_acquire);
        if (w - r <= keep) return;
        if (atomic_compare_exchange_weak_explicit(&rb->r, &r, w - keep, memory_order_acq_rel, memory_order_acquire))
            return;
    }
}
