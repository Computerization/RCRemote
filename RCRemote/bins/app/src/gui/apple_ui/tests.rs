use super::super::{Layout, Motion, NoBackend, Snapshot};
use super::*;
use crate::account::Account;
use crate::hub::Agent;
use crate::locale::{with_language, Language};
use egui::{accesskit, Event, Key, Modifiers, Pos2, RawInput, Rect};

struct Window {
    ctx: Context,
    app: Controller,
    size: egui::Vec2,
}

impl Window {
    fn new(width: f32, height: f32) -> Self {
        let ctx = Context::default();
        ctx.enable_accesskit();
        theme::load_fonts(&ctx);
        let snapshot = Snapshot::default();
        let mut account = Account::empty();
        account.identity = None;
        account.cancel();
        let app = Controller {
            apple_navigation: Navigation::default(),
            fields: Default::default(),
            backend: Box::new(NoBackend),
            layout: Layout::new(theme::rc(0, 0, width as i32, height as i32), 96, &snapshot),
            snapshot,
            motion: Motion::new(true),
            hover: None,
            menu: None,
            local_options_pressed: false,
            toast: Default::default(),
            page: Page::Home,
            note_row: None,
            #[cfg(windows)]
            virtual_display: Default::default(),
            status: String::new(),
            account,
            account_from: Page::Home,
            organization: Agent::isolated(),
            organization_page: organization::Page::default(),
            admin_panel: None,
            organization_from: Page::Home,
            relay_from: Page::Home,
            native_styles: Default::default(),
            pending_update: None,
            device_dialog: None,
            sessions: Default::default(),
            next_session: 0,
            preview: Default::default(),
        };
        Self {
            ctx,
            app,
            size: vec2(width, height),
        }
    }
    fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
        self.frame_at(None, events)
    }

    fn frame_at(&mut self, time: Option<f64>, events: Vec<Event>) -> egui::FullOutput {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time,
            events,
            ..Default::default()
        };
        self.ctx
            .run(input, |ctx| self.app.frame(ctx, theme::ThemeStyle::Apple))
    }

    fn point(&mut self, pos: Pos2, pressed: bool) -> egui::FullOutput {
        self.frame(vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            },
        ])
    }
}

fn text_bounds(out: &egui::FullOutput, label: &str) -> Rect {
    out.shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == label => {
                Some(text.visual_bounding_rect())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing text: {label}"))
}

fn control_center(out: &egui::FullOutput, label: &str) -> Pos2 {
    let r = node(out, label).bounds().unwrap();
    egui::pos2((r.x0 + r.x1) as f32 / 2.0, (r.y0 + r.y1) as f32 / 2.0)
}

#[test]
fn management_entry_tracks_the_organization_administrator_in_both_styles() {
    with_language(Language::English, || {
        for style in [theme::ThemeStyle::Apple, theme::ThemeStyle::Endfield] {
            let mut window = Window::new(980.0, 680.0);
            window.app.set_page(Page::Organization);
            window.app.organization.state.signed_in = true;
            window.app.organization.state.online = true;
            window.app.organization.state.account = "test-account".into();
            window.app.organization.state.settings.url = "https://hub.example.test".into();
            for administrator in [false, true, false] {
                window.app.organization.state.administrator = administrator;
                let output = window.ctx.run(RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, window.size)),
                    ..Default::default()
                }, |ctx| window.app.frame(ctx, style));
                let can_open = output.shapes.iter().any(|shape| match &shape.shape {
                    egui::Shape::Text(text) => text.galley.text() == "Organization Management",
                    _ => false,
                });
                assert_eq!(can_open, administrator, "{style:?}");
            }
        }
    });
}

#[cfg(target_os = "macos")]
#[test]
fn organization_hosting_matches_the_existing_mac_sharing_controls() {
    with_language(Language::English, || {
        for style in [theme::ThemeStyle::Endfield, theme::ThemeStyle::Apple] {
            let mut w = Window::new(560.0, 540.0);
            w.app.backend = Box::new(crate::gui::macos::MacBackend::default());
            w.app.organization.state.signed_in = true;
            w.app.apple_navigation.current(true, false);
            w.app.apple_navigation.home = Some(Home::Local);
            let screen = Rect::from_min_size(Pos2::ZERO, w.size);
            let draw = |w: &mut Window| {
                w.ctx.run(
                    RawInput { screen_rect: Some(screen), ..Default::default() },
                    |ctx| w.app.frame(ctx, style),
                )
            };
            draw(&mut w);
            let output = draw(&mut w);
            let bounds = ["Share Mac", "Enable Organization Hosting"].map(|label| {
                let control = node(&output, label);
                assert_eq!(control.role(), accesskit::Role::Button);
                let text = text_bounds(&output, label);
                assert!(screen.contains_rect(text));
                control.bounds().unwrap()
            });
            assert!(bounds.iter().all(|rect| rect.y1 - rect.y0 >= f64::from(TOUCH)));
            assert!(
                bounds[0].x1 <= bounds[1].x0 || bounds[0].y1 <= bounds[1].y0,
                "the organization control must not overlap the existing Share Mac button"
            );
            w.app.organization.state.settings.can_host = true;
            w.app.organization.state.mac_host_available = true;
            let output = draw(&mut w);
            node(&output, "Stop Organization Hosting");
            node(&output, "Share Mac");
        }
    });
}

#[test]
fn switching_to_english_preserves_the_connection_editor_and_localizes_navigation() {
    for width in [560.0, 980.0] {
        let mut w = Window::new(width, 480.0);
        w.frame(vec![]);
        let old = w.frame(vec![]);
        node(&old, "粘贴");

        let id = egui::Id::new(("connection-field", FIELD_CODE));
        w.ctx.memory_mut(|m| m.request_focus(id));
        w.frame(vec![Event::Text("123".into())]);
        with_language(Language::English, || {
            let edited = w.frame(vec![Event::Text("4".into())]);
            assert_eq!(w.app.fields[FIELD_CODE], "1234");
            assert!(w.ctx.read_response(id).unwrap().has_focus());
            for label in ["My Devices", "Connect", "This Device", "Paste"] {
                node(&edited, label);
            }
            text_bounds(&edited, "Device Connection Code");
            let local = control_center(&edited, "This Device");
            w.point(local, true);
            let local = w.point(local, false);
            text_bounds(&local, "Remote Access");
            node(&local, "Open destination");
            node(&local, "Legacy Received Files");
        });
    }
}

#[test]
fn apple_settings_show_both_languages_and_put_appearance_last() {
    with_language(Language::English, || {
        let mut w = Window::new(560.0, 1100.0);
        w.app.set_page(Page::Settings);
        w.frame(vec![]);
        let out = w.frame(vec![]);
        #[cfg(windows)]
        {
            let entry = control_center(&out, "Configure Virtual Display");
            assert!(entry.y < text_bounds(&out, "Startup & Closing").top());
        }
        for pair in [
            "Startup & Closing",
            "Software Update",
            "Relay Node",
            "Performance Diagnostics",
            "Language",
            "Appearance",
        ]
        .windows(2)
        {
            assert!(text_bounds(&out, pair[0]).bottom() < text_bounds(&out, pair[1]).top());
        }
        for label in ["Decline Diagnostic Uploads", "简体中文", "English", "System", "Light", "Dark"] {
            node(&out, label);
        }
    });
}

#[test]
fn apple_language_picker_requests_the_new_language_in_one_click() {
    for (current, label, expected) in [
        (Language::Chinese, "English", 1),
        (Language::English, "简体中文", 0),
    ] {
        with_language(current, || {
            let ctx = Context::default();
            ctx.enable_accesskit();
            theme::load_fonts(&ctx);
            let render = |events| {
                let mut choice = None;
                let out = ctx.run(
                    RawInput {
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            choice = settings::language_row(ui);
                        });
                    },
                );
                (out, choice)
            };
            render(vec![]);
            let pos = control_center(&render(vec![]).0, label);
            for pressed in [true, false] {
                let (_, choice) = render(vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: Modifiers::NONE,
                    },
                ]);
                assert_eq!(choice, (!pressed).then_some(expected));
            }
        });
    }
}

#[test]
fn english_account_menu_tooltip_and_profile_are_readable_in_a_compact_window() {
    with_language(Language::English, || {
        let mut w = Window::new(560.0, 640.0);
        w.frame_at(Some(0.0), vec![]);
        let out = w.frame_at(Some(0.1), vec![]);
        node(&out, "Sign In");
        let pos = control_center(&out, "Organization and Settings");
        w.frame_at(Some(0.2), vec![Event::PointerMoved(pos)]);
        w.frame_at(Some(1.2), vec![]);
        let tooltip = w.frame_at(Some(1.3), vec![]);
        text_bounds(&tooltip, "Organization and Settings");
        w.point(pos, true);
        w.point(pos, false);
        let out = w.frame(vec![]);
        for label in ["Join Organization", "Settings"] {
            let r = text_bounds(&out, label);
            assert!(r.left() >= 0.0 && r.right() <= w.size.x);
            node(&out, label);
        }

        w.ctx.memory_mut(|memory| memory.close_popup());
        w.app.set_page(Page::Organization);
        let out = w.frame(vec![]);
        text_bounds(&out, "Organization Join Code");
        node(&out, "Join Organization");

        let state = &mut w.app.organization.state;
        state.signed_in = true;
        state.online = true;
        state.status = "组织接入设置已保存".into();
        state.account = "fixture-user".into();
        state.service_version = "1.8.9".into();
        w.frame(vec![]);
        let out = w.frame(vec![]);
        for label in [
            "Current Organization",
            "Organization settings saved",
            "Service Version  v1.8.9",
            "Device Name",
        ] {
            text_bounds(&out, label);
        }
        node(&out, "Save Device Profile");
        // The profile is scrollable and the access tree can name controls
        // below the visible pane. Scroll down before using pointer coordinates.
        w.frame(vec![
            Event::PointerMoved(Pos2::new(w.size.x / 2.0, w.size.y / 2.0)),
            Event::MouseWheel {
                unit: egui::MouseWheelUnit::Page,
                delta: vec2(0.0, -1.0),
                modifiers: Modifiers::NONE,
            },
        ]);
        let out = w.frame(vec![]);
        let leave = control_center(&out, "Leave Organization");
        let tabs = node(&out, "This Device").bounds().unwrap();
        assert!(
            leave.y < tabs.y0 as f32,
            "leave button is below the fold: {leave:?}"
        );
        w.point(leave, true);
        w.point(leave, false);
        assert!(w.app.apple_navigation.leave_organization);
        let out = w.frame(vec![]);
        text_bounds(&out, "Leave this organization?");
        node(&out, "Cancel");
        node(&out, "Leave");
    });
}

#[test]
fn english_github_sign_in_preserves_the_code_and_localizes_queued_status() {
    with_language(Language::English, || {
        let mut w = Window::new(560.0, 480.0);
        w.app.set_page(Page::Account);
        w.app.account.code = Some("WXYZ-1234".into());
        w.app.account.status = "验证码已复制，等待 GitHub 授权".into();
        w.frame(vec![]);
        let out = w.frame(vec![]);
        for label in [
            "GitHub Sign-In",
            "Verification code copied. Waiting for GitHub authorization.",
            "WXYZ-1234",
        ] {
            text_bounds(&out, label);
        }
        for label in ["Open GitHub", "Copy Code", "Cancel Sign-In"] {
            node(&out, label);
        }
    });
}

fn node<'a>(out: &'a egui::FullOutput, label: &str) -> &'a accesskit::Node {
    out.platform_output
        .accesskit_update
        .as_ref()
        .unwrap()
        .nodes
        .iter()
        .map(|(_, n)| n)
        .find(|n| n.label() == Some(label) && n.role() != accesskit::Role::Label)
        .unwrap_or_else(|| panic!("missing accessible control: {label}"))
}

#[test]
fn opening_a_second_test_window_does_not_inherit_either_identity() {
    let mut signed_in = Window::new(980.0, 610.0);
    signed_in.app.organization.state.signed_in = true;
    signed_in.app.account.identity = Some(crate::account::Identity {
        // A zero ID renders initials without requesting a GitHub avatar.
        id: 0,
        login: "fixture-user".into(),
        name: None,
    });
    signed_in.frame(vec![]);
    assert!(node(&signed_in.frame(vec![]), "fixture-user")
        .bounds()
        .is_some());

    let mut anonymous = Window::new(980.0, 610.0);
    assert!(!anonymous.app.organization.state.signed_in);
    assert!(anonymous.app.account.identity.is_none());
    anonymous.frame(vec![]);
    assert!(node(&anonymous.frame(vec![]), "登录").bounds().is_some());
}

#[test]
fn apple_toolbar_draws_the_bundled_application_icon() {
    let mut w = Window::new(980.0, 610.0);
    w.frame(vec![]);
    let out = w.frame(vec![]);
    let icon = out.shapes.iter().find_map(|shape| match &shape.shape {
        egui::Shape::Mesh(mesh) => Some(mesh),
        _ => None,
    });
    // The header artwork is the only texture-backed shape on the page.
    let icon = icon.expect("Apple toolbar must draw the bundled application icon");
    assert!(icon.texture_id != egui::TextureId::default());
    assert!(icon
        .vertices
        .iter()
        .any(|vertex| vertex.pos.x >= 0.0 && vertex.pos.y >= 0.0));
}
#[test]
fn anonymous_and_joined_land_on_the_relevant_destination_and_keep_user_selection() {
    let mut nav = Navigation::default();
    assert_eq!(nav.current(false, false), Home::Connect);
    nav.home = Some(Home::Local);
    assert_eq!(nav.current(false, false), Home::Local);
    assert_eq!(nav.current(true, false), Home::Devices);
    assert_eq!(nav.current(false, false), Home::Connect);
    assert_eq!(nav.current(true, true), Home::Connect);
}

#[test]
fn responsive_navigation_has_named_nonoverlapping_touch_targets_and_centered_editor() {
    for (w, h) in [
        (560.0, 400.0),
        (743.0, 480.0),
        (744.0, 480.0),
        (980.0, 610.0),
        (1600.0, 900.0),
    ] {
        let mut window = Window::new(w, h);
        window.frame(vec![]);
        let output = window.frame(vec![]);
        let selected = node(&output, Home::Connect.title());
        assert_eq!(selected.toggled(), Some(accesskit::Toggled::True));
        let rects = Home::ALL.map(|dest| node(&output, dest.title()).bounds().unwrap());
        for r in rects {
            assert!(r.width() >= 44.0 && r.height() >= 44.0);
            assert!(r.x0 >= 0.0 && r.y0 >= 0.0 && r.x1 <= f64::from(w) && r.y1 <= f64::from(h));
        }
        if w < SIDEBAR_BREAKPOINT {
            assert!(rects[0].x1 <= rects[1].x0 && rects[1].x1 <= rects[2].x0);
        } else {
            assert!(rects[0].y1 <= rects[1].y0 && rects[1].y1 <= rects[2].y0);
        }
        let p = theme::palette();
        let tint = theme::color(p.panel).lerp_to_gamma(theme::color(p.accent), 0.13);
        let active = rects[1];
        let active = Rect::from_min_max(
            egui::pos2(active.x0 as f32, active.y0 as f32),
            egui::pos2(active.x1 as f32, active.y1 as f32),
        );
        assert!(output.shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Rect(rect)
                if rect.fill == tint && rect.corner_radius.nw == 16
                    && active.contains_rect(rect.rect) && rect.rect.width() >= 44.0)
        }), "the selected destination has a tinted Material surface");
        let id = egui::Id::new(("connection-field", FIELD_CODE));
        let edit = window.ctx.read_response(id).unwrap().rect;
        assert!(edit.width() >= TOUCH && edit.height() >= TOUCH && edit.right() <= w);
        window.ctx.memory_mut(|m| m.request_focus(id));
        let output = window.frame(vec![Event::Text("123".into())]);
        let caret = output.platform_output.ime.unwrap().cursor_rect;
        assert!((caret.center().y - edit.center().y).abs() <= 1.0);
        assert_eq!(window.app.fields[FIELD_CODE], "123");
    }
}

#[test]
fn destinations_activate_on_release_and_with_keyboard() {
    let mut w = Window::new(560.0, 400.0);
    w.frame(vec![]);
    let output = w.frame(vec![]);
    let r = node(&output, "本机").bounds().unwrap();
    let pos = egui::pos2((r.x0 + r.x1) as f32 / 2.0, (r.y0 + r.y1) as f32 / 2.0);
    w.point(pos, true);
    assert_eq!(w.app.apple_navigation.home, Some(Home::Connect));
    w.point(pos, false);
    assert_eq!(w.app.apple_navigation.home, Some(Home::Local));
    // Tab from the selected tab into the local content, then activate a tab
    // using only keyboard focus traversal.
    let key = |key, pressed| Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    let mut found = false;
    for _ in 0..24 {
        let out = w.frame(vec![key(Key::Tab, true)]);
        w.frame(vec![key(Key::Tab, false)]);
        let a = out.platform_output.accesskit_update.unwrap();
        if a.nodes
            .iter()
            .any(|(id, n)| *id == a.focus && n.label() == Some("我的设备"))
        {
            found = true;
            break;
        }
    }
    assert!(found, "Tab must reach the device destination");
    w.frame(vec![key(Key::Enter, true)]);
    assert_eq!(w.app.apple_navigation.home, Some(Home::Devices));
}

#[test]
fn devices_explain_incompatibility_and_keep_long_names_inside_the_pane() {
    let mut w = Window::new(560.0, 400.0);
    let state = &mut w.app.organization.state;
    state.signed_in = true;
    state.online = true;
    let name = "实验室设备".repeat(24);
    state.devices = vec![rcremote::hub::Device {
        host_epoch: None,
        id: "desk".into(),
        name: name.clone(),
        can_host: true,
        account: "student".into(),
        version: "1.0".into(),
        protocol: 0,
    }];
    w.frame(vec![]);
    let out = w.frame(vec![]);
    let name_bounds = out
        .shapes
        .iter()
        .find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == name => Some(t.visual_bounding_rect()),
            _ => None,
        })
        .unwrap();
    assert!(name_bounds.left() >= 0.0 && name_bounds.right() < w.size.x - 88.0);
    let nodes = &out.platform_output.accesskit_update.unwrap().nodes;
    assert!(nodes
        .iter()
        .any(|(_, n)| n.value().is_some_and(|v| v.contains("协议不兼容"))));
    let connect_label = format!("连接{name}");
    assert!(nodes.iter().any(|(_, n)| {
        n.role() == accesskit::Role::Button
            && n.label() == Some(connect_label.as_str())
            && n.is_disabled()
    }));
}

#[test]
fn a_locked_connection_editor_does_not_accept_paste_or_submit() {
    let mut w = Window::new(980.0, 610.0);
    w.frame(vec![]);
    let id = egui::Id::new(("connection-field", FIELD_CODE));
    w.ctx.memory_mut(|m| m.request_focus(id));
    w.frame(vec![Event::Text("123".into())]);
    w.app.apple_navigation.leave_organization = true;
    w.frame(vec![
        Event::Paste("456".into()),
        Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        },
    ]);
    assert_eq!(w.app.fields[FIELD_CODE], "123");
    assert!(w.app.status.is_empty());
}

#[test]
fn paste_button_replaces_the_previous_code_when_clipboard_delivery_is_async() {
    let mut w = Window::new(560.0, 400.0);
    w.app.fields[FIELD_CODE] = "previous".into();
    w.frame(vec![]);
    let out = w.frame(vec![]);
    let r = node(&out, "粘贴").bounds().unwrap();
    let pos = egui::pos2((r.x0 + r.x1) as f32 / 2.0, (r.y0 + r.y1) as f32 / 2.0);
    w.point(pos, true);
    let click = w.point(pos, false);
    assert!(click
        .viewport_output
        .values()
        .flat_map(|v| &v.commands)
        .any(|c| matches!(c, egui::ViewportCommand::RequestPaste)));
    w.frame(vec![Event::Paste("replacement".into())]);
    assert_eq!(w.app.fields[FIELD_CODE], "replacement");
}
