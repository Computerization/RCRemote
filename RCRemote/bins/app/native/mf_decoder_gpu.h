#pragma once

#include <cstddef>
#include <cstdint>

// Pass a borrowed ID3D11Device, or null to create a hardware device. The
// decoder retains its own device reference. Null means use the CPU decoder.
extern "C" void* rcr_mf_decoder_new_gpu(uint32_t width, uint32_t height, void* d3d11_device);

// Calls on a decoder must be serialized. Submit one Annex B access unit or
// poll with null/zero input. PTS is in 100 ns units. Returns 0 for no output,
// 1 for a completed texture and its PTS, or a negative HRESULT. On failure,
// recreate the CPU decoder at an IDR. Use the existing has_readback to check
// for queued GPU work and the existing flush/free functions for this context.
//
// On success the caller owns one ID3D11Texture2D reference. The texture is a
// unique, single-sample BGRA render target, with GPU writes complete before
// publication. Use GetDevice for WGL interop, register read-only, lock/unlock
// around GL access, unregister before Release. No keyed mutex is used.
extern "C" int rcr_mf_decoder_push_gpu(void* ctx, const uint8_t* annex_b, size_t bytes,
                                       int64_t input_pts, void** texture, int64_t* output_pts);
