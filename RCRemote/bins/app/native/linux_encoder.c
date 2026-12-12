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

typedef struct {
    AVCodecContext *codec;
    struct SwsContext *scale;
    AVFrame *nv12;
    AVFrame *surface; // VAAPI only; NVENC accepts host NV12 directly.
    AVPacket *packet;
    int64_t pts;
    int need_idr;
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

static int init_vaapi(AVCodecContext *ctx)
{
    AVBufferRef *device = NULL;
    if (av_hwdevice_ctx_create(&device, AV_HWDEVICE_TYPE_VAAPI, getenv("RCR_VAAPI_DEVICE"), NULL, 0) < 0)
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

static RcrEncoder *open_encoder(int vaapi, int hevc, int width, int height,
                                int fps, int kbps)
{
    const char *name = vaapi ? (hevc ? "hevc_vaapi" : "h264_vaapi")
                             : (hevc ? "hevc_nvenc" : "h264_nvenc");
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
    // Both backends emit Annex B with in-band parameter sets at each IDR
    // when global headers are disabled (NVENC repeatSPSPPS).
    ctx->flags &= ~AV_CODEC_FLAG_GLOBAL_HEADER;
    ctx->pix_fmt = vaapi ? AV_PIX_FMT_VAAPI : AV_PIX_FMT_NV12;
    if ((vaapi ? init_vaapi(ctx) : init_nvenc(ctx)) < 0 ||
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
    return enc;

fail:
    rcr_enc_free(enc);
    return NULL;
}

void *rcr_enc_new(int hevc, int width, int height, int fps, int kbps)
{
    if (width <= 0 || height <= 0 || (width & 1) || (height & 1) ||
        width > INT_MAX / 3 || fps <= 0 || fps > INT_MAX / 2 || kbps <= 0 ||
        av_image_check_size(width, height, 0, NULL) < 0)
        return NULL;
    RcrEncoder *enc = open_encoder(1, hevc, width, height, fps, kbps);
    return enc ? enc : open_encoder(0, hevc, width, height, fps, kbps);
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

int rcr_encode(void *handle, const unsigned char *rgb24, int force_idr,
               unsigned char *out, int capacity, int *key)
{
    RcrEncoder *enc = handle;
    if (key)
        *key = 0;
    if (!enc || !rgb24 || !out || capacity <= 0)
        return -1;

    AVFrame *frame = enc->nv12;
    const uint8_t *src[4] = {rgb24};
    const int stride[4] = {frame->width * 3};
    if (av_frame_make_writable(frame) < 0 ||
        sws_scale(enc->scale, src, stride, 0, frame->height,
                  frame->data, frame->linesize) != frame->height)
        return -1;

    if (enc->surface) {
        frame = enc->surface;
        if (av_hwframe_get_buffer(enc->codec->hw_frames_ctx, frame, 0) < 0 ||
            av_hwframe_transfer_data(frame, enc->nv12, 0) < 0) {
            av_frame_unref(frame);
            return -1;
        }
    }
    frame->pts = enc->pts;
    frame->pict_type = (force_idr || enc->need_idr) ? AV_PICTURE_TYPE_I
                                                    : AV_PICTURE_TYPE_NONE;
    int ret = avcodec_send_frame(enc->codec, frame);
    if (enc->surface)
        av_frame_unref(frame);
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
    int size = pkt->size;
    memcpy(out, pkt->data, size);
    if (key)
        *key = !!(pkt->flags & AV_PKT_FLAG_KEY);
    av_packet_unref(pkt);
    return size;
}
