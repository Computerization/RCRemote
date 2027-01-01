//! Messages shared by a self-hosted account service and its desktop clients.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::net::SocketAddrV4;
use std::num::NonZeroU16;
use x25519_dalek::{PublicKey, StaticSecret};

pub const API: &str = "/api/v1";
pub const JOIN_PREFIX: &str = "RCR-ORG-";
pub const RCU_ORGANIZATION_PREFIX: &str = "RCU-ORG1-";
pub const JOIN_HEADER: &str = "x-rcr-join";
pub const DIRECT_MARKER: [u8; 4] = [0xe7, b'R', b'C', b'D'];
pub const MAX_OUTGOING_SESSIONS: usize = 8;
pub const MAX_SYNC_REPORTS: usize = 16;

pub fn service_url(input: &str) -> Result<String, String> {
    let input = input.trim();
    let candidate = if input.contains("://") {
        input.to_owned()
    } else {
        format!("https://{input}")
    };
    let url = url::Url::parse(&candidate).map_err(|_| "组织服务地址无效")?;
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err("组织服务需要 HTTPS，本机测试可使用 HTTP".into());
    }
    if url.host().is_none()
        || url.port() == Some(0)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || candidate.chars().any(char::is_whitespace)
        || candidate.len() > 300
    {
        return Err("组织服务地址无效".into());
    }
    Ok(url.as_str().trim_end_matches('/').into())
}

pub fn join_code(url: &str, secret: Option<&str>) -> Result<String, String> {
    let url = service_url(url)?;
    if secret.is_some_and(|key| !crate::relay::valid_secret(key)) {
        return Err("组织接入密钥无效".into());
    }
    Ok(format!(
        "{JOIN_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(format!("{url}|{}", secret.unwrap_or_default()))
    ))
}

pub fn parse_join_code(input: &str) -> Result<(String, Option<String>), String> {
    let input: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let encoded = input
        .strip_prefix(JOIN_PREFIX)
        .filter(|s| s.len() <= 448)
        .ok_or("请粘贴完整的组织接入码")?;
    let plain = URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or("组织接入码无效，请重新复制")?;
    let (url, secret) = plain.split_once('|').ok_or("组织接入码不完整")?;
    if !secret.is_empty() && !crate::relay::valid_secret(secret) {
        return Err("组织接入码无效，请重新复制".into());
    }
    Ok((
        service_url(url)?,
        (!secret.is_empty()).then(|| secret.to_owned()),
    ))
}

/// Parse the shared RCU code. The token is only sent to the encoded HTTPS
/// directory. The native RCRemote invitation still controls Hub admission.
pub fn parse_rcu_organization_code(input: &str) -> Result<(String, String), String> {
    let invalid = || "请粘贴完整的 RCU 组织码".to_owned();
    if input.len() > 1024 {
        return Err(invalid());
    }
    let compact: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let encoded = compact.strip_prefix(RCU_ORGANIZATION_PREFIX).ok_or_else(invalid)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?;
    let value = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    let (origin, token) = value.split_once('|').ok_or_else(invalid)?;
    if !origin.starts_with("https://")
        || token.len() != 64
        || !token.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(invalid());
    }
    Ok((service_url(origin).map_err(|_| invalid())?, token.to_owned()))
}

#[cfg(test)]
mod join_tests {
    use super::*;

    #[test]
    fn organization_codes_are_portable_and_require_a_trusted_transport() {
        let secret = crate::relay::random_secret();
        let code = join_code("remote.example.org:8443", Some(&secret)).unwrap();
        assert!(!code.contains(char::is_whitespace));
        let wrapped = format!("{}\n{}", &code[..25], &code[25..]);
        assert_eq!(
            parse_join_code(&wrapped).unwrap(),
            ("https://remote.example.org:8443".into(), Some(secret)),
        );
        assert!(join_code("http://remote.example.org", None).is_err());
        assert!(join_code("https://remote.example.org/user", None).is_err());
        assert!(parse_join_code("RCR-ORG-invalid").is_err());
    }

    #[test]
    fn shared_rcu_code_requires_an_https_origin_and_token() {
        let token = "a".repeat(64);
        let encode = |origin: &str, key: &str| {
            format!("{RCU_ORGANIZATION_PREFIX}{}", URL_SAFE_NO_PAD.encode(format!("{origin}|{key}")))
        };
        let origin = "https://rcu.example.org:8443";
        assert_eq!(
            parse_rcu_organization_code(&encode(origin, &token)).unwrap(),
            (origin.to_owned(), token.clone())
        );
        assert!(parse_rcu_organization_code(&encode("http://127.0.0.1:8080", &token)).is_err());
        assert!(parse_rcu_organization_code(&encode("https://rcu.example.org/docs", &token)).is_err());
        assert!(parse_rcu_organization_code(&encode(origin, "weak")).is_err());
    }
}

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
    Pending {
        interval: u64,
    },
    Authorized {
        token: String,
        account: String,
        #[serde(default)]
        display_name: String,
        #[serde(default)]
        github_id: u64,
    },
    Expired,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RelayNode {
    pub id: String,
    pub address: String,
    pub region: String,
    pub country: String,
    pub city: String,
    #[serde(default, skip_serializing_if = "RelayDisplay::is_empty")]
    pub display: RelayDisplay,
}

/// Optional presentation metadata. The node ID remains the routing key.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct RelayDisplay {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name_zh: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name_en: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub city_en: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence: Option<NonZeroU16>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub large_region: String,
}

impl RelayDisplay {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RelayLoad {
    pub percent: u8,
    pub online: bool,
    pub accepting: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Device {
    pub id: String,
    /// Hub-issued epoch of the target credential; absent on legacy devices and hubs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_epoch: Option<String>,
    pub name: String,
    pub can_host: bool,
    pub account: String,
    pub version: String,
    pub protocol: u16,
}

/// Presence reported by a boot service while desktop sync is unavailable.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BootDevice {
    pub id: String,
    pub name: String,
}

pub const MAX_DESKTOP_PREVIEW_BYTES: usize = 6 * 1024;
pub const MAX_DESKTOP_PREVIEW_EDGE: u32 = 384;

pub fn encode_desktop_preview(jpeg: &[u8]) -> Option<String> {
    (!jpeg.is_empty() && jpeg.len() <= MAX_DESKTOP_PREVIEW_BYTES)
        .then(|| URL_SAFE_NO_PAD.encode(jpeg))
}

pub const HD_PREVIEW_BYTES: usize = 48 * 1024;
pub const HD_PREVIEW_EDGE: u32 = 960;
pub const HD_SYNC_BYTES: usize = 96 * 1024;

pub fn encode_hd_preview(jpeg: &[u8]) -> Option<String> {
    (!jpeg.is_empty() && jpeg.len() <= HD_PREVIEW_BYTES).then(|| URL_SAFE_NO_PAD.encode(jpeg))
}

pub fn decode_desktop_preview(encoded: &str) -> Option<Vec<u8>> {
    if encoded.len() > MAX_DESKTOP_PREVIEW_BYTES * 4 / 3 { return None; }
    decode_hd_preview(encoded)
}

pub fn decode_hd_preview(encoded: &str) -> Option<Vec<u8>> {
    if encoded.len() > HD_PREVIEW_BYTES * 4 / 3 {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    (bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9])).then_some(bytes)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct DeviceCardRequest {
    #[serde(default)]
    pub wants_hd: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hd_wallpaper: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<DeviceHardware>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub known_previews: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper: Option<DesktopPreviewReport>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopPreviewReport {
    Image(String),
    Clear,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct DeviceCards {
    #[serde(default)]
    pub supports_hd: bool,
    pub offline_devices: Vec<OfflineDevice>,
    pub preview_devices: Vec<String>,
    pub previews: BTreeMap<String, DesktopPreview>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_wallpaper: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OfflineDevice {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DesktopPreview {
    pub revision: String,
    pub jpeg: String,
    #[serde(default)]
    pub wallpaper: bool,
}

/// The offer is checked in memory and never stored in diagnostics.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSample {
    pub offer_id: String,
    pub version: String,
    pub platform: String,
    pub role: String,
    pub route: String,
    pub codec: String,
    pub target_fps: u32,
    pub fps: u32,
    pub kbps: u32,
    pub rtt_ms: u32,
    pub drops: u32,
}

/// Structured diagnostics. No decoder messages, file paths, or packet contents.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticCodec {
    H264,
    Hevc,
    Av1,
    H264_444,
    Avc444,
    Delta,
}

impl DiagnosticCodec {
    pub fn from_wire(codec: u8) -> Option<Self> {
        use crate::proto::*;
        match codec {
            VIDEO_CODEC_H264 => Some(Self::H264),
            VIDEO_CODEC_HEVC => Some(Self::Hevc),
            VIDEO_CODEC_AV1 => Some(Self::Av1),
            VIDEO_CODEC_H264_444 => Some(Self::H264_444),
            VIDEO_CODEC_AVC444 => Some(Self::Avc444),
            VIDEO_CODEC_DESKTOP => Some(Self::Delta),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecStage {
    EncoderDiscovery,
    HardwareRoundTrip,
    SoftwareDecodeRoundTrip,
    DecoderAvailable,
    DecoderInit,
    DecoderFrame,
    FfmpegLookup,
    FfmpegEncode,
    FfmpegDecode,
    FfmpegValidate,
    ControllerFallback,
    HostFallback,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecResult {
    Passed,
    Failed,
    Unavailable,
    Timeout,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodecDiagnostic {
    pub codec: DiagnosticCodec,
    pub stage: CodecStage,
    pub result: CodecResult,
    pub elapsed_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_error: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_vendor: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_device: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_codec: Option<DiagnosticCodec>,
}

pub const MAX_CODEC_DIAGNOSTICS: usize = 48;

pub const MAX_LOG_EVENTS: usize = 12;
pub const MAX_LOG_TEMPLATE: usize = 384;
pub const LOG_NUMERIC_FIELDS: &[&str] = &[
    "elapsed_ms", "rtt_ms", "fps", "target_fps", "kbps", "drops", "codec", "next",
    "frames", "queue_ms", "width", "height", "status", "code", "hresult",
];
pub const VIDEO_LOG_NUMERIC_FIELDS: &[&str] = &[
    "video_session", "epoch", "request", "frame_id", "expected", "ready", "reordered",
    "keyframe", "packets", "buffered", "invalid", "replaced", "rejected", "recoveries",
    "stream_busy", "send_failed", "bytes", "quic_rtt_ms", "target_kbps", "gpu",
    "assembly_us", "decode_wait_us", "decode_us", "capture_us", "encode_us", "confirm_us",
    "transport", "decoder_mask", "confirmed_epoch", "confirmed_request", "needs_keyframe",
];

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticLogEvent {
    pub level: u8,
    pub module: String,
    pub line: u32,
    pub template: String,
    pub first_ms: u64,
    pub last_ms: u64,
    pub count: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
}

impl DiagnosticLogEvent {
    pub fn numeric_value(value: &str) -> bool {
        if let Some(hex) = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")) {
            (1..=8).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit())
        } else {
            value.len() <= 14 && value.bytes().any(|b| b.is_ascii_digit())
                && value.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-'))
                && value.parse::<f64>().is_ok()
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticLogBatch {
    pub id: String,
    pub events: Vec<DiagnosticLogEvent>,
    pub omitted: u32,
}

/// Progress reported by the device that received the opaque update request ID.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceUpdateReport {
    pub id: String,
    pub state: String,
}

#[derive(Default, Deserialize, Serialize)]
pub struct SyncRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_cards: Option<DeviceCardRequest>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub controlled: bool,
    /// An explicit request for this device to check the official stable release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_report: Option<DeviceUpdateReport>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accepts_updates: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage: Vec<UsageSample>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub codec_diagnostics: Vec<CodecDiagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_logs: Option<DiagnosticLogBatch>,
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
    #[serde(default)]
    pub multi_session: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connect_many: Vec<ConnectRequest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cancel_targets: Vec<String>,
    /// Desired parallel handovers keyed by the still-live offer ID. Withdrawing
    /// a proposal releases only the candidate. Legacy hubs ignore this field.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub route_switches: BTreeMap<String, ConnectRequest>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub direct_checks: BTreeMap<String, Vec<SocketAddrV4>>,
    /// Negative LAN checks can arrive before the host finishes STUN. A caller
    /// advertising this flag can handle an empty address list via rendezvous.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_rendezvous: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionMethod {
    #[default]
    Auto,
    Direct,
    Relay,
}

impl ConnectionMethod {
    pub fn is_auto(&self) -> bool {
        *self == Self::Auto
    }

    pub fn allows(self, path: &Path) -> bool {
        matches!(
            (self, path),
            (Self::Auto, _)
                | (Self::Direct, Path::Direct { .. })
                | (Self::Relay, Path::Relay { .. })
        )
    }
}

/// Normal outgoing slots are hexadecimal device IDs. A handover has an
/// independent reply slot until the controller authenticates its new route.
pub fn switch_slot(current_id: &str) -> String {
    format!("switch:{current_id}")
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ConnectRequest {
    pub target: String,
    /// Copied from the selected Device, including for handovers and retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_epoch: Option<String>,
    pub public_key: [u8; 32],
    pub bitrate_kbps: u32,
    #[serde(default)]
    pub relay_only: bool,
    #[serde(default, skip_serializing_if = "ConnectionMethod::is_auto")]
    pub connection_method: ConnectionMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_node: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct SyncReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_cards: Option<DeviceCards>,
    /// Public directory device ID for this hosting-capable session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_device_id: Option<String>,
    /// Whether this authenticated organization session has management access.
    #[serde(default)]
    pub administrator: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub controlled_devices: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub update_devices: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub update_status: BTreeMap<String, String>,
    /// Opaque ID for a local check of the official stable release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_request: Option<String>,
    #[serde(default)]
    pub telemetry_enabled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_codec_diagnostics: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_video_log_fields: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub codec_diagnostics_saved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_logs_received: Option<String>,
    pub account: String,
    #[serde(default)]
    pub github_id: u64,
    #[serde(default)]
    pub version: String,
    pub devices: Vec<Device>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boot_devices: Vec<BootDevice>,
    pub relays: Vec<RelayNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_loads: Option<BTreeMap<String, RelayLoad>>,
    pub offers: Vec<HostOffer>,
    pub outgoing: Option<Outgoing>,
    #[serde(default)]
    pub supports_multi_session: bool,
    #[serde(default)]
    pub supports_route_switch: bool,
    /// False when absent, so protected hosting can fail closed on old hubs.
    #[serde(default)]
    pub supports_host_epoch: bool,
    #[serde(default)]
    pub supports_direct_candidates: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outgoing_many: BTreeMap<String, Outgoing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_presets: Option<RelayPresets>,
    /// Optional presentation hint for the device making this HTTP request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_location: Option<EgressLocation>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EgressLocation {
    /// ISO 3166-1 alpha-2 country code.
    pub country: String,
    /// Optional ISO 3166-2 subdivision, including the country prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

impl EgressLocation {
    pub fn from_iso_codes(country: &str, subdivision: Option<&str>) -> Option<Self> {
        if !Self::valid_country(country) {
            return None;
        }
        let region = subdivision
            .filter(|code| Self::valid_subdivision(code))
            .map(|code| format!("{country}-{code}"));
        Some(Self {
            country: country.into(),
            region,
        })
    }

    pub fn relay_region_hint(&self) -> &str {
        if !Self::valid_country(&self.country) {
            return "";
        }
        self.region
            .as_deref()
            .filter(|region| {
                region.split_once('-').is_some_and(|(country, code)| {
                    country == self.country && Self::valid_subdivision(code)
                })
            })
            .unwrap_or(&self.country)
    }

    fn valid_country(code: &str) -> bool {
        code.len() == 2 && code.bytes().all(|byte| byte.is_ascii_uppercase())
    }

    fn valid_subdivision(code: &str) -> bool {
        (1..=3).contains(&code.len())
            && code.bytes().all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct RelayPresets {
    pub presets_kbps: Vec<u32>,
    /// An absent value means the account has no custom bitrate cap.
    pub custom_max_kbps: Option<u32>,
    pub allow_unlimited: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct HostOffer {
    pub id: String,
    pub path: Path,
    pub peer_key: [u8; 32],
    pub bitrate_kbps: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_bitrate_kbps: Option<u32>,
    pub registration_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_policy: Option<crate::rate::adaptive::Policy>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Dial {
    pub id: String,
    pub path: Path,
    pub peer_key: [u8; 32],
    /// Zero for direct transport. For a relay this is the room's media ceiling.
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
    // Sent only to clients that explicitly requested a forced direct route.
    CheckDirect {
        id: String,
        addresses: Vec<SocketAddrV4>,
    },
    Ready {
        route: Dial,
    },
    Active {
        id: String,
    },
    Failed {
        message: String,
    },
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

/// Human-readable inventory reported by a device. Not an authorization source.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DeviceHardware {
    pub platform: String,
    pub cpu: String,
    pub gpu: String,
    pub memory_mib: u64,
    pub display: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DeviceDetails {
    pub id: String,
    pub name: String,
    pub last_seen: Option<u64>,
    pub online: bool,
    pub version: String,
    pub protocol: Option<u16>,
    pub can_host: Option<bool>,
    pub hardware: Option<DeviceHardware>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSelection {
    pub id: String,
    pub online: bool,
}
