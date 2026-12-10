//! Counts the checkbox rows of a ulw-plan file (the `ulw-plan` template grammar).

use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Checklist {
    pub total: usize,
    pub completed: usize,
    pub remaining: usize,
    /// Text of the first open row after its checkbox.
    pub next: Option<String>,
    /// True when the first open row sits in the final verification section.
    pub next_is_final_wave: bool,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|error| panic!("checklist pattern {pattern}: {error}"))
}

static FENCE_OPEN: LazyLock<Regex> = LazyLock::new(|| re(r"^ {0,3}(`{3,}|~{3,})"));
static SECTION_HEADING: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^##[ \t]+(todos|final verification wave)[ \t]*#*[ \t]*$"));
static TOP_HEADING: LazyLock<Regex> = LazyLock::new(|| re(r"^#{1,2}(?:[ \t]|$)"));
static TODO_ROW: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^- \[([ xX~])\] ((?i:t?[1-9][0-9]*(?:\.(?:0|[1-9][0-9]*))?[a-z]?)(?:[ \t]+[-\x{2014}][ \t]+|\.[ \t]+|[ \t]+)\S.*)$",
    )
});
static FINAL_ROW: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^- \[([ xX~])\] ((?i:[fh][1-9][0-9]*(?:\.(?:0|[1-9][0-9]*))?[a-z]?)(?:[ \t]+[-\x{2014}][ \t]+|\.[ \t]+|[ \t]+)\S.*)$",
    )
});
static TOP_CHECKBOX: LazyLock<Regex> = LazyLock::new(|| re(r"^- \[[ xX~]\]"));
static SIMPLE_ROW: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[-*][ \t]*\[[ \t]*([xX~]?)[ \t]*\][ \t]+(\S.*)$"));

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    Todos,
    FinalWave,
}

/// Lines outside fenced code blocks, with `\r` removed.
fn visible_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut open: Option<(char, usize)> = None;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some((marker, length)) = open {
            let trimmed = line.trim_start_matches(' ');
            let indent = line.len() - trimmed.len();
            let run = trimmed.chars().take_while(|c| *c == marker).count();
            if indent <= 3 && run >= length && trimmed[run * marker.len_utf8()..].trim().is_empty()
            {
                open = None;
            }
            continue;
        }
        if let Some(caps) = FENCE_OPEN.captures(line) {
            let fence = caps.get(1).map_or("", |m| m.as_str());
            let marker = fence.chars().next().unwrap_or('`');
            open = Some((marker, fence.chars().count()));
            continue;
        }
        lines.push(line);
    }
    lines
}

fn tally(checklist: &mut Checklist, mark: &str, text: &str, final_wave: bool) {
    checklist.total += 1;
    match mark {
        "x" | "X" => checklist.completed += 1,
        "~" => {}
        _ => {
            checklist.remaining += 1;
            if checklist.next.is_none() {
                checklist.next = Some(text.trim().to_owned());
                checklist.next_is_final_wave = final_wave;
            }
        }
    }
}

/// Parses a plan file's checklist.
pub fn parse_checklist(text: &str) -> Checklist {
    let lines = visible_lines(text);
    let mut structured = Checklist::default();
    let mut has_sections = false;
    let mut checkbox_outside = false;
    let mut section = Section::None;
    for line in &lines {
        if let Some(caps) = SECTION_HEADING.captures(line) {
            has_sections = true;
            let name = caps.get(1).map_or("", |m| m.as_str()).to_ascii_lowercase();
            section = if name == "todos" {
                Section::Todos
            } else {
                Section::FinalWave
            };
            continue;
        }
        if TOP_HEADING.is_match(line) {
            section = Section::None;
            continue;
        }
        let row = match section {
            Section::Todos => TODO_ROW.captures(line),
            Section::FinalWave => FINAL_ROW.captures(line),
            Section::None => {
                checkbox_outside |= TOP_CHECKBOX.is_match(line);
                None
            }
        };
        if let Some(caps) = row {
            let mark = caps.get(1).map_or(" ", |m| m.as_str());
            let text = caps.get(2).map_or("", |m| m.as_str());
            tally(&mut structured, mark, text, section == Section::FinalWave);
        }
    }
    if has_sections && structured.total > 0 {
        return structured;
    }
    if structured.total == 0 && (checkbox_outside || !has_sections) {
        let mut simple = Checklist::default();
        for line in &lines {
            if let Some(caps) = SIMPLE_ROW.captures(line) {
                let mark = caps.get(1).map_or("", |m| m.as_str());
                let text = caps.get(2).map_or("", |m| m.as_str());
                tally(&mut simple, mark, text, false);
            }
        }
        return simple;
    }
    structured
}
