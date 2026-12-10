//! Personal GitHub sign-in. Organization membership has its own authorization.

use crate::hub::profile::{read_private, write_private};
use crate::tr;
use rcremote::hub::{LoginChallenge, LoginPoll, LoginReply, API};
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

pub(crate) const VERIFY_URL: &str = "https://github.com/login/device";
const OFFICIAL_GITHUB_CLIENT_ID: &str = "Ov23lim6pUnjUPsgsRes";

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Identity {
    pub id: u64,
    pub login: String,
    pub name: Option<String>,
}

impl Identity {
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.login)
    }
}

#[derive(Deserialize, Serialize)]
struct Profile {
    #[serde(flatten)]
    identity: Identity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<SavedSession>,
}

impl Profile {
    fn save(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        write_private(profile_path(), &bytes)
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct SavedSession {
    issuer: String,
    token: String,
}

impl SavedSession {
    fn restore(self, issuer: Option<&str>) -> Option<PersonalSession> {
        (issuer == Some(&self.issuer) && valid_credential(&self.token, "rcri_"))
            .then_some(PersonalSession(self))
    }
}

#[derive(Clone)]
pub(crate) struct PersonalSession(SavedSession);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TicketError {
    Expired,
    Unavailable,
}

impl std::fmt::Display for TicketError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Expired => tr!(
                "个人登录已过期，请重新登录",
                "Personal sign-in expired. Sign in again."
            ),
            Self::Unavailable => tr!(
                "无法获取个人登录票据",
                "Could not obtain a personal sign-in ticket"
            ),
        })
    }
}

impl std::error::Error for TicketError {}

impl PersonalSession {
    pub fn issuer(&self) -> &str {
        &self.0.issuer
    }

    /// Requests a ticket on the Hub worker, where a blocking request is safe.
    pub fn ticket(&self, audience: &str) -> Result<String, TicketError> {
        #[derive(Serialize)]
        struct TicketRequest<'a> {
            audience: &'a str,
        }

        #[derive(Deserialize)]
        struct TicketReply {
            ticket: String,
        }

        let client = http_client().map_err(|_| TicketError::Unavailable)?;
        let response = broker_post(&client, self.issuer(), "/ticket")
            .bearer_auth(&self.0.token)
            .json(&TicketRequest { audience })
            .send()
            .map_err(|_| TicketError::Unavailable)?;
        match response.status() {
            StatusCode::UNAUTHORIZED => return Err(TicketError::Expired),
            status if status.is_success() => {}
            _ => return Err(TicketError::Unavailable),
        }
        let reply: TicketReply = response.json().map_err(|_| TicketError::Unavailable)?;
        if !valid_credential(&reply.ticket, "rcrt_") {
            return Err(TicketError::Unavailable);
        }
        Ok(reply.ticket)
    }

    fn revoke(self) {
        std::thread::spawn(move || {
            if let Ok(client) = http_client() {
                let _ = broker_post(&client, self.issuer(), "/logout")
                    .bearer_auth(&self.0.token)
                    .send();
            }
        });
    }
}

pub(crate) struct Account {
    pub identity: Option<Identity>,
    pub code: Option<String>,
    pub status: String,
    flow: Option<Flow>,
    issuer: Result<Option<String>, ()>,
    session: Option<PersonalSession>,
}

struct Flow {
    updates: Receiver<Update>,
    _cancel: Sender<()>,
}

enum SignIn {
    Broker(String),
    GitHub(&'static str),
}

enum Update {
    Approval(String),
    Authorized(Profile),
    Failed(String),
}

impl Account {
    /// An account with no disk-backed identity, for tests that must not read
    /// the user's saved GitHub profile.
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self {
            identity: None,
            code: None,
            status: String::new(),
            flow: None,
            issuer: Ok(None),
            session: None,
        }
    }

    pub fn load() -> Self {
        let issuer = configured_issuer();
        let result = read_private(&profile_path(), 16 * 1024).and_then(|bytes| {
            bytes
                .map(|bytes| {
                    serde_json::from_slice::<Profile>(&bytes).map_err(|error| error.to_string())
                })
                .transpose()
        });
        let (identity, session, status) = match result {
            Ok(Some(profile)) => {
                let session = profile.session.and_then(|session| {
                    session.restore(issuer.as_ref().ok().and_then(|origin| origin.as_deref()))
                });
                (Some(profile.identity), session, String::new())
            }
            Ok(None) => (None, None, String::new()),
            Err(_) => (
                None,
                None,
                tr!(
                    "无法读取本机 GitHub 账号，请重新登录",
                    "Could not read the local GitHub account. Sign in again."
                )
                .into(),
            ),
        };
        Self {
            identity,
            code: None,
            status,
            flow: None,
            issuer,
            session,
        }
    }

    pub fn session(&self) -> Option<PersonalSession> {
        self.session.clone()
    }

    pub fn can_renew(&self) -> bool {
        matches!(self.issuer, Ok(Some(_)))
    }

    /// Removes the expired bearer and keeps the cached display identity.
    pub fn invalidate_session(&mut self) {
        if self.session.take().is_some() {
            if let Some(identity) = self.identity.clone() {
                let profile = Profile {
                    identity,
                    session: None,
                };
                if profile.save().is_err() {
                    self.status = profile_save_error().into();
                }
            }
        }
    }

    pub fn busy(&self) -> bool {
        self.flow.is_some()
    }

    pub fn start(&mut self, context: &eframe::egui::Context) {
        if self.busy() || self.session.is_some() {
            return;
        }
        let sign_in = match self.issuer.as_ref() {
            Ok(Some(issuer)) => SignIn::Broker(issuer.clone()),
            Ok(None) if self.identity.is_some() => return,
            Ok(None) => match oauth_client_id() {
                Some(client_id) => SignIn::GitHub(client_id),
                None => {
                    self.status = tr!(
                        "此版本的 GitHub 登录尚未配置",
                        "GitHub sign-in is unavailable in this build"
                    )
                    .into();
                    return;
                }
            },
            Err(()) => {
                self.status = tr!(
                    "个人登录服务地址无效",
                    "The personal sign-in service URL is invalid"
                )
                .into();
                return;
            }
        };
        let (cancel, cancelled) = mpsc::channel();
        let (output, updates) = mpsc::channel();
        let context = context.clone();
        let publish = move |update| {
            let delivered = output.send(update).is_ok();
            context.request_repaint();
            delivered
        };
        self.code = None;
        self.status = tr!("正在向 GitHub 请求验证码", "Requesting a GitHub code…").into();
        self.flow = Some(Flow {
            updates,
            _cancel: cancel,
        });
        std::thread::spawn(move || {
            let result = match sign_in {
                SignIn::Broker(issuer) => authorize_broker(issuer, cancelled, &publish),
                SignIn::GitHub(client_id) => {
                    authorize(client_id, cancelled, &publish).map(|result| {
                        result.map(|identity| Profile {
                            identity,
                            session: None,
                        })
                    })
                }
            };
            match result {
                Ok(Some(profile)) => {
                    publish(Update::Authorized(profile));
                }
                Ok(None) => {}
                Err(error) => {
                    publish(Update::Failed(error.into()));
                }
            }
        });
    }

    /// Returns the new device code once so the UI can copy it and open GitHub.
    pub fn poll(&mut self) -> Option<&str> {
        match self.flow.as_ref()?.updates.try_recv() {
            Ok(Update::Approval(code)) => {
                self.status = tr!(
                    "验证码已复制，等待 GitHub 授权",
                    "Code copied. Waiting for GitHub authorization…"
                )
                .into();
                self.code = Some(code);
                self.code.as_deref()
            }
            Ok(Update::Authorized(profile)) => {
                self.cancel();
                match profile.save() {
                    Ok(()) => {
                        self.identity = Some(profile.identity);
                        self.session = profile.session.map(PersonalSession);
                    }
                    Err(_) => {
                        if let Some(session) = profile.session.map(PersonalSession) {
                            session.revoke();
                        }
                        self.status = profile_save_error().into();
                    }
                }
                None
            }
            Ok(Update::Failed(error)) => {
                self.cancel();
                self.status = error;
                None
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.cancel();
                self.status = tr!(
                    "GitHub 登录已中断，请重试",
                    "GitHub sign-in was interrupted. Try again."
                )
                .into();
                None
            }
        }
    }

    pub fn cancel(&mut self) {
        self.flow = None;
        self.code = None;
        self.status.clear();
    }

    pub fn logout(&mut self) -> Result<(), &'static str> {
        match std::fs::remove_file(profile_path()) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => {
                return Err(tr!(
                    "无法清除本机 GitHub 登录记录",
                    "Could not clear the local GitHub sign-in"
                ))
            }
        }
        self.cancel();
        self.identity = None;
        if let Some(session) = self.session.take() {
            session.revoke();
        }
        Ok(())
    }
}

fn profile_path() -> PathBuf {
    let file = if cfg!(windows) {
        "github-account.dpapi"
    } else {
        "github-account.json"
    };
    crate::paths::data_root().join(file)
}

fn profile_save_error() -> &'static str {
    tr!(
        "无法保存本机 GitHub 账号",
        "Could not save the local GitHub account"
    )
}

fn configured_issuer() -> Result<Option<String>, ()> {
    match std::env::var_os("RCR_ACCOUNT_ISSUER") {
        Some(value) => canonical_issuer(value.to_str().ok_or(())?).map(Some),
        None => option_env!("RCR_ACCOUNT_ISSUER")
            .filter(|value| !value.is_empty())
            .map(canonical_issuer)
            .transpose(),
    }
}

fn canonical_issuer(input: &str) -> Result<String, ()> {
    let (scheme, authority) = input.split_once("://").ok_or(())?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    if !scheme.eq_ignore_ascii_case("https")
        || authority.is_empty()
        || authority.contains(['/', '\\', '@', '?', '#'])
        || authority
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(());
    }
    let url = Url::parse(input).map_err(|_| ())?;
    if url.host().is_none() || url.port() == Some(0) {
        return Err(());
    }
    Ok(url.origin().ascii_serialization())
}

fn valid_credential(token: &str, prefix: &str) -> bool {
    token.strip_prefix(prefix).is_some_and(rcremote::relay::valid_secret)
}

fn http_client() -> Result<Client, reqwest::Error> {
    Client::builder()
        .user_agent("RCRemote")
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .build()
}

fn broker_post(client: &Client, issuer: &str, path: &str) -> RequestBuilder {
    client
        .post(format!("{issuer}{API}/identity{path}"))
        .header("Accept", "application/json")
}

fn broker_json<T: serde::de::DeserializeOwned>(request: RequestBuilder) -> Result<T, &'static str> {
    let unavailable = tr!(
        "无法完成个人登录服务请求，请稍后重试",
        "Could not complete the personal sign-in request. Try again."
    );
    let response = request.send().map_err(|_| unavailable)?;
    if !response.status().is_success() {
        return Err(unavailable);
    }
    response.json().map_err(|_| unavailable)
}

fn authorize_broker(
    issuer: String,
    cancelled: Receiver<()>,
    publish: &impl Fn(Update) -> bool,
) -> Result<Option<Profile>, &'static str> {
    let client = http_client().map_err(|_| {
        tr!(
            "无法连接个人登录服务",
            "Could not connect to the personal sign-in service"
        )
    })?;
    let challenge: LoginChallenge = broker_json(broker_post(&client, &issuer, "/login"))?;
    if challenge.verification_uri != VERIFY_URL
        || challenge.id.is_empty()
        || challenge.user_code.trim().is_empty()
    {
        return Err(tr!(
            "个人登录服务返回了无效的验证码",
            "The personal sign-in service returned an invalid code"
        ));
    }
    let expired = tr!(
        "GitHub 验证码已过期，请重新登录",
        "The GitHub code expired. Sign in again."
    );
    let deadline = Instant::now() + Duration::from_secs(challenge.expires_in.min(900));
    let mut interval = challenge.interval;
    let poll = LoginPoll { id: challenge.id };
    if !publish(Update::Approval(challenge.user_code)) {
        return Ok(None);
    }
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let delay = Duration::from_secs(interval.clamp(1, 900));
        if cancelled.recv_timeout(remaining.min(delay)) != Err(RecvTimeoutError::Timeout) {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            return Err(expired);
        }
        match broker_json(broker_post(&client, &issuer, "/login/poll").json(&poll))? {
            LoginReply::Pending { interval: next } => interval = next,
            LoginReply::Expired => return Err(expired),
            LoginReply::Authorized {
                token,
                account,
                display_name,
                github_id,
            } => {
                if !valid_credential(&token, "rcri_") || github_id == 0 || account.trim().is_empty() {
                    return Err(tr!(
                        "个人登录服务返回了无效的账号信息",
                        "The personal sign-in service returned an invalid account"
                    ));
                }
                let identity = Identity {
                    id: github_id,
                    login: account,
                    name: (!display_name.trim().is_empty()).then_some(display_name),
                };
                return Ok(Some(Profile {
                    identity,
                    session: Some(SavedSession { issuer, token }),
                }));
            }
        }
    }
}

fn oauth_client_id() -> Option<&'static str> {
    Some(option_env!("RCR_GITHUB_CLIENT_ID").unwrap_or(OFFICIAL_GITHUB_CLIENT_ID)).filter(|id| {
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.')
    })
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: Option<String>,
    error: Option<String>,
}

fn authorize(
    client_id: &str,
    cancelled: Receiver<()>,
    publish: &impl Fn(Update) -> bool,
) -> Result<Option<Identity>, &'static str> {
    let unreachable = tr!(
        "无法完成 GitHub 请求，请检查网络后重试",
        "Could not reach GitHub. Check the network and try again."
    );
    let expired = tr!(
        "GitHub 验证码已过期，请重新登录",
        "The GitHub code expired. Sign in again."
    );
    let client = http_client().map_err(|_| unreachable)?;
    let code: DeviceCode = client
        .post("https://github.com/login/device/code")
        .header("Accept", "application/json")
        .form(&[("client_id", client_id)])
        .send()
        .and_then(Response::error_for_status)
        .and_then(Response::json)
        .map_err(|_| unreachable)?;
    if code.verification_uri != VERIFY_URL
        || code.device_code.is_empty()
        || code.user_code.is_empty()
    {
        return Err(tr!(
            "GitHub 返回了无效的验证码",
            "GitHub returned an invalid code"
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(code.expires_in.min(900));
    let mut interval = code.interval.max(5).min(900);
    if !publish(Update::Approval(code.user_code)) {
        return Ok(None);
    }
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(expired);
        };
        if cancelled.recv_timeout(remaining.min(Duration::from_secs(interval)))
            != Err(RecvTimeoutError::Timeout)
        {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            return Err(expired);
        }
        let reply: TokenReply = client
            .post("https://github.com/login/oauth/access_token")
            .header("Accept", "application/json")
            .form(&[
                ("client_id", client_id),
                ("device_code", code.device_code.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .send()
            .and_then(Response::error_for_status)
            .and_then(Response::json)
            .map_err(|_| unreachable)?;
        if let Some(token) = reply.access_token {
            let user: Identity = client
                .get("https://api.github.com/user")
                .header("Accept", "application/vnd.github+json")
                .bearer_auth(token)
                .send()
                .and_then(Response::error_for_status)
                .and_then(Response::json)
                .map_err(|_| unreachable)?;
            if user.id == 0 || user.login.is_empty() {
                return Err(tr!(
                    "GitHub 返回了无效的账号信息",
                    "GitHub returned an invalid account"
                ));
            }
            return Ok(Some(user));
        }
        match reply.error.as_deref() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += 5,
            Some("expired_token") => return Err(expired),
            Some("access_denied") => {
                return Err(tr!("已拒绝 GitHub 授权", "GitHub authorization denied"))
            }
            _ => {
                return Err(tr!(
                    "GitHub 登录失败，请重新尝试",
                    "GitHub sign-in failed. Try again."
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issuer_requires_an_explicit_https_origin() {
        assert_eq!(
            canonical_issuer("https://ACCOUNTS.example.org:443/").unwrap(),
            "https://accounts.example.org"
        );
        assert_eq!(
            canonical_issuer("https://accounts.example.org:8443").unwrap(),
            "https://accounts.example.org:8443"
        );
        for address in [
            "accounts.example.org",
            "http://accounts.example.org",
            "https:///accounts.example.org",
            "https://accounts.example.org:0",
            "https://@accounts.example.org",
            "https://accounts.example.org/.",
            "https://accounts.example.org/?",
            "https://accounts.example.org/#",
            "https://accounts.example.org\t",
        ] {
            assert!(canonical_issuer(address).is_err(), "{address:?}");
        }
    }

    #[test]
    fn legacy_profile_keeps_its_display_identity() {
        let legacy = br#"{"id":12,"login":"octocat","name":"Octocat"}"#;
        let mut profile: Profile = serde_json::from_slice(legacy).unwrap();
        assert_eq!(profile.identity.id, 12);
        assert_eq!(profile.identity.display_name(), "Octocat");
        assert!(profile.session.is_none());
        profile.session = Some(SavedSession {
            issuer: "https://accounts.example.org".into(),
            token: format!("rcri_{}", "a".repeat(32)),
        });
        let bytes = serde_json::to_vec(&profile).unwrap();
        let legacy_compatible: Identity = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(legacy_compatible.login, "octocat");
        let restored: Profile = serde_json::from_slice(&bytes).unwrap();
        assert!(restored.session.is_some());
    }

    #[test]
    fn saved_session_requires_the_configured_issuer() {
        let issuer = "https://accounts.example.org";
        let saved = SavedSession {
            issuer: issuer.into(),
            token: format!("rcri_{}", "a".repeat(32)),
        };
        assert!(saved.clone().restore(None).is_none());
        assert!(saved
            .clone()
            .restore(Some("https://other.example.org"))
            .is_none());
        assert_eq!(saved.restore(Some(issuer)).unwrap().issuer(), issuer);
    }
}
