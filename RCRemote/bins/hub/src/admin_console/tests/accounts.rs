use super::*;
use std::collections::HashSet;

async fn read(hub: &TestHub, path: &str) -> Value {
    let response = hub
        .request(Method::GET, path, Some(ADMIN_KEY))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    response.json().await.unwrap()
}

async fn edit(hub: &TestHub, account: u64, patch: Value) -> StatusCode {
    hub.request(Method::PATCH, &format!("users/{account}"), Some(ADMIN_KEY))
        .json(&patch)
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn directory_queries_page_through_more_than_a_thousand_enrollments() {
    let hub = TestHub::start(true).await;
    {
        let mut directory = hub.directory.lock().unwrap();
        for account in 1..=1_205 {
            let id = format!("{account:032x}");
            let token = format!("{account:032x}-fixture");
            directory
                .store
                .enroll(&id, account, &format!("Person-{account:04}"), &token)
                .unwrap();
        }
        directory
            .store
            .rename(&format!("{:032x}", 501), "会议室 100%");
    }
    hub.controller_sync(SyncRequest::default());
    let mut accounts = HashSet::new();
    let mut devices = HashSet::new();
    for page in 1..=7 {
        let list = read(&hub, &format!("users?page={page}&page_size=200")).await;
        assert_eq!(list["total"], 1_207);
        assert_eq!(list["page"], page);
        assert_eq!(list["page_size"], 200);
        let expected = if page == 7 { 7 } else { 200 };
        let rows = list["items"].as_array().unwrap();
        assert_eq!(rows.len(), expected);
        for row in rows {
            assert!(accounts.insert(row["github_id"].as_str().unwrap().to_string()));
        }
        let list = read(&hub, &format!("devices?page={page}&page_size=200")).await;
        assert_eq!(list["total"], 1_207);
        let rows = list["items"].as_array().unwrap();
        assert_eq!(rows.len(), expected);
        for row in rows {
            assert!(devices.insert(row["id"].as_str().unwrap().to_string()));
        }
    }
    assert_eq!(accounts.len(), 1_207);
    assert!(accounts.contains(&OWNER_ID.to_string()));
    assert_eq!(devices.len(), 1_207);
    assert_eq!(
        read(&hub, "devices?page=8&page_size=200").await["items"],
        json!([])
    );
    assert_eq!(
        read(&hub, "users?page=8&page_size=200").await["total"],
        1_207
    );

    let users = read(
        &hub,
        "users?q=pErSoN-0501&status=active&role=member&presence=offline",
    )
    .await;
    assert_eq!(users["total"], 1);
    assert_eq!(users["items"][0]["github_id"], "501");
    assert_eq!(users["items"][0]["online_device_count"], 0);
    let user = read(
        &hub,
        &format!("users?q={OWNER_ID}&role=owner&presence=online"),
    )
    .await;
    assert_eq!(user["total"], 1);
    assert_eq!(user["items"][0]["device_count"], 1);
    assert_eq!(user["items"][0]["online_device_count"], 1);

    let devices = read(
        &hub,
        "devices?q=%E4%BC%9A%E8%AE%AE%E5%AE%A4+100%25&status=offline",
    )
    .await;
    assert_eq!(devices["total"], 1);
    assert_eq!(devices["items"][0]["github_id"], "501");
    assert_eq!(devices["items"][0]["name"], "会议室 100%");
    assert!(devices["items"][0]["last_seen_at"].is_null());
    let device = read(
        &hub,
        &format!("devices?github_id={OWNER_ID}&status=online&role=owner"),
    )
    .await;
    assert_eq!(device["total"], 1);
    assert_eq!(device["items"][0]["id"], DEVICE_ID);
    assert_eq!(device["items"][0]["online"], true);
    assert!(device["items"][0]["last_seen_at"].is_u64());
    assert_eq!(device["items"][0]["protocol"], rcremote::quic::VERSION);

    let compact = read(&hub, "overview?compact=true").await;
    assert!(compact.get("devices").is_none());
    assert_eq!(
        compact["totals"],
        json!({
            "devices": {"total":1207,"online":1,"offline":1206,"expired":0},
            "users":{"total":1207,"active":1207,"suspended":0,"online":1}
        })
    );
    let legacy = hub.overview().await;
    assert!(legacy.get("totals").is_none());
    assert_eq!(legacy["devices"].as_array().unwrap().len(), 1_207);
    assert!(legacy["devices"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["account"] == OWNER_ID.to_string()));
}

#[tokio::test]
async fn account_routes_require_admin_and_validate_input() {
    let hub = TestHub::start(true).await;
    for (method, path) in [
        (Method::GET, "users"),
        (Method::GET, "devices"),
        (Method::GET, "overview?compact=true"),
        (Method::PATCH, "users/42"),
    ] {
        for key in [None, Some(OTHER_KEY)] {
            let response = hub.request(method.clone(), path, key).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
    }
    for path in [
        "users?page=0",
        "users?page_size=201",
        "users?page=18446744073709551615",
        "users?status=online",
        "devices?status=active",
        "devices?github_id=not-an-id",
        "devices?github_id=0",
    ] {
        let response = hub
            .request(Method::GET, path, Some(ADMIN_KEY))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }
    let hidden = TestHub::start(false).await;
    for path in ["users", "devices", "overview?compact=true"] {
        let response = hidden
            .request(Method::GET, path, Some(ADMIN_KEY))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(edit(&hub, VIP_ID, json!({})).await, StatusCode::BAD_REQUEST);
    assert_eq!(
        edit(&hub, 42, json!({"status":"suspended"})).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        edit(
            &hub,
            OWNER_ID,
            json!({"status":"suspended","role":"member"})
        )
        .await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        edit(&hub, VIP_ID, json!({"role":"owner"})).await,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn account_suspension_ends_hub_sessions_and_blocks_both_authorization_paths() {
    let hub = TestHub::start(true).await;
    hub.start_relay_session();
    let initial = hub.overview().await;
    assert_eq!(initial["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        edit(&hub, VIP_ID, json!({"role":"member","status":"suspended"})).await,
        StatusCode::NO_CONTENT
    );
    let overview = hub.overview().await;
    assert_eq!(overview["sessions"], json!([]));
    assert_eq!(overview["vip_github_users"], json!([]));
    assert!(!hub.registered(OTHER_DEVICE_TOKEN));
    assert!(hub.registered(DEVICE_TOKEN));
    {
        let mut directory = hub.directory.lock().unwrap();
        assert!(directory
            .authorize(VIP_ID, "changed-login")
            .unwrap()
            .is_none());
        assert!(directory
            .sync(
                OTHER_DEVICE_TOKEN,
                SyncRequest::default(),
                Instant::now(),
                |_| true
            )
            .unwrap()
            .is_none());
    }
    let ended = hub.controller_sync(SyncRequest::default());
    assert!(matches!(ended.outgoing_many.get(OTHER_DEVICE_ID),
        Some(Outgoing::Failed { message, .. }) if message == TERMINAL_MESSAGE));
    let filtered = read(&hub, "users?status=suspended&role=member&presence=offline").await;
    assert_eq!(filtered["total"], 1);
    assert_eq!(filtered["items"][0]["github_id"], VIP_ID.to_string());
    assert_eq!(filtered["items"][0]["login"], "vip");
    assert_eq!(filtered["items"][0]["device_count"], 1);
    assert_eq!(
        read(&hub, "overview?compact=true").await["totals"],
        json!({
            "devices":{"total":2,"online":1,"offline":1,"expired":0},
            "users":{"total":2,"active":1,"suspended":1,"online":1}
        })
    );

    assert_eq!(
        edit(&hub, VIP_ID, json!({"role":"vip","status":"active"})).await,
        StatusCode::NO_CONTENT
    );
    assert!(hub.registered(OTHER_DEVICE_TOKEN));
    let reply = hub.host_sync(vec![]);
    assert_eq!(reply.relay_presets.unwrap().custom_max_kbps, Some(100_000));
    assert!(reply.offers.is_empty());
    assert_eq!(
        read(&hub, "users?role=vip&status=active&presence=online").await["total"],
        1
    );
}
