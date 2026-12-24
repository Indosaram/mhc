use maho_support::{ProgramSearch, find_program, spawn_program};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalEditorResult {
    Complete { content: String },
    Failed { code: i32 },
    LaunchFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditFileResult {
    Complete,
    Exited { code: i32 },
    LaunchFailed,
}

/// Splits an editor command into words. Quotes group words, and a quote that is never closed is an
/// ordinary character. A backslash is always one too, and so is `'` on Windows, as in cmd.exe.
pub fn split_editor_command(command: &str, windows: bool) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut rest = command.chars();
    while let Some(ch) = rest.next() {
        if ch.is_whitespace() {
            words.extend(word.take());
            continue;
        }
        let word = word.get_or_insert_default();
        let is_quote = ch == '"' || (ch == '\'' && !windows);
        if is_quote && let Some((quoted, after)) = rest.as_str().split_once(ch) {
            word.push_str(quoted);
            rest = after.chars();
        } else {
            word.push(ch);
        }
    }
    words.extend(word);
    words
}

/// The program to start for an editor command, and its arguments. A command that is the path of a
/// program as a whole may contain spaces without quotes. `None` when the command is blank.
pub fn editor_program(
    command: &str,
    search: &ProgramSearch<'_>,
) -> Option<(OsString, Vec<String>)> {
    let command = command.trim();
    if find_program(command, search).is_some() {
        return Some((spawn_program(command, search), Vec::new()));
    }
    let mut words = split_editor_command(command, search.windows).into_iter();
    let program = words.next()?;
    Some((spawn_program(&program, search), words.collect()))
}

/// What to tell the user when an editor ran but did not end with success; `outcome` says what
/// happened to the text it was editing.
pub fn editor_exit_message(command: &str, code: i32, outcome: &str) -> String {
    format!("\"{command}\" exited with code {code}; {outcome}.")
}

fn launch_editor(command: &str, path: &Path) -> io::Result<EditFileResult> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let search = ProgramSearch {
        env: &|name: &str| std::env::var_os(name),
        cwd: &cwd,
        windows: cfg!(windows),
    };
    let Some((program, args)) = editor_program(command, &search) else {
        return Ok(EditFileResult::LaunchFailed);
    };
    let mut child = Command::new(program);
    child
        .args(args)
        .arg(path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let mut child = match child.spawn() {
        Ok(child) => child,
        Err(_) => return Ok(EditFileResult::LaunchFailed),
    };
    let status = child.wait()?;
    Ok(if status.success() {
        EditFileResult::Complete
    } else {
        EditFileResult::Exited {
            code: status.code().unwrap_or(-1),
        }
    })
}

pub async fn edit_file_in_external_editor(
    command: &str,
    path: &Path,
) -> io::Result<EditFileResult> {
    let command = command.to_owned();
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || launch_editor(&command, &path))
        .await
        .map_err(io::Error::other)?
}

pub async fn edit_in_external_editor(
    command: &str,
    content: &str,
) -> io::Result<ExternalEditorResult> {
    let directory = tempfile::Builder::new().prefix("pi-editor-").tempdir()?;
    let path = directory.path().join("prompt.md");
    std::fs::write(&path, content)?;
    writeln!(
        io::stdout(),
        "Launching external editor: {command}\nPi will resume when the editor exits."
    )?;
    match edit_file_in_external_editor(command, &path).await? {
        EditFileResult::LaunchFailed => Ok(ExternalEditorResult::LaunchFailed),
        EditFileResult::Exited { code } => Ok(ExternalEditorResult::Failed { code }),
        EditFileResult::Complete => {
            let content = std::fs::read_to_string(path)?;
            let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
            Ok(ExternalEditorResult::Complete {
                content: content.strip_suffix('\n').unwrap_or(content).to_owned(),
            })
        }
    }
}
