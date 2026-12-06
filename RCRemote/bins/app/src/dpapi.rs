//! Windows user-scoped storage for connection credentials.

use std::path::Path;
use windows::core::w;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

pub(crate) fn save_protected(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let encrypted = protected(bytes, true)?;
    let mut scratch = path.to_path_buf();
    scratch.set_extension(format!("{}.tmp", rcremote::crypto::gen_token()));
    std::fs::write(&scratch, encrypted).map_err(|error| error.to_string())?;
    if let Err(error) = std::fs::rename(&scratch, path) {
        let _ = std::fs::remove_file(scratch);
        return Err(error.to_string());
    }
    Ok(())
}

pub(crate) fn protected(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                w!("RCRemote"),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
        .map_err(|error| error.to_string())?;
        let result = if out.cbData == 0 || out.pbData.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec()
        };
        let _ = LocalFree(HLOCAL(out.pbData.cast()));
        Ok(result)
    }
}
