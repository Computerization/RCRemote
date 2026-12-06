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
        next_probe: now,
        probes: None,
        latency: BTreeMap::new(),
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
