use rcremote::net::Conn;
use rcremote::relay::{random_secret, Service};
use rcremote::session::{authenticate_client, authenticate_host};
use rcremote::transport::{ConnectAttempt, RelayTransport};
use rcremote::{Frame, MsgType};
use std::sync::{mpsc::channel, Arc, Mutex};
use std::thread;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);

#[test]
fn private_node_pairs_encrypted_sessions_with_the_same_room_again() {
    let key = random_secret();
    let room = random_secret();
    let token = random_secret();
    let node = Service::start(0, key.clone()).unwrap();
    let address = format!("127.0.0.1:{}", node.port());

    let untrusted = RelayTransport::connect_private(
        &address,
        &room,
        Some(&random_secret()),
        &ConnectAttempt::default(),
        || panic!("wrong key was allowed to register"),
    );
    assert!(untrusted.is_err());
    assert!(RelayTransport::connect(&address, &room, 1, WAIT).is_err());

    for seq in 1..=2 {
        let (registered, ready) = channel();
        let (addr, host_room, host_key, host_token) =
            (address.clone(), room.clone(), key.clone(), token.clone());
        let host = thread::spawn(move || {
            let transport = RelayTransport::connect_private(
                &addr,
                &host_room,
                Some(&host_key),
                &ConnectAttempt::default(),
                || registered.send(()).unwrap(),
            )
            .unwrap();
            let mut conn = Conn::new(Box::new(transport)).unwrap();
            authenticate_host(&mut conn, &Mutex::new(host_token), true).unwrap();
            let ping = conn.recv_timeout(WAIT).unwrap().unwrap();
            assert_eq!(ping.msg_type, MsgType::Ping as u16);
            conn.send(&Frame::new(MsgType::Pong, ping.seq, ping.payload))
                .unwrap();
        });
        ready.recv_timeout(WAIT).unwrap();
        let transport = RelayTransport::connect_private(
            &address,
            &room,
            None,
            &ConnectAttempt::default(),
            || unreachable!(),
        )
        .unwrap();
        let mut conn = Conn::new(Box::new(transport)).unwrap();
        authenticate_client(&mut conn, "local test", &token, true).unwrap();
        conn.send(&Frame::new(MsgType::Ping, seq, vec![1, 2, 3]))
            .unwrap();
        let pong = conn.recv_timeout(WAIT).unwrap().unwrap();
        assert_eq!(
            (pong.msg_type, pong.seq, pong.payload),
            (MsgType::Pong as u16, seq, vec![1, 2, 3])
        );
        host.join().unwrap();
    }
}

#[test]
fn cancellation_and_node_stop_release_waiting_registrations() {
    let key = random_secret();
    let node = Service::start(0, key.clone()).unwrap();
    let address = format!("127.0.0.1:{}", node.port());
    let port = node.port();
    for cancel_host in [true, false] {
        let (registered, ready) = channel();
        let attempt = Arc::new(ConnectAttempt::default());
        let host_attempt = attempt.clone();
        let (addr, host_key) = (address.clone(), key.clone());
        let host = thread::spawn(move || {
            RelayTransport::connect_private(
                &addr,
                &random_secret(),
                Some(&host_key),
                &host_attempt,
                || registered.send(()).unwrap(),
            )
            .is_err()
        });
        ready.recv_timeout(WAIT).unwrap();
        if cancel_host {
            attempt.cancel();
            assert!(host.join().unwrap());
        } else {
            drop(node);
            assert!(host.join().unwrap());
            break;
        }
    }
    let _restarted = Service::start(port, key).unwrap();
}
