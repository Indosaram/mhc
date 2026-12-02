//! StdinBuffer buffers input and emits complete sequences (port of senpi `stdin-buffer.ts`).
//!
//! Stdin chunks can split escape sequences (e.g. SGR mouse `\x1b[<35;20;5m` arriving as
//! `\x1b`, `[<35`, `;20;5m`); the buffer accumulates until a sequence is complete.
//!
//! senpi drives its flush timer with `setTimeout`/`Date.now()`. Here time is an injected
//! [`Clock`]: the owner asks [`StdinBuffer::deadline`] when the pending timer fires and calls
//! [`StdinBuffer::fire_timer`] at or after it. Events are returned instead of emitted.
//!
//! Based on code from OpenTUI (https://github.com/anomalyco/opentui)
//! MIT License - Copyright (c) 2025 opentui

use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Instant;

use regex::Regex;

use crate::escape_window::is_stale_escape;

const ESC: &str = "\x1b";
const DEFAULT_SEQUENCE_TIMEOUT_MS: u64 = 50;
const DEFAULT_ESCAPE_TIMEOUT_MS: u64 = 50;
const BRACKETED_PASTE_START: &str = "\x1b[200~";
const BRACKETED_PASTE_END: &str = "\x1b[201~";
const PASTE_IDLE_MS: u64 = 2_000;
const MAX_PASTE_BYTES: usize = 8 * 1024 * 1024;
const MOUSE_FRAGMENT_MAX_LEN: usize = 64;
const MOUSE_FRAGMENT_GRACE_MS: u64 = 750;
const DEFAULT_BURST_WINDOW_MS: u64 = 20;

/// Millisecond clock; tests inject a manual one.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Monotonic wall clock used outside tests.
pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdinEvent {
    Data(String),
    Paste(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Completeness {
    Complete,
    Incomplete,
    NotEscape,
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn is_complete_sequence(data: &str) -> Completeness {
    if !data.starts_with(ESC) {
        return Completeness::NotEscape;
    }
    if data.len() == 1 {
        return Completeness::Incomplete;
    }
    let after_esc = &data[1..];
    if after_esc.starts_with('[') {
        if after_esc.starts_with("[M") {
            // Old-style mouse: ESC [ M + 3 bytes.
            return if utf16_len(data) >= 6 {
                Completeness::Complete
            } else {
                Completeness::Incomplete
            };
        }
        return is_complete_csi_sequence(data);
    }
    if after_esc.starts_with(']') {
        return is_complete_osc_sequence(data);
    }
    if after_esc.starts_with('P') || after_esc.starts_with('_') {
        return ends_with_st(data);
    }
    if after_esc.starts_with('O') {
        return if utf16_len(after_esc) >= 2 {
            Completeness::Complete
        } else {
            Completeness::Incomplete
        };
    }
    Completeness::Complete
}

static SGR_MOUSE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^<[0-9]+;[0-9]+;[0-9]+[Mm]$").expect("valid regex"));

fn is_complete_csi_sequence(data: &str) -> Completeness {
    if utf16_len(data) < 3 {
        return Completeness::Incomplete;
    }
    let payload = &data[2..];
    let Some(last_char) = payload.chars().next_back() else {
        return Completeness::Incomplete;
    };
    if ('\x40'..='\x7e').contains(&last_char) {
        if payload.starts_with('<') {
            if SGR_MOUSE_REGEX.is_match(payload) {
                return Completeness::Complete;
            }
            if last_char == 'M' || last_char == 'm' {
                let inner = &payload[1..payload.len() - 1];
                let parts: Vec<&str> = inner.split(';').collect();
                if parts.len() == 3
                    && parts
                        .iter()
                        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                {
                    return Completeness::Complete;
                }
            }
            return Completeness::Incomplete;
        }
        return Completeness::Complete;
    }
    Completeness::Incomplete
}

fn is_complete_osc_sequence(data: &str) -> Completeness {
    if data.ends_with("\x1b\\") || data.ends_with('\x07') {
        Completeness::Complete
    } else {
        Completeness::Incomplete
    }
}

fn ends_with_st(data: &str) -> Completeness {
    if data.ends_with("\x1b\\") {
        Completeness::Complete
    } else {
        Completeness::Incomplete
    }
}

static UNMODIFIED_KITTY_PRINTABLE_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\x1b\[([0-9]+)(?::[0-9]*)?(?::[0-9]+)?u$").expect("valid regex")
});

fn parse_unmodified_kitty_printable_codepoint(sequence: &str) -> Option<u64> {
    let m = UNMODIFIED_KITTY_PRINTABLE_REGEX.captures(sequence)?;
    let codepoint = m[1].parse::<u64>().unwrap_or(u64::MAX);
    (codepoint >= 32).then_some(codepoint)
}

struct Extracted {
    sequences: Vec<String>,
    remainder: String,
}

fn extract_complete_sequences(buffer: &str) -> Extracted {
    let mut sequences = Vec::new();
    let mut pos = 0;
    while pos < buffer.len() {
        let remaining = &buffer[pos..];
        if remaining.starts_with(ESC) {
            let mut boundaries = remaining
                .char_indices()
                .map(|(i, _)| i)
                .skip(1)
                .chain([remaining.len()]);
            let mut consumed = None;
            for seq_end in boundaries.by_ref() {
                let candidate = &remaining[..seq_end];
                match is_complete_sequence(candidate) {
                    Completeness::Complete => {
                        // WezTerm sends Escape press as raw ESC and its release as CSI-u, so
                        // `\x1b\x1b[27;...u` must split as ESC + a new sequence, not a meta key.
                        if candidate == "\x1b\x1b"
                            && remaining[seq_end..].starts_with(['[', ']', 'O', 'P', '_'])
                        {
                            sequences.push(ESC.to_string());
                            consumed = Some(1);
                            break;
                        }
                        sequences.push(candidate.to_string());
                        consumed = Some(seq_end);
                        break;
                    }
                    Completeness::Incomplete => {}
                    Completeness::NotEscape => {
                        sequences.push(candidate.to_string());
                        consumed = Some(seq_end);
                        break;
                    }
                }
            }
            match consumed {
                Some(n) => pos += n,
                None => {
                    return Extracted {
                        sequences,
                        remainder: remaining.to_string(),
                    };
                }
            }
        } else {
            let ch_len = remaining.chars().next().map_or(1, char::len_utf8);
            sequences.push(remaining[..ch_len].to_string());
            pos += ch_len;
        }
    }
    Extracted {
        sequences,
        remainder: String::new(),
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StdinBufferOptions {
    /// Max wait for an incomplete sequence such as CSI or mouse (default 50ms).
    pub timeout: Option<u64>,
    /// Max wait after a lone ESC before treating it as Escape (default 50ms).
    pub escape_timeout: Option<u64>,
    pub burst_window_ms: Option<u64>,
}

/// Incremental UTF-8 decoder with Node `StringDecoder` semantics: a truncated trailing
/// character is held back, invalid bytes decode to U+FFFD.
#[derive(Default)]
struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn write(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut rest: &[u8] = &self.pending;
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(err) => {
                    let (valid, after) = rest.split_at(err.valid_up_to());
                    out.push_str(std::str::from_utf8(valid).unwrap_or_default());
                    match err.error_len() {
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            rest = &after[bad..];
                        }
                        None => {
                            rest = after;
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        out
    }
}

/// Input chunk: already-decoded text or raw bytes from stdin.
pub enum StdinInput<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
}

impl<'a> From<&'a str> for StdinInput<'a> {
    fn from(value: &'a str) -> Self {
        Self::Text(value)
    }
}

impl<'a> From<&'a [u8]> for StdinInput<'a> {
    fn from(value: &'a [u8]) -> Self {
        Self::Bytes(value)
    }
}

pub struct StdinBuffer {
    buffer: String,
    deadline: Option<u64>,
    deadline_flushes_only: bool,
    timeout_ms: u64,
    escape_timeout_ms: u64,
    burst_window_ms: u64,
    last_input_at: Option<u64>,
    held_newline: String,
    held_newline_ends_paste: bool,
    last_burst_paste_at: Option<u64>,
    mouse_fragment_started_at: Option<u64>,
    discarding_mouse_fragment: bool,
    paste_mode: bool,
    discarding_paste: bool,
    paste_marker_len: usize,
    paste_buffer: String,
    pending_kitty_printable_codepoint: Option<u64>,
    decoder: Utf8Decoder,
    clock: Arc<dyn Clock>,
}

impl StdinBuffer {
    pub fn new(options: StdinBufferOptions) -> Self {
        Self::with_clock(options, Arc::new(SystemClock::default()))
    }

    pub fn with_clock(options: StdinBufferOptions, clock: Arc<dyn Clock>) -> Self {
        Self {
            buffer: String::new(),
            deadline: None,
            deadline_flushes_only: false,
            timeout_ms: options.timeout.unwrap_or(DEFAULT_SEQUENCE_TIMEOUT_MS),
            escape_timeout_ms: options.escape_timeout.unwrap_or(DEFAULT_ESCAPE_TIMEOUT_MS),
            burst_window_ms: options.burst_window_ms.unwrap_or(DEFAULT_BURST_WINDOW_MS),
            last_input_at: None,
            held_newline: String::new(),
            held_newline_ends_paste: false,
            last_burst_paste_at: None,
            mouse_fragment_started_at: None,
            discarding_mouse_fragment: false,
            paste_mode: false,
            discarding_paste: false,
            paste_marker_len: 0,
            paste_buffer: String::new(),
            pending_kitty_printable_codepoint: None,
            decoder: Utf8Decoder::default(),
            clock,
        }
    }

    /// Clock time (ms) at which the pending timer fires, if any.
    pub fn deadline(&self) -> Option<u64> {
        self.deadline
    }

    /// Runs the pending timer callback if its deadline has passed.
    pub fn fire_timer(&mut self) -> Vec<StdinEvent> {
        let Some(deadline) = self.deadline else {
            return Vec::new();
        };
        if self.clock.now_ms() < deadline {
            return Vec::new();
        }
        if self.paste_mode {
            self.expire_paste();
            return Vec::new();
        }
        let flush_only = self.deadline_flushes_only;
        self.deadline = None;
        if !self.held_newline.is_empty() {
            let mut events = Vec::new();
            self.release_held_newline(&mut events);
            if !self.buffer.is_empty() {
                let flushed = self.flush();
                for sequence in flushed {
                    self.emit_data_sequence(sequence, &mut events);
                }
            }
            return events;
        }
        let flushed = self.flush();
        let mut events = Vec::new();
        if !flush_only {
            for sequence in flushed {
                self.emit_data_sequence(sequence, &mut events);
            }
        }
        events
    }

    fn set_timer(&mut self, ms: u64, flush_only: bool) {
        self.deadline = Some(self.clock.now_ms().saturating_add(ms));
        self.deadline_flushes_only = flush_only;
    }

    pub fn process<'a>(&mut self, data: impl Into<StdinInput<'a>>) -> Vec<StdinEvent> {
        let mut events = Vec::new();
        self.process_into(data.into(), &mut events);
        events
    }

    fn process_into(&mut self, data: StdinInput<'_>, events: &mut Vec<StdinEvent>) {
        // The held line break's release timer (senpi `burstTimer`) survives a read that adds no
        // input (an empty decode of half a multibyte character, a dropped mouse fragment); the
        // sequence timer is cleared by every read.
        let held_release_deadline = if self.held_newline.is_empty() {
            None
        } else {
            self.deadline
        };
        if self.paste_mode && self.deadline.is_some_and(|d| self.clock.now_ms() >= d) {
            self.expire_paste();
        }
        if !self.paste_mode {
            self.deadline = None;
        }

        let mut decoded_from_buffer = false;
        let mut s: String = match data {
            StdinInput::Bytes(bytes) => {
                if !self.decoder.has_pending()
                    && bytes.len() == 1
                    && (0x80..0xc2).contains(&bytes[0])
                {
                    // Legacy meta: a high-bit byte is ESC + (byte - 128).
                    let mut s = String::from(ESC);
                    s.push(char::from(bytes[0] - 128));
                    s
                } else {
                    decoded_from_buffer = true;
                    self.decoder.write(bytes)
                }
            }
            StdinInput::Text(text) => text.to_string(),
        };

        if self.paste_mode {
            if !s.is_empty() {
                self.last_input_at = Some(self.clock.now_ms());
                self.consume_paste(&s, events);
            }
            return;
        }
        if s.is_empty() && self.buffer.is_empty() {
            if !decoded_from_buffer {
                self.emit_data_sequence(String::new(), events);
            }
            self.restore_held_release_deadline(held_release_deadline);
            return;
        }

        if self.discarding_mouse_fragment {
            let terminator = s.find(|c: char| ('\x40'..='\x7e').contains(&c));
            let escape_index = s.find(ESC);
            match (escape_index, terminator) {
                (Some(e), t) if t.is_none_or(|t| e < t) => s = s[e..].to_string(),
                (_, Some(t)) => s = s[t + 1..].to_string(),
                (_, None) => {
                    self.restore_held_release_deadline(held_release_deadline);
                    return;
                }
            }
            self.discarding_mouse_fragment = false;
        }
        let chunk_at = (!s.is_empty()).then(|| self.clock.now_ms());
        let burst_gap = chunk_at
            .zip(self.last_input_at)
            .map(|(now, last)| now.saturating_sub(last));
        if let Some(now) = chunk_at {
            self.last_input_at = Some(now);
        }
        if is_stale_escape(
            &self.buffer,
            burst_gap.map(|gap| gap as f64),
            self.escape_timeout_ms as f64,
        ) {
            self.buffer.clear();
            self.emit_data_sequence(ESC.to_string(), events);
        }
        self.buffer.push_str(&s);
        if !self.held_newline.is_empty() {
            // The clock decides, not timer delivery: a read outside the window means the held line
            // break was an Enter, even when its release timer has not fired yet (a stalled loop).
            if burst_gap.is_some_and(|gap| gap >= self.burst_window_ms) {
                self.release_held_newline(events);
            } else {
                self.buffer = format!("{}{}", self.held_newline, self.buffer);
                self.held_newline.clear();
                self.held_newline_ends_paste = false;
            }
        }

        if self.buffer.find(BRACKETED_PASTE_START).is_some() {
            self.held_newline.clear();
            self.held_newline_ends_paste = false;
        }

        if let Some(start_index) = self.buffer.find(BRACKETED_PASTE_START) {
            if start_index > 0 {
                let before = self.buffer[..start_index].to_string();
                let prefix = extract_complete_sequences(&before);
                for sequence in prefix.sequences {
                    self.emit_data_sequence(sequence, events);
                }
                if !prefix.remainder.is_empty() {
                    self.emit_data_sequence(prefix.remainder, events);
                }
            }
            self.pending_kitty_printable_codepoint = None;
            self.paste_mode = true;
            let chunk = std::mem::take(&mut self.buffer);
            self.consume_paste(&chunk[start_index + BRACKETED_PASTE_START.len()..], events);
            return;
        }

        if self.consume_unbracketed_burst(burst_gap, events) {
            return;
        }

        let result = extract_complete_sequences(&self.buffer);
        self.buffer = result.remainder;
        if self.buffer.starts_with("\x1b[<") {
            if self.mouse_fragment_started_at.is_none() {
                self.mouse_fragment_started_at = Some(self.clock.now_ms());
            }
            if utf16_len(&self.buffer) > MOUSE_FRAGMENT_MAX_LEN {
                self.buffer.clear();
                self.discarding_mouse_fragment = true;
            }
        } else {
            self.mouse_fragment_started_at = None;
        }

        for sequence in result.sequences {
            self.emit_data_sequence(sequence, events);
        }

        if !self.buffer.is_empty() {
            let ms = if self.buffer == ESC {
                self.escape_timeout_ms
            } else {
                self.timeout_ms
            };
            self.set_timer(ms, false);
        }
    }

    fn line_break_count(text: &str) -> usize {
        let mut count = 0;
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                count += 1;
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            } else if ch == '\n' {
                count += 1;
            }
        }
        count
    }

    fn consume_unbracketed_burst(
        &mut self,
        burst_gap: Option<u64>,
        events: &mut Vec<StdinEvent>,
    ) -> bool {
        let text = &self.buffer;
        if text.is_empty() || text.contains(ESC) || text.contains(BRACKETED_PASTE_START) {
            return false;
        }
        let breaks = Self::line_break_count(text);
        if breaks == 0 {
            return false;
        }
        let has_text = text.chars().any(|ch| ch != '\r' && ch != '\n');
        let mut seen_break = false;
        let mut newline_before_text = false;
        let mut previous_cr = false;
        for ch in text.chars() {
            if ch == '\r' || ch == '\n' {
                if ch == '\n' && previous_cr {
                    previous_cr = false;
                    continue;
                }
                seen_break = true;
            } else if seen_break {
                newline_before_text = true;
                break;
            }
            previous_cr = ch == '\r';
        }
        if (breaks >= 2 || newline_before_text) && has_text {
            let paste = std::mem::take(&mut self.buffer);
            self.last_burst_paste_at = self.last_input_at;
            events.push(StdinEvent::Paste(paste));
            return true;
        }
        let trailing_start = text
            .char_indices()
            .rev()
            .find(|(_, ch)| *ch != '\r' && *ch != '\n')
            .map_or(0, |(i, ch)| i + ch.len_utf8());
        if trailing_start == text.len() || burst_gap.is_none_or(|gap| gap >= self.burst_window_ms) {
            return false;
        }
        let head = self.buffer[..trailing_start].to_string();
        let trailing = self.buffer[trailing_start..].to_string();
        let ends_paste = self
            .last_burst_paste_at
            .zip(self.last_input_at)
            .is_some_and(|(paste, now)| now.saturating_sub(paste) < self.burst_window_ms);
        if head.is_empty() && !ends_paste {
            return false;
        }
        for ch in head.chars() {
            self.emit_data_sequence(ch.to_string(), events);
        }
        self.buffer.clear();
        self.held_newline = trailing;
        self.held_newline_ends_paste = ends_paste;
        self.set_timer(self.burst_window_ms, true);
        true
    }

    fn restore_held_release_deadline(&mut self, deadline: Option<u64>) {
        if deadline.is_some() && !self.held_newline.is_empty() {
            self.deadline = deadline;
            self.deadline_flushes_only = true;
        }
    }

    /// senpi `flush()`: releases a held line break (as a paste when it ends a burst paste,
    /// otherwise as data) and returns the remaining buffered sequences for the caller to emit.
    pub fn flush_with_events(&mut self) -> (Vec<StdinEvent>, Vec<String>) {
        let mut events = Vec::new();
        self.release_held_newline(&mut events);
        let sequences = self.flush();
        (events, sequences)
    }

    fn release_held_newline(&mut self, events: &mut Vec<StdinEvent>) {
        if self.held_newline.is_empty() {
            return;
        }
        let held = std::mem::take(&mut self.held_newline);
        let ends_paste = std::mem::replace(&mut self.held_newline_ends_paste, false);
        if ends_paste {
            events.push(StdinEvent::Paste(held));
        } else {
            for ch in held.chars() {
                self.emit_data_sequence(ch.to_string(), events);
            }
        }
    }

    fn expire_paste(&mut self) {
        if !self.discarding_paste {
            crate::process_stdio::stderr_write("Bracketed paste timed out; contents discarded.\n");
        }
        self.clear();
    }

    fn append_paste(&mut self, body: &str) {
        if self.discarding_paste {
            return;
        }
        if body.len() > MAX_PASTE_BYTES - self.paste_buffer.len() {
            crate::process_stdio::stderr_write(
                "Bracketed paste exceeded size limit; contents discarded.\n",
            );
            self.paste_buffer = String::new();
            // Drain until the end marker or inactivity: never replay the overflow as keys.
            self.discarding_paste = true;
        } else {
            self.paste_buffer.push_str(body);
        }
    }

    fn consume_paste(&mut self, chunk: &str, events: &mut Vec<StdinEvent>) {
        let marker = BRACKETED_PASTE_END;
        let pending = std::mem::take(&mut self.paste_marker_len);
        let remaining = &marker[pending..];
        let after = if pending != 0 && chunk.starts_with(remaining) {
            remaining.len()
        } else if pending != 0 && remaining.starts_with(chunk) {
            self.paste_marker_len = pending + chunk.len();
            self.set_timer(PASTE_IDLE_MS, false);
            return;
        } else {
            self.append_paste(&marker[..pending]);
            if let Some(i) = chunk.find(marker) {
                self.append_paste(&chunk[..i]);
                i + marker.len()
            } else {
                let suffix = (1..marker.len())
                    .rev()
                    .find(|&n| chunk.ends_with(&marker[..n]))
                    .unwrap_or(0);
                self.paste_marker_len = suffix;
                self.append_paste(&chunk[..chunk.len() - suffix]);
                self.set_timer(PASTE_IDLE_MS, false);
                return;
            }
        };
        if !self.discarding_paste {
            events.push(StdinEvent::Paste(std::mem::take(&mut self.paste_buffer)));
        }
        self.paste_mode = false;
        self.discarding_paste = false;
        self.deadline = None;
        if after < chunk.len() {
            self.process_into(StdinInput::Text(&chunk[after..]), events);
        }
    }

    fn emit_data_sequence(&mut self, sequence: String, events: &mut Vec<StdinEvent>) {
        let mut chars = sequence.chars();
        let raw_codepoint = match (chars.next(), chars.next()) {
            (Some(c), None) => Some(u64::from(u32::from(c))),
            _ => None,
        };
        if raw_codepoint.is_some() && raw_codepoint == self.pending_kitty_printable_codepoint {
            self.pending_kitty_printable_codepoint = None;
            return;
        }
        self.pending_kitty_printable_codepoint =
            parse_unmodified_kitty_printable_codepoint(&sequence);
        events.push(StdinEvent::Data(sequence));
    }

    pub fn flush(&mut self) -> Vec<String> {
        if self.paste_mode {
            return Vec::new();
        }
        self.deadline = None;
        if self.buffer.is_empty() {
            return Vec::new();
        }
        if self.buffer.starts_with("\x1b[<") {
            let now = self.clock.now_ms();
            let started = self.mouse_fragment_started_at.unwrap_or(now);
            let elapsed = now.saturating_sub(started);
            let remaining = MOUSE_FRAGMENT_GRACE_MS.saturating_sub(elapsed);
            if remaining > 0 && utf16_len(&self.buffer) <= MOUSE_FRAGMENT_MAX_LEN {
                self.set_timer(remaining, true);
            } else {
                self.buffer.clear();
                self.mouse_fragment_started_at = None;
                self.discarding_mouse_fragment = true;
            }
            return Vec::new();
        }
        let sequences = vec![std::mem::take(&mut self.buffer)];
        self.pending_kitty_printable_codepoint = None;
        sequences
    }

    pub fn clear(&mut self) {
        self.deadline = None;
        self.buffer.clear();
        self.last_input_at = None;
        self.held_newline.clear();
        self.held_newline_ends_paste = false;
        self.last_burst_paste_at = None;
        self.paste_mode = false;
        self.discarding_paste = false;
        self.paste_marker_len = 0;
        self.paste_buffer.clear();
        self.mouse_fragment_started_at = None;
        self.discarding_mouse_fragment = false;
        self.pending_kitty_printable_codepoint = None;
        self.decoder = Utf8Decoder::default();
    }

    pub fn get_buffer(&self) -> &str {
        &self.buffer
    }

    pub fn destroy(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
#[path = "stdin_buffer_tests.rs"]
mod tests;
