// Linux hardware encoder. Each handle is driven serially by one video stream.
#include <limits.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/error.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libswscale/swscale.h>

enum { RcrH264, RcrHevc, RcrAv1 };

// Internal helpers in linux_decoder.c. The bridge links both translation units.
int rcr_vaapi_device(AVBufferRef **device, uint64_t *render_node);
int rcr_drm_map_encode(const void *frame, uint64_t node, AVBufferRef *pool,
                       AVFrame *dst, int width, int height);

typedef struct {
    AVCodecContext *codec;
    struct SwsContext *scale;
    AVFrame *nv12;
    AVFrame *surface; // VAAPI only; NVENC accepts host NV12 directly.
    AVPacket *packet;
    int64_t pts;
    uint64_t render_node;
    int need_idr;
    int mode;
} RcrEncoder;

void rcr_enc_free(void *handle)
{
    RcrEncoder *enc = handle;
    if (!enc)
        return;
    av_packet_free(&enc->packet);
    av_frame_free(&enc->surface);
    av_frame_free(&enc->nv12);
    sws_freeContext(enc->scale);
    avcodec_free_context(&enc->codec);
    free(enc);
}

static int init_vaapi(RcrEncoder *enc)
{
    AVCodecContext *ctx = enc->codec;
    AVBufferRef *device = NULL;
    if (rcr_vaapi_device(&device, &enc->render_node) < 0)
        return -1;
    ctx->hw_frames_ctx = av_hwframe_ctx_alloc(device);
    av_buffer_unref(&device);
    if (!ctx->hw_frames_ctx)
        return -1;

    AVHWFramesContext *pool = (AVHWFramesContext *)ctx->hw_frames_ctx->data;
    pool->format = AV_PIX_FMT_VAAPI;
    pool->sw_format = AV_PIX_FMT_NV12;
    pool->width = ctx->width;
    pool->height = ctx->height;
    // Older FFmpeg versions are synchronous and lack this option.
    av_opt_set_int(ctx->priv_data, "async_depth", 1, 0);
    return av_hwframe_ctx_init(ctx->hw_frames_ctx);
}

static int init_nvenc(AVCodecContext *ctx)
{
    void *opts = ctx->priv_data;
    if (av_opt_set(opts, "preset", "p1", 0) < 0 ||
        av_opt_set(opts, "tune", "ull", 0) < 0) {
        // FFmpeg builds using the older NVENC SDK preset names.
        if (av_opt_set(opts, "preset", "llhp", 0) < 0)
            return -1;
    }
    return av_opt_set_int(opts, "delay", 0, 0) < 0 ||
           av_opt_set_int(opts, "rc-lookahead", 0, 0) < 0 ||
           av_opt_set_int(opts, "zerolatency", 1, 0) < 0 ||
           av_opt_set_int(opts, "forced-idr", 1, 0) < 0 ? -1 : 0;
}

static RcrEncoder *open_encoder(int vaapi, int mode, int width, int height,
                                int fps, int kbps)
{
    static const char *const names[][2] = {
        [RcrH264] = {"h264_nvenc", "h264_vaapi"},
        [RcrHevc] = {"hevc_nvenc", "hevc_vaapi"},
        [RcrAv1] = {"av1_nvenc", "av1_vaapi"},
    };
    const char *name = names[mode][vaapi];
    const AVCodec *codec = avcodec_find_encoder_by_name(name);
    if (!codec)
        return NULL;
    RcrEncoder *enc = calloc(1, sizeof(*enc));
    if (!enc)
        return NULL;
    AVCodecContext *ctx = enc->codec = avcodec_alloc_context3(codec);
    if (!ctx)
        goto fail;
    ctx->width = width;
    ctx->height = height;
    ctx->time_base = (AVRational){1, fps};
    ctx->framerate = (AVRational){fps, 1};
    ctx->bit_rate = (int64_t)kbps * 1000;
    ctx->gop_size = fps * 2;
    ctx->max_b_frames = 0;
    ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    // Keep parameter sets or AV1 sequence headers in-band for random access.
    ctx->flags &= ~AV_CODEC_FLAG_GLOBAL_HEADER;
    ctx->pix_fmt = vaapi ? AV_PIX_FMT_VAAPI : AV_PIX_FMT_NV12;
    if ((vaapi ? init_vaapi(enc) : init_nvenc(ctx)) < 0 ||
        avcodec_open2(ctx, codec, NULL) < 0)
        goto fail;

    enc->packet = av_packet_alloc();
    enc->nv12 = av_frame_alloc();
    if (vaapi)
        enc->surface = av_frame_alloc();
    if (!enc->packet || !enc->nv12 || (vaapi && !enc->surface))
        goto fail;
    enc->nv12->format = AV_PIX_FMT_NV12;
    enc->nv12->width = width;
    enc->nv12->height = height;
    if (av_frame_get_buffer(enc->nv12, 32) < 0)
        goto fail;
    enc->scale = sws_getContext(width, height, AV_PIX_FMT_RGB24,
                                width, height, AV_PIX_FMT_NV12,
                                SWS_FAST_BILINEAR, NULL, NULL, NULL);
    if (!enc->scale)
        goto fail;
    enc->need_idr = 1;
    enc->mode = mode;
    return enc;

fail:
    rcr_enc_free(enc);
    return NULL;
}

static void *encoder_new(int mode, int width, int height, int fps, int kbps)
{
    if (width <= 0 || height <= 0 || (width & 1) || (height & 1) ||
        width > INT_MAX / 3 || fps <= 0 || fps > INT_MAX / 2 || kbps <= 0 ||
        av_image_check_size(width, height, 0, NULL) < 0)
        return NULL;
    RcrEncoder *enc = open_encoder(1, mode, width, height, fps, kbps);
    return enc ? enc : open_encoder(0, mode, width, height, fps, kbps);
}

void *rcr_enc_new(int hevc, int width, int height, int fps, int kbps)
{
    return encoder_new(hevc ? RcrHevc : RcrH264, width, height, fps, kbps);
}

void *rcr_enc_new_av1(int width, int height, int fps, int kbps)
{
    return encoder_new(RcrAv1, width, height, fps, kbps);
}

int rcr_enc_available(int hevc)
{
    // Codec registration alone says nothing about installed GPUs or drivers.
    void *handle = rcr_enc_new(hevc, 1280, 720, 30, 3000);
    if (!handle)
        return 0;
    rcr_enc_free(handle);
    return 1;
}

// AV1 keyframes need a sized sequence-header OBU so receivers can join or
// recover without out-of-band parameters.
static int av1_has_sequence_header(const uint8_t *data, size_t len)
{
    while (len) {
        const uint8_t header = *data++;
        --len;
        if ((header & 0x83) != 0x02)
            return 0;
        if (header & 4) {
            if (!len) return 0;
            ++data;
            --len;
        }
        uint64_t size = 0;
        for (unsigned shift = 0;; shift += 7) {
            if (!len || shift == 56) return 0;
            const uint8_t byte = *data++;
            --len;
            size |= (uint64_t)(byte & 0x7f) << shift;
            if (!(byte & 0x80)) break;
        }
        if (size > len) return 0;
        if (((header >> 3) & 15) == 1) return size != 0;
        data += (size_t)size;
        len -= (size_t)size;
    }
    return 0;
}

static int encode_frame(RcrEncoder *enc, AVFrame *frame, int force_idr,
                        unsigned char *out, int capacity, int *key)
{
    frame->pts = enc->pts;
    frame->pict_type = (force_idr || enc->need_idr) ? AV_PICTURE_TYPE_I
                                                    : AV_PICTURE_TYPE_NONE;
    int ret = avcodec_send_frame(enc->codec, frame);
    if (ret < 0)
        return -1;
    enc->pts++;
    enc->need_idr = 0;

    // These encoders return one access unit per frame. A delayed packet's
    // key flag belongs to the output, not necessarily the current input.
    AVPacket *pkt = enc->packet;
    ret = avcodec_receive_packet(enc->codec, pkt);
    if (ret == AVERROR(EAGAIN))
        return 0;
    if (ret < 0 || pkt->size <= 0 || pkt->size > capacity) {
        enc->need_idr = 1; // A dropped reference invalidates subsequent deltas.
        av_packet_unref(pkt);
        return -1;
    }
    if (enc->mode == RcrAv1 && (pkt->flags & AV_PKT_FLAG_KEY) &&
        !av1_has_sequence_header(pkt->data, pkt->size)) {
        enc->need_idr = 1;
        av_packet_unref(pkt);
        return -1;
    }
    int size = pkt->size;
    memcpy(out, pkt->data, size);
    if (key)
        *key = !!(pkt->flags & AV_PKT_FLAG_KEY);
    av_packet_unref(pkt);
    return size;
}

int rcr_encode(void *handle, const unsigned char *rgb24, int force_idr,
               unsigned char *out, int capacity, int *key)
{
    RcrEncoder *enc = handle;
    if (key) *key = 0;
    if (!enc || !rgb24 || !out || capacity <= 0) return -1;

    AVFrame *frame = enc->nv12;
    const uint8_t *src[4] = {rgb24};
    const int stride[4] = {frame->width * 3};
    if (av_frame_make_writable(frame) < 0 ||
        sws_scale(enc->scale, src, stride, 0, frame->height,
                  frame->data, frame->linesize) != frame->height) return -1;

    if (enc->surface) {
        frame = enc->surface;
        if (av_hwframe_get_buffer(enc->codec->hw_frames_ctx, frame, 0) < 0 ||
            av_hwframe_transfer_data(frame, enc->nv12, 0) < 0) {
            av_frame_unref(frame);
            return -1;
        }
    }
    int ret = encode_frame(enc, frame, force_idr, out, capacity, key);
    if (enc->surface) av_frame_unref(frame);
    return ret;
}

// -2 means the frame could not be imported; the encoder has not consumed it.
// Imported frames retain references to their VAAPI surface and exported FDs.
int rcr_encode_drm_v1(void *handle, const void *source, int force_idr,
                      unsigned char *out, int capacity, int *key)
{
    RcrEncoder *enc = handle;
    if (key) *key = 0;
    if (!enc || !out || capacity <= 0) return -1;
    if (!enc->surface) return -2;
    if (rcr_drm_map_encode(source, enc->render_node, enc->codec->hw_frames_ctx,
                           enc->surface, enc->codec->width, enc->codec->height) < 0) {
        av_frame_unref(enc->surface);
        return -2;
    }
    int ret = encode_frame(enc, enc->surface, force_idr, out, capacity, key);
    av_frame_unref(enc->surface);
    return ret;
}

int rcr_enc_av1_available(void)
{
    enum { Width = 1280, Height = 720, Capacity = Width * Height * 4 };
    RcrEncoder *enc = rcr_enc_new_av1(Width, Height, 30, 3000);
    if (!enc) return 0;

    unsigned char *rgb = calloc(Width * Height, 3);
    unsigned char *output = malloc(Capacity);
    int available = 0;
    if (rgb && output) {
        for (int i = 0; i < 8; ++i) {
            int key;
            int result = rcr_encode(enc, rgb, i == 0, output, Capacity, &key);
            if (result < 0) break;
            if (result > 0 && key) {
                available = 1;
                break;
            }
        }
    }
    free(output);
    free(rgb);
    rcr_enc_free(enc);
    return available;
}
