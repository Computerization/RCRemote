use super::{
    control::Controls,
    desktop::{self, Update},
    vt, Desktop,
};
use crate::full_chroma_session::{is_full_chroma, IdrGate, IdrStatus};
use crate::tr;
use rcremote::codec::{self, FrameBegin, FrameMode};
use rcremote::proto::{
    Frame, MsgType, VIDEO_CODEC_DESKTOP, VIDEO_CODEC_EPOCH, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC,
    VIDEO_CODEC_LOSSLESS, VIDEO_CODEC_RAW,
};
use rcremote::quic;
use rcremote::transport::ConnectAttempt;
use rcremote::util;
use std::borrow::Cow;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

pub(super) struct Encoder {
    width: u16,
    height: u16,
    frame_id: u32,
    previous: Vec<u8>,
}

// One outstanding capture per session. Do not wait seconds for an obsolete
// raw frame; if the link cannot sustain it, return to compressed tiles.
const FRAME_BUDGET: Duration = Duration::from_millis(750);

fn fallback(
    state: &Controls,
    writer: &std::sync::Mutex<rcremote::net::ConnWriter>,
    failed: u8,
    revision: u64,
) -> Result<(), String> {
    let mut selection = state.selection.lock().unwrap();
    if selection.revision == revision
        && state
            .codec
            .compare_exchange(
                failed,
                VIDEO_CODEC_DESKTOP,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    {
        selection.revision = selection.revision.wrapping_add(1);
        state.keyframe.store(true, Ordering::Release);
        writer
            .lock()
            .unwrap()
            .send(&Frame::new(
                MsgType::VideoCodec,
                selection.request,
                vec![VIDEO_CODEC_DESKTOP],
            ))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

impl Encoder {
    pub(super) fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            frame_id: 1,
            previous: Vec::new(),
        }
    }

    pub(super) fn run(
        mut self,
        video: &quic::video::Sender,
        desktop: &mut impl Desktop,
        state: &Controls,
        attempt: &ConnectAttempt,
        writer: &std::sync::Mutex<rcremote::net::ConnWriter>,
    ) -> Result<(), String> {
        let mut pixels = Vec::new();
        let mut surface = None;
        let mut hardware = None;
        let mut full_chroma = crate::full_chroma_session::Encoder::default();
        let mut idr_gate = IdrGate::default();
        let mut active = VIDEO_CODEC_DESKTOP;
        let mut next_slot = Instant::now();
        let mut previous_interval = Duration::ZERO;
        let mut pending_pixels = false;
        let mut sent_frame = false;
        let mut started = Instant::now();
        let mut epoch = 1u32;
        let mut active_revision = 0;
        writer
            .lock()
            .unwrap()
            .send(&Frame::new(
                MsgType::VideoCodec,
                0,
                vec![VIDEO_CODEC_EPOCH, 0],
            ))
            .map_err(|error| error.to_string())?;
        while !state.done.load(Ordering::Acquire) && !attempt.is_cancelled() {
            let mut epoch_pending = false;
            let requested = state.requested.lock().unwrap().take();
            if let Some(mode) = requested {
                if (mode.0, mode.1) != desktop.dimensions() && desktop.modes().contains(&mode) {
                    match desktop.resize(mode) {
                        Ok(()) => {
                            // A fresh epoch isolates late QUIC packets and invalidates the old
                            // delta baseline without reconnecting or restarting the input sink.
                            let (w, h) = desktop.dimensions();
                            epoch_pending = true;
                            self = Self::new(w, h);
                            pixels.clear();
                            surface = None;
                            hardware = None;
                            pending_pixels = false;
                            sent_frame = false;
                            started = Instant::now();
                            next_slot = started;
                            *state.applied.lock().unwrap() = Some(crate::display::Resolution(w, h));
                        }
                        Err(err) => rcremote::warn2!("[mac-host] resize rejected: {err}"),
                    }
                }
            }
            let interval = Duration::from_secs(1) / state.fps.load(Ordering::Relaxed);
            let now = Instant::now();
            if interval != previous_interval {
                previous_interval = interval;
                next_slot = now;
            }
            if let Some(wait) = next_slot
                .checked_duration_since(now + interval / 8)
                .filter(|_| !epoch_pending)
            {
                // ScreenCaptureKit retains the newest frame while the sender is paced.
                thread::sleep(wait.min(super::POLL));
                continue;
            }

            let (selection, mode) = {
                let selection = state.selection.lock().unwrap();
                (*selection, state.codec.load(Ordering::Acquire))
            };
            let full_chroma_mode = is_full_chroma(mode);
            let selection_changed = mode != active || selection.revision != active_revision;
            let idr_status = if full_chroma_mode && !selection_changed && !epoch_pending {
                idr_gate.poll(video, epoch, Instant::now())
            } else {
                IdrStatus::Ready
            };
            let transport_failed = if full_chroma_mode {
                idr_status == IdrStatus::Recover
            } else {
                video.needs_keyframe()
            };
            let forced = state.keyframe.swap(false, Ordering::AcqRel) | transport_failed;
            // An IDR repairs full-chroma references without resetting a warm
            // client decoder on a source or selection that stayed the same.
            epoch_pending |= selection_changed || (!full_chroma_mode && forced && sent_frame);
            if epoch_pending {
                idr_gate = IdrGate::default();
                full_chroma = crate::full_chroma_session::Encoder::default();
                epoch = epoch.wrapping_add(1).max(1);
                if selection.request != 0 {
                    let mut payload = vec![VIDEO_CODEC_EPOCH, mode];
                    payload.extend_from_slice(&epoch.to_le_bytes());
                    writer
                        .lock()
                        .unwrap()
                        .send(&Frame::new(MsgType::VideoCodec, selection.request, payload))
                        .map_err(|error| error.to_string())?;
                }
                super::publish_display(writer, desktop, epoch)?;
                desktop.refresh();
                if selection_changed {
                    surface = None;
                    pending_pixels = false;
                } else if sent_frame {
                    // Recovery can reuse the last capture on an idle desktop.
                    if !pending_pixels && !matches!(mode, VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC) {
                        pixels.clone_from(&self.previous);
                    }
                    pending_pixels = true;
                }
                hardware = None;
                sent_frame = false;
                started = Instant::now();
                active = mode;
                active_revision = selection.revision;
                if matches!(mode, VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC) {
                    // Do not retain two CPU canvases while encoding surfaces.
                    pixels = Vec::new();
                    self.previous = Vec::new();
                }
            }
            if idr_status == IdrStatus::Wait && !forced {
                // ScreenCaptureKit retains the newest picture while we wait.
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            let vt_mode = matches!(mode, VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC);
            if vt_mode {
                if let Some(latest) = desktop.read_surface()? {
                    surface = Some(latest);
                    pending_pixels = true;
                }
            } else {
                let len = usize::from(self.width) * usize::from(self.height) * 4;
                pixels.resize(len, 0);
                self.previous.resize(len, 0);
                pending_pixels |= desktop.read(&mut pixels)?;
            }
            if !pending_pixels && !sent_frame {
                if started.elapsed() > Duration::from_secs(5) {
                    if vt_mode {
                        fallback(state, writer, mode, selection.revision)?;
                        continue;
                    }
                    return Err(tr!(
                        "未收到 Mac 屏幕画面。",
                        "No frames arrived from the Mac display."
                    )
                    .into());
                }
                continue;
            }
            let recovery = forced | !sent_frame;
            if !pending_pixels && !recovery {
                continue;
            }
            let now = Instant::now();
            next_slot = (next_slot + interval).max(now + interval * 3 / 4);
            let update = if full_chroma_mode {
                let source = if pending_pixels { &pixels } else { &self.previous };
                match full_chroma.encode(mode, [self.width.into(), self.height.into()],
                    state.fps.load(Ordering::Relaxed), state.kbps.load(Ordering::Relaxed),
                    source, recovery, self.frame_id, 0) {
                    Ok(encoded) => Update { begin: encoded.begin, tiles: Vec::new(), payload: Cow::Owned(encoded.bytes) },
                    Err(error) => {
                        rcremote::warn2!("[mac-host] full_chroma_encode_failed: {error}");
                        full_chroma = crate::full_chroma_session::Encoder::default();
                        fallback(state, writer, mode, selection.revision)?;
                        continue;
                    }
                }
            } else if vt_mode {
                let Some(pixel) = surface.as_ref() else {
                    continue;
                };
                let fps = state.fps.load(Ordering::Relaxed);
                let kbps = state.kbps.load(Ordering::Relaxed);
                let result = (|| {
                    if hardware.is_none() {
                        hardware = Some(vt::Encoder::with_video_codec(
                            self.width,
                            self.height,
                            mode,
                        )?);
                    }
                    hardware
                        .as_mut()
                        .unwrap()
                        .encode(pixel.0, fps, kbps, recovery)
                })();
                match result {
                    Ok((packet, idr)) if idr || !recovery => {
                        self.encoded(packet, idr, mode == VIDEO_CODEC_HEVC)
                    }
                    other => {
                        let reason = other.err().unwrap_or_else(|| "IDR missing".into());
                        rcremote::warn2!("[mac-host] VideoToolbox fallback: {reason}");
                        fallback(state, writer, mode, selection.revision)?;
                        continue;
                    }
                }
            } else {
                let current = if pending_pixels {
                    &pixels
                } else {
                    &self.previous
                };
                let Some(update) = desktop::encode(
                    current,
                    &self.previous,
                    self.width,
                    self.height,
                    self.frame_id,
                    recovery,
                    mode == VIDEO_CODEC_RAW,
                    mode == VIDEO_CODEC_LOSSLESS,
                ) else {
                    pending_pixels = false;
                    continue;
                };
                update
            };
            if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
                break;
            }
            let selection_changed = {
                let current = state.selection.lock().unwrap();
                current.revision != selection.revision
                    || state.codec.load(Ordering::Acquire) != mode
            };
            if selection_changed {
                state.keyframe.store(true, Ordering::Release);
                continue;
            }
            let send_started = Instant::now();
            let result = match update.payload {
                Cow::Borrowed(bytes) => video.send(
                    epoch,
                    &update.begin,
                    &update.tiles,
                    bytes,
                    FRAME_BUDGET,
                    false,
                ),
                Cow::Owned(bytes) => video.send_owned(
                    epoch,
                    &update.begin,
                    &update.tiles,
                    bytes,
                    FRAME_BUDGET,
                    false,
                ),
            };
            let Ok(report) = result else { break };
            self.frame_id = self.frame_id.wrapping_add(1);
            if report.delivered {
                if full_chroma_mode {
                    if update.begin.is_keyframe() {
                        idr_gate.sent_idr(
                            epoch, update.begin.frame_id, send_started + FRAME_BUDGET, recovery,
                        );
                    } else {
                        idr_gate.sent_delta(Instant::now());
                    }
                }
                sent_frame = true;
                if pending_pixels && !vt_mode {
                    std::mem::swap(&mut self.previous, &mut pixels);
                }
                pending_pixels = false;
            } else {
                if mode == VIDEO_CODEC_RAW {
                    fallback(state, writer, mode, selection.revision)?;
                }
                state.keyframe.store(true, Ordering::Release);
            }
        }
        Ok(())
    }

    fn encoded(&self, packet: Vec<u8>, idr: bool, hevc: bool) -> Update<'static> {
        let begin = FrameBegin {
            frame_id: self.frame_id,
            width: self.width,
            height: self.height,
            stride: u32::from(self.width) * 4,
            fmt: codec::FMT_BGRA,
            chunks: 0,
            comp: 0,
            crc: util::crc32(&packet),
            monitor: 0,
            ts_ms: util::now_ms(),
            mode: if hevc {
                if idr {
                    FrameMode::HevcKey
                } else {
                    FrameMode::HevcDelta
                }
            } else if idr {
                FrameMode::H264Key
            } else {
                FrameMode::H264Delta
            } as u8,
            tile: 0,
            tile_count: 0,
        };
        Update {
            begin,
            tiles: Vec::new(),
            payload: Cow::Owned(packet),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::control::{Input, InputSink};
    use super::*;
    use rcremote::net::Conn;
    use rcremote::quic::{Listener, QuicTransport};
    use rcremote::transport::TransportKind;

    struct TestInput;
    impl InputSink for TestInput {
        fn send(&mut self, _: Input) {}
    }

    struct TestDesktop;
    impl Desktop for TestDesktop {
        type Input = TestInput;
        fn dimensions(&self) -> (u16, u16) {
            (64, 64)
        }
        fn input(&self) -> TestInput {
            TestInput
        }
        fn read(&mut self, pixels: &mut [u8]) -> Result<bool, String> {
            thread::sleep(Duration::from_millis(5));
            pixels.fill(127);
            Ok(true)
        }
    }

    #[test]
    fn codec_switches_and_recovery_confirm_fresh_epochs() {
        const TIMEOUT: Duration = Duration::from_secs(5);
        let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let host = thread::spawn(move || {
            let incoming = listener.accept(TIMEOUT).unwrap();
            let (transport, _) = incoming.establish(TransportKind::Direct).unwrap();
            let conn = Conn::new(Box::new(transport)).unwrap();
            super::super::stream(conn, TestDesktop, &ConnectAttempt::default(), || true).unwrap();
        });
        let transport =
            QuicTransport::connect(&address, TIMEOUT, &ConnectAttempt::default()).unwrap();
        let conn = Conn::new(Box::new(transport)).unwrap();
        let (mut reader, mut writer) = conn.into_split();
        let mut video = reader.video_receiver().unwrap();
        let mut previous_epoch = 1;
        for (request, modes) in [
            (1, vec![VIDEO_CODEC_LOSSLESS]),
            (3, vec![VIDEO_CODEC_DESKTOP, VIDEO_CODEC_LOSSLESS]),
            (3, Vec::new()),
        ] {
            if modes.is_empty() {
                writer
                    .send(&Frame::new(MsgType::RequestKeyFrame, 0, vec![]))
                    .unwrap();
            } else {
                let first_request = request + 1 - modes.len() as u32;
                for (index, mode) in modes.into_iter().enumerate() {
                    writer
                        .send(&Frame::new(
                            MsgType::VideoCodec,
                            first_request + index as u32,
                            vec![mode],
                        ))
                        .unwrap();
                }
            }
            let deadline = Instant::now() + TIMEOUT;
            let epoch = loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "epoch confirmation timed out");
                let Some(frame) = reader.recv_timeout(remaining).unwrap() else {
                    continue;
                };
                if frame.msg_type != MsgType::VideoCodec as u16 || frame.seq != request {
                    continue;
                }
                if let [VIDEO_CODEC_EPOCH, VIDEO_CODEC_LOSSLESS, a, b, c, d] =
                    frame.payload.as_slice()
                {
                    let epoch = u32::from_le_bytes([*a, *b, *c, *d]);
                    if epoch > previous_epoch {
                        break epoch;
                    }
                }
            };
            // Confirmation must precede its ScreenInfo on the control stream.
            let screen = reader.recv_timeout(TIMEOUT).unwrap().unwrap();
            assert_eq!(
                (screen.msg_type, screen.seq),
                (MsgType::ScreenInfo as u16, epoch)
            );
            let deadline = Instant::now() + TIMEOUT;
            loop {
                assert!(Instant::now() < deadline, "new epoch keyframe timed out");
                if let Some(packet) = video.try_recv() {
                    if packet.epoch == epoch {
                        assert!(packet.begin.is_keyframe());
                        assert_eq!(packet.begin.fmt, codec::FMT_BGRA);
                        break;
                    }
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            previous_epoch = epoch;
        }
        writer
            .send(&Frame::new(MsgType::Disconnect, 0, vec![]))
            .unwrap();
        host.join().unwrap();
    }
}
