use maho_agent::harness::session::{Entry, EntryKind, EntryScan, ScanOrder, UsageRow, UsageScan};
use maho_server::sqlite::{apply_initial_schema, entries::*};
use serde_json::json;
#[test]
fn entry_roundtrip_scan_filters_and_parent_integrity() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    apply_initial_schema(&db).unwrap();
    let first = Entry {
        id: "one".into(),
        parent_id: None,
        seq: 1,
        timestamp: 123,
        kind: EntryKind::Custom {
            custom_type: "test".into(),
            data: Some(json!(null)),
        },
    };
    let second = Entry {
        id: "two".into(),
        parent_id: Some("one".into()),
        seq: 2,
        timestamp: 124,
        kind: EntryKind::Custom {
            custom_type: "other".into(),
            data: None,
        },
    };
    assert!(insert_entry(&db, "s", &second).is_err());
    insert_entry(&db, "s", &first).unwrap();
    insert_entry(&db, "s", &second).unwrap();
    assert_eq!(
        scan_entries(
            &db,
            "s",
            &EntryScan {
                order: Some(ScanOrder::Desc),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![second, first.clone()]
    );
    assert_eq!(
        scan_entries(
            &db,
            "s",
            &EntryScan {
                custom_type: Some("test".into()),
                from_seq: Some(1),
                to_seq: Some(1),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![first]
    );
    assert!(
        scan_entries(&db, "other", &EntryScan::default())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn selected_entry_reads_do_not_decode_corrupt_unrequested_payloads() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    apply_initial_schema(&db).unwrap();
    let entry = Entry {
        id: "valid".into(),
        parent_id: None,
        seq: 1,
        timestamp: 0,
        kind: EntryKind::Custom {
            custom_type: "test".into(),
            data: None,
        },
    };
    insert_entry(&db, "s", &entry).unwrap();
    let corrupt = Entry {
        id: "corrupt".into(),
        seq: 2,
        ..entry.clone()
    };
    insert_entry(&db, "s", &corrupt).unwrap();
    db.execute(
        "UPDATE entries SET payload='invalid JSON' WHERE id='corrupt'",
        [],
    )
    .unwrap();
    assert_eq!(
        read_entries(&db, "s", &["valid".into()]).unwrap(),
        vec![entry]
    );
    assert!(read_entries(&db, "s", &["corrupt".into()]).is_err());
}
#[test]
fn usage_roundtrip_preserves_adjustment_details_and_range() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    apply_initial_schema(&db).unwrap();
    let usage = UsageRow {
        id: "usage".into(),
        seq: 2,
        usage: Default::default(),
        entry_id: None,
        adjustment: true,
        details: Some(json!(null)),
    };
    insert_usage(&db, "s", &usage).unwrap();
    assert_eq!(
        scan_usage(&db, "s", &UsageScan::default()).unwrap(),
        vec![usage]
    );
    assert!(
        scan_usage(
            &db,
            "s",
            &UsageScan {
                from_seq: Some(3),
                ..Default::default()
            }
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn read_entries_handles_empty_duplicate_missing_and_cross_session_ids() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    apply_initial_schema(&db).unwrap();
    for (id, parent, seq) in [
        ("e1", None, 1),
        ("e2", Some("e1"), 2),
        ("e3", Some("e2"), 3),
    ] {
        insert_entry(
            &db,
            "s1",
            &Entry {
                id: id.into(),
                parent_id: parent.map(str::to_owned),
                seq,
                timestamp: seq,
                kind: EntryKind::Custom {
                    custom_type: "t".into(),
                    data: Some(json!({"seq": seq})),
                },
            },
        )
        .unwrap();
    }
    insert_entry(
        &db,
        "s2",
        &Entry {
            id: "e1".into(),
            parent_id: None,
            seq: 1,
            timestamp: 99,
            kind: EntryKind::Custom {
                custom_type: "other".into(),
                data: None,
            },
        },
    )
    .unwrap();

    assert!(read_entries(&db, "s1", &[]).unwrap().is_empty());
    assert!(
        read_entries(&db, "s1", &["missing".into()])
            .unwrap()
            .is_empty()
    );
    assert!(
        read_entries(&db, "unknown", &["e1".into()])
            .unwrap()
            .is_empty()
    );

    let dedup = read_entries(
        &db,
        "s1",
        &[
            "e3".into(),
            "missing".into(),
            "e1".into(),
            "e3".into(),
            "e1".into(),
        ],
    )
    .unwrap();
    assert_eq!(
        dedup.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        vec!["e1", "e3"]
    );
    assert_eq!(dedup[0].timestamp, 1);
    assert_eq!(dedup[1].timestamp, 3);
}

#[test]
fn read_entries_query_plan_uses_primary_key_lookup_on_10k_rows() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    apply_initial_schema(&db).unwrap();
    db.execute_batch("BEGIN").unwrap();
    let mut prev: Option<String> = None;
    for i in 1..=10_000_i64 {
        let id = format!("e{i:05}");
        insert_entry(
            &db,
            "s",
            &Entry {
                id: id.clone(),
                parent_id: prev.clone(),
                seq: i,
                timestamp: i,
                kind: EntryKind::Custom {
                    custom_type: "note".into(),
                    data: None,
                },
            },
        )
        .unwrap();
        prev = Some(id);
    }
    db.execute_batch("COMMIT").unwrap();

    let requested: Vec<String> = (1..=20).map(|k| format!("e{:05}", k * 500)).collect();
    let ids_json = serde_json::to_string(&requested).unwrap();
    let plan = db
        .prepare(
            "EXPLAIN QUERY PLAN \
             SELECT e.id,e.parent_id,e.seq,e.type,e.custom_type,e.timestamp,e.payload \
             FROM (SELECT DISTINCT value FROM json_each(?2)) j \
             CROSS JOIN entries e ON e.session_id=?1 AND e.id=j.value \
             ORDER BY e.seq ASC",
        )
        .unwrap()
        .query_map(rusqlite::params!["s", ids_json], |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let joined = plan.join(" | ");
    assert!(
        joined.contains("SEARCH e USING PRIMARY KEY (session_id=? AND id=?)"),
        "expected PK lookup on entries, got: {joined}"
    );
    assert!(
        !joined.contains("ix_entry_seq") && !joined.contains("SCAN e"),
        "unexpected full scan in read_entries plan: {joined}"
    );

    let mut reversed = requested.clone();
    reversed.reverse();
    let fetched = read_entries(&db, "s", &reversed).unwrap();
    assert_eq!(
        fetched.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
        requested
    );
}
