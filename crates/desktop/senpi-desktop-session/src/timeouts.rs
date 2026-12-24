use std::time::Duration;

use crate::request::Op;

/// Deadline of one session request, measured from submission (queue wait
/// included).
pub const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
/// What each character of `typeText` adds to its deadline. macOS types one in
/// about 16 ms, so a flat deadline would cut long text off.
const TYPE_TEXT_PER_CHAR: Duration = Duration::from_millis(25);
/// Deadline of `close`: the session thread must release the backend within it.
pub const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Deadlines injected at construction, so timeout tests never wait real
/// minutes (the engine reads `SENPI_DESKTOP_OPERATION_TIMEOUT_MS` /
/// `SENPI_DESKTOP_CLOSE_TIMEOUT_MS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTimeouts {
    pub operation: Duration,
    pub close: Duration,
}

impl Default for SessionTimeouts {
    fn default() -> Self {
        Self {
            operation: OPERATION_TIMEOUT,
            close: CLOSE_TIMEOUT,
        }
    }
}

impl SessionTimeouts {
    /// The deadline of `op`: `operation`, plus the typing time of its text.
    pub(crate) fn for_op(&self, op: &Op) -> Duration {
        match op {
            Op::TypeText(params) => {
                let chars = u32::try_from(params.text.chars().count()).unwrap_or(u32::MAX);
                self.operation
                    .saturating_add(TYPE_TEXT_PER_CHAR.saturating_mul(chars))
            }
            _ => self.operation,
        }
    }
}

#[cfg(test)]
mod tests {
    use senpi_desktop_core::protocol_params::TypeTextParams;

    use super::*;

    fn typing(text: String) -> Op {
        Op::TypeText(TypeTextParams {
            target: "desktop".to_owned(),
            text,
            opts: None,
        })
    }

    #[test]
    fn long_text_gets_time_for_every_character() {
        let timeouts = SessionTimeouts::default();
        // Characters, not bytes: each of these is three bytes long.
        let deadline = timeouts.for_op(&typing("\u{D55C}".repeat(5_000)));
        assert_eq!(deadline, OPERATION_TIMEOUT + Duration::from_secs(125));
    }

    #[test]
    fn other_requests_and_empty_text_keep_the_operation_deadline() {
        let timeouts = SessionTimeouts::default();
        for op in [Op::Displays, Op::Windows, typing(String::new())] {
            assert_eq!(timeouts.for_op(&op), OPERATION_TIMEOUT, "{op:?}");
        }
    }
}
