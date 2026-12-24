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
    // The temporary folder of macOS is behind the link /var, and a memory bank refuses links in its path.
    #[cfg(unix)]
    let base = dir.path().canonicalize().expect("canonical");
    #[cfg(not(unix))]
    let base = dir.path();
    let ctx = SyncContext {
        root: base.join("memory"),
        data_dir: base.join("mnemopi"),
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
            &first_bank(&self.ctx.data_dir, &self.store),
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

fn first_bank(data_dir: &Path, store: &MemoryStore) -> PathBuf {
    let banks = banks_of(store).expect("banks");
    Banks::new(data_dir).db_path(&banks[0]).expect("bank path")
}

fn memories(m: &Machine) -> Vec<(String, String)> {
    let mut all: Vec<(String, String)> = m
        .bank()
        .sync_records()
        .expect("records")
        .into_iter()
        .map(|(id, record)| (id, record.content))
        .collect();
    all.sort();
    all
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
    let other_session =
        Store::open(&first_bank(&b.ctx.data_dir, &b.store), "another-session").expect("open");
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
fn one_identity_used_from_two_directories_syncs_both_banks_without_tombstones() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    assert_eq!(banks_of(&a.store), Ok(vec![ID.to_owned()]));
    let one = a._dir.path().join("work-one");
    let two = a._dir.path().join("work-two");
    let open = |cwd: &Path| {
        record_bank(&a.store, Scoping::PerProject, cwd).expect("record");
        Store::open(
            &Banks::new(&a.ctx.data_dir)
                .db_path(&bank_scope(Scoping::PerProject, cwd).bank)
                .expect("path"),
            crate::extension::AGENT_SESSION,
        )
        .expect("bank")
    };
    let first = open(&one)
        .remember("written from work-one", &RememberOptions::default())
        .expect("remember");
    let exported = a.export(None);
    assert!(keys(&exported.rows).contains(&first));

    let second = open(&two)
        .remember("written from work-two", &RememberOptions::default())
        .expect("remember");
    let next = a.export(Some(&exported.cursor));

    assert_eq!(keys(&next.rows), vec![second.clone()], "{:?}", next.rows);
    assert!(next.rows.iter().all(|row| !row.deleted));
    assert_eq!(banks_of(&a.store).expect("banks").len(), 2);
    // Removing a bank from disk is not a delete of its memories.
    std::fs::remove_dir_all(
        Banks::new(&a.ctx.data_dir)
            .db_path(&bank_scope(Scoping::PerProject, &one).bank)
            .expect("path")
            .parent()
            .expect("dir"),
    )
    .expect("remove bank");
    let after = a.export(Some(&next.cursor));
    assert!(
        after.rows.iter().all(|row| !row.deleted),
        "{:?}",
        after.rows
    );
    let unnamed = MemoryStore::new(&a.ctx.root, "...");
    assert!(banks_of(&unnamed).is_err());
}

#[test]
fn global_scoping_turns_recall_sync_off_and_says_so() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    record_bank(&a.store, Scoping::Global, a._dir.path()).expect("record");
    Store::open(
        &Banks::new(&a.ctx.data_dir)
            .db_path(DEFAULT_BANK)
            .expect("path"),
        crate::extension::AGENT_SESSION,
    )
    .expect("bank")
    .remember("a global memory", &RememberOptions::default())
    .expect("remember");

    let exported = a.export(None);

    assert!(exported.rows.iter().all(|row| row.kind == RowKind::File));
    let status = status_lines(&a.store).join("\n");
    assert!(
        status.contains("recall memories are not synced"),
        "{status}"
    );
}

#[test]
fn a_global_store_refuses_recall_rows_and_still_commits_the_files() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let b = machine("box-b");
    a.commit(&[("notes/n.md", Some("---\ndescription: n\n---\nn\n"))]);
    let id = a.retain("a project memory");
    record_bank(&b.store, Scoping::Global, b._dir.path()).expect("record");
    let exported = a.export(None);

    let applied = b.apply_export(&exported);

    assert_eq!(applied.status, "partial", "{applied:?}");
    assert_eq!(
        b.text("notes/n.md").as_deref(),
        Some("---\ndescription: n\n---\nn\n")
    );
    assert_eq!(applied.refused.len(), 1, "{applied:?}");
    assert_eq!(applied.refused[0].key, id);
    assert_eq!(applied.refused[0].reason, RECALL_OFF_GLOBAL);
    assert_eq!(applied.commits.len(), 1);
    let head = b.store.head();
    // Re-applying while global refuses the row again without committing or marking it seen.
    let again = b.apply_export(&exported);
    assert_eq!(again.status, "partial", "{again:?}");
    assert_eq!(again.applied, 0, "{again:?}");
    assert!(again.commits.is_empty(), "{again:?}");
    assert_eq!(b.store.head(), head);
    assert_eq!(again.refused.len(), 1, "{again:?}");
    assert_eq!(again.refused[0].key, id);
    assert_eq!(again.refused[0].reason, RECALL_OFF_GLOBAL);
    let state = read_state(&b.store).expect("read").expect("state");
    assert!(!state.recall.contains_key(&id), "{state:?}");
    let b_export = b.export(None);
    assert!(
        b_export.rows.iter().all(|row| row.key != id),
        "{b_export:?}"
    );

    record_bank(&b.store, Scoping::PerProject, b._dir.path()).expect("record");
    let status = status_lines(&b.store).join("\n");
    assert!(status.contains("written under global scoping"), "{status}");
    let switched = b.apply_export(&exported);
    assert_eq!(switched.status, "applied", "{switched:?}");
    assert_eq!(switched.applied, 1, "{switched:?}");
    assert!(switched.refused.is_empty(), "{switched:?}");
    assert!(switched.commits.is_empty(), "{switched:?}");
    let row = b.bank().sync_record(&id).expect("read").expect("row");
    assert_eq!(row.content, "a project memory");
    let settled = b.apply_export(&exported);
    assert_eq!(settled.status, "noop", "{settled:?}");
}

#[test]
fn identities_skips_an_invalid_identity_directory() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let invalid = MemoryStore::new(&a.ctx.root, "!!!");
    std::fs::create_dir_all(invalid.paths.repo.join(".git")).expect("mkdir");

    let listed = identities(&a.ctx, &Value::Null).expect("identities");

    let keys: Vec<&str> = listed
        .identities
        .iter()
        .map(|e| e.identity_key.as_str())
        .collect();
    assert_eq!(keys, vec![ID], "{listed:?}");
}

#[test]
fn a_memory_both_machines_edited_is_kept_in_both_versions_everywhere() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let b = machine("box-b");
    let id = a.retain("base text");
    let base = a.export(None);
    b.apply_export(&base);
    let b_base = b.export(None);
    assert!(
        a.bank()
            .update(&id, Some("edited on A"), None)
            .expect("update")
    );
    assert!(
        b.bank()
            .update(&id, Some("edited on B"), None)
            .expect("update")
    );

    let from_a = a.export(Some(&base.cursor));
    let from_b = b.export(Some(&b_base.cursor));
    let on_b = b.apply_export(&from_a);
    let on_a = a.apply_export(&from_b);
    for _ in 0..2 {
        let next_a = a.export(None);
        let next_b = b.export(None);
        b.apply_export(&next_a);
        a.apply_export(&next_b);
    }

    assert_eq!(on_a.outcomes[0].outcome, "kept-both", "{on_a:?}");
    assert_eq!(on_b.outcomes[0].outcome, "kept-both", "{on_b:?}");
    let left = memories(&a);
    assert_eq!(left, memories(&b));
    let texts: Vec<&str> = left.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(texts.len(), 2, "{left:?}");
    assert!(
        texts.contains(&"edited on A") && texts.contains(&"edited on B"),
        "{left:?}"
    );
}

#[test]
fn a_nonce_that_prefixes_a_committed_one_is_not_taken_as_committed() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    let guard = b.store.writer_lock("test").expect("lock");
    write_atomic(&b.store.paths.repo.join("notes/x.md"), b"x").expect("write");
    b.store
        .commit_paths(
            &["notes/x.md".to_owned()],
            "chore(sync): apply 1 rows from pc-c\n\nSync-Apply: abcd1",
        )
        .expect("commit");
    drop(guard);
    write_atomic(&b.store.paths.repo.join("notes/y.md"), b"y").expect("write");
    let journal = Journal {
        nonce: "abcd".into(),
        files: BTreeMap::from([("notes/y.md".to_owned(), (None, Some("y".to_owned())))]),
    };
    write_atomic(
        &journal_path(&b.store),
        serde_json::to_string(&journal).expect("json").as_bytes(),
    )
    .expect("journal");

    let applied = b.apply("[]");

    assert_eq!(applied.recovered, vec!["notes/y.md".to_owned()]);
    assert!(!b.store.paths.repo.join("notes/y.md").exists());
    assert_eq!(b.text("notes/x.md").as_deref(), Some("x"));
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

const PLAN: &str = "notes/plan.md";

fn note(body: &str) -> String {
    format!("---\ndescription: p\n---\n{body}\n")
}

/// Two machines that both hold `base` at [`PLAN`], each with its cursor.
fn pair(base: &str) -> ((Machine, String), (Machine, String)) {
    let a = machine("mac-a");
    let b = machine("box-b");
    a.commit(&[(PLAN, Some(&note(base)))]);
    let from_a = a.export(None);
    b.apply_export(&from_a);
    let from_b = b.export(None);
    ((a, from_a.cursor), (b, from_b.cursor))
}

fn send(from: &(Machine, String), to: &Machine) -> ApplyOutput {
    to.apply_export(&from.0.export(Some(&from.1)))
}

#[test]
fn a_revert_and_a_recreated_file_are_applied_again() {
    if !crate::engine::git_available() {
        return;
    }
    let (mut a, b) = pair("one");
    for step in [Some("two"), Some("one"), None, Some("one")] {
        let text = step.map(note);
        a.0.commit(&[(PLAN, text.as_deref())]);
        let exported = a.0.export(Some(&a.1));
        a.1.clone_from(&exported.cursor);
        let applied = b.0.apply_export(&exported);
        let outcome = &applied.outcomes[0];
        assert_eq!(b.0.text(PLAN), text, "{applied:?}");
        assert_eq!(outcome.holds_sha256, text.as_deref().map(sha256_hex));
        assert!(outcome.contains, "{applied:?}");
        // The same rows again change nothing.
        assert_eq!(b.0.apply_export(&exported).applied, 0);
        assert_eq!(b.0.text(PLAN), text);
    }
}

#[test]
fn a_replayed_row_says_what_the_store_really_holds() {
    if !crate::engine::git_available() {
        return;
    }
    let (a, b) = pair("one");
    let first = a.0.export(None);
    b.0.commit(&[(PLAN, Some(&note("two")))]);

    let replay = b.0.apply_export(&first);

    let outcome = replay.outcomes.iter().find(|row| row.key == PLAN);
    let outcome = outcome.expect("outcome");
    assert_eq!(outcome.outcome, "already-applied");
    assert_eq!(outcome.holds_sha256, Some(sha256_hex(&note("two"))));
}

#[test]
fn a_conflict_is_reported_as_not_contained_until_its_copy_is_removed() {
    if !crate::engine::git_available() {
        return;
    }
    let (a, b) = pair("base");
    a.0.commit(&[(PLAN, Some(&note("from a")))]);
    b.0.commit(&[(PLAN, Some(&note("from b")))]);

    let applied = send(&a, &b.0);

    let outcome = &applied.outcomes[0];
    assert_eq!(outcome.outcome, "conflict");
    assert!(!outcome.contains, "{applied:?}");
    assert_eq!(outcome.holds_sha256, Some(sha256_hex(&note("from b"))));
    let copy = outcome.conflict_path.clone().expect("copy");
    // An edit made without the other text does not claim it.
    b.0.commit(&[(PLAN, Some(&note("from b, again")))]);
    let edited = b.0.export(Some(&b.1));
    assert_eq!(keys(&edited.rows), [PLAN]);
    assert!(edited.rows[0].merged.is_empty());

    b.0.commit(&[(&copy, None)]);
    let settled = b.0.export(Some(&edited.cursor));

    assert_eq!(keys(&settled.rows), [PLAN]);
    // The owner's answer is a new event: a peer that saw this text before takes it.
    assert!(hlc_newer(&settled.rows[0].hlc, &edited.rows[0].hlc));
    let merged = &settled.rows[0].merged;
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].content_sha256, sha256_hex(&note("from a")));
    // A lost answer does not lose it.
    let again = b.0.export(None);
    let row = again.rows.iter().find(|row| row.key == PLAN).expect("row");
    assert_eq!(&row.merged, merged);
    assert_eq!(row.hlc, settled.rows[0].hlc);
}

/// The rows as the exchange hands them on: one that merged what `to` holds names it as its parent.
fn hand_on(rows: &[SyncRow], to: &Machine) -> String {
    let rows: Vec<SyncRow> = rows
        .iter()
        .cloned()
        .map(|mut row| {
            let holds = to.text(&row.key).as_deref().map(sha256_hex);
            if row
                .merged
                .iter()
                .any(|version| Some(&version.content_sha256) == holds.as_ref())
            {
                row.parent_sha256 = holds;
            }
            row
        })
        .collect();
    serde_json::to_string(&rows).expect("json")
}

fn copies(m: &Machine) -> Vec<String> {
    std::fs::read_dir(m.store.paths.repo.join("notes"))
        .expect("notes")
        .map(|entry| {
            let name = entry.expect("entry").file_name();
            name.to_string_lossy().into_owned()
        })
        .filter(|path| path.contains(".sync-conflict-"))
        .collect()
}

#[test]
fn keeping_the_own_file_ends_a_conflict_on_both_machines() {
    if !crate::engine::git_available() {
        return;
    }
    let (a, b) = pair("base");
    a.0.commit(&[(PLAN, Some(&note("from a")))]);
    b.0.commit(&[(PLAN, Some(&note("from b")))]);
    let from_a = a.0.export(Some(&a.1));
    let from_b = b.0.export(Some(&b.1));
    let copy = b.0.apply_export(&from_a).conflicts.remove(0);
    assert_eq!(a.0.apply_export(&from_b).conflicts.len(), 1);

    b.0.commit(&[(&copy, None)]);
    let settled = b.0.export(Some(&from_b.cursor));
    let input = hand_on(&settled.rows, &a.0);
    let applied = a.0.apply(&input);

    assert_eq!(applied.outcomes[0].outcome, "written", "{applied:?}");
    assert!(applied.outcomes[0].contains);
    assert_eq!(a.0.text(PLAN), Some(note("from b")));
    assert!(copies(&a.0).is_empty(), "{:?}", copies(&a.0));

    // The answer was lost and the row comes again.
    let head = a.0.store.head();
    let again = a.0.apply(&input);
    assert_eq!(again.outcomes[0].outcome, "already-applied");
    assert!(again.outcomes[0].contains);
    assert_eq!(a.0.store.head(), head);

    // Nothing moves any more, in either direction.
    assert!(a.0.export(Some(&from_a.cursor)).rows.is_empty());
    assert!(b.0.export(Some(&settled.cursor)).rows.is_empty());
}

#[test]
fn a_version_seen_before_replaces_the_text_it_names_as_its_parent() {
    if !crate::engine::git_available() {
        return;
    }
    let (a, b) = pair("base");
    a.0.commit(&[(PLAN, Some(&note("from a")))]);
    let from_a = a.0.export(Some(&a.1));
    // An edit that is not committed yet keeps the row out, then is dropped.
    let file = b.0.store.paths.repo.join(PLAN);
    write_atomic(&file, note("draft").as_bytes()).expect("write");
    assert!(!b.0.apply_export(&from_a).outcomes[0].contains);
    let kept_out = b.0.apply_export(&from_a);
    assert_eq!(kept_out.outcomes[0].outcome, "already-applied");
    write_atomic(&file, note("base").as_bytes()).expect("write");

    let applied = b.0.apply_export(&from_a);

    assert_eq!(b.0.text(PLAN), Some(note("from a")), "{applied:?}");
    assert!(applied.outcomes[0].contains);
    assert!(copies(&b.0).is_empty());
}

#[test]
fn dropping_an_open_edit_and_its_copy_is_exported_as_a_new_event() {
    if !crate::engine::git_available() {
        return;
    }
    let (a, b) = pair("base");
    a.0.commit(&[(PLAN, Some(&note("from a")))]);
    let file = b.0.store.paths.repo.join(PLAN);
    write_atomic(&file, note("draft").as_bytes()).expect("write");
    let copy = send(&a, &b.0).conflicts.remove(0);
    write_atomic(&file, note("base").as_bytes()).expect("write");
    b.0.commit(&[(&copy, None)]);

    let settled = b.0.export(Some(&b.1));
    a.0.apply(&hand_on(&settled.rows, &a.0));

    assert_eq!(keys(&settled.rows), [PLAN]);
    assert_eq!(a.0.text(PLAN), Some(note("base")));
    assert!(b.0.export(Some(&settled.cursor)).rows.is_empty());
}

#[test]
fn a_newer_version_replaces_the_copy_of_the_one_it_came_from() {
    if !crate::engine::git_available() {
        return;
    }
    let (mut a, b) = pair("base");
    a.0.commit(&[(PLAN, Some(&note("from a")))]);
    b.0.commit(&[(PLAN, Some(&note("from b")))]);
    let mut next = |text: &str| {
        a.0.commit(&[(PLAN, Some(&note(text)))]);
        let exported = a.0.export(Some(&a.1));
        a.1.clone_from(&exported.cursor);
        exported
    };
    let copy = b.0.apply_export(&next("from a")).conflicts.remove(0);

    let second = b.0.apply_export(&next("from a, again"));

    assert_eq!(second.conflicts, std::slice::from_ref(&copy));
    assert_eq!(copies(&b.0).len(), 1, "{:?}", copies(&b.0));
    assert_eq!(b.0.text(&copy), Some(note("from a, again")));

    // A copy the owner wrote in stays.
    b.0.commit(&[(&copy, Some(&note("from a, and mine")))]);
    let third = next("from a, a third time");
    let other = b.0.apply_export(&third).conflicts.remove(0);
    assert_ne!(other, copy);
    assert_eq!(b.0.text(&copy), Some(note("from a, and mine")));

    // The transport says that what is held here has replaced the other copy's version since.
    let mut held = b.0.export(None).rows;
    held.retain(|row| row.key == PLAN);
    held[0].merged.push(MergedVersion {
        content_sha256: third.rows[0].content_sha256.clone(),
        hlc: third.rows[0].hlc.clone(),
    });
    let cursor = b.0.export(None).cursor;
    let applied = b.0.apply(&serde_json::to_string(&held).expect("json"));
    assert_eq!(applied.applied, 1, "{applied:?}");
    assert_eq!(b.0.text(&other), None);
    assert_eq!(b.0.text(&copy), Some(note("from a, and mine")));
    assert!(b.0.export(Some(&cursor)).rows.is_empty(), "nothing to send");
}

/// Merges a branch that edits `files` into the store with `git`, as a reflection does, where the
/// user's git is set to convert line endings.
fn merge_edits(m: &Machine, files: &[(&str, &str)], git: &dyn Fn(&[&str])) {
    let repo = &m.store.paths.repo;
    let main = m
        .store
        .git_ok(repo, &["branch", "--show-current"])
        .expect("branch");
    m.store
        .git_ok(repo, &["checkout", "-q", "-b", "reflection"])
        .expect("checkout");
    let files: Vec<(&str, Option<&str>)> = files
        .iter()
        .map(|(path, text)| (*path, Some(*text)))
        .collect();
    m.commit(&files);
    m.store
        .git_ok(repo, &["checkout", "-q", main.trim()])
        .expect("checkout");
    m.store
        .git_ok(repo, &["config", "--local", "core.autocrlf", "true"])
        .expect("config");
    git(&["merge", "-q", "--no-ff", "-m", "reflection", "reflection"]);
}

const FACTS: &str = "notes/facts/f.md";

#[test]
fn a_checkout_with_other_line_endings_is_no_edit() {
    if !crate::engine::git_available() {
        return;
    }
    let (a, b) = pair("base");
    let repo = b.0.store.paths.repo.clone();
    let gone = "notes/gone.md";
    // By a git that does not carry mhc's settings, so the files on disk get CRLF.
    merge_edits(
        &b.0,
        &[
            (PLAN, &note("merged")),
            (FACTS, &note("- b")),
            (gone, &note("old")),
        ],
        &|args| {
            let done = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&repo)
                // Settings from the caller's environment would win over the repository's.
                .env_remove("GIT_CONFIG_COUNT")
                .status()
                .expect("git");
            assert!(done.success());
        },
    );
    let on_disk = |path: &str| std::fs::read_to_string(repo.join(path)).expect("read");
    assert!(on_disk(PLAN).contains("\r\n"));
    a.0.apply_export(&b.0.export(Some(&b.1)));
    for path in [PLAN, FACTS, gone] {
        let crlf = on_disk(path).replace("\r\n", "\n").replace('\n', "\r\n");
        std::fs::write(repo.join(path), crlf).expect("write");
    }

    a.0.commit(&[
        (PLAN, Some(&note("from a"))),
        (FACTS, Some(&note("- b\n- a"))),
        (gone, None),
    ]);
    let applied = send(&a, &b.0);

    assert!(applied.conflicts.is_empty(), "{applied:?}");
    assert_eq!(b.0.text(PLAN), Some(note("from a")));
    assert_eq!(b.0.text(FACTS), Some(note("- b\n- a")));
    assert_eq!(b.0.text(gone), None);
    assert!(!repo.join(gone).exists());
}

#[test]
fn a_merge_writes_the_stored_bytes_whatever_the_users_git_is_set_to() {
    if !crate::engine::git_available() {
        return;
    }
    let (_, b) = pair("base");
    let repo = b.0.store.paths.repo.clone();
    let windows = "---\r\ndescription: w\r\n---\r\nreally CRLF\r\n";
    merge_edits(
        &b.0,
        &[(PLAN, &note("merged")), ("notes/w.md", windows)],
        &|args| {
            b.0.store.git_ok(&repo, args).expect("merge");
        },
    );
    let on_disk = |path: &str| std::fs::read_to_string(repo.join(path)).expect("read");
    assert_eq!(on_disk(PLAN), note("merged"));

    let exported = b.0.export(Some(&b.1));

    let row = exported.rows.iter().find(|row| row.key == "notes/w.md");
    assert_eq!(row.expect("row").content, windows);
    assert_eq!(on_disk("notes/w.md"), windows);
    // The next session pins the setting for other gits as well.
    b.0.store.open().expect("open");
    let set =
        b.0.store
            .git_ok(&repo, &["config", "--local", "core.autocrlf"])
            .expect("config");
    assert_eq!(set.trim(), "false");
}

#[test]
fn a_text_on_disk_counts_as_synced_only_once_it_is_committed() {
    if !crate::engine::git_available() {
        return;
    }
    let (a, b) = pair("base");
    a.0.commit(&[(PLAN, Some(&note("from a")))]);
    // An apply that could be neither committed nor undone left the text.
    let file = b.0.store.paths.repo.join(PLAN);
    write_atomic(&file, note("from a").as_bytes()).expect("write");

    let applied = send(&a, &b.0);

    assert!(applied.outcomes[0].contains);
    assert_eq!(b.0.text(PLAN), Some(note("from a")));
    assert!(b.0.export(Some(&b.1)).rows.is_empty());
}

#[test]
fn a_path_that_cannot_be_written_is_refused_alone() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    // A file where the row needs a directory.
    write_atomic(&b.store.paths.repo.join("notes/taken"), b"x").expect("write");
    let rows = ["notes/taken/x.md", "notes/fine.md"]
        .map(|key| file_row(key, Some(&note("x")), None, "mac-a", 1000));

    let applied = b.apply(&Value::Array(rows.to_vec()).to_string());

    assert_eq!(applied.refused.len(), 1, "{applied:?}");
    assert_eq!(applied.refused[0].key, "notes/taken/x.md");
    assert!(!applied.refused[0].permanent);
    assert_eq!(applied.applied, 1);
    assert_eq!(b.text("notes/fine.md"), Some(note("x")));
}

#[test]
fn dropping_a_draft_in_a_seed_file_deletes_nothing() {
    if !crate::engine::git_available() {
        return;
    }
    const HUMAN: &str = "system/human.md";
    let b = machine("box-b");
    let seed = b.text(HUMAN).expect("seed");
    let file = b.store.paths.repo.join(HUMAN);
    std::fs::write(&file, format!("{seed}draft\n")).expect("write");
    let row = file_row(HUMAN, Some(&note("the owner")), None, "mac-a", 1000);
    let copy = b
        .apply(&Value::Array(vec![row]).to_string())
        .conflicts
        .remove(0);
    std::fs::write(&file, &seed).expect("write");
    b.commit(&[(&copy, None)]);

    let exported = b.export(None);
    assert!(!keys(&exported.rows).contains(&HUMAN.to_owned()));
    assert!(b.export(Some(&exported.cursor)).rows.is_empty());
}

#[test]
fn deleting_one_side_leaves_the_other_on_three_machines() {
    if !crate::engine::git_available() {
        return;
    }
    let (a, b) = pair("base");
    let c = machine("pc-c");
    c.apply_export(&a.0.export(None));
    a.0.commit(&[(PLAN, Some(&note("from a")))]);
    b.0.commit(&[(PLAN, Some(&note("from b")))]);
    let from_a = a.0.export(Some(&a.1));
    let from_b = b.0.export(Some(&b.1));
    a.0.apply_export(&from_b);
    b.0.apply_export(&from_a);
    c.apply_export(&from_a);
    c.apply_export(&from_b);

    a.0.commit(&[(PLAN, None)]);
    let deleted = a.0.export(Some(&from_a.cursor));
    for machine in [&b.0, &c] {
        machine.apply_export(&deleted);
    }
    for machine in [&a.0, &b.0, &c] {
        machine.apply_export(&from_b);
    }

    for machine in [&a.0, &b.0, &c] {
        assert_eq!(machine.text(PLAN), Some(note("from b")));
    }
    assert!(copies(&a.0).is_empty());
    assert!(copies(&c).is_empty());
}

/// Rows whose paths together are longer than a Windows command line.
fn many_rows() -> Vec<Value> {
    (0..300)
        .map(|n| {
            let key = format!("notes/{}/{n}.md", "long-directory-name-".repeat(6));
            file_row(&key, Some(&note(&n.to_string())), None, "mac-a", 1000)
        })
        .collect()
}

#[test]
fn a_batch_with_more_paths_than_a_command_line_holds_is_applied() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    let rows = many_rows();
    let paths: usize = rows
        .iter()
        .map(|row| row["key"].as_str().expect("key").len() + 1)
        .sum();
    assert!(paths > 32_767, "{paths}");

    let applied = b.apply(&Value::Array(rows).to_string());

    assert_eq!(applied.applied, 300);
    assert_eq!(applied.commits.len(), 1);
    assert!(
        b.store
            .status_in(&b.store.paths.repo, &[])
            .expect("status")
            .is_empty()
    );
}

#[test]
fn a_large_batch_that_did_not_commit_is_undone_by_the_next_call() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    let rows = Value::Array(many_rows()).to_string();
    let lock = b.store.paths.repo.join(".git/index.lock");
    std::fs::write(&lock, "").expect("lock");
    let (_, parsed) = parse_input(&rows).expect("parse");
    apply(&b.ctx, ID, parsed).expect_err("the index is locked");
    std::fs::remove_file(&lock).expect("unlock");
    assert!(!journal_path(&b.store).exists());

    let exported = b.export(None);

    assert!(exported.rows.is_empty(), "{:?}", keys(&exported.rows));
    assert_eq!(b.apply(&rows).applied, 300);
}

#[test]
fn an_undo_that_fails_does_not_block_the_store() {
    if !crate::engine::git_available() {
        return;
    }
    let (_, b) = pair("base");
    // The file an apply wrote is a directory by now: nothing here can be put back.
    let journal = Journal {
        nonce: "n1".into(),
        files: BTreeMap::from([("notes/new.md".to_owned(), (None, None))]),
    };
    std::fs::create_dir_all(b.0.store.paths.repo.join("notes/new.md")).expect("mkdir");
    write_atomic(
        &journal_path(&b.0.store),
        serde_json::to_string(&journal).expect("json").as_bytes(),
    )
    .expect("journal");
    b.0.commit(&[(PLAN, Some(&note("from b")))]);
    let lock = b.0.store.paths.repo.join(".git/index.lock");
    std::fs::write(&lock, "").expect("lock");

    let exported = b.0.export(Some(&b.1));

    assert_eq!(keys(&exported.rows), [PLAN]);
    assert!(!journal_path(&b.0.store).exists());
}

#[test]
fn a_path_with_pattern_characters_means_itself_and_other_staged_files_stay() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    let repo = &b.store.paths.repo;
    write_atomic(&repo.join("notes/a.md"), b"mine").expect("write");
    write_atomic(&repo.join("notes/staged.md"), b"staged").expect("write");
    b.store
        .git_ok(repo, &["add", "notes/staged.md"])
        .expect("stage");
    let row = file_row("notes/[a].md", Some(&note("x")), None, "mac-a", 1000);

    let applied = b.apply(&Value::Array(vec![row]).to_string());

    assert_eq!(applied.applied, 1, "{applied:?}");
    assert_eq!(b.text("notes/[a].md"), Some(note("x")));
    assert_eq!(b.text("notes/a.md"), None);
    assert_eq!(b.text("notes/staged.md"), None);
    let staged = b
        .store
        .git_ok(repo, &["diff", "--cached", "--name-only"])
        .expect("diff");
    assert_eq!(staged.trim(), "notes/staged.md");
}

#[test]
fn a_version_kept_beside_returns_when_the_local_file_is_deleted() {
    if !crate::engine::git_available() {
        return;
    }
    let (a, b) = pair("base");
    a.0.commit(&[(PLAN, Some(&note("from a")))]);
    b.0.commit(&[(PLAN, Some(&note("from b")))]);
    let from_a = a.0.export(Some(&a.1));
    b.0.apply_export(&from_a);
    b.0.commit(&[(PLAN, None)]);
    b.0.export(Some(&b.1));

    let applied = b.0.apply_export(&from_a);

    assert_eq!(b.0.text(PLAN), Some(note("from a")), "{applied:?}");
    assert!(applied.outcomes[0].contains);
}

#[test]
fn a_tombstone_of_another_version_is_not_contained() {
    if !crate::engine::git_available() {
        return;
    }
    let (a, b) = pair("base");
    a.0.commit(&[(PLAN, None)]);
    b.0.commit(&[(PLAN, Some(&note("from b")))]);

    let applied = send(&a, &b.0);

    assert_eq!(applied.outcomes[0].outcome, "kept-local");
    assert!(!applied.outcomes[0].contains);
    assert_eq!(b.0.text(PLAN), Some(note("from b")));
}

#[test]
fn seed_files_are_not_exported_and_never_make_a_conflict() {
    if !crate::engine::git_available() {
        return;
    }
    const HUMAN: &str = "system/human.md";
    let a = machine("mac-a");
    let b = machine("box-b");
    let seed = b.text(HUMAN).expect("seeded");
    assert!(!keys(&b.export(None).rows).contains(&HUMAN.to_owned()));
    a.commit(&[(HUMAN, Some(&note("the owner")))]);
    let from_a = a.export(None);
    assert_eq!(keys(&from_a.rows), [HUMAN]);
    b.apply_export(&from_a);
    assert_eq!(b.text(HUMAN), Some(note("the owner")));

    // The seed of a machine from before this rule.
    let old = file_row(HUMAN, Some(&seed), None, "pc-c", 9_000_000_000_000);
    let applied = a.apply(&serde_json::json!([old]).to_string());
    assert!(applied.conflicts.is_empty(), "{applied:?}");
    assert!(applied.outcomes[0].contains, "{applied:?}");
    assert_eq!(a.text(HUMAN), Some(note("the owner")));
}

#[test]
fn an_adopted_file_names_every_store_it_came_from() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let commit_in = |identity: &str, path: &str| {
        let store = MemoryStore::new(&a.ctx.root, identity);
        store.open().expect("open");
        let _guard = store.writer_lock("test").expect("lock");
        write_atomic(&store.paths.repo.join(path), note(identity).as_bytes()).expect("write");
        store
            .commit_paths(&[path.to_owned()], "test: content")
            .expect("commit");
    };
    commit_in("first", "notes/first.md");
    commit_in("second", PLAN);
    let second = MemoryStore::new(&a.ctx.root, "second");
    a.commit(&[
        (PLAN, Some(&note("own"))),
        ("notes/own.md", Some(&note("own"))),
    ]);
    crate::adoption::adopt(&a.ctx.root, &second, &["first".into()], "20261222", "m")
        .expect("adopt");
    crate::adoption::adopt(&a.ctx.root, &a.store, &["second".into()], "20261222", "m")
        .expect("adopt");
    // The ledger is not what the answer rests on.
    std::fs::remove_file(crate::adoption::ledger_path(&a.store)).expect("ledger");

    let exported = a.export(None);

    let origins = |key: &str| {
        let row = exported.rows.iter().find(|row| row.key == key);
        row.expect("row").shared_with.clone()
    };
    assert_eq!(origins("notes/first.md"), ["first", "second"]);
    assert_eq!(
        origins(PLAN),
        ["second"],
        "only a conflict copy was written"
    );
    assert!(origins("notes/own.md").is_empty());
}

#[test]
fn a_memory_in_a_bank_two_identities_write_names_the_other() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let other = MemoryStore::new(&a.ctx.root, "other-5678abcd");
    other.open().expect("open");
    let shared = a._dir.path().join("work");
    record_bank(&other, Scoping::PerProject, &shared).expect("record");
    record_bank(&a.store, Scoping::PerProject, &shared).expect("record");
    let id = a.retain("in the shared bank");

    let exported = a.export(None);

    let row = exported.rows.iter().find(|row| row.key == id);
    assert_eq!(row.expect("row").shared_with, ["other-5678abcd"]);
}

#[test]
fn identities_name_the_contract_and_the_stores_they_leave_out() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let broken = MemoryStore::new(&a.ctx.root, "broken");
    std::fs::create_dir_all(broken.paths.repo.join(".git")).expect("mkdir");
    // A repository nobody ever committed to holds no memory; one whose commit is lost does.
    let unborn = MemoryStore::new(&a.ctx.root, "unborn");
    std::fs::create_dir_all(&unborn.paths.repo).expect("mkdir");
    unborn
        .git_ok(&unborn.paths.repo, &["init", "-q"])
        .expect("init");
    let lost = MemoryStore::new(&a.ctx.root, "lost");
    lost.open().expect("open");
    let head = std::fs::read_to_string(lost.paths.repo.join(".git/HEAD")).expect("head");
    let branch = head.trim().strip_prefix("ref: ").expect("branch");
    std::fs::remove_file(lost.paths.repo.join(".git").join(branch)).expect("remove");

    let listed = identities(&a.ctx, &Value::Null).expect("identities");

    assert_eq!(listed.sync_contract, 2);
    assert_eq!(listed.identities.len(), 1);
    let left_out: Vec<&str> = listed
        .skipped
        .iter()
        .map(|store| store.identity_key.as_str())
        .collect();
    assert_eq!(left_out, ["broken", "lost"]);
    assert_eq!(listed.empty, 1);
}

#[test]
fn the_seen_list_of_an_earlier_build_is_read() {
    let state: SyncState =
        serde_json::from_str(r#"{"seen": ["file\tnotes/a.md\tabc\tfalse"]}"#).expect("state");
    assert_eq!(
        state.seen.get("file\tnotes/a.md\tabc\tfalse"),
        Some(&String::new())
    );
}

/// `mhc memory import` copies the files of every store into one bank.
#[test]
fn a_memory_imported_from_another_store_is_not_exported() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let import = |path: &str, content: &str| {
        a.bank()
            .remember(
                content,
                &RememberOptions {
                    source: "import".into(),
                    scope: "global".into(),
                    metadata: Some(serde_json::json!({"legacy_path": path})),
                    ..Default::default()
                },
            )
            .expect("remember")
    };
    let own = import(&format!("{ID}/notes/a.md"), "from its own file");
    let other = import("other-5678abcd/notes/b.md", "from another store");

    let exported = a.export(None);

    assert!(keys(&exported.rows).contains(&own));
    assert!(!keys(&exported.rows).contains(&other));
    let skipped: Vec<_> = exported.skipped.iter().map(|row| &row.key).collect();
    assert_eq!(skipped, [&other]);
}

/// "가" and a line end as Windows Notepad saves them in UTF-16.
const UTF16: &[u8] = b"\xff\xfe\x00\xac\x0a\x00";

/// `path` without read permission. `false` when that does not stop this user (root).
#[cfg(unix)]
fn make_unreadable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    std::fs::read(path).is_err()
}

#[cfg(unix)]
fn bytes_of(path: &Path) -> Vec<u8> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    std::fs::read(path).expect("read")
}

#[test]
fn an_uncommitted_note_that_is_not_utf8_is_kept_and_the_peers_goes_beside_it() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    let repo = &b.store.paths.repo;
    write_atomic(&repo.join("notes/x.md"), UTF16).expect("write");
    let rows = ["notes/x.md", "notes/fine.md"]
        .map(|key| file_row(key, Some(&note("peer")), None, "mac-a", 1000));

    let applied = b.apply(&Value::Array(rows.to_vec()).to_string());

    assert_eq!(std::fs::read(repo.join("notes/x.md")).expect("note"), UTF16);
    assert_eq!(applied.conflicts.len(), 1, "{applied:?}");
    assert_eq!(b.text(&applied.conflicts[0]), Some(note("peer")));
    assert_eq!(applied.outcomes[0].outcome, "conflict");
    assert!(!applied.outcomes[0].contains);
    assert_eq!(b.text("notes/fine.md"), Some(note("peer")));
}

#[cfg(unix)]
#[test]
fn a_note_that_cannot_be_read_is_refused_alone() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    let kept = b.store.paths.repo.join("notes/x.md");
    write_atomic(&kept, b"mine\n").expect("write");
    if !make_unreadable(&kept) {
        return;
    }
    let rows = ["notes/x.md", "notes/fine.md"]
        .map(|key| file_row(key, Some(&note("peer")), None, "mac-a", 1000));

    let applied = b.apply(&Value::Array(rows.to_vec()).to_string());

    assert_eq!(bytes_of(&kept), b"mine\n");
    assert_eq!(applied.refused.len(), 1, "{applied:?}");
    assert_eq!(applied.refused[0].key, "notes/x.md");
    assert!(!applied.refused[0].permanent);
    assert_eq!(b.text("notes/fine.md"), Some(note("peer")));
}

#[test]
fn an_undone_removal_keeps_a_file_written_since_that_is_not_utf8() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    b.commit(&[("notes/x.md", Some(&note("old")))]);
    let target = b.store.paths.repo.join("notes/x.md");
    write_atomic(&target, UTF16).expect("write");
    let journal = Journal {
        nonce: "n1".into(),
        files: BTreeMap::from([("notes/x.md".to_owned(), (Some(note("old")), None))]),
    };
    write_atomic(
        &journal_path(&b.store),
        serde_json::to_string(&journal).expect("json").as_bytes(),
    )
    .expect("journal");

    b.export(None);

    assert_eq!(std::fs::read(&target).expect("note"), UTF16);
}

#[cfg(unix)]
#[test]
fn sync_records_that_cannot_be_read_are_not_replaced() {
    if !crate::engine::git_available() {
        return;
    }
    let b = machine("box-b");
    let row = file_row("notes/x.md", Some(&note("peer")), None, "mac-a", 1000);
    let input = Value::Array(vec![row]).to_string();
    for path in [
        state_path(&b.store),
        journal_path(&b.store),
        bank_record_path(&b.store),
    ] {
        write_atomic(&path, b"{\"kept\":1}").expect("write");
        if !make_unreadable(&path) {
            return;
        }
        if path == bank_record_path(&b.store) {
            record_bank(&b.store, Scoping::Global, b._dir.path()).expect_err("bank record");
        } else {
            let (_, rows) = parse_input(&input).expect("parse");
            apply(&b.ctx, ID, rows).expect_err("apply");
            export(&b.ctx, ID, None).expect_err("export");
        }
        assert_eq!(bytes_of(&path), b"{\"kept\":1}", "{}", path.display());
        std::fs::remove_file(&path).expect("remove");
    }
    assert_eq!(b.text("notes/x.md"), None);
}

#[test]
fn a_committed_note_that_is_not_utf8_is_never_sent() {
    if !crate::engine::git_available() {
        return;
    }
    let a = machine("mac-a");
    let cp949 = b"\xb0\xa1\xb3\xaa\n";
    let paths = ["notes/cp949.md", "notes/utf16.md"];
    {
        let _guard = a.store.writer_lock("test").expect("lock");
        for (path, bytes) in paths.into_iter().zip([cp949.as_slice(), UTF16]) {
            write_atomic(&a.store.paths.repo.join(path), bytes).expect("write");
        }
        a.store
            .commit_paths(&paths.map(str::to_owned), "test: other encodings")
            .expect("commit");
    }
    a.commit(&[("notes/fine.md", Some(&note("fine")))]);

    let exported = a.export(None);

    assert_eq!(keys(&exported.rows), ["notes/fine.md"]);
    for path in paths {
        let refusal = exported.skipped.iter().find(|refusal| refusal.key == path);
        let reason = &refusal.expect("a notice").reason;
        assert!(reason.contains("save the file as UTF-8"), "{reason}");
    }
}
