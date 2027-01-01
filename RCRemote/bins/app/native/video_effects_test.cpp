#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <wrl/client.h>

#include <algorithm>
#include <climits>
#include <cmath>
#include <vector>

namespace {
using Microsoft::WRL::ComPtr;

void check(HRESULT result) {
    if (FAILED(result)) throw result;
}

#include "video_effects.h"

constexpr UINT test_size = 64;

ComPtr<ID3D11Texture2D> texture(ID3D11Device* device, UINT size, UINT bind,
                               const UINT* pixels = nullptr, bool readback = false) {
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = desc.Height = size;
    desc.ArraySize = desc.MipLevels = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.BindFlags = bind;
    desc.Usage = readback ? D3D11_USAGE_STAGING : D3D11_USAGE_DEFAULT;
    desc.CPUAccessFlags = readback ? D3D11_CPU_ACCESS_READ : 0;
    const D3D11_SUBRESOURCE_DATA initial{pixels, size * sizeof(UINT), 0};
    ComPtr<ID3D11Texture2D> result;
    check(device->CreateTexture2D(&desc, pixels ? &initial : nullptr, &result));
    return result;
}

std::vector<UINT> render(VideoEffects& effects, ID3D11Device* device, ID3D11DeviceContext* context,
                         const std::vector<UINT>* previous, const std::vector<UINT>& frame,
                         UINT output_size, float phase = 0.5f) {
    auto before = previous ? texture(device, test_size, D3D11_BIND_SHADER_RESOURCE, previous->data()) : nullptr;
    auto current = texture(device, test_size, D3D11_BIND_SHADER_RESOURCE, frame.data());
    auto output = texture(device, output_size, D3D11_BIND_RENDER_TARGET);
    ComPtr<ID3D11RenderTargetView> target;
    check(device->CreateRenderTargetView(output.Get(), nullptr, &target));
    effects.draw(device, context, target.Get(), before.Get(), current.Get(), test_size, test_size,
                 output_size, output_size, output_size != test_size, phase);

    auto staging = texture(device, output_size, 0, nullptr, true);
    context->CopyResource(staging.Get(), output.Get());
    std::vector<UINT> pixels(output_size * output_size);
    D3D11_MAPPED_SUBRESOURCE data{};
    check(context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &data));
    for (UINT y = 0; y < output_size; ++y) {
        const auto* row = reinterpret_cast<UINT*>(static_cast<BYTE*>(data.pData) + y * data.RowPitch);
        std::copy_n(row, output_size, pixels.begin() + y * output_size);
    }
    context->Unmap(staging.Get(), 0);
    return pixels;
}

int repeating_pattern(int x, int y) {
    return static_cast<int>(118 + 42 * std::sin(x / 3.2 + y / 8.0) + 36 * std::cos(x / 4.2 - y / 6.0));
}

std::vector<UINT> pattern_frame(int shift) {
    std::vector<UINT> pixels(test_size * test_size);
    for (int y = 0; y < static_cast<int>(test_size); ++y) {
        for (int x = 0; x < static_cast<int>(test_size); ++x) {
            pixels[y * test_size + x] = 0xff000000 | repeating_pattern(x - shift, y) * 0x010101;
        }
    }
    return pixels;
}
}  // namespace

// This object is linked only by the Rust regression test. WARP makes the
// shader readback checks available without a physical output.
extern "C" int rcr_video_effects_readback(float* midpoint_mae, float* latest_mae,
                                          int* flat_error, int* cut_errors) noexcept try {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    check(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_WARP, nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            nullptr, 0, D3D11_SDK_VERSION, &device, nullptr, &context));
    VideoEffects effects;
    effects.initialize(device.Get());

    const auto earlier = pattern_frame(0);
    const auto latest = pattern_frame(6);
    const auto midpoint = render(effects, device.Get(), context.Get(), &earlier, latest, test_size);
    *midpoint_mae = *latest_mae = 0;
    for (int y = 16; y < 48; ++y) {
        for (int x = 16; x < 48; ++x) {
            const auto index = y * test_size + x;
            const auto expected = repeating_pattern(x - 3, y);
            *midpoint_mae += std::abs(int(midpoint[index] & 255) - expected) / 1024.0f;
            *latest_mae += std::abs(int(latest[index] & 255) - expected) / 1024.0f;
        }
    }

    // A six-pixel translation should produce distinct two- and four-pixel
    // displacements; counting calls to Present alone cannot verify this.
    for (const int shift : {2, 4}) {
        auto phase = render(effects, device.Get(), context.Get(), &earlier, latest, test_size, shift / 6.0f);
        int error = 0, repeat = 0;
        for (int y = 16; y < 48; ++y) {
            for (int x = 16; x < 48; ++x) {
                const auto index = y * test_size + x;
                const auto expected = repeating_pattern(x - shift, y);
                error += std::abs(int(phase[index] & 255) - expected);
                repeat += std::abs(int(midpoint[index] & 255) - expected);
            }
        }
        if (error >= repeat) return E_FAIL;
    }

    const UINT flat_color = 0xff605040;
    std::vector<UINT> flat(test_size * test_size, flat_color);
    const auto scaled = render(effects, device.Get(), context.Get(), nullptr, flat, 2 * test_size);
    *flat_error = 0;
    for (const auto pixel : scaled) {
        for (int channel = 0; channel < 24; channel += 8) {
            const int wanted = (flat_color >> channel) & 255;
            const int actual = (pixel >> channel) & 255;
            *flat_error = (std::max)(*flat_error, std::abs(actual - wanted));
        }
    }

    const UINT cut_color = 0xfff000f0;
    const std::vector<UINT> cut(test_size * test_size, cut_color);
    const auto cut_output = render(effects, device.Get(), context.Get(), &flat, cut, test_size);
    *cut_errors = static_cast<int>(std::count_if(cut_output.begin(), cut_output.end(),
                                                [cut_color](UINT pixel) { return pixel != cut_color; }));
    return 0;
} catch (HRESULT error) {
    return error;
} catch (...) {
    return E_FAIL;
}
