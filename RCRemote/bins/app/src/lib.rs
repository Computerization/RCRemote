//! Shared desktop UI and controller backend, with Windows host services.

mod account;
#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod capture;
pub mod client;
pub mod clip_sync;
pub mod connection;
mod device;
pub mod display;
pub mod frontend;
pub mod gui;
mod hub;
mod locale;
pub(crate) use locale::tr;
pub mod paths;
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
mod preferences;
#[cfg(windows)]
mod push;
#[cfg(windows)]
mod relayui;
#[cfg(windows)]
pub mod server;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod updater;
