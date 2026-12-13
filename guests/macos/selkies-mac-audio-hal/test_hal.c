// SPDX-License-Identifier: Apache-2.0
//
// test_hal.c - standalone tests for SelkiesAudio.driver:
//   1. lock-free ring buffer semantics (+ concurrent SPSC stress)
//   2. full AudioServerPlugIn lifecycle, loading the real built bundle through
//      CFPlugIn (exercises Info.plist factory registration), driving the mic
//      and speaker data paths over dedicated loopback TCP ports.
//
// Usage: test_hal [path/to/SelkiesAudio.driver]

#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreFoundation/CoreFoundation.h>
#include <CoreFoundation/CFPlugInCOM.h>

#include <errno.h>
#include <fcntl.h>
#include <mach/mach_time.h>
#include <math.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "pcm_writer.h"
#include "ringbuf.h"

#define FACTORY_UUID "6E1B5C2A-8F43-4D0B-9C7E-3A1F2D5B8C64"
#define kSelkiesPropertyRingFill 'srbf'

static int g_pass, g_fail;
#define CHECK(cond, ...)                                           \
    do {                                                           \
        if (cond) {                                                \
            g_pass++;                                              \
        } else {                                                   \
            g_fail++;                                              \
            fprintf(stderr, "  FAIL %s:%d: ", __FILE__, __LINE__); \
            fprintf(stderr, __VA_ARGS__);                          \
            fprintf(stderr, "\n");                                 \
        }                                                          \
    } while (0)

static void sleep_ms(int ms) {
    struct timespec ts = {ms / 1000, (long)(ms % 1000) * 1000000L};
    nanosleep(&ts, NULL);
}

// ===========================================================================
// 1. Ring buffer
// ===========================================================================

static void fill_frames(int16_t *f, size_t n, int start) {
    for (size_t i = 0; i < n; i++) {
        f[2 * i] = (int16_t)(start + (int)i);
        f[2 * i + 1] = (int16_t)(-(start + (int)i));
    }
}

static int frames_are(const int16_t *f, size_t n, int start) {
    for (size_t i = 0; i < n; i++)
        if (f[2 * i] != (int16_t)(start + (int)i) || f[2 * i + 1] != (int16_t)(-(start + (int)i))) return 0;
    return 1;
}

static int all_zero(const int16_t *f, size_t samples) {
    for (size_t i = 0; i < samples; i++)
        if (f[i]) return 0;
    return 1;
}

typedef struct stress {
    sk_ring_t *rb;
    size_t total;
} stress_t;

static void *stress_producer(void *arg) {
    stress_t *s = (stress_t *)arg;
    int16_t buf[2 * 300];
    uint32_t seed = 12345;
    size_t sent = 0;
    while (sent < s->total) {
        seed = seed * 1103515245u + 12345u;
        size_t n = 1 + (seed >> 16) % 300;
        if (n > s->total - sent) n = s->total - sent;
        for (size_t i = 0; i < n; i++) {
            uint16_t v = (uint16_t)(sent + i);
            buf[2 * i] = (int16_t)v;
            buf[2 * i + 1] = (int16_t)~v;
        }
        sk_ring_write(s->rb, buf, n);
        sent += n;
        if ((seed >> 8) % 7 == 0) sched_yield();
    }
    return NULL;
}

static void test_ring(void) {
    printf("[1] lock-free SPSC ring buffer\n");
    sk_ring_t rb;
    int16_t in[2 * 64], out[2 * 64];
    CHECK(sk_ring_init(&rb, 12) == -1, "non power-of-two capacity accepted");
    CHECK(sk_ring_init(&rb, 8) == 0 && rb.cap_frames == 8, "init cap 8");

    memset(out, 0x55, sizeof out);
    CHECK(sk_ring_read(&rb, out, 4) == 0 && all_zero(out, 8), "empty read must return silence");

    fill_frames(in, 3, 100);
    CHECK(sk_ring_write(&rb, in, 3) == 3 && sk_ring_available(&rb) == 3, "write 3");
    CHECK(sk_ring_read(&rb, out, 3) == 3 && frames_are(out, 3, 100), "read 3 round-trip");

    // Wraparound across the power-of-two boundary (positions 3..10 mod 8).
    fill_frames(in, 5, 200);
    sk_ring_write(&rb, in, 5);
    CHECK(sk_ring_read(&rb, out, 5) == 5 && frames_are(out, 5, 200), "read before wrap");
    fill_frames(in, 7, 300);
    sk_ring_write(&rb, in, 7);
    CHECK(sk_ring_read(&rb, out, 7) == 7 && frames_are(out, 7, 300), "wraparound round-trip");

    // Overrun: 6 + 5 frames into cap 8 => oldest 3 dropped.
    uint64_t over0 = atomic_load(&rb.overrun_frames);
    fill_frames(in, 6, 1);
    sk_ring_write(&rb, in, 6);
    fill_frames(in, 5, 7);
    sk_ring_write(&rb, in, 5);
    CHECK(sk_ring_available(&rb) == 8, "overrun keeps full capacity");
    CHECK(sk_ring_read(&rb, out, 8) == 8 && frames_are(out, 8, 4), "overrun must drop oldest (got first L=%d)", out[0]);
    CHECK(atomic_load(&rb.overrun_frames) - over0 == 3, "overrun counter");

    // Single write larger than capacity keeps the newest frames.
    fill_frames(in, 20, 500);
    CHECK(sk_ring_write(&rb, in, 20) == 8, "oversized write stores cap frames");
    CHECK(sk_ring_read(&rb, out, 8) == 8 && frames_are(out, 8, 512), "oversized write keeps newest");

    // Underrun: partial fill + zero pad.
    uint64_t under0 = atomic_load(&rb.underrun_frames);
    fill_frames(in, 3, 42);
    sk_ring_write(&rb, in, 3);
    memset(out, 0x55, sizeof out);
    CHECK(sk_ring_read(&rb, out, 5) == 3 && frames_are(out, 3, 42) && all_zero(out + 6, 4), "underrun partial + zero pad");
    CHECK(atomic_load(&rb.underrun_frames) - under0 == 2, "underrun counter");

    // Trim keeps only the newest frames.
    fill_frames(in, 8, 900);
    sk_ring_write(&rb, in, 8);
    sk_ring_trim(&rb, 2);
    CHECK(sk_ring_read(&rb, out, 8) == 2 && frames_are(out, 2, 906), "trim to newest 2");
    sk_ring_free(&rb);

    // Concurrent stress: producer overruns a small ring; every frame the
    // consumer sees must be intact (R == ~L) and strictly increasing.
    sk_ring_t srb;
    sk_ring_init(&srb, 1024);
    stress_t st = {&srb, 3000000};
    pthread_t th;
    pthread_create(&th, NULL, stress_producer, &st);
    int16_t chunk[2 * 333];
    long torn = 0, order = 0, seen = 0;
    int have_last = 0;
    uint16_t last = 0;
    uint32_t seed = 777;
    for (;;) {
        seed = seed * 1664525u + 1013904223u;
        size_t want = 1 + (seed >> 16) % 333;
        size_t got = sk_ring_read(&srb, chunk, want);
        for (size_t i = 0; i < got; i++) {
            uint16_t l = (uint16_t)chunk[2 * i], r = (uint16_t)chunk[2 * i + 1];
            if (r != (uint16_t)~l) torn++;
            if (have_last && (uint16_t)(l - last) == 0) order++;
            if (have_last && (uint16_t)(l - last) >= 32768) order++;
            last = l;
            have_last = 1;
            seen++;
        }
        if (got == 0) {
            int done = atomic_load(&srb.w) >= st.total && sk_ring_available(&srb) == 0;
            if (done) break;
        }
    }
    pthread_join(th, NULL);
    CHECK(torn == 0, "stress: %ld torn frames", torn);
    CHECK(order == 0, "stress: %ld out-of-order frames", order);
    CHECK(seen > 0 && last == (uint16_t)(st.total - 1), "stress: final frame delivered (seen %ld)", seen);
    printf("  stress: %ld frames consumed, %llu dropped (drop-oldest), 0 torn\n", seen,
           (unsigned long long)atomic_load(&srb.overrun_frames));
    sk_ring_free(&srb);
}

// ===========================================================================
// 2. Speaker partial-write framing
// ===========================================================================

typedef struct scripted_send {
    const ssize_t *results;
    size_t count;
    size_t next;
    uint8_t received[128];
    size_t received_len;
} scripted_send_t;

static ssize_t scripted_send_fn(void *ctx, const uint8_t *bytes, size_t len) {
    scripted_send_t *s = (scripted_send_t *)ctx;
    if (s->next >= s->count) {
        errno = EIO;
        return -1;
    }
    ssize_t result = s->results[s->next++];
    if (result < 0) {
        errno = EAGAIN;
        return -1;
    }
    if ((size_t)result > len || s->received_len + (size_t)result > sizeof s->received) {
        errno = EIO;
        return -1;
    }
    memcpy(s->received + s->received_len, bytes, (size_t)result);
    s->received_len += (size_t)result;
    return result;
}

static void reset_writer_test(sk_pcm_writer_t *w, sk_pcm_write_stats_t *stats, scripted_send_t *script,
                              const ssize_t *results, size_t count) {
    sk_pcm_writer_reset(w);
    atomic_store(&stats->eagain_events, 0);
    atomic_store(&stats->short_writes, 0);
    atomic_store(&stats->dropped_frames, 0);
    memset(script, 0, sizeof *script);
    script->results = results;
    script->count = count;
}

static void test_speaker_writer(void) {
    printf("[2] speaker partial-write stereo framing and drop counters\n");
    const uint8_t old_frames[12] = {0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11};
    const uint8_t new_frames[8] = {20, 21, 22, 23, 24, 25, 26, 27};
    uint8_t expect[sizeof old_frames + sizeof new_frames];
    sk_pcm_writer_t writer;
    sk_pcm_write_stats_t stats;
    scripted_send_t script;

    const ssize_t stalled_tail[] = {5, -1, 3, 8};
    reset_writer_test(&writer, &stats, &script, stalled_tail, sizeof stalled_tail / sizeof stalled_tail[0]);
    CHECK(sk_pcm_writer_write(&writer, &stats, scripted_send_fn, &script, old_frames, sizeof old_frames) == 0 &&
              writer.npending == 3 && script.received_len == 5,
          "misaligned short write retains exactly the partial-frame tail");
    CHECK(atomic_load(&stats.dropped_frames) == 1 && atomic_load(&stats.eagain_events) == 1 &&
              atomic_load(&stats.short_writes) == 1,
          "EAGAIN and short-write drop counters increment");
    CHECK(sk_pcm_writer_write(&writer, &stats, scripted_send_fn, &script, new_frames, sizeof new_frames) == 0 &&
              writer.npending == 0 && script.next == 4,
          "pending tail completes before newer frames");
    memcpy(expect, old_frames, 8);
    memcpy(expect + 8, new_frames, sizeof new_frames);
    CHECK(script.received_len == 16 && memcmp(script.received, expect, 16) == 0,
          "dropping whole frames never corrupts stereo L/R alignment");

    const ssize_t aligned_short[] = {4, 8};
    reset_writer_test(&writer, &stats, &script, aligned_short, 2);
    CHECK(sk_pcm_writer_write(&writer, &stats, scripted_send_fn, &script, old_frames, sizeof old_frames) == 0 &&
              writer.npending == 0 && atomic_load(&stats.dropped_frames) == 2,
          "aligned short write drops only unsent whole frames");
    memcpy(expect, old_frames, 4);
    memcpy(expect + 4, new_frames, sizeof new_frames);
    CHECK(sk_pcm_writer_write(&writer, &stats, scripted_send_fn, &script, new_frames, sizeof new_frames) == 0 &&
              script.received_len == sizeof old_frames && memcmp(script.received, expect, sizeof old_frames) == 0,
          "next frame starts on a four-byte boundary after an aligned short write");

    const ssize_t backpressured[] = {-1, 4};
    reset_writer_test(&writer, &stats, &script, backpressured, 2);
    CHECK(sk_pcm_writer_write(&writer, &stats, scripted_send_fn, &script, old_frames, 4) == 0 &&
              atomic_load(&stats.dropped_frames) == 1 && atomic_load(&stats.eagain_events) == 1 &&
              writer.npending == 0,
          "pre-write EAGAIN drops one complete frame");
    CHECK(sk_pcm_writer_write(&writer, &stats, scripted_send_fn, &script, old_frames, 4) == 0 &&
              script.received_len == 4 && memcmp(script.received, old_frames, 4) == 0,
          "writer recovers after backpressure without a residual");

    const ssize_t eof_send[] = {0};
    reset_writer_test(&writer, &stats, &script, eof_send, 1);
    errno = 0;
    CHECK(sk_pcm_writer_write(&writer, &stats, scripted_send_fn, &script, old_frames, 4) == -1 && errno == EIO,
          "zero-byte send signals hard disconnect with EIO");
}

// ===========================================================================
// 3. AudioServerPlugIn lifecycle
// ===========================================================================

static int g_props_changed;
static OSStatus host_PropertiesChanged(AudioServerPlugInHostRef h, AudioObjectID o, UInt32 n,
                                       const AudioObjectPropertyAddress *a) {
    g_props_changed++;
    return noErr;
}
static OSStatus host_CopyFromStorage(AudioServerPlugInHostRef h, CFStringRef k, CFPropertyListRef *out) {
    if (out) *out = NULL;
    return noErr;
}
static OSStatus host_WriteToStorage(AudioServerPlugInHostRef h, CFStringRef k, CFPropertyListRef d) { return noErr; }
static OSStatus host_DeleteFromStorage(AudioServerPlugInHostRef h, CFStringRef k) { return noErr; }
static OSStatus host_RequestConfigChange(AudioServerPlugInHostRef h, AudioObjectID d, UInt64 a, void *i) {
    return noErr;
}
static AudioServerPlugInHostInterface g_host = {
    .PropertiesChanged = host_PropertiesChanged,
    .CopyFromStorage = host_CopyFromStorage,
    .WriteToStorage = host_WriteToStorage,
    .DeleteFromStorage = host_DeleteFromStorage,
    .RequestDeviceConfigurationChange = host_RequestConfigChange,
};

static AudioServerPlugInDriverRef g_drv;

typedef struct clock_restart {
    AudioObjectID device;
    _Atomic int done;
    int status;
} clock_restart_t;

static void *restart_clock(void *arg) {
    clock_restart_t *test = (clock_restart_t *)arg;
    AudioServerPlugInDriverInterface *vt = *g_drv;
    test->status = 0;
    for (int i = 0; i < 200; i++) {
        if (vt->StartIO(g_drv, test->device, 100 + i) != noErr ||
            vt->StopIO(g_drv, test->device, 100 + i) != noErr) {
            test->status = -1;
            break;
        }
    }
    atomic_store_explicit(&test->done, 1, memory_order_release);
    return NULL;
}

static void test_clock_restarts(AudioObjectID device) {
    clock_restart_t test = {.device = device, .done = 0, .status = 0};
    pthread_t thread;
    CHECK(pthread_create(&thread, NULL, restart_clock, &test) == 0, "create clock restart stress thread");
    AudioServerPlugInDriverInterface *vt = *g_drv;
    mach_timebase_info_data_t tb;
    mach_timebase_info(&tb);
    uint64_t reads = 0, invalid = 0;
    do {
        Float64 sample = -1;
        UInt64 host = 0, seed = 0;
        OSStatus rc = vt->GetZeroTimeStamp(g_drv, device, 1, &sample, &host, &seed);
        uint64_t now = mach_absolute_time();
        double period_ns = 16384.0 * 1e9 / 48000.0;
        double age_ns = host <= now ? (double)(now - host) * tb.numer / tb.denom : -1.0;
        if (rc != noErr || sample < 0 || fmod(sample, 16384.0) != 0.0 || seed < 2 || age_ns < 0 ||
            age_ns > period_ns + 1000000.0)
            invalid++;
        reads++;
    } while (!atomic_load_explicit(&test.done, memory_order_acquire));
    pthread_join(thread, NULL);
    CHECK(test.status == 0, "200 concurrent StartIO/StopIO restart cycles");
    CHECK(reads > 0 && invalid == 0, "seqlocked zero timestamps stay internally consistent (%llu reads, %llu invalid)",
          (unsigned long long)reads, (unsigned long long)invalid);
}

static OSStatus get_prop(AudioObjectID obj, AudioObjectPropertySelector sel, AudioObjectPropertyScope scope,
                         UInt32 size, void *out, UInt32 *outSize) {
    AudioObjectPropertyAddress a = {sel, scope, kAudioObjectPropertyElementMain};
    UInt32 got = 0;
    OSStatus rc = (*g_drv)->GetPropertyData(g_drv, obj, getpid(), &a, 0, NULL, size, &got, out);
    if (outSize) *outSize = got;
    return rc;
}

static int cfstr_is(CFStringRef s, const char *want) {
    if (!s) return 0;
    char buf[256];
    int ok = CFStringGetCString(s, buf, sizeof buf, kCFStringEncodingUTF8) && strcmp(buf, want) == 0;
    return ok;
}

static long long ring_fill(AudioObjectID dev) {
    CFPropertyListRef v = NULL;
    if (get_prop(dev, kSelkiesPropertyRingFill, kAudioObjectPropertyScopeGlobal, sizeof v, &v, NULL) != noErr || !v)
        return -1;
    long long n = -1;
    CFNumberGetValue((CFNumberRef)v, kCFNumberLongLongType, &n);
    CFRelease(v);
    return n;
}

static int tcp_connect(uint16_t port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof sa);
    sa.sin_len = sizeof sa;
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(port);
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
    if (connect(fd, (struct sockaddr *)&sa, sizeof sa) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int read_exact(int fd, void *buf, size_t len, int timeout_ms) {
    uint8_t *p = (uint8_t *)buf;
    size_t got = 0;
    while (got < len) {
        struct pollfd pfd = {.fd = fd, .events = POLLIN};
        if (poll(&pfd, 1, timeout_ms) <= 0) return -1;
        ssize_t n = read(fd, p + got, len - got);
        if (n <= 0) return -1;
        got += (size_t)n;
    }
    return 0;
}

static int wait_for_port(uint16_t port, int timeout_ms) {
    for (int t = 0; t < timeout_ms; t += 10) {
        int fd = tcp_connect(port);
        if (fd >= 0) {
            close(fd);
            return 0;
        }
        sleep_ms(10);
    }
    return -1;
}

static int choose_test_ports(uint16_t *mic_port, uint16_t *spk_port) {
    int fds[2] = {-1, -1};
    uint16_t ports[2] = {0, 0};
    for (int i = 0; i < 2; i++) {
        fds[i] = socket(AF_INET, SOCK_STREAM, 0);
        if (fds[i] < 0) goto fail;
        struct sockaddr_in sa;
        memset(&sa, 0, sizeof sa);
        sa.sin_len = sizeof sa;
        sa.sin_family = AF_INET;
        sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        if (bind(fds[i], (struct sockaddr *)&sa, sizeof sa) != 0) goto fail;
        socklen_t sl = sizeof sa;
        if (getsockname(fds[i], (struct sockaddr *)&sa, &sl) != 0) goto fail;
        ports[i] = ntohs(sa.sin_port);
    }
    close(fds[0]);
    close(fds[1]);
    *mic_port = ports[0];
    *spk_port = ports[1];
    return 0;
fail:
    for (int i = 0; i < 2; i++)
        if (fds[i] >= 0) close(fds[i]);
    return -1;
}

static void test_driver(const char *bundle_path) {
    printf("[3] AudioServerPlugIn lifecycle (%s)\n", bundle_path);
    uint16_t mic_port = 0, spk_port = 0;
    CHECK(choose_test_ports(&mic_port, &spk_port) == 0 && mic_port != spk_port, "reserve ephemeral TCP ports");
    char mic_env[8], spk_env[8];
    snprintf(mic_env, sizeof mic_env, "%u", (unsigned)mic_port);
    snprintf(spk_env, sizeof spk_env, "%u", (unsigned)spk_port);
    setenv("SELKIES_AUDIO_MIC_PORT", mic_env, 1);
    setenv("SELKIES_AUDIO_SPK_PORT", spk_env, 1);

    CFURLRef url = CFURLCreateFromFileSystemRepresentation(NULL, (const UInt8 *)bundle_path, (CFIndex)strlen(bundle_path), true);
    CFPlugInRef plugin = url ? CFPlugInCreate(NULL, url) : NULL;
    CHECK(plugin != NULL, "CFPlugInCreate failed for %s", bundle_path);
    if (!plugin) {
        if (url) CFRelease(url);
        return;
    }
    CFArrayRef factories = CFPlugInFindFactoriesForPlugInTypeInPlugIn(kAudioServerPlugInTypeUUID, plugin);
    CHECK(factories && CFArrayGetCount(factories) == 1, "Info.plist must register exactly one AudioServerPlugIn factory");
    if (!factories || CFArrayGetCount(factories) != 1) {
        if (factories) CFRelease(factories);
        CFRelease(plugin);
        CFRelease(url);
        return;
    }
    CFUUIDRef factory = (CFUUIDRef)CFArrayGetValueAtIndex(factories, 0);
    CFStringRef fs = CFUUIDCreateString(NULL, factory);
    CHECK(cfstr_is(fs, FACTORY_UUID), "factory UUID mismatch");
    CFRelease(fs);

    // SelkiesAudioCreate via CFPlugIn => IUnknown**.
    IUnknownVTbl **iunknown = (IUnknownVTbl **)CFPlugInInstanceCreate(NULL, factory, kAudioServerPlugInTypeUUID);
    CHECK(iunknown != NULL, "SelkiesAudioCreate factory returned NULL");
    CFRelease(factories);
    if (!iunknown) {
        CFRelease(plugin);
        CFRelease(url);
        return;
    }
    LPVOID bogus = (LPVOID)1;
    CFUUIDRef bad = CFUUIDCreateFromString(NULL, CFSTR("00000000-1111-2222-3333-444444444444"));
    CHECK((*iunknown)->QueryInterface(iunknown, CFUUIDGetUUIDBytes(bad), &bogus) == E_NOINTERFACE && bogus == NULL,
          "unknown interface must give E_NOINTERFACE");
    CFRelease(bad);
    LPVOID drv = NULL;
    HRESULT hr = (*iunknown)->QueryInterface(iunknown, CFUUIDGetUUIDBytes(kAudioServerPlugInDriverInterfaceUUID), &drv);
    CHECK(hr == S_OK && drv != NULL, "QueryInterface(driver interface)");
    (*iunknown)->Release(iunknown);
    if (!drv) {
        CFRelease(plugin);
        CFRelease(url);
        return;
    }
    g_drv = (AudioServerPlugInDriverRef)drv;
    AudioServerPlugInDriverInterface *vt = *g_drv;
    CHECK(vt->QueryInterface && vt->AddRef && vt->Release && vt->Initialize && vt->CreateDevice && vt->DestroyDevice &&
              vt->AddDeviceClient && vt->RemoveDeviceClient && vt->PerformDeviceConfigurationChange &&
              vt->AbortDeviceConfigurationChange && vt->HasProperty && vt->IsPropertySettable &&
              vt->GetPropertyDataSize && vt->GetPropertyData && vt->SetPropertyData && vt->StartIO && vt->StopIO &&
              vt->GetZeroTimeStamp && vt->WillDoIOOperation && vt->BeginIOOperation && vt->DoIOOperation &&
              vt->EndIOOperation,
          "driver vtable incomplete");

    AudioServerPlugInIOCycleInfo cyc;
    memset(&cyc, 0, sizeof cyc);
    cyc.mNominalIOBufferFrameSize = 512;
    AudioServerPlugInHostInterface *hostp = &g_host;
    CHECK(vt->Initialize(g_drv, hostp) == noErr, "Initialize");
    CHECK(wait_for_port(mic_port, 3000) == 0 && wait_for_port(spk_port, 3000) == 0, "loopback ports not listening");

    // ---- Enumerate plug-in & devices ----
    AudioObjectID devs[4] = {0};
    UInt32 sz = 0;
    CHECK(get_prop(kAudioObjectPlugInObject, kAudioPlugInPropertyDeviceList, kAudioObjectPropertyScopeGlobal,
                   sizeof devs, devs, &sz) == noErr && sz == 2 * sizeof(AudioObjectID),
          "device list size %u", sz);
    AudioObjectID mic = 0, spk = 0;
    for (UInt32 i = 0; i < sz / sizeof(AudioObjectID); i++) {
        CFStringRef name = NULL, uid = NULL;
        get_prop(devs[i], kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal, sizeof name, &name, NULL);
        get_prop(devs[i], kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal, sizeof uid, &uid, NULL);
        if (cfstr_is(name, "Selkies Virtual Microphone") && cfstr_is(uid, "com.selkies.audio.mic")) mic = devs[i];
        if (cfstr_is(name, "Selkies Virtual Speaker") && cfstr_is(uid, "com.selkies.audio.speaker")) spk = devs[i];
        if (name) CFRelease(name);
        if (uid) CFRelease(uid);
    }
    CHECK(mic != 0, "Selkies Virtual Microphone not found");
    CHECK(spk != 0, "Selkies Virtual Speaker not found");
    if (!mic || !spk) goto release;

    {
        AudioObjectPropertyAddress tr = {kAudioPlugInPropertyTranslateUIDToDevice, kAudioObjectPropertyScopeGlobal,
                                         kAudioObjectPropertyElementMain};
        CFStringRef q = CFSTR("com.selkies.audio.speaker");
        AudioObjectID found = 0;
        UInt32 fsz = 0;
        CHECK(vt->GetPropertyData(g_drv, kAudioObjectPlugInObject, 0, &tr, sizeof q, &q, sizeof found, &fsz, &found) ==
                      noErr && found == spk,
              "TranslateUIDToDevice");
    }

    AudioClassID cls = 0;
    get_prop(mic, kAudioObjectPropertyClass, kAudioObjectPropertyScopeGlobal, sizeof cls, &cls, NULL);
    CHECK(cls == kAudioDeviceClassID, "device class");
    UInt32 transport = 0;
    get_prop(mic, kAudioDevicePropertyTransportType, kAudioObjectPropertyScopeGlobal, sizeof transport, &transport, NULL);
    CHECK(transport == kAudioDeviceTransportTypeVirtual, "transport type virtual");

    AudioObjectID mic_stream = 0, spk_stream = 0, none = 0;
    CHECK(get_prop(mic, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput, sizeof mic_stream, &mic_stream, &sz) ==
                  noErr && sz == sizeof(AudioObjectID),
          "mic has one input stream");
    CHECK(get_prop(mic, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeOutput, sizeof none, &none, &sz) == noErr &&
              sz == 0,
          "mic has no output stream");
    CHECK(get_prop(spk, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeOutput, sizeof spk_stream, &spk_stream,
                   &sz) == noErr && sz == sizeof(AudioObjectID),
          "speaker has one output stream");
    CHECK(get_prop(spk, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput, sizeof none, &none, &sz) == noErr &&
              sz == 0,
          "speaker has no input stream");

    AudioObjectID devlist[2] = {mic, spk};
    AudioObjectID streams[2] = {mic_stream, spk_stream};
    for (int i = 0; i < 2; i++) {
        Float64 sr = 0;
        CHECK(get_prop(devlist[i], kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal, sizeof sr, &sr,
                       NULL) == noErr && sr == 48000.0,
              "nominal sample rate %f", sr);
        AudioValueRange avr = {0, 0};
        get_prop(devlist[i], kAudioDevicePropertyAvailableNominalSampleRates, kAudioObjectPropertyScopeGlobal, sizeof avr,
                 &avr, NULL);
        CHECK(avr.mMinimum == 48000.0 && avr.mMaximum == 48000.0, "available sample rates");
        AudioStreamBasicDescription f;
        memset(&f, 0, sizeof f);
        CHECK(get_prop(streams[i], kAudioStreamPropertyVirtualFormat, kAudioObjectPropertyScopeGlobal, sizeof f, &f,
                       NULL) == noErr,
              "virtual format");
        CHECK(f.mSampleRate == 48000.0 && f.mFormatID == kAudioFormatLinearPCM && (f.mFormatFlags & kAudioFormatFlagIsFloat) &&
                  f.mChannelsPerFrame == 2 && f.mBitsPerChannel == 32 && f.mBytesPerFrame == 8 && f.mFramesPerPacket == 1,
              "stream format must be 48 kHz 2ch Float32");
        UInt32 dir = 9;
        get_prop(streams[i], kAudioStreamPropertyDirection, kAudioObjectPropertyScopeGlobal, sizeof dir, &dir, NULL);
        CHECK(dir == (i == 0 ? 1u : 0u), "stream direction");
        AudioObjectID owner = 0;
        get_prop(streams[i], kAudioObjectPropertyOwner, kAudioObjectPropertyScopeGlobal, sizeof owner, &owner, NULL);
        CHECK(owner == devlist[i], "stream owner");
        AudioObjectPropertyAddress fa = {kAudioStreamPropertyVirtualFormat, kAudioObjectPropertyScopeGlobal,
                                         kAudioObjectPropertyElementMain};
        Boolean settable = false;
        CHECK(vt->IsPropertySettable(g_drv, streams[i], 0, &fa, &settable) == noErr && settable, "format settable");
        CHECK(vt->SetPropertyData(g_drv, streams[i], 0, &fa, 0, NULL, sizeof f, &f) == noErr, "set same format");
        AudioStreamBasicDescription f44 = f;
        f44.mSampleRate = 44100.0;
        CHECK(vt->SetPropertyData(g_drv, streams[i], 0, &fa, 0, NULL, sizeof f44, &f44) != noErr, "44.1k must be rejected");
    }
    {
        AudioObjectPropertyAddress bogus_addr = {'zzzz', kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
        CHECK(!vt->HasProperty(g_drv, mic, 0, &bogus_addr), "unknown property reported present");
        AudioObjectPropertyAddress name_addr = {kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal,
                                                kAudioObjectPropertyElementMain};
        CHECK(vt->HasProperty(g_drv, mic, 0, &name_addr), "name property missing");
        CHECK(!vt->HasProperty(g_drv, 999, 0, &name_addr), "bad object reported present");
        UInt32 small = 0;
        UInt32 osz = 0;
        AudioObjectPropertyAddress sr_addr = {kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal,
                                              kAudioObjectPropertyElementMain};
        CHECK(vt->GetPropertyData(g_drv, mic, 0, &sr_addr, 0, NULL, sizeof small, &osz, &small) ==
                  kAudioHardwareBadPropertySizeError,
              "undersized property buffer must be rejected");
    }

    {
        Boolean will = false, inplace = false;
        vt->WillDoIOOperation(g_drv, mic, 1, kAudioServerPlugInIOOperationReadInput, &will, &inplace);
        CHECK(will && inplace, "mic WillDo ReadInput");
        vt->WillDoIOOperation(g_drv, mic, 1, kAudioServerPlugInIOOperationWriteMix, &will, &inplace);
        CHECK(!will, "mic must not WriteMix");
        vt->WillDoIOOperation(g_drv, spk, 1, kAudioServerPlugInIOOperationWriteMix, &will, &inplace);
        CHECK(will, "speaker WillDo WriteMix");
    }

    // ---- StartIO + clock ----
    CHECK(vt->StartIO(g_drv, mic, 1) == noErr && vt->StartIO(g_drv, spk, 1) == noErr, "StartIO");
    UInt32 running = 0;
    get_prop(mic, kAudioDevicePropertyDeviceIsRunning, kAudioObjectPropertyScopeGlobal, sizeof running, &running, NULL);
    CHECK(running == 1, "device running after StartIO");
    UInt64 first_seed = 0;
    {
        Float64 st0 = -1;
        UInt64 ht0 = 0, seed = 0;
        CHECK(vt->GetZeroTimeStamp(g_drv, mic, 1, &st0, &ht0, &seed) == noErr && st0 == 0.0 && seed == 2,
              "initial zero timestamp and clock seed");
        first_seed = seed;
        UInt32 period = 0;
        get_prop(mic, kAudioDevicePropertyZeroTimeStampPeriod, kAudioObjectPropertyScopeGlobal, sizeof period, &period, NULL);
        sleep_ms((int)(period * 1000.0 / 48000.0) + 40);
        Float64 st1 = 0;
        UInt64 ht1 = 0;
        vt->GetZeroTimeStamp(g_drv, mic, 1, &st1, &ht1, &seed);
        mach_timebase_info_data_t tb;
        mach_timebase_info(&tb);
        double ns = (double)(ht1 - ht0) * tb.numer / tb.denom;
        double expect_ns = period * 1e9 / 48000.0;
        CHECK(st1 == (Float64)period && fabs(ns - expect_ns) < 1000.0 && ht1 <= mach_absolute_time(),
              "zero timestamp advanced by one period (st=%f, dt=%.0f ns, expect %.0f)", st1, ns, expect_ns);
    }

    // ---- Virtual microphone: 1 kHz sine over loopback TCP -> ReadInput ----
    {
        enum { N = 4800 };  // 100 ms
        static int16_t sine[N * 2];
        for (int i = 0; i < N; i++) {
            int16_t v = (int16_t)lrint(sin(2.0 * M_PI * 1000.0 * i / 48000.0) * 20000.0);
            sine[2 * i] = v;
            sine[2 * i + 1] = (int16_t)-v;
        }
        // Drain anything stale, then send in odd-sized pieces to exercise frame re-alignment.
        static float scratch[N * 2];
        vt->DoIOOperation(g_drv, mic, mic_stream, 1, kAudioServerPlugInIOOperationReadInput, N, &cyc, scratch, NULL);
        int fd = tcp_connect(mic_port);
        CHECK(fd >= 0, "connect mic TCP port");
        const uint8_t *bytes = (const uint8_t *)sine;
        size_t left = sizeof sine, off = 0;
        while (fd >= 0 && left) {
            size_t chunk = left < 1001 ? left : 1001;
            ssize_t w = write(fd, bytes + off, chunk);
            if (w <= 0) break;
            off += (size_t)w;
            left -= (size_t)w;
        }
        long long fill = 0;
        for (int t = 0; t < 300 && (fill = ring_fill(mic)) < N; t++) sleep_ms(10);
        CHECK(fill == N, "mic ring fill %lld != %d", fill, N);
        static float outbuf[512 * 2];
        int exact = 1, frames_checked = 0;
        for (int base = 0; base < N; base += 512) {
            OSStatus rc = vt->BeginIOOperation(g_drv, mic, 1, kAudioServerPlugInIOOperationReadInput, 512, &cyc);
            rc |= vt->DoIOOperation(g_drv, mic, mic_stream, 1, kAudioServerPlugInIOOperationReadInput, 512, &cyc, outbuf,
                                    NULL);
            rc |= vt->EndIOOperation(g_drv, mic, 1, kAudioServerPlugInIOOperationReadInput, 512, &cyc);
            exact &= rc == noErr;
            for (int i = 0; i < 512; i++) {
                int idx = base + i;
                float el = idx < N ? sine[2 * idx] / 32768.0f : 0.0f;
                float er = idx < N ? sine[2 * idx + 1] / 32768.0f : 0.0f;
                if (outbuf[2 * i] != el || outbuf[2 * i + 1] != er) exact = 0;
                frames_checked++;
            }
        }
        CHECK(exact, "ReadInput must yield the exact Float32 sine (s16/32768) then silence");
        int peak_ok = fabsf(outbuf[0]) <= 1.0f;
        float maxv = 0;
        for (int i = 0; i < N; i++) maxv = fmaxf(maxv, fabsf(sine[2 * i] / 32768.0f));
        CHECK(peak_ok && fabsf(maxv - 20000.0f / 32768.0f) < 1e-4f, "sine amplitude");
        printf("  mic: %d frames of 1 kHz sine verified bit-exact (L=+sin, R=-sin)\n", frames_checked);
        if (fd >= 0) close(fd);
    }

    // ---- Virtual speaker: WriteMix -> speaker ring -> loopback TCP ----
    {
        int fd = tcp_connect(spk_port);
        CHECK(fd >= 0, "connect speaker TCP port");
        sleep_ms(100);  // let the bridge thread accept us
        enum { M = 960 };
        static float mix[M * 2];
        static int16_t expect[M * 2];
        for (int i = 0; i < M; i++) {
            int16_t v = (int16_t)lrint(sin(2.0 * M_PI * 1000.0 * i / 48000.0) * 30000.0);
            mix[2 * i] = v / 32768.0f;
            mix[2 * i + 1] = (int16_t)(v / 2) / 32768.0f;
            expect[2 * i] = v;
            expect[2 * i + 1] = (int16_t)(v / 2);
        }
        mix[0] = 1.5f;  // clip high
        expect[0] = 32767;
        mix[1] = -2.0f;  // clip low
        expect[1] = -32768;
        mix[2] = NAN;
        expect[2] = 0;
        OSStatus rc = vt->DoIOOperation(g_drv, spk, spk_stream, 1, kAudioServerPlugInIOOperationWriteMix, M, &cyc, mix, NULL);
        CHECK(rc == noErr, "WriteMix");
        static int16_t got[M * 2];
        CHECK(fd >= 0 && read_exact(fd, got, sizeof got, 3000) == 0, "read speaker PCM from socket");
        CHECK(memcmp(got, expect, sizeof got) == 0, "WriteMix must produce exact s16le PCM (clipped, NaN->0)");
        printf("  speaker: %d frames of WriteMix PCM verified bit-exact via socket\n", M);
        if (fd >= 0) close(fd);
    }

    // ---- Stream deactivation & StopIO ----
    {
        AudioObjectPropertyAddress act = {kAudioStreamPropertyIsActive, kAudioObjectPropertyScopeGlobal,
                                          kAudioObjectPropertyElementMain};
        UInt32 off = 0;
        int before = g_props_changed;
        CHECK(vt->SetPropertyData(g_drv, mic_stream, 0, &act, 0, NULL, sizeof off, &off) == noErr &&
                  g_props_changed == before + 1,
              "deactivate stream notifies host");
        UInt32 on = 1;
        vt->SetPropertyData(g_drv, mic_stream, 0, &act, 0, NULL, sizeof on, &on);
    }
    CHECK(vt->StopIO(g_drv, mic, 1) == noErr && vt->StopIO(g_drv, spk, 1) == noErr, "StopIO");
    get_prop(mic, kAudioDevicePropertyDeviceIsRunning, kAudioObjectPropertyScopeGlobal, sizeof running, &running, NULL);
    CHECK(running == 0, "device stopped");
    CHECK(vt->StopIO(g_drv, mic, 1) != noErr, "unbalanced StopIO must fail");
    CHECK(vt->StartIO(g_drv, mic, 1) == noErr, "restart StartIO");
    Float64 restarted_sample = -1;
    UInt64 restarted_host = 0, restarted_seed = 0;
    CHECK(vt->GetZeroTimeStamp(g_drv, mic, 1, &restarted_sample, &restarted_host, &restarted_seed) == noErr &&
              restarted_sample == 0.0 && restarted_seed == first_seed + 1,
          "StartIO establishes a new clock seed");
    CHECK(vt->StopIO(g_drv, mic, 1) == noErr, "StopIO after clock restart");
    test_clock_restarts(mic);

release:
    CHECK(vt->Release(g_drv) == 0, "final Release must drop refcount to 0");
    CHECK(tcp_connect(mic_port) < 0 && tcp_connect(spk_port) < 0, "loopback listeners closed after Release");
    g_drv = NULL;
    CFRelease(plugin);
    CFRelease(url);
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IOLBF, 0);
    const char *bundle = argc > 1 ? argv[1] : "build/SelkiesAudio.driver";
    const char *arch =
#if defined(__arm64__) || defined(__aarch64__)
        "arm64";
#else
        "x86_64";
#endif
    printf("test_hal (%s)\n", arch);
    test_ring();
    test_speaker_writer();
    test_driver(bundle);
    printf("test_hal: %d passed, %d failed\n", g_pass, g_fail);
    printf("test_hal: %s\n", g_fail == 0 ? "PASS" : "FAIL");
    return g_fail == 0 ? 0 : 1;
}
