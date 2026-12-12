use super::{Directory, Node};
use crate::store::{token_hash, RemovalJob, RemovalState};
use rcremote::crypto::ct_eq;
use rcremote::relay::{random_secret, valid_secret};
use serde::Deserialize;
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

const POLL_FRESHNESS: Duration = Duration::from_secs(30);
const CONFIRMATION_LIFETIME: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(super) struct RelayRemovals {
    jobs: HashMap<String, RemovalJob>,
    polls: HashMap<String, Instant>,
    confirmations: HashMap<String, (String, Instant)>,
}

impl RelayRemovals {
    pub(super) fn ready(&self, node: &str, now: Instant) -> bool {
        self.polls
            .get(node)
            .is_some_and(|poll| now.saturating_duration_since(*poll) < POLL_FRESHNESS)
    }

    pub(super) fn job(&self, node: &str) -> Option<&RemovalJob> {
        self.jobs.get(node)
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RemovalAction {
    Poll,
    Claim { job: String },
    Completed { job: String },
    Failed { job: String, detail: String },
}

#[derive(Debug)]
pub(crate) enum RemovalError {
    NotFound,
    Unauthorized,
    NotReady,
    InProgress,
    Confirmation,
    WrongJob,
    Busy,
    Database(rusqlite::Error),
}

impl From<rusqlite::Error> for RemovalError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

fn receipt(node: &str, key: &str, job: &str) -> [u8; 32] {
    token_hash(&format!(
        "RCRemote relay removal receipt\0{node}\0{key}\0{job}"
    ))
}

impl Directory {
    pub(crate) fn load_relay_removals(&mut self) -> rusqlite::Result<()> {
        self.removals.jobs = self.store.relay_removal_jobs()?;
        Ok(())
    }

    pub(crate) fn relay_removal_pending(&self, node: &str) -> bool {
        self.removals
            .job(node)
            .is_some_and(|job| job.state != RemovalState::Failed)
    }

    pub(crate) fn prepare_relay_removal(
        &mut self,
        node: &str,
        now: Instant,
    ) -> Result<String, RemovalError> {
        self.require_relay_removal_ready(node, now)?;
        let confirmation = random_secret();
        self.removals.confirmations.insert(
            node.into(),
            (confirmation.clone(), now + CONFIRMATION_LIFETIME),
        );
        Ok(confirmation)
    }

    pub(crate) fn queue_relay_removal(
        &mut self,
        node: &str,
        confirmation: &str,
        now: Instant,
        actor: &str,
    ) -> Result<(), RemovalError> {
        let credential = self
            .require_relay_removal_ready(node, now)?
            .credential_fingerprint();
        let valid = self
            .removals
            .confirmations
            .get(node)
            .is_some_and(|(expected, expires)| {
                now < *expires && ct_eq(expected.as_bytes(), confirmation.as_bytes())
            });
        if !valid {
            return Err(RemovalError::Confirmation);
        }
        let job = self.store.queue_relay_removal(node, credential, actor)?;
        self.removals.confirmations.remove(node);
        self.removals.jobs.insert(node.into(), job);
        Ok(())
    }

    fn require_relay_removal_ready(&self, node: &str, now: Instant) -> Result<&Node, RemovalError> {
        let relay = self
            .nodes
            .iter()
            .find(|candidate| candidate.config.public.id == node)
            .ok_or(RemovalError::NotFound)?;
        if self
            .removals
            .job(node)
            .is_some_and(|job| job.state != RemovalState::Failed)
        {
            return Err(RemovalError::InProgress);
        }
        if !self.removals.ready(node, now) {
            return Err(RemovalError::NotReady);
        }
        Ok(relay)
    }

    pub(crate) fn relay_removal(
        &mut self,
        node: &str,
        key: &str,
        action: RemovalAction,
        now: Instant,
    ) -> Result<Option<String>, RemovalError> {
        let Some(relay) = self.nodes.iter().find(|candidate| {
            candidate.config.public.id == node
                && ct_eq(candidate.root_key.as_bytes(), key.as_bytes())
        }) else {
            // Only the identical authenticated completion can be retried after
            // all raw credentials, job data and node history have been removed.
            if let RemovalAction::Completed { job } = action {
                if valid_secret(&job)
                    && self
                        .store
                        .has_relay_removal_receipt(&receipt(node, key, &job))?
                {
                    return Ok(None);
                }
            }
            return Err(RemovalError::Unauthorized);
        };

        let credential = relay.credential_fingerprint();
        let id = match &action {
            RemovalAction::Poll => {
                self.removals.polls.insert(node.into(), now);
                return Ok(self
                    .removals
                    .job(node)
                    .filter(|job| job.credential == credential && job.state != RemovalState::Failed)
                    .map(|job| job.id.clone()));
            }
            RemovalAction::Claim { job }
            | RemovalAction::Completed { job }
            | RemovalAction::Failed { job, .. } => job,
        };
        let job = self
            .removals
            .job(node)
            .filter(|job| job.credential == credential && ct_eq(job.id.as_bytes(), id.as_bytes()))
            .ok_or(RemovalError::WrongJob)?;
        match (action, job.state) {
            (RemovalAction::Claim { job }, RemovalState::Cleaning) => Ok(Some(job)),
            (RemovalAction::Claim { job }, RemovalState::Queued) => {
                if self.reserved(node).0 != 0
                    || !relay
                        .health
                        .as_ref()
                        .is_some_and(|health| health.active == 0 && health.waiting == 0)
                {
                    return Err(RemovalError::Busy);
                }
                self.store.mark_relay_cleaning(node)?;
                self.removals.jobs.get_mut(node).unwrap().state = RemovalState::Cleaning;
                Ok(Some(job))
            }
            (RemovalAction::Completed { job }, RemovalState::Cleaning) => {
                self.store
                    .complete_relay_removal(node, &credential, &receipt(node, key, &job))?;
                self.nodes
                    .retain(|candidate| candidate.config.public.id != node);
                self.relay_probes.remove(node);
                self.removals.jobs.remove(node);
                self.removals.polls.remove(node);
                self.removals.confirmations.remove(node);
                for session in self.sessions.values_mut() {
                    session.latency.remove(node);
                }
                Ok(None)
            }
            // The relay reports handoff failure before the external worker claims
            // the job. Once claimed, only the worker may complete it.
            (RemovalAction::Failed { detail, .. }, RemovalState::Queued) => {
                let detail: String = detail
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(512)
                    .collect();
                self.store.mark_relay_removal_failed(node, &detail)?;
                let job = self.removals.jobs.get_mut(node).unwrap();
                job.state = RemovalState::Failed;
                job.detail = Some(detail);
                Ok(None)
            }
            (RemovalAction::Failed { .. }, RemovalState::Failed) => Ok(None),
            _ => Err(RemovalError::WrongJob),
        }
    }
}
