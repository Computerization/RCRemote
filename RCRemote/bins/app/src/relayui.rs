//! Settings and background tasks shared by the three relay roles.

use crate::{devices, paths, server, ui::post_redraw};
use rcremote::proto::{Reader, Writer};
use rcremote::relay::{random_secret, valid_secret, Service};
use rcremote::transport::{ConnectAttempt, RelayTransport};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Default)]
pub struct RelayUi {
    pub enabled: bool,
    pub page_open: bool,
    pub settings_error: bool,
    pub profile: Profile,
    pub node: Option<Service>,
    pub node_status: String,
    pub registration: Option<Registration>,
    pub registration_notice: String,
}

impl RelayUi {
    pub fn stop(&mut self) {
        self.registration = None;
        self.node = None;
        self.node_status.clear();
        self.registration_notice.clear();
    }

    pub fn start_node(&mut self, port: &str, address: &str) -> Result<(), String> {
        let port = parse_port(port.trim()).ok_or("监听端口须为 1–65535")?;
        let address = address.trim();
        validate_address(address)?;
        let mut profile = self.profile.clone();
        profile.port = port;
        profile.address = address.to_string();
        if profile.key.is_empty() {
            profile.key = random_secret();
        }
        let node = Service::start(port, profile.key.clone())?;
        profile.save()?;
        self.profile = profile;
        self.node = Some(node);
        self.node_status = format!("正在监听 TCP {port}");
        Ok(())
    }

    pub fn invitation(&self) -> String {
        format!("RCR-NODE {} {}", self.profile.address, self.profile.key)
    }

    pub fn start_registration(&mut self, input: &str) -> Result<(), String> {
        let (address, key) = parse_invitation(input)?;
        let mut profile = self.profile.clone();
        profile.invitation = input.trim().into();
        profile.save()?;
        // A node on this machine is reachable without hairpinning through its public endpoint.
        let endpoint = self
            .node
            .as_ref()
            .filter(|_| address == self.profile.address && key == self.profile.key)
            .map_or_else(
                || address.to_owned(),
                |node| format!("127.0.0.1:{}", node.port()),
            );
        self.registration = Some(Registration::start(address, endpoint, key.to_owned())?);
        self.profile = profile;
        Ok(())
    }
}

fn parse_port(value: &str) -> Option<u16> {
    value.parse().ok().filter(|&port| port != 0)
}

pub fn validate_address(address: &str) -> Result<(), String> {
    let valid = address.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty()
            && address.len() <= 259
            && parse_port(port).is_some()
            && host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .map_or_else(
                    || {
                        host.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
                    },
                    |ip| ip.parse::<std::net::Ipv6Addr>().is_ok(),
                )
    });
    if valid {
        Ok(())
    } else {
        Err("请输入 域名:端口 或 IP:端口".into())
    }
}

pub(crate) fn is_node_invitation(input: &str) -> bool {
    input.split_whitespace().next() == Some("RCR-NODE")
}

pub(crate) fn parse_invitation(input: &str) -> Result<(&str, &str), String> {
    let mut words = input.split_whitespace();
    if let (Some("RCR-NODE"), Some(address), Some(key), None) =
        (words.next(), words.next(), words.next(), words.next())
    {
        if valid_secret(key) {
            validate_address(address)?;
            return Ok((address, key));
        }
    }
    Err("请粘贴节点复制的完整接入信息".into())
}

#[derive(Clone)]
pub struct Profile {
    pub port: u16,
    pub address: String,
    key: String,
    pub invitation: String,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            port: 9100,
            address: String::new(),
            key: String::new(),
            invitation: String::new(),
        }
    }
}

impl Profile {
    pub fn load() -> Result<Self, String> {
        let encrypted = match std::fs::read(paths::data_root().join("relay.dpapi")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default())
            }
            Err(error) => return Err(error.to_string()),
        };
        let clear = devices::protected(&encrypted, false)?;
        let mut reader = Reader::new(&clear);
        let port = reader.u16()?;
        let address = reader.str()?;
        let key = reader.str()?;
        let invitation = reader.str()?;
        Ok(Self {
            port,
            address,
            key,
            invitation,
        })
    }

    fn save(&self) -> Result<(), String> {
        let mut writer = Writer::new();
        writer
            .u16(self.port)
            .str(&self.address)
            .str(&self.key)
            .str(&self.invitation);
        let encrypted = devices::protected(&writer.finish(), true)?;
        let path = paths::data_root().join("relay.dpapi");
        let scratch = path.with_file_name(format!("relay-{}.tmp", random_secret()));
        std::fs::write(&scratch, encrypted).map_err(|error| error.to_string())?;
        if let Err(error) = std::fs::rename(&scratch, path) {
            let _ = std::fs::remove_file(scratch);
            return Err(error.to_string());
        }
        Ok(())
    }
}

enum RegistrationStatus {
    Connecting,
    Waiting,
    Authenticating,
    Connected,
    Retry(String),
}

pub struct Registration {
    code: String,
    pub copy_result: Option<bool>,
    attempt: Arc<ConnectAttempt>,
    status: Arc<Mutex<RegistrationStatus>>,
    wake: thread::Thread,
}

impl Registration {
    fn start(address: &str, endpoint: String, key: String) -> Result<Self, String> {
        let room = random_secret();
        let token = random_secret();
        let code = format!("rcr-relay://{address}/{room} {token}");
        let cfg = Arc::new(server::ServerConfig {
            token: Arc::new(Mutex::new(token)),
            ..Default::default()
        });
        let attempt = Arc::new(ConnectAttempt::default());
        let status = Arc::new(Mutex::new(RegistrationStatus::Connecting));
        let inner_attempt = attempt.clone();
        let inner_status = status.clone();
        let worker = thread::Builder::new()
            .spawn(move || {
                let update = |next| {
                    *inner_status.lock().unwrap() = next;
                    post_redraw();
                };
                while !inner_attempt.is_cancelled() {
                    update(RegistrationStatus::Connecting);
                    let transport = RelayTransport::connect_private(
                        &endpoint,
                        &room,
                        Some(&key),
                        &inner_attempt,
                        || update(RegistrationStatus::Waiting),
                    );
                    match transport {
                        Ok(transport) if !inner_attempt.is_cancelled() => {
                            update(RegistrationStatus::Authenticating);
                            let _ = server::handle_client(
                                Box::new(transport),
                                "<relay>",
                                cfg.clone(),
                                || update(RegistrationStatus::Connected),
                            );
                            inner_attempt.finish();
                        }
                        Ok(_) => break,
                        Err(error) => {
                            inner_attempt.finish();
                            if inner_attempt.is_cancelled() {
                                break;
                            }
                            update(RegistrationStatus::Retry(error));
                            thread::park_timeout(Duration::from_secs(3));
                        }
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            code,
            copy_result: None,
            attempt,
            status,
            wake: worker.thread().clone(),
        })
    }

    pub fn status(&self) -> String {
        match &*self.status.lock().unwrap() {
            RegistrationStatus::Connecting => "正在连接节点".into(),
            RegistrationStatus::Waiting => "已上线 · 等待主控连接".into(),
            RegistrationStatus::Authenticating => "正在验证主控".into(),
            RegistrationStatus::Connected => "主控已连接".into(),
            RegistrationStatus::Retry(error) => format!("{error}，正在重试"),
        }
    }

    pub fn code(&self) -> Option<&str> {
        matches!(
            *self.status.lock().unwrap(),
            RegistrationStatus::Waiting
                | RegistrationStatus::Authenticating
                | RegistrationStatus::Connected
        )
        .then_some(self.code.as_str())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.attempt.cancel();
        self.wake.unpark();
    }
}
