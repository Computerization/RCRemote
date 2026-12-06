//! Messages shared by a self-hosted account service and its desktop clients.

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::net::SocketAddrV4;
use x25519_dalek::{PublicKey, StaticSecret};

pub const API: &str = "/api/v1";
pub const DIRECT_MARKER: [u8; 4] = [0xe7, b'R', b'C', b'D'];

pub fn direct_proof(token: &str, nonce: &[u8; 16], id: &str) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("HMAC key");
    mac.update(b"RCRemote direct admission v1\0");
    mac.update(nonce);
    mac.update(id.as_bytes());
    mac.finalize().into_bytes().into()
}

#[derive(Clone, Deserialize, Serialize)]
pub struct LoginChallenge {
    pub id: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Deserialize, Serialize)]
pub struct LoginPoll {
    pub id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LoginReply {
    Pending { interval: u64 },
    Authorized { token: String, account: String },
    Expired,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RelayNode {
    pub id: String,
    pub address: String,
    pub region: String,
    pub country: String,
    pub city: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub can_host: bool,
    pub account: String,
    pub version: String,
    pub protocol: u16,
}

#[derive(Default, Deserialize, Serialize)]
pub struct SyncRequest {
    pub name: String,
    pub can_host: bool,
    pub allow_cross_account: bool,
    pub version: String,
    pub protocol: u16,
    pub direct_addresses: Vec<SocketAddrV4>,
    pub region: String,
    /// An absent measurement is unknown. A null measurement means unreachable.
    pub latency: BTreeMap<String, Option<u32>>,
    pub reports: Vec<Report>,
    pub connect_to: Option<ConnectRequest>,
    pub cancel: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ConnectRequest {
    pub target: String,
    pub public_key: [u8; 32],
    pub bitrate_kbps: u32,
    pub relay_only: bool,
}

#[derive(Deserialize, Serialize)]
pub struct SyncReply {
    pub account: String,
    pub devices: Vec<Device>,
    pub relays: Vec<RelayNode>,
    pub offers: Vec<HostOffer>,
    pub outgoing: Option<Outgoing>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct HostOffer {
    pub id: String,
    pub path: Path,
    pub peer_key: [u8; 32],
    pub bitrate_kbps: u32,
    pub registration_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_policy: Option<crate::rate::adaptive::Policy>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Dial {
    pub id: String,
    pub path: Path,
    pub peer_key: [u8; 32],
    pub bitrate_kbps: u32,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum Path {
    Direct { addresses: Vec<SocketAddrV4> },
    Relay { relay: RelayNode, room: String },
}

impl Path {
    pub fn node_id(&self) -> &str {
        match self {
            Self::Direct { .. } => "",
            Self::Relay { relay, .. } => &relay.id,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outgoing {
    Waiting,
    Ready { route: Dial },
    Active { id: String },
    Failed { message: String },
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Report {
    pub offer_id: String,
    pub phase: Phase,
    pub public_key: Option<[u8; 32]>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Ready,
    Active,
    Finished,
    Failed,
}

/// The hub exchanges public keys. Only the peers derive the session token.
pub struct SessionKey(StaticSecret);

impl SessionKey {
    pub fn new() -> Self {
        Self(StaticSecret::random())
    }

    pub fn public_key(&self) -> [u8; 32] {
        PublicKey::from(&self.0).to_bytes()
    }

    pub fn derive(&self, peer_key: [u8; 32], room: &str) -> Result<String, &'static str> {
        let shared = self.0.diffie_hellman(&PublicKey::from(peer_key));
        if !shared.was_contributory() {
            return Err("设备会话密钥无效");
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(shared.as_bytes()).expect("HMAC key");
        mac.update(b"RCRemote managed session v1\0");
        mac.update(room.as_bytes());
        Ok(mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect())
    }
}
