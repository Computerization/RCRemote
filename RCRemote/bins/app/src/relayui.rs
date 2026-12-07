//! Settings and background tasks shared by the three relay roles.

use crate::tr;
use crate::{dpapi, gui, paths, server};
use rcremote::proto::{Reader, Writer};
pub(crate) use rcremote::relay::parse_invitation;
pub use rcremote::relay::validate_address;
use rcremote::quic::relay::{self as udp_relay, Service};
use rcremote::relay::{random_secret, valid_secret};
use rcremote::transport::ConnectAttempt;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const PROFILE_FILE: &str = "relay-v2.dpapi";
const LEGACY_PROFILE_FILE: &str = "relay.dpapi";
const RESUME_NODE: u8 = 1;
const RESUME_REGISTRATION: u8 = 2;

#[derive(Default)]
pub struct RelayUi {
    pub profile: Profile,
    pub node: Option<Service>,
    pub node_status: String,
    pub registration: Option<Registration>,
    pub registration_notice: String,
}

impl RelayUi {
    pub fn restore(profile: Profile) -> Self {
        let mut relay = Self {
            profile,
            ..Self::default()
        };
        if relay.profile.resume_node {
            match Service::start(relay.profile.port, relay.profile.key.clone()) {
                Ok(node) => relay.set_node(node),
                Err(error) => relay.node_status = tr!(format!("无法恢复中继节点 / {error}"), format!("Could not restore the relay node / {error}")),
            }
        }
        if relay.profile.resume_registration {
            match relay.register(&relay.profile) {
                Ok(registration) => relay.registration = Some(registration),
                Err(error) => relay.registration_notice = tr!(format!("无法恢复中继接入 / {error}"), format!("Could not restore the relay connection / {error}")),
            }
        }
        relay
    }

    pub fn start_node(&mut self, port: &str, address: &str) -> Result<(), String> {
        let port = parse_port(port.trim()).ok_or(tr!("监听端口须为 1–65535", "The listening port must be 1–65535"))?;
        let address = address.trim();
        validate_address(address)?;
        let mut profile = self.profile.clone();
        profile.port = port;
        profile.address = address.to_string();
        profile.resume_node = true;
        if profile.key.is_empty() {
            profile.key = random_secret();
        }
        let node = Service::start(port, profile.key.clone())?;
        profile.save()?;
        self.profile = profile;
        self.set_node(node);
        Ok(())
    }

    fn set_node(&mut self, node: Service) {
        let port = node.port();
        self.node_status = tr!(format!("正在监听 UDP {port}"), format!("Listening on UDP {port}"));
        self.node = Some(node);
    }

    pub fn stop_node(&mut self) -> Result<(), String> {
        self.node = None;
        self.profile.resume_node = false;
        self.node_status = tr!("节点已停止", "Node stopped").into();
        self.profile
            .save()
            .map_err(|error| tr!(format!("节点已停止，无法保存停止状态 / {error}"), format!("Node stopped. Could not save the setting / {error}")))
    }

    pub fn invitation(&self) -> String {
        rcremote::relay::invitation(&self.profile.address, &self.profile.key)
    }

    pub fn start_registration(&mut self, input: &str) -> Result<(), String> {
        let (address, key) = parse_invitation(input)?;
        let mut profile = self.profile.clone();
        if !parse_invitation(&profile.invitation).is_ok_and(|old| old.0 == address && old.1 == key) {
            profile.connection = None;
        }
        profile.invitation = rcremote::relay::invitation(&address, &key);
        profile.connection.get_or_insert_with(ConnectionCode::new);
        profile.resume_registration = true;
        let registration = self.register(&profile)?;
        profile.save()?;
        self.profile = profile;
        self.registration = Some(registration);
        Ok(())
    }

    fn register(&self, profile: &Profile) -> Result<Registration, String> {
        let (address, key) = parse_invitation(&profile.invitation)?;
        let connection = profile.connection.clone().ok_or(tr!("没有已保存的中继连接码", "No saved relay code"))?;
        // A local registration can bypass the node's public endpoint.
        let endpoint = self
            .local_node(&address, &key)
            .unwrap_or_else(|| address.clone());
        Registration::start(&address, endpoint, key, connection)
    }

    pub fn stop_registration(&mut self) -> Result<(), String> {
        self.registration = None;
        self.profile.resume_registration = false;
        self.registration_notice = tr!("已停止接入", "Disconnected from relay").into();
        self.profile
            .save()
            .map_err(|error| tr!(format!("已停止接入，无法保存停止状态 / {error}"), format!("Disconnected from relay. Could not save the setting / {error}")))
    }

    pub fn local_node(&self, address: &str, key: &str) -> Option<String> {
        self.node
            .as_ref()
            .filter(|_| address == self.profile.address && key == self.profile.key)
            .map(|node| format!("127.0.0.1:{}", node.port()))
    }

    pub fn renew_registration_code(&mut self) -> Result<(), String> {
        let registration = self.registration.as_mut().ok_or(tr!("请先接入中继", "Connect to a relay first"))?;
        let mut profile = self.profile.clone();
        let (address, _) = parse_invitation(&profile.invitation)?;
        let connection = profile
            .connection
            .as_mut()
            .ok_or(tr!("没有已保存的中继连接码", "No saved relay code"))?;
        connection.token = random_secret();
        let code = connection.at(&address);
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

#[derive(Clone)]
pub struct Profile {
    pub port: u16,
    pub address: String,
    key: String,
    pub invitation: String,
    connection: Option<ConnectionCode>,
    resume_node: bool,
    resume_registration: bool,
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
        format!("rcr-relay://{address}/{}/{}", self.room, self.token)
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
            resume_node: false,
            resume_registration: false,
        }
    }
}

impl Profile {
    pub fn load() -> Result<Self, String> {
        let root = paths::data_root();
        if let Some(clear) = Self::read(root, PROFILE_FILE)? {
            return Self::decode_current(&clear);
        }
        Self::read(root, LEGACY_PROFILE_FILE)?
            .map_or_else(|| Ok(Self::default()), |clear| Self::decode_legacy(&clear))
    }

    fn read(root: &Path, filename: &str) -> Result<Option<Vec<u8>>, String> {
        match std::fs::read(root.join(filename)) {
            Ok(bytes) => dpapi::protected(&bytes, false).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn decode_current(clear: &[u8]) -> Result<Self, String> {
        let (&flags, payload) = clear.split_first().ok_or(tr!("中继配置记录格式有误", "Invalid saved relay settings"))?;
        if flags & !(RESUME_NODE | RESUME_REGISTRATION) != 0 {
            return Err(tr!("中继恢复状态记录格式有误", "Invalid saved relay status").into());
        }
        let mut profile = Self::decode(payload)?;
        profile.resume_node = flags & RESUME_NODE != 0;
        profile.resume_registration = flags & RESUME_REGISTRATION != 0;
        Ok(profile)
    }

    fn decode_legacy(clear: &[u8]) -> Result<Self, String> {
        let mut profile = Self::decode(clear)?;
        // The old profile recorded the code but had no setting for stopped registrations.
        profile.resume_registration =
            profile.connection.is_some() && parse_invitation(&profile.invitation).is_ok();
        Ok(profile)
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
                return Err(tr!("中继连接码记录格式有误", "Invalid saved relay code").into());
            }
            Some(ConnectionCode { room, token })
        };
        Ok(Self {
            port,
            address,
            key,
            invitation,
            connection,
            resume_node: false,
            resume_registration: false,
        })
    }

    fn encode(&self) -> Vec<u8> {
        let flags = (u8::from(self.resume_node) * RESUME_NODE)
            | (u8::from(self.resume_registration) * RESUME_REGISTRATION);
        let mut writer = Writer::new();
        writer
            .u8(flags)
            .u16(self.port)
            .str(&self.address)
            .str(&self.key)
            .str(&self.invitation);
        if let Some(connection) = &self.connection {
            writer.str(&connection.room).str(&connection.token);
        }
        writer.finish()
    }

    fn save(&self) -> Result<(), String> {
        dpapi::save_protected(&paths::data_root().join(PROFILE_FILE), &self.encode())
    }
}

enum RegistrationStatus {
    Connecting,
    Waiting,
    Authenticating,
    Connected(rcremote::peer::PeerInfo),
    Retry(String),
}

pub struct Registration {
    code: String,
    token: Arc<Mutex<String>>,
    pub copy_result: Option<bool>,
    attempt: Arc<ConnectAttempt>,
    status: Arc<Mutex<RegistrationStatus>>,
    node_status: Arc<Mutex<Option<String>>>,
    wake: thread::Thread,
    _profile_lock: File,
}

impl Registration {
    fn start(
        address: &str,
        endpoint: String,
        key: String,
        connection: ConnectionCode,
    ) -> Result<Self, String> {
        // Two copies using the same profile would otherwise keep taking over the same room.
        let profile_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(paths::data_root().join("relay-registration.lock"))
            .map_err(|error| error.to_string())?;
        match profile_lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(tr!("另一个 RCRemote 窗口正在接入中继", "Another RCRemote window is connecting to a relay").into()),
            Err(error) => return Err(error.to_string()),
        }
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
        let node_status = Arc::new(Mutex::new(None));
        let inner_node = node_status.clone();
        let worker = thread::Builder::new()
            .spawn(move || {
                let update = |next| {
                    *inner_status.lock().unwrap() = next;
                    gui::wake();
                };
                while !inner_attempt.is_cancelled() {
                    *inner_node.lock().unwrap() = None;
                    update(RegistrationStatus::Connecting);
                    let transport = udp_relay::connect(
                        &endpoint,
                        &room,
                        Some(&key),
                        true,
                        &inner_attempt,
                        Duration::from_secs(5),
                        |inspection| {
                            *inner_node.lock().unwrap() =
                                Some(crate::connection::registered_node_line(inspection));
                            update(RegistrationStatus::Waiting);
                        },
                    );
                    match transport {
                        Ok(transport) if !inner_attempt.is_cancelled() => {
                            update(RegistrationStatus::Authenticating);
                            let _ = server::handle_client(
                                Box::new(transport),
                                "<relay>",
                                cfg.clone(),
                                |peer| update(RegistrationStatus::Connected(peer.clone())),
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
            node_status,
            wake: worker.thread().clone(),
            _profile_lock: profile_lock,
        })
    }

    pub fn status(&self) -> String {
        match &*self.status.lock().unwrap() {
            RegistrationStatus::Connecting => tr!("正在连接节点", "Connecting to the relay…").into(),
            RegistrationStatus::Waiting => tr!("已上线 · 等待主控连接", "Online · Waiting for controller").into(),
            RegistrationStatus::Authenticating => tr!("正在验证主控", "Verifying the controller…").into(),
            RegistrationStatus::Connected(peer) => {
                crate::connection::peer_line(tr!("主控端", "Controller"), peer, true)
            }
            RegistrationStatus::Retry(error) => tr!(format!("{error}，正在重试"), format!("{error}. Retrying…")),
        }
    }

    pub fn node_status(&self) -> Option<String> {
        self.node_status.lock().unwrap().clone()
    }

    pub fn target(&self) -> &str {
        self.code
            .split_once(' ')
            .map_or(&self.code, |(target, _)| target)
    }

    pub fn code(&self) -> Option<&str> {
        matches!(
            *self.status.lock().unwrap(),
            RegistrationStatus::Waiting
                | RegistrationStatus::Authenticating
                | RegistrationStatus::Connected(_)
        )
        .then_some(self.code.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;
    use std::time::Instant;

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
        let profile = Profile::decode_legacy(&record.finish()).unwrap();
        assert_eq!(profile.invitation, invitation);
        assert!(profile.connection.is_none());
        assert!(!profile.resume_registration && !profile.resume_node);
    }

    #[test]
    fn legacy_saved_registration_resumes_with_its_original_code() {
        let key = random_secret();
        let connection = ConnectionCode::new();
        let invite = format!("RCR-NODE 127.0.0.1:9100 {key}");
        let mut record = Writer::new();
        record
            .u16(9100)
            .str("")
            .str("")
            .str(&invite)
            .str(&connection.room)
            .str(&connection.token);
        let profile = Profile::decode_legacy(&record.finish()).unwrap();
        assert!(!profile.resume_node && profile.resume_registration);
        assert_eq!(
            profile.connection.unwrap().at("127.0.0.1:9100"),
            connection.at("127.0.0.1:9100")
        );
    }

    #[test]
    fn stopped_profile_keeps_the_credentials_without_resuming() {
        let key = random_secret();
        let connection = ConnectionCode::new();
        let profile = Profile {
            invitation: format!("RCR-NODE 127.0.0.1:9100 {key}"),
            connection: Some(connection.clone()),
            ..Profile::default()
        };
        let relay = RelayUi::restore(Profile::decode_current(&profile.encode()).unwrap());
        assert!(relay.node.is_none() && relay.registration.is_none());
        assert_eq!(relay.profile.connection.unwrap().room, connection.room);
    }

    #[test]
    fn reopens_node_and_registers_the_original_room_over_loopback() {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let address = "127.0.0.1:1".to_string();
        let connection = ConnectionCode::new();
        let expected = connection.at(&address);
        let key = random_secret();
        let profile = Profile {
            port,
            invitation: format!("RCR-NODE {address} {key}"),
            address,
            key,
            connection: Some(connection),
            resume_node: true,
            resume_registration: true,
        };
        drop(listener);
        let relay = RelayUi::restore(Profile::decode_current(&profile.encode()).unwrap());
        assert_eq!(relay.node.as_ref().unwrap().port(), port);
        let registration = relay.registration.as_ref().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while registration.code().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(registration.code(), Some(expected.as_str()));
        assert!(
            relay.register(&profile).is_err(),
            "a second worker must not take over the room"
        );
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.attempt.cancel();
        self.wake.unpark();
    }
}
