use super::*;

const REMOVE: &str = "relays/fixture-relay/removal";
const PREPARE: &str = "relays/fixture-relay/removal/prepare";

impl TestHub {
    async fn removal_action(&self, key: &str, action: Value) -> reqwest::Response {
        let api = self.base.strip_suffix("/admin").unwrap();
        self.http
            .post(format!("{api}/relay/removal/{RELAY_ID}"))
            .bearer_auth(key)
            .json(&action)
            .send()
            .await
            .unwrap()
    }

    fn relay_key(&self) -> String {
        self.directory.lock().unwrap().nodes[0].root_key.clone()
    }

    async fn queue_removal(&self) -> Value {
        let response = self
            .request(Method::POST, PREPARE, Some(ADMIN_KEY))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        let confirmation = response.json::<Value>().await.unwrap();
        let response = self
            .request(Method::POST, REMOVE, Some(ADMIN_KEY))
            .json(&confirmation)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        confirmation
    }
}

#[tokio::test]
async fn removal_requires_separate_admin_and_fresh_relay_authorization() {
    let hub = TestHub::start(true).await;
    let key = hub.relay_key();
    let request = json!({"confirmation": "11111111111111111111111111111111"});
    for auth in [None, Some(OTHER_KEY), Some(key.as_str())] {
        let response = hub
            .request(Method::POST, PREPARE, auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = hub
            .request(Method::POST, REMOVE, auth)
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = hub
        .removal_action(ADMIN_KEY, json!({"action": "poll"}))
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(hub.overview().await["relays"][0]["removal_ready"], false);
    let response = hub
        .request(Method::POST, PREPARE, Some(ADMIN_KEY))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = hub.removal_action(&key, json!({"action": "poll"})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"job": null})
    );
    assert_eq!(hub.overview().await["relays"][0]["removal_ready"], true);
    let response = hub
        .request(Method::POST, REMOVE, Some(ADMIN_KEY))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let used = hub.queue_removal().await;
    let response = hub
        .request(Method::POST, REMOVE, Some(ADMIN_KEY))
        .json(&used)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);

    let without_admin = TestHub::start(false).await;
    let response = without_admin
        .request(Method::POST, PREPARE, Some(ADMIN_KEY))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn removal_drains_active_sessions_and_requires_both_room_counts_to_be_idle() {
    let hub = TestHub::start(true).await;
    hub.directory.lock().unwrap().nodes[0].config.allow_updates = true;
    let offer = hub.start_relay_session();
    let key = hub.relay_key();
    assert_eq!(
        hub.removal_action(&key, json!({"action": "poll"}))
            .await
            .status(),
        StatusCode::OK
    );
    hub.queue_removal().await;

    let overview = hub.overview().await;
    assert_eq!(overview["sessions"][0]["state"], "active");
    assert_eq!(overview["relays"][0]["removal_state"], "queued");
    assert_eq!(overview["relays"][0]["online"], true);
    assert_eq!(overview["relays"][0]["accepting"], false);
    assert_eq!(overview["relays"][0]["reserved_sessions"], 1);
    let update = format!("relay-updates/{RELAY_ID}");
    for (method, path, body) in [
        (
            Method::PATCH,
            format!("relays/{RELAY_ID}"),
            json!({"enabled": true}),
        ),
        (Method::POST, update.clone(), json!({"version": "9.1.0"})),
        (Method::DELETE, update, Value::Null),
    ] {
        let response = hub
            .request(method, &path, Some(ADMIN_KEY))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    let reply: Value = hub
        .removal_action(&key, json!({"action": "poll"}))
        .await
        .json()
        .await
        .unwrap();
    let job = reply["job"].as_str().unwrap();
    let claim = json!({"action": "claim", "job": job});
    let completed = json!({"action": "completed", "job": job});
    let failed = json!({"action": "failed", "job": job, "detail": "late failure"});
    assert_eq!(
        hub.removal_action(&key, completed.clone()).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        hub.removal_action(&key, claim.clone()).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(hub.overview().await["sessions"][0]["state"], "active");

    hub.host_sync(vec![Report {
        offer_id: offer.id,
        phase: Phase::Finished,
        public_key: None,
    }]);
    let next = hub.controller_sync(SyncRequest {
        connect_many: vec![connect_request(2, ConnectionMethod::Relay)],
        ..Default::default()
    });
    assert!(matches!(
        next.outgoing_many.get(OTHER_DEVICE_ID),
        Some(Outgoing::Failed { .. })
    ));
    assert!(hub.host_sync(vec![]).offers.is_empty());
    let health = |active, waiting| rcremote::relay::ManagedHealth {
        active,
        waiting,
        capacity: 8,
        version: rcremote::VERSION_STR.into(),
    };
    for sample in [None, Some(health(1, 0)), Some(health(0, 1))] {
        hub.directory.lock().unwrap().nodes[0].health = sample;
        assert_eq!(
            hub.removal_action(&key, claim.clone()).await.status(),
            StatusCode::CONFLICT
        );
    }
    hub.directory.lock().unwrap().nodes[0].health = Some(health(0, 0));
    for _ in 0..2 {
        let response = hub.removal_action(&key, claim.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().await.unwrap(), reply);
        hub.directory.lock().unwrap().nodes[0].health = None;
    }
    assert_eq!(
        hub.overview().await["relays"][0]["removal_state"],
        "cleaning"
    );
    assert_eq!(
        hub.removal_action(&key, failed).await.status(),
        StatusCode::CONFLICT
    );

    let probe_target = crate::relay_probes::Target::new(&hub.directory.lock().unwrap().nodes[0]);
    for _ in 0..2 {
        let response = hub.removal_action(&key, completed.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"job": null})
        );
    }
    assert_eq!(hub.overview().await["relays"], json!([]));
    assert_eq!(
        hub.removal_action(OTHER_KEY, completed).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        hub.removal_action(&key, json!({"action": "poll"}))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let mut dir = hub.directory.lock().unwrap();
    let late_response = rcremote::udp_relay::ManagedProbe {
        health: health(0, 0),
        metrics: None,
        rtt: std::time::Duration::from_millis(1),
        received_at: std::time::Instant::now(),
    };
    assert!(!dir.record_relay_probe(&probe_target, Some(late_response)));
    assert!(dir.node_status().is_empty());
}
