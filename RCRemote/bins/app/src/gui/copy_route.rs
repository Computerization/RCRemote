//! Organization codes identify a device already visible to this account.
//! They never carry the organization invitation or a session credential.
use super::{configure, configure_popup, cut_face, theme, tr, Action, Snapshot, State, TOUCH};
use eframe::egui;
use rcremote::hub::Device;

pub(crate) const PREFIX: &str = "RCR-DEV-";
const EXIT_SECONDS: f64 = 0.16;
const TRAVEL: f32 = 6.0;

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(crate) fn local_code(state: &State) -> Option<String> {
    let id = state.local_device_id.as_deref()?;
    (state.signed_in && state.online && valid_id(id)).then(|| format!("{PREFIX}{id}"))
}

pub(crate) fn resolve<'a>(state: &'a State, code: &str) -> Result<&'a Device, &'static str> {
    let id = code
        .strip_prefix(PREFIX)
        .filter(|id| valid_id(id))
        .ok_or(tr!(
            "组织设备码格式错误",
            "Invalid organization device code"
        ))?;
    if !state.signed_in || !state.online {
        return Err(tr!(
            "请先接入该设备所在的组织服务",
            "Connect to the device’s organization first"
        ));
    }
    if state.local_device_id.as_deref() == Some(id) {
        return Err(tr!("不能连接本机", "Cannot connect to this device"));
    }
    let device = state.devices.iter().find(|d| d.id == id).ok_or(tr!(
        "设备未在线或当前账号无访问权限",
        "Device offline or not available to this account"
    ))?;
    if !device.can_host || device.protocol != rcremote::quic::VERSION {
        return Err(tr!(
            "设备不支持被控或协议不兼容",
            "Hosting unavailable or incompatible protocol"
        ));
    }
    if state.controlled_devices.iter().any(|d| d == id) {
        return Err(tr!("设备正在被控制", "Device already under control"));
    }
    Ok(device)
}

fn popup_id() -> egui::Id {
    egui::Id::new("copy-connection-route")
}

#[derive(Clone, Default)]
struct MenuPaint {
    shapes: Vec<egui::epaint::ClippedShape>,
    closed_at: Option<f64>,
    last_pass: u64,
}

impl MenuPaint {
    fn capture(ctx: &egui::Context, opacity: f32) {
        let layer = egui::LayerId::new(egui::Order::Foreground, popup_id());
        let shapes = ctx.graphics_mut(|graphics| {
            let list = graphics.entry(layer);
            if opacity < 1.0 {
                list.transform(egui::emath::TSTransform::from_translation(egui::vec2(
                    0.0,
                    TRAVEL * (1.0 - opacity),
                )));
            }
            list.all_entries().cloned().collect()
        });
        let closed_at = (!open(ctx)).then(|| ctx.input(|input| input.time));
        let paint = Self {
            shapes,
            closed_at,
            last_pass: ctx.cumulative_pass_nr(),
        };
        ctx.data_mut(|data| data.insert_temp(popup_id(), paint));
        if closed_at.is_some() {
            ctx.request_repaint();
        }
    }

    fn draw_exit(ctx: &egui::Context) {
        let Some(mut paint) = ctx.data_mut(|data| data.remove_temp::<Self>(popup_id())) else {
            return;
        };
        let pass = ctx.cumulative_pass_nr();
        if pass.saturating_sub(paint.last_pass) > 1 {
            return;
        }
        let now = ctx.input(|input| input.time);
        let elapsed = now - *paint.closed_at.get_or_insert(now);
        if elapsed >= EXIT_SECONDS {
            return;
        }
        let progress = (elapsed / EXIT_SECONDS) as f32;
        let offset = egui::vec2(0.0, TRAVEL * progress.powi(2));
        // The closing image has no area or widgets and cannot receive input.
        let layer = egui::LayerId::new(egui::Order::Foreground, popup_id().with("exit"));
        let mut painter = ctx.layer_painter(layer);
        painter.set_opacity(1.0 - progress);
        for entry in &paint.shapes {
            let mut shape = entry.shape.clone();
            shape.translate(offset);
            painter
                .with_clip_rect(entry.clip_rect.translate(offset))
                .add(shape);
        }
        paint.last_pass = pass;
        ctx.data_mut(|data| data.insert_temp(popup_id(), paint));
        ctx.request_repaint();
    }
}

pub(crate) fn open(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.is_popup_open(popup_id()))
}

pub(crate) fn close(ctx: &egui::Context) {
    if open(ctx) {
        ctx.memory_mut(|m| m.close_popup());
    }
    ctx.data_mut(|data| data.remove::<MenuPaint>(popup_id()));
}

pub(crate) fn picker(
    ui: &mut egui::Ui,
    response: egui::Response,
    snapshot: &Snapshot,
    state: &State,
) -> Option<Action> {
    if !ui.is_enabled() {
        close(ui.ctx());
        return None;
    }
    if response.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup_id()));
    }
    if open(ui.ctx()) && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        ui.memory_mut(|m| m.close_popup());
    }

    let animated = ui.ctx().style().animation_time > 0.0;
    if !animated {
        ui.ctx()
            .data_mut(|data| data.remove::<MenuPaint>(popup_id()));
    }
    if !open(ui.ctx()) {
        if animated {
            MenuPaint::draw_exit(ui.ctx());
        }
        return None;
    }
    let org = state.signed_in;
    let ready = if org {
        local_code(state).is_some()
    } else {
        snapshot
            .relay_registration
            .as_ref()
            .and_then(|r| r.code.as_deref())
            .is_some_and(|code| !code.is_empty())
    };
    let label = if org {
        tr!("组织服务", "Organization")
    } else {
        tr!("独立中继", "Standalone Relay")
    };
    let style = ui.style().clone();
    let palette = theme::palette();
    configure_popup(ui, palette);
    ui.visuals_mut().window_stroke.color = theme::color(palette.ink);
    let frame_width = egui::Frame::popup(ui.style()).total_margin().sum().x;
    let width = (response.rect.width() - frame_width).max(0.0);
    let result = egui::popup_above_or_below_widget(
        ui,
        popup_id(),
        &response,
        egui::AboveOrBelow::Below,
        egui::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            configure(ui);
            ui.set_width(width);
            let lan = menu_row(
                ui,
                tr!("局域网", "LAN"),
                width,
                !snapshot.host_code.is_empty(),
                palette,
            );
            let other = menu_row(ui, label, width, ready, palette);
            let choice = if lan.clicked() {
                Some(Action::CopyHost)
            } else if ready && other.clicked() {
                Some(if org {
                    Action::CopyOrganization
                } else {
                    Action::CopyStandalone
                })
            } else {
                None
            };
            if !ready {
                other.on_hover_text(if org {
                    tr!(
                        "等待组织服务提供本机设备码",
                        "Waiting for the Hub to provide a device code"
                    )
                } else {
                    tr!("请先在设置中接入独立中继", "Join a relay in Settings first")
                });
            }
            (choice, ui.painter().opacity())
        },
    );
    ui.set_style(style);
    let (choice, opacity) = result?;
    if choice.is_some() && open(ui.ctx()) {
        ui.memory_mut(|m| m.close_popup());
    }
    if animated {
        MenuPaint::capture(ui.ctx(), opacity);
    }
    choice
}

pub(in crate::gui) fn menu_row(
    ui: &mut egui::Ui,
    label: &str,
    width: f32,
    enabled: bool,
    palette: theme::Palette,
) -> egui::Response {
    let width = width.min(ui.available_width()).max(16.0);
    let inset = if width < 100.0 { 4.0 } else { 10.0 };
    let ink = theme::color(if enabled { palette.link() } else { palette.ink2 });
    let galley = ui.painter().layout(
        label.to_owned(),
        theme::Face::Bold.id(15),
        egui::Color32::PLACEHOLDER,
        width - 2.0 * inset,
    );
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, TOUCH.max(galley.size().y + 16.0)),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));

    let pressed =
        response.clicked() || (response.is_pointer_button_down_on() && response.contains_pointer());
    let focused = enabled && response.has_focus();
    let active = enabled && (response.hovered() || pressed);
    let label_ink = if active {
        theme::color(palette.on_accent)
    } else {
        ink
    };
    if enabled {
        let fill = if active {
            palette.accent
        } else {
            palette.link_surface()
        };
        ui.painter().add(cut_face(
            rect.shrink(1.0),
            8.0,
            theme::color(fill),
            egui::Stroke::new(1.0_f32, label_ink),
        ));
        if focused {
            ui.painter().add(cut_face(
                rect.shrink(3.5),
                6.0,
                egui::Color32::TRANSPARENT,
                egui::Stroke::new(1.5_f32, label_ink),
            ));
        }
        if pressed {
            let edge = egui::Rect::from_min_size(
                rect.left_top() + egui::vec2(2.0, 2.0),
                egui::vec2(3.0, rect.height() - 4.0),
            );
            ui.painter().rect_filled(edge, 0, label_ink);
        }
    }
    let label_area = rect.shrink2(egui::vec2(inset, 0.0));
    let origin = label_area.center() - galley.size() / 2.0;
    ui.painter()
        .with_clip_rect(label_area)
        .galley(origin, galley, label_ink);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn organization_code_requires_a_visible_available_device() {
        let mut hub = crate::hub::Agent::isolated();
        let s = &mut hub.state;
        s.local_device_id = Some("my-id".into());
        assert!(local_code(s).is_none());
        s.signed_in = true;
        s.online = true;
        let code = local_code(s).unwrap();
        assert_eq!(code, "RCR-DEV-my-id");
        assert!(resolve(s, &code).is_err());
        assert!(resolve(s, "RCR-DEV-unknown").is_err());
        assert!(resolve(s, "RCR-DEV-a b").is_err());
        s.devices.push(Device {
            id: "other".into(),
            name: "Desk".into(),
            can_host: true,
            protocol: rcremote::quic::VERSION,
            account: String::new(),
            version: "1.8.56".into(),
            host_epoch: None,
        });
        assert_eq!(resolve(s, "RCR-DEV-other").unwrap().name, "Desk");
        s.controlled_devices.push("other".into());
        assert!(resolve(s, "RCR-DEV-other").is_err());
        s.controlled_devices.clear();
        s.online = false;
        assert!(resolve(s, "RCR-DEV-other").is_err());
    }
}
