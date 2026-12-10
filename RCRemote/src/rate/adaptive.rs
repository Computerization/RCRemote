//! Sender-side quality policy shared by the desktop host and the organization hub.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Profile {
    #[default]
    Balanced = 0,
    DataSaver = 1,
    Sharp = 2,
}

impl Profile {
    pub fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Balanced),
            1 => Some(Self::DataSaver),
            2 => Some(Self::Sharp),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "hub",
    derive(serde::Deserialize, serde::Serialize),
    serde(default)
)]
pub struct Stage {
    /// Fall through to the next stage when a configured cap is lower.
    pub min_kbps: u32,
    /// Zero preserves the requested value.
    pub max_edge: u16,
    pub max_fps: u32,
    pub standard_color: bool,
    /// Zero keeps the fast tile codec and the automatic full-frame zlib level.
    pub tile_zlib_level: u32,
    pub full_zlib_level: u32,
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "hub",
    derive(serde::Deserialize, serde::Serialize),
    serde(default)
)]
pub struct Policy {
    pub enabled: bool,
    pub sample_ms: u64,
    pub downgrade_percent: u32,
    pub recover_percent: u32,
    pub recover_windows: u32,
    pub max_frame_age_ms: u64,
    pub keyframe_deadline_ms: u64,
    pub dense_tiles_percent: u32,
    /// Prefer smaller tiles for localized changes. Zero keeps the base grid.
    pub sparse_tile_size: u16,
    /// Limit a relayed desktop delta burst to this much bitrate. Zero sends complete deltas.
    pub delta_burst_ms: u16,
    pub balanced: Vec<Stage>,
    pub data_saver: Vec<Stage>,
    pub sharp: Vec<Stage>,
}

impl Default for Policy {
    fn default() -> Self {
        fn stage(min_kbps: u32, max_edge: u16, max_fps: u32, standard_color: bool) -> Stage {
            Stage {
                min_kbps,
                max_edge,
                max_fps,
                standard_color,
                ..Stage::default()
            }
        }
        Self {
            enabled: true,
            sample_ms: 2_000,
            downgrade_percent: 30,
            recover_percent: 8,
            recover_windows: 5,
            max_frame_age_ms: 180,
            keyframe_deadline_ms: 4_000,
            dense_tiles_percent: 50,
            sparse_tile_size: 32,
            delta_burst_ms: 48,
            balanced: vec![
                stage(8_000, 0, 0, false),
                stage(4_000, 1920, 30, false),
                stage(1_500, 1280, 24, true),
                stage(0, 854, 15, true),
            ],
            data_saver: vec![
                stage(6_000, 1920, 0, true),
                stage(2_500, 1280, 0, true),
                Stage {
                    tile_zlib_level: 1,
                    ..stage(1_000, 960, 30, true)
                },
                Stage {
                    tile_zlib_level: 1,
                    full_zlib_level: 2,
                    ..stage(0, 640, 20, true)
                },
            ],
            sharp: vec![
                stage(8_000, 0, 0, false),
                stage(4_000, 0, 30, false),
                stage(1_500, 0, 20, false),
                stage(0, 0, 12, false),
            ],
        }
    }
}

impl Policy {
    fn stages(&self, profile: Profile) -> &[Stage] {
        match profile {
            Profile::Balanced => &self.balanced,
            Profile::DataSaver => &self.data_saver,
            Profile::Sharp => &self.sharp,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !(250..=10_000).contains(&self.sample_ms)
            || self.downgrade_percent > 100
            || self.recover_percent >= self.downgrade_percent
            || !(1..=60).contains(&self.recover_windows)
            || !(30..=5_000).contains(&self.max_frame_age_ms)
            || !(self.max_frame_age_ms..=15_000).contains(&self.keyframe_deadline_ms)
            || !(1..=100).contains(&self.dense_tiles_percent)
            || !matches!(self.sparse_tile_size, 0 | 16 | 32)
            || (self.delta_burst_ms != 0 && !(16..=250).contains(&self.delta_burst_ms))
        {
            return Err("invalid media sample, pressure, freshness or tile threshold");
        }
        for stages in [&self.balanced, &self.data_saver, &self.sharp] {
            if !(1..=12).contains(&stages.len())
                || stages.last().is_none_or(|stage| stage.min_kbps != 0)
                || stages
                    .windows(2)
                    .any(|pair| pair[0].min_kbps <= pair[1].min_kbps)
                || stages.iter().any(|stage| {
                    stage.max_fps > 240
                        || (stage.max_edge != 0 && !(320..=16_384).contains(&stage.max_edge))
                        || stage.tile_zlib_level > 9
                        || stage.full_zlib_level > 9
                })
            {
                return Err("invalid media ladder: use descending min_kbps ending at zero");
            }
        }
        Ok(())
    }
}

/// The configured cap chooses the initial rung. Sustained wait/write pressure
/// steps down; multiple healthy windows with actual frames allow a recovery.
#[derive(Default)]
pub struct Adaptation {
    settings: Option<(Profile, u32)>,
    rung: usize,
    floor: usize,
    healthy: u32,
}

impl Adaptation {
    pub fn configure(&mut self, policy: &Policy, profile: Option<Profile>, kbps: u32) {
        let settings = profile
            .filter(|_| policy.enabled)
            .map(|profile| (profile, kbps));
        if self.settings != settings {
            self.settings = settings;
            self.healthy = 0;
            self.floor = settings
                .and_then(|(profile, kbps)| {
                    policy
                        .stages(profile)
                        .iter()
                        .position(|stage| kbps == 0 || kbps >= stage.min_kbps)
                })
                .unwrap_or(0);
            self.rung = self.floor;
        }
    }

    pub fn observe(&mut self, policy: &Policy, pressure_percent: u32, sent_frames: u64) {
        let Some((profile, _)) = self.settings else {
            return;
        };
        if pressure_percent >= policy.downgrade_percent {
            let last = policy.stages(profile).len().saturating_sub(1);
            self.rung = (self.rung + 1).min(last);
            self.healthy = 0;
        } else if sent_frames == 0 || pressure_percent > policy.recover_percent {
            self.healthy = 0;
        } else if self.rung > self.floor {
            self.healthy += 1;
            if self.healthy >= policy.recover_windows {
                self.rung -= 1;
                self.healthy = 0;
            }
        }
    }

    /// The stage selected by the configured bitrate before pressure adaptation.
    pub fn configured_stage(&self, policy: &Policy) -> Stage {
        self.stage_at(policy, self.floor)
    }

    pub fn stage(&self, policy: &Policy) -> Stage {
        self.stage_at(policy, self.rung)
    }

    fn stage_at(&self, policy: &Policy, rung: usize) -> Stage {
        self.settings
            .and_then(|(profile, _)| policy.stages(profile).get(rung).copied())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_down_under_pressure_and_recovers_only_after_active_windows() {
        let policy = Policy {
            recover_windows: 2,
            ..Policy::default()
        };
        assert!(policy.validate().is_ok());
        let mut adaptive = Adaptation::default();
        adaptive.configure(&policy, Some(Profile::Balanced), 2_000);
        assert_eq!(adaptive.stage(&policy).max_edge, 1280);
        adaptive.observe(&policy, 50, 0);
        assert_eq!(adaptive.stage(&policy).max_edge, 854);
        adaptive.observe(&policy, 0, 2);
        adaptive.observe(&policy, 0, 0);
        adaptive.observe(&policy, 0, 2);
        assert_eq!(adaptive.stage(&policy).max_edge, 854);
        adaptive.observe(&policy, 0, 2);
        adaptive.observe(&policy, 0, 2);
        assert_eq!(adaptive.stage(&policy).max_edge, 1280);
        adaptive.configure(&policy, Some(Profile::Sharp), 2_000);
        assert_eq!(adaptive.stage(&policy).max_edge, 0);
        adaptive.configure(&policy, None, 500);
        assert_eq!(adaptive.stage(&policy), Stage::default());
    }
}
