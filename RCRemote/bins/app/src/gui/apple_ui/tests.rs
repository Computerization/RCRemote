use super::super::{Layout, Motion, NoBackend, Snapshot};
use super::*;
use crate::account::Account;
use crate::hub::Agent;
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
            toast_until: None,
            page: Page::Home,
            note_row: None,
            status: String::new(),
            account,
            account_from: Page::Home,
            organization: Agent::isolated(),
            organization_page: organization::Page::default(),
            organization_from: Page::Home,
            native_styles: Default::default(),
            logout_account_after_organization: false,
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
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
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
    assert!(node(&signed_in.frame(vec![]), "fixture-user").bounds().is_some());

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
    assert!(icon.vertices.iter().any(|vertex| vertex.pos.x >= 0.0 && vertex.pos.y >= 0.0));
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
