//! Gateway rules injection (`docs/cleanroom/specs/tool-integrations.md` §10).
//!
//! An external gateway program keeps per-session operating rules in
//! `<agent dir>/gateway/gateway.sqlite` (table `gateway_rules_blocks`). When the merged config has
//! a non-empty `gateway.scopes`, the rules block of the current session is placed into the system
//! prompt before each agent start, inside a marked region that later turns replace in place.

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// File name of the rules database inside `<agent dir>/gateway/`.
pub const RULES_DB_FILE: &str = "gateway.sqlite";
/// Line opening the injected region.
pub const RULES_BEGIN: &str = "<!-- mhc gateway rules: begin -->";
/// Line closing the injected region.
pub const RULES_END: &str = "<!-- mhc gateway rules: end -->";

/// The rules database of `agent_dir` (independent of `$MAHO_GATEWAY_DIR`).
pub fn rules_db_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("gateway").join(RULES_DB_FILE)
}

/// The non-empty entries of `gateway.scopes` in the merged config view.
pub fn scopes_from_view(view: Option<&Value>) -> Vec<String> {
    view.and_then(|view| view.get("gateway"))
        .and_then(|gateway| gateway.get("scopes"))
        .and_then(Value::as_array)
        .map(|scopes| {
            scopes
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|scope| !scope.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `prompt` with `block` placed in exactly one marked region: an existing region is replaced,
/// otherwise the region is appended after a blank line.
pub fn place_rules(prompt: &str, block: &str) -> String {
    let region = format!("{RULES_BEGIN}\n{}\n{RULES_END}", block.trim_end());
    if let Some(start) = prompt.find(RULES_BEGIN)
        && let Some(end_offset) = prompt[start..].find(RULES_END)
    {
        let end = start + end_offset + RULES_END.len();
        return format!("{}{region}{}", &prompt[..start], &prompt[end..]);
    }
    if prompt.trim().is_empty() {
        return region;
    }
    format!("{}\n\n{region}", prompt.trim_end())
}

fn lookup(db: &Path, session_id: &str) -> rusqlite::Result<Option<(String, String)>> {
    let connection = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection
        .query_row(
            "SELECT scope, block FROM gateway_rules_blocks WHERE session_durable_id = ?1",
            [session_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
}

/// Reads rules for one process; a failure is reported once.
#[derive(Debug)]
pub struct RulesInjector {
    db: PathBuf,
    reported: AtomicBool,
}

impl RulesInjector {
    pub fn new(db: impl Into<PathBuf>) -> Self {
        Self {
            db: db.into(),
            reported: AtomicBool::new(false),
        }
    }

    /// The system prompt with the rules of `session_id`, or `None` when nothing changes: no
    /// scopes configured, no database, no row, a row whose scope is not configured, or a read
    /// error (reported through `report` once per injector).
    pub fn inject(
        &self,
        system_prompt: &str,
        session_id: &str,
        scopes: &[String],
        report: &dyn Fn(&str),
    ) -> Option<String> {
        if scopes.is_empty() || !self.db.is_file() {
            return None;
        }
        match lookup(&self.db, session_id) {
            Ok(Some((scope, block))) if scopes.iter().any(|wanted| *wanted == scope) => {
                Some(place_rules(system_prompt, &block))
            }
            Ok(_) => None,
            Err(error) => {
                if !self.reported.swap(true, Ordering::SeqCst) {
                    report(&format!(
                        "gateway: cannot read rules from {}: {error}",
                        self.db.display()
                    ));
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn create_db(path: &Path, rows: &[(&str, &str, &str)]) {
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS gateway_rules_blocks (session_durable_id TEXT PRIMARY KEY, scope TEXT, version TEXT, block TEXT, updated_at INTEGER)",
            )
            .unwrap();
        for (session, scope, block) in rows {
            connection
                .execute(
                    "INSERT OR REPLACE INTO gateway_rules_blocks VALUES (?1, ?2, '1', ?3, 0)",
                    [session, scope, block],
                )
                .unwrap();
        }
    }

    fn scopes(list: &[&str]) -> Vec<String> {
        list.iter().map(|scope| (*scope).to_owned()).collect()
    }

    #[test]
    fn without_scopes_nothing_changes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(RULES_DB_FILE);
        create_db(&db, &[("S", "team", "RULES")]);
        let injector = RulesInjector::new(&db);
        assert_eq!(injector.inject("base", "S", &[], &|_| {}), None);
        assert!(scopes_from_view(Some(&serde_json::json!({"gateway": {}}))).is_empty());
    }

    #[test]
    fn rules_are_appended_then_replaced_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(RULES_DB_FILE);
        create_db(&db, &[("S", "team", "RULES")]);
        let injector = RulesInjector::new(&db);
        let team = scopes(&["team"]);
        let first = injector.inject("base", "S", &team, &|_| {}).unwrap();
        assert!(first.ends_with(&format!("{RULES_BEGIN}\nRULES\n{RULES_END}")));
        assert!(first.starts_with("base\n\n"));
        create_db(&db, &[("S", "team", "RULES2")]);
        let second = injector.inject(&first, "S", &team, &|_| {}).unwrap();
        assert_eq!(second.matches(RULES_BEGIN).count(), 1);
        assert!(second.contains("RULES2"));
        assert!(!second.contains("RULES\n"));
    }

    #[test]
    fn other_sessions_and_other_scopes_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(RULES_DB_FILE);
        create_db(&db, &[("OTHER", "team", "RULES"), ("S", "ops", "RULES")]);
        let injector = RulesInjector::new(&db);
        assert_eq!(
            injector.inject("base", "S", &scopes(&["team"]), &|_| {}),
            None
        );
    }

    #[test]
    fn a_missing_database_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("gateway").join(RULES_DB_FILE);
        let injector = RulesInjector::new(&db);
        assert_eq!(
            injector.inject("base", "S", &scopes(&["team"]), &|_| {}),
            None
        );
        assert!(!db.exists());
    }

    #[test]
    fn a_database_without_the_table_reports_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(RULES_DB_FILE);
        Connection::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE other (x INTEGER)")
            .unwrap();
        let injector = RulesInjector::new(&db);
        let reports = RefCell::new(Vec::new());
        let report = |message: &str| reports.borrow_mut().push(message.to_owned());
        let team = scopes(&["team"]);
        assert_eq!(injector.inject("base", "S", &team, &report), None);
        assert_eq!(injector.inject("base", "S", &team, &report), None);
        assert_eq!(reports.borrow().len(), 1);
    }
}
