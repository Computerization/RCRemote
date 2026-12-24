use super::version_tuple;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub(super) const RESTART_REQUEST_ENV: &str = "RCR_REMOTE_UPDATE_ID";

pub(crate) fn valid_request_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.contains('\0')
}

pub(super) fn directory() -> PathBuf {
    crate::paths::data_root().join("remote-update-attempts")
}

pub(crate) fn previous_remote_update(id: &str) -> io::Result<Option<&'static str>> {
    previous(&directory(), id, rcremote::VERSION_STR)
}

pub(crate) fn restarted_remote_update() -> Option<(String, &'static str)> {
    // The update helper supplies the correlation ID to the replacement or
    // restored executable. An ID without a durable receipt cannot report.
    let id = std::env::var(RESTART_REQUEST_ENV).ok()?;
    match previous_remote_update(&id) {
        Ok(Some(status)) => Some((id, status)),
        Ok(None) => None,
        Err(error) => {
            rcremote::warn2!("[update] could not read restarted remote attempt: {error}");
            None
        }
    }
}

fn attempt_path(dir: &Path, id: &str) -> io::Result<PathBuf> {
    if !valid_request_id(id) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid update request ID"));
    }
    Ok(dir.join(format!("{:x}", Sha256::digest(id.as_bytes()))))
}

fn previous(dir: &Path, id: &str, running: &str) -> io::Result<Option<&'static str>> {
    let file = match fs::File::open(attempt_path(dir, id)?) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut recorded = Vec::new();
    file.take(64).read_to_end(&mut recorded)?;
    let target = std::str::from_utf8(&recorded)
        .ok()
        .and_then(|value| value.strip_prefix('v'))
        .and_then(version_tuple);
    match version_tuple(running).zip(target) {
        Some((running, target)) if running >= target => Ok(Some("updated")),
        // A rollback or an incomplete record must never arm another restart
        // for the same Hub request.
        _ => Ok(Some("failed")),
    }
}

pub(super) fn install_once<T>(
    dir: &Path,
    id: &str,
    target: &str,
    running: &str,
    handoff: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let newer = target.strip_prefix('v').and_then(version_tuple)
        .zip(version_tuple(running))
        .is_some_and(|(target, running)| target > running);
    if !newer {
        return Err("remote update must be newer than the running version".into());
    }
    let path = attempt_path(dir, id).map_err(|error| error.to_string())?;
    fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let mut receipt = OpenOptions::new().write(true).create_new(true).open(&path)
        .map_err(|error| format!("cannot reserve remote update attempt: {error}"))?;
    let recorded = receipt.write_all(target.as_bytes()).and_then(|_| receipt.sync_all());
    drop(receipt);

    let result = recorded.map_err(|error| error.to_string()).and_then(|_| handoff());
    if result.is_err() {
        // No installer was armed. Permit the same request to be tried again.
        if let Err(error) = fs::remove_file(path) {
            rcremote::warn2!("[update] could not clear remote attempt: {error}");
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn armed_attempt_survives_restart_and_blocks_replay_after_rollback() {
        let dir = std::env::temp_dir().join(rcremote::crypto::gen_token());
        let id = "../opaque-request";
        assert_eq!(previous(&dir, id, "1.8.40").unwrap(), None);
        install_once(&dir, id, "v1.8.41", "1.8.40", || Ok(())).unwrap();
        assert_eq!(previous(&dir, id, "1.8.40").unwrap(), Some("failed"));
        assert_eq!(previous(&dir, id, "1.8.41").unwrap(), Some("updated"));
        assert_eq!(previous(&dir, id, "1.8.50").unwrap(), Some("updated"));
        assert!(install_once::<()>(&dir, id, "v1.8.42", "1.8.40", || panic!("replayed")).is_err());
        install_once(&dir, "new-request", "v1.8.41", "1.8.40", || Ok(())).unwrap();
        fs::remove_file(attempt_path(&dir, id).unwrap()).unwrap();
        fs::remove_file(attempt_path(&dir, "new-request").unwrap()).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn failed_handoff_can_retry_and_older_versions_never_arm() {
        let dir = std::env::temp_dir().join(rcremote::crypto::gen_token());
        let id = "remote-1";
        let fail = || -> Result<(), String> { panic!("ineligible release reached installer") };
        assert!(install_once(&dir, id, "v1.8.39", "1.8.40", fail).is_err());
        assert!(install_once(&dir, id, "v1.8.40", "1.8.40", fail).is_err());
        assert!(!dir.exists());
        assert!(install_once::<()>(&dir, id, "v1.8.41", "1.8.40", || Err("helper failed".into())).is_err());
        assert_eq!(previous(&dir, id, "1.8.40").unwrap(), None);
        install_once(&dir, id, "v1.8.41", "1.8.40", || Ok(())).unwrap();
        fs::remove_file(attempt_path(&dir, id).unwrap()).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
