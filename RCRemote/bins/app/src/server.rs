//! 被控端服务：QUIC 监听、握手鉴权、会话管理、输入/剪贴板/文件传输
//!
//! 线程模型：
//!   会话鉴权后拆分控制与画面推送。协商批量流的会话另有文件与剪贴板线程。

use crate::device::{self, Direction};
use crate::telemetry::{HostTimings, Timing};
use crate::transfer::{self, Reply};
#[cfg(test)]
use crate::transfer::DOWNLOAD_FLAG;
use rcremote::codec;
use rcremote::input::{HeldInput, InputInjector, KeyMsg, MouseMsg};
use rcremote::net::{Conn, ConnWriter};
use rcremote::peer::PeerInfo;
use rcremote::proto::*;
use rcremote::rate::adaptive::{Policy as MediaPolicy, Profile};
use rcremote::quic::{self, Admission};
use rcremote::transport::{ConnectAttempt, Transport, TransportKind};
use rcremote::util;
use rcremote::{info, warn2};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod bulk;
mod caret;
mod window_cursor;
pub(crate) mod input_elevation;

use crate::client::INPUT_ELEVATION_MISMATCH;

#[derive(Clone)]
pub struct ServerConfig {
    pub port: u16,
    pub token: Arc<Mutex<String>>,
    pub fps: u32,
    pub quality: u32,
    /// 码率上限（千比特/秒），0 = 不限
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: Option<u32>,
    pub media_policy: Option<MediaPolicy>,
    pub encrypt: bool,
    pub chunk_size: usize,
    pub max_clients: usize,
    /// 强制使用 GDI 采集（默认优先 DXGI）
    pub force_gdi: bool,
    /// 中继服务器地址（可选）：设置后主动连中继并登记房间，而非监听本地端口
    pub relay_addr: Option<String>,
    /// 中继房间号
    pub relay_room: Option<String>,
    pub controllers: Option<Arc<ActiveControllers>>,
    pub organization_grants: Option<Arc<crate::hub::DirectGrants>>,
    /// This process is the pre-login host: capture the Winlogon desktop with
    /// GDI and never attach the secure-desktop pipe client.
    pub prelogin: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: 9000,
            token: Arc::new(Mutex::new(String::new())),
            fps: 30,
            quality: 78,
            bitrate_kbps: 20_000,
            max_bitrate_kbps: None,
            media_policy: None,
            encrypt: true,
            chunk_size: 96 * 1024,
            max_clients: 4,
            force_gdi: false,
            relay_addr: None,
            relay_room: None,
            controllers: None,
            organization_grants: None,
            prelogin: false,
        }
    }
}

/// Set once by the pre-login host. Every session in this process captures the
/// Winlogon desktop with GDI and never attaches the secure-desktop pipe client.
static PRELOGIN: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_prelogin(enabled: bool) {
    if enabled {
        PRELOGIN_ENDED.store(false, Ordering::Release);
    }
    PRELOGIN.store(enabled, Ordering::Release);
}

pub(crate) fn is_prelogin() -> bool {
    PRELOGIN.load(Ordering::Acquire)
}

/// Set when the pre-login host hands over to the signed-in user's GUI. The
/// listener stops accepting and every controller session ends so the controller
/// reconnects to the GUI, which now owns the Hub device and the LAN port.
static PRELOGIN_ENDED: AtomicBool = AtomicBool::new(false);

pub(crate) fn end_prelogin() {
    PRELOGIN_ENDED.store(true, Ordering::Release);
}

fn prelogin_ended() -> bool {
    PRELOGIN.load(Ordering::Acquire) && PRELOGIN_ENDED.load(Ordering::Acquire)
}

#[derive(Default)]
pub struct ActiveControllers(Mutex<Vec<(u64, PeerInfo)>>);

impl ActiveControllers {
    pub fn status(&self) -> Option<String> {
        let peers = self.0.lock().unwrap();
        let (_, latest) = peers.last()?;
        let label = crate::connection::peer_line("主控端", latest, true);
        Some(if peers.len() == 1 { label } else { format!("{label} / {} 台在线", peers.len()) })
    }

    fn connected(&self, session: u64, peer: PeerInfo) -> ActiveController<'_> {
        self.0.lock().unwrap().push((session, peer));
        crate::gui::wake();
        ActiveController { controllers: self, session }
    }
}

struct ActiveController<'a> {
    controllers: &'a ActiveControllers,
    session: u64,
}

impl Drop for ActiveController<'_> {
    fn drop(&mut self) {
        self.controllers.0.lock().unwrap().retain(|(session, _)| *session != self.session);
        crate::gui::wake();
    }
}

#[derive(Default)]
pub struct Stats {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    /// 实测帧率（每秒刷新）
    pub real_fps: AtomicU64,
    /// 实测码率 kbps
    pub real_kbps: AtomicU64,
    /// 是否正被码率限制（1=是）
    pub limited: AtomicU64,
    host_timings: Mutex<HostTimings>,
}

impl Stats {
    pub fn set_host_timings(&self, timings: HostTimings) {
        *self.host_timings.lock().unwrap() = timings;
    }
}

// Windows shares key/button state across controllers. An empty owner set means
// an accepted press still needs a release, even after its session has gone away.
struct DesktopHolds {
    owners: BTreeMap<HeldInput, BTreeSet<u64>>,
    retrying: bool,
}

static DESKTOP_HOLDS: Mutex<DesktopHolds> = Mutex::new(DesktopHolds::new());
static BRIDGE_HOLDS: Mutex<BridgeInputHolds> = Mutex::new(BridgeInputHolds {
    epoch: None,
    holds: DesktopHolds::new(),
    retrying: false,
});
const RELEASE_RETRY_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputDesktop {
    Normal,
    Bridge(u64),
}

struct BridgeInputHolds {
    epoch: Option<u64>,
    holds: DesktopHolds,
    retrying: bool,
}

impl BridgeInputHolds {
    fn for_epoch(&mut self, epoch: Option<u64>) -> &mut DesktopHolds {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.holds = DesktopHolds::new();
        }
        &mut self.holds
    }

    fn ensure_retry_worker(&mut self) {
        if self.retrying || !self.holds.has_pending() {
            return;
        }
        self.retrying = true;
        std::thread::spawn(|| loop {
            {
                let mut secure = BRIDGE_HOLDS.lock().unwrap();
                let epoch = crate::secure_desktop::active_input_epoch();
                let holds = secure.for_epoch(epoch);
                let pending = epoch.is_some_and(|epoch| {
                    holds.retry_pending(|input| crate::secure_desktop::inject_held(epoch, input, false))
                });
                if !pending {
                    secure.retrying = false;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        });
    }
}

fn forward_bridge_input(epoch: u64, submit: impl FnOnce()) {
    let mut secure = BRIDGE_HOLDS.lock().unwrap();
    let active = crate::secure_desktop::active_input_epoch();
    if !secure.for_epoch(active).has_pending() && active == Some(epoch) {
        submit();
    }
}

impl DesktopHolds {
    const fn new() -> Self {
        Self {
            owners: BTreeMap::new(),
            retrying: false,
        }
    }

    fn update(
        &mut self,
        session: u64,
        input: HeldInput,
        down: bool,
        mut submit: impl FnMut(HeldInput, bool) -> bool,
    ) {
        if down {
            if self.owners.get(&input).is_some_and(BTreeSet::is_empty) && submit(input, false) {
                self.owners.remove(&input);
            }
            if submit(input, true) {
                self.owners.entry(input).or_default().insert(session);
            }
        } else if let Some(owners) = self.owners.get_mut(&input) {
            if owners.remove(&session) && owners.is_empty() && submit(input, false) {
                self.owners.remove(&input);
            }
        }
    }

    fn release_session(&mut self, session: u64, mut release: impl FnMut(HeldInput) -> bool) {
        self.owners.retain(|input, owners| {
            !(owners.remove(&session) && owners.is_empty() && release(*input))
        });
    }

    fn retry_pending(&mut self, mut release: impl FnMut(HeldInput) -> bool) -> bool {
        self.owners.retain(|input, owners| !owners.is_empty() || !release(*input));
        self.has_pending()
    }

    fn holds_modifier(&self, session: u64, left: u16, right: u16) -> bool {
        [left, right].into_iter().filter_map(HeldInput::from_vk).any(|input| {
            self.owners.get(&input).is_some_and(|owners| owners.contains(&session))
        })
    }

    fn has_pending(&self) -> bool {
        self.owners.values().any(BTreeSet::is_empty)
    }

    fn ensure_retry_worker(&mut self) {
        if self.retrying || !self.has_pending() {
            return;
        }
        self.retrying = true;
        std::thread::spawn(|| loop {
            {
                let mut holds = DESKTOP_HOLDS.lock().unwrap();
                if util::is_shutdown() || !holds.retry_on_input_desktop() {
                    holds.retrying = false;
                    break;
                }
            }
            std::thread::sleep(RELEASE_RETRY_INTERVAL);
        });
    }

    fn retry_on_input_desktop(&mut self) -> bool {
        let pending = self.has_pending();
        if pending && crate::capture::is_input_desktop().unwrap_or(false) {
            self.retry_pending(|input| InputInjector::inject_held(input, false))
        } else {
            pending
        }
    }
}

fn submit_held_input(input: HeldInput, down: bool) -> bool {
    crate::capture::is_input_desktop().unwrap_or(false) && InputInjector::inject_held(input, down)
}

fn release_held_input(input: HeldInput) -> bool {
    submit_held_input(input, false)
}

#[derive(Clone, Copy)]
struct VideoCodecs {
    raw: bool,
    h264: bool,
    hevc: bool,
    av1: bool,
    full_chroma: u8,
}

impl VideoCodecs {
    fn for_transport(kind: TransportKind, h264: bool, hevc: bool, av1: bool) -> Self {
        Self { raw: kind == TransportKind::Direct, h264, hevc, av1, full_chroma: 0 }
    }

    fn supports(self, mode: u8) -> bool {
        match mode {
            VIDEO_CODEC_DESKTOP | VIDEO_CODEC_LOSSLESS => true,
            VIDEO_CODEC_RAW => self.raw,
            VIDEO_CODEC_H264 => self.h264,
            VIDEO_CODEC_HEVC => self.hevc,
            VIDEO_CODEC_AV1 => self.av1,
            VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444 => self.full_chroma & (1 << mode) != 0,
            _ => false,
        }
    }
}

#[cfg(test)]
#[test]
fn host_video_codecs_gate_raw_by_transport_and_hardware_by_capability() {
    for kind in [TransportKind::Direct, TransportKind::Relay, TransportKind::UdpPunch] {
        let codecs = VideoCodecs::for_transport(kind, false, true, true);
        assert_eq!(codecs.supports(VIDEO_CODEC_RAW), kind == TransportKind::Direct);
        assert!(codecs.supports(VIDEO_CODEC_DESKTOP));
        assert!(codecs.supports(VIDEO_CODEC_LOSSLESS));
        assert!(codecs.supports(VIDEO_CODEC_HEVC));
        assert!(codecs.supports(VIDEO_CODEC_AV1));
        assert!(!VideoCodecs::for_transport(kind, true, true, false).supports(VIDEO_CODEC_AV1));
        assert!(!codecs.supports(VIDEO_CODEC_H264));
        assert!(!codecs.supports(u8::MAX));
    }
}

pub struct SessionState {
    pub display_goal: Option<u32>,
    pub quality: u32,
    pub fps: u32,
    /// 码率上限 kbps，0 = 不限
    pub bitrate_kbps: u32,
    max_bitrate_kbps: Option<u32>,
    pub monitor: usize,
    pub display_request: Option<(u8, crate::display::Resolution)>,
    pub true_color: bool,
    pub hardware_video: bool,
    pub(crate) hevc: bool,
    pub(crate) av1: bool,
    pub(crate) desktop_codec: u8,
    video_codecs: VideoCodecs,
    peer_video_decoders: u8,
    pub(crate) video_codec_revision: u32,
    pub(crate) video_codec_request: u32,
    pub stream_profile: Option<Profile>,
    lock_after_disconnect: bool,
    pub want_keyframe: bool,
    pub paused: bool,
    pub injector: InputInjector,
    pub(crate) last_motion: Option<Instant>,
    last_window_click_rejected: Option<Instant>,
    input_session: u64,
    desktop_input_blocked: bool,
    pub(crate) desktop_interrupted_by_input: bool,
    pub origin: (i32, i32),
    pub size: (i32, i32),
    pub alive: Arc<AtomicBool>,
    windows: WindowsSession,
}

#[derive(Default)]
struct WindowsSession {
    available: bool,
    catalog: Vec<(u32, crate::window_capture::Window)>,
    next_id: u32,
    request: u32,
    pub(crate) pending: Option<Option<crate::window_capture::Window>>,
    scoped: bool,
    surface: Option<(u32, crate::window_capture::Window)>,
    secure_surface: Option<(u32, u64)>,
    pointer: Option<windows::Win32::Foundation::POINT>,
    input_scope: Option<u32>,
    workspace: bool,
    extra: std::collections::BTreeMap<u32, crate::window_capture::Window>,
    extra_surfaces: std::collections::BTreeMap<u32, window_workspace::Surface>,
}

#[path = "server/window_workspace.rs"]
mod window_workspace;

impl SessionState {
    pub(crate) fn workspace_bitrate(&self) -> (u32, u32) {
        let cap = self.bitrate_kbps;
        if self.windows.extra.is_empty() { return (cap, 0); }
        if cap == 0 { return (0, 12_000); }
        let extra = (cap / 2).clamp(1, 12_000);
        (cap.saturating_sub(extra).max(1), extra)
    }

    pub(crate) fn take_window_selection(&mut self) -> Option<(u32, Option<crate::window_capture::Window>)> {
        self.windows.pending.take().map(|target| (self.windows.request, target))
    }

    pub(crate) fn set_window_surface(&mut self, request: u32, epoch: u32, target: Option<crate::window_capture::Window>, secure: Option<u64>) {
        if request == 0 || request != self.windows.request || self.windows.pending.is_some() {
            return;
        }
        if self.windows.surface.is_some_and(|(old_epoch, _)| self.windows.input_scope == Some(old_epoch)) {
            self.change_input_scope(None);
        }
        self.windows.scoped = target.is_some() || secure.is_some();
        self.windows.surface = target.map(|window| (epoch, window));
        self.windows.secure_surface = secure.map(|desktop| (epoch, desktop));
    }

    pub(crate) fn clear_window_surface(&mut self) {
        self.windows.secure_surface = None;
        if self.windows.scoped {
            if self.windows.surface.take().is_some_and(|(epoch, _)| self.windows.input_scope == Some(epoch)) {
                self.change_input_scope(None);
            }
        }
    }

    fn accepts_input_scope(&self, epoch: Option<u32>) -> bool {
        if self.is_scoped_secure_input(epoch) {
            return true;
        }
        match epoch {
            Some(epoch) => self.window_input(epoch).is_some() && !crate::secure_desktop::secure_active(),
            None => !self.windows.scoped,
        }
    }

    fn is_scoped_secure_input(&self, epoch: Option<u32>) -> bool {
        self.windows.secure_surface.is_some_and(|(surface, desktop)| {
            epoch == Some(surface) && crate::secure_desktop::active_secure_epoch() == Some(desktop)
        })
    }

    fn resolve_input_scope(&self, scope: Option<u32>, desktop: Option<InputDesktop>) -> Option<Option<u32>> {
        if let Some((epoch, secure)) = self.windows.secure_surface.filter(|(epoch, _)| scope == Some(*epoch)) {
            return (desktop == Some(InputDesktop::Bridge(secure)) && self.is_scoped_secure_input(Some(epoch)))
                .then_some(None);
        }
        self.accepts_input_scope(scope).then_some(scope)
    }

    fn window_input(&self, epoch: u32) -> Option<window_workspace::Surface> {
        if let Some((current, window)) = self.windows.surface.filter(|(current, _)| *current == epoch) {
            return Some(window_workspace::Surface { epoch: current, window, size: self.size });
        }
        self.windows.extra_surfaces.values().find(|surface| surface.epoch == epoch).copied()
    }

    fn change_input_scope(&mut self, scope: Option<u32>) {
        if self.windows.input_scope != scope {
            self.release_desktop_input();
            self.windows.pointer = None;
            self.windows.input_scope = scope;
        }
    }

    fn window_bounds(&self, scope: u32) -> Option<(crate::window_capture::Window, windows::Win32::Foundation::RECT)> {
        let window_workspace::Surface { window, size, .. } = self.window_input(scope)?;
        let bounds = window.bounds()?;
        ((bounds.right - bounds.left, bounds.bottom - bounds.top) == size).then_some((window, bounds))
    }

    fn pointer_in_window(&self, scope: u32) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut cursor = windows::Win32::Foundation::POINT::default();
        (unsafe { GetCursorPos(&mut cursor).is_ok() })
            && self.window_pointer_matches(scope, cursor)
    }

    fn window_pointer_matches(&self, scope: u32, cursor: windows::Win32::Foundation::POINT) -> bool {
        let Some((window, bounds)) = self.window_bounds(scope) else { return false };
        self.windows.pointer.is_some_and(|point| point.x.abs_diff(cursor.x) <= 2 && point.y.abs_diff(cursor.y) <= 2)
            && (bounds.left..bounds.right).contains(&cursor.x)
            && (bounds.top..bounds.bottom).contains(&cursor.y)
            && window.under_pointer(cursor)
    }

    fn inject_pointer(&mut self, desktop: InputDesktop, point: (i32, i32)) {
        let (x, y, w, h) = crate::capture::virtual_bounds();
        let input = MouseMsg::Move { x: point.0 - x, y: point.1 - y, abs: true, w, h };
        match desktop {
            InputDesktop::Bridge(epoch) => forward_bridge_input(epoch, || {
                if crate::secure_desktop::inject_mouse(epoch, input) {
                    self.last_motion = Some(Instant::now());
                }
            }),
            InputDesktop::Normal => {
                self.injector.inject_mouse(input);
                self.last_motion = Some(Instant::now());
            }
        }
    }

    fn prepare_window_click(&mut self, desktop: InputDesktop, scope: u32) -> bool {
        if self.pointer_in_window(scope) {
            return true;
        }
        let (Some(point), Some((window, bounds))) =
            (self.windows.pointer, self.window_bounds(scope))
        else {
            return false;
        };
        if !(bounds.left..bounds.right).contains(&point.x) || !(bounds.top..bounds.bottom).contains(&point.y) {
            return false;
        }
        window.activate(false);
        if !window.under_pointer(point) {
            return false;
        }
        // Bridge motion is queued on its own thread. Position the pointer on
        // the verified Default desktop before reading it back, and keep the
        // matching move ordered ahead of the button in the bridge queue.
        if matches!(desktop, InputDesktop::Bridge(_)) {
            use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;
            if crate::secure_desktop::secure_active()
                || !crate::capture::is_input_desktop().unwrap_or(false)
                || unsafe { SetCursorPos(point.x, point.y) }.is_err()
            {
                return false;
            }
        }
        self.inject_pointer(desktop, (point.x, point.y));
        self.pointer_in_window(scope)
    }

    pub(crate) fn block_desktop_input(&mut self) {
        self.desktop_input_blocked = true;
        self.release_desktop_input();
    }

    pub(crate) fn resume_desktop_input(&mut self) -> bool {
        if self.paused || !self.alive.load(Ordering::Acquire) {
            self.block_desktop_input();
            return false;
        }
        if crate::secure_desktop::secure_active() {
            self.desktop_input_blocked = false;
            return true;
        }
        if self.desktop_interrupted_by_input || !crate::capture::is_input_desktop().unwrap_or(false)
        {
            return false;
        }
        DESKTOP_HOLDS.lock().unwrap().retry_on_input_desktop();
        self.desktop_input_blocked = false;
        true
    }

    fn input_desktop(&mut self) -> Option<InputDesktop> {
        if self.paused || !self.alive.load(Ordering::Acquire) {
            self.block_desktop_input();
            return None;
        }
        if self.desktop_input_blocked {
            return None;
        }
        let normal = crate::capture::is_input_desktop().unwrap_or(false);
        if let Some(epoch) = crate::secure_desktop::active_input_epoch()
            .filter(|_| normal || crate::secure_desktop::secure_active())
        {
            self.release_normal_input();
            return Some(InputDesktop::Bridge(epoch));
        }
        if normal {
            // A connected bridge may be between desktop announcements. Do not
            // briefly inject through the GUI and split a key chord across routes.
            if crate::secure_desktop::connected() {
                return None;
            }
            self.release_bridge_input();
            return Some(InputDesktop::Normal);
        }
        // Input can observe a switch before capture does.
        self.desktop_interrupted_by_input = true;
        self.block_desktop_input();
        None
    }

    fn update_held_input(&self, desktop: InputDesktop, input: HeldInput, down: bool) {
        match desktop {
            InputDesktop::Normal => {
                let mut holds = DESKTOP_HOLDS.lock().unwrap();
                holds.update(self.input_session, input, down, submit_held_input);
                holds.ensure_retry_worker();
            }
            InputDesktop::Bridge(epoch) => {
                let mut secure = BRIDGE_HOLDS.lock().unwrap();
                let active = crate::secure_desktop::active_input_epoch();
                let holds = secure.for_epoch(active);
                if active == Some(epoch) && (!down || !holds.has_pending()) {
                    holds.update(self.input_session, input, down, |input, down| {
                        crate::secure_desktop::inject_held(epoch, input, down)
                    });
                    secure.ensure_retry_worker();
                }
            }
        }
    }

    fn holds_modifier(&self, left: u16, right: u16) -> bool {
        if let Some(epoch) = crate::secure_desktop::active_input_epoch() {
            let mut bridge = BRIDGE_HOLDS.lock().unwrap();
            return bridge.for_epoch(Some(epoch)).holds_modifier(self.input_session, left, right);
        }
        DESKTOP_HOLDS.lock().unwrap().holds_modifier(self.input_session, left, right)
    }

    fn release_desktop_input(&self) {
        self.release_bridge_input();
        self.release_normal_input();
    }

    fn release_bridge_input(&self) {
        let mut secure = BRIDGE_HOLDS.lock().unwrap();
        let active = crate::secure_desktop::active_input_epoch();
        let holds = secure.for_epoch(active);
        if let Some(epoch) = active {
            holds.release_session(self.input_session, |input| {
                crate::secure_desktop::inject_held(epoch, input, false)
            });
            secure.ensure_retry_worker();
        }
    }

    fn release_normal_input(&self) {
        let mut holds = DESKTOP_HOLDS.lock().unwrap();
        holds.release_session(self.input_session, release_held_input);
        holds.ensure_retry_worker();
    }
}

struct Download {
    id: u32,
    cancelled: Arc<AtomicBool>,
    replies: Sender<Reply>,
}

pub fn run(cfg: Arc<ServerConfig>) -> Result<(), String> {
    // 启动 UAC 安全桌面桥接客户端（服务未安装时低频重试，几乎不占资源）。
    // 预登录托管本身就是桥接进程，不连接自己的管道。
    if !is_prelogin() {
        crate::secure_desktop::ensure_started();
    }
    // ---- 中继模式：主动连中继并登记房间 ----
    if let (Some(relay_addr), Some(room)) = (&cfg.relay_addr, &cfg.relay_room) {
        info!("中继模式：连接 {relay_addr}");
        let mut attempt = 0u32;
        loop {
            match quic::relay::connect(
                relay_addr,
                room,
                None,
                true,
                &ConnectAttempt::default(),
                Duration::from_secs(15),
                |_| {},
            ) {
                Ok(t) => {
                    info!("已在中继登记，等待主控端接入…");
                    let result = handle_client(Box::new(t), "<relay>", cfg, |_| {});
                    // The one-shot relay host would otherwise exit with deferred releases.
                    while !util::is_shutdown() && DESKTOP_HOLDS.lock().unwrap().has_pending() {
                        std::thread::sleep(RELEASE_RETRY_INTERVAL);
                    }
                    return result;
                }
                Err(e) => {
                    attempt += 1;
                    if attempt > 10 {
                        return Err(format!("中继连接失败 {attempt} 次: {e}"));
                    }
                    warn2!("中继连接失败({attempt}): {e}，重试中…");
                    std::thread::sleep(Duration::from_millis(util::backoff_ms(attempt)));
                }
            }
        }
    }

    let listener = quic::Listener::bind(("0.0.0.0", cfg.port))
        .map_err(|e| format!("监听 0.0.0.0:{} 失败: {e}", cfg.port))?;
    run_listener(cfg, listener)
}

pub fn run_listener(cfg: Arc<ServerConfig>, listener: quic::Listener) -> Result<(), String> {
    // The GUI owns its listener and does not pass through run().
    if !is_prelogin() {
        crate::secure_desktop::ensure_started();
    }
    let addr = listener.local_addr().map_err(|error| error.to_string())?;
    info!("正在监听 UDP / QUIC {addr}");
    let active = Arc::new(AtomicU64::new(0));
    while !util::is_shutdown() && !prelogin_ended() {
        let Some(incoming) = listener.accept(Duration::from_millis(150)) else { continue };
        if active.load(Ordering::Acquire) as usize >= cfg.max_clients {
            incoming.refuse();
            continue;
        }
        let config = cfg.clone();
        let active = active.clone();
        active.fetch_add(1, Ordering::AcqRel);
        std::thread::spawn(move || {
            if let Ok((transport, admission)) = incoming.establish(TransportKind::Direct) {
                match admission {
                    Admission::Code => {
                        let peer = transport.peer().map(|address| address.to_string()).unwrap_or_default();
                        if let Err(error) = handle_client(Box::new(transport), &peer, config, |_| {}) {
                            warn2!("QUIC 会话 {peer} 结束：{error}");
                        }
                    }
                    Admission::Organization { id, proof } => {
                        if let Some(grants) = &config.organization_grants {
                            let _ = grants.serve_direct(transport, &id, &proof);
                        }
                    }
                }
            }
            active.fetch_sub(1, Ordering::AcqRel);
        });
    }
    if cfg.prelogin {
        listener.close();
        // Connections retain endpoint references. Let them release the socket
        // before the user process attempts to bind the same connection code.
        let deadline = Instant::now() + Duration::from_secs(4);
        while active.load(Ordering::Acquire) != 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    Ok(())
}

pub(crate) fn handle_client(
    transport: Box<dyn Transport>,
    peer_desc: &str,
    cfg: Arc<ServerConfig>,
    on_authenticated: impl FnOnce(&PeerInfo),
) -> Result<(), String> {
    handle_client_with_offer(transport, peer_desc, cfg, None, on_authenticated)
}

pub(crate) fn handle_client_with_offer(
    transport: Box<dyn Transport>,
    peer_desc: &str,
    cfg: Arc<ServerConfig>,
    offer_id: Option<&str>,
    on_authenticated: impl FnOnce(&PeerInfo),
) -> Result<(), String> {
    // Hub offers (direct, punched and relayed) can bypass both listener entry points.
    if !is_prelogin() {
        crate::secure_desktop::ensure_started();
    }
    // Input must be injected on the active Winlogon desktop.
    let _winlogon = if is_prelogin() {
        Some(crate::prelogin::Attached::attach().ok_or("无法附着登录桌面")?)
    } else {
        None
    };
    let mut conn = Conn::new(transport).map_err(|e| e.to_string())?;
    let _ = peer_desc;

    let started = Instant::now();
    let Some((peer, _lease)) = rcremote::session::authenticate_host_with_identity(
        &mut conn,
        &cfg.token,
        cfg.encrypt,
        device::key,
        |peer| device::register(peer, Direction::Inbound),
    )? else {
        return Ok(());
    };
    on_authenticated(&peer);
    let session = conn.session_id;
    let relay = conn.kind == rcremote::transport::TransportKind::Relay;
    static H264_ENCODER: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        crate::hardware_video::Encoder::new(1280, 720, 30, 3000).is_ok()
    });
    static HEVC_ENCODER: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        crate::hardware_video::hevc_available()
            && crate::hardware_video::Encoder::with_video_codec(1280, 720, 30, 3000, VIDEO_CODEC_HEVC).is_ok()
    });
    let mut video_codecs = VideoCodecs::for_transport(
        conn.kind,
        *H264_ENCODER,
        *HEVC_ENCODER,
        crate::hardware_video::av1_available(),
    );
    let peer_version = peer.version.as_deref().unwrap_or("unknown");
    info!("[host:{session:016x}] controller_version={peer_version} protocol={}", peer.protocol);
    let _controller = cfg.controllers.as_ref().map(|controllers| controllers.connected(session, peer));
    conn.send(&Frame::new(
        MsgType::DisplaySettingsAvailable,
        0,
        Vec::new(),
    ))
    .map_err(|error| error.to_string())?;
    let window_mode = !is_prelogin() && crate::window_capture::supported();
    if window_mode {
        conn.send(&Frame::new(MsgType::WindowList, 0, Vec::new()))
            .map_err(|error| error.to_string())?;
        conn.send(&Frame::new(MsgType::WindowWorkspace, 0, Vec::new()))
            .map_err(|error| error.to_string())?;
    }
    crate::full_chroma::wait_detection(std::time::Duration::from_secs(5));
    for codec in [VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444] {
        if crate::full_chroma::encode_available(codec) { video_codecs.full_chroma |= 1 << codec; }
    }
    conn.send(&Frame::new(MsgType::VideoCodec, 0, vec![VIDEO_CODEC_EPOCH, 0]))
        .map_err(|error| error.to_string())?;
    for mode in [VIDEO_CODEC_H264, VIDEO_CODEC_HEVC, VIDEO_CODEC_AV1, VIDEO_CODEC_H264_444, VIDEO_CODEC_AVC444, VIDEO_CODEC_RAW, VIDEO_CODEC_LOSSLESS] {
        if video_codecs.supports(mode) {
            conn.send(&Frame::new(MsgType::VideoCodec, 0, vec![mode]))
                .map_err(|error| error.to_string())?;
        }
    }
    info!("[host:{session:016x}] connected transport={:?} encrypted={} auth_ms={} fps={} bitrate_kbps={}",
        conn.kind, cfg.encrypt, started.elapsed().as_millis(), cfg.fps, cfg.bitrate_kbps);

    // ---- 会话状态 ----
    let alive = Arc::new(AtomicBool::new(true));
    let state = Arc::new(Mutex::new(SessionState {
        quality: cfg.quality,
        fps: cfg.fps,
        display_goal: None,
        bitrate_kbps: if relay { cfg.bitrate_kbps } else { 0 },
        max_bitrate_kbps: if relay { cfg.max_bitrate_kbps } else { Some(0) },
        monitor: 0,
        display_request: None,
        true_color: false,
        hardware_video: false,
        hevc: false,
        av1: false,
        peer_video_decoders: 0,
        video_codec_revision: 0,
        video_codec_request: 0,
        desktop_codec: VIDEO_CODEC_DESKTOP,
        video_codecs,
        stream_profile: conn.adaptive_viewport.then_some(Profile::Balanced),
        lock_after_disconnect: false,
        want_keyframe: true,
        paused: false,
        injector: InputInjector::new(),
        last_motion: None,
        last_window_click_rejected: None,
        input_session: session,
        desktop_input_blocked: false,
        desktop_interrupted_by_input: false,
        origin: (0, 0),
        size: crate::capture::GdiCapturer::virtual_desktop(),
        alive: alive.clone(),
        windows: WindowsSession { available: window_mode, ..Default::default() },
    }));

    let bulk_stream = conn.take_bulk();
    let (mut reader, writer) = conn.into_split();
    let writer = Arc::new(Mutex::new(writer));
    // The pre-login host is SYSTEM. File transfer and clipboard operations must
    // not inherit that authority, even when the controller has a valid code.
    let bulk = if is_prelogin() {
        drop(bulk_stream);
        None
    } else {
        bulk_stream.map(|(reader, bulk_writer)| {
            bulk::Worker::start(reader, bulk_writer, writer.clone(), alive.clone(), session)
        })
    };
    let mut legacy = (!is_prelogin() && bulk.is_none()).then(|| bulk::Traffic::new(session));
    let stats = Arc::new(Stats::default());

    let push_ctx = crate::push::PushCtx {
        cfg: cfg.clone(),
        state: state.clone(),
        writer: writer.clone(),
        stats: stats.clone(),
        session,
        relayed: relay,
        offer_id: offer_id.map(str::to_owned),
    };
    let capture_alive = alive.clone();
    let cap_thread = std::thread::spawn(move || {
        let result = crate::push::run(push_ctx);
        capture_alive.store(false, Ordering::Release);
        result
    });

    // ---- 控制接收主循环 ----
    let mut last_rx = Instant::now();
    let mut last_stat = Instant::now();
    let mut last_input_report = last_stat;
    let mut controls = 0;
    let mut caret = caret::Tracker::default();
    let mut window_cursor = window_cursor::Tracker::default();
    let mut input_elevation = input_elevation::Tracker::default();
    let mut audio = None;
    let mut dispatch = Timing::default();
    let mut input_window = Timing::default();
    let mut moves = 0;
    let mut desktop_blocked = 0;
    let mut rejection_notice = None::<Instant>;
    let mut rejected = 0u64;
    let reason = loop {
        if util::is_shutdown() {
            break "程序退出".to_string();
        }
        if prelogin_ended() {
            break "用户已登录，桌面进程接管".to_string();
        }
        if !alive.load(Ordering::Acquire) {
            break "采集结束".to_string();
        }
        let now = Instant::now();
        let input_elapsed = now.duration_since(last_input_report);
        if input_elapsed >= Duration::from_secs(2) {
            if input_window.count() != 0 || desktop_blocked != 0 {
                info!("[host:{session:016x}] input window_ms={} controls={} mouse_moves={moves} desktop_blocked={desktop_blocked} dispatch_ms={input_window} dispatch_p90_p99_ms={}",
                    input_elapsed.as_millis(), input_window.count(), input_window.tails());
                input_window = Timing::default();
                moves = 0;
                desktop_blocked = 0;
            }
            last_input_report = now;
        }
        if let Err(error) = caret.poll(&writer, &state) {
            break error.to_string();
        }
        if let Err(error) = window_cursor.poll(&writer, &state) {
            break error.to_string();
        }
        if let Some(legacy) = legacy.as_mut() {
            if let Err(error) = legacy.poll(&writer) {
                break error;
            }
        }
        match reader.recv() {
            Ok(Some(mut frame)) => {
                last_rx = Instant::now();
                if frame.uses_bulk_stream() {
                    if let Some(legacy) = legacy.as_mut() {
                        if let Err(error) = legacy.handle_legacy(frame, &writer) {
                            break error;
                        }
                    }
                    continue;
                }
                let scope = if frame.msg_type == MsgType::WindowInput as u16 {
                    let scope = frame.seq;
                    let mut reader = Reader::new(&frame.payload);
                    let (Ok(kind), Ok(seq)) = (reader.u16(), reader.u32()) else { continue };
                    if !matches!(MsgType::from_u16(kind), Some(MsgType::MouseMove | MsgType::MouseButton | MsgType::MouseWheel | MsgType::KeyEvent)) {
                        continue;
                    }
                    frame.msg_type = kind;
                    frame.seq = seq;
                    frame.payload.drain(..6);
                    Some(scope)
                } else {
                    None
                };
                let kind = MsgType::from_u16(frame.msg_type);
                if is_prelogin() && !prelogin_control_allowed(kind) {
                    continue;
                }
                if kind == Some(MsgType::WindowWorkspace) && frame.seq == 0 && frame.payload.is_empty() {
                    if window_mode && !state.lock().unwrap().windows.workspace {
                        if let Ok((extra_reader, extra_writer)) = reader.open_window_workspace(false) {
                            state.lock().unwrap().windows.workspace = true;
                            let state = state.clone();
                            std::thread::spawn(move || window_workspace::run(state, extra_reader, extra_writer));
                        }
                    }
                    continue;
                }
                let input = matches!(
                    kind,
                    Some(
                        MsgType::MouseMove
                            | MsgType::MouseButton
                            | MsgType::MouseWheel
                            | MsgType::KeyEvent
                    )
                );
                let started = Instant::now();
                let input_desktop = if input {
                    let mut state = state.lock().unwrap();
                    let Some(desktop) = state.accepts_input_scope(scope).then(|| state.input_desktop()).flatten() else {
                        desktop_blocked += 1;
                        continue;
                    };
                    Some(desktop)
                } else {
                    None
                };
                match kind {
                    Some(MsgType::ImeCaret) => {
                        caret.subscribe(&frame);
                        continue;
                    }
                    Some(MsgType::WindowCursor) => {
                        window_cursor.subscribe(&frame);
                        continue;
                    }
                    Some(MsgType::KeyEvent)
                        if !is_prelogin() && (bulk.is_none() || frame.seq != 0)
                            && matches!(frame.payload.as_slice(), [0, 0x56 | 0x2D, 0, 1]) =>
                    {
                        let (left, right) = if frame.payload[1] == 0x56 {
                            (0xA2, 0xA3) // Ctrl+V
                        } else {
                            (0xA0, 0xA1) // Shift+Insert
                        };
                        let paste = state.lock().unwrap().holds_modifier(left, right);
                        if let Some(bulk) = bulk.as_ref() {
                            if let Err(reason) = bulk.check_paste(frame.seq, paste) {
                                bulk.paste_error(frame.seq, reason);
                                continue;
                            }
                        } else if paste || frame.seq != 0 {
                            let result = if paste {
                                legacy.as_mut().unwrap().ready_to_paste(frame.seq)
                            } else {
                                Err("粘贴已取消：快捷键状态已更改。")
                            };
                            if let Err(reason) = result {
                                if let Err(error) = send_error(&writer, frame.seq, reason) {
                                    break error;
                                }
                                continue;
                            }
                        }
                    }
                    Some(MsgType::AudioMode) => {
                        if let [mode @ 0..=1] = frame.payload.as_slice() {
                            if let Some(previous) = audio.take() {
                                let previous: Arc<AtomicBool> = previous;
                                previous.store(false, Ordering::Release);
                            }
                            if *mode == 1 {
                                audio = Some(start_audio(writer.clone(), frame.seq, session));
                            }
                        }
                        continue;
                    }
                    _ => {}
                }
                InputInjector::take_rejected();
                if let Err(reason) = handle_control(frame, &state, &writer, session, input_desktop, scope, &mut input_elevation) {
                    break reason;
                }
                if input {
                    let missed = InputInjector::take_rejected();
                    if missed != 0 {
                        rejected += u64::from(missed);
                        if rejection_notice.is_none_or(|last| last.elapsed() >= Duration::from_secs(8)) {
                            rejection_notice = Some(Instant::now());
                            warn2!("[host:{session:016x}] input_rejected total={rejected}");
                            let mut message = Writer::new();
                            message.str(crate::client::INPUT_REJECTED);
                            let _ = writer.lock().unwrap().send(&Frame::new(MsgType::Error, 0, message.finish()));
                        }
                    }
                    controls += 1;
                    moves += u64::from(kind == Some(MsgType::MouseMove));
                    let elapsed = started.elapsed();
                    dispatch.record(elapsed);
                    input_window.record(elapsed);
                }
            }
            Ok(None) => {
                if last_rx.elapsed() > Duration::from_secs(20) {
                    break "心跳超时".to_string();
                }
            }
            Err(e) => break e.to_string(),
        }

        if last_stat.elapsed() >= Duration::from_secs(1) {
            if let Ok(mut tx) = writer.try_lock() {
                last_stat = Instant::now();
                let mut w = Writer::new();
                w.u64(stats.frames.load(Ordering::Relaxed));
                w.u64(stats.bytes.load(Ordering::Relaxed));
                w.u32(stats.real_fps.load(Ordering::Relaxed) as u32);
                w.u32(stats.real_kbps.load(Ordering::Relaxed) as u32);
                w.u8(stats.limited.load(Ordering::Relaxed) as u8);
                w.u64(0); // The legacy deferred-tile counter is always zero.
                w.u32(state.lock().unwrap().bitrate_kbps);
                let timings = *stats.host_timings.lock().unwrap();
                timings.write_stat_tail(&mut w);
                let _ = tx.send(&Frame::new(MsgType::Stat, 0, w.finish()));
            }
        }
    };

    alive.store(false, Ordering::Release);
    if let Some(bulk) = bulk.as_ref() {
        bulk.clear_paste();
    }
    state.lock().unwrap().block_desktop_input();
    if let Some(playing) = audio {
        playing.store(false, Ordering::Release);
    }
    drop(legacy);
    reader.shutdown();
    if state.lock().unwrap().lock_after_disconnect {
        let locked = unsafe { windows::Win32::System::Shutdown::LockWorkStation() }.is_ok();
        info!("[host:{session:016x}] lock_requested submitted={locked}");
    }
    if let Some(bulk) = bulk {
        bulk.join();
    }
    if let Ok(Err(e)) = cap_thread.join() {
        warn2!("[host:{session:016x}] stream_ended error={e}");
    }
    info!("[host:{session:016x}] disconnected seconds={:.1} frames={} controls={controls} input_dispatch_ms={dispatch} input_dispatch_p90_p99_ms={} reason={reason}",
        started.elapsed().as_secs_f64(), stats.frames.load(Ordering::Relaxed), dispatch.tails());
    Ok(())
}

fn prelogin_control_allowed(kind: Option<MsgType>) -> bool {
    matches!(kind, Some(MsgType::Ping | MsgType::Pong | MsgType::Disconnect
        | MsgType::MouseMove | MsgType::MouseButton | MsgType::MouseWheel | MsgType::KeyEvent
        | MsgType::SetQuality | MsgType::RequestKeyFrame | MsgType::VideoCodec
        | MsgType::SelectMonitor | MsgType::Stat))
}

#[cfg(test)]
#[test]
fn prelogin_disallows_system_file_clipboard_and_shell_operations() {
    assert!(prelogin_control_allowed(Some(MsgType::KeyEvent)));
    assert!(prelogin_control_allowed(Some(MsgType::SetQuality)));
    for denied in [MsgType::FileRequest, MsgType::FileOffer, MsgType::ClipboardSync,
                   MsgType::OpenDisplaySettings, MsgType::SetDisplayMode, MsgType::AudioMode] {
        assert!(!prelogin_control_allowed(Some(denied)));
    }
    assert!(!prelogin_control_allowed(None));
}

fn handle_control(
    f: Frame,
    state: &Arc<Mutex<SessionState>>,
    writer: &Mutex<ConnWriter>,
    session: u64,
    input_desktop: Option<InputDesktop>,
    input_scope: Option<u32>,
    input_elevation: &mut input_elevation::Tracker,
) -> Result<(), String> {
    let mt = match MsgType::from_u16(f.msg_type) {
        Some(m) => m,
        None => return Ok(()),
    };
    match mt {
        MsgType::WindowResize if f.payload.len() == 8 => {
            let mut wire = Reader::new(&f.payload);
            let (width, height) = (wire.u32()?, wire.u32()?);
            let target = {
                let s = state.lock().unwrap();
                s.window_input(f.seq)
                    .filter(|_| s.accepts_input_scope(Some(f.seq)))
            };
            if let Some(surface) = target.filter(|_| crate::capture::is_input_desktop().unwrap_or(false)) {
                surface.window.resize(width, height);
            }
        }
        MsgType::WindowFocus if f.payload.is_empty() => {
            let mut s = state.lock().unwrap();
            if s.window_input(f.seq).is_some()
                && s.accepts_input_scope(Some(f.seq))
                && s.input_desktop().is_some()
                && crate::capture::is_input_desktop().unwrap_or(false)
            {
                s.change_input_scope(Some(f.seq));
                if let Some(surface) = s.window_input(f.seq) {
                    surface.window.activate(false);
                }
            }
        }
        MsgType::WindowWorkspace if f.seq != 0 && matches!(f.payload.len(), 0 | 1 | 4) => {
            let mut s = state.lock().unwrap();
            if !s.windows.workspace { return Ok(()); }
            if f.payload.is_empty() {
                s.windows.extra.remove(&f.seq);
                window_workspace::remove_surface(&mut s, f.seq);
            } else if f.payload.as_slice() == [1] {
                if !crate::secure_desktop::secure_active() && s.input_desktop() == Some(InputDesktop::Normal) {
                    if let Some(window) = s.windows.extra.get(&f.seq).copied() { window.activate(true); }
                }
            } else if f.payload.len() == 4 && !s.windows.extra.contains_key(&f.seq) {
                let id = Reader::new(&f.payload).u32()?;
                let target = s.windows.catalog.iter().find(|(entry, _)| *entry == id).map(|(_, window)| *window);
                if let Some(window) = target.filter(|window| {
                    s.windows.extra.len() < crate::window_workspace::MAX_EXTRA_WINDOWS
                        && !s.windows.extra.values().any(|existing| existing == window)
                }) {
                    s.windows.extra.insert(f.seq, window);
                } else {
                    drop(s);
                    writer.lock().unwrap().send(&Frame::new(MsgType::WindowWorkspace, f.seq, vec![0]))
                        .map_err(|error| error.to_string())?;
                }
            }
        }
        MsgType::WindowList if f.seq == 1 && f.payload.is_empty() => {
            if !state.lock().unwrap().windows.available {
                return Ok(());
            }
            let entries = if crate::capture::is_input_desktop().unwrap_or(false) {
                crate::window_capture::catalog()
            } else {
                Vec::new()
            };
            let mut payload = Writer::new();
            payload.u16(entries.len() as u16);
            {
                let mut s = state.lock().unwrap();
                let previous = std::mem::take(&mut s.windows.catalog);
                for (window, title) in entries {
                    let id = previous.iter().find(|(_, entry)| *entry == window).map(|(id, _)| *id)
                        .unwrap_or_else(|| {
                            s.windows.next_id = s.windows.next_id.wrapping_add(1).max(1);
                            s.windows.next_id
                        });
                    s.windows.catalog.push((id, window));
                    payload.u32(id).str(&title);
                }
            }
            writer.lock().unwrap().send(&Frame::new(MsgType::WindowList, 1, payload.finish()))
                .map_err(|error| error.to_string())?;
        }
        MsgType::SelectWindow if f.seq != 0 && f.payload.len() == 4 => {
            let id = Reader::new(&f.payload).u32()?;
            let mut s = state.lock().unwrap();
            if !s.windows.available {
                return Ok(());
            }
            let target = s.windows.catalog.iter().find(|(entry, _)| *entry == id).map(|(_, window)| *window);
            if id != 0 && target.is_none() {
                drop(s);
                let mut payload = Writer::new();
                payload.u32(f.seq).str("");
                writer.lock().unwrap().send(&Frame::new(MsgType::WindowSurface, 0, payload.finish()))
                    .map_err(|error| error.to_string())?;
                return Ok(());
            }
            s.windows.request = f.seq;
            if !s.windows.scoped && s.windows.input_scope.is_none() {
                s.release_desktop_input();
            }
            s.windows.scoped = true;
            s.clear_window_surface();
            s.windows.pending = Some(target);
            s.display_request = None;
        }
        MsgType::Ping => {
            let _ = reply_ping(writer, f.seq);
        }
        MsgType::Pong => {}
        MsgType::OpenDisplaySettings if f.payload.is_empty() => {
            use windows::core::{w, PCWSTR};
            use windows::Win32::UI::Shell::ShellExecuteW;
            use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

            let result = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    w!("ms-settings:display"),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            if result.0 as isize <= 32 {
                warn2!(
                    "[host:{session:016x}] display_settings_failed code={}",
                    result.0 as isize
                );
                let mut message = Writer::new();
                message.str("无法打开远端 Windows 显示设置");
                writer
                    .lock()
                    .unwrap()
                    .send(&Frame::new(MsgType::Error, f.seq, message.finish()))
                    .map_err(|error| error.to_string())?;
            }
        }
        MsgType::MouseMove => {
            let mut r = Reader::new(&f.payload);
            let x = r.i32()?;
            let y = r.i32()?;
            let mut s = state.lock().unwrap();
            let Some(input_scope) = s.resolve_input_scope(input_scope, input_desktop) else { return Ok(()) };
            s.change_input_scope(input_scope);
            let (width, height) = s.window_input(input_scope.unwrap_or(0)).map_or(s.size, |surface| surface.size);
            let (origin_x, origin_y) = if let Some(scope) = input_scope {
                let Some((window, bounds)) = s.window_bounds(scope) else { return Ok(()) };
                let point = windows::Win32::Foundation::POINT {
                    x: bounds.left + x.clamp(0, width - 1),
                    y: bounds.top + y.clamp(0, height - 1),
                };
                s.windows.pointer = Some(point);
                if !window.under_pointer(point) {
                    return Ok(());
                }
                (bounds.left, bounds.top)
            } else {
                s.origin
            };
            let x = origin_x + x.clamp(0, width.saturating_sub(1).max(0));
            let y = origin_y + y.clamp(0, height.saturating_sub(1).max(0));
            if let Some(desktop) = s.input_desktop().filter(|desktop| Some(*desktop) == input_desktop) {
                if input_scope.is_none() {
                    s.windows.pointer = Some(windows::Win32::Foundation::POINT { x, y });
                }
                s.inject_pointer(desktop, (x, y));
            }
        }
        MsgType::MouseButton => {
            let mut r = Reader::new(&f.payload);
            let button = r.u8()?;
            let down = r.u8()? == 1;
            // Take the cursor hit before submitting the press, which can change the window.
            // The normal input gate below still runs before any injection or reporting.
            let elevation = if down && button <= 3 {
                input_elevation.sample(input_desktop, is_prelogin())
            } else {
                None
            };
            let mut s = state.lock().unwrap();
            let Some(input_scope) = s.resolve_input_scope(input_scope, input_desktop) else { return Ok(()) };
            s.change_input_scope(input_scope);
            if let Some(desktop) = s.input_desktop().filter(|desktop| Some(*desktop) == input_desktop) {
                if let Some(scope) = input_scope.filter(|_| down) {
                    if !s.prepare_window_click(desktop, scope) {
                        if s.last_window_click_rejected.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                            s.last_window_click_rejected = Some(Instant::now());
                            let geometry_current = s.window_bounds(scope).is_some();
                            rcremote::info!("[host:{session:016x}] window_click_rejected epoch={scope} geometry_current={geometry_current}");
                        }
                        return Ok(());
                    }
                }
                s.update_held_input(desktop, HeldInput::Button(button), down);
                drop(s);
                if let Some(elevation) = elevation {
                    input_elevation.report(elevation, session, writer);
                }
            }
        }
        MsgType::MouseWheel => {
            let mut r = Reader::new(&f.payload);
            let delta = r.i16()?;
            let horizontal = r.u8().unwrap_or(0) == 1;
            let msg = MouseMsg::Wheel { delta, horizontal };
            let mut s = state.lock().unwrap();
            let Some(input_scope) = s.resolve_input_scope(input_scope, input_desktop) else { return Ok(()) };
            s.change_input_scope(input_scope);
            if input_scope.is_some_and(|scope| !s.pointer_in_window(scope)) { return Ok(()); }
            match s.input_desktop().filter(|desktop| Some(*desktop) == input_desktop) {
                Some(InputDesktop::Bridge(epoch)) => forward_bridge_input(epoch, || {
                    crate::secure_desktop::inject_mouse(epoch, msg);
                }),
                Some(InputDesktop::Normal) => s.injector.inject_mouse(msg),
                None => {}
            }
        }
        MsgType::KeyEvent => {
            let mut r = Reader::new(&f.payload);
            let kind = r.u8()?;
            let mut s = state.lock().unwrap();
            let Some(input_scope) = s.resolve_input_scope(input_scope, input_desktop) else { return Ok(()) };
            s.change_input_scope(input_scope);
            let window_focused = input_scope.is_none_or(|scope| s.window_input(scope).is_some_and(|surface| surface.window.focused()));
            let Some(desktop) = s.input_desktop().filter(|desktop| Some(*desktop) == input_desktop) else {
                return Ok(());
            };
            if kind == 0 {
                let vk = r.u16()?;
                let down = r.u8()? == 1;
                if input_scope.is_some() && down &&
                    (!window_focused || matches!(vk, 0x5b | 0x5c)
                        || (matches!(vk, 0x09 | 0x1b) && s.holds_modifier(0xa4, 0xa5))
                        || (vk == 0x1b && s.holds_modifier(0xa2, 0xa3)))
                {
                    return Ok(());
                }
                if let Some(input) = HeldInput::from_vk(vk) {
                    s.update_held_input(desktop, input, down);
                }
            } else {
                if !window_focused {
                    return Ok(());
                }
                let n = r.u32()? as usize;
                let bytes = r.take(n)?;
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                match desktop {
                    InputDesktop::Bridge(epoch) => forward_bridge_input(epoch, || {
                        crate::secure_desktop::inject_unicode(epoch, &units);
                    }),
                    InputDesktop::Normal => s.injector.inject_key(KeyMsg::Unicode(units)),
                }
            }
        }
        MsgType::SetQuality => {
            let mut r = Reader::new(&f.payload);
            let q = r.u32()?.clamp(10, 100);
            let fps = r.u32().unwrap_or(30).clamp(1, 240);
            // 第三个字段是码率上限，旧客户端不发 —— 读不到就保持原值不动，
            // 这样 v1.0 的主控端连上来也不会把用户的限速设置清零。
            let bitrate = r.u32().ok().map(|v| v.min(1_000_000));
            let true_color = r.u8().ok().map(|mode| mode == 1);
            let lock_after_disconnect = r.u8().ok().map(|mode| mode == 1);
            let profile = r.u8().ok().and_then(Profile::from_wire);
            let mut s = state.lock().unwrap();
            if let Some(true_color) = true_color {
                s.want_keyframe |= s.true_color != true_color;
                s.true_color = true_color;
            }
            if let Some(lock) = lock_after_disconnect {
                s.lock_after_disconnect = lock;
            }
            if let Some(profile) = profile {
                s.stream_profile = Some(profile);
            }
            s.want_keyframe |= s.quality != q;
            s.quality = q;
            s.fps = fps;
            let display_hz = display_goal(s.display_goal, fps, r.u32().ok());
            s.display_goal = Some(display_hz);
            if let Some(b) = bitrate {
                s.bitrate_kbps = s.max_bitrate_kbps.map_or(b, |cap| if b == 0 { cap } else { b.min(cap) });
            }
            info!(
                "[host:{session:016x}] settings quality={q} fps={fps} display_hz={display_hz} bitrate={}",
                if s.bitrate_kbps == 0 {
                    "不限".to_string()
                } else {
                    format!("{}kbps", s.bitrate_kbps)
                }
            );
        }
        MsgType::RequestKeyFrame => {
            let mut state = state.lock().unwrap();
            state.want_keyframe = true;
            let video_session = session as u32;
            info!("video_keyframe_requested video_session=0x{video_session:08x} request={}", state.video_codec_request);
        }
        MsgType::VideoCodec => {
            if let [VIDEO_DECODER_CAPABILITIES, decoders] = f.payload.as_slice() {
                let mut state = state.lock().unwrap();
                state.peer_video_decoders = decoders & VIDEO_DECODER_MASK;
                let video_session = session as u32;
                info!("peer_video_decoders video_session=0x{video_session:08x} decoder_mask={}", state.peer_video_decoders);
            } else if let [mode] = f.payload.as_slice() {
                let mut state = state.lock().unwrap();
                let accepted = state.video_codecs.supports(*mode)
                    && (!matches!(*mode, VIDEO_CODEC_AV1 | VIDEO_CODEC_H264_444 | VIDEO_CODEC_AVC444)
                        || state.peer_video_decoders & (1 << *mode) != 0);
                let chosen = if accepted { *mode } else { VIDEO_CODEC_DESKTOP };
                let hardware = matches!(chosen, VIDEO_CODEC_H264 | VIDEO_CODEC_HEVC | VIDEO_CODEC_AV1);
                let hevc = chosen == VIDEO_CODEC_HEVC;
                let av1 = chosen == VIDEO_CODEC_AV1;
                let desktop = if hardware { VIDEO_CODEC_DESKTOP } else { chosen };
                if (hardware, hevc, av1, desktop)
                    != (state.hardware_video, state.hevc, state.av1, state.desktop_codec)
                    || f.seq != state.video_codec_request || !accepted
                {
                    state.video_codec_revision = state.video_codec_revision.wrapping_add(1);
                    state.want_keyframe = true;
                }
                state.video_codec_request = f.seq;
                state.hardware_video = hardware;
                state.hevc = hevc;
                state.av1 = av1;
                state.desktop_codec = desktop;
                let video_session = session as u32;
                info!("video_selection video_session=0x{video_session:08x} codec={mode} request={} status={} next={} decoder_mask={}",
                    f.seq, u8::from(accepted), chosen, state.peer_video_decoders);
                drop(state);
                if !accepted {
                    writer.lock().unwrap().send(&Frame::new(MsgType::VideoCodec, f.seq,
                        vec![VIDEO_CODEC_DESKTOP])).map_err(|error| error.to_string())?;
                }
            }
        }
        MsgType::SetDisplayMode if f.payload.len() == 5 => {
            let mut reader = Reader::new(&f.payload);
            let monitor = reader.u8()?;
            if let Ok(resolution) = crate::display::Resolution::read(&mut reader) {
                let mut s = state.lock().unwrap();
                if !s.windows.scoped {
                    s.display_request = Some((monitor, resolution));
                }
            }
        }
        MsgType::SelectMonitor => {
            let mut r = Reader::new(&f.payload);
            let idx = r.u8()? as usize;
            let mut s = state.lock().unwrap();
            if s.windows.scoped {
                return Ok(());
            }
            s.monitor = idx;
            s.want_keyframe = true;
            info!("[host:{session:016x}] switch_monitor index={idx}");
        }
        MsgType::Disconnect => {
            let s = state.lock().unwrap();
            s.alive.store(false, Ordering::SeqCst);
            return Err("主控端主动断开".into());
        }
        MsgType::Stat => {}
        other => {
            rcremote::dbg2!("忽略消息 {:?}", other);
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn _unused(_: codec::FrameBegin) {}

fn reply_ping(writer: &Mutex<ConnWriter>, seq: u32) -> std::io::Result<()> {
    let mut payload = Writer::new();
    payload.u64(util::now_ms());
    writer
        .lock()
        .unwrap()
        .send(&Frame::new(MsgType::Pong, seq, payload.finish()))
}

fn send_error(writer: &Mutex<ConnWriter>, seq: u32, reason: &str) -> Result<(), String> {
    let mut payload = Writer::new();
    payload.str(reason);
    let mut writer = writer.lock().unwrap();
    writer
        .send(&Frame::new(MsgType::Error, seq, payload.finish()))
        .inspect_err(|_| writer.shutdown())
        .map_err(|error| error.to_string())
}

fn send_file_result(
    writer: &Mutex<ConnWriter>,
    seq: u32,
    saved: bool,
    message: &str,
) -> Result<(), String> {
    writer
        .lock()
        .unwrap()
        .send(&Frame::new(
            MsgType::FileResult,
            seq,
            transfer::response(saved, message, false),
        ))
        .map_err(|error| error.to_string())
}

fn accepts_file_frame(active: Option<u32>, id: u32) -> bool {
    // The original sender put chunk numbers in the frame header after an offer with seq 0.
    matches!(active, Some(0)) || active == Some(id)
}

fn start_audio(writer: Arc<Mutex<ConnWriter>>, id: u32, session: u64) -> Arc<AtomicBool> {
    let running = Arc::new(AtomicBool::new(true));
    let worker = running.clone();
    std::thread::spawn(move || {
        info!("[host:{session:016x}] audio_capture_requested");
        let result = crate::audio::capture(&worker, |payload| {
            if let Ok(mut writer) = writer.try_lock() {
                if writer
                    .send(&Frame::new(MsgType::AudioData, id, payload))
                    .is_err()
                {
                    worker.store(false, Ordering::Release);
                }
            }
        });
        if let Err(error) = result {
            warn2!("[host:{session:016x}] audio_capture_error {error}");
            if worker.load(Ordering::Acquire) {
                let _ = writer
                    .lock()
                    .unwrap()
                    .send(&Frame::new(MsgType::AudioMode, id, vec![0]));
            }
        }
    });
    running
}

fn start_download(
    frame: Frame,
    active: &Arc<Mutex<Option<Download>>>,
    writer: &Arc<Mutex<ConnWriter>>,
    report_preparation: bool,
) -> Result<(), String> {
    let path = std::str::from_utf8(&frame.payload)
        .ok()
        .and_then(|name| transfer::shared_file(&crate::paths::shared_dir(), name));
    let mut active_job = active.lock().unwrap();
    if active_job.is_some() {
        drop(active_job);
        return send_file_result(writer, frame.seq, false, "远端正在准备另一个文件");
    }
    let Some(path) = path else {
        drop(active_job);
        return send_file_result(writer, frame.seq, false, "远端共享文件已移除");
    };
    let id = frame.seq;
    let (tx, rx) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    *active_job = Some(Download {
        id,
        cancelled: cancelled.clone(),
        replies: tx,
    });
    let active = active.clone();
    let writer = writer.clone();
    std::thread::spawn(move || {
        run_download(
            &path,
            id,
            &active,
            &writer,
            &rx,
            &cancelled,
            report_preparation,
        );
    });
    Ok(())
}

fn run_download(
    path: &Path,
    id: u32,
    active: &Mutex<Option<Download>>,
    writer: &Mutex<ConnWriter>,
    replies: &Receiver<Reply>,
    cancelled: &Arc<AtomicBool>,
    report_preparation: bool,
) {
    let control_write_failed = Cell::new(false);
    let send_frame = |writer: &mut ConnWriter, kind, data| {
        writer.send(&Frame::new(kind, id, data)).inspect_err(|_| {
            control_write_failed.set(true);
            // A failed write can leave a partial frame. Close before releasing the shared writer.
            writer.shutdown();
        })
    };
    let result = transfer::send_one_with_preparation(
        path,
        &|kind, data| {
            let mut writer = writer.lock().unwrap();
            if cancelled.load(Ordering::Acquire) {
                return Err("文件传输已取消".into());
            }
            send_frame(&mut writer, kind, data).map_err(|error| error.to_string())
        },
        replies,
        cancelled,
        report_preparation,
        |_, _| {},
    );
    // Order a failure frame ahead of any new worker using the released slot.
    let failure_writer = (result.is_err()
        && !control_write_failed.get()
        && !cancelled.load(Ordering::Acquire))
    .then(|| writer.lock().unwrap());
    let mut active = active.lock().unwrap();
    if active
        .as_ref()
        .is_some_and(|job| Arc::ptr_eq(&job.cancelled, cancelled))
    {
        active.take();
        drop(active);
        if let Some(mut writer) = failure_writer {
            let _ = send_frame(
                &mut writer,
                MsgType::FileResult,
                transfer::response(false, "远端文件发送失败", false),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridged_paste_modifiers_belong_to_the_controller_and_current_desktop() {
        let mut bridge = BridgeInputHolds { epoch: None, holds: DesktopHolds::new(), retrying: false };
        let ctrl = HeldInput::from_vk(0xA2).unwrap();
        let shift = HeldInput::from_vk(0xA1).unwrap();
        let holds = bridge.for_epoch(Some(1));
        holds.update(11, ctrl, true, |_, _| true);
        holds.update(22, shift, true, |_, _| true);
        assert!(holds.holds_modifier(11, 0xA2, 0xA3));
        assert!(!holds.holds_modifier(22, 0xA2, 0xA3));
        assert!(holds.holds_modifier(22, 0xA0, 0xA1));
        holds.update(11, ctrl, false, |_, _| false);
        assert!(!holds.holds_modifier(11, 0xA2, 0xA3), "pending release cannot authorize paste");
        assert!(!bridge.for_epoch(Some(2)).holds_modifier(22, 0xA0, 0xA1));
        assert!(!bridge.for_epoch(None).holds_modifier(22, 0xA0, 0xA1));
    }

    #[test]
    fn gui_and_hub_hosts_start_the_secure_desktop_client() {
        const CHILD: &str = "RCR_TEST_SECURE_DESKTOP_ENTRY";
        if let Ok(entry) = std::env::var(CHILD) {
            assert!(!crate::secure_desktop::client_started());
            let config = Arc::new(ServerConfig::default());
            if entry == "gui" {
                let listener = quic::Listener::bind(("127.0.0.1", 0)).unwrap();
                let host = std::thread::spawn(move || run_listener(config, listener));
                let deadline = Instant::now() + Duration::from_secs(3);
                while !crate::secure_desktop::client_started() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let started = crate::secure_desktop::client_started();
                util::request_shutdown();
                host.join().unwrap().unwrap();
                assert!(started, "GUI listener omitted secure desktop startup");
            } else {
                let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
                let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                let (socket, peer) = listener.accept().unwrap();
                drop(client);
                let transport = rcremote::transport::DirectTransport::from_stream(socket, peer).unwrap();
                assert!(handle_client_with_offer(
                    Box::new(transport), "test", config, Some("test-offer"),
                    |_| panic!("closed peer must not authenticate"),
                ).is_err());
                assert!(crate::secure_desktop::client_started(), "Hub offer omitted secure desktop startup");
                util::request_shutdown();
            }
            return;
        }
        // Separate processes keep the once-only client and shutdown flags from
        // hiding a missing entry point or affecting other hosting tests.
        for entry in ["gui", "hub"] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "server::tests::gui_and_hub_hosts_start_the_secure_desktop_client", "--nocapture"])
                .env(CHILD, entry)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("{entry} startup test timed out");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let result = child.wait_with_output().unwrap();
            assert!(result.status.success(), "{entry}: {} {}",
                String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        }
    }

    #[test]
    fn secure_revocation_releases_only_final_owners_and_defers_queue_pressure() {
        let mut secure = BridgeInputHolds { epoch: None, holds: DesktopHolds::new(), retrying: false };
        let key = HeldInput::from_vk(0x11).unwrap();
        let first_button = HeldInput::Button(0);
        let other_button = HeldInput::Button(1);
        let holds = secure.for_epoch(Some(1));
        for (session, input) in [(1, key), (2, key), (1, first_button), (2, other_button)] {
            holds.update(session, input, true, |_, _| true);
        }
        let mut released = Vec::new();
        holds.release_session(1, |input| { released.push(input); false });
        assert_eq!(released, [first_button]);
        assert!(holds.has_pending());
        assert!(!holds.retry_pending(|input| { assert_eq!(input, first_button); true }));
        assert_eq!(holds.owners.get(&key), Some(&BTreeSet::from([2])));
        assert_eq!(holds.owners.get(&other_button), Some(&BTreeSet::from([2])));
        released.clear();
        holds.release_session(2, |input| { released.push(input); true });
        assert_eq!(released.into_iter().collect::<BTreeSet<_>>(), BTreeSet::from([key, other_button]));
        assert!(holds.owners.is_empty());
    }

    #[test]
    fn secure_revocation_never_replays_old_holds_into_another_epoch() {
        let mut secure = BridgeInputHolds { epoch: None, holds: DesktopHolds::new(), retrying: false };
        let button = HeldInput::Button(0);
        let holds = secure.for_epoch(Some(1));
        holds.update(1, button, true, |_, _| true);
        holds.release_session(1, |_| false);
        assert!(holds.has_pending());
        let holds = secure.for_epoch(Some(2));
        assert!(!holds.retry_pending(|_| panic!("old release reached the new epoch")));
        holds.update(2, button, true, |_, _| true);
        holds.release_session(1, |_| panic!("other session's hold was released"));
        assert_eq!(holds.owners.get(&button), Some(&BTreeSet::from([2])));
    }
    use std::io;
    use std::net::SocketAddr;
    use std::path::PathBuf;

    #[test]
    fn disconnect_on_inactive_desktop_retries_only_releases_still_owed() {
        let mut holds = DesktopHolds::new();
        let key = HeldInput::from_vk(0x11).unwrap();
        let button = HeldInput::Button(0);
        holds.update(1, key, true, |_, _| true);
        holds.update(1, button, true, |_, _| true);

        holds.release_session(1, |_| false);
        assert!(holds.retry_pending(|_| false));

        let mut attempted = Vec::new();
        assert!(holds.retry_pending(|input| {
            attempted.push(input);
            input == key
        }));
        assert_eq!(attempted, [key, button]);

        assert!(!holds.retry_pending(|input| {
            assert_eq!(input, button);
            true
        }));
        assert!(!holds.retry_pending(|_| panic!("successful release was retried")));
    }

    #[test]
    fn paused_controller_cannot_release_another_controllers_hold() {
        let mut holds = DesktopHolds::new();
        let ctrl = HeldInput::from_vk(0x11).unwrap();
        let left_ctrl = HeldInput::from_vk(0xA2).unwrap();
        let button = HeldInput::Button(0);
        for input in [ctrl, left_ctrl, button] {
            holds.update(1, input, true, |_, _| true);
        }
        holds.update(2, left_ctrl, true, |_, _| true);
        holds.release_session(1, |input| {
            assert_eq!(input, button);
            true
        });

        holds.update(1, ctrl, false, |_, _| panic!("unowned key up"));
        assert!(!holds.retry_pending(|_| panic!("live hold was queued for release")));
        holds.update(2, left_ctrl, false, |input, down| {
            assert_eq!((input, down), (ctrl, false));
            true
        });
        assert!(holds.owners.is_empty());
    }

    #[test]
    fn a_successful_new_hold_supersedes_a_failed_release() {
        let mut holds = DesktopHolds::new();
        let button = HeldInput::Button(3);
        holds.update(1, button, true, |_, _| false);
        holds.release_session(1, |_| panic!("failed press should never be released"));

        holds.update(1, button, true, |_, _| true);
        holds.update(1, button, false, |_, _| false);
        assert!(holds.has_pending());

        let mut attempted = Vec::new();
        holds.update(2, button, true, |input, down| {
            attempted.push((input, down));
            down
        });
        assert_eq!(attempted, [(button, false), (button, true)]);
        assert!(!holds.retry_pending(|_| panic!("new hold should survive the retry")));
        holds.release_session(2, |input| {
            assert_eq!(input, button);
            true
        });
        assert!(holds.owners.is_empty());
    }

    const DOWNLOAD_ID: u32 = DOWNLOAD_FLAG | 1;

    #[derive(Clone)]
    struct TestControlStream {
        state: Arc<Mutex<ControlStreamState>>,
        fail_first_write: bool,
    }

    #[derive(Default)]
    struct ControlStreamState {
        writes: Vec<Frame>,
        bytes_written: usize,
        closed: bool,
    }

    impl Transport for TestControlStream {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!("the download worker only uses the writer")
        }

        fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
            let (frame, len) = decode(&buf[4..]).unwrap().unwrap();
            assert_eq!(len, u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize);
            let mut state = self.state.lock().unwrap();
            state.writes.push(frame);
            if state.closed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if self.fail_first_write && state.writes.len() == 1 {
                state.bytes_written += 4; // The length prefix was written before the timeout.
                return Err(io::ErrorKind::TimedOut.into());
            }
            state.bytes_written += buf.len();
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn set_read_timeout(&mut self, _: Option<Duration>) -> io::Result<()> {
            Ok(())
        }

        fn peer(&self) -> Option<SocketAddr> {
            None
        }

        fn local(&self) -> Option<SocketAddr> {
            None
        }

        fn shutdown(&self) {
            self.state.lock().unwrap().closed = true;
        }

        fn kind(&self) -> TransportKind {
            TransportKind::Direct
        }

        fn try_clone_write(&self) -> io::Result<Box<dyn Transport>> {
            Ok(Box::new(self.clone()))
        }
    }

    fn test_file() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "rcr-server-download-{}",
            rcremote::crypto::gen_token()
        ));
        std::fs::write(&path, b"download test").unwrap();
        path
    }

    fn download_with_test_stream(path: &Path, fail_first_write: bool) -> ControlStreamState {
        let state = Arc::new(Mutex::new(ControlStreamState::default()));
        let conn = Conn::new(Box::new(TestControlStream {
            state: state.clone(),
            fail_first_write,
        }))
        .unwrap();
        let (_, writer) = conn.into_split();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        tx.send(Reply::Accepted { confirmed_save: false }).unwrap();
        let active = Mutex::new(Some(Download {
            id: DOWNLOAD_ID,
            cancelled: cancelled.clone(),
            replies: tx,
        }));
        run_download(
            path,
            DOWNLOAD_ID,
            &active,
            &Mutex::new(writer),
            &rx,
            &cancelled,
            true,
        );
        assert!(active.into_inner().unwrap().is_none());
        Arc::into_inner(state).unwrap().into_inner().unwrap()
    }

    #[test]
    fn download_uses_small_chunks_with_the_existing_receiver() {
        let path = test_file();
        let content: Vec<_> = (0..(2 * transfer::SEND_CHUNK + 17))
            .map(|i| (i % 249) as u8)
            .collect();
        std::fs::write(&path, &content).unwrap();
        let state = download_with_test_stream(&path, false);
        let [preparing, offer, first, second, tail, done] = state.writes.as_slice() else {
            panic!("expected one offer, three data chunks and a completion after preparation");
        };
        for (frame, kind) in state.writes.iter().zip([
            MsgType::FilePreparing, MsgType::FileOffer, MsgType::FileChunk,
            MsgType::FileChunk, MsgType::FileChunk, MsgType::FileDone,
        ]) {
            assert_eq!(frame.msg_type, kind as u16);
            assert_eq!(frame.seq, DOWNLOAD_ID);
        }
        assert_eq!(preparing.payload, 0u64.to_le_bytes());
        assert!(!state.closed);
        let dest = path.with_extension("received");
        let mut receiver = rcremote::filetx::RecvState::new(dest.clone());
        receiver.begin(&offer.payload).unwrap();
        for (chunk, expected) in [first, second, tail].into_iter().zip([transfer::SEND_CHUNK, transfer::SEND_CHUNK, 17]) {
            assert_eq!(receiver.write_chunk(&chunk.payload).unwrap(), expected);
        }
        let saved = receiver.finish(&done.payload).unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), content);
        std::fs::remove_file(saved).unwrap();
        std::fs::remove_dir(dest).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn download_preparation_partial_write_shuts_down_without_file_result() {
        let path = test_file();
        let state = download_with_test_stream(&path, true);
        std::fs::remove_file(path).unwrap();

        let kinds: Vec<_> = state.writes.iter().map(|f| f.msg_type).collect();
        assert_eq!(kinds, [MsgType::FilePreparing as u16]);
        assert_eq!(state.bytes_written, 4);
        assert!(state.closed);
    }

    #[test]
    fn download_checksum_read_error_reports_file_result() {
        let path = test_file();
        // Windows permits opening the file but fails reads through another handle.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        lock.lock().unwrap();
        let state = download_with_test_stream(&path, false);
        drop(lock);
        std::fs::remove_file(path).unwrap();

        let [preparing, result] = state.writes.as_slice() else {
            panic!(
                "expected preparation and failure frames, got {:?}",
                state.writes
            );
        };
        assert_eq!(preparing.msg_type, MsgType::FilePreparing as u16);
        assert_eq!(result.msg_type, MsgType::FileResult as u16);
        assert_eq!(result.seq, DOWNLOAD_ID);
        assert!(matches!(
            transfer::reply(MsgType::FileResult, &result.payload),
            Reply::Failed(_)
        ));
        assert!(!state.closed);
    }
}

// Legacy controllers send the same field for the user setting and temporary
// load shedding. Keep the session high-water mark until an explicit goal arrives.
fn display_goal(previous: Option<u32>, stream_fps: u32, explicit: Option<u32>) -> u32 {
    explicit.filter(|hz| (1..=240).contains(hz))
        .unwrap_or_else(|| previous.unwrap_or(0).max(stream_fps))
}

#[test]
fn adaptive_fps_changes_do_not_reconfigure_the_virtual_monitor() {
    let mut previous = None;
    for fps in [60, 30, 60, 30, 60, 30] {
        assert_eq!(display_goal(previous, fps, None), 60);
        assert_eq!(display_goal(previous, fps, Some(60)), 60);
        previous = Some(60);
    }
    assert_eq!(display_goal(previous, 30, Some(30)), 30);
    assert_eq!(display_goal(previous, 60, Some(120)), 120);
    assert_eq!(display_goal(previous, 30, Some(u32::MAX)), 60);
}
