use axum::http::{HeaderMap, StatusCode};
use axum::{extract::State, Json};
use rcremote::hub::{LoginChallenge, LoginPoll, LoginReply};
use rcremote::relay::random_secret;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::App;

const MAX_PENDING: usize = 256;

pub type PendingLogins = Mutex<HashMap<String, Pending>>;

pub struct Pending {
    device_code: String,
    expires: Instant,
    interval: u64,
    next: Instant,
    polling: bool,
}

#[derive(Deserialize)]
struct GithubDeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
struct GithubToken {
    access_token: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct GithubUser {
    id: u64,
    login: String,
    name: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct VerifiedIdentity {
    pub github_id: u64,
    pub account: String,
    pub display_name: String,
}

impl VerifiedIdentity {
    pub fn authorized(self, token: String) -> LoginReply {
        LoginReply::Authorized {
            token,
            account: self.account,
            display_name: self.display_name,
            github_id: self.github_id,
        }
    }
}

pub async fn begin(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<Json<LoginChallenge>, StatusCode> {
    require_join(&app, &headers)?;
    begin_device_flow(&app, &app.github_client_id, &app.pending)
        .await
        .map(Json)
}

pub(crate) fn require_join(app: &App, headers: &HeaderMap) -> Result<(), StatusCode> {
    if let Some(expected) = app.join_hash {
        let supplied = headers
            .get(rcremote::hub::JOIN_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| rcremote::relay::valid_secret(value));
        if !supplied.is_some_and(|value| {
            rcremote::crypto::ct_eq(&crate::store::token_hash(value), &expected)
        }) {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(())
}

pub(crate) async fn begin_device_flow(
    app: &App,
    client_id: &str,
    logins: &PendingLogins,
) -> Result<LoginChallenge, StatusCode> {
    let _request = app
        .oauth_requests
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    {
        let mut pending = logins.lock().unwrap();
        pending.retain(|_, state| state.expires > Instant::now());
        if pending.len() >= MAX_PENDING {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
    }
    let response = app
        .http
        .post("https://github.com/login/device/code")
        .header("Accept", "application/json")
        .form(&[("client_id", client_id)])
        .send()
        .await
        .map_err(upstream)?;
    let code: GithubDeviceCode = response
        .error_for_status()
        .map_err(upstream)?
        .json()
        .await
        .map_err(upstream)?;
    if code.verification_uri != "https://github.com/login/device" || code.device_code.is_empty() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let now = Instant::now();
    let expires_in = code.expires_in.min(900);
    let interval = code.interval.clamp(5, 60);
    let id = random_secret();
    let mut pending = logins.lock().unwrap();
    pending.retain(|_, state| state.expires > now);
    if pending.len() >= MAX_PENDING {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    pending.insert(
        id.clone(),
        Pending {
            device_code: code.device_code,
            expires: now + Duration::from_secs(expires_in),
            next: now + Duration::from_secs(interval),
            interval,
            polling: false,
        },
    );
    Ok(LoginChallenge {
        id,
        user_code: code.user_code,
        verification_uri: code.verification_uri,
        expires_in,
        interval,
    })
}

pub async fn poll(
    State(app): State<App>,
    Json(poll): Json<LoginPoll>,
) -> Result<Json<LoginReply>, StatusCode> {
    let reply = match poll_device_flow(&app, &app.github_client_id, &app.pending, &poll.id).await? {
        DevicePoll::Pending { interval } => LoginReply::Pending { interval },
        DevicePoll::Expired => LoginReply::Expired,
        DevicePoll::Approved(identity) => authorize(&app, identity)?,
    };
    Ok(Json(reply))
}

pub(crate) fn authorize(app: &App, identity: VerifiedIdentity) -> Result<LoginReply, StatusCode> {
    if !app.admits(identity.github_id) {
        return Err(StatusCode::FORBIDDEN);
    }
    let token = app
        .directory
        .lock()
        .unwrap()
        .authorize(identity.github_id, &identity.account)
        .map_err(crate::database_error)?
        .ok_or(StatusCode::FORBIDDEN)?;
    Ok(identity.authorized(token))
}

pub(crate) enum DevicePoll {
    Approved(VerifiedIdentity),
    Expired,
    Pending { interval: u64 },
}

struct InFlightPoll<'a> {
    logins: &'a PendingLogins,
    id: &'a str,
}

impl Drop for InFlightPoll<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.logins.lock().unwrap().get_mut(self.id) {
            state.polling = false;
        }
    }
}

pub(crate) async fn poll_device_flow(
    app: &App,
    client_id: &str,
    logins: &PendingLogins,
    id: &str,
) -> Result<DevicePoll, StatusCode> {
    let now = Instant::now();
    let device_code = {
        let mut pending = logins.lock().unwrap();
        let Some(state) = pending.get_mut(id).filter(|state| state.expires > now) else {
            return Ok(DevicePoll::Expired);
        };
        if state.polling || now < state.next {
            return Ok(DevicePoll::Pending {
                interval: state.interval,
            });
        }
        state.polling = true;
        state.next = now + Duration::from_secs(state.interval);
        state.device_code.clone()
    };
    let _in_flight = InFlightPoll { logins, id };
    let outcome = poll_github(app, client_id, &device_code).await;
    let mut pending = logins.lock().unwrap();
    let Some(state) = pending
        .get_mut(id)
        .filter(|state| state.expires > Instant::now())
    else {
        pending.remove(id);
        return Ok(DevicePoll::Expired);
    };
    match outcome {
        Ok(GithubResult::Approved(user)) => {
            pending.remove(id);
            Ok(DevicePoll::Approved(VerifiedIdentity {
                account: user.login,
                display_name: user.name.unwrap_or_default(),
                github_id: user.id,
            }))
        }
        Ok(GithubResult::Expired) => {
            pending.remove(id);
            Ok(DevicePoll::Expired)
        }
        Ok(GithubResult::Wait(slow_down)) => {
            if slow_down {
                state.interval = (state.interval + 5).min(120);
            }
            state.next = Instant::now() + Duration::from_secs(state.interval);
            Ok(DevicePoll::Pending {
                interval: state.interval,
            })
        }
        Err(error) => Err(error),
    }
}

enum GithubResult {
    Approved(GithubUser),
    Expired,
    Wait(bool),
}

async fn poll_github(
    app: &App,
    client_id: &str,
    device_code: &str,
) -> Result<GithubResult, StatusCode> {
    let response = app
        .http
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", client_id),
            ("device_code", device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ])
        .send()
        .await
        .map_err(upstream)?;
    let token: GithubToken = response
        .error_for_status()
        .map_err(upstream)?
        .json()
        .await
        .map_err(upstream)?;
    if let Some(token) = token.access_token {
        let user = app
            .http
            .get("https://api.github.com/user")
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .bearer_auth(token)
            .send()
            .await
            .map_err(upstream)?
            .error_for_status()
            .map_err(upstream)?
            .json()
            .await
            .map_err(upstream)?;
        return Ok(GithubResult::Approved(user));
    }
    match token.error.as_deref() {
        Some("authorization_pending") => Ok(GithubResult::Wait(false)),
        Some("slow_down") => Ok(GithubResult::Wait(true)),
        Some("expired_token" | "access_denied") => Ok(GithubResult::Expired),
        _ => Err(StatusCode::BAD_GATEWAY),
    }
}

fn upstream(_: reqwest::Error) -> StatusCode {
    StatusCode::BAD_GATEWAY
}
