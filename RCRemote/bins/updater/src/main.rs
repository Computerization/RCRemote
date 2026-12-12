#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod platform;

#[cfg(windows)]
fn main() {
    std::process::exit(platform::run());
}

#[cfg(not(windows))]
fn main() {}
