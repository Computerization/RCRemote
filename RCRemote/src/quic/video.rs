//! A QUIC stream per video update. A stalled update expires without delaying the
//! next stream or holding the reliable control stream's writer.

use super::{block, bounded, runtime, INITIAL_VIDEO_STREAMS, VIDEO_STREAMS};
use crate::assembler::MAX_FRAME_BYTES;
use crate::codec::{FrameBegin, FrameMode, TileDesc, FMT_BGRA};
use std::borrow::Cow;
use std::future::Future;
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Notify};
use tokio::task::JoinSet;

mod receive_queue;
use receive_queue::ReceiveQueue;

const FRAME_HEADER: usize = 34;
const TILE_HEADER: usize = 16;
const MAX_TILES: usize = 16_384;
const MAX_WIRE_SIZE: usize = 4 + FRAME_HEADER + MAX_TILES * TILE_HEADER + MAX_FRAME_BYTES;
const EXPIRED: u32 = 1;
const MAX_IN_FLIGHT_SLACK: usize = 64 * 1024;

pub fn wire_bytes(tiles: usize, payload: usize) -> usize {
    4 + FRAME_HEADER + tiles * TILE_HEADER + payload
}

pub struct Packet {
    pub epoch: u32,
    pub begin: FrameBegin,
    pub tiles: Vec<TileDesc>,
    pub assembled_in: Duration,
    pub assembled_at: Instant,
    bytes: Vec<u8>,
    payload_offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum PacketError {
    Header = 1,
    Mode = 2,
    VideoFormat = 3,
    PayloadLength = 4,
    TileDescriptor = 5,
    StreamLength = 6,
}

impl Packet {
    fn decode(bytes: Vec<u8>, read_started: Instant) -> Result<Self, PacketError> {
        let assembled_at = Instant::now();
        let (header, _) = bytes
            .split_at_checked(4 + FRAME_HEADER)
            .ok_or(PacketError::Header)?;
        let epoch = u32::from_le_bytes(header[..4].try_into().unwrap());
        let begin = FrameBegin::decode(&header[4..]).map_err(|_| PacketError::Header)?;
        if begin.mode > FrameMode::Avc444Delta as u8 {
            return Err(PacketError::Mode);
        }
        if (begin.is_av1() || matches!(begin.mode, 8..=11))
            && (begin.width == 0
                || begin.height == 0
                || begin.fmt != FMT_BGRA
                || begin.stride != u32::from(begin.width) * 4
                || begin.comp != 0
                || begin.chunks != 0
                || begin.tile != 0
                || begin.tile_count != 0)
        {
            return Err(PacketError::VideoFormat);
        }
        let count = usize::from(begin.tile_count);
        let payload_offset = header.len() + count * TILE_HEADER;
        if count > MAX_TILES
            || bytes.len() <= payload_offset
            || bytes.len() - payload_offset > MAX_FRAME_BYTES
        {
            return Err(PacketError::PayloadLength);
        }
        let mut tiles = Vec::with_capacity(count);
        for descriptor in bytes[header.len()..payload_offset].chunks_exact(TILE_HEADER) {
            tiles.push(TileDesc::decode(descriptor).map_err(|_| PacketError::TileDescriptor)?);
        }
        Ok(Self {
            epoch,
            begin,
            tiles,
            assembled_in: assembled_at.saturating_duration_since(read_started),
            assembled_at,
            bytes,
            payload_offset,
        })
    }

    pub fn payload(&self) -> &[u8] {
        &self.bytes[self.payload_offset..]
    }
}

pub struct Sender {
    connection: quinn::Connection,
    acks: Arc<AckState>,
    defer_hevc_predictions: bool,
}

#[derive(Default)]
struct AckState {
    outcomes: Mutex<SendAcks>,
    changed: Condvar,
}

impl AckState {
    fn observe_epoch(&self, epoch: u32) {
        if self.outcomes.lock().unwrap().observe_epoch(epoch) {
            self.changed.notify_all();
        }
    }
}

#[derive(Default)]
struct SendAcks {
    epoch: Option<u32>,
    confirmed_keyframe: Option<u32>,
    failed: Option<u32>,
}

impl SendAcks {
    fn observe_epoch(&mut self, epoch: u32) -> bool {
        if self.epoch.is_none_or(|current| newer(epoch, current)) {
            *self = Self {
                epoch: Some(epoch),
                ..Self::default()
            };
            true
        } else {
            false
        }
    }

    fn confirm_keyframe(&mut self, epoch: u32, id: u32) {
        if self.epoch == Some(epoch) && self.confirmed_keyframe.is_none_or(|key| newer(id, key)) {
            self.confirmed_keyframe = Some(id);
            if self.failed.is_some_and(|failed| !newer(failed, id)) {
                self.failed = None;
            }
        }
    }

    fn fail(&mut self, epoch: u32, id: u32) {
        if self.epoch == Some(epoch)
            && self.confirmed_keyframe.is_none_or(|key| newer(id, key))
            && self.failed.is_none_or(|failed| newer(id, failed))
        {
            self.failed = Some(id);
        }
    }

    fn take_status(&mut self, epoch: u32) -> (Option<u32>, Option<u32>) {
        if self.epoch == Some(epoch) {
            (self.confirmed_keyframe, self.failed.take())
        } else {
            (None, None)
        }
    }

    fn keyframe_confirmation(&self, epoch: u32, id: u32) -> Option<bool> {
        if self.epoch != Some(epoch) || self.failed == Some(id) {
            Some(false)
        } else if self.confirmed_keyframe == Some(id) {
            Some(true)
        } else {
            None
        }
    }
}

#[cfg(test)]
#[test]
fn keyframe_confirmation_supersedes_only_failures_at_or_before_it() {
    for confirm_first in [false, true] {
        let mut acks = SendAcks::default();
        let epoch = 7;
        acks.observe_epoch(epoch);
        if confirm_first {
            acks.confirm_keyframe(epoch, u32::MAX);
            acks.fail(epoch, u32::MAX - 1);
        } else {
            acks.fail(epoch, u32::MAX - 1);
            acks.confirm_keyframe(epoch, u32::MAX);
        }
        assert_eq!(acks.take_status(epoch), (Some(u32::MAX), None));
        acks.fail(epoch, 0);
        assert_eq!(acks.take_status(epoch - 1), (None, None));
        assert_eq!(acks.take_status(epoch), (Some(u32::MAX), Some(0)));
        assert_eq!(acks.take_status(epoch), (Some(u32::MAX), None));
    }
}

fn newer(id: u32, previous: u32) -> bool {
    matches!(id.wrapping_sub(previous), 1..=0x7fff_ffff)
}

struct FrameAck {
    epoch: u32,
    id: u32,
    keyframe: bool,
}

impl FrameAck {
    async fn wait(
        self,
        stream: quinn::SendStream,
        start: Instant,
        budget: Duration,
        acks: &AckState,
        report_failure: bool,
    ) -> bool {
        let delivered = complete(stream, start, budget).await;
        if delivered && self.keyframe {
            acks.outcomes.lock().unwrap().confirm_keyframe(self.epoch, self.id);
            acks.changed.notify_all();
        } else if !delivered && report_failure {
            acks.outcomes.lock().unwrap().fail(self.epoch, self.id);
            acks.changed.notify_all();
        }
        delivered
    }
}

pub struct SendReport {
    pub delivered: bool,
    pub queued_in: Duration,
    pub confirmed_in: Option<Duration>,
}

pub enum OfferReport {
    Sent(SendReport),
    StreamBusy(Vec<u8>),
}

impl Sender {
    pub(crate) fn new(connection: &quinn::Connection) -> Self {
        Self {
            connection: connection.clone(),
            acks: Arc::default(),
            defer_hevc_predictions: false,
        }
    }

    /// Let recovery video and control streams keep their default priority while
    /// the connection has buffered HEVC prediction data.
    pub fn with_deferred_hevc_predictions(mut self) -> Self {
        self.defer_hevc_predictions = true;
        self
    }

    pub fn needs_keyframe(&self) -> bool {
        self.acks.outcomes.lock().unwrap().failed.take().is_some()
    }

    /// Snapshot the latest confirmed keyframe and consume the latest failed
    /// frame together so an old failure cannot outlive a recovery in this read.
    pub fn take_frame_status(&self, epoch: u32) -> (Option<u32>, Option<u32>) {
        self.acks.outcomes.lock().unwrap().take_status(epoch)
    }

    /// Wait for an asynchronously queued keyframe before sending a frame that depends on it.
    pub fn wait_for_keyframe(&self, epoch: u32, id: u32, timeout: Duration) -> bool {
        let outcomes = self.acks.outcomes.lock().unwrap();
        let (outcomes, _) = self.acks.changed.wait_timeout_while(outcomes, timeout, |state| {
            state.keyframe_confirmation(epoch, id).is_none()
        }).unwrap();
        outcomes.keyframe_confirmation(epoch, id) == Some(true)
    }

    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }

    pub fn transport_stats(&self) -> quinn::ConnectionStats {
        self.connection.stats()
    }

    pub fn send(
        &self,
        epoch: u32,
        begin: &FrameBegin,
        tiles: &[TileDesc],
        payload: &[u8],
        budget: Duration,
        confirm: bool,
    ) -> io::Result<SendReport> {
        self.send_frame(epoch, begin, tiles, Cow::Borrowed(payload), budget, confirm)
    }

    pub fn send_owned(
        &self,
        epoch: u32,
        begin: &FrameBegin,
        tiles: &[TileDesc],
        payload: Vec<u8>,
        budget: Duration,
        confirm: bool,
    ) -> io::Result<SendReport> {
        self.send_frame(epoch, begin, tiles, Cow::Owned(payload), budget, confirm)
    }

    /// Offer a frame without parking the capture loop while all streams are busy.
    /// With no stream credit, the payload remains the caller's pending frame.
    pub fn offer_owned(
        &self,
        epoch: u32,
        begin: &FrameBegin,
        tiles: &[TileDesc],
        payload: Vec<u8>,
        budget: Duration,
        confirm: bool,
    ) -> io::Result<OfferReport> {
        let start = Instant::now();
        self.acks.observe_epoch(epoch);
        let mut open = std::pin::pin!(self.connection.open_uni());
        let stream = match open.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => result.map_err(io::Error::other)?,
            Poll::Pending => return Ok(OfferReport::StreamBusy(payload)),
        };
        self.write_frame(
            stream,
            epoch,
            begin,
            tiles,
            Cow::Owned(payload),
            start,
            budget,
            confirm,
        )
        .map(OfferReport::Sent)
    }

    fn send_frame(
        &self,
        epoch: u32,
        begin: &FrameBegin,
        tiles: &[TileDesc],
        payload: Cow<'_, [u8]>,
        budget: Duration,
        confirm: bool,
    ) -> io::Result<SendReport> {
        let start = Instant::now();
        self.acks.observe_epoch(epoch);
        let stream = match block(within_budget(start, budget, self.connection.open_uni())) {
            Ok(stream) => stream,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => return Ok(expired(start)),
            Err(error) => return Err(error),
        };
        self.write_frame(stream, epoch, begin, tiles, payload, start, budget, confirm)
    }

    #[allow(clippy::too_many_arguments)]
    fn write_frame(
        &self,
        mut stream: quinn::SendStream,
        epoch: u32,
        begin: &FrameBegin,
        tiles: &[TileDesc],
        payload: Cow<'_, [u8]>,
        start: Instant,
        budget: Duration,
        confirm: bool,
    ) -> io::Result<SendReport> {
        if self.defer_hevc_predictions && begin.mode == FrameMode::HevcDelta as u8 {
            stream.set_priority(-1).map_err(io::Error::other)?;
        }
        let queued = block(within_budget(start, budget, async {
            let mut header = Vec::with_capacity(4 + FRAME_HEADER + TILE_HEADER * tiles.len());
            header.extend_from_slice(&epoch.to_le_bytes());
            header.extend_from_slice(&begin.encode());
            for tile in tiles {
                header.extend_from_slice(&tile.encode());
            }
            stream.write_chunk(header.into()).await?;
            match payload {
                // A compressed keyframe can have far more unused capacity
                // than data. Avoid retaining that memory until the ACK.
                Cow::Owned(bytes) if bytes.capacity() - bytes.len() <= MAX_IN_FLIGHT_SLACK => {
                    stream.write_chunk(bytes.into()).await?;
                }
                bytes => stream.write_all(&bytes).await?,
            }
            Ok::<_, quinn::WriteError>(())
        }));
        if queued.is_err() || start.elapsed() >= budget {
            let _ = stream.reset(EXPIRED.into());
            return if self.connection.close_reason().is_none() {
                Ok(expired(start))
            } else {
                queued.map(|_| expired(start))
            };
        }
        stream.finish().map_err(io::Error::other)?;
        let queued_in = start.elapsed();
        let ack = FrameAck {
            epoch,
            id: begin.frame_id,
            keyframe: begin.is_keyframe(),
        };
        if confirm {
            // New deltas depend on this image. Control uses its own stream.
            let waiting = Instant::now();
            let delivered = block(ack.wait(stream, start, budget, &self.acks, false));
            return Ok(SendReport {
                delivered,
                queued_in,
                confirmed_in: Some(waiting.elapsed()),
            });
        }
        let acks = self.acks.clone();
        runtime().spawn(async move {
            ack.wait(stream, start, budget, &acks, true).await;
        });
        Ok(SendReport {
            delivered: true,
            queued_in,
            confirmed_in: None,
        })
    }
}

fn expired(start: Instant) -> SendReport {
    SendReport {
        delivered: false,
        queued_in: start.elapsed(),
        confirmed_in: None,
    }
}

async fn within_budget<T, E: std::fmt::Display>(
    start: Instant,
    budget: Duration,
    future: impl Future<Output = Result<T, E>>,
) -> io::Result<T> {
    // Include the wait to be polled, especially for a spawned confirmation.
    // Tokio's timeout alone can run a ready operation even with zero time left.
    let left = budget.saturating_sub(start.elapsed());
    if left.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    bounded(future, left).await
}

async fn complete(mut stream: quinn::SendStream, start: Instant, budget: Duration) -> bool {
    if matches!(
        within_budget(start, budget, stream.stopped()).await,
        Ok(None)
    ) && start.elapsed() < budget
    {
        return true;
    }
    let _ = stream.reset(EXPIRED.into());
    false
}

pub(super) struct ReceiveState {
    connection_id: usize,
    queue: Mutex<ReceiveQueue>,
    rejected: Mutex<RejectedPackets>,
    ready: Notify,
}

const REJECTED_PACKET_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
struct RejectedPackets {
    pending: Option<PacketError>,
    wake: bool,
    last_taken: Option<Instant>,
}

impl RejectedPackets {
    fn signal(&mut self, now: Instant, error: PacketError) -> bool {
        if self.pending.is_some()
            || self.last_taken.is_some_and(|last| {
                now.saturating_duration_since(last) < REJECTED_PACKET_INTERVAL
            })
        {
            return false;
        }
        self.pending = Some(error);
        self.wake = true;
        true
    }

    fn take(&mut self, now: Instant) -> Option<PacketError> {
        let error = self.pending.take()?;
        self.wake = false;
        self.last_taken = Some(now);
        Some(error)
    }
}

impl ReceiveState {
    fn reject_packet(&self, error: PacketError) {
        // An invalid packet cannot establish the epoch or frame ID.
        // Ask for a clean frame while preserving the queue's ordering.
        if self.rejected.lock().unwrap().signal(Instant::now(), error) {
            self.ready.notify_one();
        }
    }

    fn receive_bytes(&self, bytes: Vec<u8>, started: Instant) {
        let packet = match Packet::decode(bytes, started) {
            Ok(packet) => packet,
            Err(error) => {
                self.reject_packet(error);
                return;
            }
        };
        // Publish on completion so polling the join set cannot age a filled
        // reorder gap or shuffle completed streams.
        let became_ready = {
            let mut queue = self.queue.lock().unwrap();
            let was_idle = !queue.can_wake_reader();
            queue.push(packet, Instant::now());
            was_idle && queue.can_wake_reader()
        };
        if became_ready {
            self.ready.notify_one();
        }
    }

    fn take_recovery(&self, video_session: u32) -> bool {
        let mut queue = self.queue.lock().unwrap();
        let recovery = queue.take_recovery();
        if recovery.is_none() && queue.can_wake_reader() {
            return false;
        }
        let rejected = self.rejected.lock().unwrap().take(Instant::now());
        drop(queue);
        if let Some(error) = rejected {
            crate::warn2!("[quic-video] recovery reason=RejectedPacket status=5 code={} video_session=0x{video_session:08x}", error as u8);
        }
        if let Some(recovery) = recovery {
            crate::warn2!(
                "[quic-video] recovery reason={:?} status={} video_session=0x{video_session:08x} codec={} epoch={} expected={} frame_id={} ready={} reordered={}",
                recovery.reason,
                recovery.reason as u8,
                recovery.codec,
                recovery.epoch,
                recovery.expected.map_or("-".into(), |id| id.to_string()),
                recovery.frame_id,
                recovery.ready,
                recovery.reordered,
            );
            true
        } else {
            rejected.is_some()
        }
    }

    pub(super) async fn packet_or_recovery_ready(&self) {
        loop {
            {
                let mut queue = self.queue.lock().unwrap();
                queue.expire(Instant::now());
                // The controller can defer recovery while the screen is
                // blocked. Wake once for a rejection to avoid spinning then.
                if queue.can_wake_reader()
                    || std::mem::take(&mut self.rejected.lock().unwrap().wake)
                {
                    return;
                }
            }
            // There is one control reader. notify_one retains a permit if
            // the producer published a packet before we started waiting.
            self.ready.notified().await;
        }
    }
}

tokio::task_local! {
    static CONTROL_WAKE: (Arc<ReceiveState>, Option<Instant>);
}

pub(super) fn control_wake(connection: &quinn::Connection) -> Option<(Arc<ReceiveState>, Option<Instant>)> {
    CONTROL_WAKE
        .try_with(|(state, deadline)| (state.connection_id == connection.stable_id()).then(|| (state.clone(), *deadline)))
        .ok()
        .flatten()
}

pub struct Receiver {
    state: Arc<ReceiveState>,
    connection: quinn::Connection,
    credits: u32,
    _closed: oneshot::Sender<()>,
}

impl Receiver {
    pub(crate) fn new(connection: &quinn::Connection) -> Self {
        let transport = connection.clone();
        let (closed, mut dropped) = oneshot::channel();
        let state = Arc::new(ReceiveState {
            connection_id: connection.stable_id(),
            queue: Mutex::new(ReceiveQueue::default()),
            rejected: Mutex::new(RejectedPackets::default()),
            ready: Notify::new(),
        });
        let incoming = state.clone();
        runtime().spawn(async move {
            let mut reading = JoinSet::new();
            loop {
                let deadline = incoming.queue.lock().unwrap().deadline();
                tokio::select! {
                    _ = &mut dropped => break,
                    _ = async {
                        if let Some(at) = deadline {
                            tokio::time::sleep_until(at.into()).await;
                        }
                    }, if deadline.is_some() => {
                        let mut queue = incoming.queue.lock().unwrap();
                        queue.expire(Instant::now());
                        if queue.can_wake_reader() {
                            incoming.ready.notify_one();
                        }
                    }
                    result = transport.accept_uni(), if reading.len() < VIDEO_STREAMS as usize => {
                        let Ok(mut stream) = result else { break };
                        let incoming = incoming.clone();
                        reading.spawn(async move {
                            let started = Instant::now();
                            match tokio::time::timeout(
                                Duration::from_secs(15), stream.read_to_end(MAX_WIRE_SIZE),
                            ).await {
                                Ok(Ok(bytes)) => incoming.receive_bytes(bytes, started),
                                Ok(Err(quinn::ReadToEndError::TooLong)) => incoming.reject_packet(PacketError::StreamLength),
                                // Sender resets and timeouts can be normal expiry.
                                _ => {}
                            }
                        });
                    }
                    _ = reading.join_next(), if !reading.is_empty() => {}
                }
            }
        });
        Self {
            state,
            connection: connection.clone(),
            credits: INITIAL_VIDEO_STREAMS,
            _closed: closed,
        }
    }

    pub fn tune_stream_credit(&mut self, fps: u32) {
        // Credit can take a round trip after the last video byte arrives.
        // Keep some room for reordering and constrain memory on long paths.
        let in_flight = (self.connection.rtt().as_micros() * 2 * u128::from(fps)).div_ceil(1_000_000);
        let credits = (in_flight + 2).clamp(INITIAL_VIDEO_STREAMS.into(), VIDEO_STREAMS.into()) as u32;
        if self.credits != credits {
            self.connection.set_max_concurrent_uni_streams(credits.into());
            self.credits = credits;
        }
    }

    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }

    /// Also wake a synchronous control read for this QUIC connection when
    /// a video packet can be dequeued or a gap requires a new keyframe.
    pub fn with_control_wake<T>(&self, read: impl FnOnce() -> T) -> T {
        self.with_control_deadline(None, read)
    }

    /// Wake a control read for a pending decoder output even on a static desktop.
    pub fn with_control_deadline<T>(&self, deadline: Option<Instant>, read: impl FnOnce() -> T) -> T {
        CONTROL_WAKE.sync_scope((self.state.clone(), deadline), read)
    }

    pub fn try_recv(&mut self) -> Option<Packet> {
        self.state.queue.lock().unwrap().pop(Instant::now())
    }

    /// Whether a receive gap broke the delta chain. The flag stays set until
    /// a newer independent frame is available or the screen epoch advances.
    pub fn needs_keyframe(&self) -> bool {
        self.state.queue.lock().unwrap().needs_keyframe()
    }

    /// Take a recovery request for a gap or rejected packet after draining ready packets.
    pub fn take_recovery(&self) -> bool {
        self.take_session_recovery(0)
    }

    pub fn take_session_recovery(&self, video_session: u32) -> bool {
        self.state.take_recovery(video_session)
    }
}

#[cfg(test)]
#[path = "video/latency_tests.rs"]
mod latency_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::Transport;
    use std::sync::mpsc;

    #[test]
    fn tiled_packet_reserves_descriptor_capacity_and_preserves_wire_order() {
        let begin = FrameBegin {
            frame_id: 2,
            width: 576,
            height: 64,
            stride: 2304,
            fmt: FMT_BGRA,
            chunks: 0,
            comp: 0,
            crc: 0,
            monitor: 0,
            ts_ms: 0,
            mode: FrameMode::Tiles as u8,
            tile: 64,
            tile_count: 9,
        };
        let mut bytes = 7u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&begin.encode());
        for index in 0..begin.tile_count {
            let descriptor = TileDesc {
                x: index * 64,
                y: 0,
                w: 64,
                h: 64,
                off: u32::from(index),
                len: 1,
            };
            bytes.extend_from_slice(&descriptor.encode());
        }
        assert!(Packet::decode(bytes.clone(), Instant::now()).is_err());
        let payload = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        bytes.extend_from_slice(&payload);

        let packet = Packet::decode(bytes, Instant::now()).unwrap();
        assert_eq!(packet.epoch, 7);
        assert_eq!(packet.tiles.len(), usize::from(begin.tile_count));
        assert_eq!(packet.tiles.capacity(), packet.tiles.len());
        for (index, tile) in packet.tiles.iter().enumerate() {
            assert_eq!(tile.x, index as u16 * 64);
            assert_eq!(tile.off, index as u32);
        }
        assert_eq!(packet.payload(), payload);
    }

    #[test]
    fn av1_packets_require_a_video_header_and_nonempty_payload() {
        fn decode(begin: &FrameBegin, payload: &[u8]) -> Result<Packet, PacketError> {
            let mut bytes = 1u32.to_le_bytes().to_vec();
            bytes.extend_from_slice(&begin.encode());
            bytes.extend_from_slice(payload);
            Packet::decode(bytes, Instant::now())
        }

        let begin = FrameBegin {
            frame_id: 1,
            width: 320,
            height: 240,
            stride: 1280,
            fmt: FMT_BGRA,
            chunks: 0,
            comp: 0,
            crc: 0,
            monitor: 0,
            ts_ms: 0,
            mode: FrameMode::Av1Key as u8,
            tile: 0,
            tile_count: 0,
        };
        let key = decode(&begin, &[1]).unwrap();
        assert!(key.begin.is_keyframe());
        assert_eq!(key.begin.video_codec(), Some(crate::proto::VIDEO_CODEC_AV1));
        let delta = FrameBegin { mode: FrameMode::Av1Delta as u8, ..begin.clone() };
        assert!(!decode(&delta, &[1]).unwrap().begin.is_keyframe());
        for invalid in [
            FrameBegin { stride: 320, ..begin.clone() },
            FrameBegin { fmt: crate::codec::FMT_RGB565, ..begin.clone() },
            FrameBegin { comp: 1, ..begin.clone() },
            FrameBegin { chunks: 1, ..begin.clone() },
            FrameBegin { tile_count: 1, ..begin.clone() },
            FrameBegin { mode: 255, ..begin.clone() },
        ] {
            assert!(decode(&invalid, &[1]).is_err());
        }
        assert!(decode(&begin, &[]).is_err());
    }

    #[test]
    fn rejected_video_packet_wakes_control_for_one_recovery() {
        let state = ReceiveState {
            connection_id: 0,
            queue: Mutex::new(ReceiveQueue::default()),
            rejected: Mutex::new(RejectedPackets::default()),
            ready: Notify::new(),
        };
        block(async {
            let waiting = state.packet_or_recovery_ready();
            tokio::pin!(waiting);
            assert!(std::future::poll_fn(|cx| {
                Poll::Ready(waiting.as_mut().poll(cx).is_pending())
            }).await);
            state.receive_bytes(vec![0; 3], Instant::now());
            tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap();
            let waiting_again = state.packet_or_recovery_ready();
            tokio::pin!(waiting_again);
            assert!(std::future::poll_fn(|cx| {
                Poll::Ready(waiting_again.as_mut().poll(cx).is_pending())
            }).await);
        });
        assert!(state.take_recovery(0));
        assert!(!state.take_recovery(0));
    }

    #[test]
    fn rejected_video_packets_coalesce_and_are_rate_limited() {
        let start = Instant::now();
        let mut rejected = RejectedPackets::default();
        assert!(rejected.signal(start, PacketError::Header));
        assert!(!rejected.signal(start + REJECTED_PACKET_INTERVAL, PacketError::Mode));
        let taken = start + REJECTED_PACKET_INTERVAL;
        assert_eq!(rejected.take(taken), Some(PacketError::Header));
        assert!(!rejected.signal(taken + REJECTED_PACKET_INTERVAL / 2, PacketError::Mode));
        assert!(rejected.signal(taken + REJECTED_PACKET_INTERVAL, PacketError::Mode));
    }

    #[test]
    fn an_incomplete_update_does_not_block_control_or_a_new_frame() {
        let (mut transport, mut endpoint) = super::latency_tests::loopback();
        let timeout = Duration::from_secs(3);
        let (done, received) = mpsc::channel();
        let host = std::thread::spawn(move || {
            let connection = transport.quic_connection().unwrap();
            let mut stalled = block(async {
                let mut stream = connection.open_uni().await.unwrap();
                stream.write_all(&[0; 64]).await.unwrap();
                stream
            });
            let video = Sender::new(connection);
            let mut begin = FrameBegin {
                frame_id: 2,
                width: 1,
                height: 1,
                stride: 4,
                fmt: 0,
                chunks: 0,
                comp: 0,
                crc: 0,
                monitor: 0,
                ts_ms: 0,
                mode: 0,
                tile: 64,
                tile_count: 0,
            };
            transport.write_all(b"ping").unwrap();
            for spare in [0, MAX_IN_FLIGHT_SLACK + 1] {
                let mut payload = Vec::with_capacity(4 + spare);
                payload.extend_from_slice(&[1, 2, 3, 4]);
                assert!(
                    video
                        .send_owned(1, &begin, &[], payload, timeout, true)
                        .unwrap()
                        .delivered
                );
                received.recv_timeout(timeout).unwrap();
                begin.frame_id += 1;
            }
            stalled.reset(EXPIRED.into()).unwrap();
        });
        endpoint.set_read_timeout(Some(timeout)).unwrap();
        let mut reader = Receiver::new(endpoint.quic_connection().unwrap());
        let mut ping = [0; 4];
        let mut count = 0;
        while count < ping.len() {
            let n = endpoint.read(&mut ping[count..]).unwrap();
            assert!(n > 0);
            count += n;
        }
        assert_eq!(&ping, b"ping");
        for id in [2, 3] {
            let packet = super::latency_tests::recv_packet(&mut reader);
            assert_eq!(packet.begin.frame_id, id);
            assert_eq!(packet.payload(), [1, 2, 3, 4]);
            done.send(()).unwrap();
        }
        host.join().unwrap();
    }
}
