pub(super) use rcremote::hub::service_url as normalize_url;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::PathBuf;

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Profile {
    pub url: String,
    pub name: String,
    pub region: String,
    pub can_host: bool,
    pub allow_cross_account: bool,
    pub token: Option<String>,
    pub join_secret: Option<String>,
    pub account: String,
    pub display_name: String,
    pub github_id: u64,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            url: String::new(),
            name: std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_else(|_| "RCRemote".into()),
            region: String::new(),
            can_host: false,
            allow_cross_account: false,
            token: None,
            join_secret: None,
            account: String::new(),
            display_name: String::new(),
            github_id: 0,
        }
    }
}

fn path() -> PathBuf {
    let name = if cfg!(windows) {
        "organization.dpapi"
    } else {
        "organization.json"
    };
    crate::paths::data_root().join(name)
}

impl Profile {
    pub fn load() -> Result<Self, String> {
        let Some(bytes) = read_private(&path(), 32 * 1024)? else {
            return Ok(Self::default());
        };
        let mut profile: Self =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if !profile.url.is_empty() {
            profile.url = normalize_url(&profile.url)?;
        }
        Ok(profile)
    }

    pub fn save(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        write_private(path(), &bytes)
    }
}

pub(crate) fn read_private(path: &std::path::Path, limit: usize) -> Result<Option<Vec<u8>>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) if bytes.len() <= limit => bytes,
        Ok(_) => return Err("文件超出大小限制".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    #[cfg(windows)]
    let bytes = crate::devices::protected(&bytes, false)?;
    Ok(Some(bytes))
}

#[cfg(windows)]
pub(crate) fn write_private(path: PathBuf, data: &[u8]) -> Result<(), String> {
    crate::devices::save_protected(&path, data)
}

#[cfg(unix)]
pub(crate) fn write_private(path: PathBuf, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let temp = path.with_extension(format!("{}.tmp", rcremote::relay::random_secret()));
    let result = (|| -> io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(data)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result.map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_https_except_on_the_local_machine() {
        assert_eq!(
            normalize_url("example.org:8443").unwrap(),
            "https://example.org:8443"
        );
        assert_eq!(
            normalize_url("http://[::1]:9841").unwrap(),
            "http://[::1]:9841"
        );
        for value in [
            "http://192.168.0.1:9100",
            "http://localhost.example.org",
            "https://u@host",
            "https://host/path",
        ] {
            assert!(normalize_url(value).is_err(), "{value}");
        }
    }
}
