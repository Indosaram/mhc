//! Background install of a pinned ast-grep release into the managed runtime directory the
//! resolver already probes (`~/.omo/runtime/ast-grep/<platform>-<arch>/`).

use crate::resolve::{Toolchain, probe};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Pinned ast-grep release (public MIT project `ast-grep/ast-grep`).
pub const VERSION: &str = "0.43.0";

/// One downloadable release asset for a `<platform>-<arch>` slug.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedAsset {
    pub slug: &'static str,
    pub triple: &'static str,
    /// Lowercase hex SHA-256 of `app-<triple>.zip`.
    pub sha256: &'static str,
}

/// Digests of the official 0.43.0 assets (they match the digests GitHub publishes for the release).
pub const PINNED_ASSETS: [PinnedAsset; 6] = [
    PinnedAsset {
        slug: "darwin-arm64",
        triple: "aarch64-apple-darwin",
        sha256: "8c847d0a29aa4b3101b3361e0b3ee7fb53c7e497adc9ed1afc9615538cd40782",
    },
    PinnedAsset {
        slug: "darwin-x64",
        triple: "x86_64-apple-darwin",
        sha256: "6d703090b106747b2f56086b6ccc7e798fe78bcae70257aa20519b220153555b",
    },
    PinnedAsset {
        slug: "linux-arm64",
        triple: "aarch64-unknown-linux-gnu",
        sha256: "e706846148493967f3ab8011334817edd86ce5acbec10718b2a7b40799c640ff",
    },
    PinnedAsset {
        slug: "linux-x64",
        triple: "x86_64-unknown-linux-gnu",
        sha256: "a26253a9c821d935f7e383e40f0de7c2ca62a4121de1f73a6d81ec32eae631e0",
    },
    PinnedAsset {
        slug: "win32-arm64",
        triple: "aarch64-pc-windows-msvc",
        sha256: "a519fdd90324bf6858fde2d3feb2b862d67b834dc11af8f5b6c2c8143ab6a6c5",
    },
    PinnedAsset {
        slug: "win32-x64",
        triple: "x86_64-pc-windows-msvc",
        sha256: "a4febbc8c48671e5729d85e29e4ebe5a051b7250d19545bca18e725ccf40ef61",
    },
];

/// Time allowed to open the connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest pause between two reads of the response before the download is abandoned.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for the whole download.
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(300);

pub type FetchFuture = Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send>>;
/// Downloads a URL into memory. Production uses [`http_fetcher`]; tests inject a fake.
pub type Fetcher = Arc<dyn Fn(String) -> FetchFuture + Send + Sync>;
/// Receives the single-line diagnostics of an attempt.
pub type Reporter = Arc<dyn Fn(&str) + Send + Sync>;

/// What one provisioning attempt did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A working program already resolves; nothing was downloaded.
    Available(PathBuf),
    Offline,
    Unsupported(String),
    Installed(PathBuf),
    Failed(String),
}

#[derive(Clone)]
pub struct Provisioner {
    pub toolchain: Toolchain,
    pub offline: bool,
    pub pins: Vec<PinnedAsset>,
    pub fetch: Fetcher,
    pub report: Reporter,
}

impl Provisioner {
    /// The process environment, the pinned release, HTTPS downloads and stderr diagnostics.
    pub fn from_env() -> Self {
        Self {
            toolchain: Toolchain::from_env(),
            offline: offline_from_env(),
            pins: PINNED_ASSETS.to_vec(),
            fetch: http_fetcher(),
            report: Arc::new(|line: &str| maho_ext_api::diagnostic(line)),
        }
    }

    fn slug(&self) -> String {
        format!("{}-{}", self.toolchain.platform, self.toolchain.arch)
    }

    /// The managed directory for this host, when the home directory is known.
    pub fn target_dir(&self) -> Option<PathBuf> {
        self.toolchain.home.as_ref().map(|home| {
            home.join(".omo")
                .join("runtime")
                .join("ast-grep")
                .join(self.slug())
        })
    }

    fn fail(&self, message: String) -> Outcome {
        (self.report)(&format!("ast-grep: {message}"));
        Outcome::Failed(message)
    }

    /// Runs one attempt: skip when a program resolves or the process is offline, else download,
    /// verify and install `sg` into the managed directory.
    pub async fn run(&self) -> Outcome {
        for candidate in self.toolchain.candidates() {
            if probe(&candidate).await {
                return Outcome::Available(candidate);
            }
        }
        if self.offline {
            return Outcome::Offline;
        }
        let slug = self.slug();
        let Some(pin) = self.pins.iter().find(|pin| pin.slug == slug).copied() else {
            (self.report)(&format!(
                "ast-grep: no prebuilt {VERSION} release for {slug}; install ast-grep yourself"
            ));
            return Outcome::Unsupported(slug);
        };
        let Some(target) = self.target_dir() else {
            return self.fail("cannot install: the home directory is unknown".to_owned());
        };
        let asset = format!("app-{}.zip", pin.triple);
        let url =
            format!("https://github.com/ast-grep/ast-grep/releases/download/{VERSION}/{asset}");
        let bytes = match (self.fetch)(url.clone()).await {
            Ok(bytes) => bytes,
            Err(error) => return self.fail(format!("download of {url} failed: {error}")),
        };
        let actual = hex_digest(&bytes);
        if actual != pin.sha256 {
            return self.fail(format!(
                "checksum mismatch for {asset}: expected {}, got {actual}",
                pin.sha256
            ));
        }
        let windows = self.toolchain.platform == "win32";
        match install(&bytes, &target, windows) {
            Ok(path) => Outcome::Installed(path),
            Err(error) => self.fail(format!("install from {asset} failed: {error}")),
        }
    }
}

pub fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `PI_OFFLINE` as mhc sets it for `--offline`.
pub fn offline_from_env() -> bool {
    std::env::var("PI_OFFLINE").is_ok_and(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        )
    })
}

/// HTTPS downloads with the process proxy settings and the default time limits; non-2xx
/// statuses are errors.
pub fn http_fetcher() -> Fetcher {
    http_fetcher_with(CONNECT_TIMEOUT, IDLE_TIMEOUT, TOTAL_TIMEOUT)
}

/// [`http_fetcher`] with explicit limits: a server that stops answering ends the attempt with an
/// error instead of leaving the background task alive for the rest of the process.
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

static ATTEMPTED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// Claims the attempt for `dir`; `false` when this process already made one.
fn claim(dir: &Path) -> bool {
    ATTEMPTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(HashSet::new)
        .insert(dir.to_path_buf())
}

/// Starts the attempt in the background unless this process already made one for the same
/// managed directory. Returns at once.
pub fn spawn_once(provisioner: Provisioner) -> Option<tokio::task::JoinHandle<Outcome>> {
    let key = provisioner
        .target_dir()
        .unwrap_or_else(|| PathBuf::from(provisioner.slug()));
    if !claim(&key) {
        return None;
    }
    Some(tokio::spawn(async move { provisioner.run().await }))
}

fn zip64_end_locator(bytes: &[u8]) -> bool {
    const END: &[u8; 4] = b"PK\x05\x06";
    const ZIP64_LOCATOR: &[u8; 4] = b"PK\x06\x07";
    let search_from = bytes.len().saturating_sub(22 + 0xFFFF);
    let Some(end) = bytes[search_from..]
        .windows(4)
        .rposition(|window| window == END)
        .map(|offset| search_from + offset)
    else {
        return false;
    };
    end >= 20 && &bytes[end - 20..end - 16] == ZIP64_LOCATOR
}

/// Writes the `ast-grep` entry (else `sg`) of the zip `bytes` to `<target>/sg` (`sg.exe`),
/// through a temporary file in `target` and a rename. No other entry is written.
pub fn install(bytes: &[u8], target: &Path, windows: bool) -> Result<PathBuf, String> {
    if zip64_end_locator(bytes) {
        return Err("Zip64 archives are not supported".to_owned());
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| format!("not a zip archive: {error}"))?;
    let suffix = if windows { ".exe" } else { "" };
    let wanted = [format!("ast-grep{suffix}"), format!("sg{suffix}")];
    let mut index = None;
    for name in &wanted {
        for position in 0..archive.len() {
            let entry = archive
                .by_index(position)
                .map_err(|error| error.to_string())?;
            let entry_name = entry.name().map_err(|error| error.to_string())?;
            let base = entry_name.rsplit(['/', '\\']).next().unwrap_or_default();
            if !entry.is_dir() && base == name.as_str() {
                index = Some(position);
                break;
            }
        }
        if index.is_some() {
            break;
        }
    }
    let Some(index) = index else {
        return Err(format!(
            "the archive has no {} or {} entry",
            wanted[0], wanted[1]
        ));
    };
    let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
    if !matches!(
        entry.compression(),
        zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
    ) {
        return Err(format!(
            "unsupported compression method {:?}",
            entry.compression()
        ));
    }
    let mut contents = Vec::new();
    entry
        .read_to_end(&mut contents)
        .map_err(|error| format!("cannot read the program entry: {error}"))?;
    std::fs::create_dir_all(target).map_err(|error| error.to_string())?;
    let final_path = target.join(format!("sg{suffix}"));
    let temporary = target.join(format!(".sg-{}.tmp", std::process::id()));
    let written = std::fs::write(&temporary, &contents)
        .and_then(|()| make_executable(&temporary))
        .and_then(|()| std::fs::rename(&temporary, &final_path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    Ok(final_path)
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FAKE_PROGRAM: &[u8] = b"#!/bin/sh\necho 'ast-grep 0.43.0'\n";

    fn zip_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, contents) in entries {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .expect("entry");
            writer.write_all(contents).expect("contents");
        }
        writer.finish().expect("zip").into_inner()
    }

    struct Harness {
        provisioner: Provisioner,
        fetches: Arc<AtomicUsize>,
        lines: Arc<Mutex<Vec<String>>>,
        _home: tempfile::TempDir,
    }

    fn harness(archive: Vec<u8>, pinned_digest: Option<String>) -> Harness {
        let home = tempfile::tempdir().expect("home");
        let toolchain = Toolchain {
            override_path: None,
            home: Some(home.path().to_path_buf()),
            path_dirs: Vec::new(),
            brew_dirs: Vec::new(),
            platform: "linux".to_owned(),
            arch: "x64".to_owned(),
        };
        let digest = pinned_digest.unwrap_or_else(|| hex_digest(&archive));
        let sha256: &'static str = Box::leak(digest.into_boxed_str());
        let fetches = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&fetches);
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        Harness {
            provisioner: Provisioner {
                toolchain,
                offline: false,
                pins: vec![PinnedAsset {
                    slug: "linux-x64",
                    triple: "x86_64-unknown-linux-gnu",
                    sha256,
                }],
                fetch: Arc::new(move |_url: String| -> FetchFuture {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let archive = archive.clone();
                    Box::pin(async move { Ok(archive) })
                }),
                report: Arc::new(move |line: &str| {
                    sink.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(line.to_owned())
                }),
            },
            fetches,
            lines,
            _home: home,
        }
    }

    fn lines(harness: &Harness) -> Vec<String> {
        harness
            .lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn given_no_program_when_a_session_starts_then_sg_is_installed_and_resolves() {
        let harness = harness(zip_with(&[("ast-grep", FAKE_PROGRAM)]), None);
        let outcome = spawn_once(harness.provisioner.clone())
            .expect("first attempt")
            .await
            .expect("join");
        let target = harness.provisioner.target_dir().expect("target").join("sg");
        assert_eq!(outcome, Outcome::Installed(target.clone()));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&target).expect("sg").permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(probe(&target).await);
        assert!(harness.provisioner.toolchain.candidates().contains(&target));
    }

    #[tokio::test]
    async fn given_a_digest_mismatch_when_provisioning_then_nothing_is_written() {
        let archive = zip_with(&[("ast-grep", FAKE_PROGRAM)]);
        let expected = "0".repeat(64);
        let actual = hex_digest(&archive);
        let harness = harness(archive, Some(expected.clone()));
        let outcome = harness.provisioner.run().await;
        assert!(matches!(outcome, Outcome::Failed(_)));
        let target = harness.provisioner.target_dir().expect("target");
        assert!(!target.exists() || std::fs::read_dir(&target).expect("dir").next().is_none());
        let lines = lines(&harness);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains(&expected) && lines[0].contains(&actual),
            "{lines:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn given_an_override_that_works_when_provisioning_then_nothing_is_fetched() {
        let mut harness = harness(zip_with(&[("ast-grep", FAKE_PROGRAM)]), None);
        let fake = harness._home.path().join("fake-sg");
        std::fs::write(&fake, FAKE_PROGRAM).expect("fake");
        make_executable(&fake).expect("chmod");
        harness.provisioner.toolchain.override_path = Some(fake.to_string_lossy().into_owned());
        assert_eq!(harness.provisioner.run().await, Outcome::Available(fake));
        assert_eq!(harness.fetches.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn given_two_session_starts_in_one_process_then_one_fetch_happens() {
        let harness = harness(zip_with(&[("ast-grep", FAKE_PROGRAM)]), None);
        let first = spawn_once(harness.provisioner.clone()).expect("first attempt");
        assert!(spawn_once(harness.provisioner.clone()).is_none());
        first.await.expect("join");
        assert_eq!(harness.fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn given_a_zip_without_the_program_when_provisioning_then_nothing_is_installed() {
        let harness = harness(zip_with(&[("README.md", b"hello")]), None);
        let outcome = harness.provisioner.run().await;
        assert!(matches!(outcome, Outcome::Failed(_)));
        assert!(
            !harness
                .provisioner
                .target_dir()
                .expect("target")
                .join("sg")
                .exists()
        );
        let lines = lines(&harness);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("ast-grep: ") && lines[0].contains("no ast-grep"));
    }

    #[tokio::test]
    async fn given_offline_mode_when_provisioning_then_nothing_is_fetched() {
        let mut harness = harness(zip_with(&[("ast-grep", FAKE_PROGRAM)]), None);
        harness.provisioner.offline = true;
        assert_eq!(harness.provisioner.run().await, Outcome::Offline);
        assert_eq!(harness.fetches.load(Ordering::SeqCst), 0);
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
            Duration::from_secs(2),
            Duration::from_millis(200),
            Duration::from_millis(500),
        );
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            fetch(format!("http://{address}/app.zip")),
        )
        .await
        .expect("a stalled download must end without the caller's own deadline");
        assert!(outcome.is_err(), "{outcome:?}");
        holder.abort();
    }

    #[test]
    fn the_pin_table_covers_the_six_supported_hosts() {
        let slugs: Vec<&str> = PINNED_ASSETS.iter().map(|pin| pin.slug).collect();
        assert_eq!(
            slugs,
            [
                "darwin-arm64",
                "darwin-x64",
                "linux-arm64",
                "linux-x64",
                "win32-arm64",
                "win32-x64"
            ]
        );
        assert!(
            PINNED_ASSETS.iter().all(|pin| pin.sha256.len() == 64
                && pin.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()))
        );
    }
}
