use rcremote::net::Conn;
use rcremote::peer::PeerInfo;
use rcremote::proto::{Frame, MsgType, Writer};
use rcremote::relay::{self, RelayInspection, Service, WaitingHost};
use rcremote::session::{
    authenticate_client, authenticate_client_with_viewport, authenticate_host, preview_host,
};
use rcremote::transport::{ConnectAttempt, DirectTransport, RelayTransport};
use rcremote::PROTO_VERSION;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(3);

fn connection(stream: TcpStream) -> Conn {
    let address = stream.peer_addr().unwrap();
    Conn::new(Box::new(
        DirectTransport::from_stream(stream, address).unwrap(),
    ))
    .unwrap()
}

#[test]
fn direct_preview_leaves_authentication_and_peer_announcement_to_connect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let worker = thread::spawn(move || {
        let token = Mutex::new("test-token".into());
        let mut preview = connection(listener.accept().unwrap().0);
        assert_eq!(authenticate_host(&mut preview, &token, true).unwrap(), None);
        assert_eq!(preview.session_id, 0);
        let mut session = connection(listener.accept().unwrap().0);
        let peer = authenticate_host(&mut session, &token, true)
            .unwrap()
            .unwrap();
        assert_eq!(peer, PeerInfo::local(PROTO_VERSION));
        assert!(!session.adaptive_viewport);
        let mut revised = connection(listener.accept().unwrap().0);
        assert!(authenticate_host(&mut revised, &token, true).unwrap().is_some());
        assert!(revised.adaptive_viewport);
    });
    let mut preview = connection(TcpStream::connect(address).unwrap());
    assert_eq!(
        preview_host(&mut preview, false, TIMEOUT).unwrap(),
        (PeerInfo::local(PROTO_VERSION), false)
    );
    let mut session = connection(TcpStream::connect(address).unwrap());
    assert_eq!(
        authenticate_client(&mut session, "test", "test-token", true).unwrap(),
        rcremote::VERSION_STR
    );
    let mut revised = connection(TcpStream::connect(address).unwrap());
    assert_eq!(
        authenticate_client_with_viewport(&mut revised, "test", "test-token", true).unwrap(),
        rcremote::VERSION_STR
    );
    worker.join().unwrap();
}

#[test]
fn changed_controller_can_preview_a_legacy_host_without_sending_a_token() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let worker = thread::spawn(move || {
        let mut host = connection(listener.accept().unwrap().0);
        assert_eq!(
            host.recv_timeout(TIMEOUT).unwrap().unwrap().msg_type,
            MsgType::Hello as u16
        );
        let mut reply = Writer::new();
        reply.str("1.6.1").bytes(&[1; 16]).u8(1);
        host.send(&Frame::new(MsgType::HelloAck, 0, reply.finish()))
            .unwrap();
        assert_eq!(
            host.recv_timeout(TIMEOUT).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    });
    {
        let mut client = connection(TcpStream::connect(address).unwrap());
        assert_eq!(
            preview_host(&mut client, true, TIMEOUT).unwrap(),
            (PeerInfo::new("1.6.1".into(), PROTO_VERSION), true)
        );
    }
    worker.join().unwrap();
}

#[test]
fn relay_preview_observes_the_room_without_consuming_it() {
    let key = relay::random_secret();
    let room = relay::random_secret();
    let node = Service::start(0, key.clone()).unwrap();
    let address = format!("127.0.0.1:{}", node.port());
    let inspect =
        || relay::inspect(&address, Some(&room), TIMEOUT, &ConnectAttempt::default()).unwrap();
    let information = PeerInfo::local(u16::from(relay::PRIVATE_VERSION));
    assert_eq!(
        inspect(),
        RelayInspection::Detected {
            node: information.clone(),
            host: WaitingHost::Absent
        }
    );

    let (ready, waiting) = mpsc::channel();
    let (endpoint, host_room) = (address.clone(), room.clone());
    let host = thread::spawn(move || {
        RelayTransport::connect_private(
            &endpoint,
            &host_room,
            Some(&key),
            &ConnectAttempt::default(),
            || ready.send(()).unwrap(),
        )
        .unwrap()
    });
    waiting.recv_timeout(TIMEOUT).unwrap();
    for _ in 0..2 {
        assert_eq!(
            inspect(),
            RelayInspection::Detected {
                node: information.clone(),
                host: WaitingHost::Present(Some(PeerInfo::local(PROTO_VERSION)))
            }
        );
    }
    let _controller =
        RelayTransport::connect_private(&address, &room, None, &ConnectAttempt::default(), || {})
            .unwrap();
    let _host = host.join().unwrap();
    assert_eq!(
        inspect(),
        RelayInspection::Detected {
            node: information,
            host: WaitingHost::Absent
        }
    );
}

#[test]
fn old_relay_reply_preserves_unknown_status() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let worker = thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        let mut header = [0; 7];
        stream.read_exact(&mut header).unwrap();
        assert_eq!(header, *b"RCRR\0\x02\0");
        stream.write_all(b"NO").unwrap();
    });
    assert_eq!(
        relay::inspect(&address, None, TIMEOUT, &ConnectAttempt::default()).unwrap(),
        RelayInspection::Legacy
    );
    worker.join().unwrap();
}
