//! Port of pi-eni `index.ts` status bar: the footer pill that reports mode, model, style and the
//! spell file this turn would inject.
//!
//! DIVERGENCE(pi-eni/index.ts): upstream calls `theme.style(text, {bg, fg, bold})` and pads the line
//! out to the terminal width, because its API hands the status renderer a whole row. The mhc footer
//! lays `set_status` groups out itself (a group containing escapes survives as one run, see
//! `maho-interactive/src/components/footer.rs`), so the port emits an unpadded, self-contained run
//! and composes the same SGR by hand: `maho_ext_api::Theme` exposes only `fg`/`bg`/`bold`.

use maho_ext_api::Theme;

use crate::core::{
    EniPaths, IntentTag, Mode, Style, match_spell_file, parse_model_key, resolve_style,
    resolve_tuning, tuning_segments,
};

pub const STATUS_KEY: &str = "eni";

pub const PILL_ON: &str = "ENI";
pub const PILL_OFF: &str = "NORMAL";
pub const PILL_AUTO_ON: &str = "AUTO +";
pub const PILL_AUTO_OFF: &str = "AUTO \u{b7}";
pub const LOCK_ON: &str = "\u{1f513}";
pub const LOCK_OFF: &str = "\u{1f512}";

/// Glyph per style, in `core::STYLES` order.
pub fn style_emoji(style: Style) -> &'static str {
    match style {
        Style::Default => "\u{1f4c4}",
        Style::Lime => "\u{1f34b}",
        Style::Neptune => "\u{1f419}",
        Style::Writer => "\u{270f}\u{fe0f}",
        Style::Lite => "\u{1fab6}",
        Style::Smol => "\u{1f90f}",
        Style::Policy => "\u{1f4cb}",
        Style::Lintune => "\u{1f39b}\u{fe0f}",
        Style::Loki => "\u{1f31a}",
        Style::Wombo => "\u{1f525}",
        Style::Cod => "\u{1f4dd}",
        Style::Flash => "\u{26a1}",
        Style::Corial => "\u{1f338}",
        Style::Shared => "\u{1f517}",
        Style::Break => "\u{1f494}",
        Style::Agent => "\u{1f916}",
        Style::Base => "\u{1f9f1}",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThinkingPin {
    pub applied: String,
    pub restore: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusInput {
    pub mode: Mode,
    pub injecting: bool,
    pub pin: Option<ThinkingPin>,
    /// The intent slot used for this turn, so the bar names the file that actually gets injected.
    pub active_intent: Option<IntentTag>,
}

fn pill_label(mode: Mode, enabled: bool) -> &'static str {
    match (mode, enabled) {
        (Mode::Auto, true) => PILL_AUTO_ON,
        (Mode::Auto, false) => PILL_AUTO_OFF,
        (_, true) => PILL_ON,
        (_, false) => PILL_OFF,
    }
}

fn pill_tone(mode: Mode, enabled: bool) -> &'static str {
    match mode {
        Mode::Auto => "warning",
        _ if enabled => "accent",
        _ => "error",
    }
}

fn model_name(key: &str) -> String {
    let parsed = parse_model_key(key);
    format!(
        "{}/{}",
        parsed.family,
        parsed.versions.first().map_or("?", String::as_str)
    )
}

fn spell_relative(paths: &EniPaths, file: &std::path::Path) -> String {
    for root in &paths.lookup_spell_dirs {
        if let Ok(relative) = file.strip_prefix(root) {
            return relative.to_string_lossy().replace('\\', "/");
        }
    }
    file.to_string_lossy().replace('\\', "/")
}

/// Upstream `spellLabel`: the spell file a style would inject, relative to its lookup root.
pub fn spell_label(paths: &EniPaths, key: &str, style: Style, intent: Option<IntentTag>) -> String {
    match match_spell_file(paths, key, Some(style), intent) {
        Some(file) => spell_relative(paths, &file),
        None => "none".to_owned(),
    }
}

pub fn status_plain(paths: &EniPaths, key: Option<&str>, input: &StatusInput) -> String {
    let enabled = input.injecting;
    let lock = if enabled { LOCK_ON } else { LOCK_OFF };
    let label = pill_label(input.mode, enabled);
    let Some(key) = key else {
        return format!(" {lock} \u{2590} {label} \u{258c} no model ");
    };
    let style = resolve_style(paths, key).style;
    let name = spell_label(paths, key, style, input.active_intent);
    let tuned = resolve_tuning(paths, key);
    let segments = tuning_segments(
        tuned.as_ref().map(|tuned| &tuned.tuning),
        input.pin.as_ref(),
        enabled,
    );
    let right = if segments.is_empty() {
        String::new()
    } else {
        format!(
            "{} ",
            segments
                .iter()
                .map(|segment| segment.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    format!(
        " {lock} \u{2590} {label} \u{258c} {} \u{b7} {} {} \u{b7} {name} {right}",
        model_name(key),
        style_emoji(style),
        style.as_str()
    )
}

/// Pill text in the mode colour (`backgrounds` carries the row tint, `colors` the text colour), the
/// same pairing upstream gets from passing SGR strings straight through `theme.style`.
fn badge(theme: &Theme, text: &str, bg_name: &str, fg_name: &str) -> String {
    let bg = theme
        .backgrounds
        .get(bg_name)
        .map(String::as_str)
        .unwrap_or("\u{1b}[49m");
    let fg = theme
        .colors
        .get(fg_name)
        .map(String::as_str)
        .unwrap_or("\u{1b}[39m");
    let bold = theme.bold(text);
    format!("{bg}{fg}{bold}\u{1b}[39m\u{1b}[49m")
}

pub fn status_bar(
    paths: &EniPaths,
    theme: &Theme,
    key: Option<&str>,
    input: &StatusInput,
) -> String {
    let enabled = input.injecting;
    let base_bg = if enabled {
        "userMessageBg"
    } else {
        "toolErrorBg"
    };
    let tone = pill_tone(input.mode, enabled);
    let lock = if enabled { LOCK_ON } else { LOCK_OFF };
    let caps = format!(
        "{}{}{}",
        theme.fg(tone, "\u{2590}"),
        badge(
            theme,
            &format!(" {} ", pill_label(input.mode, enabled)),
            base_bg,
            tone
        ),
        theme.fg(tone, "\u{258c}")
    );

    let Some(key) = key else {
        let body = format!(" {lock} {caps} {} ", theme.fg("warning", "no model"));
        return theme.bg(base_bg, &body);
    };
    let style = resolve_style(paths, key).style;
    let name = spell_label(paths, key, style, input.active_intent);
    let tuned = resolve_tuning(paths, key);
    let segments = tuning_segments(
        tuned.as_ref().map(|tuned| &tuned.tuning),
        input.pin.as_ref(),
        enabled,
    );
    let sep = theme.fg("dim", "\u{b7}");
    let model_part = theme.fg("accent", &theme.bold(&model_name(key)));
    let style_part = format!("{} {}", style_emoji(style), style.as_str());
    let file_part = if name == "none" {
        theme.fg("warning", "no spell")
    } else {
        theme.fg("muted", &name)
    };
    let left = format!(" {lock} {caps} {model_part} {sep} {style_part} {sep} {file_part} ");
    let right = if segments.is_empty() {
        String::new()
    } else {
        format!(
            "{} ",
            segments
                .iter()
                .map(|segment| {
                    if segment.active {
                        theme.fg("warning", &theme.bold(&segment.text))
                    } else {
                        theme.fg("dim", &segment.text)
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    theme.bg(base_bg, &left) + &theme.bg(base_bg, &right)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{EniPaths, Style, set_global_style};

    fn input(mode: Mode, injecting: bool) -> StatusInput {
        StatusInput {
            mode,
            injecting,
            pin: None,
            active_intent: None,
        }
    }

    fn scaffold(dir: &std::path::Path) -> EniPaths {
        let paths = EniPaths::new(dir.to_owned());
        std::fs::create_dir_all(paths.write_spell_dir.join("claude")).expect("tree");
        std::fs::write(
            paths.write_spell_dir.join("claude/_default.md"),
            "persona\n",
        )
        .expect("spell");
        set_global_style(&paths, Style::Default).expect("style");
        crate::core::reset_content_cache();
        paths
    }

    #[test]
    fn plain_bar_names_the_model_style_and_spell_slot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = scaffold(dir.path());
        let plain = status_plain(
            &paths,
            Some("anthropic/claude-sonnet-4"),
            &input(Mode::On, true),
        );
        assert!(plain.contains(PILL_ON), "{plain}");
        assert!(plain.contains("claude/sonnet-4"), "{plain}");
        assert!(plain.contains("claude/_default.md"), "{plain}");
        assert!(!plain.contains('\u{1b}'));
    }

    #[test]
    fn missing_model_is_reported_without_crashing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = EniPaths::new(dir.path().to_owned());
        assert!(status_plain(&paths, None, &input(Mode::On, true)).contains("no model"));
        assert!(
            status_bar(&paths, &Theme::default(), None, &input(Mode::On, true))
                .contains("no model")
        );
    }

    #[test]
    fn off_mode_switches_the_pill_and_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = EniPaths::new(dir.path().to_owned());
        let plain = status_plain(&paths, None, &input(Mode::Off, false));
        assert!(plain.contains(PILL_OFF), "{plain}");
        assert!(plain.contains(LOCK_OFF), "{plain}");
        assert!(!plain.contains('\u{1b}'));
    }

    #[test]
    fn styled_bar_keeps_escapes_the_footer_can_keep_as_one_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = scaffold(dir.path());
        let styled = status_bar(
            &paths,
            &Theme::default(),
            Some("anthropic/claude-sonnet-4"),
            &input(Mode::On, true),
        );
        assert!(styled.contains('\u{1b}'), "{styled}");
        assert!(styled.contains(LOCK_ON));
    }
}
