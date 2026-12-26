use super::theme;
use eframe::egui::{self, FontId, Id, LayerId, Order, Rect, Shape, Stroke};
use std::time::{Duration, Instant};

const ENTER: Duration = Duration::from_millis(190);
const EXIT_AT: Duration = Duration::from_millis(2840);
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
        let (messages, bottom) = draw_notices(ctx);
        let Some(active) = &self.active else { return };
        let elapsed = now.saturating_duration_since(active.started);
        let animated = ctx.style().animation_time > 0.0;
        let Some((offset, opacity)) = animation(elapsed, animated) else {
            self.active = None;
            return;
        };

        if !animated {
            ctx.request_repaint_after(LIFETIME - elapsed);
        } else if elapsed < ENTER || elapsed >= EXIT_AT {
            ctx.request_repaint();
        } else {
            // Wake once to start the exit even when the rest of the UI is idle.
            ctx.request_repaint_after(EXIT_AT - elapsed);
        }
        if !messages.contains(&active.message) {
            paint_notice(ctx, &active.message, bottom + offset, opacity);
        }
    }
}

fn notice_id(ctx: &egui::Context) -> Id {
    Id::new(("rcr.foreground-notices", ctx.viewport_id()))
}

pub(super) fn notice(ctx: &egui::Context, message: &str) {
    if message.is_empty() {
        return;
    }
    let id = notice_id(ctx);
    ctx.data_mut(|data| {
        let messages = data.get_temp_mut_or_default::<Vec<String>>(id);
        if !messages.iter().any(|item| item == message) {
            messages.push(message.to_owned());
        }
    });
}

pub(super) fn draw_notices(ctx: &egui::Context) -> (Vec<String>, f32) {
    let id = notice_id(ctx);
    let messages = ctx
        .data_mut(|data| data.remove_temp::<Vec<String>>(id))
        .unwrap_or_default();
    let screen = ctx.screen_rect();
    let mut top = screen.top() + (screen.width() * 0.04).clamp(4.0, 20.0);
    for message in &messages {
        top = paint_notice(ctx, message, top, 1.0) + 6.0;
    }
    (messages, top)
}

fn paint_notice(ctx: &egui::Context, message: &str, top: f32, opacity: f32) -> f32 {
    let screen = ctx.screen_rect();
    let margin = (screen.width() * 0.04).clamp(4.0, 20.0);
    let horizontal_padding = 16.0;
    let vertical_padding = 11.0;
    let wrap_width = (screen.width() - 2.0 * margin).min(460.0) - 2.0 * horizontal_padding;
    let text_height = screen.bottom() - top - margin - 2.0 * vertical_padding;
    let font = FontId::proportional(16.0);
    let row_height = ctx.fonts(|fonts| fonts.row_height(&font));
    if wrap_width <= 0.0 || text_height < row_height {
        return top;
    }

    let mut painter = ctx
        .layer_painter(LayerId::new(Order::Foreground, Id::new("rcr.toast")))
        .with_clip_rect(screen);
    painter.set_opacity(opacity);
    let palette = theme::palette();
    let ink = theme::color(palette.ink);
    let mut text = egui::text::LayoutJob::simple(
        message.to_owned(),
        font,
        egui::Color32::PLACEHOLDER,
        wrap_width,
    );
    text.wrap.max_rows = (text_height / row_height) as usize;
    let galley = painter.layout_job(text);
    let padding = egui::vec2(horizontal_padding, vertical_padding);
    let size = galley.size() + 2.0 * padding;
    let origin = egui::pos2(screen.center().x - size.x / 2.0, top);
    let panel = Rect::from_min_size(origin, size);
    let cut = 10.0;
    if theme::theme_style() == theme::ThemeStyle::Apple {
        painter.rect_filled(panel, 12, theme::color(palette.panel));
        painter.rect_stroke(
            panel,
            12,
            Stroke::new(1.0_f32, theme::color(palette.rule)),
            egui::StrokeKind::Inside,
        );
    } else {
        painter.add(Shape::convex_polygon(
            vec![
                panel.left_top(),
                panel.right_top(),
                panel.right_bottom() - egui::vec2(0.0, cut),
                panel.right_bottom() - egui::vec2(cut, 0.0),
                panel.left_bottom(),
            ],
            theme::color(palette.panel),
            Stroke::new(1.0_f32, ink),
        ));
    }
    painter.galley(origin + padding, galley, ink);
    panel.bottom()
}

fn animation(elapsed: Duration, animated: bool) -> Option<(f32, f32)> {
    if elapsed >= LIFETIME {
        return None;
    }
    if !animated {
        return Some((0.0, 1.0));
    }
    if elapsed < ENTER {
        let progress = elapsed.as_secs_f32() / ENTER.as_secs_f32();
        let remaining = (1.0 - progress).powi(3);
        Some((-10.0 * remaining, 1.0 - remaining))
    } else if elapsed >= EXIT_AT {
        let progress = (elapsed - EXIT_AT).as_secs_f32() / (LIFETIME - EXIT_AT).as_secs_f32();
        Some((-6.0 * progress.powi(2), 1.0 - progress))
    } else {
        Some((0.0, 1.0))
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
    fn foreground_notice_leaves_underlying_widget_geometry_and_input_intact() {
        use egui::{Event, Modifiers, PointerButton, Pos2};

        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(320.0, 180.0));
        let pointer = egui::pos2(160.0, 28.0);
        let draw = |show_notice, events| {
            let mut response = None;
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if show_notice {
                            notice(ctx, "Connecting to device");
                        }
                        response = Some(ui.put(
                            Rect::from_center_size(pointer, egui::vec2(140.0, 32.0)),
                            egui::Button::new("Cancel connection"),
                        ));
                    });
                    draw_notices(ctx);
                },
            );
            (output, response.unwrap())
        };
        let (_, baseline) = draw(false, vec![]);
        let (output, shown) = draw(true, vec![]);
        assert_eq!(shown.rect, baseline.rect);
        let last = output.shapes.last().unwrap();
        assert!(
            matches!(&last.shape, Shape::Text(text) if text.galley.text() == "Connecting to device")
        );

        let event = |pressed| Event::PointerButton {
            pos: pointer,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        draw(true, vec![Event::PointerMoved(pointer), event(true)]);
        let (_, release) = draw(true, vec![event(false)]);
        assert_eq!(release.rect, baseline.rect);
        assert!(release.clicked());
    }

    #[test]
    fn animation_moves_and_fades_at_both_ends() {
        assert_eq!(animation(Duration::ZERO, true), Some((-10.0, 0.0)));
        assert_eq!(animation(ENTER, true), Some((0.0, 1.0)));
        assert_eq!(animation(EXIT_AT, true), Some((0.0, 1.0)));
        for elapsed in [ENTER / 2, (EXIT_AT + LIFETIME) / 2] {
            let (offset, opacity) = animation(elapsed, true).unwrap();
            assert!(offset < 0.0 && opacity > 0.0 && opacity < 1.0);
            assert_eq!(animation(elapsed, false), Some((0.0, 1.0)));
        }
        assert_eq!(animation(Duration::ZERO, false), Some((0.0, 1.0)));
        assert_eq!(animation(LIFETIME, true), None);
        assert_eq!(animation(LIFETIME, false), None);
    }
}
