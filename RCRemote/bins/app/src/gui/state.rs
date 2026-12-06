//! The platform-neutral picture of the interface.
//!
//! The drawing layer reads only this snapshot, so Windows, Linux and macOS
//! render the same pages from the same code. Each platform fills it in from
//! its own services; a platform without a feature leaves the matching fields
//! at their defaults and the page simply shows that the feature is off.

use super::layout::Page;
use super::theme::Appearance;
use rcremote::peer::PeerInfo;
use rcremote::transport::TransportKind;
use std::net::SocketAddrV4;

pub const HOST_KIND_IDLE: u8 = 0;
pub const HOST_KIND_LISTEN: u8 = 1;

/// How the app starts with the desktop session.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Startup {
    #[default]
    Off,
    ThisCopy,
    OtherCopy,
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
            Self::Ask => "每次询问",
            Self::Tray => "最小化到托盘",
            Self::Quit => "直接退出",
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
    Downloading(String),
    Ready(String),
    Failed,
    /// This build cannot update itself; a new version is installed by hand.
    Unsupported,
}

impl UpdateStatus {
    pub fn can_check(&self) -> bool {
        matches!(self, Self::Idle | Self::Current | Self::Failed)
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
    pub connected: bool,
    pub status: String,
    pub preview: Vec<String>,
    pub saved_devices: usize,

    // ── Pages and settings ──
    pub page: Page,
    pub organization_home: bool,
    pub startup: Startup,
    pub auto_update: bool,
    pub update_status: UpdateStatus,
    pub close_behavior: CloseChoice,
    pub appearance: Appearance,
    /// Which settings row shows its explanation, if any. 9 is the relay page.
    pub note_row: Option<u8>,

    // ── The remote session ──
    pub session_bar: bool,
    pub overlay: bool,
    pub rate_panel: bool,
    pub fullscreen: bool,
    pub route: TransportKind,
    pub peer: Option<PeerInfo>,
    pub remote_size: (u32, u32),
    pub screen_size: (u32, u32),
    pub fps: u32,
    pub kbps: u32,
    pub rtt: Option<u32>,
    pub target_fps: u32,
    pub bitrate_kbps: u32,
    pub allocated_bitrate_kbps: Option<u32>,
    pub monitor: u8,
    pub monitors: usize,
    pub actual_true_color: bool,
    pub view_only: bool,
    pub clipboard_sync: bool,
    pub limited: bool,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            host_code: String::new(),
            host_status: "正在启动被控服务".into(),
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
            connected: false,
            status: String::new(),
            preview: Vec::new(),
            saved_devices: 0,
            page: Page::Home,
            organization_home: false,
            startup: Startup::default(),
            auto_update: true,
            update_status: UpdateStatus::default(),
            close_behavior: CloseChoice::default(),
            appearance: Appearance::System,
            note_row: None,
            session_bar: false,
            overlay: false,
            rate_panel: false,
            fullscreen: false,
            route: TransportKind::Direct,
            peer: None,
            remote_size: (0, 0),
            screen_size: (0, 0),
            fps: 0,
            kbps: 0,
            rtt: None,
            target_fps: 30,
            bitrate_kbps: 20_000,
            allocated_bitrate_kbps: None,
            monitor: 0,
            monitors: 0,
            actual_true_color: false,
            view_only: false,
            clipboard_sync: true,
            limited: false,
        }
    }
}

