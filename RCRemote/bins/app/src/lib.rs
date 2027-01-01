//! Shared desktop UI and controller backend, with Windows host services.

mod account;
#[cfg(windows)]
pub mod awake;
#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod capture;
pub mod client;
#[cfg(windows)]
mod clip_files;
pub mod clip_sync;
pub mod connection;
mod device;
pub mod display;
pub mod frontend;
mod full_chroma;
mod full_chroma_session;
pub mod gui;
#[cfg(windows)]
pub mod machine_update;
mod hub;
#[cfg(target_os = "linux")]
mod linux_video;
#[cfg(target_os = "linux")]
pub mod linux_x11_host;
#[cfg(target_os = "linux")]
mod linux_x11_share;
mod locale;
#[cfg(target_os = "macos")]
mod macos_host;
pub(crate) use locale::tr;
pub mod paths;
#[cfg(windows)]
mod prelogin;
pub mod telemetry;
pub mod transfer;

#[cfg(windows)]
mod capturer;
#[cfg(windows)]
mod dpapi;
#[cfg(windows)]
mod dxgi;
#[cfg(windows)]
mod hostsvc;
#[cfg(windows)]
mod hardware_video;
#[cfg(windows)]
pub mod hardware_video_capabilities;
#[cfg(windows)]
mod preferences;
#[cfg(windows)]
mod push;
#[cfg(windows)]
mod relayui;
#[cfg(windows)]
pub mod server;
#[cfg(windows)]
pub mod secure_bridge;
#[cfg(windows)]
pub mod secure_desktop;
#[cfg(windows)]
pub mod secure_service;
#[cfg(windows)]
pub mod virtual_display;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod updater;

#[cfg(all(test, windows))]
mod live_full_chroma;
#[cfg(windows)]
mod window_capture;
mod window_workspace;
