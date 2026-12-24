//! Finding a Chromium executable and the launch arguments.
//!
//! Port of oh-my-pi `packages/coding-agent/src/tools/browser/launch.ts`
//! (`systemChromiumCandidates`, `resolveSystemChromium`, `buildHeadlessLaunchArgs`, the
//! `PUPPETEER_EXECUTABLE_PATH` override and the `PUPPETEER_PROXY*` flags). The same file's Chrome
//! for Testing download lives in [`chrome_for_testing`] and its stealth patches in [`stealth`].
use maho_support::{ProgramSearch, account_home, find_program, home_dir_from, is_executable_file};
use std::path::{Path, PathBuf};

pub mod chrome_for_testing;
pub mod stealth;

/// Environment variables naming the browser executable, in precedence order.
pub const EXECUTABLE_ENV: &[&str] = &[
    "MAHO_BROWSER_PATH",
    "PUPPETEER_EXECUTABLE_PATH",
    "CHROME_PATH",
];

/// Default viewport (oh-my-pi `DEFAULT_VIEWPORT`).
pub const DEFAULT_VIEWPORT: (u32, u32) = (1365, 768);

const UNGOOGLED_CHROMIUM_FLATPAK_ID: &str = "io.github.ungoogled_software.ungoogled_chromium";

/// A Linux browser on `path_var`, on every host.
fn which(name: &str, path_var: Option<&str>) -> Option<PathBuf> {
    let search = ProgramSearch {
        env: &|variable: &str| {
            path_var
                .filter(|_| variable == "PATH")
                .map(std::ffi::OsString::from)
        },
        cwd: Path::new(""),
        windows: false,
    };
    find_program(name, &search)
}

/// System Chrome/Chromium/Edge locations for `platform` (`"macos"`, `"linux"`, `"windows"`). Without a
/// `home` the ones below it are left out.
pub fn system_candidates(
    platform: &str,
    home: Option<&Path>,
    path_var: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    match platform {
        "macos" => {
            let own = home.map(|home| home.join("Applications"));
            for root in std::iter::once(PathBuf::from("/Applications")).chain(own) {
                for app in [
                    "Google Chrome.app/Contents/MacOS/Google Chrome",
                    "Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta",
                    "Google Chrome Dev.app/Contents/MacOS/Google Chrome Dev",
                    "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
                    "Chromium.app/Contents/MacOS/Chromium",
                    "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                ] {
                    candidates.push(root.join(app));
                }
            }
        }
        "linux" => {
            for name in [
                "google-chrome-stable",
                "google-chrome",
                "chromium",
                "chromium-browser",
                "chrome",
            ] {
                candidates.extend(which(name, path_var));
            }
            for path in [
                "/usr/bin/google-chrome-stable",
                "/usr/bin/google-chrome",
                "/usr/bin/chromium",
                "/usr/bin/chromium-browser",
                "/snap/bin/chromium",
                "/var/lib/flatpak/exports/bin/com.google.Chrome",
                "/var/lib/flatpak/exports/bin/org.chromium.Chromium",
            ] {
                candidates.push(PathBuf::from(path));
            }
            if Path::new("/etc/NIXOS").exists() {
                candidates.extend(home.map(|home| home.join(".nix-profile/bin/chromium")));
                candidates.push(PathBuf::from("/run/current-system/sw/bin/chromium"));
            }
            for name in ["ungoogled-chromium", "ungoogled-chromium-browser"] {
                candidates.extend(which(name, path_var));
            }
            candidates.push(PathBuf::from("/usr/bin/ungoogled-chromium"));
            candidates.push(PathBuf::from("/usr/bin/ungoogled-chromium-browser"));
            candidates.push(
                Path::new("/var/lib/flatpak/exports/bin").join(UNGOOGLED_CHROMIUM_FLATPAK_ID),
            );
            candidates.extend(home.map(|home| {
                home.join(".local/share/flatpak/exports/bin")
                    .join(UNGOOGLED_CHROMIUM_FLATPAK_ID)
            }));
        }
        "windows" => {
            let program_files =
                env("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".to_owned());
            let program_files_x86 =
                env("ProgramFiles(x86)").unwrap_or_else(|| "C:\\Program Files (x86)".to_owned());
            let local_app_data = env("LOCALAPPDATA")
                .map(PathBuf::from)
                .or_else(|| home.map(|home| home.join("AppData").join("Local")));
            let program_files = PathBuf::from(program_files);
            let program_files_x86 = PathBuf::from(program_files_x86);
            candidates.push(program_files.join("Google\\Chrome\\Application\\chrome.exe"));
            candidates.push(program_files_x86.join("Google\\Chrome\\Application\\chrome.exe"));
            candidates.extend(
                local_app_data
                    .as_ref()
                    .map(|dir| dir.join("Google\\Chrome\\Application\\chrome.exe")),
            );
            candidates.push(program_files.join("Chromium\\Application\\chrome.exe"));
            candidates
                .extend(local_app_data.map(|dir| dir.join("Chromium\\Application\\chrome.exe")));
            candidates.push(program_files.join("Microsoft\\Edge\\Application\\msedge.exe"));
            candidates.push(program_files_x86.join("Microsoft\\Edge\\Application\\msedge.exe"));
        }
        _ => {}
    }
    candidates
}

fn current_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

/// The executable named by [`EXECUTABLE_ENV`], else the first system candidate that exists.
pub fn find_executable(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    for key in EXECUTABLE_ENV {
        if let Some(value) = env(key).filter(|value| !value.trim().is_empty()) {
            return Some(PathBuf::from(value.trim()));
        }
    }
    find_system_executable(env)
}

/// The first installed system Chrome/Chromium/Edge (oh-my-pi `resolveSystemChromium`).
pub fn find_system_executable(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let home = home_dir_from(|key| env(key).map(Into::into), account_home);
    let path_var = env("PATH");
    let mut seen = std::collections::HashSet::new();
    system_candidates(
        current_platform(),
        home.as_deref(),
        path_var.as_deref(),
        env,
    )
    .into_iter()
    .filter(|candidate| seen.insert(candidate.clone()))
    .find(|candidate| is_executable_file(candidate))
}

fn truthy(value: Option<String>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Per-launch features.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchFeatures {
    pub ignore_https_errors: bool,
    pub allow_file_access: bool,
}

/// Told to the user when [`launch_args`] turned the sandbox off.
pub const ROOT_NOTICE: &str = "Chrome runs without its sandbox because mhc runs as root.";

/// Whether this process is root on Linux, where Chrome exits at once unless its sandbox is off.
pub fn runs_as_root() -> bool {
    #[cfg(target_os = "linux")]
    {
        nix::unistd::geteuid().is_root()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Advice for a launch that failed with `output` because the system refuses Chrome its sandbox.
pub fn sandbox_hint(output: &str) -> Option<&'static str> {
    ["No usable sandbox", "The SUID sandbox helper binary"]
        .iter()
        .any(|message| output.contains(message))
        .then_some("This system does not let Chrome create its sandbox: unprivileged user namespaces are blocked. mhc keeps the sandbox on. Allow user namespaces for this browser (on Ubuntu 23.10 and later with an AppArmor profile), or install Google Chrome from its package and use that.")
}

/// Base Chromium argv (oh-my-pi `buildHeadlessLaunchArgs` without the WebMCP feature flag) plus
/// the profile, headless and first-run switches the puppeteer launcher adds on its own.
///
/// The sandbox is turned off only for `is_root` ([`runs_as_root`]): Chrome has no other way to run then.
pub fn launch_args(
    viewport: (u32, u32),
    headless: bool,
    user_data_dir: &Path,
    features: &LaunchFeatures,
    is_root: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    let mut args = vec![
        "--disable-blink-features=AutomationControlled".to_owned(),
        "--hide-scrollbars".to_owned(),
        format!("--window-size={},{}", viewport.0, viewport.1),
        format!("--user-data-dir={}", user_data_dir.display()),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
        "--disable-background-networking".to_owned(),
        "--disable-dev-shm-usage".to_owned(),
        "--mute-audio".to_owned(),
    ];
    if headless {
        args.push("--headless=new".to_owned());
    }
    if is_root {
        args.push("--no-sandbox".to_owned());
    }
    if features.ignore_https_errors {
        args.push("--ignore-certificate-errors".to_owned());
    }
    if features.allow_file_access {
        args.push("--allow-file-access-from-files".to_owned());
    }
    if let Some(proxy) = env("PUPPETEER_PROXY").filter(|proxy| !proxy.is_empty()) {
        args.push(format!("--proxy-server={proxy}"));
        if truthy(env("PUPPETEER_PROXY_BYPASS_LOOPBACK")) {
            args.push("--proxy-bypass-list=<-loopback>".to_owned());
        }
    }
    if truthy(env("PUPPETEER_PROXY_IGNORE_CERT_ERRORS"))
        && !args.iter().any(|arg| arg == "--ignore-certificate-errors")
    {
        args.push("--ignore-certificate-errors".to_owned());
    }
    args.push("about:blank".to_owned());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn env_override_wins_in_order() {
        let env = |key: &str| match key {
            "PUPPETEER_EXECUTABLE_PATH" => Some("/opt/b".to_owned()),
            "CHROME_PATH" => Some("/opt/c".to_owned()),
            _ => None,
        };
        assert_eq!(find_executable(&env), Some(PathBuf::from("/opt/b")));
        let env = |key: &str| (key == "MAHO_BROWSER_PATH").then(|| " /opt/a ".to_owned());
        assert_eq!(find_executable(&env), Some(PathBuf::from("/opt/a")));
    }

    #[test]
    fn candidates_cover_each_platform() {
        let home = Path::new("/home/u");
        let mac = system_candidates("macos", Some(home), None, &no_env);
        assert!(mac.contains(&PathBuf::from(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
        )));
        assert!(mac.contains(&home.join("Applications/Chromium.app/Contents/MacOS/Chromium")));
        let linux = system_candidates("linux", Some(home), None, &no_env);
        assert_eq!(
            linux.first(),
            Some(&PathBuf::from("/usr/bin/google-chrome-stable"))
        );
        assert!(linux.contains(&PathBuf::from("/snap/bin/chromium")));
        let windows = system_candidates("windows", Some(home), None, &|key: &str| {
            (key == "ProgramFiles").then(|| "D:\\PF".to_owned())
        });
        assert!(
            windows
                .contains(&PathBuf::from("D:\\PF").join("Google\\Chrome\\Application\\chrome.exe"))
        );
        assert!(system_candidates("plan9", Some(home), None, &no_env).is_empty());
        for platform in ["macos", "linux"] {
            let candidates = system_candidates(platform, None, None, &no_env);
            assert!(!candidates.is_empty(), "{platform}");
            // Not `is_absolute`: these are Unix paths on every host.
            assert!(
                candidates.iter().all(|path| path.starts_with("/")),
                "{candidates:?}"
            );
        }
    }

    #[test]
    fn path_lookup_finds_executables() {
        let Ok(dir) = tempfile::tempdir() else { return };
        let exe = dir.path().join("chromium");
        if std::fs::write(&exe, "#!/bin/sh\n").is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755));
        }
        let path_var = dir.path().display().to_string();
        let found = system_candidates("linux", None, Some(&path_var), &no_env);
        assert_eq!(found.first(), Some(&exe));
    }

    #[test]
    fn launch_args_follow_features_and_proxy_env() {
        let env = |key: &str| match key {
            "PUPPETEER_PROXY" => Some("http://proxy:8080".to_owned()),
            "PUPPETEER_PROXY_BYPASS_LOOPBACK" => Some("yes".to_owned()),
            "PUPPETEER_PROXY_IGNORE_CERT_ERRORS" => Some("1".to_owned()),
            _ => None,
        };
        let args = launch_args(
            (800, 600),
            true,
            Path::new("/tmp/p"),
            &LaunchFeatures {
                ignore_https_errors: true,
                allow_file_access: true,
            },
            false,
            &env,
        );
        assert!(
            !args
                .iter()
                .any(|arg| matches!(arg.as_str(), "--no-sandbox" | "--disable-setuid-sandbox"))
        );
        assert!(args.contains(&"--window-size=800,600".to_owned()));
        assert!(args.contains(&"--user-data-dir=/tmp/p".to_owned()));
        assert!(args.contains(&"--headless=new".to_owned()));
        assert!(args.contains(&"--allow-file-access-from-files".to_owned()));
        assert!(args.contains(&"--proxy-server=http://proxy:8080".to_owned()));
        assert!(args.contains(&"--proxy-bypass-list=<-loopback>".to_owned()));
        assert_eq!(
            args.iter()
                .filter(|arg| *arg == "--ignore-certificate-errors")
                .count(),
            1
        );
        assert_eq!(args.last().map(String::as_str), Some("about:blank"));
        let headed = launch_args(
            DEFAULT_VIEWPORT,
            false,
            Path::new("/p"),
            &LaunchFeatures::default(),
            false,
            &no_env,
        );
        assert!(!headed.iter().any(|arg| arg.starts_with("--headless")));
    }

    #[test]
    fn only_root_runs_chrome_without_its_sandbox() {
        let sandbox_off = |is_root: bool| {
            launch_args(
                DEFAULT_VIEWPORT,
                true,
                Path::new("/p"),
                &LaunchFeatures::default(),
                is_root,
                &no_env,
            )
            .iter()
            .filter(|arg| *arg == "--no-sandbox")
            .count()
        };
        assert_eq!(sandbox_off(true), 1);
        assert_eq!(sandbox_off(false), 0);
    }

    #[test]
    fn only_a_refused_sandbox_gets_the_hint() {
        for output in [
            "[1:1:FATAL:zygote_host_impl_linux.cc(128)] No usable sandbox! If you are running on Ubuntu 23.10+",
            "The SUID sandbox helper binary was found, but is not configured correctly.",
        ] {
            assert!(sandbox_hint(output).is_some(), "{output}");
        }
        assert_eq!(sandbox_hint("cannot open display"), None);
    }
}
