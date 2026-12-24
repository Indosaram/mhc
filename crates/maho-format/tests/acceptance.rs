//! Acceptance tests of docs/cleanroom/specs/post-edit-format.md §8 (numbered `atNN_*`).
//! Tests that spawn fake formatter shell scripts are unix-only.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]
use maho_format::detect::{FormatterKind, Markers, is_bun_project};
use maho_format::engine::{FormatEngine, FormatReport, FormatRequest};
use maho_format::lsp::{LspAnswer, LspFormat, NoLsp};
use maho_format::paths::{collect_paths, resolve};
use maho_format::run::{Host, RunOutcome, SharedRuns, line_delta};
use maho_format::settings::{Mode, Settings};
use maho_support::ProgramSearch;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, text).expect("write");
}

/// A project directory plus an empty formatter bin directory (the only binary search path).
struct Project {
    root: tempfile::TempDir,
    bin: tempfile::TempDir,
}

impl Project {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("tempdir"),
            bin: tempfile::tempdir().expect("tempdir"),
        }
    }
    fn cwd(&self) -> &Path {
        self.root.path()
    }
    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.cwd().join(name);
        write(&path, text);
        path
    }
    fn host(&self) -> Arc<Host> {
        Arc::new(Host::new(Some(vec![self.bin.path().to_path_buf()]), None))
    }
    #[cfg(unix)]
    fn tool(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.bin.path().join(name);
        write(&path, &format!("#!/bin/sh\n{body}\n"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    fn request(&self, tool: &str, input: Value, settings: Settings) -> FormatRequest {
        FormatRequest {
            tool_name: tool.to_owned(),
            input,
            details: None,
            cwd: self.cwd().to_path_buf(),
            session_id: "s1".to_owned(),
            settings: Some(settings),
            project_trusted: false,
        }
    }
}

/// Appends two lines to the last argument (the file).
#[cfg(unix)]
const ADD_TWO: &str = "for f; do last=$f; done; printf 'one\\ntwo\\n' >> \"$last\"";

fn engine(host: Arc<Host>) -> FormatEngine {
    FormatEngine::new(host, Arc::new(NoLsp))
}

/// Default settings for tests whose fake formatter must finish: macOS scans a new script the first time it runs,
/// which can take longer than the default timeout.
fn patient() -> Settings {
    Settings {
        timeout: Duration::from_secs(60),
        ..Settings::default()
    }
}

fn settings(mode: Mode) -> Settings {
    Settings { mode, ..patient() }
}

fn single_block(report: &FormatReport) -> &str {
    assert_eq!(report.blocks.len(), 1, "{report:?}");
    &report.blocks[0]
}

#[tokio::test]
async fn at01_non_mutation_tools_are_ignored() {
    let project = Project::new();
    project.file("biome.json", "{}");
    project.file("a.ts", "x");
    let host = project.host();
    let engine = engine(Arc::clone(&host));
    for tool in ["read", "bash"] {
        let report = engine
            .process(&project.request(tool, json!({"path": "a.ts"}), Settings::default()))
            .await;
        assert_eq!(report, FormatReport::default());
    }
    assert_eq!(host.processes(), 0);
}

#[tokio::test]
async fn at02_mode_off_runs_nothing() {
    let project = Project::new();
    project.file("biome.json", "{}");
    project.file("a.ts", "x");
    let host = project.host();
    let report = engine(Arc::clone(&host))
        .process(&project.request("write", json!({"path": "a.ts"}), settings(Mode::Off)))
        .await;
    assert_eq!(report, FormatReport::default());
    assert_eq!(host.processes(), 0);
}

#[test]
fn at03_path_keys_keep_spaces_drop_empty_and_dedupe() {
    let input = json!({
        "path": " a.ts ",
        "filePath": "",
        "paths": ["b.ts", 3, " a.ts "],
        "filePaths": ["b.ts", "c.ts", null]
    });
    assert_eq!(
        collect_paths("edit", &input, None),
        [" a.ts ", "b.ts", "c.ts"]
    );
}

#[test]
fn at04_patch_headers_and_change_objects() {
    let input = json!({
        "input": "*** Begin Patch\n*** Update File:  lib/x.py \n@@\n-a\n+b\n*** Add File: y.md\n+hi\n*** End Patch",
        "changes": [{"path": "z.go", "movePath": "w/z.go"}]
    });
    assert_eq!(
        collect_paths("apply_patch", &input, None),
        ["lib/x.py", "y.md", "z.go", "w/z.go"]
    );
    let details = json!({"result": {"appliedFiles": ["y.md", "q.rs"]}});
    assert_eq!(
        collect_paths("apply_patch", &input, Some(&details)),
        ["lib/x.py", "y.md", "q.rs", "z.go", "w/z.go"]
    );
}

#[test]
fn at05_paths_are_normalized_lexically() {
    let cwd = Path::new("/work/proj");
    assert_eq!(resolve(cwd, "docs/../docs/r.md"), cwd.join("docs/r.md"));
    assert_eq!(resolve(cwd, "./pkg/./m.go"), cwd.join("pkg/m.go"));
    let home = maho_tools::path_utils::expand_shell_path("~");
    assert_eq!(resolve(cwd, "~/docs/../r.md"), home.join("r.md"));
    #[cfg(unix)]
    assert_eq!(resolve(cwd, "/abs/./x/../y.rs"), PathBuf::from("/abs/y.rs"));
}

fn chosen(markers: &[(&str, &str)], file: &str) -> Option<FormatterKind> {
    let dir = tempfile::tempdir().expect("tempdir");
    for (name, text) in markers {
        write(&dir.path().join(name), text);
    }
    Markers::scan(dir.path()).choose(Path::new(file))
}

#[test]
fn at06_formatter_choice_from_markers() {
    assert_eq!(
        chosen(
            &[("biome.jsonc", "{}"), ("prettier.config.mjs", "")],
            "a.ts"
        ),
        Some(FormatterKind::Biome)
    );
    assert_eq!(
        chosen(&[(".prettierrc.yaml", "")], "a.css"),
        Some(FormatterKind::Prettier)
    );
    assert_eq!(
        chosen(&[("rustfmt.toml", "")], "m.rs"),
        Some(FormatterKind::Rustfmt)
    );
    assert_eq!(
        chosen(&[("go.mod", "module m")], "m.go"),
        Some(FormatterKind::Gofmt)
    );
    assert_eq!(
        chosen(&[("pyproject.toml", "[project]\n  [tool.ruff]\n")], "m.py"),
        Some(FormatterKind::Ruff)
    );
    assert_eq!(
        chosen(&[("pyproject.toml", "[project]\n[tool.isort]\n")], "m.py"),
        None
    );
}

#[tokio::test]
async fn at07_wrong_extension_or_no_markers_formats_nothing() {
    assert_eq!(chosen(&[("Cargo.toml", "")], "m.go"), None);
    assert_eq!(chosen(&[], "m.go"), None);
    let project = Project::new();
    project.file("m.go", "package m\n");
    let host = project.host();
    let report = engine(Arc::clone(&host))
        .process(&project.request("write", json!({"path": "m.go"}), settings(Mode::Required)))
        .await;
    assert_eq!(report, FormatReport::default());
    assert_eq!(host.formatter_runs(), 0);
}

#[cfg(unix)]
fn git_init(dir: &Path) {
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .expect("git init");
    assert!(status.success());
}

#[cfg(unix)]
#[tokio::test]
async fn at08_large_and_git_ignored_files_are_skipped() {
    let project = Project::new();
    project.tool("gofmt", ADD_TWO);
    project.file("go.mod", "module m\n");
    project.file("big.go", &"x".repeat(64));
    project.file(".gitignore", "gen.go\n");
    project.file("gen.go", "package m\n");
    git_init(project.cwd());
    let host = project.host();
    let mut config = settings(Mode::Required);
    config.max_file_bytes = 16;
    let report = engine(Arc::clone(&host))
        .process(&project.request("write", json!({"paths": ["big.go", "gen.go"]}), config))
        .await;
    assert_eq!(report, FormatReport::default());
    assert_eq!(host.formatter_runs(), 0);
}

#[tokio::test]
async fn at09_language_off_wins_over_required() {
    let project = Project::new();
    project.file("biome.json", "{}");
    project.file("m.py", "x = 1\n");
    project.file("a.ts", "let a\n");
    let mut config = settings(Mode::Required);
    config.languages.insert("python".into(), false);
    assert_eq!(config.mode_for("python"), Mode::Off);
    assert_eq!(config.mode_for("typescript"), Mode::Required);
    let host = project.host();
    let report = engine(Arc::clone(&host))
        .process(&project.request("write", json!({"paths": ["m.py", "a.ts"]}), config))
        .await;
    assert!(report.is_error);
    let block = single_block(&report);
    assert!(block.contains("a.ts") && block.contains("biome"), "{block}");
    assert!(!block.contains("m.py"));
}

#[test]
fn at10_config_parsing_and_defaults() {
    let parsed = Settings::from_section(Some(&json!({
        "mode": "off", "languages": {"rs": false, "go": true},
        "maxFileBytes": 2048, "timeoutMs": 750
    })));
    assert_eq!(parsed.mode, Mode::Off);
    assert_eq!(parsed.languages.get("rs"), Some(&false));
    assert_eq!(parsed.languages.get("go"), Some(&true));
    assert_eq!(parsed.max_file_bytes, 2048);
    assert_eq!(parsed.timeout, Duration::from_millis(750));
    let snake = Settings::from_section(Some(&json!({"max_file_bytes": 10, "timeout_ms": 20})));
    assert_eq!(snake.max_file_bytes, 10);
    assert_eq!(snake.timeout, Duration::from_millis(20));
    for absent in [None, Some(json!("nope")), Some(json!({"mode": "loud"}))] {
        let defaults = Settings::from_section(absent.as_ref());
        assert_eq!(defaults.mode, Mode::BestEffort);
        assert_eq!(defaults.max_file_bytes, 1_048_576);
        assert_eq!(defaults.timeout, Duration::from_millis(3000));
    }
    let view = json!({"formatOnMutation": {"mode": "required"}});
    assert_eq!(Settings::from_view(&view).mode, Mode::Required);
}

#[cfg(unix)]
#[tokio::test]
async fn at11_formatted_file_gets_one_block() {
    let project = Project::new();
    project.tool("gofmt", ADD_TWO);
    project.file("go.mod", "module m\n");
    project.file("pkg/m.go", "package m\n");
    let report = engine(project.host())
        .process(&project.request("write", json!({"path": "pkg/m.go"}), patient()))
        .await;
    let block = single_block(&report);
    assert!(block.contains("pkg/m.go"), "{block}");
    assert!(block.contains("gofmt"), "{block}");
    assert!(block.contains("+2/-0"), "{block}");
    assert!(!report.is_error);
}

#[cfg(unix)]
async fn run_failing_tool(body: &str, timeout: Duration) -> (FormatReport, Vec<u8>, Vec<u8>) {
    let project = Project::new();
    project.tool("gofmt", body);
    project.file("go.mod", "module m\n");
    let file = project.file("m.go", "package m\n");
    let original = std::fs::read(&file).expect("read");
    let config = Settings {
        timeout,
        ..Settings::default()
    };
    let report = engine(project.host())
        .process(&project.request("edit", json!({"path": "m.go"}), config))
        .await;
    (report, original, std::fs::read(&file).expect("read"))
}

#[cfg(unix)]
#[tokio::test]
async fn at12_nonzero_exit_restores_the_file() {
    let (report, original, after) =
        run_failing_tool(&format!("{ADD_TWO}; exit 3"), Duration::from_secs(10)).await;
    assert_eq!(after, original);
    assert_eq!(report, FormatReport::default());
}

#[cfg(unix)]
#[tokio::test]
async fn at13_timeout_kills_and_restores() {
    let started = std::time::Instant::now();
    let (report, original, after) = run_failing_tool(
        &format!("{ADD_TWO}; exec sleep 30"),
        Duration::from_millis(300),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(after, original);
    assert_eq!(report, FormatReport::default());
}

#[cfg(unix)]
#[tokio::test]
async fn at14_untouched_file_gives_no_block() {
    let (report, original, after) = run_failing_tool("exit 0", Duration::from_secs(10)).await;
    assert_eq!(after, original);
    assert_eq!(report, FormatReport::default());
}

#[test]
fn at15_line_counts() {
    assert_eq!(line_delta(b"x\ny\n", b"x\n"), (0, 1));
    assert_eq!(line_delta(b"p", b"p\nq\nr"), (2, 0));
}

#[tokio::test]
async fn at16_missing_best_effort_warns_once_per_session() {
    let project = Project::new();
    project.file("go.mod", "module m\n");
    project.file("m.go", "package m\n");
    project.file("n.go", "package m\n");
    let engine = engine(project.host());
    let mut warnings = Vec::new();
    for (session, file) in [("s1", "m.go"), ("s1", "n.go"), ("s2", "m.go")] {
        let mut request = project.request("write", json!({"path": file}), patient());
        request.session_id = session.to_owned();
        let report = engine.process(&request).await;
        assert!(!report.is_error);
        assert!(report.blocks.is_empty());
        warnings.push(report.warnings);
    }
    assert_eq!(warnings[0].len(), 1);
    assert!(warnings[0][0].contains("gofmt"));
    assert!(warnings[1].is_empty());
    assert_eq!(warnings[2].len(), 1);
}

#[tokio::test]
async fn at17_missing_required_marks_error() {
    let project = Project::new();
    project.file("go.mod", "module m\n");
    project.file("src/m.go", "package m\n");
    let report = engine(project.host())
        .process(&project.request(
            "write",
            json!({"path": "./src/m.go"}),
            settings(Mode::Required),
        ))
        .await;
    assert!(report.is_error);
    let block = single_block(&report);
    assert!(
        block.contains("gofmt") && block.contains("./src/m.go"),
        "{block}"
    );
}

struct FakeLsp(LspAnswer);

impl LspFormat for FakeLsp {
    fn format<'a>(
        &'a self,
        _cwd: &'a Path,
        _path: &'a Path,
        _project_trusted: bool,
    ) -> maho_lsp::hooks::HookFuture<'a, LspAnswer> {
        let answer = self.0.clone();
        Box::pin(async move { answer })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn at18_lsp_path() {
    let cases = [
        (
            LspAnswer::Formatted {
                added: 4,
                removed: 3,
            },
            Some("+4/-3"),
            0,
        ),
        (LspAnswer::Unavailable, Some("+2/-0"), 1),
        (LspAnswer::Other, None, 0),
    ];
    for (answer, token, cli_runs) in cases {
        let project = Project::new();
        project.tool("gofmt", ADD_TWO);
        project.file("go.mod", "module m\n");
        project.file("m.go", "package m\n");
        let host = project.host();
        let engine = FormatEngine::new(Arc::clone(&host), Arc::new(FakeLsp(answer)));
        let report = engine
            .process(&project.request("write", json!({"path": "m.go"}), patient()))
            .await;
        match token {
            Some(token) => assert!(single_block(&report).contains(token), "{report:?}"),
            None => assert!(report.blocks.is_empty(), "{report:?}"),
        }
        assert_eq!(host.formatter_runs(), cli_runs);
    }
}

#[tokio::test]
async fn at19_concurrent_runs_share_and_cancel_releases() {
    let runs = SharedRuns::default();
    let path = Path::new("/w/m.go");
    let calls = AtomicUsize::new(0);
    let gate = tokio::sync::Notify::new();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let started_tx = std::sync::Mutex::new(Some(started_tx));
    let (calls, gate, started_tx) = (&calls, &gate, &started_tx);
    let work = move || async move {
        calls.fetch_add(1, Ordering::SeqCst);
        if let Some(tx) = started_tx.lock().expect("lock").take() {
            let _ = tx.send(());
        }
        gate.notified().await;
        RunOutcome::Formatted {
            formatter: "gofmt".into(),
            added: 1,
            removed: 0,
        }
    };
    let release = async {
        started_rx.await.expect("started");
        gate.notify_one();
    };
    let bounded = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(runs.run(path, work()), runs.run(path, work()), release)
    });
    let (first, second, ()) = bounded.await.expect("shared run finished");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(first, second);
    assert!(matches!(first, RunOutcome::Formatted { added: 1, .. }));
    assert_eq!(runs.pending(), 0);

    let cancelled = runs.run(path, std::future::pending::<RunOutcome>());
    tokio::select! {
        biased;
        _ = cancelled => panic!("pending run finished"),
        () = std::future::ready(()) => {}
    }
    let next = tokio::time::timeout(
        Duration::from_secs(10),
        runs.run(path, async { RunOutcome::Unchanged }),
    )
    .await
    .expect("not blocked by the cancelled run");
    assert_eq!(next, RunOutcome::Unchanged);
}

#[cfg(unix)]
async fn bun_case(setup: impl Fn(&Project), bun: &str) -> String {
    let project = Project::new();
    project.file(".prettierrc", "{}");
    project.file("bunfig.toml", "");
    project.file("a.ts", "let a\n");
    project.tool("bun", bun);
    project.tool("prettier", ADD_TWO);
    setup(&project);
    let report = engine(project.host())
        .process(&project.request("write", json!({"path": "a.ts"}), patient()))
        .await;
    single_block(&report).to_owned()
}

#[cfg(unix)]
#[tokio::test]
async fn at20_bun_substitution() {
    let good = format!("if [ \"$2\" = \"--help\" ]; then exit 0; fi\n{ADD_TWO}");
    let lazy = "exit 0";
    let block = bun_case(|_| {}, &good).await;
    assert!(block.contains("bun format"), "{block}");
    let block = bun_case(
        |project| {
            project.file("package.json", r#"{"scripts":{"format":"x"}}"#);
        },
        &good,
    )
    .await;
    assert!(
        block.contains("prettier") && !block.contains("bun format"),
        "{block}"
    );
    let block = bun_case(
        |project| {
            project.file("format/package.json", "{}");
            project.file("format/index.js", "");
        },
        &good,
    )
    .await;
    assert!(
        block.contains("prettier") && !block.contains("bun format"),
        "{block}"
    );
    let block = bun_case(|_| {}, lazy).await;
    assert!(
        block.contains("prettier") && !block.contains("bun format"),
        "{block}"
    );
}

#[test]
fn at21_bun_detection_stops_at_git_and_home() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("bun.lock"), "");
    let repo = dir.path().join("repo");
    let cwd = repo.join("pkg");
    std::fs::create_dir_all(repo.join(".git")).expect("mkdir");
    std::fs::create_dir_all(&cwd).expect("mkdir");
    assert!(!is_bun_project(&cwd, None));
    let home = dir.path().join("home");
    let inside = home.join("proj");
    std::fs::create_dir_all(&inside).expect("mkdir");
    assert!(!is_bun_project(&inside, Some(&home)));
    assert!(is_bun_project(&inside, None));
}

/// Records the project trust each LSP formatting request carried.
#[derive(Default)]
struct TrustProbe(std::sync::Mutex<Vec<bool>>);

impl LspFormat for TrustProbe {
    fn format<'a>(
        &'a self,
        _cwd: &'a Path,
        _path: &'a Path,
        project_trusted: bool,
    ) -> maho_lsp::hooks::HookFuture<'a, LspAnswer> {
        self.0.lock().expect("trust").push(project_trusted);
        Box::pin(async { LspAnswer::Unavailable })
    }
}

/// A formatter installed only in the checkout's `node_modules/.bin` runs only for a trusted
/// project, and the LSP path learns the project's trust.
#[cfg(unix)]
#[tokio::test]
async fn given_a_formatter_only_in_node_modules_bin_when_formatting_then_only_a_trusted_project_runs_it()
 {
    use std::os::unix::fs::PermissionsExt;
    for trusted in [false, true] {
        let project = Project::new();
        let gofmt = project.cwd().join("node_modules/.bin/gofmt");
        write(&gofmt, &format!("#!/bin/sh\n{ADD_TWO}\n"));
        std::fs::set_permissions(&gofmt, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        project.file("go.mod", "module m\n");
        project.file("m.go", "package m\n");
        let host = project.host();
        let probe = Arc::new(TrustProbe::default());
        let engine = FormatEngine::new(Arc::clone(&host), probe.clone());
        let mut request = project.request("write", json!({"path": "m.go"}), patient());
        request.project_trusted = trusted;
        let report = engine.process(&request).await;
        assert_eq!(*probe.0.lock().expect("trust"), vec![trusted]);
        if trusted {
            assert_eq!(host.formatter_runs(), 1);
            assert!(single_block(&report).contains("+2/-0"), "{report:?}");
        } else {
            assert_eq!(host.formatter_runs(), 0, "{report:?}");
            assert!(report.blocks.is_empty(), "{report:?}");
        }
    }
}

/// M-41: npm writes `prettier` (a sh script), `prettier.cmd` and `prettier.ps1` into
/// `node_modules/.bin`; Windows can start only the `.cmd`, and Bun's `.exe`.
#[test]
fn given_npm_wrappers_when_resolving_with_windows_rules_then_only_a_startable_file_is_used() {
    let project = Project::new();
    let nested = project.cwd().join("packages/app");
    std::fs::create_dir_all(&nested).expect("mkdir");
    let local = |name: &str| project.cwd().join("node_modules/.bin").join(name);
    let global = project.bin.path().join("prettier.cmd");
    let host = project.host();
    let resolve = |trusted: bool| {
        let search = ProgramSearch {
            env: &|_| None,
            cwd: &nested,
            windows: true,
        };
        host.resolve_binary_with("prettier", trusted, &search)
    };

    write(&local("prettier"), "");
    write(&local("prettier.ps1"), "");
    assert_eq!(resolve(true), None);
    write(&global, "");
    assert_eq!(resolve(true), Some(global.clone()));
    write(&local("prettier.cmd"), "");
    assert_eq!(resolve(true), Some(local("prettier.cmd")));
    assert_eq!(resolve(false), Some(global));
    write(&local("prettier.exe"), "");
    assert_eq!(resolve(true), Some(local("prettier.exe")));
}

/// M-41: without a fixed search path, `PATH` and `PATHEXT` of the given environment decide.
#[test]
fn given_a_windows_environment_when_resolving_then_its_path_and_pathext_are_used() {
    let bin = tempfile::tempdir().expect("tempdir");
    for name in ["biome", "biome.cmd", "biome.exe"] {
        write(&bin.path().join(name), "");
    }
    let env = |name: &str| match name {
        "Path" => Some(bin.path().as_os_str().to_owned()),
        "PATHEXT" => Some(".CMD;.EXE".into()),
        _ => None,
    };
    let search = ProgramSearch {
        env: &env,
        cwd: Path::new("project"),
        windows: true,
    };
    assert_eq!(
        Host::default().resolve_binary_with("biome", false, &search),
        Some(bin.path().join("biome.cmd"))
    );
}

/// M-41 on the real system: the project's `prettier.cmd` runs, from a path with spaces, on a file
/// whose name `cmd.exe` would read as commands and variables if it were not escaped.
#[cfg(windows)]
#[tokio::test]
async fn given_an_npm_prettier_when_a_file_name_holds_cmd_syntax_then_that_file_is_formatted() {
    let parent = tempfile::tempdir().expect("tempdir");
    let cwd = parent.path().join("a b");
    let bin = cwd.join("node_modules/.bin");
    write(&bin.join("prettier"), "#!/bin/sh\nexit 1\n");
    write(
        &bin.join("prettier.cmd"),
        "@echo off\r\nif not \"%~1\"==\"--write\" exit /b 1\r\necho one>>\"%~2\"\r\necho two>>\"%~2\"\r\n",
    );
    write(&cwd.join(".prettierrc"), "{}");
    let name = "x & mkdir pwned & 100% %OS%.ts";
    write(&cwd.join(name), "x\n");
    let host = Arc::new(Host::new(Some(Vec::new()), None));
    let request = FormatRequest {
        tool_name: "write".to_owned(),
        input: json!({"path": name}),
        details: None,
        cwd: cwd.clone(),
        session_id: "s1".to_owned(),
        settings: Some(patient()),
        project_trusted: true,
    };
    let report = engine(Arc::clone(&host)).process(&request).await;
    assert!(single_block(&report).contains("+2/-0"), "{report:?}");
    let text = std::fs::read_to_string(cwd.join(name)).expect("read");
    assert_eq!(text, "x\none\r\ntwo\r\n");
    assert!(!cwd.join("pwned").exists());
}

/// M-41: npm formatters run behind a wrapper. Ending the run ends the formatter as well, so it
/// cannot write the file after it was restored. The end of the pipe is the event that says so.
#[cfg(unix)]
#[tokio::test]
async fn given_a_formatter_behind_a_wrapper_when_its_run_ends_early_then_the_formatter_ends_too() {
    use std::io::Read;
    let project = Project::new();
    let pipe = project.cwd().join("pipe");
    fifo(&pipe);
    let body = format!(
        "(echo started; exec sleep 600) > '{}' &\nwait",
        pipe.display()
    );
    project.tool("gofmt", &body);
    let (started_tx, started) = tokio::sync::oneshot::channel();
    let (ended_tx, ended) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut reader = std::fs::File::open(pipe).expect("open the pipe");
        let mut first = [0];
        reader.read_exact(&mut first).expect("the formatter runs");
        started_tx.send(()).expect("report the start");
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).expect("read to the end");
        ended_tx.send(()).expect("report the end");
    });
    let host = project.host();
    let program = project.bin.path().join("gofmt");
    let bound = Duration::from_secs(60);
    tokio::select! {
        exit = host.run(&program, &[], project.cwd(), bound) => panic!("ended early: {exit:?}"),
        started = started => started.expect("started"),
    }
    tokio::time::timeout(bound, ended)
        .await
        .expect("the formatter outlived its wrapper")
        .expect("ended");
}

/// Writes `text` to `path` and gives the file `modified` as its modification time.
fn write_dated(path: &Path, text: &str, modified: SystemTime) {
    write(path, text);
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open")
        .set_modified(modified)
        .expect("set the modification time");
}

/// A config file seen unchanged for a while is served from the cache; a rewrite is still read.
#[test]
fn given_a_config_file_that_is_rewritten_when_loading_settings_then_the_new_values_apply() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join(".omo/omo.json");
    let long_ago = SystemTime::now() - Duration::from_secs(3600);
    write_dated(
        &config,
        r#"{"formatOnMutation":{"mode":"required"}}"#,
        long_ago,
    );
    assert_eq!(Settings::load(dir.path()).mode, Mode::Required);
    assert_eq!(Settings::load(dir.path()).mode, Mode::Required);
    write_dated(
        &config,
        r#"{"formatOnMutation":{"mode":"off"}}"#,
        long_ago + Duration::from_secs(60),
    );
    assert_eq!(Settings::load(dir.path()).mode, Mode::Off);
}

/// A file written moments ago can change again without its stamp changing, so it is never served
/// from the cache.
#[test]
fn given_a_config_file_rewritten_within_one_timestamp_when_loading_settings_then_the_new_values_apply()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join(".omo/omo.json");
    let now = SystemTime::now();
    write_dated(&config, r#"{"formatOnMutation":{"timeoutMs":1111}}"#, now);
    assert_eq!(
        Settings::load(dir.path()).timeout,
        Duration::from_millis(1111)
    );
    write_dated(&config, r#"{"formatOnMutation":{"timeoutMs":2222}}"#, now);
    assert_eq!(
        Settings::load(dir.path()).timeout,
        Duration::from_millis(2222)
    );
}

/// One `git check-ignore` process answers for every file of the call.
#[cfg(unix)]
#[tokio::test]
async fn given_several_files_when_formatting_then_one_git_process_checks_them_all() {
    let project = Project::new();
    project.tool("gofmt", ADD_TWO);
    project.file("go.mod", "module m\n");
    project.file(".gitignore", "gen.go\n");
    for name in ["a.go", "gen.go", "b.go"] {
        project.file(name, "package m\n");
    }
    git_init(project.cwd());
    let host = project.host();
    let paths = json!({"paths": ["a.go", "gen.go", "b.go"]});
    let report = engine(Arc::clone(&host))
        .process(&project.request("write", paths, patient()))
        .await;
    assert_eq!(report.blocks.len(), 2, "{report:?}");
    assert!(report.blocks[0].contains("a.go"), "{report:?}");
    assert!(report.blocks[1].contains("b.go"), "{report:?}");
    assert_eq!(host.formatter_runs(), 2);
    assert_eq!(host.processes(), 3, "one git process, two formatter runs");
}

/// Git refuses a batch holding a file it cannot place; each file is then asked about alone, so
/// the ignored file next to it is still skipped.
#[cfg(unix)]
#[tokio::test]
async fn given_a_file_outside_the_repository_when_formatting_then_ignored_files_are_still_skipped()
{
    let project = Project::new();
    project.tool("gofmt", ADD_TWO);
    project.file("go.mod", "module m\n");
    project.file(".gitignore", "gen.go\n");
    project.file("a.go", "package m\n");
    project.file("gen.go", "package m\n");
    git_init(project.cwd());
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let outside = elsewhere.path().join("o.go");
    write(&outside, "package m\n");
    let host = project.host();
    let paths = json!({"paths": ["a.go", "gen.go", outside.to_string_lossy()]});
    let report = engine(Arc::clone(&host))
        .process(&project.request("write", paths, patient()))
        .await;
    assert_eq!(report.blocks.len(), 2, "{report:?}");
    assert!(
        report.blocks.iter().all(|block| !block.contains("gen.go")),
        "{report:?}"
    );
    assert_eq!(host.formatter_runs(), 2);
}

/// Makes `path` a named pipe.
#[cfg(unix)]
fn fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo");
    assert!(status.success());
}

/// A formatter whose run on `a.<ext>` ends only after another run has written the gate (a named
/// pipe), which the run on `b.<ext>` does: both runs end only when they are alive together.
#[cfg(unix)]
fn gate_formatter(gate: &Path, ext: &str) -> String {
    let gate = gate.display();
    format!(
        "for f; do last=$f; done\n\
         case \"$last\" in */a.{ext}) read -r _ < '{gate}';; esac\n\
         printf 'one\\ntwo\\n' >> \"$last\"\n\
         case \"$last\" in */b.{ext}) echo go > '{gate}';; esac"
    )
}

/// Files on different lanes are formatted at the same time and reported in file order, although
/// the formatter of the first one can only end after the second one has run.
#[cfg(unix)]
#[tokio::test]
async fn given_two_files_when_one_formatter_waits_for_the_other_then_both_run_at_once() {
    let project = Project::new();
    let gate = project.cwd().join("gate");
    fifo(&gate);
    project.tool("gofmt", &gate_formatter(&gate, "go"));
    project.file("go.mod", "module m\n");
    project.file("a.go", "package m\n");
    project.file("b.go", "package m\n");
    let config = Settings {
        timeout: Duration::from_secs(10),
        ..Settings::default()
    };
    let paths = json!({"paths": ["a.go", "b.go"]});
    let request = project.request("write", paths, config);
    let report = tokio::time::timeout(
        Duration::from_secs(60),
        engine(project.host()).process(&request),
    )
    .await
    .expect("finished");
    assert_eq!(report.blocks.len(), 2, "{report:?}");
    assert!(report.blocks[0].contains("a.go"), "{report:?}");
    assert!(report.blocks[1].contains("b.go"), "{report:?}");
}

/// rustfmt also formats the modules a file declares, so its runs never overlap: formatters that
/// wait for each other cannot both end, and each is killed at its timeout.
#[cfg(unix)]
#[tokio::test]
async fn given_two_rust_files_when_one_formatter_waits_for_the_other_then_the_runs_do_not_overlap()
{
    let project = Project::new();
    let gate = project.cwd().join("gate");
    fifo(&gate);
    project.tool("rustfmt", &gate_formatter(&gate, "rs"));
    project.file("Cargo.toml", "[package]\n");
    project.file("a.rs", "fn a() {}\n");
    project.file("b.rs", "fn b() {}\n");
    let config = Settings {
        timeout: Duration::from_millis(300),
        ..Settings::default()
    };
    let host = project.host();
    let paths = json!({"paths": ["a.rs", "b.rs"]});
    let report = engine(Arc::clone(&host))
        .process(&project.request("write", paths, config))
        .await;
    assert_eq!(host.formatter_runs(), 2);
    assert_eq!(report, FormatReport::default());
}

/// A file reported under two spellings is formatted twice, one run after the other.
#[cfg(unix)]
#[tokio::test]
async fn given_a_file_reported_twice_when_formatting_then_its_runs_follow_one_another() {
    let project = Project::new();
    project.tool("gofmt", ADD_TWO);
    project.file("go.mod", "module m\n");
    project.file("m.go", "package m\n");
    let host = project.host();
    let paths = json!({"paths": ["m.go", "./m.go"]});
    let report = engine(Arc::clone(&host))
        .process(&project.request("write", paths, patient()))
        .await;
    assert_eq!(host.formatter_runs(), 2);
    assert_eq!(report.blocks.len(), 2, "{report:?}");
    assert!(
        report.blocks.iter().all(|block| block.contains("+2/-0")),
        "{report:?}"
    );
}
