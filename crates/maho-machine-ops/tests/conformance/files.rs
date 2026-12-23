use super::harness::{Fixture, INSIDE_TEXT, READ_LIMIT, SECRET_TEXT, write_oversized_file};
use maho_machine_ops::files::local_files::LocalFileOps;
#[cfg(unix)]
use maho_machine_ops::with_device_identity_directory;
use maho_machine_ops::{
    EditRequest, EntryType, FileOps, GlobRequest, GrepRequest, ListRequest, MachineOpError,
    OpContext, OpErrorCode, PolicyDecision, PolicyHooks, ReadRequest, StatRequest, WriteRequest,
    op_error_code,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

fn assert_code(err: MachineOpError, expected: OpErrorCode) {
    assert_eq!(
        op_error_code(&err),
        expected,
        "expected {expected}, got {err}"
    );
}

#[tokio::test]
async fn files_read_inside_root() {
    let f = Fixture::create(true).await;
    let res = f
        .ops
        .files()
        .read(
            ReadRequest {
                path: "inside.txt".to_owned(),
                offset: None,
                limit_bytes: None,
            },
            &f.ctx(),
        )
        .await
        .expect("read inside");
    assert_eq!(String::from_utf8_lossy(&res.bytes), INSIDE_TEXT);
    assert_eq!(res.size, INSIDE_TEXT.len() as u64);
}

#[tokio::test]
async fn files_read_outside_root_denied() {
    let f = Fixture::create(true).await;
    let err = f
        .ops
        .files()
        .read(
            ReadRequest {
                path: f.outside.join("secret.txt").to_string_lossy().into_owned(),
                offset: None,
                limit_bytes: None,
            },
            &f.ctx(),
        )
        .await
        .expect_err("outside denied");
    assert_code(err, OpErrorCode::PolicyDenied);
}

#[tokio::test]
async fn files_read_escape_symlink_denied() {
    let f = Fixture::create(true).await;
    if !f.escape_link_or_skip("files_read_escape_symlink_denied") {
        return;
    }
    let err = f
        .ops
        .files()
        .read(
            ReadRequest {
                path: "escape/secret.txt".to_owned(),
                offset: None,
                limit_bytes: None,
            },
            &f.ctx(),
        )
        .await
        .expect_err("symlink escape denied");
    assert_code(err, OpErrorCode::PolicyDenied);
}

#[tokio::test]
async fn canonicalize_obeys_machine_scope() {
    let f = Fixture::create(true).await;
    if !f.escape_link_or_skip("canonicalize_obeys_machine_scope") {
        return;
    }
    let error = f
        .ops
        .files()
        .canonicalize(std::path::Path::new("escape/secret.txt"), &f.ctx())
        .await
        .expect_err("canonicalization cannot bypass the scope");
    assert_code(error, OpErrorCode::PolicyDenied);
}

#[tokio::test]
async fn files_read_missing_not_found() {
    let f = Fixture::create(true).await;
    let err = f
        .ops
        .files()
        .read(
            ReadRequest {
                path: "missing.txt".to_owned(),
                offset: None,
                limit_bytes: None,
            },
            &f.ctx(),
        )
        .await
        .expect_err("missing");
    assert_code(err, OpErrorCode::NotFound);
}

#[tokio::test]
async fn files_read_above_limit_exceeded() {
    let f = Fixture::create(true).await;
    write_oversized_file(&f.root.join("big.bin")).await;
    let err = f
        .ops
        .files()
        .read(
            ReadRequest {
                path: "big.bin".to_owned(),
                offset: None,
                limit_bytes: None,
            },
            &f.ctx(),
        )
        .await
        .expect_err("limit exceeded");
    assert_code(err, OpErrorCode::LimitExceeded);
}

#[tokio::test]
async fn files_write_inside_and_denials_and_ranges() {
    let f = Fixture::create(true).await;
    let res = f
        .ops
        .files()
        .write(
            WriteRequest {
                path: "new.txt".to_owned(),
                bytes: b"written".to_vec(),
                create_parent_dirs: false,
                offset: None,
                total: None,
            },
            &f.ctx(),
        )
        .await
        .expect("write inside");
    assert_eq!(res.written_bytes, 7);
    assert_eq!(
        tokio::fs::read_to_string(f.root.join("new.txt"))
            .await
            .expect("read back"),
        "written"
    );

    let err = f
        .ops
        .files()
        .write(
            WriteRequest {
                path: f.outside.join("secret.txt").to_string_lossy().into_owned(),
                bytes: b"x".to_vec(),
                create_parent_dirs: false,
                offset: None,
                total: None,
            },
            &f.ctx(),
        )
        .await
        .expect_err("outside denied");
    assert_code(err, OpErrorCode::PolicyDenied);
    assert_eq!(
        tokio::fs::read_to_string(f.outside.join("secret.txt"))
            .await
            .expect("secret untouched"),
        SECRET_TEXT
    );

    if f.escape_link_or_skip("files_write through root/escape") {
        let err = f
            .ops
            .files()
            .write(
                WriteRequest {
                    path: "escape/planted.txt".to_owned(),
                    bytes: b"x".to_vec(),
                    create_parent_dirs: false,
                    offset: None,
                    total: None,
                },
                &f.ctx(),
            )
            .await
            .expect_err("escape denied");
        assert_code(err, OpErrorCode::PolicyDenied);
        assert!(!f.outside.join("planted.txt").exists());
    }

    let err = f
        .ops
        .files()
        .write(
            WriteRequest {
                path: "nope/x.txt".to_owned(),
                bytes: b"x".to_vec(),
                create_parent_dirs: false,
                offset: None,
                total: None,
            },
            &f.ctx(),
        )
        .await
        .expect_err("missing parent");
    assert_code(err, OpErrorCode::NotFound);

    f.ops
        .files()
        .write(
            WriteRequest {
                path: "nope/x.txt".to_owned(),
                bytes: b"x".to_vec(),
                create_parent_dirs: true,
                offset: None,
                total: None,
            },
            &f.ctx(),
        )
        .await
        .expect("createParentDirs");
    assert_eq!(
        tokio::fs::read_to_string(f.root.join("nope/x.txt"))
            .await
            .expect("read nope/x.txt"),
        "x"
    );

    // Oversized write + out-of-order range assembly.
    let big = vec![b'b'; READ_LIMIT + 1];
    f.ops
        .files()
        .write(
            WriteRequest {
                path: "big.bin".to_owned(),
                bytes: big,
                create_parent_dirs: false,
                offset: None,
                total: None,
            },
            &f.ctx(),
        )
        .await
        .expect("write big.bin");
    assert_eq!(
        tokio::fs::metadata(f.root.join("big.bin"))
            .await
            .expect("stat big.bin")
            .len(),
        (READ_LIMIT + 1) as u64
    );

    f.ops
        .files()
        .write(
            WriteRequest {
                path: "ranged.txt".to_owned(),
                bytes: b"world".to_vec(),
                create_parent_dirs: false,
                offset: Some(6),
                total: Some(11),
            },
            &f.ctx(),
        )
        .await
        .expect("range 2");
    f.ops
        .files()
        .write(
            WriteRequest {
                path: "ranged.txt".to_owned(),
                bytes: b"hello ".to_vec(),
                create_parent_dirs: false,
                offset: Some(0),
                total: Some(11),
            },
            &f.ctx(),
        )
        .await
        .expect("range 1");
    assert_eq!(
        tokio::fs::read_to_string(f.root.join("ranged.txt"))
            .await
            .expect("read ranged"),
        "hello world"
    );
}

#[tokio::test]
async fn files_edit_cases() {
    let f = Fixture::create(true).await;
    let res = f
        .ops
        .files()
        .edit(
            EditRequest {
                path: "inside.txt".to_owned(),
                exact: "l".to_owned(),
                replacement: "L".to_owned(),
            },
            &f.ctx(),
        )
        .await
        .expect("edit inside");
    assert_eq!(res.replacements, INSIDE_TEXT.matches('l').count());
    assert_eq!(res.content, INSIDE_TEXT.replace('l', "L"));

    let err = f
        .ops
        .files()
        .edit(
            EditRequest {
                path: f.outside.join("secret.txt").to_string_lossy().into_owned(),
                exact: "secret".to_owned(),
                replacement: "x".to_owned(),
            },
            &f.ctx(),
        )
        .await
        .expect_err("outside denied");
    assert_code(err, OpErrorCode::PolicyDenied);

    if f.escape_link_or_skip("files_edit through root/escape") {
        let err = f
            .ops
            .files()
            .edit(
                EditRequest {
                    path: "escape/secret.txt".to_owned(),
                    exact: "secret".to_owned(),
                    replacement: "x".to_owned(),
                },
                &f.ctx(),
            )
            .await
            .expect_err("escape denied");
        assert_code(err, OpErrorCode::PolicyDenied);
    }

    let err = f
        .ops
        .files()
        .edit(
            EditRequest {
                path: "missing.txt".to_owned(),
                exact: "a".to_owned(),
                replacement: "b".to_owned(),
            },
            &f.ctx(),
        )
        .await
        .expect_err("missing");
    assert_code(err, OpErrorCode::NotFound);

    let err = f
        .ops
        .files()
        .edit(
            EditRequest {
                path: "inside.txt".to_owned(),
                exact: "".to_owned(),
                replacement: "x".to_owned(),
            },
            &f.ctx(),
        )
        .await
        .expect_err("empty exact");
    assert_code(err, OpErrorCode::InvalidPattern);

    let err = f
        .ops
        .files()
        .edit(
            EditRequest {
                path: "inside.txt".to_owned(),
                exact: "absent".to_owned(),
                replacement: "x".to_owned(),
            },
            &f.ctx(),
        )
        .await
        .expect_err("absent exact");
    assert_code(err, OpErrorCode::NotFound);
}

#[tokio::test]
async fn files_glob_cases() {
    let f = Fixture::create(true).await;
    let res = f
        .ops
        .files()
        .glob(
            GlobRequest {
                pattern: "*.ts".to_owned(),
                cwd: Some("dir".to_owned()),
                limit: None,
            },
            &f.ctx(),
        )
        .await
        .expect("glob inside dir");
    assert_eq!(res.entries.len(), 1);
    assert_eq!(res.entries[0].path, f.root.join("dir/a.ts"));

    let res_abs = f
        .ops
        .files()
        .glob(
            GlobRequest {
                pattern: f.root.join("dir/*.ts").to_string_lossy().into_owned(),
                cwd: None,
                limit: None,
            },
            &f.ctx(),
        )
        .await
        .expect("glob absolute inside root");
    assert_eq!(res_abs.entries[0].path, f.root.join("dir/a.ts"));

    let res_rel = f
        .ops
        .files()
        .glob(
            GlobRequest {
                pattern: "../dir/*.ts".to_owned(),
                cwd: Some("dir".to_owned()),
                limit: None,
            },
            &f.ctx(),
        )
        .await
        .expect("glob .. staying inside root");
    assert_eq!(res_rel.entries[0].path, f.root.join("dir/a.ts"));

    let err = f
        .ops
        .files()
        .glob(
            GlobRequest {
                pattern: f.outside.join("*").to_string_lossy().into_owned(),
                cwd: None,
                limit: None,
            },
            &f.ctx(),
        )
        .await
        .expect_err("outside glob");
    assert_code(err, OpErrorCode::PolicyDenied);

    let err = f
        .ops
        .files()
        .glob(
            GlobRequest {
                pattern: "../*".to_owned(),
                cwd: None,
                limit: None,
            },
            &f.ctx(),
        )
        .await
        .expect_err("dotdot escaping root");
    assert_code(err, OpErrorCode::PolicyDenied);

    let err = f
        .ops
        .files()
        .glob(
            GlobRequest {
                pattern: "dir/*/../a.ts".to_owned(),
                cwd: None,
                limit: None,
            },
            &f.ctx(),
        )
        .await
        .expect_err("dotdot after wildcard");
    assert_code(err, OpErrorCode::PolicyDenied);

    if f.escape_link_or_skip("files_glob through root/escape") {
        let err = f
            .ops
            .files()
            .glob(
                GlobRequest {
                    pattern: f.root.join("escape/*").to_string_lossy().into_owned(),
                    cwd: None,
                    limit: None,
                },
                &f.ctx(),
            )
            .await
            .expect_err("glob through escape");
        assert_code(err, OpErrorCode::PolicyDenied);
    }

    let err = f
        .ops
        .files()
        .glob(
            GlobRequest {
                pattern: "*".to_owned(),
                cwd: Some("missing-dir".to_owned()),
                limit: None,
            },
            &f.ctx(),
        )
        .await
        .expect_err("missing dir");
    assert_code(err, OpErrorCode::NotFound);
}

/// `fd` from `PATH` and the walk used without one give the same answer for a pattern with a separator, and both report
/// one they cannot parse. On Windows `\` separates as `/` does.
#[tokio::test]
async fn files_glob_matches_patterns_with_separators() {
    let f = Fixture::create(false).await;
    for file in [
        "tree/src/top.rs",
        "tree/src/deep/inner/low.rs",
        "tree/src/deep/note.txt",
        "tree/lib/other.rs",
    ] {
        let path = f.root.join(file);
        tokio::fs::create_dir_all(path.parent().expect("parent"))
            .await
            .expect("mkdir");
        tokio::fs::write(path, "").await.expect("write fixture");
    }
    let (top, low, other) = ("src/top.rs", "src/deep/inner/low.rs", "lib/other.rs");
    let mut cases = vec![
        ("src/**/*.rs", vec![low, top]),
        ("src/*.rs", vec![top]),
        ("**/*.rs", vec![other, low, top]),
        ("**/inner/*.rs", vec![low]),
    ];
    if cfg!(windows) {
        cases.extend([
            (r"src\**\*.rs", vec![low, top]),
            (r"src\*.rs", vec![top]),
            (r"**\inner\*.rs", vec![low]),
        ]);
    }

    let tree = f.root.join("tree");
    let ctx = f.ctx();
    let glob = |pattern: &str| GlobRequest {
        pattern: pattern.to_owned(),
        cwd: Some("tree".to_owned()),
        limit: None,
    };
    let walking = LocalFileOps::new_walking();
    for (search, files) in [("fd", f.ops.files()), ("walk", &walking as &dyn FileOps)] {
        for (pattern, expected) in &cases {
            let found = files.glob(glob(pattern), &ctx).await.expect("glob");
            let mut paths: Vec<_> = found.entries.into_iter().map(|e| e.path).collect();
            paths.sort();
            let expected: Vec<_> = expected.iter().map(|path| tree.join(path)).collect();
            assert_eq!(paths, expected, "{search}: {pattern}");
        }
        files
            .glob(glob("src/{a"), &ctx)
            .await
            .expect_err("an unclosed alternation is an error, not an empty result");
    }
}

#[tokio::test]
async fn files_grep_stat_list_cases() {
    let f = Fixture::create(true).await;
    let escape = f.escape_link_or_skip("files_grep_stat_list_cases through root/escape");

    let grep_res = f
        .ops
        .files()
        .grep(
            GrepRequest {
                path: ".".to_owned(),
                pattern: "second".to_owned(),
                limit: None,
            },
            &f.ctx(),
        )
        .await
        .expect("grep");
    assert_eq!(grep_res.matches.len(), 1);
    assert_eq!(grep_res.matches[0].line, 2);
    assert_eq!(grep_res.matches[0].text, "second line");

    if escape {
        let err = f
            .ops
            .files()
            .grep(
                GrepRequest {
                    path: "escape".to_owned(),
                    pattern: "secret".to_owned(),
                    limit: None,
                },
                &f.ctx(),
            )
            .await
            .expect_err("grep escape");
        assert_code(err, OpErrorCode::PolicyDenied);
    }

    let stat_res = f
        .ops
        .files()
        .stat(
            StatRequest {
                path: "inside.txt".to_owned(),
                access: None,
            },
            &f.ctx(),
        )
        .await
        .expect("stat file");
    assert_eq!(stat_res.entry_type, EntryType::File);
    assert_eq!(stat_res.size, INSIDE_TEXT.len() as u64);

    let list_res = f
        .ops
        .files()
        .list(
            ListRequest {
                path: ".".to_owned(),
            },
            &f.ctx(),
        )
        .await
        .expect("list root");
    let map: BTreeMap<String, EntryType> = list_res
        .entries
        .into_iter()
        .map(|e| (e.name, e.entry_type))
        .collect();
    assert_eq!(map.get("dir"), Some(&EntryType::Directory));
    if escape {
        assert_eq!(map.get("escape"), Some(&EntryType::Symlink));
    }
    assert_eq!(map.get("inside.txt"), Some(&EntryType::File));
}

#[tokio::test]
async fn mutation_queue_serializes_same_path_and_overlaps_different_paths() {
    let f = Fixture::create(true).await;
    tokio::fs::write(f.root.join("shared.txt"), "zero")
        .await
        .expect("write shared");

    let first_entered = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let order = Arc::new(Mutex::new(Vec::<String>::new()));

    let before_op = {
        let first_entered = Arc::clone(&first_entered);
        let release_first = Arc::clone(&release_first);
        let order = Arc::clone(&order);
        Arc::new(
            move |op: maho_machine_ops::OpName, _args: &serde_json::Value, _ctx: &OpContext| {
                let first_entered = Arc::clone(&first_entered);
                let release_first = Arc::clone(&release_first);
                let order = Arc::clone(&order);
                Box::pin(async move {
                    let label = op.as_str().to_owned();
                    order.lock().expect("lock").push(label.clone());
                    if label == "files.write" {
                        first_entered.notify_one();
                        release_first.notified().await;
                    }
                    Ok(PolicyDecision::Allow)
                })
                    as std::pin::Pin<
                        Box<
                            dyn std::future::Future<Output = Result<PolicyDecision, MachineOpError>>
                                + Send,
                        >,
                    >
            },
        )
    };

    let ctx1 = f.ctx_with(
        PolicyHooks {
            before_op: Some(before_op.clone()),
            ..Default::default()
        },
        None,
    );
    let ctx2 = f.ctx_with(
        PolicyHooks {
            before_op: Some(before_op),
            ..Default::default()
        },
        None,
    );

    let entered_fut = first_entered.notified();
    let ops1 = Arc::clone(&f.ops);
    let first = tokio::spawn(async move {
        ops1.files()
            .write(
                WriteRequest {
                    path: "shared.txt".to_owned(),
                    bytes: b"first".to_vec(),
                    create_parent_dirs: false,
                    offset: None,
                    total: None,
                },
                &ctx1,
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_fut)
        .await
        .expect("first write entered gate");

    let ops2 = Arc::clone(&f.ops);
    let second = tokio::spawn(async move {
        ops2.files()
            .edit(
                EditRequest {
                    path: "./dir/../shared.txt".to_owned(),
                    exact: "first".to_owned(),
                    replacement: "second".to_owned(),
                },
                &ctx2,
            )
            .await
    });
    release_first.notify_one();
    first.await.expect("join1").expect("first ok");
    let edited = second.await.expect("join2").expect("second ok");
    assert_eq!(edited.replacements, 1);
    assert_eq!(
        *order.lock().expect("lock"),
        vec!["files.write", "files.edit"]
    );
    assert_eq!(
        tokio::fs::read_to_string(f.root.join("shared.txt"))
            .await
            .expect("read shared"),
        "second"
    );

    // Overlap check on distinct files:
    let a_entered = Arc::new(Notify::new());
    let b_entered = Arc::new(Notify::new());
    let release_a = Arc::new(Notify::new());
    let overlap_hook = {
        let a_entered = Arc::clone(&a_entered);
        let b_entered = Arc::clone(&b_entered);
        let release_a = Arc::clone(&release_a);
        Arc::new(
            move |_op: maho_machine_ops::OpName, args: &serde_json::Value, _ctx: &OpContext| {
                let a_entered = Arc::clone(&a_entered);
                let b_entered = Arc::clone(&b_entered);
                let release_a = Arc::clone(&release_a);
                let path = args["path"].as_str().unwrap_or_default().to_owned();
                Box::pin(async move {
                    if path == "a.txt" {
                        a_entered.notify_one();
                        release_a.notified().await;
                    } else {
                        b_entered.notify_one();
                    }
                    Ok(PolicyDecision::Allow)
                })
                    as std::pin::Pin<
                        Box<
                            dyn std::future::Future<Output = Result<PolicyDecision, MachineOpError>>
                                + Send,
                        >,
                    >
            },
        )
    };
    let ctx_a = f.ctx_with(
        PolicyHooks {
            before_op: Some(overlap_hook.clone()),
            ..Default::default()
        },
        None,
    );
    let ctx_b = f.ctx_with(
        PolicyHooks {
            before_op: Some(overlap_hook),
            ..Default::default()
        },
        None,
    );
    let a_notified = a_entered.notified();
    let b_notified = b_entered.notified();
    let ops_a = Arc::clone(&f.ops);
    let a = tokio::spawn(async move {
        ops_a
            .files()
            .write(
                WriteRequest {
                    path: "a.txt".to_owned(),
                    bytes: b"a".to_vec(),
                    create_parent_dirs: false,
                    offset: None,
                    total: None,
                },
                &ctx_a,
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), a_notified)
        .await
        .expect("a entered");
    let ops_b = Arc::clone(&f.ops);
    let b = tokio::spawn(async move {
        ops_b
            .files()
            .write(
                WriteRequest {
                    path: "b.txt".to_owned(),
                    bytes: b"b".to_vec(),
                    create_parent_dirs: false,
                    offset: None,
                    total: None,
                },
                &ctx_b,
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), b_notified)
        .await
        .expect("b entered while a was held");
    b.await.expect("join b").expect("b ok");
    release_a.notify_one();
    a.await.expect("join a").expect("a ok");
}

#[tokio::test]
async fn files_write_and_edit_replace_the_whole_file_with_shorter_content() {
    let f = Fixture::create(true).await;
    for content in ["0123456789", "abc"] {
        f.ops
            .files()
            .write(
                WriteRequest {
                    path: "shrink.txt".to_owned(),
                    bytes: content.as_bytes().to_vec(),
                    create_parent_dirs: false,
                    offset: None,
                    total: None,
                },
                &f.ctx(),
            )
            .await
            .expect("write shrink.txt");
        assert_eq!(
            tokio::fs::read_to_string(f.root.join("shrink.txt"))
                .await
                .expect("read shrink.txt"),
            content
        );
    }

    f.ops
        .files()
        .edit(
            EditRequest {
                path: "inside.txt".to_owned(),
                exact: "hello world".to_owned(),
                replacement: "hi".to_owned(),
            },
            &f.ctx(),
        )
        .await
        .expect("shrinking edit");
    assert_eq!(
        tokio::fs::read_to_string(f.root.join("inside.txt"))
            .await
            .expect("read inside.txt"),
        INSIDE_TEXT.replace("hello world", "hi")
    );
}

/// The answer deadline the held-open tests run under: short, because the lookup they hold never answers.
#[cfg(unix)]
const HELD_ANSWER_DEADLINE_MS: u64 = 50;

#[cfg(unix)]
fn make_fifo(path: &std::path::Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo exited with {status}");
}

#[cfg(unix)]
async fn settles<T>(call: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(10), call)
        .await
        .expect("the call settled within its bound")
}

/// Open the other end of `fifo` so the open the filesystem still holds returns: blocking opens of a FIFO's two ends
/// meet, whichever arrives first.
#[cfg(unix)]
async fn meet_held_open(fifo: &std::path::Path, writer: bool) {
    let fifo = fifo.to_path_buf();
    let opened = tokio::task::spawn_blocking(move || {
        let mut options = std::fs::OpenOptions::new();
        if writer {
            options.write(true);
        } else {
            options.read(true);
        }
        options.open(fifo).map(drop)
    });
    settles(opened)
        .await
        .expect("the opener joined")
        .expect("the held open was answered");
}

#[cfg(unix)]
fn assert_not_answering(error: &MachineOpError, fifo: &std::path::Path) {
    assert!(error.is_filesystem_not_answering(), "{error}");
    assert_eq!(op_error_code(error), OpErrorCode::IoError);
    assert_eq!(error.unanswered_path.as_deref(), Some(fifo));
    assert!(error.message.contains("did not answer"), "{error}");
    assert!(
        error.message.contains(&fifo.display().to_string()),
        "{error}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn files_read_whose_open_the_filesystem_holds_fails_naming_the_path() {
    let f = Fixture::create(false).await;
    let fifo = f.root.join("held.fifo");
    make_fifo(&fifo);
    let ops = LocalFileOps::new_walking().with_answer_deadline_ms(HELD_ANSWER_DEADLINE_MS);

    let outcome = settles(ops.read(
        ReadRequest {
            path: "held.fifo".to_owned(),
            offset: None,
            limit_bytes: None,
        },
        &f.ctx(),
    ))
    .await;
    meet_held_open(&fifo, true).await;

    assert_not_answering(&outcome.expect_err("a held open fails the read"), &fifo);
}

#[cfg(unix)]
#[tokio::test]
async fn files_ranged_read_whose_open_the_filesystem_holds_fails_naming_the_path() {
    let f = Fixture::create(false).await;
    let fifo = f.root.join("held.fifo");
    make_fifo(&fifo);
    let ops = LocalFileOps::new_walking().with_answer_deadline_ms(HELD_ANSWER_DEADLINE_MS);

    let outcome = settles(ops.read(
        ReadRequest {
            path: "held.fifo".to_owned(),
            offset: Some(0),
            limit_bytes: Some(16),
        },
        &f.ctx(),
    ))
    .await;
    meet_held_open(&fifo, true).await;

    assert_not_answering(&outcome.expect_err("a held open fails the read"), &fifo);
}

#[cfg(unix)]
#[tokio::test]
async fn files_write_whose_open_the_filesystem_holds_fails_naming_the_path() {
    let f = Fixture::create(false).await;
    let fifo = f.root.join("held.fifo");
    make_fifo(&fifo);
    let ops = LocalFileOps::new_walking().with_answer_deadline_ms(HELD_ANSWER_DEADLINE_MS);

    let outcome = settles(ops.write(
        WriteRequest {
            path: "held.fifo".to_owned(),
            bytes: b"x".to_vec(),
            create_parent_dirs: false,
            offset: None,
            total: None,
        },
        &f.ctx(),
    ))
    .await;
    meet_held_open(&fifo, false).await;

    assert_not_answering(&outcome.expect_err("a held open fails the write"), &fifo);
}

#[cfg(unix)]
#[tokio::test]
async fn files_edit_whose_open_the_filesystem_holds_fails_naming_the_path() {
    let f = Fixture::create(false).await;
    let fifo = f.root.join("held.fifo");
    make_fifo(&fifo);
    let ops = LocalFileOps::new_walking().with_answer_deadline_ms(HELD_ANSWER_DEADLINE_MS);

    let outcome = settles(ops.edit(
        EditRequest {
            path: "held.fifo".to_owned(),
            exact: "a".to_owned(),
            replacement: "b".to_owned(),
        },
        &f.ctx(),
    ))
    .await;
    meet_held_open(&fifo, true).await;

    assert_not_answering(&outcome.expect_err("a held open fails the edit"), &fifo);
}

#[cfg(unix)]
const IDENTITY_TEXT: &str = "{\"kind\":\"device\",\"v\":1}\n";

/// A device-service state directory inside the fixture root, holding its identity file (senpi#7528).
#[cfg(unix)]
async fn identity_service(f: &Fixture) -> (std::path::PathBuf, std::path::PathBuf) {
    let service = f.root.join("svc");
    tokio::fs::create_dir_all(&service)
        .await
        .expect("mkdir svc");
    let identity = service.join("device-identity.json");
    tokio::fs::write(&identity, IDENTITY_TEXT)
        .await
        .expect("write identity");
    (service, identity)
}

#[cfg(unix)]
fn assert_identity_refused(
    outcome: Result<impl std::fmt::Debug, MachineOpError>,
    name: &std::path::Path,
) {
    let error = outcome.expect_err("a protected identity is refused");
    assert_eq!(op_error_code(&error), OpErrorCode::PolicyDenied, "{error}");
    assert_eq!(
        error.message,
        format!("IDENTITY_FILE_REFUSED {}", name.display())
    );
}

#[cfg(unix)]
fn read_request(path: &str) -> ReadRequest {
    ReadRequest {
        path: path.to_owned(),
        offset: None,
        limit_bytes: None,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn files_refuse_a_protected_identity_and_its_aliases() {
    let f = Fixture::create(false).await;
    let (service, identity) = identity_service(&f).await;
    std::fs::hard_link(&identity, f.root.join("alias.txt")).expect("hard link");
    tokio::fs::symlink(&identity, f.root.join("link.json"))
        .await
        .expect("symlink");
    let rotation = service.join("device-identity.json.bak");
    tokio::fs::write(&rotation, IDENTITY_TEXT)
        .await
        .expect("write rotation");
    let files = f.ops.files();
    let ctx = f.ctx();

    with_device_identity_directory(Some(service.clone()), async {
        assert_identity_refused(
            files
                .read(read_request("svc/device-identity.json"), &ctx)
                .await,
            &identity,
        );
        assert_identity_refused(files.read(read_request("alias.txt"), &ctx).await, &identity);
        assert_identity_refused(files.read(read_request("link.json"), &ctx).await, &identity);
        assert_identity_refused(
            files
                .read(read_request("svc/device-identity.json.bak"), &ctx)
                .await,
            &rotation,
        );
        assert_identity_refused(
            files
                .stat(
                    StatRequest {
                        path: "alias.txt".to_owned(),
                        access: None,
                    },
                    &ctx,
                )
                .await,
            &identity,
        );
        assert_identity_refused(
            files
                .write(
                    WriteRequest {
                        path: "alias.txt".to_owned(),
                        bytes: b"overwritten".to_vec(),
                        create_parent_dirs: false,
                        offset: None,
                        total: None,
                    },
                    &ctx,
                )
                .await,
            &identity,
        );
    })
    .await;

    assert_eq!(
        tokio::fs::read_to_string(&identity)
            .await
            .expect("read identity"),
        IDENTITY_TEXT
    );
    // Control: without the service directory the same alias is an ordinary file.
    let plain = files
        .read(read_request("alias.txt"), &ctx)
        .await
        .expect("an unprotected alias reads");
    assert_eq!(String::from_utf8_lossy(&plain.bytes), IDENTITY_TEXT);
}

#[cfg(unix)]
#[tokio::test]
async fn files_enumeration_skips_a_protected_identity_directory() {
    let f = Fixture::create(false).await;
    let (service, identity) = identity_service(&f).await;
    std::fs::hard_link(&identity, f.root.join("alias.txt")).expect("hard link");
    tokio::fs::write(service.join("notes.txt"), "needle\n")
        .await
        .expect("write notes");
    tokio::fs::write(f.root.join("plain.txt"), "needle\n")
        .await
        .expect("write plain");
    let walking = LocalFileOps::new_walking();
    let ctx = f.ctx();
    let glob = |pattern: &str| GlobRequest {
        pattern: pattern.to_owned(),
        cwd: None,
        limit: None,
    };

    with_device_identity_directory(Some(service.clone()), async {
        let listed = f
            .ops
            .files()
            .list(
                ListRequest {
                    path: ".".to_owned(),
                },
                &ctx,
            )
            .await
            .expect("list the root");
        let names: Vec<&str> = listed.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"plain.txt"), "{names:?}");
        assert!(!names.contains(&"svc"), "{names:?}");
        assert!(!names.contains(&"alias.txt"), "{names:?}");

        assert_identity_refused(
            f.ops
                .files()
                .list(
                    ListRequest {
                        path: "svc".to_owned(),
                    },
                    &ctx,
                )
                .await,
            &service,
        );

        let grepped = f
            .ops
            .files()
            .grep(
                GrepRequest {
                    path: ".".to_owned(),
                    pattern: "needle".to_owned(),
                    limit: None,
                },
                &ctx,
            )
            .await
            .expect("grep the root");
        let paths: Vec<_> = grepped.matches.iter().map(|m| m.path.clone()).collect();
        assert_eq!(paths, vec![f.root.join("plain.txt")]);

        for files in [f.ops.files(), &walking as &dyn FileOps] {
            let globbed = files
                .glob(glob("**/*.txt"), &ctx)
                .await
                .expect("glob the root");
            let paths: Vec<_> = globbed
                .entries
                .iter()
                .map(|e| f.root.join(&e.path))
                .collect();
            assert!(paths.contains(&f.root.join("plain.txt")), "{paths:?}");
            assert!(paths.iter().all(|p| !p.starts_with(&service)), "{paths:?}");
            assert!(!paths.contains(&f.root.join("alias.txt")), "{paths:?}");
        }
    })
    .await;
}
