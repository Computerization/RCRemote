//! A QUIC stream per video update. A stalled update expires without delaying the
//! next stream or holding the reliable control stream's writer.

use super::{block, bounded, runtime, VIDEO_STREAMS};
use crate::assembler::MAX_FRAME_BYTES;
use crate::codec::{FrameBegin, TileDesc};
use std::borrow::Cow;
use std::future::Future;
use std::io;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use std::task::{Context, Poll, Waker};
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

impl Packet {
    fn decode(bytes: Vec<u8>, read_started: Instant) -> Result<Self, String> {
        let assembled_at = Instant::now();
        let (header, _) = bytes
            .split_at_checked(4 + FRAME_HEADER)
            .ok_or("画面头不完整")?;
        let epoch = u32::from_le_bytes(header[..4].try_into().unwrap());
        let begin = FrameBegin::decode(&header[4..])?;
        let count = usize::from(begin.tile_count);
        let payload_offset = header.len() + count * TILE_HEADER;
        if count > MAX_TILES
            || bytes.len() <= payload_offset
            || bytes.len() - payload_offset > MAX_FRAME_BYTES
        {
            return Err("画面负载超限".into());
        }
        let tiles = bytes[header.len()..payload_offset]
            .chunks_exact(TILE_HEADER)
            .map(TileDesc::decode)
            .collect::<Result<Vec<_>, _>>()?;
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
    refresh: Arc<AtomicBool>,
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
            refresh: Arc::default(),
        }
    }

    pub fn needs_keyframe(&self) -> bool {
        self.refresh.swap(false, Ordering::AcqRel)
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
        let mut open = std::pin::pin!(self.connection.open_uni());
        let stream = match open.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => result.map_err(io::Error::other)?,
            Poll::Pending => return Ok(OfferReport::StreamBusy(payload)),
        };
        self.write_frame(stream, epoch, begin, tiles, Cow::Owned(payload), start, budget, confirm)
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
        if confirm {
            // New deltas depend on this image. Control uses its own stream.
            let waiting = Instant::now();
            let delivered = block(complete(stream, start, budget));
            return Ok(SendReport {
                delivered,
                queued_in,
                confirmed_in: Some(waiting.elapsed()),
            });
        }
        let refresh = self.refresh.clone();
        runtime().spawn(async move {
            if !complete(stream, start, budget).await {
                refresh.store(true, Ordering::Release);
            }
        });
        Ok(SendReport {
            delivered: true,
            queued_in,
            confirmed_in: None,
        })
    }
}

fn expired(start: Instant) -> SendReport {
    SendReport { delivered: false, queued_in: start.elapsed(), confirmed_in: None }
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
    if matches!(within_budget(start, budget, stream.stopped()).await, Ok(None))
        && start.elapsed() < budget
    {
        return true;
    }
    let _ = stream.reset(EXPIRED.into());
    false
}

pub(super) struct ReceiveState {
    connection_id: usize,
    queue: Mutex<ReceiveQueue>,
    ready: Notify,
}

impl ReceiveState {
    pub(super) async fn packet_or_recovery_ready(&self) {
        loop {
            {
                let mut queue = self.queue.lock().unwrap();
                queue.expire(Instant::now());
                if queue.can_wake_reader() {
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
    static CONTROL_WAKE: Arc<ReceiveState>;
}

pub(super) fn control_wake(connection: &quinn::Connection) -> Option<Arc<ReceiveState>> {
    CONTROL_WAKE
        .try_with(|state| (state.connection_id == connection.stable_id()).then(|| state.clone()))
        .ok()
        .flatten()
}

pub struct Receiver {
    state: Arc<ReceiveState>,
    _closed: oneshot::Sender<()>,
}

impl Receiver {
    pub(crate) fn new(connection: &quinn::Connection) -> Self {
        let connection = connection.clone();
        let (closed, mut dropped) = oneshot::channel();
        let state = Arc::new(ReceiveState {
            connection_id: connection.stable_id(),
            queue: Mutex::new(ReceiveQueue::default()),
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
                    result = connection.accept_uni(), if reading.len() < VIDEO_STREAMS as usize => {
                        let Ok(mut stream) = result else { break };
                        reading.spawn(async move {
                            let started = Instant::now();
                            let bytes = tokio::time::timeout(
                                Duration::from_secs(15), stream.read_to_end(MAX_WIRE_SIZE),
                            ).await.ok()?.ok()?;
                            Packet::decode(bytes, started).ok()
                        });
                    }
                    result = reading.join_next(), if !reading.is_empty() => {
                        if let Some(Ok(Some(packet))) = result {
                            let became_ready = {
                                let mut queue = incoming.queue.lock().unwrap();
                                let was_idle = !queue.can_wake_reader();
                                queue.push(packet, Instant::now());
                                was_idle && queue.can_wake_reader()
                            };
                            if became_ready {
                                incoming.ready.notify_one();
                            }
                        }
                    }
                }
            }
        });
        Self {
            state,
            _closed: closed,
        }
    }

    /// Also wake a synchronous control read for this QUIC connection when
    /// a video packet can be dequeued or a gap requires a new keyframe.
    pub fn with_control_wake<T>(&self, read: impl FnOnce() -> T) -> T {
        CONTROL_WAKE.sync_scope(self.state.clone(), read)
    }

    pub fn try_recv(&mut self) -> Option<Packet> {
        self.state.queue.lock().unwrap().pop(Instant::now())
    }

    /// Whether a receive gap broke the delta chain. The flag stays set until
    /// a newer independent frame is available or the screen epoch advances.
    pub fn needs_keyframe(&self) -> bool {
        self.state.queue.lock().unwrap().needs_keyframe()
    }

    /// Take one recovery request for this gap. Call after draining ready packets.
    pub fn take_recovery(&self) -> bool {
        self.state.queue.lock().unwrap().take_recovery()
    }
}

#[cfg(test)]
#[path = "video/latency_tests.rs"]
mod latency_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quic::{Listener, QuicTransport};
    use crate::transport::{ConnectAttempt, Transport, TransportKind};
    use std::sync::mpsc;

    #[test]
    fn an_incomplete_update_does_not_block_control_or_a_new_frame() {
        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let timeout = Duration::from_secs(3);
        let (done, received) = mpsc::channel();
        let host = std::thread::spawn(move || {
            let (mut transport, _) = listener
                .accept(timeout)
                .unwrap()
                .establish(TransportKind::Direct)
                .unwrap();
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
                assert!(video
                    .send_owned(1, &begin, &[], payload, timeout, true)
                    .unwrap()
                    .delivered);
                received.recv_timeout(timeout).unwrap();
                begin.frame_id += 1;
            }
            stalled.reset(EXPIRED.into()).unwrap();
        });
        let mut endpoint =
            QuicTransport::connect(&address, timeout, &ConnectAttempt::default()).unwrap();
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
