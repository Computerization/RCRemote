//! Session diagnostics and the optional host timing extension to Stat.

use rcremote::proto::Reader;
#[cfg(any(windows, test))]
use rcremote::proto::Writer;
use std::fmt;
use std::time::Duration;

const HOST_TIMINGS_VERSION: u8 = 1;
// Microsecond bucket bounds concentrate resolution around a frame interval.
const TIMING_BUCKET_US: [u64; 32] = [
    50, 100, 200, 300, 500, 750, 1_000, 1_500, 2_000, 3_000, 4_000, 5_000, 6_000,
    8_000, 10_000, 12_000, 14_000, 16_000, 17_000, 20_000, 25_000, 33_000, 40_000,
    50_000, 66_000, 100_000, 150_000, 200_000, 350_000, 500_000, 750_000, 1_000_000,
];

/// Average stage durations in microseconds from the latest host stream window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostTimings {
    pub capture_us: Option<u64>,
    pub encode_us: Option<u64>,
    pub enqueue_us: Option<u64>,
    pub confirm_us: Option<u64>,
}

impl HostTimings {
    // Stat extension v1: version, presence mask, then present u64 values in field order.
    #[cfg(any(windows, test))]
    pub(crate) fn write_stat_tail(self, w: &mut Writer) {
        let values = [self.capture_us, self.encode_us, self.enqueue_us, self.confirm_us];
        let mut present = 0;
        for (index, value) in values.iter().enumerate() {
            present |= u8::from(value.is_some()) << index;
        }
        if present != 0 {
            w.u8(HOST_TIMINGS_VERSION).u8(present);
            for us in values.into_iter().flatten() {
                w.u64(us);
            }
        }
    }

    pub(crate) fn read_stat_tail(r: &mut Reader<'_>) -> Option<Self> {
        if r.remaining() < 2 || r.u8().ok()? != HOST_TIMINGS_VERSION {
            return None;
        }
        let present = r.u8().ok()?;
        let mut values = [None; 4];
        for (index, value) in values.iter_mut().enumerate() {
            if present & (1 << index) != 0 {
                *value = Some(r.u64().ok()?);
            }
        }
        let [capture_us, encode_us, enqueue_us, confirm_us] = values;
        Some(Self { capture_us, encode_us, enqueue_us, confirm_us })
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
}
