#![cfg_attr(windows, windows_subsystem = "windows")]

mod input;

use eframe::egui::{self, Align, Color32, Context, Frame, Layout, RichText, TextureHandle};
use rcr::client::{self, ClientHandle, FrameInfo, NetEvent};
use rcr::display::DisplayModes;
use rcremote::proto::ALL_MONITORS;
use rcremote::rate::{preset_label, BITRATE_PRESETS_KBPS};
use rcremote::transport::TransportKind;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

// Connect is the primary action. In a session the remote canvas leads,
// with picture, input and file actions in the toolbar and statistics below.
const PAPER: Color32 = Color32::from_rgb(244, 243, 236);
const WHITE: Color32 = Color32::from_rgb(255, 255, 250);
const INK: Color32 = Color32::from_rgb(23, 24, 22);
const RULE: Color32 = Color32::from_rgb(193, 194, 181);
const ACCENT: Color32 = Color32::from_rgb(231, 249, 41);
const CANVAS: Color32 = Color32::from_rgb(8, 9, 8);
const FPS_PRESETS: &[u32] = &[24, 30, 45, 60, 90, 120, 144];

fn main() -> eframe::Result {
    let mut args = std::env::args().skip(1);
    let code = match args.next().as_deref() {
        Some("--version") => {
            println!("RCRemote {}", rcremote::VERSION_STR);
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("RCRemote  [--connect CODE]  [--version]");
            return Ok(());
        }
        Some("--connect") => args.next(),
        _ => None,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../app.png"))
                    .expect("bundled app icon"),
            )
            .with_inner_size([900.0, 590.0])
            .with_min_inner_size([560.0, 360.0]),
        ..Default::default()
    };
    eframe::run_native(
        "RCRemote",
        options,
        Box::new(|cc| {
            rcr::paths::ensure_dirs();
            style(&cc.egui_ctx);
            let mut app = Controller::new();
            if let Some(code) = code {
                app.code = code;
                app.connect();
            }
            Ok(Box::new(app))
        }),
    )
}

fn style(ctx: &Context) {
    let mut visuals = egui::Visuals::light();
    visuals.override_text_color = Some(INK);
    visuals.panel_fill = PAPER;
    visuals.window_fill = WHITE;
    visuals.extreme_bg_color = WHITE;
    visuals.widgets.inactive.bg_fill = WHITE;
    visuals.widgets.inactive.weak_bg_fill = WHITE;
    visuals.widgets.inactive.bg_stroke.color = RULE;
    visuals.selection.bg_fill = ACCENT;
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
    });

    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let families = [
        fontdb::Family::Name("PingFang SC"),
        fontdb::Family::Name("Microsoft YaHei UI"),
        fontdb::Family::Name("Microsoft YaHei"),
        fontdb::Family::Name("Noto Sans CJK SC"),
        fontdb::Family::Name("Noto Sans SC"),
        fontdb::Family::Name("WenQuanYi Zen Hei"),
    ];
    if let Some(font) = db.query(&fontdb::Query {
        families: &families,
        ..Default::default()
    }) {
        if let Some(font) = db.with_face_data(font, |data, index| {
            let mut font = egui::FontData::from_owned(data.to_vec());
            font.index = index;
            font
        }) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert("cjk".into(), Arc::new(font));
            for fonts in fonts.families.values_mut() {
                fonts.push("cjk".into());
            }
            ctx.set_fonts(fonts);
        }
    }
}

struct Controller {
    code: String,
    status: String,
    handle: Option<ClientHandle>,
    events: Option<Receiver<NetEvent>>,
    route: Option<TransportKind>,
    texture: Option<TextureHandle>,
    input: input::RemoteInput,
    size: [u32; 2],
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
    true_color: bool,
    clipboard: bool,
    view_only: bool,
}

impl Controller {
    fn new() -> Self {
        Self {
            code: String::new(),
            status: String::new(),
            handle: None,
            events: None,
            route: None,
            texture: None,
            input: input::RemoteInput::default(),
            size: [0, 0],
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
            true_color: false,
            clipboard: true,
            view_only: false,
        }
    }

    fn connect(&mut self) {
        let (address, token) = match client::parse_target(&self.code) {
            Ok(destination) => destination,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        let (tx, rx) = mpsc::channel();
        self.events = Some(rx);
        self.status = "正在连接".into();
        self.handle = Some(client::start(address, token, true, tx));
    }

    fn tune(&self) {
        if let Some(handle) = &self.handle {
            handle.set_quality(78, self.goal, self.bitrate, self.true_color, false);
        }
    }

    fn stop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.input.release(&handle);
            if self.route.is_some() {
                handle.disconnect();
            } else {
                handle.cancel_connection();
            }
        }
        self.clear_session();
    }

    fn clear_session(&mut self) {
        self.handle = None;
        self.events = None;
        self.route = None;
        self.texture = None;
        self.input = input::RemoteInput::default();
        self.size = [0, 0];
        self.monitor = 0;
        self.monitors = 0;
        self.modes = None;
        self.files = None;
        self.fps = 0;
        self.kbps = 0;
        self.rtt = None;
        self.limited = false;
    }

    fn update_session(&mut self, ctx: &Context) {
        let mut frame = None;
        while let Some(event) = self.events.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                NetEvent::Connected(route) => {
                    self.route = Some(route);
                    self.status.clear();
                    self.tune();
                    if let Some(handle) = &self.handle {
                        handle.set_clipboard_sync(self.clipboard);
                    }
                }
                NetEvent::Connecting(message) | NetEvent::Error(message) => self.status = message,
                NetEvent::ConnectionFailed(message) => {
                    self.clear_session();
                    self.status = message;
                }
                NetEvent::Disconnected(_) => {
                    self.clear_session();
                    self.status = "已断开连接".into();
                }
                NetEvent::DisplayModes(modes) => self.modes = Some(modes),
                NetEvent::ScreenInfo {
                    w,
                    h,
                    monitor,
                    monitors,
                } => {
                    self.size = [w, h];
                    self.monitor = monitor;
                    self.monitors = monitors;
                    self.texture = None;
                    frame = None;
                    if let Some(handle) = &self.handle {
                        self.input.release(handle);
                    }
                }
                NetEvent::Frame(latest) => {
                    if let Some(latest) = latest.lock().unwrap().take() {
                        frame = Some(latest);
                    }
                }
                NetEvent::Stat { fps, kbps, rtt } => {
                    self.fps = fps;
                    self.kbps = kbps;
                    self.rtt = rtt;
                }
                NetEvent::ServerStat { limited, .. } => self.limited = limited,
                NetEvent::FileStatus { message, .. } => self.status = message,
                NetEvent::SharedFiles { files, .. } => self.files = Some(files),
                NetEvent::AudioFailed { .. } => {}
            }
        }
        if self.route.is_some() {
            if let Some(frame) = frame {
                self.present(ctx, &frame);
            }
        }
    }

    fn present(&mut self, ctx: &Context, frame: &FrameInfo) {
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
        let image = egui::ColorImage {
            size: [width, height],
            pixels,
        };
        let options = egui::TextureOptions::LINEAR;
        if let Some(texture) = &mut self.texture {
            texture.set(image, options);
        } else {
            self.texture = Some(ctx.load_texture("remote-screen", image, options));
        }
    }

    fn home(&mut self, ctx: &Context) {
        egui::CentralPanel::default()
            .frame(Frame::new().fill(PAPER).inner_margin(28))
            .show(ctx, |ui| {
                ui.add_space(18.0);
                ui.label(RichText::new("RCRemote").size(36.0).strong());
                ui.add_space(16.0);
                ui.set_max_width(540.0);
                Frame::new()
                    .fill(WHITE)
                    .stroke(egui::Stroke::new(1.0_f32, RULE))
                    .inner_margin(20)
                    .show(ui, |ui| {
                        ui.label(RichText::new("连接远端").size(21.0).strong());
                        ui.add_space(6.0);
                        let ready = self.handle.is_none();
                        let input = ui.add_enabled(
                            ready,
                            egui::TextEdit::singleline(&mut self.code)
                                .hint_text("粘贴被控端连接码")
                                .password(true)
                                .char_limit(768)
                                .desired_width(ui.available_width()),
                        );
                        let submit =
                            input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let label = if ready { "连接" } else { "取消连接" };
                        let button = egui::Button::new(RichText::new(label).strong())
                            .fill(ACCENT)
                            .min_size(egui::vec2(104.0, 38.0));
                        if ui
                            .add_enabled(!ready || !self.code.trim().is_empty(), button)
                            .clicked()
                            || (ready && submit)
                        {
                            if ready {
                                self.connect();
                            } else {
                                self.stop();
                                self.status.clear();
                            }
                        }
                        if !self.status.is_empty() {
                            ui.label(&self.status);
                        }
                    });
                ui.add_space(12.0);
                ui.label(format!("v{}", rcremote::VERSION_STR));
            });
    }

    fn session(&mut self, ctx: &Context) {
        let Some(route) = self.route else { return };
        let mut stop = false;
        egui::TopBottomPanel::top("session-actions").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                if ui
                    .button(if fullscreen { "退出全屏" } else { "全屏" })
                    .clicked()
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                }
                ui.menu_button("屏幕", |ui| self.screens(ui));
                ui.menu_button("画面", |ui| self.picture(ui));
                ui.menu_button("操作", |ui| {
                    ui.checkbox(&mut self.view_only, "只观看");
                    if ui.checkbox(&mut self.clipboard, "同步剪贴板").changed() {
                        if let Some(handle) = &self.handle {
                            handle.set_clipboard_sync(self.clipboard);
                        }
                    }
                });
                ui.menu_button("文件", |ui| self.file_menu(ui));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    stop = ui.add(egui::Button::new("断开").fill(ACCENT)).clicked();
                });
            });
        });
        if stop {
            self.stop();
            self.status = "已断开连接".into();
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            return;
        }
        egui::TopBottomPanel::bottom("session-status").show(ctx, |ui| {
            let latency = self.rtt.map_or("—".into(), |ms| format!("{ms} ms"));
            let rate = if self.kbps < 1000 {
                format!("{} kbps", self.kbps)
            } else {
                format!("{:.1} Mbps", self.kbps as f32 / 1000.0)
            };
            let limited = if self.limited { " · 码率受限" } else { "" };
            let [width, height] = self.size;
            ui.label(format!(
                "{}  ·  {}×{}  ·  {} FPS  ·  {}  ·  RTT {}{}",
                route.label(),
                width,
                height,
                self.fps,
                rate,
                latency,
                limited
            ));
            if !self.status.is_empty() {
                ui.label(&self.status);
            }
        });
        egui::CentralPanel::default()
            .frame(Frame::new().fill(CANVAS))
            .show(ctx, |ui| {
                if let (Some(texture), Some(handle)) = (&self.texture, &self.handle) {
                    let available = ui.available_size();
                    let [width, height] = self.size.map(|value| value.max(1));
                    let scale = (available.x / width as f32).min(available.y / height as f32);
                    let area = egui::Rect::from_center_size(
                        ui.max_rect().center(),
                        egui::vec2(width as f32, height as f32) * scale,
                    );
                    let canvas = ui.allocate_rect(area, egui::Sense::click_and_drag());
                    ui.painter().image(
                        texture.id(),
                        area,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    self.input
                        .forward(ui, &canvas, handle, self.size, self.view_only);
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.label(RichText::new("等待画面").color(WHITE))
                    });
                }
            });
        let paths = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect::<Vec<_>>()
        });
        if !paths.is_empty() {
            if let Some(handle) = &self.handle {
                handle.send_files(paths);
            }
        }
    }

    fn screens(&self, ui: &mut egui::Ui) {
        let Some(handle) = &self.handle else { return };
        for index in 0..self.monitors.min(usize::from(ALL_MONITORS)) {
            if ui
                .selectable_label(self.monitor == index as u8, format!("屏幕 {}", index + 1))
                .clicked()
            {
                handle.select_monitor(index as u8);
                ui.close_menu();
            }
        }
        if self.monitors > 1
            && ui
                .selectable_label(self.monitor == ALL_MONITORS, "全部屏幕")
                .clicked()
        {
            handle.select_monitor(ALL_MONITORS);
            ui.close_menu();
        }
    }

    fn picture(&mut self, ui: &mut egui::Ui) {
        let fps = self.goal;
        let bitrate = self.bitrate;
        let color_changed = ui.checkbox(&mut self.true_color, "真彩色").changed();
        ui.menu_button(format!("帧率 · {} FPS", self.goal), |ui| {
            for &value in FPS_PRESETS {
                if ui
                    .selectable_value(&mut self.goal, value, format!("{value} FPS"))
                    .changed()
                {
                    ui.close_menu();
                }
            }
        });
        ui.menu_button(
            format!("码率上限 · {}", preset_label(self.bitrate)),
            |ui| {
                for &value in BITRATE_PRESETS_KBPS {
                    if ui
                        .selectable_value(&mut self.bitrate, value, preset_label(value))
                        .changed()
                    {
                        ui.close_menu();
                    }
                }
            },
        );
        if color_changed || fps != self.goal || bitrate != self.bitrate {
            self.tune();
        }
        let Some(handle) = &self.handle else { return };
        if let Some(modes) = self
            .modes
            .as_ref()
            .filter(|m| m.monitor == self.monitor && !m.modes.is_empty())
        {
            ui.menu_button("远端分辨率", |ui| {
                for &mode in &modes.modes {
                    let selected = [u32::from(mode.0), u32::from(mode.1)] == self.size;
                    if ui
                        .selectable_label(selected, format!("{} × {}", mode.0, mode.1))
                        .clicked()
                    {
                        handle.set_display_mode(self.monitor, mode);
                        ui.close_menu();
                    }
                }
            });
        }
        if ui.button("刷新画面").clicked() {
            handle.request_keyframe();
            ui.close_menu();
        }
    }

    fn file_menu(&self, ui: &mut egui::Ui) {
        let Some(handle) = &self.handle else { return };
        ui.label("拖入文件可发送");
        if ui.button("刷新远端共享文件").clicked() {
            handle.query_shared_files();
        }
        if ui
            .add_enabled(handle.transferring(), egui::Button::new("取消传输"))
            .clicked()
        {
            handle.cancel_files();
        }
        if let Some(files) = &self.files {
            if files.is_empty() {
                ui.label("远端没有共享文件");
            }
            for (name, _) in files {
                if ui.button(name).clicked() {
                    handle.download_file(name.clone());
                    ui.close_menu();
                }
            }
        }
    }
}

impl eframe::App for Controller {
    fn update(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        let was_connected = self.route.is_some();
        self.update_session(ctx);
        if self.route.is_some() {
            self.session(ctx);
        } else {
            if was_connected {
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            self.home(ctx);
        }
        if self.handle.is_some() {
            ctx.request_repaint_after(Duration::from_millis(8));
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.stop();
    }
}
