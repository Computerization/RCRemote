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
#include <array>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <cwchar>
#include <limits>
#include <memory>
#include <utility>
#include <vector>

#include "mf_decoder_gpu.h"

#if defined(_M_X64) || defined(__x86_64__)
#include <immintrin.h>
#endif

namespace {

using Microsoft::WRL::ComPtr;
using Clock = std::chrono::steady_clock;
constexpr LONGLONG frameTick = 166667;
constexpr DWORD maxReadbackWaitMs = 30;
constexpr size_t stagingSlots = 2;
constexpr HRESULT mapPending = MAKE_HRESULT(SEVERITY_SUCCESS, FACILITY_ITF, 0x201);
constexpr auto compressedInputWait = std::chrono::milliseconds(30);
constexpr auto compressedOutputWait = std::chrono::milliseconds(750);
constexpr unsigned maxCompressedInFlight = 16;

enum DecodeResult : int { NoOutput, FrameReady, NeedsIdr, ReadbackPending };

int readbackResult(HRESULT hr) {
    if (hr == S_OK) return FrameReady;
    if (hr == S_FALSE) return NoOutput;
    if (hr == mapPending) return ReadbackPending;
    return FAILED(hr) ? hr : E_UNEXPECTED;
}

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

bool isHevcRandomAccess(const BYTE* data, size_t size) {
    for (size_t i = 3; i + 1 < size; ++i) {
        if (data[i - 3] || data[i - 2] || data[i - 1] != 1) continue;
        const unsigned nal = (data[i] >> 1) & 63;
        if (nal < 32) return nal >= 16 && nal <= 21;
    }
    return false;
}

HRESULT makeInput(const BYTE* data, DWORD size, LONGLONG time, bool idr, bool discontinuity,
                  IMFSample** result) {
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
    if (discontinuity && FAILED(hr = sample->SetUINT32(MFSampleExtension_Discontinuity, TRUE))) return hr;
    if (idr && FAILED(hr = sample->SetUINT32(MFSampleExtension_CleanPoint, TRUE))) return hr;
    *result = sample.Detach();
    return S_OK;
}

struct FrameLayout {
    UINT height{}, cropX{}, cropY{}, pitch{};
    ColorMatrix color{};
    DXGI_COLOR_SPACE_TYPE colorSpace{};
};

struct FrameSlot {
    ComPtr<ID3D11Texture2D> staging;
    ComPtr<ID3D11Texture2D> renderTarget;
    ComPtr<ID3D11Query> renderReady;
    Clock::time_point submitted{};
    UINT textureWidth{}, textureHeight{};
    // Hold the MFT surface until the GPU copy is complete.
    ComPtr<IMFSample> sample;
    ComPtr<IMFMediaBuffer> buffer;
    FrameLayout layout;
    LONGLONG pts{};
    bool dxgi{};
};

#include "mf_av1.h"

enum class VideoCodec { H264, Hevc, Av1 };

struct DecoderActivations {
    IMFActivate** items{};
    UINT32 count{};

    HRESULT enumerate(UINT32 flags, const GUID& subtype) {
        const MFT_REGISTER_TYPE_INFO input{MFMediaType_Video, subtype};
        return MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER,
            flags | MFT_ENUM_FLAG_SORTANDFILTER, &input, nullptr, &items, &count);
    }

    ~DecoderActivations() {
        for (UINT32 i = 0; i < count; ++i) items[i]->Release();
        CoTaskMemFree(items);
    }
};

class Decoder {
    MediaFoundation mf;
    const bool gpuOutput;
    const VideoCodec videoCodec;
    const bool advanced;
    bool av1Reduced{};
    ComPtr<ID3D11Device> requestedDevice;
    ComPtr<ID3D11VideoDevice> videoDevice;
    ComPtr<ID3D11VideoContext1> videoContext;
    ComPtr<ID3D11VideoProcessorEnumerator1> videoFormats;
    ComPtr<ID3D11VideoProcessor> videoProcessor;
    UINT videoWidth{}, videoHeight{};
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> immediate;
    ComPtr<IMFDXGIDeviceManager> manager;
    ComPtr<IMFActivate> activation;
    ComPtr<IMFTransform> transform;
    ComPtr<IMFMediaEventGenerator> events;
    unsigned inputCredits{}, inFlight{};
    Clock::time_point outputProgress{};
    ComPtr<IMFSample> unusedOutput;
    std::array<FrameSlot, stagingSlots> frames;
    size_t firstFrame{}, pendingFrames{};
    bool copiesQueued{};
    MFT_OUTPUT_STREAM_INFO outInfo{};
    DWORD inputId{}, outputId{};
    FrameLayout layout;
    const UINT width, height;
    LONGLONG legacyTime{};
    bool streaming{}, hardware{}, awaitingIdr{}, discontinuity{}, softwareOnIdr{};

    void clearReadback() {
        for (auto& frame : frames) {
            frame.renderReady.Reset();
            frame.renderTarget.Reset();
            frame.buffer.Reset();
            frame.sample.Reset();
        }
        firstFrame = pendingFrames = 0;
    }

    void stop() {
        clearReadback();
        unusedOutput.Reset();
        if (streaming) transform->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        streaming = false;
        events.Reset();
        transform.Reset();
        if (activation) activation->ShutdownObject();
        activation.Reset();
        inputCredits = inFlight = 0;
        outputProgress = {};
        for (auto& frame : frames) frame.staging.Reset();
        copiesQueued = false;
        videoProcessor.Reset();
        videoFormats.Reset();
        videoContext.Reset();
        videoDevice.Reset();
        manager.Reset();
        immediate.Reset();
        device.Reset();
    }

    HRESULT attachD3D() {
        HRESULT hr;
        if (requestedDevice) {
            device = requestedDevice;
            device->GetImmediateContext(&immediate);
        } else {
            hr = D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                nullptr, 0, D3D11_SDK_VERSION, &device, nullptr, &immediate);
            if (FAILED(hr)) return hr;
        }
        if (gpuOutput || advanced) {
            if (FAILED(hr = device.As(&videoDevice))) return hr;
        }
        if (gpuOutput && FAILED(hr = immediate.As(&videoContext))) return hr;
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
        unusedOutput.Reset();
        for (DWORD i = 0; !advanced || i < 64; ++i) {
            ComPtr<IMFMediaType> type;
            HRESULT hr = transform->GetOutputAvailableType(outputId, i, &type);
            if (FAILED(hr)) return hr;
            GUID subtype{};
            if (FAILED(type->GetGUID(MF_MT_SUBTYPE, &subtype)) || subtype != MFVideoFormat_NV12) continue;

            UINT frameWidth = 0;
            FrameLayout next;
            if (FAILED(hr = MFGetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, &frameWidth, &next.height))) return hr;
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
                next.cropX = area.OffsetX.value;
                next.cropY = area.OffsetY.value;
            }
            if (UINT64(next.cropX) + width > frameWidth || UINT64(next.cropY) + height > next.height)
                return MF_E_INVALIDMEDIATYPE;

            next.pitch = MFGetAttributeUINT32(type.Get(), MF_MT_DEFAULT_STRIDE, (frameWidth + 1) & ~1u);
            next.color = colorMatrix(type.Get());
            if (gpuOutput) {
                const UINT32 matrix = MFGetAttributeUINT32(type.Get(), MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601);
                const bool full = next.color.yOffset == 0;
                switch (matrix) {
                case MFVideoTransferMatrix_BT709:
                    next.colorSpace = full ? DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709
                                           : DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;
                    break;
                case MFVideoTransferMatrix_BT2020_10:
                case MFVideoTransferMatrix_BT2020_12:
                    next.colorSpace = full ? DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020
                                           : DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020;
                    break;
                default:
                    next.colorSpace = full ? DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601
                                           : DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601;
                    break;
                }
            }
            if (FAILED(hr = transform->SetOutputType(outputId, type.Get(), 0))) return hr;
            layout = next;
            if (FAILED(hr = transform->GetOutputStreamInfo(outputId, &outInfo))) return hr;
            if (advanced && !(outInfo.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES |
                                            MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES)))
                return MF_E_UNSUPPORTED_D3D_TYPE;
            return S_OK;
        }
        return MF_E_INVALIDMEDIATYPE;
    }

    HRESULT configure(bool useHardware, IMFActivate* candidate = nullptr, bool requireDxva = false) {
        stop();
        hardware = useHardware;
        discontinuity = true;
        softwareOnIdr = false;
        inputId = outputId = 0;
        HRESULT hr;
        if (advanced) {
            if (!candidate || !useHardware) return E_INVALIDARG;
            activation = candidate;
            hr = activation->ActivateObject(IID_PPV_ARGS(&transform));
        } else {
            hr = CoCreateInstance(__uuidof(CMSH264DecoderMFT), nullptr, CLSCTX_INPROC_SERVER,
                                  IID_PPV_ARGS(&transform));
        }
        if (FAILED(hr)) return hr;
        ComPtr<IMFAttributes> attributes;
        if (FAILED(hr = transform->GetAttributes(&attributes))) return hr;
        attributes->SetUINT32(MF_LOW_LATENCY, TRUE);
        if (advanced && MFGetAttributeUINT32(attributes.Get(), MF_TRANSFORM_ASYNC, FALSE)) {
            if (FAILED(hr = attributes->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE))) return hr;
            if (FAILED(hr = transform.As(&events))) return hr;
        }
        if (useHardware) {
            if (!MFGetAttributeUINT32(attributes.Get(), MF_SA_D3D11_AWARE, FALSE)) return MF_E_UNSUPPORTED_D3D_TYPE;
            if (FAILED(hr = attachD3D())) return hr;
            if (requireDxva) {
                const D3D11_VIDEO_DECODER_DESC desc{
                    videoCodec == VideoCodec::Av1 ? D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0
                                                  : D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
                    width, height, DXGI_FORMAT_NV12};
                BOOL supported = FALSE;
                UINT configs = 0;
                if (FAILED(hr = videoDevice->CheckVideoDecoderFormat(&desc.Guid, desc.OutputFormat, &supported)))
                    return hr;
                if (!supported) return MF_E_UNSUPPORTED_D3D_TYPE;
                if (FAILED(hr = videoDevice->GetVideoDecoderConfigCount(&desc, &configs))) return hr;
                if (!configs) return MF_E_UNSUPPORTED_D3D_TYPE;
            }
        }
        ComPtr<ICodecAPI> codec;
        if (SUCCEEDED(transform.As(&codec))) {
            VARIANT value{};
            value.vt = VT_UI4;
            value.ulVal = TRUE;
            codec->SetValue(&CODECAPI_AVLowLatencyMode, &value);
            value.ulVal = useHardware;
            if (!advanced) codec->SetValue(&CODECAPI_AVDecVideoAcceleration_H264, &value);
        }

        hr = transform->GetStreamIDs(1, &inputId, 1, &outputId);
        if (FAILED(hr) && hr != E_NOTIMPL) return hr;
        ComPtr<IMFMediaType> type;
        if (FAILED(hr = MFCreateMediaType(&type))) return hr;
        if (FAILED(hr = type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video))) return hr;
        if (FAILED(hr = type->SetGUID(MF_MT_SUBTYPE, subtype()))) return hr;
        if (FAILED(hr = type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive))) return hr;
        if (FAILED(hr = MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, width, height))) return hr;
        if (FAILED(hr = transform->SetInputType(inputId, type.Get(), 0))) return hr;
        if (FAILED(hr = selectNv12())) return hr;
        if (FAILED(hr = transform->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0))) return hr;
        streaming = true;
        return transform->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }

    const GUID& subtype() const {
        if (videoCodec == VideoCodec::Av1) return MFVideoFormat_AV1;
        return advanced ? MFVideoFormat_HEVC : MFVideoFormat_H264;
    }

    HRESULT configureAdvanced() {
        av1Reduced = false;
        DecoderActivations candidates;
        HRESULT hr = candidates.enumerate(MFT_ENUM_FLAG_HARDWARE, subtype());
        if (SUCCEEDED(hr)) {
            hr = MF_E_TOPO_CODEC_NOT_FOUND;
            for (UINT32 i = 0; i < std::min<UINT32>(candidates.count, 8); ++i) {
                hr = configure(true, candidates.items[i]);
                if (SUCCEEDED(hr)) return hr;
            }
        }
        // Windows codec extensions can register as synchronous MFTs with DXVA.
        const wchar_t* extensionName = videoCodec == VideoCodec::Av1
            ? L"AV1VideoExtension" : L"HEVCVideoExtension";
        DecoderActivations extensions;
        if (SUCCEEDED(extensions.enumerate(MFT_ENUM_FLAG_SYNCMFT, subtype()))) {
            for (UINT32 i = 0; i < std::min<UINT32>(extensions.count, 8); ++i) {
                wchar_t name[64]{};
                auto* candidate = extensions.items[i];
                if (FAILED(candidate->GetString(MFT_FRIENDLY_NAME_Attribute, name, ARRAYSIZE(name), nullptr))
                    || std::wcscmp(name, extensionName) != 0) continue;
                hr = configure(true, candidate, true);
                if (SUCCEEDED(hr)) return hr;
            }
        }
        stop();
        return hr;
    }

    HRESULT convertNv12(const BYTE* top, UINT pitch, UINT surfaceHeight, const FrameLayout& format, BYTE* dst) {
        const UINT cropX = format.cropX, cropY = format.cropY;
        const auto& color = format.color;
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

    HRESULT prepareVideoProcessor(UINT inputWidth, UINT inputHeight) {
        if (videoProcessor && videoWidth == inputWidth && videoHeight == inputHeight) return S_OK;
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC content{};
        content.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        content.InputWidth = inputWidth;
        content.InputHeight = inputHeight;
        content.InputFrameRate = content.OutputFrameRate = {60, 1};
        content.OutputWidth = width;
        content.OutputHeight = height;
        content.Usage = D3D11_VIDEO_USAGE_OPTIMAL_SPEED;
        ComPtr<ID3D11VideoProcessorEnumerator> formats;
        HRESULT hr = videoDevice->CreateVideoProcessorEnumerator(&content, &formats);
        if (FAILED(hr)) return hr;
        ComPtr<ID3D11VideoProcessorEnumerator1> conversions;
        if (FAILED(hr = formats.As(&conversions))) return hr;
        ComPtr<ID3D11VideoProcessor> processor;
        if (FAILED(hr = videoDevice->CreateVideoProcessor(formats.Get(), 0, &processor))) return hr;
        videoProcessor = std::move(processor);
        videoFormats = std::move(conversions);
        videoWidth = inputWidth;
        videoHeight = inputHeight;
        return S_OK;
    }

    HRESULT renderTexture(IMFDXGIBuffer* buffer, FrameSlot& slot) {
        ComPtr<ID3D11Texture2D> source;
        HRESULT hr = buffer->GetResource(IID_PPV_ARGS(&source));
        if (FAILED(hr)) return hr;
        if (advanced) {
            ComPtr<ID3D11Device> sourceDevice;
            source->GetDevice(&sourceDevice);
            ComPtr<IUnknown> sourceIdentity, expectedIdentity;
            if (!sourceDevice || FAILED(sourceDevice.As(&sourceIdentity))
                || FAILED(device.As(&expectedIdentity)) || sourceIdentity.Get() != expectedIdentity.Get())
                return MF_E_UNSUPPORTED_D3D_TYPE;
        }
        UINT index = 0;
        if (FAILED(hr = buffer->GetSubresourceIndex(&index))) return hr;
        D3D11_TEXTURE2D_DESC src{};
        source->GetDesc(&src);
        if (src.Format != DXGI_FORMAT_NV12 || src.MipLevels != 1 || index >= src.ArraySize
            || UINT64(layout.cropX) + width > src.Width || UINT64(layout.cropY) + height > src.Height)
            return MF_E_INVALIDMEDIATYPE;
        if (FAILED(hr = prepareVideoProcessor(src.Width, src.Height))) return hr;
        constexpr auto rgb = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
        constexpr auto bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
        BOOL supported = FALSE;
        hr = videoFormats->CheckVideoProcessorFormatConversion(src.Format, layout.colorSpace, bgra, rgb, &supported);
        if (FAILED(hr)) return hr;
        if (!supported) return MF_E_UNSUPPORTED_D3D_TYPE;

        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC inView{};
        inView.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        inView.Texture2D.ArraySlice = index;
        ComPtr<ID3D11VideoProcessorInputView> input;
        hr = videoDevice->CreateVideoProcessorInputView(source.Get(), videoFormats.Get(), &inView, &input);
        if (FAILED(hr)) return hr;

        // Allocate a distinct resource for each output. The renderer may hold
        // previously exported textures after the decoder is flushed or freed.
        D3D11_TEXTURE2D_DESC dst{};
        dst.Width = width;
        dst.Height = height;
        dst.MipLevels = dst.ArraySize = dst.SampleDesc.Count = 1;
        dst.Format = bgra;
        dst.Usage = D3D11_USAGE_DEFAULT;
        dst.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        ComPtr<ID3D11Texture2D> texture;
        if (FAILED(hr = device->CreateTexture2D(&dst, nullptr, &texture))) return hr;
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC outView{};
        outView.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        ComPtr<ID3D11VideoProcessorOutputView> output;
        hr = videoDevice->CreateVideoProcessorOutputView(texture.Get(), videoFormats.Get(), &outView, &output);
        if (FAILED(hr)) return hr;

        const D3D11_QUERY_DESC query{D3D11_QUERY_EVENT, 0};
        ComPtr<ID3D11Query> ready;
        if (FAILED(hr = device->CreateQuery(&query, &ready))) return hr;
        auto* processor = videoProcessor.Get();
        const RECT crop{LONG(layout.cropX), LONG(layout.cropY),
                        LONG(layout.cropX + width), LONG(layout.cropY + height)};
        const RECT target{0, 0, LONG(width), LONG(height)};
        videoContext->VideoProcessorSetStreamFrameFormat(processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        videoContext->VideoProcessorSetStreamAutoProcessingMode(processor, 0, FALSE);
        videoContext->VideoProcessorSetStreamSourceRect(processor, 0, TRUE, &crop);
        videoContext->VideoProcessorSetStreamDestRect(processor, 0, TRUE, &target);
        videoContext->VideoProcessorSetOutputTargetRect(processor, TRUE, &target);
        videoContext->VideoProcessorSetStreamColorSpace1(processor, 0, layout.colorSpace);
        videoContext->VideoProcessorSetOutputColorSpace1(processor, rgb);
        videoContext->VideoProcessorSetOutputAlphaFillMode(processor, D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE, 0);
        D3D11_VIDEO_PROCESSOR_STREAM stream{};
        stream.Enable = TRUE;
        stream.pInputSurface = input.Get();
        if (FAILED(hr = videoContext->VideoProcessorBlt(processor, output.Get(), 0, 1, &stream))) return hr;
        immediate->End(ready.Get());
        immediate->Flush();
        // Keep the source sample and destination together until the GPU fence
        // signals. The receive loop already polls pending output on idle frames.
        slot.renderReady = std::move(ready);
        slot.submitted = Clock::now();
        slot.renderTarget = std::move(texture);
        return S_OK;
    }

    HRESULT stageTexture(IMFDXGIBuffer* buffer, FrameSlot& slot) {
        if (!device) return E_UNEXPECTED;
        ComPtr<ID3D11Texture2D> texture;
        HRESULT hr = buffer->GetResource(IID_PPV_ARGS(&texture));
        if (FAILED(hr)) return hr;
        UINT index = 0;
        if (FAILED(hr = buffer->GetSubresourceIndex(&index))) return hr;
        D3D11_TEXTURE2D_DESC desc{};
        texture->GetDesc(&desc);
        if (desc.Format != DXGI_FORMAT_NV12) return MF_E_INVALIDMEDIATYPE;
        if (!slot.staging || slot.textureWidth != desc.Width || slot.textureHeight != desc.Height) {
            auto copy = desc;
            copy.MipLevels = copy.ArraySize = 1;
            copy.Usage = D3D11_USAGE_STAGING;
            copy.BindFlags = copy.MiscFlags = 0;
            copy.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            if (FAILED(hr = device->CreateTexture2D(&copy, nullptr, slot.staging.ReleaseAndGetAddressOf()))) return hr;
            slot.textureWidth = desc.Width;
            slot.textureHeight = desc.Height;
        }

        immediate->CopySubresourceRegion(slot.staging.Get(), 0, 0, 0, 0, texture.Get(), index, nullptr);
        slot.submitted = Clock::now();
        copiesQueued = true;
        return S_OK;
    }

    HRESULT readTexture(const FrameSlot& slot, BYTE* dst, DWORD waitMs) {
        D3D11_MAPPED_SUBRESOURCE mapped{};
        const auto start = Clock::now();
        HRESULT hr;
        for (;;) {
            hr = immediate->Map(slot.staging.Get(), 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT, &mapped);
            if (hr != DXGI_ERROR_WAS_STILL_DRAWING) break;
            if (!waitMs) return hr;
            const auto elapsed = Clock::now() - start;
            if (elapsed >= std::chrono::milliseconds(waitMs)) return hr;
            if (elapsed < std::chrono::milliseconds(2)) SwitchToThread();
            else Sleep(1);
        }
        if (FAILED(hr)) return hr;
        hr = convertNv12(static_cast<const BYTE*>(mapped.pData), mapped.RowPitch, slot.textureHeight, slot.layout, dst);
        immediate->Unmap(slot.staging.Get(), 0);
        return hr;
    }

    HRESULT readMemory(const FrameSlot& slot, BYTE* dst) {
        auto* buffer = slot.buffer.Get();
        const auto& format = slot.layout;
        ComPtr<IMF2DBuffer> surface;
        BYTE* top = nullptr;
        HRESULT hr;
        if (SUCCEEDED(buffer->QueryInterface(IID_PPV_ARGS(&surface)))) {
            LONG pitch = 0;
            if (FAILED(hr = surface->Lock2D(&top, &pitch))) return hr;
            hr = pitch > 0 ? convertNv12(top, static_cast<UINT>(pitch), format.height, format, dst) : MF_E_INVALIDMEDIATYPE;
            const HRESULT unlock = surface->Unlock2D();
            return hr == S_OK ? unlock : hr;
        }

        DWORD bytes = 0;
        if (FAILED(hr = buffer->Lock(&top, nullptr, &bytes))) return hr;
        const UINT64 rows = UINT64(format.height) + (UINT64(format.height) + 1) / 2;
        hr = UINT64(format.pitch) * rows <= bytes
            ? convertNv12(top, format.pitch, format.height, format, dst) : MF_E_BUFFERTOOSMALL;
        const HRESULT unlock = buffer->Unlock();
        return hr == S_OK ? unlock : hr;
    }

    HRESULT queueFrame(ComPtr<IMFSample> sample) {
        // Only presentation can be dropped. The MFT still sees every input and
        // retains its reference chain. Never grow the staging queue under load.
        if (pendingFrames == frames.size()) return S_OK;
        auto& slot = frames[(firstFrame + pendingFrames) % frames.size()];
        HRESULT hr = sample->GetSampleTime(&slot.pts);
        if (FAILED(hr)) return hr;
        if (slot.pts < 0) return MF_E_NO_SAMPLE_TIMESTAMP;
        ComPtr<IMFMediaBuffer> buffer;
        if (FAILED(hr = sample->GetBufferByIndex(0, &buffer))) return hr;
        ComPtr<IMFDXGIBuffer> dxgi;
        slot.dxgi = SUCCEEDED(buffer.As(&dxgi));
        if ((gpuOutput || advanced) && !slot.dxgi) return MF_E_UNSUPPORTED_D3D_TYPE;
        if (gpuOutput) {
            // Retain the MF surface even on a failed wait until the context is freed.
            slot.sample = sample;
            if (FAILED(hr = renderTexture(dxgi.Get(), slot))) return hr;
        } else if (slot.dxgi) {
            if (FAILED(hr = stageTexture(dxgi.Get(), slot))) return hr;
        } else {
            slot.buffer = std::move(buffer);
        }
        slot.sample = std::move(sample);
        slot.layout = layout;
        ++pendingFrames;
        return S_OK;
    }

    void flushCopies() {
        if (copiesQueued) {
            immediate->Flush();
            copiesQueued = false;
        }
    }

    HRESULT readback(BYTE* dst, DWORD waitMs, LONGLONG* pts) {
        flushCopies();
        if (!pendingFrames) return S_FALSE;
        auto& slot = frames[firstFrame];
        const HRESULT hr = slot.dxgi ? readTexture(slot, dst, waitMs) : readMemory(slot, dst);
        if (slot.dxgi && hr == DXGI_ERROR_WAS_STILL_DRAWING) {
            // A wedged staging copy can also starve H.264 indefinitely.
            // Let push() switch to software at the next independent frame.
            if (Clock::now() - slot.submitted >= compressedOutputWait)
                return DXGI_ERROR_WAIT_TIMEOUT;
            return mapPending;
        }
        if (hr == S_OK) *pts = slot.pts;
        slot.buffer.Reset();
        slot.sample.Reset();
        --pendingFrames;
        firstFrame = pendingFrames ? (firstFrame + 1) % frames.size() : 0;
        return hr;
    }

    HRESULT pull() {
        // The decoder can announce a padded output type when it reads the SPS.
        for (unsigned attempt = 0; attempt < 8; ++attempt) {
            ComPtr<IMFSample> sample;
            MFT_OUTPUT_DATA_BUFFER output{};
            output.dwStreamID = outputId;
            if (!(outInfo.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))) {
                ComPtr<IMFMediaBuffer> buffer;
                HRESULT hr;
                if (unusedOutput) {
                    sample = std::move(unusedOutput);
                    if (FAILED(hr = sample->GetBufferByIndex(0, &buffer))) return hr;
                    if (FAILED(hr = buffer->SetCurrentLength(0))) return hr;
                    if (FAILED(hr = sample->DeleteAllItems())) return hr;
                    if (FAILED(hr = sample->SetSampleFlags(0))) return hr;
                } else {
                    if (FAILED(hr = MFCreateAlignedMemoryBuffer(outInfo.cbSize,
                        outInfo.cbAlignment ? outInfo.cbAlignment - 1 : 0, &buffer))) return hr;
                    if (FAILED(hr = MFCreateSample(&sample))) return hr;
                    if (FAILED(hr = sample->AddBuffer(buffer.Get()))) return hr;
                }
                if (FAILED(hr = sample->SetSampleTime(-1))) return hr;
                output.pSample = sample.Get();
            }
            DWORD status = 0;
            HRESULT hr = transform->ProcessOutput(0, 1, &output, &status);
            if (output.pEvents) output.pEvents->Release();
            const bool provided = sample && output.pSample == sample.Get();
            if (output.pSample != sample.Get()) sample.Attach(output.pSample);
            if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) {
                if (provided) unusedOutput = std::move(sample);
                return S_FALSE;
            }
            if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
                sample.Reset();
                if (FAILED(hr = selectNv12())) return hr;
                continue;
            }
            if (FAILED(hr)) return hr;
            if (sample && (output.dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE) != MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE)
                return queueFrame(std::move(sample));
            if (provided) unusedOutput = std::move(sample);
        }
        return E_UNEXPECTED;
    }

    HRESULT decode(IMFSample* sample) {
        for (unsigned attempt = 0; attempt < 8; ++attempt) {
            HRESULT hr = transform->ProcessInput(inputId, sample, 0);
            if (hr != MF_E_NOTACCEPTING) {
                if (FAILED(hr)) return hr;
                discontinuity = false;
                return pull();
            }
            if (FAILED(hr = pull())) return hr;
        }
        return MF_E_NOTACCEPTING;
    }

    void noteCompressedOutput() {
        if (inFlight) --inFlight;
        outputProgress = Clock::now();
    }

    HRESULT pumpCompressedEvents() {
        for (unsigned i = 0; i < 32; ++i) {
            ComPtr<IMFMediaEvent> event;
            HRESULT hr = events->GetEvent(MF_EVENT_FLAG_NO_WAIT, &event);
            if (hr == MF_E_NO_EVENTS_AVAILABLE) return S_OK;
            if (FAILED(hr)) return hr;
            HRESULT status;
            if (FAILED(hr = event->GetStatus(&status))) return hr;
            if (FAILED(status)) return status;
            MediaEventType type;
            if (FAILED(hr = event->GetType(&type))) return hr;
            if (type == METransformNeedInput) {
                if (inputCredits == std::numeric_limits<unsigned>::max()) return E_UNEXPECTED;
                ++inputCredits;
            } else if (type == METransformHaveOutput) {
                if (FAILED(hr = pull())) return hr;
                if (hr == S_OK) noteCompressedOutput();
            } else if (type == MEError) {
                return E_FAIL;
            }
        }
        return S_OK;
    }

    HRESULT decodeAdvanced(IMFSample* input) {
        HRESULT hr = S_OK;
        if (events) {
            const auto deadline = Clock::now() + compressedInputWait;
            for (;;) {
                if (FAILED(hr = pumpCompressedEvents())) return hr;
                if (!input || (inputCredits && inFlight < maxCompressedInFlight)) break;
                if (Clock::now() >= deadline) return HRESULT_FROM_WIN32(ERROR_TIMEOUT);
                Sleep(1);
            }
        } else if (input && inFlight >= maxCompressedInFlight) {
            return HRESULT_FROM_WIN32(ERROR_TIMEOUT);
        }

        if (input) {
            if (events) {
                if (FAILED(hr = transform->ProcessInput(inputId, input, 0))) return hr;
                --inputCredits;
                discontinuity = false;
            } else if (FAILED(hr = decode(input))) {
                return hr;
            }
            if (!inFlight++) outputProgress = Clock::now();
            if (!events && hr == S_OK) noteCompressedOutput();
            if (events && FAILED(hr = pumpCompressedEvents())) return hr;
        } else if (!events && inFlight) {
            if (FAILED(hr = pull())) return hr;
            if (hr == S_OK) noteCompressedOutput();
        }
        if (inFlight && Clock::now() - outputProgress >= compressedOutputWait)
            return HRESULT_FROM_WIN32(ERROR_TIMEOUT);
        return S_OK;
    }

    HRESULT decodeAndRead(IMFSample* input, BYTE* dst, DWORD waitMs, LONGLONG* pts) {
        // Reclaim a completed slot before admitting the next output when full.
        HRESULT previous = S_FALSE;
        if (pendingFrames == frames.size()) {
            previous = readback(dst, 0, pts);
            if (FAILED(previous)) return previous;
        }
        const HRESULT hr = decode(input);
        if (FAILED(hr)) return hr;
        if (previous != S_OK) return readback(dst, waitMs, pts);
        flushCopies();
        return S_OK;
    }

    HRESULT makeCompressedInput(const BYTE* data, DWORD size, LONGLONG time, IMFSample** input) {
        if (!data) return S_OK;
        bool clean;
        if (videoCodec == VideoCodec::Av1) {
            Av1Obus obus{};
            if (!inspectAv1(data, size, av1Reduced, obus) || !obus.frame)
                return MF_E_INVALID_STREAM_DATA;
            if (obus.sequence) av1Reduced = obus.reduced;
            clean = obus.key && obus.sequence;
        } else {
            clean = advanced ? isHevcRandomAccess(data, size) : isIdr(data, size);
        }
        return makeInput(data, size, time, clean, discontinuity, input);
    }

    int pushAdvancedReadback(const BYTE* data, DWORD size, LONGLONG time,
                             BYTE* dst, DWORD waitMs, LONGLONG* pts) {
        // Keep the hardware MFT and stage NV12 directly, bypassing the
        // video processor and its BGRA presentation query.
        ComPtr<IMFSample> input;
        const HRESULT sample = makeCompressedInput(data, size, time, &input);
        if (FAILED(sample)) return sample;
        const HRESULT decoded = decodeAdvanced(input.Get());
        if (FAILED(decoded)) return decoded;
        const HRESULT output = readback(dst, waitMs, pts);
        return output == S_FALSE && inFlight ? ReadbackPending : readbackResult(output);
    }

public:
    Decoder(UINT w, UINT h, bool gpu = false, ID3D11Device* renderDevice = nullptr,
            VideoCodec codec = VideoCodec::H264)
        : gpuOutput(gpu), videoCodec(codec), advanced(codec != VideoCodec::H264),
          requestedDevice(renderDevice), width(w), height(h) {}
    ~Decoder() { stop(); }

    HRESULT start() {
        HRESULT hr = mf.start();
        if (FAILED(hr)) return hr;
        if (advanced) return configureAdvanced();
        hr = configure(true);
        return FAILED(hr) && !gpuOutput ? configure(false) : hr;
    }

    bool flush() {
        // Discard the old async event queue as well as its input credits.
        if (advanced) return streaming && SUCCEEDED(configureAdvanced());
        clearReadback();
        if (!streaming || FAILED(transform->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0))
            || FAILED(transform->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))) return false;
        legacyTime = 0;
        discontinuity = true;
        awaitingIdr = false;
        return true;
    }

    int push(const BYTE* data, DWORD size, LONGLONG time, BYTE* dst, DWORD waitMs, LONGLONG* pts) {
        if (gpuOutput) return E_INVALIDARG;
        if (!transform) return E_FAIL;
        if (advanced) return pushAdvancedReadback(data, size, time, dst, waitMs, pts);
        if (!data) {
            const HRESULT hr = readback(dst, waitMs, pts);
            if (FAILED(hr) && hardware) {
                // Keep transform creation off the idle poll. The next IDR can
                // start the software decoder and be submitted in the same call.
                clearReadback();
                softwareOnIdr = true;
                return NeedsIdr;
            }
            return readbackResult(hr);
        }

        const bool idr = isIdr(data, size);
        if (awaitingIdr && !idr) return NoOutput;
        if (softwareOnIdr) {
            if (!idr) return NoOutput;
            const HRESULT fallback = configure(false);
            if (FAILED(fallback)) {
                stop();
                return fallback;
            }
        }
        ComPtr<IMFSample> sample;
        HRESULT hr = makeInput(data, size, time, idr, discontinuity, &sample);
        if (FAILED(hr)) return hr;
        awaitingIdr = false;
        hr = decodeAndRead(sample.Get(), dst, waitMs, pts);
        if (FAILED(hr) && hardware) {
            const HRESULT fallback = configure(false);
            if (FAILED(fallback)) {
                stop();
                return fallback;
            }
            // A fresh decoder needs the parameter sets and references of a new IDR.
            if (!idr) {
                awaitingIdr = true;
                return NeedsIdr;
            }
            if (FAILED(hr = sample->SetUINT32(MFSampleExtension_Discontinuity, TRUE))) return hr;
            hr = decodeAndRead(sample.Get(), dst, waitMs, pts);
        }
        return readbackResult(hr);
    }

    int pushGpu(const BYTE* data, DWORD size, LONGLONG time, void** texture, LONGLONG* pts) {
        if (!gpuOutput || !transform) return E_INVALIDARG;
        ComPtr<IMFSample> input;
        const HRESULT sample = makeCompressedInput(data, size, time, &input);
        if (FAILED(sample)) return sample;
        const HRESULT hr = advanced ? decodeAdvanced(input.Get()) : (input ? decode(input.Get()) : S_FALSE);
        if (FAILED(hr)) return hr;
        if (!pendingFrames) return NoOutput;
        auto& slot = frames[firstFrame];
        if (!slot.renderReady) return E_UNEXPECTED;
        BOOL complete = FALSE;
        // Permit the driver to flush on delayed polls. Keep the normal fast
        // path non-flushing and never spin or wait on the receive thread.
        const auto age = Clock::now() - slot.submitted;
        const HRESULT ready = immediate->GetData(slot.renderReady.Get(), &complete,
            sizeof(complete), age < std::chrono::milliseconds(16) ? D3D11_ASYNC_GETDATA_DONOTFLUSH : 0);
        if (FAILED(ready)) return ready;
        if (ready != S_OK || !complete) {
            // A busy GPU is not a decoder failure. Never block packet processing
            // or hand the renderer a texture that is still being written.
            if (Clock::now() - slot.submitted >= std::chrono::milliseconds(200))
                return DXGI_ERROR_WAIT_TIMEOUT;
            return NoOutput;
        }
        slot.renderReady.Reset();
        *pts = slot.pts;
        *texture = slot.renderTarget.Detach();
        slot.sample.Reset();
        --pendingFrames;
        firstFrame = pendingFrames ? (firstFrame + 1) % frames.size() : 0;
        return FrameReady;
    }

    int pushLegacy(const BYTE* data, DWORD size, BYTE* dst) {
        LONGLONG pts;
        const auto time = legacyTime;
        legacyTime += frameTick;
        const int result = push(data, size, time, dst, maxReadbackWaitMs, &pts);
        return result == ReadbackPending ? NoOutput : result;
    }

    size_t outputBytes() const { return size_t(width) * height * 4; }
    bool hasReadback() const { return pendingFrames != 0 || (advanced && inFlight != 0); }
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
        return decoder->pushLegacy(annex_b, static_cast<DWORD>(bytes), bgra);
    } catch (...) {
        return E_FAIL;
    }
}

// Timestamps are in 100 ns units. A null/empty input only polls staged output.
// 0: no output, 1: BGRA and MFT sample timestamp written, 2: software fallback needs an IDR,
// 3: queued readback still pending, negative: failure (HRESULT). A zero-wait
// poll attempts Map once. No output pointer survives this call.
extern "C" int rcr_mf_decoder_push_timed(void* ctx, const uint8_t* annex_b, size_t bytes,
                                         int64_t input_pts, uint8_t* bgra, size_t bgra_len,
                                         uint32_t wait_ms, int64_t* output_pts) {
    if (!ctx || (annex_b == nullptr) != (bytes == 0) || bytes > MAXDWORD || input_pts < 0
        || !bgra || !output_pts) return E_INVALIDARG;
    try {
        auto* decoder = static_cast<Decoder*>(ctx);
        if (bgra_len != decoder->outputBytes()) return E_INVALIDARG;
        return decoder->push(annex_b, static_cast<DWORD>(bytes), input_pts, bgra,
                             std::min<DWORD>(wait_ms, maxReadbackWaitMs), output_pts);
    } catch (...) {
        return E_FAIL;
    }
}

extern "C" int rcr_mf_decoder_has_readback(void* ctx) {
    return ctx && static_cast<Decoder*>(ctx)->hasReadback();
}

extern "C" void rcr_mf_decoder_free(void* ctx) {
    delete static_cast<Decoder*>(ctx);
}

extern "C" int rcr_mf_decoder_flush(void* ctx) {
    return ctx && static_cast<Decoder*>(ctx)->flush();
}

extern "C" void* rcr_mf_decoder_new_gpu(uint32_t width, uint32_t height, void* d3d11_device) {
    if (!width || !height || width > D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION
        || height > D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION) return nullptr;
    try {
        auto decoder = std::make_unique<Decoder>(width, height, true, static_cast<ID3D11Device*>(d3d11_device));
        return SUCCEEDED(decoder->start()) ? decoder.release() : nullptr;
    } catch (...) {
        return nullptr;
    }
}

static void* newAdvancedDecoder(uint32_t width, uint32_t height, void* device, VideoCodec codec,
                                bool gpuOutput = true) {
    if (!width || !height || width > D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION
        || height > D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION) return nullptr;
    try {
        auto decoder = std::make_unique<Decoder>(width, height, gpuOutput, static_cast<ID3D11Device*>(device), codec);
        return SUCCEEDED(decoder->start()) ? decoder.release() : nullptr;
    } catch (...) {
        return nullptr;
    }
}

extern "C" void* rcr_mf_decoder_new_hevc_gpu(uint32_t width, uint32_t height, void* device) {
    return newAdvancedDecoder(width, height, device, VideoCodec::Hevc);
}

extern "C" void* rcr_mf_decoder_new_av1_gpu(uint32_t width, uint32_t height, void* device) {
    return newAdvancedDecoder(width, height, device, VideoCodec::Av1);
}

extern "C" void* rcr_mf_decoder_new_hevc_readback(uint32_t width, uint32_t height) {
    return newAdvancedDecoder(width, height, nullptr, VideoCodec::Hevc, false);
}

extern "C" void* rcr_mf_decoder_new_av1_readback(uint32_t width, uint32_t height) {
    return newAdvancedDecoder(width, height, nullptr, VideoCodec::Av1, false);
}

static int probeAv1Frame(RcrMfDecoderProbe& diagnostic, bool gpuOutput) {
    // libaom AV1 Main 8-bit, 320x256, one red keyframe with its sequence header.
    constexpr BYTE key[] = {
        0x12, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x04, 0x3c, 0xff, 0xfc, 0xda, 0xf9,
        0x00, 0x40, 0x32, 0x21, 0x10, 0x00, 0x90, 0x00, 0x00, 0x00, 0xa0, 0x00, 0x20,
        0x01, 0xc5, 0x78, 0xa6, 0xff, 0x6d, 0x77, 0xe4, 0xdd, 0xa0, 0xf2, 0x10, 0x2d,
        0x8e, 0x2d, 0xd4, 0xbb, 0x93, 0xf5, 0x51, 0x9f, 0x80, 0x70, 0x10,
    };
    try {
        // This matches the default adapter selected by the probe's D3D11CreateDevice.
        ComPtr<IDXGIFactory1> factory;
        ComPtr<IDXGIAdapter1> adapter;
        DXGI_ADAPTER_DESC1 adapterDesc{};
        if (SUCCEEDED(CreateDXGIFactory1(IID_PPV_ARGS(&factory)))
            && SUCCEEDED(factory->EnumAdapters1(0, &adapter))
            && SUCCEEDED(adapter->GetDesc1(&adapterDesc))) {
            diagnostic.gpuVendor = adapterDesc.VendorId;
            diagnostic.gpuDevice = adapterDesc.DeviceId;
        }
        Decoder probe(320, 256, gpuOutput, nullptr, VideoCodec::Av1);
        const HRESULT startup = probe.start();
        if (FAILED(startup)) {
            diagnostic.nativeError = startup;
            return 0;
        }
        diagnostic.stage = 1;
        int64_t pts = -1;
        void* texture = nullptr;
        std::vector<BYTE> pixels(gpuOutput ? 0 : probe.outputBytes());
        const auto submit = [&](const BYTE* data, DWORD size) {
            return gpuOutput ? probe.pushGpu(data, size, 0, &texture, &pts)
                             : probe.push(data, size, 0, pixels.data(), 0, &pts);
        };
        int status = submit(key, sizeof(key));
        const auto deadline = Clock::now() + (gpuOutput ? std::chrono::milliseconds(250)
                                                        : compressedOutputWait);
        while ((status == NoOutput || status == ReadbackPending) && Clock::now() < deadline) {
            Sleep(1);
            status = submit(nullptr, 0);
        }
        if (texture) static_cast<ID3D11Texture2D*>(texture)->Release();
        if (status == FrameReady && pts == 0) {
            if (gpuOutput && texture) return 1;
            if (!gpuOutput && pixels[2] > 200 && pixels[1] < 24 && pixels[0] < 24) return 2;
        }
        if (status == NoOutput || status == ReadbackPending) return -1;
        diagnostic.nativeError = status < 0 ? status : E_UNEXPECTED;
        return 0;
    } catch (...) {
        diagnostic.nativeError = E_FAIL;
        return 0;
    }
}

extern "C" int rcr_mf_av1_decode_available(RcrMfDecoderProbe* diagnostic, bool forceReadback) {
    *diagnostic = {};
    if (forceReadback) return probeAv1Frame(*diagnostic, false);
    const int status = probeAv1Frame(*diagnostic, true);
    if (status > 0) return status;
    RcrMfDecoderProbe readback{};
    const int recovered = probeAv1Frame(readback, false);
    if (recovered > 0) {
        *diagnostic = readback;
        return recovered;
    }
    return status;
}

extern "C" int rcr_mf_hevc_decode_available() {
    std::unique_ptr<Decoder> probe(
        static_cast<Decoder*>(rcr_mf_decoder_new_hevc_gpu(1920, 1080, nullptr)));
    return probe ? 1 : 0;
}

extern "C" int rcr_mf_decoder_push_gpu(void* ctx, const uint8_t* data, size_t bytes,
                                       int64_t input_pts, void** texture, int64_t* output_pts) {
    if (!texture) return E_INVALIDARG;
    *texture = nullptr;
    if (!ctx || (data == nullptr) != (bytes == 0) || bytes > MAXDWORD || input_pts < 0
        || !output_pts) return E_INVALIDARG;
    try {
        return static_cast<Decoder*>(ctx)->pushGpu(data, static_cast<DWORD>(bytes), input_pts, texture, output_pts);
    } catch (...) {
        return E_FAIL;
    }
}
