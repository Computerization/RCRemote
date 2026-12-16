use std::time::{Duration, Instant};

const RESTART_INTERVAL: Duration = Duration::from_secs(5);

#[derive(PartialEq, Eq)]
enum Pending {
    Keyframe,
    Confirmation { epoch: u32, id: u32 },
}

#[derive(Default)]
pub(super) struct EncoderRecovery {
    restarted_at: Option<Instant>,
    pending: Option<Pending>,
}

impl EncoderRecovery {
    pub(super) fn try_restart(&mut self, now: Instant) -> bool {
        if self.pending.is_some()
            || self
                .restarted_at
                .is_some_and(|previous| now.saturating_duration_since(previous) < RESTART_INTERVAL)
        {
            return false;
        }
        self.restarted_at = Some(now);
        self.pending = Some(Pending::Keyframe);
        true
    }

    pub(super) fn keyframe_sent(&mut self, epoch: u32, id: u32, confirmed: bool) {
        if self.pending.is_some() {
            self.pending = if confirmed {
                None
            } else {
                Some(Pending::Confirmation { epoch, id })
            };
        }
    }

    pub(super) fn keyframe_confirmed(&mut self, epoch: u32, id: u32) {
        if self.pending == Some(Pending::Confirmation { epoch, id }) {
            self.pending = None;
        }
    }

    pub(super) fn reset_epoch(&mut self) {
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_waits_for_its_own_keyframe_ack_even_after_the_cooldown() {
        let mut recovery = EncoderRecovery::default();
        let now = Instant::now();
        let later = now + RESTART_INTERVAL;
        assert!(recovery.try_restart(now));
        recovery.keyframe_confirmed(1, 3);
        assert!(!recovery.try_restart(later));
        recovery.keyframe_sent(1, 4, false);
        recovery.keyframe_confirmed(2, 4);
        recovery.keyframe_confirmed(1, 3);
        assert!(!recovery.try_restart(later));
        recovery.keyframe_confirmed(1, 4);
        assert!(recovery.try_restart(later));
    }

    #[test]
    fn replacement_keyframe_can_finish_recovery() {
        let mut recovery = EncoderRecovery::default();
        let now = Instant::now();
        assert!(recovery.try_restart(now));
        recovery.keyframe_sent(1, 4, false);
        recovery.keyframe_sent(1, 5, false);
        recovery.keyframe_confirmed(1, 4);
        assert!(!recovery.try_restart(now + RESTART_INTERVAL));
        recovery.keyframe_confirmed(1, 5);
        assert!(recovery.try_restart(now + RESTART_INTERVAL));
    }

    #[test]
    fn epoch_change_and_confirmed_send_preserve_the_cooldown() {
        let mut recovery = EncoderRecovery::default();
        let now = Instant::now();
        assert!(recovery.try_restart(now));
        recovery.reset_epoch();
        assert!(!recovery.try_restart(now + Duration::from_secs(1)));
        let later = now + RESTART_INTERVAL;
        assert!(recovery.try_restart(later));
        recovery.keyframe_sent(2, 1, true);
        assert!(!recovery.try_restart(later + Duration::from_secs(1)));
        assert!(recovery.try_restart(later + RESTART_INTERVAL));
    }
}
