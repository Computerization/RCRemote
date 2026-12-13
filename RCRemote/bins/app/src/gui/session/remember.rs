//! Match saved preferences to an authenticated peer and restore its display.

use super::{RelayRates, Session, FRAME_RATES};
use crate::client::VideoMode;
use crate::display::Resolution;
use crate::gui::session_preferences::{self, Preferences};
use rcremote::{hub::RelayPresets, proto::ALL_MONITORS, rate, session::DeviceId};
use sha2::{Digest, Sha256};

pub(super) struct Remembered {
    fallback: DeviceId,
    organization: Option<(String, String)>,
    key: Option<DeviceId>,
    limits: Limits,
    bitrate: u32,
    monitor: u8,
    resolution: Option<(u16, u16)>,
    restore: Option<Restore>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Restore {
    Monitor,
    Selected,
}

#[derive(Clone, Copy)]
struct Limits {
    max: u32,
    unlimited: bool,
}

impl Limits {
    fn organization(presets: Option<&RelayPresets>) -> Self {
        let rates = RelayRates::organization(presets);
        Self {
            max: rates.custom_max,
            unlimited: rates.unlimited,
        }
    }

    fn bitrate(self, requested: u32) -> u32 {
        let max = self
            .max
            .clamp(rate::BITRATE_MIN_KBPS, rate::BITRATE_MAX_KBPS);
        match requested {
            0 if self.unlimited => 0,
            0 => Preferences::default().bitrate.min(max),
            value => value.clamp(rate::BITRATE_MIN_KBPS, max),
        }
    }
}

fn fallback_key(kind: &[u8], first: &str, second: &str) -> DeviceId {
    // Legacy peers lack an authenticated installation ID.
    let mut hash = Sha256::new();
    hash.update(b"RCRemote legacy session preferences\0");
    hash.update(kind);
    hash.update((first.len() as u64).to_le_bytes());
    hash.update(first);
    hash.update(second);
    hash.finalize().into()
}

/// Before peer authentication, identify a code by its parsed route and exact
/// credential, not its display spelling. Keep the existing preference key format.
pub(in crate::gui) fn code_key(address: &str, token: &str) -> DeviceId {
    fallback_key(b"code\0", address, token)
}

impl Remembered {
    fn new(fallback: DeviceId, organization: Option<(String, String)>, limits: Limits) -> Self {
        Self {
            fallback,
            organization,
            key: None,
            limits,
            bitrate: Preferences::default().bitrate,
            monitor: 0,
            resolution: None,
            restore: None,
        }
    }

    pub(super) fn select_bitrate(&mut self, bitrate: u32) {
        self.bitrate = bitrate;
    }

    pub(super) fn select_monitor(&mut self, monitor: u8) {
        if self.monitor != monitor {
            self.monitor = monitor;
            self.resolution = None;
        }
        self.restore = None;
    }

    pub(super) fn select_resolution(&mut self, monitor: u8, mode: Resolution) {
        self.monitor = monitor;
        self.resolution = Some((mode.0, mode.1));
        self.restore = None;
    }
}

impl Session {
    pub(in crate::gui) fn remember_code(&mut self, key: DeviceId) {
        self.remembered = Some(Remembered::new(
            key,
            None,
            Limits {
                max: rate::BITRATE_MAX_KBPS,
                unlimited: true,
            },
        ));
    }

    pub(in crate::gui) fn remember_organization(
        &mut self,
        server: &str,
        target: &str,
        presets: Option<&RelayPresets>,
    ) {
        let fallback = fallback_key(b"organization\0", server, target);
        let limits = Limits::organization(presets);
        let preload = session_preferences::alias(server, target).unwrap_or(fallback);
        let preferences = session_preferences::load(preload).unwrap_or_default();
        self.bitrate = limits.bitrate(preferences.bitrate);
        self.remembered = Some(Remembered::new(
            fallback,
            Some((server.into(), target.into())),
            limits,
        ));
    }

    pub(super) fn update_preference_limits(&mut self, presets: Option<&RelayPresets>) {
        if let Some(saved) = &mut self.remembered {
            saved.limits = Limits::organization(presets);
        }
    }

    pub(super) fn restore_preferences(&mut self, peer: Option<DeviceId>) {
        self.restore_preferences_from(peer, session_preferences::load);
    }

    fn restore_preferences_from(
        &mut self,
        peer: Option<DeviceId>,
        load: impl FnOnce(DeviceId) -> Option<Preferences>,
    ) {
        let Some(saved) = &mut self.remembered else {
            return;
        };
        let key = peer.unwrap_or(saved.fallback);
        if saved.key != Some(key) {
            saved.key = Some(key);
            if let (Some(peer), Some((server, target))) = (peer, saved.organization.as_ref()) {
                if session_preferences::alias(server, target) != Some(peer) {
                    if let Err(error) = session_preferences::bind_alias(server, target, peer) {
                        rcremote::warn2!("Could not save remote device reference: {error}");
                    }
                }
            }
            let preferences = load(key).unwrap_or_default();
            self.goal = if FRAME_RATES.contains(&preferences.fps) {
                preferences.fps
            } else {
                Preferences::default().fps
            };
            let bitrate = saved.limits.bitrate(preferences.bitrate);
            self.reallocate |= self.bitrate != bitrate;
            self.bitrate = bitrate;
            saved.bitrate = preferences.bitrate;
            self.profile =
                rate::adaptive::Profile::from_wire(preferences.quality).unwrap_or_default();
            self.true_color = preferences.true_color;
            self.preferred_video_mode = preferences.preferred_video_mode();
            self.clipboard = preferences.clipboard;
            self.view_only = preferences.view_only;
            self.lock_after_disconnect = preferences.lock_after_disconnect;
            #[cfg(windows)]
            {
                self.audio = preferences.audio;
            }
            self.overlay = preferences.overlay;
            saved.monitor = preferences.monitor;
            saved.resolution = preferences.resolution;
        }
        saved.restore =
            (saved.monitor != 0 || saved.resolution.is_some()).then_some(Restore::Monitor);
        self.monitors = 0;
        self.modes = None;
    }

    pub(super) fn restore_handover_display(&mut self) {
        if let Some(saved) = &mut self.remembered {
            // The session already holds the user's live settings. In particular
            // a candidate with no device ID must not reload legacy defaults.
            saved.restore =
                (saved.monitor != 0 || saved.resolution.is_some()).then_some(Restore::Monitor);
        }
    }

    pub(super) fn restore_display(&mut self) {
        let (Some(saved), Some(handle)) = (&mut self.remembered, &self.handle) else {
            return;
        };
        let Some(step) = saved.restore else { return };
        if self.monitors == 0 {
            return;
        }
        let available = if saved.monitor == ALL_MONITORS {
            self.monitors > 1
        } else {
            usize::from(saved.monitor) < self.monitors
        };
        if !available {
            saved.restore = None;
            return;
        }
        if self.monitor != saved.monitor {
            if step == Restore::Monitor {
                handle.select_monitor(saved.monitor);
                saved.restore = Some(Restore::Selected);
            }
            return;
        }
        let Some((width, height)) = saved.resolution.filter(|_| !self.view_only) else {
            saved.restore = None;
            return;
        };
        let Some(modes) = self
            .modes
            .as_ref()
            .filter(|modes| modes.monitor == saved.monitor)
        else {
            return;
        };
        saved.restore = None;
        let resolution = Resolution(width, height);
        if modes.modes.contains(&resolution)
            && self.screen_size != [u32::from(width), u32::from(height)]
        {
            handle.set_display_mode(saved.monitor, resolution);
        }
    }

    pub(super) fn current_preferences(&self) -> Option<Preferences> {
        let saved = self.remembered.as_ref()?;
        saved.key?;
        Some(Preferences {
            fps: self.goal,
            bitrate: saved.bitrate,
            quality: self.profile as u8,
            true_color: self.true_color,
            hardware_video: !matches!(self.preferred_video_mode, VideoMode::Desktop | VideoMode::Lossless),
            video_mode: session_preferences::SavedVideoMode::from_mode(self.preferred_video_mode),
            monitor: saved.monitor,
            resolution: saved.resolution,
            clipboard: self.clipboard,
            view_only: self.view_only,
            lock_after_disconnect: self.lock_after_disconnect,
            #[cfg(windows)]
            audio: self.audio,
            #[cfg(not(windows))]
            audio: false,
            overlay: self.overlay,
        })
    }

    pub(super) fn save_changed_preferences(&self, previous: Option<Preferences>) {
        let (Some(previous), Some(current)) = (previous, self.current_preferences()) else {
            return;
        };
        if current != previous {
            if let Some(key) = self.remembered.as_ref().and_then(|saved| saved.key) {
                if let Err(error) = session_preferences::save(key, current) {
                    rcremote::warn2!("Could not save remote session preferences: {error}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_preferences_are_scoped_to_the_exact_target_and_connection_kind() {
        let key = fallback_key(b"code\0", "a", "bc");
        assert_ne!(key, fallback_key(b"code\0", "ab", "c"));
        assert_ne!(key, fallback_key(b"code\0", "a", "other"));
        assert_ne!(key, fallback_key(b"organization\0", "a", "bc"));
    }

    #[test]
    fn restored_bitrate_obeys_current_organization_permissions() {
        let member = Limits::organization(None);
        let owner = Limits {
            max: rate::BITRATE_MAX_KBPS,
            unlimited: true,
        };
        assert_eq!(member.bitrate(100_000), 30_000);
        assert_eq!(member.bitrate(0), 20_000);
        assert_eq!(owner.bitrate(0), 0);
        assert_eq!(owner.bitrate(100_000), 100_000);
    }

    #[test]
    fn temporary_relay_limits_do_not_erase_the_devices_selected_bitrate() {
        let mut session = Session::new(1, "host".into());
        session.remembered = Some(Remembered::new([0; 32], None, Limits::organization(None)));
        session.restore_preferences_from(Some([1; 32]), |_| {
            Some(Preferences {
                bitrate: 100_000,
                ..Preferences::default()
            })
        });
        assert_eq!(session.requested_bitrate(), 30_000);
        assert_eq!(session.current_preferences().unwrap().bitrate, 100_000);

        session.set_bitrate(20_000);
        assert_eq!(session.current_preferences().unwrap().bitrate, 20_000);
    }

    #[test]
    fn switching_to_another_display_clears_the_previous_displays_resolution() {
        let mut saved = Remembered::new([0; 32], None, Limits::organization(None));
        saved.select_resolution(0, Resolution(1920, 1080));
        saved.select_monitor(0);
        assert_eq!(saved.resolution, Some((1920, 1080)));
        saved.select_monitor(1);
        assert_eq!(saved.resolution, None);
    }

    #[test]
    fn restores_the_verified_peers_preferences_and_keeps_live_changes_on_handover() {
        let first = [10; 32];
        let second = [20; 32];
        let mut session = Session::new(1, "host".into());
        session.remember_code(code_key("192.0.2.1:9000", "fixture"));
        let previous = Preferences {
            fps: 60,
            bitrate: 75_000,
            quality: 2,
            monitor: 1,
            resolution: Some((2560, 1440)),
            true_color: true,
            clipboard: false,
            view_only: true,
            overlay: true,
            ..Preferences::default()
        };
        assert!(session.current_preferences().is_none());
        session.restore_preferences_from(Some(first), |key| {
            assert_eq!(key, first);
            Some(previous)
        });
        assert_eq!(session.current_preferences(), Some(previous));
        session.goal = 90;
        session.preferred_video_mode = VideoMode::Desktop;
        session.restore_preferences_from(Some(first), |_| {
            panic!("a handover must retain live settings")
        });
        assert_eq!(session.current_preferences().unwrap().fps, 90);
        assert_eq!(session.current_preferences().unwrap().preferred_video_mode(), VideoMode::Desktop);
        assert!(!session.current_preferences().unwrap().hardware_video);
        session.restore_preferences_from(Some(second), |key| {
            assert_eq!(key, second);
            None
        });
        assert_eq!(session.current_preferences(), Some(Preferences::default()));
    }
}
