#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <dcomp.h>
#include <dxgi1_3.h>
#include <wrl/client.h>

#include <atomic>
#include <chrono>
#include <climits>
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
    return GetWindowThreadProcessId(hwnd, &pid) == GetCurrentThreadId() &&
           pid == GetCurrentProcessId() &&
           GetAncestor(hwnd, GA_ROOT) == hwnd;
}

bool describe(ID3D11Texture2D* texture, D3D11_TEXTURE2D_DESC& desc) {
    if (!texture) return false;
    texture->GetDesc(&desc);
    return desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM && desc.SampleDesc.Count == 1 &&
           desc.SampleDesc.Quality == 0 && desc.MipLevels == 1 && desc.ArraySize == 1 &&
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

class Overlay {
public:
    void bind(HWND hwnd) {
        // Bind on the HWND's owning thread. No asynchronous job keeps or
        // resolves the HWND after this point, including after window destruction.
        check(DCompositionCreateDevice2(nullptr, IID_PPV_ARGS(&composition_)));
        check(composition_->CreateTargetForHwnd(hwnd, TRUE, &target_));
        check(composition_->CreateVisual(&visual_));
    }

    bool show(IDXGISwapChain1* swap, const Frame& frame, UINT width, UINT height,
              const std::atomic<bool>& stopped, const std::atomic<bool>& visible) {
        std::lock_guard<std::mutex> lock(mutex_);
        if (stopped.load(std::memory_order_acquire) || !visible.load(std::memory_order_acquire)) {
            return false;
        }
        if (!attached_ || swap != swap_.Get() || x_ != frame.x || y_ != frame.y ||
            draw_width_ != frame.width || draw_height_ != frame.height) {
            D2D_MATRIX_3X2_F transform{};
            transform._11 = static_cast<float>(frame.width) / width;
            transform._22 = static_cast<float>(frame.height) / height;
            transform._31 = static_cast<float>(frame.x);
            transform._32 = static_cast<float>(frame.y);
            if (swap != swap_.Get()) check(visual_->SetContent(swap));
            check(visual_->SetTransform(transform));
            if (!attached_) check(target_->SetRoot(visual_.Get()));
            check(composition_->Commit());
            attached_ = true;
            swap_ = swap;
            x_ = frame.x;
            y_ = frame.y;
            draw_width_ = frame.width;
            draw_height_ = frame.height;
        }
        return true;
    }

    void hide() {
        std::lock_guard<std::mutex> lock(mutex_);
        if (!attached_) return;
        check(target_->SetRoot(nullptr));
        check(composition_->Commit());
        attached_ = false;
    }

    void clear() {
        std::lock_guard<std::mutex> lock(mutex_);
        if (target_) {
            target_->SetRoot(nullptr);
            composition_->Commit();
        }
        attached_ = false;
        visual_.Reset();
        target_.Reset();
        composition_.Reset();
        swap_.Reset();
    }

private:
    // Only compositor calls use this lock. A blocked D3D copy or Present
    // must not keep the retirement task from removing the old root.
    std::mutex mutex_;
    ComPtr<IDCompositionDesktopDevice> composition_;
    ComPtr<IDCompositionTarget> target_;
    ComPtr<IDCompositionVisual2> visual_;
    ComPtr<IDXGISwapChain1> swap_;
    int x_ = 0, y_ = 0, draw_width_ = 0, draw_height_ = 0;
    bool attached_ = false;
};

class SwapChain {
public:
    ~SwapChain() { clear(); }

    void configure(ID3D11Texture2D* texture) {
        D3D11_TEXTURE2D_DESC desc{};
        if (!describe(texture, desc)) check(E_INVALIDARG);
        ComPtr<ID3D11Device> device;
        texture->GetDevice(&device);
        // A worker and its composition target are scoped to one decoder device.
        if (device_ && device.Get() != device_.Get()) check(E_INVALIDARG);
        if (desc.Width == width_ && desc.Height == height_) return;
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
    }

    void replace_frame() { copied_ = false; }

    bool present(const Frame& frame, const std::atomic<bool>& stopped) {
        if (!slot_ready_) {
            const DWORD ready = WaitForSingleObject(ready_, 0);
            if (ready == WAIT_TIMEOUT) return false;
            if (ready != WAIT_OBJECT_0) check(E_FAIL);
            slot_ready_ = true;
        }

        if (!copied_) {
            context_->CopySubresourceRegion(back_buffer_.Get(), 0, 0, 0, 0, frame.texture.Get(), 0, nullptr);
            copied_ = true;
        }
        if (stopped.load(std::memory_order_acquire)) return false;
        const HRESULT result = swap_->Present(0, DXGI_PRESENT_DO_NOT_WAIT);
        if (result == DXGI_ERROR_WAS_STILL_DRAWING) return false;
        check(result);
        slot_ready_ = false;
        copied_ = false;
        return result == S_OK;
    }

    bool show(Overlay& overlay, const Frame& frame, const std::atomic<bool>& stopped,
              const std::atomic<bool>& visible) {
        return overlay.show(swap_.Get(), frame, width_, height_, stopped, visible);
    }

private:
    void clear() {
        slot_ready_ = false;
        copied_ = false;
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
    HANDLE ready_ = nullptr;
    UINT width_ = 0, height_ = 0;
    bool slot_ready_ = false;
    bool copied_ = false;
};

class Plane : public std::enable_shared_from_this<Plane> {
public:
    explicit Plane(HWND hwnd) { overlay_.bind(hwnd); }

    void start() {
        std::thread([self = shared_from_this()] { self->run(); }).detach();
    }

    void stop() {
        {
            std::lock_guard<std::mutex> lock(mutex_);
            if (stopped_.exchange(true, std::memory_order_acq_rel) || finished()) return;
        }
        wake_.notify_one();
        // Also detach independently of the swap-chain worker. If it is blocked
        // inside DXGI, the old topmost visual still needs to be taken down.
        try {
            std::thread([self = shared_from_this()] {
                try {
                    Apartment apartment;
                    self->overlay_.clear();
                } catch (...) {
                    // The presentation worker also clears on exit.
                }
            }).detach();
        } catch (...) {
            // The presentation worker was already signalled.
        }
    }

    bool submit(Frame frame) {
        Frame discarded;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            if (stopped_.load(std::memory_order_acquire) || status() < 0) return false;
            discarded = std::exchange(pending_, std::move(frame));
            visible_.store(true, std::memory_order_release);
            hidden_.store(false, std::memory_order_release);
        }
        wake_.notify_one();
        return true;
    }

    void hide() {
        Frame discarded;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            visible_.store(false, std::memory_order_release);
            discarded = std::exchange(pending_, {});
        }
        wake_.notify_one();
    }

    bool hidden() const noexcept {
        return hidden_.load(std::memory_order_acquire);
    }

    int status() const noexcept {
        return status_.load(std::memory_order_acquire);
    }

    bool finished() const noexcept {
        return finished_.load(std::memory_order_acquire);
    }

private:
    void run() noexcept {
        try {
            Apartment apartment;
            SwapChain swap;
            try {
                present_frames(swap);
            } catch (HRESULT error) {
                const bool device_lost = error == DXGI_ERROR_DEVICE_REMOVED ||
                                         error == DXGI_ERROR_DEVICE_RESET ||
                                         error == DXGI_ERROR_DEVICE_HUNG ||
                                         error == DXGI_ERROR_DRIVER_INTERNAL_ERROR;
                status_.store(device_lost ? -2 : -1, std::memory_order_release);
            } catch (...) {
                status_.store(-1, std::memory_order_release);
            }
            overlay_.clear();
        } catch (...) {
            status_.store(-1, std::memory_order_release);
        }
        Frame discarded;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            discarded = std::exchange(pending_, {});
        }
        discarded = {};
        finished_.store(true, std::memory_order_release);
    }

    void present_frames(SwapChain& swap) {
        const auto stopped = [this] { return stopped_.load(std::memory_order_acquire); };
        Frame frame;
        std::unique_lock<std::mutex> lock(mutex_);
        const auto visible = [this] { return visible_.load(std::memory_order_acquire); };
        while (!stopped()) {
            if (!visible()) {
                if (!hidden()) {
                    lock.unlock();
                    frame = {};
                    overlay_.hide();
                    lock.lock();
                    if (!visible()) hidden_.store(true, std::memory_order_release);
                }
                wake_.wait(lock, [&] { return stopped() || visible(); });
                continue;
            } else if (pending_.texture) {
                auto next = std::exchange(pending_, {});
                lock.unlock();
                frame = std::move(next);
                swap.configure(frame.texture.Get());
                swap.replace_frame();
            } else if (frame.texture) {
                lock.unlock();
            } else {
                wake_.wait(lock, [&] { return stopped() || !visible() || pending_.texture; });
                continue;
            }
            const bool presented = !stopped() && visible() && swap.present(frame, stopped_) &&
                                   swap.show(overlay_, frame, stopped_, visible_);
            if (presented) {
                // Count completed presents, including the first visual commit.
                const int previous = status();
                status_.store(previous == INT_MAX ? 1 : previous + 1, std::memory_order_release);
                frame = {};
            }
            lock.lock();
            if (!presented) {
                wake_.wait_for(lock, 2ms, [&] { return stopped() || !visible() || pending_.texture; });
            }
        }
    }

    Overlay overlay_;
    std::mutex mutex_;
    std::condition_variable wake_;
    Frame pending_;
    std::atomic<bool> stopped_{false};
    std::atomic<bool> finished_{false};
    std::atomic<bool> visible_{false};
    std::atomic<bool> hidden_{true};
    std::atomic<int> status_{0};
};
using PlaneHandle = std::shared_ptr<Plane>;
}  // namespace

// The first queued texture selects the device and dimensions on the worker.
extern "C" void* rcr_plane_new(void* hwnd) noexcept {
    auto* window = static_cast<HWND>(hwnd);
    if (!own_window(window)) return nullptr;
    try {
        auto handle = std::make_unique<PlaneHandle>(std::make_shared<Plane>(window));
        (*handle)->start();
        return handle.release();
    } catch (...) {
        return nullptr;
    }
}

// 1 means queued. The worker holds a COM reference and may replace an older
// queued frame. The producer must finish issuing writes before submission
// and leave the submitted resource immutable. Worker failures are reported
// as 0 on the next call. Coordinates are in HWND client pixels.
extern "C" int rcr_plane_present(void* ctx, void* texture, int x, int y, int width, int height) noexcept {
    auto* plane = static_cast<PlaneHandle*>(ctx);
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
        return (*plane)->submit(std::move(frame)) ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

// -2 on device loss, -1 on other failures, zero during startup, then a rolling Present count.
extern "C" int rcr_plane_status(void* ctx) noexcept {
    auto* plane = static_cast<PlaneHandle*>(ctx);
    return plane ? (*plane)->status() : -1;
}

extern "C" void rcr_plane_stop(void* ctx) noexcept {
    auto* plane = static_cast<PlaneHandle*>(ctx);
    if (plane) (*plane)->stop();
}

extern "C" void rcr_plane_hide(void* ctx) noexcept {
    auto* plane = static_cast<PlaneHandle*>(ctx);
    if (plane) (*plane)->hide();
}

extern "C" int rcr_plane_hidden(void* ctx) noexcept {
    auto* plane = static_cast<PlaneHandle*>(ctx);
    return !plane || (*plane)->hidden();
}

extern "C" int rcr_plane_finished(void* ctx) noexcept {
    auto* plane = static_cast<PlaneHandle*>(ctx);
    return !plane || (*plane)->finished();
}

// The worker retains its own reference. The caller never waits for DXGI or
// DComp to return, even when dropping the last external handle.
extern "C" void rcr_plane_free(void* ctx) noexcept {
    rcr_plane_stop(ctx);
    delete static_cast<PlaneHandle*>(ctx);
}
