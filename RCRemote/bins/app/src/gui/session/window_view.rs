use super::{chrome, menu, theme, CanvasInput, Context, MenuIcon, MenuRow, RemoteInput, RichText, Section, Session, Ui};
use crate::client::FrameInfo;
use crate::tr;
use eframe::egui;

#[derive(Default)]
pub(super) struct WindowView {
    pub(super) available: bool,
    pub(super) catalog: Option<Vec<(u32, String)>>,
    pub(super) request: u32,
    selected_id: u32,
    epoch: u32,
    wants_window: bool,
    title: String,
    ready: bool,
    failed: bool,
    title_dirty: bool,
    fit_once: bool,
    desktop_size: Option<(egui::Vec2, bool)>,
    decorated: Option<bool>,
    resize: ResizeSync,
}

#[derive(Default)]
pub(super) struct SystemPrompt {
    dismissed: bool,
    shown: bool,
    epoch: Option<u32>,
    input: RemoteInput,
}

pub(super) fn system_prompt_text(label: u8) -> &'static str {
    match label {
        1 => tr!("请在下面确认远端 Windows 提示", "Respond to the Windows prompt below"),
        2 => tr!("远端 Windows 已锁定或正在等待登录", "Remote Windows is locked or waiting for sign-in"),
        _ => tr!("远端 Windows 安全桌面", "Remote Windows secure desktop"),
    }
}

#[derive(Default)]
pub(super) struct ResizeSync {
    observed: Option<(egui::Vec2, f32)>,
    settle: Option<(egui::Vec2, f64)>,
    pending: Option<ResizeIntent>,
    picture_scale: Option<f32>,
    next_update: f64,
    suspended: bool,
}

struct ResizeIntent {
    size: [u32; 2],
    scale: Option<f32>,
    send_at: f64,
    remaining: u8,
}

impl ResizeSync {
    const ATTEMPTS: u8 = 4;
    const UPDATE_INTERVAL: f64 = 0.10;
    const RETRY_INTERVAL: f64 = 0.40;

    pub(super) fn fit(&mut self, ctx: &Context, next: egui::Vec2) {
        self.settle = Some((next, ctx.input(|input| input.time) + 0.25));
        self.pending = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(next));
    }

    pub(super) fn take(&mut self, ctx: &Context, remote: Option<[u32; 2]>) -> Option<[u32; 2]> {
        let (suspended, time) = ctx.input(|input| {
            let viewport = input.viewport();
            (
                viewport.fullscreen == Some(true) || viewport.minimized == Some(true),
                input.time,
            )
        });
        // The egui screen rect comes from the current native client area.
        // ViewportInfo can still describe the preceding size during a resize.
        let inner = ctx.screen_rect().size();
        let scale = ctx.pixels_per_point();
        let was_suspended = std::mem::replace(&mut self.suspended, suspended);
        if suspended || was_suspended || self.settle.is_some() {
            if self.settle.is_some_and(|(expected, until)| {
                (expected - inner).length() <= 2.0 || time >= until
            }) {
                self.settle = None;
            } else if let Some((_, until)) = self.settle {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                    (until - time).max(0.0),
                ));
            }
            self.observed = Some((inner, scale));
            self.pending = None;
            return None;
        }
        if self
            .observed
            .replace((inner, scale))
            .is_some_and(|(previous, previous_scale)| previous_scale == scale
                && ((previous - inner) * scale).length() >= 1.0)
        {
            let picture = (inner - egui::Vec2::splat(2.0 * chrome::BORDER)) * scale;
            self.pending = Some(ResizeIntent {
                size: [picture.x.round().max(1.0) as u32, picture.y.round().max(1.0) as u32],
                scale: self.pending.as_ref().and_then(|pending| pending.scale).or(self.picture_scale),
                send_at: time.max(self.next_update),
                remaining: Self::ATTEMPTS,
            });
        }
        let pending = self.pending.as_mut()?;
        if time < pending.send_at {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(pending.send_at - time));
            return None;
        }
        let remote = remote?;
        // A frame at the starting size may still be in flight during a reversal.
        // Send the new intent before using a matching picture as confirmation.
        if pending.remaining < Self::ATTEMPTS
            && remote[0].abs_diff(pending.size[0]) <= 1
            && remote[1].abs_diff(pending.size[1]) <= 1
        {
            self.pending = None;
            return None;
        }
        if pending.remaining == 0 {
            rcremote::info!("window_resize_unconfirmed requested={}x{} actual={}x{}",
                pending.size[0], pending.size[1], remote[0], remote[1]);
            // A fixed-size window or an app's minimum size can reject the request.
            // Bring the viewport back to the measured picture size where it fits.
            let monitor = ctx.input(|input| input.viewport().monitor_size).unwrap_or(inner);
            let border = egui::Vec2::splat(2.0 * chrome::BORDER);
            let picture = egui::vec2(remote[0] as f32, remote[1] as f32) / scale;
            let fit = (monitor - border).max(egui::Vec2::splat(1.0));
            let factor = (fit.x / picture.x).min(fit.y / picture.y).min(1.0);
            self.fit(ctx, picture * factor + border);
            return None;
        }
        // Coalesce rapid movement without delaying every update until release.
        pending.remaining -= 1;
        self.next_update = time + Self::UPDATE_INTERVAL;
        pending.send_at = time + Self::RETRY_INTERVAL;
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(Self::RETRY_INTERVAL));
        Some(pending.size)
    }

    pub(super) fn picture_rect(&mut self, available: egui::Rect, size: egui::Vec2) -> egui::Rect {
        let fitted_scale = (available.width() / size.x).min(available.height() / size.y);
        if let Some(scale) = self.pending.as_ref().and_then(|pending| pending.scale) {
            let preview = size * scale;
            let top_left = available.min + (available.size() - preview).max(egui::Vec2::ZERO) * 0.5;
            return egui::Rect::from_min_size(top_left, preview);
        }
        self.picture_scale = Some(fitted_scale);
        egui::Rect::from_center_size(available.center(), size * fitted_scale)
    }
}

impl WindowView {
    pub(super) fn input_epoch(&self) -> u32 {
        if !self.wants_window {
            0
        } else if self.ready {
            self.epoch
        } else {
            u32::MAX
        }
    }

    pub(super) fn pending(&self) -> bool {
        (self.request != 0 || self.wants_window) && !self.ready
    }

    pub(super) fn scoped(&self) -> bool {
        self.wants_window || self.pending()
    }

    #[cfg(test)]
    pub(super) fn test_select(&mut self, request: u32) {
        self.wants_window = true;
        self.request = request;
    }

    pub(super) fn disconnected(&mut self) {
        let reselect = self.scoped();
        let desktop_size = self.desktop_size.take();
        let decorated = self.decorated;
        *self = Self {
            wants_window: reselect,
            failed: reselect,
            title_dirty: true,
            desktop_size,
            decorated,
            ..Self::default()
        };
    }

    pub(super) fn surface(&mut self, request: u32, epoch: u32, title: String) -> bool {
        if self.request != request || request == 0 {
            return false;
        }
        self.epoch = epoch;
        self.title_dirty |= self.title != title;
        self.title = title;
        self.ready = false;
        self.failed = epoch == 0;
        true
    }

    fn fit(&mut self, ctx: &Context, size: [u32; 2]) {
        let (fullscreen, maximized, monitor, inner) = ctx.input(|input| {
            let viewport = input.viewport();
            (
                viewport.fullscreen,
                viewport.maximized,
                viewport.monitor_size,
                viewport.inner_rect,
            )
        });
        if fullscreen == Some(true) || ctx.embed_viewports() {
            return;
        }
        if let Some(rect) = inner {
            self.desktop_size
                .get_or_insert((rect.size(), maximized == Some(true)));
        }
        if maximized == Some(true) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
        }
        let max = monitor.unwrap_or_else(|| ctx.screen_rect().size()) * 0.82;
        let picture = egui::vec2(size[0] as f32, size[1] as f32) / ctx.pixels_per_point();
        let factor = (max.x / picture.x).min(max.y / picture.y).min(1.0);
        let next = (picture * factor + egui::Vec2::splat(2.0 * chrome::BORDER))
            .max(egui::vec2(360.0, 240.0));
        if inner.is_none_or(|rect| (rect.size() - next).length() > 16.0) {
            self.resize.fit(ctx, next);
        }
    }
}

#[cfg(test)]
#[test]
fn final_resize_survives_a_new_frame_epoch_and_uses_current_client_area() {
    let ctx = Context::default();
    let mut resize = ResizeSync::default();
    let mut step = |width, time, remote, expected| {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 300.0))),
            time: Some(time),
            ..Default::default()
        };
        raw.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().inner_rect = Some(
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0)),
        );
        let _ = ctx.run(raw, |ctx| assert_eq!(resize.take(ctx, remote), expected));
    };
    let previous = Some([396, 296]);
    let target = Some([534, 296]);
    step(400.0, 0.0, previous, None);
    step(520.0, 0.10, previous, Some([516, 296]));
    step(538.0, 0.14, previous, None);
    step(538.0, 0.21, previous, target);
    step(538.0, 0.64, None, None);
    step(538.0, 0.68, Some([516, 296]), target);
    let rounded = Some([535, 295]);
    step(538.0, 0.74, rounded, None);
    step(538.0, 1.20, rounded, None);
    step(400.0, 1.30, previous, previous);
    step(400.0, 1.72, previous, None);
}

impl Session {
    pub(super) fn window_system_prompt_active(&self) -> bool {
        (self.window_view.scoped() || self.workspace.has_windows())
            && (self.secure_desktop.is_some() || self.uac_pause_hint)
    }

    fn system_prompt_id(&self) -> egui::ViewportId {
        egui::ViewportId(self.id.0.with("system-prompt"))
    }

    pub(super) fn system_prompt_viewport(&self) -> Option<(egui::ViewportId, egui::ViewportBuilder)> {
        (self.window_system_prompt_active() && !self.system_prompt.dismissed).then(|| {
            let builder = egui::ViewportBuilder::default()
                .with_title(tr!("远端 Windows 系统提示", "Remote Windows system prompt"))
                .with_inner_size([960.0, 640.0])
                .with_min_inner_size([420.0, 280.0]);
            (self.system_prompt_id(), builder)
        })
    }

    pub(super) fn repaint_system_prompt(&self, ctx: &Context) {
        if self.window_system_prompt_active() && !self.system_prompt.dismissed {
            ctx.request_repaint_of(self.system_prompt_id());
        }
    }

    pub(super) fn release_system_prompt(&mut self, dismissed: bool) {
        if self.system_prompt.epoch.is_some() {
            if let Some(handle) = &self.handle {
                self.system_prompt.input.release(handle);
                handle.set_input_epoch(u32::MAX);
            }
        }
        self.system_prompt = SystemPrompt { dismissed, ..Default::default() };
    }

    pub(super) fn system_prompt_notice(&mut self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.38).max(0.0));
            crate::gui::toast::notice(
                ui.ctx(),
                tr!("远端 Windows 正在等待系统操作", "Remote Windows is waiting for system input"),
            );
            if ui.button(tr!("查看系统提示", "Show system prompt")).clicked() {
                self.system_prompt.dismissed = false;
                self.system_prompt.shown = false;
                self.repaint_system_prompt(ui.ctx());
                ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
            }
        });
    }

    pub(super) fn draw_system_prompt(&mut self, ctx: &Context) {
        if !self.window_system_prompt_active() {
            return;
        }
        if ctx.input(|input| input.viewport().close_requested()) {
            self.release_system_prompt(true);
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            return;
        }
        if !std::mem::replace(&mut self.system_prompt.shown, true) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(label) = self.secure_desktop else {
                crate::gui::toast::notice(
                    ctx,
                    tr!("等待被控端提供安全桌面画面", "Waiting for the host to share its secure desktop"),
                );
                return;
            };
            crate::gui::toast::notice(ctx, system_prompt_text(label));
            ui.allocate_ui_with_layout(ui.available_size(), egui::Layout::top_down(egui::Align::Min), |ui| {
                if !self.desktop_available {
                    crate::gui::toast::notice(ctx, tr!("正在获取系统提示画面", "Opening the system prompt…"));
                    return;
                }
                let Some(response) = self.paint_remote_picture(ui, 0.0, false) else { return };
                let epoch = if self.window_view.scoped() { self.window_view.epoch } else { 0 };
                let Some(handle) = self.handle.as_ref().filter(|_| !self.view_only) else { return };
                if self.window_view.scoped() && epoch == 0 { return; }
                if self.system_prompt.epoch != Some(epoch) {
                    self.system_prompt.input.release(handle);
                    handle.set_input_epoch(epoch);
                    self.system_prompt.epoch = Some(epoch);
                }
                self.system_prompt.input.forward(ui, &response, handle, self.screen_size, CanvasInput::Enabled, false);
            });
        });
    }

    pub(super) fn show_window_picker(&mut self) {
        self.menu = Some(Section::Windows);
        self.window_view.catalog = None;
        if let Some(handle) = self.handle.as_ref().filter(|_| self.window_view.available) {
            handle.list_windows();
        }
    }

    pub(super) fn choose_window(&mut self, id: u32) {
        if id != 0 && self.workspace.contains_app(id) {
            self.open_app_window(id);
            return;
        }
        if id != 0 && self.window_view.scoped() && self.workspace.available {
            if self.window_view.selected_id == id && !self.window_view.failed {
                self.menu = None;
                return;
            }
            if !self.window_view.failed {
                self.open_app_window(id);
                return;
            }
        }
        self.block_window_input();
        let Some(handle) = &self.handle else { return };
        if !self.window_view.available && id == 0 {
            let desktop_size = self.window_view.desktop_size.take();
            let decorated = self.window_view.decorated;
            self.window_view = WindowView {
                title_dirty: true,
                desktop_size,
                decorated,
                ..WindowView::default()
            };
            handle.request_keyframe();
        } else {
            let window = &mut self.window_view;
            window.request = window.request.wrapping_add(1).max(1);
            window.epoch = 0;
            window.wants_window = id != 0;
            window.selected_id = id;
            window.fit_once = id != 0;
            window.resize = ResizeSync::default();
            window.ready = false;
            window.failed = false;
            handle.select_window(window.request, id);
        }
        self.clear_window_picture();
        self.menu = None;
    }

    pub(super) fn clear_window_picture(&mut self) {
        self.pending_frame = None;
        self.handover_frame = None;
        self.texture = super::VideoTexture::default();
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        self.gpu_video.clear();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            self.gpu_source = None;
        }
    }

    pub(super) fn window_picker(&mut self, ui: &mut Ui, height: f32) {
        let top = ui.next_widget_position().y;
        ui.horizontal(|ui| {
            ui.heading(RichText::new(tr!("会话视图", "Session view")).font(theme::Face::Bold.id(18)));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.window_view.available {
                    let refresh = MenuRow {
                        icon: MenuIcon::Refresh,
                        width: 100.0,
                        height: 36.0,
                        style: menu::RowStyle::Outlined,
                        ..Default::default()
                    };
                    let refresh = refresh.show(
                        ui,
                        tr!("刷新", "Refresh"),
                        tr!(
                            "重新读取远端已打开的窗口。",
                            "Reload open windows on the remote device."
                        ),
                        false,
                        true,
                    );
                    if refresh.clicked() {
                        self.show_window_picker();
                    }
                }
            });
        });
        ui.add_space(6.0);
        let desktop = !self.window_view.scoped();
        let desktop_row = MenuRow {
            icon: MenuIcon::Display,
            ..Default::default()
        };
        if desktop_row.show(
            ui,
            tr!("远程桌面", "Remote desktop"),
            tr!(
                "在当前会话里查看完整远端桌面。",
                "Show the full remote desktop in this session."
            ),
            desktop,
            self.connected(),
        ).clicked() {
            if desktop {
                self.menu = None;
            } else {
                self.choose_window(0);
            }
            return;
        }
        ui.add_space(10.0);
        ui.label(RichText::new(tr!("远端应用窗口", "Remote application windows")).strong());
        if !self.window_view.available {
            ui.label(tr!(
                "需要支持窗口采集的新版 Windows 被控端。",
                "Requires an updated Windows host with window capture support."
            ));
        } else {
            let current = self
                .window_view
                .ready
                .then_some(self.window_view.selected_id);
            if let Some(entries) = &self.window_view.catalog {
                if entries.is_empty() {
                    ui.label(tr!(
                        "远端没有可用窗口。打开应用后刷新。",
                        "No windows available. Open an app on the host, then refresh."
                    ));
                }
                let choice = egui::ScrollArea::vertical()
                    .max_height((height - (ui.next_widget_position().y - top)).max(44.0))
                    .show(ui, |ui| {
                        entries.iter().find_map(|(id, title)| {
                            ui.push_id(id, |ui| {
                                let item = MenuRow {
                                    icon: MenuIcon::Window,
                                    ..Default::default()
                                };
                                item.show(
                                    ui,
                                    title,
                                    title,
                                    Some(*id) == current || self.workspace.contains_app(*id),
                                    self.handover.is_none(),
                                ).clicked()
                            })
                            .inner
                            .then_some(*id)
                        })
                    })
                    .inner;
                if let Some(id) = choice {
                    self.choose_window(id);
                }
            } else {
                crate::gui::toast::notice(ui.ctx(), tr!("正在获取窗口", "Getting windows…"));
            }
        }
    }

    pub(super) fn window_pending(&mut self, ui: &mut Ui) -> bool {
        if !self.window_view.pending() {
            return false;
        }
        let label = if self.window_view.failed {
            tr!("远端窗口已关闭或无法采集。请从控制中心重新选择。", "The remote window closed or could not be captured. Pick another window in Controls.")
        } else if self.window_view.wants_window && !self.desktop_available {
            tr!("正在等待窗口画面。若远端需要系统确认，可切回远程桌面。", "Waiting for the window. Switch to Remote desktop if Windows needs confirmation.")
        } else if self.window_view.wants_window {
            tr!("正在打开远端窗口", "Opening remote window…")
        } else {
            tr!("正在切回远程桌面", "Returning to the remote desktop…")
        };
        crate::gui::toast::notice(ui.ctx(), label);
        true
    }

    pub(super) fn accepts_window_frame(&self, frame: &FrameInfo) -> bool {
        let window = &self.window_view;
        if window.request == 0 {
            return !window.wants_window;
        }
        window.epoch != 0 && frame.epoch == window.epoch
    }

    pub(super) fn window_picture_ready(&mut self, ctx: &Context, frame: &FrameInfo) {
        if self.window_system_prompt_active() {
            return;
        }
        let window = &mut self.window_view;
        if !window.wants_window && !ctx.input(|input| input.viewport().fullscreen.unwrap_or(false))
        {
            if let Some((size, maximized)) = window.desktop_size.take() {
                if maximized {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
                } else {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                }
            }
        }
        if window.request == 0 || window.ready || !super::has_complete_picture(frame) {
            return;
        }
        window.ready = true;
        if std::mem::take(&mut window.fit_once) {
            window.fit(ctx, [frame.width, frame.height]);
        }
    }

    pub(super) fn block_window_input(&mut self) {
        self.unbind_primary_input();
    }

    pub(super) fn sync_window_title(&mut self, ctx: &Context) {
        if self.window_view.title_dirty && !self.window_view.pending() {
            self.window_view.title_dirty = false;
            let title = if self.window_view.title.is_empty() {
                format!("{}  RCRemote", self.title)
            } else {
                format!("{}  {}", self.window_view.title, self.title)
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    pub(super) fn sync_window_geometry(&mut self, ctx: &Context) {
        if ctx.embed_viewports() || self.window_system_prompt_active() {
            return;
        }
        let window = &mut self.window_view;
        let decorate = !window.wants_window;
        if window.decorated.replace(decorate) != Some(decorate) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(decorate));
            let min = if decorate {
                egui::vec2(450.0, 320.0)
            } else {
                egui::vec2(360.0, 240.0)
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(min));
        }
        if window.wants_window {
            if let (Some(handle), Some(size)) =
                (&self.handle, window.resize.take(ctx, window.ready.then_some(self.screen_size)))
            {
                handle.resize_window(window.epoch, size);
            }
        }
    }

    pub(super) fn window_picture_rect(&mut self, available: egui::Rect, size: egui::Vec2) -> egui::Rect {
        self.window_view.resize.picture_rect(available, size)
    }
}
