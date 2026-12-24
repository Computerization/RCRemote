use crate::{account::VERIFY_URL, tr};
use eframe::egui::{self, Context};
use reqwest::Url;
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wry::{dpi, NewWindowResponse, PermissionResponse, WebView, WebViewBuilder};

const CONSOLE_PATH: &str = "/api/v1/admin/console";
const LOAD_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) struct Panel {
    origin: String,
    account: u64,
    join_code: Option<String>,
    view: Option<View>,
    error: Option<&'static str>,
}

struct View {
    browser: WebView,
    ready: Rc<Cell<bool>>,
    back_requested: Rc<Cell<bool>>,
    deadline: Instant,
    bounds: wry::Rect,
    visible: bool,
}

impl Panel {
    pub(super) fn new(join_code: Option<String>, origin: String, account: u64) -> Self {
        Self {
            origin,
            account,
            join_code,
            view: None,
            error: None,
        }
    }

    pub(super) fn matches(&self, origin: Option<&str>, account: u64) -> bool {
        origin == Some(self.origin.as_str()) && account == self.account
    }

    pub(super) fn hide(&mut self) {
        if let Some(view) = &mut self.view {
            if view.visible {
                if view.browser.set_visible(false).is_err() {
                    self.view = None;
                } else {
                    view.visible = false;
                }
            }
        }
    }

    pub(super) fn draw(&mut self, ctx: &Context, frame: &eframe::Frame) -> bool {
        if self
            .view
            .as_ref()
            .is_some_and(|view| view.back_requested.get())
        {
            ctx.request_repaint();
            return false;
        }
        let stay = egui::TopBottomPanel::top("organization-management-toolbar")
            .frame(
                egui::Frame::NONE
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(egui::Margin::symmetric(14, 6)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let back = ui
                        .add(
                            egui::Button::new(tr!("返回", "Back")).min_size(egui::vec2(72.0, 44.0)),
                        )
                        .clicked();
                    ui.heading(tr!("组织管理", "Organization Management"));
                    let host = self
                        .origin
                        .split_once("://")
                        .map_or(self.origin.as_str(), |(_, host)| host);
                    ui.add(egui::Label::new(host).truncate())
                        .on_hover_text(&self.origin);
                    !back
                })
                .inner
            })
            .inner;
        if !stay || ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            ctx.request_repaint();
            return false;
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(ctx.style().visuals.panel_fill))
            .show(ctx, |ui| {
                let area = ui.available_rect_before_wrap();
                self.show_browser(ctx, frame, area);
                if let Some(error) = self.error {
                    ui.vertical_centered(|ui| {
                        ui.add_space(32.0);
                        ui.label(error);
                        if ui.button(tr!("重试", "Retry")).clicked() {
                            self.error = None;
                            ctx.request_repaint();
                        }
                    });
                } else if self.view.as_ref().is_none_or(|view| !view.visible) {
                    ui.vertical_centered(|ui| {
                        ui.add_space(32.0);
                        ui.spinner();
                        ui.label(tr!("正在打开组织管理", "Opening organization management"));
                    });
                }
            });
        true
    }

    fn show_browser(&mut self, ctx: &Context, frame: &eframe::Frame, area: egui::Rect) {
        if self.error.is_some() || area.width() < 1.0 || area.height() < 1.0 {
            self.hide();
            return;
        }
        let bounds = view_bounds(ctx, area);
        if self.view.is_none() {
            match self.create_browser(ctx, frame, bounds) {
                Ok(view) => self.view = Some(view),
                Err(error) => {
                    rcremote::warn2!("[admin] could not initialize the management view: {error}");
                    self.error = Some(tr!(
                        "无法启动内置管理面板。",
                        "Could not start the built-in management panel."
                    ));
                }
            }
        }
        let Some(view) = &mut self.view else { return };
        if !view.ready.get() {
            if Instant::now() >= view.deadline {
                self.view = None;
                self.error = Some(tr!("无法打开管理面板。请检查组织服务连接后重试。", "Could not open the management panel. Check the organization connection and retry."));
            } else {
                ctx.request_repaint_after(Duration::from_millis(150));
            }
            return;
        }
        let result = (|| -> wry::Result<()> {
            if view.bounds != bounds {
                view.browser.set_bounds(bounds)?;
                view.bounds = bounds;
            }
            if !view.visible {
                view.browser.set_visible(true)?;
                view.visible = true;
                let _ = view.browser.focus();
            }
            Ok(())
        })();
        if let Err(error) = result {
            rcremote::warn2!("[admin] could not display the management view: {error}");
            self.view = None;
            self.error = Some(tr!(
                "无法显示组织管理面板。",
                "Could not display the management panel."
            ));
        }
    }

    fn create_browser(
        &self,
        ctx: &Context,
        frame: &eframe::Frame,
        bounds: wry::Rect,
    ) -> wry::Result<View> {
        let ready = Rc::new(Cell::new(false));
        let loaded = ready.clone();
        let back_requested = Rc::new(Cell::new(false));
        let back = back_requested.clone();
        let repaint = ctx.clone();
        let oauth = ctx.clone();
        let origin = self.origin.clone();
        let ipc_origin = self.origin.clone();
        let mut storage = wry::WebContext::new(Some(
            crate::paths::data_root().join("organization-management"),
        ));
        let builder = WebViewBuilder::new_with_web_context(&mut storage)
            .with_url(format!("{}{CONSOLE_PATH}", self.origin))
            .with_bounds(bounds)
            .with_visible(false)
            .with_focused(false)
            .with_incognito(true)
            .with_general_autofill_enabled(false)
            .with_autoplay(false)
            .with_devtools(false)
            .with_permission_handler(|_| PermissionResponse::Deny)
            .with_download_started_handler(|_, _| false)
            .with_initialization_script(initialization_script(
                &self.origin,
                self.join_code.as_deref(),
            ))
            .with_navigation_handler(move |url| is_console_url(&url, &origin))
            .with_new_window_req_handler(move |url, _| {
                if url == VERIFY_URL {
                    oauth.open_url(egui::OpenUrl::new_tab(VERIFY_URL));
                    oauth.request_repaint();
                }
                NewWindowResponse::Deny
            })
            .with_ipc_handler(move |message| {
                if is_console_url(&message.uri().to_string(), &ipc_origin) {
                    // These signals only affect the local panel's visibility.
                    match message.body().as_str() {
                        "ready" => loaded.set(true),
                        "back" => back.set(true),
                        _ => return,
                    }
                    repaint.request_repaint();
                }
            });
        #[cfg(windows)]
        let builder = {
            use wry::WebViewBuilderExtWindows;
            builder
                .with_additional_browser_args("")
                .with_browser_accelerator_keys(false)
        };
        let browser = builder.build_as_child(frame)?;
        Ok(View {
            browser,
            ready,
            back_requested,
            deadline: Instant::now() + LOAD_TIMEOUT,
            bounds,
            visible: false,
        })
    }
}

fn view_bounds(ctx: &Context, area: egui::Rect) -> wry::Rect {
    let scale = ctx.pixels_per_point();
    let left = (area.left() * scale).round() as i32;
    let top = (area.top() * scale).round() as i32;
    let right = (area.right() * scale).round() as i32;
    let bottom = (area.bottom() * scale).round() as i32;
    wry::Rect {
        position: dpi::PhysicalPosition::new(left, top).into(),
        size: dpi::PhysicalSize::new((right - left).max(1), (bottom - top).max(1)).into(),
    }
}

fn is_console_url(candidate: &str, origin: &str) -> bool {
    Url::parse(candidate).is_ok_and(|url| {
        url.origin().ascii_serialization() == origin
            && url.path() == CONSOLE_PATH
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
    })
}

fn initialization_script(origin: &str, join_code: Option<&str>) -> String {
    let origin = serde_json::json!(origin);
    let join_code = serde_json::json!(join_code);
    format!(
        r#"(() => {{
        if (window.top !== window || location.origin !== {origin} || location.pathname !== "{CONSOLE_PATH}" || location.search) return;
        document.addEventListener("DOMContentLoaded", () => {{
            const input = document.getElementById("join-code");
            if (!input || !document.getElementById("github-login-form")) return;
            document.documentElement.dataset.rcrDesktop = "true";
            const code = {join_code};
            if (code && !input.value) input.defaultValue = code;
            document.addEventListener("keydown", (event) => {{
                if (!event.repeat && event.altKey && event.key === "ArrowLeft" && !document.querySelector("dialog[open]")) {{
                    event.preventDefault();
                    window.ipc.postMessage("back");
                }}
            }});
            window.ipc.postMessage("ready");
        }}, {{ once: true }});
    }})();"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confines_the_panel_to_the_configured_console_document() {
        let origin = "https://hub.example.test";
        let page = format!("{origin}{CONSOLE_PATH}");
        assert!(is_console_url(&page, origin));
        assert!(is_console_url(&format!("{page}#devices"), origin));
        for candidate in [
            format!("{page}?redirect=1"),
            format!("{page}/"),
            format!("http://hub.example.test{CONSOLE_PATH}"),
            format!("https://hub.example.test:444{CONSOLE_PATH}"),
            format!("https://hub.example.test.evil.test{CONSOLE_PATH}"),
            format!("https://someone@hub.example.test{CONSOLE_PATH}"),
            VERIFY_URL.to_string(),
        ] {
            assert!(!is_console_url(&candidate, origin));
        }
        assert!(is_console_url(
            "http://127.0.0.1:9800/api/v1/admin/console",
            "http://127.0.0.1:9800"
        ));
    }

    #[test]
    fn the_panel_belongs_to_one_organizational_identity() {
        let origin = "https://hub.example.test";
        let panel = Panel::new(None, origin.into(), 9);
        assert!(panel.matches(Some(origin), 9));
        assert!(!panel.matches(None, 9));
        assert!(!panel.matches(Some(origin), 10));
        assert!(!panel.matches(Some("https://hub2.example.test"), 9));
    }
}
