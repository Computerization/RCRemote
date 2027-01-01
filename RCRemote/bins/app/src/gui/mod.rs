//! Shared entry point for all three desktop clients.
//!
//! Both desktop interfaces render the same platform-neutral state. The
//! controller dispatches Apple main-window frames to its navigation and form
//! views, and Endfield frames to the canvas layout and painter.

pub mod app;
pub mod layout;
pub mod motion;
pub mod state;
pub mod theme;
mod toast;
pub mod view;

mod admin_panel;
mod diagnostic_settings;
pub(crate) mod dropdown;
#[cfg(windows)]
mod file_picker;
#[cfg(windows)]
mod hardware_encoder_settings;
mod input;
#[cfg(windows)]
mod secure_desktop_settings;
#[cfg(target_os = "macos")]
mod macos;
mod organization;
mod relay_catalog;
mod session {
    pub(super) use super::session_state::{code_key, Lifecycle, SessionWindow as Session};

    #[cfg(test)]
    pub(super) mod tests {
        use super::Session;

        pub(in crate::gui) fn live_relay_session() -> (Session, rcremote::net::Conn, rcremote::quic::relay::Service) {
            let (state, peer, relay) = super::super::session_state::tests::live_relay_session();
            (Session::from_state(state), peer, relay)
        }
    }
}
mod session_preferences;
#[path = "session.rs"]
mod session_state;
mod virtual_display_settings;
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

/// Draw the window artwork at the destination's physical pixel size. Keep
/// the texture in this egui context, so it can be reused across theme changes.
pub(super) fn paint_app_icon(painter: &egui::Painter, rect: egui::Rect) {
    use egui::emath::GuiRounding;

    let ctx = painter.ctx();
    let rect = rect.round_to_pixels(painter.pixels_per_point());
    let pixels = (rect.width() * painter.pixels_per_point()).round() as u32;
    if pixels == 0 {
        return;
    }
    let source = window_icon();
    let size = pixels.min(source.width);
    let key = egui::Id::new("rcremote-header-icon");
    let cached = ctx.data(|data| data.get_temp::<egui::TextureHandle>(key));
    let texture = match cached {
        Some(texture) if texture.size()[0] == size as usize => texture,
        _ => {
            use eframe::icon_data::IconDataExt;
            let image = source.to_image().expect("bundled app icon");
            let small = image::imageops::thumbnail(&image, size, size);
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [size as usize, size as usize], small.as_raw(),
            );
            let texture = ctx.load_texture("RCRemote app icon", image, egui::TextureOptions::LINEAR);
            ctx.data_mut(|data| data.insert_temp(key, texture.clone()));
            texture
        }
    };
    let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
    painter.image(texture.id(), rect, uv, egui::Color32::WHITE);
}

pub(crate) fn wake() {
    wake_viewport(egui::ViewportId::ROOT);
}

pub(crate) fn wake_viewport(id: egui::ViewportId) {
    if let Some(ctx) = CONTEXT.get() {
        ctx.request_repaint_of(id);
    }
}

pub fn run(code: String, token: String) -> Result<(), String> {
    // The token only matters to the Windows host service.
    #[cfg(not(windows))]
    let _ = token;
    let options = eframe::NativeOptions {
        // Glow presents all surfaces on the event-loop thread. A blocking
        // swap can hold up input and video for other windows.
        // Let the Windows compositor schedule display of submitted surfaces.
        #[cfg(windows)]
        vsync: false,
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
            crate::full_chroma::start_detection();
            #[cfg(windows)]
            hardware_encoder_settings::start_automatic_detection();
            crate::client::set_event_wake(wake);
            theme::load_fonts(&cc.egui_ctx);
            theme::set_appearance(theme::load_appearance());
            #[cfg(windows)]
            let backend = Box::new(windows::WindowsBackend::new(token, cc)) as Box<dyn app::Backend>;
            #[cfg(target_os = "macos")]
            let backend = Box::new(macos::MacBackend::default()) as Box<dyn app::Backend>;
            #[cfg(not(any(windows, target_os = "macos")))]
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

#[cfg(test)]
mod icon_tests {
    use super::*;

    #[test]
    fn packaged_app_icons_have_visible_pixels_at_every_size() {
        let png = window_icon();
        assert_eq!(png.width, png.height);
        assert!(png.width >= 256);
        assert_eq!(png.rgba.len(), (png.width * png.height * 4) as usize);
        assert!(png.rgba.chunks_exact(4).any(|pixel| pixel[3] != 0));

        let ico = include_bytes!("../../app.ico");
        assert_eq!(&ico[..4], &[0, 0, 1, 0]);
        let count = u16::from_le_bytes(ico[4..6].try_into().unwrap()) as usize;
        let mut sizes = Vec::new();
        for entry in ico[6..6 + count * 16].chunks_exact(16) {
            let size = if entry[0] == 0 { 256 } else { u32::from(entry[0]) };
            assert_eq!(entry[0], entry[1]);
            let len = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
            let at = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
            let frame = image::load_from_memory(&ico[at..at + len]).unwrap().into_rgba8();
            assert_eq!(frame.dimensions(), (size, size));
            assert!(frame.pixels().any(|pixel| pixel[3] != 0), "empty {size}px icon");
            sizes.push(size);
        }
        sizes.sort_unstable();
        assert_eq!(sizes, [16, 20, 24, 32, 40, 48, 64, 128, 256]);
    }
}


