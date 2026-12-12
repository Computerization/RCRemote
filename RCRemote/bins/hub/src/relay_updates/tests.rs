use super::catalog::{Catalog, CatalogError};
use crate::directory::{Directory, Node, RelayPolicy};
use crate::store::{relay_revocation, token_hash, QueueError, Store};
use crate::{router, App, Config};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use rcremote::relay::random_secret;
use rcremote::relay_update::{
    stable_version, RelayPlatform, RelayUpdateCommand, RelayUpdateReport, RelayUpdateRequest,
    RelayUpdateState,
};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};

fn fixture_manifest() -> String {
    [
        ("a", 101, RelayPlatform::LinuxX64),
        ("b", 202, RelayPlatform::LinuxArm64),
        ("c", 303, RelayPlatform::LinuxArmv7),
        ("d", 404, RelayPlatform::WindowsX64),
    ]
    .iter()
    .map(|(hash, size, platform)| format!("{} {size} {}\n", hash.repeat(64), platform.asset()))
    .collect()
}

fn catalog(version: &str) -> Catalog {
    Catalog::parse(
        version,
        stable_version(version).unwrap(),
        fixture_manifest().as_bytes(),
    )
    .unwrap()
}

fn poll(
    store: &mut Store,
    node: &str,
    version: &str,
    platform: RelayPlatform,
    report: Option<RelayUpdateReport>,
) -> Option<RelayUpdateCommand> {
    store
        .poll_relay_update(
            node,
            &credential(node),
            RelayUpdateRequest {
                version: version.into(),
                platform,
                report,
            },
            stable_version(version).unwrap(),
        )
        .unwrap()
}

fn credential(node: &str) -> [u8; 32] {
    relay_revocation(node, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
}

fn report(id: &str, state: RelayUpdateState) -> Option<RelayUpdateReport> {
    Some(RelayUpdateReport {
        id: id.into(),
        state,
        detail: Some("relay detail".into()),
    })
}

fn status(store: &Store) -> Value {
    serde_json::to_value(store.relay_updates().unwrap()).unwrap()
}

#[test]
fn manifest_requires_exact_assets_lowercase_digests_and_bounded_sizes() {
    let valid = fixture_manifest();
    for invalid in [
        valid.replacen(" 101 ", " 0 ", 1),
        valid.replacen(" 101 ", " 33554433 ", 1),
        valid.replacen(" 101 ", " +101 ", 1),
        valid.replacen('a', "A", 1),
        valid.replacen('a', "", 1),
        valid.replace("rcrrelay-linux-x64", "rcrrelay-linux-armv7"),
        valid.replace(
            "rcrrelay-linux-x64",
            "https://example.org/rcrrelay-linux-x64",
        ),
        valid.lines().skip(1).collect::<Vec<_>>().join("\n"),
        format!("{valid}{}\n", valid.lines().next().unwrap()),
    ] {
        assert!(matches!(
            Catalog::parse("1.2.3", [1, 2, 3], invalid.as_bytes()),
            Err(CatalogError::Invalid)
        ));
    }
    assert_eq!(
        catalog("1.2.3").assets[RelayPlatform::WindowsX64.asset()].size,
        404
    );
}

#[test]
fn sqlite_queue_survives_restart_and_ignores_reports_for_replaced_jobs() {
    use RelayPlatform::LinuxArm64;
    use RelayUpdateState::{Failed, WaitingForIdle};

    let temp = std::env::temp_dir().join(format!("rcrhub-updates-{}", random_secret()));
    std::fs::create_dir(&temp).unwrap();
    let db = temp.join("hub.sqlite3");
    let first = {
        let mut server = Store::open(&db).unwrap();
        let mut cli = Store::open(&db).unwrap();
        let release = catalog("1.10.0");
        assert!(matches!(
            cli.queue_relay_update("east", &credential("east"), &release),
            Err(QueueError::NotPolled)
        ));
        assert!(poll(&mut server, "east", "1.9.9", LinuxArm64, None).is_none());
        cli.queue_relay_update("east", &credential("east"), &release).unwrap();
        let command = poll(&mut server, "east", "1.9.9", LinuxArm64, None).unwrap();
        assert_eq!(command.version, "1.10.0");
        assert_eq!(command.sha256, "b".repeat(64));
        assert_eq!(command.size, 202);
        assert_eq!(
            poll(
                &mut server,
                "east",
                "1.9.9",
                LinuxArm64,
                report(&command.id, WaitingForIdle)
            ),
            Some(command.clone())
        );
        cli.queue_relay_update("east", &credential("east"), &release).unwrap();
        assert_eq!(status(&cli)[0]["state"], "waiting_for_idle");
        command
    };
    {
        let mut server = Store::open(&db).unwrap();
        assert_eq!(status(&server)[0]["detail"], "relay detail");
        assert_eq!(
            poll(&mut server, "east", "1.9.9", LinuxArm64, None),
            Some(first.clone())
        );

        let release = catalog("1.10.1");
        server.queue_relay_update("east", &credential("east"), &release).unwrap();
        let next = poll(
            &mut server,
            "east",
            "1.9.9",
            LinuxArm64,
            report(&first.id, Failed),
        )
        .unwrap();
        assert_ne!(next.id, first.id);
        assert_eq!(status(&server)[0]["state"], "queued");
        assert!(poll(
            &mut server,
            "east",
            "1.9.9",
            LinuxArm64,
            report(&next.id, Failed)
        )
        .is_none());
        assert_eq!(status(&server)[0]["state"], "failed");
        assert!(poll(&mut server, "east", "1.9.9", LinuxArm64, None).is_none());

        server.queue_relay_update("east", &credential("east"), &release).unwrap();
        let retry = poll(&mut server, "east", "1.9.9", LinuxArm64, None).unwrap();
        assert_ne!(retry.id, next.id);
        assert!(poll(
            &mut server,
            "east",
            "1.10.1",
            LinuxArm64,
            report(&retry.id, Failed)
        )
        .is_none());
        assert_eq!(status(&server)[0]["state"], "completed");
        assert!(matches!(
            server.queue_relay_update("east", &credential("east"), &release),
            Err(QueueError::NotNewer)
        ));
        assert!(matches!(
            server.queue_relay_update("east", &credential("east"), &catalog("1.9.9")),
            Err(QueueError::NotNewer)
        ));
    }
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn polls_infer_higher_version_and_never_send_another_platforms_asset() {
    use RelayPlatform::{LinuxX64, WindowsX64};

    let mut store = Store::open(Path::new(":memory:")).unwrap();
    assert!(poll(&mut store, "east", "1.1.0", WindowsX64, None).is_none());
    let release = catalog("1.2.0");
    store.queue_relay_update("east", &credential("east"), &release).unwrap();
    assert!(poll(&mut store, "east", "1.1.0", LinuxX64, None).is_none());
    assert_eq!(status(&store)[0]["state"], "failed");

    store.queue_relay_update("east", &credential("east"), &release).unwrap();
    let command = poll(&mut store, "east", "1.1.0", LinuxX64, None).unwrap();
    assert_eq!(command.size, 101);
    assert!(poll(&mut store, "east", "2.0.0", LinuxX64, None).is_none());
    assert_eq!(status(&store)[0]["state"], "completed");
    assert_eq!(status(&store)[0]["installed_version"], "2.0.0");
}

#[tokio::test]
async fn update_routes_check_node_key_admin_key_and_opt_in() {
    let admin = random_secret();
    let node_key = random_secret();
    let disabled_key = random_secret();
    let mut config: Value = serde_json::from_str(include_str!("../../hub.example.json")).unwrap();
    config["relays"][1]
        .as_object_mut()
        .unwrap()
        .remove("allow_updates");
    let config: Config = serde_json::from_value(config).unwrap();
    let nodes = config
        .relays
        .into_iter()
        .zip([&node_key, &disabled_key])
        .map(|(mut config, key)| {
            if config.public.id == "shanghai-1" {
                config.allow_updates = true;
            }
            Node {
                config,
                root_key: key.clone(),
                health: None,
            }
        })
        .collect();
    let directory = Arc::new(Mutex::new(Directory::new(
        Store::open(Path::new(":memory:")).unwrap(),
        nodes,
        Vec::new(),
        true,
        100_000,
        RelayPolicy::default(),
    )));
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let app = App {
        directory: Arc::clone(&directory),
        pending: Arc::default(),
        oauth_requests: Arc::new(tokio::sync::Semaphore::new(1)),
        http: http.clone(),
        relay_catalog: super::catalog::client().unwrap(),
        github_client_id: config.github_client_id,
        github_users: Arc::new(config.github_users),
        admin_github_users: Arc::default(),
        admin_logins: Arc::default(),
        allow_any_github_user: false,
        diagnostics_reader: None,
        operations_reader: None,
        admin_hash: Some(token_hash(&admin)),
        join_hash: None,
        geoip: None,
    };
    let mut headers = HeaderMap::new();
    for key in [None, Some(&node_key)] {
        if let Some(key) = key {
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {key}").parse().unwrap(),
            );
        }
        let response = super::versions(State(app.clone()), headers.clone())
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });

    let request = json!({"version":"1.1.0", "platform":"windows_x64"});
    let poll_url = format!("{base}/relay/update/shanghai-1");
    let admin_url = format!("{base}/admin/relay-updates");
    let target_url = format!("{admin_url}/shanghai-1");
    let queue = |version: &str| {
        http.post(&target_url)
            .bearer_auth(&admin)
            .json(&json!({"version":version}))
    };
    for key in [&admin, &disabled_key] {
        let response = http
            .post(&poll_url)
            .bearer_auth(key)
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = http
        .get(&admin_url)
        .bearer_auth(&node_key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = http
        .post(format!("{admin_url}/singapore-1"))
        .bearer_auth(&admin)
        .json(&json!({"version":"1.2.0"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = queue("1.2.0-rc.1").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = queue("1.2.0").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = http
        .post(format!("{base}/relay/update/singapore-1"))
        .bearer_auth(&disabled_key)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"command":null})
    );
    assert!(matches!(
        directory
            .lock()
            .unwrap()
            .store
            .queue_relay_update("singapore-1", &credential("singapore-1"), &catalog("1.2.0")),
        Err(QueueError::NotPolled)
    ));

    let response = http
        .post(&poll_url)
        .bearer_auth(&node_key)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"command":null})
    );
    let response = queue("1.1.0").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    directory
        .lock()
        .unwrap()
        .store
        .queue_relay_update("shanghai-1", &credential("shanghai-1"), &catalog("1.2.0"))
        .unwrap();
    let response = http
        .post(&poll_url)
        .bearer_auth(&node_key)
        .json(&request)
        .send()
        .await
        .unwrap();
    let reply: Value = response.json().await.unwrap();
    let command = &reply["command"];
    assert!(rcremote::relay::valid_secret(
        command["id"].as_str().unwrap()
    ));
    assert_eq!(
        command,
        &json!({"id": command["id"], "version":"1.2.0", "sha256":"d".repeat(64), "size":404})
    );
    let response = http
        .delete(&target_url)
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = http
        .post(&poll_url)
        .bearer_auth(&node_key)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"command":null})
    );
    let response = http
        .get(&admin_url)
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.json::<Value>().await.unwrap()[0]["state"],
        "cancelled"
    );
    server.abort();
}
