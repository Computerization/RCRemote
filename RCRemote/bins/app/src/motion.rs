//! Short, event-driven motion for the local interface.

use crate::view::Action;
use std::time::{Duration, Instant};

pub const HOME_INPUT_DELAY: u64 = 350;
const SCENE_MS: u64 = 540;
const HOVER_MS: u64 = 140;
const PRESS_MS: u64 = 260;
const STATUS_MS: u64 = 320;

pub struct Motion {
    enabled: bool,
    scene: Instant,
    status: Option<Instant>,
    hover: Option<(Action, Instant)>,
    press: Option<(Action, Instant)>,
}

#[derive(Clone, Copy)]
pub struct MotionFrame {
    pub animated: bool,
    pub scene_ms: u64,
    pub status_ms: u64,
    hover: Option<(Action, u64)>,
    press: Option<(Action, u64)>,
}

impl Motion {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            scene: Instant::now(),
            status: None,
            hover: None,
            press: None,
        }
    }

    pub fn enter(&mut self) {
        self.scene = Instant::now();
        self.hover = None;
        self.press = None;
    }

    pub fn status(&mut self) {
        self.status = Some(Instant::now());
    }

    pub fn hover(&mut self, action: Option<Action>) {
        self.hover = action.map(|action| (action, Instant::now()));
    }

    pub fn press(&mut self, action: Action) {
        self.press = Some((action, Instant::now()));
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn input_ready(&self) -> bool {
        !self.enabled || self.scene.elapsed() >= Duration::from_millis(HOME_INPUT_DELAY)
    }

    pub fn active(&self, connecting: bool) -> bool {
        self.enabled
            && (connecting
                || self.scene.elapsed() < Duration::from_millis(SCENE_MS)
                || self
                    .status
                    .is_some_and(|at| at.elapsed() < Duration::from_millis(STATUS_MS))
                || self
                    .hover
                    .is_some_and(|(_, at)| at.elapsed() < Duration::from_millis(HOVER_MS))
                || self
                    .press
                    .is_some_and(|(_, at)| at.elapsed() < Duration::from_millis(PRESS_MS)))
    }

    pub fn sample(&self) -> MotionFrame {
        let elapsed = |at: Instant| at.elapsed().as_millis().min(u64::MAX as u128) as u64;
        if !self.enabled {
            return MotionFrame {
                animated: false,
                scene_ms: SCENE_MS,
                status_ms: STATUS_MS,
                hover: None,
                press: None,
            };
        }
        MotionFrame {
            animated: true,
            scene_ms: elapsed(self.scene),
            status_ms: self.status.map_or(STATUS_MS, elapsed),
            hover: self.hover.map(|(action, at)| (action, elapsed(at))),
            press: self.press.map(|(action, at)| (action, elapsed(at))),
        }
    }
}

pub fn progress(elapsed: u64, delay: u64, duration: u64) -> f32 {
    let t = (elapsed.saturating_sub(delay) as f32 / duration as f32).min(1.0);
    1.0 - (1.0 - t).powi(3)
}

impl MotionFrame {
    pub fn hover_fill(self, action: Action) -> f32 {
        match self.hover {
            Some((target, ms)) if target == action => progress(ms, 0, HOVER_MS),
            _ => 1.0,
        }
    }

    pub fn press_band(self, action: Action) -> Option<f32> {
        match self.press {
            Some((target, ms)) if target == action && ms < PRESS_MS => {
                Some(progress(ms, 0, PRESS_MS))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_is_delayed_bounded_and_can_be_disabled() {
        assert_eq!(progress(37, 38, 200), 0.0);
        assert!(progress(90, 38, 200) < progress(180, 38, 200));
        assert_eq!(progress(238, 38, 200), 1.0);
        let mut motion = Motion::new(false);
        motion.press(Action::Connect);
        assert!(!motion.active(true));
        assert!(motion.input_ready());
        assert!(motion.sample().press_band(Action::Connect).is_none());
    }
}
