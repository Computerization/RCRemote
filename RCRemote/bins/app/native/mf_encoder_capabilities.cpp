#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <dxgi1_2.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <wrl/client.h>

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

// Return S_OK for a registered hardware encoder, S_FALSE for no match,
// or the enumeration HRESULT. No transform is activated.
HRESULT find_encoder(const GUID& subtype) {
    const MFT_REGISTER_TYPE_INFO output{MFMediaType_Video, subtype};
    constexpr UINT32 flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    Activations global;
    HRESULT failure = MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, nullptr,
                                &output, &global.entries, &global.count);
    if (SUCCEEDED(failure) && global.count) return S_OK;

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
        if (SUCCEEDED(hr) && local.count) return S_OK;
        if (FAILED(hr)) failure = hr;
    }
    return FAILED(failure) ? failure : S_FALSE;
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
        *hevc = find_encoder(MFVideoFormat_HEVC);
        *av1 = find_encoder(MFVideoFormat_AV1);
        MFShutdown();
    } else {
        *hevc = *av1 = mf;
    }
    if (SUCCEEDED(com)) CoUninitialize();
}
