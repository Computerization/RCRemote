Texture2D<float4> firstFrame : register(t0);
Texture2D<float4> secondFrame : register(t1);
Texture2D<float4> motionField : register(t2);
SamplerState linearClamp : register(s0);

cbuffer VideoSizes : register(b0) {
    float2 sourceSize;
    float2 outputSize;
    float motionBlockSize;
    float phase;
};

float4 fullscreen_vertex(uint vertex : SV_VertexID) : SV_Position {
    float2 corner = float2((vertex << 1) & 2, vertex & 2);
    return float4(corner * float2(2, -2) + float2(-1, 1), 0, 1);
}

static const int probeCount = 7;
static const float2 probes[probeCount] = {
    float2(0, 0), float2(-5, -6), float2(6, -4), float2(-6, 4), float2(4, 6),
    float2(-3, -2), float2(2, 3)
};

static const float2 checkProbes[4] = {
    float2(1, -6), float2(-5, -1), float2(5, 2), float2(-1, 6)
};

struct MotionSearch {
    float2 center;
    float2 spacing;
    float2 texel;
    int2 minShift;
    int2 maxShift;
    float3 reference[probeCount];
};

struct MotionMatch {
    int2 shift;
    float error;
};

float color_error(float3 difference) {
    return dot(abs(difference), float3(0.25, 0.55, 0.20));
}

float motion_error(MotionSearch search, int2 shift, float limit) {
    float2 center = search.center + shift * search.texel;
    float error = 0;
    [unroll] for (int probe = 0; probe < 3; ++probe) {
        float2 uv = center + probes[probe] * search.spacing;
        error += color_error(secondFrame.SampleLevel(linearClamp, uv, 0).rgb - search.reference[probe]);
    }
    // Partial sums can only grow. Skip the remaining fetches on a clear mismatch.
    [branch] if (error <= limit) {
        [unroll] for (int remaining = 3; remaining < probeCount; ++remaining) {
            float2 uv = center + probes[remaining] * search.spacing;
            error += color_error(secondFrame.SampleLevel(linearClamp, uv, 0).rgb - search.reference[remaining]);
        }
    }
    return error;
}

bool distinct_motion(int2 a, int2 b) {
    return any(abs(a - b) > 1);
}

void consider_motion(MotionSearch search, int2 shift, float limit, inout MotionMatch best, inout MotionMatch alternate) {
    if (any(shift < search.minShift) || any(shift > search.maxShift)) return;

    bool distinct = distinct_motion(shift, best.shift);
    float cutoff = min(limit, distinct ? alternate.error : best.error);
    float error = motion_error(search, shift, cutoff);
    if (error > cutoff) return;

    // Compare photometric errors directly. Use distance only to break an exact tie.
    if (error < best.error || (error == best.error && dot(shift, shift) < dot(best.shift, best.shift))) {
        if (distinct) {
            alternate = best;
        } else if (!distinct_motion(shift, alternate.shift)) {
            alternate.error = probeCount + 1;
        }
        best.shift = shift;
        best.error = error;
    } else if (distinct && error < alternate.error) {
        alternate.shift = shift;
        alternate.error = error;
    }
}

void refine_motion(MotionSearch search, int step, inout MotionMatch best, inout MotionMatch alternate) {
    int2 base = best.shift;
    [loop] for (int y = -1; y <= 1; ++y) {
        [loop] for (int x = -1; x <= 1; ++x) {
            if (x == 0 && y == 0) continue;
            consider_motion(search, base + int2(x, y) * step, probeCount + 1, best, alternate);
        }
    }
}

float4 estimate_motion(float4 pixel : SV_Position) : SV_Target {
    const float noMatch = probeCount + 1;
    const float acceptableError = 0.045 * probeCount;
    const float ambiguityMargin = 0.003 * probeCount;
    float2 blockStart = floor(pixel.xy) * motionBlockSize;
    float2 extent = min(motionBlockSize, sourceSize - blockStart);
    float2 center = blockStart + extent * 0.5;
    float2 spacing = min((extent - 1) / 16, 2.5);

    MotionSearch search;
    search.texel = rcp(sourceSize);
    search.center = center * search.texel;
    search.spacing = spacing * search.texel;
    // Keep the entire probe footprint in bounds so clamping cannot create a match.
    search.minShift = int2(ceil(0.5 - center + spacing * 6));
    search.maxShift = int2(floor(sourceSize - 0.5 - center - spacing * 6));
    float3 darkest = 1;
    float3 lightest = 0;
    [unroll] for (int probe = 0; probe < probeCount; ++probe) {
        float2 uv = search.center + probes[probe] * search.spacing;
        float3 color = firstFrame.SampleLevel(linearClamp, uv, 0).rgb;
        search.reference[probe] = color;
        darkest = min(darkest, color);
        lightest = max(lightest, color);
    }
    float initial = motion_error(search, int2(0, 0), noMatch);
    if (initial < 0.008 * probeCount) return float4(0, 0, 1, 0);
    if (color_error(lightest - darkest) < 0.035) return float4(0, 0, 0, 0);

    MotionMatch best = {int2(0, 0), initial};
    MotionMatch alternate = {int2(0, 0), noMatch};
    // Keep the six-pixel grid. Spend its four outer corners on one-pixel moves.
    [loop] for (int y = -2; y <= 2; ++y) {
        [loop] for (int x = -2; x <= 2; ++x) {
            if ((x == 0 && y == 0) || (abs(x) == 1 && abs(y) == 2)) continue;
            int2 shift = int2(x, y) * 6;
            if (abs(x) == 2 && abs(y) == 2) {
                shift = x == y ? int2(x >> 1, 0) : int2(0, y >> 1);
            }
            consider_motion(search, shift, noMatch, best, alternate);
        }
    }
    refine_motion(search, 3, best, alternate);

    // Leave four candidates for the periodicity check after refinement.
    [branch] if (best.error > 0.006 * probeCount) {
        [loop] for (int row = -12; row <= 12; ++row) {
            if (abs(row) <= 2) continue;
            consider_motion(search, int2(0, row * 6), noMatch, best, alternate);
        }
    }
    if (abs(best.shift.y) >= 18) {
        int2 base = best.shift;
        [loop] for (int y = -3; y <= 3; ++y) {
            if (y == 0 || abs(base.y + y) > 72) continue;
            consider_motion(search, base + int2(0, y), noMatch, best, alternate);
        }
    } else {
        refine_motion(search, 1, best, alternate);
    }

    bool trusted = any(best.shift != 0) && best.error < acceptableError &&
                   best.error < initial * 0.60 && alternate.error - best.error > ambiguityMargin;
    // Test for repeats relative to the integer winner, including off-grid winners.
    [loop] for (int direction = 0; direction < 4 && trusted; ++direction) {
        int step = direction < 2 ? -6 : 6;
        int2 shift = best.shift + ((direction & 1) == 0 ? int2(step, 0) : int2(0, step));
        if (any(shift < search.minShift) || any(shift > search.maxShift)) continue;
        float limit = best.error + ambiguityMargin;
        trusted = motion_error(search, shift, limit) > limit;
    }
    if (trusted) {
        // Confirm on independent pixels before trusting a sparse match at an occlusion.
        float2 offset = best.shift * search.texel;
        [unroll] for (int probe = 0; probe < 4; ++probe) {
            float2 uv = search.center + checkProbes[probe] * search.spacing;
            float3 before = firstFrame.SampleLevel(linearClamp, uv, 0).rgb;
            float3 after = secondFrame.SampleLevel(linearClamp, uv + offset, 0).rgb;
            trusted = trusted && color_error(after - before) < 0.14;
        }
    }
    // Composited text can move by a fractional pixel even when the desktop
    // plane itself is integer aligned. Confirm axial motion over a denser patch
    // using the nearest two translated samples as a subpixel model.
    [branch] if (!trusted) {
        float bestAxis = 0.085, secondAxis = 1;
        float2 direction = 0;
        [loop] for (int axis = 0; axis < 2; ++axis) {
            float2 unit = axis == 0 ? float2(1,0) : float2(0,1);
            [loop] for (int shift = -10; shift < 10; ++shift) {
                float2 d = unit * (shift + 0.5);
                if (any(d < search.minShift) || any(d > search.maxShift)) continue;
                float total = 0;
                [loop] for (int n = 0; n < 16; ++n) {
                    float2 local = float2(n & 3, n >> 2) - 1.5 + float2((n >> 2) & 1, n & 1) * 0.33;
                    float2 samplePos = floor(center + local * spacing * 3.5) + 0.5;
                    float3 a = firstFrame.SampleLevel(linearClamp, (samplePos - d) * search.texel, 0).rgb;
                    float3 b = secondFrame.SampleLevel(linearClamp, samplePos * search.texel, 0).rgb;
                    total += color_error(a - b);
                    if (total > (bestAxis + 0.015) * 16) break;
                }
                float score = total / 16;
                if (score < bestAxis) {
                    secondAxis = bestAxis;
                    bestAxis = score;
                    direction = d;
                } else secondAxis = min(secondAxis, score);
            }
        }
        if (secondAxis > bestAxis + 0.006 && bestAxis < initial * 0.65 / probeCount)
            return float4(direction, 1, 1);
    }
    return float4(best.shift, trusted ? 1 : 0, 0);
}

// Consensus is tested in motion space, never by averaging the colors of
// two different glyph positions. Out-of-range D3D11 loads return zero trust.
bool same_translation(int2 cell, float2 delta) {
    float3 neighbor = motionField.Load(int3(cell, 0)).xyz;
    return neighbor.z > 0 && all(neighbor.xy == delta);
}

float4 interpolate_frame(float4 pixel : SV_Position) : SV_Target {
    int2 dst = int2(pixel.xy);
    float3 current = secondFrame.Load(int3(dst, 0)).rgb;
    int2 cell = int2(pixel.xy / motionBlockSize);
    float3 motion = motionField.Load(int3(cell, 0)).xyz;
    float2 delta = motion.xy;
    [branch] if (motion.z <= 0 || all(delta == 0)) return float4(current, 1);

    // Require a second block to confirm this translation before moving strokes.
    int support = int(same_translation(cell + int2(-1, 0), delta))
                + int(same_translation(cell + int2( 1, 0), delta))
                + int(same_translation(cell + int2(0, -1), delta))
                + int(same_translation(cell + int2(0,  1), delta));
    [branch] if (support < 1)
        return float4(current, 1);

    // Only resample when a fractional translation was measured. Verify the
    // reprojected endpoint against the latest image to catch new occluders.
    if (any(frac(delta) != 0)) {
        float2 pos = pixel.xy - phase * delta;
        if (any(pos < 0.5) || any(pos > sourceSize - 0.5)) return float4(current,1);
        float2 endpoint = floor(pos + delta) + 0.5;
        if (any(endpoint < 0.5) || any(endpoint > sourceSize - 0.5)) return float4(current, 1);
        float3 predicted = firstFrame.SampleLevel(linearClamp, (endpoint - delta) / sourceSize, 0).rgb;
        float3 observed = secondFrame.Load(int3(int2(endpoint), 0)).rgb;
        if (color_error(predicted - observed) > 0.18) return float4(current, 1);
        return float4(firstFrame.SampleLevel(linearClamp, pos / sourceSize, 0).rgb, 1);
    }
    // Round once so both endpoints identify the same source texel.
    int2 start = dst - int2(round(delta * phase));
    int2 end = start + int2(delta);
    if (any(min(start, end) < 0) || any(max(start, end) >= int2(sourceSize)))
        return float4(current, 1);
    float3 before = firstFrame.Load(int3(start, 0)).rgb;
    float3 after = secondFrame.Load(int3(end, 0)).rgb;
    float3 mismatch = abs(before - after);
    // An uncovered edge or changed text belongs to the most recent frame.
    // Never fade the unwarped endpoint into a translated high-contrast edge.
    if (max(mismatch.r, max(mismatch.g, mismatch.b)) > 0.075)
        return float4(current, 1);
    return float4(after, 1);
}

#define A_GPU 1
#define A_HLSL 1
#define FSR_EASU_F 1
#define FSR_RCAS_F 1
#include "fsr1/ffx_a.h"
#include "fsr1/ffx_fsr1.h"

float4 FsrEasuRF(float2 uv) { return firstFrame.GatherRed(linearClamp, uv); }
float4 FsrEasuGF(float2 uv) { return firstFrame.GatherGreen(linearClamp, uv); }
float4 FsrEasuBF(float2 uv) { return firstFrame.GatherBlue(linearClamp, uv); }

float4 spatial_upscale(float4 pixel : SV_Position) : SV_Target {
    uint4 con0, con1, con2, con3;
    FsrEasuCon(con0, con1, con2, con3, sourceSize.x, sourceSize.y, sourceSize.x, sourceSize.y, outputSize.x, outputSize.y);
    float3 rgb;
    FsrEasuF(rgb, uint2(pixel.xy), con0, con1, con2, con3);
    return float4(rgb, 1);
}

float4 FsrRcasLoadF(int2 p) {
    return firstFrame.Load(int3(clamp(p, 0, int2(outputSize) - 1), 0));
}
void FsrRcasInputF(inout float r, inout float g, inout float b) {}

float4 spatial_sharpen(float4 pixel : SV_Position) : SV_Target {
    uint4 con;
    FsrRcasCon(con, 1.0);
    float3 rgb;
    FsrRcasF(rgb.r, rgb.g, rgb.b, uint2(pixel.xy), con);
    return float4(rgb, 1);
}
