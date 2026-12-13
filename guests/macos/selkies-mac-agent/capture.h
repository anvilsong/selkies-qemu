// SPDX-License-Identifier: Apache-2.0
//
// capture.h - ScreenCaptureKit video (up to 120 FPS) + 48 kHz stereo audio capture.
// Video => SQFF FrameLz4Tiles/FrameRawBGRA (or SQSH shared memory),
// audio => SQFF AudioOutPcm48k (s16le stereo).

#ifndef SELKIES_CAPTURE_H
#define SELKIES_CAPTURE_H

#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>

#include "sqff.h"

NS_ASSUME_NONNULL_BEGIN

// Convert float32 samples to interleaved s16le stereo.
// `left`/`right` point at the first sample of each channel; `step` is the
// distance (in floats) between consecutive frames (1 = planar, N = interleaved
// with N channels). Pass right == left for mono sources. Returns frames written.
size_t selkies_f32_to_s16_stereo(const float *left, const float *right, size_t step, size_t frames, int16_t *out);

@interface SelkiesCapture : NSObject

@property(nonatomic, copy, nullable) void (^permissionHandler)(NSError *error);

// Runtime introspection only. Never starts a stream, never enumerates
// shareable content, never triggers the Screen Recording / audio TCC prompt.
+ (BOOL)probe:(NSMutableString *)report;
// YES when AudioHardwareCreateProcessTap (macOS 14.2+) is available at runtime.
+ (BOOL)processTapAvailable;

- (instancetype)initWithConsole:(uint8_t)consoleIdx
                           sink:(sqff_sink_t)sink
                            fps:(uint32_t)fps
                   captureAudio:(BOOL)captureAudio
                            shm:(nullable sqsh_t *)shm;

// Start capturing `displayID` at the given pixel size (asynchronous). Reusing
// this method after virtual-display recreation refreshes the SCContentFilter.
- (void)startWithDisplayID:(CGDirectDisplayID)displayID
                pixelWidth:(uint32_t)width
               pixelHeight:(uint32_t)height
                completion:(void (^_Nullable)(NSError *_Nullable error))completion;
// Live reconfigure after a ResizeCmd.
- (void)updatePixelWidth:(uint32_t)width pixelHeight:(uint32_t)height;
// Next frame is sent as a full keyframe (e.g. after a reconnect).
- (void)requestKeyframe;
- (void)stop;

@end

NS_ASSUME_NONNULL_END

#endif  // SELKIES_CAPTURE_H
