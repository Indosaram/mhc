use crate::config::expand;
use crate::evaluate::{PATH_PERMISSIONS, evaluate};
use crate::path_identity::names_some_files;
use crate::types::{Action, PermissionPresetName, Rule, Ruleset};
use crate::wildcard;
use std::fmt;
use std::path::Path;

/// Why a `--permission` entry sets no rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    /// No `=` between the tool and the action.
    MissingEquals,
    EmptyPermission,
    EmptyPattern,
    EmptyAction,
    /// An action other than `allow`, `deny` and `ask`.
    UnknownAction,
}

impl DropReason {
    /// The reason as a report states it.
    pub fn describe(self) -> &'static str {
        match self {
            Self::MissingEquals => "no \"=\" (expected tool=action or tool:pattern=action)",
            Self::EmptyPermission => "the tool name is empty",
            Self::EmptyPattern => "the pattern is empty",
            Self::EmptyAction => "the action is empty",
            Self::UnknownAction => "unknown action (expected allow, deny or ask)",
        }
    }
}

/// A `--permission` entry that sets no rule: the entry as written, trimmed, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DroppedEntry {
    pub entry: String,
    pub reason: DropReason,
}

/// The report names the entry and the reason, and nothing else of the flag.
impl fmt::Display for DroppedEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (entry, reason) = (&self.entry, self.reason.describe());
        write!(f, "Ignored --permission entry \"{entry}\": {reason}.")
    }
}

/// What a `--permission` value sets: the rules of its well-formed entries, in order, and every
/// other non-empty entry with why it was dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PermissionFlag {
    pub rules: Ruleset,
    pub dropped: Vec<DroppedEntry>,
}

pub fn parse_permission_flag(value: &str) -> Ruleset {
    parse_permission_flag_entries(value).rules
}

/// [`parse_permission_flag`] with the entries it drops. An empty entry (an empty value, a
/// trailing comma) sets nothing and is not reported.
pub fn parse_permission_flag_entries(value: &str) -> PermissionFlag {
    let mut flag = PermissionFlag::default();
    for entry in value.split(',').map(str::trim) {
        if entry.is_empty() {
            continue;
        }
        match parse_permission_entry(entry) {
            Ok(rule) => flag.rules.push(rule),
            // SAFETY-DIVERGENCE(permission-system/cli.ts): upstream skips an entry it cannot
            // parse without a word; mhc keeps it with the reason, and the session reports it.
            Err(reason) => flag.dropped.push(DroppedEntry {
                entry: entry.into(),
                reason,
            }),
        }
    }
    flag
}

fn parse_permission_entry(entry: &str) -> Result<Rule, DropReason> {
    let (left, action) = entry.split_once('=').ok_or(DropReason::MissingEquals)?;
    let (permission, pattern) = left.split_once(':').unwrap_or((left, "*"));
    let (permission, pattern) = (permission.trim(), pattern.trim());
    if permission.is_empty() {
        return Err(DropReason::EmptyPermission);
    }
    if pattern.is_empty() {
        return Err(DropReason::EmptyPattern);
    }
    let action = match action.trim() {
        "allow" => Action::Allow,
        "deny" => Action::Deny,
        "ask" => Action::Ask,
        "" => return Err(DropReason::EmptyAction),
        _ => return Err(DropReason::UnknownAction),
    };
    Ok(Rule {
        permission: permission.into(),
        pattern: pattern.into(),
        action,
    })
}

/// Whether the pattern `wide` matches whatever `narrow` matches. A `?` in it does not stand for a `*`.
fn covers(wide: &str, narrow: &str) -> bool {
    ["", "\u{1}\u{1}"]
        .iter()
        .all(|any| wildcard::matches(&narrow.replace('*', any), wide))
}

/// Whether some permission may match both names. Only a name without a wildcard can rule that out.
fn may_overlap(one: &str, other: &str) -> bool {
    if !one.contains(['*', '?']) {
        wildcard::matches(one, other)
    } else {
        other.contains(['*', '?']) || wildcard::matches(other, one)
    }
}

/// Whether `rule` is certain to lift only a part of what `deny` refuses. Path rules also match by the
/// file, which has many spellings, so a rule never counts as an exception to the deny of a path.
fn is_exception(rule: &Rule, deny: &Rule, cwd: &Path) -> bool {
    if !covers(&deny.permission, &rule.permission) || !covers(&deny.pattern, &rule.pattern) {
        return false;
    }
    if deny.pattern == "*"
        && rule.permission.contains(char::is_alphanumeric)
        && !wildcard::matches(&deny.permission, &rule.permission)
    {
        // One tool of several.
        return true;
    }
    if wildcard::matches(&deny.pattern, &rule.pattern) {
        return false;
    }
    if PATH_PERMISSIONS
        .iter()
        .any(|path| wildcard::matches(path, &rule.permission))
    {
        deny.pattern == "*" && names_some_files(&rule.pattern, cwd)
    } else {
        rule.pattern.contains(char::is_alphanumeric)
    }
}

/// The value of `--permission` or `--permission-preset` (`flag`) after it was given again: every
/// `--permission` counts, in order, as if the rules stood in one value. An earlier deny is repeated
/// behind a later rule that could lift more of it than an exception does, so it still decides. An
/// error says why the two values cannot be combined: two modes, a later rule that contradicts an
/// earlier deny, or a deny that cannot be repeated without undoing its own exception.
pub fn combine_permission_flag(flag: &str, earlier: &str, later: &str) -> Result<String, String> {
    if flag == maho_ext_api::PERMISSION_PRESET_FLAG {
        if earlier.trim() == later.trim() {
            return Ok(later.to_owned());
        }
        return Err(format!(
            "--{flag} names two different modes, \"{earlier}\" and \"{later}\". Keep only one of them."
        ));
    }
    if earlier.trim().is_empty() {
        return Ok(later.to_owned());
    }
    let combined = format!("{earlier},{later}");
    let home = maho_core::config::home_dir();
    let rules = |value: &str| -> Ruleset {
        parse_permission_flag(value)
            .into_iter()
            .map(|rule| Rule {
                pattern: expand(&rule.pattern, &home),
                ..rule
            })
            .collect()
    };
    let (before, after) = (rules(earlier), rules(&combined));
    for deny in before.iter().filter(|rule| rule.action == Action::Deny) {
        let action = |rules: &[Rule]| evaluate(&deny.permission, &deny.pattern, &[rules]).action;
        if action(&before) == Action::Deny && action(&after) != Action::Deny {
            return Err(format!(
                "--{flag} \"{later}\" would lift the rule {}:{}=deny of an earlier --{flag}. Remove one of them, or write both rules in one value, separated by a comma, where the last match wins.",
                deny.permission, deny.pattern
            ));
        }
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let later_rules = rules(later);
    let lifts = |rule: &Rule, deny: &Rule| {
        rule.action != Action::Deny
            && may_overlap(&rule.permission, &deny.permission)
            && !is_exception(rule, deny, &cwd)
    };
    let mut kept: Vec<String> = Vec::new();
    for (index, (deny, written)) in before
        .iter()
        .zip(parse_permission_flag(earlier))
        .enumerate()
        .filter(|(_, (deny, _))| deny.action == Action::Deny)
    {
        let own = || {
            before[index + 1..]
                .iter()
                .filter(|rule| rule.action != Action::Deny)
        };
        let lifted = own().any(|rule| {
            covers(&rule.permission, &deny.permission) && covers(&rule.pattern, &deny.pattern)
        });
        if lifted || !later_rules.iter().any(|rule| lifts(rule, deny)) {
            continue;
        }
        if let Some(exception) = own().find(|rule| {
            covers(&deny.permission, &rule.permission)
                && covers(&deny.pattern, &rule.pattern)
                && evaluate(&rule.permission, &rule.pattern, &[&before]).action != Action::Deny
        }) {
            return Err(format!(
                "--{flag} \"{later}\" could lift the rule {}:{}=deny of an earlier --{flag}, which has an exception for {}:{}. Write all rules in one value, separated by commas, where the last match wins.",
                deny.permission, deny.pattern, exception.permission, exception.pattern
            ));
        }
        let entry = format!("{}:{}=deny", written.permission, written.pattern);
        if !kept.contains(&entry) {
            kept.push(entry);
        }
    }
    Ok(std::iter::once(combined)
        .chain(kept)
        .collect::<Vec<_>>()
        .join(","))
}

pub fn parse_permission_preset_name(value: &str) -> Option<PermissionPresetName> {
    match value {
        "guarded" => Some(PermissionPresetName::Guarded),
        "full-access" => Some(PermissionPresetName::FullAccess),
        "workspace" => Some(PermissionPresetName::Workspace),
        "accept-edits" => Some(PermissionPresetName::AcceptEdits),
        "auto" => Some(PermissionPresetName::Auto),
        "read-only" => Some(PermissionPresetName::ReadOnly),
        "ask" => Some(PermissionPresetName::Ask),
        _ => None,
    }
}
pub fn parse_permission_preset_flag(value: &str) -> Option<PermissionPresetName> {
    parse_permission_preset_name(value.trim())
}

/// Tells the user about permission configuration problems the way senpi
/// `reportSettingsProblems` does for the codemode settings: a notification when there is a UI,
/// otherwise a diagnostic line, one for each problem. Control characters are shown escaped, so a
/// report stays one line and cannot drive the terminal.
pub fn report_problems(
    has_ui: bool,
    notify: &dyn Fn(&str),
    log: &dyn Fn(&str),
    problems: &[String],
) {
    for problem in problems {
        let mut line = String::with_capacity(problem.len());
        for c in problem.chars() {
            if c.is_control() {
                line.extend(c.escape_default());
            } else {
                line.push(c);
            }
        }
        if has_ui {
            notify(&line);
        } else {
            log(&line);
        }
    }
}
