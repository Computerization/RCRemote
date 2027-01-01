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

static const int probeCount = 9;
static const float2 probes[probeCount] = {
    float2(0, 0), float2(-5, -5), float2(-5, 5), float2(5, -5), float2(5, 5),
    float2(-5, 0), float2(5, 0), float2(0, -5), float2(0, 5)
};

float luma(float3 rgb) {
    return dot(rgb, float3(0.2126, 0.7152, 0.0722));
}

float2 probe_offset(int probe) {
    return probes[probe] * min(motionBlockSize / 16, 2);
}

float motion_error(float2 center, float2 motion, float reference[probeCount]) {
    float error = 0;
    [unroll] for (int probe = 0; probe < probeCount; ++probe) {
        float2 uv = (center + probe_offset(probe) + motion) / sourceSize;
        error += abs(luma(secondFrame.SampleLevel(linearClamp, uv, 0).rgb) - reference[probe]);
    }
    return error / probeCount;
}

float4 estimate_motion(float4 pixel : SV_Position) : SV_Target {
    float2 center = min(pixel.xy * motionBlockSize, sourceSize - 0.5);
    float reference[probeCount];
    [unroll] for (int probe = 0; probe < probeCount; ++probe) {
        float2 uv = (center + probe_offset(probe)) / sourceSize;
        reference[probe] = luma(firstFrame.SampleLevel(linearClamp, uv, 0).rgb);
    }

    float2 best = 0;
    float initial = motion_error(center, best, reference);
    if (initial < 0.012) return float4(0, 0, 1, 0);

    // Include six-pixel moves in the first search so a periodic texture cannot
    // steer the refinement toward a farther repeat before testing that move.
    float bestScore = initial;
    float runnerUp = 1;
    [loop] for (int y = -2; y <= 2; ++y) {
        [loop] for (int x = -2; x <= 2; ++x) {
            if (x == 0 && y == 0) continue;
            float2 candidate = float2(x, y) * 6;
            float score = motion_error(center, candidate, reference) + length(candidate) * 0.002;
            if (score < bestScore) {
                runnerUp = bestScore;
                bestScore = score;
                best = candidate;
            } else {
                runnerUp = min(runnerUp, score);
            }
        }
    }

    // A wheel scroll can move several text rows between low-rate frames.
    // Probe longer vertical displacements only when nearby matches are weak.
    if (bestScore > 0.04) {
        [loop] for (int i = -12; i <= 12; ++i) {
            if (abs(i) <= 2) continue;
            float2 candidate = float2(0, i * 6);
            if (center.y + candidate.y < 0 || center.y + candidate.y >= sourceSize.y) continue;
            float score = motion_error(center, candidate, reference) + 0.018 + abs(i) * 0.002;
            if (score < bestScore) {
                runnerUp = bestScore;
                bestScore = score;
                best = candidate;
            } else {
                runnerUp = min(runnerUp, score);
            }
        }
    }

    [unroll] for (int step = 3; step >= 1; step /= 2) {
        float2 base = best;
        [unroll] for (int y = -1; y <= 1; ++y) {
            [unroll] for (int x = -1; x <= 1; ++x) {
                float2 candidate = base + float2(x, y) * step;
                float penalty = min(length(candidate) * 0.002, 0.018 + length(candidate) / 3000);
                float score = motion_error(center, candidate, reference) + penalty;
                if (score < bestScore) {
                    bestScore = score;
                    best = candidate;
                }
            }
        }
    }
    float trusted = (bestScore < 0.065 && bestScore < initial * 0.68 && runnerUp - bestScore > 0.008) ? 1 : 0;
    return float4(best, trusted, 0);
}

float4 interpolate_frame(float4 pixel : SV_Position) : SV_Target {
    float2 uv = pixel.xy / sourceSize;
    float3 current = secondFrame.SampleLevel(linearClamp, uv, 0).rgb;
    float3 motion = motionField.Load(int3(int2(pixel.xy / motionBlockSize), 0)).xyz;
    if (motion.z == 0 || all(motion.xy == 0)) return float4(current, 1);
    float2 offset = motion.xy / sourceSize;
    float3 before = firstFrame.SampleLevel(linearClamp, uv - offset * phase, 0).rgb;
    float3 after = secondFrame.SampleLevel(linearClamp, uv + offset * (1 - phase), 0).rgb;
    float3 difference = abs(before - after);
    // Favor the current picture at occlusions, discontinuities and scene cuts.
    float weight = motion.z * (1 - smoothstep(0.05, 0.17, max(difference.r, max(difference.g, difference.b))));
    return float4(lerp(current, lerp(before, after, phase), weight), 1);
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
