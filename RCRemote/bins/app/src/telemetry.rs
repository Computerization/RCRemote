//! Local session diagnostics. Timings show average and maximum milliseconds.

use std::fmt;
use std::time::Duration;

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
