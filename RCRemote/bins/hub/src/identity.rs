use axum::extract::{Extension, State};
use axum::http::uri::Authority;
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::{extract::Request, routing::post, Json, Router};
use rcremote::hub::{service_url, LoginChallenge, LoginPoll, LoginReply, API};
use rcremote::relay::{random_secret, valid_secret};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::oauth::{self, DevicePoll, PendingLogins, VerifiedIdentity};
use crate::{
    bearer_value, database_error,
    store::{token_hash, unix_time},
    App,
};

#[cfg(test)]
mod tests;

const SESSION_PREFIX: &str = "rcri_";
const TICKET_PREFIX: &str = "rcrt_";
const SESSION_TTL_SECS: u64 = 30 * 24 * 60 * 60;
const TICKET_TTL: Duration = Duration::from_secs(60);
const MAX_SESSIONS: usize = 4096;
const MAX_TICKETS: usize = 4096;
const MAX_ACCOUNT_TICKETS: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    origin: String,
    github_client_id: Option<String>,
    issuer: Option<String>,
}

#[derive(Default)]
pub(crate) struct Settings {
    origin: String,
    issuer_client_id: Option<String>,
    target: Option<Target>,
}

impl Settings {
    pub fn new(config: Option<&Config>) -> Result<Self, String> {
        let Some(config) = config else {
            return Ok(Self::default());
        };
        if !canonical_origin(&config.origin) {
            return Err("identity.origin 须为规范的 HTTPS 源地址".into());
        }
        let issuer_client_id = config
            .github_client_id
            .as_ref()
            .map(|client_id| {
                if client_id.is_empty()
                    || !client_id.bytes().all(|byte| byte.is_ascii_alphanumeric())
                {
                    return Err(
                        "identity.github_client_id 须为已启用 Device Flow 的 GitHub OAuth 应用 ID",
                    );
                }
                Ok(client_id.clone())
            })
            .transpose()?;
        let target = config
            .issuer
            .as_ref()
            .map(|issuer| {
                if !canonical_origin(issuer) {
                    return Err("identity.issuer 须为规范的 HTTPS 源地址");
                }
                Ok(Target {
                    issuer: issuer.clone(),
                    redeem_url: format!("{issuer}{API}/identity/redeem"),
                    audience: config.origin.clone(),
                })
            })
            .transpose()?;
        Ok(Self {
            origin: config.origin.clone(),
            issuer_client_id,
            target,
        })
    }

    fn open_issuer(&self, database: &Path) -> rusqlite::Result<Option<Arc<Issuer>>> {
        self.issuer_client_id
            .as_ref()
            .map(|client_id| {
                Ok(Arc::new(Issuer {
                    client_id: client_id.clone(),
                    pending: PendingLogins::default(),
                    credentials: Mutex::new(Credentials::open(database, self.origin.clone())?),
                }))
            })
            .transpose()
    }

    pub fn routes(self, database: &Path) -> Result<Router<App>, String> {
        let issuer = self
            .open_issuer(database)
            .map_err(|error| error.to_string())?;
        Ok(self.build_routes(issuer))
    }

    fn build_routes(self, issuer: Option<Arc<Issuer>>) -> Router<App> {
        if issuer.is_none() && self.target.is_none() {
            return Router::new();
        }
        let mut router = Router::new();
        if let Some(issuer) = issuer {
            router = router.merge(
                Router::new()
                    .route("/identity/login", post(begin))
                    .route("/identity/login/poll", post(poll))
                    .route("/identity/ticket", post(ticket))
                    .route("/identity/redeem", post(redeem))
                    .route("/identity/logout", post(logout))
                    .layer(Extension(issuer)),
            );
        }
        if let Some(target) = self.target {
            router = router.merge(
                Router::new()
                    .route("/login/ticket", post(login_with_ticket))
                    .layer(Extension(target)),
            );
        }
        router.route_layer(from_fn_with_state(self.origin, require_origin))
    }
}

fn canonical_origin(value: &str) -> bool {
    value.starts_with("https://") && service_url(value).is_ok_and(|canonical| canonical == value)
}

async fn require_origin(
    State(origin): State<String>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let authority = request
        .headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .and_then(|host| host.parse::<Authority>().ok());
    if !authority.is_some_and(|authority| {
        service_url(&format!("https://{authority}")).is_ok_and(|canonical| canonical == origin)
    }) {
        return Err(StatusCode::MISDIRECTED_REQUEST);
    }
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

struct Issuer {
    client_id: String,
    pending: PendingLogins,
    credentials: Mutex<Credentials>,
}

#[derive(Clone)]
struct Target {
    issuer: String,
    redeem_url: String,
    audience: String,
}

type Digest = [u8; 32];

struct Credentials {
    database: Connection,
    origin: String,
    tickets: HashMap<Digest, Ticket>,
}

struct Ticket {
    session: Digest,
    github_id: u64,
    audience: String,
    expires: Instant,
}

impl Credentials {
    fn open(path: &Path, origin: String) -> rusqlite::Result<Self> {
        let database = Connection::open(path)?;
        database.busy_timeout(Duration::from_secs(2))?;
        database.execute_batch(
            "CREATE TABLE IF NOT EXISTS identity_sessions (
                token_hash BLOB PRIMARY KEY NOT NULL,
                issuer_origin TEXT NOT NULL,
                github_id INTEGER NOT NULL,
                account TEXT NOT NULL,
                display_name TEXT NOT NULL,
                expires_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS identity_sessions_expiry ON identity_sessions(expires_at);",
        )?;
        Ok(Self {
            database,
            origin,
            tickets: HashMap::new(),
        })
    }

    fn create_session(
        &mut self,
        identity: &VerifiedIdentity,
        now: u64,
    ) -> Result<String, StatusCode> {
        let token = format!("{SESSION_PREFIX}{}", random_secret());
        let tx = self.database.transaction().map_err(database_error)?;
        tx.execute("DELETE FROM identity_sessions WHERE expires_at <= ?", [now])
            .map_err(database_error)?;
        let inserted = tx.execute(
            "INSERT INTO identity_sessions (token_hash, issuer_origin, github_id, account, display_name, expires_at)
             SELECT ?, ?, ?, ?, ?, ? WHERE (SELECT count(*) FROM identity_sessions) < ?",
            params![token_hash(&token), self.origin, identity.github_id, identity.account,
                identity.display_name, now + SESSION_TTL_SECS, MAX_SESSIONS],
        ).map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        if inserted == 0 {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        Ok(token)
    }

    fn session(&self, digest: Digest, now: u64) -> Result<VerifiedIdentity, StatusCode> {
        self.database
            .query_row(
                "SELECT github_id, account, display_name FROM identity_sessions
             WHERE token_hash = ? AND issuer_origin = ? AND expires_at > ?",
                params![digest, self.origin, now],
                |row| {
                    Ok(VerifiedIdentity {
                        github_id: row.get(0)?,
                        account: row.get(1)?,
                        display_name: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(database_error)?
            .ok_or(StatusCode::UNAUTHORIZED)
    }

    fn issue_ticket(
        &mut self,
        token: &str,
        audience: String,
        now: Instant,
        unix_now: u64,
    ) -> Result<String, StatusCode> {
        let session_id = token_hash(token);
        let identity = self.session(session_id, unix_now)?;
        self.tickets.retain(|_, ticket| ticket.expires > now);
        let account_tickets = self
            .tickets
            .values()
            .filter(|ticket| ticket.github_id == identity.github_id)
            .count();
        if self.tickets.len() >= MAX_TICKETS || account_tickets >= MAX_ACCOUNT_TICKETS {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let ticket = format!("{TICKET_PREFIX}{}", random_secret());
        self.tickets.insert(
            token_hash(&ticket),
            Ticket {
                session: session_id,
                github_id: identity.github_id,
                audience,
                expires: now + TICKET_TTL,
            },
        );
        Ok(ticket)
    }

    fn redeem(
        &mut self,
        proof: &str,
        audience: &str,
        now: Instant,
        unix_now: u64,
    ) -> Result<VerifiedIdentity, StatusCode> {
        let proof = token_hash(proof);
        let ticket = self
            .tickets
            .get(&proof)
            .filter(|ticket| ticket.expires > now && ticket.audience == audience)
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let identity = self.session(ticket.session, unix_now)?;
        self.tickets.remove(&proof);
        Ok(identity)
    }

    fn revoke(&mut self, token: &str) -> Result<(), StatusCode> {
        let session = token_hash(token);
        self.database
            .execute(
                "DELETE FROM identity_sessions WHERE token_hash = ? AND issuer_origin = ?",
                params![session, self.origin],
            )
            .map_err(database_error)?;
        self.tickets.retain(|_, ticket| ticket.session != session);
        Ok(())
    }
}

fn valid_credential(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(valid_secret)
}

fn personal_bearer(headers: &HeaderMap) -> Result<&str, StatusCode> {
    bearer_value(headers)
        .filter(|token| valid_credential(token, SESSION_PREFIX))
        .ok_or(StatusCode::UNAUTHORIZED)
}

async fn begin(
    State(app): State<App>,
    Extension(issuer): Extension<Arc<Issuer>>,
) -> Result<Json<LoginChallenge>, StatusCode> {
    oauth::begin_device_flow(&app, &issuer.client_id, &issuer.pending)
        .await
        .map(Json)
}

async fn poll(
    State(app): State<App>,
    Extension(issuer): Extension<Arc<Issuer>>,
    Json(poll): Json<LoginPoll>,
) -> Result<Json<LoginReply>, StatusCode> {
    let reply =
        match oauth::poll_device_flow(&app, &issuer.client_id, &issuer.pending, &poll.id).await? {
            DevicePoll::Pending { interval } => LoginReply::Pending { interval },
            DevicePoll::Expired => LoginReply::Expired,
            DevicePoll::Approved(identity) => {
                let token = issuer
                    .credentials
                    .lock()
                    .unwrap()
                    .create_session(&identity, unix_time())?;
                identity.authorized(token)
            }
        };
    Ok(Json(reply))
}

#[derive(Deserialize)]
struct Audience {
    audience: String,
}

#[derive(Serialize)]
struct TicketReply {
    ticket: String,
}

async fn ticket(
    Extension(issuer): Extension<Arc<Issuer>>,
    headers: HeaderMap,
    Json(Audience { audience }): Json<Audience>,
) -> Result<Json<TicketReply>, StatusCode> {
    let token = personal_bearer(&headers)?;
    if !canonical_origin(&audience) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let ticket = issuer.credentials.lock().unwrap().issue_ticket(
        token,
        audience,
        Instant::now(),
        unix_time(),
    )?;
    Ok(Json(TicketReply { ticket }))
}

#[derive(Deserialize, Serialize)]
struct RedeemRequest {
    ticket: String,
    audience: String,
}

async fn redeem(
    Extension(issuer): Extension<Arc<Issuer>>,
    Json(request): Json<RedeemRequest>,
) -> Result<Json<VerifiedIdentity>, StatusCode> {
    if !canonical_origin(&request.audience) || !valid_credential(&request.ticket, TICKET_PREFIX) {
        return Err(StatusCode::BAD_REQUEST);
    }
    issuer
        .credentials
        .lock()
        .unwrap()
        .redeem(
            &request.ticket,
            &request.audience,
            Instant::now(),
            unix_time(),
        )
        .map(Json)
}

async fn logout(
    Extension(issuer): Extension<Arc<Issuer>>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    issuer
        .credentials
        .lock()
        .unwrap()
        .revoke(personal_bearer(&headers)?)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct TicketLogin {
    ticket: String,
    issuer: String,
}

async fn login_with_ticket(
    State(app): State<App>,
    Extension(target): Extension<Target>,
    headers: HeaderMap,
    Json(login): Json<TicketLogin>,
) -> Result<Json<LoginReply>, StatusCode> {
    oauth::require_join(&app, &headers)?;
    if login.issuer != target.issuer {
        return Err(StatusCode::FORBIDDEN);
    }
    if !valid_credential(&login.ticket, TICKET_PREFIX) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let response = app
        .http
        .post(target.redeem_url)
        .json(&RedeemRequest {
            ticket: login.ticket,
            audience: target.audience,
        })
        .send()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if response.status() == StatusCode::UNAUTHORIZED {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if response.status() != StatusCode::OK {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let identity: VerifiedIdentity = response.json().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    if identity.github_id == 0 || identity.account.is_empty() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    oauth::authorize(&app, identity).map(Json)
}
