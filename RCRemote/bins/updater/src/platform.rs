mod win;

use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::Duration;
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

const SETUP: &str = "rcr-windows-x64-setup.exe";
const MACHINE_SETUP: &str = "rcr-windows-x64-machine-setup.exe";
const HELPER: &str = "rcr-updater.exe";
const MACHINE: &str = "RCR_MACHINE_UPDATE";
const BACKGROUND: &str = "RCR_UPDATE_BACKGROUND";
const CANDIDATE: &str = "RCR_MACHINE_CANDIDATE";
const MACHINE_FAILURE: &str = "RCR_MACHINE_UPDATE_FAILURE";
const REMOTE: &str = "RCR_REMOTE_UPDATE_ID";
const RECOVERY: &str = "RCR_RECOVERY_INSTALL_PATH";
const VARIABLES: &[&str] = &[
    "RCR_UPDATE_PID",
    "RCR_UPDATE_CURRENT",
    "RCR_UPDATE_DIR",
    "RCR_UPDATE_BACKUP",
    "RCR_SETUP_SHA256",
    "RCR_INSTALLED_SHA256",
    "RCR_UPDATE_LOG",
    "RCR_SETUP_LOG",
    MACHINE,
    BACKGROUND,
    CANDIDATE,
    MACHINE_FAILURE,
    REMOTE,
    RECOVERY,
];

type Result<T> = io::Result<T>;

// The restored desktop accepts these values for display only.
#[derive(Clone, Copy)]
enum MachineStage {
    LaunchSetup = 1,
    PrepareSetup = 2,
    StartCandidate = 3,
    CandidateReadiness = 4,
    CommitSetup = 5,
}

struct MachineFailure {
    stage: MachineStage,
    code: u32,
}

impl MachineStage {
    fn failed(self, code: u32) -> MachineFailure {
        MachineFailure { stage: self, code }
    }

    fn io(self, error: io::Error) -> MachineFailure {
        self.failed(error.raw_os_error().unwrap_or_default() as u32)
    }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

// Reject device/UNC paths, alternate streams, ambiguous Win32 components and relative paths.
fn local_path(path: PathBuf) -> Result<PathBuf> {
    let mut components = path.components();
    let drive = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
            _ => return Err(invalid()),
        },
        _ => return Err(invalid()),
    };
    if components.next() != Some(Component::RootDir) {
        return Err(invalid());
    }
    let mut normalized = PathBuf::from(format!("{}:\\", char::from(drive)));
    for component in components {
        let Component::Normal(name) = component else {
            return Err(invalid());
        };
        let name = name.to_str().ok_or_else(invalid)?;
        if name.ends_with([' ', '.'])
            || name
                .chars()
                .any(|c| c.is_control() || "\":<>|?*/\\".contains(c))
        {
            return Err(invalid());
        }
        normalized.push(name);
    }
    Ok(normalized)
}

fn same_path(left: &Path, right: &Path) -> bool {
    left.as_os_str().eq_ignore_ascii_case(right.as_os_str())
}

fn stage_name(name: &str) -> bool {
    let Some(token) = name.strip_prefix(".rcr-update-") else {
        return false;
    };
    let groups: Vec<_> = token.split('-').collect();
    groups.len() == 3
        && groups.iter().all(|group| {
            group.len() == 4
                && group
                    .bytes()
                    .all(|b| b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ".contains(&b))
        })
}

fn checksum(value: &str) -> Result<String> {
    if value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(value.to_ascii_lowercase())
    } else {
        Err(invalid())
    }
}

fn digest(file: &mut File) -> Result<String> {
    file.rewind()?;
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn verified(path: &Path, expected: &str) -> Result<File> {
    let mut file = win::read_locked(path)?;
    if digest(&mut file)? != expected {
        return Err(invalid());
    }
    Ok(file)
}

struct Config {
    machine: bool,
    migration: bool,
    pid: u32,
    stage: PathBuf,
    app: PathBuf,
    current: PathBuf,
    backup: PathBuf,
    log: PathBuf,
    setup_log: PathBuf,
    setup_hash: String,
    installed_hash: String,
    remote: Option<String>,
}

impl Config {
    fn load() -> Result<Self> {
        let path = |name| local_path(env::var_os(name).ok_or_else(invalid)?.into());
        let (machine, migration) = match env::var(MACHINE) {
            Ok(value) if value == "1" => (true, false),
            Ok(value) if value == "migration" => (true, true),
            Err(env::VarError::NotPresent) => (false, false),
            _ => return Err(invalid()),
        };
        let stage = path("RCR_UPDATE_DIR")?;
        let stage_parent = stage.parent().ok_or_else(invalid)?;
        let name = stage
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?;
        let current = path("RCR_UPDATE_CURRENT")?;
        let profile = if machine {
            let profile = local_path(win::local_app_data()?)?.join("RCRemote");
            if !same_path(stage_parent, &profile.join("updates"))
                || (!migration && !same_path(&current, &local_path(win::machine_exe()?)?))
            {
                return Err(invalid());
            }
            Some(profile)
        } else {
            None
        };
        let app = if machine {
            current.parent().ok_or_else(invalid)?.to_owned()
        } else {
            stage_parent.to_owned()
        };
        let backup = if machine {
            stage.with_extension("exe")
        } else {
            path("RCR_UPDATE_BACKUP")?
        };
        if !stage_name(name)
            || !same_path(&current, &app.join("rcr.exe"))
            || (migration && !app.join("rcr-machine-migration").is_file())
            || (!machine && !same_path(&backup, &app.join(format!("{name}.exe"))))
            || !same_path(&local_path(env::current_exe()?)?, &stage.join(HELPER))
        {
            return Err(invalid());
        }
        let log = path("RCR_UPDATE_LOG")?;
        let portable = app.join("RCRemote-Data").join("logs");
        let roaming = env::var_os("LOCALAPPDATA")
            .and_then(|base| local_path(base.into()).ok())
            .map(|base| base.join("RCRemote").join("logs"));
        let logs = log.parent().ok_or_else(invalid)?;
        let setup_log = if machine {
            logs.join("update-setup.log")
        } else {
            path("RCR_SETUP_LOG")?
        };
        let valid_logs = if let Some(profile) = profile {
            same_path(logs, &profile.join("logs"))
        } else {
            same_path(logs, &portable) || roaming.as_ref().is_some_and(|dir| same_path(logs, dir))
        };
        if !valid_logs
            || !same_path(&log, &logs.join("rcr.log"))
            || !same_path(&setup_log, &logs.join("update-setup.log"))
        {
            return Err(invalid());
        }
        let read = |name| env::var(name).map_err(|_| invalid());
        let pid = read("RCR_UPDATE_PID")?.parse().map_err(|_| invalid())?;
        let remote = match env::var(REMOTE) {
            Ok(id) if !id.is_empty() && id.len() <= 256 => Some(id),
            Err(env::VarError::NotPresent) => None,
            _ => return Err(invalid()),
        };
        Ok(Self {
            machine,
            migration,
            pid,
            stage,
            app,
            current,
            backup,
            log,
            setup_log,
            remote,
            setup_hash: checksum(&read("RCR_SETUP_SHA256")?)?,
            installed_hash: checksum(&read("RCR_INSTALLED_SHA256")?)?,
        })
    }

    fn log(&self, message: &str) {
        let mut options = OpenOptions::new();
        options
            .append(true)
            .create(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        if let Ok(mut file) = win::plain_file(&self.log, options) {
            let _ = writeln!(file, "[update] {message}");
        }
    }

    fn command(&self, executable: &Path) -> Command {
        let mut command = Command::new(executable);
        command
            .current_dir(&self.app)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for variable in VARIABLES {
            command.env_remove(variable);
        }
        command
    }

    fn start_rcr(&self, path: &Path, hash: &str, emergency: bool) -> Result<Child> {
        self.start_rcr_with_env(path, hash, emergency, None)
    }

    fn start_rcr_with_env(
        &self,
        path: &Path,
        hash: &str,
        emergency: bool,
        state: Option<(&str, &str)>,
    ) -> Result<Child> {
        let _image = verified(path, hash)?;
        let mut command = self.command(path);
        if let Some(directory) = path.parent() {
            command.current_dir(directory);
        }
        if let Some(id) = &self.remote {
            command.env(REMOTE, id);
        }
        if emergency {
            command.env(RECOVERY, &self.current);
        }
        if let Some((key, value)) = state {
            command.env(key, value);
        }
        command.spawn()
    }

    fn install(&self, setup: &Path, expect_listener: bool) -> Result<()> {
        let _image = verified(setup, &self.setup_hash)
            .inspect_err(|_| self.log("install_failed stage=verify_staged_setup"))?;
        let _log = win::pin_setup_log(&self.setup_log)
            .inspect_err(|_| self.log("install_failed stage=open_setup_log"))?;
        let status = self
            .command(setup)
            // Setup uses these validated paths to scope its check for other desktop instances.
            .env("RCR_UPDATE_CURRENT", &self.current)
            .env("RCR_UPDATE_DIR", &self.stage)
            .env("RCR_UPDATE_BACKUP", &self.backup)
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .args([
                "/CURRENTUSER",
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/SP-",
                "/NOCLOSEAPPLICATIONS",
                "/RESTARTEXITCODE=3010",
            ])
            // Quote the entire switches using Command's Windows argument quoting.
            .arg(format!("/DIR={}", self.app.display()))
            .arg(format!("/LOG={}", self.setup_log.display()))
            .status()
            .inspect_err(|_| {
                self.log("install_failed stage=run_setup setup_log=update-setup.log")
            })?;
        if !status.success() {
            self.log(&format!(
                "install_failed stage=run_setup exit_code={} setup_log=update-setup.log",
                status.code().ok_or_else(invalid)?
            ));
            return Err(io::ErrorKind::Other.into());
        }
        let mut child = self
            .start_rcr(&self.current, &self.installed_hash, false)
            .inspect_err(|_| self.log("install_failed stage=verify_or_start_replacement"))?;
        if win::wait_startup(&mut child, expect_listener).unwrap_or(false) {
            self.log("restarted");
            return Ok(());
        }
        self.log("install_failed stage=verify_replacement_startup");
        // Never restore while the unconfirmed replacement still owns the installation.
        loop {
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            if child.kill().is_ok() && child.wait().is_ok() {
                break;
            }
            sleep(Duration::from_secs(1));
        }
        Err(io::ErrorKind::TimedOut.into())
    }

    // The Inno launcher requests consent and owns every privileged write.
    // The helper stays in the original account and only votes on GUI startup.
    fn install_machine(
        &self,
        setup: &Path,
        token: &str,
        brokered: bool,
        expect_listener: bool,
    ) -> std::result::Result<(), MachineFailure> {
        use MachineStage::*;
        let installer = if brokered {
            win::ElevatedSetup::brokered(token)
        } else {
            win::ElevatedSetup::start(setup, token).map_err(|e| LaunchSetup.io(e))?
        };
        let mut updated = None;
        let ready = loop {
            if let Some(status) = installer.try_wait().map_err(|e| PrepareSetup.io(e))? {
                return Err(PrepareSetup.failed(status));
            }
            if let Ok(events) = win::UpdateEvents::open(token) {
                if events.ready().map_err(|e| PrepareSetup.io(e))? {
                    break events;
                }
            }
            sleep(Duration::from_millis(150));
        };
        let startup = (|| {
            // During a per-user migration Setup creates the machine record for
            // the first time. Wait for its readiness signal before reading it.
            let target = win::machine_exe()
                .and_then(local_path)
                .map_err(|e| StartCandidate.io(e))?;
            let mut child = self
                .start_rcr_with_env(&target, &self.installed_hash, false, Some((CANDIDATE, "1")))
                .map_err(|e| StartCandidate.io(e))?;
            match win::wait_startup(&mut child, expect_listener) {
                Ok(true) => {
                    updated = Some(child);
                    Ok(())
                }
                outcome => {
                    let code = child.try_wait().ok().flatten().and_then(|status| status.code());
                    stop_child(&mut child).map_err(|e| CandidateReadiness.io(e))?;
                    Err(match outcome {
                        Err(error) => CandidateReadiness.io(error),
                        _ => CandidateReadiness.failed(code.unwrap_or_default() as u32),
                    })
                }
            }
        })();
        let vote = ready.vote(startup.is_ok()).map_err(|e| CommitSetup.io(e));
        let outcome = (|| {
            let status = loop {
                if let Some(status) = installer.try_wait().map_err(|e| CommitSetup.io(e))? {
                    break status;
                }
                if ready.rollback_requested().unwrap_or(false) {
                    if let Some(mut child) = updated.take() {
                        stop_child(&mut child).map_err(|e| CommitSetup.io(e))?;
                    }
                    ready.vote(false).map_err(|e| CommitSetup.io(e))?;
                    break installer.wait().map_err(|e| CommitSetup.io(e))?;
                }
                sleep(Duration::from_millis(150));
            };
            startup?;
            vote?;
            if status != 0 || updated.is_none() {
                return Err(CommitSetup.failed(status));
            }
            Ok(())
        })();
        if outcome.is_ok() {
            self.log("machine_restarted");
        } else if let Some(mut child) = updated {
            stop_child(&mut child).map_err(|e| CommitSetup.io(e))?;
        }
        outcome
    }

    fn machine_transaction(&self, stage_pin: File) -> Result<bool> {
        let parent = win::parent(self.pid)?;
        if !same_path(&local_path(win::process_image(&parent)?)?, &self.current) {
            return Err(invalid());
        }
        let mut original = win::read_locked(&self.current)?;
        let old_hash = digest(&mut original)?;
        let mut helper = win::read_locked(&self.stage.join(HELPER))?;
        let _installed_helper = verified(&self.app.join(HELPER), &digest(&mut helper)?)?;
        let setup = self.stage.join(MACHINE_SETUP);
        let setup_pin = verified(&setup, &self.setup_hash)?;
        let expect_listener = win::has_listener(self.pid)?;
        if !win::alive(&parent)? {
            return Err(invalid());
        }
        let token = self.stage.file_name().and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix(".rcr-update-")).ok_or_else(invalid)?;
        let brokered = !self.migration && env::var_os(BACKGROUND).is_some_and(|value| value == "1");
        let mut installed_pins = Some((_installed_helper, original));
        if brokered {
            // Setup checks the original image again. Release these handles now
            // so it can replace the images immediately after closing the desktop.
            drop(installed_pins.take());
        }
        let armed = self.stage.join("armed");
        let marker = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&armed)?;
        let parent_exited = if brokered {
            win::wait_for_broker_or_parent(token, &parent)?
        } else {
            win::wait_parent(&parent)?;
            true
        };
        drop((installed_pins, marker));

        let outcome = if parent_exited {
            self.install_machine(&setup, token, brokered, expect_listener)
        } else {
            Err(MachineStage::PrepareSetup.failed(20))
        };
        let installed = outcome.is_ok();
        if installed && self.migration {
            if win::retarget_legacy_startup(&self.current).is_err() {
                self.log("machine_startup_retarget_deferred");
            }
            if let Ok(machine) = win::machine_exe() {
                if win::retarget_legacy_shortcuts(std::slice::from_ref(&self.current), &machine)
                    .is_err()
                {
                    self.log("machine_shortcut_retarget_failed");
                }
            }
            let _ = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.app.join("rcr-machine-migrated"));
        } else if let Err(failure) = outcome {
            let status = failure.stage as u8;
            let code = failure.code;
            self.log(&format!("machine_setup_failed status={status} code={code}"));
            // A denied consent or a successful elevated rollback leaves the verified
            // previous version at its normal path. Never launch a writable backup.
            let details = format!("{status}:{code}");
            if (parent_exited || !win::alive(&parent).unwrap_or(true)) && self
                .start_rcr_with_env(
                    &self.current,
                    &old_hash,
                    false,
                    Some((MACHINE_FAILURE, &details)),
                )
                .is_err()
            {
                self.log("machine_reopen_failed protected_recovery_may_be_pending");
            }
        }
        drop((setup_pin, helper));
        win::remove_owned(&setup);
        win::remove_owned(&armed);
        win::remove_owned(&self.stage.join(HELPER));
        drop(stage_pin);
        let _ = fs::remove_dir(&self.stage);
        Ok(installed)
    }

    fn restore(&self, backup: &mut File, old_hash: &str, online: bool) -> Result<()> {
        match win::read_locked(&self.current) {
            Ok(mut current) => {
                let hash = digest(&mut current)?;
                if hash == old_hash {
                    return Ok(());
                }
                if online && hash != self.installed_hash {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.restore_image(backup, old_hash, "rcr.restore", &self.current)
    }

    fn restore_image(
        &self,
        backup: &mut File,
        hash: &str,
        name: &str,
        destination: &Path,
    ) -> Result<()> {
        let restore = self.stage.join(name);
        let mut copy = win::create_for_rename(&restore)?;
        let result = (|| {
            backup.rewind()?;
            io::copy(backup, &mut copy)?;
            copy.sync_all()?;
            if digest(&mut copy)? != hash {
                return Err(invalid());
            }
            win::replace(&copy, destination)
        })();
        drop(copy);
        if result.is_err() {
            win::remove_owned(&restore);
        }
        result
    }

    fn restore_helper(&self, old_helper: &mut File, helper_hash: &str) -> Result<()> {
        let destination = self.app.join(HELPER);
        match win::read_locked(&destination) {
            Ok(mut installed) => {
                if digest(&mut installed)? == helper_hash {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.restore_image(old_helper, helper_hash, "helper.restore", &destination)
    }

    // Returns whether the sibling backup must remain available.
    fn recover(&self, backup: &mut File, old_hash: &str, expect_listener: bool) -> bool {
        for _ in 0..3 {
            let original = self
                .restore(backup, old_hash, false)
                .and_then(|()| self.start_rcr(&self.current, old_hash, false));
            let (mut child, emergency) = match original {
                Ok(child) => (child, false),
                Err(_) => {
                    self.log("restore_retry");
                    match self.start_rcr(&self.backup, old_hash, true) {
                        Ok(child) => (child, true),
                        Err(_) => {
                            self.log("reopen_failed retrying");
                            sleep(Duration::from_secs(5));
                            continue;
                        }
                    }
                }
            };
            // Keep waiting on a slow but live original instead of starting a duplicate.
            while !matches!(child.try_wait(), Ok(Some(_))) {
                if win::wait_startup(&mut child, expect_listener).unwrap_or(false) {
                    self.log(if emergency {
                        "original_restarted emergency=true"
                    } else {
                        "original_restarted emergency=false"
                    });
                    if emergency {
                        self.repair_online(backup, old_hash, &mut child);
                    }
                    return emergency;
                }
                sleep(Duration::from_secs(1));
            }
            self.log("original_exited retrying");
            sleep(Duration::from_secs(2));
        }
        self.log("recovery_limit_reached backup_retained");
        true
    }

    fn repair_online(&self, backup: &mut File, old_hash: &str, child: &mut Child) {
        while matches!(child.try_wait(), Ok(None)) {
            match self.restore(backup, old_hash, true) {
                Ok(()) => return,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    self.log("repair_skipped installation_changed_externally");
                    return;
                }
                Err(_) => sleep(Duration::from_secs(5)),
            }
        }
        self.log("repair_deferred backup_retained");
    }

    fn transaction(&self, stage_pin: File) -> Result<bool> {
        let parent = win::parent(self.pid)?;
        let running = local_path(win::process_image(&parent)?)?;
        let recovery_name = running
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(stage_name);
        if !same_path(&running, &self.current)
            && !(recovery_name
                && running
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("exe"))
                && running
                    .parent()
                    .is_some_and(|dir| same_path(dir, &self.app)))
        {
            return Err(invalid());
        }
        let mut original = win::read_locked(&running)?;
        let old_hash = digest(&mut original)?;
        let current = verified(&self.current, &old_hash)?;
        let mut backup = verified(&self.backup, &old_hash)?;
        let mut old_helper = win::read_locked(&self.stage.join(HELPER))?;
        let helper_hash = digest(&mut old_helper)?;
        let installed_helper = verified(&self.app.join(HELPER), &helper_hash)?;
        let setup = self.stage.join(SETUP);
        let staged = verified(&setup, &self.setup_hash)?;
        let expect_listener = win::has_listener(self.pid)?;
        if !win::alive(&parent)? {
            return Err(invalid());
        }
        let armed = self.stage.join("armed");
        let marker = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&armed)?;
        win::wait_parent(&parent)?;
        drop((original, current, installed_helper, marker));

        let installed = self.install(&setup, expect_listener).is_ok();
        let mut helper_restored = true;
        let keep_backup = if installed {
            false
        } else {
            for _ in 0..3 {
                helper_restored = self.restore_helper(&mut old_helper, &helper_hash).is_ok();
                if helper_restored {
                    break;
                }
                sleep(Duration::from_secs(1));
            }
            if !helper_restored {
                self.log("helper_rollback_deferred old_helper_retained");
            }
            self.recover(&mut backup, &old_hash, expect_listener)
        };
        drop((backup, staged, old_helper));
        if !keep_backup && helper_restored {
            win::remove_owned(&self.backup);
        }
        win::remove_owned(&setup);
        if helper_restored {
            win::remove_owned(&armed);
            win::remove_owned(&self.stage.join(HELPER));
        }
        drop(stage_pin);
        if fs::remove_dir(&self.stage).is_err() {
            self.log("cleanup_deferred");
        }
        Ok(installed)
    }
}

fn stop_child(child: &mut Child) -> Result<()> {
    if child.try_wait()?.is_none() {
        child.kill()?;
        child.wait()?;
    }
    Ok(())
}

const PROFILE_SOURCE: &str = ".machine-profile-source";

fn legacy_image(path: PathBuf, machine: &Path) -> Option<PathBuf> {
    let path = local_path(path).ok()?;
    if !path.file_name()?.eq_ignore_ascii_case("rcr.exe") || !win::fixed_disk(&path) {
        return None;
    }
    let _parents = win::pin_directories(path.parent()?).ok()?;
    let _image = win::read_locked(&path).ok()?;
    let path = local_path(fs::canonicalize(path).ok()?).ok()?;
    (!same_path(&path, machine)).then_some(path)
}

fn confirmed_legacy_sources(
    default: Option<PathBuf>,
    registered: Option<PathBuf>,
    source_record: Option<PathBuf>,
    startup: Option<PathBuf>,
) -> (Vec<PathBuf>, Option<PathBuf>) {
    let mut images: Vec<_> = default.into_iter().collect();
    if let Some(registered) = &registered {
        if !images.iter().any(|path| same_path(path, registered)) {
            images.push(registered.clone());
        }
    }
    let selected = source_record
        .into_iter()
        .chain(startup)
        .find(|hint| images.iter().any(|path| same_path(path, hint)))
        .or(registered)
        .or_else(|| images.first().cloned());
    (images, selected)
}

fn write_profile_source(profile: &Path, source: &Path) -> Result<()> {
    fs::create_dir_all(profile)?;
    let _directory = win::pin_directories(profile)?;
    let source = source.to_str().ok_or_else(invalid)?;
    let pending = profile.join(format!(
        ".machine-profile-source-{}.new",
        std::process::id()
    ));
    let mut file = File::create_new(&pending)?;
    let written = file
        .write_all(source.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| fs::rename(&pending, profile.join(PROFILE_SOURCE)));
    if result.is_err() {
        win::remove_owned(&pending);
    }
    result
}

fn handoff_legacy_install(local_app_data: &Path, machine: &Path) -> Result<()> {
    let machine = &local_path(fs::canonicalize(machine)?)?;
    let profile = local_app_data.join("RCRemote");
    let default = local_app_data
        .join("Programs")
        .join("RCRemote")
        .join("rcr.exe");
    let default = legacy_image(default, machine);
    let registered = win::registered_legacy_install()
        .ok()
        .flatten()
        .and_then(|path| legacy_image(path, machine));
    let record = win::read_locked(&profile.join(PROFILE_SOURCE))
        .ok()
        .and_then(|file| {
            let mut value = String::new();
            file.take(131073).read_to_string(&mut value).ok()?;
            if value.len() > 131072 {
                return None;
            }
            legacy_image(PathBuf::from(value), machine)
        });
    let startup = win::legacy_startup_exe().ok().flatten();
    let startup_image = startup
        .as_ref()
        .and_then(|path| legacy_image(path.clone(), machine));
    // A remembered source or Run entry may select a known installation, never authorize a new one.
    let (images, source) =
        confirmed_legacy_sources(default, registered, record, startup_image.clone());
    win::close_legacy_clients(&images)?;
    let legacy_startup =
        startup_image.filter(|path| images.iter().any(|image| same_path(path, image)));
    if let Some(source) = source {
        let migrated = profile.join(".machine-profile-migrated").is_file();
        if !migrated
            || legacy_startup
                .as_ref()
                .is_some_and(|path| same_path(path, &source))
        {
            write_profile_source(&profile, &source)?;
        }
    }
    if let Some((startup, _)) = startup.zip(legacy_startup) {
        if let Err(error) = win::retarget_legacy_startup(&startup) {
            log_setup_handoff(&profile, "Run entry", &error);
        }
    }
    if let Err(error) = win::retarget_legacy_shortcuts(&images, machine) {
        log_setup_handoff(&profile, "shortcuts", &error);
    }
    Ok(())
}

fn log_setup_handoff(profile: &Path, step: &str, error: &io::Error) {
    let logs = profile.join("logs");
    let write = || -> Result<()> {
        fs::create_dir_all(&logs)?;
        let _logs = win::pin_directories(&logs)?;
        let mut options = OpenOptions::new();
        options
            .append(true)
            .create(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        let mut log = win::plain_file(&logs.join("setup-handoff.log"), options)?;
        writeln!(log, "{step}: {error}")
    };
    let _ = write();
}

fn launch_installed(args: impl Iterator<Item = std::ffi::OsString>) -> Result<()> {
    win::require_unelevated()?;
    let exe = win::machine_exe()?;
    let directory = exe.parent().ok_or_else(invalid)?;
    let _directory = win::pin_directories(directory)?;
    let _image = win::read_locked(&exe)?;
    let local_app_data = win::local_app_data()?;
    handoff_legacy_install(&local_app_data, &exe).inspect_err(|error| {
        log_setup_handoff(&local_app_data.join("RCRemote"), "profile", error)
    })?;
    let mut command = Command::new(&exe);
    command.current_dir(directory).args(args);
    for variable in VARIABLES {
        command.env_remove(variable);
    }
    let winget_links = local_app_data.join(r"Microsoft\WinGet\Links");
    if winget_links.is_dir() {
        let path = env::var_os("PATH").unwrap_or_default();
        let dirs = env::split_paths(&path).chain(Some(winget_links));
        if let Ok(path) = env::join_paths(dirs) {
            command.env("PATH", path);
        }
    }
    command.spawn()?;
    Ok(())
}

fn record_ffmpeg_failure(log: &Path, detail: &str, output: Option<&Output>) -> Result<()> {
    fs::create_dir_all(log.parent().ok_or_else(invalid)?)?;
    let mut options = OpenOptions::new();
    options
        .append(true)
        .create(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    let mut file = win::plain_file(log, options)?;
    writeln!(file, "\n[FFmpeg Essentials] {detail}")?;
    if let Some(output) = output {
        writeln!(file, "WinGet stdout:")?;
        file.write_all(&output.stdout)?;
        writeln!(file, "\nWinGet stderr:")?;
        file.write_all(&output.stderr)?;
        writeln!(file)?;
    }
    Ok(())
}

fn install_ffmpeg() -> Result<()> {
    win::require_unelevated()?;
    let local_app_data = win::local_app_data()?;
    let configured_ffmpeg = env::var_os("RCREMOTE_FFMPEG").map(PathBuf::from);
    let path = env::var_os("PATH").unwrap_or_default();
    if configured_ffmpeg.is_some_and(|exe| exe.is_absolute() && exe.is_file())
        || env::split_paths(&path).any(|dir| dir.is_absolute() && dir.join("ffmpeg.exe").is_file())
        || local_app_data
            .join(r"Microsoft\WinGet\Links\ffmpeg.exe")
            .is_file()
    {
        return Ok(());
    }
    let winget = local_app_data.join(r"Microsoft\WindowsApps\winget.exe");
    let output = Command::new(winget)
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .args([
            "install",
            "--id",
            "Gyan.FFmpeg.Essentials",
            "--exact",
            "--source",
            "winget",
            "--scope",
            "user",
            "--disable-interactivity",
            "--accept-source-agreements",
            "--accept-package-agreements",
        ])
        .output();
    let detail = match &output {
        Ok(result) if result.status.success() => return Ok(()),
        Ok(result) => format!("WinGet returned {}.", result.status),
        Err(error) => format!("Could not start WinGet: {error}"),
    };
    let log = local_app_data.join(r"RCRemote\logs\setup-ffmpeg.log");
    let diagnostic = if record_ffmpeg_failure(&log, &detail, output.as_ref().ok()).is_ok() {
        format!("Diagnostic log: {}", log.display())
    } else {
        "The diagnostic log could not be written.".into()
    };
    Err(io::Error::other(format!("{detail}\n\n{diagnostic}")))
}

pub fn run() -> i32 {
    let mut args = env::args_os().skip(1);
    match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("--launch-installed") => return if launch_installed(args).is_ok() { 0 } else { 1 },
        Some("--install-ffmpeg") => {
            if let Err(error) = install_ffmpeg() {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND,
                };
                let message: Vec<u16> = format!(
                    "FFmpeg Essentials could not be installed. RCRemote Setup will continue. Full-chroma video requires FFmpeg.\n\n{error}"
                )
                .encode_utf16()
                .chain(Some(0))
                .collect();
                unsafe {
                    MessageBoxW(
                        std::ptr::null_mut(),
                        message.as_ptr(),
                        windows_sys::w!("RCRemote Setup"),
                        MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
                    );
                }
                return 1;
            }
            return 0;
        }
        _ => {}
    }
    // Report pre-handoff failures via exit status, before a trusted log is available.
    let Ok(config) = Config::load() else { return 11 };
    if win::require_unelevated().is_err() { return 10; }
    let Ok(_app) = win::pin_directories(&config.app) else { return 12 };
    let Some(logs) = config.log.parent() else { return 12 };
    let Ok(_logs) = win::pin_directories(logs) else { return 12 };
    let result = if config.machine {
        let Some(parent) = config.stage.parent() else { return 13 };
        let Ok(_stage_parent) = win::pin_directories(parent) else { return 13 };
        let Ok(stage) = win::pin_directory(&config.stage) else { return 13 };
        config.machine_transaction(stage)
    } else {
        let Ok(stage) = win::pin_directory(&config.stage) else { return 13 };
        config.transaction(stage)
    }.inspect_err(|_| config.log("handoff_failed"));
    match result {
        Ok(true) => 0,
        Ok(false) => 2,
        Err(_) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::ExitStatusExt;
    use std::process::ExitStatus;

    #[test]
    fn profile_and_startup_hints_require_a_confirmed_legacy_installation() {
        let default = PathBuf::from(r"C:\Local\Programs\RCRemote\rcr.exe");
        let registered = PathBuf::from(r"D:\Installed\RCRemote\rcr.exe");
        let checkout = PathBuf::from(r"D:\Source\rcr.exe");
        let (images, selected) = confirmed_legacy_sources(
            Some(default.clone()),
            None,
            Some(checkout.clone()),
            Some(registered.clone()),
        );
        assert_eq!(images, [default.clone()]);
        assert_eq!(selected, Some(default.clone()));
        let (images, selected) = confirmed_legacy_sources(
            Some(default.clone()),
            Some(registered.clone()),
            Some(checkout),
            Some(registered.clone()),
        );
        assert_eq!(images, [default, registered.clone()]);
        assert_eq!(selected, Some(registered));
    }

    #[test]
    fn ffmpeg_failure_log_keeps_exit_status_and_winget_output() {
        let salt = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("rcr-ffmpeg-log-{}-{salt}", std::process::id()));
        let log = dir.join("setup-ffmpeg.log");
        let output = Output {
            status: ExitStatus::from_raw(7),
            stdout: b"Package: Gyan.FFmpeg.Essentials".to_vec(),
            stderr: b"Download failed".to_vec(),
        };
        let detail = format!("WinGet returned {}.", output.status);
        record_ffmpeg_failure(&log, &detail, Some(&output)).unwrap();
        record_ffmpeg_failure(&log, "Could not start WinGet: file not found", None).unwrap();
        let contents = fs::read_to_string(&log).unwrap();
        fs::remove_file(log).unwrap();
        fs::remove_dir(dir).unwrap();
        assert!(contents.contains(&detail));
        assert!(contents.contains("WinGet stdout:\nPackage: Gyan.FFmpeg.Essentials"));
        assert!(contents.contains("WinGet stderr:\nDownload failed"));
        assert!(contents.contains("Could not start WinGet: file not found"));
    }
}
