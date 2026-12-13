pub(super) use rcremote::hub::service_url as normalize_url;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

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

#[derive(Debug)]
pub(super) struct LocalProfile {
    path: PathBuf,
    leaving: Mutex<bool>,
}

impl Default for LocalProfile {
    fn default() -> Self {
        let name = if cfg!(windows) {
            "organization.dpapi"
        } else {
            "organization.json"
        };
        Self::new(crate::paths::data_root().join(name))
    }
}

impl LocalProfile {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            leaving: Mutex::new(false),
        }
    }

    pub(super) fn load(&self) -> Result<Profile, String> {
        let Some(bytes) = read_private(&self.path, 32 * 1024)? else {
            return Ok(Profile::default());
        };
        let mut profile: Profile =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if !profile.url.is_empty() {
            profile.url = normalize_url(&profile.url)?;
        }
        Ok(profile)
    }

    pub(super) fn save(&self, profile: &Profile) -> Result<(), String> {
        let leaving = self.leaving.lock().unwrap();
        if *leaving {
            return Err(crate::tr!("本机已退出组织服务", "This device has left the organization").into());
        }
        self.write(profile)
    }

    pub(super) fn leave(&self, settings: &super::Settings) -> Result<Profile, String> {
        let mut leaving = self.leaving.lock().unwrap();
        let profile = Profile {
            name: settings.name.clone(),
            region: settings.region.clone(),
            ..Profile::default()
        };
        self.write(&profile)?;
        // In-flight worker responses may write the old identity. Refuse all
        // ordinary saves until it has consumed the local logout command.
        *leaving = true;
        Ok(profile)
    }

    pub(super) fn is_leaving(&self) -> bool {
        *self.leaving.lock().unwrap()
    }

    pub(super) fn finish_leave(&self) {
        *self.leaving.lock().unwrap() = false;
    }

    fn write(&self, profile: &Profile) -> Result<(), String> {
        let bytes = serde_json::to_vec(profile).map_err(|error| error.to_string())?;
        write_private(self.path.clone(), &bytes)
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
    let bytes = crate::dpapi::protected(&bytes, false)?;
    Ok(Some(bytes))
}

#[cfg(windows)]
pub(crate) fn write_private(path: PathBuf, data: &[u8]) -> Result<(), String> {
    crate::dpapi::save_protected(&path, data)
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
