#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <dcomp.h>
#include <dxgi1_3.h>
#include <wrl/client.h>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <memory>
#include <mutex>
#include <thread>
#include <utility>

namespace {
using Microsoft::WRL::ComPtr;
using namespace std::chrono_literals;

void check(HRESULT hr) {
    if (FAILED(hr)) throw hr;
}

bool own_window(HWND hwnd) {
    DWORD pid = 0;
    return GetWindowThreadProcessId(hwnd, &pid) && pid == GetCurrentProcessId() &&
           GetAncestor(hwnd, GA_ROOT) == hwnd;
}

bool describe(ID3D11Texture2D* texture, D3D11_TEXTURE2D_DESC& desc) {
    if (!texture) return false;
    texture->GetDesc(&desc);
    return desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM && desc.SampleDesc.Count == 1 &&
           desc.Width && desc.Height && desc.Usage != D3D11_USAGE_STAGING;
}

struct Frame {
    ComPtr<ID3D11Texture2D> texture;
    int x = 0, y = 0, width = 0, height = 0;
};

struct Apartment {
    Apartment() { check(CoInitializeEx(nullptr, COINIT_MULTITHREADED)); }
    ~Apartment() { CoUninitialize(); }
};

class Visual {
public:
    ~Visual() { clear(); }

    void configure(HWND hwnd, ID3D11Texture2D* texture) {
        D3D11_TEXTURE2D_DESC desc{};
        if (!own_window(hwnd) || !describe(texture, desc)) check(E_INVALIDARG);
        ComPtr<ID3D11Device> device;
        texture->GetDevice(&device);
        if (device.Get() == device_.Get() && desc.Width == width_ && desc.Height == height_) return;
        if (device->GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED) {
            check(DXGI_ERROR_UNSUPPORTED);
        }

        clear();
        device_ = std::move(device);
        width_ = desc.Width;
        height_ = desc.Height;
        device_->GetImmediateContext(&context_);
        ComPtr<ID3D11Multithread> threading;
        check(context_.As(&threading));
        threading->SetMultithreadProtected(TRUE);

        ComPtr<IDXGIDevice> dxgi;
        ComPtr<IDXGIAdapter> adapter;
        ComPtr<IDXGIFactory2> factory;
        check(device_.As(&dxgi));
        check(dxgi->GetAdapter(&adapter));
        check(adapter->GetParent(IID_PPV_ARGS(&factory)));
        check(factory->MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER));

        DXGI_SWAP_CHAIN_DESC1 swap{};
        swap.Width = width_;
        swap.Height = height_;
        swap.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        swap.SampleDesc.Count = 1;
        swap.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
        swap.BufferCount = 2;
        swap.Scaling = DXGI_SCALING_STRETCH;
        swap.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
        swap.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
        swap.Flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
        check(factory->CreateSwapChainForComposition(device_.Get(), &swap, nullptr, &swap_));
        ComPtr<IDXGISwapChain2> latency;
        check(swap_.As(&latency));
        check(latency->SetMaximumFrameLatency(1));
        ready_ = latency->GetFrameLatencyWaitableObject();
        if (!ready_) check(E_FAIL);
        check(swap_->GetBuffer(0, IID_PPV_ARGS(&back_buffer_)));

        check(DCompositionCreateDevice(dxgi.Get(), IID_PPV_ARGS(&composition_)));
        check(composition_->CreateTargetForHwnd(hwnd, TRUE, &target_));
        check(composition_->CreateVisual(&visual_));
        check(visual_->SetContent(swap_.Get()));
    }

    bool present(const Frame& frame) {
        if (!slot_ready_) {
            const DWORD ready = WaitForSingleObject(ready_, 0);
            if (ready == WAIT_TIMEOUT) return false;
            if (ready != WAIT_OBJECT_0) check(E_FAIL);
            slot_ready_ = true;
        }

        context_->CopySubresourceRegion(back_buffer_.Get(), 0, 0, 0, 0, frame.texture.Get(), 0, nullptr);
        const HRESULT result = swap_->Present(0, DXGI_PRESENT_DO_NOT_WAIT);
        if (result == DXGI_ERROR_WAS_STILL_DRAWING) return false;
        check(result);
        slot_ready_ = false;
        if (!attached_ || x_ != frame.x || y_ != frame.y ||
            draw_width_ != frame.width || draw_height_ != frame.height) {
            D2D_MATRIX_3X2_F transform{};
            transform._11 = static_cast<float>(frame.width) / width_;
            transform._22 = static_cast<float>(frame.height) / height_;
            transform._31 = static_cast<float>(frame.x);
            transform._32 = static_cast<float>(frame.y);
            check(visual_->SetTransform(transform));
            if (!attached_) check(target_->SetRoot(visual_.Get()));
            check(composition_->Commit());
            attached_ = true;
            x_ = frame.x;
            y_ = frame.y;
            draw_width_ = frame.width;
            draw_height_ = frame.height;
        }
        return true;
    }

private:
    void clear() {
        if (target_) {
            target_->SetRoot(nullptr);
            composition_->Commit();
        }
        attached_ = false;
        slot_ready_ = false;
        visual_.Reset();
        target_.Reset();
        composition_.Reset();
        back_buffer_.Reset();
        if (ready_) CloseHandle(std::exchange(ready_, nullptr));
        swap_.Reset();
        context_.Reset();
        device_.Reset();
    }

    ComPtr<ID3D11Device> device_;
    ComPtr<ID3D11DeviceContext> context_;
    ComPtr<IDXGISwapChain1> swap_;
    ComPtr<ID3D11Texture2D> back_buffer_;
    ComPtr<IDCompositionDevice> composition_;
    ComPtr<IDCompositionTarget> target_;
    ComPtr<IDCompositionVisual> visual_;
    HANDLE ready_ = nullptr;
    UINT width_ = 0, height_ = 0;
    int x_ = 0, y_ = 0, draw_width_ = 0, draw_height_ = 0;
    bool attached_ = false;
    bool slot_ready_ = false;
};

class Plane {
public:
    Plane(HWND hwnd, ID3D11Texture2D* texture)
        : hwnd_(hwnd), initial_(texture), worker_([this] { run(); }) {}

    ~Plane() {
        {
            std::lock_guard<std::mutex> lock(mutex_);
            stop_ = true;
        }
        wake_.notify_one();
        worker_.join();
    }

    bool submit(Frame frame) {
        Frame discarded;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            if (status() < 0) return false;
            discarded = std::exchange(pending_, std::move(frame));
        }
        wake_.notify_one();
        return true;
    }

    int status() const noexcept {
        return status_.load(std::memory_order_acquire);
    }

private:
    void run() {
        try {
            Apartment apartment;
            Visual visual;
            visual.configure(hwnd_, initial_.Get());
            initial_.Reset();
            Frame frame;
            std::unique_lock<std::mutex> lock(mutex_);
            while (!stop_) {
                if (pending_.texture) {
                    auto next = std::exchange(pending_, {});
                    lock.unlock();
                    frame = std::move(next);
                } else if (frame.texture) {
                    lock.unlock();
                } else {
                    wake_.wait(lock, [this] { return stop_ || pending_.texture; });
                    continue;
                }

                visual.configure(hwnd_, frame.texture.Get());
                const bool submitted = visual.present(frame);
                if (submitted) {
                    status_.store(1, std::memory_order_release);
                    frame = {};
                }
                lock.lock();
                if (!submitted) {
                    wake_.wait_for(lock, 2ms, [this] { return stop_ || pending_.texture; });
                }
            }
        } catch (...) {
            Frame discarded;
            {
                std::lock_guard<std::mutex> lock(mutex_);
                status_.store(-1, std::memory_order_release);
                discarded = std::exchange(pending_, {});
            }
            initial_.Reset();
        }
    }

    HWND hwnd_;
    ComPtr<ID3D11Texture2D> initial_;
    std::mutex mutex_;
    std::condition_variable wake_;
    Frame pending_;
    bool stop_ = false;
    std::atomic<int> status_{0};
    std::thread worker_;
};
}  // namespace

// The HWND must live until free returns. The texture is used to select the
// device and initial size. Initialization and presentation run on the worker.
extern "C" void* rcr_plane_new(void* hwnd, void* texture) noexcept {
    auto* window = static_cast<HWND>(hwnd);
    auto* source = static_cast<ID3D11Texture2D*>(texture);
    D3D11_TEXTURE2D_DESC desc{};
    if (!own_window(window) || !describe(source, desc)) return nullptr;
    try {
        return new Plane(window, source);
    } catch (...) {
        return nullptr;
    }
}

// 1 means queued. The worker holds a COM reference and may replace an older
// queued frame. The producer must finish issuing writes before submission
// and leave the submitted resource immutable. Worker failures are reported
// as 0 on the next call. Coordinates are in HWND client pixels.
extern "C" int rcr_plane_present(void* ctx, void* texture, int x, int y, int width, int height) noexcept {
    auto* plane = static_cast<Plane*>(ctx);
    auto* source = static_cast<ID3D11Texture2D*>(texture);
    D3D11_TEXTURE2D_DESC desc{};
    if (!plane || width <= 0 || height <= 0 || !describe(source, desc)) return 0;
    try {
        Frame frame;
        frame.texture = source;
        frame.x = x;
        frame.y = y;
        frame.width = width;
        frame.height = height;
        return plane->submit(std::move(frame)) ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

// Startup includes waiting for the first successful Present and visual commit.
extern "C" int rcr_plane_status(void* ctx) noexcept {
    auto* plane = static_cast<Plane*>(ctx);
    return plane ? plane->status() : -1;
}

// Serialize teardown with callers. Join after the worker commits a null root.
extern "C" void rcr_plane_free(void* ctx) noexcept {
    delete static_cast<Plane*>(ctx);
}
