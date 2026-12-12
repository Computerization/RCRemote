use super::*;

fn worker() -> (Worker, Receiver<Update>) {
    let (output, updates) = mpsc::channel();
    let profile = Profile::default();
    let mut state = State::new(&profile, String::new());
    state.online = true;
    let now = Instant::now();
    let worker = Worker {
        http: Client::new(),
        profile,
        state,
        output,
        #[cfg(windows)]
        hosting: host::Hosting::new(PlatformHost::default()),
        #[cfg(windows)]
        sender: mpsc::channel().0,
        addresses: Vec::new(),
        login_at: None,
        next_sync: now,
        last_sync: None,
        direct_candidates: false,
        next_probe: now,
        probes: None,
        relay_samples: BTreeMap::new(),
        reports: Vec::new(),
        jobs: BTreeMap::new(),
        cancels: BTreeSet::new(),
    };
    (worker, updates)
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
