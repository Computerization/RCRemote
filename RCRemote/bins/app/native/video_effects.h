// Windows DirectComposition video effects. Included in the video plane's namespace.
#include "fullscreen_vertex.inc"
#include "core/estimate_motion.inc"
#include "core/interpolate_frame.inc"
#include "spatial_upscale.inc"
#include "spatial_sharpen.inc"

class ContextLock {
public:
    explicit ContextLock(ID3D11Multithread* threading) : threading_(threading) { threading_->Enter(); }
    ~ContextLock() { threading_->Leave(); }
    ContextLock(const ContextLock&) = delete;
    ContextLock& operator=(const ContextLock&) = delete;

private:
    ID3D11Multithread* threading_;
};

class VideoEffects {
public:
    void initialize(ID3D11Device* device) {
        if (vertex_) return;
        check(device->CreateVertexShader(fullscreen_vertex, sizeof(fullscreen_vertex), nullptr, &vertex_));
        check(device->CreatePixelShader(estimate_motion, sizeof(estimate_motion), nullptr, &motion_shader_));
        check(device->CreatePixelShader(interpolate_frame, sizeof(interpolate_frame), nullptr, &midpoint_shader_));
        check(device->CreatePixelShader(spatial_upscale, sizeof(spatial_upscale), nullptr, &upscale_shader_));
        check(device->CreatePixelShader(spatial_sharpen, sizeof(spatial_sharpen), nullptr, &sharpen_shader_));

        D3D11_BUFFER_DESC constants{};
        constants.ByteWidth = sizeof(Sizes);
        constants.Usage = D3D11_USAGE_DEFAULT;
        constants.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        check(device->CreateBuffer(&constants, nullptr, &constants_));

        D3D11_SAMPLER_DESC sampler{};
        sampler.Filter = D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
        sampler.AddressU = sampler.AddressV = sampler.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
        sampler.ComparisonFunc = D3D11_COMPARISON_NEVER;
        sampler.MaxLOD = D3D11_FLOAT32_MAX;
        check(device->CreateSamplerState(&sampler, &sampler_));
    }

    void draw(ID3D11Device* device, ID3D11DeviceContext* context, ID3D11RenderTargetView* output,
              ID3D11Texture2D* previous, ID3D11Texture2D* current, UINT source_width, UINT source_height,
              UINT output_width, UINT output_height, bool upscale, float phase = 0.5f, bool reuse_motion = false) {
        ComPtr<ID3D11ShaderResourceView> source;
        check(device->CreateShaderResourceView(current, nullptr, &source));
        // Keep the cost of searching for motion bounded at UHD. The synthetic
        // picture is still rendered at the source resolution.
        const UINT block = source_width > 2560 || source_height > 1440 ? 48 :
                           source_width >= 1920 || source_height >= 1080 ? 28 : 16;
        const Sizes sizes{float(source_width), float(source_height), float(output_width), float(output_height), float(block), phase};
        context->UpdateSubresource(constants_.Get(), 0, nullptr, &sizes, 0, 0);

        if (previous) {
            ComPtr<ID3D11ShaderResourceView> earlier;
            check(device->CreateShaderResourceView(previous, nullptr, &earlier));
            const auto columns = (source_width + block - 1) / block;
            const auto rows = (source_height + block - 1) / block;
            motion_.resize(device, columns, rows, DXGI_FORMAT_R16G16B16A16_FLOAT);
            if (!reuse_motion) pass(context, motion_shader_.Get(), motion_.target.Get(), columns, rows,
                 earlier.Get(), source.Get());

            if (upscale) midpoint_.resize(device, source_width, source_height, DXGI_FORMAT_B8G8R8A8_UNORM);
            pass(context, midpoint_shader_.Get(), upscale ? midpoint_.target.Get() : output,
                 source_width, source_height, earlier.Get(), source.Get(), motion_.view.Get());
            if (!upscale) return;
            source = midpoint_.view;
        }

        enlarged_.resize(device, output_width, output_height, DXGI_FORMAT_B8G8R8A8_UNORM);
        pass(context, upscale_shader_.Get(), enlarged_.target.Get(), output_width, output_height, source.Get());
        pass(context, sharpen_shader_.Get(), output, output_width, output_height, enlarged_.view.Get());
    }

    void release_intermediates() {
        motion_ = {};
        midpoint_ = {};
        enlarged_ = {};
    }

private:
    struct Sizes {
        float source_width, source_height, output_width, output_height;
        float motion_block, phase, padding[2]{};
    };

    struct Target {
        ComPtr<ID3D11RenderTargetView> target;
        ComPtr<ID3D11ShaderResourceView> view;
        UINT width = 0, height = 0;

        void resize(ID3D11Device* device, UINT w, UINT h, DXGI_FORMAT format) {
            if (view && w == width && h == height) return;
            *this = {};
            D3D11_TEXTURE2D_DESC desc{};
            desc.Width = w;
            desc.Height = h;
            desc.MipLevels = desc.ArraySize = 1;
            desc.Format = format;
            desc.SampleDesc.Count = 1;
            desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
            ComPtr<ID3D11Texture2D> texture;
            check(device->CreateTexture2D(&desc, nullptr, &texture));
            check(device->CreateRenderTargetView(texture.Get(), nullptr, &target));
            check(device->CreateShaderResourceView(texture.Get(), nullptr, &view));
            width = w;
            height = h;
        }
    };

    void pass(ID3D11DeviceContext* context, ID3D11PixelShader* shader, ID3D11RenderTargetView* target,
              UINT width, UINT height, ID3D11ShaderResourceView* first,
              ID3D11ShaderResourceView* second = nullptr, ID3D11ShaderResourceView* motion = nullptr) {
        const D3D11_VIEWPORT viewport{0, 0, float(width), float(height), 0, 1};
        context->RSSetState(nullptr);
        context->RSSetViewports(1, &viewport);
        context->OMSetBlendState(nullptr, nullptr, UINT_MAX);
        context->OMSetDepthStencilState(nullptr, 0);
        context->OMSetRenderTargets(1, &target, nullptr);
        context->IASetInputLayout(nullptr);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context->VSSetShader(vertex_.Get(), nullptr, 0);
        context->GSSetShader(nullptr, nullptr, 0);
        context->PSSetShader(shader, nullptr, 0);
        context->PSSetSamplers(0, 1, sampler_.GetAddressOf());
        context->PSSetConstantBuffers(0, 1, constants_.GetAddressOf());
        ID3D11ShaderResourceView* inputs[]{first, second, motion};
        context->PSSetShaderResources(0, 3, inputs);
        context->Draw(3, 0);
        ID3D11ShaderResourceView* unbind[3]{};
        context->PSSetShaderResources(0, 3, unbind);
        context->OMSetRenderTargets(0, nullptr, nullptr);
    }

    ComPtr<ID3D11VertexShader> vertex_;
    ComPtr<ID3D11PixelShader> motion_shader_, midpoint_shader_, upscale_shader_, sharpen_shader_;
    ComPtr<ID3D11SamplerState> sampler_;
    ComPtr<ID3D11Buffer> constants_;
    Target motion_, midpoint_, enlarged_;
};
