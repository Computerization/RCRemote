//! Shared controller backend used by the Windows and portable graphical apps.

#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod capture;
pub mod client;
pub mod clip_sync;
pub mod display;
pub mod paths;
pub mod telemetry;
pub mod transfer;
