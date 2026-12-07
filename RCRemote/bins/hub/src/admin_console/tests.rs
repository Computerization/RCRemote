use crate::directory::{Directory, Node, RelayPolicy};
use crate::store::{token_hash, Store};
use crate::{router, App};
use reqwest::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE};
use reqwest::{Method, RequestBuilder, StatusCode};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ADMIN_KEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_KEY: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const DEVICE_ID: &str = "11111111111111111111111111111111";
const OTHER_DEVICE_ID: &str = "22222222222222222222222222222222";
const DEVICE_TOKEN: &str = "33333333333333333333333333333333";
const OTHER_DEVICE_TOKEN: &str = "44444444444444444444444444444444";
const OWNER_ID: u64 = 9_007_199_254_740_993;
const VIP_ID: u64 = 9_007_199_254_740_995;

struct TestHub {
    base: String,
    http: reqwest::Client,
    directory: Arc<Mutex<Directory>>,
    server: tokio::task::JoinHandle<()>,
}

impl TestHub {
    async fn start(admin_enabled: bool) -> Self {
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
        policy.accounts.owner_github_user = Some(OWNER_ID);
        policy.accounts.vip_github_users.insert(VIP_ID);
        let node = Node {
            config: serde_json::from_value(json!({
                "id": "fixture-relay",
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
            health: None,
        };
        let directory = Arc::new(Mutex::new(Directory::new(
            store,
            vec![node],
            Vec::new(),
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
            github_users: Arc::default(),
            allow_any_github_user: false,
            admin_hash: admin_enabled.then(|| token_hash(ADMIN_KEY)),
            join_hash: Some(token_hash(OTHER_KEY)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api/v1/admin", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });
        Self {
            base,
            http,
            directory,
            server,
        }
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
async fn overview_and_revoke_require_the_admin_key() {
    let hub = TestHub::start(true).await;
    let device_path = format!("devices/{DEVICE_ID}");
    for (method, path) in [(Method::GET, "overview"), (Method::DELETE, &device_path)] {
        for key in [None, Some("malformed"), Some(OTHER_KEY)] {
            let response = hub.request(method.clone(), path, key).send().await.unwrap();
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
async fn overview_reports_policy_and_revoke_removes_the_device_and_audits_once() {
    let hub = TestHub::start(true).await;
    let before = hub.overview().await;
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
    assert_eq!(audit[0]["target"], DEVICE_ID);
}

#[tokio::test]
async fn console_and_admin_operations_are_hidden_without_a_configured_key() {
    let hub = TestHub::start(false).await;
    let device_path = format!("devices/{DEVICE_ID}");
    for (method, path) in [
        (Method::GET, "console"),
        (Method::GET, "console/panel.css"),
        (Method::GET, "console/panel.js"),
        (Method::GET, "overview"),
        (Method::DELETE, &device_path),
    ] {
        let response = hub
            .request(method.clone(), path, Some(ADMIN_KEY))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }
    assert!(hub.registered(DEVICE_TOKEN));
}
