// SPDX-License-Identifier: Apache-2.0
//
// Bounded nonblocking writer for interleaved s16le stereo PCM.

#ifndef SELKIES_PCM_WRITER_H
#define SELKIES_PCM_WRITER_H

#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

#define SK_PCM_FRAME_BYTES 4u

typedef struct sk_pcm_write_stats {
    _Atomic uint64_t eagain_events;
    _Atomic uint64_t short_writes;
    _Atomic uint64_t dropped_frames;
} sk_pcm_write_stats_t;

typedef struct sk_pcm_writer {
    uint8_t pending[SK_PCM_FRAME_BYTES];
    size_t npending;
} sk_pcm_writer_t;

typedef ssize_t (*sk_pcm_send_fn)(void *ctx, const uint8_t *bytes, size_t len);

void sk_pcm_writer_reset(sk_pcm_writer_t *w);
// Returns 0 after writing or cleanly dropping whole frames, -1 on a hard error.
// A partial frame is always completed before any newer frame is attempted.
int sk_pcm_writer_write(sk_pcm_writer_t *w, sk_pcm_write_stats_t *stats, sk_pcm_send_fn send_fn, void *ctx,
                        const uint8_t *bytes, size_t len);

#endif  // SELKIES_PCM_WRITER_H
