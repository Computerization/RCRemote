#![cfg(all(feature = "hub", feature = "quic"))]

use rcremote::hub::direct_proof;
use rcremote::nat::{probe_udp_peer, UdpProbeRole, UdpProbeSession};
use rcremote::quic::{Admission, Listener, QuicTransport};
use rcremote::transport::{ConnectAttempt, Transport};
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

const READ_TIMEOUT: Option<Duration> = Some(Duration::from_millis(320));
const WRITE_TIMEOUT: Option<Duration> = Some(Duration::from_millis(410));
const ATTEMPT_ID: [u8; 16] = [0x37; 16];
const KEY: [u8; 32] = [0x4d; 32];
const WRONG_KEY: [u8; 32] = [0xb1; 32];
const OFFER_ID: &str = "0123456789abcdef0123456789abcdef";
const TOKEN: &str = "fedcba9876543210fedcba9876543210";

fn socket() -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(READ_TIMEOUT).unwrap();
    socket.set_write_timeout(WRITE_TIMEOUT).unwrap();
    socket
}

fn session(peer: SocketAddr, role: UdpProbeRole, key: &[u8; 32]) -> UdpProbeSession<'_> {
    UdpProbeSession {
        peer,
        role,
        key,
        attempt_id: ATTEMPT_ID,
    }
}

fn assert_socket_preserved(socket: &UdpSocket, original: SocketAddr) {
    assert_eq!(socket.local_addr().unwrap(), original);
    assert!(socket.peer_addr().is_err());
    // Compare effective values: Linux may round SO_*TIMEO to a kernel tick.
    let expected = self::socket();
    assert_eq!(socket.read_timeout().unwrap(), expected.read_timeout().unwrap());
    assert_eq!(socket.write_timeout().unwrap(), expected.write_timeout().unwrap());
}

fn read_all(transport: &mut impl Transport, mut bytes: &mut [u8]) {
    while !bytes.is_empty() {
        let read = transport.read(bytes).unwrap();
        assert!(
            read > 0,
            "QUIC stream closed before the loopback payload arrived"
        );
        bytes = &mut bytes[read..];
    }
}

#[test]
fn authenticated_probe_hands_both_original_sockets_to_quic() {
    let client = socket();
    let server = socket();
    let client_addr = client.local_addr().unwrap();
    let server_addr = server.local_addr().unwrap();
    let attempt = ConnectAttempt::default();
    let deadline = Duration::from_millis(1850);

    thread::scope(|scope| {
        let host = scope.spawn(move || {
            let session = session(client_addr, UdpProbeRole::Responder, &KEY);
            assert_eq!(
                probe_udp_peer(&server, &session, deadline).unwrap(),
                client_addr
            );
            assert_socket_preserved(&server, server_addr);
            let listener = Listener::from_socket(server).unwrap();
            assert_eq!(listener.local_addr().unwrap(), server_addr);
            let incoming = listener
                .accept(Duration::from_secs(3))
                .expect("QUIC Initial");
            assert_eq!(incoming.remote_address(), client_addr);
            let (mut stream, admission) = incoming
                .establish(rcremote::transport::TransportKind::Direct)
                .unwrap();
            let Admission::Organization { id, proof } = admission else {
                panic!("expected organization admission");
            };
            assert_eq!(id, OFFER_ID);
            let binding = stream.binding().unwrap();
            assert_eq!(
                proof,
                direct_proof(TOKEN, binding[..16].try_into().unwrap(), &id)
            );

            let mut ping = [0; 4];
            read_all(&mut stream, &mut ping);
            assert_eq!(&ping, b"ping");
            stream.write_all(b"pong").unwrap();
            stream.finish_write();
        });

        let session = session(server_addr, UdpProbeRole::Initiator, &KEY);
        let peer = session
            .probe_cancellable(&client, deadline, || attempt.is_cancelled())
            .unwrap();
        assert_eq!(peer, server_addr);
        assert_socket_preserved(&client, client_addr);
        // No handoff barrier: the real QUIC dial may start while the other
        // side is still finishing the probe.
        let mut stream =
            QuicTransport::connect_organization_on(client, peer, OFFER_ID, TOKEN, &attempt)
                .unwrap();
        assert_eq!(stream.peer(), Some(server_addr));
        stream.write_all(b"ping").unwrap();
        let mut pong = [0; 4];
        read_all(&mut stream, &mut pong);
        assert_eq!(&pong, b"pong");
        host.join().unwrap();
    });
}

#[test]
fn cancelling_during_receive_returns_interrupted_and_preserves_the_socket() {
    let client = socket();
    let silent_peer = socket();
    let client_addr = client.local_addr().unwrap();
    let session = session(
        silent_peer.local_addr().unwrap(),
        UdpProbeRole::Initiator,
        &KEY,
    );
    let attempt = ConnectAttempt::default();
    let elapsed = thread::scope(|scope| {
        let cancellation = scope.spawn(|| {
            let mut probe = [0; 128];
            let received = silent_peer.recv_from(&mut probe);
            let now = Instant::now();
            attempt.cancel();
            assert_eq!(received.unwrap().1, client_addr);
            now
        });
        let result =
            session.probe_cancellable(&client, Duration::from_secs(4), || attempt.is_cancelled());
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
        let returned = Instant::now();
        returned.saturating_duration_since(cancellation.join().unwrap())
    });
    assert!(
        elapsed < Duration::from_secs(1),
        "cancellation took {elapsed:?}"
    );
    assert_socket_preserved(&client, client_addr);

    // Use a fresh receiver so packets sent before cancellation cannot affect this check.
    let unused_peer = socket();
    let session = UdpProbeSession {
        peer: unused_peer.local_addr().unwrap(),
        ..session
    };
    let result =
        session.probe_cancellable(&client, Duration::from_secs(4), || attempt.is_cancelled());
    assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
    let mut bytes = [0; 128];
    assert!(matches!(
        unused_peer.recv_from(&mut bytes).unwrap_err().kind(),
        ErrorKind::TimedOut | ErrorKind::WouldBlock
    ));
}

#[test]
fn different_keys_cannot_confirm_a_peer() {
    let client = socket();
    let server = socket();
    let client_addr = client.local_addr().unwrap();
    let server_addr = server.local_addr().unwrap();
    let timeout = Duration::from_millis(600);
    thread::scope(|scope| {
        let host = scope.spawn(|| {
            let session = session(client_addr, UdpProbeRole::Responder, &WRONG_KEY);
            assert_eq!(
                probe_udp_peer(&server, &session, timeout)
                    .unwrap_err()
                    .kind(),
                ErrorKind::TimedOut
            );
            assert_socket_preserved(&server, server_addr);
        });
        let session = session(server_addr, UdpProbeRole::Initiator, &KEY);
        assert_eq!(
            probe_udp_peer(&client, &session, timeout)
                .unwrap_err()
                .kind(),
            ErrorKind::TimedOut
        );
        assert_socket_preserved(&client, client_addr);
        host.join().unwrap();
    });
}

#[test]
fn a_silent_peer_times_out_and_leaves_the_socket_usable() {
    let client = socket();
    let silent_peer = socket();
    let client_addr = client.local_addr().unwrap();
    let session = session(
        silent_peer.local_addr().unwrap(),
        UdpProbeRole::Initiator,
        &KEY,
    );
    let timeout = Duration::from_millis(450);
    let start = Instant::now();
    assert_eq!(
        probe_udp_peer(&client, &session, timeout)
            .unwrap_err()
            .kind(),
        ErrorKind::TimedOut
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed >= timeout && elapsed < Duration::from_secs(2),
        "{elapsed:?}"
    );
    assert_socket_preserved(&client, client_addr);

    silent_peer.send_to(b"still bound", client_addr).unwrap();
    let mut bytes = [0; 128];
    let (length, sender) = client.recv_from(&mut bytes).unwrap();
    assert_eq!(sender, session.peer);
    assert_eq!(&bytes[..length], b"still bound");
}

#[test]
fn authenticated_ack_at_receive_budget_boundary_still_succeeds() {
    use ring::hmac;

    let client = socket();
    let scripted_peer = socket();
    let client_addr = client.local_addr().unwrap();
    let peer_addr = scripted_peer.local_addr().unwrap();
    let session = session(peer_addr, UdpProbeRole::Initiator, &KEY);
    thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let mut received = [0; 74];
            let (size, source) = scripted_peer.recv_from(&mut received).unwrap();
            assert_eq!((size, source), (received.len(), client_addr));
            assert_eq!(&received[..10], b"RCRUDP01\x01\x00");

            let sign = |packet: &mut [u8; 74]| {
                let key = hmac::Key::new(hmac::HMAC_SHA256, &KEY);
                let tag = hmac::sign(&key, &packet[..42]);
                packet[42..].copy_from_slice(tag.as_ref());
            };
            let mut remote_probe = received;
            remote_probe[9] = 1;
            remote_probe[26..42].copy_from_slice(&[0xc7; 16]);
            sign(&mut remote_probe);
            scripted_peer.send_to(&remote_probe, client_addr).unwrap();

            let mut ack = received;
            ack[8] = 2;
            ack[9] = 1;
            sign(&mut ack);
            loop {
                scripted_peer.recv_from(&mut received).unwrap();
                if received[8] == 2 {
                    assert_eq!(&received[26..42], &[0xc7; 16]);
                    break;
                }
            }

            // The peer probe, 254 unrelated datagrams, then the matching ACK
            // account for all 256 permitted inbound datagrams.
            for index in 0..254 {
                scripted_peer.send_to(b"unrelated", client_addr).unwrap();
                if index % 8 == 7 {
                    thread::sleep(Duration::from_millis(3));
                }
            }
            scripted_peer.send_to(&ack, client_addr).unwrap();
        });

        assert_eq!(
            probe_udp_peer(&client, &session, Duration::from_secs(3)).unwrap(),
            peer_addr
        );
        assert_socket_preserved(&client, client_addr);
        peer.join().unwrap();
    });
}
