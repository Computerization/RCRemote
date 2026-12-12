use super::*;
use rcremote::hub::UsageSample;

fn valid(s: &UsageSample) -> bool {
    let mut parts = s.version.split('.');
    (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()))
    }) && parts.next().is_none()
        && matches!(s.platform.as_str(), "windows" | "macos" | "linux")
        && matches!(s.codec.as_str(), "h264" | "hevc" | "av1" | "h264_444" | "avc444" | "lossless" | "raw" | "delta")
        && (1..=1000).contains(&s.target_fps)
        && s.fps <= 2000
        && s.kbps <= 10_000_000
        && s.rtt_ms <= 60_000
        && s.drops <= 1_000_000
}

impl Directory {
    pub(super) fn accept_usage(&mut self, id: &str, sample: &UsageSample, now: Instant) {
        if !valid(sample)
            || !self
                .sessions
                .get(id)
                .is_some_and(|s| s.device.version == sample.version)
        {
            return;
        }
        let Some(link) = self.links.iter_mut().find(|l| {
            l.offer.id == sample.offer_id && l.state == State::Active && l.slot == l.host
        }) else {
            return;
        };
        let side = match sample.role.as_str() {
            "controller" if link.controller == id => 0,
            "host" if link.host == id => 1,
            _ => return,
        };
        let route = if matches!(link.offer.path, Path::Direct { .. }) {
            "direct"
        } else {
            "relay"
        };
        if sample.route != route
            || link.sampled[side]
                .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(8))
        {
            return;
        }
        // Never fail a valid heartbeat because of optional diagnostics.
        link.sampled[side] = Some(now);
        if let Err(e) = self.store.record_telemetry(sample) {
            crate::database_error(e);
        }
    }
}
