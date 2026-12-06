//! Shared controller backend used by the Windows and portable graphical apps.

#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod capture;
pub mod client;
pub mod clip_sync;
pub mod connection;
pub mod display;
pub mod frontend;
pub mod paths;
pub mod telemetry;
pub mod transfer;
