use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct RelayPolicy {
    pub scheduling: Scheduling,
    pub media: Option<rcremote::rate::adaptive::Policy>,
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
        {
            return Err("relay_policy.scheduling 参数超出范围".into());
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
    pub fn grant(&self, requested: u32, remaining_kbps: u64) -> Option<(u32, u32)> {
        // The relay encodes the room's cap in units of 100 kbps.
        let available = remaining_kbps / 100 * 100;
        let factor = 100 + u64::from(self.headroom_percent);
        let granted = u64::from(requested).min(available * 100 / factor) as u32;
        if granted < requested && (!self.allow_reduced_bitrate || granted < self.min_session_kbps) {
            return None;
        }
        let reserved = (u64::from(granted) * factor).div_ceil(10_000) * 100;
        Some((granted, reserved as u32))
    }
}
