//! A controller connection and its native window. Each window owns its
//! input focus, video texture, and stream preferences.

use super::{app::Backend, input::RemoteInput, theme};
use crate::{
    client::{ClientHandle, FrameInfo, NetEvent},
    display::DisplayModes,
    frontend::{SessionStats, FRAME_RATES, RATE_LIMITED, STATS_LABEL},
    telemetry::Timing,
};
use eframe::egui::{self, Color32, Context, RichText, Ui, ViewportId};
use rcremote::{
    peer::PeerInfo,
    rate::{self, adaptive::Profile},
    transport::TransportKind,
};
use std::{
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};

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

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Section {
    Display,
    FrameRate,
    Quality,
    Bitrate,
    Controls,
    Files,
}

impl Section {
    const MENU: [(Self, &'static str, &'static str); 6] = [
        (Self::Display, "屏幕与分辨率", "选择要查看的远端屏幕，或更改该屏幕的分辨率。"),
        (Self::FrameRate, "帧率", "设置被控端每秒最多发送多少帧。"),
        (Self::Quality, "画质", "选择传输画面的策略，也可以切换色彩或刷新画面。"),
        (Self::Bitrate, "码率", "查看直连状态，或设置中继传输的码率上限。"),
        (Self::Controls, "操作", "管理剪贴板、观看权限和连接参数浮层。"),
        (Self::Files, "文件", "向被控端发送文件，或从远端共享目录下载文件。"),
    ];
}

pub struct Session {
    id: ViewportId,
    title: String,
    opened: bool,
    focus_requested: bool,
    handle: Option<ClientHandle>,
    events: Option<Receiver<NetEvent>>,
    route: Option<TransportKind>,
    route_id: Option<String>,
    can_retry: bool,
    last_route: Option<TransportKind>,
    peer: Option<PeerInfo>,
    status: String,
    texture: Option<egui::TextureHandle>,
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
    limited: bool,
    goal: u32,
    bitrate: u32,
    allocated_cap: Option<u32>,
    effective_cap: Option<u32>,
    reallocate: bool,
    profile: Profile,
    true_color: bool,
    actual_true_color: bool,
    clipboard: bool,
    view_only: bool,
    lock_after_disconnect: bool,
    #[cfg(windows)]
    audio: bool,
    menu: Option<Section>,
    overlay: bool,
}

impl Session {
    pub fn new(index: u64, title: String) -> Self {
        Self {
            id: ViewportId::from_hash_of(("remote-session", index)),
            title,
            opened: false,
            focus_requested: false,
            handle: None,
            events: None,
            route: None,
            route_id: None,
            can_retry: true,
            last_route: None,
            peer: None,
            status: String::new(),
            texture: None,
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
            limited: false,
            goal: 30,
            bitrate: 20_000,
            allocated_cap: None,
            effective_cap: None,
            reallocate: false,
            profile: Profile::Balanced,
            true_color: false,
            actual_true_color: false,
            clipboard: true,
            view_only: false,
            lock_after_disconnect: false,
            #[cfg(windows)]
            audio: false,
            menu: None,
            overlay: false,
        }
    }

    pub fn attach(&mut self, handle: ClientHandle, events: Receiver<NetEvent>, cap: Option<u32>) {
        self.detach();
        self.handle = Some(handle);
        self.events = Some(events);
        self.allocated_cap = cap;
        self.effective_cap = None;
    }

    pub fn opened(&self) -> bool {
        self.opened
    }

    pub fn set_route_id(&mut self, id: String) {
        self.route_id = Some(id);
    }

    pub fn report(&self, agent: &crate::hub::Agent, target: &str, phase: rcremote::hub::Phase) {
        if let Some(id) = &self.route_id {
            agent.report_route(target, id, phase);
        } else {
            agent.report(target, phase);
        }
    }

    pub fn retry(&mut self) -> bool {
        if std::mem::take(&mut self.can_retry) {
            self.status = "连接中断，正在恢复".into();
            return true;
        }
        false
    }

    pub fn prefer_relay(&self) -> bool {
        matches!(self.last_route, Some(TransportKind::Direct | TransportKind::UdpPunch))
    }

    pub fn take_reallocation(&mut self) -> bool {
        if std::mem::take(&mut self.reallocate) {
            self.detach();
            self.menu = None;
            self.status = "正在重新申请中继额度".into();
            return true;
        }
        false
    }

    pub fn focus(&mut self) {
        self.focus_requested = self.opened;
    }

    pub fn requested_bitrate(&self) -> u32 {
        self.bitrate
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    fn tune(&self) {
        if let Some(handle) = &self.handle {
            let cap = if self.route == Some(TransportKind::Relay) { self.bitrate } else { 0 };
            handle.set_quality(
                78,
                self.goal,
                cap,
                self.true_color,
                self.lock_after_disconnect,
                self.profile,
            );
        }
    }

    fn detach(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.input.release(&handle);
            if self.route.is_some() {
                handle.disconnect();
            } else {
                handle.cancel_connection();
            }
        }
        self.route = None;
        self.events = None;
        self.texture = None;
        self.input = RemoteInput::default();
        self.presentation = PresentationStats::default();
    }

    pub fn poll(&mut self, ctx: &Context) -> Option<Lifecycle> {
        let mut frame = None;
        let mut lifecycle = None;
        while let Some(event) = self.events.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                NetEvent::Connected(route, peer) => {
                    self.opened = true;
                    self.focus();
                    self.route = Some(route);
                    self.last_route = Some(route);
                    self.peer = Some(peer);
                    self.status.clear();
                    lifecycle = Some(Lifecycle::Connected);
                    self.tune();
                    if let Some(handle) = &self.handle {
                        handle.set_clipboard_sync(self.clipboard && !self.view_only);
                        if !self.view_only {
                            handle.query_shared_files();
                        }
                    }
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
                    if [w, h] != self.screen_size || self.monitor != monitor {
                        self.texture = None;
                        self.size = [0, 0];
                    }
                    self.screen_size = [w, h];
                    self.monitor = monitor;
                    self.monitors = monitors;
                    frame = None;
                    if let Some(handle) = &self.handle {
                        self.input.release(handle);
                    }
                }
                NetEvent::Frame(latest) => {
                    if let Some(next) = latest.lock().unwrap().take() {
                        frame = Some(next);
                    }
                }
                NetEvent::Stat { fps, kbps, rtt } => {
                    self.fps = fps;
                    self.kbps = kbps;
                    self.rtt = rtt;
                }
                NetEvent::ServerStat { limited, bitrate_cap, .. } => {
                    self.limited = limited;
                    self.effective_cap = bitrate_cap;
                }
                NetEvent::FileStatus { message, .. } => self.status = message,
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
        if let Some(frame) = frame {
            self.present(ctx, &frame);
        }
        lifecycle
    }

    fn present(&mut self, ctx: &Context, frame: &FrameInfo) {
        let start = Instant::now();
        self.size = [frame.width, frame.height];
        self.monitor = frame.monitor;
        self.actual_true_color = frame.true_color;
        let width = frame.width as usize;
        let height = frame.height as usize;
        let mut pixels = Vec::with_capacity(width * height);
        for row in frame.data.chunks_exact(frame.stride).take(height) {
            pixels.extend(
                row[..width * 4]
                    .chunks_exact(4)
                    .map(|p| Color32::from_rgb(p[2], p[1], p[0])),
            );
        }
        let image = egui::ColorImage { size: [width, height], pixels };
        let options = egui::TextureOptions::LINEAR;
        if let Some(texture) = &mut self.texture {
            texture.set(image, options);
        } else {
            self.texture = Some(ctx.load_texture("remote-screen", image, options));
        }
        self.presentation.record(frame, start);
    }

    /// The root passes in platform services without moving their state to
    /// another window. The viewport closes when the root stops showing it.
    pub fn show(&mut self, ctx: &Context, rates: Option<RelayRates<'_>>, backend: &mut dyn Backend) -> bool {
        let builder = egui::ViewportBuilder::default()
            .with_title(format!("{} · RCRemote", self.title))
            .with_icon(super::window_icon())
            .with_inner_size([1080.0, 680.0])
            .with_min_inner_size([450.0, 320.0]);
        ctx.show_viewport_immediate(self.id, builder, |ctx, class| {
            if class == egui::ViewportClass::Embedded {
                let mut open = true;
                egui::Window::new(self.title.clone())
                    .id(self.id.0)
                    .open(&mut open)
                    .show(ctx, |ui| self.picture(ui, true));
                return !open;
            }
            if ctx.input(|i| i.viewport().close_requested()) {
                return true;
            }
            if std::mem::take(&mut self.focus_requested) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            self.draw(ctx, rates, backend)
        })
    }

    fn draw(&mut self, ctx: &Context, rates: Option<RelayRates<'_>>, backend: &mut dyn Backend) -> bool {
        let pal = theme::palette();
        track_menu_navigation(ctx);
        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        let escape = ctx.input_mut(|i| {
            (self.menu.is_some() || fullscreen) && i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
        });
        let mut block_input = self.menu.is_some();
        if escape && self.menu.take().is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F3)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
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
                        ("收起控制", "收起控制中心。也可以按 Esc 或点击菜单外。")
                    } else {
                        ("控制中心", "打开本次连接的画面、操作和文件设置。")
                    };
                    let menu = button(ui, label, hint, true, open, true);
                    menu_anchor = menu.rect.left_bottom();
                    if menu.clicked() {
                        toggled = true;
                        self.menu = if self.menu.is_some() { None } else { Some(Section::Display) };
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = button(ui, "断开连接", "关闭此画面窗口并结束本次连接。", true, false, true)
                            .clicked();
                        if ui.available_width() >= 95.0 {
                            let label = if fullscreen { "退出全屏" } else { "全屏" };
                            if button(ui, label, "切换此窗口的全屏显示，也可以按 F3。", true, false, true)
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

        if self.menu.is_some() {
            block_input = true;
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
            }
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(16, 17, 19)))
            .show(ctx, |ui| self.picture(ui, !block_input));

        if self.overlay {
            self.draw_overlay(ctx);
        }
        if !self.status.is_empty() {
            egui::Area::new(egui::Id::new("session-status"))
                .interactable(false)
                .anchor(egui::Align2::LEFT_BOTTOM, [12.0, -12.0])
                .show(ctx, |ui| {
                    egui::Frame::NONE.fill(Color32::from_black_alpha(210)).inner_margin(8).show(ui, |ui| {
                        ui.label(RichText::new(&self.status).color(Color32::WHITE));
                    });
                });
        }
        if !self.view_only {
            let paths =
                ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect::<Vec<_>>());
            if let Some(handle) = self.handle.as_ref().filter(|_| !paths.is_empty()) {
                handle.send_files(paths);
            }
        }
        false
    }

    fn picture(&mut self, ui: &mut Ui, input_enabled: bool) {
        let Some(texture) = self.texture.as_ref() else {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("正在等待画面").color(Color32::WHITE));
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
            self.input.forward(ui, &response, handle, size, self.view_only || !input_enabled);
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
                    for (section, label, hint) in Section::MENU {
                        if row(ui, label, hint, self.menu == Some(section), true) {
                            self.menu = Some(section);
                        }
                    }
                });
            });
            if let Some(section) = self.menu {
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical().id_salt(section).max_height(height).show(ui, |ui| {
                        ui.push_id(section, |ui| match section {
                            Section::Display => self.display_controls(ui),
                            Section::FrameRate => self.fps_controls(ui),
                            Section::Quality => self.quality_controls(ui),
                            Section::Bitrate => self.bitrate_controls(ui, rates),
                            Section::Controls => self.operation_controls(ui),
                            Section::Files => self.file_controls(ui, backend),
                        });
                    });
                });
            }
        });
    }

    fn display_controls(&mut self, ui: &mut Ui) {
        let Some(handle) = &self.handle else { return };
        if self.monitors > 1 {
            for (monitor, label) in (0..self.monitors as u8)
                .map(|i| (i, format!("屏幕 {}", i + 1)))
                .chain(std::iter::once((rcremote::proto::ALL_MONITORS, "全部屏幕".into())))
            {
                let hint = if monitor == rcremote::proto::ALL_MONITORS {
                    "在同一幅画面中查看被控端的所有屏幕。"
                } else {
                    "只查看这块屏幕，并显示它支持的分辨率。"
                };
                if row(ui, &label, hint, self.monitor == monitor, true) {
                    handle.select_monitor(monitor);
                }
            }
            ui.separator();
        }
        if let Some(display) = self.modes.as_ref().filter(|m| !m.modes.is_empty()) {
            for &mode in &display.modes {
                let current = self.screen_size == [u32::from(mode.0), u32::from(mode.1)];
                let hint = if current {
                    "这是远端屏幕正在使用的分辨率。"
                } else if self.view_only {
                    "退出「仅观看」后可以更改远端屏幕的分辨率。"
                } else {
                    "将远端屏幕切换到这个分辨率，被控端本机也会随之改变。"
                };
                if row(ui, &format!("{} × {}", mode.0, mode.1), hint, current, current || !self.view_only)
                    && !current
                {
                    handle.set_display_mode(display.monitor, mode);
                }
            }
        } else {
            let label = if self.monitor == rcremote::proto::ALL_MONITORS {
                "选择单个屏幕以修改分辨率"
            } else if self.modes.is_some() {
                "被控端没有可切换的分辨率"
            } else {
                "正在读取远端分辨率"
            };
            ui.label(label);
        }
    }

    fn fps_controls(&mut self, ui: &mut Ui) {
        for &fps in FRAME_RATES {
            if row(
                ui,
                &format!("{fps} FPS"),
                &format!("每秒最多发送 {fps} 帧。实际帧率取决于画面变化、设备和网络。"),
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
            ("均衡", Profile::Balanced, "兼顾流畅度和色彩。带宽紧张时，可降低帧率或减少颜色。"),
            ("省流", Profile::DataSaver, "优先节省带宽。默认使用标准色彩，带宽紧张时可加强压缩。"),
            ("清晰优先", Profile::Sharp, "优先保留色彩细节。带宽紧张时可降低帧率，适合看图或阅读。"),
        ] {
            if row(ui, label, hint, self.profile == profile, true) {
                self.profile = profile;
                self.tune();
            }
        }
        ui.separator();
        if row(
            ui,
            if self.true_color { "真彩 · 开" } else { "真彩 · 关" },
            "请求更丰富的颜色，让渐变更平滑。实际色彩受画质策略限制，可在参数浮层查看。",
            self.true_color,
            true,
        ) {
            self.true_color = !self.true_color;
            self.tune();
        }
        if row(ui, "刷新画面", "请求被控端重发一张完整画面，用于修复残影或画面缺块。", false, true)
        {
            if let Some(handle) = &self.handle {
                handle.request_keyframe();
            }
        }
    }

    fn bitrate_controls(&mut self, ui: &mut Ui, rates: Option<RelayRates<'_>>) {
        if self.route.is_none() {
            ui.label("正在确认连接线路");
            return;
        }
        if self.route != Some(TransportKind::Relay) {
            hint(
                ui.label(RichText::new("直连 · 不限码率").font(theme::Face::Bold.id(14))),
                "此连接直接传输画面。实际码率取决于画面内容和网络。",
            );
            return;
        }
        let rates = rates.unwrap_or_else(|| {
            if self.allocated_cap.is_some() {
                RelayRates { presets: &[30_000, 20_000, 10_000], unlimited: false, custom_max: 30_000 }
            } else {
                RelayRates {
                    presets: &rate::BITRATE_PRESETS_KBPS[1..],
                    unlimited: true,
                    custom_max: rate::BITRATE_MAX_KBPS,
                }
            }
        });
        hint(
            ui.label(
                RichText::new(format!("已选 {}", rate::preset_label(self.bitrate)))
                    .font(theme::Face::Bold.id(14)),
            ),
            "这是你选择的发送上限。当前实际码率可在参数浮层查看。",
        );
        if let Some(cap) = self.allocated_cap.filter(|&cap| cap > 0) {
            hint(
                ui.label(format!("本次中继额度 {}", rate::preset_label(cap))),
                "组织服务端为本次中继连接分配的码率上限。",
            );
        }
        for &value in rates.presets.iter().filter(|&&value| value >= 10_000) {
            if row(
                ui,
                &rate::preset_label(value),
                "将中继画面的发送上限设为此值，实际可用码率还受中继额度限制。",
                self.bitrate == value,
                true,
            ) {
                self.bitrate = value;
                self.tune();
            }
        }
        if rates.unlimited
            && row(ui, "不限码率", "取消本机设置的发送上限，本次中继额度仍然有效。", self.bitrate == 0, true)
        {
            self.bitrate = 0;
            self.tune();
        }
        ui.separator();
        let min = f64::from(rate::BITRATE_MIN_KBPS) / 1000.0;
        let max = f64::from(rates.custom_max.max(rate::BITRATE_MIN_KBPS)) / 1000.0;
        let mut custom = if self.bitrate == 0 { max } else { f64::from(self.bitrate) / 1000.0 };
        let custom_hint = "拖动滑块或编辑数值，调整中继画面的发送上限。单位为兆比特每秒。";
        hint(ui.label("自定义码率"), custom_hint);
        ui.style_mut().explanation_tooltips = false;
        ui.spacing_mut().slider_width = (ui.available_width() - 88.0).clamp(16.0, 140.0);
        let slider = ui.add(egui::Slider::new(&mut custom, min..=max).step_by(0.5).suffix(" Mbps"));
        if hint(slider, custom_hint).changed() {
            self.bitrate = rate::snap_kbps((custom * 1000.0).round() as u32).min(rates.custom_max);
            self.tune();
        }
        if self.allocated_cap.is_some_and(|cap| cap > 0 && (cap < self.bitrate || self.bitrate == 0))
            && row(
                ui,
                "重新连接并申请所选码率",
                "暂时断开本次连接，向组织服务端重新申请所选额度。",
                false,
                true,
            )
        {
            self.reallocate = true;
        }
    }

    fn operation_controls(&mut self, ui: &mut Ui) {
        if row(ui, STATS_LABEL, "在画面右下角显示实际帧率、码率、往返延迟和连接线路。", self.overlay, true)
        {
            self.overlay = !self.overlay;
        }
        let Some(handle) = &self.handle else { return };
        let clipboard_hint = if self.view_only {
            "退出「仅观看」后可以同步剪贴板。"
        } else {
            "控制此画面时同步两端剪贴板。双方版本支持时也可同步图片。"
        };
        if row(ui, "自动同步剪贴板", clipboard_hint, self.clipboard, !self.view_only) {
            self.clipboard = !self.clipboard;
            handle.set_clipboard_sync(self.clipboard);
        }
        #[cfg(windows)]
        if row(ui, "播放远端声音", "在本机播放被控端的系统声音。", self.audio, true) {
            self.audio = !self.audio;
            handle.set_audio(self.audio);
        }
        if row(ui, "仅观看", "只查看远端画面，同时停用远程键鼠、剪贴板同步和文件传输。", self.view_only, true)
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
            "断开时锁定被控端",
            "本次连接结束时，请求锁定被控端的系统桌面。",
            self.lock_after_disconnect,
            true,
        ) {
            self.lock_after_disconnect = !self.lock_after_disconnect;
            self.tune();
        }
    }

    fn file_controls(&mut self, ui: &mut Ui, backend: &mut dyn Backend) {
        let Some(handle) = &self.handle else { return };
        let busy = handle.transferring();
        let enabled = !busy && !self.view_only;
        let unavailable = if self.view_only {
            Some("退出「仅观看」后可以传输文件。")
        } else if busy {
            Some("等待当前传输完成，或先取消当前传输。")
        } else {
            None
        };
        let send_hint = unavailable.unwrap_or(if cfg!(windows) {
            "选择本机文件，发送到被控端的接收目录。"
        } else {
            "请将本机文件拖入远程画面窗口发送。"
        });
        if row(ui, "发送文件…", send_hint, false, enabled && cfg!(windows)) {
            let paths = backend.pick_files();
            if !paths.is_empty() {
                handle.send_files(paths);
            }
        }
        let refresh_hint = if self.view_only {
            "退出「仅观看」后可以查看远端共享文件。"
        } else {
            "重新读取被控端共享目录，更新可下载的文件列表。"
        };
        if row(ui, "刷新远端共享目录", refresh_hint, false, !self.view_only) {
            handle.query_shared_files();
        }
        if row(ui, "打开本机接收目录", "在本机的文件管理器中查看收到的文件。", false, true)
        {
            if let Err(error) = super::open_folder(&crate::paths::received_dir()) {
                self.status = format!("无法打开接收目录 / {error}");
            }
        }
        if busy && row(ui, "取消当前传输", "停止正在进行的文件传输，远程连接继续。", false, true)
        {
            handle.cancel_files();
        }
        if let Some(files) = &self.files {
            for (name, size) in files {
                let hint = format!(
                    "{}\n{name}（{size} 字节）",
                    unavailable.unwrap_or("将这个共享文件下载到本机接收目录。")
                );
                if ui
                    .push_id(name, |ui| row(ui, &format!("下载 {name} · {size} B"), &hint, false, enabled))
                    .inner
                {
                    handle.download_file(name.clone());
                }
            }
        }
    }

    fn draw_overlay(&self, ctx: &Context) {
        let rows = SessionStats {
            route: self.route.unwrap_or(TransportKind::Direct),
            peer: self.peer.as_ref(),
            size: (self.size[0], self.size[1]),
            screen_size: (self.screen_size[0], self.screen_size[1]),
            fps: self.fps,
            kbps: self.kbps,
            rtt: self.rtt,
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
                    egui::Grid::new("parameter-grid").spacing([12.0, 3.0]).show(ui, |ui| {
                        for (label, value) in rows {
                            ui.label(RichText::new(label).color(Color32::WHITE));
                            ui.label(RichText::new(value).strong().color(Color32::WHITE));
                            ui.end_row();
                        }
                    });
                    if self.limited && self.route == Some(TransportKind::Relay) {
                        ui.label(RichText::new(RATE_LIMITED).color(theme::color(theme::palette().accent)).strong());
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
}

impl PresentationStats {
    fn record(&mut self, frame: &FrameInfo, start: Instant) {
        let since = *self.since.get_or_insert(start);
        self.wait.record(start.saturating_duration_since(frame.ready_at));
        self.prepare.record(start.elapsed());
        let elapsed = since.elapsed();
        if elapsed >= Duration::from_secs(2) {
            let fps = self.prepare.count() as f64 / elapsed.as_secs_f64();
            rcremote::info!(
                "[client:{:016x}] render window_ms={} frame={} submitted={} fps={fps:.1} ready_to_prepare_ms={} texture_prepare_ms={}",
                frame.session, elapsed.as_millis(), frame.frame_id, self.prepare.count(), self.wait, self.prepare,
            );
            *self = Self::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::app::NoBackend;
    use super::*;
    use egui::{Event, FullOutput, Pos2, RawInput, Rect};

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

    fn visible_text(output: &FullOutput, label: &str) -> Option<Rect> {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == label => {
                let rect = shape.clip_rect.intersect(text.visual_bounding_rect());
                rect.is_positive().then_some(rect)
            }
            _ => None,
        })
    }

    fn pointer(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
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
