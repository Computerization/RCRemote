use crate::hub::{RelayLatency, RelayStatus, RELAY_SAMPLE_MAX_AGE};
use rcremote::hub::RelayNode;
use std::time::{Duration, Instant};

const MIN_GAIN_MS: u32 = 15;
const MAX_LOAD_PERCENT: u8 = 75;
const REQUIRED_PROBES: u8 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(300);
pub(super) const SWITCH_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(PartialEq, Eq)]
pub(super) struct Target {
    pub id: String,
    address: String,
}

impl Target {
    pub fn matches(&self, node: &RelayNode) -> bool {
        self.id == node.id && self.address == node.address
    }
}

struct Evidence {
    target: Target,
    count: u8,
    measured_at: Instant,
}

#[derive(Default)]
pub(super) struct Selection {
    evidence: Option<Evidence>,
    last_attempt: Option<Instant>,
}

fn fresh_probe(status: &RelayStatus, now: Instant) -> Option<(u32, Instant)> {
    let at = status.measured_at?;
    if now.checked_duration_since(at)? > RELAY_SAMPLE_MAX_AGE {
        return None;
    }
    let RelayLatency::Measured(rtt) = status.latency else { return None };
    Some((rtt, at))
}

pub(super) fn eligible(
    now: Instant,
    nodes: &[RelayStatus],
    current: &RelayNode,
    actual_rtt: u32,
    candidate: &RelayStatus,
) -> Option<(u32, Instant)> {
    if candidate.node.id == current.id || !candidate.load.online || !candidate.load.accepting
        || candidate.load.percent > MAX_LOAD_PERCENT
    {
        return None;
    }
    let current = nodes.iter().find(|node| {
        node.node.id == current.id && node.node.address == current.address
    })?;
    let (current_probe, _) = fresh_probe(current, now)?;
    let (candidate_probe, at) = fresh_probe(candidate, now)?;
    // The live ping includes the remote leg. Also require a like-for-like
    // probe advantage between the two relays.
    [actual_rtt, current_probe].into_iter().all(|baseline| {
        baseline.saturating_sub(candidate_probe) >= MIN_GAIN_MS
            && u64::from(candidate_probe) * 4 <= u64::from(baseline) * 3
    }).then_some((candidate_probe, at))
}

impl Selection {
    pub fn reset(&mut self) {
        self.evidence = None;
    }

    pub fn observe(
        &mut self,
        now: Instant,
        nodes: &[RelayStatus],
        current: &RelayNode,
        actual_rtt: u32,
    ) -> Option<Target> {
        if self.last_attempt.is_some_and(|at| now.saturating_duration_since(at) < RETRY_DELAY) {
            return None;
        }
        let best = nodes.iter().filter_map(|node| {
            eligible(now, nodes, current, actual_rtt, node)
                .map(|(rtt, measured_at)| (node, rtt, measured_at))
        }).min_by(|(a, a_rtt, _), (b, b_rtt, _)| {
            (a_rtt, a.load.percent, &a.node.id).cmp(&(b_rtt, b.load.percent, &b.node.id))
        });
        let Some((node, _, measured_at)) = best else {
            self.reset();
            return None;
        };
        if let Some(evidence) = &mut self.evidence {
            if evidence.target.matches(&node.node) {
                // Load updates can republish the same probe. Equal RTTs from
                // distinct measurements count; duplicate timestamps do not.
                if measured_at <= evidence.measured_at {
                    return None;
                }
                if measured_at.duration_since(evidence.measured_at) <= RELAY_SAMPLE_MAX_AGE {
                    evidence.count += 1;
                    evidence.measured_at = measured_at;
                    if evidence.count == REQUIRED_PROBES {
                        self.last_attempt = Some(now);
                        return self.evidence.take().map(|evidence| evidence.target);
                    }
                    return None;
                }
            }
        }
        self.evidence = Some(Evidence {
            target: Target { id: node.node.id.clone(), address: node.node.address.clone() },
            count: 1,
            measured_at,
        });
        None
    }
}
