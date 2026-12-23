//! Unit tests: the guard decisions, the key tables, release-all bookkeeping,
//! and the never-suppress-local-input source contract.

use foreign_types::ForeignType;
use senpi_desktop_core::backend::{Modifiers, MouseButton, PointerEvent};
use senpi_desktop_core::error::ErrorCode;
use senpi_desktop_core::keys::KeyName;
use senpi_desktop_core::types::DesktopWindow;

use super::cgevent::{
    event_source, get_local_events_filter_during_suppression_state,
    get_local_events_suppression_interval, LOCAL_EVENT_FILTER, REMOTE_MOUSE_DRAG,
    SUPPRESSION_INTERVAL,
};
use super::guard;
use super::held::{ButtonRoute, Held, HeldButton, HeldKey, KeyRoute};
use super::keys;

fn window(id: &str, app: &str) -> DesktopWindow {
    DesktopWindow {
        id: id.to_string(),
        title: String::new(),
        app: app.to_string(),
        pid: Some(42),
        x: 0,
        y: 0,
        width: 800,
        height: 600,
        focused: false,
        elevated: None,
    }
}

#[test]
fn event_source_never_suppresses_local_input() {
    let source = event_source().expect("Quartz event source");
    // SAFETY: `source` remains live for both CoreGraphics getter calls.
    unsafe {
        assert_eq!(get_local_events_suppression_interval(source.as_ptr()), 0.0);
        assert_eq!(
            get_local_events_filter_during_suppression_state(source.as_ptr(), SUPPRESSION_INTERVAL),
            LOCAL_EVENT_FILTER,
        );
        assert_eq!(
            get_local_events_filter_during_suppression_state(source.as_ptr(), REMOTE_MOUSE_DRAG),
            LOCAL_EVENT_FILTER,
        );
    }
}

#[test]
fn guard_refuses_chromium_right_clicks_and_canvas_stacks_only() {
    let chrome = window("1", "Google Chrome");
    let error = guard::guard(&chrome, "click", Some(MouseButton::Right)).unwrap_err();
    assert_eq!(error.code, ErrorCode::BackgroundUnavailable);
    assert!(error
        .message
        .contains("coerces synthetic background right-click"));
    assert_eq!(
        guard::guard(&chrome, "click", Some(MouseButton::Left)),
        Ok(())
    );
    assert_eq!(guard::guard(&chrome, "keyboard", None), Ok(()));

    let blender = window("2", "Blender");
    let error = guard::guard(&blender, "pointer move", None).unwrap_err();
    assert!(error.message.contains("canvas/game input stack"));

    assert_eq!(
        guard::guard(&window("3", "TextEdit"), "click", None),
        Ok(())
    );
    let chromium_name = window("4", "Chromium Helper");
    assert_eq!(
        guard::guard(&chromium_name, "click", Some(MouseButton::Middle)),
        Ok(())
    );
}

#[test]
fn pointer_kind_and_button_classify_every_variant() {
    let click = PointerEvent::Click {
        x: 1.0,
        y: 2.0,
        button: MouseButton::Right,
        count: 1,
        modifiers: Modifiers::default(),
    };
    assert_eq!(guard::pointer_kind(&click), "click");
    assert_eq!(guard::pointer_button(&click), Some(MouseButton::Right));
    let scroll = PointerEvent::Scroll {
        x: 0.0,
        y: 0.0,
        dx: 1.0,
        dy: 1.0,
    };
    assert_eq!(guard::pointer_kind(&scroll), "scroll");
    assert_eq!(guard::pointer_button(&scroll), None);
}

#[test]
fn key_table_covers_named_keys_letters_and_refuses_the_rest() {
    let us = |key| keys::key_code(key, false, &|_, _| None);
    assert_eq!(us(KeyName::Meta), Ok(55));
    assert_eq!(us(KeyName::Enter), Ok(36));
    assert_eq!(us(KeyName::F12), Ok(111));
    assert_eq!(us(KeyName::Char('Q')), Ok(12));
    assert_eq!(us(KeyName::Char('=')), Ok(24));
    let error = us(KeyName::Char('é')).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidKey);
    assert!(error.message.contains("no macOS virtual keycode"));
}

/// The keys of the French AZERTY layout that differ from US, and the keypad 1.
fn azerty(code: u16, _command: bool) -> Option<char> {
    match code {
        0 => Some('q'),
        6 => Some('w'),
        12 => Some('a'),
        13 => Some('z'),
        18 => Some('&'),
        19 => Some('é'),
        41 => Some('m'),
        83 => Some('1'),
        _ => None,
    }
}

#[test]
fn characters_follow_the_layout_and_fall_back_to_the_us_position() {
    let code = |character| keys::key_code(KeyName::Char(character), true, &azerty);
    assert_eq!(code('a'), Ok(12));
    assert_eq!(code('q'), Ok(0));
    assert_eq!(code('M'), Ok(41));
    assert_eq!(code('É'), Ok(19));
    assert_eq!(code('c'), Ok(8), "not in the layout: US position");
    assert_eq!(code('1'), Ok(18), "the keypad is not used");
}

#[test]
fn a_command_chord_reads_the_command_layer_of_the_layout() {
    // Russian: the Command layer is Latin, the plain one is Cyrillic with the
    // full stop on the US slash key.
    let russian = |code: u16, command: bool| match (code, command) {
        (8, true) => Some('c'),
        (8, false) => Some('с'),
        (47, true) | (44, false) => Some('.'),
        (44, true) => Some('/'),
        (47, false) => Some('ю'),
        _ => None,
    };
    let code = |character, command| keys::key_code(KeyName::Char(character), command, &russian);
    assert_eq!(code('c', true), Ok(8));
    assert_eq!(code('.', true), Ok(47));
    assert_eq!(code('.', false), Ok(44));
    assert_eq!(code('c', false), Ok(8), "Latin letters fall back");
}

#[test]
fn a_chord_resolves_every_key_before_the_first_press() {
    assert_eq!(
        keys::chord_codes(&[KeyName::Meta, KeyName::Char('a')], &azerty),
        Ok(vec![(KeyName::Meta, 55), (KeyName::Char('a'), 12)])
    );
    let error = keys::chord_codes(&[KeyName::Meta, KeyName::Char('€')], &azerty).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidKey);
}

#[test]
fn release_all_drains_every_posted_down_through_its_route() {
    let mut held = Held::default();
    held.key_down(HeldKey {
        route: KeyRoute::Process(9),
        code: 55,
        text: None,
    });
    held.key_down(HeldKey {
        route: KeyRoute::Global,
        code: 56,
        text: None,
    });
    held.key_down(HeldKey {
        route: KeyRoute::Global,
        code: 0,
        text: Some("a".into()),
    });
    held.button_down(HeldButton {
        route: ButtonRoute::Window(9, 17, core_graphics::geometry::CGPoint::new(3.0, 4.0)),
        button: MouseButton::Left,
    });
    held.button_down(HeldButton {
        route: ButtonRoute::Global(core_graphics::geometry::CGPoint::new(1.0, 1.0)),
        button: MouseButton::Right,
    });

    // The chord/type bookkeeping pairs each down with its up on success.
    held.key_up(KeyRoute::Global, 0);
    let drained_keys = held.take_keys();
    assert_eq!(drained_keys.len(), 2);
    assert!(drained_keys.iter().all(|key| key.text.is_none()));

    let drained_buttons = held.take_buttons();
    assert_eq!(drained_buttons.len(), 2);
    assert!(held.is_empty(), "release_all leaves nothing held");
}
