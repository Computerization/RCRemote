use super::{
    chrome, menu, theme, track_menu_navigation, CanvasInput, Context, MenuIcon, MenuRow, RemoteInput,
    Section, Session,
};
use crate::{
    tr,
    window_workspace::{Latest, Picture, Update, MAX_EXTRA_WINDOWS},
};
use eframe::egui::{self, Color32, Pos2, TextureHandle, ViewportBuilder, ViewportId};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Workspace {
    pub(super) available: bool,
    owner: Option<(u32, u32)>,
    next_request: u32,
    windows: BTreeMap<u32, AppWindow>,
}

struct AppWindow {
    catalog_id: u32,
    title: String,
    viewport: ViewportId,
    picture: Option<Picture>,
    texture: Option<TextureHandle>,
    size: [u32; 2],
    epoch: u32,
    fit: bool,
    repaint: bool,
    focus: bool,
    paused: bool,
    menu: bool,
    dock: Option<Pos2>,
    input: RemoteInput,
    resize: super::window_view::ResizeSync,
}

impl Workspace {
    pub(super) fn contains_app(&self, id: u32) -> bool {
        self.windows.values().any(|window| window.catalog_id == id)
    }

    pub(super) fn has_windows(&self) -> bool {
        !self.windows.is_empty()
    }

    pub(super) fn viewports(&mut self, ctx: &Context) -> Vec<(u32, ViewportId, ViewportBuilder)> {
        self.windows
            .iter_mut()
            .map(|(&request, window)| {
                if std::mem::take(&mut window.repaint) || window.focus {
                    ctx.request_repaint_of(window.viewport);
                }
                let builder = ViewportBuilder::default()
                    .with_title(window.title.clone())
                    .with_decorations(false)
                    .with_resizable(true)
                    .with_min_inner_size([240.0, 160.0])
                    .with_inner_size([640.0, 420.0]);
                (request, window.viewport, builder)
            })
            .collect()
    }
}

impl Session {
    pub(super) fn open_app_window(&mut self, id: u32) {
        if let Some(window) = self
            .workspace
            .windows
            .values_mut()
            .find(|window| window.catalog_id == id)
        {
            window.focus = true;
            self.menu = None;
            return;
        }
        if self.workspace.windows.len() == MAX_EXTRA_WINDOWS {
            self.control_notice = Some((
                std::time::Instant::now(),
                tr!(
                    "已打开 4 个远端窗口。先关闭一个视图。",
                    "Four remote windows are open. Close a view to open another."
                )
                .into(),
            ));
            return;
        }
        let Some(handle) = &self.handle else { return };
        let Some(title) = self
            .window_view
            .catalog
            .as_ref()
            .and_then(|catalog| catalog.iter().find(|(entry, _)| *entry == id))
            .map(|(_, title)| title)
        else {
            return;
        };
        self.workspace.next_request = self.workspace.next_request.wrapping_add(1).max(1);
        let request = self.workspace.next_request;
        self.workspace.windows.insert(
            request,
            AppWindow {
                catalog_id: id,
                title: format!("{title}  {}", self.title),
                viewport: ViewportId(self.id.0.with(("remote-app", request))),
                picture: None,
                texture: None,
                size: [0; 2],
                epoch: 0,
                fit: true,
                repaint: true,
                focus: true,
                paused: false,
                menu: false,
                dock: None,
                input: RemoteInput::default(),
                resize: Default::default(),
            },
        );
        handle.open_window(request, id);
        self.menu = None;
    }

    pub(super) fn workspace_available(&mut self, available: bool) {
        self.workspace.available = available;
        if !available && self.workspace.has_windows() {
            if self
                .workspace
                .owner
                .is_some_and(|(request, _)| request != 0)
            {
                self.release_workspace_input();
            }
            if let Some(handle) = &self.handle {
                for window in self.workspace.windows.values() { handle.leave_pointer(window.viewport); }
            }
            self.workspace.windows.clear();
            self.control_notice = Some((
                std::time::Instant::now(),
                tr!(
                    "其他远端窗口的画面连接已中断。",
                    "The picture connection for additional windows ended."
                )
                .into(),
            ));
        }
    }

    pub(super) fn app_window_closed(&mut self, request: u32) {
        if self
            .workspace
            .owner
            .is_some_and(|(active, _)| active == request)
        {
            self.release_workspace_input();
        }
        if let Some(window) = self.workspace.windows.remove(&request) {
            if let Some(handle) = &self.handle { handle.leave_pointer(window.viewport); }
            if window.fit {
                self.control_notice = Some((
                    std::time::Instant::now(),
                    tr!(
                        "无法打开所选窗口。请刷新窗口列表后重试。",
                        "Couldn't open the selected window. Refresh the window list and try again."
                    )
                    .into(),
                ));
            }
        }
    }

    pub(super) fn receive_app_windows(&mut self, latest: Latest) {
        for (request, update) in std::mem::take(&mut *latest.lock().unwrap()) {
            let Some(window) = self.workspace.windows.get_mut(&request) else {
                continue;
            };
            match update {
                Update::Picture(picture)
                    if self.desktop_available && self.secure_desktop.is_none() =>
                {
                    window.picture = Some(picture);
                    window.paused = false;
                    window.repaint = true;
                }
                Update::Picture(_) => {}
                Update::Paused => {
                    if let Some(handle) = &self.handle { handle.leave_pointer(window.viewport); }
                    window.pause();
                    if self
                        .workspace
                        .owner
                        .is_some_and(|(active, _)| active == request)
                    {
                        self.release_workspace_input();
                    }
                }
                Update::Closed => self.app_window_closed(request),
            }
        }
    }

    pub(super) fn pause_app_windows(&mut self) {
        if self
            .workspace
            .owner
            .is_some_and(|(request, _)| request != 0)
        {
            self.release_workspace_input();
        }
        for window in self.workspace.windows.values_mut() {
            if let Some(handle) = &self.handle { handle.leave_pointer(window.viewport); }
            window.pause();
        }
    }

    pub(super) fn release_workspace_input(&mut self) {
        let Some((request, _)) = self.workspace.owner.take() else {
            return;
        };
        let Some(handle) = &self.handle else { return };
        if request == 0 {
            self.input.release(handle);
        } else if let Some(window) = self.workspace.windows.get_mut(&request) {
            window.input.release(handle);
        }
        handle.set_input_epoch(u32::MAX);
    }

    pub(super) fn unbind_primary_input(&mut self) {
        if self
            .workspace
            .owner
            .is_some_and(|(request, _)| request == 0)
        {
            self.release_workspace_input();
        }
    }

    pub(super) fn bind_primary_input(&mut self, ctx: &Context, epoch: u32) -> bool {
        self.bind_workspace_input(ctx, 0, epoch)
    }

    fn bind_workspace_input(&mut self, ctx: &Context, request: u32, epoch: u32) -> bool {
        if self.view_only || epoch == u32::MAX || !ctx.input(|input| input.focused) {
            if self
                .workspace
                .owner
                .is_some_and(|(active, _)| active == request)
            {
                self.release_workspace_input();
            }
            return false;
        }
        if self.workspace.owner != Some((request, epoch)) {
            let switched = self
                .workspace
                .owner
                .is_none_or(|(active, _)| active != request);
            self.release_workspace_input();
            if let Some(handle) = &self.handle {
                handle.set_input_epoch(epoch);
                if epoch != 0 && switched {
                    handle.focus_window(epoch);
                }
                self.workspace.owner = Some((request, epoch));
            }
        }
        true
    }

    pub(super) fn draw_app_window(&mut self, ctx: &Context, request: u32) {
        let system_prompt = self.window_system_prompt_active();
        let Some(window) = self.workspace.windows.get_mut(&request) else {
            return;
        };
        let close = ctx.input(|input| input.viewport().close_requested());
        if close {
            if let Some(handle) = &self.handle {
                handle.close_window(request);
            }
            window.fit = false;
            self.app_window_closed(request);
            ctx.request_repaint_of(self.id);
            return;
        }
        if system_prompt {
            egui::CentralPanel::default().show(ctx, |ui| self.system_prompt_notice(ui));
            return;
        }
        if std::mem::take(&mut window.focus) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        window.present(ctx);
        let epoch = if window.texture.is_some() {
            window.epoch
        } else {
            u32::MAX
        };
        let bound = self.bind_workspace_input(ctx, request, epoch);
        let window = self.workspace.windows.get_mut(&request).unwrap();
        if let (Some(handle), Some(size)) = (
            &self.handle,
            window.resize.take(ctx, window.texture.is_some().then_some(window.size)),
        ) {
            handle.resize_window(window.epoch, size);
        }
        let fullscreen = ctx.input(|i| i.viewport().fullscreen == Some(true));
        track_menu_navigation(ctx);
        let shortcuts = egui::Modifiers::CTRL | egui::Modifiers::ALT;
        if ctx.input_mut(|input| input.consume_key(shortcuts, egui::Key::F11)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }
        if ctx.input_mut(|input| input.consume_key(shortcuts, egui::Key::Space)) {
            window.menu = !window.menu;
        }
        let escape = window.menu
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if escape {
            window.menu = false;
        }
        if !fullscreen {
            chrome::window_border(ctx, window.viewport.0);
        }
        let (dock, _) = chrome::dock(
            ctx,
            window.viewport.0,
            &mut window.dock,
            window.menu,
            true,
            window.texture.is_some(),
            None,
        );
        if escape {
            dock.request_focus();
            ctx.request_repaint();
        }
        if dock.clicked() {
            window.menu = !window.menu;
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(16, 17, 19)))
            .show(ctx, |ui| {
                if let Some(texture) = &window.texture {
                    let available = ui.max_rect().shrink(chrome::BORDER);
                    let size = egui::vec2(window.size[0] as f32, window.size[1] as f32);
                    let area = window.resize.picture_rect(available, size);
                    ui.set_clip_rect(ui.clip_rect().intersect(available));
                    let response = ui.allocate_rect(area, egui::Sense::click_and_drag());
                    ui.painter().image(
                        texture.id(),
                        area,
                        egui::Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    let moving = !window.menu && !dock.clicked()
                        && chrome::caption_drag(ui, area, dock.rect);
                    if let Some(handle) = self.handle.as_ref().filter(|_| !self.view_only) {
                        let mode = if dock.clicked() || moving {
                            CanvasInput::Blocked
                        } else if window.menu {
                            CanvasInput::PressToFocus
                        } else {
                            CanvasInput::Enabled
                        };
                        if !bound && !ui.input(|i| i.focused) {
                            window.input.hover_input(ui, &response, handle, window.size, mode, epoch);
                        }
                        if bound && window
                            .input
                            .forward(ui, &response, handle, window.size, mode, true)
                            && mode == CanvasInput::PressToFocus
                        {
                            window.menu = false;
                        }
                    }
                } else {
                    crate::gui::toast::notice(ctx, if window.paused {
                        tr!("远端窗口已暂停", "Remote window paused")
                    } else {
                        tr!("正在打开远端窗口", "Opening remote window…")
                    });
                    ui.vertical_centered(|ui| {
                        ui.add_space((ui.available_height() * 0.38).max(0.0));
                        if window.paused && self.desktop_available && self.secure_desktop.is_none()
                        {
                            if let Some(handle) = &self.handle {
                                let restore = MenuRow {
                                    icon: MenuIcon::Refresh,
                                    width: 196.0,
                                    label_rows: 2,
                                    style: menu::RowStyle::Filled,
                                    ..Default::default()
                                };
                                if restore.show(ui, tr!("恢复远端窗口", "Restore remote window"), "", false, true).clicked() {
                                    handle.restore_window(request);
                                }
                            }
                        }
                    });
                }
            });
        if window.menu {
            let (bounds, pivot) = chrome::panel_bounds(ctx.screen_rect(), dock.rect, 196.0);
            let palette = theme::palette();
            let panel = egui::Area::new(window.viewport.0.with("app-controls"))
                .order(egui::Order::Foreground)
                .pivot(pivot)
                .fixed_pos(pivot.pos_in_rect(&bounds))
                .constrain_to(bounds)
                .fade_in(false)
                .show(ctx, |ui| {
                    menu::panel_frame(palette)
                        .inner_margin(8)
                        .show(ui, |ui| {
                            ui.set_width(178.0);
                            ui.spacing_mut().item_spacing.y = 4.0;
                            let windows = MenuRow {
                                icon: MenuIcon::Window,
                                height: 36.0,
                                style: menu::RowStyle::Tonal,
                                ..Default::default()
                            };
                            let action = |icon| MenuRow { icon, height: 36.0, ..Default::default() };
                            if windows.show(
                                ui,
                                tr!("远端窗口列表", "Remote windows"),
                                "",
                                false,
                                true,
                            )
                            .clicked()
                            {
                                window.menu = false;
                                window.repaint = true;
                                self.focus_requested = true;
                            }
                            let label = if fullscreen {
                                tr!("退出全屏", "Exit full screen")
                            } else {
                                tr!("全屏", "Full screen")
                            };
                            if action(MenuIcon::Fullscreen).show(ui, label, "Ctrl+Alt+F11", false, true).clicked() {
                                window.menu = false;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(
                                    !fullscreen,
                                ));
                            }
                            if action(MenuIcon::Minimize).show(
                                ui,
                                tr!("最小化视图", "Minimize view"),
                                "",
                                false,
                                true,
                            )
                            .clicked()
                            {
                                window.menu = false;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                            }
                            if action(MenuIcon::Close).show(ui, tr!("关闭视图", "Close view"), "", false, true)
                                .clicked()
                            {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                        });
                })
                .response;
            if panel.clicked_elsewhere() && !dock.clicked() {
                window.menu = false;
            }
        }
        if self.focus_requested && self.menu != Some(Section::Windows) {
            self.show_window_picker();
            ctx.request_repaint_of(self.id);
        }
    }
}

impl AppWindow {
    fn pause(&mut self) {
        self.picture = None;
        self.texture = None;
        self.paused = true;
        self.repaint = true;
    }

    fn present(&mut self, ctx: &Context) {
        let Some(mut picture) = self.picture.take() else {
            return;
        };
        self.epoch = picture.epoch;
        self.size = picture.surface_size;
        for pixel in picture.bgra.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        let image = egui::ColorImage::from_rgba_unmultiplied(
            picture.image_size.map(|side| side as usize),
            &picture.bgra,
        );
        if let Some(texture) = &mut self.texture {
            texture.set(image, egui::TextureOptions::LINEAR);
        } else {
            self.texture =
                Some(ctx.load_texture(self.title.clone(), image, egui::TextureOptions::LINEAR));
        }
        if std::mem::take(&mut self.fit) {
            let max = ctx
                .input(|input| input.viewport().monitor_size)
                .unwrap_or(egui::vec2(960.0, 600.0))
                * 0.82;
            let size =
                egui::vec2(self.size[0] as f32, self.size[1] as f32) / ctx.pixels_per_point();
            let factor = (max.x / size.x).min(max.y / size.y).min(1.0);
            self.resize.fit(
                ctx,
                (size * factor + egui::Vec2::splat(chrome::BORDER * 2.0))
                    .max(egui::vec2(240.0, 160.0)),
            );
        }
    }
}
