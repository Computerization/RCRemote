use super::*;
use crate::gui::dropdown::{self, Icon};

const CARD_ASPECT: f32 = 2.35;
const CARD_MAX_HEIGHT: f32 = 240.0;

fn update_locked(s: &State, id: &str) -> bool {
    matches!(
        s.update_status.get(id).map(String::as_str),
        Some("queued" | "checking" | "updating" | "current" | "updated")
    )
}
#[derive(PartialEq)]
pub(in crate::gui) struct UpdateConfirmation {
    pub(in crate::gui) id: String,
    url: String,
    owner: u64,
    name: String,
    version: String,
}
impl UpdateConfirmation {
    pub(in crate::gui) fn new(s: &State, id: String) -> Option<Self> {
        if !s.signed_in || !s.online || !s.update_devices.contains(&id) || update_locked(s, &id) {
            return None;
        }
        let d = s.devices.iter().find(|d| d.id == id)?;
        Some(Self {
            id,
            url: s.settings.url.clone(),
            owner: s.github_id,
            name: d.name.clone(),
            version: d.version.clone(),
        })
    }
    pub(in crate::gui) fn show(&self, ctx: &egui::Context, s: &State) -> Option<bool> {
        if Self::new(s, self.id.clone()).as_ref() != Some(self) {
            return Some(false);
        }
        let modal = egui::Modal::new("confirm-device-update".into())
            .area(egui::Modal::default_area("confirm-device-update".into()).fade_in(false))
            .frame(egui::Frame::popup(&ctx.style()).fill(theme::color(theme::palette().panel)).inner_margin(22).corner_radius(18))
            .show(ctx, |ui| {
                configure(ui);
                ui.set_width(328.0);
                ui.label(text(tr!("远程更新 RCRemote", "Update RCRemote remotely"), 20, true));
                ui.add_space(8.0);
                ui.label(text(format!("{}  v{}", self.name, self.version), 16, true));
                let notice = tr!(
                    "有新版时会重启这台设备上的 RCRemote，断开当前连接。电脑不会重启。",
                    "If an update is available, RCRemote will restart and disconnect active sessions. The computer won't restart."
                );
                ui.label(text(notice, 15, false));
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let cancel = button(ui, tr!("取消", "Cancel"), 104.0, false, true);
                    let ok = button(ui, tr!("检查并更新", "Check and update"), 190.0, true, true);
                    if cancel { Some(false) } else if ok { Some(true) } else { None }
                }).inner
            });
        modal
            .inner
            .or_else(|| modal.should_close().then_some(false))
    }
}

pub(in crate::gui) fn control_banner(ui: &Ui, snapshot: &Snapshot) {
    if let Some(peer) = &snapshot.controller {
        crate::gui::toast::notice(
            ui.ctx(),
            &format!("{}  {peer}", tr!("正在被控制", "Under remote control")),
        );
    }
}

fn device_action(
    row: &ListedDevice<'_>,
    available: bool,
    controlled: bool,
    waiting: bool,
    ready: bool,
) -> (bool, &'static str, String) {
    let locked = controlled || row.session == DeviceSession::Connected;
    let open = row.session.can_focus();
    let can_connect = if waiting { ready } else { available };
    let enabled = !locked && (open || (row.session == DeviceSession::Idle && can_connect));
    let (caption, label) = if locked {
        (
            tr!("正在被控制", "Under control"),
            tr!(
                format!("{}正在被控制", row.name),
                format!("{} is under remote control", row.name)
            ),
        )
    } else if open {
        (
            tr!("打开会话", "Open Session"),
            tr!(
                format!("打开{}的会话", row.name),
                format!("Open session with {}", row.name)
            ),
        )
    } else if waiting {
        (
            tr!("就绪后连接", "Connect when ready"),
            tr!(
                format!("{}就绪后连接", row.name),
                format!("Connect to {} when ready", row.name)
            ),
        )
    } else {
        (
            tr!("连接", "Connect"),
            tr!(
                format!("连接{}", row.name),
                format!("Connect to {}", row.name)
            ),
        )
    };
    (enabled, caption, label)
}

#[cfg(test)]
pub(in crate::gui) fn device_button(
    ui: &mut Ui,
    row: &ListedDevice<'_>,
    available: bool,
    controlled: bool,
) -> egui::Response {
    let (enabled, caption, label) = device_action(row, available, controlled, false, false);
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            control(ui, caption, 188.0, true, enabled, false, None)
        })
        .inner;
    response
        .ctx
        .accesskit_node_builder(response.id, |node| node.set_label(label));
    response
}

fn device_heading(ui: &mut Ui, name: &str, available: bool, ink: Color32) {
    let p = theme::palette();
    let font_size = if ui.available_width() < 100.0 { 14 } else { 17 };
    ui.horizontal(|ui| {
        let icon_width = 32.0;
        let gap = 6.0;
        ui.spacing_mut().item_spacing.x = gap;
        // The online dot and its stroke extend beyond the monitor outline.
        let (slot, _) = ui.allocate_exact_size(egui::vec2(icon_width, 24.0), egui::Sense::hover());
        let r = egui::Rect::from_min_size(slot.min, egui::vec2(26.0, 24.0));
        let pen = egui::Stroke::new(1.6_f32, ink);
        let screen =
            egui::Rect::from_min_size(r.min + egui::vec2(1.0, 1.0), egui::vec2(23.0, 16.0));
        ui.painter()
            .rect_stroke(screen, 3, pen, egui::StrokeKind::Inside);
        ui.painter().line_segment(
            [
                screen.center_bottom(),
                screen.center_bottom() + egui::vec2(0.0, 4.0),
            ],
            pen,
        );
        ui.painter()
            .hline(r.left() + 7.0..=r.right() - 7.0, r.bottom() - 3.0, pen);
        if available {
            ui.painter().circle(
                screen.right_bottom(),
                4.0,
                Color32::from_rgb(34, 173, 112),
                egui::Stroke::new(1.5_f32, theme::color(p.panel)),
            );
        }
        ui.add(egui::Label::new(text(name, font_size, true).color(ink)).truncate())
            .on_hover_text(name);
    });
}

// A tiny colour field extends a fitted wallpaper into the unused margins.
// Build it once per preview revision. The desktop itself keeps all its pixels.
fn wallpaper_margins(image: &egui::ColorImage) -> egui::ColorImage {
    let [w, h] = image.size;
    let mut result = egui::ColorImage::new([8, 6], Color32::BLACK);
    for y in 0..6 {
        for x in 0..8 {
            let mut total = [0u32; 3];
            for j in 0..8 {
                for i in 0..8 {
                    let pixel = image[(
                        (x * 16 + i * 2 + 1) * w / 128,
                        (y * 16 + j * 2 + 1) * h / 96,
                    )];
                    for c in 0..3 {
                        total[c] += u32::from(pixel[c]);
                    }
                }
            }
            let [r, g, b] = total.map(|v| (v / 64) as u8);
            result[(x, y)] = Color32::from_rgb(r, g, b);
        }
    }
    result
}

fn paint_wallpaper(
    painter: &egui::Painter,
    inner: egui::Rect,
    radius: u8,
    texture: &egui::TextureHandle,
    margins: &egui::TextureHandle,
) {
    let [width, height] = texture.size();
    let aspect = width as f32 / height as f32;
    let card_aspect = inner.aspect_ratio();
    let backdrop_uv = egui::Rect::from_center_size(
        egui::pos2(0.5, 0.5),
        egui::vec2(
            (card_aspect / aspect).min(1.0),
            (aspect / card_aspect).min(1.0),
        ),
    );
    painter.add(
        egui::epaint::RectShape::filled(inner, radius, Color32::from_gray(158))
            .with_texture(margins.id(), backdrop_uv),
    );

    let fit = |bounds: egui::Rect| {
        let width = bounds.width().min(bounds.height() * aspect);
        egui::vec2(width, width / aspect)
    };
    let mut size = fit(inner);
    let margin = (inner.size() - size) * 0.5;
    if margin.x.max(margin.y) < f32::from(radius) {
        // Leave room for the card's rounded corners even when the aspects match.
        size = fit(inner.shrink(f32::from(radius) * (1.0 - std::f32::consts::FRAC_1_SQRT_2)));
    }
    let image = egui::Rect::from_center_size(inner.center(), size);
    let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
    painter.image(texture.id(), image, uv, Color32::WHITE);
}

fn paint_device_footer(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: u8,
    caption: &str,
    enabled: bool,
) {
    let height = (rect.height() * 0.58).min(76.0);
    let top = rect.bottom() - height;
    let radius = f32::from(radius).min(height * 0.5);
    let arc_top = rect.bottom() - radius;
    let mut gradient = egui::Mesh::default();
    gradient.colored_vertex(egui::pos2(rect.left(), top), Color32::TRANSPARENT);
    gradient.colored_vertex(egui::pos2(rect.right(), top), Color32::TRANSPARENT);
    // Follow the rounded bottom edge while interpolating the opacity vertically.
    for step in 0..=8 {
        let angle = step as f32 * std::f32::consts::FRAC_PI_2 / 8.0;
        let (sin, cos) = angle.sin_cos();
        let y = arc_top + radius * sin;
        let inset = radius * (1.0 - cos);
        let shade = Color32::from_black_alpha((232.0 * (y - top) / height) as u8);
        gradient.colored_vertex(egui::pos2(rect.left() + inset, y), shade);
        gradient.colored_vertex(egui::pos2(rect.right() - inset, y), shade);
        let i = 2 * step;
        gradient.add_triangle(i, i + 1, i + 2);
        gradient.add_triangle(i + 1, i + 3, i + 2);
    }
    painter.add(egui::Shape::mesh(gradient));

    let color = if enabled {
        Color32::WHITE
    } else {
        Color32::from_gray(211)
    };
    let center = rect.center_bottom() - egui::vec2(0.0, (rect.height() * 0.18).clamp(15.0, 25.0));
    let arrow_space = if enabled { 28.0 } else { 0.0 };
    let galley = painter.layout_no_wrap(caption.into(), Face::Bold.id(16), color);
    let start = center - egui::vec2((galley.size().x + arrow_space) * 0.5, 0.0);
    if enabled {
        let end = start + egui::vec2(galley.size().x + arrow_space, 0.0);
        let pen = egui::Stroke::new(1.4_f32, color);
        painter.line_segment([end - egui::vec2(19.0, 0.0), end], pen);
        painter.line_segment([end - egui::vec2(4.5, -4.0), end], pen);
        painter.line_segment([end - egui::vec2(4.5, 4.0), end], pen);
    }
    let y = center.y - galley.size().y * 0.5;
    painter
        .with_clip_rect(rect)
        .galley(egui::pos2(start.x, y), galley, color);
}

pub(in crate::gui) fn device_row(ui: &mut Ui, row: &ListedDevice<'_>, s: &State) -> Option<Action> {
    let (status, available) = row.availability(s.online);
    let controlled = s.controlled_devices.iter().any(|id| id == row.id);
    let dimmed = row.offline || !s.online;
    let waiting = row.waiting_for_login && row.session == DeviceSession::Idle;
    let ready = s.online && s.signed_in && s.github_id != 0;
    let (enabled, caption, label) = device_action(row, available, controlled, waiting, ready);
    let disabled_status = if controlled {
        tr!("正在被控制", "Under control")
    } else {
        row.session.status().unwrap_or(status)
    };
    let footer = if !enabled {
        disabled_status
    } else if row.session == DeviceSession::Idle && !waiting {
        tr!("进入桌面", "Enter desktop")
    } else {
        caption
    };

    let p = theme::palette();
    let panel = theme::color(p.panel);
    let ink = theme::color(p.ink);
    let radius = if theme::theme_style() == theme::ThemeStyle::Apple {
        16
    } else {
        10
    };
    let width = ui.available_width();
    let height = (width / CARD_ASPECT).min(CARD_MAX_HEIGHT);
    let (card, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let inner = card.shrink(1.0);
    if !inner.is_positive() {
        return None;
    }
    let painter = ui.painter().clone();
    painter.rect_filled(card, radius, theme::color(p.paper));
    if let Some(preview) = s.desktop_previews.get(row.id) {
        let (texture, margins) = preview.texture[usize::from(dimmed)].get_or_init(|| {
            let mut image = preview.image.clone();
            if dimmed {
                for pixel in &mut image.pixels {
                    let gray = (54 * u16::from(pixel.r())
                        + 183 * u16::from(pixel.g())
                        + 19 * u16::from(pixel.b()))
                        >> 8;
                    *pixel = Color32::from_gray(gray as u8);
                }
            }
            let margins = wallpaper_margins(&image);
            (
                ui.ctx()
                    .load_texture("device wallpaper", image, egui::TextureOptions::LINEAR),
                ui.ctx()
                    .load_texture("wallpaper margins", margins, egui::TextureOptions::LINEAR),
            )
        });
        paint_wallpaper(&painter, inner, radius - 1, texture, margins);
    } else {
        painter.rect_filled(inner, radius - 1, panel);
        if height >= 80.0 {
            let center = egui::pos2(inner.center().x, inner.center().y.max(card.top() + 53.0));
            painter.text(
                center,
                egui::Align2::CENTER_CENTER,
                tr!("暂无桌面预览", "Preview unavailable"),
                Face::Body.id(if height < 108.0 { 12 } else { 14 }),
                ink,
            );
        }
    }
    let dim = Color32::from_rgba_unmultiplied(84, 84, 84, 145);
    if dimmed {
        painter.rect_filled(inner, radius - 1, dim);
    }
    paint_device_footer(&painter, inner, radius - 1, footer, enabled);

    let menu_rect = egui::Rect::from_min_size(
        inner.right_top() + egui::vec2(-TOUCH - 6.0, 6.0),
        egui::Vec2::splat(TOUCH),
    );
    let main_target =
        egui::Rect::from_min_max(card.min, egui::pos2(menu_rect.left(), card.bottom()));
    let open_id = ui.id().with("open-card");
    let mut body = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("device-body")
            .max_rect(main_target),
    );
    if !enabled {
        body.disable();
    }
    let mut hit = body.interact(main_target, open_id, egui::Sense::click());
    hit.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, &label));
    if !enabled {
        hit.ctx
            .accesskit_node_builder(hit.id, |node| node.set_value(disabled_status));
    }
    // Keep the two accessible buttons disjoint while accepting pointer clicks around the menu.
    let pointer_click = egui::Sense::click().difference(egui::Sense::focusable_noninteractive());
    for (side, rect) in [
        (
            "above",
            egui::Rect::from_min_max(
                egui::pos2(menu_rect.left(), card.top()),
                menu_rect.right_top(),
            ),
        ),
        (
            "right",
            egui::Rect::from_min_max(
                menu_rect.right_top(),
                egui::pos2(card.right(), menu_rect.bottom()),
            ),
        ),
        (
            "below",
            egui::Rect::from_min_max(menu_rect.left_bottom(), card.max),
        ),
    ] {
        if enabled {
            hit |= ui.interact(rect, open_id.with(side), pointer_click);
        }
    }
    let title_width = painter
        .layout_no_wrap(row.name.into(), Face::Bold.id(17), ink)
        .size()
        .x;
    let badge = egui::Rect::from_min_size(
        inner.min + egui::vec2(6.0, 10.0),
        egui::vec2((title_width + 62.0).min(width - TOUCH - 20.0), 36.0),
    );
    let (title_fill, title_ink) = if dimmed {
        (
            panel.lerp_to_gamma(Color32::GRAY, 0.20),
            ink.lerp_to_gamma(Color32::GRAY, 0.30),
        )
    } else {
        (panel, ink)
    };
    painter.rect_filled(badge, 14, title_fill);
    let mut header = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("device-heading")
            .max_rect(badge.shrink2(egui::vec2(9.0, 6.0))),
    );
    header.spacing_mut().interact_size.y = 24.0;
    device_heading(&mut header, row.name, !dimmed, title_ink);
    let highlighted = enabled && (hit.hovered() || hit.has_focus());
    painter.rect_stroke(
        card,
        radius,
        egui::Stroke::new(
            if highlighted { 2.0_f32 } else { 1.0_f32 },
            theme::color(if highlighted { p.accent } else { p.rule }),
        ),
        egui::StrokeKind::Inside,
    );
    let open = hit.clicked() && enabled && !ui.memory(|m| m.any_popup_open());
    if enabled {
        hit.on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(footer);
    }
    if let Some(status) = row
        .session
        .status()
        .filter(|_| row.session != DeviceSession::Connected)
    {
        crate::gui::toast::notice(ui.ctx(), &format!("{}  {status}", row.name));
    }

    let more = ui
        .interact(menu_rect, ui.id().with("more"), egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    more.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            tr!("更多操作", "More actions"),
        )
    });
    let popup = more.id.with("actions");
    // egui's proximity hit testing can pick the only enabled widget on an
    // offline card for a click just outside its bounds. Keep keyboard activation.
    if more.clicked()
        && more
            .interact_pointer_pos()
            .is_none_or(|p| menu_rect.contains(p))
    {
        ui.memory_mut(|m| m.toggle_popup(popup));
    }
    let active = more.hovered() || more.has_focus() || ui.memory(|m| m.is_popup_open(popup));
    painter.rect_filled(
        menu_rect,
        22,
        if active {
            theme::color(p.bar_chip)
        } else {
            panel
        },
    );
    for dy in [-7.0, 0.0, 7.0] {
        painter.circle_filled(menu_rect.center() + egui::vec2(0.0, dy), 2.0, ink);
    }
    if !ui.memory(|m| m.is_popup_open(popup)) {
        return open.then(|| Action::OpenDevice(row.id.into()));
    }

    let owned = row
        .device
        .is_none_or(|d| d.account.eq_ignore_ascii_case(&s.account));
    let manage =
        owned && s.signed_in && s.github_id != 0 && s.local_device_id.as_deref() != Some(row.id);
    let mut popup_ui = ui.new_child(egui::UiBuilder::new().id_salt("device-actions"));
    dropdown::style(&mut popup_ui);
    let mut anchor = more;
    anchor.rect.min.x = menu_rect.right() - 206.0;
    let action = egui::popup_below_widget(
        &popup_ui,
        popup,
        &anchor,
        egui::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            dropdown::style(ui);
            let margin = egui::Frame::popup(ui.style()).total_margin().sum().x;
            ui.set_width(anchor.rect.width() - margin);
            if manage
                && dropdown::item(
                    ui,
                    Icon::Info,
                    tr!("设备信息", "Device info"),
                    s.online,
                    false,
                )
                .clicked()
            {
                return Some(Action::ManageDevice(row.id.into(), false));
            }
            let label = match s.update_status.get(row.id).map(String::as_str) {
                Some("queued") => tr!("已排队", "Queued"),
                Some("checking") => tr!("检查中", "Checking"),
                Some("updating") => tr!("更新中", "Updating"),
                Some("failed") => tr!("重试更新", "Retry update"),
                Some("updated") => tr!("已更新", "Updated"),
                Some("current") => tr!("已是最新", "Up to date"),
                _ => tr!("远程更新", "Remote update"),
            };
            let can_update = available
                && s.update_devices.iter().any(|id| id == row.id)
                && !update_locked(s, row.id);
            if dropdown::item(ui, Icon::Update, label, can_update, false).clicked() {
                return Some(Action::UpdateDevice(row.id.into()));
            }
            if manage
                && dropdown::item(
                    ui,
                    Icon::Delete,
                    tr!("删除设备", "Remove device"),
                    s.online,
                    true,
                )
                .clicked()
            {
                return Some(Action::ManageDevice(row.id.into(), true));
            }
            None
        },
    )
    .flatten();
    if action.is_some() {
        ui.memory_mut(|m| m.close_popup());
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_row_has_fixed_geometry_and_shows_the_whole_wallpaper() {
        for (width, size, offline) in [
            (220.0, [320, 160], false),
            (440.0, [320, 160], false),
            (440.0, [160, 320], false),
            (440.0, [470, 200], false),
            (440.0, [800, 160], true),
            (800.0, [320, 160], false),
        ] {
            let ctx = egui::Context::default();
            theme::load_fonts(&ctx);
            ctx.enable_accesskit();
            let mut agent = Agent::isolated();
            agent.state.online = true;
            agent.state.desktop_previews.insert(
                "desk".into(),
                std::sync::Arc::new(crate::hub::TestDevicePreview {
                    revision: "fixture".into(),
                    image: egui::ColorImage::new(size, Color32::BLUE),
                    texture: Default::default(),
                }),
            );
            let device = Device {
                id: "desk".into(),
                name: "Desk".into(),
                host_epoch: None,
                can_host: true,
                account: "owner".into(),
                version: "1.9.8".into(),
                protocol: rcremote::quic::VERSION,
            };
            let row = ListedDevice {
                id: &device.id,
                name: &device.name,
                device: (!offline).then_some(&device),
                waiting_for_login: false,
                offline,
                session: DeviceSession::Idle,
            };
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 300.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            assert!(device_row(ui, &row, &agent.state).is_none())
                        });
                },
            );
            let border = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Rect(rect)
                        if rect.stroke.color == theme::color(theme::palette().rule) =>
                    {
                        Some(rect)
                    }
                    _ => None,
                })
                .unwrap();
            assert!((border.rect.width() - width).abs() < 0.1);
            assert!(
                (border.rect.height() - (width / CARD_ASPECT).min(CARD_MAX_HEIGHT)).abs() < 0.1
            );
            assert_eq!(
                border.corner_radius.nw,
                if theme::theme_style() == theme::ThemeStyle::Apple {
                    16
                } else {
                    10
                }
            );

            let image_index = output
                .shapes
                .iter()
                .position(|shape| {
                    matches!(&shape.shape,
                        egui::Shape::Mesh(mesh) if mesh.texture_id != egui::TextureId::default()
                    )
                })
                .expect("the complete wallpaper should be painted");
            let image = &output.shapes[image_index].shape;
            let egui::Shape::Mesh(mesh) = image else {
                unreachable!()
            };
            let image_rect = image.visual_bounding_rect();
            assert!(border.rect.contains_rect(image_rect));
            assert!(image_rect.center().distance(border.rect.center()) < 0.1);
            assert!((image_rect.aspect_ratio() - size[0] as f32 / size[1] as f32).abs() < 0.001);
            let uv =
                egui::Rect::from_points(&mesh.vertices.iter().map(|v| v.uv).collect::<Vec<_>>());
            assert_eq!(uv.min, egui::Pos2::ZERO);
            assert_eq!(uv.max, egui::pos2(1.0, 1.0));
            assert!(mesh.vertices.iter().all(|v| v.color == Color32::WHITE));

            assert!(!output.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(t) if t.galley.text().contains("1.9.8") || t.galley.text().contains("@owner"))));
            let tree = output.platform_output.accesskit_update.as_ref().unwrap();
            let button = |label| {
                tree.nodes
                    .iter()
                    .find_map(|(_, node)| {
                        (node.role() == egui::accesskit::Role::Button
                            && node.label() == Some(label))
                        .then_some(node)
                    })
                    .expect(label)
            };
            let menu = button("更多操作");
            let connect = button("连接Desk");
            let menu_bounds = menu.bounds().unwrap();
            let connect_bounds = connect.bounds().unwrap();
            assert!(connect_bounds.intersect(menu_bounds).is_empty());
            assert!(connect_bounds.height() >= f64::from(TOUCH));
            assert!(menu_bounds.height() >= f64::from(TOUCH));
            assert!(!menu.is_disabled());
            assert_eq!(connect.is_disabled(), offline);
            if offline {
                assert_eq!(connect.value(), Some("设备离线"));
                assert!(output.shapes[image_index + 1..].iter().any(|shape| matches!(&shape.shape,
                    egui::Shape::Rect(rect) if rect.fill == Color32::from_rgba_unmultiplied(84, 84, 84, 145)
                )));
            } else {
                assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
                    egui::Shape::Text(t) if t.galley.text() == "进入桌面"
                )));
            }
        }
    }

    #[test]
    fn tile_menu_is_independent_of_connect_and_offline_tiles_still_open_info() {
        for offline in [false, true] {
            let ctx = egui::Context::default();
            theme::load_fonts(&ctx);
            let mut agent = Agent::isolated();
            agent.state.signed_in = true;
            agent.state.online = true;
            agent.state.github_id = 5;
            agent.state.account = "owner".into();
            let device = Device {
                id: "desk".into(),
                name: "Desk".into(),
                host_epoch: None,
                can_host: true,
                account: "owner".into(),
                version: "1.9.20".into(),
                protocol: rcremote::quic::VERSION,
            };
            let row = ListedDevice {
                id: "desk",
                name: "Desk",
                device: (!offline).then_some(&device),
                waiting_for_login: false,
                offline,
                session: DeviceSession::Idle,
            };
            let draw = |events| {
                let mut action = None;
                let out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(440.0, 400.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE)
                            .show(ctx, |ui| {
                                let window_fill = ui.visuals().window_fill;
                                let row_spacing = ui.spacing().item_spacing;
                                action = device_row(ui, &row, &agent.state);
                                assert_eq!(ui.visuals().window_fill, window_fill);
                                assert_eq!(ui.spacing().item_spacing, row_spacing);
                            });
                    },
                );
                (out, action)
            };
            let click = |pos| {
                let event = |pressed| egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: Default::default(),
                };
                draw(vec![egui::Event::PointerMoved(pos), event(true)]);
                draw(vec![event(false)]).1
            };
            draw(vec![]);
            if !offline {
                let press = |key| egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                };
                assert!(draw(vec![press(egui::Key::Tab)]).1.is_none());
                assert!(matches!(draw(vec![press(egui::Key::Enter)]).1,
                    Some(Action::OpenDevice(id)) if id == "desk"));
            }
            for pos in [
                egui::pos2(45.0, 30.0),
                egui::pos2(100.0, 100.0),
                egui::pos2(410.0, 3.0),
                egui::pos2(438.0, 28.0),
                egui::pos2(410.0, 150.0),
            ] {
                assert_eq!(
                    matches!(click(pos), Some(Action::OpenDevice(id)) if id == "desk"),
                    !offline
                );
                assert!(
                    !ctx.memory(|m| m.any_popup_open()),
                    "unexpected menu at {pos:?}"
                );
            }
            assert!(click(egui::pos2(410.0, 28.0)).is_none());
            draw(vec![]);
            let out = draw(vec![]).0;
            assert!(
                ctx.memory(|m| m.any_popup_open()),
                "offline={offline} menu did not open"
            );
            assert!(!out.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(t) if matches!(t.galley.text(), "连接" | "就绪后连接" | "打开会话")
            )));
            let info = out
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(t) if t.galley.text() == "设备信息" => {
                        Some(t.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .expect("info must be reachable");
            assert!(matches!(click(info), Some(Action::ManageDevice(id, false)) if id == "desk"));
            assert!(!ctx.memory(|m| m.any_popup_open()));
        }
    }

    #[test]
    fn device_row_keeps_painted_name_clear_of_online_monitor_and_pane_edge() {
        for (short, long) in [
            ("Desk", "Living room workstation".repeat(8)),
            ("电脑", "客厅远程工作站".repeat(16)),
        ] {
            for width in [220.0, 280.0, 560.0] {
                for (name, should_elide) in [(short, false), (long.as_str(), true)] {
                    let ctx = egui::Context::default();
                    theme::load_fonts(&ctx);
                    let mut agent = Agent::isolated();
                    agent.state.online = true;
                    let device = Device {
                        host_epoch: None,
                        id: "desk".into(),
                        name: name.into(),
                        account: "user".into(),
                        version: "1.0".into(),
                        protocol: rcremote::quic::VERSION,
                        can_host: true,
                    };
                    let row = ListedDevice {
                        id: &device.id,
                        name: &device.name,
                        device: Some(&device),
                        waiting_for_login: false,
                        offline: false,
                        session: DeviceSession::Idle,
                    };
                    let mut pane_right = 0.0;
                    let output = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(width, 180.0),
                            )),
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default().frame(egui::Frame::NONE).show(
                                ctx,
                                |ui| {
                                    let pane = ui.available_rect_before_wrap().shrink(16.0);
                                    column(ui, pane, "organization-devices", |ui| {
                                        pane_right = ui.available_rect_before_wrap().right();
                                        ui.push_id(row.id, |ui| device_row(ui, &row, &agent.state));
                                    });
                                },
                            );
                        },
                    );
                    let mut icon = egui::Rect::NOTHING;
                    let mut title = None;
                    for clipped in &output.shapes {
                        match &clipped.shape {
                            egui::Shape::Circle(dot)
                                if dot.fill == Color32::from_rgb(34, 173, 112) =>
                            {
                                icon = icon.union(clipped.shape.visual_bounding_rect());
                            }
                            egui::Shape::Text(text) if text.galley.text() == name => {
                                assert_eq!(text.galley.elided, should_elide, "{name} at {width}");
                                title = Some(clipped.shape.visual_bounding_rect());
                            }
                            _ => {}
                        }
                    }
                    let title = title.expect("device name should paint text");
                    assert!(icon.is_positive(), "the monitor online dot should paint");
                    assert!(title.is_positive(), "{name} at {width}");
                    assert!(icon.right() < title.left(), "{name} at {width}");
                    assert!(title.right() <= pane_right - TOUCH, "{name} at {width}");
                }
            }
        }
    }

    #[test]
    fn remote_update_confirmation_is_bound_to_account_hub_and_target() {
        let mut agent = Agent::isolated();
        let s = &mut agent.state;
        s.signed_in = true;
        s.online = true;
        s.github_id = 7;
        s.devices.push(Device {
            host_epoch: None,
            id: "desk".into(),
            name: "Desk".into(),
            account: "user".into(),
            version: "1.8.41".into(),
            protocol: rcremote::quic::VERSION,
            can_host: true,
        });
        let dialog = |state: &State| UpdateConfirmation::new(state, "desk".into());
        assert!(dialog(s).is_none());
        s.update_devices.push("desk".into());
        let original = dialog(s).unwrap();
        s.controlled_devices.push("desk".into());
        assert!(dialog(s).as_ref() == Some(&original));
        s.github_id += 1;
        assert!(dialog(s).as_ref() != Some(&original));
        s.github_id -= 1;
        s.settings.url.push_str("/changed");
        assert!(dialog(s).as_ref() != Some(&original));
        for status in ["queued", "checking", "updating", "current", "updated"] {
            s.update_status.insert("desk".into(), status.into());
            assert!(dialog(s).is_none());
        }
        s.update_status.insert("desk".into(), "failed".into());
        assert!(dialog(s).is_some());
        s.online = false;
        assert!(dialog(s).is_none());
    }
}
