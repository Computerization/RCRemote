//! A controller connection and its native window. Each window owns its
//! input focus, video texture, and stream preferences.

#[path = "session/auto_relay.rs"]
mod auto_relay;
#[cfg(windows)]
#[path = "session/automatic_video.rs"]
mod automatic_video;
#[path = "session/desktop_wait.rs"]
mod desktop_wait;
#[path = "session/transition.rs"]
mod transition;
#[path = "session/remember.rs"]
mod remember;
pub(super) use remember::code_key;
#[cfg(target_os = "macos")]
#[path = "session/macos_gpu.rs"]
mod gpu_video;
#[cfg(target_os = "linux")]
#[path = "session/linux_gpu.rs"]
mod gpu_video;
#[path = "session/video_texture.rs"]
mod video_texture;
#[cfg(windows)]
#[path = "session/gpu_video.rs"]
mod gpu_video;
#[cfg(windows)]
#[path = "session/video_plane.rs"]
mod video_plane;
#[path = "session/window_view.rs"]
mod window_view;
#[path = "session/workspace.rs"]
mod workspace;
#[path = "session/chrome.rs"]
mod chrome;
#[path = "session/menu.rs"]
mod menu;
use menu::{Icon as MenuIcon, MenuRow};

use crate::tr;
use super::{
    input::{CanvasInput, RemoteInput},
    relay_catalog, theme,
};
use crate::{
    client::{ClientHandle, FrameInfo, LatestFrame, NetEvent, VideoMode},
    display::DisplayModes,
    frontend::{preset_label, route_label, SessionStats, FRAME_RATES},
    hub::{Agent, RelayLatency, RelayStatus, Switch},
    telemetry::{HostTimings, Timing},
};
use eframe::egui::{self, Color32, Context, RichText, Ui, ViewportId};
use rcremote::{
    hub::{ConnectionMethod, Dial, Path, RelayNode, RelayPresets},
    peer::PeerInfo,
    rate::{self, adaptive::Profile},
    session::DeviceId,
    transport::TransportKind,
};
use std::{
    path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering}, mpsc::Receiver, Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use video_texture::VideoTexture;

const BITRATE_EDIT_DELAY: Duration = Duration::from_millis(220);
const PRESENTATION_WINDOW: Duration = Duration::from_secs(2);
const HANDOVER_FRAME_TIMEOUT: Duration = Duration::from_secs(8);
const HANDOVER_CONNECT_TIMEOUT: Duration = Duration::from_secs(18);
const HANDOVER_RTT_TIMEOUT: Duration = Duration::from_secs(6);
const MANUAL_HANDOVER_TIMEOUT: Duration = Duration::from_secs(55);
const CANDIDATE_EVENT_BUDGET: usize = 128;
const RELAY_METRICS_HINT: &str =
    "百分比为已预留带宽占节点配置带宽的比例。延迟为本机到该节点的 UDP 探测往返时间。";

pub enum Lifecycle {
    Connected,
    Failed(String),
    Disconnected,
}

/// A relay's menu and custom range come from the organization when available.
#[derive(Clone, Copy)]
pub struct RelayRates<'a> {
    pub presets: &'a [u32],
    pub unlimited: bool,
    pub custom_max: u32,
}

impl RelayRates<'_> {
    pub(super) fn organization(presets: Option<&RelayPresets>) -> RelayRates<'_> {
        match presets {
            Some(policy) => RelayRates {
                presets: &policy.presets_kbps,
                unlimited: policy.allow_unlimited,
                custom_max: policy.custom_max_kbps.unwrap_or(rate::BITRATE_MAX_KBPS),
            },
            None => RelayRates { presets: &[30_000, 20_000, 10_000], unlimited: false, custom_max: 30_000 },
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Section {
    Windows,
    Display,
    FrameRate,
    Quality,
    Effects,
    VideoCodec,
    Bitrate,
    Controls,
    Files,
    Advanced,
}

impl Section {
    fn icon(self) -> MenuIcon {
        match self {
            Self::Windows => MenuIcon::Window,
            Self::Display => MenuIcon::Display,
            Self::FrameRate => MenuIcon::FrameRate,
            Self::Quality => MenuIcon::Quality,
            Self::Effects => MenuIcon::Refresh,
            Self::VideoCodec => MenuIcon::Video,
            Self::Bitrate => MenuIcon::Bitrate,
            Self::Controls => MenuIcon::Input,
            Self::Files => MenuIcon::Files,
            Self::Advanced => MenuIcon::Route,
        }
    }

    fn menu() -> [(Self, &'static str, &'static str); 9] {
        [
            (Self::Display, tr!("屏幕与分辨率", "Displays"), tr!("选择要查看的远端屏幕，或更改该屏幕的分辨率。", "Select a remote display or change its resolution.")),
            (Self::FrameRate, tr!("帧率", "Frame rate"), tr!("设置被控端每秒最多发送多少帧。", "Set the maximum remote frame rate.")),
            (Self::Quality, tr!("画质", "Quality"), tr!("选择画质策略和桌面色深，或请求关键帧。", "Set the quality profile and desktop color depth, or request a keyframe.")),
            (Self::Effects, tr!("画面增强", "Effects"), tr!("在本机生成中间帧或放大低分辨率画面。", "Generate intermediate frames or upscale video locally.")),
            (Self::Controls, tr!("会话控制", "Session"), tr!("管理输入权限、远端声音和剪贴板。", "Manage input permissions, audio and clipboard sync.")),
            (Self::Files, tr!("文件传输", "Files"), tr!("拖入发送到远端桌面，或在两端复制粘贴文件。", "Drop files onto the remote desktop or copy and paste between devices.")),
            (Self::Advanced, tr!("连接方式", "Routing"), tr!("查看当前线路，或通过组织服务切换直连与中继。", "View the current route or switch between direct and relay connections through the organization service.")),
            (Self::VideoCodec, tr!("视频编码", "Video codec"), tr!("选择远端画面使用的编码方式。", "Choose how the remote desktop is encoded.")),
            (Self::Bitrate, tr!("码率", "Bitrate"), tr!("查看直连状态，或设置中继传输的码率上限。", "View direct connection status or set the relay bitrate limit.")),
        ]
    }
}

fn method_label(method: ConnectionMethod) -> &'static str {
    match method {
        ConnectionMethod::Auto => tr!("自动", "Automatic"),
        ConnectionMethod::Direct => tr!("直连", "Direct"),
        ConnectionMethod::Relay => tr!("中继", "Relay"),
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
struct RouteChoice {
    method: ConnectionMethod,
    relay_node: Option<String>,
}

impl From<ConnectionMethod> for RouteChoice {
    fn from(method: ConnectionMethod) -> Self {
        Self { method, relay_node: None }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReservationRefresh {
    Unavailable,
    Reconnect,
    Handover { can_reduce: bool },
}

struct Candidate {
    id: String,
    relay_node: Option<RelayNode>,
    handle: ClientHandle,
    events: Receiver<NetEvent>,
    cap: Option<u32>,
    active: Arc<AtomicBool>,
    video: CandidateVideo,
}

impl Candidate {
    fn start(route: Dial, token: String, frame_wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, events) = std::sync::mpsc::channel();
        let relay_node = match &route.path {
            Path::Relay { relay, .. } => Some(relay.clone()),
            Path::Direct { .. } => None,
        };
        let active = Arc::new(AtomicBool::new(false));
        let promoted = active.clone();
        let wake = Arc::new(move || {
            if promoted.load(Ordering::Acquire) {
                frame_wake();
            } else {
                super::wake();
            }
        });
        Self {
            id: route.id.clone(),
            cap: relay_node.as_ref().map(|_| route.bitrate_kbps),
            relay_node,
            events,
            handle: crate::client::start_organization_with_frame_wake(route, token, tx, wake),
            active,
            video: CandidateVideo::default(),
        }
    }

    fn poll_video(
        &mut self,
        progress: &mut String,
        repaint: &mut bool,
        monitor: u8,
    ) -> Result<Option<(ScreenInfo, Arc<FrameInfo>)>, String> {
        let video = &mut self.video;
        if video.peer.is_some() && video.desired_monitor != monitor {
            video.desired_monitor = monitor;
            self.handle.select_monitor(monitor);
        }
        let mut ready = None;
        for _ in 0..CANDIDATE_EVENT_BUDGET {
            let event = match self.events.try_recv() {
                Ok(event) => event,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(tr!("候选连接已关闭", "Candidate connection closed").into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if ready.is_some() {
                        return Ok(ready);
                    }
                    if let Some(frame) = video.ready() {
                        // The mailbox can change while the ordered control events
                        // arrive. Recheck them after taking our frame reference.
                        ready = Some(frame);
                        continue;
                    }
                    if video.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Err(tr!("候选线路未及时收到可用画面", "Candidate route did not deliver a usable picture in time").into());
                    }
                    return Ok(None);
                }
            };
            ready = None;
            match event {
                NetEvent::Connecting(message) => {
                    *repaint |= *progress != message;
                    *progress = message;
                }
                NetEvent::ConnectionFailed(message) | NetEvent::Disconnected(message) => return Err(message),
                NetEvent::DeviceIdentified(device) => video.device = Some(device),
                NetEvent::Connected(route, peer) => {
                    video.peer = Some((route, peer));
                    video.deadline = Some(Instant::now() + HANDOVER_FRAME_TIMEOUT);
                    if video.desired_monitor != monitor {
                        video.desired_monitor = monitor;
                        self.handle.select_monitor(monitor);
                    }
                    *progress = tr!("正在等待候选线路画面", "Waiting for a picture on the candidate route…").into();
                    *repaint = true;
                }
                NetEvent::ScreenInfo { w, h, monitor, monitors } => {
                    video.screen = Some(ScreenInfo { size: [w, h], monitor, monitors });
                    video.modes = None;
                    video.latest = None;
                }
                NetEvent::DisplayModes(modes) => video.modes = Some(modes),
                NetEvent::WindowModeAvailable => video.window_mode_available = true,
                NetEvent::WindowWorkspaceAvailable(available) => video.workspace_available = available,
                NetEvent::HardwareVideoAvailable => video.hardware_video_available = true,
                NetEvent::Stat { rtt, .. } => video.observe_rtt(Instant::now(), rtt),
                NetEvent::DesktopAvailable(available) => {
                    video.paused = !available;
                    if video.paused {
                        video.latest = None;
                        video.rtt_samples = [None; 2];
                    }
                }
                NetEvent::Frame(latest) => video.latest = Some(latest),
                _ => {}
            }
        }
        // Let the UI run before draining another batch. Promotion still waits
        // for an empty queue so an ordered pause or disconnect wins over video.
        super::wake();
        Ok(None)
    }
}

#[derive(Clone, Copy)]
struct ScreenInfo {
    size: [u32; 2],
    monitor: u8,
    monitors: usize,
}

impl ScreenInfo {
    fn matches(self, frame: &FrameInfo) -> bool {
        self.size == [frame.width, frame.height]
            && self.monitor == frame.monitor
            && has_complete_picture(frame)
    }

    fn has_monitor(self, monitor: u8) -> bool {
        if monitor == rcremote::proto::ALL_MONITORS {
            self.monitors > 1
        } else {
            usize::from(monitor) < self.monitors
        }
    }
}

fn has_complete_picture(frame: &FrameInfo) -> bool {
    if frame.width == 0 || frame.height == 0 { return false; }
    #[cfg(windows)]
    if frame.gpu_texture.is_some() { return true; }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(surface) = &frame.gpu_surface {
        return surface.size() == [frame.width, frame.height];
    }
    has_complete_pixels(frame)
}

fn has_complete_pixels(frame: &FrameInfo) -> bool {
    frame.width != 0
        && frame.height != 0
        && (frame.width as usize).checked_mul(4).is_some_and(|row| row <= frame.stride)
        && frame.stride.checked_mul(frame.height as usize).is_some_and(|bytes| bytes <= frame.data.len())
}

#[derive(Default)]
struct CandidateVideo {
    peer: Option<(TransportKind, PeerInfo)>,
    device: Option<DeviceId>,
    deadline: Option<Instant>,
    desired_monitor: u8,
    screen: Option<ScreenInfo>,
    modes: Option<DisplayModes>,
    hardware_video_available: bool,
    window_mode_available: bool,
    workspace_available: bool,
    paused: bool,
    rtt_samples: [Option<(Instant, u32)>; 2],
    latest: Option<LatestFrame>,
}

impl CandidateVideo {
    fn observe_rtt(&mut self, now: Instant, rtt: Option<u32>) {
        let Some(rtt) = rtt.filter(|_| self.peer.is_some() && !self.paused) else {
            self.rtt_samples = [None; 2];
            return;
        };
        let latest = self.rtt_samples[1];
        if latest.is_none_or(|(at, _)| now.saturating_duration_since(at) >= Duration::from_secs(1)) {
            self.rtt_samples[0] = latest;
        }
        // A queued burst stays in one window and its latest value still wins.
        self.rtt_samples[1] = Some((now, rtt));
    }

    fn ready(&self) -> Option<(ScreenInfo, Arc<FrameInfo>)> {
        self.peer.as_ref()?;
        let screen = self.screen.filter(|screen| {
            !self.paused && (screen.monitor == self.desired_monitor || !screen.has_monitor(self.desired_monitor))
        })?;
        let mut latest = self.latest.as_ref()?.lock().unwrap();
        if !screen.matches(latest.as_ref()?) {
            latest.take();
            return None;
        }
        Some((screen, latest.as_ref()?.clone()))
    }
}

struct Handover {
    switch: Switch,
    started: Instant,
    dial_started: Option<Instant>,
    rtt_deadline: Option<Instant>,
    choice: RouteChoice,
    bitrate: u32,
    refresh_reservation: bool,
    automatic: Option<auto_relay::CandidateRoute>,
    pending_dial: Option<(Dial, String)>,
    progress: String,
    dial_error: Option<String>,
    candidate: Option<Candidate>,
}

impl Drop for Handover {
    fn drop(&mut self) {
        if let Some(candidate) = &self.candidate {
            candidate.handle.cancel_connection();
        }
    }
}

pub struct Session {
    choice: RouteChoice,
    switch_unavailable: Option<&'static str>,
    reservation_refresh: ReservationRefresh,
    handover: Option<Handover>,
    auto_relay: auto_relay::Selection,
    rtt_observed: Option<Instant>,
    route_started: Option<Instant>,
    route_stat_at: Option<Instant>,
    direct_degraded_since: Option<Instant>,
    switch_requested: Option<RouteChoice>,
    cancel_requested: bool,
    switch_result: String,
    id: ViewportId,
    title: String,
    remembered: Option<remember::Remembered>,
    pending_device: Option<DeviceId>,
    authenticated_device: Option<DeviceId>,
    opened: bool,
    focus_requested: bool,
    native_viewport: Arc<AtomicBool>,
    repaint: bool,
    appearance: Option<(theme::ThemeStyle, u32, crate::locale::Language)>,
    closed: bool,
    viewport_lifecycle: Option<Lifecycle>,
    pick_files_requested: Option<u64>,
    handle: Option<ClientHandle>,
    events: Option<Receiver<NetEvent>>,
    pending_frame: Option<LatestFrame>,
    handover_frame: Option<Arc<FrameInfo>>,
    desktop_available: bool,
    desktop_wait: Option<desktop_wait::Wait>,
    uac_pause_hint: bool,
    /// Host-reported Winlogon desktop label: 1 UAC consent, 2 lock / sign-in,
    /// 3 other. `None` while an ordinary desktop is on screen.
    secure_desktop: Option<u8>,
    system_prompt: window_view::SystemPrompt,
    code_destination: Option<(String, String)>,
    code_retry_until: Option<Instant>,
    code_retry_at: Option<Instant>,
    code_retry_device: Option<DeviceId>,
    code_retry_eligible: bool,
    route: Option<TransportKind>,
    route_id: Option<String>,
    current_relay: Option<RelayNode>,
    relay_presets: Option<Arc<RelayPresets>>,
    relay_nodes: Option<Arc<[RelayStatus]>>,
    device_region: String,
    can_retry: bool,
    peer: Option<PeerInfo>,
    status: String,
    transition: transition::Transition,
    texture: VideoTexture,
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    gpu_video: gpu_video::GpuVideo,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    gpu_source: Option<FrameInfo>,
    presentation: PresentationStats,
    input: RemoteInput,
    size: [u32; 2],
    screen_size: [u32; 2],
    monitor: u8,
    monitors: usize,
    modes: Option<DisplayModes>,
    files: Option<Vec<(String, u64)>>,
    control_notice: Option<(Instant, String)>,
    file_notice: Option<(Instant, String)>,
    fps: u32,
    kbps: u32,
    rtt: Option<u32>,
    host_timings: HostTimings,
    quic_read_us: Option<u64>,
    decode_us: Option<u64>,
    limited: bool,
    goal: u32,
    bitrate: u32,
    bitrate_edit: Option<(u32, Instant)>,
    allocated_cap: Option<u32>,
    allocated_request: Option<u32>,
    effective_cap: Option<u32>,
    reallocate: bool,
    profile: Profile,
    true_color: bool,
    actual_true_color: bool,
    preferred_video_mode: VideoMode,
    actual_codec: &'static str,
    clipboard: bool,
    view_only: bool,
    #[cfg(windows)]
    synchronized_video: bool,
    #[cfg(windows)]
    interpolate_video: bool,
    #[cfg(windows)]
    upscale_video: bool,
    #[cfg(windows)]
    automatic_video: automatic_video::AutomaticVideo,
    lock_after_disconnect: bool,
    #[cfg(windows)]
    audio: bool,
    menu: Option<Section>,
    window_view: window_view::WindowView,
    workspace: workspace::Workspace,
    dock_position: Option<egui::Pos2>,
    relay_menu_open: bool,
    delta_menu_open: bool,
    overlay: bool,
}

pub(super) struct SessionWindow {
    state: Arc<Mutex<Session>>,
    builder: egui::ViewportBuilder,
    title: String,
}

impl SessionWindow {
    pub(super) fn new(index: u64, title: String) -> Self {
        Self::from_state(Session::new(index, title))
    }

    pub(super) fn from_state(session: Session) -> Self {
        let title = session.title().to_owned();
        let builder = egui::ViewportBuilder::default()
            .with_title(format!("{title}  RCRemote"))
            .with_icon(super::window_icon())
            .with_drag_and_drop(true)
            .with_inner_size([1080.0, 680.0])
            .with_min_inner_size([450.0, 320.0]);
        Self { state: Arc::new(Mutex::new(session)), builder, title }
    }

    pub(super) fn title(&self) -> &str {
        &self.title
    }

    pub(super) fn opened(&self) -> bool {
        self.lock().opened()
    }

    pub(super) fn connected(&self) -> bool {
        self.lock().connected()
    }

    #[cfg(test)]
    pub(super) fn retry(&mut self) -> bool {
        self.lock().retry()
    }

    #[cfg(test)]
    pub(super) fn poll(&mut self) -> Option<Lifecycle> {
        self.lock().poll()
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Session> {
        self.state.lock().unwrap()
    }

    pub(super) fn show(&self, ctx: &Context, managed: bool) {
        let (id, repaint, prompt) = {
            let mut session = self.lock();
            let appearance = (theme::theme_style(), theme::palette().bar, crate::locale::language());
            let appearance_changed = session.appearance.replace(appearance) != Some(appearance);
            (session.id, std::mem::take(&mut session.repaint) || appearance_changed, session.system_prompt_viewport())
        };
        // Egui retains this callback until it processes the removed viewport.
        // The controller still owns the connection and drops it on removal.
        let state = Arc::downgrade(&self.state);
        ctx.show_viewport_deferred(id, self.builder.clone(), move |ctx, class| {
            if let Some(state) = state.upgrade() {
                let children = {
                    let mut session = state.lock().unwrap();
                    session.draw_viewport(ctx, class, managed);
                    session.workspace.viewports(ctx)
                };
                for (request, child, builder) in children {
                    let state = Arc::downgrade(&state);
                    ctx.show_viewport_deferred(child, builder, move |ctx, class| {
                        if let Some(state) = state.upgrade().filter(|_| class != egui::ViewportClass::Embedded) {
                            state.lock().unwrap().draw_app_window(ctx, request);
                            super::toast::draw_notices(ctx);
                        }
                    });
                }
            }
        });
        if let Some((prompt_id, builder)) = prompt {
            let state = Arc::downgrade(&self.state);
            ctx.show_viewport_deferred(prompt_id, builder, move |ctx, class| {
                if let Some(state) = state.upgrade() {
                    state.lock().unwrap().draw_system_prompt(ctx);
                    if class != egui::ViewportClass::Embedded {
                        super::toast::draw_notices(ctx);
                    }
                }
            });
        }
        if repaint && !ctx.embed_viewports() {
            ctx.request_repaint_of(id);
        }
    }
}

impl Session {
    pub fn new(index: u64, title: String) -> Self {
        Self {
            choice: RouteChoice::default(),
            switch_unavailable: Some(tr!("连接码会话使用自动选路，无法手动切换。", "Connection-code sessions use automatic routing.")),
            reservation_refresh: ReservationRefresh::Unavailable,
            handover: None,
            auto_relay: auto_relay::Selection::default(),
            rtt_observed: None,
            route_started: None,
            route_stat_at: None,
            direct_degraded_since: None,
            switch_requested: None,
            cancel_requested: false,
            switch_result: String::new(),
            id: ViewportId::from_hash_of(("remote-session", index)),
            title,
            remembered: None,
            pending_device: None,
            authenticated_device: None,
            opened: false,
            focus_requested: false,
            native_viewport: Arc::default(),
            repaint: false,
            appearance: None,
            closed: false,
            viewport_lifecycle: None,
            pick_files_requested: None,
            handle: None,
            events: None,
            pending_frame: None,
            handover_frame: None,
            desktop_available: true,
            desktop_wait: None,
            uac_pause_hint: false,
            secure_desktop: None,
            system_prompt: window_view::SystemPrompt::default(),
            code_destination: None,
            code_retry_until: None,
            code_retry_at: None,
            code_retry_device: None,
            code_retry_eligible: false,
            route: None,
            route_id: None,
            current_relay: None,
            relay_presets: None,
            relay_nodes: None,
            device_region: String::new(),
            can_retry: true,
            peer: None,
            status: String::new(),
            transition: Default::default(),
            texture: VideoTexture::default(),
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            gpu_video: gpu_video::GpuVideo::default(),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            gpu_source: None,
            presentation: PresentationStats::default(),
            input: RemoteInput::default(),
            size: [0, 0],
            screen_size: [0, 0],
            monitor: 0,
            monitors: 0,
            modes: None,
            files: None,
            control_notice: None,
            file_notice: None,
            fps: 0,
            kbps: 0,
            rtt: None,
            host_timings: HostTimings::default(),
            quic_read_us: None,
            decode_us: None,
            limited: false,
            goal: 30,
            bitrate: 20_000,
            bitrate_edit: None,
            allocated_cap: None,
            allocated_request: None,
            effective_cap: None,
            reallocate: false,
            profile: Profile::Balanced,
            true_color: false,
            actual_true_color: false,
            preferred_video_mode: VideoMode::default(),
            actual_codec: "desktop",
            clipboard: true,
            view_only: false,
            #[cfg(windows)]
            synchronized_video: false,
            #[cfg(windows)]
            interpolate_video: true,
            #[cfg(windows)]
            upscale_video: true,
            #[cfg(windows)]
            automatic_video: Default::default(),
            lock_after_disconnect: false,
            #[cfg(windows)]
            audio: false,
            menu: None,
            window_view: window_view::WindowView::default(),
            workspace: workspace::Workspace::default(),
            dock_position: None,
            relay_menu_open: false,
            delta_menu_open: false,
            overlay: false,
        }
    }

    pub fn attach(&mut self, handle: ClientHandle, events: Receiver<NetEvent>, cap: Option<u32>) {
        self.detach();
        self.route_id = None;
        self.handle = Some(handle);
        if self.window_view.pending() {
            self.block_window_input();
        }
        self.events = Some(events);
        self.allocated_cap = cap;
        self.allocated_request = None;
        self.effective_cap = None;
    }

    pub(super) fn remember_code_destination(&mut self, address: String, token: String) {
        self.code_destination = Some((address, token));
    }

    /// Only a sign-in handover or an announced installation can retry a verified code connection.
    pub(super) fn schedule_code_retry(&mut self) -> bool {
        let now = Instant::now();
        if self.code_retry_until.is_none() && self.code_retry_eligible {
            self.code_retry_until = Some(self.transition.deadline.unwrap_or(now + Duration::from_secs(45)));
        }
        if !self.code_retry_until.is_some_and(|until| now < until) {
            return false;
        }
        self.code_retry_at = Some(now + Duration::from_secs(1));
        if !self.updating() {
            self.status = tr!("正在等待登录后的桌面", "Waiting for the signed-in desktop…").into();
        }
        true
    }

    pub(super) fn drive_code_retry(&mut self) -> bool {
        let Some(at) = self.code_retry_at else { return false };
        if Instant::now() < at { return true; }
        self.code_retry_at = None;
        let Some((address, token)) = self.code_destination.clone() else { return false };
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = self.frame_wake();
        self.attach(crate::client::start_with_frame_wake(address, token, true, tx, wake), rx, None);
        true
    }

    pub fn dial(&mut self, route: Dial, token: String) {
        self.attach_dial(Candidate::start(route, token, self.frame_wake()), self.bitrate);
    }

    pub(super) fn frame_wake(&self) -> Arc<dyn Fn() + Send + Sync> {
        self.frame_wake_with(super::wake_viewport)
    }

    fn frame_wake_with(&self, wake: impl Fn(ViewportId) + Send + Sync + 'static) -> Arc<dyn Fn() + Send + Sync> {
        let (id, native) = (self.id, self.native_viewport.clone());
        Arc::new(move || {
            wake(if native.load(Ordering::Acquire) { id } else { ViewportId::ROOT });
        })
    }

    fn attach_dial(&mut self, candidate: Candidate, bitrate: u32) {
        candidate.active.store(true, Ordering::Release);
        self.attach(candidate.handle, candidate.events, candidate.cap);
        self.route_id = Some(candidate.id);
        self.current_relay = candidate.relay_node;
        self.allocated_request = candidate.cap.map(|_| bitrate);
    }

    pub fn opened(&self) -> bool {
        self.opened
    }

    pub(super) fn close_requested(&self, ctx: &Context) -> bool {
        self.closed || ctx.input(|input| {
            input.raw.viewports.get(&self.id).is_some_and(egui::ViewportInfo::close_requested)
        })
    }

    pub(super) fn take_viewport_lifecycle(&mut self) -> Option<Lifecycle> {
        self.viewport_lifecycle.take()
    }

    pub(super) fn take_file_picker(&mut self) -> Option<u64> {
        self.pick_files_requested.take()
    }

    pub(super) fn send_picked_files(&mut self, connection: u64, paths: Vec<PathBuf>) {
        if !paths.is_empty() && self.handle.as_ref().is_some_and(|handle| handle.session == connection) {
            self.send_local_files(paths);
        }
    }

    fn send_local_files(&mut self, paths: Vec<PathBuf>) {
        self.status = if paths.is_empty() {
            tr!("请拖入文件管理器中的本地文件。", "Drop local files from your file manager.")
        } else if self.view_only {
            tr!("退出「仅观看」后可以传输文件。", "Turn off view only to transfer files.")
        } else if self.handover.is_some() {
            tr!("线路切换完成后可以发送文件。", "Wait for the route change to finish.")
        } else if !self.desktop_available {
            tr!("被控设备恢复桌面后可以发送文件。", "File transfer is available after the remote desktop resumes.")
        } else if let Some(handle) = self.handle.as_ref() {
            if handle.send_files(paths) {
                tr!("正在准备发送文件…", "Preparing files to send…")
            } else {
                tr!("请等待当前文件传输完成。", "Wait for the current file transfer to finish.")
            }
        } else {
            tr!("连接建立后可以发送文件。", "Connect to the remote device to send files.")
        }.into();
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn report(&self, agent: &Agent, target: &str, phase: rcremote::hub::Phase) {
        if let Some(id) = &self.route_id {
            agent.report_route(target, id, phase);
        } else {
            agent.report(target, phase);
        }
    }

    pub fn retry(&mut self) -> bool {
        if std::mem::take(&mut self.can_retry) {
            self.status = tr!("连接中断，正在恢复", "Connection lost. Reconnecting…").into();
            return true;
        }
        false
    }

    pub fn method(&self) -> ConnectionMethod {
        self.choice.method
    }

    pub fn connected(&self) -> bool {
        self.route.is_some()
    }

    pub fn update_switch_availability(&mut self, agent: &Agent) {
        let presets = agent.state.relay_presets.as_ref();
        self.update_preference_limits(presets);
        if self.relay_presets.as_deref() != presets {
            self.relay_presets = presets.cloned().map(Arc::new);
            self.repaint = true;
        }
        let same_nodes = match (&self.relay_nodes, &agent.relay_nodes) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        if !same_nodes || self.device_region != agent.relay_region() {
            self.relay_nodes.clone_from(&agent.relay_nodes);
            agent.relay_region().clone_into(&mut self.device_region);
            self.repaint = true;
        }
        let blocked = if !agent.state.online {
            Some(tr!("等待组织服务恢复连接后可切换。", "Routing can change when the organization service reconnects."))
        } else if !self.connected() {
            Some(tr!("等待远程连接建立后可切换。", "Wait for the remote connection to open."))
        } else if self.handle.as_ref().is_some_and(|h| h.transferring()) {
            Some(tr!("文件传输结束后可切换。", "Wait for file transfers to finish."))
        } else {
            None
        };
        let switch_unavailable = blocked.or_else(|| {
            (!agent.supports_route_switch)
                .then_some(tr!("当前组织服务仅支持自动选路，升级组织服务后可切换。", "Upgrade the organization service to change routes."))
        });
        let reservation_refresh = match (blocked, agent.supports_route_switch) {
            (Some(_), _) => ReservationRefresh::Unavailable,
            (None, false) => ReservationRefresh::Reconnect,
            (None, true) => ReservationRefresh::Handover { can_reduce: agent.relay_nodes.is_some() },
        };
        self.repaint |= self.switch_unavailable != switch_unavailable
            || self.reservation_refresh != reservation_refresh;
        self.switch_unavailable = switch_unavailable;
        self.reservation_refresh = reservation_refresh;
    }

    fn relay_name(&self, id: &str) -> Option<String> {
        let chinese = tr!(true, false);
        self.relay_nodes.as_deref()
            .and_then(|nodes| relay_catalog::name_for_id(nodes, id, chinese))
            .or_else(|| self.current_relay.as_ref().filter(|relay| relay.id == id)
                .map(|relay| relay_catalog::public_name(relay, chinese)))
    }

    fn connection_label(&self, choice: &RouteChoice) -> String {
        let method = method_label(choice.method);
        choice.relay_node.as_deref()
            .and_then(|id| self.relay_name(id))
            .map_or_else(|| method.into(), |name| format!("{method}  {name}"))
    }

    fn automatic_route_allowed(&self, agent: &Agent) -> bool {
        !self.closed && self.method() == ConnectionMethod::Auto && self.route_id.is_some()
            && self.desktop_available && (self.texture.handle.is_some() || self.has_gpu_picture())
            && (self.view_only || !self.input.awaiting_rearm())
            && self.bitrate_edit.is_none() && !self.reallocate && self.switch_requested.is_none()
            && self.pick_files_requested.is_none() && agent.state.online && agent.supports_route_switch
            && self.handle.as_ref().is_some_and(|handle| !handle.transferring())
    }

    fn direct_is_degraded(&self, now: Instant) -> bool {
        matches!(self.route, Some(TransportKind::Direct | TransportKind::UdpPunch))
            && self.route_stat_at.is_some_and(|at| now.saturating_duration_since(at) <= auto_relay::LIVE_SAMPLE_MAX_AGE)
            && self.direct_degraded_since.is_some_and(|at| now.saturating_duration_since(at) >= auto_relay::DIRECT_DEGRADED_FOR)
    }

    fn fresh_route_rtt(&self, now: Instant) -> Option<u32> {
        self.rtt_observed.filter(|at| now.saturating_duration_since(*at) <= auto_relay::LIVE_SAMPLE_MAX_AGE)?;
        self.rtt
    }

    fn automatic_relay_evidence<'a, 'b>(&'a self, agent: &'b Agent, now: Instant)
        -> Option<(&'b [RelayStatus], &'a RelayNode, u32)>
    {
        if !self.automatic_route_allowed(agent)
            || self.route != Some(TransportKind::Relay) || self.allocated_cap.is_none()
        {
            return None;
        }
        Some((agent.relay_nodes.as_deref()?, self.current_relay.as_ref()?, self.fresh_route_rtt(now)?))
    }

    pub(super) fn automatic_switch_pending(&self) -> bool {
        self.handover.as_ref().is_some_and(|h| h.automatic.is_some())
    }

    pub(super) fn update_automatic_relay(&mut self, agent: &Agent, target: &str) {
        let now = Instant::now();
        if self.handover.is_some() || self.cancel_requested || !self.automatic_route_allowed(agent) {
            self.auto_relay.reset();
            return;
        }
        if !self.auto_relay.can_attempt(now) {
            return;
        }

        use auto_relay::CandidateRoute;
        let preferred = if self.route == Some(TransportKind::Relay) {
            let better_relay = if let Some((nodes, current, rtt)) = self.automatic_relay_evidence(agent, now) {
                let current = current.clone();
                self.auto_relay.observe(now, nodes, &current, rtt)
            } else {
                self.auto_relay.reset();
                None
            };
            if let Some(relay) = better_relay {
                CandidateRoute::BetterRelay(relay)
            } else if self.fresh_route_rtt(now).is_some()
                && self.route_started.is_some_and(|at| self.auto_relay.should_check_direct(now.saturating_duration_since(at)))
            {
                // The Hub authorizes and checks direct candidates for this active offer.
                CandidateRoute::ReturnDirect
            } else {
                return;
            }
        } else if self.direct_is_degraded(now) {
            let Some(relay) = agent.relay_nodes.as_deref().and_then(|nodes| {
                auto_relay::Selection::fallback(now, nodes, self.fresh_route_rtt(now))
            }) else { return };
            CandidateRoute::DirectFallback(relay)
        } else {
            return;
        };

        let choice = match &preferred {
            CandidateRoute::BetterRelay(relay) | CandidateRoute::DirectFallback(relay) => {
                RouteChoice { method: ConnectionMethod::Relay, relay_node: Some(relay.id.clone()) }
            }
            CandidateRoute::ReturnDirect => ConnectionMethod::Direct.into(),
        };
        if let Some(switch) = self.start_handover(choice.clone(), false) {
            self.auto_relay.record_attempt(now);
            self.handover.as_mut().unwrap().automatic = Some(preferred);
            agent.switch_route_via(switch, target, self.bitrate, choice.method, choice.relay_node);
        }
    }

    fn begin_switch(&mut self, choice: RouteChoice) -> Option<Switch> {
        if self.handover.is_some() || self.switch_unavailable.is_some() || self.choice == choice {
            return None;
        }
        let route = self.route?;
        let use_current = match choice.method {
            ConnectionMethod::Auto => true,
            ConnectionMethod::Direct => matches!(route, TransportKind::Direct | TransportKind::UdpPunch),
            ConnectionMethod::Relay => {
                route == TransportKind::Relay
                    && match &choice.relay_node {
                        Some(node) => self.current_relay.as_ref().is_some_and(|relay| relay.id == *node),
                        None => self.choice.relay_node.is_none(),
                    }
            }
        };
        if use_current {
            self.choice = choice;
            if self.status == self.switch_result {
                self.status.clear();
            }
            let route = route_label(route);
            let method = self.connection_label(&self.choice);
            self.switch_result = tr!(
                format!("已使用{route}线路，重连方式已设为{method}"),
                format!("Using {route}  Reconnect via {method}"),
            );
            return None;
        }
        self.start_handover(choice, false)
    }

    fn start_handover(&mut self, choice: RouteChoice, refresh_reservation: bool) -> Option<Switch> {
        static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let switch = Switch {
            current_id: self.route_id.clone()?,
            generation: GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        };
        let progress = if refresh_reservation {
            tr!("正在重新申请中继额度", "Requesting relay bandwidth…").into()
        } else if let Some(name) = choice.relay_node.as_deref().and_then(|id| self.relay_name(id)) {
            tr!(format!("正在申请中继节点 {name}"), format!("Requesting relay {name}…"))
        } else {
            match choice.method {
                ConnectionMethod::Direct => tr!("正在检查主控端可达的直连地址", "Checking reachable direct addresses…"),
                ConnectionMethod::Relay => tr!("正在由组织服务选择中继节点", "Selecting a relay…"),
                ConnectionMethod::Auto => tr!("正在自动选择线路", "Selecting a route…"),
            }
            .into()
        };
        self.switch_result.clear();
        self.status.clear();
        self.repaint = true;
        self.handover = Some(Handover {
            switch: switch.clone(),
            started: Instant::now(),
            dial_started: None,
            rtt_deadline: None,
            choice,
            bitrate: self.bitrate,
            refresh_reservation,
            automatic: None,
            pending_dial: None,
            progress,
            dial_error: None,
            candidate: None,
        });
        Some(switch)
    }

    fn end_switch(&mut self, switch: &Switch, reason: Option<String>) {
        if !self.handover.as_ref().is_some_and(|h| &h.switch == switch) {
            return;
        }
        let handover = self.handover.take().unwrap();
        self.switch_result = if let Some(mut message) = reason {
            if let Some(detail) = &handover.dial_error {
                message.push_str(&format!("  {detail}"));
            }
            if handover.refresh_reservation {
                tr!(format!("中继额度申请失败  {message}"), format!("Relay bandwidth request failed  {message}"))
            } else {
                let method = self.connection_label(&handover.choice);
                tr!(format!("切换到{method}失败  {message}"), format!("Could not switch to {method}  {message}"))
            }
        } else {
            tr!("已取消切换", "Route change cancelled").into()
        };
        self.status = self.switch_result.clone();
        self.repaint = true;
    }

    pub fn switch_failed(&mut self, switch: &Switch, reason: String) {
        self.end_switch(switch, Some(reason));
    }

    pub fn dial_switch(&mut self, switch: &Switch, route: Dial, token: String) {
        if let Some(h) = self.handover.as_mut().filter(|h| &h.switch == switch && h.automatic.is_some()) {
            h.pending_dial = Some((route, token));
            return;
        }
        self.start_switch_candidate(switch, route, token);
    }

    fn start_switch_candidate(&mut self, switch: &Switch, route: Dial, token: String) {
        let frame_wake = self.frame_wake();
        let Some(h) = self.handover.as_mut().filter(|h| &h.switch == switch) else {
            return;
        };
        if let Some(prev) = h.candidate.take() {
            prev.handle.cancel_connection();
        }
        let mut candidate = Candidate::start(route, token, frame_wake);
        let bitrate = if candidate.cap.is_some() { h.bitrate } else { 0 };
        // Queue the stream preferences before authentication completes so the
        // candidate can produce its first frame using the selected settings.
        // Lock-on-disconnect applies only once this route actually takes over.
        candidate.handle.set_quality(78, self.goal, bitrate, self.true_color, false, self.profile);
        if self.monitor != 0 {
            candidate.handle.select_monitor(self.monitor);
            candidate.video.desired_monitor = self.monitor;
        }
        let now = Instant::now();
        h.dial_started = Some(now);
        h.rtt_deadline = None;
        candidate.video.deadline = Some(now + HANDOVER_CONNECT_TIMEOUT);
        rcremote::info!(
            "[handover] offer_ms={} relay={} target_fps={}",
            now.saturating_duration_since(h.started).as_millis(), candidate.cap.is_some(), self.goal,
        );
        h.progress = if candidate.cap.is_some() {
            tr!("正在建立中继连接", "Connecting to relay…")
        } else {
            tr!("正在验证直连连接", "Verifying direct connection…")
        }
        .into();
        h.candidate = Some(candidate);
        self.repaint = true;
    }

    pub fn cancel_switch(&mut self, agent: &Agent) {
        if let Some(switch) = self.handover.as_ref().map(|h| h.switch.clone()) {
            self.end_switch(&switch, None);
            agent.cancel_switch(switch);
        }
    }

    fn expire_handover(&mut self, agent: &Agent, now: Instant) {
        let Some(h) = &self.handover else { return };
        let timeout = h.automatic.as_ref().map_or(MANUAL_HANDOVER_TIMEOUT, |route| route.timeout());
        if now.saturating_duration_since(h.started) >= timeout {
            let switch = h.switch.clone();
            self.switch_failed(&switch, tr!("切换线路等待超时", "Route change timed out").into());
            agent.cancel_switch(switch);
        }
    }

    fn prepare_automatic_handover(&mut self, agent: &Agent) {
        let Some(h) = self.handover.as_ref() else { return };
        let Some(preferred) = &h.automatic else { return };
        let now = Instant::now();
        use auto_relay::CandidateRoute;
        let valid = self.automatic_route_allowed(agent) && match preferred {
            CandidateRoute::BetterRelay(relay) => self.automatic_relay_evidence(agent, now)
                .is_some_and(|(nodes, current, rtt)| nodes.iter().any(|node| {
                    relay.matches(&node.node) && auto_relay::eligible(now, nodes, current, rtt, node).is_some()
                })),
            CandidateRoute::DirectFallback(relay) => self.direct_is_degraded(now)
                && agent.relay_nodes.as_deref().is_some_and(|nodes| nodes.iter().any(|node| {
                    relay.matches(&node.node) && auto_relay::fallback_rtt(now, self.fresh_route_rtt(now), node).is_some()
                })),
            CandidateRoute::ReturnDirect => self.route == Some(TransportKind::Relay),
        };
        if !valid {
            self.cancel_switch(agent);
            return;
        }

        let switch = h.switch.clone();

        let Some((route, _)) = &h.pending_dial else { return };
        let preserves_cap = !matches!(preferred, CandidateRoute::BetterRelay(_))
            || self.allocated_cap.is_some_and(|cap| {
                route.bitrate_kbps == 0 || (cap != 0 && route.bitrate_kbps >= cap)
            });
        if !preferred.matches_offer(&route.path) || !preserves_cap {
            self.switch_failed(&switch, tr!("候选线路未满足自动切换条件", "The proposed route did not meet the automatic switch requirements").into());
            agent.cancel_switch(switch);
            return;
        }
        if let Some((route, token)) = self.handover.as_mut().and_then(|h| h.pending_dial.take()) {
            self.start_switch_candidate(&switch, route, token);
        }
    }

    pub fn update_handover(&mut self, agent: &Agent, target: &str) -> bool {
        if std::mem::take(&mut self.cancel_requested) {
            self.cancel_switch(agent);
        }
        self.expire_handover(agent, Instant::now());
        if self.window_view.scoped() {
            return false;
        }
        self.prepare_automatic_handover(agent);
        if let Some(choice) = self.switch_requested.take() {
            self.repaint = true;
            let previous = self.choice.clone();
            if let Some(switch) = self.begin_switch(choice.clone()) {
                agent.switch_route_via(switch, target, self.bitrate, choice.method, choice.relay_node);
            } else if self.choice != previous {
                if let Some(id) = &self.route_id {
                    agent.set_route_method(target, id, self.method(), self.choice.relay_node.clone());
                }
            }
        }
        let now = Instant::now();
        let current_rtt = self.fresh_route_rtt(now);
        let Some(h) = &mut self.handover else { return false };
        let Some(candidate) = &mut h.candidate else { return false };
        let ready = candidate.poll_video(&mut h.progress, &mut self.repaint, self.monitor);
        let (screen, frame) = match ready {
            Ok(Some(ready)) => ready,
            Ok(None) => return false,
            Err(message) => {
                if h.automatic.is_some() {
                    let switch = h.switch.clone();
                    self.switch_failed(&switch, message);
                    agent.cancel_switch(switch);
                    return false;
                }
                self.repaint = true;
                h.progress = tr!("正在等待组织服务确认可用线路", "Waiting for the organization service to confirm the route…").into();
                h.dial_error = Some(message);
                candidate.handle.cancel_connection();
                agent.report_route(
                    &rcremote::hub::switch_slot(&h.switch.current_id),
                    &candidate.id,
                    rcremote::hub::Phase::Failed,
                );
                h.candidate = None;
                return false;
            }
        };
        if let Some(preferred) = &h.automatic {
            let transport_matches = candidate.video.peer.as_ref()
                .is_some_and(|(route, _)| preferred.matches_transport(*route));
            let rtt_confirmed = matches!(preferred, auto_relay::CandidateRoute::BetterRelay(_))
                || candidate.video.rtt_samples.iter().all(|sample| sample.is_some_and(|(at, rtt)| {
                    now.saturating_duration_since(at) <= auto_relay::LIVE_SAMPLE_MAX_AGE
                        && preferred.accepts_live_rtt(rtt, current_rtt)
                }));
            if transport_matches && !rtt_confirmed {
                let progress = tr!("正在验证候选线路延迟", "Checking candidate route latency…");
                self.repaint |= h.progress != progress;
                h.progress = progress.into();
                let deadline = *h.rtt_deadline.get_or_insert_with(|| now + HANDOVER_RTT_TIMEOUT);
                if now < deadline {
                    return false;
                }
            }
            if !transport_matches || !rtt_confirmed {
                let switch = h.switch.clone();
                self.switch_failed(&switch, tr!("候选线路未通过线路类型或延迟验证", "The candidate did not pass route or latency validation").into());
                agent.cancel_switch(switch);
                return false;
            }
        }
        if matches!((self.authenticated_device, candidate.video.device),
            (Some(active), Some(next)) if active != next)
        {
            let switch = h.switch.clone();
            self.switch_failed(&switch, tr!("候选连接的设备身份已变更", "The candidate reported a different device identity").into());
            agent.cancel_switch(switch);
            return false;
        }
        let mut next = h.candidate.take().unwrap();
        let video = std::mem::take(&mut next.video);
        let (route, peer) = video.peer.unwrap();
        let handover = self.handover.take().unwrap();
        rcremote::info!(
            "[handover] completed_ms={} dial_to_frame_ms={} relay={}",
            handover.started.elapsed().as_millis(),
            handover.dial_started.unwrap_or(handover.started).elapsed().as_millis(),
            next.cap.is_some(),
        );
        if self.lock_after_disconnect {
            self.tune_lock(false);
        }
        // Carry the image across the handover. The attachment resets its baseline.
        let last_frame = self.texture.handle.take();
        let id = next.id.clone();
        let device = video.device.or(self.authenticated_device);
        self.attach_dial(next, handover.bitrate);
        self.window_view.available = video.window_mode_available;
        self.workspace.available = video.workspace_available;
        self.texture.handle = last_frame;
        self.rtt = None;
        self.kbps = 0;
        self.fps = 0;
        self.limited = false;
        if handover.automatic.is_none() {
            self.choice = handover.choice.clone();
        }
        self.pending_device = device;
        self.activate_route(route, peer, true);
        self.screen_size = screen.size;
        self.monitor = screen.monitor;
        self.monitors = screen.monitors;
        self.modes = video.modes.filter(|modes| modes.monitor == screen.monitor);
        self.pending_frame = video.latest;
        self.handover_frame = Some(frame);
        if video.hardware_video_available {
            self.apply_video_preference(true);
        }
        self.switch_result = match self.allocated_cap.filter(|_| handover.refresh_reservation) {
            Some(cap) => {
                let limit = preset_label(cap);
                tr!(format!("已更新中继额度  {limit}"), format!("Relay allocation updated  {limit}"))
            }
            None => {
                let name = self.current_relay.as_ref().and_then(|relay| self.relay_name(&relay.id))
                    .unwrap_or_else(|| route_label(route).into());
                tr!(format!("已切换  {name}"), format!("Route changed  {name}"))
            }
        };
        agent.accept_switch(handover.switch.clone(), id.clone());
        if handover.automatic.is_some()
            || (handover.refresh_reservation && self.method() != ConnectionMethod::Relay)
        {
            agent.set_route_method(target, &id, self.method(), None);
        }
        true
    }

    pub(super) fn handover_deadline(&self) -> Option<Instant> {
        let handover = self.handover.as_ref()?;
        let timeout = handover.automatic.as_ref().map_or(MANUAL_HANDOVER_TIMEOUT, |route| route.timeout());
        let overall = handover.started + timeout;
        let stage = handover.rtt_deadline.or_else(|| handover.candidate.as_ref().and_then(|c| c.video.deadline));
        Some(stage.map_or(overall, |deadline| deadline.min(overall)))
    }

    pub fn reconnect(&mut self, agent: &Agent, target: &str) {
        self.switch_result.clear();
        self.repaint = true;
        agent.reconnect_via(target, self.bitrate, self.method(), false, self.choice.relay_node.clone());
    }

    pub fn update_reallocation(&mut self, agent: &Agent, target: &str) {
        if !self.reallocate
            || self.handover.is_some()
            || self.switch_requested.is_some()
            || matches!(self.reservation_refresh, ReservationRefresh::Unavailable)
        {
            return;
        }
        self.reallocate = false;
        if !self.needs_reallocation() {
            return;
        }
        match self.reservation_refresh {
            ReservationRefresh::Unavailable => {}
            ReservationRefresh::Reconnect => {
                self.detach();
                self.menu = None;
                self.status = tr!("正在重新申请中继额度", "Requesting relay bandwidth…").into();
                agent.cancel(target);
                agent.reconnect_via(
                    target,
                    self.bitrate,
                    self.method(),
                    true,
                    self.choice.relay_node.clone(),
                );
            }
            ReservationRefresh::Handover { .. } => {
                let choice = self.choice.clone();
                if let Some(switch) = self.start_handover(choice, true) {
                    agent.switch_route_via(
                        switch,
                        target,
                        self.bitrate,
                        ConnectionMethod::Relay,
                        self.choice.relay_node.clone(),
                    );
                }
            }
        }
    }

    fn needs_reallocation(&self) -> bool {
        self.route == Some(TransportKind::Relay)
            && self.allocated_cap.is_some_and(|cap| {
                cap > 0
                    && match self.bitrate {
                        0 => self.allocated_request != Some(0),
                        rate => {
                            rate > cap
                                || (rate < cap
                                    && matches!(
                                        self.reservation_refresh,
                                        ReservationRefresh::Handover { can_reduce: true }
                                    ))
                        }
                    }
            })
    }

    pub fn focus(&mut self) {
        self.focus_requested = self.opened;
        self.repaint |= self.focus_requested;
        if self.focus_requested {
            super::wake_viewport(if self.native_viewport.load(Ordering::Acquire) { self.id } else { ViewportId::ROOT });
        }
    }

    pub fn requested_bitrate(&self) -> u32 {
        self.bitrate
    }

    fn set_bitrate(&mut self, rate: u32) {
        self.bitrate_edit = None;
        if let Some(saved) = &mut self.remembered {
            saved.select_bitrate(rate);
        }
        self.reallocate = true;
        if self.bitrate != rate {
            self.bitrate = rate;
            self.tune();
        }
    }

    fn apply_bitrate_edit(&mut self) {
        if let Some((rate, _)) = self.bitrate_edit.filter(|(_, deadline)| Instant::now() >= *deadline) {
            self.set_bitrate(rate);
        }
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    fn tune(&self) {
        self.tune_lock(self.lock_after_disconnect);
    }

    fn tune_lock(&self, lock: bool) {
        if let Some(handle) = &self.handle {
            let cap = if self.route == Some(TransportKind::Relay) { self.bitrate } else { 0 };
            #[cfg(windows)]
            let goal = if supports_display_goal(self.peer.as_ref()) {
                self.automatic_video.target(self.goal)
            } else {
                // Older hosts apply every stream rate to their virtual display.
                self.goal
            };
            #[cfg(not(windows))]
            let goal = self.goal;
            handle.set_stream_quality(
                78,
                goal,
                self.goal,
                cap,
                self.true_color,
                lock,
                self.profile,
            );
        }
    }

    fn detach(&mut self) {
        if !self.updating() { self.transition.clear_picture(); }
        self.control_notice = None;
        if let Some((rate, _)) = self.bitrate_edit.take() {
            let previous = self.current_preferences();
            self.bitrate = rate;
            if let Some(saved) = &mut self.remembered {
                saved.select_bitrate(rate);
            }
            self.save_changed_preferences(previous);
        }
        self.release_workspace_input();
        self.workspace = workspace::Workspace::default();
        if let Some(handle) = self.handle.take() {
            self.input.release(&handle);
            if self.route.is_some() {
                handle.disconnect();
            } else {
                handle.cancel_connection();
            }
        }
        self.route = None;
        self.window_view.disconnected();
        self.repaint = true;
        self.viewport_lifecycle = None;
        self.pick_files_requested = None;
        self.pending_device = None;
        self.authenticated_device = None;
        self.current_relay = None;
        self.events = None;
        self.pending_frame = None;
        self.handover_frame = None;
        self.desktop_available = true;
        self.auto_relay.reset();
        self.rtt_observed = None;
        self.route_started = None;
        self.route_stat_at = None;
        self.direct_degraded_since = None;
        self.uac_pause_hint = false;
        self.secure_desktop = None;
        self.system_prompt = window_view::SystemPrompt::default();
        self.texture = VideoTexture::default();
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        {
            self.gpu_video = gpu_video::GpuVideo::default();
            #[cfg(windows)]
            {
                self.gpu_video.synchronize(self.view_only && self.synchronized_video);
                self.automatic_video = Default::default();
            }
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            { self.gpu_source = None; }
        }
        self.input = RemoteInput::default();
        self.presentation = PresentationStats::default();
        self.host_timings = HostTimings::default();
        self.quic_read_us = None;
        self.decode_us = None;
        self.actual_codec = "desktop";
    }

    pub fn poll(&mut self) -> Option<Lifecycle> {
        let mut lifecycle = None;
        while let Some(event) = self.events.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.repaint = true;
            match event {
                NetEvent::DeviceIdentified(device) => {
                    if self.code_retry_until.is_some() && self.code_retry_device.is_some_and(|expected| expected != device) {
                        self.code_retry_until = None;
                        self.code_retry_eligible = false;
                        self.code_retry_device = None;
                        self.detach();
                        return Some(Lifecycle::Failed(tr!("重连设备身份不匹配", "Reconnected device identity did not match").into()));
                    }
                    self.pending_device = Some(device);
                }
                NetEvent::Connected(route, peer) => {
                    if self.code_retry_until.is_some() && self.code_retry_device.is_some()
                        && self.pending_device != self.code_retry_device {
                        self.code_retry_until = None;
                        self.code_retry_eligible = false;
                        self.code_retry_device = None;
                        self.detach();
                        return Some(Lifecycle::Failed(tr!("重连设备身份无法确认", "Could not verify the reconnected device identity").into()));
                    }
                    self.on_connected(route, peer);
                    lifecycle = Some(Lifecycle::Connected);
                }
                NetEvent::Connecting(message) => self.status = message,
                NetEvent::Error(message) => {
                    use crate::client::{CAPTURE_RECOVERY, DECODE_RECOVERY, INPUT_ELEVATION_MISMATCH, INPUT_REJECTED};
                    let notice = match message.as_str() {
                        INPUT_ELEVATION_MISMATCH => tr!("目标窗口以管理员身份运行。若点击无响应，请检查被控端 RCRemote 的运行权限。", "The target window is elevated. If clicks have no effect, check RCRemote permissions on the host."),
                        INPUT_REJECTED => tr!(INPUT_REJECTED, "Windows rejected input. Check window permissions. If needed, restart RCRemote as administrator from the host tray."),
                        CAPTURE_RECOVERY => tr!(CAPTURE_RECOVERY, "Desktop capture stalled. Temporarily switched to GDI."),
                        DECODE_RECOVERY => tr!(DECODE_RECOVERY, "Video is arriving but decoding has stalled. Trying to recover."),
                        _ => {
                            self.status = message;
                            continue;
                        }
                    };
                    self.control_notice = Some((Instant::now(), notice.to_owned()));
                }
                NetEvent::ConnectionFailed(message) => {
                    self.detach();
                    return Some(Lifecycle::Failed(message));
                }
                NetEvent::Disconnected(_) => {
                    self.code_retry_eligible = self.code_destination.is_some()
                        && (self.secure_desktop == Some(2) || self.updating()) && self.authenticated_device.is_some();
                    if self.code_retry_eligible { self.code_retry_device = self.authenticated_device; }
                    self.detach();
                    return Some(Lifecycle::Disconnected);
                }
                NetEvent::DisplayModes(modes) => self.modes = Some(modes),
                NetEvent::WindowModeAvailable => self.window_view.available = true,
                NetEvent::WindowWorkspaceAvailable(available) => self.workspace_available(available),
                NetEvent::WindowWorkspaceRejected(request) => self.app_window_closed(request),
                NetEvent::WindowPictures(latest) => self.receive_app_windows(latest),
                NetEvent::RemoteWindows(windows) => self.window_view.catalog = Some(windows),
                NetEvent::WindowSurface { request, epoch, title } => {
                    if self.window_view.surface(request, epoch, title) {
                        self.block_window_input();
                        self.clear_window_picture();
                    }
                }
                NetEvent::ScreenInfo { w, h, monitor, monitors } => {
                    self.host_timings = HostTimings::default();
                    // UAC and the user desktop often have identical geometry.
                    // Never leave the previous desktop bound to the new stream.
                    self.texture = VideoTexture::default();
                    #[cfg(windows)]
                    if let Some(handle) = &self.handle {
                        handle.take_picture_interaction();
                    }
                    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                    {
                        self.gpu_video.clear();
                        #[cfg(any(target_os = "macos", target_os = "linux"))]
                        { self.gpu_source = None; }
                    }
                    if [w, h] != self.screen_size || self.monitor != monitor {
                        self.texture.handle = None;
                        self.size = [0, 0];
                    }
                    self.screen_size = [w, h];
                    self.monitor = monitor;
                    self.monitors = monitors;
                    self.pending_frame = None;
                    self.handover_frame = None;
                    self.unbind_primary_input();
                }
                NetEvent::Frame(latest) => self.pending_frame = Some(latest),
                NetEvent::HostUpdating(active) => self.host_updating(active),
                NetEvent::DesktopAvailable(available) => {
                    if !available {
                        if self.secure_desktop == Some(1) {
                            self.transition.resume();
                        } else {
                            self.freeze_desktop();
                        }
                        self.transition.ordinary = false;
                    }
                    self.desktop_available = available;
                    self.uac_pause_hint = false;
                    if !available {
                        self.release_system_prompt(false);
                        self.pause_app_windows();
                        self.secure_desktop = None;
                        self.menu = None;
                        self.pick_files_requested = None;
                        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                        {
                            self.gpu_video.clear();
                            #[cfg(any(target_os = "macos", target_os = "linux"))]
                            { self.gpu_source = None; }
                        }
                        self.handover_frame = None;
                        self.pending_frame = None;
                        self.texture.invalidate();
                        self.texture.handle = None;
                        self.input.suspend(self.handle.as_ref());
                        self.auto_relay.reset();
                        self.rtt_observed = None;
                        self.route_stat_at = None;
                        self.direct_degraded_since = None;
                        if self.automatic_switch_pending() {
                            self.cancel_requested = true;
                        }
                    } else if self.secure_desktop.is_none() {
                        self.release_system_prompt(false);
                    }
                }
                NetEvent::DesktopPauseHint(uac) => {
                    if !self.desktop_available {
                        self.uac_pause_hint = uac;
                        if !uac && self.secure_desktop.is_none() {
                            self.release_system_prompt(false);
                        }
                    }
                }
                NetEvent::SecureDesktop(label) => {
                    if label == 1 {
                        self.freeze_desktop();
                    } else if label == 0 {
                        self.transition.resume();
                    } else {
                        self.transition.clear_picture();
                    }
                    self.transition.ordinary = false;
                    self.secure_desktop = (label != 0).then_some(label);
                    if label != 0 {
                        self.pause_app_windows();
                        if self.window_system_prompt_active() {
                            self.release_workspace_input();
                            self.clear_window_picture();
                        }
                    } else {
                        self.release_system_prompt(false);
                    }
                    // The secure desktop is a different input surface: drop any
                    // local modifier or button state and require a fresh press.
                    if let Some(handle) = &self.handle {
                        self.input.release(handle);
                    }
                }
                NetEvent::HardwareVideoAvailable => {
                    self.apply_video_preference(true);
                }
                // A repaint reads the current codec selection from the handle.
                NetEvent::HardwareVideoFallback => {}
                NetEvent::Stat {
                    fps, kbps, rtt, quic_rtt_ms, discarded, sample_codec, sample_target,
                    quic_read_us, decode_us,
                } => {
                    self.fps = fps;
                    self.kbps = kbps;
                    let now = Instant::now();
                    self.rtt = rtt;
                    self.rtt_observed = rtt.filter(|_| self.desktop_available).map(|_| now);
                    if self.desktop_available {
                        let fresh_previous = self.route_stat_at
                            .is_some_and(|at| now.saturating_duration_since(at) <= auto_relay::LIVE_SAMPLE_MAX_AGE);
                        self.route_stat_at = Some(now);
                        if matches!(self.route, Some(TransportKind::Direct | TransportKind::UdpPunch))
                            && rtt.is_none_or(|value| value >= auto_relay::DIRECT_DEGRADED_RTT_MS)
                        {
                            if !fresh_previous || self.direct_degraded_since.is_none() {
                                self.direct_degraded_since = Some(now);
                            }
                        } else {
                            self.direct_degraded_since = None;
                        }
                    }
                    self.quic_read_us = quic_read_us;
                    self.decode_us = decode_us;
                    #[cfg(windows)]
                    self.automatic_video.record_decode(fps, decode_us);
                    if !self.closed {
                        if let (Some(offer_id), Some(route)) = (self.route_id.as_deref(), self.route) {
                            let route = match route {
                                TransportKind::Direct | TransportKind::UdpPunch => "direct",
                                TransportKind::Relay => "relay",
                            };
                            let codec = match sample_codec {
                                "h264" | "hevc" | "av1" | "raw" | "lossless" => sample_codec,
                                "desktop" => "delta",
                                _ => continue,
                            };
                            crate::telemetry::record_usage(
                                offer_id, "controller", route, codec, sample_target, fps,
                                quic_rtt_ms, kbps, discarded,
                            );
                        }
                    }
                }
                NetEvent::ServerStat { limited, bitrate_cap, timings, .. } => {
                    self.limited = limited;
                    self.effective_cap = bitrate_cap;
                    self.host_timings = timings;
                    #[cfg(windows)]
                    {
                        let can_interpolate = self.interpolate_video
                            && self.interpolation_fits() && self.can_present_directly()
                            && self.gpu_video.effects_source() && self.automatic_video.controller_ready(Instant::now());
                        if self.automatic_video.observe_host(self.goal, timings, can_interpolate, limited) {
                            self.tune();
                        }
                    }
                }
                NetEvent::FileStatus { message, .. } => {
                    self.file_notice = Some((Instant::now(), message.clone()));
                    self.status = message;
                }
                NetEvent::DownloadStatus { session, id } => {
                    if let Some(message) = self.handle.as_ref().and_then(|h| h.download_result(session, id)) {
                        self.file_notice = Some((Instant::now(), message.clone()));
                        self.status = message;
                    }
                }
                NetEvent::SharedFiles { files, .. } => self.files = Some(files),
                NetEvent::AudioFailed { id, message, .. } => {
                    #[cfg(windows)]
                    if self.handle.as_ref().is_some_and(|handle| handle.audio_failed(id)) {
                        self.audio = false;
                        self.status = message.into();
                    }
                    #[cfg(not(windows))]
                    let _ = (id, message);
                }
            }
        }
        lifecycle
    }

    fn apply_video_preference(&self, negotiate_auto: bool) {
        let Some(handle) = self.handle.as_ref().filter(|handle| handle.video_mode() == VideoMode::Auto) else {
            return;
        };
        let preferred = self.preferred_video_mode;
        if preferred != VideoMode::Auto && handle.supports_mode(preferred) {
            handle.set_video_mode(preferred);
        } else if preferred != VideoMode::Lossless && negotiate_auto && handle.supports_mode(VideoMode::Auto) {
            handle.set_video_mode(VideoMode::Auto);
        }
    }

    fn on_connected(&mut self, route: TransportKind, peer: PeerInfo) {
        self.code_retry_until = None;
        self.code_retry_at = None;
        self.code_retry_device = None;
        self.code_retry_eligible = false;
        self.transition = Default::default();
        self.activate_route(route, peer, false);
    }

    fn activate_route(&mut self, route: TransportKind, peer: PeerInfo, handover: bool) {
        if !self.opened {
            self.opened = true;
            self.focus();
        }
        self.route = Some(route);
        self.route_started = Some(Instant::now());
        self.peer = Some(peer);
        self.status.clear();
        let device = self.pending_device.take();
        self.authenticated_device = device;
        if handover {
            self.restore_handover_display();
        } else {
            self.restore_preferences(device);
        }
        self.tune();
        self.apply_video_preference(false);
        if let Some(handle) = &self.handle {
            if self.remembered.is_none() && self.monitor != 0 {
                handle.select_monitor(self.monitor);
            }
            #[cfg(windows)]
            if self.audio {
                handle.set_audio(true);
            }
            handle.set_clipboard_sync(self.clipboard && !self.view_only);
        }
    }

    fn present(&mut self, ctx: &Context, frame: &FrameInfo) {
        #[cfg(windows)]
        if let Some(texture) = &frame.gpu_texture {
            if self.gpu_video.accepts_frames() && ![frame.width, frame.height].contains(&0) {
                if self.texture.handle.is_some() || self.size != [frame.width, frame.height] || self.monitor != frame.monitor {
                    self.texture = VideoTexture::default();
                }
                self.size = [frame.width, frame.height];
                self.monitor = frame.monitor;
                self.actual_true_color = frame.true_color;
                self.actual_codec = frame.codec_label;
                let start = Instant::now();
                self.gpu_video.latest = Some(texture.clone());
                self.presentation.record(frame, start, 0);
            }
            return;
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(surface) = &frame.gpu_surface {
            if [frame.width, frame.height].contains(&0) { return; }
            self.size = [frame.width, frame.height];
            self.monitor = frame.monitor;
            self.actual_true_color = frame.true_color;
            self.actual_codec = frame.codec_label;
            self.gpu_video.latest = Some(surface.clone());
            self.gpu_source = Some(frame.clone());
            self.texture = VideoTexture::default();
            self.presentation.record(frame, Instant::now(), 0);
            self.present_gpu_fallback(ctx);
            return;
        }
        if !has_complete_pixels(frame) {
            return;
        }
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        {
            self.gpu_video.clear();
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            { self.gpu_source = None; }
        }
        let start = Instant::now();
        self.size = [frame.width, frame.height];
        self.monitor = frame.monitor;
        self.actual_true_color = frame.true_color;
        self.actual_codec = frame.codec_label;
        #[cfg(windows)]
        if self.handle.as_ref().is_some_and(ClientHandle::take_picture_interaction) {
            self.texture.note_interaction(start);
        }
        let bytes = self.texture.submit(ctx, frame);
        #[cfg(windows)]
        let mut bytes = bytes;
        #[cfg(windows)]
        if self.texture.refresh_due(start, frame.hardware_video && bytes == 0) {
            // The decoder is producing complete but identical pictures. Rebind
            // the next full canvas once; do not classify still content as a fault.
            self.texture.handle = None;
            self.texture.invalidate();
            bytes = self.texture.submit(ctx, frame);
            if let Some(handle) = &self.handle {
                handle.request_keyframe();
            }
            rcremote::info!("video_static_refresh video_session=0x{:08x} epoch={} frame_id={}", frame.session as u32, frame.epoch, frame.frame_id);
        }
        self.presentation.record(frame, start, bytes);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn present_gpu_fallback(&mut self, ctx: &Context) {
        if self.gpu_source.is_none() { return; }
        let Some(data) = self.gpu_video.fallback_frame() else { return; };
        let Some(mut frame) = self.gpu_source.take() else { return; };
        frame.data = data;
        frame.gpu_surface = None;
        frame.stride = frame.width as usize * 4;
        if has_complete_pixels(&frame) {
            self.texture.submit(ctx, &frame);
        }
    }

    fn present_pending_frame(&mut self, ctx: &Context) {
        if !self.desktop_available || self.updating() {
            return;
        }
        // Leave the slot with the decoder until the session window is ready to draw.
        let frame = self
            .pending_frame
            .take()
            .and_then(|latest| latest.lock().unwrap().take());
        let frame = if let Some(first) = self.handover_frame.take() {
            frame.filter(|frame| {
                ScreenInfo { size: self.screen_size, monitor: self.monitor, monitors: self.monitors }.matches(frame)
                    && (!frame.hardware_video || self.handle.as_ref().is_some_and(|handle| handle.accepts_video_frame(frame.ready_at)))
            }).or(Some(first))
        } else {
            frame
        };
        if let Some(frame) = frame {
            let current = !frame.hardware_video
                || self.handle.as_ref().is_some_and(|handle| handle.accepts_video_frame(frame.ready_at));

            if current && self.accepts_window_frame(&frame) {
                self.present(ctx, &frame);
                if self.secure_desktop.is_none() {
                    self.transition.clear_picture();
                }
                self.transition.ordinary = self.secure_desktop.is_none() && !self.window_view.scoped();
                self.window_picture_ready(ctx, &frame);
                self.repaint_system_prompt(ctx);
            }
        }
        if !self.window_view.scoped() {
            self.restore_display();
        }
    }

    fn draw_viewport(&mut self, ctx: &Context, class: egui::ViewportClass, managed: bool) {
        let embedded = class == egui::ViewportClass::Embedded;
        if self.closed || (!embedded && ctx.input(|i| i.viewport().close_requested())) {
            self.close(ctx);
            return;
        }
        self.native_viewport.store(!embedded, Ordering::Release);
        if self.viewport_lifecycle.is_none() {
            // The root and this callback run on the GUI thread. Either can
            // drain the ordered connection events, but only the root owns
            // lifecycle reports, automatic retries and organization actions.
            self.viewport_lifecycle = self.poll();
            if self.viewport_lifecycle.is_some() {
                ctx.request_repaint_of(ViewportId::ROOT);
            }
        }
        let previous = self.current_preferences();
        let reallocate = self.reallocate;
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        if let Some(handle) = &self.handle {
            self.gpu_video.sync_decoder(handle);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        self.present_gpu_fallback(ctx);
        self.present_pending_frame(ctx);
        self.sync_window_title(ctx);
        self.sync_window_geometry(ctx);
        let closed = if embedded {
            let mut open = true;
            egui::Window::new(&self.title)
                .id(self.id.0)
                .open(&mut open)
                .show(ctx, |ui| self.picture(ui, CanvasInput::Enabled, egui::Rect::NOTHING, false));
            !open
        } else {
            if std::mem::take(&mut self.focus_requested) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            let presets = self.relay_presets.clone();
            let rates = managed.then(|| RelayRates::organization(presets.as_deref()));
            self.draw(ctx, rates)
        };
        if closed {
            self.close(ctx);
            return;
        }
        self.apply_bitrate_edit();
        self.save_changed_preferences(previous);
        self.repaint = false;
        if self.pick_files_requested.is_some()
            || (managed && (self.switch_requested.is_some() || self.cancel_requested || (!reallocate && self.reallocate)))
        {
            ctx.request_repaint_of(ViewportId::ROOT);
        }
    }

    fn close(&mut self, ctx: &Context) {
        if !self.closed {
            self.closed = true;
            self.native_viewport.store(false, Ordering::Release);
            self.detach();
            ctx.request_repaint_of(ViewportId::ROOT);
        }
    }

    fn draw(
        &mut self,
        ctx: &Context,
        rates: Option<RelayRates<'_>>,
    ) -> bool {
        let pal = theme::palette();
        if self.updating() {
            egui::CentralPanel::default().frame(egui::Frame::NONE.fill(Color32::from_rgb(16, 17, 19)))
                .show(ctx, |ui| self.show_transition(ui));
            return false;
        }
        track_menu_navigation(ctx);
        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        let menu_was_open = self.menu.is_some();
        let escape = ctx.input_mut(|i| {
            menu_was_open && i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
        });
        if escape {
            self.menu = None;
        }

        let local_modifiers = egui::Modifiers::CTRL | egui::Modifiers::ALT;
        let (toggle_fullscreen, toggle_controls) = ctx.input_mut(|input| (
            input.consume_key(local_modifiers, egui::Key::F11),
            input.consume_key(local_modifiers, egui::Key::Space),
        ));
        let mut toggled = toggle_fullscreen || toggle_controls;
        if toggle_fullscreen {
            self.menu = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }
        if toggle_controls {
            self.menu = if self.menu.is_some() || self.waiting_for_desktop() { None } else { Some(Section::Display) };
        }
        let screen = ctx.screen_rect();
        let scoped = self.window_view.scoped();
        if scoped && !fullscreen {
            chrome::window_border(ctx, self.id.0);
        }
        let ready = self.connected() && self.desktop_available && !self.window_view.pending();
        #[cfg(windows)]
        let direct_picture = {
            self.automatic_video.record_controller_pressure(self.gpu_video.effect_pressure());
            let area = fitted_picture(screen, self.size);
            let native = ready && !self.updating() && self.can_present_directly();
            let (motion, upscale) = self.video_effects(ctx, area, native);
            self.gpu_video.set_effects(motion, upscale);
            native.then_some(area)
        };
        #[cfg(not(windows))]
        let direct_picture: Option<egui::Rect> = None;
        let (dock, dock_visible) = chrome::dock(ctx, self.id.0, &mut self.dock_position, self.menu.is_some(), scoped, ready, direct_picture);
        if escape || (toggle_controls && menu_was_open) {
            dock.request_focus();
            ctx.request_repaint();
        }
        if dock.clicked() {
            toggled = true;
            self.menu = if self.menu.is_some() { None } else { Some(Section::Display) };
        }

        let input = if toggled || (menu_was_open && escape) {
            CanvasInput::Blocked
        } else if self.menu.is_some() {
            CanvasInput::PressToFocus
        } else {
            CanvasInput::Enabled
        };
        // egui hit-tests the panel from the previous pass. Let a press on
        // the exposed picture dismiss it before drawing it again.
        let download_progress = self.handle.as_ref()
            .filter(|_| self.menu != Some(Section::Files))
            .and_then(ClientHandle::download_progress);
        let control_notice = self.control_notice.as_ref()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(8))
            .map(|(_, text)| text.as_str());
        let unobstructed = direct_picture.is_some_and(|area| !dock_visible || !area.intersects(dock.rect))
            && self.menu.is_none()
            && self.status.is_empty() && control_notice.is_none() && download_progress.is_none()
            && (self.view_only || !self.input.awaiting_rearm());
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(16, 17, 19)))
            .show(ctx, |ui| self.picture(ui, input, dock.rect, unobstructed));

        if self.menu.is_some() {
            let width = (screen.width() - 24.0).clamp(1.0, 596.0);
            let (bounds, pivot) = chrome::panel_bounds(screen, dock.rect, width);
            let origin = pivot.pos_in_rect(&bounds);
            let panel = egui::Area::new(self.id.0.with("session-controls"))
                .order(egui::Order::Foreground)
                .fade_in(false)
                .pivot(pivot)
                .fixed_pos(origin)
                .default_size(egui::vec2(bounds.width(), bounds.height().min(566.0)))
                .constrain_to(bounds)
                .show(ctx, |ui| {
                    menu::panel_frame(pal)
                        .inner_margin(12)
                        .show(ui, |ui| {
                            let available = bounds.size() - egui::Vec2::splat(26.0);
                            ui.set_width(available.x.max(1.0));
                            ui.set_max_height(available.y.max(1.0));
                            ui.visuals_mut().override_text_color = Some(theme::color(pal.ink));
                            let top = ui.next_widget_position().y;
                            if self.session_actions(ui, fullscreen) {
                                return;
                            }
                            let height = (available.y - (ui.next_widget_position().y - top)).max(1.0);
                            if self.menu == Some(Section::Windows) {
                                self.window_picker(ui, height);
                            } else {
                                self.controls(ui, egui::vec2(available.x, height), rates);
                            }
                        })
                })
                .response;
            if panel.clicked_elsewhere() && !toggled {
                self.menu = None;
                ctx.request_repaint();
            }
        }

        if self.overlay && !self.updating() && self.desktop_available && self.connected() {
            self.draw_overlay(ctx);
        } else {
            #[cfg(windows)]
            self.gpu_video.stats_corner(None);
        }
        if let Some((at, message)) = &self.file_notice {
            if self.status == *message && at.elapsed() > Duration::from_secs(8)
                && !self.handle.as_ref().is_some_and(ClientHandle::transferring) {
                self.status.clear();
            }
        }
        let status = self.control_notice.as_ref()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(8))
            .map(|(_, text)| text.as_str())
            .or(download_progress.as_deref()).unwrap_or(&self.status);
        super::toast::notice(ctx, status);
        super::toast::draw_notices(ctx);
        let dropped = ctx.input_mut(|input| std::mem::take(&mut input.raw.dropped_files));
        if !dropped.is_empty() && !self.updating() && !self.waiting_for_desktop() {
            self.send_local_files(dropped.into_iter().filter_map(|file| file.path).collect());
        }
        false
    }

    fn picture(&mut self, ui: &mut Ui, input: CanvasInput, dock: egui::Rect, unobstructed: bool) {
        if self.show_transition(ui) {
            return;
        }
        if self.window_system_prompt_active() {
            self.system_prompt_notice(ui);
            return;
        }
        if self.window_pending(ui) {
            return;
        }
        if self.waiting_for_desktop() {
            super::toast::notice(ui.ctx(), tr!("正在等待 Windows 登录", "Waiting for Windows sign-in"));
            return;
        }
        if !self.desktop_available {
            super::toast::notice(ui.ctx(), if self.uac_pause_hint {
                tr!("等待系统确认", "Waiting for system confirmation")
            } else {
                tr!("等待桌面恢复", "Waiting for desktop")
            });
            return;
        }
        let gutter = if self.window_view.scoped() { chrome::BORDER } else { 0.0 };
        let Some(response) = self.paint_remote_picture(ui, gutter, unobstructed) else { return };
        let area = response.rect;
        // Winlogon desktops arrive through the host's SYSTEM bridge. Say what is on
        // screen so a lock screen or consent prompt is not mistaken for a freeze.
        if let Some(label) = self.secure_desktop {
            super::toast::notice(ui.ctx(), window_view::system_prompt_text(label));
        }
        if self.handle.is_some() {
            let size = if self.screen_size.contains(&0) { self.size } else { self.screen_size };
            let moving = self.window_view.scoped() && input == CanvasInput::Enabled
                && chrome::caption_drag(ui, area, dock);
            let input = if self.view_only || moving { CanvasInput::Blocked } else { input };
            let epoch = self.window_view.input_epoch();
            let bound = self.bind_primary_input(ui.ctx(), epoch);
            if !bound && !self.view_only && !ui.input(|i| i.focused) && self.secure_desktop.is_none() {
                self.input.hover_input(ui, &response, self.handle.as_ref().unwrap(), size, input, epoch);
            }
            if bound && self.input.forward(ui, &response, self.handle.as_ref().unwrap(), size, input, self.window_view.scoped())
                && input == CanvasInput::PressToFocus
            {
                self.menu = None;
            }
            if !self.view_only && self.input.awaiting_rearm() {
                let text = tr!("单击画面以启用远程输入。", "Click the picture to re-enable remote input.");
                super::toast::notice(ui.ctx(), text);
            }
        }
    }

    fn paint_remote_picture(&mut self, ui: &mut Ui, gutter: f32, unobstructed: bool) -> Option<egui::Response> {
        let has_gpu = self.has_gpu_picture();
        if self.texture.handle.is_none() && !has_gpu {
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            self.gpu_video.paint(ui, ui.max_rect(), false);
            if self.menu.is_none() {
                super::toast::notice(ui.ctx(), tr!("正在等待画面", "Waiting for the remote screen…"));
            }
            return None;
        }
        let available = ui.max_rect().shrink(gutter);
        let scoped = self.window_view.scoped();
        let size = if scoped && !self.screen_size.contains(&0) { self.screen_size } else { self.size };
        let area = if scoped {
            ui.set_clip_rect(ui.clip_rect().intersect(available));
            let [width, height] = size.map(|value| value.max(1) as f32);
            self.window_picture_rect(available, egui::vec2(width, height))
        } else {
            fitted_picture(available, size)
        };
        let response = ui.allocate_rect(area, egui::Sense::click_and_drag());
        if let Some(texture) = self.texture.handle.as_ref().filter(|_| !has_gpu) {
            ui.painter().image(
                texture.id(),
                area,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        self.gpu_video.paint(ui, area, unobstructed);
        Some(response)
    }

    fn has_gpu_picture(&self) -> bool {
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        { self.gpu_video.latest.is_some() && self.gpu_video.accepts_frames() }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        { false }
    }

    fn controls(
        &mut self,
        ui: &mut Ui,
        available: egui::Vec2,
        rates: Option<RelayRates<'_>>,
    ) {
        let width = available.x.max(1.0);
        let height = available.y.clamp(1.0, 488.0);
        let palette = theme::palette();
        ui.set_width(width);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = if width >= 420.0 { 12.0 } else { 8.0 };
            ui.vertical(|ui| {
                ui.set_width((width * 0.40).min(136.0));
                let count = Section::menu().len() as f32;
                let gap = (height / 100.0).floor().min(4.0);
                let row_height = ((height - (count - 1.0) * gap) / count).floor().clamp(21.0, 44.0);
                ui.spacing_mut().item_spacing.y = gap;
                ui.spacing_mut().interact_size.y = row_height;
                egui::Frame::NONE
                    .fill(theme::color(palette.paper))
                    .corner_radius(16)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical().id_salt("sections").auto_shrink([false, false]).max_height(height).show(ui, |ui| {
                            for (section, label, hint) in Section::menu() {
                                let item = MenuRow {
                                    icon: section.icon(),
                                    height: row_height,
                                    style: menu::RowStyle::Navigation,
                                    ..Default::default()
                                };
                                if item.show(ui, label, hint, self.menu == Some(section), true).clicked() {
                                    self.menu = Some(section);
                                }
                            }
                        });
                    });
            });
            if let Some(section) = self.menu {
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 4.0;
                    let submenu = match section {
                        Section::Advanced => self.relay_menu_open,
                        Section::VideoCodec => self.delta_menu_open,
                        _ => false,
                    };
                    egui::ScrollArea::vertical().id_salt((section, submenu)).auto_shrink([false, false]).max_height(height).show(ui, |ui| {
                        ui.push_id(section, |ui| match section {
                            Section::Windows => {},
                            Section::Display => self.display_controls(ui),
                            Section::FrameRate => self.fps_controls(ui),
                            Section::Quality => self.quality_controls(ui),
                            Section::Effects => self.presentation_controls(ui),
                            Section::VideoCodec => self.video_codec_controls(ui),
                            Section::Bitrate => self.bitrate_controls(ui, rates),
                            Section::Controls => self.operation_controls(ui),
                            Section::Advanced => self.route_controls(ui),
                            Section::Files => self.file_controls(ui),
                        });
                    });
                });
            }
        });
    }

    fn route_controls(&mut self, ui: &mut Ui) {
        ui.heading(if self.relay_menu_open { tr!("连接方式  中继", "Connection method  Relay") } else { tr!("连接方式", "Connection method") });
        let route = self.route.map_or(tr!("连接中", "Connecting…"), route_label);
        ui.label(self.current_relay.as_ref().and_then(|relay| self.relay_name(&relay.id)).map_or_else(
            || tr!(format!("当前线路  {route}"), format!("Current route  {route}")),
            |node| tr!(format!("当前线路  {route}  {node}"), format!("Current route  {route}  {node}")),
        ));
        if self.window_view.scoped() {
            ui.label(tr!("切回远程桌面后可更改线路。", "Return to the remote desktop to change routes."));
            return;
        }
        if let Some(h) = &self.handover {
            let target = self.connection_label(&h.choice);
            ui.label(tr!(format!("目标方式  {target}"), format!("Target method  {target}")));
            let automatic = h.automatic.is_some();
            self.handover_controls(ui);
            if !automatic {
                return;
            }
        }
        let target = self.connection_label(&self.choice);
        ui.label(tr!(format!("目标方式  {target}"), format!("Target method  {target}")));
        if let Some(reason) = self.switch_unavailable {
            ui.label(reason);
        }
        super::toast::notice(ui.ctx(), &self.switch_result);
        if self.relay_menu_open {
            let back = MenuRow { icon: MenuIcon::Back, ..Default::default() };
            if back.show(ui, tr!("返回连接方式", "Back to connection methods"), tr!("查看自动、直连和中继连接方式。", "View automatic, direct, and relay connection methods."), false, true).clicked() {
                self.relay_menu_open = false;
                return;
            }
            self.relay_controls(ui);
            return;
        }
        for (method, hint) in [
            (ConnectionMethod::Auto, tr!("先尝试直连，必要时由组织服务分配中继。", "Try a direct route first, then let the organization service pick a relay.")),
            (ConnectionMethod::Direct, tr!("仅通过双方可达的直连地址连接。", "Use a direct route reachable by both devices.")),
        ] {
            if row(
                ui,
                method_label(method),
                self.switch_unavailable.unwrap_or(hint),
                self.method() == method,
                self.switch_unavailable.is_none(),
            ) && self.method() != method
            {
                self.switch_requested = Some(method.into());
            }
        }
        let selected = self.method() == ConnectionMethod::Relay;
        let relay = MenuRow { icon: MenuIcon::Route, submenu: true, ..Default::default() }.show(
            ui,
            method_label(ConnectionMethod::Relay),
            tr!("查看自动选路和各个中继节点。", "View automatic selection and individual relay nodes."),
            selected,
            self.route_id.is_some(),
        );
        if relay.clicked() {
            self.relay_menu_open = true;
        }
    }

    fn handover_controls(&mut self, ui: &mut Ui) {
        let Some(h) = &self.handover else { return };
        super::toast::notice(ui.ctx(), &h.progress);
        let action = if h.refresh_reservation { tr!("取消申请", "Cancel request") } else { tr!("取消切换", "Cancel route change") };
        if row(ui, action, tr!("保留当前连接并释放候选线路。", "Keep the current connection and release the candidate route."), false, true) {
            self.cancel_requested = true;
        }
    }

    fn relay_controls(&mut self, ui: &mut Ui) {
        let automatic = RouteChoice::from(ConnectionMethod::Relay);
        if row(
            ui,
            tr!("自动最优", "Best available"),
            self.switch_unavailable.unwrap_or(tr!("由组织服务选择双方可达且有余量的中继。", "Let the organization service choose a reachable relay with spare capacity.")),
            self.choice == automatic,
            self.switch_unavailable.is_none(),
        ) && self.choice != automatic
        {
            self.switch_requested = Some(automatic);
        }
        let Some(nodes) = self.relay_nodes.clone() else {
            ui.label(tr!("手动选择节点需要较新版本的组织服务。", "Upgrade the organization service to select a relay manually."));
            return;
        };
        if nodes.is_empty() {
            ui.label(tr!("组织服务暂无中继节点。", "The organization service has no relay nodes."));
            return;
        }
        for region in relay_catalog::groups(&nodes, &self.device_region, tr!(true, false)) {
            ui.add_space(6.0);
            ui.heading(region.heading);
            for country in region.countries {
                ui.label(RichText::new(country.heading).strong());
                for entry in country.nodes {
                    self.relay_row(ui, entry.status, &entry.name);
                }
            }
        }
    }

    fn relay_row(&mut self, ui: &mut Ui, status: &RelayStatus, name: &str) {
        let RelayStatus { node, load, latency, .. } = status;
        let current = self.current_relay.as_ref().is_some_and(|relay| relay.id == node.id);
        let selected = self.choice.relay_node.as_deref() == Some(node.id.as_str());
        let marker = match (current, selected) {
            (true, true) => tr!("  当前  已选", "  Current  Selected"),
            (true, false) => tr!("  当前", "  Current"),
            (false, true) => tr!("  已选", "  Selected"),
            (false, false) => "",
        };
        let percent = load.percent.min(100);
        let (status, color, unavailable) = if !load.online {
            (tr!("离线", "Offline"), Color32::from_gray(128), Some(tr!("中继节点当前离线。", "This relay is offline.")))
        } else if !load.accepting {
            (tr!("已满", "Full"), Color32::from_rgb(192, 95, 88), Some(tr!("中继节点当前无法接入新会话。", "This relay cannot accept new sessions.")))
        } else if percent >= 70 {
            (tr!("拥挤", "Busy"), Color32::from_rgb(162, 112, 23), None)
        } else if percent >= 30 {
            (tr!("可用", "Available"), Color32::from_rgb(38, 126, 158), None)
        } else {
            (tr!("空闲", "Idle"), Color32::from_rgb(44, 131, 87), None)
        };
        let detail = [node.city.as_str(), node.region.as_str(), node.address.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("  ");
        let unavailable = self.switch_unavailable.or(unavailable);
        ui.push_id(&node.id, |ui| {
            if row(
                ui,
                &format!("{name}{marker}"),
                unavailable.unwrap_or(&detail),
                selected,
                unavailable.is_none(),
            ) && !selected
            {
                self.switch_requested = Some(RouteChoice {
                    method: ConnectionMethod::Relay,
                    relay_node: Some(node.id.clone()),
                });
            }
            let latency = match latency {
                RelayLatency::Measured(ms) => format!("{ms} ms"),
                RelayLatency::Unmeasured => tr!("延迟未测", "Latency pending").into(),
                RelayLatency::Unavailable => tr!("延迟不可用", "Latency unavailable").into(),
            };
            let meter = ui.vertical(|ui| {
                ui.label(format!("{status} {percent}%  {latency}"));
                ui.add(
                    egui::ProgressBar::new(f32::from(percent) / 100.0)
                        .desired_width(ui.available_width())
                        .desired_height(5.0)
                        .fill(color),
                );
            });
            hint(meter.response, tr!(RELAY_METRICS_HINT, "Load is the reserved share of relay bandwidth. Latency is UDP round-trip time from this device."));
            ui.add_space(4.0);
        });
    }

    fn display_controls(&mut self, ui: &mut Ui) {
        if self.window_view.scoped() {
            ui.label(tr!("屏幕和分辨率设置适用于远程桌面。", "Display and resolution settings apply to the remote desktop."));
            return;
        }
        let Some(handle) = &self.handle else { return };
        if self.monitors > 1 {
            for (monitor, label) in (0..self.monitors as u8)
                .map(|i| {
                    let number = i + 1;
                    (i, tr!(format!("屏幕 {number}"), format!("Display {number}")))
                })
                .chain(std::iter::once((rcremote::proto::ALL_MONITORS, tr!("全部屏幕", "All displays").into())))
            {
                let hint = if monitor == rcremote::proto::ALL_MONITORS {
                    tr!("在同一幅画面中查看被控端的所有屏幕。", "View all remote displays together.")
                } else {
                    tr!("只查看这块屏幕，并显示它支持的分辨率。", "View this display and its supported resolutions.")
                };
                let item = MenuRow { icon: MenuIcon::Display, ..Default::default() };
                if item.show(ui, &label, hint, self.monitor == monitor, true).clicked() {
                    handle.select_monitor(monitor);
                    if let Some(saved) = &mut self.remembered {
                        saved.select_monitor(monitor);
                    }
                }
            }
            ui.separator();
        }
        if let Some(display) = self.modes.as_ref().filter(|m| !m.modes.is_empty()) {
            for &mode in &display.modes {
                let current = self.screen_size == [u32::from(mode.0), u32::from(mode.1)];
                let hint = if self.view_only {
                    tr!("退出「仅观看」后可以更改远端屏幕的分辨率。", "Turn off view only to change the remote resolution.")
                } else if current {
                    tr!("再次选择可让 Windows 尝试匹配当前目标帧率。", "Select again to let Windows try to match the target frame rate.")
                } else {
                    tr!("切换远程画面分辨率。Windows 同步更改本机显示设置，Mac 仅更改共享画面。", "Change the remote resolution. Windows also changes the local display; Mac changes only the stream.")
                };
                let item = MenuRow { icon: MenuIcon::Display, ..Default::default() };
                if item.show(ui, &format!("{} × {}", mode.0, mode.1), hint, current, !self.view_only).clicked() {
                    handle.set_display_mode(display.monitor, mode);
                    if let Some(saved) = &mut self.remembered {
                        saved.select_resolution(display.monitor, mode);
                    }
                }
            }
        } else {
            let label = if self.monitor == rcremote::proto::ALL_MONITORS {
                tr!("选择单个屏幕以修改分辨率", "Select one display to change its resolution")
            } else if self.modes.is_some() {
                tr!("被控端没有可切换的分辨率", "The remote device has no other resolutions")
            } else {
                tr!("正在读取远端分辨率", "Reading remote resolutions…")
            };
            ui.label(label);
        }
    }

    fn fps_controls(&mut self, ui: &mut Ui) {
        if toggle(ui, tr!("性能统计", "Performance overlay"), "", tr!("在画面右下角显示帧率、码率、往返延迟（RTT）和传输线路。", "Show frame rate, bitrate, round-trip latency (RTT), and route in the lower right."), self.overlay, true)
        {
            self.overlay = !self.overlay;
        }
        group_title(ui, tr!("目标帧率", "Target frame rate"));
        if let Some(hz) = self.host_timings.display_hz {
            ui.label(tr!(format!("被控端屏幕 {hz} Hz"), format!("Remote display {hz} Hz")));
        }
        if let Some(tenths) = self.host_timings.capture_fps_tenths {
            let captured = tenths as f64 / 10.0;
            ui.label(tr!(format!("采集新画面 {captured:.1} FPS"), format!("New frames captured {captured:.1} FPS")));
        }
        #[cfg(windows)]
        if supports_display_goal(self.peer.as_ref()) && self.automatic_video.target(self.goal) < self.goal {
            let fps = self.automatic_video.target(self.goal);
            ui.label(tr!(format!("编码负载高，正在以 {fps} FPS 为发送目标"), format!("High encoder load  sending target {fps} FPS")));
        }
        for &fps in FRAME_RATES {
            if row(
                ui,
                &format!("{fps} FPS"),
                &tr!(format!("每秒最多发送 {fps} 帧。实际帧率取决于画面变化、设备和网络。"), format!("Send up to {fps} FPS. Actual FPS depends on screen activity, devices, and network.")),
                self.goal == fps,
                true,
            ) {
                self.goal = fps;
                self.tune();
            }
        }
    }

    fn quality_controls(&mut self, ui: &mut Ui) {
        group_title(ui, tr!("画质偏好", "Quality preset"));
        for (label, profile, hint) in [
            (tr!("均衡", "Balanced"), Profile::Balanced, tr!("兼顾流畅度和色彩。带宽紧张时，可降低帧率或减少颜色。", "Balance motion and color. Limited bandwidth can reduce frame rate or colors.")),
            (tr!("省流", "Data saver"), Profile::DataSaver, tr!("优先节省带宽。默认使用标准色彩，带宽紧张时可加强压缩。", "Save bandwidth with standard color and stronger compression when needed.")),
            (tr!("清晰优先", "Sharp"), Profile::Sharp, tr!("优先保留色彩细节。带宽紧张时可降低帧率，适合看图或阅读。", "Preserve color detail. Frame rate can drop on a constrained connection.")),
        ] {
            if row(ui, label, hint, self.profile == profile, true) {
                self.profile = profile;
                self.tune();
            }
        }
        group_title(ui, tr!("画面修复", "Troubleshooting"));
        if row(ui, tr!("刷新画面", "Refresh picture"), tr!("请求被控端发送一张可独立解码的画面，用于恢复残影或画面缺块。", "Request an independently decodable frame to clear stale or missing regions."), false, true)
        {
            if let Some(handle) = &self.handle {
                handle.request_keyframe();
            }
        }
        #[cfg(windows)]
        if row(ui, tr!("切换到桌面差分", "Use desktop delta"),
            tr!("重置解码器，本次连接切换到自适应桌面差分，绕过硬件视频路径。", "Reset decoding and switch this connection to adaptive desktop delta, bypassing hardware video."),
            false, self.handle.is_some() && self.desktop_available)
        {
            if let Some(handle) = &self.handle {
                self.gpu_video.recover(handle);
                self.pending_frame = None;
                self.handover_frame = None;
                self.texture = VideoTexture::default();
                self.menu = None;
                self.control_notice = Some((Instant::now(), tr!("已请求新画面，本次连接使用兼容显示。", "Requested a fresh picture using compatibility rendering.").into()));
            }
        }
    }

    fn video_codec_controls(&mut self, ui: &mut Ui) {
        let back = MenuRow { icon: MenuIcon::Back, ..Default::default() };
        if self.delta_menu_open && back.show(ui, tr!("返回视频编码", "Back to video codecs"), tr!("查看所有编码方式。", "View all encoding modes."), false, true).clicked() {
            self.delta_menu_open = false;
            return;
        }
        let desktop_active = self.handle.as_ref().is_some_and(|handle| {
            handle.active_video_codec() == rcremote::proto::VIDEO_CODEC_DESKTOP
        });
        let active = match self.actual_codec {
            _ if !self.connected() || self.presentation.last_frame.is_none() => tr!("等待画面", "Waiting for video"),
            _ if desktop_active => tr!("当前桌面差分", "Active desktop delta"),
            "hevc" => tr!("当前 HEVC", "Active HEVC"),
            "h264" => tr!("当前 H.264", "Active H.264"),
            "av1" => tr!("当前 AV1", "Active AV1"),
            "h264_444" => "H.264 4:4:4",
            "avc444" => "AVC444v2",
            "raw" => tr!("当前原始像素", "Active raw"),
            "lossless" => tr!("当前无损", "Active lossless"),
            "desktop" | "delta" => tr!("当前桌面差分", "Active desktop delta"),
            _ => tr!("编码未知", "Codec unknown"),
        };
        let selected = self.handle.as_ref().map(|handle| handle.video_mode());
        let direct = matches!(self.route, Some(TransportKind::Direct | TransportKind::UdpPunch));
        for (mode, label, detail, description) in [
            (
                VideoMode::Auto,
                tr!("自动选择", "Automatic"),
                active,
                tr!("按 H.264、HEVC、AV1 的顺序尝试双方支持的编码，最后回退到桌面差分。右侧显示最近呈现画面的实际编码。", "Try H.264 first, followed by HEVC and AV1 when supported. Fall back to desktop delta. The label shows the codec of the latest displayed frame."),
            ),
            (
                VideoMode::H264,
                tr!("H.264 硬件编码", "H.264 hardware encoding"),
                tr!("兼容性广", "Broad compatibility"),
                tr!("使用被控端的 H.264 硬件编码，减少动态画面的带宽用量。", "Use the remote host's H.264 hardware encoder to reduce bandwidth for motion."),
            ),
            (
                VideoMode::Hevc,
                tr!("HEVC 硬件编码", "HEVC hardware encoding"),
                tr!("画质 / 带宽均衡", "Quality / bandwidth"),
                tr!("使用被控端的 HEVC（H.265）硬件编码。双方均需支持 HEVC。", "Use the remote host's HEVC (H.265) hardware encoder. Both devices must support HEVC."),
            ),
            (
                VideoMode::Av1,
                "AV1",
                tr!("高效压缩  新硬件", "Efficient  New hardware"),
                tr!("使用本次连接协商的 AV1 硬件编码和解码，双方需具备兼容硬件。压缩效率较高，实际速度取决于硬件和驱动。", "Use AV1 hardware encoding and decoding negotiated for this connection. Both devices need compatible hardware. AV1 offers efficient compression, while speed depends on the hardware and drivers."),
            ),
            (
                VideoMode::H264444,
                "H.264 4:4:4",
                tr!("完整色度  文字清晰", "Full chroma  Sharp text"),
                tr!("使用 High 4:4:4 Predictive 压缩完整色度，需要双方安装带 libx264 的 FFmpeg 并通过检测。使用软件处理，CPU 和带宽开销高于 4:2:0。", "Compress full chroma with High 4:4:4 Predictive. Both peers need FFmpeg with libx264 and a successful capability check. Software processing uses more CPU and bandwidth than 4:2:0."),
            ),
            (
                VideoMode::Avc444,
                "AVC444v2",
                tr!("双 AVC  完整色度", "Dual AVC  Full chroma"),
                tr!("使用 RDP AVC444v2 色度布局，经两路 H.264 4:2:0 重建完整色度。需要双方安装带 libx264 的 FFmpeg。使用 RCRemote 传输封装，不是 RDP 协议连接。", "Reconstruct full chroma from two H.264 4:2:0 components using the RDP AVC444v2 layout. Requires FFmpeg with libx264 on both peers. Uses RCRemote transport, not an RDP connection."),
            ),
            (
                VideoMode::Desktop,
                tr!("自适应桌面差分", "Adaptive desktop delta"),
                tr!("按画质策略调整", "Quality profile"),
                tr!("按画质策略和可用带宽压缩变化区域，可请求 24 位真彩色。", "Compress changed regions according to the quality profile and available bandwidth, with optional 24-bit true color."),
            ),
            (
                VideoMode::Lossless,
                tr!("无损全 RGB", "Lossless full RGB"),
                tr!("无损 RGB", "Lossless RGB"),
                tr!("无损压缩变化区域的全 24 位 RGB，保留每个像素的色彩，不进行色度子采样。", "Compress changed regions losslessly in full 24-bit RGB, preserving per-pixel color without chroma subsampling."),
            ),
            (
                VideoMode::Raw,
                tr!("原始像素传输", "Raw pixel streaming"),
                tr!("未压缩 RGB", "Uncompressed RGB"),
                tr!("实验功能。通过直连无损传输未压缩的全 24 位 RGB，无色度子采样。带宽占用可能显著增加，仅本次连接生效。", "Experimental. Send full 24-bit RGB losslessly over a direct connection, without compression or chroma subsampling. This can use substantially more bandwidth and applies only to this connection."),
            ),
        ] {
            let delta = matches!(mode, VideoMode::Desktop | VideoMode::Lossless);
            if self.delta_menu_open && !delta {
                continue;
            }
            if !self.delta_menu_open && mode == VideoMode::Lossless {
                continue;
            }
            if !self.delta_menu_open && mode == VideoMode::Desktop {
                let delta = MenuRow {
                    icon: MenuIcon::Video,
                    detail: tr!("自适应  无损", "Adaptive  Lossless"),
                    submenu: true,
                    ..Default::default()
                };
                if delta.show(
                    ui,
                    tr!("差分压缩", "Delta compression"),
                    tr!("选择自适应桌面差分或无损全 RGB，并设置桌面差分的真彩色。", "Choose adaptive desktop delta or lossless full RGB, and configure true color for desktop delta."),
                    matches!(selected, Some(VideoMode::Desktop | VideoMode::Lossless)),
                    true,
                ).clicked() {
                    self.delta_menu_open = true;
                    return;
                }
                continue;
            }
            let handle = self.handle.as_ref().filter(|_| self.connected());
            let full_chroma_codec = match mode {
                VideoMode::H264444 => Some(rcremote::proto::VIDEO_CODEC_H264_444),
                VideoMode::Avc444 => Some(rcremote::proto::VIDEO_CODEC_AVC444),
                _ => None,
            };
            let unsupported_size = full_chroma_codec.is_some_and(|codec| {
                !self.screen_size.contains(&0) && !crate::full_chroma::supports_size(codec, self.screen_size)
            });
            let (enabled, hint) = match handle {
                Some(_) if unsupported_size => (false, tr!("当前画面尺寸超出全色度编码后端的支持范围。请先选择支持的分辨率。", "The current frame size exceeds the full-chroma backend's limits. Select a supported resolution first.")),
                None => (false, tr!("连接后检查编码支持。", "Connect to check codec support.")),
                Some(_) if mode == VideoMode::Raw && !direct => (
                    false,
                    tr!("原始像素传输需要直连。", "Raw pixel streaming requires a direct connection."),
                ),
                Some(handle) => match handle.mode_support(mode) {
                    (true, true) => (true, description),
                    (false, true) => (false, tr!("本机解码器当前不可用；被控端已通告编码支持。", "Local decoder unavailable. The remote host advertises encoder support.")),
                    (true, false) => (false, tr!("本机解码器可用；被控端尚未通告编码支持。", "Local decoder available. The remote host has not advertised encoder support.")),
                    (false, false) => (false, tr!("本机解码器当前不可用，被控端也尚未通告支持此编码。", "The local decoder is currently unavailable, and the remote host has not advertised this codec.")),
                },
            };
            let retry = enabled && handle.is_some_and(|h| h.video_mode_failed(mode));
            let detail = if retry { tr!("已回退  点击重试", "Retry codec") } else { detail };
            let backend_hint;
            let hint = if retry {
                tr!("上次使用此编码时发生错误。点击可在当前连接中重试，无需断开。", "This codec failed earlier. Click to retry without disconnecting.")
            } else if let Some(reason) = full_chroma_codec.and_then(crate::full_chroma::unavailable_reason) {
                backend_hint = format!("{hint}\n{reason}");
                backend_hint.as_str()
            } else { hint };
            let supported_hint;
            let hint = if enabled && !retry && matches!(mode, VideoMode::Hevc | VideoMode::Av1 | VideoMode::H264) {
                supported_hint = tr!(
                    format!("{hint}\n本机解码器可用；被控端已通告编码支持。"),
                    format!("{hint}\nLocal decoder available. The remote host advertises encoder support.")
                );
                &supported_hint
            } else {
                hint
            };
            let item = MenuRow { icon: MenuIcon::Video, detail, ..Default::default() };
            if item.show(ui, label, hint, selected == Some(mode), enabled).clicked() {
                if let Some(handle) = handle {
                    handle.select_video_mode_from_menu(mode);
                    if mode != VideoMode::Raw {
                        self.preferred_video_mode = mode;
                    }
                }
            }
        }
        if self.delta_menu_open {
            let true_color_enabled = self.connected()
                && self.handle.as_ref().is_some_and(ClientHandle::desktop_color_enabled)
                && (selected == Some(VideoMode::Desktop)
                    || (selected == Some(VideoMode::Auto)
                        && desktop_active
                        && self.presentation.last_frame.is_some()));
            if row(
                ui,
                if self.true_color { tr!("24 位真彩色  开", "24-bit true color  On") } else { tr!("24 位真彩色  关", "24-bit true color  Off") },
                tr!("自适应桌面差分下请求 24 位 RGB，实际色深受画质策略和可用带宽影响。自动模式回退到桌面差分时也可调整。无损全 RGB 始终保留完整色彩。", "Request 24-bit RGB for adaptive desktop delta. Actual color depth depends on the quality profile and available bandwidth. This also applies when Automatic falls back to desktop delta. Lossless full RGB always preserves full color."),
                self.true_color,
                true_color_enabled,
            ) {
                self.true_color = !self.true_color;
                self.tune();
            }
        }
    }

    fn bitrate_controls(&mut self, ui: &mut Ui, rates: Option<RelayRates<'_>>) {
        if self.route.is_none() {
            ui.label(tr!("正在确认连接线路", "Confirming the route…"));
            return;
        }
        if self.route != Some(TransportKind::Relay) {
            hint(
                ui.label(RichText::new(tr!("直连  不限码率", "Direct  Unlimited bitrate")).font(theme::Face::Bold.id(14))),
                tr!("此连接直接传输画面。实际码率取决于画面内容和网络。", "Actual bitrate on this direct connection depends on screen activity and network."),
            );
            return;
        }
        let rates = rates.unwrap_or_else(|| {
            if self.allocated_cap.is_some() {
                RelayRates::organization(None)
            } else {
                RelayRates {
                    presets: &rate::BITRATE_PRESETS_KBPS[1..],
                    unlimited: true,
                    custom_max: rate::BITRATE_MAX_KBPS,
                }
            }
        });
        let selected = self.bitrate_edit.map_or(self.bitrate, |(rate, _)| rate);
        let limit = preset_label(selected);
        hint(
            ui.label(
                RichText::new(tr!(format!("已选上限 {limit}"), format!("Selected limit {limit}")))
                    .font(theme::Face::Bold.id(14)),
            ),
            tr!("调整后自动生效。中继额度由组织服务分配，实际码率见远控数据面板。", "Changes apply automatically. The organization service allocates relay bandwidth. View live bitrate in the remote session data panel."),
        );
        if let Some(cap) = self.allocated_cap.filter(|&cap| cap > 0) {
            let limit = preset_label(cap);
            hint(
                ui.label(tr!(format!("本次中继额度 {limit}"), format!("Relay allocation {limit}"))),
                tr!("组织服务端为本次中继连接分配的码率上限。", "Bitrate allocated by the organization service for this relay session."),
            );
        }
        for &value in rates.presets.iter().filter(|&&value| value >= 10_000) {
            if row(
                ui,
                &preset_label(value),
                tr!("将中继画面的发送上限设为此值，实际可用码率还受中继额度限制。", "Set the send limit. The relay allocation also limits available bitrate."),
                selected == value,
                true,
            ) {
                self.set_bitrate(value);
            }
        }
        if rates.unlimited
            && row(ui, tr!("不限码率", "Unlimited bitrate"), tr!("取消本机设置的发送上限，本次中继额度仍然有效。", "Remove the local send limit. The relay allocation still applies."), selected == 0, true)
        {
            self.set_bitrate(0);
        }
        ui.separator();
        let min = f64::from(rate::BITRATE_MIN_KBPS) / 1000.0;
        let max_kbps = rates.custom_max.max(rate::BITRATE_MIN_KBPS);
        let max = f64::from(max_kbps) / 1000.0;
        let step = if max_kbps % 500 == 0 { 0.5 } else { 0.001 };
        let selected = self.bitrate_edit.map_or(self.bitrate, |(rate, _)| rate);
        let mut custom = if selected == 0 { max } else { (f64::from(selected) / 1000.0).clamp(min, max) };
        let custom_hint = tr!("拖动滑块或编辑数值，调整中继画面的发送上限。单位为兆比特每秒。", "Drag the slider or enter a send limit in Mbps.");
        hint(ui.label(RichText::new(tr!("自定义码率", "Custom bitrate")).strong()), custom_hint);
        let slider = ui.scope(|ui| {
            let palette = theme::palette();
            ui.style_mut().explanation_tooltips = false;
            ui.spacing_mut().slider_width = (ui.available_width() - 88.0).clamp(16.0, 140.0);
            ui.spacing_mut().slider_rail_height = 4.0;
            let visuals = ui.visuals_mut();
            visuals.selection.bg_fill = theme::color(palette.accent);
            visuals.widgets.inactive.bg_fill = theme::color(palette.chip);
            visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(2);
            let widget = egui::Slider::new(&mut custom, min..=max)
                .clamping(egui::SliderClamping::Edits)
                .step_by(step)
                .max_decimals(3)
                .suffix(" Mbps")
                .trailing_fill(true);
            hint(ui.add(widget), custom_hint)
        }).inner;
        if slider.changed() || (slider.dragged() && self.bitrate_edit.is_some()) {
            let value = ((custom * 1000.0).round() as u32).min(rates.custom_max);
            self.bitrate_edit = Some((value, Instant::now() + BITRATE_EDIT_DELAY));
            ui.ctx().request_repaint_after(BITRATE_EDIT_DELAY);
        }
        if slider.drag_stopped() || slider.lost_focus() {
            if let Some((value, _)) = self.bitrate_edit {
                self.set_bitrate(value);
            }
        }
        if self.handover.as_ref().is_some_and(|h| h.refresh_reservation) {
            self.handover_controls(ui);
        } else if self.reallocate && self.needs_reallocation() {
            let message = if self.handover.is_some() || self.switch_requested.is_some() {
                tr!("切换线路后自动更新中继额度", "Relay bandwidth updates after the route changes")
            } else {
                self.switch_unavailable.unwrap_or(tr!("正在更新中继额度", "Updating relay bandwidth…"))
            };
            ui.label(message);
        }
    }

    fn operation_controls(&mut self, ui: &mut Ui) {
        group_title(ui, tr!("输入与声音", "Input and audio"));
        let Some(handle) = &self.handle else { return };
        let clipboard_hint = if self.view_only {
            tr!("退出「仅观看」后可以同步剪贴板。", "Turn off view only to sync the clipboard.")
        } else {
            tr!("控制此画面时同步两端剪贴板。双方支持时可同步文本、图片和文件。", "Sync text, images, and files while controlling the remote display, when supported by both devices.")
        };
        if toggle(ui, tr!("同步剪贴板", "Sync clipboard"), tr!("文字、图片和文件", "Text, images and files"), clipboard_hint, self.clipboard, !self.view_only) {
            self.clipboard = !self.clipboard;
            handle.set_clipboard_sync(self.clipboard);
        }
        #[cfg(windows)]
        if toggle(ui, tr!("远端声音", "Remote audio"), "", tr!("在本机播放被控端的系统声音。", "Play the remote device's system audio here."), self.audio, true) {
            self.audio = !self.audio;
            handle.set_audio(self.audio);
        }
        if toggle(ui, tr!("仅观看", "View only"), tr!("禁用远程输入和文件传输", "Disable input and transfers"), tr!("只查看远端画面，同时停用远程键鼠、剪贴板同步和文件传输。", "View the screen with remote input, clipboard sync, and file transfers disabled."), self.view_only, true)
        {
            self.view_only = !self.view_only;
            #[cfg(windows)]
            self.gpu_video.synchronize(self.view_only && self.synchronized_video);
            handle.set_clipboard_sync(self.clipboard && !self.view_only);
            if self.view_only {
                handle.track_window_cursor(None);
                handle.cancel_files();
            }
        }
        group_title(ui, tr!("断开连接", "On disconnect"));
        if toggle(
            ui,
            tr!("锁定远端屏幕", "Lock remote screen"), "",
            tr!("与这台设备断开时，请求锁定它的系统桌面。", "Ask this device to lock its desktop when the session ends."),
            self.lock_after_disconnect,
            true,
        ) {
            self.lock_after_disconnect = !self.lock_after_disconnect;
            self.tune();
        }
    }

    #[cfg(windows)]
    fn can_present_directly(&self) -> bool {
        !self.window_view.scoped() && self.secure_desktop.is_none()
            && self.has_gpu_picture() && self.gpu_video.can_present_directly()
    }

    #[cfg(windows)]
    fn interpolation_fits(&self) -> bool {
        let [width, height] = self.size;
        (1..=3840).contains(&width) && (1..=2160).contains(&height)
    }

    #[cfg(windows)]
    fn upscale_fits(&self, ctx: &Context, area: egui::Rect) -> bool {
        let ppp = ctx.pixels_per_point();
        let screen = ctx.screen_rect().size() * ppp;
        let output = egui::epaint::ViewportInPixels::from_points(&area, ppp, [screen.x.round() as u32, screen.y.round() as u32]);
        let [width, height] = self.size;
        width > 0 && height > 0 && output.width_px > width as i32 && output.height_px > height as i32
            && output.width_px <= 3840 && output.height_px <= 2160
    }

    #[cfg(windows)]
    fn video_effects(&self, ctx: &Context, area: egui::Rect, native: bool) -> (bool, bool) {
        if !native || !self.gpu_video.effects_source() {
            return (false, false);
        }
        (self.interpolate_video && self.interpolation_fits(),
         self.upscale_video && self.upscale_fits(ctx, area))
    }

    #[cfg(windows)]
    fn presentation_controls(&mut self, ui: &mut Ui) {
        group_title(ui, tr!("本机画面增强", "Local video effects"));
        let shader = self.can_present_directly() && self.gpu_video.effects_source();
        let area = fitted_picture(ui.ctx().screen_rect(), self.size);
        let unavailable = if self.window_view.scoped() {
            tr!("仅支持完整桌面", "Full desktop only")
        } else {
            tr!("需要 GPU 硬件解码", "Hardware decoding required")
        };
        let motion = shader && self.interpolation_fits();
        let upscale = shader && self.upscale_fits(ui.ctx(), area);
        let motion_detail = if !shader { unavailable } else if !motion {
            tr!("输入最高 4K", "Up to 4K input")
        } else { tr!("低帧率时生成中间帧", "Generate frames at low FPS") };
        if toggle(ui, tr!("运动补帧", "Motion interpolation"), motion_detail,
            tr!("在主控端生成中间帧。帧率稳定且偏低时生效，可能增加少量延迟。", "Generate frames locally at steady low frame rates. This can add latency."),
            self.interpolate_video, motion) {
            self.interpolate_video = !self.interpolate_video;
        }
        let detail = if !shader { unavailable } else if !upscale {
            tr!("仅在放大时生效，最高 4K", "Enlarge video up to 4K")
        } else { tr!("放大低分辨率画面", "Upscale smaller video") };
        if toggle(ui, tr!("FSR 1 超分", "FSR 1 upscaling"), detail,
            tr!("使用 AMD FSR 1 放大到主控窗口大小。原尺寸显示时不处理。", "AMD FSR 1 upscales to the viewer size. Native-size video is unchanged."),
            self.upscale_video, upscale) {
            self.upscale_video = !self.upscale_video;
        }
        if self.view_only && toggle(ui, tr!("垂直同步", "VSync"), tr!("仅观看模式", "View only"),
            tr!("减少画面撕裂，可能增加一帧延迟。", "Reduce tearing at the cost of up to one frame of latency."),
            self.synchronized_video, self.can_present_directly()) {
            self.synchronized_video = !self.synchronized_video;
            self.gpu_video.synchronize(self.synchronized_video);
        }
        ui.add_space(6.0);
        if !shader {
            ui.label(tr!("灰色开关保留偏好。切换到支持硬件解码的完整桌面后自动应用。", "Dimmed switches retain your preference. Use a hardware-decoded desktop to apply effects."));
        } else {
            ui.label(tr!("关闭控制中心后生效。", "Effects resume when you close Controls."));
        }
    }

    #[cfg(not(windows))]
    fn presentation_controls(&self, ui: &mut Ui) {
        group_title(ui, tr!("本机画面增强", "Local video effects"));
        let hint = tr!("当前平台不支持手动切换", "Manual control unavailable");
        toggle(ui, tr!("运动补帧", "Motion interpolation"), hint, hint, false, false);
        toggle(ui, tr!("视频超分", "Video upscaling"), hint, hint, false, false);
    }

    fn file_controls(&mut self, ui: &mut Ui) {
        let Some(handle) = &self.handle else { return };
        let busy = handle.transferring();
        let enabled = !busy && !self.view_only && self.handover.is_none();
        let unavailable = if self.handover.is_some() {
            Some(tr!("线路切换完成后可传输文件。", "Wait for the route change to finish."))
        } else if self.view_only {
            Some(tr!("退出「仅观看」后可以传输文件。", "Turn off view only to transfer files."))
        } else if busy {
            Some(tr!("等待当前传输完成，或先取消当前传输。", "Wait for the current transfer to finish or cancel it first."))
        } else {
            None
        };
        group_title(ui, tr!("文件传输", "Transfer files"));
        if let Some(progress) = handle.download_progress() {
            ui.label(RichText::new(progress).strong().color(theme::color(theme::palette().ink)));
        } else if let Some((_, message)) = &self.file_notice {
            ui.label(message);
        } else if busy {
            ui.label(tr!("正在传输…", "Transferring…"));
        }
        if busy {
            if row(ui, tr!("取消传输", "Cancel transfer"), tr!("远程连接将保持。", "Keep the session connected."), false, true) {
                handle.cancel_files();
            }
        } else if let Some(reason) = unavailable {
            ui.label(reason);
        }
        #[cfg(windows)]
        {
            let send = MenuRow { icon: MenuIcon::Files, style: menu::RowStyle::Filled, ..Default::default() };
            if send.show(ui, tr!("发送文件", "Send files"), unavailable.unwrap_or(tr!("选择本机文件发送到远端桌面。", "Choose local files to send to the remote desktop.")), false, enabled).clicked() {
                self.pick_files_requested = Some(handle.session);
            }
        }
        let folder = MenuRow { icon: MenuIcon::Files, style: menu::RowStyle::Outlined, ..Default::default() };
        if folder.show(ui, tr!("打开接收文件夹", "Open received files"), tr!("查看本机收到的文件。", "Show files received on this computer."), false, true).clicked() {
            if let Err(error) = super::open_folder(&crate::paths::direct_dir()) {
                self.file_notice = Some((Instant::now(), tr!(format!("无法打开接收文件夹  {error}"), format!("Could not open folder  {error}"))));
            }
        }
        if !self.view_only {
            ui.add_space(4.0);
            #[cfg(windows)]
            if crate::server::input_elevation::current_process_elevation() == Ok(true) {
                ui.label(tr!("管理员窗口请用“发送文件”，拖放可能受限。", "Use Send files in elevated windows. Drag and drop may be blocked."));
            } else {
                ui.label(tr!("拖入文件即可发送到远端桌面。", "Drop files here to send them to the remote desktop."));
            }
            #[cfg(not(windows))]
            ui.label(tr!("拖入文件即可发送到远端桌面。", "Drop files here to send them to the remote desktop."));
            #[cfg(windows)]
            if self.clipboard {
                ui.label(tr!("也可在一端复制文件，在另一端粘贴。", "You can also copy files on one device and paste on the other."));
            } else {
                ui.label(tr!("如需复制粘贴，请在会话控制中开启同步剪贴板。", "Enable clipboard sync in Session to copy and paste."));
            }
            ui.add_space(6.0);
            ui.collapsing(tr!("远端共享目录", "Remote shared folder"), |ui| {
                if row(ui, tr!("刷新文件列表", "Refresh files"), "", false, enabled) {
                    handle.query_shared_files();
                }
                if let Some(files) = &self.files {
                    for (name, size) in files {
                        let help = unavailable.unwrap_or(tr!("将这个文件下载到本机桌面。", "Download this file to the local desktop."));
                        let hint = tr!(format!("{help}\n{name}（{size} 字节）"), format!("{help}\n{name} ({size} bytes)"));
                        if ui
                            .push_id(name, |ui| row(ui, &tr!(format!("下载 {name}  {size} B"), format!("Download {name}  {size} B")), &hint, false, enabled))
                            .inner
                            && handle.download_file(name.clone())
                        {
                            self.status.clear();
                        }
                    }
                }
            });
        }
    }

    fn draw_overlay(&self, ctx: &Context) {
        let viewport = ctx.screen_rect();
        let palette = theme::palette();
        let ink = theme::color(palette.ink);
        let secondary = menu::secondary_ink(palette);
        // Fit the full relay table beside the viewport edges at small sizes.
        let compact = viewport.width() <= 500.0 || viewport.height() <= 380.0;
        let rows = SessionStats {
            route: self.route.unwrap_or(TransportKind::Direct),
            peer: self.peer.as_ref(),
            size: (self.size[0], self.size[1]),
            screen_size: (self.screen_size[0], self.screen_size[1]),
            fps: self.fps,
            kbps: self.kbps,
            rtt: self.rtt,
            host_timings: self.host_timings,
            quic_read_us: self.quic_read_us,
            decode_us: self.decode_us,
            texture_prepare_us: self.presentation.average_prepare_us(),
            target_fps: self.goal,
            bitrate_cap: self.bitrate,
            allocated_bitrate_cap: self.allocated_cap,
            effective_bitrate_cap: self.effective_cap,
            monitor: self.monitor,
            monitors: self.monitors,
            true_color: self.actual_true_color,
            codec: self.actual_codec,
            view_only: self.view_only,
            clipboard: self.clipboard,
        }.rows();
        #[cfg(windows)]
        let rows = {
            let mut rows = rows;
            let value = match self.gpu_video.rates() {
                Some((total, generated)) => format!("{total:.1} / {generated:.1} FPS"),
                None if !self.can_present_directly() => tr!("合成显示  无补帧", "Composited  no interpolation").into(),
                None => tr!("等待直呈数据", "Awaiting direct video").into(),
            };
            rows.insert(1, (tr!("提交 / 其中补帧", "Presented / generated"), value));
            rows
        };
        // Paint between the video and the controls without registering any hit targets.
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Middle, self.id.0.with("session-parameters")));
        let style = ctx.style();
        let mut font = egui::FontSelection::Default.resolve(&style);
        if compact {
            font = egui::TextStyle::Body.resolve(&style);
            font.size = font.size.min(11.0);
        }
        let inset = egui::Vec2::splat(12.0);
        let padding = egui::Vec2::splat(10.0);
        let gap = if compact { egui::vec2(8.0, 2.0) } else { egui::vec2(12.0, 3.0) };
        let max_width = (viewport.width() - 2.0 * (inset.x + padding.x)).max(gap.x + 2.0);
        let label_limit = (max_width - gap.x) / 2.0;
        let labels: Vec<_> = rows.iter().map(|(label, _)| {
            painter.layout((*label).into(), font.clone(), secondary, label_limit)
        }).collect();
        let label_width = labels.iter().map(|label| label.size().x).fold(0.0, f32::max);
        let value_offset = label_width + gap.x;
        let min_row_height: f32 = if compact { 0.0 } else { 18.0 };
        let cells: Vec<_> = labels.into_iter().zip(rows).map(|(label, (_, value))| {
            let value = painter.layout(value, font.clone(), ink, (max_width - value_offset).max(1.0));
            let height = min_row_height.max(label.size().y).max(value.size().y);
            (label, value, height)
        }).collect();
        let mut width = value_offset + cells.iter().map(|(_, value, _)| value.size().x).fold(0.0, f32::max);
        let mut height = cells.iter().map(|(_, _, height)| height).sum::<f32>()
            + gap.y * cells.len().saturating_sub(1) as f32;
        let notice = (self.limited && self.route == Some(TransportKind::Relay)).then(|| {
            let color = theme::color(palette.trace);
            painter.layout(tr!("码率受限", "Bitrate limited").into(), font, color, max_width)
        });
        let notice_y = height + style.spacing.item_spacing.y;
        if let Some(notice) = &notice {
            width = width.max(notice.size().x);
            height = notice_y + notice.size().y;
        }

        let size = egui::vec2(width, height) + 2.0 * padding;
        let rect = egui::Rect::from_min_size((viewport.max - inset - size).max(viewport.min), size);
        #[cfg(windows)]
        {
            let ppp = ctx.pixels_per_point();
            self.gpu_video.stats_corner(Some([(rect.min.x * ppp).floor() as i32, (rect.min.y * ppp).floor() as i32]));
            if self.can_present_directly() {
                painter.rect_filled(egui::Rect::from_min_max(rect.min, viewport.max), 0.0, Color32::from_rgb(17, 19, 23));
            }
        }
        painter.rect(rect, 16, theme::color(palette.panel), (1.0_f32, theme::color(palette.rule)), egui::StrokeKind::Inside);
        let origin = rect.min + padding;
        let mut y = origin.y;
        for (label, value, height) in cells {
            let label_y = y + (height - label.size().y) / 2.0;
            let value_y = y + (height - value.size().y) / 2.0;
            painter.galley(egui::pos2(origin.x, label_y), label, secondary);
            painter.galley(egui::pos2(origin.x + value_offset, value_y), value, ink);
            y += height + gap.y;
        }
        if let Some(notice) = notice {
            painter.galley(origin + egui::vec2(0.0, notice_y), notice, ink);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.native_viewport.store(false, Ordering::Release);
        self.detach();
    }
}

fn track_menu_navigation(ctx: &Context) {
    let keyboard = ctx.input(|i| {
        i.events.iter().rev().find_map(|event| match event {
            egui::Event::Key { pressed: true, .. } | egui::Event::AccessKitActionRequest(_) => Some(true),
            egui::Event::PointerMoved(_) | egui::Event::PointerButton { .. } | egui::Event::Touch { .. } => {
                Some(false)
            }
            _ => None,
        })
    });
    if let Some(keyboard) = keyboard {
        let id = ctx.viewport_id().0.with("menu-keyboard");
        ctx.data_mut(|data| data.insert_temp(id, keyboard));
    }
}

fn using_menu_keyboard(ctx: &Context) -> bool {
    let id = ctx.viewport_id().0.with("menu-keyboard");
    ctx.data(|data| data.get_temp(id).unwrap_or(false))
}

/// Use egui's tooltip timing and popup frame, but only paint it. A tooltip
/// Area over the next menu row would otherwise receive its first pointer press.
fn hint(response: egui::Response, message: &str) -> egui::Response {
    let ctx = &response.ctx;
    let style = ctx.style();
    if using_menu_keyboard(ctx) {
        if !response.has_focus() || !response.interact_rect.is_positive() {
            return response;
        }
    } else {
        if !response.contains_pointer() {
            return response;
        }
        let input = ctx.input(|i| {
            let hit = i.pointer.hover_pos().is_some_and(|p| response.interact_rect.contains(p));
            (hit && !i.pointer.any_down() && !i.any_touches())
                .then_some((i.time, i.pointer.time_since_last_click().min(i.time_since_last_scroll())))
        });
        let Some((now, since_input)) = input else { return response };
        let pass = ctx.cumulative_pass_nr();
        let key = ctx.viewport_id().0.with("session-help-hover");
        let entered = ctx.data_mut(|d| {
            let entry = d.get_temp_mut_or_insert_with(key, || (response.id, pass, now));
            if entry.0 != response.id || pass.saturating_sub(entry.1) > 1 {
                *entry = (response.id, pass, now);
            }
            entry.1 = pass;
            entry.2
        });
        let age = since_input.min((now - entered) as f32);
        if age < style.interaction.tooltip_delay {
            ctx.request_repaint_after_secs(style.interaction.tooltip_delay - age);
            return response;
        }
    }
    let screen = ctx.screen_rect().shrink(4.0);
    let palette = theme::palette();
    let frame = egui::Frame::popup(&style)
        .fill(theme::color(palette.panel))
        .stroke(egui::Stroke::new(1.0_f32, theme::color(palette.rule)))
        .corner_radius(12);
    let pad = egui::vec2(10.0, 8.0);
    let painter =
        ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, ctx.viewport_id().0.with("session-help")));
    let ink = theme::color(palette.ink);
    let width = style.spacing.tooltip_width.min(screen.width() - 2.0 * pad.x).max(1.0);
    let text = painter.layout(message.to_owned(), theme::Face::Body.id(14), ink, width);
    let size = text.size() + 2.0 * pad;
    let panel = egui::AreaState::load(ctx, response.layer_id.id).map_or(response.rect, |area| area.rect());
    let x =
        if panel.right() + 6.0 + size.x <= screen.right() { panel.right() + 6.0 } else { response.rect.left() };
    let y = if x > response.rect.right() {
        response.rect.top()
    } else if panel.bottom() + 6.0 + size.y <= screen.bottom() {
        panel.bottom() + 6.0
    } else if response.rect.bottom() + 6.0 + size.y <= screen.bottom() {
        response.rect.bottom() + 6.0
    } else {
        response.rect.top() - 6.0 - size.y
    };
    let origin = egui::pos2(x, y).clamp(screen.min, (screen.max - size).max(screen.min));
    let rect = egui::Rect::from_min_size(origin + pad, text.size());
    painter.add(frame.inner_margin(egui::Margin::symmetric(10, 8)).paint(rect));
    painter.galley(rect.min, text, ink);
    response
}

fn fitted_picture(available: egui::Rect, size: [u32; 2]) -> egui::Rect {
    let [width, height] = size.map(|value| value.max(1) as f32);
    let scale = (available.width() / width).min(available.height() / height);
    egui::Rect::from_center_size(available.center(), egui::vec2(width, height) * scale)
}

fn group_title(ui: &mut Ui, title: &str) {
    ui.add_space(3.0);
    ui.label(RichText::new(title).size(15.0).strong().color(theme::color(theme::palette().ink)));
    ui.add_space(3.0);
}

fn toggle(ui: &mut Ui, label: &str, detail: &str, hint: &str, on: bool, enabled: bool) -> bool {
    MenuRow {
        style: menu::RowStyle::Switch,
        detail,
        height: if detail.is_empty() { 42.0 } else { 56.0 },
        ..Default::default()
    }.show(ui, label, hint, on, enabled).clicked()
}

fn row(ui: &mut Ui, label: &str, message: &str, selected: bool, enabled: bool) -> bool {
    MenuRow::default().show(ui, label, message, selected, enabled).clicked()
}

#[derive(Default)]
struct PresentationStats {
    since: Option<Instant>,
    wait: Timing,
    prepare: Timing,
    frame_gap: Timing,
    upload_bytes: u64,
    unchanged: u64,
    last_frame: Option<(u64, u32, Instant)>,
    latest_prepare: Option<(Instant, u64)>,
}

impl PresentationStats {
    fn record(&mut self, frame: &FrameInfo, start: Instant, upload_bytes: usize) {
        if self.last_frame.is_some_and(|(session, epoch, _)| (session, epoch) != (frame.session, frame.epoch)) {
            *self = Self::default();
        }
        let since = *self.since.get_or_insert(start);
        self.wait.record(start.saturating_duration_since(frame.ready_at));
        self.upload_bytes += upload_bytes as u64;
        #[cfg(windows)]
        let is_gpu = frame.gpu_texture.is_some();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let is_gpu = frame.gpu_surface.is_some();
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        let is_gpu = false;
        self.unchanged += u64::from(!is_gpu && upload_bytes == 0);
        let prepared = Instant::now();
        self.prepare.record(prepared - start);
        if let Some((_, _, previous)) = self.last_frame.replace((frame.session, frame.epoch, prepared)) {
            self.frame_gap.record(prepared - previous);
        }
        self.latest_prepare = self.prepare.average_us().map(|us| (prepared, us));
        let elapsed = prepared - since;
        if elapsed >= PRESENTATION_WINDOW {
            let fps = self.prepare.count() as f64 / elapsed.as_secs_f64();
            // Keep upload activity distinct from frames merely prepared by the UI.
            rcremote::info!("video_render video_session=0x{:08x} epoch={} frame_id={} frames={} gpu={} bytes={} ready={} fps={fps:.1}",
                frame.session as u32, frame.epoch, frame.frame_id, self.prepare.count(),
                u8::from(is_gpu), self.upload_bytes, self.prepare.count().saturating_sub(self.unchanged));
            rcremote::info!(
                "[client:{:016x}] render window_ms={} frame={} submitted={} fps={fps:.1} upload_bytes={} unchanged={} ready_to_prepare_ms={} texture_prepare_ms={} submit_gap_ms={} submit_gap_p90_p99_ms={} ready_p90_p99_ms={} prepare_p90_p99_ms={}",
                frame.session, elapsed.as_millis(), frame.frame_id, self.prepare.count(), self.upload_bytes, self.unchanged, self.wait, self.prepare,
                self.frame_gap, self.frame_gap.tails(), self.wait.tails(), self.prepare.tails(),
            );
            *self = Self { latest_prepare: self.latest_prepare, last_frame: self.last_frame, ..Self::default() };
        }
    }

    fn average_prepare_us(&self) -> Option<u64> {
        let (prepared, us) = self.latest_prepare?;
        (prepared.elapsed() < PRESENTATION_WINDOW).then_some(us)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use egui::{accesskit, Event, FullOutput, Pos2, RawInput, Rect};
    use rcremote::hub::{RelayLoad, RelayNode};

    #[test]
    fn input_warning_preserves_transfer_receipt_and_disconnect_clears_it() {
        let mut session = Session::new(1, "Remote".into());
        let (tx, rx) = std::sync::mpsc::channel();
        session.events = Some(rx);
        session.file_notice = Some((Instant::now(), "receipt".into()));
        tx.send(NetEvent::Error(crate::client::INPUT_REJECTED.into())).unwrap();
        session.poll();
        assert!(session.control_notice.take().is_some());
        tx.send(NetEvent::Error(crate::client::INPUT_ELEVATION_MISMATCH.into())).unwrap();
        session.poll();
        assert!(session.control_notice.is_some());
        assert_eq!(session.file_notice.as_ref().unwrap().1, "receipt");
        session.detach();
        assert!(session.control_notice.is_none());
    }

    #[test]
    fn code_reconnect_requires_login_screen_and_same_device() {
        let mut session = Session::new(1, "Remote".into());
        session.remember_code_destination("127.0.0.1:9000".into(), "token".into());
        session.opened = true;
        session.authenticated_device = Some([7; 32]);
        let (tx, rx) = std::sync::mpsc::channel();
        session.events = Some(rx);
        tx.send(NetEvent::SecureDesktop(2)).unwrap();
        tx.send(NetEvent::DesktopAvailable(true)).unwrap();
        tx.send(NetEvent::Disconnected("handover".into())).unwrap();
        assert!(matches!(session.poll(), Some(Lifecycle::Disconnected)));
        assert!(session.schedule_code_retry());
        let (tx, rx) = std::sync::mpsc::channel();
        session.events = Some(rx);
        tx.send(NetEvent::DeviceIdentified([8; 32])).unwrap();
        assert!(matches!(session.poll(), Some(Lifecycle::Failed(_))));
        assert!(!session.schedule_code_retry());

        let mut ordinary = Session::new(2, "Remote".into());
        ordinary.remember_code_destination("127.0.0.1:9000".into(), "token".into());
        assert!(!ordinary.schedule_code_retry());

        let mut unidentified = Session::new(3, "Remote".into());
        unidentified.remember_code_destination("127.0.0.1:9000".into(), "token".into());
        let (tx, rx) = std::sync::mpsc::channel();
        unidentified.events = Some(rx);
        tx.send(NetEvent::SecureDesktop(2)).unwrap();
        tx.send(NetEvent::Disconnected("handover".into())).unwrap();
        assert!(matches!(unidentified.poll(), Some(Lifecycle::Disconnected)));
        assert!(!unidentified.schedule_code_retry());
    }

    fn frame(ctx: &Context, time: f64, events: Vec<Event>, draw: impl FnMut(&Context)) -> FullOutput {
        ctx.run(
            RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(450.0, 320.0))),
                events,
                ..Default::default()
            },
            draw,
        )
    }

    #[test]
    fn session_draw_uses_a_newer_frame_that_arrived_after_the_root_polled() {
        let mut session = Session::new(4, "pc".into());
        let (tx, rx) = std::sync::mpsc::channel();
        session.events = Some(rx);
        let video_frame = |frame_id, red| {
            Arc::new(FrameInfo {
                #[cfg(windows)]
                gpu_texture: None,
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                gpu_surface: None,
                width: 1,
                height: 1,
                stride: 4,
                data: Arc::new(vec![0, 0, red, 255]),
                monitor: 0,
                true_color: true,
                hardware_video: false, codec_label: "desktop",
                session: 1,
                epoch: 1,
                frame_id,
                tiles: Vec::new(),
                damage: Default::default(),
                ready_at: Instant::now(),
            })
        };
        let latest = LatestFrame::default();
        latest.lock().unwrap().replace(video_frame(1, 42));
        tx.send(NetEvent::Frame(latest.clone())).unwrap();
        assert!(session.poll().is_none());
        assert!(latest.lock().unwrap().replace(video_frame(2, 99)).is_some());
        let ctx = Context::default();
        let rendered = frame(&ctx, 0.0, vec![], |ctx| {
            session.draw_viewport(ctx, egui::ViewportClass::Embedded, false);
        });
        let texture = session.texture.handle.as_ref().unwrap().id();
        let (_, delta) = rendered
            .textures_delta
            .set
            .iter()
            .find(|(id, _)| *id == texture)
            .unwrap();
        let egui::ImageData::Color(image) = &delta.image else {
            panic!("the session texture should contain the current frame pixels");
        };
        assert_eq!(image.pixels, [Color32::from_rgb(99, 0, 0)]);
        assert!(latest.lock().unwrap().is_none());
    }

    #[test]
    fn incomplete_frame_keeps_the_last_presented_picture() {
        let mut session = Session::new(4, "pc".into());
        let ctx = Context::default();
        let mut valid = synthetic_frame(1, 2, 0, 1, 42);
        let padded = Arc::get_mut(&mut valid).unwrap();
        padded.stride = 8;
        padded.data = Arc::new(vec![42; 16]);
        let _ = frame(&ctx, 0.0, vec![], |ctx| session.present(ctx, &valid));
        let texture = session.texture.handle.as_ref().unwrap().id();

        for (width, height, stride, bytes) in [(2, 2, 8, 15), (2, 2, 4, 16), (0, 2, 4, 8), (1, 2, usize::MAX, 8)] {
            let mut invalid = synthetic_frame(1, 1, 1, 1, 99);
            let pixels = Arc::get_mut(&mut invalid).unwrap();
            pixels.width = width;
            pixels.height = height;
            pixels.stride = stride;
            pixels.data = Arc::new(vec![0; bytes]);
            session.present(&ctx, &invalid);
            assert_eq!(session.size, [1, 2]);
            assert_eq!(session.monitor, 0);
            assert_eq!(session.texture.handle.as_ref().unwrap().id(), texture);
        }
    }

    fn visible_text(output: &FullOutput, label: &str) -> Option<Rect> {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == label => {
                let rect = shape.clip_rect.intersect(text.visual_bounding_rect());
                rect.is_positive().then_some(rect)
            }
            _ => None,
        })
    }

    fn synthetic_frame(width: u32, height: u32, monitor: u8, epoch: u32, red: u8) -> Arc<FrameInfo> {
        Arc::new(FrameInfo {
            #[cfg(windows)]
            gpu_texture: None,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            gpu_surface: None,
            width, height, stride: width as usize * 4,
            data: Arc::new([0, 0, red, 255].repeat((width * height) as usize)),
            monitor, true_color: true, hardware_video: false, codec_label: "desktop", session: 1, epoch,
            frame_id: u32::from(red), tiles: Vec::new(), damage: Default::default(), ready_at: Instant::now(),
        })
    }

    fn queue_frame(events: &std::sync::mpsc::Sender<NetEvent>, frame: Arc<FrameInfo>) -> LatestFrame {
        let latest = LatestFrame::default();
        latest.lock().unwrap().replace(frame);
        events.send(NetEvent::Frame(latest.clone())).unwrap();
        latest
    }

    #[test]
    fn deferred_frames_wake_one_viewport_and_close_preempts_presentation() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        ctx.set_embed_viewports(false);
        let (wake, wakes) = std::sync::mpsc::channel();
        let connect = |index| {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut session = Session::new(index, format!("Viewer {index}"));
            session.events = Some(rx);
            session.opened = true;
            let target = wake.clone();
            let notify = session.frame_wake_with(move |id| target.send(id).unwrap());
            let id = session.id;
            (SessionWindow::from_state(session), id, tx, notify)
        };
        let (a, a_id, a_events, a_notify) = connect(1);
        let (b, b_id, b_events, b_notify) = connect(2);
        a_notify();
        assert_eq!(wakes.try_recv().unwrap(), ViewportId::ROOT);
        let root = frame(&ctx, 0.0, vec![], |ctx| {
            a.show(ctx, false);
            b.show(ctx, false);
        });
        assert!(a.lock().texture.handle.is_none());
        assert!(b.lock().texture.handle.is_none());

        let render = |id, close| {
            let mut input = RawInput { viewport_id: id, ..Default::default() };
            let info = input.viewports.entry(id).or_default();
            info.parent = Some(ViewportId::ROOT);
            if close {
                info.events.push(egui::ViewportEvent::Close);
            }
            let callback = root.viewport_output[&id].viewport_ui_cb.as_ref().unwrap();
            ctx.run(input, |ctx| callback(ctx))
        };
        render(a_id, false);
        render(b_id, false);
        let b_frame = queue_frame(&b_events, synthetic_frame(1, 1, 0, 1, 15));
        let a_frame = queue_frame(&a_events, synthetic_frame(1, 1, 0, 1, 42));
        a_notify();
        assert_eq!(wakes.try_iter().collect::<Vec<_>>(), [a_id]);
        a.lock().focus_requested = true;
        let output = render(a_id, false);
        assert!(output.viewport_output[&a_id].commands.iter().any(|cmd| matches!(cmd, egui::ViewportCommand::Focus)));
        assert!(a_frame.lock().unwrap().is_none());
        assert!(a.lock().texture.handle.is_some());
        assert!(b_frame.lock().unwrap().is_some());
        assert!(b.lock().texture.handle.is_none());

        b_notify();
        assert_eq!(wakes.try_iter().collect::<Vec<_>>(), [b_id]);
        render(b_id, true);
        assert!(b.lock().closed);
        assert!(b_frame.lock().unwrap().is_some());
        assert!(b.lock().texture.handle.is_none());
    }

    // An empty address list gives the fixture a real handle without opening a socket.
    fn synthetic_candidate(id: &str) -> (Candidate, std::sync::mpsc::Sender<NetEvent>) {
        let mut candidate = Candidate::start(Dial {
            id: id.into(), path: Path::Direct { addresses: vec![] }, peer_key: [0; 32], bitrate_kbps: 0,
        }, String::new(), Arc::new(|| {}));
        let (events, rx) = std::sync::mpsc::channel();
        candidate.events = rx;
        (candidate, events)
    }

    fn synthetic_handover() -> (Session, Agent, std::sync::mpsc::Sender<NetEvent>, std::sync::mpsc::Sender<NetEvent>) {
        let mut session = Session::new(3, "Viewer".into());
        let (old, old_events) = synthetic_candidate("old");
        session.attach_dial(old, 30_000);
        session.on_connected(TransportKind::Relay, PeerInfo::local(rcremote::quic::VERSION));
        let mut hub = Agent::isolated();
        hub.state.online = true;
        hub.supports_route_switch = true;
        session.update_switch_availability(&hub);
        session.begin_switch(ConnectionMethod::Direct.into()).unwrap();
        let (candidate, events) = synthetic_candidate("candidate");
        session.handover.as_mut().unwrap().candidate = Some(candidate);
        events.send(NetEvent::Connected(TransportKind::Direct, PeerInfo::local(rcremote::quic::VERSION))).unwrap();
        (session, hub, old_events, events)
    }

    #[test]
    fn handover_waits_for_current_picture_and_never_presents_queued_old_line_frames() {
        let (mut session, hub, old, candidate) = synthetic_handover();
        let ctx = Context::default();
        let old_handle = session.handle.as_ref().unwrap().session;
        assert!(!session.update_handover(&hub, "viewer"));
        assert_eq!(session.handle.as_ref().unwrap().session, old_handle);

        old.send(NetEvent::ScreenInfo { w: 2, h: 2, monitor: 0, monitors: 1 }).unwrap();
        queue_frame(&old, synthetic_frame(2, 2, 0, 1, 31));
        assert!(session.poll().is_none());
        session.present_pending_frame(&ctx);
        let original_texture = session.texture.handle.as_ref().unwrap().id();
        let old_slot = queue_frame(&old, synthetic_frame(2, 2, 0, 1, 63));
        assert!(session.poll().is_none());

        candidate.send(NetEvent::ScreenInfo { w: 2, h: 2, monitor: 0, monitors: 1 }).unwrap();
        queue_frame(&candidate, synthetic_frame(2, 2, 0, 1, 92));
        candidate.send(NetEvent::ScreenInfo { w: 3, h: 2, monitor: 0, monitors: 1 }).unwrap();
        let stale = queue_frame(&candidate, synthetic_frame(2, 2, 0, 1, 94));
        assert!(!session.update_handover(&hub, "viewer"));
        assert!(stale.lock().unwrap().is_none());
        assert_eq!(session.route_id.as_deref(), Some("old"));

        let latest = queue_frame(&candidate, synthetic_frame(3, 2, 0, 2, 111));
        // Replacement in the same slot must win over the picture used to qualify the route.
        old.send(NetEvent::Disconnected("retired".into())).unwrap();
        assert!(session.update_handover(&hub, "viewer"));
        assert_eq!(session.route_id.as_deref(), Some("candidate"));
        assert!(session.poll().is_none());
        latest.lock().unwrap().replace(synthetic_frame(3, 2, 0, 2, 117));
        session.present_pending_frame(&ctx);
        assert_eq!(session.texture.handle.as_ref().unwrap().id(), original_texture);
        assert!(old_slot.lock().unwrap().is_some());
        assert!(latest.lock().unwrap().is_none());
        assert_eq!(session.size, [3, 2]);
        let deltas = ctx.tex_manager().write().take_delta();
        let (_, delta) = deltas.set.last().unwrap();
        let egui::ImageData::Color(image) = &delta.image else { panic!("expected video pixels") };
        assert_eq!(image.pixels, [Color32::from_rgb(117, 0, 0); 6]);
    }

    #[test]
    fn handover_timeout_and_queued_candidate_failure_leave_the_old_slot_usable() {
        for timeout in [true, false] {
            let (mut session, hub, old, candidate) = synthetic_handover();
            assert!(!session.update_handover(&hub, "viewer"));
            let old_slot = queue_frame(&old, synthetic_frame(2, 2, 0, 1, 51));
            assert!(session.poll().is_none());
            if timeout {
                session.handover.as_mut().unwrap().candidate.as_mut().unwrap().video.deadline = Some(Instant::now());
            } else {
                candidate.send(NetEvent::ScreenInfo { w: 3, h: 2, monitor: 0, monitors: 1 }).unwrap();
                queue_frame(&candidate, synthetic_frame(3, 2, 0, 2, 112));
                candidate.send(NetEvent::Disconnected("candidate failed".into())).unwrap();
            }
            assert!(!session.update_handover(&hub, "viewer"));
            assert!(session.handover.as_ref().unwrap().candidate.is_none());
            assert_eq!(session.route_id.as_deref(), Some("old"));
            assert!(candidate.send(NetEvent::DesktopAvailable(true)).is_err());
            let ctx = Context::default();
            session.present_pending_frame(&ctx);
            assert!(old_slot.lock().unwrap().is_none());
            assert_eq!(session.size, [2, 2]);
        }
    }

    #[test]
    fn controls_keep_file_actions_and_video_effects_separate() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let (mut session, _peer, _relay) = live_relay_session();
        let mut draw = |section, time| {
            session.menu = Some(section);
            ctx.run(RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(628.0, 570.0))),
                time: Some(time), ..Default::default()
            }, |ctx| { session.draw(ctx, None); })
        };
        draw(Section::Controls, 0.0);
        let controls = draw(Section::Controls, 0.1);
        assert!(visible_text(&controls, "同步剪贴板").is_some());
        assert!(visible_text(&controls, "运动补帧").is_none());
        let files = draw(Section::Files, 0.2);
        assert!(visible_text(&files, "打开接收文件夹").is_some());
        #[cfg(windows)]
        assert!(visible_text(&files, "发送文件").is_some());
        assert!(visible_text(&files, "同步剪贴板").is_none());
        let effects = draw(Section::Effects, 0.3);
        assert!(visible_text(&effects, "运动补帧").is_some());
        assert!(visible_text(&effects, "仅观看").is_none());
    }

    #[test]
    fn menu_navigation_fits_short_and_center_docked_windows() {
        for language in [crate::locale::Language::Chinese, crate::locale::Language::English] {
            crate::locale::with_language(language, || {
                for (w, h, center_dock) in [
                    (450.0, 320.0, false),
                    (450.0, 320.0, true),
                    (800.0, 540.0, true),
                    (1280.0, 720.0, true),
                ] {
                    let ctx = Context::default();
                    theme::load_fonts(&ctx);
                    let mut session = Session::new(1, "test".into());
                    session.menu = Some(Section::Display);
                    session.dock_position = center_dock.then(|| egui::pos2(w * 0.5, h * 0.5));
                    let bounds = Rect::from_min_size(Pos2::ZERO, egui::vec2(w, h));
                    let mut draw = || {
                        ctx.run(RawInput { screen_rect: Some(bounds), ..Default::default() }, |ctx| {
                            session.draw(ctx, None);
                        })
                    };
                    draw();
                    let output = draw();
                    for (_, label, _) in Section::menu() {
                        assert!(output.shapes.iter().any(|shape| match &shape.shape {
                            egui::Shape::Text(text) => text.galley.text() == label
                                && !text.galley.elided
                                && shape.clip_rect.intersect(bounds).contains_rect(text.visual_bounding_rect()),
                            _ => false,
                        }), "{w}x{h}: missing or clipped {label}");
                    }
                }
            });
        }
    }

    #[test]
    fn only_normal_desktop_can_supply_a_consent_transition() {
        let ctx = Context::default();
        let mut session = Session::new(1, "test".into());
        let (events, rx) = std::sync::mpsc::channel();
        session.events = Some(rx);
        session.screen_size = [2, 2];
        queue_frame(&events, synthetic_frame(2, 2, 0, 1, 33));
        session.poll();
        session.present_pending_frame(&ctx);
        events.send(NetEvent::DesktopAvailable(false)).unwrap();
        session.poll();
        assert!(session.texture.handle.is_none());
        let draw = |session: &mut Session| frame(&ctx, 0.0, vec![], |ctx| { session.draw(ctx, None); });
        assert!(visible_text(&draw(&mut session), "正在切换桌面").is_some());
        events.send(NetEvent::SecureDesktop(2)).unwrap();
        session.poll();
        assert!(visible_text(&draw(&mut session), "正在切换桌面").is_none());
    }

    #[test]
    fn update_freeze_survives_disconnect_and_cancel_releases_snapshot() {
        let ctx = Context::default();
        let mut session = Session::new(1, "test".into());
        let (events, rx) = std::sync::mpsc::channel();
        session.events = Some(rx);
        session.route = Some(TransportKind::Direct);
        session.screen_size = [2, 2];
        queue_frame(&events, synthetic_frame(2, 2, 0, 1, 33));
        session.poll();
        session.present_pending_frame(&ctx);
        events.send(NetEvent::HostUpdating(true)).unwrap();
        session.poll();
        assert!(session.updating());
        let output = frame(&ctx, 0.0, vec![], |ctx| { session.draw(ctx, None); });
        assert!(visible_text(&output, "被控端正在更新").is_some());
        events.send(NetEvent::HostUpdating(false)).unwrap();
        session.poll();
        assert!(!session.updating());
        events.send(NetEvent::HostUpdating(true)).unwrap();
        events.send(NetEvent::Disconnected("restart".into())).unwrap();
        assert!(matches!(session.poll(), Some(Lifecycle::Disconnected)));
        assert!(session.updating());
        assert!(!session.connected());
    }

    #[test]
    fn same_size_desktop_transition_drops_the_previous_texture() {
        let mut session = Session::new(1, "Viewer".into());
        let (events, rx) = std::sync::mpsc::channel();
        session.events = Some(rx);
        let ctx = Context::default();
        session.screen_size = [2, 2];
        session.present(&ctx, &synthetic_frame(2, 2, 0, 2, 57));
        let previous = session.texture.handle.as_ref().unwrap().id();
        events.send(NetEvent::SecureDesktop(0)).unwrap();
        events.send(NetEvent::ScreenInfo { w: 2, h: 2, monitor: 0, monitors: 1 }).unwrap();
        session.poll();
        assert!(session.texture.handle.is_none());
        queue_frame(&events, synthetic_frame(2, 2, 0, 3, 88));
        session.poll();
        session.present_pending_frame(&ctx);
        assert_ne!(session.texture.handle.as_ref().unwrap().id(), previous);
    }

    #[test]
    fn selected_app_resumes_after_the_separate_system_prompt() {
        let mut session = Session::new(1, "Viewer".into());
        let (events, rx) = std::sync::mpsc::channel();
        session.events = Some(rx);
        let ctx = Context::default();
        session.window_view.test_select(1);
        let screen = |w, h| NetEvent::ScreenInfo { w, h, monitor: 0, monitors: 1 };
        let surface = |epoch, title: &str| NetEvent::WindowSurface { request: 1, epoch, title: title.into() };

        events.send(screen(2, 2)).unwrap();
        events.send(surface(41, "Remote app")).unwrap();
        queue_frame(&events, synthetic_frame(2, 2, 0, 41, 30));
        session.poll();
        session.present_pending_frame(&ctx);
        assert!(session.system_prompt_viewport().is_none());

        events.send(NetEvent::DesktopAvailable(false)).unwrap();
        events.send(NetEvent::SecureDesktop(1)).unwrap();
        events.send(screen(4, 2)).unwrap();
        events.send(surface(42, "")).unwrap();
        queue_frame(&events, synthetic_frame(4, 2, 0, 42, 60));
        session.poll();
        assert!(session.system_prompt_viewport().is_some());
        session.present_pending_frame(&ctx);
        assert!(session.texture.handle.is_none());
        events.send(NetEvent::DesktopAvailable(true)).unwrap();
        session.poll();
        session.present_pending_frame(&ctx);
        assert_eq!(session.size, [4, 2]);

        events.send(NetEvent::DesktopAvailable(false)).unwrap();
        events.send(NetEvent::SecureDesktop(0)).unwrap();
        events.send(screen(2, 2)).unwrap();
        events.send(surface(43, "Remote app")).unwrap();
        queue_frame(&events, synthetic_frame(2, 2, 0, 43, 90));
        events.send(NetEvent::DesktopAvailable(true)).unwrap();
        session.poll();
        session.present_pending_frame(&ctx);
        assert!(session.system_prompt_viewport().is_none());
        assert!(session.window_view.scoped());
        assert_eq!(session.size, [2, 2]);
    }

    #[test]
    fn paused_viewport_keeps_the_recovery_frame_until_the_desktop_resumes() {
        let mut session = Session::new(1, "Viewer".into());
        let (events, rx) = std::sync::mpsc::channel();
        session.events = Some(rx);
        let ctx = Context::default();
        session.present(&ctx, &synthetic_frame(2, 2, 0, 1, 31));
        let _ = ctx.tex_manager().write().take_delta();

        events.send(NetEvent::DesktopAvailable(false)).unwrap();
        events.send(NetEvent::ScreenInfo { w: 2, h: 2, monitor: 0, monitors: 1 }).unwrap();
        let recovery = queue_frame(&events, synthetic_frame(2, 2, 0, 2, 57));
        assert!(session.poll().is_none());
        session.present_pending_frame(&ctx);
        assert!(session.texture.handle.is_none());
        assert!(session.input.awaiting_rearm());
        assert!(recovery.lock().unwrap().is_some());
        assert!(ctx.tex_manager().write().take_delta().set.is_empty());

        session.repaint = false;
        events.send(NetEvent::DesktopAvailable(true)).unwrap();
        assert!(session.poll().is_none());
        assert!(session.repaint);
        session.present_pending_frame(&ctx);
        assert!(recovery.lock().unwrap().is_none());
        assert!(session.input.awaiting_rearm(), "a recovered frame cannot re-enable input");
        let delta = ctx.tex_manager().write().take_delta().set.pop().unwrap().1;
        let egui::ImageData::Color(image) = delta.image else { panic!("expected video pixels") };
        assert_eq!(image.pixels, [Color32::from_rgb(57, 0, 0); 4]);
    }

    #[test]
    fn paused_candidate_qualifies_only_after_the_recovery_notice() {
        let (mut session, hub, _old, candidate) = synthetic_handover();
        candidate.send(NetEvent::DesktopAvailable(false)).unwrap();
        candidate.send(NetEvent::ScreenInfo { w: 3, h: 2, monitor: 0, monitors: 1 }).unwrap();
        let recovery = queue_frame(&candidate, synthetic_frame(3, 2, 0, 2, 112));
        assert!(!session.update_handover(&hub, "viewer"));
        assert_eq!(session.route_id.as_deref(), Some("old"));
        assert!(recovery.lock().unwrap().is_some());

        candidate.send(NetEvent::DesktopAvailable(true)).unwrap();
        assert!(session.update_handover(&hub, "viewer"));
        session.present_pending_frame(&Context::default());
        assert_eq!(session.route_id.as_deref(), Some("candidate"));
        assert_eq!(session.size, [3, 2]);
        assert!(recovery.lock().unwrap().is_none());
    }

    #[test]
    fn managed_relay_timing_overlay_fits_minimum_viewport_in_both_languages() {
        use crate::locale::{with_language, Language};

        let mut session = Session::new(1, "Remote".into());
        session.overlay = true;
        session.route = Some(TransportKind::Relay);
        session.peer = Some(PeerInfo::local(rcremote::PROTO_VERSION));
        session.size = [1920, 1080];
        session.screen_size = [2560, 1440];
        session.rtt = Some(128);
        session.bitrate = 20_000;
        session.allocated_cap = Some(30_000);
        session.effective_cap = Some(10_000);
        session.limited = true;
        session.host_timings = HostTimings {
            capture_us: Some(12_875),
            encode_us: Some(18_844),
            enqueue_us: Some(24_122),
            confirm_us: Some(101_023),
            ..Default::default()
        };
        session.quic_read_us = Some(45_150);
        session.decode_us = Some(12_354);

        let viewport = Rect::from_min_size(Pos2::ZERO, egui::vec2(450.0, 320.0));
        let labels = [
            (Language::English, [
                "Capture 12.875  Encode 18.844 ms",
                "Enqueue 24.122  Keyframe wait 101.023 ms",
                "QUIC read 45.150  Decode 12.354  Texture prep 8.072 ms",
                "Round-trip latency (RTT)",
                "Relay allocation",
                "Effective limit",
                "Bitrate limited",
            ]),
            (Language::Chinese, [
                "采集 12.875  编码 18.844 ms",
                "入队 24.122  关键帧等待 101.023 ms",
                "QUIC 读取 45.150  解码 12.354  纹理准备 8.072 ms",
                "往返延迟（RTT）",
                "中继额度",
                "生效上限",
                "码率受限",
            ]),
        ];
        for ((language, labels), large_text) in labels.into_iter().flat_map(|entry| {
            [(entry, false), (entry, true)]
        }) {
            let ctx = Context::default();
            theme::load_fonts(&ctx);
            if large_text {
                ctx.style_mut(|style| {
                    style.spacing.interact_size = egui::Vec2::splat(44.0);
                    style.spacing.item_spacing = egui::Vec2::splat(8.0);
                    style.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(17.0));
                });
            }
            session.presentation.latest_prepare = Some((Instant::now(), 8072));
            let output = with_language(language, || {
                frame(&ctx, 0.0, vec![], |ctx| session.draw_overlay(ctx))
            });
            let palette = theme::palette();
            let rect = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == theme::color(palette.panel)
                    && rect.corner_radius == egui::CornerRadius::same(16)
                    && rect.stroke == egui::Stroke::new(1.0_f32, theme::color(palette.rule)) => Some(rect.rect),
                _ => None,
            }).expect("the panel background should be painted");
            assert!(viewport.contains_rect(rect), "overlay bounds {rect:?}");
            assert_eq!(viewport.max - rect.max, egui::Vec2::splat(12.0));
            for text in labels {
                assert!(visible_text(&output, text).is_some(), "missing {text}");
            }
        }
    }

    #[test]
    fn session_data_overlay_passes_hover_click_and_scroll_to_the_picture_layer() {
        let ctx = Context::default();
        let session = Session::new(1, "Remote".into());
        let draw = |time, events| {
            let mut picture = None;
            let mut scroll_offset = 0.0;
            let output = frame(&ctx, time, events, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let scroll = egui::ScrollArea::vertical().show(ui, |ui| {
                        ui.allocate_response(egui::vec2(ui.available_width(), 640.0), egui::Sense::click_and_drag())
                    });
                    picture = Some(scroll.inner);
                    scroll_offset = scroll.state.offset.y;
                });
                session.draw_overlay(ctx);
            });
            (output, picture.unwrap(), scroll_offset)
        };

        let (output, _, _) = draw(0.0, vec![]);
        let pos = visible_text(&output, tr!("线路", "Route")).unwrap().center();
        let (_, picture, _) = draw(0.1, vec![Event::PointerMoved(pos)]);
        assert_eq!(ctx.layer_id_at(pos), Some(picture.layer_id));
        assert!(picture.contains_pointer() && picture.hovered());

        draw(0.2, vec![pointer(pos, true)]);
        let (_, picture, _) = draw(0.3, vec![pointer(pos, false)]);
        assert!(picture.clicked());

        let (_, _, offset) = draw(0.4, vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -60.0),
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(offset > 0.0, "the picture layer should receive the scroll");
    }

    fn pointer(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn relay_node(id: &str, percent: u8, online: bool, accepting: bool, latency: RelayLatency) -> RelayStatus {
        RelayStatus {
            node: RelayNode {
                id: id.into(),
                address: "127.0.0.1:9100".into(),
                region: String::new(),
                country: String::new(),
                city: String::new(),
                display: Default::default(),
            },
            load: RelayLoad { percent, online, accepting },
            latency,
            measured_at: None,
        }
    }

    #[test]
    fn automatic_relay_requires_fresh_distinct_probes_and_keeps_attempt_cooldown() {
        let start = Instant::now();
        let mut nodes = [
            relay_node("current", 70, true, true, RelayLatency::Measured(80)),
            relay_node("candidate", 25, true, true, RelayLatency::Measured(30)),
        ];
        let current = nodes[0].node.clone();
        let mut selection = auto_relay::Selection::default();
        for step in 0..3 {
            let at = start + Duration::from_secs(step * 25);
            for node in &mut nodes {
                node.measured_at = Some(at);
            }
            let result = selection.observe(at, &nodes, &current, 100);
            assert_eq!(result.as_ref().map(|node| node.id.as_str()), (step == 2).then_some("candidate"));
            assert!(selection.observe(at, &nodes, &current, 100).is_none());
        }

        // A failed or cancelled attempt can clear the streak, but keeps cooldown.
        selection.reset();
        for elapsed in [75, 100, 125] {
            let at = start + Duration::from_secs(elapsed);
            for node in &mut nodes {
                node.measured_at = Some(at);
            }
            assert!(selection.observe(at, &nodes, &current, 100).is_none());
        }
        for elapsed in [350, 375, 400] {
            let at = start + Duration::from_secs(elapsed);
            for node in &mut nodes {
                node.measured_at = Some(at);
            }
            assert_eq!(selection.observe(at, &nodes, &current, 100).is_some(), elapsed == 400);
        }
    }

    #[test]
    fn automatic_relay_checks_both_probe_ages_live_rtt_and_target_health() {
        let at = Instant::now();
        let stale_at = at + crate::hub::RELAY_SAMPLE_MAX_AGE + Duration::from_millis(1);
        let mut nodes = [
            relay_node("current", 90, true, true, RelayLatency::Measured(80)),
            relay_node("candidate", 25, true, true, RelayLatency::Measured(30)),
        ];
        let current = nodes[0].node.clone();
        for node in &mut nodes {
            node.measured_at = Some(at);
        }
        assert!(auto_relay::eligible(at, &nodes, &current, 40, &nodes[1]).is_none());
        assert!(auto_relay::eligible(at, &nodes, &current, 100, &nodes[1]).is_some());
        nodes[0].measured_at = Some(stale_at);
        assert!(auto_relay::eligible(stale_at, &nodes, &current, 100, &nodes[1]).is_none());
        nodes[0].measured_at = Some(at);
        nodes[1].measured_at = Some(stale_at);
        assert!(auto_relay::eligible(stale_at, &nodes, &current, 100, &nodes[1]).is_none());
        nodes[0].measured_at = Some(stale_at);
        nodes[1].load.accepting = false;
        assert!(auto_relay::eligible(stale_at, &nodes, &current, 100, &nodes[1]).is_none());
        nodes[1].load.accepting = true;
        nodes[1].load.percent = 76;
        assert!(auto_relay::eligible(stale_at, &nodes, &current, 100, &nodes[1]).is_none());
    }

    #[test]
    fn automatic_handover_keeps_auto_after_first_frame_and_keeps_old_route_on_pause_or_failure() {
        for blocked in ["", "pause", "failure", "identity"] {
            let (mut session, mut agent, old_events, _unused_candidate_events) = synthetic_handover();
            session.cancel_switch(&agent);
            let now = Instant::now();
            let ctx = Context::default();
            session.present(&ctx, &synthetic_frame(2, 2, 0, 1, 31));
            session.allocated_cap = Some(30_000);
            session.rtt = Some(100);
            session.rtt_observed = Some(now);
            session.current_relay = Some(relay_node("current", 50, true, true, RelayLatency::Measured(80)).node);
            for step in (0..3).rev() {
                let mut nodes = [
                    relay_node("current", 50, true, true, RelayLatency::Measured(80)),
                    relay_node("candidate", 20, true, true, RelayLatency::Measured(30)),
                ];
                for node in &mut nodes {
                    node.measured_at = Some(now - Duration::from_millis(step));
                }
                agent.relay_nodes = Some(Vec::from(nodes).into());
                if step == 2 {
                    session.choice = ConnectionMethod::Relay.into();
                    assert!(session.automatic_relay_evidence(&agent, Instant::now()).is_none());
                    session.choice = ConnectionMethod::Auto.into();
                    session.route = Some(TransportKind::Direct);
                    assert!(session.automatic_relay_evidence(&agent, Instant::now()).is_none());
                    session.route = Some(TransportKind::Relay);
                    session.pick_files_requested = Some(session.handle.as_ref().unwrap().session);
                    assert!(session.automatic_relay_evidence(&agent, Instant::now()).is_none());
                    session.pick_files_requested = None;
                }
                session.update_automatic_relay(&agent, "viewer");
            }
            assert!(session.automatic_switch_pending());
            assert_eq!(session.method(), ConnectionMethod::Auto);

            let (mut candidate, events) = synthetic_candidate("new");
            if blocked == "identity" {
                session.authenticated_device = Some([1; 32]);
                events.send(NetEvent::DeviceIdentified([2; 32])).unwrap();
            }
            candidate.relay_node = Some(agent.relay_nodes.as_ref().unwrap()[1].node.clone());
            candidate.cap = Some(30_000);
            session.handover.as_mut().unwrap().candidate = Some(candidate);
            events.send(NetEvent::Connected(TransportKind::Relay, PeerInfo::local(rcremote::quic::VERSION))).unwrap();
            events.send(NetEvent::ScreenInfo { w: 2, h: 2, monitor: 0, monitors: 1 }).unwrap();
            assert!(!session.update_handover(&agent, "viewer"));
            assert_eq!(session.route_id.as_deref(), Some("old"));
            queue_frame(&events, synthetic_frame(2, 2, 0, 2, 42));

            if blocked == "pause" {
                old_events.send(NetEvent::DesktopAvailable(false)).unwrap();
                old_events.send(NetEvent::DesktopAvailable(true)).unwrap();
                session.poll();
            } else if blocked == "failure" {
                events.send(NetEvent::ConnectionFailed("candidate failed".into())).unwrap();
            }

            assert_eq!(session.update_handover(&agent, "viewer"), blocked.is_empty());
            assert_eq!(session.route_id.as_deref(), Some(if blocked.is_empty() { "new" } else { "old" }));
            assert_eq!(session.method(), ConnectionMethod::Auto);
            assert!(session.choice.relay_node.is_none());
            assert!(!session.automatic_switch_pending());
        }
    }

    #[test]
    fn direct_recovery_starts_despite_unsettled_relay_evidence_and_waits_for_live_rtt() {
        let (mut session, mut agent, _old, _previous_candidate) = synthetic_handover();
        session.cancel_switch(&agent);
        session.remember_code([41; 32]);
        session.pending_device = Some([42; 32]);
        session.on_connected(TransportKind::Relay, PeerInfo::local(rcremote::quic::VERSION));
        session.goal = 90;
        session.view_only = true;
        session.clipboard = false;
        session.bitrate = 22_000;
        session.reallocate = false;
        session.allocated_cap = Some(30_000);
        session.present(&Context::default(), &synthetic_frame(2, 2, 0, 1, 31));

        let now = Instant::now();
        session.route_started = Some(now - Duration::from_secs(61));
        session.rtt = Some(65);
        session.rtt_observed = Some(now);
        let mut nodes = [
            relay_node("current", 50, true, true, RelayLatency::Measured(80)),
            relay_node("other-relay", 20, true, true, RelayLatency::Measured(30)),
        ];
        for node in &mut nodes {
            node.measured_at = Some(now);
        }
        session.current_relay = Some(nodes[0].node.clone());
        agent.relay_nodes = Some(Vec::from(nodes).into());
        session.update_automatic_relay(&agent, "viewer");
        assert!(session.handover.is_none(), "give a fresh relay lead time to qualify");

        session.route_started = Some(now - Duration::from_secs(111));
        session.update_automatic_relay(&agent, "viewer");
        assert!(matches!(
            session.handover.as_ref().unwrap().automatic.as_ref(),
            Some(auto_relay::CandidateRoute::ReturnDirect)
        ));

        let (candidate, events) = synthetic_candidate("direct");
        session.handover.as_mut().unwrap().candidate = Some(candidate);
        events.send(NetEvent::Connected(TransportKind::Direct, PeerInfo::local(rcremote::quic::VERSION))).unwrap();
        events.send(NetEvent::ScreenInfo { w: 2, h: 2, monitor: 0, monitors: 1 }).unwrap();
        queue_frame(&events, synthetic_frame(2, 2, 0, 2, 42));
        assert!(!session.update_handover(&agent, "viewer"));
        assert_eq!(session.route_id.as_deref(), Some("old"));

        let h = session.handover.as_mut().unwrap();
        h.candidate.as_mut().unwrap().video.deadline = Some(now);
        let rtt_deadline = h.rtt_deadline.unwrap();
        assert_eq!(session.handover_deadline(), Some(rtt_deadline));

        let video = &mut session.handover.as_mut().unwrap().candidate.as_mut().unwrap().video;
        video.observe_rtt(now - Duration::from_secs(2), Some(32));
        video.observe_rtt(now, Some(34));
        video.observe_rtt(now + Duration::from_millis(10), Some(120));
        assert!(!session.update_handover(&agent, "viewer"), "the latest sample in a burst still counts");
        session.handover.as_mut().unwrap().candidate.as_mut().unwrap().video
            .observe_rtt(now + Duration::from_millis(11), Some(34));

        session.rtt_observed = None;
        assert!(!session.update_handover(&agent, "viewer"), "wait through a brief live RTT gap");
        session.rtt_observed = Some(Instant::now());
        assert!(session.update_handover(&agent, "viewer"));
        assert_eq!(session.route_id.as_deref(), Some("direct"));
        assert_eq!(session.method(), ConnectionMethod::Auto);
        assert_eq!((session.goal, session.bitrate), (90, 22_000));
        assert!(session.view_only);
        assert!(!session.clipboard);
        assert_eq!(session.authenticated_device, Some([42; 32]));
    }

    #[test]
    fn degraded_direct_uses_a_healthy_relay_and_cancels_if_direct_recovers() {
        let (mut session, mut agent, _old, _previous_candidate) = synthetic_handover();
        session.cancel_switch(&agent);
        session.on_connected(TransportKind::Direct, PeerInfo::local(rcremote::quic::VERSION));
        session.present(&Context::default(), &synthetic_frame(2, 2, 0, 1, 31));
        let now = Instant::now();
        session.route_stat_at = Some(now);
        session.rtt_observed = Some(now);
        session.rtt = Some(180);
        session.direct_degraded_since = Some(now);
        let mut nodes = [
            relay_node("overloaded", 90, true, true, RelayLatency::Measured(12)),
            relay_node("healthy", 30, true, true, RelayLatency::Measured(35)),
        ];
        for node in &mut nodes {
            node.measured_at = Some(now);
        }
        agent.relay_nodes = Some(Vec::from(nodes).into());
        session.update_automatic_relay(&agent, "viewer");
        assert!(session.handover.is_none(), "a single poor RTT should not switch");

        session.direct_degraded_since = Some(now - auto_relay::DIRECT_DEGRADED_FOR);
        session.update_automatic_relay(&agent, "viewer");
        assert_eq!(session.handover.as_ref().unwrap().choice.relay_node.as_deref(), Some("healthy"));
        session.rtt = Some(35);
        session.direct_degraded_since = None;
        assert!(!session.update_handover(&agent, "viewer"));
        assert!(session.handover.is_none());
        assert_eq!(session.route_id.as_deref(), Some("old"));
        session.rtt = Some(180);
        session.direct_degraded_since = Some(now - auto_relay::DIRECT_DEGRADED_FOR);
        session.update_automatic_relay(&agent, "viewer");
        assert!(session.handover.is_none(), "a cancelled automatic switch still cools down");
    }

    #[test]
    fn candidate_batch_preserves_order_and_stalled_manual_offer_expires() {
        let (mut session, agent, _old, candidate) = synthetic_handover();
        candidate.send(NetEvent::ScreenInfo { w: 2, h: 2, monitor: 0, monitors: 1 }).unwrap();
        queue_frame(&candidate, synthetic_frame(2, 2, 0, 1, 42));
        for _ in 0..CANDIDATE_EVENT_BUDGET {
            candidate.send(NetEvent::Connecting("queued".into())).unwrap();
        }
        candidate.send(NetEvent::Disconnected("candidate closed".into())).unwrap();
        assert!(!session.update_handover(&agent, "viewer"));
        assert!(session.handover.as_ref().unwrap().candidate.is_some());
        assert!(!session.update_handover(&agent, "viewer"));
        assert!(session.handover.as_ref().unwrap().candidate.is_none());

        session.handover.as_mut().unwrap().started = Instant::now() - MANUAL_HANDOVER_TIMEOUT;
        assert!(!session.update_handover(&agent, "viewer"));
        assert!(session.handover.is_none());
        assert_eq!(session.route_id.as_deref(), Some("old"));
        assert!(session.connected());
    }

    #[test]
    fn relay_groups_use_configured_region_then_egress_then_probes() {
        use rcremote::hub::EgressLocation;

        let relay = |id, country: &str, region: &str, rtt| {
            let mut relay = relay_node(id, 0, true, true, RelayLatency::Measured(rtt));
            relay.node.country = country.into();
            relay.node.region = region.into();
            relay
        };
        let mut hub = Agent::isolated();
        hub.relay_nodes = Some(
            vec![
                relay("tokyo", "JP", "JP-13", 166),
                relay("shanghai", "CN", "CN-EAST", 120),
                relay("frankfurt", "DE", "DE-HE", 13),
            ]
            .into(),
        );
        let mut session = Session::new(4, "pc".into());
        let first = |session: &mut Session, hub: &Agent| {
            session.update_switch_availability(hub);
            let groups = relay_catalog::groups(
                session.relay_nodes.as_deref().unwrap(),
                &session.device_region,
                false,
            );
            groups[0].countries[0].nodes[0].status.node.id.clone()
        };
        assert_eq!(first(&mut session, &hub), "frankfurt");
        hub.egress_location = EgressLocation::from_iso_codes("JP", Some("13"));
        assert_eq!(first(&mut session, &hub), "tokyo");
        hub.egress_location = EgressLocation::from_iso_codes("JP", None);
        assert_eq!(first(&mut session, &hub), "tokyo");
        hub.state.settings.region = " CN-EAST ".into();
        assert_eq!(first(&mut session, &hub), "shanghai");
        hub.state.settings.region = " ".into();
        hub.egress_location = None;
        assert_eq!(first(&mut session, &hub), "frankfurt");
    }

    #[test]
    fn relay_submenu_at_minimum_window_size_shows_load_and_latency_and_scrolls_to_manual_nodes() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let mut s = Session::new(4, "pc".into());
        s.route = Some(TransportKind::Relay);
        s.route_id = Some("active".into());
        s.menu = Some(Section::Advanced);
        s.relay_menu_open = true;
        let mut hub = Agent::isolated();
        hub.state.online = true;
        hub.state.settings.region = "CN-EAST".into();
        let mut shanghai = relay_node("active-node", 22, true, true, RelayLatency::Measured(13));
        shanghai.node.country = "CN".into();
        shanghai.node.region = "CN-EAST".into();
        shanghai.node.city = "上海".into();
        hub.relay_nodes = Some(vec![
            shanghai,
            relay_node("full-node", 95, true, false, RelayLatency::Measured(78)),
            relay_node("closed-node", 45, true, false, RelayLatency::Unavailable),
            relay_node("offline-node", 0, false, true, RelayLatency::Unavailable),
            relay_node("busy-node", 75, true, true, RelayLatency::Unmeasured),
            relay_node("last-node", 94, true, true, RelayLatency::Measured(42)),
        ].into());
        s.current_relay = Some(hub.relay_nodes.as_ref().unwrap()[0].node.clone());
        s.update_switch_availability(&hub);
        let draw = |s: &mut Session, time, events| {
            frame(&ctx, time, events, |ctx| {
                assert!(!s.draw(ctx, None));
            })
        };
        draw(&mut s, 0.0, vec![]);
        let first = draw(&mut s, 0.2, vec![]);
        assert!(visible_text(&first, "当前线路  中继  上海1").is_some());
        assert!(visible_text(&first, "自动最优").is_some());
        assert!(visible_text(&first, "东亚").is_some());
        assert!(visible_text(&first, "中国").is_some());
        let scroll_position = visible_text(&first, "当前线路  中继  上海1").unwrap().center();
        let wheel = || Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -28.0),
            modifiers: egui::Modifiers::NONE,
        };
        let mut time = 0.2;
        let scroll = |s: &mut Session, time: &mut f64| {
            *time += 0.016;
            draw(s, *time, vec![Event::PointerMoved(scroll_position), wheel()]);
            for _ in 0..30 {
                *time += 0.016;
                draw(s, *time, vec![]);
            }
            *time += 0.016;
            draw(s, *time, vec![])
        };
        let mut scrolled = first;
        for _ in 0..8 {
            if visible_text(&scrolled, "空闲 22%  13 ms").is_some_and(|rect| rect.height() >= 8.0) {
                break;
            }
            scrolled = scroll(&mut s, &mut time);
        }
        let load = visible_text(&scrolled, "空闲 22%  13 ms").unwrap().center();
        draw(&mut s, time + 0.1, vec![Event::PointerMoved(load)]);
        draw(&mut s, time + 0.5, vec![]);
        time += 0.9;
        let hover = draw(&mut s, time, vec![]);
        assert!(visible_text(&hover, RELAY_METRICS_HINT).is_some());

        let mut output = hover;
        let mut pending_choice = None;
        for (label, click) in [
            ("last-node", true),
            ("拥挤 94%  42 ms", false),
            ("full-node", true),
            ("已满 95%  78 ms", false),
            ("拥挤 75%  延迟未测", false),
            ("closed-node", true),
            ("已满 45%  延迟不可用", false),
            ("offline-node", true),
            ("离线 0%  延迟不可用", false),
        ] {
            let mut rect = visible_text(&output, label);
            for _ in 0..24 {
                if rect.is_some_and(|r| r.height() >= 8.0) {
                    break;
                }
                output = scroll(&mut s, &mut time);
                rect = visible_text(&output, label);
            }
            let pos = rect.unwrap_or_else(|| panic!("{label} should be visible when scrolled")).center();
            if click {
                time += 0.1;
                draw(&mut s, time, vec![Event::PointerMoved(pos), pointer(pos, true)]);
                time += 0.1;
                output = draw(&mut s, time, vec![pointer(pos, false)]);
                let requested = s.switch_requested.take();
                if label == "last-node" {
                    pending_choice = requested;
                    assert!(pending_choice.is_some());
                } else {
                    assert!(requested.is_none());
                }
            }
        }
        s.switch_requested = pending_choice;
        s.update_handover(&hub, "pc");
        let h = s.handover.as_ref().unwrap();
        assert_eq!(h.choice.relay_node.as_deref(), Some("last-node"));
        assert_eq!(s.current_relay.as_ref().map(|relay| relay.id.as_str()), Some("active-node"));
        assert!(s.choice.relay_node.is_none());
    }

    #[test]
    fn advanced_controls_explain_code_sessions_and_can_cancel_a_managed_switch() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let mut session = Session::new(4, "pc".into());
        session.route = Some(TransportKind::Direct);
        let draw = |s: &mut Session, time, events| {
            frame(&ctx, time, events, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| s.route_controls(ui));
                super::super::toast::draw_notices(ctx);
            })
        };
        let click = |s: &mut Session, time, pos| {
            draw(s, time, vec![Event::PointerMoved(pos), pointer(pos, true)]);
            draw(s, time + 0.01, vec![pointer(pos, false)]);
        };
        let initial = draw(&mut session, 0.0, vec![]);
        assert!(visible_text(&initial, "当前线路  直连").is_some());
        assert!(visible_text(&initial, "目标方式  自动").is_some());
        assert!(visible_text(&initial, "连接码会话使用自动选路，无法手动切换。").is_some());
        click(
            &mut session,
            0.1,
            visible_text(&initial, "中继").unwrap().center(),
        );
        assert!(session.switch_requested.is_none());
        let mut hub = crate::hub::Agent::isolated();
        hub.state.online = true;
        session.route_id = Some("active".into());
        session.update_switch_availability(&hub);
        let managed = draw(&mut session, 0.3, vec![]);
        click(
            &mut session,
            0.4,
            visible_text(&managed, "中继").unwrap().center(),
        );
        let relay = draw(&mut session, 0.45, vec![]);
        assert!(visible_text(&relay, "手动选择节点需要较新版本的组织服务。").is_some());
        click(
            &mut session,
            0.46,
            visible_text(&relay, "自动最优").unwrap().center(),
        );
        session.update_handover(&hub, "pc");
        let pending = draw(&mut session, 0.5, vec![]);
        assert!(visible_text(&pending, "目标方式  中继").is_some());
        assert!(visible_text(&pending, "正在由组织服务选择中继节点").is_some());
        click(
            &mut session,
            0.6,
            visible_text(&pending, "取消切换").unwrap().center(),
        );
        session.update_handover(&hub, "pc");
        let cancelled = draw(&mut session, 0.7, vec![]);
        assert!(visible_text(&cancelled, "已取消切换").is_some());
        assert!(visible_text(&cancelled, "当前线路  直连").is_some());
    }

    #[test]
    fn route_switch_cancel_and_late_failures_leave_current_session_unchanged() {
        let mut session = Session::new(17, "pc".into());
        session.route = Some(TransportKind::Direct);
        session.opened = true;
        assert_eq!(session.method(), ConnectionMethod::Auto);
        assert!(session.begin_switch(ConnectionMethod::Relay.into()).is_none());
        session.route_id = Some("live".into());
        let mut hub = crate::hub::Agent::isolated();
        hub.state.online = true;
        hub.supports_route_switch = false;
        session.update_switch_availability(&hub);
        assert!(session.begin_switch(ConnectionMethod::Relay.into()).is_none());
        hub.supports_route_switch = true;
        session.update_switch_availability(&hub);
        let first = session.begin_switch(ConnectionMethod::Relay.into()).unwrap();
        assert!(session.begin_switch(ConnectionMethod::Direct.into()).is_none());
        session.cancel_switch(&hub);
        assert!(session.handover.is_none() && session.status.contains("取消"));
        let second = session.begin_switch(ConnectionMethod::Relay.into()).unwrap();
        session.switch_failed(&first, "迟到".into());
        assert_eq!(session.handover.as_ref().unwrap().switch, second);
        session.switch_failed(&second, "没有可用节点".into());
        assert!(session.status.contains("中继") && session.status.contains("没有可用节点"));
        assert!(session.connected() && session.opened());
        assert_eq!(session.route_id.as_deref(), Some("live"));
        assert_eq!(session.method(), ConnectionMethod::Auto);
    }

    pub(in crate::gui) fn live_relay_session() -> (Session, rcremote::net::Conn, rcremote::quic::relay::Service) {
        use rcremote::{hub::{Dial, Path}, net::Conn};
        let mut session = Session::new(7, "pc".into());
        let timeout = Duration::from_secs(5);
        let root = rcremote::relay::random_secret();
        let relay =
            rcremote::quic::relay::Service::start_with_options(0, Some(root.clone()), 2, true).unwrap();
        let address = format!("127.0.0.1:{}", relay.port());
        let (room, registration) = rcremote::relay::reserve_room(&root, 30_000);
        let (ready, registered) = std::sync::mpsc::channel();
        let host = {
            let room = room.clone();
            let address = address.clone();
            std::thread::spawn(move || {
                let transport = rcremote::quic::relay::connect(
                    &address,
                    &room,
                    Some(&registration),
                    true,
                    &Default::default(),
                    timeout,
                    |_| ready.send(()).unwrap(),
                )
                .unwrap();
                let mut conn = Conn::new(Box::new(transport)).unwrap();
                rcremote::session::authenticate_host(
                    &mut conn,
                    &std::sync::Mutex::new("old-token".into()),
                    true,
                )
                .unwrap();
                conn
            })
        };
        registered.recv_timeout(timeout).unwrap();
        let old = Dial {
            id: "old".into(),
            path: Path::Relay {
                relay: rcremote::hub::RelayNode {
                    id: "test".into(),
                    address,
                    region: String::new(),
                    country: String::new(),
                    city: String::new(),
                    display: Default::default(),
                },
                room,
            },
            peer_key: [0; 32],
            bitrate_kbps: 30_000,
        };
        session.dial(old, "old-token".into());
        session.choice = ConnectionMethod::Relay.into();
        session.lock_after_disconnect = true;
        let old_conn = host.join().unwrap();
        let deadline = Instant::now() + timeout;
        while !session.connected() {
            session.poll();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(session.opened() && session.focus_requested);
        assert_eq!(session.route, Some(TransportKind::Relay));
        (session, old_conn, relay)
    }

    fn direct_candidate(session: &mut Session, switch: &crate::hub::Switch) -> (String, rcremote::net::Conn) {
        use rcremote::{hub::{Dial, Path}, net::Conn, quic::Listener};
        let listener = Listener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else { unreachable!() };
        let id = rcremote::relay::random_secret();
        session.dial_switch(switch, Dial {
            id: id.clone(),
            path: Path::Direct { addresses: vec![address] },
            peer_key: [0; 32],
            bitrate_kbps: 0,
        }, "test".into());
        let (transport, _) = listener.accept(Duration::from_secs(5)).unwrap()
            .establish(TransportKind::Direct).unwrap();
        (id, Conn::new(Box::new(transport)).unwrap())
    }

    #[test]
    fn connected_and_disconnected_in_one_candidate_batch_keep_old_relay_usable() {
        use rcremote::proto::{Frame, MsgType};
        let timeout = Duration::from_secs(5);
        let (mut session, mut old_peer, _relay) = live_relay_session();
        let old_session = session.handle.as_ref().unwrap().session;
        let mut hub = crate::hub::Agent::isolated();
        hub.state.online = true;
        session.update_switch_availability(&hub);
        let switch = session.begin_switch(ConnectionMethod::Direct.into()).unwrap();
        let (_, mut peer) = direct_candidate(&mut session, &switch);
        rcremote::session::authenticate_host(&mut peer, &std::sync::Mutex::new("test".into()), true).unwrap();

        // Stage the actual QUIC worker's events so their ordering in this UI tick is deterministic.
        let candidate = session.handover.as_mut().unwrap().candidate.as_mut().unwrap();
        let (tx, batch) = std::sync::mpsc::channel();
        let network_events = std::mem::replace(&mut candidate.events, batch);
        loop {
            let event = network_events.recv_timeout(timeout).unwrap();
            let authenticated = matches!(event, NetEvent::Connected(..));
            tx.send(event).unwrap();
            if authenticated {
                break;
            }
        }
        // Close only after the worker has announced the authenticated route, so the
        // Disconnected event is the next one in the same UI tick.
        peer.send(&Frame::new(MsgType::Disconnect, 0, Vec::new())).unwrap();
        drop(peer);
        let disconnected = network_events.recv_timeout(timeout).unwrap();
        assert!(matches!(disconnected, NetEvent::Disconnected(_)), "candidate must close next");
        tx.send(disconnected).unwrap();
        session.update_handover(&hub, "pc");
        assert!(session.handover.as_ref().unwrap().candidate.is_none());
        assert_eq!(session.route_id.as_deref(), Some("old"));
        assert_eq!(session.handle.as_ref().unwrap().session, old_session);
        assert_eq!(session.method(), ConnectionMethod::Relay);
        assert!(session.opened() && session.connected());
        session.handle.as_ref().unwrap().select_monitor(3);
        let deadline = Instant::now() + timeout;
        loop {
            let packet = old_peer.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap().unwrap();
            assert_ne!(packet.msg_type, MsgType::Disconnect as u16);
            if packet.msg_type == MsgType::SelectMonitor as u16 {
                assert_eq!(packet.payload, [3]);
                break;
            }
            assert!(Instant::now() < deadline);
        }
        let mut info = rcremote::proto::Writer::new();
        info.u16(1600).u16(900).u8(0).u16(3).u8(4);
        old_peer.send(&Frame::new(MsgType::ScreenInfo, 1, info.finish())).unwrap();
        while session.screen_size != [1600, 900] {
            assert!(session.poll().is_none());
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.monitor, 3);
    }

    #[test]
    fn matching_route_updates_reconnect_policy_without_a_candidate_or_second_grant() {
        let mut hub = crate::hub::Agent::isolated();
        hub.state.online = true;
        for (route, method) in [
            (TransportKind::Relay, ConnectionMethod::Relay),
            (TransportKind::Direct, ConnectionMethod::Direct),
            (TransportKind::UdpPunch, ConnectionMethod::Direct),
        ] {
            let mut session = Session::new(1, "pc".into());
            session.on_connected(route, PeerInfo::local(rcremote::quic::VERSION));
            session.route_id = Some("original".into());
            session.update_switch_availability(&hub);
            for choice in [method, ConnectionMethod::Auto, method] {
                session.switch_requested = Some(choice.into());
                session.update_handover(&hub, "pc");
                assert_eq!(session.method(), choice);
                assert_eq!(session.route, Some(route));
                assert_eq!(session.route_id.as_deref(), Some("original"));
                assert!(session.handover.is_none());
            }
            session.detach();
            assert!(session.retry());
            session.reconnect(&hub, "pc");
            assert_eq!(session.method(), method);
        }
    }

    #[test]
    fn pinning_the_authenticated_relay_reuses_it_and_failed_refreshes_keep_the_pin() {
        let (mut session, _peer, _relay) = live_relay_session();
        let active = session.handle.as_ref().unwrap().session;
        let mut hub = Agent::isolated();
        hub.state.online = true;
        hub.relay_nodes = Some(vec![relay_node("test", 20, true, true, RelayLatency::Unmeasured)].into());
        session.update_switch_availability(&hub);
        let choice = RouteChoice { method: ConnectionMethod::Relay, relay_node: Some("test".into()) };
        session.switch_requested = Some(choice.clone());
        session.update_handover(&hub, "pc");
        assert!(session.handover.is_none());
        assert!(session.choice == choice);
        assert_eq!(session.handle.as_ref().unwrap().session, active);

        for rate in [10_000, 40_000] {
            session.bitrate = rate;
            session.reallocate = true;
            session.update_reallocation(&hub, "pc");
            let h = session.handover.as_ref().unwrap();
            assert!(h.refresh_reservation && h.choice == choice);
            assert_eq!(h.bitrate, rate);
            let switch = h.switch.clone();
            session.switch_failed(&switch, "测试申请失败".into());
            assert_eq!(session.handle.as_ref().unwrap().session, active);
            assert_eq!(session.route_id.as_deref(), Some("old"));
            assert_eq!(session.allocated_cap, Some(30_000));
            assert!(session.choice == choice);
        }
    }

    #[test]
    fn relay_bitrate_slider_respects_account_limits_including_an_off_step_owner_cap() {
        let owner_cap = 344_117;
        for (rates, max, unlimited) in [
            (Some(RelayRates { presets: &[], unlimited: false, custom_max: 30_000 }), 30_000, false),
            (Some(RelayRates { presets: &[], unlimited: false, custom_max: 100_000 }), 100_000, false),
            (Some(RelayRates { presets: &[], unlimited: true, custom_max: owner_cap }), owner_cap, true),
            (None, rate::BITRATE_MAX_KBPS, true),
        ] {
            let ctx = Context::default();
            ctx.enable_accesskit();
            theme::load_fonts(&ctx);
            let mut s = Session::new(5, "pc".into());
            s.route = Some(TransportKind::Relay);
            let draw = |s: &mut Session, time, events| {
                ctx.run(
                    RawInput {
                        time: Some(time),
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(450.0, 520.0))),
                        events,
                        ..Default::default()
                    },
                    |ctx| { egui::CentralPanel::default().show(ctx, |ui| s.bitrate_controls(ui, rates)); },
                )
            };
            let bounds = |output: &FullOutput, role| {
                output.platform_output.accesskit_update.as_ref().unwrap().nodes.iter()
                    .find(|(_, node)| node.role() == role)
                    .and_then(|(_, node)| node.bounds()).unwrap()
            };
            let output = draw(&mut s, 0.0, vec![]);
            assert_eq!(visible_text(&output, "不限码率").is_some(), unlimited);
            let rect = bounds(&output, accesskit::Role::Slider);
            let end = egui::pos2(rect.x1 as f32 - 1.0, ((rect.y0 + rect.y1) / 2.0) as f32);
            draw(&mut s, 0.1, vec![Event::PointerMoved(end), pointer(end, true)]);
            draw(&mut s, 0.2, vec![pointer(end, false)]);
            assert_eq!(s.requested_bitrate(), max);
            draw(&mut s, 0.3, vec![]);
            assert!(s.bitrate_edit.is_none());

            s.set_bitrate(20_000);
            let rect = bounds(&draw(&mut s, 0.4, vec![]), accesskit::Role::SpinButton);
            let editor = egui::pos2(((rect.x0 + rect.x1) / 2.0) as f32, ((rect.y0 + rect.y1) / 2.0) as f32);
            draw(&mut s, 0.5, vec![Event::PointerMoved(editor), pointer(editor, true)]);
            draw(&mut s, 0.6, vec![pointer(editor, false)]);
            draw(&mut s, 0.7, vec![Event::Text(format!("{}", f64::from(max) / 1000.0))]);
            draw(&mut s, 0.8, vec![Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]);
            assert_eq!(s.requested_bitrate(), max);
        }
    }

    #[test]
    fn selecting_bitrate_queues_automatic_reallocation_until_the_line_is_ready() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let mut hub = crate::hub::Agent::isolated();
        hub.state.online = true;
        hub.relay_nodes = Some(Vec::new().into());
        let mut s = Session::new(5, "pc".into());
        assert!(!s.opened());
        s.on_connected(TransportKind::Relay, PeerInfo::local(rcremote::quic::VERSION));
        s.route_id = Some("old".into());
        s.allocated_cap = Some(30_000);
        s.update_switch_availability(&hub);
        s.begin_switch(ConnectionMethod::Direct.into()).unwrap();
        let draw = |s: &mut Session, time, events| {
            frame(&ctx, time, events, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    s.bitrate_controls(ui, Some(RelayRates {
                        presets: &[40_000], unlimited: false, custom_max: 100_000,
                    }));
                });
            })
        };
        let output = draw(&mut s, 0., vec![]);
        assert!(visible_text(&output, "重新申请所选码率").is_none());
        let pos = visible_text(&output, &rate::preset_label(40_000)).unwrap().center();
        draw(&mut s, 1.1, vec![pointer(pos, true)]);
        let pending = draw(&mut s, 1.2, vec![pointer(pos, false)]);
        assert_eq!(s.bitrate, 40_000);
        assert!(visible_text(&pending, "切换线路后自动更新中继额度").is_some());
        s.update_reallocation(&hub, "pc");
        assert!(s.reallocate);
        s.cancel_switch(&hub);
        s.update_reallocation(&hub, "pc");
        let h = s.handover.as_ref().unwrap();
        assert!(h.refresh_reservation);
        assert_eq!(h.bitrate, 40_000);
        assert_eq!(h.choice.method, ConnectionMethod::Auto);
        assert_eq!(s.route_id.as_deref(), Some("old"));
        assert_eq!(s.allocated_cap, Some(30_000));
        assert!(s.opened() && s.connected());
        s.focus_requested = false;
        s.focus();
        assert!(s.focus_requested);
    }

    #[test]
    fn candidate_with_first_frame_reuses_viewport_texture_and_selected_stream_settings() {
        use rcremote::{codec, proto::{Frame, MsgType, Reader, Writer}};
        let ctx = Context::default();
        let timeout = Duration::from_secs(5);
        let (mut session, mut old_conn, _relay) = live_relay_session();
        let original_window = session.id;
        session.focus_requested = false;
        session.goal = 60;
        session.view_only = true;
        session.true_color = true;
        session.bitrate = 30_000;
        session.overlay = true;
        session.monitor = 2;
        session.host_timings.capture_us = Some(500);
        session.quic_read_us = Some(700);
        session.decode_us = Some(900);
        session.presentation.latest_prepare = Some((Instant::now(), 300));
        session.texture.handle = Some(ctx.load_texture(
            "last-frame",
            egui::ColorImage::new([1, 1], Color32::WHITE),
            egui::TextureOptions::NEAREST,
        ));
        let original_texture = session.texture.handle.as_ref().unwrap().id();
        let mut hub = crate::hub::Agent::isolated();
        hub.state.online = true;
        session.update_switch_availability(&hub);
        let switch = session.begin_switch(ConnectionMethod::Direct.into()).unwrap();
        let (id, mut conn) = direct_candidate(&mut session, &switch);
        session.update_handover(&hub, "pc");
        assert_eq!(session.route, Some(TransportKind::Relay));
        rcremote::session::authenticate_host(&mut conn, &std::sync::Mutex::new("test".into()), true).unwrap();
        let deadline = Instant::now() + timeout;
        while session.handover.as_ref().unwrap().candidate.as_ref().unwrap().video.peer.is_none() {
            assert!(!session.update_handover(&hub, "pc"));
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.route, Some(TransportKind::Relay));
        let (mut incoming, mut outgoing) = conn.into_split();
        let mut saw_quality = false;
        let mut saw_monitor = false;
        while !saw_quality || !saw_monitor {
            let packet = incoming.recv_timeout(timeout).unwrap().unwrap();
            if packet.msg_type == MsgType::SetQuality as u16 {
                let mut settings = Reader::new(&packet.payload);
                assert_eq!(settings.u32().unwrap(), 78);
                assert_eq!(settings.u32().unwrap(), 60);
                assert_eq!(settings.u32().unwrap(), 0);
                assert_eq!(settings.u8().unwrap(), 1);
                assert_eq!(settings.u8().unwrap(), 0);
                saw_quality = true;
            } else if packet.msg_type == MsgType::SelectMonitor as u16 {
                assert_eq!(packet.payload, [2]);
                saw_monitor = true;
            }
            assert!(Instant::now() < deadline);
        }
        session.goal = 90;
        let mut screen = Writer::new();
        screen.u16(1).u16(1).u8(0).u16(2).u8(3);
        outgoing.send(&Frame::new(MsgType::ScreenInfo, 1, screen.finish())).unwrap();
        let pixels = [1, 2, 3, 255];
        let begin = codec::FrameBegin {
            frame_id: 1, width: 1, height: 1, stride: 4, fmt: codec::FMT_BGRA, chunks: 0, comp: 0,
            crc: rcremote::util::crc32(&pixels), monitor: 2, ts_ms: 0, mode: codec::FrameMode::Full as u8,
            tile: codec::TILE as u16, tile_count: 0,
        };
        let sender = outgoing.video_sender().unwrap();
        assert!(sender.send(1, &begin, &[], &pixels, timeout, true).unwrap().delivered);
        while session.handover.is_some() {
            session.update_handover(&hub, "pc");
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.id, original_window);
        assert_eq!(session.texture.handle.as_ref().unwrap().id(), original_texture);
        assert_eq!(session.method(), ConnectionMethod::Direct);
        assert_eq!(session.route_id, Some(id));
        assert!(session.view_only && session.overlay && session.true_color && !session.focus_requested);
        assert_eq!(session.host_timings, HostTimings::default());
        assert_eq!((session.quic_read_us, session.decode_us), (None, None));
        assert_eq!(session.presentation.latest_prepare, None);
        assert_eq!(session.requested_bitrate(), 30_000);
        let mut lock_on_old_disconnect = true;
        loop {
            let packet = old_conn.recv_timeout(timeout).unwrap().unwrap();
            if packet.msg_type == MsgType::SetQuality as u16 {
                lock_on_old_disconnect = packet.payload[13] != 0;
            } else if packet.msg_type == MsgType::Disconnect as u16 {
                assert!(!lock_on_old_disconnect, "a handover must not lock the host");
                break;
            }
            assert!(Instant::now() < deadline);
        }
        let mut restored = false;
        loop {
            let packet = incoming.recv_timeout(timeout).unwrap().unwrap();
            if packet.msg_type == MsgType::SetQuality as u16 {
                let mut r = Reader::new(&packet.payload);
                let _quality = r.u32().unwrap();
                assert_eq!(r.u32().unwrap(), 90);
                assert_eq!(r.u32().unwrap(), 0);
                assert_eq!(r.u8().unwrap(), 1);
                assert_eq!(r.u8().unwrap(), 1); // Restore lock-on-disconnect on the new route.
                restored = true;
            } else if packet.msg_type == MsgType::SelectMonitor as u16 {
                assert_eq!(packet.payload, [2]);
                if restored {
                    break;
                }
            }
            assert!(Instant::now() < deadline);
        }
    }

    #[test]
    fn desktop_pause_notice_follows_the_remote_state_without_disconnecting() {
        use rcremote::proto::{Frame, MsgType};

        let (mut session, mut peer, _relay) = live_relay_session();
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let paused = "等待桌面恢复";
        session.overlay = true;
        let viewport = session.id;
        for available in [false, true, false, true] {
            peer.send(&Frame::new(MsgType::DesktopAvailable, 0, vec![u8::from(available)])).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while session.desktop_available != available {
                session.poll();
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            let out = ctx.run(RawInput::default(), |ctx| {
                assert!(!session.draw(ctx, None));
            });
            assert_eq!(visible_text(&out, paused).is_some(), !available);
            assert_eq!(session.id, viewport);
            assert_eq!(visible_text(&out, tr!("线路", "Route")).is_some(), available);
            assert!(session.connected());
        }
    }

    #[test]
    fn uac_hint_is_only_shown_during_a_desktop_pause() {
        use rcremote::proto::{Frame, MsgType};

        let (mut session, mut peer, _relay) = live_relay_session();
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let uac_notice = "等待系统确认";
        for (messages, available, show_hint) in [
            (vec![(MsgType::DesktopPauseHint, vec![1]), (MsgType::DesktopAvailable, vec![0])], false, false),
            (vec![(MsgType::DesktopPauseHint, vec![1])], false, true),
            (vec![(MsgType::DesktopPauseHint, vec![0])], false, false),
            (vec![(MsgType::DesktopPauseHint, vec![1])], false, true),
            (vec![(MsgType::DesktopAvailable, vec![1])], true, false),
        ] {
            for (kind, payload) in messages {
                peer.send(&Frame::new(kind, 0, payload)).unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while session.desktop_available != available || session.uac_pause_hint != show_hint {
                session.poll();
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            let output = ctx.run(RawInput::default(), |ctx| {
                assert!(!session.draw(ctx, None));
            });
            assert_eq!(visible_text(&output, uac_notice).is_some(), show_hint);
            assert!(session.connected());
        }
    }

    #[test]
    fn controls_dismiss_into_the_same_picture_gesture() {
        use rcremote::proto::{MsgType, Reader};

        #[derive(Debug, PartialEq, Eq)]
        enum PointerInput {
            Move(i32, i32),
            Button(bool),
            Key(u16, bool),
        }
        use PointerInput::{Button, Move};

        let (mut session, mut peer, _relay) = live_relay_session();
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let texture = ctx.load_texture(
            "remote-picture",
            egui::ColorImage::new([1, 1], Color32::WHITE),
            egui::TextureOptions::NEAREST,
        );
        let texture_id = texture.id();
        session.texture.handle = Some(texture);
        session.size = [100, 100];
        session.screen_size = [1601, 901];
        let draw = |s: &mut Session, time, events| {
            ctx.run(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1080.0, 680.0))),
                    events,
                    ..Default::default()
                },
                |ctx| assert!(!s.draw(ctx, None)),
            )
        };
        draw(&mut session, 0.0, vec![]);
        let output = draw(&mut session, 0.005, vec![]);
        let canvas = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Mesh(mesh) if mesh.texture_id == texture_id => Some(mesh.calc_bounds()),
                _ => None,
            })
            .unwrap();
        let controls = egui::pos2(1046.0, 646.0);
        let click = |pos| vec![pointer(pos, true), pointer(pos, false)];
        let open = |s: &mut Session, time| {
            draw(s, time, click(controls));
            assert_eq!(s.menu, Some(Section::Display));
            draw(s, time + 0.01, vec![])
        };
        let mut read_input = |s: &Session| {
            // A marker on the same stream lets us check that nothing was sent before it.
            s.handle.as_ref().unwrap().select_monitor(u8::MAX);
            let mut input = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while let Some(packet) = peer
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
            {
                if packet.msg_type == MsgType::SelectMonitor as u16 && packet.payload == [u8::MAX] {
                    return input;
                }
                if packet.msg_type == MsgType::MouseMove as u16 {
                    let mut reader = Reader::new(&packet.payload);
                    input.push(Move(reader.i32().unwrap(), reader.i32().unwrap()));
                } else if packet.msg_type == MsgType::MouseButton as u16 {
                    assert_eq!(packet.payload[0], egui::PointerButton::Primary as u8);
                    input.push(Button(packet.payload[1] != 0));
                } else if packet.msg_type == MsgType::KeyEvent as u16 {
                    let mut reader = Reader::new(&packet.payload);
                    assert_eq!(reader.u8().unwrap(), 0);
                    input.push(PointerInput::Key(reader.u16().unwrap(), reader.u8().unwrap() != 0));
                }
            }
            panic!("input marker did not reach the loopback peer");
        };

        draw(&mut session, 0.01, vec![]);
        let mut full_screen = RawInput { time: Some(0.02), ..Default::default() };
        full_screen.viewports.get_mut(&ViewportId::ROOT).unwrap().fullscreen = Some(true);
        full_screen.events = [egui::Key::F3, egui::Key::Escape].into_iter().flat_map(|key| {
            [true, false].map(|pressed| Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            })
        }).collect();
        let output = ctx.run(full_screen, |ctx| assert!(!session.draw(ctx, None)));
        assert!(output.viewport_output[&ViewportId::ROOT].commands.is_empty());
        assert_eq!(read_input(&session), [
            PointerInput::Key(0x72, true), PointerInput::Key(0x72, false),
            PointerInput::Key(0x1b, true), PointerInput::Key(0x1b, false),
        ]);

        let menu = open(&mut session, 0.1);
        let section = visible_text(&menu, "帧率").unwrap().center();
        let target = egui::pos2(canvas.left() + 0.125 * canvas.width(), canvas.center().y);
        let margin = egui::pos2(canvas.left() - 20.0, target.y);
        draw(&mut session, 0.2, vec![pointer(section, true)]);
        draw(&mut session, 0.3, vec![Event::PointerMoved(target), pointer(target, false)]);
        assert_eq!(session.menu, Some(Section::Display));
        assert!(read_input(&session).is_empty(), "a menu drag belongs to the menu");

        draw(&mut session, 0.4, vec![pointer(target, true)]);
        assert_eq!(session.menu, None);
        assert_eq!(read_input(&session), [Move(200, 450), Button(true)]);
        draw(&mut session, 0.5, vec![Event::PointerMoved(margin)]);
        assert_eq!(read_input(&session), [Move(0, 450)]);
        draw(&mut session, 0.6, vec![pointer(margin, false)]);
        assert_eq!(read_input(&session), [Move(0, 450), Button(false)]);

        open(&mut session, 0.7);
        draw(&mut session, 0.8, click(target));
        assert_eq!(session.menu, None);
        assert_eq!(
            read_input(&session),
            [Move(200, 450), Button(true), Move(200, 450), Button(false)]
        );

        open(&mut session, 0.9);
        draw(&mut session, 1.0, click(margin));
        assert_eq!(session.menu, None);
        assert!(read_input(&session).is_empty(), "the letterbox is outside the picture");

        session.view_only = true;
        open(&mut session, 1.1);
        draw(&mut session, 1.2, click(target));
        assert_eq!(session.menu, None);
        assert!(read_input(&session).is_empty(), "view only blocks remote input");

        session.view_only = false;
        let output = open(&mut session, 1.3);
        let fullscreen = visible_text(&output, "全屏").unwrap().center();
        let output = draw(&mut session, 1.4, click(fullscreen));
        assert_eq!(session.menu, None);
        assert!(output.viewport_output[&ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::Fullscreen(true)));
        assert!(read_input(&session).is_empty(), "full screen is a local button");

        session.input.suspend(session.handle.as_ref());
        let stale = || vec![
            Event::Paste("old clipboard input".into()),
            Event::Ime(egui::ImeEvent::Commit("旧".into())),
            Event::Key {
                key: egui::Key::A,
                physical_key: Some(egui::Key::A),
                pressed: true,
                repeat: true,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        for (time, gesture) in [
            (1.5, click(target)),
            (1.6, vec![]),
            (1.7, click(target)),
            (1.8, vec![]),
        ] {
            let mut events = stale();
            events.extend(gesture);
            draw(&mut session, time, events);
        }
        assert!(read_input(&session).is_empty(), "the recovery passes and rearm click are local");
        draw(&mut session, 1.9, click(target));
        assert_eq!(
            read_input(&session),
            [Move(200, 450), Button(true), Move(200, 450), Button(false)]
        );
    }

    #[test]
    fn unfocused_canvas_scrolls_without_sending_keys_or_activating_the_window() {
        use rcremote::proto::{MsgType, Reader};
        let (mut session, mut peer, _relay) = live_relay_session();
        let ctx = Context::default();
        session.texture.handle = Some(ctx.load_texture(
            "hover-test", egui::ColorImage::new([1, 1], Color32::WHITE), Default::default(),
        ));
        session.size = [401, 301];
        session.screen_size = session.size;
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(401.0, 301.0));
        let draw = |session: &mut Session, mode, events| {
            let _ = ctx.run(RawInput {
                screen_rect: Some(screen), focused: false, events, ..Default::default()
            }, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    session.picture(ui, mode, Rect::NOTHING, false);
                });
            });
        };
        let scroll = || vec![
            Event::PointerMoved(screen.center()),
            Event::Text("private".into()),
            Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line, delta: egui::vec2(0.0, -1.0),
                modifiers: egui::Modifiers::NONE,
            },
        ];
        draw(&mut session, CanvasInput::Enabled, vec![]);
        draw(&mut session, CanvasInput::Enabled, scroll());
        draw(&mut session, CanvasInput::PressToFocus, scroll());
        session.view_only = true;
        draw(&mut session, CanvasInput::Enabled, scroll());
        session.handle.as_ref().unwrap().select_monitor(u8::MAX);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut moved = false;
        let mut wheels = 0;
        loop {
            let packet = peer.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap().expect("missing input marker");
            let mut data = Reader::new(&packet.payload);
            match MsgType::from_u16(packet.msg_type) {
                Some(MsgType::SelectMonitor) if packet.payload == [u8::MAX] => break,
                Some(MsgType::MouseMove) => {
                    assert_eq!((data.i32().unwrap(), data.i32().unwrap()), (200, 150));
                    moved = true;
                }
                Some(MsgType::MouseWheel) => {
                    assert!(moved);
                    assert_eq!((data.i16().unwrap(), data.u8().unwrap()), (-120, 0));
                    wheels += 1;
                }
                Some(MsgType::WindowFocus | MsgType::MouseButton | MsgType::KeyEvent) => panic!("focus leak"),
                _ => {}
            }
        }
        assert_eq!(wheels, 1);
    }

    #[cfg(windows)]
    #[test]
    fn window_caption_and_local_ime_keep_press_and_composition_off_the_wire() {
        use egui::{ImeEvent, Key, Modifiers};
        use rcremote::proto::{MsgType, Reader};

        #[derive(Debug, PartialEq, Eq)]
        enum Input {
            Mouse(MsgType),
            Key(u16, bool),
            Text(String),
        }

        let (mut session, mut peer, _relay) = live_relay_session();
        let ctx = Context::default();
        ctx.set_embed_viewports(false);
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 640.0));
        session.window_view.test_select(1);
        assert!(session.window_view.surface(1, 41, "Codex".into()));
        session.screen_size = [900, 640];
        let picture = synthetic_frame(900, 640, 0, 41, 58);
        session.present(&ctx, &picture);

        let draw = |session: &mut Session, events| {
            ctx.run(RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    session.window_picture_ready(ctx, &picture);
                    session.picture(ui, CanvasInput::Enabled, Rect::NOTHING, false);
                });
            })
        };
        let mut wire = |session: &Session| {
            session.handle.as_ref().unwrap().select_monitor(u8::MAX);
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut input = Vec::new();
            while let Some(packet) = peer.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap() {
                match MsgType::from_u16(packet.msg_type).unwrap() {
                    MsgType::SelectMonitor if packet.payload == [u8::MAX] => return input,
                    MsgType::WindowInput => {
                        let mut reader = Reader::new(&packet.payload);
                        let kind = MsgType::from_u16(reader.u16().unwrap()).unwrap();
                        let _sequence = reader.u32().unwrap();
                        match kind {
                            MsgType::KeyEvent if reader.u8().unwrap() == 0 => {
                                input.push(Input::Key(reader.u16().unwrap(), reader.u8().unwrap() != 0));
                            }
                            MsgType::KeyEvent => {
                                let bytes = reader.u32().unwrap();
                                let units: Vec<_> = (0..bytes / 2).map(|_| reader.u16().unwrap()).collect();
                                input.push(Input::Text(String::from_utf16(&units).unwrap()));
                            }
                            MsgType::MouseMove | MsgType::MouseButton => input.push(Input::Mouse(kind)),
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            panic!("input marker did not reach the loopback peer");
        };

        let output = draw(&mut session, vec![]);
        let texture = session.texture.handle.as_ref().unwrap().id();
        let area = output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Mesh(mesh) if mesh.texture_id == texture => Some(mesh.calc_bounds()),
            _ => None,
        }).unwrap();
        let seam = egui::pos2(area.center().x, area.top() + 52.0);
        let body = area.center();
        let drag = draw(&mut session, vec![Event::PointerMoved(seam), pointer(seam, true)]);
        assert!(drag.viewport_output[&ViewportId::ROOT].commands.contains(&egui::ViewportCommand::StartDrag));
        draw(&mut session, vec![Event::PointerMoved(body)]);
        draw(&mut session, vec![pointer(body, false)]);
        assert!(wire(&session).is_empty());

        draw(&mut session, vec![pointer(body, true), pointer(body, false)]);
        assert!(wire(&session).contains(&Input::Mouse(MsgType::MouseButton)));

        let key = |key, pressed, modifiers| Event::Key {
            key, pressed, modifiers, physical_key: Some(key), repeat: false,
        };
        let plain = |k, pressed| key(k, pressed, Modifiers::NONE);
        // A key arriving a UI frame before IME starts must never leak to the host.
        draw(&mut session, vec![plain(Key::D, true)]);
        assert!(wire(&session).is_empty());
        draw(&mut session, vec![
            Event::Ime(ImeEvent::Enabled),
            Event::Ime(ImeEvent::Preedit("da".into())),
            plain(Key::ArrowDown, true), plain(Key::ArrowDown, false),
            plain(Key::D, false), plain(Key::Space, true),
            Event::Ime(ImeEvent::Commit("打字".into())),
            plain(Key::Space, false), Event::Ime(ImeEvent::Disabled),
        ]);
        assert_eq!(wire(&session), [Input::Text("打字".into())]);

        let ctrl = Modifiers { ctrl: true, command: true, ..Modifiers::NONE };
        draw(&mut session, vec![
            plain(Key::A, true), Event::Text("a".into()),
            plain(Key::A, true), Event::Text("a".into()), plain(Key::A, false),
            plain(Key::Backspace, true), plain(Key::Backspace, false),
            key(Key::A, true, ctrl), key(Key::A, false, ctrl),
            plain(Key::D, true), Event::Text("d".into()), plain(Key::D, false),
        ]);
        assert_eq!(wire(&session), [
            Input::Text("a".into()), Input::Text("a".into()),
            Input::Key(0x08, true), Input::Key(0x08, false),
            Input::Key(0x11, true), Input::Key(0x41, true), Input::Key(0x41, false), Input::Key(0x11, false),
            Input::Text("d".into()),
        ]);
    }

    #[cfg(windows)]
    #[test]
    fn presentation_controls_disable_modes_without_hardware_video() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let mut session = Session::new(1, "test".into());
        session.view_only = true;
        session.size = [1280, 720];
        let draw = |session: &mut Session, time, events| {
            ctx.run(RawInput { time: Some(time), events, ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| session.presentation_controls(ui));
            })
        };
        let output = draw(&mut session, 0.0, vec![]);
        for (index, name) in ["垂直同步", "运动补帧", "FSR 1 超分"].into_iter().enumerate() {
            let position = visible_text(&output, name).unwrap().center();
            let time = index as f64 + 1.0;
            draw(&mut session, time, vec![Event::PointerMoved(position), pointer(position, true)]);
            draw(&mut session, time + 0.01, vec![pointer(position, false)]);
        }
        let hover = draw(&mut session, 6.0, vec![]);
        assert!(visible_text(&hover, "需要 GPU 硬件解码").is_some());
        assert!(!session.synchronized_video);
        assert!(session.interpolate_video && session.upscale_video);
    }

    #[test]
    fn video_codec_menu_shows_disabled_av1_and_nests_true_color() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let mut session = Session::new(1, "test".into());
        session.route = Some(TransportKind::Direct);
        session.menu = Some(Section::VideoCodec);
        let draw = |session: &mut Session, time, events| {
            ctx.run(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(640.0, 480.0))),
                    events,
                    ..Default::default()
                },
                |ctx| assert!(!session.draw(ctx, None)),
            )
        };
        draw(&mut session, 0.0, vec![]);
        let output = draw(&mut session, 0.2, vec![]);
        for label in [
            "自动选择",
            "H.264 硬件编码",
            "HEVC 硬件编码",
            "差分压缩",
            "等待画面",
            "AV1",
        ] {
            assert!(visible_text(&output, label).is_some(), "{label}");
        }
        let position = visible_text(&output, "HEVC 硬件编码").unwrap().center();
        draw(&mut session, 0.3, vec![Event::PointerMoved(position), pointer(position, true)]);
        draw(&mut session, 0.4, vec![pointer(position, false)]);
        assert_eq!(session.preferred_video_mode, VideoMode::Auto);
        let av1 = visible_text(&output, "AV1").unwrap().center();
        draw(&mut session, 0.41, vec![Event::PointerMoved(av1)]);
        draw(&mut session, 1.3, vec![]);
        let hover = draw(&mut session, 1.5, vec![]);
        assert!(visible_text(&hover, "连接后检查编码支持。").is_some());
        draw(&mut session, 1.6, vec![pointer(av1, true)]);
        draw(&mut session, 1.7, vec![pointer(av1, false)]);
        assert_eq!(session.preferred_video_mode, VideoMode::Auto);
        assert!(visible_text(&output, "24 位真彩色  关").is_none());
        let wheel = Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, -250.0), modifiers: egui::Modifiers::NONE };
        let mut scrolled = draw(&mut session, 1.8, vec![Event::PointerMoved(av1), wheel]);
        for tick in 1..=25 {
            scrolled = draw(&mut session, 1.8 + f64::from(tick) / 60.0, vec![]);
        }
        assert!(visible_text(&scrolled, "原始像素传输").is_some());
        let position = visible_text(&scrolled, "差分压缩").unwrap().center();
        draw(&mut session, 2.3, vec![Event::PointerMoved(position), pointer(position, true)]);
        draw(&mut session, 2.4, vec![pointer(position, false)]);
        let output = draw(&mut session, 2.5, vec![]);
        assert!(visible_text(&output, "24 位真彩色  关").is_some());
        assert!(visible_text(&output, "自适应桌面差分").is_some());
        assert!(visible_text(&output, "无损全 RGB").is_some());
        let position = visible_text(&output, "24 位真彩色  关").unwrap().center();
        draw(&mut session, 2.6, vec![Event::PointerMoved(position), pointer(position, true)]);
        draw(&mut session, 2.7, vec![pointer(position, false)]);
        assert!(!session.true_color);
    }

    #[test]
    fn tooltip_allows_selecting_the_next_row_switching_sections_and_dismissing() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let mut session = Session::new(1, "test".into());
        session.route = Some(TransportKind::Direct);
        session.menu = Some(Section::Quality);
        let draw = |s: &mut Session, time, events| {
            frame(&ctx, time, events, |ctx| {
                assert!(!s.draw(ctx, None));
            })
        };
        draw(&mut session, 0.0, vec![]);
        let menu = draw(&mut session, 0.2, vec![]);
        let pos = |label| visible_text(&menu, label).expect(label).center();
        draw(&mut session, 0.3, vec![Event::PointerMoved(pos("省流"))]);
        draw(&mut session, 1.2, vec![]);
        let output = draw(&mut session, 1.4, vec![]);
        let help = "优先节省带宽。默认使用标准色彩，带宽紧张时可加强压缩。";
        assert!(visible_text(&output, help).is_some());
        let click = |s: &mut Session, time, p| {
            draw(s, time, vec![Event::PointerMoved(p), pointer(p, true)]);
            draw(s, time + 0.05, vec![pointer(p, false)])
        };
        click(&mut session, 1.5, pos("清晰优先"));
        assert_eq!(session.profile, Profile::Sharp);
        let output = click(&mut session, 1.7, pos("码率"));
        assert_eq!(session.menu, Some(Section::Bitrate));
        assert!(visible_text(&output, "直连  不限码率").is_some());
        assert!(visible_text(&output, help).is_none());
        click(&mut session, 1.9, egui::pos2(444.0, 312.0));
        assert_eq!(session.menu, None);
        click(&mut session, 2.1, egui::pos2(416.0, 286.0));
        assert_eq!(session.menu, Some(Section::Display));
        draw(
            &mut session,
            2.3,
            vec![Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(session.menu, None);
        draw(
            &mut session,
            2.5,
            vec![Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(session.menu, Some(Section::Display));
    }

    #[test]
    fn disabled_file_row_explains_why_and_long_names_fit_the_column() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        ctx.enable_accesskit();
        let name = "下载 example-very-long-similar-report-name-for-april.pdf";
        let help = "等待当前传输完成，或先取消当前传输。";
        let mut target = Pos2::ZERO;
        let mut render = |time, events| {
            let output = frame(&ctx, time, events, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(135.0);
                        let response = MenuRow::default().show(ui, name, help, false, false);
                        assert!(!response.enabled() && !response.clicked());
                        assert!(response.rect.width() <= 135.5, "{:?}", response.rect);
                        target = response.rect.center();
                    });
                });
            });
            (target, output)
        };
        let (target, initial) = render(0.0, vec![]);
        let update = initial.platform_output.accesskit_update.unwrap();
        let node = &update.nodes.iter().find(|(_, node)| node.label() == Some(name)).unwrap().1;
        assert!(node.is_disabled());
        assert_eq!(node.description(), Some(help));
        render(0.1, vec![Event::PointerMoved(target)]);
        render(1.0, vec![]);
        let (_, output) = render(1.2, vec![]);
        assert!(visible_text(&output, help).is_some());
        render(1.4, vec![pointer(target, true)]);
        render(1.5, vec![pointer(target, false)]);
    }

    #[test]
    fn touch_and_keyboard_feedback_follow_only_the_active_row() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let mut rows = [Rect::NOTHING; 2];
        let mut activated = None;
        let mut render = |time, events| {
            let output = frame(&ctx, time, events, |ctx| {
                track_menu_navigation(ctx);
                egui::CentralPanel::default().show(ctx, |ui| {
                    for (i, label) in ["first", "second"].into_iter().enumerate() {
                        let r = MenuRow::default().show(ui, label, label, i == 0, true);
                        rows[i] = r.rect;
                        if r.clicked() {
                            activated = Some(i);
                        }
                    }
                });
            });
            (output, rows, activated)
        };
        let (_, rows, _) = render(0.0, vec![]);
        assert!(rows.iter().all(|r| r.height() >= 44.0));
        let pos = rows[0].right_center() - egui::vec2(4.0, 0.0);
        let fill = |output: &FullOutput, row| {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.rect == row => Some((rect.fill, rect.stroke.width)),
                _ => None,
            }).unwrap()
        };
        let (idle, _, _) = render(0.05, vec![]);
        assert_eq!(fill(&idle, rows[0]).0, menu::selected_surface(theme::palette()));
        assert_eq!(fill(&idle, rows[1]).0, theme::color(theme::palette().panel));
        let (hovered, _, action) = render(0.07, vec![Event::PointerMoved(pos)]);
        assert!(action.is_none());
        assert_ne!(fill(&hovered, rows[0]).0, fill(&idle, rows[0]).0);
        assert_eq!(fill(&hovered, rows[1]), fill(&idle, rows[1]));
        let touch = |phase| Event::Touch {
            device_id: egui::TouchDeviceId(1),
            id: egui::TouchId(1),
            phase,
            pos,
            force: None,
        };
        let (held, _, action) =
            render(0.1, vec![Event::PointerMoved(pos), touch(egui::TouchPhase::Start), pointer(pos, true)]);
        assert!(action.is_none());
        assert_eq!(fill(&held, rows[0]).1, 2.0);
        assert_eq!(fill(&held, rows[1]), fill(&idle, rows[1]));
        let (_, _, action) = render(0.2, vec![touch(egui::TouchPhase::End), pointer(pos, false)]);
        assert_eq!(action, Some(0));
        let key = |key| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (tab, _, _) = render(0.4, vec![key(egui::Key::Tab)]);
        assert_eq!(fill(&tab, rows[0]), fill(&idle, rows[0]));
        assert_eq!(fill(&tab, rows[1]).1, 2.0);
        let (_, _, action) = render(0.5, vec![key(egui::Key::Enter)]);
        assert_eq!(action, Some(1));
    }
}

#[cfg(windows)]
fn supports_display_goal(peer: Option<&PeerInfo>) -> bool {
    let Some(version) = peer.and_then(|peer| peer.version.as_deref()) else { return false };
    let mut parts = version.trim_start_matches('v').split('.');
    let mut next = || parts.next()?.parse::<u32>().ok();
    matches!((next(), next(), next()), (Some(a), Some(b), Some(c)) if (a,b,c) >= (1,9,25))
}

#[cfg(all(test, windows))]
#[test]
fn adaptive_stream_rates_require_a_separate_display_goal() {
    assert!(!supports_display_goal(None));
    for (version, supported) in [("1.9.24", false), ("1.9.25", true), ("1.10.0", true), ("unknown", false)] {
        assert_eq!(supports_display_goal(Some(&PeerInfo::new(version.into(), 1))), supported);
    }
}
