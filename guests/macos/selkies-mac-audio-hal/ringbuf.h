// SPDX-License-Identifier: Apache-2.0
//
// ringbuf.h - lock-free single-producer / single-consumer ring buffer of
// interleaved int16_t stereo frames for the SelkiesAudio HAL plug-in.
//
//  * Power-of-two capacity (in frames), 64-bit monotonic indices (no ABA).
//  * No mutexes and no allocations after init => safe on the CoreAudio
//    real-time IO thread.
//  * Underrun: read zero-fills the part of the request that was not available.
//  * Overrun: write drops the OLDEST frames (producer advances the read index
//    with a CAS; the consumer validates its copy with at most 8 CAS attempts,
//    then returns an underrun instead of spinning under sustained overruns).

#ifndef SELKIES_RINGBUF_H
#define SELKIES_RINGBUF_H

#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SK_RING_CHANNELS 2u
#define SK_RING_DEFAULT_FRAMES 65536u  // ~1.36 s @ 48 kHz

typedef struct sk_ring {
    int16_t *buf;          // cap_frames * 2 samples
    uint32_t cap_frames;   // power of two
    uint32_t mask;
    _Atomic uint64_t w;    // total frames ever written (producer-owned)
    _Atomic uint64_t r;    // total frames ever consumed/dropped
    _Atomic uint64_t overrun_frames;
    _Atomic uint64_t underrun_frames;
} sk_ring_t;

// Allocate (non-RT). cap_frames must be a power of two >= 2. 0 ok, -1 error.
int sk_ring_init(sk_ring_t *rb, uint32_t cap_frames);
void sk_ring_free(sk_ring_t *rb);

// Producer: write n frames; if space is short the oldest frames are dropped.
// If n > capacity only the newest `capacity` frames are kept. Returns frames stored.
size_t sk_ring_write(sk_ring_t *rb, const int16_t *frames, size_t n);

// Consumer: read up to n frames into out, zero-filling any shortfall.
// Returns frames actually read from the ring (the rest is silence).
size_t sk_ring_read(sk_ring_t *rb, int16_t *out, size_t n);

// Frames currently readable.
size_t sk_ring_available(sk_ring_t *rb);

// Consumer: discard all but the newest `keep` frames (latency trim).
void sk_ring_trim(sk_ring_t *rb, size_t keep);

#ifdef __cplusplus
}
#endif

#endif  // SELKIES_RINGBUF_H
