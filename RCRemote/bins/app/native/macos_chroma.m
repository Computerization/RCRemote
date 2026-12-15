#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import "macos_dirty_tiles.h"
#include <math.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#if defined(__aarch64__)
#include <arm_neon.h>
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
#include <dispatch/dispatch.h>
#include <stdio.h>
#endif

// NV12 has one chroma sample for each 2x2 group of pixels. Choose the sample
// that helps thin colored strokes while penalizing tint on nearby neutral pixels.
enum { CacheEntries = 4, MaxCachedSourceBytes = 256 * 1024, PriorityLevels = 9 };
enum { Ink = 1, AdjustedLuma = 2, DarkPaper = 4 };

typedef struct {
    size_t x, y, width, height;
} Region;

typedef struct {
    Region region;
    uint8_t *bytes;
    size_t capacity;
} CachedRegion;

typedef struct {
    uint8_t base_u, base_v, priority;
    float ideal_u, ideal_v, dominant_u, dominant_v, separation;
} Target;

enum { LumaCacheBits = 14, LumaCacheEntries = 1 << LumaCacheBits };

typedef struct {
    uint64_t taps;
    uint32_t source;
    uint8_t geometry, luma;
} LumaCacheEntry;

#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
enum { DirtyBlock = 16, MaxDirtySide = 128, MaxDirtyRegions = 4, LumaHalo = 2 };
enum { MotionProbeRows = 5, MaxMotionProbeBlocks = 9 };
enum { ScoreCacheBits = 14, ScoreCacheEntries = 1 << ScoreCacheBits };

typedef struct {
    uint32_t generation, node;
    uint8_t taps[3][6];
    uint8_t mixed, u, v;
} ScoreEntry;

// Coalesce active chroma nodes whose three-by-three UV neighborhoods overlap a write.
typedef struct {
    uint16_t parent, rank;
    uint32_t nodes;
    uint8_t worker;
} UVTile;

#endif

typedef struct {
    CVPixelBufferPoolRef pool;
    LumaCacheEntry *luma_cache;
    size_t width, height, columns, blocks;
    uint16_t *candidates, *neutral;
    uint8_t *ink, *marked, *mixed_tiles;
    uint32_t *nodes, *order;
    Target *targets;
    size_t target_capacity;
    CachedRegion cache[CacheEntries];
    size_t next_cache;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    size_t luma_words;
    uint64_t *luma_coverage;
    LumaCacheEntry *second_luma_cache;
    bool parallel_luma;
    bool parallel_conversion, calibrated_ink;
    bool multi_region;
    bool skip_dense_history, motion_probe_valid;
    int ink_bias;
    uint8_t *previous_bgra;
    CVPixelBufferRef previous_nv12;
    uint64_t damage_sequence;
    ScoreEntry *score_cache;
    Target *score_targets;
    uint32_t score_generation;
    size_t score_hits, score_misses, hint_history_updates;
    size_t target_hits, luma_parallel_frames;

    UVTile *uv_tiles;
    uint32_t *uv_order;
    size_t uv_order_capacity, uv_parallel_frames, uv_serial_frames;
    uint8_t motion_probe[MotionProbeRows][MaxMotionProbeBlocks][DirtyBlock * 4];
    size_t dense_history_skips;
    size_t local_hits, unchanged_hits, full_conversions, multi_region_hits;
#endif
} Chroma;

typedef struct {
    const uint8_t *bgra;
    uint8_t *y, *uv;
    size_t bgra_stride, y_stride, uv_stride;
} Planes;

static const float BlueU = (255.f / 112.f) * .9278f;
static const float RedV = (255.f / 112.f) * .7874f;
static const float GreenU = -(255.f / 112.f) * .9278f * (.0722f / .7152f);
static const float GreenV = -(255.f / 112.f) * .7874f * (.2126f / .7152f);

static inline int min_int(int a, int b) { return a < b ? a : b; }
static inline int max_int(int a, int b) { return a > b ? a : b; }
static inline int clip(int value, int low, int high) { return min_int(max_int(value, low), high); }

static inline const uint8_t *pixel(const Planes *p, size_t x, size_t y) {
    return p->bgra + y * p->bgra_stride + x * 4;
}

static inline int saturation(const uint8_t *p) {
    return max_int(max_int(p[0], p[1]), p[2]) - min_int(min_int(p[0], p[1]), p[2]);
}

static inline float luminance(const uint8_t *p) {
    return .0722f * p[0] + .7152f * p[1] + .2126f * p[2];
}

static inline void source_chroma(const uint8_t *p, float *u, float *v) {
    float y = luminance(p);
    *u = (p[0] - y) * (112.f / (.9278f * 255.f));
    *v = (p[2] - y) * (112.f / (.7874f * 255.f));
}

static inline uint8x8_t luma8(uint8x8_t blue, uint8x8_t green, uint8x8_t red) {
    uint16x8_t b = vmovl_u8(blue), g = vmovl_u8(green), r = vmovl_u8(red);
    uint32x4_t low = vmull_n_u16(vget_low_u16(b), 1016);
    uint32x4_t high = vmull_n_u16(vget_high_u16(b), 1016);
    low = vmlal_n_u16(low, vget_low_u16(g), 10064);
    high = vmlal_n_u16(high, vget_high_u16(g), 10064);
    low = vmlal_n_u16(low, vget_low_u16(r), 2991);
    high = vmlal_n_u16(high, vget_high_u16(r), 2991);
    return vadd_u8(vmovn_u16(vcombine_u16(vrshrn_n_u32(low, 14), vrshrn_n_u32(high, 14))), vdup_n_u8(16));
}

static inline uint8x16_t luma16(uint8x16x4_t bgra) {
    return vcombine_u8(luma8(vget_low_u8(bgra.val[0]), vget_low_u8(bgra.val[1]), vget_low_u8(bgra.val[2])),
                       luma8(vget_high_u8(bgra.val[0]), vget_high_u8(bgra.val[1]), vget_high_u8(bgra.val[2])));
}

static inline uint8x8_t chroma8(int16x8_t b, int16x8_t g, int16x8_t r, int wb, int wg, int wr) {
    int32x4_t low = vmull_n_s16(vget_low_s16(b), wb);
    int32x4_t high = vmull_n_s16(vget_high_s16(b), wb);
    low = vmlal_n_s16(low, vget_low_s16(g), wg);
    high = vmlal_n_s16(high, vget_high_s16(g), wg);
    low = vmlal_n_s16(low, vget_low_s16(r), wr);
    high = vmlal_n_s16(high, vget_high_s16(r), wr);
    int16x8_t packed = vaddq_s16(vcombine_s16(vrshrn_n_s32(low, 16), vrshrn_n_s32(high, 16)), vdupq_n_s16(128));
    return vmin_u8(vdup_n_u8(240), vmax_u8(vdup_n_u8(16), vqmovun_s16(packed)));
}

static inline uint8x16_t color_span(uint8x16x4_t bgra) {
    uint8x16_t upper = vmaxq_u8(vmaxq_u8(bgra.val[0], bgra.val[1]), bgra.val[2]);
    uint8x16_t lower = vminq_u8(vminq_u8(bgra.val[0], bgra.val[1]), bgra.val[2]);
    return vsubq_u8(upper, lower);
}

static inline uint16_t pixel_mask(uint8x16_t mask) {
    const uint8x8_t bits = {1, 2, 4, 8, 16, 32, 64, 128};
    return vaddv_u8(vand_u8(vget_low_u8(mask), bits)) |
        (vaddv_u8(vand_u8(vget_high_u8(mask), bits)) << 8);
}

static inline uint8_t scalar_luma(const uint8_t *bgra) {
    int value = 1016 * bgra[0] + 10064 * bgra[1] + 2991 * bgra[2];
    return (uint8_t)(16 + ((value + (1 << 13)) >> 14));
}

// Convert BGRA to video-range BT.709 NV12 and collect the saturation mask
// while the BGRA pixels are still in registers.
static void convert_rows(Chroma *state, const Planes *p, size_t first, size_t end) {
    const size_t blocks = state->width / 16;
    for (size_t row = first; row < end; row += 2) {
        const uint8_t *top = pixel(p, 0, row);
        const uint8_t *bottom = top + p->bgra_stride;
        uint8_t *yt = p->y + row * p->y_stride;
        uint8_t *yb = yt + p->y_stride;
        uint8_t *uv = p->uv + (row / 2) * p->uv_stride;
        uint16_t *top_mask = state->candidates + row * state->blocks;
        uint16_t *bottom_mask = top_mask + state->blocks;
        uint16_t *top_neutral = state->neutral + row * state->blocks;
        uint16_t *bottom_neutral = top_neutral + state->blocks;
        for (size_t block = 0; block < blocks; block++) {
            size_t x = block * 16;
            uint8x16x4_t a = vld4q_u8(top + 4 * x), b = vld4q_u8(bottom + 4 * x);
            vst1q_u8(yt + x, luma16(a));
            vst1q_u8(yb + x, luma16(b));
            int16x8_t blue = vreinterpretq_s16_u16(vaddq_u16(vpaddlq_u8(a.val[0]), vpaddlq_u8(b.val[0])));
            int16x8_t green = vreinterpretq_s16_u16(vaddq_u16(vpaddlq_u8(a.val[1]), vpaddlq_u8(b.val[1])));
            int16x8_t red = vreinterpretq_s16_u16(vaddq_u16(vpaddlq_u8(a.val[2]), vpaddlq_u8(b.val[2])));
            uint8x8x2_t chroma = {{chroma8(blue, green, red, 7196, -5547, -1649),
                                    chroma8(blue, green, red, -660, -6536, 7196)}};
            vst2_u8(uv + x, chroma);
            const uint8x16_t top_span = color_span(a), bottom_span = color_span(b);
            top_mask[block] = pixel_mask(vcgeq_u8(top_span, vdupq_n_u8(64)));
            bottom_mask[block] = pixel_mask(vcgeq_u8(bottom_span, vdupq_n_u8(64)));
            top_neutral[block] = pixel_mask(vcleq_u8(top_span, vdupq_n_u8(24)));
            bottom_neutral[block] = pixel_mask(vcleq_u8(bottom_span, vdupq_n_u8(24)));
        }
        if (blocks == state->blocks) continue;

        unsigned saturated_top = 0, saturated_bottom = 0;
        unsigned neutral_top = 0, neutral_bottom = 0;
        for (size_t x = blocks * 16; x < state->width; x += 2) {
            const uint8_t *a = top + 4 * x, *b = bottom + 4 * x;
            yt[x] = scalar_luma(a);
            yt[x + 1] = scalar_luma(a + 4);
            yb[x] = scalar_luma(b);
            yb[x + 1] = scalar_luma(b + 4);
            int blue = a[0] + a[4] + b[0] + b[4];
            int green = a[1] + a[5] + b[1] + b[5];
            int red = a[2] + a[6] + b[2] + b[6];
            uv[x] = clip(128 + ((7196 * blue - 5547 * green - 1649 * red + (1 << 15)) >> 16), 16, 240);
            uv[x + 1] = clip(128 + ((-660 * blue - 6536 * green + 7196 * red + (1 << 15)) >> 16), 16, 240);
            unsigned bit = 1u << (x % 16);
            const int top_left = saturation(a), top_right = saturation(a + 4);
            const int bottom_left = saturation(b), bottom_right = saturation(b + 4);
            if (top_left >= 64) saturated_top |= bit;
            if (top_right >= 64) saturated_top |= bit << 1;
            if (bottom_left >= 64) saturated_bottom |= bit;
            if (bottom_right >= 64) saturated_bottom |= bit << 1;
            if (top_left <= 24) neutral_top |= bit;
            if (top_right <= 24) neutral_top |= bit << 1;
            if (bottom_left <= 24) neutral_bottom |= bit;
            if (bottom_right <= 24) neutral_bottom |= bit << 1;
        }
        top_mask[blocks] = (uint16_t)saturated_top;
        bottom_mask[blocks] = (uint16_t)saturated_bottom;
        top_neutral[blocks] = (uint16_t)neutral_top;
        bottom_neutral[blocks] = (uint16_t)neutral_bottom;
    }
}

static uint8_t classify_ink(const Planes *p, size_t x, size_t y) {
    const uint8_t *center = pixel(p, x, y);
    const uint8_t *adjacent[] = {center - 4, center + 4, center - p->bgra_stride, center + p->bgra_stride};
    int dark = 0, light = 0;
    float brightness = luminance(center);
    for (size_t i = 0; i < sizeof(adjacent) / sizeof(*adjacent); i++) {
        if (saturation(adjacent[i]) > 24) continue;
        float paper = luminance(adjacent[i]);
        if (fabsf(brightness - paper) < 26.f) continue;
        if (paper < 105.f) dark++;
        else light++;
    }
    return dark > light ? Ink | DarkPaper : (light != 0 ? Ink : 0);
}

static inline void add_node(Chroma *state, size_t row, size_t column, size_t *count) {
    size_t node = row * state->columns + column;
    if (state->marked[node]) return;
    state->marked[node] = 1;
    state->nodes[(*count)++] = (uint32_t)node;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    if (state->luma_coverage) {
        const size_t x = column * 2;
        const size_t word = x / 64;
        const uint64_t center = UINT64_C(1) << (x % 64);
        uint64_t *coverage = state->luma_coverage + row * state->luma_words;
        coverage[word] |= center | (center << 1) | (center >> 1);
        if (center == 1 && word) coverage[word - 1] |= UINT64_C(1) << 63;
    }
#endif
}

static size_t find_ink(Chroma *state, const Planes *p) {
    memset(state->ink, 0, state->width * state->height);
    memset(state->marked, 0, state->columns * (state->height / 2));
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    if (state->luma_coverage)
        memset(state->luma_coverage, 0, state->luma_words * (state->height / 2) * sizeof(uint64_t));
#endif
    size_t count = 0;
    for (size_t y = 3; y < state->height - 3; y++) {
        const uint16_t *paper = state->neutral + y * state->blocks;
        const uint16_t *above = paper - state->blocks, *below = paper + state->blocks;
        for (size_t block = 0; block < state->blocks; block++) {
            unsigned candidates = state->candidates[y * state->blocks + block];
            if (!candidates) continue;
            // The neutral mask comes from the same BGRA load that produced NV12.
            // A colored pixel can only be ink if one of its four neighbors is neutral.
            unsigned adjacent = (paper[block] << 1) | (paper[block] >> 1)
                | above[block] | below[block];
            if (block > 0) adjacent |= paper[block - 1] >> 15;
            if (block + 1 < state->blocks) adjacent |= (paper[block + 1] & 1u) << 15;
            candidates &= adjacent;
            while (candidates) {
                size_t x = block * 16 + (unsigned)__builtin_ctz(candidates);
                candidates &= candidates - 1;
                if (x < 3 || x >= state->width - 3) continue;
                uint8_t ink = classify_ink(p, x, y);
                if (!ink) continue;
                state->ink[y * state->width + x] = ink;
                size_t row = y / 2, column = x / 2;
                size_t neighbor = y & 1 ? row + 1 : row - 1;
                add_node(state, row, column, &count);
                add_node(state, neighbor, column, &count);
                if (x & 1) {
                    add_node(state, row, column + 1, &count);
                    add_node(state, neighbor, column + 1, &count);
                }
            }
        }
    }
    return count;
}

static Region bounds(const Chroma *state, size_t count) {
    int left = (int)state->width, top = (int)state->height, right = 0, bottom = 0;
    for (size_t i = 0; i < count; i++) {
        int x = 2 * (int)(state->nodes[i] % state->columns);
        int y = 2 * (int)(state->nodes[i] / state->columns);
        left = min_int(left, x);
        top = min_int(top, y);
        right = max_int(right, x);
        bottom = max_int(bottom, y);
    }
    // Include the original 2x2 source cells of the neighboring chroma taps.
    // Below, a hit requires identical BGRA pixels throughout this region.
    left = max_int(0, left - 4);
    top = max_int(0, top - 4);
    right = min_int((int)state->width, right + 6);
    bottom = min_int((int)state->height, bottom + 6);
    return (Region){(size_t)left, (size_t)top, (size_t)(right - left), (size_t)(bottom - top)};
}

static void copy_rows(uint8_t *dest, size_t dest_stride, const uint8_t *src,
                      size_t src_stride, size_t width, size_t height) {
    for (size_t row = 0; row < height; row++) {
        memcpy(dest + row * dest_stride, src + row * src_stride, width);
    }
}

static bool restore(const Chroma *state, const Planes *p, Region region) {
    for (size_t i = 0; i < CacheEntries; i++) {
        const CachedRegion *entry = &state->cache[i];
        Region prev = entry->region;
        if (!entry->bytes || prev.x != region.x || prev.y != region.y ||
            prev.width != region.width || prev.height != region.height) continue;
        size_t row_bytes = region.width * 4;
        size_t row = 0;
        for (; row < region.height; row++) {
            if (memcmp(pixel(p, region.x, region.y + row), entry->bytes + row * row_bytes, row_bytes)) break;
        }
        if (row != region.height) continue;
        size_t area = region.width * region.height;
        copy_rows(p->y + region.y * p->y_stride + region.x, p->y_stride,
                  entry->bytes + area * 4, region.width, region.width, region.height);
        copy_rows(p->uv + (region.y / 2) * p->uv_stride + region.x, p->uv_stride,
                  entry->bytes + area * 5, region.width, region.width, region.height / 2);
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
        // Calibrated luma skips pixels already adjusted by refine_luma.
        if (state->calibrated_ink)
            copy_rows(state->ink + region.y * state->width + region.x, state->width,
                      entry->bytes + area * 5 + area / 2, region.width, region.width, region.height);
#endif
        return true;
    }
    return false;
}

static void remember(Chroma *state, const Planes *p, Region region) {
    CachedRegion *entry = &state->cache[state->next_cache++ % CacheEntries];
    size_t area = region.width * region.height;
    const size_t output_end = area * 5 + area / 2;
    size_t size = output_end;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    if (state->calibrated_ink) size += area;
#endif
    if (entry->capacity < size) {
        uint8_t *larger = realloc(entry->bytes, size);
        if (!larger) return;
        entry->bytes = larger;
        entry->capacity = size;
    }
    copy_rows(entry->bytes, region.width * 4, pixel(p, region.x, region.y),
              p->bgra_stride, region.width * 4, region.height);
    copy_rows(entry->bytes + area * 4, region.width, p->y + region.y * p->y_stride + region.x,
              p->y_stride, region.width, region.height);
    copy_rows(entry->bytes + area * 5, region.width, p->uv + (region.y / 2) * p->uv_stride + region.x,
              p->uv_stride, region.width, region.height / 2);
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    if (state->calibrated_ink)
        copy_rows(entry->bytes + output_end, region.width, state->ink + region.y * state->width + region.x,
                  state->width, region.width, region.height);
#endif
    entry->region = region;
}

static inline float interpolated(const Planes *p, int x, int y, int channel, bool centered) {
    size_t sample = (y / 2) * p->uv_stride + (x & ~1) + channel;
    float a = p->uv[sample];
    if (x & 1) a = (a + p->uv[sample + 2]) * .5f;
    if (!centered && !(y & 1)) return a - 128.f;
    size_t next = y & 1 ? sample + p->uv_stride : sample - p->uv_stride;
    float b = p->uv[next];
    if (x & 1) b = (b + p->uv[next + 2]) * .5f;
    return (centered ? .75f * a + .25f * b : .5f * (a + b)) - 128.f;
}

static bool reserve_targets(Chroma *state, size_t count) {
    if (state->target_capacity >= count) return true;
    Target *targets = realloc(state->targets, count * sizeof(*targets));
    if (!targets) return false;
    state->targets = targets;
    state->target_capacity = count;
    return true;
}

#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
static inline uint32_t score_slot(uint32_t node) {
    return (node * UINT32_C(2654435761)) >> (32 - ScoreCacheBits);
}

static inline bool unchanged_score_source(const uint8_t *dirty, size_t columns, size_t x, size_t y) {
    const size_t left = (x - 2) / RCRDirtyWidth, right = (x + 2) / RCRDirtyWidth;
    const size_t top = (y - 2) / RCRDirtyHeight, bottom = (y + 3) / RCRDirtyHeight;
    return !(dirty[top * columns + left] || dirty[top * columns + right] ||
        dirty[bottom * columns + left] || dirty[bottom * columns + right]);
}

static inline bool previous_score(const Chroma *state, const ScoreEntry *entry, uint32_t node) {
    return entry->generation && entry->generation == state->score_generation - 1 && entry->node == node;
}
#endif

static void prepare_targets(Chroma *state, const Planes *p, size_t count
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
                            , const uint8_t *dirty
#endif
                            ) {
    size_t tile_columns = (state->width + 31) / 32;
    memset(state->mixed_tiles, 0, tile_columns * ((state->height + 15) / 16));
    for (size_t i = 0; i < count; i++) {
        uint32_t node = state->nodes[i];
        int x = 2 * (int)(node % state->columns), y = 2 * (int)(node / state->columns);
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
        if (dirty && state->score_targets) {
            const uint32_t slot = score_slot(node);
            // The target is determined by the original pixels and ink flags,
            // before any neighboring scores modify the active UV plane.
            if (previous_score(state, &state->score_cache[slot], node) &&
                unchanged_score_source(dirty, tile_columns, x, y)) {
                const Target target = state->score_targets[slot];
                state->targets[i] = target;
                if (target.separation >= .18f) state->mixed_tiles[(y / 16) * tile_columns + x / 32] = 1;
                ++state->target_hits;
                continue;
            }
        }
#endif
        size_t uv = (y / 2) * p->uv_stride + x;
        float sum_u = 0.f, sum_v = 0.f, weights = 0.f, magnitude = 0.f;
        float dominant_u = 0.f, dominant_v = 0.f, strongest = 0.f;
        const float vertical[] = {.5f, 1.f, .65f, .25f};
        for (int dy = -1; dy <= 2; dy++) {
            for (int dx = -1; dx <= 1; dx++) {
                if (!(state->ink[(y + dy) * state->width + x + dx] & Ink)) continue;
                float u, v;
                source_chroma(pixel(p, x + dx, y + dy), &u, &v);
                float weight = vertical[dy + 1] * (dx == 0 ? 1.f : .5f);
                sum_u += u * weight;
                sum_v += v * weight;
                magnitude += weight * (fabsf(u) + fabsf(v));
                weights += weight;
                if (weight > strongest) {
                    dominant_u = u;
                    dominant_v = v;
                    strongest = weight;
                }
            }
        }
        // Nodes are added only if a pixel classified as ink uses the sample.
        float separation = magnitude > 0.f ? fmaxf(0.f, 1.f - (fabsf(sum_u) + fabsf(sum_v)) / magnitude) : 0.f;
        state->targets[i] = (Target){
            .base_u = p->uv[uv], .base_v = p->uv[uv + 1],
            .priority = (uint8_t)clip((int)(weights * 3.f), 0, PriorityLevels - 1),
            .ideal_u = 128.f + sum_u / weights, .ideal_v = 128.f + sum_v / weights,
            .dominant_u = 128.f + dominant_u, .dominant_v = 128.f + dominant_v,
            .separation = separation,
        };
        if (separation >= .18f) state->mixed_tiles[(y / 16) * tile_columns + x / 32] = 1;
    }
}

typedef struct {
    float blue, red;
} ColorDifference;

static inline ColorDifference color_difference(float u, float v) {
    return (ColorDifference){(BlueU - GreenU) * u - GreenV * v, -GreenU * u + (RedV - GreenV) * v};
}

static inline void load_uv_patch(const Planes *p, size_t x, size_t y, float32x2_t patch[3][3]) {
    // Refinement nodes always have one UV sample on each side. The four
    // reconstructed pixel rows share these three horizontal interpolations.
    const uint8_t *first = p->uv + (y / 2 - 1) * p->uv_stride + x - 2;
    for (size_t i = 0; i < 3; ++i) {
        const uint8_t *row = first + i * p->uv_stride;
        const float32x2_t left = {row[0], row[1]};
        const float32x2_t middle = {row[2], row[3]};
        const float32x2_t right = {row[4], row[5]};
        patch[i][0] = vmul_n_f32(vadd_f32(left, middle), .5f);
        patch[i][1] = middle;
        patch[i][2] = vmul_n_f32(vadd_f32(middle, right), .5f);
    }
}

static inline ColorDifference patch_color(const float32x2_t patch[3][3], int dx, int dy, int model) {
    static const uint8_t source_rows[] = {0, 1, 1, 2};
    static const uint8_t neighbor_rows[] = {1, 0, 2, 1};
    const float32x2_t a = patch[source_rows[dy + 1]][dx + 1];
    const float32x2_t b = patch[neighbor_rows[dy + 1]][dx + 1];
    const float32x2_t interpolated = model ? vmla_n_f32(vmul_n_f32(a, .75f), b, .25f)
        : (dy & 1) ? vmul_n_f32(vadd_f32(a, b), .5f) : a;
    const float32x2_t centered = vsub_f32(interpolated, vdup_n_f32(128.f));
    return color_difference(vget_lane_f32(centered, 0), vget_lane_f32(centered, 1));
}

typedef struct {
    float blue[2], red[2], tap[2], weight;
    bool neutral;
} EdgePixel;

static inline float32x4_t color_cost(float32x4_t blue, float32x4_t red, bool neutral,
                                    float neutral_penalty) {
    float32x4_t zero = vdupq_n_f32(0);
    float32x4_t span = vsubq_f32(vmaxq_f32(zero, vmaxq_f32(blue, red)),
                                 vminq_f32(zero, vminq_f32(blue, red)));
    return neutral ? vfmaq_n_f32(span, vaddq_f32(vabsq_f32(blue), vabsq_f32(red)), neutral_penalty) : span;
}

static void choose_chroma(const Chroma *state, const Planes *p, size_t index) {
    // Score both top-left and vertically centered reconstruction. The chroma
    // differences are evaluated separately from luma, which is refined later.
    static const float vertical[2][4] = {{.5f, 1.f, .5f, 0.f}, {.25f, .75f, .75f, .25f}};
    size_t node = state->nodes[index];
    int x0 = 2 * (int)(node % state->columns), y0 = 2 * (int)(node / state->columns);
    const Target *target = &state->targets[index];
    size_t tile_columns = (state->width + 31) / 32;
    float ink_weight = state->mixed_tiles[(y0 / 16) * tile_columns + x0 / 32] ? 6.25f : 5.f;
    ink_weight *= 1.f + .78f * target->separation;
    float32x2_t uv_patch[3][3];
    load_uv_patch(p, x0, y0, uv_patch);
    EdgePixel patch[12];
    size_t count = 0;
    float paper_u = 0.f, paper_v = 0.f, paper_weight = 0.f;
    for (int dy = -1; dy <= 2; dy++) {
        int y = y0 + dy;
        if (y < 3 || y >= (int)state->height - 3) continue;
        for (int dx = -1; dx <= 1; dx++) {
            int x = x0 + dx;
            if (x < 3 || x >= (int)state->width - 3) continue;
            uint8_t ink = state->ink[y * state->width + x];
            const uint8_t *source = pixel(p, x, y);
            float horizontal = dx == 0 ? 1.f : .5f;
            EdgePixel *sample = &patch[count++];
            for (int model = 0; model < 2; model++) {
                const ColorDifference value = patch_color(uv_patch, dx, dy, model);
                sample->blue[model] = value.blue - (source[0] - source[1]);
                sample->red[model] = value.red - (source[2] - source[1]);
                sample->tap[model] = horizontal * vertical[model][dy + 1];
            }
            sample->neutral = !(ink & Ink) && saturation(source) <= 24;
            sample->weight = .5f * ((ink & Ink) ? ink_weight * ((ink & DarkPaper) ? 1.23f : 1.f) : 1.f);
            if (sample->neutral) {
                float u, v;
                source_chroma(source, &u, &v);
                float weight = sample->tap[0] + sample->tap[1];
                paper_u += weight * u;
                paper_v += weight * v;
                paper_weight += weight;
            }
        }
    }

    static const float amounts_u[8] = {0.f, .27f, .50f, .70f, .90f, 1.10f, .55f, .90f};
    static const float amounts_v[8] = {0.f, .27f, .50f, .70f, .90f, 1.10f, .90f, .55f};
    uint8_t us[8], vs[8];
    float db[8], dr[8], initial[8], scores[8];
    uint8_t *uv = p->uv + (y0 / 2) * p->uv_stride + x0;
    for (int i = 0; i < 8; i++) {
        float u = target->base_u + amounts_u[i] * (target->ideal_u - target->base_u);
        float v = target->base_v + amounts_v[i] * (target->ideal_v - target->base_v);
        if (paper_weight > 0.f && (i == 1 || i == 2)) {
            float fraction = i == 1 ? 1.f : .5f;
            u = target->base_u + fraction * (128.f + paper_u / paper_weight - target->base_u);
            v = target->base_v + fraction * (128.f + paper_v / paper_weight - target->base_v);
        }
        if (i == 7 && target->separation > .18f) {
            u = .10f * target->base_u + .90f * target->dominant_u;
            v = .10f * target->base_v + .90f * target->dominant_v;
        }
        us[i] = clip((int)lrintf(u), 16, 240);
        vs[i] = clip((int)lrintf(v), 16, 240);
        ColorDifference delta = color_difference(us[i] - uv[0], vs[i] - uv[1]);
        db[i] = delta.blue;
        dr[i] = delta.red;
        initial[i] = .05f * (abs(us[i] - target->base_u) + abs(vs[i] - target->base_v));
    }
    // Favor the surrounding neutral pixels for chroma samples where the
    // colored stroke has little coverage. Preserve color in the stroke core.
    float outer_penalty = .75f, core_penalty = .46f;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    if (state->calibrated_ink) {
        outer_penalty = .35f;
        core_penalty = .22f;
    }
#endif
    const float neutral_penalty = target->priority <= 2 ? outer_penalty : core_penalty;
    for (int pack = 0; pack < 8; pack += 4) {
        float32x4_t blue = vld1q_f32(db + pack), red = vld1q_f32(dr + pack);
        float32x4_t cost = vld1q_f32(initial + pack);
        for (size_t i = 0; i < count; i++) {
            const EdgePixel *sample = &patch[i];
            for (int model = 0; model < 2; model++) {
                float32x4_t b = vfmaq_n_f32(vdupq_n_f32(sample->blue[model]), blue, sample->tap[model]);
                float32x4_t r = vfmaq_n_f32(vdupq_n_f32(sample->red[model]), red, sample->tap[model]);
                cost = vfmaq_n_f32(cost, color_cost(b, r, sample->neutral, neutral_penalty), sample->weight);
            }
        }
        vst1q_f32(scores + pack, cost);
    }
    int best = 0;
    for (int i = 1; i < 8; i++) if (scores[i] < scores[best]) best = i;
    uv[0] = us[best];
    uv[1] = vs[best];
}

#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
static void choose_chroma_with_history(Chroma *state, const Planes *p, size_t index, const uint8_t *dirty) {
    const uint32_t node = state->nodes[index];
    const size_t x = 2 * (node % state->columns), y = 2 * (node / state->columns);
    const size_t columns = (state->width + RCRDirtyWidth - 1) / RCRDirtyWidth;
    const uint8_t mixed = state->mixed_tiles[(y / 16) * columns + x / 32];
    const uint32_t generation = state->score_generation;
    // The index only selects an entry. An exact node and previous-generation
    // match is required even when two nodes use the same entry.
    const uint32_t slot = score_slot(node);
    ScoreEntry *entry = &state->score_cache[slot];
    uint8_t *uv = p->uv + (y / 2) * p->uv_stride + x;
    const uint8_t *above = uv - p->uv_stride - 2, *middle = uv - 2;
    const uint8_t *below = uv + p->uv_stride - 2;
    // Compare the input taps before the write. Neighbors earlier in this
    // pass may already have changed them even though the RGB pixels match.
    if (previous_score(state, entry, node) && entry->mixed == mixed &&
        unchanged_score_source(dirty, columns, x, y) &&
        !memcmp(entry->taps[0], above, 6) && !memcmp(entry->taps[1], middle, 6) &&
        !memcmp(entry->taps[2], below, 6)) {
        uv[0] = entry->u;
        uv[1] = entry->v;
        entry->generation = generation;
        ++state->score_hits;
        return;
    }
    memcpy(entry->taps[0], above, 6);
    memcpy(entry->taps[1], middle, 6);
    memcpy(entry->taps[2], below, 6);
    choose_chroma(state, p, index);
    entry->generation = generation;
    entry->node = node;
    entry->mixed = mixed;
    entry->u = uv[0];
    entry->v = uv[1];
    if (state->score_targets) state->score_targets[slot] = state->targets[index];
    ++state->score_misses;
}
#endif

#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
static uint16_t uv_root(UVTile *tiles, uint16_t tile) {
    while (tiles[tile].parent != tile) {
        tiles[tile].parent = tiles[tiles[tile].parent].parent;
        tile = tiles[tile].parent;
    }
    return tile;
}

static void uv_join(UVTile *tiles, uint16_t a, uint16_t b) {
    a = uv_root(tiles, a);
    b = uv_root(tiles, b);
    if (a == b) return;
    if (tiles[a].rank < tiles[b].rank) {
        const uint16_t swap = a;
        a = b;
        b = swap;
    }
    tiles[b].parent = a;
    if (tiles[a].rank == tiles[b].rank) ++tiles[a].rank;
}

static void uv_connect_if_marked(const Chroma *state, UVTile *tiles, uint16_t current,
                                size_t x, size_t y, size_t cols, size_t tw, size_t th) {
    if (state->marked[y * state->columns + x])
        uv_join(tiles, current, (uint16_t)((y / th) * cols + x / tw));
}

static void uv_construct_tiles(const Chroma *state, size_t count, UVTile *tiles, size_t cols,
                               size_t rows, size_t tw, size_t th) {
    for (size_t i = 0; i < cols * rows; ++i) tiles[i] = (UVTile){.parent = (uint16_t)i};
    for (size_t i = 0; i < count; ++i) {
        const size_t node = state->nodes[i];
        const size_t x = node % state->columns, y = node / state->columns;
        const uint16_t current = (uint16_t)((y / th) * cols + x / tw);
        ++tiles[current].nodes;
        const bool left = x % tw == 0;
        const bool right = x % tw == tw - 1;
        // Only the earlier neighbors of this node need testing. Both nodes
        // are already marked, regardless of their traversal order.
        if (left && x) uv_connect_if_marked(state, tiles, current, x - 1, y, cols, tw, th);
        if (y && y % th == 0) {
            if (x) uv_connect_if_marked(state, tiles, current, x - 1, y - 1, cols, tw, th);
            uv_connect_if_marked(state, tiles, current, x, y - 1, cols, tw, th);
            if (x + 1 < state->columns)
                uv_connect_if_marked(state, tiles, current, x + 1, y - 1, cols, tw, th);
        } else if (y) {
            if (left && x) uv_connect_if_marked(state, tiles, current, x - 1, y - 1, cols, tw, th);
            if (right && x + 1 < state->columns)
                uv_connect_if_marked(state, tiles, current, x + 1, y - 1, cols, tw, th);
        }
    }
    for (size_t i = 0; i < cols * rows; ++i) {
        const uint16_t root = uv_root(tiles, (uint16_t)i);
        tiles[i].parent = root;
        if (root != i) {
            tiles[root].nodes += tiles[i].nodes;
            tiles[i].nodes = 0;
        }
    }
}
static bool refine_uv_components(Chroma *state, const Planes *p, size_t count) {
    enum { TileColumns = RCRDirtyWidth / 2, TileRows = RCRDirtyHeight / 2 };
    const size_t columns = (state->columns + TileColumns - 1) / TileColumns;
    const size_t rows = (state->height / 2 + TileRows - 1) / TileRows;
    UVTile *tiles = state->uv_tiles;
    uv_construct_tiles(state, count, tiles, columns, rows, TileColumns, TileRows);
    size_t largest = 0;
    for (size_t tile = 1; tile < columns * rows; ++tile) {
        if (tiles[tile].nodes > tiles[largest].nodes) largest = tile;
    }
    if (tiles[largest].nodes > count - count / 4) return false;

    tiles[largest].worker = 0;
    size_t work[2] = {tiles[largest].nodes, 0};
    for (size_t tile = 0; tile < columns * rows; ++tile) {
        if (tile == largest || !tiles[tile].nodes) continue;
        const unsigned worker = work[0] > work[1];
        tiles[tile].worker = worker;
        work[worker] += tiles[tile].nodes;
    }
    if (count > state->uv_order_capacity) {
        uint32_t *indices = realloc(state->uv_order, count * sizeof(*indices));
        if (!indices) return false;
        state->uv_order = indices;
        state->uv_order_capacity = count;
    }

    size_t positions[2] = {0, work[0]};
    for (size_t i = 0; i < count; ++i) {
        const uint32_t index = state->order[i];
        const uint32_t node = state->nodes[index];
        const size_t tile = ((node / state->columns) / TileRows) * columns +
                            (node % state->columns) / TileColumns;
        const unsigned worker = tiles[tiles[tile].parent].worker;
        state->uv_order[positions[worker]++] = index;
    }
    const size_t split = work[0];
    // Maintain priority order within each component. Every node with a
    // read-after-write dependency on another node has the same worker.
    dispatch_apply(2, DISPATCH_APPLY_AUTO, ^(size_t worker) {
        const size_t end = worker ? count : split;
        for (size_t i = worker ? split : 0; i < end; ++i)
            choose_chroma(state, p, state->uv_order[i]);
    });
    return true;
}
#endif

static void refine_chroma(Chroma *state, const Planes *p, size_t count
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
                          , const uint8_t *dirty
#endif
                          ) {
    size_t tier[PriorityLevels] = {0};
    for (size_t i = 0; i < count; i++) tier[state->targets[i].priority]++;
    size_t position = 0;
    for (int i = PriorityLevels - 1; i >= 0; i--) {
        size_t length = tier[i];
        tier[i] = position;
        position += length;
    }
    for (size_t i = 0; i < count; i++) state->order[tier[state->targets[i].priority]++] = (uint32_t)i;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    if (dirty) {
        for (size_t i = 0; i < count; ++i)
            choose_chroma_with_history(state, p, state->order[i], dirty);
        return;
    }
    if (state->uv_tiles && count >= 2048) {
        if (refine_uv_components(state, p, count)) {
            ++state->uv_parallel_frames;
            return;
        }
        ++state->uv_serial_frames;
    }
#endif
    for (size_t i = 0; i < count; i++) choose_chroma(state, p, state->order[i]);
}

static inline float32x4_t clip_rgb(float32x4_t value) {
    return vminq_f32(vdupq_n_f32(255.f), vmaxq_f32(vdupq_n_f32(0.f), value));
}

static float32x4_t luma_cost(float32x4_t y, const uint8_t *source, const float shift[3], bool neutral) {
    float32x4_t b = clip_rgb(vaddq_f32(y, vdupq_n_f32(shift[0])));
    float32x4_t g = clip_rgb(vaddq_f32(y, vdupq_n_f32(shift[1])));
    float32x4_t r = clip_rgb(vaddq_f32(y, vdupq_n_f32(shift[2])));
    float32x4_t cost = vaddq_f32(vabdq_f32(b, vdupq_n_f32(source[0])),
        vaddq_f32(vabdq_f32(g, vdupq_n_f32(source[1])), vabdq_f32(r, vdupq_n_f32(source[2]))));
    if (neutral) {
        float32x4_t blue = vabdq_f32(vsubq_f32(b, g), vdupq_n_f32(source[0] - source[1]));
        float32x4_t red = vabdq_f32(vsubq_f32(r, g), vdupq_n_f32(source[2] - source[1]));
        cost = vaddq_f32(cost, vaddq_f32(blue, red));
    }
    return cost;
}

static uint8_t choose_luma(uint8_t original, const uint8_t *source, const float shift[2][3], bool neutral) {
    const float scale = 255.f / 219.f;
    float y = (original - 16) * scale;
    float limit = neutral ? 26.f : 24.f;
    float candidates[12] = {y, y - limit, y + limit, y + (neutral ? 6.f : 0.f)};
    for (int model = 0; model < 2; model++) {
        for (int c = 0; c < 3; c++) candidates[4 + model * 3 + c] = source[c] - shift[model][c];
        int clip_point = neutral && luminance(source) > 180.f ? 255 : 0;
        candidates[10 + model] = clip_point - fmaxf(shift[model][0], fmaxf(shift[model][1], shift[model][2]));
    }
    float levels[12], costs[12];
    float32x4_t lower = vdupq_n_f32(fmaxf(0.f, y - limit));
    float32x4_t upper = vdupq_n_f32(fminf(255.f, y + limit));
    for (int pack = 0; pack < 12; pack += 4) {
        float32x4_t values = vminq_f32(upper, vmaxq_f32(lower, vld1q_f32(candidates + pack)));
        float32x4_t combined = vfmaq_n_f32(luma_cost(values, source, shift[0], neutral),
                                            luma_cost(values, source, shift[1], neutral), .60f);
        combined = vfmaq_n_f32(combined, vabdq_f32(values, vdupq_n_f32(y)), neutral ? .48f : .32f);
        vst1q_f32(levels + pack, values);
        vst1q_f32(costs + pack, combined);
    }
    int best = 0;
    for (int i = 1; i < 12; i++) if (costs[i] < costs[best]) best = i;
    return clip((int)lrintf(levels[best] / scale + 16.f), 16, 235);
}

// Luma scoring only depends on the original pixel and the NV12 taps used by
// the two interpolation models. Keep this cache valid across identical edges
// at different positions and across frames.
static uint64_t luma_taps(const Planes *p, int x, int y) {
    const uint8_t *current = p->uv + (y / 2) * p->uv_stride + (x & ~1);
    const uint8_t *adjacent = y & 1 ? current + p->uv_stride : current - p->uv_stride;
    if (x & 1) {
        uint32_t top, bottom;
        memcpy(&top, current, sizeof(top));
        memcpy(&bottom, adjacent, sizeof(bottom));
        return (uint64_t)bottom << 32 | top;
    }
    uint16_t top, bottom;
    memcpy(&top, current, sizeof(top));
    memcpy(&bottom, adjacent, sizeof(bottom));
    return (uint64_t)bottom << 32 | top;
}

static inline void refine_luma_pixel(Chroma *state, const Planes *p, int x, int y, size_t index,
                                     LumaCacheEntry *cache) {
    const uint8_t *source = pixel(p, x, y);
    uint8_t *luma = p->y + y * p->y_stride + x;
    const bool neutral = !(state->ink[index] & Ink) && saturation(source) <= 24;
    const uint8_t geometry = 8 | (x & 1) | ((y & 1) << 1) | (neutral ? 4 : 0);
    const uint32_t color = (uint32_t)source[0] | (uint32_t)source[1] << 8 |
        (uint32_t)source[2] << 16 | (uint32_t)*luma << 24;
    LumaCacheEntry *entry = NULL;
    uint64_t taps = 0;
    if (cache) {
        taps = luma_taps(p, x, y);
        uint64_t hash = (taps ^ ((uint64_t)color << 13) ^ geometry) * UINT64_C(0x9e3779b97f4a7c15);
        entry = &cache[hash >> (64 - LumaCacheBits)];
        if (entry->taps == taps && entry->source == color && entry->geometry == geometry) {
            *luma = entry->luma;
            return;
        }
    }
    float shift[2][3];
    for (int model = 0; model < 2; model++) {
        float u = interpolated(p, x, y, 0, model != 0);
        float v = interpolated(p, x, y, 1, model != 0);
        shift[model][0] = BlueU * u;
        shift[model][1] = GreenU * u + GreenV * v;
        shift[model][2] = RedV * v;
    }
    *luma = choose_luma(*luma, source, shift, neutral);
    if (entry) *entry = (LumaCacheEntry){taps, color, geometry, *luma};
}

#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
static void refine_covered_luma(Chroma *state, const Planes *p, size_t first, size_t end,
                                LumaCacheEntry *cache) {
    const size_t last_x = state->width - 3;
    const size_t words = (last_x + 63) / 64;
    for (size_t y = first; y < end; ++y) {
        // A chroma row affects luma from one row above to two rows below its center.
        const size_t row = y / 2;
        const size_t neighbor = y & 1 ? row + 1 : row - 1;
        const uint64_t *a = state->luma_coverage + row * state->luma_words;
        const uint64_t *b = state->luma_coverage + neighbor * state->luma_words;
        for (size_t word = 0; word < words; ++word) {
            uint64_t mask = a[word] | b[word];
            if (!word) mask &= ~UINT64_C(7);
            if (word + 1 == words && last_x % 64)
                mask &= (UINT64_C(1) << (last_x % 64)) - 1;
            while (mask) {
                const size_t x = word * 64 + (unsigned)__builtin_ctzll(mask);
                mask &= mask - 1;
                const size_t index = y * state->width + x;
                state->ink[index] |= AdjustedLuma;
                refine_luma_pixel(state, p, (int)x, (int)y, index, cache);
            }
        }
    }
}
#endif

static void refine_luma(Chroma *state, const Planes *p, size_t count) {
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    if (state->luma_coverage) {
        const size_t end = state->height - 3;
        if (state->parallel_luma && count >= 2048) {
            // Color taps are read-only here. Each branch owns its output
            // rows, pixel flags and luma cache until both branches finish.
            const size_t middle = clip(2 * (int)(state->nodes[count / 2] / state->columns), 4, (int)end - 1);
            dispatch_apply(2, DISPATCH_APPLY_AUTO, ^(size_t band) {
                refine_covered_luma(state, p, band ? middle : 3, band ? end : middle,
                                     band ? state->second_luma_cache : state->luma_cache);
            });
            ++state->luma_parallel_frames;
        } else {
            refine_covered_luma(state, p, 3, end, state->luma_cache);
        }
        return;
    }
#endif
    for (size_t i = 0; i < count; i++) {
        size_t node = state->nodes[i];
        int left = 2 * (int)(node % state->columns), top = 2 * (int)(node / state->columns);
        for (int y = max_int(3, top - 1); y <= min_int((int)state->height - 4, top + 2); y++) {
            for (int x = max_int(3, left - 1); x <= min_int((int)state->width - 4, left + 1); x++) {
                size_t index = y * state->width + x;
                if (state->ink[index] & AdjustedLuma) continue;
                state->ink[index] |= AdjustedLuma;
                refine_luma_pixel(state, p, x, y, index, state->luma_cache);
            }
        }
    }
}

void rcr_macos_chroma_free(void *context) {
    Chroma *state = context;
    if (!state) return;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    free(state->luma_coverage);
    free(state->second_luma_cache);
    if (state->uv_tiles)
        fprintf(stderr, "Mac chroma components split=%zu fallback=%zu\n",
                state->uv_parallel_frames, state->uv_serial_frames);
    free(state->uv_order);
    free(state->uv_tiles);
    if (state->parallel_luma)
        fprintf(stderr, "Mac parallel luma frames=%zu\n", state->luma_parallel_frames);
    if (state->score_targets) fprintf(stderr, "Mac stable targets hits=%zu\n", state->target_hits);
    free(state->score_targets);
    if (state->score_cache) {
        fprintf(stderr, "Mac stable chroma hits=%zu misses=%zu history_tiles=%zu\n",
                state->score_hits, state->score_misses, state->hint_history_updates);
        free(state->score_cache);
    }
    if (state->previous_bgra) {
        fprintf(stderr, "Mac chroma local changed=%zu identical=%zu full=%zu\n",
                state->local_hits, state->unchanged_hits, state->full_conversions);
        if (state->multi_region)
            fprintf(stderr, "Mac chroma multi-region changed=%zu\n", state->multi_region_hits);
        if (state->skip_dense_history)
            fprintf(stderr, "Mac chroma dense-history skipped=%zu\n", state->dense_history_skips);
        free(state->previous_bgra);
    }
    if (state->previous_nv12) CVPixelBufferRelease(state->previous_nv12);
#endif
    if (state->pool) CFRelease(state->pool);
    free(state->luma_cache);
    for (size_t i = 0; i < CacheEntries; i++) free(state->cache[i].bytes);
    free(state->candidates);
    free(state->neutral);
    free(state->ink);
    free(state->marked);
    free(state->mixed_tiles);
    free(state->nodes);
    free(state->order);
    free(state->targets);
    free(state);
}

#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
static int ink_strength(const Chroma *state, bool separated) {
    return max_int(0, (separated ? 3 : 1) + state->ink_bias);
}

static void strengthen_ink_edges(const Chroma *state, const Planes *p) {
    if (ink_strength(state, true) == 0) return;
    const uint8x16_t dark = vdupq_n_u8(48), paper = vdupq_n_u8(146);
    const uint8x16_t two = vdupq_n_u8(2), three = vdupq_n_u8(3);
    const uint8x16_t weak = vdupq_n_u8(ink_strength(state, false));
    const uint8x16_t strong = vdupq_n_u8(ink_strength(state, true));
    const uint8x16_t black = vdupq_n_u8(16), no_chroma = vdupq_n_u8(20);
    for (size_t y = 1; y + 1 < state->height; y++) {
        uint8_t *row = p->y + y * p->y_stride;
        const uint8_t *above = row - p->y_stride, *below = row + p->y_stride;
        const uint8_t *bgra = pixel(p, 0, y);
        const uint8_t *ink = state->ink + y * state->width;
        for (size_t x = 1; x + 16 < state->width; x += 16) {
            const uint8x16_t values = vld1q_u8(row + x);
            uint8x16_t eligible = vcleq_u8(values, dark);
            if (!vmaxvq_u8(eligible)) continue;
            const uint8x16_t left = vshrq_n_u8(vcgeq_u8(vld1q_u8(row + x - 1), paper), 7);
            const uint8x16_t right = vshrq_n_u8(vcgeq_u8(vld1q_u8(row + x + 1), paper), 7);
            const uint8x16_t top = vshrq_n_u8(vcgeq_u8(vld1q_u8(above + x), paper), 7);
            const uint8x16_t bottom = vshrq_n_u8(vcgeq_u8(vld1q_u8(below + x), paper), 7);
            const uint8x16_t horizontal = vaddq_u8(left, right);
            const uint8x16_t vertical = vaddq_u8(top, bottom);
            const uint8x16_t narrow = vcgeq_u8(vmaxq_u8(horizontal, vertical), two);
            const uint8x16_t neutral = vcleq_u8(color_span(vld4q_u8(bgra + 4 * x)), no_chroma);
            eligible = vandq_u8(vandq_u8(vandq_u8(eligible, narrow), neutral),
                               vceqq_u8(vld1q_u8(ink + x), vdupq_n_u8(0)));
            const uint8x16_t separated = vcgeq_u8(vaddq_u8(horizontal, vertical), three);
            const uint8x16_t strength = vbslq_u8(separated, strong, weak);
            const uint8x16_t corrected = vmaxq_u8(black, vqsubq_u8(values, strength));
            vst1q_u8(row + x, vbslq_u8(eligible, corrected, values));
        }
    }
}

static bool motion_exceeds_local_regions(Chroma *state, const Planes *p) {
    const size_t intervals = state->width / (MaxDirtySide + DirtyBlock);
    if (intervals < MaxDirtyRegions + 2) return false;
    const size_t blocks = min_int(MaxMotionProbeBlocks, intervals - 1);
    const size_t spacing = state->width / (blocks + 1);

    // Changes in five columns with this spacing cannot fit in four
    // 128-pixel rectangles. Preserve only the samples during full motion.
    unsigned changed = 0;
    for (size_t row = 0; row < MotionProbeRows; ++row) {
        const size_t y = (row + 1) * state->height / (MotionProbeRows + 1);
        for (size_t block = 0; block < blocks; ++block) {
            const size_t x = (block + 1) * spacing - DirtyBlock / 2;
            const uint8_t *current = pixel(p, x, y);
            uint8_t *previous = state->motion_probe[row][block];
            const size_t bytes = sizeof(state->motion_probe[row][block]);
            if (memcmp(previous, current, bytes)) changed |= 1u << block;
            memcpy(previous, current, bytes);
        }
    }
    const bool dense = state->motion_probe_valid && __builtin_popcount(changed) > MaxDirtyRegions;
    state->motion_probe_valid = true;
    return dense;
}

static bool find_changed_region(const Chroma *state, const Planes *p, Region *region) {
    const size_t stride = state->width * 4;
    size_t left = state->width, top = state->height, right = 0, bottom = 0;
    for (size_t y = 0; y < state->height; ++y) {
        const uint8_t *row = pixel(p, 0, y), *previous = state->previous_bgra + y * stride;
        if (!memcmp(row, previous, stride)) continue;
        if (top == state->height) top = y & ~(size_t)1;
        bottom = (y + 2) & ~(size_t)1;
        if (bottom - top > MaxDirtySide) return false;
        for (size_t x = 0; x < state->width; x += DirtyBlock) {
            const size_t end = x + DirtyBlock < state->width ? x + DirtyBlock : state->width;
            if (!memcmp(row + x * 4, previous + x * 4, (end - x) * 4)) continue;
            if (x < left) left = x;
            if (end > right) right = end;
            if (right - left > MaxDirtySide) return false;
        }
    }
    *region = right ? (Region){left, top, right - left, bottom - top} : (Region){0};
    return true;
}

static bool merge_dirty_block(Region regions[MaxDirtyRegions], size_t *count, Region block) {
    // Consolidate intersecting luma halos before any output writes. A merge
    // can touch another region, so check the enlarged rectangle again.
    for (size_t i = 0; i < *count;) {
        const Region other = regions[i];
        if (block.x > other.x + other.width + 2 * LumaHalo ||
            other.x > block.x + block.width + 2 * LumaHalo ||
            block.y > other.y + other.height + 2 * LumaHalo ||
            other.y > block.y + block.height + 2 * LumaHalo) {
            ++i;
            continue;
        }
        const int left = min_int(block.x, other.x), top = min_int(block.y, other.y);
        const int right = max_int(block.x + block.width, other.x + other.width);
        const int bottom = max_int(block.y + block.height, other.y + other.height);
        if (right - left > MaxDirtySide || bottom - top > MaxDirtySide) return false;
        block = (Region){left, top, right - left, bottom - top};
        regions[i] = regions[--*count];
        i = 0;
    }
    if (*count == MaxDirtyRegions) return false;
    regions[(*count)++] = block;
    return true;
}

static bool find_disjoint_regions(const Chroma *state, const Planes *p,
                                  Region regions[MaxDirtyRegions], size_t *count) {
    const size_t stride = state->width * 4;
    *count = 0;
    for (size_t y = 0; y < state->height; ++y) {
        const uint8_t *row = pixel(p, 0, y), *previous = state->previous_bgra + y * stride;
        if (!memcmp(row, previous, stride)) continue;
        for (size_t x = 0; x < state->width; x += DirtyBlock) {
            const size_t width = min_int(DirtyBlock, state->width - x);
            const Region block = {x, y & ~(size_t)1, width, 2};
            if (memcmp(row + x * 4, previous + x * 4, width * 4) &&
                !merge_dirty_block(regions, count, block)) return false;
        }
    }
    return true;
}

static bool neutral_neighbors(const Chroma *state, const Planes *p, Region region) {
    // Include the luma edge filter's halo and the chroma optimizer's adjacent taps.
    enum { Halo = 10 };
    const size_t right = region.x + region.width, bottom = region.y + region.height;
    if (region.x < Halo || region.y < Halo || right + Halo >= state->width
        || bottom + Halo >= state->height) return false;
    for (size_t y = region.y - Halo; y < bottom + Halo; ++y) {
        for (size_t x = region.x - Halo; x < right + Halo; ++x) {
            const unsigned bit = 1u << (x % 16);
            if (state->marked[(y / 2) * state->columns + x / 2]
                || (state->candidates[y * state->blocks + x / 16] & bit)
                || saturation(pixel(p, x, y)) >= 64) return false;
        }
    }
    return true;
}

static uint8_t neutral_luma(const Chroma *state, const Planes *p, size_t x, size_t y) {
    const uint8_t *source = pixel(p, x, y);
    const int value = scalar_luma(source);
    const size_t filter_end = 1 + 16 * ((state->width - 2) / 16);
    if (!x || !y || x >= filter_end || y + 1 >= state->height || value > 48 ||
        saturation(source) > 20) return (uint8_t)value;
    const unsigned horizontal = (scalar_luma(pixel(p, x - 1, y)) >= 146)
        + (scalar_luma(pixel(p, x + 1, y)) >= 146);
    const unsigned vertical = (scalar_luma(pixel(p, x, y - 1)) >= 146)
        + (scalar_luma(pixel(p, x, y + 1)) >= 146);
    if (horizontal < 2 && vertical < 2) return (uint8_t)value;
    return (uint8_t)max_int(16, value - ink_strength(state, horizontal + vertical >= 3));
}

static void update_neutral_region(Chroma *state, const Planes *p, Region region) {
    const size_t right = region.x + region.width, bottom = region.y + region.height;
    const int left_with_halo = max_int(0, (int)region.x - LumaHalo);
    const int top_with_halo = max_int(0, (int)region.y - LumaHalo);
    const int right_with_halo = min_int(state->width, right + LumaHalo);
    const int bottom_with_halo = min_int(state->height, bottom + LumaHalo);
    for (int y = top_with_halo; y < bottom_with_halo; ++y) {
        for (int x = left_with_halo; x < right_with_halo; ++x)
            p->y[y * p->y_stride + x] = neutral_luma(state, p, x, y);
    }
    for (size_t y = region.y; y < bottom; y += 2) {
        for (size_t x = region.x; x < right; x += 2) {
            const uint8_t *a = pixel(p, x, y), *b = pixel(p, x, y + 1);
            const int blue = a[0] + a[4] + b[0] + b[4];
            const int green = a[1] + a[5] + b[1] + b[5];
            const int red = a[2] + a[6] + b[2] + b[6];
            uint8_t *uv = p->uv + (y / 2) * p->uv_stride + x;
            uv[0] = clip(128 + ((7196 * blue - 5547 * green - 1649 * red + (1 << 15)) >> 16), 16, 240);
            uv[1] = clip(128 + ((-660 * blue - 6536 * green + 7196 * red + (1 << 15)) >> 16), 16, 240);
        }
    }
    const size_t stride = state->width * 4;
    copy_rows(state->previous_bgra + region.y * stride + region.x * 4, stride,
              pixel(p, region.x, region.y), p->bgra_stride, region.width * 4, region.height);
}

static bool copy_previous_nv12(const Chroma *state, const Planes *p) {
    CVPixelBufferRef previous = state->previous_nv12;
    if (CVPixelBufferLockBaseAddress(previous, kCVPixelBufferLock_ReadOnly)) return false;
    copy_rows(p->y, p->y_stride, CVPixelBufferGetBaseAddressOfPlane(previous, 0),
              CVPixelBufferGetBytesPerRowOfPlane(previous, 0), state->width, state->height);
    copy_rows(p->uv, p->uv_stride, CVPixelBufferGetBaseAddressOfPlane(previous, 1),
              CVPixelBufferGetBytesPerRowOfPlane(previous, 1), state->width, state->height / 2);
    CVPixelBufferUnlockBaseAddress(previous, kCVPixelBufferLock_ReadOnly);
    return true;
}

static bool update_local_frame(Chroma *state, const Planes *p) {
    Region regions[MaxDirtyRegions];
    size_t count = 0;
    if (find_changed_region(state, p, &regions[0])) {
        count = regions[0].width != 0;
    } else if (!state->multi_region || !find_disjoint_regions(state, p, regions, &count)) {
        return false;
    }
    for (size_t i = 0; i < count; ++i)
        if (!neutral_neighbors(state, p, regions[i])) return false;

    if (!copy_previous_nv12(state, p)) return false;
    for (size_t i = 0; i < count; ++i) update_neutral_region(state, p, regions[i]);
    state->local_hits += count != 0;
    state->unchanged_hits += count == 0;
    state->multi_region_hits += count > 1;
    return true;
}

static Region hint_region(const Chroma *state, size_t index, size_t columns) {
    const size_t x = (index % columns) * RCRDirtyWidth, y = (index / columns) * RCRDirtyHeight;
    return (Region){x, y, min_int(RCRDirtyWidth, state->width - x), min_int(RCRDirtyHeight, state->height - y)};
}

static void store_hint_history(Chroma *state, const Planes *p, const uint8_t *dirty, size_t count) {
    const size_t stride = state->width * 4;
    const size_t columns = (state->width + RCRDirtyWidth - 1) / RCRDirtyWidth;
    for (size_t i = 0; i < count; ++i) {
        if (!dirty[i]) continue;
        const Region region = hint_region(state, i, columns);
        copy_rows(state->previous_bgra + region.y * stride + region.x * 4, stride,
                  pixel(p, region.x, region.y), p->bgra_stride, region.width * 4, region.height);
        ++state->hint_history_updates;
    }
}

static Region changed_pixels(const Chroma *state, const Planes *p, Region tile) {
    const size_t stride = state->width * 4;
    size_t left = tile.width, right = 0, top = tile.height, bottom = 0;
    for (size_t row = 0; row < tile.height; ++row) {
        const size_t y = tile.y + row;
        const uint8_t *current = pixel(p, tile.x, y);
        const uint8_t *previous = state->previous_bgra + y * stride + tile.x * 4;
        if (!memcmp(current, previous, tile.width * 4)) continue;
        for (size_t x = 0; x < left; ++x) {
            if (!memcmp(current + 4 * x, previous + 4 * x, 4)) continue;
            left = x;
        }
        for (size_t x = tile.width; x > right; --x) {
            if (!memcmp(current + 4 * (x - 1), previous + 4 * (x - 1), 4)) continue;
            right = x;
        }
        if (top == tile.height) top = row;
        bottom = row + 1;
    }
    if (!right) return (Region){0};
    left &= ~(size_t)1;
    top &= ~(size_t)1;
    right = (right + 1) & ~(size_t)1;
    bottom = (bottom + 1) & ~(size_t)1;
    return (Region){tile.x + left, tile.y + top, right - left, bottom - top};
}

static bool hinted_neighbors_neutral(const Chroma *state, const Planes *p, Region region) {
    enum { Halo = 10 };
    const size_t left = max_int(0, (int)region.x - Halo);
    const size_t top = max_int(0, (int)region.y - Halo);
    const size_t right = min_int(state->width, region.x + region.width + Halo);
    const size_t bottom = min_int(state->height, region.y + region.height + Halo);
    for (size_t y = top / 2; y < bottom / 2; ++y) {
        const uint8_t *marked = state->marked + y * state->columns;
        if (memchr(marked + left / 2, 1, (right - left) / 2)) return false;
    }
    for (size_t y = top; y < bottom; ++y) {
        const uint16_t *candidates = state->candidates + y * state->blocks;
        const size_t first = left / 16, last = (right - 1) / 16;
        for (size_t block = first; block <= last; ++block) {
            uint32_t mask = UINT16_MAX;
            if (block == first) mask &= UINT16_MAX << (left % 16);
            if (block == last && right % 16) mask &= (1u << (right % 16)) - 1;
            if (candidates[block] & mask) return false;
        }
        size_t x = left;
        for (; x + 16 <= right; x += 16) {
            const uint8x16_t span = color_span(vld4q_u8(pixel(p, x, y)));
            if (vmaxvq_u8(span) >= 64) return false;
        }
        for (; x < right; ++x)
            if (saturation(pixel(p, x, y)) >= 64) return false;
    }
    return true;
}

static bool update_hinted_frame(Chroma *state, const Planes *p, const uint8_t *dirty, size_t size) {
    const size_t columns = (state->width + RCRDirtyWidth - 1) / RCRDirtyWidth;
    const size_t tiles = rcr_dirty_tile_count(state->width, state->height);
    if (size != tiles || tiles > RCRMaxDirtyTiles) return false;

    Region changed[RCRMaxDirtyTiles / 3];
    size_t count = 0;
    for (size_t index = 0; index < tiles; ++index) {
        if (!dirty[index]) continue;
        const Region region = changed_pixels(state, p, hint_region(state, index, columns));
        if (!region.width) continue;
        if (count >= tiles / 3 || !hinted_neighbors_neutral(state, p, region)) return false;
        changed[count++] = region;
    }

    // The caller has accumulated damage from the last converted surface.
    // Verify every affected halo before touching the cache. Color refinements
    // must run in their original order whenever the regions reach an ink node.
    if (!copy_previous_nv12(state, p)) return false;
    for (size_t i = 0; i < count; ++i)
        update_neutral_region(state, p, changed[i]);
    state->local_hits += count != 0;
    state->unchanged_hits += count == 0;
    state->multi_region_hits += count > 1;
    return true;
}

#endif

void *rcr_macos_chroma_create(uint16_t width, uint16_t height) {
    // The sender also enforces a pixels-per-second budget. Allow native Mac
    // aspect ratios at lower frame rates while bounding per-frame scratch memory.
    if (width < 48 || height < 48 || width > 1920 || height > 1920 ||
        (uint32_t)width * height > 1920 * 1280 || (width & 1) || (height & 1)) return NULL;
    @autoreleasepool {
        Chroma *state = calloc(1, sizeof(*state));
        if (!state) return NULL;
        bool cache_luma = true;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
        cache_luma = getenv("RCR_LATENCY_DISABLE_LUMA_CACHE") == NULL;
#endif
        if (cache_luma) state->luma_cache = calloc(LumaCacheEntries, sizeof(*state->luma_cache));
        state->width = width;
        state->height = height;
        state->columns = width / 2;
        state->blocks = (width + 15) / 16;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
        if (getenv("RCR_LATENCY_PARALLEL_CHROMA_COMPONENTS"))
            state->uv_tiles = calloc(rcr_dirty_tile_count(width, height), sizeof(*state->uv_tiles));
        const bool parallel_luma = getenv("RCR_LATENCY_PARALLEL_LUMA") != NULL;
        if (getenv("RCR_LATENCY_LUMA_ROW_COVERAGE") || parallel_luma) {
            state->luma_words = (width + 63) / 64;
            state->luma_coverage = malloc(state->luma_words * (height / 2) * sizeof(uint64_t));
            if (state->luma_coverage) fprintf(stderr, "Mac chroma luma row coverage enabled\n");
        }
        if (parallel_luma && state->luma_coverage) {
            if (state->luma_cache)
                state->second_luma_cache = calloc(LumaCacheEntries, sizeof(*state->second_luma_cache));
            state->parallel_luma = !state->luma_cache || state->second_luma_cache;
        }
        const char *variant = getenv("RCR_LATENCY_CHROMA_VARIANT");
        if (variant) {
            const bool local = strcmp(variant, "calibrated-local") == 0;
            state->calibrated_ink = local || strcmp(variant, "calibrated") == 0;
            state->parallel_conversion = state->calibrated_ink || strcmp(variant, "parallel") == 0;
            const char *bias = getenv("RCR_LATENCY_INK_BIAS");
            if (state->calibrated_ink && bias) {
                char *end;
                const long value = strtol(bias, &end, 10);
                if (end != bias && !*end && value >= -3 && value <= 3) {
                    state->ink_bias = (int)value;
                    fprintf(stderr, "Mac chroma experiment ink_bias=%d\n", state->ink_bias);
                }
            }
            if (local) {
                state->previous_bgra = malloc((size_t)width * height * 4);
                state->multi_region = getenv("RCR_LATENCY_CHROMA_MULTI_REGION") != NULL;
                state->skip_dense_history = getenv("RCR_LATENCY_CHROMA_DENSE_HISTORY") != NULL;
                if (getenv("RCR_LATENCY_CHROMA_STABLE_SCORES"))
                    state->score_cache = calloc(ScoreCacheEntries, sizeof(*state->score_cache));
                if (state->score_cache && getenv("RCR_LATENCY_CHROMA_STABLE_TARGETS"))
                    state->score_targets = calloc(ScoreCacheEntries, sizeof(*state->score_targets));
            }
            if (state->parallel_conversion) fprintf(stderr, "Mac chroma experiment variant=%s\n", variant);
        }
#endif
        size_t cells = state->columns * (height / 2);
        state->candidates = malloc(state->blocks * height * sizeof(*state->candidates));
        state->neutral = malloc(state->blocks * height * sizeof(*state->neutral));
        state->ink = malloc((size_t)width * height);
        state->marked = malloc(cells);
        state->mixed_tiles = malloc((size_t)((width + 31) / 32) * ((height + 15) / 16));
        state->nodes = malloc(cells * sizeof(*state->nodes));
        state->order = malloc(cells * sizeof(*state->order));
        NSDictionary *attributes = @{
            (__bridge NSString *)kCVPixelBufferWidthKey: @(width),
            (__bridge NSString *)kCVPixelBufferHeightKey: @(height),
            (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
            (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{},
        };
        if (!state->candidates || !state->neutral || !state->ink || !state->marked || !state->mixed_tiles ||
            !state->nodes || !state->order ||
            CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)attributes, &state->pool)) {
            rcr_macos_chroma_free(state);
            return NULL;
        }
        return state;
    }
}

static CVPixelBufferRef convert_to_nv12(void *context, CVPixelBufferRef bgra, CVPixelBufferPoolRef pool
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
                                       , const uint8_t *dirty, size_t dirty_count, uint64_t sequence
#endif
                                       ) {
    Chroma *state = context;
    if (!bgra || CVPixelBufferGetPixelFormatType(bgra) != kCVPixelFormatType_32BGRA ||
        CVPixelBufferGetWidth(bgra) != state->width || CVPixelBufferGetHeight(bgra) != state->height)
        return NULL;

    CVPixelBufferRef nv12 = NULL;
    if (CVPixelBufferPoolCreatePixelBuffer(NULL, pool ? pool : state->pool, &nv12)) return NULL;
    if (pool && (CVPixelBufferGetPixelFormatType(nv12) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                 || CVPixelBufferGetWidth(nv12) != state->width
                 || CVPixelBufferGetHeight(nv12) != state->height
                 || CVPixelBufferGetPlaneCount(nv12) != 2)) {
        CVPixelBufferRelease(nv12);
        return NULL;
    }
    if (CVPixelBufferLockBaseAddress(bgra, kCVPixelBufferLock_ReadOnly)) {
        CVPixelBufferRelease(nv12);
        return NULL;
    }
    if (CVPixelBufferLockBaseAddress(nv12, 0)) {
        CVPixelBufferUnlockBaseAddress(bgra, kCVPixelBufferLock_ReadOnly);
        CVPixelBufferRelease(nv12);
        return NULL;
    }
    const Planes planes = {
        CVPixelBufferGetBaseAddress(bgra),
        CVPixelBufferGetBaseAddressOfPlane(nv12, 0),
        CVPixelBufferGetBaseAddressOfPlane(nv12, 1),
        CVPixelBufferGetBytesPerRow(bgra),
        CVPixelBufferGetBytesPerRowOfPlane(nv12, 0),
        CVPixelBufferGetBytesPerRowOfPlane(nv12, 1),
    };
    bool valid = planes.bgra && planes.y && planes.uv &&
        planes.bgra_stride >= state->width * 4 &&
        planes.y_stride >= state->width && planes.uv_stride >= state->width;
    bool local = false;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    const bool dense = valid && state->previous_bgra && state->skip_dense_history &&
        motion_exceeds_local_regions(state, &planes);
    if (valid && state->previous_nv12 && !dense) {
        local = dirty ? update_hinted_frame(state, &planes, dirty, dirty_count)
                      : update_local_frame(state, &planes);
    }
#endif
    if (valid && !local) {
        bool refined = true;
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
        const uint8_t *stable_hints = state->score_cache && state->previous_nv12 &&
            dirty_count == rcr_dirty_tile_count(state->width, state->height) ? dirty : NULL;
        if (state->score_cache && ++state->score_generation == 0) {
            memset(state->score_cache, 0, ScoreCacheEntries * sizeof(*state->score_cache));
            state->score_generation = 1;
        }
        if (state->parallel_conversion) {
            // Chroma rows straddle pairs of luma rows. Keep each pair with one worker.
            const size_t split = (state->height / 2) & ~(size_t)1;
            dispatch_apply(2, DISPATCH_APPLY_AUTO, ^(size_t band) {
                convert_rows(state, &planes, band ? split : 0, band ? state->height : split);
            });
        } else
#endif
        {
            convert_rows(state, &planes, 0, state->height);
        }
        size_t count = find_ink(state, &planes);
        if (count) {
            Region region = bounds(state, count);
            bool cacheable = region.width * region.height * 4 <= MaxCachedSourceBytes;
            if (!cacheable || !restore(state, &planes, region)) {
                refined = reserve_targets(state, count);
                if (refined) {
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
                    prepare_targets(state, &planes, count, stable_hints);
                    refine_chroma(state, &planes, count, stable_hints);
#else
                    prepare_targets(state, &planes, count);
                    refine_chroma(state, &planes, count);
#endif
                    refine_luma(state, &planes, count);
                    if (cacheable) remember(state, &planes, region);
                }
            }
        }
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
        if (state->calibrated_ink) strengthen_ink_edges(state, &planes);
        if (state->previous_bgra) {
            ++state->full_conversions;
            state->dense_history_skips += dense;
            if (refined && !dense) {
                if (stable_hints) {
                    store_hint_history(state, &planes, stable_hints, dirty_count);
                } else {
                    const size_t stride = state->width * 4;
                    copy_rows(state->previous_bgra, stride, planes.bgra, planes.bgra_stride, stride, state->height);
                }
                local = true;
            } else if (state->previous_nv12) {
                CVPixelBufferRelease(state->previous_nv12);
                state->previous_nv12 = NULL;
            }
        }
#endif
    }
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    if (local) {
        if (state->previous_nv12) CVPixelBufferRelease(state->previous_nv12);
        state->previous_nv12 = CVPixelBufferRetain(nv12);
    }
    if (valid) state->damage_sequence = local ? sequence : 0;
#endif
    CVPixelBufferUnlockBaseAddress(nv12, 0);
    CVPixelBufferUnlockBaseAddress(bgra, kCVPixelBufferLock_ReadOnly);
    if (!valid) {
        CVPixelBufferRelease(nv12);
        return NULL;
    }
    CVBufferSetAttachment(nv12, kCVImageBufferYCbCrMatrixKey,
                          kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVAttachmentMode_ShouldPropagate);
    return nv12;
}

CVPixelBufferRef rcr_macos_chroma_convert(void *context, CVPixelBufferRef bgra) {
#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
    return convert_to_nv12(context, bgra, NULL, NULL, 0, 0);
#else
    return convert_to_nv12(context, bgra, NULL);
#endif
}

#if defined(RCR_MACOS_CHROMA_EXPERIMENT)
CVPixelBufferRef rcr_macos_chroma_convert_dirty(void *context, CVPixelBufferRef bgra,
                                               const uint8_t *dirty, size_t count) {
    return convert_to_nv12(context, bgra, NULL, dirty, count, 0);
}

size_t rcr_macos_chroma_dirty_hits(void *context) {
    return ((Chroma *)context)->local_hits;
}

CVPixelBufferRef rcr_macos_chroma_convert_capture(void *context, CVPixelBufferRef bgra,
                                                 CVPixelBufferPoolRef pool, uint64_t sequence) {
    const Chroma *state = context;
    const uint64_t previousSequence = state->damage_sequence;
    if (previousSequence && previousSequence < sequence) {
        CFTypeRef attachment = CVBufferCopyAttachment(bgra, RCRDirtyStampKey, NULL);
        if (attachment) {
            const size_t tiles = rcr_dirty_tile_count(state->width, state->height);
            uint8_t dirty[RCRMaxDirtyTiles];
            size_t count = 0;
            if (CFGetTypeID(attachment) == CFDataGetTypeID() && tiles <= RCRMaxDirtyTiles &&
                CFDataGetLength(attachment) == (CFIndex)((tiles + 1) * sizeof(uint64_t))) {
                const uint8_t *stamps = CFDataGetBytePtr(attachment);
                uint64_t frame;
                memcpy(&frame, stamps, sizeof(frame));
                if (frame == sequence) {
                    count = tiles;
                    size_t dirty_count = 0;
                    for (size_t i = 0; i < tiles; ++i) {
                        uint64_t modified;
                        memcpy(&modified, stamps + (i + 1) * sizeof(modified), sizeof(modified));
                        dirty[i] = modified > previousSequence;
                        dirty_count += dirty[i];
                    }
                    if (dirty_count > tiles / 2) count = 0;
                }
            }
            CFRelease(attachment);
            return convert_to_nv12(context, bgra, pool, dirty, count, sequence);
        }
    }
    return convert_to_nv12(context, bgra, pool, NULL, 0, sequence);
}

CVPixelBufferRef rcr_macos_chroma_convert_with_encoder_pool(void *context, CVPixelBufferRef bgra,
                                                           CVPixelBufferPoolRef pool) {
    if (!pool) return NULL;
    CVPixelBufferRef output = convert_to_nv12(context, bgra, pool, NULL, 0, 0);
    if (output && CVPixelBufferFillExtendedPixels(output) != kCVReturnSuccess) {
        CVPixelBufferRelease(output);
        return NULL;
    }
    return output;
}
#endif

#else
void *rcr_macos_chroma_create(uint16_t width, uint16_t height) {
    (void)width;
    (void)height;
    return NULL;
}
void rcr_macos_chroma_free(void *context) { (void)context; }
CVPixelBufferRef rcr_macos_chroma_convert(void *context, CVPixelBufferRef bgra) {
    (void)context;
    (void)bgra;
    return NULL;
}
#endif
