#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <dcomp.h>
#include <dxgi1_3.h>
#include <wrl/client.h>

#include <algorithm>
#include <atomic>
#include <array>
#include <chrono>
#include <climits>
#include <cstdint>
#include <memory>
#include <mutex>
#include <thread>
#include <utility>

namespace {
using Microsoft::WRL::ComPtr;
using namespace std::chrono_literals;
using Clock = std::chrono::steady_clock;

void check(HRESULT hr) {
    if (FAILED(hr)) throw hr;
}

#include "video_effects.h"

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
    Clock::time_point arrived{};
    uint32_t sequence = 0;
    int clip_x = 0, clip_y = 0;
};

class Interpolation {
public:
    void reset() { *this = {}; }

    void select(const Frame& frame, bool enabled) {
        real_due = {};
        midpoint = false;
        gap_ = {};
        if (!enabled) {
            reset();
            return;
        }
        if (!previous_.texture || frame.arrived == Clock::time_point{} ||
            frame.sequence != previous_.sequence + 1 ||
            previous_.width != frame.width || previous_.height != frame.height) return;
        D3D11_TEXTURE2D_DESC previous{}, next{};
        previous_.texture->GetDesc(&previous);
        frame.texture->GetDesc(&next);
        if (previous.Width != next.Width || previous.Height != next.Height) return;
        gap_ = frame.arrived - previous_.arrived;
        const auto jitter = (std::max)(gap_, last_gap_) - (std::min)(gap_, last_gap_);
        midpoint = gap_ >= 24ms && gap_ <= 76ms && jitter <= gap_ / 3;
        // Carry fractional slots so a steady 17 Hz source alternates 3 and 4 presents.
        if (midpoint) {
            const double slots = std::chrono::duration<double>(gap_).count() * 60 + remainder_;
            count_ = std::clamp(int(slots), 2, 4);
            remainder_ = slots - int(slots);
            step_ = 1;
        }
    }

    ID3D11Texture2D* previous() const { return midpoint ? previous_.texture.Get() : nullptr; }

    void presented(const Frame& frame, bool enabled) {
        if (midpoint) {
            real_due = frame.arrived + gap_ * step_ / count_;
            midpoint = ++step_ < count_;
        } else if (enabled && frame.arrived != Clock::time_point{}) {
            previous_ = frame;
            last_gap_ = gap_;
        } else {
            reset();
        }
    }

    bool late(const Frame& frame, Clock::time_point now) const {
        return midpoint && now - frame.arrived > gap_ * step_ / count_;
    }

    float phase() const { return float(step_) / count_; }
    bool reuse_motion() const { return midpoint && step_ > 1; }
    bool midpoint = false;
    Clock::time_point real_due{};

private:
    int step_ = 1, count_ = 2;
    double remainder_ = 0.5;
    Frame previous_;
    Clock::duration last_gap_{};
    Clock::duration gap_{};
};

struct PresentStats {
    uint64_t completed = 0;
    uint64_t replaced = 0;
    uint64_t gaps_over_50_ms = 0;
    uint64_t gap_p95_us = 0;
    uint64_t gap_p99_us = 0;
    uint64_t gap_max_us = 0;
    uint64_t interpolated = 0;
    uint64_t upscaled = 0;
    uint64_t effect_fallbacks = 0;
    uint64_t late_midpoints = 0;
};

class Cadence {
public:
    void presented(bool interpolated, bool upscaled) {
        const auto now = Clock::now();
        ++stats_.completed;
        stats_.interpolated += interpolated;
        stats_.upscaled += upscaled;
        if (previous_ != Clock::time_point{}) {
            const auto gap = static_cast<uint64_t>(
                std::chrono::duration_cast<std::chrono::microseconds>(now - previous_).count());
            ++buckets_[std::lower_bound(bounds_.begin(), bounds_.end(), gap) - bounds_.begin()];
            stats_.gap_max_us = (std::max)(stats_.gap_max_us, gap);
            if (gap > 50'000) ++stats_.gaps_over_50_ms;
        }
        previous_ = now;
    }

    void late_midpoint() { ++stats_.late_midpoints; }

    void replaced() { ++stats_.replaced; }
    void effect_fallback() { ++stats_.effect_fallbacks; }
    void interrupt() { previous_ = {}; }

    PresentStats take() {
        auto result = std::exchange(stats_, {});
        result.gap_p95_us = percentile(95, result.gap_max_us);
        result.gap_p99_us = percentile(99, result.gap_max_us);
        buckets_.fill(0);
        return result;
    }

private:
    uint64_t percentile(uint64_t percent, uint64_t max) const {
        uint64_t count = 0;
        for (uint64_t bucket : buckets_) count += bucket;
        const auto rank = (count * percent + 99) / 100;
        uint64_t seen = 0;
        for (size_t i = 0; rank && i < bounds_.size(); ++i) {
            seen += buckets_[i];
            if (seen >= rank) return (std::min)(bounds_[i], max);
        }
        return max;
    }

    static constexpr std::array<uint64_t, 14> bounds_{
        4'000, 8'000, 12'000, 16'000, 17'000, 20'000, 25'000, 33'000,
        40'000, 50'000, 66'000, 100'000, 250'000, 500'000
    };
    Clock::time_point previous_{};
    PresentStats stats_{};
    std::array<uint64_t, bounds_.size() + 1> buckets_{};
};

class Signal {
public:
    Signal() : event_(CreateEventW(nullptr, FALSE, FALSE, nullptr)) {
        if (!event_) check(HRESULT_FROM_WIN32(GetLastError()));
    }
    ~Signal() { CloseHandle(event_); }
    void notify() const { SetEvent(event_); }
    HANDLE get() const { return event_; }

private:
    HANDLE event_;
};

class PresentTimer {
public:
    ~PresentTimer() { if (timer_) CloseHandle(timer_); }

    void wait(HANDLE wake, Clock::time_point due) {
        const auto delay = due - Clock::now();
        if (delay <= Clock::duration::zero()) return;
        if (!created_) {
            created_ = true;
            timer_ = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                                            SYNCHRONIZE | TIMER_MODIFY_STATE);
        }
        LARGE_INTEGER relative{};
        relative.QuadPart = -std::chrono::ceil<std::chrono::duration<int64_t, std::ratio<1, 10000000>>>(delay).count();
        if (timer_ && SetWaitableTimer(timer_, &relative, 0, nullptr, nullptr, FALSE)) {
            const HANDLE handles[]{wake, timer_};
            WaitForMultipleObjects(2, handles, FALSE, INFINITE);
        } else {
            WaitForSingleObject(wake, static_cast<DWORD>(std::chrono::ceil<std::chrono::milliseconds>(delay).count()));
        }
    }

private:
    HANDLE timer_ = nullptr;
    bool created_ = false;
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
        check(composition_->CreateVisual(&lower_));
        check(composition_->CreateVisual(&root_));
        check(root_->AddVisual(visual_.Get(), FALSE, nullptr));
        check(root_->AddVisual(lower_.Get(), TRUE, visual_.Get()));
    }

    bool show(IDXGISwapChain1* swap, const Frame& frame, UINT width, UINT height,
              const std::atomic<bool>& stopped, const std::atomic<bool>& visible) {
        std::lock_guard<std::mutex> lock(mutex_);
        if (stopped.load(std::memory_order_acquire) || !visible.load(std::memory_order_acquire)) {
            return false;
        }
        if (!attached_ || swap != swap_.Get() || x_ != frame.x || y_ != frame.y ||
            draw_width_ != frame.width || draw_height_ != frame.height || clip_x_ != frame.clip_x || clip_y_ != frame.clip_y) {
            D2D_MATRIX_3X2_F transform{};
            transform._11 = static_cast<float>(frame.width) / width;
            transform._22 = static_cast<float>(frame.height) / height;
            transform._31 = static_cast<float>(frame.x);
            transform._32 = static_cast<float>(frame.y);
            if (swap != swap_.Get()) check(visual_->SetContent(swap));
            check(visual_->SetTransform(transform));
            // Two regions of one swap chain leave the statistics panel to egui.
            clip_x_ = frame.clip_x;
            clip_y_ = frame.clip_y;
            const float w = float(width), h = float(height);
            const float x = std::clamp((clip_x_ - frame.x) / transform._11, 0.f, w);
            const float y = clip_y_ < 0 ? h : std::clamp((clip_y_ - frame.y) / transform._22, 0.f, h);
            check(visual_->SetClip(D2D_RECT_F{0, 0, w, y}));
            check(lower_->SetTransform(transform));
            check(lower_->SetContent(y < h && x > 0 ? swap : nullptr));
            check(lower_->SetClip(D2D_RECT_F{0, y, x, h}));
            if (!attached_) check(target_->SetRoot(root_.Get()));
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
        lower_.Reset();
        root_.Reset();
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
    ComPtr<IDCompositionVisual2> visual_, lower_, root_;
    int clip_x_ = 0, clip_y_ = 0;
    ComPtr<IDXGISwapChain1> swap_;
    int x_ = 0, y_ = 0, draw_width_ = 0, draw_height_ = 0;
    bool attached_ = false;
};

class SwapChain {
public:
    ~SwapChain() { clear(); }

    void configure(const Frame& frame, bool want_upscale) {
        auto* texture = frame.texture.Get();
        D3D11_TEXTURE2D_DESC desc{};
        if (!describe(texture, desc)) check(E_INVALIDARG);
        ComPtr<ID3D11Device> device;
        texture->GetDevice(&device);
        // A worker and its composition target are scoped to one decoder device.
        if (device_ && device.Get() != device_.Get()) check(E_INVALIDARG);
        source_width_ = desc.Width;
        source_height_ = desc.Height;
        shader_source_ = (desc.BindFlags & D3D11_BIND_SHADER_RESOURCE) != 0 &&
                         device->GetFeatureLevel() >= D3D_FEATURE_LEVEL_11_0;
        upscale_ = want_upscale && !effects_disabled_ && shader_source_ &&
                   frame.width <= 3840 && frame.height <= 2160 &&
                   static_cast<UINT>(frame.width) > source_width_ &&
                   static_cast<UINT>(frame.height) > source_height_;
        const auto width = upscale_ ? static_cast<UINT>(frame.width) : source_width_;
        const auto height = upscale_ ? static_cast<UINT>(frame.height) : source_height_;
        if (swap_ && width == width_ && height == height_) return;
        if (device->GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED) {
            check(DXGI_ERROR_UNSUPPORTED);
        }

        clear();
        device_ = std::move(device);
        width_ = width;
        height_ = height;
        device_->GetImmediateContext(&context_);
        check(context_.As(&threading_));
        threading_->SetMultithreadProtected(TRUE);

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

    bool upscaled() const { return upscale_; }
    bool can_interpolate() const {
        return shader_source_ && !effects_disabled_ && source_width_ <= 3840 && source_height_ <= 2160;
    }

    void disable_effects() {
        effects_disabled_ = true;
        effects_ = {};
        clear();
    }

    template<class Superseded>
    bool present(const Frame& frame, ID3D11Texture2D* midpoint_from,
                 const std::atomic<bool>& stopped, bool synchronized, float phase, bool reuse_motion, Superseded superseded) {
        if (!slot_ready_) {
            const DWORD ready = WaitForSingleObject(ready_, 0);
            if (ready == WAIT_TIMEOUT) return false;
            if (ready != WAIT_OBJECT_0) check(E_FAIL);
            slot_ready_ = true;
        }

        if (!copied_) {
            if (upscale_ || midpoint_from) {
                effects_.initialize(device_.Get());
                if (!render_target_) check(device_->CreateRenderTargetView(back_buffer_.Get(), nullptr, &render_target_));
                ContextLock lock(threading_.Get());
                effects_.draw(device_.Get(), context_.Get(), render_target_.Get(), midpoint_from,
                              frame.texture.Get(), source_width_, source_height_, width_, height_, upscale_, phase, reuse_motion);
            } else {
                context_->CopySubresourceRegion(back_buffer_.Get(), 0, 0, 0, 0, frame.texture.Get(), 0, nullptr);
            }
            copied_ = true;
        }
        if (stopped.load(std::memory_order_acquire)) return false;
        // A newer frame or a settings change may arrive while drawing or
        // retrying a busy back buffer. Do not submit a stale synthetic frame.
        if (midpoint_from && superseded()) {
            replace_frame();
            return false;
        }
        const HRESULT result = swap_->Present(synchronized ? 1 : 0, DXGI_PRESENT_DO_NOT_WAIT);
        if (result == DXGI_ERROR_WAS_STILL_DRAWING) return false;
        check(result);
        slot_ready_ = false;
        copied_ = false;
        return result == S_OK;
    }

    void wait_for_slot(HANDLE wake) {
        if (slot_ready_) {
            WaitForSingleObject(wake, 2);
            return;
        }
        const HANDLE handles[]{wake, ready_};
        const DWORD result = WaitForMultipleObjects(2, handles, FALSE, INFINITE);
        if (result == WAIT_OBJECT_0 + 1) slot_ready_ = true;
        else if (result != WAIT_OBJECT_0) check(HRESULT_FROM_WIN32(GetLastError()));
    }

    bool show(Overlay& overlay, const Frame& frame, const std::atomic<bool>& stopped,
              const std::atomic<bool>& visible) {
        return overlay.show(swap_.Get(), frame, width_, height_, stopped, visible);
    }

private:
    void clear() {
        slot_ready_ = false;
        copied_ = false;
        render_target_.Reset();
        back_buffer_.Reset();
        if (ready_) CloseHandle(std::exchange(ready_, nullptr));
        swap_.Reset();
        threading_.Reset();
        context_.Reset();
        device_.Reset();
        effects_.release_intermediates();
    }

    ComPtr<ID3D11Device> device_;
    ComPtr<ID3D11DeviceContext> context_;
    ComPtr<ID3D11Multithread> threading_;
    ComPtr<IDXGISwapChain1> swap_;
    ComPtr<ID3D11Texture2D> back_buffer_;
    ComPtr<ID3D11RenderTargetView> render_target_;
    VideoEffects effects_;
    HANDLE ready_ = nullptr;
    UINT width_ = 0, height_ = 0;
    UINT source_width_ = 0, source_height_ = 0;
    bool shader_source_ = false;
    bool upscale_ = false;
    bool effects_disabled_ = false;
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
        wake_.notify();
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
            if (discarded.texture) cadence_.replaced();
            visible_.store(true, std::memory_order_release);
            hidden_.store(false, std::memory_order_release);
        }
        wake_.notify();
        return true;
    }

    void hide() {
        Frame discarded;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            visible_.store(false, std::memory_order_release);
            discarded = std::exchange(pending_, {});
            cadence_.interrupt();
            ++effect_revision_;
        }
        wake_.notify();
    }

    void synchronize(bool enabled) noexcept {
        synchronized_.store(enabled, std::memory_order_release);
    }

    void effects(bool interpolate, bool upscale) {
        {
            std::lock_guard<std::mutex> lock(mutex_);
            if (interpolate == interpolate_ && upscale == upscale_) return;
            interpolate_ = interpolate;
            upscale_ = upscale;
            ++effect_revision_;
        }
        wake_.notify();
    }

    PresentStats take_stats() {
        std::lock_guard<std::mutex> lock(mutex_);
        return cadence_.take();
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
        PresentTimer timer;
        Interpolation interpolation;
        uint64_t revision = 0;
        bool configured = false;
        std::unique_lock<std::mutex> lock(mutex_);
        const auto visible = [this] { return visible_.load(std::memory_order_acquire); };
        while (!stopped()) {
            if (revision != effect_revision_) {
                revision = effect_revision_;
                interpolation.reset();
                configured = false;
            }
            if (!visible()) {
                if (!hidden()) {
                    lock.unlock();
                    frame = {};
                    interpolation.reset();
                    overlay_.hide();
                    lock.lock();
                    if (!visible()) hidden_.store(true, std::memory_order_release);
                }
                lock.unlock();
                WaitForSingleObject(wake_.get(), INFINITE);
                lock.lock();
                continue;
            } else if (pending_.texture) {
                auto next = std::exchange(pending_, {});
                if (frame.texture) cadence_.replaced();
                lock.unlock();
                frame = std::move(next);
                lock.lock();
                configured = false;
                if (revision != effect_revision_ || !visible()) continue;
            } else if (frame.texture) {
                if (interpolation.real_due > Clock::now()) {
                    lock.unlock();
                    timer.wait(wake_.get(), interpolation.real_due);
                    lock.lock();
                    continue;
                }
            } else {
                lock.unlock();
                WaitForSingleObject(wake_.get(), INFINITE);
                lock.lock();
                continue;
            }
            const bool interpolate = interpolate_;
            const bool upscale = upscale_;
            lock.unlock();
            bool presented = false;
            bool fallback = false;
            bool late_midpoint = false;
            bool obsolete = false;
            try {
                if (!configured) {
                    swap.configure(frame, upscale);
                    interpolation.select(frame, interpolate && swap.can_interpolate());
                    swap.replace_frame();
                    configured = true;
                }
                if (interpolation.late(frame, Clock::now())) {
                    interpolation.midpoint = false;
                    swap.replace_frame();
                    late_midpoint = true;
                }
                // The high-resolution timer already spaces phases. Forcing an extra
                // vblank here can queue a synthetic frame ahead of a newer real one.
                presented = !stopped() && visible() &&
                            swap.present(frame, interpolation.previous(), stopped_,
                                         synchronized_.load(std::memory_order_acquire),
                                         interpolation.phase(), interpolation.reuse_motion(), [&] {
                                             std::lock_guard<std::mutex> guard(mutex_);
                                             obsolete = pending_.texture || revision != effect_revision_ ||
                                                        !visible() || interpolation.late(frame, Clock::now());
                                             return obsolete;
                                         }) &&
                            swap.show(overlay_, frame, stopped_, visible_);
            } catch (HRESULT) {
                if (!swap.upscaled() && !interpolation.midpoint) throw;
                swap.disable_effects();
                interpolation.reset();
                configured = false;
                fallback = true;
            }
            const bool synthesized = interpolation.midpoint;
            if (presented) {
                interpolation.presented(frame, interpolate && swap.can_interpolate());
                if (!synthesized) frame = {};
            }
            lock.lock();
            if (fallback) cadence_.effect_fallback();
            if (late_midpoint) cadence_.late_midpoint();
            if (presented && visible()) {
                // Count completed presents, including the first visual commit.
                cadence_.presented(synthesized, swap.upscaled());
                const int previous = status();
                status_.store(previous == INT_MAX ? 1 : previous + 1, std::memory_order_release);
            }
            if (!presented && !obsolete && !fallback && !stopped() && visible() && !pending_.texture) {
                lock.unlock();
                swap.wait_for_slot(wake_.get());
                lock.lock();
            }
        }
    }

    Overlay overlay_;
    std::mutex mutex_;
    Signal wake_;
    Cadence cadence_;
    Frame pending_;
    bool interpolate_ = false;
    bool upscale_ = false;
    uint64_t effect_revision_ = 0;
    std::atomic<bool> stopped_{false};
    std::atomic<bool> finished_{false};
    std::atomic<bool> visible_{false};
    std::atomic<bool> hidden_{true};
    std::atomic<bool> synchronized_{false};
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
extern "C" int rcr_plane_present(void* ctx, void* texture, int x, int y, int width, int height,
                                 int new_frame, uint32_t sequence, int clip_x, int clip_y) noexcept {
    auto* plane = static_cast<PlaneHandle*>(ctx);
    auto* source = static_cast<ID3D11Texture2D*>(texture);
    D3D11_TEXTURE2D_DESC desc{};
    if (!plane || width <= 0 || height <= 0 || !describe(source, desc)) return 0;
    try {
        Frame frame;
        frame.texture = source;
        frame.clip_x = clip_x;
        frame.clip_y = clip_y;
        frame.x = x;
        frame.y = y;
        frame.width = width;
        frame.height = height;
        if (new_frame) {
            frame.arrived = Clock::now();
            frame.sequence = sequence;
        }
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

extern "C" void rcr_plane_synchronize(void* ctx, int enabled) noexcept {
    auto* plane = static_cast<PlaneHandle*>(ctx);
    if (plane) (*plane)->synchronize(enabled != 0);
}

extern "C" void rcr_plane_effects(void* ctx, int interpolate, int upscale) noexcept {
    auto* plane = static_cast<PlaneHandle*>(ctx);
    if (plane) (*plane)->effects(interpolate != 0, upscale != 0);
}

extern "C" void rcr_plane_take_stats(void* ctx, PresentStats* stats) noexcept {
    auto* plane = static_cast<PlaneHandle*>(ctx);
    if (plane && stats) *stats = (*plane)->take_stats();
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
