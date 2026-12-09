//! A controller connection and its native window. Each window owns its
//! input focus, video texture, and stream preferences.

mod remember;
pub(super) use remember::code_key;
mod video_texture;

use crate::tr;
use super::{
    app::Backend,
    input::{CanvasInput, RemoteInput},
    relay_catalog, theme,
};
use crate::{
    client::{ClientHandle, FrameInfo, LatestFrame, NetEvent},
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
    sync::{mpsc::Receiver, Arc},
    time::{Duration, Instant},
};
use video_texture::VideoTexture;

const BITRATE_EDIT_DELAY: Duration = Duration::from_millis(220);
const PRESENTATION_WINDOW: Duration = Duration::from_secs(2);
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
    Display,
    FrameRate,
    Quality,
    Bitrate,
    Controls,
    Files,
    Advanced,
}

impl Section {
    fn menu() -> [(Self, &'static str, &'static str); 7] {
        [
            (Self::Display, tr!("屏幕与分辨率", "Displays"), tr!("选择要查看的远端屏幕，或更改该屏幕的分辨率。", "Select a remote display or change its resolution.")),
            (Self::FrameRate, tr!("帧率", "Frame rate"), tr!("设置被控端每秒最多发送多少帧。", "Set the maximum remote frame rate.")),
            (Self::Quality, tr!("画质", "Quality"), tr!("选择传输画面的策略，也可以切换色彩或刷新画面。", "Set video quality, switch color modes, or refresh the screen.")),
            (Self::Bitrate, tr!("码率", "Bitrate"), tr!("查看直连状态，或设置中继传输的码率上限。", "View direct connection status or set the relay bitrate limit.")),
            (Self::Controls, tr!("操作", "Input"), tr!("管理剪贴板、观看权限和连接参数浮层。", "Manage clipboard sync, view-only mode, and session stats.")),
            (Self::Advanced, tr!("高级", "Advanced"), tr!("查看实际线路，或由组织服务切换连接方式。", "View the current route or change the connection method.")),
            (Self::Files, tr!("文件", "Files"), tr!("向被控端发送文件，或从远端共享目录下载文件。", "Send files or download from the remote Shared folder.")),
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

#[derive(Clone, Copy)]
enum ReservationRefresh {
    Unavailable,
    Reconnect,
    Handover { can_reduce: bool },
}

#[cfg(windows)]
#[derive(Clone, Copy)]
enum HardwareVideo {
    Unannounced,
    Available,
    Failed,
}

struct Candidate {
    id: String,
    relay_node: Option<RelayNode>,
    handle: ClientHandle,
    events: Receiver<NetEvent>,
    cap: Option<u32>,
}

impl Candidate {
    fn start(route: Dial, token: String) -> Self {
        let (tx, events) = std::sync::mpsc::channel();
        let relay_node = match &route.path {
            Path::Relay { relay, .. } => Some(relay.clone()),
            Path::Direct { .. } => None,
        };
        Self {
            id: route.id.clone(),
            cap: relay_node.as_ref().map(|_| route.bitrate_kbps),
            relay_node,
            events,
            handle: crate::client::start_organization(route, token, tx),
        }
    }
}

struct Handover {
    switch: Switch,
    choice: RouteChoice,
    bitrate: u32,
    refresh_reservation: bool,
    progress: String,
    dial_error: Option<String>,
    candidate: Option<Candidate>,
    device: Option<DeviceId>,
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
    switch_requested: Option<RouteChoice>,
    cancel_requested: bool,
    switch_result: String,
    id: ViewportId,
    title: String,
    remembered: Option<remember::Remembered>,
    pending_device: Option<DeviceId>,
    opened: bool,
    focus_requested: bool,
    handle: Option<ClientHandle>,
    events: Option<Receiver<NetEvent>>,
    // Events read after candidate authentication during the pre-commit drain.
    promoted_events: std::vec::IntoIter<NetEvent>,
    pending_frame: Option<LatestFrame>,
    desktop_available: bool,
    route: Option<TransportKind>,
    route_id: Option<String>,
    current_relay: Option<RelayNode>,
    relay_nodes: Option<Arc<[RelayStatus]>>,
    device_region: String,
    can_retry: bool,
    last_route: Option<TransportKind>,
    peer: Option<PeerInfo>,
    status: String,
    texture: VideoTexture,
    presentation: PresentationStats,
    input: RemoteInput,
    size: [u32; 2],
    screen_size: [u32; 2],
    monitor: u8,
    monitors: usize,
    modes: Option<DisplayModes>,
    files: Option<Vec<(String, u64)>>,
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
    hardware_video_requested: bool,
    #[cfg(windows)]
    hardware_video: HardwareVideo,
    #[cfg(windows)]
    actual_hardware_video: bool,
    clipboard: bool,
    view_only: bool,
    lock_after_disconnect: bool,
    #[cfg(windows)]
    audio: bool,
    menu: Option<Section>,
    relay_menu_open: bool,
    overlay: bool,
}

impl Session {
    pub fn new(index: u64, title: String) -> Self {
        Self {
            choice: RouteChoice::default(),
            switch_unavailable: Some(tr!("连接码会话使用自动选路，无法手动切换。", "Connection-code sessions use automatic routing.")),
            reservation_refresh: ReservationRefresh::Unavailable,
            handover: None,
            switch_requested: None,
            cancel_requested: false,
            switch_result: String::new(),
            id: ViewportId::from_hash_of(("remote-session", index)),
            title,
            remembered: None,
            pending_device: None,
            opened: false,
            focus_requested: false,
            handle: None,
            events: None,
            promoted_events: Default::default(),
            pending_frame: None,
            desktop_available: true,
            route: None,
            route_id: None,
            current_relay: None,
            relay_nodes: None,
            device_region: String::new(),
            can_retry: true,
            last_route: None,
            peer: None,
            status: String::new(),
            texture: VideoTexture::default(),
            presentation: PresentationStats::default(),
            input: RemoteInput::default(),
            size: [0, 0],
            screen_size: [0, 0],
            monitor: 0,
            monitors: 0,
            modes: None,
            files: None,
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
            hardware_video_requested: false,
            #[cfg(windows)]
            hardware_video: HardwareVideo::Unannounced,
            #[cfg(windows)]
            actual_hardware_video: false,
            clipboard: true,
            view_only: false,
            lock_after_disconnect: false,
            #[cfg(windows)]
            audio: false,
            menu: None,
            relay_menu_open: false,
            overlay: false,
        }
    }

    pub fn attach(&mut self, handle: ClientHandle, events: Receiver<NetEvent>, cap: Option<u32>) {
        self.detach();
        self.handle = Some(handle);
        self.events = Some(events);
        self.allocated_cap = cap;
        self.allocated_request = None;
        self.effective_cap = None;
    }

    pub fn dial(&mut self, route: Dial, token: String) {
        self.attach_dial(Candidate::start(route, token), self.bitrate);
    }

    fn attach_dial(&mut self, candidate: Candidate, bitrate: u32) {
        self.attach(candidate.handle, candidate.events, candidate.cap);
        self.route_id = Some(candidate.id);
        self.current_relay = candidate.relay_node;
        self.allocated_request = candidate.cap.map(|_| bitrate);
    }

    pub fn opened(&self) -> bool {
        self.opened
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
        self.update_preference_limits(agent.state.relay_presets.as_ref());
        self.relay_nodes.clone_from(&agent.relay_nodes);
        agent.relay_region().clone_into(&mut self.device_region);
        let blocked = if !agent.state.online {
            Some(tr!("等待组织服务恢复连接后可切换。", "Routing can change when the organization service reconnects."))
        } else if !self.connected() {
            Some(tr!("等待远程连接建立后可切换。", "Wait for the remote connection to open."))
        } else if self.handle.as_ref().is_some_and(|h| h.transferring()) {
            Some(tr!("文件传输结束后可切换。", "Wait for file transfers to finish."))
        } else {
            None
        };
        self.switch_unavailable = blocked.or_else(|| {
            (!agent.supports_route_switch)
                .then_some(tr!("当前组织服务仅支持自动选路，升级组织服务后可切换。", "Upgrade the organization service to change routes."))
        });
        self.reservation_refresh = match (blocked, agent.supports_route_switch) {
            (Some(_), _) => ReservationRefresh::Unavailable,
            (None, false) => ReservationRefresh::Reconnect,
            (None, true) => ReservationRefresh::Handover { can_reduce: agent.relay_nodes.is_some() },
        };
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
            .map_or_else(|| method.into(), |name| format!("{method} · {name}"))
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
                format!("Using {route} · Reconnect via {method}"),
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
        self.handover = Some(Handover {
            switch: switch.clone(),
            choice,
            bitrate: self.bitrate,
            refresh_reservation,
            progress,
            dial_error: None,
            candidate: None,
            device: None,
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
                message.push_str(&format!(" · {detail}"));
            }
            if handover.refresh_reservation {
                tr!(format!("中继额度申请失败 · {message}"), format!("Relay bandwidth request failed · {message}"))
            } else {
                let method = self.connection_label(&handover.choice);
                tr!(format!("切换到{method}失败 · {message}"), format!("Could not switch to {method} · {message}"))
            }
        } else {
            tr!("已取消切换", "Route change cancelled").into()
        };
        self.status = self.switch_result.clone();
    }

    pub fn switch_failed(&mut self, switch: &Switch, reason: String) {
        self.end_switch(switch, Some(reason));
    }

    pub fn dial_switch(&mut self, switch: &Switch, route: Dial, token: String) {
        let Some(h) = self.handover.as_mut().filter(|h| &h.switch == switch) else {
            return;
        };
        if let Some(prev) = h.candidate.take() {
            prev.handle.cancel_connection();
        }
        h.device = None;
        let candidate = Candidate::start(route, token);
        h.progress = if candidate.cap.is_some() {
            tr!("正在建立中继连接", "Connecting to relay…")
        } else {
            tr!("正在验证直连连接", "Verifying direct connection…")
        }
        .into();
        h.candidate = Some(candidate);
    }

    pub fn cancel_switch(&mut self, agent: &Agent) {
        if let Some(switch) = self.handover.as_ref().map(|h| h.switch.clone()) {
            self.end_switch(&switch, None);
            agent.cancel_switch(switch);
        }
    }

    pub fn update_handover(&mut self, agent: &Agent, target: &str) {
        if std::mem::take(&mut self.cancel_requested) {
            self.cancel_switch(agent);
        }
        if let Some(choice) = self.switch_requested.take() {
            let previous = self.choice.clone();
            if let Some(switch) = self.begin_switch(choice.clone()) {
                agent.switch_route_via(switch, target, self.bitrate, choice.method, choice.relay_node);
            } else if self.choice != previous {
                if let Some(id) = &self.route_id {
                    agent.set_route_method(target, id, self.method(), self.choice.relay_node.clone());
                }
            }
        }
        let Some(h) = &mut self.handover else { return };
        let Some(candidate) = &h.candidate else { return };
        let mut authenticated = None;
        let mut queued = Vec::new();
        loop {
            let event = match candidate.events.try_recv() {
                Ok(event) => event,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    NetEvent::Disconnected(tr!("候选连接已关闭", "Candidate connection closed").into())
                }
            };
            match event {
                NetEvent::Connecting(msg) => h.progress = msg,
                NetEvent::ConnectionFailed(msg) | NetEvent::Disconnected(msg) => {
                    h.progress = tr!("正在等待组织服务确认可用线路", "Waiting for the organization service to confirm the route…").into();
                    h.dial_error = Some(msg);
                    agent.report_route(
                        &rcremote::hub::switch_slot(&h.switch.current_id),
                        &candidate.id,
                        rcremote::hub::Phase::Failed,
                    );
                    h.candidate = None;
                    return;
                }
                NetEvent::DeviceIdentified(device) => h.device = Some(device),
                NetEvent::Connected(route, peer) => authenticated = Some((route, peer)),
                event if authenticated.is_some() => queued.push(event),
                _ => {}
            }
        }
        let Some((route, peer)) = authenticated else { return };
        let next = h.candidate.take().unwrap();
        let handover = self.handover.take().unwrap();
        // Only retire the original after checking for an already queued failure.
        if self.lock_after_disconnect {
            self.tune_lock(false);
        }
        // Carry the image across the handover. The attachment resets its baseline.
        let last_frame = self.texture.handle.take();
        let id = next.id.clone();
        self.attach_dial(next, handover.bitrate);
        self.promoted_events = queued.into_iter();
        self.texture.handle = last_frame;
        self.rtt = None;
        self.kbps = 0;
        self.fps = 0;
        self.limited = false;
        self.choice = handover.choice.clone();
        self.pending_device = handover.device;
        self.on_connected(route, peer);
        self.switch_result = match self.allocated_cap.filter(|_| handover.refresh_reservation) {
            Some(cap) => {
                let limit = preset_label(cap);
                tr!(format!("已更新中继额度 · {limit}"), format!("Relay allocation updated · {limit}"))
            }
            None => {
                let name = self.current_relay.as_ref().and_then(|relay| self.relay_name(&relay.id))
                    .unwrap_or_else(|| route_label(route).into());
                tr!(format!("已切换 · {name}"), format!("Route changed · {name}"))
            }
        };
        agent.accept_switch(handover.switch.clone(), id.clone());
        if handover.refresh_reservation && self.method() != ConnectionMethod::Relay {
            agent.set_route_method(target, &id, self.method(), None);
        }
    }

    pub fn reconnect(&self, agent: &Agent, target: &str) {
        let prefer_relay = matches!(self.last_route, Some(TransportKind::Direct | TransportKind::UdpPunch));
        agent.reconnect_via(
            target,
            self.bitrate,
            self.method(),
            prefer_relay,
            self.choice.relay_node.clone(),
        );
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
            handle.set_quality(
                78,
                self.goal,
                cap,
                self.true_color,
                lock,
                self.profile,
            );
        }
    }

    fn detach(&mut self) {
        if let Some((rate, _)) = self.bitrate_edit.take() {
            let previous = self.current_preferences();
            self.bitrate = rate;
            if let Some(saved) = &mut self.remembered {
                saved.select_bitrate(rate);
            }
            self.save_changed_preferences(previous);
        }
        if let Some(handle) = self.handle.take() {
            self.input.release(&handle);
            if self.route.is_some() {
                handle.disconnect();
            } else {
                handle.cancel_connection();
            }
        }
        self.route = None;
        self.pending_device = None;
        self.current_relay = None;
        self.events = None;
        self.promoted_events = Default::default();
        self.pending_frame = None;
        self.desktop_available = true;
        self.texture = VideoTexture::default();
        self.input = RemoteInput::default();
        self.presentation = PresentationStats::default();
        self.host_timings = HostTimings::default();
        self.quic_read_us = None;
        self.decode_us = None;
        #[cfg(windows)]
        {
            self.hardware_video = HardwareVideo::Unannounced;
            self.actual_hardware_video = false;
        }
    }

    pub fn poll(&mut self) -> Option<Lifecycle> {
        let mut lifecycle = None;
        while let Some(event) = self.promoted_events.next()
            .or_else(|| self.events.as_ref().and_then(|rx| rx.try_recv().ok()))
        {
            match event {
                NetEvent::DeviceIdentified(device) => self.pending_device = Some(device),
                NetEvent::Connected(route, peer) => {
                    self.on_connected(route, peer);
                    lifecycle = Some(Lifecycle::Connected);
                }
                NetEvent::Connecting(message) | NetEvent::Error(message) => self.status = message,
                NetEvent::ConnectionFailed(message) => {
                    self.detach();
                    return Some(Lifecycle::Failed(message));
                }
                NetEvent::Disconnected(_) => {
                    self.detach();
                    return Some(Lifecycle::Disconnected);
                }
                NetEvent::DisplayModes(modes) => self.modes = Some(modes),
                NetEvent::ScreenInfo { w, h, monitor, monitors } => {
                    self.texture.invalidate();
                    if [w, h] != self.screen_size || self.monitor != monitor {
                        self.texture.handle = None;
                        self.size = [0, 0];
                    }
                    self.screen_size = [w, h];
                    self.monitor = monitor;
                    self.monitors = monitors;
                    self.pending_frame = None;
                    if let Some(handle) = &self.handle {
                        self.input.release(handle);
                    }
                }
                NetEvent::Frame(latest) => self.pending_frame = Some(latest),
                NetEvent::DesktopAvailable(available) => {
                    self.desktop_available = available;
                    if !available {
                        self.pending_frame = None;
                        self.texture.invalidate();
                        self.texture.handle = None;
                        if let Some(handle) = &self.handle {
                            self.input.release(handle);
                        }
                    }
                }
                NetEvent::HardwareVideo { available } => {
                    #[cfg(windows)]
                    self.on_hardware_video(available);
                    #[cfg(not(windows))]
                    let _ = available;
                }
                NetEvent::Stat { fps, kbps, rtt, quic_read_us, decode_us } => {
                    self.fps = fps;
                    self.kbps = kbps;
                    self.rtt = rtt;
                    self.quic_read_us = quic_read_us;
                    self.decode_us = decode_us;
                }
                NetEvent::ServerStat { limited, bitrate_cap, timings, .. } => {
                    self.limited = limited;
                    self.effective_cap = bitrate_cap;
                    self.host_timings = timings;
                }
                NetEvent::FileStatus { message, .. } => self.status = message,
                NetEvent::DownloadStatus { session, id } => {
                    if let Some(message) = self.handle.as_ref().and_then(|h| h.download_result(session, id)) {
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

    #[cfg(windows)]
    fn on_hardware_video(&mut self, available: bool) {
        match (self.hardware_video, available) {
            (HardwareVideo::Unannounced, true) => {
                self.hardware_video = HardwareVideo::Available;
                if let Some(handle) = self.handle.as_ref().filter(|_| self.hardware_video_requested) {
                    handle.set_hardware_video(true);
                }
            }
            (HardwareVideo::Available, false) => self.hardware_video = HardwareVideo::Failed,
            _ => {}
        }
    }

    fn on_connected(&mut self, route: TransportKind, peer: PeerInfo) {
        if !self.opened {
            self.opened = true;
            self.focus();
        }
        self.route = Some(route);
        self.last_route = Some(route);
        self.peer = Some(peer);
        self.status.clear();
        let device = self.pending_device.take();
        self.restore_preferences(device);
        self.tune();
        if let Some(handle) = &self.handle {
            if self.remembered.is_none() && self.monitor != 0 {
                handle.select_monitor(self.monitor);
            }
            #[cfg(windows)]
            if self.audio {
                handle.set_audio(true);
            }
            handle.set_clipboard_sync(self.clipboard && !self.view_only);
            if !self.view_only {
                handle.query_shared_files();
            }
        }
    }

    fn present(&mut self, ctx: &Context, frame: &FrameInfo) {
        let start = Instant::now();
        self.size = [frame.width, frame.height];
        self.monitor = frame.monitor;
        self.actual_true_color = frame.true_color;
        #[cfg(windows)]
        {
            self.actual_hardware_video = frame.hardware_video;
        }
        self.texture.submit(ctx, frame);
        self.presentation.record(frame, start);
    }

    fn present_pending_frame(&mut self, ctx: &Context) {
        if !self.desktop_available {
            return;
        }
        // Leave the slot with the decoder until the session window is ready to draw.
        let frame = self
            .pending_frame
            .take()
            .and_then(|latest| latest.lock().unwrap().take());
        if let Some(frame) = frame {
            self.present(ctx, &frame);
        }
        self.restore_display();
    }

    /// The root passes in platform services without moving their state to
    /// another window. The viewport closes when the root stops showing it.
    pub fn show(
        &mut self,
        ctx: &Context,
        rates: Option<RelayRates<'_>>,
        backend: &mut dyn Backend,
    ) -> bool {
        let previous = self.current_preferences();
        let builder = egui::ViewportBuilder::default()
            .with_title(format!("{} · RCRemote", self.title))
            .with_icon(super::window_icon())
            .with_inner_size([1080.0, 680.0])
            .with_min_inner_size([450.0, 320.0]);
        let closed = ctx.show_viewport_immediate(self.id, builder, |ctx, class| {
            if class != egui::ViewportClass::Embedded
                && ctx.input(|i| i.viewport().close_requested())
            {
                return true;
            }
            self.present_pending_frame(ctx);
            if class == egui::ViewportClass::Embedded {
                let mut open = true;
                egui::Window::new(self.title.clone())
                    .id(self.id.0)
                    .open(&mut open)
                    .show(ctx, |ui| self.picture(ui, CanvasInput::Enabled));
                return !open;
            }
            if std::mem::take(&mut self.focus_requested) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            self.draw(ctx, rates, backend)
        });
        if !closed {
            self.apply_bitrate_edit();
        }
        self.save_changed_preferences(previous);
        closed
    }

    fn draw(
        &mut self,
        ctx: &Context,
        rates: Option<RelayRates<'_>>,
        backend: &mut dyn Backend,
    ) -> bool {
        let pal = theme::palette();
        track_menu_navigation(ctx);
        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        let menu_was_open = self.menu.is_some();
        let escape = ctx.input_mut(|i| {
            menu_was_open && i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
        });
        if escape {
            self.menu = None;
        }

        let mut close = false;
        let mut toggled = false;
        let mut menu_anchor = egui::Pos2::ZERO;
        egui::TopBottomPanel::top(self.id.0.with("session-bar"))
            .frame(egui::Frame::NONE.fill(theme::color(pal.bar)).inner_margin(egui::Margin::symmetric(9, 4)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let open = self.menu.is_some();
                    let (label, hint) = if open {
                        (tr!("收起控制", "Hide controls"), tr!("收起控制中心。也可以按 Esc 或点击菜单外。", "Hide controls by pressing Esc or clicking outside."))
                    } else {
                        (tr!("控制中心", "Controls"), tr!("打开本次连接的画面、操作和文件设置。", "Open display, input, and file controls for this session."))
                    };
                    let menu = button(ui, label, hint, true, open, true);
                    menu_anchor = menu.rect.left_bottom();
                    if menu.clicked() {
                        toggled = true;
                        self.menu = if self.menu.is_some() { None } else { Some(Section::Display) };
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = button(ui, tr!("断开连接", "Disconnect"), tr!("关闭此画面窗口并结束本次连接。", "Close this window and end the session."), true, false, true)
                            .clicked();
                        if ui.available_width() >= 95.0 {
                            let label = if fullscreen { tr!("退出全屏", "Exit full screen") } else { tr!("全屏", "Full screen") };
                            if button(ui, label, tr!("切换此窗口的全屏显示。", "Toggle full screen for this window."), true, false, true)
                                .clicked()
                            {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                            }
                        }
                    });
                });
            });
        if close {
            return true;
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
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(16, 17, 19)))
            .show(ctx, |ui| self.picture(ui, input));

        if self.menu.is_some() {
            let origin = menu_anchor + egui::vec2(0.0, 6.0);
            let bounds = egui::Rect::from_min_max(origin, ctx.screen_rect().max - egui::vec2(6.0, 6.0));
            let panel = egui::Area::new(self.id.0.with("session-controls"))
                .order(egui::Order::Foreground)
                .fixed_pos(origin)
                .constrain_to(bounds)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(theme::color(pal.panel))
                        .stroke(egui::Stroke::new(1.0_f32, theme::color(pal.rule)))
                        .inner_margin(8)
                        .show(ui, |ui| {
                            self.controls(ui, bounds.size() - egui::Vec2::splat(18.0), rates, backend)
                        })
                })
                .response;
            if panel.clicked_elsewhere() && !toggled {
                self.menu = None;
                ctx.request_repaint();
            }
        }

        if self.overlay {
            self.draw_overlay(ctx);
        }
        let download_progress = self.handle.as_ref()
            .filter(|_| self.menu != Some(Section::Files))
            .and_then(ClientHandle::download_progress);
        let status = download_progress.as_deref().unwrap_or(&self.status);
        if !status.is_empty() {
            egui::Area::new(egui::Id::new("session-status"))
                .interactable(false)
                .anchor(egui::Align2::LEFT_BOTTOM, [12.0, -12.0])
                .show(ctx, |ui| {
                    egui::Frame::NONE.fill(Color32::from_black_alpha(210)).inner_margin(8).show(ui, |ui| {
                        ui.label(RichText::new(status).color(Color32::WHITE));
                    });
                });
        }
        if !self.view_only && self.handover.is_none() {
            let paths =
                ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect::<Vec<_>>());
            if let Some(handle) = self.handle.as_ref().filter(|_| !paths.is_empty()) {
                handle.send_files(paths);
            }
        }
        false
    }

    fn picture(&mut self, ui: &mut Ui, input: CanvasInput) {
        if !self.desktop_available {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new(tr!(
                    "Windows 桌面已暂停，请在被控设备上处理系统提示。",
                    "Windows desktop paused. Handle the system prompt on the remote device."
                )).size(18.0).color(Color32::WHITE));
            });
            return;
        }
        let Some(texture) = self.texture.handle.as_ref() else {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new(tr!("正在等待画面", "Waiting for the remote screen…")).color(Color32::WHITE));
            });
            return;
        };
        let available = ui.max_rect();
        let [width, height] = self.size.map(|value| value.max(1) as f32);
        let scale = (available.width() / width).min(available.height() / height);
        let area = egui::Rect::from_center_size(available.center(), egui::vec2(width, height) * scale);
        let response = ui.allocate_rect(area, egui::Sense::click_and_drag());
        ui.painter().image(
            texture.id(),
            area,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        if let Some(handle) = &self.handle {
            let size = if self.screen_size.contains(&0) { self.size } else { self.screen_size };
            let input = if self.view_only { CanvasInput::Blocked } else { input };
            if self.input.forward(ui, &response, handle, size, input)
                && input == CanvasInput::PressToFocus
            {
                self.menu = None;
            }
        }
    }

    fn controls(
        &mut self,
        ui: &mut Ui,
        available: egui::Vec2,
        rates: Option<RelayRates<'_>>,
        backend: &mut dyn Backend,
    ) {
        let pal = theme::palette();
        let width = available.x.clamp(1.0, 400.0);
        let height = available.y.clamp(1.0, 400.0);
        ui.set_width(width);
        ui.visuals_mut().override_text_color = Some(theme::color(pal.ink));
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width((width * 0.32).min(120.0));
                egui::ScrollArea::vertical().id_salt("sections").max_height(height).show(ui, |ui| {
                    for (section, label, hint) in Section::menu() {
                        if row(ui, label, hint, self.menu == Some(section), true) {
                            self.menu = Some(section);
                        }
                    }
                });
            });
            if let Some(section) = self.menu {
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    let relay_submenu = section == Section::Advanced && self.relay_menu_open;
                    egui::ScrollArea::vertical().id_salt((section, relay_submenu)).max_height(height).show(ui, |ui| {
                        ui.push_id(section, |ui| match section {
                            Section::Display => self.display_controls(ui),
                            Section::FrameRate => self.fps_controls(ui),
                            Section::Quality => self.quality_controls(ui),
                            Section::Bitrate => self.bitrate_controls(ui, rates),
                            Section::Controls => self.operation_controls(ui),
                            Section::Advanced => self.route_controls(ui),
                            Section::Files => self.file_controls(ui, backend),
                        });
                    });
                });
            }
        });
    }

    fn route_controls(&mut self, ui: &mut Ui) {
        ui.heading(if self.relay_menu_open { tr!("连接方式 · 中继", "Connection method · Relay") } else { tr!("连接方式", "Connection method") });
        let route = self.route.map_or(tr!("连接中", "Connecting…"), route_label);
        ui.label(self.current_relay.as_ref().and_then(|relay| self.relay_name(&relay.id)).map_or_else(
            || tr!(format!("当前线路 · {route}"), format!("Current route · {route}")),
            |node| tr!(format!("当前线路 · {route} · {node}"), format!("Current route · {route} · {node}")),
        ));
        if let Some(h) = &self.handover {
            let target = self.connection_label(&h.choice);
            ui.label(tr!(format!("目标方式 · {target}"), format!("Target method · {target}")));
            self.handover_controls(ui);
            return;
        }
        let target = self.connection_label(&self.choice);
        ui.label(tr!(format!("目标方式 · {target}"), format!("Target method · {target}")));
        if let Some(reason) = self.switch_unavailable {
            ui.label(reason);
        }
        if !self.switch_result.is_empty() {
            ui.label(&self.switch_result);
        }
        if self.relay_menu_open {
            if row(ui, tr!("返回连接方式", "Back to connection methods"), tr!("查看自动、直连和中继连接方式。", "View automatic, direct, and relay connection methods."), false, true) {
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
        let relay = button(
            ui,
            method_label(ConnectionMethod::Relay),
            tr!("查看自动选路和各个中继节点。", "View automatic selection and individual relay nodes."),
            false,
            selected,
            self.route_id.is_some(),
        );
        let palette = theme::palette();
        let ink = theme::color(if selected { palette.on_accent } else { palette.ink });
        let ink = if relay.enabled() { ink } else { ink.gamma_multiply(0.5) };
        let centre = egui::pos2(relay.rect.right() - 15.0, relay.rect.center().y);
        ui.painter().add(egui::Shape::line(
            vec![
                centre + egui::vec2(-2.0, -4.0),
                centre + egui::vec2(2.0, 0.0),
                centre + egui::vec2(-2.0, 4.0),
            ],
            (1.5, ink),
        ));
        if relay.clicked() {
            self.relay_menu_open = true;
        }
    }

    fn handover_controls(&mut self, ui: &mut Ui) {
        let Some(h) = &self.handover else { return };
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.label(&h.progress);
        });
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
        let RelayStatus { node, load, latency } = status;
        let current = self.current_relay.as_ref().is_some_and(|relay| relay.id == node.id);
        let selected = self.choice.relay_node.as_deref() == Some(node.id.as_str());
        let marker = match (current, selected) {
            (true, true) => tr!(" · 当前 · 已选", " · Current · Selected"),
            (true, false) => tr!(" · 当前", " · Current"),
            (false, true) => tr!(" · 已选", " · Selected"),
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
            .join(" · ");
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
            let meter = ui.horizontal(|ui| {
                ui.label(format!("{status} {percent}% · {latency}"));
                let width = ui.available_width();
                ui.add(
                    egui::ProgressBar::new(f32::from(percent) / 100.0)
                        .desired_width(width)
                        .desired_height(8.0)
                        .fill(color),
                );
            });
            hint(meter.response, tr!(RELAY_METRICS_HINT, "Load is the reserved share of relay bandwidth. Latency is UDP round-trip time from this device."));
            ui.add_space(4.0);
        });
    }

    fn display_controls(&mut self, ui: &mut Ui) {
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
                if row(ui, &label, hint, self.monitor == monitor, true) {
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
                let hint = if current {
                    tr!("这是远端屏幕正在使用的分辨率。", "This is the current remote display resolution.")
                } else if self.view_only {
                    tr!("退出「仅观看」后可以更改远端屏幕的分辨率。", "Turn off view only to change the remote resolution.")
                } else {
                    tr!("将远端屏幕切换到这个分辨率，被控端本机也会随之改变。", "Set this resolution on the remote device.")
                };
                if row(ui, &format!("{} × {}", mode.0, mode.1), hint, current, !self.view_only) {
                    if !current {
                        handle.set_display_mode(display.monitor, mode);
                    }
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
        ui.separator();
        if row(
            ui,
            if self.true_color { tr!("真彩 · 开", "True color · On") } else { tr!("真彩 · 关", "True color · Off") },
            tr!("请求更丰富的颜色，让渐变更平滑。实际色彩受画质策略限制，可在参数浮层查看。", "Request richer color for smoother gradients. Check the actual mode in session stats."),
            self.true_color,
            true,
        ) {
            self.true_color = !self.true_color;
            self.tune();
        }
        #[cfg(windows)]
        self.hardware_video_control(ui);
        if row(ui, tr!("刷新画面", "Refresh screen"), tr!("请求被控端重发一张完整画面，用于修复残影或画面缺块。", "Request a full frame to clear stale or missing pixels."), false, true)
        {
            if let Some(handle) = &self.handle {
                handle.request_keyframe();
            }
        }
    }

    #[cfg(windows)]
    fn hardware_video_control(&mut self, ui: &mut Ui) {
        match self.hardware_video {
            HardwareVideo::Unannounced => {}
            HardwareVideo::Available => {
                let requested = self.hardware_video_requested;
                let label = if requested {
                    tr!("硬件视频 · 开", "Hardware video · On")
                } else {
                    tr!("硬件视频 · 关", "Hardware video · Off")
                };
                if row(
                    ui,
                    label,
                    tr!(
                        "保留原生分辨率，适合动态画面。H.264 压缩可能影响文字的细节。",
                        "Keeps native resolution and works well for motion. H.264 compression can affect fine text detail."
                    ),
                    requested,
                    self.connected(),
                ) {
                    if let Some(handle) = &self.handle {
                        self.hardware_video_requested = !requested;
                        handle.set_hardware_video(!requested);
                    }
                }
            }
            HardwareVideo::Failed => {
                row(
                    ui,
                    tr!("硬件视频 · 不可用", "Hardware video · Unavailable"),
                    tr!(
                        "本次连接无法使用硬件视频，已继续使用桌面画面传输。",
                        "Hardware video is unavailable for this connection. The desktop stream continues."
                    ),
                    false,
                    false,
                );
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
                ui.label(RichText::new(tr!("直连 · 不限码率", "Direct · Unlimited bitrate")).font(theme::Face::Bold.id(14))),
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
            tr!("调整后自动生效。中继额度由组织服务分配，当前实际码率可在参数浮层查看。", "Changes apply automatically. The organization service allocates relay bandwidth. View live bitrate in session stats."),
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
        hint(ui.label(tr!("自定义码率", "Custom bitrate")), custom_hint);
        ui.style_mut().explanation_tooltips = false;
        ui.spacing_mut().slider_width = (ui.available_width() - 88.0).clamp(16.0, 140.0);
        let widget = egui::Slider::new(&mut custom, min..=max)
            .clamping(egui::SliderClamping::Edits)
            .step_by(step)
            .max_decimals(3)
            .suffix(" Mbps");
        let slider = hint(ui.add(widget), custom_hint);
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
        if row(ui, tr!("参数浮层", "Session stats"), tr!("在画面右下角显示实际帧率、码率、往返延迟和连接线路。", "Show live frame rate, bitrate, latency, and route in the lower right."), self.overlay, true)
        {
            self.overlay = !self.overlay;
        }
        let Some(handle) = &self.handle else { return };
        let clipboard_hint = if self.view_only {
            tr!("退出「仅观看」后可以同步剪贴板。", "Turn off view only to sync the clipboard.")
        } else {
            tr!("控制此画面时同步两端剪贴板。双方版本支持时也可同步图片。", "Sync the clipboard while controlling the remote display. Compatible versions can sync images.")
        };
        if row(ui, tr!("自动同步剪贴板", "Sync clipboard"), clipboard_hint, self.clipboard, !self.view_only) {
            self.clipboard = !self.clipboard;
            handle.set_clipboard_sync(self.clipboard);
        }
        #[cfg(windows)]
        if row(ui, tr!("播放远端声音", "Play remote audio"), tr!("在本机播放被控端的系统声音。", "Play the remote device's system audio here."), self.audio, true) {
            self.audio = !self.audio;
            handle.set_audio(self.audio);
        }
        if row(ui, tr!("仅观看", "View only"), tr!("只查看远端画面，同时停用远程键鼠、剪贴板同步和文件传输。", "View the screen with remote input, clipboard sync, and file transfers disabled."), self.view_only, true)
        {
            self.view_only = !self.view_only;
            handle.set_clipboard_sync(self.clipboard && !self.view_only);
            if self.view_only {
                handle.cancel_files();
            } else {
                handle.query_shared_files();
            }
        }
        if row(
            ui,
            tr!("断开时锁定被控端", "Lock remote device on disconnect"),
            tr!("与这台设备断开时，请求锁定它的系统桌面。", "Ask this device to lock its desktop when the session ends."),
            self.lock_after_disconnect,
            true,
        ) {
            self.lock_after_disconnect = !self.lock_after_disconnect;
            self.tune();
        }
    }

    fn file_controls(&mut self, ui: &mut Ui, backend: &mut dyn Backend) {
        let Some(handle) = &self.handle else { return };
        if let Some(progress) = handle.download_progress() {
            ui.label(RichText::new(progress).strong());
        }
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
        let send_hint = unavailable.unwrap_or(if cfg!(windows) {
            tr!("选择本机文件，发送到被控端的接收目录。", "Choose a local file to send to the remote Received folder.")
        } else {
            tr!("请将本机文件拖入远程画面窗口发送。", "Drop a local file on the remote screen to send it.")
        });
        if row(ui, tr!("发送文件…", "Send file…"), send_hint, false, enabled && cfg!(windows)) {
            let paths = backend.pick_files();
            if !paths.is_empty() {
                handle.send_files(paths);
            }
        }
        let refresh_hint = if self.view_only {
            tr!("退出「仅观看」后可以查看远端共享文件。", "Turn off view only to view remote shared files.")
        } else {
            tr!("重新读取被控端共享目录，更新可下载的文件列表。", "Refresh the list of downloadable files in the remote Shared folder.")
        };
        if row(ui, tr!("刷新远端共享目录", "Refresh remote shared files"), refresh_hint, false, !self.view_only) {
            handle.query_shared_files();
        }
        if row(ui, tr!("打开本机接收目录", "Open local Received folder"), tr!("在本机的文件管理器中查看收到的文件。", "View received files in your local file manager."), false, true)
        {
            if let Err(error) = super::open_folder(&crate::paths::received_dir()) {
                self.status = tr!(format!("无法打开接收目录 / {error}"), format!("Could not open the Received folder / {error}"));
            }
        }
        if busy && row(ui, tr!("取消当前传输", "Cancel transfer"), tr!("停止正在进行的文件传输，远程连接继续。", "Stop the transfer and keep the remote session open."), false, true)
        {
            handle.cancel_files();
        }
        if let Some(files) = &self.files {
            for (name, size) in files {
                let help = unavailable.unwrap_or(tr!("将这个共享文件下载到本机接收目录。", "Download this shared file to the local Received folder."));
                let hint = tr!(format!("{help}\n{name}（{size} 字节）"), format!("{help}\n{name} ({size} bytes)"));
                if ui
                    .push_id(name, |ui| row(ui, &tr!(format!("下载 {name} · {size} B"), format!("Download {name} · {size} B")), &hint, false, enabled))
                    .inner
                    && handle.download_file(name.clone())
                {
                    self.status.clear();
                }
            }
        }
    }

    fn draw_overlay(&self, ctx: &Context) {
        let viewport = ctx.screen_rect();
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
            view_only: self.view_only,
            clipboard: self.clipboard,
        }.rows();
        egui::Area::new(egui::Id::new("session-parameters"))
            .interactable(false)
            .anchor(egui::Align2::RIGHT_BOTTOM, [-12.0, -12.0])
            .show(ctx, |ui| {
                egui::Frame::NONE.fill(Color32::from_black_alpha(205)).inner_margin(10).show(ui, |ui| {
                    if compact {
                        let mut font = egui::TextStyle::Body.resolve(ui.style());
                        font.size = font.size.min(11.0);
                        ui.style_mut().override_font_id = Some(font);
                    }
                    egui::Grid::new("parameter-grid")
                        .min_row_height(if compact { 0.0 } else { 18.0 })
                        .spacing(if compact { [8.0, 2.0] } else { [12.0, 3.0] })
                        .show(ui, |ui| {
                            for (label, value) in rows {
                                ui.label(RichText::new(label).color(Color32::WHITE));
                                ui.label(RichText::new(value).strong().color(Color32::WHITE));
                                ui.end_row();
                            }
                            #[cfg(windows)]
                            if self.actual_hardware_video {
                                ui.label(RichText::new(tr!("视频编码", "Video codec")).color(Color32::WHITE));
                                ui.label(RichText::new("H.264").strong().color(Color32::WHITE));
                                ui.end_row();
                            }
                        });
                    if self.limited && self.route == Some(TransportKind::Relay) {
                        ui.label(RichText::new(tr!("码率受限", "Bitrate limited")).color(theme::color(theme::palette().accent)).strong());
                    }
                });
            });
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.detach();
    }
}

fn track_menu_navigation(ctx: &Context) {
    let keyboard = ctx.input(|i| {
        i.events.iter().rev().find_map(|event| match event {
            egui::Event::Key { pressed: true, .. } => Some(true),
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
    if !response.contains_pointer() || using_menu_keyboard(&response.ctx) {
        return response;
    }
    let ctx = &response.ctx;
    let style = ctx.style();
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
    let screen = ctx.screen_rect().shrink(4.0);
    let frame = egui::Frame::popup(&style);
    let pad = egui::vec2(10.0, 8.0);
    let painter =
        ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, ctx.viewport_id().0.with("session-help")));
    let ink = style.visuals.text_color();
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

fn button(ui: &mut Ui, label: &str, message: &str, bar: bool, selected: bool, enabled: bool) -> egui::Response {
    let pal = theme::palette();
    let (fill, ink) = if selected {
        (pal.accent, pal.on_accent)
    } else if bar {
        (pal.bar_chip, pal.bar_ink)
    } else {
        (pal.chip, pal.ink)
    };
    let width = if bar { 0.0 } else { ui.available_width() };
    let weight = if selected { theme::Face::Bold } else { theme::Face::Body };
    let widget = egui::Button::new(RichText::new(label).color(theme::color(ink)).font(weight.id(14)))
        .fill(theme::color(fill))
        .stroke(egui::Stroke::NONE)
        .truncate()
        .min_size(egui::vec2(width, 44.0));
    let response = ui.add_enabled(enabled, widget);
    if response.enabled() {
        let pressed = response.is_pointer_button_down_on() || response.clicked();
        let keyboard = using_menu_keyboard(ui.ctx());
        if response.clicked() && !keyboard {
            response.request_focus();
        }
        let focused = keyboard && response.has_focus();
        let hovered = !keyboard && response.hovered();
        if focused && response.gained_focus() {
            response.scroll_to_me(None);
        }
        let amount = ui.ctx().animate_bool(response.id.with("hover"), hovered);
        let outline = theme::color(if selected {
            pal.on_accent
        } else if bar {
            pal.bar_ink
        } else {
            pal.trace
        });
        if pressed || focused || hovered {
            let rect = response.rect.shrink(if pressed { 2.0 } else { 1.0 });
            let stroke = if pressed || focused { 2.0_f32 } else { 1.0 };
            let radius = ui.style().visuals.widgets.inactive.corner_radius;
            ui.painter().rect_stroke(rect, radius, (stroke, outline), egui::StrokeKind::Inside);
            // A held touch is visible immediately. Only the current pointer target
            // paints the animated edge, even while another row's animation decays.
            if pressed || hovered {
                let fraction = if pressed { 1.0 } else { amount };
                let band = egui::Rect::from_min_size(
                    rect.left_bottom() - egui::vec2(0.0, 3.0),
                    egui::vec2(rect.width() * fraction, 3.0),
                );
                ui.painter().rect_filled(band, 1.0, outline);
            }
        }
    }
    hint(response, message)
}

fn row(ui: &mut Ui, label: &str, message: &str, selected: bool, enabled: bool) -> bool {
    button(ui, label, message, false, selected, enabled).clicked()
}

#[derive(Default)]
struct PresentationStats {
    since: Option<Instant>,
    wait: Timing,
    prepare: Timing,
    frame_gap: Timing,
    last_frame: Option<(u64, u32, Instant)>,
    latest_prepare: Option<(Instant, u64)>,
}

impl PresentationStats {
    fn record(&mut self, frame: &FrameInfo, start: Instant) {
        if self.last_frame.is_some_and(|(session, epoch, _)| (session, epoch) != (frame.session, frame.epoch)) {
            *self = Self::default();
        }
        let since = *self.since.get_or_insert(start);
        self.wait.record(start.saturating_duration_since(frame.ready_at));
        let prepared = Instant::now();
        self.prepare.record(prepared - start);
        if let Some((_, _, previous)) = self.last_frame.replace((frame.session, frame.epoch, prepared)) {
            self.frame_gap.record(prepared - previous);
        }
        self.latest_prepare = self.prepare.average_us().map(|us| (prepared, us));
        let elapsed = prepared - since;
        if elapsed >= PRESENTATION_WINDOW {
            let fps = self.prepare.count() as f64 / elapsed.as_secs_f64();
            rcremote::info!(
                "[client:{:016x}] render window_ms={} frame={} submitted={} fps={fps:.1} ready_to_prepare_ms={} texture_prepare_ms={} submit_gap_ms={} submit_gap_p90_p99_ms={} ready_p90_p99_ms={} prepare_p90_p99_ms={}",
                frame.session, elapsed.as_millis(), frame.frame_id, self.prepare.count(), self.wait, self.prepare,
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
    use super::super::app::NoBackend;
    use super::*;
    use egui::{accesskit, Event, FullOutput, Pos2, RawInput, Rect};
    use rcremote::hub::{RelayLoad, RelayNode};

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
                width: 1,
                height: 1,
                stride: 4,
                data: Arc::new(vec![0, 0, red, 255]),
                monitor: 0,
                true_color: true,
                hardware_video: false,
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
            assert!(!session.show(ctx, None, &mut NoBackend));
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

    fn visible_text(output: &FullOutput, label: &str) -> Option<Rect> {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == label => {
                let rect = shape.clip_rect.intersect(text.visual_bounding_rect());
                rect.is_positive().then_some(rect)
            }
            _ => None,
        })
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
        };
        session.quic_read_us = Some(45_150);
        session.decode_us = Some(12_354);

        let viewport = Rect::from_min_size(Pos2::ZERO, egui::vec2(450.0, 320.0));
        let labels = [
            (Language::English, [
                "Capture 12.875 · Encode 18.844 ms",
                "Enqueue 24.122 · Keyframe wait 101.023 ms",
                "QUIC read 45.150 · Decode 12.354 · Texture prep 8.072 ms",
                "Round-trip latency",
                "Relay allocation",
                "Effective limit",
                "Bitrate limited",
            ]),
            (Language::Chinese, [
                "采集 12.875 · 编码 18.844 ms",
                "入队 24.122 · 关键帧等待 101.023 ms",
                "QUIC 读取 45.150 · 解码 12.354 · 纹理准备 8.072 ms",
                "往返延迟",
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
                // The Area and Grid settle their size over successive passes.
                for step in 0..3 {
                    frame(&ctx, f64::from(step) * 0.1, vec![], |ctx| session.draw_overlay(ctx));
                }
                frame(&ctx, 0.3, vec![], |ctx| session.draw_overlay(ctx))
            });
            let area = egui::AreaState::load(&ctx, egui::Id::new("session-parameters")).unwrap();
            assert!(viewport.contains_rect(area.rect()), "overlay bounds {:?}", area.rect());
            for text in labels {
                assert!(visible_text(&output, text).is_some(), "missing {text}");
            }
        }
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
        }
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
                assert!(!s.draw(ctx, None, &mut NoBackend));
            })
        };
        draw(&mut s, 0.0, vec![]);
        let first = draw(&mut s, 0.2, vec![]);
        assert!(visible_text(&first, "当前线路 · 中继 · 上海1").is_some());
        assert!(visible_text(&first, "自动最优").is_some());
        assert!(visible_text(&first, "东亚").is_some());
        assert!(visible_text(&first, "中国").is_some());
        let node_row = visible_text(&first, "上海1 · 当前").unwrap().center();
        let wheel = || Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -28.0),
            modifiers: egui::Modifiers::NONE,
        };
        draw(&mut s, 0.22, vec![Event::PointerMoved(node_row), wheel()]);
        for n in 0..24 {
            draw(&mut s, 0.24 + f64::from(n) * 0.016, vec![]);
        }
        let scrolled = draw(&mut s, 0.7, vec![]);
        let load = visible_text(&scrolled, "空闲 22% · 13 ms").unwrap().center();
        draw(&mut s, 0.8, vec![Event::PointerMoved(load)]);
        draw(&mut s, 1.2, vec![]);
        let hover = draw(&mut s, 1.6, vec![]);
        assert!(visible_text(&hover, RELAY_METRICS_HINT).is_some());

        let mut output = hover;
        let mut time = 1.6;
        let mut step = |s: &mut Session, events| {
            time += 0.1;
            draw(s, time, events)
        };
        let mut pending_choice = None;
        for (label, click) in [
            ("last-node", true),
            ("拥挤 94% · 42 ms", false),
            ("full-node", true),
            ("已满 95% · 78 ms", false),
            ("拥挤 75% · 延迟未测", false),
            ("closed-node", true),
            ("已满 45% · 延迟不可用", false),
            ("offline-node", true),
            ("离线 0% · 延迟不可用", false),
        ] {
            let mut rect = visible_text(&output, label);
            for _ in 0..24 {
                if rect.is_some_and(|r| r.height() >= 8.0) {
                    break;
                }
                step(&mut s, vec![Event::PointerMoved(load), wheel()]);
                output = step(&mut s, vec![]);
                rect = visible_text(&output, label);
            }
            let pos = rect.unwrap_or_else(|| panic!("{label} should be visible when scrolled")).center();
            if click {
                step(&mut s, vec![Event::PointerMoved(pos), pointer(pos, true)]);
                output = step(&mut s, vec![pointer(pos, false)]);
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
            })
        };
        let click = |s: &mut Session, time, pos| {
            draw(s, time, vec![Event::PointerMoved(pos), pointer(pos, true)]);
            draw(s, time + 0.01, vec![pointer(pos, false)]);
        };
        let initial = draw(&mut session, 0.0, vec![]);
        assert!(visible_text(&initial, "当前线路 · 直连").is_some());
        assert!(visible_text(&initial, "目标方式 · 自动").is_some());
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
        assert!(visible_text(&pending, "目标方式 · 中继").is_some());
        assert!(visible_text(&pending, "正在由组织服务选择中继节点").is_some());
        click(
            &mut session,
            0.6,
            visible_text(&pending, "取消切换").unwrap().center(),
        );
        session.update_handover(&hub, "pc");
        let cancelled = draw(&mut session, 0.7, vec![]);
        assert!(visible_text(&cancelled, "已取消切换").is_some());
        assert!(visible_text(&cancelled, "当前线路 · 直连").is_some());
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
        use super::super::organization::DeviceSession;
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let mut hub = crate::hub::Agent::isolated();
        hub.state.online = true;
        hub.relay_nodes = Some(Vec::new().into());
        let mut s = Session::new(5, "pc".into());
        assert_eq!(DeviceSession::from_session(Some(&s)), DeviceSession::Connecting);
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
        assert_eq!(DeviceSession::from_session(Some(&s)), DeviceSession::Connected);
        s.focus_requested = false;
        s.focus();
        assert!(s.focus_requested);
    }

    #[test]
    fn authenticated_candidate_reuses_viewport_texture_and_selected_stream_settings() {
        use rcremote::proto::{MsgType, Reader};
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
            let packet = conn.recv_timeout(timeout).unwrap().unwrap();
            if packet.msg_type == MsgType::SetQuality as u16 {
                let mut r = Reader::new(&packet.payload);
                let _quality = r.u32().unwrap();
                assert_eq!(r.u32().unwrap(), 60);
                assert_eq!(r.u32().unwrap(), 0);
                assert_eq!(r.u8().unwrap(), 1);
                assert_eq!(r.u8().unwrap(), 1); // Restore lock-on-disconnect on the new route.
                restored = true;
            } else if packet.msg_type == MsgType::SelectMonitor as u16 {
                assert!(restored);
                assert_eq!(packet.payload, [2]);
                break;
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
        let paused = "Windows 桌面已暂停，请在被控设备上处理系统提示。";
        for available in [false, true] {
            peer.send(&Frame::new(MsgType::DesktopAvailable, 0, vec![u8::from(available)])).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while session.desktop_available != available {
                session.poll();
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            let out = ctx.run(RawInput::default(), |ctx| {
                assert!(!session.draw(ctx, None, &mut NoBackend));
            });
            assert_eq!(visible_text(&out, paused).is_some(), !available);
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
                |ctx| assert!(!s.draw(ctx, None, &mut NoBackend)),
            )
        };
        let output = draw(&mut session, 0.0, vec![]);
        let canvas = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Mesh(mesh) if mesh.texture_id == texture_id => Some(mesh.calc_bounds()),
                _ => None,
            })
            .unwrap();
        let controls = visible_text(&output, "控制中心").unwrap().center();
        let fullscreen = visible_text(&output, "全屏").unwrap().center();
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
        let output = ctx.run(full_screen, |ctx| assert!(!session.draw(ctx, None, &mut NoBackend)));
        assert!(output.viewport_output[&ViewportId::ROOT].commands.is_empty());
        assert_eq!(read_input(&session), [
            PointerInput::Key(0x72, true), PointerInput::Key(0x72, false),
            PointerInput::Key(0x1b, true), PointerInput::Key(0x1b, false),
        ]);

        let menu = open(&mut session, 0.1);
        let section = visible_text(&menu, "帧率").unwrap().center();
        let target = egui::pos2(canvas.left() + 0.75 * canvas.width(), canvas.center().y);
        let margin = egui::pos2(canvas.right() + 20.0, target.y);
        draw(&mut session, 0.2, vec![pointer(section, true)]);
        draw(&mut session, 0.3, vec![Event::PointerMoved(target), pointer(target, false)]);
        assert_eq!(session.menu, Some(Section::Display));
        assert!(read_input(&session).is_empty(), "a menu drag belongs to the menu");

        draw(&mut session, 0.4, vec![pointer(target, true)]);
        assert_eq!(session.menu, None);
        assert_eq!(read_input(&session), [Move(1200, 450), Button(true)]);
        draw(&mut session, 0.5, vec![Event::PointerMoved(margin)]);
        assert_eq!(read_input(&session), [Move(1600, 450)]);
        draw(&mut session, 0.6, vec![pointer(margin, false)]);
        assert_eq!(read_input(&session), [Move(1600, 450), Button(false)]);

        open(&mut session, 0.7);
        draw(&mut session, 0.8, click(target));
        assert_eq!(session.menu, None);
        assert_eq!(
            read_input(&session),
            [Move(1200, 450), Button(true), Move(1200, 450), Button(false)]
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
        open(&mut session, 1.3);
        let output = draw(&mut session, 1.4, click(fullscreen));
        assert_eq!(session.menu, None);
        assert!(output.viewport_output[&ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::Fullscreen(true)));
        assert!(read_input(&session).is_empty(), "full screen is a local button");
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
                assert!(!s.draw(ctx, None, &mut NoBackend));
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
        assert!(visible_text(&output, "直连 · 不限码率").is_some());
        assert!(visible_text(&output, help).is_none());
        click(&mut session, 1.9, egui::pos2(444.0, 312.0));
        assert_eq!(session.menu, None);
        click(&mut session, 2.1, pos("收起控制"));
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
    }

    #[test]
    fn disabled_file_row_explains_why_and_long_names_fit_the_column() {
        let ctx = Context::default();
        theme::load_fonts(&ctx);
        let name = "下载 example-very-long-similar-report-name-for-april.pdf";
        let help = "等待当前传输完成，或先取消当前传输。";
        let mut target = Pos2::ZERO;
        let mut render = |time, events| {
            let output = frame(&ctx, time, events, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(135.0);
                        let response = button(ui, name, help, false, false, false);
                        assert!(!response.enabled() && !response.clicked());
                        assert!(response.rect.width() <= 135.5, "{:?}", response.rect);
                        target = response.rect.center();
                    });
                });
            });
            (target, output)
        };
        let (target, _) = render(0.0, vec![]);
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
                        let r = button(ui, label, label, false, false, true);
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
        let pos = rows[0].center();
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
        let bands = |output: &FullOutput| {
            output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Rect(s) if s.rect.height() == 3.0 && s.rect.width() > 0.0 => {
                        Some(s.rect.center())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let active = bands(&held);
        assert_eq!(active.len(), 1);
        assert!(rows[0].contains(active[0]));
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
        assert!(bands(&tab).is_empty());
        let (_, _, action) = render(0.5, vec![key(egui::Key::Enter)]);
        assert_eq!(action, Some(1));
    }
}
