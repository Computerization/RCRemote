use super::*;

#[test]
fn reverse_datagrams_share_the_room_cap_during_a_forward_flood() {
    let start = Instant::now();
    let mut limiter = RoomLimiter::new(4_000, start);
    let mut forward = 0;
    let mut reverse = 0;
    let mut legacy_budget = 0;
    let mut legacy_reverse = 0;

    for tick in 1..=5_000 {
        let now = start + Duration::from_millis(tick * 2);
        while limiter.take(1_000, true, now) {
            forward += 1_000;
        }

        // The old shared-only bucket receives exactly one forward datagram's
        // worth of credit per tick. The forward flood spends it first.
        legacy_budget += 1_000;
        while legacy_budget >= 1_000 {
            legacy_budget -= 1_000;
        }
        if tick % 25 == 0 {
            if limiter.take(1_200, false, now) {
                reverse += 1_200;
            }
            if legacy_budget >= 1_200 {
                legacy_budget -= 1_200;
                legacy_reverse += 1_200;
            }
        }

        assert!(forward + reverse <= tick as usize * 1_000);
    }

    assert_eq!(legacy_reverse, 0);
    assert_eq!(reverse, 200 * 1_200);
    assert!(forward + reverse >= 4_990_000);
    eprintln!(
        "simulated 10 s at 4 Mbps: forward_bytes={forward} reverse_datagrams={}/200 legacy_reverse_datagrams={}/200 total_bytes={}",
        reverse / 1_200,
        legacy_reverse / 1_200,
        forward + reverse,
    );
}

#[test]
fn idle_reverse_reserve_preserves_the_sustained_rate_and_shared_burst() {
    let start = Instant::now();
    let mut limiter = RoomLimiter::new(4_000, start);
    assert!(!limiter.take(1, true, start));
    assert!(!limiter.take(1, false, start));

    let full = start + Duration::from_secs(1);
    let total = 256 * 1024;
    let reserve = 6_000;
    assert!(limiter.take(total - reserve, true, full));
    assert!(!limiter.take(1, true, full));

    for tick in 1..=500 {
        let now = full + Duration::from_millis(tick * 2);
        assert!(limiter.take(1_000, true, now));
        assert!(!limiter.take(1, true, now));
    }

    let after = full + Duration::from_secs(1);
    assert!(limiter.take(reserve, false, after));
    assert!(!limiter.take(1, false, after));

    // With only reverse traffic, that direction can use the entire shared burst.
    let refilled = after + Duration::from_secs(1);
    assert!(limiter.take(total, false, refilled));
    assert!(!limiter.take(1, true, refilled));
    assert!(!limiter.take(1, false, refilled));
}

#[test]
fn managed_room_forwards_both_directions_on_loopback() {
    let bind = || UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let relay_socket = bind();
    let host_socket = bind();
    let guest_socket = bind();
    let host = Peer {
        addr: host_socket.local_addr().unwrap(),
        nonce: [1; 16],
    };
    let guest = Peer {
        addr: guest_socket.local_addr().unwrap(),
        nonce: [2; 16],
    };
    let key = relay::random_secret();
    let (id, room_key) = relay::reserve_room(&key, 4_000);
    let cookie = [0; 32];
    let proof = tag(&room_key, &[b"register", &cookie, id.as_bytes()]);
    let mut node = Node {
        key: Some(key),
        managed: true,
        paused: false,
        cookie_key: String::new(),
        capacity: 1,
        rooms: HashMap::new(),
        peers: HashMap::new(),
        counters: Default::default(),
        tuning: forwarding::Tuning::load(),
    };
    assert_eq!(
        node.register(&id, host, PeerInfo::local(VERSION), &cookie, &proof),
        WAITING,
    );
    assert_eq!(node.join(&id, guest), PAIRED);
    node.rooms[&id].borrow_mut().limiter.as_mut().unwrap().last -= Duration::from_secs(1);

    let relay_addr = relay_socket.local_addr().unwrap();
    for (source, receiver, data) in [
        (host.addr, &guest_socket, b"video".as_slice()),
        (guest.addr, &host_socket, b"input".as_slice()),
    ] {
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let (target, _) = node
            .route(source, data.len(), Instant::now(), &mut 0)
            .unwrap();
        relay_socket.send_to(data, target).unwrap();
        let mut buffer = [0; 16];
        let (len, sender) = receiver.recv_from(&mut buffer).unwrap();
        assert_eq!(sender, relay_addr);
        assert_eq!(&buffer[..len], data);
    }
}
