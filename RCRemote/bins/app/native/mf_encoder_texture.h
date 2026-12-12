// Included by mf_encoder.cpp after Format and check().
constexpr int texture_fallback = -10;

// Private data on the producer texture, matching TextureInputStats in dxgi.rs.
// Capture owns the handle and uses mutex key 0 for both readers and writers.
// Other callers retain their existing texture submission contract.
constexpr GUID texture_input_stats_key{
    0xf5e0017f, 0xc611, 0x478d, {0xb2, 0x35, 0x14, 0xed, 0x1c, 0x84, 0xc1, 0xbd}};
struct TextureInputStats {
    uint64_t snapshot_handle, enabled;
    uint64_t same_device_conversions, shared_snapshot_conversions;
    uint64_t bridge_copies, bridge_conversions;
};
static_assert(sizeof(TextureInputStats) == 6 * sizeof(uint64_t));

class TextureInput {
    struct SourceBgra {
        ComPtr<ID3D11Texture2D> texture;
        ComPtr<ID3D11Device> producer;
        ComPtr<IDXGIKeyedMutex> producer_mutex;
        ComPtr<IDXGIKeyedMutex> shared_mutex;
        ComPtr<ID3D11VideoProcessorInputView> direct_view;
        TextureInputStats stats{};
    };

    struct SharedBgra {
        ComPtr<ID3D11Device> producer;
        ComPtr<ID3D11DeviceContext> context;
        ComPtr<ID3D11Texture2D> texture;
        ComPtr<IDXGIKeyedMutex> write;
        ComPtr<IDXGIKeyedMutex> read;
        ComPtr<ID3D11VideoProcessorInputView> view;
    };

    static LUID adapter_luid(ID3D11Device* device) {
        ComPtr<IDXGIDevice> dxgi;
        ComPtr<IDXGIAdapter> adapter;
        DXGI_ADAPTER_DESC desc{};
        check(device->QueryInterface(IID_PPV_ARGS(&dxgi)));
        check(dxgi->GetAdapter(&adapter));
        check(adapter->GetDesc(&desc));
        return desc.AdapterLuid;
    }

    class KeyedLock {
    public:
        explicit KeyedLock(IDXGIKeyedMutex* mutex) : mutex_(mutex) {
            // WAIT_TIMEOUT and WAIT_ABANDONED are nonnegative HRESULTs.
            if (mutex_ && mutex_->AcquireSync(0, 3) != S_OK) check(E_FAIL);
        }
        KeyedLock(const KeyedLock&) = delete;
        KeyedLock& operator=(const KeyedLock&) = delete;
        ~KeyedLock() { unlock(); }
        HRESULT unlock() {
            auto* mutex = std::exchange(mutex_, nullptr);
            return mutex ? mutex->ReleaseSync(0) : S_OK;
        }
    private:
        IDXGIKeyedMutex* mutex_;
    };

public:
    TextureInput(ID3D11Device* device, ID3D11DeviceContext* context,
                 IMFDXGIDeviceManager* manager, IMFMediaType* raw, const Format& f) {
        check(device->QueryInterface(IID_PPV_ARGS(&video_device_)));
        check(context->QueryInterface(IID_PPV_ARGS(&video_context_)));
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc{};
        desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        desc.InputWidth = desc.OutputWidth = f.width;
        desc.InputHeight = desc.OutputHeight = f.height;
        desc.InputFrameRate = desc.OutputFrameRate = {f.fps, 1};
        desc.Usage = D3D11_VIDEO_USAGE_OPTIMAL_SPEED;
        check(video_device_->CreateVideoProcessorEnumerator(&desc, &enumerator_));
        ComPtr<ID3D11VideoProcessorEnumerator1> conversions;
        check(enumerator_.As(&conversions));
        BOOL supported = FALSE;
        check(conversions->CheckVideoProcessorFormatConversion(
            DXGI_FORMAT_B8G8R8A8_UNORM, rgb_space, DXGI_FORMAT_NV12, yuv_space, &supported));
        if (!supported) check(DXGI_ERROR_UNSUPPORTED);
        check(video_device_->CreateVideoProcessor(enumerator_.Get(), 0, &processor_));
        video_context_->VideoProcessorSetStreamFrameFormat(
            processor_.Get(), 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        video_context_->VideoProcessorSetStreamColorSpace1(processor_.Get(), 0, rgb_space);
        video_context_->VideoProcessorSetOutputColorSpace1(processor_.Get(), yuv_space);
        video_context_->VideoProcessorSetStreamAutoProcessingMode(processor_.Get(), 0, FALSE);

        check(MFCreateVideoSampleAllocatorEx(IID_PPV_ARGS(&pool_)));
        check(pool_->SetDirectXManager(manager));
        ComPtr<IMFAttributes> options;
        check(MFCreateAttributes(&options, 2));
        check(options->SetUINT32(MF_SA_D3D11_USAGE, D3D11_USAGE_DEFAULT));
        check(options->SetUINT32(MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET));
        check(pool_->InitializeSampleAllocatorEx(2, 6, options.Get(), raw));
    }

    bool prepare(ID3D11Device* device, ID3D11DeviceContext* context, const Format& f, ID3D11Texture2D* source,
                 ComPtr<IMFSample>& sample) {
        HRESULT hr = pool_->AllocateSample(&sample);
        if (hr == MF_E_SAMPLEALLOCATOR_EMPTY) return false;
        check(hr);
        if (source != source_.texture.Get()) {
            source_ = select_source(device, f, source);
            if (source_.direct_view) shared_ = {};
        }
        ComPtr<IMFMediaBuffer> buffer;
        ComPtr<IMFDXGIBuffer> dxgi;
        ComPtr<IMF2DBuffer> two_d;
        ComPtr<ID3D11Texture2D> nv12;
        UINT subresource = 0;
        DWORD length = 0;
        check(sample->GetBufferByIndex(0, &buffer));
        check(buffer.As(&dxgi));
        check(buffer.As(&two_d));
        check(dxgi->GetResource(IID_PPV_ARGS(&nv12)));
        check(dxgi->GetSubresourceIndex(&subresource));
        check(two_d->GetContiguousLength(&length));
        check(buffer->SetCurrentLength(length));
        D3D11_TEXTURE2D_DESC output_desc{};
        nv12->GetDesc(&output_desc);
        if (output_desc.MipLevels != 1 || subresource >= output_desc.ArraySize) check(E_UNEXPECTED);
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC output{};
        output.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2DARRAY;
        output.Texture2DArray.FirstArraySlice = subresource;
        output.Texture2DArray.ArraySize = 1;
        if (output_desc.ArraySize == 1) output.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        ComPtr<ID3D11VideoProcessorOutputView> view;
        check(video_device_->CreateVideoProcessorOutputView(nv12.Get(), enumerator_.Get(), &output, &view));

        try {
            if (source_.direct_view) {
                auto* mutex = source_.shared_mutex ? source_.shared_mutex.Get() : source_.producer_mutex.Get();
                hr = convert(context, view.Get(), source_.direct_view.Get(), mutex);
                if (SUCCEEDED(hr)) {
                    if (source_.shared_mutex) ++source_.stats.shared_snapshot_conversions;
                    else ++source_.stats.same_device_conversions;
                    record_stats();
                    return true;
                }
                // Some drivers accept a view but reject the direct blit.
                check(device->GetDeviceRemovedReason());
                source_.direct_view.Reset();
                source_.shared_mutex.Reset();
            }

            if (source_.producer.Get() != shared_.producer.Get()) {
                D3D11_TEXTURE2D_DESC desc{};
                source->GetDesc(&desc);
                shared_ = share(device, source_.producer.Get(), desc);
            }
            KeyedLock input(source_.producer_mutex.Get());
            KeyedLock write(shared_.write.Get());
            shared_.context->CopySubresourceRegion(shared_.texture.Get(), 0, 0, 0, 0, source, 0, nullptr);
            ++source_.stats.bridge_copies;
            const HRESULT release_write = write.unlock();
            const HRESULT release_input = input.unlock();
            shared_.context->Flush();
            check(release_write);
            check(release_input);
            check(shared_.producer->GetDeviceRemovedReason());

            check(convert(context, view.Get(), shared_.view.Get(), shared_.read.Get()));
            ++source_.stats.bridge_conversions;
            record_stats();
        } catch (...) {
            // A timed-out or abandoned handoff must never reuse stale pixels.
            record_stats();
            source_ = {};
            shared_ = {};
            throw;
        }
        return true;
    }

private:
    void record_stats() const {
        if (source_.stats.enabled) {
            source_.texture->SetPrivateData(texture_input_stats_key, sizeof(source_.stats), &source_.stats);
        }
    }

    HRESULT convert(ID3D11DeviceContext* context, ID3D11VideoProcessorOutputView* output,
                    ID3D11VideoProcessorInputView* input, IDXGIKeyedMutex* mutex) {
        KeyedLock read(mutex);
        D3D11_VIDEO_PROCESSOR_STREAM stream{};
        stream.Enable = TRUE;
        stream.pInputSurface = input;
        const HRESULT hr = video_context_->VideoProcessorBlt(processor_.Get(), output, 0, 1, &stream);
        const HRESULT release = read.unlock();
        // Submit the conversion before passing NV12 to the MFT.
        context->Flush();
        check(release);
        return hr;
    }

    SourceBgra select_source(ID3D11Device* device, const Format& f, ID3D11Texture2D* texture) {
        D3D11_TEXTURE2D_DESC desc{};
        texture->GetDesc(&desc);
        if (desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM || desc.SampleDesc.Count != 1 ||
            desc.Width != f.width || desc.Height != f.height ||
            desc.Usage == D3D11_USAGE_STAGING) check(E_INVALIDARG);

        SourceBgra source;
        source.texture = texture;
        texture->GetDevice(&source.producer);
        UINT size = sizeof(source.stats);
        if (FAILED(texture->GetPrivateData(texture_input_stats_key, &size, &source.stats)) ||
            size != sizeof(source.stats)) source.stats = {};
        if (source.stats.snapshot_handle) check(texture->QueryInterface(IID_PPV_ARGS(&source.producer_mutex)));
        if (source.producer->GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED)
            check(DXGI_ERROR_UNSUPPORTED);

        if (device == source.producer.Get() &&
            (source.producer_mutex || !(desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX))) {
            source.direct_view = input_view(texture);
        } else if (source.producer_mutex) {
            const LUID input = adapter_luid(source.producer.Get());
            const LUID output = adapter_luid(device);
            if (input.LowPart != output.LowPart || input.HighPart != output.HighPart)
                check(DXGI_ERROR_UNSUPPORTED);
            try {
                ComPtr<ID3D11Device1> consumer;
                check(device->QueryInterface(IID_PPV_ARGS(&consumer)));
                ComPtr<ID3D11Texture2D> opened;
                const auto handle = reinterpret_cast<HANDLE>(static_cast<uintptr_t>(source.stats.snapshot_handle));
                check(consumer->OpenSharedResource1(handle, IID_PPV_ARGS(&opened)));
                check(opened.As(&source.shared_mutex));
                source.direct_view = input_view(opened.Get());
            } catch (HRESULT) {
                source.shared_mutex.Reset();
            }
            if (!source.direct_view) source.shared_mutex.Reset();
        }
        return source;
    }

    static ComPtr<ID3D11Texture2D> open_shared(ID3D11Device* device, ID3D11Texture2D* texture, DWORD access) {
        ComPtr<IDXGIResource1> resource;
        check(texture->QueryInterface(IID_PPV_ARGS(&resource)));
        ComPtr<ID3D11Device1> consumer;
        check(device->QueryInterface(IID_PPV_ARGS(&consumer)));
        HANDLE handle = nullptr;
        check(resource->CreateSharedHandle(nullptr, access, nullptr, &handle));
        ComPtr<ID3D11Texture2D> opened;
        const HRESULT result = consumer->OpenSharedResource1(handle, IID_PPV_ARGS(&opened));
        CloseHandle(handle);
        check(result);
        return opened;
    }

    ComPtr<ID3D11VideoProcessorInputView> input_view(ID3D11Texture2D* texture) {
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC desc{};
        desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        ComPtr<ID3D11VideoProcessorInputView> view;
        video_device_->CreateVideoProcessorInputView(texture, enumerator_.Get(), &desc, &view);
        return view;
    }

    SharedBgra share(ID3D11Device* device, ID3D11Device* producer, D3D11_TEXTURE2D_DESC desc) {
        const LUID input = adapter_luid(producer);
        const LUID output = adapter_luid(device);
        if (input.LowPart != output.LowPart || input.HighPart != output.HighPart ||
            (producer->GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED)) {
            check(DXGI_ERROR_UNSUPPORTED);
        }

        SharedBgra shared;
        shared.producer = producer;
        producer->GetImmediateContext(&shared.context);
        ComPtr<ID3D11Multithread> multithread;
        check(shared.context.As(&multithread));
        multithread->SetMultithreadProtected(TRUE);
        desc.MipLevels = desc.ArraySize = 1;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        desc.CPUAccessFlags = 0;
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX;
        check(producer->CreateTexture2D(&desc, nullptr, &shared.texture));
        check(shared.texture.As(&shared.write));
        auto opened = open_shared(device, shared.texture.Get(), DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE);
        check(opened.As(&shared.read));
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC view{};
        view.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        check(video_device_->CreateVideoProcessorInputView(opened.Get(), enumerator_.Get(), &view, &shared.view));
        return shared;
    }

    static constexpr auto rgb_space = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
    static constexpr auto yuv_space = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;
    ComPtr<ID3D11VideoDevice> video_device_;
    ComPtr<ID3D11VideoContext1> video_context_;
    ComPtr<ID3D11VideoProcessorEnumerator> enumerator_;
    ComPtr<ID3D11VideoProcessor> processor_;
    ComPtr<IMFVideoSampleAllocatorEx> pool_;
    SourceBgra source_;
    SharedBgra shared_;
};
