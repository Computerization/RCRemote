use crate::telemetry::HostTimings;
use std::time::{Duration, Instant};

const LIGHTER_HOST_FPS: u32 = 30;

#[derive(Default)]
pub(super) struct AutomaticVideo {
    constrained: bool,
    pressure_windows: u8,
    recovery_windows: u8,
    controller_pressure: Option<Instant>,
    decode_sample: Option<(u32, u64)>,
}

impl AutomaticVideo {
    pub(super) fn target(&self, requested: u32) -> u32 {
        if self.constrained { requested.min(LIGHTER_HOST_FPS) } else { requested }
    }

    pub(super) fn record_controller_pressure(&mut self, observed: Option<Instant>) {
        if observed > self.controller_pressure {
            self.controller_pressure = observed;
        }
    }

    pub(super) fn record_decode(&mut self, received: u32, decode_us: Option<u64>) {
        if let Some(us) = decode_us.filter(|_| received != 0) {
            self.decode_sample = Some((received, us));
        }
    }

    pub(super) fn controller_ready(&self, now: Instant) -> bool {
        self.decode_sample.is_some_and(|(fps, us)| us <= 1_000_000 / u64::from(fps.max(24)) / 3)
            && self.controller_pressure.is_none_or(|pressure| now.saturating_duration_since(pressure) >= Duration::from_secs(10))
    }

    pub(super) fn steady_low_rate_candidate(&self) -> bool {
        self.decode_sample.is_some_and(|(fps, _)| (15..=41).contains(&fps))
    }

    /// Reduce work at the host only after sustained encoder pressure, and only
    /// when the controller can compensate with interpolation. Transport limiting
    /// already has its own policy. The user-requested frame rate remains a ceiling.
    pub(super) fn observe_host(&mut self, requested: u32, timings: HostTimings, can_interpolate: bool, limited: bool) -> bool {
        let previous = self.constrained;
        let source_hz = timings.display_hz.and_then(|hz| u32::try_from(hz).ok());
        let intended = source_hz.map_or(requested, |hz| requested.min(hz));
        if intended <= LIGHTER_HOST_FPS || !can_interpolate || limited {
            self.constrained = false;
            self.pressure_windows = 0;
            self.recovery_windows = 0;
        } else if let Some(encode) = timings.encode_us {
            let interval = 1_000_000 / u64::from(intended);
            if self.constrained {
                self.recovery_windows = if encode <= interval / 2 { self.recovery_windows + 1 } else { 0 };
                if self.recovery_windows >= 5 {
                    self.constrained = false;
                    self.recovery_windows = 0;
                }
            } else {
                self.pressure_windows = if encode >= interval * 3 / 4 { self.pressure_windows + 1 } else { 0 };
                if self.pressure_windows >= 3 {
                    self.constrained = true;
                    self.pressure_windows = 0;
                }
            }
        }
        previous != self.constrained
    }
}

#[test]
fn switches_only_after_sustained_pressure_with_a_capable_controller() {
    let mut policy = AutomaticVideo::default();
    let slow = HostTimings { encode_us: Some(15_000), display_hz: Some(60), ..Default::default() };
    let fast = HostTimings { encode_us: Some(5_000), ..slow };
    let low_refresh = HostTimings { display_hz: Some(17), ..slow };
    for _ in 0..6 {
        assert!(!policy.observe_host(60, slow, false, false));
        assert!(!policy.observe_host(60, slow, true, true));
        assert!(!policy.observe_host(60, low_refresh, true, false));
    }
    assert!(!policy.observe_host(60, slow, true, false));
    assert!(!policy.observe_host(60, slow, true, false));
    assert!(policy.observe_host(60, slow, true, false));
    assert_eq!(policy.target(60), 30);
    assert_eq!(policy.target(24), 24);
    for _ in 0..4 {
        assert!(!policy.observe_host(60, fast, true, false));
    }
    assert!(policy.observe_host(60, fast, true, false));
    assert_eq!(policy.target(60), 60);
}

#[test]
fn lets_a_busy_controller_recover_before_trying_effects_again() {
    let mut policy = AutomaticVideo::default();
    let now = Instant::now();
    policy.record_decode(60, Some(15_000));
    assert!(!policy.controller_ready(now));
    policy.record_decode(30, Some(200));
    policy.record_decode(0, None);
    assert!(policy.controller_ready(now));
    assert!(policy.steady_low_rate_candidate());
    policy.record_controller_pressure(Some(now));
    policy.record_controller_pressure(None);
    assert!(!policy.controller_ready(now + Duration::from_secs(9)));
    assert!(policy.controller_ready(now + Duration::from_secs(10)));
}
