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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Display,
    FrameRate,
    Quality,
    Bitrate,
    Controls,
    Files,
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
        egui::TopBottomPanel::top("session-bar")
            .frame(egui::Frame::NONE.fill(theme::color(pal.bar)).inner_margin(egui::Margin::symmetric(9, 4)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let menu = button(ui, if self.menu.is_some() { "收起控制" } else { "控制中心" }, true, self.menu.is_some(), true);
                    menu_anchor = menu.rect.left_bottom();
                    if menu.clicked() {
                        toggled = true;
                        self.menu = if self.menu.is_some() { None } else { Some(Section::Display) };
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = button(ui, "断开连接", true, false, true).clicked();
                        if ui.available_width() >= 95.0 {
                            let label = if fullscreen { "退出全屏" } else { "全屏" };
                            if button(ui, label, true, false, true).clicked() {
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
            let panel = egui::Area::new(egui::Id::new("session-controls"))
                .order(egui::Order::Foreground)
                .fixed_pos(menu_anchor + egui::vec2(0.0, 6.0))
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(theme::color(pal.panel))
                        .stroke(egui::Stroke::new(1.0_f32, theme::color(pal.rule)))
                        .inner_margin(8)
                        .show(ui, |ui| self.controls(ui, rates, backend))
                }).response;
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
            let paths = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect::<Vec<_>>());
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

    fn controls(&mut self, ui: &mut Ui, rates: Option<RelayRates<'_>>, backend: &mut dyn Backend) {
        let pal = theme::palette();
        ui.set_width(355.0);
        ui.visuals_mut().override_text_color = Some(theme::color(pal.ink));
        egui::ScrollArea::vertical()
            .max_height((ui.ctx().screen_rect().height() - 62.0).clamp(120.0, 360.0))
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(110.0);
                        for (section, label) in [
                            (Section::Display, "屏幕与分辨率"),
                            (Section::FrameRate, "帧率"),
                            (Section::Quality, "画质"),
                            (Section::Bitrate, "码率"),
                            (Section::Controls, "操作"),
                            (Section::Files, "文件"),
                        ] {
                            if row(ui, label, self.menu == Some(section), true) {
                                self.menu = Some(section);
                            }
                        }
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        ui.set_width(225.0);
                        match self.menu {
                            Some(Section::Display) => self.display_controls(ui),
                            Some(Section::FrameRate) => self.fps_controls(ui),
                            Some(Section::Quality) => self.quality_controls(ui),
                            Some(Section::Bitrate) => self.bitrate_controls(ui, rates),
                            Some(Section::Controls) => self.operation_controls(ui),
                            Some(Section::Files) => self.file_controls(ui, backend),
                            None => {}
                        }
                    });
                });
            });
    }

    fn display_controls(&mut self, ui: &mut Ui) {
        let Some(handle) = &self.handle else { return };
        if self.monitors > 1 {
            for (monitor, label) in (0..self.monitors as u8)
                .map(|i| (i, format!("屏幕 {}", i + 1)))
                .chain(std::iter::once((rcremote::proto::ALL_MONITORS, "全部屏幕".into())))
            {
                if row(ui, &label, self.monitor == monitor, true) {
                    handle.select_monitor(monitor);
                }
            }
            ui.separator();
        }
        if let Some(display) = self.modes.as_ref().filter(|m| !m.modes.is_empty()) {
            for &mode in &display.modes {
                let current = self.screen_size == [u32::from(mode.0), u32::from(mode.1)];
                if row(ui, &format!("{} × {}", mode.0, mode.1), current, current || !self.view_only) && !current {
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
            if row(ui, &format!("{fps} FPS"), self.goal == fps, true) {
                self.goal = fps;
                self.tune();
            }
        }
    }

    fn quality_controls(&mut self, ui: &mut Ui) {
        for (label, profile) in [
            ("均衡", Profile::Balanced),
            ("省流", Profile::DataSaver),
            ("清晰优先", Profile::Sharp),
        ] {
            if row(ui, label, self.profile == profile, true) {
                self.profile = profile;
                self.tune();
            }
        }
        if row(ui, "真彩", self.true_color, true) {
            self.true_color = !self.true_color;
            self.tune();
        }
        if row(ui, "刷新画面", false, true) {
            if let Some(handle) = &self.handle {
                handle.request_keyframe();
            }
        }
    }

    fn bitrate_controls(&mut self, ui: &mut Ui, rates: Option<RelayRates<'_>>) {
        if self.route != Some(TransportKind::Relay) {
            ui.label(RichText::new("直连 · 不限码率").font(theme::Face::Bold.id(14)));
            return;
        }
        let rates = rates.unwrap_or_else(|| {
            if self.allocated_cap.is_some() {
                RelayRates { presets: &[30_000, 20_000, 10_000], unlimited: false, custom_max: 30_000 }
            } else {
                RelayRates { presets: &rate::BITRATE_PRESETS_KBPS[1..], unlimited: true, custom_max: rate::BITRATE_MAX_KBPS }
            }
        });
        ui.label(RichText::new(format!("已选 {}", rate::preset_label(self.bitrate))).font(theme::Face::Bold.id(14)));
        if let Some(cap) = self.allocated_cap.filter(|&cap| cap > 0) {
            ui.label(format!("本次中继额度 {}", rate::preset_label(cap)));
        }
        for &value in rates.presets.iter().filter(|&&value| value >= 10_000) {
            if row(ui, &rate::preset_label(value), self.bitrate == value, true) {
                self.bitrate = value;
                self.tune();
            }
        }
        if rates.unlimited && row(ui, "不限码率", self.bitrate == 0, true) {
            self.bitrate = 0;
            self.tune();
        }
        ui.separator();
        let min = f64::from(rate::BITRATE_MIN_KBPS) / 1000.0;
        let max = f64::from(rates.custom_max.max(rate::BITRATE_MIN_KBPS)) / 1000.0;
        let mut custom = if self.bitrate == 0 { max } else { f64::from(self.bitrate) / 1000.0 };
        ui.label("自定义码率");
        if ui.add(egui::Slider::new(&mut custom, min..=max).step_by(0.5).suffix(" Mbps")).changed() {
            self.bitrate = rate::snap_kbps((custom * 1000.0).round() as u32).min(rates.custom_max);
            self.tune();
        }
        if self.allocated_cap.is_some_and(|cap| cap > 0 && (cap < self.bitrate || self.bitrate == 0))
            && row(ui, "重新连接并申请所选码率", false, true)
        {
            self.reallocate = true;
        }
    }

    fn operation_controls(&mut self, ui: &mut Ui) {
        if row(ui, STATS_LABEL, self.overlay, true) {
            self.overlay = !self.overlay;
        }
        let Some(handle) = &self.handle else { return };
        if row(ui, "自动同步剪贴板", self.clipboard, !self.view_only) {
            self.clipboard = !self.clipboard;
            handle.set_clipboard_sync(self.clipboard);
        }
        #[cfg(windows)]
        if row(ui, "播放远端声音", self.audio, true) {
            self.audio = !self.audio;
            handle.set_audio(self.audio);
        }
        if row(ui, "仅观看", self.view_only, true) {
            self.view_only = !self.view_only;
            handle.set_clipboard_sync(self.clipboard && !self.view_only);
            if self.view_only {
                handle.cancel_files();
            } else {
                handle.query_shared_files();
            }
        }
        if row(ui, "断开时锁定被控端", self.lock_after_disconnect, true) {
            self.lock_after_disconnect = !self.lock_after_disconnect;
            self.tune();
        }
    }

    fn file_controls(&mut self, ui: &mut Ui, backend: &mut dyn Backend) {
        let Some(handle) = &self.handle else { return };
        let busy = handle.transferring();
        let enabled = !busy && !self.view_only;
        if row(ui, "发送文件…", false, enabled && cfg!(windows)) {
            let paths = backend.pick_files();
            if !paths.is_empty() {
                handle.send_files(paths);
            }
        }
        if row(ui, "刷新远端共享目录", false, !self.view_only) {
            handle.query_shared_files();
        }
        if row(ui, "打开本机接收目录", false, true) {
            if let Err(error) = super::open_folder(&crate::paths::received_dir()) {
                self.status = format!("无法打开接收目录 / {error}");
            }
        }
        if busy && row(ui, "取消当前传输", false, true) {
            handle.cancel_files();
        }
        if let Some(files) = &self.files {
            for (name, size) in files {
                let short = name.chars().take(22).collect::<String>();
                if row(ui, &format!("下载 {short} · {size} B"), false, enabled) {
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

fn button(ui: &mut Ui, label: &str, bar: bool, selected: bool, enabled: bool) -> egui::Response {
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
        .min_size(egui::vec2(width, 26.0));
    ui.add_enabled(enabled, widget)
}

fn row(ui: &mut Ui, label: &str, selected: bool, enabled: bool) -> bool {
    button(ui, label, false, selected, enabled).clicked()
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
