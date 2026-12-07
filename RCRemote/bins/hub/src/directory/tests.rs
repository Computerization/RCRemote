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
    let mut node = available_node(id, egress_mbps);
    node.config.public.address = address;
    node.root_key = key;
    node.health = Some(health);
    node
}

fn available_node(id: &str, egress_mbps: u32) -> Node {
    Node {
        config: NodeConfig {
            public: RelayNode {
                id: id.into(),
                address: format!("{id}.example.org:9100"),
                region: id.into(),
                country: "CN".into(),
                city: if id == "east" { "Shanghai" } else { "Beijing" }.into(),
                display: Default::default(),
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
        root_key: random_secret(),
        health: Some(rcremote::relay::ManagedHealth {
            capacity: 4,
            active: 0,
            waiting: 0,
            version: rcremote::VERSION_STR.into(),
        }),
    }
}

#[test]
fn relay_display_is_optional_in_config_and_on_the_wire() {
    use serde_json::{json, to_value};

    let mut config = json!({
        "id": "shanghai-1",
        "address": "relay.example.org:9100",
        "region": "CN-EAST",
        "country": "CN",
        "city": "上海",
        "capacity": 4,
        "ingress_mbps": 100,
        "egress_mbps": 100,
        "key_file": "unused",
    });
    let legacy = serde_json::from_value::<NodeConfig>(config.clone()).unwrap();
    assert_eq!(legacy.public.display, Default::default());
    let mut wire = to_value(legacy.public).unwrap();
    assert!(wire.get("display").is_none());
    assert_eq!(
        serde_json::from_value::<RelayNode>(wire.clone()).unwrap().display,
        Default::default()
    );

    let display = json!({
        "name_zh": "上海专线",
        "name_en": "Shanghai Private Link",
        "city_en": "Shanghai",
        "sequence": 2,
        "large_region": "EAST-ASIA",
    });
    config["display"] = display.clone();
    let configured = serde_json::from_value::<NodeConfig>(config.clone()).unwrap();
    assert_eq!(configured.public.display.sequence.unwrap().get(), 2);
    wire["display"] = display;
    assert_eq!(to_value(&configured.public).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<RelayNode>(wire).unwrap().display,
        configured.public.display
    );

    config["display"]["sequence"] = json!(0);
    assert!(serde_json::from_value::<NodeConfig>(config).is_err());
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
        .unwrap()
}

fn request(target: String, keys: &SessionKey, bitrate_kbps: u32) -> ConnectRequest {
    ConnectRequest {
        target,
        public_key: keys.public_key(),
        bitrate_kbps,
        relay_only: false,
        connection_method: ConnectionMethod::Auto,
        relay_node: None,
    }
}

fn manual_relay(target: &str, id: &str, bitrate_kbps: u32) -> ConnectRequest {
    ConnectRequest {
        connection_method: ConnectionMethod::Relay,
        relay_node: Some(id.into()),
        ..request(target.into(), &SessionKey::new(), bitrate_kbps)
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

fn enroll_host(directory: &mut Directory, account: u64, direct: bool) -> (String, String) {
    let token = token(directory, account);
    sync(directory, &token, host(direct, Vec::new()));
    let id = directory
        .store
        .user(&token_hash(&token))
        .unwrap()
        .unwrap()
        .id;
    (token, id)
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
        vec![node("east", relay.port(), key, 27)],
        vec![AccessRule {
            controller: 42,
            host_owner: 7,
            controller_device: None,
            host_device: None,
        }],
    );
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
    directory.relay_policy.scheduling.allow_reduced_bitrate = true;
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
    assert_eq!(offer.bitrate_kbps, 3_760);
    assert_eq!(offer.initial_bitrate_kbps, Some(3_760));
    assert_eq!(offer.media_policy.unwrap().max_frame_age_ms, 150);
    assert_eq!(directory.reserved("east"), (1, 4_700));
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
fn relay_presets_and_reservations_enforce_member_vip_and_unique_owner_limits() {
    for (account, limit, unlimited, allowed, too_high, default_rate) in [
        (42, 30_000, false, 30_000, Some(30_001), 30_000),
        (7, 100_000, false, 100_000, Some(100_001), 100_000),
        (1, 341_250, true, 160_000, None, 125_000),
    ] {
        let mut east = available_node("east", 250);
        east.config.ingress_mbps = 250;
        let mut directory = directory(vec![east], Vec::new());
        // Old configurations with higher values still clamp ordinary members.
        directory.max_session_kbps = 100_000;
        directory.relay_policy.accounts.vip_github_users.extend([1, 7]);
        directory.relay_policy.accounts.owner_github_user = Some(1);
        directory.relay_policy.scheduling.unlimited_share_percent = 60;
        let controller = token(&mut directory, account);
        let (controlled, target) = enroll_host(&mut directory, account, false);
        let reply = sync(&mut directory, &controller, SyncRequest::default());
        let rates = reply.relay_presets.unwrap();
        assert_eq!(rates.presets_kbps.contains(&100_000), account != 42);
        assert_eq!(rates.allow_unlimited, unlimited);
        assert_eq!(rates.custom_max_kbps, Some(limit));
        let requests = [(10_001, Some(10_001)), (allowed, Some(allowed)), (0, Some(default_rate))]
            .into_iter()
            .chain(too_high.map(|desired| (desired, None)));
        for (desired, media) in requests {
            let reply = sync(
                &mut directory,
                &controller,
                SyncRequest {
                    connect_to: Some(manual_relay(&target, "east", desired)),
                    cancel: true,
                    ..SyncRequest::default()
                },
            );
            let Some(media) = media else {
                assert!(
                    matches!(reply.outgoing, Some(Outgoing::Failed { message }) if message.contains(&format!("超出当前账号的中继码率上限 {}", mbps(limit))))
                );
                assert_eq!(directory.reserved("east"), (0, 0));
                continue;
            };
            let wire = (u64::from(media) * 12).div_ceil(1000) * 100;
            assert!(matches!(reply.outgoing, Some(Outgoing::Waiting)));
            let offer = sync(&mut directory, &controlled, host(false, Vec::new()))
                .offers
                .remove(0);
            assert_eq!(offer.bitrate_kbps, media);
            assert_eq!(offer.initial_bitrate_kbps, Some(media));
            assert_eq!(directory.reserved("east"), (1, wire));
            let Path::Relay { room, .. } = offer.path else {
                panic!("expected relay token");
            };
            assert_eq!(u64::from_str_radix(&room[8..11], 16).unwrap() * 100, wire);
        }
    }
}

#[test]
fn old_scheduling_config_loads_and_reduction_is_opt_in() {
    let default: RelayPolicy = serde_json::from_str("{}").unwrap();
    assert!(!default.scheduling.allow_reduced_bitrate);
    assert_eq!(default.scheduling.admission_limit_kbps(128_000), 121_600);
    assert!(default
        .scheduling
        .grant(Some(10_000), 30_000, 100_000, 11_900)
        .is_err());

    let legacy: RelayPolicy = serde_json::from_str(
        r#"{"scheduling":{"admission_percent":92,"live_bitrate_floor_kbps":30000,"allow_reduced_bitrate":true}}"#,
    )
    .unwrap();
    legacy.validate(30_000).unwrap();
    assert!(legacy.scheduling.allow_reduced_bitrate);
    assert_eq!(legacy.scheduling.admission_limit_kbps(100_000), 92_000);
    let exact = legacy
        .scheduling
        .grant(Some(10_000), 30_000, 100_000, 90_000)
        .unwrap();
    assert_eq!((exact.media_kbps, exact.reserved_kbps), (10_000, 12_000));
    let reduced = legacy
        .scheduling
        .grant(Some(10_000), 30_000, 100_000, 11_900)
        .unwrap();
    assert_eq!((reduced.media_kbps, reduced.reserved_kbps), (9_916, 11_900));
}

#[test]
fn reservations_can_reach_the_bandwidth_ceiling_and_disconnect_reopens_admission() {
    let mut east = available_node("east", 100);
    east.config.ingress_mbps = 40;
    let mut dir = directory(vec![east], vec![]);
    let ctl = token(&mut dir, 1);
    let (_, first) = enroll_host(&mut dir, 1, false);
    let (_, crossing) = enroll_host(&mut dir, 1, false);
    let (filling_host, filling) = enroll_host(&mut dir, 1, false);
    let (_, blocked) = enroll_host(&mut dir, 1, false);
    let connect = |connect_many| SyncRequest {
        multi_session: true,
        connect_many,
        ..Default::default()
    };

    let initial = sync(
        &mut dir,
        &ctl,
        connect(vec![manual_relay(&first, "east", 20_000)]),
    );
    let load = &initial.relay_loads.as_ref().unwrap()["east"];
    assert_eq!(load.percent, 60);
    assert!(load.online && load.accepting);
    let full = sync(
        &mut dir,
        &ctl,
        connect(vec![
            manual_relay(&crossing, "east", 11_667),
            manual_relay(&filling, "east", 11_666),
            manual_relay(&blocked, "east", 500),
        ]),
    );
    let load = &full.relay_loads.as_ref().unwrap()["east"];
    assert_eq!(load.percent, 95);
    assert!(load.online && !load.accepting);
    assert!(matches!(
        &full.outgoing_many[&crossing],
        Outgoing::Failed { message } if message.contains("请求码率 11.667 Mbps，计入余量至少需预留 14.1 Mbps，当前可预留 14 Mbps")
    ));
    assert!(matches!(full.outgoing_many[&filling], Outgoing::Waiting));
    assert!(matches!(
        &full.outgoing_many[&blocked],
        Outgoing::Failed { message } if message.contains("请求码率 0.5 Mbps，计入余量至少需预留 0.6 Mbps，当前可预留 0 Mbps")
    ));
    let status = serde_json::to_value(&dir.node_status()[0]).unwrap();
    assert_eq!(status["percent"], load.percent);
    assert_eq!(status["accepting"], load.accepting);
    assert_eq!(status["bandwidth_kbps"], 40_000);
    assert_eq!(status["admission_limit_kbps"], 38_000);
    assert_eq!(status["reserved_kbps"], 38_000);
    assert_eq!(status["occupied_rooms"], 2);

    let offer = sync(&mut dir, &filling_host, host(false, vec![]))
        .offers
        .remove(0);
    let refilled = sync(
        &mut dir,
        &ctl,
        SyncRequest {
            reports: vec![Report {
                offer_id: offer.id,
                phase: Phase::Finished,
                public_key: None,
            }],
            ..connect(vec![manual_relay(&blocked, "east", 500)])
        },
    );
    assert!(matches!(refilled.outgoing_many[&first], Outgoing::Waiting));
    assert!(!refilled.outgoing_many.contains_key(&filling));
    assert!(matches!(
        refilled.outgoing_many[&blocked],
        Outgoing::Waiting
    ));
    assert!(refilled.relay_loads.unwrap()["east"].accepting);
    assert_eq!(dir.reserved("east"), (2, 24_600));
}

#[test]
fn manual_seoul_admission_reports_request_and_budget_at_zero_load() {
    let mut seoul = available_node("seoul", 128);
    seoul.config.ingress_mbps = 128;
    let mut east = available_node("east", 160);
    east.config.ingress_mbps = 160;
    let mut dir = directory(vec![seoul, east], vec![]);
    dir.relay_policy.accounts.owner_github_user = Some(1);
    let ctl = token(&mut dir, 1);
    let (_, target) = enroll_host(&mut dir, 1, false);
    let connect = |bitrate_kbps| SyncRequest {
        multi_session: true,
        connect_many: vec![manual_relay(&target, "seoul", bitrate_kbps)],
        ..Default::default()
    };

    let reply = sync(&mut dir, &ctl, connect(102_000));
    let load = &reply.relay_loads.as_ref().unwrap()["seoul"];
    assert_eq!(load.percent, 0);
    assert!(load.online && load.accepting);
    assert!(matches!(
        &reply.outgoing_many[&target],
        Outgoing::Failed { message }
            if message == "选定的中继节点带宽不足（请求码率 102 Mbps，计入余量至少需预留 122.4 Mbps，当前可预留 121.6 Mbps，最高可用码率 101.333 Mbps）"
    ));
    assert!(dir.links.is_empty());

    let reply = sync(&mut dir, &ctl, connect(100_000));
    assert!(matches!(reply.outgoing_many[&target], Outgoing::Waiting));
    assert_eq!(dir.reserved("seoul"), (1, 120_000));
}

#[test]
fn visible_telemetry_and_admission_use_health_and_room_capacity() {
    let mut offline = available_node("offline", 100);
    offline.health = None;
    let mut room_full = available_node("full", 100);
    let health = room_full.health.as_mut().unwrap();
    health.capacity = 2;
    health.active = 1;
    health.waiting = 1;
    let mut disabled = available_node("disabled", 100);
    disabled.config.enabled = false;
    let mut dir = directory(
        vec![offline, room_full, disabled, available_node("east", 100)],
        vec![],
    );
    let ctl = token(&mut dir, 1);
    let (_, target) = enroll_host(&mut dir, 1, true);
    let reply = sync(&mut dir, &ctl, SyncRequest::default());
    assert_eq!(
        reply
            .relays
            .iter()
            .map(|node| node.id.as_str())
            .collect::<Vec<_>>(),
        ["offline", "full", "east"]
    );
    let loads = reply.relay_loads.unwrap();
    assert_eq!(loads.len(), reply.relays.len());
    assert!(!loads.contains_key("disabled"));
    for (node, online, accepting) in [
        ("offline", false, false),
        ("full", true, false),
        ("east", true, true),
    ] {
        assert_eq!(loads[node].percent, 0);
        assert_eq!(loads[node].online, online);
        assert_eq!(loads[node].accepting, accepting);
    }
    let statuses = serde_json::to_value(dir.node_status()).unwrap();
    assert_eq!(statuses[1]["effective_room_capacity"], 2);
    assert_eq!(statuses[1]["occupied_rooms"], 2);
    assert_eq!(statuses[1]["online"], true);
    assert_eq!(statuses[1]["accepting"], false);
    assert_eq!(statuses[2]["enabled"], false);
    assert_eq!(statuses[2]["accepting"], false);

    for (node, reason) in [
        ("offline", "在 Hub 中离线（暂无有效的健康探测结果）"),
        ("full", "会话数已满（已占用 2，容量 2）"),
        ("disabled", "已停用"),
        ("unknown", "中继目录中找不到选定的中继节点"),
    ] {
        let response = sync(
            &mut dir,
            &ctl,
            SyncRequest {
                connect_to: Some(manual_relay(&target, node, 10_000)),
                ..Default::default()
            },
        );
        assert!(
            matches!(response.outgoing, Some(Outgoing::Failed { message }) if message.contains(reason))
        );
        assert!(dir.links.is_empty());
    }
}

#[tokio::test]
async fn node_status_tracks_authenticated_relay_probes_and_hides_stale_samples() {
    let key = random_secret();
    let service = Service::start_with_options(0, Some(key.clone()), 7, true).unwrap();
    let address = format!("127.0.0.1:{}", service.port());
    let mut disabled = available_node("authenticated", 100);
    disabled.config.enabled = false;
    disabled.config.probe_address = Some(address.clone());
    disabled.health = None;
    disabled.root_key = key;
    let mut wrong_key = available_node("unauthenticated", 100);
    wrong_key.config.probe_address = Some(address.clone());
    wrong_key.health = None;
    let dir = std::sync::Arc::new(std::sync::Mutex::new(directory(
        vec![disabled, wrong_key],
        vec![],
    )));

    let initial = serde_json::to_value(dir.lock().unwrap().node_status()).unwrap();
    assert_eq!(initial[0]["probe"]["state"], "checking");
    assert_eq!(initial[0]["healthy"], false);
    assert!(initial[0]["probe"]["last_checked_at"].is_null());
    crate::relay_probes::start(&dir);
    let status = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let status = serde_json::to_value(dir.lock().unwrap().node_status()).unwrap();
            if status[0]["probe"]["state"] != "checking" && status[1]["probe"]["state"] != "checking"
            {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(status[0]["healthy"], true);
    assert_eq!(status[0]["online"], true);
    assert_eq!(status[0]["enabled"], false);
    assert_eq!(status[0]["accepting"], false);
    assert_eq!(status[0]["version"], rcremote::VERSION_STR);
    assert_eq!(status[0]["node_capacity"], 7);
    assert_eq!(status[0]["node_active"], 0);
    assert_eq!(status[0]["node_waiting"], 0);
    assert_eq!(status[0]["probe"]["state"], "online");
    assert_eq!(status[0]["probe"]["address"], address);
    assert!(status[0]["probe"]["rtt_ms"].is_number());
    assert!(status[0]["probe"]["last_response_at"].is_number());
    assert_eq!(status[1]["probe"]["state"], "offline");
    assert_eq!(status[1]["probe"]["window"]["responses"], 0);
    assert!(status[1]["probe"]["rtt_ms"].is_null());
    assert!(status[1]["probe"]["last_response_at"].is_null());
    assert!(status[1]["version"].is_null());
    assert!(status[1]["node_capacity"].is_null());

    let dir = dir.lock().unwrap();
    let stale_now = Instant::now() + Duration::from_secs(15);
    let stale = serde_json::to_value(dir.node_status_at(stale_now)).unwrap();
    assert_eq!(stale[0]["probe"]["state"], "stale");
    assert_eq!(stale[0]["healthy"], false);
    assert_eq!(stale[0]["online"], false);
    assert_eq!(stale[0]["accepting"], false);
    assert!(stale[0]["probe"]["rtt_ms"].is_null());
    assert!(stale[0]["node_capacity"].is_null());
    assert!(stale[0]["version"].is_null());
    assert_eq!(
        stale[0]["probe"]["last_response_at"],
        status[0]["probe"]["last_response_at"]
    );
}

#[test]
fn manual_admission_reports_which_endpoints_failed_the_probe() {
    let mut dir = directory(vec![available_node("seoul", 128)], vec![]);
    let ctl = token(&mut dir, 1);
    let (pc, target) = enroll_host(&mut dir, 1, false);
    for (controller_failed, host_failed, endpoints) in [
        (true, false, "主控端"),
        (false, true, "被控端"),
        (true, true, "主控端和被控端"),
    ] {
        let latency = |failed: bool| failed.then(|| ("seoul".into(), None)).into_iter().collect();
        sync(
            &mut dir,
            &pc,
            SyncRequest {
                latency: latency(host_failed),
                ..host(false, vec![])
            },
        );
        let reply = sync(
            &mut dir,
            &ctl,
            SyncRequest {
                latency: latency(controller_failed),
                connect_to: Some(manual_relay(&target, "seoul", 10_000)),
                ..Default::default()
            },
        );
        let reason = format!("未通过{endpoints}最近上报的可达性探测");
        assert!(matches!(
            reply.outgoing,
            Some(Outgoing::Failed { message }) if message.contains(&reason)
        ));
        assert!(dir.links.is_empty());
    }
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
fn manual_first_connection_bypasses_direct_and_ranking_and_cannot_fall_back() {
    let mut dir = directory(
        vec![available_node("east", 100), available_node("north", 100)],
        vec![],
    );
    let ctl = token(&mut dir, 1);
    let (pc, target) = enroll_host(&mut dir, 1, true);
    let manual = manual_relay(&target, "north", 10_000);
    let connect = |request| SyncRequest {
        multi_session: true,
        latency: BTreeMap::from([("east".into(), Some(3)), ("north".into(), Some(90))]),
        connect_many: vec![request],
        ..Default::default()
    };
    for connection_method in [ConnectionMethod::Auto, ConnectionMethod::Direct] {
        let invalid = ConnectRequest {
            connection_method,
            ..manual.clone()
        };
        let reply = sync(&mut dir, &ctl, connect(invalid));
        assert!(
            matches!(&reply.outgoing_many[&target], Outgoing::Failed { message } if message.contains("连接方式"))
        );
        assert!(dir.links.is_empty());
    }
    sync(&mut dir, &ctl, connect(manual.clone()));
    let offer = sync(&mut dir, &pc, host(true, vec![])).offers.remove(0);
    assert_eq!(offer.path.node_id(), "north");
    let reply = sync(
        &mut dir,
        &pc,
        host(
            true,
            vec![Report {
                offer_id: offer.id,
                phase: Phase::Failed,
                public_key: None,
            }],
        ),
    );
    assert!(reply.offers.is_empty());
    let reply = sync(&mut dir, &ctl, connect(manual.clone()));
    assert!(
        matches!(&reply.outgoing_many[&target], Outgoing::Failed { message } if message.contains("选定的中继"))
    );
    assert_eq!(dir.reserved("north"), (0, 0));
    assert_eq!(dir.reserved("east"), (0, 0));

    let different_node = ConnectRequest {
        relay_node: Some("east".into()),
        ..manual
    };
    let reply = sync(&mut dir, &ctl, connect(different_node));
    assert!(matches!(reply.outgoing_many[&target], Outgoing::Waiting));
    assert_eq!(dir.reserved("east"), (1, 12_000));
}

#[test]
fn handover_preserves_the_old_relay_and_honors_a_selected_node_until_commit() {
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
            connect_many: vec![manual_relay(&target, "local", 10_000)],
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
    let auto_relay = ConnectRequest {
        connection_method: ConnectionMethod::Relay,
        ..request(target.clone(), &SessionKey::new(), 10_000)
    };
    let manual = ConnectRequest {
        relay_node: Some("far".into()),
        ..auto_relay.clone()
    };
    let propose = |proposal: &ConnectRequest| SyncRequest {
        route_switches: BTreeMap::from([(original.clone(), proposal.clone())]),
        ..poll()
    };
    let slot = switch_slot(&original);
    let unauthorized = sync(&mut dir, &other, propose(&manual));
    assert!(matches!(
        unauthorized.outgoing_many[&slot],
        Outgoing::Failed { .. }
    ));
    // Simulate allocation failure and a lost reply; neither retires the live connection.
    let failed = || SyncRequest {
        latency: BTreeMap::from([("local".into(), Some(5)), ("far".into(), None)]),
        ..propose(&manual)
    };
    for _ in 0..2 {
        let reply = sync(&mut dir, &ctl, failed());
        assert!(
            matches!(&reply.outgoing_many[&slot], Outgoing::Failed {message} if message.contains("未通过主控端最近上报的可达性探测"))
        );
        assert!(matches!(&reply.outgoing_many[&target], Outgoing::Active {id} if id == &original));
        assert_eq!(dir.reserved("local"), (1, 12_000));
        assert_eq!(dir.reserved("far"), (0, 0));
    }
    for expire in [false, true] {
        let proposal = manual_relay(&target, "far", 10_000);
        sync(&mut dir, &ctl, propose(&proposal));
        let candidate = sync(&mut dir, &pc, host(true, vec![]))
            .offers
            .into_iter()
            .find(|offer| offer.id != original)
            .unwrap();
        sync(
            &mut dir,
            &pc,
            host(true, vec![report(&candidate.id, Phase::Ready)]),
        );
        sync(&mut dir, &ctl, propose(&proposal));
        sync(
            &mut dir,
            &pc,
            host(true, vec![report(&candidate.id, Phase::Active)]),
        );
        assert_eq!(dir.reserved("far"), (1, 12_000));
        if expire {
            let pending = dir
                .links
                .iter_mut()
                .find(|link| link.offer.id == candidate.id)
                .unwrap();
            pending.deadline = Instant::now();
        } else {
            sync(
                &mut dir,
                &pc,
                host(true, vec![report(&candidate.id, Phase::Failed)]),
            );
        }
        let reply = sync(&mut dir, &ctl, propose(&proposal));
        assert!(
            matches!(&reply.outgoing_many[&slot], Outgoing::Failed { message } if message.contains("选定的中继"))
        );
        assert!(
            matches!(&reply.outgoing_many[&target], Outgoing::Active { id } if id == &original)
        );
        assert_eq!(dir.reserved("local"), (1, 12_000));
        assert_eq!(dir.reserved("far"), (0, 0));
    }
    for (cancel, proposal, node) in [(true, &auto_relay, "local"), (false, &manual, "far")] {
        sync(&mut dir, &ctl, propose(proposal));
        sync(&mut dir, &ctl, propose(proposal));
        let offers = sync(&mut dir, &pc, host(true, vec![])).offers;
        assert_eq!(offers.len(), 2);
        let candidate = offers.iter().find(|o| o.id != original).unwrap();
        assert_eq!(candidate.path.node_id(), node);
        assert_eq!(candidate.bitrate_kbps, 10_000);
        assert_eq!(dir.reserved("local"), (if cancel { 2 } else { 1 }, 12_000));
        assert_eq!(
            dir.reserved("far"),
            if cancel { (0, 0) } else { (1, 12_000) }
        );
        sync(
            &mut dir,
            &pc,
            host(true, vec![report(&candidate.id, Phase::Ready)]),
        );
        let reply = sync(&mut dir, &ctl, propose(proposal));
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
            assert_eq!(dir.reserved("local"), (1, 12_000));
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
            assert_eq!(dir.reserved("local"), (1, 12_000));
            sync(
                &mut dir,
                &pc,
                host(true, vec![report(&original, Phase::Finished)]),
            );
            assert_eq!(dir.reserved("local"), (0, 0));
            assert_eq!(dir.reserved("far"), (1, 12_000));
        }
        assert_eq!(dir.links.len(), 1);
    }
}

#[test]
fn same_node_handover_shares_bandwidth_but_not_room_slots() {
    let mut shanghai = available_node("east", 200);
    shanghai.config.ingress_mbps = 200;
    let mut dir = directory(vec![shanghai], vec![]);
    dir.relay_policy.accounts.owner_github_user = Some(1);
    dir.relay_policy.scheduling.admission_percent = 95;
    dir.relay_policy.scheduling.headroom_percent = 20;
    let ctl = token(&mut dir, 1);
    let (pc, target) = enroll_host(&mut dir, 1, false);
    let (_, other_target) = enroll_host(&mut dir, 1, false);
    let poll = || SyncRequest {
        multi_session: true,
        ..Default::default()
    };
    let report = |id: &str, phase| Report {
        offer_id: id.into(),
        phase,
        public_key: (phase == Phase::Ready).then(|| SessionKey::new().public_key()),
    };
    let host_report = |id: &str, phase| host(false, vec![report(id, phase)]);

    sync(
        &mut dir,
        &ctl,
        SyncRequest {
            connect_many: vec![manual_relay(&target, "east", 100_000)],
            ..poll()
        },
    );
    let original = sync(&mut dir, &pc, host(false, vec![])).offers.remove(0).id;
    sync(&mut dir, &pc, host_report(&original, Phase::Ready));
    sync(&mut dir, &ctl, poll());
    sync(&mut dir, &pc, host_report(&original, Phase::Active));
    assert_eq!(dir.reserved("east"), (1, 120_000));
    let slot = switch_slot(&original);

    for (bitrate, reserved, phase) in [
        (150_000, 180_000, None),
        (80_000, 120_000, None),
        (150_000, 180_000, Some(Phase::Failed)),
        (150_000, 180_000, Some(Phase::Active)),
    ] {
        let proposal = manual_relay(&target, "east", bitrate);
        let propose = || SyncRequest {
            route_switches: BTreeMap::from([(original.clone(), proposal.clone())]),
            ..poll()
        };
        let reply = sync(&mut dir, &ctl, propose());
        assert!(matches!(
            reply.outgoing_many.get(&slot),
            Some(Outgoing::Waiting)
        ));
        assert_eq!(dir.reserved("east"), (2, reserved));
        let candidate = sync(&mut dir, &pc, host(false, vec![]))
            .offers
            .into_iter()
            .find(|offer| offer.id != original)
            .unwrap();
        assert_eq!(candidate.bitrate_kbps, bitrate);

        if phase == Some(Phase::Active) {
            // A different device pair can use only the remaining 10 Mbps of wire bandwidth.
            for (requested, fits) in [(8_334, false), (8_333, true)] {
                let reply = sync(
                    &mut dir,
                    &ctl,
                    SyncRequest {
                        connect_many: vec![manual_relay(&other_target, "east", requested)],
                        ..propose()
                    },
                );
                let outgoing = &reply.outgoing_many[&other_target];
                if fits {
                    assert!(matches!(outgoing, Outgoing::Waiting));
                    assert_eq!(dir.reserved("east"), (3, 190_000));
                    let load = &reply.relay_loads.unwrap()["east"];
                    assert_eq!(load.percent, 95);
                    assert!(!load.accepting);
                } else {
                    assert!(
                        matches!(outgoing, Outgoing::Failed { message } if message.contains("当前可预留 10 Mbps"))
                    );
                    assert_eq!(dir.reserved("east"), (2, 180_000));
                }
            }
            sync(&mut dir, &pc, host_report(&candidate.id, Phase::Ready));
            let ready = sync(
                &mut dir,
                &ctl,
                SyncRequest {
                    cancel_targets: vec![other_target.clone()],
                    ..propose()
                },
            );
            assert!(
                matches!(&ready.outgoing_many[&slot], Outgoing::Ready { route } if route.id == candidate.id)
            );
            sync(&mut dir, &pc, host_report(&candidate.id, Phase::Active));
            let committed = sync(
                &mut dir,
                &ctl,
                SyncRequest {
                    reports: vec![report(&candidate.id, Phase::Active)],
                    ..poll()
                },
            );
            assert!(
                matches!(&committed.outgoing_many[&target], Outgoing::Active { id } if id == &candidate.id)
            );
            assert_eq!(dir.reserved("east"), (2, 180_000));
            sync(&mut dir, &pc, host_report(&original, Phase::Finished));
            assert_eq!(dir.reserved("east"), (1, 180_000));
        } else {
            if phase == Some(Phase::Failed) {
                sync(&mut dir, &pc, host_report(&candidate.id, Phase::Failed));
                let rejected = sync(&mut dir, &ctl, propose());
                assert!(matches!(
                    rejected.outgoing_many[&slot],
                    Outgoing::Failed { .. }
                ));
                assert_eq!(dir.reserved("east"), (1, 120_000));
            }
            let rolled_back = sync(&mut dir, &ctl, poll());
            assert!(
                matches!(&rolled_back.outgoing_many[&target], Outgoing::Active { id } if id == &original)
            );
            assert_eq!(dir.reserved("east"), (1, 120_000));
        }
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
