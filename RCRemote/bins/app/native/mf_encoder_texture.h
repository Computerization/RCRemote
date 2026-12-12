// Included by mf_encoder.cpp after Format and check().
constexpr int texture_fallback = -10;

class TextureInput {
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

    static void acquire(IDXGIKeyedMutex* mutex) {
        // WAIT_TIMEOUT and WAIT_ABANDONED are not failed HRESULTs.
        if (mutex->AcquireSync(0, 3) != S_OK) check(E_FAIL);
    }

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
        D3D11_TEXTURE2D_DESC desc{};
        source->GetDesc(&desc);
        if (desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM || desc.SampleDesc.Count != 1 ||
            desc.Width != f.width || desc.Height != f.height ||
            desc.Usage == D3D11_USAGE_STAGING) check(E_INVALIDARG);
        ComPtr<ID3D11Device> producer;
        source->GetDevice(&producer);
        if (producer.Get() != shared_.producer.Get()) {
            shared_ = share(device, producer.Get(), desc);
        }

        HRESULT hr = pool_->AllocateSample(&sample);
        if (hr == MF_E_SAMPLEALLOCATOR_EMPTY) return false;
        check(hr);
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
            acquire(shared_.write.Get());
            shared_.context->CopySubresourceRegion(shared_.texture.Get(), 0, 0, 0, 0, source, 0, nullptr);
            check(shared_.write->ReleaseSync(0));
            shared_.context->Flush();

            acquire(shared_.read.Get());
            D3D11_VIDEO_PROCESSOR_STREAM stream{};
            stream.Enable = TRUE;
            stream.pInputSurface = shared_.view.Get();
            hr = video_context_->VideoProcessorBlt(processor_.Get(), view.Get(), 0, 1, &stream);
            const HRESULT release = shared_.read->ReleaseSync(0);
            // Submit the conversion and release before handing the surface
            // to an MFT that may use its own video submission path.
            context->Flush();
            check(release);
            check(hr);
        } catch (...) {
            // A timed-out or abandoned handoff must never reuse stale pixels.
            shared_ = {};
            throw;
        }
        return true;
    }

private:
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
        ComPtr<IDXGIResource1> resource;
        check(shared.texture.As(&resource));
        ComPtr<ID3D11Device1> consumer;
        check(device->QueryInterface(IID_PPV_ARGS(&consumer)));
        HANDLE handle = nullptr;
        check(resource->CreateSharedHandle(nullptr, DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE,
                                           nullptr, &handle));
        ComPtr<ID3D11Texture2D> opened;
        const HRESULT result = consumer->OpenSharedResource1(handle, IID_PPV_ARGS(&opened));
        CloseHandle(handle);
        check(result);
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
    SharedBgra shared_;
};
