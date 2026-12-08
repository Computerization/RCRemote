//! Portable Windows x64 updates from the project's GitHub Releases.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

mod github_release;
mod windows_proxy;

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
    expected_sha256: String,
}

pub use crate::gui::state::UpdateStatus;

pub enum UpdateEvent {
    Status(UpdateStatus),
    Available(Release),
    Ready(Update),
}

/// Checks the manifest on the caller's scheduler thread.
pub(crate) fn check_release() -> UpdateEvent {
    match discover_release(rcremote::VERSION_STR, |url, limit| {
        github_release::fetch_asset(url, None, MANIFEST, limit, download_request)
    }) {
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
        let tag = release.version.clone();
        let event = match download_release(release, |url, limit| {
            github_release::fetch_asset(url, Some(&tag), ASSET, limit, download_request)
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
        expected_sha256,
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

fn download_request(
    url: &str,
    max_bytes: usize,
    accept: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let config = windows_proxy::curl_config();
    let mut output = run_curl(url, max_bytes, accept, config.as_deref(), false)?;
    if let Some(code @ (28 | 35 | 55 | 56 | 92)) = output.status.code() {
        rcremote::info!("[update] curl_http1_retry code={code}");
        drop(output);
        output = run_curl(url, max_bytes, accept, config.as_deref(), true)?;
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
    if !is_backup(running) {
        return Ok(running.to_owned());
    }
    recovery_target
        .filter(|path| path.is_absolute() && path.parent() == running.parent() && !is_backup(path))
        .ok_or_else(|| "无法定位正式安装文件，请从原安装位置重新打开后再更新。".into())
}

impl Update {
    pub fn install_after_exit(self) -> Result<(), String> {
        let running = std::env::current_exe().map_err(|error| error.to_string())?;
        let current = installation_target(
            &running,
            std::env::var_os("RCR_RECOVERY_INSTALL_PATH").map(PathBuf::from),
        )?;
        let dir = current
            .parent()
            .ok_or("missing app directory")?
            .join(format!(".rcr-update-{}", rcremote::crypto::gen_token()));
        fs::create_dir(&dir).map_err(|error| error.to_string())?;
        let staged = dir.join("rcr.new");
        let armed = dir.join("armed");
        // An emergency launch from this sibling still uses the installation's portable data.
        let backup = dir.with_extension("exe");
        let mut created_backup = false;
        let result = (|| -> Result<(), String> {
            fs::write(&staged, self.executable).map_err(|error| error.to_string())?;
            // Handoff checks this known-running version against the install target.
            // A second update cannot arm while the first rollback is still repairing it.
            let mut old = fs::File::open(&running).map_err(|error| error.to_string())?;
            let mut copy = fs::File::create_new(&backup).map_err(|error| error.to_string())?;
            created_backup = true;
            std::io::copy(&mut old, &mut copy).map_err(|error| error.to_string())?;
            copy.sync_all().map_err(|error| error.to_string())?;
            drop(copy);
            let mut helper = helper_command("Invoke-Handoff")?
                .env("RCR_UPDATE_PID", std::process::id().to_string())
                .env("RCR_UPDATE_CURRENT", current)
                .env("RCR_UPDATE_DIR", &dir)
                .env("RCR_UPDATE_BACKUP", &backup)
                .env("RCR_UPDATE_SHA256", self.expected_sha256)
                .env("RCR_UPDATE_LOG", crate::paths::logs_dir().join("rcr.log"))
                .spawn()
                .map_err(|error| error.to_string())?;
            wait_for_helper(&mut helper, &armed)
        })();
        if result.is_err() {
            if created_backup {
                let _ = fs::remove_file(backup);
            }
            let _ = fs::remove_file(armed);
            let _ = fs::remove_file(staged);
            let _ = fs::remove_dir(dir);
        }
        result
    }
}

fn helper_command(entry: &str) -> Result<Command, String> {
    let mut command = system_tool(r"WindowsPowerShell\v1.0\powershell.exe")?;
    // PowerShell 7 may pass a module path incompatible with Windows PowerShell 5.1.
    command
        .env_remove("PSModulePath")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("{INSTALL_SCRIPT}\n{entry}"));
    Ok(command)
}

// The caller only quits on Ok. A blocked PowerShell or failed preflight must
// report failure while the original GUI and listener are still running.
fn wait_for_helper(helper: &mut Child, armed: &std::path::Path) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let error = loop {
        match helper.try_wait() {
            Ok(Some(status)) => {
                return Err(format!("update helper exited before handoff ({status})"))
            }
            Err(error) => break error.to_string(),
            Ok(None) if armed.is_file() => return Ok(()),
            Ok(None) if Instant::now() >= deadline => {
                break "update helper did not become ready".into()
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
        }
    };
    let _ = helper.kill();
    let _ = helper.wait();
    Err(error)
}

// The functions below are also run by the Windows tests against disposable
// files. Only the launch / health probes need doubles to avoid starting a host.
const INSTALL_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$dir = $env:RCR_UPDATE_DIR
$current = $env:RCR_UPDATE_CURRENT
$appDir = [IO.Path]::GetDirectoryName($current)
$staged = [IO.Path]::Combine($dir, 'rcr.new')
$backup = $env:RCR_UPDATE_BACKUP
$restore = [IO.Path]::Combine($dir, 'rcr.restore')

function Write-UpdateLog($message) {
    try { Add-Content -LiteralPath $env:RCR_UPDATE_LOG -Value ('[update] ' + $message) -Encoding UTF8 } catch {}
}
function Test-HostListener($child) {
    # Same IPv4 wildcard ports as hostsvc::start. Match the owner, not another RCRemote instance.
    $rows = & "$env:SystemRoot\System32\netstat.exe" -ano -p UDP
    if ($LASTEXITCODE -ne 0) { throw 'Could not inspect UDP listeners' }
    return [bool]($rows -match ("^\s*UDP\s+0\.0\.0\.0:90(?:0[0-9]|10)\s+\*:\*\s+" + $child.Id + "\s*$"))
}
function Start-Rcr($path) {
    Start-Process -FilePath $path -WorkingDirectory $appDir -WindowStyle Normal -PassThru
}
function Test-StartupState($child) {
    $child.Refresh()
    if (!$child.Responding) { return $false }
    # A user can minimize to the tray during the grace period.
    if ($child.MainWindowHandle -eq 0 -and (!$expectListener -or !$child.WaitForInputIdle(0))) { return $false }
    return (!$expectListener -or (Test-HostListener $child))
}
function Wait-RcrStartup($child) {
    $startup = [Diagnostics.Stopwatch]::StartNew()
    while ($startup.Elapsed.TotalSeconds -lt 60 -and !$child.WaitForExit(250)) {
        if (!(Test-StartupState $child)) { continue }
        if ($child.WaitForExit(3000)) { break }
        if ((Test-StartupState $child) -and !$child.HasExited) { return $true }
    }
    return $false
}
function Replace-Current($source) {
    # PowerShell 5.1 coerces an ordinary $null to an empty string for this overload.
    [IO.File]::Replace($source, $current, [System.Management.Automation.Language.NullString]::Value)
}
function Restore-Current {
    if ([IO.File]::Exists($current) -and (Get-FileHash -LiteralPath $current).Hash -eq $oldHash) { return }
    # Never consume the only known good copy, even if ReplaceFile partially fails.
    [IO.File]::Copy($backup, $restore, $true)
    if ([IO.File]::Exists($current)) { Replace-Current $restore }
    else { [IO.File]::Move($restore, $current) }
}
function Repair-WhileServing($child) {
    do {
        try {
            if ([IO.File]::Exists($current)) {
                $hash = (Get-FileHash -LiteralPath $current).Hash
                if ($hash -ne $oldHash -and $hash -ne $env:RCR_UPDATE_SHA256) {
                    Write-UpdateLog 'repair_skipped installation changed externally'
                    return
                }
            }
            Restore-Current
            return
        } catch { if ($child.HasExited) { break } }
        # The fallback is online. Give a temporary scanner / file lock time to release.
        $null = $child.WaitForExit(5000)
    } while ($true)
    Write-UpdateLog "repair_deferred file=$backup"
}
function Clear-UpdateFiles([bool]$keepBackup) {
    try {
        if (!$keepBackup) { [IO.File]::Delete($backup) }
        [IO.File]::Delete($staged)
        [IO.File]::Delete($restore)
        [IO.File]::Delete([IO.Path]::Combine($dir, 'armed'))
        [IO.Directory]::Delete($dir)
    } catch { Write-UpdateLog "cleanup_deferred error=$_" }
}
function Resume-Original {
    while ($true) {
        $emergency = $false
        try {
            Restore-Current
            $child = Start-Rcr $current
        } catch {
            Write-UpdateLog "restore_retry error=$_"
            try {
                $env:RCR_RECOVERY_INSTALL_PATH = $current
                try { $child = Start-Rcr $backup }
                finally { Remove-Item Env:RCR_RECOVERY_INSTALL_PATH -ErrorAction SilentlyContinue }
                $emergency = $true
            } catch {
                Write-UpdateLog "reopen_failed retrying error=$_"
                Start-Sleep -Seconds 5
                continue
            }
        }
        # A slow but live original must not acquire a second GUI / listener.
        while (!$child.HasExited) {
            try {
                if (Wait-RcrStartup $child) {
                    Write-UpdateLog "original_restarted pid=$($child.Id) emergency=$emergency"
                    if ($emergency) { Repair-WhileServing $child }
                    Clear-UpdateFiles $emergency
                    return
                }
            } catch { Write-UpdateLog "original_probe_failed error=$_" }
            if (!$child.HasExited) { Start-Sleep -Seconds 1 }
        }
        Write-UpdateLog 'original_exited retrying'
        Start-Sleep -Seconds 2
    }
}
function Install-AfterExit {
    $candidate = $null
    try {
        if ((Get-FileHash -LiteralPath $staged).Hash -ne $env:RCR_UPDATE_SHA256) { throw 'Staged update checksum mismatch' }
        Replace-Current $staged
        $candidate = Start-Rcr $current
        if (!(Wait-RcrStartup $candidate)) { throw 'Replacement did not finish startup' }
    } catch {
        Write-UpdateLog "install_failed error=$_"
        while ($candidate -and !$candidate.HasExited) {
            try { $candidate.Kill(); $null = $candidate.WaitForExit(1000) }
            catch { if (!$candidate.HasExited) { Start-Sleep -Seconds 1 } }
        }
        Resume-Original
        return
    }
    Write-UpdateLog "restarted pid=$($candidate.Id)"
    Clear-UpdateFiles $false
}
function Invoke-Handoff {
    $original = Get-Process -Id ([int]$env:RCR_UPDATE_PID)
    $null = $original.Handle
    $oldHash = (Get-FileHash -LiteralPath $backup).Hash
    if (!$oldHash -or $oldHash -ne (Get-FileHash -LiteralPath $current).Hash) { throw 'Rollback copy does not match installed file' }
    $expectListener = Test-HostListener $original
    [IO.File]::WriteAllText([IO.Path]::Combine($dir, 'armed'), '')
    # The captured handle identifies this instance even if its PID is later reused.
    $original.WaitForExit()
    Install-AfterExit
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    // Use the installed PowerShell 5.1 and real Windows file operations (including
    // sharing violations). Test doubles stand in for the interactive GUI processes.
    fn run_helper_case(
        setup: &str,
        expected_current: &str,
        expected_events: &str,
        keep_backup: bool,
    ) {
        let root = std::env::temp_dir().join(format!(
            "RCRemote updater test {}",
            rcremote::crypto::gen_token()
        ));
        fs::create_dir(&root).unwrap();
        let dir = root.join("transaction");
        let current = root.join("app.exe");
        let backup = root.join(".rcr-update-test.exe");
        let log = root.join("update.log");
        fs::create_dir(&dir).unwrap();
        fs::write(&current, "old").unwrap();
        fs::write(&backup, "old").unwrap();
        fs::write(dir.join("rcr.new"), "new").unwrap();
        let doubles = r#"
$startupProbe = ${function:Wait-RcrStartup}
$env:RCR_UPDATE_SHA256 = (Get-FileHash -LiteralPath $staged).Hash
$events = [Collections.Generic.List[string]]::new()
function Start-Rcr($path) {
    $kind = if ($path -eq $backup) { 'backup' } else { [IO.File]::ReadAllText($path) }
    if ($kind -eq 'backup' -and $env:RCR_RECOVERY_INSTALL_PATH -ne $current) { exit 73 }
    $events.Add("start-$kind")
    if ($kind -eq 'new' -and $launchError) { throw 'injected loader failure' }
    if ($denyFirstRecovery -and $events.Count -le 3) { throw 'transient launch refusal' }
    if ($kind -eq 'backup') {
        [IO.File]::WriteAllText([IO.Path]::Combine($appDir,'recovery-target'), $env:RCR_RECOVERY_INSTALL_PATH)
    }
    $child = [pscustomobject]@{ Id = 17; Kind = $kind; HasExited = $false }
    $child | Add-Member ScriptMethod Kill { $events.Add("stop-$($this.Kind)"); $this.HasExited = $true }
    $child | Add-Member ScriptMethod WaitForExit {
        if ($this.Kind -eq 'backup' -and $lockAfterCrash) { $script:lock.Dispose() }
        $this.HasExited
    }
    return $child
}
function Wait-RcrStartup($child) {
    # If cleanup ran too early, fail the test immediately, including during recovery.
    if (![IO.File]::Exists($backup) -or [IO.File]::ReadAllText($backup) -ne 'old') { exit 71 }
    $events.Add("probe-$($child.Kind)")
    if ($child.Kind -eq 'new' -and $badStartup) {
        if ($badStartup -eq 'crash') {
            $dying = Start-Process -FilePath "$env:SystemRoot\System32\cmd.exe" -ArgumentList '/d /c exit 17' -WindowStyle Hidden -PassThru
            if (& $startupProbe $dying) { exit 72 }
            $child.HasExited = $dying.HasExited
        }
        if ($lockAfterCrash) {
            $script:lock = [IO.File]::Open($current, 'Open', 'Read', 'Read')
        }
        return $false
    }
    return $true
}
"#;
        // Closing stdin lets the harmless stand-in exit only after the actual
        // handoff has armed. Neither process opens a remote-control listener.
        let mut original = system_tool("cmd.exe")
            .unwrap()
            .args(["/d", "/q", "/c", "set /p answer="])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let entry = format!("{doubles}\n{setup}\ntry {{ Invoke-Handoff }} finally {{ if ($lock) {{ $lock.Dispose() }} }}\n$events -join ','");
        let mut helper = helper_command(&entry)
            .unwrap()
            .env("RCR_UPDATE_PID", original.id().to_string())
            .env("RCR_UPDATE_CURRENT", &current)
            .env("RCR_UPDATE_DIR", &dir)
            .env("RCR_UPDATE_BACKUP", &backup)
            .env("RCR_UPDATE_LOG", &log)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let handoff = wait_for_helper(&mut helper, &dir.join("armed"));
        let before_exit = fs::read_to_string(&current).unwrap();
        drop(original.stdin.take());
        original.wait().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while helper.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                helper.kill().unwrap();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let output = helper.wait_with_output().unwrap();
        let installed = fs::read_to_string(&current);
        let retained = backup.exists();
        let diagnostics = fs::read_to_string(&log).unwrap_or_default();
        let inherited = root.join("recovery-target");
        if expected_events.ends_with("probe-backup") {
            // Complete another real ReplaceFile transaction using the exact target
            // inherited by the fallback. The sibling represents the running EXE.
            let target = installation_target(
                &backup,
                Some(PathBuf::from(fs::read_to_string(&inherited).unwrap())),
            )
            .unwrap();
            let second = root.join("second-update");
            fs::create_dir(&second).unwrap();
            fs::write(second.join("rcr.new"), "next version").unwrap();
            let second_backup = root.join("second-rollback.exe");
            fs::copy(&backup, &second_backup).unwrap();
            let result = helper_command(&format!("{doubles}\nInstall-AfterExit"))
                .unwrap()
                .env("RCR_UPDATE_CURRENT", target)
                .env("RCR_UPDATE_BACKUP", second_backup)
                .env("RCR_UPDATE_DIR", second)
                .env("RCR_UPDATE_LOG", &log)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(fs::read_to_string(&current).unwrap(), "next version");
            assert_eq!(fs::read_to_string(&backup).unwrap(), "old");
        }
        for file in [
            current,
            backup,
            log,
            inherited,
            dir.join("rcr.new"),
            dir.join("rcr.restore"),
            dir.join("armed"),
        ] {
            let _ = fs::remove_file(file);
        }
        let _ = fs::remove_dir(dir);
        fs::remove_dir(root).unwrap();
        assert!(
            output.status.success(),
            "{diagnostics}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(handoff.is_ok(), "{handoff:?}");
        assert_eq!(before_exit, "old");
        assert_eq!(installed.unwrap(), expected_current);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            expected_events
        );
        assert_eq!(retained, keep_backup);
    }

    #[test]
    fn confirmed_replacement_is_the_only_process_started() {
        run_helper_case("", "new", "start-new,probe-new", false);
    }

    #[test]
    fn failed_preflight_does_not_authorize_the_original_to_exit() {
        let root = std::env::temp_dir().join(rcremote::crypto::gen_token());
        fs::create_dir(&root).unwrap();
        let current = root.join("installed.exe");
        let backup = root.join("rollback.exe");
        let armed = root.join("armed");
        fs::write(&current, "original").unwrap();
        fs::write(&backup, "incomplete").unwrap();
        let mut helper = helper_command("Invoke-Handoff")
            .unwrap()
            .env("RCR_UPDATE_PID", std::process::id().to_string())
            .env("RCR_UPDATE_CURRENT", &current)
            .env("RCR_UPDATE_BACKUP", &backup)
            .env("RCR_UPDATE_DIR", &root)
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let handoff = wait_for_helper(&mut helper, &armed);
        let _ = helper.kill();
        helper.wait().unwrap();
        assert!(handoff.is_err());
        assert!(!armed.exists());
        assert_eq!(fs::read_to_string(&current).unwrap(), "original");
        fs::remove_file(current).unwrap();
        fs::remove_file(backup).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn locked_installed_executable_reopens_at_its_original_path() {
        run_helper_case(
            "$lock = [IO.File]::Open($current, 'Open', 'Read', 'Read')",
            "old",
            "start-old,probe-old",
            false,
        );
    }

    #[test]
    fn damaged_staged_file_is_not_launched() {
        run_helper_case(
            "[IO.File]::WriteAllText($staged, 'damaged')",
            "old",
            "start-old,probe-old",
            false,
        );
    }

    #[test]
    fn failed_launch_and_early_exit_restore_the_old_executable() {
        run_helper_case(
            "$launchError = $true",
            "old",
            "start-new,start-old,probe-old",
            false,
        );
        run_helper_case(
            "$badStartup = 'crash'",
            "old",
            "start-new,probe-new,start-old,probe-old",
            false,
        );
    }

    #[test]
    fn unresponsive_candidate_is_stopped_before_rollback() {
        run_helper_case(
            "$badStartup = 'timeout'",
            "old",
            "start-new,probe-new,stop-new,start-old,probe-old",
            false,
        );
    }

    #[test]
    fn recovery_retries_if_both_launch_paths_are_temporarily_blocked() {
        run_helper_case(
            "$launchError = $true; $denyFirstRecovery = $true; function Start-Sleep {}",
            "old",
            "start-new,start-old,start-backup,start-old,probe-old",
            false,
        );
    }

    #[test]
    fn partial_replace_can_restore_a_missing_destination() {
        run_helper_case("function Replace-Current($source) { [IO.File]::Delete($current); throw 'rename failed' }",
            "old", "start-old,probe-old", false);
    }

    #[test]
    fn second_update_from_emergency_process_targets_the_installed_sibling() {
        let dir = std::env::temp_dir().join("installation with spaces");
        let installed = dir.join("portable name.exe");
        let backup = dir.join(".rcr-update-12345.exe");
        assert_eq!(
            installation_target(&backup, Some(installed.clone())).unwrap(),
            installed
        );
        assert!(installation_target(&backup, None).is_err());
        assert!(installation_target(&backup, Some(dir.join(".rcr-update-other.exe"))).is_err());
        assert!(installation_target(&backup, Some(dir.join("other").join("rcr.exe"))).is_err());
        assert_eq!(
            installation_target(&installed, Some(backup)).unwrap(),
            installed
        );
    }

    #[test]
    fn blocked_rollback_launches_and_keeps_the_sibling_backup() {
        run_helper_case(
            "$badStartup = 'crash'; $lockAfterCrash = $true",
            "old",
            "start-new,probe-new,start-backup,probe-backup",
            true,
        );
    }

    #[test]
    fn cleanup_failure_does_not_roll_back_a_healthy_replacement() {
        run_helper_case(
            "$lock = [IO.File]::Open($backup, 'Open', 'Read', 'Read')",
            "new",
            "start-new,probe-new",
            true,
        );
    }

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
