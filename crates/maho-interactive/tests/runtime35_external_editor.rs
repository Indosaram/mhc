use maho_interactive::external_editor::*;
use maho_support::ProgramSearch;
use std::ffi::OsString;
use std::path::Path;

fn words(command: &str, windows: bool) -> Vec<String> {
    split_editor_command(command, windows)
}

#[test]
fn quotes_group_the_words_of_an_editor_command() {
    for windows in [false, true] {
        assert_eq!(words("code --wait", windows), ["code", "--wait"]);
        assert_eq!(words("  code   --wait ", windows), ["code", "--wait"]);
        assert_eq!(
            words(r#""/opt/my editor/ed" --title="a b" """#, windows),
            ["/opt/my editor/ed", "--title=a b", ""]
        );
        assert_eq!(words("ed \"open", windows), ["ed", "\"open"]);
        assert!(words("  ", windows).is_empty());
    }
    assert_eq!(
        words(r#""C:\Program Files\Ed\" C:\x\ed.exe"#, true),
        [r"C:\Program Files\Ed\", r"C:\x\ed.exe"]
    );
    assert_eq!(words("'my ed' -w", false), ["my ed", "-w"]);
    assert_eq!(words("'my ed' -w", true), ["'my", "ed'", "-w"]);
}

#[test]
fn windows_editors_are_found_by_name_with_their_extension() {
    let directory = tempfile::tempdir().expect("directory");
    let programs = directory.path().join("my programs");
    std::fs::create_dir(&programs).expect("programs");
    // VS Code ships an extensionless shell script beside `code.cmd`.
    for name in ["code", "code.cmd", "my ed.exe"] {
        std::fs::write(programs.join(name), "").expect("program");
    }
    let path = programs.clone().into_os_string();
    let search = ProgramSearch {
        env: &|name: &str| (name == "PATH").then(|| path.clone()),
        cwd: directory.path(),
        windows: true,
    };
    let program = |command: &str| editor_program(command, &search).expect("a command");
    let file = |name: &str| OsString::from(programs.join(name));

    assert_eq!(
        program("code --wait"),
        (file("code.cmd"), vec!["--wait".to_owned()])
    );
    let whole = programs.join("my ed.exe").to_string_lossy().into_owned();
    assert_eq!(program(&whole), (file("my ed.exe"), Vec::new()));
    assert_eq!(
        program(&format!("\"{whole}\" -n")),
        (file("my ed.exe"), vec!["-n".to_owned()])
    );
    assert_eq!(
        program("missing -w"),
        (OsString::from("missing"), vec!["-w".to_owned()])
    );
    assert_eq!(editor_program(" ", &search), None);
}

/// An editor whose path has spaces, given without quotes: as `ed.cmd` without its extension on
/// Windows, as a script elsewhere.
fn editor_with_spaces(directory: &Path) -> String {
    let folder = directory.join("my editors");
    std::fs::create_dir(&folder).expect("folder");
    let editor = folder.join("my ed");
    #[cfg(windows)]
    std::fs::write(
        folder.join("my ed.cmd"),
        "@echo off\r\n>\"%~1\" echo edited\r\n",
    )
    .expect("script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&editor, "#!/bin/sh\necho edited > \"$1\"\n").expect("script");
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
    }
    editor.to_string_lossy().into_owned()
}

#[tokio::test]
async fn an_editor_path_with_spaces_starts_with_and_without_quotes() {
    let directory = tempfile::tempdir().expect("directory");
    let editor = editor_with_spaces(directory.path());
    for command in [editor.clone(), format!("\"{editor}\"")] {
        let path = directory.path().join("prompt text.md");
        std::fs::write(&path, "original").expect("prompt");
        assert_eq!(
            edit_file_in_external_editor(&command, &path)
                .await
                .expect("edit"),
            EditFileResult::Complete,
            "{command}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read").trim_end(),
            "edited"
        );
    }
}

#[tokio::test]
async fn external_editor_edits_private_prompt_and_cleans_directory() {
    let directory = tempfile::tempdir().expect("directory");
    let capture = directory.path().join("path");
    let (editor, script) = if cfg!(windows) {
        let script = directory.path().join("editor.js");
        std::fs::write(&script, "const fs=require('fs');fs.writeFileSync(process.argv[2],process.argv[3]);fs.writeFileSync(process.argv[3],'\\ufeffedited\\n');").expect("script");
        ("node", script)
    } else {
        let script = directory.path().join("editor.sh");
        std::fs::write(
            &script,
            "printf '%s' \"$2\" > \"$1\"\nprintf '\\357\\273\\277edited\\n' > \"$2\"\n",
        )
        .expect("script");
        ("/bin/sh", script)
    };
    let command = format!("{} {} {}", editor, script.display(), capture.display());
    let result = edit_in_external_editor(&command, "original")
        .await
        .expect("edit");
    assert_eq!(
        result,
        ExternalEditorResult::Complete {
            content: "edited".into()
        }
    );
    let path = std::fs::read_to_string(capture).expect("capture");
    assert!(
        !std::path::Path::new(&path)
            .parent()
            .expect("parent")
            .exists()
    );
}

#[tokio::test]
async fn external_editor_nonzero_exit_is_distinct_from_launch_failure() {
    let command = if cfg!(windows) {
        "node -e process.exit(1)"
    } else {
        "/usr/bin/false"
    };
    assert_eq!(
        edit_in_external_editor(command, "original")
            .await
            .expect("edit"),
        ExternalEditorResult::Failed { code: 1 }
    );
}

#[tokio::test]
async fn external_editor_can_clear_prompt() {
    let directory = tempfile::tempdir().expect("directory");
    let (editor, script) = if cfg!(windows) {
        let script = directory.path().join("editor.js");
        std::fs::write(
            &script,
            "const fs=require('fs');fs.writeFileSync(process.argv[2],'');",
        )
        .expect("script");
        ("node", script)
    } else {
        let script = directory.path().join("editor.sh");
        std::fs::write(&script, ": > \"$1\"\n").expect("script");
        ("/bin/sh", script)
    };
    let command = format!("{} {}", editor, script.display());
    assert_eq!(
        edit_in_external_editor(&command, "original")
            .await
            .expect("edit"),
        ExternalEditorResult::Complete {
            content: String::new()
        }
    );
}

#[tokio::test]
async fn nonexistent_editor_is_launch_failure() {
    let directory = tempfile::tempdir().expect("directory");
    let command = directory
        .path()
        .join("missing")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        edit_in_external_editor(&command, "original")
            .await
            .expect("edit"),
        ExternalEditorResult::LaunchFailed
    );
}

#[tokio::test]
async fn edit_file_keeps_changes_after_unsuccessful_editor() {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join("prompt.md");
    let (editor, script) = if cfg!(windows) {
        let script = directory.path().join("editor.js");
        std::fs::write(
            &script,
            "const fs=require('fs');fs.writeFileSync(process.argv[2],'edited');process.exit(7);",
        )
        .expect("script");
        ("node", script)
    } else {
        let script = directory.path().join("editor.sh");
        std::fs::write(&script, "printf edited > \"$1\"\nexit 7\n").expect("script");
        ("/bin/sh", script)
    };
    let command = format!("{} {}", editor, script.display());
    assert_eq!(
        edit_file_in_external_editor(&command, &path)
            .await
            .expect("edit"),
        EditFileResult::Exited { code: 7 }
    );
    assert_eq!(std::fs::read_to_string(path).expect("read"), "edited");
}
