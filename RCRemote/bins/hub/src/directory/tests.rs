use super::*;
use rcremote::hub::SessionKey;
use rcremote::net::Conn;
use rcremote::proto::{Frame, MsgType};
use rcremote::quic::relay::{connect, probe_managed, Service};
use rcremote::session::{authenticate_client, authenticate_host};
use rcremote::transport::ConnectAttempt;
use rcremote::udp_relay::ForwardMetrics;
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
        target_epoch: None,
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
fn device_cards_keep_offline_registrations_and_only_share_previews_with_the_owner() {
    let mut directory = directory(Vec::new(), vec![AccessRule {
        controller: 43, host_owner: 42, controller_device: None, host_device: None,
    }]);
    let (host_token, host_id) = enroll_host(&mut directory, 42, false);
    let owner = token(&mut directory, 42);
    let guest = token(&mut directory, 43);
    let request_cards = || SyncRequest {
        device_cards: Some(DeviceCardRequest::default()),
        ..Default::default()
    };
    let jpeg = rcremote::hub::encode_desktop_preview(&[0xff, 0xd8, 0xff, 0xd9]).unwrap();
    let mut host_request = host(false, Vec::new());
    host_request.allow_cross_account = true;
    host_request.device_cards = Some(serde_json::from_value(serde_json::json!({
        "preview": {"image": jpeg}
    })).unwrap());
    assert!(host_request.device_cards.as_ref().unwrap().wallpaper.is_none());
    sync(&mut directory, &host_token, host_request);
    let mut host_request = host(false, Vec::new());
    host_request.allow_cross_account = true;
    let cards = sync(&mut directory, &owner, request_cards()).device_cards.unwrap();
    assert!(cards.supports_wallpaper);
    assert!(cards.preview_devices.is_empty());

    host_request.device_cards = Some(DeviceCardRequest {
        hd_wallpaper: Some(rcremote::hub::encode_hd_preview(&[255,216,1,2,255,217]).unwrap()),
        wallpaper: Some(DesktopPreviewReport::Image(jpeg.clone())),
        ..Default::default()
    });
    sync(&mut directory, &host_token, host_request);
    let cards = sync(&mut directory, &owner, request_cards()).device_cards.unwrap();
    assert!(cards.previews[&host_id].wallpaper);
    assert!(cards.supports_hd);
    assert_eq!(cards.previews[&host_id].jpeg, jpeg);
    let mut hd = request_cards();
    hd.device_cards.as_mut().unwrap().wants_hd = true;
    let hd = sync(&mut directory, &owner, hd).device_cards.unwrap();
    assert_ne!(hd.previews[&host_id].revision, cards.previews[&host_id].revision);
    assert_eq!(hd.previews[&host_id].jpeg, rcremote::hub::encode_hd_preview(&[255,216,1,2,255,217]).unwrap());
    let revision = cards.previews[&host_id].revision.clone();
    assert!(cards.offline_devices.is_empty());
    let guest = sync(&mut directory, &guest, request_cards());
    assert!(guest.devices.iter().any(|device| device.id == host_id));
    assert!(guest.device_cards.unwrap().preview_devices.is_empty());

    let known = SyncRequest {
        device_cards: Some(DeviceCardRequest {
            known_previews: [(host_id.clone(), revision)].into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let cards = sync(&mut directory, &owner, known).device_cards.unwrap();
    assert_eq!(cards.preview_devices, [host_id.clone()]);
    assert!(cards.previews.is_empty());

    let mut clear = host(false, Vec::new());
    clear.device_cards = Some(DeviceCardRequest {
        wallpaper: Some(DesktopPreviewReport::Clear),
        ..Default::default()
    });
    sync(&mut directory, &host_token, clear);
    assert!(sync(&mut directory, &owner, request_cards()).device_cards.unwrap().preview_devices.is_empty());
    directory.tick(Instant::now() + OFFLINE_AFTER);
    let offline = sync(&mut directory, &owner, request_cards());
    assert!(offline.devices.is_empty());
    assert_eq!(offline.device_cards.unwrap().offline_devices[0].id, host_id);

    let legacy = sync(&mut directory, &owner, SyncRequest::default());
    assert!(legacy.device_cards.is_none());
    assert!(legacy.devices.is_empty());
    assert!(directory.store.revoke(&host_id, "test").unwrap());
    assert!(sync(&mut directory, &owner, request_cards()).device_cards.unwrap().offline_devices.is_empty());
}

#[test]
fn rotating_token_removes_both_directions_and_old_notices_without_touching_other_devices() {
    let mut dir = directory(Vec::new(), Vec::new());
    let (a, a_id) = enroll_host(&mut dir, 42, true);
    let (old, id) = enroll_host(&mut dir, 42, true);
    let (_c, c_id) = enroll_host(&mut dir, 42, true);
    let (d, d_id) = enroll_host(&mut dir, 42, true);
    let (_e, e_id) = enroll_host(&mut dir, 42, true);
    let identity = dir.store.user(&token_hash(&old)).unwrap().unwrap();
    let connect = |target: &str| SyncRequest {
        multi_session: true,
        connect_many: vec![request(target.into(), &SessionKey::new(), 10_000)],
        ..host(true, Vec::new())
    };
    sync(&mut dir, &a, connect(&id));
    let original = sync(&mut dir, &old, host(true, Vec::new()))
        .offers
        .remove(0)
        .id;
    dir.allocate(
        &a_id,
        switch_slot(&original),
        request(id.clone(), &SessionKey::new(), 10_000),
        Vec::new(),
        Instant::now(),
    );
    sync(&mut dir, &old, connect(&c_id));
    sync(&mut dir, &d, connect(&e_id));
    assert_eq!(dir.links.len(), 4);

    let now = Instant::now();
    dir.notice(
        &id,
        &c_id,
        &request(c_id.clone(), &SessionKey::new(), 1),
        "old",
        now,
    );
    let to_old = request(id.clone(), &SessionKey::new(), 1);
    dir.notice(&a_id, &id, &to_old, "old", now);
    dir.notice(&a_id, &switch_slot(&original), &to_old, "old switch", now);
    dir.notice(
        &d_id,
        &c_id,
        &request(c_id.clone(), &SessionKey::new(), 1),
        "keep",
        now,
    );
    let new = random_secret();
    assert_eq!(
        dir.rotate_token(&old, &new, |_| true).unwrap(),
        RotateStatus::Success
    );
    assert!(!dir.sessions.contains_key(&id));
    assert_eq!(dir.links.len(), 1);
    assert_eq!(dir.links[0].controller, d_id);
    assert_eq!(dir.links[0].host, e_id);
    assert!(!dir.notices.contains_key(&id));
    assert!(!dir.notices.contains_key(&a_id));
    assert!(dir.rotation_notices[&a_id].contains_key(&id));
    assert!(dir.rotation_notices[&a_id].contains_key(&switch_slot(&original)));
    assert_eq!(dir.notices[&d_id].len(), 1);
    assert!(dir.store.user(&token_hash(&old)).unwrap().is_none());
    let updated = dir.store.user(&token_hash(&new)).unwrap().unwrap();
    let epoch = updated.host_epoch.clone().unwrap();
    assert_eq!(
        (
            updated.id,
            updated.account,
            updated.name,
            updated.expires_at
        ),
        (
            identity.id,
            identity.account,
            identity.name,
            identity.expires_at
        )
    );
    assert!(dir
        .sync(&old, host(true, vec![]), Instant::now(), |_| true)
        .unwrap()
        .is_none());

    let stale_report = Report {
        offer_id: original.clone(),
        phase: Phase::Ready,
        public_key: Some(SessionKey::new().public_key()),
    };
    assert!(sync(&mut dir, &new, host(true, vec![stale_report]))
        .offers
        .is_empty());
    let stale_switch = SyncRequest {
        multi_session: true,
        route_switches: BTreeMap::from([(
            original.clone(),
            request(id.clone(), &SessionKey::new(), 10_000),
        )]),
        ..host(true, Vec::new())
    };
    sync(&mut dir, &a, stale_switch);
    assert!(dir.links.iter().all(|link| link.offer.id != original));
    assert!(sync(&mut dir, &new, host(true, vec![])).offers.is_empty());

    let mut fresh_request = connect(&id);
    fresh_request.connect_many[0].target_epoch = Some(epoch);
    sync(&mut dir, &a, fresh_request);
    let fresh = dir
        .links
        .iter()
        .find(|link| link.host == id)
        .unwrap()
        .offer
        .id
        .clone();
    assert_ne!(fresh, original);
    dir.notice(
        &a_id,
        &switch_slot(&original),
        &to_old,
        "new notice",
        Instant::now(),
    );
    let audit_count = dir.store.recent_audit().unwrap().len();
    assert!(dir.notices[&a_id].contains_key(&switch_slot(&original)));
    assert_eq!(
        dir.rotate_token(&new, &new, |_| true).unwrap(),
        RotateStatus::Success
    );
    assert!(dir.sessions.contains_key(&id));
    assert!(dir.links.iter().any(|link| link.offer.id == fresh));
    assert!(dir.notices[&a_id].contains_key(&switch_slot(&original)));
    assert_eq!(dir.store.recent_audit().unwrap().len(), audit_count);
    assert_eq!(sync(&mut dir, &new, host(true, vec![])).offers[0].id, fresh);
}

#[test]
fn rejected_rotations_preserve_tokens_sessions_links_and_notices() {
    use crate::store::accounts::AccountStatus;
    let mut dir = directory(Vec::new(), Vec::new());
    let (old, id) = enroll_host(&mut dir, 42, true);
    let (other, other_id) = enroll_host(&mut dir, 42, true);
    sync(
        &mut dir,
        &old,
        SyncRequest {
            multi_session: true,
            connect_many: vec![request(other_id.clone(), &SessionKey::new(), 10_000)],
            ..host(true, Vec::new())
        },
    );
    let offer = dir.links[0].offer.id.clone();
    dir.notice(
        &id,
        "switch:old",
        &request(other_id, &SessionKey::new(), 1),
        "keep",
        Instant::now(),
    );
    let new = random_secret();
    for invalid in [
        "",
        "abc",
        "0123456789abcdef0123456789abcdeg",
        "0123456789abcdef0123456789abcdeé",
    ] {
        assert_eq!(
            dir.rotate_token(&old, invalid, |_| true).unwrap(),
            RotateStatus::Invalid
        );
    }
    assert_eq!(
        dir.rotate_token(&old, &other, |_| true).unwrap(),
        RotateStatus::Invalid
    );
    assert_eq!(
        dir.rotate_token(&random_secret(), &new, |_| true).unwrap(),
        RotateStatus::Unauthorized
    );
    assert_eq!(
        dir.rotate_token(&old, &new, |_| false).unwrap(),
        RotateStatus::Unauthorized
    );
    assert_eq!(
        dir.rotate_token(&old, &old, |_| false).unwrap(),
        RotateStatus::Unauthorized
    );
    dir.store
        .update_account(42, Some(AccountStatus::Suspended), None, "admin")
        .unwrap();
    assert_eq!(
        dir.rotate_token(&old, &new, |_| true).unwrap(),
        RotateStatus::Unauthorized
    );
    assert_eq!(
        dir.rotate_token(&old, &old, |_| true).unwrap(),
        RotateStatus::Unauthorized
    );
    dir.store
        .update_account(42, Some(AccountStatus::Active), None, "admin")
        .unwrap();
    assert!(dir.store.user(&token_hash(&old)).unwrap().is_some());
    assert!(dir.store.user(&token_hash(&other)).unwrap().is_some());
    assert!(dir.store.user(&token_hash(&new)).unwrap().is_none());
    assert!(dir.sessions.contains_key(&id));
    assert_eq!(dir.links[0].offer.id, offer);
    assert!(dir.notices[&id].contains_key("switch:old"));
}

#[test]
fn rotation_database_failure_keeps_online_state() {
    let temp = std::env::temp_dir().join(format!("rcrhub-rotation-dir-{}", random_secret()));
    std::fs::create_dir(&temp).unwrap();
    let database = temp.join("hub.sqlite");
    let store = Store::open(&database).unwrap();
    let mut dir = Directory::new(
        store,
        Vec::new(),
        Vec::new(),
        true,
        150_000,
        RelayPolicy::default(),
    );
    let (old, id) = enroll_host(&mut dir, 42, true);
    let (_, target) = enroll_host(&mut dir, 42, true);
    sync(
        &mut dir,
        &old,
        SyncRequest {
            multi_session: true,
            connect_many: vec![request(target, &SessionKey::new(), 10_000)],
            ..host(true, Vec::new())
        },
    );
    let offer = dir.links[0].offer.id.clone();
    let external = rusqlite::Connection::open(&database).unwrap();
    external
        .execute_batch(
            "CREATE TRIGGER fail_rotation BEFORE INSERT ON audit
         WHEN NEW.action='device_token_rotated' BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
        )
        .unwrap();
    let new = random_secret();
    assert!(dir.rotate_token(&old, &new, |_| true).is_err());
    assert!(dir.store.user(&token_hash(&old)).unwrap().is_some());
    assert!(dir.store.user(&token_hash(&new)).unwrap().is_none());
    assert!(dir.sessions.contains_key(&id));
    assert_eq!(dir.links[0].offer.id, offer);
    drop(external);
    drop(dir);
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn epoch_wire_fields_default_for_legacy_hubs_and_devices() {
    use serde_json::json;
    let device: Device = serde_json::from_value(json!({
        "id":"device", "name":"PC", "can_host":true,
        "account":"user", "version":"1", "protocol":1
    }))
    .unwrap();
    assert!(device.host_epoch.is_none());
    assert!(serde_json::to_value(device)
        .unwrap()
        .get("host_epoch")
        .is_none());
    let request = request("device".into(), &SessionKey::new(), 10_000);
    let value = serde_json::to_value(&request).unwrap();
    assert!(value.get("target_epoch").is_none());
    assert!(serde_json::from_value::<ConnectRequest>(value)
        .unwrap()
        .target_epoch
        .is_none());
    let legacy: SyncReply = serde_json::from_value(json!({
        "account":"user", "devices":[], "relays":[], "offers":[], "outgoing":null
    }))
    .unwrap();
    assert!(!legacy.supports_host_epoch);
    assert!(!legacy.administrator);
}

#[test]
fn epoch_rejects_delayed_requests_across_time_restart_and_handover() {
    let temp = std::env::temp_dir().join(format!("rcrhub-epoch-directory-{}", random_secret()));
    std::fs::create_dir(&temp).unwrap();
    let database = temp.join("hub.sqlite");
    let open = || {
        Directory::new(
            Store::open(&database).unwrap(),
            Vec::new(),
            Vec::new(),
            true,
            150_000,
            RelayPolicy::default(),
        )
    };
    let mut dir = open();
    let (controller, controller_id) = enroll_host(&mut dir, 42, true);
    let (old, target_id) = enroll_host(&mut dir, 42, true);
    let (_other, other_id) = enroll_host(&mut dir, 42, true);
    let old_request = request(target_id.clone(), &SessionKey::new(), 10_000);
    let other_request = request(other_id.clone(), &SessionKey::new(), 10_000);
    let multi = |connect_many| SyncRequest {
        multi_session: true,
        connect_many,
        ..host(true, Vec::new())
    };
    let mut preguess = old_request.clone();
    preguess.target_epoch = Some(random_secret());
    let rejected = sync(&mut dir, &controller, multi(vec![preguess]));
    assert!(
        matches!(&rejected.outgoing_many[&target_id], Outgoing::Failed { message } if message.contains("刷新"))
    );
    let initial = sync(
        &mut dir,
        &controller,
        multi(vec![old_request.clone(), other_request.clone()]),
    );
    assert!(initial.supports_host_epoch);
    assert!(matches!(
        &initial.outgoing_many[&target_id],
        Outgoing::Waiting
    ));
    assert!(matches!(
        &initial.outgoing_many[&other_id],
        Outgoing::Waiting
    ));
    let initial_id = dir
        .links
        .iter()
        .find(|link| link.host == target_id)
        .unwrap()
        .offer
        .id
        .clone();
    dir.links
        .iter_mut()
        .find(|link| link.host == target_id)
        .unwrap()
        .state = State::Active;
    let other_offer = dir
        .links
        .iter()
        .find(|link| link.host == other_id)
        .unwrap()
        .offer
        .id
        .clone();
    dir.notice(
        &controller_id,
        "switch:unrelated",
        &other_request,
        "keep",
        Instant::now(),
    );
    let new = random_secret();
    assert_eq!(
        dir.rotate_token(&old, &new, |_| true).unwrap(),
        RotateStatus::Success
    );
    assert!(dir.links.iter().any(|link| link.offer.id == other_offer));
    assert!(dir.notices[&controller_id].contains_key("switch:unrelated"));
    let failure = sync(
        &mut dir,
        &controller,
        SyncRequest {
            multi_session: true,
            ..host(true, Vec::new())
        },
    );
    assert!(matches!(
        &failure.outgoing_many[&target_id],
        Outgoing::Failed { .. }
    ));
    assert!(sync(&mut dir, &new, host(true, Vec::new()))
        .offers
        .is_empty());
    let listing = sync(
        &mut dir,
        &controller,
        SyncRequest {
            multi_session: true,
            ..host(true, Vec::new())
        },
    );
    let epoch = listing
        .devices
        .iter()
        .find(|device| device.id == target_id)
        .unwrap()
        .host_epoch
        .clone()
        .unwrap();
    assert!(rcremote::relay::valid_secret(&epoch));
    for _ in 0..3 {
        let reply = sync(&mut dir, &controller, multi(vec![old_request.clone()]));
        assert!(
            matches!(&reply.outgoing_many[&target_id], Outgoing::Failed { message } if message.contains("升级"))
        );
        assert!(sync(&mut dir, &new, host(true, Vec::new()))
            .offers
            .is_empty());
    }

    // Ordinary and rotation notices have expired, but the database epoch still rejects replay.
    let later = Instant::now() + ROTATION_NOTICE_TIMEOUT + Duration::from_secs(1);
    dir.tick(later);
    let at = |dir: &mut Directory, token: &str, mut request: SyncRequest| {
        request.protocol = rcremote::quic::VERSION;
        request.version = rcremote::VERSION_STR.into();
        dir.sync(token, request, later, |_| true).unwrap().unwrap()
    };
    at(&mut dir, &new, host(true, Vec::new()));
    let reply = at(&mut dir, &controller, multi(vec![old_request.clone()]));
    assert!(
        matches!(&reply.outgoing_many[&target_id], Outgoing::Failed { message } if message.contains("升级"))
    );
    assert!(dir.rotation_notices.is_empty());
    assert!(dir.links.iter().all(|link| link.host != target_id));

    let mut fresh_request = request(target_id.clone(), &SessionKey::new(), 10_000);
    fresh_request.target_epoch = Some(epoch.clone());
    let reply = at(&mut dir, &controller, multi(vec![fresh_request.clone()]));
    assert!(matches!(
        &reply.outgoing_many[&target_id],
        Outgoing::Waiting
    ));
    let fresh_id = dir
        .links
        .iter()
        .find(|link| link.host == target_id)
        .unwrap()
        .offer
        .id
        .clone();
    assert_ne!(fresh_id, initial_id);
    let rejected = at(&mut dir, &controller, multi(vec![old_request.clone()]));
    assert!(matches!(
        &rejected.outgoing_many[&target_id],
        Outgoing::Failed { .. }
    ));
    assert!(dir.links.iter().any(|link| link.offer.id == fresh_id));
    dir.links
        .iter_mut()
        .find(|link| link.offer.id == fresh_id)
        .unwrap()
        .state = State::Active;
    let mut candidate = request(target_id.clone(), &SessionKey::new(), 10_000);
    candidate.target_epoch = Some(epoch.clone());
    let switching = |request: ConnectRequest| SyncRequest {
        multi_session: true,
        route_switches: BTreeMap::from([(fresh_id.clone(), request)]),
        ..host(true, Vec::new())
    };
    at(&mut dir, &controller, switching(candidate.clone()));
    let switch_slot = switch_slot(&fresh_id);
    let candidate_id = dir
        .links
        .iter()
        .find(|link| link.slot == switch_slot)
        .unwrap()
        .offer
        .id
        .clone();
    let blocked = at(&mut dir, &controller, switching(old_request.clone()));
    assert!(
        matches!(&blocked.outgoing_many[&switch_slot], Outgoing::Failed { message } if message.contains("升级"))
    );
    assert!(dir.links.iter().any(|link| link.offer.id == candidate_id));
    drop(dir);

    let mut dir = open();
    sync(&mut dir, &new, host(true, Vec::new()));
    let reply = sync(&mut dir, &controller, multi(vec![old_request.clone()]));
    assert!(
        matches!(&reply.outgoing_many[&target_id], Outgoing::Failed { message } if message.contains("升级"))
    );
    assert!(sync(&mut dir, &new, host(true, Vec::new()))
        .offers
        .is_empty());
    let legacy_reply = sync(
        &mut dir,
        &controller,
        SyncRequest {
            connect_to: Some(old_request.clone()),
            ..host(true, Vec::new())
        },
    );
    assert!(
        matches!(legacy_reply.outgoing, Some(Outgoing::Failed { message }) if message.contains("升级"))
    );
    dir.allocate(
        &controller_id,
        target_id.clone(),
        old_request.clone(),
        Vec::new(),
        Instant::now(),
    );
    assert!(dir.links.iter().all(|link| link.host != target_id));
    let current = dir
        .store
        .user(&token_hash(&new))
        .unwrap()
        .unwrap()
        .host_epoch
        .unwrap();
    assert_eq!(current, epoch);
    let mut after_restart = request(target_id.clone(), &SessionKey::new(), 10_000);
    after_restart.target_epoch = Some(epoch.clone());
    let connected = sync(&mut dir, &controller, multi(vec![after_restart]));
    assert!(matches!(
        &connected.outgoing_many[&target_id],
        Outgoing::Waiting
    ));
    let active_offer = sync(&mut dir, &new, host(true, Vec::new()))
        .offers
        .remove(0)
        .id;
    assert_eq!(
        dir.rotate_token(&new, &new, |_| true).unwrap(),
        RotateStatus::Success
    );
    assert_eq!(
        dir.store
            .user(&token_hash(&new))
            .unwrap()
            .unwrap()
            .host_epoch
            .as_deref(),
        Some(epoch.as_str())
    );
    assert!(dir.links.iter().any(|link| link.offer.id == active_offer));
    let newest = random_secret();
    assert_eq!(
        dir.rotate_token(&new, &newest, |_| true).unwrap(),
        RotateStatus::Success
    );
    sync(&mut dir, &newest, host(true, Vec::new()));
    let outdated = sync(&mut dir, &controller, multi(vec![fresh_request]));
    assert!(
        matches!(&outdated.outgoing_many[&target_id], Outgoing::Failed { message } if message.contains("刷新"))
    );
    assert!(sync(&mut dir, &newest, host(true, Vec::new()))
        .offers
        .is_empty());
    drop(dir);
    std::fs::remove_dir_all(temp).unwrap();
}

fn boot_digest(credential: &str) -> String {
    token_hash(credential)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn boot_presence_is_separate_from_routes_and_desktop_leases() {
    let mut dir = directory(Vec::new(), Vec::new());
    let controller = token(&mut dir, 42);
    let desktop = token(&mut dir, 42);
    let outsider = token(&mut dir, 99);
    let id = dir.store.user(&token_hash(&desktop)).unwrap().unwrap().id;
    let boot = format!("rcr-boot-{}", random_secret());
    dir.boot_registrations =
        serde_json::from_value(serde_json::json!({(boot_digest(&boot)): id})).unwrap();
    let now = Instant::now();
    assert!(dir.boot_heartbeat(&boot, now, |_| true).unwrap());
    assert!(dir.sessions.is_empty());
    assert!(dir.store.user(&token_hash(&boot)).unwrap().is_none());

    let page = dir
        .admin_device_page(
            &crate::store::accounts::PageFilter {
                page: 1,
                page_size: 10,
                offset: 0,
                search: String::new(),
                role: None,
            },
            None,
            Some(crate::store::accounts::DeviceStatus::Online),
            now,
        )
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, id);
    assert!(page.items[0].boot_only && page.items[0].online);
    assert!(page.items[0].can_host.is_none());

    let request = request(id.clone(), &SessionKey::new(), 20_000);
    let reply = sync(&mut dir, &controller, SyncRequest {
        connect_to: Some(request.clone()),
        ..Default::default()
    });
    assert_eq!(reply.boot_devices[0].id, id);
    assert!(reply.devices.is_empty());
    assert!(dir.links.is_empty());
    let outsider_reply = sync(&mut dir, &outsider, SyncRequest::default());
    assert!(outsider_reply.boot_devices.is_empty());
    dir.same_account = false;
    assert!(sync(&mut dir, &controller, SyncRequest::default()).boot_devices.is_empty());
    dir.same_account = true;

    sync(&mut dir, &desktop, host(true, Vec::new()));
    let desktop_sync_time = dir.sessions[&id].updated;
    let refreshed = desktop_sync_time + Duration::from_secs(1);
    assert!(dir.boot_heartbeat(&boot, refreshed, |_| true).unwrap());
    assert_eq!(dir.sessions[&id].updated, desktop_sync_time);
    let reply = sync(&mut dir, &controller, SyncRequest {
        connect_to: Some(request),
        ..Default::default()
    });
    assert!(reply.boot_devices.is_empty());
    assert!(reply.devices.iter().any(|device| device.id == id && device.can_host));
    assert!(matches!(reply.outgoing, Some(Outgoing::Waiting)));

    dir.tick(desktop_sync_time + OFFLINE_AFTER);
    assert!(!dir.sessions.contains_key(&id));
    assert!(dir.links.is_empty());
    assert_eq!(dir.boot_leases.len(), 1);
    dir.tick(refreshed + BOOT_OFFLINE_AFTER);
    assert!(dir.boot_leases.is_empty());
    assert!(dir.boot_heartbeat(&boot, refreshed, |_| true).unwrap());
    assert!(dir.revoke_device(&id, refreshed, "admin").unwrap());
    assert!(dir.boot_leases.is_empty());
    assert!(!dir.boot_heartbeat(&boot, refreshed, |_| true).unwrap());
}

#[tokio::test]
async fn device_endpoints_enforce_credential_scope_and_validate_rotation() {
    use crate::{router, App};
    use axum::http::StatusCode;
    use serde_json::json;
    use std::sync::Arc;

    let mut dir = directory(Vec::new(), Vec::new());
    let old = token(&mut dir, 42);
    let other = token(&mut dir, 42);
    let denied = token(&mut dir, 99);
    let new = random_secret();
    let boot = format!("rcr-boot-{}", random_secret());
    let denied_boot = format!("rcr-boot-{}", random_secret());
    let unregistered_boot = format!("rcr-boot-{}", random_secret());
    let boot_id = dir.store.user(&token_hash(&old)).unwrap().unwrap().id;
    let denied_id = dir.store.user(&token_hash(&denied)).unwrap().unwrap().id;
    dir.boot_registrations = serde_json::from_value(json!({
        (boot_digest(&boot)): boot_id,
        (boot_digest(&denied_boot)): denied_id,
    }))
    .unwrap();
    let directory = Arc::new(Mutex::new(dir));
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let app = App {
        directory: Arc::clone(&directory),
        pending: Arc::default(),
        oauth_requests: Arc::new(tokio::sync::Semaphore::new(1)),
        http: http.clone(),
        relay_catalog: crate::relay_updates::catalog::client().unwrap(),
        github_client_id: "test".into(),
        github_users: Arc::new([42].into_iter().collect()),
        admin_github_users: Arc::default(),
        allow_any_github_user: false,
        diagnostics_reader: None,
        operations_reader: None,
        admin_hash: None,
        join_hash: None,
        geoip: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router(app).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let heartbeat_url = format!("{base}/device/boot-heartbeat");
    for (credential, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(old.as_str()), StatusCode::UNAUTHORIZED),
        (Some(unregistered_boot.as_str()), StatusCode::UNAUTHORIZED),
        (Some(denied_boot.as_str()), StatusCode::UNAUTHORIZED),
        (Some(boot.as_str()), StatusCode::NO_CONTENT),
    ] {
        let mut request = http.post(&heartbeat_url);
        if let Some(credential) = credential {
            request = request.bearer_auth(credential);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), expected);
        assert!(response.bytes().await.unwrap().is_empty());
    }
    let boot_sync = http
        .post(format!("{base}/sync"))
        .bearer_auth(&other)
        .json(&SyncRequest::default())
        .send()
        .await
        .unwrap()
        .json::<SyncReply>()
        .await
        .unwrap();
    assert_eq!(boot_sync.boot_devices[0].id, boot_id);
    assert!(boot_sync.devices.is_empty());

    let url = format!("{base}/device/rotate-token");
    for (credential, payload, expected) in [
        (None, json!({"new_token": new}), StatusCode::UNAUTHORIZED),
        (Some(&boot), json!({"new_token": new}), StatusCode::UNAUTHORIZED),
        (
            Some(&denied),
            json!({"new_token": denied}),
            StatusCode::UNAUTHORIZED,
        ),
        (
            Some(&old),
            json!({"new_token": "bad"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            Some(&old),
            json!({"new_token": other}),
            StatusCode::BAD_REQUEST,
        ),
        (Some(&old), json!({}), StatusCode::UNPROCESSABLE_ENTITY),
        (
            Some(&old),
            json!({"new_token": 42}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Some(&old),
            json!({"new_token": new, "extra": true}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let mut request = http.post(&url).json(&payload);
        if let Some(credential) = credential {
            request = request.bearer_auth(credential);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), expected);
        let body = response.text().await.unwrap();
        assert!(!body.contains(&old) && !body.contains(&other) && !body.contains(&new));
    }
    let response = http
        .post(&url)
        .bearer_auth(&old)
        .json(&json!({"new_token": new}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(response.bytes().await.unwrap().is_empty());
    for (credential, expected) in [
        (&old, StatusCode::UNAUTHORIZED),
        (&boot, StatusCode::UNAUTHORIZED),
        (&new, StatusCode::OK),
    ] {
        let response = http
            .post(format!("{base}/sync"))
            .bearer_auth(credential)
            .json(&SyncRequest::default())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    let response = http
        .post(&url)
        .bearer_auth(&new)
        .json(&json!({"new_token": new}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = http
        .post(&url)
        .bearer_auth(&old)
        .json(&json!({"new_token": new}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    server.abort();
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

fn record_first_probe(dir: &mut Directory, at: Instant, metrics: Option<ForwardMetrics>) {
    let target = relay_probes::Target::new(&dir.nodes[0]);
    let probe = ManagedProbe {
        health: dir.nodes[0].health.take().unwrap(),
        rtt: Duration::from_millis(2),
        received_at: at,
        metrics,
    };
    assert!(dir.record_relay_probe(&target, Some(probe)));
}

#[test]
fn forwarding_quality_only_ranks_eligible_automatic_candidates() {
    let busy = ForwardMetrics {
        queue_us: 10_000,
        cpu_pct: 90,
        drops_ppm: 2_000,
        ..Default::default()
    };
    // East is 40 ms closer but has a 50 ms forwarding penalty. At 12 Mbps
    // north cannot admit a 10 Mbps stream with 20% headroom under the 95% cap.
    for (metrics, manual, north_mbps, expected) in [
        (None, false, 100, "east"),
        (Some(busy), false, 100, "north"),
        (Some(busy), true, 100, "east"),
        (Some(busy), false, 12, "east"),
    ] {
        let mut dir = directory(
            vec![
                available_node("east", 100),
                available_node("north", north_mbps),
            ],
            vec![],
        );
        record_first_probe(&mut dir, Instant::now(), metrics);
        let ctl = token(&mut dir, 1);
        let (pc, target) = enroll_host(&mut dir, 1, false);
        let mut connect = manual_relay(&target, "east", 10_000);
        if !manual {
            connect.relay_node = None;
        }
        sync(
            &mut dir,
            &ctl,
            SyncRequest {
                multi_session: true,
                latency: BTreeMap::from([("east".into(), Some(10)), ("north".into(), Some(50))]),
                connect_many: vec![connect],
                ..Default::default()
            },
        );
        let offer = sync(&mut dir, &pc, host(false, vec![])).offers.remove(0);
        assert_eq!(offer.path.node_id(), expected);
    }
}

#[test]
fn admin_forwarding_metrics_expire_and_are_not_carried_across_probes() {
    let mut dir = directory(vec![available_node("east", 100)], vec![]);
    let now = Instant::now();
    let metrics = ForwardMetrics {
        pps: 1234,
        queue_us: 1500,
        cpu_pct: 85,
        drops_ppm: 2500,
        kernel_drops: 100,
        send_errors: 12,
        limited: 90,
    };
    let read = |dir: &Directory, at| {
        serde_json::to_value(dir.node_status_at(at)).unwrap()[0]["probe"]["metrics"].clone()
    };
    record_first_probe(&mut dir, now, Some(metrics));
    assert_eq!(
        read(&dir, now),
        serde_json::json!({
            "pps": 1234, "queue_us": 1500, "cpu_pct": 85, "drops_ppm": 2500,
            "kernel_drops": 100, "send_errors": 12, "limited": 90, "penalty_ms": 36,
        })
    );
    assert!(read(&dir, now + Duration::from_secs(15)).is_null());
    record_first_probe(&mut dir, now, None);
    assert!(read(&dir, now).is_null());
    record_first_probe(&mut dir, now, Some(metrics));
    let target = relay_probes::Target::new(&dir.nodes[0]);
    assert!(dir.record_relay_probe(&target, None));
    assert!(read(&dir, now).is_null());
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

struct CandidateFixture {
    directory: Directory,
    controller: String,
    host: String,
    offer: String,
    host_id: String,
}

fn candidate_sync(
    directory: &mut Directory,
    token: &str,
    version: &str,
    mut request: SyncRequest,
) -> SyncReply {
    request.version = version.into();
    request.protocol = rcremote::quic::VERSION;
    directory
        .sync(token, request, Instant::now(), |_| true)
        .unwrap()
        .unwrap()
}

impl CandidateFixture {
    fn new(controller_version: &str, host_version: &str) -> Self {
        let mut directory = directory(
            vec![],
            vec![AccessRule {
                controller: 1,
                host_owner: 2,
                controller_device: None,
                host_device: None,
            }],
        );
        let controller = token(&mut directory, 1);
        let host_token = token(&mut directory, 2);
        let host_sync = |reports| SyncRequest {
            allow_cross_account: true,
            ..host(true, reports)
        };
        candidate_sync(&mut directory, &host_token, host_version, host_sync(vec![]));
        let host_id = directory
            .store
            .user(&token_hash(&host_token))
            .unwrap()
            .unwrap()
            .id;
        candidate_sync(
            &mut directory,
            &controller,
            controller_version,
            SyncRequest {
                connect_to: Some(ConnectRequest {
                    connection_method: ConnectionMethod::Direct,
                    ..request(host_id.clone(), &SessionKey::new(), 20_000)
                }),
                ..Default::default()
            },
        );
        let offer = candidate_sync(&mut directory, &host_token, host_version, host_sync(vec![]))
            .offers
            .remove(0)
            .id;
        candidate_sync(
            &mut directory,
            &host_token,
            host_version,
            host_sync(vec![Report {
                offer_id: offer.clone(),
                phase: Phase::Ready,
                public_key: Some(SessionKey::new().public_key()),
            }]),
        );
        Self {
            directory,
            controller,
            host: host_token,
            offer,
            host_id,
        }
    }

    fn exchange(
        &mut self,
        host_side: bool,
        address: SocketAddrV4,
    ) -> Result<Option<SocketAddrV4>, axum::http::StatusCode> {
        let token = if host_side {
            &self.host
        } else {
            &self.controller
        };
        self.directory.direct_candidate(
            token,
            direct_candidate::CandidateRequest {
                id: self.offer.clone(),
                address,
            },
            Some(*address.ip()),
            |_| true,
        )
    }

    fn empty_check(&mut self, controller_version: &str, can_rendezvous: bool) -> SyncReply {
        candidate_sync(
            &mut self.directory,
            &self.controller,
            controller_version,
            SyncRequest {
                direct_checks: BTreeMap::from([(self.offer.clone(), Vec::new())]),
                can_rendezvous,
                ..Default::default()
            },
        )
    }
}

#[test]
fn direct_candidate_requires_the_link_participants_and_current_authorization() {
    use axum::http::StatusCode;

    let mut f = CandidateFixture::new("1.8.40", "1.8.40");
    let address: SocketAddrV4 = "1.1.1.1:43210".parse().unwrap();
    let outsider = token(&mut f.directory, 1);
    for (credential, denied_owner, expected) in [
        (random_secret(), None, StatusCode::UNAUTHORIZED),
        (outsider, None, StatusCode::NOT_FOUND),
        (f.controller.clone(), Some(1), StatusCode::UNAUTHORIZED),
        (f.controller.clone(), Some(2), StatusCode::NOT_FOUND),
    ] {
        assert_eq!(
            f.directory.direct_candidate(
                &credential,
                direct_candidate::CandidateRequest {
                    id: f.offer.clone(),
                    address
                },
                Some(*address.ip()),
                |owner| Some(owner) != denied_owner,
            ),
            Err(expected)
        );
    }
    assert_eq!(f.directory.links[0].direct_candidates, [None; 2]);

    assert_eq!(f.exchange(true, address), Ok(None));
    let caller_address = "8.8.8.8:53210".parse().unwrap();
    assert_eq!(f.exchange(false, caller_address), Ok(Some(address)));
    // Revoke directly in the store to leave the in-memory sync lease stale.
    assert!(f
        .directory
        .store
        .revoke(&f.host_id, "device_revoked")
        .unwrap());
    assert_eq!(
        f.exchange(false, caller_address),
        Err(StatusCode::NOT_FOUND)
    );
    assert_eq!(f.exchange(true, address), Err(StatusCode::UNAUTHORIZED));
    f.directory.refresh_authorizations(Instant::now(), |_| true);
    assert!(f.directory.links.is_empty());
}

#[test]
fn direct_candidate_rejects_wrong_source_and_pins_the_first_port_per_side() {
    use axum::http::{HeaderMap, HeaderValue, StatusCode};

    let mut f = CandidateFixture::new("1.8.40", "1.8.40");
    let address: SocketAddrV4 = "1.1.1.1:43210".parse().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("x-rcremote-client-ip", HeaderValue::from_static("1.1.1.1"));
    for (source, trust_proxy) in [("8.8.8.8:443", true), ("127.0.0.1:443", false)] {
        let observed =
            crate::location::observed_public_ipv4(source.parse().unwrap(), &headers, trust_proxy);
        assert_eq!(
            f.directory.direct_candidate(
                &f.host,
                direct_candidate::CandidateRequest {
                    id: f.offer.clone(),
                    address
                },
                observed,
                |_| true,
            ),
            Err(StatusCode::FORBIDDEN)
        );
    }
    assert_eq!(f.directory.links[0].direct_candidates, [None; 2]);
    let observed =
        crate::location::observed_public_ipv4("127.0.0.1:443".parse().unwrap(), &headers, true);
    assert_eq!(
        f.directory.direct_candidate(
            &f.host,
            direct_candidate::CandidateRequest {
                id: f.offer.clone(),
                address
            },
            observed,
            |_| true,
        ),
        Ok(None)
    );
    assert_eq!(
        f.exchange(true, "1.1.1.1:43211".parse().unwrap()),
        Err(StatusCode::CONFLICT)
    );
    assert_eq!(f.exchange(false, address), Err(StatusCode::CONFLICT));
    let other_port = "1.1.1.1:43212".parse().unwrap();
    assert_eq!(f.exchange(false, other_port), Ok(Some(address)));
    assert_eq!(f.exchange(true, address), Ok(Some(other_port)));
}

#[test]
fn direct_candidate_rejects_legacy_peers_and_preserves_empty_check_failure() {
    use axum::http::StatusCode;
    let address = "1.1.1.1:43210".parse().unwrap();
    for (controller, host) in [("1.8.39", "1.8.40"), ("1.8.40", "1.8.39")] {
        let mut f = CandidateFixture::new(controller, host);
        assert_eq!(f.exchange(true, address), Err(StatusCode::NOT_FOUND));
        assert_eq!(f.exchange(false, address), Err(StatusCode::NOT_FOUND));
        assert!(matches!(
            f.empty_check(controller, true).outgoing,
            Some(Outgoing::Failed { .. })
        ));
        assert!(f.directory.links.is_empty());
    }

    let mut f = CandidateFixture::new("1.8.40", "1.8.40");
    assert!(matches!(
        f.empty_check("1.8.40", false).outgoing,
        Some(Outgoing::Failed { .. })
    ));
}

#[test]
fn direct_candidate_rendezvous_survives_empty_check_before_host_stun() {
    use axum::http::StatusCode;
    let mut f = CandidateFixture::new("1.8.40", "1.8.40");
    let controller_address = "8.8.8.8:53210".parse().unwrap();
    let host_address = "1.1.1.1:43210".parse().unwrap();
    let reply = f.empty_check("1.8.40", true);
    let Some(Outgoing::Ready { route }) = reply.outgoing else {
        panic!("expected an empty direct route while the host is still probing");
    };
    assert_eq!(route.id, f.offer);
    assert!(matches!(route.path, Path::Direct { addresses } if addresses.is_empty()));
    assert_eq!(f.directory.links[0].direct_candidates, [None; 2]);

    assert_eq!(f.exchange(false, controller_address), Ok(None));
    assert_eq!(f.exchange(true, host_address), Ok(Some(controller_address)));
    assert_eq!(
        f.exchange(false, controller_address),
        Ok(Some(host_address))
    );

    candidate_sync(
        &mut f.directory,
        &f.host,
        "1.8.40",
        SyncRequest {
            allow_cross_account: true,
            ..host(
                true,
                vec![Report {
                    offer_id: f.offer.clone(),
                    phase: Phase::Active,
                    public_key: None,
                }],
            )
        },
    );
    assert_eq!(f.directory.links[0].direct_candidates, [None; 2]);
    assert_eq!(
        f.exchange(false, controller_address),
        Err(StatusCode::NOT_FOUND)
    );
}

#[test]
fn direct_candidate_host_first_allows_empty_check_but_cannot_extend_the_deadline() {
    use axum::http::StatusCode;

    let mut f = CandidateFixture::new("1.8.40", "1.8.40");
    let host_address = "1.1.1.1:43210".parse().unwrap();
    let controller_address = "8.8.8.8:53210".parse().unwrap();
    assert_eq!(f.exchange(true, host_address), Ok(None));
    let Some(Outgoing::Ready { route }) = f.empty_check("1.8.40", false).outgoing else {
        panic!("expected the trusted host candidate to allow rendezvous");
    };
    assert!(matches!(route.path, Path::Direct { addresses } if addresses.is_empty()));
    let deadline = f.directory.links[0].deadline;
    assert_eq!(
        f.exchange(false, controller_address),
        Ok(Some(host_address))
    );
    assert_eq!(f.directory.links[0].deadline, deadline);

    let expired = Instant::now();
    f.directory.links[0].deadline = expired;
    assert_eq!(
        f.exchange(false, controller_address),
        Err(StatusCode::NOT_FOUND)
    );
    assert_eq!(f.exchange(true, host_address), Err(StatusCode::NOT_FOUND));
    f.directory.tick(expired);
    assert!(f.directory.links.is_empty());
}

fn update_device_id(directory: &Directory, token: &str) -> String {
    directory
        .store
        .user(&token_hash(token))
        .unwrap()
        .unwrap()
        .id
}

fn update_sync(
    directory: &mut Directory,
    token: &str,
    target: Option<&str>,
    report: Option<(&str, &str)>,
    accepts_updates: bool,
    now: Instant,
) -> SyncReply {
    directory
        .sync(
            token,
            SyncRequest {
                update_target: target.map(str::to_owned),
                update_report: report.map(|(id, state)| rcremote::hub::DeviceUpdateReport {
                    id: id.into(),
                    state: state.into(),
                }),
                accepts_updates,
                ..Default::default()
            },
            now,
            |_| true,
        )
        .unwrap()
        .unwrap()
}

#[test]
fn device_update_is_same_account_opt_in_and_acknowledged_by_its_target_only() {
    let now = Instant::now();
    let mut dir = directory(vec![], vec![]);
    let caller = token(&mut dir, 1);
    let target = token(&mut dir, 1);
    let other_owned = token(&mut dir, 1);
    let outsider = token(&mut dir, 2);
    let target_id = update_device_id(&dir, &target);
    let outsider_id = update_device_id(&dir, &outsider);

    for token in [&target, &outsider] {
        update_sync(&mut dir, token, None, None, true, now);
    }
    update_sync(&mut dir, &other_owned, None, None, false, now);

    let own = update_device_id(&dir, &caller);
    let opted_out = update_device_id(&dir, &other_owned);
    for denied in [&own, &outsider_id, &opted_out] {
        let reply = update_sync(&mut dir, &caller, Some(denied), None, false, now);
        assert_eq!(reply.update_devices, [target_id.clone()]);
        assert!(reply.update_status.is_empty());
    }
    let denied = update_sync(&mut dir, &outsider, Some(&target_id), None, true, now);
    assert!(denied.update_status.is_empty());
    assert!(update_sync(&mut dir, &target, None, None, true, now)
        .update_request
        .is_none());

    let ask = update_sync(&mut dir, &caller, Some(&target_id), None, false, now);
    assert_eq!(ask.update_status[&target_id], "queued");
    assert!(ask.update_request.is_none());
    let id = update_sync(&mut dir, &target, None, None, true, now)
        .update_request
        .unwrap();
    for token in [&caller, &other_owned, &outsider] {
        update_sync(
            &mut dir,
            token,
            Some(&target_id),
            Some((&id, "failed")),
            false,
            now,
        );
    }
    assert_eq!(
        update_sync(
            &mut dir,
            &target,
            None,
            Some((&id, "https://example.com")),
            true,
            now
        )
        .update_request
        .as_deref(),
        Some(id.as_str())
    );
    let fake = random_secret();
    assert_eq!(
        update_sync(&mut dir, &target, None, Some((&fake, "current")), true, now)
            .update_request
            .as_deref(),
        Some(id.as_str())
    );
    for state in ["checking", "updating", "current"] {
        assert!(
            update_sync(&mut dir, &target, None, Some((&id, state)), true, now)
                .update_request
                .is_none()
        );
        assert_eq!(
            update_sync(&mut dir, &caller, Some(&target_id), None, false, now).update_status
                [&target_id],
            state
        );
    }
    for state in ["failed", "updated", "current"] {
        update_sync(&mut dir, &target, None, Some((&id, state)), true, now);
        assert_eq!(
            update_sync(&mut dir, &caller, None, None, false, now).update_status[&target_id],
            "failed"
        );
    }
    assert!(update_sync(&mut dir, &other_owned, None, None, false, now)
        .update_status
        .is_empty());
}

#[test]
fn device_update_expires_without_requeueing_held_intent() {
    let mut now = Instant::now();
    let mut dir = directory(vec![], vec![]);
    let caller = token(&mut dir, 1);
    let target = token(&mut dir, 1);
    let target_id = update_device_id(&dir, &target);
    update_sync(&mut dir, &target, None, None, true, now);
    update_sync(&mut dir, &caller, Some(&target_id), None, false, now);
    let first = update_sync(&mut dir, &target, None, None, true, now)
        .update_request
        .unwrap();
    for _ in 0..8 {
        now += Duration::from_secs(10);
        let caller_reply = update_sync(&mut dir, &caller, Some(&target_id), None, false, now);
        assert_eq!(caller_reply.update_status[&target_id], "queued");
        assert_eq!(
            update_sync(&mut dir, &target, None, None, true, now)
                .update_request
                .as_deref(),
            Some(first.as_str())
        );
    }
    now += Duration::from_secs(10);
    assert!(
        update_sync(&mut dir, &caller, Some(&target_id), None, false, now)
            .update_status
            .is_empty()
    );
    assert!(update_sync(
        &mut dir,
        &target,
        None,
        Some((&first, "current")),
        true,
        now
    )
    .update_request
    .is_none());

    update_sync(&mut dir, &caller, None, None, false, now);
    update_sync(&mut dir, &caller, Some(&target_id), None, false, now);
    let next = update_sync(&mut dir, &target, None, None, true, now)
        .update_request
        .unwrap();
    assert_ne!(next, first);
}

#[test]
fn device_update_drops_offline_opted_out_and_revoked_participants() {
    let now = Instant::now();
    for invalidate in [
        "offline_target",
        "offline_requester",
        "opt_out",
        "revoke_requester",
        "revoke_target",
    ] {
        let mut dir = directory(vec![], vec![]);
        let caller = token(&mut dir, 1);
        let target = token(&mut dir, 1);
        let caller_id = update_device_id(&dir, &caller);
        let target_id = update_device_id(&dir, &target);
        update_sync(&mut dir, &target, None, None, true, now);
        update_sync(&mut dir, &caller, Some(&target_id), None, false, now);
        let later = now + OFFLINE_AFTER;
        match invalidate {
            "offline_target" => {
                update_sync(&mut dir, &caller, Some(&target_id), None, false, later);
                assert!(update_sync(&mut dir, &target, None, None, true, later)
                    .update_request
                    .is_none());
            }
            "offline_requester" => {
                assert!(update_sync(&mut dir, &target, None, None, true, later)
                    .update_request
                    .is_none());
            }
            "opt_out" => {
                assert!(update_sync(&mut dir, &target, None, None, false, now)
                    .update_request
                    .is_none());
                assert!(update_sync(&mut dir, &target, None, None, true, now)
                    .update_request
                    .is_none());
            }
            "revoke_requester" => {
                assert!(dir.store.revoke(&caller_id, "device_revoked").unwrap());
                assert!(update_sync(&mut dir, &target, None, None, true, now)
                    .update_request
                    .is_none());
            }
            "revoke_target" => {
                assert!(dir.store.revoke(&target_id, "device_revoked").unwrap());
                let reply = update_sync(&mut dir, &caller, None, None, false, now);
                assert!(reply.update_status.is_empty() && reply.update_devices.is_empty());
                assert!(dir
                    .sync(&target, SyncRequest::default(), now, |_| true)
                    .unwrap()
                    .is_none());
            }
            _ => unreachable!(),
        }
        assert!(dir.device_updates.is_empty(), "{invalidate}");
    }
}

#[test]
fn controlled_devices_combines_active_links_and_online_host_reports() {
    let mut dir = directory(vec![], vec![]);
    let controller = token(&mut dir, 1);
    let (host_token, host_id) = enroll_host(&mut dir, 1, true);
    let (reported, reported_id) = enroll_host(&mut dir, 1, true);
    let hidden = token(&mut dir, 2);
    for token in [&reported, &hidden] {
        sync(
            &mut dir,
            token,
            SyncRequest {
                controlled: true,
                ..host(true, vec![])
            },
        );
    }

    let reply = sync(
        &mut dir,
        &controller,
        SyncRequest {
            connect_to: Some(request(host_id.clone(), &SessionKey::new(), 20000)),
            ..Default::default()
        },
    );
    assert_eq!(reply.controlled_devices, [reported_id.clone()]);
    let offer = sync(&mut dir, &host_token, host(true, vec![]))
        .offers
        .remove(0);
    let report = |phase| Report {
        offer_id: offer.id.clone(),
        phase,
        public_key: Some(SessionKey::new().public_key()),
    };
    sync(
        &mut dir,
        &host_token,
        host(true, vec![report(Phase::Ready)]),
    );
    let reply = sync(&mut dir, &controller, SyncRequest::default());
    assert_eq!(reply.controlled_devices, [reported_id.clone()]);

    sync(
        &mut dir,
        &host_token,
        host(true, vec![report(Phase::Active)]),
    );
    let reply = sync(&mut dir, &controller, SyncRequest::default());
    assert_eq!(reply.controlled_devices.len(), 2);
    assert!(reply.controlled_devices.contains(&host_id));
    assert!(reply.controlled_devices.contains(&reported_id));

    sync(
        &mut dir,
        &host_token,
        host(true, vec![report(Phase::Finished)]),
    );
    assert_eq!(
        sync(&mut dir, &controller, SyncRequest::default()).controlled_devices,
        [reported_id]
    );
    sync(&mut dir, &reported, host(true, vec![]));
    assert!(sync(&mut dir, &controller, SyncRequest::default())
        .controlled_devices
        .is_empty());
}

#[test]
fn device_update_retry_requires_fresh_intent_and_a_failed_attempt() {
    let now = Instant::now();
    let mut dir = directory(vec![], vec![]);
    let caller = token(&mut dir, 1);
    let target = token(&mut dir, 1);
    let target_id = update_device_id(&dir, &target);
    update_sync(&mut dir, &target, None, None, true, now);
    update_sync(&mut dir, &caller, Some(&target_id), None, false, now);
    let first = update_sync(&mut dir, &target, None, None, true, now)
        .update_request
        .unwrap();
    update_sync(&mut dir, &target, None, Some((&first, "failed")), true, now);

    let held = update_sync(&mut dir, &caller, Some(&target_id), None, false, now);
    assert_eq!(held.update_status[&target_id], "failed");
    assert!(update_sync(&mut dir, &target, None, None, true, now)
        .update_request
        .is_none());

    let retry_at = now + Duration::from_secs(1);
    update_sync(&mut dir, &caller, None, None, false, retry_at);
    let retry = update_sync(&mut dir, &caller, Some(&target_id), None, false, retry_at);
    assert_eq!(retry.update_status[&target_id], "queued");
    let new_id = update_sync(
        &mut dir,
        &target,
        None,
        Some((&first, "failed")),
        true,
        retry_at,
    )
    .update_request
    .unwrap();
    assert_ne!(new_id, first);

    update_sync(
        &mut dir,
        &target,
        None,
        Some((&new_id, "updated")),
        true,
        retry_at,
    );
    update_sync(&mut dir, &caller, None, None, false, retry_at);
    let denied = update_sync(&mut dir, &caller, Some(&target_id), None, false, retry_at);
    assert_eq!(denied.update_status[&target_id], "updated");
    assert!(update_sync(&mut dir, &target, None, None, true, retry_at)
        .update_request
        .is_none());
    update_sync(
        &mut dir,
        &target,
        None,
        Some((&new_id, "failed")),
        true,
        retry_at,
    );
    assert_eq!(
        update_sync(&mut dir, &caller, None, None, false, retry_at).update_status[&target_id],
        "failed"
    );
}

#[test]
fn device_update_restart_waits_only_for_acknowledged_tasks_until_the_original_deadline() {
    for (state, elapsed, expected) in [
        (None, 20, None),
        (Some("checking"), 20, Some("current")),
        (Some("updating"), 89, Some("current")),
        (Some("updating"), 90, None),
        (Some("current"), 20, None),
    ] {
        let now = Instant::now();
        let mut dir = directory(vec![], vec![]);
        let caller = token(&mut dir, 1);
        let target = token(&mut dir, 1);
        let target_id = update_device_id(&dir, &target);
        update_sync(&mut dir, &target, None, None, true, now);
        update_sync(&mut dir, &caller, Some(&target_id), None, false, now);
        let id = update_sync(&mut dir, &target, None, None, true, now)
            .update_request
            .unwrap();
        if let Some(state) = state {
            update_sync(&mut dir, &target, None, Some((&id, state)), true, now);
        }

        // Keep the requester online while the target process is absent.
        for seconds in (10..elapsed).step_by(10) {
            let time = now + Duration::from_secs(seconds);
            dir.refresh_authorizations(time, |_| true);
            let reply = update_sync(&mut dir, &caller, None, None, false, time);
            if seconds >= OFFLINE_AFTER.as_secs() {
                assert!(!dir.sessions.contains_key(&target_id));
                assert!(!reply.update_devices.contains(&target_id));
                if matches!(state, Some("checking" | "updating")) {
                    assert_eq!(
                        reply.update_status.get(&target_id).map(String::as_str),
                        state
                    );
                }
            }
        }

        let returned = now + Duration::from_secs(elapsed);
        assert!(update_sync(&mut dir, &target, None, None, true, returned)
            .update_request
            .is_none());
        let receipt = update_sync(
            &mut dir,
            &target,
            None,
            Some((&id, "current")),
            true,
            returned,
        );
        assert!(receipt.update_request.is_none());
        let status = update_sync(&mut dir, &caller, None, None, false, returned).update_status;
        assert_eq!(status.get(&target_id).map(String::as_str), expected);
    }
}

#[test]
fn device_update_offline_receipt_is_removed_on_logout_or_revocation() {
    for revoke in ["logout", "admin", "store", "rotation"] {
        let now = Instant::now();
        let mut dir = directory(vec![], vec![]);
        let caller = token(&mut dir, 1);
        let target = token(&mut dir, 1);
        let target_id = update_device_id(&dir, &target);
        update_sync(&mut dir, &target, None, None, true, now);
        update_sync(&mut dir, &caller, Some(&target_id), None, false, now);
        let id = update_sync(&mut dir, &target, None, None, true, now)
            .update_request
            .unwrap();
        update_sync(&mut dir, &target, None, Some((&id, "updating")), true, now);

        update_sync(
            &mut dir,
            &caller,
            None,
            None,
            false,
            now + Duration::from_secs(10),
        );
        let offline = now + OFFLINE_AFTER;
        dir.tick(offline);
        assert!(!dir.sessions.contains_key(&target_id));
        assert!(dir.device_updates.contains_key(&target_id));
        match revoke {
            "logout" => dir.logout(&target).unwrap(),
            "admin" => assert!(dir.revoke_device(&target_id, offline, "admin").unwrap()),
            "store" => {
                assert!(dir.store.revoke(&target_id, "device_revoked").unwrap());
                dir.refresh_authorizations(offline, |_| true);
            }
            "rotation" => {
                let replacement = random_secret();
                assert_eq!(
                    dir.rotate_token(&target, &replacement, |_| true).unwrap(),
                    RotateStatus::Success
                );
                assert!(update_sync(
                    &mut dir,
                    &replacement,
                    None,
                    Some((&id, "current")),
                    true,
                    offline
                )
                .update_request
                .is_none());
            }
            _ => unreachable!(),
        }
        assert!(dir.device_updates.is_empty(), "{revoke}");
        assert!(update_sync(&mut dir, &caller, None, None, false, offline)
            .update_status
            .is_empty());
    }
}

#[test]
fn device_management_is_owner_scoped_and_revokes_exact_registration() {
    use rcremote::hub::{DeviceSelection, DeviceHardware};
    let mut dir = directory(Vec::new(), Vec::new());
    let (owner, own_id) = enroll_host(&mut dir, 42, true);
    let (target, id) = enroll_host(&mut dir, 42, true);
    let (other, other_id) = enroll_host(&mut dir, 42, true);
    let guest = token(&mut dir, 17);
    let now = Instant::now();
    let mut selection = DeviceSelection { id: own_id, online: true };
    assert!(dir.manage_device(&owner, &selection, true, |_| true, now).unwrap().is_none());
    selection.id = id.clone();
    for remove in [false, true] {
        assert!(dir.manage_device(&guest, &selection, remove, |_| true, now).unwrap().is_none());
        assert!(dir.manage_device(&owner, &selection, remove, |_| false, now).unwrap().is_none());
    }
    dir.sessions.remove(&id);
    let mut req = host(true, Vec::new());
    req.device_cards = Some(DeviceCardRequest {
        hardware: Some(DeviceHardware { gpu: "Test GPU".into(), ..Default::default() }),
        ..Default::default()
    });
    sync(&mut dir, &target, req);
    let details = dir.manage_device(&owner, &selection, false, |_| true, now).unwrap().unwrap();
    assert_eq!(details.hardware.unwrap().gpu, "Test GPU");
    assert!(details.online);
    selection.online = false;
    assert!(dir.manage_device(&owner, &selection, true, |_| true, now).unwrap().is_none());
    selection.online = true;
    assert!(dir.manage_device(&owner, &selection, true, |_| true, now).unwrap().is_some());
    assert!(!dir.sessions.contains_key(&id));
    assert!(dir.forced_signout(&target).unwrap());
    assert!(!dir.forced_signout(&other).unwrap());
    assert!(dir.sync(&target, SyncRequest::default(), Instant::now(), |_| true).unwrap().is_none());
    assert!(dir.store.user(&token_hash(&other)).unwrap().is_some());
    assert!(dir.sessions.contains_key(&other_id));
    dir.sessions.remove(&other_id);
    selection.id = other_id;
    selection.online = false;
    assert!(dir.manage_device(&owner, &selection, true, |_| true, now).unwrap().is_some());
    assert!(dir.store.user(&token_hash(&other)).unwrap().is_none());
}
