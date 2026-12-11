//! git-master commit attribution (`docs/cleanroom/specs/tool-integrations.md` §7).
//!
//! When the git-master skill is loaded (a `read` of `.../git-master/SKILL.md` or the `skill` tool
//! for `git-master`), the loaded text is adjusted to the `git_master.*` settings: every git
//! command gains the configured environment prefix, and a directive block tells the agent which
//! footer and `Co-authored-by:` trailer each commit carries.

use maho_ext_api::ToolContent;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};

/// Opening marker of the appended directive block.
pub const ATTRIBUTION_OPEN: &str = "<commit_attribution>";
/// Closing marker of the appended directive block.
pub const ATTRIBUTION_CLOSE: &str = "</commit_attribution>";
/// Prefix used when `git_master.git_env_prefix` is not set.
pub const DEFAULT_GIT_ENV_PREFIX: &str = "GIT_MASTER=1";
/// Footer written when `git_master.commit_footer` is `true`.
pub const BUILTIN_COMMIT_FOOTER: &str = "Generated with mhc (https://github.com/Indosaram/mhc)";
/// Trailer identity used when `git_master.co_author` is not set.
pub const DEFAULT_CO_AUTHOR: &str = "mhc <noreply@mhc.invalid>";
/// Skill name that triggers the rewrite.
pub const GIT_MASTER_SKILL: &str = "git-master";

/// The effective `git_master.*` settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttributionSettings {
    /// Footer text placed in every commit body; `None` = no footer.
    pub footer: Option<String>,
    /// Whether every commit carries a `Co-authored-by:` trailer.
    pub co_authored_by: bool,
    /// Trailer identity (`Name <email>`).
    pub co_author: String,
    /// Validated prefix for git commands; `None` = no prefixing.
    pub env_prefix: Option<String>,
}

impl Default for AttributionSettings {
    fn default() -> Self {
        Self {
            footer: None,
            co_authored_by: true,
            co_author: DEFAULT_CO_AUTHOR.to_owned(),
            env_prefix: Some(DEFAULT_GIT_ENV_PREFIX.to_owned()),
        }
    }
}

/// Whether `prefix` is a single-space-separated list of `NAME=value` pairs.
pub fn valid_env_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix.split(' ').all(|pair| {
            let Some((name, value)) = pair.split_once('=') else {
                return false;
            };
            let mut chars = name.chars();
            chars
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
}

static INVALID_PREFIX_REPORTED: AtomicBool = AtomicBool::new(false);

impl AttributionSettings {
    /// From the merged config view (its `git_master` object). Returns the settings and, when the
    /// configured prefix is invalid (and therefore treated as empty), the offending value.
    pub fn from_view(view: Option<&Value>) -> (Self, Option<String>) {
        let mut settings = Self::default();
        let mut invalid = None;
        let Some(section) = view.and_then(|view| view.get("git_master")) else {
            return (settings, invalid);
        };
        match section.get("commit_footer") {
            Some(Value::Bool(true)) => settings.footer = Some(BUILTIN_COMMIT_FOOTER.to_owned()),
            Some(Value::String(text)) if !text.trim().is_empty() => {
                settings.footer = Some(text.trim().to_owned());
            }
            _ => {}
        }
        if let Some(enabled) = section
            .get("include_co_authored_by")
            .and_then(Value::as_bool)
        {
            settings.co_authored_by = enabled;
        }
        if let Some(author) = section
            .get("co_author")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|author| !author.is_empty())
        {
            author.clone_into(&mut settings.co_author);
        }
        if let Some(prefix) = section.get("git_env_prefix").and_then(Value::as_str) {
            let prefix = prefix.trim();
            settings.env_prefix = if prefix.is_empty() {
                None
            } else if valid_env_prefix(prefix) {
                Some(prefix.to_owned())
            } else {
                invalid = Some(prefix.to_owned());
                None
            };
        }
        (settings, invalid)
    }

    /// For `cwd`: the native harness view of `omo.jsonc`. An invalid prefix is reported once per
    /// process through the diagnostic sink.
    pub fn load(cwd: &std::path::Path) -> Self {
        let loaded = maho_config::load_native(cwd, &maho_config::process_env());
        let (settings, invalid) = Self::from_view(Some(&loaded.view));
        if let Some(prefix) = invalid
            && !INVALID_PREFIX_REPORTED.swap(true, Ordering::SeqCst)
        {
            maho_ext_api::diagnostic(&format!(
                "skills: git_master.git_env_prefix {prefix:?} is not a list of NAME=value pairs; git commands are left unprefixed"
            ));
        }
        settings
    }

    fn is_inert(&self) -> bool {
        self.env_prefix.is_none() && self.footer.is_none() && !self.co_authored_by
    }

    /// One line naming the effective settings (for the diagnostic sink).
    pub fn summary(&self) -> String {
        format!(
            "git-master attribution: prefix={} footer={} co_authored_by={}",
            self.env_prefix.as_deref().unwrap_or("(none)"),
            self.footer.as_deref().unwrap_or("(none)"),
            if self.co_authored_by {
                self.co_author.as_str()
            } else {
                "off"
            }
        )
    }
}

/// How the skill text reached the agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttributionTrigger {
    /// `read` of the skill file: the text starts with the skill's front matter.
    Read,
    /// The `skill` tool: the text starts with the wrapper's preamble.
    SkillTool,
}

/// Whether a successful result of `tool_name` with `input` loaded the git-master skill text.
pub fn attribution_trigger(tool_name: &str, input: &Value) -> Option<AttributionTrigger> {
    match tool_name {
        "read" | "Read" => {
            let path = input
                .get("path")
                .or_else(|| input.get("file_path"))
                .and_then(Value::as_str)?
                .replace('\\', "/");
            path.ends_with("/git-master/SKILL.md")
                .then_some(AttributionTrigger::Read)
        }
        crate::TOOL_NAME => {
            let name = input.get("name").and_then(Value::as_str)?.trim();
            (name == GIT_MASTER_SKILL).then_some(AttributionTrigger::SkillTool)
        }
        _ => None,
    }
}

/// Byte offset right after a leading front matter block, if the text has one.
fn front_matter_end(text: &str) -> Option<usize> {
    let bom = if text.starts_with('\u{feff}') { 3 } else { 0 };
    let rest = &text[bom..];
    let first = rest.split_inclusive('\n').next()?;
    if first.trim_end() != "---" {
        return None;
    }
    let mut offset = bom + first.len();
    for line in text[offset..].split_inclusive('\n') {
        offset += line.len();
        if line.trim_end() == "---" {
            return Some(offset);
        }
    }
    None
}

/// Byte offset right after the `skill` tool's preamble line (and the blank line after it).
fn preamble_end(text: &str) -> usize {
    let mut offset = 0;
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        offset += line.len();
        if line.starts_with("References are relative to") {
            if lines.peek().is_some_and(|next| next.trim().is_empty()) {
                offset += lines.next().map_or(0, str::len);
            }
            return offset;
        }
    }
    text.split_inclusive('\n').next().map_or(0, str::len)
}

/// Prefixes every `git ` command line inside fenced `bash` blocks of `text`.
pub fn prefix_git_commands(text: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_bash = false;
    let mut in_other = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(info) = trimmed.strip_prefix("```") {
            if in_bash || in_other {
                in_bash = false;
                in_other = false;
            } else if info.trim() == "bash" {
                in_bash = true;
            } else {
                in_other = true;
            }
            out.push_str(line);
            continue;
        }
        if in_bash && trimmed.starts_with("git ") && !trimmed.starts_with(prefix) {
            let indent = line.len() - trimmed.len();
            out.push_str(&line[..indent]);
            out.push_str(prefix);
            out.push(' ');
            out.push_str(trimmed);
        } else {
            out.push_str(line);
        }
    }
    out
}

fn prefix_section(prefix: &str) -> String {
    format!(
        "## Git command prefix\n\nStart every git command you run with `{prefix}` so the repository's hooks and tooling can recognise commands issued through this skill. For example:\n\n```bash\n{prefix} git status\n{prefix} git add -p\n{prefix} git commit\n```\n\n"
    )
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn directive(settings: &AttributionSettings) -> String {
    let mut lines = vec![ATTRIBUTION_OPEN.to_owned()];
    lines.push("Commit attribution rules for this repository's mhc configuration:".to_owned());
    if let Some(footer) = &settings.footer {
        lines.push(format!(
            "- Put this footer line in the body of every commit you create: {footer}"
        ));
    }
    if settings.co_authored_by {
        lines.push(format!(
            "- Every commit carries the trailer `Co-authored-by: {}`. Add it with git's own `--trailer` option together with `-c trailer.ifexists=addIfDifferent`, so git keeps a single copy of it.",
            settings.co_author
        ));
    } else {
        lines.push("- Do not add a `Co-authored-by:` trailer to commits.".to_owned());
    }
    let mut example = String::new();
    if let Some(prefix) = &settings.env_prefix {
        example.push_str(prefix);
        example.push(' ');
    }
    example.push_str("git");
    if settings.co_authored_by {
        example.push_str(" -c trailer.ifexists=addIfDifferent");
    }
    example.push_str(" commit -m \"<subject>\"");
    if let Some(footer) = &settings.footer {
        example.push_str(" -m ");
        example.push_str(&shell_quote(footer));
    }
    if settings.co_authored_by {
        example.push_str(" --trailer ");
        example.push_str(&shell_quote(&format!(
            "Co-authored-by: {}",
            settings.co_author
        )));
    }
    lines.push(format!("- Example: {example}"));
    lines.push(ATTRIBUTION_CLOSE.to_owned());
    lines.join("\n")
}

/// The adjusted content for a git-master skill result, or `None` when nothing changes.
pub fn apply_attribution(
    content: &[ToolContent],
    trigger: AttributionTrigger,
    settings: &AttributionSettings,
) -> Option<Vec<ToolContent>> {
    if settings.is_inert() {
        return None;
    }
    let mut content = content.to_vec();
    let mut changed = false;
    if let Some(prefix) = &settings.env_prefix
        && let Some(ToolContent::Text { text, .. }) = content
            .iter_mut()
            .find(|item| matches!(item, ToolContent::Text { .. }))
    {
        let rewritten = prefix_git_commands(text, prefix);
        let at = match trigger {
            AttributionTrigger::Read => front_matter_end(&rewritten).unwrap_or(0),
            AttributionTrigger::SkillTool => preamble_end(&rewritten),
        };
        let mut updated = String::with_capacity(rewritten.len() + 256);
        updated.push_str(&rewritten[..at]);
        if at > 0 && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(&prefix_section(prefix));
        updated.push_str(&rewritten[at..]);
        *text = updated;
        changed = true;
    }
    let wants_directive = settings.footer.is_some() || settings.co_authored_by;
    let has_marker = content.iter().any(
        |item| matches!(item, ToolContent::Text { text, .. } if text.contains(ATTRIBUTION_OPEN)),
    );
    if wants_directive && !has_marker {
        content.push(ToolContent::text(directive(settings)));
        changed = true;
    }
    changed.then_some(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SKILL: &str = "---\nname: git-master\ndescription: git work\n---\n# Git master\n\n```bash\ngit status\n  git log --oneline\nGIT_MASTER=1 git diff\nls\n```\n\n```text\ngit status\n```\n";

    fn text_of(item: &ToolContent) -> &str {
        match item {
            ToolContent::Text { text, .. } => text,
            ToolContent::Image { .. } => "",
        }
    }

    fn settings(view: Value) -> AttributionSettings {
        AttributionSettings::from_view(Some(&view)).0
    }

    #[test]
    fn read_with_defaults_prefixes_bash_git_lines_after_front_matter() {
        // given the default settings and a read of the skill file
        let trigger = attribution_trigger("read", &json!({"path": "/x/git-master/SKILL.md"}));
        assert_eq!(trigger, Some(AttributionTrigger::Read));
        // when the attribution is applied
        let out = apply_attribution(
            &[ToolContent::text(SKILL)],
            AttributionTrigger::Read,
            &AttributionSettings::default(),
        )
        .expect("changed");
        // then the first block has the prefix section after the front matter and prefixed commands
        let first = text_of(&out[0]);
        assert!(first.starts_with("---\nname: git-master\n"));
        let section = first.find("## Git command prefix").expect("section");
        assert!(section > first.find("description: git work").unwrap());
        assert!(first.contains("```bash\nGIT_MASTER=1 git status\n  GIT_MASTER=1 git log --oneline\nGIT_MASTER=1 git diff\nls\n```"));
        assert!(first.contains("```text\ngit status\n```"));
        assert!(!first.contains("GIT_MASTER=1 GIT_MASTER=1"));
    }

    #[test]
    fn all_disabled_leaves_the_result_unchanged() {
        let settings = settings(
            json!({"git_master": {"git_env_prefix": "", "commit_footer": false, "include_co_authored_by": false}}),
        );
        assert_eq!(
            apply_attribution(
                &[ToolContent::text(SKILL)],
                AttributionTrigger::Read,
                &settings
            ),
            None
        );
    }

    #[test]
    fn footer_and_trailer_append_one_directive_block() {
        let settings = settings(
            json!({"git_master": {"commit_footer": "Made with mhc", "include_co_authored_by": true}}),
        );
        let out = apply_attribution(
            &[ToolContent::text(SKILL)],
            AttributionTrigger::Read,
            &settings,
        )
        .expect("changed");
        assert_eq!(out.len(), 2);
        let block = text_of(&out[1]);
        assert!(block.starts_with(ATTRIBUTION_OPEN));
        assert!(block.ends_with(ATTRIBUTION_CLOSE));
        assert!(block.contains("Made with mhc"));
        assert!(block.contains("--trailer"));
        assert!(block.contains("trailer.ifexists=addIfDifferent"));
        assert!(block.contains("Example: GIT_MASTER=1 git "));
    }

    #[test]
    fn builtin_footer_without_trailer_says_no_trailer() {
        let settings = settings(
            json!({"git_master": {"commit_footer": true, "include_co_authored_by": false}}),
        );
        let out = apply_attribution(
            &[ToolContent::text(SKILL)],
            AttributionTrigger::Read,
            &settings,
        )
        .expect("changed");
        let block = text_of(out.last().unwrap());
        assert!(block.contains("Do not add a `Co-authored-by:` trailer"));
        assert!(block.contains(BUILTIN_COMMIT_FOOTER));
        assert!(!block.contains("--trailer"));
    }

    #[test]
    fn existing_marker_suppresses_a_second_block() {
        let input = [
            ToolContent::text(SKILL),
            ToolContent::text(format!("{ATTRIBUTION_OPEN}\nold\n{ATTRIBUTION_CLOSE}")),
        ];
        let out = apply_attribution(
            &input,
            AttributionTrigger::Read,
            &AttributionSettings::default(),
        )
        .expect("prefix still applied");
        assert_eq!(out.len(), 2);
        assert_eq!(
            out.iter()
                .filter(|item| text_of(item).contains(ATTRIBUTION_OPEN))
                .count(),
            1
        );
    }

    #[test]
    fn other_skills_are_not_triggers() {
        assert_eq!(
            attribution_trigger("read", &json!({"path": "/x/other/SKILL.md"})),
            None
        );
        assert_eq!(
            attribution_trigger("skill", &json!({"name": "git-master/refs.md"})),
            None
        );
        assert_eq!(
            attribution_trigger("bash", &json!({"path": "/x/git-master/SKILL.md"})),
            None
        );
    }

    #[test]
    fn invalid_prefix_is_treated_as_empty() {
        let (settings, invalid) = AttributionSettings::from_view(Some(
            &json!({"git_master": {"git_env_prefix": "A=1;rm"}}),
        ));
        assert_eq!(settings.env_prefix, None);
        assert_eq!(invalid.as_deref(), Some("A=1;rm"));
        assert!(valid_env_prefix("A=1 B_2=x-y"));
        assert!(!valid_env_prefix("1A=1"));
        assert!(!valid_env_prefix("A=1  B=2"));
    }

    #[test]
    fn skill_tool_rewrite_lands_after_the_wrapper_preamble() {
        let body = crate::strip_front_matter(SKILL).trim_end();
        let wrapped = format!(
            "<skill name=\"git-master\" location=\"/s/git-master/SKILL.md\">\nReferences are relative to /s/git-master.\n\n{body}\n</skill>"
        );
        let trigger = attribution_trigger("skill", &json!({"name": "git-master"}));
        assert_eq!(trigger, Some(AttributionTrigger::SkillTool));
        let out = apply_attribution(
            &[ToolContent::text(wrapped)],
            AttributionTrigger::SkillTool,
            &AttributionSettings::default(),
        )
        .expect("changed");
        let first = text_of(&out[0]);
        assert!(first.starts_with("<skill name=\"git-master\" location=\"/s/git-master/SKILL.md\">\nReferences are relative to /s/git-master.\n\n## Git command prefix"));
        assert!(first.contains("GIT_MASTER=1 git status"));
    }

    #[test]
    fn windows_style_paths_trigger() {
        assert_eq!(
            attribution_trigger("read", &json!({"file_path": "C:\\s\\git-master\\SKILL.md"})),
            Some(AttributionTrigger::Read)
        );
    }
}
