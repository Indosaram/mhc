//! The `/memory` command: the committed view, the bank commands, `doctor` and `unlock`.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §3.3 and §5. The bank subcommands
//! (`status`, `search`, `forget`, `update`, `prune`, `import-legacy`) stay in
//! [`crate::extension::run_command`]; this module adds the git store's side.
use std::path::PathBuf;
use std::sync::Arc;

use maho_ext_api::{ExtensionApi, ExtensionContext, ExtensionUiDialogOptions, NotificationType};
use serde_json::json;

use crate::engine_session::{Engine, publish_status};
use crate::extension::{MemoryContext, run_command};
use crate::write_guard::{SessionRole, write_refusal};
use crate::{memory_doctor, memory_view};

/// The registered description: every subcommand.
pub const DESCRIPTION: &str = "Long-term memory: view, status, engine, search <query>, forget <id>, update <id>, prune, import-legacy, doctor, unlock <path>";

/// The registered argument hint.
pub const HINT: &str = "[view|status|engine|search <query>|forget <id>|update <id> …|prune|import-legacy …|doctor …|unlock <path>]";

/// Everything `/memory` needs to answer one call.
pub struct MemoryCommand {
    pub memory: Arc<MemoryContext>,
    pub engine: Arc<Engine>,
    pub sender: Arc<ExtensionApi>,
    pub role: Arc<SessionRole>,
    pub legacy_root: PathBuf,
    pub people: bool,
}

type Reply = (String, NotificationType);

fn error(text: impl Into<String>) -> Reply {
    (text.into(), NotificationType::Error)
}

fn info(text: impl Into<String>) -> Reply {
    (text.into(), NotificationType::Info)
}

/// The committed view followed by the first line of the bank status and the hint to `/memory status`.
fn with_bank_line(view: &str, bank_status: &str) -> String {
    let bank = bank_status.lines().next().unwrap_or_default();
    format!("{view}\n\n{bank} — /memory status for the bank sizes")
}

/// What `/memory doctor` prints: the text report or the JSON object, with the `[fix]` lines after it
/// (as a `fixes` key in JSON, which only a `--fix` run carries).
fn doctor_text(
    report: &memory_doctor::Report,
    options: memory_doctor::Options,
    fixes: &[String],
) -> String {
    if options.json {
        let mut value = report.to_json();
        if options.fix {
            value["fixes"] = json!(fixes);
        }
        return serde_json::to_string_pretty(&value).unwrap_or_default();
    }
    let mut text = report.render();
    for line in fixes {
        text.push('\n');
        text.push_str(line);
    }
    text
}

impl MemoryCommand {
    /// Run `/memory <raw>`: the text to show and how loudly.
    pub async fn run(&self, raw: &str, ctx: &ExtensionContext) -> Reply {
        let trimmed = raw.trim();
        let (word, rest) = trimmed
            .split_once(char::is_whitespace)
            .map_or((trimmed, ""), |(word, rest)| (word, rest.trim()));
        match word {
            "engine" => info(self.engine.describe(ctx)),
            "view" => self.view(ctx),
            "" if self.engine.is_on() => self.bare(ctx),
            "" | "status" | "stats" => info(format!(
                "{}\n{}",
                self.engine.status_line(),
                run_command(&self.memory, &self.legacy_root, self.people, raw)
            )),
            "doctor" => self.doctor(ctx, rest).await,
            "unlock" => self.unlock(ctx, rest).await,
            _ => info(run_command(
                &self.memory,
                &self.legacy_root,
                self.people,
                raw,
            )),
        }
    }

    fn view(&self, ctx: &ExtensionContext) -> Reply {
        match self.engine.command_scope(ctx, &self.sender, true) {
            Ok(scope) => match memory_view::committed_view(&scope.store) {
                Ok(text) => info(text),
                Err(message) => error(message),
            },
            Err(message) => error(message),
        }
    }

    fn bare(&self, ctx: &ExtensionContext) -> Reply {
        let (view, level) = self.view(ctx);
        if level == NotificationType::Error {
            return (view, level);
        }
        info(with_bank_line(&view, &self.memory.status_text()))
    }

    async fn doctor(&self, ctx: &ExtensionContext, args: &str) -> Reply {
        let options = match memory_doctor::parse_options(args) {
            Ok(options) => options,
            Err(message) => return error(message),
        };
        // Without a repository the report is its `repository` failure, so the store is not opened.
        let scope = match self.engine.command_scope(ctx, &self.sender, false) {
            Ok(scope) => scope,
            Err(message) => return error(message),
        };
        let denial = options
            .fix
            .then(|| write_refusal(&self.role, "/memory doctor --fix"))
            .flatten();
        // The checks and fixes run git; keep them off the async worker.
        let (store, config) = (scope.store.clone(), scope.config.clone());
        let checked = crate::engine::off_worker(move || {
            let report =
                memory_doctor::run_checks(&store, &config, jiff::Timestamp::now().as_millisecond());
            let mut fixes = Vec::new();
            let mut fixed = false;
            if options.fix {
                let has_repository = report.checks.first().is_some_and(|check| {
                    check.name == "repository" && check.level == memory_doctor::Level::Ok
                });
                if let Some(denial) = denial {
                    fixes.push(format!("[fix] skipped: {denial}"));
                } else if has_repository {
                    fixes = memory_doctor::apply_fixes(&store, &config, options.dry_run);
                    fixed = !options.dry_run;
                } else {
                    fixes.push("[fix] skipped: there is no repository to fix".to_owned());
                }
            }
            (report, fixes, fixed)
        })
        .await;
        let (report, fixes, fixed) = match checked {
            Ok(checked) => checked,
            Err(message) => return error(message),
        };
        if fixed {
            publish_status(ctx, &scope.store);
        }
        let text = doctor_text(&report, options, &fixes);
        let level = match report.level() {
            memory_doctor::Level::Fail => NotificationType::Error,
            memory_doctor::Level::Warn => NotificationType::Warning,
            memory_doctor::Level::Ok => NotificationType::Info,
        };
        (text, level)
    }

    async fn unlock(&self, ctx: &ExtensionContext, argument: &str) -> Reply {
        let scope = match self.engine.command_scope(ctx, &self.sender, true) {
            Ok(scope) => scope,
            Err(message) => return error(message),
        };
        let store = &scope.store;
        let target = match memory_view::lock_target(&store.paths.repo, argument) {
            Ok(target) => target,
            Err(message) => return error(format!("Memory: {message}")),
        };
        if let Some(denial) = write_refusal(&self.role, "/memory unlock") {
            return error(format!("Memory: {denial}"));
        }
        if !ctx.has_ui {
            return error(
                "Memory: /memory unlock asks for confirmation, which needs a person at the \
                 terminal; the lock file was kept.",
            );
        }
        let question = format!(
            "Remove the git lock file {}? Only do this when no git process is running in the \
             memory repository.",
            target.shown
        );
        let confirmed = ctx
            .ui
            .confirm(
                "Remove git lock file",
                &question,
                ExtensionUiDialogOptions::default(),
            )
            .await;
        if !confirmed {
            return info("Memory: the lock file was kept.");
        }
        match memory_view::remove_lock(store, &target) {
            Ok(text) => info(text),
            Err(message) => error(format!("Memory: {message}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_doctor::{Check, Level, Options, Report};

    fn report() -> Report {
        Report {
            identity: "proj-1".to_owned(),
            checks: vec![Check {
                name: "repository".to_owned(),
                level: Level::Ok,
                detail: "fine".to_owned(),
            }],
        }
    }

    #[test]
    fn the_bare_view_ends_with_the_bank_line_and_the_status_hint() {
        let text = with_bank_line(
            "Memory: proj-1\nHEAD abc",
            "Memory: /data\nWrite bank: project\n",
        );
        assert!(text.starts_with("Memory: proj-1\nHEAD abc\n\n"), "{text}");
        assert!(
            text.ends_with("Memory: /data — /memory status for the bank sizes"),
            "{text}"
        );
    }

    #[test]
    fn a_fix_run_appends_its_lines_to_the_text_report_and_to_the_json_object() {
        let fixes = vec!["[fix] removed the stale lock memory-write.lock (pid 7)".to_owned()];
        let options = Options {
            json: false,
            fix: true,
            dry_run: false,
        };
        let text = doctor_text(&report(), options, &fixes);
        assert!(text.ends_with(&fixes[0]), "{text}");

        let json_options = Options {
            json: true,
            ..options
        };
        let parsed: serde_json::Value =
            serde_json::from_str(&doctor_text(&report(), json_options, &fixes)).expect("json");
        assert_eq!(parsed["fixes"][0], fixes[0]);
        assert_eq!(parsed["identity"], "proj-1");

        let plain = Options {
            json: true,
            fix: false,
            dry_run: false,
        };
        let without: serde_json::Value =
            serde_json::from_str(&doctor_text(&report(), plain, &[])).expect("json");
        assert!(without.get("fixes").is_none());
    }

    #[test]
    fn every_subcommand_is_in_the_description_and_the_hint() {
        for name in [
            "view",
            "status",
            "engine",
            "search",
            "forget",
            "update",
            "prune",
            "import-legacy",
            "doctor",
            "unlock",
        ] {
            assert!(
                DESCRIPTION.contains(name),
                "{name} is missing from the description"
            );
            assert!(HINT.contains(name), "{name} is missing from the hint");
        }
    }
}
