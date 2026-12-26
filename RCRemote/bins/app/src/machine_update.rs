//! The installed bridge can launch an official update in the user's session.
//! Requests carry only a release version and a transaction token.

use crate::secure_bridge::SecurityDescriptor;
use crate::secure_desktop::{self, wide, Config, Pipe};
use crate::updater::MachineUpdateSource;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::Security::{ImpersonateLoggedOnUser, RevertToSelf};
use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

const WORKER: &str = "rcr-maintenance.exe";
const SETUP: &str = "rcr-windows-x64-machine-setup.exe";
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn valid_token(token: &str) -> bool {
    token.len() == 14 && token.split('-').count() == 3 && token.split('-').all(|part| {
        part.len() == 4 && part.bytes().all(|b| b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ".contains(&b))
    })
}

fn valid_version(version: &str) -> bool {
    version.strip_prefix('v').is_some_and(|version| {
        version.split('.').count() == 3 && version.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) && part.parse::<u32>().is_ok()
        })
    })
}

fn system_session() -> Result<(), String> {
    if secure_desktop::current_user_sid().as_deref() != Some("S-1-5-18") || secure_desktop::current_session_id() == 0 {
        return Err("Update worker requires the installed bridge's interactive SYSTEM session".into());
    }
    Ok(())
}

pub(crate) fn start(request: &[u8]) -> Result<(), String> {
    system_session()?;
    let (token, version) = std::str::from_utf8(request).ok().and_then(|text| text.split_at_checked(14))
        .filter(|(token, version)| valid_token(token) && valid_version(version))
        .ok_or("Invalid update transaction token or version")?;
    let root = secure_desktop::program_data_dir()?;
    let source = root.join("rcr-secure.exe");
    let current = std::env::current_exe().map_err(|error| error.to_string())?;
    if !secure_desktop::same_path(&source, &current) {
        return Err("Update worker may only start from the protected bridge image".into());
    }
    // A previous worker cannot delete its own executable. Reclaim only the
    // known files in protected update folders after their handles are released.
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            if entry.file_name().to_str().and_then(|name| name.strip_prefix("update-")).is_some_and(valid_token)
                && entry.file_type().is_ok_and(|kind| kind.is_dir() && !kind.is_symlink())
                && entry.metadata().and_then(|metadata| metadata.modified())
                    .is_ok_and(|time| time.elapsed().is_ok_and(|age| age >= Duration::from_secs(24 * 60 * 60)))
                && fs::remove_file(entry.path().join(WORKER)).is_ok()
            {
                let _ = fs::remove_file(entry.path().join(SETUP));
                let _ = fs::remove_dir(entry.path());
            }
        }
    }
    let stage = root.join(format!("update-{token}"));
    fs::create_dir(&stage).map_err(|error| error.to_string())?;
    let worker = stage.join(WORKER);
    let result = fs::copy(&source, &worker).and_then(|_| {
        Command::new(&worker).args(["--machine-update-worker", token, version])
            .current_dir(&root).creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    });
    if let Err(error) = result {
        let _ = fs::remove_file(&worker);
        let _ = fs::remove_dir(&stage);
        return Err(error.to_string());
    }
    Ok(())
}

/// Entry point for the protected copy, which stays alive while Setup restarts the bridge.
pub fn run() -> i32 {
    let result = worker();
    if let Err(error) = result {
        secure_desktop::log_line(&format!("Background update failed: {error}"));
        return 1;
    }
    0
}

fn worker() -> Result<(), String> {
    system_session()?;
    let mut args = std::env::args().skip(2);
    let token = args.next().filter(|token| valid_token(token)).ok_or("Invalid update token")?;
    let version = args.next().filter(|version| valid_version(version)).ok_or("Invalid update version")?;
    let root = secure_desktop::program_data_dir()?;
    let stage = root.join(format!("update-{token}"));
    let image = std::env::current_exe().map_err(|error| error.to_string())?;
    if !secure_desktop::same_path(&image, &stage.join(WORKER)) {
        return Err("Update worker was not started from its protected staging directory".into());
    }
    let config = Config::load()?;
    let current = config.client_path.ok_or("Missing installed application path")?;
    let sid = config.user_sid.filter(|sid| sid.starts_with("S-1-")
        && sid[4..].bytes().all(|b| b.is_ascii_digit() || b == b'-')).ok_or("Invalid enrollment SID")?;
    let descriptor = SecurityDescriptor::from_sddl(&format!("O:SYD:P(A;;GA;;;SY)(A;;0x100000;;;{sid})"))
        .ok_or("Could not create update result security descriptor")?;
    let success = result_event(&token, "ok", &descriptor)?;
    let done = result_event(&token, "done", &descriptor)?;
    let result = enrolled_source(&sid, &token)
        .and_then(|source| install(&root, &stage, &image, &current, &token, &version, source));
    if result.is_ok() {
        unsafe { SetEvent(success.0) }.map_err(|error| error.to_string())?;
    }
    unsafe { SetEvent(done.0) }.map_err(|error| error.to_string())?;
    // Keep the result handles available while the unelevated updater consumes the vote.
    std::thread::sleep(Duration::from_secs(8));
    result
}

fn enrolled_source(sid: &str, transaction: &str) -> Result<MachineUpdateSource, String> {
    let mut token = HANDLE::default();
    unsafe { WTSQueryUserToken(secure_desktop::current_session_id(), &mut token) }
        .map_err(|error| format!("Could not open the enrolled user's session: {error}"))?;
    let token = Pipe(token);
    if secure_desktop::token_user_sid(token.0).as_deref() != Some(sid) {
        return Err("Update session does not belong to the enrolled user".into());
    }

    struct Impersonation;
    impl Drop for Impersonation {
        fn drop(&mut self) {
            if unsafe { RevertToSelf() }.is_err() {
                std::process::abort();
            }
        }
    }

    unsafe { ImpersonateLoggedOnUser(token.0) }
        .map_err(|error| format!("Could not read the enrolled user's update settings: {error}"))?;
    let _impersonation = Impersonation;
    let profile = crate::paths::windows_profile_for(token.0);
    Ok(crate::updater::machine_update_source(profile.as_deref(), transaction))
}

fn result_event(token: &str, name: &str, security: &SecurityDescriptor) -> Result<Pipe, String> {
    let name = wide(&format!(r"Local\RCRemote-update-{token}-broker-{name}"));
    let handle = unsafe { CreateEventW(Some(&security.attributes), true, false, PCWSTR(name.as_ptr())) }
        .map_err(|error| error.to_string())?;
    let event = Pipe(handle);
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Err("Update result event already exists".into());
    }
    Ok(event)
}

fn install(
    root: &Path,
    stage: &Path,
    image: &Path,
    current: &Path,
    token: &str,
    version: &str,
    source: MachineUpdateSource,
) -> Result<(), String> {
    let _running = OpenOptions::new().write(true).create(true).truncate(false).share_mode(0)
        .open(root.join("update.lock")).map_err(|error| format!("Could not lock machine updater: {error}"))?;
    let digest = |path: &Path| -> Result<String, String> {
        fs::read(path).map(|bytes| format!("{:x}", Sha256::digest(bytes))).map_err(|error| error.to_string())
    };
    let original = digest(image)?;
    if digest(current)? != original {
        return Err("Installed application changed before background update".into());
    }
    let setup = stage.join(SETUP);
    let result = (|| {
        crate::updater::download_for_machine_service(version, &setup, source)?;
        let directory = current.parent().ok_or("Missing installation directory")?;
        let log = root.join("update-setup.log");
        let status = Command::new(&setup)
            .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-", "/RESTARTEXITCODE=3010"])
            .arg(format!("/RCRUPDATE={token}"))
            .arg(format!("/RCREXPECTEDSHA256={original}"))
            .arg(prefixed_path("/DIR=", directory))
            .arg(prefixed_path("/LOG=", &log))
            .current_dir(stage).creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .status().map_err(|error| error.to_string())?;
        if !status.success() {
            return Err(format!("Official Setup exited with {status}"));
        }
        Ok(())
    })();
    let _ = fs::remove_file(&setup);
    result
}

fn prefixed_path(prefix: &str, path: &Path) -> std::ffi::OsString {
    let mut value = std::ffi::OsString::from(prefix);
    value.push(path.as_os_str());
    value
}
