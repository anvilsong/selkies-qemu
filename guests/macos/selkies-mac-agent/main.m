// SPDX-License-Identifier: Apache-2.0
//
// main.m - selkies-mac-agent: macOS guest agent speaking SQFF v1 to the
// selkies-qemu sidecar (video, clipboard, audio, resize) with optional SQSH
// shared-memory video and a virtual-microphone bridge to SelkiesAudio.driver.

#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <getopt.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#import "capture.h"
#import "clipboard.h"
#import "display.h"
#import "logging.h"
#include "sqff.h"

#define SELKIES_AGENT_VERSION "1.1.0"
#define SELKIES_DEFAULT_PORT 47100
#define SELKIES_DEFAULT_SPK_PORT 47101
#define SELKIES_DEFAULT_MIC_PORT 47102
#define SELKIES_AUDIO_CHUNK_BYTES 960u
#define SELKIES_AUDIO_SEND_TIMEOUT_MS 200
#define SELKIES_MAX_PAYLOAD SQFF_MAX_FRAME_PAYLOAD

// ===========================================================================
// Options
// ===========================================================================

typedef struct agent_opts {
    const char *host;
    uint16_t port;
    uint32_t fps;
    uint32_t width, height;
    int hidpi;
    int second_display;
    int no_virtual_display;
    int no_video;
    int strict_video;
    int no_audio;
    const char *shm_path;
    const char *mic_sock;
    const char *spk_sock;
    uint16_t mic_port;
    uint16_t spk_port;
    int spk_port_set;
    int probe;
    int check;
    int self_test;
    int show_version;
    const char *log_file;
} agent_opts_t;

static void usage(FILE *f) {
    fprintf(f,
            "selkies-mac-agent " SELKIES_AGENT_VERSION " - macOS guest agent (SQFF v1)\n\n"
            "Usage: selkies-mac-agent --host <sidecar-host> [options]\n\n"
            "  --host <name>          sidecar host name to connect to (required to run)\n"
            "  --port <n>             sidecar TCP port (default %d)\n"
            "  --fps <n>              capture rate 1..120 (default 60)\n"
            "  --width <n>            virtual display width in points (default 1920)\n"
            "  --height <n>           virtual display height in points (default 1080)\n"
            "  --hidpi                HiDPI (2x backing) virtual display\n"
            "  --second-display       also create console 1 (secondary virtual display)\n"
            "  --no-virtual-display   capture the existing main display instead\n"
            "  --no-video             audio + bidirectional clipboard only (no Screen Recording TCC required)\n"
            "  --strict-video         do not fall back to --no-video when Screen Recording is denied\n"
            "  --no-audio             disable speaker and microphone bridging\n"
            "  --shm <path>           publish console 0 video into an SQSH region at <path>\n"
            "  --mic-port <n>         SelkiesAudio.driver mic loopback port (default %d)\n"
            "  --spk-port <n>         SelkiesAudio.driver speaker loopback port (default %d)\n"
            "  --mic-sock <path>      legacy SelkiesAudio.driver mic Unix socket\n"
            "  --spk-sock <path>      legacy speaker Unix socket; enables speaker bridging\n"
            "  --log-file <path>      append diagnostics with 5 MiB x 2 rotation\n"
            "  --probe                print runtime API availability and exit (no displays, no TCC prompts)\n"
            "  --check                preflight diagnostics; optional TCP check when --host is set\n"
            "  --version              print version and exit\n"
            "  --self-test            run deterministic unit + loopback tests and exit\n"
            "  --help                 show this help\n\n"
            "Environment defaults: SELKIES_HOST, SELKIES_PORT, SELKIES_FPS, SELKIES_WIDTH,\n"
            "SELKIES_HEIGHT, SELKIES_NO_VIDEO, SELKIES_SPK_PORT, SELKIES_MIC_PORT,\n"
            "SELKIES_LOG_FILE. Explicit command-line options take precedence.\n",
            SELKIES_DEFAULT_PORT, SELKIES_DEFAULT_MIC_PORT, SELKIES_DEFAULT_SPK_PORT);
}

static int parse_u32(const char *s, uint32_t lo, uint32_t hi, uint32_t *out) {
    char *end = NULL;
    errno = 0;
    unsigned long v = strtoul(s, &end, 10);
    if (errno || !end || *end || v < lo || v > hi) return -1;
    *out = (uint32_t)v;
    return 0;
}

static int env_u32(const char *name, uint32_t lo, uint32_t hi, uint32_t *out) {
    const char *value = getenv(name);
    if (!value || !*value) return 0;
    if (parse_u32(value, lo, hi, out) != 0) {
        fprintf(stderr, "selkies-mac-agent: invalid %s value %s\n", name, value);
        return -1;
    }
    return 0;
}

static int env_no_video(int *no_video) {
    const char *value = getenv("SELKIES_NO_VIDEO");
    if (!value || !*value) return 0;
    char lowered[16];
    size_t len = strlen(value);
    if (len >= sizeof lowered) return -1;
    for (size_t i = 0; i <= len; i++) lowered[i] = (char)tolower((unsigned char)value[i]);
    if (!strcmp(lowered, "1") || !strcmp(lowered, "true") || !strcmp(lowered, "yes") || !strcmp(lowered, "on")) {
        *no_video = 1;
        return 0;
    }
    if (!strcmp(lowered, "0") || !strcmp(lowered, "false") || !strcmp(lowered, "no") || !strcmp(lowered, "off")) {
        *no_video = 0;
        return 0;
    }
    fprintf(stderr, "selkies-mac-agent: invalid SELKIES_NO_VIDEO value %s\n", value);
    return -1;
}

static int apply_env_defaults(agent_opts_t *o) {
    uint32_t value;
    o->host = getenv("SELKIES_HOST");
    o->log_file = getenv("SELKIES_LOG_FILE");
    if (env_u32("SELKIES_PORT", 1, 65535, &value) != 0) return -1;
    if (getenv("SELKIES_PORT") && *getenv("SELKIES_PORT")) o->port = (uint16_t)value;
    if (env_u32("SELKIES_FPS", 1, 120, &o->fps) != 0 ||
        env_u32("SELKIES_WIDTH", 320, SQFF_MAX_FRAME_DIMENSION, &o->width) != 0 ||
        env_u32("SELKIES_HEIGHT", 200, SQFF_MAX_FRAME_DIMENSION, &o->height) != 0 ||
        env_u32("SELKIES_SPK_PORT", 1, 65535, &value) != 0)
        return -1;
    if (getenv("SELKIES_SPK_PORT") && *getenv("SELKIES_SPK_PORT")) {
        o->spk_port = (uint16_t)value;
        o->spk_port_set = 1;
    }
    if (env_u32("SELKIES_MIC_PORT", 1, 65535, &value) != 0) return -1;
    if (getenv("SELKIES_MIC_PORT") && *getenv("SELKIES_MIC_PORT")) o->mic_port = (uint16_t)value;
    return env_no_video(&o->no_video);
}

static int parse_opts(int argc, char **argv, agent_opts_t *o) {
    memset(o, 0, sizeof *o);
    o->port = SELKIES_DEFAULT_PORT;
    o->fps = 60;
    o->width = 1920;
    o->height = 1080;
    o->mic_port = SELKIES_DEFAULT_MIC_PORT;
    o->spk_port = SELKIES_DEFAULT_SPK_PORT;
    if (apply_env_defaults(o) != 0) return -1;
    enum {
        O_HOST = 1, O_PORT, O_FPS, O_W, O_H, O_HIDPI, O_SECOND, O_NOVD, O_NOVIDEO, O_STRICT, O_NOAUDIO, O_SHM,
        O_MIC, O_SPK, O_MICPORT, O_SPKPORT, O_LOG, O_PROBE, O_CHECK, O_VERSION, O_SELF, O_HELP
    };
    static const struct option lo[] = {
        {"host", required_argument, 0, O_HOST},       {"port", required_argument, 0, O_PORT},
        {"fps", required_argument, 0, O_FPS},         {"width", required_argument, 0, O_W},
        {"height", required_argument, 0, O_H},        {"hidpi", no_argument, 0, O_HIDPI},
        {"second-display", no_argument, 0, O_SECOND}, {"no-virtual-display", no_argument, 0, O_NOVD},
        {"no-video", no_argument, 0, O_NOVIDEO},      {"strict-video", no_argument, 0, O_STRICT},
        {"no-audio", no_argument, 0, O_NOAUDIO},      {"shm", required_argument, 0, O_SHM},
        {"mic-sock", required_argument, 0, O_MIC},    {"spk-sock", required_argument, 0, O_SPK},
        {"mic-port", required_argument, 0, O_MICPORT},{"spk-port", required_argument, 0, O_SPKPORT},
        {"log-file", required_argument, 0, O_LOG},    {"probe", no_argument, 0, O_PROBE},
        {"check", no_argument, 0, O_CHECK},           {"version", no_argument, 0, O_VERSION},
        {"self-test", no_argument, 0, O_SELF},        {"help", no_argument, 0, O_HELP},
        {0, 0, 0, 0},
    };
    int c;
    uint32_t v;
    while ((c = getopt_long(argc, argv, "", lo, NULL)) != -1) {
        switch (c) {
            case O_HOST: o->host = optarg; break;
            case O_PORT:
                if (parse_u32(optarg, 1, 65535, &v)) return -1;
                o->port = (uint16_t)v;
                break;
            case O_FPS:
                if (parse_u32(optarg, 1, 120, &o->fps)) return -1;
                break;
            case O_W:
                if (parse_u32(optarg, 320, 8192, &o->width)) return -1;
                break;
            case O_H:
                if (parse_u32(optarg, 200, 8192, &o->height)) return -1;
                break;
            case O_HIDPI: o->hidpi = 1; break;
            case O_SECOND: o->second_display = 1; break;
            case O_NOVD: o->no_virtual_display = 1; break;
            case O_NOVIDEO: o->no_video = 1; break;
            case O_STRICT: o->strict_video = 1; break;
            case O_NOAUDIO: o->no_audio = 1; break;
            case O_SHM: o->shm_path = optarg; break;
            case O_MIC: o->mic_sock = optarg; break;
            case O_SPK: o->spk_sock = optarg; break;
            case O_MICPORT:
                if (parse_u32(optarg, 1, 65535, &v)) return -1;
                o->mic_port = (uint16_t)v;
                o->mic_sock = NULL;
                break;
            case O_SPKPORT:
                if (parse_u32(optarg, 1, 65535, &v)) return -1;
                o->spk_port = (uint16_t)v;
                o->spk_sock = NULL;
                o->spk_port_set = 1;
                break;
            case O_LOG: o->log_file = optarg; break;
            case O_PROBE: o->probe = 1; break;
            case O_CHECK: o->check = 1; break;
            case O_VERSION: o->show_version = 1; break;
            case O_SELF: o->self_test = 1; break;
            case O_HELP: usage(stdout); exit(0);
            default: return -1;
        }
    }
    if (optind != argc) return -1;
    uint32_t scale = o->hidpi ? 2u : 1u;
    if (o->width * scale > SQFF_MAX_FRAME_DIMENSION || o->height * scale > SQFF_MAX_FRAME_DIMENSION) {
        fprintf(stderr, "selkies-mac-agent: HiDPI backing dimensions must not exceed %u pixels\n",
                SQFF_MAX_FRAME_DIMENSION);
        return -1;
    }
    return 0;
}

static int64_t mono_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

// ===========================================================================
// Virtual-microphone forwarder (AudioInPcm48k -> SelkiesAudio.driver socket)
// ===========================================================================

typedef struct mic_fwd {
    const char *path;
    uint16_t port;
    int fd;
    int64_t next_try_ms;
} mic_fwd_t;

static void mic_fwd_init(mic_fwd_t *m, const char *path, uint16_t port) {
    memset(m, 0, sizeof *m);
    m->path = path;
    m->port = port;
    m->fd = -1;
}

static void mic_fwd_close(mic_fwd_t *m) {
    if (m->fd >= 0) close(m->fd);
    m->fd = -1;
}

static int unix_connect(const char *path) {
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    snprintf(sa.sun_path, sizeof sa.sun_path, "%s", path);
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
    if (connect(fd, (struct sockaddr *)&sa, sizeof sa) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int audio_connect(const char *path, uint16_t port) {
    return path ? unix_connect(path) : sqff_tcp_connect("127.0.0.1", port, 200);
}

// Forward whole s16le stereo frames; never blocks for more than a few ms.
static int mic_fwd_write(mic_fwd_t *m, const uint8_t *pcm, size_t len) {
    len &= ~(size_t)3;  // whole frames only
    if (len == 0) return 0;
    if (m->fd < 0) {
        int64_t now = mono_ms();
        if (now < m->next_try_ms) return -1;
        m->next_try_ms = now + 1000;
        m->fd = audio_connect(m->path, m->port);
        if (m->fd < 0) return -1;
        sqff_set_nonblocking(m->fd, 1);
    }
    ssize_t n = write(m->fd, pcm, len);
    if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) return 0;  // driver ring full: drop chunk
    if (n < 0) {
        mic_fwd_close(m);
        return -1;
    }
    if ((size_t)n < len && sqff_write_all(m->fd, pcm + n, len - (size_t)n, 20) != 0) {
        mic_fwd_close(m);  // keep frame alignment: reconnect rather than tear a frame
        return -1;
    }
    return (int)len;
}

// ===========================================================================
// Sidecar link
// ===========================================================================

typedef struct agent_link {
    pthread_mutex_t lock;
    int fd;
    atomic_uint heartbeat_seq;
    _Atomic uint64_t audio_dropped;
    _Atomic uint64_t video_dropped;
    int64_t last_audio_drop_log;
    int64_t last_video_drop_log;
} agent_link_t;

static agent_link_t g_link = {.lock = PTHREAD_MUTEX_INITIALIZER, .fd = -1};

static void log_audio_drop(agent_link_t *l, const char *reason) {
    int64_t now = mono_ms();
    if (now - l->last_audio_drop_log >= 1000) {
        selkies_log("selkies: dropped audio chunk (%s), total %llu\n", reason,
                    (unsigned long long)atomic_load(&l->audio_dropped));
        l->last_audio_drop_log = now;
    }
}

static int link_sink(void *ctx, sqff_hdr_t *hdr, const void *payload) {
    agent_link_t *l = (agent_link_t *)ctx;
    pthread_mutex_lock(&l->lock);
    int rc = -1;
    BOOL video = hdr->msg_type == SQFF_MSG_FRAME_RAW_BGRA || hdr->msg_type == SQFF_MSG_FRAME_LZ4_TILES;
    if (video && !sqff_frame_payload_valid(hdr)) {
        uint64_t drops = atomic_fetch_add(&l->video_dropped, 1) + 1;
        int64_t now = mono_ms();
        if (now - l->last_video_drop_log >= 1000) {
            selkies_log("selkies: dropped oversized video frame %ux%u payload %u (total %llu)\n", hdr->width,
                        hdr->height, hdr->payload_len, (unsigned long long)drops);
            l->last_video_drop_log = now;
        }
        errno = ERANGE;
        pthread_mutex_unlock(&l->lock);
        return -1;
    }
    if (l->fd >= 0) {
        if (hdr->msg_type == SQFF_MSG_AUDIO_OUT_PCM48K) {
            if (hdr->payload_len > SQFF_MAX_AUDIO_PAYLOAD) {
                atomic_fetch_add(&l->audio_dropped, 1);
                log_audio_drop(l, "payload exceeds 1 MiB");
                rc = 0;
            } else {
                int sent = sqff_send_audio_msg_timeout(l->fd, hdr, payload, SELKIES_AUDIO_SEND_TIMEOUT_MS);
                if (sent == 1) {
                    atomic_fetch_add(&l->audio_dropped, 1);
                    log_audio_drop(l, "pre-header backpressure");
                    rc = 0;
                } else {
                    rc = sent;
                }
            }
        } else {
            rc = sqff_send_msg(l->fd, hdr, payload);
        }
        if (rc != 0) shutdown(l->fd, SHUT_RDWR);  // hard error or partial-frame timeout
    }
    pthread_mutex_unlock(&l->lock);
    return rc;
}

static int speaker_flush(uint8_t *buf, size_t *have, uint32_t *seq, sqff_sink_t sink) {
    while (*have >= SELKIES_AUDIO_CHUNK_BYTES) {
        sqff_hdr_t h = sqff_hdr_make(SQFF_MSG_AUDIO_OUT_PCM48K, 0, (*seq)++);
        h.payload_len = SELKIES_AUDIO_CHUNK_BYTES;
        if (sink.fn(sink.ctx, &h, buf) != 0) return -1;
        *have -= SELKIES_AUDIO_CHUNK_BYTES;
        memmove(buf, buf + SELKIES_AUDIO_CHUNK_BYTES, *have);
    }
    return 0;
}

static BOOL is_screen_recording_error(NSError *error) {
    return [error.domain isEqualToString:SCStreamErrorDomain] && error.code == -3801;
}

static void log_screen_recording_onboarding(void) {
    selkies_log("selkies: Screen Recording permission is required for video.\n"
                "  Open System Settings -> Privacy & Security -> Screen Recording,\n"
                "  enable selkies-mac-agent, then restart the agent.\n"
                "  Audio + clipboard mode is available now; --strict-video disables this fallback.\n");
}

@interface SelkiesAgent : NSObject
@property(nonatomic) agent_opts_t opts;
@property(nonatomic, strong) SelkiesVirtualDisplayManager *displays;
@property(nonatomic, strong) NSMutableArray<SelkiesCapture *> *captures;
@property(nonatomic, strong) SelkiesClipboard *clipboard;
@end

@implementation SelkiesAgent {
    dispatch_source_t _heartbeat;
    sqsh_t _shm;
    BOOL _shmOpen;
    BOOL _speakerStarted;
    mic_fwd_t _mic;
}

- (sqff_sink_t)sink {
    sqff_sink_t s = {link_sink, &g_link};
    return s;
}

- (void)startSpeakerBridge {
    if (_speakerStarted || self.opts.no_audio) return;
    _speakerStarted = YES;
    [NSThread detachNewThreadSelector:@selector(speakerLoop) toTarget:self withObject:nil];
}

- (void)handleScreenRecordingError:(NSError *)error {
    (void)error;
    log_screen_recording_onboarding();
    if (self.opts.strict_video || self.opts.no_video) return;
    agent_opts_t updated = self.opts;
    updated.no_video = 1;
    self.opts = updated;
    for (SelkiesCapture *capture in self.captures) [capture stop];
    [self.captures removeAllObjects];
    [self.displays destroyAll];
    self.displays = nil;
    if (_shmOpen) sqsh_close(&_shm);
    _shmOpen = NO;
    selkies_log("selkies: continuing in --no-video mode (audio + clipboard)\n");
    [self startSpeakerBridge];
}

- (BOOL)start {
    agent_opts_t o = self.opts;
    if (!o.no_video && !CGPreflightScreenCaptureAccess()) {
        log_screen_recording_onboarding();
        if (!o.strict_video) {
            CGRequestScreenCaptureAccess();
            o.no_video = 1;
            self.opts = o;
            selkies_log("selkies: starting in --no-video mode (audio + clipboard)\n");
        }
    }
    self.captures = [NSMutableArray array];
    mic_fwd_init(&_mic, o.mic_sock, o.mic_port);

    if (!o.no_video) {
        self.displays = [[SelkiesVirtualDisplayManager alloc] initWithQueue:dispatch_get_main_queue()];
        int consoles = o.second_display ? 2 : 1;
        CGDirectDisplayID ids[2] = {0, 0};
        CGSize px[2];
        for (int i = 0; i < consoles; i++) {
            if (o.no_virtual_display) {
                ids[i] = i == 0 ? CGMainDisplayID() : kCGNullDirectDisplay;
                CGDisplayModeRef mode = CGDisplayCopyDisplayMode(ids[i]);
                px[i] = mode ? CGSizeMake(CGDisplayModeGetPixelWidth(mode), CGDisplayModeGetPixelHeight(mode)) : CGSizeZero;
                if (mode) CGDisplayModeRelease(mode);
                if (i > 0) break;
                continue;
            }
            SelkiesDisplayConfig cfg = {o.width, o.height, o.fps, o.hidpi ? YES : NO};
            NSString *err = nil;
            if (![self.displays createConsole:(uint8_t)i config:cfg error:&err]) {
                selkies_log("selkies: console %d virtual display failed: %s\n", i, err.UTF8String);
                if (i == 0) return NO;
                consoles = 1;
                break;
            }
            ids[i] = [self.displays displayIDForConsole:(uint8_t)i];
            px[i] = [self.displays pixelSizeForConsole:(uint8_t)i];
        }
        if (o.no_virtual_display) consoles = 1;

        if (o.shm_path) {
            uint32_t s = o.hidpi ? 2 : 1;
            uint32_t mw = MAX((uint32_t)px[0].width, MAX(o.width, 3840u) * s);
            uint32_t mh = MAX((uint32_t)px[0].height, MAX(o.height, 2160u) * s);
            _shmOpen = sqsh_open(&_shm, o.shm_path, mw, mh, 0) == 0;
            if (!_shmOpen) selkies_log("selkies: cannot open SQSH region %s, using TCP video\n", o.shm_path);
        }

        for (int i = 0; i < consoles; i++) {
            BOOL audio = (i == 0) && !o.no_audio && !o.spk_sock && !o.spk_port_set;
            SelkiesCapture *cap = [[SelkiesCapture alloc] initWithConsole:(uint8_t)i
                                                                     sink:[self sink]
                                                                      fps:o.fps
                                                             captureAudio:audio
                                                                      shm:(i == 0 && _shmOpen) ? &_shm : NULL];
            __weak SelkiesAgent *weakAgent = self;
            cap.permissionHandler = ^(NSError *error) {
              [weakAgent handleScreenRecordingError:error];
            };
            [self.captures addObject:cap];
            [cap startWithDisplayID:ids[i]
                         pixelWidth:(uint32_t)px[i].width
                        pixelHeight:(uint32_t)px[i].height
                         completion:^(NSError *error) {
                           if (!error) return;
                           selkies_log("selkies: capture %d failed: %s\n", i, error.description.UTF8String);
                           if (is_screen_recording_error(error)) {
                               dispatch_async(dispatch_get_main_queue(), ^{
                                 [weakAgent handleScreenRecordingError:error];
                               });
                           }
                         }];
        }
    }

    self.clipboard = [[SelkiesClipboard alloc] initWithPasteboard:[NSPasteboard generalPasteboard] sink:[self sink]];
    [self.clipboard startPollingEveryMs:250];

    [NSThread detachNewThreadSelector:@selector(linkLoop) toTarget:self withObject:nil];
    if (!o.no_audio && (o.no_video || o.spk_sock || o.spk_port_set)) [self startSpeakerBridge];

    dispatch_source_t hb = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0,
                                                  dispatch_get_global_queue(QOS_CLASS_UTILITY, 0));
    dispatch_source_set_timer(hb, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC), NSEC_PER_SEC, NSEC_PER_SEC / 10);
    dispatch_source_set_event_handler(hb, ^{
      sqff_hdr_t h = sqff_hdr_make(SQFF_MSG_HEARTBEAT, 0, atomic_fetch_add(&g_link.heartbeat_seq, 1));
      link_sink(&g_link, &h, NULL);
    });
    dispatch_resume(hb);
    _heartbeat = hb;
    return YES;
}

- (void)handleResize:(uint8_t)console width:(uint32_t)w height:(uint32_t)h {
    if (console >= self.captures.count || w < 320 || h < 200 || w > 8192 || h > 8192) return;
    if (self.opts.no_virtual_display) {
        [self.captures[console] requestKeyframe];
        return;
    }
    CGDirectDisplayID previousID = [self.displays displayIDForConsole:console];
    if (![self.displays resizeConsole:console width:w height:h]) {
        selkies_log("selkies: resize console %u to %ux%u failed\n", console, w, h);
        return;
    }
    CGDirectDisplayID currentID = [self.displays displayIDForConsole:console];
    CGSize px = [self.displays pixelSizeForConsole:console];
    if (currentID != previousID) {
        [self.captures[console] startWithDisplayID:currentID
                                       pixelWidth:(uint32_t)px.width
                                      pixelHeight:(uint32_t)px.height
                                       completion:^(NSError *error) {
                                         if (error)
                                             selkies_log("selkies: display filter refresh failed: %s\n",
                                                         error.description.UTF8String);
                                       }];
    } else {
        [self.captures[console] updatePixelWidth:(uint32_t)px.width pixelHeight:(uint32_t)px.height];
    }
}

- (void)linkLoop {
    agent_opts_t o = self.opts;
    sqff_buf_t payload = {0};
    for (;;) {
        int fd = sqff_tcp_connect(o.host, o.port, 3000);
        if (fd < 0) {
            sleep(1);
            continue;
        }
        selkies_log("selkies: connected to sidecar\n");
        sqff_set_nonblocking(fd, 1);
        pthread_mutex_lock(&g_link.lock);
        g_link.fd = fd;
        pthread_mutex_unlock(&g_link.lock);
        dispatch_async(dispatch_get_main_queue(), ^{
          for (SelkiesCapture *c in self.captures) [c requestKeyframe];
        });
        for (;;) {
            sqff_hdr_t h;
            int rc = sqff_recv_msg(fd, &h, &payload, SELKIES_MAX_PAYLOAD, -1);
            if (rc != 1) break;
            switch (h.msg_type) {
                case SQFF_MSG_RESIZE_CMD: {
                    uint8_t c = h.console_idx;
                    uint32_t w = h.width, ht = h.height;
                    dispatch_async(dispatch_get_main_queue(), ^{
                      [self handleResize:c width:w height:ht];
                    });
                    break;
                }
                case SQFF_MSG_CLIPBOARD_TEXT:
                case SQFF_MSG_CLIPBOARD_PNG: {
                    NSData *d = [NSData dataWithBytes:payload.data length:payload.len];
                    BOOL png = h.msg_type == SQFF_MSG_CLIPBOARD_PNG;
                    SelkiesClipboard *clipboard = self.clipboard;
                    if (clipboard) {
                        dispatch_async(clipboard.dispatchQueue, ^{
                          if (png)
                              [clipboard applyRemotePNG:d.bytes length:d.length];
                          else
                              [clipboard applyRemoteText:d.bytes length:d.length];
                        });
                    }
                    break;
                }
                case SQFF_MSG_AUDIO_IN_PCM48K:
                    if (h.payload_len > SQFF_MAX_AUDIO_PAYLOAD) {
                        selkies_log("selkies: dropped inbound audio payload above 1 MiB\n");
                        break;
                    }
                    if (!self.opts.no_audio) mic_fwd_write(&_mic, payload.data, payload.len);
                    break;
                case SQFF_MSG_HEARTBEAT: break;
                default: break;  // ignore unknown/unsupported types for forward compatibility
            }
        }
        pthread_mutex_lock(&g_link.lock);
        g_link.fd = -1;
        pthread_mutex_unlock(&g_link.lock);
        close(fd);
        selkies_log("selkies: sidecar link lost, reconnecting\n");
        sleep(1);
    }
}

// Forward SelkiesAudio.driver "Virtual Speaker" PCM as exact 5 ms messages.
- (void)speakerLoop {
    uint8_t buf[SELKIES_AUDIO_CHUNK_BYTES + 16384];
    size_t have = 0;
    uint32_t seq = 0;
    for (;;) {
        int fd = audio_connect(self.opts.spk_sock, self.opts.spk_port);
        if (fd < 0) {
            sleep(1);
            continue;
        }
        have = 0;
        uint8_t prime[SELKIES_AUDIO_CHUNK_BYTES] = {0};
        sqff_hdr_t first = sqff_hdr_make(SQFF_MSG_AUDIO_OUT_PCM48K, 0, seq++);
        first.payload_len = SELKIES_AUDIO_CHUNK_BYTES;
        if (link_sink(&g_link, &first, prime) != 0) {
            close(fd);
            sleep(1);
            continue;
        }
        for (;;) {
            ssize_t n = read(fd, buf + have, sizeof buf - have);
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) break;
            have += (size_t)n;
            if (speaker_flush(buf, &have, &seq, [self sink]) != 0) break;
        }
        close(fd);
        sleep(1);
    }
}

@end

// ===========================================================================
// Probe
// ===========================================================================

static int run_probe(int verbose_header) {
    @autoreleasepool {
        NSMutableString *r = [NSMutableString string];
        if (verbose_header) {
            NSOperatingSystemVersion v = [[NSProcessInfo processInfo] operatingSystemVersion];
            const char *arch =
#if defined(__arm64__) || defined(__aarch64__)
                "arm64";
#elif defined(__x86_64__)
                "x86_64";
#else
                "unknown";
#endif
            printf("selkies-mac-agent %s probe: macOS %ld.%ld.%ld, arch %s%s\n", SELKIES_AGENT_VERSION,
                   (long)v.majorVersion, (long)v.minorVersion, (long)v.patchVersion, arch,
                   [[NSProcessInfo processInfo] isiOSAppOnMac] ? " (iOS-on-Mac)" : "");
        }
        [r appendString:@"CGVirtualDisplay:\n"];
        BOOL d = [SelkiesVirtualDisplayManager probe:r];
        [r appendString:@"ScreenCaptureKit / CoreAudio:\n"];
        BOOL c = [SelkiesCapture probe:r];
        [r appendString:@"NSPasteboard:\n"];
        BOOL p = [SelkiesClipboard probe:r];
        printf("%s", r.UTF8String);
        printf("probe: %s\n", d && c && p ? "PASS" : "FAIL");
        return d && c && p ? 0 : 1;
    }
}

static int run_check(const agent_opts_t *o) {
    @autoreleasepool {
        NSOperatingSystemVersion version = [[NSProcessInfo processInfo] operatingSystemVersion];
        printf("selkies-mac-agent %s check\nmacOS: %ld.%ld.%ld\n", SELKIES_AGENT_VERSION,
               (long)version.majorVersion, (long)version.minorVersion, (long)version.patchVersion);
        FILE *sip = popen("/usr/bin/csrutil status 2>&1", "r");
        char line[256] = "unavailable";
        if (sip) {
            if (!fgets(line, sizeof line, sip)) snprintf(line, sizeof line, "unavailable");
            pclose(sip);
        }
        line[strcspn(line, "\r\n")] = 0;
        printf("SIP: %s\n", line);

        const char *bundle = "/Library/Audio/Plug-Ins/HAL/SelkiesAudio.driver";
        struct stat st;
        BOOL present = stat(bundle, &st) == 0 && S_ISDIR(st.st_mode);
        printf("SelkiesAudio.driver: %s (%s)\n", present ? "present" : "not installed", bundle);

        BOOL granted = NO;
        if (o->no_video) {
            printf("Screen Recording TCC: SKIPPED (--no-video)\n");
        } else {
            granted = CGPreflightScreenCaptureAccess();
            printf("Screen Recording TCC: %s\n", granted ? "granted" : "not granted (audio-only fallback available)");
            if (!granted)
                printf("  Enable in System Settings -> Privacy & Security -> Screen Recording, then restart.\n");
        }

        NSMutableString *report = [NSMutableString string];
        [report appendString:@"CGVirtualDisplay:\n"];
        BOOL displays = [SelkiesVirtualDisplayManager probe:report];
        [report appendString:@"ScreenCaptureKit / CoreAudio:\n"];
        BOOL capture = [SelkiesCapture probe:report];
        [report appendString:@"NSPasteboard:\n"];
        BOOL pasteboard = [SelkiesClipboard probe:report];
        printf("%s", report.UTF8String);
        BOOL ok = o->no_video || (displays && capture && pasteboard);
        if (o->strict_video && !o->no_video && !granted) ok = NO;

        if (o->host) {
            int fd = sqff_tcp_connect(o->host, o->port, 500);
            printf("Sidecar TCP %s:%u: %s (no data sent)\n", o->host, o->port, fd >= 0 ? "reachable" : "unreachable");
            if (fd >= 0)
                close(fd);
            else
                ok = NO;
        } else {
            printf("Sidecar TCP: SKIPPED (--host not set)\n");
        }
        printf("Audio streams: not contacted by --check\n");
        printf("check: %s\n", ok ? "PASS" : "FAIL");
        return ok ? 0 : 1;
    }
}

// ===========================================================================
// Self-test
// ===========================================================================

static int g_pass, g_fail;

#define CHECK(cond, ...)                                     \
    do {                                                     \
        if (cond) {                                          \
            g_pass++;                                        \
        } else {                                             \
            g_fail++;                                        \
            fprintf(stderr, "  FAIL %s:%d: ", __FILE__, __LINE__); \
            fprintf(stderr, __VA_ARGS__);                    \
            fprintf(stderr, "\n");                           \
        }                                                    \
    } while (0)

static uint64_t g_rng = 0x9E3779B97F4A7C15ULL;
static uint32_t rnd(void) {
    g_rng ^= g_rng << 13;
    g_rng ^= g_rng >> 7;
    g_rng ^= g_rng << 17;
    return (uint32_t)(g_rng >> 16);
}

// Walk an LZ4 block and enforce the encoder-side spec rules:
// last match starts >= 12 bytes before end, every match ends >= 5 bytes before end.
static int lz4_validate_rules(const uint8_t *c, size_t clen, size_t n) {
    size_t ip = 0, op = 0;
    for (;;) {
        if (ip >= clen) return -1;
        unsigned t = c[ip++];
        size_t lit = t >> 4;
        if (lit == 15) {
            unsigned b;
            do {
                if (ip >= clen) return -1;
                b = c[ip++];
                lit += b;
            } while (b == 255);
        }
        ip += lit;
        op += lit;
        if (ip == clen) break;
        if (ip + 2 > clen) return -1;
        ip += 2;
        size_t ml = t & 15;
        if (ml == 15) {
            unsigned b;
            do {
                if (ip >= clen) return -1;
                b = c[ip++];
                ml += b;
            } while (b == 255);
        }
        ml += 4;
        if (n < 13) return -1;              // tiny inputs must be literal-only
        if (op + 12 > n) return -1;         // MFLIMIT
        if (op + ml + 5 > n) return -1;     // LASTLITERALS
        op += ml;
    }
    return op == n ? 0 : -1;
}

static void lz4_roundtrip(const char *name, const uint8_t *src, size_t n, size_t max_ratio_pct) {
    size_t bound = sqff_lz4_compress_bound(n);
    uint8_t *c = malloc(bound + 1), *d = malloc(n + 1);
    int clen = sqff_lz4_compress(src, n, c, bound);
    CHECK(clen > 0 && (size_t)clen <= bound, "lz4 %s: compress failed (%d)", name, clen);
    if (clen > 0) {
        int dlen = sqff_lz4_decompress(c, (size_t)clen, d, n);
        CHECK(dlen == (int)n && (n == 0 || memcmp(src, d, n) == 0), "lz4 %s: round-trip mismatch", name);
        CHECK(lz4_validate_rules(c, (size_t)clen, n) == 0, "lz4 %s: block violates MFLIMIT/LASTLITERALS", name);
        if (max_ratio_pct)
            CHECK((size_t)clen * 100 <= n * max_ratio_pct, "lz4 %s: ratio %d/%zu worse than %zu%%", name, clen, n,
                  max_ratio_pct);
        // Too-small output buffer must be rejected, never overflowed.
        if (n > 0) CHECK(sqff_lz4_decompress(c, (size_t)clen, d, n - 1) == -1, "lz4 %s: undersized dst accepted", name);
        CHECK(sqff_lz4_compress(src, n, c, (size_t)clen - 1) == -1, "lz4 %s: undersized compress dst accepted", name);
    }
    free(c);
    free(d);
}

static void fill_ui_tile(uint8_t *p, uint32_t w, uint32_t h, uint32_t stride, uint32_t salt) {
    for (uint32_t y = 0; y < h; y++)
        for (uint32_t x = 0; x < w; x++) {
            uint8_t *px = p + (size_t)y * stride + (size_t)x * 4;
            int text = ((y / 9) % 3 == 1) && ((x * 7 + y * 3 + salt) % 11 < 4);
            px[0] = text ? 0x20 : (uint8_t)(0xF0 - y / 8);
            px[1] = text ? 0x20 : (uint8_t)(0xF0 - y / 8);
            px[2] = text ? 0x28 : 0xF4;
            px[3] = 0xFF;
        }
}

static void test_lz4(void) {
    printf("[1] LZ4 raw block codec\n");
    uint8_t one = 'x';
    lz4_roundtrip("empty", &one, 0, 0);
    lz4_roundtrip("1-byte", &one, 1, 0);
    const uint8_t twelve[13] = {'a', 'b', 'c', 'a', 'b', 'c', 'a', 'b', 'c', 'a', 'b', 'c', 'a'};
    lz4_roundtrip("12-byte", twelve, 12, 0);
    lz4_roundtrip("13-byte", twelve, 13, 0);

    size_t n = 1u << 20;
    uint8_t *buf = calloc(n, 1);
    lz4_roundtrip("zeros-1MiB", buf, n, 1);
    lz4_roundtrip("zeros-65540", buf, 65540, 1);  // match length extension > 255*255
    for (size_t i = 0; i < n; i++) buf[i] = "Selkies!"[i % 7];
    lz4_roundtrip("repeat-pattern", buf, n, 2);
    for (size_t i = 0; i < 300; i++) buf[i] = (uint8_t)rnd();
    lz4_roundtrip("random-300 (literal ext)", buf, 300, 0);
    fill_ui_tile(buf, 64, 64, 256, 3);
    lz4_roundtrip("ui-bgra-tile", buf, 64 * 64 * 4, 40);
    for (size_t i = 0; i < 200000; i++) buf[i] = (uint8_t)rnd();
    lz4_roundtrip("random-200k (incompressible)", buf, 200000, 101);
    // Offsets near the 64 KiB window limit.
    // Random 4000-byte block, zero gap, then the same block exactly 65535 bytes later.
    memset(buf, 0, 80000);
    for (size_t i = 0; i < 4000; i++) buf[i] = (uint8_t)rnd();
    memcpy(buf + 65535, buf, 4000);
    lz4_roundtrip("max-offset-65535", buf, 72000, 10);

    // Spec interop vector: literal 'a', match(offset 1, len 19), 5 trailing literals => 25 x 'a'.
    const uint8_t vec[] = {0x1F, 'a', 0x01, 0x00, 0x00, 0x50, 'a', 'a', 'a', 'a', 'a'};
    uint8_t out[64];
    int r = sqff_lz4_decompress(vec, sizeof vec, out, sizeof out);
    int all_a = r == 25;
    for (int i = 0; all_a && i < 25; i++) all_a = out[i] == 'a';
    CHECK(all_a, "lz4 spec vector decoded to %d bytes", r);

    // Corrupt streams must be rejected.
    const uint8_t off0[] = {0x14, 'a', 0x00, 0x00, 0x50, 'b', 'b', 'b', 'b', 'b'};
    CHECK(sqff_lz4_decompress(off0, sizeof off0, out, sizeof out) == -1, "lz4 offset 0 accepted");
    const uint8_t offfar[] = {0x14, 'a', 0x09, 0x00, 0x50, 'b', 'b', 'b', 'b', 'b'};
    CHECK(sqff_lz4_decompress(offfar, sizeof offfar, out, sizeof out) == -1, "lz4 offset beyond output accepted");
    const uint8_t trunc_lit[] = {0x50, 'a', 'b'};
    CHECK(sqff_lz4_decompress(trunc_lit, sizeof trunc_lit, out, sizeof out) == -1, "lz4 truncated literals accepted");
    const uint8_t trunc_off[] = {0x14, 'a', 0x01};
    CHECK(sqff_lz4_decompress(trunc_off, sizeof trunc_off, out, sizeof out) == -1, "lz4 truncated offset accepted");
    const uint8_t lit_ext_eof[] = {0xF0, 0xFF, 0xFF};
    CHECK(sqff_lz4_decompress(lit_ext_eof, sizeof lit_ext_eof, out, sizeof out) == -1, "lz4 unterminated length accepted");
    const uint8_t big_match[] = {0x1F, 'a', 0x01, 0x00, 0xFF, 0xFF, 0x10, 0x50, 'a', 'a', 'a', 'a', 'a'};
    CHECK(sqff_lz4_decompress(big_match, sizeof big_match, out, sizeof out) == -1, "lz4 match overflow accepted");
    CHECK(sqff_lz4_decompress(vec, 0, out, sizeof out) == -1, "lz4 empty input accepted");

    // Fuzz: random mutations of a valid block never escape the dst buffer.
    fill_ui_tile(buf, 64, 64, 256, 5);
    size_t tl = 64 * 64 * 4;
    uint8_t *c = malloc(sqff_lz4_compress_bound(tl)), *m = malloc(sqff_lz4_compress_bound(tl));
    uint8_t *dst = malloc(tl + 64);
    int clen = sqff_lz4_compress(buf, tl, c, sqff_lz4_compress_bound(tl));
    int bad = 0;
    for (int it = 0; it < 20000; it++) {
        memcpy(m, c, (size_t)clen);
        int flips = 1 + (int)(rnd() % 4);
        for (int f = 0; f < flips; f++) m[rnd() % (uint32_t)clen] = (uint8_t)rnd();
        size_t mlen = (size_t)clen - (rnd() % 3 == 0 ? rnd() % (uint32_t)clen : 0);
        memset(dst + tl, 0xA5, 64);
        int rr = sqff_lz4_decompress(m, mlen, dst, tl);
        for (int g = 0; g < 64; g++)
            if (dst[tl + g] != 0xA5) bad++;
        if (rr > (int)tl) bad++;
    }
    for (int it = 0; it < 20000; it++) {
        size_t gl = 1 + rnd() % 64;
        for (size_t i = 0; i < gl; i++) m[i] = (uint8_t)rnd();
        memset(dst + 256, 0xA5, 64);
        int rr = sqff_lz4_decompress(m, gl, dst, 256);
        for (int g = 0; g < 64; g++)
            if (dst[256 + g] != 0xA5) bad++;
        if (rr > 256) bad++;
    }
    CHECK(bad == 0, "lz4 fuzz: %d out-of-bounds events", bad);
    free(c);
    free(m);
    free(dst);
    free(buf);
}

static void test_header(void) {
    printf("[2] SQFF v1 32-byte header layout\n");
    sqff_hdr_t h = sqff_hdr_make(SQFF_MSG_FRAME_LZ4_TILES, 1, 0x01020304);
    h.flags = SQFF_FLAG_KEYFRAME;
    h.width = 1920;
    h.height = 1080;
    h.stride = 7680;
    h.payload_len = 0xA1B2C3D4;
    h.rect_count = 510;
    uint8_t b[SQFF_HDR_LEN];
    sqff_hdr_pack(&h, b);
    static const uint8_t expect[32] = {'S',  'Q',  'F',  'F',  1,    2,    1,    1,    0x80, 0x07, 0x00,
                                       0x00, 0x38, 0x04, 0x00, 0x00, 0x00, 0x1E, 0x00, 0x00, 0x04, 0x03,
                                       0x02, 0x01, 0xD4, 0xC3, 0xB2, 0xA1, 0xFE, 0x01, 0x00, 0x00};
    CHECK(memcmp(b, expect, 32) == 0, "header bytes differ from contract");
    sqff_hdr_t u;
    CHECK(sqff_hdr_unpack(b, &u) == 0 && memcmp(&u, &h, sizeof u) == 0, "header round-trip mismatch");
    b[0] = 'X';
    CHECK(sqff_hdr_unpack(b, &u) == -1, "bad magic accepted");
    b[0] = 'S';
    b[4] = 2;
    CHECK(sqff_hdr_unpack(b, &u) == -2, "bad version accepted");
    CHECK(SQFF_MSG_FRAME_RAW_BGRA == 1 && SQFF_MSG_FRAME_LZ4_TILES == 2 && SQFF_MSG_CLIPBOARD_TEXT == 3 &&
              SQFF_MSG_CLIPBOARD_PNG == 4 && SQFF_MSG_AUDIO_OUT_PCM48K == 5 && SQFF_MSG_AUDIO_IN_PCM48K == 6 &&
              SQFF_MSG_RESIZE_CMD == 7 && SQFF_MSG_HEARTBEAT == 8,
          "msg_type numbering");
}

static void test_protocol_caps(void) {
    printf("[3] Protocol payload caps and outbound frame guards\n");
    CHECK(SELKIES_CLIP_MAX_PNG == 16u * 1024u * 1024u, "clipboard PNG cap must be 16 MiB");
    CHECK(SQFF_MAX_FRAME_DIMENSION == 8192u && SQFF_MAX_FRAME_PAYLOAD == 64u * 1024u * 1024u,
          "video caps must be 8192 px and 64 MiB");
    CHECK(SQFF_MAX_AUDIO_PAYLOAD == 1024u * 1024u, "audio cap must be 1 MiB");
    CHECK(SQFF_SEND_TIMEOUT_MS == 2000, "non-audio send budget must be 2000 ms");
    sqff_hdr_t h = sqff_hdr_make(SQFF_MSG_FRAME_RAW_BGRA, 0, 1);
    h.width = h.height = 4096;
    h.stride = h.width * 4;
    h.payload_len = SQFF_MAX_FRAME_PAYLOAD;
    CHECK(sqff_frame_payload_valid(&h), "64 MiB raw frame at valid dimensions must pass");
    h.width = 8193;
    h.stride = h.width * 4;
    CHECK(!sqff_frame_payload_valid(&h), "8193 px frame dimension accepted");
    h = sqff_hdr_make(SQFF_MSG_FRAME_LZ4_TILES, 0, 2);
    h.width = h.height = 1024;
    h.stride = h.width * 4;
    h.payload_len = SQFF_MAX_FRAME_PAYLOAD + 1u;
    CHECK(!sqff_frame_payload_valid(&h), "video payload above 64 MiB accepted");
    sqff_tile_encoder_t encoder;
    CHECK(sqff_tile_encoder_init(&encoder) == 0, "frame guard encoder init");
    CHECK(sqff_diff_encode_tiles(&encoder, (const uint8_t *)1, NULL, 8193, 1, 8193 * 4, 0, 1, 1, &h) == -1,
          "encoder rejects oversized dimensions before reading pixels");
    CHECK(sqff_diff_encode_tiles(&encoder, (const uint8_t *)1, NULL, 8192, 2049, 8192 * 4, 0, 1, 1, &h) == -1,
          "encoder rejects raw frames above 64 MiB before allocation");
    sqff_tile_encoder_free(&encoder);
}

static void test_tiles(void) {
    printf("[4] 64x64 dirty-tile differencer\n");
    const uint32_t W = 200, H = 130, S = W * 4 + 64;  // padded source stride, partial edge tiles
    uint8_t *a = calloc((size_t)S * H, 1), *b = calloc((size_t)S * H, 1);
    uint8_t *recon = calloc((size_t)W * 4 * H, 1);
    fill_ui_tile(a, W, H, S, 1);
    sqff_tile_encoder_t e;
    CHECK(sqff_tile_encoder_init(&e) == 0, "encoder init");
    sqff_hdr_t h;

    int n = sqff_diff_encode_tiles(&e, a, NULL, W, H, S, 0, 1, 0, &h);
    CHECK(n == 12 && h.msg_type == SQFF_MSG_FRAME_LZ4_TILES && h.rect_count == 12 && (h.flags & SQFF_FLAG_KEYFRAME) &&
              h.stride == W * 4 && h.payload_len == e.payload.len,
          "keyframe: n=%d type=%u rects=%u", n, h.msg_type, h.rect_count);
    CHECK(sqff_apply_frame(recon, W, H, W * 4, &h, e.payload.data) == 0, "apply keyframe");
    int exact = 1;
    for (uint32_t y = 0; y < H; y++) exact &= memcmp(recon + (size_t)y * W * 4, a + (size_t)y * S, W * 4) == 0;
    CHECK(exact, "keyframe reconstruction not bit-exact");

    memcpy(b, a, (size_t)S * H);
    n = sqff_diff_encode_tiles(&e, b, a, W, H, S, 0, 2, 0, &h);
    CHECK(n == 0 && h.rect_count == 0 && h.payload_len == 0, "identical frames produced %d tiles", n);

    // Modify a full aligned 64x64 tile (tile x=1, y=1).
    for (uint32_t y = 64; y < 128; y++)
        for (uint32_t x = 64; x < 128; x++) b[(size_t)y * S + x * 4 + (x + y) % 3] ^= 0x5A;
    n = sqff_diff_encode_tiles(&e, b, a, W, H, S, 0, 3, 0, &h);
    CHECK(n == 1 && h.rect_count == 1 && !(h.flags & SQFF_FLAG_KEYFRAME), "single tile change -> %d tiles", n);
    CHECK(h.payload_len >= 20 && sqff_get_u32le(e.payload.data) == 64 && sqff_get_u32le(e.payload.data + 4) == 64 &&
              sqff_get_u32le(e.payload.data + 8) == 64 && sqff_get_u32le(e.payload.data + 12) == 64 &&
              sqff_get_u32le(e.payload.data + 16) + 20 == h.payload_len,
          "tile header [x,y,w,h,comp_len] wrong");
    CHECK(sqff_apply_frame(recon, W, H, W * 4, &h, e.payload.data) == 0, "apply delta");
    exact = 1;
    for (uint32_t y = 0; y < H; y++) exact &= memcmp(recon + (size_t)y * W * 4, b + (size_t)y * S, W * 4) == 0;
    CHECK(exact, "delta reconstruction not bit-exact");

    // Single pixel in the bottom-right partial tile (8x2 edge tile).
    memcpy(a, b, (size_t)S * H);
    b[(size_t)129 * S + 199 * 4] ^= 0xFF;
    n = sqff_diff_encode_tiles(&e, b, a, W, H, S, 0, 4, 0, &h);
    CHECK(n == 1 && sqff_get_u32le(e.payload.data + 8) == 8 && sqff_get_u32le(e.payload.data + 12) == 2,
          "edge tile change -> %d tiles", n);
    sqff_apply_frame(recon, W, H, W * 4, &h, e.payload.data);
    exact = 1;
    for (uint32_t y = 0; y < H; y++) exact &= memcmp(recon + (size_t)y * W * 4, b + (size_t)y * S, W * 4) == 0;
    CHECK(exact, "edge tile reconstruction not bit-exact");

    // Pure noise => compressed tiles exceed raw => FrameRawBGRA fallback.
    for (size_t i = 0; i < (size_t)S * H; i++) a[i] = (uint8_t)rnd();
    n = sqff_diff_encode_tiles(&e, a, b, W, H, S, 0, 5, 0, &h);
    CHECK(n == 12 && h.msg_type == SQFF_MSG_FRAME_RAW_BGRA && h.payload_len == H * W * 4 && h.rect_count == 0,
          "raw fallback: type=%u len=%u", h.msg_type, h.payload_len);
    CHECK(sqff_apply_frame(recon, W, H, W * 4, &h, e.payload.data) == 0, "apply raw");
    exact = 1;
    for (uint32_t y = 0; y < H; y++) exact &= memcmp(recon + (size_t)y * W * 4, a + (size_t)y * S, W * 4) == 0;
    CHECK(exact, "raw reconstruction not bit-exact");

    // Malformed tile payloads are rejected.
    fill_ui_tile(a, W, H, S, 9);
    sqff_diff_encode_tiles(&e, a, NULL, W, H, S, 0, 6, 1, &h);
    sqff_put_u32le(e.payload.data, 190);  // tile x + w beyond width
    CHECK(sqff_apply_frame(recon, W, H, W * 4, &h, e.payload.data) == -1, "out-of-frame tile accepted");
    sqff_put_u32le(e.payload.data, 0);
    h.payload_len -= 1;
    CHECK(sqff_apply_frame(recon, W, H, W * 4, &h, e.payload.data) == -1, "truncated tile payload accepted");

    sqff_tile_encoder_free(&e);
    free(a);
    free(b);
    free(recon);
}

static void test_sqsh(void) {
    printf("[5] SQSH ivshmem double buffer\n");
    char path[] = "/tmp/selkies-sqsh-selftest-XXXXXX";
    int tfd = mkstemp(path);
    CHECK(tfd >= 0, "mkstemp");
    if (tfd < 0) return;
    close(tfd);
    const uint32_t W = 96, H = 70;
    char missing[] = "/tmp/selkies-sqsh-missing-XXXXXX";
    int missing_fd = mkstemp(missing);
    CHECK(missing_fd >= 0, "create nonexistent-path fixture");
    if (missing_fd >= 0) close(missing_fd);
    unlink(missing);
    errno = 0;
    sqsh_t absent;
    CHECK(sqsh_open(&absent, missing, W, H, 1) == -1 && errno == ENOENT && access(missing, F_OK) != 0,
          "production sqsh_open fails without creating a missing region");
    sqsh_t s;
    CHECK(sqsh_open_create(&s, path, W, H, 1) == 0, "sqsh_open_create self-test fixture");
    // Independent "reader" mapping, like the host side of ivshmem.
    int rfd = open(path, O_RDONLY);
    size_t region = sqsh_region_size_for(W, H);
    uint8_t *r = mmap(NULL, region, PROT_READ, MAP_SHARED, rfd, 0);
    CHECK(r != MAP_FAILED, "reader mmap");
    if (r == MAP_FAILED) {
        sqsh_close(&s);
        unlink(path);
        return;
    }
    uint32_t pg = (uint32_t)sysconf(_SC_PAGESIZE);
    uint32_t slot0 = pg > 4096 ? pg : 4096;
    CHECK(memcmp(r, "SQSH", 4) == 0 && sqff_get_u32le(r + 4) == 1 && sqff_get_u32le(r + 8) == 0 &&
              sqff_get_u32le(r + 12) == 0 && sqff_get_u32le(r + 16) == 1 && sqff_get_u32le(r + 32) == 0 &&
              sqff_get_u32le(r + 36) == slot0 && sqff_get_u32le(r + 40) == slot0 + s.slot_size &&
              sqff_get_u32le(r + 44) == s.slot_size && s.slot_size % 4096 == 0 && s.slot_size >= W * H * 4,
          "SQSH header layout (matches src/fastframe.rs SqshHeader)");
    int zero = 1;
    for (int i = 48; i < 64; i++) zero &= r[i] == 0;
    CHECK(zero, "SQSH initial dirty rect bytes not zero");

    const uint32_t S = W * 4 + 32;
    uint8_t *f1 = malloc((size_t)S * H), *f2 = malloc((size_t)S * H);
    fill_ui_tile(f1, W, H, S, 1);
    fill_ui_tile(f2, W, H, S, 2);
    uint32_t seq, slot, w, h, st;
    int64_t q1 = sqsh_publish(&s, f1, W, H, S, SQFF_FLAG_KEYFRAME);
    const uint8_t *p = sqsh_read_active(r, &seq, &slot, &w, &h, &st);
    int ok = p && q1 == 1 && seq == 1 && slot == 1 && w == W && h == H && st == W * 4 &&
             sqff_get_u32le(r + 48) == 0 && sqff_get_u32le(r + 52) == 0 && sqff_get_u32le(r + 56) == W &&
             sqff_get_u32le(r + 60) == H;
    for (uint32_t y = 0; ok && y < H; y++) ok = memcmp(p + (size_t)y * st, f1 + (size_t)y * S, W * 4) == 0;
    CHECK(ok, "publish #1: slot 0 -> 1, seq 1, dirty rect, bit-exact");
    int64_t q2 = sqsh_publish(&s, f2, W, H, S, 0);
    p = sqsh_read_active(r, &seq, &slot, &w, &h, &st);
    ok = p && q2 == 2 && seq == 2 && slot == 0;
    for (uint32_t y = 0; ok && y < H; y++) ok = memcmp(p + (size_t)y * st, f2 + (size_t)y * S, W * 4) == 0;
    CHECK(ok, "publish #2: slot 1 -> 0, seq 2, bit-exact");
    int64_t q3 = sqsh_publish(&s, f1, W / 2, H / 2, S, 0);
    p = sqsh_read_active(r, &seq, &slot, &w, &h, &st);
    CHECK(q3 == 3 && seq == 3 && slot == 1 && w == W / 2 && st == W * 2, "publish #3 smaller frame");
    CHECK(sqsh_publish(&s, f1, W * 2, H * 2, S * 2, 0) == -1 && sqff_get_u32le(r + 8) == 3,
          "oversized frame must be rejected without touching seq");
    munmap(r, region);
    close(rfd);
    sqsh_close(&s);
    unlink(path);
    free(f1);
    free(f2);
}

// ---- Loopback TCP ----

typedef struct tcp_case {
    sqff_hdr_t hdr;
    uint8_t *payload;
} tcp_case_t;

#define NCASES 9
static tcp_case_t g_cases[NCASES];
static uint16_t g_port;

static void *tcp_client(void *arg) {
    (void)arg;
    int fd = sqff_tcp_connect("localhost", g_port, 3000);
    if (fd < 0) return (void *)(intptr_t)-1;
    int rc = 0;
    for (int i = 0; i < NCASES && rc == 0; i++) rc = sqff_send_msg(fd, &g_cases[i].hdr, g_cases[i].payload);
    // Read the sidecar->guest messages back (ResizeCmd + Heartbeat).
    sqff_buf_t pl = {0};
    sqff_hdr_t h;
    if (rc == 0 && (sqff_recv_msg(fd, &h, &pl, 1024, 3000) != 1 || h.msg_type != SQFF_MSG_RESIZE_CMD ||
                    h.width != 2560 || h.height != 1440 || h.console_idx != 1 || h.payload_len != 0))
        rc = -2;
    if (rc == 0 && (sqff_recv_msg(fd, &h, &pl, 1024, 3000) != 1 || h.msg_type != SQFF_MSG_HEARTBEAT)) rc = -3;
    if (rc == 0 && sqff_recv_msg(fd, &h, &pl, 1024, 3000) != 0) rc = -4;  // clean EOF
    sqff_buf_free(&pl);
    close(fd);
    return (void *)(intptr_t)rc;
}

static NSData *make_png(void) {
    NSBitmapImageRep *rep = [[NSBitmapImageRep alloc] initWithBitmapDataPlanes:NULL
                                                                    pixelsWide:8
                                                                    pixelsHigh:8
                                                                 bitsPerSample:8
                                                               samplesPerPixel:4
                                                                      hasAlpha:YES
                                                                      isPlanar:NO
                                                                colorSpaceName:NSDeviceRGBColorSpace
                                                                   bytesPerRow:32
                                                                  bitsPerPixel:32];
    for (int i = 0; i < 8 * 8 * 4; i++) rep.bitmapData[i] = (uint8_t)(i * 7);
    return [rep representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
}

static void test_tcp(void) {
    printf("[6] Loopback TCP SQFF exchange\n");
    sqff_ignore_sigpipe();
    const uint32_t W = 256, H = 192;
    uint8_t *frame = malloc((size_t)W * 4 * H);
    fill_ui_tile(frame, W, H, W * 4, 4);
    sqff_tile_encoder_t e;
    sqff_tile_encoder_init(&e);
    sqff_hdr_t th;
    sqff_diff_encode_tiles(&e, frame, NULL, W, H, W * 4, 1, 100, 1, &th);

    // Large raw frame so the non-blocking receive path sees partial reads.
    const uint32_t RW = 1280, RH = 720;
    uint8_t *raw = malloc((size_t)RW * 4 * RH);
    for (size_t i = 0; i < (size_t)RW * 4 * RH; i++) raw[i] = (uint8_t)rnd();

    const char *text = "Selkies \xE2\x9C\x93 clipboard \xF0\x9F\x93\x8B";
    NSData *png = make_png();
    int16_t pcm_out[960], pcm_in[960];
    for (int i = 0; i < 960; i++) {
        pcm_out[i] = (int16_t)(sin(i * 0.05) * 20000);
        pcm_in[i] = (int16_t)(cos(i * 0.07) * 12000);
    }

    memset(g_cases, 0, sizeof g_cases);
    g_cases[0].hdr = th;
    g_cases[0].payload = malloc(th.payload_len);
    memcpy(g_cases[0].payload, e.payload.data, th.payload_len);
    g_cases[1].hdr = sqff_hdr_make(SQFF_MSG_FRAME_RAW_BGRA, 0, 101);
    g_cases[1].hdr.width = RW;
    g_cases[1].hdr.height = RH;
    g_cases[1].hdr.stride = RW * 4;
    g_cases[1].hdr.flags = SQFF_FLAG_KEYFRAME;
    g_cases[1].hdr.payload_len = RW * 4 * RH;
    g_cases[1].payload = raw;
    g_cases[2].hdr = sqff_hdr_make(SQFF_MSG_CLIPBOARD_TEXT, 0, 1);
    g_cases[2].hdr.payload_len = (uint32_t)strlen(text);
    g_cases[2].payload = (uint8_t *)strdup(text);
    g_cases[3].hdr = sqff_hdr_make(SQFF_MSG_CLIPBOARD_PNG, 0, 2);
    g_cases[3].hdr.payload_len = (uint32_t)png.length;
    g_cases[3].payload = malloc(png.length);
    memcpy(g_cases[3].payload, png.bytes, png.length);
    g_cases[4].hdr = sqff_hdr_make(SQFF_MSG_AUDIO_OUT_PCM48K, 0, 3);
    g_cases[4].hdr.payload_len = sizeof pcm_out;
    g_cases[4].payload = (uint8_t *)pcm_out;
    g_cases[5].hdr = sqff_hdr_make(SQFF_MSG_AUDIO_IN_PCM48K, 0, 4);
    g_cases[5].hdr.payload_len = sizeof pcm_in;
    g_cases[5].payload = (uint8_t *)pcm_in;
    g_cases[6].hdr = sqff_hdr_make(SQFF_MSG_RESIZE_CMD, 1, 5);
    g_cases[6].hdr.width = 3008;
    g_cases[6].hdr.height = 1692;
    g_cases[7].hdr = sqff_hdr_make(SQFF_MSG_HEARTBEAT, 0, 6);
    g_cases[8].hdr = sqff_hdr_make(SQFF_MSG_HEARTBEAT, 0, 7);

    g_port = 0;
    int lfd = sqff_tcp_listen_loopback(&g_port);
    CHECK(lfd >= 0 && g_port != 0, "listen on INADDR_LOOPBACK");
    if (lfd < 0) return;
    pthread_t thr;
    pthread_create(&thr, NULL, tcp_client, NULL);
    int cfd = accept(lfd, NULL, NULL);
    CHECK(cfd >= 0, "accept");
    sqff_socket_tune(cfd);
    sqff_set_nonblocking(cfd, 1);  // exercise EAGAIN/poll paths
    sqff_buf_t pl = {0};
    int got = 0;
    for (int i = 0; i < NCASES && cfd >= 0; i++) {
        sqff_hdr_t h;
        int rc = sqff_recv_msg(cfd, &h, &pl, SELKIES_MAX_PAYLOAD, 5000);
        int same = rc == 1 && memcmp(&h, &g_cases[i].hdr, sizeof h) == 0 && pl.len == h.payload_len &&
                   (h.payload_len == 0 || memcmp(pl.data, g_cases[i].payload, h.payload_len) == 0);
        CHECK(same, "tcp msg %d (type %u) mismatch rc=%d", i, g_cases[i].hdr.msg_type, rc);
        if (same && h.msg_type == SQFF_MSG_FRAME_LZ4_TILES) {
            uint8_t *rec = calloc((size_t)W * 4 * H, 1);
            CHECK(sqff_apply_frame(rec, W, H, W * 4, &h, pl.data) == 0 && memcmp(rec, frame, (size_t)W * 4 * H) == 0,
                  "tcp FrameLz4Tiles decode not bit-exact");
            free(rec);
        }
        got += same;
    }
    CHECK(got == NCASES, "received %d/%d messages", got, NCASES);
    sqff_hdr_t rz = sqff_hdr_make(SQFF_MSG_RESIZE_CMD, 1, 1);
    rz.width = 2560;
    rz.height = 1440;
    sqff_hdr_t hb = sqff_hdr_make(SQFF_MSG_HEARTBEAT, 0, 2);
    CHECK(sqff_send_msg(cfd, &rz, NULL) == 0 && sqff_send_msg(cfd, &hb, NULL) == 0, "send ResizeCmd/Heartbeat");
    shutdown(cfd, SHUT_WR);
    void *ret = NULL;
    pthread_join(thr, &ret);
    CHECK((intptr_t)ret == 0, "client side failed (%ld)", (long)(intptr_t)ret);

    // Protocol errors: oversized payload and bad magic.
    int sv[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    sqff_hdr_t big = sqff_hdr_make(SQFF_MSG_CLIPBOARD_TEXT, 0, 9);
    big.payload_len = 0x7FFFFFFF;
    uint8_t raw_hdr[32];
    sqff_hdr_pack(&big, raw_hdr);
    write(sv[0], raw_hdr, 32);
    sqff_hdr_t h;
    CHECK(sqff_recv_msg(sv[1], &h, &pl, 1024, 1000) == -2, "oversized payload accepted");
    raw_hdr[1] = 'X';
    write(sv[0], raw_hdr, 32);
    CHECK(sqff_recv_msg(sv[1], &h, &pl, 1024, 1000) == -2, "bad magic accepted on the wire");
    close(sv[0]);
    close(sv[1]);

    sqff_buf_free(&pl);
    if (cfd >= 0) close(cfd);
    close(lfd);
    free(g_cases[0].payload);
    free(g_cases[2].payload);
    free(g_cases[3].payload);
    free(raw);
    free(frame);
    sqff_tile_encoder_free(&e);
}

typedef struct audio_chunk_test {
    sqff_hdr_t hdr[4];
    uint8_t payload[4][SELKIES_AUDIO_CHUNK_BYTES];
    int count;
} audio_chunk_test_t;

static int audio_chunk_sink(void *ctx, sqff_hdr_t *hdr, const void *payload) {
    audio_chunk_test_t *t = (audio_chunk_test_t *)ctx;
    if (t->count >= 4 || hdr->payload_len != SELKIES_AUDIO_CHUNK_BYTES) return -1;
    t->hdr[t->count] = *hdr;
    memcpy(t->payload[t->count], payload, SELKIES_AUDIO_CHUNK_BYTES);
    t->count++;
    return 0;
}

static void test_audio_bridge(void) {
    printf("[7] Loopback TCP audio + exact 960-byte chunks\n");
    float planar_l[4] = {0.0f, 0.5f, -1.0f, 2.0f}, planar_r[4] = {-0.5f, 1.0f, -2.0f, 0.25f};
    int16_t out[8];
    selkies_f32_to_s16_stereo(planar_l, planar_r, 1, 4, out);
    const int16_t exp1[8] = {0, -16384, 16384, 32767, -32768, -32768, 32767, 8192};
    CHECK(memcmp(out, exp1, sizeof out) == 0, "planar f32 -> s16");
    float inter[8] = {0.25f, -0.25f, 0.125f, -0.125f, 0, 0, 1.0f, -1.0f};
    selkies_f32_to_s16_stereo(inter, inter + 1, 2, 4, out);
    const int16_t exp2[8] = {8192, -8192, 4096, -4096, 0, 0, 32767, -32768};
    CHECK(memcmp(out, exp2, sizeof out) == 0, "interleaved f32 -> s16");

    // AudioInPcm48k forwarding into a stand-in SelkiesAudio.driver TCP listener.
    uint16_t mic_port = 0;
    int lfd = sqff_tcp_listen_loopback(&mic_port);
    CHECK(lfd >= 0 && mic_port != 0, "bind mic loopback TCP listener");
    mic_fwd_t m;
    mic_fwd_init(&m, NULL, mic_port);
    int16_t pcm[480 * 2];
    for (int i = 0; i < 480; i++) pcm[2 * i] = pcm[2 * i + 1] = (int16_t)(sin(2 * M_PI * 1000.0 * i / 48000.0) * 16000);
    CHECK(mic_fwd_write(&m, (uint8_t *)pcm, sizeof pcm + 3) == (int)sizeof pcm, "mic forward write (whole frames)");
    int afd = accept(lfd, NULL, NULL);
    int16_t back[480 * 2];
    CHECK(afd >= 0 && sqff_read_all(afd, back, sizeof back, 2000) == 1 && memcmp(back, pcm, sizeof pcm) == 0,
          "mic TCP listener received exact PCM");
    if (afd >= 0) close(afd);
    mic_fwd_close(&m);
    if (lfd >= 0) close(lfd);

    uint8_t stream[3 * SELKIES_AUDIO_CHUNK_BYTES];
    uint8_t chunks[3 * SELKIES_AUDIO_CHUNK_BYTES];
    for (size_t i = 0; i < sizeof stream; i++) stream[i] = (uint8_t)(i * 37u + 11u);
    memcpy(chunks, stream, 2500);
    size_t have = 2500;
    uint32_t seq = 0;
    audio_chunk_test_t sent;
    memset(&sent, 0, sizeof sent);
    sqff_sink_t sink = {audio_chunk_sink, &sent};
    CHECK(speaker_flush(chunks, &have, &seq, sink) == 0 && sent.count == 2 && have == 580 && seq == 2,
          "2500 bytes emit two 960-byte messages and retain 580");
    CHECK(sent.hdr[0].msg_type == SQFF_MSG_AUDIO_OUT_PCM48K && sent.hdr[0].payload_len == 960 &&
              sent.hdr[1].payload_len == 960 && sent.hdr[0].seq == 0 && sent.hdr[1].seq == 1 &&
              memcmp(sent.payload[0], stream, 960) == 0 && memcmp(sent.payload[1], stream + 960, 960) == 0,
          "960-byte chunk headers and payload boundaries");
    memcpy(chunks + have, stream + 2500, 380);
    have += 380;
    CHECK(speaker_flush(chunks, &have, &seq, sink) == 0 && sent.count == 3 && have == 0 && seq == 3 &&
              memcmp(sent.payload[2], stream + 1920, 960) == 0,
          "retained remainder joins the next read into exactly 960 bytes");

    int sv[2] = {-1, -1};
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "audio backpressure socketpair");
    if (sv[0] >= 0) {
        sqff_set_nonblocking(sv[0], 1);
        sqff_set_nonblocking(sv[1], 1);
        uint8_t padding[16384] = {0};
        for (;;) {
            ssize_t n = write(sv[0], padding, sizeof padding);
            if (n > 0 || (n < 0 && errno == EINTR)) continue;
            break;
        }
        CHECK(errno == EAGAIN || errno == EWOULDBLOCK, "fill audio socket to deterministic backpressure");
        pthread_mutex_lock(&g_link.lock);
        g_link.fd = sv[0];
        pthread_mutex_unlock(&g_link.lock);
        uint64_t before = atomic_load(&g_link.audio_dropped);
        sqff_hdr_t audio = sqff_hdr_make(SQFF_MSG_AUDIO_OUT_PCM48K, 0, 10);
        audio.payload_len = SELKIES_AUDIO_CHUNK_BYTES;
        CHECK(link_sink(&g_link, &audio, stream) == 0 && atomic_load(&g_link.audio_dropped) == before + 1,
              "pre-header audio timeout drops one chunk without failing the sink");
        int socket_error = 0;
        socklen_t error_len = sizeof socket_error;
        CHECK(getsockopt(sv[0], SOL_SOCKET, SO_ERROR, &socket_error, &error_len) == 0 && socket_error == 0,
              "audio backpressure does not shutdown the SQFF socket");
        for (;;) {
            ssize_t n = read(sv[1], padding, sizeof padding);
            if (n > 0 || (n < 0 && errno == EINTR)) continue;
            break;
        }
        sqff_hdr_t heartbeat = sqff_hdr_make(SQFF_MSG_HEARTBEAT, 0, 11);
        CHECK(sqff_send_msg(sv[0], &heartbeat, NULL) == 0,
              "SQFF socket sends the next message after an audio-only drop");
        for (;;) {
            ssize_t n = write(sv[0], padding, sizeof padding);
            if (n > 0 || (n < 0 && errno == EINTR)) continue;
            break;
        }
        sqff_set_nonblocking(sv[0], 0);
        int64_t started = mono_ms();
        int timeout_rc = sqff_send_audio_msg_timeout(sv[0], &audio, stream, 25);
        int flags = fcntl(sv[0], F_GETFL, 0);
        CHECK(timeout_rc == 1 && mono_ms() - started < 500 && flags >= 0 && !(flags & O_NONBLOCK),
              "bounded audio timeout works on blocking sockets and restores flags");
        pthread_mutex_lock(&g_link.lock);
        g_link.fd = -1;
        pthread_mutex_unlock(&g_link.lock);
        close(sv[0]);
        close(sv[1]);
    }
}

static int g_clip_sent;
static uint8_t g_clip_last_type;
static int clip_sink(void *ctx, sqff_hdr_t *hdr, const void *payload) {
    (void)ctx;
    (void)payload;
    g_clip_sent++;
    g_clip_last_type = hdr->msg_type;
    return 0;
}

static void test_clipboard(void) {
    printf("[8] NSPasteboard bridge echo suppression (private pasteboard)\n");
    @autoreleasepool {
        NSPasteboard *pb = [NSPasteboard pasteboardWithUniqueName];
        if (!pb) {
            printf("  SKIP: pasteboard server unavailable\n");
            return;
        }
        sqff_sink_t sink = {clip_sink, NULL};
        SelkiesClipboard *clip = [[SelkiesClipboard alloc] initWithPasteboard:pb sink:sink];
        [clip poll];
        g_clip_sent = 0;
        const char *t = "remote text \xC3\xA9";
        CHECK([clip applyRemoteText:(const uint8_t *)t length:strlen(t)], "applyRemoteText");
        CHECK([[pb stringForType:NSPasteboardTypeString] isEqualToString:@(t)], "pasteboard holds remote text");
        CHECK([clip poll] == 0 && g_clip_sent == 0, "remote text echoed back");
        [pb clearContents];
        [pb setString:@"local copy" forType:NSPasteboardTypeString];
        CHECK([clip poll] == 1 && g_clip_last_type == SQFF_MSG_CLIPBOARD_TEXT, "local text not sent");
        CHECK([clip poll] == 0, "unchanged pasteboard re-sent");
        NSData *png = make_png();
        CHECK([clip applyRemotePNG:png.bytes length:png.length], "applyRemotePNG");
        CHECK([[pb dataForType:NSPasteboardTypePNG] isEqualToData:png], "pasteboard holds remote PNG");
        g_clip_sent = 0;
        CHECK([clip poll] == 0 && g_clip_sent == 0, "remote PNG echoed back");
        // Same content re-copied locally (new changeCount) is still suppressed by hash.
        [pb clearContents];
        [pb setData:png forType:NSPasteboardTypePNG];
        CHECK([clip poll] == 0, "identical PNG re-copy should be hash-suppressed");
        [pb clearContents];
        [pb setData:[@"not png" dataUsingEncoding:NSUTF8StringEncoding] forType:NSPasteboardTypeString];
        CHECK([clip poll] == 1, "text after PNG not sent");
        uint8_t junk[4] = {1, 2, 3, 4};
        CHECK(![clip applyRemotePNG:junk length:4], "non-PNG payload accepted");
        CHECK(![clip applyRemotePNG:junk length:SELKIES_CLIP_MAX_PNG + 1u], "PNG above 16 MiB accepted");
        [pb releaseGlobally];
    }
}

static const char *const option_env[] = {"SELKIES_HOST",     "SELKIES_PORT",    "SELKIES_FPS",
                                         "SELKIES_WIDTH",    "SELKIES_HEIGHT",  "SELKIES_NO_VIDEO",
                                         "SELKIES_SPK_PORT", "SELKIES_MIC_PORT", "SELKIES_LOG_FILE"};

static void reset_getopt(void) {
    opterr = 0;
    optind = 1;
    optreset = 1;
}

static void test_options(void) {
    printf("[9] CLI, environment defaults, and loopback audio options\n");
    char *saved[sizeof option_env / sizeof option_env[0]] = {0};
    for (size_t i = 0; i < sizeof option_env / sizeof option_env[0]; i++) {
        const char *value = getenv(option_env[i]);
        if (value) saved[i] = strdup(value);
        unsetenv(option_env[i]);
    }
    agent_opts_t o;
    char *defaults[] = {"agent", "--no-video"};
    reset_getopt();
    CHECK(parse_opts(2, defaults, &o) == 0 && o.no_video && !o.no_audio && !o.spk_sock && !o.mic_sock &&
              o.spk_port == SELKIES_DEFAULT_SPK_PORT && o.mic_port == SELKIES_DEFAULT_MIC_PORT,
          "--no-video uses loopback TCP audio defaults");

    char *custom[] = {"agent", "--no-video", "--spk-port", "49011", "--mic-port", "49012"};
    reset_getopt();
    CHECK(parse_opts(6, custom, &o) == 0 && o.no_video && o.spk_port_set && o.spk_port == 49011 &&
              o.mic_port == 49012,
          "--spk-port and --mic-port overrides");

    char *invalid[] = {"agent", "--spk-port", "0"};
    reset_getopt();
    CHECK(parse_opts(3, invalid, &o) != 0, "port zero must be rejected");

    char *version[] = {"agent", "--version", "--strict-video", "--log-file", "/tmp/selkies-option-test.log"};
    reset_getopt();
    CHECK(parse_opts(5, version, &o) == 0 && o.show_version && o.strict_video &&
              !strcmp(o.log_file, "/tmp/selkies-option-test.log") && !strcmp(SELKIES_AGENT_VERSION, "1.1.0"),
          "--version, --strict-video, and --log-file parsing");

    setenv("SELKIES_HOST", "sidecar.example", 1);
    setenv("SELKIES_PORT", "47300", 1);
    setenv("SELKIES_FPS", "75", 1);
    setenv("SELKIES_WIDTH", "1600", 1);
    setenv("SELKIES_HEIGHT", "900", 1);
    setenv("SELKIES_NO_VIDEO", "YES", 1);
    setenv("SELKIES_SPK_PORT", "47301", 1);
    setenv("SELKIES_MIC_PORT", "47302", 1);
    setenv("SELKIES_LOG_FILE", "/tmp/selkies-env-test.log", 1);
    char *empty[] = {"agent"};
    reset_getopt();
    CHECK(parse_opts(1, empty, &o) == 0 && !strcmp(o.host, "sidecar.example") && o.port == 47300 && o.fps == 75 &&
              o.width == 1600 && o.height == 900 && o.no_video && o.spk_port == 47301 && o.mic_port == 47302 &&
              o.spk_port_set && !strcmp(o.log_file, "/tmp/selkies-env-test.log"),
          "all SELKIES_* environment defaults are applied");
    char *override[] = {"agent", "--host", "cli.example", "--port", "47400"};
    reset_getopt();
    CHECK(parse_opts(5, override, &o) == 0 && !strcmp(o.host, "cli.example") && o.port == 47400,
          "CLI host and port override environment defaults");
    setenv("SELKIES_PORT", "0", 1);
    reset_getopt();
    CHECK(parse_opts(1, empty, &o) != 0, "invalid environment port is rejected");

    for (size_t i = 0; i < sizeof option_env / sizeof option_env[0]; i++) {
        if (saved[i]) {
            setenv(option_env[i], saved[i], 1);
            free(saved[i]);
        } else {
            unsetenv(option_env[i]);
        }
    }
}

static void test_log_rotation(void) {
    printf("[10] Size-based diagnostic log rotation\n");
    char directory[] = "/tmp/selkies-log-test-XXXXXX";
    CHECK(mkdtemp(directory) != NULL, "create log rotation fixture");
    char path[256], backup[256], extra[256];
    snprintf(path, sizeof path, "%s/agent.log", directory);
    snprintf(backup, sizeof backup, "%s.1", path);
    snprintf(extra, sizeof extra, "%s.2", path);
    CHECK(selkies_log_open(path) == 0, "open diagnostic log");
    char line[1024];
    memset(line, 'x', sizeof line - 1);
    line[sizeof line - 1] = 0;
    for (int i = 0; i < 5200; i++) selkies_log("%s\n", line);
    selkies_log_close();
    struct stat current_st, backup_st;
    CHECK(stat(path, &current_st) == 0 && stat(backup, &backup_st) == 0 && current_st.st_size > 0 &&
              backup_st.st_size > 0 && current_st.st_size <= SELKIES_LOG_MAX_BYTES &&
              backup_st.st_size <= SELKIES_LOG_MAX_BYTES,
          "5 MiB limit retains one current and one rotated log");
    CHECK(access(extra, F_OK) != 0, "rotation never creates a third log file");
    unlink(path);
    unlink(backup);
    rmdir(directory);
}

static int run_self_test(void) {
    int64_t t0 = mono_ms();
    test_lz4();
    test_header();
    test_protocol_caps();
    test_tiles();
    test_sqsh();
    test_tcp();
    test_audio_bridge();
    test_clipboard();
    test_options();
    test_log_rotation();
    printf("[11] Runtime macOS API probe\n");
    int probe_rc = run_probe(0);
    CHECK(probe_rc == 0, "runtime API probe failed");
    printf("self-test: %d passed, %d failed (%lld ms)\n", g_pass, g_fail, (long long)(mono_ms() - t0));
    printf("self-test: %s\n", g_fail == 0 ? "PASS" : "FAIL");
    return g_fail == 0 ? 0 : 1;
}

// ===========================================================================
// main
// ===========================================================================

static SelkiesAgent *g_agent;

int main(int argc, char **argv) {
    @autoreleasepool {
        agent_opts_t o;
        if (parse_opts(argc, argv, &o) != 0) {
            usage(stderr);
            return 2;
        }
        setvbuf(stdout, NULL, _IOLBF, 0);
        if (o.show_version) {
            printf("selkies-mac-agent %s\n", SELKIES_AGENT_VERSION);
            return 0;
        }
        if (o.self_test) return run_self_test();
        if (o.probe) return run_probe(1);
        if (o.check) return run_check(&o);
        if (o.log_file && selkies_log_open(o.log_file) != 0) {
            fprintf(stderr, "selkies-mac-agent: cannot open log file %s: %s\n", o.log_file, strerror(errno));
            return 2;
        }
        if (!o.host) {
            fprintf(stderr, "selkies-mac-agent: --host is required (see --help)\n");
            return 2;
        }
        sqff_ignore_sigpipe();
        SelkiesAgent *agent = [[SelkiesAgent alloc] init];
        agent.opts = o;
        if (![agent start]) return 1;
        g_agent = agent;  // keep alive for the lifetime of the process
    }
    dispatch_main();
}
