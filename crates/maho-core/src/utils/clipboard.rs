//! The one clipboard of the product: text copies, text and file reads. Images are in
//! `clipboard_image`.

use super::clipboard_command::{
    ClipboardCommandOptions, ClipboardIo, ProcessClipboardIo, clipboard_env, powershell_literal,
    run_powershell, wsl_windows_path,
};
use maho_tui::native_platform::node_platform;
use std::collections::BTreeMap;
use std::io::Write;

const TEXT_TIMEOUT_MS: u64 = 5000;
const MAX_OSC52_ENCODED_LENGTH: usize = 100_000;

/// A copy that was started. The caller writes [`TextCopy::osc52`] to the terminal, on the render
/// loop when there is one.
#[derive(Debug, PartialEq, Eq)]
pub enum TextCopy {
    /// The system clipboard took the text. A terminal gets it as well: it may be watched from
    /// another machine, whose clipboard is not this one (senpi #6108).
    Copied { osc52: Option<String> },
    /// Only the terminal was asked to copy, and terminals do not confirm it.
    SentToTerminal { osc52: String, notice: String },
}

impl TextCopy {
    pub fn osc52(&self) -> Option<&str> {
        match self {
            Self::Copied { osc52 } => osc52.as_deref(),
            Self::SentToTerminal { osc52, .. } => Some(osc52),
        }
    }

    /// What to tell the user instead of a success message.
    pub fn notice(&self) -> Option<&str> {
        match self {
            Self::Copied { .. } => None,
            Self::SentToTerminal { notice, .. } => Some(notice),
        }
    }
}

fn present(env: &BTreeMap<String, String>, name: &str) -> bool {
    env.get(name).is_some_and(|value| !value.is_empty())
}

type Command = (&'static str, &'static [&'static str]);

/// The Linux clipboard tools the session can have, in the order they are tried.
fn linux_commands(env: &BTreeMap<String, String>, read: bool) -> Vec<Command> {
    let mut commands: Vec<Command> = Vec::new();
    if present(env, "TERMUX_VERSION") {
        commands.push(if read {
            ("termux-clipboard-get", &[])
        } else {
            ("termux-clipboard-set", &[])
        });
    }
    if present(env, "WAYLAND_DISPLAY") {
        commands.push(if read {
            ("wl-paste", &["--no-newline", "--type", "text"])
        } else {
            ("wl-copy", &[])
        });
    }
    if present(env, "DISPLAY") {
        if read {
            commands.push(("xclip", &["-selection", "clipboard", "-out"]));
            commands.push(("xsel", &["--clipboard", "--output"]));
        } else {
            commands.push(("xclip", &["-selection", "clipboard"]));
            commands.push(("xsel", &["--clipboard", "--input"]));
        }
    }
    commands
}

/// senpi `readClipboardText` for this process.
pub async fn read_clipboard_text() -> Option<String> {
    read_clipboard_text_with(&clipboard_env(), node_platform(), &ProcessClipboardIo).await
}

pub async fn read_clipboard_text_with(
    env: &BTreeMap<String, String>,
    platform: &str,
    io: &dyn ClipboardIo,
) -> Option<String> {
    if platform == "linux" {
        for (command, args) in linux_commands(env, true) {
            let options = ClipboardCommandOptions {
                timeout_ms: Some(TEXT_TIMEOUT_MS),
                ..Default::default()
            };
            if let Some(bytes) = io.run_command(command, args, options).await {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                return (!text.is_empty()).then_some(text);
            }
        }
    }
    io.native_text()?
        .ok()
        .flatten()
        .filter(|text| !text.is_empty())
}

/// senpi `readClipboardFilePaths`: the files a file manager copied, where the native clipboard
/// reports them (Finder). A path with control characters is refused: it would reach the terminal.
pub fn read_clipboard_file_paths(io: &dyn ClipboardIo) -> Result<Option<Vec<String>>, String> {
    let paths = io.native_file_paths().transpose()?.flatten();
    let paths = paths.filter(|paths| !paths.is_empty());
    if paths
        .iter()
        .flatten()
        .any(|path| path.contains(char::is_control))
    {
        return Err("Clipboard file path contains control characters".to_owned());
    }
    Ok(paths)
}

/// The OSC 52 copy of `text`, unless it is over the size terminals accept.
pub fn osc52_sequence(text: &str) -> Option<String> {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    (encoded.len() <= MAX_OSC52_ENCODED_LENGTH).then(|| format!("\x1b]52;c;{encoded}\x07"))
}

/// senpi `copyToClipboard` for this process.
pub async fn copy_text(text: &str) -> Result<TextCopy, String> {
    copy_text_with(text, &clipboard_env(), node_platform(), &ProcessClipboardIo).await
}

/// senpi `copyToClipboard`. The system clipboard comes first, so the terminal cannot race it.
///
/// DIVERGENCE: with a terminal, a copy no tool took is sent to it even when there is a display
/// (senpi fails there, #9618), and the result says that nothing confirmed it. Without a terminal no
/// OSC 52 is produced: standard output may be a pipe or an RPC stream.
pub async fn copy_text_with(
    text: &str,
    env: &BTreeMap<String, String>,
    platform: &str,
    io: &dyn ClipboardIo,
) -> Result<TextCopy, String> {
    let copied = copy_to_system(text, env, platform, io).await;
    let terminal = io.stdout_is_terminal();
    let osc52 = if terminal { osc52_sequence(text) } else { None };
    if copied {
        return Ok(TextCopy::Copied { osc52 });
    }
    let hint = unavailable_hint(env, platform);
    match osc52 {
        Some(osc52) => Ok(TextCopy::SentToTerminal {
            osc52,
            notice: format!("Sent to the terminal clipboard; if paste is empty, {hint}"),
        }),
        None if terminal => Err(format!(
            "Clipboard unavailable: the text exceeds the OSC 52 size limit; {hint}"
        )),
        None => Err(format!("Clipboard unavailable: {hint}")),
    }
}

/// Whether the system clipboard confirmed the copy.
async fn copy_to_system(
    text: &str,
    env: &BTreeMap<String, String>,
    platform: &str,
    io: &dyn ClipboardIo,
) -> bool {
    // The Linux native helper only reads.
    if platform != "linux" && io.set_native_text(text).is_some_and(|set| set.is_ok()) {
        return true;
    }
    let commands: Vec<Command> = match platform {
        "win32" => return copy_with_powershell(text, false, io).await,
        "darwin" => vec![("pbcopy", &[])],
        _ => linux_commands(env, false),
    };
    for (command, args) in commands {
        let options = ClipboardCommandOptions {
            input: Some(text),
            timeout_ms: Some(TEXT_TIMEOUT_MS),
            ..Default::default()
        };
        if io.run_command(command, args, options).await.is_some() {
            return true;
        }
    }
    platform == "linux" && io.is_wsl(env) && copy_with_powershell(text, true, io).await
}

/// senpi `copyViaWindowsClipboard`: PowerShell reads the text from a private file, because
/// `clip.exe` and PowerShell decode piped bytes with the console code page, which breaks
/// everything outside ASCII. The file is removed when the copy ends, also when it is cancelled.
///
/// DIVERGENCE: senpi still pipes to `clip` on Windows, and prefers OSC 52 in Windows Terminal.
async fn copy_with_powershell(text: &str, wsl: bool, io: &dyn ClipboardIo) -> bool {
    let Some(file) = private_text_file(text) else {
        return false;
    };
    let Some(path) = file.to_str() else {
        return false;
    };
    let path = if wsl {
        match wsl_windows_path(io, path).await {
            Some(path) => path,
            None => return false,
        }
    } else {
        path.to_owned()
    };
    let script = format!(
        "$ErrorActionPreference = 'Stop'; Set-Clipboard -Value ([System.IO.File]::ReadAllText({}, [System.Text.Encoding]::UTF8))",
        powershell_literal(&path)
    );
    run_powershell(io, &script).await.is_some()
}

/// The file is closed: Windows refuses to share one that is open for writing.
fn private_text_file(text: &str) -> Option<tempfile::TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix("mhc-clip-")
        .suffix(".txt")
        .tempfile()
        .ok()?;
    file.write_all(text.as_bytes()).ok()?;
    Some(file.into_temp_path())
}

/// What makes copying work on this system, to follow "Clipboard unavailable:" or "if paste is
/// empty,".
fn unavailable_hint(env: &BTreeMap<String, String>, platform: &str) -> &'static str {
    let remote = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "MOSH_CONNECTION"]
        .into_iter()
        .any(|name| present(env, name));
    if platform != "linux" {
        "check that this session can use the system clipboard"
    } else if present(env, "TERMUX_VERSION") {
        "install the Termux:API app and the `termux-api` package"
    } else if present(env, "WAYLAND_DISPLAY") {
        "install `wl-clipboard` (`wl-copy`) or check Wayland access"
    } else if present(env, "DISPLAY") {
        "install `xclip` or `xsel`, or check X11 access"
    } else if remote {
        "use a terminal that accepts OSC 52 copies"
    } else {
        "install `wl-clipboard` or `xclip`, or use a terminal that accepts OSC 52 copies"
    }
}
