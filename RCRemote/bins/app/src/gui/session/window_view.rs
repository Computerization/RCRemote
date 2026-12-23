use super::{button, row, Context, RichText, Section, Session, Ui};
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
}

impl WindowView {
    pub(super) fn pending(&self) -> bool {
        (self.request != 0 || self.wants_window) && !self.ready
    }

    pub(super) fn scoped(&self) -> bool {
        self.wants_window || self.pending()
    }

    pub(super) fn disconnected(&mut self) {
        let reselect = self.scoped();
        let desktop_size = self.desktop_size.take();
        *self = Self {
            wants_window: reselect,
            failed: reselect,
            title_dirty: true,
            desktop_size,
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
        let next = (picture * factor).max(egui::vec2(450.0, 320.0));
        if inner.is_none_or(|rect| (rect.size() - next).length() > 16.0) {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(next));
        }
    }
}

impl Session {
    pub(super) fn show_window_picker(&mut self) {
        self.menu = Some(Section::Windows);
        self.window_view.catalog = None;
        if let Some(handle) = self.handle.as_ref().filter(|_| self.window_view.available) {
            handle.list_windows();
        }
    }

    fn choose_window(&mut self, id: u32) {
        let Some(handle) = &self.handle else { return };
        self.input.release(handle);
        if !self.window_view.available && id == 0 {
            let desktop_size = self.window_view.desktop_size.take();
            self.window_view = WindowView {
                title_dirty: true,
                desktop_size,
                ..WindowView::default()
            };
            handle.set_input_epoch(0);
            handle.request_keyframe();
        } else {
            let window = &mut self.window_view;
            window.request = window.request.wrapping_add(1).max(1);
            window.epoch = 0;
            window.wants_window = id != 0;
            window.selected_id = id;
            window.fit_once = id != 0;
            window.ready = false;
            window.failed = false;
            handle.set_input_epoch(u32::MAX);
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
        ui.horizontal(|ui| {
            ui.heading(tr!("会话视图", "Session view"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.window_view.available {
                    let refresh = button(
                        ui,
                        tr!("刷新", "Refresh"),
                        tr!(
                            "重新读取远端已打开的窗口。",
                            "Reload open windows on the remote device."
                        ),
                        true,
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
        if row(
            ui,
            tr!("远程桌面", "Remote desktop"),
            tr!(
                "在当前会话里查看完整远端桌面。",
                "Show the full remote desktop in this session."
            ),
            desktop,
            self.connected(),
        ) {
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
                    .max_height((height - 130.0).max(64.0))
                    .show(ui, |ui| {
                        entries.iter().find_map(|(id, title)| {
                            ui.push_id(id, |ui| {
                                row(
                                    ui,
                                    title,
                                    title,
                                    Some(*id) == current,
                                    self.handover.is_none(),
                                )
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
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr!("正在获取窗口", "Getting windows…"));
                });
            }
        }
    }

    pub(super) fn window_pending(&mut self, ui: &mut Ui) -> bool {
        if !self.window_view.pending() {
            return false;
        }
        ui.centered_and_justified(|ui| {
            let label = if self.window_view.failed {
                tr!("远端窗口已关闭或无法采集。请从顶部窗口菜单重新选择。", "The remote window closed or could not be captured. Use the top menu to pick another view.")
            } else if self.window_view.wants_window && !self.desktop_available {
                tr!("正在等待窗口画面。若远端需要系统确认，可切回远程桌面。", "Waiting for the window. Switch to Remote desktop if Windows needs confirmation.")
            } else if self.window_view.wants_window {
                tr!("正在打开远端窗口", "Opening remote window…")
            } else {
                tr!("正在切回远程桌面", "Returning to the remote desktop…")
            };
            ui.label(RichText::new(label).color(egui::Color32::WHITE));
        });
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
        if let Some(handle) = &self.handle {
            handle.set_input_epoch(if window.wants_window { frame.epoch } else { 0 });
        }
        if std::mem::take(&mut window.fit_once) {
            window.fit(ctx, [frame.width, frame.height]);
        }
    }

    pub(super) fn block_window_input(&mut self) {
        if let Some(handle) = &self.handle {
            self.input.release(handle);
            handle.set_input_epoch(u32::MAX);
        }
    }

    pub(super) fn sync_window_title(&mut self, ctx: &Context) {
        if self.window_view.title_dirty && !self.window_view.pending() {
            self.window_view.title_dirty = false;
            let title = if self.window_view.title.is_empty() {
                format!("{} · RCRemote", self.title)
            } else {
                format!("{} · {}", self.window_view.title, self.title)
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }
}
