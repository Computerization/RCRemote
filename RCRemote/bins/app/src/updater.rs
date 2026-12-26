//! Windows x64 machine Setup updates from the project's GitHub Releases.

use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};

mod github_release;
mod native_handoff;
mod remote_attempt;
mod windows_proxy;

pub(crate) use remote_attempt::{
    previous_remote_update, restarted_remote_update, valid_request_id,
};

const RELEASES: &str = "https://github.com/Computerization/RCRemote/releases";
// Older clients apply the legacy manifest to a per-user installation in place.
const MANIFEST: &str = "rcr-windows-x64-machine.manifest";
const ASSET: &str = "rcr-windows-x64-machine-setup.exe";
const MANIFEST_LIMIT: usize = 1024;
const ASSET_LIMIT: usize = 32 * 1024 * 1024;
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub struct Release {
    pub version: String,
    checksums: Checksums,
}

pub struct Update {
    pub version: String,
    setup: Vec<u8>,
    checksums: Checksums,
}

pub(crate) struct MachineUpdateSource {
    setup: Option<Vec<u8>>,
    proxy: Option<String>,
}

#[derive(Debug)]
pub(crate) enum InstallHandoff {
    ExitForSetup,
    Background(std::process::Child),
}

struct Checksums {
    setup: String,
    installed: String,
}

pub use crate::gui::state::UpdateStatus;

pub enum UpdateEvent {
    Status(UpdateStatus),
    Available(Release),
    Ready(Update),
}

#[cfg(test)]
pub(crate) fn fixture_release() -> Release {
    discover_release("1.0.0", |_, _| {
        Ok(Some(
            format!("1.0.1\n{}\n{}\n", "01".repeat(32), "23".repeat(32)).into_bytes(),
        ))
    })
    .unwrap()
    .unwrap()
}

/// Checks the manifest on the caller's scheduler thread.
pub(crate) fn check_release() -> UpdateEvent {
    if crate::paths::is_machine_install() {
        native_handoff::collect_finished_stages(&native_handoff::machine_staging_root());
    }
    match discover_release_for(
        rcremote::VERSION_STR,
        crate::paths::legacy_migration_pending(),
        |url, limit| github_release::fetch_asset(url, None, MANIFEST, limit, download_request),
    ) {
        Ok(Some(release)) => UpdateEvent::Available(release),
        Ok(None) => UpdateEvent::Status(UpdateStatus::Current),
        Err(error) => {
            rcremote::warn2!("[update] check_failed error={error}");
            UpdateEvent::Status(UpdateStatus::Failed)
        }
    }
}

pub(crate) fn migration_pending() -> bool {
    crate::paths::legacy_migration_pending()
}

/// Downloads the selected release after the caller has accepted it.
pub fn download_in_background(release: Release) -> Receiver<UpdateEvent> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let tag = release.version.clone();
        let event = match download_release(release, |url, limit| {
            github_release::fetch_asset(url, Some(&tag), ASSET, limit, download_request)
        })
        .and_then(|update| {
            if crate::paths::legacy_migration_pending() {
                native_handoff::wait_for_legacy_handoff()?;
            }
            Ok(update)
        }) {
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

#[cfg(test)]
fn discover_release(
    installed: &str,
    fetch: impl FnOnce(&str, usize) -> Result<Option<Vec<u8>>, String>,
) -> Result<Option<Release>, String> {
    discover_release_for(installed, false, fetch)
}

fn discover_release_for(
    installed: &str,
    migration: bool,
    fetch: impl FnOnce(&str, usize) -> Result<Option<Vec<u8>>, String>,
) -> Result<Option<Release>, String> {
    let manifest = fetch(
        &format!("{RELEASES}/latest/download/{MANIFEST}"),
        MANIFEST_LIMIT,
    )?
    .ok_or("release manifest missing")?;
    let (version, checksums) = parse_manifest(&manifest)?;
    let installed = version_tuple(installed).ok_or("invalid app version")?;
    if version < installed || (version == installed && !migration) {
        return Ok(None);
    }
    let [major, minor, patch] = version;
    Ok(Some(Release {
        version: format!("v{major}.{minor}.{patch}"),
        checksums,
    }))
}

fn download_release(
    release: Release,
    fetch: impl FnOnce(&str, usize) -> Result<Option<Vec<u8>>, String>,
) -> Result<Update, String> {
    let Release { version, checksums } = release;
    if version.strip_prefix('v').and_then(version_tuple).is_none() {
        return Err("invalid selected release version".into());
    }
    let url = format!("{RELEASES}/download/{version}/{ASSET}");
    let setup = fetch(&url, ASSET_LIMIT)?.ok_or("release asset missing")?;
    verify_executable(&setup, &checksums.setup)?;
    rcremote::info!("[update] ready version={version}");
    Ok(Update {
        version,
        setup,
        checksums,
    })
}

/// Read the desktop's package and proxy settings in the enrolled user's security context.
pub(crate) fn machine_update_source(profile: Option<&Path>, token: &str) -> MachineUpdateSource {
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let setup = profile.and_then(|profile| {
        let path = profile
            .join("updates")
            .join(format!(".rcr-update-{token}"))
            .join(ASSET);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
            .ok()?;
        let info = file.metadata().ok()?;
        if !info.is_file()
            || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            || info.len() > ASSET_LIMIT as u64
        {
            return None;
        }
        let mut bytes = Vec::with_capacity(info.len() as usize);
        file.take(ASSET_LIMIT as u64 + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() <= ASSET_LIMIT).then_some(bytes)
    });
    MachineUpdateSource {
        setup,
        proxy: windows_proxy::account_curl_config(),
    }
}

pub(crate) fn download_for_machine_service(
    version: &str,
    path: &Path,
    source: MachineUpdateSource,
) -> Result<(), String> {
    let latest_release = |proxy: Option<&str>| {
        discover_release_for(rcremote::VERSION_STR, false, |url, limit| {
            github_release::fetch_asset(url, None, MANIFEST, limit, |url, max_bytes, accept| {
                download_request_with_proxy(url, max_bytes, accept, proxy)
            })
        })
    };
    let system_proxy = windows_proxy::curl_config();
    let preferred_proxy = source.proxy.as_deref().or(system_proxy.as_deref());
    let (release, proxy) = match latest_release(preferred_proxy) {
        Err(user_error) if preferred_proxy != system_proxy.as_deref() => (
            latest_release(system_proxy.as_deref())
                .map_err(|system_error| format!("{user_error}. SYSTEM connection: {system_error}")),
            system_proxy.as_deref(),
        ),
        result => (result, preferred_proxy),
    };
    let release = release
        .map_err(|error| format!("Could not verify the official update manifest: {error}"))?
        .filter(|release| release.version == version)
        .ok_or("Requested update is not the latest release")?;
    let setup = machine_setup(release, source.setup, |url, limit| {
        github_release::fetch_asset(url, Some(version), ASSET, limit, |url, max_bytes, accept| {
            download_request_with_proxy(url, max_bytes, accept, proxy)
        })
    })?;
    use std::fs::OpenOptions;
    OpenOptions::new().write(true).create_new(true).open(path)
        .and_then(|mut target| target.write_all(&setup).and_then(|_| target.sync_all()))
        .map_err(|error| error.to_string())
}

fn machine_setup(
    release: Release,
    staged: Option<Vec<u8>>,
    fetch: impl FnOnce(&str, usize) -> Result<Option<Vec<u8>>, String>,
) -> Result<Vec<u8>, String> {
    if let Some(bytes) =
        staged.filter(|bytes| verify_executable(bytes, &release.checksums.setup).is_ok())
    {
        return Ok(bytes);
    }
    download_release(release, fetch)
        .map(|update| update.setup)
        .map_err(|error| format!("Could not download or verify the official Setup: {error}"))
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

fn parse_manifest(manifest: &[u8]) -> Result<([u32; 3], Checksums), String> {
    let mut lines = std::str::from_utf8(manifest)
        .map_err(|error| error.to_string())?
        .lines();
    let version = lines
        .next()
        .and_then(version_tuple)
        .ok_or("invalid release version")?;
    let mut next_checksum = || {
        lines
            .next()
            .filter(|value| value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_ascii_lowercase)
    };
    let setup = next_checksum().ok_or("invalid Setup checksum")?;
    let installed = next_checksum().ok_or("invalid installed executable checksum")?;
    if lines.next().is_some() {
        return Err("invalid release manifest".into());
    }
    Ok((version, Checksums { setup, installed }))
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

fn download_request(
    url: &str,
    max_bytes: usize,
    accept: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let config = windows_proxy::curl_config();
    download_request_with_proxy(url, max_bytes, accept, config.as_deref())
}

fn download_request_with_proxy(
    url: &str,
    max_bytes: usize,
    accept: Option<&str>,
    config: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let mut output = run_curl(url, max_bytes, accept, config, false)?;
    if let Some(code @ (28 | 35 | 55 | 56 | 92)) = output.status.code() {
        rcremote::info!("[update] curl_http1_retry code={code}");
        drop(output);
        output = run_curl(url, max_bytes, accept, config, true)?;
    }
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

fn run_curl(
    url: &str,
    max_bytes: usize,
    accept: Option<&str>,
    config: Option<&str>,
    http1: bool,
) -> Result<Output, String> {
    let (connect_timeout, max_time) = if max_bytes >= ASSET_LIMIT {
        ("10", "90")
    } else {
        ("6", "18")
    };
    let mut command = system_tool("curl.exe")?;
    command
        .args([
            "--disable",
            "--fail",
            "--silent",
            "--location",
            "--max-redirs",
            "5",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            connect_timeout,
            "--max-time",
            max_time,
            "--max-filesize",
            &max_bytes.to_string(),
            "--write-out",
            "%{http_code}",
        ])
        .stderr(Stdio::null());
    if let Some(accept) = accept {
        command.arg("--header").arg(format!("Accept: {accept}"));
    }
    if http1 {
        command.arg("--http1.1");
    }
    command.arg(url);

    let Some(config) = config else {
        return command
            .output()
            .map_err(|error| format!("curl process failed ({:?})", error.kind()));
    };
    let mut child = command
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("curl start failed ({:?})", error.kind()))?;
    let written = child
        .stdin
        .take()
        .expect("curl stdin is piped")
        .write_all(config.as_bytes());
    let output = child
        .wait_with_output()
        .map_err(|error| format!("curl wait failed ({:?})", error.kind()))?;
    written.map_err(|error| format!("curl config write failed ({:?})", error.kind()))?;
    Ok(output)
}

fn installation_target(
    running: &Path,
    recovery_target: Option<PathBuf>,
) -> Result<PathBuf, String> {
    let is_backup = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".rcr-update-") && name.ends_with(".exe"))
    };
    let current = if is_backup(running) {
        recovery_target
            .filter(|path| path.is_absolute() && path.parent() == running.parent())
            .ok_or("无法定位正式安装文件，请从原安装位置重新打开后再更新。")?
    } else {
        running.to_owned()
    };
    if !current
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("rcr.exe"))
    {
        return Err("请从安装目录打开 rcr.exe 后再更新。".into());
    }
    Ok(current)
}

impl Update {
    pub(crate) fn install_for_request(self, id: &str) -> Result<InstallHandoff, String> {
        let version = self.version.clone();
        remote_attempt::install_once(
            &remote_attempt::directory(),
            id,
            &version,
            rcremote::VERSION_STR,
            || self.install_with_request(Some(id), false),
        )
    }

    pub(crate) fn install(self) -> Result<InstallHandoff, String> {
        self.install_with_request(None, false)
    }

    pub(crate) fn install_unattended(self) -> Result<InstallHandoff, String> {
        self.install_with_request(None, true)
    }

    fn install_with_request(self, request: Option<&str>, require_broker: bool) -> Result<InstallHandoff, String> {
        let running = std::env::current_exe().map_err(|error| error.to_string())?;
        let current = installation_target(
            &running,
            std::env::var_os("RCR_RECOVERY_INSTALL_PATH").map(PathBuf::from),
        )?;
        let migration = crate::paths::legacy_migration_pending();
        if !crate::paths::is_machine_install() && !migration {
            return Err(
                "请先运行 RCRemote 计算机级安装程序 / Run RCRemote machine Setup first.".into(),
            );
        }
        native_handoff::install(
            self,
            &running,
            &current,
            request,
            &native_handoff::machine_staging_root(),
            migration,
            require_broker,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SETUP: &str = "MZ Setup double";

    fn checksum(bytes: &str) -> String {
        format!("{:x}", Sha256::digest(bytes.as_bytes()))
    }

    #[test]
    fn recovery_update_targets_only_the_installed_sibling() {
        let backup = Path::new(r"C:\RCRemote\.rcr-update-ABCD-EFGH-JKLM.exe");
        let installed = PathBuf::from(r"C:\RCRemote\rcr.exe");
        assert_eq!(
            installation_target(backup, Some(installed.clone())).unwrap(),
            installed
        );
        assert!(installation_target(backup, None).is_err());
        assert!(installation_target(backup, Some(PathBuf::from(r"C:\Other\rcr.exe"))).is_err());
    }

    #[test]
    fn checking_only_fetches_metadata_and_download_uses_the_selected_release() {
        let setup = TEST_SETUP.as_bytes();
        let setup_hash = checksum(TEST_SETUP);
        let app_hash = checksum("MZ installed executable");
        let manifest = format!("1.10.0\n{setup_hash}\n{app_hash}\n");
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
            Ok(Some(setup.to_vec()))
        })
        .unwrap();
        assert_eq!(update.version, "v1.10.0");
        assert_eq!(update.setup, setup);
        assert_eq!(update.checksums.setup, setup_hash);
        assert_eq!(update.checksums.installed, app_hash);

        let selected = discover_release("1.9.12", metadata).unwrap().unwrap();
        assert!(
            download_release(selected, |_, _| Ok(Some(b"MZ different file".to_vec()))).is_err()
        );
    }

    #[test]
    fn machine_setup_reuses_only_the_package_verified_by_the_official_manifest() {
        let setup = TEST_SETUP.as_bytes();
        let release = || Release {
            version: "v1.10.0".into(),
            checksums: Checksums {
                setup: checksum(TEST_SETUP),
                installed: checksum("MZ installed executable"),
            },
        };
        assert_eq!(
            machine_setup(release(), Some(setup.to_vec()), |_, _| {
                panic!("an already verified package must not be downloaded again")
            })
            .unwrap(),
            setup,
        );
        for staged in [None, Some(b"MZ wrong Setup".to_vec())] {
            assert_eq!(
                machine_setup(release(), staged, |url, limit| {
                    assert_eq!(url, format!("{RELEASES}/download/v1.10.0/{ASSET}"));
                    assert_eq!(limit, ASSET_LIMIT);
                    Ok(Some(setup.to_vec()))
                })
                .unwrap(),
                setup,
            );
        }
        assert!(machine_setup(release(), Some(b"MZ wrong Setup".to_vec()), |_, _| {
            Ok(Some(b"MZ wrong fallback".to_vec()))
        })
        .is_err());
    }

    #[test]
    fn release_manifest_and_integrity() {
        let setup = TEST_SETUP.as_bytes();
        let setup_hash = checksum(TEST_SETUP).to_ascii_uppercase();
        let app_hash = checksum("MZ installed executable").to_ascii_uppercase();
        let manifest = format!("1.10.0\r\n{setup_hash}\r\n{app_hash}\r\n");
        let (version, checksums) = parse_manifest(manifest.as_bytes()).unwrap();
        assert!(version > version_tuple("1.9.12").unwrap());
        assert_eq!(checksums.installed, app_hash.to_ascii_lowercase());
        assert!(verify_executable(setup, &checksums.setup).is_ok());
        assert!(verify_executable(b"MZ different file", &checksums.setup).is_err());
        for malformed in [
            format!("../1.10.0\n{setup_hash}\n{app_hash}"),
            format!("1.10.0\n{setup_hash}"),
            format!("1.10.0\n{setup_hash}\n{app_hash}\nextra"),
            format!("1.10.0\nmissing\n{app_hash}"),
            format!("1.10.0\n{setup_hash}\n缺少"),
        ] {
            assert!(parse_manifest(malformed.as_bytes()).is_err());
        }
    }
}
