//! Small, volatile queue. The authenticated Hub worker is the only consumer.
use rcremote::hub::{Phase, Report, UsageSample};
use std::{
    collections::VecDeque,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(10);
const LEASE: Duration = Duration::from_secs(15);
const LIMIT: usize = 32;
#[derive(Default)]
struct Buffer {
    policy_at: Option<Instant>,
    declined: bool,
    pending: VecDeque<Window>,
}
struct Window {
    start: Instant,
    sample: UsageSample,
    count: u32,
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
    fn live(&self, now: Instant) -> bool {
        self.policy_at
            .is_some_and(|at| now.saturating_duration_since(at) < LEASE)
    }
    fn policy(&mut self, enabled: bool, now: Instant) {
        if !enabled || !self.live(now) || self.declined {
            self.pending.clear();
        }
        self.policy_at = enabled.then_some(now);
    }
    fn push(&mut self, now: Instant, s: UsageSample) {
        if self.declined || !self.live(now) || s.offer_id.is_empty() {
            return;
        }
        if let Some(w) = self
            .pending
            .iter_mut()
            .find(|w| w.sample.offer_id == s.offer_id && w.sample.role == s.role)
        {
            let v = &mut w.sample;
            if v.codec != s.codec || v.target_fps != s.target_fps || v.route != s.route {
                *w = Window {
                    start: now,
                    sample: s,
                    count: 1,
                };
                return;
            }
            v.fps = v.fps.saturating_add(s.fps);
            v.kbps = v.kbps.saturating_add(s.kbps);
            v.drops = v.drops.saturating_add(s.drops);
            v.rtt_ms = v.rtt_ms.saturating_add(s.rtt_ms);
            w.count = w.count.saturating_add(1);
        } else if self.pending.len() < LIMIT {
            self.pending.push_back(Window {
                start: now,
                sample: s,
                count: 1,
            });
        }
    }
    fn take(&mut self, now: Instant, reports: &[Report]) -> Vec<UsageSample> {
        if self.declined || !self.live(now) {
            self.pending.clear();
            return Vec::new();
        }
        let mut out = Vec::new();
        for _ in 0..self.pending.len() {
            let Some(mut w) = self.pending.pop_front() else {
                break;
            };
            let closing = reports.iter().any(|r| {
                r.offer_id == w.sample.offer_id
                    && matches!(r.phase, Phase::Finished | Phase::Failed)
            });
            if (!closing && now.saturating_duration_since(w.start) < INTERVAL) || out.len() >= 4 {
                self.pending.push_back(w);
                continue;
            }
            for n in [&mut w.sample.fps, &mut w.sample.kbps, &mut w.sample.rtt_ms] {
                *n = n.saturating_add(w.count / 2) / w.count;
            }
            out.push(w.sample);
        }
        out
    }
}
pub(crate) fn enabled_by_org() -> bool {
    BUFFER.lock().unwrap().live(Instant::now())
}
pub(crate) fn opted_out() -> bool {
    BUFFER.lock().unwrap().declined
}
pub(crate) fn set_opted_out(value: bool) -> Result<(), String> {
    let mut b = BUFFER.lock().unwrap();
    if value {
        b.pending.clear();
        b.declined = true;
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
