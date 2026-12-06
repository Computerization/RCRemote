//! Shared entry point for all three desktop clients.
//!
//! One implementation of every page: the drawing layer paints from a
//! platform-neutral snapshot, and each platform fills that snapshot in from
//! its own services. Adding a page or changing its look is one edit here.

pub mod app;
pub mod layout;
pub mod motion;
pub mod state;
pub mod theme;
pub mod view;

#[cfg(windows)]
mod file_picker;
mod input;
mod organization;
mod session;
#[cfg(windows)]
mod windows;

use eframe::egui::{self, Context};
use std::sync::{Arc, OnceLock};

static CONTEXT: OnceLock<Context> = OnceLock::new();

fn window_icon() -> Arc<egui::IconData> {
    static ICON: OnceLock<Arc<egui::IconData>> = OnceLock::new();
    ICON.get_or_init(|| {
        Arc::new(
            eframe::icon_data::from_png_bytes(include_bytes!("../../../portable/app.png"))
                .expect("bundled app icon"),
        )
    }).clone()
}

pub(crate) fn wake() {
    if let Some(ctx) = CONTEXT.get() {
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }
}

pub fn run(code: String, token: String) -> Result<(), String> {
    // The token only matters to the Windows host service.
    #[cfg(not(windows))]
    let _ = token;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(window_icon())
            .with_inner_size([980.0, 610.0])
            .with_min_inner_size([560.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native(
        "RCRemote",
        options,
        Box::new(|cc| {
            crate::paths::ensure_dirs();
            let _ = CONTEXT.set(cc.egui_ctx.clone());
            crate::client::set_event_wake(wake);
            theme::load_fonts(&cc.egui_ctx);
            theme::set_appearance(theme::load_appearance());
            #[cfg(windows)]
            let backend = Box::new(windows::WindowsBackend::new(token, cc)) as Box<dyn app::Backend>;
            #[cfg(not(windows))]
            let backend = Box::new(app::NoBackend) as Box<dyn app::Backend>;
            Ok(Box::new(app::Controller::new(code, backend)))
        }),
    )
    .map_err(|error| error.to_string())
}

fn open_folder(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(windows)]
    let launcher = "explorer.exe";
    #[cfg(target_os = "macos")]
    let launcher = "open";
    #[cfg(not(any(windows, target_os = "macos")))]
    let launcher = "xdg-open";
    std::process::Command::new(launcher)
        .arg(path)
        .spawn()
        .map(drop)
}


