use crate::directory::{Directory, Node};
use rcremote::quic::relay::probe_managed_timed;
use rcremote::udp_relay::ForwardMetrics;
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const UDP_TIMEOUT: Duration = Duration::from_secs(2);
const CHECK_TIMEOUT: Duration = Duration::from_secs(3);
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
const STALE_AFTER: Duration = Duration::from_secs(15);
const WINDOW: Duration = Duration::from_secs(60);
const MAX_SAMPLES: usize = 16;

pub(crate) fn start(directory: &Arc<Mutex<Directory>>) {
    let targets: Vec<_> = directory
        .lock()
        .unwrap()
        .nodes
        .iter()
        .map(Target::new)
        .collect();
    for target in targets {
        tokio::spawn(monitor(directory.clone(), target));
    }
}

async fn monitor(directory: Arc<Mutex<Directory>>, target: Target) {
    while directory
        .lock()
        .unwrap()
        .nodes
        .iter()
        .any(|node| target.matches(node))
    {
        let (address, key) = (target.address.clone(), target.key.clone());
        let mut check = tokio::task::spawn_blocking(move || {
            probe_managed_timed(&address, &key, UDP_TIMEOUT).ok()
        });
        let result = tokio::time::timeout(CHECK_TIMEOUT, &mut check).await;
        let timed_out = result.is_err();
        let current = directory
            .lock()
            .unwrap()
            .record_relay_probe(&target, result.ok().and_then(Result::ok).flatten());
        if !current {
            break;
        }
        if timed_out {
            // Blocking DNS can outlast the check timeout. Never overlap checks for this node.
            let _ = check.await;
        }
        tokio::time::sleep(CHECK_INTERVAL).await;
    }
}

pub(crate) struct Target {
    pub(crate) id: String,
    address: String,
    key: String,
}

impl Target {
    pub(crate) fn new(node: &Node) -> Self {
        Self {
            id: node.config.public.id.clone(),
            address: address(node).into(),
            key: node.root_key.clone(),
        }
    }

    pub(crate) fn matches(&self, node: &Node) -> bool {
        self.id == node.config.public.id
            && self.address == address(node)
            && self.key == node.root_key
    }
}

pub(crate) fn address(node: &Node) -> &str {
    node.config
        .probe_address
        .as_deref()
        .unwrap_or(&node.config.public.address)
}

#[derive(Clone, Copy)]
pub(crate) struct ProbeTime {
    at: Instant,
    unix_seconds: u64,
}

impl ProbeTime {
    pub(crate) fn at(at: Instant) -> Self {
        let age = at.elapsed();
        let unix_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_sub(age)
            .as_secs();
        Self { at, unix_seconds }
    }

    fn age(self, now: Instant) -> Duration {
        now.saturating_duration_since(self.at)
    }
}

struct Sample {
    time: ProbeTime,
    rtt: Option<Duration>,
}

// Score current pressure, not throughput or lifetime counters: a busy relay
// with no backlog or loss can still be the best route.
#[derive(Clone, Copy, Serialize)]
pub(crate) struct ForwardQuality {
    pps: u32,
    queue_us: u32,
    cpu_pct: u32,
    drops_ppm: u32,
    kernel_drops: u64,
    send_errors: u64,
    limited: u64,
    pub(crate) penalty_ms: u64,
}

impl From<ForwardMetrics> for ForwardQuality {
    fn from(m: ForwardMetrics) -> Self {
        // Millisecond equivalents: queue delay, 10 ms per 0.1% loss,
        // and 2 ms per CPU point above 80%. Bound each independently.
        let queue = (m.queue_us / 1_000).min(100);
        let loss = (m.drops_ppm / 100).min(200);
        let cpu = m.cpu_pct.saturating_sub(80).min(20) * 2;
        Self {
            pps: m.pps,
            queue_us: m.queue_us,
            cpu_pct: m.cpu_pct,
            drops_ppm: m.drops_ppm,
            kernel_drops: m.kernel_drops,
            send_errors: m.send_errors,
            limited: m.limited,
            penalty_ms: u64::from(queue + loss + cpu),
        }
    }
}

#[derive(Default)]
pub(crate) struct ProbeHistory {
    latest_metrics: Option<ForwardQuality>,
    samples: VecDeque<Sample>,
    last_response: Option<ProbeTime>,
}

impl ProbeHistory {
    pub(crate) fn record(
        &mut self,
        time: ProbeTime,
        rtt: Option<Duration>,
        metrics: Option<ForwardMetrics>,
    ) {
        self.latest_metrics = metrics.map(ForwardQuality::from);
        if rtt.is_some() {
            self.last_response = Some(time);
        }
        if self.samples.len() == MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(Sample { time, rtt });
    }

    pub(crate) fn metrics(&self, now: Instant) -> Option<ForwardQuality> {
        let latest = self.samples.back()?;
        self.latest_metrics
            .filter(|_| latest.rtt.is_some() && latest.time.age(now) < STALE_AFTER)
    }

    pub(crate) fn status<'a>(&self, address: &'a str, now: Instant) -> ProbeStatus<'a> {
        let latest = self.samples.back();
        let state = match latest {
            None => ProbeState::Checking,
            Some(sample) if sample.time.age(now) >= STALE_AFTER => ProbeState::Stale,
            Some(sample) if sample.rtt.is_some() => ProbeState::Online,
            Some(_) => ProbeState::Offline,
        };
        ProbeStatus {
            address,
            state,
            metrics: self.metrics(now),
            rtt_ms: latest
                .filter(|_| state == ProbeState::Online)
                .and_then(|sample| sample.rtt)
                .map(milliseconds),
            last_checked_at: latest.map(|sample| sample.time.unix_seconds),
            last_checked_age_ms: latest.map(|sample| sample.time.age(now).as_millis() as u64),
            last_response_at: self.last_response.map(|time| time.unix_seconds),
            last_response_age_ms: self
                .last_response
                .map(|time| time.age(now).as_millis() as u64),
            stale_after_ms: STALE_AFTER.as_millis() as u64,
            window: self.window(now),
        }
    }

    fn window(&self, now: Instant) -> ProbeWindow {
        let mut attempts = 0;
        let mut responses = 0;
        let mut sum = 0.0;
        let mut min: Option<f64> = None;
        let mut previous: Option<f64> = None;
        let mut variation = 0.0;
        let mut pairs = 0;
        for sample in self
            .samples
            .iter()
            .filter(|sample| sample.time.age(now) < WINDOW)
        {
            attempts += 1;
            let rtt = sample.rtt.map(milliseconds);
            if let Some(ms) = rtt {
                responses += 1;
                sum += ms;
                min = Some(min.map_or(ms, |value| value.min(ms)));
                if let Some(prior_ms) = previous {
                    variation += (ms - prior_ms).abs();
                    pairs += 1;
                }
            }
            previous = rtt;
        }
        ProbeWindow {
            seconds: WINDOW.as_secs(),
            attempts,
            responses,
            failure_percent: (attempts > 0)
                .then(|| 100.0 * (attempts - responses) as f64 / attempts as f64),
            min_rtt_ms: min,
            avg_rtt_ms: (responses > 0).then(|| sum / responses as f64),
            jitter_ms: (pairs > 0).then(|| variation / pairs as f64),
        }
    }
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProbeState {
    Checking,
    Online,
    Offline,
    Stale,
}

#[derive(Serialize)]
pub(crate) struct ProbeStatus<'a> {
    address: &'a str,
    pub(crate) state: ProbeState,
    metrics: Option<ForwardQuality>,
    rtt_ms: Option<f64>,
    last_checked_at: Option<u64>,
    last_checked_age_ms: Option<u64>,
    last_response_at: Option<u64>,
    last_response_age_ms: Option<u64>,
    stale_after_ms: u64,
    window: ProbeWindow,
}

#[derive(Serialize)]
struct ProbeWindow {
    seconds: u64,
    attempts: usize,
    responses: usize,
    // An attempt includes address fallback and retries, so this is not packet loss.
    failure_percent: Option<f64>,
    min_rtt_ms: Option<f64>,
    avg_rtt_ms: Option<f64>,
    // Mean absolute RTT change between consecutive successful checks.
    jitter_ms: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_is_bounded_and_cumulative_counters_are_diagnostic_only() {
        let traffic = ForwardMetrics {
            pps: u32::MAX,
            kernel_drops: u64::MAX,
            send_errors: u64::MAX,
            limited: u64::MAX,
            cpu_pct: 80,
            ..Default::default()
        };
        assert_eq!(ForwardQuality::from(traffic).penalty_ms, 0);
        let extreme = ForwardMetrics {
            queue_us: u32::MAX,
            cpu_pct: u32::MAX,
            drops_ppm: u32::MAX,
            ..traffic
        };
        assert_eq!(ForwardQuality::from(extreme).penalty_ms, 340);
    }

    #[test]
    fn window_expires_and_failures_do_not_update_last_response() {
        let start = Instant::now();
        let mut history = ProbeHistory::default();
        let stamp = |seconds| ProbeTime {
            at: start + Duration::from_secs(seconds),
            unix_seconds: 100 + seconds,
        };
        for (seconds, rtt) in [
            (0, Some(8)),
            (5, Some(12)),
            (10, None),
            (15, Some(40)),
            (20, None),
        ] {
            history.record(stamp(seconds), rtt.map(Duration::from_millis), None);
        }

        let status = history.status("relay", stamp(25).at);
        assert!(status.state == ProbeState::Offline);
        assert_eq!(status.rtt_ms, None);
        assert_eq!(status.last_checked_at, Some(120));
        assert_eq!(status.last_checked_age_ms, Some(5_000));
        assert_eq!(status.last_response_at, Some(115));
        assert_eq!(status.last_response_age_ms, Some(10_000));
        assert_eq!(status.window.attempts, 5);
        assert_eq!(status.window.responses, 3);
        assert_eq!(status.window.failure_percent, Some(40.0));
        assert_eq!(status.window.min_rtt_ms, Some(8.0));
        assert_eq!(status.window.avg_rtt_ms, Some(20.0));
        assert_eq!(status.window.jitter_ms, Some(4.0));

        let status = history.status("relay", stamp(65).at);
        assert!(status.state == ProbeState::Stale);
        assert_eq!(status.window.attempts, 3);
        assert_eq!(status.window.avg_rtt_ms, Some(40.0));
        assert_eq!(status.window.jitter_ms, None);

        let status = history.status("relay", stamp(80).at);
        assert_eq!(status.window.attempts, 0);
        assert_eq!(status.window.failure_percent, None);
        assert_eq!(status.window.avg_rtt_ms, None);
        assert_eq!(status.last_response_at, Some(115));
    }
}
