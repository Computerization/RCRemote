//! Preferences for the local Windows application.

use std::io;
use std::os::windows::ffi::OsStrExt;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::*;

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("RCRemote");

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Startup {
    #[default]
    Off,
    ThisCopy,
    OtherCopy,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum CloseBehavior {
    #[default]
    Ask,
    Tray,
    Quit,
}

impl CloseBehavior {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "每次询问",
            Self::Tray => "最小化到托盘",
            Self::Quit => "退出 RCRemote",
        }
    }

    pub fn load() -> Self {
        match std::fs::read(crate::paths::data_root().join("close-behavior")).as_deref() {
            Ok(b"tray") => Self::Tray,
            Ok(b"quit") => Self::Quit,
            _ => Self::Ask,
        }
    }

    pub fn save(self) -> io::Result<()> {
        let value = match self {
            Self::Ask => b"ask".as_slice(),
            Self::Tray => b"tray",
            Self::Quit => b"quit",
        };
        std::fs::write(crate::paths::data_root().join("close-behavior"), value)
    }
}

fn startup_command() -> Result<Vec<u16>, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    Ok(std::iter::once(b'"' as u16)
        .chain(exe.as_os_str().encode_wide())
        .chain([b'"' as u16, 0])
        .collect())
}

pub fn startup() -> Result<Startup, String> {
    let mut bytes = 0;
    let mut result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_VALUE,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(Startup::Off);
    }
    result.ok().map_err(|error| error.to_string())?;
    let mut units = vec![0u16; (bytes as usize).div_ceil(2)];
    result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(units.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(Startup::Off);
    }
    result.ok().map_err(|error| error.to_string())?;
    units.truncate(bytes as usize / 2);
    Ok(if units == startup_command()? {
        Startup::ThisCopy
    } else {
        Startup::OtherCopy
    })
}

pub fn set_startup(enabled: bool) -> Result<(), String> {
    let result = if enabled {
        let command = startup_command()?;
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_VALUE,
                REG_SZ.0,
                Some(command.as_ptr().cast()),
                (command.len() * 2) as u32,
            )
        }
    } else {
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE) };
        if status == ERROR_FILE_NOT_FOUND {
            ERROR_SUCCESS
        } else {
            status
        }
    };
    result.ok().map_err(|error| error.to_string())
}

/// The appearance choice, saved next to the other preferences.
pub fn appearance() -> crate::theme::Appearance {
    match std::fs::read(crate::paths::data_root().join("appearance")).as_deref() {
        Ok(b"light") => crate::theme::Appearance::Light,
        Ok(b"dark") => crate::theme::Appearance::Dark,
        _ => crate::theme::Appearance::System,
    }
}

pub fn set_appearance(appearance: crate::theme::Appearance) -> io::Result<()> {
    let value = match appearance {
        crate::theme::Appearance::System => b"system".as_slice(),
        crate::theme::Appearance::Light => b"light",
        crate::theme::Appearance::Dark => b"dark",
    };
    std::fs::write(crate::paths::data_root().join("appearance"), value)
}

pub fn auto_update() -> io::Result<bool> {
    Ok(!crate::paths::data_root()
        .join("manual-updates")
        .try_exists()?)
}

pub fn set_auto_update(enabled: bool) -> io::Result<()> {
    let marker = crate::paths::data_root().join("manual-updates");
    if enabled {
        match std::fs::remove_file(marker) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    } else {
        std::fs::File::create(marker).map(drop)
    }
}
