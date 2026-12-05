//! Settings and background tasks shared by the three relay roles.

use crate::{devices, paths, server, ui::post_redraw};
use rcremote::proto::{Reader, Writer};
pub use rcremote::relay::validate_address;
use rcremote::relay::{random_secret, valid_secret, Service};
use rcremote::transport::{ConnectAttempt, RelayTransport};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Default)]
pub struct RelayUi {
    pub enabled: bool,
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
        if parse_invitation(&profile.invitation).ok() != Some((address, key)) {
            profile.connection = None;
        }
        profile.invitation = format!("RCR-NODE {address} {key}");
        let connection = profile
            .connection
            .get_or_insert_with(ConnectionCode::new)
            .clone();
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
        self.profile = profile;
        self.registration = Some(Registration::start(
            address,
            endpoint,
            key.to_owned(),
            connection,
        )?);
        Ok(())
    }

    pub fn renew_registration_code(&mut self) -> Result<(), String> {
        let registration = self.registration.as_mut().ok_or("请先接入中继")?;
        let mut profile = self.profile.clone();
        let (address, _) = parse_invitation(&profile.invitation)?;
        let connection = profile
            .connection
            .as_mut()
            .ok_or("没有已保存的中继连接码")?;
        connection.token = random_secret();
        let code = connection.at(address);
        let token = connection.token.clone();
        profile.save()?;
        *registration.token.lock().unwrap() = token;
        registration.code = code;
        registration.copy_result = None;
        self.profile = profile;
        Ok(())
    }
}

fn parse_port(value: &str) -> Option<u16> {
    value.parse().ok().filter(|&port| port != 0)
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
    connection: Option<ConnectionCode>,
}

#[derive(Clone)]
struct ConnectionCode {
    room: String,
    token: String,
}

impl ConnectionCode {
    fn new() -> Self {
        Self {
            room: random_secret(),
            token: random_secret(),
        }
    }

    fn at(&self, address: &str) -> String {
        format!("rcr-relay://{address}/{} {}", self.room, self.token)
    }
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            port: 9100,
            address: String::new(),
            key: String::new(),
            invitation: String::new(),
            connection: None,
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
        Self::decode(&clear)
    }

    fn decode(clear: &[u8]) -> Result<Self, String> {
        let mut reader = Reader::new(clear);
        let port = reader.u16()?;
        let address = reader.str()?;
        let key = reader.str()?;
        let invitation = reader.str()?;
        // Older profiles end after the node invitation.
        let connection = if reader.remaining() == 0 {
            None
        } else {
            let room = reader.str()?;
            let token = reader.str()?;
            if !valid_secret(&room) || !valid_secret(&token) || reader.remaining() != 0 {
                return Err("中继连接码记录格式有误".into());
            }
            Some(ConnectionCode { room, token })
        };
        Ok(Self {
            port,
            address,
            key,
            invitation,
            connection,
        })
    }

    fn save(&self) -> Result<(), String> {
        let mut writer = Writer::new();
        writer
            .u16(self.port)
            .str(&self.address)
            .str(&self.key)
            .str(&self.invitation);
        if let Some(connection) = &self.connection {
            writer.str(&connection.room).str(&connection.token);
        }
        let path = paths::data_root().join("relay.dpapi");
        devices::save_protected(&path, &writer.finish())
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
    token: Arc<Mutex<String>>,
    pub copy_result: Option<bool>,
    attempt: Arc<ConnectAttempt>,
    status: Arc<Mutex<RegistrationStatus>>,
    wake: thread::Thread,
}

impl Registration {
    fn start(
        address: &str,
        endpoint: String,
        key: String,
        connection: ConnectionCode,
    ) -> Result<Self, String> {
        let code = connection.at(address);
        let room = connection.room;
        let token = Arc::new(Mutex::new(connection.token));
        let cfg = Arc::new(server::ServerConfig {
            token: token.clone(),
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
            token,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_profiles_without_a_connection_code_still_load() {
        let key = random_secret();
        let invitation = format!("RCR-NODE 127.0.0.1:9100 {key}");
        let mut record = Writer::new();
        record
            .u16(9100)
            .str("127.0.0.1:9100")
            .str(&key)
            .str(&invitation);
        let profile = Profile::decode(&record.finish()).unwrap();
        assert_eq!(profile.invitation, invitation);
        assert!(profile.connection.is_none());
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.attempt.cancel();
        self.wake.unpark();
    }
}
