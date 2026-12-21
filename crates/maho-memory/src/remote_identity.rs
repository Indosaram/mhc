//! Memory identity keyed by a project's canonical git remote.
//!
//! Spec: `docs/cleanroom/specs/memory-engine.md` §2.1. A path-keyed identity gives the same project a
//! different store on every machine and under every checkout path. `memory.auto_identity: "remote"`
//! keys the store by the `origin` URL instead, in a canonical form that drops what differs between
//! clones of one repository (scheme, user and credentials, default ports, `.git`, letter case), so
//! every checkout of the repository, linked worktrees included, gets one identity.

use std::path::Path;

use crate::git_layout::{GitLayoutProbe, origin_url, resolve_common_git_dir};
use crate::store::sha256_hex;

/// A project's remote key: the canonical origin URL and the slug its identity starts with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteKey {
    /// `host[:port]/path`, lowercased, without scheme, user, default port or `.git`.
    pub canonical: String,
    /// The final path component of [`RemoteKey::canonical`].
    pub slug: String,
}

impl RemoteKey {
    /// The first 8 lowercase hex digits of SHA-256 over [`RemoteKey::canonical`].
    pub fn hash8(&self) -> String {
        sha256_hex(&self.canonical).chars().take(8).collect()
    }
}

/// The remote key of the repository `cwd` belongs to: its common git directory's `origin` URL in
/// canonical form. `None` outside a repository, without an `origin`, or when the origin is a local
/// path (a local path names a different repository on every machine).
pub fn remote_key(cwd: &Path, probe: &dyn GitLayoutProbe) -> Option<RemoteKey> {
    let common = resolve_common_git_dir(cwd, probe)?;
    let url = origin_url(&probe.read_text(&common.join("config"))?)?;
    let canonical = canonical_remote(&url)?;
    let slug = canonical
        .rsplit('/')
        .next()
        .unwrap_or(&canonical)
        .to_owned();
    Some(RemoteKey { canonical, slug })
}

fn default_port(scheme: &str) -> Option<&'static str> {
    match scheme {
        "ssh" | "git+ssh" | "ssh+git" => Some("22"),
        "https" => Some("443"),
        "http" => Some("80"),
        "git" => Some("9418"),
        _ => None,
    }
}

/// The canonical form of a git remote URL: `host[:port]/path`, lowercased, with the scheme, the
/// user and any credentials, a default port, a query or fragment, a trailing `/` and a trailing
/// `.git` removed. Both URL syntax (`https://user:token@Host:443/Org/Repo.git`) and scp syntax
/// (`git@host:org/repo.git`) are accepted. `None` for a local path, a `file://` URL, or a URL
/// without a host or a path.
pub fn canonical_remote(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() || url.contains(['\n', '\r', '\0']) {
        return None;
    }
    let (host, port, path) = if let Some((scheme, rest)) = url.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if scheme == "file" || scheme.is_empty() {
            return None;
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        // Everything up to the last `@` is the user and any credentials.
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let (host, port) = split_port(host_port);
        let port = port.filter(|port| Some(*port) != default_port(&scheme));
        (host, port, path)
    } else {
        // scp syntax: `[user@]host:path`. A `/` before the first `:` makes it a local path, and a
        // single letter before `:` is a Windows drive.
        let (head, path) = url.split_once(':')?;
        if head.contains('/') || head.contains('\\') || head.len() == 1 {
            return None;
        }
        let host = head.rsplit('@').next().unwrap_or(head);
        (host, None, path)
    };
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if host.is_empty() || host.contains(char::is_whitespace) {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let segments: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty() && *segment != "." && *segment != "~")
        .collect();
    let mut path = segments.join("/").to_lowercase();
    while let Some(stripped) = path.strip_suffix(".git") {
        path = stripped.trim_end_matches('/').to_owned();
    }
    if path.is_empty() {
        return None;
    }
    Some(match port {
        Some(port) => format!("{host}:{port}/{path}"),
        None => format!("{host}/{path}"),
    })
}

fn split_port(host_port: &str) -> (&str, Option<&str>) {
    // `[::1]:2222`: the port follows the closing bracket.
    if let Some(end) = host_port.find(']') {
        let (host, rest) = host_port.split_at(end + 1);
        return (host, rest.strip_prefix(':').filter(|port| !port.is_empty()));
    }
    match host_port.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, Some(port))
        }
        Some((host, "")) => (host, None),
        _ => (host_port, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_and_scp_forms_of_one_repository_agree() {
        let expected = Some("github.com/indosaram/ferryx".to_owned());
        for url in [
            "git@github.com:Indosaram/ferryx.git",
            "git@github.com:Indosaram/ferryx",
            "https://github.com/Indosaram/ferryx.git",
            "https://github.com/Indosaram/ferryx",
            "https://github.com/Indosaram/ferryx/",
            "https://GitHub.com/indosaram/FERRYX.git/",
            "ssh://git@github.com/Indosaram/ferryx.git",
            "ssh://git@github.com:22/Indosaram/ferryx.git",
            "https://github.com:443/Indosaram/ferryx.git",
            "git://github.com/Indosaram/ferryx.git",
            "  https://github.com/Indosaram/ferryx.git  ",
            "https://github.com/Indosaram/ferryx.git?ref=main#readme",
        ] {
            assert_eq!(canonical_remote(url), expected, "{url}");
        }
    }

    #[test]
    fn credentials_never_reach_the_canonical_form() {
        for url in [
            "https://user:ghp_secretTOKEN@github.com/Indosaram/ferryx.git",
            "https://x-access-token:abc@def@github.com/Indosaram/ferryx.git",
            "https://oauth2:glpat-xyz@github.com/Indosaram/ferryx",
        ] {
            let canonical = canonical_remote(url).expect(url);
            assert_eq!(canonical, "github.com/indosaram/ferryx", "{url}");
            assert!(!canonical.contains("secret") && !canonical.contains('@'));
        }
    }

    #[test]
    fn a_non_default_port_is_kept() {
        assert_eq!(
            canonical_remote("ssh://git@git.example.com:2222/team/app.git").as_deref(),
            Some("git.example.com:2222/team/app")
        );
        assert_eq!(
            canonical_remote("https://[::1]:8443/team/app.git").as_deref(),
            Some("::1:8443/team/app")
        );
    }

    #[test]
    fn local_and_malformed_remotes_have_no_canonical_form() {
        for url in [
            "",
            "   ",
            "/srv/git/app.git",
            "../app.git",
            "./app",
            "file:///srv/git/app.git",
            "C:\\repos\\app.git",
            "C:/repos/app.git",
            "https://",
            "https://github.com",
            "https://github.com/",
            "git@github.com:",
            "git@github.com:.git",
            "host name:repo",
            "https://github.com/a\nb",
        ] {
            assert_eq!(canonical_remote(url), None, "{url:?}");
        }
    }

    #[test]
    fn nested_paths_and_repeated_suffixes_are_normalized() {
        assert_eq!(
            canonical_remote("https://gitlab.com/Group/Sub//Repo.git.git").as_deref(),
            Some("gitlab.com/group/sub/repo")
        );
        assert_eq!(
            canonical_remote("ssh://me@host/~/repo.git").as_deref(),
            Some("host/repo")
        );
    }
}
