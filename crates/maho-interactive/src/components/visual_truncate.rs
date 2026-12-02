//! Port of `components/visual-truncate.ts`.
use std::collections::VecDeque;
use std::sync::LazyLock;

use maho_tui::tui::Component;
use maho_tui::utils::{visible_width, wrap_text_with_ansi};
use regex::Regex;

static LINE_BREAK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\r\n|\r|\n").expect("valid regex"));

pub struct VisualTruncateResult {
    pub visual_lines: Vec<String>,
    pub skipped_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualLineSelection {
    Start,
    End,
}

pub struct VisualLinePreview {
    text: String,
    max_visual_lines: usize,
    keep: VisualLineSelection,
    format_hint: Box<dyn Fn(usize) -> String>,
    cached_width: Option<usize>,
    cached_lines: Option<Vec<String>>,
}

impl VisualLinePreview {
    pub fn new(
        text: String,
        max_visual_lines: usize,
        keep: VisualLineSelection,
        format_hint: Box<dyn Fn(usize) -> String>,
    ) -> Self {
        Self {
            text,
            max_visual_lines,
            keep,
            format_hint,
            cached_width: None,
            cached_lines: None,
        }
    }
}

impl Component for VisualLinePreview {
    fn render(&mut self, width: usize) -> Vec<String> {
        if self.cached_lines.is_none() || self.cached_width != Some(width) {
            let preview = truncate_to_visual_lines_from(
                &self.text,
                self.max_visual_lines,
                width,
                0,
                self.keep,
            );
            let mut lines = preview.visual_lines;
            if preview.skipped_count > 0 {
                let hint = maho_tui::utils::truncate_to_width(
                    &(self.format_hint)(preview.skipped_count),
                    width,
                    "...",
                    false,
                );
                match self.keep {
                    VisualLineSelection::Start => lines.push(hint),
                    VisualLineSelection::End => lines.insert(0, hint),
                }
            }
            self.cached_lines = Some(lines);
            self.cached_width = Some(width);
        }
        self.cached_lines.clone().unwrap_or_default()
    }
    fn invalidate(&mut self) {
        self.cached_width = None;
        self.cached_lines = None;
    }
}

pub fn truncate_to_visual_lines(
    text: &str,
    max_visual_lines: usize,
    width: usize,
    padding_x: usize,
) -> VisualTruncateResult {
    truncate_to_visual_lines_from(
        text,
        max_visual_lines,
        width,
        padding_x,
        VisualLineSelection::End,
    )
}

pub fn truncate_to_visual_lines_from(
    text: &str,
    max_visual_lines: usize,
    width: usize,
    padding_x: usize,
    selection: VisualLineSelection,
) -> VisualTruncateResult {
    if text.trim().is_empty() {
        return VisualTruncateResult {
            visual_lines: Vec::new(),
            skipped_count: 0,
        };
    }
    let padding_x = padding_x.min(width.saturating_sub(1) / 2);
    let content_width = width.saturating_sub(padding_x * 2).max(1);
    let mut kept = VecDeque::new();
    let mut total = 0;
    let mut active_codes = String::new();
    for line in LINE_BREAK.split(text) {
        let mut input = std::mem::take(&mut active_codes);
        if line.contains('\t') {
            input.push_str(&line.replace('\t', "   "));
        } else {
            input.push_str(line);
        }
        // An empty following line gets exactly the shared wrapper's continuation codes,
        // including OSC 8 hyperlinks; carry those into the next logical line.
        let carry_style = input.contains('\x1b');
        if carry_style {
            input.push('\n');
        }
        let mut rows = wrap_text_with_ansi(&input, content_width);
        if carry_style {
            active_codes = rows.pop().unwrap_or_default();
        }
        total += rows.len();
        for row in rows {
            if kept.len() == max_visual_lines {
                if selection == VisualLineSelection::Start || max_visual_lines == 0 {
                    break;
                }
                kept.pop_front();
            }
            kept.push_back(row);
        }
    }
    let skipped_count = total - kept.len();
    let margin = " ".repeat(padding_x);
    let visual_lines = kept
        .into_iter()
        .map(|row| {
            let mut padded = format!("{margin}{row}{margin}");
            padded.push_str(&" ".repeat(width.saturating_sub(visible_width(&padded))));
            padded
        })
        .collect();
    VisualTruncateResult {
        visual_lines,
        skipped_count,
    }
}
