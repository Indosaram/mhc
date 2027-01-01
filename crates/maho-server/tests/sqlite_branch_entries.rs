use maho_agent::harness::session::{Entry, EntryKind};
use maho_server::sqlite::{
    apply_initial_schema, branch_entries::append_to_branch_index, entries::insert_entry,
};
#[test]
fn root_tip_and_divergent_branch_index_preserves_both_paths() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    apply_initial_schema(&db).unwrap();
    for (id, parent, seq) in [
        ("root", None, 1),
        ("left", Some("root"), 2),
        ("right", Some("root"), 3),
    ] {
        let entry = Entry {
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            seq,
            timestamp: 0,
            kind: EntryKind::Custom {
                custom_type: "test".into(),
                data: None,
            },
        };
        insert_entry(&db, "s", &entry).unwrap();
        append_to_branch_index(&db, "s", &entry).unwrap();
    }
    let branches = db
        .prepare("SELECT branch_id,tip_entry_id FROM branch_meta ORDER BY branch_id")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        branches,
        vec![
            ("right".into(), "right".into()),
            ("root".into(), "left".into())
        ]
    );
    let entries = db
        .prepare("SELECT entry_id FROM branch_entries WHERE branch_id='right' ORDER BY entry_seq")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(entries, vec!["root", "right"]);
    let mut query = maho_agent::harness::session::StorageBranchScan::new("right");
    assert_eq!(
        maho_server::sqlite::branch_entries::scan_branch(&db, "s", &query)
            .unwrap()
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        vec!["right", "root"]
    );
    query.order = Some(maho_agent::harness::session::BranchOrder::OldestFirst);
    query.stop_at_id = Some("root".into());
    assert_eq!(
        maho_server::sqlite::branch_entries::scan_branch(&db, "s", &query)
            .unwrap()
            .len(),
        1
    );
    query.stop_at_id = None;
    query.cursor = Some(maho_agent::harness::session::EntryCursor { seq: 1 });
    assert_eq!(
        maho_server::sqlite::branch_entries::scan_branch(&db, "s", &query).unwrap()[0].id,
        "right"
    );
    db.execute(
        "UPDATE entries SET payload='invalid JSON' WHERE session_id='s' AND id='right'",
        [],
    )
    .unwrap();
    assert!(maho_server::sqlite::branch_entries::scan_branch(&db, "s", &query).is_err());
    let structures =
        maho_server::sqlite::branch_entries::scan_branch_structure(&db, "s", &query).unwrap();
    assert_eq!(structures[0].id, "right");
    assert_eq!(structures[0].custom_type.as_deref(), Some("test"));
}

#[test]
fn branch_query_plan_uses_covering_ix_be_entry_on_10k_rows() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    apply_initial_schema(&db).unwrap();
    db.execute_batch("BEGIN").unwrap();
    let mut prev: Option<String> = None;
    for i in 1..=10_000_i64 {
        let id = format!("e{i:05}");
        let entry = Entry {
            id: id.clone(),
            parent_id: prev.clone(),
            seq: i,
            timestamp: i,
            kind: EntryKind::Custom {
                custom_type: "note".into(),
                data: None,
            },
        };
        insert_entry(&db, "s", &entry).unwrap();
        append_to_branch_index(&db, "s", &entry).unwrap();
        prev = Some(id);
    }
    db.execute_batch("COMMIT").unwrap();

    let start_plan = db
        .prepare(
            "EXPLAIN QUERY PLAN \
             SELECT b.branch_id,b.entry_seq \
             FROM branch_entries b \
             JOIN branch_meta m ON m.session_id=b.session_id AND m.branch_id=b.branch_id \
             WHERE b.session_id=?1 AND b.entry_id=?2 \
               AND ((m.base_seq IS NULL AND b.entry_seq>0) OR (m.base_seq IS NOT NULL AND b.entry_seq>m.base_seq)) \
               AND b.entry_seq<=m.tip_seq \
             ORDER BY m.tip_seq DESC,b.branch_id LIMIT 1",
        )
        .unwrap()
        .query_map(rusqlite::params!["s", "e10000"], |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join(" | ");
    assert!(
        start_plan.contains("COVERING INDEX ix_be_entry"),
        "expected covering ix_be_entry lookup, got: {start_plan}"
    );
    assert!(
        !start_plan.contains("ix_be_type") && !start_plan.contains("SCAN b"),
        "unexpected full scan in branch start plan: {start_plan}"
    );

    let seg_plan = db
        .prepare(
            "EXPLAIN QUERY PLAN \
             SELECT e.id,e.parent_id,e.seq,e.type,e.custom_type,e.timestamp,e.payload \
             FROM branch_entries b \
             CROSS JOIN entries e ON e.session_id=b.session_id AND e.id=b.entry_id \
             WHERE b.session_id=?1 AND b.branch_id=?2 AND b.entry_seq>?3 AND b.entry_seq<=?4 \
               AND (?5 IS NULL OR b.entry_type=?5) AND (?6 IS NULL OR e.custom_type=?6) \
               AND (?8 IS NULL OR b.entry_seq<?8) \
             ORDER BY b.entry_seq DESC LIMIT ?7",
        )
        .unwrap()
        .query_map(
            rusqlite::params![
                "s",
                "e00001",
                0_i64,
                10_000_i64,
                None::<String>,
                None::<String>,
                20_i64,
                None::<i64>
            ],
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join(" | ");
    assert!(
        seg_plan.contains("COVERING INDEX ix_be_seq")
            && seg_plan.contains("SEARCH e USING PRIMARY KEY (session_id=? AND id=?)"),
        "expected covering ix_be_seq + PK join, got: {seg_plan}"
    );

    let mut query = maho_agent::harness::session::StorageBranchScan::new("e10000");
    query.limit = Some(20);
    let entries = maho_server::sqlite::branch_entries::scan_branch(&db, "s", &query).unwrap();
    let structs =
        maho_server::sqlite::branch_entries::scan_branch_structure(&db, "s", &query).unwrap();
    assert_eq!(entries.len(), 20);
    assert_eq!(structs.len(), 20);
    assert_eq!(entries[0].id, "e10000");
    assert_eq!(entries[19].id, "e09981");
    assert_eq!(
        entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        structs.iter().map(|s| s.id.as_str()).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn existing_db_migration_upgrades_legacy_ix_be_entry_without_data_loss() {
    use maho_agent::harness::{context::background_context, session::*};
    use maho_server::sqlite::{SqliteSessionRepo, ensure_branch_entry_index};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let repo = SqliteSessionRepo::new(dir.path().to_path_buf(), None, Arc::new(|| 100));
    let ctx = background_context();
    let session = repo
        .create(
            SessionCreateOptions {
                id: Some("legacy-sess".into()),
                ..Default::default()
            },
            &ctx,
        )
        .await
        .unwrap();
    let metadata = session.metadata().clone();
    let branch = session.create_branch("test", None, &ctx).await.unwrap();
    branch
        .append_custom_entry("note".into(), Some(serde_json::json!({"n": 1})), &ctx)
        .await
        .unwrap();
    let second_id = branch
        .append_custom_entry("note".into(), Some(serde_json::json!({"n": 2})), &ctx)
        .await
        .unwrap();
    drop(branch);
    session.close(&ctx).await;

    let db_path = dir.path().join("legacy-sess.sqlite");
    {
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.execute_batch(
            "DROP INDEX ix_be_entry; \
             CREATE INDEX ix_be_entry ON branch_entries(session_id, entry_id);",
        )
        .unwrap();
        let old_cols: Vec<String> = raw
            .prepare("PRAGMA index_info('ix_be_entry')")
            .unwrap()
            .query_map([], |row| row.get(2))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(old_cols, vec!["session_id", "entry_id"]);
    }

    // Reopening via SqliteSessionRepo::open must transparently upgrade ix_be_entry.
    let reopened = repo.open(metadata, &ctx).await.unwrap();
    let reopened_branch = reopened.branch("test", &ctx).await.unwrap().unwrap();
    let branch_entries = reopened_branch.find_entries(None, &ctx).await.unwrap();
    assert_eq!(branch_entries.len(), 2);
    assert_eq!(branch_entries[0].id, second_id);
    drop(reopened_branch);
    reopened.close(&ctx).await;

    let raw = rusqlite::Connection::open(&db_path).unwrap();
    let new_cols: Vec<String> = raw
        .prepare("PRAGMA index_info('ix_be_entry')")
        .unwrap()
        .query_map([], |row| row.get(2))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(new_cols, vec!["session_id", "entry_id", "entry_seq"]);

    // Idempotent second call succeeds and preserves the index.
    ensure_branch_entry_index(&raw).unwrap();
    let after_cols: Vec<String> = raw
        .prepare("PRAGMA index_info('ix_be_entry')")
        .unwrap()
        .query_map([], |row| row.get(2))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(after_cols, vec!["session_id", "entry_id", "entry_seq"]);
}

#[test]
fn multi_branch_compaction_and_fork_ordering_parity() {
    use maho_agent::harness::session::{BranchOrder, EntryCursor, EntryType, StorageBranchScan};
    use maho_server::sqlite::branch_entries::{scan_branch, scan_branch_structure};

    let db = rusqlite::Connection::open_in_memory().unwrap();
    apply_initial_schema(&db).unwrap();

    let custom = |id: &str, parent: Option<&str>, seq: i64, tag: &str| Entry {
        id: id.into(),
        parent_id: parent.map(str::to_owned),
        seq,
        timestamp: seq * 10,
        kind: EntryKind::Custom {
            custom_type: tag.into(),
            data: Some(serde_json::json!({"id": id})),
        },
    };
    let compaction = |id: &str, parent: &str, seq: i64| Entry {
        id: id.into(),
        parent_id: Some(parent.into()),
        seq,
        timestamp: seq * 10,
        kind: EntryKind::Compaction {
            summary: format!("summary-{id}"),
            retained_tail: Vec::new(),
            tokens_before: 100,
            details: None,
            usage: None,
            from_hook: false,
        },
    };

    // 3-segment branch chain via compactions + forks:
    // Segment 1 (branch "root"): root(1) -> n2(2) -> c1(3) -> n4(4) -> n5(5)
    // Segment 2 (branch "f6", base="root" @3): f6(6, parent=n4) -> c2(7) -> f8(8) -> f9(9)
    // Segment 3 (branch "g10", base="f6" @7): g10(10, parent=f8) -> g11(11)
    let all = vec![
        custom("root", None, 1, "a"),
        custom("n2", Some("root"), 2, "b"),
        compaction("c1", "n2", 3),
        custom("n4", Some("c1"), 4, "a"),
        custom("n5", Some("n4"), 5, "b"),
        custom("f6", Some("n4"), 6, "a"),
        compaction("c2", "f6", 7),
        custom("f8", Some("c2"), 8, "b"),
        custom("f9", Some("f8"), 9, "a"),
        custom("g10", Some("f8"), 10, "b"),
        custom("g11", Some("g10"), 11, "a"),
    ];
    for entry in &all {
        insert_entry(&db, "s", entry).unwrap();
        append_to_branch_index(&db, "s", entry).unwrap();
    }

    let assert_parity = |query: &StorageBranchScan, expected_ids: &[&str]| {
        let entries = scan_branch(&db, "s", query).unwrap();
        let structs = scan_branch_structure(&db, "s", query).unwrap();
        let e_ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        let s_ids: Vec<&str> = structs.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(e_ids, expected_ids, "scan_branch mismatch for {query:?}");
        assert_eq!(
            s_ids, expected_ids,
            "scan_branch_structure mismatch for {query:?}"
        );
        for (e, s) in entries.iter().zip(structs.iter()) {
            assert_eq!(e.parent_id, s.parent_id);
            assert_eq!(e.seq, s.seq);
            assert_eq!(e.entry_type(), s.entry_type);
            assert_eq!(e.custom_type(), s.custom_type.as_deref());
            assert_eq!(e.timestamp, s.timestamp);
        }
    };

    // Full newest-first and oldest-first across all 3 segments.
    let newest = StorageBranchScan::new("g11");
    assert_parity(
        &newest,
        &["g11", "g10", "f8", "c2", "f6", "n4", "c1", "n2", "root"],
    );

    let mut oldest = StorageBranchScan::new("g11");
    oldest.order = Some(BranchOrder::OldestFirst);
    assert_parity(
        &oldest,
        &["root", "n2", "c1", "n4", "f6", "c2", "f8", "g10", "g11"],
    );

    // Limit = 0 and limits crossing segment boundaries.
    let mut lim0 = StorageBranchScan::new("g11");
    lim0.limit = Some(0);
    assert_parity(&lim0, &[]);

    let mut lim4 = StorageBranchScan::new("g11");
    lim4.limit = Some(4);
    assert_parity(&lim4, &["g11", "g10", "f8", "c2"]);

    let mut lim5_old = StorageBranchScan::new("g11");
    lim5_old.order = Some(BranchOrder::OldestFirst);
    lim5_old.limit = Some(5);
    assert_parity(&lim5_old, &["root", "n2", "c1", "n4", "f6"]);

    // Cursor pagination in both directions.
    let mut cursor_new = StorageBranchScan::new("g11");
    cursor_new.cursor = Some(EntryCursor { seq: 8 });
    assert_parity(&cursor_new, &["c2", "f6", "n4", "c1", "n2", "root"]);

    let mut cursor_old = StorageBranchScan::new("g11");
    cursor_old.order = Some(BranchOrder::OldestFirst);
    cursor_old.cursor = Some(EntryCursor { seq: 6 });
    assert_parity(&cursor_old, &["c2", "f8", "g10", "g11"]);

    // stop_at_type and stop_at_id across segments.
    let mut stop_compaction_new = StorageBranchScan::new("g11");
    stop_compaction_new.stop_at_type = Some(EntryType::Compaction);
    assert_parity(&stop_compaction_new, &["g11", "g10", "f8", "c2"]);

    let mut stop_compaction_old = StorageBranchScan::new("g11");
    stop_compaction_old.order = Some(BranchOrder::OldestFirst);
    stop_compaction_old.stop_at_type = Some(EntryType::Compaction);
    assert_parity(&stop_compaction_old, &["root", "n2", "c1"]);

    let mut stop_id = StorageBranchScan::new("g11");
    stop_id.stop_at_id = Some("n4".into());
    assert_parity(&stop_id, &["g11", "g10", "f8", "c2", "f6", "n4"]);

    // entry_type + custom_type filters across all 3 segments.
    let mut filtered = StorageBranchScan::new("g11");
    filtered.entry_type = Some(EntryType::Custom);
    filtered.custom_type = Some("a".into());
    assert_parity(&filtered, &["g11", "f6", "n4", "root"]);
}

fn bench_decode_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    let id: String = row.get(0)?;
    let parent: Option<String> = row.get(1)?;
    let seq: i64 = row.get(2)?;
    let kind: String = row.get(3)?;
    let custom: Option<String> = row.get(4)?;
    let timestamp: i64 = row.get(5)?;
    let payload: String = row.get(6)?;
    let mut entry: serde_json::Value = serde_json::from_str(&payload).expect("valid payload json");
    entry["id"] = serde_json::json!(id);
    entry["parentId"] = serde_json::json!(parent);
    entry["seq"] = serde_json::json!(seq);
    entry["timestamp"] = serde_json::json!(timestamp);
    entry["type"] = serde_json::json!(kind);
    if kind == "custom" {
        entry["customType"] = serde_json::json!(custom.expect("custom_type present"));
    }
    Ok(serde_json::from_value(entry).expect("valid entry"))
}

fn bench_read_entries_before(
    db: &rusqlite::Connection,
    session: &str,
    ids: &[String],
) -> Vec<Entry> {
    let ids_json = serde_json::to_string(ids).expect("serialize ids");
    let mut stmt = db
        .prepare_cached(
            "SELECT id,parent_id,seq,type,custom_type,timestamp,payload \
             FROM entries \
             WHERE session_id=?1 AND (?2 IS NULL OR type=?2) AND (?3 IS NULL OR custom_type=?3) \
               AND (?4 IS NULL OR seq>=?4) AND (?5 IS NULL OR seq<=?5) \
               AND (?7 IS NULL OR id IN (SELECT value FROM json_each(?7))) \
             ORDER BY seq ASC LIMIT ?6",
        )
        .expect("prepare before read_entries");
    stmt.query_map(
        rusqlite::params![
            session,
            None::<&str>,
            None::<&str>,
            None::<i64>,
            None::<i64>,
            -1_i64,
            Some(ids_json),
        ],
        bench_decode_entry,
    )
    .expect("query before read_entries")
    .collect::<Result<Vec<_>, _>>()
    .expect("collect before read_entries")
}

fn bench_scan_branch_ids_before(
    db: &rusqlite::Connection,
    session: &str,
    start: &str,
    limit: usize,
) -> Vec<String> {
    let (mut branch, mut upper) = db
        .query_row(
            "SELECT b.branch_id,b.entry_seq \
             FROM branch_entries b \
             JOIN branch_meta m ON m.session_id=b.session_id AND m.branch_id=b.branch_id \
             WHERE b.session_id=?1 AND b.entry_id=?2 \
               AND ((m.base_seq IS NULL AND b.entry_seq>0) OR (m.base_seq IS NOT NULL AND b.entry_seq>m.base_seq)) \
               AND b.entry_seq<=m.tip_seq \
             ORDER BY m.tip_seq DESC,b.branch_id LIMIT 1",
            rusqlite::params![session, start],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .expect("before start branch lookup");
    let mut segments = Vec::new();
    loop {
        let (base, lower) = db
            .query_row(
                "SELECT base_branch_id,base_seq FROM branch_meta WHERE session_id=?1 AND branch_id=?2",
                rusqlite::params![session, branch],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<i64>>(1)?)),
            )
            .expect("before branch_meta lookup");
        segments.push((branch, lower.unwrap_or(0), upper));
        if let Some(base) = base {
            branch = base;
            upper = lower.unwrap_or(0);
        } else {
            break;
        }
    }
    let mut output = Vec::new();
    for (branch, lower, upper) in segments {
        if output.len() >= limit {
            break;
        }
        let stop = db
            .prepare_cached(
                "SELECT MAX(entry_seq) FROM branch_entries \
                 WHERE session_id=?1 AND branch_id=?2 AND entry_seq>?3 AND entry_seq<=?4 \
                   AND ((?5 IS NOT NULL AND entry_type=?5) OR (?6 IS NOT NULL AND entry_id=?6))",
            )
            .expect("prepare before stop")
            .query_row(
                rusqlite::params![session, branch, lower, upper, None::<&str>, None::<&str>],
                |row| row.get::<_, Option<i64>>(0),
            )
            .expect("query before stop");
        let lower = stop.map_or(lower, |s| s - 1);
        let remaining = i64::try_from(limit - output.len()).unwrap_or(i64::MAX);
        let mut stmt = db
            .prepare_cached(
                "SELECT b.entry_id FROM branch_entries b \
                 CROSS JOIN entries e ON e.session_id=b.session_id AND e.id=b.entry_id \
                 WHERE b.session_id=?1 AND b.branch_id=?2 AND b.entry_seq>?3 AND b.entry_seq<=?4 \
                   AND (?5 IS NULL OR b.entry_type=?5) AND (?6 IS NULL OR e.custom_type=?6) \
                   AND (?8 IS NULL OR b.entry_seq<?8) \
                 ORDER BY b.entry_seq DESC LIMIT ?7",
            )
            .expect("prepare before segment");
        let ids = stmt
            .query_map(
                rusqlite::params![
                    session,
                    branch,
                    lower,
                    upper,
                    None::<&str>,
                    None::<&str>,
                    remaining,
                    None::<i64>,
                ],
                |row| row.get::<_, String>(0),
            )
            .expect("query before segment")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect before segment");
        output.extend(ids);
        if stop.is_some() {
            break;
        }
    }
    output
}

fn bench_median_us<F: FnMut()>(warmup: usize, iters: usize, mut f: F) -> f64 {
    for _ in 0..warmup {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = std::time::Instant::now();
        f();
        samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

#[test]
#[ignore = "manual --release microbenchmark for before/after sqlite query plans"]
fn bench_before_vs_after_sqlite_branch_and_read_entries() {
    use maho_agent::harness::session::StorageBranchScan;
    use maho_server::sqlite::{
        branch_entries::{scan_branch, scan_branch_structure},
        ensure_branch_entry_index,
        entries::{read_entries, read_entry_structures},
    };
    use std::collections::BTreeMap;

    println!("\n=== SQLite Before vs After (--release, median us) ===");
    println!(
        "{:<8} {:<26} {:>12} {:>12} {:>10}",
        "N", "Operation", "Before (us)", "After (us)", "Speedup"
    );

    for &(n, before_iters, after_iters) in
        &[(1_000_i64, 50, 200), (10_000, 15, 200), (100_000, 5, 200)]
    {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        apply_initial_schema(&db).unwrap();
        db.execute_batch("BEGIN").unwrap();
        let mut prev: Option<String> = None;
        for i in 1..=n {
            let id = format!("e{i:06}");
            let entry = Entry {
                id: id.clone(),
                parent_id: prev.clone(),
                seq: i,
                timestamp: i,
                kind: EntryKind::Custom {
                    custom_type: "note".into(),
                    data: Some(serde_json::json!({"i": i})),
                },
            };
            insert_entry(&db, "s", &entry).unwrap();
            append_to_branch_index(&db, "s", &entry).unwrap();
            prev = Some(id);
        }
        db.execute_batch("COMMIT").unwrap();

        let step = n / 20;
        let requested: Vec<String> = (1..=20).map(|k| format!("e{:06}", k * step)).collect();
        let tip = format!("e{n:06}");
        let mut scan_query = StorageBranchScan::new(&tip);
        scan_query.limit = Some(20);

        // BEFORE: legacy non-covering ix_be_entry(session_id, entry_id) + legacy queries.
        db.execute_batch(
            "DROP INDEX ix_be_entry; \
             CREATE INDEX ix_be_entry ON branch_entries(session_id, entry_id);",
        )
        .unwrap();

        let before_read = bench_median_us(2, before_iters, || {
            let rows = bench_read_entries_before(&db, "s", &requested);
            assert_eq!(rows.len(), 20);
        });
        let before_scan = bench_median_us(2, before_iters, || {
            let ids = bench_scan_branch_ids_before(&db, "s", &tip, 20);
            let entries = bench_read_entries_before(&db, "s", &ids);
            let mut by_id: BTreeMap<_, _> =
                entries.into_iter().map(|e| (e.id.clone(), e)).collect();
            let ordered: Vec<_> = ids.into_iter().filter_map(|id| by_id.remove(&id)).collect();
            assert_eq!(ordered.len(), 20);
        });
        let before_struct = bench_median_us(2, before_iters, || {
            let ids = bench_scan_branch_ids_before(&db, "s", &tip, 20);
            let structs = read_entry_structures(&db, "s", &ids).unwrap();
            assert_eq!(structs.len(), 20);
        });

        let before_read_ids: Vec<String> = bench_read_entries_before(&db, "s", &requested)
            .into_iter()
            .map(|e| e.id)
            .collect();
        let before_scan_ids = bench_scan_branch_ids_before(&db, "s", &tip, 20);

        // AFTER: covering ix_be_entry(session_id, entry_id, entry_seq) + optimized production functions.
        ensure_branch_entry_index(&db).unwrap();

        let after_read = bench_median_us(5, after_iters, || {
            let rows = read_entries(&db, "s", &requested).unwrap();
            assert_eq!(rows.len(), 20);
        });
        let after_scan = bench_median_us(5, after_iters, || {
            let rows = scan_branch(&db, "s", &scan_query).unwrap();
            assert_eq!(rows.len(), 20);
        });
        let after_struct = bench_median_us(5, after_iters, || {
            let rows = scan_branch_structure(&db, "s", &scan_query).unwrap();
            assert_eq!(rows.len(), 20);
        });

        let after_read_ids: Vec<String> = read_entries(&db, "s", &requested)
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        let after_scan_ids: Vec<String> = scan_branch(&db, "s", &scan_query)
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        let after_struct_ids: Vec<String> = scan_branch_structure(&db, "s", &scan_query)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(before_read_ids, after_read_ids);
        assert_eq!(before_scan_ids, after_scan_ids);
        assert_eq!(before_scan_ids, after_struct_ids);

        println!(
            "{:<8} {:<26} {:>12.1} {:>12.1} {:>9.1}x",
            n,
            "read_entries(K=20)",
            before_read,
            after_read,
            before_read / after_read
        );
        println!(
            "{:<8} {:<26} {:>12.1} {:>12.1} {:>9.1}x",
            n,
            "scan_branch(limit=20)",
            before_scan,
            after_scan,
            before_scan / after_scan
        );
        println!(
            "{:<8} {:<26} {:>12.1} {:>12.1} {:>9.1}x",
            n,
            "scan_branch_structure(20)",
            before_struct,
            after_struct,
            before_struct / after_struct
        );
    }
}
