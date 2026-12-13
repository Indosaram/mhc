//! Port of senpi `packages/coding-agent/src/modes/interactive/components/ask-user-answer-chip.ts`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::LazyLock;

use maho_tui::tui::{
    Component, TuiMouseButton, TuiMouseEvent, TuiMouseEventResult, TuiMouseEventType,
};
use maho_tui::utils::{strip_terminal_sequences, truncate_to_width};
use regex::Regex;
use serde_json::Value;

use crate::theme::{Theme, ThemeColor};

pub const ASK_USER_QUESTION_ENTRY: &str = "ask-user:question";

static FRAME_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)^\[Answer to question ([^\]\r\n]+)\]\r?\n(.*)$").expect("valid frame regex")
});
static NO_ANSWER_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:The user did not answer|The user dismissed|The pending question|This session has no user)")
        .expect("valid notice regex")
});
static WHITESPACE_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("valid whitespace regex"));

/// The frame type is owned by the builtin ask-user extension (plan todo 29); the chip only reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskUserAnswerFrame {
    pub request_id: String,
    pub body: String,
}

pub fn parse_ask_user_answer_frame(text: &str) -> Option<AskUserAnswerFrame> {
    let captures = FRAME_PATTERN.captures(text)?;
    Some(AskUserAnswerFrame {
        request_id: captures.get(1)?.as_str().to_string(),
        body: captures
            .get(2)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default(),
    })
}

pub fn get_ask_user_answer_headers(entries: &[Value], request_id: &str) -> Vec<String> {
    for entry in entries.iter().rev() {
        if entry.get("type").and_then(Value::as_str) != Some("custom") {
            continue;
        }
        if entry.get("customType").and_then(Value::as_str) != Some(ASK_USER_QUESTION_ENTRY) {
            continue;
        }
        let Some(data) = entry.get("data").filter(|data| data.is_object()) else {
            continue;
        };
        if data.get("requestId").and_then(Value::as_str) != Some(request_id) {
            continue;
        }
        let Some(headers) = data.get("headers").and_then(Value::as_array) else {
            continue;
        };
        return headers
            .iter()
            .filter_map(|header| header.as_str().map(str::to_owned))
            .collect();
    }
    Vec::new()
}

fn summary_rows(frame: &AskUserAnswerFrame, headers: &[String]) -> Vec<String> {
    let fallback_headers: Vec<String> = if headers.is_empty() {
        vec![frame.request_id.clone()]
    } else {
        headers.to_vec()
    };
    if NO_ANSWER_PATTERN.is_match(&frame.body) {
        return fallback_headers
            .iter()
            .map(|header| format!("↳ {header}: (no answer)"))
            .collect();
    }
    let mut answers: Vec<String> = Vec::new();
    let mut comment: Option<String> = None;
    let mut unanswered: Vec<String> = Vec::new();
    let lines: Vec<&str> = frame.body.split('\n').collect();
    let cancelled_at = lines
        .iter()
        .position(|line| maho_ext_api::is_cancelled_with_answers_line(line));
    for line in lines
        .iter()
        .skip(cancelled_at.map_or(0, |index| index + 1))
        .copied()
    {
        let Some(separator) = line.find(": ") else {
            continue;
        };
        if separator < 1 {
            continue;
        }
        let header = &line[..separator];
        let value = &line[separator + 2..];
        if header == "The user responded" {
            comment = Some(value.to_string());
        } else if header == "Unanswered" {
            unanswered = value.split(", ").map(str::to_owned).collect();
        } else {
            answers.push(format!("↳ {header}: {value}"));
        }
    }
    match comment {
        Some(comment) => {
            let key = headers
                .first()
                .or_else(|| unanswered.first())
                .cloned()
                .unwrap_or_else(|| frame.request_id.clone());
            answers.push(format!("↳ {key}: {}", Value::String(comment)));
        }
        None => {
            for header in &unanswered {
                answers.push(format!("↳ {header}: (no answer)"));
            }
        }
    }
    if cancelled_at.is_some() {
        answers.insert(0, "↳ (cancelled)".to_string());
    }
    if answers.is_empty() {
        fallback_headers
            .iter()
            .map(|header| format!("↳ {header}: (no answer)"))
            .collect()
    } else {
        answers
    }
}

pub struct AskUserAnswerChip {
    rows: Vec<String>,
    full_body: Rc<RefCell<dyn Component>>,
    theme: Theme,
    expanded: bool,
}

impl AskUserAnswerChip {
    pub fn new(
        frame: &AskUserAnswerFrame,
        headers: &[String],
        full_body: Rc<RefCell<dyn Component>>,
        theme: Theme,
    ) -> Self {
        let rows = summary_rows(frame, headers)
            .into_iter()
            .map(|row| {
                WHITESPACE_RUN
                    .replace_all(&strip_terminal_sequences(&row), " ")
                    .into_owned()
            })
            .collect();
        Self {
            rows,
            full_body,
            theme,
            expanded: false,
        }
    }

    pub fn expanded(&self) -> bool {
        self.expanded
    }
}

impl Component for AskUserAnswerChip {
    fn render(&mut self, width: usize) -> Vec<String> {
        if self.expanded {
            return self.full_body.borrow_mut().render(width);
        }
        self.rows
            .iter()
            .map(|row| {
                self.theme.fg(
                    ThemeColor::Muted,
                    &truncate_to_width(row, width, "…", false),
                )
            })
            .collect()
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseEventResult> {
        if event.button != TuiMouseButton::Left {
            return None;
        }
        if event.event_type == TuiMouseEventType::Press {
            return Some(TuiMouseEventResult {
                handled: true,
                render: Some(false),
                ..Default::default()
            });
        }
        if event.event_type != TuiMouseEventType::Click || event.click_count.unwrap_or(1) != 1 {
            return None;
        }
        self.expanded = !self.expanded;
        Some(TuiMouseEventResult {
            handled: true,
            ..Default::default()
        })
    }

    fn invalidate(&mut self) {
        self.full_body.borrow_mut().invalidate();
    }

    fn dispose(&mut self) {
        self.full_body.borrow_mut().dispose();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_rows_handles_normal_and_cancelled_frames() {
        // Normal frame
        let normal_frame = AskUserAnswerFrame {
            request_id: "req1".into(),
            body: "Option: Alpha\nUnanswered: Other".into(),
        };
        let rows = summary_rows(&normal_frame, &["Option".into()]);
        assert_eq!(rows, vec!["↳ Option: Alpha", "↳ Other: (no answer)"]);

        // Cancelled frame with pre-cancel failure text
        let cancelled_body = format!(
            "Some pre-cancel failure warning: ignore this\n{}\nChoice: Beta\nUnanswered: Gamma",
            maho_ext_api::CANCELLED_BY_USER
        );
        let cancelled_frame = AskUserAnswerFrame {
            request_id: "req2".into(),
            body: cancelled_body,
        };
        let rows = summary_rows(&cancelled_frame, &["Choice".into()]);
        assert_eq!(
            rows,
            vec!["↳ (cancelled)", "↳ Choice: Beta", "↳ Gamma: (no answer)"]
        );
    }

    #[test]
    fn headers_from_custom_entries_match_headers_from_the_full_history() {
        let mut manager = maho_core::session_manager::SessionManager::in_memory("/tmp", None, None);
        // A look-alike of another type carries the same `customType` and `data` at the top level.
        let look_alike = |entry_type: &str, id: &str, parent: Value, headers: &[&str]| {
            serde_json::json!({
                "type": entry_type,
                "id": id,
                "parentId": parent,
                "timestamp": "2026-01-01T00:00:00.000Z",
                "customType": ASK_USER_QUESTION_ENTRY,
                "data": {"requestId": "r1", "headers": headers},
            })
        };
        let ask = |request_id: &str, headers: &[&str]| {
            Some(serde_json::json!({"requestId": request_id, "headers": headers}))
        };
        manager.append_entry_raw(look_alike(
            "message",
            "lookalike-message",
            Value::Null,
            &["Wrong"],
        ));
        let first = manager.append_custom(ASK_USER_QUESTION_ENTRY, ask("r1", &["First"]));
        manager.append_entry_raw(look_alike(
            "custom_message",
            "lookalike-custom-message",
            first["id"].clone(),
            &["Late"],
        ));
        manager.append_custom(ASK_USER_QUESTION_ENTRY, ask("r2", &["Other"]));
        manager.append_custom(ASK_USER_QUESTION_ENTRY, ask("r1", &["Second", "Third"]));
        manager.append_model_change("provider", "model", None, None);

        let history = manager.entries();
        let custom = manager.entries_of_types(&["custom"]);
        assert_eq!(history.len(), 6);
        assert_eq!(custom.len(), 3);
        for request_id in ["r1", "r2", "r3"] {
            assert_eq!(
                get_ask_user_answer_headers(&custom, request_id),
                get_ask_user_answer_headers(&history, request_id)
            );
        }
        assert_eq!(
            get_ask_user_answer_headers(&custom, "r1"),
            vec!["Second", "Third"]
        );
        assert_eq!(get_ask_user_answer_headers(&custom, "r2"), vec!["Other"]);
        assert!(get_ask_user_answer_headers(&custom, "r3").is_empty());
    }
}
