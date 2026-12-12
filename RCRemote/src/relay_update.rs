//! Control messages exchanged by an organization service and a managed relay.

use serde::{Deserialize, Serialize};

pub const RELEASES: &str = "https://github.com/Computerization/RCRemote/releases";
pub const MAX_ASSET_BYTES: u64 = 32 * 1024 * 1024;
// Keep both phases on the WaitingForIdle wire state for older Hubs.
pub const DOWNLOADING_DETAIL: &str = "正在下载更新包";
pub const WAITING_FOR_IDLE_DETAIL: &str = "等待节点空闲";

pub fn release_redirect(url: &url::Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some(
                "github.com"
                    | "objects.githubusercontent.com"
                    | "release-assets.githubusercontent.com"
            )
        )
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayPlatform {
    LinuxX64,
    LinuxArm64,
    LinuxArmv7,
    WindowsX64,
}

impl RelayPlatform {
    pub fn asset(self) -> &'static str {
        match self {
            Self::LinuxX64 => "rcrrelay-linux-x64",
            Self::LinuxArm64 => "rcrrelay-linux-arm64",
            Self::LinuxArmv7 => "rcrrelay-linux-armv7",
            Self::WindowsX64 => "rcrrelay-windows-x64.exe",
        }
    }
}

#[derive(Deserialize, Serialize)]
pub struct RelayUpdateRequest {
    pub version: String,
    pub platform: RelayPlatform,
    pub report: Option<RelayUpdateReport>,
}

#[derive(Deserialize, Serialize)]
pub struct RelayUpdateReport {
    pub id: String,
    pub state: RelayUpdateState,
    pub detail: Option<String>,
}

impl RelayUpdateReport {
    pub fn is_downloading(&self) -> bool {
        self.state == RelayUpdateState::WaitingForIdle
            && self.detail.as_deref() == Some(DOWNLOADING_DETAIL)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayUpdateState {
    WaitingForIdle,
    Failed,
}

#[derive(Deserialize, Serialize)]
pub struct RelayUpdateReply {
    pub command: Option<RelayUpdateCommand>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RelayUpdateCommand {
    pub id: String,
    pub version: String,
    pub sha256: String,
    pub size: u64,
}

pub fn stable_version(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let part = parts.next()?;
        if part.is_empty()
            || !part.bytes().all(|byte| byte.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

pub fn valid_sha256(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}
