#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#include <math.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#if defined(__aarch64__)
#include <arm_neon.h>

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

typedef struct {
    CVPixelBufferPoolRef pool;
    size_t width, height, columns, blocks;
    uint16_t *candidates;
    uint8_t *ink, *marked, *mixed_tiles;
    uint32_t *nodes, *order;
    Target *targets;
    size_t target_capacity;
    CachedRegion cache[CacheEntries];
    size_t next_cache;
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

static inline uint16_t saturated_pixels(uint8x16x4_t bgra) {
    return pixel_mask(vcgeq_u8(color_span(bgra), vdupq_n_u8(64)));
}

static uint16_t adjacent_paper(const Planes *p, size_t x, size_t y) {
    const uint8_t *center = pixel(p, x, y);
    const uint8x16_t limit = vdupq_n_u8(24);
    uint16_t row = pixel_mask(vcleq_u8(color_span(vld4q_u8(center)), limit));
    uint16_t horizontal = (uint16_t)((row << 1) | (row >> 1));
    if (saturation(center - 4) <= 24) horizontal |= 1;
    if (saturation(center + 64) <= 24) horizontal |= 1u << 15;
    uint8x16_t above = color_span(vld4q_u8(center - p->bgra_stride));
    uint8x16_t below = color_span(vld4q_u8(center + p->bgra_stride));
    return horizontal | pixel_mask(vcleq_u8(vminq_u8(above, below), limit));
}

static inline uint8_t scalar_luma(const uint8_t *bgra) {
    int value = 1016 * bgra[0] + 10064 * bgra[1] + 2991 * bgra[2];
    return (uint8_t)(16 + ((value + (1 << 13)) >> 14));
}

// Convert BGRA to video-range BT.709 NV12 and collect the saturation mask
// while the BGRA pixels are still in registers.
static void convert(Chroma *state, const Planes *p) {
    const size_t blocks = state->width / 16;
    for (size_t row = 0; row < state->height; row += 2) {
        const uint8_t *top = pixel(p, 0, row);
        const uint8_t *bottom = top + p->bgra_stride;
        uint8_t *yt = p->y + row * p->y_stride;
        uint8_t *yb = yt + p->y_stride;
        uint8_t *uv = p->uv + (row / 2) * p->uv_stride;
        uint16_t *top_mask = state->candidates + row * state->blocks;
        uint16_t *bottom_mask = top_mask + state->blocks;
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
            top_mask[block] = saturated_pixels(a);
            bottom_mask[block] = saturated_pixels(b);
        }
        if (blocks == state->blocks) continue;

        unsigned saturated_top = 0, saturated_bottom = 0;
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
            if (saturation(a) >= 64) saturated_top |= bit;
            if (saturation(a + 4) >= 64) saturated_top |= bit << 1;
            if (saturation(b) >= 64) saturated_bottom |= bit;
            if (saturation(b + 4) >= 64) saturated_bottom |= bit << 1;
        }
        top_mask[blocks] = (uint16_t)saturated_top;
        bottom_mask[blocks] = (uint16_t)saturated_bottom;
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
}

static size_t find_ink(Chroma *state, const Planes *p) {
    memset(state->ink, 0, state->width * state->height);
    memset(state->marked, 0, state->columns * (state->height / 2));
    size_t count = 0;
    for (size_t y = 3; y < state->height - 3; y++) {
        for (size_t block = 0; block < state->blocks; block++) {
            unsigned candidates = state->candidates[y * state->blocks + block];
            if (candidates && __builtin_popcount(candidates) >= 8 && block > 0 && block + 1 < state->blocks) {
                // A colored pixel without a neutral neighbor cannot be classified as ink.
                // Filter dense color blocks together and retain the scalar edge rules.
                candidates &= adjacent_paper(p, block * 16, y);
            }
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
        return true;
    }
    return false;
}

static void remember(Chroma *state, const Planes *p, Region region) {
    CachedRegion *entry = &state->cache[state->next_cache++ % CacheEntries];
    size_t area = region.width * region.height;
    size_t size = area * 5 + area / 2;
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

static void prepare_targets(Chroma *state, const Planes *p, size_t count) {
    size_t tile_columns = (state->width + 31) / 32;
    memset(state->mixed_tiles, 0, tile_columns * ((state->height + 15) / 16));
    for (size_t i = 0; i < count; i++) {
        uint32_t node = state->nodes[i];
        int x = 2 * (int)(node % state->columns), y = 2 * (int)(node / state->columns);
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
                ColorDifference value = color_difference(interpolated(p, x, y, 0, model != 0),
                                                          interpolated(p, x, y, 1, model != 0));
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
    const float neutral_penalty = target->priority <= 2 ? .75f : .46f;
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

static void refine_chroma(Chroma *state, const Planes *p, size_t count) {
    size_t tier[PriorityLevels] = {0};
    for (size_t i = 0; i < count; i++) tier[state->targets[i].priority]++;
    size_t position = 0;
    for (int i = PriorityLevels - 1; i >= 0; i--) {
        size_t length = tier[i];
        tier[i] = position;
        position += length;
    }
    for (size_t i = 0; i < count; i++) state->order[tier[state->targets[i].priority]++] = (uint32_t)i;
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

static void refine_luma(Chroma *state, const Planes *p, size_t count) {
    for (size_t i = 0; i < count; i++) {
        size_t node = state->nodes[i];
        int left = 2 * (int)(node % state->columns), top = 2 * (int)(node / state->columns);
        for (int y = max_int(3, top - 1); y <= min_int((int)state->height - 4, top + 2); y++) {
            for (int x = max_int(3, left - 1); x <= min_int((int)state->width - 4, left + 1); x++) {
                size_t index = y * state->width + x;
                if (state->ink[index] & AdjustedLuma) continue;
                state->ink[index] |= AdjustedLuma;
                const uint8_t *source = pixel(p, x, y);
                float shift[2][3];
                for (int model = 0; model < 2; model++) {
                    float u = interpolated(p, x, y, 0, model != 0);
                    float v = interpolated(p, x, y, 1, model != 0);
                    shift[model][0] = BlueU * u;
                    shift[model][1] = GreenU * u + GreenV * v;
                    shift[model][2] = RedV * v;
                }
                uint8_t *luma = p->y + y * p->y_stride + x;
                bool neutral = !(state->ink[index] & Ink) && saturation(source) <= 24;
                *luma = choose_luma(*luma, source, shift, neutral);
            }
        }
    }
}

void rcr_macos_chroma_free(void *context) {
    Chroma *state = context;
    if (!state) return;
    if (state->pool) CFRelease(state->pool);
    for (size_t i = 0; i < CacheEntries; i++) free(state->cache[i].bytes);
    free(state->candidates);
    free(state->ink);
    free(state->marked);
    free(state->mixed_tiles);
    free(state->nodes);
    free(state->order);
    free(state->targets);
    free(state);
}

void *rcr_macos_chroma_create(uint16_t width, uint16_t height) {
    // The sender also enforces a pixels-per-second budget. Allow native Mac
    // aspect ratios at lower frame rates while bounding per-frame scratch memory.
    if (width < 48 || height < 48 || width > 1920 || height > 1920 ||
        (uint32_t)width * height > 1920 * 1280 || (width & 1) || (height & 1)) return NULL;
    @autoreleasepool {
        Chroma *state = calloc(1, sizeof(*state));
        if (!state) return NULL;
        state->width = width;
        state->height = height;
        state->columns = width / 2;
        state->blocks = (width + 15) / 16;
        size_t cells = state->columns * (height / 2);
        state->candidates = malloc(state->blocks * height * sizeof(*state->candidates));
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
        if (!state->candidates || !state->ink || !state->marked || !state->mixed_tiles ||
            !state->nodes || !state->order ||
            CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)attributes, &state->pool)) {
            rcr_macos_chroma_free(state);
            return NULL;
        }
        return state;
    }
}

CVPixelBufferRef rcr_macos_chroma_convert(void *context, CVPixelBufferRef bgra) {
    Chroma *state = context;
    if (!bgra || CVPixelBufferGetPixelFormatType(bgra) != kCVPixelFormatType_32BGRA ||
        CVPixelBufferGetWidth(bgra) != state->width || CVPixelBufferGetHeight(bgra) != state->height)
        return NULL;

    CVPixelBufferRef nv12 = NULL;
    if (CVPixelBufferPoolCreatePixelBuffer(NULL, state->pool, &nv12)) return NULL;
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
    if (valid) {
        convert(state, &planes);
        size_t count = find_ink(state, &planes);
        if (count) {
            Region region = bounds(state, count);
            bool cacheable = region.width * region.height * 4 <= MaxCachedSourceBytes;
            if ((!cacheable || !restore(state, &planes, region)) && reserve_targets(state, count)) {
                prepare_targets(state, &planes, count);
                refine_chroma(state, &planes, count);
                refine_luma(state, &planes, count);
                if (cacheable) remember(state, &planes, region);
            }
        }
    }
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
