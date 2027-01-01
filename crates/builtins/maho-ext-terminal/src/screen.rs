//! Port of pi-pty `screen.ts` (`TerminalScreen`) over a vt100 parser.
//!
//! Upstream runs every mutation (feed, resize, backlog replay) through one FIFO queue because
//! xterm parses asynchronously; vt100 parses synchronously under the runtime's screen lock, so each
//! operation completes in call order and the queue, its coalescing and its settlers have nothing
//! left to order. What remains is the operation history: every fed chunk is kept (sanitized) up to
//! the replay budget fixed at construction, and a resize rebuilds the terminal at the new geometry
//! and replays that history, independent of the session's log buffer and its read cursor.
use crate::runtime_session::TerminalScreenSnapshot;
use crate::screen_text::{
    normalize_dimension, normalize_replay_history_length, normalize_scrollback, sanitize_string,
    sanitized_tail,
};
use std::collections::VecDeque;

pub(crate) const DEFAULT_COLS: usize = 80;
pub(crate) const DEFAULT_ROWS: usize = 24;

#[derive(Clone, Copy)]
struct ChunkMeta {
    utf16_len: usize,
    lf_count: usize,
    has_cr: bool,
    lf_after_first_cr: usize,
    is_plain_or_sgr: bool,
    has_sgr: bool,
}

const MAX_CARRIED_SGR_BYTES: usize = 256;

struct HistoryChunk {
    text: String,
    meta: ChunkMeta,
}

impl HistoryChunk {
    fn new(text: String) -> Self {
        let meta = analyze_chunk(&text);
        Self { text, meta }
    }

    fn from_parts(text: String, meta: ChunkMeta) -> Self {
        Self { text, meta }
    }
}

// PERF-DIVERGENCE(pi-pty screen.ts): upstream feeds every PTY chunk eagerly into xterm, and the
// initial Rust port fed every chunk eagerly into `vt100::Parser` even when no screen snapshot was
// requested. This port buffers chunks in the same bounded replay history and materializes
// `vt100::Parser` lazily on `snapshot()`, taking a parsed checkpoint before trimming whenever
// evicting unparsed chunks could lose terminal state (non-plain/non-SGR escapes, alternate screen,
// scroll regions, saved cursor, split escapes, or output lacking a CR + full screen+scrollback
// newline reset window). Every `snapshot()` result is identical to eager parsing.
pub struct TerminalScreen {
    cols: u16,
    rows: u16,
    scrollback: usize,
    parser: Option<vt100::Parser>,
    history: VecDeque<HistoryChunk>,
    /// UTF-16 units held in `history` (upstream string lengths).
    history_length: usize,
    /// Sum of `\n` bytes across all chunks in `history`.
    history_lf_count: usize,
    /// Number of chunks currently in `history` with `!meta.is_plain_or_sgr`.
    non_plain_chunks: usize,
    /// Index in `history` of the first chunk not yet processed by `self.parser`.
    /// Always `0` when `self.parser.is_none()`.
    unparsed_start: usize,
    /// True if any chunk fed since construction or the last `resize()` contained a non-plain /
    /// non-SGR control or escape sequence that could alter terminal modes, alternate screen,
    /// scroll regions, saved cursor, or VTE parser state.
    state_may_be_dirty: bool,
    /// Cumulative SGR (colour/attribute) escape bytes carried across evicted chunks while
    /// `!state_may_be_dirty`, cleared on `resize()` (which replays only `self.history`).
    carried_sgr: Vec<u8>,
    max_replay_history_length: usize,
}

#[cfg(test)]
fn utf16_len(value: &str) -> usize {
    if value.is_ascii() {
        value.len()
    } else {
        value.encode_utf16().count()
    }
}

fn compact_sgr(carried: &mut Vec<u8>) {
    let mut mini = vt100::Parser::new(1, 1, 0);
    mini.process(carried);
    let formatted = mini.screen().attributes_formatted();
    if formatted == b"\x1b[m" {
        carried.clear();
    } else {
        *carried = formatted;
    }
}

fn fold_sgr_from_str(carried: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1b) else {
            break;
        };
        i += rel;
        if i + 2 < bytes.len() && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len()
                && (bytes[j].is_ascii_digit() || bytes[j] == b';' || bytes[j] == b':')
            {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'm' {
                let params = &bytes[i + 2..j];
                if params.is_empty() || params == b"0" {
                    carried.clear();
                } else if params.starts_with(b"0;") || params.starts_with(b";") {
                    carried.clear();
                    carried.extend_from_slice(&bytes[i..=j]);
                } else {
                    carried.extend_from_slice(&bytes[i..=j]);
                }
                if carried.len() > MAX_CARRIED_SGR_BYTES {
                    compact_sgr(carried);
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
}

fn analyze_chunk(text: &str) -> ChunkMeta {
    let bytes = text.as_bytes();
    let mut lf_count = 0usize;
    let mut has_cr = false;
    let mut lf_after_first_cr = 0usize;
    let mut is_plain_or_sgr = true;
    let mut has_sgr = false;
    let mut is_ascii = true;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if (0x20..=0x7e).contains(&b) {
            i += 1;
        } else if b == b'\n' {
            lf_count += 1;
            if has_cr {
                lf_after_first_cr += 1;
            }
            i += 1;
        } else if b == b'\r' {
            has_cr = true;
            i += 1;
        } else if b >= 0x80 {
            is_ascii = false;
            i += 1;
        } else if b == 0x1b {
            // Complete SGR sequence (`ESC [ [0-9:;]* m`) only changes pen attributes; its state
            // is carried via `carried_sgr` whenever evicted or skipped on the fast path.
            if i + 2 < bytes.len() && bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len()
                    && (bytes[j].is_ascii_digit() || bytes[j] == b';' || bytes[j] == b':')
                {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'm' {
                    has_sgr = true;
                    i = j + 1;
                    continue;
                }
            }
            is_plain_or_sgr = false;
            i += 1;
        } else if matches!(b, 0x07..=0x09) {
            i += 1;
        } else {
            is_plain_or_sgr = false;
            i += 1;
        }
    }
    let utf16_len = if is_ascii {
        bytes.len()
    } else {
        text.encode_utf16().count()
    };
    ChunkMeta {
        utf16_len,
        lf_count,
        has_cr,
        lf_after_first_cr,
        is_plain_or_sgr,
        has_sgr,
    }
}

/// `normalize_dimension` returns a value clamped to 1..=10_000, which always fits a u16.
fn dimension(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn process_chunk(parser: &mut vt100::Parser, chunk: &str) {
    // Replace \u{fffd} with \u{E000} before feeding: vt100 ignores U+FFFD cells, while U+E000 is
    // preserved and mapped back to U+FFFD in `snapshot()`.
    if chunk.contains('\u{fffd}') {
        let for_parser = chunk.replace('\u{fffd}', "\u{E000}");
        parser.process(for_parser.as_bytes());
    } else {
        parser.process(chunk.as_bytes());
    }
}

fn restore_replacement_char(row: String) -> String {
    if row.contains('\u{E000}') {
        row.replace('\u{E000}', "\u{fffd}")
    } else {
        row
    }
}

fn snapshot_from_parser(parser: &mut vt100::Parser) -> TerminalScreenSnapshot {
    let screen = parser.screen_mut();
    let (rows, cols) = screen.size();
    let visible_grid = screen.rows(0, cols).map(restore_replacement_char).collect();
    let cursor = screen.cursor_position();
    screen.set_scrollback(usize::MAX);
    let count = screen.scrollback();
    let mut scrollback = Vec::with_capacity(count);
    for offset in (1..=count).rev() {
        screen.set_scrollback(offset);
        scrollback.push(restore_replacement_char(
            screen.rows(0, cols).next().unwrap_or_default(),
        ));
    }
    screen.set_scrollback(0);
    TerminalScreenSnapshot {
        cols,
        rows,
        visible_grid,
        scrollback,
        cursor,
    }
}

impl TerminalScreen {
    /// `new TerminalScreen({ cols, rows, scrollback })`; a zero dimension takes the default.
    pub fn new(cols: u16, rows: u16, scrollback: usize) -> Self {
        let cols = normalize_dimension(usize::from(cols), DEFAULT_COLS);
        let rows = normalize_dimension(usize::from(rows), DEFAULT_ROWS);
        let scrollback = normalize_scrollback(scrollback);
        Self {
            cols: dimension(cols),
            rows: dimension(rows),
            scrollback,
            parser: None,
            history: VecDeque::new(),
            history_length: 0,
            history_lf_count: 0,
            non_plain_chunks: 0,
            unparsed_start: 0,
            state_may_be_dirty: false,
            carried_sgr: Vec::new(),
            max_replay_history_length: normalize_replay_history_length(cols, rows, scrollback),
        }
    }

    /// `feed(data)`: retain the sanitized chunk in the bounded buffer and defer vt100 parsing
    /// until `snapshot()` (or a stateful trim checkpoint).
    pub fn feed(&mut self, payload: &str) {
        if payload.is_empty() {
            return;
        }
        let sanitized = sanitize_string(payload);
        self.append_history(sanitized);
    }

    /// `resize(cols, rows)`: record the new geometry so the next `snapshot()` (or trim
    /// checkpoint) replays retained history into a fresh terminal at the new size; a zero
    /// dimension keeps the current one.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = normalize_dimension(usize::from(cols), usize::from(self.cols));
        let rows = normalize_dimension(usize::from(rows), usize::from(self.rows));
        self.cols = dimension(cols);
        self.rows = dimension(rows);
        self.parser = None;
        self.unparsed_start = 0;
        self.carried_sgr.clear();
        self.state_may_be_dirty = self.non_plain_chunks > 0;
    }

    /// `snapshot()`: visible rows, the retained scrollback (oldest first) and the cursor as
    /// `(row, col)`.
    pub fn snapshot(&mut self) -> TerminalScreenSnapshot {
        self.materialize_parser();
        if let Some(parser) = self.parser.as_mut() {
            snapshot_from_parser(parser)
        } else {
            let mut parser = self.new_parser_with_carried_sgr();
            let snapshot = snapshot_from_parser(&mut parser);
            self.parser = Some(parser);
            snapshot
        }
    }

    fn new_parser_with_carried_sgr(&self) -> vt100::Parser {
        let mut parser = vt100::Parser::new(self.rows, self.cols, self.scrollback);
        if !self.carried_sgr.is_empty() {
            parser.process(&self.carried_sgr);
        }
        parser
    }

    fn needed_reset_lfs(&self) -> usize {
        usize::from(self.rows)
            .saturating_add(self.scrollback)
            .saturating_add(1)
    }

    fn materialize_parser(&mut self) {
        if let Some(parser) = self.parser.as_mut() {
            for idx in self.unparsed_start..self.history.len() {
                process_chunk(parser, &self.history[idx].text);
            }
            self.unparsed_start = self.history.len();
            return;
        }
        let parser = if !self.state_may_be_dirty
            && let Some((start_idx, byte_offset)) = self.find_plain_snapshot_start()
        {
            let mut sgr = self.carried_sgr.clone();
            for idx in 0..start_idx {
                if self.history[idx].meta.has_sgr {
                    fold_sgr_from_str(&mut sgr, &self.history[idx].text);
                }
            }
            if self.history[start_idx].meta.has_sgr && byte_offset > 0 {
                fold_sgr_from_str(&mut sgr, &self.history[start_idx].text[..byte_offset]);
            }
            let mut parser = vt100::Parser::new(self.rows, self.cols, self.scrollback);
            if !sgr.is_empty() {
                parser.process(&sgr);
            }
            process_chunk(&mut parser, &self.history[start_idx].text[byte_offset..]);
            for idx in (start_idx + 1)..self.history.len() {
                process_chunk(&mut parser, &self.history[idx].text);
            }
            parser
        } else {
            let mut parser = self.new_parser_with_carried_sgr();
            for chunk in &self.history {
                process_chunk(&mut parser, &chunk.text);
            }
            parser
        };
        self.parser = Some(parser);
        self.unparsed_start = self.history.len();
    }

    /// When `self.parser` is unmaterialized and all retained history is plain/SGR, finds the
    /// latest `\r` in `self.history` followed by at least `rows + scrollback + 1` `\n` bytes.
    /// Parsing from that `\r` produces the exact same grid, scrollback, and cursor as parsing
    /// from the beginning of `self.history`.
    fn find_plain_snapshot_start(&self) -> Option<(usize, usize)> {
        let needed_lfs = self.needed_reset_lfs();
        if self.history_lf_count < needed_lfs {
            return None;
        }
        let mut lfs_after_chunk = 0usize;
        for idx in (0..self.history.len()).rev() {
            let chunk = &self.history[idx];
            if chunk.meta.has_cr && chunk.meta.lf_after_first_cr + lfs_after_chunk >= needed_lfs {
                let mut lfs = lfs_after_chunk;
                let bytes = chunk.text.as_bytes();
                for pos in (0..bytes.len()).rev() {
                    if bytes[pos] == b'\n' {
                        lfs += 1;
                    } else if bytes[pos] == b'\r' && lfs >= needed_lfs {
                        return Some((idx, pos));
                    }
                }
            }
            lfs_after_chunk += chunk.meta.lf_count;
        }
        None
    }

    fn remaining_has_reset_window(&self, start_idx: usize, remaining_lfs: usize) -> bool {
        let needed_lfs = self.needed_reset_lfs();
        if remaining_lfs < needed_lfs {
            return false;
        }
        let mut lfs_left = remaining_lfs;
        for idx in start_idx..self.history.len() {
            let chunk = &self.history[idx];
            if chunk.meta.has_cr {
                let lfs_in_later_chunks = lfs_left - chunk.meta.lf_count;
                return chunk.meta.lf_after_first_cr + lfs_in_later_chunks >= needed_lfs;
            }
            lfs_left -= chunk.meta.lf_count;
            if lfs_left < needed_lfs {
                return false;
            }
        }
        false
    }

    fn append_history(&mut self, payload: String) {
        let chunk = HistoryChunk::new(payload);
        self.history_length += chunk.meta.utf16_len;
        self.history_lf_count += chunk.meta.lf_count;
        if !chunk.meta.is_plain_or_sgr {
            self.non_plain_chunks += 1;
            self.state_may_be_dirty = true;
        }
        self.history.push_back(chunk);
        self.trim_history();
    }

    /// `trimHistory`: drop whole oldest chunks while over budget, then cut a lone oversized chunk
    /// to its sanitized tail. Whenever dropping unparsed chunks could lose terminal state, takes a
    /// parsed checkpoint in `self.parser` before removing them.
    fn trim_history(&mut self) {
        if self.history_length <= self.max_replay_history_length {
            return;
        }

        let mut evict_count = 0usize;
        let mut remaining_len = self.history_length;
        let mut evicted_lfs = 0usize;
        while remaining_len > self.max_replay_history_length
            && self.history.len().saturating_sub(evict_count) > 1
        {
            let chunk = &self.history[evict_count];
            remaining_len -= chunk.meta.utf16_len;
            evicted_lfs += chunk.meta.lf_count;
            evict_count += 1;
        }

        let oversized_lone = remaining_len > self.max_replay_history_length;

        if !oversized_lone {
            if evict_count <= self.unparsed_start {
                // Every evicted chunk was already parsed into `self.parser`.
                self.pop_front_chunks(evict_count);
                self.unparsed_start -= evict_count;
                return;
            }

            let remaining_lfs = self.history_lf_count - evicted_lfs;
            let can_discard = !self.state_may_be_dirty
                && self.remaining_has_reset_window(evict_count, remaining_lfs);
            if can_discard {
                self.parser = None;
                self.unparsed_start = 0;
                self.pop_front_chunks(evict_count);
                return;
            }

            // Take a parsed checkpoint of the evicted prefix before dropping it.
            let mut parser = self
                .parser
                .take()
                .unwrap_or_else(|| self.new_parser_with_carried_sgr());
            for idx in self.unparsed_start..evict_count {
                process_chunk(&mut parser, &self.history[idx].text);
            }
            self.parser = Some(parser);
            self.pop_front_chunks(evict_count);
            self.unparsed_start = 0;
            return;
        }

        // Lone oversized chunk: all preceding chunks are evicted and the last chunk is cut to its
        // sanitized tail.
        let Some(last) = self.history.back() else {
            return;
        };
        let last_has_sgr = last.meta.has_sgr;
        let tail_text = sanitized_tail(&last.text, self.max_replay_history_length);
        let tail_meta = analyze_chunk(&tail_text);
        let can_discard = !self.state_may_be_dirty
            && !last_has_sgr
            && tail_meta.is_plain_or_sgr
            && tail_meta.has_cr
            && tail_meta.lf_after_first_cr >= self.needed_reset_lfs();

        if can_discard {
            let prior_count = self.history.len().saturating_sub(1);
            for idx in 0..prior_count {
                if self.history[idx].meta.has_sgr {
                    fold_sgr_from_str(&mut self.carried_sgr, &self.history[idx].text);
                }
            }
            self.parser = None;
            self.unparsed_start = 0;
        } else {
            let mut parser = self
                .parser
                .take()
                .unwrap_or_else(|| self.new_parser_with_carried_sgr());
            for idx in self.unparsed_start..self.history.len() {
                process_chunk(&mut parser, &self.history[idx].text);
            }
            self.parser = Some(parser);
            self.unparsed_start = 1;
            self.state_may_be_dirty = true;
        }

        self.history.clear();
        self.history_length = tail_meta.utf16_len;
        self.history_lf_count = tail_meta.lf_count;
        self.non_plain_chunks = usize::from(!tail_meta.is_plain_or_sgr);
        self.history
            .push_back(HistoryChunk::from_parts(tail_text, tail_meta));
    }

    fn pop_front_chunks(&mut self, count: usize) {
        for _ in 0..count {
            let Some(removed) = self.history.pop_front() else {
                break;
            };
            self.history_length -= removed.meta.utf16_len;
            self.history_lf_count -= removed.meta.lf_count;
            if !removed.meta.is_plain_or_sgr {
                self.non_plain_chunks -= 1;
            }
            if !self.state_may_be_dirty && removed.meta.has_sgr {
                fold_sgr_from_str(&mut self.carried_sgr, &removed.text);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Previous eager implementation kept callable inside tests so differential tests and the
    /// committed before/after benchmark compare against base in one run.
    struct EagerTerminalScreen {
        parser: vt100::Parser,
        history: VecDeque<String>,
        history_length: usize,
        max_replay_history_length: usize,
        scrollback: usize,
    }

    impl EagerTerminalScreen {
        fn new(cols: u16, rows: u16, scrollback: usize) -> Self {
            let cols = normalize_dimension(usize::from(cols), DEFAULT_COLS);
            let rows = normalize_dimension(usize::from(rows), DEFAULT_ROWS);
            let scrollback = normalize_scrollback(scrollback);
            Self {
                parser: vt100::Parser::new(dimension(rows), dimension(cols), scrollback),
                history: VecDeque::new(),
                history_length: 0,
                max_replay_history_length: normalize_replay_history_length(cols, rows, scrollback),
                scrollback,
            }
        }

        fn feed(&mut self, payload: &str) {
            let sanitized = sanitize_string(payload);
            let for_parser = sanitized.replace('\u{fffd}', "\u{E000}");
            self.parser.process(for_parser.as_bytes());
            if !sanitized.is_empty() {
                self.history_length += utf16_len(&sanitized);
                self.history.push_back(sanitized);
                while self.history_length > self.max_replay_history_length && self.history.len() > 1
                {
                    let Some(removed) = self.history.pop_front() else {
                        return;
                    };
                    self.history_length -= utf16_len(&removed);
                }
                if self.history_length > self.max_replay_history_length
                    && let Some(only) = self.history.front_mut()
                {
                    *only = sanitized_tail(only, self.max_replay_history_length);
                    self.history_length = utf16_len(only);
                }
            }
        }

        fn resize(&mut self, cols: u16, rows: u16) {
            let (current_rows, current_cols) = self.parser.screen().size();
            let cols = normalize_dimension(usize::from(cols), usize::from(current_cols));
            let rows = normalize_dimension(usize::from(rows), usize::from(current_rows));
            let mut parser = vt100::Parser::new(dimension(rows), dimension(cols), self.scrollback);
            for chunk in &self.history {
                let for_parser = chunk.replace('\u{fffd}', "\u{E000}");
                parser.process(for_parser.as_bytes());
            }
            self.parser = parser;
        }

        fn snapshot(&mut self) -> TerminalScreenSnapshot {
            snapshot_from_parser(&mut self.parser)
        }
    }

    fn scrollback_formatted(parser: &mut vt100::Parser) -> Vec<Vec<u8>> {
        let screen = parser.screen_mut();
        let (_, cols) = screen.size();
        screen.set_scrollback(usize::MAX);
        let count = screen.scrollback();
        let mut rows = Vec::with_capacity(count);
        for offset in (1..=count).rev() {
            screen.set_scrollback(offset);
            rows.push(screen.rows_formatted(0, cols).next().unwrap_or_default());
        }
        screen.set_scrollback(0);
        rows
    }

    fn assert_screens_match(
        lazy: &mut TerminalScreen,
        eager: &mut EagerTerminalScreen,
        label: &str,
    ) {
        let lazy_snap = lazy.snapshot();
        let eager_snap = eager.snapshot();
        assert_eq!(lazy_snap, eager_snap, "{label}: snapshot mismatch");
        let lazy_parser = lazy
            .parser
            .as_mut()
            .expect("snapshot must materialize parser");
        assert_eq!(
            lazy_parser.screen().attributes_formatted(),
            eager.parser.screen().attributes_formatted(),
            "{label}: pen attributes mismatch"
        );
        assert_eq!(
            lazy_parser.screen().contents_formatted(),
            eager.parser.screen().contents_formatted(),
            "{label}: visible contents/colours mismatch"
        );
        assert_eq!(
            lazy_parser.screen().state_formatted(),
            eager.parser.screen().state_formatted(),
            "{label}: full terminal state mismatch"
        );
        assert_eq!(
            scrollback_formatted(lazy_parser),
            scrollback_formatted(&mut eager.parser),
            "{label}: scrollback contents/colours mismatch"
        );
    }

    #[test]
    fn matches_base_for_persistent_sgr_attributes_and_so_si_beyond_buffer_limit() {
        let cases: [(&str, &str); 7] = [
            ("red", "\x1b[31m"),
            ("bold", "\x1b[1m"),
            ("256-colour", "\x1b[38;5;196;48;5;235m"),
            ("rgb", "\x1b[38;2;12;34;56;48;2;78;90;12m"),
            ("inverse", "\x1b[7m"),
            ("dim-italic-underline", "\x1b[2;3;4m"),
            ("so-si", "\x0ebox\x0f"),
        ];

        for (name, prefix) in cases {
            // Case A: well past the 4,096 UTF-16 replay cap (evicts the prefix chunk).
            let mut lazy = TerminalScreen::new(24, 4, 4);
            let mut eager = EagerTerminalScreen::new(24, 4, 4);
            lazy.feed(prefix);
            eager.feed(prefix);
            for i in 0..600 {
                let line = format!("plain-line-{i:04}\r\n");
                lazy.feed(&line);
                eager.feed(&line);
            }
            assert_screens_match(&mut lazy, &mut eager, &format!("{name} (post-eviction)"));

            // Case B: below the replay cap, but more than rows+scrollback+1 lines so
            // find_plain_snapshot_start() skips the prefix chunk.
            let mut lazy_b = TerminalScreen::new(24, 4, 4);
            let mut eager_b = EagerTerminalScreen::new(24, 4, 4);
            lazy_b.feed(prefix);
            eager_b.feed(prefix);
            for i in 0..30 {
                let line = format!("short-line-{i:02}\r\n");
                lazy_b.feed(&line);
                eager_b.feed(&line);
            }
            assert_screens_match(&mut lazy_b, &mut eager_b, &format!("{name} (suffix-skip)"));
        }
    }

    #[test]
    fn captures_ansi_visible_lines_as_plain_grid_text() {
        let mut screen = TerminalScreen::new(10, 3, 10);
        screen.feed("\x1b[31mred\x1b[0m\r\nplain");
        let snapshot = screen.snapshot();
        assert_eq!(snapshot.visible_grid, ["red", "plain", ""]);
        assert_eq!(snapshot.cursor, (1, 5));
    }

    #[test]
    fn tracks_cursor_moves_and_clear_line_sequences() {
        let mut screen = TerminalScreen::new(12, 4, 10);
        screen.feed("alpha\r\nbeta\r\ncharlie");
        screen.feed("\x1b[2;1H\x1b[2Kdone");
        let snapshot = screen.snapshot();
        assert_eq!(snapshot.visible_grid, ["alpha", "done", "charlie", ""]);
        assert_eq!(snapshot.cursor, (1, 4));
    }

    #[test]
    fn reflows_wrapped_lines_when_resized() {
        let mut screen = TerminalScreen::new(6, 4, 10);
        screen.feed("abcdefghi");
        screen.resize(3, 4);
        let snapshot = screen.snapshot();
        assert_eq!(snapshot.cols, 3);
        assert_eq!(snapshot.visible_grid, ["abc", "def", "ghi", ""]);
    }

    #[test]
    fn caps_scrollback_in_snapshots() {
        let mut screen = TerminalScreen::new(8, 2, 3);
        screen.feed("l1\r\nl2\r\nl3\r\nl4\r\nl5\r\nl6");
        let snapshot = screen.snapshot();
        assert_eq!(snapshot.scrollback, ["l2", "l3", "l4"]);
        assert_eq!(snapshot.visible_grid, ["l5", "l6"]);
    }

    #[test]
    fn sanitizes_malformed_utf8_bytes() {
        let mut screen = TerminalScreen::new(20, 2, 10);
        screen.feed(&crate::screen_text::decode_input(&[
            0x6f, 0x6b, 0x20, 0xe2, 0x28, 0xa1,
        ]));
        let row = &screen.snapshot().visible_grid[0];
        assert_eq!(row, "ok \u{fffd}(\u{fffd}");
        assert!(!row.contains('\0'));
    }

    #[test]
    fn orders_resize_replay_between_feeds() {
        let mut screen = TerminalScreen::new(6, 4, 10);
        screen.feed("abcdef");
        screen.resize(3, 4);
        screen.feed("ghi");
        let snapshot = screen.snapshot();
        assert_eq!(snapshot.cols, 3);
        assert_eq!(snapshot.visible_grid, ["abc", "def", "ghi", ""]);
    }

    #[test]
    fn bounds_resize_replay_history_in_long_sessions() {
        let mut screen = TerminalScreen::new(12, 2, 2);
        for index in 0..1200 {
            screen.feed(&format!("line-{index:04}\r\n"));
        }
        assert!(screen.history_length <= 4096);
        assert_eq!(
            screen.history_length,
            screen
                .history
                .iter()
                .map(|chunk| utf16_len(&chunk.text))
                .sum::<usize>()
        );
        // Plain CR+LF output beyond budget stays lazy without materializing vt100::Parser.
        assert!(screen.parser.is_none());
        screen.resize(12, 2);
        let snapshot = screen.snapshot();
        assert_eq!(snapshot.visible_grid, ["line-1199", ""]);
        assert_eq!(snapshot.scrollback, ["line-1197", "line-1198"]);
    }

    #[test]
    fn trims_an_oversized_chunk_to_the_replay_cap() {
        // A 10x3 screen with 10 scrollback rows has the 4,096-unit minimum budget.
        let mut screen = TerminalScreen::new(10, 3, 10);
        screen.feed(&format!("{}\n", "y".repeat(9_999)));
        assert_eq!(screen.history.len(), 1);
        assert_eq!(screen.history_length, 4096);
        assert!(screen.history[0].text.ends_with("y\n"));
        // A later chunk evicts the whole trimmed chunk once both no longer fit.
        screen.feed(&"z".repeat(100));
        assert_eq!(screen.history.len(), 1);
        assert_eq!(screen.history_length, 100);
    }

    #[test]
    fn replay_budget_is_fixed_at_construction_and_zero_keeps_dimensions() {
        let mut screen = TerminalScreen::new(10, 3, 10);
        screen.resize(300, 80);
        assert_eq!(screen.max_replay_history_length, 4096);
        screen.resize(0, 0);
        let snapshot = screen.snapshot();
        assert_eq!((snapshot.cols, snapshot.rows), (300, 80));
        let empty = TerminalScreen::new(0, 0, 0).snapshot();
        assert_eq!((empty.cols, empty.rows), (80, 24));
    }

    #[test]
    fn resize_without_history_starts_a_blank_terminal_at_the_new_geometry() {
        let mut screen = TerminalScreen::new(10, 2, 0);
        screen.resize(5, 3);
        let snapshot = screen.snapshot();
        assert_eq!((snapshot.cols, snapshot.rows), (5, 3));
        assert_eq!(snapshot.visible_grid, ["", "", ""]);
        assert_eq!(snapshot.cursor, (0, 0));
    }

    #[test]
    fn matches_base_for_alternate_screen_beyond_buffer_limit() {
        let mut lazy = TerminalScreen::new(20, 4, 4);
        let mut eager = EagerTerminalScreen::new(20, 4, 4);

        let setup = "primary-top\r\nprimary-mid\r\n\x1b[?1049hALT-HEADER\r\n";
        lazy.feed(setup);
        eager.feed(setup);

        // Push well past the 4,096 UTF-16 replay cap while staying in alternate screen.
        for i in 0..600 {
            let line = format!("\x1b[2;1Halt-tick-{i:04}   ");
            lazy.feed(&line);
            eager.feed(&line);
        }
        assert_eq!(lazy.snapshot(), eager.snapshot());

        // Leave alternate screen and verify primary screen was preserved by checkpointing.
        let leave = "\x1b[?1049lafter-alt";
        lazy.feed(leave);
        eager.feed(leave);
        assert_eq!(lazy.snapshot(), eager.snapshot());

        // Resize after exceeding the replay cap matches base replay semantics.
        lazy.resize(15, 3);
        eager.resize(15, 3);
        assert_eq!(lazy.snapshot(), eager.snapshot());
    }

    #[test]
    fn matches_base_for_scroll_regions_beyond_buffer_limit() {
        let mut lazy = TerminalScreen::new(24, 5, 5);
        let mut eager = EagerTerminalScreen::new(24, 5, 5);

        let header = "FIXED-HEADER\r\n\x1b[2;4r\x1b[5;1HFIXED-FOOTER\x1b[2;1H";
        lazy.feed(header);
        eager.feed(header);

        for i in 0..600 {
            let line = format!("scroll-body-{i:04}\r\n");
            lazy.feed(&line);
            eager.feed(&line);
        }
        let lazy_snap = lazy.snapshot();
        let eager_snap = eager.snapshot();
        assert_eq!(lazy_snap, eager_snap);
        assert_eq!(lazy_snap.visible_grid[0], "FIXED-HEADER");
        assert_eq!(lazy_snap.visible_grid[4], "FIXED-FOOTER");
    }

    #[test]
    fn matches_base_for_split_escape_sequences_and_utf8_across_trim_boundaries() {
        let mut lazy = TerminalScreen::new(16, 4, 4);
        let mut eager = EagerTerminalScreen::new(16, 4, 4);

        // Split escape sequence entering a scroll region, followed by enough output to evict it.
        let split_seq = ["top\r\n", "\x1b", "[", "2", ";", "4", "r", "\x1b[2;1H"];
        for part in split_seq {
            lazy.feed(part);
            eager.feed(part);
        }
        for i in 0..400 {
            let chunk = format!("row-{i:03} 😀 \u{fffd}\r\n");
            lazy.feed(&chunk);
            eager.feed(&chunk);
        }
        // Split SGR + cursor move at the tail.
        for part in ["\x1b", "[31", "m", "red", "\x1b", "[1;5", "H", "X"] {
            lazy.feed(part);
            eager.feed(part);
        }
        assert_eq!(lazy.snapshot(), eager.snapshot());
    }

    #[test]
    fn matches_base_for_lf_only_output_beyond_buffer_limit() {
        // Without CR, vt100 staircases columns on LF; trimming must checkpoint rather than
        // resetting the column to 0.
        let mut lazy = TerminalScreen::new(17, 4, 4);
        let mut eager = EagerTerminalScreen::new(17, 4, 4);

        for i in 0..600 {
            let chunk = format!("l{i:04}\n");
            lazy.feed(&chunk);
            eager.feed(&chunk);
        }
        assert_eq!(lazy.snapshot(), eager.snapshot());
    }

    #[test]
    fn matches_base_for_sgr_colored_stream_beyond_buffer_limit_without_checkpointing() {
        let mut lazy = TerminalScreen::new(40, 6, 10);
        let mut eager = EagerTerminalScreen::new(40, 6, 10);

        for i in 0..800 {
            let chunk = format!("\x1b[32mPASS\x1b[0m test_{i:04} \x1b[1;34mok\x1b[m\r\n");
            lazy.feed(&chunk);
            eager.feed(&chunk);
        }
        // Complete SGR + CR+LF keeps the parser completely unmaterialized during ingestion.
        assert!(lazy.parser.is_none());
        assert_eq!(lazy.snapshot(), eager.snapshot());
    }

    #[test]
    fn matches_base_for_oversized_single_chunks_and_interleaved_resizes() {
        // Case 1: oversized plain CR+LF chunk (fast path).
        let mut lazy = TerminalScreen::new(20, 4, 4);
        let mut eager = EagerTerminalScreen::new(20, 4, 4);
        let mut big_crlf = String::new();
        for i in 0..1000 {
            big_crlf.push_str(&format!("line-{i:04}\r\n"));
        }
        lazy.feed(&big_crlf);
        eager.feed(&big_crlf);
        assert!(lazy.parser.is_none());
        assert_eq!(lazy.snapshot(), eager.snapshot());

        // Case 2: oversized chunk without CR (must checkpoint before trimming).
        let mut lazy2 = TerminalScreen::new(10, 3, 10);
        let mut eager2 = EagerTerminalScreen::new(10, 3, 10);
        let big_no_cr = format!("{}\n", "y".repeat(9_999));
        lazy2.feed(&big_no_cr);
        eager2.feed(&big_no_cr);
        lazy2.feed(&"z".repeat(100));
        eager2.feed(&"z".repeat(100));
        assert_eq!(lazy2.snapshot(), eager2.snapshot());

        // Case 3: resizes at multiple points (before snapshot, after snapshot, after trim).
        let mut lazy3 = TerminalScreen::new(12, 4, 6);
        let mut eager3 = EagerTerminalScreen::new(12, 4, 6);
        lazy3.feed("abcdefghijklmno\r\n123456\r\n");
        eager3.feed("abcdefghijklmno\r\n123456\r\n");
        lazy3.resize(6, 5);
        eager3.resize(6, 5);
        lazy3.feed("tail-after-resize\r\n");
        eager3.feed("tail-after-resize\r\n");
        assert_eq!(lazy3.snapshot(), eager3.snapshot());
        lazy3.resize(10, 3);
        eager3.resize(10, 3);
        for i in 0..500 {
            let s = format!("r{i:03}\r\n");
            lazy3.feed(&s);
            eager3.feed(&s);
        }
        lazy3.resize(8, 4);
        eager3.resize(8, 4);
        assert_eq!(lazy3.snapshot(), eager3.snapshot());
    }

    #[test]
    fn matches_base_for_saved_cursor_beyond_buffer_limit() {
        let mut lazy = TerminalScreen::new(20, 4, 4);
        let mut eager = EagerTerminalScreen::new(20, 4, 4);

        // Save cursor at (1, 5), then flood > 4,096 chars, then restore cursor and overwrite.
        let save = "\x1b[2;6H\x1b7start\r\n";
        lazy.feed(save);
        eager.feed(save);
        for i in 0..500 {
            let line = format!("fill-{i:04}\r\n");
            lazy.feed(&line);
            eager.feed(&line);
        }
        let restore = "\x1b8RESTORED";
        lazy.feed(restore);
        eager.feed(restore);
        assert_eq!(lazy.snapshot(), eager.snapshot());
    }

    #[test]
    fn matches_base_for_tab_stops_wrap_pending_modes_title_and_wide_chars_at_edge() {
        // 1. Custom tab stops / clear tab stops + wrap pending + autowrap mode + title + wide chars.
        let mut lazy = TerminalScreen::new(10, 4, 4);
        let mut eager = EagerTerminalScreen::new(10, 4, 4);
        let setup = "\x1b]0;build-title\x07\x1b[3g\x1b[1;5H\x1bH\x1b[?7l";
        lazy.feed(setup);
        eager.feed(setup);
        for i in 0..500 {
            let chunk = format!("012345678\u{4e2d}\t{i:03}\r\n");
            lazy.feed(&chunk);
            eager.feed(&chunk);
        }
        assert_screens_match(&mut lazy, &mut eager, "modes-tabs-title-wide");

        // 2. Wrap pending at right edge + CJK/emoji wide char at col `cols - 1` on fast path.
        let mut lazy2 = TerminalScreen::new(9, 4, 4);
        let mut eager2 = EagerTerminalScreen::new(9, 4, 4);
        lazy2.feed("\x1b[38;5;208m");
        eager2.feed("\x1b[38;5;208m");
        for i in 0..500 {
            // 8 ASCII bytes + 2-col wide char at col 8 triggers wrap at edge.
            let chunk = format!("12345678漢\r\n12345678😀{i:03}\r\n");
            lazy2.feed(&chunk);
            eager2.feed(&chunk);
        }
        assert_screens_match(&mut lazy2, &mut eager2, "wide-at-edge-fast-path");

        // 3. Unbounded SGR changes without reset (exercises `compact_sgr` > 256 bytes).
        let mut lazy3 = TerminalScreen::new(20, 4, 4);
        let mut eager3 = EagerTerminalScreen::new(20, 4, 4);
        for i in 0u16..500 {
            let r = (i * 37) % 256;
            let g = (i * 73) % 256;
            let b = (i * 19) % 256;
            let chunk = format!("\x1b[38;2;{r};{g};{b}m\x1b[1mline-{i:03}\r\n");
            lazy3.feed(&chunk);
            eager3.feed(&chunk);
        }
        assert!(lazy3.parser.is_none());
        assert_screens_match(&mut lazy3, &mut eager3, "sgr-compaction-no-reset");
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn range(&mut self, upper: usize) -> usize {
            usize::try_from((self.next() >> 16) % (upper as u64)).unwrap_or(0)
        }
    }

    fn run_randomised_comparison(seed: u64, allow_non_sgr_escapes: bool, plant_mistake: bool) {
        let mut rng = Lcg(seed);
        let init_cols = (6 + rng.range(16)) as u16;
        let init_rows = (2 + rng.range(5)) as u16;
        let scrollback = rng.range(6);
        let mut lazy = TerminalScreen::new(init_cols, init_rows, scrollback);
        let mut eager = EagerTerminalScreen::new(init_cols, init_rows, scrollback);
        // Use a small replay cap so trimming and checkpointing happen frequently.
        let small_cap = 160 + rng.range(160);
        lazy.max_replay_history_length = small_cap;
        eager.max_replay_history_length = small_cap;

        let sgr_tokens = [
            "\x1b[31m",
            "\x1b[1;32m",
            "\x1b[38;5;196m",
            "\x1b[48;5;235m",
            "\x1b[38;2;10;200;150m",
            "\x1b[48;2;40;50;60m",
            "\x1b[7m",
            "\x1b[2;3;4m",
            "\x1b[0;34m",
            "\x1b[0m",
            "\x1b[m",
        ];
        let text_tokens = [
            "abc",
            "hello world",
            "0123456789",
            "漢字",
            "😀🚀",
            "\u{fffd}",
            "\r\n",
            "\n",
            "\r",
            "\t",
            "\x08",
        ];
        let ctrl_tokens = [
            "\x1b[2;1H",
            "\x1b[1;4H",
            "\x1b[2K",
            "\x1b[K",
            "\x1b[A",
            "\x1b[B",
            "\x1b[C",
            "\x1b[D",
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1b[2;4r",
            "\x1b[r",
            "\x1b7",
            "\x1b8",
            "\x1b[?7l",
            "\x1b[?7h",
            "\x1b]0;win-title\x07",
            "\x0e",
            "\x0f",
        ];

        for step in 0..220 {
            let mut stream = String::new();
            let pieces = 1 + rng.range(10);
            for _ in 0..pieces {
                let kind = rng.range(100);
                if kind < 55 {
                    stream.push_str(text_tokens[rng.range(text_tokens.len())]);
                } else if kind < 85 || !allow_non_sgr_escapes {
                    stream.push_str(sgr_tokens[rng.range(sgr_tokens.len())]);
                } else {
                    stream.push_str(ctrl_tokens[rng.range(ctrl_tokens.len())]);
                }
            }

            // Split the generated stream at arbitrary UTF-8 character boundaries so escape
            // sequences, multibyte chars, and CR/LF pairs are split across feeds.
            let mut start = 0;
            while start < stream.len() {
                let remaining = &stream[start..];
                let char_count = remaining.chars().count();
                let take_chars = if rng.range(4) == 0 {
                    1 + rng.range(char_count.min(4))
                } else {
                    char_count
                };
                let cut = remaining
                    .char_indices()
                    .nth(take_chars)
                    .map_or(remaining.len(), |(idx, _)| idx);
                let chunk = &remaining[..cut];
                lazy.feed(chunk);
                eager.feed(chunk);
                start += cut;
            }

            if plant_mistake && step == 40 {
                // Plant a deliberate bug: drop carried SGR or alter pen state.
                lazy.carried_sgr.clear();
                lazy.feed("\x1b[35m");
            }

            if rng.range(18) == 0 {
                let new_cols = (5 + rng.range(18)) as u16;
                let new_rows = (2 + rng.range(6)) as u16;
                lazy.resize(new_cols, new_rows);
                eager.resize(new_cols, new_rows);
            }

            if step % 7 == 0 {
                assert_screens_match(&mut lazy, &mut eager, &format!("seed={seed} step={step}"));
            }
        }
        assert_screens_match(&mut lazy, &mut eager, &format!("seed={seed} final"));
    }

    #[test]
    fn matches_base_for_randomised_terminal_streams() {
        for seed in 1u64..=6 {
            run_randomised_comparison(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), true, false);
        }
        for seed in 7u64..=12 {
            run_randomised_comparison(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), false, false);
        }
    }

    #[test]
    fn randomised_comparison_catches_planted_mistake() {
        let caught = std::panic::catch_unwind(|| {
            run_randomised_comparison(7u64.wrapping_mul(0x9e37_79b9_7f4a_7c15), false, true);
        });
        assert!(
            caught.is_err(),
            "randomised comparison must fail when a mistake is planted"
        );
    }

    #[test]
    fn benchmark_before_after_lazy_vs_eager() {
        // Committed micro-benchmark timing EagerTerminalScreen (before) vs TerminalScreen (after)
        // in a single run for both plain and realistic coloured build output, asserting full
        // screen equivalence.
        let plain_chunk = "y\r\n".repeat(1_365); // ~4 KiB per PTY read
        let colored_line = concat!(
            "\x1b[1;32m   Compiling\x1b[0m maho-ext-terminal v0.1.0\r\n",
            "\x1b[1;33mwarning\x1b[0m: unused item in \x1b[36msrc/screen.rs:42\x1b[0m\r\n",
            "\x1b[38;5;39mtest\x1b[0m screen::tests::ok ... \x1b[1;32mok\x1b[0m\r\n",
        );
        let colored_chunk = colored_line.repeat(24);
        let chunks = 250;

        for (label, chunk) in [("plain", &plain_chunk), ("colored_build", &colored_chunk)] {
            let total_bytes = chunk.len() * chunks;

            let t0 = Instant::now();
            let mut eager = EagerTerminalScreen::new(120, 40, 1_000);
            for _ in 0..chunks {
                eager.feed(chunk);
            }
            let eager_feed = t0.elapsed();
            let t1 = Instant::now();
            let eager_snap = eager.snapshot();
            let eager_snap_time = t1.elapsed();

            let t2 = Instant::now();
            let mut lazy = TerminalScreen::new(120, 40, 1_000);
            for _ in 0..chunks {
                lazy.feed(chunk);
            }
            let lazy_feed = t2.elapsed();
            let t3 = Instant::now();
            let lazy_snap = lazy.snapshot();
            let lazy_snap_time = t3.elapsed();

            assert_eq!(lazy_snap, eager_snap);
            assert_screens_match(&mut lazy, &mut eager, label);
            eprintln!(
                "screen_bench[{label}] ({total_bytes} B): eager feed={eager_feed:?} snap={eager_snap_time:?} | lazy feed={lazy_feed:?} snap={lazy_snap_time:?}"
            );
        }
    }

    #[test]
    #[ignore = "1 GB throughput and first-snapshot benchmark; run explicitly with --ignored --nocapture"]
    fn benchmark_1gb_output_and_first_snapshot() {
        let target_bytes: usize = 1024 * 1024 * 1024; // 1 GiB
        let plain_chunk = "y\r\n".repeat(21_845); // ~64 KiB per feed
        let colored_line = concat!(
            "\x1b[1;32m   Compiling\x1b[0m maho-ext-terminal v0.1.0\r\n",
            "\x1b[1;33mwarning\x1b[0m: unused item in \x1b[36msrc/screen.rs:42\x1b[0m\r\n",
            "\x1b[38;5;39mtest\x1b[0m screen::tests::ok ... \x1b[1;32mok\x1b[0m\r\n",
        );
        let colored_chunk = colored_line.repeat(384); // ~64 KiB per feed

        for (label, chunk) in [("plain", &plain_chunk), ("colored_build", &colored_chunk)] {
            let iters = target_bytes / chunk.len();
            let actual_bytes = iters * chunk.len();

            let t0 = Instant::now();
            let mut lazy = TerminalScreen::new(120, 40, 1_000);
            for _ in 0..iters {
                lazy.feed(chunk);
            }
            let feed_elapsed = t0.elapsed();
            assert!(lazy.parser.is_none());

            let t1 = Instant::now();
            let snap = lazy.snapshot();
            let first_snap_elapsed = t1.elapsed();

            assert_eq!(snap.rows, 40);
            assert_eq!(snap.cols, 120);
            assert_eq!(snap.scrollback.len(), 1_000);
            let throughput_mbs =
                (actual_bytes as f64) / (1024.0 * 1024.0) / feed_elapsed.as_secs_f64();
            eprintln!(
                "bench_1gb[{label}]: bytes={actual_bytes} feed={feed_elapsed:?} ({throughput_mbs:.1} MiB/s) first_snapshot={first_snap_elapsed:?}"
            );
        }
    }
}
