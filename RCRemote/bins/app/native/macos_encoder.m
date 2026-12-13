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
#include <time.h>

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

enum {
    SourceBgra,
    SourceNv12,
    SourceRefined,
};

typedef struct {
    OSStatus configure, expectedFps, keyInterval, averageBitRate, prepare, submit, callback;
    uint32_t previousFps, previousKbps, hintFps;
} RCRVTStatus;

void *rcr_macos_chroma_create(uint16_t width, uint16_t height);
void rcr_macos_chroma_free(void *context);
CVPixelBufferRef rcr_macos_chroma_convert(void *context, CVPixelBufferRef bgra);

@interface RCRVTFrame : NSObject {
@public
    dispatch_semaphore_t done;
    CVPixelBufferRef pixel;
    CMSampleBufferRef sample;
    OSStatus status, callbackStatus;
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
    uint32_t fps, kbps, limitKbps;
    uint8_t source;
    void *chroma;
    CVPixelBufferRef chromaSurface;
    uint64_t chromaSequence;
    int64_t nextPTS;
    uint64_t lastSubmittedUs;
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
    if (chroma) rcr_macos_chroma_free(chroma);
    if (chromaSurface) CVPixelBufferRelease(chromaSurface);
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
                              uint8_t source, uint32_t limitKbps, VTCompressionSessionRef *session) {
    // Some hardware supports VideoToolbox's low-latency rate control only on
    // newer OS releases. The older hardware path still disables reordering.
    NSDictionary *hardware = @{
        (__bridge NSString *)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES,
    };
    const CFStringRef *lowLatencyKey = dlsym(RTLD_DEFAULT,
        "kVTVideoEncoderSpecification_EnableLowLatencyRateControl");
    NSDictionary *attributes = source == SourceBgra ? nil : @{
        (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
        (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{},
    };
    OSStatus status = RCRVTUnavailable;
    if (source == SourceBgra && !limitKbps && codec == kCMVideoCodecType_H264 && lowLatencyKey && *lowLatencyKey) {
        NSMutableDictionary *lowLatency = [hardware mutableCopy];
        lowLatency[(__bridge NSString *)*lowLatencyKey] = @YES;
        status = VTCompressionSessionCreate(kCFAllocatorDefault, width, height, codec,
            (__bridge CFDictionaryRef)lowLatency, (__bridge CFDictionaryRef)attributes, NULL, NULL, NULL, session);
    }
    if (status != noErr) {
        status = VTCompressionSessionCreate(kCFAllocatorDefault, width, height, codec,
            (__bridge CFDictionaryRef)hardware, (__bridge CFDictionaryRef)attributes, NULL, NULL, NULL, session);
    }
    if (status != noErr) return status;

    status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    if (status != noErr) return status;
    status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    if (status != noErr) return status;
    // Drivers can reject these latency hints while honoring the required
    // no-reordering and real-time properties.
    set_number(*session, kVTCompressionPropertyKey_MaxFrameDelayCount, 0);
    const bool hevc = codec == kCMVideoCodecType_HEVC;
    if (source == SourceBgra && !hevc)
        set_number(*session, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, 2);

    CFStringRef profile = hevc ? kVTProfileLevel_HEVC_Main_AutoLevel
                              : source == SourceRefined ? kVTProfileLevel_H264_High_5_1 : NULL;
    if (profile && (status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_ProfileLevel, profile)))
        return status;
    // The Windows decoder uses BT.601 when the stream omits a matrix.
    // Declare BT.709 for the BGRA H.264 fallback on encoders that accept it.
    status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_YCbCrMatrix,
                                  kCMFormatDescriptionYCbCrMatrix_ITU_R_709_2);
    if (status != noErr && (hevc || source != SourceBgra))
        return status;
    if (limitKbps) {
        status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_DataRateLimits,
                                      (__bridge CFArrayRef)@[@(limitKbps * 125), @1]);
        if (status != noErr) {
            // Older hardware may only expose an average bitrate. Keep hardware
            // video running even when it cannot enforce a sliding-window cap.
            fprintf(stderr, "[mac-host] VideoToolbox data rate limit rejected codec=%s source=%u kbps=%u status=%d\n",
                    hevc ? "hevc" : "h264", source, limitKbps, (int)status);
        }
    }
    if (source == SourceRefined) {
        // Leave the tested encoder hints optional on older hardware so the caller can fall back.
        const CFStringRef *maxQP = dlsym(RTLD_DEFAULT, "kVTCompressionPropertyKey_MaxAllowedFrameQP");
        const CFStringRef *fast = dlsym(RTLD_DEFAULT, "kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality");
        if (!maxQP || !*maxQP || !fast || !*fast) return RCRVTUnavailable;
        status = set_number(*session, *maxQP, hevc ? 14 : 18);
        if (status != noErr) return status;
        return VTSessionSetProperty(*session, *fast, kCFBooleanTrue);
    }
    return noErr;
}

static OSStatus configure_rate(RCRVTEncoder *encoder, uint32_t fps, uint32_t kbps,
                                RCRVTStatus *calls) {
    calls->previousFps = encoder->fps;
    calls->previousKbps = encoder->kbps;
    if (encoder->kbps && !kbps) {
        // Recreate the session to restore the encoder's default rate control.
        // Release the old hardware slot before asking for a new one.
        invalidate(encoder->session);
        encoder->session = NULL;
        encoder->prepared = NO;
        encoder->fps = encoder->kbps = 0;
        encoder->needsRandomAccess = YES;
        OSStatus status = start_session(encoder->width, encoder->height, encoder->codec,
                                        encoder->source, encoder->limitKbps, &encoder->session);
        if (status != noErr) {
            if (encoder->session) invalidate(encoder->session);
            encoder->session = NULL;
            return status;
        }
    }

    VTCompressionSessionRef session = encoder->session;
    if (encoder->fps != fps) {
        // This is a VideoToolbox rate-control hint. The timestamps still follow the selected cadence.
        int32_t rateHint = encoder->source == SourceRefined ? 120 : (int32_t)fps;
        if (encoder->source == SourceRefined && encoder->codec == kCMVideoCodecType_H264) {
            // H.264 Annex A limits High Level 5.1 to 983040 macroblocks/s.
            // Count partial edge macroblocks, including the padded Retina height.
            const int32_t macroblocks = ((encoder->width + 15) / 16) * ((encoder->height + 15) / 16);
            rateHint = MIN(rateHint, 983040 / macroblocks);
        }
        calls->hintFps = rateHint;
        calls->expectedFps = set_number(session, kVTCompressionPropertyKey_ExpectedFrameRate,
                                         rateHint);
        if (encoder->source != SourceBgra || encoder->codec == kCMVideoCodecType_HEVC)
            calls->keyInterval = set_number(session, kVTCompressionPropertyKey_MaxKeyFrameInterval,
                                            (int32_t)fps * 4);
        encoder->fps = fps;
    }
    if (kbps && encoder->kbps != kbps) {
        OSStatus status = set_number(session, kVTCompressionPropertyKey_AverageBitRate, (int32_t)(kbps * 1000));
        calls->averageBitRate = status;
        if (status != noErr) return status;
        encoder->kbps = kbps;
    }
    if (!encoder->prepared) {
        OSStatus status = VTCompressionSessionPrepareToEncodeFrames(session);
        calls->prepare = status;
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

void *rcr_macos_encoder_new(uint16_t width, uint16_t height, bool hevc, uint8_t source,
                           uint32_t limitKbps, int32_t *error) {
    if (!error) return NULL;
    *error = RCRVTBadArgument;
    if (width < 2 || height < 2 || (width & 1) || (height & 1) ||
        source > SourceRefined || limitKbps > INT32_MAX / 1000) return NULL;
    @autoreleasepool {
        RCRVTEncoder *encoder = [RCRVTEncoder new];
        if (!encoder) {
            *error = RCRVTUnavailable;
            return NULL;
        }
        encoder->width = width;
        encoder->height = height;
        encoder->source = source;
        encoder->limitKbps = limitKbps;
        encoder->codec = hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
        encoder->needsRandomAccess = YES;
        if (source == SourceRefined) {
            encoder->chroma = rcr_macos_chroma_create(width, height);
            if (!encoder->chroma) {
                *error = RCRVTUnavailable;
                return NULL;
            }
        }
        *error = start_session(width, height, encoder->codec, source, limitKbps, &encoder->session);
        if (*error != noErr) return NULL;
        return (__bridge_retained void *)encoder;
    }
}

// Exercise actual hardware session creation and preparation with a common
// capture size. This doesn't open ScreenCaptureKit or request any permission.
bool rcr_macos_encoder_supported(bool hevc) {
    @autoreleasepool {
        VTCompressionSessionRef session = NULL;
        OSStatus status = start_session(1920, 1080, hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264,
                                        SourceBgra, 0, &session);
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

static CVPixelBufferRef prepare_image(RCRVTEncoder *encoder, CVPixelBufferRef image,
                                      uint64_t sequence) {
    if (!encoder->chroma) return CVPixelBufferRetain(image);
    // A recovery may read the same retained ScreenCaptureKit frame again.
    // A new capture, even one with identical contents, has a different ID.
    if (sequence && sequence == encoder->chromaSequence && encoder->chromaSurface)
        return CVPixelBufferRetain(encoder->chromaSurface);
    if (encoder->chromaSurface) CVPixelBufferRelease(encoder->chromaSurface);
    encoder->chromaSurface = NULL;
    encoder->chromaSequence = 0;
    CVPixelBufferRef converted = rcr_macos_chroma_convert(encoder->chroma, image);
    if (converted && sequence) {
        encoder->chromaSurface = CVPixelBufferRetain(converted);
        encoder->chromaSequence = sequence;
    }
    return converted;
}

// Serialized calls return bytes owned by the context until the next encode.
int32_t rcr_macos_encoder_encode_capture(void *handle, void *pixel, uint64_t sequence,
                                        uint32_t fps, uint32_t kbps, bool key,
                                        const uint8_t **bytes, size_t *length, bool *randomAccess,
                                        RCRVTStatus *calls) {
    // INT32_MIN distinguishes a stage that was not attempted or observed.
    RCRVTStatus unused;
    if (!calls) calls = &unused;
    *calls = (RCRVTStatus){
        .configure = INT32_MIN, .expectedFps = INT32_MIN, .keyInterval = INT32_MIN,
        .averageBitRate = INT32_MIN, .prepare = INT32_MIN, .submit = INT32_MIN, .callback = INT32_MIN,
    };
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
        OSType format = encoder->source == SourceNv12 ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                                                      : kCVPixelFormatType_32BGRA;
        if (CVPixelBufferGetWidth(image) != encoder->width || CVPixelBufferGetHeight(image) != encoder->height ||
            CVPixelBufferGetPixelFormatType(image) != format)
            return RCRVTBadArgument;

        OSStatus status = configure_rate(encoder, fps, kbps, calls);
        calls->configure = status;
        if (status != noErr) return status;

        RCRVTFrame *frame = [RCRVTFrame new];
        if (!frame) return RCRVTUnavailable;
        frame->done = dispatch_semaphore_create(0);
        if (!frame->done) return RCRVTUnavailable;
        // Keep the borrowed image alive even if the wait returns before VT.
        frame->pixel = prepare_image(encoder, image, sequence);
        if (!frame->pixel) return RCRVTUnavailable;
        const int64_t ticks = timeScale / fps;
        const uint64_t nowUs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000;
        // An idle desktop has no frames to encode. Preserve part of that
        // elapsed time so rate control can spend more bits on its next update.
        const int64_t step = encoder->source != SourceRefined && encoder->lastSubmittedUs
            ? (int64_t)MIN(nowUs - encoder->lastSubmittedUs, 250 * 1000u)
            : ticks;
        if (encoder->nextPTS > INT64_MAX - MAX(step, 1)) return RCRVTBadArgument;
        if (encoder->lastSubmittedUs) encoder->nextPTS += MAX(step, 1);
        CMTime pts = CMTimeMake(encoder->nextPTS, timeScale);
        encoder->lastSubmittedUs = nowUs;
        const bool needsRandomAccess = encoder->needsRandomAccess;
        NSDictionary *options = key || needsRandomAccess
            ? @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES}
            : nil;
        encoder->needsRandomAccess = YES;
        VTEncodeInfoFlags flags = 0;
        status = VTCompressionSessionEncodeFrameWithOutputHandler(encoder->session, frame->pixel, pts,
            CMTimeMake(ticks, timeScale), (__bridge CFDictionaryRef)options, &flags,
            ^(OSStatus result, VTEncodeInfoFlags info, CMSampleBufferRef sample) {
                frame->callbackStatus = result;
                frame->status = result;
                if (!result && (info & kVTEncodeInfo_FrameDropped)) frame->status = RCRVTFrameDropped;
                if (!frame->status && sample) frame->sample = (CMSampleBufferRef)CFRetain(sample);
                dispatch_semaphore_signal(frame->done);
            });
        calls->submit = status;
        if (status != noErr) return status;
        if (flags & kVTEncodeInfo_FrameDropped) {
            encoder->needsRandomAccess = needsRandomAccess;
            return RCRVTFrameDropped;
        }
        if (dispatch_semaphore_wait(frame->done, dispatch_time(DISPATCH_TIME_NOW, outputTimeoutNs))) {
            retire_stalled_session(encoder);
            return RCRVTTimeout;
        }
        calls->callback = frame->callbackStatus;
        if (frame->status == RCRVTFrameDropped) {
            // The hardware skipped this input before producing a coded frame.
            // The decoder still has the last reference that was sent.
            encoder->needsRandomAccess = needsRandomAccess;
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

int32_t rcr_macos_encoder_encode(void *handle, void *pixel, uint32_t fps, uint32_t kbps, bool key,
                                 const uint8_t **bytes, size_t *length, bool *randomAccess,
                                 RCRVTStatus *calls) {
    return rcr_macos_encoder_encode_capture(handle, pixel, 0, fps, kbps, key, bytes, length, randomAccess, calls);
}

static int32_t smoke_encode(void *encoder, CVPixelBufferRef pixel, uint32_t fps, uint32_t kbps,
                            const uint8_t **bytes, size_t *length, bool *randomAccess) {
    // Low-latency H.264 can skip a few frames after a bitrate change.
    for (int i = 0; i < 16; ++i) {
        int32_t status = rcr_macos_encoder_encode(encoder, pixel, fps, kbps, false,
                                                  bytes, length, randomAccess, NULL);
        if (status != RCRVTFrameDropped) return status;
    }
    return RCRVTFrameDropped;
}

// Opt-in hardware smoke test used by the Rust bridge test. No screen access.
int32_t rcr_macos_encoder_test_pixel_buffer(size_t width, size_t height, bool nv12,
                                          CVPixelBufferRef *pixel) {
    @autoreleasepool {
        NSDictionary *attributes = @{(__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{}};
        OSType format = nv12 ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_32BGRA;
        return CVPixelBufferCreate(kCFAllocatorDefault, width, height, format,
                                    (__bridge CFDictionaryRef)attributes, pixel);
    }
}

bool rcr_macos_encoder_test_refined_cache(void) {
    @autoreleasepool {
        const size_t width = 320, height = 240;
        RCRVTEncoder *encoder = [RCRVTEncoder new];
        encoder->chroma = rcr_macos_chroma_create(width, height);
        if (!encoder->chroma) return false;
        CVPixelBufferRef input = NULL;
        if (rcr_macos_encoder_test_pixel_buffer(width, height, false, &input)) return false;
        if (CVPixelBufferLockBaseAddress(input, 0)) {
            CVPixelBufferRelease(input);
            return false;
        }
        memset(CVPixelBufferGetBaseAddress(input), 128, CVPixelBufferGetBytesPerRow(input) * height);
        CVPixelBufferUnlockBaseAddress(input, 0);
        CVPixelBufferRef first = prepare_image(encoder, input, 71);
        CVPixelBufferRef repeated = prepare_image(encoder, input, 71);
        CVPixelBufferRef next = prepare_image(encoder, input, 72);
        bool reused = first && first == repeated && next && next != first && encoder->chromaSequence == 72;
        if (first) CVPixelBufferRelease(first);
        if (repeated) CVPixelBufferRelease(repeated);
        if (next) CVPixelBufferRelease(next);
        CVPixelBufferRelease(input);
        return reused;
    }
}

int32_t rcr_macos_encoder_self_test(bool hevc) {
    @autoreleasepool {
        const size_t width = 320, height = 240;
        CVPixelBufferRef pixel = NULL;
        CVReturn status = rcr_macos_encoder_test_pixel_buffer(width, height, false, &pixel);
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
        void *encoder = rcr_macos_encoder_new((uint16_t)width, (uint16_t)height, hevc, SourceBgra, 0, &error);
        if (encoder) {
            const uint8_t *bytes = NULL;
            size_t length = 0;
            bool randomAccess = false;
            error = smoke_encode(encoder, pixel, 30, 0, &bytes, &length, &randomAccess);
            if (!error && (!randomAccess || length < 5 || memcmp(bytes, "\0\0\0\1", 4) != 0))
                error = RCRVTInvalidOutput;
            if (!error) error = smoke_encode(encoder, pixel, 30, 500, &bytes, &length, &randomAccess);
            if (!error) error = smoke_encode(encoder, pixel, 24, 750, &bytes, &length, &randomAccess);
            if (!error) {
                error = smoke_encode(encoder, pixel, 24, 0, &bytes, &length, &randomAccess);
                if (!error && !randomAccess) error = RCRVTInvalidOutput;
            }
            if (!error) error = smoke_encode(encoder, pixel, 24, 0, &bytes, &length, &randomAccess);
            rcr_macos_encoder_free(encoder);
        }
        CVPixelBufferRelease(pixel);
        return error;
    }
}
