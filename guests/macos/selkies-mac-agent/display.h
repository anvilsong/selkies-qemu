// SPDX-License-Identifier: Apache-2.0
//
// display.h - CGVirtualDisplay manager (60-120 Hz, HiDPI, live resize, 2nd screen).
//
// CGVirtualDisplay is a private CoreGraphics API present since macOS 11. The
// classes are resolved at runtime via NSClassFromString so the agent never
// hard-links private symbols and degrades gracefully if Apple removes them.

#ifndef SELKIES_DISPLAY_H
#define SELKIES_DISPLAY_H

#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>

NS_ASSUME_NONNULL_BEGIN

// ---- Private CoreGraphics declarations (interfaces only, no symbols linked) ----

@class CGVirtualDisplay;

@interface CGVirtualDisplayDescriptor : NSObject
@property(retain, nonatomic, nullable) dispatch_queue_t queue;
@property(retain, nonatomic, nullable) NSString *name;
@property(nonatomic) unsigned int maxPixelsWide;
@property(nonatomic) unsigned int maxPixelsHigh;
@property(nonatomic) CGSize sizeInMillimeters;
@property(nonatomic) unsigned int serialNum;
@property(nonatomic) unsigned int productID;
@property(nonatomic) unsigned int vendorID;
@property(copy, nonatomic, nullable) void (^terminationHandler)(id _Nullable, CGVirtualDisplay *_Nullable);
@end

@interface CGVirtualDisplayMode : NSObject
- (instancetype)initWithWidth:(unsigned int)width height:(unsigned int)height refreshRate:(double)refreshRate;
@property(readonly, nonatomic) unsigned int width;
@property(readonly, nonatomic) unsigned int height;
@property(readonly, nonatomic) double refreshRate;
@end

@interface CGVirtualDisplaySettings : NSObject
@property(retain, nonatomic, nullable) NSArray<CGVirtualDisplayMode *> *modes;
@property(nonatomic) unsigned int hiDPI;
@end

@interface CGVirtualDisplay : NSObject
- (nullable instancetype)initWithDescriptor:(CGVirtualDisplayDescriptor *)descriptor;
- (BOOL)applySettings:(CGVirtualDisplaySettings *)settings;
@property(readonly, nonatomic) unsigned int displayID;
@end

// ---- Manager ----

typedef struct SelkiesDisplayConfig {
    uint32_t width;   // logical width in points (pixels when !hidpi)
    uint32_t height;  // logical height
    uint32_t fps;     // 60..120
    BOOL hidpi;       // backing = 2x logical
} SelkiesDisplayConfig;

@interface SelkiesVirtualDisplayManager : NSObject

// Runtime introspection only: verifies the 4 private classes & selectors.
// NEVER creates a display. Returns YES when everything required is present.
+ (BOOL)probe:(NSMutableString *)report;

- (instancetype)initWithQueue:(dispatch_queue_t)queue;

// Create (or recreate) the display for console 0 (primary) or 1 (secondary).
- (BOOL)createConsole:(uint8_t)consoleIdx config:(SelkiesDisplayConfig)cfg error:(NSString *_Nullable *_Nullable)err;
// Live resize via applySettings:, recreating the display if it exceeds max pixels.
- (BOOL)resizeConsole:(uint8_t)consoleIdx width:(uint32_t)w height:(uint32_t)h;
// CGDirectDisplayID of the virtual display (kCGNullDirectDisplay if none).
- (CGDirectDisplayID)displayIDForConsole:(uint8_t)consoleIdx;
// Current pixel dimensions (2x logical when HiDPI).
- (CGSize)pixelSizeForConsole:(uint8_t)consoleIdx;
- (SelkiesDisplayConfig)configForConsole:(uint8_t)consoleIdx;
- (void)destroyAll;

@end

NS_ASSUME_NONNULL_END

#endif  // SELKIES_DISPLAY_H
