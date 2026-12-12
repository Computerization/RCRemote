#ifndef RCR_MACOS_VIDEO_PRESENT_COLOR_H
#define RCR_MACOS_VIDEO_PRESENT_COLOR_H

#include <stddef.h>
#include <stdint.h>

// Same layout as the four float4 values in the Metal kernel. RGB rows accept
// normalized Y, Cb, Cr and a constant one. The last row holds the chroma origin.
typedef struct {
    float rows[4][4];
} RcrColor;

static inline RcrColor rcr_nv12_color(float kr, float kb, int full,
                                     float chroma_x, float chroma_y) {
    const float kg = 1.0f - kr - kb;
    const float y_scale = full ? 1.0f : 255.0f / 219.0f;
    const float c_scale = full ? 1.0f : 255.0f / 224.0f;
    const float y_offset = full ? 0.0f : -16.0f / 219.0f;
    const float c_center = 128.0f / 255.0f;
    const float r_cr = 2.0f * (1.0f - kr) * c_scale;
    const float b_cb = 2.0f * (1.0f - kb) * c_scale;
    const float g_cb = -kb * b_cb / kg, g_cr = -kr * r_cr / kg;
    return (RcrColor) {{
        {y_scale, 0.0f, r_cr, y_offset - r_cr * c_center},
        {y_scale, g_cb, g_cr, y_offset - (g_cb + g_cr) * c_center},
        {y_scale, b_cb, 0.0f, y_offset - b_cb * c_center},
        {chroma_x, chroma_y, 0.0f, 0.0f},
    }};
}

typedef struct {
    size_t lo, hi;
    unsigned hi_quarters;
} RcrChromaSample;

static inline RcrChromaSample rcr_chroma_sample(size_t p, size_t count, float origin) {
    // For a chroma texture half the luma size, Metal samples at
    // (p + origin) / 2 - 0.5 in chroma texel indices. The supported origins
    // put every sample at a quarter-texel increment.
    const size_t center = p / 2;
    if (origin == 0.5f && (p & 1) == 0)
        return (RcrChromaSample){center ? center - 1 : 0, center, 3};
    const size_t next = center + 1 < count ? center + 1 : center;
    const unsigned weight = origin == 0.5f ? 1 : (p & 1) * 2;
    return (RcrChromaSample){center, next, weight};
}

static inline uint8_t rcr_rgb8(float x) {
    if (x <= 0.0f) return 0;
    if (x >= 1.0f) return 255;
    return (uint8_t)(x * 255.0f + 0.5f);
}

static inline void rcr_nv12_to_bgra(const uint8_t *restrict y_plane, size_t y_pitch,
                                    const uint8_t *restrict uv_plane, size_t uv_pitch,
                                    uint8_t *restrict bgra, size_t width, size_t height,
                                    const RcrColor *color) {
    const float (*row)[4] = color->rows;
    uint16_t vertical[width];
    uint16_t cb[width], cr[width];
    for (size_t y = 0; y < height; ++y) {
        const RcrChromaSample cy = rcr_chroma_sample(y, height / 2, row[3][1]);
        const uint8_t *y_data = y_plane + y * y_pitch;
        const uint8_t *uv_top = uv_plane + cy.lo * uv_pitch;
        const uint8_t *uv_bottom = uv_plane + cy.hi * uv_pitch;
        uint8_t *dst = bgra + y * width * 4;
        const unsigned below = cy.hi_quarters, above = 4 - below;
        for (size_t x = 0; x < width; ++x)
            vertical[x] = uv_top[x] * above + uv_bottom[x] * below;
        for (size_t x = 0; x < width; ++x) {
            const RcrChromaSample cx = rcr_chroma_sample(x, width / 2, row[3][0]);
            const size_t lo = cx.lo * 2, hi = cx.hi * 2;
            const unsigned right = cx.hi_quarters, left = 4 - right;
            cb[x] = vertical[lo] * left + vertical[hi] * right;
            cr[x] = vertical[lo + 1] * left + vertical[hi + 1] * right;
        }
        // The independent RGB loop lets the compiler vectorize the matrix and
        // store without gathering neighboring chroma values for each pixel.
        for (size_t x = 0; x < width; ++x) {
            const float u = cb[x] * (1.0f / 4080.0f);
            const float v = cr[x] * (1.0f / 4080.0f);
            const float luma = y_data[x] * (1.0f / 255.0f) * row[0][0];
            dst[x * 4] = rcr_rgb8(luma + u * row[2][1] + row[2][3]);
            dst[x * 4 + 1] = rcr_rgb8(luma + u * row[1][1] + v * row[1][2] + row[1][3]);
            dst[x * 4 + 2] = rcr_rgb8(luma + v * row[0][2] + row[0][3]);
            dst[x * 4 + 3] = 255;
        }
    }
}

#endif
