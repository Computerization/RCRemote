use crate::hub::profile::{read_private, write_private};
use rcremote::hub::Device;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
pub struct SavedDevice {
    pub name: String,
    pub target: Target,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    Code(String),
    Organization {
        service: String,
        account: String,
        id: String,
    },
}

impl Target {
    pub fn organization(service: &str, account: &str, device: &Device) -> Self {
        Self::Organization {
            service: service.into(),
            account: account.into(),
            id: device.id.clone(),
        }
    }

    pub fn belongs_to(&self, service: &str, account: &str) -> bool {
        match self {
            Self::Code(_) => true,
            Self::Organization {
                service: owner,
                account: login,
                ..
            } => owner == service && login == account,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Favorites {
    entries: Vec<SavedDevice>,
}

fn path() -> PathBuf {
    crate::paths::data_root().join("favorites-v1")
}

impl Favorites {
    pub fn load() -> Result<Self, String> {
        if let Some(bytes) = read_private(&path(), 128 * 1024)? {
            return serde_json::from_slice(&bytes).map_err(|error| error.to_string());
        }
        #[cfg(windows)]
        {
            let entries = crate::devices::load()?
                .into_iter()
                .map(|device| SavedDevice {
                    name: device.label().to_owned(),
                    target: Target::Code(device.input),
                })
                .collect();
            Ok(Self { entries })
        }
        #[cfg(not(windows))]
        Ok(Self::default())
    }

    pub fn entries(&self) -> &[SavedDevice] {
        &self.entries
    }

    pub fn toggle(&mut self, entry: SavedDevice) -> Result<bool, String> {
        let mut next = self.clone();
        let added = if let Some(index) = next
            .entries
            .iter()
            .position(|saved| saved.target == entry.target)
        {
            next.entries.remove(index);
            false
        } else {
            if next.entries.len() >= 64 {
                return Err("最多收藏 64 台设备。请先移除一项收藏".into());
            }
            next.entries.insert(0, entry);
            true
        };
        let bytes = serde_json::to_vec(&next).map_err(|error| error.to_string())?;
        write_private(path(), &bytes)?;
        *self = next;
        Ok(added)
    }
}
