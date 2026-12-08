// SPDX-License-Identifier: Apache-2.0
//
// clipboard.h - bidirectional NSPasteboard bridge (UTF-8 text <-> msg_type 3,
// PNG image <-> msg_type 4) with changeCount + payload-hash echo suppression.

#ifndef SELKIES_CLIPBOARD_H
#define SELKIES_CLIPBOARD_H

#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>

#include "sqff.h"

NS_ASSUME_NONNULL_BEGIN

#define SELKIES_CLIP_MAX_TEXT (16u * 1024u * 1024u)
#define SELKIES_CLIP_MAX_PNG (64u * 1024u * 1024u)

@interface SelkiesClipboard : NSObject

+ (BOOL)probe:(NSMutableString *)report;

// `pasteboard` is usually +generalPasteboard; tests inject a uniquely named one.
- (instancetype)initWithPasteboard:(NSPasteboard *)pasteboard sink:(sqff_sink_t)sink;

// Inspect the pasteboard once; sends local changes to the sink.
// Returns the number of messages sent (0 when nothing new / echo suppressed).
- (int)poll;
// Start periodic polling on the main queue (interval in milliseconds).
- (void)startPollingEveryMs:(uint32_t)intervalMs;
- (void)stop;

// Apply sidecar-originated content. Must be called on the main thread.
// The resulting pasteboard change will NOT be echoed back to the sink.
- (BOOL)applyRemoteText:(const uint8_t *)utf8 length:(size_t)len;
- (BOOL)applyRemotePNG:(const uint8_t *)png length:(size_t)len;

@end

NS_ASSUME_NONNULL_END

#endif  // SELKIES_CLIPBOARD_H
