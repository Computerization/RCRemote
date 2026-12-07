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
            allow_updates: false,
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
        connection_method: ConnectionMethod::Auto,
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
    assert_eq!(direct.bitrate_kbps, 0);
    assert_eq!(direct.initial_bitrate_kbps, None);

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

#[test]
fn managed_targets_keep_independent_routes_and_refuse_the_reverse_from_startup() {
    let mut directory = directory(Vec::new(), Vec::new());
    let a = token(&mut directory, 42);
    let b = token(&mut directory, 42);
    let c = token(&mut directory, 42);
    let d = token(&mut directory, 42);
    let id = |directory: &Directory, token: &str| {
        directory
            .store
            .user(&token_hash(token))
            .unwrap()
            .unwrap()
            .id
    };
    let (a_id, b_id, c_id, d_id) = (
        id(&directory, &a),
        id(&directory, &b),
        id(&directory, &c),
        id(&directory, &d),
    );
    for device in [&a, &b, &c, &d] {
        sync(&mut directory, device, host(true, Vec::new()));
    }
    let key_b = SessionKey::new();
    let key_c = SessionKey::new();
    let connect_b = request(b_id.clone(), &key_b, 150_000);
    let connect_c = request(c_id.clone(), &key_c, 10_000);
    let multi = |connect_many| SyncRequest {
        multi_session: true,
        connect_many,
        ..host(true, Vec::new())
    };
    let reply = sync(
        &mut directory,
        &a,
        multi(vec![connect_b.clone(), connect_c.clone()]),
    );
    assert!(reply.supports_multi_session);
    assert!(reply.outgoing.is_none());
    for target in [&b_id, &c_id] {
        assert!(matches!(reply.outgoing_many[target], Outgoing::Waiting));
    }
    let key_other = SessionKey::new();
    let b_reversed = sync(
        &mut directory,
        &b,
        multi(vec![
            request(a_id.clone(), &SessionKey::new(), 10_000),
            request(d_id.clone(), &key_other, 20_000),
        ]),
    );
    assert!(matches!(
        b_reversed.outgoing_many[&a_id],
        Outgoing::Failed { .. }
    ));
    assert!(matches!(b_reversed.outgoing_many[&d_id], Outgoing::Waiting));
    let offer_b = &b_reversed.offers[0];
    let offer_c = sync(&mut directory, &c, host(true, Vec::new()))
        .offers
        .remove(0);
    let report = |offer: &HostOffer, phase| Report {
        offer_id: offer.id.clone(),
        phase,
        public_key: (phase == Phase::Ready).then(|| SessionKey::new().public_key()),
    };
    for (device, offer) in [(&b, offer_b), (&c, &offer_c)] {
        sync(
            &mut directory,
            device,
            host(true, vec![report(offer, Phase::Ready)]),
        );
    }
    let ready = sync(&mut directory, &a, multi(vec![connect_b, connect_c]));
    for (target, offer) in [(&b_id, offer_b), (&c_id, &offer_c)] {
        let Outgoing::Ready { route } = &ready.outgoing_many[target] else {
            panic!("target route was not ready");
        };
        assert_eq!(route.id, offer.id);
        assert_eq!(route.bitrate_kbps, 0);
    }
    for (device, offer) in [(&b, offer_b), (&c, &offer_c)] {
        sync(
            &mut directory,
            device,
            host(true, vec![report(offer, Phase::Active)]),
        );
    }
    let active_reverse = sync(
        &mut directory,
        &b,
        multi(vec![request(a_id.clone(), &SessionKey::new(), 10_000)]),
    );
    assert!(matches!(
        active_reverse.outgoing_many[&a_id],
        Outgoing::Failed { .. }
    ));
    assert!(matches!(
        active_reverse.outgoing_many[&d_id],
        Outgoing::Waiting
    ));
    let remaining = sync(
        &mut directory,
        &a,
        SyncRequest {
            cancel_targets: vec![b_id.clone()],
            ..multi(Vec::new())
        },
    );
    assert!(!remaining.outgoing_many.contains_key(&b_id));
    assert!(
        matches!(&remaining.outgoing_many[&c_id], Outgoing::Active { id } if id == &offer_c.id)
    );
    assert!(sync(&mut directory, &b, host(true, Vec::new()))
        .offers
        .is_empty());
    let finished = sync(
        &mut directory,
        &a,
        SyncRequest {
            reports: vec![report(&offer_c, Phase::Finished)],
            ..multi(Vec::new())
        },
    );
    assert!(finished.outgoing_many.is_empty());
    assert!(directory
        .links
        .iter()
        .any(|link| link.controller == b_id && link.host == d_id));
}

#[test]
fn a_retried_target_replacement_keeps_the_same_session_after_a_lost_response() {
    let mut directory = directory(Vec::new(), Vec::new());
    let a = token(&mut directory, 42);
    let b = token(&mut directory, 42);
    sync(&mut directory, &b, host(true, Vec::new()));
    let target = sync(&mut directory, &a, SyncRequest::default())
        .devices
        .remove(0)
        .id;
    let connect = |connect, cancel| SyncRequest {
        multi_session: true,
        connect_many: vec![connect],
        cancel_targets: if cancel {
            vec![target.clone()]
        } else {
            Vec::new()
        },
        ..SyncRequest::default()
    };
    let first = request(target.clone(), &SessionKey::new(), 10_000);
    sync(&mut directory, &a, connect(first, false));
    let before = directory.links[0].offer.id.clone();
    let replacement = request(target.clone(), &SessionKey::new(), 20_000);
    sync(&mut directory, &a, connect(replacement.clone(), true));
    let after = directory.links[0].offer.id.clone();
    assert_ne!(before, after);
    sync(&mut directory, &a, connect(replacement, true));
    assert_eq!(directory.links.len(), 1);
    assert_eq!(directory.links[0].offer.id, after);
}

#[test]
fn relay_presets_and_room_budget_depend_on_account_policy_and_capacity() {
    let key = random_secret();
    let relay = Service::start_with_options(0, Some(key.clone()), 4, true).unwrap();
    let mut directory = directory(vec![node("east", relay.port(), key, 100)], Vec::new());
    directory.max_session_kbps = 30_000;
    directory.relay_policy.accounts.vip_github_users.insert(7);
    let default = token(&mut directory, 42);
    let default_host = token(&mut directory, 42);
    let vip = token(&mut directory, 7);
    let vip_host = token(&mut directory, 7);
    for (controller, controlled, vip) in [(&default, &default_host, false), (&vip, &vip_host, true)]
    {
        sync(&mut directory, controlled, host(false, Vec::new()));
        let reply = sync(&mut directory, controller, SyncRequest::default());
        let rates = reply.relay_presets.unwrap();
        assert_eq!(rates.presets_kbps, vec![30_000, 20_000, 10_000]);
        assert_eq!(rates.allow_unlimited, vip);
        assert_eq!(rates.custom_max_kbps, (!vip).then_some(30_000));
        let desired = if vip { 0 } else { 10_000 };
        sync(
            &mut directory,
            controller,
            SyncRequest {
                connect_to: Some(request(
                    reply.devices[0].id.clone(),
                    &SessionKey::new(),
                    desired,
                )),
                ..SyncRequest::default()
            },
        );
        let offer = sync(&mut directory, controlled, host(false, Vec::new()))
            .offers
            .remove(0);
        if vip {
            assert_eq!(offer.bitrate_kbps, 41_666);
            assert_eq!(offer.initial_bitrate_kbps, Some(41_666));
        } else {
            assert_eq!(offer.bitrate_kbps, 30_000);
            assert_eq!(offer.initial_bitrate_kbps, Some(10_000));
        }
    }
    assert_eq!(directory.reserved("east"), (2, 86_000));
}

#[test]
fn forced_direct_returns_only_confirmed_addresses_and_never_falls_back() {
    let mut directory = directory(vec![], vec![]);
    let ctl = token(&mut directory, 1);
    let pc = token(&mut directory, 1);
    let peer = token(&mut directory, 1);
    let a: SocketAddrV4 = "192.168.1.10:9000".parse().unwrap();
    let b: SocketAddrV4 = "203.0.113.10:9100".parse().unwrap();
    let on_host = |reports| SyncRequest {
        direct_addresses: vec![a, b],
        ..host(false, reports)
    };
    sync(&mut directory, &pc, host(false, vec![]));
    let id = sync(&mut directory, &ctl, SyncRequest::default())
        .devices
        .remove(0)
        .id;
    let connect = || SyncRequest {
        connect_to: Some(ConnectRequest {
            connection_method: ConnectionMethod::Direct,
            ..request(id.clone(), &SessionKey::new(), 20_000)
        }),
        ..Default::default()
    };
    let reply = sync(&mut directory, &ctl, connect());
    assert!(
        matches!(reply.outgoing, Some(Outgoing::Failed { message }) if message.contains("直连地址"))
    );
    for reachable in [vec![], vec![b, "203.0.113.222:1234".parse().unwrap()]] {
        sync(&mut directory, &pc, on_host(vec![]));
        sync(&mut directory, &ctl, connect());
        let offer = sync(&mut directory, &pc, on_host(vec![])).offers.remove(0);
        let report = |phase| Report {
            offer_id: offer.id.clone(),
            phase,
            public_key: Some(SessionKey::new().public_key()),
        };
        sync(&mut directory, &pc, on_host(vec![report(Phase::Ready)]));
        let checks = || SyncRequest {
            direct_checks: BTreeMap::from([(offer.id.clone(), reachable.clone())]),
            ..Default::default()
        };
        sync(&mut directory, &peer, checks());
        let checking = sync(&mut directory, &ctl, SyncRequest::default());
        assert!(
            matches!(checking.outgoing, Some(Outgoing::CheckDirect { addresses, .. }) if addresses == [a,b])
        );
        let reply = sync(&mut directory, &ctl, checks());
        if !reachable.is_empty() {
            let Some(Outgoing::Ready { route }) = reply.outgoing else {
                panic!("expected verified dial")
            };
            assert!(matches!(route.path, Path::Direct {addresses} if addresses == [b]));
            assert_eq!(route.bitrate_kbps, 0);
            let failed = sync(
                &mut directory,
                &ctl,
                SyncRequest {
                    reports: vec![report(Phase::Failed)],
                    ..Default::default()
                },
            );
            assert!(
                matches!(failed.outgoing, Some(Outgoing::Failed {message}) if message.contains("直连失败"))
            );
        } else {
            assert!(
                matches!(reply.outgoing, Some(Outgoing::Failed {message}) if message.contains("直连失败"))
            );
        }
        assert!(directory.links.is_empty());
    }
}

#[test]
fn handover_reserves_best_relay_and_preserves_live_route_until_controller_commits() {
    let east = random_secret();
    let west = random_secret();
    let local = Service::start_with_options(0, Some(east.clone()), 4, true).unwrap();
    let far = Service::start_with_options(0, Some(west.clone()), 4, true).unwrap();
    let mut dir = directory(
        vec![
            node("far", far.port(), west, 100),
            node("local", local.port(), east, 100),
        ],
        vec![],
    );
    let ctl = token(&mut dir, 1);
    let pc = token(&mut dir, 1);
    let other = token(&mut dir, 1);
    sync(&mut dir, &pc, host(true, vec![]));
    let target = sync(&mut dir, &ctl, SyncRequest::default())
        .devices
        .remove(0)
        .id;
    let poll = || SyncRequest {
        multi_session: true,
        latency: BTreeMap::from([("local".into(), Some(5)), ("far".into(), Some(90))]),
        ..Default::default()
    };
    let report = |id: &str, phase| Report {
        offer_id: id.into(),
        phase,
        public_key: Some(SessionKey::new().public_key()),
    };
    let start = sync(
        &mut dir,
        &ctl,
        SyncRequest {
            connect_many: vec![request(target.clone(), &SessionKey::new(), 10_000)],
            ..poll()
        },
    );
    assert!(start.supports_route_switch);
    let original = sync(&mut dir, &pc, host(true, vec![])).offers.remove(0).id;
    sync(
        &mut dir,
        &pc,
        host(true, vec![report(&original, Phase::Ready)]),
    );
    sync(&mut dir, &ctl, poll());
    sync(
        &mut dir,
        &pc,
        host(true, vec![report(&original, Phase::Active)]),
    );
    let proposal = ConnectRequest {
        connection_method: ConnectionMethod::Relay,
        ..request(target.clone(), &SessionKey::new(), 10_000)
    };
    let propose = || SyncRequest {
        route_switches: BTreeMap::from([(original.clone(), proposal.clone())]),
        ..poll()
    };
    let slot = switch_slot(&original);
    let unauthorized = sync(&mut dir, &other, propose());
    assert!(matches!(
        unauthorized.outgoing_many[&slot],
        Outgoing::Failed { .. }
    ));
    // Simulate allocation failure and a lost reply; neither retires the live connection.
    let failed = || SyncRequest {
        latency: BTreeMap::from([("local".into(), None), ("far".into(), None)]),
        ..propose()
    };
    for _ in 0..2 {
        let reply = sync(&mut dir, &ctl, failed());
        assert!(
            matches!(&reply.outgoing_many[&slot], Outgoing::Failed {message} if message.contains("中继"))
        );
        assert!(matches!(&reply.outgoing_many[&target], Outgoing::Active {id} if id == &original));
    }
    sync(&mut dir, &ctl, poll());
    for cancel in [true, false] {
        sync(&mut dir, &ctl, propose());
        sync(&mut dir, &ctl, propose());
        let offers = sync(&mut dir, &pc, host(true, vec![])).offers;
        assert_eq!(offers.len(), 2);
        let candidate = offers.iter().find(|o| o.id != original).unwrap();
        assert_eq!(candidate.path.node_id(), "local");
        assert!(candidate.bitrate_kbps >= 10_000);
        assert_eq!(dir.reserved("local").0, 1);
        sync(
            &mut dir,
            &pc,
            host(true, vec![report(&candidate.id, Phase::Ready)]),
        );
        let reply = sync(&mut dir, &ctl, propose());
        assert!(
            matches!(&reply.outgoing_many[&slot], Outgoing::Ready {route} if route.id == candidate.id)
        );
        sync(
            &mut dir,
            &pc,
            host(true, vec![report(&candidate.id, Phase::Active)]),
        );
        if cancel {
            let reply = sync(&mut dir, &ctl, poll());
            assert!(
                matches!(&reply.outgoing_many[&target], Outgoing::Active {id} if id == &original)
            );
            assert_eq!(dir.reserved("local").0, 0);
        } else {
            for _ in 0..2 {
                let reply = sync(
                    &mut dir,
                    &ctl,
                    SyncRequest {
                        reports: vec![report(&candidate.id, Phase::Active)],
                        ..poll()
                    },
                );
                assert_eq!(reply.outgoing_many.len(), 1);
                assert!(
                    matches!(&reply.outgoing_many[&target], Outgoing::Active {id} if id == &candidate.id)
                );
            }
        }
        if !cancel {
            assert!(dir
                .links
                .iter()
                .any(|l| l.offer.id == original && l.state == State::Retiring));
            sync(
                &mut dir,
                &pc,
                host(true, vec![report(&original, Phase::Finished)]),
            );
        }
        assert_eq!(dir.links.len(), 1);
    }
}

#[test]
fn missing_method_uses_auto_and_legacy_relay_only_still_skips_direct() {
    let mut dir = directory(vec![], vec![]);
    let ctl = token(&mut dir, 1);
    let pc = token(&mut dir, 1);
    sync(&mut dir, &pc, host(true, vec![]));
    let target = sync(&mut dir, &ctl, SyncRequest::default())
        .devices
        .remove(0)
        .id;
    let mut wire = serde_json::to_value(request(target, &SessionKey::new(), 10_000)).unwrap();
    assert!(wire.get("connection_method").is_none());
    wire["relay_only"] = true.into();
    let legacy: ConnectRequest = serde_json::from_value(wire).unwrap();
    assert_eq!(legacy.connection_method, ConnectionMethod::Auto);
    let reply = sync(
        &mut dir,
        &ctl,
        SyncRequest {
            connect_to: Some(legacy),
            ..Default::default()
        },
    );
    assert!(matches!(reply.outgoing, Some(Outgoing::Failed {message}) if message.contains("中继")));
}
