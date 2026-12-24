use std::collections::BTreeMap;
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The commands, native clipboard and terminal every clipboard function works through (senpi
/// `runClipboardCommand` and `getNativeClipboard`), injectable so the order of the backends can be
/// tested without a desktop. A native answer is `None` when there is no native helper.
pub trait ClipboardIo: Send + Sync {
    fn run_command<'a>(
        &'a self,
        command: &'a str,
        args: &'a [&'a str],
        options: ClipboardCommandOptions<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<u8>>> + Send + 'a>>;
    fn native_image(&self) -> Option<Result<Option<Vec<u8>>, String>>;
    fn native_text(&self) -> Option<Result<Option<String>, String>>;
    fn native_file_paths(&self) -> Option<Result<Option<Vec<String>>, String>>;
    fn set_native_text(&self, text: &str) -> Option<Result<(), String>>;
    fn stdout_is_terminal(&self) -> bool;
    fn is_wsl(&self, env: &BTreeMap<String, String>) -> bool {
        let env = env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        maho_tui::wsl_session::is_wsl_session(&env, "linux", std::path::Path::new("/proc/version"))
    }
}

/// [`ClipboardIo`] of this process.
pub struct ProcessClipboardIo;

impl ClipboardIo for ProcessClipboardIo {
    fn run_command<'a>(
        &'a self,
        command: &'a str,
        args: &'a [&'a str],
        options: ClipboardCommandOptions<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<u8>>> + Send + 'a>> {
        Box::pin(run_clipboard_command(command, args, options))
    }
    fn native_image(&self) -> Option<Result<Option<Vec<u8>>, String>> {
        maho_tui::native_platform::get_native_clipboard().map(|clipboard| clipboard.get_image())
    }
    fn native_text(&self) -> Option<Result<Option<String>, String>> {
        maho_tui::native_platform::get_native_clipboard().map(|clipboard| clipboard.get_text())
    }
    fn native_file_paths(&self) -> Option<Result<Option<Vec<String>>, String>> {
        maho_tui::native_platform::get_native_clipboard()
            .map(|clipboard| clipboard.get_file_paths())
    }
    fn set_native_text(&self, text: &str) -> Option<Result<(), String>> {
        maho_tui::native_platform::get_native_clipboard()?.set_text(text)
    }
    fn stdout_is_terminal(&self) -> bool {
        std::io::IsTerminal::is_terminal(&std::io::stdout())
    }
}

/// The environment the clipboard backends are chosen from.
pub fn clipboard_env() -> BTreeMap<String, String> {
    maho_support::utf8_env().into_iter().collect()
}

/// The Windows spelling of a path inside WSL.
pub(super) async fn wsl_windows_path(io: &dyn ClipboardIo, path: &str) -> Option<String> {
    let output = io
        .run_command(
            "wslpath",
            &["-w", path],
            ClipboardCommandOptions {
                timeout_ms: Some(1000),
                ..Default::default()
            },
        )
        .await?;
    let path = String::from_utf8_lossy(&output).trim().to_owned();
    (!path.is_empty()).then_some(path)
}

/// Runs a Windows PowerShell script; from WSL it starts through interop.
pub(super) async fn run_powershell(io: &dyn ClipboardIo, script: &str) -> Option<Vec<u8>> {
    io.run_command(
        "powershell.exe",
        &["-NoProfile", "-Command", script],
        ClipboardCommandOptions {
            timeout_ms: Some(5000),
            ..Default::default()
        },
    )
    .await
}

/// `value` as a single-quoted PowerShell literal.
pub(super) fn powershell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[derive(Default)]
pub struct ClipboardCommandOptions<'a> {
    pub input: Option<&'a str>,
    pub timeout_ms: Option<u64>,
    pub max_buffer_bytes: Option<usize>,
}
pub async fn run_clipboard_command(
    command: &str,
    args: &[&str],
    options: ClipboardCommandOptions<'_>,
) -> Option<Vec<u8>> {
    let mut child = tokio::process::Command::new(command)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(if options.input.is_some() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let mut stdout = child.stdout.take();
    let input = options.input;
    let maximum = options.max_buffer_bytes.unwrap_or(50 * 1024 * 1024);
    let operation = async {
        let write = async {
            if let Some(input) = input {
                let _ = stdin.write_all(input.as_bytes()).await;
            }
            drop(stdin);
        };
        let read = async {
            let mut bytes = Vec::new();
            if let Some(stdout) = stdout.as_mut() {
                stdout
                    .take(maximum as u64 + 1)
                    .read_to_end(&mut bytes)
                    .await
                    .ok()?;
                if bytes.len() > maximum {
                    return None;
                }
            }
            Some(bytes)
        };
        let ((), bytes) = tokio::join!(write, read);
        let bytes = bytes?;
        child.wait().await.ok()?.success().then_some(bytes)
    };
    tokio::time::timeout(
        std::time::Duration::from_millis(options.timeout_ms.unwrap_or(3000)),
        operation,
    )
    .await
    .ok()
    .flatten()
}
