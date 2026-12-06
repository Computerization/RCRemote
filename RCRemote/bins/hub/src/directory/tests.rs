use super::*;
use rcremote::hub::SessionKey;
use rcremote::net::Conn;
use rcremote::proto::{Frame, MsgType};
use rcremote::quic::relay::{connect, probe_managed, Service};
use rcremote::session::{authenticate_client, authenticate_host};
use rcremote::transport::ConnectAttempt;
use std::sync::{mpsc, Mutex};

fn node(id: &str, port: u16, key: String, egress_mbps: u32) -> Node {
    let address = format!("127.0.0.1:{port}");
    let health = probe_managed(&address, &key, Duration::from_secs(2)).unwrap();
    Node {
        config: NodeConfig {
            public: RelayNode {
                id: id.into(),
                address,
                region: id.into(),
                country: "CN".into(),
                city: if id == "east" { "Shanghai" } else { "Beijing" }.into(),
            },
            key_file: "unused".into(),
            probe_address: None,
            capacity: 4,
            ingress_mbps: 100,
            egress_mbps,
            priority: 0,
            enabled: true,
        },
        root_key: key,
        health: Some(health),
    }
}

fn directory(nodes: Vec<Node>, rules: Vec<AccessRule>) -> Directory {
    Directory::new(
        Store::open(std::path::Path::new(":memory:")).unwrap(),
        nodes,
        rules,
        true,
        150_000,
        RelayPolicy::default(),
    )
}

fn sync(directory: &mut Directory, token: &str, mut request: SyncRequest) -> SyncReply {
    request.protocol = rcremote::quic::VERSION;
    request.version = rcremote::VERSION_STR.into();
    directory
        .sync(token, request, Instant::now(), |_| true)
        .unwrap()
        .unwrap()
}

fn token(directory: &mut Directory, account: u64) -> String {
    directory
        .authorize(account, &format!("user-{account}"))
        .unwrap()
}

fn request(target: String, keys: &SessionKey, bitrate_kbps: u32) -> ConnectRequest {
    ConnectRequest {
        target,
        public_key: keys.public_key(),
        bitrate_kbps,
        relay_only: false,
    }
}

fn host(direct: bool, reports: Vec<Report>) -> SyncRequest {
    SyncRequest {
        can_host: true,
        name: "Office PC".into(),
        reports,
        direct_addresses: direct
            .then(|| "192.168.1.10:9000".parse().unwrap())
            .into_iter()
            .collect(),
        ..Default::default()
    }
}

#[test]
fn direct_then_ranked_relay_then_alternate_node_with_encrypted_session() {
    let east_key = random_secret();
    let north_key = random_secret();
    let east = Service::start_with_options(0, Some(east_key.clone()), 4, true).unwrap();
    let north = Service::start_with_options(0, Some(north_key.clone()), 4, true).unwrap();
    let mut directory = directory(
        vec![
            node("north", north.port(), north_key, 100),
            node("east", east.port(), east_key, 100),
        ],
        Vec::new(),
    );
    let controller = token(&mut directory, 42);
    let controlled = token(&mut directory, 42);
    let keys = SessionKey::new();
    let samples = BTreeMap::from([("east".into(), Some(8)), ("north".into(), Some(47))]);

    sync(&mut directory, &controlled, host(true, Vec::new()));
    let device = sync(&mut directory, &controller, SyncRequest::default())
        .devices
        .remove(0);
    let reply = sync(
        &mut directory,
        &controller,
        SyncRequest {
            connect_to: Some(request(device.id, &keys, 20_000)),
            latency: samples.clone(),
            ..Default::default()
        },
    );
    assert!(matches!(reply.outgoing, Some(Outgoing::Waiting)));
    let mut on_host = host(true, Vec::new());
    on_host.latency = samples.clone();
    let direct = sync(&mut directory, &controlled, on_host).offers.remove(0);
    assert!(matches!(direct.path, Path::Direct { .. }));
    assert!(direct.registration_key.is_none());

    let failed = |offer: &HostOffer| Report {
        offer_id: offer.id.clone(),
        phase: Phase::Failed,
        public_key: None,
    };
    let first = sync(
        &mut directory,
        &controlled,
        host(true, vec![failed(&direct)]),
    )
    .offers
    .remove(0);
    assert_eq!(first.path.node_id(), "east");
    let second = sync(
        &mut directory,
        &controlled,
        host(true, vec![failed(&first)]),
    )
    .offers
    .remove(0);
    assert_eq!(second.path.node_id(), "north");

    let host_keys = SessionKey::new();
    let host_public_key = host_keys.public_key();
    let host_secret = host_keys.derive(second.peer_key, &second.id).unwrap();
    let Path::Relay { relay, room } = second.path.clone() else {
        panic!("expected relay");
    };
    let key = second.registration_key.unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let host_thread = std::thread::spawn(move || {
        let transport = connect(
            &relay.address,
            &room,
            Some(&key),
            true,
            &ConnectAttempt::default(),
            Duration::from_secs(5),
            |_| ready_tx.send(()).unwrap(),
        )
        .unwrap();
        let mut conn = Conn::new(Box::new(transport)).unwrap();
        assert!(authenticate_host(&mut conn, &Mutex::new(host_secret), true)
            .unwrap()
            .is_some());
        let frame = conn.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        assert_eq!(&frame.payload, b"encrypted through relay");
    });
    ready_rx.recv_timeout(Duration::from_secs(6)).unwrap();
    sync(
        &mut directory,
        &controlled,
        host(
            true,
            vec![Report {
                offer_id: second.id.clone(),
                phase: Phase::Ready,
                public_key: Some(host_public_key),
            }],
        ),
    );
    let response = sync(
        &mut directory,
        &controller,
        SyncRequest {
            latency: samples,
            ..Default::default()
        },
    );
    let Some(Outgoing::Ready { route }) = response.outgoing else {
        panic!("controller not ready");
    };
    let Path::Relay { relay, room } = route.path else {
        panic!("expected relay");
    };
    let secret = keys.derive(route.peer_key, &route.id).unwrap();
    let transport = connect(
        &relay.address,
        &room,
        None,
        false,
        &ConnectAttempt::default(),
        Duration::from_secs(5),
        |_| {},
    )
    .unwrap();
    let mut conn = Conn::new(Box::new(transport)).unwrap();
    authenticate_client(&mut conn, "test", &secret, true).unwrap();
    conn.send(&Frame::new(
        MsgType::Ping,
        0,
        b"encrypted through relay".to_vec(),
    ))
    .unwrap();
    host_thread.join().unwrap();
}

#[test]
fn capacity_reachability_cross_account_and_revocation() {
    let key = random_secret();
    let relay = Service::start_with_options(0, Some(key.clone()), 4, true).unwrap();
    let mut directory = directory(
        vec![node("east", relay.port(), key, 25)],
        vec![AccessRule {
            controller: 42,
            host_owner: 7,
            controller_device: None,
            host_device: None,
        }],
    );
    directory.relay_policy.scheduling.allow_reduced_bitrate = false;
    let controller = token(&mut directory, 42);
    let controlled = token(&mut directory, 7);
    let forbidden = token(&mut directory, 11);
    sync(&mut directory, &controlled, host(false, Vec::new()));
    assert!(sync(&mut directory, &controller, SyncRequest::default())
        .devices
        .is_empty());

    let publishing = || SyncRequest {
        allow_cross_account: true,
        ..host(false, Vec::new())
    };
    sync(&mut directory, &controlled, publishing());
    assert!(sync(&mut directory, &forbidden, SyncRequest::default())
        .devices
        .is_empty());
    let ids = sync(&mut directory, &controller, SyncRequest::default()).devices;
    assert_eq!(ids.len(), 1);
    let keys = SessionKey::new();
    let connect = |bitrate, sample: Option<Option<u32>>| SyncRequest {
        connect_to: Some(request(ids[0].id.clone(), &keys, bitrate)),
        latency: sample.map_or_else(BTreeMap::new, |sample| {
            BTreeMap::from([("east".into(), sample)])
        }),
        ..Default::default()
    };
    assert!(matches!(
        sync(&mut directory, &controller, connect(30_000, None)).outgoing,
        Some(Outgoing::Failed { .. })
    ));
    assert!(matches!(
        sync(&mut directory, &controller, connect(20_000, Some(None))).outgoing,
        Some(Outgoing::Failed { .. })
    ));
    assert!(matches!(
        sync(&mut directory, &controller, connect(20_000, Some(Some(11)))).outgoing,
        Some(Outgoing::Waiting)
    ));
    assert_eq!(directory.reserved("east"), (1, 24_000));

    let id = directory
        .store
        .user(&token_hash(&controller))
        .unwrap()
        .unwrap()
        .id;
    assert!(directory.store.revoke(&id, "device_revoked").unwrap());
    directory.refresh_authorizations(Instant::now(), |_| true);
    assert!(directory
        .sync(&controller, SyncRequest::default(), Instant::now(), |_| {
            true
        })
        .unwrap()
        .is_none());
    assert!(sync(&mut directory, &controlled, publishing())
        .offers
        .is_empty());
    assert_eq!(directory.reserved("east"), (0, 0));
}

#[test]
fn relay_can_offer_a_smaller_cap_and_applies_configured_headroom_and_media() {
    let key = random_secret();
    let relay = Service::start_with_options(0, Some(key.clone()), 4, true).unwrap();
    let mut directory = directory(vec![node("east", relay.port(), key, 5)], Vec::new());
    directory.relay_policy.scheduling.headroom_percent = 25;
    directory.relay_policy.media = Some(rcremote::rate::adaptive::Policy {
        max_frame_age_ms: 150,
        ..Default::default()
    });
    let controller = token(&mut directory, 42);
    let controlled = token(&mut directory, 42);
    sync(&mut directory, &controlled, host(false, Vec::new()));
    let device = sync(&mut directory, &controller, SyncRequest::default())
        .devices
        .remove(0);
    sync(
        &mut directory,
        &controller,
        SyncRequest {
            connect_to: Some(request(device.id, &SessionKey::new(), 20_000)),
            ..Default::default()
        },
    );
    let offer = sync(&mut directory, &controlled, host(false, Vec::new()))
        .offers
        .remove(0);
    assert_eq!(offer.bitrate_kbps, 4_000);
    assert_eq!(offer.media_policy.unwrap().max_frame_age_ms, 150);
    assert_eq!(directory.reserved("east"), (1, 5_000));
    assert_eq!(directory.links[0].request.bitrate_kbps, 20_000);
}
