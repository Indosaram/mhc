//! The fallback of a stop chord another session or program registered: a
//! `WH_KEYBOARD_LL` hook on the listener thread. It only observes, so every
//! event goes on to the other hooks and to the registration that owns the
//! chord, and one press stops every session. Win32 runs the callback on the
//! installing thread while that thread reads its message queue, so its state
//! is thread-local; the callback sets a flag and wakes the loop, which latches
//! the stop outside the callback.

use std::cell::Cell;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_RWIN};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_UP,
    WH_KEYBOARD_LL,
};

use super::chord::{ChordWatch, Hotkey, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use super::hotkey;
use crate::input::keys::{VK_CONTROL, VK_LWIN, VK_MENU, VK_SHIFT};

thread_local! {
    static WATCH: Cell<Option<ChordWatch>> = const { Cell::new(None) };
    static PRESSED: Cell<bool> = const { Cell::new(false) };
}

/// The installed hook, removed when it drops.
pub(super) struct ChordHook(HHOOK);

impl ChordHook {
    /// `None` when Win32 refuses the hook.
    pub(super) fn install(hotkey: Hotkey) -> Option<Self> {
        let hook = Self(set_hook()?);
        WATCH.set(Some(ChordWatch::new(hotkey)));
        Some(hook)
    }

    /// Installs the hook anew: Win32 silently removes one whose thread once
    /// answered too slowly, and offers no way to ask. The new hook goes in
    /// before the old one comes out, and a key already waiting for the old one
    /// is handled in between, so no key passes unseen. `false` when Win32 refused, and the old hook may be gone.
    pub(super) fn renew(&mut self) -> bool {
        let Some(hook) = set_hook() else {
            return false;
        };
        hotkey::peek_queue();
        unhook(std::mem::replace(&mut self.0, hook));
        true
    }
}

impl Drop for ChordHook {
    fn drop(&mut self) {
        unhook(self.0);
        WATCH.set(None);
    }
}

/// Whether the hook saw the chord go down since the last call.
pub(super) fn take_pressed() -> bool {
    PRESSED.take()
}

fn set_hook() -> Option<HHOOK> {
    // SAFETY: [FFI] null selects this executable's module, which holds
    // `observe` for the life of the process; thread 0 is the documented form
    // of a low-level hook.
    let hook = unsafe {
        SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(observe),
            GetModuleHandleW(std::ptr::null()),
            0,
        )
    };
    (!hook.is_null()).then_some(hook)
}

fn unhook(hook: HHOOK) {
    // SAFETY: [FFI] `hook` came from `set_hook` on this thread and is given up
    // here. Failure means Win32 already removed it.
    unsafe { UnhookWindowsHookEx(hook) };
}

unsafe extern "system" fn observe(code: i32, message: WPARAM, event: LPARAM) -> LRESULT {
    // A negative code must be passed on unread; HC_ACTION is the only other.
    if code >= 0 {
        // SAFETY: [Category 11 - Provenance] for WH_KEYBOARD_LL Win32 passes
        // the address of a KBDLLHOOKSTRUCT that is valid during the callback.
        let key = unsafe {
            std::ptr::with_exposed_provenance::<KBDLLHOOKSTRUCT>(event.cast_unsigned()).read()
        };
        key_seen(key.vkCode, key.flags & LLKHF_UP == 0, modifiers_down());
    }
    // SAFETY: [FFI] forwards the unchanged arguments; the hook handle is
    // ignored since Windows NT.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, message, event) }
}

fn key_seen(vk: u32, down: bool, modifiers: u32) {
    let Some(mut watch) = WATCH.get() else {
        return;
    };
    let pressed = watch.pressed(vk, down, modifiers);
    WATCH.set(Some(watch));
    if pressed {
        PRESSED.set(true);
        // SAFETY: [FFI] no arguments.
        hotkey::wake(Some(unsafe { GetCurrentThreadId() }));
    }
}

/// The modifiers that are down, from the async key state. Win32 updates it
/// after the hook of the same event, which matters only for that event's own
/// key; a state kept here would go stale with every release the hook misses.
fn modifiers_down() -> u32 {
    [
        (VK_CONTROL, MOD_CONTROL),
        (VK_MENU, MOD_ALT),
        (VK_SHIFT, MOD_SHIFT),
        (VK_LWIN, MOD_WIN),
        (VK_RWIN, MOD_WIN),
    ]
    .into_iter()
    // SAFETY: [FFI] a scalar read of the global async key state.
    .filter(|(vk, _)| unsafe { GetAsyncKeyState(i32::from(*vk)) } < 0)
    .fold(0, |down, (_, flag)| down | flag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chord_the_hook_sees_is_flagged_once() {
        let hotkey = Hotkey {
            modifiers: MOD_CONTROL | MOD_ALT,
            vk: 0x4B,
        };
        WATCH.set(Some(ChordWatch::new(hotkey)));

        key_seen(hotkey.vk, true, MOD_CONTROL);
        assert!(!take_pressed());

        key_seen(hotkey.vk, true, hotkey.modifiers);
        key_seen(hotkey.vk, true, hotkey.modifiers);
        assert!(take_pressed());
        assert!(!take_pressed());
    }
}
