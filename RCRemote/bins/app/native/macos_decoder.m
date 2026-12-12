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
} RcrDecoder;

typedef struct {
    RcrDecoder *decoder;
    uint8_t *bgra;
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

    CVPixelBufferRef pixels = image;
    const uint32_t width = output->decoder->width;
    const uint32_t height = output->decoder->height;
    if (CVPixelBufferGetWidth(pixels) != width ||
        CVPixelBufferGetHeight(pixels) != height) {
        output->result = RcrUnavailable;
        return;
    }
    if (CVPixelBufferGetPixelFormatType(pixels) != kCVPixelFormatType_32BGRA) {
        RcrDecoder *decoder = output->decoder;
        if (!decoder->transfer ||
            VTPixelTransferSessionTransferImage(decoder->transfer, pixels, decoder->converted) != noErr) {
            output->result = RcrUnavailable;
            return;
        }
        pixels = decoder->converted;
    }
    if (CVPixelBufferIsPlanar(pixels) || CVPixelBufferLockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
        output->result = RcrUnavailable;
        return;
    }
    const uint8_t *src = CVPixelBufferGetBaseAddress(pixels);
    const size_t src_stride = CVPixelBufferGetBytesPerRow(pixels);
    const size_t dst_stride = (size_t)width * 4;
    if (src && src_stride >= dst_stride) {
        for (uint32_t row = 0; row < height; ++row) {
            memcpy(output->bgra + row * dst_stride, src + row * src_stride, dst_stride);
        }
        output->result = RcrFrame;
    } else {
        output->result = RcrUnavailable;
    }
    CVPixelBufferUnlockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly);
}

void rcr_vt_decoder_free(void *opaque) {
    RcrDecoder *decoder = opaque;
    if (!decoder) return;
    if (decoder->session) {
        VTDecompressionSessionInvalidate(decoder->session);
        CFRelease(decoder->session);
    }
    if (decoder->transfer) {
        VTPixelTransferSessionInvalidate(decoder->transfer);
        CFRelease(decoder->transfer);
    }
    if (decoder->converted) CVPixelBufferRelease(decoder->converted);
    if (decoder->format) CFRelease(decoder->format);
    free(decoder);
}

static void *start_decoder(RcrDecoder *decoder, int *result) {
    *result = RcrUnavailable;
    OSStatus status;
    const void *spec_keys[] = {kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder};
    const void *spec_values[] = {kCFBooleanTrue};
    CFDictionaryRef spec = CFDictionaryCreate(kCFAllocatorDefault, spec_keys, spec_values,
                                              1, &kCFTypeDictionaryKeyCallBacks,
                                              &kCFTypeDictionaryValueCallBacks);
    int32_t bgra = kCVPixelFormatType_32BGRA;
    CFNumberRef pixel_format = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &bgra);
    const void *image_keys[] = {kCVPixelBufferPixelFormatTypeKey};
    const void *image_values[] = {pixel_format};
    CFDictionaryRef attributes = pixel_format ? CFDictionaryCreate(
        kCFAllocatorDefault, image_keys, image_values, 1, &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks) : NULL;
    if (spec && (attributes || decoder->transfer)) {
        const VTDecompressionOutputCallbackRecord callback = {decode_output, NULL};
        status = VTDecompressionSessionCreate(kCFAllocatorDefault, decoder->format, spec,
                                              decoder->transfer ? NULL : attributes, &callback,
                                              &decoder->session);
    } else {
        status = -1;
    }
    if (attributes) CFRelease(attributes);
    if (pixel_format) CFRelease(pixel_format);
    if (spec) CFRelease(spec);
    if (status != noErr || !decoder->session) goto fail;

    CFTypeRef hardware = NULL;
    status = VTSessionCopyProperty(decoder->session,
        kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
        kCFAllocatorDefault, &hardware);
    const bool using_hardware = status == noErr && hardware && CFEqual(hardware, kCFBooleanTrue);
    if (hardware) CFRelease(hardware);
    if (!using_hardware) goto fail;
    *result = RcrNoOutput;
    return decoder;

fail:
    rcr_vt_decoder_free(decoder);
    return NULL;
}

// The parameter sets exclude Annex B start codes. Samples have four-byte
// NAL lengths, and output is tightly packed BGRA.
void *rcr_vt_decoder_new(uint32_t width, uint32_t height, bool hevc,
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

    return start_decoder(decoder, result);

fail:
    rcr_vt_decoder_free(decoder);
    return NULL;
}

void *rcr_vt_av1_decoder_new(uint32_t width, uint32_t height,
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
    // Let AV1 hardware return its native YUV surface. Convert for the existing
    // BGRA client path, which reads back into system memory.
    if (status != noErr || !decoder->format ||
        VTPixelTransferSessionCreate(kCFAllocatorDefault, &decoder->transfer) != noErr ||
        CVPixelBufferCreate(kCFAllocatorDefault, width, height, kCVPixelFormatType_32BGRA,
                            NULL, &decoder->converted) != kCVReturnSuccess) {
        rcr_vt_decoder_free(decoder);
        return NULL;
    }
    return start_decoder(decoder, result);
}

int rcr_vt_decoder_push(void *opaque, const uint8_t *bytes, size_t len,
                        uint8_t *bgra, size_t bgra_len) {
    RcrDecoder *decoder = opaque;
    if (!decoder || !bytes || !len || !bgra ||
        bgra_len != (size_t)decoder->width * decoder->height * 4) return RcrBadData;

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

    RcrOutput output = {decoder, bgra, RcrNoOutput};
    // With both async and temporal processing disabled, any callback for this
    // sample finishes before DecodeFrame returns. No drain or wait is needed.
    status = VTDecompressionSessionDecodeFrame(decoder->session, sample, 0, &output, NULL);
    CFRelease(sample);
    return status == noErr ? output.result : decode_status(status);
}
