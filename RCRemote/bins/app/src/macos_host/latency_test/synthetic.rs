use super::{
    mach_absolute_time, mpsc, native, CaptureFormat, CaptureRead, EncoderTimeoutInjection, Input, InputSample, InputSink,
    Instant, PreparedRecoveryProbe, Sample, Surface,
};
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const WIDTH: u16 = 1920;
const HEIGHT: u16 = 1246;
const MOTION_SURFACES: usize = 8;
const EDIT_PANE: [u16; 4] = [1380, 700, 128, 96];
const RESPONSE_PANE: [u16; 4] = [WIDTH / 2 - 100, HEIGHT / 2 - 80, 201, 161];
type Shared = Arc<(Mutex<Changes>, Condvar)>;

#[derive(Default)]
struct Changes {
    right: bool,
    static_sequence: u64,
    frame: bool,
    control: bool,
    clocked: bool,
    latest: Option<CapturedMotion>,
    unread: bool,
    captured: u64,
    overwritten: u64,
}

#[derive(Clone, Copy)]
struct CapturedMotion {
    index: usize,
    right: bool,
    ticks: u64,
}

struct CaptureClock {
    rate: Option<mpsc::Sender<Duration>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl CaptureClock {
    fn start(shared: Shared, mut interval: Duration) -> Result<Self, String> {
        let (rate, changes) = mpsc::channel();
        let worker = thread::Builder::new().name("rcr-test-capture-clock".into()).spawn(move || {
            let (lock, wake) = &*shared;
            let origin = Instant::now();
            let mut next = origin;
            let animation_fps = std::env::var("RCR_LATENCY_ANIMATION_FPS").ok()
                .and_then(|value| value.parse().ok()).filter(|fps| (1..=60).contains(fps))
                .unwrap_or(60);
            let animation_interval = Duration::from_secs(1) / animation_fps;
            loop {
                match changes.recv_timeout(next.saturating_duration_since(Instant::now())) {
                    Ok(new_interval) => {
                        interval = new_interval;
                        next = Instant::now() + interval;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let mut state = lock.lock().unwrap();
                        // Sampling faster must not speed up the source animation.
                        let animation_tick = origin.elapsed().as_nanos() / animation_interval.as_nanos();
                        state.latest = Some(CapturedMotion {
                            index: (animation_tick % MOTION_SURFACES as u128) as usize,
                            right: state.right,
                            ticks: unsafe { mach_absolute_time() },
                        });
                        state.captured += 1;
                        state.overwritten += u64::from(state.unread);
                        state.unread = true;
                        state.frame = true;
                        wake.notify_one();
                        let now = Instant::now();
                        next = if now >= next + interval { now + interval } else { next + interval };
                    }
                }
            }
        }).map_err(|error| error.to_string())?;
        Ok(Self { rate: Some(rate), worker: Some(worker) })
    }
}

impl Drop for CaptureClock {
    fn drop(&mut self) {
        drop(self.rate.take());
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

pub(super) struct InputTarget(Shared);

impl InputSink for InputTarget {
    fn resize(&mut self, _: crate::display::Resolution) {}

    fn send(&mut self, input: Input) {
        let right = match input {
            Input::Move(x, _) => x >= i32::from(WIDTH / 2),
            Input::Key(0x25, true) => false,
            Input::Key(0x27, true) => true,
            _ => return,
        };
        let (state, wake) = &*self.0;
        let mut state = state.lock().unwrap();
        if right != state.right {
            state.right = right;
            if !state.clocked {
                state.static_sequence += 1;
                state.frame = true;
                wake.notify_one();
            }
        }
    }
}

pub(super) struct Desktop {
    state: Shared,
    surfaces: Vec<Surface>,
    bgra_surfaces: Option<Vec<Surface>>,
    preconverted: Option<Vec<Surface>>,
    format: CaptureFormat,
    encoder_faults: Option<Arc<EncoderTimeoutInjection>>,
    prepared_recovery: Option<Arc<PreparedRecoveryProbe>>,
    motion: bool,
    color_damage: bool,
    clock: Option<CaptureClock>,
    capture_rate_limit: u32,
    test_capture_rate: Option<u32>,
    reject_faster_capture: bool,
    stall_faster_capture: bool,
    capture_stalled: bool,
    interval: Duration,
    next: Instant,
    motion_frame: usize,
    samples: mpsc::Sender<Sample>,
    input_samples: mpsc::Sender<InputSample>,
    timing: native::CaptureTiming,
    captured_fixture: Option<(usize, bool)>,
}

impl Desktop {
    pub(super) fn start(
        samples: mpsc::Sender<Sample>,
        input_samples: mpsc::Sender<InputSample>,
        encoder_faults: Option<Arc<EncoderTimeoutInjection>>,
        prepared_recovery: Option<Arc<PreparedRecoveryProbe>>,
    ) -> Result<Self, String> {
        let motion = std::env::var_os("RCR_LATENCY_OFFSCREEN_MOTION").is_some();
        let frames = if motion { MOTION_SURFACES } else { 1 };
        let surfaces = fixtures(frames, true)?;
        let bgra_surfaces = if encoder_faults.is_some() {
            Some(fixtures(frames, false)?)
        } else {
            None
        };
        let preconverted = std::env::var_os("RCR_LATENCY_PRECONVERTED_FIXTURE")
            .map(|_| fixtures_preconverted(frames))
            .transpose()?;
        let clocked = motion && std::env::var_os("RCR_LATENCY_CLOCKED_CAPTURE").is_some();
        let interval = Duration::from_secs(1) / 60;
        let state = Arc::new((
            Mutex::new(Changes {
                frame: !clocked,
                static_sequence: 1,
                clocked,
                ..Changes::default()
            }),
            Condvar::new(),
        ));
        let clock = if clocked {
            Some(CaptureClock::start(Arc::clone(&state), interval)?)
        } else {
            None
        };
        Ok(Self {
            state,
            surfaces,
            bgra_surfaces,
            preconverted,
            format: CaptureFormat::Bgra,
            encoder_faults,
            prepared_recovery,
            motion,
            color_damage: colored_edit(),
            clock,
            capture_rate_limit: std::env::var("RCR_LATENCY_TEST_CAPTURE_LIMIT")
                .ok()
                .and_then(|limit| limit.parse::<u32>().ok())
                .filter(|limit| *limit > 0)
                .unwrap_or(u32::MAX),
            test_capture_rate: std::env::var("RCR_LATENCY_TEST_CAPTURE_RATE")
                .ok()
                .map(|rate| rate.parse::<u32>().expect("numeric test capture rate"))
                .map(|rate| {
                    assert!((120..=480).contains(&rate), "test capture rate outside 120–480 Hz");
                    rate
                }),
            reject_faster_capture: std::env::var_os("RCR_LATENCY_TEST_CAPTURE_REJECT").is_some(),
            stall_faster_capture: std::env::var_os("RCR_LATENCY_TEST_CAPTURE_STALL").is_some(),
            capture_stalled: false,
            interval,
            next: Instant::now(),
            motion_frame: 0,
            samples,
            input_samples,
            timing: native::CaptureTiming::default(),
            captured_fixture: None,
        })
    }
}

impl super::Desktop for Desktop {
    type Input = InputTarget;

    fn test_capture_rate(&self) -> Option<u32> {
        self.test_capture_rate
    }

    fn dimensions(&self) -> (u16, u16) {
        (WIDTH, HEIGHT)
    }

    fn input(&self) -> Self::Input {
        InputTarget(Arc::clone(&self.state))
    }

    fn supports_vt(&self) -> bool {
        true
    }

    fn supports_capture_formats(&self) -> bool {
        true
    }

    fn configure_capture(&mut self, fps: u32, format: CaptureFormat, _: bool) -> Result<(), String> {
        if format == CaptureFormat::SrgbBgra && std::env::var_os("RCR_LATENCY_REFINED_CAPTURE").is_none() {
            return Err("the offscreen fixture provides NV12 hardware surfaces".into());
        }
        if fps > 60 && self.reject_faster_capture {
            return Err("the offscreen fixture rejected capture above 60 Hz".into());
        }
        self.interval = Duration::from_secs(1) / fps.min(self.capture_rate_limit);
        self.format = format;
        self.capture_stalled = fps > 60 && self.stall_faster_capture;
        if let Some(clock) = &self.clock {
            clock.rate.as_ref().unwrap().send(self.interval).map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn enable_capture_wake(&mut self, _: bool) -> Option<native::CaptureWake> {
        if std::env::var_os("RCR_LATENCY_TIMER_CAPTURE").is_some() {
            return None;
        }
        let state = Arc::clone(&self.state);
        Some(native::CaptureWake::synthetic(move || {
            let (state, wake) = &*state;
            state.lock().unwrap().control = true;
            wake.notify_one();
        }))
    }

    fn refresh(&mut self) {
        let (state, wake) = &*self.state;
        state.lock().unwrap().frame = true;
        wake.notify_one();
    }

    fn read(&mut self, pixels: &mut [u8]) -> Result<CaptureRead<()>, String> {
        let (state, wake) = &*self.state;
        let mut state = state.lock().unwrap();
        if !state.control && !state.frame {
            state = wake
                .wait_timeout(state, Duration::from_millis(100))
                .unwrap()
                .0;
        }
        if std::mem::take(&mut state.control) {
            Ok(CaptureRead::Interrupted)
        } else if std::mem::take(&mut state.frame) {
            pixels.fill(96);
            Ok(CaptureRead::Frame(()))
        } else {
            Ok(CaptureRead::Idle)
        }
    }

    fn read_surface(&mut self, wait: Duration) -> Result<CaptureRead<Surface>, String> {
        let surfaces = match (self.format, self.preconverted.as_ref()) {
            (CaptureFormat::Nv12, _) => &self.surfaces,
            (CaptureFormat::SrgbBgra, Some(preconverted)) => preconverted,
            _ => {
                if self.bgra_surfaces.is_none() {
                    self.bgra_surfaces = Some(fixtures(self.surfaces.len() / 2, false)?);
                }
                self.bgra_surfaces.as_ref().unwrap()
            }
        };
        let (state, wake) = &*self.state;
        let mut state = state.lock().unwrap();
        let end = Instant::now() + wait;
        loop {
            if std::mem::take(&mut state.control) {
                return Ok(CaptureRead::Interrupted);
            }
            let now = Instant::now();
            if self.clock.is_some() {
                if let Some(frame) = state.latest.filter(|_| state.frame && !self.capture_stalled) {
                    state.frame = false;
                    state.unread = false;
                    let pixel = &surfaces[frame.index * 2 + usize::from(frame.right)];
                    if self.color_damage && self.format == CaptureFormat::SrgbBgra {
                        let rects = [RESPONSE_PANE, EDIT_PANE];
                        unsafe { rcr_macos_capture_test_damage(pixel.0, state.captured, rects.as_ptr(), rects.len()) };
                    }
                    let retained = unsafe { CFRetain(pixel.0) }.cast_mut();
                    self.captured_fixture = Some((frame.index, frame.right));
                    self.timing = native::CaptureTiming {
                        received_at: frame.ticks,
                        display_time: frame.ticks,
                        captured: state.captured,
                        overwritten: state.overwritten,
                    };
                    return Ok(CaptureRead::Frame(Surface(retained, state.captured)));
                }
                if now >= end {
                    return Ok(CaptureRead::Idle);
                }
                state = wake.wait_timeout(state, end.saturating_duration_since(now)).unwrap().0;
                continue;
            }
            if if self.motion {
                now >= self.next
            } else {
                state.frame
            } {
                state.frame = false;
                if self.motion && now >= self.next {
                    self.next = (self.next + self.interval).max(now);
                    self.motion_frame = (self.motion_frame + 1) % MOTION_SURFACES;
                }
                let pixel = &surfaces[self.motion_frame * 2 + usize::from(state.right)];
                // Keep the reusable source owned by the fixture and pass a
                // second reference to the same CoreVideo surface to the host.
                let retained = unsafe { CFRetain(pixel.0) }.cast_mut();
                let ticks = unsafe { mach_absolute_time() };
                self.captured_fixture = Some((self.motion_frame, state.right));
                self.timing.received_at = ticks;
                self.timing.display_time = ticks;
                self.timing.captured += 1;
                let sequence = if self.motion { self.timing.captured } else { state.static_sequence };
                return Ok(CaptureRead::Frame(Surface(retained, sequence)));
            }
            let deadline = if self.motion { end.min(self.next) } else { end };
            if now >= end {
                return Ok(CaptureRead::Idle);
            }
            state = wake
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap()
                .0;
        }
    }

    fn captured_input_probe_side(&self) -> Option<bool> {
        self.captured_fixture.map(|(_, right)| right)
    }

    fn captured_display_ticks(&self) -> Option<u64> {
        (self.timing.display_time != 0).then_some(self.timing.display_time)
    }

    fn captured_fixture(&self) -> Option<(usize, bool)> {
        self.captured_fixture
    }

    fn measurement(&self) -> Option<(&mpsc::Sender<Sample>, native::CaptureTiming)> {
        Some((&self.samples, self.timing))
    }

    fn encoder_timeout_injection(&self) -> Option<&EncoderTimeoutInjection> {
        self.encoder_faults.as_deref()
    }

    fn prepared_recovery_probe(&self) -> Option<&PreparedRecoveryProbe> {
        self.prepared_recovery.as_deref()
    }

    fn input_measurement(&self) -> Option<mpsc::Sender<InputSample>> {
        Some(self.input_samples.clone())
    }
}

extern "C" {
    fn CFRetain(value: *const c_void) -> *const c_void;
    fn rcr_macos_capture_test_damage(
        buffer: *mut c_void, sequence: u64, rects: *const [u16; 4], count: usize,
    );
    fn rcr_macos_chroma_create(width: u16, height: u16) -> *mut c_void;
    fn rcr_macos_chroma_convert(context: *mut c_void, bgra: *mut c_void) -> *mut c_void;
    fn rcr_macos_chroma_free(context: *mut c_void);
    fn rcr_macos_encoder_test_pixel_buffer(
        width: usize,
        height: usize,
        nv12: bool,
        buffer: *mut *mut c_void,
    ) -> i32;
    fn CVPixelBufferLockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(buffer: *mut c_void) -> *mut u8;
    fn CVPixelBufferGetBytesPerRow(buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(buffer: *mut c_void, plane: usize) -> *mut u8;
    fn CVPixelBufferGetBytesPerRowOfPlane(buffer: *mut c_void, plane: usize) -> usize;
}

fn fixtures(frames: usize, nv12: bool) -> Result<Vec<Surface>, String> {
    let text = std::env::var_os("RCR_LATENCY_TEXT_SCENE").map(|_| super::text_scene::TextScene::new());
    let mut surfaces = Vec::with_capacity(2 * frames);
    for frame in 0..frames {
        for right in [false, true] {
            surfaces.push(pixel_buffer(frame, right, nv12, text.as_ref())?);
        }
    }
    Ok(surfaces)
}

// Use the same colored fixture and native conversion before timing starts.
// This bounds the gains possible from removing pixel prep from the live path.
fn fixtures_preconverted(frames: usize) -> Result<Vec<Surface>, String> {
    let text = std::env::var_os("RCR_LATENCY_TEXT_SCENE").map(|_| super::text_scene::TextScene::new());
    let context = unsafe { rcr_macos_chroma_create(WIDTH, HEIGHT) };
    if context.is_null() {
        return Err("could not create the offscreen chroma converter".into());
    }
    let converted = (0..frames).flat_map(|frame| [(frame, false), (frame, true)])
        .map(|(frame, right)| {
            let input = pixel_buffer(frame, right, false, text.as_ref())?;
            let prepared = unsafe { rcr_macos_chroma_convert(context, input.0) };
            if prepared.is_null() {
                return Err("could not convert the offscreen test surface".into());
            }
            Ok(Surface(prepared, 0))
        })
        .collect::<Result<Vec<_>, String>>();
    unsafe { rcr_macos_chroma_free(context) };
    let converted = converted?;
    eprintln!("Mac fixture preconverted={} size={WIDTH}x{HEIGHT}", converted.len());
    Ok(converted)
}

fn pixel_buffer(
    frame: usize, right: bool, nv12: bool, text: Option<&super::text_scene::TextScene>,
) -> Result<Surface, String> {
    let (width, height) = (usize::from(WIDTH), usize::from(HEIGHT));
    let mut buffer = ptr::null_mut();
    unsafe {
        let status = rcr_macos_encoder_test_pixel_buffer(width, height, nv12, &mut buffer);
        if status != 0 || buffer.is_null() {
            return Err(format!(
                "offscreen surface allocation failed ({status})"
            ));
        }
        let surface = Surface(buffer, 0);
        let status = CVPixelBufferLockBaseAddress(buffer, 0);
        if status != 0 {
            return Err(format!("offscreen surface lock failed ({status})"));
        }
        if !nv12 {
            let rows = CVPixelBufferGetBaseAddress(buffer);
            let stride = CVPixelBufferGetBytesPerRow(buffer);
            if rows.is_null() || stride < width * 4 {
                CVPixelBufferUnlockBaseAddress(buffer, 0);
                return Err("offscreen BGRA surface has an invalid plane".into());
            }
            paint_bgra(std::slice::from_raw_parts_mut(rows, stride * height), stride, frame, right, text);
            if CVPixelBufferUnlockBaseAddress(buffer, 0) != 0 {
                return Err("offscreen BGRA surface unlock failed".into());
            }
            return Ok(surface);
        }
        let luma = CVPixelBufferGetBaseAddressOfPlane(buffer, 0);
        let chroma = CVPixelBufferGetBaseAddressOfPlane(buffer, 1);
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0);
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 1);
        if luma.is_null() || chroma.is_null() || y_stride < width || uv_stride < width {
            CVPixelBufferUnlockBaseAddress(buffer, 0);
            return Err("offscreen NV12 surface has invalid planes".into());
        }
        for y in 0..height {
            let row = std::slice::from_raw_parts_mut(luma.add(y * y_stride), width);
            for (x, value) in row.iter_mut().enumerate() {
                *value = fixture_luma(x, y, frame, right);
            }
        }
        for y in 0..height / 2 {
            let row = std::slice::from_raw_parts_mut(chroma.add(y * uv_stride), width);
            for (x, pair) in row.chunks_exact_mut(2).enumerate() {
                pair.copy_from_slice(&fixture_chroma(x * 2, y * 2, frame, right));
            }
        }
        if let Some(text) = text {
            text.paint_nv12(
                std::slice::from_raw_parts_mut(luma, y_stride * height),
                y_stride,
                std::slice::from_raw_parts_mut(chroma, uv_stride * (height / 2)),
                uv_stride,
            );
        }
        let status = CVPixelBufferUnlockBaseAddress(buffer, 0);
        if status != 0 {
            return Err(format!("offscreen NV12 surface unlock failed ({status})"));
        }
        Ok(surface)
    }
}

pub(super) fn paint_bgra(
    pixels: &mut [u8],
    stride: usize,
    frame: usize,
    right: bool,
    text: Option<&super::text_scene::TextScene>,
) {
    let local = local_motion();
    let background_phase = if local { 0 } else { frame };
    for y in 0..usize::from(HEIGHT) {
        let row = &mut pixels[y * stride..y * stride + usize::from(WIDTH) * 4];
        for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
            if local {
                let (cx, cy) = (usize::from(WIDTH) / 2, usize::from(HEIGHT) / 2);
                if x.abs_diff(cx) <= 100 && y.abs_diff(cy) <= 80 {
                    let luma = if marker(x, y) {
                        if right { 198 } else { 57 }
                    } else if x == cx - 48 + frame && y.abs_diff(cy) < 16 {
                        17
                    } else {
                        235
                    };
                    pixel.copy_from_slice(&[luma, luma, luma, 255]);
                    continue;
                }
            }
            let [cb, cr] = fixture_chroma(x & !1, y & !1, background_phase, right);
            let luma = 298 * (i32::from(fixture_luma(x, y, background_phase, right)) - 16);
            let cb = i32::from(cb) - 128;
            let cr = i32::from(cr) - 128;
            let rgb = |component: i32| ((luma + component + 128) >> 8).clamp(0, 255) as u8;
            pixel.copy_from_slice(&[rgb(541 * cb), rgb(-55 * cb - 136 * cr), rgb(459 * cr), 255]);
        }
    }
    if local && std::env::var_os("RCR_LATENCY_DISJOINT_MOTION").is_some() {
        // A second editing pane changes on the same frame, far from the
        // response marker and caret in the center panel.
        let [left, top, width, height] = EDIT_PANE.map(usize::from);
        let colored = colored_edit();
        for y in top..top + height {
            let offset = y * stride + left * 4;
            for (x, pixel) in pixels[offset..offset + width * 4].chunks_exact_mut(4).enumerate() {
                let caret = x == 48 + frame % 32 && (top + 32..top + 64).contains(&y);
                let color = match (caret, colored) {
                    (true, true) => [228, 69, 32, 255],
                    (true, false) => [17, 17, 17, 255],
                    _ => [235, 235, 235, 255],
                };
                pixel.copy_from_slice(&color);
            }
        }
    }
    if let Some(text) = text {
        text.paint_bgra(pixels, stride);
    }
}

pub(super) fn local_motion() -> bool {
    std::env::var_os("RCR_LATENCY_LOCAL_MOTION").is_some()
}

fn colored_edit() -> bool {
    local_motion() && std::env::var_os("RCR_LATENCY_DISJOINT_MOTION").is_some()
        && std::env::var_os("RCR_LATENCY_TEST_COLORED_EDIT").is_some()
}

fn fixture_luma(x: usize, y: usize, frame: usize, right: bool) -> u8 {
    if marker(x, y) {
        if right { 153 } else { 73 }
    } else {
        42 + tile(x, y, frame) % 156
    }
}

fn fixture_chroma(x: usize, y: usize, frame: usize, right: bool) -> [u8; 2] {
    if marker(x, y) {
        if right { [69, 54] } else { [104, 214] }
    } else {
        let shade = tile(x, y, frame);
        [88 + shade % 77, 89 + shade.wrapping_mul(3) % 74]
    }
}

fn marker(x: usize, y: usize) -> bool {
    x.abs_diff(usize::from(WIDTH) / 2) <= 32 && y.abs_diff(usize::from(HEIGHT) / 2) <= 24
}

fn tile(x: usize, y: usize, frame: usize) -> u8 {
    let col = (x + 9 * frame) / 38;
    let row = (y + 7 * frame) / 33;
    (55 * col + 47 * row + 9 * col * row) as u8
}
