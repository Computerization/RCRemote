//! Personal GitHub sign-in. Organization membership has its own authorization.

use crate::tr;
use crate::hub::profile::{read_private, write_private};
use reqwest::blocking::Client;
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

pub(crate) struct Account {
    pub identity: Option<Identity>,
    pub code: Option<String>,
    pub status: String,
    flow: Option<Flow>,
}

struct Flow {
    updates: Receiver<Update>,
    _cancel: Sender<()>,
}

enum Update {
    Approval(String),
    Authorized(Identity),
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
        }
    }

    pub fn load() -> Self {
        let result = read_private(&profile_path(), 16 * 1024).and_then(|bytes| {
            bytes
                .map(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
                .transpose()
        });
        let (identity, status) = match result {
            Ok(identity) => (identity, String::new()),
            Err(_) => (None, tr!("无法读取本机 GitHub 账号，请重新登录", "Could not read the local GitHub account. Sign in again.").into()),
        };
        Self {
            identity,
            code: None,
            status,
            flow: None,
        }
    }

    pub fn busy(&self) -> bool {
        self.flow.is_some()
    }

    pub fn start(&mut self, context: &eframe::egui::Context) {
        if self.busy() || self.identity.is_some() {
            return;
        }
        let Some(client_id) = oauth_client_id() else {
            self.status = tr!("此版本的 GitHub 登录尚未配置", "GitHub sign-in is unavailable in this build").into();
            return;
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
        std::thread::spawn(move || match authorize(client_id, cancelled, &publish) {
            Ok(Some(identity)) => {
                publish(Update::Authorized(identity));
            }
            Ok(None) => {}
            Err(error) => {
                publish(Update::Failed(error.into()));
            }
        });
    }

    /// Returns the new device code once so the UI can copy it and open GitHub.
    pub fn poll(&mut self) -> Option<&str> {
        match self.flow.as_ref()?.updates.try_recv() {
            Ok(Update::Approval(code)) => {
                self.status = tr!("验证码已复制，等待 GitHub 授权", "Code copied. Waiting for GitHub authorization…").into();
                self.code = Some(code);
                self.code.as_deref()
            }
            Ok(Update::Authorized(identity)) => {
                self.cancel();
                let saved = serde_json::to_vec(&identity)
                    .map_err(|error| error.to_string())
                    .and_then(|bytes| write_private(profile_path(), &bytes));
                match saved {
                    Ok(()) => self.identity = Some(identity),
                    Err(_) => self.status = tr!("无法保存本机 GitHub 账号", "Could not save the local GitHub account").into(),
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
                self.status = tr!("GitHub 登录已中断，请重试", "GitHub sign-in was interrupted. Try again.").into();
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
            Err(_) => return Err(tr!("无法清除本机 GitHub 登录记录", "Could not clear the local GitHub sign-in")),
        }
        self.cancel();
        self.identity = None;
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
    let unreachable = tr!("无法完成 GitHub 请求，请检查网络后重试", "Could not reach GitHub. Check the network and try again.");
    let expired = tr!("GitHub 验证码已过期，请重新登录", "The GitHub code expired. Sign in again.");
    let client = Client::builder()
        .user_agent("RCRemote")
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|_| unreachable)?;
    let code: DeviceCode = client
        .post("https://github.com/login/device/code")
        .header("Accept", "application/json")
        .form(&[("client_id", client_id)])
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(reqwest::blocking::Response::json)
        .map_err(|_| unreachable)?;
    if code.verification_uri != VERIFY_URL
        || code.device_code.is_empty()
        || code.user_code.is_empty()
    {
        return Err(tr!("GitHub 返回了无效的验证码", "GitHub returned an invalid code"));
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
            .and_then(reqwest::blocking::Response::error_for_status)
            .and_then(reqwest::blocking::Response::json)
            .map_err(|_| unreachable)?;
        if let Some(token) = reply.access_token {
            let user: Identity = client
                .get("https://api.github.com/user")
                .header("Accept", "application/vnd.github+json")
                .bearer_auth(token)
                .send()
                .and_then(reqwest::blocking::Response::error_for_status)
                .and_then(reqwest::blocking::Response::json)
                .map_err(|_| unreachable)?;
            if user.id == 0 || user.login.is_empty() {
                return Err(tr!("GitHub 返回了无效的账号信息", "GitHub returned an invalid account"));
            }
            return Ok(Some(user));
        }
        match reply.error.as_deref() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += 5,
            Some("expired_token") => return Err(expired),
            Some("access_denied") => return Err(tr!("已拒绝 GitHub 授权", "GitHub authorization denied")),
            _ => return Err(tr!("GitHub 登录失败，请重新尝试", "GitHub sign-in failed. Try again.")),
        }
    }
}
