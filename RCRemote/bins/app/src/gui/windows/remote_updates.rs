use super::{Release, UpdateEvent, UpdateStatus, WindowsBackend};
use super::update_checks::RemoteCheck;
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, TryRecvError};

#[derive(Default)]
pub(super) struct RemoteUpdates {
    id: Option<String>,
    check: Option<RemoteCheck>,
    reports: VecDeque<(String, &'static str)>,
}

impl RemoteUpdates {
    pub(super) fn after_restart() -> Self {
        let mut updates = Self::default();
        if let Some((id, status)) = crate::updater::restarted_remote_update() {
            updates.report(id, status);
        }
        updates
    }

    pub(super) fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    pub(super) fn active(&self) -> bool {
        self.id.is_some()
    }

    pub(super) fn begin(&mut self, id: String, check: RemoteCheck) {
        self.report(id.clone(), "checking");
        self.id = Some(id);
        self.check = Some(check);
    }

    pub(super) fn finish(&mut self, status: &'static str) {
        self.check = None;
        if let Some(id) = self.id.take() {
            self.report(id, status);
        }
    }

    pub(super) fn handed_off(&mut self) {
        self.id = None;
        self.check = None;
    }

    pub(super) fn report(&mut self, id: String, status: &'static str) {
        let report = (id, status);
        if self.reports.back() != Some(&report) {
            self.reports.push_back(report);
            crate::gui::wake();
        }
    }

    pub(super) fn take_report(&mut self) -> Option<(String, &'static str)> {
        self.reports.pop_front()
    }

    fn take_check(&mut self) -> Option<UpdateEvent> {
        let event = match self.check.as_ref()?.try_recv() {
            Ok(event) => event,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => UpdateEvent::Status(UpdateStatus::Failed),
        };
        self.check = None;
        Some(event)
    }
}

impl WindowsBackend {
    pub(super) fn poll_remote_check(
        &mut self,
        download: impl FnOnce(Release) -> Receiver<UpdateEvent>,
    ) {
        match self.remote_updates.take_check() {
            Some(UpdateEvent::Available(release)) => {
                self.update_status = UpdateStatus::Downloading(release.version.clone());
                if let Some(id) = self.remote_updates.id.clone() {
                    self.remote_updates.report(id, "updating");
                }
                self.downloads = Some(download(release));
            }
            Some(UpdateEvent::Status(UpdateStatus::Current)) => {
                self.update_status = UpdateStatus::Current;
                self.remote_updates.finish("current");
            }
            Some(_) => {
                self.update_status = UpdateStatus::Failed;
                self.remote_updates.finish("failed");
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{update_checks::Checks, Backend};
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn poll_until_finished(backend: &mut WindowsBackend) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while backend.remote_updates.active() && Instant::now() < deadline {
            backend.poll_updates();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!backend.remote_updates.active());
    }

    #[test]
    fn remote_check_retries_after_worker_failure_and_reports_current() {
        let mut backend = WindowsBackend::without_services();
        backend.update_checks = Some(Checks::with_remote_check(None));
        let id = rcremote::crypto::gen_token();
        backend.request_remote_update(id.clone());
        backend.request_remote_update(id.clone());
        poll_until_finished(&mut backend);
        assert!(backend.update_status == UpdateStatus::Failed);
        assert_eq!(backend.take_remote_update_report(), Some((id.clone(), "checking")));
        assert_eq!(backend.take_remote_update_report(), Some((id.clone(), "failed")));
        assert_eq!(backend.take_remote_update_report(), None);

        backend.update_checks = Some(Checks::with_remote_check(Some(UpdateEvent::Status(UpdateStatus::Current))));
        backend.request_remote_update(id.clone());
        poll_until_finished(&mut backend);
        assert!(backend.update_status == UpdateStatus::Current);
        assert_eq!(backend.take_remote_update_report(), Some((id.clone(), "checking")));
        assert_eq!(backend.take_remote_update_report(), Some((id, "current")));
        assert!(backend.downloads.is_none());
    }

    #[test]
    fn remote_request_does_not_take_over_an_ordinary_download() {
        let mut backend = WindowsBackend::without_services();
        backend.update_checks = Some(Checks::with_remote_check(None));
        let (_tx, download) = mpsc::channel();
        backend.downloads = Some(download);
        backend.update_status = UpdateStatus::Downloading("v1.9.0".into());
        let id = rcremote::crypto::gen_token();
        backend.request_remote_update(id.clone());
        assert_eq!(backend.take_remote_update_report(), Some((id, "failed")));
        assert!(backend.downloads.is_some());
        assert!(backend.update_status == UpdateStatus::Downloading("v1.9.0".into()));
    }

    #[test]
    fn remote_release_downloads_without_a_prompt_and_reports_download_failure() {
        let mut backend = WindowsBackend::without_services();
        let (check, result) = mpsc::channel();
        let id = rcremote::crypto::gen_token();
        backend.remote_updates.begin(id.clone(), RemoteCheck::with_events(result));
        backend.update_status = UpdateStatus::Checking;
        check.send(UpdateEvent::Available(crate::updater::fixture_release())).unwrap();
        backend.poll_remote_check(|selected| {
            assert_eq!(selected.version, "v1.0.1");
            let (sender, receiver) = mpsc::channel();
            sender.send(UpdateEvent::Status(UpdateStatus::Failed)).unwrap();
            receiver
        });
        assert!(backend.update_status == UpdateStatus::Downloading("v1.0.1".into()));
        assert!(!backend.update_prompt);
        assert_eq!(backend.take_remote_update_report(), Some((id.clone(), "checking")));
        assert_eq!(backend.take_remote_update_report(), Some((id.clone(), "updating")));
        backend.poll_updates();
        assert_eq!(backend.take_remote_update_report(), Some((id, "failed")));
        assert!(!backend.remote_updates.active());
        assert!(backend.downloads.is_none());
        assert!(backend.update_status == UpdateStatus::Failed);
    }

    #[test]
    fn cancelling_clears_only_active_remote_state() {
        let mut backend = WindowsBackend::without_services();
        let (sender, check) = mpsc::channel();
        backend.remote_updates.begin("id".into(), RemoteCheck::with_events(check));
        let (_download_tx, download) = mpsc::channel();
        backend.downloads = Some(download);
        backend.update_status = UpdateStatus::Checking;
        backend.cancel_remote_update();
        assert!(sender.send(UpdateEvent::Status(UpdateStatus::Current)).is_err());
        assert!(!backend.remote_updates.active());
        assert!(backend.downloads.is_none());
        assert!(backend.update_status == UpdateStatus::Idle);
        assert_eq!(backend.take_remote_update_report(), None);

        let (_ordinary_tx, ordinary) = mpsc::channel();
        backend.downloads = Some(ordinary);
        backend.update_status = UpdateStatus::Downloading("v1.9.0".into());
        backend.cancel_remote_update();
        assert!(backend.downloads.is_some());
        assert!(backend.update_status == UpdateStatus::Downloading("v1.9.0".into()));
    }
}
