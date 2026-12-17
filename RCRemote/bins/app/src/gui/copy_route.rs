//! Organization codes identify a device already visible to this account.
//! They never carry the organization invitation or a session credential.
use super::{button, configure, configure_popup, control, theme, tr, Action, Snapshot, State, TOUCH};
use eframe::egui;
use rcremote::hub::Device;

pub(crate) const PREFIX: &str = "RCR-DEV-";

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

pub(crate) fn open(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.is_popup_open(popup_id()))
}

pub(crate) fn close(ctx: &egui::Context) {
    if open(ctx) {
        ctx.memory_mut(|m| m.close_popup());
    }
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
    if !open(ui.ctx()) {
        return None;
    }
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        close(ui.ctx());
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
    configure_popup(ui, theme::palette());
    let frame_width = egui::Frame::popup(ui.style()).total_margin().sum().x;
    let width = (response.rect.width() - frame_width).max(0.0);
    let choice = egui::popup_above_or_below_widget(
        ui,
        popup_id(),
        &response,
        egui::AboveOrBelow::Below,
        egui::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            configure(ui);
            ui.set_width(width);
            ui.spacing_mut().interact_size.y = TOUCH;
            if button(
                ui,
                tr!("局域网", "LAN"),
                width,
                false,
                !snapshot.host_code.is_empty(),
            ) {
                return Some(Action::CopyHost);
            }
            let other = control(ui, label, width, false, ready, false, None);
            if !ready {
                other.on_hover_text(if org {
                    tr!(
                        "等待组织服务提供本机设备码",
                        "Waiting for the Hub to provide a device code"
                    )
                } else {
                    tr!("请先在设置中接入独立中继", "Join a relay in Settings first")
                });
            } else if other.clicked() {
                return Some(if org {
                    Action::CopyOrganization
                } else {
                    Action::CopyStandalone
                });
            }
            None
        },
    )
    .flatten();
    ui.set_style(style);
    if choice.is_some() {
        close(ui.ctx());
    }
    choice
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
