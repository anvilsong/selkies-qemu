// SPDX-License-Identifier: Apache-2.0
//
// selkies_hal.c - SelkiesAudio.driver: a user-space CoreAudio AudioServerPlugIn
// (no KEXT, works with SIP enabled) exposing two virtual 48 kHz stereo devices:
//
//   * "Selkies Virtual Microphone" (input,  UID com.selkies.audio.mic)
//       s16le stereo PCM written by selkies-mac-agent over loopback TCP
//       -> lock-free ring -> Float32 ReadInput.
//   * "Selkies Virtual Speaker"    (output, UID com.selkies.audio.speaker)
//       Float32 WriteMix -> s16le lock-free ring -> nonblocking loopback TCP.
//
// Written from scratch against the public <CoreAudio/AudioServerPlugIn.h> API.
// Ports can be overridden with SELKIES_AUDIO_MIC_PORT / SELKIES_AUDIO_SPK_PORT.

#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreFoundation/CoreFoundation.h>
#include <CoreFoundation/CFPlugInCOM.h>

#include <errno.h>
#include <fcntl.h>
#include <mach/mach_time.h>
#include <math.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <syslog.h>
#include <unistd.h>

#include "pcm_writer.h"
#include "ringbuf.h"

#define SK_EXPORT __attribute__((visibility("default")))

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

enum {
    kObj_PlugIn = kAudioObjectPlugInObject,  // 1
    kObj_MicDevice = 2,
    kObj_MicStream = 3,
    kObj_SpkDevice = 4,
    kObj_SpkStream = 5,
};

#define SK_SAMPLE_RATE 48000.0
#define SK_CHANNELS 2u
#define SK_BYTES_PER_FRAME (SK_CHANNELS * (UInt32)sizeof(Float32))
#define SK_ZTS_PERIOD 16384u           // frames between zero time stamps
#define SK_RING_FRAMES SK_RING_DEFAULT_FRAMES
#define SK_SPK_TRIM_ON_CONNECT 480u
#define SK_MAX_CLIENTS 4
#define SK_CHUNK_FRAMES 256u
#define SK_SPK_PORT_DEFAULT 47101u
#define SK_MIC_PORT_DEFAULT 47102u

// Custom property: frames currently buffered in the device's ring (CFNumber).
#define kSelkiesPropertyRingFill 'srbf'

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

typedef struct sk_device {
    AudioObjectID device;
    AudioObjectID stream;
    bool is_input;
    CFStringRef name;
    CFStringRef uid;
    CFStringRef model_uid;
    CFStringRef stream_name;
    _Atomic uint32_t io_clients;
    _Atomic bool stream_active;
    _Atomic uint32_t clock_sequence;
    _Atomic uint64_t anchor_host;
    _Atomic uint64_t clock_seed;
    sk_ring_t ring;
} sk_device_t;

typedef struct sk_driver {
    _Atomic uint32_t refcount;
    AudioServerPlugInHostRef host;
    pthread_mutex_t lock;
    sk_device_t mic;
    sk_device_t spk;
    Float64 host_ticks_per_frame;
    pthread_t io_thread;
    bool io_thread_running;
    _Atomic bool stop;
    uint16_t mic_port;
    uint16_t spk_port;
    bool debug;
    sk_pcm_write_stats_t spk_stats;
} sk_driver_t;

static sk_driver_t gSK = {
    .lock = PTHREAD_MUTEX_INITIALIZER,
    .mic = {.device = kObj_MicDevice, .stream = kObj_MicStream, .is_input = true, .clock_seed = 1},
    .spk = {.device = kObj_SpkDevice, .stream = kObj_SpkStream, .is_input = false, .clock_seed = 1},
};

static sk_device_t *sk_dev(AudioObjectID id) {
    if (id == kObj_MicDevice) return &gSK.mic;
    if (id == kObj_SpkDevice) return &gSK.spk;
    return NULL;
}

static sk_device_t *sk_dev_for_stream(AudioObjectID id) {
    if (id == kObj_MicStream) return &gSK.mic;
    if (id == kObj_SpkStream) return &gSK.spk;
    return NULL;
}

static void sk_fill_asbd(AudioStreamBasicDescription *f) {
    memset(f, 0, sizeof *f);
    f->mSampleRate = SK_SAMPLE_RATE;
    f->mFormatID = kAudioFormatLinearPCM;
    f->mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagsNativeEndian | kAudioFormatFlagIsPacked;
    f->mBytesPerPacket = SK_BYTES_PER_FRAME;
    f->mFramesPerPacket = 1;
    f->mBytesPerFrame = SK_BYTES_PER_FRAME;
    f->mChannelsPerFrame = SK_CHANNELS;
    f->mBitsPerChannel = 32;
}

static bool sk_asbd_supported(const AudioStreamBasicDescription *f) {
    AudioStreamBasicDescription ours;
    sk_fill_asbd(&ours);
    return f->mSampleRate == ours.mSampleRate && f->mFormatID == ours.mFormatID &&
           (f->mFormatFlags & ~kAudioFormatFlagIsNonMixable) == ours.mFormatFlags &&
           f->mBytesPerFrame == ours.mBytesPerFrame && f->mChannelsPerFrame == ours.mChannelsPerFrame &&
           f->mBitsPerChannel == ours.mBitsPerChannel && f->mFramesPerPacket == 1;
}

// ---------------------------------------------------------------------------
// Socket bridge thread (non-RT)
// ---------------------------------------------------------------------------

typedef struct sk_client {
    int fd;
    uint8_t partial[4];
    size_t npartial;
    sk_pcm_writer_t writer;
} sk_client_t;

static int sk_listen_loopback(uint16_t port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof sa);
    sa.sin_len = sizeof sa;
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(port);
    if (bind(fd, (struct sockaddr *)&sa, sizeof sa) != 0 || listen(fd, SK_MAX_CLIENTS) != 0) {
        close(fd);
        return -1;
    }
    fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK);
    fcntl(fd, F_SETFD, FD_CLOEXEC);
    return fd;
}

static void sk_client_close(sk_client_t *c) {
    if (c->fd >= 0) close(c->fd);
    c->fd = -1;
    c->npartial = 0;
    sk_pcm_writer_reset(&c->writer);
}

static void sk_accept(int lfd, sk_client_t *clients, bool speaker) {
    for (;;) {
        int fd = accept(lfd, NULL, NULL);
        if (fd < 0) return;
        int one = 1;
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
        setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
        fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK);
        if (speaker) {
            for (int i = 0; i < SK_MAX_CLIENTS; i++) sk_client_close(&clients[i]);
        }
        int slot = -1;
        for (int i = 0; i < SK_MAX_CLIENTS; i++)
            if (clients[i].fd < 0) {
                slot = i;
                break;
            }
        if (slot < 0) {
            close(fd);
            continue;
        }
        clients[slot].fd = fd;
        clients[slot].npartial = 0;
        sk_pcm_writer_reset(&clients[slot].writer);
        if (speaker) sk_ring_trim(&gSK.spk.ring, SK_SPK_TRIM_ON_CONNECT);
    }
}

// Ingest PCM bytes from a mic client, keeping frame alignment across reads.
static void sk_mic_ingest(sk_client_t *c) {
    uint8_t buf[4 + 16384];
    for (;;) {
        memcpy(buf, c->partial, c->npartial);
        ssize_t n = read(c->fd, buf + c->npartial, sizeof buf - c->npartial);
        if (n == 0 || (n < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR)) {
            sk_client_close(c);
            return;
        }
        if (n < 0) return;
        size_t total = c->npartial + (size_t)n;
        size_t frames = total / 4;
        if (frames) {
            int16_t aligned[(sizeof buf / 4) * 2];
            memcpy(aligned, buf, frames * 4);
            sk_ring_write(&gSK.mic.ring, aligned, frames);
        }
        c->npartial = total - frames * 4;
        memcpy(c->partial, buf + frames * 4, c->npartial);
    }
}

static ssize_t sk_spk_send(void *ctx, const uint8_t *p, size_t len) {
    int fd = (int)(intptr_t)ctx;
    return send(fd, p, len, MSG_DONTWAIT);
}

static int sk_spk_write(sk_client_t *c, const uint8_t *p, size_t len) {
    return sk_pcm_writer_write(&c->writer, &gSK.spk_stats, sk_spk_send, (void *)(intptr_t)c->fd, p, len);
}

static void sk_spk_drain(sk_client_t *clients) {
    bool any = false;
    for (int i = 0; i < SK_MAX_CLIENTS; i++) any |= clients[i].fd >= 0;
    if (!any) return;
    int16_t tmp[1024 * SK_CHANNELS];
    for (;;) {
        size_t avail = sk_ring_available(&gSK.spk.ring);
        if (avail == 0) return;
        if (avail > 1024) avail = 1024;
        size_t got = sk_ring_read(&gSK.spk.ring, tmp, avail);
        if (got == 0) return;
        for (int i = 0; i < SK_MAX_CLIENTS; i++)
            if (clients[i].fd >= 0 && sk_spk_write(&clients[i], (const uint8_t *)tmp, got * 4) != 0)
                sk_client_close(&clients[i]);
    }
}

static void *sk_io_thread(void *arg) {
    (void)arg;
    pthread_setname_np("SelkiesAudio.sockets");
    pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    int mic_l = -1, spk_l = -1;
    sk_client_t mic_c[SK_MAX_CLIENTS], spk_c[SK_MAX_CLIENTS];
    for (int i = 0; i < SK_MAX_CLIENTS; i++) {
        mic_c[i].fd = spk_c[i].fd = -1;
        mic_c[i].npartial = spk_c[i].npartial = 0;
        sk_pcm_writer_reset(&mic_c[i].writer);
        sk_pcm_writer_reset(&spk_c[i].writer);
    }
    uint64_t next_bind = 0;
    uint64_t next_log = 0;
    uint64_t previous[7] = {0};

    while (!atomic_load(&gSK.stop)) {
        uint64_t now_ns = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
        if (now_ns >= next_log) {
            uint64_t current[7] = {
                atomic_load(&gSK.spk_stats.dropped_frames), atomic_load(&gSK.spk_stats.eagain_events),
                atomic_load(&gSK.spk_stats.short_writes),   atomic_load(&gSK.spk.ring.overrun_frames),
                atomic_load(&gSK.spk.ring.underrun_frames), atomic_load(&gSK.mic.ring.overrun_frames),
                atomic_load(&gSK.mic.ring.underrun_frames),
            };
            if (gSK.debug || memcmp(current, previous, sizeof current) != 0) {
                int connected = 0;
                for (int i = 0; i < SK_MAX_CLIENTS; i++) connected += spk_c[i].fd >= 0;
                syslog(LOG_NOTICE,
                       "SelkiesAudio: speaker clients %d, dropped %llu, EAGAIN %llu, short writes %llu, "
                       "spk overrun/underrun %llu/%llu, mic overrun/underrun %llu/%llu",
                       connected, (unsigned long long)current[0], (unsigned long long)current[1],
                       (unsigned long long)current[2], (unsigned long long)current[3],
                       (unsigned long long)current[4], (unsigned long long)current[5],
                       (unsigned long long)current[6]);
                memcpy(previous, current, sizeof previous);
            }
            next_log = now_ns + 1000000000ull;
        }
        if ((mic_l < 0 || spk_l < 0) && now_ns >= next_bind) {
            if (mic_l < 0) mic_l = sk_listen_loopback(gSK.mic_port);
            if (spk_l < 0) spk_l = sk_listen_loopback(gSK.spk_port);
            if (mic_l < 0 || spk_l < 0) {
                syslog(LOG_WARNING, "SelkiesAudio: cannot bind loopback ports %u / %u (errno %d), retrying",
                       (unsigned)gSK.mic_port, (unsigned)gSK.spk_port, errno);
                next_bind = now_ns + 2000000000ull;
            }
        }
        struct pollfd pfd[2 + 2 * SK_MAX_CLIENTS];
        sk_client_t *owner[2 + 2 * SK_MAX_CLIENTS];
        nfds_t n = 0;
        if (mic_l >= 0) pfd[n] = (struct pollfd){.fd = mic_l, .events = POLLIN}, owner[n++] = NULL;
        if (spk_l >= 0) pfd[n] = (struct pollfd){.fd = spk_l, .events = POLLIN}, owner[n++] = NULL;
        for (int i = 0; i < SK_MAX_CLIENTS; i++) {
            if (mic_c[i].fd >= 0) pfd[n] = (struct pollfd){.fd = mic_c[i].fd, .events = POLLIN}, owner[n++] = &mic_c[i];
            if (spk_c[i].fd >= 0) pfd[n] = (struct pollfd){.fd = spk_c[i].fd, .events = POLLIN}, owner[n++] = &spk_c[i];
        }
        int rc = poll(pfd, n, 5);
        if (rc > 0) {
            for (nfds_t i = 0; i < n; i++) {
                if (!pfd[i].revents) continue;
                if (pfd[i].fd == mic_l && !owner[i]) {
                    sk_accept(mic_l, mic_c, false);
                } else if (pfd[i].fd == spk_l && !owner[i]) {
                    sk_accept(spk_l, spk_c, true);
                } else if (owner[i] >= mic_c && owner[i] < mic_c + SK_MAX_CLIENTS) {
                    sk_mic_ingest(owner[i]);
                } else if (owner[i]) {
                    // Speaker clients only receive; any input/EOF/hangup is drained or closes.
                    uint8_t junk[256];
                    ssize_t r = read(owner[i]->fd, junk, sizeof junk);
                    if (r == 0 || (r < 0 && errno != EAGAIN && errno != EINTR)) sk_client_close(owner[i]);
                }
            }
        }
        sk_spk_drain(spk_c);
    }
    for (int i = 0; i < SK_MAX_CLIENTS; i++) {
        sk_client_close(&mic_c[i]);
        sk_client_close(&spk_c[i]);
    }
    if (mic_l >= 0) close(mic_l);
    if (spk_l >= 0) close(spk_l);
    return NULL;
}

// ---------------------------------------------------------------------------
// IUnknown / lifecycle
// ---------------------------------------------------------------------------

static HRESULT SK_QueryInterface(void *inDriver, REFIID inUUID, LPVOID *outInterface);
static ULONG SK_AddRef(void *inDriver);
static ULONG SK_Release(void *inDriver);
static OSStatus SK_Initialize(AudioServerPlugInDriverRef inDriver, AudioServerPlugInHostRef inHost);
static OSStatus SK_CreateDevice(AudioServerPlugInDriverRef, CFDictionaryRef, const AudioServerPlugInClientInfo *,
                                AudioObjectID *);
static OSStatus SK_DestroyDevice(AudioServerPlugInDriverRef, AudioObjectID);
static OSStatus SK_AddDeviceClient(AudioServerPlugInDriverRef, AudioObjectID, const AudioServerPlugInClientInfo *);
static OSStatus SK_RemoveDeviceClient(AudioServerPlugInDriverRef, AudioObjectID, const AudioServerPlugInClientInfo *);
static OSStatus SK_PerformDeviceConfigurationChange(AudioServerPlugInDriverRef, AudioObjectID, UInt64, void *);
static OSStatus SK_AbortDeviceConfigurationChange(AudioServerPlugInDriverRef, AudioObjectID, UInt64, void *);
static Boolean SK_HasProperty(AudioServerPlugInDriverRef, AudioObjectID, pid_t, const AudioObjectPropertyAddress *);
static OSStatus SK_IsPropertySettable(AudioServerPlugInDriverRef, AudioObjectID, pid_t,
                                      const AudioObjectPropertyAddress *, Boolean *);
static OSStatus SK_GetPropertyDataSize(AudioServerPlugInDriverRef, AudioObjectID, pid_t,
                                       const AudioObjectPropertyAddress *, UInt32, const void *, UInt32 *);
static OSStatus SK_GetPropertyData(AudioServerPlugInDriverRef, AudioObjectID, pid_t, const AudioObjectPropertyAddress *,
                                   UInt32, const void *, UInt32, UInt32 *, void *);
static OSStatus SK_SetPropertyData(AudioServerPlugInDriverRef, AudioObjectID, pid_t, const AudioObjectPropertyAddress *,
                                   UInt32, const void *, UInt32, const void *);
static OSStatus SK_StartIO(AudioServerPlugInDriverRef, AudioObjectID, UInt32);
static OSStatus SK_StopIO(AudioServerPlugInDriverRef, AudioObjectID, UInt32);
static OSStatus SK_GetZeroTimeStamp(AudioServerPlugInDriverRef, AudioObjectID, UInt32, Float64 *, UInt64 *, UInt64 *);
static OSStatus SK_WillDoIOOperation(AudioServerPlugInDriverRef, AudioObjectID, UInt32, UInt32, Boolean *, Boolean *);
static OSStatus SK_BeginIOOperation(AudioServerPlugInDriverRef, AudioObjectID, UInt32, UInt32, UInt32,
                                    const AudioServerPlugInIOCycleInfo *);
static OSStatus SK_DoIOOperation(AudioServerPlugInDriverRef, AudioObjectID, AudioObjectID, UInt32, UInt32, UInt32,
                                 const AudioServerPlugInIOCycleInfo *, void *, void *);
static OSStatus SK_EndIOOperation(AudioServerPlugInDriverRef, AudioObjectID, UInt32, UInt32, UInt32,
                                  const AudioServerPlugInIOCycleInfo *);

static AudioServerPlugInDriverInterface gInterface = {
    NULL,
    SK_QueryInterface,
    SK_AddRef,
    SK_Release,
    SK_Initialize,
    SK_CreateDevice,
    SK_DestroyDevice,
    SK_AddDeviceClient,
    SK_RemoveDeviceClient,
    SK_PerformDeviceConfigurationChange,
    SK_AbortDeviceConfigurationChange,
    SK_HasProperty,
    SK_IsPropertySettable,
    SK_GetPropertyDataSize,
    SK_GetPropertyData,
    SK_SetPropertyData,
    SK_StartIO,
    SK_StopIO,
    SK_GetZeroTimeStamp,
    SK_WillDoIOOperation,
    SK_BeginIOOperation,
    SK_DoIOOperation,
    SK_EndIOOperation,
};
static AudioServerPlugInDriverInterface *gInterfacePtr = &gInterface;
static AudioServerPlugInDriverRef gDriverRef = &gInterfacePtr;

#define SK_CHECK_DRIVER(d) \
    if ((d) != gDriverRef) return kAudioHardwareBadObjectError

// CFPlugIn factory (name must match CFPlugInFactories in Info.plist).
SK_EXPORT void *SelkiesAudioCreate(CFAllocatorRef inAllocator, CFUUIDRef inRequestedTypeUUID) {
    (void)inAllocator;
    if (!inRequestedTypeUUID || !CFEqual(inRequestedTypeUUID, kAudioServerPlugInTypeUUID)) return NULL;
    atomic_fetch_add(&gSK.refcount, 1);
    return gDriverRef;
}

static HRESULT SK_QueryInterface(void *inDriver, REFIID inUUID, LPVOID *outInterface) {
    if (inDriver != gDriverRef || !outInterface) return kAudioHardwareIllegalOperationError;
    CFUUIDRef req = CFUUIDCreateFromUUIDBytes(NULL, inUUID);
    if (!req) return kAudioHardwareIllegalOperationError;
    HRESULT rc = E_NOINTERFACE;
    if (CFEqual(req, IUnknownUUID) || CFEqual(req, kAudioServerPlugInDriverInterfaceUUID)) {
        atomic_fetch_add(&gSK.refcount, 1);
        *outInterface = gDriverRef;
        rc = S_OK;
    } else {
        *outInterface = NULL;
    }
    CFRelease(req);
    return rc;
}

static ULONG SK_AddRef(void *inDriver) {
    if (inDriver != gDriverRef) return 0;
    return atomic_fetch_add(&gSK.refcount, 1) + 1;
}

static void sk_teardown(void) {
    pthread_mutex_lock(&gSK.lock);
    if (gSK.io_thread_running) {
        atomic_store(&gSK.stop, true);
        pthread_join(gSK.io_thread, NULL);
        gSK.io_thread_running = false;
    }
    sk_ring_free(&gSK.mic.ring);
    sk_ring_free(&gSK.spk.ring);
    gSK.host = NULL;
    pthread_mutex_unlock(&gSK.lock);
}

static ULONG SK_Release(void *inDriver) {
    if (inDriver != gDriverRef) return 0;
    uint32_t cur = atomic_load(&gSK.refcount);
    while (cur > 0 && !atomic_compare_exchange_weak(&gSK.refcount, &cur, cur - 1)) {
    }
    if (cur == 1) sk_teardown();
    return cur ? cur - 1 : 0;
}

static void sk_init_device_strings(void) {
    gSK.mic.name = CFSTR("Selkies Virtual Microphone");
    gSK.mic.uid = CFSTR("com.selkies.audio.mic");
    gSK.mic.model_uid = CFSTR("com.selkies.audio.model.mic");
    gSK.mic.stream_name = CFSTR("Selkies Microphone Input");
    gSK.spk.name = CFSTR("Selkies Virtual Speaker");
    gSK.spk.uid = CFSTR("com.selkies.audio.speaker");
    gSK.spk.model_uid = CFSTR("com.selkies.audio.model.speaker");
    gSK.spk.stream_name = CFSTR("Selkies Speaker Output");
}

static uint16_t sk_port_from_env(const char *env, uint16_t fallback) {
    const char *v = getenv(env);
    if (!v || !*v) return fallback;
    char *end = NULL;
    errno = 0;
    unsigned long port = strtoul(v, &end, 10);
    if (errno || !end || *end || port == 0 || port > 65535) return fallback;
    return (uint16_t)port;
}

static OSStatus SK_Initialize(AudioServerPlugInDriverRef inDriver, AudioServerPlugInHostRef inHost) {
    SK_CHECK_DRIVER(inDriver);
    pthread_mutex_lock(&gSK.lock);
    gSK.host = inHost;
    sk_init_device_strings();
    mach_timebase_info_data_t tb;
    mach_timebase_info(&tb);
    // host ticks = ns * denom / numer
    gSK.host_ticks_per_frame = (1.0e9 / SK_SAMPLE_RATE) * (Float64)tb.denom / (Float64)tb.numer;
    OSStatus rc = noErr;
    if (!gSK.mic.ring.buf && sk_ring_init(&gSK.mic.ring, SK_RING_FRAMES) != 0) rc = kAudioHardwareUnspecifiedError;
    if (!gSK.spk.ring.buf && sk_ring_init(&gSK.spk.ring, SK_RING_FRAMES) != 0) rc = kAudioHardwareUnspecifiedError;
    atomic_store(&gSK.mic.stream_active, true);
    atomic_store(&gSK.spk.stream_active, true);
    gSK.mic_port = sk_port_from_env("SELKIES_AUDIO_MIC_PORT", SK_MIC_PORT_DEFAULT);
    gSK.spk_port = sk_port_from_env("SELKIES_AUDIO_SPK_PORT", SK_SPK_PORT_DEFAULT);
    const char *debug = getenv("SELKIES_AUDIO_DEBUG");
    gSK.debug = debug && *debug && strcmp(debug, "0") != 0;
    if (rc == noErr && !gSK.io_thread_running) {
        atomic_store(&gSK.stop, false);
        if (pthread_create(&gSK.io_thread, NULL, sk_io_thread, NULL) == 0)
            gSK.io_thread_running = true;
        else
            rc = kAudioHardwareUnspecifiedError;
    }
    pthread_mutex_unlock(&gSK.lock);
    return rc;
}

static OSStatus SK_CreateDevice(AudioServerPlugInDriverRef inDriver, CFDictionaryRef inDescription,
                                const AudioServerPlugInClientInfo *inClientInfo, AudioObjectID *outDeviceObjectID) {
    SK_CHECK_DRIVER(inDriver);
    return kAudioHardwareUnsupportedOperationError;  // fixed device set
}

static OSStatus SK_DestroyDevice(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID) {
    SK_CHECK_DRIVER(inDriver);
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus SK_AddDeviceClient(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                   const AudioServerPlugInClientInfo *inClientInfo) {
    SK_CHECK_DRIVER(inDriver);
    return sk_dev(inDeviceObjectID) ? noErr : kAudioHardwareBadObjectError;
}

static OSStatus SK_RemoveDeviceClient(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                      const AudioServerPlugInClientInfo *inClientInfo) {
    SK_CHECK_DRIVER(inDriver);
    return sk_dev(inDeviceObjectID) ? noErr : kAudioHardwareBadObjectError;
}

static OSStatus SK_PerformDeviceConfigurationChange(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                                    UInt64 inChangeAction, void *inChangeInfo) {
    SK_CHECK_DRIVER(inDriver);
    return sk_dev(inDeviceObjectID) ? noErr : kAudioHardwareBadObjectError;
}

static OSStatus SK_AbortDeviceConfigurationChange(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                                  UInt64 inChangeAction, void *inChangeInfo) {
    SK_CHECK_DRIVER(inDriver);
    return sk_dev(inDeviceObjectID) ? noErr : kAudioHardwareBadObjectError;
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

// `out == NULL` => size query only.
#define RET_SCALAR(T, val)                                                       \
    do {                                                                         \
        if (out) {                                                               \
            if (inSize < (UInt32)sizeof(T)) return kAudioHardwareBadPropertySizeError; \
            *(T *)out = (val);                                                   \
        }                                                                        \
        *outSize = (UInt32)sizeof(T);                                            \
        return noErr;                                                            \
    } while (0)

#define RET_ARRAY(T, arr, count)                                    \
    do {                                                            \
        UInt32 n_ = (UInt32)(count);                                \
        if (out) {                                                  \
            UInt32 m_ = inSize / (UInt32)sizeof(T);                 \
            if (m_ < n_) n_ = m_;                                   \
            if (n_) memcpy(out, (arr), n_ * sizeof(T));             \
        }                                                           \
        *outSize = n_ * (UInt32)sizeof(T);                          \
        return noErr;                                               \
    } while (0)

#define RET_CF(T, cf) RET_SCALAR(T, (T)CFRetain(cf))

static OSStatus sk_plugin_prop(const AudioObjectPropertyAddress *a, UInt32 qSize, const void *qData, UInt32 inSize,
                               UInt32 *outSize, void *out) {
    static const AudioObjectID devices[2] = {kObj_MicDevice, kObj_SpkDevice};
    switch (a->mSelector) {
        case kAudioObjectPropertyBaseClass: RET_SCALAR(AudioClassID, kAudioObjectClassID);
        case kAudioObjectPropertyClass: RET_SCALAR(AudioClassID, kAudioPlugInClassID);
        case kAudioObjectPropertyOwner: RET_SCALAR(AudioObjectID, kAudioObjectUnknown);
        case kAudioObjectPropertyManufacturer: RET_CF(CFStringRef, CFSTR("Selkies"));
        case kAudioObjectPropertyName: RET_CF(CFStringRef, CFSTR("SelkiesAudio"));
        case kAudioObjectPropertyOwnedObjects:
        case kAudioPlugInPropertyDeviceList: RET_ARRAY(AudioObjectID, devices, 2);
        case kAudioPlugInPropertyTranslateUIDToDevice: {
            AudioObjectID found = kAudioObjectUnknown;
            if (qSize == sizeof(CFStringRef) && qData) {
                CFStringRef uid = *(const CFStringRef *)qData;
                if (uid && CFEqual(uid, gSK.mic.uid)) found = kObj_MicDevice;
                if (uid && CFEqual(uid, gSK.spk.uid)) found = kObj_SpkDevice;
            }
            RET_SCALAR(AudioObjectID, found);
        }
        case kAudioPlugInPropertyResourceBundle: RET_CF(CFStringRef, CFSTR(""));
        default: return kAudioHardwareUnknownPropertyError;
    }
}

static bool sk_scope_matches(const sk_device_t *d, AudioObjectPropertyScope s) {
    return s == kAudioObjectPropertyScopeGlobal || (d->is_input && s == kAudioObjectPropertyScopeInput) ||
           (!d->is_input && s == kAudioObjectPropertyScopeOutput);
}

static OSStatus sk_device_prop(sk_device_t *d, const AudioObjectPropertyAddress *a, UInt32 inSize, UInt32 *outSize,
                               void *out) {
    switch (a->mSelector) {
        case kAudioObjectPropertyBaseClass: RET_SCALAR(AudioClassID, kAudioObjectClassID);
        case kAudioObjectPropertyClass: RET_SCALAR(AudioClassID, kAudioDeviceClassID);
        case kAudioObjectPropertyOwner: RET_SCALAR(AudioObjectID, kObj_PlugIn);
        case kAudioObjectPropertyName: RET_CF(CFStringRef, d->name);
        case kAudioObjectPropertyManufacturer: RET_CF(CFStringRef, CFSTR("Selkies"));
        case kAudioDevicePropertyDeviceUID: RET_CF(CFStringRef, d->uid);
        case kAudioDevicePropertyModelUID: RET_CF(CFStringRef, d->model_uid);
        case kAudioObjectPropertyOwnedObjects:
        case kAudioDevicePropertyStreams: {
            AudioObjectID s = d->stream;
            RET_ARRAY(AudioObjectID, &s, sk_scope_matches(d, a->mScope) ? 1 : 0);
        }
        case kAudioObjectPropertyControlList: RET_ARRAY(AudioObjectID, NULL, 0);
        case kAudioDevicePropertyTransportType: RET_SCALAR(UInt32, kAudioDeviceTransportTypeVirtual);
        case kAudioDevicePropertyRelatedDevices: {
            AudioObjectID self = d->device;
            RET_ARRAY(AudioObjectID, &self, 1);
        }
        case kAudioDevicePropertyClockDomain: RET_SCALAR(UInt32, 0);
        case kAudioDevicePropertyDeviceIsAlive: RET_SCALAR(UInt32, 1);
        case kAudioDevicePropertyDeviceIsRunning: RET_SCALAR(UInt32, atomic_load(&d->io_clients) > 0 ? 1 : 0);
        case kAudioDevicePropertyDeviceCanBeDefaultDevice: RET_SCALAR(UInt32, 1);
        case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice: RET_SCALAR(UInt32, d->is_input ? 0 : 1);
        case kAudioDevicePropertyLatency: RET_SCALAR(UInt32, 0);
        case kAudioDevicePropertySafetyOffset: RET_SCALAR(UInt32, 0);
        case kAudioDevicePropertyNominalSampleRate: RET_SCALAR(Float64, SK_SAMPLE_RATE);
        case kAudioDevicePropertyAvailableNominalSampleRates: {
            AudioValueRange r = {SK_SAMPLE_RATE, SK_SAMPLE_RATE};
            RET_ARRAY(AudioValueRange, &r, 1);
        }
        case kAudioDevicePropertyIsHidden: RET_SCALAR(UInt32, 0);
        case kAudioDevicePropertyZeroTimeStampPeriod: RET_SCALAR(UInt32, SK_ZTS_PERIOD);
        case kAudioDevicePropertyClockIsStable: RET_SCALAR(UInt32, 1);
        case kAudioDevicePropertyPreferredChannelsForStereo: {
            UInt32 ch[2] = {1, 2};
            RET_ARRAY(UInt32, ch, 2);
        }
        case kAudioDevicePropertyPreferredChannelLayout: {
            UInt32 sz = (UInt32)(offsetof(AudioChannelLayout, mChannelDescriptions) + SK_CHANNELS * sizeof(AudioChannelDescription));
            if (out) {
                if (inSize < sz) return kAudioHardwareBadPropertySizeError;
                AudioChannelLayout *l = (AudioChannelLayout *)out;
                memset(l, 0, sz);
                l->mChannelLayoutTag = kAudioChannelLayoutTag_UseChannelDescriptions;
                l->mNumberChannelDescriptions = SK_CHANNELS;
                l->mChannelDescriptions[0].mChannelLabel = kAudioChannelLabel_Left;
                l->mChannelDescriptions[1].mChannelLabel = kAudioChannelLabel_Right;
            }
            *outSize = sz;
            return noErr;
        }
        case kAudioObjectPropertyCustomPropertyInfoList: {
            AudioServerPlugInCustomPropertyInfo info = {kSelkiesPropertyRingFill,
                                                        kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
                                                        kAudioServerPlugInCustomPropertyDataTypeNone};
            RET_ARRAY(AudioServerPlugInCustomPropertyInfo, &info, 1);
        }
        case kSelkiesPropertyRingFill: {
            if (out) {
                if (inSize < sizeof(CFPropertyListRef)) return kAudioHardwareBadPropertySizeError;
                long long fill = d->ring.buf ? (long long)sk_ring_available(&d->ring) : 0;
                *(CFPropertyListRef *)out = CFNumberCreate(NULL, kCFNumberLongLongType, &fill);
            }
            *outSize = sizeof(CFPropertyListRef);
            return noErr;
        }
        default: return kAudioHardwareUnknownPropertyError;
    }
}

static OSStatus sk_stream_prop(sk_device_t *d, const AudioObjectPropertyAddress *a, UInt32 inSize, UInt32 *outSize,
                               void *out) {
    switch (a->mSelector) {
        case kAudioObjectPropertyBaseClass: RET_SCALAR(AudioClassID, kAudioObjectClassID);
        case kAudioObjectPropertyClass: RET_SCALAR(AudioClassID, kAudioStreamClassID);
        case kAudioObjectPropertyOwner: RET_SCALAR(AudioObjectID, d->device);
        case kAudioObjectPropertyOwnedObjects: RET_ARRAY(AudioObjectID, NULL, 0);
        case kAudioObjectPropertyName: RET_CF(CFStringRef, d->stream_name);
        case kAudioStreamPropertyIsActive: RET_SCALAR(UInt32, atomic_load(&d->stream_active) ? 1 : 0);
        case kAudioStreamPropertyDirection: RET_SCALAR(UInt32, d->is_input ? 1 : 0);
        case kAudioStreamPropertyTerminalType:
            RET_SCALAR(UInt32, d->is_input ? kAudioStreamTerminalTypeMicrophone : kAudioStreamTerminalTypeSpeaker);
        case kAudioStreamPropertyStartingChannel: RET_SCALAR(UInt32, 1);
        case kAudioStreamPropertyLatency: RET_SCALAR(UInt32, 0);
        case kAudioStreamPropertyVirtualFormat:
        case kAudioStreamPropertyPhysicalFormat: {
            AudioStreamBasicDescription f;
            sk_fill_asbd(&f);
            RET_SCALAR(AudioStreamBasicDescription, f);
        }
        case kAudioStreamPropertyAvailableVirtualFormats:
        case kAudioStreamPropertyAvailablePhysicalFormats: {
            AudioStreamRangedDescription rd;
            sk_fill_asbd(&rd.mFormat);
            rd.mSampleRateRange.mMinimum = rd.mSampleRateRange.mMaximum = SK_SAMPLE_RATE;
            RET_ARRAY(AudioStreamRangedDescription, &rd, 1);
        }
        default: return kAudioHardwareUnknownPropertyError;
    }
}

static OSStatus sk_get_prop(AudioObjectID obj, const AudioObjectPropertyAddress *a, UInt32 qSize, const void *qData,
                            UInt32 inSize, UInt32 *outSize, void *out) {
    if (!a || !outSize) return kAudioHardwareIllegalOperationError;
    if (obj == kObj_PlugIn) return sk_plugin_prop(a, qSize, qData, inSize, outSize, out);
    sk_device_t *d = sk_dev(obj);
    if (d) return sk_device_prop(d, a, inSize, outSize, out);
    d = sk_dev_for_stream(obj);
    if (d) return sk_stream_prop(d, a, inSize, outSize, out);
    return kAudioHardwareBadObjectError;
}

static Boolean SK_HasProperty(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientPID,
                              const AudioObjectPropertyAddress *inAddress) {
    if (inDriver != gDriverRef) return false;
    UInt32 sz = 0;
    return sk_get_prop(inObjectID, inAddress, 0, NULL, 0, &sz, NULL) == noErr;
}

static bool sk_settable(AudioObjectID obj, AudioObjectPropertySelector sel) {
    if (sk_dev(obj)) return sel == kAudioDevicePropertyNominalSampleRate;
    if (sk_dev_for_stream(obj))
        return sel == kAudioStreamPropertyIsActive || sel == kAudioStreamPropertyVirtualFormat ||
               sel == kAudioStreamPropertyPhysicalFormat;
    return false;
}

static OSStatus SK_IsPropertySettable(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientPID,
                                      const AudioObjectPropertyAddress *inAddress, Boolean *outIsSettable) {
    SK_CHECK_DRIVER(inDriver);
    if (!outIsSettable) return kAudioHardwareIllegalOperationError;
    UInt32 sz = 0;
    OSStatus rc = sk_get_prop(inObjectID, inAddress, 0, NULL, 0, &sz, NULL);
    if (rc != noErr) return rc;
    *outIsSettable = sk_settable(inObjectID, inAddress->mSelector);
    return noErr;
}

static OSStatus SK_GetPropertyDataSize(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientPID,
                                       const AudioObjectPropertyAddress *inAddress, UInt32 inQualifierDataSize,
                                       const void *inQualifierData, UInt32 *outDataSize) {
    SK_CHECK_DRIVER(inDriver);
    return sk_get_prop(inObjectID, inAddress, inQualifierDataSize, inQualifierData, 0, outDataSize, NULL);
}

static OSStatus SK_GetPropertyData(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientPID,
                                   const AudioObjectPropertyAddress *inAddress, UInt32 inQualifierDataSize,
                                   const void *inQualifierData, UInt32 inDataSize, UInt32 *outDataSize, void *outData) {
    SK_CHECK_DRIVER(inDriver);
    if (!outData) return kAudioHardwareIllegalOperationError;
    return sk_get_prop(inObjectID, inAddress, inQualifierDataSize, inQualifierData, inDataSize, outDataSize, outData);
}

static OSStatus SK_SetPropertyData(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientPID,
                                   const AudioObjectPropertyAddress *inAddress, UInt32 inQualifierDataSize,
                                   const void *inQualifierData, UInt32 inDataSize, const void *inData) {
    SK_CHECK_DRIVER(inDriver);
    if (!inAddress || !inData) return kAudioHardwareIllegalOperationError;
    UInt32 sz = 0;
    OSStatus rc = sk_get_prop(inObjectID, inAddress, 0, NULL, 0, &sz, NULL);
    if (rc != noErr) return rc;
    if (!sk_settable(inObjectID, inAddress->mSelector)) return kAudioHardwareUnsupportedOperationError;
    switch (inAddress->mSelector) {
        case kAudioDevicePropertyNominalSampleRate:
            if (inDataSize != sizeof(Float64)) return kAudioHardwareBadPropertySizeError;
            return *(const Float64 *)inData == SK_SAMPLE_RATE ? noErr : kAudioDeviceUnsupportedFormatError;
        case kAudioStreamPropertyIsActive: {
            if (inDataSize != sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
            sk_device_t *d = sk_dev_for_stream(inObjectID);
            bool active = *(const UInt32 *)inData != 0;
            if (atomic_exchange(&d->stream_active, active) != active && gSK.host) {
                AudioObjectPropertyAddress changed = {kAudioStreamPropertyIsActive, kAudioObjectPropertyScopeGlobal,
                                                      kAudioObjectPropertyElementMain};
                gSK.host->PropertiesChanged(gSK.host, inObjectID, 1, &changed);
            }
            return noErr;
        }
        case kAudioStreamPropertyVirtualFormat:
        case kAudioStreamPropertyPhysicalFormat:
            if (inDataSize != sizeof(AudioStreamBasicDescription)) return kAudioHardwareBadPropertySizeError;
            return sk_asbd_supported((const AudioStreamBasicDescription *)inData) ? noErr
                                                                                   : kAudioDeviceUnsupportedFormatError;
        default: return kAudioHardwareUnsupportedOperationError;
    }
}

// ---------------------------------------------------------------------------
// IO
// ---------------------------------------------------------------------------

static OSStatus SK_StartIO(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID) {
    SK_CHECK_DRIVER(inDriver);
    sk_device_t *d = sk_dev(inDeviceObjectID);
    if (!d) return kAudioHardwareBadObjectError;
    pthread_mutex_lock(&gSK.lock);
    if (atomic_load(&d->io_clients) == 0) {
        atomic_fetch_add_explicit(&d->clock_sequence, 1, memory_order_acq_rel);
        atomic_store_explicit(&d->anchor_host, mach_absolute_time(), memory_order_relaxed);
        atomic_fetch_add_explicit(&d->clock_seed, 1, memory_order_relaxed);
        atomic_fetch_add_explicit(&d->clock_sequence, 1, memory_order_release);
    }
    atomic_fetch_add(&d->io_clients, 1);
    pthread_mutex_unlock(&gSK.lock);
    return noErr;
}

static OSStatus SK_StopIO(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID) {
    SK_CHECK_DRIVER(inDriver);
    sk_device_t *d = sk_dev(inDeviceObjectID);
    if (!d) return kAudioHardwareBadObjectError;
    pthread_mutex_lock(&gSK.lock);
    OSStatus rc = noErr;
    if (atomic_load(&d->io_clients) == 0)
        rc = kAudioHardwareIllegalOperationError;
    else
        atomic_fetch_sub(&d->io_clients, 1);
    pthread_mutex_unlock(&gSK.lock);
    return rc;
}

// Zero time stamps every SK_ZTS_PERIOD frames on a mach_absolute_time() timeline:
// the sample clock is derived purely from the host clock, so it cannot drift.
static OSStatus SK_GetZeroTimeStamp(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                    UInt32 inClientID, Float64 *outSampleTime, UInt64 *outHostTime, UInt64 *outSeed) {
    SK_CHECK_DRIVER(inDriver);
    sk_device_t *d = sk_dev(inDeviceObjectID);
    if (!d || !outSampleTime || !outHostTime || !outSeed) return kAudioHardwareBadObjectError;
    const Float64 ticks_per_period = gSK.host_ticks_per_frame * SK_ZTS_PERIOD;
    uint64_t anchor = 0, now = 0, seed = 0;
    for (;;) {
        uint32_t sequence = atomic_load_explicit(&d->clock_sequence, memory_order_acquire);
        if (sequence & 1u) continue;
        now = mach_absolute_time();
        anchor = atomic_load_explicit(&d->anchor_host, memory_order_relaxed);
        seed = atomic_load_explicit(&d->clock_seed, memory_order_relaxed);
        atomic_thread_fence(memory_order_acquire);
        if (sequence == atomic_load_explicit(&d->clock_sequence, memory_order_acquire)) break;
    }
    uint64_t count = now > anchor ? (uint64_t)((Float64)(now - anchor) / ticks_per_period) : 0;
    *outSampleTime = (Float64)count * SK_ZTS_PERIOD;
    *outHostTime = anchor + (UInt64)((Float64)count * ticks_per_period);
    *outSeed = seed;
    return noErr;
}

static OSStatus SK_WillDoIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                     UInt32 inClientID, UInt32 inOperationID, Boolean *outWillDo,
                                     Boolean *outWillDoInPlace) {
    SK_CHECK_DRIVER(inDriver);
    sk_device_t *d = sk_dev(inDeviceObjectID);
    if (!d) return kAudioHardwareBadObjectError;
    Boolean will = false;
    if (d->is_input && inOperationID == kAudioServerPlugInIOOperationReadInput) will = true;
    if (!d->is_input && inOperationID == kAudioServerPlugInIOOperationWriteMix) will = true;
    if (outWillDo) *outWillDo = will;
    if (outWillDoInPlace) *outWillDoInPlace = true;
    return noErr;
}

static OSStatus SK_BeginIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                    UInt32 inClientID, UInt32 inOperationID, UInt32 inIOBufferFrameSize,
                                    const AudioServerPlugInIOCycleInfo *inIOCycleInfo) {
    SK_CHECK_DRIVER(inDriver);
    return sk_dev(inDeviceObjectID) ? noErr : kAudioHardwareBadObjectError;
}

// Real-time: no locks, no allocation, no syscalls.
static OSStatus SK_DoIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                 AudioObjectID inStreamObjectID, UInt32 inClientID, UInt32 inOperationID,
                                 UInt32 inIOBufferFrameSize, const AudioServerPlugInIOCycleInfo *inIOCycleInfo,
                                 void *ioMainBuffer, void *ioSecondaryBuffer) {
    SK_CHECK_DRIVER(inDriver);
    sk_device_t *d = sk_dev(inDeviceObjectID);
    if (!d || d->stream != inStreamObjectID) return kAudioHardwareBadObjectError;
    if (!ioMainBuffer) return noErr;
    int16_t tmp[SK_CHUNK_FRAMES * SK_CHANNELS];

    if (inOperationID == kAudioServerPlugInIOOperationReadInput && d->is_input) {
        Float32 *outF = (Float32 *)ioMainBuffer;
        if (!atomic_load_explicit(&d->stream_active, memory_order_relaxed)) {
            memset(outF, 0, (size_t)inIOBufferFrameSize * SK_BYTES_PER_FRAME);
            return noErr;
        }
        UInt32 done = 0;
        while (done < inIOBufferFrameSize) {
            UInt32 n = inIOBufferFrameSize - done;
            if (n > SK_CHUNK_FRAMES) n = SK_CHUNK_FRAMES;
            sk_ring_read(&d->ring, tmp, n);  // zero-filled on underrun
            Float32 *o = outF + (size_t)done * SK_CHANNELS;
            for (UInt32 i = 0; i < n * SK_CHANNELS; i++) o[i] = (Float32)tmp[i] * (1.0f / 32768.0f);
            done += n;
        }
    } else if (inOperationID == kAudioServerPlugInIOOperationWriteMix && !d->is_input) {
        if (!atomic_load_explicit(&d->stream_active, memory_order_relaxed)) return noErr;
        const Float32 *inF = (const Float32 *)ioMainBuffer;
        UInt32 done = 0;
        while (done < inIOBufferFrameSize) {
            UInt32 n = inIOBufferFrameSize - done;
            if (n > SK_CHUNK_FRAMES) n = SK_CHUNK_FRAMES;
            const Float32 *s = inF + (size_t)done * SK_CHANNELS;
            for (UInt32 i = 0; i < n * SK_CHANNELS; i++) {
                Float32 v = s[i] * 32768.0f;
                // NaN fails both comparisons and maps to 0 below.
                int32_t q = v >= 32767.0f ? 32767 : (v <= -32768.0f ? -32768 : (v == v ? (int32_t)lrintf(v) : 0));
                tmp[i] = (int16_t)q;
            }
            sk_ring_write(&d->ring, tmp, n);
            done += n;
        }
    }
    return noErr;
}

static OSStatus SK_EndIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                  UInt32 inClientID, UInt32 inOperationID, UInt32 inIOBufferFrameSize,
                                  const AudioServerPlugInIOCycleInfo *inIOCycleInfo) {
    SK_CHECK_DRIVER(inDriver);
    return sk_dev(inDeviceObjectID) ? noErr : kAudioHardwareBadObjectError;
}
