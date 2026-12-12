use crate::directory::{AccessRule, Directory, Node, RelayPolicy};
use crate::store::{token_hash, Store};
use crate::{router, App};
use rcremote::hub::{
    ConnectRequest, ConnectionMethod, HostOffer, Outgoing, Phase, Report, SyncReply, SyncRequest,
};
use reqwest::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE};
use reqwest::{Method, RequestBuilder, StatusCode};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ADMIN_KEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_KEY: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OPERATIONS_KEY: &str = "dddddddddddddddddddddddddddddddd";
const OPERATIONS_TOKEN: &str = "rcr-ops-dddddddddddddddddddddddddddddddd";
const DIAGNOSTICS_TOKEN: &str = "rcr-metrics-cccccccccccccccccccccccccccccccc";
const DEVICE_ID: &str = "11111111111111111111111111111111";
const OTHER_DEVICE_ID: &str = "22222222222222222222222222222222";
const DEVICE_TOKEN: &str = "33333333333333333333333333333333";
const OTHER_DEVICE_TOKEN: &str = "44444444444444444444444444444444";
const RELAY_ID: &str = "fixture-relay";
const TERMINAL_MESSAGE: &str = "已断开远程会话";
const OWNER_ID: u64 = 9_007_199_254_740_993;
const ACCOUNT_ADMIN_ID: u64 = 347_146_694;
const VIP_ID: u64 = 9_007_199_254_740_995;

mod accounts;
mod telemetry;
mod removals;

fn fixture_node() -> Node {
    Node {
        config: serde_json::from_value(json!({
            "id": RELAY_ID,
            "address": "relay.example.invalid:9100",
            "region": "TEST",
            "country": "CN",
            "city": "Shanghai",
            "capacity": 4,
            "ingress_mbps": 100,
            "egress_mbps": 75,
            "key_file": "unused"
        }))
        .unwrap(),
        root_key: rcremote::relay::random_secret(),
        health: Some(rcremote::relay::ManagedHealth {
            capacity: 8,
            active: 0,
            waiting: 0,
            version: rcremote::VERSION_STR.into(),
        }),
    }
}

struct TestHub {
    base: String,
    http: reqwest::Client,
    directory: Arc<Mutex<Directory>>,
    server: tokio::task::JoinHandle<()>,
    app: App,
}

impl TestHub {
    async fn start(admin_enabled: bool) -> Self {
        Self::start_with_admin_auth(admin_enabled, admin_enabled).await
    }

    async fn start_with_admin_auth(key_enabled: bool, accounts_enabled: bool) -> Self {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        store
            .enroll(DEVICE_ID, OWNER_ID, "owner", DEVICE_TOKEN)
            .unwrap();
        store.rename(DEVICE_ID, "Office");
        store
            .enroll(OTHER_DEVICE_ID, VIP_ID, "vip", OTHER_DEVICE_TOKEN)
            .unwrap();

        let mut policy = RelayPolicy::default();
        policy.scheduling.admission_percent = 91;
        policy.scheduling.headroom_percent = 17;
        policy.accounts.owner_github_user = accounts_enabled.then_some(OWNER_ID);
        policy.accounts.vip_github_users.insert(VIP_ID);
        let directory = Arc::new(Mutex::new(Directory::new(
            store,
            vec![fixture_node()],
            vec![AccessRule {
                controller: OWNER_ID,
                host_owner: VIP_ID,
                controller_device: None,
                host_device: None,
            }],
            true,
            24_000,
            policy,
        )));
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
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
            github_users: Arc::new([OWNER_ID, VIP_ID, ACCOUNT_ADMIN_ID].into_iter().collect()),
            admin_github_users: Arc::new(
                accounts_enabled.then_some(ACCOUNT_ADMIN_ID).into_iter().collect(),
            ),
            admin_logins: Arc::default(),
            allow_any_github_user: false,
            diagnostics_reader: key_enabled.then(|| token_hash("cccccccccccccccccccccccccccccccc")),
            operations_reader: key_enabled.then(|| token_hash(OPERATIONS_KEY)),
            admin_hash: key_enabled.then(|| token_hash(ADMIN_KEY)),
            join_hash: Some(token_hash(OTHER_KEY)),
            geoip: None,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api/v1/admin", listener.local_addr().unwrap());
        let router = router(app.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap() });
        Self {
            base,
            http,
            directory,
            server,
            app,
        }
    }

    fn admin_token(&self, id: u64, now: Instant) -> Result<String, axum::http::StatusCode> {
        let reply = super::login::finish(&self.app, crate::oauth::VerifiedIdentity {
            github_id: id,
            account: format!("fixture-{id}"),
            display_name: String::new(),
        }, now)?;
        let rcremote::hub::LoginReply::Authorized { token, .. } = reply else { unreachable!() };
        Ok(token)
    }

    fn request(&self, method: Method, path: &str, key: Option<&str>) -> RequestBuilder {
        let request = self.http.request(method, format!("{}/{path}", self.base));
        match key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    }

    async fn overview(&self) -> Value {
        let response = self
            .request(Method::GET, "overview", Some(ADMIN_KEY))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        response.json().await.unwrap()
    }

    fn registered(&self, token: &str) -> bool {
        self.directory
            .lock()
            .unwrap()
            .store
            .user(&token_hash(token))
            .unwrap()
            .is_some()
    }

    fn sync(&self, token: &str, mut request: SyncRequest) -> SyncReply {
        request.protocol = rcremote::quic::VERSION;
        self.directory
            .lock()
            .unwrap()
            .sync(token, request, Instant::now(), |_| true)
            .unwrap()
            .unwrap()
    }

    fn controller_sync(&self, mut request: SyncRequest) -> SyncReply {
        request.name = "Office".into();
        request.multi_session = true;
        self.sync(DEVICE_TOKEN, request)
    }

    fn host_sync(&self, reports: Vec<Report>) -> SyncReply {
        self.sync(
            OTHER_DEVICE_TOKEN,
            SyncRequest {
                name: "Studio".into(),
                can_host: true,
                allow_cross_account: true,
                direct_addresses: vec!["192.0.2.5:9100".parse().unwrap()],
                reports,
                ..Default::default()
            },
        )
    }

    fn start_relay_session(&self) -> HostOffer {
        self.host_sync(vec![]);
        self.controller_sync(SyncRequest {
            connect_many: vec![connect_request(1, ConnectionMethod::Relay)],
            ..Default::default()
        });
        let offer = self.host_sync(vec![]).offers.remove(0);
        self.host_sync(vec![Report {
            offer_id: offer.id.clone(),
            phase: Phase::Ready,
            public_key: Some([8; 32]),
        }]);
        self.controller_sync(SyncRequest::default());
        self.host_sync(vec![Report {
            offer_id: offer.id.clone(),
            phase: Phase::Active,
            public_key: None,
        }]);
        offer
    }
}

fn connect_request(key: u8, method: ConnectionMethod) -> ConnectRequest {
    ConnectRequest {
        target: OTHER_DEVICE_ID.into(),
        target_epoch: None,
        public_key: [key; 32],
        bitrate_kbps: 10_000,
        relay_only: false,
        connection_method: method,
        relay_node: (method == ConnectionMethod::Relay).then(|| RELAY_ID.into()),
    }
}

fn management_routes() -> [(Method, String); 5] {
    [
        (Method::GET, "overview".into()),
        (Method::DELETE, format!("devices/{DEVICE_ID}")),
        (Method::POST, format!("devices/{DEVICE_ID}/disconnect")),
        (Method::DELETE, format!("sessions/{DEVICE_ID}")),
        (Method::PATCH, format!("relays/{RELAY_ID}")),
    ]
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[tokio::test]
async fn public_console_assets_are_uncached_and_have_a_restrictive_csp() {
    let hub = TestHub::start(true).await;
    for (path, mime) in [
        ("console", "text/html"),
        ("console/panel.css", "text/css"),
        ("console/panel.js", "text/javascript"),
        ("console/directory.js", "text/javascript"),
        ("console/list-collapse.js", "text/javascript"),
    ] {
        let response = hub.request(Method::GET, path, None).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let headers = response.headers();
        let content_type = headers[CONTENT_TYPE].to_str().unwrap();
        assert_eq!(content_type.split(';').next(), Some(mime), "{path}");
        assert_eq!(headers[CACHE_CONTROL], "no-store", "{path}");
        let csp = headers[CONTENT_SECURITY_POLICY].to_str().unwrap();
        let directives: Vec<_> = csp.split(';').map(str::trim).collect();
        for directive in [
            "default-src 'none'",
            "style-src 'self'",
            "script-src 'self'",
            "connect-src 'self'",
            "frame-ancestors 'none'",
            "base-uri 'none'",
            "form-action 'none'",
        ] {
            assert!(
                directives.contains(&directive),
                "{path} missing {directive}"
            );
        }
        let body = response.text().await.unwrap();
        assert!(!body.trim().is_empty(), "{path}");
        if path == "console" {
            assert!(body.contains("panel.css"));
            assert!(body.contains("panel.js"));
        }
    }
}

#[tokio::test]
async fn live_management_rejects_missing_or_invalid_credentials() {
    let hub = TestHub::start(true).await;
    for (method, path) in management_routes() {
        for key in [None, Some("malformed"), Some(OTHER_KEY)] {
            let response = hub
                .request(method.clone(), &path, key)
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
    }
    assert!(hub.registered(DEVICE_TOKEN));
    assert_eq!(hub.overview().await["audit"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn scoped_management_access_matrix() {
    let hub = TestHub::start(true).await;
    let credentials = [
        (Some(ADMIN_KEY), [true, true, true]),
        (Some(OPERATIONS_TOKEN), [false, true, true]),
        (Some(DIAGNOSTICS_TOKEN), [false, false, true]),
        (Some(OPERATIONS_KEY), [false, false, false]),
        (Some(OTHER_KEY), [false, false, false]),
        (Some(DEVICE_TOKEN), [false, false, false]),
        (Some("rcr-ops-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), [false, false, false]),
        (Some("rcr-ops-cccccccccccccccccccccccccccccccc"), [false, false, false]),
        (Some("rcr-metrics-dddddddddddddddddddddddddddddddd"), [false, false, false]),
        (Some("rcr-ops-invalid"), [false, false, false]),
        (None, [false, false, false]),
    ];
    for (key, expected) in credentials {
        for (path, allowed) in ["overview?compact=true", "relays", "telemetry?hours=6"]
            .into_iter()
            .zip(expected)
        {
            let response = hub.request(Method::GET, path, key).send().await.unwrap();
            assert_eq!(
                response.status(),
                if allowed { StatusCode::OK } else { StatusCode::UNAUTHORIZED },
                "{path} and {key:?}"
            );
        }
    }

    let scoped = hub.request(Method::GET, "relays", Some(OPERATIONS_TOKEN)).send().await.unwrap();
    assert_eq!(scoped.headers()[CACHE_CONTROL], "no-store");
    let health: Value = scoped.json().await.unwrap();
    assert_eq!(health["version"], rcremote::VERSION_STR);
    let relay = health["relays"][0].as_object().unwrap();
    assert_eq!(relay["id"], RELAY_ID);
    assert_eq!(
        relay.keys().map(String::as_str).collect::<std::collections::BTreeSet<_>>(),
        [
            "id", "enabled", "healthy", "version", "percent", "online", "accepting",
            "effective_room_capacity", "occupied_rooms", "reserved_sessions", "reserved_kbps",
            "probe_state",
        ].into_iter().collect()
    );

    for key in [OPERATIONS_TOKEN, DIAGNOSTICS_TOKEN] {
        for path in ["users", "devices", "relay-updates", "relay-versions"] {
            let response = hub.request(Method::GET, path, Some(key)).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
        for (method, path, body) in [
            (Method::POST, "telemetry".into(), Some(json!({"enabled": true}))),
            (Method::POST, "telemetry".into(), Some(json!({"clear": true}))),
            (Method::PATCH, format!("users/{VIP_ID}"), Some(json!({"status": "suspended"}))),
            (Method::DELETE, format!("devices/{DEVICE_ID}"), None),
            (Method::POST, format!("devices/{DEVICE_ID}/disconnect"), None),
            (Method::DELETE, format!("sessions/{DEVICE_ID}"), None),
            (Method::PATCH, format!("relays/{RELAY_ID}"), Some(json!({"enabled": false}))),
            (Method::PATCH, "policy".into(), Some(json!({"admission_percent": 90}))),
            (Method::POST, format!("relays/{RELAY_ID}/removal/prepare"), None),
            (Method::POST, format!("relays/{RELAY_ID}/removal"), Some(json!({"confirmation": "invalid"}))),
            (Method::POST, format!("relay-updates/{RELAY_ID}"), Some(json!({"version": "9.9.9"}))),
            (Method::DELETE, format!("relay-updates/{RELAY_ID}"), None),
        ] {
            let mut request = hub.request(method.clone(), &path, Some(key));
            if let Some(body) = body {
                request = request.json(&body);
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
        }
    }

    for path in ["telemetry", &format!("relay-updates/{RELAY_ID}")] {
        for (key, expected) in [
            (OPERATIONS_TOKEN, StatusCode::UNAUTHORIZED),
            (ADMIN_KEY, StatusCode::BAD_REQUEST),
        ] {
            let response = hub
                .request(Method::POST, path, Some(key))
                .header(CONTENT_TYPE, "application/json")
                .body("{")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{path}");
        }
    }
    for (key, expected) in [
        (OTHER_KEY, StatusCode::UNAUTHORIZED),
        (OPERATIONS_TOKEN, StatusCode::BAD_REQUEST),
    ] {
        let response = hub
            .request(Method::GET, "telemetry?hours=invalid", Some(key))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    for path in ["overview?compact=true", "relays", "telemetry"] {
        let mut headers = reqwest::header::HeaderMap::new();
        for token in [ADMIN_KEY, OPERATIONS_TOKEN] {
            headers.append(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
        }
        let response = hub
            .request(Method::GET, path, None)
            .headers(headers)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    assert!(hub.registered(DEVICE_TOKEN));
    assert_eq!(hub.overview().await["audit"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn overview_reports_policy_and_revoke_removes_the_device_and_audits_once() {
    let hub = TestHub::start(true).await;
    let before = hub.overview().await;
    assert_eq!(before["sessions"], json!([]));
    assert_eq!(before["version"], rcremote::VERSION_STR);
    assert_eq!(before["admission_percent"], 91);
    assert_eq!(before["headroom_percent"], 17);
    assert_eq!(before["member_max_kbps"], 24_000);
    assert_eq!(before["vip_max_kbps"], 100_000);
    assert_eq!(before["owner_github_user"], json!(OWNER_ID.to_string()));
    assert_eq!(before["vip_github_users"], json!([VIP_ID.to_string()]));
    assert_eq!(before["relays"][0]["id"], "fixture-relay");
    let devices = before["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 2);
    let device = devices
        .iter()
        .find(|device| device["id"] == DEVICE_ID)
        .unwrap();
    assert_eq!(device["account"], json!(OWNER_ID.to_string()));
    assert_eq!(device["name"], "Office");
    assert_eq!(before["audit"][0]["action"], "device_enrolled");

    let device_path = format!("devices/{DEVICE_ID}");
    for expected in [StatusCode::NO_CONTENT, StatusCode::NOT_FOUND] {
        let response = hub
            .request(Method::DELETE, &device_path, Some(ADMIN_KEY))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }

    assert!(!hub.registered(DEVICE_TOKEN));
    assert!(hub.registered(OTHER_DEVICE_TOKEN));
    let after = hub.overview().await;
    let devices = after["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["id"], OTHER_DEVICE_ID);
    let audit = after["audit"].as_array().unwrap();
    assert_eq!(audit.len(), 3);
    assert_eq!(audit[0]["action"], "device_revoked");
    assert_eq!(audit[0]["actor"], "admin");
    assert_eq!(audit[0]["target"], DEVICE_ID);
}

#[tokio::test]
async fn console_and_admin_operations_are_hidden_without_configured_admin_auth() {
    let hub = TestHub::start(false).await;
    let assets = ["console", "console/panel.css", "console/panel.js", "console/login.js"];
    for (method, path) in management_routes()
        .into_iter()
        .chain(assets.into_iter().map(|path| (Method::GET, path.into())))
    {
        let response = hub
            .request(method.clone(), &path, Some(ADMIN_KEY))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }
    assert!(hub.registered(DEVICE_TOKEN));
}

#[tokio::test]
async fn overview_and_terminate_cover_both_routes_of_a_session() {
    let hub = TestHub::start(true).await;
    let offer = hub.start_relay_session();
    let request = connect_request(2, ConnectionMethod::Direct);
    let switches = BTreeMap::from([(offer.id.clone(), request)]);
    hub.controller_sync(SyncRequest {
        route_switches: switches.clone(),
        ..Default::default()
    });
    assert_eq!(hub.host_sync(vec![]).offers.len(), 2);

    let snapshot = hub.overview().await;
    let [session] = snapshot["sessions"].as_array().unwrap().as_slice() else {
        panic!("expected one logical session");
    };
    let id = session["id"].as_str().unwrap();
    assert_ne!(id, offer.id);
    assert!(session["duration_seconds"].is_u64());
    assert_eq!(
        *session,
        json!({
            "id": id,
            "controller": "Office",
            "controller_id": DEVICE_ID,
            "host": "Studio",
            "host_id": OTHER_DEVICE_ID,
            "route": "relay",
            "relay_id": RELAY_ID,
            "state": "active",
            "bitrate_kbps": 10_000,
            "duration_seconds": session["duration_seconds"],
        })
    );
    let response_text = snapshot.to_string();
    let rcremote::hub::Path::Relay { room, .. } = &offer.path else {
        panic!("expected relay route");
    };
    let root_key = hub.directory.lock().unwrap().nodes[0].root_key.clone();
    for secret in [
        root_key.as_str(),
        room,
        &offer.id,
        offer.registration_key.as_deref().unwrap(),
        DEVICE_TOKEN,
        OTHER_DEVICE_TOKEN,
        ADMIN_KEY,
    ] {
        assert!(!response_text.contains(secret));
    }

    for expected in [StatusCode::NO_CONTENT, StatusCode::NOT_FOUND] {
        let response = hub
            .request(Method::DELETE, &format!("sessions/{id}"), Some(ADMIN_KEY))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    let after = hub.overview().await;
    assert_eq!(after["sessions"], json!([]));
    assert_eq!(after["relays"][0]["reserved_kbps"], 0);
    assert_eq!(after["audit"][0]["action"], "session_terminated");
    assert_eq!(after["audit"][0]["actor"], "admin");
    assert_eq!(after["audit"][0]["target"], id);
    assert_eq!(after["audit"][0]["node"], RELAY_ID);
    let controller = hub.controller_sync(SyncRequest {
        route_switches: switches,
        ..Default::default()
    });
    assert!(matches!(
        controller.outgoing_many.get(OTHER_DEVICE_ID),
        Some(Outgoing::Failed { message }) if message == TERMINAL_MESSAGE
    ));
    assert!(hub.host_sync(vec![]).offers.is_empty());
}

#[tokio::test]
async fn device_disconnect_preserves_login_and_rejects_automatic_reconnect() {
    let hub = TestHub::start(true).await;
    let offer = hub.start_relay_session();
    let response = hub
        .request(
            Method::POST,
            &format!("devices/{OTHER_DEVICE_ID}/disconnect"),
            Some(ADMIN_KEY),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(hub.registered(OTHER_DEVICE_TOKEN));
    assert!(hub.host_sync(vec![]).offers.is_empty());
    let report = Report {
        offer_id: offer.id,
        phase: Phase::Finished,
        public_key: None,
    };
    let controller = hub.controller_sync(SyncRequest {
        reports: vec![report],
        cancel_targets: vec![OTHER_DEVICE_ID.into()],
        connect_many: vec![connect_request(2, ConnectionMethod::Auto)],
        ..Default::default()
    });
    assert!(matches!(
        controller.outgoing_many.get(OTHER_DEVICE_ID),
        Some(Outgoing::Failed { message }) if message == TERMINAL_MESSAGE
    ));
    let legacy_controller = hub.sync(
        DEVICE_TOKEN,
        SyncRequest {
            cancel: true,
            connect_to: Some(connect_request(3, ConnectionMethod::Auto)),
            ..Default::default()
        },
    );
    assert!(matches!(
        legacy_controller.outgoing,
        Some(Outgoing::Failed { message }) if message == TERMINAL_MESSAGE
    ));
    let after = hub.overview().await;
    assert_eq!(after["sessions"], json!([]));
    assert_eq!(after["audit"][0]["action"], "device_disconnected");
    assert_eq!(after["audit"][0]["target"], OTHER_DEVICE_ID);
}

#[tokio::test]
async fn revoking_an_online_device_releases_its_sessions_before_the_next_refresh() {
    let hub = TestHub::start(true).await;
    hub.start_relay_session();
    let response = hub
        .request(
            Method::DELETE,
            &format!("devices/{OTHER_DEVICE_ID}"),
            Some(ADMIN_KEY),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let after = hub.overview().await;
    assert_eq!(after["sessions"], json!([]));
    assert_eq!(after["relays"][0]["reserved_sessions"], 0);
    assert!(after["audit"].as_array().unwrap().iter().any(|event| {
        event["action"] == "connection_lease_ended" && event["target"] == OTHER_DEVICE_ID
    }));
    assert!(!hub.registered(OTHER_DEVICE_TOKEN));
    assert!(matches!(
        hub.controller_sync(SyncRequest::default())
            .outgoing_many
            .get(OTHER_DEVICE_ID),
        Some(Outgoing::Failed { .. })
    ));
}

#[tokio::test]
async fn relay_patch_validates_and_pauses_admission_without_removing_rooms() {
    let hub = TestHub::start(true).await;
    let offer = hub.start_relay_session();
    let path = format!("relays/{RELAY_ID}");

    for (body, expected) in [
        (json!({}), StatusCode::BAD_REQUEST),
        (json!({"display": {}}), StatusCode::BAD_REQUEST),
        (
            json!({"enabled": false, "capacity": 0}),
            StatusCode::BAD_REQUEST,
        ),
        (json!({"egress_mbps": 100001}), StatusCode::BAD_REQUEST),
        (json!({"country": "cn"}), StatusCode::BAD_REQUEST),
        (
            json!({"display": {"city_en": "Tokyo\n"}}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"root_key": OTHER_KEY}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let response = hub
            .request(Method::PATCH, &path, Some(ADMIN_KEY))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{body}");
    }
    let missing = hub
        .request(Method::PATCH, "relays/missing", Some(ADMIN_KEY))
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let before = hub.overview().await;
    assert_eq!(before["relays"][0]["enabled"], true);
    assert_eq!(before["relays"][0]["capacity"], 4);
    let response = hub
        .request(Method::PATCH, &path, Some(ADMIN_KEY))
        .json(&json!({
            "enabled": false,
            "ingress_mbps": 128,
            "egress_mbps": 120,
            "capacity": 6,
            "allow_updates": true,
            "priority": 2,
            "city": "东京",
            "country": "JP",
            "region": "JP-TOKYO",
            "display": {"name_en": "Tokyo 2", "name_zh": "东京2", "sequence": 2}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(response.bytes().await.unwrap().is_empty());

    let after = hub.overview().await;
    let relay = &after["relays"][0];
    assert_eq!(relay["enabled"], false);
    assert_eq!(relay["healthy"], true);
    assert_eq!(relay["accepting"], false);
    assert_eq!(relay["ingress_mbps"], 128);
    assert_eq!(relay["egress_mbps"], 120);
    assert_eq!(relay["capacity"], 6);
    assert_eq!(relay["reserved_sessions"], 1);
    assert_eq!(relay["allow_updates"], true);
    assert_eq!(relay["priority"], 2);
    assert_eq!(relay["city"], "东京");
    assert_eq!(relay["country"], "JP");
    assert_eq!(relay["region"], "JP-TOKYO");
    assert_eq!(relay["display"]["name_en"], "Tokyo 2");
    assert_eq!(relay["display"]["name_zh"], "东京2");
    assert_eq!(relay["display"]["sequence"], 2);
    assert_eq!(after["sessions"][0]["state"], "active");
    assert_eq!(after["audit"][0]["action"], "relay_config_updated");
    assert_eq!(after["audit"][0]["actor"], "admin");
    assert_eq!(after["audit"][0]["node"], RELAY_ID);
    assert_eq!(
        after["audit"].as_array().unwrap().len(),
        before["audit"].as_array().unwrap().len() + 1
    );

    let controller = hub.controller_sync(SyncRequest {
        route_switches: BTreeMap::from([(
            offer.id.clone(),
            connect_request(2, ConnectionMethod::Relay),
        )]),
        ..Default::default()
    });
    assert!(controller.relays.is_empty());
    assert!(matches!(
        controller.outgoing_many.get(&rcremote::hub::switch_slot(&offer.id)),
        Some(Outgoing::Failed { message }) if message.contains("停用")
    ));
    let [retained]: [HostOffer; 1] = hub
        .host_sync(vec![])
        .offers
        .try_into()
        .ok()
        .expect("retained original room");
    assert_eq!(retained.id, offer.id);
}

#[test]
fn relay_overrides_merge_and_restore_only_touched_fields_after_restart() {
    let temp = std::env::temp_dir().join(format!(
        "rcrhub-overrides-{}",
        rcremote::relay::random_secret()
    ));
    std::fs::create_dir(&temp).unwrap();
    let database = temp.join("hub.sqlite");
    let open = |node| {
        Directory::new(
            Store::open(&database).unwrap(),
            vec![node],
            vec![],
            true,
            24_000,
            RelayPolicy::default(),
        )
    };
    {
        let mut directory = open(fixture_node());
        for patch in [
            json!({"enabled": false, "capacity": 5, "display": {"name_en": "Tokyo 1"}}),
            json!({"egress_mbps": 80, "display": {"city_en": "Tokyo"}}),
        ] {
            directory
                .patch_relay(RELAY_ID, serde_json::from_value(patch).unwrap(), "admin")
                .unwrap();
        }
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_audit BEFORE INSERT ON audit
             BEGIN SELECT RAISE(ABORT, 'test audit failure'); END;",
            )
            .unwrap();
        let patch = serde_json::from_value(json!({"enabled": true, "egress_mbps": 50})).unwrap();
        assert!(matches!(
            directory.patch_relay(RELAY_ID, patch, "admin"),
            Err(crate::directory::RelayPatchError::Database(_))
        ));
        assert!(!directory.nodes[0].config.enabled);
        assert_eq!(directory.nodes[0].config.egress_mbps, 80);
    }
    {
        let mut node = fixture_node();
        node.config.ingress_mbps = 250;
        node.config.public.display.name_zh = "东京1".into();
        let mut directory = open(node);
        directory.load_relay_overrides().unwrap();
        let config = &directory.nodes[0].config;
        assert!(!config.enabled);
        assert_eq!(config.capacity, 5);
        assert_eq!(config.ingress_mbps, 250);
        assert_eq!(config.egress_mbps, 80);
        assert_eq!(config.public.display.name_en, "Tokyo 1");
        assert_eq!(config.public.display.name_zh, "东京1");
        assert_eq!(config.public.display.city_en, "Tokyo");
        assert_eq!(directory.store.recent_audit().unwrap().len(), 2);
    }
    std::fs::remove_dir_all(temp).unwrap();
}

#[tokio::test]
async fn github_admin_requires_a_live_session_and_cannot_grant_itself_privileges() {
    let hub = TestHub::start_with_admin_auth(false, true).await;
    let device = hub
        .directory
        .lock()
        .unwrap()
        .authorize(ACCOUNT_ADMIN_ID, "admin-fixture")
        .unwrap()
        .unwrap();

    let now = Instant::now();
    let admin = hub.admin_token(ACCOUNT_ADMIN_ID, now).unwrap();
    let owner = hub.admin_token(OWNER_ID, now).unwrap();
    assert_eq!(hub.admin_token(VIP_ID, now), Err(StatusCode::FORBIDDEN));
    assert!(!hub.registered(&admin));
    let overview = |token| hub.request(Method::GET, "overview", Some(token));
    let sync = |token| {
        let base = hub.base.strip_suffix("/admin").unwrap();
        hub.http.post(format!("{base}/sync"))
            .bearer_auth(token)
            .json(&SyncRequest::default())
    };
    for (token, administrator) in [
        (device.as_str(), true),
        (DEVICE_TOKEN, true),
        (OTHER_DEVICE_TOKEN, false),
    ] {
        let reply: SyncReply = sync(token).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert_eq!(reply.administrator, administrator);
    }
    let forged_id = overview(OTHER_DEVICE_TOKEN)
        .header("x-github-id", ACCOUNT_ADMIN_ID.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(forged_id.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(overview(&device).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(overview(ADMIN_KEY).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(overview(DEVICE_TOKEN).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(overview(&owner).send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        hub.request(Method::GET, "console/login.js", None).send().await.unwrap().status(),
        StatusCode::OK,
    );

    let users: Value = hub.request(Method::GET, "users", Some(&admin))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let users = users["items"].as_array().unwrap();
    for (id, role, administrator) in [
        (ACCOUNT_ADMIN_ID, "member", true),
        (OWNER_ID, "owner", true),
        (VIP_ID, "vip", false),
    ] {
        let row = users.iter().find(|row| row["github_id"] == id.to_string()).unwrap();
        assert_eq!(row["role"], role);
        assert_eq!(row["administrator"], administrator);
    }

    let admin_path = format!("users/{ACCOUNT_ADMIN_ID}");
    for (path, body, expected) in [
        ("policy", json!({"admin_github_users": [ACCOUNT_ADMIN_ID]}), StatusCode::UNPROCESSABLE_ENTITY),
        ("policy", json!({"owner_github_user": ACCOUNT_ADMIN_ID}), StatusCode::UNPROCESSABLE_ENTITY),
        ("policy", json!({"vip_github_users": [ACCOUNT_ADMIN_ID.to_string()]}), StatusCode::FORBIDDEN),
        (&admin_path, json!({"role": "vip"}), StatusCode::FORBIDDEN),
        (&admin_path, json!({"role": "owner"}), StatusCode::CONFLICT),
    ] {
        let response = hub.request(Method::PATCH, path, Some(&admin)).json(&body).send().await.unwrap();
        assert_eq!(response.status(), expected, "{path}: {body}");
    }
    let response = hub.request(Method::PATCH, "policy", Some(&admin))
        .json(&json!({"admission_percent": 90})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let snapshot: Value = overview(&admin).send().await.unwrap().json().await.unwrap();
    assert_eq!(snapshot["owner_github_user"], json!(OWNER_ID.to_string()));
    assert_eq!(snapshot["audit"][0]["actor"], json!(format!("github:{ACCOUNT_ADMIN_ID}")));

    let patch_status = |status| {
        hub.request(Method::PATCH, &admin_path, Some(&owner))
            .json(&json!({"status": status}))
    };
    assert_eq!(patch_status("suspended").send().await.unwrap().status(), StatusCode::NO_CONTENT);
    assert_eq!(overview(&admin).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(sync(&device).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(hub.admin_token(ACCOUNT_ADMIN_ID, now), Err(StatusCode::FORBIDDEN));
    assert_eq!(patch_status("active").send().await.unwrap().status(), StatusCode::NO_CONTENT);
    assert_eq!(overview(&admin).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);

    let admin = hub.admin_token(ACCOUNT_ADMIN_ID, Instant::now()).unwrap();
    let expired = hub.admin_token(OWNER_ID, Instant::now() - Duration::from_secs(1801)).unwrap();
    assert_eq!(overview(&expired).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(overview(&admin).send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(sync(&admin).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let response = hub.request(Method::POST, "logout", Some(&admin)).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(overview(&admin).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(overview(&owner).send().await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn admin_login_requires_join_code_and_admin_only_login_does_not_enroll_a_device() {
    let hub = TestHub::start(true).await;
    let denied = hub.request(Method::POST, "login", None).send().await.unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let poll = hub.request(Method::POST, "login/poll", None)
        .json(&json!({"id":"unknown"})).send().await.unwrap();
    assert_eq!(poll.headers()[CACHE_CONTROL], "no-store");
    assert!(matches!(poll.json().await.unwrap(), rcremote::hub::LoginReply::Expired));

    let admin = hub.admin_token(ACCOUNT_ADMIN_ID, Instant::now()).unwrap();
    let listed = hub.overview().await;
    assert_eq!(listed["devices"].as_array().unwrap().len(), 2);
    let overview = hub.request(Method::GET, "overview", Some(&admin)).send().await.unwrap();
    assert_eq!(overview.status(), StatusCode::OK);
}
