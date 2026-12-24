use crate::conpty_text::{EscapeParser, TAB_STOP, Token, char_width};
use maho_ai::types::{TextAudience, TextContent};
use maho_tools::truncate::{TruncationOptions, TruncationResult, format_size, truncate_tail};
use std::collections::VecDeque;
use std::sync::LazyLock;

pub const TERMINAL_TOOL_MAX_LINES: usize = 2000;
pub const TERMINAL_TOOL_MAX_BYTES: usize = 50 * 1024;

static ESCAPE_PATTERNS: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
    [
        r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)",
        r"\x1b\[[0-?]*[ -/]*[@-~]",
        r"\x1b(?:[()#%*+][0-9A-Za-z]|[0-9<=>@-Z\\-_])",
        r"[\x00-\x07\x0b\x0c\x0e-\x1f\x7f]",
    ]
    .into_iter()
    .map(|pattern| {
        #[expect(
            clippy::expect_used,
            reason = "constant escape patterns are validated by sanitizer tests"
        )]
        regex::Regex::new(pattern).expect("valid terminal escape pattern")
    })
    .collect()
});

fn collapse_redraws(line: &str) -> String {
    let mut cells = Vec::new();
    let mut cursor: usize = 0;
    for ch in line.chars() {
        match ch {
            '\r' => cursor = 0,
            '\x08' => cursor = cursor.saturating_sub(1),
            ch => {
                if cursor == cells.len() {
                    cells.push(ch);
                } else {
                    cells[cursor] = ch;
                }
                cursor += 1;
            }
        }
    }
    cells.into_iter().collect()
}

/// The rest of a character or tab that takes more than one column.
const FILLER: char = '\0';
/// No terminal has more rows, so no move goes further up.
const MAX_ROWS_ABOVE: usize = 10_000;

/// One column of a laid out line.
struct Cell {
    ch: char,
    /// Combining marks drawn over the character.
    marks: String,
}

impl Cell {
    const fn new(ch: char) -> Self {
        Self {
            ch,
            marks: String::new(),
        }
    }
}

/// Blank the columns `from..to` of a line, and all of any wide character or tab they cut.
fn blank(line: &mut [Cell], from: usize, to: usize) {
    let (mut from, mut to) = (from.min(line.len()), to.min(line.len()));
    if from == to {
        return;
    }
    while from > 0 && line[from].ch == FILLER {
        from -= 1;
    }
    while to < line.len() && line[to].ch == FILLER {
        to += 1;
    }
    line[from..to].fill_with(|| Cell::new(' '));
}

/// Put a character of `width` columns into a line.
fn draw(line: &mut Vec<Cell>, col: usize, ch: char, width: usize) {
    blank(line, col, col + width);
    if line.len() < col + width {
        line.resize_with(col + width, || Cell::new(' '));
    }
    line[col] = Cell::new(ch);
    line[col + 1..col + width].fill_with(|| Cell::new(FILLER));
}

/// The text `ConptyText` wrote, with its returns to earlier lines and columns carried out. The lines
/// are not wrapped or limited in number. A move to a row of the screen (`ESC[<row>;1H`), which
/// `ConptyText` never leaves in, only sets the column, because the row it counts from is unknown.
pub(crate) fn lay_out(text: &str) -> String {
    let mut lines = VecDeque::from([Vec::<Cell>::new()]);
    let (mut row, mut col) = (0usize, 0usize);
    EscapeParser::default().feed(text, |token| match token {
        Token::Char('\n') => {
            row += 1;
            col = 0;
            if row == lines.len() {
                lines.push_back(Vec::new());
            }
        }
        Token::Char('\r') => col = 0,
        Token::Char('\x08') => col = col.saturating_sub(1),
        Token::Char('\t') => {
            let next = (col / TAB_STOP + 1) * TAB_STOP;
            if col >= lines[row].len() {
                draw(&mut lines[row], col, '\t', next - col);
            }
            col = next;
        }
        Token::Char(ch) => match char_width(ch) {
            0 if ch.is_control() => {}
            0 => {
                if col > 0
                    && let Some(cell) = lines[row].get_mut(col - 1)
                {
                    cell.marks.push(ch);
                }
            }
            width => {
                draw(&mut lines[row], col, ch, width);
                col += width;
            }
        },
        Token::Csi(csi) => match csi.last {
            // A piece of a longer output can go back to lines from before it.
            'A' => {
                let count = csi.number(0).min(MAX_ROWS_ABOVE);
                for _ in row..count {
                    lines.push_front(Vec::new());
                }
                row = row.saturating_sub(count);
            }
            'G' => col = (csi.number(0) - 1).min(text.len() + MAX_ROWS_ABOVE),
            'H' | 'f' => col = (csi.number(1) - 1).min(text.len() + MAX_ROWS_ABOVE),
            'K' if col < lines[row].len() => {
                let end = lines[row].len();
                blank(&mut lines[row], col, end);
                lines[row].truncate(col);
            }
            'X' => blank(&mut lines[row], col, col.saturating_add(csi.number(0))),
            _ => {}
        },
        Token::Escape(_) => {}
    });
    let mut out = String::with_capacity(text.len());
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        for cell in line {
            if cell.ch != FILLER {
                out.push(cell.ch);
            }
            out.push_str(&cell.marks);
        }
    }
    out
}

/// The texts in one line of the log, for readers that take the log line by line. The line can go back
/// to an earlier row, which is not at hand here; what it draws there is a text of its own.
pub(crate) fn lay_out_line(line: &str) -> Vec<String> {
    let mut texts = lay_out(line)
        .split('\n')
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if texts.is_empty() {
        texts.push(String::new());
    }
    texts
}

pub fn sanitize_terminal_output(raw: &str) -> String {
    if cfg!(windows) {
        return lay_out(raw);
    }
    let mut text = raw.to_owned();
    for pattern in ESCAPE_PATTERNS.iter() {
        text = pattern.replace_all(&text, "").into_owned();
    }
    text.replace("\r\n", "\n")
        .split('\n')
        .map(collapse_redraws)
        .collect::<Vec<_>>()
        .join("\n")
}

pub struct FormattedTerminalToolOutput {
    pub text: String,
    pub body: String,
    pub marker: Option<String>,
    pub truncated: bool,
    pub truncation: TruncationResult,
}

pub fn format_terminal_tool_output(raw: &str) -> FormattedTerminalToolOutput {
    let sanitized = sanitize_terminal_output(raw).trim_end().to_owned();
    let truncation = truncate_tail(
        &sanitized,
        TruncationOptions {
            max_lines: TERMINAL_TOOL_MAX_LINES,
            max_bytes: TERMINAL_TOOL_MAX_BYTES,
        },
    );
    if !truncation.truncated {
        return FormattedTerminalToolOutput {
            text: sanitized.clone(),
            body: sanitized,
            marker: None,
            truncated: false,
            truncation,
        };
    }
    let marker = if truncation.last_line_partial {
        format!(
            "[Showing last {} of a single line; earlier output dropped]",
            format_size(truncation.output_bytes)
        )
    } else {
        format!(
            "[Showing lines {}-{} of {}; earlier output dropped]",
            truncation.total_lines - truncation.output_lines + 1,
            truncation.total_lines,
            truncation.total_lines
        )
    };
    FormattedTerminalToolOutput {
        text: format!("{}\n\n{marker}", truncation.content),
        body: truncation.content.clone(),
        marker: Some(marker),
        truncated: true,
        truncation,
    }
}

fn text_part(text: &str, audience: Option<TextAudience>) -> TextContent {
    TextContent {
        text: text.to_owned(),
        audience,
        text_signature: None,
    }
}

pub fn split_model_only_notices(text: &str, notices: &[Option<&str>]) -> Vec<TextContent> {
    let mut parts = Vec::new();
    let mut cursor = 0;
    let mut after_notice = false;
    for notice in notices.iter().flatten().filter(|value| !value.is_empty()) {
        let Some(relative) = text[cursor..].find(notice) else {
            continue;
        };
        let index = cursor + relative;
        let end = index + notice.len();
        if end < text.len() && text.as_bytes()[end] != b'\n' {
            continue;
        }
        if after_notice && index == cursor {
            parts.push(text_part(notice, Some(TextAudience::Model)));
        } else if index > cursor && text.as_bytes()[index - 1] == b'\n' {
            parts.push(text_part(&text[cursor..index - 1], None));
            parts.push(text_part(notice, Some(TextAudience::Model)));
        } else {
            continue;
        }
        cursor = if end < text.len() { end + 1 } else { end };
        after_notice = end < text.len();
    }
    if parts.is_empty() {
        return vec![text_part(text, None)];
    }
    if cursor < text.len() || text.ends_with('\n') {
        parts.push(text_part(&text[cursor..], None));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_passthrough() {
        assert_eq!(
            sanitize_terminal_output("hello world\nsecond line"),
            "hello world\nsecond line"
        );
    }
    #[test]
    fn strips_csi_colors_and_cursor() {
        assert_eq!(
            sanitize_terminal_output("\x1b[1m\x1b[31mred bold\x1b[0m plain"),
            "red bold plain"
        );
        assert_eq!(
            sanitize_terminal_output("\x1b[2m$\x1b[0m \x1b[1mls\x1b[0m"),
            "$ ls"
        );
    }
    #[test]
    fn strips_private_modes_and_keypad() {
        assert_eq!(
            sanitize_terminal_output("\x1b[?1h\x1b=\r\nok\x1b[?1l\x1b>"),
            "\nok"
        );
    }
    #[test]
    fn strips_osc_hyperlinks_and_titles() {
        assert_eq!(
            sanitize_terminal_output("\x1b]8;;https://example.com\x07link\x1b]8;;\x07"),
            "link"
        );
        assert_eq!(sanitize_terminal_output("\x1b]11;?\x1b\\done"), "done");
    }
    #[test]
    fn normalizes_crlf() {
        assert_eq!(
            sanitize_terminal_output("one\r\ntwo\r\nthree"),
            "one\ntwo\nthree"
        );
    }
    #[test]
    fn final_spinner_frame_survives() {
        assert_eq!(
            sanitize_terminal_output(
                "\r\x1b[K\x1b[36m\u{28fe}\x1b[0m\r\x1b[K\x1b[36m\u{28fd}\x1b[0m\r\x1b[K\x1b[36m\u{28fb}\x1b[0m done"
            ),
            "\u{28fb} done"
        );
    }
    #[test]
    fn conpty_column_one_moves_collapse_like_carriage_returns() {
        assert_eq!(
            lay_out(
                "\x1b[36m*\x1b[K\x1b[?25l\x1b[m\x1b[H\x1b[K\x1b[?25h\x1b[36m\x1b[3;1H*\x1b[K\x1b[G\x1b[32mOK \x1b[mfinished\x1b[K\r\n"
            ),
            "OK finished\n"
        );
    }
    #[test]
    fn lay_out_goes_back_to_earlier_lines_and_columns() {
        assert_eq!(
            lay_out("one\r\ntwo\r\n\x1b[2AONE\r\n\r\nthree"),
            "ONE\ntwo\nthree"
        );
        assert_eq!(lay_out("abcdef\x1b[3G\x1b[2X"), "ab  ef");
        assert_eq!(lay_out("abcdef\x1b[3G\x1b[K"), "ab");
        // A delta that starts after the lines it redraws.
        assert_eq!(lay_out("c\r\n\x1b[2Ax"), "x\nc\n");
    }
    #[test]
    fn lay_out_counts_columns_of_wide_characters() {
        assert_eq!(lay_out("한글\x1b[5Gx"), "한글x");
        assert_eq!(lay_out("한글\x1b[2Gx"), " x글");
        assert_eq!(lay_out("e\u{301}\x1b[2Gx"), "e\u{301}x");
        assert_eq!(lay_out("a\tb\x1b[1Gc"), "c\tb");
    }
    #[test]
    fn shorter_redraw_keeps_tail() {
        assert_eq!(sanitize_terminal_output("abcdef\rXY"), "XYcdef");
    }
    #[test]
    fn carriage_return_per_line() {
        assert_eq!(
            sanitize_terminal_output("first-aaa\rfirst-b\nsecond-ccc\rsecond-d"),
            "first-baa\nsecond-dcc"
        );
    }
    #[test]
    fn backspace_overwrites() {
        assert_eq!(sanitize_terminal_output("abc\x08\x08XY"), "aXY");
    }
    #[test]
    fn controls_removed_tabs_kept() {
        assert_eq!(sanitize_terminal_output("a\x00b\x07c\td"), "abc\td");
    }
    #[test]
    fn within_budget_sanitizes() {
        let result = format_terminal_tool_output("\x1b[32mok\x1b[0m\n");
        assert!(!result.truncated);
        assert_eq!(result.text, "ok");
    }
    #[test]
    fn line_budget_keeps_tail() {
        let raw = (0..2500)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = format_terminal_tool_output(&raw);
        assert!(result.truncated);
        assert_eq!(result.truncation.output_lines, 2000);
        assert!(result.body.starts_with("line-500\n"));
        assert!(result.body.ends_with("line-2499"));
    }
    #[test]
    fn byte_budget_bounds_output() {
        let result = format_terminal_tool_output(&"x".repeat(TERMINAL_TOOL_MAX_BYTES * 4));
        assert!(result.truncated);
        assert!(result.text.len() <= TERMINAL_TOOL_MAX_BYTES + 512);
    }
    #[test]
    fn sanitize_before_truncating() {
        let frame = "\r\x1b[K\x1b[36m\u{28fe}\x1b[0m";
        let result = format_terminal_tool_output(&format!(
            "{}\r\x1b[K\x1b[32m\u{2713}\x1b[0m finished",
            frame.repeat(3000)
        ));
        assert!(!result.truncated);
        assert_eq!(result.text, "\u{2713} finished");
    }
    #[test]
    fn marker_separate_from_body() {
        let raw = (0..2010)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = format_terminal_tool_output(&raw);
        assert!(result.marker.is_some());
        assert_eq!(
            result.text,
            format!("{}\n\n{}", result.body, result.marker.expect("marker"))
        );
    }
    #[test]
    fn trailing_notice_is_model_only() {
        let text = "out-a\nout-b\n\n[marker]";
        let parts = split_model_only_notices(text, &[Some("[marker]")]);
        assert_eq!(
            parts,
            vec![
                text_part("out-a\nout-b\n", None),
                text_part("[marker]", Some(TextAudience::Model))
            ]
        );
        assert_eq!(
            parts
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            text
        );
    }
    #[test]
    fn leading_and_trailing_notices_rejoin_exactly() {
        let text = "status\n[drop]\nbody\n\n[marker]";
        let parts = split_model_only_notices(text, &[Some("[drop]"), Some("[marker]")]);
        assert_eq!(
            parts.iter().map(|p| p.audience).collect::<Vec<_>>(),
            [
                None,
                Some(TextAudience::Model),
                None,
                Some(TextAudience::Model)
            ]
        );
        assert_eq!(
            parts
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            text
        );
    }
    #[test]
    fn no_applicable_notice_keeps_whole_text() {
        assert_eq!(
            split_model_only_notices("plain output", &[None]),
            vec![text_part("plain output", None)]
        );
        assert_eq!(
            split_model_only_notices("inline [marker] text", &[Some("[marker]")]),
            vec![text_part("inline [marker] text", None)]
        );
    }
}
