use super::theme;
use eframe::egui::{self, FontId, Id, LayerId, Order, Rect, Stroke, StrokeKind};
use std::time::{Duration, Instant};

const ENTER: Duration = Duration::from_millis(220);
const EXIT_AT: Duration = Duration::from_millis(2700);
const LIFETIME: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct Toast {
    observed: String,
    active: Option<Notification>,
}

struct Notification {
    message: String,
    started: Instant,
}

impl Toast {
    pub(super) fn observe(&mut self, message: &str) {
        if self.observed == message {
            return;
        }
        self.observed.clear();
        self.observed.push_str(message);
        self.push(message);
    }

    pub(super) fn push(&mut self, message: &str) {
        if !message.is_empty() {
            self.active = Some(Notification {
                message: message.to_owned(),
                started: Instant::now(),
            });
        }
    }

    pub(super) fn draw(&mut self, ctx: &egui::Context) {
        self.draw_at(ctx, Instant::now());
    }

    fn draw_at(&mut self, ctx: &egui::Context, now: Instant) {
        let Some(active) = &self.active else { return };
        let elapsed = now.saturating_duration_since(active.started);
        let Some((offset, opacity)) = animation(elapsed) else {
            self.active = None;
            return;
        };

        if elapsed < ENTER || elapsed >= EXIT_AT {
            ctx.request_repaint();
        } else {
            // Wake once to start the exit even when the rest of the UI is idle.
            ctx.request_repaint_after(EXIT_AT - elapsed);
        }

        let screen = ctx.screen_rect();
        let margin = (screen.width() * 0.04).clamp(4.0, 20.0);
        let horizontal_padding = 14.0;
        let vertical_padding = 9.0;
        let wrap_width = (screen.width() - 2.0 * margin).min(460.0) - 2.0 * horizontal_padding;
        let text_height = screen.height() - 2.0 * (margin + vertical_padding);
        if wrap_width <= 0.0 || text_height < 18.0 {
            return;
        }

        let mut painter = ctx
            .layer_painter(LayerId::new(Order::Foreground, Id::new("rcr.toast")))
            .with_clip_rect(screen);
        painter.set_opacity(opacity);
        let palette = theme::palette();
        let ink = theme::color(palette.bar_ink);
        let mut text = egui::text::LayoutJob::simple(
            active.message.clone(),
            FontId::proportional(15.0),
            ink,
            wrap_width,
        );
        text.wrap.max_rows = (text_height / 18.0) as usize;
        text.wrap.break_anywhere = true;
        let galley = painter.layout_job(text);
        let padding = egui::vec2(horizontal_padding, vertical_padding);
        let size = galley.size() + 2.0 * padding;
        let origin = egui::pos2(
            screen.center().x - size.x / 2.0,
            screen.top() + margin + offset,
        );
        let panel = Rect::from_min_size(origin, size);
        painter.rect_filled(panel, 0, theme::color(palette.bar));
        painter.rect_stroke(panel, 0, Stroke::new(1.0_f32, ink), StrokeKind::Inside);
        painter.rect_filled(
            Rect::from_min_size(origin, egui::vec2(4.0, size.y)),
            0,
            theme::color(palette.accent),
        );
        painter.galley(origin + padding, galley, ink);
    }
}

fn animation(elapsed: Duration) -> Option<(f32, f32)> {
    if elapsed < ENTER {
        let progress = elapsed.as_secs_f32() / ENTER.as_secs_f32();
        let remaining = (1.0 - progress).powi(3);
        Some((-24.0 * remaining, 1.0 - remaining))
    } else if elapsed < EXIT_AT {
        Some((0.0, 1.0))
    } else if elapsed < LIFETIME {
        let progress = (elapsed - EXIT_AT).as_secs_f32() / (LIFETIME - EXIT_AT).as_secs_f32();
        Some((-18.0 * progress * progress, 1.0 - progress))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_observation_deduplicates_after_expiration() {
        let mut toast = Toast::default();
        toast.observe("Connected");
        let started = toast.active.as_ref().unwrap().started;
        toast.observe("Connected");
        assert_eq!(toast.active.as_ref().unwrap().started, started);

        toast.draw_at(&egui::Context::default(), started + LIFETIME);
        toast.observe("Connected");
        assert!(toast.active.is_none());
        toast.observe("Disconnected");
        assert_eq!(toast.active.unwrap().message, "Disconnected");
    }

    #[test]
    fn empty_observation_rearms_without_dismissing() {
        let mut toast = Toast::default();
        toast.observe("Connected");
        let earlier = Instant::now() - Duration::from_secs(1);
        toast.active.as_mut().unwrap().started = earlier;
        toast.observe("");
        assert_eq!(toast.active.as_ref().unwrap().started, earlier);
        toast.observe("Connected");
        assert!(toast.active.unwrap().started > earlier);
    }

    #[test]
    fn explicit_repeat_restarts_the_timer() {
        let mut toast = Toast::default();
        toast.observe("Connected");
        let earlier = Instant::now() - Duration::from_secs(1);
        toast.active.as_mut().unwrap().started = earlier;
        toast.push("Connected");
        assert!(toast.active.unwrap().started > earlier);
    }

    #[test]
    fn draws_a_wrapped_notification_in_the_foreground() {
        let ctx = egui::Context::default();
        let mut toast = Toast::default();
        toast.push("A long notification that wraps in a narrow viewport.\nSecond line.");
        toast.active.as_mut().unwrap().started = Instant::now() - ENTER;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(180.0, 200.0),
            )),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| toast.draw(ctx));
        assert!(output.shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Text(text) if text.galley.rows.len() > 2)
        }));
    }

    #[test]
    fn animation_moves_and_fades_at_both_ends() {
        assert_eq!(animation(Duration::ZERO), Some((-24.0, 0.0)));
        assert_eq!(animation(ENTER), Some((0.0, 1.0)));
        assert_eq!(animation(EXIT_AT), Some((0.0, 1.0)));
        for elapsed in [ENTER / 2, (EXIT_AT + LIFETIME) / 2] {
            let (offset, opacity) = animation(elapsed).unwrap();
            assert!(offset < 0.0 && opacity > 0.0 && opacity < 1.0);
        }
        assert_eq!(animation(LIFETIME), None);
    }
}
