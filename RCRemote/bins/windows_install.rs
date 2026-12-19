//! Machine Setup and its staged updater must agree on the installed desktop.
//! Only the 64-bit, machine-wide Inno record is authoritative. The old per-user
//! installer used the same AppId under HKCU.
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
};

pub(crate) const UNINSTALL_KEY: windows_sys::core::PCWSTR = windows_sys::w!(
    "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{01A24BC1-9389-71B4-AD44-5708DBE4B0CE}_is1"
);

pub(crate) fn machine_exe() -> io::Result<PathBuf> {
    let mut value = vec![0u16; 32768];
    let mut bytes = (value.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            UNINSTALL_KEY,
            windows_sys::w!("InstallLocation"),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            value.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let text = String::from_utf16(&value[..(bytes as usize / 2).saturating_sub(1)])
        .map_err(|_| io::ErrorKind::InvalidData)?;
    desktop_in(&text)
}

fn desktop_in(directory: &str) -> io::Result<PathBuf> {
    let path = Path::new(directory);
    let mut parts = path.components();
    if !matches!(parts.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        || parts.next() != Some(Component::RootDir)
        || path.file_name().is_none()
        || !parts.all(|part| matches!(part, Component::Normal(_)))
        || directory[2..].contains([':', '\0'])
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(path.join("rcr.exe"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_default_and_custom_install_locations() {
        for directory in [r"C:\Program Files\RCRemote", r"D:\应用 软件\RCRemote"] {
            let exe = Path::new(directory).join("rcr.exe");
            assert_eq!(desktop_in(directory).unwrap(), exe);
            assert_eq!(desktop_in(&format!(r"{directory}\")).unwrap(), exe);
        }
        for invalid in ["", r"C:\", r"D:app", r"\\host\app", r"D:\..\app", r"D:\app:stream"] {
            assert!(desktop_in(invalid).is_err());
        }
    }
}
