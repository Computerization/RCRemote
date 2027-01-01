use crate::telemetry::HostTimings;
use std::time::Instant;
#[cfg(test)]
use std::time::Duration;

#[repr(C)]
#[derive(Default)]
struct Load {
    constrained: bool,
    pressure_windows: u8,
    recovery_windows: u8,
}

unsafe extern "C" {
    fn rcr_video_target_v1(load: &Load, requested: u32) -> u32;
    fn rcr_controller_ready_v1(fps: u32, decode_us: u64, quiet_ms: u64) -> bool;
    fn rcr_motion_candidate_v1(fps: u32) -> bool;
    fn rcr_video_observe_v1(load: &mut Load, intended: u32, available: bool, sampled: bool, encode: u64) -> bool;
}

#[derive(Default)]
pub(super) struct AutomaticVideo {
    load: Load,
    controller_pressure: Option<Instant>,
    decode_sample: Option<(u32, u64)>,
}

impl AutomaticVideo {
    pub(super) fn target(&self, requested: u32) -> u32 {
        unsafe { rcr_video_target_v1(&self.load, requested) }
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
        let Some((fps, us)) = self.decode_sample else { return false };
        let quiet_ms = self.controller_pressure.map_or(u64::MAX, |last| {
            now.saturating_duration_since(last).as_millis().try_into().unwrap_or(u64::MAX)
        });
        unsafe { rcr_controller_ready_v1(fps, us, quiet_ms) }
    }

    pub(super) fn steady_low_rate_candidate(&self) -> bool {
        self.decode_sample.is_some_and(|(fps, _)| unsafe { rcr_motion_candidate_v1(fps) })
    }

    pub(super) fn observe_host(&mut self, requested: u32, timings: HostTimings, can_interpolate: bool, limited: bool) -> bool {
        let source_hz = timings.display_hz.and_then(|hz| u32::try_from(hz).ok());
        let intended = source_hz.map_or(requested, |hz| requested.min(hz));
        // The core only borrows the state for this call and never retains a pointer.
        unsafe {
            rcr_video_observe_v1(&mut self.load, intended, can_interpolate && !limited,
                timings.encode_us.is_some(), timings.encode_us.unwrap_or_default())
        }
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
