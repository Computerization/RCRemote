//! Win32 session toolbar, rate controls and parameter overlay.

use super::*;

/// The advanced figures over the picture: a translucent black plate with light
/// text, in the bottom right corner. It never takes a click, so the picture
/// stays fully controllable underneath.
pub fn draw_overlay(dc: HDC, layout: &Layout, state: &AppState) {
    let pal = palette();
    let p = |n| scale(n, layout.dpi);
    let w = layout.window.right;
    let h = layout.window.bottom;
    let rows = crate::frontend::SessionStats {
        route: state.route,
        peer: state.peer.as_ref(),
        size: state.remote_size,
        fps: state.fps,
        kbps: state.kbps,
        rtt: state.rtt,
        target_fps: state.target_fps,
        bitrate_cap: state.bitrate_kbps,
        monitor: state.monitor,
        monitors: state.monitors,
        true_color: state.actual_true_color,
        view_only: state.view_only,
        clipboard: state.clipboard_sync,
    }
    .rows();
    let line_h = p(20);
    let pad = p(12);
    let label_w = p(76);
    let value_w = p(200);
    let plate_w = label_w + value_w + pad * 2;
    let plate_h = line_h * rows.len() as i32 + pad * 2 + if state.limited { line_h } else { 0 };
    let plate = rc(
        w - plate_w - p(16),
        h - plate_h - p(16),
        w - p(16),
        h - p(16),
    );

    // A translucent black plate: the picture shows through, the text stays
    // readable on any picture.
    unsafe {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 200,
            AlphaFormat: 0,
        };
        let dc_mem = CreateCompatibleDC(dc);
        let bitmap = CreateCompatibleBitmap(dc, plate.right - plate.left, plate.bottom - plate.top);
        if !dc_mem.is_invalid() && !bitmap.is_invalid() {
            let old = SelectObject(dc_mem, bitmap);
            fill(
                dc_mem,
                rc(0, 0, plate.right - plate.left, plate.bottom - plate.top),
                0,
            );
            let _ = AlphaBlend(
                dc,
                plate.left,
                plate.top,
                plate.right - plate.left,
                plate.bottom - plate.top,
                dc_mem,
                0,
                0,
                plate.right - plate.left,
                plate.bottom - plate.top,
                blend,
            );
            SelectObject(dc_mem, old);
            let _ = DeleteObject(bitmap);
        }
        if !dc_mem.is_invalid() {
            let _ = DeleteDC(dc_mem);
        }
    }

    frame(dc, plate, pal.bar_rule);

    let mut y = plate.top + pad;
    for (label, value) in &rows {
        type_line(
            dc,
            rc(plate.left + pad, y, plate.left + pad + label_w, y + line_h),
            label,
            pal.bar_ink2,
            p(13),
            Face::Bold,
            DT_LEFT,
        );
        type_line(
            dc,
            rc(plate.left + pad + label_w, y, plate.right - pad, y + line_h),
            value,
            pal.bar_ink,
            p(14),
            Face::FieldBold,
            DT_LEFT,
        );
        y += line_h;
    }
    if state.limited {
        // The one figure that needs attention gets the accent.
        let cell = rc(plate.left + pad, y, plate.right - pad, y + line_h);
        fill(dc, cell, pal.accent);
        type_line(
            dc,
            cell,
            crate::frontend::RATE_LIMITED,
            pal.on_accent,
            p(13),
            Face::Bold,
            DT_CENTER,
        );
    }
}

/// The limit of the preset at an index, in the order the panel lays them out.
pub fn preset_kbps(index: u8) -> u32 {
    rcremote::rate::BITRATE_PRESETS_KBPS
        .get(usize::from(index) + 1)
        .copied()
        .unwrap_or(0)
}

/// The custom rate panel: the current limit as a figure, a slider, two step
/// buttons and the presets. Everything in it changes the limit at once.
fn draw_rate_panel(
    dc: HDC,
    layout: &Layout,
    state: &AppState,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    pal: Palette,
) {
    let p = |n| scale(n, layout.dpi);
    let panel = layout.rate_panel;
    let track = layout.rate_track;
    reveal(dc, panel, progress(motion.scene_ms, 0, 200), 0, || {
        fill(dc, panel, pal.panel);
        frame(dc, panel, pal.ink);
        fill(
            dc,
            rc(panel.left, panel.top, panel.left + p(6), panel.bottom),
            pal.accent,
        );
    });
    type_tracked(
        dc,
        rc(
            panel.left + p(24),
            panel.top + p(16),
            panel.right - p(24),
            panel.top + p(34),
        ),
        "// BANDWIDTH",
        pal.ink2,
        p(11),
        Face::Eyebrow,
        p(2),
        DT_LEFT,
    );
    // The limit as a figure, so the value is readable at a glance.
    type_line(
        dc,
        rc(
            panel.left + p(24),
            panel.top + p(36),
            panel.right - p(24),
            panel.top + p(76),
        ),
        &rcremote::rate::preset_label(state.bitrate_kbps),
        pal.ink,
        p(30),
        Face::FieldBold,
        DT_LEFT,
    );
    type_line(
        dc,
        rc(
            panel.left + p(24),
            panel.top + p(70),
            panel.right - p(24),
            panel.top + p(90),
        ),
        "码率上限",
        pal.ink2,
        p(13),
        Face::Note,
        DT_LEFT,
    );

    // The slider: a track with a filled part and a square knob. The knob's
    // position carries the value, so it does not rely on colour.
    let position = rcremote::rate::kbps_to_slider(state.bitrate_kbps);
    let knob = p(10);
    let span = track.right - track.left;
    let knob_x = track.left + ((span as f32) * position) as i32;
    fill(
        dc,
        rc(
            track.left,
            track.top + p(8),
            track.right,
            track.bottom - p(8),
        ),
        pal.chip,
    );
    frame(
        dc,
        rc(
            track.left,
            track.top + p(8),
            track.right,
            track.bottom - p(8),
        ),
        pal.ink2,
    );
    fill(
        dc,
        rc(
            track.left,
            track.top + p(8),
            knob_x.max(track.left + 1),
            track.bottom - p(8),
        ),
        pal.ink,
    );
    fill(
        dc,
        rc(
            knob_x - knob / 2,
            track.top + p(2),
            knob_x + knob / 2,
            track.bottom - p(2),
        ),
        pal.accent,
    );
    frame(
        dc,
        rc(
            knob_x - knob / 2,
            track.top + p(2),
            knob_x + knob / 2,
            track.bottom - p(2),
        ),
        pal.ink,
    );

    // The ends of the scale, so the range is known.
    type_line(
        dc,
        rc(
            track.left,
            track.bottom + p(2),
            track.left + p(90),
            track.bottom + p(20),
        ),
        &rcremote::rate::preset_label(rcremote::rate::BITRATE_MIN_KBPS),
        pal.ink2,
        p(12),
        Face::Field,
        DT_LEFT,
    );
    type_line(
        dc,
        rc(
            track.right - p(90),
            track.bottom + p(2),
            track.right,
            track.bottom + p(20),
        ),
        &rcremote::rate::preset_label(rcremote::rate::BITRATE_MAX_KBPS),
        pal.ink2,
        p(12),
        Face::Field,
        DT_RIGHT,
    );

    for b in &layout.buttons {
        if b.rect.left >= panel.left
            && b.rect.right <= panel.right
            && b.rect.top >= panel.top
            && b.rect.bottom <= panel.bottom
        {
            // The preset chips show their own limit.
            if b.action == Action::BandwidthPreset {
                let label = rcremote::rate::preset_label(preset_kbps(b.group));
                let base = if b.on { pal.accent } else { pal.chip };
                clipped_corner(dc, b.rect, p(6), base);
                type_line(dc, b.rect, &label, pal.ink, p(13), Face::Field, DT_CENTER);
                if hover == Some((b.action, b.group)) {
                    clipped_corner(dc, b.rect, p(6), pal.accent);
                    type_line(dc, b.rect, &label, pal.ink, p(13), Face::Field, DT_CENTER);
                }
                if focus == Some((b.action, b.group)) {
                    outline(dc, grow(b.rect, p(3)), p(6), pal.trace, p(2));
                }
            } else {
                draw_button(dc, b, hover, focus, motion, layout.dpi, pal);
            }
        }
    }
}

/// The session bar: actions on the left, live figures on the right. Nothing
/// important sits at the bottom edge of the window.
pub(super) fn draw_session_bar(
    dc: HDC,
    layout: &Layout,
    state: &AppState,
    hover: Option<(Action, u8)>,
    focus: Option<(Action, u8)>,
    motion: MotionFrame,
    pal: Palette,
) {
    let p = |n| scale(n, layout.dpi);
    let w = layout.window.right;
    let bottom = layout.header.bottom;
    let t = motion.scene_ms;
    fill(dc, rc(0, 0, w, bottom), pal.bar);

    for (i, b) in layout.buttons.iter().enumerate() {
        let delay = (i as u64 % 7) * 38;
        reveal(dc, b.rect, progress(t, delay, 220), p(13), || {
            draw_button(dc, b, hover, focus, motion, layout.dpi, pal);
        });
    }

    if state.rate_panel {
        draw_rate_panel(dc, layout, state, hover, focus, motion, pal);
    }

    // A status message appears as its own strip under the bar, so the figures
    // stay readable.
    if !state.status.is_empty() {
        let strip = rc(p(20), bottom + p(14), w - p(20), bottom + p(14 + 38));
        reveal(dc, strip, progress(motion.status_ms, 0, 280), p(16), || {
            fill(dc, strip, pal.bar);
            fill(
                dc,
                rc(strip.left, strip.top, strip.left + p(6), strip.bottom),
                pal.accent,
            );
            type_line(
                dc,
                rc(
                    strip.left + p(18),
                    strip.top,
                    strip.right - p(12),
                    strip.bottom,
                ),
                &state.status,
                pal.bar_ink,
                p(14),
                Face::Bold,
                DT_LEFT,
            );
        });
    }
}
