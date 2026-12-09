#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mftransform.h>
#include <wmcodecdsp.h>
#include <codecapi.h>
#include <wrl/client.h>

#include <algorithm>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <limits>
#include <memory>

#if defined(_M_X64) || defined(__x86_64__)
#include <immintrin.h>
#endif

namespace {

using Microsoft::WRL::ComPtr;
using Clock = std::chrono::steady_clock;
constexpr LONGLONG frameTick = 166667;

// An implicit MTA stays available to the decoder even on a caller without
// CoInitializeEx. Release every MF/D3D object before dropping the runtime.
struct MediaFoundation {
    CO_MTA_USAGE_COOKIE mta{};
    bool started{};

    HRESULT start() {
        HRESULT hr = CoIncrementMTAUsage(&mta);
        if (FAILED(hr)) return hr;
        hr = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        started = SUCCEEDED(hr);
        return hr;
    }

    ~MediaFoundation() {
        if (started) MFShutdown();
        if (mta) CoDecrementMTAUsage(mta);
    }
};

struct ColorMatrix {
    int yOffset, y, rv, gu, gv, bu;
};

ColorMatrix colorMatrix(IMFMediaType* type) {
    const UINT32 matrix = MFGetAttributeUINT32(type, MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601);
    const bool full = MFGetAttributeUINT32(type, MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235)
                      == MFNominalRange_0_255;
    switch (matrix) {
    case MFVideoTransferMatrix_BT709:
        return full ? ColorMatrix{0, 64, 101, -12, -30, 119} : ColorMatrix{16, 75, 115, -14, -34, 135};
    case MFVideoTransferMatrix_BT2020_10:
    case MFVideoTransferMatrix_BT2020_12:
        return full ? ColorMatrix{0, 64, 94, -11, -37, 120} : ColorMatrix{16, 75, 107, -12, -42, 137};
    default:
        return full ? ColorMatrix{0, 64, 90, -22, -46, 113} : ColorMatrix{16, 75, 102, -25, -52, 129};
    }
}

void convertPixel(BYTE* dst, const BYTE* luma, const BYTE* chroma, UINT x, const ColorMatrix& c) {
    const int y = (luma[x] - c.yOffset) * c.y + 32;
    const int u = chroma[x & ~1u] - 128;
    const int v = chroma[x | 1u] - 128;
    dst[0] = static_cast<BYTE>(std::clamp((y + c.bu * u) >> 6, 0, 255));
    dst[1] = static_cast<BYTE>(std::clamp((y + c.gu * u + c.gv * v) >> 6, 0, 255));
    dst[2] = static_cast<BYTE>(std::clamp((y + c.rv * v) >> 6, 0, 255));
    dst[3] = 255;
}

#if defined(_M_X64) || defined(__x86_64__)
void convertEight(BYTE* dst, const BYTE* luma, const BYTE* chroma, const ColorMatrix& c) {
    const auto zero = _mm_setzero_si128();
    const auto bias = _mm_set1_epi16(128);
    auto y = _mm_unpacklo_epi8(_mm_loadl_epi64(reinterpret_cast<const __m128i*>(luma)), zero);
    y = _mm_sub_epi16(y, _mm_set1_epi16(static_cast<short>(c.yOffset)));
    y = _mm_add_epi16(_mm_mullo_epi16(y, _mm_set1_epi16(static_cast<short>(c.y))), _mm_set1_epi16(32));

    const auto uv = _mm_loadl_epi64(reinterpret_cast<const __m128i*>(chroma));
    const auto uPairs = _mm_sub_epi16(_mm_and_si128(uv, _mm_set1_epi16(255)), bias);
    const auto vPairs = _mm_sub_epi16(_mm_srli_epi16(uv, 8), bias);
    const auto u = _mm_unpacklo_epi16(uPairs, uPairs);
    const auto v = _mm_unpacklo_epi16(vPairs, vPairs);
    const auto b = _mm_mullo_epi16(u, _mm_set1_epi16(static_cast<short>(c.bu)));
    const auto g = _mm_add_epi16(_mm_mullo_epi16(u, _mm_set1_epi16(static_cast<short>(c.gu))),
                                 _mm_mullo_epi16(v, _mm_set1_epi16(static_cast<short>(c.gv))));
    const auto r = _mm_mullo_epi16(v, _mm_set1_epi16(static_cast<short>(c.rv)));
    const auto blue = _mm_packus_epi16(_mm_srai_epi16(_mm_adds_epi16(y, b), 6), zero);
    const auto green = _mm_packus_epi16(_mm_srai_epi16(_mm_adds_epi16(y, g), 6), zero);
    const auto red = _mm_packus_epi16(_mm_srai_epi16(_mm_adds_epi16(y, r), 6), zero);
    const auto bg = _mm_unpacklo_epi8(blue, green);
    const auto ra = _mm_unpacklo_epi8(red, _mm_set1_epi8(-1));
    _mm_storeu_si128(reinterpret_cast<__m128i*>(dst), _mm_unpacklo_epi16(bg, ra));
    _mm_storeu_si128(reinterpret_cast<__m128i*>(dst + 16), _mm_unpackhi_epi16(bg, ra));
}

#if defined(__clang__) || defined(__GNUC__)
__attribute__((target("avx2"), noinline))
#else
__declspec(noinline)
#endif
// The caller supplies whole 16-pixel blocks starting at an even column.
void convertAvx2(BYTE* dst, const BYTE* luma, const BYTE* chroma, UINT count, const ColorMatrix& c) {
    const auto zero = _mm256_setzero_si256();
    const auto alpha = _mm256_set1_epi8(-1);
    const auto mask = _mm256_set1_epi16(255);
    const auto bias = _mm256_set1_epi16(128);
    const auto duplicate = _mm256_setr_epi8(0, 1, 0, 1, 2, 3, 2, 3, 4, 5, 4, 5, 6, 7, 6, 7,
                                            8, 9, 8, 9, 10, 11, 10, 11, 12, 13, 12, 13, 14, 15, 14, 15);
    const auto yScale = _mm256_set1_epi16(static_cast<short>(c.y));
    const auto yBias = _mm256_set1_epi16(static_cast<short>(32 - c.yOffset * c.y));
    const auto bu = _mm256_set1_epi16(static_cast<short>(c.bu));
    const auto gu = _mm256_set1_epi16(static_cast<short>(c.gu));
    const auto gv = _mm256_set1_epi16(static_cast<short>(c.gv));
    const auto rv = _mm256_set1_epi16(static_cast<short>(c.rv));
    for (UINT i = 0; i < count; i += 16, dst += 64) {
        const auto l = _mm256_cvtepu8_epi16(_mm_loadu_si128(reinterpret_cast<const __m128i*>(luma + i)));
        const auto y = _mm256_add_epi16(_mm256_mullo_epi16(l, yScale), yBias);
        const auto pairs = _mm256_broadcastsi128_si256(_mm_loadu_si128(reinterpret_cast<const __m128i*>(chroma + i)));
        const auto uv = _mm256_shuffle_epi8(pairs, duplicate);
        const auto u = _mm256_sub_epi16(_mm256_and_si256(uv, mask), bias);
        const auto v = _mm256_sub_epi16(_mm256_srli_epi16(uv, 8), bias);
        const auto b = _mm256_mullo_epi16(u, bu);
        const auto g = _mm256_add_epi16(_mm256_mullo_epi16(u, gu), _mm256_mullo_epi16(v, gv));
        const auto r = _mm256_mullo_epi16(v, rv);
        const auto blue = _mm256_packus_epi16(_mm256_srai_epi16(_mm256_adds_epi16(y, b), 6), zero);
        const auto green = _mm256_packus_epi16(_mm256_srai_epi16(_mm256_adds_epi16(y, g), 6), zero);
        const auto red = _mm256_packus_epi16(_mm256_srai_epi16(_mm256_adds_epi16(y, r), 6), zero);
        const auto bg = _mm256_unpacklo_epi8(blue, green);
        const auto ra = _mm256_unpacklo_epi8(red, alpha);
        const auto lo = _mm256_unpacklo_epi16(bg, ra);
        const auto hi = _mm256_unpackhi_epi16(bg, ra);
        // Interleaves operate within 128-bit lanes. Put the two halves in pixel order.
        _mm256_storeu_si256(reinterpret_cast<__m256i*>(dst), _mm256_permute2x128_si256(lo, hi, 0x20));
        _mm256_storeu_si256(reinterpret_cast<__m256i*>(dst + 32), _mm256_permute2x128_si256(lo, hi, 0x31));
    }
    _mm256_zeroupper();
}
#endif

bool isIdr(const BYTE* data, size_t size) {
    for (size_t i = 3; i < size; ++i) {
        if (data[i - 3] || data[i - 2] || data[i - 1] != 1) continue;
        const unsigned nal = data[i] & 31;
        if (nal >= 1 && nal <= 5) return nal == 5;
    }
    return false;
}

HRESULT makeInput(const BYTE* data, DWORD size, LONGLONG time, bool idr, IMFSample** result) {
    ComPtr<IMFMediaBuffer> buffer;
    HRESULT hr = MFCreateMemoryBuffer(size, &buffer);
    if (FAILED(hr)) return hr;
    BYTE* dst = nullptr;
    if (FAILED(hr = buffer->Lock(&dst, nullptr, nullptr))) return hr;
    std::memcpy(dst, data, size);
    if (FAILED(hr = buffer->Unlock())) return hr;
    if (FAILED(hr = buffer->SetCurrentLength(size))) return hr;

    ComPtr<IMFSample> sample;
    if (FAILED(hr = MFCreateSample(&sample))) return hr;
    if (FAILED(hr = sample->AddBuffer(buffer.Get()))) return hr;
    if (FAILED(hr = sample->SetSampleTime(time))) return hr;
    if (FAILED(hr = sample->SetSampleDuration(frameTick))) return hr;
    // RCRemote sends complete access units in presentation order, without B-frames.
    if (FAILED(hr = sample->SetUINT64(MFSampleExtension_DecodeTimestamp, static_cast<UINT64>(time)))) return hr;
    if (!time && FAILED(hr = sample->SetUINT32(MFSampleExtension_Discontinuity, TRUE))) return hr;
    if (idr && FAILED(hr = sample->SetUINT32(MFSampleExtension_CleanPoint, TRUE))) return hr;
    *result = sample.Detach();
    return S_OK;
}

class Decoder {
    MediaFoundation mf;
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> immediate;
    ComPtr<IMFDXGIDeviceManager> manager;
    ComPtr<ID3D11Texture2D> staging;
    ComPtr<IMFTransform> transform;
    MFT_OUTPUT_STREAM_INFO outInfo{};
    DWORD inputId{}, outputId{};
    UINT frameWidth{}, frameHeight{}, cropX{}, cropY{}, linearPitch{};
    ColorMatrix color{};
    const UINT width, height;
    LONGLONG time{};
    bool streaming{}, hardware{}, awaitingIdr{};

    void stop() {
        if (streaming) transform->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        streaming = false;
        transform.Reset();
        staging.Reset();
        manager.Reset();
        immediate.Reset();
        device.Reset();
    }

    HRESULT attachD3D() {
        HRESULT hr = D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            nullptr, 0, D3D11_SDK_VERSION, &device, nullptr, &immediate);
        if (FAILED(hr)) return hr;
        ComPtr<ID3D11Multithread> multithread;
        if (FAILED(hr = immediate.As(&multithread))) return hr;
        multithread->SetMultithreadProtected(TRUE);
        UINT token = 0;
        if (FAILED(hr = MFCreateDXGIDeviceManager(&token, &manager))) return hr;
        if (FAILED(hr = manager->ResetDevice(device.Get(), token))) return hr;
        return transform->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER,
                                         reinterpret_cast<ULONG_PTR>(manager.Get()));
    }

    HRESULT selectNv12() {
        for (DWORD i = 0; ; ++i) {
            ComPtr<IMFMediaType> type;
            HRESULT hr = transform->GetOutputAvailableType(outputId, i, &type);
            if (FAILED(hr)) return hr;
            GUID subtype{};
            if (FAILED(type->GetGUID(MF_MT_SUBTYPE, &subtype)) || subtype != MFVideoFormat_NV12) continue;

            if (FAILED(hr = MFGetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, &frameWidth, &frameHeight))) return hr;
            cropX = cropY = 0;
            MFVideoArea area{};
            UINT32 size = 0;
            hr = type->GetBlob(MF_MT_MINIMUM_DISPLAY_APERTURE, reinterpret_cast<BYTE*>(&area), sizeof(area), &size);
            if (FAILED(hr)) {
                hr = type->GetBlob(MF_MT_GEOMETRIC_APERTURE, reinterpret_cast<BYTE*>(&area), sizeof(area), &size);
            }
            if (SUCCEEDED(hr) && size == sizeof(area)) {
                if (area.OffsetX.value < 0 || area.OffsetY.value < 0 || area.OffsetX.fract || area.OffsetY.fract
                    || area.Area.cx <= 0 || area.Area.cy <= 0 || static_cast<UINT>(area.Area.cx) < width
                    || static_cast<UINT>(area.Area.cy) < height) return MF_E_INVALIDMEDIATYPE;
                cropX = area.OffsetX.value;
                cropY = area.OffsetY.value;
            }
            if (UINT64(cropX) + width > frameWidth || UINT64(cropY) + height > frameHeight)
                return MF_E_INVALIDMEDIATYPE;

            linearPitch = MFGetAttributeUINT32(type.Get(), MF_MT_DEFAULT_STRIDE, (frameWidth + 1) & ~1u);
            color = colorMatrix(type.Get());
            if (FAILED(hr = transform->SetOutputType(outputId, type.Get(), 0))) return hr;
            return transform->GetOutputStreamInfo(outputId, &outInfo);
        }
    }

    HRESULT configure(bool useHardware) {
        stop();
        hardware = useHardware;
        inputId = outputId = 0;
        HRESULT hr = CoCreateInstance(__uuidof(CMSH264DecoderMFT), nullptr, CLSCTX_INPROC_SERVER,
                                      IID_PPV_ARGS(&transform));
        if (FAILED(hr)) return hr;
        ComPtr<IMFAttributes> attributes;
        if (FAILED(hr = transform->GetAttributes(&attributes))) return hr;
        attributes->SetUINT32(MF_LOW_LATENCY, TRUE);
        if (useHardware) {
            if (!MFGetAttributeUINT32(attributes.Get(), MF_SA_D3D11_AWARE, FALSE)) return MF_E_UNSUPPORTED_D3D_TYPE;
            if (FAILED(hr = attachD3D())) return hr;
        }
        ComPtr<ICodecAPI> codec;
        if (SUCCEEDED(transform.As(&codec))) {
            VARIANT value{};
            value.vt = VT_UI4;
            value.ulVal = TRUE;
            codec->SetValue(&CODECAPI_AVLowLatencyMode, &value);
            value.ulVal = useHardware;
            codec->SetValue(&CODECAPI_AVDecVideoAcceleration_H264, &value);
        }

        hr = transform->GetStreamIDs(1, &inputId, 1, &outputId);
        if (FAILED(hr) && hr != E_NOTIMPL) return hr;
        ComPtr<IMFMediaType> type;
        if (FAILED(hr = MFCreateMediaType(&type))) return hr;
        if (FAILED(hr = type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video))) return hr;
        if (FAILED(hr = type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264))) return hr;
        if (FAILED(hr = type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive))) return hr;
        if (FAILED(hr = MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, width, height))) return hr;
        if (FAILED(hr = transform->SetInputType(inputId, type.Get(), 0))) return hr;
        if (FAILED(hr = selectNv12())) return hr;
        if (FAILED(hr = transform->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0))) return hr;
        streaming = true;
        return transform->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }

    HRESULT convertNv12(const BYTE* top, UINT pitch, UINT surfaceHeight, BYTE* dst) {
        const UINT right = cropX + width;
        if (!top || pitch < ((right + 1) & ~1u) || surfaceHeight < cropY + height)
            return MF_E_INVALIDMEDIATYPE;

        const auto* uv = top + size_t(pitch) * surfaceHeight;
#if defined(_M_X64) || defined(__x86_64__)
        static const bool avx2 = IsProcessorFeaturePresent(PF_AVX2_INSTRUCTIONS_AVAILABLE) != FALSE;
#endif
        for (UINT row = cropY; row < cropY + height; ++row) {
            const auto* y = top + size_t(pitch) * row;
            const auto* chroma = uv + size_t(pitch) * (row / 2);
            UINT x = cropX;
#if defined(_M_X64) || defined(__x86_64__)
            if (x & 1u) {
                convertPixel(dst, y, chroma, x++, color);
                dst += 4;
            }
            const UINT wide = (right - x) & ~15u;
            if (avx2 && wide) {
                convertAvx2(dst, y + x, chroma + x, wide, color);
                x += wide;
                dst += size_t(wide) * 4;
            }
            for (; right - x >= 8; x += 8, dst += 32) convertEight(dst, y + x, chroma + x, color);
#endif
            for (; x < right; ++x, dst += 4) convertPixel(dst, y, chroma, x, color);
        }
        return S_OK;
    }

    HRESULT readTexture(IMFDXGIBuffer* buffer, BYTE* dst) {
        if (!device) return E_UNEXPECTED;
        ComPtr<ID3D11Texture2D> texture;
        HRESULT hr = buffer->GetResource(IID_PPV_ARGS(&texture));
        if (FAILED(hr)) return hr;
        UINT index = 0;
        if (FAILED(hr = buffer->GetSubresourceIndex(&index))) return hr;
        D3D11_TEXTURE2D_DESC desc{};
        texture->GetDesc(&desc);
        if (desc.Format != DXGI_FORMAT_NV12) return MF_E_INVALIDMEDIATYPE;
        if (!staging) {
            auto copy = desc;
            copy.MipLevels = copy.ArraySize = 1;
            copy.Usage = D3D11_USAGE_STAGING;
            copy.BindFlags = copy.MiscFlags = 0;
            copy.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            if (FAILED(hr = device->CreateTexture2D(&copy, nullptr, &staging))) return hr;
        }

        immediate->CopySubresourceRegion(staging.Get(), 0, 0, 0, 0, texture.Get(), index, nullptr);
        immediate->Flush();
        D3D11_MAPPED_SUBRESOURCE mapped{};
        const auto start = Clock::now();
        for (;;) {
            hr = immediate->Map(staging.Get(), 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT, &mapped);
            if (hr != DXGI_ERROR_WAS_STILL_DRAWING) break;
            const auto elapsed = Clock::now() - start;
            if (elapsed >= std::chrono::milliseconds(30)) return S_FALSE;
            if (elapsed < std::chrono::milliseconds(2)) SwitchToThread();
            else Sleep(1);
        }
        if (FAILED(hr)) return hr;
        hr = convertNv12(static_cast<const BYTE*>(mapped.pData), mapped.RowPitch, desc.Height, dst);
        immediate->Unmap(staging.Get(), 0);
        return hr;
    }

    HRESULT readFrame(IMFSample* sample, BYTE* dst) {
        ComPtr<IMFMediaBuffer> buffer;
        HRESULT hr = sample->GetBufferByIndex(0, &buffer);
        if (FAILED(hr)) return hr;
        ComPtr<IMFDXGIBuffer> dxgi;
        if (SUCCEEDED(buffer.As(&dxgi))) return readTexture(dxgi.Get(), dst);

        ComPtr<IMF2DBuffer> surface;
        BYTE* top = nullptr;
        if (SUCCEEDED(buffer.As(&surface))) {
            LONG pitch = 0;
            if (FAILED(hr = surface->Lock2D(&top, &pitch))) return hr;
            hr = pitch > 0 ? convertNv12(top, static_cast<UINT>(pitch), frameHeight, dst) : MF_E_INVALIDMEDIATYPE;
            const HRESULT unlock = surface->Unlock2D();
            return hr == S_OK ? unlock : hr;
        }

        DWORD bytes = 0;
        if (FAILED(hr = buffer->Lock(&top, nullptr, &bytes))) return hr;
        const UINT64 rows = UINT64(frameHeight) + (UINT64(frameHeight) + 1) / 2;
        hr = UINT64(linearPitch) * rows <= bytes
            ? convertNv12(top, linearPitch, frameHeight, dst) : MF_E_BUFFERTOOSMALL;
        const HRESULT unlock = buffer->Unlock();
        return hr == S_OK ? unlock : hr;
    }

    HRESULT pull(BYTE* dst) {
        // The decoder can announce a padded output type when it reads the SPS.
        for (unsigned attempt = 0; attempt < 8; ++attempt) {
            ComPtr<IMFSample> sample;
            MFT_OUTPUT_DATA_BUFFER output{};
            output.dwStreamID = outputId;
            if (!(outInfo.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))) {
                ComPtr<IMFMediaBuffer> buffer;
                HRESULT hr = MFCreateAlignedMemoryBuffer(outInfo.cbSize,
                    outInfo.cbAlignment ? outInfo.cbAlignment - 1 : 0, &buffer);
                if (FAILED(hr)) return hr;
                if (FAILED(hr = MFCreateSample(&sample))) return hr;
                if (FAILED(hr = sample->AddBuffer(buffer.Get()))) return hr;
                output.pSample = sample.Get();
            }
            DWORD status = 0;
            HRESULT hr = transform->ProcessOutput(0, 1, &output, &status);
            if (output.pEvents) output.pEvents->Release();
            if (output.pSample != sample.Get()) sample.Attach(output.pSample);
            if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) return S_FALSE;
            if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
                sample.Reset();
                if (FAILED(hr = selectNv12())) return hr;
                staging.Reset();
                continue;
            }
            if (FAILED(hr)) return hr;
            if (sample && (output.dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE) != MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE)
                return readFrame(sample.Get(), dst);
        }
        return E_UNEXPECTED;
    }

    HRESULT decode(IMFSample* sample, BYTE* dst) {
        HRESULT hr = transform->ProcessInput(inputId, sample, 0);
        if (hr == MF_E_NOTACCEPTING) {
            const HRESULT pending = pull(dst);
            if (FAILED(pending)) return pending;
            hr = transform->ProcessInput(inputId, sample, 0);
            if (SUCCEEDED(hr) && pending == S_OK) return S_OK;
        }
        return FAILED(hr) ? hr : pull(dst);
    }

public:
    Decoder(UINT w, UINT h) : width(w), height(h) {}
    ~Decoder() { stop(); }

    HRESULT start() {
        HRESULT hr = mf.start();
        if (FAILED(hr)) return hr;
        hr = configure(true);
        return FAILED(hr) ? configure(false) : hr;
    }

    bool flush() {
        if (!streaming || FAILED(transform->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0))
            || FAILED(transform->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))) return false;
        time = 0;
        awaitingIdr = false;
        return true;
    }

    int push(const BYTE* data, DWORD size, BYTE* dst) {
        if (!transform) return E_FAIL;
        const bool idr = isIdr(data, size);
        if (awaitingIdr && !idr) return 0;
        awaitingIdr = false;
        ComPtr<IMFSample> sample;
        // The ABI has no clock. Supply monotonic, matching PTS/DTS to the MFT.
        HRESULT hr = makeInput(data, size, time, idr, &sample);
        if (FAILED(hr)) return hr;
        time += frameTick;
        hr = decode(sample.Get(), dst);
        if (FAILED(hr) && hardware) {
            const HRESULT fallback = configure(false);
            if (FAILED(fallback)) {
                stop();
                return fallback;
            }
            // A fresh decoder needs the parameter sets and references of a new IDR.
            if (!idr) {
                awaitingIdr = true;
                return 2;
            }
            hr = decode(sample.Get(), dst);
        }
        if (hr == S_OK) return 1;
        if (hr == S_FALSE) return 0;
        return FAILED(hr) ? hr : E_UNEXPECTED;
    }

    size_t outputBytes() const { return size_t(width) * height * 4; }
};

} // namespace

// Calls on a context are serialized by the caller. The output is top-down,
// tightly packed BGRA. Each input is one Annex B access unit, with SPS and PPS
// in-band on an IDR so a new decoder can begin decoding immediately.
extern "C" void* rcr_mf_decoder_new(uint32_t width, uint32_t height) {
    if (!width || !height || width > LONG_MAX || height > LONG_MAX
        || size_t(width) > std::numeric_limits<size_t>::max() / 4 / height) return nullptr;
    try {
        auto decoder = std::make_unique<Decoder>(width, height);
        return SUCCEEDED(decoder->start()) ? decoder.release() : nullptr;
    } catch (...) {
        return nullptr;
    }
}

// bgra is borrowed only for this call and must cover exactly width * height * 4
// writable bytes. Only a return of 1 guarantees a complete frame in that span.
// A return of 2 signals a switch to software decoding that now needs an IDR.
extern "C" int rcr_mf_decoder_push(void* ctx, const uint8_t* annex_b, size_t bytes,
                                   uint8_t* bgra, size_t bgra_len) {
    if (!ctx || !annex_b || !bytes || bytes > MAXDWORD || !bgra) return E_INVALIDARG;
    try {
        auto* decoder = static_cast<Decoder*>(ctx);
        if (bgra_len != decoder->outputBytes()) return E_INVALIDARG;
        return decoder->push(annex_b, static_cast<DWORD>(bytes), bgra);
    } catch (...) {
        return E_FAIL;
    }
}

extern "C" void rcr_mf_decoder_free(void* ctx) {
    delete static_cast<Decoder*>(ctx);
}

extern "C" int rcr_mf_decoder_flush(void* ctx) {
    return ctx && static_cast<Decoder*>(ctx)->flush();
}
