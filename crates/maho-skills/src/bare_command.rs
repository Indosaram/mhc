//! Bare `/name` as an alias for `/skill:name` (`docs/cleanroom/specs/skills.md` D5).
//!
//! The session's prompt path resolves a skill only through the `/skill:<name>` form, so a skill's
//! advertised name is otherwise refused as an unknown command. This module rewrites exactly one
//! token - the leading `/name` - and leaves the rest of the text untouched, so arguments keep their
//! bytes and the existing expansion does everything else.

use maho_ext_api::Skill;

/// What the handler should do with an input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BareCommandOutcome<'a> {
    /// Not a bare skill name: leave the input unchanged.
    NotBare,
    /// A loaded skill carries this name, but a prompt template or extension command owns it.
    Shadowed(&'a str),
    /// The name belongs to no loaded skill.
    Unavailable(&'a str),
    /// Rewritten text, ready for the session's own `/skill:` expansion.
    Expand(String),
}

/// The leading `/name` token: `/` plus `[a-z0-9][a-z0-9-]*`, ending at whitespace or end of input.
///
/// A name stops only at whitespace: `/usr/local/bin` and `/hooks:reload` are paths and namespaced
/// commands, not a skill called `usr` or `hooks`. Leading whitespace is skipped because the session's
/// own refusal trims before it matches (`command_shaped_name`), so the alias has to see the same
/// token the refusal would act on.
///
/// Returns the name and the byte offset just past it, counted from the start of `text`. Anything
/// after that offset (whitespace and the arguments) is preserved verbatim by
/// [`resolve_bare_skill_command`].
fn leading_token(text: &str) -> Option<(&str, usize)> {
    let offset = text.len() - text.trim_start().len();
    let rest = text[offset..].strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..end];
    if !name.chars().all(|character| {
        character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
    }) {
        return None;
    }
    let first = name.chars().next()?;
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return None;
    }
    if name.ends_with('-') || name.contains("--") {
        return None;
    }
    Some((name, offset + 1 + end))
}

/// Decide what a submission does with a bare `/name` first token.
///
/// `taken` holds the names a prompt cannot use for a skill: registered extension commands and
/// prompt templates, which the session dispatches before any input handler runs.
pub fn resolve_bare_skill_command<'a>(
    text: &'a str,
    skills: &'a [Skill],
    taken: &[String],
) -> BareCommandOutcome<'a> {
    let Some((name, end)) = leading_token(text) else {
        return BareCommandOutcome::NotBare;
    };
    let Some(skill) = skills.iter().find(|skill| skill.name == name) else {
        return BareCommandOutcome::Unavailable(name);
    };
    if taken.iter().any(|taken| taken == &skill.name) {
        return BareCommandOutcome::Shadowed(&skill.name);
    }
    BareCommandOutcome::Expand(format!("/skill:{}{}", skill.name, &text[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ext_api::{Skill, SourceInfo};

    fn skill(name: &str) -> Skill {
        Skill {
            name: name.into(),
            description: format!("the {name} skill"),
            file_path: format!("/skills/{name}/SKILL.md"),
            base_dir: format!("/skills/{name}"),
            source_info: SourceInfo::default(),
            disable_model_invocation: false,
            provenance: None,
            allowed_set: None,
        }
    }

    fn resolved(text: &str, names: &[&str], taken: &[&str]) -> String {
        let skills: Vec<Skill> = names.iter().map(|name| skill(name)).collect();
        let taken: Vec<String> = taken.iter().map(|name| (*name).to_owned()).collect();
        match resolve_bare_skill_command(text, &skills, &taken) {
            BareCommandOutcome::Expand(text) => text,
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn rewrites_the_token_and_keeps_arguments_verbatim() {
        assert_eq!(
            resolved(
                "/ulw-execute plan-name --worktree /abs/path",
                &["ulw-execute"],
                &[]
            ),
            "/skill:ulw-execute plan-name --worktree /abs/path"
        );
    }

    #[test]
    fn rewrites_a_lone_token_and_keeps_the_line_ending() {
        assert_eq!(
            resolved("/ulw-execute", &["ulw-execute"], &[]),
            "/skill:ulw-execute"
        );
        assert_eq!(
            resolved("/ulw-execute\n", &["ulw-execute"], &[]),
            "/skill:ulw-execute\n"
        );
    }

    #[test]
    fn keeps_argument_whitespace_byte_for_byte() {
        assert_eq!(
            resolved("/debug   keep   gaps", &["debug"], &[]),
            "/skill:debug   keep   gaps"
        );
    }

    #[test]
    fn already_namespaced_and_other_commands_are_left_alone() {
        assert_eq!(
            resolved("/skill:ulw-execute p", &["ulw-execute"], &[]),
            "NotBare"
        );
        assert_eq!(resolved("/hooks:reload", &["hooks"], &[]), "NotBare");
        // A skill named `skill` loses to the registered `/skill` command the same way any other
        // shadowed name does; `taken` carries it in a real session.
        assert_eq!(
            resolved("/skill", &["skill"], &["skill"]),
            r#"Shadowed("skill")"#
        );
    }

    #[test]
    fn leading_whitespace_is_trimmed_like_the_refusal_does() {
        assert_eq!(
            resolved("  /ulw-execute p", &["ulw-execute"], &[]),
            "/skill:ulw-execute p"
        );
        assert_eq!(
            resolved("\n/ulw-execute", &["ulw-execute"], &[]),
            "/skill:ulw-execute"
        );
    }

    #[test]
    fn prose_and_paths_are_left_alone() {
        assert_eq!(
            resolved("ulw-execute the plan", &["ulw-execute"], &[]),
            "NotBare"
        );
        assert_eq!(
            resolved("see /ulw-execute", &["ulw-execute"], &[]),
            "NotBare"
        );
        assert_eq!(resolved("/usr/local/bin", &["usr"], &[]), "NotBare");
        assert_eq!(resolved("/foo=bar", &["foo"], &[]), "NotBare");
        assert_eq!(resolved("/", &["ulw-execute"], &[]), "NotBare");
    }

    #[test]
    fn unknown_names_report_themselves() {
        assert_eq!(
            resolved("/nope p", &["ulw-execute"], &[]),
            r#"Unavailable("nope")"#
        );
    }

    #[test]
    fn a_command_that_owns_the_name_shadows_the_skill() {
        assert_eq!(
            resolved("/ast-grep refactor", &["ast-grep"], &["ast-grep"]),
            r#"Shadowed("ast-grep")"#
        );
        // The skill stays reachable through its explicit form.
        assert_eq!(
            resolved("/skill:ast-grep refactor", &["ast-grep"], &["ast-grep"]),
            "NotBare"
        );
    }

    #[test]
    fn digit_leading_and_hyphenated_names_are_rewritten() {
        assert_eq!(
            resolved("/s3-check p", &["s3-check"], &[]),
            "/skill:s3-check p"
        );
        assert_eq!(resolved("/a1-b2", &["a1-b2"], &[]), "/skill:a1-b2");
    }

    #[test]
    fn malformed_tokens_are_not_names() {
        assert_eq!(resolved("/-leading", &["leading"], &[]), "NotBare");
        assert_eq!(resolved("/trailing-", &["trailing"], &[]), "NotBare");
        assert_eq!(
            resolved("/double--hyphen", &["double-hyphen"], &[]),
            "NotBare"
        );
        assert_eq!(resolved("/UPPER", &["UPPER"], &[]), "NotBare");
    }

    #[test]
    fn user_only_skills_still_rewrite() {
        // `disable-model-invocation` hides a skill from the model's listing, not from the user.
        let mut skill = skill("debug");
        skill.disable_model_invocation = true;
        assert_eq!(
            resolve_bare_skill_command("/debug p", &[skill], &[]),
            BareCommandOutcome::Expand("/skill:debug p".into())
        );
    }
}
