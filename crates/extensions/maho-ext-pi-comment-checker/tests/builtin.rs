//! The builtin post-edit comment checker against fake checker programs.
#![cfg(unix)]

use maho_ext_api::*;
use maho_ext_pi_comment_checker::BuiltinCommentChecker;
use maho_ext_pi_comment_checker::builtin::{HOOK_STATUS, Locate, LocateFuture, enabled_in};
use maho_ext_pi_comment_checker::checker::provision::{
    FetchFuture, Locator, PinnedAsset, VERSION_MARKER, hex_digest,
};
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct Session;
impl ToolSessionManager for Session {
    fn session_id(&self) -> &str {
        "builtin-session"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl SessionManager for Session {
    fn get_entries(&self) -> Vec<SessionEntry> {
        Vec::new()
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        Vec::new()
    }
    fn get_leaf_id(&self) -> Option<String> {
        None
    }
    fn get_session_name(&self) -> Option<String> {
        None
    }
}
struct Registry;
impl ModelRegistry for Registry {
    fn get_all(&self) -> Vec<Model> {
        Vec::new()
    }
    fn get_available(&self) -> Vec<Model> {
        Vec::new()
    }
    fn find(&self, _: &str, _: &str) -> Option<Model> {
        None
    }
    fn has_configured_auth(&self, _: &Model) -> bool {
        false
    }
    fn get_api_key_for_provider<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}
#[derive(Default)]
struct Ui {
    notices: Mutex<Vec<(String, NotificationType)>>,
}
impl ExtensionUi for Ui {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, message: &str, kind: NotificationType) {
        self.notices
            .lock()
            .expect("notices")
            .push((message.to_owned(), kind));
    }
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("no custom UI".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

fn context(ui: Arc<Ui>, cwd: &Path, statuses: Arc<Mutex<Vec<String>>>) -> ExtensionContext {
    ExtensionContext {
        ui,
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: cwd.into(),
        agent_dir: cwd.join("agent"),
        session_manager: Arc::new(Session),
        model_registry: Arc::new(Registry),
        model: None,
        thinking_level: None,
        service_tier: None,
        effective_service_tier: None,
        scoped_models: Vec::new(),
        goal_store_file: None,
        loaded_extension_paths: Vec::new(),
        signal: None,
        steering_signal: None,
        is_idle_fn: Arc::new(|| true),
        wait_for_idle_fn: Arc::new(|| Box::pin(async {})),
        is_project_trusted_fn: Arc::new(|| true),
        is_compacting_fn: Arc::new(|| false),
        get_system_prompt_fn: Arc::new(String::new),
        get_system_prompt_options_fn: Arc::new(BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: Some(Arc::new(move |text: &str| {
            statuses.lock().expect("statuses").push(text.to_owned())
        })),
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    ui: Arc<Ui>,
    statuses: Arc<Mutex<Vec<String>>>,
    api: ExtensionApi,
    runs: PathBuf,
    binary: PathBuf,
}

/// A checker script that logs each stdin payload to `runs` and then behaves as `body` says.
fn fake_checker(dir: &Path, body: &str) -> (PathBuf, PathBuf) {
    let runs = dir.join("runs.log");
    let binary = dir.join("fake-comment-checker");
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\ncat >> '{}'\necho >> '{}'\n{body}\n",
            runs.display(),
            runs.display()
        ),
    )
    .expect("script");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    (binary, runs)
}

fn register(checker: BuiltinCommentChecker, dir: &Path) -> ExtensionApi {
    let runtime = ExtensionRuntime::default().registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new(
            "<builtin:comment-checker>",
            dir.to_path_buf(),
            SourceInfo::default(),
        ),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime,
    );
    checker.register(&mut api);
    api
}

fn fixed_locate(binary: PathBuf) -> Locate {
    Arc::new(move || -> LocateFuture {
        let binary = binary.clone();
        Box::pin(async move { Some(binary) })
    })
}

fn fixture(body: &str) -> Fixture {
    let dir = tempfile::tempdir().expect("dir");
    let (binary, runs) = fake_checker(dir.path(), body);
    let mut checker = BuiltinCommentChecker::from_env(false, Arc::new(|_: &Path| true));
    checker.locate = fixed_locate(binary.clone());
    let api = register(checker, dir.path());
    Fixture {
        ui: Arc::new(Ui::default()),
        statuses: Arc::new(Mutex::new(Vec::new())),
        api,
        runs,
        binary,
        dir,
    }
}

fn handlers(api: &ExtensionApi, kind: EventKind) -> Vec<ExtensionHandler> {
    api.registered
        .handlers
        .get(&kind)
        .cloned()
        .unwrap_or_default()
}

fn write_event(path: &str) -> ToolResultEvent {
    ToolResultEvent {
        tool_call_id: "call".into(),
        tool_name: "write".into(),
        input: json!({"path": path, "content": "// a comment\nfn main() {}\n"}),
        content: vec![ToolContent::text("Successfully wrote the file")],
        details: None,
        is_error: false,
        usage: None,
    }
}

impl Fixture {
    async fn emit(&self, event: ToolResultEvent) -> EventResult {
        let ctx = context(
            Arc::clone(&self.ui),
            self.dir.path(),
            Arc::clone(&self.statuses),
        );
        let handler = handlers(&self.api, EventKind::ToolResult)
            .pop()
            .expect("tool result handler");
        let mut event = ExtensionEvent::ToolResult(event);
        handler(&mut event, &ctx).await.expect("handler")
    }

    async fn turn_start(&self) {
        let ctx = context(
            Arc::clone(&self.ui),
            self.dir.path(),
            Arc::clone(&self.statuses),
        );
        for handler in handlers(&self.api, EventKind::TurnStart) {
            let mut event = ExtensionEvent::TurnStart {
                turn_index: 1,
                timestamp: 0,
            };
            handler(&mut event, &ctx).await.expect("turn start");
        }
    }

    fn run_count(&self) -> usize {
        std::fs::read_to_string(&self.runs)
            .map(|text| text.lines().filter(|line| !line.is_empty()).count())
            .unwrap_or(0)
    }
}

fn appended(result: &EventResult) -> Vec<String> {
    let EventResult::ToolResult(result) = result else {
        return Vec::new();
    };
    result
        .content
        .iter()
        .flatten()
        .skip(1)
        .filter_map(|block| match block {
            ToolContent::Text { text, .. } => Some(text.clone()),
            ToolContent::Image { .. } => None,
        })
        .collect()
}

#[tokio::test]
async fn given_comments_found_when_a_write_succeeds_then_one_block_names_the_file_and_message() {
    let fixture = fixture("printf 'C1\\r\\n' >&2\nexit 2");
    let result = fixture.emit(write_event("a.rs")).await;
    let blocks = appended(&result);
    assert_eq!(blocks.len(), 1);
    let absolute = fixture.dir.path().join("a.rs");
    assert!(
        blocks[0].contains(&absolute.display().to_string()),
        "{blocks:?}"
    );
    assert!(
        blocks[0].contains("\nC1") && !blocks[0].contains('\r'),
        "{blocks:?}"
    );
    assert_eq!(
        fixture.statuses.lock().expect("statuses").as_slice(),
        [HOOK_STATUS]
    );
}

#[tokio::test]
async fn given_feedback_in_a_turn_when_the_same_file_changes_again_then_it_waits_for_the_next_turn()
{
    let fixture = fixture("printf 'C1' >&2\nexit 2");
    let mut edit = write_event("a.rs");
    edit.tool_name = "edit".into();
    edit.input = json!({"path": "a.rs", "oldString": "x", "newString": "// y\nx"});
    assert_eq!(appended(&fixture.emit(edit.clone()).await).len(), 1);
    assert!(appended(&fixture.emit(edit.clone()).await).is_empty());
    assert_eq!(fixture.run_count(), 1);
    fixture.turn_start().await;
    assert_eq!(appended(&fixture.emit(edit).await).len(), 1);
    assert_eq!(fixture.run_count(), 2);
}

#[tokio::test]
async fn given_a_clean_check_when_a_write_succeeds_then_the_result_is_unchanged() {
    let fixture = fixture("exit 0");
    assert!(matches!(
        fixture.emit(write_event("a.rs")).await,
        EventResult::None
    ));
    assert_eq!(fixture.run_count(), 1);
}

#[tokio::test]
async fn given_a_passed_payload_when_it_is_written_again_then_the_checker_does_not_rerun() {
    let fixture = fixture("exit 0");
    assert!(matches!(
        fixture.emit(write_event("a.rs")).await,
        EventResult::None
    ));
    fixture.turn_start().await;
    assert!(matches!(
        fixture.emit(write_event("a.rs")).await,
        EventResult::None
    ));
    assert_eq!(fixture.run_count(), 1);
    let mut changed = write_event("a.rs");
    changed.input = json!({"path": "a.rs", "content": "fn main() {}\n"});
    fixture.emit(changed).await;
    fixture.emit(write_event("b.rs")).await;
    assert_eq!(fixture.run_count(), 3);
}

#[tokio::test]
async fn given_a_checker_failure_then_one_warning_and_the_checker_stays_off() {
    let fixture = fixture("printf 'boom\\nsecond-stderr-line' >&2\nexit 7");
    assert!(matches!(
        fixture.emit(write_event("a.rs")).await,
        EventResult::None
    ));
    let notices = fixture.ui.notices.lock().expect("notices").clone();
    assert_eq!(notices.len(), 1);
    let (message, kind) = &notices[0];
    assert!(matches!(kind, NotificationType::Warning));
    assert!(
        message.contains("code 7") && message.contains("boom"),
        "{message}"
    );
    assert!(
        message.contains(&fixture.binary.display().to_string()),
        "{message}"
    );
    assert!(!message.contains("second-stderr-line"), "{message}");
    assert!(matches!(
        fixture.emit(write_event("b.rs")).await,
        EventResult::None
    ));
    assert_eq!(fixture.run_count(), 1);
    assert_eq!(fixture.ui.notices.lock().expect("notices").len(), 1);
}

#[tokio::test]
async fn given_a_patch_that_adds_and_deletes_then_only_the_added_file_is_checked() {
    let fixture = fixture("exit 0");
    let event = ToolResultEvent {
        tool_call_id: "patch".into(),
        tool_name: "apply_patch".into(),
        input: json!({"input": "*** Begin Patch\n*** End Patch"}),
        content: vec![ToolContent::text("Done")],
        details: Some(json!({"files": [
            {"filePath": "x.ts", "before": "", "after": "// note\nexport {}\n", "type": "add"},
            {"filePath": "y.ts", "before": "old\n", "after": "", "type": "delete"}
        ]})),
        is_error: false,
        usage: None,
    };
    fixture.emit(event).await;
    let runs = std::fs::read_to_string(&fixture.runs).expect("runs");
    assert_eq!(fixture.run_count(), 1);
    assert!(runs.contains("x.ts") && !runs.contains("y.ts"), "{runs}");
}

#[tokio::test]
async fn given_a_patch_of_two_files_then_both_checks_run_at_once_and_blocks_keep_file_order() {
    let dir = tempfile::tempdir().expect("dir");
    let fifo = dir.path().join("handoff");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(made.success());
    // The check of a.rs finishes only after the check of b.rs has started, so it can pass only
    // when both run at once.
    let binary = dir.path().join("fake-comment-checker");
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\npayload=$(cat)\ncase \"$payload\" in\n*'\"a.rs\"'*) read line < '{fifo}'; printf A >&2;;\n*) printf 'go\\n' > '{fifo}'; printf B >&2;;\nesac\nexit 2\n",
            fifo = fifo.display()
        ),
    )
    .expect("script");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let mut checker = BuiltinCommentChecker::from_env(false, Arc::new(|_: &Path| true));
    checker.locate = fixed_locate(binary.clone());
    let fixture = Fixture {
        ui: Arc::new(Ui::default()),
        statuses: Arc::new(Mutex::new(Vec::new())),
        api: register(checker, dir.path()),
        runs: dir.path().join("unused.log"),
        binary,
        dir,
    };
    let event = ToolResultEvent {
        tool_call_id: "patch".into(),
        tool_name: "apply_patch".into(),
        input: json!({"input": "*** Begin Patch\n*** End Patch"}),
        content: vec![ToolContent::text("Done")],
        details: Some(json!({"files": [
            {"filePath": "a.rs", "before": "", "after": "// a\n", "type": "add"},
            {"filePath": "b.rs", "before": "", "after": "// b\n", "type": "add"}
        ]})),
        is_error: false,
        usage: None,
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), fixture.emit(event))
        .await
        .expect("both checks ran at once");
    let root = fixture.dir.path();
    assert_eq!(
        appended(&result),
        [
            format!("Comments added in {}:\nA", root.join("a.rs").display()),
            format!("Comments added in {}:\nB", root.join("b.rs").display()),
        ]
    );
}

#[tokio::test]
async fn given_an_error_result_then_the_program_never_starts() {
    let fixture = fixture("exit 2");
    let mut event = write_event("a.rs");
    event.is_error = true;
    assert!(matches!(fixture.emit(event).await, EventResult::None));
    assert_eq!(fixture.run_count(), 0);
    assert!(fixture.statuses.lock().expect("statuses").is_empty());
}

fn tar_gz_with(name: &str, contents: &[u8]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_path(name).expect("path");
    header.set_size(contents.len() as u64);
    header.set_mode(0o755);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_cksum();
    builder.append(&header, contents).expect("append");
    let tar = builder.into_inner().expect("tar");
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&tar).expect("gzip");
    encoder.finish().expect("gzip finish")
}

fn downloading_checker(
    dir: &Path,
    archive: Vec<u8>,
    fetches: Arc<AtomicUsize>,
) -> (BuiltinCommentChecker, Locator) {
    let sha256: &'static str = Box::leak(hex_digest(&archive).into_boxed_str());
    let locator = Locator {
        binary_env: None,
        legacy_env: None,
        exe_dir: Some(dir.join("exe")),
        path_env: None,
        home: Some(dir.join("home")),
        legacy_cache_root: Some(dir.join("cache")),
        platform: "linux".to_owned(),
        arch: "x64".to_owned(),
        offline: false,
        pins: vec![PinnedAsset {
            asset: "comment-checker_v0.8.0_linux_amd64.tar.gz",
            sha256,
        }],
        fetch: Arc::new(move |_url: String| -> FetchFuture {
            fetches.fetch_add(1, Ordering::SeqCst);
            let archive = archive.clone();
            Box::pin(async move { Ok(archive) })
        }),
        report: Arc::new(|_: &str| {}),
    };
    let mut checker = BuiltinCommentChecker::from_env(false, Arc::new(|_: &Path| true));
    let shared = locator.clone();
    checker.locate = Arc::new(move || -> LocateFuture {
        let locator = shared.clone();
        Box::pin(async move { locator.locate().await })
    });
    (checker, locator)
}

#[tokio::test]
async fn given_no_binary_when_the_first_edit_arrives_then_the_release_is_installed_and_runs() {
    let dir = tempfile::tempdir().expect("dir");
    let fetches = Arc::new(AtomicUsize::new(0));
    let script = b"#!/bin/sh\ncat > /dev/null\nprintf 'C9' >&2\nexit 2\n";
    let (checker, locator) = downloading_checker(
        dir.path(),
        tar_gz_with("comment-checker", script),
        Arc::clone(&fetches),
    );
    let fixture = Fixture {
        ui: Arc::new(Ui::default()),
        statuses: Arc::new(Mutex::new(Vec::new())),
        api: register(checker, dir.path()),
        runs: dir.path().join("unused.log"),
        binary: PathBuf::new(),
        dir,
    };
    let blocks = appended(&fixture.emit(write_event("a.rs")).await);
    assert_eq!(blocks.len(), 1);
    assert!(blocks[0].contains("C9"));
    let managed = locator.managed_dir().expect("managed");
    assert_eq!(
        std::fs::read_to_string(managed.join(VERSION_MARKER)).expect("marker"),
        "0.8.0\n"
    );
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn given_a_session_start_then_the_program_is_located_before_any_edit_and_an_edit_awaits_that_attempt()
 {
    let dir = tempfile::tempdir().expect("dir");
    let (binary, runs) = fake_checker(dir.path(), "exit 0");
    let calls = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let started = Arc::new(Mutex::new(Some(started_tx)));
    let gate = Arc::new(Mutex::new(Some(gate_rx)));
    let mut checker = BuiltinCommentChecker::from_env(false, Arc::new(|_: &Path| true));
    let (counted, located) = (Arc::clone(&calls), binary.clone());
    checker.locate = Arc::new(move || -> LocateFuture {
        counted.fetch_add(1, Ordering::SeqCst);
        if let Some(started) = started.lock().expect("started").take() {
            started.send(()).expect("test awaits the start");
        }
        let gate = gate.lock().expect("gate").take();
        let binary = located.clone();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.await.expect("gate opened");
            }
            Some(binary)
        })
    });
    let fixture = Fixture {
        ui: Arc::new(Ui::default()),
        statuses: Arc::new(Mutex::new(Vec::new())),
        api: register(checker, dir.path()),
        runs,
        binary,
        dir,
    };
    let ctx = context(
        Arc::clone(&fixture.ui),
        fixture.dir.path(),
        Arc::clone(&fixture.statuses),
    );
    for handler in handlers(&fixture.api, EventKind::SessionStart) {
        let mut event = ExtensionEvent::SessionStart(SessionStartEvent {
            sizes_only: false,
            reason: SessionReason::Startup,
            initial_model_provenance: None,
            previous_session_file: None,
            attended: None,
        });
        handler(&mut event, &ctx).await.expect("session start");
    }
    tokio::time::timeout(std::time::Duration::from_secs(10), started_rx)
        .await
        .expect("locate started in the background")
        .expect("start signal");
    let (result, ()) = tokio::join!(fixture.emit(write_event("a.rs")), async {
        gate_tx.send(()).expect("locate awaits the gate");
    });
    assert!(matches!(result, EventResult::None));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.run_count(), 1);
}

#[tokio::test]
async fn given_two_concurrent_edits_with_no_binary_then_one_download_happens() {
    let dir = tempfile::tempdir().expect("dir");
    let fetches = Arc::new(AtomicUsize::new(0));
    let script = b"#!/bin/sh\ncat > /dev/null\nexit 0\n";
    let (checker, _) = downloading_checker(
        dir.path(),
        tar_gz_with("comment-checker", script),
        Arc::clone(&fetches),
    );
    let api = register(checker, dir.path());
    let handler = handlers(&api, EventKind::ToolResult)
        .pop()
        .expect("handler");
    let ui = Arc::new(Ui::default());
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let first_ctx = context(Arc::clone(&ui), dir.path(), Arc::clone(&statuses));
    let second_ctx = context(ui, dir.path(), statuses);
    let mut first = ExtensionEvent::ToolResult(write_event("a.rs"));
    let mut second = ExtensionEvent::ToolResult(write_event("b.rs"));
    let (left, right) = tokio::join!(
        handler(&mut first, &first_ctx),
        handler(&mut second, &second_ctx)
    );
    left.expect("first");
    right.expect("second");
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
}

#[test]
fn given_the_user_port_or_the_off_switch_then_no_handler_is_registered() {
    let dir = tempfile::tempdir().expect("dir");
    let installed = register(
        BuiltinCommentChecker::from_env(true, Arc::new(|_: &Path| true)),
        dir.path(),
    );
    assert!(installed.registered.handlers.values().all(Vec::is_empty));
    let switched_off = register(
        BuiltinCommentChecker::from_env(false, Arc::new(|_: &Path| false)),
        dir.path(),
    );
    assert!(switched_off.registered.handlers.values().all(Vec::is_empty));
    let enabled = register(
        BuiltinCommentChecker::from_env(false, Arc::new(|_: &Path| true)),
        dir.path(),
    );
    assert_eq!(handlers(&enabled, EventKind::ToolResult).len(), 1);
}

#[test]
fn the_off_switch_reads_comment_checker_enabled() {
    assert!(enabled_in(&json!({})));
    assert!(enabled_in(&json!({"comment_checker": {"enabled": true}})));
    assert!(!enabled_in(&json!({"comment_checker": {"enabled": false}})));
}
