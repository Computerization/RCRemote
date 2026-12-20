use crate::capturer::Capturer;
use std::time::{Duration, Instant};
use windows::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};

pub(super) fn cursor(cap: &Capturer) -> Option<(i32, i32)> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p) }.ok()?;
    let x = p.x.checked_sub(cap.origin.0)?;
    let y = p.y.checked_sub(cap.origin.1)?;
    ((0..cap.width).contains(&x) && (0..cap.height).contains(&y)).then_some((x, y))
}

/// Idle is expected after the first frame. Before that, even a static screen
/// must deliver a complete image, without depending on remote input.
#[derive(Default)]
pub(super) struct FirstFrame(Option<Instant>);

impl FirstFrame {
    pub(super) fn observe(&mut self, now: Instant, waiting: bool) -> bool {
        if !waiting {
            self.0 = None;
            return false;
        }
        let since = self.0.get_or_insert(now);
        if now.duration_since(*since) < Duration::from_millis(1200) {
            return false;
        }
        *since = now;
        true
    }
}

#[test]
fn first_frame_timeout_needs_no_motion_and_resets_on_delivery() {
    let t = Instant::now();
    let mut watch = FirstFrame::default();
    for (ms, waiting, due) in [
        (0, true, false), (1199, true, false), (1200, true, true),
        (1210, true, false), (2400, true, true), (2500, false, false),
        (90000, false, false), (90001, true, false), (91000, false, false),
        (92000, true, false), (93200, true, true),
    ] {
        assert_eq!(watch.observe(t + Duration::from_millis(ms), waiting), due);
    }
}

#[derive(Default)]
pub(super) struct Watch {
    run: Option<(Instant, Instant, (i32, i32), u32)>,
    last_probe: Option<Instant>,
}

impl Watch {
    // A static desktop is normal. Require actual cursor travel on this monitor
    // without even a pointer-only DXGI update during continuous remote motion.
    pub(super) fn observe(&mut self, now: Instant, point: Option<(i32, i32)>) -> bool {
        let Some(point) = point else {
            self.run = None;
            return false;
        };
        let (start, changed, previous, moves) = self.run.get_or_insert((now, now, point, 0));
        if now.duration_since(*changed) > Duration::from_millis(400) {
            self.run = Some((now, now, point, 0));
            return false;
        }
        if point != *previous {
            *changed = now;
            *previous = point;
            *moves += 1;
        }
        if *moves < 8 || now.duration_since(*start) < Duration::from_millis(1500)
            || self.last_probe.is_some_and(|t| now.duration_since(t) < Duration::from_secs(30))
        {
            return false;
        }
        self.last_probe = Some(now);
        self.run = None;
        true
    }
}

#[test]
fn motion_requires_continuous_silence_and_honors_cooldown() {
    let t = Instant::now();
    let mut watch = Watch::default();
    let mut hits = vec![];
    for i in 0..380 {
        let point = match i {
            0..=20 => Some((0, 0)),
            34 | 47 => None,
            _ => Some((i, 0)),
        };
        if watch.observe(t + Duration::from_millis(i as u64 * 100), point) {
            hits.push(i);
        }
    }
    assert_eq!(hits, [63, 363]);
}
