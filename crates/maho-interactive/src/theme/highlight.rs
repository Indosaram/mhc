use super::theme::{Theme, ThemeColor};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use syntect::{
    parsing::{ParseState, ScopeStack, SyntaxSet},
    util::LinesWithEndings,
};
/// senpi's `utils/syntax-highlight.ts` registers 20 highlight.js languages eagerly, and
/// `supportsLanguage` accepts only those names and their aliases (case-insensitive). Each maps to
/// its highlight.js name and the two-face (bat) grammar that stands in for it here.
fn eager_language(lang: &str) -> Option<(&'static str, &'static str)> {
    let language = match lang.to_ascii_lowercase().as_str() {
        "python" | "py" | "gyp" | "ipython" => ("python", "Python"),
        "java" | "jsp" => ("java", "Java"),
        "go" | "golang" => ("go", "Go"),
        "javascript" | "js" | "jsx" | "mjs" | "cjs" => ("javascript", "JavaScript"),
        "json" => ("json", "JSON"),
        "cpp" | "cc" | "c++" | "h++" | "hpp" | "hh" | "hxx" | "cxx" => ("cpp", "C++"),
        "typescript" | "ts" | "tsx" | "mts" | "cts" => ("typescript", "TypeScript"),
        "php" => ("php", "PHP Source"),
        "ruby" | "rb" | "gemspec" | "podspec" | "thor" | "irb" => ("ruby", "Ruby"),
        "c" | "h" => ("c", "C"),
        "csharp" | "cs" | "c#" => ("csharp", "C#"),
        "nix" | "nixos" => ("nix", "Nix"),
        "bash" | "sh" | "zsh" => ("bash", "Bourne Again Shell (bash)"),
        "rust" | "rs" => ("rust", "Rust"),
        "scala" => ("scala", "Scala"),
        "kotlin" | "kt" | "kts" | "ktm" | "ktx" => ("kotlin", "Kotlin"),
        "swift" => ("swift", "Swift"),
        "dart" => ("dart", "Dart"),
        "groovy" => ("groovy", "Groovy"),
        "perl" | "pl" | "pm" => ("perl", "Perl"),
        "lua" | "pluto" => ("lua", "Lua"),
        _ => return None,
    };
    Some(language)
}
/// senpi `loadAllHighlightLanguages`: after it runs, every language the full highlight.js bundle
/// knows is highlighted, not just the eager twenty. Here the full bundle is two-face's grammar set,
/// looked up by name or file-extension token.
static ALL_LANGUAGES_LOADED: AtomicBool = AtomicBool::new(false);
pub fn load_all_highlight_languages() {
    ALL_LANGUAGES_LOADED.store(true, Ordering::Relaxed);
}
/// senpi `supportsLanguage`.
pub fn supports_language(name: &str) -> bool {
    resolve_language(name, ALL_LANGUAGES_LOADED.load(Ordering::Relaxed)).is_some()
}
/// The highlight.js name and grammar for `lang`: an eager language always, any grammar two-face
/// carries once all languages are loaded.
fn resolve_language(
    lang: &str,
    all_loaded: bool,
) -> Option<(String, &'static syntect::parsing::SyntaxReference)> {
    let syntax_set = syntax_set();
    if let Some((name, grammar)) = eager_language(lang) {
        return syntax_set
            .find_syntax_by_name(grammar)
            .map(|syntax| (name.to_owned(), syntax));
    }
    if !all_loaded || lang.is_empty() {
        return None;
    }
    let syntax = syntax_set.find_syntax_by_token(lang)?;
    Some((lang.to_ascii_lowercase(), syntax))
}
fn syntax_set() -> &'static SyntaxSet {
    static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
    SYNTAX_SET.get_or_init(two_face::syntax::extra_newlines)
}
/// Loads the grammar set on a background thread, so the first highlighted code block does not
/// stall the render thread on it. A render that needs it earlier waits on the same `OnceLock`.
pub fn warm_syntax_set() {
    // PERF-DIVERGENCE(utils/syntax-highlight.ts): upstream registers its languages while the module loads on the main thread; the port loads the grammar set on a background thread after startup.
    std::thread::spawn(|| {
        syntax_set();
    });
}
const PRIMITIVE_TYPES: &[&str] = &[
    "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f32",
    "f64", "bool", "char", "str", "int", "long", "short", "float", "double", "void", "unsigned",
    "signed", "byte", "boolean", "string", "auto", "size_t", "wchar_t", "uint", "rune", "error",
];
/// highlight.js `meta` spans (attributes, decorators, annotations, preprocessor lines).
fn is_meta(scope: &str) -> bool {
    [
        "meta.annotation",
        "meta.decorator",
        "meta.attribute",
        "meta.preprocessor",
    ]
    .iter()
    .any(|prefix| scope.starts_with(prefix))
}
/// Maps one TextMate scope onto the highlight.js class it stands for. `None` lets the enclosing
/// scope decide.
fn scope_class(scope: &str, text: &str, lang: &str) -> Option<&'static str> {
    let word = text.trim();
    let is_word = word.chars().any(char::is_alphanumeric);
    let starts = |prefix: &str| scope.starts_with(prefix);
    if starts("markup.inserted") {
        Some("addition")
    } else if starts("markup.deleted") {
        Some("deletion")
    } else if lang == "json" && starts("punctuation.definition.string") {
        Some("string")
    } else if lang == "json" && starts("punctuation") {
        Some("punctuation")
    } else if lang == "json" && starts("string.quoted.double.json") && scope.contains("key") {
        Some("attr")
    } else if lang == "json" && starts("constant.language") {
        Some("keyword")
    } else if starts("comment") {
        Some("comment")
    } else if starts("string") || starts("storage.type.string") {
        Some("string")
    } else if starts("constant.numeric")
        || starts("constant.language")
        || starts("storage.type.numeric")
    {
        Some("number")
    } else if starts("keyword.operator") {
        // Word operators (`as`, `new`, `typeof`) are keywords in highlight.js; symbolic operators
        // carry the `operator` class only in the grammars that emit it.
        if is_word {
            Some("keyword")
        } else if matches!(lang, "swift" | "nix") {
            Some("operator")
        } else {
            None
        }
    } else if starts("keyword") || starts("storage.modifier") {
        Some("keyword")
    } else if !is_word && starts("storage.type") {
        None
    } else if starts("storage.type") {
        let primitive = [
            "storage.type.primitive",
            "storage.type.void",
            "storage.type.buildin",
        ]
        .iter()
        .any(|prefix| scope.starts_with(prefix));
        if primitive || PRIMITIVE_TYPES.contains(&word) || word.starts_with(char::is_uppercase) {
            Some("type")
        } else {
            Some("keyword")
        }
    } else if starts("support.function")
        || starts("support.macro")
        || starts("support.type")
        || starts("support.class")
        || starts("support.constant")
        || starts("support.variable")
    {
        Some("built_in")
    } else if starts("entity.name.tag") {
        Some("name")
    } else if starts("entity.name")
        || starts("entity.other.inherited-class")
        || (lang != "bash" && starts("variable.function"))
    {
        Some("title")
    } else if starts("variable.parameter.option") {
        None
    } else if starts("entity.other.attribute-name") {
        Some("attr")
    } else if starts("variable.parameter") {
        Some("params")
    } else if starts("variable.language")
        || starts("variable.object.property")
        || (lang == "bash" && starts("variable.other.readwrite"))
    {
        Some("variable")
    } else if starts("punctuation.definition.tag") || (lang == "rust" && word == "->") {
        Some("punctuation")
    } else if is_meta(scope) {
        Some("meta")
    } else {
        None
    }
}
/// senpi `buildCliHighlightTheme`: the theme colour of each highlight.js class (`emphasis`,
/// `strong` and `link` are text attributes there and never produced by `scope_class`).
fn class_color(class: &str) -> Option<ThemeColor> {
    Some(match class {
        "keyword" | "name" => ThemeColor::SyntaxKeyword,
        "built_in" | "class" | "type" => ThemeColor::SyntaxType,
        "literal" | "number" => ThemeColor::SyntaxNumber,
        "regexp" | "string" => ThemeColor::SyntaxString,
        "comment" | "doctag" => ThemeColor::SyntaxComment,
        "meta" => ThemeColor::Muted,
        "function" | "title" => ThemeColor::SyntaxFunction,
        "tag" | "punctuation" => ThemeColor::SyntaxPunctuation,
        "attr" | "variable" | "params" => ThemeColor::SyntaxVariable,
        "operator" => ThemeColor::SyntaxOperator,
        "addition" => ThemeColor::ToolDiffAdded,
        "deletion" => ThemeColor::ToolDiffRemoved,
        _ => return None,
    })
}
/// Like highlight.js, the innermost scope with a class wins; inside a `meta` span only strings,
/// comments, literals and keywords keep their own class.
/// `scopes` is the stack innermost-first, stringified once per stack change; `in_meta` is whether
/// any of them is a `meta` span.
fn token_class(scopes: &[String], in_meta: bool, text: &str, lang: &str) -> Option<&'static str> {
    if lang == "json"
        && scopes
            .iter()
            .any(|scope| scope.starts_with("meta.mapping.key"))
    {
        return Some("attr");
    }
    // highlight.js draws a regex literal (flags and quantifiers included) as one `regexp` span.
    if scopes
        .iter()
        .any(|scope| scope.starts_with("string.regexp"))
    {
        return Some("regexp");
    }
    let class = scopes
        .iter()
        .find_map(|scope| scope_class(scope, text, lang));
    let keeps_class = matches!(
        class.and_then(class_color),
        Some(
            ThemeColor::SyntaxString
                | ThemeColor::SyntaxComment
                | ThemeColor::SyntaxNumber
                | ThemeColor::SyntaxKeyword
        )
    );
    if !keeps_class && in_meta {
        return Some("meta");
    }
    class
}
/// One highlighted run: the highlight.js class it carries (`None` for unclassed text) and its text.
pub type HighlightRun = (Option<&'static str>, String);
/// The tokenizer behind senpi `highlight` (`utils/syntax-highlight.ts`): `code` split into runs of
/// highlight.js classes. `Err` mirrors `hljs.highlight` throwing for a language it does not know.
pub fn highlight_runs(code: &str, lang: &str) -> Result<Vec<HighlightRun>, String> {
    let all_loaded = ALL_LANGUAGES_LOADED.load(Ordering::Relaxed);
    let (language, syntax) = resolve_language(lang, all_loaded)
        .ok_or_else(|| format!("Unknown language: \"{lang}\""))?;
    tokenize(code, &language, syntax).ok_or_else(|| format!("Could not highlight {language}"))
}
fn tokenize(
    code: &str,
    language: &str,
    syntax: &syntect::parsing::SyntaxReference,
) -> Option<Vec<HighlightRun>> {
    let syntax_set = syntax_set();
    let mut parser = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut runs: Vec<HighlightRun> = Vec::new();
    let mut scopes: Vec<String> = Vec::new();
    let mut in_meta = false;
    let mut scopes_stale = false;
    let refresh =
        |stack: &ScopeStack, scopes: &mut Vec<String>, in_meta: &mut bool, stale: &mut bool| {
            if *stale {
                *scopes = stack
                    .as_slice()
                    .iter()
                    .rev()
                    .map(|s| s.to_string())
                    .collect();
                *in_meta = scopes.iter().any(|scope| is_meta(scope));
                *stale = false;
            }
        };
    for line in LinesWithEndings::from(code) {
        let ops = parser.parse_line(line, syntax_set).ok()?;
        let mut previous = 0;
        for (index, op) in ops {
            if index > previous {
                let text = &line[previous..index];
                refresh(&stack, &mut scopes, &mut in_meta, &mut scopes_stale);
                append_run(
                    &mut runs,
                    token_class(&scopes, in_meta, text, language),
                    text,
                );
            }
            stack.apply(&op).ok()?;
            scopes_stale = true;
            previous = index;
        }
        if previous < line.len() {
            let text = &line[previous..];
            refresh(&stack, &mut scopes, &mut in_meta, &mut scopes_stale);
            append_run(
                &mut runs,
                token_class(&scopes, in_meta, text, language),
                text,
            );
        }
    }
    Some(runs)
}
const INCREMENTAL_HIGHLIGHT_SLOTS: usize = 4;
const MAX_CACHED_HIGHLIGHT_BYTES: usize = 256 * 1024;
const MAX_CACHED_HIGHLIGHT_LINES: usize = 4096;

/// All foreground `ThemeColor` slots that `class_color` can emit. Keying the incremental
/// highlight cache on the resolved ANSI sequences (in addition to grammar pointer & language)
/// eliminates ABA pointer-reuse hazards when a `Theme` is dropped and a new theme (e.g. dark
/// <-> light switch or `ColorMode` change) is allocated at the same heap address.
const HIGHLIGHT_PALETTE_COLORS: [ThemeColor; 12] = [
    ThemeColor::SyntaxKeyword,
    ThemeColor::SyntaxType,
    ThemeColor::SyntaxNumber,
    ThemeColor::SyntaxString,
    ThemeColor::SyntaxComment,
    ThemeColor::Muted,
    ThemeColor::SyntaxFunction,
    ThemeColor::SyntaxPunctuation,
    ThemeColor::SyntaxVariable,
    ThemeColor::SyntaxOperator,
    ThemeColor::ToolDiffAdded,
    ThemeColor::ToolDiffRemoved,
];

fn highlight_palette_key(theme: &Theme) -> [String; 12] {
    std::array::from_fn(|idx| theme.get_fg_ansi(HIGHLIGHT_PALETTE_COLORS[idx]))
}

struct IncrementalHighlightState {
    palette: [String; 12],
    syntax_ptr: usize,
    language: String,
    all_loaded: bool,
    /// Complete lines (always empty or ending with `'\n'`) parsed into `parser`/`stack`.
    committed_code: String,
    parser: ParseState,
    stack: ScopeStack,
    /// Highlighted output lines that are permanently finalized (never affected by appended lines).
    finalized_lines: Vec<String>,
    /// Unfinalized color runs after the last finalized line boundary (typically empty; non-empty
    /// only during multi-line colored spans like `/* ... */` or after a Rust line ending in `let`).
    pending_runs: Vec<(Option<ThemeColor>, String)>,
}

static INCREMENTAL_HIGHLIGHT_CACHE: LazyLock<Mutex<Vec<IncrementalHighlightState>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

fn refresh_scopes(
    stack: &ScopeStack,
    scopes: &mut Vec<String>,
    in_meta: &mut bool,
    stale: &mut bool,
) {
    if *stale {
        *scopes = stack
            .as_slice()
            .iter()
            .rev()
            .map(|s| s.to_string())
            .collect();
        *in_meta = scopes.iter().any(|scope| is_meta(scope));
        *stale = false;
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_line_into_color_runs(
    line: &str,
    parser: &mut ParseState,
    stack: &mut ScopeStack,
    scopes: &mut Vec<String>,
    in_meta: &mut bool,
    scopes_stale: &mut bool,
    language: &str,
    syntax_set: &SyntaxSet,
    runs: &mut Vec<(Option<ThemeColor>, String)>,
) -> Option<()> {
    let ops = parser.parse_line(line, syntax_set).ok()?;
    let mut previous = 0;
    for (index, op) in ops {
        if index > previous {
            let text = &line[previous..index];
            refresh_scopes(stack, scopes, in_meta, scopes_stale);
            let color = token_class(scopes, *in_meta, text, language).and_then(class_color);
            append_run(runs, color, text);
        }
        stack.apply(&op).ok()?;
        *scopes_stale = true;
        previous = index;
    }
    if previous < line.len() {
        let text = &line[previous..];
        refresh_scopes(stack, scopes, in_meta, scopes_stale);
        let color = token_class(scopes, *in_meta, text, language).and_then(class_color);
        append_run(runs, color, text);
    }
    Some(())
}

fn can_finalize_line(
    pending_runs: &[(Option<ThemeColor>, String)],
    raw_line: &str,
    language: &str,
) -> bool {
    let ends_uncolored_nl = pending_runs
        .last()
        .is_some_and(|(color, text)| color.is_none() && text.ends_with('\n'));
    if !ends_uncolored_nl {
        return false;
    }
    if language == "rust" {
        let trimmed = raw_line.trim_end();
        if trimmed.is_empty() || trimmed.ends_with("let") || trimmed.contains('\x1b') {
            return false;
        }
    }
    true
}

fn render_color_runs(
    theme: &Theme,
    runs: &[(Option<ThemeColor>, String)],
    language: &str,
) -> String {
    let mut output = String::new();
    for (color, text) in runs {
        if let Some(color) = color {
            let trimmed = text.trim_end_matches('\n');
            output.push_str(&theme.fg(*color, trimmed));
            output.push_str(&text[trimmed.len()..]);
        } else {
            output.push_str(text);
        }
    }
    // highlight.js's Rust grammar marks the binding after `let` as a variable; the TextMate
    // grammar has no scope for it.
    static LET_BINDING: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(r"let(?:\x1b\[[0-9;]*m)*\s+([a-zA-Z_][a-zA-Z0-9_]*)").ok()
    });
    if language == "rust"
        && let Some(re) = LET_BINDING.as_ref()
    {
        output = re
            .replace_all(&output, |caps: &regex::Captures<'_>| {
                let all = caps.get(0).map_or("", |m| m.as_str());
                let variable = caps.get(1).map_or("", |m| m.as_str());
                format!(
                    "{}{}",
                    &all[..all.len() - variable.len()],
                    theme.fg(ThemeColor::SyntaxVariable, variable)
                )
            })
            .into_owned();
    }
    output
}

fn highlight_code_incremental(
    theme: &Theme,
    code: &str,
    language: &str,
    syntax: &'static syntect::parsing::SyntaxReference,
    all_loaded: bool,
    last_nl: usize,
) -> Option<Vec<String>> {
    let complete_prefix = &code[..=last_nl];
    let incomplete_tail = &code[last_nl + 1..];
    let palette = highlight_palette_key(theme);
    let syntax_ptr = std::ptr::from_ref(syntax) as usize;
    let syntax_set = syntax_set();

    let mut state = {
        let mut cache = INCREMENTAL_HIGHLIGHT_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hit_idx = cache.iter().position(|entry| {
            entry.syntax_ptr == syntax_ptr
                && entry.all_loaded == all_loaded
                && entry.language == language
                && entry.palette == palette
                && complete_prefix.len() >= entry.committed_code.len()
                && complete_prefix.starts_with(&entry.committed_code)
        });
        match hit_idx {
            Some(idx) => cache.remove(idx),
            None => IncrementalHighlightState {
                palette,
                syntax_ptr,
                language: language.to_owned(),
                all_loaded,
                committed_code: String::new(),
                parser: ParseState::new(syntax),
                stack: ScopeStack::new(),
                finalized_lines: Vec::new(),
                pending_runs: Vec::new(),
            },
        }
    };

    let new_complete = &complete_prefix[state.committed_code.len()..];
    let mut scopes: Vec<String> = Vec::new();
    let mut in_meta = false;
    let mut scopes_stale = true;
    if !new_complete.is_empty() {
        for line in LinesWithEndings::from(new_complete) {
            parse_line_into_color_runs(
                line,
                &mut state.parser,
                &mut state.stack,
                &mut scopes,
                &mut in_meta,
                &mut scopes_stale,
                language,
                syntax_set,
                &mut state.pending_runs,
            )?;
            if can_finalize_line(&state.pending_runs, line, language) {
                let rendered = render_color_runs(theme, &state.pending_runs, language);
                let stripped = rendered.strip_suffix('\n').unwrap_or(&rendered);
                state
                    .finalized_lines
                    .extend(stripped.split('\n').map(str::to_owned));
                state.pending_runs.clear();
            }
        }
        state.committed_code.push_str(new_complete);
    }

    let mut result = state.finalized_lines.clone();
    let mut tail_runs = state.pending_runs.clone();
    if !incomplete_tail.is_empty() {
        let mut tail_parser = state.parser.clone();
        let mut tail_stack = state.stack.clone();
        let mut tail_scopes_stale = true;
        parse_line_into_color_runs(
            incomplete_tail,
            &mut tail_parser,
            &mut tail_stack,
            &mut scopes,
            &mut in_meta,
            &mut tail_scopes_stale,
            language,
            syntax_set,
            &mut tail_runs,
        )?;
    }

    let tail_output = render_color_runs(theme, &tail_runs, language);
    result.extend(tail_output.split('\n').map(str::to_owned));

    if state.committed_code.len() <= MAX_CACHED_HIGHLIGHT_BYTES
        && state.finalized_lines.len() <= MAX_CACHED_HIGHLIGHT_LINES
    {
        let mut cache = INCREMENTAL_HIGHLIGHT_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.insert(0, state);
        if cache.len() > INCREMENTAL_HIGHLIGHT_SLOTS {
            cache.truncate(INCREMENTAL_HIGHLIGHT_SLOTS);
        }
    }
    Some(result)
}

pub fn highlight_code(theme: &Theme, code: &str, lang: Option<&str>) -> Vec<String> {
    highlight_code_with(
        theme,
        code,
        lang,
        ALL_LANGUAGES_LOADED.load(Ordering::Relaxed),
    )
}
fn highlight_code_with(
    theme: &Theme,
    code: &str,
    lang: Option<&str>,
    all_loaded: bool,
) -> Vec<String> {
    let Some((language, syntax)) = lang.and_then(|lang| resolve_language(lang, all_loaded)) else {
        return code
            .split('\n')
            .map(|line| theme.fg(ThemeColor::MdCodeBlock, line))
            .collect();
    };
    if let Some(last_nl) = code.rfind('\n')
        && let Some(lines) =
            highlight_code_incremental(theme, code, &language, syntax, all_loaded, last_nl)
    {
        return lines;
    }
    let Some(class_runs) = tokenize(code, &language, syntax) else {
        return code.split('\n').map(str::to_owned).collect();
    };
    let mut runs: Vec<(Option<ThemeColor>, String)> = Vec::new();
    for (class, text) in &class_runs {
        append_run(&mut runs, class.and_then(class_color), text);
    }
    let output = render_color_runs(theme, &runs, &language);
    output.split('\n').map(str::to_owned).collect()
}
fn append_run<T: PartialEq>(runs: &mut Vec<(Option<T>, String)>, class: Option<T>, text: &str) {
    if let Some((old, run)) = runs.last_mut()
        && *old == class
    {
        run.push_str(text);
        return;
    }
    runs.push((class, text.into()));
}
pub fn get_language_from_path(path: &str) -> Option<&'static str> {
    let extension = path.rsplit('.').next()?.to_ascii_lowercase();
    match extension.as_str() {
        "ts" => Some("typescript"),
        "tsx" => Some("typescript"),
        "js" => Some("javascript"),
        "jsx" => Some("javascript"),
        "mjs" => Some("javascript"),
        "cjs" => Some("javascript"),
        "py" => Some("python"),
        "rb" => Some("ruby"),
        "rs" => Some("rust"),
        "go" => Some("go"),
        "java" => Some("java"),
        "kt" => Some("kotlin"),
        "swift" => Some("swift"),
        "c" => Some("c"),
        "h" => Some("c"),
        "cpp" => Some("cpp"),
        "cc" => Some("cpp"),
        "cxx" => Some("cpp"),
        "hpp" => Some("cpp"),
        "cs" => Some("csharp"),
        "php" => Some("php"),
        "sh" => Some("bash"),
        "bash" => Some("bash"),
        "zsh" => Some("bash"),
        "fish" => Some("fish"),
        "ps1" => Some("powershell"),
        "sql" => Some("sql"),
        "html" => Some("html"),
        "htm" => Some("html"),
        "css" => Some("css"),
        "scss" => Some("scss"),
        "sass" => Some("sass"),
        "less" => Some("less"),
        "json" => Some("json"),
        "yaml" => Some("yaml"),
        "yml" => Some("yaml"),
        "toml" => Some("toml"),
        "xml" => Some("xml"),
        "md" => Some("markdown"),
        "markdown" => Some("markdown"),
        "dockerfile" => Some("dockerfile"),
        "makefile" => Some("makefile"),
        "cmake" => Some("cmake"),
        "lua" => Some("lua"),
        "perl" => Some("perl"),
        "r" => Some("r"),
        "scala" => Some("scala"),
        "clj" => Some("clojure"),
        "ex" => Some("elixir"),
        "exs" => Some("elixir"),
        "erl" => Some("erlang"),
        "hs" => Some("haskell"),
        "ml" => Some("ocaml"),
        "vim" => Some("vim"),
        "graphql" => Some("graphql"),
        "proto" => Some("protobuf"),
        "tf" => Some("hcl"),
        "hcl" => Some("hcl"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    //! Port of the theme-side cases of senpi `test/syntax-highlight.test.ts` (`highlightCode` and
    //! `supportsLanguage`); the `renderHighlightedHtml`/`highlight` cases live with
    //! `maho_cli::utils::syntax_highlight`. The all-languages flag is passed explicitly so the
    //! tests never flip the process-wide switch under parallel tests.
    use super::*;
    use crate::theme::ColorMode;

    const EAGER_LANGUAGES: &[&str] = &[
        "python",
        "java",
        "go",
        "javascript",
        "cpp",
        "typescript",
        "php",
        "ruby",
        "c",
        "csharp",
        "nix",
        "bash",
        "rust",
        "scala",
        "kotlin",
        "swift",
        "dart",
        "groovy",
        "perl",
        "lua",
    ];

    fn theme() -> Theme {
        Theme::builtin("dark", ColorMode::Truecolor).expect("builtin dark theme")
    }

    #[test]
    fn loads_the_twenty_most_common_languages_at_startup_and_defers_the_rest() {
        assert!(
            EAGER_LANGUAGES
                .iter()
                .all(|lang| resolve_language(lang, false).is_some())
        );
        assert!(resolve_language("ada", false).is_none());
        assert!(resolve_language("ada", true).is_some());
    }

    #[test]
    fn colors_diff_additions_and_deletions_in_fenced_diff_blocks() {
        let theme = theme();
        let lines = highlight_code_with(&theme, "-old\n+new\n", Some("diff"), true);

        let removed = theme.get_fg_ansi(ThemeColor::ToolDiffRemoved);
        let added = theme.get_fg_ansi(ThemeColor::ToolDiffAdded);
        assert_eq!(lines[0], format!("{removed}-old\x1b[39m"));
        assert_eq!(lines[1], format!("{added}+new\x1b[39m"));
    }

    #[test]
    fn keeps_cli_highlight_default_styled_scopes_mapped_to_theme_styles() {
        let theme = theme();
        let javascript =
            highlight_code_with(&theme, "const re = /foo+/gi;", Some("javascript"), true);
        let string = theme.get_fg_ansi(ThemeColor::SyntaxString);
        assert!(
            javascript[0].contains(&format!("{string}/foo+/gi\x1b[39m")),
            "{javascript:?}"
        );
        assert_eq!(
            highlight_code_with(&theme, "@decorator", Some("python"), true)[0],
            format!("{}@decorator\x1b[39m", theme.get_fg_ansi(ThemeColor::Muted))
        );
        let html = highlight_code_with(&theme, "<div></div>", Some("html"), true);
        let keyword = theme.get_fg_ansi(ThemeColor::SyntaxKeyword);
        assert!(
            html[0].contains(&format!("{keyword}div\x1b[39m")),
            "{html:?}"
        );
    }

    fn oneshot_highlight(theme: &Theme, code: &str, lang: &str) -> Vec<String> {
        let (language, syntax) = resolve_language(lang, true).expect("known language");
        let class_runs = tokenize(code, &language, syntax).expect("tokenize");
        let mut runs: Vec<(Option<ThemeColor>, String)> = Vec::new();
        for (class, text) in &class_runs {
            append_run(&mut runs, class.and_then(class_color), text);
        }
        let output = render_color_runs(theme, &runs, &language);
        output.split('\n').map(str::to_owned).collect()
    }

    #[test]
    fn incremental_highlight_matches_oneshot_byte_for_byte() {
        let theme = theme();
        let samples = [
            (
                "rust",
                "fn main() {\n    let x = 1;\n    let\n\n    y = 2;\n    /* multi-line\n       comment\n       block */\n    let raw = r#\"line 1\nline 2\"#;\n    println!(\"{x} {y} {raw}\");\n}\n",
            ),
            (
                "typescript",
                "const re = /foo+/gi;\n/* block\n   comment */\nconst msg = `hello\n${re} world`;\nconsole.log(msg);\n",
            ),
            (
                "json",
                "{\n  \"name\": \"maho\",\n  \"items\": [1, 2, 3],\n  \"cjk\": \"한글 🚀\"\n}\n",
            ),
        ];

        for (lang, code) in samples {
            for chunk_size in [1usize, 7, 64] {
                let mut pos = 0usize;
                while pos < code.len() {
                    let mut next = (pos + chunk_size).min(code.len());
                    while next < code.len() && !code.is_char_boundary(next) {
                        next += 1;
                    }
                    pos = next;
                    let prefix = &code[..pos];
                    let actual = highlight_code_with(&theme, prefix, Some(lang), true);
                    let expected = oneshot_highlight(&theme, prefix, lang);
                    assert_eq!(
                        actual, expected,
                        "incremental highlight mismatch for {lang} at chunk={chunk_size} pos={pos}"
                    );
                }
            }
        }
    }

    #[test]
    fn incremental_highlight_theme_switch_and_aba_pointer_reuse_parity() {
        let code = "fn compute(x: i32) -> i32 {\n    let msg = \"hello\";\n    /* block\n       comment */\n    x + msg.len() as i32\n}\n";

        // Mid-stream dark -> light -> 256-color -> dark theme switches, dropping prior Theme
        // instances to exercise allocator address reuse on Theme::identity().
        let modes = [
            ("dark", ColorMode::Truecolor),
            ("light", ColorMode::Truecolor),
            ("dark", ColorMode::Color256),
            ("light", ColorMode::Color256),
            ("dark", ColorMode::Truecolor),
        ];

        let mut pos = 0usize;
        let mut step = 0usize;
        while pos < code.len() {
            let mut next = (pos + 9).min(code.len());
            while next < code.len() && !code.is_char_boundary(next) {
                next += 1;
            }
            pos = next;
            let (name, mode) = modes[step % modes.len()];
            step += 1;

            let theme = Theme::builtin(name, mode).expect("builtin theme");
            let prefix = &code[..pos];
            let actual = highlight_code_with(&theme, prefix, Some("rust"), true);
            let expected = oneshot_highlight(&theme, prefix, "rust");
            assert_eq!(
                actual, expected,
                "theme-switch mismatch for ({name}, {mode:?}) at pos={pos}"
            );
            drop(theme);
        }

        // Identical leading lines under different languages and themes must never cross-contaminate.
        let shared_prefix = "/* shared header */\nfoo = 1\nbar = \"two\"\n";
        let dark = Theme::builtin("dark", ColorMode::Truecolor).expect("dark");
        let light = Theme::builtin("light", ColorMode::Truecolor).expect("light");
        for (lang, theme) in [
            ("rust", &dark),
            ("cpp", &dark),
            ("javascript", &light),
            ("typescript", &light),
            ("python", &dark),
            ("ruby", &light),
        ] {
            let actual = highlight_code_with(theme, shared_prefix, Some(lang), true);
            let expected = oneshot_highlight(theme, shared_prefix, lang);
            assert_eq!(
                actual, expected,
                "cross-language/theme collision for {lang}"
            );
        }
    }

    #[test]
    fn incremental_highlight_multiline_constructs_across_languages() {
        let theme = theme();
        let samples: &[(&str, &str)] = &[
            (
                "python",
                "def greet(name):\n    doc = \"\"\"line 1\n    \"quoted\" line 2\n    line 3\"\"\"\n    alt = '''single\n    triple'''\n    return f\"{doc} {alt} {name}\"\n",
            ),
            (
                "javascript",
                "const tpl = `first line\n  interpolated: ${1 + 2}\n  third line`;\n/* outer\n   comment */\nconst x = tpl.trim();\n",
            ),
            (
                "rust",
                "fn nested() {\n    /* outer /* inner\n       still inner */ still outer\n       done */\n    let raw = r##\"raw line 1\n\"# not closed yet\nraw line 3\"##;\n    let\n\n        bound = raw.len();\n    println!(\"{bound}\");\n}\n",
            ),
            (
                "html",
                "<div\n  class=\"card\"\n  data-info=\"multi\nline\">\n  <!-- multi-line\n       html comment -->\n  <script>\n    const a = 1;\n  </script>\n</div>\n",
            ),
            (
                "xml",
                "<root\n  xmlns=\"https://example.com\"\n  version=\"1.0\">\n  <!-- comment\n       line 2 -->\n  <item><![CDATA[line 1\nline 2]]></item>\n</root>\n",
            ),
            (
                "yaml",
                "name: maho\ndescription: |\n  literal block\n  line two\nfolded: >\n  folded line 1\n  folded line 2\ncount: 42\n",
            ),
        ];

        for &(lang, code) in samples {
            for chunk_size in [1usize, 5, 19] {
                let mut pos = 0usize;
                while pos < code.len() {
                    let mut next = (pos + chunk_size).min(code.len());
                    while next < code.len() && !code.is_char_boundary(next) {
                        next += 1;
                    }
                    pos = next;
                    let prefix = &code[..pos];
                    let actual = highlight_code_with(&theme, prefix, Some(lang), true);
                    let expected = oneshot_highlight(&theme, prefix, lang);
                    assert_eq!(
                        actual, expected,
                        "multiline parity mismatch for {lang} chunk={chunk_size} pos={pos}"
                    );
                }
            }
        }
    }

    #[test]
    fn streaming_markdown_with_real_highlighter_theme_and_width_changes() {
        use crate::components::markdown_transform::get_markdown_theme;
        use maho_tui::components::markdown::{Markdown, MarkdownOptions};
        use maho_tui::terminal_image::{TerminalCapabilities, with_capabilities};

        with_capabilities(TerminalCapabilities::default(), || {
            let doc = concat!(
                "# Streaming Theme + Width Parity\r\n\r\n",
                "Intro with **bold**, 한글 🚀, and [late link][ref1].\r\n\r\n",
                "```rust\r\n",
                "fn compute(n: i32) -> i32 {\r\n",
                "    let\r\n\r\n",
                "    acc = n * 2;\r\n",
                "    /* multi-line\r\n",
                "       comment */\r\n",
                "    acc + 1\r\n",
                "}\r\n",
                "```\r\n\r\n",
                "| Lang | Sample |\r\n",
                "| --- | --- |\r\n",
                "| ts | `const x = 1` |\r\n\r\n",
                "```typescript\r\n",
                "const msg = `line 1\r\n",
                "  ${1 + 2} 한글`;\r\n",
                "console.log(msg);\r\n",
                "```\r\n\r\n",
                "[ref1]: https://example.com/late\r\n",
                "\"multiline title\r\n\r\n",
                "second line\"\r\n"
            );

            let themes = [
                ("dark", ColorMode::Truecolor),
                ("light", ColorMode::Truecolor),
                ("dark", ColorMode::Color256),
                ("light", ColorMode::Color256),
            ];
            let widths = [72usize, 40, 100, 32, 80];

            let mut theme_idx = 0usize;
            let mut active_theme = Theme::builtin(themes[0].0, themes[0].1).expect("builtin theme");
            let mut streaming = Markdown::new(
                "",
                1,
                0,
                get_markdown_theme(&active_theme),
                None,
                MarkdownOptions::default(),
            );
            streaming.set_streaming(true);

            let mut pos = 0usize;
            let mut step = 0usize;
            while pos < doc.len() {
                let mut next = (pos + 11).min(doc.len());
                while next < doc.len() && !doc.is_char_boundary(next) {
                    next += 1;
                }
                pos = next;
                step += 1;

                if step.is_multiple_of(9) {
                    theme_idx = (theme_idx + 1) % themes.len();
                    active_theme = Theme::builtin(themes[theme_idx].0, themes[theme_idx].1)
                        .expect("builtin theme");
                    streaming = Markdown::new(
                        "",
                        1,
                        0,
                        get_markdown_theme(&active_theme),
                        None,
                        MarkdownOptions::default(),
                    );
                    streaming.set_streaming(true);
                }

                let width = widths[step % widths.len()];
                let prefix = &doc[..pos];
                streaming.set_text(prefix);
                let actual = streaming.render(width);

                let mut oneshot = Markdown::new(
                    prefix,
                    1,
                    0,
                    get_markdown_theme(&active_theme),
                    None,
                    MarkdownOptions::default(),
                );
                let expected = oneshot.render(width);
                assert_eq!(
                    actual, expected,
                    "real highlighter streaming mismatch at step={step} pos={pos} width={width} theme={:?}",
                    themes[theme_idx]
                );
            }
        });
    }

    #[test]
    fn bench_streaming_highlight_before_vs_after() {
        use std::time::Instant;

        let theme = theme();
        let mut code = String::with_capacity(8000);
        for i in 0..120 {
            code.push_str(&format!(
                "fn compute_{i}(x: i32) -> i32 {{ let val = x + {i}; val * 2 }}\n"
            ));
        }

        let mut boundaries = Vec::new();
        let mut pos = 0usize;
        while pos < code.len() {
            let mut next = (pos + 48).min(code.len());
            while next < code.len() && !code.is_char_boundary(next) {
                next += 1;
            }
            pos = next;
            boundaries.push(pos);
        }

        let mut base_ms = Vec::new();
        let mut inc_ms = Vec::new();
        for _ in 0..3 {
            let t0 = Instant::now();
            let mut sum0 = 0usize;
            for &end in &boundaries {
                sum0 += oneshot_highlight(&theme, &code[..end], "rust").len();
            }
            base_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

            let t1 = Instant::now();
            let mut sum1 = 0usize;
            for &end in &boundaries {
                sum1 += highlight_code_with(&theme, &code[..end], Some("rust"), true).len();
            }
            inc_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(sum0, sum1);
        }

        let avg_base: f64 = base_ms.iter().sum::<f64>() / base_ms.len() as f64;
        let avg_inc: f64 = inc_ms.iter().sum::<f64>() / inc_ms.len() as f64;
        eprintln!(
            "streaming_highlight bench ({} bytes, {} frames): baseline={:.2}ms ({:?}) incremental={:.2}ms ({:?}) speedup={:.2}x",
            code.len(),
            boundaries.len(),
            avg_base,
            base_ms,
            avg_inc,
            inc_ms,
            avg_base / avg_inc.max(0.001)
        );
    }
}
