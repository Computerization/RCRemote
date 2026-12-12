#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <dispatch/dispatch.h>
#import <dlfcn.h>
#include <math.h>
#include <stdint.h>
#include <string.h>

typedef struct {
    double x, y, width, height;
    uint16_t pixels_wide, pixels_high;
    uint32_t backing_width, backing_height;
} RCRDisplay;

API_AVAILABLE(macos(12.3))
@interface RCRCapture : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    NSCondition *condition;
    SCStream *stream;
    CVPixelBufferRef latest;
    BOOL framePending;
    NSString *statusKey;
    CGDirectDisplayID displayID;
    CGRect bounds;
    uint32_t backingWidth, backingHeight, fps;
    uint16_t outputWidth, outputHeight;
    BOOL stopped;
}
@end

// The caller holds condition, or owns the capture during deallocation.
API_AVAILABLE(macos(12.3))
static void clear_frame(RCRCapture *capture) {
    if (capture->latest) {
        CVPixelBufferRelease(capture->latest);
        capture->latest = NULL;
    }
    capture->framePending = NO;
}

@implementation RCRCapture
- (void)dealloc {
    clear_frame(self);
}

- (void)stream:(SCStream *)sender didStopWithError:(NSError *)error {
    [condition lock];
    stopped = YES;
    clear_frame(self);
    [condition broadcast];
    [condition unlock];
}

- (void)stream:(SCStream *)sender
    didOutputSampleBuffer:(CMSampleBufferRef)sample
    ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)) return;
    NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
    NSDictionary *metadata = attachments.firstObject;
    NSNumber *status = metadata[statusKey];
    if (!status || status.integerValue != SCFrameStatusComplete) return;
    CVPixelBufferRef buffer = CMSampleBufferGetImageBuffer(sample);
    if (!buffer || CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA) return;

    [condition lock];
    if (!stopped && CVPixelBufferGetWidth(buffer) == outputWidth &&
        CVPixelBufferGetHeight(buffer) == outputHeight) {
        if (latest) CVPixelBufferRelease(latest);
        latest = CVPixelBufferRetain(buffer);
        framePending = YES;
        [condition signal];
    }
    [condition unlock];
}
@end

bool rcr_macos_capture_available(void) {
    // The Rust release linker omits compiler-rt's __isPlatformVersionAtLeast.
    // Keep the controller usable before ScreenCaptureKit was introduced.
    return [[NSProcessInfo processInfo] isOperatingSystemAtLeastVersion:(NSOperatingSystemVersion){12, 3, 0}];
}

int rcr_macos_host_permissions(bool request) {
    if (!rcr_macos_capture_available()) return 1;
    if (!CGPreflightScreenCaptureAccess()) {
        if (!request || !CGRequestScreenCaptureAccess()) return 2;
    }
    if (!CGPreflightPostEventAccess()) {
        if (!request || !CGRequestPostEventAccess()) return 3;
    }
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
static SCStreamConfiguration *stream_configuration(uint16_t width, uint16_t height, uint32_t fps) {
    Class configClass = NSClassFromString(@"SCStreamConfiguration");
    SCStreamConfiguration *config = [configClass new];
    config.width = width;
    config.height = height;
    config.pixelFormat = kCVPixelFormatType_32BGRA;
    config.minimumFrameInterval = CMTimeMake(1, (int32_t)fps);
    config.queueDepth = 3;
    config.showsCursor = YES;
    return config;
}

void *rcr_macos_capture_start(RCRDisplay *display, uint32_t longEdge, uint32_t fps) {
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
            [contentClass getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:YES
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
            capture->displayID = displayID;
            capture->bounds = bounds;
            capture->statusKey = *key;
            capture->backingWidth = sourceWidth;
            capture->backingHeight = sourceHeight;
            capture->outputWidth = width;
            capture->outputHeight = height;
            capture->fps = fps;
            Class filterClass = NSClassFromString(@"SCContentFilter");
            SCContentFilter *filter = [[filterClass alloc] initWithDisplay:mainDisplay excludingWindows:@[]];
            SCStreamConfiguration *config = stream_configuration(width, height, fps);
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
            BOOL usable = signalled && ready;
            BOOL alreadyStarted = ready;
            if (!usable) capture->stopped = YES;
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

// Called with condition held. A stopped session can never resume input after
// permissions are restored. A new capture must be created instead.
API_AVAILABLE(macos(12.3))
static BOOL session_active(RCRCapture *capture) {
    if (!capture->stopped &&
        (!CGPreflightScreenCaptureAccess() || !CGPreflightPostEventAccess() ||
         capture->displayID != CGMainDisplayID() ||
         !CGRectEqualToRect(capture->bounds, CGDisplayBounds(capture->displayID)))) {
        capture->stopped = YES;
        clear_frame(capture);
        [capture->condition broadcast];
    }
    return !capture->stopped;
}

bool rcr_macos_capture_resize(void *handle, uint16_t width, uint16_t height) {
    if (!handle || width < 2 || height < 2 || width > 3840 || height > 3840 ||
        (width & 1) || (height & 1) || !rcr_macos_capture_available()) return false;
    @autoreleasepool {
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        [capture->condition lock];
        BOOL active = session_active(capture);
        BOOL unchanged = capture->outputWidth == width && capture->outputHeight == height;
        [capture->condition unlock];
        if (!active || width > capture->backingWidth || height > capture->backingHeight) return false;
        if (unchanged) return true;

        // Rust serializes capture resize calls. Leave the current dimensions
        // active until ScreenCaptureKit acknowledges the new configuration.
        dispatch_semaphore_t updated = dispatch_semaphore_create(0);
        __block BOOL applied = NO;
        SCStreamConfiguration *config = stream_configuration(width, height, capture->fps);
        [capture->stream updateConfiguration:config completionHandler:^(NSError *error) {
            [capture->condition lock];
            if (!error && session_active(capture)) {
                capture->outputWidth = width;
                capture->outputHeight = height;
                clear_frame(capture);
                applied = YES;
            }
            dispatch_semaphore_signal(updated);
            [capture->condition unlock];
        }];

        BOOL signalled = dispatch_semaphore_wait(updated, dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC)) == 0;
        [capture->condition lock];
        // A late completion could change the stream after the caller has
        // received a failure. End the session if its dimensions are uncertain.
        if (!signalled) {
            capture->stopped = YES;
            clear_frame(capture);
            [capture->condition broadcast];
        }
        BOOL usable = signalled && applied && session_active(capture);
        [capture->condition unlock];
        return usable;
    }
}

bool rcr_macos_input_begin(void *handle) {
    if (rcr_macos_capture_available()) {
        if (!handle) return false;
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        [capture->condition lock];
        if (session_active(capture)) return true;
        [capture->condition unlock];
    }
    return false;
}

void rcr_macos_input_end(void *handle) {
    if (rcr_macos_capture_available()) {
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        [capture->condition unlock];
    }
}

void rcr_macos_capture_refresh(void *handle) {
    if (!handle || !rcr_macos_capture_available()) return;
    @autoreleasepool {
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        [capture->condition lock];
        if (session_active(capture) && capture->latest) {
            capture->framePending = YES;
            [capture->condition signal];
        }
        [capture->condition unlock];
    }
}

// Both consumers share one pending slot. The capture keeps its own reference
// for refresh, and each successful read transfers one independent reference.
int rcr_macos_capture_read_surface(void *handle, CVPixelBufferRef *surface) {
    if (!surface) return -1;
    *surface = NULL;
    if (!handle || !rcr_macos_capture_available()) return -1;
    @autoreleasepool {
        RCRCapture *capture = (__bridge RCRCapture *)handle;
        [capture->condition lock];
        BOOL active = session_active(capture);
        if (active && !capture->framePending) {
            [capture->condition waitUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.1]];
            active = session_active(capture);
        }
        if (active && capture->framePending && capture->latest) {
            *surface = CVPixelBufferRetain(capture->latest);
            capture->framePending = NO;
        }
        [capture->condition unlock];
        return *surface ? 1 : (active ? 0 : -1);
    }
}

int rcr_macos_capture_read(void *handle, uint8_t *pixels, size_t capacity, size_t width, size_t height) {
    if (!handle || !pixels || !width || !height || width > SIZE_MAX / 4) return -1;
    const size_t row_bytes = width * 4;
    if (height > capacity / row_bytes) return -1;
    CVPixelBufferRef buffer;
    int status = rcr_macos_capture_read_surface(handle, &buffer);
    if (status != 1) return status;

    int result = 0;
    if (CVPixelBufferGetWidth(buffer) == width && CVPixelBufferGetHeight(buffer) == height &&
        CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly) == kCVReturnSuccess) {
        const uint8_t *source = CVPixelBufferGetBaseAddress(buffer);
        size_t stride = CVPixelBufferGetBytesPerRow(buffer);
        if (source && stride >= row_bytes && height <= SIZE_MAX / stride) {
            for (size_t row = 0; row < height; row++) {
                memcpy(pixels + row * row_bytes, source + row * stride, row_bytes);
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
            capture->stopped = YES;
            clear_frame(capture);
            [capture->condition broadcast];
            [capture->condition unlock];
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

// Ordinary posts run under the capture's input guard. Teardown posts are
// limited by Rust to releasing inputs that this session pressed.
static bool post(CGEventRef event, uint8_t modifiers) {
    if (!event) return false;
    if (!CGPreflightPostEventAccess()) {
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
    return post(event, modifiers);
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
    if (!post(down, 0)) {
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
    return post(event, modifiers);
}

void rcr_macos_scroll(int16_t amount, bool horizontal, uint8_t modifiers) {
    // The desktop protocol expresses 120 units per line and also sends high-resolution deltas.
    int32_t pixels = (int32_t)round(amount / 3.0);
    if (!pixels && amount) pixels = amount > 0 ? 1 : -1;
    if (horizontal) pixels = -pixels;
    CGEventRef event = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitPixel, 2,
                                                     horizontal ? 0 : pixels, horizontal ? pixels : 0);
    post(event, modifiers);
}

double rcr_macos_double_click_interval(void) {
    return [NSEvent doubleClickInterval];
}
