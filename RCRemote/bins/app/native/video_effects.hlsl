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
