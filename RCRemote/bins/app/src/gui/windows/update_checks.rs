use crate::updater::{self, UpdateEvent};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

enum Command {
    Automatic(bool),
    Check,
    Remote(Sender<UpdateEvent>, Arc<AtomicBool>),
}

enum Destination {
    Ordinary(bool),
    Remote(Sender<UpdateEvent>, Arc<AtomicBool>),
}

pub(super) struct RemoteCheck {
    events: Receiver<UpdateEvent>,
    cancelled: Arc<AtomicBool>,
}

impl RemoteCheck {
    pub(super) fn try_recv(&self) -> Result<UpdateEvent, TryRecvError> {
        self.events.try_recv()
    }

    #[cfg(test)]
    pub(super) fn with_events(events: Receiver<UpdateEvent>) -> Self {
        Self { events, cancelled: Arc::default() }
    }
}

impl Drop for RemoteCheck {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

/// Runs independently of the main window, which may be hidden in the tray.
pub(super) struct Checks {
    commands: Sender<Command>,
    pub events: Receiver<(bool, UpdateEvent)>,
}

impl Checks {
    pub fn start(enabled: bool, recovered_from_rollback: bool) -> Self {
        let (commands, input) = mpsc::channel();
        let (output, events) = mpsc::channel();
        std::thread::spawn(move || {
            run(enabled, recovered_from_rollback, INTERVAL, input, |destination| {
                let sent = match destination {
                    Destination::Ordinary(automatic) => {
                        output.send((automatic, updater::check_release())).is_ok()
                    }
                    Destination::Remote(request, cancelled) => {
                        !cancelled.load(Ordering::Acquire)
                            && request.send(updater::check_release()).is_ok()
                    }
                };
                if sent {
                    crate::gui::wake();
                }
            });
        });
        Self { commands, events }
    }

    pub fn set_automatic(&self, enabled: bool) {
        let _ = self.commands.send(Command::Automatic(enabled));
    }

    pub fn check_now(&self) {
        let _ = self.commands.send(Command::Check);
    }

    pub fn check_remote(&self) -> RemoteCheck {
        let (sender, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let _ = self.commands.send(Command::Remote(sender, cancelled.clone()));
        RemoteCheck { events: receiver, cancelled }
    }

    #[cfg(test)]
    pub(super) fn with_remote_check(event: Option<UpdateEvent>) -> Self {
        let (commands, input) = mpsc::channel();
        let (_output, events) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(Command::Remote(reply, _)) = input.recv() {
                if let Some(event) = event {
                    let _ = reply.send(event);
                }
            }
        });
        Self { commands, events }
    }
}

fn run(
    enabled: bool,
    recovered_from_rollback: bool,
    interval: Duration,
    commands: Receiver<Command>,
    mut check: impl FnMut(Destination),
) {
    let mut next = enabled.then(|| {
        Instant::now() + if recovered_from_rollback { interval } else { Duration::ZERO }
    });
    loop {
        let command = match next {
            Some(deadline) => {
                commands.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match command {
            Ok(Command::Automatic(enabled)) => next = enabled.then(Instant::now),
            Ok(Command::Check) | Err(RecvTimeoutError::Timeout) => {
                check(Destination::Ordinary(command.is_err()));
                next = next.map(|_| Instant::now() + interval);
            }
            Ok(Command::Remote(reply, cancelled)) => check(Destination::Remote(reply, cancelled)),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_on_startup_and_periodically() {
        let (commands, input) = mpsc::channel();
        let (checked, results) = mpsc::channel();
        let task = std::thread::spawn(move || {
            run(true, false, Duration::from_millis(20), input, |destination| {
                let Destination::Ordinary(automatic) = destination else { panic!("expected ordinary check") };
                checked.send(automatic).unwrap()
            });
        });
        assert!(results.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(results.recv_timeout(Duration::from_secs(2)).unwrap());
        drop(commands);
        task.join().unwrap();
    }

    #[test]
    fn applies_toggle_and_keeps_manual_checks() {
        let (commands, input) = mpsc::channel();
        let (checked, results) = mpsc::channel();
        let task = std::thread::spawn(move || {
            run(false, false, INTERVAL, input, |destination| {
                let Destination::Ordinary(automatic) = destination else { panic!("expected ordinary check") };
                checked.send(automatic).unwrap()
            });
        });
        commands.send(Command::Automatic(true)).unwrap();
        assert!(results.recv_timeout(Duration::from_secs(2)).unwrap());
        commands.send(Command::Automatic(false)).unwrap();
        commands.send(Command::Check).unwrap();
        assert!(!results.recv_timeout(Duration::from_secs(2)).unwrap());
        drop(commands);
        task.join().unwrap();
        assert!(results.try_recv().is_err());
    }

    #[test]
    fn rollback_defers_the_startup_check_but_allows_a_manual_retry() {
        let (commands, input) = mpsc::channel();
        let (checked, results) = mpsc::channel();
        let task = std::thread::spawn(move || {
            run(true, true, INTERVAL, input, |destination| {
                let Destination::Ordinary(automatic) = destination else { panic!("expected ordinary check") };
                checked.send(automatic).unwrap();
            });
        });
        assert_eq!(results.recv_timeout(Duration::from_millis(50)), Err(RecvTimeoutError::Timeout));
        commands.send(Command::Check).unwrap();
        assert!(!results.recv_timeout(Duration::from_secs(2)).unwrap());
        drop(commands);
        task.join().unwrap();
    }
}
