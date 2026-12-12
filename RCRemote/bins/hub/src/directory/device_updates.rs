use super::{Directory, Session, State, OFFLINE_AFTER};
use rcremote::hub::{Device, DeviceUpdateReport};
use rcremote::relay::random_secret;
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

const UPDATE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Copy)]
enum Progress {
    Queued,
    Checking,
    Updating,
    Current,
    Updated,
    Failed,
}

impl Progress {
    fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Checking => "checking",
            Self::Updating => "updating",
            Self::Current => "current",
            Self::Updated => "updated",
            Self::Failed => "failed",
        }
    }

    fn accept(&mut self, reported: &str) {
        use Progress::*;
        let next = match (*self, reported) {
            (Queued, "checking") => Checking,
            (Queued | Checking, "updating") => Updating,
            (Queued | Checking | Updating, "current") => Current,
            (Queued | Checking | Updating, "updated") => Updated,
            (Queued | Checking | Updating | Current | Updated, "failed") => Failed,
            _ => return,
        };
        *self = next;
    }
}

pub(super) struct DeviceUpdate {
    id: String,
    requester: String,
    account: u64,
    deadline: Instant,
    progress: Progress,
}

#[derive(Default)]
pub(super) struct UpdateSync {
    pub(super) devices: Vec<String>,
    pub(super) status: BTreeMap<String, String>,
    pub(super) request: Option<String>,
}

impl Directory {
    pub(super) fn prune_device_updates(&mut self, now: Instant) {
        let sessions = &self.sessions;
        let online = |id: &str, owner| {
            sessions.get(id).filter(|session| {
                session.owner == owner
                    && now.saturating_duration_since(session.updated) < OFFLINE_AFTER
            })
        };
        self.device_updates.retain(|target, update| {
            let awaiting_receipt =
                matches!(update.progress, Progress::Checking | Progress::Updating);
            now < update.deadline
                && online(&update.requester, update.account).is_some()
                && sessions.get(target).map_or(awaiting_receipt, |session| {
                    session.owner == update.account
                        && session.accepts_updates
                        && (awaiting_receipt || online(target, update.account).is_some())
                })
        });
    }

    pub(super) fn forget_device_updates(&mut self, device: &str) {
        self.device_updates
            .retain(|target, update| target != device && update.requester != device);
    }

    pub(super) fn retain_authorized_device_updates(&mut self, allowed: &HashSet<String>) {
        self.device_updates.retain(|target, update| {
            allowed.contains(target) && allowed.contains(&update.requester)
        });
    }

    pub(super) fn forget_account_device_updates(&mut self, account: u64) {
        self.device_updates
            .retain(|_, update| update.account != account);
    }

    pub(super) fn sync_device_updates(
        &mut self,
        device: &str,
        target: Option<&str>,
        report: Option<&DeviceUpdateReport>,
        now: Instant,
    ) -> rusqlite::Result<UpdateSync> {
        let owner = self.sessions[device].owner;
        let opted_in = |session: &Session| session.owner == owner && session.accepts_updates;
        if !self.sessions.values().any(opted_in)
            && !self
                .device_updates
                .values()
                .any(|update| update.account == owner)
        {
            return Ok(UpdateSync::default());
        }

        // Both devices must still have a live credential, even if their last
        // authenticated Sync remains in memory after a store-level revocation.
        let ids: Vec<_> = self
            .sessions
            .iter()
            .filter(|(_, session)| session.owner == owner)
            .map(|(id, _)| id)
            .chain(
                self.device_updates
                    .iter()
                    .filter_map(|(target, update)| (update.account == owner).then_some(target)),
            )
            .collect();
        let ids = serde_json::to_string(&ids).expect("device IDs serialize as strings");
        let active: HashSet<_> = self
            .store
            .active_devices(&ids)?
            .into_iter()
            .filter(|(_, account)| *account == owner)
            .map(|(id, _)| id)
            .collect();
        self.device_updates.retain(|target, update| {
            update.account != owner
                || (active.contains(target) && active.contains(&update.requester))
        });
        if !active.contains(device) {
            return Ok(UpdateSync::default());
        }

        let eligible = |id: &str| {
            id != device && active.contains(id) && self.sessions.get(id).is_some_and(opted_in)
        };
        let mut devices: Vec<_> = active.iter().filter(|id| eligible(id)).cloned().collect();
        devices.sort_unstable();

        // Sync supplies a fresh user intent only after the previous target
        // was cleared or changed. A held request cannot retry itself.
        if let Some(target) = target.filter(|target| {
            eligible(target)
                && self
                    .device_updates
                    .get(*target)
                    .is_none_or(|update| matches!(update.progress, Progress::Failed))
        }) {
            self.device_updates.insert(
                target.to_owned(),
                DeviceUpdate {
                    id: random_secret(),
                    requester: device.to_owned(),
                    account: owner,
                    deadline: now + UPDATE_TIMEOUT,
                    progress: Progress::Queued,
                },
            );
        }
        if let Some(update) = self.device_updates.get_mut(device) {
            if let Some(report) = report.filter(|report| report.id == update.id) {
                update.progress.accept(&report.state);
            }
        }
        let request = self
            .device_updates
            .get(device)
            .filter(|update| matches!(update.progress, Progress::Queued))
            .map(|update| update.id.clone());
        let status = self
            .device_updates
            .iter()
            .filter(|(_, update)| update.requester == device)
            .map(|(target, update)| (target.clone(), update.progress.label().into()))
            .collect();
        Ok(UpdateSync {
            devices,
            status,
            request,
        })
    }

    pub(super) fn controlled_devices(&self, visible: &[Device]) -> Vec<String> {
        let active_hosts: HashSet<_> = self
            .links
            .iter()
            .filter(|link| link.state == State::Active)
            .map(|link| link.host.as_str())
            .collect();
        visible
            .iter()
            .filter(|device| {
                active_hosts.contains(device.id.as_str()) || self.sessions[&device.id].controlled
            })
            .map(|device| device.id.clone())
            .collect()
    }
}
