#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <wrl/client.h>

#include <algorithm>
#include <array>
#include <climits>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <type_traits>
#include <vector>

namespace {
using Microsoft::WRL::ComPtr;

void check(HRESULT result) {
    if (FAILED(result)) throw result;
}

#include "video_effects.h"

constexpr UINT width = 160, height = 112;
using Pixel = std::uint32_t;
using Frame = std::vector<Pixel>;

template <typename Effects>
constexpr bool has_phase = std::is_invocable_v<decltype(&Effects::draw), Effects&,
    ID3D11Device*, ID3D11DeviceContext*, ID3D11RenderTargetView*, ID3D11Texture2D*,
    ID3D11Texture2D*, UINT, UINT, UINT, UINT, bool, float, bool>;

class Offscreen {
public:
    Offscreen() {
        check(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_WARP, nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                nullptr, 0, D3D11_SDK_VERSION, &device_, nullptr, &context_));
        effects_.initialize(device_.Get());
        output_ = texture(D3D11_BIND_RENDER_TARGET);
        check(device_->CreateRenderTargetView(output_.Get(), nullptr, &target_));
        staging_ = texture(0);
    }

    void inputs(const Frame& first, const Frame& second) {
        previous_ = texture(D3D11_BIND_SHADER_RESOURCE, first.data());
        current_ = texture(D3D11_BIND_SHADER_RESOURCE, second.data());
    }

    Frame render(float phase, bool reuse_motion = false) {
        draw(effects_, phase, reuse_motion);
        Frame result(width * height);
        context_->CopyResource(staging_.Get(), output_.Get());
        D3D11_MAPPED_SUBRESOURCE mapped{};
        check(context_->Map(staging_.Get(), 0, D3D11_MAP_READ, 0, &mapped));
        for (UINT y = 0; y < height; ++y) {
            const auto* row = static_cast<const unsigned char*>(mapped.pData) + y * mapped.RowPitch;
            std::memcpy(result.data() + y * width, row, width * sizeof(Pixel));
        }
        context_->Unmap(staging_.Get(), 0);
        return result;
    }

private:
    template <typename Effects>
    void draw(Effects& effects, float phase, bool reuse_motion) {
        if constexpr (has_phase<Effects>) {
            effects.draw(device_.Get(), context_.Get(), target_.Get(), previous_.Get(), current_.Get(),
                         width, height, width, height, false, phase, reuse_motion);
        } else {
            effects.draw(device_.Get(), context_.Get(), target_.Get(), previous_.Get(), current_.Get(),
                         width, height, width, height, false);
        }
    }

    ComPtr<ID3D11Texture2D> texture(UINT bind, const Pixel* pixels = nullptr) {
        D3D11_TEXTURE2D_DESC desc{};
        desc.Width = width;
        desc.Height = height;
        desc.MipLevels = desc.ArraySize = 1;
        desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.SampleDesc.Count = 1;
        desc.BindFlags = bind;
        desc.Usage = bind ? D3D11_USAGE_DEFAULT : D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = bind ? 0 : D3D11_CPU_ACCESS_READ;
        const D3D11_SUBRESOURCE_DATA initial{pixels, width * sizeof(Pixel), 0};
        ComPtr<ID3D11Texture2D> result;
        check(device_->CreateTexture2D(&desc, pixels ? &initial : nullptr, &result));
        return result;
    }

    ComPtr<ID3D11Device> device_;
    ComPtr<ID3D11DeviceContext> context_;
    VideoEffects effects_;
    ComPtr<ID3D11Texture2D> previous_, current_, output_, staging_;
    ComPtr<ID3D11RenderTargetView> target_;
};

Pixel rgb(int r, int g, int b) {
    return 0xff000000u | (Pixel(r) << 16) | (Pixel(g) << 8) | Pixel(b);
}

int channel(Pixel pixel, int shift) {
    return int((pixel >> shift) & 255);
}

Pixel gray(double value) {
    const int rounded = int(std::lround(value));
    return rgb(rounded, rounded, rounded);
}

Pixel static_color(int x, int y) {
    return rgb((x * 23 + y * 61) % 256, (x * 73 + y * 19) % 256, (x * 41 + y * 31) % 256);
}

template <typename Sample>
Frame rasterize(Sample sample) {
    Frame frame(width * height);
    for (UINT y = 0; y < height; ++y) {
        for (UINT x = 0; x < width; ++x) {
            frame[y * width + x] = sample(int(x), int(y));
        }
    }
    return frame;
}

// A continuous texture gives the motion search support between the thin-glyph
// and ambiguity tests. Render its position independently at each phase.
Frame smooth_texture(double dx, double dy) {
    return rasterize([=](int x, int y) {
        const double u = x - dx, v = y - dy;
        return gray(118 + 42 * std::sin(u / 3.2 + v / 8) + 36 * std::cos(u / 4.2 - v / 6));
    });
}

// Rasterize small 5x7 glyphs with fractional coverage of each pixel. The oracle
// samples the translated geometry, including at pixels that are ink in neither endpoint.
Frame glyphs(double dx) {
    constexpr int paper = 243, ink = 12;
    constexpr int font[][7] = {
        {30, 17, 17, 30, 20, 18, 17}, // R
        {31, 16, 16, 30, 16, 16, 31}, // E
        {17, 27, 21, 21, 17, 17, 17}, // M
        {31, 4, 4, 4, 4, 4, 4},      // T
        {14, 17, 17, 17, 17, 17, 14}, // O
        {14, 17, 16, 16, 16, 17, 14}, // C
        {30, 17, 17, 17, 17, 17, 30}, // D
        {31, 16, 16, 30, 16, 16, 16}, // F
    };
    std::vector<double> coverage(width * height);
    for (int line = 0; line < 7; ++line) {
        for (int column = 0; column < 14; ++column) {
            const auto& glyph = font[(column * 5 + line * 7 + column * line) % std::size(font)];
            const double origin = 7.125 + 10 * column + dx + (line % 3);
            for (int row = 0; row < 7; ++row) {
                const int y = 9 + 14 * line + row;
                for (int bit = 0; bit < 5; ++bit) {
                    if ((glyph[row] & (16 >> bit)) == 0) continue;
                    const double left = origin + bit;
                    const int x = int(std::floor(left));
                    const double fraction = left - x;
                    coverage[y * width + x] += 1 - fraction;
                    coverage[y * width + x + 1] += fraction;
                }
            }
        }
    }
    return rasterize([&](int x, int y) { return gray(paper - (paper - ink) * coverage[y * width + x]); });
}

Frame lcd_glyph(int dx) {
    auto frame = smooth_texture(dx, 0);
    for (UINT y = 80; y < height; ++y) {
        for (UINT x = 0; x < width; ++x) {
            frame[y * width + x] = static_color(x, y);
        }
    }
    // An RGB-fringed one-pixel stem on a moving label. The textured surround
    // gives the corresponding motion block and its neighbors enough signal.
    for (int y = 36; y < 43; ++y) {
        for (int x = 33; x < 50; ++x) {
            Pixel color = rgb(243, 243, 243);
            if (x == 37) color = rgb(243, 210, 48);
            if (x == 38 || (y == 36 && x >= 40 && x <= 41)) color = rgb(24, 12, 32);
            if (x == 39) color = rgb(48, 210, 243);
            frame[y * width + x + dx] = color;
        }
    }
    return frame;
}

Pixel foreground(int detail) {
    return rgb(226 - detail, 187 - detail, 28);
}

Frame occlusion(int left) {
    return rasterize([=](int x, int y) {
        if (x >= left && x < left + 48 && y >= 24 && y < 88) {
            const int detail = ((x - left) / 3 + y / 7) % 2 * 32;
            return foreground(detail);
        }
        const int detail = (x / 5 * 17 + y / 7 * 23) % 72;
        return rgb(18 + detail, 42 + detail, 164 + detail);
    });
}

Frame periodic(int dx) {
    return rasterize([=](int x, int y) {
        // The exact 12-pixel period makes a six-pixel move in either direction
        // produce identical endpoint frames. There is no unique half-phase image.
        const int stripe = (x + 12 - dx) % 12 < 6 ? 20 : 236;
        return rgb(stripe, stripe, y % 5 < 2 ? 231 - stripe / 2 : stripe);
    });
}

Frame crossfade(const Frame& first, const Frame& second, double phase) {
    return rasterize([&](int x, int y) {
        const auto a = first[y * width + x], b = second[y * width + x];
        const auto blend = [&](int shift) {
            return int(std::lround(channel(a, shift) * (1 - phase) + channel(b, shift) * phase));
        };
        return rgb(blend(16), blend(8), blend(0));
    });
}

struct Rect {
    int left, top, right, bottom;
};
constexpr Rect interior{24, 20, 136, 92};
constexpr Rect entire_frame{0, 0, width, height};

struct Error {
    double pixels;
    double edges;
    int max_channel;
    int changed_pixels;
};

Error compare(const Frame& actual, const Frame& expected, Rect roi) {
    double pixel_error = 0, edge_error = 0;
    int max_channel = 0, changed_pixels = 0;
    for (int y = roi.top; y < roi.bottom; ++y) {
        for (int x = roi.left; x < roi.right; ++x) {
            const auto index = y * width + x;
            changed_pixels += actual[index] != expected[index];
            for (int shift : {0, 8, 16}) {
                const int delta = channel(actual[index], shift) - channel(expected[index], shift);
                pixel_error += std::abs(delta);
                max_channel = std::max(max_channel, std::abs(delta));
                if (x + 1 < roi.right) {
                    edge_error += std::abs(channel(actual[index + 1], shift) -
                                          channel(expected[index + 1], shift) - delta);
                }
                if (y + 1 < roi.bottom) {
                    edge_error += std::abs(channel(actual[index + width], shift) -
                                          channel(expected[index + width], shift) - delta);
                }
            }
        }
    }
    const int w = roi.right - roi.left, h = roi.bottom - roi.top;
    return {pixel_error / (3 * w * h), edge_error / (3 * ((w - 1) * h + w * (h - 1))),
            max_channel, changed_pixels};
}

int failures = 0;

const char* record(bool ok) {
    failures += !ok;
    return ok ? "PASS" : "FAIL";
}

void exact(const char* name, const Frame& actual, const Frame& expected, Rect roi) {
    const auto error = compare(actual, expected, roi);
    std::printf("%-27s %s  changed=%d  max_RGB_delta=%d\n", name, record(error.changed_pixels == 0),
                error.changed_pixels, error.max_channel);
}

void motion_quality(const char* name, float phase, const Frame& actual, const Frame& expected,
                    const Frame& first, const Frame& second) {
    const auto rendered = compare(actual, expected, interior);
    const auto latest = compare(second, expected, interior);
    const auto blend = compare(crossfade(first, second, phase), expected, interior);
    // A 10% margin on both measures rejects frame repetition and soft double edges.
    const double pixel_target = 0.9 * std::min(latest.pixels, blend.pixels);
    const double edge_target = 0.9 * std::min(latest.edges, blend.edges);
    const bool ok = pixel_target > 0 && edge_target > 0 &&
                    rendered.pixels <= pixel_target && rendered.edges <= edge_target;
    std::printf("%-27s %s  phase=%.2f  RGB_MAE=%.2f/%.2f/%.2f  edge_MAE=%.2f/%.2f/%.2f  changed_vs_current=%d\n",
                name, record(ok), phase, rendered.pixels, latest.pixels, blend.pixels,
                rendered.edges, latest.edges, blend.edges, compare(actual, second, interior).changed_pixels);
}

void test_motion(Offscreen& offscreen) {
    const auto initial = smooth_texture(0, 0), latest = smooth_texture(6, 0);
    offscreen.inputs(initial, latest);
    motion_quality("translation control", 0.5f, offscreen.render(0.5f), smooth_texture(3, 0), initial, latest);
    if constexpr (has_phase<VideoEffects>) {
        const auto early = offscreen.render(0.25f, true);
        motion_quality("translation cached", 0.25f, early, smooth_texture(1.5, 0), initial, latest);
        exact("cache vs fresh estimate", early, offscreen.render(0.25f), entire_frame);
    } else {
        std::puts("translation cached          SKIP  midpoint-only revision");
    }

    const auto before_scroll = smooth_texture(0, 0), after_scroll = smooth_texture(0, 30);
    offscreen.inputs(before_scroll, after_scroll);
    motion_quality("30-pixel vertical scroll", 0.5f, offscreen.render(0.5f), smooth_texture(0, 15),
                   before_scroll, after_scroll);

    const auto first = glyphs(0), second = glyphs(5.5);
    offscreen.inputs(first, second);
    motion_quality("high-contrast glyphs", 0.5f, offscreen.render(0.5f), glyphs(2.75), first, second);
    if constexpr (has_phase<VideoEffects>) {
        for (const float phase : {0.25f, 0.75f}) {
            motion_quality("high-contrast glyphs", phase, offscreen.render(phase, true),
                           glyphs(phase * 5.5), first, second);
        }
    } else {
        std::puts("glyph quarter phases        SKIP  midpoint-only revision");
    }
}

void test_lcd_glyph(Offscreen& offscreen) {
    const auto first = lcd_glyph(0), second = lcd_glyph(6);
    offscreen.inputs(first, second);
    constexpr Rect label{37, 36, 46, 43};
    constexpr Rect still_band{0, 96, width, height};
    int still_changes = 0;
    for (const int shift : {3, 2, 4}) {
        if constexpr (!has_phase<VideoEffects>) {
            if (shift != 3) continue;
        }
        const float phase = shift / 6.0f;
        const auto truth = lcd_glyph(shift);
        const auto frame = offscreen.render(phase, shift != 3);
        const auto actual = compare(frame, truth, label);
        const auto latest = compare(second, truth, label);
        const auto blend = compare(crossfade(first, second, phase), truth, label);
        still_changes += compare(frame, truth, still_band).changed_pixels;
        const bool ok = actual.changed_pixels == 0 && latest.changed_pixels > 0 && blend.changed_pixels > 0;
        std::printf("%-27s %s  phase=%.2f  changed=%d/%d/%d  max_RGB_delta=%d\n",
                    "LCD glyph and ghost edges", record(ok), phase, actual.changed_pixels,
                    latest.changed_pixels, blend.changed_pixels, actual.max_channel);
    }
    std::printf("%-27s %s  changed_across_phases=%d\n", "static band beside motion",
                record(still_changes == 0), still_changes);
}

void test_fallback(Offscreen& offscreen) {
    const auto still = rasterize(static_color);
    offscreen.inputs(still, still);
    exact("static RGB texture", offscreen.render(0.5f), still, entire_frame);

    const auto before = occlusion(48), latest = occlusion(60);
    const auto expected = occlusion(54);
    offscreen.inputs(before, latest);
    const auto frame = offscreen.render(0.5f);
    // Here only one endpoint has the correct visible layer. The middle
    // geometry and the current-frame fallback agree on visibility in both strips.
    exact("disoccluded background", frame, expected, {48, 32, 54, 80});
    // Both stripes of the moving foreground are valid colors. Reject blended
    // colors or background without demanding that the foreground freeze in place.
    int off_palette = 0;
    for (int y = 32; y < 80; ++y) {
        for (int x = 96; x < 102; ++x) {
            const auto color = frame[y * width + x];
            off_palette += color != foreground(0) && color != foreground(32);
        }
    }
    std::printf("%-27s %s  off_palette=%d  RGB_MAE_to_geometry=%.2f\n", "newly covered foreground",
                record(off_palette == 0), off_palette, compare(frame, expected, {96, 32, 102, 80}).pixels);

    const auto earlier = periodic(0), repeated = periodic(6);
    offscreen.inputs(earlier, repeated);
    const auto ambiguity = compare(offscreen.render(0.5f), repeated, interior);
    const bool ambiguous_fixture = repeated == periodic(-6) && periodic(3) != periodic(-3);
    std::printf("%-27s %s  changed=%d  max_RGB_delta=%d\n", "ambiguous repeated texture",
                record(ambiguous_fixture && ambiguity.changed_pixels == 0),
                ambiguity.changed_pixels, ambiguity.max_channel);
}
}  // namespace

int main() try {
    std::puts("Windows D3D11 WARP, BGRA8, FSR off");
    std::puts("Three-value columns: rendered / current frame / unwarped crossfade (8-bit RGB)");
    Offscreen offscreen;
    test_motion(offscreen);
    test_lcd_glyph(offscreen);
    test_fallback(offscreen);
    std::printf("%d quality check(s) failed\n", failures);
    return failures == 0 ? 0 : 1;
} catch (HRESULT error) {
    std::fprintf(stderr, "D3D11 setup or readback failed (HRESULT 0x%08lx)\n", static_cast<unsigned long>(error));
    return 2;
} catch (...) {
    std::fputs("Unexpected test execution failure\n", stderr);
    return 2;
}
