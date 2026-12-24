//! Port of senpi packages/ai/src/utils/pi-user-agent.ts.

use crate::types::ProviderHeaders;

fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

// PERF-DIVERGENCE(senpi pi-user-agent): upstream reads `os.release()`, a syscall; this port spawned `uname -r` on the async runtime thread when the first provider request built its user agent, and the Codex user agent spawned it a second time. Linux now reads the same string from procfs and all callers share one lookup per process.
/// `os.release()`: the kernel release on Unix and `<major>.<minor>.<build>` on Windows, looked up
/// once per process. Empty when the system does not tell.
pub fn os_release() -> &'static str {
    static RELEASE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| sysinfo_release().unwrap_or_default());
    RELEASE.as_str()
}

#[cfg(unix)]
fn sysinfo_release() -> Option<String> {
    if cfg!(target_os = "linux")
        && let Ok(release) = std::fs::read_to_string("/proc/sys/kernel/osrelease")
    {
        return Some(release.trim().to_owned());
    }
    let output = std::process::Command::new("uname")
        .arg("-r")
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(windows)]
fn sysinfo_release() -> Option<String> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // `/d` keeps the output of a user's AutoRun command out.
    let output = std::process::Command::new("cmd")
        .args(["/d", "/c", "ver"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    parse_windows_ver(&String::from_utf8_lossy(&output.stdout))
}

/// `10.0.22631` from `Microsoft Windows [Version 10.0.22631.4317]`. The word before the number is
/// translated on some systems, and may be in a legacy code page.
#[cfg(any(windows, test))]
fn parse_windows_ver(text: &str) -> Option<String> {
    let (_, bracket) = text.split_once('[')?;
    let (inside, _) = bracket.rsplit_once(']')?;
    inside.split_whitespace().find_map(|word| {
        let parts: Vec<&str> = word.split('.').take(3).collect();
        (parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())))
        .then(|| parts.join("."))
    })
}

#[cfg(not(any(unix, windows)))]
fn sysinfo_release() -> Option<String> {
    None
}

/// `pi (<platform> <release>; <arch>)` with Node's platform and arch names.
pub fn get_pi_user_agent() -> String {
    static AGENT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!("pi ({} {}; {})", node_platform(), os_release(), node_arch())
    });
    AGENT.clone()
}

pub fn force_pi_user_agent(headers: &mut ProviderHeaders) {
    headers.retain(|name, _| !name.eq_ignore_ascii_case("user-agent"));
    headers.insert("User-Agent".to_owned(), Some(get_pi_user_agent()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_release_is_what_uname_prints() {
        let output = std::process::Command::new("uname")
            .arg("-r")
            .output()
            .expect("uname");
        assert_eq!(os_release(), String::from_utf8_lossy(&output.stdout).trim());
    }

    #[test]
    fn the_release_of_this_system_is_known() {
        let release = os_release();
        assert!(
            release.starts_with(|first: char| first.is_ascii_digit()),
            "{release:?}"
        );
    }

    #[test]
    fn the_windows_release_is_read_in_every_language() {
        let korean_cp949 = String::from_utf8_lossy(
            b"\r\nMicrosoft Windows [\xb9\xf6\xc0\xfc 10.0.26100.4317]\r\n",
        );
        for (text, expected) in [
            (
                "\r\nMicrosoft Windows [Version 10.0.22631.4317]\r\n",
                Some("10.0.22631"),
            ),
            (
                "\r\nMicrosoft Windows [버전 10.0.26100.4317]\r\n",
                Some("10.0.26100"),
            ),
            (&*korean_cp949, Some("10.0.26100")),
            ("Microsoft Windows [Version 10.0]", None),
            ("no version here", None),
            ("", None),
        ] {
            assert_eq!(parse_windows_ver(text).as_deref(), expected, "{text:?}");
        }
    }

    #[test]
    fn forces_a_single_pi_user_agent_header() {
        let mut headers: ProviderHeaders = [
            ("user-agent".to_owned(), Some("x".to_owned())),
            ("Accept".to_owned(), None),
        ]
        .into_iter()
        .collect();
        force_pi_user_agent(&mut headers);
        assert_eq!(headers.len(), 2);
        let agent = headers["User-Agent"].clone().expect("agent");
        assert!(
            agent.starts_with(&format!("pi ({} ", node_platform()))
                && agent.ends_with(&format!("; {})", node_arch()))
        );
    }
}
