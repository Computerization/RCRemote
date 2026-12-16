#pragma once

#include <cstddef>
#include <cstdint>

// Pass a borrowed ID3D11Device, or null to create a hardware device. The
// decoder retains its own device reference. A null result means use CPU decode.
extern "C" void* rcr_mf_decoder_new_gpu(uint32_t width, uint32_t height, void* d3d11_device);

// HEVC with NV12 D3D11 decoder output, converted to the same BGRA texture as
// H.264. Tries hardware MFTs, then the Windows HEVC extension on a device
// with a matching DXVA profile. Input is Annex B with in-band VPS/SPS/PPS at
// random access. A null device selects the default hardware device. A null
// result or a negative GPU push result asks the caller to renegotiate.
extern "C" void* rcr_mf_decoder_new_hevc_gpu(uint32_t width, uint32_t height, void* device);

// Returns 1 if a supported transform negotiates 1080p NV12 on the default
// device, otherwise 0. The requested device and size must still be opened.
extern "C" int rcr_mf_hevc_decode_available();

// AV1 Main 8-bit with the same D3D11 output ABI. Input uses sized low-overhead
// OBUs, with the sequence header carried in-band at each random-access frame.
extern "C" void* rcr_mf_decoder_new_av1_gpu(uint32_t width, uint32_t height, void* device);
// Hardware-only staging output for drivers whose video processor stalls.
extern "C" void* rcr_mf_decoder_new_hevc_readback(uint32_t width, uint32_t height);
extern "C" void* rcr_mf_decoder_new_av1_readback(uint32_t width, uint32_t height);

// Decode a known AV1 keyframe. Return 1 for GPU texture, 2 for staging output.
struct RcrMfDecoderProbe {
    uint32_t stage; // 0: initialization, 1: test frame
    uint32_t nativeError;
    uint32_t gpuVendor;
    uint32_t gpuDevice;
};
extern "C" int rcr_mf_av1_decode_available(RcrMfDecoderProbe* diagnostic, bool forceReadback);

// Calls on a decoder must be serialized. Submit one access unit or poll with
// null/zero input. PTS is in 100 ns units. Returns 0 for no output, 1 for a
// completed texture and its PTS, or a negative HRESULT. On failure, recreate
// the CPU decoder at an IDR for H.264, or renegotiate for HEVC or AV1.
// Use the existing has_readback to check for queued GPU work and the existing
// flush/free functions for this context.
//
// On success the caller owns one ID3D11Texture2D reference. The texture is a
// unique, single-sample BGRA render target on the decoder's device. The decoder
// uses a GPU NV12-to-BGRA conversion and publishes only after its writes finish.
// Consumers may keep the texture after decoder flush/free. Use GetDevice for
// WGL interop, register read-only, lock/unlock around GL access, and unregister
// before Release. The texture has no keyed mutex.
extern "C" int rcr_mf_decoder_push_gpu(void* ctx, const uint8_t* data, size_t bytes,
                                       int64_t input_pts, void** texture, int64_t* output_pts);
