// SPDX-License-Identifier: Apache-2.0
//
// display.m - CGVirtualDisplay manager.

#import "display.h"

#import "logging.h"

#define SELKIES_VENDOR_ID 0x5E1Cu
#define SELKIES_PRODUCT_BASE 0x1000u
#define SELKIES_SERIAL_BASE 0x5E1C0001u
#define SELKIES_MAX_CONSOLES 2

static Class SKClass(NSString *name) { return NSClassFromString(name); }

@implementation SelkiesVirtualDisplayManager {
    dispatch_queue_t _queue;
    CGVirtualDisplay *_displays[SELKIES_MAX_CONSOLES];
    SelkiesDisplayConfig _cfg[SELKIES_MAX_CONSOLES];
    uint32_t _maxPixW[SELKIES_MAX_CONSOLES];
    uint32_t _maxPixH[SELKIES_MAX_CONSOLES];
}

+ (BOOL)probe:(NSMutableString *)report {
    struct {
        NSString *cls;
        SEL sels[8];
        int nsel;
    } checks[] = {
        {@"CGVirtualDisplayDescriptor",
         {@selector(setQueue:), @selector(setName:), @selector(setMaxPixelsWide:), @selector(setMaxPixelsHigh:),
          @selector(setSizeInMillimeters:), @selector(setSerialNum:), @selector(setVendorID:),
          @selector(setTerminationHandler:)},
         8},
        {@"CGVirtualDisplayMode", {@selector(initWithWidth:height:refreshRate:), @selector(refreshRate)}, 2},
        {@"CGVirtualDisplaySettings", {@selector(setModes:), @selector(setHiDPI:)}, 2},
        {@"CGVirtualDisplay", {@selector(initWithDescriptor:), @selector(applySettings:), @selector(displayID)}, 3},
    };
    BOOL ok = YES;
    for (size_t i = 0; i < sizeof checks / sizeof checks[0]; i++) {
        Class c = SKClass(checks[i].cls);
        if (!c) {
            [report appendFormat:@"  [MISS] class %@\n", checks[i].cls];
            ok = NO;
            continue;
        }
        int missing = 0;
        for (int s = 0; s < checks[i].nsel; s++) {
            if (![c instancesRespondToSelector:checks[i].sels[s]]) {
                [report appendFormat:@"  [MISS] -[%@ %@]\n", checks[i].cls, NSStringFromSelector(checks[i].sels[s])];
                missing++;
            }
        }
        if (missing) ok = NO;
        [report appendFormat:@"  [%@] class %@ (%d/%d selectors)\n", missing ? @"PART" : @" OK ", checks[i].cls,
                             checks[i].nsel - missing, checks[i].nsel];
    }
    return ok;
}

- (instancetype)initWithQueue:(dispatch_queue_t)queue {
    if ((self = [super init])) {
        _queue = queue;
    }
    return self;
}

static uint32_t clampFps(uint32_t fps) { return fps < 1 ? 60 : (fps > 120 ? 120 : fps); }

- (CGVirtualDisplaySettings *)settingsFor:(SelkiesDisplayConfig)cfg {
    Class settingsCls = SKClass(@"CGVirtualDisplaySettings");
    Class modeCls = SKClass(@"CGVirtualDisplayMode");
    if (!settingsCls || !modeCls) return nil;
    CGVirtualDisplaySettings *settings = [[settingsCls alloc] init];
    settings.hiDPI = cfg.hidpi ? 1 : 0;
    NSMutableArray<CGVirtualDisplayMode *> *modes = [NSMutableArray array];
    uint32_t fps = clampFps(cfg.fps);
    // Preferred mode first, then 60 Hz fallback so WindowServer always has a sane mode.
    [modes addObject:[[modeCls alloc] initWithWidth:cfg.width height:cfg.height refreshRate:(double)fps]];
    if (fps != 60) [modes addObject:[[modeCls alloc] initWithWidth:cfg.width height:cfg.height refreshRate:60.0]];
    settings.modes = modes;
    return settings;
}

- (BOOL)createConsole:(uint8_t)idx config:(SelkiesDisplayConfig)cfg error:(NSString **)err {
    if (idx >= SELKIES_MAX_CONSOLES) {
        if (err) *err = @"console_idx out of range";
        return NO;
    }
    Class descCls = SKClass(@"CGVirtualDisplayDescriptor");
    Class dispCls = SKClass(@"CGVirtualDisplay");
    if (!descCls || !dispCls) {
        if (err) *err = @"CGVirtualDisplay private API unavailable";
        return NO;
    }
    if (cfg.width < 320 || cfg.height < 200 || cfg.width > 8192 || cfg.height > 8192) {
        if (err) *err = @"invalid display size";
        return NO;
    }
    cfg.fps = clampFps(cfg.fps);
    _displays[idx] = nil;  // release a previous instance first (removes it from WindowServer)

    uint32_t scale = cfg.hidpi ? 2 : 1;
    // Reserve headroom so typical live resizes do not need a re-create.
    uint32_t maxW = MAX(cfg.width, 3840u) * scale;
    uint32_t maxH = MAX(cfg.height, 2160u) * scale;

    CGVirtualDisplayDescriptor *desc = [[descCls alloc] init];
    desc.queue = _queue;
    desc.name = idx == 0 ? @"Selkies Display" : @"Selkies Display 2";
    desc.maxPixelsWide = maxW;
    desc.maxPixelsHigh = maxH;
    // ~110 PPI physical size for the logical resolution (HiDPI => ~220 PPI backing).
    desc.sizeInMillimeters = CGSizeMake(25.4 * cfg.width / 110.0, 25.4 * cfg.height / 110.0);
    desc.vendorID = SELKIES_VENDOR_ID;
    desc.productID = SELKIES_PRODUCT_BASE + idx;
    desc.serialNum = SELKIES_SERIAL_BASE + idx;  // distinct per console => distinct display identity
    desc.terminationHandler = ^(id _Nullable unused, CGVirtualDisplay *_Nullable d) {
      (void)unused;
      selkies_log("selkies: virtual display %u terminated\n", d ? d.displayID : 0);
    };

    CGVirtualDisplay *display = [[dispCls alloc] initWithDescriptor:desc];
    if (!display || display.displayID == 0) {
        if (err) *err = @"CGVirtualDisplay initWithDescriptor failed";
        return NO;
    }
    CGVirtualDisplaySettings *settings = [self settingsFor:cfg];
    if (!settings || ![display applySettings:settings]) {
        if (err) *err = @"CGVirtualDisplay applySettings failed";
        return NO;
    }
    _displays[idx] = display;
    _cfg[idx] = cfg;
    _maxPixW[idx] = maxW;
    _maxPixH[idx] = maxH;
    selkies_log("selkies: console %u -> virtual display %u (%ux%u @%u Hz%s)\n", idx, display.displayID, cfg.width,
                cfg.height, cfg.fps, cfg.hidpi ? ", HiDPI" : "");
    return YES;
}

- (BOOL)resizeConsole:(uint8_t)idx width:(uint32_t)w height:(uint32_t)h {
    if (idx >= SELKIES_MAX_CONSOLES || !_displays[idx]) return NO;
    SelkiesDisplayConfig cfg = _cfg[idx];
    if (cfg.width == w && cfg.height == h) return YES;
    cfg.width = w;
    cfg.height = h;
    uint32_t scale = cfg.hidpi ? 2 : 1;
    if (w * scale > _maxPixW[idx] || h * scale > _maxPixH[idx]) {
        NSString *err = nil;
        BOOL ok = [self createConsole:idx config:cfg error:&err];
        if (!ok) selkies_log("selkies: resize re-create failed: %s\n", err.UTF8String);
        return ok;
    }
    CGVirtualDisplaySettings *settings = [self settingsFor:cfg];
    if (!settings || ![_displays[idx] applySettings:settings]) return NO;
    _cfg[idx] = cfg;
    return YES;
}

- (CGDirectDisplayID)displayIDForConsole:(uint8_t)idx {
    return idx < SELKIES_MAX_CONSOLES && _displays[idx] ? _displays[idx].displayID : kCGNullDirectDisplay;
}

- (CGSize)pixelSizeForConsole:(uint8_t)idx {
    if (idx >= SELKIES_MAX_CONSOLES || !_displays[idx]) return CGSizeZero;
    uint32_t s = _cfg[idx].hidpi ? 2 : 1;
    return CGSizeMake(_cfg[idx].width * s, _cfg[idx].height * s);
}

- (SelkiesDisplayConfig)configForConsole:(uint8_t)idx {
    SelkiesDisplayConfig z = {0, 0, 0, NO};
    return idx < SELKIES_MAX_CONSOLES ? _cfg[idx] : z;
}

- (void)destroyAll {
    for (int i = 0; i < SELKIES_MAX_CONSOLES; i++) _displays[i] = nil;
}

@end
