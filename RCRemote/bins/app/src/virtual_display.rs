//! Optional Windows user-mode display driver. The service owns the SWD handle.
//! Only an elevated installed copy can stage the pinned package and change policy.
pub(crate) mod service;

use crate::{paths, secure_desktop, tr};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use windows::core::{w, PCWSTR};
use windows::Win32::{
    Foundation::{CloseHandle, GetLastError, ERROR_FILE_EXISTS, WAIT_OBJECT_0},
    System::{
        Registry::*,
        Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE},
    },
    UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW},
};
const POLICY: PCWSTR = w!("SOFTWARE\\RCRemote\\VirtualDisplay");
const PACKAGE: [(&str, &str); 3] = [
    (
        "MttVDD.inf",
        "2cb2bbf71a3174bc37e5e12be245eb8b767b6b3aac0ab2b36da55ccc61f943b9",
    ),
    (
        "MttVDD.cat",
        "ee3501e3120210e16cf198b57cac55b23f4ad41a58f597199d99c47d6a5f5ac8",
    ),
    (
        "MttVDD.dll",
        "b0e39e6ea01171f1dca7b047d09100400f40883ce6a4fe1b37eb80ac095d7828",
    ),
];

#[link(name = "setupapi")]
extern "system" {
    fn SetupCopyOEMInfW(
        inf: *const u16,
        media: *const u16,
        media_type: u32,
        style: u32,
        destination: *mut u16,
        size: u32,
        required: *mut u32,
        component: *mut *mut u16,
    ) -> i32;
}

fn package() -> Option<PathBuf> {
    if !paths::is_machine_install() {
        return None;
    }
    Some(paths::machine_exe()?.parent()?.join("virtual-display"))
}

pub(crate) fn available() -> bool {
    package().is_some_and(|p| PACKAGE.iter().all(|(file, _)| p.join(file).is_file()))
}

pub(crate) fn mode() -> u32 {
    let mut value = 0u32;
    let mut size = 4u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            POLICY,
            w!("Mode"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if result.is_ok() && value <= 2 {
        value
    } else {
        0
    }
}

pub(crate) fn active() -> bool {
    service::active()
}

fn verify_package(dir: &Path) -> bool {
    PACKAGE.iter().all(|(name, expected)| {
        let path = dir.join(name);
        path.symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() < 1024 * 1024)
            && std::fs::read(path)
                .is_ok_and(|data| format!("{:x}", Sha256::digest(data)) == *expected)
    })
}

fn owned_inf(name: &str) -> bool {
    name.strip_prefix("oem")
        .and_then(|s| s.strip_suffix(".inf"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn stage(dir: &Path) -> Result<(), u32> {
    use std::os::windows::ffi::OsStrExt;
    if !verify_package(dir) {
        return Err(13);
    }
    let inf: Vec<u16> = dir
        .join("MttVDD.inf")
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut dest = [0u16; 512];
    // SPOST_PATH and SP_COPY_NOOVERWRITE. Never take ownership of an existing package.
    let ok = unsafe {
        SetupCopyOEMInfW(
            inf.as_ptr(),
            std::ptr::null(),
            1,
            8,
            dest.as_mut_ptr(),
            dest.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        let e = unsafe { GetLastError() };
        return if e == ERROR_FILE_EXISTS {
            Ok(())
        } else {
            Err(e.0)
        };
    }
    let end = dest.iter().position(|&v| v == 0).unwrap_or(dest.len());
    let path = String::from_utf16_lossy(&dest[..end]).to_ascii_lowercase();
    if let Some(name) = Path::new(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| owned_inf(s))
    {
        let data = secure_desktop::wide(name);
        let result = unsafe {
            RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                POLICY,
                w!("OwnedInf"),
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                (data.len() * 2) as u32,
            )
        };
        if result.is_err() {
            return Err(result.0);
        }
    }
    Ok(())
}

pub fn configure_elevated(arg: Option<&str>) -> i32 {
    let new_mode = match arg {
        Some("0") => 0u32,
        Some("1") => 1,
        Some("2") => 2,
        _ => return 87,
    };
    let Some(dir) = package() else { return 2 };
    if new_mode != 0 {
        if secure_desktop::service_status() != secure_desktop::ServiceStatus::Running {
            return 1062;
        }
        if let Err(e) = stage(&dir) {
            return e as i32;
        }
    }
    unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            POLICY,
            w!("Mode"),
            REG_DWORD.0,
            Some((&new_mode as *const u32).cast()),
            4,
        )
        .0 as i32
    }
}

pub(crate) fn configure(requested: u32) -> Result<(), String> {
    if requested > 2 || !paths::is_machine_install() || (requested != 0 && !available()) {
        return Err(tr!(
            "请使用 Windows 正式安装包安装虚拟屏组件。",
            "Install the virtual display component using Windows Setup."
        )
        .into());
    }
    let exe = paths::machine_exe()
        .ok_or_else(|| tr!("未找到安装目录", "Installation folder not found").to_owned())?;
    let file = secure_desktop::wide(&exe.to_string_lossy());
    let parameters = secure_desktop::wide(&format!("--configure-virtual-display {requested}"));
    let mut launch = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        ..Default::default()
    };
    let mut code = 1u32;
    unsafe {
        ShellExecuteExW(&mut launch).map_err(|e| e.to_string())?;
        if launch.hProcess.is_invalid() {
            return Err(tr!("无法启动配置程序", "Could not launch setup").into());
        }
        let result = WaitForSingleObject(launch.hProcess, INFINITE) == WAIT_OBJECT_0
            && GetExitCodeProcess(launch.hProcess, &mut code).is_ok();
        let _ = CloseHandle(launch.hProcess);
        if result && code == 0 && mode() == requested {
            return Ok(());
        }
    }
    Err(tr!(format!("虚拟显示器配置失败，Windows 错误 0x{code:08X}。请检查驱动安装许可和安全桌面服务。"),
        format!("Virtual display configuration failed (0x{code:08X}). Check driver approval and the secure desktop service.")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bundled_virtual_display_package_matches_release() {
        assert!(verify_package(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../installer/virtual-display")
        ));
        assert!(owned_inf("oem123.inf"));
        for invalid in [
            "oem.inf",
            "oem4.inf.bak",
            "MttVDD.inf",
            "../oem2.inf",
            "oem-1.inf",
        ] {
            assert!(!owned_inf(invalid));
        }
    }
    #[test]
    fn invalid_policy_never_elevates_or_changes_displays() {
        assert_eq!(configure_elevated(Some("3")), 87);
        assert!(configure(9).is_err());
    }
}
