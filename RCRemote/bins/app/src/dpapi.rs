//! Windows user-scoped storage for connection credentials.

use std::path::{Path, PathBuf};
use windows::core::w;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_LOCAL_MACHINE,
    CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

pub(crate) fn save_protected(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let encrypted = protected(bytes, true)?;
    write_private_file(path, encrypted)
}

pub(crate) fn write_machine_protected(path: PathBuf, bytes: &[u8]) -> Result<(), String> {
    let encrypted = protected_machine(bytes, true)?;
    write_private_file(&path, encrypted)
}

fn write_private_file(path: &Path, encrypted: Vec<u8>) -> Result<(), String> {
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
    protected_with_scope(bytes, encrypt, CRYPTPROTECT_UI_FORBIDDEN)
}

/// Machine-scoped protection: any account on this computer can unprotect,
/// which lets the Session-0 service read what the signed-in user published.
pub(crate) fn protected_machine(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
    protected_with_scope(
        bytes,
        encrypt,
        CRYPTPROTECT_UI_FORBIDDEN | CRYPTPROTECT_LOCAL_MACHINE,
    )
}

fn protected_with_scope(bytes: &[u8], encrypt: bool, flags: u32) -> Result<Vec<u8>, String> {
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
                flags,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                flags,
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
