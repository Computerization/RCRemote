//! Session diagnostics and the optional host timing extension to Stat.

mod usage;
pub(crate) mod codec;
pub(crate) mod logs;
pub fn install_log_capture() {
    logs::install();
}
pub(crate) use usage::{codec_snapshot, enabled_by_org, opted_out, policy, record_usage, set_opted_out, take_usage};
use rcremote::proto::Reader;
#[cfg(any(windows, test))]
use rcremote::proto::Writer;
use std::fmt;
use std::time::{Duration, Instant};

const HOST_TIMINGS_VERSION: u8 = 1;
// Microsecond bucket bounds concentrate resolution around a frame interval.
const TIMING_BUCKET_US: [u64; 32] = [
    50, 100, 200, 300, 500, 750, 1_000, 1_500, 2_000, 3_000, 4_000, 5_000, 6_000,
    8_000, 10_000, 12_000, 14_000, 16_000, 17_000, 20_000, 25_000, 33_000, 40_000,
    50_000, 66_000, 100_000, 150_000, 200_000, 350_000, 500_000, 750_000, 1_000_000,
];

/// Stage durations and source cadence from the latest host stream window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostTimings {
    pub capture_us: Option<u64>,
    pub encode_us: Option<u64>,
    pub enqueue_us: Option<u64>,
    pub confirm_us: Option<u64>,
    pub capture_fps_tenths: Option<u64>,
    pub display_hz: Option<u64>,
}

impl HostTimings {
    // Stat extension v1: version, presence mask, then present u64 values in field order.
    // Older controllers read only the first four fields and ignore the appended values.
    #[cfg(any(windows, test))]
    pub(crate) fn write_stat_tail(self, w: &mut Writer) {
        let values = [self.capture_us, self.encode_us, self.enqueue_us, self.confirm_us,
            self.capture_fps_tenths, self.display_hz];
        let mut present = 0;
        for (index, value) in values.iter().enumerate() {
            present |= u8::from(value.is_some()) << index;
        }
        if present != 0 {
            w.u8(HOST_TIMINGS_VERSION).u8(present);
            for value in values.into_iter().flatten() {
                w.u64(value);
            }
        }
    }

    pub(crate) fn read_stat_tail(r: &mut Reader<'_>) -> Option<Self> {
        if r.remaining() < 2 || r.u8().ok()? != HOST_TIMINGS_VERSION {
            return None;
        }
        let present = r.u8().ok()?;
        let mut values = [None; 6];
        for (index, value) in values.iter_mut().enumerate() {
            if present & (1 << index) != 0 {
                *value = Some(r.u64().ok()?);
            }
        }
        let [capture_us, encode_us, enqueue_us, confirm_us, capture_fps_tenths, display_hz] = values;
        Some(Self { capture_us, encode_us, enqueue_us, confirm_us, capture_fps_tenths, display_hz })
    }
}

#[derive(Default)]
pub struct Timing {
    count: u64,
    total: Duration,
    max: Duration,
    buckets: [u64; TIMING_BUCKET_US.len()],
}

impl Timing {
    pub fn record(&mut self, duration: Duration) {
        self.count += 1;
        self.total += duration;
        self.max = self.max.max(duration);
        let us = duration.as_micros();
        let index = TIMING_BUCKET_US.partition_point(|&bound| u128::from(bound) < us);
        if let Some(bucket) = self.buckets.get_mut(index) {
            *bucket += 1;
        }
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn average_us(&self) -> Option<u64> {
        let average = self.total.as_micros().checked_div(u128::from(self.count))?;
        Some(u64::try_from(average).unwrap_or(u64::MAX))
    }

    /// Approximate percentiles, using a fixed histogram and the true maximum.
    pub fn tails(&self) -> String {
        match (self.percentile(90), self.percentile(99)) {
            (Some(p90), Some(p99)) => format!("{:.2}/{:.2}", millis(p90), millis(p99)),
            _ => "-".into(),
        }
    }

    fn percentile(&self, percent: u64) -> Option<Duration> {
        if self.count == 0 {
            return None;
        }
        let rank = self.count.saturating_mul(percent).div_ceil(100);
        let mut seen = 0;
        for (&count, bound) in self.buckets.iter().zip(TIMING_BUCKET_US) {
            seen += count;
            if seen >= rank {
                return Some(Duration::from_micros(bound).min(self.max));
            }
        }
        Some(self.max)
    }

    #[cfg(windows)]
    pub fn total(&self) -> Duration {
        self.total
    }
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

impl fmt::Display for Timing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.count == 0 {
            return f.write_str("-");
        }
        write!(
            f,
            "{:.2}/{:.2}",
            millis(self.total) / self.count as f64,
            millis(self.max)
        )
    }
}

/// Rate-limits stall snapshots for one local stream. Keep one across timing windows.
pub struct StallDetector {
    cooldown: Duration,
    last_report_at: Option<Instant>,
    suppressed_stalls: u64,
}

impl StallDetector {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            last_report_at: None,
            suppressed_stalls: 0,
        }
    }

    /// Observe consecutive local completions in time order while frames are expected.
    /// The caller chooses the gap budget and skips gaps spanning startup, idle, or pauses.
    pub fn observe_gap(
        &mut self,
        previous: Instant,
        now: Instant,
        budget: Duration,
    ) -> Option<StallEvent> {
        let gap = now.checked_duration_since(previous)?;
        if gap <= budget {
            return None;
        }
        if let Some(last) = self.last_report_at {
            if now.checked_duration_since(last)? < self.cooldown {
                self.suppressed_stalls = self.suppressed_stalls.saturating_add(1);
                return None;
            }
        }
        self.last_report_at = Some(now);
        Some(StallEvent {
            gap,
            budget,
            suppressed_stalls: std::mem::take(&mut self.suppressed_stalls),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StallEvent {
    pub gap: Duration,
    pub budget: Duration,
    /// Above-budget gaps suppressed by the cooldown since the last report.
    pub suppressed_stalls: u64,
}

pub struct StallStage<'a> {
    pub name: &'static str,
    /// Duration of this stage for the affected frame, measured on the same endpoint.
    pub elapsed: Option<Duration>,
    /// Optional aggregate for this stage from the caller's reporting window.
    pub window: Option<&'a Timing>,
}

impl StallEvent {
    /// Format evidence for this gap using local monotonic durations and optional RTT.
    /// Stage times can overlap. Window p99 uses the existing histogram, with the
    /// window maximum as the estimate when the rank falls in the overflow bucket.
    pub fn snapshot<'a>(
        self,
        stages: &'a [StallStage<'a>],
        rtt: Option<Duration>,
    ) -> impl fmt::Display + 'a {
        fmt::from_fn(move |f| {
            write!(
                f,
                "stall gap_ms={:.3} budget_ms={:.3} suppressed_stalls={} rtt_ms={}",
                millis(self.gap),
                millis(self.budget),
                self.suppressed_stalls,
                optional_ms(rtt),
            )?;
            for stage in stages {
                write!(f, " {}(event_ms={}", stage.name, optional_ms(stage.elapsed))?;
                if let Some(window) = stage.window {
                    write!(
                        f,
                        " window_samples={} window_p99_est_ms={}",
                        window.count(),
                        optional_ms(window.percentile(99)),
                    )?;
                }
                f.write_str(")")?;
            }
            Ok(())
        })
    }
}

fn optional_ms(duration: Option<Duration>) -> impl fmt::Display {
    fmt::from_fn(move |f| match duration {
        Some(duration) => write!(f, "{:.3}", millis(duration)),
        None => f.write_str("-"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn average_us_distinguishes_empty_and_submicrosecond_samples() {
        let mut timing = Timing::default();
        assert_eq!(timing.average_us(), None);
        timing.record(Duration::from_nanos(500));
        assert_eq!(timing.average_us(), Some(0));
        timing.record(Duration::from_nanos(3500));
        assert_eq!(timing.average_us(), Some(2));
    }

    #[test]
    fn tails_show_slow_frames_without_moving_the_common_case() {
        let mut timing = Timing::default();
        assert_eq!(timing.tails().to_string(), "-");
        for _ in 0..98 {
            timing.record(Duration::from_millis(16));
        }
        timing.record(Duration::from_millis(41));
        timing.record(Duration::from_millis(1200));
        assert_eq!(timing.tails().to_string(), "16.00/50.00");
        assert_eq!(timing.percentile(100), Some(Duration::from_millis(1200)));
    }

    #[test]
    fn stall_requires_an_above_budget_monotonic_gap() {
        let start = Instant::now();
        let budget = Duration::from_millis(40);
        let mut detector = StallDetector::new(Duration::from_secs(1));
        assert_eq!(detector.observe_gap(start, start + budget, budget), None);
        assert_eq!(detector.observe_gap(start + budget, start, budget), None);

        let gap = budget + Duration::from_millis(1);
        assert_eq!(
            detector.observe_gap(start, start + gap, budget),
            Some(StallEvent { gap, budget, suppressed_stalls: 0 }),
        );
    }

    #[test]
    fn stall_cooldown_counts_only_suppressed_stalls() {
        let start = Instant::now();
        let budget = Duration::from_millis(40);
        let gap = Duration::from_millis(80);
        let cooldown = Duration::from_millis(300);
        let mut detector = StallDetector::new(cooldown);
        let first = start + gap;
        let second = first + gap;
        let on_time = second + budget;
        let third = on_time + gap;
        let next_report = first + cooldown;

        let event = detector.observe_gap(start, first, budget).unwrap();
        assert_eq!(event.suppressed_stalls, 0);
        assert_eq!(detector.observe_gap(first, second, budget), None);
        assert_eq!(detector.observe_gap(second, on_time, budget), None);
        assert_eq!(detector.observe_gap(on_time, third, budget), None);

        let previous = next_report - gap;
        assert_eq!(detector.observe_gap(third, previous, budget), None);
        let event = detector.observe_gap(previous, next_report, budget).unwrap();
        assert_eq!(event.suppressed_stalls, 2);

        let later = next_report + cooldown;
        let event = detector.observe_gap(later - gap, later, budget).unwrap();
        assert_eq!(event.suppressed_stalls, 0);
    }

    #[test]
    fn snapshot_labels_event_measurements_and_window_p99_separately() {
        let mut window = Timing::default();
        for _ in 0..98 {
            window.record(Duration::from_millis(16));
        }
        window.record(Duration::from_millis(41));
        window.record(Duration::from_millis(90));
        let empty = Timing::default();
        let event = StallEvent {
            gap: Duration::from_millis(120),
            budget: Duration::from_millis(50),
            suppressed_stalls: 3,
        };
        let stages = [
            StallStage {
                name: "encode",
                elapsed: Some(Duration::from_millis(90)),
                window: Some(&window),
            },
            StallStage {
                name: "confirm",
                elapsed: None,
                window: Some(&empty),
            },
            StallStage {
                name: "enqueue",
                elapsed: Some(Duration::ZERO),
                window: None,
            },
        ];
        assert_eq!(
            event.snapshot(&stages, Some(Duration::from_millis(22))).to_string(),
            "stall gap_ms=120.000 budget_ms=50.000 suppressed_stalls=3 rtt_ms=22.000 \
             encode(event_ms=90.000 window_samples=100 window_p99_est_ms=50.000) \
             confirm(event_ms=- window_samples=0 window_p99_est_ms=-) enqueue(event_ms=0.000)",
        );
        assert_eq!(
            event.snapshot(&[], None).to_string(),
            "stall gap_ms=120.000 budget_ms=50.000 suppressed_stalls=3 rtt_ms=-",
        );
    }
}
