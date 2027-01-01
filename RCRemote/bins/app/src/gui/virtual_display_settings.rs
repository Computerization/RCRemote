use crate::tr;

pub(super) fn title() -> &'static str {
    tr!("虚拟显示器", "Virtual Display")
}

pub(super) fn configure_label() -> &'static str {
    tr!("配置虚拟显示器", "Configure Virtual Display")
}

#[cfg(windows)]
pub(super) use windows::Settings;

#[cfg(windows)]
pub(super) mod material_dialog {
    use crate::gui::theme::{self, color, Face};
    use eframe::egui;

    pub(in crate::gui) fn show<R>(
        ctx: &egui::Context,
        id: &'static str,
        title: &str,
        content: impl FnOnce(&mut egui::Ui, f32) -> R,
    ) -> egui::ModalResponse<R> {
        let screen = ctx.screen_rect();
        let margin: i8 = if screen.width() < 320.0 { 12 } else { 20 };
        let width = (screen.width() - 2.0 * f32::from(margin) - 24.0).clamp(80.0, 448.0);
        let palette = theme::palette();
        let id = egui::Id::new(id);
        egui::Modal::new(id)
            .area(egui::Modal::default_area(id).fade_in(false))
            .frame(
                egui::Frame::new()
                    .inner_margin(margin)
                    .corner_radius(20)
                    .fill(color(palette.panel))
                    .stroke(egui::Stroke::new(1.0_f32, color(palette.rule))),
            )
            .show(ctx, |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                ui.style_mut()
                    .text_styles
                    .insert(egui::TextStyle::Body, Face::Body.id(15));
                ui.style_mut()
                    .text_styles
                    .insert(egui::TextStyle::Button, Face::Bold.id(15));
                let visuals = ui.visuals_mut();
                visuals.override_text_color = Some(color(palette.ink));
                visuals.widgets.noninteractive.bg_stroke =
                    egui::Stroke::new(1.0_f32, color(palette.rule));
                let heading = ui.label(
                    egui::RichText::new(title)
                        .font(Face::Bold.id(24))
                        .color(color(palette.ink)),
                );
                heading.ctx.accesskit_node_builder(heading.id, |node| {
                    node.set_role(egui::accesskit::Role::Heading);
                    node.set_level(1);
                });
                let content_height = (screen.height() - heading.rect.height() - 154.0).max(32.0);
                content(ui, content_height)
            })
    }

    pub(in crate::gui) fn section<R>(
        ui: &mut egui::Ui,
        contents: impl FnOnce(&mut egui::Ui) -> R,
    ) -> R {
        let width = (ui.available_width() - 24.0).max(0.0);
        egui::Frame::new()
            .inner_margin(12)
            .corner_radius(14)
            .fill(color(theme::palette().paper))
            .show(ui, |ui| {
                ui.set_width(width);
                contents(ui)
            })
            .inner
    }

    pub(in crate::gui) fn button(
        ui: &mut egui::Ui,
        label: &str,
        primary: bool,
        enabled: bool,
    ) -> egui::Response {
        ui.scope(|ui| {
            let palette = theme::palette();
            let accent = color(palette.accent);
            let fill = color(if primary {
                palette.accent
            } else {
                palette.panel
            });
            let ink = color(if primary {
                palette.on_accent
            } else {
                palette.ink
            });
            let state_layer = if primary { ink } else { accent };
            ui.spacing_mut().button_padding = egui::vec2(16.0, 8.0);
            let widgets = &mut ui.visuals_mut().widgets;
            for (visual, opacity) in [
                (&mut widgets.inactive, 0.0),
                (&mut widgets.hovered, 0.08),
                (&mut widgets.active, 0.13),
            ] {
                visual.weak_bg_fill = fill.lerp_to_gamma(state_layer, opacity);
                visual.bg_stroke = egui::Stroke::NONE;
                visual.expansion = 0.0;
            }
            let button = egui::Button::new(
                egui::RichText::new(label)
                    .font(Face::Bold.id(15))
                    .color(ink),
            )
            .min_size(egui::vec2(64.0, 44.0))
            .corner_radius(22)
            .frame(true);
            let response = ui.add_enabled(enabled, button);
            if response.has_focus() {
                ui.painter().rect_stroke(
                    response.rect.shrink(2.0),
                    20,
                    egui::Stroke::new(2.0_f32, if primary { ink } else { accent }),
                    egui::StrokeKind::Inside,
                );
            }
            response
        })
        .inner
    }
}

#[cfg(windows)]
mod windows {
    use super::super::theme::{self, ThemeStyle};
    use super::material_dialog;
    use crate::{tr, virtual_display};
    use eframe::egui;
    use std::sync::mpsc::{self, Receiver, TryRecvError};
    use std::time::{Duration, Instant};

    const OFF: u32 = 0;
    const AUTO: u32 = 1;
    const EXTRA: u32 = 2;
    const STATUS_INTERVAL: Duration = Duration::from_secs(1);

    #[derive(Default)]
    enum Apply {
        #[default]
        Idle,
        Running(Receiver<Result<(), String>>),
        Applied,
        Failed(String),
    }

    #[derive(Clone, Copy)]
    struct Status {
        sampled: Instant,
        mode: u32,
        available: bool,
        active: bool,
    }

    #[derive(Default)]
    pub(in crate::gui) struct Settings {
        open: bool,
        draft: Option<u32>,
        status: Option<Status>,
        apply: Apply,
    }

    impl Settings {
        pub(in crate::gui) fn open(&mut self) {
            self.open = true;
            if !matches!(self.apply, Apply::Running(_)) {
                self.status = None;
            }
        }

        pub(in crate::gui) fn is_open(&self) -> bool {
            self.open
        }

        pub(in crate::gui) fn show(&mut self, ctx: &egui::Context, _style: ThemeStyle) {
            self.poll();
            let running = matches!(self.apply, Apply::Running(_));
            // Reuse the last device sample during configuration and between repaints.
            let status = self
                .status
                .filter(|status| running || status.sampled.elapsed() < STATUS_INTERVAL)
                .unwrap_or_else(|| Status {
                    sampled: Instant::now(),
                    mode: virtual_display::mode(),
                    available: virtual_display::available(),
                    active: virtual_display::active(),
                });
            self.status = Some(status);
            let previous_selection = self.draft.unwrap_or(status.mode);
            let mut selected = previous_selection;
            let response = material_dialog::show(
                ctx,
                "virtual-display-settings",
                super::title(),
                |ui, height| {
                    let narrow = ui.available_width() < 168.0;
                    let feedback_height = match self.apply {
                        Apply::Idle => 0.0,
                        Apply::Failed(_) => 96.0,
                        _ => 34.0,
                    };
                    let extra_actions = if narrow { 52.0 } else { 0.0 };
                    egui::ScrollArea::vertical()
                    .max_height((height - feedback_height - extra_actions).max(32.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        material_dialog::section(ui, |ui| {
                            ui.strong(tr!("已保存模式", "Saved mode"));
                            ui.label(mode_label(status.mode));
                            if !running {
                                if status.available || status.active {
                                    ui.label(readiness(status.mode, status.active));
                                }
                                if !status.available {
                                    ui.label(tr!(
                                        "此安装包未包含虚拟显示器驱动。",
                                        "This installation package does not include the virtual display driver.",
                                    ));
                                }
                            }
                        });

                        ui.add_space(4.0);
                        ui.strong(tr!("启用方式", "When to use the virtual display"));
                        ui.add_enabled_ui(!running, |ui| {
                            for mode in [OFF, AUTO, EXTRA] {
                                let radio = mode_option(ui, mode_label(mode), previous_selection == mode);
                                if radio.clicked() {
                                    selected = mode;
                                }
                                if radio.gained_focus() {
                                    radio.scroll_to_me(None);
                                }
                            }
                        });
                        if selected != previous_selection {
                            self.draft = Some(selected);
                            self.apply = Apply::Idle;
                            ctx.request_repaint();
                        }
                        ui.label(tr!(
                            "始终添加模式也适用于接有 HDMI 等显示欺骗器的电脑。",
                            "Always add also works when a display dummy plug is connected.",
                        ));

                        ui.add_space(4.0);
                        ui.strong(tr!("连接后的显示设置", "Display settings during a session"));
                        ui.label(tr!(
                            "在控制中心选择分辨率和目标帧率。应用模式时，Windows 可能会要求确认安装驱动或授予管理员权限。",
                            "Choose the resolution and target frame rate in Controls. When applying a mode, Windows may prompt for driver installation or administrator approval.",
                        ));
                    });

                    match &self.apply {
                        Apply::Idle => {}
                        Apply::Running(_) => {
                            ui.horizontal_wrapped(|ui| {
                                ui.spinner();
                                ui.label(tr!(
                                    "正在应用设置，请留意 Windows 的授权提示。",
                                    "Applying settings. Check for Windows approval prompts.",
                                ));
                            });
                        }
                        Apply::Applied => {
                            ui.label(tr!("设置已应用。", "Settings applied."));
                        }
                        Apply::Failed(error) => {
                            ui.strong(tr!(
                                "无法应用虚拟显示器设置。",
                                "Could not apply virtual display settings."
                            ));
                            egui::ScrollArea::vertical()
                                .id_salt("virtual-display-error")
                                .max_height(64.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.label(error);
                                });
                        }
                    }

                    ui.separator();
                    let actions = if narrow {
                        egui::Layout::top_down_justified(egui::Align::Center)
                    } else {
                        egui::Layout::right_to_left(egui::Align::Center)
                    };
                    ui.with_layout(actions, |ui| {
                        let failed = matches!(self.apply, Apply::Failed(_));
                        let can_apply = !running
                            && (selected == OFF || status.available)
                            && (selected != status.mode || failed);
                        let label = if failed {
                            tr!("重试", "Retry")
                        } else {
                            tr!("应用", "Apply")
                        };
                        let apply = material_dialog::button(ui, label, true, can_apply).clicked();
                        let close = material_dialog::button(ui, tr!("关闭", "Close"), false, true)
                            .clicked();
                        (apply, close)
                    })
                    .inner
                },
            );

            let (apply, close) = response.inner;
            if apply {
                self.start(selected, ctx);
            }
            if close || response.should_close() {
                self.open = false;
                if matches!(self.apply, Apply::Idle | Apply::Applied) {
                    self.draft = None;
                }
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(STATUS_INTERVAL);
            }
        }

        fn start(&mut self, selected: u32, ctx: &egui::Context) {
            if matches!(self.apply, Apply::Running(_)) {
                return;
            }
            let (sender, receiver) = mpsc::channel();
            let repaint = ctx.clone();
            self.apply = match std::thread::Builder::new()
                .name("virtual-display-configure".into())
                .spawn(move || {
                    let _ = sender.send(virtual_display::configure(selected));
                    repaint.request_repaint();
                }) {
                Ok(_) => Apply::Running(receiver),
                Err(error) => Apply::Failed(error.to_string()),
            };
            ctx.request_repaint();
        }

        fn poll(&mut self) {
            let Apply::Running(receiver) = &self.apply else {
                return;
            };
            self.apply = match receiver.try_recv() {
                Ok(Ok(())) => {
                    self.draft = None;
                    Apply::Applied
                }
                Ok(Err(error)) => Apply::Failed(error),
                Err(TryRecvError::Disconnected) => Apply::Failed(
                    tr!(
                        "后台配置意外结束。",
                        "The background task ended unexpectedly."
                    )
                    .into(),
                ),
                Err(TryRecvError::Empty) => return,
            };
            self.status = None;
        }
    }

    fn mode_option(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
        let palette = theme::palette();
        let panel = theme::color(palette.panel);
        let accent = theme::color(palette.accent);
        let ink = theme::color(palette.ink);
        let mut row = egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(12, 0))
            .corner_radius(12)
            .stroke(egui::Stroke::new(2.0_f32, egui::Color32::TRANSPARENT))
            .begin(ui);
        let row_ui = &mut row.content_ui;
        let width = row_ui.available_width();
        row_ui.spacing_mut().interact_size = egui::vec2(width, 44.0);
        row_ui.spacing_mut().icon_width = 18.0;
        row_ui.spacing_mut().icon_spacing = 10.0;
        let radio_color = if selected { accent } else { ink };
        let widgets = &mut row_ui.visuals_mut().widgets;
        for state in [
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
        ] {
            state.expansion = 0.0;
            state.bg_fill = egui::Color32::TRANSPARENT;
            state.bg_stroke = egui::Stroke::new(1.6_f32, radio_color);
            state.fg_stroke.color = radio_color;
        }
        let response = row_ui.add(egui::RadioButton::new(selected, label));
        row.frame.fill = panel.lerp_to_gamma(
            accent,
            if selected {
                0.13
            } else if response.is_pointer_button_down_on() {
                0.10
            } else if response.hovered() {
                0.06
            } else {
                0.0
            },
        );
        if response.has_focus() {
            row.frame.stroke = egui::Stroke::new(2.0_f32, accent);
        }
        row.end(ui);
        response
    }

    fn mode_label(mode: u32) -> &'static str {
        match mode {
            OFF => tr!("关闭", "Off"),
            AUTO => tr!("无屏时自动启用", "Automatic when no display is connected"),
            EXTRA => tr!(
                "始终添加独立虚拟屏",
                "Always add a separate virtual display"
            ),
            _ => tr!("未知模式", "Unknown mode"),
        }
    }

    fn readiness(mode: u32, active: bool) -> &'static str {
        if active {
            tr!(
                "已就绪，虚拟显示器正在运行。",
                "Ready. The virtual display is active."
            )
        } else {
            match mode {
                OFF => tr!("虚拟显示器已关闭。", "The virtual display is off."),
                AUTO => tr!(
                    "当前未启用，系统无屏时将自动启用。",
                    "Inactive. It will start automatically when no display is connected."
                ),
                _ => tr!(
                    "虚拟显示器尚未就绪。",
                    "The virtual display is not ready yet."
                ),
            }
        }
    }
}
