//! A visible, cancellable wait for an ordinary same-account desktop.
//! A boot heartbeat alone never grants access or starts a network connection.
use super::{theme, Session};
use crate::{hub::State, tr};
use eframe::egui::{self, Color32, Ui};
use std::time::{Duration, Instant};

const WAIT_LIMIT: Duration = Duration::from_secs(300);

pub(super) struct Wait {
    owner: u64,
    hub: String,
    device: String,
    deadline: Instant,
}

impl Session {
    pub(in crate::gui) fn waiting_for_desktop(&self) -> bool {
        self.desktop_wait.is_some()
    }

    pub(in crate::gui) fn wait_for_desktop(&mut self, state: &State, id: &str) -> bool {
        if self.opened
            || self.handle.is_some()
            || !state.signed_in
            || !state.online
            || state.github_id == 0
            || state.settings.url.is_empty()
            || state.account.is_empty()
            || state.local_device_id.as_deref() == Some(id)
            || state.controlled_devices.iter().any(|d| d == id)
            || !state
                .boot_devices
                .iter()
                .any(|d| d.id == id && d.name == self.title)
            || state.devices.iter().any(|d| d.id == id)
        {
            return false;
        }
        self.desktop_wait = Some(Wait {
            owner: state.github_id,
            hub: state.settings.url.clone(),
            device: id.to_owned(),
            deadline: Instant::now() + WAIT_LIMIT,
        });
        self.opened = true;
        self.focus();
        true
    }

    /// Ready is consumed once. The caller still has to request a fresh Hub
    /// connection and pass the standard device and session authentication.
    pub(in crate::gui) fn poll_desktop_wait(
        &mut self,
        state: &State,
        id: &str,
        now: Instant,
    ) -> Result<bool, &'static str> {
        let cancelled = tr!("已取消等待桌面", "Desktop wait cancelled");
        let wait = self.desktop_wait.as_ref().ok_or(cancelled)?;
        if now >= wait.deadline {
            return Err(tr!("等待桌面超时", "Timed out waiting for desktop"));
        }
        if self.closed
            || !state.online
            || !state.signed_in
            || state.github_id != wait.owner
            || state.settings.url != wait.hub
            || wait.device != id
            || state.local_device_id.as_deref() == Some(id)
            || state.controlled_devices.iter().any(|d| d == id)
        {
            return Err(cancelled);
        }
        if let Some(device) = state.devices.iter().find(|d| d.id == id) {
            if !device.can_host
                || device.protocol != rcremote::quic::VERSION
                || device.name != self.title
                || !device.account.eq_ignore_ascii_case(&state.account)
            {
                return Err(cancelled);
            }
            self.desktop_wait = None;
            self.repaint = true;
            return Ok(true);
        }
        if !state
            .boot_devices
            .iter()
            .any(|d| d.id == id && d.name == self.title)
        {
            return Err(tr!("设备已离线", "Device went offline"));
        }
        Ok(false)
    }
}

pub(super) fn indicator(ui: &mut Ui, label: &str) {
    let pal = theme::palette();
    let center = ui.max_rect().center();
    let painter = ui.painter();
    let ink = theme::color(pal.bar_ink);
    // A small display glyph, never a simulated Windows credential prompt.
    let screen =
        egui::Rect::from_center_size(center - egui::vec2(0.0, 21.0), egui::vec2(40.0, 26.0));
    painter.rect_stroke(screen, 3, (2.0, ink), egui::StrokeKind::Inside);
    painter.hline(
        center.x - 8.0..=center.x + 8.0,
        screen.bottom() + 5.0,
        (2.0, ink),
    );
    let animated = ui.style().animation_time > 0.0 && !theme::reduced_motion();
    let step = if animated {
        ui.ctx().request_repaint_after(Duration::from_millis(240));
        (ui.input(|i| i.time) * 4.0) as usize % 3
    } else {
        1
    };
    for i in 0..3 {
        let color = if i == step {
            theme::color(pal.accent)
        } else {
            theme::color(pal.bar_ink2)
        };
        painter.rect_filled(
            egui::Rect::from_center_size(
                screen.center() + egui::vec2((i as f32 - 1.0) * 8.0, 0.0),
                egui::Vec2::splat(4.0),
            ),
            0,
            color,
        );
    }
    painter.text(
        center + egui::vec2(0.0, 22.0),
        egui::Align2::CENTER_CENTER,
        label,
        theme::Face::Bold.id(17),
        Color32::WHITE,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::Agent;
    use rcremote::hub::{BootDevice, Device};

    fn pending() -> (Session, Agent) {
        let mut a = Agent::isolated();
        let s = &mut a.state;
        s.settings.url = "https://hub.example.org".into();
        s.github_id = 7;
        s.account = "test".into();
        s.online = true;
        s.signed_in = true;
        s.boot_devices.push(BootDevice {
            id: "id".into(),
            name: "Desk".into(),
        });
        let mut session = Session::new(1, "Desk".into());
        assert!(session.wait_for_desktop(s, "id"));
        (session, a)
    }

    fn ready() -> Device {
        Device {
            id: "id".into(),
            name: "Desk".into(),
            account: "test".into(),
            version: "test".into(),
            can_host: true,
            protocol: rcremote::quic::VERSION,
            host_epoch: None,
        }
    }

    #[test]
    fn boot_wait_reuses_the_viewport_and_starts_only_once() {
        let (mut session, a) = pending();
        let mut state = a.state.clone();
        let id = session.id;
        assert!(session.opened() && !session.connected());
        assert_eq!(
            session.poll_desktop_wait(&state, "id", Instant::now()),
            Ok(false)
        );
        state.boot_devices.clear();
        state.devices.push(ready());
        assert_eq!(
            session.poll_desktop_wait(&state, "id", Instant::now()),
            Ok(true)
        );
        assert_eq!(session.id, id);
        assert!(session.handle.is_none());
        assert!(session
            .poll_desktop_wait(&state, "id", Instant::now())
            .is_err());
    }

    #[test]
    fn stale_or_ineligible_desktops_never_resume_a_wait() {
        for case in 0..10 {
            let (mut session, mut a) = pending();
            let s = &mut a.state;
            s.boot_devices.clear();
            s.devices.push(ready());
            match case {
                0 => s.github_id += 1,
                1 => s.settings.url.clear(),
                2 => s.devices[0].account = "other".into(),
                3 => s.online = false,
                4 => s.devices[0].can_host = false,
                5 => s.controlled_devices.push("id".into()),
                6 => session.closed = true,
                7 => s.devices.clear(),
                8 => s.devices[0].protocol = 0,
                _ => s.devices[0].name = "other".into(),
            }
            assert!(session.poll_desktop_wait(s, "id", Instant::now()).is_err());
        }
        let (mut session, a) = pending();
        assert!(session
            .poll_desktop_wait(&a.state, "id", Instant::now() + WAIT_LIMIT)
            .is_err());
    }
}
