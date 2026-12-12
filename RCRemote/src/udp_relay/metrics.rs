use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForwardMetrics {
    /// Received datagrams/sec and peak queue delay over recent one-second buckets.
    pub pps: u32,
    pub queue_us: u32,
    /// Linux process CPU (100 per busy core), zero when unavailable.
    pub cpu_pct: u32,
    /// Kernel drops and failed sends per million forwarding opportunities.
    pub drops_ppm: u32,
    /// Lifetime totals, including intentional throttling separately.
    pub kernel_drops: u64,
    pub send_errors: u64,
    pub limited: u64,
}

const WINDOW: usize = 5;
#[derive(Default, Clone, Copy)]
struct Bucket {
    second: u64,
    received: u64,
    sent: u64,
    lost: u64,
    queue_us: u64,
}

pub(super) struct Counters {
    start: Instant,
    last: Instant,
    buckets: [Bucket; WINDOW],
    last_kernel: u64,
    cpu_at: Instant,
    cpu_time: Option<Duration>,
    totals: ForwardMetrics,
}

impl Default for Counters {
    fn default() -> Self {
        let start = Instant::now();
        Self {
            start,
            last: start,
            buckets: [Bucket::default(); WINDOW],
            last_kernel: 0,
            cpu_at: start,
            cpu_time: process_cpu(),
            totals: ForwardMetrics::default(),
        }
    }
}

impl Counters {
    /// Batch deltas except for the cumulative socket drop counter.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record(
        &mut self,
        received: usize,
        sent: usize,
        errors: usize,
        limited: usize,
        kernel_drops_total: u64,
        queue_us_max: u64,
        now: Instant,
    ) {
        self.last = now.max(self.last);
        let second = self.last.duration_since(self.start).as_secs();
        let bucket = &mut self.buckets[(second % WINDOW as u64) as usize];
        if bucket.second != second {
            *bucket = Bucket {
                second,
                ..Bucket::default()
            };
        }
        // A replacement socket can restart its drop counter at zero.
        let kernel = kernel_drops_total
            .checked_sub(self.last_kernel)
            .unwrap_or(kernel_drops_total);
        self.last_kernel = kernel_drops_total;
        self.totals.kernel_drops = self.totals.kernel_drops.saturating_add(kernel);
        self.totals.send_errors = self.totals.send_errors.saturating_add(errors as u64);
        self.totals.limited = self.totals.limited.saturating_add(limited as u64);
        bucket.received = bucket.received.saturating_add(received as u64);
        bucket.sent = bucket.sent.saturating_add(sent as u64);
        bucket.lost = bucket
            .lost
            .saturating_add(kernel)
            .saturating_add(errors as u64);
        bucket.queue_us = bucket.queue_us.max(queue_us_max);

        let elapsed = self.last.duration_since(self.cpu_at);
        if elapsed >= Duration::from_secs(1) {
            let cpu = process_cpu();
            self.totals.cpu_pct = cpu.zip(self.cpu_time).map_or(0, |(end, start)| {
                (100.0 * end.saturating_sub(start).as_secs_f64() / elapsed.as_secs_f64()).round()
                    as u32
            });
            self.cpu_at = self.last;
            self.cpu_time = cpu;
        }
    }

    pub(super) fn snapshot(&self) -> ForwardMetrics {
        self.snapshot_at(Instant::now().max(self.last))
    }

    fn snapshot_at(&self, now: Instant) -> ForwardMetrics {
        let elapsed = now.duration_since(self.start);
        let first = (elapsed.as_secs() + 1).saturating_sub(WINDOW as u64);
        let mut result = self.totals;
        let (mut received, mut sent, mut lost) = (0u128, 0u128, 0u128);
        for bucket in &self.buckets {
            if bucket.second >= first {
                received += bucket.received as u128;
                sent += bucket.sent as u128;
                lost += bucket.lost as u128;
                result.queue_us = result
                    .queue_us
                    .max(bucket.queue_us.min(u32::MAX as u64) as u32);
            }
        }
        // Avoid projecting a startup burst over a subsecond interval.
        let seconds = (elapsed - Duration::from_secs(first))
            .as_secs_f64()
            .max(1.0);
        result.pps = (received as f64 / seconds).round() as u32;
        result.drops_ppm = (lost * 1_000_000 / (sent + lost).max(1)) as u32;
        if now.duration_since(self.cpu_at).as_secs() >= WINDOW as u64 {
            result.cpu_pct = 0;
        }
        result
    }
}

#[cfg(target_os = "linux")]
fn process_cpu() -> Option<Duration> {
    let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime initializes the supplied timespec on success.
    let ts = unsafe {
        if libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, ts.as_mut_ptr()) != 0 {
            return None;
        }
        ts.assume_init()
    };
    Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}
#[cfg(not(target_os = "linux"))]
fn process_cpu() -> Option<Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recent_traffic_expires_but_totals_survive_idle() {
        let mut c = Counters::default();
        let t = c.start;
        assert_eq!(c.snapshot(), ForwardMetrics::default());
        c.record(70, 60, 2, 8, 3, 900, t);
        c.record(35, 35, 0, 0, 3, 40, t + Duration::from_secs(1));
        let m = c.snapshot_at(t + Duration::from_secs(1));
        assert_eq!((m.pps, m.queue_us, m.drops_ppm), (105, 900, 50_000));
        let m = c.snapshot_at(t + Duration::from_secs(5));
        assert_eq!((m.pps, m.queue_us, m.drops_ppm), (9, 40, 0));
        assert_eq!(
            c.snapshot_at(t + Duration::from_secs(6)),
            ForwardMetrics {
                kernel_drops: 3,
                send_errors: 2,
                limited: 8,
                ..ForwardMetrics::default()
            }
        );
    }
    #[test]
    fn reset_and_bucket_reuse_do_not_replay_old_losses() {
        let mut c = Counters::default();
        let t = c.start;
        c.record(10, 0, 10, 0, 100, u64::MAX, t);
        assert_eq!(c.snapshot_at(t).queue_us, u32::MAX);
        let later = t + Duration::from_secs(10);
        c.record(9, 9, 0, 0, 1, 7, later);
        let m = c.snapshot_at(later);
        assert_eq!((m.kernel_drops, m.queue_us, m.drops_ppm), (101, 7, 100_000));
    }
}
