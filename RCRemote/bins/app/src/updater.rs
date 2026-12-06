//! Portable Windows x64 updates from the project's GitHub Releases.

use sha2::{Digest, Sha256};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};

const RELEASES: &str = "https://github.com/Computerization/RCRemote/releases";
const MANIFEST: &str = "rcr-windows-x64.manifest";
const ASSET: &str = "rcr-windows-x64.exe";
const MANIFEST_LIMIT: usize = 1024;
const ASSET_LIMIT: usize = 32 * 1024 * 1024;
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub struct Release {
    pub version: String,
    expected_sha256: String,
}

pub struct Update {
    pub version: String,
    executable: Vec<u8>,
}

pub use crate::gui::state::UpdateStatus;

pub enum UpdateEvent {
    Status(UpdateStatus),
    Available(Release),
    Ready(Update),
}

/// Checks the manifest on the caller's scheduler thread.
pub(crate) fn check_release() -> UpdateEvent {
    match discover_release(rcremote::VERSION_STR, download) {
        Ok(Some(release)) => UpdateEvent::Available(release),
        Ok(None) => UpdateEvent::Status(UpdateStatus::Current),
        Err(error) => {
            rcremote::warn2!("[update] check_failed error={error}");
            UpdateEvent::Status(UpdateStatus::Failed)
        }
    }
}

/// Downloads the selected release after the caller has accepted it.
pub fn download_in_background(release: Release) -> Receiver<UpdateEvent> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let event = match download_release(release, download) {
            Ok(update) => UpdateEvent::Ready(update),
            Err(error) => {
                rcremote::warn2!("[update] download_failed error={error}");
                UpdateEvent::Status(UpdateStatus::Failed)
            }
        };
        if tx.send(event).is_ok() {
            crate::gui::wake();
        }
    });
    rx
}

fn discover_release(
    installed: &str,
    fetch: impl FnOnce(&str, usize) -> Result<Option<Vec<u8>>, String>,
) -> Result<Option<Release>, String> {
    let manifest = fetch(
        &format!("{RELEASES}/latest/download/{MANIFEST}"),
        MANIFEST_LIMIT,
    )?
    .ok_or("release manifest missing")?;
    let (version, expected_sha256) = parse_manifest(&manifest)?;
    let installed = version_tuple(installed).ok_or("invalid app version")?;
    if version <= installed {
        return Ok(None);
    }
    let [major, minor, patch] = version;
    Ok(Some(Release {
        version: format!("v{major}.{minor}.{patch}"),
        expected_sha256,
    }))
}

fn download_release(
    release: Release,
    fetch: impl FnOnce(&str, usize) -> Result<Option<Vec<u8>>, String>,
) -> Result<Update, String> {
    let Release {
        version,
        expected_sha256,
    } = release;
    if version.strip_prefix('v').and_then(version_tuple).is_none() {
        return Err("invalid selected release version".into());
    }
    let url = format!("{RELEASES}/download/{version}/{ASSET}");
    let executable = fetch(&url, ASSET_LIMIT)?.ok_or("release asset missing")?;
    verify_executable(&executable, &expected_sha256)?;
    rcremote::info!("[update] ready version={version}");
    Ok(Update {
        version,
        executable,
    })
}

fn version_tuple(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.');
    let version = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(version)
}

fn parse_manifest(manifest: &[u8]) -> Result<([u32; 3], String), String> {
    let mut lines = std::str::from_utf8(manifest)
        .map_err(|error| error.to_string())?
        .lines();
    let version = lines
        .next()
        .and_then(version_tuple)
        .ok_or("invalid release version")?;
    let hash = lines
        .next()
        .filter(|value| value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("invalid release checksum")?;
    if lines.next().is_some() {
        return Err("invalid release manifest".into());
    }
    Ok((version, hash.to_ascii_lowercase()))
}

fn verify_executable(executable: &[u8], expected_sha256: &str) -> Result<(), String> {
    if !executable.starts_with(b"MZ")
        || format!("{:x}", Sha256::digest(executable)) != expected_sha256
    {
        return Err("release asset checksum or executable format did not match".into());
    }
    Ok(())
}

fn system_tool(relative_path: &str) -> Result<Command, String> {
    let root = std::env::var_os("SystemRoot").ok_or("missing Windows system directory")?;
    let mut command = Command::new(PathBuf::from(root).join("System32").join(relative_path));
    command.creation_flags(CREATE_NO_WINDOW);
    Ok(command)
}

fn download(url: &str, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    let output = system_tool("curl.exe")?
        .args([
            "--disable",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--max-redirs",
            "5",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "10",
            "--max-time",
            "90",
            "--max-filesize",
            &max_bytes.to_string(),
            "--write-out",
            "%{http_code}",
            url,
        ])
        .output()
        .map_err(|error| error.to_string())?;
    let mut bytes = output.stdout;
    if !output.status.success() {
        if output.status.code() == Some(22) && bytes.ends_with(b"404") {
            return Ok(None);
        }
        return Err(format!(
            "GitHub release download failed ({})",
            output.status
        ));
    }
    if !bytes.ends_with(b"200") || bytes.len() > max_bytes + 3 {
        return Err("unexpected GitHub release response".into());
    }
    bytes.truncate(bytes.len() - 3);
    Ok(Some(bytes))
}

impl Update {
    pub fn install_after_exit(self) -> Result<(), String> {
        let current = std::env::current_exe().map_err(|error| error.to_string())?;
        let dir = current
            .parent()
            .ok_or("missing app directory")?
            .join(format!(".rcr-update-{}", std::process::id()));
        fs::create_dir(&dir).map_err(|error| error.to_string())?;
        let staged = dir.join("rcr.new");
        let result = (|| -> Result<(), String> {
            fs::write(&staged, self.executable).map_err(|error| error.to_string())?;
            system_tool(r"WindowsPowerShell\v1.0\powershell.exe")?
                .args(["-NoProfile", "-NonInteractive", "-Command", INSTALL_SCRIPT])
                .env("RCR_UPDATE_PID", std::process::id().to_string())
                .env("RCR_UPDATE_CURRENT", current)
                .env("RCR_UPDATE_DIR", &dir)
                .env("RCR_UPDATE_LOG", crate::paths::logs_dir().join("rcr.log"))
                .spawn()
                .map_err(|error| error.to_string())?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(staged);
            let _ = fs::remove_dir(dir);
        }
        result
    }
}

// Windows holds the executable open until the app exits. Keep the old binary
// until the replacement has started so a launch failure can be rolled back.
const INSTALL_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$dir = $env:RCR_UPDATE_DIR
$current = $env:RCR_UPDATE_CURRENT
$appDir = [IO.Path]::GetDirectoryName($current)
$staged = [IO.Path]::Combine($dir, 'rcr.new')
$backup = [IO.Path]::Combine($dir, 'rcr.old')
try {
    $process = Get-Process -Id ([int]$env:RCR_UPDATE_PID) -ErrorAction SilentlyContinue
    if ($process -and !$process.WaitForExit(15000)) {
        throw 'Timed out waiting for RCRemote to close'
    }
    [IO.File]::Replace($staged, $current, $backup)
    try {
        $reopened = Start-Process -FilePath $current -WorkingDirectory $appDir -WindowStyle Normal -PassThru
    } catch {
        $launchError = $_
        [IO.File]::Replace($backup, $current, $staged)
        Start-Process -FilePath $current -WorkingDirectory $appDir -WindowStyle Normal
        throw $launchError
    }
    [IO.File]::Delete($backup)
    try {
        Add-Content -LiteralPath $env:RCR_UPDATE_LOG -Value ('[update] restarted pid=' + $reopened.Id) -Encoding UTF8
    } catch {}
} catch {
    $line = '[update] install_failed error=' + $_.Exception.GetBaseException().Message
    try { Add-Content -LiteralPath $env:RCR_UPDATE_LOG -Value $line -Encoding UTF8 } catch {}
} finally {
    [IO.File]::Delete($staged)
    if (![IO.File]::Exists($backup)) { [IO.Directory]::Delete($dir) }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checking_only_fetches_metadata_and_download_uses_the_selected_release() {
        let exe = b"MZ example executable";
        let hash = format!("{:x}", Sha256::digest(exe));
        let manifest = format!("1.10.0\n{hash}\n");
        let metadata = |url: &str, limit| {
            assert_eq!(url, format!("{RELEASES}/latest/download/{MANIFEST}"));
            assert_eq!(limit, MANIFEST_LIMIT);
            Ok(Some(manifest.as_bytes().to_vec()))
        };

        assert!(discover_release("1.10.0", metadata).unwrap().is_none());
        let selected = discover_release("1.9.12", metadata).unwrap().unwrap();
        assert_eq!(selected.version, "v1.10.0");
        let update = download_release(selected, |url, limit| {
            assert_eq!(url, format!("{RELEASES}/download/v1.10.0/{ASSET}"));
            assert_eq!(limit, ASSET_LIMIT);
            Ok(Some(exe.to_vec()))
        })
        .unwrap();
        assert_eq!(update.version, "v1.10.0");
        assert_eq!(update.executable, exe);

        let selected = discover_release("1.9.12", metadata).unwrap().unwrap();
        assert!(
            download_release(selected, |_, _| Ok(Some(b"MZ different file".to_vec()))).is_err()
        );
    }

    #[test]
    fn release_manifest_and_integrity() {
        let exe = b"MZ example executable";
        let hash = format!("{:X}", Sha256::digest(exe));
        let manifest = format!("1.10.0\r\n{hash}\r\n");
        let (version, checksum) = parse_manifest(manifest.as_bytes()).unwrap();
        assert!(version > version_tuple("1.9.12").unwrap());
        assert!(verify_executable(exe, &checksum).is_ok());
        assert!(verify_executable(b"MZ different file", &checksum).is_err());
        assert!(parse_manifest(format!("../1.10.0\n{hash}").as_bytes()).is_err());
        assert!(parse_manifest(b"1.10.0\nmissing").is_err());
    }
}
