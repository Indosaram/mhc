//! Port of senpi packages/ai/src/auth/oauth/kimi-identity.ts.
//!
//! The agent dir and its env override carry the maho brand (D-M7): `MAHO_CODING_AGENT_DIR` and
//! `~/.omo/agent`, resolved by `utils/agent_dir.rs`.

use crate::utils::agent_dir::agent_dir;
use crate::utils::pi_user_agent::os_release;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

const KIMI_CLIENT_PLATFORM: &str = "kimi_cli";
const KIMI_CLIENT_VERSION: &str = "1.0";
const DEVICE_ID_FILENAME: &str = "kimi-device-id";

thread_local! {
    static ENV_OVERRIDES: RefCell<Vec<HashMap<String, Option<String>>>> = const { RefCell::new(Vec::new()) };
}

pub fn env_value(name: &str) -> Option<String> {
    let overridden = ENV_OVERRIDES.with(|stack| {
        stack
            .borrow()
            .iter()
            .rev()
            .find_map(|layer| layer.get(name).cloned())
    });
    match overridden {
        Some(value) => value,
        None => std::env::var(name).ok(),
    }
}

pub fn with_env_overrides<R>(vars: &[(&str, Option<&str>)], f: impl FnOnce() -> R) -> R {
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            ENV_OVERRIDES.with(|stack| {
                stack.borrow_mut().pop();
            });
        }
    }
    let layer: HashMap<String, Option<String>> = vars
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.map(str::to_string)))
        .collect();
    ENV_OVERRIDES.with(|stack| stack.borrow_mut().push(layer));
    let _pop = Pop;
    f()
}

fn sanitize_header_value(value: &str, fallback: &str) -> String {
    let sanitized: String = value
        .chars()
        .filter(|ch| ('\u{20}'..='\u{7e}').contains(ch))
        .collect();
    let sanitized = sanitized.trim();
    if sanitized.is_empty() {
        fallback.to_string()
    } else {
        sanitized.to_string()
    }
}

fn platform() -> String {
    match std::env::consts::OS {
        "macos" => "macOS".to_string(),
        "windows" => "Windows".to_string(),
        "linux" => "Linux".to_string(),
        other => other.to_string(),
    }
}

fn arch() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "x64".to_string(),
        "aarch64" => "arm64".to_string(),
        "x86" => "ia32".to_string(),
        other => other.to_string(),
    }
}

fn hostname() -> String {
    if let Some(name) = env_value("HOSTNAME")
        && !name.trim().is_empty()
    {
        return name;
    }
    // PERF-DIVERGENCE(senpi kimi identity): upstream calls os.hostname() per header build; this port asks the system once per process. The env override is still read each call.
    static HOSTNAME: OnceLock<String> = OnceLock::new();
    HOSTNAME
        .get_or_init(|| gethostname::gethostname().to_string_lossy().into_owned())
        .clone()
}

fn device_model() -> &'static str {
    static DEVICE_MODEL: OnceLock<String> = OnceLock::new();
    DEVICE_MODEL.get_or_init(|| {
        let current = platform();
        [current, os_release().to_string(), arch()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string()
    })
}

fn mint_device_id() -> String {
    uuid::Uuid::new_v4().to_string().replace('-', "")
}

fn read_or_mint_device_id(directory: &Path) -> String {
    let path = directory.join(DEVICE_ID_FILENAME);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let existing = existing.trim();
        if !existing.is_empty() {
            return existing.to_string();
        }
    }

    let minted = mint_device_id();
    if std::fs::create_dir_all(directory).is_ok()
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
    {
        use std::io::Write as _;
        let _ = file.write_all(format!("{minted}\n").as_bytes());
        #[cfg(unix)]
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    minted
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

/// Device ids memoized per agent directory. The cache is keyed by directory because each agent
/// dir holds its own `kimi-device-id` file: keying by process alone would hand one directory's
/// id to another. Without an agent directory the id lives here only.
type DeviceIds = HashMap<Option<PathBuf>, String>;

static CACHED_DEVICE_ID: LazyLock<Mutex<DeviceIds>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn device_id() -> String {
    let mut cached = CACHED_DEVICE_ID.lock().unwrap_or_else(|p| p.into_inner());
    device_id_in(&mut cached, agent_dir(env_value))
}

fn device_id_in(cached: &mut DeviceIds, directory: Option<PathBuf>) -> String {
    cached
        .entry(directory)
        .or_insert_with_key(|directory| match directory {
            Some(directory) => read_or_mint_device_id(directory),
            None => mint_device_id(),
        })
        .clone()
}

pub fn reset_kimi_device_id_for_tests() {
    CACHED_DEVICE_ID
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
}

pub fn kimi_code_identity_headers() -> Vec<(String, String)> {
    vec![
        (
            "User-Agent".into(),
            format!("KimiCLI/{KIMI_CLIENT_VERSION}"),
        ),
        ("X-Msh-Platform".into(), KIMI_CLIENT_PLATFORM.to_string()),
        ("X-Msh-Version".into(), KIMI_CLIENT_VERSION.to_string()),
        (
            "X-Msh-Device-Name".into(),
            sanitize_header_value(&hostname(), "unknown"),
        ),
        (
            "X-Msh-Device-Model".into(),
            sanitize_header_value(device_model(), "unknown"),
        ),
        (
            "X-Msh-Os-Version".into(),
            sanitize_header_value(os_release(), "unknown"),
        ),
        (
            "X-Msh-Device-Id".into(),
            sanitize_header_value(&device_id(), "unknown"),
        ),
    ]
}

pub fn kimi_code_identity_header_map() -> HashMap<String, String> {
    kimi_code_identity_headers().into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::agent_dir::VARIABLES;

    fn header(name: &str) -> String {
        kimi_code_identity_header_map()
            .remove(name)
            .expect("identity header")
    }

    #[test]
    fn a_home_named_only_by_userprofile_holds_the_device_id() {
        let home = tempfile::tempdir().expect("temp dir");
        let mut vars: Vec<(&str, Option<&str>)> =
            VARIABLES.into_iter().map(|name| (name, None)).collect();
        vars.push(("HOME", None));
        vars.push(("USERPROFILE", home.path().to_str()));

        let sent = with_env_overrides(&vars, || header("X-Msh-Device-Id"));

        let stored =
            std::fs::read_to_string(home.path().join(".omo/agent").join(DEVICE_ID_FILENAME))
                .expect("the device id is stored under the home folder");
        assert_eq!(stored.trim(), sent);
    }

    #[test]
    fn without_a_home_one_device_id_is_kept_in_memory() {
        let mut cached = DeviceIds::new();
        let first = device_id_in(&mut cached, None);
        assert!(!first.is_empty());
        assert_eq!(device_id_in(&mut cached, None), first);
    }

    #[test]
    fn the_system_version_and_name_are_known() {
        let (version, name) = with_env_overrides(&[("HOSTNAME", None)], || {
            (header("X-Msh-Os-Version"), header("X-Msh-Device-Name"))
        });
        assert_eq!(version, os_release());
        assert_ne!(version, "unknown");
        assert_ne!(name, "unknown");
    }
}
