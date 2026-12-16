#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>
#import <dispatch/dispatch.h>
#import "macos_dirty_tiles.h"
#include <dlfcn.h>
#include <limits.h>
#if defined(RCR_MACOS_OVERLAP_PROBE)
#include <stdio.h>
#include <stdlib.h>
#endif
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
static const int64_t steadyHEVCTimeoutNs = 80 * NSEC_PER_MSEC;

enum {
    SourceBgra,
    SourceNv12,
    SourceRefined,
};

typedef struct {
    OSStatus configure, expectedFps, keyInterval, averageBitRate, prepare, submit, callback;
    uint32_t previousFps, previousKbps, hintFps, outputDeadlineMs;
} RCRVTStatus;

void *rcr_macos_chroma_create(uint16_t width, uint16_t height);
void rcr_macos_chroma_free(void *context);
CVPixelBufferRef rcr_macos_chroma_convert(void *context, CVPixelBufferRef bgra);
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
CVPixelBufferRef rcr_macos_chroma_convert_with_encoder_pool(void *context, CVPixelBufferRef bgra,
                                                           CVPixelBufferPoolRef pool);
#endif

@interface RCRVTFrame : NSObject {
@public
    dispatch_semaphore_t done;
    CVPixelBufferRef pixel;
    CMSampleBufferRef sample;
    OSStatus status, callbackStatus;
    bool requestedKey, requiresRandomAccess;
#if defined(RCR_MACOS_OVERLAP_PROBE)
    uint64_t prepareUs, preparedUs, submitUs, returnedUs, callbackUs;
    int32_t measuredQP;
    uint64_t budgetSequence;
    bool periodicRefresh;
    bool textRefresh;
#endif
}
@end

@implementation RCRVTFrame
- (void)dealloc {
    if (sample) CFRelease(sample);
    if (pixel) CVPixelBufferRelease(pixel);
}
@end

#if defined(RCR_MACOS_OVERLAP_PROBE) && defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
// Only the immutable offscreen fixture reuses one BGRA object for the same pixels.
enum { FixtureSurfaces = 16 };
typedef struct {
    CVPixelBufferRef source, prepared;
} PreparedFixture;
#endif

#if defined(RCR_MACOS_OVERLAP_PROBE)
typedef struct {
    uint32_t targetKbps;
    int32_t bestQP, keyQP;
    uint64_t startedUs, updatedUs;
    int64_t creditBytes;
    bool limitKeyBursts;
    int64_t keyDebtBytes;
    bool protectPredictiveBudget, traceBudget;
    bool protectLateText;
    bool protectRecoveryText;
    bool refreshTextReference;
    bool earlyTextReference;
    int64_t predictiveCreditBytes;
    uint32_t refreshSeconds;
    size_t predictionsSinceKey;
    size_t lastTextRefresh;
    size_t frames, keyframes, emittedBytes;
    size_t quantizers[47];
} MeasuredRate;

static uint32_t predictive_target_kbps(const MeasuredRate *rate) {
    // Allow an ordinary keyframe about one eighth of the long-term total.
    return rate->targetKbps - rate->targetKbps / 8;
}

static int64_t available_predictive_credit(const MeasuredRate *rate) {
    if (!rate->protectPredictiveBudget) return rate->creditBytes;
    // Absorb one large keyframe, but continue charging sustained recovery
    // bursts against predictions once the shared debt exceeds this margin.
    const int64_t keyAllowance = (int64_t)rate->targetKbps * 125 / 2;
    return MIN(rate->predictiveCreditBytes, rate->creditBytes + keyAllowance);
}

static bool periodic_key_due(const MeasuredRate *rate, uint32_t fps) {
    if (rate->refreshSeconds) {
        // Every delivered random-access frame restarts the refresh interval,
        // including recovery requested shortly before a planned refresh.
        return rate->keyframes && rate->predictionsSinceKey >= fps * rate->refreshSeconds - 1;
    }
    return rate->frames && rate->frames % (fps * 4u) == 0;
}

static int32_t measured_frame_qp(MeasuredRate *rate, uint64_t nowUs, uint32_t fps, bool key) {
    const int64_t frameBytes = (int64_t)rate->targetKbps * 125 / fps;
    const uint64_t age = rate->updatedUs ? MIN(nowUs - rate->updatedUs, 250000u) : 1000000u / fps;
    if (!rate->updatedUs) rate->startedUs = nowUs;
    if (rate->limitKeyBursts && rate->updatedUs) {
        const uint64_t elapsedUs = MIN(nowUs - rate->updatedUs, 4000000u);
        const int64_t recoveryBytes = (int64_t)(elapsedUs * rate->targetKbps / 16000);
        rate->keyDebtBytes = MAX(0, rate->keyDebtBytes - recoveryBytes);
    }
    rate->updatedUs = nowUs;
    // Retain at most a quarter second of surplus after an idle desktop.
    const int64_t earnedBytes = (int64_t)(age * rate->targetKbps / 8000);
    rate->creditBytes = MIN((int64_t)rate->targetKbps * 125 / 4, rate->creditBytes + earnedBytes);
    if (rate->protectPredictiveBudget) {
        const uint32_t predictive = predictive_target_kbps(rate);
        const int64_t earned = (int64_t)(age * predictive / 8000);
        rate->predictiveCreditBytes = MIN((int64_t)predictive * 125 / 4, rate->predictiveCreditBytes + earned);
    }
    if (key) {
        const int32_t baseQP = rate->keyQP + (rate->creditBytes < -frameBytes * 4 ? 2 : 0);
        // An isolated recovery keeps its text-quality quantizer. Repeated recovery
        // uses the actual Annex B bytes spent on previous random-access frames.
        const int64_t allowance = (int64_t)rate->targetKbps * 125 / 4;
        const int64_t excess = MAX(0, rate->keyDebtBytes - allowance);
        return (int32_t)MIN(42, baseQP + excess / (frameBytes * 2));
    }
    const int64_t credit = available_predictive_credit(rate);
    if (rate->protectLateText && rate->predictionsSinceKey >= fps * 3u - 1 && credit >= -frameBytes * 2) {
        // Spend a little more on the tail of a long reference chain. Keep
        // charging actual bytes and stop when the predictive budget is in debt.
        return 38;
    }
    if (credit >= frameBytes * 2) return rate->bestQP;
    if (credit >= -frameBytes * 4) return 40;
    const int32_t qp = (int32_t)MIN(46, 41 + (-credit - frameBytes * 4) / (frameBytes * 4));
    // Protect the first 200 ms of predictions as they return from the
    // largest debt. Keep the hard QP46 limit at the deepest debt unchanged.
    if (rate->protectRecoveryText && rate->keyframes && rate->predictionsSinceKey < fps / 5 && qp == 45)
        return 44;
    return qp;
}

static void account_measured_frame(MeasuredRate *rate, size_t bytes, int32_t qp, bool key) {
    const int64_t debtLimit = (int64_t)rate->targetKbps * 125;
    rate->creditBytes = MAX(-debtLimit, rate->creditBytes - (int64_t)bytes);
    if (rate->protectPredictiveBudget && !key) {
        const int64_t predictiveLimit = (int64_t)predictive_target_kbps(rate) * 125;
        rate->predictiveCreditBytes = MAX(-predictiveLimit, rate->predictiveCreditBytes - (int64_t)bytes);
    }
    if (rate->limitKeyBursts && key)
        rate->keyDebtBytes = MIN(debtLimit, rate->keyDebtBytes + (int64_t)bytes);
    ++rate->frames;
    rate->keyframes += key;
    rate->predictionsSinceKey = key ? 0 : rate->predictionsSinceKey + 1;
    if (key) rate->lastTextRefresh = 0;
    rate->emittedBytes += bytes;
    ++rate->quantizers[qp];
}

static bool should_refresh_text_reference(const MeasuredRate *rate, uint32_t fps, int32_t qp, bool key) {
    if (!rate->refreshTextReference || key || !rate->keyframes || qp < 38 || qp > 40)
        return false;
    const size_t age = rate->predictionsSinceKey;
    const uint32_t first = rate->earlyTextReference ? (fps * 3u + 3u) / 4u : fps * 2u;
    const uint32_t spacing = rate->earlyTextReference ? (fps + 7u) / 8u : MAX(1u, fps / 4u);
    if (age + 1 < first || age - rate->lastTextRefresh < spacing)
        return false;
    // Allocate one better prediction when the normal budget can cover it.
    // Its actual bytes still reduce both credits after encoding.
    const int64_t frameBytes = (int64_t)rate->targetKbps * 125 / fps;
    return available_predictive_credit(rate) >= -frameBytes;
}
#endif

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
    BOOL testSuppressNextCompletion;
    bool steadyHEVCDeadline;
#if defined(RCR_MACOS_OVERLAP_PROBE)
    bool measureStages, preconvertedFixture;
    MeasuredRate measuredRate;
#endif
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
    bool encoderPoolEnabled;
    size_t encoderPoolHits, encoderPoolFallbacks;
#endif
#if defined(RCR_MACOS_OVERLAP_PROBE) && defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
    CVPixelBufferPoolRef fixturePool;
    PreparedFixture fixture[FixtureSurfaces];
    size_t fixtureCount, fixtureReuses;
    bool reusePreparedFixture;
#endif
}
@end

static void invalidate(VTCompressionSessionRef session) {
    VTCompressionSessionInvalidate(session);
    CFRelease(session);
}

#if defined(RCR_MACOS_OVERLAP_PROBE) && defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
static void clear_fixture_pool(RCRVTEncoder *encoder) {
    for (size_t i = 0; i < encoder->fixtureCount; ++i) {
        CVPixelBufferRelease(encoder->fixture[i].source);
        CVPixelBufferRelease(encoder->fixture[i].prepared);
    }
    encoder->fixtureCount = 0;
    if (encoder->fixturePool) CVPixelBufferPoolRelease(encoder->fixturePool);
    encoder->fixturePool = NULL;
}
#endif

@implementation RCRVTEncoder
- (void)dealloc {
#if defined(RCR_MACOS_OVERLAP_PROBE)
    if (measuredRate.targetKbps) {
        fprintf(stderr, "Mac measured-rate target=%u frames=%zu credit_bytes=%lld "
                "key_frames=%zu emitted_bytes=%zu duration_us=%llu\n",
                measuredRate.targetKbps, measuredRate.frames, (long long)measuredRate.creditBytes,
                measuredRate.keyframes, measuredRate.emittedBytes,
                (unsigned long long)(measuredRate.updatedUs - measuredRate.startedUs));
        for (int qp = 0; qp <= 46; ++qp) {
            const size_t count = measuredRate.quantizers[qp];
            if (count) fprintf(stderr, "Mac measured-rate qp=%d frames=%zu\n", qp, count);
        }
    }
#endif
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
    if (encoderPoolEnabled)
        fprintf(stderr, "Mac encoder pool hits=%zu fallback=%zu\n", encoderPoolHits, encoderPoolFallbacks);
#endif
#if defined(RCR_MACOS_OVERLAP_PROBE) && defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
    if (reusePreparedFixture) {
        fprintf(stderr, "Mac prepared fixture surfaces=%zu reused=%zu\n", fixtureCount, fixtureReuses);
        clear_fixture_pool(self);
    }
#endif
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
                              uint8_t source, uint32_t limitKbps, VTCompressionSessionRef *session,
                              bool *steadyHEVCDeadline, bool measured_rate) {
    if (steadyHEVCDeadline) *steadyHEVCDeadline = false;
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
    const bool requestLowLatency = measured_rate ||
        (source == SourceBgra && !limitKbps && codec == kCMVideoCodecType_H264);
    if (requestLowLatency && lowLatencyKey && *lowLatencyKey) {
        NSMutableDictionary *lowLatency = [hardware mutableCopy];
        lowLatency[(__bridge NSString *)*lowLatencyKey] = @YES;
        status = VTCompressionSessionCreate(kCFAllocatorDefault, width, height, codec,
            (__bridge CFDictionaryRef)lowLatency, (__bridge CFDictionaryRef)attributes, NULL, NULL, NULL, session);
    }
    if (status != noErr) {
        if (measured_rate) return status;
        status = VTCompressionSessionCreate(kCFAllocatorDefault, width, height, codec,
            (__bridge CFDictionaryRef)hardware, (__bridge CFDictionaryRef)attributes, NULL, NULL, NULL, session);
    }
    if (status != noErr) return status;

    bool lowDelayHEVC = false;
#if defined(__arm64__)
    const bool eligibleHEVCBudget = (limitKbps > 0 && limitKbps <= 1800) ||
                                    (limitKbps >= 4500 && limitKbps <= 9000);
    if (codec == kCMVideoCodecType_HEVC && source == SourceNv12 &&
        eligibleHEVCBudget && (uint32_t)width * height <= 1920 * 1280) {
        // Keep the measured NV12 session out of the sustained real-time
        // scheduling mode. Frame reordering and the bitrate cap still apply.
        status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_RealTime, kCFBooleanFalse);
        if (status == noErr) {
            status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_MaximizePowerEfficiency,
                                          kCFBooleanFalse);
            lowDelayHEVC = status == noErr;
        }
    }
#endif
    if (!lowDelayHEVC) {
        status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
        if (status != noErr) return status;
    }
    if (steadyHEVCDeadline) *steadyHEVCDeadline = lowDelayHEVC;
    status = VTSessionSetProperty(*session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    if (status != noErr) return status;
    // Drivers can reject these latency hints while honoring the required
    // no-reordering and session scheduling settings.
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
    if (measured_rate) {
        if (__builtin_available(macOS 12.0, *)) {
            CFTypeRef supported = NULL;
            status = VTSessionCopyProperty(*session, kVTCompressionPropertyKey_SupportsBaseFrameQP,
                                          NULL, &supported);
            const bool accepted = status == noErr && supported && CFEqual(supported, kCFBooleanTrue);
            if (supported) CFRelease(supported);
            return accepted ? noErr : RCRVTUnavailable;
        }
        return RCRVTUnavailable;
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
        bool measured_rate = false;
#if defined(RCR_MACOS_OVERLAP_PROBE)
        measured_rate = encoder->measuredRate.targetKbps != 0;
#endif
        OSStatus status = start_session(encoder->width, encoder->height, encoder->codec,
                                        encoder->source, encoder->limitKbps, &encoder->session,
                                        &encoder->steadyHEVCDeadline, measured_rate);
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
#if defined(RCR_MACOS_OVERLAP_PROBE)
        encoder->measureStages = getenv("RCR_LATENCY_ENCODER_STAGES") != NULL;
        encoder->preconvertedFixture = source == SourceRefined &&
            getenv("RCR_LATENCY_PRECONVERTED_FIXTURE") != NULL;
#endif
        encoder->width = width;
        encoder->height = height;
        encoder->source = source;
        encoder->limitKbps = limitKbps;
        encoder->codec = hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
        encoder->needsRandomAccess = YES;
        if (source == SourceRefined) {
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
            encoder->encoderPoolEnabled = hevc && getenv("RCR_LATENCY_ENCODER_POOL") != NULL;
#if defined(RCR_MACOS_OVERLAP_PROBE)
            encoder->reusePreparedFixture = encoder->encoderPoolEnabled &&
                getenv("RCR_LATENCY_REUSE_PREPARED_FIXTURE") != NULL;
#endif
#endif
            encoder->chroma = rcr_macos_chroma_create(width, height);
            if (!encoder->chroma) {
                *error = RCRVTUnavailable;
                return NULL;
            }
        }
        bool measured_rate = false;
#if defined(RCR_MACOS_OVERLAP_PROBE)
        const char *target = getenv("RCR_LATENCY_ADAPTIVE_RATE_KBPS");
        if (target && hevc && source == SourceRefined) {
            char *end = NULL;
            const long requested = strtol(target, &end, 10);
            const char *bestQP = getenv("RCR_LATENCY_ADAPTIVE_BEST_QP");
            const int chosenQP = bestQP ? atoi(bestQP) : 39;
            const char *keyQP = getenv("RCR_LATENCY_ADAPTIVE_KEY_QP");
            const int chosenKeyQP = keyQP ? atoi(keyQP) : 18;
            if (end == target || *end || requested < 1000 || requested > 2000 ||
                chosenQP < 38 || chosenQP > 40 || chosenKeyQP < 16 || chosenKeyQP > 24) return NULL;
            encoder->measuredRate.targetKbps = (uint32_t)requested;
            encoder->measuredRate.bestQP = chosenQP;
            encoder->measuredRate.keyQP = chosenKeyQP;
            encoder->measuredRate.limitKeyBursts = getenv("RCR_LATENCY_LIMIT_KEY_BURSTS") != NULL;
            encoder->measuredRate.protectPredictiveBudget = getenv("RCR_LATENCY_PROTECT_PREDICTIVE_BUDGET") != NULL;
            encoder->measuredRate.traceBudget = getenv("RCR_LATENCY_TRACE_PREDICTIVE_BUDGET") != NULL;
            const char *refresh = getenv("RCR_LATENCY_RELATIVE_KEY_SECONDS");
            if (refresh) {
                const long seconds = strtol(refresh, &end, 10);
                if (end == refresh || *end || seconds < 2 || seconds > 4) return NULL;
                encoder->measuredRate.refreshSeconds = (uint32_t)seconds;
            }
            encoder->measuredRate.protectLateText = encoder->measuredRate.refreshSeconds == 4 &&
                getenv("RCR_LATENCY_PROTECT_LATE_TEXT") != NULL;
            encoder->measuredRate.protectRecoveryText = getenv("RCR_LATENCY_RECOVERY_TEXT_QP") != NULL;
            encoder->measuredRate.refreshTextReference = encoder->measuredRate.protectLateText &&
                encoder->measuredRate.protectPredictiveBudget && getenv("RCR_LATENCY_TEXT_REFERENCE_REFRESH") != NULL;
            encoder->measuredRate.earlyTextReference = encoder->measuredRate.refreshTextReference &&
                getenv("RCR_LATENCY_EARLY_TEXT_REFERENCE") != NULL;
            measured_rate = true;
        }
#endif
        *error = start_session(width, height, encoder->codec, source, limitKbps,
                               &encoder->session, &encoder->steadyHEVCDeadline, measured_rate);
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
                                        SourceBgra, 0, &session, NULL, false);
        if (status == noErr) status = VTCompressionSessionPrepareToEncodeFrames(session);
        if (session) invalidate(session);
        return status == noErr;
    }
}

void rcr_macos_encoder_test_timeout_next(void *handle) {
    RCRVTEncoder *encoder = (__bridge RCRVTEncoder *)handle;
    encoder->testSuppressNextCompletion = YES;
}

void rcr_macos_encoder_free(void *handle) {
    @autoreleasepool {
        id encoder = (__bridge_transfer id)handle;
        (void)encoder;
    }
}

#if defined(RCR_MACOS_OVERLAP_PROBE) && defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
static CVPixelBufferRef prepare_fixture(RCRVTEncoder *encoder, CVPixelBufferRef image) {
    CVPixelBufferPoolRef pool = VTCompressionSessionGetPixelBufferPool(encoder->session);
    if (!pool) return NULL;
    if (pool != encoder->fixturePool) {
        clear_fixture_pool(encoder);
        encoder->fixturePool = CVPixelBufferPoolRetain(pool);
    }
    for (size_t i = 0; i < encoder->fixtureCount; ++i) {
        if (encoder->fixture[i].source != image) continue;
        ++encoder->fixtureReuses;
        return CVPixelBufferRetain(encoder->fixture[i].prepared);
    }
    if (encoder->fixtureCount == FixtureSurfaces) return NULL;
    CVPixelBufferRef converted = rcr_macos_chroma_convert_with_encoder_pool(encoder->chroma, image, pool);
    if (!converted) return NULL;
    encoder->fixture[encoder->fixtureCount++] = (PreparedFixture){
        CVPixelBufferRetain(image), CVPixelBufferRetain(converted)
    };
    ++encoder->encoderPoolHits;
    return converted;
}
#endif

static CVPixelBufferRef prepare_image(RCRVTEncoder *encoder, CVPixelBufferRef image,
                                      uint64_t sequence) {
    if (!encoder->chroma) return CVPixelBufferRetain(image);
#if defined(RCR_MACOS_OVERLAP_PROBE) && defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
    if (encoder->reusePreparedFixture) {
        CVPixelBufferRef prepared = prepare_fixture(encoder, image);
        if (prepared) return prepared;
    }
#endif
    // A recovery may read the same retained ScreenCaptureKit frame again.
    // A new capture, even one with identical contents, has a different ID.
    if (sequence && sequence == encoder->chromaSequence && encoder->chromaSurface)
        return CVPixelBufferRetain(encoder->chromaSurface);
    if (encoder->chromaSurface) CVPixelBufferRelease(encoder->chromaSurface);
    encoder->chromaSurface = NULL;
    encoder->chromaSequence = 0;
    CVPixelBufferRef converted = NULL;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
    if (encoder->encoderPoolEnabled) {
        CVPixelBufferPoolRef pool = VTCompressionSessionGetPixelBufferPool(encoder->session);
        if (pool) converted = rcr_macos_chroma_convert_capture(encoder->chroma, image, pool, sequence);
        if (converted) ++encoder->encoderPoolHits;
        else ++encoder->encoderPoolFallbacks;
    }
    if (!converted)
        converted = rcr_macos_chroma_convert_capture(encoder->chroma, image, NULL, sequence);
#else
    converted = rcr_macos_chroma_convert(encoder->chroma, image);
#endif
    if (converted && sequence) {
        encoder->chromaSurface = CVPixelBufferRetain(converted);
        encoder->chromaSequence = sequence;
    }
    return converted;
}

typedef bool (*RCRRecoveryQuery)(void *context);

static OSStatus submit_capture_with_recovery(RCRVTEncoder *encoder, CVPixelBufferRef image,
        uint64_t sequence, uint32_t fps, uint32_t kbps, bool key, bool prepared_image,
        RCRRecoveryQuery take_recovery, void *context, RCRVTFrame **submitted, RCRVTStatus *calls) {
    if (!image || !fps || fps > 120 || kbps > INT32_MAX / 1000)
        return RCRVTBadArgument;
    if (!encoder->session) return RCRVTUnavailable;
    if (prepared_image && encoder->source != SourceRefined) return RCRVTBadArgument;
    OSType format = prepared_image || encoder->source == SourceNv12
        ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_32BGRA;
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
#if defined(RCR_MACOS_OVERLAP_PROBE)
    if (encoder->measureStages)
        frame->prepareUs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / NSEC_PER_USEC;
#endif
    frame->pixel = prepared_image ? CVPixelBufferRetain(image) : prepare_image(encoder, image, sequence);
#if defined(RCR_MACOS_OVERLAP_PROBE)
    if (encoder->measureStages)
        frame->preparedUs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / NSEC_PER_USEC;
#endif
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
#if defined(RCR_MACOS_OVERLAP_PROBE)
    const bool refreshDue = encoder->measuredRate.targetKbps && periodic_key_due(&encoder->measuredRate, fps);
    if (refreshDue && !encoder->measuredRate.refreshSeconds) {
        frame->periodicRefresh = !key && !encoder->needsRandomAccess;
        key = true;
    }
#endif
    // This query runs synchronously after preparing the surface, before
    // configuring or submitting this frame. It is never called by VT.
    if (!key && !encoder->needsRandomAccess && encoder->codec == kCMVideoCodecType_HEVC &&
        take_recovery && take_recovery(context)) {
        key = true;
    }
#if defined(RCR_MACOS_OVERLAP_PROBE)
    if (refreshDue && encoder->measuredRate.refreshSeconds && !key && !encoder->needsRandomAccess) {
        frame->periodicRefresh = true;
        key = true;
    }
#endif
    frame->requestedKey = key;
    frame->requiresRandomAccess = encoder->needsRandomAccess;
    const bool randomAccessRequested = key || frame->requiresRandomAccess;
    NSDictionary *options = randomAccessRequested
        ? @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES}
        : nil;
#if defined(RCR_MACOS_OVERLAP_PROBE)
    if (encoder->measuredRate.targetKbps) {
        if (__builtin_available(macOS 12.0, *)) {
            frame->measuredQP = measured_frame_qp(&encoder->measuredRate, nowUs, fps, randomAccessRequested);
            frame->textRefresh = should_refresh_text_reference(&encoder->measuredRate, fps, frame->measuredQP,
                                                              randomAccessRequested);
            if (frame->textRefresh) frame->measuredQP = encoder->measuredRate.earlyTextReference ? 34 : 36;
            frame->budgetSequence = sequence;
            NSMutableDictionary *rateOptions = options ? [options mutableCopy] : [NSMutableDictionary new];
            if (!rateOptions) return RCRVTUnavailable;
            rateOptions[(__bridge NSString *)kVTEncodeFrameOptionKey_BaseFrameQP] = @(frame->measuredQP);
            options = rateOptions;
        } else {
            return RCRVTUnavailable;
        }
    }
#endif
    encoder->needsRandomAccess = YES;
    const bool suppressCompletion = encoder->testSuppressNextCompletion;
    encoder->testSuppressNextCompletion = NO;
    VTEncodeInfoFlags flags = 0;
#if defined(RCR_MACOS_OVERLAP_PROBE)
    frame->submitUs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / NSEC_PER_USEC;
#endif
    status = VTCompressionSessionEncodeFrameWithOutputHandler(encoder->session, frame->pixel, pts,
        CMTimeMake(ticks, timeScale), (__bridge CFDictionaryRef)options, &flags,
        ^(OSStatus result, VTEncodeInfoFlags info, CMSampleBufferRef sample) {
            frame->callbackStatus = result;
            frame->status = result;
            if (!result && (info & kVTEncodeInfo_FrameDropped)) frame->status = RCRVTFrameDropped;
            if (!frame->status && sample) frame->sample = (CMSampleBufferRef)CFRetain(sample);
#if defined(RCR_MACOS_OVERLAP_PROBE)
            frame->callbackUs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / NSEC_PER_USEC;
#endif
            if (!suppressCompletion) dispatch_semaphore_signal(frame->done);
        });
#if defined(RCR_MACOS_OVERLAP_PROBE)
    frame->returnedUs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / NSEC_PER_USEC;
#endif
    calls->submit = status;
    if (status != noErr) return status;
    if (flags & kVTEncodeInfo_FrameDropped) {
        encoder->needsRandomAccess = frame->requiresRandomAccess;
        return RCRVTFrameDropped;
    }
    const int64_t deadline = encoder->steadyHEVCDeadline && !frame->requiresRandomAccess
        ? steadyHEVCTimeoutNs : outputTimeoutNs;
    calls->outputDeadlineMs = (uint32_t)(deadline / NSEC_PER_MSEC);
    *submitted = frame;
    return noErr;
}

static OSStatus submit_capture(RCRVTEncoder *encoder, CVPixelBufferRef image, uint64_t sequence,
                               uint32_t fps, uint32_t kbps, bool key, bool prepared_image,
                               RCRVTFrame **submitted, RCRVTStatus *calls) {
    return submit_capture_with_recovery(encoder, image, sequence, fps, kbps, key, prepared_image,
                                        NULL, NULL, submitted, calls);
}

static OSStatus finish_capture(RCRVTEncoder *encoder, RCRVTFrame *frame, const uint8_t **bytes,
                               size_t *length, bool *randomAccess, RCRVTStatus *calls) {
    calls->callback = frame->callbackStatus;
    if (frame->status == RCRVTFrameDropped) {
        // The hardware skipped this input before producing a coded frame.
        // The decoder still has the last reference that was sent.
        encoder->needsRandomAccess = frame->requiresRandomAccess;
    }
    if (frame->status != noErr) return frame->status;
    bool actualRandomAccess = false;
    NSData *packet = annex_b(frame->sample, encoder->codec, &actualRandomAccess);
    if (!packet || (frame->requiresRandomAccess && !actualRandomAccess)) return RCRVTInvalidOutput;
    encoder->needsRandomAccess = frame->requestedKey && !actualRandomAccess;
    encoder->output = packet;
    *bytes = packet.bytes;
    *length = packet.length;
    *randomAccess = actualRandomAccess;
#if defined(RCR_MACOS_OVERLAP_PROBE)
    MeasuredRate *rate = &encoder->measuredRate;
    if (rate->targetKbps) {
        if (rate->traceBudget) {
            fprintf(stderr, "Mac predictive budget sequence=%llu key=%d qp=%d bytes=%zu shared=%lld predictive=%lld limit=%lld periodic=%d since_key=%zu text_refresh=%d\n",
                    (unsigned long long)frame->budgetSequence, actualRandomAccess, frame->measuredQP, *length,
                    (long long)rate->creditBytes, (long long)rate->predictiveCreditBytes,
                    (long long)available_predictive_credit(rate), frame->periodicRefresh, rate->predictionsSinceKey,
                    frame->textRefresh && !actualRandomAccess);
        }
        if (frame->textRefresh && !actualRandomAccess) rate->lastTextRefresh = rate->predictionsSinceKey;
        account_measured_frame(rate, *length, frame->measuredQP, actualRandomAccess);
    }
#endif
    return noErr;
}

// Serialized calls return bytes owned by the context until the next encode.
int32_t rcr_macos_encoder_encode_capture_with_recovery(void *handle, void *pixel, uint64_t sequence,
        uint32_t fps, uint32_t kbps, bool key, RCRRecoveryQuery take_recovery, void *context,
        const uint8_t **bytes, size_t *length, bool *randomAccess, RCRVTStatus *calls) {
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
        RCRVTFrame *frame = nil;
        bool prepared_image = false;
#if defined(RCR_MACOS_OVERLAP_PROBE)
        prepared_image = encoder->preconvertedFixture;
#endif
        OSStatus status = take_recovery
            ? submit_capture_with_recovery(encoder, (CVPixelBufferRef)pixel, sequence, fps, kbps,
                                            key, prepared_image, take_recovery, context, &frame, calls)
            : submit_capture(encoder, (CVPixelBufferRef)pixel, sequence, fps, kbps,
                             key, prepared_image, &frame, calls);
        if (status != noErr) return status;
        // Preserve the cold-start allowance for the initial random-access frame.
        if (dispatch_semaphore_wait(frame->done, dispatch_time(DISPATCH_TIME_NOW,
                (int64_t)calls->outputDeadlineMs * NSEC_PER_MSEC))) {
            retire_stalled_session(encoder);
            return RCRVTTimeout;
        }
        status = finish_capture(encoder, frame, bytes, length, randomAccess, calls);
#if defined(RCR_MACOS_OVERLAP_PROBE)
        if (status == noErr && encoder->measureStages && (*randomAccess || sequence % 5 == 0)) {
            const uint64_t finishedUs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / NSEC_PER_USEC;
            fprintf(stderr, "Mac encoder stages sequence=%llu key=%d prep_us=%llu setup_us=%llu "
                    "submit_us=%llu callback_us=%llu finish_us=%llu\n",
                    (unsigned long long)sequence, *randomAccess,
                    (unsigned long long)(frame->preparedUs - frame->prepareUs),
                    (unsigned long long)(frame->submitUs - frame->preparedUs),
                    (unsigned long long)(frame->returnedUs - frame->submitUs),
                    (unsigned long long)(frame->callbackUs - frame->submitUs),
                    (unsigned long long)(finishedUs - frame->callbackUs));
        }
#endif
        return status;
    }
}

int32_t rcr_macos_encoder_encode_capture(void *handle, void *pixel, uint64_t sequence,
                                        uint32_t fps, uint32_t kbps, bool key,
                                        const uint8_t **bytes, size_t *length, bool *randomAccess,
                                        RCRVTStatus *calls) {
    return rcr_macos_encoder_encode_capture_with_recovery(handle, pixel, sequence, fps, kbps, key,
                                                          NULL, NULL, bytes, length, randomAccess, calls);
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
