//! Native equivalent of the API registration triggered by the upstream CLI imports, plus the
//! process environment senpi's entry modules assign at startup.
use std::collections::HashMap;

use maho_core::system_proxy::{SystemProxy, apply_system_proxy};

/// senpi `main.ts` `offlineMode`: `--offline` or a truthy brand-prefixed `OFFLINE`.
pub fn is_offline_mode(argv: &[String], env: &HashMap<String, String>) -> bool {
    argv.iter().any(|arg| arg == "--offline")
        || super::shared_host::is_truthy_env_flag(
            maho_core::brand::env_value("OFFLINE", env).as_deref(),
        )
}

/// senpi `cli.ts`/`cli-main.ts`/`rpc-entry.ts` (`scrubBrandFromEnvironment`, `PI_CODING_AGENT`,
/// `AI_AGENT`) and `main.ts:913-917` (offline mode): the environment the process continues with.
/// The brand profile must already be resolved, since the brand variable is removed here. The mark of a
/// headless gateway session is removed too: the sessions and commands it starts are ordinary ones.
pub fn startup_process_env(
    argv: &[String],
    env: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut next = env.clone();
    maho_core::brand::scrub_brand_from_environment(&mut next);
    next.remove(super::session_gateway::HEADLESS_ENV);
    next.insert("PI_CODING_AGENT".to_owned(), "true".to_owned());
    next.insert("AI_AGENT".to_owned(), maho_core::config::app_name());
    if is_offline_mode(argv, env) {
        next.insert("PI_OFFLINE".to_owned(), "1".to_owned());
        next.insert("PI_SKIP_VERSION_CHECK".to_owned(), "1".to_owned());
    }
    if !env.contains_key("PYTHONDONTWRITEBYTECODE")
        && !env.contains_key("PYTHONPYCACHEPREFIX")
        && let Some(prefix) = python_pycache_prefix(env)
    {
        next.insert("PYTHONPYCACHEPREFIX".to_owned(), prefix);
    }
    next
}

/// Where Python children keep their bytecode, so bundled skill scripts never write `__pycache__`
/// into the install directory: `<user cache dir>/mhc/pycache`. `None` when no cache dir is known.
fn python_pycache_prefix(env: &HashMap<String, String>) -> Option<String> {
    let non_empty = |key: &str| env.get(key).filter(|value| !value.is_empty());
    let cache_dir = if cfg!(windows) {
        std::path::PathBuf::from(non_empty("LOCALAPPDATA").or_else(|| non_empty("APPDATA"))?)
    } else if let Some(xdg) = non_empty("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        xdg
    } else {
        let home = maho_core::config::home_dir_in(env)?;
        if cfg!(target_os = "macos") {
            home.join("Library").join("Caches")
        } else {
            home.join(".cache")
        }
    };
    Some(
        cache_dir
            .join("mhc")
            .join("pycache")
            .to_string_lossy()
            .into_owned(),
    )
}

/// senpi `main.ts:944-945`: `applyHttpProxySettings(bootstrapSettingsManager.getGlobalSettings().httpProxy)`
/// over settings created with `projectTrusted: false`. The environment wins over the setting, and
/// `read_system` is asked only when neither names a proxy.
pub fn bootstrap_http_proxy_env(
    argv: &[String],
    cwd: &str,
    agent_dir: &str,
    home_dir: &str,
    env: &HashMap<String, String>,
    read_system: impl FnOnce() -> Result<Option<SystemProxy>, String>,
) -> Result<HashMap<String, String>, String> {
    let settings =
        maho_core::settings_manager::SettingsManager::create(cwd, agent_dir, home_dir, false);
    let proxy = settings
        .get_global()
        .get("httpProxy")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let mut next = env.clone();
    maho_core::http_dispatcher::apply_http_proxy_settings(
        proxy.as_deref(),
        argv.iter().any(|arg| arg == "--multi-session"),
        &mut next,
    )?;
    if let Err(error) = apply_system_proxy(&mut next, read_system) {
        eprintln!(
            "[proxy] the system proxy settings could not be read, connecting directly: {error}"
        );
    }
    Ok(next)
}

/// senpi `setupCli` `process.title = APP_NAME`: the name `ps`/`top` show. Linux sets the main thread's comm name
/// (`prctl(PR_SET_NAME)`, truncated to 15 bytes by the kernel); other platforms have no safe equivalent, so it is a
/// no-op there. Returns whether the title was applied.
pub fn set_process_title(title: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(name) = std::ffi::CString::new(process_title_bytes(title)) else {
            return false;
        };
        nix::sys::prctl::set_name(&name).is_ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = title;
        false
    }
}

/// The comm name the kernel keeps: at most 15 bytes, cut on a char boundary.
pub fn process_title_bytes(title: &str) -> &str {
    let mut end = title.len().min(15);
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    &title[..end]
}

pub fn register_builtin_apis() {
    maho_ai::compat::register_builtin_api_providers();
    maho_ai::providers::images::register_builtins::register_built_in_images_api_providers();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn startup_env_marks_the_agent_and_scrubs_the_brand_and_the_headless_mark() {
        let next = startup_process_env(
            &[],
            &env(&[
                (maho_core::brand::BRAND_ENV_VAR, r#"{"name":"qa"}"#),
                (super::super::session_gateway::HEADLESS_ENV, "1"),
                ("KEEP", "1"),
            ]),
        );
        assert_eq!(
            next.get("PI_CODING_AGENT").map(String::as_str),
            Some("true")
        );
        assert_eq!(next.get("AI_AGENT"), Some(&maho_core::config::app_name()));
        assert!(!next.contains_key(maho_core::brand::BRAND_ENV_VAR));
        assert!(!next.contains_key(super::super::session_gateway::HEADLESS_ENV));
        assert_eq!(next.get("KEEP").map(String::as_str), Some("1"));
        assert!(!next.contains_key("PI_OFFLINE"));
    }

    #[test]
    fn offline_flag_disables_network_and_version_check() {
        let next = startup_process_env(&["--offline".to_owned()], &HashMap::new());
        assert_eq!(next.get("PI_OFFLINE").map(String::as_str), Some("1"));
        assert_eq!(
            next.get("PI_SKIP_VERSION_CHECK").map(String::as_str),
            Some("1")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn given_no_python_bytecode_vars_when_starting_then_pycache_prefix_points_at_the_user_cache() {
        let next = startup_process_env(&[], &env(&[("XDG_CACHE_HOME", "/c"), ("HOME", "/h")]));
        assert_eq!(
            next.get("PYTHONPYCACHEPREFIX").map(String::as_str),
            Some("/c/mhc/pycache")
        );
        let next = startup_process_env(&[], &env(&[("XDG_CACHE_HOME", "rel"), ("HOME", "/h")]));
        assert_eq!(
            next.get("PYTHONPYCACHEPREFIX").map(String::as_str),
            Some("/h/.cache/mhc/pycache")
        );
        let next = startup_process_env(&[], &env(&[("HOME", ""), ("USERPROFILE", "/u")]));
        assert_eq!(
            next.get("PYTHONPYCACHEPREFIX").map(String::as_str),
            Some("/u/.cache/mhc/pycache")
        );
    }

    #[test]
    fn given_an_empty_user_pycache_prefix_when_starting_then_it_is_kept() {
        let next = startup_process_env(
            &[],
            &env(&[
                ("PYTHONPYCACHEPREFIX", ""),
                ("XDG_CACHE_HOME", "/c"),
                ("LOCALAPPDATA", "/c"),
            ]),
        );
        assert_eq!(
            next.get("PYTHONPYCACHEPREFIX").map(String::as_str),
            Some("")
        );
    }

    #[test]
    fn given_dont_write_bytecode_when_starting_then_no_pycache_prefix_is_added() {
        let next = startup_process_env(
            &[],
            &env(&[
                ("PYTHONDONTWRITEBYTECODE", "1"),
                ("XDG_CACHE_HOME", "/c"),
                ("LOCALAPPDATA", "/c"),
            ]),
        );
        assert!(!next.contains_key("PYTHONPYCACHEPREFIX"));
    }

    #[cfg(windows)]
    #[test]
    fn given_local_app_data_on_windows_when_starting_then_pycache_prefix_is_under_it() {
        let next = startup_process_env(&[], &env(&[("LOCALAPPDATA", r"C:\L")]));
        assert_eq!(
            next.get("PYTHONPYCACHEPREFIX").map(String::as_str),
            Some(r"C:\L\mhc\pycache")
        );
    }

    #[test]
    fn process_title_is_cut_to_the_kernel_comm_length_on_a_char_boundary() {
        assert_eq!(process_title_bytes("maho"), "maho");
        assert_eq!(
            process_title_bytes("a-very-long-product-name"),
            "a-very-long-pro"
        );
        assert_eq!(process_title_bytes("ééééééééé"), "ééééééé");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_title_sets_the_calling_threads_comm_name() {
        // A dedicated thread: PR_SET_NAME names the calling thread, so the test runner's threads are untouched.
        std::thread::spawn(|| {
            assert!(set_process_title("maho-title-test"));
            let comm = std::fs::read_to_string("/proc/thread-self/comm").expect("comm");
            assert_eq!(comm.trim_end(), "maho-title-test");
        })
        .join()
        .expect("title thread");
    }

    #[test]
    fn truthy_offline_env_enables_offline_mode() {
        assert!(is_offline_mode(&[], &env(&[("PI_OFFLINE", "yes")])));
        assert!(!is_offline_mode(&[], &env(&[("PI_OFFLINE", "0")])));
    }

    #[test]
    fn bootstrap_proxy_fills_unset_proxy_variables_only() {
        let root = tempfile::tempdir().expect("temp root");
        let agent = root.path().join("agent");
        std::fs::create_dir_all(&agent).expect("agent dir");
        std::fs::write(
            agent.join("settings.json"),
            r#"{"httpProxy":" http://proxy.local:8080 "}"#,
        )
        .expect("settings");
        let (cwd, agent, home) = (
            root.path().to_string_lossy(),
            agent.to_string_lossy(),
            root.path().to_string_lossy(),
        );
        let next = bootstrap_http_proxy_env(
            &[],
            &cwd,
            &agent,
            &home,
            &env(&[("HTTPS_PROXY", "http://existing:1")]),
            || panic!("the environment names a proxy"),
        )
        .expect("proxy applied");
        assert_eq!(
            next.get("HTTP_PROXY").map(String::as_str),
            Some("http://proxy.local:8080")
        );
        assert_eq!(
            next.get("HTTPS_PROXY").map(String::as_str),
            Some("http://existing:1")
        );
    }

    #[test]
    fn environment_beats_setting_beats_system() {
        let root = tempfile::tempdir().expect("temp root");
        let path = root.path().to_string_lossy();
        let settings = root.path().join("settings.json");
        let system = || {
            Ok(maho_core::system_proxy::parse_windows_proxy(
                "system.local:1",
                "*.corp",
            ))
        };
        let start = |env: &HashMap<String, String>| {
            bootstrap_http_proxy_env(&[], &path, &path, &path, env, system).expect("proxy applied")
        };
        let direct = ".corp,localhost,127.0.0.1,::1";

        std::fs::write(&settings, "{}").expect("settings");
        assert_eq!(
            start(&HashMap::new()),
            env(&[
                ("HTTP_PROXY", "http://system.local:1"),
                ("HTTPS_PROXY", "http://system.local:1"),
                ("NO_PROXY", direct),
            ])
        );

        std::fs::write(&settings, r#"{"httpProxy":"http://setting.local:1"}"#).expect("settings");
        assert_eq!(
            start(&HashMap::new()),
            env(&[
                ("HTTP_PROXY", "http://setting.local:1"),
                ("HTTPS_PROXY", "http://setting.local:1"),
            ])
        );

        let mine = env(&[("all_proxy", "socks5h://mine.local:1")]);
        assert_eq!(start(&mine), mine);
    }

    #[test]
    fn unreadable_system_settings_do_not_stop_the_start() {
        let root = tempfile::tempdir().expect("temp root");
        let path = root.path().to_string_lossy();
        let before = env(&[("KEEP", "1")]);
        let next = bootstrap_http_proxy_env(&[], &path, &path, &path, &before, || {
            Err("unreadable".to_owned())
        })
        .expect("start goes on");
        assert_eq!(next, before);
    }
}
