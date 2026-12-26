use crate::tr;
use reqwest::blocking::Client;
use reqwest::{Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

use super::{Query, Tab};

pub(super) struct Api {
    client: Client,
    base: Url,
    token: String,
}

pub(super) struct Failure(pub(super) String);

impl Api {
    pub(super) fn new(client: Client, origin: &str, token: String) -> Result<Self, Failure> {
        let base = Url::parse(&format!("{origin}{}/admin/", rcremote::hub::API))
            .map_err(|_| Failure(tr!("组织地址无效。", "Invalid organization address.").into()))?;
        Ok(Self {
            client,
            base,
            token,
        })
    }

    fn url(&self, path: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("validated organization URL")
            .pop_if_empty()
            .extend(path);
        url
    }

    fn request(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<reqwest::blocking::Response, Failure> {
        let mut request = self
            .client
            .request(method, self.url(path))
            .timeout(Duration::from_secs(20))
            .bearer_auth(&self.token);
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().map_err(|error| {
            Failure(
                if error.is_timeout() {
                    tr!(
                        "组织服务响应超时。请刷新确认当前状态。",
                        "The organization service timed out. Refresh to check the current state."
                    )
                } else {
                    tr!(
                        "无法连接组织服务。",
                        "Could not reach the organization service."
                    )
                }
                .into(),
            )
        })?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let message = match status {
            StatusCode::UNAUTHORIZED => tr!("组织服务未接受当前登录。请检查组织是否已升级至支持内置管理的版本，或登录是否过期。", "The organization service rejected your sign-in. Check that the Hub supports built-in management and that your sign-in is current."),
            StatusCode::FORBIDDEN => tr!("此账号无权执行此操作。", "Your account does not have permission for this action."),
            StatusCode::NOT_FOUND => tr!("找不到此项目或管理接口。请刷新。", "The item or management endpoint was not found. Refresh to check."),
            StatusCode::CONFLICT => tr!("状态已变化或设置冲突。", "The state has changed or the settings conflict."),
            _ => tr!("组织服务未能处理此请求。", "The organization service could not process this request."),
        };
        let is_text = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/plain"));
        // Validation messages from Hub are plain text. Don't display proxy HTML or authentication bodies.
        let detail =
            if is_text && !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                response
                    .text()
                    .ok()
                    .filter(|text| !text.trim().is_empty() && text.chars().count() <= 300)
            } else {
                None
            };
        Err(Failure(format!(
            "{} ({})",
            detail.as_deref().unwrap_or(message),
            status.as_u16()
        )))
    }

    pub(super) fn get<T: DeserializeOwned>(
        &self,
        path: &[&str],
        query: &[(&str, &str)],
    ) -> Result<T, Failure> {
        decode(self.request(Method::GET, path, query, None)?)
    }

    pub(super) fn submit(&self, command: Command) -> Result<Receipt, Failure> {
        let path: Vec<_> = command.path.iter().map(String::as_str).collect();
        let response = self.request(command.method, &path, &[], command.body)?;
        if command.prepare_removal {
            return decode::<Confirmation>(response)
                .map(|reply| Receipt::Removal(reply.confirmation));
        }
        Ok(Receipt::Saved)
    }

    pub(super) fn load(&self, tab: Tab, query: Query) -> Result<Data, Failure> {
        let page = query.page.to_string();
        let mut params = vec![
            ("page", page.as_str()),
            ("page_size", "25"),
            ("q", query.search.as_str()),
        ];
        if let Some(id) = query.github_id.as_deref() {
            params.push(("github_id", id));
        }
        for (key, filter) in [
            ("status", query.directory.status),
            ("role", query.directory.role),
            ("presence", query.directory.presence),
        ] {
            if let Some(value) = filter {
                params.push((key, value));
            }
        }
        match tab {
            Tab::Users => self.get(&["users"], &params).map(Data::Users),
            Tab::Devices => self.get(&["devices"], &params).map(Data::Devices),
            Tab::Diagnostics => {
                let hours = query.hours.to_string();
                if query.search.trim().is_empty() {
                    return self
                        .get(&["telemetry"], &[("hours", &hours)])
                        .map(Data::Usage);
                }
                let before = query.before.map(|value| value.to_string());
                let device = [("device", query.search.as_str())];
                let mut logs = device.to_vec();
                if let Some(before) = before.as_deref() {
                    logs.push(("before", before));
                }
                Ok(Data::Reports(
                    self.get(&["telemetry", "codecs"], &device)?,
                    self.get(&["telemetry", "logs"], &logs)?,
                ))
            }
            _ => {
                let overview = self.get(&["overview"], &[("compact", "true")])?;
                let updates = if tab == Tab::Relays {
                    self.get(&["relay-updates"], &[])?
                } else {
                    Vec::new()
                };
                Ok(Data::Overview(overview, updates))
            }
        }
    }
}

fn decode<T: DeserializeOwned>(response: reqwest::blocking::Response) -> Result<T, Failure> {
    response.json().map_err(|_| {
        Failure(
            tr!(
                "组织服务返回的数据格式无效。",
                "The organization service returned an invalid response."
            )
            .into(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn management_reuses_the_organization_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            drop(listener);
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut stream = BufReader::new(stream);
            for expected in [
                "POST /api/v1/sync HTTP/1.1",
                "GET /api/v1/admin/overview?compact=true HTTP/1.1",
            ] {
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), expected);
                let mut authorized = false;
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    authorized |= line.trim_end() == "authorization: Bearer test-device";
                }
                assert!(authorized);
                stream.get_mut().write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
                ).unwrap();
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        client
            .post(format!("{origin}/api/v1/sync"))
            .bearer_auth("test-device")
            .send()
            .unwrap()
            .bytes()
            .unwrap();
        let api = Api::new(client.clone(), &origin, "test-device".into())
            .map_err(|failure| failure.0)
            .unwrap();
        let reply: Value = api
            .get(&["overview"], &[("compact", "true")])
            .map_err(|failure| failure.0)
            .unwrap();
        assert_eq!(reply, serde_json::json!({}));
        server.join().unwrap();
    }
}

pub(super) struct Command {
    pub method: Method,
    pub path: Vec<String>,
    pub body: Option<Value>,
    pub prepare_removal: bool,
}

impl Command {
    pub(super) fn new(method: Method, path: &[&str], body: Option<Value>) -> Self {
        Self {
            method,
            path: path.iter().map(|segment| (*segment).into()).collect(),
            body,
            prepare_removal: false,
        }
    }
}

#[derive(Deserialize)]
struct Confirmation {
    confirmation: String,
}

pub(super) enum Receipt {
    Saved,
    Removal(String),
}

pub(super) enum Data {
    Overview(Overview, Vec<RelayUpdate>),
    Users(Page<User>),
    Devices(Page<Device>),
    Usage(Usage),
    Reports(Reports<CodecReport>, Reports<LogReport>),
}

#[derive(Deserialize)]
pub(super) struct Overview {
    pub version: String,
    pub totals: Totals,
    pub sessions: Vec<Session>,
    pub relays: Vec<Relay>,
    pub audit: Vec<Audit>,
    #[serde(flatten)]
    pub policy: Policy,
}

#[derive(Deserialize)]
pub(super) struct Totals {
    pub devices: Count,
    pub users: Count,
}

#[derive(Deserialize)]
pub(super) struct Count {
    pub total: u64,
    pub online: u64,
}

#[derive(Deserialize)]
pub(super) struct Page<T> {
    pub items: Vec<T>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

#[derive(Deserialize)]
pub(super) struct User {
    pub github_id: String,
    pub login: String,
    pub role: String,
    pub status: String,
    pub administrator: bool,
    pub device_count: u64,
    pub online_device_count: u64,
}

#[derive(Deserialize)]
pub(super) struct Device {
    pub id: String,
    pub github_id: String,
    pub login: String,
    pub name: String,
    pub status: String,
    pub online: bool,
    pub boot_only: bool,
    pub version: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Session {
    pub id: String,
    pub controller: String,
    pub host: String,
    pub route: String,
    pub state: String,
    pub relay_id: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub duration_seconds: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct Audit {
    pub unix_time: u64,
    pub action: String,
    pub actor: String,
    pub target: String,
    pub node: String,
}

#[derive(Clone, Deserialize)]
pub(super) struct Relay {
    #[serde(flatten)]
    pub node: rcremote::hub::RelayNode,
    pub enabled: bool,
    pub healthy: bool,
    pub allow_updates: bool,
    pub version: Option<String>,
    pub ingress_mbps: u32,
    pub egress_mbps: u32,
    pub capacity: u64,
    pub node_capacity: Option<u64>,
    pub occupied_rooms: u64,
    pub effective_room_capacity: u64,
    pub priority: u16,
    pub removal_ready: bool,
    pub removal_state: Option<String>,
    pub removal_detail: Option<String>,
    pub probe: Value,
}

#[derive(Deserialize)]
pub(super) struct RelayUpdate {
    pub node: String,
    pub version: String,
    pub state: String,
    pub detail: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Versions {
    pub versions: Vec<Release>,
}

#[derive(Deserialize)]
pub(super) struct Release {
    pub version: String,
    pub published_at: String,
    pub notes: Option<String>,
}

#[derive(Clone, Deserialize)]
pub(super) struct Policy {
    pub admission_percent: u32,
    pub headroom_percent: u32,
    pub member_max_kbps: u32,
    pub vip_max_kbps: u32,
    pub presets_kbps: Vec<u32>,
    pub vip_github_users: Vec<String>,
    pub owner_github_user: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Usage {
    pub enabled: bool,
    pub retention_days: u64,
    pub truncated: bool,
    pub rows: Vec<Value>,
}

#[derive(Deserialize)]
pub(super) struct Reports<T> {
    pub rows: Vec<T>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(rename = "next")]
    pub next_before: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct CodecReport {
    pub device: String,
    pub version: String,
    pub at: u64,
    pub report: rcremote::hub::CodecDiagnostic,
}

#[derive(Deserialize)]
pub(super) struct LogReport {
    pub device: String,
    pub version: String,
    pub received_at: u64,
    pub batch: rcremote::hub::DiagnosticLogBatch,
}
