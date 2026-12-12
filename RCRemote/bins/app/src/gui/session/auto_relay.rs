use crate::hub::{RelayLatency, RelayStatus, RELAY_SAMPLE_MAX_AGE};
use rcremote::{
    hub::{Path, RelayNode},
    transport::TransportKind,
};
use std::time::{Duration, Instant};

const MIN_GAIN_MS: u32 = 15;
const MAX_LOAD_PERCENT: u8 = 75;
const REQUIRED_PROBES: u8 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(300);
const RELAY_SWITCH_TIMEOUT: Duration = Duration::from_secs(25);
const DIRECT_SWITCH_TIMEOUT: Duration = Duration::from_secs(45);
pub(super) const DIRECT_DEGRADED_RTT_MS: u32 = 140;
pub(super) const DIRECT_DEGRADED_FOR: Duration = Duration::from_secs(12);
const RETURN_TO_DIRECT_AFTER: Duration = Duration::from_secs(60);
pub(super) const LIVE_SAMPLE_MAX_AGE: Duration = Duration::from_secs(5);

pub(super) enum CandidateRoute {
    BetterRelay(Target),
    DirectFallback(Target),
    ReturnDirect,
}

impl CandidateRoute {
    pub fn timeout(&self) -> Duration {
        match self {
            Self::ReturnDirect => DIRECT_SWITCH_TIMEOUT,
            _ => RELAY_SWITCH_TIMEOUT,
        }
    }

    pub fn matches_offer(&self, path: &Path) -> bool {
        match (self, path) {
            (
                Self::BetterRelay(target) | Self::DirectFallback(target),
                Path::Relay { relay, .. },
            ) => target.matches(relay),
            (Self::ReturnDirect, Path::Direct { .. }) => true,
            _ => false,
        }
    }

    pub fn matches_transport(&self, route: TransportKind) -> bool {
        match self {
            Self::ReturnDirect => matches!(route, TransportKind::Direct | TransportKind::UdpPunch),
            _ => route == TransportKind::Relay,
        }
    }

    pub fn accepts_live_rtt(&self, candidate: u32, current: Option<u32>) -> bool {
        match self {
            Self::BetterRelay(_) => true,
            Self::DirectFallback(_) => {
                current.map_or(candidate <= 100, |rtt| has_advantage(rtt, candidate))
            }
            Self::ReturnDirect => {
                current.is_some_and(|rtt| candidate <= 100 && candidate <= rtt.saturating_add(5))
            }
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Target {
    pub id: String,
    address: String,
}

impl Target {
    fn from_node(node: &RelayNode) -> Self {
        Self {
            id: node.id.clone(),
            address: node.address.clone(),
        }
    }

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
    let RelayLatency::Measured(rtt) = status.latency else {
        return None;
    };
    Some((rtt, at))
}

fn has_advantage(current: u32, candidate: u32) -> bool {
    current.saturating_sub(candidate) >= MIN_GAIN_MS
        && u64::from(candidate) * 4 <= u64::from(current) * 3
}

fn healthy(status: &RelayStatus) -> bool {
    status.load.online && status.load.accepting && status.load.percent <= MAX_LOAD_PERCENT
}

pub(super) fn fallback_rtt(now: Instant, current: Option<u32>, node: &RelayStatus) -> Option<u32> {
    let (probe, _) = fresh_probe(node, now)?;
    (healthy(node) && current.map_or(probe <= 100, |rtt| has_advantage(rtt, probe)))
        .then_some(probe)
}

pub(super) fn eligible(
    now: Instant,
    nodes: &[RelayStatus],
    current: &RelayNode,
    actual_rtt: u32,
    candidate: &RelayStatus,
) -> Option<(u32, Instant)> {
    if candidate.node.id == current.id || !healthy(candidate) {
        return None;
    }
    let current = nodes
        .iter()
        .find(|node| node.node.id == current.id && node.node.address == current.address)?;
    let (current_probe, _) = fresh_probe(current, now)?;
    let (candidate_probe, at) = fresh_probe(candidate, now)?;
    // The live ping includes the remote leg. Also require a like-for-like
    // probe advantage between the two relays.
    [actual_rtt, current_probe]
        .into_iter()
        .all(|baseline| has_advantage(baseline, candidate_probe))
        .then_some((candidate_probe, at))
}

impl Selection {
    pub fn can_attempt(&self, now: Instant) -> bool {
        self.last_attempt
            .is_none_or(|at| now.saturating_duration_since(at) >= RETRY_DELAY)
    }

    pub fn record_attempt(&mut self, now: Instant) {
        self.last_attempt = Some(now);
        self.reset();
    }

    pub fn should_check_direct(&self, relay_age: Duration) -> bool {
        relay_age >= RETURN_TO_DIRECT_AFTER
            && (self.evidence.is_none() || relay_age >= RETURN_TO_DIRECT_AFTER + RELAY_SAMPLE_MAX_AGE)
    }

    pub fn fallback(now: Instant, nodes: &[RelayStatus], current: Option<u32>) -> Option<Target> {
        nodes
            .iter()
            .filter_map(|node| fallback_rtt(now, current, node).map(|rtt| (node, rtt)))
            .min_by(|(a, ar), (b, br)| {
                (ar, a.load.percent, &a.node.id).cmp(&(br, b.load.percent, &b.node.id))
            })
            .map(|(node, _)| Target::from_node(&node.node))
    }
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
        if !self.can_attempt(now) {
            return None;
        }
        let best = nodes
            .iter()
            .filter_map(|node| {
                eligible(now, nodes, current, actual_rtt, node)
                    .map(|(rtt, measured_at)| (node, rtt, measured_at))
            })
            .min_by(|(a, a_rtt, _), (b, b_rtt, _)| {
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
            target: Target::from_node(&node.node),
            count: 1,
            measured_at,
        });
        None
    }
}
