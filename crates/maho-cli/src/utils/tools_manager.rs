use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};
#[derive(Clone, Copy)]
pub enum Tool {
    Fd,
    Rg,
}
impl Tool {
    pub const fn binary(self) -> &'static str {
        match self {
            Self::Fd => "fd",
            Self::Rg => "rg",
        }
    }
    pub const fn repo(self) -> &'static str {
        match self {
            Self::Fd => "sharkdp/fd",
            Self::Rg => "BurntSushi/ripgrep",
        }
    }
    /// The release mhc installs.
    pub const fn version(self) -> &'static str {
        match self {
            Self::Fd => "10.5.2",
            Self::Rg => "16.0.0",
        }
    }
}
/// SHA-256 of every fd/rg release archive mhc may install, keyed by asset name. Bumping
/// `Tool::version` needs new rows here; an archive without a row is never installed.
const ASSET_SHA256: [(&str, &str); 12] = [
    (
        "fd-v10.5.2-aarch64-apple-darwin.tar.gz",
        "81bf98a16d3d7230e4a9123fcede243d71ea31a577113476ed43f1cdf4773162",
    ),
    (
        "fd-v10.5.2-aarch64-pc-windows-msvc.zip",
        "0ee570ad513e6e1909642dbd79bf7177cf3457652e912c27726582c0f49df86e",
    ),
    (
        "fd-v10.5.2-aarch64-unknown-linux-musl.tar.gz",
        "63ea52cb31586e6d98efa2f06d73d542f16c7d0c4af0f07b579aaf9714cf907a",
    ),
    (
        "fd-v10.5.2-x86_64-apple-darwin.tar.gz",
        "0f02e6000a8c896cd254cf4dccc7da1e604e77a32c6783609eed5e4cb07785e3",
    ),
    (
        "fd-v10.5.2-x86_64-pc-windows-msvc.zip",
        "7edac75ef96b7e9a01ebb251a21ee86ea365a09adcfb865f1ec3346a906153b6",
    ),
    (
        "fd-v10.5.2-x86_64-unknown-linux-musl.tar.gz",
        "7e2d07fa2b8807642aaec67b7e2972a9fbe4db26fcb340a7372392db42b26694",
    ),
    (
        "ripgrep-16.0.0-aarch64-apple-darwin.tar.gz",
        "5a145656d5067144001bfce6648767fd3254599aa736f1ffdb7fb907760b8ca1",
    ),
    (
        "ripgrep-16.0.0-aarch64-pc-windows-msvc.zip",
        "3302ede09745d33ca2b287bf3c6434c54cb35c3b408a7d3a265939961add5a1a",
    ),
    (
        "ripgrep-16.0.0-aarch64-unknown-linux-musl.tar.gz",
        "374f1886be881e8e8683d7107278f7af1b6017fda75eb97de71f5783f42b0110",
    ),
    (
        "ripgrep-16.0.0-x86_64-apple-darwin.tar.gz",
        "aa9183b0e0bfac03c5818895ad18b75001c402d230063898abfe5a58cd413caa",
    ),
    (
        "ripgrep-16.0.0-x86_64-pc-windows-msvc.zip",
        "f418ae83e63046a94a7b5f3a44bf3a169f66e689164856ecee02547131c73931",
    ),
    (
        "ripgrep-16.0.0-x86_64-unknown-linux-musl.tar.gz",
        "54268ab4643c00a290a29b0086066d64b3f56236dd805ec64629a86f9bd29fd0",
    ),
];
pub fn asset_name(tool: Tool, platform: &str, architecture: &str) -> Option<String> {
    let arch = if architecture == "arm64" {
        "aarch64"
    } else {
        "x86_64"
    };
    let (target, extension) = match platform {
        "darwin" => ("apple-darwin", "tar.gz"),
        "linux" => ("unknown-linux-musl", "tar.gz"),
        "win32" => ("pc-windows-msvc", "zip"),
        _ => return None,
    };
    let prefix = match tool {
        Tool::Fd => "fd-v",
        Tool::Rg => "ripgrep-",
    };
    Some(format!(
        "{prefix}{}-{arch}-{target}.{extension}",
        tool.version()
    ))
}
pub fn asset_sha256(asset: &str) -> Option<&'static str> {
    ASSET_SHA256
        .iter()
        .find(|(name, _)| *name == asset)
        .map(|(_, sha256)| *sha256)
}
pub fn get_tool_path_in(
    tool: Tool,
    bin: &Path,
    env: &BTreeMap<String, String>,
    platform: &str,
) -> Option<String> {
    let local = bin.join(format!(
        "{}{}",
        tool.binary(),
        if platform == "win32" { ".exe" } else { "" }
    ));
    if local.exists() {
        return Some(local.to_string_lossy().into_owned());
    }
    let names: &[&str] = match tool {
        Tool::Fd => &["fd", "fdfind"],
        Tool::Rg => &["rg"],
    };
    let path = env.get("PATH")?;
    let separator = if platform == "win32" { ';' } else { ':' };
    for name in names {
        let mut candidates = vec![(*name).to_owned()];
        if platform == "win32" {
            for extension in env
                .get("PATHEXT")
                .map_or(".COM;.EXE;.BAT;.CMD", String::as_str)
                .split(';')
                .filter(|extension| !extension.is_empty())
            {
                candidates.push(format!("{name}{}", extension.to_lowercase()));
            }
        }
        for directory in path
            .split(separator)
            .filter(|directory| !directory.is_empty())
        {
            for candidate in &candidates {
                if let Ok(metadata) = std::fs::metadata(Path::new(directory).join(candidate))
                    && metadata.is_file()
                {
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        metadata.permissions().mode() & 0o111 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = false;
                    if platform == "win32" || executable {
                        return Some((*name).to_owned());
                    }
                }
            }
        }
    }
    None
}
pub fn get_tool_path(tool: Tool) -> Option<String> {
    get_tool_path_in(
        tool,
        Path::new(&crate::config::get_bin_dir()),
        &std::env::vars().collect(),
        if cfg!(windows) {
            "win32"
        } else if cfg!(target_os = "macos") {
            "darwin"
        } else {
            std::env::consts::OS
        },
    )
}
/// One HTTP request the tool installer makes (senpi `fetchWithRetry(url, init, { timeoutMs })`).
pub struct ToolFetchRequest {
    pub url: String,
    pub timeout_ms: u64,
}
pub type ToolFetchError = Box<dyn std::error::Error + Send + Sync>;
pub type ToolFetchBody = futures::stream::BoxStream<'static, Result<Vec<u8>, ToolFetchError>>;
pub struct ToolFetchResponse {
    pub status: u16,
    pub body: ToolFetchBody,
}
/// The HTTP seam under `downloadTool` (upstream tests stub the global `fetch`).
pub trait ToolFetch: Send + Sync {
    fn fetch(
        &self,
        request: ToolFetchRequest,
    ) -> futures::future::BoxFuture<'_, Result<ToolFetchResponse, ToolFetchError>>;
}
/// Production fetch: reqwest through `management_http::fetch_with_retry`.
pub struct ReqwestToolFetch;
impl ToolFetch for ReqwestToolFetch {
    fn fetch(
        &self,
        request: ToolFetchRequest,
    ) -> futures::future::BoxFuture<'_, Result<ToolFetchResponse, ToolFetchError>> {
        Box::pin(async move {
            let client = maho_ai::utils::http_client::client();
            let built = client
                .get(&request.url)
                .build()
                .map_err(|error| error.to_string())?;
            let response = super::management_http::fetch_with_retry(
                &client,
                built,
                None,
                super::management_http::FetchRetryOptions {
                    timeout_ms: Some(request.timeout_ms),
                    ..Default::default()
                },
            )
            .await?;
            let status = response.status().as_u16();
            use futures::StreamExt;
            let body = futures::stream::unfold(Some(response), |response| async move {
                let mut response = response?;
                match response.chunk().await {
                    Ok(Some(chunk)) => Some((Ok(chunk.to_vec()), Some(response))),
                    Ok(None) => None,
                    Err(error) => Some((Err(ToolFetchError::from(error.to_string())), None)),
                }
            })
            .boxed();
            Ok::<_, ToolFetchError>(ToolFetchResponse { status, body })
        })
    }
}
async fn extraction_command(command: &str, args: &[&str]) -> Result<(), String> {
    let output = tokio::process::Command::new(command)
        .args(args)
        .output()
        .await
        .map_err(|error| format!("{command}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let message = if !stderr.trim().is_empty() {
        stderr.trim().to_owned()
    } else if !stdout.trim().is_empty() {
        stdout.trim().to_owned()
    } else {
        format!(
            "exit status {}",
            output
                .status
                .code()
                .map_or("unknown".to_owned(), |code| code.to_string())
        )
    };
    Err(format!("{command}: {message}"))
}
pub async fn install_archive(
    archive: &Path,
    bin: &Path,
    binary_name: &str,
    asset: &str,
    platform: &str,
) -> Result<String, String> {
    let extract = tempfile::Builder::new()
        .prefix(&format!("extract_tmp_{binary_name}_"))
        .tempdir_in(bin)
        .map_err(|error| error.to_string())?;
    let archive_text = archive.to_string_lossy();
    let destination = extract.path().to_string_lossy();
    let extraction = async {
        if asset.ends_with(".tar.gz") { return extraction_command("tar", &["xzf", &archive_text, "-C", &destination]).await; }
        if !asset.ends_with(".zip") { return Err(format!("Unsupported archive format: {asset}")); }
        let mut failures = Vec::new();
        if platform == "win32" {
            let system_tar = std::env::var("SystemRoot").or_else(|_| std::env::var("WINDIR")).ok().map(|root| Path::new(&root).join("System32/tar.exe")).filter(|path| path.exists());
            let command = system_tar.as_ref().map_or("tar.exe".into(), |path| path.to_string_lossy());
            match extraction_command(&command, &["xf", &archive_text, "-C", &destination]).await { Ok(()) => return Ok(()), Err(error) => failures.push(error) }
            let script = "& { param($archive, $destination) $ErrorActionPreference = 'Stop'; Expand-Archive -LiteralPath $archive -DestinationPath $destination -Force }";
            match extraction_command("powershell.exe", &["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script, &archive_text, &destination]).await { Ok(()) => return Ok(()), Err(error) => failures.push(error) }
        } else {
            match extraction_command("unzip", &["-q", &archive_text, "-d", &destination]).await { Ok(()) => return Ok(()), Err(error) => failures.push(error) }
            match extraction_command("tar", &["xf", &archive_text, "-C", &destination]).await { Ok(()) => return Ok(()), Err(error) => failures.push(error) }
        }
        Err(failures.join("; "))
    }.await;
    let result = async {
        extraction.map_err(|error| format!("Failed to extract {asset}: {error}"))?;
        let stem = asset
            .strip_suffix(".tar.gz")
            .or_else(|| asset.strip_suffix(".zip"))
            .unwrap_or(asset);
        let candidates = [
            extract.path().join(stem).join(binary_name),
            extract.path().join(binary_name),
        ];
        let found = candidates.into_iter().find(|path| path.exists());
        // The fallback walk over the extracted tree blocks; keep it (and the move it feeds) off the runtime threads.
        let root = extract.path().to_path_buf();
        let binary = bin.join(binary_name);
        let binary_name = binary_name.to_owned();
        #[cfg(unix)]
        let platform = platform.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut found = found;
            if found.is_none() {
                let mut stack = vec![root.clone()];
                while let Some(directory) = stack.pop() {
                    for entry in std::fs::read_dir(directory).map_err(|error| error.to_string())? {
                        let entry = entry.map_err(|error| error.to_string())?;
                        let kind = entry.file_type().map_err(|error| error.to_string())?;
                        if kind.is_file() && entry.file_name() == binary_name.as_str() {
                            found = Some(entry.path());
                            break;
                        }
                        if kind.is_dir() {
                            stack.push(entry.path());
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
            }
            let found = found.ok_or_else(|| {
                format!(
                    "Binary not found in archive: expected {binary_name} under {}",
                    root.display()
                )
            })?;
            std::fs::rename(found, &binary).map_err(|error| error.to_string())?;
            #[cfg(unix)]
            if platform != "win32" {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
                    .map_err(|error| error.to_string())?;
            }
            Ok::<String, String>(binary.to_string_lossy().into_owned())
        })
        .await
        .map_err(|error| error.to_string())?
    }
    .await;
    let cleanup = std::fs::remove_file(archive);
    if let Err(error) = cleanup
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error.to_string());
    }
    result
}
// SAFETY-DIVERGENCE(packages/coding-agent/src/utils/tools-manager.ts): installs whatever archive the
// latest GitHub release serves; mhc installs one pinned release and refuses an archive whose SHA-256
// is not the recorded one.
async fn download_tool(
    fetch: &dyn ToolFetch,
    tool: Tool,
    bin: &Path,
    platform: &str,
    architecture: &str,
) -> Result<String, ToolFetchError> {
    let asset = asset_name(tool, platform, architecture)
        .ok_or_else(|| format!("Unsupported platform: {platform}/{architecture}"))?;
    let expected = asset_sha256(&asset).ok_or_else(|| format!("No checksum for {asset}"))?;
    std::fs::create_dir_all(bin).map_err(|error| error.to_string())?;
    let prefix = if matches!(tool, Tool::Fd) { "v" } else { "" };
    let url = format!(
        "https://github.com/{}/releases/download/{prefix}{}/{asset}",
        tool.repo(),
        tool.version()
    );
    let mut response = fetch
        .fetch(ToolFetchRequest {
            url: url.clone(),
            timeout_ms: 120000,
        })
        .await?;
    if !(200..300).contains(&response.status) {
        return Err(format!("Download failed with HTTP {}: {url}", response.status).into());
    }
    // A directory of its own, so another mhc cannot replace the archive between check and extraction.
    let download = tempfile::Builder::new()
        .prefix("download_tmp_")
        .tempdir_in(bin)
        .map_err(|error| error.to_string())?;
    let archive = download.path().join(&asset);
    let mut file = tokio::fs::File::create(&archive)
        .await
        .map_err(|error| error.to_string())?;
    let mut hasher = Sha256::new();
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;
    while let Some(chunk) = response.body.next().await {
        let chunk = chunk?;
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|error| error.to_string())?;
    }
    file.shutdown().await.map_err(|error| error.to_string())?;
    drop(file);
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        return Err(
            format!("Checksum mismatch for {asset}: expected {expected}, got {actual}").into(),
        );
    }
    let binary = format!(
        "{}{}",
        tool.binary(),
        if platform == "win32" { ".exe" } else { "" }
    );
    Ok(install_archive(&archive, bin, &binary, &asset, platform).await?)
}
/// senpi's status message for a failed download: the error and its cause chain, depth-capped at 5.
fn error_chain(error: &ToolFetchError) -> String {
    let mut messages: Vec<String> = Vec::new();
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(&**error);
    for _ in 0..5 {
        let Some(error) = current else {
            break;
        };
        let message = error.to_string();
        if !messages.contains(&message) {
            messages.push(message);
        }
        current = error.source();
    }
    messages.join(": ")
}
pub struct ToolStatus {
    pub kind: &'static str,
    pub message: String,
}
pub async fn ensure_tool(tool: Tool, on_status: impl FnMut(ToolStatus)) -> Option<String> {
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let architecture = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    ensure_tool_in(
        tool,
        Path::new(&crate::config::get_bin_dir()),
        &std::env::vars().collect(),
        platform,
        architecture,
        on_status,
    )
    .await
}
pub async fn ensure_tool_in(
    tool: Tool,
    bin: &Path,
    env: &BTreeMap<String, String>,
    platform: &str,
    architecture: &str,
    on_status: impl FnMut(ToolStatus),
) -> Option<String> {
    ensure_tool_with(
        &ReqwestToolFetch,
        tool,
        bin,
        env,
        platform,
        architecture,
        on_status,
    )
    .await
}
pub async fn ensure_tool_with(
    fetch: &dyn ToolFetch,
    tool: Tool,
    bin: &Path,
    env: &BTreeMap<String, String>,
    platform: &str,
    architecture: &str,
    mut on_status: impl FnMut(ToolStatus),
) -> Option<String> {
    if let Some(path) = get_tool_path_in(tool, bin, env, platform) {
        return Some(path);
    }
    let name = if matches!(tool, Tool::Fd) {
        "fd"
    } else {
        "ripgrep"
    };
    if env
        .get("MAHO_OFFLINE")
        .or_else(|| env.get("PI_OFFLINE"))
        .is_some_and(|value| matches!(value.to_lowercase().as_str(), "1" | "true" | "yes"))
    {
        on_status(ToolStatus {
            kind: "warning",
            message: format!("{name} not found. Offline mode enabled, skipping download."),
        });
        return None;
    }
    if platform == "android" {
        on_status(ToolStatus {
            kind: "warning",
            message: format!("{name} not found. Install with: pkg install {name}"),
        });
        return None;
    }
    on_status(ToolStatus {
        kind: "info",
        message: format!("{name} not found. Downloading..."),
    });
    match download_tool(fetch, tool, bin, platform, architecture).await {
        Ok(path) => {
            on_status(ToolStatus {
                kind: "info",
                message: format!("{name} installed to {path}"),
            });
            Some(path)
        }
        Err(error) => {
            on_status(ToolStatus {
                kind: "warning",
                message: format!("Failed to download {name}: {}", error_chain(&error)),
            });
            None
        }
    }
}
