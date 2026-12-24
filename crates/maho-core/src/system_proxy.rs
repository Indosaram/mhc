//! The proxy set in Windows or macOS, for a start that neither the environment nor `httpProxy` gives one.
//! It becomes `HTTP_PROXY` and its siblings, as `httpProxy` does, so every client and child tool agrees.
//! Linux has no such setting that all desktops share. Automatic configuration (PAC) is not supported.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::http_dispatcher::env_has;

/// Never sent to the system proxy: model and MCP servers often run here.
const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemProxy {
    http: Option<String>,
    https: Option<String>,
    /// The SOCKS proxy, for what the other two leave open.
    all: Option<String>,
    /// The exceptions, as `NO_PROXY` entries.
    direct: Vec<String>,
}

/// Fills `env` from `read`, which is not asked when `env` already names a proxy, even an empty one, or
/// `NO_PROXY` is `*`.
pub fn apply_system_proxy(
    env: &mut HashMap<String, String>,
    read: impl FnOnce() -> Result<Option<SystemProxy>, String>,
) -> Result<(), String> {
    if ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"]
        .iter()
        .any(|name| env_has(env, name))
    {
        return Ok(());
    }
    // Both spellings are kept equal: programs differ in which one they prefer.
    let mut spellings: Vec<String> = env
        .keys()
        .filter(|name| name.eq_ignore_ascii_case("NO_PROXY"))
        .cloned()
        .collect();
    spellings.sort();
    let mut direct: Vec<String> = spellings
        .iter()
        .flat_map(|name| entries(&env[name]))
        .map(str::to_owned)
        .collect();
    if direct.iter().any(|entry| entry == "*") {
        return Ok(());
    }
    let Some(system) = read()? else {
        return Ok(());
    };
    for entry in system.direct.into_iter().chain(LOOPBACK.map(str::to_owned)) {
        if !direct.contains(&entry) {
            direct.push(entry);
        }
    }
    spellings.push("NO_PROXY".to_owned());
    for name in spellings {
        env.insert(name, direct.join(","));
    }
    for (name, proxy) in [
        ("HTTP_PROXY", system.http),
        ("HTTPS_PROXY", system.https),
        ("ALL_PROXY", system.all),
    ] {
        if let Some(proxy) = proxy {
            env.insert(name.to_owned(), proxy);
        }
    }
    Ok(())
}

/// The settings of the current user; an error says why they could not be read.
#[cfg(windows)]
pub fn read_system_proxy() -> Result<Option<SystemProxy>, String> {
    use winsafe::{HKEY, RegistryValue, co};
    let value = |name: &str| match HKEY::CURRENT_USER.RegGetValue(
        Some("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings"),
        Some(name),
        co::RRF::RT_ANY,
    ) {
        Ok(value) => Ok(Some(value)),
        Err(co::ERROR::FILE_NOT_FOUND) => Ok(None),
        Err(error) => Err(format!("{name}: {error}")),
    };
    let text = |name: &str| {
        Ok::<_, String>(match value(name)? {
            Some(RegistryValue::Sz(text) | RegistryValue::ExpandSz(text)) => text,
            _ => String::new(),
        })
    };
    if !matches!(value("ProxyEnable")?, Some(RegistryValue::Dword(enabled)) if enabled != 0) {
        return Ok(None);
    }
    Ok(parse_windows_proxy(
        &text("ProxyServer")?,
        &text("ProxyOverride")?,
    ))
}

/// The settings of the active network; an error says why they could not be read.
#[cfg(target_os = "macos")]
pub fn read_system_proxy() -> Result<Option<SystemProxy>, String> {
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let output = runtime
        .block_on(async {
            tokio::time::timeout(
                LIMIT,
                tokio::process::Command::new("/usr/sbin/scutil")
                    .arg("--proxy")
                    .stdin(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .output(),
            )
            .await
        })
        .map_err(|_| format!("scutil did not answer within {} seconds", LIMIT.as_secs()))?
        .map_err(|error| format!("scutil: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "scutil: {} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(parse_scutil(&String::from_utf8_lossy(&output.stdout)))
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn read_system_proxy() -> Result<Option<SystemProxy>, String> {
    Ok(None)
}

/// `ProxyServer` and `ProxyOverride` of the Windows Internet Settings: one proxy for everything, or
/// `http=a:1;https=b:2;socks=c:3`, and the exceptions.
pub fn parse_windows_proxy(server: &str, exceptions: &str) -> Option<SystemProxy> {
    let mut proxy = SystemProxy::default();
    for part in entries(server) {
        match part.split_once('=') {
            None => {
                proxy.http = proxy_url("http", part);
                proxy.https = proxy.http.clone();
            }
            Some((protocol, address)) => match protocol.to_ascii_lowercase().as_str() {
                "http" => proxy.http = proxy_url("http", address),
                "https" => proxy.https = proxy_url("http", address),
                "socks" => proxy.all = proxy_url("socks5h", address),
                _ => {}
            },
        }
    }
    with_exceptions(proxy, entries(exceptions))
}

/// The output of `scutil --proxy`.
pub fn parse_scutil(text: &str) -> Option<SystemProxy> {
    let mut fields = HashMap::new();
    let mut exceptions = Vec::new();
    // The names of the open dictionaries and arrays; the outermost has none.
    let mut open: Vec<&str> = Vec::new();
    for line in text.lines().map(str::trim) {
        if line == "}" {
            open.pop();
            continue;
        }
        let (name, value) = line.split_once(" : ").unwrap_or(("", line));
        if value.ends_with('{') {
            open.push(name);
            continue;
        }
        match open.as_slice() {
            [_] => {
                fields.insert(name, value);
            }
            [_, "ExceptionsList"] => exceptions.extend(entries(value)),
            _ => {}
        }
    }
    let proxy = |protocol: &str, scheme: &str| {
        let field = |suffix: &str| fields.get(format!("{protocol}{suffix}").as_str()).copied();
        if field("Enable") != Some("1") {
            return None;
        }
        let host = field("Proxy")?;
        let host = if host.parse::<Ipv6Addr>().is_ok() {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        match field("Port") {
            Some(port) => proxy_url(scheme, &format!("{host}:{port}")),
            None => proxy_url(scheme, &host),
        }
    };
    let proxy = SystemProxy {
        http: proxy("HTTP", "http"),
        https: proxy("HTTPS", "http"),
        all: proxy("SOCKS", "socks5h"),
        direct: Vec::new(),
    };
    with_exceptions(proxy, exceptions.into_iter())
}

fn entries(list: &str) -> impl Iterator<Item = &str> {
    list.split(|separator: char| matches!(separator, ',' | ';') || separator.is_whitespace())
        .filter(|entry| !entry.is_empty())
}

/// `None` when no proxy mhc can use is left, or nothing goes through it.
fn with_exceptions<'a>(
    mut proxy: SystemProxy,
    exceptions: impl Iterator<Item = &'a str>,
) -> Option<SystemProxy> {
    if proxy == SystemProxy::default() {
        return None;
    }
    for exception in exceptions {
        if exception == "*" {
            return None;
        }
        proxy.direct.extend(no_proxy_entry(exception));
    }
    Some(proxy)
}

/// `address` as a URL with a scheme and a port: without a port curl would take 1080. `None` for a kind of
/// proxy mhc does not speak.
fn proxy_url(scheme: &str, address: &str) -> Option<String> {
    let text = if address.contains("://") {
        address.to_owned()
    } else {
        format!("{scheme}://{address}")
    };
    let url = reqwest::Url::parse(&text).ok()?;
    let default_port = match url.scheme() {
        "http" => 80,
        "https" => 443,
        "socks5" | "socks5h" => 1080,
        _ => return None,
    };
    let host = url.host_str().filter(|host| !host.is_empty())?;
    let login = match (url.username(), url.password()) {
        ("", None) => String::new(),
        (user, None) => format!("{user}@"),
        (user, Some(password)) => format!("{user}:{password}@"),
    };
    let port = url.port().unwrap_or(default_port);
    Some(format!("{}://{login}{host}:{port}", url.scheme()))
}

/// An exception as the readers of `NO_PROXY` understand it: a host, a domain or a full network. `None` for
/// `<local>` (names without a dot) and for a `*` in the middle of a name, which `NO_PROXY` cannot say.
fn no_proxy_entry(exception: &str) -> Option<String> {
    let exception = exception
        .split_once("://")
        .map_or(exception, |(_, rest)| rest.trim_end_matches('/'));
    if let Some(bracketed) = exception.strip_prefix('[') {
        return bracketed.split_once(']').map(|(host, _)| host.to_owned());
    }
    // A single colon starts a port. reqwest knows no ports here, so the whole host goes direct.
    let host = match exception.split_once(':') {
        Some((host, port)) if !port.contains(':') => host,
        _ => exception,
    };
    if let Some(network) = ipv4_network(host) {
        return Some(network);
    }
    let domain = host.strip_prefix('*').unwrap_or(host);
    (!domain.is_empty() && !domain.contains(['*', '?', '<'])).then(|| domain.to_owned())
}

/// `169.254/16`, `10.*` or `192.168.*.*` with all four numbers and a prefix length.
fn ipv4_network(host: &str) -> Option<String> {
    let (address, length) = match host.split_once('/') {
        Some((address, length)) => {
            let length: usize = length.parse().ok()?;
            (address, Some(length).filter(|length| *length <= 32)?)
        }
        None if host.ends_with(".*") => {
            let address = host.trim_end_matches(".*");
            (address, address.split('.').count() * 8)
        }
        None => return None,
    };
    let mut octets = [0u8; 4];
    let numbers: Vec<&str> = address.split('.').collect();
    if numbers.len() > octets.len() {
        return None;
    }
    for (octet, number) in octets.iter_mut().zip(numbers) {
        *octet = number.parse().ok()?;
    }
    Some(format!("{}/{length}", Ipv4Addr::from(octets)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn proxies(proxy: &SystemProxy) -> [Option<&str>; 3] {
        [&proxy.http, &proxy.https, &proxy.all].map(Option::as_deref)
    }

    #[test]
    fn one_windows_proxy_serves_http_and_https() {
        for (server, expected) in [
            ("proxy.corp:8080", "http://proxy.corp:8080"),
            ("http://proxy.corp:80", "http://proxy.corp:80"),
            ("proxy.corp", "http://proxy.corp:80"),
            ("[fd00::1]:3128", "http://[fd00::1]:3128"),
        ] {
            let proxy = parse_windows_proxy(server, "").expect(server);
            assert_eq!(proxies(&proxy), [Some(expected), Some(expected), None]);
            assert!(proxy.direct.is_empty());
        }
    }

    #[test]
    fn windows_proxies_per_protocol() {
        let proxy = parse_windows_proxy("http=a:1;https=b:2;ftp=c:3;socks=d:4", "").expect("proxy");
        assert_eq!(
            proxies(&proxy),
            [
                Some("http://a:1"),
                Some("http://b:2"),
                Some("socks5h://d:4")
            ]
        );
        let http_only = parse_windows_proxy("http=a:1", "").expect("proxy");
        assert_eq!(proxies(&http_only), [Some("http://a:1"), None, None]);
    }

    #[test]
    fn a_windows_value_without_a_usable_proxy_is_none() {
        for server in ["", " ; ", "ftp=c:3", "socks=socks4://d:4", "http=:80"] {
            assert_eq!(parse_windows_proxy(server, "<local>"), None, "{server:?}");
        }
        assert_eq!(parse_windows_proxy("a:1", "*"), None);
    }

    #[test]
    fn windows_exceptions_become_no_proxy_entries() {
        let proxy = parse_windows_proxy(
            "a:1",
            "*.corp.example;intranet;127.*;192.168.*.*;10.1.2.3;https://wiki.example/;build:8443;\
             172.1*;<local>;[fd00::1]:80;fe80::/10",
        )
        .expect("proxy");
        assert_eq!(
            proxy.direct,
            [
                ".corp.example",
                "intranet",
                "127.0.0.0/8",
                "192.168.0.0/16",
                "10.1.2.3",
                "wiki.example",
                "build",
                "fd00::1",
                "fe80::/10",
            ]
        );
    }

    const SCUTIL: &str = "<dictionary> {
  ExceptionsList : <array> {
    0 : *.local
    1 : 169.254/16
  }
  ExcludeSimpleHostnames : 1
  FTPPassive : 1
  HTTPEnable : 1
  HTTPPort : 8080
  HTTPProxy : web.corp
  HTTPSEnable : 0
  HTTPSPort : 8443
  HTTPSProxy : secure.corp
  SOCKSEnable : 1
  SOCKSPort : 1081
  SOCKSProxy : fd00::1
  __SCOPED__ : <dictionary> {
    en0 : <dictionary> {
      HTTPSEnable : 1
      HTTPSPort : 1
      HTTPSProxy : scoped.corp
    }
  }
}
";

    #[test]
    fn scutil_lists_the_enabled_proxies_and_the_exceptions() {
        let proxy = parse_scutil(SCUTIL).expect("proxy");
        assert_eq!(
            proxies(&proxy),
            [
                Some("http://web.corp:8080"),
                None,
                Some("socks5h://[fd00::1]:1081")
            ]
        );
        assert_eq!(proxy.direct, [".local", "169.254.0.0/16"]);
    }

    #[test]
    fn scutil_without_an_enabled_proxy_is_none() {
        for text in [
            "",
            "<dictionary> {\n}\n",
            "<dictionary> {\n  HTTPEnable : 1\n  HTTPProxy : \n}\n",
            "<dictionary> {\n  HTTPEnable : 0\n  HTTPPort : 80\n  HTTPProxy : a\n}\n",
            "<dictionary> {\n  ProxyAutoConfigEnable : 1\n  ProxyAutoConfigURLString : http://a/p.pac\n}\n",
        ] {
            assert_eq!(parse_scutil(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_system_proxy_is_used_when_nothing_else_is_set() {
        let mut next = env(&[("no_proxy", "mine.example, 10.0.0.0/8")]);
        apply_system_proxy(&mut next, || {
            Ok(parse_windows_proxy(
                "http=a:1;socks=b:2",
                "*.corp;mine.example",
            ))
        })
        .expect("applied");
        let direct = "mine.example,10.0.0.0/8,.corp,localhost,127.0.0.1,::1";
        assert_eq!(
            next,
            env(&[
                ("HTTP_PROXY", "http://a:1"),
                ("ALL_PROXY", "socks5h://b:2"),
                ("NO_PROXY", direct),
                ("no_proxy", direct),
            ])
        );
    }

    /// The clients that follow these variables must agree with the exceptions written here.
    #[test]
    fn localhost_and_excluded_hosts_bypass_the_system_proxy() {
        let mut next = HashMap::new();
        apply_system_proxy(&mut next, || {
            Ok(parse_windows_proxy("a:1", "*.corp;192.168.*"))
        })
        .expect("applied");
        let scoped: maho_ai::types::ProviderEnv = next.into_iter().collect();
        let proxied = |target: &str| {
            maho_ai::utils::node_http_proxy::resolve_http_proxy_url_for_target(
                target,
                Some(&scoped),
            )
            .expect("proxy setting")
            .is_some()
        };
        assert!(proxied("https://api.example.com/"));
        for direct in [
            "http://localhost:11434/",
            "http://127.0.0.1:11434/",
            "http://[::1]:11434/",
            "https://git.corp/",
            "http://192.168.4.5/",
        ] {
            assert!(!proxied(direct), "{direct}");
        }
    }

    #[test]
    fn the_system_is_not_asked_when_the_environment_answers() {
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            for value in ["http://mine:1", ""] {
                let before = env(&[(name, value)]);
                let mut next = before.clone();
                apply_system_proxy(&mut next, || panic!("{name} is set")).expect("unchanged");
                assert_eq!(next, before);
            }
        }
        let before = env(&[("NO_PROXY", "*")]);
        let mut next = before.clone();
        apply_system_proxy(&mut next, || panic!("everything goes direct")).expect("unchanged");
        assert_eq!(next, before);
    }

    #[test]
    fn no_system_proxy_and_a_failed_read_leave_the_environment_alone() {
        let before = env(&[("NO_PROXY", "mine.example")]);
        let mut next = before.clone();
        apply_system_proxy(&mut next, || Ok(None)).expect("no proxy");
        assert_eq!(next, before);
        apply_system_proxy(&mut next, || Err("unreadable".to_owned())).expect_err("reported");
        assert_eq!(next, before);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn the_settings_of_this_machine_are_readable() {
        read_system_proxy().expect("system proxy settings");
    }
}
