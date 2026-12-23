// senpi#7528: the file tools refuse a protected identity file, including a hard link to it, before they read or
// overwrite it, and report the refusal itself rather than a wrapped error code.
use maho_machine_ops::process::in_process_holder::create_in_process_holder_link;
use maho_machine_ops::{
    LocalMachineOpsOptions, create_local_machine_ops, with_device_identity_directory,
};
use maho_tools::definition::{
    AbortSignal, ToolCall, ToolContent, ToolDefinition, ToolError, ToolResult,
};
use maho_tools::edit::{EditToolOptions, create_edit_tool_definition};
use maho_tools::find::{FindToolOptions, create_find_tool_definition};
use maho_tools::grep::engine::{GrepEngineRequest, GrepMode};
use maho_tools::grep::{GrepToolOptions, create_grep_tool_definition, rg_engine};
use maho_tools::ls::{LsToolOptions, create_ls_tool_definition};
use maho_tools::machine::create_tool_machine;
use maho_tools::managed_tools::{ManagedTool, find_on_path, set_managed_tool_resolver};
use maho_tools::write::{WriteToolOptions, create_write_tool_definition};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const IDENTITY_TEXT: &str = "{\"kind\":\"device\",\"v\":1}\n";

/// An `rg` that runs `swap` (shell) when a search launch (`--json`) starts in `root` and then execs the real ripgrep:
/// a path replaced after the engine listed it and before rg reads it, as the engine sees it. It serves only this
/// process's lookups of `rg` made while the returned directory lives.
fn install_swapping_rg(root: &Path, swap: &str) -> tempfile::TempDir {
    let real = std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|directory| directory.join("rg"))
        .find(|candidate| candidate.is_file())
        .expect("run this test with ripgrep on PATH");
    let directory = tempfile::tempdir().expect("tempdir");
    let script = directory.path().join("rg");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$(pwd -P)\" = '{root}' ]; then\n  for argument in \"$@\"; do\n    if [ \"$argument\" = --json ]; then\n      {swap}\n      break\n    fi\n  done\nfi\nexec '{real}' \"$@\"\n",
            root = root.display(),
            real = real.display(),
        ),
    )
    .expect("write the rg wrapper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("make the rg wrapper executable");
    let program = script.to_string_lossy().into_owned();
    assert!(
        set_managed_tool_resolver(Arc::new(move |tool, _status| {
            let program = program.clone();
            Box::pin(async move {
                match tool {
                    ManagedTool::Rg if Path::new(&program).exists() => Some(program),
                    _ => find_on_path(tool, std::env::var_os("PATH").as_deref()),
                }
            })
        })),
        "this test installs the only tool resolver of its process"
    );
    directory
}

async fn run(definition: &ToolDefinition, params: Value) -> Result<ToolResult, ToolError> {
    (definition.execute)(ToolCall {
        id: "identity",
        params,
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
}

/// A device-service state directory with its identity file and a hard link to it named like an ordinary file.
fn identity_root() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(directory.path()).expect("canonicalize tempdir");
    let service = root.join("svc");
    std::fs::create_dir(&service).expect("mkdir svc");
    let identity = service.join("device-identity.json");
    std::fs::write(&identity, IDENTITY_TEXT).expect("write identity");
    std::fs::hard_link(&identity, root.join("alias.txt")).expect("hard link");
    (directory, root, service, identity)
}

#[tokio::test]
async fn edit_reports_the_identity_refusal_and_leaves_the_file_alone() {
    let (_directory, root, service, identity) = identity_root();
    let edit = create_edit_tool_definition(root, EditToolOptions::default());

    let outcome = with_device_identity_directory(
        Some(service),
        run(
            &edit,
            json!({"path": "alias.txt", "edits": [{"oldText": "device", "newText": "x"}]}),
        ),
    )
    .await;

    let error = outcome.expect_err("a protected identity is refused");
    assert_eq!(
        error.to_string(),
        format!("IDENTITY_FILE_REFUSED {}", identity.display())
    );
    assert_eq!(
        std::fs::read_to_string(&identity).expect("read identity"),
        IDENTITY_TEXT
    );
}

#[tokio::test]
async fn write_fails_on_the_identity_baseline_before_it_writes() {
    let (_directory, root, service, identity) = identity_root();
    let write = create_write_tool_definition(root, WriteToolOptions::default());

    let outcome = with_device_identity_directory(
        Some(service),
        run(
            &write,
            json!({"path": "alias.txt", "content": "overwritten"}),
        ),
    )
    .await;

    let error = outcome.expect_err("a protected identity is refused");
    assert_eq!(
        error.to_string(),
        format!("IDENTITY_FILE_REFUSED {}", identity.display())
    );
    assert_eq!(
        std::fs::read_to_string(&identity).expect("read identity"),
        IDENTITY_TEXT
    );
}

#[tokio::test]
async fn grep_refuses_an_identity_root_and_its_directory() {
    let (_directory, root, service, identity) = identity_root();
    let grep = create_grep_tool_definition(root, GrepToolOptions::default());

    let (file, dir) = with_device_identity_directory(Some(service.clone()), async {
        (
            run(&grep, json!({"pattern": "device", "path": "alias.txt"})).await,
            run(&grep, json!({"pattern": "device", "path": "svc"})).await,
        )
    })
    .await;

    assert_eq!(
        file.expect_err("an identity alias is refused").to_string(),
        format!("IDENTITY_FILE_REFUSED {}", identity.display())
    );
    assert_eq!(
        dir.expect_err("an identity directory is refused")
            .to_string(),
        format!("IDENTITY_FILE_REFUSED {}", service.display())
    );
}

#[tokio::test]
async fn grep_over_a_parent_skips_the_identity_directory_and_its_aliases() {
    // Given: the identity (inside svc/) and its hard link alias.txt both hold the word, as does a normal file
    let (_directory, root, service, _identity) = identity_root();
    std::fs::write(root.join("plain.txt"), "device in a normal file\n").expect("write plain");
    let grep = create_grep_tool_definition(root, GrepToolOptions::default());

    // When
    let outcome = with_device_identity_directory(
        Some(service),
        run(&grep, json!({"pattern": "device", "path": "."})),
    )
    .await;

    // Then: the normal file matches and nothing comes from the identity or its alias
    let text = serde_json::to_string(&outcome.expect("grep over the parent succeeds").content)
        .expect("json");
    assert!(text.contains("plain.txt"), "{text}");
    assert!(!text.contains("device-identity"), "{text}");
    assert!(!text.contains("svc"), "{text}");
    assert!(!text.contains("alias.txt"), "{text}");
}

#[tokio::test]
async fn the_rg_engine_neither_opens_nor_numbers_an_identity_or_its_alias() {
    // Given: svc/ holds the identity and a notes file, alias.txt hard-links the identity, and plain files sort around it
    let (_directory, root, service, identity) = identity_root();
    std::fs::write(
        service.join("notes.txt"),
        "device in the service directory\n",
    )
    .expect("write notes");
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        std::fs::write(root.join(name), "device in a normal file\n").expect("write plain");
    }
    // The search fails as a whole on a file it cannot read, so an identity nobody may read shows whether the engine or
    // rg opens it. chmod 000 does not stop uid 0: run as root, the identity stays readable and this would pass without
    // showing that, so it fails instead.
    assert!(
        !nix::unistd::geteuid().is_root(),
        "run this test as an unprivileged user: chmod 000 does not stop root from reading the identity, so as root it \
         cannot show that the rg engine never opens it"
    );
    std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o0))
        .expect("lock the identity");
    let cwd = root.to_string_lossy().into_owned();
    let request = GrepEngineRequest {
        pattern: "device".into(),
        cwd: cwd.clone(),
        paths: vec![cwd],
        mode: Some(GrepMode::Files),
        ..Default::default()
    };
    let first_page = GrepEngineRequest {
        max_count: Some(2),
        ..request.clone()
    };

    // When: the rg engine is driven directly, as the tool does for a pattern the native engine rejects
    let (whole, page) = with_device_identity_directory(Some(service), async {
        (
            rg_engine::search(request, &AbortSignal::default()).await,
            rg_engine::search(first_page, &AbortSignal::default()).await,
        )
    })
    .await;

    // Then: only the plain files are walked and searched, and the identity is never opened
    let whole = whole.expect("the search never opens the unreadable identity");
    let names: Vec<_> = whole
        .file_counts
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(names, ["a.txt", "b.txt", "c.txt", "d.txt"]);
    assert_eq!(
        (whole.files_searched, whole.files_total, whole.resume_after),
        (4, Some(4), None)
    );
    // The hidden alias sorts before the stop point and shifts neither the walk position nor the resume cursor.
    let page = page.expect("the capped search never opens the unreadable identity");
    assert!(page.limit_reached);
    assert_eq!(
        (page.files_searched, page.files_total, page.resume_after),
        (2, Some(4), Some("b.txt".to_owned()))
    );
}

#[tokio::test]
async fn the_rg_engine_never_reads_a_candidate_swapped_for_an_identity_link_after_it_was_listed() {
    // Given: two ordinary candidates and a control file; once the engine has listed them, the first is swapped for a
    // hard link to the identity and the second for a symlink to it, as rg starts its search
    let (_directory, root, service, identity) = identity_root();
    for (name, text) in [
        ("linked.txt", "device in an ordinary file\n"),
        ("plain.txt", "device in a normal file\n"),
        ("symlinked.txt", "device in another ordinary file\n"),
    ] {
        std::fs::write(root.join(name), text).expect("write candidate");
    }
    let (linked, symlinked) = (root.join("linked.txt"), root.join("symlinked.txt"));
    let _rg = install_swapping_rg(
        &root,
        &format!(
            "rm -f '{linked}' '{symlinked}'; ln '{identity}' '{linked}'; ln -s '{identity}' '{symlinked}'",
            linked = linked.display(),
            symlinked = symlinked.display(),
            identity = identity.display(),
        ),
    );
    let cwd = root.to_string_lossy().into_owned();
    let request = GrepEngineRequest {
        pattern: "device".into(),
        cwd: cwd.clone(),
        paths: vec![cwd],
        ..Default::default()
    };

    // When
    let outcome = with_device_identity_directory(
        Some(service),
        rg_engine::search(request, &AbortSignal::default()),
    )
    .await;

    // Then: the swap happened, yet each candidate is searched as it was when the engine opened it
    assert_eq!(
        std::fs::read_to_string(&linked).expect("read the swapped link"),
        IDENTITY_TEXT
    );
    assert_eq!(
        std::fs::read_link(&symlinked).expect("read the swapped symlink"),
        identity
    );
    let result = outcome.expect("the search completes");
    let rows: Vec<_> = result
        .matches
        .iter()
        .map(|row| (row.path.as_str(), row.text.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            ("linked.txt", "device in an ordinary file"),
            ("plain.txt", "device in a normal file"),
            ("symlinked.txt", "device in another ordinary file"),
        ]
    );
    assert!(result.warnings.is_empty(), "{:?}", result.warnings);
}

#[tokio::test]
async fn find_reports_its_limit_when_a_hidden_identity_used_it_up() {
    // Given: an fd that stops at one result, the hard link to the identity
    let (_directory, root, service, _identity) = identity_root();
    let bin = tempfile::tempdir().expect("tempdir");
    let fd = bin.path().join("fd");
    std::fs::write(
        &fd,
        format!(
            "#!/bin/sh\nprintf '%s\\n' '{}'\n",
            root.join("alias.txt").display()
        ),
    )
    .expect("write stub fd");
    std::fs::set_permissions(&fd, std::fs::Permissions::from_mode(0o755))
        .expect("make the stub executable");
    let ops = create_local_machine_ops(LocalMachineOpsOptions {
        state_dir: None,
        holder: create_in_process_holder_link(),
        limits: None,
        kill_process_tree: None,
        resolve_fd: Some(Arc::new(move || {
            let fd = fd.clone();
            Box::pin(async move { Some(fd) })
        })),
    });
    let find = create_find_tool_definition(
        root,
        FindToolOptions {
            machine: Some(create_tool_machine(Some(ops), None)),
            ..Default::default()
        },
    );

    // When
    let result = with_device_identity_directory(
        Some(service),
        run(&find, json!({"pattern": "*.txt", "limit": 1})),
    )
    .await
    .expect("find answers");

    // Then: the link is not named, and the answer says that the search stopped early
    let text = serde_json::to_string(&result.content).expect("json");
    assert!(text.contains("No files found matching pattern"), "{text}");
    assert!(text.contains("1 results limit reached"), "{text}");
    assert!(!text.contains("alias.txt"), "{text}");
    assert_eq!(
        result.details.expect("details")["resultLimitReached"],
        json!(1)
    );
}

const SHARED_HOME_PROBE: &str = "MAHO_TOOLS_SHARED_HOME_PROBE";

/// ls, find and both grep engines over `~/.omo` and over a worktree in it. The worktree holds hard links to the identity
/// files, all of which hold the word the searches look for.
async fn check_searches_below_the_shared_home(home: &Path) {
    let omo = home.join(".omo");
    let worktree = omo.join("agent/wt/x");
    std::fs::create_dir_all(&worktree).expect("mkdir worktree");
    for (name, alias) in [
        ("device-identity.json", "alias.txt"),
        ("device-identity.pending", "alias-pending.txt"),
        ("device-identity.json.bak", "alias-bak.txt"),
    ] {
        std::fs::write(omo.join(name), "needle in an identity\n").expect("write identity");
        std::fs::hard_link(omo.join(name), worktree.join(alias)).expect("hard link");
    }
    std::fs::write(worktree.join("plain.txt"), "needle\n").expect("write plain");
    std::fs::write(omo.join("settings.txt"), "needle\n").expect("write settings");

    let ls = create_ls_tool_definition(worktree.clone(), LsToolOptions::default());
    let find = create_find_tool_definition(worktree.clone(), FindToolOptions::default());
    let grep = create_grep_tool_definition(worktree.clone(), GrepToolOptions::default());
    for (dir, expected) in [
        (&worktree, &["plain.txt"][..]),
        (&omo, &["plain.txt", "settings.txt"][..]),
    ] {
        let path = dir.to_string_lossy().into_owned();
        for (tool, params) in [
            (&find, json!({"pattern": "*.*", "path": path})),
            (&grep, json!({"pattern": "needle", "path": path})),
        ] {
            let result = run(tool, params).await.expect("the search answers");
            let text = serde_json::to_string(&result.content).expect("json");
            for name in expected {
                assert!(text.contains(name), "{name}: {text}");
            }
            for hidden in ["device-identity", "alias", "in an identity"] {
                assert!(!text.contains(hidden), "{hidden}: {text}");
            }
        }

        let request = GrepEngineRequest {
            pattern: "needle".into(),
            cwd: path.clone(),
            paths: vec![path],
            mode: Some(GrepMode::Files),
            ..Default::default()
        };
        let searched = rg_engine::search(request, &AbortSignal::default())
            .await
            .expect("the rg engine answers");
        let names: Vec<_> = searched
            .file_counts
            .iter()
            .map(|file| file.path.rsplit('/').next().expect("a file name"))
            .collect();
        assert_eq!(names, expected);
        assert!(searched.warnings.is_empty(), "{:?}", searched.warnings);
    }
    for (dir, expected) in [(&worktree, "plain.txt"), (&omo, "agent/\nsettings.txt")] {
        let result = run(&ls, json!({"path": dir.to_string_lossy()}))
            .await
            .expect("ls answers");
        assert!(
            matches!(&result.content[0], ToolContent::Text { text, .. } if text.trim_end() == expected),
            "{:?}",
            result.content
        );
    }

    // Named directly, an identity and a hard link to it are still refused.
    for name in ["alias.txt", "alias-pending.txt", "alias-bak.txt"] {
        let error = run(&grep, json!({"pattern": "needle", "path": name}))
            .await
            .expect_err("an identity alias is refused");
        assert!(
            error.to_string().starts_with("IDENTITY_FILE_REFUSED"),
            "{error}"
        );
    }
}

/// HOME belongs to the whole process, so the checks run in a child that has its own.
#[test]
fn ls_find_and_grep_search_below_the_shared_home_without_the_identity_files() {
    if let Some(home) = std::env::var_os(SHARED_HOME_PROBE) {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(check_searches_below_the_shared_home(Path::new(&home)));
        return;
    }
    let home = tempfile::tempdir().expect("tempdir");
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "identity_files::ls_find_and_grep_search_below_the_shared_home_without_the_identity_files",
            "--nocapture",
        ])
        .env(SHARED_HOME_PROBE, home.path())
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("OMO_DEVICE_SERVICE_STATE_DIR")
        .output()
        .expect("run the child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
