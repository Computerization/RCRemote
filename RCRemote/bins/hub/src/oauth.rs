use axum::http::{HeaderMap, StatusCode};
use axum::{extract::State, Json};
use rcremote::hub::{LoginChallenge, LoginPoll, LoginReply};
use rcremote::relay::random_secret;
use serde::Deserialize;
use std::time::{Duration, Instant};

use crate::App;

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

pub async fn begin(State(app): State<App>, headers: HeaderMap) -> Result<Json<LoginChallenge>, StatusCode> {
    if let Some(expected) = app.join_hash {
        let supplied = headers.get(rcremote::hub::JOIN_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| rcremote::relay::valid_secret(value));
        if !supplied.is_some_and(|value| rcremote::crypto::ct_eq(&crate::store::token_hash(value), &expected)) {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    let _request = app
        .oauth_requests
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    {
        let mut pending = app.pending.lock().unwrap();
        pending.retain(|_, state| state.expires > Instant::now());
        if pending.len() >= 256 {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
    }
    let response = app
        .http
        .post("https://github.com/login/device/code")
        .header("Accept", "application/json")
        .form(&[("client_id", app.github_client_id.as_str())])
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
    app.pending.lock().unwrap().insert(
        id.clone(),
        Pending {
            device_code: code.device_code,
            expires: now + Duration::from_secs(expires_in),
            next: now + Duration::from_secs(interval),
            interval,
            polling: false,
        },
    );
    Ok(Json(LoginChallenge {
        id,
        user_code: code.user_code,
        verification_uri: code.verification_uri,
        expires_in,
        interval,
    }))
}

pub async fn poll(
    State(app): State<App>,
    Json(poll): Json<LoginPoll>,
) -> Result<Json<LoginReply>, StatusCode> {
    let now = Instant::now();
    let device_code = {
        let mut pending = app.pending.lock().unwrap();
        let Some(state) = pending
            .get_mut(&poll.id)
            .filter(|state| state.expires > now)
        else {
            return Ok(Json(LoginReply::Expired));
        };
        if state.polling || now < state.next {
            return Ok(Json(LoginReply::Pending {
                interval: state.interval,
            }));
        }
        state.polling = true;
        state.next = now + Duration::from_secs(state.interval);
        state.device_code.clone()
    };
    let outcome = poll_github(&app, &device_code).await;
    let mut pending = app.pending.lock().unwrap();
    let Some(state) = pending
        .get_mut(&poll.id)
        .filter(|state| state.expires > Instant::now())
    else {
        return Ok(Json(LoginReply::Expired));
    };
    state.polling = false;
    match outcome {
        Ok(GithubResult::Approved(user)) => {
            pending.remove(&poll.id);
            if !app.admits(user.id) {
                return Err(StatusCode::FORBIDDEN);
            }
            let token = app
                .directory
                .lock()
                .unwrap()
                .authorize(user.id, &user.login)
                .map_err(crate::database_error)?
                .ok_or(StatusCode::FORBIDDEN)?;
            Ok(Json(LoginReply::Authorized {
                token,
                account: user.login,
                display_name: user.name.unwrap_or_default(),
                github_id: user.id,
            }))
        }
        Ok(GithubResult::Expired) => {
            pending.remove(&poll.id);
            Ok(Json(LoginReply::Expired))
        }
        Ok(GithubResult::Wait(slow_down)) => {
            if slow_down {
                state.interval = (state.interval + 5).min(120);
            }
            state.next = Instant::now() + Duration::from_secs(state.interval);
            Ok(Json(LoginReply::Pending {
                interval: state.interval,
            }))
        }
        Err(error) => Err(error),
    }
}

enum GithubResult {
    Approved(GithubUser),
    Expired,
    Wait(bool),
}

async fn poll_github(app: &App, device_code: &str) -> Result<GithubResult, StatusCode> {
    let response = app
        .http
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", app.github_client_id.as_str()),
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
