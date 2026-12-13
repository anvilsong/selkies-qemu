// SPDX-License-Identifier: Apache-2.0

#include "pcm_writer.h"

#include <errno.h>
#include <string.h>

#define SK_PCM_MAX_SENDS 4u

void sk_pcm_writer_reset(sk_pcm_writer_t *w) { w->npending = 0; }

static void drop_frames(sk_pcm_write_stats_t *stats, size_t frames) {
    if (frames) atomic_fetch_add_explicit(&stats->dropped_frames, frames, memory_order_relaxed);
}

static int flush_pending(sk_pcm_writer_t *w, sk_pcm_write_stats_t *stats, sk_pcm_send_fn send_fn, void *ctx,
                         unsigned *attempts) {
    while (w->npending && *attempts < SK_PCM_MAX_SENDS) {
        size_t requested = w->npending;
        (*attempts)++;
        ssize_t n = send_fn(ctx, w->pending, requested);
        if (n > 0) {
            if ((size_t)n > requested) {
                errno = EIO;
                return -1;
            }
            if ((size_t)n < requested)
                atomic_fetch_add_explicit(&stats->short_writes, 1, memory_order_relaxed);
            w->npending -= (size_t)n;
            if (w->npending) memmove(w->pending, w->pending + n, w->npending);
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            atomic_fetch_add_explicit(&stats->eagain_events, 1, memory_order_relaxed);
            return 1;
        }
        if (n == 0) errno = EIO;
        return -1;
    }
    return w->npending ? 1 : 0;
}

int sk_pcm_writer_write(sk_pcm_writer_t *w, sk_pcm_write_stats_t *stats, sk_pcm_send_fn send_fn, void *ctx,
                        const uint8_t *bytes, size_t len) {
    if (!w || !stats || !send_fn || (!bytes && len) || len % SK_PCM_FRAME_BYTES) {
        errno = EINVAL;
        return -1;
    }
    if (!len) return 0;

    unsigned attempts = 0;
    if (w->npending) {
        int rc = flush_pending(w, stats, send_fn, ctx, &attempts);
        if (rc < 0) return -1;
        if (rc > 0) {
            drop_frames(stats, len / SK_PCM_FRAME_BYTES);
            return 0;
        }
    }

    size_t sent = 0;
    while (attempts < SK_PCM_MAX_SENDS) {
        attempts++;
        ssize_t n = send_fn(ctx, bytes, len);
        if (n > 0) {
            if ((size_t)n > len) {
                errno = EIO;
                return -1;
            }
            if ((size_t)n == len) return 0;
            atomic_fetch_add_explicit(&stats->short_writes, 1, memory_order_relaxed);
            sent = (size_t)n;
            break;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            atomic_fetch_add_explicit(&stats->eagain_events, 1, memory_order_relaxed);
            drop_frames(stats, len / SK_PCM_FRAME_BYTES);
            return 0;
        }
        if (n == 0) errno = EIO;
        return -1;
    }

    if (!sent) {
        drop_frames(stats, len / SK_PCM_FRAME_BYTES);
        return 0;
    }

    if (sent % SK_PCM_FRAME_BYTES) {
        size_t tail = SK_PCM_FRAME_BYTES - sent % SK_PCM_FRAME_BYTES;
        memcpy(w->pending, bytes + sent, tail);
        w->npending = tail;
        sent += tail;
    }
    drop_frames(stats, (len - sent) / SK_PCM_FRAME_BYTES);
    if (w->npending && flush_pending(w, stats, send_fn, ctx, &attempts) < 0) return -1;
    return 0;
}
