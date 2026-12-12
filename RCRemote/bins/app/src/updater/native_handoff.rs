use super::{remote_attempt, Update, ASSET, CREATE_NO_WINDOW};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

const HELPER: &str = "rcr-updater.exe";
const STAGE_PREFIX: &str = ".rcr-update-";

pub(super) fn install(
    update: Update,
    running: &Path,
    current: &Path,
    request: Option<&str>,
) -> Result<(), String> {
    let install_dir = current.parent().ok_or("missing app directory")?;
    let dir = install_dir.join(format!("{STAGE_PREFIX}{}", rcremote::crypto::gen_token()));
    let staged = dir.join(ASSET);
    let staged_helper = dir.join(HELPER);
    let armed = dir.join("armed");
    // A recovery launch from this sibling still uses the installation's portable data.
    let backup = dir.with_extension("exe");
    fs::create_dir(&dir).map_err(|error| error.to_string())?;

    let mut created_backup = false;
    let mut child = None;
    let result = (|| {
        // Write Setup first so a stage in preparation never looks like a
        // completed stage containing only the helper image.
        fs::write(&staged, &update.setup).map_err(|error| error.to_string())?;
        let mut command = stage_helper(install_dir, &dir)?;
        let mut old = fs::File::open(running).map_err(|error| error.to_string())?;
        let mut copy = fs::File::create_new(&backup).map_err(|error| error.to_string())?;
        created_backup = true;
        std::io::copy(&mut old, &mut copy).map_err(|error| error.to_string())?;
        copy.sync_all().map_err(|error| error.to_string())?;
        drop(copy);

        if let Some(id) = request {
            command.env(remote_attempt::RESTART_REQUEST_ENV, id);
        } else {
            command.env_remove(remote_attempt::RESTART_REQUEST_ENV);
        }
        let logs = crate::paths::logs_dir();
        let helper = command
            .env("RCR_UPDATE_PID", std::process::id().to_string())
            .env("RCR_UPDATE_CURRENT", current)
            .env("RCR_UPDATE_DIR", &dir)
            .env("RCR_UPDATE_BACKUP", &backup)
            .env("RCR_SETUP_SHA256", &update.checksums.setup)
            .env("RCR_INSTALLED_SHA256", &update.checksums.installed)
            .env("RCR_UPDATE_LOG", logs.join("rcr.log"))
            .env("RCR_SETUP_LOG", logs.join("update-setup.log"))
            .spawn()
            .map_err(|error| format!("could not launch update helper: {error}"))?;
        let helper = child.insert(helper);
        wait_for_helper(helper, &armed, Duration::from_secs(10))
    })();

    // On success the helper owns the recovery files. On failure, never
    // remove its inputs while it may still hold the staged image open.
    if result.is_err()
        && child
            .as_mut()
            .is_none_or(|helper| matches!(helper.try_wait(), Ok(Some(_))))
    {
        if created_backup {
            let _ = fs::remove_file(&backup);
        }
        let _ = fs::remove_file(&armed);
        let _ = fs::remove_file(&staged);
        let _ = fs::remove_file(&staged_helper);
        let _ = fs::remove_dir(&dir);
    }
    result
}

fn stage_helper(install_dir: &Path, dir: &Path) -> Result<Command, String> {
    let mut source = fs::File::open(install_dir.join(HELPER))
        .map_err(|error| format!("could not open installed {HELPER}: {error}"))?;
    let staged_helper = dir.join(HELPER);
    let mut destination = fs::File::create_new(&staged_helper)
        .map_err(|error| format!("could not stage {HELPER}: {error}"))?;
    std::io::copy(&mut source, &mut destination)
        .and_then(|_| destination.sync_all())
        .map_err(|error| format!("could not copy {HELPER}: {error}"))?;
    drop(destination);
    let mut command = Command::new(staged_helper);
    command
        .current_dir(dir)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

fn wait_for_helper(helper: &mut Child, armed: &Path, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let error = loop {
        let ready = armed.is_file();
        match helper.try_wait() {
            Ok(Some(status)) => {
                return Err(format!("update helper exited before handoff ({status})"))
            }
            Err(error) => break error.to_string(),
            Ok(None) if ready => return Ok(()),
            Ok(None) if Instant::now() >= deadline => {
                break "update helper did not become ready".into()
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
        }
    };
    if helper.kill().is_ok() {
        let _ = helper.wait();
    }
    Err(error)
}

/// Windows may keep the helper's executable mapped until it exits. Only
/// collect stages whose installer and handoff files have already been removed.
pub(super) fn collect_finished_stages(install_dir: &Path) {
    let Ok(entries) = fs::read_dir(install_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(token) = name
            .to_str()
            .and_then(|name| name.strip_prefix(STAGE_PREFIX))
        else {
            continue;
        };
        if token.len() != 14
            || !token.bytes().enumerate().all(|(i, byte)| match i {
                4 | 9 => byte == b'-',
                _ => b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ".contains(&byte),
            })
        {
            continue;
        }
        let dir = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        let Ok(mut contents) = fs::read_dir(&dir) else {
            continue;
        };
        match contents.next() {
            Some(Ok(file)) if file.file_name() == HELPER && contents.next().is_none() => {
                drop(contents);
                if fs::remove_file(file.path()).is_ok() {
                    let _ = fs::remove_dir(&dir);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Checksums;
    use super::*;
    use std::path::PathBuf;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rcr-handoff-{}-{}",
                std::process::id(),
                rcremote::crypto::gen_token()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn launches_the_staged_copy_of_the_installed_helper() {
        let root = TestDir::new();
        let stage = root.0.join(".rcr-update-ABCD-EFGH-JKLM");
        fs::create_dir(&stage).unwrap();
        fs::write(root.0.join(HELPER), b"installed helper").unwrap();
        let command = stage_helper(&root.0, &stage).unwrap();
        let staged = stage.join(HELPER);
        assert_eq!(Path::new(command.get_program()), staged);
        assert_eq!(command.get_current_dir(), Some(stage.as_path()));
        assert_eq!(fs::read(staged).unwrap(), b"installed helper");
        assert_eq!(fs::read(root.0.join(HELPER)).unwrap(), b"installed helper");
    }

    #[test]
    fn missing_or_unlaunchable_installed_helper_keeps_original_and_cleans_stage() {
        let root = TestDir::new();
        let current = root.0.join("rcr.exe");
        fs::write(&current, b"running version").unwrap();
        for helper_present in [false, true] {
            if helper_present {
                fs::write(root.0.join(HELPER), b"not a Windows executable").unwrap();
            }
            let update = Update {
                version: "v1.10.0".into(),
                setup: b"setup bytes".to_vec(),
                checksums: Checksums {
                    setup: "11".repeat(32),
                    installed: "22".repeat(32),
                },
            };
            let error = install(update, &current, &current, None).unwrap_err();
            let expected = if helper_present {
                "could not launch"
            } else {
                "could not open installed"
            };
            assert!(error.starts_with(expected), "{error}");
            assert_eq!(fs::read(&current).unwrap(), b"running version");
            assert!(fs::read_dir(&root.0).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(STAGE_PREFIX)));
        }
    }

    #[test]
    fn handoff_requires_both_marker_and_live_helper() {
        let root = TestDir::new();
        let armed = root.0.join("armed");
        let mut helper = super::super::system_tool("ping.exe")
            .unwrap()
            .args(["-t", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        fs::write(&armed, []).unwrap();
        assert!(wait_for_helper(&mut helper, &armed, Duration::ZERO).is_ok());
        fs::remove_file(&armed).unwrap();
        assert!(wait_for_helper(&mut helper, &armed, Duration::ZERO).is_err());
        assert!(helper.try_wait().unwrap().is_some());
        fs::write(&armed, []).unwrap();
        assert!(wait_for_helper(&mut helper, &armed, Duration::ZERO).is_err());
    }

    #[test]
    fn cleanup_reclaims_only_helper_leftovers_and_keeps_recovery_files() {
        let root = TestDir::new();
        let finished = root.0.join(".rcr-update-ABCD-EFGH-JKLM");
        let interrupted = root.0.join(".rcr-update-2345-6789-ABCD");
        let unrelated = root.0.join(".rcr-update-other");
        for dir in [&finished, &interrupted, &unrelated] {
            fs::create_dir(dir).unwrap();
            fs::write(dir.join(HELPER), b"helper").unwrap();
        }
        fs::write(interrupted.join(ASSET), b"setup").unwrap();
        let recovery = finished.with_extension("exe");
        fs::write(&recovery, b"backup").unwrap();
        collect_finished_stages(&root.0);
        assert!(!finished.exists());
        assert!(interrupted.join(HELPER).is_file());
        assert!(unrelated.join(HELPER).is_file());
        assert_eq!(fs::read(recovery).unwrap(), b"backup");
    }
}
