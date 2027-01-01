use super::{hint, menu, theme, using_menu_keyboard, MenuIcon, MenuRow, Section, Session};
use crate::tr;
use eframe::egui::{self, Context, Pos2, Rect, Sense, Stroke, StrokeKind};

const DOCK_SIZE: f32 = 52.0;
pub(super) const BORDER: f32 = 2.0;
const EDGE: f32 = 6.0;

pub(super) fn dock(
    ctx: &Context,
    id: egui::Id,
    position: &mut Option<Pos2>,
    open: bool,
    window: bool,
    ready: bool,
    direct_picture: Option<Rect>,
) -> (egui::Response, bool) {
    let screen = ctx.screen_rect();
    let clamp = |pos: Pos2| {
        let minimum = screen.min + egui::vec2(8.0, 8.0);
        let maximum = (screen.max - egui::Vec2::splat(DOCK_SIZE + 8.0)).max(minimum);
        Pos2::new(
            pos.x.clamp(minimum.x, maximum.x),
            pos.y.clamp(minimum.y, maximum.y),
        )
    };
    let pos = clamp(
        position.unwrap_or_else(|| screen.right_bottom() - egui::Vec2::splat(DOCK_SIZE + 12.0)),
    );
    let pal = theme::palette();
    let (response, visible) = egui::Area::new(id.with("session-dock"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .fade_in(false)
        .show(ctx, |ui| {
            let (rect, response) =
                ui.allocate_exact_size(egui::Vec2::splat(DOCK_SIZE), Sense::click_and_drag());
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::Button,
                    true,
                    open,
                    tr!("控制中心", "Controls"),
                )
            });
            let keyboard = using_menu_keyboard(ctx);
            let focused = keyboard && response.has_focus();
            let near_dock = ctx.input(|input| input.pointer.hover_pos().is_some_and(|point| rect.expand(12.0).contains(point)));
            if direct_picture.is_some_and(|picture| picture.intersects(rect))
                && !open && !near_dock && !focused && !response.dragged()
            {
                return (response, false);
            }
            let painter = ui.painter();
            let center = rect.center();
            let (base, ink, icon) = if open {
                (menu::selected_surface(pal), theme::color(pal.ink), MenuIcon::Close)
            } else {
                (theme::color(pal.accent), theme::color(pal.on_accent), if window { MenuIcon::Window } else { MenuIcon::Quality })
            };
            let fill = if response.is_pointer_button_down_on() {
                base.lerp_to_gamma(ink, 0.10)
            } else if response.hovered() && !keyboard {
                base.lerp_to_gamma(ink, 0.08)
            } else {
                base
            };
            let surface = rect.shrink(2.0);
            painter.add(menu::ELEVATION.as_shape(surface, 16));
            painter.rect(
                surface,
                16,
                fill,
                Stroke::new(1.0_f32, theme::color(pal.rule)),
                StrokeKind::Inside,
            );
            if focused {
                painter.rect_stroke(surface.shrink(3.0), 13, (2.0_f32, ink), StrokeKind::Inside);
            }
            icon.paint(painter, center, ink, 1.5);
            if !open && !ready {
                let status = center + egui::vec2(13.0, 13.0);
                painter.circle_stroke(status, 2.5, (1.4_f32, ink));
            }
            (response, true)
        })
        .inner;
    if response.dragged() {
        *position = Some(clamp(pos + response.drag_delta()));
        ctx.request_repaint();
    }
    (hint(response, tr!("控制中心  Ctrl+Alt+Space  可拖动", "Controls  Ctrl+Alt+Space  drag to move")), visible)
}

pub(super) fn panel_bounds(screen: Rect, dock: Rect, width: f32) -> (Rect, egui::Align2) {
    let left = (dock.center().x - width / 2.0).clamp(
        screen.left() + 8.0,
        (screen.right() - width - 8.0).max(screen.left() + 8.0),
    );
    let bottom = screen.bottom() - 8.0;
    let top = screen.top() + 8.0;
    let below = dock.bottom() + 8.0;
    let above = dock.top() - 8.0;
    if (bottom - below).max(above - top) < 480.0 {
        let left_edge = screen.left() + 8.0;
        let right_edge = screen.right() - 8.0;
        let gap = 8.0;
        let left_space = dock.left() - gap - left_edge;
        let right_space = right_edge - dock.right() - gap;
        let side_width = left_space.max(right_space).min(width);
        if side_width >= width.min(330.0) {
            let x = if left_space >= right_space { dock.left() - gap - side_width } else { dock.right() + gap };
            let pivot = if dock.center().y > screen.center().y { egui::Align2::LEFT_BOTTOM } else { egui::Align2::LEFT_TOP };
            return (Rect::from_min_max(egui::pos2(x, top), egui::pos2(x + side_width, bottom)), pivot);
        }
    }
    // A central dock can leave two short strips. Use the full height
    // when neither strip nor side can hold the navigation.
    if (bottom - below).max(above - top) < 450.0 && bottom - top > 0.0 {
        return (Rect::from_min_max(egui::pos2(left, top), egui::pos2(left + width, bottom)), egui::Align2::LEFT_TOP);
    }
    if bottom - below >= above - top {
        (
            Rect::from_min_max(
                egui::pos2(left, below.min(bottom - 1.0)),
                egui::pos2(left + width, bottom),
            ),
            egui::Align2::LEFT_TOP,
        )
    } else {
        (
            Rect::from_min_max(
                egui::pos2(left, top),
                egui::pos2(left + width, above.max(top + 1.0)),
            ),
            egui::Align2::LEFT_BOTTOM,
        )
    }
}

pub(super) fn window_border(ctx: &Context, id: egui::Id) {
    use egui::{CursorIcon, ResizeDirection::*};
    let rect = ctx.screen_rect();
    ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        id.with("window-outline"),
    ))
    .rect_stroke(
        rect,
        0,
        Stroke::new(BORDER, theme::color(theme::palette().accent)),
        egui::StrokeKind::Inside,
    );
    if ctx.input(|input| input.viewport().maximized == Some(true)) {
        return;
    }
    let min = rect.min;
    let max = rect.max;
    let cut = EDGE * 2.0;
    let at = |left, top, right, bottom| {
        Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom))
    };
    let edges = [
        (
            at(min.x, min.y, min.x + cut, min.y + cut),
            NorthWest,
            CursorIcon::ResizeNwSe,
        ),
        (
            at(max.x - cut, min.y, max.x, min.y + cut),
            NorthEast,
            CursorIcon::ResizeNeSw,
        ),
        (
            at(min.x, max.y - cut, min.x + cut, max.y),
            SouthWest,
            CursorIcon::ResizeNeSw,
        ),
        (
            at(max.x - cut, max.y - cut, max.x, max.y),
            SouthEast,
            CursorIcon::ResizeNwSe,
        ),
        (
            at(min.x, min.y + cut, min.x + EDGE, max.y - cut),
            West,
            CursorIcon::ResizeHorizontal,
        ),
        (
            at(max.x - EDGE, min.y + cut, max.x, max.y - cut),
            East,
            CursorIcon::ResizeHorizontal,
        ),
        (
            at(min.x + cut, max.y - EDGE, max.x - cut, max.y),
            South,
            CursorIcon::ResizeVertical,
        ),
        (
            at(min.x + cut, min.y, max.x - cut, min.y + EDGE),
            North,
            CursorIcon::ResizeVertical,
        ),
    ];
    for (index, (edge, direction, cursor)) in edges.into_iter().enumerate() {
        if !edge.is_positive() {
            continue;
        }
        egui::Area::new(id.with(("window-edge", index)))
            .order(egui::Order::Foreground)
            .fixed_pos(edge.min)
            .default_size(edge.size())
            .sense(Sense::hover())
            .constrain(false)
            .fade_in(false)
            .show(ctx, |ui| {
                let (_, response) = ui.allocate_exact_size(edge.size(), Sense::click_and_drag());
                let response = response.on_hover_and_drag_cursor(cursor);
                if response.is_pointer_button_down_on()
                    && ctx.input(|input| input.pointer.primary_pressed())
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
                }
            });
    }
}

/// The middle of the displayed caption moves this viewport. Leave the app's
/// menus and caption buttons at either end available to the remote canvas.
pub(super) fn caption_drag(ui: &egui::Ui, picture: Rect, dock: Rect) -> bool {
    let ctx = ui.ctx();
    let drag_id = ui.id().with("caption-drag");
    if ctx.embed_viewports() || ctx.input(|i| i.viewport().fullscreen == Some(true)) {
        ctx.data_mut(|data| data.remove::<bool>(drag_id));
        return false;
    }
    let screen = ctx.screen_rect();
    let center = picture.center().x;
    let half = (picture.width() * 0.22).min(260.0);
    let seam_half = (picture.width() * 0.30).min(410.0);
    let caption_bottom = picture.top() + 44.0;
    let caption = Rect::from_min_max(
        egui::pos2(center - half, picture.top()),
        egui::pos2(center + half, caption_bottom),
    ).intersect(screen.shrink(EDGE));
    // The trailing edge of a custom title bar can sit lower than its buttons.
    // Keep this seam outside the menus and the system buttons at either end.
    let seam = Rect::from_min_max(
        egui::pos2(center - seam_half, caption_bottom - 3.0),
        egui::pos2(center + seam_half, caption_bottom + 14.0),
    ).intersect(screen.shrink(EDGE));
    let owns = |pos| (caption.contains(pos) || seam.contains(pos)) && !dock.contains(pos);
    let (hover, press, down) = ctx.input(|i| (
        i.pointer.hover_pos().is_some_and(owns),
        i.events.iter().rev().find_map(|event| match event {
            egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed: true, ..
            } => Some(owns(*pos)),
            _ => None,
        }),
        i.focused && i.pointer.primary_down(),
    ));
    let moving = ctx.data_mut(|data| {
        let moving = press.unwrap_or_else(|| data.get_temp(drag_id).unwrap_or(false));
        data.insert_temp(drag_id, moving && down);
        moving
    });
    if press == Some(true) {
        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    if hover || moving {
        ctx.set_cursor_icon(if moving { egui::CursorIcon::Grabbing } else { egui::CursorIcon::Grab });
        let grip = egui::pos2(center, caption.top() + 2.0);
        ui.painter().line_segment(
            [grip - egui::vec2(11.0, 0.0), grip + egui::vec2(11.0, 0.0)],
            Stroke::new(2.0_f32, theme::color(theme::palette().accent)),
        );
    }
    moving
}

#[cfg(test)]
#[test]
fn window_border_shows_direction_at_the_visible_edge() {
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(400.0, 300.0));
    let draw = |events| {
        ctx.run(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ctx| {
            window_border(ctx, egui::Id::new("test-window-border"));
        }).platform_output.cursor_icon
    };
    draw(Vec::new());
    draw(Vec::new());
    let hover = |x, y| draw(vec![egui::Event::PointerMoved(egui::pos2(x, y))]);
    assert_eq!(hover(399.0, 150.0), egui::CursorIcon::ResizeHorizontal);
    assert_eq!(hover(399.0, 299.0), egui::CursorIcon::ResizeNwSe);
    assert_eq!(hover(170.0, 299.0), egui::CursorIcon::ResizeVertical);
    assert_eq!(hover(170.0, 150.0), egui::CursorIcon::Default);
}

#[cfg(test)]
#[test]
fn visible_caption_owns_drag_in_a_letterboxed_view() {
    let ctx = Context::default();
    ctx.set_embed_viewports(false);
    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 500.0));
    let picture = Rect::from_min_size(egui::pos2(95.0, 40.0), egui::vec2(610.0, 420.0));
    let dock = Rect::from_min_size(egui::pos2(430.0, 40.0), egui::vec2(44.0, 44.0));
    for (pos, expected) in [
        (egui::pos2(385.0, 55.0), true),
        (egui::pos2(385.0, 77.0), true),
        (egui::pos2(385.0, 85.0), true),
        (egui::pos2(560.0, 92.0), true),
        (egui::pos2(610.0, 92.0), false),
        (egui::pos2(385.0, 99.0), false),
        (egui::pos2(440.0, 55.0), false),
        (egui::pos2(440.0, 77.0), false),
        (egui::pos2(440.0, 83.0), false),
        (egui::pos2(690.0, 55.0), false),
        (egui::pos2(385.0, 120.0), false),
    ] {
        let pointer = |pressed| egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
        };
        let output = ctx.run(egui::RawInput {
            screen_rect: Some(screen), events: vec![pointer(true), pointer(false)], ..Default::default()
        }, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                assert_eq!(caption_drag(ui, picture, dock), expected);
            });
        });
        let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
        assert_eq!(commands.iter().any(|cmd| matches!(cmd, egui::ViewportCommand::StartDrag)), expected);
    }
}

impl Session {
    pub(super) fn session_actions(&mut self, ui: &mut egui::Ui, fullscreen: bool) -> bool {
        let mut dismissed = false;
        ui.horizontal(|ui| {
            let windows = self.menu == Some(Section::Windows);
            let count = if self.window_view.scoped() { 3.0 } else { 2.0 };
            let available = ui.available_width();
            let gap = ui.spacing().item_spacing.x;
            let show_title = available >= 470.0 && !windows;
            let title_space = if show_title { 110.0 } else { 0.0 };
            let width = ((available - title_space - (count - 1.0) * gap) / count).clamp(1.0, 116.0);
            if show_title {
                ui.allocate_ui(egui::vec2(title_space - gap, 36.0), |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.label(egui::RichText::new(tr!("控制中心", "Controls")).size(17.0).strong()
                            .color(theme::color(theme::palette().ink)));
                    });
                });
                ui.add_space((available - title_space - count * width - (count - 1.0) * gap).max(0.0));
            }
            let action = |icon| MenuRow {
                icon,
                width,
                height: 36.0,
                label_rows: 2,
                style: menu::RowStyle::Outlined,
                ..Default::default()
            };
            let label = if windows {
                tr!("控制中心", "Controls")
            } else {
                tr!("窗口", "Windows")
            };
            let picker = MenuRow {
                style: menu::RowStyle::Tonal,
                ..action(if windows { MenuIcon::Back } else { MenuIcon::Window })
            };
            if picker.show(
                ui,
                label,
                tr!("远程桌面与应用窗口", "Remote desktop and apps"),
                windows,
                self.connected(),
            )
            .clicked()
            {
                if windows {
                    self.menu = Some(Section::Display);
                } else {
                    self.show_window_picker();
                }
            }
            if !show_title { ui.add_space((available - count * width - (count - 1.0) * gap).max(0.0)); }
            let label = if fullscreen {
                tr!("退出全屏", "Exit full screen")
            } else {
                tr!("全屏", "Full screen")
            };
            if action(MenuIcon::Fullscreen).show(ui, label, "Ctrl+Alt+F11", false, true).clicked() {
                self.menu = None;
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                dismissed = true;
            }
            if self.window_view.scoped()
                && action(MenuIcon::Close).show(
                    ui,
                    tr!("关闭视图", "Close view"),
                    tr!("返回远程桌面", "Return to the remote desktop"),
                    false,
                    true,
                )
                .clicked()
            {
                self.choose_window(0);
                dismissed = true;
            }
        });
        let rule_y = ui.next_widget_position().y + 2.0;
        ui.painter().hline(ui.max_rect().x_range(), rule_y, (1.0_f32, theme::color(theme::palette().rule)));
        ui.add_space(8.0);
        dismissed
    }
}
