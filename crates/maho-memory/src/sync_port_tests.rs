use super::*;
use crate::store::RememberOptions;

const ID: &str = "app-1234abcd";

struct Machine {
    _dir: tempfile::TempDir,
    ctx: SyncContext,
    store: MemoryStore,
}

fn machine(name: &str) -> Machine {
    let dir = tempfile::tempdir().expect("dir");
    let ctx = SyncContext {
        root: dir.path().join("memory"),
        data_dir: dir.path().join("mnemopi"),
        machine: name.to_owned(),
    };
    let store = MemoryStore::new(&ctx.root, ID);
    store.open().expect("open");
    Machine {
        _dir: dir,
        ctx,
        store,
    }
}

impl Machine {
    fn commit(&self, files: &[(&str, Option<&str>)]) {
        let _guard = self.store.writer_lock("test").expect("lock");
        let mut paths = Vec::new();
        for (path, text) in files {
            let target = self.store.paths.repo.join(path);
            match text {
                Some(text) => write_atomic(&target, text.as_bytes()).expect("write"),
                None => std::fs::remove_file(&target).expect("remove"),
            }
            paths.push((*path).to_owned());
        }
        self.store
            .commit_paths(&paths, "test: content")
            .expect("commit");
    }

    fn text(&self, path: &str) -> Option<String> {
        self.store.committed_text(path)
    }

    fn bank(&self) -> Store {
        Store::open(
            &bank_path(&self.ctx.data_dir, &self.store).expect("bank"),
            crate::extension::AGENT_SESSION,
        )
        .expect("open bank")
    }

    fn retain(&self, content: &str) -> String {
        self.bank()
            .remember(
                content,
                &RememberOptions {
                    source: "coding-agent-retain".into(),
                    scope: "global".into(),
                    ..Default::default()
                },
            )
            .expect("remember")
    }

    fn export(&self, since: Option<&str>) -> ExportOutput {
        export(&self.ctx, ID, since).expect("export")
    }

    fn apply(&self, input: &str) -> ApplyOutput {
        let (_, rows) = parse_input(input).expect("parse");
        apply(&self.ctx, ID, rows).expect("apply")
    }

    fn apply_export(&self, exported: &ExportOutput) -> ApplyOutput {
        self.apply(&serde_json::to_string(exported).expect("json"))
    }
}

fn keys(rows: &[SyncRow]) -> Vec<String> {
    rows.iter().map(|row| row.key.clone()).collect()
}

fn last_subject(store: &MemoryStore) -> String {
    store
        .git_ok(&store.paths.repo, &["log", "-1", "--format=%s"])
        .expect("log")
        .trim()
        .to_owned()
}

#[test]
fn export_and_apply_round_trip_files_and_recall_rows() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let b = machine("box-b");
    a.commit(&[
        (
            "notes/facts/deploy.md",
            Some("---\ndescription: d\n---\n- uses relay\n"),
        ),
        ("notes/plan.md", Some("---\ndescription: p\n---\nship it\n")),
    ]);
    let id = a.retain("the owner prefers Korean replies");

    let exported = a.export(None);
    assert!(exported.full);
    assert!(keys(&exported.rows).contains(&"notes/facts/deploy.md".to_owned()));
    assert!(keys(&exported.rows).contains(&id));
    let applied = b.apply_export(&exported);

    assert_eq!(applied.status, "applied", "{applied:?}");
    assert_eq!(
        b.text("notes/facts/deploy.md").as_deref(),
        Some("---\ndescription: d\n---\n- uses relay\n")
    );
    assert_eq!(
        b.text("notes/plan.md").as_deref(),
        Some("---\ndescription: p\n---\nship it\n")
    );
    let subject = last_subject(&b.store);
    assert!(
        subject.starts_with("chore(sync): apply ") && subject.ends_with(" rows from mac-a"),
        "{subject}"
    );
    let row = b.bank().sync_record(&id).expect("read").expect("row");
    assert_eq!(row.content, "the owner prefers Korean replies");
    assert_eq!(row.scope.as_deref(), Some("global"));

    // B's next export carries none of what it just applied back to A.
    let echo = b.export(None);
    let echo_back = b.export(Some(&echo.cursor));
    assert!(echo_back.rows.is_empty(), "{:?}", echo_back.rows);
    let reapplied = a.apply_export(&echo);
    assert_eq!(reapplied.applied, 0, "{reapplied:?}");
}

#[test]
fn append_style_files_are_unioned() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let b = machine("box-b");
    a.commit(&[("notes/facts/f.md", Some("---\ndescription: f\n---\n- a1\n"))]);
    b.commit(&[("notes/facts/f.md", Some("---\ndescription: f\n---\n- b1\n"))]);

    let applied = b.apply_export(&a.export(None));

    let merged = applied
        .outcomes
        .iter()
        .find(|row| row.key == "notes/facts/f.md")
        .expect("outcome");
    assert_eq!(merged.outcome, "merged", "{applied:?}");
    assert_eq!(
        b.text("notes/facts/f.md").as_deref(),
        Some("---\ndescription: f\n---\n- b1\n\n- a1\n")
    );
    // The merged file goes back to A, which fast-forwards to it.
    let back = b.export(None);
    let row = back
        .rows
        .iter()
        .find(|row| row.key == "notes/facts/f.md")
        .expect("merged row");
    assert!(row.parent_sha256.is_some());
    a.apply_export(&back);
    assert_eq!(a.text("notes/facts/f.md"), b.text("notes/facts/f.md"));
}

#[test]
fn a_concurrent_edit_keeps_local_and_writes_a_sync_conflict_file() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let b = machine("box-b");
    a.commit(&[(
        "notes/plan.md",
        Some("---\ndescription: p\n---\nA's plan\n"),
    )]);
    b.commit(&[(
        "notes/plan.md",
        Some("---\ndescription: p\n---\nB's plan\n"),
    )]);

    let applied = b.apply_export(&a.export(None));

    assert_eq!(applied.conflicts.len(), 1, "{applied:?}");
    let conflict = &applied.conflicts[0];
    assert!(
        conflict.starts_with("notes/plan.md.sync-conflict-") && conflict.ends_with("-mac-a.md"),
        "{conflict}"
    );
    assert_eq!(
        b.text("notes/plan.md").as_deref(),
        Some("---\ndescription: p\n---\nB's plan\n")
    );
    assert_eq!(
        b.text(conflict).as_deref(),
        Some("---\ndescription: p\n---\nA's plan\n")
    );
    let status = status_lines(&b.store).join("\n");
    assert!(status.contains("1 pending conflict(s)"), "{status}");
    assert!(status.contains(conflict.as_str()), "{status}");
    // The conflict copy is never exported.
    assert!(
        !keys(&b.export(None).rows)
            .iter()
            .any(|key| key.contains(".sync-conflict-"))
    );
}

#[test]
fn deletes_travel_as_tombstones_and_suppress_older_rows() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let b = machine("box-b");
    a.commit(&[("notes/old.md", Some("---\ndescription: o\n---\nold\n"))]);
    let id = a.retain("a fact that will be forgotten");
    let first = a.export(None);
    b.apply_export(&first);
    assert!(b.text("notes/old.md").is_some());

    a.commit(&[("notes/old.md", None)]);
    assert!(a.bank().forget(&id).expect("forget"));
    let second = a.export(Some(&first.cursor));

    assert!(!second.full);
    assert!(
        second.rows.iter().all(|row| row.deleted),
        "{:?}",
        second.rows
    );
    assert_eq!(second.rows.len(), 2);
    let applied = b.apply_export(&second);
    assert_eq!(applied.applied, 2, "{applied:?}");
    assert_eq!(b.text("notes/old.md"), None);
    assert!(b.bank().sync_record(&id).expect("read").is_none());

    // A third machine replays the first export after the delete: nothing comes back.
    let mut stale = first.clone();
    for row in &mut stale.rows {
        row.origin_machine = "pc-c".to_owned();
        row.hlc = row.hlc.replace(".mac-a", ".pc-c");
    }
    let replay = b.apply_export(&stale);
    assert_eq!(replay.applied, 0, "{replay:?}");
    assert!(
        replay.outcomes.iter().all(|row| matches!(
            row.outcome.as_str(),
            "tombstoned" | "already-applied" | "unchanged"
        )),
        "{replay:?}"
    );
    assert_eq!(b.text("notes/old.md"), None);
    assert!(b.bank().sync_record(&id).expect("read").is_none());
}

#[test]
fn reapplying_the_same_rows_changes_nothing() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let b = machine("box-b");
    a.commit(&[("notes/facts/x.md", Some("---\ndescription: x\n---\n- x\n"))]);
    a.retain("remember x");
    let exported = a.export(None);
    let first = b.apply_export(&exported);
    let head = b.store.head();

    let second = b.apply_export(&exported);

    assert!(first.applied >= 2, "{first:?}");
    assert_eq!(second.applied, 0);
    assert_eq!(second.status, "noop");
    assert!(second.commits.is_empty());
    assert_eq!(b.store.head(), head);
}

#[test]
fn secret_looking_rows_are_neither_exported_nor_applied() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let b = machine("box-b");
    a.commit(&[
        (
            "notes/keys.md",
            Some("---\ndescription: k\n---\nOPENAI_API_KEY=abc123\n"),
        ),
        (
            "notes/ok.md",
            Some("---\ndescription: ok\n---\nrotate secrets quarterly\n"),
        ),
    ]);
    a.retain("the deploy key is ghp_abcdefghijklmnop");

    let exported = a.export(None);

    assert!(!keys(&exported.rows).contains(&"notes/keys.md".to_owned()));
    assert!(keys(&exported.rows).contains(&"notes/ok.md".to_owned()));
    assert!(
        exported
            .rows
            .iter()
            .all(|row| !looks_like_secret(&row.content))
    );
    assert!(
        exported
            .refused
            .iter()
            .any(|refusal| refusal.key == "notes/keys.md")
    );

    let content = "---\ndescription: s\n---\n-----BEGIN PRIVATE KEY-----\n";
    let forged = serde_json::json!([{
        "kind": "file",
        "key": "notes/stolen.md",
        "content": content,
        "content_sha256": sha256_hex(content),
        "origin_machine": "pc-c",
        "hlc": "1766000000000.000000.pc-c",
    }]);
    let applied = b.apply(&forged.to_string());
    assert_eq!(applied.status, "partial");
    assert_eq!(applied.refused[0].reason, "looks like a secret");
    assert_eq!(b.text("notes/stolen.md"), None);
    assert!(!b.store.paths.repo.join("notes/stolen.md").exists());
}

#[test]
fn excluded_paths_are_never_exported_or_applied() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    a.commit(&[("notes/n.md", Some("---\ndescription: n\n---\nn\n"))]);
    for dir in ["locks", "reflection-slots", "transient-runs", "recall-wake"] {
        write_atomic(&a.store.paths.runtime.join(dir).join("x.md"), b"state").expect("write");
    }
    let exported = a.export(None);
    for row in &exported.rows {
        assert!(
            row.kind == RowKind::Recall || syncable_path(&row.key),
            "{}",
            row.key
        );
    }
    for path in [
        "runtime/x.md",
        "notes/locks/x.md",
        "notes/reflection-slots/x.md",
        "notes/transient-runs/x.md",
        "notes/recall-wake/x.md",
        "notes/../system/x.md",
        "/etc/passwd.md",
        "notes/a.md.sync-conflict-20261221-x.md",
        "notes\\x.md",
    ] {
        assert!(!syncable_path(path), "{path}");
    }
    let content = "x";
    let rows = serde_json::json!([{
        "kind": "file", "key": "runtime/x.md", "content": content,
        "content_sha256": sha256_hex(content), "origin_machine": "pc-c",
        "hlc": "1766000000000.000000.pc-c",
    }]);
    let applied = a.apply(&rows.to_string());
    assert_eq!(applied.refused[0].reason, "path is not synced");
    assert!(!a.store.paths.repo.join("runtime").exists());
}

#[test]
fn malformed_input_is_refused_row_by_row_or_whole() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    assert!(parse_input("{not json").is_err());
    assert!(parse_input("{\"rows\": 3}").is_err());
    assert!(parse_input("\"rows\"").is_err());
    let good = "---\ndescription: g\n---\ngood\n";
    let oversize = "x".repeat(MAX_CONTENT_BYTES + 1);
    let rows = serde_json::json!([
        {"kind": "blob", "key": "notes/a.md"},
        {"kind": "file", "key": "notes/b.md"},
        {"kind": "file", "key": "notes/c.md", "content": "c", "content_sha256": sha256_hex("other"),
         "origin_machine": "pc-c", "hlc": "1766000000000.000000.pc-c"},
        {"kind": "file", "key": "notes/d.md", "content": oversize, "content_sha256": sha256_hex(&oversize),
         "origin_machine": "pc-c", "hlc": "1766000000000.000000.pc-c"},
        {"kind": "file", "key": "notes/e.md", "content": "e", "content_sha256": sha256_hex("e"),
         "origin_machine": "pc-c", "hlc": "yesterday"},
        {"kind": "recall", "key": "m1", "content": "not json", "content_sha256": sha256_hex("not json"),
         "origin_machine": "pc-c", "hlc": "1766000000000.000000.pc-c"},
        {"kind": "file", "key": "notes/good.md", "content": good, "content_sha256": sha256_hex(good),
         "origin_machine": "pc-c", "hlc": "1766000000000.000001.pc-c"},
    ]);

    let applied = b.apply(&rows.to_string());

    let reasons: Vec<&str> = applied.refused.iter().map(|r| r.reason.as_str()).collect();
    assert_eq!(applied.refused.len(), 6, "{reasons:?}");
    assert!(reasons[0].starts_with("unknown kind"));
    assert!(reasons[1].starts_with("malformed row"));
    assert_eq!(reasons[2], "content_sha256 does not match the content");
    assert!(reasons[3].starts_with("content over"));
    assert_eq!(reasons[4], "malformed hlc");
    assert!(reasons[5].starts_with("malformed recall content"));
    assert_eq!(applied.status, "partial");
    assert_eq!(applied.applied, 1);
    assert_eq!(b.text("notes/good.md").as_deref(), Some(good));
}

#[test]
fn an_interrupted_apply_is_rolled_back_before_the_next_one() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    b.commit(&[("notes/kept.md", Some("---\ndescription: k\n---\nmine\n"))]);
    let head = b.store.head();
    // An apply killed after writing its files and staging them, before its commit.
    let half = "---\ndescription: k\n---\nhalf-applied\n";
    write_atomic(&b.store.paths.repo.join("notes/kept.md"), half.as_bytes()).expect("write");
    write_atomic(&b.store.paths.repo.join("notes/new.md"), b"new").expect("write");
    b.store
        .git_ok(
            &b.store.paths.repo,
            &["add", "-A", "--", "notes/kept.md", "notes/new.md"],
        )
        .expect("stage");
    let journal = Journal {
        nonce: "n1".into(),
        files: BTreeMap::from([
            (
                "notes/kept.md".to_owned(),
                (
                    Some("---\ndescription: k\n---\nmine\n".to_owned()),
                    Some(half.to_owned()),
                ),
            ),
            ("notes/new.md".to_owned(), (None, Some("new".to_owned()))),
        ]),
    };
    write_atomic(
        &journal_path(&b.store),
        serde_json::to_string(&journal).expect("json").as_bytes(),
    )
    .expect("journal");

    let applied = b.apply("[]");

    assert_eq!(applied.recovered.len(), 2);
    assert_eq!(b.store.head(), head);
    assert_eq!(
        std::fs::read_to_string(b.store.paths.repo.join("notes/kept.md")).expect("kept"),
        "---\ndescription: k\n---\nmine\n"
    );
    assert!(!b.store.paths.repo.join("notes/new.md").exists());
    assert!(
        b.store
            .status_in(&b.store.paths.repo, &[])
            .expect("status")
            .is_empty()
    );
    assert!(!journal_path(&b.store).exists());
}

#[test]
fn a_journal_whose_commit_landed_is_dropped_without_touching_files() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    let guard = b.store.writer_lock("test").expect("lock");
    write_atomic(&b.store.paths.repo.join("notes/x.md"), b"x").expect("write");
    b.store
        .commit_paths(
            &["notes/x.md".to_owned()],
            "chore(sync): apply 1 rows from pc-c\n\nSync-Apply: n2",
        )
        .expect("commit");
    drop(guard);
    let journal = Journal {
        nonce: "n2".into(),
        files: BTreeMap::from([("notes/x.md".to_owned(), (None, Some("x".to_owned())))]),
    };
    write_atomic(
        &journal_path(&b.store),
        serde_json::to_string(&journal).expect("json").as_bytes(),
    )
    .expect("journal");

    let applied = b.apply("[]");

    assert!(applied.recovered.is_empty());
    assert_eq!(b.text("notes/x.md").as_deref(), Some("x"));
}

#[test]
fn a_cursor_that_is_not_current_yields_a_full_export() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    a.commit(&[("notes/n.md", Some("---\ndescription: n\n---\nn\n"))]);
    let first = a.export(None);
    let current = a.export(Some(&first.cursor));
    assert!(!current.full && current.rows.is_empty());
    assert_eq!(current.cursor, first.cursor);

    for stale in ["v1.mac-a.0", "garbage", "v1.other-machine.1", ""] {
        let again = a.export(Some(stale));
        assert!(again.full, "{stale}");
        assert!(
            keys(&again.rows).contains(&"notes/n.md".to_owned()),
            "{stale}"
        );
    }
}

#[test]
fn rows_from_this_machine_are_skipped_and_status_reports_the_last_apply() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    assert_eq!(
        status_lines(&a.store),
        vec!["Sync: not synced yet".to_owned()]
    );
    a.commit(&[("notes/n.md", Some("---\ndescription: n\n---\nn\n"))]);
    let exported = a.export(None);

    let applied = a.apply_export(&exported);

    assert!(applied.outcomes.iter().all(|row| row.outcome == "own-row"));
    let status = status_lines(&a.store).join("\n");
    assert!(status.contains("Sync: last apply"), "{status}");
    assert!(status.contains("Sync: no pending conflicts"), "{status}");
}

#[test]
fn a_synced_recall_row_keeps_its_scope() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let b = machine("box-b");
    let id = a
        .bank()
        .remember(
            "a session-scoped memory",
            &RememberOptions {
                scope: "session".into(),
                ..Default::default()
            },
        )
        .expect("remember");

    b.apply_export(&a.export(None));

    let row = b.bank().sync_record(&id).expect("read").expect("row");
    assert_eq!(row.scope.as_deref(), Some("session"));
    let other_session = Store::open(
        &bank_path(&b.ctx.data_dir, &b.store).expect("bank"),
        "another-session",
    )
    .expect("open");
    assert!(!other_session.forget(&id).expect("forget"));
    assert!(b.bank().sync_record(&id).expect("read").is_some());
}

fn file_row(
    key: &str,
    content: Option<&str>,
    parent: Option<&str>,
    machine: &str,
    hlc: u64,
) -> Value {
    let sha = sha256_hex(content.or(parent).unwrap_or_default());
    serde_json::json!({
        "kind": "file",
        "key": key,
        "content": content.unwrap_or_default(),
        "content_sha256": sha,
        "parent_sha256": parent.map(sha256_hex),
        "deleted": content.is_none(),
        "origin_machine": machine,
        "hlc": format!("{hlc:013}.000000.{machine}"),
    })
}

#[test]
fn an_edit_and_a_delete_converge_in_either_arrival_order() {
    if !crate::engine::git_available() {
        return;
    }
    let v1 = "---\ndescription: n\n---\nv1\n";
    let v2 = "---\ndescription: n\n---\nv2\n";
    let base = file_row("notes/n.md", Some(v1), None, "pc-a", 1_766_000_000_000);
    let delete = file_row("notes/n.md", None, Some(v1), "pc-a", 1_766_000_000_200);
    let edit = file_row("notes/n.md", Some(v2), Some(v1), "pc-c", 1_766_000_000_100);
    let one = machine("box-1");
    let two = machine("box-2");
    for (store, order) in [(&one, [&delete, &edit]), (&two, [&edit, &delete])] {
        store.apply(&serde_json::json!([base]).to_string());
        for row in order {
            store.apply(&serde_json::json!([row]).to_string());
        }
    }
    assert_eq!(one.text("notes/n.md").as_deref(), Some(v2));
    assert_eq!(one.text("notes/n.md"), two.text("notes/n.md"));
    // The deleted version itself replayed later stays deleted.
    let three = machine("box-3");
    three.apply(&serde_json::json!([base]).to_string());
    three.apply(&serde_json::json!([delete]).to_string());
    let mut replay = base.clone();
    replay["origin_machine"] = "pc-z".into();
    replay["hlc"] = "1766000000000.000000.pc-z".into();
    let outcome = three.apply(&serde_json::json!([replay]).to_string());
    assert!(
        matches!(
            outcome.outcomes[0].outcome.as_str(),
            "tombstoned" | "already-applied"
        ),
        "{outcome:?}"
    );
    assert_eq!(outcome.applied, 0);
    assert_eq!(three.text("notes/n.md"), None);
}

#[test]
fn a_journal_found_deep_in_history_or_already_committed_restores_nothing() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    let guard = b.store.writer_lock("test").expect("lock");
    write_atomic(&b.store.paths.repo.join("notes/x.md"), b"x").expect("write");
    b.store
        .commit_paths(
            &["notes/x.md".to_owned()],
            "chore(sync): apply 1 rows from pc-c\n\nSync-Apply: deep",
        )
        .expect("commit");
    for n in 0..205 {
        b.store
            .git_ok(
                &b.store.paths.repo,
                &[
                    "commit",
                    "-q",
                    "--allow-empty",
                    "--no-verify",
                    "-m",
                    &format!("filler {n}"),
                ],
            )
            .expect("filler");
    }
    drop(guard);
    let journal = |nonce: &str| Journal {
        nonce: nonce.into(),
        files: BTreeMap::from([("notes/x.md".to_owned(), (None, Some("x".to_owned())))]),
    };
    for nonce in ["deep", "never-committed"] {
        write_atomic(
            &journal_path(&b.store),
            serde_json::to_string(&journal(nonce))
                .expect("json")
                .as_bytes(),
        )
        .expect("journal");
        let applied = b.apply("[]");
        assert!(applied.recovered.is_empty(), "{nonce}: {applied:?}");
        assert_eq!(b.text("notes/x.md").as_deref(), Some("x"), "{nonce}");
        assert!(b.store.paths.repo.join("notes/x.md").is_file(), "{nonce}");
    }
}

#[test]
fn the_recall_bank_is_the_one_sessions_recorded() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    assert_eq!(bank_of(&a.store).as_deref(), Ok(ID));
    record_bank(&a.store, "work-32mzh27kxzmrs").expect("record");
    let id = Store::open(
        &Banks::new(&a.ctx.data_dir)
            .db_path("work-32mzh27kxzmrs")
            .expect("path"),
        crate::extension::AGENT_SESSION,
    )
    .expect("bank")
    .remember(
        "written by a session in a path-keyed bank",
        &RememberOptions::default(),
    )
    .expect("remember");

    let exported = a.export(None);

    assert!(keys(&exported.rows).contains(&id), "{:?}", exported.rows);
    let unnamed = MemoryStore::new(&a.ctx.root, "...");
    assert!(bank_of(&unnamed).is_err());
}

#[test]
fn the_clock_ignores_far_future_peers_and_rolls_a_full_counter() {
    let mut state = SyncState::default();
    let first = state.tick("m");
    let far = now_ms() + MAX_CLOCK_SKEW_MS + 60_000;
    state.observe(&format!("{far:013}.000000.peer"));
    assert!(state.clock.wall_ms < far);
    let near = now_ms() + 60_000;
    state.observe(&format!("{near:013}.999999.peer"));
    assert_eq!(
        (state.clock.wall_ms, state.clock.counter),
        (near, MAX_HLC_COUNTER)
    );
    let next = state.tick("m");
    assert_eq!(parse_hlc(&next), Some((near + 1, 0, "m")));
    assert!(hlc_newer(&next, &first));
}

#[test]
fn a_recall_edit_older_than_the_local_change_keeps_the_local_memory() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    let id = b
        .bank()
        .remember(
            "local text",
            &RememberOptions {
                timestamp: Some("2026-12-21T12:00:00.000Z".into()),
                ..Default::default()
            },
        )
        .expect("remember");
    let row = |text: &str, iso: &str, machine: &str| {
        let content = serde_json::to_string(&RecallRecord {
            content: text.into(),
            source: None,
            importance: 0.5,
            timestamp: None,
            metadata: None,
            valid_until: None,
            memory_type: None,
            scope: None,
        })
        .expect("json");
        let wall = chrono::DateTime::parse_from_rfc3339(iso)
            .expect("iso")
            .timestamp_millis();
        serde_json::json!([{
            "kind": "recall", "key": id, "content": content,
            "content_sha256": sha256_hex(&content), "origin_machine": machine,
            "hlc": format!("{wall:013}.000000.{machine}"),
        }])
        .to_string()
    };

    let older = b.apply(&row("older peer text", "2026-12-21T11:00:00Z", "pc-c"));
    assert_eq!(older.outcomes[0].outcome, "kept-local", "{older:?}");
    assert_eq!(
        b.bank()
            .sync_record(&id)
            .expect("read")
            .expect("row")
            .content,
        "local text"
    );
    let newer = b.apply(&row("newer peer text", "2026-12-21T13:00:00Z", "pc-d"));
    assert_eq!(newer.outcomes[0].outcome, "written", "{newer:?}");
    assert_eq!(
        b.bank()
            .sync_record(&id)
            .expect("read")
            .expect("row")
            .content,
        "newer peer text"
    );
}

#[test]
fn the_machine_id_is_created_once() {
    let dir = tempfile::tempdir().expect("dir");
    let first = machine_id(dir.path()).expect("id");
    assert!(valid_machine(&first), "{first}");
    assert_eq!(machine_id(dir.path()).expect("id"), first);
}

#[test]
fn the_secret_rule_matches_ferryx() {
    for text in [
        "OPENAI_API_KEY=abc",
        "\"token\": \"x\"",
        "Authorization: Bearer abcdefghij",
        "key sk-live",
        "-----BEGIN RSA PRIVATE KEY-----",
        "eyJhbGciOi",
    ] {
        assert!(looks_like_secret(text), "{text}");
    }
    for text in [
        "token-efficient answers",
        "rotate secrets quarterly",
        "task-based",
    ] {
        assert!(!looks_like_secret(text), "{text}");
    }
}
