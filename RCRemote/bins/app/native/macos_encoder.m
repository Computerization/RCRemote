#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>
#import <dispatch/dispatch.h>
#include <dlfcn.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

enum {
    RCRVTBadArgument = -200001,
    RCRVTInvalidOutput = -200002,
    RCRVTTimeout = -200003,
    RCRVTFrameDropped = -200004,
    RCRVTUnavailable = -200005,
};

static const size_t maxPacketBytes = 72u * 1024 * 1024;
static const int32_t timeScale = 1000000;
static const int64_t outputTimeoutNs = 500 * NSEC_PER_MSEC;

@interface RCRVTFrame : NSObject {
@public
    dispatch_semaphore_t done;
    CVPixelBufferRef pixel;
    CMSampleBufferRef sample;
    OSStatus status;
}
@end

@implementation RCRVTFrame
- (void)dealloc {
    if (sample) CFRelease(sample);
    if (pixel) CVPixelBufferRelease(pixel);
}
@end

@interface RCRVTEncoder : NSObject {
@public
    VTCompressionSessionRef session;
    CMVideoCodecType codec;
    NSData *output;
    uint16_t width, height;
    uint32_t fps, kbps;
    int64_t nextPTS;
    BOOL needsRandomAccess, prepared;
}
@end

static void invalidate(VTCompressionSessionRef session) {
    VTCompressionSessionInvalidate(session);
    CFRelease(session);
}

@implementation RCRVTEncoder
- (void)dealloc {
    if (session) invalidate(session);
}
@end

static void retire_stalled_session(RCRVTEncoder *encoder) {
    // Transfer the Create reference to the cleanup block. Invalidation can
    // wait for callbacks, so never make the caller wait for it after a timeout.
    VTCompressionSessionRef session = encoder->session;
    encoder->session = NULL;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
        invalidate(session);
    });
}

static OSStatus set_number(VTCompressionSessionRef session, CFStringRef key, int32_t value) {
    CFNumberRef number = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &value);
    if (!number) return RCRVTUnavailable;
    OSStatus status = VTSessionSetProperty(session, key, number);
    CFRelease(number);
    return status;
}

static OSStatus start_session(uint16_t width, uint16_t height, CMVideoCodecType codec,
                              VTCompressionSessionRef *session) {
    // Some hardware supports VideoToolbox's low-latency rate control only on
    // newer OS releases. The older hardware path still disables reordering.
    NSDictionary *hardware = @{
        (__bridge NSString *)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES,
    };
    const CFStringRef *lowLatencyKey = dlsym(RTLD_DEFAULT,
        "kVTVideoEncoderSpecification_EnableLowLatencyRateControl");
    OSStatus status = RCRVTUnavailable;
    if (codec == kCMVideoCodecType_H264 && lowLatencyKey && *lowLatencyKey) {
        NSMutableDictionary *lowLatency = [hardware mutableCopy];
        lowLatency[(__bridge NSString *)*lowLatencyKey] = @YES;
        status = VTCompressionSessionCreate(kCFAllocatorDefault, width, height, codec,
            (__bridge CFDictionaryRef)lowLatency, NULL, NULL, NULL, NULL, session);
    }
    if (status != noErr) {
        status = VTCompressionSessionCreate(kCFAllocatorDefault, width, height, codec,
            (__bridge CFDictionaryRef)hardware, NULL, NULL, NULL, NULL, session);
    }
    if (status != noErr) return status;

    status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    if (status != noErr) return status;
    status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    if (status != noErr) return status;
    // Drivers can reject these latency hints while honoring the required
    // no-reordering and real-time properties.
    set_number(*session, kVTCompressionPropertyKey_MaxFrameDelayCount, 0);
    set_number(*session, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, 2);
    return noErr;
}

static OSStatus configure_rate(RCRVTEncoder *encoder, uint32_t fps, uint32_t kbps) {
    if (encoder->kbps && !kbps) {
        // Recreate the session to restore the encoder's default rate control.
        // Release the old hardware slot before asking for a new one.
        invalidate(encoder->session);
        encoder->session = NULL;
        encoder->prepared = NO;
        encoder->fps = encoder->kbps = 0;
        encoder->needsRandomAccess = YES;
        OSStatus status = start_session(encoder->width, encoder->height, encoder->codec, &encoder->session);
        if (status != noErr) {
            if (encoder->session) invalidate(encoder->session);
            encoder->session = NULL;
            return status;
        }
    }

    VTCompressionSessionRef session = encoder->session;
    if (encoder->fps != fps) {
        set_number(session, kVTCompressionPropertyKey_ExpectedFrameRate, (int32_t)fps);
        encoder->fps = fps;
    }
    if (kbps && encoder->kbps != kbps) {
        OSStatus status = set_number(session, kVTCompressionPropertyKey_AverageBitRate, (int32_t)(kbps * 1000));
        if (status != noErr) return status;
        encoder->kbps = kbps;
    }
    if (!encoder->prepared) {
        OSStatus status = VTCompressionSessionPrepareToEncodeFrames(session);
        if (status != noErr) return status;
        encoder->prepared = YES;
    }
    return noErr;
}

static bool append_nal(NSMutableData *packet, const uint8_t *nal, size_t length) {
    static const uint8_t startCode[] = {0, 0, 0, 1};
    if (!nal || !length || packet.length > maxPacketBytes - sizeof(startCode)
        || length > maxPacketBytes - sizeof(startCode) - packet.length) return false;
    [packet appendBytes:startCode length:sizeof(startCode)];
    [packet appendBytes:nal length:length];
    return true;
}

static bool next_nal(const uint8_t *bytes, size_t length, size_t prefix, size_t *offset,
                     const uint8_t **nal, size_t *nalLength) {
    if (*offset > length || length - *offset < prefix) return false;
    size_t count = 0;
    for (size_t i = 0; i < prefix; ++i) {
        count = (count << 8) | bytes[(*offset)++];
    }
    if (!count || count > length - *offset) return false;
    *nal = bytes + *offset;
    *nalLength = count;
    *offset += count;
    return true;
}

static OSStatus parameter_set(CMFormatDescriptionRef format, bool hevc, size_t index,
                              const uint8_t **bytes, size_t *length, size_t *count, int *prefix) {
    return hevc ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, index, bytes, length, count, prefix)
                : CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, index, bytes, length, count, prefix);
}

static uint8_t nal_type(const uint8_t *nal, bool hevc) {
    return hevc ? (nal[0] >> 1) & 0x3f : nal[0] & 0x1f;
}

static bool random_access_nal(uint8_t type, bool hevc) {
    // HEVC BLA, IDR and CRA are defined IRAP pictures. Types 22 and 23 are reserved.
    return hevc ? type >= 16 && type <= 21 : type == 5;
}

static NSData *annex_b(CMSampleBufferRef sample, CMVideoCodecType codec, bool *randomAccess) {
    if (!sample || !CMSampleBufferDataIsReady(sample) || CMSampleBufferGetNumSamples(sample) != 1) return nil;
    CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    if (!format || !block || CMFormatDescriptionGetMediaSubType(format) != codec) return nil;

    const bool hevc = codec == kCMVideoCodecType_HEVC;
    const size_t headerSize = hevc ? 2 : 1;
    size_t parameterCount = 0;
    size_t nalLength;
    const uint8_t *nal;
    int prefix = 0;
    if (parameter_set(format, hevc, 0, &nal, &nalLength, &parameterCount, &prefix) != noErr
        || (prefix != 1 && prefix != 2 && prefix != 4)) return nil;

    size_t length = CMBlockBufferGetDataLength(block);
    if (!length || length > maxPacketBytes) return nil;
    char *contiguous = NULL;
    size_t contiguousLength = 0;
    const uint8_t *bytes;
    __attribute__((objc_precise_lifetime)) NSMutableData *scratch = nil;
    if (CMBlockBufferGetDataPointer(block, 0, &contiguousLength, NULL, &contiguous) == noErr
        && contiguous && contiguousLength >= length) {
        bytes = (const uint8_t *)contiguous;
    } else {
        scratch = [NSMutableData dataWithLength:length];
        if (!scratch || CMBlockBufferCopyDataBytes(block, 0, length, scratch.mutableBytes) != noErr) return nil;
        bytes = scratch.bytes;
    }

    bool hasRandomAccess = false, hasVCL = false;
    for (size_t offset = 0; offset < length;) {
        if (!next_nal(bytes, length, (size_t)prefix, &offset, &nal, &nalLength) ||
            nalLength < headerSize) return nil;
        uint8_t type = nal_type(nal, hevc);
        bool access = random_access_nal(type, hevc);
        hasRandomAccess |= access;
        hasVCL |= hevc ? type <= 9 || access : type >= 1 && type <= 5;
    }
    if (!hasVCL) return nil;

    NSMutableData *packet = [NSMutableData dataWithCapacity:length];
    if (!packet) return nil;
    if (hasRandomAccess) {
        bool hasVPS = false, hasSPS = false, hasPPS = false;
        for (size_t i = 0; i < parameterCount; ++i) {
            if (parameter_set(format, hevc, i, &nal, &nalLength, NULL, NULL) != noErr ||
                nalLength < headerSize || !append_nal(packet, nal, nalLength)) return nil;
            uint8_t type = nal_type(nal, hevc);
            hasVPS |= hevc && type == 32;
            hasSPS |= type == (hevc ? 33 : 7);
            hasPPS |= type == (hevc ? 34 : 8);
        }
        if ((hevc && !hasVPS) || !hasSPS || !hasPPS) return nil;
    }
    for (size_t offset = 0; offset < length;) {
        if (!next_nal(bytes, length, (size_t)prefix, &offset, &nal, &nalLength)
            || !append_nal(packet, nal, nalLength)) return nil;
    }
    *randomAccess = hasRandomAccess;
    return packet;
}

void *rcr_macos_encoder_new(uint16_t width, uint16_t height, bool hevc, int32_t *error) {
    if (!error) return NULL;
    *error = RCRVTBadArgument;
    if (width < 2 || height < 2 || (width & 1) || (height & 1)) return NULL;
    @autoreleasepool {
        RCRVTEncoder *encoder = [RCRVTEncoder new];
        if (!encoder) {
            *error = RCRVTUnavailable;
            return NULL;
        }
        encoder->width = width;
        encoder->height = height;
        encoder->codec = hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
        encoder->needsRandomAccess = YES;
        *error = start_session(width, height, encoder->codec, &encoder->session);
        if (*error != noErr) return NULL;
        return (__bridge_retained void *)encoder;
    }
}

// Exercise actual hardware session creation and preparation with a common
// capture size. This doesn't open ScreenCaptureKit or request any permission.
bool rcr_macos_encoder_supported(bool hevc) {
    @autoreleasepool {
        VTCompressionSessionRef session = NULL;
        OSStatus status = start_session(1920, 1080, hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264, &session);
        if (status == noErr) status = VTCompressionSessionPrepareToEncodeFrames(session);
        if (session) invalidate(session);
        return status == noErr;
    }
}

void rcr_macos_encoder_free(void *handle) {
    @autoreleasepool {
        id encoder = (__bridge_transfer id)handle;
        (void)encoder;
    }
}

// The bytes are owned by the context until the next encode or free.
// Calls on a context are serialized. The caller borrows pixel only for this call.
int32_t rcr_macos_encoder_encode(void *handle, void *pixel, uint32_t fps, uint32_t kbps, bool key,
                                 const uint8_t **bytes, size_t *length, bool *randomAccess) {
    if (!bytes || !length || !randomAccess) return RCRVTBadArgument;
    *bytes = NULL;
    *length = 0;
    *randomAccess = false;
    if (!handle || !pixel || !fps || fps > 120 || kbps > INT32_MAX / 1000)
        return RCRVTBadArgument;

    @autoreleasepool {
        RCRVTEncoder *encoder = (__bridge RCRVTEncoder *)handle;
        encoder->output = nil;
        if (!encoder->session) return RCRVTUnavailable;
        CVPixelBufferRef image = (CVPixelBufferRef)pixel;
        if (CVPixelBufferGetWidth(image) != encoder->width || CVPixelBufferGetHeight(image) != encoder->height)
            return RCRVTBadArgument;

        OSStatus status = configure_rate(encoder, fps, kbps);
        if (status != noErr) return status;

        RCRVTFrame *frame = [RCRVTFrame new];
        if (!frame) return RCRVTUnavailable;
        frame->done = dispatch_semaphore_create(0);
        if (!frame->done) return RCRVTUnavailable;
        // Keep the borrowed image alive even if the wait returns before VT.
        frame->pixel = CVPixelBufferRetain(image);
        const int64_t ticks = timeScale / fps;
        if (encoder->nextPTS > INT64_MAX - ticks) return RCRVTBadArgument;
        CMTime pts = CMTimeMake(encoder->nextPTS, timeScale);
        encoder->nextPTS += ticks;
        const bool needsRandomAccess = encoder->needsRandomAccess;
        NSDictionary *options = key || needsRandomAccess
            ? @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES}
            : nil;
        encoder->needsRandomAccess = YES;
        VTEncodeInfoFlags flags = 0;
        status = VTCompressionSessionEncodeFrameWithOutputHandler(encoder->session, image, pts,
            CMTimeMake(ticks, timeScale), (__bridge CFDictionaryRef)options, &flags,
            ^(OSStatus result, VTEncodeInfoFlags info, CMSampleBufferRef sample) {
                frame->status = result;
                if (!result && (info & kVTEncodeInfo_FrameDropped)) frame->status = RCRVTFrameDropped;
                if (!frame->status && sample) frame->sample = (CMSampleBufferRef)CFRetain(sample);
                dispatch_semaphore_signal(frame->done);
            });
        if (status != noErr) return status;
        if (flags & kVTEncodeInfo_FrameDropped) return RCRVTFrameDropped;
        if (dispatch_semaphore_wait(frame->done, dispatch_time(DISPATCH_TIME_NOW, outputTimeoutNs))) {
            retire_stalled_session(encoder);
            return RCRVTTimeout;
        }
        if (frame->status != noErr) return frame->status;
        bool actualRandomAccess = false;
        NSData *packet = annex_b(frame->sample, encoder->codec, &actualRandomAccess);
        if (!packet || (needsRandomAccess && !actualRandomAccess)) return RCRVTInvalidOutput;
        encoder->needsRandomAccess = key && !actualRandomAccess;
        encoder->output = packet;
        *bytes = packet.bytes;
        *length = packet.length;
        *randomAccess = actualRandomAccess;
        return noErr;
    }
}

// Opt-in hardware smoke test used by the Rust bridge test. No screen access.
int32_t rcr_macos_encoder_self_test(bool hevc) {
    @autoreleasepool {
        const size_t width = 320, height = 240;
        CVPixelBufferRef pixel = NULL;
        NSDictionary *attributes = @{(__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{}};
        CVReturn status = CVPixelBufferCreate(kCFAllocatorDefault, width, height, kCVPixelFormatType_32BGRA,
                                              (__bridge CFDictionaryRef)attributes, &pixel);
        if (status != kCVReturnSuccess) return status;
        status = CVPixelBufferLockBaseAddress(pixel, 0);
        if (status != kCVReturnSuccess) {
            CVPixelBufferRelease(pixel);
            return status;
        }
        void *base = CVPixelBufferGetBaseAddress(pixel);
        if (base) memset(base, 0x80, CVPixelBufferGetBytesPerRow(pixel) * height);
        CVReturn unlock = CVPixelBufferUnlockBaseAddress(pixel, 0);
        if (!base || unlock != kCVReturnSuccess) {
            CVPixelBufferRelease(pixel);
            return base ? unlock : RCRVTUnavailable;
        }

        int32_t error;
        void *encoder = rcr_macos_encoder_new((uint16_t)width, (uint16_t)height, hevc, &error);
        if (encoder) {
            const uint8_t *bytes = NULL;
            size_t length = 0;
            bool randomAccess = false;
            error = rcr_macos_encoder_encode(encoder, pixel, 30, 0, false, &bytes, &length, &randomAccess);
            if (!error && (!randomAccess || length < 5 || memcmp(bytes, "\0\0\0\1", 4) != 0))
                error = RCRVTInvalidOutput;
            if (!error) error = rcr_macos_encoder_encode(encoder, pixel, 30, 500, false, &bytes, &length, &randomAccess);
            if (!error) error = rcr_macos_encoder_encode(encoder, pixel, 24, 750, false, &bytes, &length, &randomAccess);
            if (!error) {
                error = rcr_macos_encoder_encode(encoder, pixel, 24, 0, false, &bytes, &length, &randomAccess);
                if (!error && !randomAccess) error = RCRVTInvalidOutput;
            }
            if (!error) error = rcr_macos_encoder_encode(encoder, pixel, 24, 0, false, &bytes, &length, &randomAccess);
            rcr_macos_encoder_free(encoder);
        }
        CVPixelBufferRelease(pixel);
        return error;
    }
}
