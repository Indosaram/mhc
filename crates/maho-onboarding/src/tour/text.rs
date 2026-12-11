//! Message texts and names the shipped onboarding skill depends on (spec §4.1, §4.5–§4.7).

use std::path::Path;

use super::scan::{ScanReport, clip};

/// The welcome widget key.
pub const WIDGET_KEY: &str = "omo-onboarding";
/// Hidden message that opens a forced tour.
pub const BOOTSTRAP_TYPE: &str = "omo-onboarding:bootstrap";
/// Hidden message added before the first real prompt.
pub const CONTEXT_TYPE: &str = "omo-onboarding:context";
/// Hidden message carrying the background history scan.
pub const HISTORY_TYPE: &str = "omo-onboarding:history";
/// `--onboard`.
pub const ONBOARD_FLAG: &str = "onboard";
/// `--omo-senpi-onboarding-disabled`.
pub const DISABLE_FLAG: &str = "omo-senpi-onboarding-disabled";

/// `<skills root>/onboarding/SKILL.md`.
pub fn skill_file(skills_root: &Path) -> String {
    format!(
        "{}/onboarding/SKILL.md",
        skills_root
            .display()
            .to_string()
            .trim_end_matches(['/', '\\'])
    )
}

pub fn welcome_line() -> String {
    "Welcome to mhc. Ask me anything to get going.".to_owned()
}

pub fn bootstrap_text(skills_root: &Path) -> String {
    format!(
        "Follow {}. The person asked for the guided tour (mhc --onboard) and has not written \
         anything yet: open the conversation yourself with a short greeting, then start the tour.",
        skill_file(skills_root)
    )
}

/// The context added before the first real prompt; its opening tells the skill which case it is.
pub fn context_text(skills_root: &Path, forced: bool) -> String {
    let skill = skill_file(skills_root);
    if forced {
        format!(
            "Follow {skill}. Tour using their message. The person restarted the guided tour on \
             purpose, so weave their message into it."
        )
    } else {
        format!(
            "Answer fully; this is the person's first conversation with mhc. First deal with \
             what they actually asked, completely. Greet them in the language they wrote in, \
             and close with a single line offering a short tour of mhc. Only if they accept, \
             follow {skill}."
        )
    }
}

/// The one-line history summary, or `None` when the scan found no session.
pub fn history_text(report: &ScanReport) -> Option<String> {
    if report.digests.is_empty() {
        return None;
    }
    let sessions: Vec<String> = report
        .digests
        .iter()
        .map(|digest| {
            let date = digest
                .last_active_at
                .as_deref()
                .or(digest.started_at.as_deref())
                .map_or("unknown date", |time| time.get(..10).unwrap_or(time));
            let request = digest
                .first_request
                .as_deref()
                .or(digest.title.as_deref())
                .map_or_else(String::new, |text| clip(text, 140));
            let mut line = format!("{date} {} {}: {request}", digest.source, digest.cwd);
            if let Some(outcome) = &digest.outcome {
                line.push_str(" → ");
                line.push_str(&clip(outcome, 140));
            }
            line
        })
        .collect();
    Some(format!(
        "Background scan of the person's recent agent sessions ({} shown; call \
         onboarding_session_history for more): {}",
        sessions.len(),
        sessions.join(" | ")
    ))
}
