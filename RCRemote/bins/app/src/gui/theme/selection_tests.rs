use super::*;
use crate::gui::{layout::Page, state::Snapshot, theme};

#[test]
fn style_round_trips_without_changing_existing_appearance() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("rcr-theme-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("appearance"), b"dark").unwrap();
    assert_eq!(ThemeStyle::load(&root), ThemeStyle::Endfield);
    for choice in [ThemeStyle::Apple, ThemeStyle::Endfield] {
        choice.save(&root).unwrap();
        assert_eq!(ThemeStyle::load(&root), choice);
        assert_eq!(std::fs::read(root.join("appearance")).unwrap(), b"dark");
    }
    std::fs::write(root.join(STYLE_FILE), b"unrecognized").unwrap();
    assert_eq!(ThemeStyle::load(&root), ThemeStyle::Endfield);
    std::fs::remove_dir_all(root).unwrap();
}

fn contrast(first: u32, second: u32) -> f64 {
    let luminance = |rgb: u32| {
        let linear = |shift: u32| {
            let c = f64::from((rgb >> shift) & 255) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        linear(0) * 0.2126 + linear(8) * 0.7152 + linear(16) * 0.0722
    };
    let (a, b) = (luminance(first), luminance(second));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[test]
fn both_apple_palettes_keep_labels_actions_and_focus_legible() {
    for dark in [false, true] {
        let p = ThemeStyle::Apple.palette(dark);
        assert_ne!(p.paper, p.panel);
        assert_ne!(p.accent, ThemeStyle::Endfield.palette(dark).accent);
        for surface in [p.paper, p.panel, p.chip] {
            assert!(contrast(p.ink, surface) >= 4.5);
            assert!(contrast(p.ink2, surface) >= 4.5);
            assert!(contrast(p.trace, surface) >= 3.0);
        }
        assert!(contrast(p.on_accent, p.accent) >= 4.5);
        assert!(
            contrast(p.ink, p.accent) >= 3.0,
            "switch knob and help symbol"
        );
        for surface in [p.bar, p.bar_chip] {
            assert!(contrast(p.bar_ink, surface) >= 4.5);
            assert!(contrast(p.bar_ink2, surface) >= 4.5);
        }
    }
}

#[test]
fn native_widgets_switch_in_both_appearances_and_restore_the_original_styles() {
    use egui::Theme::{Dark, Light};
    let ctx = egui::Context::default();
    ctx.set_theme(egui::ThemePreference::System);
    ctx.style_mut_of(Dark, |style| style.spacing.item_spacing.x = 19.0);
    let original = [ctx.style_of(Light), ctx.style_of(Dark)];
    let mut styles = NativeStyles::default();
    for (mode, dark) in [(Light, false), (Dark, true), (Light, false)] {
        styles.apply(&ctx, ThemeStyle::Apple, dark);
        let style = ctx.style();
        assert_eq!(ctx.theme(), mode);
        assert_eq!(
            style.visuals.panel_fill,
            color(ThemeStyle::Apple.palette(dark).paper)
        );
        assert_eq!(style.spacing.interact_size, vec2(44.0, 44.0));
        assert_eq!(style.spacing.item_spacing, vec2(8.0, 8.0));
    }
    styles.apply(&ctx, ThemeStyle::Endfield, false);
    assert!(Arc::ptr_eq(&original[0], &ctx.style_of(Light)));
    assert!(Arc::ptr_eq(&original[1], &ctx.style_of(Dark)));
    assert_eq!(
        ctx.options(|o| o.theme_preference),
        egui::ThemePreference::System
    );

    let mut style = egui::Style::default();
    apple::configure(&mut style, false, true);
    assert_eq!(style.animation_time, 0.0);
}

#[test]
fn settings_picker_is_reachable_and_clickable_at_minimum_window_size() {
    let ctx = egui::Context::default();
    theme::load_fonts(&ctx);
    let screen = theme::rc(0, 0, 560, 400);
    let settings = Snapshot {
        page: Page::Settings,
        ..Default::default()
    };
    let layout = Layout::new(screen, 96, &settings);
    let rect = picker_rect(&layout, true);
    assert!(screen.rect().contains_rect(rect.expand(4.0)));
    for width in [560, 880, 1440] {
        for height in [400, 450, 600] {
            let bounds = theme::rc(0, 0, width, height);
            let layout = Layout::new(bounds, 96, &settings);
            let row = picker_rect(&layout, true);
            assert!(bounds.rect().contains_rect(row));
            let status_bottom = layout.settings_rows.last().unwrap().bottom
                + scale(12, layout.dpi)
                + scale(36, layout.dpi);
            assert!(row.top() >= status_bottom as f32);
        }
    }
    assert!(layout
        .buttons
        .iter()
        .all(|b| !b.rect.rect().intersects(rect)));
    // Exercise the edge of each 44-point target, well outside the label.
    for (current, target, x) in [
        (
            ThemeStyle::Apple,
            ThemeStyle::Endfield,
            rect.right() - 180.0,
        ),
        (ThemeStyle::Endfield, ThemeStyle::Apple, rect.right() - 4.0),
    ] {
        let at = pos2(x, rect.top() + 2.0);
        let frame = |events| {
            let mut action = None;
            let input = egui::RawInput {
                screen_rect: Some(screen.rect()),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    action = choices(ui, rect, current);
                });
            });
            action
        };
        frame(vec![]);
        let click = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        assert_eq!(
            frame(vec![egui::Event::PointerMoved(at), click(true)]),
            None
        );
        assert_eq!(frame(vec![click(false)]), Some(target));
    }
}
