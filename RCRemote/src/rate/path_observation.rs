//! Passive observations from Quinn's connection statistics.
//!
//! RTT includes forward-path, reverse-path, and endpoint delay. Sustained RTT
//! growth is a queueing proxy, and loss without that signal has an unknown cause.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use quinn::ConnectionStats;

const WINDOW_SAMPLES: usize = 7;
const MIN_SENT_PER_INTERVAL: u64 = 8;
const MIN_RTT_STEP: Duration = Duration::from_millis(1);
const RTT_STEP_DIVISOR: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathObservation {
    /// Waiting for a complete window of active traffic on the same path.
    InsufficientData,
    /// No sustained RTT rise or newly reported loss in the window.
    NoSignal,
    /// Sustained RTT rise consistent with growing queues, with or without loss.
    RisingQueue,
    /// Quinn reported packet loss without a sustained RTT rise in the window.
    LossWithoutQueueGrowth,
}

/// Observe one connection at roughly the cadence passed to [Self::new].
/// A complete window covers six consecutive active intervals.
pub struct PathObserver {
    max_sample_gap: Duration,
    samples: VecDeque<Snapshot>,
}

struct Snapshot {
    at: Instant,
    rtt: Duration,
    min_rtt: Duration,
    sent: u64,
    lost: u64,
    acks: u64,
}

impl PathObserver {
    /// Allow gaps up to three times the expected sample interval.
    pub fn new(sample_interval: Duration) -> Self {
        Self {
            max_sample_gap: sample_interval.saturating_mul(3),
            samples: VecDeque::with_capacity(WINDOW_SAMPLES),
        }
    }

    /// Start a fresh window on a known path change or a sampling pause.
    /// Quinn's packet counters may carry across path changes.
    pub fn reset(&mut self) {
        self.samples.clear();
    }

    pub fn observe(&mut self, at: Instant, stats: &ConnectionStats) -> PathObservation {
        let current = Snapshot {
            at,
            rtt: stats.path.rtt,
            min_rtt: stats.path.min_rtt,
            sent: stats.path.sent_packets,
            lost: stats.path.lost_packets,
            acks: stats.frame_rx.acks,
        };
        if current.rtt.is_zero() {
            self.reset();
            return PathObservation::InsufficientData;
        }
        if self
            .samples
            .back()
            .is_some_and(|previous| !current.follows(previous, self.max_sample_gap))
        {
            self.reset();
        }
        if self.samples.len() == WINDOW_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(current);
        if self.samples.len() < WINDOW_SAMPLES {
            return PathObservation::InsufficientData;
        }

        // Overlapping three-point medians suppress a single RTT spike. Two
        // rises distinguish sustained growth from a single step to a plateau.
        // Use the minimum RTT only to scale the threshold so a falling minimum
        // does not itself register as growth.
        let last = &self.samples[WINDOW_SAMPLES - 1];
        let min_step = MIN_RTT_STEP.max(last.min_rtt / RTT_STEP_DIVISOR);
        let middle = self.median_rtt(2);
        if middle.saturating_sub(self.median_rtt(0)) >= min_step
            && self.median_rtt(4).saturating_sub(middle) >= min_step
        {
            PathObservation::RisingQueue
        } else if last.lost > self.samples[0].lost {
            // QUIC can declare losses for packets sent in earlier intervals.
            PathObservation::LossWithoutQueueGrowth
        } else {
            PathObservation::NoSignal
        }
    }

    fn median_rtt(&self, start: usize) -> Duration {
        let mut rtts = [
            self.samples[start].rtt,
            self.samples[start + 1].rtt,
            self.samples[start + 2].rtt,
        ];
        rtts.sort_unstable();
        rtts[1]
    }
}

impl Snapshot {
    fn follows(&self, previous: &Self, max_gap: Duration) -> bool {
        self.at
            .checked_duration_since(previous.at)
            .is_some_and(|elapsed| !elapsed.is_zero() && elapsed <= max_gap)
            && self.sent.saturating_sub(previous.sent) >= MIN_SENT_PER_INTERVAL
            && self.lost >= previous.lost
            // ACK activity is a liveness proxy for the RTT estimate.
            && self.acks > previous.acks
            && self.min_rtt <= previous.min_rtt
    }
}

#[cfg(test)]
mod tests;
