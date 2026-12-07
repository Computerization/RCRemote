use rcremote::hub::RelayPresets;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

// Managed room tokens encode a bandwidth allowance in 100 kbps units.
const MAX_ROOM_KBPS: u64 = 0xfff * 100;
const MEMBER_MAX_KBPS: u32 = 30_000;
const VIP_MAX_KBPS: u32 = 100_000;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct RelayPolicy {
    pub scheduling: Scheduling,
    pub media: Option<rcremote::rate::adaptive::Policy>,
    pub accounts: AccountPolicy,
}

#[derive(Deserialize)]
#[serde(default)]
pub struct AccountPolicy {
    pub presets_kbps: Vec<u32>,
    pub vip_github_users: HashSet<u64>,
    pub owner_github_user: Option<u64>,
}

#[derive(Serialize)]
pub(crate) struct AdminPolicy {
    admission_percent: u32,
    headroom_percent: u32,
    member_max_kbps: u32,
    vip_max_kbps: u32,
    owner_github_user: Option<String>,
    vip_github_users: Vec<String>,
}

impl Default for AccountPolicy {
    fn default() -> Self {
        Self {
            presets_kbps: vec![100_000, 30_000, 20_000, 10_000],
            vip_github_users: HashSet::new(),
            owner_github_user: None,
        }
    }
}

impl RelayPolicy {
    pub(crate) fn admin_policy(&self, configured_member_max: u32) -> AdminPolicy {
        let owner = self.accounts.owner_github_user;
        let mut vip_github_users: Vec<_> = self
            .accounts
            .vip_github_users
            .iter()
            .copied()
            .filter(|user| Some(*user) != owner)
            .collect();
        vip_github_users.sort_unstable();
        AdminPolicy {
            admission_percent: self.scheduling.admission_percent,
            headroom_percent: self.scheduling.headroom_percent,
            member_max_kbps: configured_member_max.min(MEMBER_MAX_KBPS),
            vip_max_kbps: VIP_MAX_KBPS,
            owner_github_user: owner.map(|id| id.to_string()),
            vip_github_users: vip_github_users.into_iter().map(|id| id.to_string()).collect(),
        }
    }

    pub fn presets(&self, github_id: u64, configured_member_max: u32) -> RelayPresets {
        let owner = self.accounts.owner_github_user == Some(github_id);
        let max_kbps = if owner {
            self.scheduling.media_kbps(MAX_ROOM_KBPS)
        } else if self.accounts.vip_github_users.contains(&github_id) {
            VIP_MAX_KBPS
        } else {
            configured_member_max.min(MEMBER_MAX_KBPS)
        };
        let mut presets_kbps: Vec<_> = self
            .accounts
            .presets_kbps
            .iter()
            .copied()
            .filter(|rate| *rate <= max_kbps)
            .collect();
        presets_kbps.sort_unstable_by(|a, b| b.cmp(a));
        presets_kbps.dedup();
        RelayPresets {
            presets_kbps,
            custom_max_kbps: Some(max_kbps),
            allow_unlimited: owner,
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
pub struct Scheduling {
    pub admission_percent: u32,
    pub headroom_percent: u32,
    pub load_weight_ms: u32,
    pub same_region_rtt_ms: u32,
    pub same_country_rtt_ms: u32,
    pub unknown_rtt_ms: u32,
    pub allow_reduced_bitrate: bool,
    pub min_session_kbps: u32,
    pub unlimited_share_percent: u32,
}

impl Default for Scheduling {
    fn default() -> Self {
        Self {
            admission_percent: 95,
            headroom_percent: 20,
            load_weight_ms: 100,
            same_region_rtt_ms: 130,
            same_country_rtt_ms: 200,
            unknown_rtt_ms: 350,
            allow_reduced_bitrate: false,
            min_session_kbps: 500,
            unlimited_share_percent: 50,
        }
    }
}

impl RelayPolicy {
    pub fn validate(&self, max_session_kbps: u32) -> Result<(), String> {
        let s = &self.scheduling;
        if !(1..=100).contains(&s.admission_percent)
            || s.headroom_percent > 100
            || s.load_weight_ms > 5_000
            || !(1..=s.same_country_rtt_ms).contains(&s.same_region_rtt_ms)
            || !(s.same_region_rtt_ms..=s.unknown_rtt_ms).contains(&s.same_country_rtt_ms)
            || s.unknown_rtt_ms > 5_000
            || !(500..=max_session_kbps.min(MEMBER_MAX_KBPS)).contains(&s.min_session_kbps)
            || !(1..=100).contains(&s.unlimited_share_percent)
        {
            return Err("relay_policy.scheduling 参数超出范围".into());
        }
        if self.accounts.presets_kbps.len() > 12
            || self
                .accounts
                .presets_kbps
                .iter()
                .any(|rate| !(10_000..=MAX_ROOM_KBPS).contains(&u64::from(*rate)))
            || self.accounts.vip_github_users.contains(&0)
            || self.accounts.owner_github_user == Some(0)
        {
            return Err("relay_policy.accounts 参数超出范围".into());
        }
        if let Some(policy) = &self.media {
            policy
                .validate()
                .map_err(|error| format!("relay_policy.media / {error}"))?;
        }
        Ok(())
    }
}

impl Scheduling {
    pub fn admission_limit_kbps(&self, bandwidth_kbps: u64) -> u64 {
        bandwidth_kbps * u64::from(self.admission_percent) / 100
    }

    fn wire_kbps(&self, media_kbps: u32) -> u64 {
        let factor = 100 + u64::from(self.headroom_percent);
        (u64::from(media_kbps) * factor).div_ceil(10_000) * 100
    }

    fn media_kbps(&self, wire_kbps: u64) -> u32 {
        let factor = 100 + u64::from(self.headroom_percent);
        let token_kbps = wire_kbps.min(MAX_ROOM_KBPS) / 100 * 100;
        (token_kbps * 100 / factor) as u32
    }

    pub fn has_bandwidth(&self, available_kbps: u64) -> bool {
        available_kbps >= self.wire_kbps(self.min_session_kbps)
    }

    pub fn grant(
        &self,
        requested: Option<u32>,
        max_kbps: u32,
        bandwidth_kbps: u64,
        available_kbps: u64,
    ) -> Result<Allocation, GrantFailure> {
        let desired = requested.unwrap_or_else(|| {
            self.media_kbps(bandwidth_kbps * u64::from(self.unlimited_share_percent) / 100)
        });
        if desired < self.min_session_kbps {
            return Err(GrantFailure::BelowMinimum {
                desired_kbps: desired,
                min_kbps: self.min_session_kbps,
            });
        }
        let available_media_kbps = self.media_kbps(available_kbps);
        let media_kbps = desired.min(max_kbps).min(available_media_kbps);
        let required_media_kbps = if self.allow_reduced_bitrate {
            self.min_session_kbps
        } else {
            self.min_session_kbps.max(requested.unwrap_or(0))
        };
        if media_kbps < required_media_kbps {
            let required_kbps = self.wire_kbps(required_media_kbps);
            return Err(if required_kbps > MAX_ROOM_KBPS {
                GrantFailure::RoomBitrateLimit {
                    requested_kbps: required_media_kbps,
                    max_kbps: self.media_kbps(MAX_ROOM_KBPS),
                }
            } else {
                GrantFailure::InsufficientBandwidth {
                    required_kbps,
                    available_kbps,
                    available_media_kbps,
                }
            });
        }
        Ok(Allocation {
            media_kbps,
            reserved_kbps: self.wire_kbps(media_kbps) as u32,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub enum GrantFailure {
    BelowMinimum {
        desired_kbps: u32,
        min_kbps: u32,
    },
    RoomBitrateLimit {
        requested_kbps: u32,
        max_kbps: u32,
    },
    InsufficientBandwidth {
        required_kbps: u64,
        available_kbps: u64,
        available_media_kbps: u32,
    },
}

pub struct Allocation {
    pub media_kbps: u32,
    pub reserved_kbps: u32,
}
