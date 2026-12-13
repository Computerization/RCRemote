//! H.264 High 4:4:4 Predictive and paired AVC444v2 software video.
//!
//! Uses a separately installed FFmpeg (libx264 encoder and software H.264
//! decoder), resolved from RCREMOTE_FFMPEG or PATH. One persistent subprocess
//! handles each active elementary stream. An explicit refresh starts a new
//! encoder so its next picture is independently decodable.

mod codec;
mod flv;
mod h264;
mod privilege;
mod process;

use codec::{deadline, DecodedFrame, StreamDecoder, StreamEncoder};
use h264::Format;
use rcremote::{
    assembler::MAX_FRAME_BYTES,
    avc444::{
        coded_dimensions, decode_envelope, encode_envelope, pack_bgra, reconstruct_bgra, Variant,
        Yuv420,
    },
    proto::{VIDEO_CODEC_AVC444, VIDEO_CODEC_H264_444},
};
use std::{
    env,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, Once, OnceLock,
    },
    thread,
    time::Duration,
};

const VARIANT: Variant = Variant::V2;
const FFMPEG_ENV: &str = "RCREMOTE_FFMPEG";
const MAX_WIDTH: u32 = 8192;
const MAX_HEIGHT: u32 = 4096;
// Keep the existing per-picture pixel budget when accepting wider displays.
const MAX_PIXELS: u32 = 4096 * 2304;

/// Check visible [width, height] without starting detection or using FFmpeg.
/// AVC444v2 must also fit after rounding its component width to four pixels
/// and height to two pixels. Check backend availability separately.
pub(crate) fn supports_size(codec: u8, size: [u32; 2]) -> bool {
    match codec {
        VIDEO_CODEC_H264_444 => codec::supports_size(size, Format::High444),
        VIDEO_CODEC_AVC444 => component_size(size).is_some(),
        _ => false,
    }
}

#[derive(Debug)]
pub(crate) struct AccessUnit {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// A clone may be signalled by the owner while a pipe transaction is in
/// progress. Cancelled codecs must be replaced before they can be used again.
#[derive(Clone, Default)]
pub(crate) struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    fn check(&self) -> Result<(), String> {
        if self.0.load(Ordering::Acquire) {
            Err("full-chroma codec cancelled".into())
        } else {
            Ok(())
        }
    }
}

enum Encoders {
    Native(StreamEncoder),
    Avc444 {
        main: ComponentEncoder,
        aux: ComponentEncoder,
    },
}

pub(crate) struct Encoder {
    inner: Encoders,
    size: [u32; 2],
    cancel: Cancellation,
}

impl Encoder {
    pub fn new(codec: u8, size: [u32; 2], fps: u32, kbps: u32) -> Result<Self, String> {
        Self::open(verified_program(codec)?, codec, size, fps, kbps)
    }

    fn open(
        program: &Path,
        codec: u8,
        size: [u32; 2],
        fps: u32,
        kbps: u32,
    ) -> Result<Self, String> {
        let inner = match codec {
            VIDEO_CODEC_H264_444 => Encoders::Native(StreamEncoder::new(
                program,
                Format::High444,
                size,
                fps,
                kbps,
            )?),
            VIDEO_CODEC_AVC444 => {
                let coded = component_size(size).ok_or_else(|| codec::size_error(size))?;
                let main = ComponentEncoder::open(program, coded, fps, kbps.div_ceil(2))?;
                let aux = ComponentEncoder::open(program, coded, fps, (kbps / 2).max(1))?;
                Encoders::Avc444 { main, aux }
            }
            _ => return Err("unsupported full-chroma encoder codec".into()),
        };
        Ok(Self {
            inner,
            size,
            cancel: Cancellation::default(),
        })
    }

    pub fn cancellation(&self) -> Cancellation {
        self.cancel.clone()
    }

    pub fn encode(&mut self, bgra: &[u8], keyframe: bool) -> Result<AccessUnit, String> {
        let result = self.encode_frame(bgra, keyframe);
        if result.is_err() {
            match &mut self.inner {
                Encoders::Native(stream) => stream.reset(),
                Encoders::Avc444 { main, aux } => {
                    main.0.reset();
                    aux.0.reset();
                }
            }
        }
        result
    }

    fn encode_frame(&mut self, bgra: &[u8], keyframe: bool) -> Result<AccessUnit, String> {
        self.cancel.check()?;
        let [w, h] = self.size.map(|value| value as usize);
        if bgra.len() != w * h * 4 {
            return Err("expected tightly packed full-chroma BGRA input".into());
        }
        match &mut self.inner {
            Encoders::Native(stream) => {
                let end = deadline(keyframe || !stream.active());
                stream.queue(vec![bgra.to_vec()], keyframe, &self.cancel)?;
                stream.finish(end, &self.cancel)
            }
            Encoders::Avc444 { main, aux } => {
                let planes =
                    pack_bgra(VARIANT, w, h, w * 4, bgra).map_err(|err| err.to_string())?;
                let end = deadline(keyframe || !main.0.active() || !aux.0.active());
                main.queue(planes.main, keyframe, &self.cancel)?;
                aux.queue(planes.aux, keyframe, &self.cancel)?;
                let main = main.0.finish(end, &self.cancel)?;
                let aux = aux.0.finish(end, &self.cancel)?;
                if main.keyframe != aux.keyframe {
                    return Err("AVC444 component keyframes are out of sync".into());
                }
                let data = encode_envelope(&main.data, &aux.data, MAX_FRAME_BYTES)
                    .map_err(|err| err.to_string())?;
                Ok(AccessUnit {
                    data,
                    keyframe: main.keyframe,
                })
            }
        }
    }
}

enum Decoders {
    Native(StreamDecoder),
    Avc444 {
        main: ComponentDecoder,
        aux: ComponentDecoder,
    },
}

pub(crate) struct Decoder {
    inner: Decoders,
    size: [u32; 2],
    cancel: Cancellation,
}

impl Decoder {
    pub fn new(codec: u8, size: [u32; 2]) -> Result<Self, String> {
        Self::open(verified_program(codec)?, codec, size)
    }

    fn open(program: &Path, codec: u8, size: [u32; 2]) -> Result<Self, String> {
        let inner = match codec {
            VIDEO_CODEC_H264_444 => {
                Decoders::Native(StreamDecoder::new(program, Format::High444, size)?)
            }
            VIDEO_CODEC_AVC444 => {
                let coded = component_size(size).ok_or_else(|| codec::size_error(size))?;
                Decoders::Avc444 {
                    main: ComponentDecoder::open(program, coded)?,
                    aux: ComponentDecoder::open(program, coded)?,
                }
            }
            _ => return Err("unsupported full-chroma decoder codec".into()),
        };
        Ok(Self {
            inner,
            size,
            cancel: Cancellation::default(),
        })
    }

    pub fn cancellation(&self) -> Cancellation {
        self.cancel.clone()
    }

    /// Return None while waiting for an IDR after a reset or skipped frames.
    pub fn decode(&mut self, data: &[u8], keyframe: bool) -> Result<Option<Vec<u8>>, String> {
        let result = self.decode_frame(data, keyframe);
        if result.is_err() {
            self.reset();
        }
        result
    }

    pub fn reset(&mut self) {
        match &mut self.inner {
            Decoders::Native(stream) => stream.reset(),
            Decoders::Avc444 { main, aux } => {
                main.0.reset();
                aux.0.reset();
            }
        }
    }

    fn decode_frame(&mut self, data: &[u8], keyframe: bool) -> Result<Option<Vec<u8>>, String> {
        self.cancel.check()?;
        match &mut self.inner {
            Decoders::Native(stream) => {
                let end = deadline(!stream.active());
                if !stream.queue(data, keyframe, &self.cancel)? {
                    return Ok(None);
                }
                match stream.finish(end, &self.cancel)? {
                    DecodedFrame::Bgra(frame) => Ok(Some(frame)),
                    DecodedFrame::I420(_) => Err("unexpected FFmpeg native pixel format".into()),
                }
            }
            Decoders::Avc444 { main, aux } => {
                let cold = !main.0.active() || !aux.0.active();
                if cold && !keyframe {
                    return Ok(None);
                }
                let pair = decode_envelope(data, MAX_FRAME_BYTES).map_err(|err| err.to_string())?;
                let end = deadline(cold);
                if !main.0.queue(pair.main, keyframe, &self.cancel)?
                    || !aux.0.queue(pair.aux, keyframe, &self.cancel)?
                {
                    return Err("AVC444 component decoders are out of sync".into());
                }
                let main = main.finish(end, &self.cancel)?;
                let aux = aux.finish(end, &self.cancel)?;
                let [w, h] = self.size.map(|value| value as usize);
                reconstruct_bgra(VARIANT, w, h, &main, &aux)
                    .map(Some)
                    .map_err(|err| err.to_string())
            }
        }
    }
}

/// One software H.264 4:2:0 stream for either component of a packed picture.
/// Plane samples are submitted unchanged, with no RGB or range conversion.
pub(crate) struct ComponentEncoder(StreamEncoder);

impl ComponentEncoder {
    pub fn new(size: [u32; 2], fps: u32, kbps: u32) -> Result<Self, String> {
        Self::open(verified_program(VIDEO_CODEC_AVC444)?, size, fps, kbps)
    }

    fn open(program: &Path, size: [u32; 2], fps: u32, kbps: u32) -> Result<Self, String> {
        StreamEncoder::new(program, Format::I420, size, fps, kbps).map(Self)
    }

    pub fn encode(&mut self, planes: Yuv420, keyframe: bool) -> Result<AccessUnit, String> {
        let end = deadline(keyframe || !self.0.active());
        let cancel = Cancellation::default();
        let result = self
            .queue(planes, keyframe, &cancel)
            .and_then(|()| self.0.finish(end, &cancel));
        if result.is_err() {
            self.0.reset();
        }
        result
    }

    fn queue(
        &mut self,
        planes: Yuv420,
        keyframe: bool,
        cancel: &Cancellation,
    ) -> Result<(), String> {
        let [w, h] = self.0.size().map(|value| value as usize);
        let area = w * h;
        if (planes.width, planes.height) != (w, h)
            || planes.y.len() != area
            || planes.u.len() != area / 4
            || planes.v.len() != area / 4
        {
            return Err("invalid tightly packed FFmpeg I420 input".into());
        }
        self.0
            .queue(vec![planes.y, planes.u, planes.v], keyframe, cancel)
    }
}

pub(crate) struct ComponentDecoder(StreamDecoder);

impl ComponentDecoder {
    pub fn new(size: [u32; 2]) -> Result<Self, String> {
        Self::open(verified_program(VIDEO_CODEC_AVC444)?, size)
    }

    fn open(program: &Path, size: [u32; 2]) -> Result<Self, String> {
        StreamDecoder::new(program, Format::I420, size).map(Self)
    }

    pub fn decode(&mut self, packet: &[u8], keyframe: bool) -> Result<Option<Yuv420>, String> {
        let end = deadline(!self.0.active());
        let cancel = Cancellation::default();
        let result = self.0.queue(packet, keyframe, &cancel).and_then(|queued| {
            if queued {
                self.finish(end, &cancel).map(Some)
            } else {
                Ok(None)
            }
        });
        if result.is_err() {
            self.0.reset();
        }
        result
    }

    fn finish(&self, end: std::time::Instant, cancel: &Cancellation) -> Result<Yuv420, String> {
        match self.0.finish(end, cancel)? {
            DecodedFrame::I420(frame) => Ok(frame),
            DecodedFrame::Bgra(_) => Err("unexpected FFmpeg component pixel format".into()),
        }
    }
}

fn component_size(size: [u32; 2]) -> Option<[u32; 2]> {
    if !codec::supports_size(size, Format::High444) {
        return None;
    }
    let [w, h] = size.map(|value| value as usize);
    let (w, h) = coded_dimensions(VARIANT, w, h).ok()?;
    let coded = [w as u32, h as u32];
    codec::supports_size(coded, Format::I420).then_some(coded)
}

struct Detection {
    native: Result<PathBuf, String>,
    paired: Result<PathBuf, String>,
}

static DETECTION: OnceLock<Detection> = OnceLock::new();
static DETECTION_READY: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

/// Start probing on a background thread. Until it finishes, advertised
/// availability is false so another codec can still be negotiated.
pub(crate) fn start_detection() {
    static START: Once = Once::new();
    START.call_once(|| {
        if let Err(err) = thread::Builder::new()
            .name("rcr-ffmpeg-detection".into())
            .spawn(|| {
                use rcremote::hub::CodecStage::FfmpegLookup;
                let detection = match probe_step(VIDEO_CODEC_H264_444, FfmpegLookup, find_ffmpeg) {
                    Ok(program) => Detection {
                        native: probe(&program, VIDEO_CODEC_H264_444).map(|()| program.clone()),
                        paired: probe_step(VIDEO_CODEC_AVC444, FfmpegLookup, || Ok(program))
                            .and_then(|program| probe(&program, VIDEO_CODEC_AVC444).map(|()| program)),
                    },
                    Err(err) => Detection {
                        native: Err(err.clone()),
                        paired: probe_step(VIDEO_CODEC_AVC444, FfmpegLookup, || Err(err)),
                    },
                };
                publish_detection(detection);
            })
        {
            let reason = format!("starting FFmpeg detection: {err}");
            publish_detection(Detection {
                native: Err(reason.clone()),
                paired: Err(reason),
            });
        }
    });
}

/// Wait for a capability result on a session worker. A true result means
/// detection finished, including when neither codec can be used.
pub(crate) fn wait_detection(timeout: Duration) -> bool {
    start_detection();
    let (lock, ready) = &DETECTION_READY;
    let guard = lock.lock().unwrap_or_else(|err| err.into_inner());
    let _finished = ready.wait_timeout_while(guard, timeout.min(Duration::from_secs(5)), |_| {
        DETECTION.get().is_none()
    });
    DETECTION.get().is_some()
}

fn publish_detection(detection: Detection) {
    let (lock, ready) = &DETECTION_READY;
    let guard = lock.lock().unwrap_or_else(|err| err.into_inner());
    let _ = DETECTION.set(detection);
    drop(guard);
    ready.notify_all();
}

pub(crate) fn encode_available(codec: u8) -> bool {
    unavailable_reason(codec).is_none()
}

pub(crate) fn decode_available(codec: u8) -> bool {
    unavailable_reason(codec).is_none()
}

/// The UI can use this after startup to distinguish a pending probe, a
/// missing executable, and a failing encode/decode round trip.
pub(crate) fn unavailable_reason(codec: u8) -> Option<String> {
    verified_program(codec).err()
}

fn verified_program(codec: u8) -> Result<&'static Path, String> {
    if !matches!(codec, VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444) {
        return Err("unsupported full-chroma codec".into());
    }
    start_detection();
    let ready = DETECTION
        .get()
        .ok_or("FFmpeg capability probe is still running")?;
    let result = if codec == VIDEO_CODEC_H264_444 {
        &ready.native
    } else {
        &ready.paired
    };
    result.as_deref().map_err(Clone::clone)
}

fn find_ffmpeg() -> Result<PathBuf, String> {
    privilege::check()?;
    fn executable(path: &Path) -> Option<PathBuf> {
        if path.is_absolute() && path.is_file() {
            path.canonicalize().ok()
        } else {
            None
        }
    }
    if let Some(path) = env::var_os(FFMPEG_ENV) {
        return executable(Path::new(&path))
            .ok_or_else(|| format!("{FFMPEG_ENV} must identify an absolute FFmpeg executable"));
    }
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Some(path) = env::var_os("PATH") {
        if let Some(program) = env::split_paths(&path).find_map(|dir| executable(&dir.join(name))) {
            return Ok(program);
        }
    }
    #[cfg(windows)]
    if let Some(program) = env::var_os("LOCALAPPDATA").and_then(|root| {
        executable(&PathBuf::from(root).join(r"Microsoft\WinGet\Links\ffmpeg.exe"))
    }) {
        return Ok(program);
    }
    Err(format!("FFmpeg was not found on PATH or via {FFMPEG_ENV}"))
}

fn probe(program: &Path, codec: u8) -> Result<(), String> {
    use rcremote::hub::CodecStage::{FfmpegDecode, FfmpegEncode, FfmpegValidate};

    let size = [96, 64];
    let mut encoder = probe_step(codec, FfmpegEncode, || Encoder::open(program, codec, size, 30, 6_000))?;
    let mut decoder = probe_step(codec, FfmpegDecode, || Decoder::open(program, codec, size))?;
    let mut pixels = Vec::new();
    for x in 0..size[0] * size[1] {
        let step = if codec == VIDEO_CODEC_H264_444 { 1 } else { 8 };
        let color = if x / step % 2 == 0 {
            [220, 128, 40, 255]
        } else {
            [40, 128, 220, 255]
        };
        pixels.extend_from_slice(&color);
    }
    for keyframe in [true, false] {
        let unit = probe_step(codec, FfmpegEncode, || encoder.encode(&pixels, keyframe))
            .map_err(|err| format!("FFmpeg encode probe, IDR={keyframe}: {err}"))?;
        if unit.keyframe != keyframe {
            return probe_step(codec, FfmpegValidate, || Err("FFmpeg did not produce the expected IDR and delta frames".into()));
        }
        let output = probe_step(codec, FfmpegDecode, || {
            decoder.decode(&unit.data, unit.keyframe)?.ok_or_else(|| "FFmpeg probe did not decode a picture".into())
        }).map_err(|err| format!("FFmpeg decode probe, IDR={keyframe}: {err}"))?;
        let offset = if codec == VIDEO_CODEC_H264_444 {
            4
        } else {
            8 * 4
        };
        if output.len() != pixels.len()
            || output[0].saturating_sub(output[2]) < 64
            || output[offset + 2].saturating_sub(output[offset]) < 64
        {
            return probe_step(codec, FfmpegValidate, || Err("FFmpeg did not retain the chroma in the test picture".into()));
        }
    }
    probe_step(codec, FfmpegValidate, || Ok(()))
}

fn probe_step<T>(
    codec: u8,
    stage: rcremote::hub::CodecStage,
    check: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    use rcremote::hub::{CodecResult, CodecStage, DiagnosticCodec};

    let start = std::time::Instant::now();
    let result = check();
    let status = match &result {
        Ok(_) => CodecResult::Passed,
        Err(message) if message.contains("deadline elapsed") => CodecResult::Timeout,
        Err(_) if stage == CodecStage::FfmpegLookup => CodecResult::Unavailable,
        Err(_) => CodecResult::Failed,
    };
    if let Some(codec) = DiagnosticCodec::from_wire(codec) {
        use crate::telemetry::codec::{diagnostic, probe};
        probe(diagnostic(codec, stage, status, start.elapsed()));
    }
    result
}

#[cfg(test)]
mod tests;
