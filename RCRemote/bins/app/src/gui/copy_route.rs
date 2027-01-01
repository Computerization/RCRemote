//! Organization codes identify a device already visible to this account.
//! They never carry the organization invitation or a session credential.
use super::{tr, Action, Snapshot, State};
use crate::gui::dropdown::{self, Icon};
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

pub(super) fn trigger(ui: &mut egui::Ui) -> egui::Response {
    let open = open(ui.ctx());
    dropdown::trigger(ui, Icon::Copy, tr!("允许他人访问", "Share this device"), open)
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
        response.request_focus();
        ui.memory_mut(|m| m.toggle_popup(popup_id()));
    }
    if !open(ui.ctx()) {
        return None;
    }
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        close(ui.ctx());
        response.request_focus();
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
    let screen = ui.ctx().screen_rect();
    let side = if screen.bottom() - response.rect.bottom() < 112.0
        && response.rect.top() - screen.top() > screen.bottom() - response.rect.bottom()
    {
        egui::AboveOrBelow::Above
    } else {
        egui::AboveOrBelow::Below
    };
    let choice = dropdown::popup(ui, popup_id(), &response, side, |ui| {
        let lan = dropdown::item(
            ui,
            Icon::Copy,
            tr!("局域网", "LAN"),
            !snapshot.host_code.is_empty(),
            false,
        );
        let other = dropdown::item(ui, Icon::Network, label, ready, false);
        let other_clicked = other.clicked();
        if !ready {
            other.on_disabled_hover_text(if org {
                tr!(
                    "等待组织服务提供本机设备码",
                    "Waiting for the Hub to provide a device code"
                )
            } else {
                tr!("请先在设置中接入独立中继", "Join a relay in Settings first")
            });
        }
        if lan.clicked() {
            Some(Action::CopyHost)
        } else if other_clicked {
            Some(if org {
                Action::CopyOrganization
            } else {
                Action::CopyStandalone
            })
        } else {
            None
        }
    })
    .flatten();
    if choice.is_some() {
        close(ui.ctx());
        response.request_focus();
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
