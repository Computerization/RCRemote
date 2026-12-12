mod win;

use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

const SETUP: &str = "rcr-windows-x64-setup.exe";
const HELPER: &str = "rcr-updater.exe";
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
    REMOTE,
    RECOVERY,
];

type Result<T> = io::Result<T>;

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
        let stage = path("RCR_UPDATE_DIR")?;
        let app = stage.parent().ok_or_else(invalid)?.to_owned();
        let name = stage
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?;
        let current = path("RCR_UPDATE_CURRENT")?;
        let backup = path("RCR_UPDATE_BACKUP")?;
        if !stage_name(name)
            || !same_path(&current, &app.join("rcr.exe"))
            || !same_path(&backup, &app.join(format!("{name}.exe")))
            || !same_path(&local_path(env::current_exe()?)?, &stage.join(HELPER))
        {
            return Err(invalid());
        }
        let log = path("RCR_UPDATE_LOG")?;
        let setup_log = path("RCR_SETUP_LOG")?;
        let portable = app.join("RCRemote-Data").join("logs");
        let roaming = env::var_os("LOCALAPPDATA")
            .and_then(|base| local_path(base.into()).ok())
            .map(|base| base.join("RCRemote").join("logs"));
        let logs = log.parent().ok_or_else(invalid)?;
        if !(same_path(logs, &portable) || roaming.as_ref().is_some_and(|dir| same_path(logs, dir)))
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
        let _image = verified(path, hash)?;
        let mut command = self.command(path);
        if let Some(id) = &self.remote {
            command.env(REMOTE, id);
        }
        if emergency {
            command.env(RECOVERY, &self.current);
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

pub fn run() -> i32 {
    let result = (|| {
        let config = Config::load()?;
        win::require_unelevated()?;
        let _app = win::pin_directories(&config.app)?;
        let _logs = win::pin_directories(config.log.parent().ok_or_else(invalid)?)?;
        let stage = win::pin_directory(&config.stage)?;
        config
            .transaction(stage)
            .inspect_err(|_| config.log("handoff_failed"))
    })();
    match result {
        Ok(true) => 0,
        Ok(false) => 2,
        Err(_) => 1,
    }
}
