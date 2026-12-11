//! Managed copy of the external `comment-checker` program: where an installed copy is found, and
//! the download of the pinned release into `~/.omo/runtime/comment-checker/<platform>-<arch>/`
//! when none is.

use crate::binary::{BINARY_ENV, BinaryLookup, resolve_binary};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::future::Future;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Pinned release of `code-yeongyu/go-claude-code-comment-checker`.
pub const VERSION: &str = "0.8.0";
/// Version marker written beside an extracted copy (shared with the legacy cache).
pub const VERSION_MARKER: &str = "comment-checker.version";
/// Legacy override some users still have set; honoured only for an absolute path to a file.
pub const LEGACY_BINARY_ENV: &str = "OMO_COMMENT_CHECKER_BIN";

/// One release asset and the lowercase hex SHA-256 it must have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedAsset {
    pub asset: &'static str,
    pub sha256: &'static str,
}

/// Digests of the 0.8.0 assets, as listed in the release's `checksums.txt` (GitHub publishes the
/// same values).
pub const PINNED_ASSETS: [PinnedAsset; 5] = [
    PinnedAsset {
        asset: "comment-checker_v0.8.0_darwin_amd64.tar.gz",
        sha256: "7408f026ece59fcc90fb7e598364e3c947e1cab277e59c639bf59096822ee4dc",
    },
    PinnedAsset {
        asset: "comment-checker_v0.8.0_darwin_arm64.tar.gz",
        sha256: "ac73b76f1ecf9615e859a0a7a00e76f25305563f87a7ee168cdd2e76c8e3855a",
    },
    PinnedAsset {
        asset: "comment-checker_v0.8.0_linux_amd64.tar.gz",
        sha256: "0ff026fe244aa0af9567d53b0461c97abf5a50f86ce1ceb5531fd5419497dd4f",
    },
    PinnedAsset {
        asset: "comment-checker_v0.8.0_linux_arm64.tar.gz",
        sha256: "213e6d06c3d93c0614cc81ff52d542ad0fb59bc66af9d93c532981e098f18ae6",
    },
    PinnedAsset {
        asset: "comment-checker_v0.8.0_windows_amd64.zip",
        sha256: "6f69120be60b64bc25f8e36666b23bc4c2c62769b4da0a19b3b533f6c824ce95",
    },
];

/// Time allowed to open the connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest pause between two reads of the response before the download is abandoned.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for the whole download (the archive is about 50 MB).
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(180);

pub type FetchFuture = Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send>>;
/// Downloads a URL into memory. Production uses [`http_fetcher`]; tests inject a fake.
pub type Fetcher = Arc<dyn Fn(String) -> FetchFuture + Send + Sync>;
/// Receives single-line diagnostics.
pub type Reporter = Arc<dyn Fn(&str) + Send + Sync>;

/// Release asset name for a Node-style platform/arch pair, `None` for unsupported hosts.
pub fn release_asset(platform: &str, arch: &str) -> Option<String> {
    let (os, ext) = match platform {
        "darwin" => ("darwin", "tar.gz"),
        "linux" => ("linux", "tar.gz"),
        "win32" => ("windows", "zip"),
        _ => return None,
    };
    let arch = match (platform, arch) {
        (_, "x64") => "amd64",
        ("darwin" | "linux", "arm64") => "arm64",
        _ => return None,
    };
    Some(format!("comment-checker_v{VERSION}_{os}_{arch}.{ext}"))
}

pub fn download_url(asset: &str) -> String {
    format!(
        "https://github.com/code-yeongyu/go-claude-code-comment-checker/releases/download/v{VERSION}/{asset}"
    )
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// HTTPS downloads with the process proxy settings and the default time limits; non-2xx
/// statuses are errors.
pub fn http_fetcher() -> Fetcher {
    http_fetcher_with(CONNECT_TIMEOUT, IDLE_TIMEOUT, TOTAL_TIMEOUT)
}

/// [`http_fetcher`] with explicit limits: a server that stops answering ends the download with an
/// error instead of holding the caller forever.
pub fn http_fetcher_with(connect: Duration, idle: Duration, total: Duration) -> Fetcher {
    let client = reqwest::Client::builder()
        .connect_timeout(connect)
        .read_timeout(idle)
        .timeout(total)
        .build()
        .map_err(|error| error.to_string());
    Arc::new(move |url: String| -> FetchFuture {
        let client = client.clone();
        Box::pin(async move {
            let response = client?
                .get(&url)
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("HTTP {}", status.as_u16()));
            }
            response
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .map_err(|error| error.to_string())
        })
    })
}

/// Everything binary resolution and the download read; [`Locator::from_env`] fills it from the
/// process, tests build it by hand.
#[derive(Clone)]
pub struct Locator {
    /// `COMMENT_CHECKER_BINARY`.
    pub binary_env: Option<OsString>,
    /// `OMO_COMMENT_CHECKER_BIN`.
    pub legacy_env: Option<OsString>,
    /// Directory of the running `mhc` executable.
    pub exe_dir: Option<PathBuf>,
    pub path_env: Option<OsString>,
    pub home: Option<PathBuf>,
    /// Root of the legacy cache: `$XDG_CACHE_HOME` or `~/.cache`, `%LOCALAPPDATA%` on Windows.
    pub legacy_cache_root: Option<PathBuf>,
    /// Node-style platform (`linux`, `darwin`, `win32`).
    pub platform: String,
    /// Node-style arch (`x64`, `arm64`).
    pub arch: String,
    pub offline: bool,
    /// Digests a downloaded asset must match; an asset without one is never installed.
    pub pins: Vec<PinnedAsset>,
    pub fetch: Fetcher,
    pub report: Reporter,
}

impl Locator {
    pub fn from_env() -> Self {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let legacy_cache_root = if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        } else {
            std::env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .or_else(|| home.as_ref().map(|home| home.join(".cache")))
        };
        let key = crate::binary::platform_key();
        let (platform, arch) = key.split_once('-').unwrap_or((key.as_str(), ""));
        Self {
            binary_env: std::env::var_os(BINARY_ENV),
            legacy_env: std::env::var_os(LEGACY_BINARY_ENV),
            exe_dir: std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf)),
            path_env: std::env::var_os("PATH"),
            home,
            legacy_cache_root,
            platform: platform.to_owned(),
            arch: arch.to_owned(),
            offline: std::env::var("PI_OFFLINE").is_ok_and(|value| {
                !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "" | "0" | "false" | "no" | "off"
                )
            }),
            pins: PINNED_ASSETS.to_vec(),
            fetch: http_fetcher(),
            report: Arc::new(|line: &str| eprintln!("{line}")),
        }
    }

    fn binary_name(&self) -> &'static str {
        if self.platform == "win32" {
            "comment-checker.exe"
        } else {
            "comment-checker"
        }
    }

    /// `~/.omo/runtime/comment-checker/<platform>-<arch>`.
    pub fn managed_dir(&self) -> Option<PathBuf> {
        self.home.as_ref().map(|home| {
            home.join(".omo")
                .join("runtime")
                .join("comment-checker")
                .join(format!("{}-{}", self.platform, self.arch))
        })
    }

    fn legacy_dir(&self) -> Option<PathBuf> {
        self.legacy_cache_root
            .as_ref()
            .map(|root| root.join("oh-my-opencode").join("bin"))
    }

    /// An installed copy, in order: `COMMENT_CHECKER_BINARY`, `OMO_COMMENT_CHECKER_BIN`, a sibling
    /// of the executable, the npm package near the executable, `PATH`, the managed copy, the
    /// legacy cache (both only with the pinned version marker).
    pub fn find_installed(&self) -> Option<PathBuf> {
        let explicit = BinaryLookup {
            start: None,
            override_path: self.binary_env.clone(),
            path_env: None,
        };
        if let Some(found) = resolve_binary(&explicit) {
            return Some(found);
        }
        if let Some(legacy) = self
            .legacy_env
            .as_ref()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute() && path.is_file())
        {
            return Some(legacy);
        }
        if let Some(sibling) = self
            .exe_dir
            .as_ref()
            .map(|dir| dir.join(self.binary_name()))
            .filter(|path| path.is_file())
        {
            return Some(sibling);
        }
        let near_exe = BinaryLookup {
            start: self.exe_dir.clone(),
            override_path: None,
            path_env: self.path_env.clone(),
        };
        if let Some(found) = resolve_binary(&near_exe) {
            return Some(found);
        }
        [self.managed_dir(), self.legacy_dir()]
            .into_iter()
            .flatten()
            .find(|dir| marker_matches(dir) && dir.join(self.binary_name()).is_file())
            .map(|dir| dir.join(self.binary_name()))
    }

    /// The installed copy, else the downloaded one. `None` (after one diagnostic line) when the
    /// process is offline, the host is unsupported or the download fails.
    pub async fn locate(&self) -> Option<PathBuf> {
        if let Some(found) = self.find_installed() {
            return Some(found);
        }
        if self.offline {
            (self.report)(
                "comment-checker: no comment-checker program found and offline mode skips the download",
            );
            return None;
        }
        match self.provision().await {
            Ok(path) => Some(path),
            Err(message) => {
                (self.report)(&format!("comment-checker: {message}"));
                None
            }
        }
    }

    /// Downloads the pinned release and replaces the managed copy with it.
    pub async fn provision(&self) -> Result<PathBuf, String> {
        let Some(asset) = release_asset(&self.platform, &self.arch) else {
            return Err(format!(
                "no prebuilt release for {}-{}; install comment-checker yourself",
                self.platform, self.arch
            ));
        };
        let Some(target) = self.managed_dir() else {
            return Err("cannot install: the home directory is unknown".to_owned());
        };
        let Some(pin) = self.pins.iter().find(|pin| pin.asset == asset) else {
            return Err(format!(
                "no pinned checksum for {asset}; install comment-checker yourself"
            ));
        };
        let url = download_url(&asset);
        let bytes = (self.fetch)(url.clone())
            .await
            .map_err(|error| format!("download of {url} failed: {error}"))?;
        let actual = hex_digest(&bytes);
        if actual != pin.sha256 {
            return Err(format!(
                "checksum mismatch for {asset}: expected {}, got {actual}",
                pin.sha256
            ));
        }
        let kind = if asset.ends_with(".zip") {
            ArchiveKind::Zip
        } else {
            ArchiveKind::TarGz
        };
        install(&bytes, kind, &target, self.binary_name())
            .map_err(|error| format!("install from {url} failed: {error}"))
    }
}

/// Whether `dir` holds the marker of the pinned version.
pub fn marker_matches(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(VERSION_MARKER)).is_ok_and(|text| text.trim() == VERSION)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    TarGz,
    Zip,
}

/// Extracts `bytes` into a staging directory beside `target`, then replaces `target` with it and
/// writes the version marker. Entries that would land outside the destination fail the install;
/// `__MACOSX/` entries are ignored.
pub fn install(
    bytes: &[u8],
    kind: ArchiveKind,
    target: &Path,
    binary_name: &str,
) -> Result<PathBuf, String> {
    let parent = target
        .parent()
        .ok_or_else(|| "the runtime directory has no parent".to_owned())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let staging = parent.join(format!(
        ".{}-staging-{}",
        target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
    let result = match kind {
        ArchiveKind::TarGz => extract_tar_gz(bytes, &staging),
        ArchiveKind::Zip => extract_zip(bytes, &staging),
    }
    .and_then(|()| {
        let binary = staging.join(binary_name);
        if !binary.is_file() {
            return Err(format!("the archive has no {binary_name}"));
        }
        make_executable(&binary).map_err(|error| error.to_string())?;
        std::fs::write(staging.join(VERSION_MARKER), format!("{VERSION}\n"))
            .map_err(|error| error.to_string())?;
        if target.exists() {
            std::fs::remove_dir_all(target).map_err(|error| error.to_string())?;
        }
        std::fs::rename(&staging, target).map_err(|error| error.to_string())
    });
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result.map(|()| target.join(binary_name))
}

/// A relative path made only of normal components, or an error naming it.
fn contained(path: &Path) -> Result<Option<PathBuf>, String> {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "archive entry {} escapes the destination",
                    path.display()
                ));
            }
        }
    }
    if clean.starts_with("__MACOSX") || clean.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(clean))
}

/// A link target must stay inside the destination when resolved from the link's directory.
fn check_link(entry: &Path, target: &Path) -> Result<(), String> {
    let escapes = || {
        format!(
            "archive link {} points outside the destination",
            entry.display()
        )
    };
    if target.is_absolute() {
        return Err(escapes());
    }
    let mut depth = entry.components().count().saturating_sub(1) as isize;
    for component in target.components() {
        match component {
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            _ => return Err(escapes()),
        }
        if depth < 0 {
            return Err(escapes());
        }
    }
    Ok(())
}

fn write_file(destination: &Path, relative: &Path, reader: &mut dyn Read) -> Result<(), String> {
    let path = destination.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut file = std::fs::File::create(&path).map_err(|error| error.to_string())?;
    std::io::copy(reader, &mut file).map_err(|error| error.to_string())?;
    Ok(())
}

fn extract_tar_gz(bytes: &[u8], destination: &Path) -> Result<(), String> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    for entry in archive.entries().map_err(|error| error.to_string())? {
        let mut entry = entry.map_err(|error| error.to_string())?;
        let raw = entry
            .path()
            .map_err(|error| error.to_string())?
            .into_owned();
        let Some(relative) = contained(&raw)? else {
            continue;
        };
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            if let Some(target) = entry.link_name().map_err(|error| error.to_string())? {
                check_link(&relative, &target)?;
            }
            continue;
        }
        if kind.is_dir() {
            std::fs::create_dir_all(destination.join(&relative))
                .map_err(|error| error.to_string())?;
        } else if kind.is_file() {
            write_file(destination, &relative, &mut entry)?;
        }
    }
    Ok(())
}

fn extract_zip(bytes: &[u8], destination: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| format!("not a zip archive: {error}"))?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
        let name = entry
            .name()
            .map_err(|error| error.to_string())?
            .replace('\\', "/");
        let Some(relative) = contained(Path::new(&name))? else {
            continue;
        };
        if entry.is_symlink() {
            let mut target = String::new();
            entry
                .read_to_string(&mut target)
                .map_err(|error| error.to_string())?;
            check_link(&relative, Path::new(&target))?;
            continue;
        }
        if entry.is_dir() {
            std::fs::create_dir_all(destination.join(&relative))
                .map_err(|error| error.to_string())?;
        } else {
            write_file(destination, &relative, &mut entry)?;
        }
    }
    Ok(())
}

fn make_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, contents) in entries {
            let mut header = tar::Header::new_gnu();
            let bytes = header.as_mut_bytes();
            bytes[..name.len()].copy_from_slice(name.as_bytes());
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            builder.append(&header, *contents).expect("append");
        }
        let tar = builder.into_inner().expect("tar");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar).expect("gzip");
        encoder.finish().expect("gzip finish")
    }

    struct Harness {
        locator: Locator,
        fetches: Arc<AtomicUsize>,
        urls: Arc<Mutex<Vec<String>>>,
        lines: Arc<Mutex<Vec<String>>>,
        root: tempfile::TempDir,
    }

    fn harness(archive: Vec<u8>) -> Harness {
        let root = tempfile::tempdir().expect("root");
        let fetches = Arc::new(AtomicUsize::new(0));
        let urls = Arc::new(Mutex::new(Vec::new()));
        let lines = Arc::new(Mutex::new(Vec::new()));
        let (counter, seen, sink) = (Arc::clone(&fetches), Arc::clone(&urls), Arc::clone(&lines));
        let sha256: &'static str = Box::leak(hex_digest(&archive).into_boxed_str());
        let locator = Locator {
            binary_env: None,
            legacy_env: None,
            exe_dir: Some(root.path().join("exe")),
            path_env: None,
            home: Some(root.path().join("home")),
            legacy_cache_root: Some(root.path().join("cache")),
            platform: "linux".to_owned(),
            arch: "x64".to_owned(),
            offline: false,
            pins: vec![PinnedAsset {
                asset: "comment-checker_v0.8.0_linux_amd64.tar.gz",
                sha256,
            }],
            fetch: Arc::new(move |url: String| -> FetchFuture {
                counter.fetch_add(1, Ordering::SeqCst);
                seen.lock().expect("urls").push(url);
                let archive = archive.clone();
                Box::pin(async move { Ok(archive) })
            }),
            report: Arc::new(move |line: &str| sink.lock().expect("lines").push(line.to_owned())),
        };
        Harness {
            locator,
            fetches,
            urls,
            lines,
            root,
        }
    }

    #[tokio::test]
    async fn given_a_server_that_never_answers_when_downloading_then_the_fetch_fails_on_its_own() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let holder = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                open.push(socket);
            }
        });
        let fetch = http_fetcher_with(
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(500),
        );
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            fetch(format!("http://{address}/asset.tar.gz")),
        )
        .await
        .expect("a stalled download must end without the caller's own deadline");
        assert!(outcome.is_err(), "{outcome:?}");
        holder.abort();
    }

    #[tokio::test]
    async fn given_an_archive_whose_digest_differs_from_the_pin_when_locating_then_nothing_is_installed()
     {
        let mut harness = harness(tar_gz(&[("comment-checker", b"#!/bin/sh\nexit 0\n")]));
        harness.locator.pins = vec![PinnedAsset {
            asset: "comment-checker_v0.8.0_linux_amd64.tar.gz",
            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
        }];
        assert_eq!(harness.locator.locate().await, None);
        assert!(!harness.locator.managed_dir().expect("managed").exists());
        let lines = harness.lines.lock().expect("lines").clone();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("checksum mismatch"), "{lines:?}");
    }

    #[test]
    fn the_pin_table_covers_every_release_asset() {
        let expected: Vec<String> = [
            ("darwin", "x64"),
            ("darwin", "arm64"),
            ("linux", "x64"),
            ("linux", "arm64"),
            ("win32", "x64"),
        ]
        .into_iter()
        .filter_map(|(platform, arch)| release_asset(platform, arch))
        .collect();
        let pinned: Vec<&str> = PINNED_ASSETS.iter().map(|pin| pin.asset).collect();
        assert_eq!(pinned, expected);
        assert!(
            PINNED_ASSETS.iter().all(|pin| pin.sha256.len() == 64
                && pin.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()))
        );
    }

    #[test]
    fn asset_names_follow_the_release_naming() {
        assert_eq!(
            release_asset("linux", "x64").as_deref(),
            Some("comment-checker_v0.8.0_linux_amd64.tar.gz")
        );
        assert_eq!(
            release_asset("darwin", "arm64").as_deref(),
            Some("comment-checker_v0.8.0_darwin_arm64.tar.gz")
        );
        assert_eq!(
            release_asset("win32", "x64").as_deref(),
            Some("comment-checker_v0.8.0_windows_amd64.zip")
        );
        assert_eq!(release_asset("win32", "arm64"), None);
        assert_eq!(release_asset("freebsd", "x64"), None);
    }

    #[tokio::test]
    async fn given_no_binary_when_locating_then_the_release_is_extracted_with_its_marker() {
        let harness = harness(tar_gz(&[("comment-checker", b"#!/bin/sh\nexit 0\n")]));
        let found = harness.locator.locate().await.expect("installed");
        let managed = harness.locator.managed_dir().expect("managed");
        assert_eq!(found, managed.join("comment-checker"));
        assert_eq!(
            std::fs::read_to_string(managed.join(VERSION_MARKER)).expect("marker"),
            "0.8.0\n"
        );
        assert_eq!(
            harness.urls.lock().expect("urls").as_slice(),
            [download_url("comment-checker_v0.8.0_linux_amd64.tar.gz")]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&found)
                .expect("binary")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        assert_eq!(harness.locator.find_installed(), Some(found));
    }

    #[tokio::test]
    async fn given_a_stale_marker_when_locating_then_the_copy_is_replaced() {
        let harness = harness(tar_gz(&[("comment-checker", b"new")]));
        let managed = harness.locator.managed_dir().expect("managed");
        std::fs::create_dir_all(&managed).expect("managed dir");
        std::fs::write(managed.join("comment-checker"), "old").expect("old binary");
        std::fs::write(managed.join("leftover"), "x").expect("leftover");
        std::fs::write(managed.join(VERSION_MARKER), "0.7.0\n").expect("old marker");
        assert_eq!(harness.locator.find_installed(), None);
        let found = harness.locator.locate().await.expect("installed");
        assert_eq!(std::fs::read_to_string(&found).expect("binary"), "new");
        assert!(marker_matches(&managed));
        assert!(!managed.join("leftover").exists());
        assert_eq!(harness.fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn given_an_escaping_entry_when_installing_then_nothing_lands_outside_and_it_fails() {
        let harness = harness(tar_gz(&[
            ("../evil", b"x"),
            ("comment-checker", b"#!/bin/sh\n"),
        ]));
        assert_eq!(harness.locator.locate().await, None);
        let runtime = harness
            .root
            .path()
            .join("home")
            .join(".omo")
            .join("runtime")
            .join("comment-checker");
        assert!(!runtime.join("evil").exists());
        assert!(!harness.root.path().join("evil").exists());
        assert!(!harness.locator.managed_dir().expect("managed").exists());
        let lines = harness.lines.lock().expect("lines").clone();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("escapes"), "{lines:?}");
    }

    #[tokio::test]
    async fn given_offline_mode_when_locating_then_nothing_is_fetched() {
        let mut harness = harness(tar_gz(&[("comment-checker", b"x")]));
        harness.locator.offline = true;
        assert_eq!(harness.locator.locate().await, None);
        assert_eq!(harness.fetches.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn given_a_legacy_cache_with_the_pinned_marker_when_locating_then_it_is_used() {
        let harness = harness(Vec::new());
        let legacy = harness
            .root
            .path()
            .join("cache")
            .join("oh-my-opencode")
            .join("bin");
        std::fs::create_dir_all(&legacy).expect("legacy dir");
        std::fs::write(legacy.join("comment-checker"), "x").expect("binary");
        std::fs::write(legacy.join(VERSION_MARKER), "0.7.9\n").expect("marker");
        assert_eq!(harness.locator.find_installed(), None);
        std::fs::write(legacy.join(VERSION_MARKER), "0.8.0\n").expect("marker");
        assert_eq!(
            harness.locator.find_installed(),
            Some(legacy.join("comment-checker"))
        );
    }

    #[tokio::test]
    async fn given_a_failing_download_when_locating_then_one_line_names_the_url() {
        let mut harness = harness(Vec::new());
        harness.locator.fetch =
            Arc::new(|_url: String| -> FetchFuture { Box::pin(async { Err("HTTP 404".into()) }) });
        assert_eq!(harness.locator.locate().await, None);
        let lines = harness.lines.lock().expect("lines").clone();
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("HTTP 404")
                && lines[0].contains("comment-checker_v0.8.0_linux_amd64.tar.gz")
        );
    }
}
