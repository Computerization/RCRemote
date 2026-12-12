/// External codecs are optional. Privileged hosts cannot use an executable
/// selected through an environment variable or a user-writable directory.
pub(super) fn check() -> Result<(), String> {
    if is_privileged()? {
        Err("External FFmpeg is disabled in elevated or system sessions".into())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn is_privileged() -> Result<bool, String> {
    use std::{ffi::c_void, mem::size_of};
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenElevation,
            TokenIntegrityLevel, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    #[repr(C)]
    #[derive(Default)]
    struct IntegrityInfo {
        label: TOKEN_MANDATORY_LABEL,
        sid_storage: [usize; 16],
    }

    // CreateProcess uses the process token, including when the caller happens
    // to be impersonating a lower-privileged client.
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|err| format!("checking FFmpeg launch privilege: {err}"))?;
    }
    let classify = || {
        let mut elevation = TOKEN_ELEVATION::default();
        let mut actual = 0;
        let mut integrity = IntegrityInfo::default();
        // The OS fills the integrity SID inside the aligned output buffer.
        unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut actual,
            )
            .map_err(|err| format!("checking FFmpeg launch privilege: {err}"))?;
            if elevation.TokenIsElevated != 0 {
                return Ok(true);
            }
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some((&mut integrity as *mut IntegrityInfo).cast::<c_void>()),
                size_of::<IntegrityInfo>() as u32,
                &mut actual,
            )
            .map_err(|err| format!("checking FFmpeg launch integrity: {err}"))?;
            let sid = integrity.label.Label.Sid;
            let count = GetSidSubAuthorityCount(sid)
                .as_ref()
                .copied()
                .filter(|count| *count > 0)
                .ok_or("invalid process integrity SID")?;
            let rid = GetSidSubAuthority(sid, u32::from(count) - 1)
                .as_ref()
                .ok_or("missing process integrity level")?;
            Ok(*rid >= 0x3000) // SECURITY_MANDATORY_HIGH_RID
        }
    };
    let result = classify();
    unsafe {
        let _ = CloseHandle(token);
    }
    result
}

#[cfg(unix)]
fn is_privileged() -> Result<bool, String> {
    unsafe extern "C" {
        fn getuid() -> u32;
        fn geteuid() -> u32;
    }
    let (uid, effective) = unsafe { (getuid(), geteuid()) };
    Ok(effective == 0 || effective != uid)
}

#[cfg(not(any(unix, windows)))]
fn is_privileged() -> Result<bool, String> {
    Err("Cannot verify privilege for external FFmpeg on this platform".into())
}
