#[cfg(target_os = "linux")]
use super::{linux::Batch, shards::Shards};
use super::{ForwardMetrics, Node, MAGIC};
#[cfg(not(target_os = "linux"))]
use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use std::time::Duration;
use std::{io, net::UdpSocket, time::Instant};

pub(super) struct Tuning {
    pub(super) burst_ms: u32,
    max_burst: u32,
    target_us: u32,
    #[cfg(target_os = "linux")]
    batch: usize,
    #[cfg(target_os = "linux")]
    buffer: usize,
    #[cfg(target_os = "linux")]
    workers: usize,
}
pub(super) fn setting(name: &str, default: u32, min: u32, max: u32) -> u32 {
    std::env::var(format!("RCR_RELAY_{name}"))
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
        .clamp(min, max)
}
impl Tuning {
    pub(super) fn load() -> Self {
        let max_burst = setting("BURST_MS", 400, 10, 400);
        let target_us = setting("QUEUE_MS", 6, 1, 50) * 1000;
        #[cfg(target_os = "linux")]
        let buffer = {
            let mbps = setting("MBPS", 200, 1, 100_000);
            // Linux doubles SO_RCVBUF for skb accounting. The kernel retains its own cap.
            let bytes = (u64::from(mbps) * u64::from(target_us) / 8).clamp(212992, 2097152);
            setting("RCVBUF", bytes as u32, 65536, 4194304) as usize
        };
        Self {
            max_burst,
            burst_ms: max_burst,
            target_us,
            #[cfg(target_os = "linux")]
            buffer,
            #[cfg(target_os = "linux")]
            batch: setting("BATCH", 16, 1, 64) as usize,
            #[cfg(target_os = "linux")]
            workers: setting("WORKERS", 1, 1, 8) as usize,
        }
    }
    pub(super) fn adapt(&mut self, m: ForwardMetrics) {
        if m.queue_us > self.target_us || m.drops_ppm >= 1000 {
            self.burst_ms = (self.burst_ms * 3 / 4).max(10);
        } else if m.queue_us < self.target_us / 2 && m.drops_ppm == 0 {
            self.burst_ms = (self.burst_ms + 10).min(self.max_burst);
        }
    }
}
#[cfg(target_os = "linux")]
pub(super) struct Io {
    batch: Batch,
    shards: Shards,
}
#[cfg(target_os = "linux")]
impl Io {
    pub(super) fn new(socket: &UdpSocket, t: &Tuning) -> Self {
        let shards = Shards::new(
            socket,
            t.workers,
            t.batch,
            Duration::from_micros(t.target_us.into()),
        )
        .unwrap_or_else(|_| Shards::new(socket, 1, t.batch, Duration::ZERO).unwrap());
        Self {
            batch: Batch::new(socket, t.batch, t.buffer),
            shards,
        }
    }
    pub(super) fn receive(&mut self, socket: &UdpSocket) -> io::Result<usize> {
        self.batch.recv(socket)
    }
    fn flush(&mut self, socket: &UdpSocket, sent: &mut usize, errors: &mut usize) {
        let (n, e) = if self.shards.enabled() {
            self.shards.drain();
            self.shards.counts()
        } else {
            self.batch.flush(socket)
        };
        *sent += n;
        *errors += e;
    }
    pub(super) fn process(&mut self, socket: &UdpSocket, node: &mut Node, count: usize) {
        let now = Instant::now();
        let (mut sent, mut errors, mut limited, mut queue) = (0, 0, 0, 0);
        for i in 0..count {
            queue = queue.max(self.batch.queue_us(i));
            let (source, data) = self.batch.packet(i);
            if data.starts_with(MAGIC) {
                // Only state transitions require a barrier, not probes or invalid packets.
                if data.len() == super::REQUEST
                    && matches!(
                        data[MAGIC.len()],
                        super::JOIN | super::REGISTER | super::LEAVE
                    )
                {
                    self.flush(socket, &mut sent, &mut errors);
                }
                let (_, data) = self.batch.packet(i);
                if let Some(reply) = node.control(source, data) {
                    self.batch.copy_queue(i, source, &reply);
                }
            } else if let Some((target, room)) = node.route(source, data.len(), now, &mut limited) {
                if self.shards.enabled() {
                    self.shards.send(room, target, data, now);
                } else {
                    self.batch.queue(i, target);
                }
            }
        }
        let (n, e) = self.batch.flush(socket);
        sent += n;
        errors += e;
        if self.shards.enabled() {
            let (n, e) = self.shards.counts();
            sent += n;
            errors += e;
        }
        node.counters.record(
            count,
            sent,
            errors,
            limited,
            self.batch.kernel_drops(),
            queue,
            now,
        );
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) struct Io {
    data: Vec<u8>,
    peer: SocketAddr,
}
#[cfg(not(target_os = "linux"))]
impl Io {
    pub(super) fn new(_: &UdpSocket, _: &Tuning) -> Self {
        Self {
            data: vec![0; 65536],
            peer: ([0; 4], 0).into(),
        }
    }
    pub(super) fn receive(&mut self, socket: &UdpSocket) -> io::Result<usize> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawSocket;
            use windows::Win32::Networking::WinSock::{
                WSAGetLastError, WSAPoll, POLLRDNORM, SOCKET, WSAPOLLFD,
            };
            let mut fd = WSAPOLLFD {
                fd: SOCKET(socket.as_raw_socket() as usize),
                events: POLLRDNORM,
                ..Default::default()
            };
            // WinSock applies nonblocking mode to both directions; wait only for ingress.
            match unsafe { WSAPoll(&mut fd, 1, 100) } {
                0 => return Err(io::ErrorKind::TimedOut.into()),
                -1 => return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError().0 })),
                _ => {}
            }
        }
        let (n, peer) = socket.recv_from(&mut self.data)?;
        self.peer = peer;
        Ok(n)
    }
    pub(super) fn process(&mut self, socket: &UdpSocket, node: &mut Node, n: usize) {
        let data = &self.data[..n];
        let now = Instant::now();
        let mut limited = 0;
        let result = if data.starts_with(MAGIC) {
            node.control(self.peer, data)
                .map(|reply| socket.send_to(&reply, self.peer))
        } else {
            node.route(self.peer, n, now, &mut limited)
                .map(|(addr, _)| socket.send_to(data, addr))
        };
        node.counters.record(
            1,
            usize::from(matches!(result, Some(Ok(_)))),
            usize::from(matches!(result, Some(Err(_)))),
            limited,
            0,
            0,
            now,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adaptive_bursts_recover_without_changing_the_grant() {
        let mut tuning = Tuning::load();
        tuning.max_burst = 400;
        tuning.burst_ms = 400;
        let pressure = ForwardMetrics {
            drops_ppm: 1500,
            ..Default::default()
        };
        for _ in 0..30 {
            tuning.adapt(pressure);
        }
        assert_eq!(tuning.burst_ms, 10);
        for _ in 0..60 {
            tuning.adapt(ForwardMetrics::default());
        }
        assert_eq!(tuning.burst_ms, 400);
        tuning.adapt(ForwardMetrics {
            queue_us: tuning.target_us + 1,
            ..Default::default()
        });
        assert_eq!(tuning.burst_ms, 300);
    }
}
