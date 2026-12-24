//! X11 input: XTEST for the desktop and foreground delivery (behind the
//! `_NET_ACTIVE_WINDOW` focus guard), `XSendEvent` for background delivery
//! to toolkits that accept synthetic events, and held-state tracking for
//! `release_all`. Background input to a filtering toolkit is refused with
//! `BackgroundUnavailable`, never retried in the foreground.

mod connection;
mod connection_events;
mod connection_pointer;
mod focus;
mod held;
mod keys;
mod send_event;
mod server;
mod settle;
mod spare;
mod toolkit_filter;
mod xtest;

#[cfg(test)]
mod child_tests;
#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod release_tests;
#[cfg(test)]
mod settle_tests;
#[cfg(test)]
mod spare_tests;
#[cfg(test)]
mod table_tests;
#[cfg(test)]
mod tests;

use senpi_desktop_core::backend::{DeliveryMode, PointerEvent};
use senpi_desktop_core::error::{CoreResult, DesktopError};
use senpi_desktop_core::keys::KeyName;
use senpi_desktop_core::types::{DesktopPoint, Target};
use x11rb::protocol::xproto::Window;

pub use connection::X11InputConnection;
use held::{Held, HeldButton, HeldKey, Route};
pub use keys::{keysym_variants, Keymap};
use keys::{Layout, Stroke, TextKey};
pub use server::InputServer;
use server::{FakeInput, SentEvent, Spot};
use spare::Binding;

pub struct X11Input<S = X11InputConnection> {
    server: S,
    held: Held,
    /// Spare keycodes carrying a character of the text being typed.
    bindings: Vec<Binding>,
    last_pointer_motion: Option<DesktopPoint>,
}

impl X11Input<X11InputConnection> {
    /// # Errors
    /// `InputFailed` when the X server is unreachable or lacks XTEST 2.2.
    pub fn connect() -> CoreResult<Self> {
        X11InputConnection::connect().map(Self::with_server)
    }
}

impl<S: InputServer> X11Input<S> {
    pub fn with_server(server: S) -> Self {
        Self {
            server,
            held: Held::default(),
            bindings: Vec::new(),
            last_pointer_motion: None,
        }
    }

    #[cfg(test)]
    pub(crate) const fn server(&self) -> &S {
        &self.server
    }

    /// # Errors
    /// `WindowNotFound` for a malformed id, `BackgroundUnavailable` for a
    /// filtering toolkit, `InputFailed` when a request fails.
    pub fn pointer(
        &mut self,
        target: &Target,
        event: &PointerEvent,
        mode: DeliveryMode,
    ) -> CoreResult<()> {
        self.last_pointer_motion = None;
        match (target, mode) {
            (Target::Desktop, _) => self.pointer_xtest(event, None),
            (Target::Window(id), DeliveryMode::Foreground) => {
                self.pointer_foreground(parse_window(id)?, event)
            }
            (Target::Window(id), DeliveryMode::Background) => {
                let window = self.background_window(id, send_event::event_kind(event))?;
                self.pointer_send_event(window, event)
            }
        }
    }

    pub(crate) const fn last_pointer_motion(&self) -> Option<DesktopPoint> {
        self.last_pointer_motion
    }

    /// # Errors
    /// As [`Self::pointer`], plus `InvalidKey` for a character that
    /// cannot be typed (checked before any key is sent).
    pub fn type_text(&mut self, target: &Target, text: &str, mode: DeliveryMode) -> CoreResult<()> {
        self.type_text_interruptible(target, text, mode, &|| Ok(()), &mut || {})
    }

    pub fn type_text_interruptible(
        &mut self,
        target: &Target,
        text: &str,
        mode: DeliveryMode,
        check_stop: &dyn Fn() -> CoreResult<()>,
        delivered: &mut dyn FnMut(),
    ) -> CoreResult<()> {
        // A keycode an earlier text could not empty is spare again after this.
        self.restore_keymap()?;
        let layout = self.layout()?;
        let keys = text
            .chars()
            .map(|ch| layout.text_key(ch))
            .collect::<CoreResult<Vec<_>>>()?;
        spare::check(&layout, &keys)?;
        let state = layout.group_state();
        let typed = self.deliver_keys(target, mode, "text", |this, route| {
            for (index, key) in keys.iter().enumerate() {
                check_stop()?;
                match key {
                    TextKey::Mapped(strokes) => this.chord(route, strokes, state)?,
                    TextKey::Missing(keysym) => {
                        let code = this.bound_code(*keysym, &keys[index..])?;
                        this.chord(route, &[Stroke { code, mask: 0 }], state)?;
                    }
                }
                delivered();
            }
            Ok(())
        });
        // Also after a failure or a stop, whose error comes first.
        typed.and(self.restore_keymap())
    }

    /// # Errors
    /// As [`Self::type_text`].
    pub fn key_chord(
        &mut self,
        target: &Target,
        keys: &[KeyName],
        mode: DeliveryMode,
    ) -> CoreResult<()> {
        let layout = self.layout()?;
        let mut strokes = Vec::with_capacity(keys.len());
        for &key in keys {
            strokes.extend(layout.chord_strokes(key)?);
        }
        self.deliver_keys(target, mode, "key", |this, route| {
            this.chord(route, &strokes, layout.group_state())
        })
    }

    /// # Errors
    /// `WindowNotFound` for a malformed id; `InputFailed` when the window
    /// manager does not activate the window.
    pub fn raise_window(&mut self, id: &str) -> CoreResult<()> {
        self.activate(parse_window(id)?)
    }

    /// Releases every key and button still held, through the route it went
    /// down on, then empties the spare keycodes still bound; reports the first
    /// failure without stopping.
    ///
    /// # Errors
    /// The first request that failed; the rest were still attempted.
    pub fn release_all(&mut self) -> CoreResult<()> {
        let mut first_error = None;
        for key in self.held.keys() {
            if let Err(error) = self.key(
                key.route,
                Stroke {
                    code: key.code,
                    mask: 0,
                },
                false,
                0,
            ) {
                first_error.get_or_insert(error);
            }
        }
        for button in self.held.buttons() {
            if let Err(error) = self.button(button, false, 0) {
                first_error.get_or_insert(error);
            }
        }
        if let Err(error) = self.restore_keymap() {
            first_error.get_or_insert(error);
        }
        if let Err(error) = self.server.flush() {
            first_error.get_or_insert(error);
        }
        first_error.map_or(Ok(()), Err)
    }

    /// # Errors
    /// `InputFailed` when the pointer query fails.
    pub fn cursor_position(&self) -> CoreResult<DesktopPoint> {
        let (x, y) = self.server.pointer()?;
        Ok(DesktopPoint {
            x: f64::from(x),
            y: f64::from(y),
        })
    }

    /// # Errors
    /// `InvalidCoordinateFrame` outside the X11 range; `InputFailed` when
    /// the warp fails.
    pub fn warp_cursor(&self, point: DesktopPoint) -> CoreResult<()> {
        let (x, y) = xtest::point(point.x, point.y)?;
        self.server.warp(x, y)
    }

    /// The keyboard as it is now: the user may switch layouts at any time.
    fn layout(&self) -> CoreResult<Layout> {
        Ok(Layout {
            keymap: self.server.keymap()?,
            group: self.server.active_group()?,
            groups: self.server.group_count()?,
            modifiers: self.server.modifier_map()?,
        })
    }

    /// Runs `deliver` on the route `target` and `mode` select.
    fn deliver_keys(
        &mut self,
        target: &Target,
        mode: DeliveryMode,
        kind: &str,
        deliver: impl FnOnce(&mut Self, Route) -> CoreResult<()>,
    ) -> CoreResult<()> {
        let result = match (target, mode) {
            (Target::Desktop, _) => deliver(self, Route::Xtest),
            (Target::Window(id), DeliveryMode::Foreground) => {
                self.with_foreground(parse_window(id)?, |this| deliver(this, Route::Xtest))
            }
            (Target::Window(id), DeliveryMode::Background) => {
                let window = self.background_window(id, kind)?;
                deliver(self, Route::Window(window))
            }
        };
        result.and_then(|()| self.server.flush())
    }

    /// The window of a background request, refused when its toolkit drops
    /// synthetic events.
    fn background_window(&self, id: &str, kind: &str) -> CoreResult<Window> {
        let window = parse_window(id)?;
        let class = self.server.wm_class(window).unwrap_or_default();
        let toolkit = toolkit_filter::filtering_toolkit(&class).or_else(|| {
            toolkit_filter::GTK_PROPERTIES
                .iter()
                .any(|name| self.server.has_property(window, name))
                .then_some(toolkit_filter::Toolkit::Gtk)
        });
        match toolkit {
            Some(toolkit) => Err(toolkit_filter::background_unavailable(
                id, kind, toolkit, &class,
            )),
            None => Ok(window),
        }
    }

    /// Presses `strokes` in order and releases them in reverse; each event
    /// carries `state` and the modifiers held before it. A failed press still
    /// releases what went down.
    fn chord(&mut self, route: Route, strokes: &[Stroke], mut state: u16) -> CoreResult<()> {
        let mut pressed = 0;
        let mut first_error = None;
        for &stroke in strokes {
            if let Err(error) = self.key(route, stroke, true, state) {
                first_error = Some(error);
                break;
            }
            pressed += 1;
            state |= stroke.mask;
        }
        for &stroke in strokes.iter().take(pressed).rev() {
            if let Err(error) = self.key(route, stroke, false, state) {
                first_error.get_or_insert(error);
            }
            state &= !stroke.mask;
        }
        first_error.map_or(Ok(()), Err)
    }

    /// The single key-event emitter: a press is recorded as held before it
    /// is sent, a release forgotten only once it was sent.
    fn key(&mut self, route: Route, stroke: Stroke, press: bool, state: u16) -> CoreResult<()> {
        let held = HeldKey {
            route,
            code: stroke.code,
        };
        if press {
            self.held.key_down(held);
        }
        match route {
            Route::Xtest => self.server.fake(FakeInput::Key {
                code: stroke.code,
                press,
            }),
            Route::Window(window) => self.server.send(
                window,
                SentEvent::Key {
                    code: stroke.code,
                    press,
                    state,
                },
            ),
        }?;
        if !press {
            self.held.key_up(held);
        }
        Ok(())
    }

    /// The single button-event emitter, with the same held-state rules.
    fn button(&mut self, button: HeldButton, press: bool, state: u16) -> CoreResult<()> {
        if press {
            self.held.button_down(button);
        }
        let HeldButton { route, detail, at } = button;
        match route {
            Route::Xtest => self.server.fake(FakeInput::Button { detail, press }),
            Route::Window(window) => self.server.send(
                window,
                SentEvent::Button {
                    detail,
                    press,
                    at,
                    state,
                },
            ),
        }?;
        if !press {
            self.held.button_up(route, detail);
        }
        Ok(())
    }
}

/// X11 window ids are this backend's own decimal XIDs.
fn parse_window(id: &str) -> CoreResult<Window> {
    id.parse::<Window>()
        .map_err(|_| DesktopError::window_not_found(format!("invalid X11 window id {id}")))
}

/// The root-coordinate spot of an XTEST event (window-local is unused).
const fn root_spot(x: i16, y: i16) -> Spot {
    Spot {
        root: (x, y),
        local: (x, y),
    }
}
