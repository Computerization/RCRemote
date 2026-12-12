use crate::{bearer_value, database_error, oauth, store::token_hash, App};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::Json;
use rcremote::hub::{LoginChallenge, LoginPoll, LoginReply};
use rcremote::relay::{random_secret, valid_secret};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PREFIX: &str = "rcr-admin-";
const SESSION_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_SESSIONS: usize = 256;
const NO_STORE: [(header::HeaderName, &'static str); 1] = [(header::CACHE_CONTROL, "no-store")];

#[derive(Default)]
pub(crate) struct AdminLogins {
    pending: oauth::PendingLogins,
    sessions: Mutex<HashMap<[u8; 32], (u64, Instant)>>,
}

impl AdminLogins {
    fn issue(&self, account: u64, now: Instant) -> Result<String, StatusCode> {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, (_, expires)| *expires > now);
        if sessions.len() >= MAX_SESSIONS {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let token = format!("{PREFIX}{}", random_secret());
        sessions.insert(token_hash(&token), (account, now + SESSION_TTL));
        Ok(token)
    }

    pub(crate) fn account(&self, token: &str, now: Instant) -> Option<u64> {
        let key = session_key(token)?;
        let mut sessions = self.sessions.lock().unwrap();
        let (account, expires) = *sessions.get(&key)?;
        if expires <= now {
            sessions.remove(&key);
            return None;
        }
        Some(account)
    }

    pub(crate) fn revoke_account(&self, account: u64) {
        self.sessions
            .lock()
            .unwrap()
            .retain(|_, (id, _)| *id != account);
    }
}

fn session_key(token: &str) -> Option<[u8; 32]> {
    token
        .strip_prefix(PREFIX)
        .filter(|secret| valid_secret(secret))?;
    Some(token_hash(token))
}

pub(super) async fn begin(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<
    (
        [(header::HeaderName, &'static str); 1],
        Json<LoginChallenge>,
    ),
    StatusCode,
> {
    check_enabled(&app)?;
    oauth::require_join(&app, &headers)?;
    let challenge =
        oauth::begin_device_flow(&app, &app.github_client_id, &app.admin_logins.pending).await?;
    Ok((NO_STORE, Json(challenge)))
}

pub(super) async fn poll(
    State(app): State<App>,
    Json(poll): Json<LoginPoll>,
) -> Result<([(header::HeaderName, &'static str); 1], Json<LoginReply>), StatusCode> {
    check_enabled(&app)?;
    let reply = match oauth::poll_device_flow(
        &app,
        &app.github_client_id,
        &app.admin_logins.pending,
        &poll.id,
    )
    .await?
    {
        oauth::DevicePoll::Pending { interval } => LoginReply::Pending { interval },
        oauth::DevicePoll::Expired => LoginReply::Expired,
        oauth::DevicePoll::Approved(identity) => finish(&app, identity, Instant::now())?,
    };
    Ok((NO_STORE, Json(reply)))
}

fn check_enabled(app: &App) -> Result<(), StatusCode> {
    let directory = app.directory.lock().unwrap();
    if app.admin_github_users.is_empty() && directory.owner_github_user().is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(())
}

pub(super) fn finish(
    app: &App,
    identity: oauth::VerifiedIdentity,
    now: Instant,
) -> Result<LoginReply, StatusCode> {
    let directory = app.directory.lock().unwrap();
    let account = identity.github_id;
    if !app.admits(account)
        || !app.is_administrator(&directory, account)
        || !directory
            .store
            .register_admin_account(account, &identity.account)
            .map_err(database_error)?
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let token = app.admin_logins.issue(account, now)?;
    Ok(identity.authorized(token))
}

pub(super) async fn logout(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    let key = bearer_value(&headers)
        .and_then(session_key)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    // Serialize explicit revocation with management mutations.
    let _directory = app.directory.lock().unwrap();
    app.admin_logins.sessions.lock().unwrap().remove(&key);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_are_bounded_and_expire_at_the_deadline() {
        let sessions = AdminLogins::default();
        let now = Instant::now();
        let first = sessions.issue(1, now).unwrap();
        for _ in 1..MAX_SESSIONS {
            sessions.issue(2, now).unwrap();
        }
        assert_eq!(sessions.issue(3, now), Err(StatusCode::TOO_MANY_REQUESTS));
        assert_eq!(sessions.account(&first, now), Some(1));
        let expires = now + SESSION_TTL;
        assert_eq!(sessions.account(&first, expires), None);
        let replacement = sessions.issue(3, expires).unwrap();
        assert_eq!(sessions.account(&replacement, expires), Some(3));
        assert_eq!(sessions.sessions.lock().unwrap().len(), 1);
    }
}
