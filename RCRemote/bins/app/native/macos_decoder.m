#include <CoreFoundation/CoreFoundation.h>
#include <CoreMedia/CoreMedia.h>
#include <CoreVideo/CoreVideo.h>
#include <VideoToolbox/VideoToolbox.h>
#include <VideoToolbox/VTPixelTransferSession.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

enum {
    RcrNoOutput = 0,
    RcrFrame = 1,
    RcrBadData = 2,
    RcrUnavailable = -1,
};

typedef struct {
    VTDecompressionSessionRef session;
    CMVideoFormatDescriptionRef format;
    uint32_t width, height;
    VTPixelTransferSessionRef transfer;
    CVPixelBufferRef converted;
    bool native_format, surface, submitted;
} RcrDecoder;

typedef struct {
    CVPixelBufferRef pixels;
    int result;
} RcrOutput;

bool rcr_vt_decoder_available(bool hevc) {
    return VTIsHardwareDecodeSupported(hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264);
}

// The registered CoreMedia FourCC keeps builds compatible with older SDKs.
static const CMVideoCodecType RcrCodecAV1 = 0x61763031; // av01

bool rcr_vt_av1_decoder_available(void) {
    return VTIsHardwareDecodeSupported(RcrCodecAV1);
}

static int decode_status(OSStatus status) {
    return status == kVTVideoDecoderBadDataErr ? RcrBadData : RcrUnavailable;
}

static void decode_output(void *output_ref, void *frame_ref, OSStatus status,
                          VTDecodeInfoFlags flags, CVImageBufferRef image,
                          CMTime time, CMTime duration) {
    (void)output_ref;
    (void)time;
    (void)duration;
    RcrOutput *output = frame_ref;
    if (status != noErr) {
        output->result = decode_status(status);
        return;
    }
    if (!image || (flags & kVTDecodeInfo_FrameDropped)) return;

    if (output->pixels) CVPixelBufferRelease(output->pixels);
    output->pixels = CVPixelBufferRetain(image);
    output->result = RcrFrame;
}

void rcr_vt_frame_release(CVPixelBufferRef pixels) {
    CVPixelBufferRelease(pixels);
}

bool rcr_macos_video_nv12_read_bgra(CVPixelBufferRef pixels, uint8_t *bgra);

int rcr_vt_frame_read_bgra(void *opaque, CVPixelBufferRef pixels,
                           uint8_t *bgra, size_t len) {
    RcrDecoder *decoder = opaque;
    const size_t width = CVPixelBufferGetWidth(pixels);
    const size_t height = CVPixelBufferGetHeight(pixels);
    const size_t dst_stride = width * 4;
    if (!bgra || len != dst_stride * height) return RcrBadData;
    // The Metal and CPU presentations use the same matrix, range and chroma
    // sampling for supported NV12. VideoToolbox handles other pixel layouts.
    if (rcr_macos_video_nv12_read_bgra(pixels, bgra)) return RcrFrame;

    // The decode thread reuses its transfer session. An exceptional readback
    // of a published frame has its own scratch state, independent of decoding.
    VTPixelTransferSessionRef transfer = decoder ? decoder->transfer : NULL;
    CVPixelBufferRef converted = decoder ? decoder->converted : NULL;
    int result = RcrUnavailable;
    if (CVPixelBufferGetPixelFormatType(pixels) != kCVPixelFormatType_32BGRA) {
        if (!transfer && VTPixelTransferSessionCreate(kCFAllocatorDefault, &transfer) != noErr)
            goto done;
        if (!converted && CVPixelBufferCreate(kCFAllocatorDefault, width, height,
                kCVPixelFormatType_32BGRA, NULL, &converted) != kCVReturnSuccess)
            goto done;
        if (VTPixelTransferSessionTransferImage(transfer, pixels, converted) != noErr)
            goto done;
        pixels = converted;
    }
    if (CVPixelBufferIsPlanar(pixels) ||
        CVPixelBufferLockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess)
        goto done;

    const uint8_t *src = CVPixelBufferGetBaseAddress(pixels);
    const size_t src_stride = CVPixelBufferGetBytesPerRow(pixels);
    if (src && src_stride >= dst_stride) {
        for (size_t row = 0; row < height; ++row) {
            memcpy(bgra + row * dst_stride, src + row * src_stride, dst_stride);
        }
        result = RcrFrame;
    }
    CVPixelBufferUnlockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly);

done:
    if (decoder) {
        decoder->transfer = transfer;
        decoder->converted = converted;
    } else {
        if (transfer) {
            VTPixelTransferSessionInvalidate(transfer);
            CFRelease(transfer);
        }
        if (converted) CVPixelBufferRelease(converted);
    }
    return result;
}

static void close_session(RcrDecoder *decoder) {
    if (decoder->session) {
        VTDecompressionSessionInvalidate(decoder->session);
        CFRelease(decoder->session);
        decoder->session = NULL;
    }
}

void rcr_vt_decoder_free(void *opaque) {
    RcrDecoder *decoder = opaque;
    if (!decoder) return;
    close_session(decoder);
    if (decoder->transfer) {
        VTPixelTransferSessionInvalidate(decoder->transfer);
        CFRelease(decoder->transfer);
    }
    if (decoder->converted) CVPixelBufferRelease(decoder->converted);
    if (decoder->format) CFRelease(decoder->format);
    free(decoder);
}

static bool create_session(RcrDecoder *decoder, bool native_format, bool surface) {
    const void *spec_keys[] = {kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder};
    const void *spec_values[] = {kCFBooleanTrue};
    CFDictionaryRef spec = CFDictionaryCreate(kCFAllocatorDefault, spec_keys, spec_values,
                                              1, &kCFTypeDictionaryKeyCallBacks,
                                              &kCFTypeDictionaryValueCallBacks);
    CFMutableDictionaryRef attributes = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks);
    bool ready = spec && attributes;
    if (ready && !native_format) {
        int32_t bgra = kCVPixelFormatType_32BGRA;
        CFNumberRef pixel_format = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &bgra);
        if (pixel_format) {
            CFDictionarySetValue(attributes, kCVPixelBufferPixelFormatTypeKey, pixel_format);
            CFRelease(pixel_format);
        } else {
            ready = false;
        }
    }
    if (ready && surface) {
        CFDictionaryRef empty = CFDictionaryCreate(kCFAllocatorDefault, NULL, NULL, 0,
            &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
        if (empty) {
            CFDictionarySetValue(attributes, kCVPixelBufferIOSurfacePropertiesKey, empty);
            CFDictionarySetValue(attributes, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);
            CFRelease(empty);
        } else {
            ready = false;
        }
    }
    OSStatus status = -1;
    if (ready) {
        const VTDecompressionOutputCallbackRecord callback = {decode_output, NULL};
        status = VTDecompressionSessionCreate(kCFAllocatorDefault, decoder->format, spec,
                                              native_format && !surface ? NULL : attributes, &callback,
                                              &decoder->session);
    }
    if (attributes) CFRelease(attributes);
    if (spec) CFRelease(spec);
    if (status == noErr && decoder->session) {
        CFTypeRef hardware = NULL;
        status = VTSessionCopyProperty(decoder->session,
            kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
            kCFAllocatorDefault, &hardware);
        const bool using_hardware = status == noErr && hardware && CFEqual(hardware, kCFBooleanTrue);
        if (hardware) CFRelease(hardware);
        if (using_hardware) {
            decoder->native_format = native_format;
            decoder->surface = surface;
            return true;
        }
    }
    close_session(decoder);
    return false;
}

static void *start_decoder(RcrDecoder *decoder, bool native_format, bool surface, int *result) {
    if ((surface && create_session(decoder, native_format, true)) ||
        create_session(decoder, native_format, false)) {
        *result = RcrNoOutput;
        return decoder;
    }
    *result = RcrUnavailable;
    rcr_vt_decoder_free(decoder);
    return NULL;
}

// The parameter sets exclude Annex B start codes. Samples have four-byte
// NAL lengths.
void *rcr_vt_decoder_new(uint32_t width, uint32_t height, bool hevc, bool surface,
                         const uint8_t *vps, size_t vps_len, const uint8_t *sps,
                         size_t sps_len, const uint8_t *pps, size_t pps_len,
                         int *result) {
    *result = RcrUnavailable;
    if (width < 16 || width > 4096 || height < 16 || height > 4096 ||
        (width & 1) || (height & 1) || width * height > 4096u * 2304u) return NULL;
    if (!sps || !sps_len || !pps || !pps_len || (hevc && (!vps || !vps_len))) {
        *result = RcrBadData;
        return NULL;
    }

    if (!rcr_vt_decoder_available(hevc)) {
        *result = RcrUnavailable;
        return NULL;
    }
    RcrDecoder *decoder = calloc(1, sizeof(*decoder));
    if (!decoder) {
        *result = RcrUnavailable;
        return NULL;
    }
    decoder->width = width;
    decoder->height = height;

    const uint8_t *sets[] = {sps, pps};
    const size_t sizes[] = {sps_len, pps_len};
    OSStatus status;
    if (hevc) {
        const uint8_t *hevc_sets[] = {vps, sps, pps};
        const size_t hevc_sizes[] = {vps_len, sps_len, pps_len};
        status = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            kCFAllocatorDefault, 3, hevc_sets, hevc_sizes, 4, NULL, &decoder->format);
    } else {
        status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
            kCFAllocatorDefault, 2, sets, sizes, 4, &decoder->format);
    }
    *result = RcrBadData;
    if (status != noErr || !decoder->format) goto fail;
    const CMVideoDimensions coded = CMVideoFormatDescriptionGetDimensions(decoder->format);
    const CGSize visible = CMVideoFormatDescriptionGetPresentationDimensions(decoder->format, false, true);
    if (coded.width > 4096 || coded.height > 4096) {
        *result = RcrUnavailable;
        goto fail;
    }
    if (visible.width != width || visible.height != height ||
        coded.width < (int32_t)width || coded.height < (int32_t)height ||
        coded.width - (int32_t)width >= 64 || coded.height - (int32_t)height >= 64) goto fail;

    return start_decoder(decoder, false, surface, result);

fail:
    rcr_vt_decoder_free(decoder);
    return NULL;
}

void *rcr_vt_av1_decoder_new(uint32_t width, uint32_t height, bool surface,
                             const uint8_t *config, size_t config_len, int *result) {
    *result = RcrUnavailable;
    if (!rcr_vt_av1_decoder_available() ||
        width < 16 || width > 4096 || height < 16 || height > 4096 ||
        (width & 1) || (height & 1) || width * height > 4096u * 2304u) return NULL;
    if (!config || config_len <= 4 || config_len > 65539 || config[0] != 0x81) {
        *result = RcrBadData;
        return NULL;
    }
    RcrDecoder *decoder = calloc(1, sizeof(*decoder));
    if (!decoder) return NULL;
    decoder->width = width;
    decoder->height = height;

    CFDataRef data = CFDataCreate(kCFAllocatorDefault, config, (CFIndex)config_len);
    const void *atom_keys[] = {CFSTR("av1C")};
    const void *atom_values[] = {data};
    CFDictionaryRef atoms = data ? CFDictionaryCreate(
        kCFAllocatorDefault, atom_keys, atom_values, 1,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks) : NULL;
    const void *extension_keys[] = {kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms};
    const void *extension_values[] = {atoms};
    CFDictionaryRef extensions = atoms ? CFDictionaryCreate(
        kCFAllocatorDefault, extension_keys, extension_values, 1,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks) : NULL;
    OSStatus status = extensions ? CMVideoFormatDescriptionCreate(
        kCFAllocatorDefault, RcrCodecAV1, width, height, extensions, &decoder->format) : -1;
    if (extensions) CFRelease(extensions);
    if (atoms) CFRelease(atoms);
    if (data) CFRelease(data);
    if (status != noErr || !decoder->format) {
        rcr_vt_decoder_free(decoder);
        return NULL;
    }
    // Let AV1 hardware return its native YUV surface.
    return start_decoder(decoder, true, surface, result);
}

static int decode_sample(RcrDecoder *decoder, CMSampleBufferRef sample,
                         CVPixelBufferRef *pixels) {
    RcrOutput output = {NULL, RcrNoOutput};
    // With both async and temporal processing disabled, any callback for this
    // sample finishes before DecodeFrame returns. No drain or wait is needed.
    OSStatus status = VTDecompressionSessionDecodeFrame(decoder->session, sample, 0, &output, NULL);
    const int result = status == noErr ? output.result : decode_status(status);
    if (result == RcrFrame && output.pixels &&
        CVPixelBufferGetWidth(output.pixels) == decoder->width &&
        CVPixelBufferGetHeight(output.pixels) == decoder->height) {
        *pixels = output.pixels;
        return RcrFrame;
    }
    if (output.pixels) CVPixelBufferRelease(output.pixels);
    return result == RcrFrame ? RcrUnavailable : result;
}

int rcr_vt_decoder_push(void *opaque, const uint8_t *bytes, size_t len,
                        CVPixelBufferRef *pixels) {
    RcrDecoder *decoder = opaque;
    if (!pixels) return RcrBadData;
    *pixels = NULL;
    if (!decoder || !decoder->session || !bytes || !len) return RcrBadData;

    CMBlockBufferRef block = NULL;
    OSStatus status = CMBlockBufferCreateWithMemoryBlock(kCFAllocatorDefault, NULL, len,
        kCFAllocatorDefault, NULL, 0, len, kCMBlockBufferAssureMemoryNowFlag, &block);
    if (status != noErr) return RcrUnavailable;
    status = CMBlockBufferReplaceDataBytes(bytes, block, 0, len);
    CMSampleBufferRef sample = NULL;
    if (status == noErr) {
        status = CMSampleBufferCreateReady(kCFAllocatorDefault, block, decoder->format,
                                           1, 0, NULL, 1, &len, &sample);
    }
    CFRelease(block);
    if (status != noErr) return RcrUnavailable;

    int result = decode_sample(decoder, sample, pixels);
    if (!decoder->submitted && decoder->surface && result == RcrUnavailable) {
        // Some decoders negotiate their pixel buffer pool on the first frame.
        // A fresh session can retry that same keyframe with the CPU attributes.
        close_session(decoder);
        if (create_session(decoder, decoder->native_format, false))
            result = decode_sample(decoder, sample, pixels);
    }
    decoder->submitted = true;
    CFRelease(sample);
    return result;
}
