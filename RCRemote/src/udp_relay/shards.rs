//! Optional egress sharding. Each room stays on one FIFO; no waiting for a
//! second packet. Backpressure drops stale traffic rather than blocking ingress.
use super::linux::Batch;
use std::{
    io,
    net::{SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
struct Packet {
    target: SocketAddr,
    bytes: Vec<u8>,
    at: Instant,
}
enum Work {
    Data(Packet),
    Barrier(mpsc::Sender<()>),
}
#[derive(Default)]
struct Totals {
    sent: AtomicUsize,
    errors: AtomicUsize,
}
pub(super) struct Shards {
    workers: Vec<(SyncSender<Work>, JoinHandle<()>)>,
    totals: Arc<Totals>,
}
impl Shards {
    pub(super) fn new(
        socket: &UdpSocket,
        count: usize,
        batch: usize,
        deadline: Duration,
    ) -> io::Result<Self> {
        let mut pool = Self {
            workers: Vec::new(),
            totals: Arc::default(),
        };
        if count == 1 {
            return Ok(pool);
        }
        for i in 0..count {
            let socket = socket.try_clone()?;
            let (tx, rx) =
                mpsc::sync_channel(
                    super::forwarding::setting("SHARD_PACKETS", 256, 16, 512) as usize
                );
            let totals = pool.totals.clone();
            let handle = thread::Builder::new()
                .name(format!("relay-tx-{i}"))
                .spawn(move || {
                    let mut out = Batch::new(&socket, batch, 0);
                    while let Ok(first) = rx.recv() {
                        let mut n = 0;
                        let mut barrier = None;
                        for msg in std::iter::once(first).chain(rx.try_iter()).take(batch) {
                            match msg {
                                Work::Barrier(reply) => {
                                    barrier = Some(reply);
                                    break;
                                }
                                Work::Data(p) if p.at.elapsed() > deadline => {
                                    totals.errors.fetch_add(1, Ordering::Relaxed);
                                }
                                Work::Data(p) => {
                                    out.copy_queue(n, p.target, &p.bytes);
                                    n += 1;
                                }
                            }
                        }
                        let (sent, errors) = out.flush(&socket);
                        totals.sent.fetch_add(sent, Ordering::Relaxed);
                        totals.errors.fetch_add(errors, Ordering::Relaxed);
                        if let Some(reply) = barrier {
                            let _ = reply.send(());
                        }
                    }
                })?;
            pool.workers.push((tx, handle));
        }
        Ok(pool)
    }
    pub(super) fn enabled(&self) -> bool {
        !self.workers.is_empty()
    }
    pub(super) fn send(&self, room: u16, target: SocketAddr, data: &[u8], at: Instant) {
        let sender = &self.workers[usize::from(room) % self.workers.len()].0;
        if sender
            .try_send(Work::Data(Packet {
                target,
                bytes: data.to_vec(),
                at,
            }))
            .is_err()
        {
            self.totals.errors.fetch_add(1, Ordering::Relaxed);
        }
    }
    // Finish queued sends before a room can be removed or an address reused.
    pub(super) fn drain(&self) {
        for (tx, _) in &self.workers {
            let (done, wait) = mpsc::channel();
            if tx.send(Work::Barrier(done)).is_ok() {
                let _ = wait.recv();
            }
        }
    }
    pub(super) fn counts(&self) -> (usize, usize) {
        (
            self.totals.sent.swap(0, Ordering::Relaxed),
            self.totals.errors.swap(0, Ordering::Relaxed),
        )
    }
}
impl Drop for Shards {
    fn drop(&mut self) {
        for (tx, h) in self.workers.drain(..) {
            drop(tx);
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn drain_preserves_fifo_and_discards_expired_data() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let addr = receiver.local_addr().unwrap();
        let pool = Shards::new(&socket, 2, 8, Duration::from_secs(1)).unwrap();
        pool.send(7, addr, b"old", Instant::now() - Duration::from_secs(2));
        for i in 0..8 {
            pool.send(7, addr, &[i], Instant::now());
        }
        pool.drain();
        assert_eq!(pool.counts(), (8, 1));
        for i in 0..8 {
            let mut buf = [0; 4];
            assert_eq!(receiver.recv(&mut buf).unwrap(), 1);
            assert_eq!(buf[0], i);
        }
    }
}
