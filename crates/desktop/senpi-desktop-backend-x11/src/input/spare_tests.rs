//! Characters the layout lacks: bound to spare keycodes, typed, and always
//! taken off again.

use std::cell::Cell;

use senpi_desktop_core::backend::DeliveryMode;
use senpi_desktop_core::error::{CoreResult, DesktopError, ErrorCode};
use senpi_desktop_core::types::Target;
use xkeysym::Keysym;

use super::fake::{
    three_group_keymap, wide_keymap, Call, FakeInputServer, KEY_A, KEY_LEVEL3, KEY_Q, SPARE_1,
    SPARE_2,
};
use super::keys::Stroke;
use super::server::{FakeInput, SentEvent};
use super::tests::fake_key;
use super::X11Input;

/// The keysyms of U+D55C and U+AE00 ("Hangul" in Hangul).
const HAN: u32 = 0x0100_d55c;
const GEUL: u32 = 0x0100_ae00;
const XTERM: u32 = 0x40_0001;

fn input() -> X11Input<FakeInputServer> {
    X11Input::with_server(
        FakeInputServer::new(Some(XTERM))
            .window(XTERM, (0, 0), b"xterm\0XTerm\0")
            .with_keymap(wide_keymap()),
    )
}

fn type_text(input: &mut X11Input<FakeInputServer>, text: &str) -> CoreResult<()> {
    input.type_text(&Target::Desktop, text, DeliveryMode::Background)
}

fn assert_keymap_restored(input: &X11Input<FakeInputServer>) {
    assert_eq!(*input.server.keymap.borrow(), wide_keymap());
    assert!(input.bindings.is_empty());
}

/// What the presses in `calls` type, each read with the keymap of its moment.
fn typed(calls: &[Call]) -> String {
    let mut bound = std::collections::HashMap::new();
    let mut text = String::new();
    for call in calls {
        match *call {
            Call::SetKeysym(code, keysym) => {
                bound.insert(code, keysym);
            }
            Call::Fake(FakeInput::Key { code, press: true }) => {
                text.extend(
                    bound
                        .get(&code)
                        .and_then(|&raw| Keysym::new(raw).key_char()),
                );
            }
            _ => {}
        }
    }
    text
}

#[test]
fn hangul_is_bound_typed_and_taken_off_again() {
    let mut input = input();

    type_text(&mut input, "a\u{d55c}\u{ae00}\u{d55c}").unwrap();

    assert_eq!(
        input.server.calls(),
        [
            fake_key(KEY_A, true),
            fake_key(KEY_A, false),
            Call::SetKeysym(SPARE_1, HAN),
            Call::SetKeysym(SPARE_2, GEUL),
            fake_key(SPARE_1, true),
            fake_key(SPARE_1, false),
            fake_key(SPARE_2, true),
            fake_key(SPARE_2, false),
            fake_key(SPARE_1, true),
            fake_key(SPARE_1, false),
            Call::AwaitLookups,
            Call::SetKeysym(SPARE_1, 0),
            Call::SetKeysym(SPARE_2, 0),
        ]
    );
    assert_keymap_restored(&input);
}

/// M-57: with three layouts `AltGr` types nothing of the third one.
#[test]
fn a_third_layout_character_is_bound_or_refused_never_mistyped() {
    let mut input = input();
    input.server.keymap.replace(three_group_keymap());
    input.server.groups.set(3);

    type_text(&mut input, "\u{439}").unwrap();

    let calls = input.server.calls();
    assert_eq!(typed(&calls), "\u{439}");
    assert!(!calls.contains(&fake_key(KEY_LEVEL3, true)), "{calls:?}");
    assert_eq!(*input.server.keymap.borrow(), three_group_keymap());

    // Without a spare keycode there is no way to type it.
    let mut full = three_group_keymap();
    for code in [SPARE_1, SPARE_2] {
        full.keysyms[usize::from(code - full.min_keycode) * 6] = Keysym::F1.raw();
    }
    input.server.keymap.replace(full);
    input.server.calls.borrow_mut().clear();

    let error = type_text(&mut input, "\u{439}").unwrap_err();

    assert_eq!(error.code, ErrorCode::InvalidKey);
    assert_eq!(input.server.calls(), []);
}

#[test]
fn more_characters_than_spare_keycodes_are_typed_in_batches() {
    let text = "\u{ac00}\u{b098}\u{b2e4}\u{1f600}\u{20ac}";
    let mut input = input();

    type_text(&mut input, text).unwrap();

    let calls = input.server.calls();
    assert_eq!(typed(&calls), text);
    let waits = calls
        .iter()
        .filter(|&&call| call == Call::AwaitLookups)
        .count();
    assert_eq!(waits, 3, "every batch waits before its keycodes change");
    assert_keymap_restored(&input);
}

#[test]
fn a_failure_midway_restores_the_keymap() {
    let mut input = input();
    // The press of the second character.
    input.server.fail_at.set(Some(2));

    let error = type_text(&mut input, "\u{d55c}\u{ae00}").unwrap_err();

    assert!(
        error.message.contains("injected failure"),
        "{}",
        error.message
    );
    assert_keymap_restored(&input);
}

#[test]
fn a_binding_that_fails_takes_the_earlier_ones_off() {
    let mut input = input();
    input.server.fail_change_at.set(Some(1));

    let error = type_text(&mut input, "\u{d55c}\u{ae00}").unwrap_err();

    assert!(
        error.message.contains("injected keymap failure"),
        "{}",
        error.message
    );
    assert_eq!(typed(&input.server.calls()), "", "no key was sent");
    assert_keymap_restored(&input);
}

#[test]
fn a_stop_midway_restores_the_keymap() {
    let mut input = input();
    let delivered = Cell::new(0);

    let error = input
        .type_text_interruptible(
            &Target::Desktop,
            "\u{d55c}\u{ae00}",
            DeliveryMode::Background,
            &|| match delivered.get() {
                0 => Ok(()),
                _ => Err(DesktopError::new(ErrorCode::Suspended, "stopped")),
            },
            &mut || delivered.set(delivered.get() + 1),
        )
        .unwrap_err();

    assert_eq!(error.code, ErrorCode::Suspended);
    assert_eq!(typed(&input.server.calls()), "\u{d55c}");
    assert_keymap_restored(&input);
}

#[test]
fn release_all_retries_a_keycode_that_could_not_be_emptied() {
    let mut input = input();
    input.server.fail_change_at.set(Some(1));
    let error = type_text(&mut input, "\u{d55c}").unwrap_err();
    assert!(
        error.message.contains("could not be emptied"),
        "{}",
        error.message
    );

    input.release_all().unwrap();

    assert_keymap_restored(&input);
}

#[test]
fn a_keycode_another_program_took_meanwhile_is_left_alone() {
    let mut input = input();
    input.server.fail_change_at.set(Some(1));
    assert!(type_text(&mut input, "\u{d55c}").is_err());
    let mut theirs = wide_keymap();
    let row = usize::from(SPARE_1 - theirs.min_keycode) * 6;
    theirs.keysyms[row] = Keysym::F20.raw();
    input.server.keymap.replace(theirs.clone());

    input.release_all().unwrap();

    assert_eq!(*input.server.keymap.borrow(), theirs);
    assert!(input.bindings.is_empty());
}

#[test]
fn without_a_spare_keycode_nothing_is_typed() {
    let mut input = input();
    input
        .server
        .modifiers
        .borrow_mut()
        .extend([SPARE_1, SPARE_2].map(|code| Stroke { code, mask: 2 }));

    let error = type_text(&mut input, "a\u{d55c}").unwrap_err();

    assert_eq!(error.code, ErrorCode::InvalidKey);
    assert!(input.server.calls().is_empty());
}

#[test]
fn a_nul_character_is_refused_before_any_key_is_sent() {
    let mut input = input();

    let error = type_text(&mut input, "a\0b").unwrap_err();

    assert_eq!(error.code, ErrorCode::InvalidKey);
    assert!(input.server.calls().is_empty());
}

#[test]
fn background_keys_carry_the_active_group_and_the_altgr_bit() {
    let mut input = input();
    let target = Target::Window(XTERM.to_string());
    input
        .type_text(&target, "@", DeliveryMode::Background)
        .unwrap();
    input.server.group.set(1);
    input
        .type_text(&target, "\u{439}", DeliveryMode::Background)
        .unwrap();

    let key = |code, press, state| Call::Send(XTERM, SentEvent::Key { code, press, state });
    let (level3, group2) = (1 << 7, 1 << 13);
    assert_eq!(
        input.server.calls(),
        [
            key(KEY_LEVEL3, true, 0),
            key(KEY_Q, true, level3),
            key(KEY_Q, false, level3),
            key(KEY_LEVEL3, false, level3),
            key(KEY_Q, true, group2),
            key(KEY_Q, false, group2),
        ]
    );
}
