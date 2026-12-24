//! Chrome for Testing: the managed Chromium downloaded on first use.
//!
//! Port of oh-my-pi `packages/coding-agent/src/tools/browser/launch.ts` (`ensureChromiumExecutable`,
//! `ensureSignInChromiumExecutable`, `ensureManagedChromium`) and of the parts of
//! `@puppeteer/browsers` it calls (`detectBrowserPlatform`, `computeExecutablePath` /
//! `installationDir` cache layout `<cache>/chrome/<platform>-<buildId>/`, `resolveDownloadUrl`,
//! `relativeExecutablePath`, `install`: download the archive next to the install dir, unpack,
//! remove the archive). The build is puppeteer-core 25.3.0's `PUPPETEER_REVISIONS.chrome`, the
//! version oh-my-pi pins.
//!
//! PORT-DIVERGENCE: the archive is fetched with the system `curl` and unpacked with `unzip`
//! (`tar -xf` on Windows, whose bsdtar reads zip) instead of Node streams and `extract-zip`, so
//! the crate takes no HTTP or zip dependency; both steps are injectable ([`Installer`]) for tests.
//! The cache lives under `$MAHO_BROWSER_CACHE`, else `$XDG_CACHE_HOME/maho/puppeteer`, else
//! `~/.cache/maho/puppeteer` (oh-my-pi: `~/.omp/puppeteer` via `getPuppeteerDir`). macOS prefers
//! the managed browser over a system Chrome because a daemon launched from the user's
//! `Google Chrome.app` shares its LaunchServices identity and can swallow link clicks (#8673).
//!
//! PORT-DIVERGENCE: `@puppeteer/browsers` unpacks in place, reuses an archive it finds and refuses a
//! folder without the executable. An install that is killed must not need manual repair, so here
//! each install works under names of its own and moves the complete folder into place, and a folder
//! without the executable is replaced.
use super::{EXECUTABLE_ENV, find_system_executable, stealth::is_microsoft_edge_executable};
use crate::interrupt;
use maho_support::process_probe::{ProcessProbe, probe};
use maho_support::{account_home, home_dir_from, rename_over, unique_temp_path};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// The managed browser once installed (`chromiumExecutablePromise`): one download per process.
static MANAGED_EXECUTABLE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The executable chosen after the managed install was tried (`chromiumExecutablePromise`):
/// the managed path or, on macOS after a failed install, the system Chrome fallback.
static RESOLVED_EXECUTABLE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Runs `install` at most once successfully per `slot`: concurrent callers wait on the lock
/// while the first one downloads, then reuse its path. A failure is not cached, so the next
/// call retries (oh-my-pi clears its promise on failure).
fn memoised(
    slot: &Mutex<Option<PathBuf>>,
    install: impl FnOnce() -> Result<Option<PathBuf>, String>,
) -> Result<Option<PathBuf>, String> {
    let mut cached = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(path) = cached.as_ref() {
        return Ok(Some(path.clone()));
    }
    let installed = install()?;
    cached.clone_from(&installed);
    Ok(installed)
}

/// puppeteer-core 25.3.0 `PUPPETEER_REVISIONS.chrome`.
pub const CHROME_BUILD_ID: &str = "150.0.7871.24";
/// `resolveDownloadUrl` default base.
pub const DOWNLOAD_BASE_URL: &str = "https://storage.googleapis.com/chrome-for-testing-public";

/// `BrowserPlatform`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserPlatform {
    Linux,
    LinuxArm,
    Mac,
    MacArm,
    Win32,
    Win64,
}

impl BrowserPlatform {
    /// The cache directory name part (`BrowserPlatform` value).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::LinuxArm => "linux_arm",
            Self::Mac => "mac",
            Self::MacArm => "mac_arm",
            Self::Win32 => "win32",
            Self::Win64 => "win64",
        }
    }

    /// `folder(platform)` in the download path.
    fn folder(self) -> &'static str {
        match self {
            Self::Linux | Self::LinuxArm => "linux64",
            Self::MacArm => "mac-arm64",
            Self::Mac => "mac-x64",
            Self::Win32 => "win32",
            Self::Win64 => "win64",
        }
    }
}

/// `detectBrowserPlatform` for `(os, arch)` as Rust names them; `None` elsewhere.
pub fn detect_browser_platform(os: &str, arch: &str) -> Option<BrowserPlatform> {
    match os {
        "macos" => Some(if arch == "aarch64" {
            BrowserPlatform::MacArm
        } else {
            BrowserPlatform::Mac
        }),
        "linux" => Some(if arch == "aarch64" {
            BrowserPlatform::LinuxArm
        } else {
            BrowserPlatform::Linux
        }),
        // Windows 11 on ARM runs the x64 build under emulation.
        "windows" => Some(if arch == "x86_64" || arch == "aarch64" {
            BrowserPlatform::Win64
        } else {
            BrowserPlatform::Win32
        }),
        _ => None,
    }
}

/// `resolveDownloadUrl(platform, buildId)`.
pub fn download_url(platform: BrowserPlatform, build_id: &str) -> String {
    let folder = platform.folder();
    format!("{DOWNLOAD_BASE_URL}/{build_id}/{folder}/chrome-{folder}.zip")
}

/// `relativeExecutablePath(platform)`.
pub fn relative_executable_path(platform: BrowserPlatform) -> PathBuf {
    let folder = format!("chrome-{}", platform.folder());
    match platform {
        BrowserPlatform::Mac | BrowserPlatform::MacArm => Path::new(&folder)
            .join("Google Chrome for Testing.app")
            .join("Contents")
            .join("MacOS")
            .join("Google Chrome for Testing"),
        BrowserPlatform::Linux | BrowserPlatform::LinuxArm => Path::new(&folder).join("chrome"),
        BrowserPlatform::Win32 | BrowserPlatform::Win64 => Path::new(&folder).join("chrome.exe"),
    }
}

/// `Cache.installationDir`: `<cache>/chrome/<platform>-<buildId>`.
pub fn installation_dir(cache_dir: &Path, platform: BrowserPlatform, build_id: &str) -> PathBuf {
    cache_dir
        .join("chrome")
        .join(format!("{}-{build_id}", platform.as_str()))
}

/// `computeExecutablePath`.
pub fn compute_executable_path(
    cache_dir: &Path,
    platform: BrowserPlatform,
    build_id: &str,
) -> PathBuf {
    installation_dir(cache_dir, platform, build_id).join(relative_executable_path(platform))
}

/// Where managed browsers are cached; `account` is the home when no variable names one.
fn cache_dir(
    env: &dyn Fn(&str) -> Option<String>,
    account: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let set = |key: &str| env(key).filter(|value| !value.trim().is_empty());
    if let Some(dir) = set("MAHO_BROWSER_CACHE") {
        return Some(PathBuf::from(dir));
    }
    if let Some(xdg) = set("XDG_CACHE_HOME") {
        return Some(Path::new(&xdg).join("maho").join("puppeteer"));
    }
    let home = home_dir_from(|key| set(key).map(Into::into), account)?;
    Some(home.join(".cache").join("maho").join("puppeteer"))
}

/// How often a running `curl` or `unzip` is checked for its end.
const EXIT_POLL: Duration = Duration::from_millis(50);

/// Downloads `url` to the file at the second path.
pub type Fetch<'a> = &'a dyn Fn(&str, &Path) -> Result<(), String>;
/// Unpacks the archive at the first path into the directory at the second.
pub type Unpack<'a> = &'a dyn Fn(&Path, &Path) -> Result<(), String>;

/// Runs `command` to its end; it is killed when the current tool call is aborted.
fn run(command: &mut Command, what: &str) -> Result<(), String> {
    let cannot_run = |error: std::io::Error| format!("cannot run {what}: {error}");
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(cannot_run)?;
    // Read on the side, so that a long error message cannot block the command.
    let errors = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text);
            String::from_utf8_lossy(&text).trim().to_owned()
        })
    });
    let status = loop {
        if let Some(status) = child.try_wait().map_err(cannot_run)? {
            break status;
        }
        if let Err(aborted) = interrupt::sleep(EXIT_POLL) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(aborted);
        }
    };
    if status.success() {
        return Ok(());
    }
    let errors = errors.and_then(|reader| reader.join().ok());
    Err(format!(
        "{what} failed ({status}): {}",
        errors.unwrap_or_default()
    ))
}

/// `downloadFile` over the system `curl`.
pub fn curl_fetch(url: &str, archive: &Path) -> Result<(), String> {
    run(
        Command::new("curl")
            .args([
                "--fail",
                "--location",
                "--silent",
                "--show-error",
                "--output",
            ])
            .arg(archive)
            .arg(url),
        "curl",
    )
}

/// `unpackArchive` for zip archives.
pub fn system_unzip(archive: &Path, dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    if cfg!(windows) {
        run(
            Command::new("tar")
                .arg("-xf")
                .arg(archive)
                .arg("-C")
                .arg(dir),
            "tar",
        )
    } else {
        run(
            Command::new("unzip")
                .args(["-q", "-o"])
                .arg(archive)
                .arg("-d")
                .arg(dir),
            "unzip",
        )
    }
}

/// How a managed browser is installed.
pub struct Installer<'a> {
    pub cache_dir: PathBuf,
    pub platform: BrowserPlatform,
    pub build_id: String,
    pub fetch: Fetch<'a>,
    pub unpack: Unpack<'a>,
}

impl Installer<'_> {
    pub fn executable_path(&self) -> PathBuf {
        compute_executable_path(&self.cache_dir, self.platform, &self.build_id)
    }

    /// `install`: returns the executable, downloading and unpacking it when it is missing.
    pub fn install(&self) -> Result<PathBuf, String> {
        let executable = self.executable_path();
        if executable.is_file() {
            return Ok(executable);
        }
        let url = download_url(self.platform, &self.build_id);
        let browser_root = self.cache_dir.join("chrome");
        std::fs::create_dir_all(&browser_root)
            .map_err(|error| format!("{}: {error}", browser_root.display()))?;
        remove_abandoned(&browser_root);
        let fixed_archive = browser_root.join(url.rsplit('/').next().unwrap_or("chrome.zip"));
        let archive = unique_temp_path(&fixed_archive);
        let staging = unique_temp_path(&self.output());
        let outcome = (self.fetch)(&url, &archive)
            .and_then(|()| (self.unpack)(&archive, &staging))
            .and_then(|()| self.publish(&staging));
        discard(&archive);
        discard(&staging);
        outcome?;
        // Earlier versions downloaded to this name; what is left there may be cut off.
        discard(&fixed_archive);
        Ok(executable)
    }

    fn output(&self) -> PathBuf {
        installation_dir(&self.cache_dir, self.platform, &self.build_id)
    }

    /// Moves the unpacked `staging` folder to its place, unless another process was faster.
    fn publish(&self, staging: &Path) -> Result<(), String> {
        let relative = relative_executable_path(self.platform);
        let is_complete = |dir: &Path| dir.join(&relative).is_file();
        if !is_complete(staging) {
            return Err(format!(
                "Chrome for Testing archive did not contain {}",
                relative.display()
            ));
        }
        let output = self.output();
        if is_complete(&output) {
            return Ok(());
        }
        if output.symlink_metadata().is_ok() {
            // Looked at again after the move and before anything is deleted: until then another
            // process may have put its complete folder there.
            let aside = unique_temp_path(&output);
            if rename_over(&output, &aside).is_ok() {
                if is_complete(&aside) {
                    let _ = rename_over(&aside, &output);
                } else {
                    discard(&aside);
                }
            }
        }
        match rename_over(staging, &output) {
            Err(error) if !is_complete(&output) => Err(format!(
                "cannot move Chrome for Testing to {}: {error}",
                output.display()
            )),
            _ => Ok(()),
        }
    }
}

/// Deletes a file or folder of the cache. What cannot be deleted stays for [`remove_abandoned`].
fn discard(path: &Path) {
    if std::fs::remove_file(path).is_err() {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// Deletes the archives and folders of installs whose process is gone.
fn remove_abandoned(browser_root: &Path) {
    for entry in std::fs::read_dir(browser_root)
        .into_iter()
        .flatten()
        .flatten()
    {
        let owner = entry.file_name().to_str().and_then(temp_owner);
        if owner.is_some_and(|pid| probe(pid) == ProcessProbe::Dead) {
            discard(&entry.path());
        }
    }
}

/// The process id in a name made by [`unique_temp_path`]: `<name>.<pid>.<counter>.<random>.tmp`.
fn temp_owner(name: &str) -> Option<u32> {
    name.strip_suffix(".tmp")?.rsplit('.').nth(2)?.parse().ok()
}

/// Which window the executable is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// The automation browser.
    Browser,
    /// An interactive sign-in window: Google rejects automation-controlled Edge, so Edge is
    /// replaced with Chrome for Testing (`ensureSignInChromiumExecutable`).
    SignIn,
}

/// Inputs of [`ensure_chromium_executable`].
pub struct Resolve<'a> {
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// `"macos"`, `"linux"` or `"windows"`.
    pub os: &'a str,
    /// The system browser lookup (`resolveSystemChromium`).
    pub system: &'a dyn Fn() -> Option<PathBuf>,
    /// Installs the managed browser (`ensureManagedChromium`); `Ok(None)` when the platform is
    /// unknown.
    pub managed: &'a dyn Fn() -> Result<Option<PathBuf>, String>,
    /// Caches the result of the managed install or its macOS system fallback
    /// (`chromiumExecutablePromise`), so a failed download is not retried once a fallback
    /// was chosen. Errors are not cached.
    pub resolved: &'a Mutex<Option<PathBuf>>,
}

fn env_override(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    EXECUTABLE_ENV
        .iter()
        .find_map(|key| env(key).filter(|value| !value.trim().is_empty()))
        .map(|value| PathBuf::from(value.trim()))
}

/// `ensureChromiumExecutable` (and the sign-in variant): an explicit executable variable wins;
/// macOS prefers Chrome for Testing and falls back to a system Chrome; elsewhere a system
/// browser is used and Chrome for Testing is downloaded only when none exists.
pub fn ensure_chromium_executable(
    resolve: &Resolve<'_>,
    purpose: Purpose,
) -> Result<Option<PathBuf>, String> {
    let chosen = resolve_executable(resolve)?;
    if purpose == Purpose::Browser
        || !is_microsoft_edge_executable(chosen.as_ref().and_then(|path| path.to_str()))
    {
        return Ok(chosen);
    }
    (resolve.managed)().map_err(|error| {
        format!(
            "Browser sign-in cannot use Microsoft Edge and Chrome for Testing is unavailable: {error}. Set PUPPETEER_EXECUTABLE_PATH to a Chrome or Chromium binary."
        )
    })
}

fn resolve_executable(resolve: &Resolve<'_>) -> Result<Option<PathBuf>, String> {
    if let Some(path) = env_override(resolve.env) {
        return Ok(Some(path));
    }
    let prefer_managed = resolve.os == "macos";
    if !prefer_managed && let Some(system) = (resolve.system)() {
        return Ok(Some(system));
    }
    memoised(resolve.resolved, || match (resolve.managed)() {
        Ok(path) => Ok(path),
        Err(error) => {
            // A download the user stopped says nothing about the browser to use from now on.
            if prefer_managed
                && !interrupt::is_aborted()
                && let Some(system) = (resolve.system)()
            {
                eprintln!(
                    "Chrome for Testing unavailable ({error}); falling back to the system Chrome bundle {}. On macOS this can let the headless browser daemon capture your link clicks (#8673). Set PUPPETEER_EXECUTABLE_PATH to a dedicated Chromium to avoid this.",
                    system.display()
                );
                return Ok(Some(system));
            }
            Err(format!(
                "Failed to install Chromium: {error}. Set PUPPETEER_EXECUTABLE_PATH to use an existing Chrome/Chromium binary, or install one manually."
            ))
        }
    })
}

fn current_os() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

/// [`ensure_chromium_executable`] with the process environment, the system browser lookup and a
/// `curl` + `unzip` install into [`cache_dir`].
pub fn ensure_chromium_executable_from_env(purpose: Purpose) -> Result<Option<PathBuf>, String> {
    let env = |key: &str| std::env::var(key).ok();
    let os = current_os();
    let system = || find_system_executable(&env);
    let managed = || memoised(&MANAGED_EXECUTABLE, install_managed);
    ensure_chromium_executable(
        &Resolve {
            env: &env,
            os,
            system: &system,
            managed: &managed,
            resolved: &RESOLVED_EXECUTABLE,
        },
        purpose,
    )
}

/// `ensureManagedChromium`: Chrome for Testing in [`cache_dir`], downloaded when missing.
fn install_managed() -> Result<Option<PathBuf>, String> {
    let env = |key: &str| std::env::var(key).ok();
    let Some(platform) = detect_browser_platform(current_os(), std::env::consts::ARCH) else {
        return Ok(None);
    };
    let cache =
        cache_dir(&env, account_home).ok_or("cannot determine the browser cache directory")?;
    let installer = Installer {
        cache_dir: cache,
        platform,
        build_id: CHROME_BUILD_ID.to_owned(),
        fetch: &curl_fetch,
        unpack: &system_unzip,
    };
    if !installer.executable_path().exists() {
        eprintln!(
            "Downloading Chrome for Testing {CHROME_BUILD_ID} ({}) into {} (first browser use)",
            platform.as_str(),
            installer.cache_dir.display()
        );
    }
    installer.install().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn platforms_urls_and_cache_paths_follow_puppeteer_browsers() {
        assert_eq!(
            detect_browser_platform("linux", "x86_64"),
            Some(BrowserPlatform::Linux)
        );
        assert_eq!(
            detect_browser_platform("macos", "aarch64"),
            Some(BrowserPlatform::MacArm)
        );
        assert_eq!(
            detect_browser_platform("windows", "x86"),
            Some(BrowserPlatform::Win32)
        );
        assert_eq!(detect_browser_platform("freebsd", "x86_64"), None);
        assert_eq!(
            download_url(BrowserPlatform::Linux, "150.0.7871.24"),
            "https://storage.googleapis.com/chrome-for-testing-public/150.0.7871.24/linux64/chrome-linux64.zip"
        );
        assert_eq!(
            download_url(BrowserPlatform::MacArm, "1.2.3.4"),
            "https://storage.googleapis.com/chrome-for-testing-public/1.2.3.4/mac-arm64/chrome-mac-arm64.zip"
        );
        let cache = Path::new("/c");
        assert_eq!(
            compute_executable_path(cache, BrowserPlatform::Linux, "9.9"),
            Path::new("/c/chrome/linux-9.9/chrome-linux64/chrome")
        );
        assert_eq!(
            compute_executable_path(cache, BrowserPlatform::Mac, "9.9"),
            Path::new(
                "/c/chrome/mac-9.9/chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
            )
        );
        assert_eq!(
            compute_executable_path(cache, BrowserPlatform::Win64, "9.9"),
            Path::new("/c/chrome/win64-9.9/chrome-win64/chrome.exe")
        );
    }

    #[test]
    fn the_cache_dir_honours_overrides() {
        let env = |key: &str| match key {
            "XDG_CACHE_HOME" => Some("/x".to_owned()),
            "HOME" => Some("/h".to_owned()),
            _ => None,
        };
        let account = || Some(PathBuf::from("/a"));
        assert_eq!(
            cache_dir(&env, account),
            Some(PathBuf::from("/x/maho/puppeteer"))
        );
        let home_only = |key: &str| (key == "HOME").then(|| "/h".to_owned());
        assert_eq!(
            cache_dir(&home_only, account),
            Some(PathBuf::from("/h/.cache/maho/puppeteer"))
        );
        let explicit = |key: &str| (key == "MAHO_BROWSER_CACHE").then(|| "/m".to_owned());
        assert_eq!(cache_dir(&explicit, account), Some(PathBuf::from("/m")));
        let blank = |_: &str| Some(" ".to_owned());
        for env in [&blank as &dyn Fn(&str) -> Option<String>, &|_: &str| None] {
            assert_eq!(
                cache_dir(env, account),
                Some(PathBuf::from("/a/.cache/maho/puppeteer"))
            );
            assert_eq!(cache_dir(env, || None), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_abort_ends_the_running_download() {
        let call = interrupt::Interrupt::default();
        let (sender, outcome) = std::sync::mpsc::channel();
        let download = call.clone();
        std::thread::spawn(move || {
            let ran = download.enter(|| run(Command::new("sleep").arg("600"), "sleep"));
            let _ = sender.send(ran);
        });
        call.abort("stopped");
        let ran = outcome.recv_timeout(Duration::from_secs(30));
        assert_eq!(ran, Ok(Err("stopped".to_owned())));
    }

    /// Accepts only a whole archive (`zip`), as unzip does, and unpacks `text` as the executable.
    fn unpack_whole(archive: &Path, out: &Path, text: &str) -> Result<(), String> {
        let executable = out.join(relative_executable_path(BrowserPlatform::Linux));
        std::fs::create_dir_all(executable.parent().unwrap_or(out)).map_err(|e| e.to_string())?;
        if std::fs::read(archive).map_err(|e| e.to_string())? != b"zip" {
            return Err("unzip failed".into());
        }
        std::fs::write(&executable, text).map_err(|e| e.to_string())
    }

    fn unpack(archive: &Path, out: &Path) -> Result<(), String> {
        unpack_whole(archive, out, "new")
    }

    fn fetch_whole(_: &str, archive: &Path) -> Result<(), String> {
        std::fs::write(archive, b"zip").map_err(|error| error.to_string())
    }

    fn installer<'a>(cache_dir: &Path, fetch: Fetch<'a>, unpack: Unpack<'a>) -> Installer<'a> {
        Installer {
            cache_dir: cache_dir.to_path_buf(),
            platform: BrowserPlatform::Linux,
            build_id: "1.0".into(),
            fetch,
            unpack,
        }
    }

    /// The names in `<cache>/chrome`, sorted.
    fn cached(cache_dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(cache_dir.join("chrome"))
            .expect("browser root")
            .map(|entry| {
                let name = entry.expect("entry").file_name();
                name.to_string_lossy().into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn install_downloads_unpacks_and_removes_the_archive_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fetched = Cell::new(0);
        let fetch = |url: &str, archive: &Path| -> Result<(), String> {
            fetched.set(fetched.get() + 1);
            assert!(url.ends_with("/linux64/chrome-linux64.zip"), "{url}");
            fetch_whole(url, archive)
        };
        let installer = installer(dir.path(), &fetch, &unpack);
        assert_eq!(installer.install(), Ok(installer.executable_path()));
        assert_eq!(cached(dir.path()), ["linux-1.0"]);
        assert_eq!(installer.install(), Ok(installer.executable_path()));
        assert_eq!(
            fetched.get(),
            1,
            "an installed browser is not downloaded again"
        );
    }

    #[test]
    fn install_repairs_a_folder_without_its_executable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = installation_dir(dir.path(), BrowserPlatform::Linux, "1.0");
        std::fs::create_dir_all(output.join("chrome-linux64/locales")).expect("broken install");
        std::fs::write(output.join("chrome-linux64/icudtl.dat"), b"cut").expect("broken install");
        let offline = |_: &str, _: &Path| -> Result<(), String> { Err("offline".into()) };
        assert_eq!(
            installer(dir.path(), &offline, &unpack).install(),
            Err("offline".to_owned())
        );
        let installer = installer(dir.path(), &fetch_whole, &unpack);
        assert_eq!(installer.install(), Ok(installer.executable_path()));
        assert!(!output.join("chrome-linux64/icudtl.dat").exists());
        assert_eq!(cached(dir.path()), ["linux-1.0"]);
    }

    #[test]
    fn a_truncated_archive_is_never_used_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("chrome")).expect("browser root");
        // What a killed download of an earlier version left.
        std::fs::write(dir.path().join("chrome/chrome-linux64.zip"), b"z").expect("old archive");
        let truncated = |_: &str, archive: &Path| -> Result<(), String> {
            std::fs::write(archive, b"zi").map_err(|error| error.to_string())
        };
        assert_eq!(
            installer(dir.path(), &truncated, &unpack).install(),
            Err("unzip failed".to_owned())
        );
        assert_eq!(cached(dir.path()), ["chrome-linux64.zip"]);
        let installer = installer(dir.path(), &fetch_whole, &unpack);
        assert_eq!(installer.install(), Ok(installer.executable_path()));
        assert_eq!(cached(dir.path()), ["linux-1.0"]);
    }

    #[test]
    fn an_archive_without_the_executable_is_not_installed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty = |_: &Path, out: &Path| -> Result<(), String> {
            std::fs::create_dir_all(out).map_err(|error| error.to_string())
        };
        let error = installer(dir.path(), &fetch_whole, &empty)
            .install()
            .expect_err("nothing to run");
        assert!(error.contains("did not contain"), "{error}");
        assert!(cached(dir.path()).is_empty());
    }

    #[test]
    fn the_install_of_a_faster_process_is_used_and_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = installation_dir(dir.path(), BrowserPlatform::Linux, "1.0");
        let raced = |archive: &Path, out: &Path| -> Result<(), String> {
            unpack_whole(archive, &output, "faster")?;
            unpack(archive, out)
        };
        let installer = installer(dir.path(), &fetch_whole, &raced);
        let executable = installer.install().expect("installed");
        assert_eq!(
            std::fs::read_to_string(executable).expect("executable"),
            "faster"
        );
        assert_eq!(cached(dir.path()), ["linux-1.0"]);
    }

    #[test]
    fn install_removes_what_killed_installs_left_but_not_what_a_live_one_uses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("chrome");
        let mut ended = Command::new(std::env::current_exe().expect("test executable"))
            .arg("--list")
            .stdout(Stdio::null())
            .spawn()
            .expect("start a process");
        ended.wait().expect("the process ends");
        let dead = ended.id();
        let live = format!("linux-1.0.{}.0.0123456789abcdef.tmp", std::process::id());
        std::fs::create_dir_all(root.join(format!("linux-1.0.{dead}.0.0123456789abcdef.tmp/part")))
            .expect("dead folder");
        std::fs::write(
            root.join(format!("chrome-linux64.zip.{dead}.1.0123456789abcdef.tmp")),
            b"zi",
        )
        .expect("dead archive");
        std::fs::create_dir_all(root.join(&live)).expect("live folder");
        let installer = installer(dir.path(), &fetch_whole, &unpack);
        assert_eq!(installer.install(), Ok(installer.executable_path()));
        assert_eq!(cached(dir.path()), ["linux-1.0".to_owned(), live]);
        assert_eq!(
            unique_temp_path(&root.join("linux-150.0.7871.24"))
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(temp_owner),
            Some(std::process::id())
        );
        assert_eq!(temp_owner("linux-150.0.7871.24"), None);
    }

    fn resolve_with(
        env: &dyn Fn(&str) -> Option<String>,
        os: &str,
        system: Option<&str>,
        managed: Result<Option<&str>, &str>,
        purpose: Purpose,
    ) -> Result<Option<PathBuf>, String> {
        let system_path = system.map(PathBuf::from);
        let managed_result = managed
            .map(|path| path.map(PathBuf::from))
            .map_err(str::to_owned);
        ensure_chromium_executable(
            &Resolve {
                env,
                os,
                system: &|| system_path.clone(),
                managed: &|| managed_result.clone(),
                resolved: &Mutex::new(None),
            },
            purpose,
        )
    }

    #[test]
    fn the_executable_override_wins_before_a_detected_system_chrome() {
        let env = |key: &str| (key == "PUPPETEER_EXECUTABLE_PATH").then(|| "/o/chrome".to_owned());
        let chosen = resolve_with(
            &env,
            "windows",
            Some("C:/PF/Google/Chrome/Application/chrome.exe"),
            Err("offline"),
            Purpose::Browser,
        );
        assert_eq!(chosen, Ok(Some(PathBuf::from("/o/chrome"))));
    }

    #[test]
    fn macos_prefers_chrome_for_testing_over_a_system_chrome() {
        let none = |_: &str| -> Option<String> { None };
        let system = "/Users/u/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        assert_eq!(
            resolve_with(
                &none,
                "macos",
                Some(system),
                Ok(Some("/cft")),
                Purpose::Browser
            ),
            Ok(Some(PathBuf::from("/cft")))
        );
        assert_eq!(
            resolve_with(
                &none,
                "macos",
                Some(system),
                Err("offline"),
                Purpose::Browser
            ),
            Ok(Some(PathBuf::from(system)))
        );
        assert_eq!(
            resolve_with(
                &none,
                "linux",
                Some("/usr/bin/chromium"),
                Ok(Some("/cft")),
                Purpose::Browser
            ),
            Ok(Some(PathBuf::from("/usr/bin/chromium")))
        );
        assert_eq!(
            resolve_with(&none, "linux", None, Ok(Some("/cft")), Purpose::Browser),
            Ok(Some(PathBuf::from("/cft")))
        );
        assert!(
            resolve_with(&none, "linux", None, Err("offline"), Purpose::Browser)
                .err()
                .is_some_and(|error| error.starts_with("Failed to install Chromium: offline"))
        );
    }

    #[test]
    fn the_macos_system_fallback_is_cached_after_a_failed_install() {
        let none = |_: &str| -> Option<String> { None };
        let system = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        let installs = std::sync::atomic::AtomicUsize::new(0);
        let managed = || -> Result<Option<PathBuf>, String> {
            installs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("offline".into())
        };
        let fallback = Mutex::new(None);
        let mac = |system: Option<&str>, slot: &Mutex<Option<PathBuf>>| {
            let system_path = system.map(PathBuf::from);
            ensure_chromium_executable(
                &Resolve {
                    env: &none,
                    os: "macos",
                    system: &|| system_path.clone(),
                    managed: &managed,
                    resolved: slot,
                },
                Purpose::Browser,
            )
        };
        for _ in 0..3 {
            assert_eq!(
                mac(Some(system), &fallback),
                Ok(Some(PathBuf::from(system)))
            );
        }
        assert_eq!(
            installs.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the fallback is reused, the download is not retried"
        );
        // Without a fallback the failure is not cached: each call retries the install.
        let failing = Mutex::new(None);
        for _ in 0..2 {
            assert!(mac(None, &failing).is_err());
        }
        assert_eq!(installs.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn sign_in_replaces_microsoft_edge_with_chrome_for_testing() {
        let edge = "C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe";
        let env = move |key: &str| (key == "PUPPETEER_EXECUTABLE_PATH").then(|| edge.to_owned());
        assert_eq!(
            resolve_with(&env, "windows", None, Ok(Some("/cft")), Purpose::SignIn),
            Ok(Some(PathBuf::from("/cft")))
        );
        assert_eq!(
            resolve_with(&env, "windows", None, Ok(Some("/cft")), Purpose::Browser),
            Ok(Some(PathBuf::from(edge)))
        );
        assert!(
            resolve_with(&env, "windows", None, Err("offline"), Purpose::SignIn)
                .err()
                .is_some_and(|error| error.contains("cannot use Microsoft Edge"))
        );
    }

    #[test]
    fn the_managed_install_runs_once_and_failures_are_retried() {
        let slot = Mutex::new(None);
        let installs = std::sync::atomic::AtomicUsize::new(0);
        assert_eq!(
            memoised(&slot, || Err("offline".into())),
            Err("offline".to_owned())
        );
        let start = std::sync::Barrier::new(4);
        let results: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        memoised(&slot, || {
                            installs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Ok(Some(PathBuf::from("/cache/chrome")))
                        })
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().ok())
                .collect()
        });
        assert_eq!(installs.load(std::sync::atomic::Ordering::SeqCst), 1);
        for result in results {
            assert_eq!(result, Some(Ok(Some(PathBuf::from("/cache/chrome")))));
        }
    }

    /// Downloads the real Chrome for Testing build (needs network, curl and unzip). Run it with
    /// `MAHO_BROWSER_DOWNLOAD_TEST=1` and `--run-ignored ignored-only`.
    #[test]
    #[ignore = "needs MAHO_BROWSER_DOWNLOAD_TEST"]
    fn real_download_installs_a_runnable_browser() {
        assert!(
            std::env::var_os("MAHO_BROWSER_DOWNLOAD_TEST").is_some(),
            "MAHO_BROWSER_DOWNLOAD_TEST is not set"
        );
        let Some(platform) = detect_browser_platform(current_os(), std::env::consts::ARCH) else {
            panic!("no Chrome for Testing build for this platform");
        };
        let Ok(dir) = tempfile::tempdir() else {
            panic!("no tempdir")
        };
        let installer = Installer {
            cache_dir: dir.path().to_path_buf(),
            platform,
            build_id: CHROME_BUILD_ID.into(),
            fetch: &curl_fetch,
            unpack: &system_unzip,
        };
        let exe = installer
            .install()
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(maho_support::is_executable_file(&exe), "{}", exe.display());
    }
}
