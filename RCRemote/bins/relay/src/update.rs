use crate::decommission::{Decommission, HookError, Poll};
use rcremote::hub::API;
use rcremote::relay::{random_secret, valid_secret};
use rcremote::relay_update::{
    release_redirect, stable_version, valid_sha256, RelayPlatform, RelayUpdateCommand,
    RelayUpdateReply, RelayUpdateReport, RelayUpdateRequest, RelayUpdateState, DOWNLOADING_DETAIL,
    MAX_ASSET_BYTES, RELEASES, WAITING_FOR_IDLE_DETAIL,
};
use rcremote::udp_relay::{Service, UpdatePause};
use rcremote::VERSION_STR;
use reqwest::blocking::{Client, Response};
use reqwest::{redirect, Url};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
#[cfg(windows)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_secs(5);
#[cfg(windows)]
const RESTART_LOCK: &str = "RCR_RELAY_RESTART_LOCK";

pub struct Updater {
    control: Client,
    downloads: Client,
    endpoint: Url,
    platform: RelayPlatform,
    executable: PathBuf,
    decommission: Option<Decommission>,
}

impl Updater {
    pub fn new(hub: &str, id: &str, decommission_hook: Option<PathBuf>) -> Result<Self, String> {
        let endpoint = endpoint(hub, id)?;
        let decommission = decommission_hook
            .map(|hook| Decommission::new(&endpoint, id, hook))
            .transpose()?;
        let platform = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => RelayPlatform::LinuxX64,
            ("linux", "aarch64") => RelayPlatform::LinuxArm64,
            ("linux", "arm") => RelayPlatform::LinuxArmv7,
            ("windows", "x86_64") => RelayPlatform::WindowsX64,
            _ => return Err("当前平台没有托管中继更新包".into()),
        };
        let control = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|e| e.to_string())?;
        let downloads = Client::builder()
            .https_only(true)
            .redirect(redirect::Policy::custom(|attempt| {
                if attempt.previous().len() < 4 && release_redirect(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("invalid GitHub release redirect")
                }
            }))
            .timeout(Duration::from_secs(90))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            control,
            downloads,
            endpoint,
            platform,
            executable: std::env::current_exe().map_err(|e| e.to_string())?,
            decommission,
        })
    }

    pub fn run(
        &mut self,
        node: &Service,
        personal: Option<&Service>,
        key: &str,
    ) -> Option<Restart> {
        let mut report = None;
        let mut reported_command = None;
        let mut prepared: Option<Prepared> = None;
        let mut draining = None;
        let mut poll_error = None;
        while !node.is_finished() {
            if let Some(removal) = &mut self.decommission {
                match removal.check(&self.control, key) {
                    Poll::Clear => draining = None,
                    Poll::Wait => {
                        thread::sleep(POLL_INTERVAL);
                        continue;
                    }
                    Poll::Job(job) => {
                        // Remove staged binaries before the host-local service takes over.
                        prepared = None;
                        if draining.is_none() {
                            draining = pause(node, personal, Service::try_pause_for_removal);
                        }
                        if draining.as_ref().is_some_and(|(managed, personal)| {
                            managed.is_idle() && personal.as_ref().is_none_or(UpdatePause::is_idle)
                        }) {
                            let uncertain = match removal.hand_off(&job) {
                                Ok(()) => None,
                                Err(HookError::Uncertain(detail)) => Some(detail),
                                Err(HookError::NotStarted(detail)) => {
                                    draining = None;
                                    removal.failed(&self.control, key, job, detail);
                                    thread::sleep(POLL_INTERVAL);
                                    continue;
                                }
                            };
                            removal.wait_for_stop_or_failure(
                                &self.control,
                                key,
                                job,
                                uncertain,
                                || node.is_finished(),
                            );
                            if node.is_finished() {
                                if let Some(service) = personal {
                                    service.request_stop();
                                }
                                return None;
                            }
                            draining = None;
                        }
                        thread::sleep(POLL_INTERVAL);
                        continue;
                    }
                }
            }
            let request = RelayUpdateRequest {
                version: VERSION_STR.into(),
                platform: self.platform,
                report: report.take(),
            };
            match self.poll(key, &request) {
                Ok(command) => {
                    poll_error = None;
                    if prepared
                        .as_ref()
                        .is_some_and(|entry| Some(&entry.command) != command.as_ref())
                    {
                        prepared = None;
                    }
                    if command.as_ref() != reported_command.as_ref() {
                        let first_report = request.report.is_none();
                        report = command.as_ref().map(|command| RelayUpdateReport {
                            id: command.id.clone(),
                            state: RelayUpdateState::WaitingForIdle,
                            detail: Some(WAITING_FOR_IDLE_DETAIL.into()),
                        });
                        reported_command = command;
                        // Acknowledge a newly received job immediately. Only proceed if
                        // Hub returns the same command after receiving the report.
                        if first_report && report.is_some() {
                            continue;
                        }
                    } else if let (Some(command), Some(mut previous_report)) =
                        (command, request.report)
                    {
                        if previous_report.state != RelayUpdateState::Failed {
                            let downloading = previous_report.is_downloading();
                            match self.advance(
                                command,
                                &mut prepared,
                                &mut previous_report,
                                node,
                                personal,
                            ) {
                                Ok(Some(restart)) => return Some(restart),
                                Ok(None) => {}
                                Err(error) => failed(&mut previous_report, error),
                            }
                            if downloading != previous_report.is_downloading()
                                || previous_report.state == RelayUpdateState::Failed
                            {
                                report = Some(previous_report);
                                continue;
                            }
                        }
                        report = Some(previous_report);
                    }
                }
                Err(error) => {
                    if poll_error.as_ref() != Some(&error) {
                        eprintln!("无法查询托管中继更新 / {error}");
                        poll_error = Some(error);
                    }
                    report = request.report;
                }
            }
            thread::sleep(POLL_INTERVAL);
        }
        None
    }

    fn advance(
        &self,
        command: RelayUpdateCommand,
        prepared: &mut Option<Prepared>,
        report: &mut RelayUpdateReport,
        node: &Service,
        personal: Option<&Service>,
    ) -> Result<Option<Restart>, String> {
        let Some(guards) = pause(node, personal, Service::try_pause_for_update) else {
            report.detail = Some(WAITING_FOR_IDLE_DETAIL.into());
            return Ok(None);
        };
        if let Some(entry) = prepared.take() {
            let restart = entry.activate(&self.executable)?;
            // The Windows successor waits for main to stop both listeners.
            node.request_stop();
            if let Some(service) = personal {
                service.request_stop();
            }
            return Ok(Some(restart));
        }
        // Download with admission open. Check the command and both listeners
        // again before attempting to replace the running binary.
        drop(guards);
        if !report.is_downloading() {
            // The next poll must report this phase and return the same job
            // before the download can begin.
            report.detail = Some(DOWNLOADING_DETAIL.into());
            return Ok(None);
        }
        *prepared = Some(self.prepare(command)?);
        report.detail = Some(WAITING_FOR_IDLE_DETAIL.into());
        Ok(None)
    }

    fn poll(
        &self,
        key: &str,
        request: &RelayUpdateRequest,
    ) -> Result<Option<RelayUpdateCommand>, String> {
        let response = checked(
            self.control
                .post(self.endpoint.clone())
                .bearer_auth(key)
                .json(request)
                .send(),
        )?;
        let mut body = Vec::new();
        response
            .take(4097)
            .read_to_end(&mut body)
            .map_err(|e| e.to_string())?;
        if body.len() > 4096 {
            return Err("组织服务更新响应过大".into());
        }
        let reply: RelayUpdateReply =
            serde_json::from_slice(&body).map_err(|_| "组织服务更新响应无效")?;
        if reply
            .command
            .as_ref()
            .is_some_and(|job| !valid_command(job))
        {
            return Err("组织服务下发的更新版本或校验值无效".into());
        }
        Ok(reply.command)
    }

    fn prepare(&self, command: RelayUpdateCommand) -> Result<Prepared, String> {
        let url = format!(
            "{RELEASES}/download/v{}/{}",
            command.version,
            self.platform.asset()
        );
        let mut response = checked(self.downloads.get(url).send())?;
        let candidate = self
            .executable
            .with_file_name(format!(".rcrrelay-{}.staged.exe", random_secret()));
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .map_err(|error| format!("无法在中继安装目录暂存更新 / {error}"))?;
        let entry = Prepared { command, candidate };
        let saved = copy_verified(&mut response, &mut output, &entry.command)
            .and_then(|()| set_executable(&self.executable, &output))
            .and_then(|()| output.sync_all().map_err(|e| e.to_string()));
        drop(output);
        saved?;
        check_candidate(&entry.candidate, &entry.command.version)?;
        Ok(entry)
    }
}

fn failed(report: &mut RelayUpdateReport, error: String) {
    eprintln!("托管中继更新失败 / {error}");
    report.state = RelayUpdateState::Failed;
    report.detail = Some(error.chars().take(160).collect());
}

fn endpoint(hub: &str, id: &str) -> Result<Url, String> {
    if id.is_empty() || id.len() > 32 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("--node-id 须与组织服务配置中的节点 ID 一致".into());
    }
    let mut url = Url::parse(hub).map_err(|_| "--update-hub 需要组织服务地址")?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || loopback && url.scheme() == "http")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("--update-hub 须为组织服务的 HTTPS 地址，或同机环回 HTTP 地址".into());
    }
    url.set_path(&format!("{API}/relay/update/{id}"));
    Ok(url)
}

fn checked(result: Result<Response, reqwest::Error>) -> Result<Response, String> {
    let response = result.map_err(|error| error.without_url().to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    Ok(response)
}

fn valid_command(command: &RelayUpdateCommand) -> bool {
    valid_secret(&command.id)
        && stable_version(&command.version) > stable_version(VERSION_STR)
        && valid_sha256(&command.sha256)
        && (1..=MAX_ASSET_BYTES).contains(&command.size)
}

fn pause<'a>(
    node: &'a Service,
    personal: Option<&'a Service>,
    acquire: fn(&'a Service) -> Option<UpdatePause<'a>>,
) -> Option<(UpdatePause<'a>, Option<UpdatePause<'a>>)> {
    let managed = acquire(node)?;
    let personal = match personal {
        Some(service) => Some(acquire(service)?),
        None => None,
    };
    Some((managed, personal))
}

fn copy_verified(
    input: &mut impl Read,
    output: &mut impl Write,
    command: &RelayUpdateCommand,
) -> Result<(), String> {
    let mut input = input.take(command.size + 1);
    let mut received = 0;
    let mut buffer = [0; 32 * 1024];
    let mut sha = Sha256::new();
    loop {
        let count = input.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        received += count as u64;
        sha.update(&buffer[..count]);
        output
            .write_all(&buffer[..count])
            .map_err(|e| e.to_string())?;
    }
    if received != command.size
        || !format!("{:x}", sha.finalize()).eq_ignore_ascii_case(&command.sha256)
    {
        return Err("中继更新包的大小或 SHA-256 校验失败".into());
    }
    Ok(())
}

fn set_executable(current: &Path, file: &fs::File) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(current)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode();
        file.set_permissions(fs::Permissions::from_mode(mode & 0o777))
            .map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    let _ = (current, file);
    Ok(())
}

fn check_candidate(path: &Path, version: &str) -> Result<(), String> {
    let mut process = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        process.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = process
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("中继更新包无法在本机启动 / {e}"))?;
    let result = check_child(&mut child, version);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn check_child(child: &mut Child, version: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            let mut output = String::new();
            child
                .stdout
                .take()
                .unwrap()
                .take(128)
                .read_to_string(&mut output)
                .map_err(|e| e.to_string())?;
            if status.success() && output.trim() == format!("rcrrelay {version}") {
                return Ok(());
            }
            return Err("中继更新包的版本不符或当前系统无法运行该包".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err("中继更新包的启动预检超时".into())
}

struct Prepared {
    command: RelayUpdateCommand,
    candidate: PathBuf,
}

impl Prepared {
    fn activate(&self, executable: &Path) -> Result<Restart, String> {
        let backup = backup_path(executable, &self.command.id);
        #[cfg(windows)]
        let restart_lock = RestartLock::new(&self.candidate.with_extension("lock"))?;
        #[cfg(unix)]
        fs::hard_link(executable, &backup).map_err(|e| format!("无法备份当前中继 / {e}"))?;
        #[cfg(windows)]
        fs::rename(executable, &backup).map_err(|e| format!("无法备份当前中继 / {e}"))?;
        if let Err(error) = fs::rename(&self.candidate, executable) {
            #[cfg(unix)]
            let rollback = fs::remove_file(&backup);
            #[cfg(windows)]
            let rollback = fs::rename(&backup, executable);
            return Err(rollback_error(error, rollback, &backup));
        }
        let mut process = Command::new(executable);
        process.args(std::env::args_os().skip(1));
        println!("正在重启中继并启用 v{}", self.command.version);
        #[cfg(windows)]
        let error = match process.env(RESTART_LOCK, &restart_lock.path).spawn() {
            Ok(_) => return Ok(Restart(restart_lock.file)),
            Err(error) => {
                drop(restart_lock.file);
                let _ = fs::remove_file(restart_lock.path);
                error
            }
        };
        #[cfg(unix)]
        let error = {
            use std::os::unix::process::CommandExt;
            process.exec()
        };
        // Renaming over the candidate is atomic on Unix. On Windows the failed
        // spawn left the candidate unlocked, so it can be replaced as well.
        Err(rollback_error(
            error,
            fs::rename(&backup, executable),
            &backup,
        ))
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.candidate);
    }
}

fn backup_path(executable: &Path, job: &str) -> PathBuf {
    let mut name = OsString::from(executable.file_name().unwrap_or_default());
    name.push(format!(".v{VERSION_STR}-{job}.backup"));
    executable.with_file_name(name)
}

fn rollback_error(error: io::Error, rollback: io::Result<()>, backup: &Path) -> String {
    match rollback {
        Ok(()) => format!("无法启用新版中继，已保留当前版本 / {error}"),
        Err(rollback) => format!(
            "无法启用新版中继 / {error}。恢复失败 / {rollback}，备份位于 {}",
            backup.display()
        ),
    }
}

#[cfg(windows)]
pub struct Restart(File);
#[cfg(unix)]
pub enum Restart {}

impl Restart {
    #[cfg(windows)]
    pub fn release(self) {
        drop(self.0);
    }
    #[cfg(unix)]
    pub fn release(self) {
        match self {}
    }
}

#[cfg(windows)]
struct RestartLock {
    file: File,
    path: PathBuf,
}

#[cfg(windows)]
impl RestartLock {
    fn new(path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        file.lock().map_err(|e| e.to_string())?;
        Ok(Self {
            file,
            path: path.into(),
        })
    }
}

#[cfg(windows)]
pub fn wait_for_parent() -> Result<(), String> {
    let Some(path) = std::env::var_os(RESTART_LOCK) else {
        return Ok(());
    };
    std::env::remove_var(RESTART_LOCK);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if file.try_lock().is_ok() {
            drop(file);
            let _ = fs::remove_file(path);
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err("新版中继等待旧进程释放端口超时".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_accepts_tls_and_local_control_plane_only() {
        assert_eq!(
            endpoint("https://remote.example", "relay-1")
                .unwrap()
                .path(),
            "/api/v1/relay/update/relay-1"
        );
        assert!(endpoint("http://127.0.0.1:9800", "relay-1").is_ok());
        assert!(endpoint("http://[::1]:9800", "relay-1").is_ok());
        for hub in [
            "http://remote.example",
            "https://admin@remote.example",
            "https://remote.example/api",
        ] {
            assert!(endpoint(hub, "relay-1").is_err());
        }
        assert!(endpoint("https://remote.example", "../relay").is_err());
    }

    #[test]
    fn removal_holds_both_guards_and_unwinds_a_partial_pause() {
        let managed = Service::start_with_options(0, Some(random_secret()), 64, true).unwrap();
        let personal = Service::start(0, random_secret()).unwrap();
        let already_paused = personal.try_pause_for_removal().unwrap();
        assert!(pause(&managed, Some(&personal), Service::try_pause_for_removal).is_none());
        assert!(managed.try_pause_for_update().is_some());
        drop(already_paused);

        let (managed_guard, personal_guard) =
            pause(&managed, Some(&personal), Service::try_pause_for_removal).unwrap();
        assert!(managed_guard.is_idle() && personal_guard.as_ref().unwrap().is_idle());
        assert!(personal.try_pause_for_update().is_none());
        assert!(managed.try_pause_for_update().is_none());
        drop((managed_guard, personal_guard));
        assert!(personal.try_pause_for_update().is_some());
        assert!(managed.try_pause_for_update().is_some());
    }

    #[test]
    fn enforce_version_digest_and_exact_asset_length() {
        let bytes = b"relay fixture";
        let mut command = RelayUpdateCommand {
            id: random_secret(),
            version: "99.1.0".into(),
            sha256: format!("{:x}", Sha256::digest(bytes)),
            size: bytes.len() as u64,
        };
        assert!(valid_command(&command));
        let mut output = Vec::new();
        copy_verified(&mut bytes.as_slice(), &mut output, &command).unwrap();
        assert_eq!(output, bytes);
        assert!(
            copy_verified(&mut b"longer fixture".as_slice(), &mut io::sink(), &command).is_err()
        );
        command.sha256 = "0".repeat(64);
        assert!(copy_verified(&mut bytes.as_slice(), &mut io::sink(), &command).is_err());
        for version in [VERSION_STR, "1.0.0", "../99.1.0", "99.1.0-rc1"] {
            command.version = version.into();
            assert!(!valid_command(&command));
        }
    }

    #[cfg(unix)]
    #[test]
    fn replacement_execs_from_the_installed_path_and_keeps_the_previous_file() {
        const CHILD_DIR: &str = "RCR_TEST_RELAY_UPDATE_DIR";
        let command = RelayUpdateCommand {
            id: "0123456789abcdef0123456789abcdef".into(),
            version: "99.1.0".into(),
            sha256: String::new(),
            size: 0,
        };
        if let Some(directory) = std::env::var_os(CHILD_DIR) {
            let directory = PathBuf::from(directory);
            let entry = Prepared {
                command,
                candidate: directory.join("staged"),
            };
            let error = entry.activate(&directory.join("rcrrelay")).err().unwrap();
            panic!("{error}");
        }
        let directory = std::env::temp_dir().join(format!("rcrrelay-update-{}", random_secret()));
        fs::create_dir(&directory).unwrap();
        let installed = directory.join("rcrrelay");
        let staged = directory.join("staged");
        let bytes = b"#!/bin/sh\nprintf '%s\\n' \"$0\"\n";
        fs::write(&installed, b"original").unwrap();
        fs::write(&staged, bytes).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "update::tests::replacement_execs_from_the_installed_path_and_keeps_the_previous_file", "--nocapture"])
            .env(CHILD_DIR, &directory)
            .output().unwrap();
        let current = fs::read(&installed);
        let backup = fs::read(backup_path(&installed, &command.id));
        fs::remove_dir_all(&directory).unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == installed.to_string_lossy()));
        assert_eq!(current.unwrap(), bytes);
        assert_eq!(backup.unwrap(), b"original");
    }

    #[cfg(windows)]
    #[test]
    fn replacement_waits_for_the_old_windows_process_to_release_the_lock() {
        const FIXTURE: &str = "RCR_TEST_WINDOWS_UPDATE_DIR";
        const SUCCESSOR: &str = "RCR_TEST_WINDOWS_UPDATE_SUCCESSOR";
        let command = RelayUpdateCommand {
            id: random_secret(),
            version: "99.1.0".into(),
            sha256: String::new(),
            size: 0,
        };
        if let Some(directory) = std::env::var_os(FIXTURE).map(PathBuf::from) {
            let ready = directory.join("successor-ready");
            if std::env::var_os(SUCCESSOR).is_some() {
                wait_for_parent().unwrap();
                fs::write(ready, b"started").unwrap();
            } else {
                std::env::set_var(SUCCESSOR, "1");
                let candidate = Prepared {
                    command,
                    candidate: directory.join("staged.exe"),
                };
                let restart = candidate
                    .activate(&std::env::current_exe().unwrap())
                    .unwrap();
                thread::sleep(Duration::from_millis(300));
                assert!(!ready.exists());
                restart.release();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !ready.exists() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(20));
                }
                assert!(ready.is_file());
            }
            return;
        }
        let directory = std::env::temp_dir().join(format!("rcrrelay-update-{}", random_secret()));
        fs::create_dir(&directory).unwrap();
        let installed = directory.join("rcrrelay.exe");
        let test = std::env::current_exe().unwrap();
        fs::copy(&test, &installed).unwrap();
        fs::copy(&test, directory.join("staged.exe")).unwrap();
        let output = Command::new(&installed)
            .args([
                "--exact",
                "update::tests::replacement_waits_for_the_old_windows_process_to_release_the_lock",
                "--nocapture",
            ])
            .env(FIXTURE, &directory)
            .output()
            .unwrap();
        let ready = fs::read(directory.join("successor-ready"));
        // The successor writes the marker just before the test harness exits.
        for _ in 0..20 {
            if fs::remove_file(&installed).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        fs::remove_dir_all(&directory).unwrap();
        assert!(
            output.status.success(),
            "{:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(ready.unwrap(), b"started");
    }
}
