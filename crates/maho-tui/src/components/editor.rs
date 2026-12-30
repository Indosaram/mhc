//! Port of senpi `packages/tui/src/components/editor.ts`.
//!
//! Multiline editor with paste/image markers, history, Emacs kill/yank, an undo stack and
//! `$`/`/`/`@` autocomplete. Behavior of record: `packages/tui/test/editor*.test.ts`,
//! `autocomplete*.test.ts`, `image-markers.test.ts` and `dollar-skill-mentions.test.ts`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::LazyLock;

use regex::Regex;

use crate::autocomplete::{
    AutocompleteItem, AutocompleteProvider, AutocompleteSignal, MentionRange, SuggestionRequest,
};
use crate::components::editor_line_render::{
    EditorLineCursor, EditorLineRenderInput, KeywordRange, render_editor_line,
};
use crate::components::select_list::{
    SelectItem, SelectList, SelectListLayoutOptions, SelectListTheme,
};
use crate::image_markers::{
    EditorImageState, IMAGE_MARKER_REGEX, ImageMarkerCanonicalization, ImageMarkerRegistry,
    format_image_marker, image_marker_id, is_image_marker,
};
use crate::keybindings::get_keybindings;
use crate::keys::{decode_printable_key, matches_key};
use crate::kill_ring::KillRing;
use crate::paste_markers::{
    EditorPasteState, MarkerSegment, PasteMarkerRegistry, SegmentRef, grapheme_segment_refs,
    is_paste_marker, paste_marker_id, segment_with_markers, word_segment_refs,
};
use crate::process_env::Env;
use crate::terminal::normalize_warp_wsl_shift_enter_input;
use crate::tui::{CURSOR_MARKER, Component, Focusable, TuiMouseEvent, TuiMouseEventResult};
use crate::undo_stack::UndoStack;
use crate::utils::{
    AUTOCOMPLETE_NON_SEPARATOR_CLASS, AUTOCOMPLETE_SEPARATOR_CLASS, WordSegment, graphemes,
    is_cjk_break, is_whitespace_char, slice_by_column, visible_width, word_segments,
};
use crate::word_navigation::{WordNavigationOptions, find_word_backward, find_word_forward};

static TRIGGER_CHARACTER_CLASS_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\\^$.*+?()\[\]{}|-]").expect("valid escape regex"));

/// Which atomic marker family a segment belongs to, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerKind {
    Paste,
    Image,
}

/// Atomic-marker predicate covering every marker family the editor treats as one grapheme.
pub fn is_atomic_marker(segment: &str) -> bool {
    is_paste_marker(segment) || is_image_marker(segment)
}

pub fn marker_kind(segment: &str) -> Option<MarkerKind> {
    if is_paste_marker(segment) {
        return Some(MarkerKind::Paste);
    }
    if is_image_marker(segment) {
        return Some(MarkerKind::Image);
    }
    None
}

fn contains_marker_prefix(text: &str) -> bool {
    text.contains("[paste #") || text.contains("[Image #")
}

/// Represents a chunk of text for word-wrap layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextChunk {
    pub text: String,
    pub start_index: usize,
    pub end_index: usize,
}

#[cfg(test)]
#[derive(Debug, Clone)]
struct WrappedLine {
    chunks: Vec<TextChunk>,
    width: usize,
}

#[derive(Debug, Clone)]
struct CachedWrappedLine {
    chunks: Vec<TextChunk>,
    width: usize,
    line_ref: String,
    content_width: usize,
}

enum PreparedWrap {
    SingleLine,
    Cached,
    Owned(Vec<TextChunk>),
}

fn is_printable_ascii_text(text: &str) -> bool {
    text.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

fn word_wrap_ascii_line(line: &str, max_width: usize) -> Vec<TextChunk> {
    if line.chars().count() <= max_width {
        return vec![TextChunk {
            text: line.to_string(),
            start_index: 0,
            end_index: line.len(),
        }];
    }

    let indices: Vec<usize> = line.char_indices().map(|(index, _)| index).collect();
    let char_count = indices.len();
    let char_at = |index: usize| -> usize { indices[index] };
    let byte_at = |index: usize| -> usize {
        if index < char_count {
            indices[index]
        } else {
            line.len()
        }
    };

    let mut chunks: Vec<TextChunk> = Vec::new();
    let mut chunk_start = 0usize;
    while chunk_start < char_count {
        let mut chunk_end = char_count.min(chunk_start + max_width);
        if chunk_end < char_count {
            let mut break_at: Option<usize> = None;
            let mut i = chunk_end;
            while i > chunk_start {
                let ch = line[char_at(i - 1)..].chars().next().unwrap_or(' ');
                if ch == ' ' || ch == '\t' {
                    break_at = Some(i - 1);
                    break;
                }
                i -= 1;
            }
            if let Some(index) = break_at
                && index > chunk_start
            {
                chunk_end = index;
            }
        }

        let raw = &line[byte_at(chunk_start)..byte_at(chunk_end)];
        let text = raw.trim_end_matches([' ', '\t']);
        if !text.is_empty() || chunks.is_empty() {
            chunks.push(TextChunk {
                text: text.to_string(),
                start_index: byte_at(chunk_start),
                end_index: byte_at(chunk_start) + raw.len(),
            });
        }
        chunk_start = chunk_end;
        while chunk_start < char_count {
            let ch = line[char_at(chunk_start)..].chars().next().unwrap_or(' ');
            if ch != ' ' && ch != '\t' {
                break;
            }
            chunk_start += 1;
        }
    }

    if chunks.is_empty() {
        vec![TextChunk {
            text: String::new(),
            start_index: 0,
            end_index: 0,
        }]
    } else {
        chunks
    }
}

/// Split a line into word-wrapped chunks, wrapping at word boundaries when possible and falling
/// back to character-level wrapping for words longer than the available width.
pub fn word_wrap_line(
    line: &str,
    max_width: usize,
    pre_segmented: Option<&[MarkerSegment]>,
) -> Vec<TextChunk> {
    if line.is_empty() || max_width == 0 {
        return vec![TextChunk {
            text: String::new(),
            start_index: 0,
            end_index: 0,
        }];
    }
    if pre_segmented.is_none()
        && !line.chars().any(|c| c.is_whitespace())
        && !contains_marker_prefix(line)
        && is_printable_ascii_text(line)
    {
        return word_wrap_ascii_line(line, max_width);
    }

    let line_width = visible_width(line);
    if line_width <= max_width {
        return vec![TextChunk {
            text: line.to_string(),
            start_index: 0,
            end_index: line.len(),
        }];
    }

    let owned_segments: Vec<MarkerSegment>;
    let segments: &[MarkerSegment] = match pre_segmented {
        Some(segments) => segments,
        None => {
            owned_segments = grapheme_segment_refs(line)
                .into_iter()
                .map(|segment| MarkerSegment {
                    index: segment.index,
                    segment: segment.segment.to_string(),
                })
                .collect();
            &owned_segments
        }
    };

    let mut chunks: Vec<TextChunk> = Vec::new();
    let mut current_width = 0usize;
    let mut chunk_start = 0usize;
    let mut wrap_opp_index: Option<usize> = None;
    let mut wrap_opp_width = 0usize;

    for i in 0..segments.len() {
        let grapheme = segments[i].segment.clone();
        let g_width = visible_width(&grapheme);
        let char_index = segments[i].index;
        let is_ws = !is_atomic_marker(&grapheme) && is_whitespace_char(&grapheme);

        if current_width + g_width > max_width {
            if let Some(opp) = wrap_opp_index
                && current_width - wrap_opp_width + g_width <= max_width
            {
                chunks.push(TextChunk {
                    text: line[chunk_start..opp].to_string(),
                    start_index: chunk_start,
                    end_index: opp,
                });
                chunk_start = opp;
                current_width -= wrap_opp_width;
            } else if chunk_start < char_index {
                chunks.push(TextChunk {
                    text: line[chunk_start..char_index].to_string(),
                    start_index: chunk_start,
                    end_index: char_index,
                });
                chunk_start = char_index;
                current_width = 0;
            }
            wrap_opp_index = None;
        }

        if g_width > max_width {
            let sub_chunks = word_wrap_line(&grapheme, max_width, None);
            for sub in &sub_chunks[..sub_chunks.len().saturating_sub(1)] {
                chunks.push(TextChunk {
                    text: sub.text.clone(),
                    start_index: char_index + sub.start_index,
                    end_index: char_index + sub.end_index,
                });
            }
            let last = sub_chunks.last().cloned().unwrap_or(TextChunk {
                text: String::new(),
                start_index: 0,
                end_index: 0,
            });
            chunk_start = char_index + last.start_index;
            current_width = visible_width(&last.text);
            wrap_opp_index = None;
            continue;
        }

        current_width += g_width;

        let next = segments.get(i + 1);
        if is_ws {
            if let Some(next) = next
                && (is_atomic_marker(&next.segment) || !is_whitespace_char(&next.segment))
            {
                wrap_opp_index = Some(next.index);
                wrap_opp_width = current_width;
            }
        } else if let Some(next) = next
            && !is_whitespace_char(&next.segment)
        {
            let is_cjk = !is_atomic_marker(&grapheme) && is_cjk_break(&grapheme);
            let next_is_cjk = !is_atomic_marker(&next.segment) && is_cjk_break(&next.segment);
            if is_cjk || next_is_cjk {
                wrap_opp_index = Some(next.index);
                wrap_opp_width = current_width;
            }
        }
    }

    chunks.push(TextChunk {
        text: line[chunk_start..].to_string(),
        start_index: chunk_start,
        end_index: line.len(),
    });

    chunks
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorState {
    pub lines: Vec<String>,
    pub cursor_line: usize,
    pub cursor_col: usize,
}

impl Default for EditorState {
    fn default() -> Self {
        Self {
            lines: vec![String::new()],
            cursor_line: 0,
            cursor_col: 0,
        }
    }
}

mod tracked_state {
    use super::{CachedWrappedLine, EditorState};

    /// Layout caches derived from `TrackedEditorState::lines` (and marker registries).
    #[derive(Debug, Default)]
    pub(super) struct LayoutCache {
        pub(super) wrapped_line_cache: Vec<Option<CachedWrappedLine>>,
        pub(super) layout_cache_width: usize,
        pub(super) visual_line_counts: Vec<usize>,
        pub(super) visual_line_prefix_sums: Vec<usize>,
        pub(super) visual_line_prefix_sums_valid: bool,
    }

    impl LayoutCache {
        pub(super) fn invalidate_line(&mut self, line_index: usize) {
            if let Some(slot) = self.wrapped_line_cache.get_mut(line_index) {
                *slot = None;
            }
            if let Some(count) = self.visual_line_counts.get_mut(line_index) {
                *count = 0;
            }
            self.visual_line_prefix_sums_valid = false;
        }

        pub(super) fn invalidate_structure(&mut self) {
            self.visual_line_counts.clear();
            self.visual_line_prefix_sums_valid = false;
        }

        pub(super) fn clear_all(&mut self) {
            self.wrapped_line_cache.clear();
            self.visual_line_counts.clear();
            self.visual_line_prefix_sums.clear();
            self.visual_line_prefix_sums_valid = false;
        }
    }

    /// Encapsulates `EditorState` so `lines` is private and cannot be mutated directly.
    /// Every write to `lines` passes through one of the mutation methods below, which
    /// unconditionally bumps `text_revision` and invalidates `LayoutCache`.
    #[derive(Debug, Clone)]
    pub(super) struct TrackedEditorState {
        lines: Vec<String>,
        pub(super) cursor_line: usize,
        pub(super) cursor_col: usize,
        text_revision: u64,
    }

    impl Default for TrackedEditorState {
        fn default() -> Self {
            let state = EditorState::default();
            Self {
                lines: state.lines,
                cursor_line: state.cursor_line,
                cursor_col: state.cursor_col,
                text_revision: 0,
            }
        }
    }

    impl TrackedEditorState {
        pub(super) fn lines(&self) -> &[String] {
            &self.lines
        }

        pub(super) fn revision(&self) -> u64 {
            self.text_revision
        }

        pub(super) fn snapshot(&self) -> EditorState {
            EditorState {
                lines: self.lines.clone(),
                cursor_line: self.cursor_line,
                cursor_col: self.cursor_col,
            }
        }

        pub(super) fn set_line(&mut self, cache: &mut LayoutCache, index: usize, value: String) {
            self.lines[index] = value;
            self.text_revision = self.text_revision.wrapping_add(1);
            cache.invalidate_line(index);
        }

        pub(super) fn set_lines(&mut self, cache: &mut LayoutCache, lines: Vec<String>) {
            self.lines = lines;
            self.text_revision = self.text_revision.wrapping_add(1);
            cache.invalidate_structure();
        }

        pub(super) fn insert_line(&mut self, cache: &mut LayoutCache, index: usize, value: String) {
            self.lines.insert(index, value);
            self.text_revision = self.text_revision.wrapping_add(1);
            cache.invalidate_structure();
        }

        pub(super) fn remove_line(&mut self, cache: &mut LayoutCache, index: usize) -> String {
            let removed = self.lines.remove(index);
            self.text_revision = self.text_revision.wrapping_add(1);
            cache.invalidate_structure();
            removed
        }

        pub(super) fn splice_lines<I>(
            &mut self,
            cache: &mut LayoutCache,
            range: std::ops::Range<usize>,
            replace_with: I,
        ) where
            I: IntoIterator<Item = String>,
        {
            self.lines.splice(range, replace_with);
            self.text_revision = self.text_revision.wrapping_add(1);
            cache.invalidate_structure();
        }

        pub(super) fn replace_state(&mut self, cache: &mut LayoutCache, state: EditorState) {
            self.lines = state.lines;
            self.cursor_line = state.cursor_line;
            self.cursor_col = state.cursor_col;
            self.text_revision = self.text_revision.wrapping_add(1);
            cache.invalidate_structure();
        }

        /// Bump revision and invalidate structural caches when marker registries change
        /// without altering `lines`.
        pub(super) fn bump_revision(&mut self, cache: &mut LayoutCache) {
            self.text_revision = self.text_revision.wrapping_add(1);
            cache.invalidate_structure();
        }
    }
}

/// Undo snapshot: editor text state plus the paste and image registries.
#[derive(Clone)]
pub struct EditorSnapshot {
    pub state: EditorState,
    pub paste_state: EditorPasteState,
    pub image_state: EditorImageState,
    pub attachment_state: Option<AttachmentState>,
}

/// Opaque attachment payload snapshot captured from the owner, restored on undo.
pub type AttachmentState = Rc<dyn std::any::Any>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LayoutLine {
    text: String,
    has_cursor: bool,
    cursor_pos: Option<usize>,
    logical_line: usize,
    start_index: usize,
}

/// senpi `keywordRangesByLine`: split buffer-wide runs into per-logical-line ranges.
///
/// PERF-DIVERGENCE(senpi editor.ts): upstream runs an O(N*K) nested loop over every logical line
/// and every keyword run; we perform a single O(N+K) two-pointer sweep over runs sorted by `start`
/// (sorting only if the finder returned out-of-order runs) and cache the projected map by
/// `(text_revision, keyword_finder)`. Output is identical for all sorted/non-overlapping runs.
fn keyword_ranges_by_line(
    lines: &[String],
    runs: &[MentionRange],
) -> BTreeMap<usize, Vec<KeywordRange>> {
    let mut by_line: BTreeMap<usize, Vec<KeywordRange>> = BTreeMap::new();
    if runs.is_empty() || lines.is_empty() {
        return by_line;
    }

    let sorted_owned: Vec<MentionRange>;
    let runs: &[MentionRange] = if runs.windows(2).all(|w| w[0].start <= w[1].start) {
        runs
    } else {
        let mut copy = runs.to_vec();
        copy.sort_by_key(|run| (run.start, run.end));
        sorted_owned = copy;
        &sorted_owned
    };

    let mut line_start = 0usize;
    let mut run_idx = 0usize;
    for (line, text) in lines.iter().enumerate() {
        let line_end = line_start + text.len();
        while run_idx < runs.len() && runs[run_idx].end <= line_start {
            run_idx += 1;
        }
        let mut j = run_idx;
        while j < runs.len() && runs[j].start < line_end {
            let run = runs[j];
            let start = run.start.max(line_start);
            let end = run.end.min(line_end);
            if start < end {
                by_line.entry(line).or_default().push(KeywordRange {
                    start: start - line_start,
                    end: end - line_start,
                    run_start: run.start as isize - line_start as isize,
                    run_length: run.end - run.start,
                });
            }
            j += 1;
        }
        line_start = line_end + 1;
    }
    by_line
}

pub type StyleFn = Rc<dyn Fn(&str) -> String>;
/// senpi's `terminalSocketExists` option.
pub type TerminalSocketExists = Rc<dyn Fn(&str) -> bool>;
pub type SubmitCallback = Box<dyn FnMut(&str)>;
pub type ChangeCallback = Box<dyn FnMut(&str)>;
pub type ImageMarkersChangedCallback = Box<dyn FnMut(&[u64])>;
pub type SnapshotAttachmentCallback = Box<dyn Fn() -> Option<AttachmentState>>;
pub type RestoreAttachmentCallback = Box<dyn FnMut(&AttachmentState)>;

pub type KeywordFinder = Rc<dyn Fn(&str) -> Vec<MentionRange>>;
pub type KeywordCharStyle = Rc<dyn Fn(&str, usize, usize) -> String>;

/// senpi `EditorKeywordHighlight`: `find` returns byte ranges of reserved keyword runs in the
/// whole buffer; `style` paints one character given its index in, and the length of, its run.
#[derive(Clone)]
pub struct EditorKeywordHighlight {
    pub find: KeywordFinder,
    pub style: KeywordCharStyle,
}

pub struct EditorTheme {
    /// Paints reserved prompt keywords (for example `ulw`); omit to render them plain.
    pub keyword_highlight: Option<EditorKeywordHighlight>,
    pub border_color: StyleFn,
    /// Style for resolved mention tokens (for example a known `$skill`); omit to render them plain.
    pub mention: Option<StyleFn>,
    /// Theme for the autocomplete/slash SelectList built by `create_autocomplete_list()`.
    pub select_list: SelectListTheme,
}

/// Host seam: senpi's editor reaches `this.tui.terminal.rows` and `this.tui.requestRender()`.
pub trait EditorTuiHost {
    fn request_render(&self);
    fn terminal_rows(&self) -> usize;
    fn full_redraws(&self) -> u64 {
        0
    }
    /// senpi `tui.getShowHardwareCursor()`: when the terminal cursor is shown the editor skips its
    /// reverse-video fake cursor.
    fn show_hardware_cursor(&self) -> bool {
        false
    }
}

#[derive(Default)]
pub struct EditorOptions {
    pub padding_x: Option<usize>,
    pub autocomplete_max_visible: Option<usize>,
    pub terminal_environment: Option<Env>,
    pub terminal_platform: Option<String>,
    pub terminal_socket_exists: Option<TerminalSocketExists>,
}

const SLASH_COMMAND_MIN_PRIMARY_COLUMN_WIDTH: usize = 12;
const SLASH_COMMAND_MAX_PRIMARY_COLUMN_WIDTH: usize = 32;
const DEFAULT_AUTOCOMPLETE_TRIGGER_CHARACTERS: [&str; 3] = ["@", "#", "$"];
const ATTACHMENT_AUTOCOMPLETE_DEBOUNCE_MS: u64 = 20;

/// senpi's `{ force, explicitTab, acceptSelection }` request options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AutocompleteRequestOptions {
    force: bool,
    explicit_tab: bool,
    /// Apply the best match of the fresh suggestions instead of showing them.
    accept_selection: bool,
    /// Submit when the accepted match is a command argument that is already typed in full.
    submit_exact: bool,
}

/// One started request: senpi's `requestId`, `AbortController` and the snapshot
/// `isAutocompleteRequestCurrent` compares against.
struct AutocompleteRequest {
    request_id: u64,
    signal: AutocompleteSignal,
    snapshot_text: String,
    snapshot_line: usize,
    snapshot_col: usize,
    options: AutocompleteRequestOptions,
}

/// A request whose provider answer arrives later (senpi's awaited `getSuggestions`).
struct InFlightAutocomplete {
    request: AutocompleteRequest,
    receiver: std::sync::mpsc::Receiver<Option<crate::autocomplete::AutocompleteSuggestions>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutocompleteState {
    Regular,
    Force,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastAction {
    Kill,
    Yank,
    TypeWord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JumpMode {
    Forward,
    Backward,
}

fn escape_character_class(value: &str) -> String {
    TRIGGER_CHARACTER_CLASS_ESCAPE
        .replace_all(value, "\\$0")
        .into_owned()
}

/// senpi `autocompleteTokenStartSource`: start of text or a separator, then optional prose wrappers.
fn autocomplete_token_start() -> String {
    format!("(?:^|{AUTOCOMPLETE_SEPARATOR_CLASS})[(\\[{{<`]*")
}

fn build_trigger_pattern(trigger_characters: &[String]) -> Regex {
    let class: String = trigger_characters
        .iter()
        .map(|character| escape_character_class(character))
        .collect();
    Regex::new(&format!(
        "{}(?:@\"[^\"]*|[{class}]{AUTOCOMPLETE_NON_SEPARATOR_CLASS}*)$",
        autocomplete_token_start()
    ))
    .expect("valid trigger pattern")
}

fn build_debounce_pattern(trigger_characters: &[String]) -> Regex {
    let escaped_without_at: String = trigger_characters
        .iter()
        .filter(|character| character.as_str() != "@")
        .map(|character| escape_character_class(character))
        .collect();
    Regex::new(&format!(
        "{}(?:@(?:\"[^\"]*|{AUTOCOMPLETE_NON_SEPARATOR_CLASS}*)|[{escaped_without_at}]{AUTOCOMPLETE_NON_SEPARATOR_CLASS}*)$",
        autocomplete_token_start()
    ))
    .expect("valid debounce pattern")
}

fn create_scroll_border(direction: &str, hidden_line_count: usize, width: usize) -> String {
    let available_width = width;
    let label = format!(" {direction} {hidden_line_count} more ");
    let label_width = visible_width(&label);
    if label_width + 2 <= available_width {
        let left_width = (available_width - label_width) / 2;
        return format!(
            "{}{}{}",
            "─".repeat(left_width),
            label,
            "─".repeat(available_width - left_width - label_width)
        );
    }

    let indicator = format!("─── {direction} {hidden_line_count} more ");
    let indicator_width = visible_width(&indicator);
    if available_width >= indicator_width {
        return format!(
            "{indicator}{}",
            "─".repeat(available_width - indicator_width)
        );
    }

    let ellipsis: String = "...".chars().take(available_width).collect();
    let indicator_width = available_width - visible_width(&ellipsis);
    format!(
        "{}{}",
        slice_by_column(&indicator, 0, indicator_width, true),
        ellipsis
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentMode {
    Word,
    Grapheme,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VisualLine {
    logical_line: usize,
    start_col: usize,
    length: usize,
}

/// Multiline editor primitive.
pub struct Editor {
    tui: Rc<dyn EditorTuiHost>,
    theme: EditorTheme,
    padding_x: usize,
    terminal_environment: Env,
    terminal_platform: Option<String>,
    terminal_socket_exists: Option<TerminalSocketExists>,
    state: tracked_state::TrackedEditorState,
    focused: bool,
    last_width: usize,
    rendered_visible_line_count: usize,
    rendered_autocomplete_height: usize,
    scroll_offset: usize,
    pub border_color: StyleFn,
    autocomplete_provider: Option<Rc<RefCell<dyn AutocompleteProvider>>>,
    autocomplete_trigger_characters: Vec<String>,
    autocomplete_trigger_pattern: Regex,
    autocomplete_debounce_pattern: Regex,
    autocomplete_list: Option<SelectList>,
    autocomplete_state: Option<AutocompleteState>,
    autocomplete_prefix: String,
    /// senpi `autocompleteListSnapshot`: text and cursor the shown list was computed for.
    autocomplete_list_snapshot: Option<(String, usize, usize)>,
    autocomplete_max_visible: usize,
    pending_autocomplete_select: Rc<RefCell<Option<SelectItem>>>,
    /// senpi `autocompleteDebounceTimer`: the deadline a debounced request starts at, polled by
    /// [`Editor::poll_autocomplete`] from the host loop.
    autocomplete_debounce: Option<(std::time::Instant, AutocompleteRequestOptions)>,
    /// senpi `autocompleteAbort` + the awaited request.
    autocomplete_in_flight: Option<InFlightAutocomplete>,
    autocomplete_request_id: u64,
    paste_markers: PasteMarkerRegistry,
    image_markers: ImageMarkerRegistry,
    paste_buffer: String,
    is_in_paste: bool,
    history: Vec<String>,
    history_index: i64,
    history_draft: Option<EditorState>,
    kill_ring: KillRing,
    last_action: Option<LastAction>,
    jump_mode: Option<JumpMode>,
    preferred_visual_col: Option<usize>,
    snapped_from_cursor_col: Option<usize>,
    undo_stack: UndoStack<EditorSnapshot>,
    /// Layout caches invalidated automatically by every `TrackedEditorState` write.
    layout_cache: tracked_state::LayoutCache,
    /// `text_revision` for which `keyword_cache_by_line` was computed; `None` until first render.
    keyword_cache_revision: Option<u64>,
    /// Identity of the `KeywordFinder` that produced `keyword_cache_by_line`.
    keyword_cache_finder: Option<KeywordFinder>,
    /// Pre-projected per-logical-line keyword ranges, reused across frames while revision matches.
    keyword_cache_by_line: BTreeMap<usize, Vec<KeywordRange>>,
    pub on_submit: Option<SubmitCallback>,
    pub on_change: Option<ChangeCallback>,
    /// Fired whenever image markers are added, removed, pruned or renumbered, with the
    /// PRE-renumber ids in reading order.
    pub on_image_markers_changed: Option<ImageMarkersChangedCallback>,
    /// Owner hook: capture the attachment payloads keyed by marker id so an undo can restore them.
    pub snapshot_attachment_state: Option<SnapshotAttachmentCallback>,
    /// Owner hook: restore the attachment payloads captured by `snapshot_attachment_state`.
    pub restore_attachment_state: Option<RestoreAttachmentCallback>,
    pub disable_submit: bool,
}

impl Editor {
    pub fn new(tui: Rc<dyn EditorTuiHost>, theme: EditorTheme, options: EditorOptions) -> Self {
        let padding_x = options.padding_x.unwrap_or(0);
        let autocomplete_max_visible = options.autocomplete_max_visible.unwrap_or(5).clamp(3, 20);
        let trigger_characters: Vec<String> = DEFAULT_AUTOCOMPLETE_TRIGGER_CHARACTERS
            .iter()
            .map(|character| (*character).to_string())
            .collect();
        Self {
            tui,
            border_color: theme.border_color.clone(),
            theme,
            padding_x,
            terminal_environment: options.terminal_environment.unwrap_or_default(),
            terminal_platform: options.terminal_platform,
            terminal_socket_exists: options.terminal_socket_exists,
            state: tracked_state::TrackedEditorState::default(),
            focused: false,
            last_width: 80,
            rendered_visible_line_count: 1,
            rendered_autocomplete_height: 0,
            scroll_offset: 0,
            autocomplete_provider: None,
            autocomplete_trigger_pattern: build_trigger_pattern(&trigger_characters),
            autocomplete_debounce_pattern: build_debounce_pattern(&trigger_characters),
            autocomplete_trigger_characters: trigger_characters,
            autocomplete_list: None,
            autocomplete_state: None,
            autocomplete_prefix: String::new(),
            autocomplete_list_snapshot: None,
            autocomplete_max_visible,
            pending_autocomplete_select: Rc::new(RefCell::new(None)),
            autocomplete_debounce: None,
            autocomplete_in_flight: None,
            autocomplete_request_id: 0,
            paste_markers: PasteMarkerRegistry::new(),
            image_markers: ImageMarkerRegistry::new(),
            paste_buffer: String::new(),
            is_in_paste: false,
            history: Vec::new(),
            history_index: -1,
            history_draft: None,
            kill_ring: KillRing::new(),
            last_action: None,
            jump_mode: None,
            preferred_visual_col: None,
            snapped_from_cursor_col: None,
            undo_stack: UndoStack::new(),
            layout_cache: tracked_state::LayoutCache::default(),
            keyword_cache_revision: None,
            keyword_cache_finder: None,
            keyword_cache_by_line: BTreeMap::new(),
            on_submit: None,
            on_change: None,
            on_image_markers_changed: None,
            snapshot_attachment_state: None,
            restore_attachment_state: None,
            disable_submit: false,
        }
    }

    /// senpi's `this.segment(text, "word")`: marker-aware word segments for word navigation.
    fn segment_word<'a>(&self, text: &'a str) -> Vec<WordSegment<'a>> {
        let merged = self.segment(text, SegmentMode::Word);
        let base = word_segments(text);
        let mut out: Vec<WordSegment<'a>> = Vec::with_capacity(merged.len());
        let mut base_index = 0usize;
        for segment in merged {
            while base_index < base.len() && base[base_index].index < segment.index {
                base_index += 1;
            }
            let is_word_like = match base.get(base_index) {
                Some(candidate)
                    if candidate.index == segment.index
                        && candidate.segment.len() == segment.segment.len() =>
                {
                    candidate.is_word_like
                }
                _ => true,
            };
            out.push(WordSegment {
                segment: &text[segment.index..segment.index + segment.segment.len()],
                index: segment.index,
                is_word_like,
            });
        }
        out
    }

    /// Segment text with marker awareness, only merging exact canonical markers.
    fn segment(&self, text: &str, mode: SegmentMode) -> Vec<MarkerSegment> {
        let authorized = self.authorized_markers(text);
        let base = match mode {
            SegmentMode::Word => word_segment_refs(text),
            SegmentMode::Grapheme => grapheme_segment_refs(text),
        };
        segment_with_markers(text, &base, &authorized)
    }

    /// Union of every marker family that must segment as one atomic grapheme.
    fn authorized_markers(&self, text: &str) -> BTreeSet<String> {
        let image_markers = self.image_markers.authorized_markers(text);
        if image_markers.is_empty() {
            return self.paste_markers.authorized_markers(text);
        }
        let mut merged = self.paste_markers.authorized_markers(text);
        for marker in image_markers {
            merged.insert(marker);
        }
        merged
    }

    fn set_line(&mut self, line_index: usize, value: String) {
        self.state
            .set_line(&mut self.layout_cache, line_index, value);
    }

    fn set_lines(&mut self, lines: Vec<String>) {
        self.state.set_lines(&mut self.layout_cache, lines);
    }

    fn insert_line(&mut self, line_index: usize, value: String) {
        self.state
            .insert_line(&mut self.layout_cache, line_index, value);
    }

    fn remove_line(&mut self, line_index: usize) -> String {
        self.state.remove_line(&mut self.layout_cache, line_index)
    }

    fn splice_lines<I>(&mut self, range: std::ops::Range<usize>, replace_with: I)
    where
        I: IntoIterator<Item = String>,
    {
        self.state
            .splice_lines(&mut self.layout_cache, range, replace_with);
    }

    fn replace_state(&mut self, state: EditorState) {
        self.state.replace_state(&mut self.layout_cache, state);
    }

    fn mark_markers_mutated(&mut self) {
        self.state.bump_revision(&mut self.layout_cache);
    }

    fn remove_paste_marker(&mut self, id: u64) -> bool {
        let removal = self.paste_markers.remove(id, &self.get_text());
        if !removal.removed {
            return false;
        }
        self.set_lines(split_lines(&removal.text));
        true
    }

    fn remove_image_marker(&mut self, id: u64) -> bool {
        let survivors: Vec<u64> = self
            .image_markers
            .ids(&self.get_text())
            .into_iter()
            .filter(|entry_id| *entry_id != id)
            .collect();
        let removal = self.image_markers.remove(id, &self.get_text());
        if !removal.removed {
            return false;
        }
        self.set_lines(split_lines(&removal.text));
        self.notify_image_markers_changed_order(&survivors);
        true
    }

    fn remove_marker_segment(&mut self, segment: &str) -> bool {
        match marker_kind(segment) {
            Some(MarkerKind::Paste) => match paste_marker_id(segment) {
                Some(id) => self.remove_paste_marker(id),
                None => false,
            },
            Some(MarkerKind::Image) => match image_marker_id(segment) {
                Some(id) => self.remove_image_marker(id),
                None => false,
            },
            None => false,
        }
    }

    fn notify_image_markers_changed(&mut self) {
        let order = self.image_markers.ids(&self.get_text());
        self.notify_image_markers_changed_order(&order);
    }

    fn notify_image_markers_changed_order(&mut self, order: &[u64]) {
        if let Some(callback) = self.on_image_markers_changed.as_mut() {
            callback(order);
        }
    }

    fn notify_change(&mut self) {
        if self.on_change.is_some() {
            let text = self.get_text();
            if let Some(callback) = self.on_change.as_mut() {
                callback(&text);
            }
        }
    }

    pub fn get_padding_x(&self) -> usize {
        self.padding_x
    }

    pub fn set_padding_x(&mut self, padding: usize) {
        if self.padding_x != padding {
            self.padding_x = padding;
            self.tui.request_render();
        }
    }

    pub fn get_autocomplete_max_visible(&self) -> usize {
        self.autocomplete_max_visible
    }

    pub fn set_autocomplete_max_visible(&mut self, max_visible: usize) {
        let new_max_visible = max_visible.clamp(3, 20);
        if self.autocomplete_max_visible != new_max_visible {
            self.autocomplete_max_visible = new_max_visible;
            self.tui.request_render();
        }
    }

    pub fn set_autocomplete_provider(&mut self, provider: Rc<RefCell<dyn AutocompleteProvider>>) {
        self.cancel_autocomplete();
        let trigger_characters = provider.borrow().trigger_characters();
        self.autocomplete_provider = Some(provider);
        self.set_autocomplete_trigger_characters(&trigger_characters);
    }

    /// Add a prompt to history for up/down arrow navigation. Called after successful submission.
    pub fn add_to_history(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.first().is_some_and(|first| first == trimmed) {
            return;
        }
        self.history.insert(0, trimmed.to_string());
        if self.history.len() > 100 {
            self.history.pop();
        }
    }

    /// Drop every history entry and leave history browsing (the session the entries came from was
    /// replaced).
    pub fn clear_history(&mut self) {
        self.history.clear();
        self.exit_history_browsing();
    }

    fn is_editor_empty(&self) -> bool {
        self.state.lines().len() == 1 && self.state.lines()[0].is_empty()
    }

    fn is_on_first_visual_line(&mut self) -> bool {
        // PERF-DIVERGENCE(senpi editor.ts): upstream builds the full N-line visual map just to
        // test whether the cursor is on visual row 0; any logical line > 0 cannot be on row 0, so
        // we inspect only logical line 0 in O(1).
        if self.state.lines().is_empty() {
            return true;
        }
        if self.state.cursor_line > 0 {
            return false;
        }
        let vls = self.visual_lines_for_logical_line(0, self.last_width);
        find_visual_line_at(&vls, 0, self.state.cursor_col) == 0
    }

    fn is_on_last_visual_line(&mut self) -> bool {
        // PERF-DIVERGENCE(senpi editor.ts): upstream builds the full N-line visual map just to
        // test whether the cursor is on the last visual row; any logical line before the final
        // logical line cannot be on the last visual row, so we inspect only the final line in O(1).
        let last_logical = self.state.lines().len().saturating_sub(1);
        if self.state.cursor_line < last_logical {
            return false;
        }
        let vls = self.visual_lines_for_logical_line(last_logical, self.last_width);
        find_visual_line_at(&vls, last_logical, self.state.cursor_col)
            == vls.len().saturating_sub(1)
    }

    fn navigate_history(&mut self, direction: i64) {
        self.last_action = None;
        if self.history.is_empty() {
            return;
        }

        let new_index = self.history_index - direction;
        if new_index < -1 || new_index >= self.history.len() as i64 {
            return;
        }

        if self.history_index == -1 && new_index >= 0 {
            self.push_undo_snapshot();
            self.history_draft = Some(self.state.snapshot());
        }

        self.history_index = new_index;

        if self.history_index == -1 {
            let draft = self.history_draft.take();
            if let Some(draft) = draft {
                self.replace_state(draft);
                self.preferred_visual_col = None;
                self.snapped_from_cursor_col = None;
                self.scroll_offset = 0;
                self.notify_change();
            } else {
                self.set_text_internal("", CursorPlacement::End);
            }
        } else {
            let entry = self
                .history
                .get(self.history_index as usize)
                .cloned()
                .unwrap_or_default();
            let placement = if direction == -1 {
                CursorPlacement::Start
            } else {
                CursorPlacement::End
            };
            self.set_text_internal(&entry, placement);
        }
    }

    fn exit_history_browsing(&mut self) {
        self.history_index = -1;
        self.history_draft = None;
    }

    /// Internal set_text that doesn't reset history state - used by `navigate_history`.
    fn set_text_internal(&mut self, text: &str, cursor_placement: CursorPlacement) {
        let lines = split_lines(text);
        self.set_lines(if lines.is_empty() {
            vec![String::new()]
        } else {
            lines
        });
        self.state.cursor_line = match cursor_placement {
            CursorPlacement::Start => 0,
            CursorPlacement::End => self.state.lines().len().saturating_sub(1),
        };
        let col = match cursor_placement {
            CursorPlacement::Start => 0,
            CursorPlacement::End => self
                .state
                .lines()
                .get(self.state.cursor_line)
                .map(String::len)
                .unwrap_or(0),
        };
        self.set_cursor_col(col);
        self.scroll_offset = 0;
        self.notify_change();
    }

    #[cfg(test)]
    fn get_wrapped_line(&mut self, line_index: usize, content_width: usize) -> WrappedLine {
        let line = self
            .state
            .lines()
            .get(line_index)
            .cloned()
            .unwrap_or_default();
        if let Some(Some(cached)) = self.layout_cache.wrapped_line_cache.get(line_index)
            && cached.line_ref == line
            && cached.content_width == content_width
        {
            if cached.width <= content_width && cached.chunks.is_empty() {
                return WrappedLine {
                    chunks: vec![TextChunk {
                        text: line.clone(),
                        start_index: 0,
                        end_index: line.len(),
                    }],
                    width: cached.width,
                };
            }
            return WrappedLine {
                chunks: cached.chunks.clone(),
                width: cached.width,
            };
        }

        let width = if is_printable_ascii_text(&line) {
            line.len()
        } else {
            visible_width(&line)
        };
        if contains_marker_prefix(&line) {
            let chunks = if width <= content_width {
                vec![TextChunk {
                    text: line.clone(),
                    start_index: 0,
                    end_index: line.len(),
                }]
            } else {
                let segments = self.segment(&line, SegmentMode::Grapheme);
                word_wrap_line(&line, content_width, Some(&segments))
            };
            return WrappedLine { chunks, width };
        }

        let chunks = if width <= content_width {
            vec![TextChunk {
                text: line.clone(),
                start_index: 0,
                end_index: line.len(),
            }]
        } else {
            word_wrap_line(&line, content_width, None)
        };
        let wrapped = CachedWrappedLine {
            chunks: chunks.clone(),
            width,
            line_ref: line,
            content_width,
        };
        while self.layout_cache.wrapped_line_cache.len() <= line_index {
            self.layout_cache.wrapped_line_cache.push(None);
        }
        self.layout_cache.wrapped_line_cache[line_index] = Some(wrapped);
        WrappedLine { chunks, width }
    }

    /// Return the visual line count for logical line `line_index` at `content_width`, populating
    /// `wrapped_line_cache` lazily without cloning non-wrapping ASCII lines or cached chunk vecs.
    fn compute_logical_line_visual_count(
        &mut self,
        line_index: usize,
        content_width: usize,
    ) -> usize {
        let Some(line) = self.state.lines().get(line_index) else {
            return 1;
        };
        if line.is_empty() || (is_printable_ascii_text(line) && line.len() <= content_width) {
            return 1;
        }
        if let Some(Some(cached)) = self.layout_cache.wrapped_line_cache.get(line_index)
            && cached.content_width == content_width
            && cached.line_ref == *line
        {
            return if cached.width <= content_width {
                1
            } else {
                cached.chunks.len()
            };
        }

        let width = if is_printable_ascii_text(line) {
            line.len()
        } else {
            visible_width(line)
        };
        if width <= content_width {
            if !contains_marker_prefix(line) {
                let wrapped = CachedWrappedLine {
                    chunks: Vec::new(),
                    width,
                    line_ref: line.clone(),
                    content_width,
                };
                if self.layout_cache.wrapped_line_cache.len() <= line_index {
                    self.layout_cache
                        .wrapped_line_cache
                        .resize(line_index + 1, None);
                }
                self.layout_cache.wrapped_line_cache[line_index] = Some(wrapped);
            }
            return 1;
        }
        if contains_marker_prefix(line) {
            let line_owned = line.clone();
            let segments = self.segment(&line_owned, SegmentMode::Grapheme);
            let chunks = word_wrap_line(&line_owned, content_width, Some(&segments));
            return chunks.len();
        }
        let chunks = word_wrap_line(line, content_width, None);
        let count = chunks.len();
        let wrapped = CachedWrappedLine {
            chunks,
            width,
            line_ref: line.clone(),
            content_width,
        };
        if self.layout_cache.wrapped_line_cache.len() <= line_index {
            self.layout_cache
                .wrapped_line_cache
                .resize(line_index + 1, None);
        }
        self.layout_cache.wrapped_line_cache[line_index] = Some(wrapped);
        count
    }

    /// Ensure `visual_line_counts` and `visual_line_prefix_sums` are valid for `content_width`.
    ///
    /// PERF-DIVERGENCE(senpi editor.ts): upstream runs `layoutText(layoutWidth)` across all N
    /// logical lines on every frame, cloning every line and chunk vector before slicing the
    /// visible viewport; we cache per-logical-line visual counts and prefix sums invalidated
    /// lazily on edit or width change, then materialize only the visible window.
    fn ensure_visual_line_index(&mut self, content_width: usize) {
        if self.layout_cache.layout_cache_width != content_width {
            self.layout_cache.wrapped_line_cache.clear();
            self.layout_cache.visual_line_counts.clear();
            self.layout_cache.visual_line_prefix_sums.clear();
            self.layout_cache.layout_cache_width = content_width;
            self.layout_cache.visual_line_prefix_sums_valid = false;
        }

        let num_lines = self.state.lines().len();
        if self.layout_cache.visual_line_prefix_sums_valid
            && self.layout_cache.visual_line_prefix_sums.len() == num_lines + 1
            && self.layout_cache.visual_line_counts.len() == num_lines
        {
            return;
        }

        if self.layout_cache.wrapped_line_cache.len() > num_lines {
            self.layout_cache.wrapped_line_cache.truncate(num_lines);
        }
        self.layout_cache.visual_line_counts.resize(num_lines, 0);
        self.layout_cache.visual_line_prefix_sums.clear();
        self.layout_cache
            .visual_line_prefix_sums
            .reserve(num_lines + 1);
        let mut running = 0usize;
        self.layout_cache.visual_line_prefix_sums.push(0);
        for i in 0..num_lines {
            let count = if self.layout_cache.visual_line_counts[i] != 0 {
                self.layout_cache.visual_line_counts[i]
            } else {
                let c = self.compute_logical_line_visual_count(i, content_width);
                self.layout_cache.visual_line_counts[i] = c;
                c
            };
            running += count;
            self.layout_cache.visual_line_prefix_sums.push(running);
        }
        self.layout_cache.visual_line_prefix_sums_valid = true;
    }

    /// Ensure `wrapped_line_cache[line_index]` holds the wrapped chunks for a non-marker line
    /// that wraps at `content_width`. Returns `None` when the line does not wrap (`width <= content_width`),
    /// or `Some(owned_chunks)` ONLY for marker lines (which are not cached in `wrapped_line_cache`);
    /// for cached wrapped lines, callers borrow `&self.layout_cache.wrapped_line_cache[line_index]` directly.
    fn prepare_wrapped_chunks(&mut self, line_index: usize, content_width: usize) -> PreparedWrap {
        let Some(line) = self.state.lines().get(line_index) else {
            return PreparedWrap::SingleLine;
        };
        if line.is_empty() || (is_printable_ascii_text(line) && line.len() <= content_width) {
            return PreparedWrap::SingleLine;
        }
        if let Some(Some(cached)) = self.layout_cache.wrapped_line_cache.get(line_index)
            && cached.content_width == content_width
            && cached.line_ref == *line
        {
            return if cached.width <= content_width {
                PreparedWrap::SingleLine
            } else {
                PreparedWrap::Cached
            };
        }
        let width = if is_printable_ascii_text(line) {
            line.len()
        } else {
            visible_width(line)
        };
        if width <= content_width {
            if !contains_marker_prefix(line) {
                let wrapped = CachedWrappedLine {
                    chunks: Vec::new(),
                    width,
                    line_ref: line.clone(),
                    content_width,
                };
                if self.layout_cache.wrapped_line_cache.len() <= line_index {
                    self.layout_cache
                        .wrapped_line_cache
                        .resize(line_index + 1, None);
                }
                self.layout_cache.wrapped_line_cache[line_index] = Some(wrapped);
            }
            return PreparedWrap::SingleLine;
        }
        if contains_marker_prefix(line) {
            let line_owned = line.clone();
            let segments = self.segment(&line_owned, SegmentMode::Grapheme);
            let chunks = word_wrap_line(&line_owned, content_width, Some(&segments));
            return PreparedWrap::Owned(chunks);
        }
        let chunks = word_wrap_line(line, content_width, None);
        let wrapped = CachedWrappedLine {
            chunks,
            width,
            line_ref: line.clone(),
            content_width,
        };
        if self.layout_cache.wrapped_line_cache.len() <= line_index {
            self.layout_cache
                .wrapped_line_cache
                .resize(line_index + 1, None);
        }
        self.layout_cache.wrapped_line_cache[line_index] = Some(wrapped);
        PreparedWrap::Cached
    }

    /// Compute the global visual row index of the cursor in O(1) using `visual_line_prefix_sums`
    /// and only the cursor's logical line.
    fn cursor_visual_line_index(&mut self, content_width: usize) -> usize {
        let cursor_logical = self.state.cursor_line;
        if cursor_logical >= self.state.lines().len() {
            return 0;
        }
        let base = self.layout_cache.visual_line_prefix_sums[cursor_logical];
        let cursor_pos = self.state.cursor_col;
        match self.prepare_wrapped_chunks(cursor_logical, content_width) {
            PreparedWrap::SingleLine => base,
            PreparedWrap::Cached => {
                let chunks = self.layout_cache.wrapped_line_cache[cursor_logical]
                    .as_ref()
                    .map(|c| c.chunks.as_slice())
                    .unwrap_or(&[]);
                for (chunk_index, chunk) in chunks.iter().enumerate() {
                    let is_last_chunk = chunk_index == chunks.len().saturating_sub(1);
                    let has_cursor = if is_last_chunk {
                        cursor_pos >= chunk.start_index
                    } else {
                        cursor_pos >= chunk.start_index && cursor_pos < chunk.end_index
                    };
                    if has_cursor {
                        return base + chunk_index;
                    }
                }
                0
            }
            PreparedWrap::Owned(chunks) => {
                for (chunk_index, chunk) in chunks.iter().enumerate() {
                    let is_last_chunk = chunk_index == chunks.len().saturating_sub(1);
                    let has_cursor = if is_last_chunk {
                        cursor_pos >= chunk.start_index
                    } else {
                        cursor_pos >= chunk.start_index && cursor_pos < chunk.end_index
                    };
                    if has_cursor {
                        return base + chunk_index;
                    }
                }
                0
            }
        }
    }

    /// Materialize ONLY the visible `[window_start..window_end)` slice of `LayoutLine`s,
    /// borrowing `&self.state.lines()[i]` and `&cached.chunks` without touching off-screen lines.
    fn layout_window(
        &mut self,
        content_width: usize,
        window_start: usize,
        window_end: usize,
    ) -> Vec<LayoutLine> {
        if window_start >= window_end {
            return Vec::new();
        }
        let mut visible = Vec::with_capacity(window_end - window_start);
        let num_lines = self.state.lines().len();
        let start_logical = self
            .layout_cache
            .visual_line_prefix_sums
            .partition_point(|&s| s <= window_start)
            .saturating_sub(1)
            .min(num_lines);

        for i in start_logical..num_lines {
            let line_visual_start = self.layout_cache.visual_line_prefix_sums[i];
            if line_visual_start >= window_end {
                break;
            }
            let is_current_line = i == self.state.cursor_line;
            let cursor_pos = self.state.cursor_col;

            match self.prepare_wrapped_chunks(i, content_width) {
                PreparedWrap::SingleLine => {
                    if line_visual_start >= window_start {
                        let text = self.state.lines()[i].clone();
                        if is_current_line {
                            visible.push(LayoutLine {
                                text,
                                has_cursor: true,
                                cursor_pos: Some(cursor_pos),
                                logical_line: i,
                                start_index: 0,
                            });
                        } else {
                            visible.push(LayoutLine {
                                text,
                                has_cursor: false,
                                cursor_pos: None,
                                logical_line: i,
                                start_index: 0,
                            });
                        }
                    }
                }
                PreparedWrap::Cached => {
                    let chunks = self.layout_cache.wrapped_line_cache[i]
                        .as_ref()
                        .map(|c| c.chunks.as_slice())
                        .unwrap_or(&[]);
                    Self::push_visible_chunks(
                        &mut visible,
                        i,
                        line_visual_start,
                        window_start,
                        window_end,
                        is_current_line,
                        cursor_pos,
                        chunks,
                    );
                }
                PreparedWrap::Owned(chunks) => {
                    Self::push_visible_chunks(
                        &mut visible,
                        i,
                        line_visual_start,
                        window_start,
                        window_end,
                        is_current_line,
                        cursor_pos,
                        &chunks,
                    );
                }
            }
        }
        visible
    }

    #[allow(clippy::too_many_arguments)]
    fn push_visible_chunks(
        visible: &mut Vec<LayoutLine>,
        logical_line: usize,
        line_visual_start: usize,
        window_start: usize,
        window_end: usize,
        is_current_line: bool,
        cursor_pos: usize,
        chunks: &[TextChunk],
    ) {
        let last_chunk_idx = chunks.len().saturating_sub(1);
        let first_needed = window_start.saturating_sub(line_visual_start);
        let last_needed = (window_end.saturating_sub(line_visual_start)).min(chunks.len());
        for (chunk_index, chunk) in chunks
            .iter()
            .enumerate()
            .take(last_needed)
            .skip(first_needed)
        {
            let is_last_chunk = chunk_index == last_chunk_idx;
            let mut has_cursor_in_chunk = false;
            let mut adjusted_cursor_pos = 0usize;

            if is_current_line {
                if is_last_chunk {
                    has_cursor_in_chunk = cursor_pos >= chunk.start_index;
                    adjusted_cursor_pos = cursor_pos.saturating_sub(chunk.start_index);
                } else {
                    has_cursor_in_chunk =
                        cursor_pos >= chunk.start_index && cursor_pos < chunk.end_index;
                    if has_cursor_in_chunk {
                        adjusted_cursor_pos = cursor_pos - chunk.start_index;
                        if adjusted_cursor_pos > chunk.text.len() {
                            adjusted_cursor_pos = chunk.text.len();
                        }
                    }
                }
            }

            if has_cursor_in_chunk {
                visible.push(LayoutLine {
                    text: chunk.text.clone(),
                    has_cursor: true,
                    cursor_pos: Some(adjusted_cursor_pos),
                    logical_line,
                    start_index: chunk.start_index,
                });
            } else {
                visible.push(LayoutLine {
                    text: chunk.text.clone(),
                    has_cursor: false,
                    cursor_pos: None,
                    logical_line,
                    start_index: chunk.start_index,
                });
            }
        }
    }

    /// Return the `VisualLine` segments for a single logical line in O(1) without touching the
    /// rest of the buffer.
    fn visual_lines_for_logical_line(
        &mut self,
        line_index: usize,
        width: usize,
    ) -> Vec<VisualLine> {
        let Some(line) = self.state.lines().get(line_index) else {
            return Vec::new();
        };
        if line.is_empty() {
            return vec![VisualLine {
                logical_line: line_index,
                start_col: 0,
                length: 0,
            }];
        }
        let line_len = line.len();
        match self.prepare_wrapped_chunks(line_index, width) {
            PreparedWrap::SingleLine => vec![VisualLine {
                logical_line: line_index,
                start_col: 0,
                length: line_len,
            }],
            PreparedWrap::Cached => self.layout_cache.wrapped_line_cache[line_index]
                .as_ref()
                .map(|c| {
                    c.chunks
                        .iter()
                        .map(|chunk| VisualLine {
                            logical_line: line_index,
                            start_col: chunk.start_index,
                            length: chunk.end_index - chunk.start_index,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            PreparedWrap::Owned(chunks) => chunks
                .iter()
                .map(|chunk| VisualLine {
                    logical_line: line_index,
                    start_col: chunk.start_index,
                    length: chunk.end_index - chunk.start_index,
                })
                .collect(),
        }
    }

    pub fn render_top_border(&self, width: usize, hidden_line_count: usize) -> String {
        let border = if hidden_line_count > 0 {
            create_scroll_border("↑", hidden_line_count, width)
        } else {
            "─".repeat(width)
        };
        (self.border_color)(&border)
    }

    pub fn render_bottom_border(&self, width: usize, hidden_line_count: usize) -> String {
        let border = if hidden_line_count > 0 {
            create_scroll_border("↓", hidden_line_count, width)
        } else {
            "─".repeat(width)
        };
        (self.border_color)(&border)
    }

    pub fn render_editor(&mut self, width: usize) -> Vec<String> {
        let max_padding = (width.saturating_sub(1)) / 2;
        let padding_x = self.padding_x.min(max_padding);
        let content_width = width.saturating_sub(padding_x * 2).max(1);
        let layout_width = content_width
            .saturating_sub(if padding_x > 0 { 0 } else { 1 })
            .max(1);

        self.last_width = layout_width;

        let terminal_rows = self.tui.terminal_rows();
        let max_visible_lines = ((terminal_rows as f64 * 0.3).floor() as usize).max(5);

        let is_empty_buffer = self.state.lines().is_empty()
            || (self.state.lines().len() == 1 && self.state.lines()[0].is_empty());

        let (total_visual_lines, visible_lines): (usize, Vec<LayoutLine>) = if is_empty_buffer {
            self.layout_cache
                .wrapped_line_cache
                .truncate(self.state.lines().len());
            let cursor_line_index = 0usize;
            if cursor_line_index < self.scroll_offset {
                self.scroll_offset = cursor_line_index;
            } else if cursor_line_index >= self.scroll_offset + max_visible_lines {
                self.scroll_offset = cursor_line_index - max_visible_lines + 1;
            }
            let max_scroll_offset = 1usize.saturating_sub(max_visible_lines);
            self.scroll_offset = self.scroll_offset.min(max_scroll_offset);
            let end = (self.scroll_offset + max_visible_lines).min(1);
            let visible = if self.scroll_offset < end {
                vec![LayoutLine {
                    text: String::new(),
                    has_cursor: true,
                    cursor_pos: Some(0),
                    logical_line: 0,
                    start_index: 0,
                }]
            } else {
                Vec::new()
            };
            (1, visible)
        } else {
            self.ensure_visual_line_index(layout_width);
            let total_visual_lines = *self
                .layout_cache
                .visual_line_prefix_sums
                .last()
                .unwrap_or(&0);
            let cursor_line_index = self.cursor_visual_line_index(layout_width);

            if cursor_line_index < self.scroll_offset {
                self.scroll_offset = cursor_line_index;
            } else if cursor_line_index >= self.scroll_offset + max_visible_lines {
                self.scroll_offset = cursor_line_index - max_visible_lines + 1;
            }

            let max_scroll_offset = total_visual_lines.saturating_sub(max_visible_lines);
            self.scroll_offset = self.scroll_offset.min(max_scroll_offset);

            let end = (self.scroll_offset + max_visible_lines).min(total_visual_lines);
            let visible = self.layout_window(layout_width, self.scroll_offset, end);
            (total_visual_lines, visible)
        };
        self.rendered_visible_line_count = visible_lines.len();

        let mut result: Vec<String> = Vec::new();
        let left_padding = " ".repeat(padding_x);
        let right_padding = left_padding.clone();

        result.push(self.render_top_border(width, self.scroll_offset));

        let emit_cursor_marker = self.focused;
        let draw_fake_cursor = !self.tui.show_hardware_cursor();

        let mut mention_ranges_by_line: BTreeMap<usize, Vec<MentionRange>> = BTreeMap::new();
        let mention_style = self.theme.mention.clone();

        let keyword_highlight = self.theme.keyword_highlight.clone();
        // PERF-DIVERGENCE(senpi editor.ts): upstream joins `self.state.lines()` every frame to
        // compare against `keyword_cache_text` and re-projects `keywordRangesByLine` in O(N*K)
        // even on cache hits. We key the pre-projected per-line keyword map by
        // `(text_revision, keyword_finder)` so unchanged frames do O(1) cache lookup with zero
        // allocations.
        let has_keyword_highlight = if let Some(highlight) = keyword_highlight.as_ref() {
            let cache_hit = self.keyword_cache_revision == Some(self.state.revision())
                && self
                    .keyword_cache_finder
                    .as_ref()
                    .is_some_and(|cached| Rc::ptr_eq(cached, &highlight.find));
            if !cache_hit {
                let joined = self.state.lines().join("\n");
                let runs = (highlight.find)(&joined);
                self.keyword_cache_by_line = keyword_ranges_by_line(self.state.lines(), &runs);
                self.keyword_cache_revision = Some(self.state.revision());
                self.keyword_cache_finder = Some(highlight.find.clone());
            }
            true
        } else {
            false
        };

        for layout_line in &visible_lines {
            let mut line_visible_width = visible_width(&layout_line.text);
            let mut cursor_in_padding = false;

            let mention_ranges: Vec<MentionRange> = if mention_style.is_none() {
                Vec::new()
            } else {
                match mention_ranges_by_line.get(&layout_line.logical_line) {
                    Some(ranges) => ranges.clone(),
                    None => {
                        let logical_line = self
                            .state
                            .lines()
                            .get(layout_line.logical_line)
                            .map_or("", String::as_str);
                        let ranges: Vec<MentionRange> = match &self.autocomplete_provider {
                            Some(provider) => provider.borrow().get_mention_ranges(logical_line),
                            None => Vec::new(),
                        };
                        mention_ranges_by_line.insert(layout_line.logical_line, ranges.clone());
                        ranges
                    }
                }
            };
            let mention_ranges: Vec<MentionRange> = mention_ranges
                .into_iter()
                .map(|range| MentionRange {
                    start: range.start.saturating_sub(layout_line.start_index),
                    end: range.end.saturating_sub(layout_line.start_index),
                })
                .collect();

            let cursor = match (layout_line.has_cursor, layout_line.cursor_pos) {
                (true, Some(cursor_pos)) => Some(EditorLineCursor {
                    pos: cursor_pos,
                    marker: if emit_cursor_marker {
                        CURSOR_MARKER.to_string()
                    } else {
                        String::new()
                    },
                    draw_fake_cursor,
                }),
                _ => None,
            };
            let mention_style_ref: Rc<dyn Fn(&str) -> String> = mention_style
                .clone()
                .unwrap_or_else(|| Rc::new(|text: &str| text.to_string()));
            let keyword_ranges: Vec<KeywordRange> = if has_keyword_highlight {
                self.keyword_cache_by_line
                    .get(&layout_line.logical_line)
                    .map(|ranges| {
                        ranges
                            .iter()
                            .map(|range| KeywordRange {
                                start: range.start.saturating_sub(layout_line.start_index),
                                end: range.end.saturating_sub(layout_line.start_index),
                                run_start: range.run_start - layout_line.start_index as isize,
                                run_length: range.run_length,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let rendered = render_editor_line(EditorLineRenderInput {
                keywords: &keyword_ranges,
                keyword_style: keyword_highlight
                    .as_ref()
                    .map(|highlight| highlight.style.as_ref()),
                text: &layout_line.text,
                mentions: &mention_ranges,
                mention_style: mention_style_ref.as_ref(),
                cursor,
            });
            let display_text = rendered.text;
            if rendered.cursor_appended {
                line_visible_width += 1;
                if line_visible_width > content_width && padding_x > 0 {
                    cursor_in_padding = true;
                }
            }

            let padding = " ".repeat(content_width.saturating_sub(line_visible_width));
            let line_right_padding = if cursor_in_padding {
                right_padding.get(1..).unwrap_or("").to_string()
            } else {
                right_padding.clone()
            };

            result.push(format!(
                "{left_padding}{display_text}{padding}{line_right_padding}"
            ));
        }

        let lines_below =
            total_visual_lines.saturating_sub(self.scroll_offset + visible_lines.len());
        result.push(self.render_bottom_border(width, lines_below));

        self.rendered_autocomplete_height = 0;
        if self.autocomplete_state.is_some()
            && let Some(list) = self.autocomplete_list.as_mut()
        {
            let autocomplete_result = list.render(content_width);
            self.rendered_autocomplete_height = autocomplete_result.len();
            for line in autocomplete_result {
                let line_width = visible_width(&line);
                let line_padding = " ".repeat(content_width.saturating_sub(line_width));
                result.push(format!("{left_padding}{line}{line_padding}{right_padding}"));
            }
        }

        result
    }

    pub fn handle_editor_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseEventResult> {
        let autocomplete_start_row = self.rendered_visible_line_count + 2;
        if self.autocomplete_state.is_some() && self.autocomplete_list.is_some() {
            let event_y = event.y.max(0) as usize;
            if event_y >= autocomplete_start_row
                && event_y < autocomplete_start_row + self.rendered_autocomplete_height
            {
                let max_padding = (event.width.saturating_sub(1)) / 2;
                let padding_x = self.padding_x.min(max_padding);
                let content_width = event.width.saturating_sub(padding_x * 2).max(1);
                let adjusted = TuiMouseEvent {
                    x: event.x - padding_x as i64,
                    y: event.y - autocomplete_start_row as i64,
                    width: content_width,
                    height: self.rendered_autocomplete_height,
                    ..*event
                };
                let result = self
                    .autocomplete_list
                    .as_mut()
                    .and_then(|list| list.handle_mouse(&adjusted));
                self.drain_pending_autocomplete_select();
                return result.map(|mut result| {
                    result.focus = true;
                    result
                });
            }
        }

        if event.event_type != crate::tui::TuiMouseEventType::Click
            || event.button != crate::tui::TuiMouseButton::Left
        {
            return None;
        }
        if event.y <= 0 || event.y as usize > self.rendered_visible_line_count {
            return Some(TuiMouseEventResult {
                handled: true,
                focus: true,
                ..TuiMouseEventResult::default()
            });
        }

        let visual_lines = self.build_visual_line_map(self.last_width);
        let visual_line_index = self.scroll_offset + (event.y as usize) - 1;
        let Some(visual_line) = visual_lines.get(visual_line_index).copied() else {
            return Some(TuiMouseEventResult {
                handled: true,
                focus: true,
                ..TuiMouseEventResult::default()
            });
        };
        let logical_line = self
            .state
            .lines()
            .get(visual_line.logical_line)
            .cloned()
            .unwrap_or_default();
        let chunk_end = visual_line.start_col + visual_line.length;
        let chunk = logical_line
            .get(visual_line.start_col..chunk_end)
            .unwrap_or("")
            .to_string();
        let max_padding = (event.width.saturating_sub(1)) / 2;
        let padding_x = self.padding_x.min(max_padding);
        let target_column = (event.x - padding_x as i64).max(0) as usize;
        let mut visible_column = 0usize;
        let mut target_index = chunk.len();
        let mut last_grapheme_index = 0usize;
        for grapheme in self.segment(&chunk, SegmentMode::Grapheme) {
            let next_column = visible_column + visible_width(&grapheme.segment);
            last_grapheme_index = grapheme.index;
            if target_column < next_column {
                target_index = grapheme.index;
                break;
            }
            visible_column = next_column;
        }
        let is_last_segment = visual_line_index == visual_lines.len().saturating_sub(1)
            || visual_lines
                .get(visual_line_index + 1)
                .map(|next| next.logical_line != visual_line.logical_line)
                .unwrap_or(true);
        if !is_last_segment && target_index == chunk.len() && !chunk.is_empty() {
            target_index = last_grapheme_index;
        }

        self.state.cursor_line = visual_line.logical_line;
        self.set_cursor_col(visual_line.start_col + target_index);
        self.last_action = None;
        self.exit_history_browsing();
        if self.autocomplete_state.is_some() {
            self.update_autocomplete();
        }
        Some(TuiMouseEventResult {
            handled: true,
            focus: true,
            ..TuiMouseEventResult::default()
        })
    }

    #[cfg(test)]
    fn layout_text(&mut self, content_width: usize) -> Vec<LayoutLine> {
        let mut layout_lines: Vec<LayoutLine> = Vec::new();

        if self.state.lines().is_empty()
            || (self.state.lines().len() == 1 && self.state.lines()[0].is_empty())
        {
            self.layout_cache
                .wrapped_line_cache
                .truncate(self.state.lines().len());
            layout_lines.push(LayoutLine {
                text: String::new(),
                has_cursor: true,
                cursor_pos: Some(0),
                logical_line: 0,
                start_index: 0,
            });
            return layout_lines;
        }

        for i in 0..self.state.lines().len() {
            let line = self.state.lines().get(i).cloned().unwrap_or_default();
            let is_current_line = i == self.state.cursor_line;
            let wrapped_line = self.get_wrapped_line(i, content_width);

            if wrapped_line.width <= content_width {
                if is_current_line {
                    layout_lines.push(LayoutLine {
                        text: line,
                        has_cursor: true,
                        cursor_pos: Some(self.state.cursor_col),
                        logical_line: i,
                        start_index: 0,
                    });
                } else {
                    layout_lines.push(LayoutLine {
                        text: line,
                        has_cursor: false,
                        cursor_pos: None,
                        logical_line: i,
                        start_index: 0,
                    });
                }
            } else {
                let chunks = wrapped_line.chunks;
                for (chunk_index, chunk) in chunks.iter().enumerate() {
                    let cursor_pos = self.state.cursor_col;
                    let is_last_chunk = chunk_index == chunks.len().saturating_sub(1);

                    let mut has_cursor_in_chunk = false;
                    let mut adjusted_cursor_pos = 0usize;

                    if is_current_line {
                        if is_last_chunk {
                            has_cursor_in_chunk = cursor_pos >= chunk.start_index;
                            adjusted_cursor_pos = cursor_pos.saturating_sub(chunk.start_index);
                        } else {
                            has_cursor_in_chunk =
                                cursor_pos >= chunk.start_index && cursor_pos < chunk.end_index;
                            if has_cursor_in_chunk {
                                adjusted_cursor_pos = cursor_pos - chunk.start_index;
                                if adjusted_cursor_pos > chunk.text.len() {
                                    adjusted_cursor_pos = chunk.text.len();
                                }
                            }
                        }
                    }

                    if has_cursor_in_chunk {
                        layout_lines.push(LayoutLine {
                            text: chunk.text.clone(),
                            has_cursor: true,
                            cursor_pos: Some(adjusted_cursor_pos),
                            logical_line: i,
                            start_index: chunk.start_index,
                        });
                    } else {
                        layout_lines.push(LayoutLine {
                            text: chunk.text.clone(),
                            has_cursor: false,
                            cursor_pos: None,
                            logical_line: i,
                            start_index: chunk.start_index,
                        });
                    }
                }
            }
        }

        self.layout_cache
            .wrapped_line_cache
            .truncate(self.state.lines().len());
        layout_lines
    }

    pub fn get_text(&self) -> String {
        self.state.lines().join("\n")
    }

    /// Get text with paste markers expanded to their actual content.
    pub fn get_expanded_text(&self) -> String {
        self.paste_markers.expand(&self.state.lines().join("\n"))
    }

    pub fn get_lines(&self) -> Vec<String> {
        self.state.lines().to_vec()
    }

    pub fn get_cursor(&self) -> (usize, usize) {
        (self.state.cursor_line, self.state.cursor_col)
    }

    pub fn set_text(&mut self, text: &str) {
        self.cancel_autocomplete();
        self.last_action = None;
        self.exit_history_browsing();
        let normalized = normalize_text(text);
        let previous_text = self.get_text();
        if previous_text != normalized {
            self.push_undo_snapshot();
        }
        self.paste_markers.prune(&normalized, Some(&previous_text));
        let previous_image_order = self.image_markers.ids(&previous_text);
        self.image_markers.prune(&normalized, Some(&previous_text));
        self.set_text_internal(&normalized, CursorPlacement::End);
        let canonicalization = self.image_markers.canonicalize(&normalized);
        self.apply_canonicalized_text(&canonicalization);
        let image_order = canonicalization.order;
        if previous_image_order.len() != image_order.len()
            || previous_image_order
                .iter()
                .zip(image_order.iter())
                .any(|(left, right)| left != right)
        {
            self.notify_image_markers_changed_order(&image_order);
        }
    }

    /// Snapshot the large-paste registry so it can be transferred to another editor instance.
    pub fn get_paste_state(&self) -> EditorPasteState {
        self.paste_markers.snapshot()
    }

    /// Install a paste registry snapshot taken from another editor instance.
    pub fn set_paste_state(&mut self, state: &EditorPasteState) {
        let text = self.get_text();
        self.paste_markers.install(state, &text);
        self.mark_markers_mutated();
    }

    /// Snapshot the image-marker registry (ids only, never image payloads).
    pub fn get_image_marker_state(&self) -> EditorImageState {
        self.image_markers.snapshot()
    }

    /// Install an image-marker registry snapshot taken from another editor instance.
    pub fn set_image_marker_state(&mut self, state: &EditorImageState) {
        let text = self.get_text();
        self.image_markers.install(state, &text);
        self.mark_markers_mutated();
    }

    /// Insert the next canonical `[Image #N]` marker at the cursor and return its id.
    pub fn insert_image_marker(&mut self) -> u64 {
        self.cancel_autocomplete();
        self.push_undo_snapshot();
        self.last_action = None;
        self.exit_history_browsing();
        let marker = self.image_markers.add();
        self.insert_text_at_cursor_internal(&marker);
        let canonicalization = self.image_markers.canonicalize(&self.get_text());
        self.apply_canonicalized_text(&canonicalization);
        let insertion_id = image_marker_id(&marker).unwrap_or(0);
        let final_id = match canonicalization
            .order
            .iter()
            .position(|id| *id == insertion_id)
        {
            Some(index) => index as u64 + 1,
            None => insertion_id,
        };
        self.notify_image_markers_changed_order(&canonicalization.order);
        final_id
    }

    fn apply_canonicalized_text(&mut self, canonicalization: &ImageMarkerCanonicalization) {
        if canonicalization.text == self.get_text() {
            return;
        }
        let old_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();
        let cursor_col = self.state.cursor_col;
        let mut renumbered: BTreeMap<u64, u64> = BTreeMap::new();
        for (index, id) in canonicalization.order.iter().enumerate() {
            renumbered.insert(*id, index as u64 + 1);
        }
        let mut delta: i64 = 0;
        for captures in IMAGE_MARKER_REGEX.captures_iter(&old_line) {
            let whole = captures.get(0).expect("group 0");
            let end = whole.end();
            if end > cursor_col {
                break;
            }
            let id = captures
                .get(1)
                .and_then(|m| m.as_str().parse::<u64>().ok())
                .unwrap_or(0);
            let Some(new_id) = renumbered.get(&id) else {
                continue;
            };
            delta += format_image_marker(*new_id).len() as i64 - whole.as_str().len() as i64;
        }
        self.set_lines(split_lines(&canonicalization.text));
        let new_col = (cursor_col as i64 + delta).max(0) as usize;
        self.set_cursor_col(new_col);
    }

    /// Insert text at the current cursor position. Atomic for undo.
    pub fn insert_text_at_cursor(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.cancel_autocomplete();
        self.push_undo_snapshot();
        self.last_action = None;
        self.exit_history_browsing();
        self.insert_text_at_cursor_internal(text);
    }

    fn insert_text_at_cursor_internal(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }

        let normalized = normalize_text(text);
        let inserted_lines = split_lines(&normalized);

        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();
        let before_cursor = current_line
            .get(..self.state.cursor_col.min(current_line.len()))
            .unwrap_or("")
            .to_string();
        let after_cursor = current_line
            .get(self.state.cursor_col.min(current_line.len())..)
            .unwrap_or("")
            .to_string();

        if inserted_lines.len() == 1 {
            self.set_line(
                self.state.cursor_line,
                format!("{before_cursor}{normalized}{after_cursor}"),
            );
            self.set_cursor_col(self.state.cursor_col + normalized.len());
        } else {
            let mut lines: Vec<String> = Vec::new();
            lines.extend(self.state.lines()[..self.state.cursor_line].iter().cloned());
            lines.push(format!("{before_cursor}{}", inserted_lines[0]));
            lines.extend(
                inserted_lines[1..inserted_lines.len().saturating_sub(1)]
                    .iter()
                    .cloned(),
            );
            lines.push(format!(
                "{}{after_cursor}",
                inserted_lines[inserted_lines.len() - 1]
            ));
            lines.extend(
                self.state.lines()[self.state.cursor_line + 1..]
                    .iter()
                    .cloned(),
            );

            self.set_lines(lines);
            self.state.cursor_line += inserted_lines.len() - 1;
            let last_len = inserted_lines.last().map(String::len).unwrap_or(0);
            self.set_cursor_col(last_len);
        }

        self.notify_change();
    }

    fn insert_character(&mut self, character: &str, skip_undo_coalescing: bool) {
        self.exit_history_browsing();

        if !skip_undo_coalescing {
            if is_whitespace_char(character) || self.last_action != Some(LastAction::TypeWord) {
                self.push_undo_snapshot();
            }
            self.last_action = Some(LastAction::TypeWord);
        }

        let line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();

        let cursor_col = self.state.cursor_col.min(line.len());
        let before = line.get(..cursor_col).unwrap_or("").to_string();
        let after = line.get(cursor_col..).unwrap_or("").to_string();

        self.set_line(
            self.state.cursor_line,
            format!("{before}{character}{after}"),
        );
        self.set_cursor_col(self.state.cursor_col + character.len());

        self.notify_change();

        if self.autocomplete_state.is_none() {
            if character == "/" && self.is_at_start_of_message() {
                self.try_trigger_autocomplete(false);
            } else if self
                .autocomplete_trigger_characters
                .iter()
                .any(|trigger| trigger == character)
            {
                let current_line = self
                    .state
                    .lines()
                    .get(self.state.cursor_line)
                    .cloned()
                    .unwrap_or_default();
                let text_before_cursor = current_line
                    .get(..self.state.cursor_col.min(current_line.len()))
                    .unwrap_or("")
                    .to_string();
                if self
                    .autocomplete_trigger_pattern
                    .is_match(&text_before_cursor)
                {
                    self.try_trigger_autocomplete(false);
                }
            } else if character
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
                || is_cjk_break(character)
            {
                let current_line = self
                    .state
                    .lines()
                    .get(self.state.cursor_line)
                    .cloned()
                    .unwrap_or_default();
                let text_before_cursor = current_line
                    .get(..self.state.cursor_col.min(current_line.len()))
                    .unwrap_or("")
                    .to_string();
                if self.is_in_slash_command_context(&text_before_cursor)
                    || self
                        .autocomplete_trigger_pattern
                        .is_match(&text_before_cursor)
                {
                    self.try_trigger_autocomplete(false);
                }
            }
        } else {
            self.update_autocomplete();
        }
    }

    fn handle_paste(&mut self, pasted_text: &str) {
        self.cancel_autocomplete();
        self.exit_history_browsing();
        self.last_action = None;

        self.push_undo_snapshot();

        let decoded_text = decode_bracketed_paste_ctrl_sequences(pasted_text);
        let clean_text = normalize_text(&decoded_text);

        let mut filtered_text: String = clean_text
            .chars()
            .filter(|ch| *ch == '\n' || (*ch as u32) >= 32)
            .collect();

        if filtered_text.starts_with('/')
            || filtered_text.starts_with('~')
            || filtered_text.starts_with('.')
        {
            let current_line = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default();
            let char_before_cursor = if self.state.cursor_col > 0 {
                current_line
                    .chars()
                    .nth(self.state.cursor_col - 1)
                    .map(|ch| ch.to_string())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if !char_before_cursor.is_empty()
                && char_before_cursor
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                filtered_text = format!(" {filtered_text}");
            }
        }

        let pasted_lines = split_lines(&filtered_text);
        let total_chars = filtered_text.chars().count();

        if pasted_lines.len() > 10 || total_chars > 1000 {
            let marker = self.paste_markers.add(
                &filtered_text,
                pasted_lines.len() as u64,
                total_chars as u64,
            );
            self.insert_text_at_cursor_internal(&marker);
            return;
        }

        self.insert_text_at_cursor_internal(&filtered_text);
    }

    fn add_new_line(&mut self) {
        self.cancel_autocomplete();
        self.exit_history_browsing();
        self.last_action = None;

        self.push_undo_snapshot();

        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();

        let cursor_col = self.state.cursor_col.min(current_line.len());
        let before = current_line.get(..cursor_col).unwrap_or("").to_string();
        let after = current_line.get(cursor_col..).unwrap_or("").to_string();

        self.set_line(self.state.cursor_line, before);
        self.insert_line(self.state.cursor_line + 1, after);

        self.state.cursor_line += 1;
        self.set_cursor_col(0);

        self.notify_change();
    }

    fn should_submit_on_backslash_enter(&self, data: &str) -> bool {
        if self.disable_submit {
            return false;
        }
        if !matches_key(data, "enter") {
            return false;
        }
        let submit_keys = get_keybindings().get_keys("tui.input.submit");
        let has_shift_enter = submit_keys
            .iter()
            .any(|key| key == "shift+enter" || key == "shift+return");
        if !has_shift_enter {
            return false;
        }

        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();
        self.state.cursor_col > 0
            && current_line
                .chars()
                .nth(self.state.cursor_col - 1)
                .is_some_and(|ch| ch == '\\')
    }

    fn submit_value(&mut self) {
        self.cancel_autocomplete();
        let result = self
            .paste_markers
            .expand(&self.state.lines().join("\n"))
            .trim()
            .to_string();

        self.replace_state(EditorState::default());
        self.paste_markers.clear();
        self.image_markers.clear();
        self.exit_history_browsing();
        self.scroll_offset = 0;
        self.undo_stack.clear();
        self.last_action = None;

        self.notify_change();
        if let Some(callback) = self.on_submit.as_mut() {
            callback(&result);
        }
    }

    fn handle_backspace(&mut self) {
        self.exit_history_browsing();
        self.last_action = None;

        if self.state.cursor_col > 0 {
            self.push_undo_snapshot();

            let mut line = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default();
            let cursor_col = self.state.cursor_col.min(line.len());
            let before_cursor = line.get(..cursor_col).unwrap_or("").to_string();

            let segments = self.segment(&before_cursor, SegmentMode::Grapheme);
            let last_grapheme = segments.last().cloned();
            let grapheme_length = last_grapheme
                .as_ref()
                .map(|segment| segment.segment.len())
                .unwrap_or(1);
            let last_segment_text = last_grapheme
                .as_ref()
                .map(|segment| segment.segment.clone())
                .unwrap_or_default();
            if self.remove_marker_segment(&last_segment_text) {
                self.set_cursor_col(self.state.cursor_col.saturating_sub(grapheme_length));
            } else {
                line = self
                    .state
                    .lines()
                    .get(self.state.cursor_line)
                    .cloned()
                    .unwrap_or_default();
                let before = line
                    .get(..self.state.cursor_col.saturating_sub(grapheme_length))
                    .unwrap_or("")
                    .to_string();
                let after = line
                    .get(self.state.cursor_col.min(line.len())..)
                    .unwrap_or("")
                    .to_string();
                self.set_line(self.state.cursor_line, format!("{before}{after}"));
                self.set_cursor_col(self.state.cursor_col.saturating_sub(grapheme_length));
            }
        } else if self.state.cursor_line > 0 {
            self.push_undo_snapshot();

            let current_line = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default();
            let previous_line = self
                .state
                .lines()
                .get(self.state.cursor_line - 1)
                .cloned()
                .unwrap_or_default();

            self.set_line(
                self.state.cursor_line - 1,
                format!("{previous_line}{current_line}"),
            );
            self.remove_line(self.state.cursor_line);

            self.state.cursor_line -= 1;
            self.set_cursor_col(previous_line.len());
        }

        self.notify_change();

        if self.autocomplete_state.is_some() {
            self.update_autocomplete();
        } else {
            let current_line = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default();
            let text_before_cursor = current_line
                .get(..self.state.cursor_col.min(current_line.len()))
                .unwrap_or("")
                .to_string();
            if self.is_in_slash_command_context(&text_before_cursor)
                || self
                    .autocomplete_trigger_pattern
                    .is_match(&text_before_cursor)
            {
                self.try_trigger_autocomplete(false);
            }
        }
    }

    /// Set cursor column and clear preferredVisualCol.
    fn set_cursor_col(&mut self, col: usize) {
        self.state.cursor_col = col;
        self.preferred_visual_col = None;
        self.snapped_from_cursor_col = None;
    }

    fn move_to_visual_line(
        &mut self,
        visual_lines: &[VisualLine],
        current_visual_line: usize,
        target_visual_line: usize,
    ) {
        let Some(current_vl) = visual_lines.get(current_visual_line).copied() else {
            return;
        };
        let Some(target_vl) = visual_lines.get(target_visual_line).copied() else {
            return;
        };

        let current_visual_col = match self.snapped_from_cursor_col {
            Some(snapped) => {
                let vl_index = find_visual_line_at(visual_lines, current_vl.logical_line, snapped);
                snapped.saturating_sub(visual_lines[vl_index].start_col)
            }
            None => self.state.cursor_col.saturating_sub(current_vl.start_col),
        };

        let is_last_source_segment = current_visual_line == visual_lines.len().saturating_sub(1)
            || visual_lines
                .get(current_visual_line + 1)
                .map(|next| next.logical_line != current_vl.logical_line)
                .unwrap_or(true);
        let source_max_visual_col = if is_last_source_segment {
            current_vl.length
        } else {
            current_vl.length.saturating_sub(1)
        };

        let is_last_target_segment = target_visual_line == visual_lines.len().saturating_sub(1)
            || visual_lines
                .get(target_visual_line + 1)
                .map(|next| next.logical_line != target_vl.logical_line)
                .unwrap_or(true);
        let target_max_visual_col = if is_last_target_segment {
            target_vl.length
        } else {
            target_vl.length.saturating_sub(1)
        };

        let move_to_visual_col = self.compute_vertical_move_column(
            current_visual_col,
            source_max_visual_col,
            target_max_visual_col,
        );

        self.state.cursor_line = target_vl.logical_line;
        let target_col = target_vl.start_col + move_to_visual_col;
        let logical_line = self
            .state
            .lines()
            .get(target_vl.logical_line)
            .cloned()
            .unwrap_or_default();
        self.state.cursor_col = target_col.min(logical_line.len());

        // PERF-DIVERGENCE(senpi editor.ts): printable ASCII lines without marker prefixes have
        // exclusively 1-byte graphemes, so the multi-byte/atomic-marker snap loop cannot match.
        if !contains_marker_prefix(&logical_line) && is_printable_ascii_text(&logical_line) {
            self.snapped_from_cursor_col = None;
            return;
        }

        let segments = self.segment(&logical_line, SegmentMode::Grapheme);
        for segment in segments {
            if segment.index > self.state.cursor_col {
                break;
            }
            if segment.segment.len() <= 1 {
                continue;
            }
            if self.state.cursor_col < segment.index + segment.segment.len() {
                let is_continuation = segment.index < target_vl.start_col;
                let is_moving_down = target_visual_line > current_visual_line;

                if is_continuation && is_moving_down {
                    let seg_end = segment.index + segment.segment.len();
                    let mut next = target_visual_line + 1;
                    while next < visual_lines.len()
                        && visual_lines[next].logical_line == target_vl.logical_line
                        && visual_lines[next].start_col < seg_end
                    {
                        next += 1;
                    }
                    if next < visual_lines.len() {
                        self.move_to_visual_line(visual_lines, current_visual_line, next);
                        return;
                    }
                }

                self.snapped_from_cursor_col = Some(self.state.cursor_col);
                self.state.cursor_col = segment.index;
                return;
            }
        }

        self.snapped_from_cursor_col = None;
    }

    fn compute_vertical_move_column(
        &mut self,
        current_visual_col: usize,
        source_max_visual_col: usize,
        target_max_visual_col: usize,
    ) -> usize {
        let has_preferred = self.preferred_visual_col.is_some();
        let cursor_in_middle = current_visual_col < source_max_visual_col;
        let target_too_short = target_max_visual_col < current_visual_col;

        if !has_preferred || cursor_in_middle {
            if target_too_short {
                self.preferred_visual_col = Some(current_visual_col);
                return target_max_visual_col;
            }

            self.preferred_visual_col = None;
            return current_visual_col;
        }

        let preferred = self.preferred_visual_col.unwrap_or(0);
        let target_cant_fit_preferred = target_max_visual_col < preferred;
        if target_too_short || target_cant_fit_preferred {
            return target_max_visual_col;
        }

        self.preferred_visual_col = None;
        preferred
    }

    fn move_to_line_start(&mut self) {
        self.last_action = None;
        self.set_cursor_col(0);
    }

    fn move_to_line_end(&mut self) {
        self.last_action = None;
        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();
        self.set_cursor_col(current_line.len());
    }

    fn delete_to_start_of_line(&mut self) {
        self.exit_history_browsing();

        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();

        if self.state.cursor_col > 0 {
            self.push_undo_snapshot();

            let deleted_text = current_line
                .get(..self.state.cursor_col.min(current_line.len()))
                .unwrap_or("")
                .to_string();
            let accumulate = self.last_action == Some(LastAction::Kill);
            self.kill_ring.push(&deleted_text, true, accumulate);
            self.last_action = Some(LastAction::Kill);

            self.set_line(
                self.state.cursor_line,
                current_line
                    .get(self.state.cursor_col.min(current_line.len())..)
                    .unwrap_or("")
                    .to_string(),
            );
            self.set_cursor_col(0);
        } else if self.state.cursor_line > 0 {
            self.push_undo_snapshot();

            let accumulate = self.last_action == Some(LastAction::Kill);
            self.kill_ring.push("\n", true, accumulate);
            self.last_action = Some(LastAction::Kill);

            let previous_line = self
                .state
                .lines()
                .get(self.state.cursor_line - 1)
                .cloned()
                .unwrap_or_default();
            self.set_line(
                self.state.cursor_line - 1,
                format!("{previous_line}{current_line}"),
            );
            self.remove_line(self.state.cursor_line);
            self.state.cursor_line -= 1;
            self.set_cursor_col(previous_line.len());
        }

        self.notify_change();
    }

    fn delete_to_end_of_line(&mut self) {
        self.exit_history_browsing();

        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();

        if self.state.cursor_col < current_line.len() {
            self.push_undo_snapshot();

            let deleted_text = current_line
                .get(self.state.cursor_col..)
                .unwrap_or("")
                .to_string();
            let accumulate = self.last_action == Some(LastAction::Kill);
            self.kill_ring.push(&deleted_text, false, accumulate);
            self.last_action = Some(LastAction::Kill);

            self.set_line(
                self.state.cursor_line,
                current_line
                    .get(..self.state.cursor_col)
                    .unwrap_or("")
                    .to_string(),
            );
        } else if self.state.cursor_line < self.state.lines().len().saturating_sub(1) {
            self.push_undo_snapshot();

            let accumulate = self.last_action == Some(LastAction::Kill);
            self.kill_ring.push("\n", false, accumulate);
            self.last_action = Some(LastAction::Kill);

            let next_line = self
                .state
                .lines()
                .get(self.state.cursor_line + 1)
                .cloned()
                .unwrap_or_default();
            self.set_line(self.state.cursor_line, format!("{current_line}{next_line}"));
            self.remove_line(self.state.cursor_line + 1);
        }

        self.notify_change();
    }

    fn delete_word_backwards(&mut self) {
        self.exit_history_browsing();

        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();

        if self.state.cursor_col == 0 {
            if self.state.cursor_line > 0 {
                self.push_undo_snapshot();

                let accumulate = self.last_action == Some(LastAction::Kill);
                self.kill_ring.push("\n", true, accumulate);
                self.last_action = Some(LastAction::Kill);

                let previous_line = self
                    .state
                    .lines()
                    .get(self.state.cursor_line - 1)
                    .cloned()
                    .unwrap_or_default();
                self.set_line(
                    self.state.cursor_line - 1,
                    format!("{previous_line}{current_line}"),
                );
                self.remove_line(self.state.cursor_line);
                self.state.cursor_line -= 1;
                self.set_cursor_col(previous_line.len());
            }
        } else {
            self.push_undo_snapshot();

            let was_kill = self.last_action == Some(LastAction::Kill);

            let old_cursor_col = self.state.cursor_col;
            self.move_word_backwards();
            let delete_from = self.state.cursor_col;
            self.set_cursor_col(old_cursor_col);

            let deleted_text = current_line
                .get(delete_from..self.state.cursor_col)
                .unwrap_or("")
                .to_string();
            self.kill_ring.push(&deleted_text, true, was_kill);
            self.last_action = Some(LastAction::Kill);

            let cursor_col = self.state.cursor_col;
            self.set_line(
                self.state.cursor_line,
                format!(
                    "{}{}",
                    current_line.get(..delete_from).unwrap_or(""),
                    current_line.get(cursor_col..).unwrap_or("")
                ),
            );
            self.set_cursor_col(delete_from);
        }

        self.notify_change();
    }

    fn delete_word_forward(&mut self) {
        self.exit_history_browsing();

        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();

        if self.state.cursor_col >= current_line.len() {
            if self.state.cursor_line < self.state.lines().len().saturating_sub(1) {
                self.push_undo_snapshot();

                let accumulate = self.last_action == Some(LastAction::Kill);
                self.kill_ring.push("\n", false, accumulate);
                self.last_action = Some(LastAction::Kill);

                let next_line = self
                    .state
                    .lines()
                    .get(self.state.cursor_line + 1)
                    .cloned()
                    .unwrap_or_default();
                self.set_line(self.state.cursor_line, format!("{current_line}{next_line}"));
                self.remove_line(self.state.cursor_line + 1);
            }
        } else {
            self.push_undo_snapshot();

            let was_kill = self.last_action == Some(LastAction::Kill);

            let old_cursor_col = self.state.cursor_col;
            self.move_word_forwards();
            let delete_to = self.state.cursor_col;
            self.set_cursor_col(old_cursor_col);

            let deleted_text = current_line
                .get(self.state.cursor_col..delete_to)
                .unwrap_or("")
                .to_string();
            self.kill_ring.push(&deleted_text, false, was_kill);
            self.last_action = Some(LastAction::Kill);

            let cursor_col = self.state.cursor_col;
            self.set_line(
                self.state.cursor_line,
                format!(
                    "{}{}",
                    current_line.get(..cursor_col).unwrap_or(""),
                    current_line.get(delete_to..).unwrap_or("")
                ),
            );
        }

        self.notify_change();
    }

    fn handle_forward_delete(&mut self) {
        self.exit_history_browsing();
        self.last_action = None;

        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();

        if self.state.cursor_col < current_line.len() {
            self.push_undo_snapshot();

            let after_cursor = current_line
                .get(self.state.cursor_col..)
                .unwrap_or("")
                .to_string();

            let segments = self.segment(&after_cursor, SegmentMode::Grapheme);
            let first_segment = segments.first().cloned();
            let first_segment_text = first_segment
                .as_ref()
                .map(|segment| segment.segment.clone())
                .unwrap_or_default();
            if self.remove_marker_segment(&first_segment_text) {
                self.notify_change();
                return;
            }
            let grapheme_length = first_segment
                .as_ref()
                .map(|segment| segment.segment.len())
                .unwrap_or(1);

            let before = current_line
                .get(..self.state.cursor_col)
                .unwrap_or("")
                .to_string();
            let after = current_line
                .get((self.state.cursor_col + grapheme_length).min(current_line.len())..)
                .unwrap_or("")
                .to_string();
            self.set_line(self.state.cursor_line, format!("{before}{after}"));
        } else if self.state.cursor_line < self.state.lines().len().saturating_sub(1) {
            self.push_undo_snapshot();

            let next_line = self
                .state
                .lines()
                .get(self.state.cursor_line + 1)
                .cloned()
                .unwrap_or_default();
            self.set_line(self.state.cursor_line, format!("{current_line}{next_line}"));
            self.remove_line(self.state.cursor_line + 1);
        }

        self.notify_change();

        if self.autocomplete_state.is_some() {
            self.update_autocomplete();
        } else {
            let current_line = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default();
            let text_before_cursor = current_line
                .get(..self.state.cursor_col.min(current_line.len()))
                .unwrap_or("")
                .to_string();
            if self.is_in_slash_command_context(&text_before_cursor)
                || self
                    .autocomplete_trigger_pattern
                    .is_match(&text_before_cursor)
            {
                self.try_trigger_autocomplete(false);
            }
        }
    }

    /// Build a mapping from visual lines to logical positions.
    fn build_visual_line_map(&mut self, width: usize) -> Vec<VisualLine> {
        let num_lines = self.state.lines().len();
        let mut visual_lines: Vec<VisualLine> = Vec::with_capacity(num_lines);
        for i in 0..num_lines {
            visual_lines.extend(self.visual_lines_for_logical_line(i, width));
        }
        visual_lines
    }

    fn find_current_visual_line(&self, visual_lines: &[VisualLine]) -> usize {
        find_visual_line_at(visual_lines, self.state.cursor_line, self.state.cursor_col)
    }

    fn move_cursor(&mut self, delta_line: i64, delta_col: i64) {
        self.last_action = None;

        // PERF-DIVERGENCE(senpi editor.ts): upstream unconditionally calls
        // `buildVisualLineMap(this.lastWidth)` over all N logical lines on every cursor key
        // (including Left/Right where `delta_line == 0`). We skip visual-line construction when
        // `delta_line == 0` (resolving only `cursor_line` in the end-of-buffer edge case) and for
        // `delta_line != 0` build a small local window of only the 1–2 adjacent logical lines.
        if delta_line != 0 {
            let width = self.last_width;
            let cursor_logical = self.state.cursor_line;
            let cur_vls = self.visual_lines_for_logical_line(cursor_logical, width);
            let local_cur_idx =
                find_visual_line_at(&cur_vls, cursor_logical, self.state.cursor_col);

            if delta_line > 0 {
                let steps = delta_line as usize;
                let mut local_vls = cur_vls;
                let local_target = local_cur_idx + steps;
                let mut next_logical = cursor_logical + 1;
                while local_vls.len() <= local_target && next_logical < self.state.lines().len() {
                    let next_vls = self.visual_lines_for_logical_line(next_logical, width);
                    local_vls.extend(next_vls);
                    next_logical += 1;
                }
                // Append one extra logical line if available so `move_to_visual_line` can check
                // `is_last_target_segment` and skip past multi-byte continuation wraps cleanly.
                if next_logical < self.state.lines().len() {
                    let extra_vls = self.visual_lines_for_logical_line(next_logical, width);
                    local_vls.extend(extra_vls);
                }
                if local_target < local_vls.len() {
                    self.move_to_visual_line(&local_vls, local_cur_idx, local_target);
                }
            } else {
                let steps = (-delta_line) as usize;
                if steps <= local_cur_idx {
                    let local_target = local_cur_idx - steps;
                    self.move_to_visual_line(&cur_vls, local_cur_idx, local_target);
                } else {
                    let needed = steps - local_cur_idx;
                    let mut above_groups: Vec<Vec<VisualLine>> = Vec::new();
                    let mut collected = 0usize;
                    let mut prev_logical = cursor_logical;
                    while collected < needed && prev_logical > 0 {
                        prev_logical -= 1;
                        let prev_vls = self.visual_lines_for_logical_line(prev_logical, width);
                        collected += prev_vls.len();
                        above_groups.push(prev_vls);
                    }
                    let mut local_vls = Vec::with_capacity(collected + cur_vls.len());
                    for group in above_groups.into_iter().rev() {
                        local_vls.extend(group);
                    }
                    local_vls.extend(cur_vls);
                    let local_cur = collected + local_cur_idx;
                    if steps <= local_cur {
                        let local_target = local_cur - steps;
                        self.move_to_visual_line(&local_vls, local_cur, local_target);
                    }
                }
            }
        }

        if delta_col != 0 {
            let current_line = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default();

            if delta_col > 0 {
                if self.state.cursor_col < current_line.len() {
                    let step = if !contains_marker_prefix(&current_line)
                        && is_printable_ascii_text(&current_line)
                    {
                        1
                    } else {
                        let after_cursor = current_line
                            .get(self.state.cursor_col..)
                            .unwrap_or("")
                            .to_string();
                        let segments = self.segment(&after_cursor, SegmentMode::Grapheme);
                        segments
                            .first()
                            .map(|segment| segment.segment.len())
                            .unwrap_or(1)
                    };
                    self.set_cursor_col(self.state.cursor_col + step);
                } else if self.state.cursor_line < self.state.lines().len().saturating_sub(1) {
                    self.state.cursor_line += 1;
                    self.set_cursor_col(0);
                } else {
                    let cur_vls =
                        self.visual_lines_for_logical_line(self.state.cursor_line, self.last_width);
                    let idx = find_visual_line_at(
                        &cur_vls,
                        self.state.cursor_line,
                        self.state.cursor_col,
                    );
                    if let Some(current_vl) = cur_vls.get(idx) {
                        self.preferred_visual_col =
                            Some(self.state.cursor_col - current_vl.start_col);
                    }
                }
            } else if self.state.cursor_col > 0 {
                let step = if !contains_marker_prefix(&current_line)
                    && is_printable_ascii_text(&current_line)
                {
                    1
                } else {
                    let before_cursor = current_line
                        .get(..self.state.cursor_col)
                        .unwrap_or("")
                        .to_string();
                    let segments = self.segment(&before_cursor, SegmentMode::Grapheme);
                    segments
                        .last()
                        .map(|segment| segment.segment.len())
                        .unwrap_or(1)
                };
                self.set_cursor_col(self.state.cursor_col - step);
            } else if self.state.cursor_line > 0 {
                self.state.cursor_line -= 1;
                let prev_line = self
                    .state
                    .lines()
                    .get(self.state.cursor_line)
                    .cloned()
                    .unwrap_or_default();
                self.set_cursor_col(prev_line.len());
            }
        }

        if self.autocomplete_state.is_some() {
            self.update_autocomplete();
        }
    }

    /// Scroll by a page (direction: -1 for up, 1 for down).
    fn page_scroll(&mut self, direction: i64) {
        self.last_action = None;
        let terminal_rows = self.tui.terminal_rows();
        let page_size = ((terminal_rows as f64 * 0.3).floor() as usize).max(5);

        let visual_lines = self.build_visual_line_map(self.last_width);
        let current_visual_line = self.find_current_visual_line(&visual_lines);
        let target_visual_line = (current_visual_line as i64 + direction * page_size as i64)
            .clamp(0, visual_lines.len().saturating_sub(1) as i64)
            as usize;

        self.move_to_visual_line(&visual_lines, current_visual_line, target_visual_line);
    }

    fn move_word_backwards(&mut self) {
        self.last_action = None;
        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();

        if self.state.cursor_col == 0 {
            if self.state.cursor_line > 0 {
                self.state.cursor_line -= 1;
                let prev_line = self
                    .state
                    .lines()
                    .get(self.state.cursor_line)
                    .cloned()
                    .unwrap_or_default();
                self.set_cursor_col(prev_line.len());
            }
            return;
        }

        let cursor_col = self.state.cursor_col;
        let new_col = {
            let this: &Self = self;
            let segment_fn: &dyn Fn(&str) -> Vec<WordSegment<'_>> =
                &|text: &str| this.segment_word(text);
            let options = WordNavigationOptions {
                segment: Some(segment_fn),
                is_atomic_segment: Some(&is_atomic_marker),
            };
            find_word_backward(&current_line, cursor_col, &options)
        };
        self.set_cursor_col(new_col);
    }

    fn move_word_forwards(&mut self) {
        self.last_action = None;
        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();

        if self.state.cursor_col >= current_line.len() {
            if self.state.cursor_line < self.state.lines().len().saturating_sub(1) {
                self.state.cursor_line += 1;
                self.set_cursor_col(0);
            }
            return;
        }

        let cursor_col = self.state.cursor_col;
        let new_col = {
            let this: &Self = self;
            let segment_fn: &dyn Fn(&str) -> Vec<WordSegment<'_>> =
                &|text: &str| this.segment_word(text);
            let options = WordNavigationOptions {
                segment: Some(segment_fn),
                is_atomic_segment: Some(&is_atomic_marker),
            };
            find_word_forward(&current_line, cursor_col, &options)
        };
        self.set_cursor_col(new_col);
    }

    fn yank(&mut self) {
        if self.kill_ring.is_empty() {
            return;
        }

        self.push_undo_snapshot();

        let text = self.kill_ring.peek().unwrap_or("").to_string();
        self.insert_yanked_text(&text);

        self.last_action = Some(LastAction::Yank);
    }

    fn yank_pop(&mut self) {
        if self.last_action != Some(LastAction::Yank) || self.kill_ring.len() <= 1 {
            return;
        }

        self.push_undo_snapshot();

        self.delete_yanked_text();

        self.kill_ring.rotate();

        let text = self.kill_ring.peek().unwrap_or("").to_string();
        self.insert_yanked_text(&text);

        self.last_action = Some(LastAction::Yank);
    }

    fn insert_yanked_text(&mut self, text: &str) {
        self.exit_history_browsing();
        let lines = split_lines(text);

        if lines.len() == 1 {
            let current_line = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default();
            let cursor_col = self.state.cursor_col.min(current_line.len());
            let before = current_line.get(..cursor_col).unwrap_or("").to_string();
            let after = current_line.get(cursor_col..).unwrap_or("").to_string();
            self.set_line(self.state.cursor_line, format!("{before}{text}{after}"));
            self.set_cursor_col(self.state.cursor_col + text.len());
        } else {
            let current_line = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default();
            let cursor_col = self.state.cursor_col.min(current_line.len());
            let before = current_line.get(..cursor_col).unwrap_or("").to_string();
            let after = current_line.get(cursor_col..).unwrap_or("").to_string();

            self.set_line(self.state.cursor_line, format!("{before}{}", lines[0]));

            for (offset, line) in lines
                .iter()
                .enumerate()
                .take(lines.len().saturating_sub(1))
                .skip(1)
            {
                self.insert_line(self.state.cursor_line + offset, line.clone());
            }

            let last_line_index = self.state.cursor_line + lines.len() - 1;
            self.insert_line(
                last_line_index,
                format!("{}{after}", lines[lines.len() - 1]),
            );

            self.state.cursor_line = last_line_index;
            self.set_cursor_col(lines[lines.len() - 1].len());
        }

        self.notify_change();
    }

    fn delete_yanked_text(&mut self) {
        let Some(yanked_text) = self.kill_ring.peek().map(str::to_string) else {
            return;
        };

        let yank_lines = split_lines(&yanked_text);

        if yank_lines.len() == 1 {
            let current_line = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default();
            let delete_len = yanked_text.len();
            let before = current_line
                .get(..self.state.cursor_col.saturating_sub(delete_len))
                .unwrap_or("")
                .to_string();
            let after = current_line
                .get(self.state.cursor_col.min(current_line.len())..)
                .unwrap_or("")
                .to_string();
            self.set_line(self.state.cursor_line, format!("{before}{after}"));
            self.set_cursor_col(self.state.cursor_col.saturating_sub(delete_len));
        } else {
            let start_line = self.state.cursor_line.saturating_sub(yank_lines.len() - 1);
            let start_col = self
                .state
                .lines()
                .get(start_line)
                .map(String::len)
                .unwrap_or(0)
                .saturating_sub(yank_lines[0].len());

            let after_cursor = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default()
                .get(
                    self.state.cursor_col.min(
                        self.state
                            .lines()
                            .get(self.state.cursor_line)
                            .map(String::len)
                            .unwrap_or(0),
                    )..,
                )
                .unwrap_or("")
                .to_string();

            let before_yank = self
                .state
                .lines()
                .get(start_line)
                .cloned()
                .unwrap_or_default()
                .get(..start_col)
                .unwrap_or("")
                .to_string();

            self.splice_lines(
                start_line..start_line + yank_lines.len(),
                std::iter::once(format!("{before_yank}{after_cursor}")),
            );

            self.state.cursor_line = start_line;
            self.set_cursor_col(start_col);
        }

        self.notify_change();
    }

    fn push_undo_snapshot(&mut self) {
        let attachment_state = self
            .snapshot_attachment_state
            .as_ref()
            .and_then(|callback| callback());
        self.undo_stack.push(&EditorSnapshot {
            state: self.state.snapshot(),
            paste_state: self.paste_markers.snapshot(),
            image_state: self.image_markers.snapshot(),
            attachment_state,
        });
    }

    fn undo(&mut self) {
        self.exit_history_browsing();
        let Some(snapshot) = self.undo_stack.pop() else {
            return;
        };
        self.replace_state(snapshot.state.clone());
        self.paste_markers.restore(&snapshot.paste_state);
        self.image_markers.restore(&snapshot.image_state);
        if let Some(attachment_state) = &snapshot.attachment_state
            && let Some(callback) = self.restore_attachment_state.as_mut()
        {
            callback(attachment_state);
        }
        self.last_action = None;
        self.preferred_visual_col = None;
        self.notify_change();
        self.notify_image_markers_changed();
    }

    fn jump_to_char(&mut self, character: char, direction: JumpMode) {
        self.last_action = None;
        let is_forward = direction == JumpMode::Forward;
        // PERF-DIVERGENCE(senpi editor.ts): upstream reads the live lines array by reference; we borrow the lines instead of deep-cloning the whole buffer per jump. Search results are identical.
        let lines_len = self.state.lines().len();

        let mut line_idx = self.state.cursor_line as i64;
        let end = if is_forward { lines_len as i64 } else { -1 };
        let step = if is_forward { 1 } else { -1 };

        while line_idx != end {
            let line = self
                .state
                .lines()
                .get(line_idx as usize)
                .map_or("", String::as_str);
            let is_current_line = line_idx as usize == self.state.cursor_line;

            let search_from = if is_current_line {
                if is_forward {
                    Some(self.state.cursor_col + 1)
                } else {
                    Some(self.state.cursor_col.saturating_sub(1))
                }
            } else {
                None
            };

            let idx = if is_forward {
                search_from.map_or_else(
                    || line.find(character),
                    |from| {
                        if from <= line.len() {
                            line[from..].find(character).map(|index| index + from)
                        } else {
                            None
                        }
                    },
                )
            } else {
                search_from.map_or_else(
                    || line.rfind(character),
                    |from| {
                        let limit = from.min(line.len());
                        line[..limit].rfind(character)
                    },
                )
            };

            if let Some(index) = idx {
                self.state.cursor_line = line_idx as usize;
                self.set_cursor_col(index);
                return;
            }
            line_idx += step;
        }
    }

    fn is_slash_menu_allowed(&self) -> bool {
        self.state.cursor_line == 0
    }

    fn is_at_start_of_message(&self) -> bool {
        if !self.is_slash_menu_allowed() {
            return false;
        }
        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();
        let before_cursor = current_line
            .get(..self.state.cursor_col.min(current_line.len()))
            .unwrap_or("")
            .to_string();
        let trimmed = before_cursor.trim();
        trimmed.is_empty() || trimmed == "/"
    }

    fn is_in_slash_command_context(&self, text_before_cursor: &str) -> bool {
        self.is_slash_menu_allowed() && text_before_cursor.trim_start().starts_with('/')
    }

    fn get_best_autocomplete_match_index(
        items: &[AutocompleteItem],
        prefix: &str,
    ) -> Option<usize> {
        if prefix.is_empty() {
            return None;
        }

        let mut first_prefix_index: Option<usize> = None;

        for (i, item) in items.iter().enumerate() {
            if item.value == prefix {
                return Some(i);
            }
            if first_prefix_index.is_none() && item.value.starts_with(prefix) {
                first_prefix_index = Some(i);
            }
        }

        first_prefix_index
    }

    fn create_autocomplete_list(&mut self, prefix: &str, items: &[AutocompleteItem]) -> SelectList {
        let layout = if prefix.starts_with('/') {
            SelectListLayoutOptions {
                min_primary_column_width: Some(SLASH_COMMAND_MIN_PRIMARY_COLUMN_WIDTH),
                max_primary_column_width: Some(SLASH_COMMAND_MAX_PRIMARY_COLUMN_WIDTH),
                truncate_primary: None,
            }
        } else {
            SelectListLayoutOptions::default()
        };
        let select_items: Vec<SelectItem> = items
            .iter()
            .map(|item| SelectItem {
                value: item.value.clone(),
                label: item.label.clone(),
                description: item.description.clone(),
            })
            .collect();
        let theme = SelectListTheme {
            selected_prefix: self.theme.select_list.selected_prefix.clone(),
            selected_text: self.theme.select_list.selected_text.clone(),
            description: self.theme.select_list.description.clone(),
            scroll_info: self.theme.select_list.scroll_info.clone(),
            no_match: self.theme.select_list.no_match.clone(),
            render_row: self.theme.select_list.render_row.clone(),
        };
        let mut list = SelectList::new(select_items, self.autocomplete_max_visible, theme, layout);
        let pending = self.pending_autocomplete_select.clone();
        list.on_select = Some(Box::new(move |selected: &SelectItem| {
            *pending.borrow_mut() = Some(selected.clone());
        }));
        list
    }

    fn drain_pending_autocomplete_select(&mut self) {
        let selected = self.pending_autocomplete_select.borrow_mut().take();
        let Some(selected) = selected else {
            return;
        };
        let Some(provider) = self.autocomplete_provider.clone() else {
            return;
        };
        self.push_undo_snapshot();
        self.last_action = None;
        let item = AutocompleteItem {
            value: selected.value.clone(),
            label: selected.label.clone(),
            description: selected.description.clone(),
        };
        let result = provider.borrow().apply_completion(
            self.state.lines(),
            self.state.cursor_line,
            self.state.cursor_col,
            &item,
            &self.autocomplete_prefix,
        );
        self.set_lines(result.lines);
        self.state.cursor_line = result.cursor_line;
        self.set_cursor_col(result.cursor_col);
        self.cancel_autocomplete();
        self.notify_change();
    }

    fn try_trigger_autocomplete(&mut self, explicit_tab: bool) {
        self.request_autocomplete(false, explicit_tab);
    }

    fn handle_tab_completion(&mut self) {
        if self.autocomplete_provider.is_none() {
            return;
        }

        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .cloned()
            .unwrap_or_default();
        let before_cursor = current_line
            .get(..self.state.cursor_col.min(current_line.len()))
            .unwrap_or("")
            .to_string();

        if self.is_in_slash_command_context(&before_cursor)
            && !before_cursor.trim_start().contains(' ')
        {
            self.handle_slash_command_completion();
        } else {
            self.force_file_autocomplete(true);
        }
    }

    fn handle_slash_command_completion(&mut self) {
        self.request_autocomplete(false, true);
    }

    fn force_file_autocomplete(&mut self, explicit_tab: bool) {
        self.request_autocomplete(true, explicit_tab);
    }

    fn request_autocomplete(&mut self, force: bool, explicit_tab: bool) {
        self.request_autocomplete_with(AutocompleteRequestOptions {
            force,
            explicit_tab,
            accept_selection: false,
            submit_exact: false,
        });
    }

    fn request_autocomplete_with(&mut self, options: AutocompleteRequestOptions) {
        let force = options.force;
        let Some(provider) = self.autocomplete_provider.clone() else {
            return;
        };

        if force {
            let should_trigger = provider.borrow().should_trigger_file_completion(
                self.state.lines(),
                self.state.cursor_line,
                self.state.cursor_col,
            );
            if !should_trigger {
                return;
            }
        }

        self.cancel_autocomplete_request();

        let debounce_ms = self.get_autocomplete_debounce_ms(options);
        if debounce_ms > 0 {
            self.autocomplete_debounce = Some((
                std::time::Instant::now() + std::time::Duration::from_millis(debounce_ms),
                options,
            ));
            return;
        }

        self.start_autocomplete_request(options);
    }

    fn start_autocomplete_request(&mut self, options: AutocompleteRequestOptions) {
        let Some(provider) = self.autocomplete_provider.clone() else {
            return;
        };

        self.autocomplete_request_id += 1;
        let request = AutocompleteRequest {
            request_id: self.autocomplete_request_id,
            signal: AutocompleteSignal::new(),
            snapshot_text: self.get_text(),
            snapshot_line: self.state.cursor_line,
            snapshot_col: self.state.cursor_col,
            options,
        };

        let answer = provider.borrow_mut().request_suggestions(
            self.state.lines(),
            self.state.cursor_line,
            self.state.cursor_col,
            options.force,
            &request.signal,
        );
        match answer {
            SuggestionRequest::Ready(suggestions) => {
                self.run_autocomplete_request(&request, suggestions)
            }
            SuggestionRequest::Pending(receiver) => {
                self.autocomplete_in_flight = Some(InFlightAutocomplete { request, receiver });
            }
        }
    }

    /// Drive the parts of senpi's async autocomplete that the event loop owns there: fire an elapsed
    /// debounce timer and apply a resolved provider request. Hosts call this from their loop.
    /// Returns whether a debounced or in-flight request is still outstanding.
    pub fn poll_autocomplete(&mut self) -> bool {
        self.poll_autocomplete_at(std::time::Instant::now())
    }

    /// [`Editor::poll_autocomplete`] against an explicit clock reading.
    pub fn poll_autocomplete_at(&mut self, now: std::time::Instant) -> bool {
        if let Some((deadline, options)) = self.autocomplete_debounce
            && now >= deadline
        {
            self.autocomplete_debounce = None;
            self.start_autocomplete_request(options);
        }

        let resolved = match &self.autocomplete_in_flight {
            Some(in_flight) => match in_flight.receiver.try_recv() {
                Ok(suggestions) => Some(suggestions),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                // A worker that ended without answering resolves like senpi's `child.on("error")`.
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
            },
            None => None,
        };
        if let Some(suggestions) = resolved
            && let Some(in_flight) = self.autocomplete_in_flight.take()
        {
            self.run_autocomplete_request(&in_flight.request, suggestions);
        }

        self.has_pending_autocomplete()
    }

    /// Whether a debounced or in-flight autocomplete request is outstanding, without polling it.
    /// Hosts use this to keep a short input wait until [`Editor::poll_autocomplete`] resolves it.
    pub fn has_pending_autocomplete(&self) -> bool {
        self.autocomplete_debounce.is_some() || self.autocomplete_in_flight.is_some()
    }

    fn get_autocomplete_debounce_ms(&self, options: AutocompleteRequestOptions) -> u64 {
        if options.explicit_tab || options.force {
            return 0;
        }

        let current_line = self
            .state
            .lines()
            .get(self.state.cursor_line)
            .map(String::as_str)
            .unwrap_or("");
        let text_before_cursor = current_line
            .get(..self.state.cursor_col.min(current_line.len()))
            .unwrap_or("");
        if self
            .autocomplete_debounce_pattern
            .is_match(text_before_cursor)
        {
            ATTACHMENT_AUTOCOMPLETE_DEBOUNCE_MS
        } else {
            0
        }
    }

    fn set_autocomplete_trigger_characters(&mut self, trigger_characters: &[String]) {
        let mut next: Vec<String> = DEFAULT_AUTOCOMPLETE_TRIGGER_CHARACTERS
            .iter()
            .map(|character| (*character).to_string())
            .collect();
        for character in trigger_characters {
            if character.chars().count() != 1
                || character == "/"
                || is_whitespace_char(character)
                || next.contains(character)
            {
                continue;
            }
            next.push(character.clone());
        }
        self.autocomplete_trigger_characters = next.clone();
        self.autocomplete_trigger_pattern = build_trigger_pattern(&next);
        self.autocomplete_debounce_pattern = build_debounce_pattern(&next);
    }

    fn run_autocomplete_request(
        &mut self,
        request: &AutocompleteRequest,
        suggestions: Option<crate::autocomplete::AutocompleteSuggestions>,
    ) {
        let Some(provider) = self.autocomplete_provider.clone() else {
            return;
        };
        let AutocompleteRequestOptions {
            force,
            explicit_tab,
            accept_selection,
            submit_exact,
        } = request.options;

        if !self.is_autocomplete_request_current(request) {
            return;
        }

        let Some(suggestions) = suggestions else {
            self.cancel_autocomplete();
            self.tui.request_render();
            return;
        };
        if suggestions.items.is_empty() {
            self.cancel_autocomplete();
            self.tui.request_render();
            return;
        }

        if accept_selection {
            let best_match_index =
                Self::get_best_autocomplete_match_index(&suggestions.items, &suggestions.prefix)
                    .unwrap_or(0);
            let item = suggestions.items[best_match_index].clone();
            self.push_undo_snapshot();
            self.last_action = None;
            let result = provider.borrow().apply_completion(
                self.state.lines(),
                self.state.cursor_line,
                self.state.cursor_col,
                &item,
                &suggestions.prefix,
            );
            if submit_exact && !self.disable_submit && self.is_command_typed_in_full(&result.lines)
            {
                self.submit_value();
                self.tui.request_render();
                return;
            }
            self.set_lines(result.lines);
            self.state.cursor_line = result.cursor_line;
            self.set_cursor_col(result.cursor_col);
            self.clear_autocomplete_ui();
            self.notify_change();
            self.tui.request_render();
            return;
        }

        if force && explicit_tab && suggestions.items.len() == 1 {
            let item = suggestions.items[0].clone();
            self.push_undo_snapshot();
            self.last_action = None;
            let result = provider.borrow().apply_completion(
                self.state.lines(),
                self.state.cursor_line,
                self.state.cursor_col,
                &item,
                &suggestions.prefix,
            );
            self.set_lines(result.lines);
            self.state.cursor_line = result.cursor_line;
            self.set_cursor_col(result.cursor_col);
            self.notify_change();
            self.tui.request_render();
            return;
        }

        let state = if force {
            AutocompleteState::Force
        } else {
            AutocompleteState::Regular
        };
        self.apply_autocomplete_suggestions(&suggestions, state);
        self.tui.request_render();
    }

    fn is_autocomplete_request_current(&self, request: &AutocompleteRequest) -> bool {
        !request.signal.is_aborted()
            && request.request_id == self.autocomplete_request_id
            && self.get_text() == request.snapshot_text
            && self.state.cursor_line == request.snapshot_line
            && self.state.cursor_col == request.snapshot_col
    }

    fn apply_autocomplete_suggestions(
        &mut self,
        suggestions: &crate::autocomplete::AutocompleteSuggestions,
        state: AutocompleteState,
    ) {
        self.autocomplete_prefix = suggestions.prefix.clone();
        self.autocomplete_list_snapshot = Some((
            self.get_text(),
            self.state.cursor_line,
            self.state.cursor_col,
        ));
        self.autocomplete_list =
            Some(self.create_autocomplete_list(&suggestions.prefix, &suggestions.items));

        if let Some(best_match_index) =
            Self::get_best_autocomplete_match_index(&suggestions.items, &suggestions.prefix)
            && let Some(list) = self.autocomplete_list.as_mut()
        {
            list.set_selected_index(best_match_index);
        }

        self.autocomplete_state = Some(state);
    }

    fn cancel_autocomplete_request(&mut self) {
        *self.pending_autocomplete_select.borrow_mut() = None;
        self.autocomplete_debounce = None;
        if let Some(in_flight) = self.autocomplete_in_flight.take() {
            in_flight.request.signal.abort();
        }
    }

    fn clear_autocomplete_ui(&mut self) {
        self.autocomplete_state = None;
        self.autocomplete_list = None;
        self.autocomplete_prefix = String::new();
        self.autocomplete_list_snapshot = None;
    }

    /// senpi `isAutocompleteListStale`: the shown list was computed for different text or cursor.
    fn is_autocomplete_list_stale(&self) -> bool {
        self.autocomplete_list_snapshot
            .as_ref()
            .is_some_and(|(text, line, col)| {
                *text != self.get_text()
                    || *line != self.state.cursor_line
                    || *col != self.state.cursor_col
            })
    }

    /// Whether accepting a completion leaves the slash command as typed, so Enter has nothing to
    /// complete and submits it.
    fn is_command_typed_in_full(&self, completed: &[String]) -> bool {
        completed == self.state.lines()
            && self
                .state
                .lines()
                .get(self.state.cursor_line)
                .is_some_and(|line| self.is_in_slash_command_context(line))
    }

    /// senpi `acceptRefreshedAutocomplete`: re-query for the current token, then accept its best match.
    fn accept_refreshed_autocomplete(&mut self, submit_exact: bool) {
        self.request_autocomplete_with(AutocompleteRequestOptions {
            force: self.autocomplete_state == Some(AutocompleteState::Force),
            explicit_tab: true,
            accept_selection: true,
            submit_exact,
        });
    }

    pub fn cancel_autocomplete(&mut self) {
        self.cancel_autocomplete_request();
        self.clear_autocomplete_ui();
    }

    pub fn is_showing_autocomplete(&self) -> bool {
        self.autocomplete_state.is_some()
    }

    fn update_autocomplete(&mut self) {
        if self.autocomplete_state.is_none() || self.autocomplete_provider.is_none() {
            return;
        }
        let force = self.autocomplete_state == Some(AutocompleteState::Force);
        self.request_autocomplete(force, false);
    }

    pub fn handle_editor_input(&mut self, data: &str) {
        let data = normalize_warp_wsl_shift_enter_input(
            data,
            &self.terminal_environment,
            self.terminal_platform.as_deref().unwrap_or("linux"),
            self.terminal_socket_exists.as_deref(),
        );
        let kb = get_keybindings();

        if self.jump_mode.is_some() {
            if kb.matches(&data, "tui.editor.jumpForward")
                || kb.matches(&data, "tui.editor.jumpBackward")
            {
                self.jump_mode = None;
                return;
            }

            let printable = decode_printable_key(&data).or_else(|| {
                if data.chars().next().is_some_and(|ch| (ch as u32) >= 32) {
                    Some(data.clone())
                } else {
                    None
                }
            });
            if let Some(printable) = printable {
                let direction = self.jump_mode.expect("jump mode set");
                self.jump_mode = None;
                if let Some(character) = printable.chars().next() {
                    self.jump_to_char(character, direction);
                }
                return;
            }

            self.jump_mode = None;
        }

        let mut data = data;

        if data.contains("\x1b[200~") {
            self.is_in_paste = true;
            self.paste_buffer = String::new();
            data = data.replace("\x1b[200~", "");
        }

        if self.is_in_paste {
            self.paste_buffer.push_str(&data);
            if let Some(end_index) = self.paste_buffer.find("\x1b[201~") {
                let paste_content = self.paste_buffer[..end_index].to_string();
                if !paste_content.is_empty() {
                    self.handle_paste(&paste_content);
                }
                self.is_in_paste = false;
                let remaining = self.paste_buffer[end_index + 6..].to_string();
                self.paste_buffer = String::new();
                if !remaining.is_empty() {
                    self.handle_editor_input(&remaining);
                }
                return;
            }
            return;
        }

        if kb.matches(&data, "tui.input.copy") {
            return;
        }

        if kb.matches(&data, "tui.editor.undo") {
            self.undo();
            return;
        }

        if self.autocomplete_state.is_some() && self.autocomplete_list.is_some() {
            if kb.matches(&data, "tui.select.cancel") {
                self.cancel_autocomplete();
                return;
            }

            if kb.matches(&data, "tui.select.up") || kb.matches(&data, "tui.select.down") {
                if let Some(list) = self.autocomplete_list.as_mut() {
                    list.handle_input(&data);
                }
                return;
            }

            if kb.matches(&data, "tui.input.tab") {
                if self.is_autocomplete_list_stale() {
                    self.accept_refreshed_autocomplete(false);
                    return;
                }
                let selected = self
                    .autocomplete_list
                    .as_ref()
                    .and_then(|list| list.get_selected_item().cloned());
                if let (Some(selected), Some(provider)) =
                    (selected, self.autocomplete_provider.clone())
                {
                    self.push_undo_snapshot();
                    self.last_action = None;
                    let item = AutocompleteItem {
                        value: selected.value.clone(),
                        label: selected.label.clone(),
                        description: selected.description.clone(),
                    };
                    let result = provider.borrow().apply_completion(
                        self.state.lines(),
                        self.state.cursor_line,
                        self.state.cursor_col,
                        &item,
                        &self.autocomplete_prefix,
                    );
                    self.set_lines(result.lines);
                    self.state.cursor_line = result.cursor_line;
                    self.set_cursor_col(result.cursor_col);
                    self.cancel_autocomplete();
                    self.notify_change();
                }
                return;
            }

            if kb.matches(&data, "tui.select.confirm") {
                if !self.autocomplete_prefix.starts_with('/') && self.is_autocomplete_list_stale() {
                    self.accept_refreshed_autocomplete(true);
                    return;
                }
                let selected = self
                    .autocomplete_list
                    .as_ref()
                    .and_then(|list| list.get_selected_item().cloned());
                if let (Some(selected), Some(provider)) =
                    (selected, self.autocomplete_provider.clone())
                {
                    self.push_undo_snapshot();
                    self.last_action = None;
                    let item = AutocompleteItem {
                        value: selected.value.clone(),
                        label: selected.label.clone(),
                        description: selected.description.clone(),
                    };
                    let result = provider.borrow().apply_completion(
                        self.state.lines(),
                        self.state.cursor_line,
                        self.state.cursor_col,
                        &item,
                        &self.autocomplete_prefix,
                    );
                    let typed_in_full = self.is_command_typed_in_full(&result.lines);
                    self.set_lines(result.lines);
                    self.state.cursor_line = result.cursor_line;
                    self.set_cursor_col(result.cursor_col);

                    if typed_in_full || self.autocomplete_prefix.starts_with('/') {
                        self.cancel_autocomplete();
                    } else {
                        self.cancel_autocomplete();
                        self.notify_change();
                        return;
                    }
                }
            }
        }

        if kb.matches(&data, "tui.input.tab") && self.autocomplete_state.is_none() {
            self.handle_tab_completion();
            return;
        }

        if kb.matches(&data, "tui.editor.deleteToLineEnd") {
            self.delete_to_end_of_line();
            return;
        }
        if kb.matches(&data, "tui.editor.deleteToLineStart") {
            self.delete_to_start_of_line();
            return;
        }
        if kb.matches(&data, "tui.editor.deleteWordBackward") {
            self.delete_word_backwards();
            return;
        }
        if kb.matches(&data, "tui.editor.deleteWordForward") {
            self.delete_word_forward();
            return;
        }
        if kb.matches(&data, "tui.editor.deleteCharBackward")
            || matches_key(&data, "shift+backspace")
        {
            self.handle_backspace();
            return;
        }
        if kb.matches(&data, "tui.editor.deleteCharForward") || matches_key(&data, "shift+delete") {
            self.handle_forward_delete();
            return;
        }

        if kb.matches(&data, "tui.editor.yank") {
            self.yank();
            return;
        }
        if kb.matches(&data, "tui.editor.yankPop") {
            self.yank_pop();
            return;
        }

        if kb.matches(&data, "tui.editor.historyPrevious") {
            self.cancel_autocomplete();
            self.navigate_history(-1);
            return;
        }
        if kb.matches(&data, "tui.editor.historyNext") {
            self.cancel_autocomplete();
            self.navigate_history(1);
            return;
        }

        if kb.matches(&data, "tui.editor.cursorLineStart") {
            self.move_to_line_start();
            return;
        }
        if kb.matches(&data, "tui.editor.cursorLineEnd") {
            self.move_to_line_end();
            return;
        }
        if kb.matches(&data, "tui.editor.cursorWordLeft") {
            self.move_word_backwards();
            return;
        }
        if kb.matches(&data, "tui.editor.cursorWordRight") {
            self.move_word_forwards();
            return;
        }

        if kb.matches(&data, "tui.input.submit") {
            if self.disable_submit {
                return;
            }

            let current_line = self
                .state
                .lines()
                .get(self.state.cursor_line)
                .cloned()
                .unwrap_or_default();
            if self.state.cursor_col > 0
                && current_line
                    .chars()
                    .nth(self.state.cursor_col - 1)
                    .is_some_and(|ch| ch == '\\')
            {
                self.handle_backspace();
                self.add_new_line();
                return;
            }

            self.submit_value();
            return;
        }

        let first_char_code = data.chars().next().map(|ch| ch as u32).unwrap_or(0);
        if kb.matches(&data, "tui.input.newLine")
            || (first_char_code == 10 && data.chars().count() > 1)
            || data == "\x1b\r"
            || data == "\x1b[13;2~"
            || (data.chars().count() > 1 && data.contains('\x1b') && data.contains('\r'))
            || data == "\n"
        {
            if self.should_submit_on_backslash_enter(&data) {
                self.handle_backspace();
                self.submit_value();
                return;
            }
            self.add_new_line();
            return;
        }

        if kb.matches(&data, "tui.editor.cursorUp") {
            if self.is_on_first_visual_line()
                && (self.is_editor_empty() || self.history_index > -1 || self.state.cursor_col == 0)
            {
                self.navigate_history(-1);
            } else if self.is_on_first_visual_line() {
                self.move_to_line_start();
            } else {
                self.move_cursor(-1, 0);
            }
            return;
        }
        if kb.matches(&data, "tui.editor.cursorDown") {
            if self.history_index > -1 && self.is_on_last_visual_line() {
                self.navigate_history(1);
            } else if self.is_on_last_visual_line() {
                self.move_to_line_end();
            } else {
                self.move_cursor(1, 0);
            }
            return;
        }
        if kb.matches(&data, "tui.editor.cursorRight") {
            self.move_cursor(0, 1);
            return;
        }
        if kb.matches(&data, "tui.editor.cursorLeft") {
            self.move_cursor(0, -1);
            return;
        }

        if kb.matches(&data, "tui.editor.pageUp") {
            self.page_scroll(-1);
            return;
        }
        if kb.matches(&data, "tui.editor.pageDown") {
            self.page_scroll(1);
            return;
        }

        if kb.matches(&data, "tui.editor.jumpForward") {
            self.jump_mode = Some(JumpMode::Forward);
            return;
        }
        if kb.matches(&data, "tui.editor.jumpBackward") {
            self.jump_mode = Some(JumpMode::Backward);
            return;
        }

        if matches_key(&data, "shift+space") {
            self.insert_character(" ", false);
            return;
        }

        if let Some(printable) = decode_printable_key(&data) {
            self.insert_character(&printable, false);
            return;
        }

        if first_char_code >= 32 {
            self.insert_character(&data, false);
        }
    }
}

impl Component for Editor {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.render_editor(width)
    }

    fn handle_input(&mut self, data: &str) {
        self.handle_editor_input(data);
    }

    fn has_input_handler(&self) -> bool {
        true
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseEventResult> {
        self.handle_editor_mouse(event)
    }

    fn invalidate(&mut self) {
        self.layout_cache.clear_all();
        self.keyword_cache_revision = None;
        self.keyword_cache_finder = None;
        self.keyword_cache_by_line.clear();
    }

    fn focusable_get(&self) -> Option<bool> {
        Some(self.focused)
    }

    fn focusable_set(&mut self, focused: bool) {
        self.focused = focused;
    }
}

impl Focusable for Editor {
    fn focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, value: bool) {
        self.focused = value;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorPlacement {
    Start,
    End,
}

/// JS `String.prototype.split("\n")`.
fn split_lines(text: &str) -> Vec<String> {
    text.split('\n').map(str::to_string).collect()
}

/// Normalize text for editor storage: line endings to `\n`, tabs to four spaces.
pub fn normalize_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ")
}

/// Some terminals re-encode control bytes inside bracketed paste as CSI-u Ctrl+<letter>
/// sequences (`ESC [ <codepoint> ; 5 u`); decode those back to their literal byte.
fn decode_bracketed_paste_ctrl_sequences(text: &str) -> String {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1b\[(\d+);5u").expect("valid bracketed paste ctrl sequence regex")
    });
    PATTERN
        .replace_all(text, |captures: &regex::Captures<'_>| {
            let code: u32 = captures
                .get(1)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            if (97..=122).contains(&code) {
                char::from_u32(code - 96)
                    .map(String::from)
                    .unwrap_or_else(|| captures.get(0).expect("group 0").as_str().to_string())
            } else if (65..=90).contains(&code) {
                char::from_u32(code - 64)
                    .map(String::from)
                    .unwrap_or_else(|| captures.get(0).expect("group 0").as_str().to_string())
            } else {
                captures.get(0).expect("group 0").as_str().to_string()
            }
        })
        .into_owned()
}

fn find_visual_line_at(visual_lines: &[VisualLine], line: usize, col: usize) -> usize {
    for (i, vl) in visual_lines.iter().enumerate() {
        if vl.logical_line != line {
            continue;
        }
        let offset = col as i64 - vl.start_col as i64;
        let is_last_segment_of_line = i == visual_lines.len().saturating_sub(1)
            || visual_lines
                .get(i + 1)
                .map(|next| next.logical_line != vl.logical_line)
                .unwrap_or(true);
        if offset >= 0
            && (offset < vl.length as i64
                || (is_last_segment_of_line && offset == vl.length as i64))
        {
            return i;
        }
    }
    visual_lines.len().saturating_sub(1)
}

/// Grapheme-atomic segments used by word navigation and grapheme movement.
pub fn word_segments_for_editor(text: &str) -> Vec<MarkerSegment> {
    word_segment_refs(text)
        .into_iter()
        .map(|segment| MarkerSegment {
            index: segment.index,
            segment: segment.segment.to_string(),
        })
        .collect()
}

/// Grapheme segments of `text`, exported for consumers that need marker awareness.
pub fn grapheme_segments_for_editor(text: &str) -> Vec<MarkerSegment> {
    grapheme_segment_refs(text)
        .into_iter()
        .map(|segment| MarkerSegment {
            index: segment.index,
            segment: segment.segment.to_string(),
        })
        .collect()
}

/// Unused import guard for `graphemes` (kept for parity with senpi's segmenter use).
pub fn first_grapheme(text: &str) -> &str {
    graphemes(text).next().unwrap_or("")
}

/// Word segments with `[paste #N]` / `[Image #N]` markers kept atomic, matching the editor's
/// marker-aware `segment(text, "word")`.
pub fn word_segments_with_markers<'a>(
    text: &'a str,
    authorized: &BTreeSet<String>,
) -> Vec<WordSegment<'a>> {
    let base = word_segments(text);
    if authorized.is_empty() {
        return base;
    }
    let refs: Vec<SegmentRef<'_>> = base
        .iter()
        .map(|segment| SegmentRef {
            index: segment.index,
            segment: segment.segment,
        })
        .collect();
    let merged = segment_with_markers(text, &refs, authorized);
    let mut out: Vec<WordSegment<'a>> = Vec::with_capacity(merged.len());
    let mut base_index = 0usize;
    for segment in merged {
        while base_index < base.len() && base[base_index].index < segment.index {
            base_index += 1;
        }
        let is_word_like = match base.get(base_index) {
            Some(candidate)
                if candidate.index == segment.index
                    && candidate.segment.len() == segment.segment.len() =>
            {
                candidate.is_word_like
            }
            _ => true,
        };
        out.push(WordSegment {
            segment: &text[segment.index..segment.index + segment.segment.len()],
            index: segment.index,
            is_word_like,
        });
    }
    out
}

#[cfg(test)]
mod bench_tests {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    struct BenchHost {
        rows: usize,
    }

    impl EditorTuiHost for BenchHost {
        fn request_render(&self) {}
        fn terminal_rows(&self) -> usize {
            self.rows
        }
    }

    fn make_bench_editor(with_keywords: bool) -> Editor {
        let host = Rc::new(BenchHost { rows: 40 });
        let identity: StyleFn = Rc::new(|s: &str| s.to_string());
        let keyword_highlight = if with_keywords {
            Some(EditorKeywordHighlight {
                find: Rc::new(|text: &str| {
                    let mut runs = Vec::new();
                    let mut offset = 0usize;
                    let needle = "ulw";
                    while let Some(pos) = text[offset..].find(needle) {
                        let start = offset + pos;
                        let end = start + needle.len();
                        runs.push(MentionRange { start, end });
                        offset = end;
                    }
                    runs
                }),
                style: Rc::new(|ch: &str, _idx: usize, _len: usize| format!("\x1b[33m{ch}\x1b[0m")),
            })
        } else {
            None
        };
        let theme = EditorTheme {
            keyword_highlight,
            border_color: identity.clone(),
            mention: None,
            select_list: SelectListTheme {
                selected_prefix: identity.clone(),
                selected_text: identity.clone(),
                description: identity.clone(),
                scroll_info: identity.clone(),
                no_match: identity,
                render_row: None,
            },
        };
        Editor::new(host, theme, EditorOptions::default())
    }

    fn build_buffer(line_count: usize) -> String {
        let mut lines = Vec::with_capacity(line_count);
        for i in 0..line_count {
            if i % 5 == 0 {
                lines.push(format!(
                    "line {i:05} ulw quick brown fox jumps over the lazy dog and wraps past eighty columns easily here"
                ));
            } else {
                lines.push(format!(
                    "line {i:05} regular content without wrapping for editor benchmark"
                ));
            }
        }
        lines.join("\n")
    }

    #[test]
    #[ignore]
    fn bench_editor_windowed_layout_and_cursor() {
        for &n in &[100usize, 1_000, 10_000] {
            let text = build_buffer(n);

            // 1. 60 frames render (no keywords)
            let mut ed_plain = make_bench_editor(false);
            ed_plain.set_text(&text);
            let _ = ed_plain.render_editor(80); // warm up
            let t0 = Instant::now();
            for _ in 0..60 {
                black_box(ed_plain.render_editor(80));
            }
            let render_plain_us = t0.elapsed().as_micros();

            // 2. 60 frames render (with keywords)
            let mut ed_kw = make_bench_editor(true);
            ed_kw.set_text(&text);
            let _ = ed_kw.render_editor(80); // warm up
            let t1 = Instant::now();
            for _ in 0..60 {
                black_box(ed_kw.render_editor(80));
            }
            let render_kw_us = t1.elapsed().as_micros();

            // 3. 60 Left/Right cursor keys (from middle of buffer)
            let mut ed_lr = make_bench_editor(false);
            ed_lr.set_text(&text);
            ed_lr.state.cursor_line = n / 2;
            ed_lr.state.cursor_col = 20;
            let _ = ed_lr.render_editor(80);
            let t2 = Instant::now();
            for i in 0..60 {
                if i % 2 == 0 {
                    ed_lr.handle_editor_input("\x1b[C");
                } else {
                    ed_lr.handle_editor_input("\x1b[D");
                }
            }
            let lr_us = t2.elapsed().as_micros();
            black_box(ed_lr.get_cursor());

            // 4. 60 Up/Down cursor keys (from middle of buffer)
            let mut ed_ud = make_bench_editor(false);
            ed_ud.set_text(&text);
            ed_ud.state.cursor_line = n / 2;
            ed_ud.state.cursor_col = 20;
            let _ = ed_ud.render_editor(80);
            let t3 = Instant::now();
            for i in 0..60 {
                if i < 30 {
                    ed_ud.handle_editor_input("\x1b[B");
                } else {
                    ed_ud.handle_editor_input("\x1b[A");
                }
            }
            let ud_us = t3.elapsed().as_micros();
            black_box(ed_ud.get_cursor());

            println!(
                "N={n:>5} | 60x render(plain)={render_plain_us:>9} us | 60x render(kw)={render_kw_us:>9} us | 60x L/R={lr_us:>9} us | 60x U/D={ud_us:>9} us"
            );
        }
    }

    #[test]
    fn parity_windowed_layout_matches_full_layout_10k_lines_with_and_without_keywords() {
        let text = build_buffer(10_000);
        for with_kw in [false, true] {
            let mut ed = make_bench_editor(with_kw);
            ed.set_text(&text);

            // Check bottom (default after set_text), middle, and top scroll clamping
            for &(cursor_line, cursor_col) in &[(9_999, 10), (5_000, 85), (0, 0), (5_000, 0)] {
                ed.state.cursor_line = cursor_line;
                ed.state.cursor_col = cursor_col;
                let rendered = ed.render_editor(80);
                // Top border + 12 visible rows (40 * 0.3 = 12) + bottom border = 14 rows
                assert_eq!(rendered.len(), 14);

                let full = ed.layout_text(ed.last_width);
                let total = *ed
                    .layout_cache
                    .visual_line_prefix_sums
                    .last()
                    .expect("prefix sums");
                assert_eq!(total, full.len());

                let expected_cursor = full.iter().position(|l| l.has_cursor).unwrap_or(0);
                assert_eq!(ed.cursor_visual_line_index(ed.last_width), expected_cursor);

                let end = (ed.scroll_offset + 12).min(full.len());
                let windowed = ed.layout_window(ed.last_width, ed.scroll_offset, end);
                assert_eq!(windowed, full[ed.scroll_offset..end]);
            }
        }
    }

    #[test]
    fn parity_multibyte_utf8_cjk_emoji_wrapped_lines_and_scroll_clamping() {
        let mut ed = make_bench_editor(true);
        let text = [
            "한국어 ulw 테스트 문장입니다. 아주 긴 한글 줄이 너비 24에서 여러 줄로 감깁니다.",
            "🚀🔥🎉 ulw emoji storm 😀😁😂🤣😃😄😅😆😉😊😋😎😍😘🥰😗😙😚",
            "",
            "mixed ASCII + 日本語 + ulw + café naïve résumé über",
            "short",
        ]
        .join("\n");
        ed.set_text(&text);

        for width in [16usize, 24, 40, 80] {
            for line_idx in 0..ed.state.lines().len() {
                let line_len = ed.state.lines()[line_idx].len();
                for col in [0usize, line_len] {
                    ed.state.cursor_line = line_idx;
                    ed.state.cursor_col = col;
                    let _ = ed.render_editor(width);
                    let full = ed.layout_text(ed.last_width);
                    let end = (ed.scroll_offset + ed.rendered_visible_line_count).min(full.len());
                    let windowed = ed.layout_window(ed.last_width, ed.scroll_offset, end);
                    assert_eq!(windowed, full[ed.scroll_offset..end]);
                }
            }
        }
    }

    #[test]
    fn parity_cursor_movement_across_wrapped_and_empty_lines() {
        let mut ed = make_bench_editor(false);
        let text = [
            "first line wraps past twenty columns easily right here",
            "",
            "third line also wraps past twenty columns easily too",
            "short",
            "",
            "final line with unicode 🚀 and 한국어 wrapping here",
        ]
        .join("\n");
        ed.set_text(&text);
        let _ = ed.render_editor(22);

        // Move to start and walk down/up/left/right, verifying visual line index matches full map
        ed.state.cursor_line = 0;
        ed.state.cursor_col = 0;
        assert!(ed.is_on_first_visual_line());
        assert!(!ed.is_on_last_visual_line());

        // Move right 10 times, down 15 times (past bottom), left 5 times, up 20 times (past top)
        for _ in 0..10 {
            ed.handle_editor_input("\x1b[C");
            let full_map = ed.build_visual_line_map(ed.last_width);
            let cur_vl = ed.find_current_visual_line(&full_map);
            assert_eq!(ed.is_on_first_visual_line(), cur_vl == 0);
            assert_eq!(
                ed.is_on_last_visual_line(),
                cur_vl == full_map.len().saturating_sub(1)
            );
        }
        for _ in 0..15 {
            ed.handle_editor_input("\x1b[B");
            let full_map = ed.build_visual_line_map(ed.last_width);
            let cur_vl = ed.find_current_visual_line(&full_map);
            assert_eq!(ed.is_on_first_visual_line(), cur_vl == 0);
            assert_eq!(
                ed.is_on_last_visual_line(),
                cur_vl == full_map.len().saturating_sub(1)
            );
        }
        assert!(ed.is_on_last_visual_line());

        for _ in 0..5 {
            ed.handle_editor_input("\x1b[D");
        }
        for _ in 0..20 {
            ed.handle_editor_input("\x1b[A");
            let full_map = ed.build_visual_line_map(ed.last_width);
            let cur_vl = ed.find_current_visual_line(&full_map);
            assert_eq!(ed.is_on_first_visual_line(), cur_vl == 0);
            assert_eq!(
                ed.is_on_last_visual_line(),
                cur_vl == full_map.len().saturating_sub(1)
            );
        }
        assert!(ed.is_on_first_visual_line());
    }

    #[test]
    fn parity_mid_buffer_edit_paste_undo_invalidates_revision_and_caches() {
        let mut ed = make_bench_editor(true);
        let text = build_buffer(200);
        ed.set_text(&text);
        let rev0 = ed.state.revision();
        let _ = ed.render_editor(80);
        assert_eq!(ed.keyword_cache_revision, Some(rev0));

        // 1. Mid-buffer single-line edit introducing a new keyword and wrapping
        ed.state.cursor_line = 100;
        ed.state.cursor_col = 0;
        ed.insert_text_at_cursor(
            "ulw extra long prefix that pushes this line past eighty columns easily ",
        );
        let rev1 = ed.state.revision();
        assert!(rev1 > rev0);
        let out1 = ed.render_editor(80);
        assert_eq!(ed.keyword_cache_revision, Some(rev1));
        assert!(out1.iter().any(|row| row.contains("\x1b[33mu\x1b[0m")));
        let full1 = ed.layout_text(ed.last_width);
        assert_eq!(
            *ed.layout_cache.visual_line_prefix_sums.last().expect("sum"),
            full1.len()
        );

        // 2. Multi-line paste in middle of buffer
        ed.insert_text_at_cursor("pasted line 1 ulw\npasted line 2\npasted line 3");
        let rev2 = ed.state.revision();
        assert!(rev2 > rev1);
        let _ = ed.render_editor(80);
        assert_eq!(ed.keyword_cache_revision, Some(rev2));
        let full2 = ed.layout_text(ed.last_width);
        assert_eq!(
            *ed.layout_cache.visual_line_prefix_sums.last().expect("sum"),
            full2.len()
        );

        // 3. Undo restores previous state and invalidates caches cleanly
        ed.handle_editor_input("\x1b[45;5u"); // undo paste
        let rev3 = ed.state.revision();
        assert!(rev3 > rev2);
        let _ = ed.render_editor(80);
        assert_eq!(ed.keyword_cache_revision, Some(rev3));
        let full3 = ed.layout_text(ed.last_width);
        assert_eq!(
            *ed.layout_cache.visual_line_prefix_sums.last().expect("sum"),
            full3.len()
        );
        assert_eq!(ed.state.lines().len(), 200);

        // 4. Keyword ranges two-pointer sweep matches unsorted/multi-line runs too
        let lines = vec!["abc ulw".to_string(), "".to_string(), "ulw xyz".to_string()];
        let runs = vec![
            MentionRange { start: 9, end: 12 },
            MentionRange { start: 4, end: 7 },
        ];
        let map = keyword_ranges_by_line(&lines, &runs);
        assert_eq!(map.get(&0).map(Vec::len), Some(1));
        assert_eq!(map.get(&1), None);
        assert_eq!(map.get(&2).map(Vec::len), Some(1));
    }
}

#[cfg(test)]
mod randomized_parity_tests {
    use super::*;
    use crate::autocomplete::{ApplyCompletionResult, AutocompleteItem, AutocompleteSuggestions};
    use crate::tui::{TuiMouseButton, TuiMouseEvent, TuiMouseEventType};

    struct TestHost {
        rows: usize,
    }

    impl EditorTuiHost for TestHost {
        fn request_render(&self) {}
        fn terminal_rows(&self) -> usize {
            self.rows
        }
    }

    /// Deterministic autocomplete provider for `/` commands and `$` skills with mention ranges.
    struct TestAutocompleteProvider;

    impl AutocompleteProvider for TestAutocompleteProvider {
        fn trigger_characters(&self) -> Vec<String> {
            vec!["/".to_string(), "$".to_string()]
        }

        fn get_suggestions(
            &mut self,
            lines: &[String],
            cursor_line: usize,
            cursor_col: usize,
            _force: bool,
        ) -> Option<AutocompleteSuggestions> {
            let line = lines.get(cursor_line)?;
            let before = line.get(..cursor_col.min(line.len()))?;
            let token_start = before
                .rfind(|ch: char| ch.is_whitespace())
                .map_or(0, |idx| idx + 1);
            let token = &before[token_start..];
            if token.starts_with('/') {
                let items = vec![
                    AutocompleteItem {
                        value: "help".to_string(),
                        label: "/help".to_string(),
                        description: Some("Show help".to_string()),
                    },
                    AutocompleteItem {
                        value: "history".to_string(),
                        label: "/history".to_string(),
                        description: Some("Show history".to_string()),
                    },
                ];
                Some(AutocompleteSuggestions {
                    items,
                    prefix: token.to_string(),
                })
            } else if token.starts_with('$') {
                let items = vec![
                    AutocompleteItem {
                        value: "skill-alpha".to_string(),
                        label: "$skill-alpha".to_string(),
                        description: Some("Alpha skill".to_string()),
                    },
                    AutocompleteItem {
                        value: "skill-한글".to_string(),
                        label: "$skill-한글".to_string(),
                        description: Some("Unicode skill".to_string()),
                    },
                ];
                Some(AutocompleteSuggestions {
                    items,
                    prefix: token.to_string(),
                })
            } else {
                None
            }
        }

        fn apply_completion(
            &self,
            lines: &[String],
            cursor_line: usize,
            cursor_col: usize,
            item: &AutocompleteItem,
            prefix: &str,
        ) -> ApplyCompletionResult {
            let mut next_lines = lines.to_vec();
            if let Some(line) = next_lines.get_mut(cursor_line) {
                let col = cursor_col.min(line.len());
                let start = col.saturating_sub(prefix.len());
                let trigger = prefix.chars().next().unwrap_or('/');
                let replacement = format!("{trigger}{} ", item.value);
                let new_line = format!("{}{}{}", &line[..start], replacement, &line[col..]);
                let new_col = start + replacement.len();
                *line = new_line;
                return ApplyCompletionResult {
                    lines: next_lines,
                    cursor_line,
                    cursor_col: new_col,
                };
            }
            ApplyCompletionResult {
                lines: next_lines,
                cursor_line,
                cursor_col,
            }
        }

        fn get_mention_ranges(&self, line: &str) -> Vec<MentionRange> {
            let mut ranges = Vec::new();
            for needle in ["$skill-alpha", "$skill-한글"] {
                let mut offset = 0usize;
                while let Some(pos) = line[offset..].find(needle) {
                    let start = offset + pos;
                    let end = start + needle.len();
                    ranges.push(MentionRange { start, end });
                    offset = end;
                }
            }
            ranges.sort_by_key(|r| (r.start, r.end));
            ranges
        }
    }

    /// Original O(N*K) nested-loop keyword range projection from before the two-pointer cache.
    fn keyword_ranges_by_line_reference(
        lines: &[String],
        runs: &[MentionRange],
    ) -> BTreeMap<usize, Vec<KeywordRange>> {
        let mut by_line: BTreeMap<usize, Vec<KeywordRange>> = BTreeMap::new();
        if runs.is_empty() {
            return by_line;
        }
        let mut line_start = 0usize;
        for (line, text) in lines.iter().enumerate() {
            let line_end = line_start + text.len();
            for run in runs {
                let start = run.start.max(line_start);
                let end = run.end.min(line_end);
                if start < end {
                    by_line.entry(line).or_default().push(KeywordRange {
                        start: start - line_start,
                        end: end - line_start,
                        run_start: run.start as isize - line_start as isize,
                        run_length: run.end - run.start,
                    });
                }
            }
            line_start = line_end + 1;
        }
        by_line
    }

    /// Reference implementations mirroring the pre-optimization full-layout and full-map code.
    impl Editor {
        fn build_visual_line_map_reference(&mut self, width: usize) -> Vec<VisualLine> {
            let mut visual_lines: Vec<VisualLine> = Vec::new();
            for i in 0..self.state.lines().len() {
                let line = self.state.lines().get(i).cloned().unwrap_or_default();
                let line_vis_width = visible_width(&line);
                if line.is_empty() {
                    visual_lines.push(VisualLine {
                        logical_line: i,
                        start_col: 0,
                        length: 0,
                    });
                } else if line_vis_width <= width {
                    visual_lines.push(VisualLine {
                        logical_line: i,
                        start_col: 0,
                        length: line.len(),
                    });
                } else {
                    let chunks = self.get_wrapped_line(i, width).chunks;
                    for chunk in chunks {
                        visual_lines.push(VisualLine {
                            logical_line: i,
                            start_col: chunk.start_index,
                            length: chunk.end_index - chunk.start_index,
                        });
                    }
                }
            }
            visual_lines
        }

        fn is_on_first_visual_line_reference(&mut self) -> bool {
            let visual_lines = self.build_visual_line_map_reference(self.last_width);
            self.find_current_visual_line(&visual_lines) == 0
        }

        fn is_on_last_visual_line_reference(&mut self) -> bool {
            let visual_lines = self.build_visual_line_map_reference(self.last_width);
            self.find_current_visual_line(&visual_lines) == visual_lines.len().saturating_sub(1)
        }

        fn move_to_visual_line_reference(
            &mut self,
            visual_lines: &[VisualLine],
            current_visual_line: usize,
            target_visual_line: usize,
        ) {
            let Some(current_vl) = visual_lines.get(current_visual_line).copied() else {
                return;
            };
            let Some(target_vl) = visual_lines.get(target_visual_line).copied() else {
                return;
            };

            let current_visual_col = match self.snapped_from_cursor_col {
                Some(snapped) => {
                    let vl_index =
                        find_visual_line_at(visual_lines, current_vl.logical_line, snapped);
                    snapped.saturating_sub(visual_lines[vl_index].start_col)
                }
                None => self.state.cursor_col.saturating_sub(current_vl.start_col),
            };

            let is_last_source_segment = current_visual_line
                == visual_lines.len().saturating_sub(1)
                || visual_lines
                    .get(current_visual_line + 1)
                    .map(|next| next.logical_line != current_vl.logical_line)
                    .unwrap_or(true);
            let source_max_visual_col = if is_last_source_segment {
                current_vl.length
            } else {
                current_vl.length.saturating_sub(1)
            };

            let is_last_target_segment = target_visual_line == visual_lines.len().saturating_sub(1)
                || visual_lines
                    .get(target_visual_line + 1)
                    .map(|next| next.logical_line != target_vl.logical_line)
                    .unwrap_or(true);
            let target_max_visual_col = if is_last_target_segment {
                target_vl.length
            } else {
                target_vl.length.saturating_sub(1)
            };

            let move_to_visual_col = self.compute_vertical_move_column(
                current_visual_col,
                source_max_visual_col,
                target_max_visual_col,
            );

            self.state.cursor_line = target_vl.logical_line;
            let target_col = target_vl.start_col + move_to_visual_col;
            let logical_line = self
                .state
                .lines()
                .get(target_vl.logical_line)
                .cloned()
                .unwrap_or_default();
            self.state.cursor_col = target_col.min(logical_line.len());

            let segments = self.segment(&logical_line, SegmentMode::Grapheme);
            for segment in segments {
                if segment.index > self.state.cursor_col {
                    break;
                }
                if segment.segment.len() <= 1 {
                    continue;
                }
                if self.state.cursor_col < segment.index + segment.segment.len() {
                    let is_continuation = segment.index < target_vl.start_col;
                    let is_moving_down = target_visual_line > current_visual_line;

                    if is_continuation && is_moving_down {
                        let seg_end = segment.index + segment.segment.len();
                        let mut next = target_visual_line + 1;
                        while next < visual_lines.len()
                            && visual_lines[next].logical_line == target_vl.logical_line
                            && visual_lines[next].start_col < seg_end
                        {
                            next += 1;
                        }
                        if next < visual_lines.len() {
                            self.move_to_visual_line_reference(
                                visual_lines,
                                current_visual_line,
                                next,
                            );
                            return;
                        }
                    }

                    self.snapped_from_cursor_col = Some(self.state.cursor_col);
                    self.state.cursor_col = segment.index;
                    return;
                }
            }

            self.snapped_from_cursor_col = None;
        }

        fn move_cursor_reference(&mut self, delta_line: i64, delta_col: i64) {
            self.last_action = None;
            let visual_lines = self.build_visual_line_map_reference(self.last_width);
            let current_visual_line = self.find_current_visual_line(&visual_lines);

            if delta_line != 0 {
                let target_visual_line = current_visual_line as i64 + delta_line;
                if target_visual_line >= 0 && (target_visual_line as usize) < visual_lines.len() {
                    self.move_to_visual_line_reference(
                        &visual_lines,
                        current_visual_line,
                        target_visual_line as usize,
                    );
                }
            }

            if delta_col != 0 {
                let current_line = self
                    .state
                    .lines()
                    .get(self.state.cursor_line)
                    .cloned()
                    .unwrap_or_default();

                if delta_col > 0 {
                    if self.state.cursor_col < current_line.len() {
                        let after_cursor = current_line
                            .get(self.state.cursor_col..)
                            .unwrap_or("")
                            .to_string();
                        let segments = self.segment(&after_cursor, SegmentMode::Grapheme);
                        let first = segments.first();
                        self.set_cursor_col(
                            self.state.cursor_col
                                + first.map(|segment| segment.segment.len()).unwrap_or(1),
                        );
                    } else if self.state.cursor_line < self.state.lines().len().saturating_sub(1) {
                        self.state.cursor_line += 1;
                        self.set_cursor_col(0);
                    } else if let Some(current_vl) = visual_lines.get(current_visual_line) {
                        self.preferred_visual_col =
                            Some(self.state.cursor_col - current_vl.start_col);
                    }
                } else if self.state.cursor_col > 0 {
                    let before_cursor = current_line
                        .get(..self.state.cursor_col)
                        .unwrap_or("")
                        .to_string();
                    let segments = self.segment(&before_cursor, SegmentMode::Grapheme);
                    let last = segments.last();
                    self.set_cursor_col(
                        self.state.cursor_col
                            - last.map(|segment| segment.segment.len()).unwrap_or(1),
                    );
                } else if self.state.cursor_line > 0 {
                    self.state.cursor_line -= 1;
                    let prev_line = self
                        .state
                        .lines()
                        .get(self.state.cursor_line)
                        .cloned()
                        .unwrap_or_default();
                    self.set_cursor_col(prev_line.len());
                }
            }

            if self.autocomplete_state.is_some() {
                self.update_autocomplete();
            }
        }

        /// Dispatch cursor arrow keys using the old full-map reference path when autocomplete is
        /// closed, delegating all other inputs to `handle_editor_input`.
        fn handle_input_reference(&mut self, data: &str) {
            if self.autocomplete_state.is_none() && self.jump_mode.is_none() && !self.is_in_paste {
                let kb = get_keybindings();
                if kb.matches(data, "tui.editor.cursorUp") {
                    if self.is_on_first_visual_line_reference()
                        && (self.is_editor_empty()
                            || self.history_index > -1
                            || self.state.cursor_col == 0)
                    {
                        self.navigate_history(-1);
                    } else if self.is_on_first_visual_line_reference() {
                        self.move_to_line_start();
                    } else {
                        self.move_cursor_reference(-1, 0);
                    }
                    return;
                }
                if kb.matches(data, "tui.editor.cursorDown") {
                    if self.history_index > -1 && self.is_on_last_visual_line_reference() {
                        self.navigate_history(1);
                    } else if self.is_on_last_visual_line_reference() {
                        self.move_to_line_end();
                    } else {
                        self.move_cursor_reference(1, 0);
                    }
                    return;
                }
                if kb.matches(data, "tui.editor.cursorRight") {
                    self.move_cursor_reference(0, 1);
                    return;
                }
                if kb.matches(data, "tui.editor.cursorLeft") {
                    self.move_cursor_reference(0, -1);
                    return;
                }
            }
            self.handle_editor_input(data);
        }

        /// Original full-layout render_editor (computes full `layout_text`, uncached keyword
        /// highlights via `keyword_ranges_by_line_reference`, and slices the visible window).
        fn render_editor_full_reference(&mut self, width: usize) -> Vec<String> {
            let max_padding = (width.saturating_sub(1)) / 2;
            let padding_x = self.padding_x.min(max_padding);
            let content_width = width.saturating_sub(padding_x * 2).max(1);
            let layout_width = content_width
                .saturating_sub(if padding_x > 0 { 0 } else { 1 })
                .max(1);

            self.last_width = layout_width;

            // Bypass wrapped_line_cache completely so stale cache entries can never hide bugs.
            self.layout_cache.wrapped_line_cache.clear();
            let layout_lines = self.layout_text(layout_width);

            let terminal_rows = self.tui.terminal_rows();
            let max_visible_lines = ((terminal_rows as f64 * 0.3).floor() as usize).max(5);

            let cursor_line_index = layout_lines
                .iter()
                .position(|line| line.has_cursor)
                .unwrap_or(0);

            if cursor_line_index < self.scroll_offset {
                self.scroll_offset = cursor_line_index;
            } else if cursor_line_index >= self.scroll_offset + max_visible_lines {
                self.scroll_offset = cursor_line_index - max_visible_lines + 1;
            }

            let max_scroll_offset = layout_lines.len().saturating_sub(max_visible_lines);
            self.scroll_offset = self.scroll_offset.min(max_scroll_offset);

            let end = (self.scroll_offset + max_visible_lines).min(layout_lines.len());
            let visible_lines: Vec<LayoutLine> = if self.scroll_offset <= end {
                layout_lines[self.scroll_offset..end].to_vec()
            } else {
                Vec::new()
            };
            self.rendered_visible_line_count = visible_lines.len();

            let mut result: Vec<String> = Vec::new();
            let left_padding = " ".repeat(padding_x);
            let right_padding = left_padding.clone();

            result.push(self.render_top_border(width, self.scroll_offset));

            let emit_cursor_marker = self.focused;
            let draw_fake_cursor = !self.tui.show_hardware_cursor();

            let mut mention_ranges_by_line: BTreeMap<usize, Vec<MentionRange>> = BTreeMap::new();
            let mention_style = self.theme.mention.clone();

            let keyword_highlight = self.theme.keyword_highlight.clone();
            let keyword_runs: Vec<MentionRange> = match keyword_highlight.as_ref() {
                Some(highlight) => {
                    let joined = self.state.lines().join("\n");
                    (highlight.find)(&joined)
                }
                None => Vec::new(),
            };
            let kw_by_line = keyword_ranges_by_line_reference(self.state.lines(), &keyword_runs);

            for layout_line in &visible_lines {
                let mut line_visible_width = visible_width(&layout_line.text);
                let mut cursor_in_padding = false;

                let mention_ranges: Vec<MentionRange> = if mention_style.is_none() {
                    Vec::new()
                } else {
                    match mention_ranges_by_line.get(&layout_line.logical_line) {
                        Some(ranges) => ranges.clone(),
                        None => {
                            let logical_line = self
                                .state
                                .lines()
                                .get(layout_line.logical_line)
                                .map_or("", String::as_str);
                            let ranges: Vec<MentionRange> = match &self.autocomplete_provider {
                                Some(provider) => {
                                    provider.borrow().get_mention_ranges(logical_line)
                                }
                                None => Vec::new(),
                            };
                            mention_ranges_by_line.insert(layout_line.logical_line, ranges.clone());
                            ranges
                        }
                    }
                };
                let mention_ranges: Vec<MentionRange> = mention_ranges
                    .into_iter()
                    .map(|range| MentionRange {
                        start: range.start.saturating_sub(layout_line.start_index),
                        end: range.end.saturating_sub(layout_line.start_index),
                    })
                    .collect();

                let cursor = match (layout_line.has_cursor, layout_line.cursor_pos) {
                    (true, Some(cursor_pos)) => Some(EditorLineCursor {
                        pos: cursor_pos,
                        marker: if emit_cursor_marker {
                            CURSOR_MARKER.to_string()
                        } else {
                            String::new()
                        },
                        draw_fake_cursor,
                    }),
                    _ => None,
                };
                let mention_style_ref: Rc<dyn Fn(&str) -> String> = mention_style
                    .clone()
                    .unwrap_or_else(|| Rc::new(|text: &str| text.to_string()));
                let keyword_ranges: Vec<KeywordRange> = kw_by_line
                    .get(&layout_line.logical_line)
                    .map(|ranges| {
                        ranges
                            .iter()
                            .map(|range| KeywordRange {
                                start: range.start.saturating_sub(layout_line.start_index),
                                end: range.end.saturating_sub(layout_line.start_index),
                                run_start: range.run_start - layout_line.start_index as isize,
                                run_length: range.run_length,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let rendered = render_editor_line(EditorLineRenderInput {
                    keywords: &keyword_ranges,
                    keyword_style: keyword_highlight
                        .as_ref()
                        .map(|highlight| highlight.style.as_ref()),
                    text: &layout_line.text,
                    mentions: &mention_ranges,
                    mention_style: mention_style_ref.as_ref(),
                    cursor,
                });
                let display_text = rendered.text;
                if rendered.cursor_appended {
                    line_visible_width += 1;
                    if line_visible_width > content_width && padding_x > 0 {
                        cursor_in_padding = true;
                    }
                }

                let padding = " ".repeat(content_width.saturating_sub(line_visible_width));
                let line_right_padding = if cursor_in_padding {
                    right_padding.get(1..).unwrap_or("").to_string()
                } else {
                    right_padding.clone()
                };

                result.push(format!(
                    "{left_padding}{display_text}{padding}{line_right_padding}"
                ));
            }

            let lines_below = layout_lines
                .len()
                .saturating_sub(self.scroll_offset + visible_lines.len());
            result.push(self.render_bottom_border(width, lines_below));

            self.rendered_autocomplete_height = 0;
            if self.autocomplete_state.is_some()
                && let Some(list) = self.autocomplete_list.as_mut()
            {
                let autocomplete_result = list.render(content_width);
                self.rendered_autocomplete_height = autocomplete_result.len();
                for line in autocomplete_result {
                    let line_width = visible_width(&line);
                    let line_padding = " ".repeat(content_width.saturating_sub(line_width));
                    result.push(format!("{left_padding}{line}{line_padding}{right_padding}"));
                }
            }

            result
        }
    }

    /// Simple SplitMix64 deterministic PRNG (zero external crate dependency).
    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            Self(seed)
        }

        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }

        fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
            &slice[self.gen_range(slice.len())]
        }
    }

    fn make_keyword_highlight_a() -> EditorKeywordHighlight {
        EditorKeywordHighlight {
            find: Rc::new(|text: &str| {
                let mut runs = Vec::new();
                let mut offset = 0usize;
                while let Some(pos) = text[offset..].find("ulw") {
                    let start = offset + pos;
                    let end = start + 3;
                    runs.push(MentionRange { start, end });
                    offset = end;
                }
                runs
            }),
            style: Rc::new(|ch: &str, _idx: usize, _len: usize| format!("\x1b[33m{ch}\x1b[0m")),
        }
    }

    fn make_keyword_highlight_b() -> EditorKeywordHighlight {
        EditorKeywordHighlight {
            find: Rc::new(|text: &str| {
                let mut runs = Vec::new();
                for needle in ["TODO", "한국어", "🚀"] {
                    let mut offset = 0usize;
                    while let Some(pos) = text[offset..].find(needle) {
                        let start = offset + pos;
                        let end = start + needle.len();
                        runs.push(MentionRange { start, end });
                        offset = end;
                    }
                }
                runs.sort_by_key(|r| (r.start, r.end));
                runs
            }),
            style: Rc::new(|ch: &str, _idx: usize, _len: usize| format!("\x1b[36m{ch}\x1b[0m")),
        }
    }

    fn make_parity_editor(rows: usize) -> Editor {
        let host = Rc::new(TestHost { rows });
        let identity: StyleFn = Rc::new(|s: &str| s.to_string());
        let mention: StyleFn = Rc::new(|s: &str| format!("\x1b[35m{s}\x1b[0m"));
        let theme = EditorTheme {
            keyword_highlight: Some(make_keyword_highlight_a()),
            border_color: identity.clone(),
            mention: Some(mention),
            select_list: SelectListTheme {
                selected_prefix: identity.clone(),
                selected_text: identity.clone(),
                description: identity.clone(),
                scroll_info: identity.clone(),
                no_match: identity,
                render_row: None,
            },
        };
        let mut ed = Editor::new(host, theme, EditorOptions::default());
        ed.set_focused(true);
        ed.set_autocomplete_provider(Rc::new(RefCell::new(TestAutocompleteProvider)));
        ed
    }

    const TOKENS: &[&str] = &[
        "a",
        "z",
        " ",
        "ulw",
        "TODO",
        "quick brown fox ",
        "한",
        "한국어 ",
        "日本語テスト",
        "🚀",
        "🔥",
        "👨‍👩‍👧‍👦",
        "👍🏽",
        "e\u{0301}",
        "a\u{0308}",
        "o\u{0302}\u{0323}",
        "\t",
        "café naïve ",
    ];

    const SET_TEXT_SAMPLES: &[&str] = &[
        "",
        "short ulw",
        "한국어 ulw 테스트\n🚀🔥👨‍👩‍👧‍👦 TODO\n\tindented\te\u{0301} line",
        "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi",
        "\n\n",
        "line0\n$skill-alpha ulw\n日本語と한국어とemoji👍🏽とcombining o\u{0302}\u{0323}\nend",
    ];

    const WIDTHS: &[usize] = &[8, 12, 16, 20, 24, 32, 48, 80, 120];

    fn run_seeded_parity(seed: u64, steps: usize) {
        let mut rng = Rng::new(seed);
        let rows = 24usize;
        let mut ed = make_parity_editor(rows);
        let mut ref_ed = make_parity_editor(rows);

        // Seed history with diverse Unicode/ASCII entries.
        for entry in [
            "ulw history entry one",
            "한국어 히스토리 🚀\nsecond line TODO",
            "café e\u{0301} tab\there",
        ] {
            ed.add_to_history(entry);
            ref_ed.add_to_history(entry);
        }

        let mut width = 32usize;
        let kw_a = make_keyword_highlight_a();
        let kw_b = make_keyword_highlight_b();

        // Initial render check.
        assert_eq!(
            ed.render_editor(width),
            ref_ed.render_editor_full_reference(width)
        );

        for step in 0..steps {
            let op_name: &'static str;
            let roll = rng.gen_range(100);

            if roll < 18 {
                // Insert printable char or Unicode/tab/combining text
                let tok = *rng.pick(TOKENS);
                if tok == "\t" || tok.chars().count() > 1 {
                    op_name = "insert_text_at_cursor";
                    ed.insert_text_at_cursor(tok);
                    ref_ed.insert_text_at_cursor(tok);
                } else {
                    op_name = "insert_char";
                    ed.handle_editor_input(tok);
                    ref_ed.handle_input_reference(tok);
                }
            } else if roll < 30 {
                // Delete operations (backspace, forward delete, kill line/word)
                let del_keys = [
                    ("\x7f", "backspace"),
                    ("\x1b[3~", "delete_forward"),
                    ("\x0b", "kill_to_end"),
                    ("\x15", "kill_to_start"),
                    ("\x17", "delete_word_back"),
                    ("\x1bd", "delete_word_forward"),
                ];
                let (key, name) = *rng.pick(&del_keys);
                op_name = name;
                ed.handle_editor_input(key);
                ref_ed.handle_input_reference(key);
            } else if roll < 35 {
                // Newline
                op_name = "newline";
                ed.handle_editor_input("\x1b[13;2u");
                ref_ed.handle_input_reference("\x1b[13;2u");
            } else if roll < 41 {
                // Short bracketed paste (single or multi-line with tabs/CJK/emoji/combining)
                op_name = "bracketed_paste_short";
                let t1 = *rng.pick(TOKENS);
                let t2 = *rng.pick(TOKENS);
                let t3 = *rng.pick(TOKENS);
                let payload = format!("\x1b[200~{t1}{t2}\n{t3}\x1b[201~");
                ed.handle_editor_input(&payload);
                ref_ed.handle_input_reference(&payload);
            } else if roll < 45 {
                // Large bracketed paste (>10 lines -> creates atomic `[paste #N +X lines]` marker)
                op_name = "large_paste_marker";
                let mut body = String::new();
                for i in 0..12 {
                    body.push_str(&format!("pasted line {i} ulw 한국어 🚀\n"));
                }
                let payload = format!("\x1b[200~{body}\x1b[201~");
                ed.handle_editor_input(&payload);
                ref_ed.handle_input_reference(&payload);
            } else if roll < 47 {
                // Atomic image marker
                op_name = "insert_image_marker";
                let id1 = ed.insert_image_marker();
                let id2 = ref_ed.insert_image_marker();
                assert_eq!(id1, id2, "seed={seed} step={step} image marker id mismatch");
            } else if roll < 53 {
                // Undo (and yank / yank_pop for kill-ring restoration)
                let sub = rng.gen_range(3);
                if sub == 0 {
                    op_name = "undo";
                    ed.handle_editor_input("\x1b[45;5u");
                    ref_ed.handle_input_reference("\x1b[45;5u");
                } else if sub == 1 {
                    op_name = "yank";
                    ed.handle_editor_input("\x19");
                    ref_ed.handle_input_reference("\x19");
                } else {
                    op_name = "yank_pop";
                    ed.handle_editor_input("\x1by");
                    ref_ed.handle_input_reference("\x1by");
                }
            } else if roll < 58 {
                // History recall / add_to_history
                if rng.gen_range(3) == 0 {
                    op_name = "add_to_history";
                    let text = ed.get_text();
                    ed.add_to_history(&text);
                    ref_ed.add_to_history(&text);
                } else {
                    // Navigate up or down (may enter/exit history if on first/last visual line)
                    let key = if rng.gen_range(2) == 0 {
                        op_name = "history_or_up";
                        "\x1b[A"
                    } else {
                        op_name = "history_or_down";
                        "\x1b[B"
                    };
                    ed.handle_editor_input(key);
                    ref_ed.handle_input_reference(key);
                }
            } else if roll < 63 {
                // set_text
                op_name = "set_text";
                let sample = *rng.pick(SET_TEXT_SAMPLES);
                ed.set_text(sample);
                ref_ed.set_text(sample);
            } else if roll < 69 {
                // Autocomplete trigger + optional selection + accept
                op_name = "autocomplete_accept";
                let trigger = if rng.gen_range(2) == 0 { "/" } else { "$" };
                ed.handle_editor_input(trigger);
                ref_ed.handle_input_reference(trigger);
                if rng.gen_range(2) == 0 {
                    ed.handle_editor_input("\x1b[B");
                    ref_ed.handle_input_reference("\x1b[B");
                }
                let accept = if rng.gen_range(2) == 0 { "\t" } else { "\r" };
                ed.handle_editor_input(accept);
                ref_ed.handle_input_reference(accept);
            } else if roll < 75 {
                // Width / padding_x / focus change
                op_name = "width_or_padding_change";
                width = *rng.pick(WIDTHS);
                if rng.gen_range(3) == 0 {
                    let pad = rng.gen_range(3);
                    ed.set_padding_x(pad);
                    ref_ed.set_padding_x(pad);
                }
                if rng.gen_range(4) == 0 {
                    let f = !ed.focused();
                    ed.set_focused(f);
                    ref_ed.set_focused(f);
                }
            } else if roll < 81 {
                // Keyword highlighter change (None, A, B, or fresh Rc instance of A)
                op_name = "keyword_highlight_change";
                let next_hl = match rng.gen_range(4) {
                    0 => None,
                    1 => Some(kw_a.clone()),
                    2 => Some(kw_b.clone()),
                    _ => Some(make_keyword_highlight_a()),
                };
                ed.theme.keyword_highlight = next_hl.clone();
                ref_ed.theme.keyword_highlight = next_hl;
            } else if roll < 97 {
                // All cursor moves: Up, Down, Left, Right, Home, End, WordLeft, WordRight, PageUp, PageDown
                let move_keys = [
                    ("\x1b[A", "cursor_up"),
                    ("\x1b[B", "cursor_down"),
                    ("\x1b[C", "cursor_right"),
                    ("\x1b[D", "cursor_left"),
                    ("\x01", "cursor_home"),
                    ("\x05", "cursor_end"),
                    ("\x1bb", "cursor_word_left"),
                    ("\x1bf", "cursor_word_right"),
                    ("\x1b[5~", "page_up"),
                    ("\x1b[6~", "page_down"),
                ];
                let (key, name) = *rng.pick(&move_keys);
                op_name = name;
                ed.handle_editor_input(key);
                ref_ed.handle_input_reference(key);
            } else {
                // Mouse click inside editor viewport
                op_name = "mouse_click";
                let max_y = ed.rendered_visible_line_count.max(1);
                let x = rng.gen_range(width.max(1)) as i64;
                let y = (1 + rng.gen_range(max_y)) as i64;
                let ev = TuiMouseEvent {
                    event_type: TuiMouseEventType::Click,
                    button: TuiMouseButton::Left,
                    x,
                    y,
                    screen_x: x,
                    screen_y: y,
                    width,
                    height: max_y + 2,
                    shift: false,
                    alt: false,
                    ctrl: false,
                    wheel_delta: None,
                    click_count: Some(1),
                };
                ed.handle_editor_mouse(&ev);
                ref_ed.handle_editor_mouse(&ev);
            }

            // Keep buffer bounded so thousands of full-layout reference steps stay fast in debug.
            if ed.state.lines().len() > 80 {
                let sample = *rng.pick(SET_TEXT_SAMPLES);
                ed.set_text(sample);
                ref_ed.set_text(sample);
            }

            let prod_rendered = ed.render_editor(width);
            let ref_rendered = ref_ed.render_editor_full_reference(width);

            assert_eq!(
                ed.get_text(),
                ref_ed.get_text(),
                "text divergence at seed={seed} step={step} op={op_name} width={width}"
            );
            assert_eq!(
                ed.get_expanded_text(),
                ref_ed.get_expanded_text(),
                "expanded text divergence at seed={seed} step={step} op={op_name} width={width}"
            );
            assert_eq!(
                ed.get_cursor(),
                ref_ed.get_cursor(),
                "cursor divergence at seed={seed} step={step} op={op_name} width={width}"
            );
            assert_eq!(
                ed.scroll_offset, ref_ed.scroll_offset,
                "scroll_offset divergence at seed={seed} step={step} op={op_name} width={width}"
            );
            assert_eq!(
                ed.preferred_visual_col, ref_ed.preferred_visual_col,
                "preferred_visual_col divergence at seed={seed} step={step} op={op_name} width={width}"
            );
            assert_eq!(
                ed.snapped_from_cursor_col, ref_ed.snapped_from_cursor_col,
                "snapped_from_cursor_col divergence at seed={seed} step={step} op={op_name} width={width}"
            );
            assert_eq!(
                prod_rendered, ref_rendered,
                "rendered lines divergence at seed={seed} step={step} op={op_name} width={width}"
            );
            assert_eq!(
                ed.is_on_first_visual_line(),
                ref_ed.is_on_first_visual_line_reference(),
                "is_on_first_visual_line divergence at seed={seed} step={step} op={op_name} width={width}"
            );
            assert_eq!(
                ed.is_on_last_visual_line(),
                ref_ed.is_on_last_visual_line_reference(),
                "is_on_last_visual_line divergence at seed={seed} step={step} op={op_name} width={width}"
            );
        }
    }

    #[test]
    fn randomized_parity_windowed_vs_full_layout_fixed_seeds() {
        const SEEDS: &[u64] = &[
            0x1010_abcd_ef01_2345,
            0x2020_cafe_babe_0001,
            0x3030_dead_beef_0002,
            0x4040_feed_face_0003,
            0x5050_0123_4567_89ab,
        ];
        for &seed in SEEDS {
            run_seeded_parity(seed, 1_000);
        }
    }
}
