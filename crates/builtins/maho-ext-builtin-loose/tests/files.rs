use maho_ext_builtin_loose::files::collect_files;
use serde_json::json;

#[test]
fn executed_files_coalesce_operations_and_use_result_timestamp() {
    let branch = vec![
        json!({"type":"message","message":{"role":"assistant","content":[
            {"type":"toolCall","id":"r","name":"read","arguments":{"path":"a"}},
            {"type":"toolCall","id":"w","name":"write","arguments":{"path":"a"}},
            {"type":"toolCall","id":"e","name":"edit","arguments":{"path":"b"}},
            {"type":"toolCall","id":"unused","name":"read","arguments":{"path":"unexecuted"}}
        ]}}),
        json!({"type":"message","message":{"role":"toolResult","toolCallId":"r","timestamp":1}}),
        json!({"type":"message","message":{"role":"toolResult","toolCallId":"w","timestamp":3}}),
        json!({"type":"message","message":{"role":"toolResult","toolCallId":"e","timestamp":2}}),
    ];
    let files = collect_files(&branch);
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].path, "a");
    assert_eq!(files[0].last_timestamp, 3);
    assert_eq!(
        files[0]
            .operations
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["read", "write"]
    );
    assert_eq!(files[1].path, "b");
}

#[test]
fn native_picker_pages_opens_and_closes_without_finishing_on_selection() {
    use maho_ext_api::{CustomUiDone, Theme};
    use maho_ext_builtin_loose::files::FilePicker;
    use maho_tui::{components::select_list::SelectItem, tui::Component};
    use std::{
        cell::Cell,
        rc::Rc,
        sync::{Arc, Mutex},
    };
    let opened = Arc::new(Mutex::new(Vec::new()));
    let captured = opened.clone();
    let renders = Rc::new(Cell::new(0));
    let repaint = renders.clone();
    let closed = Rc::new(Cell::new(false));
    let finished = closed.clone();
    let done: CustomUiDone = Rc::new(move |_| finished.set(true));
    let items = (0..30)
        .map(|index| SelectItem {
            value: index.to_string(),
            label: format!("file{index}"),
            description: None,
        })
        .collect();
    let mut panel = FilePicker::new(
        "Files",
        items,
        Theme::default(),
        Rc::new(move || repaint.set(repaint.get() + 1)),
        done,
        Arc::new(move |index| captured.lock().expect("open").push(index)),
    );
    panel.handle_input("\x1b[C");
    panel.handle_input("\r");
    assert_eq!(*opened.lock().expect("open"), [15]);
    assert!(!closed.get());
    panel.handle_input("\x1b[D");
    panel.handle_input("\r");
    assert_eq!(*opened.lock().expect("open"), [15, 0]);
    panel.handle_input("\x1b");
    assert!(closed.get());
    assert_eq!(renders.get(), 5);
}

/// A directory with the files VS Code puts on `PATH` on Windows, and a project with its own `code.cmd`.
fn windows_code_install(script: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("root");
    for dir in ["VS Code bin", "project"] {
        std::fs::create_dir(root.path().join(dir)).expect("directory");
    }
    std::fs::write(root.path().join("VS Code bin/code"), "#!/bin/sh\n").expect("shell script");
    std::fs::write(root.path().join("VS Code bin/code.cmd"), script).expect("batch script");
    std::fs::write(
        root.path().join("project/code.cmd"),
        "@echo from the project\r\n",
    )
    .expect("project script");
    root
}

fn open_command_in(
    root: &std::path::Path,
    path: &str,
    windows: bool,
) -> Option<(String, Vec<String>)> {
    let bin = root.join("VS Code bin").into_os_string();
    maho_ext_builtin_loose::files::open_command(
        path,
        &maho_support::program::ProgramSearch {
            env: &|name| (name == "PATH").then(|| bin.clone()),
            cwd: &root.join("project"),
            windows,
        },
    )
}

#[test]
fn windows_open_passes_a_path_with_a_space_as_one_plain_argument() {
    let root = windows_code_install("");
    let (program, args) =
        open_command_in(root.path(), r"C:\a b\c d.txt", true).expect("open command");
    assert_eq!(
        std::path::PathBuf::from(program),
        root.path().join("VS Code bin").join("code.cmd")
    );
    assert_eq!(args, [r"C:\a b\c d.txt"]);
    assert_eq!(
        open_command_in(root.path(), "/a b/c&d.txt", false),
        Some(("code".into(), vec!["-g".into(), "/a b/c&d.txt".into()]))
    );
}

#[test]
fn windows_open_refuses_a_path_with_cmd_metacharacters() {
    let root = windows_code_install("");
    assert_eq!(open_command_in(root.path(), r"C:\a&calc.txt", true), None);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_code_script_receives_the_path_unchanged() {
    let root = windows_code_install("@echo off\r\necho [%~1][%~2]\r\n");
    let (program, args) =
        open_command_in(root.path(), r"C:\a b\c d.txt", true).expect("open command");
    let result = maho_ext_host::exec::exec_command(
        &program,
        &args,
        &root.path().join("project"),
        Default::default(),
    )
    .await;
    assert_eq!(result.code, 0, "{}", result.stderr);
    assert_eq!(result.stdout.trim(), r"[C:\a b\c d.txt][]");
}
