//! Linux IPv4 UDP batching. Each worker owns its slots; only the socket is shared.
use std::io;
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::ptr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DATAGRAM: usize = 65_535;
const VLEN: usize = 1024; // Linux UIO_MAXIOV
const CONTROL: usize = 128;
const TIMEOUT: Duration = Duration::from_millis(100);

#[repr(align(8))]
struct Control([u8; CONTROL]);

struct Slot {
    data: Box<[u8]>,
    len: usize,
    source: libc::sockaddr_in,
    control: Control,
    queue_us: u64,
    queued: bool,
}

struct Pending {
    slot: usize,
    target: libc::sockaddr_in,
}

pub(super) struct Batch {
    slots: Vec<Slot>,
    pending: Vec<Pending>,
    rejected: usize,
    drops: u64,
    timeout_error: Option<i32>,
    // Scratch only. Neither queueing nor moving a batch stores live pointers.
    messages: Vec<libc::mmsghdr>,
    iov: Vec<libc::iovec>,
}

fn option(socket: &UdpSocket, name: libc::c_int, value: libc::c_int) {
    // Buffer sizing and ancillary telemetry are best effort on older kernels.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            name,
            ptr::from_ref(&value).cast(),
            size_of::<libc::c_int>() as _,
        );
    }
}

impl Batch {
    pub(super) fn new(socket: &UdpSocket, max: usize, rcvbuf: usize) -> Self {
        let mut timeout_error = None;
        if rcvbuf != 0 {
            // A recvmmsg timeout alone can hang waiting for the first datagram.
            if let Err(e) = socket.set_read_timeout(Some(TIMEOUT)) {
                timeout_error = Some(e.raw_os_error().unwrap_or(libc::EIO));
            }
            option(socket, libc::SO_RCVBUF, rcvbuf.min(i32::MAX as usize) as _);
            option(socket, libc::SO_RXQ_OVFL, 1);
            option(socket, libc::SO_TIMESTAMPNS, 1);
        }
        let max = max.max(1);
        Self {
            slots: (0..max)
                .map(|_| Slot {
                    data: vec![0; DATAGRAM].into_boxed_slice(),
                    len: 0,
                    // All fields of Linux sockaddr_in admit zero.
                    source: unsafe { zeroed() },
                    control: Control([0; CONTROL]),
                    queue_us: 0,
                    queued: false,
                })
                .collect(),
            pending: Vec::with_capacity(max),
            rejected: 0,
            drops: 0,
            timeout_error,
            messages: Vec::with_capacity(max.min(VLEN)),
            iov: Vec::with_capacity(max.min(VLEN)),
        }
    }

    pub(super) fn recv(&mut self, socket: &UdpSocket) -> io::Result<usize> {
        if let Some(code) = self.timeout_error {
            return Err(io::Error::from_raw_os_error(code));
        }
        if !self.pending.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "flush before receiving",
            ));
        }
        let n = self.slots.len().min(VLEN);
        self.iov.resize(n, unsafe { zeroed() });
        for (slot, io) in self.slots.iter_mut().zip(&mut self.iov) {
            io.iov_base = slot.data.as_mut_ptr().cast();
            io.iov_len = DATAGRAM;
            // Reset every kernel output field and libc-specific padding.
            let mut msg: libc::mmsghdr = unsafe { zeroed() };
            let h = &mut msg.msg_hdr;
            h.msg_iov = io;
            h.msg_iovlen = 1;
            h.msg_name = ptr::from_mut(&mut slot.source).cast();
            h.msg_namelen = size_of::<libc::sockaddr_in>() as _;
            h.msg_control = slot.control.0.as_mut_ptr().cast();
            h.msg_controllen = CONTROL as _;
            self.messages.push(msg);
        }
        // Each header references a distinct slot and iovec. All storage is fixed
        // until the synchronous call returns. musl declares flags unsigned.
        let received = unsafe {
            libc::recvmmsg(
                socket.as_raw_fd(),
                self.messages.as_mut_ptr(),
                n as _,
                libc::MSG_WAITFORONE as _,
                ptr::null_mut(),
            )
        };
        let result = if received < 0 {
            Err(io::Error::last_os_error())
        } else {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let mut result = Ok(received as usize);
            for (slot, msg) in self
                .slots
                .iter_mut()
                .zip(&self.messages[..received as usize])
            {
                let h = &msg.msg_hdr;
                if h.msg_namelen as usize != size_of::<libc::sockaddr_in>()
                    || slot.source.sin_family as i32 != libc::AF_INET
                    || h.msg_flags & libc::MSG_TRUNC != 0
                    || msg.msg_len as usize > DATAGRAM
                {
                    result = Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid IPv4 datagram",
                    ));
                    break;
                }
                slot.len = msg.msg_len as usize;
                let control = &slot.control.0[..(h.msg_controllen as usize).min(CONTROL)];
                slot.queue_us = ancillary(control, now, &mut self.drops);
            }
            result
        };
        self.messages.clear();
        self.iov.clear();
        result
    }

    pub(super) fn packet(&self, i: usize) -> (SocketAddr, &[u8]) {
        let slot = &self.slots[i];
        let ip = Ipv4Addr::from(slot.source.sin_addr.s_addr.to_ne_bytes());
        (
            SocketAddr::from((ip, u16::from_be(slot.source.sin_port))),
            &slot.data[..slot.len],
        )
    }

    pub(super) fn queue(&mut self, i: usize, target: SocketAddr) {
        let SocketAddr::V4(addr) = target else {
            self.rejected += 1;
            return;
        };
        self.slots[i].queued = true;
        self.pending.push(Pending {
            slot: i,
            target: libc::sockaddr_in {
                sin_family: libc::AF_INET as _,
                sin_port: addr.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(addr.ip().octets()),
                },
                sin_zero: [0; 8],
            },
        });
    }

    /// Use a fresh slot per copy until flush. `queue` can fan out the same copy.
    pub(super) fn copy_queue(&mut self, i: usize, target: SocketAddr, data: &[u8]) {
        let slot = &mut self.slots[i];
        if slot.queued || data.len() > DATAGRAM {
            self.rejected += 1;
            return;
        }
        slot.data[..data.len()].copy_from_slice(data);
        slot.len = data.len();
        self.queue(i, target);
    }

    pub(super) fn flush(&mut self, socket: &UdpSocket) -> (usize, usize) {
        let mut sent = 0;
        let mut retries = 3;
        for chunk in self.pending.chunks_mut(VLEN) {
            self.iov.resize(chunk.len(), unsafe { zeroed() });
            for (pending, io) in chunk.iter_mut().zip(&mut self.iov) {
                let slot = &self.slots[pending.slot];
                io.iov_base = slot.data.as_ptr().cast_mut().cast();
                io.iov_len = slot.len;
                let mut msg: libc::mmsghdr = unsafe { zeroed() };
                msg.msg_hdr.msg_iov = io;
                msg.msg_hdr.msg_iovlen = 1;
                msg.msg_hdr.msg_name = ptr::from_mut(&mut pending.target).cast();
                msg.msg_hdr.msg_namelen = size_of::<libc::sockaddr_in>() as _;
                self.messages.push(msg);
            }
            let mut remaining = self.messages.as_mut_slice();
            loop {
                // sendmmsg reads (possibly shared) payloads and targets, and
                // writes only msg_len. No backing vector grows during the call.
                let n = unsafe {
                    libc::sendmmsg(
                        socket.as_raw_fd(),
                        remaining.as_mut_ptr(),
                        remaining.len() as _,
                        libc::MSG_DONTWAIT as _,
                    )
                };
                if n > 0 {
                    sent += n as usize;
                    remaining = &mut remaining[n as usize..];
                } else if n == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                {
                    break;
                }
                if remaining.is_empty() || retries == 0 {
                    break;
                }
                retries -= 1;
            }
            let complete = remaining.is_empty();
            self.messages.clear();
            self.iov.clear();
            if !complete {
                break;
            }
        }
        for p in &self.pending {
            self.slots[p.slot].queued = false;
        }
        let errors = self.pending.len() - sent + std::mem::take(&mut self.rejected);
        self.pending.clear();
        (sent, errors)
    }

    pub(super) fn kernel_drops(&self) -> u64 {
        self.drops
    }
    pub(super) fn queue_us(&self, i: usize) -> u64 {
        self.slots[i].queue_us
    }
}

fn ancillary(mut bytes: &[u8], now: Duration, drops: &mut u64) -> u64 {
    let mut delay = 0;
    let header = size_of::<libc::cmsghdr>();
    while bytes.len() >= header {
        // Linux ancillary headers contain only integers. On ARMv7 even a
        // time64 payload can be aligned to just four bytes.
        let h = unsafe { bytes.as_ptr().cast::<libc::cmsghdr>().read_unaligned() };
        let len = h.cmsg_len as usize;
        let Some(data) = bytes.get(header..len) else {
            break;
        };
        if h.cmsg_level == libc::SOL_SOCKET {
            match h.cmsg_type {
                libc::SO_RXQ_OVFL if data.len() == 4 => {
                    let count = u32::from_ne_bytes(data.try_into().unwrap());
                    *drops += u64::from(count.wrapping_sub(*drops as u32));
                }
                libc::SO_TIMESTAMPNS => {
                    let (sec, ns) = match data.len() {
                        8 => (
                            i32::from_ne_bytes(data[..4].try_into().unwrap()) as u64,
                            i32::from_ne_bytes(data[4..].try_into().unwrap()) as u64,
                        ),
                        16 => (
                            u64::from_ne_bytes(data[..8].try_into().unwrap()),
                            u64::from_ne_bytes(data[8..].try_into().unwrap()),
                        ),
                        _ => break,
                    };
                    if ns < 1_000_000_000 {
                        delay = now
                            .saturating_sub(Duration::new(sec, ns as u32))
                            .as_micros() as u64;
                    }
                }
                _ => {}
            }
        }
        let next = len.next_multiple_of(size_of::<usize>());
        let Some(rest) = bytes.get(next..) else { break };
        bytes = rest;
    }
    delay
}

#[cfg(test)]
mod tests {
    use super::*;

    fn socket() -> UdpSocket {
        let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s
    }

    #[test]
    fn receive_forward_and_reuse() {
        let (src, relay, dst) = (socket(), socket(), socket());
        let mut batch = Batch::new(&relay, 4, 512 * 1024);
        assert_eq!(relay.read_timeout().unwrap(), Some(TIMEOUT));
        let large = vec![0x85; 65_507]; // IPv4 maximum without IP options
        let mut buf = vec![0; DATAGRAM];
        for data in [large.as_slice(), b"", b"again"] {
            src.send_to(data, relay.local_addr().unwrap()).unwrap();
            assert_eq!(batch.recv(&relay).unwrap(), 1);
            assert_eq!(batch.packet(0), (src.local_addr().unwrap(), data));
            batch.queue(0, dst.local_addr().unwrap());
            assert_eq!(batch.flush(&relay), (1, 0));
            let (len, addr) = dst.recv_from(&mut buf).unwrap();
            assert_eq!(addr, relay.local_addr().unwrap());
            assert_eq!(&buf[..len], data);
        }
        assert!(matches!(
            batch.recv(&relay).unwrap_err().kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
    }

    #[test]
    fn worker_owns_copies_and_preserves_shared_timeout() {
        let (src, dst) = (socket(), socket());
        let target = dst.local_addr().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut batch = Batch::new(&src, 2, 0);
                let mut input = *b"one";
                batch.copy_queue(0, target, &input);
                input.fill(0);
                batch.copy_queue(1, target, b"two");
                batch.queue(0, target);
                assert_eq!(batch.flush(&src), (3, 0));
                batch.copy_queue(0, target, b"x");
                assert_eq!(batch.flush(&src), (1, 0));
            });
        });
        assert_eq!(src.read_timeout().unwrap(), Some(Duration::from_secs(2)));
        let mut batch = Batch::new(&dst, 4, 128 * 1024);
        assert_eq!(batch.recv(&dst).unwrap(), 4);
        for (i, data) in [b"one".as_slice(), b"two", b"one", b"x"].iter().enumerate() {
            assert_eq!(batch.packet(i).1, *data);
        }
    }

    #[test]
    fn partial_send_does_not_replay_successful_prefix() {
        let (src, dst) = (socket(), socket());
        let mut batch = Batch::new(&src, 2, 0);
        let target = dst.local_addr().unwrap();
        batch.copy_queue(0, target, b"first");
        batch.copy_queue(1, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), b"bad port");
        batch.queue(0, "[::1]:1234".parse().unwrap());
        assert_eq!(batch.flush(&src), (1, 2));
        assert_eq!(batch.flush(&src), (0, 0));
        let mut buf = [0; 16];
        assert_eq!(dst.recv(&mut buf).unwrap(), 5);
        dst.set_nonblocking(true).unwrap();
        assert_eq!(
            dst.recv(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn full_slot_and_rejected_copies_do_not_truncate_or_overwrite() {
        let s = socket();
        let target = s.local_addr().unwrap();
        let mut batch = Batch::new(&s, 2, 0);
        let data = vec![7; DATAGRAM + 1];
        batch.copy_queue(0, target, &data[..DATAGRAM]);
        batch.copy_queue(0, target, b"overwrite");
        batch.copy_queue(1, target, &data);
        assert_eq!(batch.packet(0).1, &data[..DATAGRAM]);
        assert_eq!(batch.flush(&s), (0, 3));
    }

    fn cmsg(kind: i32, payload: &[u8]) -> Vec<u8> {
        let header = size_of::<libc::cmsghdr>();
        let len = header + payload.len();
        let mut bytes = vec![0u8; len.next_multiple_of(size_of::<usize>())];
        let mut h: libc::cmsghdr = unsafe { zeroed() };
        h.cmsg_len = len as _;
        h.cmsg_level = libc::SOL_SOCKET;
        h.cmsg_type = kind;
        unsafe {
            bytes
                .as_mut_ptr()
                .cast::<libc::cmsghdr>()
                .write_unaligned(h)
        };
        bytes[header..len].copy_from_slice(payload);
        bytes
    }

    #[test]
    fn time32_time64_drop_wrap_and_truncated_control() {
        let now = Duration::new(10, 123_456_000);
        for stamp in [
            [10i32.to_ne_bytes(), 123_000_000i32.to_ne_bytes()].concat(),
            [10i64.to_ne_bytes(), 123_000_000i64.to_ne_bytes()].concat(),
        ] {
            let mut drops = u32::MAX as u64;
            let mut bytes = cmsg(libc::SO_RXQ_OVFL, &2u32.to_ne_bytes());
            bytes.extend(cmsg(libc::SO_TIMESTAMPNS, &stamp));
            assert_eq!(ancillary(&bytes, now, &mut drops), 456);
            assert_eq!(drops, (1u64 << 32) + 2);
            assert_eq!(ancillary(&bytes, Duration::ZERO, &mut drops), 0);
            assert_eq!(ancillary(&bytes[..bytes.len() - 1], now, &mut drops), 0);
            assert_eq!(drops, (1u64 << 32) + 2);
        }
    }
}
