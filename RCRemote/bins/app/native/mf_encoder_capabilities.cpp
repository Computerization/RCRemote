#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <dxgi1_2.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mftransform.h>
#include <wrl/client.h>

#include <algorithm>
#include <chrono>
#include <cstring>
#include <new>
#include <utility>
#include <vector>

namespace {
using Microsoft::WRL::ComPtr;

struct Activations {
    IMFActivate** entries = nullptr;
    UINT32 count = 0;

    ~Activations() {
        for (UINT32 i = 0; i < count; ++i) entries[i]->Release();
        CoTaskMemFree(entries);
    }
};

// Visit registered hardware encoders until a candidate passes the caller's
// check. Return S_FALSE when there are no candidates and enumeration succeeds.
template<class Check> HRESULT find_encoder(const GUID& subtype, Check check) {
    const MFT_REGISTER_TYPE_INFO output{MFMediaType_Video, subtype};
    constexpr UINT32 flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    Activations global;
    HRESULT failure = MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, nullptr,
                                &output, &global.entries, &global.count);
    if (SUCCEEDED(failure)) {
        for (UINT32 i = 0; i < global.count; ++i) {
            failure = check(global.entries[i]);
            if (failure == S_OK) return S_OK;
        }
    }

    // Some drivers advertise their encoder only on a specific adapter.
    ComPtr<IDXGIFactory1> factory;
    HRESULT hr = CreateDXGIFactory1(IID_PPV_ARGS(&factory));
    if (FAILED(hr)) return hr;
    for (UINT i = 0;; ++i) {
        ComPtr<IDXGIAdapter1> adapter;
        hr = factory->EnumAdapters1(i, &adapter);
        if (hr == DXGI_ERROR_NOT_FOUND) break;
        if (FAILED(hr)) return hr;

        DXGI_ADAPTER_DESC1 desc{};
        hr = adapter->GetDesc1(&desc);
        if (FAILED(hr)) return hr;
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) continue;

        ComPtr<IMFAttributes> attrs;
        hr = MFCreateAttributes(&attrs, 1);
        if (FAILED(hr)) return hr;
        hr = attrs->SetBlob(MFT_ENUM_ADAPTER_LUID,
                            reinterpret_cast<const UINT8*>(&desc.AdapterLuid),
                            sizeof(desc.AdapterLuid));
        if (FAILED(hr)) return hr;

        Activations local;
        hr = MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, nullptr, &output,
                      attrs.Get(), &local.entries, &local.count);
        if (SUCCEEDED(hr)) {
            for (UINT32 j = 0; j < local.count; ++j) {
                hr = check(local.entries[j]);
                if (hr == S_OK) return S_OK;
                if (FAILED(hr)) failure = hr;
            }
        } else {
            failure = hr;
        }
    }
    return FAILED(failure) ? failure : S_FALSE;
}
constexpr UINT32 probe_width = 320;
constexpr UINT32 probe_height = 256;
constexpr UINT32 probe_fps = 30;
constexpr unsigned probe_frames = 12;
constexpr DWORD probe_buffer_limit = 4 * 1024 * 1024;
using Samples = std::vector<ComPtr<IMFSample>>;
using Clock = std::chrono::steady_clock;

struct ActivatedTransform {
    IMFActivate* activation;
    ComPtr<IMFTransform> transform;

    ~ActivatedTransform() {
        if (transform) {
            transform->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            activation->ShutdownObject();
        }
    }
};

HRESULT make_sample(DWORD size, DWORD alignment, IMFSample** out) {
    ComPtr<IMFMediaBuffer> buffer;
    HRESULT hr = MFCreateAlignedMemoryBuffer(size, alignment, &buffer);
    if (FAILED(hr)) return hr;
    ComPtr<IMFSample> sample;
    if (FAILED(hr = MFCreateSample(&sample))) return hr;
    if (FAILED(hr = sample->AddBuffer(buffer.Get()))) return hr;
    *out = sample.Detach();
    return S_OK;
}

HRESULT make_frames(IMFTransform* encoder, DWORD input_id, Samples& samples) {
    MFT_INPUT_STREAM_INFO info{};
    HRESULT hr = encoder->GetInputStreamInfo(input_id, &info);
    if (FAILED(hr)) return hr;
    ComPtr<IMFMediaType> type;
    if (FAILED(hr = encoder->GetInputCurrentType(input_id, &type))) return hr;
    const DWORD pitch = MFGetAttributeUINT32(type.Get(), MF_MT_DEFAULT_STRIDE, probe_width);
    if (pitch < probe_width || pitch > probe_buffer_limit / (probe_height * 3 / 2)
        || info.cbSize > probe_buffer_limit) {
        return MF_E_INVALIDMEDIATYPE;
    }
    const DWORD luma = pitch * probe_height;
    const DWORD bytes = (std::max)(luma * 3 / 2, info.cbSize);
    const DWORD alignment = info.cbAlignment ? info.cbAlignment - 1 : 0;
    for (unsigned i = 0; i < probe_frames; ++i) {
        ComPtr<IMFSample> sample;
        hr = make_sample(bytes, alignment, &sample);
        if (FAILED(hr)) return hr;
        ComPtr<IMFMediaBuffer> buffer;
        if (FAILED(hr = sample->GetBufferByIndex(0, &buffer))) return hr;
        BYTE* dst = nullptr;
        if (FAILED(hr = buffer->Lock(&dst, nullptr, nullptr))) return hr;
        for (UINT32 y = 0; y < probe_height; ++y) {
            BYTE* row = dst + y * pitch;
            std::memset(row, 40, probe_width / 2);
            std::memset(row + probe_width / 2, 200, pitch - probe_width / 2);
            if (y >= 16 + i * 8 && y < 24 + i * 8) std::memset(row + 32, 110, 96);
        }
        std::memset(dst + luma, 128, bytes - luma);
        if (FAILED(hr = buffer->Unlock())) return hr;
        if (FAILED(hr = buffer->SetCurrentLength(bytes))) return hr;
        constexpr LONGLONG duration = 10'000'000 / probe_fps;
        if (FAILED(hr = sample->SetSampleTime(i * duration))) return hr;
        if (FAILED(hr = sample->SetSampleDuration(duration))) return hr;
        samples.push_back(std::move(sample));
    }
    return S_OK;
}

HRESULT video_type(const GUID& subtype, IMFMediaType** out) {
    ComPtr<IMFMediaType> type;
    HRESULT hr = MFCreateMediaType(&type);
    if (FAILED(hr)) return hr;
    if (FAILED(hr = type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video))) return hr;
    if (FAILED(hr = type->SetGUID(MF_MT_SUBTYPE, subtype))) return hr;
    if (FAILED(hr = MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, probe_width, probe_height))) return hr;
    if (FAILED(hr = MFSetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, probe_fps, 1))) return hr;
    if (FAILED(hr = MFSetAttributeRatio(type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1))) return hr;
    if (FAILED(hr = type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive))) return hr;
    *out = type.Detach();
    return S_OK;
}

struct Pipeline {
    IMFTransform* mft;
    DWORD input_id = 0;
    DWORD output_id = 0;
    ComPtr<IMFMediaEventGenerator> events;
    DWORD output_buffer_floor = 0;

    HRESULT initialize() {
        ComPtr<IMFAttributes> attrs;
        UINT32 asynchronous = 0;
        HRESULT hr;
        if (SUCCEEDED(mft->GetAttributes(&attrs))
            && SUCCEEDED(attrs->GetUINT32(MF_TRANSFORM_ASYNC, &asynchronous)) && asynchronous) {
            if (FAILED(hr = attrs->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE))) return hr;
            if (FAILED(hr = mft->QueryInterface(IID_PPV_ARGS(&events)))) return hr;
        }
        DWORD inputs = 0, outputs = 0;
        if (FAILED(hr = mft->GetStreamCount(&inputs, &outputs))) return hr;
        if (inputs != 1 || outputs != 1) return MF_E_INVALIDSTREAMNUMBER;
        hr = mft->GetStreamIDs(1, &input_id, 1, &output_id);
        return hr == E_NOTIMPL ? S_OK : hr;
    }

    HRESULT select_nv12() {
        for (DWORD i = 0;; ++i) {
            ComPtr<IMFMediaType> type;
            HRESULT hr = mft->GetOutputAvailableType(output_id, i, &type);
            if (FAILED(hr)) return hr;
            GUID subtype{};
            if (SUCCEEDED(type->GetGUID(MF_MT_SUBTYPE, &subtype)) && subtype == MFVideoFormat_NV12) {
                if (SUCCEEDED(mft->SetOutputType(output_id, type.Get(), 0))) return S_OK;
            }
        }
    }

    HRESULT pull(Samples& output, bool decoding) {
        MFT_OUTPUT_STREAM_INFO info{};
        HRESULT hr = mft->GetOutputStreamInfo(output_id, &info);
        if (FAILED(hr)) return hr;
        const bool provides_samples = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) != 0;
        const bool can_provide_samples = (info.dwFlags & MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES) != 0;
        const DWORD alignment = info.cbAlignment ? info.cbAlignment - 1 : 0;
        DWORD size = (std::max)(info.cbSize, output_buffer_floor);
        for (;;) {
            ComPtr<IMFSample> sample;
            if (!provides_samples && (!can_provide_samples || output_buffer_floor)) {
                if (FAILED(hr = make_sample((std::max)(size, 1ul), alignment, &sample))) return hr;
            }
            MFT_OUTPUT_DATA_BUFFER data{};
            data.dwStreamID = output_id;
            data.pSample = sample.Get();
            DWORD status = 0;
            hr = mft->ProcessOutput(0, 1, &data, &status);
            if (data.pEvents) data.pEvents->Release();
            if (data.pSample != sample.Get()) sample.Attach(data.pSample);
            // Some hardware transforms report a minimum smaller than their actual
            // output, particularly before the first AV1 access unit is produced.
            if (hr == MF_E_BUFFERTOOSMALL && !provides_samples && size < probe_buffer_limit) {
                size = (std::min)(probe_buffer_limit, (std::max)(size * 2, 64ul * 1024));
                output_buffer_floor = size;
                continue;
            }
            if (hr == MF_E_TRANSFORM_STREAM_CHANGE && decoding) {
                output_buffer_floor = 0;
                hr = select_nv12();
                return FAILED(hr) ? hr : S_FALSE;
            }
            if (FAILED(hr)) return hr;
            if (sample && (data.dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE) != MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE) {
                if (output.size() >= probe_frames * 4) return MF_E_INVALID_STREAM_DATA;
                output.push_back(std::move(sample));
            }
            return S_OK;
        }
    }

    HRESULT run(const Samples& input, Samples& output, bool decoding) {
        HRESULT hr = mft->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        if (FAILED(hr)) return hr;
        if (FAILED(hr = mft->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))) return hr;
        const auto deadline = Clock::now() + std::chrono::seconds(2);
        size_t next = 0;
        bool draining = false;
        while (Clock::now() < deadline) {
            if (!draining && next == input.size()) {
                if (FAILED(hr = mft->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, input_id))) return hr;
                if (FAILED(hr = mft->ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0))) return hr;
                draining = true;
            }
            if (!events) {
                hr = pull(output, decoding);
                if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) {
                    if (draining) return S_OK;
                    hr = mft->ProcessInput(input_id, input[next++].Get(), 0);
                }
                if (FAILED(hr)) return hr;
                continue;
            }

            ComPtr<IMFMediaEvent> event;
            hr = events->GetEvent(MF_EVENT_FLAG_NO_WAIT, &event);
            if (hr == MF_E_NO_EVENTS_AVAILABLE) {
                Sleep(1);
                continue;
            }
            if (FAILED(hr)) return hr;
            HRESULT event_status = S_OK;
            if (FAILED(hr = event->GetStatus(&event_status))) return hr;
            if (FAILED(event_status)) return event_status;
            MediaEventType type{};
            if (FAILED(hr = event->GetType(&type))) return hr;
            if (type == METransformDrainComplete && draining) return S_OK;
            if (type == METransformNeedInput && !draining) {
                if (FAILED(hr = mft->ProcessInput(input_id, input[next++].Get(), 0))) return hr;
            }
            if (type == METransformHaveOutput) {
                // A stream change consumes the event but still has output waiting.
                for (unsigned attempt = 0; attempt < 4; ++attempt) {
                    hr = pull(output, decoding);
                    if (hr != S_FALSE) break;
                }
                if (FAILED(hr) && hr != MF_E_TRANSFORM_NEED_MORE_INPUT) return hr;
            }
        }
        return HRESULT_FROM_WIN32(ERROR_TIMEOUT);
    }
};

HRESULT check_decoded(const Samples& decoded) {
    unsigned valid_frames = 0;
    for (const auto& sample : decoded) {
        ComPtr<IMFMediaBuffer> buffer;
        HRESULT hr = sample->ConvertToContiguousBuffer(&buffer);
        if (FAILED(hr)) return hr;
        BYTE* bytes = nullptr;
        DWORD length = 0;
        if (FAILED(hr = buffer->Lock(&bytes, nullptr, &length))) return hr;
        const bool matches = length >= probe_width * probe_height
            && bytes[probe_width / 4] < 85 && bytes[probe_width * 3 / 4] > 155;
        if (FAILED(hr = buffer->Unlock())) return hr;
        if (matches) ++valid_frames;
    }
    return valid_frames >= 2 ? S_OK : MF_E_INVALID_STREAM_DATA;
}

HRESULT decode(IMFActivate* activation, IMFMediaType* type, const Samples& encoded) {
    ActivatedTransform decoder{activation};
    HRESULT hr = activation->ActivateObject(IID_PPV_ARGS(&decoder.transform));
    if (FAILED(hr)) return hr;
    Pipeline pipeline{decoder.transform.Get()};
    if (FAILED(hr = pipeline.initialize())) return hr;
    GUID subtype{};
    if (FAILED(hr = type->GetGUID(MF_MT_SUBTYPE, &subtype))) return hr;
    ComPtr<IMFMediaType> annex_b_type;
    if (subtype == MFVideoFormat_HEVC) {
        // The probe submits Annex B with VPS/SPS/PPS in-band. Give the
        // decoder a plain input type for that stream.
        if (FAILED(hr = video_type(subtype, &annex_b_type))) return hr;
        type = annex_b_type.Get();
    }
    if (FAILED(hr = pipeline.mft->SetInputType(pipeline.input_id, type, 0))) return hr;
    if (FAILED(hr = pipeline.select_nv12())) return hr;
    Samples decoded;
    if (FAILED(hr = pipeline.run(encoded, decoded, true))) return hr;
    ComPtr<IMFMediaType> output_type;
    if (FAILED(hr = pipeline.mft->GetOutputCurrentType(pipeline.output_id, &output_type))) return hr;
    UINT32 width = 0, height = 0;
    if (FAILED(hr = MFGetAttributeSize(output_type.Get(), MF_MT_FRAME_SIZE, &width, &height))) return hr;
    if (width != probe_width || height != probe_height) return MF_E_INVALIDMEDIATYPE;
    return check_decoded(decoded);
}

HRESULT packetize(const Samples& encoded, Samples& packets) {
    for (const auto& output : encoded) {
        ComPtr<IMFMediaBuffer> buffer;
        HRESULT hr = output->ConvertToContiguousBuffer(&buffer);
        if (FAILED(hr)) return hr;
        DWORD length = 0;
        if (FAILED(hr = buffer->GetCurrentLength(&length))) return hr;
        if (!length) continue;

        // The decoder receives a fresh access-unit sample, without
        // encoder-private sample attributes or a copy of the payload.
        ComPtr<IMFSample> packet;
        if (FAILED(hr = MFCreateSample(&packet))) return hr;
        if (FAILED(hr = packet->AddBuffer(buffer.Get()))) return hr;
        LONGLONG pts = 0, duration = 10'000'000 / probe_fps;
        if (FAILED(hr = output->GetSampleTime(&pts))) return hr;
        LONGLONG reported_duration = 0;
        if (SUCCEEDED(output->GetSampleDuration(&reported_duration)) && reported_duration > 0) {
            duration = reported_duration;
        }
        if (FAILED(hr = packet->SetSampleTime(pts))) return hr;
        if (FAILED(hr = packet->SetSampleDuration(duration))) return hr;
        const UINT64 dts = MFGetAttributeUINT64(
            output.Get(), MFSampleExtension_DecodeTimestamp, static_cast<UINT64>(pts));
        if (FAILED(hr = packet->SetUINT64(MFSampleExtension_DecodeTimestamp, dts))) return hr;
        if (packets.empty()) {
            if (FAILED(hr = packet->SetUINT32(MFSampleExtension_CleanPoint, TRUE))) return hr;
            if (FAILED(hr = packet->SetUINT32(MFSampleExtension_Discontinuity, TRUE))) return hr;
        }
        packets.push_back(std::move(packet));
    }
    return packets.empty() ? MF_E_INVALID_STREAM_DATA : S_OK;
}

HRESULT round_trip(IMFActivate* activation, const GUID& subtype, DWORD& decoder_kind) {
    ActivatedTransform encoder{activation};
    HRESULT hr = activation->ActivateObject(IID_PPV_ARGS(&encoder.transform));
    if (FAILED(hr)) return hr;
    Pipeline pipeline{encoder.transform.Get()};
    if (FAILED(hr = pipeline.initialize())) return hr;

    ComPtr<IMFMediaType> raw, compressed;
    if (FAILED(hr = video_type(MFVideoFormat_NV12, &raw))) return hr;
    if (FAILED(hr = video_type(subtype, &compressed))) return hr;
    if (FAILED(hr = compressed->SetUINT32(MF_MT_AVG_BITRATE, 1'500'000))) return hr;
    if (FAILED(hr = pipeline.mft->SetOutputType(pipeline.output_id, compressed.Get(), 0))) return hr;
    if (FAILED(hr = pipeline.mft->SetInputType(pipeline.input_id, raw.Get(), 0))) return hr;

    Samples input, encoded;
    if (FAILED(hr = make_frames(pipeline.mft, pipeline.input_id, input))) return hr;
    if (FAILED(hr = pipeline.run(input, encoded, false))) return hr;
    Samples packets;
    if (FAILED(hr = packetize(encoded, packets))) return hr;

    ComPtr<IMFMediaType> encoded_type;
    if (FAILED(hr = pipeline.mft->GetOutputCurrentType(pipeline.output_id, &encoded_type))) return hr;
    const MFT_REGISTER_TYPE_INFO filter{MFMediaType_Video, subtype};
    HRESULT failure = MF_E_TOPO_CODEC_NOT_FOUND;
    const UINT32 kinds[] = {MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT};
    for (UINT32 kind : kinds) {
        Activations decoders;
        hr = MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, kind | MFT_ENUM_FLAG_SORTANDFILTER,
                        &filter, nullptr, &decoders.entries, &decoders.count);
        if (FAILED(hr)) {
            failure = hr;
            continue;
        }
        for (UINT32 i = 0; i < decoders.count; ++i) {
            hr = decode(decoders.entries[i], encoded_type.Get(), packets);
            if (hr == S_OK) {
                decoder_kind = kind == MFT_ENUM_FLAG_HARDWARE ? 1 : 2;
                return S_OK;
            }
            failure = hr;
        }
    }
    return failure;
}

} // namespace

extern "C" void rcr_mf_probe_hardware_encoders(HRESULT* hevc, HRESULT* av1) noexcept {
    const HRESULT com = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    if (FAILED(com) && com != RPC_E_CHANGED_MODE) {
        *hevc = *av1 = com;
        return;
    }
    const HRESULT mf = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    if (SUCCEEDED(mf)) {
        auto found = [](IMFActivate*) { return S_OK; };
        *hevc = find_encoder(MFVideoFormat_HEVC, found);
        *av1 = find_encoder(MFVideoFormat_AV1, found);
        MFShutdown();
    } else {
        *hevc = *av1 = mf;
    }
    if (SUCCEEDED(com)) CoUninitialize();
}

extern "C" void rcr_mf_verify_hardware_encoders(
    HRESULT* hevc, HRESULT* av1, DWORD* hevc_decoder, DWORD* av1_decoder) noexcept {
    *hevc_decoder = *av1_decoder = 0;
    const HRESULT com = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    if (FAILED(com)) {
        *hevc = *av1 = com;
        return;
    }
    const HRESULT mf = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    if (SUCCEEDED(mf)) {
        auto verify = [](const GUID& subtype, DWORD& decoder) -> HRESULT {
            try {
                return find_encoder(subtype, [&](IMFActivate* candidate) {
                    return round_trip(candidate, subtype, decoder);
                });
            } catch (const std::bad_alloc&) {
                return E_OUTOFMEMORY;
            } catch (...) {
                return E_FAIL;
            }
        };
        *hevc = verify(MFVideoFormat_HEVC, *hevc_decoder);
        *av1 = verify(MFVideoFormat_AV1, *av1_decoder);
        MFShutdown();
    } else {
        *hevc = *av1 = mf;
    }
    CoUninitialize();
}
