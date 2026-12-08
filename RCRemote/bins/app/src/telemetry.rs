//! Session diagnostics and the optional host timing extension to Stat.

use rcremote::proto::Reader;
#[cfg(any(windows, test))]
use rcremote::proto::Writer;
use std::fmt;
use std::time::Duration;

const HOST_TIMINGS_VERSION: u8 = 1;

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
}

impl Timing {
    pub fn record(&mut self, duration: Duration) {
        self.count += 1;
        self.total += duration;
        self.max = self.max.max(duration);
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn average_us(&self) -> Option<u64> {
        let average = self.total.as_micros().checked_div(u128::from(self.count))?;
        Some(u64::try_from(average).unwrap_or(u64::MAX))
    }

    #[cfg(windows)]
    pub fn total(&self) -> Duration {
        self.total
    }
}

impl fmt::Display for Timing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.count == 0 {
            return f.write_str("-");
        }
        write!(
            f,
            "{:.2}/{:.2}",
            self.total.as_secs_f64() * 1000.0 / self.count as f64,
            self.max.as_secs_f64() * 1000.0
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
}
