#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <dispatch/dispatch.h>
#import <dlfcn.h>
#import "macos_dirty_tiles.h"
#include <mach/mach_time.h>
#include <math.h>
#include <os/lock.h>
#include <stdint.h>
#include <stdatomic.h>
#include <string.h>
#include <time.h>

typedef struct {
    double x, y, width, height;
    uint16_t pixels_wide, pixels_high;
    uint32_t backing_width, backing_height;
} RCRDisplay;

typedef struct {
    uint64_t displayTime, receivedAt, captured, overwritten;
} RCRCaptureTiming;

enum {
    CaptureBgra,
    CaptureNv12,
    CaptureSrgbBgra,
};

static OSType capture_pixel_format(uint8_t format) {
    return format == CaptureNv12 ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                                 : kCVPixelFormatType_32BGRA;
}

API_AVAILABLE(macos(12.3))
@interface RCRCapture : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    NSCondition *condition;
    dispatch_group_t frameCheck;
    SCStream *stream;
    id activity;
    CVPixelBufferRef latest;
    BOOL framePending;
    BOOL controlPending;
    NSString *statusKey;
    NSString *displayTimeKey;
    RCRCaptureTiming timing;
    BOOL measuring;
    BOOL freshPending;
    BOOL directConnection;
    BOOL fastRelayRequested;
    BOOL separateInputLock;
    os_unfair_lock inputLock;
    CGDirectDisplayID displayID;
    CGRect bounds;
    uint32_t backingWidth, backingHeight, fps;
    uint16_t outputWidth, outputHeight;
    uint64_t captureSequence;
    uint8_t format;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
    NSString *dirtyRectsKey;
    NSMutableData *dirtyStamps;
    BOOL resetDirty;
#endif
    _Atomic(BOOL) stopped;
    BOOL cursorHidden;
}
@end

// Sample AppKit on its main queue without blocking QUIC input.
uint8_t rcr_macos_cursor_shape(void) {
    static atomic_uchar shape;
    static atomic_bool pending;
    if (!atomic_exchange(&pending, true)) {
        dispatch_async(dispatch_get_main_queue(), ^{
            NSCursor *cursor = NSCursor.currentSystemCursor;
            uint8_t next = 0;
            if ([cursor isEqual:NSCursor.IBeamCursor] || [cursor isEqual:NSCursor.IBeamCursorForVerticalLayout]) next = 1;
            else if ([cursor isEqual:NSCursor.pointingHandCursor]) next = 2;
            else if ([cursor isEqual:NSCursor.crosshairCursor]) next = 3;
            else if ([cursor isEqual:NSCursor.resizeLeftRightCursor] || [cursor isEqual:NSCursor.resizeLeftCursor] || [cursor isEqual:NSCursor.resizeRightCursor]) next = 4;
            else if ([cursor isEqual:NSCursor.resizeUpDownCursor] || [cursor isEqual:NSCursor.resizeUpCursor] || [cursor isEqual:NSCursor.resizeDownCursor]) next = 5;
            else if ([cursor isEqual:NSCursor.openHandCursor] || [cursor isEqual:NSCursor.closedHandCursor]) next = 8;
            else if ([cursor isEqual:NSCursor.operationNotAllowedCursor]) next = 11;
            atomic_store(&shape, next);
            atomic_store(&pending, false);
        });
    }
    return atomic_load(&shape);
}

static os_unfair_lock cursorLock = OS_UNFAIR_LOCK_INIT;
static unsigned cursorUsers;
typedef int (*CursorConnection)(void);
typedef CGError (*CursorConnectionProperty)(int, int, CFStringRef, CFTypeRef);
static CursorConnectionProperty setCursorProperty;
static int cursorConnection;
static BOOL backgroundCursorEnabled;

// Each controlled capture owns one lease. Quartz's hide count only changes
// on the first acquire and the last release, even with concurrent routes.
API_AVAILABLE(macos(12.3))
static bool set_capture_cursor(RCRCapture *capture, BOOL hidden) {
    if (capture->cursorHidden == hidden) return true;
    os_unfair_lock_lock(&cursorLock);
    CGError status = kCGErrorSuccess;
    if (hidden && cursorUsers == 0) {
        // Quartz normally ignores a background process's hide/show request.
        // Enable this capability only for our connection during the lease.
        CursorConnection connection = (CursorConnection)dlsym(RTLD_DEFAULT, "_CGSDefaultConnection");
        setCursorProperty = (CursorConnectionProperty)dlsym(RTLD_DEFAULT, "CGSSetConnectionProperty");
        if (connection && setCursorProperty) {
            cursorConnection = connection();
            backgroundCursorEnabled = (setCursorProperty(cursorConnection, cursorConnection,
                CFSTR("SetsCursorInBackground"), kCFBooleanTrue) == kCGErrorSuccess);
        }
        if (backgroundCursorEnabled || NSRunningApplication.currentApplication.active) {
            status = CGDisplayHideCursor(capture->displayID);
        } else {
            status = kCGErrorCannotComplete;
        }
    } else if (!hidden && cursorUsers == 1) {
        status = CGDisplayShowCursor(capture->displayID);
    }
    if (status == kCGErrorSuccess) {
        capture->cursorHidden = hidden;
        if (hidden) cursorUsers++;
        else cursorUsers--;
    }
    if (cursorUsers == 0 && backgroundCursorEnabled) {
        setCursorProperty(cursorConnection, cursorConnection,
                          CFSTR("SetsCursorInBackground"), kCFBooleanFalse);
        backgroundCursorEnabled = NO;
    }
    os_unfair_lock_unlock(&cursorLock);
    return status == kCGErrorSuccess;
}

static void revoke_capture(RCRCapture *capture) API_AVAILABLE(macos(12.3));

// The caller holds condition, or owns the capture during deallocation.
API_AVAILABLE(macos(12.3))
static void clear_frame(RCRCapture *capture) {
    if (capture->latest) {
        CVPixelBufferRelease(capture->latest);
        capture->latest = NULL;
    }
    capture->framePending = NO;
    capture->freshPending = NO;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
    capture->resetDirty = YES;
#endif
}

#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
static void stamp_rect(uint64_t *stamps, uint64_t sequence, CGRect rect, CGRect bounds, size_t columns) {
    rect = CGRectIntegral(CGRectIntersection(rect, bounds));
    if (CGRectIsEmpty(rect)) return;
    const size_t left = (size_t)CGRectGetMinX(rect) / RCRDirtyWidth;
    const size_t right = ((size_t)CGRectGetMaxX(rect) - 1) / RCRDirtyWidth;
    const size_t top = (size_t)CGRectGetMinY(rect) / RCRDirtyHeight;
    const size_t bottom = ((size_t)CGRectGetMaxY(rect) - 1) / RCRDirtyHeight;
    for (size_t y = top; y <= bottom; ++y)
        for (size_t x = left; x <= right; ++x)
            stamps[1 + y * columns + x] = sequence;
}

// Stamps remember changes in every capture, including frames overwritten
// before the video thread reads them. Publish a copy with each surface.
API_AVAILABLE(macos(12.3))
static void publish_dirty_tiles(RCRCapture *capture, CVPixelBufferRef buffer, NSArray *rects) {
    if (!capture->dirtyRectsKey || capture->format != CaptureSrgbBgra) return;
    const size_t width = capture->outputWidth, height = capture->outputHeight;
    const size_t count = rcr_dirty_tile_count(width, height);
    if (count > RCRMaxDirtyTiles) return;
    const size_t length = (count + 1) * sizeof(uint64_t);
    if (capture->dirtyStamps.length != length) {
        capture->dirtyStamps = [NSMutableData dataWithLength:length];
        capture->resetDirty = YES;
    }
    uint64_t *stamps = capture->dirtyStamps.mutableBytes;
    if (!stamps) return;

    const uint64_t sequence = capture->captureSequence;
    const size_t columns = (width + RCRDirtyWidth - 1) / RCRDirtyWidth;
    const CGRect bounds = CGRectMake(0, 0, width, height);
    BOOL valid = rects && !capture->resetDirty && sequence > 1;
    for (id value in valid ? rects : @[]) {
        CGRect rect = CGRectNull;
        if ([value isKindOfClass:NSDictionary.class]) {
            valid = CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)value, &rect);
        } else if ([value isKindOfClass:NSValue.class] && !strcmp([value objCType], @encode(CGRect))) {
            rect = [value rectValue];
        } else {
            valid = NO;
        }
        if (!valid || !isfinite(rect.origin.x) || !isfinite(rect.origin.y) ||
            !isfinite(rect.size.width) || !isfinite(rect.size.height)) {
            valid = NO;
            break;
        }
        stamp_rect(stamps, sequence, rect, bounds, columns);
    }
    if (!valid)
        for (size_t i = 1; i <= count; ++i) stamps[i] = sequence;
    stamps[0] = sequence;
    capture->resetDirty = NO;
    NSData *snapshot = [capture->dirtyStamps copy];
    if (snapshot)
        CVBufferSetAttachment(buffer, RCRDirtyStampKey, (__bridge CFDataRef)snapshot,
                              kCVAttachmentMode_ShouldNotPropagate);
    else
        CVBufferRemoveAttachment(buffer, RCRDirtyStampKey);
}

API_AVAILABLE(macos(12.3))
static void invalidate_dirty_tiles(RCRCapture *capture) {
    if (!capture->dirtyRectsKey) return;
    [capture->condition lock];
    capture->resetDirty = YES;
    [capture->condition unlock];
}
#endif

// The synthetic capture's moving regions are known for every source frame.
void rcr_macos_capture_test_damage(CVPixelBufferRef buffer, uint64_t sequence,
                                   const uint16_t *rects, size_t count) {
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
    const size_t width = CVPixelBufferGetWidth(buffer), height = CVPixelBufferGetHeight(buffer);
    const size_t tiles = rcr_dirty_tile_count(width, height);
    if (tiles > RCRMaxDirtyTiles) return;
    uint64_t stamps[RCRMaxDirtyTiles + 1] = {sequence};
    const CGRect bounds = CGRectMake(0, 0, width, height);
    const size_t columns = (width + RCRDirtyWidth - 1) / RCRDirtyWidth;
    for (size_t i = 0; i < count; ++i) {
        const uint16_t *r = rects + 4 * i;
        stamp_rect(stamps, sequence, CGRectMake(r[0], r[1], r[2], r[3]), bounds, columns);
    }
    CFDataRef snapshot = CFDataCreate(NULL, (const uint8_t *)stamps, (tiles + 1) * sizeof(uint64_t));
    if (snapshot) {
        CVBufferSetAttachment(buffer, RCRDirtyStampKey, snapshot, kCVAttachmentMode_ShouldNotPropagate);
        CFRelease(snapshot);
    } else {
        CVBufferRemoveAttachment(buffer, RCRDirtyStampKey);
    }
#endif
}

@implementation RCRCapture
- (void)dealloc {
    set_capture_cursor(self, NO);
    clear_frame(self);
}

- (void)stream:(SCStream *)sender didStopWithError:(NSError *)error {
    [condition lock];
    revoke_capture(self);
    [condition unlock];
}

- (void)stream:(SCStream *)sender
    didOutputSampleBuffer:(CMSampleBufferRef)sample
    ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeScreen) return;
    if (!CMSampleBufferIsValid(sample)) {
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
        invalidate_dirty_tiles(self);
#endif
        return;
    }
    NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
    NSDictionary *metadata = attachments.firstObject;
    NSNumber *status = metadata[statusKey];
    if (!status || (status.integerValue != SCFrameStatusComplete &&
                    status.integerValue != SCFrameStatusStarted)) {
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
        if (!status || status.integerValue != SCFrameStatusIdle) invalidate_dirty_tiles(self);
#endif
        return;
    }
    CVPixelBufferRef buffer = CMSampleBufferGetImageBuffer(sample);
    if (!buffer) {
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
        invalidate_dirty_tiles(self);
#endif
        return;
    }

    [condition lock];
    if (!stopped && CVPixelBufferGetPixelFormatType(buffer) == capture_pixel_format(format) &&
        CVPixelBufferGetWidth(buffer) == outputWidth &&
        CVPixelBufferGetHeight(buffer) == outputHeight) {
        if (++captureSequence == 0) captureSequence = 1;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
        if (dirtyRectsKey) {
            if (status.integerValue == SCFrameStatusStarted) resetDirty = YES;
            id rects = metadata[dirtyRectsKey];
            publish_dirty_tiles(self, buffer, [rects isKindOfClass:NSArray.class] ? rects : nil);
        }
#endif
        if (measuring) {
            timing.captured++;
            if (freshPending) timing.overwritten++;
            timing.displayTime = [metadata[displayTimeKey] unsignedLongLongValue];
            timing.receivedAt = mach_absolute_time();
            freshPending = YES;
        }
        if (latest) CVPixelBufferRelease(latest);
        latest = CVPixelBufferRetain(buffer);
        framePending = YES;
        [condition signal];
    }
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
    else if (dirtyRectsKey) {
        resetDirty = YES;
    }
#endif
    [condition unlock];
}
@end

bool rcr_macos_capture_available(void) {
    // The Rust release linker omits compiler-rt's __isPlatformVersionAtLeast.
    // Keep the controller usable before ScreenCaptureKit was introduced.
    return [[NSProcessInfo processInfo] isOperatingSystemAtLeastVersion:(NSOperatingSystemVersion){12, 3, 0}];
}

static os_unfair_lock permissionLock = OS_UNFAIR_LOCK_INIT;
static uint64_t lastGrantedAt;

static int preflight_permissions(BOOL reuseForInput) {
    os_unfair_lock_lock(&permissionLock);
    int result = 0;
    uint64_t now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    // The direct input worker can share a recent successful frame check.
    // Video still validates every frame, and Quartz enforces posting access.
    if (!reuseForInput || !lastGrantedAt || now - lastGrantedAt >= 16 * NSEC_PER_MSEC) {
        if (!CGPreflightScreenCaptureAccess()) result = 2;
        else if (!CGPreflightPostEventAccess()) result = 3;
        lastGrantedAt = result == 0 ? clock_gettime_nsec_np(CLOCK_UPTIME_RAW) : 0;
    }
    os_unfair_lock_unlock(&permissionLock);
    return result;
}

static BOOL preflight_post_event(void) {
    os_unfair_lock_lock(&permissionLock);
    BOOL allowed = CGPreflightPostEventAccess();
    if (!allowed) lastGrantedAt = 0;
    os_unfair_lock_unlock(&permissionLock);
    return allowed;
}

int rcr_macos_host_permissions(bool request) {
    if (!rcr_macos_capture_available()) return 1;
    int result = preflight_permissions(NO);
    if (!request || result == 0) return result;
    if (result == 2 && !CGRequestScreenCaptureAccess()) return 2;
    if (!preflight_post_event() && !CGRequestPostEventAccess()) return 3;
    return 0;
}

void rcr_macos_privacy_settings(bool input) {
    dispatch_async(dispatch_get_main_queue(), ^{
        NSString *pane = input ? @"Privacy_Accessibility" : @"Privacy_ScreenCapture";
        NSString *url = [@"x-apple.systempreferences:com.apple.preference.security?" stringByAppendingString:pane];
        [[NSWorkspace sharedWorkspace] openURL:[NSURL URLWithString:url]];
    });
}

// A stream mode is a scaled view of the selected display's backing pixels.
static uint16_t scaled_axis(uint32_t axis, uint32_t backingEdge, uint32_t requestedEdge) {
    uint32_t edge = MIN(backingEdge, requestedEdge);
    return (uint16_t)MAX(2u, ((uint64_t)axis * edge / backingEdge) & ~UINT64_C(1));
}

API_AVAILABLE(macos(12.3))
static SCStreamConfiguration *stream_configuration(uint16_t width, uint16_t height, uint32_t fps,
                                                    uint8_t format, bool systemCadence) {
    Class configClass = NSClassFromString(@"SCStreamConfiguration");
    SCStreamConfiguration *config = [configClass new];
    config.width = width;
    config.height = height;
    config.pixelFormat = capture_pixel_format(format);
    if (format == CaptureNv12) config.colorMatrix = kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
    if (format != CaptureBgra) config.colorSpaceName = kCGColorSpaceSRGB;
    config.minimumFrameInterval = systemCadence ? kCMTimeZero : CMTimeMake(1, (int32_t)fps);
    config.queueDepth = 3;
    config.showsCursor = NO;
    return config;
}

static void *capture_start(RCRDisplay *display, uint32_t longEdge, uint32_t fps,
                           CGWindowID fixtureWindow, pid_t fixtureOwner) {
    if (!display || longEdge < 2 || longEdge > 3840 || !fps || fps > 120) return NULL;
    @autoreleasepool {
        if (rcr_macos_capture_available()) {
            // Keep the existing controller launchable on macOS 12.0–12.2.
            static void *framework;
            static dispatch_once_t load;
            dispatch_once(&load, ^{
                framework = dlopen("/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit",
                                   RTLD_LAZY | RTLD_LOCAL);
            });
            if (!framework) return NULL;
            NSString *__unsafe_unretained *key = (NSString *__unsafe_unretained *)dlsym(framework, "SCStreamFrameInfoStatus");
            if (!key || !*key) return NULL;

            dispatch_semaphore_t enumerated = dispatch_semaphore_create(0);
            __block SCShareableContent *content;
            Class contentClass = NSClassFromString(@"SCShareableContent");
            [contentClass getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:fixtureWindow == 0
                completionHandler:^(SCShareableContent *value, __unused NSError *error) {
                    content = value;
                    dispatch_semaphore_signal(enumerated);
                }];
            if (dispatch_semaphore_wait(enumerated, dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC))) {
                return NULL;
            }

            CGDirectDisplayID displayID = CGMainDisplayID();
            SCDisplay *mainDisplay = nil;
            for (SCDisplay *candidate in content.displays) {
                if (candidate.displayID == displayID) {
                    mainDisplay = candidate;
                    break;
                }
            }
            if (!mainDisplay) return NULL;
            CGRect bounds = CGDisplayBounds(displayID);
            if (CGRectIsEmpty(bounds) || mainDisplay.width < 2 || mainDisplay.height < 2) return NULL;
            // CGDisplayBounds is in points. Capture Retina backing pixels, but
            // keep mouse mapping in points and never upscale the source.
            uint32_t sourceWidth = (uint32_t)mainDisplay.width, sourceHeight = (uint32_t)mainDisplay.height;
            CGDisplayModeRef mode = CGDisplayCopyDisplayMode(displayID);
            if (mode) {
                size_t pw = CGDisplayModeGetPixelWidth(mode), ph = CGDisplayModeGetPixelHeight(mode);
                CGDisplayModeRelease(mode);
                if (pw >= 2 && ph >= 2 && pw <= UINT32_MAX && ph <= UINT32_MAX) {
                    BOOL rotated = (bounds.size.width > bounds.size.height) != (pw > ph);
                    sourceWidth = (uint32_t)(rotated ? ph : pw);
                    sourceHeight = (uint32_t)(rotated ? pw : ph);
                }
            }
            uint32_t backingEdge = MAX(sourceWidth, sourceHeight);
            uint16_t width = scaled_axis(sourceWidth, backingEdge, longEdge);
            uint16_t height = scaled_axis(sourceHeight, backingEdge, longEdge);

            RCRCapture *capture = [RCRCapture new];
            capture->condition = [NSCondition new];
            capture->inputLock = (os_unfair_lock)OS_UNFAIR_LOCK_INIT;
            atomic_init(&capture->stopped, NO);
            capture->displayID = displayID;
            capture->bounds = bounds;
            capture->statusKey = *key;
            NSString *__unsafe_unretained *timeKey = (NSString *__unsafe_unretained *)dlsym(framework, "SCStreamFrameInfoDisplayTime");
            if (timeKey) capture->displayTimeKey = *timeKey;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
            if (getenv("RCR_LATENCY_SCK_DIRTY_TILES")) {
                NSString *__unsafe_unretained *dirtyKey =
                    (NSString *__unsafe_unretained *)dlsym(framework, "SCStreamFrameInfoDirtyRects");
                if (dirtyKey) capture->dirtyRectsKey = *dirtyKey;
            }
#endif
            capture->backingWidth = sourceWidth;
            capture->backingHeight = sourceHeight;
            capture->outputWidth = width;
            capture->outputHeight = height;
            capture->fps = fps;
            Class filterClass = NSClassFromString(@"SCContentFilter");
            SCContentFilter *filter;
            if (fixtureWindow) {
                SCWindow *testWindow = nil;
                for (SCWindow *window in content.windows) {
                    if (window.windowID == fixtureWindow && window.owningApplication.processID == fixtureOwner) {
                        testWindow = window;
                        break;
                    }
                }
                // Never substitute the user's desktop for a missing test fixture.
                if (!testWindow) return NULL;
                filter = [[filterClass alloc] initWithDisplay:mainDisplay includingWindows:@[testWindow]];
            } else {
                filter = [[filterClass alloc] initWithDisplay:mainDisplay excludingWindows:@[]];
            }
            SCStreamConfiguration *config = stream_configuration(width, height, fps, CaptureBgra, false);
            Class streamClass = NSClassFromString(@"SCStream");
            capture->stream = [[streamClass alloc] initWithFilter:filter configuration:config delegate:capture];
            dispatch_queue_t delivery = dispatch_queue_create("com.computerization.rcremote.capture", DISPATCH_QUEUE_SERIAL);
            if (![capture->stream addStreamOutput:capture type:SCStreamOutputTypeScreen
                              sampleHandlerQueue:delivery error:NULL]) return NULL;

            dispatch_semaphore_t started = dispatch_semaphore_create(0);
            __block BOOL ready = NO;
            [capture->stream startCaptureWithCompletionHandler:^(NSError *error) {
                [capture->condition lock];
                ready = error == nil && !capture->stopped;
                BOOL timedOut = capture->stopped;
                dispatch_semaphore_signal(started);
                [capture->condition unlock];
                if (timedOut && !error) [capture->stream stopCaptureWithCompletionHandler:nil];
            }];
            const BOOL signalled = dispatch_semaphore_wait(started, dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC)) == 0;
            [capture->condition lock];
            BOOL usable = signalled && ready && !capture->stopped;
            BOOL alreadyStarted = ready;
            if (!usable) capture->stopped = YES;
            if (usable) {
                capture->activity = [[NSProcessInfo processInfo]
                    beginActivityWithOptions:NSActivityIdleDisplaySleepDisabled | NSActivityIdleSystemSleepDisabled
                    reason:@"RCRemote active screen sharing"];
            }
            [capture->condition unlock];
            if (!usable) {
                if (alreadyStarted) [capture->stream stopCaptureWithCompletionHandler:nil];
                [capture->stream removeStreamOutput:capture type:SCStreamOutputTypeScreen error:NULL];
                return NULL;
            }

            *display = (RCRDisplay){bounds.origin.x, bounds.origin.y, bounds.size.width,
                                    bounds.size.height, width, height, sourceWidth, sourceHeight};
            return (__bridge_retained void *)capture;
        }
        return NULL;
    }
}

API_AVAILABLE(macos(12.3))
static BOOL capture_authorized(RCRCapture *capture, BOOL reuseForInput) {
    int permission = preflight_permissions(reuseForInput);
    if (permission == 2) {
        fprintf(stderr, "[mac-host] capture authorization failed: screen recording\n");
        return NO;
    }
    if (permission == 3) {
        fprintf(stderr, "[mac-host] capture authorization failed: input posting\n");
        return NO;
    }
    if (capture->displayID != CGMainDisplayID() ||
        !CGRectEqualToRect(capture->bounds, CGDisplayBounds(capture->displayID))) {
        fprintf(stderr, "[mac-host] capture authorization failed: display changed\n");
        return NO;
    }
    return YES;
}

// The caller holds condition. A stopped session cannot resume after
// permissions are restored. A new capture must be created instead.
API_AVAILABLE(macos(12.3))
static void revoke_capture(RCRCapture *capture) {
    // The caller owns the frame condition or is tearing down the capture.
    // Wait for a post to finish before revoking. Posting never acquires the
    // frame condition while it owns inputLock.
    if (capture->separateInputLock) os_unfair_lock_lock(&capture->inputLock);
    set_capture_cursor(capture, NO);
    if (!capture->stopped) {
        capture->stopped = YES;
        clear_frame(capture);
        [capture->condition broadcast];
    }
    if (capture->separateInputLock) os_unfair_lock_unlock(&capture->inputLock);
}

API_AVAILABLE(macos(12.3))
void *rcr_macos_capture_start(RCRDisplay *display, uint32_t longEdge, uint32_t fps) {
    return capture_start(display, longEdge, fps, 0, 0);
}

void *rcr_macos_capture_start_test_window(RCRDisplay *display, uint32_t longEdge, uint32_t fps,
                                        CGWindowID fixtureWindow, pid_t fixtureOwner) {
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    return fixtureWindow && fixtureOwner > 0
        ? capture_start(display, longEdge, fps, fixtureWindow, fixtureOwner) : NULL;
#else
    (void)display; (void)longEdge; (void)fps; (void)fixtureWindow; (void)fixtureOwner;
    return NULL;
#endif
}

bool rcr_macos_capture_set_cursor_hidden(void *handle, bool hidden) {
    @autoreleasepool {
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        [capture->condition lock];
        bool applied = (!hidden || !capture->stopped) && set_capture_cursor(capture, hidden);
        [capture->condition unlock];
        return applied;
    }
}

API_AVAILABLE(macos(12.3))
static BOOL session_active(RCRCapture *capture) {
    if (!capture->stopped && !capture_authorized(capture, NO)) revoke_capture(capture);
    return !capture->stopped;
}

API_AVAILABLE(macos(12.3))
static BOOL check_capture(RCRCapture *capture) {
    BOOL authorized = capture_authorized(capture, NO);
    [capture->condition lock];
    if (!authorized) revoke_capture(capture);
    BOOL active = !capture->stopped;
    [capture->condition unlock];
    return active;
}

API_AVAILABLE(macos(12.3))
void rcr_macos_capture_enable_wake(void *handle, bool direct, bool separateInputLock) {
    RCRCapture *capture = (__bridge RCRCapture *)handle;
    [capture->condition lock];
    capture->frameCheck = dispatch_group_create();
    capture->directConnection = direct;
    capture->separateInputLock = separateInputLock && capture->frameCheck != nil;
    [capture->condition unlock];
}

API_AVAILABLE(macos(12.3))
void rcr_macos_capture_begin_frame_check(void *handle) {
    RCRCapture *capture = (__bridge RCRCapture *)handle;
    dispatch_group_async(capture->frameCheck, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        check_capture(capture);
    });
}

API_AVAILABLE(macos(12.3))
bool rcr_macos_capture_finish_frame_check(void *handle) {
    RCRCapture *capture = (__bridge RCRCapture *)handle;
    dispatch_group_wait(capture->frameCheck, DISPATCH_TIME_FOREVER);
    [capture->condition lock];
    BOOL active = !capture->stopped;
    [capture->condition unlock];
    return active;
}

API_AVAILABLE(macos(12.3))
static bool prefers_system_cadence(RCRCapture *capture, uint16_t width, uint16_t height,
                                   uint32_t fps, uint8_t format) {
    if (fps != 120 || format == CaptureBgra || (uint32_t)width * height > 1920 * 1280)
        return false;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    const char *override = getenv("RCR_LATENCY_SYSTEM_CAPTURE_INTERVAL");
    if (override) return strcmp(override, "1") == 0 || strcmp(override, "reject") == 0;
#endif
#if defined(__aarch64__)
    // The HEVC sender still meters output at 60 FPS. For a direct session
    // on the built-in display, follow ScreenCaptureKit's display cadence.
    return capture->directConnection && CGDisplayIsBuiltin(capture->displayID) != 0;
#else
    (void)capture;
    return false;
#endif
}

API_AVAILABLE(macos(12.3))
static bool apply_stream_configuration(RCRCapture *capture, uint16_t width, uint16_t height,
                                       uint32_t fps, uint32_t intervalFps, uint8_t format,
                                       BOOL newLayout, bool systemCadence) {
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    const char *override = getenv("RCR_LATENCY_SYSTEM_CAPTURE_INTERVAL");
    if (systemCadence && override && strcmp(override, "reject") == 0) {
        fprintf(stderr, "Mac capture interval test: rejected system configuration\n");
        return false;
    }
#endif
    // Leave the current dimensions active until ScreenCaptureKit acknowledges
    // the new configuration. Rust serializes these updates.
    dispatch_semaphore_t updated = dispatch_semaphore_create(0);
    __block BOOL applied = NO;
    SCStreamConfiguration *config = stream_configuration(width, height, intervalFps, format, systemCadence);
    [capture->stream updateConfiguration:config completionHandler:^(NSError *error) {
        [capture->condition lock];
        if (!error && session_active(capture)) {
            capture->outputWidth = width;
            capture->outputHeight = height;
            capture->format = format;
            capture->fps = fps;
            if (newLayout) clear_frame(capture);
            applied = YES;
        }
        dispatch_semaphore_signal(updated);
        [capture->condition unlock];
    }];

    BOOL signalled = dispatch_semaphore_wait(updated, dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC)) == 0;
    [capture->condition lock];
    // A late completion could change the stream after the caller has
    // received a failure. End the session if its dimensions are uncertain.
    if (!signalled) revoke_capture(capture);
    BOOL usable = signalled && applied && session_active(capture);
    [capture->condition unlock];
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    if (usable && fps == 120)
        fprintf(stderr, "Mac capture interval=%s width=%u height=%u format=%u\n",
                systemCadence ? "system" : (intervalFps == 240 ? "fixed-240" : "fixed-120"),
                (unsigned)width, (unsigned)height, (unsigned)format);
#endif
    return usable;
}

bool rcr_macos_capture_configure(void *handle, uint16_t width, uint16_t height, uint32_t fps,
                                 uint8_t format, bool fastRelay) {
    if (!handle || width < 2 || height < 2 || width > 3840 || height > 3840 ||
        (width & 1) || (height & 1) || !fps || fps > 120 || format > CaptureSrgbBgra ||
        !rcr_macos_capture_available()) return false;
    @autoreleasepool {
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        fastRelay = fastRelay && fps == 120 && format != CaptureBgra;
        [capture->condition lock];
        BOOL active = session_active(capture);
        BOOL newLayout = capture->outputWidth != width || capture->outputHeight != height ||
                         capture->format != format;
        BOOL unchanged = !newLayout && capture->fps == fps && capture->fastRelayRequested == fastRelay;
        [capture->condition unlock];
        if (!active || width > capture->backingWidth || height > capture->backingHeight) return false;
        if (unchanged) return true;

        const bool systemCadence = prefers_system_cadence(capture, width, height, fps, format);
        const uint32_t intervalFps = fastRelay && !systemCadence ? 240 : fps;
        bool applied = apply_stream_configuration(capture, width, height, fps, intervalFps,
                                                  format, newLayout, systemCadence);
        if (!applied && !capture->stopped && (systemCadence || intervalFps != fps))
            applied = apply_stream_configuration(capture, width, height, fps, fps, format, newLayout, false);
        if (applied) {
            [capture->condition lock];
            capture->fastRelayRequested = fastRelay;
            [capture->condition unlock];
        }
        return applied;
    }
}

// The active native input scope is synchronous on its own control worker.
static _Thread_local bool nativeInputAuthorized;

bool rcr_macos_input_begin(void *handle) {
    if (rcr_macos_capture_available()) {
        if (!handle) return false;
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        BOOL separateChecks = capture->frameCheck != nil;
        BOOL authorized = !separateChecks || capture_authorized(capture, capture->directConnection);
        if (capture->separateInputLock && authorized) {
            os_unfair_lock_lock(&capture->inputLock);
            if (!capture->stopped) {
                nativeInputAuthorized = true;
                return true;
            }
            os_unfair_lock_unlock(&capture->inputLock);
            return false;
        }
        [capture->condition lock];
        if (!authorized) revoke_capture(capture);
        if (separateChecks ? !capture->stopped : session_active(capture)) {
            nativeInputAuthorized = separateChecks;
            return true;
        }
        [capture->condition unlock];
    }
    return false;
}

void rcr_macos_input_end(void *handle) {
    if (rcr_macos_capture_available()) {
        nativeInputAuthorized = false;
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        if (capture->separateInputLock) os_unfair_lock_unlock(&capture->inputLock);
        else [capture->condition unlock];
    }
}

void rcr_macos_capture_refresh(void *handle) {
    if (!handle || !rcr_macos_capture_available()) return;
    @autoreleasepool {
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        [capture->condition lock];
        BOOL active = capture->frameCheck ? !capture->stopped : session_active(capture);
        if (active && capture->latest) {
            capture->framePending = YES;
            [capture->condition signal];
        }
        [capture->condition unlock];
    }
}

API_AVAILABLE(macos(12.3))
void rcr_macos_capture_wake(void *handle) {
    @autoreleasepool {
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        [capture->condition lock];
        // Latch notifications arriving just before the reader starts waiting.
        capture->controlPending = YES;
        [capture->condition signal];
        [capture->condition unlock];
    }
}

// Both consumers share one pending slot. The capture keeps its own reference
// for refresh, and each successful read transfers one independent reference.
int rcr_macos_capture_read_surface(void *handle, CVPixelBufferRef *surface, RCRCaptureTiming *timing,
                                   uint64_t *sequence, uint64_t waitMicros) {
    if (!surface) return -1;
    *surface = NULL;
    if (!handle || !rcr_macos_capture_available()) return -1;
    @autoreleasepool {
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        [capture->condition lock];
        if (timing) capture->measuring = YES;
        BOOL separateChecks = capture->frameCheck != nil;
        BOOL active = separateChecks ? !capture->stopped : session_active(capture);
        if (active && !capture->framePending && !capture->controlPending && waitMicros) {
            [capture->condition waitUntilDate:[NSDate dateWithTimeIntervalSinceNow:waitMicros / 1000000.0]];
            active = separateChecks ? !capture->stopped : session_active(capture);
        }
        int result = active ? 0 : -1;
        if (active && capture->controlPending) {
            // Apply the controls before consuming the frame. Keep its slot
            // pending unless the new configuration invalidates it.
            capture->controlPending = NO;
            result = 2;
        } else if (active && capture->framePending && capture->latest) {
            *surface = CVPixelBufferRetain(capture->latest);
            capture->framePending = NO;
            capture->freshPending = NO;
            if (timing) *timing = capture->timing;
            if (sequence) *sequence = capture->captureSequence;
            result = 1;
        }
        [capture->condition unlock];
        // On a static screen with separate checks keep checking authorization during idle
        // reads. A frame returned for encoding gets its own check before send.
        if (separateChecks && result == 0 && !check_capture(capture)) return -1;
        return result;
    }
}

uint64_t rcr_macos_capture_age_us(uint64_t displayTime) {
    uint64_t now = mach_absolute_time();
    if (!displayTime || displayTime > now) return UINT64_MAX;
    CMTime age = CMClockMakeHostTimeFromSystemUnits(now - displayTime);
    return CMTimeConvertScale(age, 1000000, kCMTimeRoundingMethod_Default).value;
}

uint64_t rcr_macos_host_time_interval_ticks(uint32_t micros) {
    return CMClockConvertHostTimeToSystemUnits(CMTimeMake(micros, 1000000));
}

int rcr_macos_capture_read(void *handle, uint8_t *pixels, size_t capacity, size_t width, size_t height) {
    if (!handle || !pixels || !width || !height || width > SIZE_MAX / 4) return -1;
    const size_t row_bytes = width * 4;
    if (height > capacity / row_bytes) return -1;
    CVPixelBufferRef buffer;
    int status = rcr_macos_capture_read_surface(handle, &buffer, NULL, NULL, 100000);
    if (status != 1) return status;

    int result = 0;
    if (CVPixelBufferGetPixelFormatType(buffer) == kCVPixelFormatType_32BGRA &&
        CVPixelBufferGetWidth(buffer) == width && CVPixelBufferGetHeight(buffer) == height &&
        CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly) == kCVReturnSuccess) {
        const uint8_t *source = CVPixelBufferGetBaseAddress(buffer);
        size_t stride = CVPixelBufferGetBytesPerRow(buffer);
        if (source && stride >= row_bytes && height <= SIZE_MAX / stride) {
            if (stride == row_bytes) {
                memcpy(pixels, source, row_bytes * height);
            } else {
                for (size_t row = 0; row < height; row++) {
                    memcpy(pixels + row * row_bytes, source + row * stride, row_bytes);
                }
            }
            result = 1;
        }
        CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
    }
    CVPixelBufferRelease(buffer);
    return result;
}

void rcr_macos_capture_stop(void *handle) {
    @autoreleasepool {
        if (rcr_macos_capture_available()) {
            if (!handle) return;
            RCRCapture *capture = (__bridge RCRCapture *)handle;
            [capture->condition lock];
            id activity = capture->activity;
            capture->activity = nil;
            revoke_capture(capture);
            [capture->condition unlock];
            if (activity) [[NSProcessInfo processInfo] endActivity:activity];
            [capture->stream stopCaptureWithCompletionHandler:nil];
            [capture->stream removeStreamOutput:capture type:SCStreamOutputTypeScreen error:NULL];
        }
    }
}

void rcr_macos_capture_release(void *handle) {
    @autoreleasepool {
        if (handle) {
            id capture = (__bridge_transfer id)handle;
            (void)capture;
        }
    }
}

// Exercise the locks without starting ScreenCaptureKit or posting input.
bool rcr_macos_capture_test_input_lock(void) {
    @autoreleasepool {
        RCRCapture *capture = [RCRCapture new];
        capture->condition = [NSCondition new];
        capture->inputLock = (os_unfair_lock)OS_UNFAIR_LOCK_INIT;
        atomic_init(&capture->stopped, NO);
        capture->separateInputLock = YES;
        dispatch_queue_t queue = dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0);
        dispatch_semaphore_t frameReady = dispatch_semaphore_create(0);
        dispatch_semaphore_t revoking = dispatch_semaphore_create(0);
        dispatch_semaphore_t revoked = dispatch_semaphore_create(0);
        os_unfair_lock_lock(&capture->inputLock);
        dispatch_async(queue, ^{
            [capture->condition lock];
            capture->framePending = YES;
            [capture->condition unlock];
            dispatch_semaphore_signal(frameReady);
        });
        bool frameWhilePosting = dispatch_semaphore_wait(frameReady,
            dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) == 0;
        dispatch_async(queue, ^{
            [capture->condition lock];
            dispatch_semaphore_signal(revoking);
            revoke_capture(capture);
            [capture->condition unlock];
            dispatch_semaphore_signal(revoked);
        });
        bool didStart = dispatch_semaphore_wait(revoking, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) == 0;
        bool finishedEarly = dispatch_semaphore_wait(revoked,
            dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_MSEC)) == 0;
        os_unfair_lock_unlock(&capture->inputLock);
        bool didRevoke = finishedEarly ||
            dispatch_semaphore_wait(revoked, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) == 0;
        return frameWhilePosting && didStart && !finishedEarly && didRevoke && capture->stopped;
    }
}

// Ordinary posts run under the capture's input guard. Teardown posts are
// limited by Rust to releasing inputs that this session pressed.
static bool post(CGEventRef event, uint8_t modifiers, bool recheck) {
    if (!event) return false;
    if ((recheck || !nativeInputAuthorized) && !preflight_post_event()) {
        CFRelease(event);
        return false;
    }
    CGEventFlags flags = 0;
    if (modifiers & 1) flags |= kCGEventFlagMaskShift;
    if (modifiers & 2) flags |= kCGEventFlagMaskControl;
    if (modifiers & 4) flags |= kCGEventFlagMaskAlternate;
    if (modifiers & 8) flags |= kCGEventFlagMaskCommand;
    CGEventSetFlags(event, flags);
    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return true;
}

bool rcr_macos_key(uint16_t key, bool down, bool repeat, uint8_t modifiers) {
    CGEventRef event = CGEventCreateKeyboardEvent(NULL, key, down);
    if (!event) return false;
    if (key >= 0x36 && key <= 0x3e && key != 0x39) {
        CGEventSetType(event, kCGEventFlagsChanged);
    }
    if (repeat) CGEventSetIntegerValueField(event, kCGKeyboardEventAutorepeat, 1);
    return post(event, modifiers, false);
}

bool rcr_macos_text(const uint16_t *text, size_t length) {
    if (!text || !length || length > 20) return false;
    CGEventRef down = CGEventCreateKeyboardEvent(NULL, 0, true);
    CGEventRef up = CGEventCreateKeyboardEvent(NULL, 0, false);
    if (!down || !up) {
        if (down) CFRelease(down);
        if (up) CFRelease(up);
        return false;
    }
    CGEventKeyboardSetUnicodeString(down, length, text);
    CGEventKeyboardSetUnicodeString(up, length, text);
    if (!post(down, 0, true)) {
        CFRelease(up);
        return false;
    }
    // Complete the pair once started, even if permissions change between posts.
    // Quartz may silently discard it if event posting has just been revoked.
    CGEventSetFlags(up, 0);
    CGEventPost(kCGHIDEventTap, up);
    CFRelease(up);
    return true;
}

bool rcr_macos_mouse(double x, double y, uint8_t button, uint8_t action,
                     uint8_t clicks, uint8_t modifiers) {
    if (button > 4 || action > 3 || !isfinite(x) || !isfinite(y)) return false;
    static const CGEventType left[] = {kCGEventLeftMouseDown, kCGEventLeftMouseUp, kCGEventLeftMouseDragged};
    static const CGEventType right[] = {kCGEventRightMouseDown, kCGEventRightMouseUp, kCGEventRightMouseDragged};
    static const CGEventType other[] = {kCGEventOtherMouseDown, kCGEventOtherMouseUp, kCGEventOtherMouseDragged};
    const CGEventType *events = button == 0 ? left : button == 1 ? right : other;
    CGEventType type = action == 3 ? kCGEventMouseMoved : events[action];
    CGEventRef event = CGEventCreateMouseEvent(NULL, type, CGPointMake(x, y), button);
    if (event && action != 3) CGEventSetIntegerValueField(event, kCGMouseEventClickState, clicks);
    return post(event, modifiers, false);
}

void rcr_macos_scroll(int16_t amount, bool horizontal, uint8_t modifiers) {
    // The desktop protocol expresses 120 units per line and also sends high-resolution deltas.
    int32_t pixels = (int32_t)round(amount / 3.0);
    if (!pixels && amount) pixels = amount > 0 ? 1 : -1;
    if (horizontal) pixels = -pixels;
    CGEventRef event = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitPixel, 2,
                                                     horizontal ? 0 : pixels, horizontal ? pixels : 0);
    post(event, modifiers, false);
}

double rcr_macos_double_click_interval(void) {
    return [NSEvent doubleClickInterval];
}
