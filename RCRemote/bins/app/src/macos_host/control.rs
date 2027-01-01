use crate::display::Resolution;
use rcremote::net::{ConnReader, ConnWriter};
use rcremote::proto::{Frame, MsgType, Reader, Writer};
use rcremote::proto::{
    VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444, VIDEO_CODEC_AV1, VIDEO_CODEC_DESKTOP, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC, VIDEO_CODEC_LOSSLESS,
    VIDEO_CODEC_RAW, VIDEO_DECODER_CAPABILITIES, VIDEO_DECODER_MASK,
};
use rcremote::rate::adaptive::Profile;
use rcremote::transport::ConnectAttempt;
use rcremote::util;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(super) const MAX_FPS: u32 = 120;
const DEFAULT_FPS: u32 = 60;
pub(super) const FULL_CHROMA_CODECS: [u8; 2] = [VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444];

pub(super) trait InputSink: Send {
    fn send(&mut self, input: Input);
    fn send_authorized(&mut self, input: Input, authorized: fn() -> bool) -> bool {
        if !authorized() {
            return false;
        }
        self.send(input);
        true
    }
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

const MAX_PENDING_INPUTS: usize = 128;

struct QueuedInput {
    command: Input,
    #[cfg(test)]
    received_at: Instant,
}

impl From<Input> for QueuedInput {
    fn from(command: Input) -> Self {
        Self {
            command,
            #[cfg(test)]
            received_at: Instant::now(),
        }
    }
}

struct InputQueue {
    wake: Condvar,
    inner: Mutex<Option<VecDeque<QueuedInput>>>,
}

impl InputQueue {
    fn new() -> Self {
        Self {
            wake: Condvar::new(),
            inner: Mutex::new(Some(VecDeque::new())),
        }
    }

    fn offer(&self, input: QueuedInput) -> bool {
        let mut queue = self.inner.lock().unwrap();
        let Some(queue) = queue.as_mut() else {
            return false;
        };
        if let (Input::Move(..), Some(last @ QueuedInput { command: Input::Move(..), .. })) =
            (&input.command, queue.back_mut())
        {
            // Retain the newest position without crossing a click, key or wheel event.
            *last = input;
            return true;
        }
        if queue.len() == MAX_PENDING_INPUTS {
            return false;
        }
        queue.push_back(input);
        self.wake.notify_one();
        true
    }

    fn take(&self) -> Option<QueuedInput> {
        let mut guard = self.inner.lock().unwrap();
        loop {
            if let Some(input) = guard.as_mut()?.pop_front() {
                return Some(input);
            }
            guard = self.wake.wait(guard).unwrap();
        }
    }

    fn stop(&self) {
        *self.inner.lock().unwrap() = None;
        self.wake.notify_one();
    }
}

#[derive(Clone, Copy)]
enum PointerPolicy {
    Legacy,
    #[cfg(test)]
    Immediate,
    Filtered,
}

#[derive(Default)]
struct PointerFeedback {
    position: Option<(i32, i32)>,
    last_change: Option<Instant>,
    last_feedback: Option<(i32, i32)>,
}

impl PointerFeedback {
    fn motion(&mut self, (x, y): (i32, i32), now: Instant, policy: PointerPolicy) -> bool {
        let position = (x, y);
        let previous = self.position.replace(position);
        let distance = |(px, py)| x.abs_diff(px).max(y.abs_diff(py));
        match policy {
            PointerPolicy::Legacy => {
                self.last_change = None;
                self.last_feedback = None;
                previous.is_some_and(|point| distance(point) >= 24)
            }
            #[cfg(test)]
            PointerPolicy::Immediate => previous != Some(position),
            PointerPolicy::Filtered => {
                if previous == Some(position) {
                    return false;
                }
                let was_idle = self.last_change.replace(now)
                    .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(24));
                let deliberate_step = previous.is_some_and(|point| distance(point) >= 4);
                let accumulated = self.last_feedback.is_some_and(|point| distance(point) >= 8);
                if was_idle || deliberate_step || accumulated {
                    self.last_feedback = Some(position);
                    return true;
                }
                false
            }
        }
    }
}

#[derive(Default)]
pub(super) struct InputPriority(AtomicU64);

impl InputPriority {
    const ENABLED: u64 = 1;
    const PENDING: u64 = 2;
    const GENERATION_STEP: u64 = 4;

    fn enabled(&self) -> bool {
        self.0.load(Ordering::Acquire) & Self::ENABLED != 0
    }

    pub(super) fn configure(&self, enabled: bool) -> bool {
        if self.enabled() == enabled {
            return false;
        }
        // Only the video thread changes the enabled bit.
        if enabled {
            self.0.fetch_or(Self::ENABLED, Ordering::AcqRel);
        } else {
            self.0.fetch_and(!(Self::ENABLED | Self::PENDING), Ordering::AcqRel);
        }
        true
    }

    fn mark(&self) -> bool {
        self.0.fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
            (state & Self::ENABLED != 0)
                .then(|| state.wrapping_add(Self::GENERATION_STEP) | Self::PENDING)
        }).is_ok_and(|previous| previous & Self::PENDING == 0)
    }

    pub(super) fn pending(&self) -> Option<u64> {
        let state = self.0.load(Ordering::Acquire);
        (state & Self::PENDING != 0).then_some(state)
    }

    pub(super) fn acknowledge(&self, generation: u64) {
        // Taking a surface must not clear a newer event posted during the read.
        let _ = self.0.compare_exchange(
            generation, generation & !Self::PENDING, Ordering::AcqRel, Ordering::Acquire,
        );
    }
}

#[derive(Default)]
pub(super) struct FeedbackHistory {
    enabled: bool,
    posted: VecDeque<u64>,
}

impl FeedbackHistory {
    const LIMIT: usize = 8;

    pub(super) fn configure(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.posted.clear();
    }

    fn post(&mut self, ticks: u64) {
        if !self.enabled {
            return;
        }
        // Preserve the oldest outstanding posts plus the latest input under
        // bursts. A frame acknowledges only the posts at or before its capture.
        if self.posted.len() == Self::LIMIT {
            self.posted.pop_back();
        }
        self.posted.push_back(ticks);
    }

    pub(super) fn represented_by(&self, capture_ticks: u64) -> bool {
        self.posted.front().is_some_and(|ticks| *ticks <= capture_ticks)
    }

    pub(super) fn presented(&mut self, capture_ticks: u64) {
        while self.represented_by(capture_ticks) {
            self.posted.pop_front();
        }
    }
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
    pub(super) capture_wake: Option<super::native::CaptureWake>,
    pub(super) pacing_wake: (Mutex<u64>, Condvar),
    pub(super) vt: bool,
    pub(super) hevc: bool,
    pub(super) full_chroma: OnceLock<u8>,
    pub(super) codec: AtomicU8,
    // Serialize selection metadata with codec updates, including same-codec
    // requests and rapid A -> B -> A transitions.
    pub(super) selection: Mutex<Selection>,
    pub(super) kbps: AtomicU32,
    pub(super) quality: super::SessionQuality,
    pub(super) profile: AtomicU8,
    pub(super) done: AtomicBool,
    pub(super) keyframe: AtomicBool,
    pub(super) peer_keyframe_requested: AtomicBool,
    #[cfg(test)]
    pub(super) peer_keyframe_received: Mutex<Option<Instant>>,
    pub(super) input_priority: InputPriority,
    pub(super) input_priority_ticks: Option<AtomicU64>,
    pub(super) feedback_history: Mutex<FeedbackHistory>,
    #[cfg(test)]
    pub(super) input_measurement: Option<std::sync::mpsc::Sender<super::latency_test::InputSample>>,
    pub(super) fps: AtomicU32,
    // Only the capture thread may apply a mode. Rapid selections coalesce.
    pub(super) requested: Mutex<Option<Resolution>>,
    pub(super) applied: Mutex<Option<Resolution>>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Selection {
    pub(super) request: u32,
    pub(super) revision: u64,
    pub(super) decoder_mask: Option<u8>,
}

impl Controls {
    pub(super) fn full_chroma_codecs(&self) -> u8 {
        *self.full_chroma.get_or_init(|| {
            crate::full_chroma::wait_detection(Duration::from_secs(5));
            FULL_CHROMA_CODECS.into_iter()
                .filter(|&codec| crate::full_chroma::encode_available(codec))
                .fold(0, |mask, codec| mask | (1 << codec))
        })
    }

    pub(super) fn select_codec(&self, payload: &[u8], request: u32) -> Option<bool> {
        let mut selection = self.selection.lock().unwrap();
        if let [VIDEO_DECODER_CAPABILITIES, mask] = payload {
            selection.decoder_mask = Some(mask & VIDEO_DECODER_MASK);
            return None;
        }
        let &[requested @ (VIDEO_CODEC_DESKTOP | VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC
        | VIDEO_CODEC_AV1 | VIDEO_CODEC_RAW | VIDEO_CODEC_LOSSLESS | VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444)] = payload
        else {
            return None;
        };
        // H.264/HEVC remain selectable by legacy controllers without a mask.
        let supported = match requested {
            VIDEO_CODEC_H264 => self.vt,
            VIDEO_CODEC_HEVC => self.hevc,
            VIDEO_CODEC_RAW => self.direct,
            VIDEO_CODEC_AV1 => false,
            VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444 => {
                selection.decoder_mask.unwrap_or(0) & (1 << requested) != 0
                    && self.full_chroma_codecs() & (1 << requested) != 0
            }
            _ => true,
        };
        let mode = if supported {
            requested
        } else {
            VIDEO_CODEC_DESKTOP
        };
        self.codec.store(mode, Ordering::Release);
        selection.request = request;
        selection.revision = selection.revision.wrapping_add(1);
        self.keyframe.store(true, Ordering::Release);
        drop(selection);
        self.wake_capture();
        Some(supported)
    }

    fn wake_capture(&self) {
        let (revision, wake) = &self.pacing_wake;
        let mut revision = revision.lock().unwrap();
        *revision = revision.wrapping_add(1);
        wake.notify_one();
        drop(revision);
        if let Some(wake) = &self.capture_wake {
            wake.notify();
        }
    }

    pub(super) fn pacing_revision(&self) -> u64 {
        *self.pacing_wake.0.lock().unwrap()
    }

    pub(super) fn wait_while_paced(&self, revision: u64, wait: Duration) {
        let (current, wake) = &self.pacing_wake;
        drop(wake.wait_timeout_while(current.lock().unwrap(), wait, |current| *current == revision));
    }
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            direct: false,
            capture_wake: None,
            pacing_wake: Default::default(),
            vt: false,
            hevc: false,
            full_chroma: OnceLock::new(),
            codec: AtomicU8::new(VIDEO_CODEC_DESKTOP),
            selection: Mutex::default(),
            kbps: AtomicU32::new(20_000),
            quality: super::SessionQuality::default(),
            profile: AtomicU8::new(Profile::Balanced as u8),
            done: AtomicBool::new(false),
            keyframe: AtomicBool::new(true),
            peer_keyframe_requested: AtomicBool::new(false),
            #[cfg(test)]
            peer_keyframe_received: Mutex::default(),
            input_priority: InputPriority::default(),
            #[cfg(test)]
            input_priority_ticks: std::env::var_os("RCR_LATENCY_HEVC_FRESH_INPUT").map(|_| AtomicU64::new(0)),
            #[cfg(not(test))]
            input_priority_ticks: Some(AtomicU64::new(0)),
            feedback_history: Mutex::default(),
            #[cfg(test)]
            input_measurement: None,
            fps: AtomicU32::new(DEFAULT_FPS),
            requested: Mutex::default(),
            applied: Mutex::default(),
        }
    }
}

impl Controls {
    pub(super) fn profile(&self) -> Profile {
        Profile::from_wire(self.profile.load(Ordering::Relaxed)).unwrap_or(Profile::Balanced)
    }
}

fn reply_pong(writer: &Mutex<ConnWriter>, seq: u32) -> std::io::Result<()> {
    let mut pong = Writer::new();
    pong.u64(util::now_ms());
    writer.lock().unwrap().send(&Frame::new(MsgType::Pong, seq, pong.finish()))
}

/// Only pings are processed before the authorized desktop is ready.
pub(super) fn wait_for_desktop<T>(
    mut reader: ConnReader,
    writer: &Mutex<ConnWriter>,
    attempt: &ConnectAttempt,
    ready: mpsc::Receiver<T>,
) -> Option<(ConnReader, VecDeque<Frame>, T)> {
    let mut pending = VecDeque::new();
    let mut bytes = 0;
    while !attempt.is_cancelled() {
        match ready.try_recv() {
            Ok(desktop) => return Some((reader, pending, desktop)),
            Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        match reader.recv() {
            Ok(Some(frame)) => match MsgType::from_u16(frame.msg_type) {
                Some(MsgType::Ping) => {
                    if reply_pong(writer, frame.seq).is_err() {
                        break;
                    }
                }
                Some(MsgType::Disconnect) => break,
                _ => {
                    bytes += frame.payload.len();
                    pending.push_back(frame);
                    // Preserve order and backpressure if a peer fills the startup buffer.
                    if pending.len() >= 32 || bytes >= 16 * 1024 {
                        return ready.recv().ok().map(|desktop| (reader, pending, desktop));
                    }
                }
            },
            Ok(None) => {}
            Err(_) => break,
        }
    }
    reader.shutdown();
    None
}

pub(super) fn receive_controls(
    reader: ConnReader,
    pending: VecDeque<Frame>,
    writer: &Mutex<ConnWriter>,
    state: &Controls,
    attempt: &ConnectAttempt,
    mut input: impl InputSink,
    authorized: fn() -> bool,
) {
    let mut apply = |queued: QueuedInput, _prioritized: bool| {
        if let Some(mode) = state.applied.lock().unwrap().take() {
            input.resize(mode);
        }
        #[cfg(test)]
        let measured = state.input_measurement.as_ref().and_then(|tx| {
            super::latency_test::InputProbe::from_input(&queued.command).map(|probe| (tx, probe))
        });
        let accepted = input.send_authorized(queued.command, authorized);
        #[cfg(test)]
        if let Some((tx, probe)) = measured.filter(|_| accepted) {
            let _ = tx.send(super::latency_test::InputSample {
                probe,
                received_at: queued.received_at,
                posted_at: Instant::now(),
                posted_ticks: unsafe { super::latency_test::mach_absolute_time() },
                prioritized: _prioritized,
            });
        }
        accepted
    };
    if state.capture_wake.is_none() {
        read_controls(reader, pending, writer, state, attempt, authorized, |command| apply(command, false));
        return;
    }

    // Quartz checks and event posting can block on WindowServer. Keep decoding
    // controls and servicing recovery even when a high-rate pointer fills the input queue.
    let queue = InputQueue::new();
    let hevc_pointer_policy = PointerPolicy::Filtered;
    #[cfg(test)]
    let hevc_pointer_policy = if std::env::var_os("RCR_LATENCY_POINTER_PRIORITY_LEGACY").is_some() {
        PointerPolicy::Legacy
    } else if std::env::var_os("RCR_LATENCY_POINTER_PRIORITY_IMMEDIATE").is_some() {
        PointerPolicy::Immediate
    } else {
        hevc_pointer_policy
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut pointer = PointerFeedback::default();
            while let Some(command) = queue.take() {
                if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
                    break;
                }
                let interaction = if state.input_priority.enabled() {
                    match &command.command {
                        Input::Move(x, y) => {
                            let policy = if state.codec.load(Ordering::Relaxed) == VIDEO_CODEC_HEVC {
                                hevc_pointer_policy
                            } else {
                                PointerPolicy::Legacy
                            };
                            pointer.motion((*x, *y), Instant::now(), policy)
                        }
                        Input::Key(_, true) | Input::Button(_, true)
                        | Input::Wheel(..) | Input::Text(_) => true,
                        _ => false,
                    }
                } else {
                    pointer = PointerFeedback::default();
                    false
                };
                if !apply(command, interaction) {
                    rcremote::warn2!("[mac-host] input stopped: capture or input authorization failed");
                    state.done.store(true, Ordering::Release);
                    state.wake_capture();
                    writer.lock().unwrap().shutdown();
                    break;
                }
                if interaction {
                    if let Some(ticks) = state.input_priority_ticks.as_ref() {
                        // Publish the post timestamp before publishing the priority generation.
                        let posted = unsafe { super::native::mach_absolute_time() };
                        state.feedback_history.lock().unwrap().post(posted);
                        ticks.store(posted, Ordering::Relaxed);
                    }
                    if state.input_priority.mark() {
                        state.wake_capture();
                    }
                }
            }
        });
        read_controls(reader, pending, writer, state, attempt, authorized, |command| queue.offer(command));
        queue.stop();
    });
}

fn read_controls(
    mut reader: ConnReader,
    mut pending: VecDeque<Frame>,
    writer: &Mutex<ConnWriter>,
    state: &Controls,
    attempt: &ConnectAttempt,
    authorized: fn() -> bool,
    mut submit: impl FnMut(QueuedInput) -> bool,
) {
    unsafe extern "C" {
        fn rcr_macos_cursor_shape() -> u8;
    }
    let mut cursor_seq = None;
    let mut moved = false;
    let mut shape = 0;
    let mut last = Instant::now();
    let mut sampled = last;
    while !state.done.load(Ordering::Acquire) && !attempt.is_cancelled() {
        if let Some(seq) = cursor_seq.filter(|_| moved && sampled.elapsed() >= Duration::from_millis(32)) {
            sampled = Instant::now();
            let next = if authorized() { unsafe { rcr_macos_cursor_shape() } } else { 0 };
            if next != shape {
                if let Ok(mut channel) = writer.try_lock() {
                    if channel.send(&Frame::new(MsgType::WindowCursor, seq, vec![next])).is_err() {
                        break;
                    }
                    shape = next;
                }
            }
        }
        let frame = match pending.pop_front().map_or_else(|| reader.recv(), |frame| Ok(Some(frame))) {
            Ok(Some(frame)) => frame,
            Ok(None) if last.elapsed() < Duration::from_secs(35) => continue,
            Err(error) if !state.done.load(Ordering::Acquire) => {
                rcremote::dbg2!("[mac-host] control stream ended: {error}");
                break;
            }
            _ => break,
        };
        last = Instant::now();
        if state.done.load(Ordering::Acquire) || attempt.is_cancelled() {
            break;
        }
        let mut payload = Reader::new(&frame.payload);
        match MsgType::from_u16(frame.msg_type) {
            Some(MsgType::Ping) => {
                if reply_pong(writer, frame.seq).is_err() {
                    break;
                }
            }
            Some(MsgType::RequestKeyFrame) => {
                #[cfg(test)]
                {
                    *state.peer_keyframe_received.lock().unwrap() = Some(Instant::now());
                }
                state.peer_keyframe_requested.store(true, Ordering::Release);
                state.wake_capture();
            }
            Some(MsgType::SetDisplayMode) if frame.payload.len() == 5 => {
                if payload.u8().ok() == Some(0) && authorized() {
                    if let Ok(mode) = Resolution::read(&mut payload) {
                        *state.requested.lock().unwrap() = Some(mode);
                        state.wake_capture();
                    }
                }
            }
            Some(MsgType::VideoCodec) => {
                if state.select_codec(&frame.payload, frame.seq) == Some(false)
                    && writer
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
            }
            Some(MsgType::SetQuality) => {
                if payload.u32().is_ok() {
                    state.fps.store(
                        payload.u32().unwrap_or(DEFAULT_FPS).clamp(1, MAX_FPS),
                        Ordering::Relaxed,
                    );
                    if let Ok(kbps) = payload.u32() {
                        let kbps = state.quality.max_kbps.map_or(kbps, |cap| {
                            if kbps == 0 { cap } else { kbps.min(cap) }
                        });
                        state.kbps.store(kbps.min(1_000_000), Ordering::Relaxed);
                    }
                    if payload.take(2).is_ok() {
                        if let Some(profile) = payload.u8().ok().and_then(Profile::from_wire) {
                            state.profile.store(profile as u8, Ordering::Relaxed);
                        }
                    }
                    state.wake_capture();
                }
            }
            Some(MsgType::WindowCursor) => {
                cursor_seq = (frame.payload == [0; 4]).then_some(frame.seq);
                moved = false;
                shape = 0;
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
                    moved |= kind == MsgType::MouseMove;
                    if !submit(command.into()) {
                        rcremote::warn2!("[mac-host] input submission stopped");
                        break;
                    }
                }
            }
            None => {}
        }
    }
    state.done.store(true, Ordering::Release);
    state.wake_capture();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_answers_ping_before_desktop_and_preserves_other_control_order() {
        use rcremote::net::Conn;
        use rcremote::quic::{Listener, QuicTransport};
        use rcremote::transport::TransportKind;

        let timeout = Duration::from_secs(3);
        let listener = Listener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        std::thread::scope(|scope| {
            let (ready, waiting) = mpsc::channel();
            let server = scope.spawn(move || {
                let incoming = listener.accept(timeout).unwrap();
                let (transport, _) = incoming.establish(TransportKind::Direct).unwrap();
                let (reader, writer) = Conn::new(Box::new(transport)).unwrap().into_split();
                let (_, buffered, ()) = wait_for_desktop(
                    reader, &Mutex::new(writer), &ConnectAttempt::default(), waiting,
                ).expect("desktop handoff");
                assert_eq!(
                    buffered.iter().map(|f| (f.msg_type, f.seq)).collect::<Vec<_>>(),
                    [(MsgType::VideoCodec as u16, 1), (MsgType::SetQuality as u16, 2)],
                );
            });
            let transport = QuicTransport::connect(&address, timeout, &ConnectAttempt::default()).unwrap();
            let (mut reader, mut writer) = Conn::new(Box::new(transport)).unwrap().into_split();
            writer.send(&Frame::new(MsgType::VideoCodec, 1, vec![VIDEO_CODEC_H264])).unwrap();
            writer.send(&Frame::new(MsgType::SetQuality, 2, Vec::new())).unwrap();
            writer.send(&Frame::new(MsgType::Ping, 42, Vec::new())).unwrap();
            let pong = reader.recv_timeout(timeout).unwrap().expect("startup ping must return before desktop readiness");
            assert_eq!((pong.msg_type, pong.seq), (MsgType::Pong as u16, 42));
            ready.send(()).unwrap();
            server.join().unwrap();
        });
    }

    #[test]
    fn filtered_hevc_pointer_preserves_deliberate_steps_and_suppresses_jitter() {
        let mut pointer = PointerFeedback::default();
        let now = Instant::now();
        let mut move_at = |x, ms| pointer.motion((x, 620), now + Duration::from_millis(ms), PointerPolicy::Filtered);
        assert!(move_at(100, 0));
        assert!(!move_at(101, 4));
        assert!(!move_at(100, 6));
        assert!(!move_at(100, 30));
        assert!(move_at(101, 31)); // Repeated coordinates leave the idle interval intact.
        for step in 1..8 {
            assert!(!move_at(101 + step, 31 + step as u64 * 10));
        }
        assert!(move_at(109, 111)); // Eight pixels from the last prioritized position.
        assert!(move_at(113, 115)); // An explicit four-pixel step needs no accumulated movement.
    }

    #[test]
    fn legacy_pointer_keeps_its_twenty_four_pixel_threshold() {
        let mut pointer = PointerFeedback::default();
        let now = Instant::now();
        assert!(!pointer.motion((956, 620), now, PointerPolicy::Legacy));
        assert!(!pointer.motion((964, 620), now, PointerPolicy::Legacy));
        assert!(pointer.motion((988, 620), now, PointerPolicy::Legacy));
    }

    #[test]
    fn direct_input_keeps_latest_motion_without_reordering_buttons() {
        let queue = InputQueue::new();
        let take = || queue.take().map(|event| event.command);
        assert!(queue.offer(Input::Move(1, 2).into()));
        assert!(queue.offer(Input::Move(3, 4).into()));
        assert!(queue.offer(Input::Button(0, true).into()));
        assert!(queue.offer(Input::Move(5, 6).into()));
        assert!(queue.offer(Input::Move(7, 8).into()));
        assert!(queue.offer(Input::Button(0, false).into()));
        assert_eq!(take(), Some(Input::Move(3, 4)));
        assert_eq!(take(), Some(Input::Button(0, true)));
        assert_eq!(take(), Some(Input::Move(7, 8)));
        assert_eq!(take(), Some(Input::Button(0, false)));
        for _ in 0..MAX_PENDING_INPUTS {
            assert!(queue.offer(Input::Key(0x41, true).into()));
        }
        assert!(!queue.offer(Input::Key(0x41, false).into()));
        queue.stop();
        assert_eq!(take(), None);
    }

    #[test]
    fn feedback_history_acknowledges_only_the_prefix_of_a_capture() {
        let mut history = FeedbackHistory::default();
        history.configure(true);
        for posted in 100..140 {
            history.post(posted);
        }
        assert!(!history.represented_by(99));
        assert!(history.represented_by(100));
        history.presented(105);
        assert!(!history.represented_by(105));
        assert!(history.represented_by(106));
        history.presented(138);
        assert!(!history.represented_by(138));
        assert!(history.represented_by(139));
        history.presented(139);
        assert!(!history.represented_by(u64::MAX));
    }

    #[test]
    fn feedback_history_discards_posts_across_capture_epochs() {
        let mut history = FeedbackHistory::default();
        history.post(100);
        assert!(!history.represented_by(100));
        history.configure(true);
        history.post(110);
        assert!(history.represented_by(110));
        history.configure(false);
        history.post(120);
        history.configure(true);
        assert!(!history.represented_by(120));
        history.post(130);
        assert!(history.represented_by(130));
        history.configure(true);
        assert!(!history.represented_by(130));
        history.post(140);
        assert!(history.represented_by(140));
    }

    #[test]
    fn completing_a_capture_keeps_newer_input_priority() {
        let priority = InputPriority::default();
        assert!(!priority.mark());
        assert!(priority.configure(true));
        assert!(priority.mark());
        let captured = priority.pending().unwrap();
        assert!(!priority.mark(), "no second wake while the first is pending");
        priority.acknowledge(captured);
        let newer = priority.pending().unwrap();
        assert_ne!(captured, newer);
        priority.acknowledge(newer);
        assert_eq!(priority.pending(), None);
        assert!(priority.mark());
        assert!(priority.configure(false));
        assert!(!priority.mark());
        assert!(priority.configure(true));
        assert_eq!(priority.pending(), None);
    }

    #[test]
    fn decoder_caps_are_optional_and_aba_advances_revision() {
        let state = Controls {
            vt: true,
            hevc: true,
            ..Controls::default()
        };
        assert_eq!(state.select_codec(&[VIDEO_CODEC_H264], 1), Some(true));
        assert_eq!(state.select_codec(&[VIDEO_CODEC_HEVC], 2), Some(true));
        assert_eq!(state.select_codec(&[VIDEO_CODEC_H264], 3), Some(true));
        assert_eq!(state.codec.load(Ordering::Acquire), VIDEO_CODEC_H264);
        let selection = *state.selection.lock().unwrap();
        assert_eq!((selection.request, selection.revision), (3, 3));
        assert_eq!(selection.decoder_mask, None);

        assert_eq!(
            state.select_codec(&[VIDEO_DECODER_CAPABILITIES, 0xff], 0),
            None
        );
        let selection = *state.selection.lock().unwrap();
        assert_eq!((selection.request, selection.revision), (3, 3));
        assert_eq!(selection.decoder_mask, Some(VIDEO_DECODER_MASK));
        assert_eq!(state.select_codec(&[VIDEO_CODEC_AV1], 4), Some(false));
        assert_eq!(state.codec.load(Ordering::Acquire), VIDEO_CODEC_DESKTOP);
    }
}
