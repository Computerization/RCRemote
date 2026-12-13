//! Small, volatile queue. The authenticated Hub worker is the only consumer.
use rcremote::hub::{CodecDiagnostic, Phase, Report, UsageSample};
use std::{
    collections::VecDeque,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(10);
const UPLOAD_GAP: Duration = Duration::from_secs(8);
const LEASE: Duration = Duration::from_secs(15);
const MAX_WINDOW_AGE: Duration = Duration::from_secs(20);
const LIMIT: usize = 32;
#[derive(Default)]
struct Buffer {
    policy_at: Option<Instant>,
    declined: bool,
    pending: VecDeque<Window>,
    sent: VecDeque<(Instant, String, String)>,
    closed: VecDeque<(Instant, String)>,
    codec_fallbacks: super::codec::Checks,
}
struct Window {
    start: Instant,
    sample: UsageSample,
    count: u64,
    fps_sum: u64,
    kbps_sum: u64,
    rtt_sum: u64,
    sealed: bool,
}
fn marker() -> std::path::PathBuf {
    crate::paths::data_root().join("decline-diagnostics")
}
static BUFFER: LazyLock<Mutex<Buffer>> = LazyLock::new(|| {
    Mutex::new(Buffer {
        declined: marker().try_exists().unwrap_or(true),
        ..Default::default()
    })
});
impl Buffer {
    fn clear(&mut self) {
        self.pending.clear();
        self.sent.clear();
        self.closed.clear();
        self.codec_fallbacks.clear();
    }

    fn live(&self, now: Instant) -> bool {
        self.policy_at
            .is_some_and(|at| now.saturating_duration_since(at) < LEASE)
    }
    fn policy(&mut self, enabled: bool, now: Instant) {
        if !enabled || !self.live(now) || self.declined {
            self.clear();
        }
        self.policy_at = enabled.then_some(now);
    }
    fn push(&mut self, now: Instant, s: UsageSample) {
        if self.declined || !self.live(now) || s.offer_id.is_empty() {
            return;
        }
        if self
            .closed
            .iter()
            .any(|(at, offer)| *offer == s.offer_id && now.saturating_duration_since(*at) < LEASE)
        {
            return;
        }
        self.pending
            .retain(|w| now.saturating_duration_since(w.start) < MAX_WINDOW_AGE);
        if let Some(w) = self
            .pending
            .iter_mut()
            .rev()
            .find(|w| w.sample.offer_id == s.offer_id && w.sample.role == s.role)
        {
            let v = &mut w.sample;
            if !w.sealed
                && now.saturating_duration_since(w.start) < INTERVAL
                && v.codec == s.codec
                && v.target_fps == s.target_fps
                && v.route == s.route
            {
                w.fps_sum += u64::from(s.fps);
                w.kbps_sum += u64::from(s.kbps);
                w.rtt_sum += u64::from(s.rtt_ms);
                v.drops = v.drops.saturating_add(s.drops);
                w.count += 1;
                return;
            }
            w.sealed = true;
        }
        if self.pending.len() < LIMIT {
            self.pending.push_back(Window {
                start: now,
                fps_sum: u64::from(s.fps),
                kbps_sum: u64::from(s.kbps),
                rtt_sum: u64::from(s.rtt_ms),
                sample: s,
                count: 1,
                sealed: false,
            });
        }
    }
    fn take(&mut self, now: Instant, reports: &[Report]) -> Vec<UsageSample> {
        if self.declined || !self.live(now) {
            self.clear();
            return Vec::new();
        }
        self.closed
            .retain(|(at, _)| now.saturating_duration_since(*at) < LEASE);
        for report in reports
            .iter()
            .filter(|r| matches!(r.phase, Phase::Finished | Phase::Failed))
        {
            if !self
                .closed
                .iter()
                .any(|(_, offer)| *offer == report.offer_id)
            {
                if self.closed.len() == LIMIT {
                    self.closed.pop_front();
                }
                self.closed.push_back((now, report.offer_id.clone()));
            }
        }
        self.pending
            .retain(|w| now.saturating_duration_since(w.start) < MAX_WINDOW_AGE);
        self.sent
            .retain(|(at, _, _)| now.saturating_duration_since(*at) < UPLOAD_GAP);
        let mut out = Vec::new();
        for _ in 0..self.pending.len() {
            let Some(mut w) = self.pending.pop_front() else {
                break;
            };
            let closing = reports.iter().any(|r| {
                r.offer_id == w.sample.offer_id
                    && matches!(r.phase, Phase::Finished | Phase::Failed)
            });
            // The Hub processes usage before retiring the offer in this heartbeat.
            // Only the latest window per role can represent the end of the session.
            if closing
                && self.pending.iter().any(|later| {
                    later.sample.offer_id == w.sample.offer_id && later.sample.role == w.sample.role
                })
            {
                continue;
            }
            w.sealed |= closing || now.saturating_duration_since(w.start) >= INTERVAL;
            // The Hub accepts at most one sample per offer and role every eight seconds.
            let cooling_down = self
                .sent
                .iter()
                .any(|(_, offer, role)| *offer == w.sample.offer_id && *role == w.sample.role);
            if !w.sealed || out.len() >= 4 || cooling_down {
                if !closing {
                    self.pending.push_back(w);
                }
                continue;
            }
            w.sample.fps = ((w.fps_sum + w.count / 2) / w.count) as u32;
            w.sample.kbps = ((w.kbps_sum + w.count / 2) / w.count) as u32;
            w.sample.rtt_ms = ((w.rtt_sum + w.count / 2) / w.count) as u32;
            if !closing {
                self.sent
                    .push_back((now, w.sample.offer_id.clone(), w.sample.role.clone()));
            }
            out.push(w.sample);
        }
        self.sent.retain(|(_, offer, _)| {
            !reports
                .iter()
                .any(|r| r.offer_id == *offer && matches!(r.phase, Phase::Finished | Phase::Failed))
        });
        out
    }
}
pub(crate) fn enabled_by_org() -> bool {
    BUFFER.lock().unwrap().live(Instant::now())
}
pub(crate) fn opted_out() -> bool {
    BUFFER.lock().unwrap().declined
}
pub(crate) fn codec_snapshot() -> Vec<CodecDiagnostic> {
    let buffer = BUFFER.lock().unwrap();
    if buffer.declined || !buffer.live(Instant::now()) {
        return Vec::new();
    }
    super::codec::snapshot(&buffer.codec_fallbacks)
}
pub(super) fn record_codec_fallback(check: CodecDiagnostic) {
    let mut buffer = BUFFER.lock().unwrap();
    if !buffer.declined && buffer.live(Instant::now()) {
        buffer.codec_fallbacks.insert((check.codec, check.stage), check);
    }
}
pub(crate) fn set_opted_out(value: bool) -> Result<(), String> {
    let mut b = BUFFER.lock().unwrap();
    if value {
        b.clear();
        b.declined = true;
        super::logs::policy(false);
        std::fs::write(marker(), b"1").map_err(|e| e.to_string())?;
    } else {
        match std::fs::remove_file(marker()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => b.declined = false,
        }
    }
    Ok(())
}
pub(crate) fn policy(enabled: bool) {
    BUFFER.lock().unwrap().policy(enabled, Instant::now());
}
pub(crate) fn take_usage(reports: &[Report]) -> Vec<UsageSample> {
    BUFFER.lock().unwrap().take(Instant::now(), reports)
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_usage(
    offer_id: &str,
    role: &'static str,
    route: &'static str,
    codec: &'static str,
    target_fps: u32,
    fps: u32,
    rtt_ms: u32,
    kbps: u32,
    drops: u32,
) {
    let Ok(mut b) = BUFFER.try_lock() else { return };
    let now = Instant::now();
    if !b.live(now) || b.declined {
        return;
    }
    b.push(
        now,
        UsageSample {
            offer_id: offer_id.into(),
            platform: std::env::consts::OS.into(),
            version: rcremote::VERSION_STR.into(),
            role: role.into(),
            route: route.into(),
            codec: codec.into(),
            target_fps,
            fps,
            rtt_ms,
            kbps,
            drops,
        },
    );
}
#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> UsageSample {
        UsageSample {
            offer_id: "a".into(),
            version: "1.8.38".into(),
            platform: "windows".into(),
            role: "controller".into(),
            route: "relay".into(),
            codec: "h264".into(),
            target_fps: 60,
            fps: 55,
            rtt_ms: 20,
            kbps: 2000,
            drops: 1,
        }
    }
    #[test]
    fn terminal_heartbeat_takes_only_the_latest_eligible_window() {
        let mut b = Buffer::default();
        let n = Instant::now();
        b.policy(true, n);
        b.push(n, sample());
        b.push(
            n,
            UsageSample {
                codec: "delta".into(),
                ..sample()
            },
        );
        assert_eq!(b.take(n, &[]).len(), 1);
        b.push(
            n,
            UsageSample {
                role: "host".into(),
                ..sample()
            },
        );
        b.push(
            n,
            UsageSample {
                role: "host".into(),
                target_fps: 30,
                ..sample()
            },
        );
        let closing = [Report {
            offer_id: "a".into(),
            phase: Phase::Finished,
            public_key: None,
        }];
        let out = b.take(n, &closing);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].role.as_str(), out[0].target_fps), ("host", 30));
        assert!(b.pending.is_empty());
        assert!(b.sent.is_empty());
        b.push(n + Duration::from_secs(1), sample());
        assert!(b.pending.is_empty());
        b.policy(false, n);
        assert!(b.closed.is_empty());
    }

    #[test]
    fn expired_windows_and_revoked_upload_history_are_cleared() {
        let mut b = Buffer::default();
        let n = Instant::now();
        b.policy(true, n);
        b.push(n, sample());
        b.policy(true, n + INTERVAL);
        assert!(b.take(n + MAX_WINDOW_AGE, &[]).is_empty());
        assert!(b.pending.is_empty());

        let n = n + MAX_WINDOW_AGE;
        b.policy(true, n);
        b.push(n, sample());
        b.push(
            n,
            UsageSample {
                codec: "delta".into(),
                ..sample()
            },
        );
        assert_eq!(b.take(n, &[]).len(), 1);
        assert_eq!((b.pending.len(), b.sent.len()), (1, 1));
        b.policy(false, n);
        b.policy(true, n);
        assert!(b.pending.is_empty());
        assert!(b.sent.is_empty());
        assert!(b.take(n, &[]).is_empty());
    }

    #[test]
    fn configuration_changes_preserve_each_windows_rates() {
        let mut b = Buffer::default();
        let n = Instant::now();
        b.policy(true, n);
        b.push(n, sample());
        b.push(
            n,
            UsageSample {
                fps: 59,
                kbps: 3000,
                ..sample()
            },
        );
        b.push(
            n,
            UsageSample {
                codec: "delta".into(),
                target_fps: 30,
                fps: 27,
                kbps: 700,
                ..sample()
            },
        );
        let first = b.take(n + INTERVAL, &[]);
        assert_eq!(first.len(), 1);
        assert_eq!(
            (first[0].codec.as_str(), first[0].fps, first[0].kbps),
            ("h264", 57, 2500)
        );
        b.policy(true, n + INTERVAL);
        assert!(b
            .take(n + INTERVAL + UPLOAD_GAP - Duration::from_millis(1), &[])
            .is_empty());
        let second = b.take(n + INTERVAL + UPLOAD_GAP, &[]);
        assert_eq!(second.len(), 1);
        assert_eq!(
            (
                second[0].codec.as_str(),
                second[0].target_fps,
                second[0].fps,
                second[0].kbps
            ),
            ("delta", 30, 27, 700)
        );
    }

    #[test]
    fn delayed_poll_keeps_samples_after_the_boundary_in_a_new_window() {
        let mut b = Buffer::default();
        let n = Instant::now();
        b.policy(true, n);
        b.push(n, sample());
        b.push(
            n + INTERVAL,
            UsageSample {
                fps: 0,
                kbps: 0,
                ..sample()
            },
        );
        let first = b.take(n + INTERVAL + Duration::from_secs(2), &[]);
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].fps, first[0].kbps), (55, 2000));
        b.policy(true, n + INTERVAL + Duration::from_secs(2));
        let second = b.take(n + INTERVAL * 2, &[]);
        assert_eq!(second.len(), 1);
        assert_eq!((second[0].fps, second[0].kbps), (0, 0));
    }

    #[test]
    fn averaging_does_not_saturate_at_the_payload_field_width() {
        let mut b = Buffer::default();
        let n = Instant::now();
        b.policy(true, n);
        for _ in 0..2 {
            b.push(
                n,
                UsageSample {
                    kbps: u32::MAX,
                    ..sample()
                },
            );
        }
        assert_eq!(b.take(n + INTERVAL, &[])[0].kbps, u32::MAX);
    }

    #[test]
    fn gates_aggregation_and_expiry() {
        let mut b = Buffer::default();
        let n = Instant::now();
        b.push(n, sample());
        assert!(b.pending.is_empty());
        b.policy(true, n);
        b.push(n, sample());
        b.push(
            n,
            UsageSample {
                fps: 59,
                ..sample()
            },
        );
        assert!(b.take(n, &[]).is_empty());
        let s = b.take(n + INTERVAL, &[]).pop().unwrap();
        assert_eq!((s.fps, s.drops), (57, 2));
        b.push(n, sample());
        assert!(b.take(n + LEASE, &[]).is_empty());
        let n = n + INTERVAL + UPLOAD_GAP;
        b.push(n, sample());
        b.policy(false, n);
        b.policy(true, n);
        assert!(b.pending.is_empty());
        b.push(n, sample());
        assert_eq!(
            b.take(
                n,
                &[Report {
                    offer_id: "a".into(),
                    phase: Phase::Finished,
                    public_key: None
                }]
            )
            .len(),
            1
        );
        b.declined = true;
        b.push(n, sample());
        assert!(b.pending.is_empty());
    }
}
