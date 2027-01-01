use super::*;

#[test]
fn leaving_clears_local_credentials_before_the_worker_can_reply() {
    let path = std::env::temp_dir().join(format!("rcr-leave-{}", rcremote::crypto::gen_token()));
    let disk = Arc::new(LocalProfile::new(path.clone()));
    let still_joined = Profile {
        url: "https://hub.example".into(),
        name: "Office PC".into(),
        region: "JP".into(),
        token: Some("previous-credential".into()),
        join_secret: Some("previous-invitation".into()),
        can_host: true,
        github_id: 19,
        ..Profile::default()
    };
    disk.save(&still_joined).unwrap();
    let (tx, rx) = mpsc::channel();
    let (updates_tx, updates_rx) = mpsc::channel();
    let mut agent = Agent::isolated();
    agent.state = State::new(&still_joined, String::new());
    agent.state.administrator = true;
    agent.commands = tx;
    agent.updates = updates_rx;
    agent.local_profile = disk.clone();
    #[cfg(target_os = "macos")]
    agent.mac_host.set_enabled(true);

    agent.logout().unwrap();
    #[cfg(target_os = "macos")]
    assert!(!agent.mac_host.enabled());
    assert!(!agent.state.signed_in && !agent.state.online && !agent.state.administrator);
    assert!(agent.state.settings.url.is_empty());
    assert_eq!(agent.state.settings.name, "Office PC");
    assert_eq!(agent.state.settings.region, "JP");
    assert!(disk.save(&still_joined).is_err());
    let saved = LocalProfile::new(path.clone()).load().unwrap();
    assert!(saved.url.is_empty() && saved.token.is_none() && saved.join_secret.is_none());
    assert!(!saved.can_host);

    updates_tx.send(Update::State(Box::new(State::new(&still_joined, String::new())))).unwrap();
    updates_tx.send(Update::Event(Event::RemoteUpdate("stale".into()))).unwrap();
    assert!(agent.poll().is_empty());
    assert!(!agent.state.signed_in);
    assert!(matches!(rx.try_recv().unwrap(), Command::Logout(profile) if profile.token.is_none()));
    disk.finish_leave();
    updates_tx.send(Update::LeftOrganization).unwrap();
    agent.poll();
    assert!(!agent.awaiting_logout);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn online_logout_notifies_the_old_hub_without_waiting_for_it() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let (mut worker, updates) = worker();
    worker.http = Client::builder().no_proxy().build().unwrap();
    worker.profile.url = format!("http://{}", listener.local_addr().unwrap());
    worker.profile.token = Some("old-session".into());

    worker.command(Command::Logout(Profile::default()));
    assert!(!worker.state.signed_in && worker.profile.token.is_none());
    assert!(updates.try_iter().any(|update| matches!(update, Update::LeftOrganization)));
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut peer = loop {
        match listener.accept() {
            Ok((peer, _)) => break peer,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("Hub did not receive a logout request: {error}"),
        }
    };
    peer.set_nonblocking(false).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut headers = BufReader::new(&peer);
    let mut line = String::new();
    headers.read_line(&mut line).unwrap();
    assert_eq!(line, format!("POST {API}/logout HTTP/1.1\r\n"));
    let mut authenticated = false;
    loop {
        line.clear();
        if headers.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
            break;
        }
        authenticated |= line.trim_end().eq_ignore_ascii_case("authorization: Bearer old-session");
    }
    assert!(authenticated);
    peer.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n").unwrap();
}

fn worker() -> (Worker, Receiver<Update>) {
    let (output, updates) = mpsc::channel();
    let profile = Profile::default();
    let mut state = State::new(&profile, String::new());
    state.online = true;
    let worker = Worker::new(
        Client::new(),
        profile,
        state,
        output,
        Hosting::default(),
        mpsc::channel().0,
        Arc::default(),
    );
    (worker, updates)
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires an unlocked Mac with Screen Recording and Accessibility permissions"]
fn mac_organization_presence_follows_hosting_consent() {
    let (mut worker, _) = worker();
    worker.profile.token = Some("test-token".into());
    worker.refresh_mac_host();
    assert!(!worker.sync_request().can_host);

    worker.profile.can_host = true;
    worker.profile.allow_cross_account = true;
    worker.hosting.lock().unwrap().set_enabled(true);
    worker.refresh_mac_host();
    let advertised = worker.sync_request();
    assert!(advertised.can_host);
    assert!(!advertised.allow_cross_account);

    worker.hosting.lock().unwrap().set_enabled(false);
    worker.refresh_mac_host();
    let withdrawn = worker.sync_request();
    assert!(!withdrawn.can_host);
    assert!(withdrawn.direct_addresses.is_empty());
}

fn update_reply(id: Option<&str>) -> SyncReply {
    serde_json::from_value(serde_json::json!({
        "account": "account",
        "devices": [],
        "relays": [],
        "offers": [],
        "controlled_devices": ["b", "a"],
        "update_devices": ["d", "c"],
        "update_status": {"d": "checking"},
        "update_request": id,
    }))
    .unwrap()
}

#[test]
fn authenticates_and_retries_device_update_commands_in_order() {
    let (mut worker, _) = worker();
    let (commands, received) = mpsc::channel();
    let mut agent = Agent::isolated();
    agent.commands = commands;
    agent.request_update("first".into());
    agent.report_update("request".into(), "checking");
    for _ in 0..2 {
        worker.command(received.recv().unwrap());
    }
    assert!(worker.sync_request().update_target.is_none());
    assert!(worker.sync_request().update_report.is_none());
    assert!(!worker.sync_request().controlled);

    worker.profile.token = Some("test-token".into());
    agent.request_update("first".into());
    agent.request_update("second".into());
    agent.report_update("request".into(), "checking");
    agent.report_update("request".into(), "updated");
    for _ in 0..4 {
        worker.command(received.recv().unwrap());
    }
    for _ in 0..2 {
        let request = worker.sync_request();
        assert_eq!(request.update_target.as_deref(), Some("first"));
        let report = request.update_report.unwrap();
        assert_eq!(
            (report.id.as_str(), report.state.as_str()),
            ("request", "checking")
        );
    }
    worker.apply_device_update_reply(&worker.sync_request(), &mut update_reply(None));
    let request = worker.sync_request();
    assert_eq!(request.update_target.as_deref(), Some("second"));
    assert_eq!(request.update_report.as_ref().unwrap().state, "updated");
    worker.apply_device_update_reply(&request, &mut update_reply(None));
    assert!(worker.sync_request().update_target.is_none());
    assert!(worker.sync_request().update_report.is_none());
}

#[test]
fn exposes_hub_update_fields_and_deduplicates_opaque_requests() {
    let (mut worker, events) = worker();
    worker.profile.token = Some("test-token".into());
    let mut request = worker.sync_request();
    request.accepts_updates = false;
    worker.apply_device_update_reply(&request, &mut update_reply(Some("unsupported")));
    request.accepts_updates = true;
    for id in ["first", "second", "first", ""] {
        worker.apply_device_update_reply(&request, &mut update_reply(Some(id)));
    }
    let ids: Vec<_> = events
        .try_iter()
        .map(|event| match event {
            Update::Event(Event::RemoteUpdate(id)) => id,
            _ => panic!("unexpected update"),
        })
        .collect();
    assert_eq!(ids, ["first", "second"]);
    assert_eq!(worker.state.controlled_devices, ["b", "a"]);
    assert_eq!(worker.state.update_devices, ["d", "c"]);
    assert_eq!(worker.state.update_status["d"], "checking");

    let mut legacy: SyncReply = serde_json::from_str(
        r#"{"account":"account","devices":[],"relays":[],"offers":[]}"#,
    )
    .unwrap();
    worker.apply_device_update_reply(&request, &mut legacy);
    assert!(worker.state.controlled_devices.is_empty());
    assert!(worker.state.update_devices.is_empty());
    assert!(worker.state.update_status.is_empty());
}

#[test]
fn agent_discards_queued_remote_updates_when_sign_in_ends() {
    let (sender, receiver) = mpsc::channel();
    let mut agent = Agent::isolated();
    agent.updates = receiver;
    agent.state.signed_in = true;
    sender
        .send(Update::Event(Event::RemoteUpdate("old".into())))
        .unwrap();
    sender
        .send(Update::State(Box::new(State::new(&Profile::default(), String::new()))))
        .unwrap();
    assert!(agent.poll().is_empty());
    assert!(!agent.state.signed_in);
}

fn connect(worker: &mut Worker, target: &str) {
    worker.command(Command::Connect {
        target: target.into(),
        kbps: 0,
        relay_only: false,
    });
}

fn direct(id: &str) -> Outgoing {
    Outgoing::Ready {
        route: Dial {
            id: id.into(),
            path: Path::Direct {
                addresses: Vec::new(),
            },
            peer_key: SessionKey::new().public_key(),
            bitrate_kbps: 20_000,
        },
    }
}

fn device(host_epoch: Option<&str>) -> Device {
    Device {
        id: "pc".into(),
        host_epoch: host_epoch.map(str::to_owned),
        name: "Test PC".into(),
        can_host: true,
        account: "test".into(),
        version: rcremote::VERSION_STR.into(),
        protocol: rcremote::quic::VERSION,
    }
}

#[test]
fn controller_pins_the_directory_epoch_for_each_connection_request() {
    let (mut worker, _) = worker();
    worker.state.multi_session = true;
    worker.state.devices = vec![device(Some("epoch-a"))];

    connect(&mut worker, "pc");
    let initial = worker.sync_request();
    assert_eq!(initial.connect_many[0].target_epoch.as_deref(), Some("epoch-a"));

    worker.state.devices[0].host_epoch = Some("epoch-b".into());
    let retry = worker.sync_request();
    assert_eq!(retry.connect_many[0].target_epoch.as_deref(), Some("epoch-a"));
    assert_eq!(retry.connect_many[0].public_key, initial.connect_many[0].public_key);

    let route_id = "direct-route";
    worker.sync_routes(
        retry,
        true,
        None,
        BTreeMap::from([("pc".into(), direct(route_id))]),
    );
    worker.sync_routes(
        worker.sync_request(),
        true,
        None,
        BTreeMap::from([("pc".into(), Outgoing::Active { id: route_id.into() })]),
    );
    worker.command(Command::Select {
        target: "pc".into(),
        kbps: 20_000,
        method: ConnectionMethod::Relay,
        relay_only: true,
        relay_node: None,
        purpose: JobPurpose::Switch(Switch {
            current_id: route_id.into(),
            generation: 1,
        }),
    });
    let switch = worker.sync_request();
    assert_eq!(switch.route_switches[route_id].target_epoch.as_deref(), Some("epoch-b"));

    worker.state.devices[0].host_epoch = Some("epoch-c".into());
    let switch_retry = worker.sync_request();
    assert_eq!(
        switch_retry.route_switches[route_id].target_epoch.as_deref(),
        Some("epoch-b"),
    );

    worker.command(Command::Cancel("pc".into()));
    worker.command(Command::Select {
        target: "pc".into(),
        kbps: 20_000,
        method: ConnectionMethod::Auto,
        relay_only: false,
        relay_node: None,
        purpose: JobPurpose::Reconnect,
    });
    let reconnect = worker.sync_request();
    assert_eq!(reconnect.connect_many[0].target_epoch.as_deref(), Some("epoch-c"));
}

#[test]
fn controller_omits_the_epoch_for_legacy_devices() {
    let (mut worker, _) = worker();
    worker.state.multi_session = false;
    worker.state.devices = vec![device(None)];
    connect(&mut worker, "pc");

    let request = serde_json::to_value(worker.sync_request()).unwrap();
    assert!(request["connect_to"].is_object());
    assert!(request["connect_to"].get("target_epoch").is_none());

    worker.state.multi_session = true;
    let request = serde_json::to_value(worker.sync_request()).unwrap();
    assert!(request["connect_many"][0].is_object());
    assert!(request["connect_many"][0].get("target_epoch").is_none());
}

#[test]
fn auto_route_polls_early_for_one_heartbeat_per_offer() {
    let (mut worker, _) = worker();
    worker.state.multi_session = true;
    connect(&mut worker, "pc");

    let waiting = || BTreeMap::from([("pc".into(), Outgoing::Waiting)]);
    let heartbeat = Instant::now() + HEARTBEAT;
    worker.next_sync = heartbeat;
    worker.sync_routes(worker.sync_request(), true, None, waiting());
    let until = worker.jobs["pc"].offer_poll_until.unwrap();
    assert_eq!(
        worker.next_sync,
        until - HEARTBEAT + ROUTE_OFFER_POLL_INTERVAL
    );
    assert!(worker.next_sync < heartbeat);

    let scheduled_sync = Instant::now();
    worker.next_sync = scheduled_sync;
    worker.sync_routes(worker.sync_request(), true, None, waiting());
    assert_eq!(worker.next_sync, scheduled_sync);
    assert_eq!(worker.jobs["pc"].offer_poll_until, Some(until));

    let expired = Instant::now();
    worker.jobs.get_mut("pc").unwrap().offer_poll_until = Some(expired);
    worker.next_sync = heartbeat;
    worker.sync_routes(worker.sync_request(), true, None, waiting());
    assert_eq!(worker.next_sync, heartbeat);
    assert_eq!(worker.jobs["pc"].offer_poll_until, Some(expired));

    let outgoing = BTreeMap::from([("pc".into(), direct("direct-route"))]);
    worker.sync_routes(worker.sync_request(), true, None, outgoing);
    assert_eq!(worker.jobs["pc"].offer_poll_until, None);

    worker.command(Command::Report {
        target: "pc".into(),
        route_id: Some("direct-route".into()),
        phase: Phase::Failed,
    });
    let fallback = worker.sync_request();
    assert!(matches!(
        fallback.reports.as_slice(),
        [Report {
            phase: Phase::Failed,
            ..
        }]
    ));
    worker.reports.clear();
    let heartbeat = Instant::now() + HEARTBEAT;
    worker.next_sync = heartbeat;
    worker.sync_routes(fallback, true, None, waiting());
    assert!(worker.next_sync < heartbeat);
}

#[cfg(windows)]
#[test]
fn host_polls_for_replacements_only_while_an_authenticated_offer_is_active() {
    let (mut worker, _) = worker();
    let offer = |id: &str| rcremote::hub::HostOffer {
        id: id.into(),
        path: Path::Direct { addresses: Vec::new() },
        peer_key: SessionKey::new().public_key(),
        bitrate_kbps: 0,
        initial_bitrate_kbps: None,
        registration_key: None,
        media_policy: None,
    };
    let report = |id: &str, phase| Command::HostReport(Report {
        offer_id: id.into(),
        phase,
        public_key: None,
    });
    let current = offer("current");
    let replacement = offer("replacement");

    let heartbeat = Instant::now() + HEARTBEAT;
    worker.next_sync = heartbeat;
    worker.set_offers(vec![current.clone()]);
    assert_eq!(worker.next_sync, heartbeat);

    worker.command(report("current", Phase::Active));
    worker.next_sync = heartbeat;
    worker.set_offers(vec![current.clone()]);
    assert!(worker.next_sync <= Instant::now() + ACTIVE_HOST_POLL_INTERVAL);
    assert!(worker.next_sync < heartbeat);

    // A candidate failure leaves the original route active and keeps fast discovery.
    worker.set_offers(vec![current.clone(), replacement.clone()]);
    worker.command(report("replacement", Phase::Failed));
    worker.next_sync = heartbeat;
    worker.set_offers(vec![current.clone()]);
    assert!(worker.next_sync < heartbeat);

    worker.command(report("current", Phase::Finished));
    worker.next_sync = heartbeat;
    worker.set_offers(vec![current]);
    assert_eq!(worker.next_sync, heartbeat);
    worker.set_offers(Vec::new());

    // Hub withdrawal also restores the ordinary cadence, even if a stale report arrives.
    worker.set_offers(vec![replacement]);
    worker.command(report("replacement", Phase::Active));
    worker.set_offers(Vec::new());
    worker.command(report("replacement", Phase::Active));
    worker.next_sync = heartbeat;
    worker.set_offers(Vec::new());
    assert_eq!(worker.next_sync, heartbeat);
}

#[test]
fn relay_roster_joins_loads_and_local_udp_samples_and_clears_when_the_hub_goes_offline() {
    let (mut worker, updates) = worker();
    let mut agent = Agent::isolated();
    agent.updates = updates;
    let relay = |id: &str| RelayNode {
        id: id.into(),
        address: "127.0.0.1:9000".into(),
        region: String::new(),
        country: String::new(),
        city: String::new(),
        display: Default::default(),
    };
    let (probe_tx, probe_rx) = mpsc::channel();
    worker.probes = Some(probe_rx);
    let now = Instant::now();
    let sample = |address: &str, measured_at, rtt_ms| RelaySample {
        address: address.into(),
        measured_at,
        rtt_ms,
    };
    let address = relay("first").address;
    worker.relay_samples = BTreeMap::from([
        ("first".into(), sample(&address, now, Some(42))),
        ("second".into(), sample(&address, now, Some(18))),
        ("failed".into(), sample(&address, now, None)),
        ("moved".into(), sample("127.0.0.1:9001", now, Some(21))),
        ("expired".into(), sample(&address, now - RELAY_SAMPLE_MAX_AGE, Some(30))),
    ]);
    let online = RelayLoad {
        percent: 60,
        online: true,
        accepting: false,
    };
    let offline = RelayLoad {
        percent: 0,
        online: false,
        accepting: false,
    };
    worker.sync_relays(
        ["second", "first", "failed", "moved", "expired", "new"]
            .into_iter()
            .map(relay)
            .collect(),
        Some(BTreeMap::from([
            ("first".into(), online.clone()),
            ("second".into(), offline),
            ("failed".into(), online.clone()),
            ("moved".into(), online.clone()),
            ("expired".into(), online.clone()),
            ("new".into(), online.clone()),
        ])),
    );
    agent.poll();
    let nodes = agent.relay_nodes.as_ref().unwrap();
    assert_eq!(nodes[0].node.id, "second");
    assert!(!nodes[0].load.online);
    assert_eq!(nodes[1].node.id, "first");
    assert_eq!(nodes[1].load, online);
    assert_eq!(
        nodes.iter().map(|node| node.latency).collect::<Vec<_>>(),
        [
            RelayLatency::Unavailable,
            RelayLatency::Measured(42),
            RelayLatency::Unavailable,
            RelayLatency::Unmeasured,
            RelayLatency::Unmeasured,
            RelayLatency::Unmeasured,
        ]
    );

    worker.sync_relays(vec![relay("first")], None);
    agent.poll();
    assert!(agent.relay_nodes.is_none());

    worker.sync_relays(Vec::new(), Some(BTreeMap::new()));
    agent.poll();
    assert!(agent.relay_nodes.as_ref().unwrap().is_empty());
    probe_tx
        .send(BTreeMap::from([("first".into(), sample(&address, now, None))]))
        .unwrap();
    worker.profile.url = "invalid URL".into();
    worker.sync();
    worker.publish();
    agent.poll();
    assert_eq!(worker.sync_request().latency, BTreeMap::from([("first".into(), None)]));
    assert!(!agent.state.online);
    assert!(agent.relay_nodes.is_none());

    worker.state.online = true;
    worker.next_probe = Instant::now() + PROBE_INTERVAL;
    worker.sync_relays(vec![relay("first")], Some(BTreeMap::from([("first".into(), online)])));
    agent.poll();
    assert_eq!(agent.relay_nodes.as_ref().unwrap()[0].latency, RelayLatency::Unavailable);
}

#[test]
fn legacy_hub_keeps_one_job_and_old_direct_offer_has_no_local_limit() {
    let (mut worker, updates) = worker();
    let legacy: SyncReply = serde_json::from_str(
        r#"{
        "account":"user", "devices":[], "relays":[], "offers":[], "outgoing":null
    }"#,
    )
    .unwrap();
    assert!(!legacy.supports_multi_session);
    assert!(legacy.relay_presets.is_none());
    connect(&mut worker, "pc-a");
    connect(&mut worker, "pc-b");
    assert!(
        matches!(updates.try_recv().unwrap(), Update::Event(Event::Stop(target, _))
        if target == "pc-b")
    );
    let request = worker.sync_request();
    assert!(!request.multi_session);
    let connect = request.connect_to.as_ref().unwrap();
    assert_eq!(connect.target, "pc-a");
    assert_eq!(connect.bitrate_kbps, 150_000);
    worker.sync_routes(request, false, Some(direct("legacy")), BTreeMap::new());
    assert!(
        matches!(updates.try_recv().unwrap(), Update::Event(Event::Dial(target, route, _))
        if target == "pc-a" && route.id == "legacy" && route.bitrate_kbps == 0)
    );
}

#[test]
fn terminal_hub_failure_stops_an_active_session_or_its_pending_reconnect() {
    const DISCONNECTED: &str = "已断开远程会话";
    for reconnect_first in [false, true] {
        let (mut worker, updates) = worker();
        worker.state.multi_session = true;
        connect(&mut worker, "pc");
        worker.sync_routes(
            worker.sync_request(),
            true,
            None,
            BTreeMap::from([("pc".into(), direct("original"))]),
        );
        assert!(matches!(
            updates.try_recv().unwrap(),
            Update::Event(Event::Dial(..))
        ));
        worker.command(Command::Report {
            target: "pc".into(),
            route_id: Some("original".into()),
            phase: Phase::Active,
        });
        if reconnect_first {
            worker.command(Command::Report {
                target: "pc".into(),
                route_id: Some("original".into()),
                phase: Phase::Finished,
            });
            worker.command(Command::Select {
                target: "pc".into(),
                kbps: 20_000,
                method: ConnectionMethod::Auto,
                relay_only: true,
                relay_node: None,
                purpose: JobPurpose::Reconnect,
            });
        }
        let request = worker.sync_request();
        assert_eq!(request.connect_many.len(), usize::from(reconnect_first));
        let terminal: Outgoing = serde_json::from_value(serde_json::json!({
            "status": "failed",
            "message": DISCONNECTED,
        }))
        .unwrap();
        worker.sync_routes(
            request,
            true,
            None,
            BTreeMap::from([("pc".into(), terminal)]),
        );
        assert!(matches!(
            updates.try_recv().unwrap(),
            Update::Event(Event::Stop(target, reason))
                if target == "pc" && reason == DISCONNECTED
        ));
        assert_eq!(worker.state.status, DISCONNECTED);
        assert!(worker.jobs.is_empty());
        assert!(worker.sync_request().connect_many.is_empty());
        assert!(updates.try_recv().is_err());
    }
}

#[test]
fn each_target_dials_and_reports_its_current_route_only() {
    let (mut worker, updates) = worker();
    worker.sync_routes(worker.sync_request(), true, None, BTreeMap::new());
    connect(&mut worker, "pc-a");
    connect(&mut worker, "pc-b");
    let request = worker.sync_request();
    assert_eq!(request.connect_many.len(), 2);
    assert!(request.connect_to.is_none());
    worker.sync_routes(
        request,
        true,
        None,
        BTreeMap::from([
            ("pc-a".into(), direct("a-direct")),
            ("pc-b".into(), direct("b-direct")),
        ]),
    );
    for (target, id) in [("pc-a", "a-direct"), ("pc-b", "b-direct")] {
        assert!(
            matches!(updates.try_recv().unwrap(), Update::Event(Event::Dial(device, route, _))
            if device == target && route.id == id)
        );
    }
    worker.command(Command::Cancel("pc-b".into()));
    worker.command(Command::Report {
        target: "pc-a".into(),
        route_id: Some("stale".into()),
        phase: Phase::Failed,
    });
    worker.command(Command::Report {
        target: "pc-a".into(),
        route_id: Some("a-direct".into()),
        phase: Phase::Active,
    });
    let request = worker.sync_request();
    assert_eq!(request.cancel_targets, ["pc-b"]);
    assert!(!request.cancel);
    assert_eq!(request.reports.len(), 1);
    assert_eq!(request.reports[0].offer_id, "a-direct");
    assert!(request.reports[0].phase == Phase::Active);
}

#[test]
fn local_device_id_is_optional_in_sync_replies() {
    let legacy = update_reply(None);
    assert!(legacy.local_device_id.is_none());
    let mut wire = serde_json::to_value(legacy).unwrap();
    assert!(wire.get("local_device_id").is_none());
    let id = "0123456789abcdef0123456789abcdef";
    wire["local_device_id"] = serde_json::json!(id);
    let reply: SyncReply = serde_json::from_value(wire).unwrap();
    assert_eq!(reply.local_device_id.as_deref(), Some(id));
    assert!(worker().0.state.local_device_id.is_none());
}

#[test]
fn explicit_removal_clears_device_access_and_only_then_requests_account_signout() {
    use std::io::{BufRead, BufReader, Write};
    for forced in [false, true] {
        let (mut worker, updates) = worker();
        let path = std::env::temp_dir().join(format!("rcr-removed-{}", rcremote::crypto::gen_token()));
        worker.local_profile = Arc::new(LocalProfile::new(path.clone()));
        worker.http = Client::builder().no_proxy().build().unwrap();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        worker.profile.url = format!("http://{}", server.local_addr().unwrap());
        worker.profile.github_id = 42;
        worker.profile.token = Some("test".into());
        worker.profile.can_host = true;
        worker.local_profile.save(&worker.profile).unwrap();
        let peer = std::thread::spawn(move || {
            let (mut conn, _) = server.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&conn);
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" { break; }
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let header = if forced { "X-RCR-Device-Removed: 1\r\n" } else { "" };
            write!(conn, "HTTP/1.1 401 Unauthorized\r\n{header}Content-Length: 0\r\n\r\n").unwrap();
        });
        worker.sync();
        peer.join().unwrap();
        assert!(!worker.profile.can_host && worker.profile.token.is_none());
        assert!(!worker.local_profile.has_token());
        assert_eq!(updates.try_iter().any(|u| matches!(u, Update::Event(Event::DeviceRemoved(42)))), forced);
        std::fs::remove_file(path).unwrap();
    }
}
