//! Local session preferences keyed by the remote device's public identity.

use crate::client::VideoMode;
use crate::hub::profile::{read_private, write_private};
use rcremote::session::DeviceId;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

const DIRECTORY: &str = "session-preferences";
const MAX_RECORD_BYTES: usize = 4 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SavedVideoMode {
    Desktop,
    H264,
    Hevc,
    Av1,
    H264444,
    Avc444,
    Lossless,
}

impl SavedVideoMode {
    pub(super) fn from_mode(mode: VideoMode) -> Option<Self> {
        match mode {
            VideoMode::Auto | VideoMode::Raw => None,
            VideoMode::Desktop => Some(Self::Desktop),
            VideoMode::H264 => Some(Self::H264),
            VideoMode::Hevc => Some(Self::Hevc),
            VideoMode::Av1 => Some(Self::Av1),
            VideoMode::H264444 => Some(Self::H264444),
            VideoMode::Avc444 => Some(Self::Avc444),
            VideoMode::Lossless => Some(Self::Lossless),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Preferences {
    pub fps: u32,
    pub bitrate: u32,
    pub quality: u8,
    pub true_color: bool,
    pub hardware_video: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_mode: Option<SavedVideoMode>,
    pub monitor: u8,
    pub resolution: Option<(u16, u16)>,
    pub clipboard: bool,
    pub view_only: bool,
    pub lock_after_disconnect: bool,
    pub audio: bool,
    pub overlay: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            fps: 30,
            bitrate: 20_000,
            quality: 0, // Balanced
            true_color: false,
            hardware_video: true,
            video_mode: None,
            monitor: 0,
            resolution: None,
            clipboard: true,
            view_only: false,
            lock_after_disconnect: false,
            audio: false,
            overlay: false,
        }
    }
}

impl Preferences {
    pub(super) fn preferred_video_mode(self) -> VideoMode {
        match self.video_mode {
            Some(SavedVideoMode::Desktop) => VideoMode::Desktop,
            Some(SavedVideoMode::H264) => VideoMode::H264,
            Some(SavedVideoMode::Hevc) => VideoMode::Hevc,
            Some(SavedVideoMode::Av1) => VideoMode::Av1,
            Some(SavedVideoMode::H264444) => VideoMode::H264444,
            Some(SavedVideoMode::Avc444) => VideoMode::Avc444,
            Some(SavedVideoMode::Lossless) => VideoMode::Lossless,
            None if self.hardware_video => VideoMode::Auto,
            None => VideoMode::Lossless,
        }
    }
}

pub(super) fn load(device: DeviceId) -> Option<Preferences> {
    read_record(&peer_path(crate::paths::data_root(), device))
}

pub(super) fn save(device: DeviceId, prefs: Preferences) -> Result<(), String> {
    write_record(peer_path(crate::paths::data_root(), device), &prefs)
}

/// Look up the cached device ID for an organization target's preferences.
pub(super) fn alias(server: &str, target: &str) -> Option<DeviceId> {
    read_record(&alias_path(crate::paths::data_root(), server, target))
}

/// Cache the peer ID obtained from an authenticated session for this target.
pub(super) fn bind_alias(server: &str, target: &str, device: DeviceId) -> Result<(), String> {
    write_record(
        alias_path(crate::paths::data_root(), server, target),
        &device,
    )
}

fn peer_path(root: &Path, device: DeviceId) -> PathBuf {
    root.join(DIRECTORY).join(record_name(&device))
}

fn alias_path(root: &Path, server: &str, target: &str) -> PathBuf {
    // The length prefix makes the boundary between the two inputs unambiguous.
    let lookup = format!("{}:{server}{target}", server.len());
    // Use the shared HMAC-SHA256 with a fixed key and nonce for local alias names.
    let digest = rcremote::hub::direct_proof(
        "RCRemote local preference alias v1",
        b"rcr-pref-alias-1",
        &lookup,
    );
    root.join(DIRECTORY)
        .join("aliases")
        .join(record_name(&digest))
}

fn record_name(key: &[u8; 32]) -> String {
    let mut name = String::with_capacity(70);
    for byte in key {
        write!(name, "{byte:02x}").unwrap();
    }
    name.push_str(if cfg!(windows) { ".dpapi" } else { ".json" });
    name
}

fn read_record<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = read_private(path, MAX_RECORD_BYTES).ok()??;
    serde_json::from_slice(&bytes).ok()
}

fn write_record(path: PathBuf, value: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    let parent = path
        .parent()
        .expect("preference record has a parent directory");
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    write_private(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rcr-session-preferences-{}",
                rcremote::crypto::gen_token()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn av1_preference_round_trips() {
        let preferences = Preferences {
            video_mode: SavedVideoMode::from_mode(VideoMode::Av1),
            ..Preferences::default()
        };
        let json = serde_json::to_value(preferences).unwrap();
        assert_eq!(json["video_mode"], "av1");
        let restored: Preferences = serde_json::from_value(json).unwrap();
        assert_eq!(restored.preferred_video_mode(), VideoMode::Av1);
    }

    #[test]
    fn desktop_preference_round_trips_with_true_color() {
        let preferences = Preferences {
            hardware_video: false,
            true_color: true,
            video_mode: SavedVideoMode::from_mode(VideoMode::Desktop),
            ..Preferences::default()
        };
        let json = serde_json::to_value(preferences).unwrap();
        assert_eq!(json["video_mode"], "desktop");
        let restored: Preferences = serde_json::from_value(json).unwrap();
        assert_eq!(restored.preferred_video_mode(), VideoMode::Desktop);
        assert!(restored.true_color);
    }

    #[test]
    fn missing_malformed_and_partial_preferences() {
        let root = TempRoot::new();
        let path = peer_path(&root.0, [0xab; 32]);
        let defaults = Preferences::default();
        assert_eq!(path.file_stem().unwrap(), "ab".repeat(32).as_str());
        assert_eq!(read_record::<Preferences>(&path), None);

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for malformed in [br#"{"fps":"bad"}"#.as_slice(), br#"{"fps":"#] {
            write_private(path.clone(), malformed).unwrap();
            assert_eq!(read_record::<Preferences>(&path), None);
        }

        write_record(path.clone(), &serde_json::json!({})).unwrap();
        assert_eq!(read_record(&path), Some(defaults));
        assert_eq!(defaults.fps, 30);
        assert_eq!(defaults.bitrate, 20_000);
        assert!(defaults.clipboard);
        assert!(defaults.hardware_video);
        assert_eq!(defaults.preferred_video_mode(), VideoMode::Auto);

        write_record(path.clone(), &serde_json::json!({"hardware_video": false})).unwrap();
        let legacy: Preferences = read_record(&path).unwrap();
        assert_eq!(legacy, Preferences { hardware_video: false, ..defaults });
        assert_eq!(legacy.preferred_video_mode(), VideoMode::Lossless);

        write_record(path.clone(), &serde_json::json!({"hardware_video": false, "video_mode": "hevc"})).unwrap();
        assert_eq!(read_record::<Preferences>(&path).unwrap().preferred_video_mode(), VideoMode::Hevc);
        assert_eq!(SavedVideoMode::from_mode(VideoMode::Raw), None);

        write_record(path.clone(), &serde_json::json!({"fps": 60})).unwrap();
        assert_eq!(
            read_record(&path),
            Some(Preferences {
                fps: 60,
                ..defaults
            })
        );
    }

    #[test]
    fn peer_writes_are_independent_and_replace_existing_values() {
        let root = TempRoot::new();
        let first = peer_path(&root.0, [1; 32]);
        let second = peer_path(&root.0, [2; 32]);
        let custom = Preferences {
            fps: 60,
            bitrate: 12_000,
            quality: 2,
            true_color: true,
            hardware_video: true,
            video_mode: Some(SavedVideoMode::Hevc),
            monitor: 1,
            resolution: Some((1920, 1080)),
            clipboard: false,
            view_only: true,
            lock_after_disconnect: true,
            audio: true,
            overlay: true,
        };
        let defaults = Preferences::default();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| write_record(first.clone(), &custom).unwrap());
            write_record(second.clone(), &defaults).unwrap();
            writer.join().unwrap();
        });
        assert_eq!(read_record(&first), Some(custom));
        assert_eq!(read_record(&second), Some(defaults));

        write_record(second.clone(), &custom).unwrap();
        write_record(first.clone(), &defaults).unwrap();
        assert_eq!(read_record(&first), Some(defaults));
        assert_eq!(read_record(&second), Some(custom));
    }

    #[test]
    fn aliases_keep_organization_keys_separate_and_store_only_device_ids() {
        let root = TempRoot::new();
        let server = "https://example.org";
        let target = "../../device-id";
        let path = alias_path(&root.0, server, target);
        let stem = path.file_stem().unwrap().to_str().unwrap();
        assert_eq!(stem.len(), 64);
        assert!(stem.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(
            path.parent().unwrap(),
            root.0.join(DIRECTORY).join("aliases")
        );
        assert_ne!(
            alias_path(&root.0, "ab", "c"),
            alias_path(&root.0, "a", "bc")
        );

        let device = [3; 32];
        assert_eq!(read_record::<DeviceId>(&path), None);
        write_record(path.clone(), &device).unwrap();
        assert_eq!(
            read_record::<DeviceId>(&alias_path(&root.0, server, target)),
            Some(device)
        );
        for other in [
            alias_path(&root.0, "https://other.example.org", target),
            alias_path(&root.0, server, "other-device"),
            peer_path(&root.0, device),
        ] {
            assert_eq!(read_record::<DeviceId>(&other), None);
        }
        assert_eq!(
            read_private(&path, MAX_RECORD_BYTES).unwrap().unwrap(),
            serde_json::to_vec(&device).unwrap(),
        );
    }
}
