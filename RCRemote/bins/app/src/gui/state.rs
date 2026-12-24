//! The platform-neutral picture of the interface.
//!
//! The drawing layer reads only this snapshot, so Windows, Linux and macOS
//! render the same pages from the same code. Each platform fills it in from
//! its own services; a platform without a feature leaves the matching fields
//! at their defaults and the page simply shows that the feature is off.

use super::layout::Page;
use super::theme::Appearance;
use crate::tr;
use std::net::SocketAddrV4;

pub const HOST_KIND_IDLE: u8 = 0;
pub const HOST_KIND_LISTEN: u8 = 1;

/// The desktop whose preferences and help text the settings page presents.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsPlatform {
    Windows,
    MacOS,
    Linux,
}

impl SettingsPlatform {
    pub const fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOS
        } else {
            Self::Linux
        }
    }
}

/// How the app starts with the desktop session.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Startup {
    #[default]
    Off,
    ThisCopy,
    OtherCopy,
}

impl Startup {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Off => tr!("已关闭", "Off"),
            Self::ThisCopy => tr!("已开启", "On"),
            Self::OtherCopy => tr!("由另一份 RCRemote 自启", "Another copy starts at login"),
        }
    }
}

/// What the close button does.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum CloseChoice {
    #[default]
    Ask,
    Tray,
    Quit,
}

impl CloseChoice {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => tr!("每次询问", "Ask"),
            Self::Tray => tr!("最小化到托盘", "Minimize to Tray"),
            Self::Quit => tr!("直接退出", "Quit"),
        }
    }
}

/// Where an update check stands.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    Current,
    Available(String),
    Downloading(String),
    Ready(String),
    Installing(String),
    Failed,
    /// This build cannot update itself; a new version is installed by hand.
    Unsupported,
}

impl UpdateStatus {
    pub fn can_check(&self) -> bool {
        matches!(self, Self::Idle | Self::Current | Self::Failed)
    }

    pub(super) fn label(&self) -> String {
        match self {
            Self::Idle => tr!("尚未检查", "Not checked yet").into(),
            Self::Checking => tr!("正在检查", "Checking…").into(),
            Self::Current => tr!("已是最新版本", "Up to date").into(),
            Self::Available(v) => tr!(format!("发现新版本 {v}"), format!("Version {v} available")),
            Self::Downloading(v) => tr!(format!("正在下载 {v}"), format!("Downloading {v}")),
            Self::Ready(v) => tr!(format!("{v} 已就绪"), format!("{v} ready to install")),
            Self::Installing(v) => tr!(format!("正在准备安装 {v}"), format!("Preparing to install {v}")),
            Self::Failed => tr!("更新失败", "Update failed").into(),
            Self::Unsupported => tr!("需要手动下载", "Download manually").into(),
        }
    }
}

/// Where the public route stands.
#[derive(Clone, Default)]
pub enum PublicStatus {
    /// Nothing has been tried yet.
    #[default]
    Closed,
    /// Asking the router to open the port.
    Working,
    /// The router opened the port.
    Open,
    /// The router would not, or could not be reached.
    Unavailable(String),
}

/// What the relay page shows about a registration on a relay node.
#[derive(Clone, Default)]
pub struct RelayRegistration {
    /// The destination stays reserved while the registration reconnects.
    pub target: String,
    /// The connection code, once the node has accepted us.
    pub code: Option<String>,
    pub copy_result: Option<bool>,
}

#[derive(Clone)]
pub struct Snapshot {
    // ── This machine as a host ──
    #[cfg(target_os = "macos")]
    pub macos_host: bool,
    pub host_code: String,
    pub host_status: String,
    pub host_notice: Option<&'static str>,
    pub host_kind: u8,
    pub host_address: Option<SocketAddrV4>,
    /// A controller connected to this machine, if any.
    pub controller: Option<String>,
    /// The public socket address the router opened.
    pub public_address: Option<SocketAddrV4>,
    pub public_status: PublicStatus,

    // ── The relay pages ──
    pub relay_node_running: bool,
    pub relay_node_status: String,
    pub relay_registration: Option<RelayRegistration>,
    pub relay_registration_status: String,
    pub relay_registration_notice: String,
    pub relay_node_line: Option<String>,

    // ── Connecting to someone else ──
    pub connecting: bool,
    pub status: String,
    pub preview: Vec<String>,

    // ── Pages and settings ──
    pub page: Page,
    pub organization_home: bool,
    pub settings_platform: SettingsPlatform,
    pub startup: Startup,
    pub auto_update: bool,
    pub update_status: UpdateStatus,
    /// Version waiting for download consent in the root window.
    pub update_prompt: Option<String>,
    pub update_migration: bool,
    pub close_behavior: CloseChoice,
    pub appearance: Appearance,
    /// Which setting shows its explanation, using the stable SettingRow IDs.
    /// 9 is reserved for relay pages.
    pub note_row: Option<u8>,

}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            macos_host: false,
            host_code: String::new(),
            host_status: tr!("正在启动被控服务", "Starting host service").into(),
            host_notice: None,
            host_kind: HOST_KIND_IDLE,
            host_address: None,
            controller: None,
            public_address: None,
            public_status: PublicStatus::Closed,
            relay_node_running: false,
            relay_node_status: String::new(),
            relay_registration: None,
            relay_registration_status: String::new(),
            relay_registration_notice: String::new(),
            relay_node_line: None,
            connecting: false,
            status: String::new(),
            preview: Vec::new(),
            page: Page::Home,
            organization_home: false,
            settings_platform: SettingsPlatform::current(),
            startup: Startup::default(),
            auto_update: true,
            update_status: UpdateStatus::default(),
            update_prompt: None,
            update_migration: false,
            close_behavior: CloseChoice::default(),
            appearance: Appearance::System,
            note_row: None,
        }
    }
}

