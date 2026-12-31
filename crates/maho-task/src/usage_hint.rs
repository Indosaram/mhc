//! Once-per-session usage guidance for the delegation tools (task-integration.md §14): a hidden
//! context message injected before the first agent turn of a session that has the `task` tool.
use crate::render::USAGE_TYPE;
use maho_ext_api::{CustomMessage, ToolContent};
use serde_json::json;
use std::collections::HashSet;
use std::sync::Mutex;

/// Boolean CLI flag switching the guidance (`--no-omo-task-usage-hint`; an interface fact).
pub const USAGE_HINT_FLAG: &str = "omo-task-usage-hint";

/// The guidance: results arrive by themselves, what each control is for, how team members are
/// reached, and that a turn may end while children still run.
pub const USAGE_TEXT: &str = "Notes on delegated work in this session:\n\
- To check on several tasks at once, the user can run /tasks; it lists this session's delegated tasks.\n\
- Use task_send to message a task or change its direction, and task_cancel to stop one.\n\
- Use task_output only for an occasional look at a single task; you do not have to poll it.\n\
- Background results come back on their own: while you are idle a finished task starts a new turn, and during a turn its result reaches you at the next tool boundary.\n\
- Team members report the same way and are addressed with task_send as <team>/<member>.\n\
- When nothing else is left to do, you may end your turn even though delegated tasks are still running; their results will wake you.";

static SHOWN: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// The guidance message for the first turn of `session_id` in this process, `None` for any later
/// turn or when the guidance is switched off. A preview never consumes it.
pub fn usage_message(session_id: &str, enabled: bool, preview: bool) -> Option<CustomMessage> {
    if !enabled || preview {
        return None;
    }
    let first = SHOWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(HashSet::new)
        .insert(session_id.to_owned());
    first.then(|| CustomMessage {
        custom_type: USAGE_TYPE.to_owned(),
        content: vec![ToolContent::text(USAGE_TEXT)],
        display: false,
        details: Some(json!({})),
    })
}

/// Removes `session_id` from the shown set when its session shuts down.
pub fn forget(session_id: &str) {
    if let Some(shown) = SHOWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        shown.remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// task-integration.md §14 tests 1-3.
    #[test]
    fn once_per_session_unless_switched_off() {
        assert!(usage_message("usage-a", true, true).is_none());
        let first = usage_message("usage-a", true, false).expect("first turn");
        assert_eq!(first.custom_type, USAGE_TYPE);
        assert!(!first.display);
        assert!(usage_message("usage-a", true, false).is_none());
        assert!(usage_message("usage-b", false, false).is_none());
        assert!(usage_message("usage-c", true, false).is_some());
    }
}
