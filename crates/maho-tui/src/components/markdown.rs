//! Port of senpi `packages/tui/src/components/markdown.ts`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use indexmap::IndexMap;

use crate::components::latex::latex_to_unicode;
use crate::components::markdown_lexer::Lexer;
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
    cached_tokens_source: Option<String>,
    cached_tokens: Option<Arc<Vec<Token>>>,
    streaming: bool,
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
            cached_tokens_source: None,
            cached_tokens: None,
            streaming: false,
        }
    }

    /// Marks the text as a streaming intermediate state: renders skip the shared parse and
    /// render caches, whose entries would never be hit again once the next delta arrives.
    pub fn set_streaming(&mut self, streaming: bool) {
        self.streaming = streaming;
    }

    pub fn set_text(&mut self, text: &str) {
        if self.text == text {
            return;
        }
        self.text = text.to_string();
        self.cached_tokens_source = None;
        self.cached_tokens = None;
        self.invalidate();
    }

    pub fn invalidate(&mut self) {
        self.cached_text = None;
        self.cached_width = None;
        self.cached_lines = None;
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
            self.cached_text = Some(self.text.clone());
            self.cached_width = Some(width);
            self.cached_lines = Some(result.clone());
            return result;
        }

        let normalized_text = self.text.replace('\t', "   ");
        // PERF-DIVERGENCE(senpi markdown.ts): upstream looks up and inserts every rendered text in
        // renderCache/parseCache; a streaming intermediate state is never rendered again once the
        // next delta lands, so it skips the content hash, both lookups and both inserts (and the
        // source and line copies they hold). The lexed tokens and rendered lines are the same.
        let cache_keys = if self.streaming {
            None
        } else {
            match self.cached_render(&normalized_text, width, content_width) {
                Ok(keys) => Some(keys),
                Err(lines) => return lines,
            }
        };

        let tokens: Arc<Vec<Token>> = if !self.streaming
            && self.cached_tokens_source.as_deref() == Some(normalized_text.as_str())
            && let Some(tokens) = &self.cached_tokens
        {
            // PERF-DIVERGENCE(senpi markdown.ts): upstream only caches parsed tokens in the global
            // 128-entry parseCache, which thrashes on resizes of large transcripts. Keeping the
            // parsed tokens on the Markdown instance avoids re-lexing and mutex contention across
            // width changes while producing identical tokens.
            Arc::clone(tokens)
        } else {
            let resolved = match &cache_keys {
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
            if !self.streaming {
                self.cached_tokens_source = Some(normalized_text);
                self.cached_tokens = Some(Arc::clone(&resolved));
            }
            resolved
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

        if result.is_empty() {
            vec![String::new()]
        } else {
            result
        }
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
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::{Markdown, MarkdownOptions, MarkdownTheme, clear_render_cache};

    fn test_theme() -> MarkdownTheme {
        let id_fn: super::ThemeFn = Arc::new(|text: &str| text.to_string());
        MarkdownTheme {
            id: 1,
            heading: Arc::clone(&id_fn),
            link: Arc::clone(&id_fn),
            link_url: Arc::clone(&id_fn),
            code: Arc::clone(&id_fn),
            code_block: Arc::clone(&id_fn),
            code_block_border: Arc::clone(&id_fn),
            quote: Arc::clone(&id_fn),
            quote_border: Arc::clone(&id_fn),
            hr: Arc::clone(&id_fn),
            list_bullet: Arc::clone(&id_fn),
            bold: Arc::clone(&id_fn),
            italic: Arc::clone(&id_fn),
            strikethrough: Arc::clone(&id_fn),
            underline: Arc::clone(&id_fn),
            strong: None,
            emphasis: None,
            deleted: None,
            highlight_code: None,
            code_block_indent: None,
        }
    }

    #[test]
    fn resize_reuses_per_instance_tokens_without_parse_cache_thrash() {
        clear_render_cache();
        let theme = test_theme();
        let mut items: Vec<Markdown> = (0..180)
            .map(|i| {
                Markdown::new(
                    &format!(
                        "## Turn {i}\n\nParagraph with **bold**, *italic*, and `inline_code_{i}` that wraps across widths.\n\n- item a {i}\n- item b {i}"
                    ),
                    1,
                    0,
                    theme.clone(),
                    None,
                    MarkdownOptions::default(),
                )
            })
            .collect();

        for item in &mut items {
            let _ = item.render(120);
            assert!(item.cached_tokens.is_some());
        }

        // set_text with identical content (e.g. TransformedMarkdown on resize) must keep tokens.
        let same_text = items[0].text.clone();
        items[0].set_text(&same_text);
        assert!(items[0].cached_tokens.is_some());

        // set_text with new content invalidates tokens.
        items[0].set_text("## Updated\n\nNew content");
        assert!(items[0].cached_tokens.is_none());
        let updated = items[0].render(80);
        let mut fresh_updated = Markdown::new(
            "## Updated\n\nNew content",
            1,
            0,
            theme.clone(),
            None,
            MarkdownOptions::default(),
        );
        assert_eq!(updated, fresh_updated.render(80));

        // Re-rendering all remaining items at a new width matches fresh Markdown instances.
        for item in items.iter_mut().skip(1) {
            let resized = item.render(80);
            let mut fresh = Markdown::new(
                &item.text,
                1,
                0,
                theme.clone(),
                None,
                MarkdownOptions::default(),
            );
            assert_eq!(resized, fresh.render(80));
        }
    }

    #[test]
    fn benchmark_resize_relayout_before_after() {
        const COUNT: usize = 240;
        let theme = test_theme();
        let texts: Vec<String> = (0..COUNT)
            .map(|i| {
                format!(
                    "### Response {i}\n\nHere is a **detailed** answer for turn {i} with `code_{i}` and [a link](https://example.com/{i}) spanning multiple words.\n\n```rust\nfn turn_{i}(x: usize) -> usize {{ x + {i} }}\n```\n\n- bullet one for {i}\n- bullet two for {i}"
                )
            })
            .collect();

        let mut items: Vec<Markdown> = texts
            .iter()
            .map(|t| Markdown::new(t, 1, 0, theme.clone(), None, MarkdownOptions::default()))
            .collect();
        for item in &mut items {
            let _ = item.render(120);
        }

        // Legacy behavior: no per-instance token cache, so >128 distinct turns thrash PARSE_CACHE.
        clear_render_cache();
        let mut legacy_items: Vec<Markdown> = texts
            .iter()
            .map(|t| Markdown::new(t, 1, 0, theme.clone(), None, MarkdownOptions::default()))
            .collect();
        for item in &mut legacy_items {
            let _ = item.render(120);
            item.cached_tokens_source = None;
            item.cached_tokens = None;
        }
        let legacy_start = Instant::now();
        let legacy_out: Vec<Vec<String>> = legacy_items.iter_mut().map(|m| m.render(80)).collect();
        let legacy_elapsed = legacy_start.elapsed();

        // New behavior: per-instance token cache avoids re-lexing and PARSE_CACHE contention.
        clear_render_cache();
        let new_start = Instant::now();
        let new_out: Vec<Vec<String>> = items.iter_mut().map(|m| m.render(80)).collect();
        let new_elapsed = new_start.elapsed();

        assert_eq!(new_out, legacy_out);
        eprintln!(
            "markdown_resize_bench ({COUNT} blocks 120->80): old={legacy_elapsed:?} new={new_elapsed:?}"
        );
    }
}
