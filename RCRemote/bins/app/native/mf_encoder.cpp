#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <dxgi1_2.h>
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
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <iterator>
#include <memory>
#include <mutex>
#include <thread>
#include <utility>
#include <vector>

#if defined(_M_X64) || (defined(_M_IX86_FP) && _M_IX86_FP >= 2)
#include <emmintrin.h>
#define RCR_MF_ENCODER_SSE2
#endif

namespace {
using Microsoft::WRL::ComPtr;
using Clock = std::chrono::steady_clock;
using namespace std::chrono_literals;

constexpr unsigned max_pending = 8;
constexpr HRESULT timed_out = HRESULT_FROM_WIN32(ERROR_TIMEOUT);
constexpr BYTE start_code[] = {0, 0, 0, 1};
constexpr LONGLONG no_pts = -1;

void check(HRESULT hr) {
    if (FAILED(hr)) throw hr;
}

enum class VideoCodec { H264, Hevc, Av1 };

struct Format {
    UINT32 width, height, fps, bitrate, nv12_bytes;
    VideoCodec codec;

    const GUID& subtype() const {
        if (codec == VideoCodec::Av1) return MFVideoFormat_AV1;
        return codec == VideoCodec::Hevc ? MFVideoFormat_HEVC : MFVideoFormat_H264;
    }

    LONGLONG time(uint64_t frame) const {
        return static_cast<LONGLONG>(frame * 10'000'000 / fps);
    }
};

#include "mf_encoder_texture.h"

// Limited-range BT.709. Average chroma over each 2x2 block before rounding.
#ifdef RCR_MF_ENCODER_SSE2
__m128i dot4(__m128i lo, __m128i hi, __m128i weights) {
    lo = _mm_madd_epi16(lo, weights);
    hi = _mm_madd_epi16(hi, weights);
    const auto even = _mm_shuffle_ps(_mm_castsi128_ps(lo), _mm_castsi128_ps(hi), _MM_SHUFFLE(2, 0, 2, 0));
    const auto odd = _mm_shuffle_ps(_mm_castsi128_ps(lo), _mm_castsi128_ps(hi), _MM_SHUFFLE(3, 1, 3, 1));
    return _mm_add_epi32(_mm_castps_si128(even), _mm_castps_si128(odd));
}

void convert_four(const BYTE* top, const BYTE* bottom, BYTE* y0, BYTE* y1, BYTE* uv) {
    const auto zero = _mm_setzero_si128();
    const auto t = _mm_loadu_si128(reinterpret_cast<const __m128i*>(top));
    const auto b = _mm_loadu_si128(reinterpret_cast<const __m128i*>(bottom));
    const auto t0 = _mm_unpacklo_epi8(t, zero);
    const auto t1 = _mm_unpackhi_epi8(t, zero);
    const auto b0 = _mm_unpacklo_epi8(b, zero);
    const auto b1 = _mm_unpackhi_epi8(b, zero);
    const auto y_weights = _mm_setr_epi16(16, 157, 47, 0, 16, 157, 47, 0);
    const auto y_bias = _mm_set1_epi32(16 * 256 + 128);
    const auto top_y = _mm_srli_epi32(_mm_add_epi32(dot4(t0, t1, y_weights), y_bias), 8);
    const auto bottom_y = _mm_srli_epi32(_mm_add_epi32(dot4(b0, b1, y_weights), y_bias), 8);
    const auto y = _mm_packus_epi16(_mm_packs_epi32(top_y, bottom_y), zero);
    _mm_storeu_si32(y0, y);
    _mm_storeu_si32(y1, _mm_srli_si128(y, 4));

    const auto vertical0 = _mm_add_epi16(t0, b0);
    const auto vertical1 = _mm_add_epi16(t1, b1);
    // Sum and duplicate each 2x2 BGRA block before applying U and V weights.
    // The channel sums fit in 16 bits, and dot4 produces U0, V0, U1, V1.
    const auto block0 = _mm_add_epi16(vertical0, _mm_shuffle_epi32(vertical0, _MM_SHUFFLE(1, 0, 3, 2)));
    const auto block1 = _mm_add_epi16(vertical1, _mm_shuffle_epi32(vertical1, _MM_SHUFFLE(1, 0, 3, 2)));
    const auto uv_weights = _mm_setr_epi16(112, -86, -26, 0, -10, -102, 112, 0);
    const auto chroma = _mm_srai_epi32(_mm_add_epi32(dot4(block0, block1, uv_weights),
                                                     _mm_set1_epi32(128 * 1024 + 512)), 10);
    _mm_storeu_si32(uv, _mm_packus_epi16(_mm_packs_epi32(chroma, zero), zero));
}
#endif

void bgra_to_nv12(const Format& f, const BYTE* src, size_t stride, BYTE* dst, size_t pitch) {
    BYTE* uv = dst + pitch * f.height;
    for (UINT32 y = 0; y < f.height; y += 2) {
        const BYTE* top = src + stride * y;
        const BYTE* bottom = top + stride;
        BYTE* y0 = dst + pitch * y;
        BYTE* y1 = y0 + pitch;
        BYTE* chroma = uv + pitch * (y / 2);
        UINT32 x = 0;
#ifdef RCR_MF_ENCODER_SSE2
        for (; x + 4 <= f.width; x += 4) {
            convert_four(top + size_t(x) * 4, bottom + size_t(x) * 4, y0 + x, y1 + x, chroma + x);
        }
#endif
        for (; x < f.width; x += 2) {
            int b = 0, g = 0, r = 0;
            for (UINT32 i = x; i < x + 2; ++i) {
                const BYTE* t = top + size_t(i) * 4;
                const BYTE* s = bottom + size_t(i) * 4;
                y0[i] = static_cast<BYTE>((16 * t[0] + 157 * t[1] + 47 * t[2] + 16 * 256 + 128) >> 8);
                y1[i] = static_cast<BYTE>((16 * s[0] + 157 * s[1] + 47 * s[2] + 16 * 256 + 128) >> 8);
                b += t[0] + s[0];
                g += t[1] + s[1];
                r += t[2] + s[2];
            }
            chroma[x] = static_cast<BYTE>((112 * b - 86 * g - 26 * r + 128 * 1024 + 512) >> 10);
            chroma[x + 1] = static_cast<BYTE>((-10 * b - 102 * g + 112 * r + 128 * 1024 + 512) >> 10);
        }
    }
}

struct BufferLock {
    IMFMediaBuffer* buffer;
    BYTE* bytes = nullptr;
    DWORD length = 0;

    explicit BufferLock(IMFMediaBuffer* b) : buffer(b) { check(b->Lock(&bytes, nullptr, &length)); }
    ~BufferLock() { buffer->Unlock(); }
};

struct NalStart {
    const BYTE* prefix;
    const BYTE* payload;
};

NalStart find_start(const BYTE* begin, const BYTE* end) {
    unsigned zeros = 0;
    for (auto p = begin; p != end; ++p) {
        if (*p == 1 && zeros >= 2) return {p - zeros, p + 1};
        zeros = *p == 0 ? zeros + 1 : 0;
    }
    return {end, end};
}

template <typename Visit>
bool visit_annex_b(const BYTE* begin, const BYTE* end, Visit visit) {
    auto nal = find_start(begin, end);
    if (nal.prefix != begin || nal.payload == end) return false;
    do {
        auto next = find_start(nal.payload, end);
        if (next.prefix <= nal.payload) return false;
        visit(nal.payload, next.prefix);
        nal = next;
    } while (nal.prefix != end);
    return true;
}

template <typename Visit>
bool visit_lengths(const BYTE* begin, const BYTE* end, unsigned length_bytes, Visit visit) {
    while (begin != end) {
        if (size_t(end - begin) < length_bytes) return false;
        size_t size = 0;
        for (unsigned i = 0; i < length_bytes; ++i) size = (size << 8) | *begin++;
        if (!size || size > size_t(end - begin) || (*begin & 0x80) || !(*begin & 0x1f)) return false;
        visit(begin, begin + size);
        begin += size;
    }
    return true;
}

void append_nal(std::vector<BYTE>& bytes, const BYTE* begin, const BYTE* end) {
    bytes.insert(bytes.end(), std::begin(start_code), std::end(start_code));
    bytes.insert(bytes.end(), begin, end);
}

struct Packet {
    std::vector<BYTE> bytes;
    bool idr = false;
    LONGLONG pts = no_pts;
};

class H264 {
public:
    void read_header(IMFMediaType* type, bool replace = true) {
        UINT32 size = 0;
        if (FAILED(type->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &size)) || !size) return;
        std::vector<BYTE> header(size);
        if (FAILED(type->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, header.data(), size, nullptr))) return;
        auto store = [this, replace](const BYTE* b, const BYTE* e) { cache(b, e, replace); };
        const BYTE* p = header.data();
        const BYTE* end = p + size;
        if (visit_annex_b(p, end, store) || size < 7 || *p != 1) return;

        // AVCDecoderConfigurationRecord uses two-byte lengths for its parameter sets.
        length_bytes_ = (p[4] & 3) + 1;
        unsigned count = p[5] & 31;
        p += 6;
        for (int group = 0; group < 2; ++group) {
            for (unsigned i = 0; i < count; ++i) {
                if (end - p < 2) return;
                size_t bytes = p[0] * 256u + p[1];
                p += 2;
                if (!bytes || bytes > size_t(end - p)) return;
                store(p, p + bytes);
                p += bytes;
            }
            if (p == end) return;
            count = *p++;
        }
    }

    Packet normalize(const BYTE* begin, size_t size, IMFTransform* mft, DWORD stream) {
        Packet packet;
        packet.bytes.reserve(size);
        bool vcl = false, has_sps = false, has_pps = false;
        size_t after_aud = 0;
        auto visit = [&](const BYTE* b, const BYTE* e) {
            const BYTE type = *b & 0x1f;
            if (!vcl) {
                cache(b, e);
                has_sps |= type == 7;
                has_pps |= type == 8;
            }
            const bool leading_aud = packet.bytes.empty() && type == 9;
            append_nal(packet.bytes, b, e);
            if (leading_aud) after_aud = packet.bytes.size();
            vcl |= type >= 1 && type <= 5;
            packet.idr |= type == 5;
        };

        const auto end = begin + size;
        auto ignore = [](const BYTE*, const BYTE*) {};
        if (length_bytes_ && visit_lengths(begin, end, length_bytes_, ignore)) {
            visit_lengths(begin, end, length_bytes_, visit);
        } else if (!visit_annex_b(begin, end, visit)) {
            if (!packet.bytes.empty() || !visit_lengths(begin, end, 4, ignore)) check(MF_E_INVALID_STREAM_DATA);
            visit_lengths(begin, end, 4, visit);
        }

        if (!vcl) return {};
        if (packet.idr && !(has_sps && has_pps)) {
            if (sps_.empty() || pps_.empty()) {
                ComPtr<IMFMediaType> current;
                if (SUCCEEDED(mft->GetOutputCurrentType(stream, &current))) read_header(current.Get(), false);
            }
            if (sps_.empty() || pps_.empty()) check(MF_E_INVALID_STREAM_DATA);
            std::vector<BYTE> prefix;
            append_nal(prefix, sps_.data(), sps_.data() + sps_.size());
            append_nal(prefix, pps_.data(), pps_.data() + pps_.size());
            packet.bytes.insert(packet.bytes.begin() + after_aud, prefix.begin(), prefix.end());
        }
        return packet;
    }

private:
    void cache(const BYTE* b, const BYTE* e, bool replace = true) {
        const BYTE type = *b & 0x1f;
        if (type == 7 && (replace || sps_.empty())) sps_.assign(b, e);
        if (type == 8 && (replace || pps_.empty())) pps_.assign(b, e);
    }

    std::vector<BYTE> sps_, pps_;
    unsigned length_bytes_ = 0;
};

#include "mf_encoder_hevc.h"
#include "mf_av1.h"

struct Activations {
    IMFActivate** entries = nullptr;
    UINT32 count = 0;

    ~Activations() {
        for (UINT32 i = 0; i < count; ++i) entries[i]->Release();
        CoTaskMemFree(entries);
    }
};

struct GpuInput {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<IMFDXGIDeviceManager> manager;
    ComPtr<IMFVideoSampleAllocatorEx> pool;
    ComPtr<ID3D11Texture2D> upload;

    void open(IDXGIAdapter1* adapter) {
        check(D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, nullptr, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                nullptr, 0, D3D11_SDK_VERSION, &device, nullptr, &context));
        ComPtr<ID3D11Multithread> multithread;
        check(context.As(&multithread));
        multithread->SetMultithreadProtected(TRUE);
        UINT token = 0;
        check(MFCreateDXGIDeviceManager(&token, &manager));
        check(manager->ResetDevice(device.Get(), token));
    }

    void initialize_pool(const Format& f, IMFMediaType* raw) {
        check(MFCreateVideoSampleAllocatorEx(IID_PPV_ARGS(&pool)));
        check(pool->SetDirectXManager(manager.Get()));
        ComPtr<IMFAttributes> options;
        check(MFCreateAttributes(&options, 2));
        check(options->SetUINT32(MF_SA_D3D11_USAGE, D3D11_USAGE_DEFAULT));
        check(options->SetUINT32(MF_SA_D3D11_BINDFLAGS, 0));
        check(pool->InitializeSampleAllocatorEx(2, 6, options.Get(), raw));

        D3D11_TEXTURE2D_DESC staging{};
        staging.Width = f.width;
        staging.Height = f.height;
        staging.MipLevels = staging.ArraySize = staging.SampleDesc.Count = 1;
        staging.Format = DXGI_FORMAT_NV12;
        staging.Usage = D3D11_USAGE_STAGING;
        staging.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
        check(device->CreateTexture2D(&staging, nullptr, &upload));
    }

    bool prepare(const Format& f, const BYTE* bgra, UINT32 stride, ComPtr<IMFSample>& sample) {
        HRESULT hr = pool->AllocateSample(&sample);
        if (hr == MF_E_SAMPLEALLOCATOR_EMPTY) return false;
        check(hr);
        ComPtr<IMFMediaBuffer> buffer;
        ComPtr<IMFDXGIBuffer> dxgi;
        ComPtr<IMF2DBuffer> two_d;
        ComPtr<ID3D11Texture2D> texture;
        UINT subresource = 0;
        DWORD length = 0;
        check(sample->GetBufferByIndex(0, &buffer));
        check(buffer.As(&dxgi));
        check(buffer.As(&two_d));
        check(dxgi->GetResource(IID_PPV_ARGS(&texture)));
        check(dxgi->GetSubresourceIndex(&subresource));
        check(two_d->GetContiguousLength(&length));
        check(buffer->SetCurrentLength(length));

        D3D11_MAPPED_SUBRESOURCE mapped{};
        hr = context->Map(upload.Get(), 0, D3D11_MAP_WRITE, D3D11_MAP_FLAG_DO_NOT_WAIT, &mapped);
        if (hr == DXGI_ERROR_WAS_STILL_DRAWING) {
            sample.Reset();
            return false;
        }
        check(hr);
        if (mapped.RowPitch >= f.width) {
            bgra_to_nv12(f, bgra, stride, static_cast<BYTE*>(mapped.pData), mapped.RowPitch);
        }
        context->Unmap(upload.Get(), 0);
        if (mapped.RowPitch < f.width) check(E_UNEXPECTED);
        context->CopySubresourceRegion(texture.Get(), subresource, 0, 0, 0, upload.Get(), 0, nullptr);
        return true;
    }
};

ComPtr<IMFMediaType> media_type(const Format& f, const GUID& subtype) {
    ComPtr<IMFMediaType> type;
    check(MFCreateMediaType(&type));
    check(type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video));
    check(type->SetGUID(MF_MT_SUBTYPE, subtype));
    check(MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, f.width, f.height));
    check(MFSetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, f.fps, 1));
    check(MFSetAttributeRatio(type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1));
    check(type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive));
    check(type->SetUINT32(MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709));
    check(type->SetUINT32(MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709));
    check(type->SetUINT32(MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709));
    check(type->SetUINT32(MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235));
    return type;
}

class Transform {
public:
    explicit Transform(const Format& f) : format_(f) {}
    ~Transform() {
        if (streaming_) {
            mft_->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            mft_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
        if (activation_) activation_->ShutdownObject();
        // Release the transform's sample references before destroying its allocator and device.
        codec_.Reset();
        events_.Reset();
        mft_.Reset();
    }

    void open(IMFActivate* activation, IDXGIAdapter1* adapter) {
        activation_ = activation;
        check(activation_->ActivateObject(IID_PPV_ARGS(&mft_)));
        ComPtr<IMFAttributes> attrs;
        check(mft_->GetAttributes(&attrs));
        if (!MFGetAttributeUINT32(attrs.Get(), MF_TRANSFORM_ASYNC, FALSE)) check(MF_E_INVALIDREQUEST);
        check(attrs->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE));
        check(mft_.As(&events_));
        attrs->SetUINT32(MF_LOW_LATENCY, TRUE);

        DWORD inputs = 0, outputs = 0;
        check(mft_->GetStreamCount(&inputs, &outputs));
        if (inputs != 1 || outputs != 1) check(MF_E_INVALIDSTREAMNUMBER);
        HRESULT ids = mft_->GetStreamIDs(1, &input_, 1, &output_);
        if (ids != E_NOTIMPL) check(ids);
        if (adapter) {
            if (!MFGetAttributeUINT32(attrs.Get(), MF_SA_D3D11_AWARE, FALSE)) check(MF_E_INVALIDREQUEST);
            gpu_.open(adapter);
            check(mft_->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, reinterpret_cast<ULONG_PTR>(gpu_.manager.Get())));
        }

        check(mft_.As(&codec_));
        set_u32(CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR);
        set_u32(CODECAPI_AVEncCommonMeanBitRate, format_.bitrate);
        set_u32(CODECAPI_AVEncMPVGOPSize, format_.fps);
        const bool set_no_b_frames = SUCCEEDED(set_u32(CODECAPI_AVEncMPVDefaultBPictureCount, 0));
        VARIANT enabled{};
        enabled.vt = VT_BOOL;
        enabled.boolVal = VARIANT_TRUE;
        codec_->SetValue(&CODECAPI_AVLowLatencyMode, &enabled);
        codec_->SetValue(&CODECAPI_AVEncCommonLowLatency, &enabled);
        set_u32(CODECAPI_AVEncCommonQualityVsSpeed, 0);

        auto compressed = media_type(format_, format_.subtype());
        check(compressed->SetUINT32(MF_MT_AVG_BITRATE, format_.bitrate));
        if (format_.codec == VideoCodec::Av1) {
            check(compressed->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncAV1VProfile_Main_420_8));
            check(mft_->SetOutputType(output_, compressed.Get(), 0));
        } else if (format_.codec == VideoCodec::Hevc) {
            check(compressed->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8));
            check(mft_->SetOutputType(output_, compressed.Get(), 0));
        } else {
            HRESULT high_profile = E_FAIL;
            if (set_no_b_frames) {
                check(compressed->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High));
                high_profile = mft_->SetOutputType(output_, compressed.Get(), 0);
            }
            if (FAILED(high_profile)) {
                check(compressed->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base));
                check(mft_->SetOutputType(output_, compressed.Get(), 0));
            }
        }
        auto raw = media_type(format_, MFVideoFormat_NV12);
        check(raw->SetUINT32(MF_MT_DEFAULT_STRIDE, format_.width));
        check(raw->SetUINT32(MF_MT_SAMPLE_SIZE, format_.nv12_bytes));
        check(raw->SetUINT32(MF_MT_FIXED_SIZE_SAMPLES, TRUE));
        check(mft_->SetInputType(input_, raw.Get(), 0));
        if (adapter) {
            gpu_.initialize_pool(format_, raw.Get());
            raw_ = raw;
        }
        refresh_output();
        check(mft_->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0));
        streaming_ = true;
        check(mft_->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0));
        timer_.handle = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                                               TIMER_MODIFY_STATE | SYNCHRONIZE);
    }

    int set_bitrate(UINT32 bitrate) {
        if (bitrate == format_.bitrate) return 1;
        if (set_u32(CODECAPI_AVEncCommonMeanBitRate, bitrate) != S_OK) return 0;
        format_.bitrate = bitrate;
        return 1;
    }

    int push(const BYTE* bgra, UINT32 stride, ID3D11Texture2D* texture,
             bool force_idr, LONGLONG& input_pts) {
        delivered_ = {};
        if (texture && !raw_) return texture_fallback;
        ComPtr<IMFSample> sample;
        const auto input_deadline = Clock::now() + 60ms;
        while (true) {
            if (in_flight_count_ < in_flight_.size() && input_credits_) {
                if (!texture) {
                    if (prepare_input(bgra, stride, sample)) break;
                } else {
                    try {
                        if (!texture_input_) {
                            texture_input_ = std::make_unique<TextureInput>(
                                gpu_.device.Get(), gpu_.context.Get(), gpu_.manager.Get(), raw_.Get(), format_);
                        }
                        if (texture_input_->prepare(gpu_.device.Get(), gpu_.context.Get(),
                                                    format_, texture, sample)) break;
                    } catch (...) {
                        return texture_fallback;
                    }
                }
            }
            if (Clock::now() >= input_deadline) {
                if (texture) return texture_fallback;
                check(timed_out);
            }
            if (!poll_event()) pause_polling();
        }

        const LONGLONG pts = format_.time(frame_);
        check(sample->SetSampleTime(pts));
        check(sample->SetSampleDuration(format_.time(frame_ + 1) - pts));
        if (force_idr) check(set_u32(CODECAPI_AVEncVideoForceKeyFrame, 1));
        const HRESULT submitted = mft_->ProcessInput(input_, sample.Get(), 0);
        if (texture && FAILED(submitted)) return texture_fallback;
        check(submitted);
        sample.Reset();
        --input_credits_;
        in_flight_[in_flight_count_++] = pts;
        input_pts = pts;
        ++frame_;

        const auto output_wait = std::clamp(1000ms / format_.fps, 4ms, 25ms);
        const auto output_deadline = Clock::now() + output_wait;
        while (pending_.empty() && Clock::now() < output_deadline) {
            if (!poll_event()) pause_polling();
        }
        if (pending_.empty()) return 0;
        delivered_ = std::move(pending_.front());
        pending_.pop_front();
        return 1;
    }

    const Packet& delivered() const { return delivered_; }

private:
    struct Timer {
        HANDLE handle = nullptr;
        ~Timer() { if (handle) CloseHandle(handle); }
    };

    HRESULT set_u32(const GUID& id, ULONG value) {
        VARIANT setting{};
        setting.vt = VT_UI4;
        setting.ulVal = value;
        return codec_->SetValue(&id, &setting);
    }

    void pause_polling() {
        LARGE_INTEGER due{};
        due.QuadPart = -10'000;  // Relative 1 ms, in 100 ns units.
        if (timer_.handle && SetWaitableTimer(timer_.handle, &due, 0, nullptr, nullptr, FALSE)) {
            WaitForSingleObject(timer_.handle, 2);
        } else {
            Sleep(1);
        }
    }

    bool prepare_input(const BYTE* bgra, UINT32 stride, ComPtr<IMFSample>& sample) {
        if (gpu_.pool) return gpu_.prepare(format_, bgra, stride, sample);
        ComPtr<IMFMediaBuffer> buffer;
        check(MFCreateMemoryBuffer(format_.nv12_bytes, &buffer));
        {
            BufferLock lock(buffer.Get());
            bgra_to_nv12(format_, bgra, stride, lock.bytes, format_.width);
        }
        check(buffer->SetCurrentLength(format_.nv12_bytes));
        check(MFCreateSample(&sample));
        check(sample->AddBuffer(buffer.Get()));
        return true;
    }

    bool poll_event() {
        ComPtr<IMFMediaEvent> event;
        HRESULT hr = events_->GetEvent(MF_EVENT_FLAG_NO_WAIT, &event);
        if (hr == MF_E_NO_EVENTS_AVAILABLE) return false;
        check(hr);
        HRESULT status = S_OK;
        check(event->GetStatus(&status));
        check(status);
        MediaEventType type{};
        check(event->GetType(&type));
        if (type == METransformNeedInput) ++input_credits_;
        if (type == METransformHaveOutput) take_output();
        return true;
    }

    void refresh_output() {
        check(mft_->GetOutputStreamInfo(output_, &output_info_));
        ComPtr<IMFMediaType> current;
        check(mft_->GetOutputCurrentType(output_, &current));
        if (format_.codec == VideoCodec::Hevc) hevc_.read_header(current.Get());
        if (format_.codec == VideoCodec::Av1) {
            UINT32 size = 0;
            if (SUCCEEDED(current->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &size)) && size && size <= 65536) {
                std::vector<BYTE> header(size);
                if (SUCCEEDED(current->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, header.data(), size, nullptr))) {
                    // Some MFTs provide an AV1CodecConfigurationRecord before the config OBUs.
                    const size_t offset = size > 4 && header[0] == 0x81 ? 4 : 0;
                    Av1Obus config{};
                    if (inspectAv1(header.data() + offset, size - offset, false, config) && config.sequence) {
                        av1_sequence_.assign(config.sequence, config.sequence + config.sequenceBytes);
                        av1_sequence_reduced_ = config.reduced;
                    }
                }
            }
        }
        else h264_.read_header(current.Get());
    }

    void take_output() {
        MFT_OUTPUT_DATA_BUFFER output{};
        output.dwStreamID = output_;
        ComPtr<IMFSample> sample;
        if (!(output_info_.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))) {
            ComPtr<IMFMediaBuffer> buffer;
            const DWORD alignment_mask = output_info_.cbAlignment ? output_info_.cbAlignment - 1 : 0;
            check(MFCreateAlignedMemoryBuffer(output_info_.cbSize, alignment_mask, &buffer));
            check(MFCreateSample(&sample));
            check(sample->AddBuffer(buffer.Get()));
            output.pSample = sample.Get();
        }
        DWORD flags = 0;
        HRESULT hr = mft_->ProcessOutput(0, 1, &output, &flags);
        if (output.pEvents) output.pEvents->Release();
        if (output.pSample != sample.Get()) sample.Attach(output.pSample);
        if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) return;
        check(hr);
        if (!sample || (output.dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE) == MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE) return;

        ComPtr<IMFMediaBuffer> buffer;
        check(sample->ConvertToContiguousBuffer(&buffer));
        BufferLock lock(buffer.Get());
        if (!lock.length) return;
        Packet packet;
        if (format_.codec == VideoCodec::Av1) {
            Av1Obus obus{};
            check(inspectAv1(lock.bytes, lock.length, av1_sequence_reduced_, obus)
                ? S_OK : MF_E_INVALID_STREAM_DATA);
            if (obus.sequence) {
                av1_sequence_.assign(obus.sequence, obus.sequence + obus.sequenceBytes);
                av1_sequence_reduced_ = obus.reduced;
            }
            if (!obus.frame) return;
            if (obus.key && av1_sequence_.empty()) check(MF_E_INVALID_STREAM_DATA);
            packet.idr = obus.key;
            // Keep the temporal delimiter first when repeating the sequence header.
            const BYTE* bytes = lock.bytes;
            const BYTE* prefix = bytes + obus.delimiterBytes;
            packet.bytes.assign(bytes, prefix);
            if (packet.idr && !obus.sequence)
                packet.bytes.insert(packet.bytes.end(), av1_sequence_.begin(), av1_sequence_.end());
            packet.bytes.insert(packet.bytes.end(), prefix, bytes + lock.length);
        } else if (format_.codec == VideoCodec::Hevc) {
            packet = hevc_.normalize(lock.bytes, lock.length, mft_.Get(), output_);
        } else {
            packet = h264_.normalize(lock.bytes, lock.length, mft_.Get(), output_);
        }
        if (packet.bytes.empty()) return;
        check(sample->GetSampleTime(&packet.pts));
        auto end = in_flight_.begin() + in_flight_count_;
        const auto match = std::find(in_flight_.begin(), end, packet.pts);
        if (match == end || pending_.size() >= max_pending) check(MF_E_INVALID_STREAM_DATA);
        // Retire the input identified by the transform, even if it returned out of order.
        *match = in_flight_[--in_flight_count_];
        pending_.push_back(std::move(packet));
    }

    Format format_;
    GpuInput gpu_;
    ComPtr<IMFMediaType> raw_;
    std::unique_ptr<TextureInput> texture_input_;
    ComPtr<IMFActivate> activation_;
    ComPtr<IMFTransform> mft_;
    ComPtr<IMFMediaEventGenerator> events_;
    ComPtr<ICodecAPI> codec_;
    MFT_OUTPUT_STREAM_INFO output_info_{};
    Timer timer_;
    DWORD input_ = 0, output_ = 0;
    uint64_t frame_ = 0;
    unsigned input_credits_ = 0, in_flight_count_ = 0;
    bool streaming_ = false;
    H264 h264_;
    Hevc hevc_;
    std::vector<BYTE> av1_sequence_;
    bool av1_sequence_reduced_ = false;
    std::array<LONGLONG, max_pending> in_flight_{};
    std::deque<Packet> pending_;
    Packet delivered_;
};

std::unique_ptr<Transform> try_encoders(const Format& f, const LUID* luid, IDXGIAdapter1* adapter,
                                        HRESULT& failure) {
    const MFT_REGISTER_TYPE_INFO input{MFMediaType_Video, MFVideoFormat_NV12};
    const MFT_REGISTER_TYPE_INFO output{MFMediaType_Video, f.subtype()};
    constexpr UINT32 flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    Activations matches;
    if (luid) {
        ComPtr<IMFAttributes> attrs;
        check(MFCreateAttributes(&attrs, 1));
        check(attrs->SetBlob(MFT_ENUM_ADAPTER_LUID, reinterpret_cast<const BYTE*>(luid), sizeof(*luid)));
        HRESULT hr = MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, &input, &output, attrs.Get(),
                              &matches.entries, &matches.count);
        if (FAILED(hr)) { failure = hr; return {}; }
    } else {
        HRESULT hr = MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, &input, &output,
                               &matches.entries, &matches.count);
        if (FAILED(hr)) { failure = hr; return {}; }
    }
    for (UINT32 i = 0; i < matches.count; ++i) {
        try {
            auto encoder = std::make_unique<Transform>(f);
            encoder->open(matches.entries[i], adapter);
            return encoder;
        } catch (HRESULT hr) {
            // An adapter can expose multiple MFTs with different format support.
            failure = hr;
        }
    }
    return {};
}

std::unique_ptr<Transform> open_encoder(const Format& f, HRESULT& failure) {
    ComPtr<IDXGIFactory1> factory;
    if (SUCCEEDED(CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) {
        for (UINT i = 0;; ++i) {
            ComPtr<IDXGIAdapter1> adapter;
            if (FAILED(factory->EnumAdapters1(i, &adapter))) break;
            DXGI_ADAPTER_DESC1 desc{};
            if (FAILED(adapter->GetDesc1(&desc)) || (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE)) continue;
            if (auto encoder = try_encoders(f, &desc.AdapterLuid, adapter.Get(), failure)) return encoder;
        }
    }
    return try_encoders(f, nullptr, nullptr, failure);
}

struct ComRuntime {
    ComRuntime() { check(CoInitializeEx(nullptr, COINIT_MULTITHREADED)); }
    ~ComRuntime() { CoUninitialize(); }
};

struct MfRuntime {
    MfRuntime() { check(MFStartup(MF_VERSION, MFSTARTUP_LITE)); }
    ~MfRuntime() { MFShutdown(); }
};

struct Request {
    const BYTE* bgra = nullptr;
    UINT32 stride = 0;
    bool force_idr = false;
    UINT32 bitrate = 0;
    int status = 0;
    LONGLONG input_pts = no_pts;
    const Packet* packet = nullptr;
    ID3D11Texture2D* texture = nullptr;
};

// The worker owns the COM apartment and all MF/D3D objects. The C caller waits
// for each request, so its BGRA buffer can be converted without a handoff copy.
class Encoder {
public:
    explicit Encoder(Format format) : format_(format), worker_([this] { run(); }) {}
    ~Encoder() {
        {
            std::lock_guard<std::mutex> lock(mutex_);
            stop_ = true;
        }
        cv_.notify_one();
        worker_.join();
    }

    HRESULT startup_status() {
        std::unique_lock<std::mutex> lock(mutex_);
        cv_.wait(lock, [this] { return started_; });
        return startup_status_;
    }

    bool valid_input(size_t length, UINT32 stride) const {
        const size_t row = size_t(format_.width) * 4;
        return stride >= row && length >= row && (length - row) / stride >= format_.height - 1;
    }

    void submit(Request& request) {
        std::unique_lock<std::mutex> lock(mutex_);
        if (!ready_) {
            request.status = E_FAIL;
            return;
        }
        request_ = &request;
        cv_.notify_one();
        cv_.wait(lock, [this] { return request_ == nullptr; });
    }

private:
    void signal_started(HRESULT status) {
        std::lock_guard<std::mutex> lock(mutex_);
        startup_status_ = status;
        ready_ = SUCCEEDED(status);
        started_ = true;
        cv_.notify_one();
    }

    void run() {
        try {
            ComRuntime com;
            MfRuntime mf;
            HRESULT failure_status = HRESULT_FROM_WIN32(ERROR_NOT_FOUND);
            auto encoder = open_encoder(format_, failure_status);
            signal_started(encoder ? S_OK : failure_status);
            if (!encoder) return;

            int failure = 0;
            std::unique_lock<std::mutex> lock(mutex_);
            while (true) {
                cv_.wait(lock, [this] { return stop_ || request_; });
                if (stop_) return;
                auto& request = *request_;
                lock.unlock();
                if (!failure) {
                    try {
                        if (request.bitrate) {
                            request.status = encoder->set_bitrate(request.bitrate);
                        } else {
                            request.status = encoder->push(request.bgra, request.stride, request.texture, request.force_idr,
                                                           request.input_pts);
                            if (request.status == 1) request.packet = &encoder->delivered();
                        }
                    } catch (HRESULT hr) {
                        failure = hr;
                    } catch (const std::bad_alloc&) {
                        failure = E_OUTOFMEMORY;
                    } catch (...) {
                        failure = E_FAIL;
                    }
                }
                if (failure) request.status = failure;
                lock.lock();
                request_ = nullptr;
                cv_.notify_one();
            }
        } catch (HRESULT hr) {
            fail_startup(hr);
        } catch (const std::bad_alloc&) {
            fail_startup(E_OUTOFMEMORY);
        } catch (...) {
            fail_startup(E_FAIL);
        }
    }

    void fail_startup(HRESULT status) {
        std::lock_guard<std::mutex> lock(mutex_);
        ready_ = false;
        startup_status_ = status;
        started_ = true;
        if (request_) {
            request_->status = status;
            request_ = nullptr;
        }
        cv_.notify_one();
    }

    Format format_;
    std::mutex mutex_;
    std::condition_variable cv_;
    Request* request_ = nullptr;
    HRESULT startup_status_ = E_FAIL;
    bool started_ = false, ready_ = false, stop_ = false;
    std::thread worker_;
};
void* new_encoder(VideoCodec codec, uint32_t width, uint32_t height, uint32_t fps,
                  uint32_t bitrate_kbps, int32_t* status) noexcept {
    if (status) *status = E_INVALIDARG;
    const uint64_t pixels = uint64_t{width} * height;
    if (!width || !height || ((width | height) & 1) || !fps || fps > 10'000'000 ||
        !bitrate_kbps || bitrate_kbps > UINT32_MAX / 1000 || width > UINT32_MAX / 4 ||
        pixels > uint64_t{UINT32_MAX} * 2 / 3) return nullptr;
    try {
        auto encoder = std::make_unique<Encoder>(Format{width, height, fps, bitrate_kbps * 1000,
                                                        static_cast<UINT32>(pixels * 3 / 2), codec});
        HRESULT hr = encoder->startup_status();
        if (status) *status = hr;
        return SUCCEEDED(hr) ? encoder.release() : nullptr;
    } catch (const std::bad_alloc&) {
        if (status) *status = E_OUTOFMEMORY;
    } catch (...) {
        if (status) *status = E_FAIL;
    }
    return nullptr;
}

}  // namespace

extern "C" void* rcr_mf_encoder_new_v2(uint32_t width, uint32_t height, uint32_t fps,
                                      uint32_t bitrate_kbps, int32_t* status) noexcept {
    return new_encoder(VideoCodec::H264, width, height, fps, bitrate_kbps, status);
}

extern "C" void* rcr_mf_encoder_new_hevc(uint32_t width, uint32_t height, uint32_t fps,
                                        uint32_t bitrate_kbps, int32_t* status) noexcept {
    return new_encoder(VideoCodec::Hevc, width, height, fps, bitrate_kbps, status);
}

extern "C" void* rcr_mf_encoder_new_av1(uint32_t width, uint32_t height, uint32_t fps,
                                       uint32_t bitrate_kbps, int32_t* status) noexcept {
    return new_encoder(VideoCodec::Av1, width, height, fps, bitrate_kbps, status);
}

extern "C" int rcr_mf_av1_encode_available() noexcept {
    constexpr uint32_t width = 1280, height = 720, fps = 30;
    try {
        std::unique_ptr<Encoder> encoder(static_cast<Encoder*>(
            rcr_mf_encoder_new_av1(width, height, fps, 3000, nullptr)));
        if (!encoder) return 0;
        std::vector<BYTE> bgra(size_t(width) * height * 4, 0x80);
        for (unsigned i = 0; i < 16; ++i) {
            Request request{bgra.data(), width * 4, i == 0};
            encoder->submit(request);
            if (request.status < 0) return 0;
            if (request.packet && request.packet->idr) return 1;
        }
    } catch (...) {
        return 0;
    }
    return 0;
}

// Enumeration is a capability hint. The constructor validates the requested
// profile, dimensions and input mode against a concrete hardware transform.
extern "C" int rcr_mf_hevc_encode_available() noexcept {
    int available = 0;
    try {
        // The caller may be running in an STA. Keep the probe on its own MTA.
        std::thread worker([&available] {
            try {
                ComRuntime com;
                MfRuntime mf;
                const MFT_REGISTER_TYPE_INFO input{MFMediaType_Video, MFVideoFormat_NV12};
                const MFT_REGISTER_TYPE_INFO output{MFMediaType_Video, MFVideoFormat_HEVC};
                constexpr UINT32 flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
                Activations matches;
                available = SUCCEEDED(MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, &input, &output,
                                                &matches.entries, &matches.count)) && matches.count != 0;
            } catch (...) {
                available = 0;
            }
        });
        worker.join();
    } catch (...) {
        return 0;
    }
    return available;
}

// Serialize calls for each handle, including free. Status 1 applies the CBR
// target on the running transform, status 0 requests a rebuild, and a negative
// HRESULT indicates an invalid argument or a failed encoder.
extern "C" int rcr_mf_encoder_set_bitrate(void* ctx, uint32_t kbps) noexcept {
    auto* encoder = static_cast<Encoder*>(ctx);
    if (!encoder || !kbps || kbps > UINT32_MAX / 1000) return E_INVALIDARG;
    try {
        Request request;
        request.bitrate = kbps * 1000;
        encoder->submit(request);
        return request.status;
    } catch (...) {
        return E_FAIL;
    }
}

// Status 0 or 1 consumes the frame and reports its input PTS in 100 ns units.
// Status 1 borrows one access unit until the next push or free and reports
// its transform-provided output PTS in the same units. Unset PTS is -1.
// H.264 and HEVC use Annex B. AV1 uses one low-overhead OBU temporal unit.
extern "C" int rcr_mf_encoder_push(void* ctx, const uint8_t* bgra, size_t bgra_len,
                                   uint32_t stride, int force_idr, const uint8_t** data,
                                   size_t* len, int* is_idr, int64_t* input_pts, int64_t* output_pts) noexcept {
    if (data) *data = nullptr;
    if (len) *len = 0;
    if (is_idr) *is_idr = 0;
    if (input_pts) *input_pts = no_pts;
    if (output_pts) *output_pts = no_pts;
    auto* encoder = static_cast<Encoder*>(ctx);
    if (!encoder || !bgra || !data || !len || !is_idr || !input_pts || !output_pts ||
        !encoder->valid_input(bgra_len, stride)) {
        return E_INVALIDARG;
    }
    try {
        Request request{bgra, stride, force_idr != 0};
        encoder->submit(request);
        if (request.status >= 0) *input_pts = request.input_pts;
        if (request.status == 1) {
            *data = request.packet->bytes.data();
            *len = request.packet->bytes.size();
            *is_idr = request.packet->idr;
            *output_pts = request.packet->pts;
        }
        return request.status;
    } catch (...) {
        return E_FAIL;
    }
}

// As with BGRA push, serialize calls per encoder. Submit subresource zero
// after issuing all producer work for the frame. The worker borrows the
// source through this call and enables immediate-context multithread protection.
// -10 means the texture was not accepted and may be retried as CPU BGRA.
extern "C" int rcr_mf_encoder_push_texture(void* ctx, void* texture, int force_idr,
                                           const uint8_t** data, size_t* len, int* is_idr,
                                           int64_t* input_pts, int64_t* output_pts) noexcept {
    if (data) *data = nullptr;
    if (len) *len = 0;
    if (is_idr) *is_idr = 0;
    if (input_pts) *input_pts = no_pts;
    if (output_pts) *output_pts = no_pts;
    auto* encoder = static_cast<Encoder*>(ctx);
    if (!encoder || !data || !len || !is_idr || !input_pts || !output_pts) return E_INVALIDARG;
    if (!texture) return texture_fallback;
    try {
        Request request;
        request.texture = static_cast<ID3D11Texture2D*>(texture);
        request.force_idr = force_idr != 0;
        encoder->submit(request);
        if (request.status >= 0) *input_pts = request.input_pts;
        if (request.status == 1) {
            *data = request.packet->bytes.data();
            *len = request.packet->bytes.size();
            *is_idr = request.packet->idr;
            *output_pts = request.packet->pts;
        }
        return request.status;
    } catch (...) {
        return E_FAIL;
    }
}

extern "C" void rcr_mf_encoder_free(void* ctx) noexcept {
    delete static_cast<Encoder*>(ctx);
}
