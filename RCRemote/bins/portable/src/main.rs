#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod input;
mod theme;

use app::Controller;
use eframe::egui;

fn main() -> eframe::Result {
    let mut args = std::env::args().skip(1);
    let code = match args.next().as_deref() {
        Some("--version") => {
            println!("RCRemote {}", rcremote::VERSION_STR);
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("RCRemote  [--connect CODE]  [--version]");
            return Ok(());
        }
        Some("--connect") => args.next(),
        _ => None,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../app.png"))
                    .expect("bundled app icon"),
            )
            .with_inner_size([900.0, 590.0])
            .with_min_inner_size([560.0, 360.0]),
        ..Default::default()
    };
    eframe::run_native(
        "RCRemote",
        options,
        Box::new(|cc| {
            rcr::paths::ensure_dirs();
            theme::style(&cc.egui_ctx);
            Ok(Box::new(Controller::new(code)))
        }),
    )
}
