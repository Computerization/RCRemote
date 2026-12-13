use super::{
    mach_absolute_time, mpsc, native, CaptureFormat, CaptureRead, Input, InputSample, InputSink,
    Instant, Sample, Surface,
};
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const WIDTH: u16 = 1920;
const HEIGHT: u16 = 1246;
const MOTION_SURFACES: usize = 8;
type Shared = Arc<(Mutex<Changes>, Condvar)>;

#[derive(Default)]
struct Changes {
    right: bool,
    frame: bool,
    control: bool,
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
            state.frame = true;
            wake.notify_one();
        }
    }
}

pub(super) struct Desktop {
    state: Shared,
    surfaces: Vec<Surface>,
    motion: bool,
    interval: Duration,
    next: Instant,
    motion_frame: usize,
    samples: mpsc::Sender<Sample>,
    input_samples: mpsc::Sender<InputSample>,
    timing: native::CaptureTiming,
}

impl Desktop {
    pub(super) fn start(
        samples: mpsc::Sender<Sample>,
        input_samples: mpsc::Sender<InputSample>,
    ) -> Result<Self, String> {
        let motion = std::env::var_os("RCR_LATENCY_OFFSCREEN_MOTION").is_some();
        let frames = if motion { MOTION_SURFACES } else { 1 };
        let mut surfaces = Vec::with_capacity(2 * frames);
        for frame in 0..frames {
            for right in [false, true] {
                surfaces.push(pixel_buffer(frame, right)?);
            }
        }
        Ok(Self {
            state: Arc::new((
                Mutex::new(Changes {
                    frame: true,
                    ..Changes::default()
                }),
                Condvar::new(),
            )),
            surfaces,
            motion,
            interval: Duration::from_secs_f64(1.0 / 60.0),
            next: Instant::now(),
            motion_frame: 0,
            samples,
            input_samples,
            timing: native::CaptureTiming::default(),
        })
    }
}

impl super::Desktop for Desktop {
    type Input = InputTarget;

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

    fn configure_capture(&mut self, fps: u32, format: CaptureFormat) -> Result<(), String> {
        if format == CaptureFormat::SrgbBgra {
            return Err("the offscreen fixture provides NV12 hardware surfaces".into());
        }
        self.interval = Duration::from_secs(1) / fps;
        Ok(())
    }

    fn enable_capture_wake(&mut self, _: bool) -> Option<native::CaptureWake> {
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
        let (state, wake) = &*self.state;
        let mut state = state.lock().unwrap();
        let end = Instant::now() + wait;
        loop {
            if std::mem::take(&mut state.control) {
                return Ok(CaptureRead::Interrupted);
            }
            let now = Instant::now();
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
                let pixel = &self.surfaces[self.motion_frame * 2 + usize::from(state.right)];
                // Keep the reusable source owned by the fixture and pass a
                // second reference to the same CoreVideo surface to the host.
                let retained = unsafe { CFRetain(pixel.0) }.cast_mut();
                let ticks = unsafe { mach_absolute_time() };
                self.timing.received_at = ticks;
                self.timing.display_time = ticks;
                self.timing.captured += 1;
                return Ok(CaptureRead::Frame(Surface(retained, 0)));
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

    fn measurement(&self) -> Option<(&mpsc::Sender<Sample>, native::CaptureTiming)> {
        Some((&self.samples, self.timing))
    }

    fn input_measurement(&self) -> Option<mpsc::Sender<InputSample>> {
        Some(self.input_samples.clone())
    }
}

extern "C" {
    fn CFRetain(value: *const c_void) -> *const c_void;
    fn rcr_macos_encoder_test_pixel_buffer(
        width: usize,
        height: usize,
        nv12: bool,
        buffer: *mut *mut c_void,
    ) -> i32;
    fn CVPixelBufferLockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddressOfPlane(buffer: *mut c_void, plane: usize) -> *mut u8;
    fn CVPixelBufferGetBytesPerRowOfPlane(buffer: *mut c_void, plane: usize) -> usize;
}

fn pixel_buffer(frame: usize, right: bool) -> Result<Surface, String> {
    let (width, height) = (usize::from(WIDTH), usize::from(HEIGHT));
    let mut buffer = ptr::null_mut();
    unsafe {
        let status = rcr_macos_encoder_test_pixel_buffer(width, height, true, &mut buffer);
        if status != 0 || buffer.is_null() {
            return Err(format!(
                "offscreen NV12 surface allocation failed ({status})"
            ));
        }
        let surface = Surface(buffer, 0);
        let status = CVPixelBufferLockBaseAddress(buffer, 0);
        if status != 0 {
            return Err(format!("offscreen NV12 surface lock failed ({status})"));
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
                *value = if marker(x, y, width, height) {
                    if right {
                        153
                    } else {
                        73
                    }
                } else {
                    42 + tile(x, y, frame) % 156
                };
            }
        }
        for y in 0..height / 2 {
            let row = std::slice::from_raw_parts_mut(chroma.add(y * uv_stride), width);
            for (x, pair) in row.chunks_exact_mut(2).enumerate() {
                let color = if marker(x * 2, y * 2, width, height) {
                    if right {
                        [69, 54]
                    } else {
                        [104, 214]
                    }
                } else {
                    let shade = tile(x * 2, y * 2, frame);
                    [88 + shade % 77, 89 + shade.wrapping_mul(3) % 74]
                };
                pair.copy_from_slice(&color);
            }
        }
        let status = CVPixelBufferUnlockBaseAddress(buffer, 0);
        if status != 0 {
            return Err(format!("offscreen NV12 surface unlock failed ({status})"));
        }
        Ok(surface)
    }
}

fn marker(x: usize, y: usize, width: usize, height: usize) -> bool {
    x.abs_diff(width / 2) <= 32 && y.abs_diff(height / 2) <= 24
}

fn tile(x: usize, y: usize, frame: usize) -> u8 {
    let col = (x + 9 * frame) / 38;
    let row = (y + 7 * frame) / 33;
    (55 * col + 47 * row + 9 * col * row) as u8
}
