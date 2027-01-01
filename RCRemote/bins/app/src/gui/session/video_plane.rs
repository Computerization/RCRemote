//! Session-local presentation queue. Decoder submissions never wait for an egui
//! pass or for VSync; the native worker owns the swap chain and a single slot.
use crate::client::FrameInfo;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

const START_TIMEOUT: Duration = Duration::from_secs(1);
const RETIRE_TIMEOUT: Duration = Duration::from_secs(1);

unsafe extern "C" {
    fn rcr_plane_new(hwnd: *mut c_void) -> *mut c_void;
    fn rcr_plane_present(
        ctx: *mut c_void,
        texture: *mut c_void,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        new_frame: i32,
        sequence: u32,
        clip_x: i32,
        clip_y: i32,
    ) -> i32;
    fn rcr_plane_status(ctx: *mut c_void) -> i32;
    fn rcr_plane_synchronize(ctx: *mut c_void, enabled: i32);
    fn rcr_plane_effects(ctx: *mut c_void, interpolate: i32, upscale: i32);
    fn rcr_plane_take_stats(ctx: *mut c_void, stats: *mut PresentStats);
    fn rcr_plane_stop(ctx: *mut c_void);
    fn rcr_plane_hide(ctx: *mut c_void);
    fn rcr_plane_hidden(ctx: *mut c_void) -> i32;
    fn rcr_plane_finished(ctx: *mut c_void) -> i32;
    fn rcr_plane_free(ctx: *mut c_void);
}

struct Worker {
    handle: NonNull<c_void>,
    device: ID3D11Device,
    reported_at: Instant,
    effect_pressure: Option<Instant>,
    rates: Option<(f64, f64)>,
}

#[repr(C)]
#[derive(Default)]
struct PresentStats {
    completed: u64,
    replaced: u64,
    gaps_over_50_ms: u64,
    gap_p95_us: u64,
    gap_p99_us: u64,
    gap_max_us: u64,
    interpolated: u64,
    upscaled: u64,
    effect_fallbacks: u64,
    late_midpoints: u64,
}
// Public calls exchange COM references and signal the native worker. Calls
// on the handle, including dropping it, are serialized by the plane mutex.
unsafe impl Send for Worker {}
impl Worker {
    fn report(&mut self, video_session: u32, epoch: u32, frame_id: u32) {
        let elapsed = self.reported_at.elapsed();
        if elapsed < Duration::from_secs(2) {
            return;
        }
        self.reported_at = Instant::now();
        let mut stats = PresentStats::default();
        unsafe { rcr_plane_take_stats(self.handle.as_ptr(), &mut stats) };
        let PresentStats {
            completed, replaced, gaps_over_50_ms, gap_p95_us, gap_p99_us, gap_max_us,
            interpolated, upscaled, effect_fallbacks, late_midpoints,
        } = stats;
        self.rates = (completed > 0).then(|| (
            completed as f64 / elapsed.as_secs_f64(),
            interpolated as f64 / elapsed.as_secs_f64(),
        ));
        let effects_active = interpolated != 0 || upscaled != 0 || late_midpoints != 0;
        let overwhelmed = effects_active && (late_midpoints >= 3
            || (replaced >= 3 && replaced.saturating_mul(4) > completed));
        if overwhelmed || effect_fallbacks != 0 {
            self.effect_pressure = Some(self.reported_at);
        }
        if completed != 0 || replaced != 0 || effect_fallbacks != 0 {
            let fps = completed as f64 / elapsed.as_secs_f64();
            rcremote::info!("video_present video_session=0x{video_session:08x} epoch={epoch} frame_id={frame_id} elapsed_ms={} fps={fps:.1} frames={completed} replaced={replaced} gaps_over_50_ms={gaps_over_50_ms} gap_p95_us={gap_p95_us} gap_p99_us={gap_p99_us} gap_max_us={gap_max_us} interpolated={interpolated} upscaled={upscaled} effect_fallbacks={effect_fallbacks} late_midpoints={late_midpoints}", elapsed.as_millis());
        }
    }

    fn status(&self) -> i32 {
        unsafe { rcr_plane_status(self.handle.as_ptr()) }
    }

    fn finished(&self) -> bool {
        unsafe { rcr_plane_finished(self.handle.as_ptr()) != 0 }
    }

    fn stop(&self) {
        unsafe { rcr_plane_stop(self.handle.as_ptr()) }
    }

    fn hide(&self) {
        unsafe { rcr_plane_hide(self.handle.as_ptr()) }
    }

    fn hidden(&self) -> bool {
        unsafe { rcr_plane_hidden(self.handle.as_ptr()) != 0 }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        unsafe { rcr_plane_free(self.handle.as_ptr()) }
    }
}

#[derive(Default)]
struct Progress {
    last: Option<(Instant, i32)>,
    stalled_since: Option<Instant>,
}

impl Progress {
    // Sample only new submissions. An idle desktop or a paused session
    // has no obligation to advance the swap chain.
    fn stalled(&mut self, now: Instant, presented: i32) -> bool {
        let previous = self.last.replace((now, presented));
        if presented <= 0
            || previous.is_none_or(|(at, count)| {
                presented != count || now.duration_since(at) > Duration::from_millis(750)
            })
        {
            self.stalled_since = None;
            return false;
        }
        now.duration_since(*self.stalled_since.get_or_insert(now)) >= Duration::from_millis(1500)
    }
}

#[test]
fn only_continuous_submissions_without_present_trigger_recovery() {
    let mut progress = Progress::default();
    let start = Instant::now();
    for (ms, count, stalled) in [
        (0, 0, false),
        (500, 0, false),
        (1000, 1, false),
        (1500, 1, false),
        (2000, 2, false),
        (2500, 2, false),
        (10000, 2, false),
        (10500, 2, false),
        (11000, 2, false),
        (11500, 2, false),
        (12000, 2, true),
        (12010, 3, false),
        (12020, 1, false),
    ] {
        assert_eq!(
            progress.stalled(start + Duration::from_millis(ms), count),
            stalled
        );
    }
}

#[derive(Default)]
pub(super) struct Plane {
    pub(super) stats_corner: Option<[i32; 2]>,
    progress: Progress,
    worker: Option<Worker>,
    retiring: Option<(Worker, Instant)>,
    rect: [i32; 4],
    hwnd: usize,
    awaiting_present: Option<(Instant, i32)>,
    hidden_since: Option<Instant>,
    failed_device: Option<ID3D11Device>,
    cpu_fallback: bool,
    connected: bool,
    synchronized: bool,
    interpolate: bool,
    upscale: bool,
    latest: Option<Surface>,
}

struct Surface {
    texture: ID3D11Texture2D,
    device: ID3D11Device,
}

pub(super) enum Presentation {
    Empty,
    Pending,
    Direct,
    Composited(ID3D11Texture2D),
    Cpu,
}

impl Plane {
    pub(super) fn allows_direct(&self) -> bool {
        !self.cpu_fallback && self.latest.as_ref().is_some_and(|surface| {
            self.failed_device.as_ref() != Some(&surface.device)
        })
    }

    pub(super) fn set_effects(&mut self, interpolate: bool, upscale: bool) {
        if (self.interpolate, self.upscale) == (interpolate, upscale) { return; }
        self.interpolate = interpolate;
        self.upscale = upscale;
        if let Some(worker) = &self.worker {
            unsafe { rcr_plane_effects(worker.handle.as_ptr(), i32::from(interpolate), i32::from(upscale)) };
        }
        if self.hidden_since.is_none() {
            if let Some(texture) = self.latest.as_ref().map(|surface| surface.texture.clone()) {
                self.send(&texture, None);
            }
        }
    }

    pub(super) fn rates(&self) -> Option<(f64, f64)> {
        let worker = self.worker.as_ref()?;
        worker.rates.filter(|_| self.hidden_since.is_none() && worker.reported_at.elapsed() < Duration::from_secs(3))
    }

    pub(super) fn effect_pressure(&self) -> Option<Instant> {
        self.worker.as_ref()?.effect_pressure
    }

    pub(super) fn synchronize(&mut self, enabled: bool) {
        self.synchronized = enabled;
        if let Some(worker) = &self.worker {
            unsafe { rcr_plane_synchronize(worker.handle.as_ptr(), i32::from(enabled)) };
        }
    }

    pub(super) fn suspend(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stop();
            self.retiring = Some((worker, Instant::now()));
        }
        self.progress = Progress::default();
        self.awaiting_present = None;
        self.hidden_since = None;
    }

    pub(super) fn disconnect(&mut self) {
        self.connected = false;
        self.latest = None;
        self.suspend();
        self.retiring = None;
        self.failed_device = None;
    }

    fn fail(&mut self, status: i32) {
        self.failed_device = self.worker.as_ref().map(|worker| worker.device.clone());
        self.cpu_fallback |= status == -2;
        self.suspend();
        rcremote::warn2!("[video] native presentation failed status={status}");
    }

    fn send(&mut self, texture: &ID3D11Texture2D, sequence: Option<u32>) {
        let Some(worker) = &self.worker else { return };
        let status = worker.status();
        if status < 0 {
            self.fail(status);
        } else if sequence.is_some() && self.progress.stalled(Instant::now(), status) {
            rcremote::warn2!("[video] native_present_stalled completed={status} switching_to_cpu");
            self.fail(-2);
        } else {
            let [x, y, w, h] = self.rect;
            let [cx, cy] = self.stats_corner.unwrap_or([-1, -1]);
            let queued = unsafe {
                rcr_plane_present(worker.handle.as_ptr(), texture.as_raw(), x, y, w, h,
                                  i32::from(sequence.is_some()), sequence.unwrap_or_default(), cx, cy)
            };
            if queued != 1 {
                self.fail(worker.status().min(-1));
            }
        }
    }

    fn receive(&mut self, texture: Option<&ID3D11Texture2D>, sequence: u32) {
        if !self.connected || self.cpu_fallback {
            return;
        }
        let Some(texture) = texture else {
            self.latest = None;
            self.suspend();
            return;
        };
        let Ok(device) = (unsafe { texture.GetDevice() }) else {
            self.latest = None;
            self.fail(-2);
            return;
        };
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.device != device)
        {
            self.suspend();
        }
        if self.hidden_since.is_none() {
            self.send(texture, Some(sequence));
        }
        self.latest = Some(Surface {
            texture: texture.clone(),
            device,
        });
    }

    pub(super) fn connect(slot: &Arc<Mutex<Self>>, handle: &crate::client::ClientHandle) {
        slot.lock().unwrap().connected = true;
        let weak = Arc::downgrade(slot);
        handle.set_video_sink(Some(Arc::new(move |frame: Option<&FrameInfo>| {
            let Some(slot) = weak.upgrade() else { return };
            let mut slot = slot.lock().unwrap();
            slot.receive(frame.and_then(|frame| frame.gpu_texture.as_ref()), frame.map_or(0, |frame| frame.frame_id));
            if let (Some(frame), Some(worker)) = (frame, &mut slot.worker) {
                worker.report(frame.session as u32, frame.epoch, frame.frame_id);
            }
        })));
    }

    // The UI supplies geometry. Once connected, both presentation paths use
    // the sink's texture, including its empty state after an invalidation.
    pub(super) fn paint(
        &mut self,
        hwnd: usize,
        rect: [i32; 4],
        direct: bool,
        ui_texture: &ID3D11Texture2D,
    ) -> Presentation {
        let direct = direct && hwnd != 0 && rect[2] > 0 && rect[3] > 0;
        if self.hwnd != hwnd {
            self.suspend();
        }
        if let Some(worker) = &self.worker {
            let status = worker.status();
            if status < 0 {
                self.fail(status);
            }
        }
        if let Some(result) = self.poll_retirement() {
            return result;
        }
        if !self.connected {
            return Presentation::Composited(ui_texture.clone());
        }
        let Some(surface) = &self.latest else {
            return Presentation::Empty;
        };
        let texture = surface.texture.clone();
        let device = surface.device.clone();
        if !direct {
            if let Some(worker) = &self.worker {
                let since = self.hidden_since.get_or_insert_with(|| {
                    worker.hide();
                    self.progress = Progress::default();
                    self.awaiting_present = None;
                    Instant::now()
                });
                if !worker.hidden() {
                    if since.elapsed() >= RETIRE_TIMEOUT {
                        rcremote::warn2!("[video] native_present_hide_timeout switching_to_cpu");
                        self.fail(-2);
                        return Presentation::Cpu;
                    }
                    return Presentation::Pending;
                }
            }
            return Presentation::Composited(texture);
        }
        if self.failed_device.as_ref() == Some(&device) {
            return Presentation::Composited(texture);
        }

        self.hwnd = hwnd;
        let resized = std::mem::replace(&mut self.rect, rect) != rect;
        let create = self.worker.is_none();
        let resume = self.hidden_since.take().is_some();
        if create {
            let Some(handle) = NonNull::new(unsafe { rcr_plane_new(hwnd as *mut _) }) else {
                self.failed_device = Some(device);
                return Presentation::Composited(texture);
            };
            self.failed_device = None;
            unsafe { rcr_plane_synchronize(handle.as_ptr(), i32::from(self.synchronized)) };
            unsafe { rcr_plane_effects(handle.as_ptr(), i32::from(self.interpolate), i32::from(self.upscale)) };
            self.worker = Some(Worker { handle, device, reported_at: Instant::now(), effect_pressure: None, rates: None });
        }
        if resume {
            if let Some(worker) = &mut self.worker {
                unsafe { rcr_plane_take_stats(worker.handle.as_ptr(), &mut PresentStats::default()) };
                worker.reported_at = Instant::now();
                worker.rates = None;
            }
        }
        if create || resume {
            self.awaiting_present = self
                .worker
                .as_ref()
                .map(|worker| (Instant::now(), worker.status()));
        }
        if create || resized || resume {
            self.send(&texture, None);
        }
        if let Some(worker) = &self.worker {
            let status = worker.status();
            if status < 0 {
                self.fail(status);
            } else if let Some((since, count)) = self.awaiting_present {
                if status != count {
                    self.awaiting_present = None;
                    rcremote::info!(
                        "[video] presentation=direct_composition transfer=swap_chain_gpu_copy"
                    );
                    return Presentation::Direct;
                }
                if since.elapsed() >= START_TIMEOUT {
                    rcremote::warn2!("[video] native_present_start_timeout switching_to_cpu");
                    self.fail(-2);
                } else {
                    return Presentation::Pending;
                }
            } else {
                return Presentation::Direct;
            }
        }
        self.poll_retirement()
            .unwrap_or(Presentation::Composited(texture))
    }

    fn poll_retirement(&mut self) -> Option<Presentation> {
        if self.cpu_fallback {
            return Some(Presentation::Cpu);
        }
        let (worker, since) = self.retiring.as_ref()?;
        if worker.finished() {
            self.retiring = None;
            None
        } else if since.elapsed() >= RETIRE_TIMEOUT {
            self.cpu_fallback = true;
            rcremote::warn2!("[video] native_present_stop_timeout switching_to_cpu");
            Some(Presentation::Cpu)
        } else {
            Some(Presentation::Pending)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use windows::core::w;
    use windows::Win32::Foundation::{HMODULE, HWND};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Multithread, D3D11_BIND_SHADER_RESOURCE,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG,
        PM_REMOVE, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
    };

    #[test]
    fn video_effects_readback_handles_repeated_texture_and_scene_cut() {
        unsafe extern "C" {
            fn rcr_video_effects_readback(
                midpoint_mae: *mut f32,
                latest_mae: *mut f32,
                flat_error: *mut i32,
                cut_errors: *mut i32,
            ) -> i32;
        }
        let (mut midpoint, mut latest, mut flat_error, mut cut_errors) = (0.0, 0.0, 0, 0);
        let status = unsafe { rcr_video_effects_readback(&mut midpoint, &mut latest, &mut flat_error, &mut cut_errors) };
        assert_eq!(status, 0, "D3D11 shader readback failed: {status:#x}");
        assert!(midpoint < latest / 2.0, "motion midpoint MAE {midpoint}, latest frame MAE {latest}");
        assert!(flat_error <= 2, "FSR 1 changed a flat color by {flat_error} RGB levels");
        assert_eq!(cut_errors, 0, "hard cut retained pixels of the previous scene");
    }

    struct TestWindow(HWND);

    impl TestWindow {
        fn new() -> Self {
            Self(unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!("RCRemote plane test"),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    640,
                    480,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            })
        }

        fn raw(&self) -> usize {
            self.0 .0 as usize
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }

    fn device() -> ID3D11Device {
        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
        }
        device.unwrap()
    }

    fn texture(device: &ID3D11Device, size: u32) -> ID3D11Texture2D {
        moving_texture(device, size, None)
    }

    fn moving_texture(device: &ID3D11Device, size: u32, offset: Option<u32>) -> ID3D11Texture2D {
        moving_rect(device, size, size, offset)
    }

    fn moving_rect(device: &ID3D11Device, size: u32, height: u32, offset: Option<u32>) -> ID3D11Texture2D {
        let pixels = offset.map(|offset| {
            (0..size * height).map(|index| {
                let x = (index % size + size - offset) % size;
                let y = index / size;
                let level = (x * 3 + y * 5 + ((x / 12 + y / 8) % 2) * 120) % 256;
                0xff00_0000 | level * 0x01_01_01
            }).collect::<Vec<u32>>()
        });
        let source = pixels.as_ref().map(|pixels| D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: size * 4,
            SysMemSlicePitch: 0,
        });
        let mut texture = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        unsafe {
            device
                .CreateTexture2D(&desc, source.as_ref().map(|value| value as *const _), Some(&mut texture))
                .unwrap()
        };
        texture.unwrap()
    }

    #[test]
    #[ignore = "requires a Windows desktop with hardware DirectComposition and a 60 Hz output"]
    fn presents_motion_midpoints_and_fsr_passes_then_clears_history_on_hide() {
        check_interpolation(33_333, 8);
    }

    #[test]
    #[ignore = "requires hardware DirectComposition and a 60 Hz output"]
    fn low_refresh_motion_with_stats_overlay() {
        check_interpolation(58_824, 18);
    }

    #[test]
    #[ignore = "requires a hardware D3D11 desktop capable of UHD playback"]
    fn uhd_motion_at_17_hz_with_overlay() {
        let window = TestWindow::new();
        let device = device();
        let frames: Vec<_> = (0..5).map(|i| moving_rect(&device, 3840, 2160, Some(i * 6))).collect();
        let rect = [0, 0, 640, 360];
        let mut plane = Plane { connected: true, stats_corner: Some([360, 140]), ..Default::default() };
        plane.set_effects(true, false);
        plane.receive(Some(&frames[0]), 0);
        wait_for(|| matches!(plane.paint(window.raw(), rect, true, &frames[0]), Presentation::Direct));
        let handle = plane.worker.as_ref().unwrap().handle;
        let start = Instant::now();
        for seq in 1..=51 {
            let deadline = start + Duration::from_micros(seq * 58_824);
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            let index = 4 - (4_i32 - (seq % 8) as i32).unsigned_abs();
            plane.receive(Some(&frames[index as usize]), seq as u32);
        }
        thread::sleep(Duration::from_millis(60));
        let mut stats = PresentStats::default();
        unsafe { rcr_plane_take_stats(handle.as_ptr(), &mut stats) };
        println!("UHD elapsed_ms={} presented={} generated={} p95_us={} replaced={} late={}",
            start.elapsed().as_millis(), stats.completed, stats.interpolated, stats.gap_p95_us,
            stats.replaced, stats.late_midpoints);
        assert_eq!(stats.effect_fallbacks, 0);
        assert!(stats.interpolated > 51);
    }

    fn check_interpolation(interval: u64, minimum: u64) {
        let window = TestWindow::new();
        let device = device();
        let frames: Vec<_> = (0..18).map(|i| moving_texture(&device, 240, Some(i * 6))).collect();
        let rect = [0, 0, 480, 480];
        let mut plane = Plane { connected: true, ..Default::default() };
        plane.stats_corner = Some([330, 240]);
        plane.set_effects(true, true);
        plane.receive(Some(&frames[0]), 0);
        wait_for(|| matches!(plane.paint(window.raw(), rect, true, &frames[0]), Presentation::Direct));
        let handle = plane.worker.as_ref().unwrap().handle;
        let start = Instant::now();
        for (sequence, frame) in frames.iter().enumerate().skip(1) {
            let deadline = start + Duration::from_micros(sequence as u64 * interval);
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            plane.receive(Some(frame), sequence as u32);
        }
        thread::sleep(Duration::from_millis(100));
        let mut stats = PresentStats::default();
        unsafe { rcr_plane_take_stats(handle.as_ptr(), &mut stats) };
        println!("presented={} generated={} upscaled={} p95_us={} replaced={}",
                 stats.completed, stats.interpolated, stats.upscaled, stats.gap_p95_us, stats.replaced);
        assert_eq!(stats.effect_fallbacks, 0);
        assert!(stats.interpolated >= minimum);
        assert_eq!(stats.completed, stats.upscaled);

        wait_for(|| matches!(plane.paint(window.raw(), rect, false, &frames[0]), Presentation::Composited(_)));
        plane.receive(Some(&frames[0]), 0);
        wait_for(|| matches!(plane.paint(window.raw(), rect, true, &frames[0]), Presentation::Direct));
        plane.receive(Some(&frames[1]), 1);
        thread::sleep(Duration::from_millis(45));
        unsafe { rcr_plane_take_stats(handle.as_ptr(), &mut stats) };
        assert_eq!(stats.interpolated, 0);
        assert!(stats.upscaled >= 1);

        plane.set_effects(false, false);
        thread::sleep(Duration::from_millis(60));
        unsafe { rcr_plane_take_stats(handle.as_ptr(), &mut stats) };
        assert!(stats.completed >= 1);
        assert_eq!(stats.upscaled, 0);
    }

    fn wait_for(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "DirectComposition test timed out"
            );
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    #[ignore = "requires a Windows desktop with hardware DirectComposition"]
    fn uses_latest_sink_texture_and_restarts_on_a_new_device() {
        let window = TestWindow::new();
        let old_device = device();
        let new_device = device();
        let old = texture(&old_device, 64);
        let new = texture(&new_device, 96);
        let resized = texture(&new_device, 128);
        let rect = [0, 0, 320, 240];
        let mut plane = Plane {
            connected: true,
            ..Default::default()
        };

        plane.receive(Some(&old), 1);
        wait_for(|| {
            matches!(
                plane.paint(window.raw(), rect, true, &old),
                Presentation::Direct
            )
        });
        plane.receive(Some(&new), 2);
        assert!(plane.worker.is_none());
        assert!(plane.retiring.is_some());
        wait_for(|| {
            matches!(
                plane.paint(window.raw(), rect, true, &old),
                Presentation::Direct
            )
        });
        let worker = plane.worker.as_ref().unwrap();
        assert!(worker.device == new_device);
        let count = worker.status();

        plane.synchronize(true);
        plane.receive(Some(&resized), 3);
        let new_rect = [5, 8, 640, 480];
        assert!(matches!(
            plane.paint(window.raw(), new_rect, true, &old),
            Presentation::Direct
        ));
        wait_for(|| plane.worker.as_ref().unwrap().status() > count);
        let handle = plane.worker.as_ref().unwrap().handle;
        let mut stats = PresentStats::default();
        unsafe { rcr_plane_take_stats(handle.as_ptr(), &mut stats) };
        assert!(stats.completed >= 2);
        plane.synchronize(false);
        for _ in 0..3 {
            wait_for(|| match plane.paint(window.raw(), new_rect, false, &old) {
                Presentation::Composited(texture) => {
                    assert!(texture == resized);
                    true
                }
                _ => false,
            });
            assert_eq!(plane.worker.as_ref().unwrap().handle, handle);
            assert!(plane.retiring.is_none());
            wait_for(|| {
                matches!(
                    plane.paint(window.raw(), new_rect, true, &old),
                    Presentation::Direct
                )
            });
            assert_eq!(plane.worker.as_ref().unwrap().handle, handle);
        }
        plane.receive(None, 0);
        wait_for(|| {
            matches!(
                plane.paint(window.raw(), rect, true, &old),
                Presentation::Empty
            )
        });
        assert!(matches!(
            plane.paint(window.raw(), rect, false, &old),
            Presentation::Empty
        ));
        assert!(plane.worker.is_none());
        plane.disconnect();
        plane.receive(Some(&new), 4);
        assert!(plane.latest.is_none());
    }

    #[test]
    #[ignore = "requires a Windows desktop with hardware DirectComposition"]
    fn retires_without_waiting_for_the_d3d_context() {
        let window = TestWindow::new();
        let device = device();
        let first = texture(&device, 64);
        let second = texture(&device, 64);
        let rect = [0, 0, 320, 240];
        let mut plane = Plane {
            connected: true,
            ..Default::default()
        };
        plane.receive(Some(&first), 1);
        wait_for(|| {
            matches!(
                plane.paint(window.raw(), rect, true, &first),
                Presentation::Direct
            )
        });
        let count = plane.worker.as_ref().unwrap().status();

        let threading: ID3D11Multithread = unsafe { device.GetImmediateContext().unwrap() }
            .cast()
            .unwrap();
        let hwnd = window.raw();
        thread::scope(|scope| {
            unsafe { threading.Enter() };
            plane.receive(Some(&second), 2);
            // Let the native worker attempt the copy while the context is held.
            thread::sleep(Duration::from_millis(50));
            let (tx, rx) = mpsc::channel();
            let plane = &mut plane;
            let task = scope.spawn(move || {
                let now = Instant::now();
                plane.progress.last = Some((now, count));
                plane.progress.stalled_since = Some(now - Duration::from_millis(1500));
                plane.receive(Some(&second), 3);
                tx.send(matches!(
                    plane.paint(hwnd, rect, true, &first),
                    Presentation::Cpu
                ))
                .unwrap();
            });
            let result = rx.recv_timeout(Duration::from_millis(500));
            drop(window);
            // Release the lock before asserting, so a blocking regression can unwind.
            unsafe { threading.Leave() };
            task.join().unwrap();
            assert_eq!(result, Ok(true));
        });
        wait_for(|| plane.retiring.as_ref().unwrap().0.finished());
    }
}
