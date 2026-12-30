//! Streaming secret redactor for shell output (senpi `core/tools/secret-output-redactor.ts`).
//!
//! One redactor per output stream. `push` holds incomplete tokens; `finish` seals EOF.
//! `flush_idle` publishes ordinary fragments but retains their logical token for re-evaluation.

use base64::{
    Engine,
    alphabet::URL_SAFE,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use regex::Regex;
use std::sync::LazyLock;

const REDACTED: &str = "<redacted>";
const SECRET_PREFIXES: &str =
    "ghp_|gho_|ghr_|ghs_|ghu_|github_pat_|xoxa-|xoxb-|xoxp-|xoxo-|xoxr-|xoxs-|sk-ant-|sk-proj-|sk-";
/// Never release an undecided prefix to bound memory: an oversized token is redacted whole.
const MAX_TOKEN_CHARS: usize = 8192;
/// Cap retained buffer capacity after clearing so oversized spikes do not stay resident.
const RETAIN_CAPACITY_MAX: usize = 4096;

static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?:^|[^A-Za-z0-9])(?:{SECRET_PREFIXES})[A-Za-z0-9_./+~=-]+"
    ))
    .expect("prefix regex")
});
static STARTED_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?:^|[^A-Za-z0-9])(?:{SECRET_PREFIXES}|AKIA|AIza|eyJ)"
    ))
    .expect("started prefix regex")
});
static CLOUD_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^A-Za-z0-9])(?:AKIA[A-Z0-9]{16}|AIza[A-Za-z0-9_-]{35})")
        .expect("cloud key regex")
});
static JWT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9_-]+)\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*\.?$").expect("jwt regex")
});
static PRIVATE_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----$")
        .expect("pem header regex")
});
static PRIVATE_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----$").expect("pem end regex")
});

#[inline]
const fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'+' | b'~' | b'=' | b'-')
}

#[inline]
const fn is_token_byte_no_eq(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'+' | b'~' | b'-')
}

#[inline]
fn is_identifier(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes
        .first()
        .is_some_and(|&first| first.is_ascii_alphabetic() || first == b'_')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Exact ASCII equivalent of `(?i)(?:^|_)(?:KEY|TOKEN|SECRET|AUTH|AUTHORIZATION)$|PASSWORD`
/// for tokens that have already passed `is_identifier`.
#[inline]
fn is_secret_key(token: &str) -> bool {
    let bytes = token.as_bytes();
    let len = bytes.len();
    const SUFFIXES: &[&[u8]] = &[b"KEY", b"TOKEN", b"SECRET", b"AUTH", b"AUTHORIZATION"];
    for &suffix in SUFFIXES {
        let slen = suffix.len();
        if len >= slen
            && bytes[len - slen..].eq_ignore_ascii_case(suffix)
            && (len == slen || bytes[len - slen - 1] == b'_')
        {
            return true;
        }
    }
    len >= 8
        && bytes
            .windows(8)
            .any(|window| window.eq_ignore_ascii_case(b"PASSWORD"))
}

/// `^(?=.{8,}$)(?=.*[0-9_./+~=-])[A-Za-z0-9_./+~=-]+$`
#[inline]
fn is_bearer_value(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes.len() >= 8
        && bytes.iter().all(|&b| is_token_byte(b))
        && bytes.iter().any(|&b| {
            b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'/' | b'+' | b'~' | b'=' | b'-')
        })
}

fn is_jwt(token: &str) -> bool {
    let Some(header) = JWT.captures(token).and_then(|captures| captures.get(1)) else {
        return false;
    };
    let engine = GeneralPurpose::new(
        &URL_SAFE,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let Ok(bytes) = engine.decode(header.as_str()) else {
        return false;
    };
    matches!(
        serde_json::from_slice::<serde_json::Value>(&bytes),
        Ok(serde_json::Value::Object(map)) if map.get("alg").is_some_and(serde_json::Value::is_string)
    )
}

#[inline]
fn clear_reusable(buf: &mut String) {
    buf.clear();
    if buf.capacity() > RETAIN_CAPACITY_MAX {
        buf.shrink_to(RETAIN_CAPACITY_MAX);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Escape {
    Start,
    Charset,
    Csi,
    Osc,
    OscEnd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ValueState {
    Start,
    Bare,
    Quoted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pem {
    Header,
    Body,
}

// PERF-DIVERGENCE(senpi core/tools/secret-output-redactor.ts): upstream reads O(1) JS `.length`
// per char, reassigns token strings on every word boundary, and runs all three secret regexes per
// token; this port maintains O(1) incremental char counters (`token_chars`, `raw_token_chars`,
// `controls_chars`, `escape_chars`, `pem_tail_chars`), reuses buffers via `.clear()` with a
// capacity cap, bulk-scans contiguous ASCII runs in ground state, and gates `PREFIX`/`CLOUD_KEY`/
// `JWT` with a sound single-pass byte prefilter. Output and state transitions are byte-for-byte
// identical.
#[derive(Default)]
pub struct SecretOutputRedactor {
    token: String,
    token_chars: usize,
    raw_token: String,
    raw_token_chars: usize,
    controls: String,
    controls_chars: usize,
    escape: Option<Escape>,
    escape_text: String,
    escape_chars: usize,
    oversized: bool,
    bearer: bool,
    value: Option<ValueState>,
    quote: char,
    escaped: bool,
    pem: Option<Pem>,
    pem_tail: String,
    pem_tail_chars: usize,
    finished: bool,
}

impl SecretOutputRedactor {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    fn reset_token(&mut self) {
        clear_reusable(&mut self.token);
        self.token_chars = 0;
        clear_reusable(&mut self.raw_token);
        self.raw_token_chars = 0;
        clear_reusable(&mut self.controls);
        self.controls_chars = 0;
    }

    #[inline]
    fn push_char_stateful(&mut self, character: char, output: &mut String) {
        if let Some(escape) = self.escape {
            if escape == Escape::Osc || escape == Escape::OscEnd {
                if character == '\x07' || (escape == Escape::OscEnd && character == '\\') {
                    self.escape = None;
                } else {
                    self.escape = Some(if character == '\x1b' {
                        Escape::OscEnd
                    } else {
                        Escape::Osc
                    });
                }
                return;
            }
            self.escape_text.push(character);
            self.escape_chars += 1;
            if escape == Escape::Start && character == ']' {
                self.escape = Some(Escape::Osc);
                self.escape_text.clear();
                self.escape_chars = 0;
                return;
            }
            if escape == Escape::Start && character == '[' {
                self.escape = Some(Escape::Csi);
                return;
            }
            if escape == Escape::Start && matches!(character, '(' | ')' | '*' | '+') {
                self.escape = Some(Escape::Charset);
                return;
            }
            if escape == Escape::Start
                || escape == Escape::Charset
                || ('@'..='~').contains(&character)
                || self.escape_chars > 64
            {
                if self.pem.is_none() && self.value.is_none() {
                    if self.oversized {
                        output.push_str(&self.escape_text);
                    } else {
                        self.raw_token.push_str(&self.escape_text);
                        self.raw_token_chars += self.escape_chars;
                        self.controls.push_str(&self.escape_text);
                        self.controls_chars += self.escape_chars;
                    }
                    if self.raw_token_chars > MAX_TOKEN_CHARS {
                        self.reset_token();
                        self.oversized = true;
                        output.push_str(REDACTED);
                    }
                }
                self.escape = None;
                self.escape_text.clear();
                self.escape_chars = 0;
            }
            return;
        }
        if character == '\x1b' {
            self.escape = Some(Escape::Start);
            self.escape_text.clear();
            self.escape_text.push(character);
            self.escape_chars = 1;
            return;
        }
        if let Some(pem) = self.pem {
            self.pem_tail.push(character);
            self.pem_tail_chars += 1;
            if pem == Pem::Header {
                if character == '-' && self.pem_tail.ends_with("-----") {
                    if PRIVATE_HEADER.is_match(&self.pem_tail) {
                        output.push_str(REDACTED);
                        self.pem = Some(Pem::Body);
                    } else {
                        output.push_str(&self.pem_tail);
                        self.pem = None;
                    }
                    self.pem_tail.clear();
                    self.pem_tail_chars = 0;
                } else if self.pem_tail_chars > 128 || character == '\n' {
                    output.push_str(&self.pem_tail);
                    self.pem_tail.clear();
                    self.pem_tail_chars = 0;
                    self.pem = None;
                }
            } else {
                if self.pem_tail_chars > 128
                    && let Some(first) = self.pem_tail.chars().next()
                {
                    self.pem_tail.drain(..first.len_utf8());
                    self.pem_tail_chars -= 1;
                }
                if character == '-'
                    && self.pem_tail.ends_with("-----")
                    && PRIVATE_END.is_match(&self.pem_tail)
                {
                    self.pem_tail.clear();
                    self.pem_tail_chars = 0;
                    self.pem = None;
                }
            }
            return;
        }
        if let Some(mut value) = self.value {
            if value == ValueState::Start {
                if character == ' ' || character == '\t' {
                    output.push(character);
                    return;
                }
                if character == '"' || character == '\'' {
                    self.quote = character;
                    self.value = Some(ValueState::Quoted);
                    output.push(character);
                    output.push_str(REDACTED);
                    return;
                }
                value = ValueState::Bare;
                self.value = Some(ValueState::Bare);
                output.push_str(REDACTED);
            }
            if value == ValueState::Quoted {
                if character == '\n' || character == '\r' {
                    self.value = None;
                    self.escaped = false;
                    output.push(character);
                } else if self.escaped {
                    self.escaped = false;
                } else if character == '\\' {
                    self.escaped = true;
                } else if character == self.quote {
                    output.push(character);
                    self.value = None;
                }
                return;
            }
            if !(character.is_whitespace() || character == '\'' || character == '"') {
                return;
            }
            self.value = None;
        }
        if character == '=' && !self.bearer && !self.oversized && is_identifier(&self.token) {
            let secret = is_secret_key(&self.token);
            self.flush_token_into(output);
            output.push('=');
            if secret {
                self.value = Some(ValueState::Start);
            }
            return;
        }
        if character.is_ascii() && is_token_byte(character as u8) {
            if self.oversized {
                return;
            }
            self.token.push(character);
            self.token_chars += 1;
            self.raw_token.push(character);
            self.raw_token_chars += 1;
            if self.raw_token_chars > MAX_TOKEN_CHARS || self.token_chars > MAX_TOKEN_CHARS {
                self.reset_token();
                self.oversized = true;
                output.push_str(REDACTED);
            }
            return;
        }
        if self.token == "-----BEGIN" && character == ' ' {
            self.pem = Some(Pem::Header);
            self.pem_tail.clear();
            self.pem_tail.push_str(&self.token);
            self.pem_tail.push(character);
            self.pem_tail_chars = self.token_chars + 1;
            self.reset_token();
            return;
        }
        self.flush_token_into(output);
        output.push(character);
        if !character.is_whitespace() {
            self.bearer = false;
        }
    }

    pub fn push(&mut self, text: &str) -> String {
        if self.finished || text.is_empty() {
            return String::new();
        }
        let mut output = if text.len() >= 64 && !self.oversized && self.pem.is_none() {
            String::with_capacity(text.len())
        } else {
            String::new()
        };
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut i = 0;

        while i < len {
            // Non-ground states or non-ASCII bytes go through the exact char state machine.
            if self.escape.is_some() || self.pem.is_some() || self.value.is_some() {
                if let Some(character) = text[i..].chars().next() {
                    self.push_char_stateful(character, &mut output);
                    i += character.len_utf8();
                } else {
                    break;
                }
                continue;
            }

            let b = bytes[i];
            if b >= 0x80 {
                if let Some(character) = text[i..].chars().next() {
                    self.flush_token_into(&mut output);
                    output.push(character);
                    if !character.is_whitespace() {
                        self.bearer = false;
                    }
                    i += character.len_utf8();
                } else {
                    break;
                }
                continue;
            }

            if b == 0x1b {
                self.escape = Some(Escape::Start);
                self.escape_text.clear();
                self.escape_text.push('\x1b');
                self.escape_chars = 1;
                i += 1;
                continue;
            }

            if self.oversized {
                if is_token_byte(b) {
                    let mut end = i + 1;
                    while end < len && is_token_byte(bytes[end]) {
                        end += 1;
                    }
                    i = end;
                    continue;
                }
                // Oversized token ends at this non-token ASCII byte.
                self.oversized = false;
                self.bearer = false;
                let ch = b as char;
                output.push(ch);
                i += 1;
                continue;
            }

            if b == b'=' {
                if !self.bearer && is_identifier(&self.token) {
                    let secret = is_secret_key(&self.token);
                    self.flush_token_into(&mut output);
                    output.push('=');
                    if secret {
                        self.value = Some(ValueState::Start);
                    }
                } else {
                    self.token.push('=');
                    self.token_chars += 1;
                    self.raw_token.push('=');
                    self.raw_token_chars += 1;
                    if self.raw_token_chars > MAX_TOKEN_CHARS || self.token_chars > MAX_TOKEN_CHARS
                    {
                        self.reset_token();
                        self.oversized = true;
                        output.push_str(REDACTED);
                    }
                }
                i += 1;
                continue;
            }

            if is_token_byte_no_eq(b) {
                let mut end = i + 1;
                while end < len && is_token_byte_no_eq(bytes[end]) {
                    end += 1;
                }
                let run_len = end - i;
                let slice = &text[i..end];

                // Zero-copy fast path for a complete ordinary token bounded by a plain ASCII
                // delimiter in this chunk when no prior token prefix or controls are buffered.
                if self.token.is_empty()
                    && self.raw_token.is_empty()
                    && self.controls.is_empty()
                    && run_len <= MAX_TOKEN_CHARS
                    && end < len
                {
                    let delim = bytes[end];
                    if delim < 0x80
                        && delim != 0x1b
                        && delim != b'='
                        && !(delim == b' ' && slice == "-----BEGIN")
                    {
                        let secret = self.is_secret(slice);
                        self.bearer = !secret && slice.eq_ignore_ascii_case("Bearer");
                        if secret {
                            output.push_str(REDACTED);
                        } else {
                            output.push_str(slice);
                        }
                        let delim_char = delim as char;
                        output.push(delim_char);
                        if !delim_char.is_whitespace() {
                            self.bearer = false;
                        }
                        i = end + 1;
                        continue;
                    }
                }

                let max_current = self.raw_token_chars.max(self.token_chars);
                let remaining = MAX_TOKEN_CHARS.saturating_sub(max_current);
                if run_len > remaining {
                    self.reset_token();
                    self.oversized = true;
                    output.push_str(REDACTED);
                } else {
                    self.token.push_str(slice);
                    self.token_chars += run_len;
                    self.raw_token.push_str(slice);
                    self.raw_token_chars += run_len;
                }
                i = end;
                continue;
            }

            // Plain ASCII non-token byte (not `\x1b`, not `=`).
            if b == b' ' && self.token == "-----BEGIN" {
                self.pem = Some(Pem::Header);
                self.pem_tail.clear();
                self.pem_tail.push_str(&self.token);
                self.pem_tail.push(' ');
                self.pem_tail_chars = self.token_chars + 1;
                self.reset_token();
                i += 1;
                continue;
            }

            if !self.token.is_empty() || !self.raw_token.is_empty() {
                self.flush_token_into(&mut output);
            }

            // Bulk-copy contiguous plain ASCII delimiter runs.
            let mut end = i + 1;
            while end < len {
                let nb = bytes[end];
                if nb >= 0x80 || nb == 0x1b || is_token_byte(nb) {
                    break;
                }
                end += 1;
            }
            output.push_str(&text[i..end]);
            if self.bearer
                && bytes[i..end]
                    .iter()
                    .any(|&db| !(db as char).is_whitespace())
            {
                self.bearer = false;
            }
            i = end;
        }
        output
    }

    /// Publish ordinary prompts without treating the pause as a token boundary.
    /// Once a public credential prefix is present, withhold the token until it ends.
    pub fn flush_idle(&mut self) -> String {
        if self.finished || self.oversized {
            return String::new();
        }
        // A PEM opener has spaces: keep parsing it rather than suppressing only its
        // first word and accidentally releasing the following private-key body.
        if !self.token.is_empty() && "-----BEGIN".starts_with(&self.token) {
            return String::new();
        }
        if self.started_prefix_end().is_some() || self.is_secret(&self.token) {
            return String::new();
        }
        // Keep the logical token after publishing ordinary text: a following '=' still
        // needs its key, and a following credential prefix still needs its boundary.
        clear_reusable(&mut self.controls);
        self.controls_chars = 0;
        self.raw_token_chars = 0;
        std::mem::take(&mut self.raw_token)
    }

    pub fn finish(&mut self) -> String {
        if self.finished {
            return String::new();
        }
        self.finished = true;
        let mut output = if self.pem == Some(Pem::Header) {
            self.pem_tail_chars = 0;
            std::mem::take(&mut self.pem_tail)
        } else {
            self.pem_tail.clear();
            self.pem_tail_chars = 0;
            String::new()
        };
        self.flush_token_into(&mut output);
        output
    }

    fn is_secret(&self, token: &str) -> bool {
        if self.bearer && is_bearer_value(token) {
            return true;
        }
        let bytes = token.as_bytes();
        let len = bytes.len();
        if len < 4 {
            return false;
        }

        // Sound single-pass byte prefilter gating PREFIX, CLOUD_KEY, and JWT regexes.
        let mut may_prefix = false;
        let mut may_cloud = false;
        let mut dot_count: u8 = 0;
        let mut jwt_ok = len >= 17 && bytes[0] != b'.';

        for (idx, &b) in bytes.iter().enumerate() {
            match b {
                b'-' if !may_prefix && idx + 1 < len => {
                    let is_sk = idx >= 2
                        && bytes[idx - 2] == b's'
                        && bytes[idx - 1] == b'k'
                        && (idx == 2 || !bytes[idx - 3].is_ascii_alphanumeric());
                    let is_xox = idx >= 4
                        && bytes[idx - 4] == b'x'
                        && bytes[idx - 3] == b'o'
                        && bytes[idx - 2] == b'x'
                        && matches!(bytes[idx - 1], b'a' | b'b' | b'p' | b'o' | b'r' | b's')
                        && (idx == 4 || !bytes[idx - 5].is_ascii_alphanumeric());
                    if is_sk || is_xox {
                        may_prefix = true;
                    }
                }
                b'_' if !may_prefix && idx + 1 < len => {
                    let is_gh = idx >= 3
                        && bytes[idx - 3] == b'g'
                        && bytes[idx - 2] == b'h'
                        && matches!(bytes[idx - 1], b'p' | b'o' | b'r' | b's' | b'u')
                        && (idx == 3 || !bytes[idx - 4].is_ascii_alphanumeric());
                    let is_github_pat = idx >= 10
                        && &bytes[idx - 10..idx] == b"github_pat"
                        && (idx == 10 || !bytes[idx - 11].is_ascii_alphanumeric());
                    if is_gh || is_github_pat {
                        may_prefix = true;
                    }
                }
                b'A' if !may_cloud
                    && len >= 20
                    && (idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric())
                    && ((idx + 20 <= len && &bytes[idx..idx + 4] == b"AKIA")
                        || (idx + 39 <= len && &bytes[idx..idx + 4] == b"AIza")) =>
                {
                    may_cloud = true;
                }
                b'.' => {
                    dot_count = dot_count.saturating_add(1);
                    if dot_count > 3 {
                        jwt_ok = false;
                    }
                }
                b'/' | b'+' | b'~' | b'=' => {
                    jwt_ok = false;
                }
                _ => {}
            }
        }

        (may_prefix && PREFIX.is_match(token))
            || (may_cloud && CLOUD_KEY.is_match(token))
            || (jwt_ok && dot_count >= 2 && is_jwt(token))
    }

    fn started_prefix_end(&self) -> Option<usize> {
        if self.bearer && !self.token.is_empty() {
            return Some(0);
        }
        STARTED_PREFIX.find(&self.token).map(|found| found.end())
    }

    fn flush_token_into(&mut self, output: &mut String) {
        if self.oversized {
            self.oversized = false;
            self.bearer = false;
            return;
        }
        if self.token.is_empty() {
            output.push_str(&self.raw_token);
            self.reset_token();
            return;
        }
        let prefix_end = if self.finished {
            self.started_prefix_end()
        } else {
            None
        };
        let secret = prefix_end != Some(self.token.len()) && self.is_secret(&self.token);
        self.bearer = !secret && self.token.eq_ignore_ascii_case("Bearer");
        if secret {
            output.push_str(&self.controls);
            output.push_str(REDACTED);
        } else if let Some(prefix_end) = prefix_end {
            let published = self
                .token_chars
                .saturating_sub(self.raw_token_chars.saturating_sub(self.controls_chars));
            // `self.token` contains only ASCII bytes, so char offsets equal byte offsets.
            let prefix = &self.token[..prefix_end];
            output.push_str(&self.controls);
            if published < prefix.len() {
                output.push_str(&prefix[published..]);
            }
            output.push_str(REDACTED);
        } else {
            output.push_str(&self.raw_token);
        }
        self.reset_token();
    }
}

/// Per-stream redactor plus an incremental UTF-8 decoder (senpi's `{ redactor, decoder }` map entry).
#[derive(Default)]
pub struct RedactedStream {
    redactor: SecretOutputRedactor,
    pending: Vec<u8>,
}
impl RedactedStream {
    /// `TextDecoder.decode(data, { stream: true })`: holds an incomplete trailing sequence, U+FFFD for invalid bytes.
    fn decode(&mut self, data: &[u8]) -> String {
        self.pending.extend_from_slice(data);
        let mut decoded = String::new();
        let mut consumed = 0;
        while consumed < self.pending.len() {
            match std::str::from_utf8(&self.pending[consumed..]) {
                Ok(text) => {
                    decoded.push_str(text);
                    consumed = self.pending.len();
                }
                Err(error) => {
                    let end = consumed + error.valid_up_to();
                    decoded.push_str(&String::from_utf8_lossy(&self.pending[consumed..end]));
                    consumed = end;
                    if let Some(length) = error.error_len() {
                        decoded.push('\u{fffd}');
                        consumed += length;
                    } else {
                        break;
                    }
                }
            }
        }
        self.pending.drain(..consumed);
        decoded
    }
    /// `TextDecoder.decode()`: flush a dangling partial sequence as U+FFFD.
    fn finish_decoder(&mut self) -> String {
        let tail = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        tail
    }
}
impl RedactedStream {
    /// `redactor.push(decoder.decode(data, { stream: true }))`.
    pub fn push_bytes(&mut self, data: &[u8]) -> String {
        if self.pending.is_empty()
            && let Ok(text) = std::str::from_utf8(data)
        {
            return self.redactor.push(text);
        }
        let text = self.decode(data);
        self.redactor.push(&text)
    }
    /// `redactor.push(decoder.decode()) + redactor.finish()`.
    pub fn finish_stream(&mut self) -> String {
        let tail = self.finish_decoder();
        self.redactor.push(&tail) + &self.redactor.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic credentials assembled at runtime (senpi `bash-redaction-fixtures.ts` `secretOutputCases`).
    fn cases() -> Vec<(String, String, String)> {
        let b64url =
            |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text.as_bytes());
        let mut cases: Vec<(String, String, String)> = Vec::new();
        for (index, prefix) in [
            "ghp_",
            "gho_",
            "ghs_",
            "github_pat_",
            "xoxa-",
            "xoxb-",
            "xoxp-",
            "xoxo-",
            "xoxr-",
            "xoxs-",
            "sk-",
            "sk-ant-",
            "sk-proj-",
        ]
        .into_iter()
        .enumerate()
        {
            cases.push((
                format!("prefix {index}"),
                format!("{prefix}{}", "synthetic123".repeat(4)),
                "<redacted>".into(),
            ));
        }
        cases.push((
            "AWS".into(),
            format!("AKIA{}", "A1".repeat(8)),
            "<redacted>".into(),
        ));
        cases.push((
            "Google".into(),
            format!("AIza{}", "a".repeat(35)),
            "<redacted>".into(),
        ));
        cases.push((
            "JWT".into(),
            format!(
                "{}.{}.signature123",
                b64url(r#"{"alg":"HS256"}"#),
                b64url(r#"{"sub":"test"}"#)
            ),
            "<redacted>".into(),
        ));
        cases.push((
            "PEM".into(),
            format!(
                "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----",
                "c3ludGhldGljIGtleSBtYXRlcmlhbA=="
            ),
            "<redacted>".into(),
        ));
        cases.push((
            "Bearer".into(),
            "Bearer synthetic-value123".into(),
            "Bearer <redacted>".into(),
        ));
        for key in [
            "API_KEY",
            "ACCESS_TOKEN",
            "CLIENT_SECRET",
            "PASSWORD",
            "DB_PASSWORD_FILE",
            "HTTP_AUTHORIZATION",
        ] {
            cases.push((
                key.into(),
                format!("{key}=synthetic-value123"),
                format!("{key}=<redacted>"),
            ));
        }
        cases.push((
            "quoted assignment".into(),
            "DB_PASSWORD=\"synthetic multi word value\"".into(),
            "DB_PASSWORD=\"<redacted>\"".into(),
        ));
        cases
    }

    fn char_by_char(input: &str) -> String {
        let mut redactor = SecretOutputRedactor::new();
        let mut output: String = input
            .chars()
            .map(|c| redactor.push(&c.to_string()))
            .collect();
        output.push_str(&redactor.finish());
        output
    }

    #[test]
    fn redacts_every_fixture_whole_and_char_by_char() {
        for (name, input, expected) in cases() {
            let text = format!("{input} done\n");
            let want = format!("{expected} done\n");
            let mut redactor = SecretOutputRedactor::new();
            let whole = redactor.push(&text) + &redactor.finish();
            assert_eq!(whole, want, "whole {name}");
            assert_eq!(char_by_char(&text), want, "split {name}");
        }
    }

    #[test]
    fn redacted_output_is_stable_across_a_second_pass() {
        let input = cases()
            .into_iter()
            .map(|(_, _, expected)| expected)
            .collect::<Vec<_>>()
            .join("\n");
        let mut redactor = SecretOutputRedactor::new();
        assert_eq!(redactor.push(&input) + &redactor.finish(), input);
    }

    #[test]
    fn withholds_cloud_jwt_and_bearer_bodies_across_idle_pauses() {
        for name in ["AWS", "Google", "JWT", "Bearer"] {
            let (_, input, expected) = cases()
                .into_iter()
                .find(|case| case.0 == name)
                .expect("case");
            let split = if name == "JWT" {
                input.rfind('.').expect("dot")
            } else {
                input.len() - 1
            };
            let visible = if name == "Bearer" { "Bearer " } else { "" };
            let mut redactor = SecretOutputRedactor::new();
            assert_eq!(
                redactor.push(&input[..split]) + &redactor.flush_idle(),
                visible
            );
            assert_eq!(redactor.flush_idle(), "");
            assert_eq!(redactor.push(&input[split..]) + &redactor.flush_idle(), "");
            assert_eq!(
                visible.to_owned() + &redactor.push(" done\n") + &redactor.finish(),
                format!("{expected} done\n")
            );
        }
    }

    #[test]
    fn releases_ordinary_idle_fragments_verbatim() {
        for input in [
            "I", "e.g.", "git", "sk", "AI", "s", "g", "x", "A", "AK", "e",
        ] {
            let mut redactor = SecretOutputRedactor::new();
            assert_eq!(redactor.push(input) + &redactor.flush_idle(), input);
            assert_eq!(redactor.finish(), "");
        }
    }

    #[test]
    fn sanitizes_an_unfinished_public_prefix_at_eof() {
        for prefix in [
            "ghp_",
            "gho_",
            "ghs_",
            "ghu_",
            "ghr_",
            "github_pat_",
            "xoxa-",
            "xoxb-",
            "xoxp-",
            "xoxo-",
            "xoxr-",
            "xoxs-",
            "sk-",
            "sk-ant-",
            "sk-proj-",
            "AKIA",
            "AIza",
            "eyJ",
        ] {
            let mut redactor = SecretOutputRedactor::new();
            assert_eq!(redactor.push(prefix) + &redactor.flush_idle(), "");
            assert_eq!(redactor.finish(), format!("{prefix}<redacted>"));
        }
    }

    #[test]
    fn a_secret_assignment_body_is_never_published_at_idle_or_eof() {
        let mut redactor = SecretOutputRedactor::new();
        assert_eq!(redactor.push("API_KEY") + &redactor.flush_idle(), "API_KEY");
        assert_eq!(
            redactor.push("=synthetic") + &redactor.flush_idle(),
            "=<redacted>"
        );
        assert_eq!(
            redactor.push("-tail") + &redactor.flush_idle() + &redactor.finish(),
            ""
        );
    }

    #[test]
    fn author_metadata_is_not_an_auth_key() {
        let mut redactor = SecretOutputRedactor::new();
        let input = "GIT_AUTHOR_NAME=Jane Doe\nAUTH=private\nHTTP_AUTHORIZATION=private\n";
        assert_eq!(
            redactor.push(input) + &redactor.finish(),
            "GIT_AUTHOR_NAME=Jane Doe\nAUTH=<redacted>\nHTTP_AUTHORIZATION=<redacted>\n"
        );
    }

    #[test]
    fn bearer_requires_a_token_shaped_value() {
        let mut redactor = SecretOutputRedactor::new();
        let input = "the bearer of this\nBearer ordinary words\n";
        assert_eq!(redactor.push(input) + &redactor.finish(), input);
    }

    #[test]
    fn unclosed_quote_values_end_at_a_newline() {
        for quote in ['\'', '"'] {
            let input = format!("PASSWORD={quote}\nline2\nline3");
            assert_eq!(
                char_by_char(&input),
                format!("PASSWORD={quote}<redacted>\nline2\nline3")
            );
        }
    }

    #[test]
    fn quoted_assignment_survives_escaped_quotes_and_unquoted_punctuation() {
        assert_eq!(
            char_by_char("MY_SECRET=\"one \\\" two three\" after"),
            "MY_SECRET=\"<redacted>\" after"
        );
        let mut redactor = SecretOutputRedactor::new();
        assert_eq!(
            redactor.push("PASSWORD=synthetic,comma;tail/path after") + &redactor.finish(),
            "PASSWORD=<redacted> after"
        );
    }

    #[test]
    fn recognizes_tokens_across_ansi_and_discards_osc_payloads() {
        let token = cases().remove(0).1;
        let input = format!(
            "{}\x1b[31m{}\x1b[0m\n\x1b]0;{token}\x07done",
            &token[..2],
            &token[2..]
        );
        let output = char_by_char(&input);
        let plain = Regex::new(r"\x1b\[[0-9;]*m")
            .expect("regex")
            .replace_all(&output, "");
        assert_eq!(plain, "<redacted>\ndone");
    }

    #[test]
    fn consumes_the_full_charset_designation() {
        let token = cases().remove(0).1;
        for designator in ['(', ')', '*', '+'] {
            let control = format!("\x1b{designator}B\x1b[m");
            assert_eq!(
                char_by_char(&format!("{control}{token}\n")),
                format!("{control}<redacted>\n")
            );
        }
    }

    #[test]
    fn redacts_an_unterminated_pem_block_at_eof() {
        let input = "-----BEGIN RSA PRIVATE KEY-----\nc3ludGhldGljIGtleSBtYXRlcmlhbA==";
        let mut redactor = SecretOutputRedactor::new();
        assert_eq!(redactor.push(input) + &redactor.finish(), "<redacted>");
    }

    #[test]
    fn redacts_an_arbitrarily_large_undecided_token_without_a_suffix() {
        let mut redactor = SecretOutputRedactor::new();
        let mut output = String::new();
        for _ in 0..100 {
            output.push_str(&redactor.push(&"a".repeat(4096)));
        }
        output.push_str(&redactor.push("\nend"));
        output.push_str(&redactor.finish());
        assert_eq!(output, "<redacted>\nend");
        assert_eq!(redactor.finish(), "");
    }

    #[test]
    fn keeps_ordinary_text_and_unicode_unchanged() {
        let input = "build v1.2.3 /tmp/out.txt COUNT=12\n\u{65e5}\u{672c}\u{8a9e} \u{1f431}\n";
        assert_eq!(char_by_char(input), input);
    }

    #[test]
    fn redacts_padded_bearer_and_jwt_headers_with_whitespace() {
        let header =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{ "alg": "HS256" }"#);
        let input = format!("Bearer abc=def==\n{header}.payload.signature\n");
        assert_eq!(char_by_char(&input), "Bearer <redacted>\n<redacted>\n");
    }

    #[test]
    fn redacted_stream_decodes_split_utf8_incrementally() {
        let mut stream = RedactedStream::default();
        let bytes = "caf\u{e9}".as_bytes();
        let first = stream.push_bytes(&bytes[..4]);
        let second = stream.push_bytes(&bytes[4..]);
        assert_eq!(first + &second + &stream.finish_stream(), "caf\u{e9}");
    }

    fn run_chunked_bytes(input: &[u8], chunk_size: usize) -> String {
        let mut stream = RedactedStream::default();
        let mut out = String::new();
        for chunk in input.chunks(chunk_size) {
            out.push_str(&stream.push_bytes(chunk));
        }
        out.push_str(&stream.finish_stream());
        out
    }

    #[test]
    fn byte_for_byte_parity_across_1b_7b_4kb_chunk_splits() {
        let b64url =
            |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text.as_bytes());
        let jwt = format!(
            "{}.{}.sig_tail.",
            b64url(r#"{"alg":"RS256","typ":"JWT"}"#),
            b64url(r#"{"sub":"u1"}"#)
        );
        let pem_body_long = format!(
            "{}\u{65e5}\u{672c}\u{8a9e}{}",
            "A".repeat(140),
            "B".repeat(140)
        );
        let corpus = format!(
            concat!(
                "plain \u{65e5}\u{672c}\u{8a9e} \u{1f680} line\n",
                "gh\x1b[31mp_synthetic123456\x1b[0m\n",
                "\x1b]0;ghp_osc_secret_999\x07after_osc\n",
                "ghr_abc123 ghu_xyz789 github_pat_111222333\n",
                "xoxa-1 xoxb-2 xoxp-3 xoxo-4 xoxr-5 xoxs-6\n",
                "sk-123 sk-ant-456 sk-proj-789\n",
                "AKIA0123456789ABCDEF AIza{}\n",
                "{}\n",
                "Bearer   tok_99999999\n",
                "Bearer abc=def==\n",
                "API_KEY=bare_secret_123 DB_PASSWORD=\"quoted \\\"inner\\\" secret\" 'ok'\n",
                "AUTH= 'single quoted secret' done\n",
                "-----BEGIN EC PRIVATE KEY-----\n{}\n-----END EC PRIVATE KEY-----\n",
                "-----BEGIN PUBLIC KEY-----\nnot-secret\n-----END PUBLIC KEY-----\n",
                "GIT_AUTHOR_NAME=Jane Doe COUNT=42\n",
            ),
            "Z".repeat(35),
            jwt,
            pem_body_long,
        );

        let mut whole_redactor = SecretOutputRedactor::new();
        let expected = whole_redactor.push(&corpus) + &whole_redactor.finish();

        // Verify all secret classes were actually redacted while safe text stayed intact.
        assert!(!expected.contains("synthetic123456"));
        assert!(!expected.contains("osc_secret_999"));
        assert!(!expected.contains("ghr_abc123"));
        assert!(!expected.contains("ghu_xyz789"));
        assert!(!expected.contains("github_pat_111222333"));
        assert!(!expected.contains("xoxb-2"));
        assert!(!expected.contains("sk-proj-789"));
        assert!(!expected.contains("AKIA0123456789ABCDEF"));
        assert!(!expected.contains("AIzaZZZZ"));
        assert!(!expected.contains("sig_tail"));
        assert!(!expected.contains("tok_99999999"));
        assert!(!expected.contains("bare_secret_123"));
        assert!(!expected.contains("inner"));
        assert!(!expected.contains("single quoted secret"));
        assert!(!expected.contains(&pem_body_long));
        assert!(
            expected.contains("-----BEGIN PUBLIC KEY-----\nnot-secret\n-----END PUBLIC KEY-----")
        );
        assert!(expected.contains("GIT_AUTHOR_NAME=Jane Doe COUNT=42"));
        assert!(expected.contains("plain \u{65e5}\u{672c}\u{8a9e} \u{1f680} line"));

        for chunk_size in [1, 7, 4096] {
            let actual = run_chunked_bytes(corpus.as_bytes(), chunk_size);
            assert_eq!(actual, expected, "chunk_size={chunk_size}");
        }
    }

    #[test]
    fn unbroken_tokens_8000_to_16000_and_exact_max_token_boundary() {
        // 8,000B unbroken token (with base64 `=` padding): must pass through verbatim.
        let tok_8000 = format!("{}===", "A".repeat(7997));
        let input_8000 = format!("{tok_8000}\n");
        let mut r = SecretOutputRedactor::new();
        assert_eq!(r.push(&input_8000) + &r.finish(), input_8000);
        assert_eq!(run_chunked_bytes(input_8000.as_bytes(), 7), input_8000);
        assert_eq!(run_chunked_bytes(input_8000.as_bytes(), 4096), input_8000);

        // Exact MAX_TOKEN_CHARS (8192): still ordinary, not oversized.
        let tok_exact = "x".repeat(MAX_TOKEN_CHARS);
        let input_exact = format!("{tok_exact}\n");
        let mut r_exact = SecretOutputRedactor::new();
        assert_eq!(r_exact.push(&input_exact) + &r_exact.finish(), input_exact);
        assert_eq!(run_chunked_bytes(input_exact.as_bytes(), 4096), input_exact);

        // MAX_TOKEN_CHARS + 1 (8193) and 16,000B: must redact whole token, preserving trailing text.
        for len in [MAX_TOKEN_CHARS + 1, 16_000] {
            let input = format!("{}\nafter\n", "y".repeat(len));
            let want = "<redacted>\nafter\n";
            let mut r_over = SecretOutputRedactor::new();
            assert_eq!(r_over.push(&input) + &r_over.finish(), want, "len={len}");
            assert_eq!(
                run_chunked_bytes(input.as_bytes(), 4096),
                want,
                "chunked 4KB len={len}"
            );
            assert_eq!(
                run_chunked_bytes(input.as_bytes(), 7),
                want,
                "chunked 7B len={len}"
            );
        }

        // Buffer reuse cap: after flushing an 8000B buffered token, capacity is bounded.
        let mut r_cap = SecretOutputRedactor::new();
        let _ = r_cap.push(&"z".repeat(8000));
        let _ = r_cap.push(" ");
        assert!(r_cap.token.capacity() <= RETAIN_CAPACITY_MAX);
        assert!(r_cap.raw_token.capacity() <= RETAIN_CAPACITY_MAX);
    }

    #[test]
    fn flush_idle_boundaries_and_partial_prefixes() {
        // Partial PEM opener is withheld during flush_idle so the following key is still redacted.
        let mut r = SecretOutputRedactor::new();
        assert_eq!(r.push("-----BE") + &r.flush_idle(), "");
        assert_eq!(
            r.push("GIN RSA PRIVATE KEY-----\nsecretbody\n-----END RSA PRIVATE KEY-----\nok")
                + &r.finish(),
            "<redacted>\nok"
        );

        // Ordinary prefix published at idle followed by `_ghp_` before EOF.
        let mut r2 = SecretOutputRedactor::new();
        assert_eq!(r2.push("foo") + &r2.flush_idle(), "foo");
        assert_eq!(r2.push("_ghp_") + &r2.flush_idle(), "");
        assert_eq!(r2.finish(), "_ghp_<redacted>");

        // Oversized token produces nothing on flush_idle.
        let mut r3 = SecretOutputRedactor::new();
        assert_eq!(r3.push(&"a".repeat(MAX_TOKEN_CHARS + 5)), "<redacted>");
        assert_eq!(r3.flush_idle(), "");
        assert_eq!(r3.push("more\n") + &r3.finish(), "\n");
    }

    #[test]
    fn prefilter_and_secret_key_have_zero_false_negatives() {
        let b64url =
            |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text.as_bytes());
        let jwt_std = format!(
            "{}.{}.sig",
            b64url(r#"{"alg":"HS256"}"#),
            b64url(r#"{"a":1}"#)
        );
        let jwt_min = format!("{}.x.", b64url(r#"{"alg":""}"#));
        let jwt_ws = format!("{}.{}.", b64url("  {\"alg\":\"none\"}"), b64url("{}"));
        let samples = vec![
            "ghp_1".to_owned(),
            "gho_a".to_owned(),
            "ghr_b".to_owned(),
            "ghs_c".to_owned(),
            "ghu_d".to_owned(),
            "github_pat_x".to_owned(),
            "foo_ghp_1".to_owned(),
            "aghp_1".to_owned(),
            "xoxa-1".to_owned(),
            "xoxb-1".to_owned(),
            "xoxp-1".to_owned(),
            "xoxo-1".to_owned(),
            "xoxr-1".to_owned(),
            "xoxs-1".to_owned(),
            "foo-xoxb-1".to_owned(),
            "axoxb-1".to_owned(),
            "sk-1".to_owned(),
            "sk-ant-1".to_owned(),
            "sk-proj-1".to_owned(),
            "foo-sk-1".to_owned(),
            "ask-1".to_owned(),
            "sk-".to_owned(),
            "ghp_".to_owned(),
            format!("AKIA{}", "A1".repeat(8)),
            format!("foo_AKIA{}", "A1".repeat(8)),
            format!("aAKIA{}", "A1".repeat(8)),
            format!("AIza{}", "b".repeat(35)),
            format!("foo-AIza{}", "b".repeat(35)),
            format!("aAIza{}", "b".repeat(35)),
            jwt_std,
            jwt_min,
            jwt_ws,
            "v1.2.3".to_owned(),
            "a.b.c.d.e".to_owned(),
            "normal_token_12345".to_owned(),
            "x86_64-unknown-linux-gnu".to_owned(),
        ];

        let redactor = SecretOutputRedactor::new();
        for tok in &samples {
            let reference = PREFIX.is_match(tok) || CLOUD_KEY.is_match(tok) || is_jwt(tok);
            assert_eq!(
                redactor.is_secret(tok),
                reference,
                "prefilter mismatch on token={tok:?}"
            );
        }

        let secret_key_re =
            Regex::new(r"(?i)(?:^|_)(?:KEY|TOKEN|SECRET|AUTH|AUTHORIZATION)$|PASSWORD")
                .expect("secret key regex");
        for key in [
            "KEY",
            "API_KEY",
            "api_key",
            "MYKEY",
            "TOKEN",
            "ACCESS_TOKEN",
            "SECRET",
            "CLIENT_SECRET",
            "AUTH",
            "HTTP_AUTHORIZATION",
            "GIT_AUTHOR_NAME",
            "PASSWORD",
            "db_password_file",
            "MYPASSWORD1",
            "target",
            "opt_level",
            "COUNT",
        ] {
            assert_eq!(
                is_secret_key(key),
                secret_key_re.is_match(key),
                "is_secret_key mismatch on key={key:?}"
            );
        }
    }

    #[test]
    fn ten_mb_log_stream_parity() {
        let line = "2026-12-30T12:34:56.789Z INFO cargo::compiler compiling maho-tools v0.1.0 (/home/projects/mhc/crates/maho-tools/src/secret_output_redactor.rs) target=x86_64-unknown-linux-gnu\n";
        let secret_line = "WARN leaked ghp_synthetic1234567890 and API_KEY=topsecret123 done\n";
        let redacted_secret_line = "WARN leaked <redacted> and API_KEY=<redacted> done\n";

        let mut input = String::with_capacity(10 * 1024 * 1024 + 4096);
        let mut expected = String::with_capacity(10 * 1024 * 1024 + 4096);
        let mut count = 0usize;
        while input.len() < 10 * 1024 * 1024 {
            if count.is_multiple_of(500) {
                input.push_str(secret_line);
                expected.push_str(redacted_secret_line);
            } else {
                input.push_str(line);
                expected.push_str(line);
            }
            count += 1;
        }

        let mut whole = SecretOutputRedactor::new();
        let whole_out = whole.push(&input) + &whole.finish();
        assert_eq!(whole_out, expected);

        let chunked_out = run_chunked_bytes(input.as_bytes(), 4096);
        assert_eq!(chunked_out, expected);
    }
}
