// Older glibc headers expose RTLD_DEFAULT only with GNU extensions.
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
// Optional Linux decoder: libavcodec, libavutil and libswscale only.
// One serialized handle per stream, one Annex B access unit or low-overhead AV1 temporal unit per call.
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#include <libavcodec/avcodec.h>
#include <libavutil/dict.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <libswscale/swscale.h>

enum { MAX_PIXELS = 4096 * 2304, MAX_PACKET = 72 * 1024 * 1024, MAX_EXPORTS = 4 };
#define RCR_FOURCC(a,b,c,d) ((uint32_t)(a) | ((uint32_t)(b) << 8) | \
                            ((uint32_t)(c) << 16) | ((uint32_t)(d) << 24))
#define RCR_MOD_INVALID ((UINT64_C(1) << 56) - 1)

typedef int (*RcrSyncSurface)(void *display, uint32_t surface);

// Private ABI shared with linux_video.rs. Plane FDs are borrowed from the
// opaque frame returned by rcr_decode_drm_v1, including when both planes share an FD.
typedef struct {
    uint64_t modifier;
    int32_t fd, offset, pitch;
    uint32_t fourcc;
} RcrDmaPlane;

typedef struct {
    uint64_t render_node;
    uint32_t width, height, matrix, full_range;
    RcrDmaPlane planes[2];
} RcrDmaDesc;

typedef struct {
    AVFrame *surface, *drm;
    uint64_t render_node;
} RcrDmaFrame;

typedef struct {
    const AVCodec *codec;
    AVCodecContext *ctx;
    enum AVPixelFormat format;
    AVPacket *packet;
    AVFrame *hw, *latest, *cpu, *packed;
    AVBufferRef *budget;
    struct SwsContext *sws;
    RcrSyncSurface sync_surface;
    uint64_t render_node;
    int packed_ready;
    int first_packet;
} RcrDecoder;

static int open_render_node(AVBufferRef **device, const char *path, uint64_t *render_node) {
    int fd = open(path, O_RDWR | O_CLOEXEC | O_NONBLOCK);
    if (fd < 0) return AVERROR(errno);
    struct stat info;
    int ret = AVERROR(ENODEV);
    if (fstat(fd, &info) == 0 && S_ISCHR(info.st_mode) && major(info.st_rdev) == 226 &&
        minor(info.st_rdev) >= 128) {
        char pinned_path[64];
        snprintf(pinned_path, sizeof(pinned_path), "/proc/self/fd/%d", fd);
        AVDictionary *opts = NULL;
        ret = av_dict_set(&opts, "connection_type", "drm", 0);
        if (ret >= 0)
            ret = av_hwdevice_ctx_create(device, AV_HWDEVICE_TYPE_VAAPI, pinned_path, opts, 0);
        av_dict_free(&opts);
        if (ret >= 0) *render_node = info.st_rdev;
    }
    close(fd);
    return ret;
}

// Use a known render node when available. A VA display reached through the
// legacy/default route can still decode and encode through host memory.
__attribute__((visibility("hidden")))
int rcr_vaapi_device(AVBufferRef **device, uint64_t *render_node) {
    const char *configured = getenv("RCR_VAAPI_DEVICE");
    *render_node = 0;
    if (configured) {
        if (open_render_node(device, configured, render_node) >= 0) return 0;
    } else {
        for (int minor = 128; minor < 136; ++minor) {
            char path[32];
            snprintf(path, sizeof(path), "/dev/dri/renderD%d", minor);
            if (open_render_node(device, path, render_node) >= 0) return 0;
        }
    }
    return av_hwdevice_ctx_create(device, AV_HWDEVICE_TYPE_VAAPI, configured, NULL, 0);
}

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
    d->render_node = 0;
    if (type == AV_HWDEVICE_TYPE_VAAPI && d->budget) ctx->extra_hw_frames = MAX_EXPORTS;
    int ret = type == AV_HWDEVICE_TYPE_VAAPI
        ? rcr_vaapi_device(&ctx->hw_device_ctx, &d->render_node)
        : av_hwdevice_ctx_create(&ctx->hw_device_ctx, type, NULL, NULL, 0);
    if (ret < 0 || avcodec_open2(ctx, d->codec, NULL) < 0) {
        avcodec_free_context(&ctx);
        return 0;
    }
    // VAAPI-enabled libavutil brings libva into the bridge's symbol scope.
    d->sync_surface = d->render_node ? (RcrSyncSurface)dlsym(RTLD_DEFAULT, "vaSyncSurface") : NULL;
    d->ctx = ctx;
    return 1;
}

void rcr_dec_free(void *opaque) {
    RcrDecoder *d = opaque;
    if (!d) return;
    av_packet_free(&d->packet);
    av_frame_free(&d->hw);
    av_frame_free(&d->latest);
    av_frame_free(&d->cpu);
    av_frame_free(&d->packed);
    av_buffer_unref(&d->budget);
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
    d->latest = av_frame_alloc();
    d->cpu = av_frame_alloc();
    d->packed = av_frame_alloc();
    d->budget = av_buffer_alloc(sizeof(atomic_uint));
    if (d->budget) atomic_init((atomic_uint *)d->budget->data, 0);
    d->first_packet = 1;
    if (!d->codec || !d->packet || !d->hw || !d->latest || !d->cpu || !d->packed ||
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

static int color_matrix(const AVFrame *frame) {
    if (frame->colorspace == AVCOL_SPC_BT709) return 1;
    if (frame->colorspace == AVCOL_SPC_BT2020_NCL) return 2;
    return 0;
}

static int convert_frame(const AVFrame *hw, AVFrame *cpu, AVFrame *out,
                         struct SwsContext **sws) {
    int w = hw->width, h = hw->height;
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
    *sws = sws_getCachedContext(*sws, w, h, cpu->format, w, h,
                                AV_PIX_FMT_BGRA, SWS_BILINEAR, NULL, NULL, NULL);
    if (!*sws) return -1;
    const int matrices[] = {SWS_CS_DEFAULT, SWS_CS_ITU709, SWS_CS_BT2020};
    const int *coeff = sws_getCoefficients(matrices[color_matrix(hw)]);
    if (sws_setColorspaceDetails(*sws, coeff, hw->color_range == AVCOL_RANGE_JPEG,
                                 coeff, 1, 0, 1 << 16, 1 << 16) < 0) return -1;
    return sws_scale(*sws, (const uint8_t *const *)cpu->data, cpu->linesize,
                     0, h, out->data, out->linesize) == h ? 1 : -1;
}

static void copy_bgra(const AVFrame *packed, unsigned char *out) {
    int row = packed->width * 4;
    for (int y = 0; y < packed->height; ++y)
        memcpy(out + y * row, packed->data[0] + y * packed->linesize[0], row);
}

void rcr_drm_frame_free_v1(void *opaque) {
    RcrDmaFrame *frame = opaque;
    if (!frame) return;
    // FFmpeg closes each exported object FD once and releases the mapping's
    // reference to the original surface. The consumer must have finished GPU reads.
    av_frame_free(&frame->surface);
    av_frame_free(&frame->drm);
    free(frame);
}

static void release_export(void *opaque, uint8_t *counter) {
    AVBufferRef *budget = opaque;
    atomic_fetch_sub((atomic_uint *)counter, 1);
    av_buffer_unref(&budget);
}

static int export_plane(const AVDRMFrameDescriptor *drm, int i, int row_bytes,
                        int rows, RcrDmaPlane *out) {
    const AVDRMLayerDescriptor *layer = &drm->layers[i];
    const AVDRMPlaneDescriptor *plane = &layer->planes[0];
    uint32_t format = layer->format;
    if (layer->nb_planes != 1 || plane->object_index < 0 || plane->object_index >= drm->nb_objects ||
        (i == 0 && format != RCR_FOURCC('R','8',' ',' ')) ||
        (i == 1 && format != RCR_FOURCC('G','R','8','8') && format != RCR_FOURCC('R','G','8','8')))
        return 0;
    const AVDRMObjectDescriptor *object = &drm->objects[plane->object_index];
    // INVALID also identifies the legacy vaDeriveImage export path, which
    // cannot describe a tiled layout for explicit EGL import.
    if (object->format_modifier == RCR_MOD_INVALID || plane->offset < 0 ||
        plane->offset > INT32_MAX || plane->pitch < row_bytes || plane->pitch > INT32_MAX ||
        (uint64_t)plane->offset + (uint64_t)(rows - 1) * plane->pitch + row_bytes > object->size)
        return 0;
    *out = (RcrDmaPlane){object->format_modifier, object->fd, plane->offset, plane->pitch, format};
    return 1;
}

static int sync_before_export(RcrSyncSurface sync_surface, const AVFrame *frame) {
    const AVHWFramesContext *pool = (const AVHWFramesContext *)frame->hw_frames_ctx->data;
    void *display;
    // VADisplay is the first field of libavutil's public AVVAAPIDeviceContext.
    // Read it without requiring libva development headers to build the bridge.
    memcpy(&display, pool->device_ctx->hwctx, sizeof(display));
    // FFmpeg releases differ in whether a PRIME_2 export waits for the producer.
    return sync_surface && display && sync_surface(display, (uint32_t)(uintptr_t)frame->data[3]) == 0;
}

static RcrDmaFrame *export_frame(RcrDecoder *d, RcrDmaDesc *out) {
    AVFrame *surface = d->latest;
    if (surface->format != AV_PIX_FMT_VAAPI || !d->render_node || !d->budget ||
        atomic_load((atomic_uint *)d->budget->data) >= MAX_EXPORTS || surface->crop_left ||
        surface->crop_top || surface->crop_right || surface->crop_bottom ||
        ((AVHWFramesContext *)surface->hw_frames_ctx->data)->sw_format != AV_PIX_FMT_NV12 ||
        !sync_before_export(d->sync_surface, surface))
        return NULL;

    RcrDmaFrame *frame = calloc(1, sizeof(*frame));
    if (!frame) return NULL;
    frame->surface = av_frame_clone(surface);
    frame->drm = av_frame_alloc();
    if (!frame->surface || !frame->drm) goto fail;

    frame->drm->format = AV_PIX_FMT_DRM_PRIME;
    // DIRECT exports the underlying image without a host transfer.
    if (av_hwframe_map(frame->drm, surface, AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT) < 0)
        goto fail;
    const AVDRMFrameDescriptor *drm = (const AVDRMFrameDescriptor *)frame->drm->data[0];
    RcrDmaDesc desc = {
        .render_node = d->render_node, .width = surface->width, .height = surface->height,
        .matrix = color_matrix(surface), .full_range = surface->color_range == AVCOL_RANGE_JPEG,
    };
    if (!drm || drm->nb_objects < 1 || drm->nb_objects > AV_DRM_MAX_PLANES || drm->nb_layers != 2 ||
        !export_plane(drm, 0, surface->width, surface->height, &desc.planes[0]) ||
        !export_plane(drm, 1, surface->width, surface->height / 2, &desc.planes[1])) goto fail;
    for (int i = 0; i < drm->nb_objects; ++i) {
        int fd = drm->objects[i].fd;
        int flags = fcntl(fd, F_GETFD);
        if (flags < 0 || (!(flags & FD_CLOEXEC) && fcntl(fd, F_SETFD, flags | FD_CLOEXEC) < 0)) goto fail;
    }
    // Keep the loan counted even if an encoder is still holding the mapping
    // after the client releases its GpuFrame.
    if (frame->drm->buf[1]) goto fail;
    AVBufferRef *budget = av_buffer_ref(d->budget);
    if (!budget) goto fail;
    frame->drm->buf[1] = av_buffer_create(budget->data, budget->size, release_export,
                                          budget, AV_BUFFER_FLAG_READONLY);
    if (!frame->drm->buf[1]) {
        av_buffer_unref(&budget);
        goto fail;
    }
    atomic_fetch_add((atomic_uint *)budget->data, 1);
    frame->render_node = d->render_node;
    *out = desc;
    return frame;

fail:
    rcr_drm_frame_free_v1(frame);
    return NULL;
}

// The retained frame also enables one-shot CPU fallback after an EGL import failure.
int rcr_drm_frame_bgra_v1(const void *opaque, unsigned char *out, int len) {
    const RcrDmaFrame *frame = opaque;
    if (!frame || !out || len != frame->surface->width * frame->surface->height * 4) return -1;
    AVFrame *cpu = av_frame_alloc(), *packed = av_frame_alloc();
    struct SwsContext *sws = NULL;
    int ret = cpu && packed ? convert_frame(frame->surface, cpu, packed, &sws) : -1;
    if (ret == 1) copy_bgra(packed, out);
    av_frame_free(&cpu);
    av_frame_free(&packed);
    sws_freeContext(sws);
    return ret;
}

// The encoder and decoder have different VA displays, even on the same node.
// Import the DMA-BUF into its own frames context rather than reusing a surface ID.
__attribute__((visibility("hidden")))
int rcr_drm_map_encode(const void *opaque, uint64_t node, AVBufferRef *pool, AVFrame *dst,
                       int w, int h) {
    const RcrDmaFrame *frame = opaque;
    if (!frame || !node || frame->render_node != node || !pool ||
        frame->surface->width != w || frame->surface->height != h) return -1;
    const AVDRMFrameDescriptor *drm = (const AVDRMFrameDescriptor *)frame->drm->data[0];
    // Some FFmpeg versions fall back to PRIME import without passing a
    // modifier. Restrict imports to layouts that stay valid on that path.
    if (drm->nb_objects != 1 || drm->objects[0].format_modifier != 0) return -1;
    dst->hw_frames_ctx = av_buffer_ref(pool);
    if (!dst->hw_frames_ctx) return -1;
    dst->format = AV_PIX_FMT_VAAPI;
    return av_hwframe_map(dst, frame->drm, AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT);
}

static int submit(RcrDecoder *d, int w, int h, void **frame, RcrDmaDesc *desc) {
    // Every call drains to EAGAIN, so send must accept the next packet.
    if (avcodec_send_packet(d->ctx, d->packet) < 0) return -1;
    for (;;) {
        int ret = avcodec_receive_frame(d->ctx, d->hw);
        if (ret == AVERROR(EAGAIN)) break;
        if (ret < 0) return -1;
        AVFrame *hw = d->hw;
        if (hw->format != d->format || !hw->hw_frames_ctx || hw->width != w || hw->height != h ||
            hw->decode_error_flags || (hw->flags & AV_FRAME_FLAG_CORRUPT)) return -1;
        av_frame_unref(d->latest);
        av_frame_move_ref(d->latest, hw);
    }
    if (!d->latest->hw_frames_ctx) return 0;
    if (frame && (*frame = export_frame(d, desc))) return 2;
    int ret = convert_frame(d->latest, d->cpu, d->packed, &d->sws);
    d->packed_ready = ret == 1;
    return ret;
}

static int decode(RcrDecoder *d, const unsigned char *input, int len,
                  int width, int height, void **frame, RcrDmaDesc *desc) {
    if (d) d->packed_ready = 0;
    if (!d || !d->ctx || !input || len <= 0 || len > MAX_PACKET ||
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
    int result = submit(d, width, height, frame, desc);
    av_frame_unref(d->hw);
    av_frame_unref(d->latest);
    av_frame_unref(d->cpu);
    // Device creation alone does not establish codec/profile support. Retry
    // only the initial access unit: later packets may depend on lost references.
    if (result < 0 && d->first_packet && d->format == AV_PIX_FMT_VAAPI) {
        avcodec_free_context(&d->ctx);
        if (open_device(d, AV_HWDEVICE_TYPE_CUDA)) {
            result = submit(d, width, height, frame, desc);
            av_frame_unref(d->hw);
            av_frame_unref(d->latest);
            av_frame_unref(d->cpu);
        }
    }
    d->first_packet = 0;
    av_packet_unref(d->packet);
    return result;
}

// 1: newest available frame, 0: accepted but delayed, -1: failure.
// On 0 or -1 the caller's tightly packed BGRA buffer is untouched.
int rcr_decode(void *opaque, const unsigned char *input, int len,
               unsigned char *bgra, int width, int height) {
    RcrDecoder *d = opaque;
    if (!bgra) return -1;
    int ret = decode(d, input, len, width, height, NULL, NULL);
    if (ret == 1) copy_bgra(d->packed, bgra);
    return ret;
}

// Same statuses as rcr_decode, plus 2: owned frame and borrowed FD descriptors.
// Status 1 leaves the BGRA fallback ready to copy without resubmitting the packet.
int rcr_decode_drm_v1(void *opaque, const unsigned char *input, int len, int width, int height,
                      void **frame, RcrDmaDesc *desc) {
    if (!frame || !desc) return -1;
    *frame = NULL;
    return decode(opaque, input, len, width, height, frame, desc);
}

int rcr_dec_copy_bgra_v1(void *opaque, unsigned char *out, int len) {
    RcrDecoder *d = opaque;
    if (!d || !d->packed_ready || !out || len != d->packed->width * d->packed->height * 4) return -1;
    copy_bgra(d->packed, out);
    d->packed_ready = 0;
    return 1;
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
