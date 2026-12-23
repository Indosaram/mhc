//! Pointer input on the system input queue (`SendInput`), shared by the
//! desktop and the foreground routes. enigo's absolute move normalizes
//! against the primary monitor only (`SM_CXSCREEN`), so every move goes
//! through the virtual-desktop `SendInput` path instead, and is confirmed
//! on the intended point ([`system::place_cursor`]) before any button, drag
//! step or wheel follows it.

use senpi_desktop_core::backend::{MouseButton, PointerEvent};
use senpi_desktop_core::error::{CoreResult, DesktopError};

use super::dispatch::{to_physical, Via, Win32Input};
use super::held::{HeldButton, Route};
use super::keys::modifier_virtual_keys;
use super::messages::{scroll_steps, WHEEL_DELTA};
use super::native::{self, Window};
use super::system;

impl Win32Input {
    pub(super) fn system_pointer(
        &mut self,
        event: &PointerEvent,
        target: Option<Window>,
    ) -> CoreResult<()> {
        match event {
            PointerEvent::Click {
                x,
                y,
                button,
                count,
                modifiers,
            } => {
                system::place_cursor(self.reachable_point(*x, *y, target)?, target)?;
                self.holding(
                    Via::SendInput(target),
                    &modifier_virtual_keys(*modifiers),
                    |this| {
                        for _ in 0..*count {
                            this.system_button(*button, true, target)?;
                            this.system_button(*button, false, target)?;
                        }
                        Ok(())
                    },
                )
            }
            PointerEvent::Move { x, y } => system::place_cursor(to_physical(*x, *y)?, target),
            PointerEvent::Drag {
                path,
                button,
                modifiers,
            } => {
                let Some(&(x, y)) = path.first() else {
                    return Err(DesktopError::input_failed("drag path is empty"));
                };
                system::place_cursor(self.reachable_point(x, y, target)?, target)?;
                self.holding(
                    Via::SendInput(target),
                    &modifier_virtual_keys(*modifiers),
                    |this| {
                        this.system_button(*button, true, target)?;
                        let movement = path.iter().skip(1).try_for_each(|&(x, y)| {
                            system::place_cursor(to_physical(x, y)?, target)
                        });
                        let release = this.system_button(*button, false, target);
                        movement.and(release)
                    },
                )
            }
            PointerEvent::Scroll { x, y, dx, dy } => {
                system::place_cursor(self.reachable_point(*x, *y, target)?, target)?;
                let horizontal = scroll_steps(*dx).saturating_mul(WHEEL_DELTA);
                let vertical = scroll_steps(*dy).saturating_mul(-WHEEL_DELTA);
                if horizontal != 0 {
                    system::wheel(true, horizontal, target)?;
                }
                if vertical != 0 {
                    system::wheel(false, vertical, target)?;
                }
                Ok(())
            }
        }
    }

    /// The physical point of a button press or wheel. Without a `target` that
    /// was already checked, the window under the point must not be elevated.
    fn reachable_point(&self, x: f64, y: f64, target: Option<Window>) -> CoreResult<(i32, i32)> {
        let point = to_physical(x, y)?;
        if target.is_none() {
            if let Some(window) = native::root_at(point) {
                window.refuse_elevated(self.integrity)?;
            }
        }
        Ok(point)
    }

    /// One button transition, recorded in the ledger once delivered.
    fn system_button(
        &mut self,
        button: MouseButton,
        down: bool,
        target: Option<Window>,
    ) -> CoreResult<()> {
        system::button(button, down, target)?;
        if down {
            self.held.button_down(HeldButton {
                route: Route::System,
                button,
                at: 0,
            });
        } else {
            self.held.button_up(Route::System, button);
        }
        Ok(())
    }
}
