pub mod branch_entries;
pub mod entries;
pub mod repo;
pub mod session_row;
pub mod sql;
pub mod storage;
pub mod values;
pub use repo::SqliteSessionRepo;
use rusqlite::OptionalExtension;
pub use sql::{SqlQuery, SqlValue, join_sql_fragments};
pub use storage::SqliteStorage;

pub fn apply_initial_schema(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.execute_batch(include_str!("001_initial.sql"))?;
    ensure_branch_entry_index(db)
}

/// Idempotently upgrades an existing database's `ix_be_entry` index from the legacy
/// `(session_id, entry_id)` definition to the covering `(session_id, entry_id, entry_seq)` index.
pub fn ensure_branch_entry_index(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    let has_table = db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='branch_entries'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !has_table {
        return Ok(());
    }
    let mut stmt = db.prepare("PRAGMA index_info('ix_be_entry')")?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    if cols == ["session_id", "entry_id", "entry_seq"] {
        return Ok(());
    }
    // PERF-DIVERGENCE(senpi): upstream leaves existing databases with the non-covering ix_be_entry(session_id, entry_id); we transparently rebuild it to (session_id, entry_id, entry_seq) in a savepoint on startup/open without touching table data.
    db.execute_batch("SAVEPOINT upgrade_ix_be_entry")?;
    let upgrade = db.execute_batch(
        "DROP INDEX IF EXISTS ix_be_entry; \
         CREATE INDEX ix_be_entry ON branch_entries(session_id, entry_id, entry_seq);",
    );
    match upgrade {
        Ok(()) => db.execute_batch("RELEASE SAVEPOINT upgrade_ix_be_entry"),
        Err(err) => {
            let _ = db.execute_batch(
                "ROLLBACK TO SAVEPOINT upgrade_ix_be_entry; \
                 RELEASE SAVEPOINT upgrade_ix_be_entry;",
            );
            Err(err)
        }
    }
}
pub fn transaction<T>(
    db: &mut rusqlite::Connection,
    callback: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let transaction = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let result = callback(&transaction)?;
    transaction.commit()?;
    Ok(result)
}

pub fn open(path: &std::path::Path) -> rusqlite::Result<rusqlite::Connection> {
    rusqlite::Connection::open(path)
}
pub fn open_existing(path: &std::path::Path) -> rusqlite::Result<rusqlite::Connection> {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
}
pub fn open_read_only(path: &std::path::Path) -> rusqlite::Result<rusqlite::Connection> {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
}
