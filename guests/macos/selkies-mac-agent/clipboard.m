// SPDX-License-Identifier: Apache-2.0
//
// clipboard.m - bidirectional NSPasteboard bridge with FNV-1a echo suppression.

#import "clipboard.h"
#include <string.h>

static uint64_t clip_fnv1a64(const void *data, size_t len) {
    const uint8_t *p = (const uint8_t *)data;
    uint64_t h = 14695981039346656037ULL;
    for (size_t i = 0; i < len; i++) {
        h ^= (uint64_t)p[i];
        h *= 1099511628211ULL;
    }
    return h ? h : 1ULL;
}

@implementation SelkiesClipboard {
    NSPasteboard *_pb;
    selkies_clip_sink_t _sink;
    NSInteger _lastChangeCount;
    // Hash of the content currently shared with the sidecar, per type (0 = none).
    uint64_t _textHash;
    uint64_t _pngHash;
    uint32_t _seq;
    dispatch_source_t _timer;
    dispatch_queue_t _queue;
}

+ (BOOL)probe:(NSMutableString *)report {
    // Deliberately does not touch +generalPasteboard (no privacy prompt).
    BOOL cls = NSClassFromString(@"NSPasteboard") != nil;
    BOOL types = NSPasteboardTypeString != nil && NSPasteboardTypePNG != nil;
    BOOL sels = [NSPasteboard instancesRespondToSelector:@selector(changeCount)] &&
                [NSPasteboard instancesRespondToSelector:@selector(dataForType:)] &&
                [NSPasteboard instancesRespondToSelector:@selector(setData:forType:)];
    [report appendFormat:@"  [%@] NSPasteboard (string + PNG types, changeCount)\n",
                         cls && types && sels ? @" OK " : @"MISS"];
    return cls && types && sels;
}

- (instancetype)initWithPasteboard:(NSPasteboard *)pasteboard sink:(selkies_clip_sink_t)sink {
    if ((self = [super init])) {
        _pb = pasteboard;
        _sink = sink;
        _queue = dispatch_queue_create("selkies.clipboard", DISPATCH_QUEUE_SERIAL);
        _lastChangeCount = -1;  // first poll publishes the existing clipboard
    }
    return self;
}

- (int)sendType:(uint8_t)type data:(NSData *)data {
    if (!_sink.fn) return 0;
    return _sink.fn(_sink.ctx, type, _seq++, data.bytes, data.length) == 0 ? 1 : 0;
}

- (NSData *)currentPNG {
    NSData *png = [_pb dataForType:NSPasteboardTypePNG];
    if (png) return png;
    NSData *tiff = [_pb dataForType:NSPasteboardTypeTIFF];
    if (!tiff || tiff.length > SELKIES_CLIP_MAX_PNG) return nil;
    NSBitmapImageRep *rep = [NSBitmapImageRep imageRepWithData:tiff];
    return rep ? [rep representationUsingType:NSBitmapImageFileTypePNG properties:@{}] : nil;
}

- (int)poll {
    NSInteger cc = _pb.changeCount;
    if (cc == _lastChangeCount) return 0;
    _lastChangeCount = cc;
    int sent = 0;
    @autoreleasepool {
        NSString *s = [_pb stringForType:NSPasteboardTypeString];
        NSData *text = s ? [s dataUsingEncoding:NSUTF8StringEncoding] : nil;
        uint64_t th = 0;
        if (text && text.length > 0 && text.length <= SELKIES_CLIP_MAX_TEXT) {
            th = clip_fnv1a64(text.bytes, text.length);
            if (th != _textHash) sent += [self sendType:SELKIES_CLIP_MSG_TEXT data:text];
        }
        _textHash = th;

        NSData *png = [self currentPNG];
        uint64_t ph = 0;
        if (png && png.length > 0 && png.length <= SELKIES_CLIP_MAX_PNG) {
            ph = clip_fnv1a64(png.bytes, png.length);
            if (ph != _pngHash) sent += [self sendType:SELKIES_CLIP_MSG_PNG data:png];
        }
        _pngHash = ph;
    }
    return sent;
}

- (void)startPollingEveryMs:(uint32_t)intervalMs {
    [self stop];
    _timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, _queue);
    uint64_t ns = (uint64_t)(intervalMs ? intervalMs : 250) * NSEC_PER_MSEC;
    dispatch_source_set_timer(_timer, dispatch_time(DISPATCH_TIME_NOW, (int64_t)ns), ns, ns / 10);
    __weak SelkiesClipboard *weakSelf = self;
    dispatch_source_set_event_handler(_timer, ^{
      [weakSelf poll];
    });
    dispatch_resume(_timer);
}

- (void)stop {
    if (_timer) dispatch_source_cancel(_timer);
    _timer = nil;
}

- (dispatch_queue_t)dispatchQueue {
    return _queue;
}

- (BOOL)applyRemoteText:(const uint8_t *)utf8 length:(size_t)len {
    if (len > SELKIES_CLIP_MAX_TEXT) return NO;
    NSString *s = [[NSString alloc] initWithBytes:utf8 length:len encoding:NSUTF8StringEncoding];
    if (!s) return NO;
    [_pb clearContents];
    BOOL ok = [_pb setString:s forType:NSPasteboardTypeString];
    _lastChangeCount = _pb.changeCount;
    _textHash = ok ? clip_fnv1a64(utf8, len) : 0;
    _pngHash = 0;
    return ok;
}

- (BOOL)applyRemotePNG:(const uint8_t *)png length:(size_t)len {
    static const uint8_t sig[8] = {0x89, 'P', 'N', 'G', 0x0D, 0x0A, 0x1A, 0x0A};
    if (len < 8 || len > SELKIES_CLIP_MAX_PNG || memcmp(png, sig, 8) != 0) return NO;
    NSData *d = [NSData dataWithBytes:png length:len];
    [_pb clearContents];
    BOOL ok = [_pb setData:d forType:NSPasteboardTypePNG];
    _lastChangeCount = _pb.changeCount;
    _pngHash = ok ? clip_fnv1a64(png, len) : 0;
    _textHash = 0;
    return ok;
}

@end
