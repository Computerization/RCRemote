use super::{CaptureFormat, CaptureRead, Desktop, Input, InputSink};
use crate::{display::Resolution, tr};
use std::collections::BTreeSet;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Display {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    pixels_wide: u16,
    pixels_high: u16,
    backing_width: u32,
    backing_height: u32,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(super) struct CaptureTiming {
    pub(super) display_time: u64,
    pub(super) received_at: u64,
    pub(super) captured: u64,
    pub(super) overwritten: u64,
}

#[cfg(test)]
impl CaptureTiming {
    pub(super) fn age_us(self) -> Option<u64> {
        Self::timestamp_age_us(self.display_time)
    }

    pub(super) fn timestamp_age_us(ticks: u64) -> Option<u64> {
        let elapsed = unsafe { rcr_macos_capture_age_us(ticks) };
        (elapsed != u64::MAX).then_some(elapsed)
    }
}

impl Display {
    fn scaled_mode(self, long_edge: u32) -> Resolution {
        let backing_edge = self.backing_width.max(self.backing_height);
        let edge = u64::from(long_edge.min(backing_edge));
        let axis = |pixels| ((u64::from(pixels) * edge / u64::from(backing_edge)) & !1).max(2) as u16;
        Resolution(axis(self.backing_width), axis(self.backing_height))
    }

    fn set_mode(&mut self, mode: Resolution) {
        (self.pixels_wide, self.pixels_high) = (mode.0, mode.1);
    }

    fn point(self, x: i32, y: i32) -> (f64, f64) {
        let map = |position: i32, pixels: u16, size: f64| {
            let pixel = position.clamp(0, i32::from(pixels) - 1);
            ((f64::from(pixel) + 0.5) * size / f64::from(pixels)).min(size - 1.0)
        };
        (
            self.x + map(x, self.pixels_wide, self.width),
            self.y + map(y, self.pixels_high, self.height),
        )
    }
}

extern "C" {
    fn rcr_macos_host_permissions(request: bool) -> i32;
    fn rcr_macos_privacy_settings(input: bool);
    fn rcr_macos_capture_start(display: *mut Display, long_edge: u32, fps: u32) -> *mut c_void;
    #[cfg(test)]
    fn rcr_macos_capture_start_test_window(
        display: *mut Display, long_edge: u32, fps: u32, window: u32, owner: i32,
    ) -> *mut c_void;
    fn rcr_macos_capture_configure(
        handle: *mut c_void, width: u16, height: u16, fps: u32, format: CaptureFormat,
        fast_relay: bool,
    ) -> bool;
    fn rcr_macos_host_time_interval_ticks(micros: u32) -> u64;
    fn rcr_macos_capture_refresh(handle: *mut c_void);
    fn rcr_macos_capture_wake(handle: *mut c_void);
    fn rcr_macos_capture_enable_wake(handle: *mut c_void, direct: bool,
                                     separate_input_lock: bool);
    #[cfg(test)]
    fn rcr_macos_capture_test_input_lock() -> bool;
    fn rcr_macos_capture_begin_frame_check(handle: *mut c_void);
    fn rcr_macos_capture_finish_frame_check(handle: *mut c_void) -> bool;
    fn rcr_macos_capture_read_surface(
        handle: *mut c_void,
        surface: *mut *mut c_void,
        timing: *mut CaptureTiming,
        sequence: *mut u64,
        wait_micros: u64,
    ) -> i32;
    #[cfg(test)]
    fn rcr_macos_capture_age_us(display_time: u64) -> u64;
    pub(super) fn mach_absolute_time() -> u64;
    fn rcr_macos_capture_read(
        handle: *mut c_void,
        pixels: *mut u8,
        capacity: usize,
        width: usize,
        height: usize,
    ) -> i32;
    fn rcr_macos_capture_stop(handle: *mut c_void);
    fn rcr_macos_capture_set_cursor_hidden(handle: *mut c_void, hidden: bool) -> bool;
    fn rcr_macos_capture_release(handle: *mut c_void);
    fn rcr_macos_input_begin(handle: *mut c_void) -> bool;
    fn rcr_macos_input_end(handle: *mut c_void);
    fn rcr_macos_key(key: u16, down: bool, repeat: bool, modifiers: u8) -> bool;
    fn rcr_macos_text(text: *const u16, length: usize) -> bool;
    fn rcr_macos_mouse(x: f64, y: f64, button: u8, action: u8, clicks: u8, modifiers: u8) -> bool;
    fn rcr_macos_scroll(amount: i16, horizontal: bool, modifiers: u8);
    fn rcr_macos_double_click_interval() -> f64;
    #[cfg(test)]
    fn CGCursorIsVisible() -> i32;
}

#[cfg(test)]
pub(super) fn local_cursor_visible() -> bool {
    unsafe { CGCursorIsVisible() != 0 }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Permission {
    SystemVersion,
    Screen,
    Input,
}

impl Permission {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::SystemVersion => tr!("Mac 被控需要 macOS 12.3 或更新版本。", "Hosting requires macOS 12.3 or later."),
            Self::Screen => tr!(
                "请在系统设置中为 RCRemote 开启屏幕录制权限。授权后如系统要求，请重新打开应用。",
                "Allow Screen Recording for RCRemote in System Settings. Reopen the app if prompted.",
            ),
            Self::Input => tr!(
                "请在系统设置中为 RCRemote 开启辅助功能权限。",
                "Allow Accessibility access for RCRemote in System Settings.",
            ),
        }
    }
}

pub(crate) fn permissions(request: bool) -> Result<(), Permission> {
    match unsafe { rcr_macos_host_permissions(request) } {
        0 => Ok(()),
        2 => Err(Permission::Screen),
        3 => Err(Permission::Input),
        _ => Err(Permission::SystemVersion),
    }
}

pub(super) fn host_time_interval_ticks(micros: u32) -> u64 {
    unsafe { rcr_macos_host_time_interval_ticks(micros) }
}

pub(crate) fn privacy_settings(permission: Permission) {
    if permission != Permission::SystemVersion {
        unsafe { rcr_macos_privacy_settings(permission == Permission::Input) };
    }
}

struct CaptureHandle(NonNull<c_void>);

// SAFETY: The retained Objective-C capture uses NSCondition to serialize
// access to its input gate and mutable frame state across these threads.
unsafe impl Send for CaptureHandle {}
unsafe impl Sync for CaptureHandle {}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        unsafe { rcr_macos_capture_release(self.0.as_ptr()) };
    }
}

pub(super) struct CaptureWake {
    source: WakeSource,
}

enum WakeSource {
    Native(Arc<CaptureHandle>),
    #[cfg(test)]
    Synthetic(Box<dyn Fn() + Send + Sync>),
}

impl CaptureWake {
    pub(super) fn notify(&self) {
        match &self.source {
            WakeSource::Native(handle) => unsafe { rcr_macos_capture_wake(handle.0.as_ptr()) },
            #[cfg(test)]
            WakeSource::Synthetic(wake) => wake(),
        }
    }

    #[cfg(test)]
    pub(super) fn synthetic(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self { source: WakeSource::Synthetic(Box::new(wake)) }
    }
}

struct InputGuard<'a> {
    handle: &'a CaptureHandle,
}

impl<'a> InputGuard<'a> {
    fn begin(handle: &'a CaptureHandle) -> Option<Self> {
        if unsafe { rcr_macos_input_begin(handle.0.as_ptr()) } {
            Some(Self { handle })
        } else {
            None
        }
    }
}

impl Drop for InputGuard<'_> {
    fn drop(&mut self) {
        unsafe { rcr_macos_input_end(self.handle.0.as_ptr()) };
    }
}

pub(super) struct Capture {
    handle: Arc<CaptureHandle>,
    display: Display,
    fps: u32,
    format: CaptureFormat,
    fast_relay: bool,
    separate_checks: bool,
    #[cfg(test)]
    pub(super) measurements: Option<std::sync::mpsc::Sender<super::latency_test::Sample>>,
    #[cfg(test)]
    pub(super) input_measurements: Option<std::sync::mpsc::Sender<super::latency_test::InputSample>>,
    #[cfg(test)]
    pub(super) keep_cursor_for_measurement: bool,
    #[cfg(test)]
    pub(super) quiet_input: Option<super::latency_test::QuietInput>,
    timing: CaptureTiming,
}

impl Capture {
    pub(super) fn start(size: super::CaptureSize) -> Result<Self, String> {
        Self::start_with(size, |display, edge, fps| unsafe { rcr_macos_capture_start(display, edge, fps) })
    }

    #[cfg(test)]
    pub(super) fn start_fixture(size: super::CaptureSize, window: u32, owner: i32) -> Result<Self, String> {
        let mut capture = Self::start_with(size, |display, edge, fps| unsafe {
            rcr_macos_capture_start_test_window(display, edge, fps, window, owner)
        })?;
        capture.keep_cursor_for_measurement = true;
        Ok(capture)
    }

    fn start_with(
        size: super::CaptureSize,
        create: impl FnOnce(*mut Display, u32, u32) -> *mut c_void,
    ) -> Result<Self, String> {
        permissions(false).map_err(|permission| permission.message())?;
        let mut display = Display::default();
        let fps = super::control::MAX_FPS;
        let handle = NonNull::new(create(&mut display, size.long_edge(), fps))
        .ok_or_else(|| {
            tr!(
                "无法开始采集 Mac 主显示器。",
                "Could not start capturing the Mac primary display."
            )
        })?;
        Ok(Self {
            handle: Arc::new(CaptureHandle(handle)),
            display,
            fps,
            format: CaptureFormat::Bgra,
            fast_relay: false,
            separate_checks: false,
            #[cfg(test)]
            measurements: None,
            #[cfg(test)]
            input_measurements: None,
            #[cfg(test)]
            keep_cursor_for_measurement: false,
            #[cfg(test)]
            quiet_input: None,
            timing: CaptureTiming::default(),
        })
    }

    fn configure(&self, mode: Resolution, fps: u32, format: CaptureFormat, fast_relay: bool) -> bool {
        unsafe { rcr_macos_capture_configure(self.handle.0.as_ptr(), mode.0, mode.1, fps, format, fast_relay) }
    }
}

impl Desktop for Capture {
    type Input = QuartzInput;

    fn dimensions(&self) -> (u16, u16) {
        (self.display.pixels_wide, self.display.pixels_high)
    }

    fn modes(&self) -> Vec<Resolution> {
        let mut modes: Vec<_> = [1280, 1600, 1920, 2560, 3200, 3840]
            .into_iter()
            .map(|edge| self.display.scaled_mode(edge))
            .collect();
        modes.dedup();
        modes
    }

    fn resize(&mut self, mode: Resolution) -> Result<(), String> {
        if !self.modes().contains(&mode) {
            return Err(tr!("不支持该 Mac 采集分辨率。", "Unsupported Mac capture resolution.").into());
        }
        if !self.configure(mode, self.fps, self.format, self.fast_relay) {
            return Err(tr!("无法更新 Mac 采集分辨率。", "Could not update the Mac capture resolution.").into());
        }
        self.display.set_mode(mode);
        Ok(())
    }

    fn input(&self) -> Self::Input {
        QuartzInput {
            handle: Arc::clone(&self.handle),
            display: self.display,
            separate_checks: self.separate_checks,
            #[cfg(test)]
            quiet_input: self.quiet_input.clone(),
            pointer: None,
            buttons: [None; 5],
            last_click: None,
            keys: HeldKeys::default(),
            double_click: Duration::try_from_secs_f64(unsafe { rcr_macos_double_click_interval() })
                .unwrap_or(Duration::from_millis(500)),
        }
    }

    fn supports_vt(&self) -> bool {
        true
    }

    fn supports_capture_formats(&self) -> bool {
        true
    }

    fn configure_capture(&mut self, fps: u32, format: CaptureFormat, fast_relay: bool) -> Result<(), String> {
        let size = Resolution(self.display.pixels_wide, self.display.pixels_high);
        if !self.configure(size, fps, format, fast_relay) {
            return Err("ScreenCaptureKit rejected the capture rate or pixel format".into());
        }
        self.fps = fps;
        self.format = format;
        self.fast_relay = fast_relay;
        Ok(())
    }

    fn refresh(&mut self) {
        unsafe { rcr_macos_capture_refresh(self.handle.0.as_ptr()) };
    }

    fn set_control_cursor_hidden(&self, hidden: bool) {
        #[cfg(test)]
        if self.keep_cursor_for_measurement {
            return;
        }
        if !unsafe { rcr_macos_capture_set_cursor_hidden(self.handle.0.as_ptr(), hidden) } {
            rcremote::warn2!("[mac-host] could not set local cursor hidden={hidden}");
        }
    }

    fn enable_capture_wake(&mut self, direct: bool) -> Option<CaptureWake> {
        #[cfg(test)]
        let separate_input_lock = std::env::var_os("RCR_LATENCY_SHARED_INPUT_LOCK").is_none();
        #[cfg(not(test))]
        let separate_input_lock = true;
        unsafe { rcr_macos_capture_enable_wake(self.handle.0.as_ptr(), direct, separate_input_lock) };
        self.separate_checks = true;
        Some(CaptureWake {
            source: WakeSource::Native(Arc::clone(&self.handle)),
        })
    }

    fn encode_with_frame_check<T>(&self, encode: impl FnOnce() -> T) -> Result<T, String> {
        if !self.separate_checks {
            return Ok(encode());
        }
        let handle = self.handle.0.as_ptr();
        // Check every frame before publishing it, with the TCC calls running
        // alongside encoding and outside ScreenCaptureKit's frame lock.
        unsafe { rcr_macos_capture_begin_frame_check(handle) };
        let result = encode();
        if unsafe { rcr_macos_capture_finish_frame_check(handle) } {
            Ok(result)
        } else {
            Err(tr!("Mac 共享权限或采集显示器已变化。", "Mac sharing permissions or the captured display changed.").into())
        }
    }

    fn read_surface(&mut self, wait: Duration) -> Result<CaptureRead<super::Surface>, String> {
        let mut surface = std::ptr::null_mut();
        let mut sequence = 0;
        let collect_timing = self.fps > 60;
        #[cfg(test)]
        let collect_timing = collect_timing || self.measurements.is_some();
        let timing = if collect_timing { &raw mut self.timing } else { std::ptr::null_mut() };
        match unsafe {
            rcr_macos_capture_read_surface(
                self.handle.0.as_ptr(), &mut surface, timing, &mut sequence, wait.as_micros() as u64,
            )
        } {
            // A successful native read transfers one reference to Surface.
            1 if !surface.is_null() => Ok(CaptureRead::Frame(super::Surface(surface, sequence))),
            0 => Ok(CaptureRead::Idle),
            2 => Ok(CaptureRead::Interrupted),
            _ => Err(tr!(
                "Mac 主显示器的采集已停止。请检查显示器和系统权限后重新共享。",
                "Capture of the Mac primary display stopped. Check the display and permissions, then share again."
            ).into()),
        }
    }

    fn captured_display_ticks(&self) -> Option<u64> {
        (self.timing.display_time != 0).then_some(self.timing.display_time)
    }

    fn captured_callback_ticks(&self) -> Option<u64> {
        (self.timing.received_at != 0).then_some(self.timing.received_at)
    }

    #[cfg(test)]
    fn input_measurement(&self) -> Option<std::sync::mpsc::Sender<super::latency_test::InputSample>> {
        self.input_measurements.clone()
    }

    #[cfg(test)]
    fn measurement(&self) -> Option<(&std::sync::mpsc::Sender<super::latency_test::Sample>, CaptureTiming)> {
        self.measurements.as_ref().map(|samples| (samples, self.timing))
    }

    fn read(&mut self, pixels: &mut [u8]) -> Result<CaptureRead<()>, String> {
        let (width, height) = self.dimensions();
        match unsafe {
            rcr_macos_capture_read(
                self.handle.0.as_ptr(),
                pixels.as_mut_ptr(),
                pixels.len(),
                width.into(),
                height.into(),
            )
        } {
            1 => Ok(CaptureRead::Frame(())),
            0 => Ok(CaptureRead::Idle),
            2 => Ok(CaptureRead::Interrupted),
            _ => Err(tr!(
                "Mac 主显示器的采集已停止。请检查显示器和系统权限后重新共享。",
                "Capture of the Mac primary display stopped. Check the display and permissions, then share again.",
            ).into()),
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe { rcr_macos_capture_stop(self.handle.0.as_ptr()) };
    }
}

struct Click {
    button: u8,
    count: u8,
    position: (f64, f64),
    when: Instant,
}

#[derive(Default)]
struct HeldKeys(BTreeSet<u16>);

impl HeldKeys {
    fn quartz_keys(&self) -> impl Iterator<Item = u16> + '_ {
        self.0.iter().copied().filter_map(quartz_key)
    }

    fn modifiers(&self) -> u8 {
        self.quartz_keys()
            .fold(0, |flags, key| flags | modifier(key))
    }

    fn update(
        &mut self,
        wire_key: u16,
        down: bool,
        mut post: impl FnMut(u16, bool, bool, u8) -> bool,
    ) {
        let Some(key) = quartz_key(wire_key) else {
            return;
        };
        if down {
            let repeat = self.0.contains(&wire_key);
            let already_held = self.quartz_keys().any(|held| held == key);
            if already_held {
                // An alias contributes a hold without another Quartz key-down.
                if !repeat {
                    self.0.insert(wire_key);
                } else if modifier(key) == 0 {
                    post(key, true, true, self.modifiers());
                }
            } else if post(key, true, false, self.modifiers() | modifier(key)) {
                self.0.insert(wire_key);
            }
        } else if self.0.remove(&wire_key)
            && !self.quartz_keys().any(|held| held == key)
            && !post(key, false, false, self.modifiers())
        {
            // Retry an unposted release during teardown.
            self.0.insert(wire_key);
        }
    }
}

pub(super) struct QuartzInput {
    handle: Arc<CaptureHandle>,
    display: Display,
    separate_checks: bool,
    #[cfg(test)]
    quiet_input: Option<super::latency_test::QuietInput>,
    pointer: Option<(f64, f64)>,
    buttons: [Option<u8>; 5],
    last_click: Option<Click>,
    keys: HeldKeys,
    double_click: Duration,
}

impl QuartzInput {
    fn modifiers(&self) -> u8 {
        self.keys.modifiers()
    }

    fn key(&mut self, key: u16, down: bool) {
        self.keys
            .update(key, down, |key, down, repeat, modifiers| unsafe {
                rcr_macos_key(key, down, repeat, modifiers)
            });
    }

    fn button(&mut self, button: u8, down: bool) {
        let Some((x, y)) = self.pointer else { return };
        let index = usize::from(button);
        let Some(&held) = self.buttons.get(index) else {
            return;
        };
        let clicks = if down {
            if held.is_some() {
                return;
            }
            self.last_click
                .as_ref()
                .filter(|last| {
                    last.button == button
                        && last.when.elapsed() <= self.double_click
                        && (last.position.0 - x).abs() <= 4.0
                        && (last.position.1 - y).abs() <= 4.0
                })
                .map_or(1, |last| if last.count >= 3 { 1 } else { last.count + 1 })
        } else if let Some(clicks) = held {
            clicks
        } else {
            return;
        };
        let posted =
            unsafe { rcr_macos_mouse(x, y, button, u8::from(!down), clicks, self.modifiers()) };
        if posted {
            self.buttons[index] = down.then_some(clicks);
            if down {
                self.last_click = Some(Click {
                    button,
                    count: clicks,
                    position: (x, y),
                    when: Instant::now(),
                });
            }
        }
    }

    fn motion(&mut self, x: i32, y: i32) {
        let (x, y) = self.display.point(x, y);
        self.pointer = Some((x, y));
        let modifiers = self.modifiers();
        if self.buttons.iter().all(Option::is_none) {
            unsafe { rcr_macos_mouse(x, y, 0, 3, 0, modifiers) };
            return;
        }
        for (button, &held) in self.buttons.iter().enumerate() {
            if let Some(clicks) = held {
                unsafe { rcr_macos_mouse(x, y, button as u8, 2, clicks, modifiers) };
            }
        }
    }

    fn release_all(&mut self) {
        for button in 0..self.buttons.len() {
            self.button(button as u8, false);
        }
        let mut keys: Vec<_> = self.keys.0.iter().copied().collect();
        keys.sort_unstable_by_key(|&key| quartz_key(key).is_some_and(|key| modifier(key) != 0));
        for key in keys {
            self.key(key, false);
        }
    }
    fn inject(&mut self, input: Input) -> bool {
        #[cfg(test)]
        if let Some(fixture) = &self.quiet_input {
            return fixture.send(&input);
        }
        let handle = Arc::clone(&self.handle);
        let Some(_guard) = InputGuard::begin(&handle) else {
            self.release_all();
            return false;
        };
        match input {
            Input::Move(x, y) => self.motion(x, y),
            Input::Button(button, down) => self.button(button, down),
            Input::Wheel(delta, horizontal) => unsafe {
                rcr_macos_scroll(delta, horizontal, self.modifiers())
            },
            Input::Key(key, down) => self.key(key, down),
            Input::Text(text) => {
                // Post complete UTF-16 characters in chunks accepted by Quartz.
                let mut start = 0;
                while start < text.len() {
                    let mut end = (start + 20).min(text.len());
                    if end < text.len() && (0xd800..=0xdbff).contains(&text[end - 1]) {
                        end -= 1;
                    }
                    let chunk = &text[start..end];
                    if !unsafe { rcr_macos_text(chunk.as_ptr(), chunk.len()) } {
                        break;
                    }
                    start = end;
                }
            }
        }
        true
    }
}

impl InputSink for QuartzInput {
    fn resize(&mut self, mode: Resolution) {
        if mode.0 != 0 && mode.1 != 0 {
            self.display.set_mode(mode);
        }
    }

    fn send(&mut self, input: Input) {
        self.inject(input);
    }

    fn send_authorized(&mut self, input: Input, authorized: fn() -> bool) -> bool {
        if self.separate_checks {
            // The native scope checks screen/input authorization and display geometry.
            self.inject(input)
        } else if authorized() {
            self.send(input);
            true
        } else {
            false
        }
    }
}

impl Drop for QuartzInput {
    fn drop(&mut self) {
        self.release_all();
    }
}

fn modifier(key: u16) -> u8 {
    match key {
        0x38 | 0x3c => 1, // Shift
        0x3b | 0x3e => 2, // Control
        0x3a | 0x3d => 4, // Option
        0x36 | 0x37 => 8, // Command
        _ => 0,
    }
}

/// The controller sends Windows virtual keys. These are the corresponding
/// Quartz ANSI hardware codes (Carbon HIToolbox/Events.h).
fn quartz_key(vk: u16) -> Option<u16> {
    const LETTERS: [u16; 26] = [
        0x00, 0x0b, 0x08, 0x02, 0x0e, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2e, 0x2d, 0x1f,
        0x23, 0x0c, 0x0f, 0x01, 0x11, 0x20, 0x09, 0x0d, 0x07, 0x10, 0x06,
    ];
    const DIGITS: [u16; 10] = [0x1d, 0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1a, 0x1c, 0x19];
    const FUNCTIONS: [u16; 20] = [
        0x7a, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6d, 0x67, 0x6f, 0x69, 0x6b, 0x71,
        0x6a, 0x40, 0x4f, 0x50, 0x5a,
    ];
    const KEYPAD: [u16; 10] = [0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5b, 0x5c];
    Some(match vk {
        0x30..=0x39 => DIGITS[usize::from(vk - 0x30)],
        0x41..=0x5a => LETTERS[usize::from(vk - 0x41)],
        0x60..=0x69 => KEYPAD[usize::from(vk - 0x60)],
        0x70..=0x83 => FUNCTIONS[usize::from(vk - 0x70)],
        0x08 => 0x33,
        0x09 => 0x30,
        0x0d => 0x24,
        0x10 | 0xa0 => 0x38,
        // Shared Ctrl shortcuts (including copy/paste from the controller) are
        // Command shortcuts on Mac. Explicit left/right Control stays Control.
        0x11 | 0x5b => 0x37,
        0x5c => 0x36,
        0x12 | 0xa4 => 0x3a,
        0xa1 => 0x3c,
        0xa2 => 0x3b,
        0xa3 => 0x3e,
        0xa5 => 0x3d,
        0x14 => 0x39,
        0x1b => 0x35,
        0x20 => 0x31,
        0x21 => 0x74,
        0x22 => 0x79,
        0x23 => 0x77,
        0x24 => 0x73,
        0x25 => 0x7b,
        0x26 => 0x7e,
        0x27 => 0x7c,
        0x28 => 0x7d,
        0x2d => 0x72,
        0x2e => 0x75,
        0x6a => 0x43,
        0x6b => 0x45,
        0x6d => 0x4e,
        0x6e => 0x41,
        0x6f => 0x4b,
        0xba => 0x29,
        0xbb => 0x18,
        0xbc => 0x2b,
        0xbd => 0x1b,
        0xbe => 0x2f,
        0xbf => 0x2c,
        0xc0 => 0x32,
        0xdb => 0x21,
        0xdc => 0x2a,
        0xdd => 0x1e,
        0xde => 0x27,
        0xe2 => 0x0a,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn separate_input_lock_preserves_capture_wake_and_waits_for_input_on_stop() {
        assert!(unsafe { super::rcr_macos_capture_test_input_lock() });
    }

    use super::*;

    #[test]
    fn maps_scaled_retina_frame_into_global_display_points() {
        let display = Display {
            x: -100.0,
            y: 40.0,
            width: 200.0,
            height: 100.0,
            pixels_wide: 400,
            pixels_high: 200,
            backing_width: 400,
            backing_height: 200,
        };
        assert_eq!(display.point(0, 0), (-99.75, 40.25));
        assert_eq!(display.point(200, 100), (0.25, 90.25));
        assert_eq!(display.point(i32::MAX, i32::MIN), (99.0, 40.25));
    }

    #[test]
    fn scaled_modes_cap_at_retina_backing_and_keep_orientation() {
        let mut display = Display {
            width: 1512.0,
            height: 982.0,
            backing_width: 3024,
            backing_height: 1964,
            ..Display::default()
        };
        let mode = display.scaled_mode(2560);
        assert_eq!((mode.0, mode.1), (2560, 1662));
        let mode = display.scaled_mode(3840);
        assert_eq!((mode.0, mode.1), (3024, 1964));
        display.set_mode(mode);
        assert_eq!(display.point(0, 0), (0.25, 0.25));

        (display.backing_width, display.backing_height) = (1965, 3025);
        let mode = display.scaled_mode(3840);
        assert_eq!((mode.0, mode.1), (1964, 3024));
    }

    #[test]
    fn quartz_alias_remains_held_until_both_wire_keys_are_released() {
        let mut keys = HeldKeys::default();
        let mut events = Vec::new();
        let mut post = |key, down, repeat, flags| {
            events.push((key, down, repeat, flags));
            true
        };
        keys.update(0x11, true, &mut post);
        keys.update(0x5b, true, &mut post);
        keys.update(0x11, false, &mut post);
        assert_eq!(keys.modifiers(), 8);
        keys.update(0x5b, false, &mut post);
        assert_eq!(keys.modifiers(), 0);
        assert_eq!(events, [(0x37, true, false, 8), (0x37, false, false, 0)]);
    }

    #[test]
    fn failed_key_release_is_kept_for_teardown() {
        let mut keys = HeldKeys::default();
        keys.update(0xa0, true, |_, _, _, _| true);
        keys.update(0xa0, false, |_, _, _, _| false);
        assert_eq!(keys.modifiers(), 1);
        keys.update(0xa0, false, |key, down, repeat, flags| {
            assert_eq!((key, down, repeat, flags), (0x38, false, false, 0));
            true
        });
        assert_eq!(keys.modifiers(), 0);
    }

    #[test]
    fn maps_wire_keys_and_modifier_roles() {
        assert_eq!(quartz_key(u16::from(b'A')), Some(0x00));
        assert_eq!(quartz_key(u16::from(b'Z')), Some(0x06));
        assert_eq!(quartz_key(0x27), Some(0x7c));
        assert_eq!(quartz_key(0x7b), Some(0x6f));
        assert_eq!(quartz_key(0x11).map(modifier), Some(8));
        assert_eq!(quartz_key(0xa2).map(modifier), Some(2));
        assert_eq!(quartz_key(u16::MAX), None);
    }
}
