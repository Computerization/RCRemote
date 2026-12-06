use crate::updater::{self, UpdateEvent};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

enum Command {
    Automatic(bool),
    Check,
}

/// Runs independently of the main window, which may be hidden in the tray.
pub(super) struct Checks {
    commands: Sender<Command>,
    pub events: Receiver<(bool, UpdateEvent)>,
}

impl Checks {
    pub fn start(enabled: bool) -> Self {
        let (commands, input) = mpsc::channel();
        let (output, events) = mpsc::channel();
        std::thread::spawn(move || {
            run(enabled, INTERVAL, input, |automatic| {
                if output.send((automatic, updater::check_release())).is_ok() {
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
}

fn run(
    enabled: bool,
    interval: Duration,
    commands: Receiver<Command>,
    mut check: impl FnMut(bool),
) {
    let mut next = enabled.then(Instant::now);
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
                check(command.is_err());
                next = next.map(|_| Instant::now() + interval);
            }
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
            run(true, Duration::from_millis(20), input, |automatic| {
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
            run(false, INTERVAL, input, |automatic| {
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
}
