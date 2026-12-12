use crate::display::Resolution;
use rcremote::net::{ConnReader, ConnWriter};
use rcremote::proto::{Frame, MsgType, Reader, Writer};
use rcremote::proto::{
    VIDEO_CODEC_DESKTOP, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC, VIDEO_CODEC_LOSSLESS, VIDEO_CODEC_RAW,
};
use rcremote::transport::ConnectAttempt;
use rcremote::util;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(super) const MAX_FPS: u32 = 120;
const DEFAULT_FPS: u32 = 60;

pub(super) trait InputSink: Send {
    fn send(&mut self, input: Input);
    fn resize(&mut self, _: Resolution) {}
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Input {
    Move(i32, i32),
    Button(u8, bool),
    Wheel(i16, bool),
    Key(u16, bool),
    Text(Vec<u16>),
}

pub(super) fn announce(writer: &Mutex<ConnWriter>, codec: u8) -> Result<(), String> {
    writer
        .lock()
        .unwrap()
        .send(&Frame::new(MsgType::VideoCodec, 0, vec![codec]))
        .map_err(|e| e.to_string())
}

pub(super) struct Controls {
    pub(super) direct: bool,
    pub(super) vt: bool,
    pub(super) hevc: bool,
    pub(super) codec: AtomicU8,
    pub(super) kbps: AtomicU32,
    pub(super) done: AtomicBool,
    pub(super) keyframe: AtomicBool,
    pub(super) fps: AtomicU32,
    // Only the capture thread may apply a mode. Rapid selections coalesce.
    pub(super) requested: Mutex<Option<Resolution>>,
    pub(super) applied: Mutex<Option<Resolution>>,
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            direct: false,
            vt: false,
            hevc: false,
            codec: AtomicU8::new(VIDEO_CODEC_DESKTOP),
            kbps: AtomicU32::new(20_000),
            done: AtomicBool::new(false),
            keyframe: AtomicBool::new(true),
            fps: AtomicU32::new(DEFAULT_FPS),
            requested: Mutex::default(),
            applied: Mutex::default(),
        }
    }
}

pub(super) fn receive_controls(
    mut reader: ConnReader,
    writer: &Mutex<ConnWriter>,
    state: &Controls,
    attempt: &ConnectAttempt,
    mut input: impl InputSink,
    authorized: fn() -> bool,
) {
    let mut last = Instant::now();
    while !state.done.load(Ordering::Acquire) && !attempt.is_cancelled() {
        let frame = match reader.recv() {
            Ok(Some(frame)) => frame,
            Ok(None) if last.elapsed() < Duration::from_secs(35) => continue,
            _ => break,
        };
        last = Instant::now();
        if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
            break;
        }
        let mut payload = Reader::new(&frame.payload);
        match MsgType::from_u16(frame.msg_type) {
            Some(MsgType::Ping) => {
                let mut pong = Writer::new();
                pong.u64(util::now_ms());
                if writer
                    .lock()
                    .unwrap()
                    .send(&Frame::new(MsgType::Pong, frame.seq, pong.finish()))
                    .is_err()
                {
                    break;
                }
            }
            Some(MsgType::RequestKeyFrame) => state.keyframe.store(true, Ordering::Release),
            Some(MsgType::SetDisplayMode) if frame.payload.len() == 5 => {
                if payload.u8().ok() == Some(0) && authorized() {
                    if let Ok(mode) = Resolution::read(&mut payload) {
                        *state.requested.lock().unwrap() = Some(mode);
                    }
                }
            }
            Some(MsgType::VideoCodec) => {
                let mode = match frame.payload.as_slice() {
                    [VIDEO_CODEC_DESKTOP] => VIDEO_CODEC_DESKTOP,
                    [VIDEO_CODEC_H264] if state.vt => VIDEO_CODEC_H264,
                    [VIDEO_CODEC_RAW] if state.direct => VIDEO_CODEC_RAW,
                    [VIDEO_CODEC_HEVC] if state.hevc => VIDEO_CODEC_HEVC,
                    [VIDEO_CODEC_LOSSLESS] => VIDEO_CODEC_LOSSLESS,
                    [VIDEO_CODEC_H264] | [VIDEO_CODEC_HEVC] | [VIDEO_CODEC_RAW] => {
                        if writer
                            .lock()
                            .unwrap()
                            .send(&Frame::new(
                                MsgType::VideoCodec,
                                frame.seq,
                                vec![VIDEO_CODEC_DESKTOP],
                            ))
                            .is_err()
                        {
                            break;
                        }
                        VIDEO_CODEC_DESKTOP
                    }
                    _ => continue,
                };
                if state.codec.swap(mode, Ordering::AcqRel) != mode {
                    state.keyframe.store(true, Ordering::Release);
                }
            }
            Some(MsgType::SetQuality) => {
                if payload.u32().is_ok() {
                    state.fps.store(
                        payload.u32().unwrap_or(DEFAULT_FPS).clamp(1, MAX_FPS),
                        Ordering::Relaxed,
                    );
                    if let Ok(kbps) = payload.u32() {
                        state.kbps.store(kbps, Ordering::Relaxed);
                    }
                }
            }
            Some(MsgType::AudioMode) if frame.payload == [1] => {
                let _ = writer.lock().unwrap().send(&Frame::new(
                    MsgType::AudioMode,
                    frame.seq,
                    vec![0],
                ));
            }
            Some(MsgType::Disconnect) => break,
            Some(kind) => {
                if let Ok(Some(command)) = decode_input(kind, payload) {
                    if !authorized() {
                        break;
                    }
                    if let Some(mode) = state.applied.lock().unwrap().take() {
                        input.resize(mode);
                    }
                    input.send(command);
                }
            }
            None => {}
        }
    }
    state.done.store(true, Ordering::Release);
    // Interrupt an in-flight raw frame as soon as the control session ends.
    reader.shutdown();
}

pub(super) fn decode_input(
    kind: MsgType,
    mut payload: Reader<'_>,
) -> Result<Option<Input>, String> {
    let input = match kind {
        MsgType::MouseMove => Input::Move(payload.i32()?, payload.i32()?),
        MsgType::MouseButton => {
            let (button, down) = (payload.u8()?, payload.u8()?);
            if button > 4 || down > 1 {
                return Ok(None);
            }
            Input::Button(button, down == 1)
        }
        MsgType::MouseWheel => {
            let delta = payload.i16()?;
            let horizontal = match payload.remaining() {
                0 => false,
                _ => match payload.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Ok(None),
                },
            };
            Input::Wheel(delta, horizontal)
        }
        MsgType::KeyEvent => match payload.u8()? {
            0 => {
                let (key, down) = (payload.u16()?, payload.u8()?);
                if down > 1 {
                    return Ok(None);
                }
                Input::Key(key, down == 1)
            }
            1 => {
                let length = payload.u32()? as usize;
                if length == 0 || length % 2 != 0 || length > 16_384 {
                    return Ok(None);
                }
                let units = payload
                    .take(length)?
                    .chunks_exact(2)
                    .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
                    .collect::<Vec<_>>();
                if char::decode_utf16(units.iter().copied()).any(|unit| unit.is_err()) {
                    return Ok(None);
                }
                Input::Text(units)
            }
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    Ok((payload.remaining() == 0).then_some(input))
}
