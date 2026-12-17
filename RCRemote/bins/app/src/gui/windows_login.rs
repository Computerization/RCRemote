//! Hand off to a separate, interactive Windows Remote Desktop sign-in.
//! Never use an RCRemote relay, invitation, or token as the RDP endpoint.
use crate::tr;
use eframe::egui::{self, RichText};
use std::net::IpAddr;
use std::path::PathBuf;

pub(super) struct Dialog {
    target: String,
    failed: bool,
}

fn endpoint(value: &str) -> Option<String> {
    let value = value.trim();
    if let Ok(ip) = value.parse::<IpAddr>() {
        if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
            return None;
        }
        return Some(match ip {
            IpAddr::V4(_) => ip.to_string(),
            IpAddr::V6(_) => format!("[{ip}]"),
        });
    }
    if value.len() > 253
        || value.eq_ignore_ascii_case("localhost")
        || !value.bytes().any(|b| b.is_ascii_alphabetic())
    {
        return None;
    }
    let valid = value.split('.').all(|part| {
        (1..=63).contains(&part.len())
            && !part.starts_with('-')
            && !part.ends_with('-')
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    valid.then(|| value.to_owned())
}

fn system_client() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buffer = [0u16; 260];
    // SAFETY: the API receives an exclusive, bounded writable slice.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if len == 0 || len >= buffer.len() {
        return None;
    }
    let dir = std::ffi::OsString::from_wide(&buffer[..len]);
    let path = PathBuf::from(dir).join("mstsc.exe");
    (path.is_absolute() && path.is_file()).then_some(path)
}

impl Dialog {
    pub(super) fn new(name: &str) -> Self {
        // The name is a suggestion only. Always show it before launching.
        Self {
            target: if endpoint(name).is_some() {
                name.to_owned()
            } else {
                String::new()
            },
            failed: false,
        }
    }

    pub(super) fn show(&mut self, ctx: &egui::Context) -> bool {
        let modal = egui::Modal::new(ctx.viewport_id().0.with("windows-sign-in"))
            .frame(egui::Frame::popup(&ctx.style()).inner_margin(20))
            .show(ctx, |ui| {
                ui.set_width(342.0_f32.min(ctx.screen_rect().width() - 56.0));
                ui.heading(tr!("Windows 远程登录", "Windows remote sign-in"));
                ui.add_space(8.0);
                ui.label(tr!("请核对目标计算机名或 IP 地址", "Check the computer name or IP address"));
                let edit = ui.add(egui::TextEdit::singleline(&mut self.target)
                    .desired_width(f32::INFINITY).char_limit(253));
                if edit.changed() {
                    self.failed = false;
                }
                ui.add_space(6.0);
                ui.label(tr!(
                    "将在独立窗口打开 Windows 远程桌面。目标需已启用远程桌面且可直接访问，登录可能锁定该机本地桌面。",
                    "Opens a separate Windows Remote Desktop window. The PC must have Remote Desktop enabled and be reachable directly. Signing in may lock its local desktop."
                ));
                if self.failed {
                    ui.label(RichText::new(tr!("无法启动 Windows 远程桌面。", "Unable to launch Windows Remote Desktop.")).strong());
                }
                let host = endpoint(&self.target);
                ui.add_space(12.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button(tr!("取消", "Cancel")).clicked() {
                        return true;
                    }
                    let open = ui.add_enabled(host.is_some(), egui::Button::new(
                        tr!("打开远程桌面", "Open Remote Desktop")
                    ));
                    if open.clicked() {
                        if let (Some(host), Some(path)) = (host, system_client()) {
                            if std::process::Command::new(path)
                                .arg("/prompt").arg(format!("/v:{host}")).spawn().is_ok()
                            {
                                return true;
                            }
                        }
                        self.failed = true;
                    }
                    false
                }).inner
            });
        modal.inner || modal.should_close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_accepts_only_a_single_host() {
        for host in ["Desk-7", "office.example.org", "192.0.2.10"] {
            assert_eq!(endpoint(host).as_deref(), Some(host));
        }
        assert_eq!(endpoint("2001:db8::1").as_deref(), Some("[2001:db8::1]"));
        for value in [
            "",
            "Remote session 3",
            "relay://example.org/1",
            "host /admin",
            "test@device",
            "a..b",
            "host:3389",
            "/v:host",
            "127.0.0.1",
            "localhost",
        ] {
            assert!(endpoint(value).is_none());
        }
    }
}
