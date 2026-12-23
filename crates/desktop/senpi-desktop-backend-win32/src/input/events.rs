use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MOUSEINPUT,
};

use super::keys::{VK_RETURN, VK_TAB};
use crate::delivery::TextUnit;

/// Set 1 scan codes, the same on every layout. Remote desktop and virtual
/// machine windows read the scan code, not the virtual key.
const SCAN_TAB: u16 = 0x0F;
const SCAN_RETURN: u16 = 0x1C;

/// The key events that type `unit` once: Enter and Tab as their own key,
/// anything else as layout-independent UTF-16 units (`KEYEVENTF_UNICODE`).
pub(super) fn text_unit_events(unit: TextUnit) -> Vec<INPUT> {
    let click = |vk, scan, flags| {
        [
            key_event(vk, scan, flags),
            key_event(vk, scan, flags | KEYEVENTF_KEYUP),
        ]
    };
    match unit {
        TextUnit::Enter => click(VK_RETURN, SCAN_RETURN, 0).to_vec(),
        TextUnit::Tab => click(VK_TAB, SCAN_TAB, 0).to_vec(),
        TextUnit::Char(character) => {
            let mut units = [0; 2];
            character
                .encode_utf16(&mut units)
                .iter()
                .flat_map(|&unit| click(0, unit, KEYEVENTF_UNICODE))
                .collect()
        }
    }
}

pub(super) const fn mouse_event(flags: u32, data: i32, dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: u32::from_ne_bytes(data.to_ne_bytes()),
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

pub(super) const fn key_event(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}
