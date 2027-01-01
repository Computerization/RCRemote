use super::super::{color, DARK, LIGHT};
use super::*;
use egui::vec2;

#[test]
fn client_uses_material_palette_in_both_color_modes() {
    let style = theme_style();
    assert_eq!(style, ThemeStyle::Endfield);
    assert_eq!(style.palette(false).paper, LIGHT.paper);
    assert_eq!(style.palette(true).paper, DARK.paper);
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
fn material_native_controls_match_the_canvas_in_both_modes() {
    for dark in [false, true] {
        let p = ThemeStyle::Endfield.palette(dark);
        let mut style = egui::Style::default();
        material(&mut style, dark);
        let v = style.visuals;
        assert_eq!(v.panel_fill, color(p.paper));
        assert_eq!(v.window_fill, color(p.panel));
        assert_eq!(v.selection.stroke.color, color(p.ink));
        for surface in [p.paper, p.panel, p.chip, p.bar_chip] {
            assert!(contrast(p.ink, surface) >= 4.5);
            assert!(contrast(p.ink2, surface) >= 4.5);
            assert!(contrast(p.trace, surface) >= 3.0);
        }
        assert_ne!(
            v.widgets.inactive.weak_bg_fill,
            v.widgets.hovered.weak_bg_fill
        );
        assert_eq!(v.widgets.active.expansion, 0.0);
    }
}
