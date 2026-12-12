use super::*;
use crate::directory::{Directory, RelayPolicy};
use crate::store::{accounts::AccountStatus, Store};
use rcremote::hub::JOIN_HEADER;
use serde_json::json;
use std::path::Path;

fn github_user(id: u64) -> VerifiedIdentity {
    VerifiedIdentity {
        github_id: id,
        account: format!("user-{id}"),
        display_name: "Test user".into(),
    }
}

#[test]
fn origins_must_be_canonical_https() {
    for origin in [
        "https://hub.example",
        "https://hub.example:9800",
        "https://[::1]:9800",
    ] {
        assert!(canonical_origin(origin), "{origin}");
    }
    for origin in [
        "hub.example",
        "http://localhost",
        "https://hub.example/",
        "https://Hub.Example",
        "https://hub.example:443",
        "https://hub.example/api",
        "https://hub.example?query",
        "https://hub.example#fragment",
        "https://user@hub.example",
        "https://hub.example:0",
    ] {
        assert!(!canonical_origin(origin), "{origin}");
    }
}

#[test]
fn credentials_enforce_expiry_audience_and_logout() {
    let now = Instant::now();
    let audience = "https://hub.example";
    let mut creds = Credentials::open(Path::new(":memory:"), audience.into()).unwrap();
    let unix_now = 1_000;
    let session = creds.create_session(&github_user(42), unix_now).unwrap();
    assert!(!valid_secret(&session));
    let ticket = creds
        .issue_ticket(&session, audience.into(), now, unix_now)
        .unwrap();
    assert_eq!(
        creds
            .redeem(&ticket, "https://other.example", now, unix_now)
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    assert_eq!(
        creds
            .redeem(&ticket, audience, now, unix_now)
            .unwrap()
            .github_id,
        42
    );
    assert_eq!(
        creds.redeem(&ticket, audience, now, unix_now).err(),
        Some(StatusCode::UNAUTHORIZED)
    );

    let expired = creds
        .issue_ticket(&session, audience.into(), now, unix_now)
        .unwrap();
    assert_eq!(
        creds
            .redeem(
                &expired,
                audience,
                now + TICKET_TTL,
                unix_now + TICKET_TTL.as_secs()
            )
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    let expires_at = unix_now + SESSION_TTL_SECS;
    let short = creds
        .issue_ticket(&session, audience.into(), now, expires_at - 1)
        .unwrap();
    assert_eq!(
        creds
            .redeem(&short, audience, now + Duration::from_secs(1), expires_at)
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    assert_eq!(
        creds.issue_ticket(&session, audience.into(), now, expires_at),
        Err(StatusCode::UNAUTHORIZED)
    );

    let revoked = creds
        .issue_ticket(&session, audience.into(), now, expires_at - 1)
        .unwrap();
    creds.revoke(&session).unwrap();
    assert_eq!(
        creds.redeem(&revoked, audience, now, expires_at - 1).err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    assert_eq!(
        creds.issue_ticket(&session, audience.into(), now, expires_at - 1),
        Err(StatusCode::UNAUTHORIZED)
    );
}

#[test]
fn personal_sessions_survive_restart_with_hash_and_absolute_expiry() {
    let path = std::env::temp_dir().join(format!("rcrhub-identity-{}.sqlite", random_secret()));
    let origin = "https://issuer.example";
    let audience = "https://target.example";
    let unix_now = 1_000;
    let now = Instant::now();
    let (session, old_ticket) = {
        let mut creds = Credentials::open(&path, origin.into()).unwrap();
        let session = creds.create_session(&github_user(42), unix_now).unwrap();
        let ticket = creds
            .issue_ticket(&session, audience.into(), now, unix_now)
            .unwrap();
        let (stored, expires): (Vec<u8>, u64) = creds
            .database
            .query_row(
                "SELECT token_hash, expires_at FROM identity_sessions",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, token_hash(&session));
        assert_eq!(expires, unix_now + SESSION_TTL_SECS);
        (session, ticket)
    };
    {
        let mut creds = Credentials::open(&path, "https://other.example".into()).unwrap();
        assert_eq!(
            creds.issue_ticket(&session, audience.into(), now, unix_now),
            Err(StatusCode::UNAUTHORIZED)
        );
    }
    {
        let mut creds = Credentials::open(&path, origin.into()).unwrap();
        assert_eq!(
            creds.redeem(&old_ticket, audience, now, unix_now).err(),
            Some(StatusCode::UNAUTHORIZED)
        );
        let tick = unix_now + TICKET_TTL.as_secs();
        let ticket = creds
            .issue_ticket(&session, audience.into(), now, tick)
            .unwrap();
        assert_eq!(
            creds
                .redeem(&ticket, audience, now, tick)
                .unwrap()
                .github_id,
            42
        );
        let expires = unix_now + SESSION_TTL_SECS;
        assert_eq!(
            creds.issue_ticket(&session, audience.into(), now, expires),
            Err(StatusCode::UNAUTHORIZED)
        );
        assert!(creds
            .issue_ticket(&session, audience.into(), now, expires - 1)
            .is_ok());
        creds.revoke(&session).unwrap();
    }
    {
        let mut creds = Credentials::open(&path, origin.into()).unwrap();
        assert_eq!(
            creds.issue_ticket(&session, audience.into(), now, unix_now),
            Err(StatusCode::UNAUTHORIZED)
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn outstanding_tickets_are_limited_per_account_across_personal_sessions() {
    let origin = "https://issuer.example";
    let audience = "https://target.example";
    let mut creds = Credentials::open(Path::new(":memory:"), origin.into()).unwrap();
    let unix_now = 1_000;
    let now = Instant::now();
    let session = creds.create_session(&github_user(42), unix_now).unwrap();
    let second_session = creds.create_session(&github_user(42), unix_now).unwrap();
    let other_account = creds.create_session(&github_user(43), unix_now).unwrap();
    for _ in 0..MAX_ACCOUNT_TICKETS {
        creds
            .issue_ticket(&session, audience.into(), now, unix_now)
            .unwrap();
    }
    assert_eq!(
        creds.issue_ticket(&second_session, audience.into(), now, unix_now),
        Err(StatusCode::TOO_MANY_REQUESTS)
    );
    assert!(creds
        .issue_ticket(&other_account, audience.into(), now, unix_now)
        .is_ok());
    assert!(creds
        .issue_ticket(
            &second_session,
            audience.into(),
            now + TICKET_TTL,
            unix_now + TICKET_TTL.as_secs()
        )
        .is_ok());
}

#[tokio::test]
async fn ticket_login_enforces_join_and_target_account_policy() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("https://{addr}");
    let base = format!("http://{addr}{API}");
    let mut settings = Settings::new(Some(&Config {
        origin: origin.clone(),
        github_client_id: Some("issuerOAuthApp".into()),
        issuer: Some(origin.clone()),
    }))
    .unwrap();
    let issuer = settings
        .open_issuer(Path::new(":memory:"))
        .unwrap()
        .unwrap();
    // Exercise both role handlers over loopback without a test CA.
    settings.target.as_mut().unwrap().redeem_url = format!("{base}/identity/redeem");

    let join = random_secret();
    let mut directory = Directory::new(
        Store::open(Path::new(":memory:")).unwrap(),
        Vec::new(),
        Vec::new(),
        true,
        30_000,
        RelayPolicy::default(),
    );
    directory.authorize(43, "user-43").unwrap().unwrap();
    directory
        .patch_admin_account(43, None, Some(AccountStatus::Suspended), Instant::now(), "admin")
        .unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let app = App {
        directory: Arc::new(Mutex::new(directory)),
        pending: Arc::default(),
        oauth_requests: Arc::new(tokio::sync::Semaphore::new(1)),
        http: http.clone(),
        relay_catalog: crate::relay_updates::catalog::client().unwrap(),
        github_client_id: "legacyOAuthApp".into(),
        github_users: Arc::new([42, 43].into_iter().collect()),
        admin_github_users: Arc::default(),
        admin_logins: Arc::default(),
        allow_any_github_user: false,
        diagnostics_reader: None,
        operations_reader: None,
        admin_hash: None,
        join_hash: Some(token_hash(&join)),
        geoip: None,
    };
    let router = crate::router_with_identity(app, settings.build_routes(Some(Arc::clone(&issuer))));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let post = |path: &str| http.post(format!("{base}{path}"));

    assert_eq!(
        post("/identity/login")
            .header(header::HOST, "other.example")
            .header("x-forwarded-host", addr.to_string())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::MISDIRECTED_REQUEST
    );
    assert_eq!(
        post("/identity/ticket")
            .json(&json!({ "audience": origin }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post("/login").send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    for path in ["/login/poll", "/identity/login/poll"] {
        let reply = post(path)
            .json(&LoginPoll {
                id: "unknown".into(),
            })
            .send()
            .await
            .unwrap()
            .json::<LoginReply>()
            .await
            .unwrap();
        assert!(matches!(reply, LoginReply::Expired));
    }

    for (id, expected) in [
        (42, StatusCode::OK),
        (43, StatusCode::FORBIDDEN),
        (44, StatusCode::FORBIDDEN),
    ] {
        let personal = issuer
            .credentials
            .lock()
            .unwrap()
            .create_session(&github_user(id), unix_time())
            .unwrap();
        let reply = post("/identity/ticket")
            .bearer_auth(&personal)
            .json(&json!({ "audience": origin }))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        let ticket = reply.json::<serde_json::Value>().await.unwrap();
        if id == 42 {
            let wrong_audience = post("/identity/redeem")
                .json(&json!({
                    "ticket": ticket["ticket"],
                    "audience": "https://other-organization.example",
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(wrong_audience.status(), StatusCode::UNAUTHORIZED);

            let personal_as_ticket = post("/login/ticket")
                .header(JOIN_HEADER, &join)
                .json(&json!({ "issuer": origin, "ticket": personal }))
                .send()
                .await
                .unwrap();
            assert_eq!(personal_as_ticket.status(), StatusCode::BAD_REQUEST);

            let ticket_as_personal = post("/identity/ticket")
                .bearer_auth(ticket["ticket"].as_str().unwrap())
                .json(&json!({ "audience": origin }))
                .send()
                .await
                .unwrap();
            assert_eq!(ticket_as_personal.status(), StatusCode::UNAUTHORIZED);
        }
        let login = json!({ "issuer": origin, "ticket": ticket["ticket"] });
        assert_eq!(
            post("/login/ticket")
                .json(&login)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let wrong_issuer = json!({ "issuer": "https://other.example", "ticket": ticket["ticket"] });
        assert_eq!(
            post("/login/ticket")
                .header(JOIN_HEADER, &join)
                .json(&wrong_issuer)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let reply = post("/login/ticket")
            .header(JOIN_HEADER, &join)
            .json(&login)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), expected);
        if id == 42 {
            let LoginReply::Authorized {
                token,
                github_id,
                account,
                display_name,
            } = reply.json::<LoginReply>().await.unwrap()
            else {
                panic!("expected a Hub authorization")
            };
            assert_eq!(github_id, id);
            assert_eq!(account, "user-42");
            assert_eq!(display_name, "Test user");
            assert!(valid_secret(&token));
            let reply = post("/identity/ticket")
                .bearer_auth(&token)
                .json(&json!({ "audience": origin }))
                .send()
                .await
                .unwrap();
            assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
        }
        let reply = post("/login/ticket")
            .header(JOIN_HEADER, &join)
            .json(&login)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
        let reply = post("/identity/logout")
            .bearer_auth(&personal)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::NO_CONTENT);
        let reply = post("/identity/ticket")
            .bearer_auth(&personal)
            .json(&json!({ "audience": origin }))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
    }
    server.abort();
}
