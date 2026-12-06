use rcremote::hub::RelayPresets;
use serde::Deserialize;
use std::collections::HashSet;

// Managed room tokens encode a bandwidth allowance in 100 kbps units.
const MAX_ROOM_KBPS: u64 = 0xfff * 100;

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
}

impl Default for AccountPolicy {
    fn default() -> Self {
        Self {
            presets_kbps: vec![30_000, 20_000, 10_000],
            vip_github_users: HashSet::new(),
        }
    }
}

impl AccountPolicy {
    pub fn presets(&self, github_id: u64, default_max_kbps: u32) -> RelayPresets {
        let vip = self.vip_github_users.contains(&github_id);
        let mut presets_kbps: Vec<_> = self
            .presets_kbps
            .iter()
            .copied()
            .filter(|rate| vip || *rate <= default_max_kbps)
            .collect();
        presets_kbps.sort_unstable_by(|a, b| b.cmp(a));
        presets_kbps.dedup();
        RelayPresets {
            presets_kbps,
            custom_max_kbps: (!vip).then_some(default_max_kbps),
            allow_unlimited: vip,
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
pub struct Scheduling {
    pub headroom_percent: u32,
    pub load_weight_ms: u32,
    pub same_region_rtt_ms: u32,
    pub same_country_rtt_ms: u32,
    pub unknown_rtt_ms: u32,
    pub allow_reduced_bitrate: bool,
    pub min_session_kbps: u32,
    pub live_bitrate_floor_kbps: u32,
    pub unlimited_share_percent: u32,
}

impl Default for Scheduling {
    fn default() -> Self {
        Self {
            headroom_percent: 20,
            load_weight_ms: 100,
            same_region_rtt_ms: 130,
            same_country_rtt_ms: 200,
            unknown_rtt_ms: 350,
            allow_reduced_bitrate: true,
            min_session_kbps: 500,
            live_bitrate_floor_kbps: 30_000,
            unlimited_share_percent: 50,
        }
    }
}

impl RelayPolicy {
    pub fn validate(&self, max_session_kbps: u32) -> Result<(), String> {
        let s = &self.scheduling;
        if s.headroom_percent > 100
            || s.load_weight_ms > 5_000
            || !(1..=s.same_country_rtt_ms).contains(&s.same_region_rtt_ms)
            || !(s.same_region_rtt_ms..=s.unknown_rtt_ms).contains(&s.same_country_rtt_ms)
            || s.unknown_rtt_ms > 5_000
            || !(500..=max_session_kbps).contains(&s.min_session_kbps)
            || u64::from(s.live_bitrate_floor_kbps) > MAX_ROOM_KBPS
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
    pub fn grant(
        &self,
        requested: Option<u32>,
        max_kbps: u32,
        budget: u64,
        used: u64,
    ) -> Option<Allocation> {
        let factor = 100 + u64::from(self.headroom_percent);
        let media_kbps =
            |wire_kbps: u64| ((wire_kbps.min(MAX_ROOM_KBPS) / 100 * 100) * 100 / factor) as u32;
        let available = media_kbps(budget.saturating_sub(used));
        let unlimited_share = || media_kbps(budget * u64::from(self.unlimited_share_percent) / 100);
        let floor = self.live_bitrate_floor_kbps.min(max_kbps);
        let desired = match requested {
            None => unlimited_share(),
            Some(kbps) if max_kbps == u32::MAX => kbps.max(unlimited_share()),
            Some(kbps) if available >= floor => kbps.max(floor),
            Some(kbps) => kbps,
        };
        let ceiling = desired.min(max_kbps).min(available);
        let initial = requested.map_or(ceiling, |kbps| kbps.min(ceiling));
        if initial < self.min_session_kbps
            || (!self.allow_reduced_bitrate && requested.is_some_and(|kbps| initial < kbps))
        {
            return None;
        }
        let reserved = (u64::from(ceiling) * factor).div_ceil(10_000) * 100;
        Some(Allocation {
            initial,
            ceiling,
            reserved: reserved as u32,
        })
    }
}

pub struct Allocation {
    pub initial: u32,
    pub ceiling: u32,
    pub reserved: u32,
}
