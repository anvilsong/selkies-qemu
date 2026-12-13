// SPDX-License-Identifier: Apache-2.0
//
// capture.m - ScreenCaptureKit capture pipeline.

#import "capture.h"

#import "logging.h"

#import <CoreAudio/CoreAudio.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

#include <dlfcn.h>
#include <math.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>

size_t selkies_f32_to_s16_stereo(const float *left, const float *right, size_t step, size_t frames, int16_t *out) {
    for (size_t i = 0; i < frames; i++) {
        float s[2] = {left[i * step], right[i * step]};
        for (int c = 0; c < 2; c++) {
            float v = s[c] * 32768.0f;
            long q = isnan(v) ? 0 : lrintf(v);
            if (q > 32767) q = 32767;
            if (q < -32768) q = -32768;
            out[i * 2 + c] = (int16_t)q;
        }
    }
    return frames;
}

@interface SelkiesCapture () <SCStreamOutput, SCStreamDelegate>
@end

@implementation SelkiesCapture {
    uint8_t _console;
    sqff_sink_t _sink;
    uint32_t _fps;
    BOOL _audio;
    sqsh_t *_shm;

    SCStream *_stream;
    dispatch_queue_t _videoQueue;
    dispatch_queue_t _audioQueue;
    uint32_t _width, _height;
    CGDirectDisplayID _displayID;
    uint32_t _recoveryAttempts;

    // Video encoder state (touched only on _videoQueue).
    sqff_tile_encoder_t _enc;
    uint8_t *_prev;
    size_t _prevCap;
    uint32_t _prevW, _prevH, _prevStride;
    uint32_t _videoSeq;
    _Atomic int _forceKey;
    uint64_t _videoEncodeErrors;

    // Audio state (touched only on _audioQueue).
    int16_t *_pcm;
    size_t _pcmCap;
    uint32_t _audioSeq;
}

+ (BOOL)processTapAvailable {
    if (@available(macOS 14.2, *)) {
        // Symbol lookup only: we never create a tap here (that would require
        // the audio-capture TCC permission).
        return dlsym(RTLD_DEFAULT, "AudioHardwareCreateProcessTap") != NULL &&
               NSClassFromString(@"CATapDescription") != nil;
    }
    return NO;
}

+ (BOOL)probe:(NSMutableString *)report {
    BOOL ok = YES;
    NSArray<NSString *> *classes = @[ @"SCStream", @"SCStreamConfiguration", @"SCContentFilter", @"SCShareableContent" ];
    for (NSString *name in classes) {
        BOOL have = NSClassFromString(name) != nil;
        ok = ok && have;
        [report appendFormat:@"  [%@] class %@\n", have ? @" OK " : @"MISS", name];
    }
    Class cfg = NSClassFromString(@"SCStreamConfiguration");
    SEL sels[] = {@selector(setMinimumFrameInterval:), @selector(setPixelFormat:), @selector(setQueueDepth:),
                  @selector(setCapturesAudio:), @selector(setSampleRate:), @selector(setChannelCount:)};
    int have = 0;
    for (size_t i = 0; i < sizeof sels / sizeof sels[0]; i++)
        if ([cfg instancesRespondToSelector:sels[i]]) have++;
    if (have != (int)(sizeof sels / sizeof sels[0])) ok = NO;
    [report appendFormat:@"  [%@] SCStreamConfiguration video+audio selectors (%d/%zu)\n", ok ? @" OK " : @"MISS", have,
                         sizeof sels / sizeof sels[0]];
    BOOL streamSel = [NSClassFromString(@"SCStream") instancesRespondToSelector:@selector(addStreamOutput:type:sampleHandlerQueue:error:)];
    ok = ok && streamSel;
    [report appendFormat:@"  [%@] -[SCStream addStreamOutput:type:sampleHandlerQueue:error:]\n", streamSel ? @" OK " : @"MISS"];
    BOOL tap = [self processTapAvailable];
    [report appendFormat:@"  [%@] AudioHardwareCreateProcessTap (macOS 14.2+, optional)\n", tap ? @" OK " : @"N/A "];
    return ok;
}

- (instancetype)initWithConsole:(uint8_t)consoleIdx
                           sink:(sqff_sink_t)sink
                            fps:(uint32_t)fps
                   captureAudio:(BOOL)captureAudio
                            shm:(sqsh_t *)shm {
    if ((self = [super init])) {
        _console = consoleIdx;
        _sink = sink;
        _fps = fps < 1 ? 60 : (fps > 120 ? 120 : fps);
        _audio = captureAudio;
        _shm = shm;
        atomic_store(&_forceKey, 1);
        _displayID = kCGNullDirectDisplay;
        _videoQueue = dispatch_queue_create("selkies.capture.video", DISPATCH_QUEUE_SERIAL);
        _audioQueue = dispatch_queue_create("selkies.capture.audio", DISPATCH_QUEUE_SERIAL);
        if (sqff_tile_encoder_init(&_enc) != 0) return nil;
    }
    return self;
}

- (void)dealloc {
    sqff_tile_encoder_free(&_enc);
    free(_prev);
    free(_pcm);
}

- (SCStreamConfiguration *)configurationFor:(uint32_t)w height:(uint32_t)h {
    SCStreamConfiguration *c = [[SCStreamConfiguration alloc] init];
    c.width = w;
    c.height = h;
    c.minimumFrameInterval = CMTimeMake(1, (int32_t)_fps);
    c.pixelFormat = kCVPixelFormatType_32BGRA;
    c.queueDepth = 3;
    c.showsCursor = YES;
    c.capturesAudio = _audio;
    c.sampleRate = 48000;
    c.channelCount = 2;
    c.excludesCurrentProcessAudio = YES;
    return c;
}

- (void)startWithDisplayID:(CGDirectDisplayID)displayID
                pixelWidth:(uint32_t)width
               pixelHeight:(uint32_t)height
                completion:(void (^)(NSError *))completion {
    [_stream stopCaptureWithCompletionHandler:nil];
    _stream = nil;
    _displayID = displayID;
    _width = width;
    _height = height;
    _recoveryAttempts = 0;
    atomic_store(&_forceKey, 1);
    [self startCurrentDisplayWithCompletion:completion];
}

- (void)startCurrentDisplayWithCompletion:(void (^)(NSError *))completion {
    __weak SelkiesCapture *weakSelf = self;
    CGDirectDisplayID displayID = _displayID;
    [SCShareableContent getShareableContentWithCompletionHandler:^(SCShareableContent *content, NSError *error) {
      SelkiesCapture *strongSelf = weakSelf;
      if (!strongSelf) return;
      if (error || !content) {
          if (completion) completion(error);
          return;
      }
      SCDisplay *target = nil;
      for (SCDisplay *d in content.displays)
          if (d.displayID == displayID) target = d;
      if (!target) {
          if (completion)
              completion([NSError errorWithDomain:@"selkies" code:1 userInfo:@{NSLocalizedDescriptionKey : @"requested display is unavailable"}]);
          return;
      }
      [strongSelf startStreamOn:target completion:completion];
    }];
}

- (void)startStreamOn:(SCDisplay *)display completion:(void (^)(NSError *))completion {
    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
    SCStreamConfiguration *cfg = [self configurationFor:_width height:_height];
    SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:self];
    NSError *err = nil;
    if (![stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:_videoQueue error:&err]) {
        if (completion) completion(err);
        return;
    }
    if (_audio && ![stream addStreamOutput:self type:SCStreamOutputTypeAudio sampleHandlerQueue:_audioQueue error:&err]) {
        selkies_log("selkies: audio output unavailable: %s\n", err.description.UTF8String);
    }
    _stream = stream;
    [stream startCaptureWithCompletionHandler:^(NSError *startErr) {
      if (completion) completion(startErr);
    }];
}

- (void)updatePixelWidth:(uint32_t)width pixelHeight:(uint32_t)height {
    _width = width;
    _height = height;
    atomic_store(&_forceKey, 1);
    [_stream updateConfiguration:[self configurationFor:width height:height]
               completionHandler:^(NSError *err) {
                 if (err) selkies_log("selkies: capture reconfigure failed: %s\n", err.description.UTF8String);
               }];
}

- (void)requestKeyframe {
    atomic_store(&_forceKey, 1);
}

- (void)stop {
    _displayID = kCGNullDirectDisplay;
    [_stream stopCaptureWithCompletionHandler:nil];
    _stream = nil;
}

// ---- SCStreamDelegate ----

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    __weak SelkiesCapture *weakSelf = self;
    dispatch_async(dispatch_get_main_queue(), ^{
      [weakSelf recoverStream:stream error:error];
    });
}

- (void)recoverStream:(SCStream *)stream error:(NSError *)error {
    if (stream && stream != _stream) return;
    BOOL permission = [error.domain isEqualToString:SCStreamErrorDomain] && error.code == -3801;
    selkies_log("selkies: capture %u stream stopped: %s\n", _console, error.description.UTF8String);
    _stream = nil;
    if (permission) {
        if (self.permissionHandler) self.permissionHandler(error);
        return;
    }
    if (_displayID == kCGNullDirectDisplay) return;
    if (_recoveryAttempts >= 3) {
        selkies_log("selkies: capture %u recovery stopped after three attempts\n", _console);
        return;
    }
    uint32_t attempt = ++_recoveryAttempts;
    int64_t delay = (int64_t)(1u << (attempt - 1)) * NSEC_PER_SEC;
    selkies_log("selkies: capture %u recovery attempt %u/3\n", _console, attempt);
    __weak SelkiesCapture *weakSelf = self;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, delay), dispatch_get_main_queue(), ^{
      SelkiesCapture *strongSelf = weakSelf;
      if (!strongSelf || strongSelf->_displayID == kCGNullDirectDisplay) return;
      [strongSelf startCurrentDisplayWithCompletion:^(NSError *startError) {
        if (!startError) return;
        dispatch_async(dispatch_get_main_queue(), ^{
          [weakSelf recoverStream:nil error:startError];
        });
      }];
    });
}

// ---- SCStreamOutput ----

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sb ofType:(SCStreamOutputType)type {
    if (!CMSampleBufferIsValid(sb)) return;
    if (type == SCStreamOutputTypeScreen)
        [self handleVideo:sb];
    else if (type == SCStreamOutputTypeAudio)
        [self handleAudio:sb];
}

- (void)handleVideo:(CMSampleBufferRef)sb {
    CFArrayRef atts = CMSampleBufferGetSampleAttachmentsArray(sb, false);
    if (atts && CFArrayGetCount(atts) > 0) {
        NSDictionary *a = (__bridge NSDictionary *)CFArrayGetValueAtIndex(atts, 0);
        NSNumber *status = a[SCStreamFrameInfoStatus];
        if (status && status.integerValue != SCFrameStatusComplete) return;  // idle/blank: nothing changed
    }
    CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(sb);
    if (!pb || CVPixelBufferGetPixelFormatType(pb) != kCVPixelFormatType_32BGRA) return;
    if (CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return;
    const uint8_t *base = (const uint8_t *)CVPixelBufferGetBaseAddress(pb);
    uint32_t w = (uint32_t)CVPixelBufferGetWidth(pb);
    uint32_t h = (uint32_t)CVPixelBufferGetHeight(pb);
    uint32_t bpr = (uint32_t)CVPixelBufferGetBytesPerRow(pb);

    if (_shm && sqsh_publish(_shm, base, w, h, bpr, SQFF_FLAG_KEYFRAME) >= 0) {
        CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
        return;
    }

    size_t need = (size_t)bpr * h;
    int key = atomic_exchange(&_forceKey, 0);
    if (w != _prevW || h != _prevH || bpr != _prevStride || !_prev) {
        if (_prevCap < need) {
            free(_prev);
            _prev = (uint8_t *)malloc(need);
            _prevCap = _prev ? need : 0;
        }
        _prevW = w;
        _prevH = h;
        _prevStride = bpr;
        key = 1;
    }
    int dirty = -1;
    sqff_hdr_t hdr;
    if (_prev) {
        dirty = sqff_diff_encode_tiles(&_enc, base, key ? NULL : _prev, w, h, bpr, _console, _videoSeq, key, &hdr);
        if (dirty > 0) memcpy(_prev, base, need);
    }
    CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);

    if (dirty < 0) {
        atomic_store(&_forceKey, 1);
        if ((_videoEncodeErrors++ % 120) == 0)
            selkies_log("selkies: capture %u dropped an oversized or unencodable frame (%ux%u, payload cap %u MiB)\n",
                        _console, w, h, SQFF_MAX_FRAME_PAYLOAD / (1024u * 1024u));
        return;
    }
    if (dirty > 0) {
        _videoSeq++;
        if (!_sink.fn || _sink.fn(_sink.ctx, &hdr, _enc.payload.data) != 0)
            atomic_store(&_forceKey, 1);  // link down: resync with a keyframe later
    }
}

- (void)handleAudio:(CMSampleBufferRef)sb {
    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sb);
    const AudioStreamBasicDescription *asbd = fmt ? CMAudioFormatDescriptionGetStreamBasicDescription(fmt) : NULL;
    if (!asbd || asbd->mFormatID != kAudioFormatLinearPCM || !(asbd->mFormatFlags & kAudioFormatFlagIsFloat) ||
        asbd->mBitsPerChannel != 32)
        return;
    size_t ablSize = 0;
    if (CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sb, &ablSize, NULL, 0, NULL, NULL, 0, NULL) != noErr ||
        ablSize == 0)
        return;
    AudioBufferList *abl = (AudioBufferList *)malloc(ablSize);
    if (!abl) return;
    CMBlockBufferRef block = NULL;
    if (CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sb, NULL, abl, ablSize, NULL, NULL, kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, &block) == noErr) {
        size_t frames = (size_t)CMSampleBufferGetNumSamples(sb);
        if (_pcmCap < frames * 2) {
            free(_pcm);
            _pcm = (int16_t *)malloc(frames * 2 * sizeof(int16_t));
            _pcmCap = _pcm ? frames * 2 : 0;
        }
        BOOL nonInterleaved = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
        const float *l = NULL, *r = NULL;
        size_t step = 1;
        if (nonInterleaved && abl->mNumberBuffers >= 1) {
            l = (const float *)abl->mBuffers[0].mData;
            r = abl->mNumberBuffers >= 2 ? (const float *)abl->mBuffers[1].mData : l;
            size_t avail = abl->mBuffers[0].mDataByteSize / sizeof(float);
            if (abl->mNumberBuffers >= 2) avail = MIN(avail, abl->mBuffers[1].mDataByteSize / sizeof(float));
            frames = MIN(frames, avail);
        } else if (abl->mNumberBuffers >= 1) {
            size_t ch = MAX(abl->mBuffers[0].mNumberChannels, 1u);
            l = (const float *)abl->mBuffers[0].mData;
            r = ch >= 2 ? l + 1 : l;
            step = ch;
            frames = MIN(frames, abl->mBuffers[0].mDataByteSize / (sizeof(float) * ch));
        }
        if (l && _pcm && frames) {
            selkies_f32_to_s16_stereo(l, r, step, frames, _pcm);
            sqff_hdr_t hdr = sqff_hdr_make(SQFF_MSG_AUDIO_OUT_PCM48K, _console, _audioSeq++);
            hdr.payload_len = (uint32_t)(frames * 4);
            _sink.fn(_sink.ctx, &hdr, _pcm);
        }
    }
    if (block) CFRelease(block);
    free(abl);
}

@end
