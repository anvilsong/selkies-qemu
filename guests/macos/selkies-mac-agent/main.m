// SPDX-License-Identifier: Apache-2.0
//
// main.m - selkies-mac-agent: lightweight macOS guest helper for bidirectional
// UTF-8 / PNG clipboard sync and optional CGVirtualDisplay management.
//
// Display capture and audio are handled natively without guest agents by:
//   - QEMU D-Bus zero-copy ScanoutMap (-global vmware-svga.force-shadow=on or
//     -device VGA,vgamem_mb=64,edid=on -global VGA.force-shadow=on for AppleBochVGAFB 5K@85Hz)
//   - Apple in-box AppleVirtIOSound.driver (-device virtio-sound-pci,audiodev=snd0,streams=2)

#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <getopt.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

#import "clipboard.h"
#import "display.h"
#include "logging.h"

#define SELKIES_AGENT_VERSION "1.2.0"
#define SELKIES_WIRE_HDR_LEN 32u
#define SELKIES_WIRE_VERSION 1u
#define SELKIES_MSG_RESIZE_CMD 7u
#define SELKIES_MSG_HEARTBEAT 8u
#define SELKIES_MAX_WIRE_PAYLOAD (16u * 1024u * 1024u)
#define SELKIES_SEND_TIMEOUT_MS 2000

// ---------------------------------------------------------------------------
// Minimal 32-byte little-endian sidecar wire helpers (clipboard/resize/hb)
// ---------------------------------------------------------------------------

typedef struct wire_hdr {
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
} wire_hdr_t;

static inline void put_u32le(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
    p[2] = (uint8_t)(v >> 16);
    p[3] = (uint8_t)(v >> 24);
}

static inline uint32_t get_u32le(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) |
           ((uint32_t)p[3] << 24);
}

static wire_hdr_t wire_hdr_make(uint8_t msg_type, uint8_t console_idx, uint32_t seq) {
    wire_hdr_t h;
    memset(&h, 0, sizeof(h));
    h.version = SELKIES_WIRE_VERSION;
    h.msg_type = msg_type;
    h.console_idx = console_idx;
    h.seq = seq;
    return h;
}

static void wire_hdr_pack(const wire_hdr_t *h, uint8_t out[SELKIES_WIRE_HDR_LEN]) {
    out[0] = 'S';
    out[1] = 'Q';
    out[2] = 'F';
    out[3] = 'F';
    out[4] = h->version;
    out[5] = h->msg_type;
    out[6] = h->console_idx;
    out[7] = h->flags;
    put_u32le(out + 8, h->width);
    put_u32le(out + 12, h->height);
    put_u32le(out + 16, h->stride);
    put_u32le(out + 20, h->seq);
    put_u32le(out + 24, h->payload_len);
    put_u32le(out + 28, h->rect_count);
}

static int wire_hdr_unpack(const uint8_t in[SELKIES_WIRE_HDR_LEN], wire_hdr_t *h) {
    if (in[0] != 'S' || in[1] != 'Q' || in[2] != 'F' || in[3] != 'F') return -1;
    if (in[4] != SELKIES_WIRE_VERSION) return -2;
    h->version = in[4];
    h->msg_type = in[5];
    h->console_idx = in[6];
    h->flags = in[7];
    h->width = get_u32le(in + 8);
    h->height = get_u32le(in + 12);
    h->stride = get_u32le(in + 16);
    h->seq = get_u32le(in + 20);
    h->payload_len = get_u32le(in + 24);
    h->rect_count = get_u32le(in + 28);
    return 0;
}

static int64_t mono_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static int set_nonblocking(int fd, int on) {
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0) return -1;
    return fcntl(fd, F_SETFL, on ? (flags | O_NONBLOCK) : (flags & ~O_NONBLOCK));
}

static int tcp_connect_timeout(const char *host, uint16_t port, int timeout_ms) {
    char pstr[16];
    snprintf(pstr, sizeof(pstr), "%u", port);
    struct addrinfo hints;
    memset(&hints, 0, sizeof(hints));
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_family = AF_UNSPEC;
    struct addrinfo *res = NULL;
    if (getaddrinfo(host, pstr, &hints, &res) != 0) return -1;

    int fd = -1;
    for (struct addrinfo *ai = res; ai; ai = ai->ai_next) {
        fd = socket(ai->ai_family, ai->ai_socktype, ai->ai_protocol);
        if (fd < 0) continue;
        int one = 1;
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
        setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
        set_nonblocking(fd, 1);
        int rc = connect(fd, ai->ai_addr, ai->ai_addrlen);
        if (rc == 0) break;
        if (errno == EINPROGRESS) {
            struct pollfd pfd = {.fd = fd, .events = POLLOUT};
            int pr = poll(&pfd, 1, timeout_ms);
            int err = 0;
            socklen_t elen = sizeof(err);
            if (pr == 1 && getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &elen) == 0 && err == 0) {
                break;
            }
        }
        close(fd);
        fd = -1;
    }
    freeaddrinfo(res);
    return fd;
}

static int write_all_timeout(int fd, const void *buf, size_t len, int timeout_ms) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t sent = 0;
    int64_t deadline = mono_ms() + timeout_ms;
    while (sent < len) {
        ssize_t n = send(fd, p + sent, len - sent, 0);
        if (n > 0) {
            sent += (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            int rem = (int)(deadline - mono_ms());
            if (rem <= 0) return -1;
            struct pollfd pfd = {.fd = fd, .events = POLLOUT};
            if (poll(&pfd, 1, rem) <= 0) return -1;
            continue;
        }
        return -1;
    }
    return 0;
}

static int read_all_blocking(int fd, void *buf, size_t len, _Atomic bool *stop) {
    uint8_t *p = (uint8_t *)buf;
    size_t got = 0;
    while (got < len) {
        if (stop && atomic_load(stop)) return -1;
        ssize_t n = recv(fd, p + got, len - got, 0);
        if (n > 0) {
            got += (size_t)n;
            continue;
        }
        if (n == 0) return -1;
        if (errno == EINTR) continue;
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            struct pollfd pfd = {.fd = fd, .events = POLLIN};
            int pr = poll(&pfd, 1, 250);
            if (pr < 0 && errno != EINTR) return -1;
            continue;
        }
        return -1;
    }
    return 0;
}

static int wire_send_msg(int fd, const wire_hdr_t *h, const void *payload) {
    uint8_t raw[SELKIES_WIRE_HDR_LEN];
    wire_hdr_pack(h, raw);
    if (write_all_timeout(fd, raw, sizeof(raw), SELKIES_SEND_TIMEOUT_MS) != 0) return -1;
    if (h->payload_len > 0 && payload) {
        if (write_all_timeout(fd, payload, h->payload_len, SELKIES_SEND_TIMEOUT_MS) != 0) return -1;
    }
    return 0;
}

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

typedef struct agent_opts {
    const char *host;
    uint16_t port;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    int hidpi;
    int virtual_display;
    int second_display;
    const char *log_file;
    int probe;
    int check;
    int version;
    int self_test;
} agent_opts_t;

static void usage(FILE *f) {
    fprintf(f,
            "selkies-mac-agent " SELKIES_AGENT_VERSION
            " - macOS clipboard & optional display helper\n\n"
            "Usage: selkies-mac-agent --host <ip> [options]\n"
            "  --host <name>          sidecar TCP host (required unless --probe/--check/--self-test)\n"
            "  --port <n>             sidecar TCP port (default 47100)\n"
            "  --virtual-display      opt-in CGVirtualDisplay (default off; prefer QEMU VGA=std/vmware)\n"
            "  --width <n>            virtual display width in points (default 1920)\n"
            "  --height <n>           virtual display height in points (default 1080)\n"
            "  --fps <n>              virtual display refresh 1..120 (default 60)\n"
            "  --hidpi                HiDPI (2x backing) virtual display\n"
            "  --second-display       also create console 1 virtual display\n"
            "  --log-file <path>      append rotating diagnostics (5 MiB x 2)\n"
            "  --probe                print runtime API availability and exit\n"
            "  --check                print preflight diagnostics and exit\n"
            "  --version              print version and exit\n"
            "  --self-test            run deterministic unit tests and exit\n"
            "  --help                 show this help\n");
}

static int parse_u32(const char *s, uint32_t lo, uint32_t hi, uint32_t *out) {
    if (!s || !*s) return -1;
    char *end = NULL;
    errno = 0;
    unsigned long v = strtoul(s, &end, 10);
    if (errno || !end || *end || v < lo || v > hi) return -1;
    *out = (uint32_t)v;
    return 0;
}

static int env_u32(const char *name, uint32_t lo, uint32_t hi, uint32_t *out) {
    const char *v = getenv(name);
    if (!v || !*v) return 0;
    if (parse_u32(v, lo, hi, out) != 0) {
        fprintf(stderr, "invalid %s=%s (expected %u..%u)\n", name, v, lo, hi);
        return -1;
    }
    return 0;
}

static int apply_env_defaults(agent_opts_t *o) {
    const char *host = getenv("SELKIES_HOST");
    if (host && *host) o->host = host;
    const char *log_file = getenv("SELKIES_LOG_FILE");
    if (log_file && *log_file) o->log_file = log_file;
    uint32_t port = o->port;
    if (env_u32("SELKIES_PORT", 1, 65535, &port) != 0 ||
        env_u32("SELKIES_FPS", 1, 120, &o->fps) != 0 ||
        env_u32("SELKIES_WIDTH", 320, 8192, &o->width) != 0 ||
        env_u32("SELKIES_HEIGHT", 200, 8192, &o->height) != 0) {
        return -1;
    }
    o->port = (uint16_t)port;
    return 0;
}

static int parse_opts(int argc, char **argv, agent_opts_t *o) {
    memset(o, 0, sizeof(*o));
    o->port = 47100;
    o->width = 1920;
    o->height = 1080;
    o->fps = 60;
    if (apply_env_defaults(o) != 0) return -1;

    enum {
        O_HOST = 1000,
        O_PORT,
        O_VD,
        O_W,
        O_H,
        O_FPS,
        O_HIDPI,
        O_SECOND,
        O_LOG,
        O_PROBE,
        O_CHECK,
        O_VER,
        O_TEST,
        O_HELP
    };
    static const struct option long_opts[] = {
        {"host", required_argument, 0, O_HOST},
        {"port", required_argument, 0, O_PORT},
        {"virtual-display", no_argument, 0, O_VD},
        {"width", required_argument, 0, O_W},
        {"height", required_argument, 0, O_H},
        {"fps", required_argument, 0, O_FPS},
        {"hidpi", no_argument, 0, O_HIDPI},
        {"second-display", no_argument, 0, O_SECOND},
        {"log-file", required_argument, 0, O_LOG},
        {"probe", no_argument, 0, O_PROBE},
        {"check", no_argument, 0, O_CHECK},
        {"version", no_argument, 0, O_VER},
        {"self-test", no_argument, 0, O_TEST},
        {"help", no_argument, 0, O_HELP},
        {0, 0, 0, 0},
    };
    uint32_t v = 0;
    int c;
    while ((c = getopt_long(argc, argv, "", long_opts, NULL)) != -1) {
        switch (c) {
        case O_HOST: o->host = optarg; break;
        case O_PORT:
            if (parse_u32(optarg, 1, 65535, &v) != 0) return -1;
            o->port = (uint16_t)v;
            break;
        case O_VD: o->virtual_display = 1; break;
        case O_W:
            if (parse_u32(optarg, 320, 8192, &o->width) != 0) return -1;
            break;
        case O_H:
            if (parse_u32(optarg, 200, 8192, &o->height) != 0) return -1;
            break;
        case O_FPS:
            if (parse_u32(optarg, 1, 120, &o->fps) != 0) return -1;
            break;
        case O_HIDPI: o->hidpi = 1; break;
        case O_SECOND: o->second_display = 1; break;
        case O_LOG: o->log_file = optarg; break;
        case O_PROBE: o->probe = 1; break;
        case O_CHECK: o->check = 1; break;
        case O_VER: o->version = 1; break;
        case O_TEST: o->self_test = 1; break;
        case O_HELP: usage(stdout); exit(0);
        default: return -1;
        }
    }
    if (optind < argc) return -1;
    uint32_t scale = o->hidpi ? 2u : 1u;
    if (o->width * scale > 8192u || o->height * scale > 8192u) {
        fprintf(stderr, "backing dimensions exceed 8192 px cap\n");
        return -1;
    }
    if (!o->probe && !o->check && !o->version && !o->self_test && (!o->host || !*o->host)) {
        fprintf(stderr, "error: --host is required\n");
        return -1;
    }
    return 0;
}

// ---------------------------------------------------------------------------
// Sidecar connection + agent coordinator
// ---------------------------------------------------------------------------

typedef struct agent_link {
    pthread_mutex_t lock;
    int fd;
    _Atomic bool stop;
    _Atomic uint32_t hb_seq;
} agent_link_t;

static agent_link_t g_link = {.lock = PTHREAD_MUTEX_INITIALIZER, .fd = -1};

static int link_clip_send(void *ctx, uint8_t msg_type, uint32_t seq, const void *data, size_t len) {
    agent_link_t *l = (agent_link_t *)ctx;
    if (len > SELKIES_MAX_WIRE_PAYLOAD) return -1;
    wire_hdr_t h = wire_hdr_make(msg_type, 0, seq);
    h.payload_len = (uint32_t)len;
    pthread_mutex_lock(&l->lock);
    int rc = (l->fd >= 0) ? wire_send_msg(l->fd, &h, data) : -1;
    if (rc != 0 && l->fd >= 0) {
        shutdown(l->fd, SHUT_RDWR);
    }
    pthread_mutex_unlock(&l->lock);
    return rc;
}

@interface SelkiesAgent : NSObject
@property(nonatomic, assign) agent_opts_t opts;
@property(nonatomic, strong, nullable) SelkiesVirtualDisplayManager *displays;
@property(nonatomic, strong, nullable) SelkiesClipboard *clipboard;
@end

@implementation SelkiesAgent {
    dispatch_source_t _hbTimer;
    pthread_t _netThread;
    BOOL _netStarted;
}

- (void)start {
    agent_opts_t o = self.opts;
    if (o.virtual_display) {
        self.displays = [[SelkiesVirtualDisplayManager alloc] initWithQueue:dispatch_get_main_queue()];
        int consoles = o.second_display ? 2 : 1;
        for (int i = 0; i < consoles; i++) {
            SelkiesDisplayConfig cfg = {o.width, o.height, o.fps, o.hidpi != 0};
            NSString *err = nil;
            if (![self.displays createConsole:(uint8_t)i config:cfg error:&err]) {
                selkies_log("selkies: console %d virtual display failed: %s\n",
                            i, err ? err.UTF8String : "unknown");
            }
        }
    }

    selkies_clip_sink_t sink = {link_clip_send, &g_link};
    self.clipboard = [[SelkiesClipboard alloc] initWithPasteboard:[NSPasteboard generalPasteboard]
                                                             sink:sink];
    [self.clipboard startPollingEveryMs:250];

    _hbTimer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0,
                                      dispatch_get_global_queue(QOS_CLASS_UTILITY, 0));
    dispatch_source_set_timer(_hbTimer, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC),
                              5 * NSEC_PER_SEC, NSEC_PER_SEC / 2);
    dispatch_source_set_event_handler(_hbTimer, ^{
      wire_hdr_t h = wire_hdr_make(SELKIES_MSG_HEARTBEAT, 0,
                                   atomic_fetch_add(&g_link.hb_seq, 1));
      pthread_mutex_lock(&g_link.lock);
      if (g_link.fd >= 0 && wire_send_msg(g_link.fd, &h, NULL) != 0) {
          shutdown(g_link.fd, SHUT_RDWR);
      }
      pthread_mutex_unlock(&g_link.lock);
    });
    dispatch_resume(_hbTimer);

    _netStarted = (pthread_create(&_netThread, NULL, net_loop_trampoline, (__bridge void *)self) == 0);
}

- (void)stop {
    atomic_store(&g_link.stop, true);
    if (_hbTimer) {
        dispatch_source_cancel(_hbTimer);
        _hbTimer = nil;
    }
    [self.clipboard stop];
    self.clipboard = nil;
    pthread_mutex_lock(&g_link.lock);
    if (g_link.fd >= 0) {
        shutdown(g_link.fd, SHUT_RDWR);
        close(g_link.fd);
        g_link.fd = -1;
    }
    pthread_mutex_unlock(&g_link.lock);
    if (_netStarted) {
        pthread_join(_netThread, NULL);
        _netStarted = NO;
    }
    [self.displays destroyAll];
    self.displays = nil;
}

- (void)handleResizeConsole:(uint8_t)console width:(uint32_t)w height:(uint32_t)h {
    if (!self.displays || w < 320 || h < 200 || w > 8192 || h > 8192) return;
    [self.displays resizeConsole:console width:w height:h];
}

static void *net_loop_trampoline(void *arg) {
    @autoreleasepool {
        SelkiesAgent *agent = (__bridge SelkiesAgent *)arg;
        [agent netLoop];
    }
    return NULL;
}

- (void)netLoop {
    agent_opts_t o = self.opts;
    uint8_t *payload = NULL;
    size_t payload_cap = 0;

    while (!atomic_load(&g_link.stop)) {
        int fd = tcp_connect_timeout(o.host, o.port, 3000);
        if (fd < 0) {
            for (int i = 0; i < 10 && !atomic_load(&g_link.stop); i++) usleep(100000);
            continue;
        }
        selkies_log("selkies: connected to %s:%u\n", o.host, o.port);
        pthread_mutex_lock(&g_link.lock);
        g_link.fd = fd;
        pthread_mutex_unlock(&g_link.lock);

        while (!atomic_load(&g_link.stop)) {
            uint8_t raw[SELKIES_WIRE_HDR_LEN];
            if (read_all_blocking(fd, raw, sizeof(raw), &g_link.stop) != 0) break;
            wire_hdr_t h;
            if (wire_hdr_unpack(raw, &h) != 0 || h.payload_len > SELKIES_MAX_WIRE_PAYLOAD) break;
            if (h.payload_len > payload_cap) {
                uint8_t *grown = (uint8_t *)realloc(payload, h.payload_len);
                if (!grown) break;
                payload = grown;
                payload_cap = h.payload_len;
            }
            if (h.payload_len > 0 &&
                read_all_blocking(fd, payload, h.payload_len, &g_link.stop) != 0) {
                break;
            }
            if (h.msg_type == SELKIES_CLIP_MSG_TEXT && h.payload_len > 0) {
                NSData *copy = [NSData dataWithBytes:payload length:h.payload_len];
                SelkiesClipboard *cb = self.clipboard;
                if (cb) {
                    dispatch_async(cb.dispatchQueue, ^{
                      [cb applyRemoteText:copy.bytes length:copy.length];
                    });
                }
            } else if (h.msg_type == SELKIES_CLIP_MSG_PNG && h.payload_len > 0) {
                NSData *copy = [NSData dataWithBytes:payload length:h.payload_len];
                SelkiesClipboard *cb = self.clipboard;
                if (cb) {
                    dispatch_async(cb.dispatchQueue, ^{
                      [cb applyRemotePNG:copy.bytes length:copy.length];
                    });
                }
            } else if (h.msg_type == SELKIES_MSG_RESIZE_CMD) {
                uint8_t console = h.console_idx;
                uint32_t w = h.width, ht = h.height;
                dispatch_async(dispatch_get_main_queue(), ^{
                  [self handleResizeConsole:console width:w height:ht];
                });
            }
        }

        pthread_mutex_lock(&g_link.lock);
        if (g_link.fd == fd) {
            close(g_link.fd);
            g_link.fd = -1;
        }
        pthread_mutex_unlock(&g_link.lock);
        selkies_log("selkies: disconnected from %s:%u\n", o.host, o.port);
    }
    free(payload);
}

@end

// ---------------------------------------------------------------------------
// --probe, --check, and --self-test
// ---------------------------------------------------------------------------

static int run_probe(int verbose_header) {
    @autoreleasepool {
        NSMutableString *rep = [NSMutableString string];
        if (verbose_header) {
            [rep appendFormat:@"selkies-mac-agent %s runtime API probe (macOS %@)\n",
                              SELKIES_AGENT_VERSION,
                              NSProcessInfo.processInfo.operatingSystemVersionString];
        }
        BOOL cb_ok = [SelkiesClipboard probe:rep];
        BOOL vd_ok = [SelkiesVirtualDisplayManager probe:rep];
        fputs(rep.UTF8String, stdout);
        return (cb_ok && vd_ok) ? 0 : 1;
    }
}

static int run_check(const agent_opts_t *o) {
    @autoreleasepool {
        printf("selkies-mac-agent %s preflight check\n", SELKIES_AGENT_VERSION);
        printf("  macOS: %s\n", NSProcessInfo.processInfo.operatingSystemVersionString.UTF8String);
        FILE *p = popen("/usr/bin/csrutil status 2>&1", "r");
        if (p) {
            char line[256] = {0};
            if (fgets(line, sizeof(line), p)) {
                size_t n = strlen(line);
                while (n > 0 && (line[n - 1] == '\n' || line[n - 1] == '\r')) line[--n] = 0;
                printf("  SIP: %s\n", line);
            }
            pclose(p);
        }
        int rc = run_probe(0);
        if (o->host && *o->host) {
            int fd = tcp_connect_timeout(o->host, o->port, 1000);
            if (fd >= 0) {
                close(fd);
                printf("  [ OK ] sidecar reachable at %s:%u\n", o->host, o->port);
            } else {
                printf("  [WARN] sidecar not reachable at %s:%u\n", o->host, o->port);
            }
        }
        return rc;
    }
}

static int g_pass = 0, g_fail = 0;
#define CHECK(cond, msg)                                                                           \
    do {                                                                                           \
        if (cond) {                                                                                \
            g_pass++;                                                                              \
        } else {                                                                                   \
            g_fail++;                                                                              \
            fprintf(stderr, "FAIL (%s:%d): %s\n", __FILE__, __LINE__, msg);                        \
        }                                                                                          \
    } while (0)

static int g_clip_sent = 0;
static uint8_t g_clip_last_type = 0;
static int test_clip_sink(void *ctx, uint8_t msg_type, uint32_t seq, const void *data, size_t len) {
    (void)ctx;
    (void)seq;
    (void)data;
    (void)len;
    g_clip_sent++;
    g_clip_last_type = msg_type;
    return 0;
}

static NSData *make_test_png(void) {
    NSBitmapImageRep *rep =
        [[NSBitmapImageRep alloc] initWithBitmapDataPlanes:NULL
                                                pixelsWide:4
                                                pixelsHigh:4
                                             bitsPerSample:8
                                           samplesPerPixel:4
                                                  hasAlpha:YES
                                                  isPlanar:NO
                                            colorSpaceName:NSCalibratedRGBColorSpace
                                               bytesPerRow:16
                                              bitsPerPixel:32];
    memset(rep.bitmapData, 0x7F, 64);
    return [rep representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
}

static void test_wire_header(void) {
    wire_hdr_t in = wire_hdr_make(SELKIES_CLIP_MSG_PNG, 0, 42);
    in.width = 1920;
    in.height = 1080;
    in.payload_len = 12345;
    uint8_t buf[SELKIES_WIRE_HDR_LEN];
    wire_hdr_pack(&in, buf);
    wire_hdr_t out;
    CHECK(wire_hdr_unpack(buf, &out) == 0, "wire_hdr roundtrip");
    CHECK(out.msg_type == SELKIES_CLIP_MSG_PNG && out.seq == 42 && out.payload_len == 12345,
          "wire_hdr fields match");
    buf[0] = 'X';
    CHECK(wire_hdr_unpack(buf, &out) == -1, "wire_hdr rejects bad magic");
}

static void test_clipboard(void) {
    @autoreleasepool {
        NSPasteboard *pb = [NSPasteboard pasteboardWithUniqueName];
        g_clip_sent = 0;
        g_clip_last_type = 0;
        selkies_clip_sink_t sink = {test_clip_sink, NULL};
        SelkiesClipboard *cb = [[SelkiesClipboard alloc] initWithPasteboard:pb sink:sink];
        [pb clearContents];
        [pb setString:@"hello-selkies" forType:NSPasteboardTypeString];
        CHECK([cb poll] == 1 && g_clip_last_type == SELKIES_CLIP_MSG_TEXT, "local text sent");
        CHECK([cb poll] == 0, "unchanged pasteboard suppressed");

        const char *remote = "from-sidecar-utf8";
        CHECK([cb applyRemoteText:(const uint8_t *)remote length:strlen(remote)], "apply remote text");
        CHECK([cb poll] == 0, "remote text echo suppressed");

        NSData *png = make_test_png();
        CHECK(png && [cb applyRemotePNG:png.bytes length:png.length], "apply remote PNG");
        CHECK([cb poll] == 0, "remote PNG echo suppressed");
        const uint8_t bad[8] = {0, 1, 2, 3, 4, 5, 6, 7};
        CHECK(![cb applyRemotePNG:bad length:8], "reject non-PNG payload");
        [pb releaseGlobally];
    }
}

static void test_log_rotation(void) {
    char path[] = "/tmp/selkies-mac-agent-test-XXXXXX";
    int fd = mkstemp(path);
    CHECK(fd >= 0, "mkstemp for log test");
    if (fd >= 0) close(fd);
    CHECK(selkies_log_open_limit(path, 1024) == 0, "open log with small limit");
    for (int i = 0; i < 60; i++) selkies_log("rotation-line-%02d-payload\n", i);
    selkies_log_close();
    char bak[512];
    snprintf(bak, sizeof(bak), "%s.1", path);
    struct stat st;
    CHECK(stat(bak, &st) == 0 && st.st_size > 0, "log backup .1 created");
    unlink(path);
    unlink(bak);
}

static int run_self_test(void) {
    g_pass = 0;
    g_fail = 0;
    test_wire_header();
    test_clipboard();
    test_log_rotation();
    printf("self-test: %d passed, %d failed\n", g_pass, g_fail);
    return g_fail == 0 ? 0 : 1;
}

static SelkiesAgent *g_agent = nil;

static void handle_signal(int sig) {
    (void)sig;
    atomic_store(&g_link.stop, true);
    dispatch_async(dispatch_get_main_queue(), ^{
      [g_agent stop];
      [NSApp terminate:nil];
    });
}

int main(int argc, char **argv) {
    signal(SIGPIPE, SIG_IGN);
    agent_opts_t opts;
    if (parse_opts(argc, argv, &opts) != 0) {
        usage(stderr);
        return 2;
    }
    if (opts.version) {
        printf("selkies-mac-agent %s\n", SELKIES_AGENT_VERSION);
        return 0;
    }
    if (opts.probe) return run_probe(1);
    if (opts.check) return run_check(&opts);
    if (opts.self_test) return run_self_test();

    if (opts.log_file && *opts.log_file && selkies_log_open(opts.log_file) != 0) {
        fprintf(stderr, "warning: could not open log file %s\n", opts.log_file);
    }

    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyProhibited];
        g_agent = [[SelkiesAgent alloc] init];
        g_agent.opts = opts;
        signal(SIGINT, handle_signal);
        signal(SIGTERM, handle_signal);
        [g_agent start];
        [NSApp run];
    }
    selkies_log_close();
    return 0;
}
