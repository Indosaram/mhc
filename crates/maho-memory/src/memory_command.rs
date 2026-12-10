//! The `/memory` command: the committed view, the bank commands, `doctor` and `unlock`.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §3.3 and §5. The bank subcommands
//! (`status`, `search`, `forget`, `update`, `prune`, `import-legacy`) stay in
//! [`crate::extension::run_command`]; this module adds the git store's side.
use std::path::PathBuf;
use std::sync::Arc;

use maho_ext_api::{ExtensionApi, ExtensionContext, ExtensionUiDialogOptions, NotificationType};
use serde_json::json;

use crate::engine_session::Engine;
use crate::extension::{MemoryContext, run_command};
use crate::{memory_doctor, memory_view};

/// The registered description: every subcommand.
pub const DESCRIPTION: &str = "Long-term memory: view, status, engine, search <query>, forget <id>, update <id>, prune, import-legacy, doctor, unlock <path>";

/// The registered argument hint.
pub const HINT: &str = "[view|status|engine|search <query>|forget <id>|update <id> …|prune|import-legacy …|doctor …|unlock <path>]";

/// The single place a session's memory-write policy would refuse a write made by this command
/// (`memory-surface.md` §0.4). No policy is enforced here yet, so nothing is refused.
fn write_denied(_ctx: &ExtensionContext) -> Option<String> {
    None
}

/// Everything `/memory` needs to answer one call.
pub struct MemoryCommand {
    pub memory: Arc<MemoryContext>,
    pub engine: Arc<Engine>,
    pub sender: Arc<ExtensionApi>,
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
            "doctor" => self.doctor(ctx, rest),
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
        match self.engine.command_store(ctx, &self.sender) {
            Ok((store, _)) => match memory_view::committed_view(&store) {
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
        let status = self.memory.status_text();
        let bank = status.lines().next().unwrap_or_default();
        info(format!(
            "{view}\n\n{bank} — /memory status for the bank sizes"
        ))
    }

    fn doctor(&self, ctx: &ExtensionContext, args: &str) -> Reply {
        let options = match memory_doctor::parse_options(args) {
            Ok(options) => options,
            Err(message) => return error(message),
        };
        let (store, config) = match self.engine.command_store(ctx, &self.sender) {
            Ok(found) => found,
            Err(message) => return error(message),
        };
        let report =
            memory_doctor::run_checks(&store, &config, chrono::Utc::now().timestamp_millis());
        let mut fixes = Vec::new();
        if options.fix {
            let has_repository = report.checks.first().is_some_and(|check| {
                check.name == "repository" && check.level == memory_doctor::Level::Ok
            });
            if let Some(denial) = write_denied(ctx) {
                fixes.push(format!("[fix] skipped: {denial}"));
            } else if has_repository {
                fixes = memory_doctor::apply_fixes(&store, options.dry_run);
            } else {
                fixes.push("[fix] skipped: there is no repository to fix".to_owned());
            }
        }
        let text = if options.json {
            let mut value = report.to_json();
            if options.fix {
                value["fixes"] = json!(fixes);
            }
            serde_json::to_string_pretty(&value).unwrap_or_default()
        } else {
            let mut text = report.render();
            for line in &fixes {
                text.push('\n');
                text.push_str(line);
            }
            text
        };
        let level = match report.level() {
            memory_doctor::Level::Fail => NotificationType::Error,
            memory_doctor::Level::Warn => NotificationType::Warning,
            memory_doctor::Level::Ok => NotificationType::Info,
        };
        (text, level)
    }

    async fn unlock(&self, ctx: &ExtensionContext, argument: &str) -> Reply {
        let (store, _) = match self.engine.command_store(ctx, &self.sender) {
            Ok(found) => found,
            Err(message) => return error(message),
        };
        let target = match memory_view::lock_target(&store.paths.repo, argument) {
            Ok(target) => target,
            Err(message) => return error(format!("Memory: {message}")),
        };
        if let Some(denial) = write_denied(ctx) {
            return error(denial);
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
        match memory_view::remove_lock(&store, &target) {
            Ok(text) => info(text),
            Err(message) => error(format!("Memory: {message}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
