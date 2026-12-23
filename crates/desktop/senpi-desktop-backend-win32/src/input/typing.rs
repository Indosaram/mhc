//! Text input: one foreground focus guard for the entire request, with
//! interruption between complete Unicode scalars. Desktop text has no target
//! window, so every unit is checked against the window then in front.

use senpi_desktop_core::backend::DeliveryMode;
use senpi_desktop_core::error::CoreResult;
use senpi_desktop_core::types::Target;

use super::dispatch::Win32Input;
use super::native::Window;
use super::typing_progress::run_text_steps;
use super::{background, native, system};
use crate::delivery::{text_units, TextUnit};
use crate::integrity::IntegrityRid;

impl Win32Input {
    pub(crate) fn type_text(
        &mut self,
        target: &Target,
        text: &str,
        mode: DeliveryMode,
    ) -> CoreResult<()> {
        match (target, mode) {
            (Target::Desktop, _) => {
                self.type_text_interruptible(target, text, mode, &|| Ok(()), &mut || {})
            }
            (Target::Window(id), DeliveryMode::Foreground) => {
                self.with_foreground(id, |_, target| {
                    text_units(text).try_for_each(|unit| system::text_unit(unit, Some(target)))
                })
            }
            (Target::Window(id), DeliveryMode::Background) => {
                background::post_text(id, self.integrity, text)
            }
        }
    }

    pub(crate) fn type_text_interruptible(
        &mut self,
        target: &Target,
        text: &str,
        mode: DeliveryMode,
        check_stop: &dyn Fn() -> CoreResult<()>,
        delivered: &mut dyn FnMut(),
    ) -> CoreResult<()> {
        match (target, mode) {
            (Target::Window(id), DeliveryMode::Foreground) => {
                self.with_foreground(id, |_, target| {
                    run_text_steps(
                        text,
                        check_stop,
                        |unit| system::text_unit(unit, Some(target)),
                        delivered,
                    )
                })
            }
            (Target::Window(id), DeliveryMode::Background) => run_text_steps(
                text,
                check_stop,
                |unit| {
                    let mut encoded = [0; 4];
                    let text = match unit {
                        TextUnit::Enter => "\n",
                        TextUnit::Tab => "\t",
                        TextUnit::Char(character) => character.encode_utf8(&mut encoded),
                    };
                    background::post_text(id, self.integrity, text)
                },
                delivered,
            ),
            (Target::Desktop, _) => run_text_steps(
                text,
                check_stop,
                |unit| {
                    desktop_unit(native::foreground(), self.integrity, unit, |unit| {
                        system::text_unit(unit, None)
                    })
                },
                delivered,
            ),
        }
    }
}

/// Hands `unit` to `send` unless `front`, the window in front, is elevated.
pub(super) fn desktop_unit(
    front: Option<Window>,
    own: IntegrityRid,
    unit: TextUnit,
    send: impl FnOnce(TextUnit) -> CoreResult<()>,
) -> CoreResult<()> {
    native::refuse_elevated_front(front, own)?;
    send(unit)
}
