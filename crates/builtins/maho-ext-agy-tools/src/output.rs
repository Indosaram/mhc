//! How agy bounds what a tool result and a background task's log may put in front of the model.

/// A whole tool result, wrapper text included.
const RESULT_LIMIT: usize = 10 * 1024;
/// The log tail `manage_task` shows.
const LOG_TAIL_LIMIT: usize = 1000;

/// The result as the model gets it: whole, or its two ends and where the rest is.
pub fn bound_result(text: &str, log_uri: &str) -> String {
    if text.len() <= RESULT_LIMIT {
        return text.to_owned();
    }
    let header = format!(
        "The tool's output was truncated due to being too long. You can find the full output in a file at {log_uri}.\n\nHere is a preview with the middle of the output truncated:\n"
    );
    let marker = |dropped: usize| {
        format!(
            "\n<truncated {dropped} of {} bytes from the middle of the output>\n",
            text.len()
        )
    };
    let side = RESULT_LIMIT.saturating_sub(header.len() + marker(text.len()).len()) / 2;
    let head = &text[..text.floor_char_boundary(side)];
    let tail = &text[text.ceil_char_boundary(text.len() - side)..];
    let dropped = text.len() - head.len() - tail.len();
    format!("{header}{head}{}{tail}", marker(dropped))
}

/// The end of a running task's log.
pub fn log_tail(log: &str) -> String {
    if log.len() <= LOG_TAIL_LIMIT {
        return log.to_owned();
    }
    let start = log.ceil_char_boundary(log.len() - LOG_TAIL_LIMIT);
    format!(
        "<truncated {} lines>\n{}",
        log[..start].matches('\n').count(),
        &log[start..]
    )
}

/// Go's `time.Duration` text rounded to whole seconds: `8s`, `3m28s`, `6h51m40s`.
pub fn duration(elapsed: std::time::Duration) -> String {
    let seconds = elapsed.as_secs_f64().round() as u64;
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m{s}s"),
        (h, m, s) => format!("{h}h{m}m{s}s"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    High,
    Low,
}

/// The wrapper agy puts around everything it tells the model on its own account.
pub fn system_message(sender: &str, priority: Priority, content: &str) -> String {
    let timestamp = jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ");
    let priority = match priority {
        Priority::High => "MESSAGE_PRIORITY_HIGH",
        Priority::Low => "MESSAGE_PRIORITY_LOW",
    };
    system_notice(&format!(
        "[Message] timestamp={timestamp} sender={sender} priority={priority} content={content}"
    ))
}

/// The wrapper alone, for notices that come from no one.
pub fn system_notice(text: &str) -> String {
    format!(
        "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\n{text}\n</SYSTEM_MESSAGE>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_at_the_limit_is_whole_and_one_byte_more_is_cut_to_fit() {
        let whole = "a".repeat(RESULT_LIMIT);
        assert_eq!(bound_result(&whole, "file:///l"), whole);
        let cut = bound_result(&format!("{whole}b"), "file:///l");
        assert!((RESULT_LIMIT - 3..=RESULT_LIMIT).contains(&cut.len()));
        assert!(cut.contains(" of 10241 bytes from the middle of the output>\n"));
        assert!(cut.ends_with("ab"));
    }

    #[test]
    fn cuts_fall_between_characters() {
        let text = "가".repeat(RESULT_LIMIT);
        let cut = bound_result(&text, "file:///l");
        assert!(cut.len() <= RESULT_LIMIT);
        assert!(!cut.contains('\u{fffd}'));
        assert!(log_tail(&text).ends_with('가'));
    }

    #[test]
    fn durations_read_like_go() {
        for (seconds, text) in [
            (8, "8s"),
            (208, "3m28s"),
            (24_700, "6h51m40s"),
            (120, "2m0s"),
        ] {
            assert_eq!(duration(std::time::Duration::from_secs(seconds)), text);
        }
    }
}
