// Optional Linux decoder: libavcodec, libavutil and libswscale only.
// One serialized handle per stream, one Annex B access unit or low-overhead AV1 temporal unit per call.
#include <errno.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libswscale/swscale.h>

enum { MAX_PIXELS = 4096 * 2304, MAX_PACKET = 72 * 1024 * 1024 };

typedef struct {
    const AVCodec *codec;
    AVCodecContext *ctx;
    enum AVPixelFormat format;
    AVPacket *packet;
    AVFrame *hw, *cpu, *packed;
    struct SwsContext *sws;
    int first_packet;
} RcrDecoder;

static enum AVPixelFormat select_format(AVCodecContext *ctx,
                                         const enum AVPixelFormat *formats) {
    const RcrDecoder *d = ctx->opaque;
    // Check coded dimensions before the accelerator allocates its surface pool.
    if (ctx->coded_width <= 0 || ctx->coded_width > 4096 ||
        ctx->coded_height <= 0 || ctx->coded_height > 4096)
        return AV_PIX_FMT_NONE;
    for (; *formats != AV_PIX_FMT_NONE; ++formats)
        if (*formats == d->format) return *formats;
    return AV_PIX_FMT_NONE; // Never accept FFmpeg's software fallback.
}

static int open_device(RcrDecoder *d, enum AVHWDeviceType type) {
    const AVCodecHWConfig *cfg;
    for (int i = 0; (cfg = avcodec_get_hw_config(d->codec, i)); ++i) {
        if (cfg->device_type == type &&
            (cfg->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX)) break;
    }
    if (!cfg) return 0;
    AVCodecContext *ctx = avcodec_alloc_context3(d->codec);
    if (!ctx) return 0;
    d->format = cfg->pix_fmt;
    ctx->opaque = d;
    ctx->get_format = select_format;
    ctx->thread_count = 1;
    ctx->max_pixels = MAX_PIXELS;
    if (av_hwdevice_ctx_create(&ctx->hw_device_ctx, type, type == AV_HWDEVICE_TYPE_VAAPI ? getenv("RCR_VAAPI_DEVICE") : NULL, NULL, 0) < 0 ||
        avcodec_open2(ctx, d->codec, NULL) < 0) {
        avcodec_free_context(&ctx);
        return 0;
    }
    d->ctx = ctx;
    return 1;
}

void rcr_dec_free(void *opaque) {
    RcrDecoder *d = opaque;
    if (!d) return;
    av_packet_free(&d->packet);
    av_frame_free(&d->hw);
    av_frame_free(&d->cpu);
    av_frame_free(&d->packed);
    sws_freeContext(d->sws);
    avcodec_free_context(&d->ctx);
    free(d);
}

static void *decoder_new(const AVCodec *codec) {
    RcrDecoder *d = calloc(1, sizeof(*d));
    if (!d) return NULL;
    d->codec = codec;
    d->packet = av_packet_alloc();
    d->hw = av_frame_alloc();
    d->cpu = av_frame_alloc();
    d->packed = av_frame_alloc();
    d->first_packet = 1;
    if (!d->codec || !d->packet || !d->hw || !d->cpu || !d->packed ||
        (!open_device(d, AV_HWDEVICE_TYPE_VAAPI) &&
         !open_device(d, AV_HWDEVICE_TYPE_CUDA))) {
        rcr_dec_free(d);
        return NULL;
    }
    return d;
}

void *rcr_dec_new(int hevc) {
    return decoder_new(avcodec_find_decoder(hevc ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264));
}

void *rcr_dec_new_av1(void) {
    // The native AV1 decoder exposes hardware configurations. libdav1d is CPU-only.
    return decoder_new(avcodec_find_decoder_by_name("av1"));
}

static int convert_frame(RcrDecoder *d, int w, int h) {
    AVFrame *hw = d->hw, *cpu = d->cpu, *out = d->packed;
    if (hw->format != d->format || !hw->hw_frames_ctx ||
        hw->width != w || hw->height != h || hw->decode_error_flags ||
        (hw->flags & AV_FRAME_FLAG_CORRUPT)) return -1;
    if (av_hwframe_transfer_data(cpu, hw, 0) < 0 ||
        cpu->width != w || cpu->height != h) return -1;

    // Keep SIMD row padding private; the caller only provides w*h*4 bytes.
    if (!out->data[0] || out->width != w || out->height != h) {
        av_frame_unref(out);
        out->format = AV_PIX_FMT_BGRA;
        out->width = w;
        out->height = h;
        if (av_frame_get_buffer(out, 32) < 0) return -1;
    }
    d->sws = sws_getCachedContext(d->sws, w, h, cpu->format, w, h,
                                  AV_PIX_FMT_BGRA, SWS_BILINEAR, NULL, NULL, NULL);
    if (!d->sws) return -1;
    int matrix = hw->colorspace == AVCOL_SPC_BT709 ? SWS_CS_ITU709 : SWS_CS_DEFAULT;
    if (hw->colorspace == AVCOL_SPC_BT2020_NCL) matrix = SWS_CS_BT2020;
    const int *coeff = sws_getCoefficients(matrix);
    if (sws_setColorspaceDetails(d->sws, coeff, hw->color_range == AVCOL_RANGE_JPEG,
                                 coeff, 1, 0, 1 << 16, 1 << 16) < 0) return -1;
    return sws_scale(d->sws, (const uint8_t *const *)cpu->data, cpu->linesize,
                     0, h, out->data, out->linesize) == h ? 1 : -1;
}

static int submit(RcrDecoder *d, int w, int h) {
    // Every call drains to EAGAIN, so send must accept the next packet.
    if (avcodec_send_packet(d->ctx, d->packet) < 0) return -1;
    int result = 0;
    for (;;) {
        int ret = avcodec_receive_frame(d->ctx, d->hw);
        if (ret == AVERROR(EAGAIN)) return result;
        if (ret < 0) return -1;
        result = convert_frame(d, w, h);
        av_frame_unref(d->cpu);
        av_frame_unref(d->hw);
        if (result < 0) return -1;
    }
}

// 1: newest available frame, 0: accepted but delayed, -1: failure.
// On 0 or -1 the caller's tightly packed BGRA buffer is untouched.
int rcr_decode(void *opaque, const unsigned char *input, int len,
               unsigned char *bgra, int width, int height) {
    RcrDecoder *d = opaque;
    if (!d || !d->ctx || !input || !bgra || len <= 0 || len > MAX_PACKET ||
        width < 16 || width > 4096 || height < 16 || height > 4096 ||
        ((width | height) & 1) || width * height > MAX_PIXELS) return -1;
    if (d->codec->id != AV_CODEC_ID_AV1) {
        int i = 0;
        while (i < len && !input[i]) ++i;
        if (i < 2 || i >= len - 1 || input[i] != 1) return -1;
    }

    // av_new_packet supplies the zero padding required by libavcodec.
    if (av_new_packet(d->packet, len) < 0) return -1;
    memcpy(d->packet->data, input, len);
    int result = submit(d, width, height);
    // Device creation alone does not establish codec/profile support. Retry
    // only the initial access unit: later packets may depend on lost references.
    if (result < 0 && d->first_packet && d->format == AV_PIX_FMT_VAAPI) {
        avcodec_free_context(&d->ctx);
        if (open_device(d, AV_HWDEVICE_TYPE_CUDA)) result = submit(d, width, height);
    }
    d->first_packet = 0;
    av_packet_unref(d->packet);
    if (result == 1) {
        for (int y = 0; y < height; ++y)
            memcpy(bgra + y * width * 4, d->packed->data[0] + y * d->packed->linesize[0],
                   width * 4);
    }
    return result;
}

// Synthetic 320x240 gray IDRs (x264 High / x265 Main, 8-bit 4:2:0,
// zerolatency, no SEI). Probe the full path, not just driver enumeration.
static const unsigned char probe_h264[] =
    "\x00\x00\x00\x01\x67\x64\x00\x0d\xac\xb2\x02\x83\xf4\x20\x00\x00"
    "\x03\x00\x20\x00\x00\x06\x51\xe2\x85\x49\x00\x00\x00\x01\x68\xeb"
    "\xc3\xcb\x22\xc0\x00\x00\x01\x65\x88\x84\x04\xbf\xfe\xf7\xb3\x3d"
    "\x5a\xee\xa1\x1c\x5a\x5e\x63\xd4\x44\xba\x75\x80\x07\x39\x5c\x4b"
    "\x80\x00\xc5\x8b\x43\xbe\x01\x15\x48\x6f\x1c\xf2\xa0\x46\x40\x00"
    "\x05\x94\x42\x70\xe3\xf0\x56\xb4\x40\x08\xb3\x10\x11";
static const unsigned char probe_hevc[] =
    "\x00\x00\x00\x01\x40\x01\x0c\x01\xff\xff\x01\x60\x00\x00\x03\x00"
    "\x90\x00\x00\x03\x00\x00\x03\x00\x3c\x92\x80\x90\x00\x00\x00\x01"
    "\x42\x01\x01\x01\x60\x00\x00\x03\x00\x90\x00\x00\x03\x00\x00\x03"
    "\x00\x3c\xa0\x0a\x08\x0f\x16\x59\x2a\x49\x32\xb8\x04\x00\x00\x0f"
    "\xa0\x00\x01\xd4\xc0\x20\x00\x00\x00\x01\x44\x01\xc1\x72\xb4\x22"
    "\x40\x00\x00\x00\x01\x28\x01\xaf\x78\xeb\xe6\xd1\x53\x77\x70\xc6"
    "\x23\x34\x9b\x60\x33\xc2\x2e\x4a\x00\x00\x03\x00\x00\x03\x00\x00"
    "\x03\x00\x00\x03\x00\x00\x03\x00\x01\x5b";

int rcr_dec_available(int hevc) {
    RcrDecoder *d = rcr_dec_new(hevc);
    if (!d) return 0;
    unsigned char *pixels = malloc(320 * 240 * 4);
    const unsigned char *sample = hevc ? probe_hevc : probe_h264;
    int len = (hevc ? sizeof(probe_hevc) : sizeof(probe_h264)) - 1;
    int ok = pixels && rcr_decode(d, sample, len, pixels, 320, 240) == 1;
    free(pixels);
    rcr_dec_free(d);
    return ok;
}

// Synthetic 320x240 gray keyframe, libaom Main 8-bit 4:2:0, low-overhead OBUs.
int rcr_dec_av1_available(void) {
    static const unsigned char sample[] =
        "\x12\x00\x0a\x0b\x00\x00\x00\x04\x3c\xff\xbc\xda\xf9\x00\x40\x32"
        "\x16\x10\x00\x84\x00\x00\x00\x80\x00\x20\x08\xfa\xe7\x1a\x53\x9c"
        "\x9a\x81\x26\x05\xff\x94\x3c";
    RcrDecoder *d = rcr_dec_new_av1();
    if (!d) return 0;
    unsigned char *pixels = malloc(320 * 240 * 4);
    int ok = pixels && rcr_decode(d, sample, sizeof(sample) - 1, pixels, 320, 240) == 1;
    free(pixels);
    rcr_dec_free(d);
    return ok;
}
