//! Port of senpi `packages/tui/src/components/markdown.ts`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use indexmap::IndexMap;

use crate::components::latex::latex_to_unicode;
use crate::components::markdown_lexer::{Lexer, Link};
use crate::components::markdown_token::Token;
use crate::terminal_image::{get_capabilities, hyperlink, is_image_line};
use crate::utils::{apply_background_to_line, visible_width, wrap_text_with_ansi};

pub type ThemeFn = Arc<dyn Fn(&str) -> String + Send + Sync>;
pub type HighlightFn = Arc<dyn Fn(&str, Option<&str>) -> Vec<String> + Send + Sync>;

#[derive(Clone, Default)]
pub struct DefaultTextStyle {
    pub color: Option<ThemeFn>,
    pub bg_color: Option<ThemeFn>,
    pub bold: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub underline: bool,
}

impl DefaultTextStyle {
    fn is_empty(&self) -> bool {
        self.color.is_none()
            && self.bg_color.is_none()
            && !self.bold
            && !self.italic
            && !self.strikethrough
            && !self.underline
    }
}

#[derive(Clone)]
pub struct MarkdownTheme {
    pub id: u64,
    pub heading: ThemeFn,
    pub link: ThemeFn,
    pub link_url: ThemeFn,
    pub code: ThemeFn,
    pub code_block: ThemeFn,
    pub code_block_border: ThemeFn,
    pub quote: ThemeFn,
    pub quote_border: ThemeFn,
    pub hr: ThemeFn,
    pub list_bullet: ThemeFn,
    pub bold: ThemeFn,
    pub italic: ThemeFn,
    pub strikethrough: ThemeFn,
    pub underline: ThemeFn,
    /// Inline `**strong**` text (default: `bold`).
    pub strong: Option<ThemeFn>,
    /// Inline `*emphasis*` text (default: `italic`).
    pub emphasis: Option<ThemeFn>,
    /// Inline `~~deleted~~` text (default: `strikethrough`).
    pub deleted: Option<ThemeFn>,
    pub highlight_code: Option<HighlightFn>,
    pub code_block_indent: Option<String>,
}

#[derive(Clone, Default)]
pub struct MarkdownOptions {
    pub preserve_ordered_list_markers: bool,
    pub preserve_backslash_escapes: bool,
    pub render_latex: Option<bool>,
}

const RENDER_CACHE_MAX: usize = 256;
const PARSE_CACHE_MAX: usize = 128;
const HIGHLIGHT_CACHE_MAX: usize = 512;
const MAX_HIGHLIGHT_BYTES: usize = 200_000;
const MAX_HIGHLIGHT_LINES: usize = 2000;

type LruCache<T> = LazyLock<Mutex<IndexMap<String, CacheEntry<T>>>>;

static NEXT_STYLE_ID: AtomicU64 = AtomicU64::new(0);
static RENDER_CACHE: LruCache<Arc<Vec<String>>> = LazyLock::new(|| Mutex::new(IndexMap::new()));
static PARSE_CACHE: LruCache<Arc<Vec<Token>>> = LazyLock::new(|| Mutex::new(IndexMap::new()));
static HIGHLIGHT_CACHE: LazyLock<Mutex<IndexMap<String, Arc<Vec<String>>>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static HIGHLIGHT_CALL_COUNT: LazyLock<Mutex<usize>> = LazyLock::new(|| Mutex::new(0));

struct CacheEntry<T> {
    source: Arc<str>,
    value: T,
}

/// Shared-cache keys for one non-streaming render, plus the source both entries hold.
struct CacheKeys {
    content_key: String,
    render_key: String,
    source: Arc<str>,
}

fn lex_markdown(source: &str) -> Vec<Token> {
    let mut tokens = Lexer::new().lex(source);
    trim_partial_closing_fences(&mut tokens);
    tokens
}

/// Compiles the lexer's rules on a background thread. They compile on first use, and the first
/// markdown frame (the echo of the first prompt) otherwise paid for the whole set on the render
/// thread. A render that needs a rule first waits for its one compile, so tokens are unchanged.
pub fn warm_lexer() {
    // PERF-DIVERGENCE(marked): upstream builds its rule regexes when the module loads; the port compiles them on a background thread at startup.
    // Compile only: a search here would make this thread the owner of each regex's match-state
    // pool, and the render thread would then take the pool's slow path on every search.
    let warm = std::thread::Builder::new()
        .name("markdown-warm".into())
        .spawn(|| {
            super::markdown_lexer::force_rules();
            super::markdown_lexer_inline::force_rules();
        });
    // Without the thread the first frame compiles the rules itself, as it did before.
    drop(warm);
}

fn cache_set<T>(cache: &mut IndexMap<String, T>, key: String, value: T, max_size: usize) {
    cache.shift_remove(&key);
    cache.insert(key, value);
    if cache.len() > max_size {
        cache.shift_remove_index(0);
    }
}

fn content_key(text: &str) -> String {
    let mut hash: u32 = 2_166_136_261;
    for unit in text.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(16_777_619);
    }
    format!("{}:{}", text.encode_utf16().count(), radix36(hash))
}

fn radix36(mut value: u32) -> String {
    if value == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while value > 0 {
        out.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

pub fn clear_render_cache() {
    RENDER_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    PARSE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    HIGHLIGHT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

pub fn get_markdown_highlight_call_count() -> usize {
    *HIGHLIGHT_CALL_COUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn reset_markdown_highlight_call_count() {
    *HIGHLIGHT_CALL_COUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
}

#[derive(Clone)]
struct InlineStyleContext {
    apply_text: Arc<dyn Fn(&str) -> String>,
    style_prefix: String,
}

#[derive(Clone, PartialEq, Eq)]
struct StreamingStyleKey {
    width: usize,
    padding_x: usize,
    padding_y: usize,
    theme_id: u64,
    style_id: u64,
    code_block_indent: Option<String>,
    flags: u8,
    images_key: &'static str,
    hyperlinks: bool,
}

/// Cached wrapped-and-padded lines for the growing trailing code block during streaming.
/// Each entry in `prev_lines` corresponds to the slice `wrapped_padded[start..end]` defined
/// by `line_ends`, so unchanged leading highlighted lines skip wrapping and padding.
struct OpenCodeBlockCache {
    lang: Option<String>,
    prev_lines: Vec<String>,
    wrapped_padded: Vec<String>,
    line_ends: Vec<usize>,
}

/// Append-only streaming prefix cache for `Markdown::render` when `self.streaming == true`.
/// Stores only the uncommitted normalized tail (`tail_normalized`) so memory for intermediate
/// normalized text stays bounded to the trailing uncommitted blocks even on multi-MB streams.
struct StreamingPrefixCache {
    style_key: StreamingStyleKey,
    prev_raw_text: String,
    tail_normalized: String,
    has_committed_prefix: bool,
    committed_content_lines: Vec<String>,
    committed_links: HashMap<String, Link>,
    open_code_cache: Option<OpenCodeBlockCache>,
}

const MAX_LATEX_BLOCK_LOOKAHEAD_CHARS: usize = 4096;

/// Returns `true` if `token` is a `Paragraph` starting with an unclosed block-math opener
/// (`$$` or `\[`) that could still be closed by a subsequent chunk into a single `LatexBlock`
/// spanning blank lines (within `find_block_math`'s 4096-char lookahead window).
fn may_start_unclosed_block_math(token: &Token, remaining_tail: &str) -> bool {
    let Token::Paragraph { raw, .. } = token else {
        return false;
    };
    let leading_spaces = raw.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let rest = &raw[leading_spaces..];
    let (opener, is_bracket) = if rest.starts_with("$$") {
        ("$$", false)
    } else if rest.starts_with("\\[") {
        ("\\[", true)
    } else {
        return false;
    };
    let after_opener = remaining_tail
        .get(leading_spaces + opener.len()..)
        .unwrap_or("");
    let mut char_count = 0usize;
    let mut prev_backslash = false;
    for ch in after_opener.chars() {
        if ch == '`' {
            return false;
        }
        if is_bracket && prev_backslash && ch == '[' {
            return false;
        }
        prev_backslash = ch == '\\';
        char_count += 1;
        if char_count > MAX_LATEX_BLOCK_LOOKAHEAD_CHARS {
            return false;
        }
    }
    true
}

/// Returns `true` if `token` is a `Paragraph` starting with `^ {0,3}[` that could still become a
/// multi-line `Token::Def` spanning blank lines (either an unclosed `[label` or `[label]: ...`
/// with an unclosed multi-line `"..."` / `(...)` title).
fn may_start_unclosed_def(token: &Token) -> bool {
    let Token::Paragraph { raw, .. } = token else {
        return false;
    };
    let leading_spaces = raw.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let rest = &raw[leading_spaces..];
    let Some(after_open) = rest.strip_prefix('[') else {
        return false;
    };
    let mut escaped = false;
    for (idx, ch) in after_open.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == ']' {
            return after_open[idx + 1..].starts_with(':');
        }
    }
    true
}

/// Appends `delta` into `dest` with `\t` -> `"   "` and `\r\n`/`\r` -> `\n` normalization,
/// preserving exact equivalence with full-document normalization across `\r` | `\n` chunk splits.
fn append_normalized(dest: &mut String, prev_ended_with_cr: bool, delta: &str) {
    let slice = if prev_ended_with_cr {
        delta.strip_prefix('\n').unwrap_or(delta)
    } else {
        delta
    };
    dest.reserve(slice.len());
    let mut chars = slice.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\t' => dest.push_str("   "),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                dest.push('\n');
            }
            other => dest.push(other),
        }
    }
}

fn collect_defs(tokens: &[Token], links: &mut HashMap<String, Link>) {
    for token in tokens {
        match token {
            Token::Def {
                tag, href, title, ..
            } => {
                links.entry(tag.clone()).or_insert_with(|| Link {
                    href: href.clone(),
                    title: title.clone(),
                });
            }
            Token::Blockquote { tokens, .. } => collect_defs(tokens, links),
            Token::List { items, .. } => collect_defs(items, links),
            Token::ListItem { tokens, .. } => collect_defs(tokens, links),
            _ => {}
        }
    }
}

fn contains_any_def(tokens: &[Token]) -> bool {
    for token in tokens {
        match token {
            Token::Def { .. } => return true,
            Token::Blockquote { tokens, .. } if contains_any_def(tokens) => return true,
            Token::List { items, .. } if contains_any_def(items) => return true,
            Token::ListItem { tokens, .. } if contains_any_def(tokens) => return true,
            _ => {}
        }
    }
    false
}

pub struct Markdown {
    text: String,
    padding_x: usize,
    padding_y: usize,
    default_text_style: Option<DefaultTextStyle>,
    theme: MarkdownTheme,
    options: MarkdownOptions,
    default_style_prefix: Option<String>,
    style_id: u64,
    cached_text: Option<String>,
    cached_width: Option<usize>,
    cached_lines: Option<Vec<String>>,
    streaming: bool,
    streaming_cache: Option<StreamingPrefixCache>,
}

impl Markdown {
    pub fn new(
        text: &str,
        padding_x: usize,
        padding_y: usize,
        theme: MarkdownTheme,
        default_text_style: Option<DefaultTextStyle>,
        options: MarkdownOptions,
    ) -> Self {
        Self {
            text: text.to_string(),
            padding_x,
            padding_y,
            default_text_style: default_text_style.filter(|style| !style.is_empty()),
            theme,
            options,
            default_style_prefix: None,
            style_id: NEXT_STYLE_ID.fetch_add(1, Ordering::Relaxed),
            cached_text: None,
            cached_width: None,
            cached_lines: None,
            streaming: false,
            streaming_cache: None,
        }
    }

    /// Marks the text as a streaming intermediate state: renders skip the shared parse and
    /// render caches, whose entries would never be hit again once the next delta arrives.
    pub fn set_streaming(&mut self, streaming: bool) {
        self.streaming = streaming;
        if !streaming {
            self.streaming_cache = None;
        }
    }

    pub fn set_text(&mut self, text: &str) {
        self.text = text.to_string();
        self.cached_text = None;
        self.cached_width = None;
        self.cached_lines = None;
    }

    pub fn invalidate(&mut self) {
        self.cached_text = None;
        self.cached_width = None;
        self.cached_lines = None;
        self.streaming_cache = None;
    }

    fn theme_id(&self) -> u64 {
        self.theme.id
    }

    fn style_id(&self) -> u64 {
        match &self.default_text_style {
            Some(_) => self.style_id,
            None => u64::MAX,
        }
    }

    fn streaming_style_key(&self, width: usize) -> StreamingStyleKey {
        let capabilities = get_capabilities();
        let images_key = match capabilities.images {
            Some(crate::terminal_capabilities::ImageProtocol::Kitty) => "kitty",
            Some(crate::terminal_capabilities::ImageProtocol::Iterm2) => "iterm2",
            None => "",
        };
        let flags = u8::from(self.options.preserve_ordered_list_markers)
            | (u8::from(self.options.preserve_backslash_escapes) << 1)
            | (u8::from(self.options.render_latex == Some(false)) << 2);
        StreamingStyleKey {
            width,
            padding_x: self.padding_x,
            padding_y: self.padding_y,
            theme_id: self.theme_id(),
            style_id: self.style_id(),
            code_block_indent: self.theme.code_block_indent.clone(),
            flags,
            images_key,
            hyperlinks: capabilities.hyperlinks,
        }
    }

    fn wrap_and_pad_line(
        line: &str,
        content_width: usize,
        width: usize,
        left_margin: &str,
        right_margin: &str,
        bg_fn: Option<&ThemeFn>,
        out: &mut Vec<String>,
    ) {
        if is_image_line(line) {
            out.push(line.to_string());
            return;
        }
        for wrapped in wrap_text_with_ansi(line, content_width) {
            if is_image_line(&wrapped) {
                out.push(wrapped);
                continue;
            }
            let line_with_margins = format!("{left_margin}{wrapped}{right_margin}");
            match bg_fn {
                Some(bg_fn) => out.push(apply_background_to_line(
                    &line_with_margins,
                    width,
                    &|text: &str| bg_fn(text),
                )),
                None => {
                    let visible_len = visible_width(&line_with_margins);
                    let padding_needed = width.saturating_sub(visible_len);
                    out.push(format!("{line_with_margins}{}", " ".repeat(padding_needed)));
                }
            }
        }
    }

    fn build_padding_lines(&self, width: usize, bg_fn: Option<&ThemeFn>) -> Vec<String> {
        let empty_line = " ".repeat(width);
        let mut empty_lines = Vec::with_capacity(self.padding_y);
        for _ in 0..self.padding_y {
            let line = match bg_fn {
                Some(bg_fn) => {
                    apply_background_to_line(&empty_line, width, &|text: &str| bg_fn(text))
                }
                None => empty_line.clone(),
            };
            empty_lines.push(line);
        }
        empty_lines
    }

    /// Incremental append-only streaming render path.
    // PERF-DIVERGENCE(senpi markdown.ts): upstream re-normalizes, re-lexes, re-highlights,
    // re-wraps, and re-pads the entire document on every streaming frame (O(N^2) per message).
    // When `self.streaming` and text is strictly appended at unchanged width/style/capabilities,
    // we commit rendered, wrapped, and padded lines for top-level blocks strictly before the last
    // 2 tokens (guarding loose-list/indented-code continuations and invalidating cleanly on any
    // new link reference definition), and reuse wrapped/padded lines for unchanged leading lines
    // of a growing trailing code block. Rendered output is byte-identical to one-shot `render`.
    fn render_streaming(&mut self, width: usize, content_width: usize) -> Vec<String> {
        let style_key = self.streaming_style_key(width);
        let mut cache = match self.streaming_cache.take() {
            Some(mut cache)
                if cache.style_key == style_key
                    && self.text.len() >= cache.prev_raw_text.len()
                    && self.text.starts_with(&cache.prev_raw_text) =>
            {
                let prev_ended_with_cr = cache.prev_raw_text.ends_with('\r');
                let delta = &self.text[cache.prev_raw_text.len()..];
                append_normalized(&mut cache.tail_normalized, prev_ended_with_cr, delta);
                cache.prev_raw_text.push_str(delta);
                cache
            }
            _ => {
                let mut tail_normalized = String::with_capacity(self.text.len());
                append_normalized(&mut tail_normalized, false, &self.text);
                StreamingPrefixCache {
                    style_key,
                    prev_raw_text: self.text.clone(),
                    tail_normalized,
                    has_committed_prefix: false,
                    committed_content_lines: Vec::new(),
                    committed_links: HashMap::new(),
                    open_code_cache: None,
                }
            }
        };

        let mut lexer = Lexer::with_links(cache.committed_links.clone());
        let (mut tail_tokens, mut tail_ends, mut unsafe_commit_limit) =
            lexer.lex_normalized_with_offsets(&cache.tail_normalized, cache.has_committed_prefix);

        // If a new link reference definition appeared in the tail while we already had a committed
        // prefix, earlier committed blocks may reference it; invalidate and re-lex from byte 0.
        if cache.has_committed_prefix && lexer.links.len() > cache.committed_links.len() {
            cache.has_committed_prefix = false;
            cache.committed_content_lines.clear();
            cache.committed_links.clear();
            cache.open_code_cache = None;
            cache.tail_normalized.clear();
            append_normalized(&mut cache.tail_normalized, false, &self.text);
            let mut full_lexer = Lexer::new();
            let (full_tokens, full_ends, full_limit) =
                full_lexer.lex_normalized_with_offsets(&cache.tail_normalized, false);
            tail_tokens = full_tokens;
            tail_ends = full_ends;
            unsafe_commit_limit = full_limit;
            lexer = full_lexer;
        }

        trim_partial_closing_fences(&mut tail_tokens);

        // Commit top-level blocks strictly before the last 2 tokens so `next_type` spacing,
        // setext headings (`---`/`===`), and partial closing fences remain byte-identical.
        let mut commit_count = tail_tokens.len().saturating_sub(2);
        if let Some(limit) = unsafe_commit_limit {
            commit_count = commit_count.min(limit);
        }
        // Guard against a tight list or indented code block followed by `Space` + partial next
        // item/indented line that could later merge into a loose list or extended code block.
        while commit_count > 0 {
            let candidate = &tail_tokens[commit_count - 1];
            let next_tok = &tail_tokens[commit_count];
            let may_absorb_following_space = matches!(
                candidate,
                Token::List { .. }
                    | Token::Code {
                        code_block_style: Some("indented"),
                        ..
                    }
            );
            if may_absorb_following_space
                && matches!(next_tok, Token::Space { .. })
                && commit_count + 2 == tail_tokens.len()
            {
                commit_count -= 1;
            } else {
                break;
            }
        }
        // Guard against unclosed cross-blank-line constructs: block math (`$$`/`\[`) and
        // multi-line link reference definitions (`[label` or `[label]: ... "title`).
        // Inspect up to `commit_count` inclusive because if `tail_tokens[commit_count]` later
        // turns into a skipped duplicate `Def`, `tail_tokens[commit_count - 1]`'s `next_type`
        // (trailing blank line spacing) could change.
        let scan_end = (commit_count + 1).min(tail_tokens.len());
        for (idx, token) in tail_tokens.iter().enumerate().take(scan_end) {
            let token_start = if idx == 0 {
                0
            } else {
                tail_ends.get(idx - 1).copied().unwrap_or(0)
            };
            let remaining_tail = cache.tail_normalized.get(token_start..).unwrap_or("");
            if may_start_unclosed_block_math(token, remaining_tail) || may_start_unclosed_def(token)
            {
                commit_count = commit_count.min(idx.saturating_sub(1));
                break;
            }
            if matches!(token, Token::Paragraph { .. })
                && !remaining_tail.contains("\n\n")
                && !tail_tokens[idx + 1..].iter().any(|t| {
                    matches!(
                        t,
                        Token::Space { .. }
                            | Token::Heading { .. }
                            | Token::Code { .. }
                            | Token::List { .. }
                            | Token::Blockquote { .. }
                            | Token::Table { .. }
                    )
                })
            {
                commit_count = commit_count.min(idx);
                break;
            }
        }
        // If an uncommitted tail token defines a new link reference, defer committing until the
        // definition itself is in the committed prefix so `committed_links` stays exact.
        if commit_count > 0
            && lexer.links.len() > cache.committed_links.len()
            && contains_any_def(&tail_tokens[commit_count..])
        {
            commit_count = 0;
        }

        let left_margin = " ".repeat(self.padding_x);
        let right_margin = " ".repeat(self.padding_x);
        let bg_fn = self
            .default_text_style
            .as_ref()
            .and_then(|style| style.bg_color.clone());

        for index in 0..commit_count {
            let next_type = tail_tokens.get(index + 1).map(Token::type_name);
            let token_lines =
                self.render_token(&tail_tokens[index], content_width, next_type, None);
            for line in &token_lines {
                Self::wrap_and_pad_line(
                    line,
                    content_width,
                    width,
                    &left_margin,
                    &right_margin,
                    bg_fn.as_ref(),
                    &mut cache.committed_content_lines,
                );
            }
        }
        if commit_count > 0 {
            if let Some(&end_rel) = tail_ends.get(commit_count - 1)
                && end_rel <= cache.tail_normalized.len()
            {
                cache.tail_normalized.drain(..end_rel);
                cache.has_committed_prefix = true;
            }
            collect_defs(&tail_tokens[..commit_count], &mut cache.committed_links);
        }

        let mut tail_content_lines: Vec<String> = Vec::new();
        for index in commit_count..tail_tokens.len() {
            let is_last = index + 1 == tail_tokens.len();
            let next_type = tail_tokens.get(index + 1).map(Token::type_name);
            if is_last
                && let Token::Code { text, lang, .. } = &tail_tokens[index]
                && self.render_open_code_block_padded(
                    text,
                    lang.as_deref(),
                    content_width,
                    width,
                    &left_margin,
                    &right_margin,
                    bg_fn.as_ref(),
                    &mut cache.open_code_cache,
                    &mut tail_content_lines,
                )
            {
                continue;
            }
            if is_last {
                cache.open_code_cache = None;
            }
            let token_lines =
                self.render_token(&tail_tokens[index], content_width, next_type, None);
            for line in &token_lines {
                Self::wrap_and_pad_line(
                    line,
                    content_width,
                    width,
                    &left_margin,
                    &right_margin,
                    bg_fn.as_ref(),
                    &mut tail_content_lines,
                );
            }
        }

        let empty_lines = self.build_padding_lines(width, bg_fn.as_ref());
        let mut result = Vec::with_capacity(
            empty_lines.len() * 2 + cache.committed_content_lines.len() + tail_content_lines.len(),
        );
        result.extend_from_slice(&empty_lines);
        result.extend_from_slice(&cache.committed_content_lines);
        result.extend(tail_content_lines);
        result.extend(empty_lines);

        if result.is_empty() {
            result.push(String::new());
        }

        self.streaming_cache = Some(cache);
        self.cached_text = Some(self.text.clone());
        self.cached_width = Some(width);
        self.cached_lines = Some(result.clone());

        result
    }

    #[allow(clippy::too_many_arguments)]
    fn render_open_code_block_padded(
        &self,
        code: &str,
        lang: Option<&str>,
        content_width: usize,
        width: usize,
        left_margin: &str,
        right_margin: &str,
        bg_fn: Option<&ThemeFn>,
        open_cache: &mut Option<OpenCodeBlockCache>,
        out: &mut Vec<String>,
    ) -> bool {
        if self.theme.highlight_code.is_some() && self.exceeds_highlight_cap(code) {
            *open_cache = None;
            return false;
        }
        let indent = self
            .theme
            .code_block_indent
            .clone()
            .unwrap_or_else(|| "  ".to_string());
        let top_border = (self.theme.code_block_border)(&format!("```{}", lang.unwrap_or("")));
        Self::wrap_and_pad_line(
            &top_border,
            content_width,
            width,
            left_margin,
            right_margin,
            bg_fn,
            out,
        );

        let body_lines: Vec<String> = match self.theme.highlight_code.as_ref() {
            Some(highlight) => {
                *HIGHLIGHT_CALL_COUNT
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
                highlight(code, lang)
            }
            None => code
                .split('\n')
                .map(|code_line| (self.theme.code_block)(code_line))
                .collect(),
        };

        let mut cache = match open_cache.take() {
            Some(c) if c.lang.as_deref() == lang => c,
            _ => OpenCodeBlockCache {
                lang: lang.map(str::to_owned),
                prev_lines: Vec::new(),
                wrapped_padded: Vec::new(),
                line_ends: Vec::new(),
            },
        };

        let common = cache
            .prev_lines
            .iter()
            .zip(body_lines.iter())
            .take_while(|(a, b)| a == b)
            .count();

        let kept_wrapped_len = if common == 0 {
            0
        } else {
            cache.line_ends.get(common - 1).copied().unwrap_or(0)
        };
        cache.wrapped_padded.truncate(kept_wrapped_len);
        cache.line_ends.truncate(common);
        cache.prev_lines.truncate(common);

        for line in body_lines.into_iter().skip(common) {
            let indented = format!("{indent}{line}");
            Self::wrap_and_pad_line(
                &indented,
                content_width,
                width,
                left_margin,
                right_margin,
                bg_fn,
                &mut cache.wrapped_padded,
            );
            cache.line_ends.push(cache.wrapped_padded.len());
            cache.prev_lines.push(line);
        }

        out.extend_from_slice(&cache.wrapped_padded);
        *open_cache = Some(cache);

        let bottom_border = (self.theme.code_block_border)("```");
        Self::wrap_and_pad_line(
            &bottom_border,
            content_width,
            width,
            left_margin,
            right_margin,
            bg_fn,
            out,
        );
        true
    }

    pub fn render(&mut self, width: usize) -> Vec<String> {
        if let (Some(lines), Some(text), Some(cached_width)) =
            (&self.cached_lines, &self.cached_text, self.cached_width)
            && *text == self.text
            && cached_width == width
        {
            return lines.clone();
        }

        let content_width = 1.max(width.saturating_sub(self.padding_x * 2));

        if self.text.trim().is_empty() {
            let result: Vec<String> = Vec::new();
            self.streaming_cache = None;
            self.cached_text = Some(self.text.clone());
            self.cached_width = Some(width);
            self.cached_lines = Some(result.clone());
            return result;
        }

        if self.streaming {
            return self.render_streaming(width, content_width);
        }

        self.streaming_cache = None;
        let normalized_text = self.text.replace('\t', "   ");
        let cache_keys = match self.cached_render(&normalized_text, width, content_width) {
            Ok(keys) => Some(keys),
            Err(lines) => return lines,
        };

        let tokens: Arc<Vec<Token>> = match &cache_keys {
            None => Arc::new(lex_markdown(&normalized_text)),
            Some(keys) => {
                let cached = {
                    let cache = PARSE_CACHE
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    cache
                        .get(&keys.content_key)
                        .filter(|entry| *entry.source == *normalized_text)
                        .map(|entry| Arc::clone(&entry.value))
                };
                match cached {
                    Some(tokens) => tokens,
                    None => {
                        let tokens = Arc::new(lex_markdown(&normalized_text));
                        let mut cache = PARSE_CACHE
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        cache_set(
                            &mut cache,
                            keys.content_key.clone(),
                            CacheEntry {
                                source: Arc::clone(&keys.source),
                                value: Arc::clone(&tokens),
                            },
                            PARSE_CACHE_MAX,
                        );
                        tokens
                    }
                }
            }
        };

        let mut rendered_lines: Vec<String> = Vec::new();
        for index in 0..tokens.len() {
            let next_type = tokens.get(index + 1).map(Token::type_name);
            let token_lines = self.render_token(&tokens[index], content_width, next_type, None);
            rendered_lines.extend(token_lines);
        }

        let mut wrapped_lines: Vec<String> = Vec::new();
        for line in &rendered_lines {
            if is_image_line(line) {
                wrapped_lines.push(line.clone());
            } else {
                wrapped_lines.extend(wrap_text_with_ansi(line, content_width));
            }
        }

        let left_margin = " ".repeat(self.padding_x);
        let right_margin = " ".repeat(self.padding_x);
        let bg_fn = self
            .default_text_style
            .as_ref()
            .and_then(|style| style.bg_color.clone());
        let mut content_lines: Vec<String> = Vec::new();

        for line in &wrapped_lines {
            if is_image_line(line) {
                content_lines.push(line.clone());
                continue;
            }
            let line_with_margins = format!("{left_margin}{line}{right_margin}");
            match &bg_fn {
                Some(bg_fn) => content_lines.push(apply_background_to_line(
                    &line_with_margins,
                    width,
                    &|text: &str| bg_fn(text),
                )),
                None => {
                    let visible_len = visible_width(&line_with_margins);
                    let padding_needed = width.saturating_sub(visible_len);
                    content_lines
                        .push(format!("{line_with_margins}{}", " ".repeat(padding_needed)));
                }
            }
        }

        let empty_line = " ".repeat(width);
        let mut empty_lines: Vec<String> = Vec::new();
        for _ in 0..self.padding_y {
            let line = match &bg_fn {
                Some(bg_fn) => {
                    apply_background_to_line(&empty_line, width, &|text: &str| bg_fn(text))
                }
                None => empty_line.clone(),
            };
            empty_lines.push(line);
        }

        let mut result = empty_lines.clone();
        result.extend(content_lines);
        result.extend(empty_lines);
        if result.is_empty() {
            result.push(String::new());
        }

        self.cached_text = Some(self.text.clone());
        self.cached_width = Some(width);
        self.cached_lines = Some(result.clone());
        if let Some(keys) = cache_keys {
            let mut cache = RENDER_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache_set(
                &mut cache,
                keys.render_key,
                CacheEntry {
                    source: keys.source,
                    value: Arc::new(result.clone()),
                },
                RENDER_CACHE_MAX,
            );
        }

        result
    }

    /// Looks the normalized text up in the shared render cache. A hit fills this component's
    /// cache and comes back as `Err(lines)`; a miss returns the keys the caller stores under.
    fn cached_render(
        &mut self,
        normalized_text: &str,
        width: usize,
        content_width: usize,
    ) -> Result<CacheKeys, Vec<String>> {
        let normalized_content_key = content_key(normalized_text);
        let capabilities = get_capabilities();
        let images_key = match capabilities.images {
            Some(crate::terminal_capabilities::ImageProtocol::Kitty) => "kitty",
            Some(crate::terminal_capabilities::ImageProtocol::Iterm2) => "iterm2",
            None => "",
        };
        let flags = u8::from(self.options.preserve_ordered_list_markers)
            | (u8::from(self.options.preserve_backslash_escapes) << 1)
            | (u8::from(self.options.render_latex == Some(false)) << 2);
        let render_key = [
            normalized_content_key.clone(),
            width.to_string(),
            content_width.to_string(),
            self.padding_x.to_string(),
            self.padding_y.to_string(),
            self.theme
                .code_block_indent
                .clone()
                .unwrap_or_else(|| "  ".to_string()),
            flags.to_string(),
            self.theme_id().to_string(),
            self.style_id().to_string(),
            images_key.to_string(),
            u8::from(capabilities.hyperlinks).to_string(),
        ]
        .join("\u{0}");

        {
            let cache = RENDER_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = cache.get(&render_key)
                && *entry.source == *normalized_text
            {
                let lines = entry.value.to_vec();
                drop(cache);
                self.cached_text = Some(self.text.clone());
                self.cached_width = Some(width);
                self.cached_lines = Some(lines.clone());
                return Err(lines);
            }
        }

        Ok(CacheKeys {
            content_key: normalized_content_key,
            render_key,
            source: Arc::from(normalized_text),
        })
    }

    fn apply_default_style(&self, text: &str) -> String {
        let Some(style) = &self.default_text_style else {
            return text.to_string();
        };
        let mut styled = text.to_string();
        if let Some(color) = &style.color {
            styled = color(&styled);
        }
        if style.bold {
            styled = (self.theme.bold)(&styled);
        }
        if style.italic {
            styled = (self.theme.italic)(&styled);
        }
        if style.strikethrough {
            styled = (self.theme.strikethrough)(&styled);
        }
        if style.underline {
            styled = (self.theme.underline)(&styled);
        }
        styled
    }

    fn get_default_style_prefix(&mut self) -> String {
        if self.default_text_style.is_none() {
            return String::new();
        }
        if let Some(prefix) = &self.default_style_prefix {
            return prefix.clone();
        }
        let sentinel = "\u{0}";
        let mut styled = sentinel.to_string();
        if let Some(style) = self.default_text_style.clone() {
            if let Some(color) = &style.color {
                styled = color(&styled);
            }
            if style.bold {
                styled = (self.theme.bold)(&styled);
            }
            if style.italic {
                styled = (self.theme.italic)(&styled);
            }
            if style.strikethrough {
                styled = (self.theme.strikethrough)(&styled);
            }
            if style.underline {
                styled = (self.theme.underline)(&styled);
            }
        }
        let prefix = styled
            .find(sentinel)
            .map(|index| styled[..index].to_string())
            .unwrap_or_default();
        self.default_style_prefix = Some(prefix.clone());
        prefix
    }

    fn get_style_prefix(style_fn: &ThemeFn) -> String {
        let sentinel = "\u{0}";
        let styled = style_fn(sentinel);
        styled
            .find(sentinel)
            .map(|index| styled[..index].to_string())
            .unwrap_or_default()
    }

    /// Inline `strong`/`em`/`del` through a theme hook. The hook applies inside the surrounding
    /// style context, so a color it sets wins over the heading or default text color instead of
    /// being overridden by it.
    // The composed hook holds the surrounding context's `apply_text`, which is not `Send`/`Sync`:
    // rendering is single-threaded and `InlineStyleContext` is a per-call value, never shared.
    #[allow(clippy::arc_with_non_send_sync)]
    fn render_emphasis_hook(
        &mut self,
        tokens: &[Token],
        style_context: &InlineStyleContext,
        style_fn: &ThemeFn,
    ) -> String {
        let inner = InlineStyleContext {
            apply_text: {
                let apply = style_context.apply_text.clone();
                let style = style_fn.clone();
                Arc::new(move |text: &str| apply(&style(text)))
            },
            style_prefix: format!(
                "{}{}",
                style_context.style_prefix,
                Self::get_style_prefix(style_fn)
            ),
        };
        format!(
            "{}{}",
            style_fn(&self.render_inline_tokens(tokens, Some(&inner))),
            style_context.style_prefix
        )
    }

    fn default_inline_style_context(&mut self) -> InlineStyleContext {
        let prefix = self.get_default_style_prefix();
        let style = self.default_text_style.clone();
        let theme = self.theme.clone();
        InlineStyleContext {
            apply_text: Arc::new(move |text: &str| {
                let Some(style) = &style else {
                    return text.to_string();
                };
                let mut styled = text.to_string();
                if let Some(color) = &style.color {
                    styled = color(&styled);
                }
                if style.bold {
                    styled = (theme.bold)(&styled);
                }
                if style.italic {
                    styled = (theme.italic)(&styled);
                }
                if style.strikethrough {
                    styled = (theme.strikethrough)(&styled);
                }
                if style.underline {
                    styled = (theme.underline)(&styled);
                }
                styled
            }),
            style_prefix: prefix,
        }
    }

    fn exceeds_highlight_cap(&self, code: &str) -> bool {
        let mut newline_count = 0usize;
        for character in code.chars() {
            if character == '\n' {
                newline_count += 1;
            }
            if newline_count + 1 > MAX_HIGHLIGHT_LINES {
                return true;
            }
        }
        code.len() > MAX_HIGHLIGHT_BYTES
    }

    fn highlight_code_block(&self, code: &str, lang: Option<&str>) -> Option<Arc<Vec<String>>> {
        let highlight = self.theme.highlight_code.clone()?;
        if self.exceeds_highlight_cap(code) {
            return None;
        }
        let key = format!("{}\u{0}{}\u{0}{code}", self.theme_id(), lang.unwrap_or(""));
        {
            let mut cache = HIGHLIGHT_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(index) = cache.get_index_of(&key) {
                let last = cache.len() - 1;
                cache.move_index(index, last);
                return cache.get_index(last).map(|(_, cached)| Arc::clone(cached));
            }
        }
        *HIGHLIGHT_CALL_COUNT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        let highlighted = Arc::new(highlight(code, lang));
        let mut cache = HIGHLIGHT_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache_set(
            &mut cache,
            key,
            Arc::clone(&highlighted),
            HIGHLIGHT_CACHE_MAX,
        );
        Some(highlighted)
    }

    fn render_code_block(
        &self,
        lines: &mut Vec<String>,
        code: &str,
        lang: Option<&str>,
        indent: &str,
    ) {
        lines.push((self.theme.code_block_border)(&format!(
            "```{}",
            lang.unwrap_or("")
        )));
        match self.highlight_code_block(code, lang) {
            Some(highlighted) => {
                for line in highlighted.iter() {
                    lines.push(format!("{indent}{line}"));
                }
            }
            None => {
                if self.theme.highlight_code.is_some() && self.exceeds_highlight_cap(code) {
                    lines.push(format!(
                        "{indent}{}",
                        (self.theme.code_block)(
                            "[syntax highlighting skipped: code block too large]"
                        )
                    ));
                }
                for code_line in code.split('\n') {
                    lines.push(format!("{indent}{}", (self.theme.code_block)(code_line)));
                }
            }
        }
        lines.push((self.theme.code_block_border)("```"));
    }

    fn render_token(
        &mut self,
        token: &Token,
        width: usize,
        next_token_type: Option<&str>,
        style_context: Option<InlineStyleContext>,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();

        match token {
            Token::Heading { depth, tokens, .. } => {
                let heading_prefix = format!("{} ", "#".repeat(*depth as usize));
                let theme = self.theme.clone();
                let heading_style_fn: ThemeFn = if *depth == 1 {
                    Arc::new(move |text: &str| {
                        (theme.heading)(&(theme.bold)(&(theme.underline)(text)))
                    })
                } else {
                    Arc::new(move |text: &str| (theme.heading)(&(theme.bold)(text)))
                };
                let heading_style_context = InlineStyleContext {
                    apply_text: {
                        let style_fn = heading_style_fn.clone();
                        Arc::new(move |text: &str| style_fn(text))
                    },
                    style_prefix: Self::get_style_prefix(&heading_style_fn),
                };
                let heading_text =
                    self.render_inline_tokens(tokens.tokens(), Some(&heading_style_context));
                let styled_heading = if *depth >= 3 {
                    format!("{}{}", heading_style_fn(&heading_prefix), heading_text)
                } else {
                    heading_text
                };
                lines.push(styled_heading);
                if next_token_type.is_some_and(|value| value != "space") {
                    lines.push(String::new());
                }
            }

            Token::Paragraph { tokens, .. } => {
                let paragraph_text =
                    self.render_inline_tokens(tokens.tokens(), style_context.as_ref());
                lines.push(paragraph_text);
                if next_token_type.is_some_and(|value| value != "list" && value != "space") {
                    lines.push(String::new());
                }
            }

            Token::LatexBlock { raw, text } => {
                let formula = if self.options.render_latex == Some(false) {
                    raw.trim().to_string()
                } else {
                    latex_to_unicode(text)
                };
                lines.push(match &style_context {
                    Some(context) => (context.apply_text)(&formula),
                    None => self.apply_default_style(&formula),
                });
                if next_token_type.is_some_and(|value| value != "space") {
                    lines.push(String::new());
                }
            }

            Token::Text { tokens, .. } => {
                let resolved = style_context
                    .clone()
                    .unwrap_or_else(|| self.default_inline_style_context());
                let inner: &[Token] = match tokens {
                    Some(inline) => inline.tokens(),
                    None => std::slice::from_ref(token),
                };
                lines.push(self.render_inline_tokens(inner, Some(&resolved)));
            }

            Token::Code { text, lang, .. } => {
                let indent = self
                    .theme
                    .code_block_indent
                    .clone()
                    .unwrap_or_else(|| "  ".to_string());
                self.render_code_block(&mut lines, text, lang.as_deref(), &indent);
                if next_token_type.is_some_and(|value| value != "space") {
                    lines.push(String::new());
                }
            }

            Token::List { .. } => {
                let list_lines = self.render_list(token, 0, width, style_context.as_ref());
                lines.extend(list_lines);
            }

            Token::Table { .. } => {
                let table_lines =
                    self.render_table(token, width, next_token_type, style_context.as_ref());
                lines.extend(table_lines);
            }

            Token::Blockquote { tokens, .. } => {
                let theme = self.theme.clone();
                let quote_style: ThemeFn =
                    Arc::new(move |text: &str| (theme.quote)(&(theme.italic)(text)));
                let quote_style_prefix = Self::get_style_prefix(&quote_style);
                let apply_quote_style = {
                    let prefix = quote_style_prefix.clone();
                    let style = quote_style.clone();
                    move |line: &str| {
                        if prefix.is_empty() {
                            return style(line);
                        }
                        let with_style = line.replace("\u{1b}[0m", &format!("\u{1b}[0m{prefix}"));
                        style(&with_style)
                    }
                };

                let quote_content_width = 1.max(width.saturating_sub(2));
                let quote_inline_style_context = InlineStyleContext {
                    apply_text: Arc::new(|text: &str| text.to_string()),
                    style_prefix: quote_style_prefix.clone(),
                };
                let mut rendered_quote_lines: Vec<String> = Vec::new();
                for index in 0..tokens.len() {
                    let next = tokens.get(index + 1).map(Token::type_name);
                    rendered_quote_lines.extend(self.render_token(
                        &tokens[index],
                        quote_content_width,
                        next,
                        Some(InlineStyleContext {
                            apply_text: quote_inline_style_context.apply_text.clone(),
                            style_prefix: quote_inline_style_context.style_prefix.clone(),
                        }),
                    ));
                }

                while rendered_quote_lines
                    .last()
                    .is_some_and(|line| line.is_empty())
                {
                    rendered_quote_lines.pop();
                }

                for quote_line in &rendered_quote_lines {
                    let styled_line = apply_quote_style(quote_line);
                    for wrapped_line in wrap_text_with_ansi(&styled_line, quote_content_width) {
                        lines.push(format!(
                            "{}{wrapped_line}",
                            (self.theme.quote_border)("\u{2502} ")
                        ));
                    }
                }
                if next_token_type.is_some_and(|value| value != "space") {
                    lines.push(String::new());
                }
            }

            Token::Hr { .. } => {
                lines.push((self.theme.hr)(&"\u{2500}".repeat(width.min(80))));
                if next_token_type.is_some_and(|value| value != "space") {
                    lines.push(String::new());
                }
            }

            Token::Html { raw, .. } => {
                lines.push(self.apply_default_style(raw.trim()));
            }

            Token::Space { .. } => {
                lines.push(String::new());
            }

            Token::Escape { text, .. }
            | Token::Link { text, .. }
            | Token::Image { text, .. }
            | Token::Strong { text, .. }
            | Token::Em { text, .. }
            | Token::Codespan { text, .. }
            | Token::Del { text, .. }
            | Token::LatexInline { text, .. }
            | Token::LatexLiteral { text, .. }
            | Token::ListItem { text, .. } => lines.push(text.clone()),
            Token::Checkbox { .. } | Token::Def { .. } | Token::Br { .. } => {}
        }

        lines
    }

    fn render_inline_tokens(
        &mut self,
        tokens: &[Token],
        style_context: Option<&InlineStyleContext>,
    ) -> String {
        let resolved = match style_context {
            Some(context) => context.clone(),
            None => self.default_inline_style_context(),
        };
        let apply_text = resolved.apply_text.clone();
        let style_prefix = resolved.style_prefix.clone();
        let apply_text_with_newlines = |text: &str| {
            text.split('\n')
                .map(|segment| apply_text(segment))
                .collect::<Vec<String>>()
                .join("\n")
        };

        let mut result = String::new();
        for token in tokens {
            match token {
                Token::Escape { raw, text } => {
                    let value = if self.options.preserve_backslash_escapes {
                        raw
                    } else {
                        text
                    };
                    result.push_str(&apply_text_with_newlines(value));
                }
                Token::Text { text, tokens, .. } => match tokens {
                    Some(inline) if !inline.tokens().is_empty() => {
                        result
                            .push_str(&self.render_inline_tokens(inline.tokens(), Some(&resolved)));
                    }
                    _ => result.push_str(&apply_text_with_newlines(text)),
                },
                Token::Paragraph { tokens, .. } => {
                    result.push_str(&self.render_inline_tokens(tokens.tokens(), Some(&resolved)));
                }
                Token::Strong { tokens, .. } => {
                    if let Some(strong) = self.theme.strong.clone() {
                        result.push_str(&self.render_emphasis_hook(
                            tokens.tokens(),
                            &resolved,
                            &strong,
                        ));
                    } else {
                        let content = self.render_inline_tokens(tokens.tokens(), Some(&resolved));
                        result.push_str(&(self.theme.bold)(&content));
                        result.push_str(&style_prefix);
                    }
                }
                Token::Em { tokens, .. } => {
                    if let Some(emphasis) = self.theme.emphasis.clone() {
                        result.push_str(&self.render_emphasis_hook(
                            tokens.tokens(),
                            &resolved,
                            &emphasis,
                        ));
                    } else {
                        let content = self.render_inline_tokens(tokens.tokens(), Some(&resolved));
                        result.push_str(&(self.theme.italic)(&content));
                        result.push_str(&style_prefix);
                    }
                }
                Token::Codespan { text, .. } => {
                    result.push_str(&(self.theme.code)(text));
                    result.push_str(&style_prefix);
                }
                Token::LatexInline { raw, text } => {
                    let value = if self.options.render_latex == Some(false) {
                        raw.clone()
                    } else {
                        latex_to_unicode(text)
                    };
                    result.push_str(&apply_text_with_newlines(&value));
                }
                Token::LatexLiteral { text, .. } => {
                    result.push_str(&apply_text_with_newlines(text));
                }
                Token::Link {
                    tokens, href, text, ..
                } => {
                    let link_text = self.render_inline_tokens(tokens.tokens(), Some(&resolved));
                    let styled_link = (self.theme.link)(&(self.theme.underline)(&link_text));
                    if get_capabilities().hyperlinks {
                        result.push_str(&hyperlink(&styled_link, href));
                        result.push_str(&style_prefix);
                    } else {
                        let href_for_comparison = href.strip_prefix("mailto:").unwrap_or(href);
                        if text == href || text == href_for_comparison {
                            result.push_str(&styled_link);
                            result.push_str(&style_prefix);
                        } else {
                            result.push_str(&styled_link);
                            result.push_str(&(self.theme.link_url)(&format!(" ({href})")));
                            result.push_str(&style_prefix);
                        }
                    }
                }
                Token::Br { .. } => result.push('\n'),
                Token::Del { tokens, .. } => {
                    if let Some(deleted) = self.theme.deleted.clone() {
                        result.push_str(&self.render_emphasis_hook(
                            tokens.tokens(),
                            &resolved,
                            &deleted,
                        ));
                    } else {
                        let content = self.render_inline_tokens(tokens.tokens(), Some(&resolved));
                        result.push_str(&(self.theme.strikethrough)(&content));
                        result.push_str(&style_prefix);
                    }
                }
                Token::Html { raw, .. } => result.push_str(&apply_text_with_newlines(raw)),
                other => {
                    let raw = other.raw().to_string();
                    result.push_str(&apply_text_with_newlines(&raw));
                }
            }
        }

        while !style_prefix.is_empty() && result.ends_with(&style_prefix) {
            result.truncate(result.len() - style_prefix.len());
        }
        result
    }

    fn ordered_list_marker(&self, item: &Token) -> Option<String> {
        let raw = item.raw();
        ORDERED_LIST_MARKER
            .exec(raw)
            .map(|captures| format!("{} ", captures.group_or(1, "")))
    }

    fn unordered_list_marker(&self, item: &Token) -> Option<String> {
        let raw = item.raw();
        UNORDERED_LIST_MARKER
            .exec(raw)
            .map(|captures| format!("{} ", captures.group_or(1, "")))
    }

    fn render_list(
        &mut self,
        token: &Token,
        depth: usize,
        width: usize,
        style_context: Option<&InlineStyleContext>,
    ) -> Vec<String> {
        let Token::List {
            items,
            ordered,
            start,
            loose,
            ..
        } = token
        else {
            return Vec::new();
        };
        let mut lines: Vec<String> = Vec::new();
        let indent = "    ".repeat(depth);
        let start_number = *start;

        for (index, item) in items.iter().enumerate() {
            let is_last_item = index == items.len() - 1;
            let bullet = if *ordered {
                if self.options.preserve_ordered_list_markers {
                    self.ordered_list_marker(item)
                        .unwrap_or_else(|| format!("{}. ", start_number + index as u32))
                } else {
                    format!("{}. ", start_number + index as u32)
                }
            } else if self.options.preserve_ordered_list_markers {
                self.unordered_list_marker(item)
                    .unwrap_or_else(|| "- ".to_string())
            } else {
                "- ".to_string()
            };
            let (task, checked, item_tokens) = match item {
                Token::ListItem {
                    task,
                    checked,
                    tokens,
                    ..
                } => (*task, *checked, tokens.as_slice()),
                _ => (false, false, &[][..]),
            };
            let task_marker = if task {
                format!("[{}] ", if checked { "x" } else { " " })
            } else {
                String::new()
            };
            let marker = format!("{bullet}{task_marker}");
            let first_prefix = format!("{indent}{}", (self.theme.list_bullet)(&marker));
            let continuation_prefix = format!("{indent}{}", " ".repeat(visible_width(&marker)));
            let item_width = 1.max(width.saturating_sub(visible_width(&first_prefix)));
            let mut rendered_any_line = false;

            for item_token in item_tokens {
                if let Token::List { .. } = item_token {
                    lines.extend(self.render_list(item_token, depth + 1, width, style_context));
                    rendered_any_line = true;
                    continue;
                }
                let item_lines =
                    self.render_token(item_token, item_width, None, style_context.cloned());
                for line in item_lines {
                    for wrapped_line in wrap_text_with_ansi(&line, item_width) {
                        let line_prefix = if rendered_any_line {
                            continuation_prefix.clone()
                        } else {
                            first_prefix.clone()
                        };
                        lines.push(format!("{line_prefix}{wrapped_line}"));
                        rendered_any_line = true;
                    }
                }
            }

            if !rendered_any_line {
                lines.push(first_prefix);
            }

            if *loose && !is_last_item {
                lines.push(String::new());
            }
        }

        lines
    }

    fn get_longest_word_width(&self, text: &str, max_width: Option<usize>) -> usize {
        let mut longest = 0usize;
        for word in text.split_whitespace() {
            if !word.is_empty() {
                longest = longest.max(visible_width(word));
            }
        }
        match max_width {
            Some(max_width) => longest.min(max_width),
            None => longest,
        }
    }

    fn wrap_cell_text(&self, text: &str, max_width: usize, style_prefix: &str) -> Vec<String> {
        let lines = wrap_text_with_ansi(text, 1.max(max_width));
        let count = lines.len();
        lines
            .into_iter()
            .enumerate()
            .map(|(index, line)| {
                let style_reset = if index < count - 1 {
                    "\u{1b}[22;23;24;25;27;28;29;39m"
                } else {
                    ""
                };
                format!("{line}{style_reset}{style_prefix}")
            })
            .collect()
    }

    fn render_table(
        &mut self,
        token: &Token,
        available_width: usize,
        next_token_type: Option<&str>,
        style_context: Option<&InlineStyleContext>,
    ) -> Vec<String> {
        let Token::Table {
            header, rows, raw, ..
        } = token
        else {
            return Vec::new();
        };
        let mut lines: Vec<String> = Vec::new();
        let num_cols = header.len();
        if num_cols == 0 {
            return lines;
        }

        let border_overhead = 3 * num_cols + 1;
        let available_for_cells = available_width as i64 - border_overhead as i64;
        if available_for_cells < num_cols as i64 {
            let mut fallback_lines = if raw.is_empty() {
                Vec::new()
            } else {
                wrap_text_with_ansi(raw, available_width)
            };
            if next_token_type.is_some_and(|value| value != "space") {
                fallback_lines.push(String::new());
            }
            return fallback_lines;
        }
        let available_for_cells = available_for_cells as usize;

        let max_unbroken_word_width = 30usize;
        let mut natural_widths: Vec<usize> = vec![0; num_cols];
        let mut min_word_widths: Vec<usize> = vec![0; num_cols];
        let mut header_texts: Vec<String> = Vec::with_capacity(num_cols);
        for (index, cell) in header.iter().enumerate() {
            let header_text = self.render_cell_tokens(&cell.tokens, style_context);
            natural_widths[index] = visible_width(&header_text);
            min_word_widths[index] =
                1.max(self.get_longest_word_width(&header_text, Some(max_unbroken_word_width)));
            header_texts.push(header_text);
        }
        let mut row_texts: Vec<Vec<String>> = Vec::with_capacity(rows.len());
        for row in rows {
            let mut cell_texts: Vec<String> = Vec::with_capacity(row.len());
            for (index, cell) in row.iter().enumerate() {
                let cell_text = self.render_cell_tokens(&cell.tokens, style_context);
                natural_widths[index] = natural_widths[index].max(visible_width(&cell_text));
                min_word_widths[index] = min_word_widths[index]
                    .max(self.get_longest_word_width(&cell_text, Some(max_unbroken_word_width)));
                cell_texts.push(cell_text);
            }
            row_texts.push(cell_texts);
        }

        let mut min_column_widths = min_word_widths.clone();
        let mut min_cells_width: usize = min_column_widths.iter().sum();

        if min_cells_width > available_for_cells {
            min_column_widths = vec![1; num_cols];
            let remaining = available_for_cells.saturating_sub(num_cols);
            if remaining > 0 {
                let total_weight: usize = min_word_widths
                    .iter()
                    .map(|width| width.saturating_sub(1))
                    .sum();
                let growth: Vec<usize> = min_word_widths
                    .iter()
                    .map(|width| {
                        let weight = width.saturating_sub(1);
                        (weight * remaining).checked_div(total_weight).unwrap_or(0)
                    })
                    .collect();
                for index in 0..num_cols {
                    min_column_widths[index] += growth[index];
                }
                let allocated: usize = growth.iter().sum();
                let mut leftover = remaining - allocated;
                let mut index = 0;
                while leftover > 0 && index < num_cols {
                    min_column_widths[index] += 1;
                    leftover -= 1;
                    index += 1;
                }
            }
            min_cells_width = min_column_widths.iter().sum();
        }

        let total_natural_width: usize = natural_widths.iter().sum::<usize>() + border_overhead;
        let column_widths: Vec<usize>;
        if total_natural_width <= available_width {
            column_widths = natural_widths
                .iter()
                .enumerate()
                .map(|(index, width)| (*width).max(min_column_widths[index]))
                .collect();
        } else {
            let total_grow_potential: usize = natural_widths
                .iter()
                .enumerate()
                .map(|(index, width)| width.saturating_sub(min_column_widths[index]))
                .sum();
            let extra_width = available_for_cells.saturating_sub(min_cells_width);
            let mut widths: Vec<usize> = min_column_widths
                .iter()
                .enumerate()
                .map(|(index, min_width)| {
                    let natural_width = natural_widths[index];
                    let min_width_delta = natural_width.saturating_sub(*min_width);
                    let grow = (min_width_delta * extra_width)
                        .checked_div(total_grow_potential)
                        .unwrap_or(0);
                    min_width + grow
                })
                .collect();
            let allocated: usize = widths.iter().sum();
            let mut remaining = available_for_cells.saturating_sub(allocated);
            while remaining > 0 {
                let mut grew = false;
                for index in 0..num_cols {
                    if remaining == 0 {
                        break;
                    }
                    if widths[index] < natural_widths[index] {
                        widths[index] += 1;
                        remaining -= 1;
                        grew = true;
                    }
                }
                if !grew {
                    break;
                }
            }
            column_widths = widths;
        }

        let top_border_cells: Vec<String> = column_widths
            .iter()
            .map(|width| "\u{2500}".repeat(*width))
            .collect();
        lines.push(format!(
            "\u{250c}\u{2500}{}\u{2500}\u{2510}",
            top_border_cells.join("\u{2500}\u{252c}\u{2500}")
        ));

        let style_prefix = style_context
            .map(|context| context.style_prefix.clone())
            .unwrap_or_default();
        let header_cell_lines: Vec<Vec<String>> = header_texts
            .iter()
            .enumerate()
            .map(|(index, text)| self.wrap_cell_text(text, column_widths[index], &style_prefix))
            .collect();
        let header_line_count = header_cell_lines.iter().map(Vec::len).max().unwrap_or(0);

        for line_index in 0..header_line_count {
            let row_parts: Vec<String> = header_cell_lines
                .iter()
                .enumerate()
                .map(|(column_index, cell_lines)| {
                    let text = cell_lines.get(line_index).cloned().unwrap_or_default();
                    let padded = format!(
                        "{text}{}",
                        " ".repeat(
                            column_widths[column_index].saturating_sub(visible_width(&text))
                        )
                    );
                    (self.theme.bold)(&padded)
                })
                .collect();
            lines.push(format!(
                "\u{2502} {} \u{2502}",
                row_parts.join(" \u{2502} ")
            ));
        }

        let separator_cells: Vec<String> = column_widths
            .iter()
            .map(|width| "\u{2500}".repeat(*width))
            .collect();
        let separator_line = format!(
            "\u{251c}\u{2500}{}\u{2500}\u{2524}",
            separator_cells.join("\u{2500}\u{253c}\u{2500}")
        );
        lines.push(separator_line.clone());

        for (row_index, row) in row_texts.iter().enumerate() {
            let row_cell_lines: Vec<Vec<String>> = row
                .iter()
                .enumerate()
                .map(|(index, text)| self.wrap_cell_text(text, column_widths[index], &style_prefix))
                .collect();
            let row_line_count = row_cell_lines.iter().map(Vec::len).max().unwrap_or(0);
            for line_index in 0..row_line_count {
                let row_parts: Vec<String> = row_cell_lines
                    .iter()
                    .enumerate()
                    .map(|(column_index, cell_lines)| {
                        let text = cell_lines.get(line_index).cloned().unwrap_or_default();
                        format!(
                            "{text}{}",
                            " ".repeat(
                                column_widths[column_index].saturating_sub(visible_width(&text))
                            )
                        )
                    })
                    .collect();
                lines.push(format!(
                    "\u{2502} {} \u{2502}",
                    row_parts.join(" \u{2502} ")
                ));
            }
            if row_index < rows.len() - 1 {
                lines.push(separator_line.clone());
            }
        }

        let bottom_border_cells: Vec<String> = column_widths
            .iter()
            .map(|width| "\u{2500}".repeat(*width))
            .collect();
        lines.push(format!(
            "\u{2514}\u{2500}{}\u{2500}\u{2518}",
            bottom_border_cells.join("\u{2500}\u{2534}\u{2500}")
        ));

        if next_token_type.is_some_and(|value| value != "space") {
            lines.push(String::new());
        }
        lines
    }

    fn render_cell_tokens(
        &mut self,
        inline: &crate::components::markdown_token::Inline,
        style_context: Option<&InlineStyleContext>,
    ) -> String {
        self.render_inline_tokens(inline.tokens(), style_context)
    }
}

static ORDERED_LIST_MARKER: LazyLock<crate::components::markdown_helpers::Rule> =
    LazyLock::new(|| {
        crate::components::markdown_helpers::Rule::new(r"^(?: {0,3})(\d{1,9}[.)])[ \t]+", "")
    });
static UNORDERED_LIST_MARKER: LazyLock<crate::components::markdown_helpers::Rule> =
    LazyLock::new(|| {
        crate::components::markdown_helpers::Rule::new(
            r"^(?: {0,3})([-+*])(?:[ \t]+|(?=\r?\n|$))",
            "",
        )
    });

fn trim_partial_closing_fences(tokens: &mut [Token]) {
    let Some(last) = tokens.last_mut() else {
        return;
    };
    match last {
        Token::List { items, .. } => {
            if let Some(Token::ListItem { tokens, .. }) = items.last_mut() {
                trim_partial_closing_fences(tokens);
            }
            return;
        }
        Token::Blockquote { tokens, .. } => {
            trim_partial_closing_fences(tokens);
            return;
        }
        Token::Code { .. } => {}
        _ => return,
    }
    let raw = last.raw().to_string();
    let marker = FENCE_MARKER
        .exec(&raw)
        .map(|captures| captures.group_or(1, "").to_string());
    let Some(marker) = marker else {
        return;
    };
    let last_line = raw.split('\n').next_back().unwrap_or("").to_string();
    if last_line.is_empty() || last_line.len() >= marker.len() {
        return;
    }
    let first = marker.chars().next().unwrap_or('`');
    if last_line != first.to_string().repeat(last_line.chars().count()) {
        return;
    }
    if let Token::Code { text, .. } = last {
        let trimmed = text
            .get(..text.len().saturating_sub(last_line.len()))
            .unwrap_or("")
            .to_string();
        let trimmed = trimmed.strip_suffix('\n').unwrap_or(&trimmed).to_string();
        *text = trimmed;
    }
}

static FENCE_MARKER: LazyLock<crate::components::markdown_helpers::Rule> =
    LazyLock::new(|| crate::components::markdown_helpers::Rule::new(r"^(`{3,}|~{3,})", ""));

#[cfg(test)]
mod streaming_bench_tests {
    use super::*;
    use std::time::Instant;

    impl Markdown {
        /// Preserved pre-incremental streaming render path (full normalize + lex + render + wrap
        /// + pad on every frame, skipping shared caches) for in-module before/after benchmarking.
        fn render_streaming_oneshot_baseline(&mut self, width: usize) -> Vec<String> {
            let content_width = 1.max(width.saturating_sub(self.padding_x * 2));
            if self.text.trim().is_empty() {
                return Vec::new();
            }
            let normalized_text = self.text.replace('\t', "   ");
            let tokens = lex_markdown(&normalized_text);

            let mut rendered_lines: Vec<String> = Vec::new();
            for index in 0..tokens.len() {
                let next_type = tokens.get(index + 1).map(Token::type_name);
                let token_lines = self.render_token(&tokens[index], content_width, next_type, None);
                rendered_lines.extend(token_lines);
            }

            let left_margin = " ".repeat(self.padding_x);
            let right_margin = " ".repeat(self.padding_x);
            let bg_fn = self
                .default_text_style
                .as_ref()
                .and_then(|style| style.bg_color.clone());
            let mut content_lines: Vec<String> = Vec::new();
            for line in &rendered_lines {
                Self::wrap_and_pad_line(
                    line,
                    content_width,
                    width,
                    &left_margin,
                    &right_margin,
                    bg_fn.as_ref(),
                    &mut content_lines,
                );
            }

            let empty_lines = self.build_padding_lines(width, bg_fn.as_ref());
            let mut result = Vec::with_capacity(empty_lines.len() * 2 + content_lines.len());
            result.extend_from_slice(&empty_lines);
            result.extend(content_lines);
            result.extend(empty_lines);
            if result.is_empty() {
                vec![String::new()]
            } else {
                result
            }
        }
    }

    fn bench_theme() -> MarkdownTheme {
        let wrap = |open: &'static str, close: &'static str| -> ThemeFn {
            Arc::new(move |text: &str| format!("\u{1b}[{open}m{text}\u{1b}[{close}m"))
        };
        let bold = wrap("1", "22");
        let dim = wrap("2", "22");
        let italic = wrap("3", "23");
        let underline = wrap("4", "24");
        let strikethrough = wrap("9", "29");
        let cyan = wrap("36", "39");
        let blue = wrap("34", "39");
        let yellow = wrap("33", "39");
        let green = wrap("32", "39");
        MarkdownTheme {
            id: 99_001,
            heading: {
                let (bold, cyan) = (bold.clone(), cyan.clone());
                Arc::new(move |text: &str| bold(&cyan(text)))
            },
            link: blue,
            link_url: dim.clone(),
            code: yellow,
            code_block: green,
            code_block_border: dim.clone(),
            quote: italic.clone(),
            quote_border: dim.clone(),
            hr: dim,
            list_bullet: cyan,
            bold,
            italic,
            strikethrough,
            underline,
            strong: None,
            emphasis: None,
            deleted: None,
            highlight_code: None,
            code_block_indent: None,
        }
    }

    fn sample_streaming_doc(sections: usize) -> String {
        let mut doc = String::with_capacity(sections * 520);
        for i in 0..sections {
            doc.push_str(&format!(
                "## Section {i}\n\n\
                 Paragraph {i} with **bold**, *italic*, `inline_{i}`, and 한글 🚀 text.\n\n\
                 - item {i}.1 with details\n\
                 - item {i}.2 with more details\n\n\
                 | Key | Value | Status |\n\
                 | --- | :---: | ---: |\n\
                 | row_{i}_a | 100 | ok |\n\
                 | row_{i}_b | 200 | done |\n\n\
                 ```rust\n\
                 fn section_{i}(x: usize) -> usize {{\n\
                     let acc = x + {i};\n\
                     acc * 2\n\
                 }}\n\
                 ```\n\n"
            ));
        }
        doc
    }

    fn chunk_boundaries(doc: &str, chunk_bytes: usize) -> Vec<usize> {
        let mut boundaries = Vec::new();
        let mut pos = 0usize;
        while pos < doc.len() {
            let mut next = (pos + chunk_bytes).min(doc.len());
            while next < doc.len() && !doc.is_char_boundary(next) {
                next += 1;
            }
            pos = next;
            boundaries.push(pos);
        }
        boundaries
    }

    fn run_streaming_bench_case(
        label: &str,
        doc: &str,
        chunk_bytes: usize,
        widths: &[usize],
        iters: usize,
    ) {
        let boundaries = chunk_boundaries(doc, chunk_bytes);

        // Parity check across every frame before timing.
        let mut baseline_md =
            Markdown::new("", 1, 0, bench_theme(), None, MarkdownOptions::default());
        let mut incremental_md =
            Markdown::new("", 1, 0, bench_theme(), None, MarkdownOptions::default());
        incremental_md.set_streaming(true);
        for (step, &end) in boundaries.iter().enumerate() {
            let width = widths[step % widths.len()];
            let prefix = &doc[..end];
            baseline_md.set_text(prefix);
            incremental_md.set_text(prefix);
            assert_eq!(
                incremental_md.render(width),
                baseline_md.render_streaming_oneshot_baseline(width),
                "benchmark parity mismatch ({label}) at prefix_bytes={end} width={width}"
            );
        }

        // Alternate before/after measurements in one run.
        let mut baseline_ms = Vec::with_capacity(iters);
        let mut incremental_ms = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let mut md = Markdown::new("", 1, 0, bench_theme(), None, MarkdownOptions::default());
            let mut checksum = 0usize;
            for (step, &end) in boundaries.iter().enumerate() {
                let width = widths[step % widths.len()];
                md.set_text(&doc[..end]);
                checksum += md.render_streaming_oneshot_baseline(width).len();
            }
            baseline_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            assert!(checksum > 0);

            let t1 = Instant::now();
            let mut md = Markdown::new("", 1, 0, bench_theme(), None, MarkdownOptions::default());
            md.set_streaming(true);
            let mut checksum2 = 0usize;
            for (step, &end) in boundaries.iter().enumerate() {
                let width = widths[step % widths.len()];
                md.set_text(&doc[..end]);
                checksum2 += md.render(width).len();
            }
            incremental_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(checksum, checksum2);
        }

        let avg_base: f64 = baseline_ms.iter().sum::<f64>() / baseline_ms.len() as f64;
        let avg_inc: f64 = incremental_ms.iter().sum::<f64>() / incremental_ms.len() as f64;
        eprintln!(
            "streaming_markdown bench [{label}] ({} bytes, {} frames): baseline={:.3}ms ({:?}) incremental={:.3}ms ({:?}) speedup={:.2}x",
            doc.len(),
            boundaries.len(),
            avg_base,
            baseline_ms,
            avg_inc,
            incremental_ms,
            avg_base / avg_inc.max(0.000_001)
        );
    }

    #[test]
    fn bench_streaming_markdown_before_vs_after() {
        let iters = if cfg!(debug_assertions) { 2 } else { 5 };

        let doc_2kb = sample_streaming_doc(5);
        run_streaming_bench_case("2kb_answer_32b", &doc_2kb, 32, &[80], iters);
        run_streaming_bench_case("2kb_answer_64b", &doc_2kb, 64, &[80], iters);

        let doc_12kb = sample_streaming_doc(24);
        run_streaming_bench_case("12kb_answer_64b", &doc_12kb, 64, &[80], iters);

        // Slower / adversarial cases: tiny reply, late link def invalidation, and frequent resizes.
        let tiny_doc =
            "Short answer with **bold** and `code`.\n\n- bullet one\n- bullet two\n\nDone.\n";
        run_streaming_bench_case("tiny_76b_16b", tiny_doc, 16, &[80], iters);

        let mut doc_2kb_late_def = format!("Lead with [target][late].\n\n{doc_2kb}");
        doc_2kb_late_def.push_str("[late]: https://example.com/late-definition\n");
        run_streaming_bench_case("2kb_late_link_def_32b", &doc_2kb_late_def, 32, &[80], iters);

        run_streaming_bench_case(
            "2kb_width_resize_32b",
            &doc_2kb,
            32,
            &[80, 64, 100, 48],
            iters,
        );
    }
}
