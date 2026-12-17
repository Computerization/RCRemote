//! Short, event-driven motion for the interface.

use super::layout::Action;
use std::time::{Duration, Instant};

const SCENE_MS: u64 = 640;
const HOVER_MS: u64 = 105;
const PRESS_MS: u64 = 120;
const STATUS_MS: u64 = 320;

pub struct Motion {
    enabled: bool,
    scene: Instant,
    status: Option<Instant>,
    /// Which block the pointer is on: its action and, for a control with
    /// several parts, which part.
    hover: Option<((Action, u8), Instant)>,
    press: Option<((Action, u8), Instant)>,
}

#[derive(Clone, Copy)]
pub struct MotionFrame {
    pub animated: bool,
    pub scene_ms: u64,
    pub status_ms: u64,
    hover: Option<((Action, u8), u64)>,
    press: Option<((Action, u8), u64)>,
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

    pub fn hover(&mut self, target: Option<(Action, u8)>) {
        self.hover = target.map(|target| (target, Instant::now()));
    }

    pub fn press(&mut self, action: Action, group: u8) {
        self.press = Some(((action, group), Instant::now()));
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
            hover: self.hover.map(|(target, at)| (target, elapsed(at))),
            press: self.press.map(|(action, at)| (action, elapsed(at))),
        }
    }
}

pub fn progress(elapsed: u64, delay: u64, duration: u64) -> f32 {
    let t = (elapsed.saturating_sub(delay) as f32 / duration as f32).min(1.0);
    1.0 - (1.0 - t).powi(3)
}

impl MotionFrame {
    /// How far the accent has wiped into the block under the pointer. Zero for
    /// every other block, so hovering one never lights up its neighbours.
    pub fn hover_fill(self, action: Action, group: u8) -> f32 {
        match self.hover {
            Some((target, ms)) if target == (action, group) => progress(ms, 0, HOVER_MS),
            _ => 0.0,
        }
    }

    pub fn press_band(self, action: Action, group: u8) -> Option<f32> {
        match self.press {
            Some((target, ms)) if target == (action, group) && ms < PRESS_MS => {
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
    fn motion_is_bounded_and_can_be_disabled() {
        assert_eq!(progress(37, 38, 200), 0.0);
        assert!(progress(90, 38, 200) < progress(180, 38, 200));
        assert_eq!(progress(238, 38, 200), 1.0);
        let mut motion = Motion::new(false);
        motion.press(Action::Connect, 0);
        assert!(!motion.active(true));
        assert!(motion.sample().press_band(Action::Connect, 0).is_none());
    }

    #[test]
    fn feedback_stays_on_one_segment_and_resets_on_navigation() {
        let mut motion = Motion::new(true);
        motion.press(Action::Language, 1);
        motion.hover(Some((Action::Language, 1)));
        let mut frame = motion.sample();
        frame.press = Some(((Action::Language, 1), 20));
        assert!(frame.press_band(Action::Language, 1).is_some());
        assert_eq!(frame.press_band(Action::Language, 0), None);
        assert_eq!(frame.hover_fill(Action::Language, 0), 0.0);
        motion.enter();
        assert!(motion.sample().press.is_none() && motion.sample().hover.is_none());
    }
}
