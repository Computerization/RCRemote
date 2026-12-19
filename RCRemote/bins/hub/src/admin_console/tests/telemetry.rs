use super::*;

#[tokio::test]
async fn device_diagnostics_respect_policy_and_admin_scope_and_deduplicate_logs() {
    use rcremote::hub::{CodecDiagnostic, CodecResult, CodecStage, DiagnosticCodec, DiagnosticLogBatch, DiagnosticLogEvent};

    let hub = TestHub::start(true).await;
    let sync = || hub.controller_sync(SyncRequest {
        version: "1.8.57".into(),
        codec_diagnostics: vec![CodecDiagnostic {
            codec: DiagnosticCodec::Av1, stage: CodecStage::DecoderInit,
            result: CodecResult::Failed, elapsed_ms: 14,
            native_error: Some(0x887a0027), gpu_vendor: Some(0x10de),
            gpu_device: Some(0x2f04), next_codec: None,
        }],
        diagnostic_logs: Some(DiagnosticLogBatch {
            id: "ABCD-EFGH-JKLM".into(), omitted: 0,
            events: vec![DiagnosticLogEvent {
                level: 0, module: "rcr::client".into(), line: 24,
                template: "decoder failed: {reason}".into(),
                first_ms: 1, last_ms: 12, count: 3,
                fields: std::collections::BTreeMap::from([
                    ("codec".into(), "5".into()),
                    ("video_session".into(), "0x00001234".into()),
                    ("epoch".into(), "4".into()),
                    ("frame_id".into(), "120".into()),
                ]),
            }],
        }),
        ..Default::default()
    });
    let read = |path| hub.request(Method::GET, path, Some(ADMIN_KEY));
    let before = sync();
    assert!(before.supports_codec_diagnostics);
    assert!(before.supports_video_log_fields);
    assert!(!before.codec_diagnostics_saved);
    assert!(before.diagnostic_logs_received.is_none());
    for path in ["telemetry/codecs", "telemetry/logs"] {
        let data: Value = read(path).send().await.unwrap().json().await.unwrap();
        assert_eq!(data["rows"], json!([]));
        assert!(!hub.request(Method::GET, path, Some(OPERATIONS_TOKEN)).send().await.unwrap().status().is_success());
    }
    let set = |body| hub.request(Method::POST, "telemetry", Some(ADMIN_KEY)).json(&body);
    assert!(set(json!({"enabled":true})).send().await.unwrap().status().is_success());
    for _ in 0..2 {
        let reply = sync();
        assert!(reply.codec_diagnostics_saved);
        assert_eq!(reply.diagnostic_logs_received.as_deref(), Some("ABCD-EFGH-JKLM"));
    }
    let response = read("telemetry/codecs?device=offic").send().await.unwrap();
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    let data: Value = response.json().await.unwrap();
    assert_eq!(data["rows"][0]["device_id"], DEVICE_ID);
    assert_eq!(data["rows"][0]["report"]["native_error"], 0x887a0027u32);
    let data: Value = read("telemetry/logs?device=Office").send().await.unwrap().json().await.unwrap();
    assert_eq!(data["rows"].as_array().unwrap().len(), 1);
    assert_eq!(data["rows"][0]["batch"]["events"][0]["count"], 3);
    assert_eq!(data["rows"][0]["batch"]["events"][0]["fields"]["video_session"], "0x00001234");
    let empty: Value = read("telemetry/logs?device=wrong").send().await.unwrap().json().await.unwrap();
    assert_eq!(empty["rows"], json!([]));
    assert!(set(json!({"clear":true})).send().await.unwrap().status().is_success());
    for path in ["telemetry/codecs", "telemetry/logs"] {
        let data: Value = read(path).send().await.unwrap().json().await.unwrap();
        assert_eq!(data["rows"], json!([]));
    }
}

#[tokio::test]
async fn usage_requires_admin_opt_in_and_a_matching_active_offer() {
    let hub = TestHub::start(true).await;
    let read = || hub.request(Method::GET, "telemetry", Some(ADMIN_KEY));
    let write = || hub.request(Method::POST, "telemetry", Some(ADMIN_KEY));
    let offer = hub.start_relay_session();
    let report = |role: &str, id: &str| SyncRequest {
        version: "1.8.38".into(),
        usage: vec![rcremote::hub::UsageSample {
            offer_id: id.into(),
            version: "1.8.38".into(),
            platform: "windows".into(),
            role: role.into(),
            route: "relay".into(),
            codec: "h264".into(),
            target_fps: 60,
            fps: 58,
            rtt_ms: 25,
            kbps: 2300,
            drops: 1,
        }],
        ..Default::default()
    };
    assert!(
        !hub.controller_sync(report("controller", &offer.id))
            .telemetry_enabled
    );
    for method in [Method::GET, Method::POST] {
        let response = hub
            .request(method, "telemetry", Some(OTHER_DEVICE_TOKEN))
            .json(&json!({"enabled":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let initial: Value = write()
        .json(&json!({"enabled":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(initial["rows"], json!([]));
    assert!(
        hub.controller_sync(report("host", &offer.id))
            .telemetry_enabled
    );
    hub.controller_sync(report("controller", "not-an-offer"));
    for _ in 0..2 {
        let mut request = report("controller", &offer.id);
        request.protocol = rcremote::quic::VERSION;
        request.multi_session = true;
        let url = format!("{}/sync", hub.base.trim_end_matches("/admin"));
        let response = hub
            .http
            .post(url)
            .bearer_auth(DEVICE_TOKEN)
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .json::<SyncReply>()
                .await
                .unwrap()
                .telemetry_enabled
        );
    }
    let response = read().send().await.unwrap();
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    let data: Value = response.json().await.unwrap();
    assert_eq!(data["rows"].as_array().unwrap().len(), 1);
    assert_eq!(data["rows"][0]["samples"], 1);
    assert!(!data.to_string().contains(&offer.id));
    let disabled: Value = write()
        .json(&json!({"enabled":false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(disabled["enabled"], false);
    assert!(
        !hub.controller_sync(report("controller", &offer.id))
            .telemetry_enabled
    );
    let cleared: Value = write()
        .json(&json!({"clear":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cleared["rows"], json!([]));
}

#[tokio::test]
async fn diagnostics_history_is_bounded_by_retention() {
    let hub = TestHub::start(true).await;
    for hours in [0, 1, 24, 72, 168, 169] {
        let response = hub
            .request(
                Method::GET,
                &format!("telemetry?hours={hours}"),
                Some(ADMIN_KEY),
            )
            .send()
            .await
            .unwrap();
        if (1..=168).contains(&hours) {
            assert_eq!(response.status(), StatusCode::OK);
            let result: Value = response.json().await.unwrap();
            assert_eq!(result["hours"], hours);
            assert_eq!(result["truncated"], false);
        } else {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    }
}

#[tokio::test]
async fn monitoring_key_can_only_read_aggregate_diagnostics() {
    let hub = TestHub::start(true).await;
    let reader = Some("rcr-metrics-cccccccccccccccccccccccccccccccc");
    let get = |path| hub.request(Method::GET, path, reader);
    assert_eq!(
        get("telemetry?hours=6").send().await.unwrap().status(),
        StatusCode::OK
    );
    for path in ["overview", "devices", "users", "relays"] {
        assert_eq!(
            get(path).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    for change in [json!({"clear":true}), json!({"enabled":true})] {
        let rejected = hub
            .request(Method::POST, "telemetry", reader)
            .json(&change)
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
    }
    let bad = hub
        .request(
            Method::GET,
            "telemetry",
            Some("rcr-metrics-00000000000000000000000000000000"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
}
